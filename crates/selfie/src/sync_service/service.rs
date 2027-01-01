//! SyncService implementation.
//!
//! Orchestrates git operations for syncing selfie package specs and dotfiles.
//! Uses [`GitSyncProvider`] for git operations and [`DotfileService`] for
//! drift checking during `sync status`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use tokio::sync::mpsc;

use crate::{
    commands::BoundedText,
    config::SelfieConfig,
    dotfile_service::port::DotfileService,
    git::sync_provider::{
        ChangeType, FastForwardResult, Fetched, GitSyncError, GitSyncProvider, MissingUpstream,
        PathChange, PushTarget, Upstream, Waiting,
    },
    package::{
        PrivateBecause, SpelledPath,
        event::{
            DriftCheck, DriftType, DriftedTarget, EventSender, EventStream, OperationContext,
            OperationFailure, OperationResult, OperationSuccess, Outcome, PackageEvent, StepCount,
            StepEnding, StepKind, metadata::OperationType,
        },
    },
    parts::{Composed, GlobalOptions, Message, Parts, SuggestedCommand},
    privilege::{Privilege, SudoPolicy, WriteScope},
};

use super::port::{
    BeforeAsking, ConfirmedCommit, GitFailure, GitStep, LeftOut, LeftOutReason, NotARepository,
    PendingCommit, PrepareResult, PrivateFile, PushMode, PushOptions, PushWarning, SyncError,
    SyncService, UnreadSpecs, is_blank_message,
};

/// Concrete implementation of [`SyncService`].
///
/// Generic over:
/// - `G`: [`GitSyncProvider`] — for testable git mocking
/// - `D`: [`DotfileService`] — for drift checking in `sync status`
/// - `P`: [`Privilege`] — for the sudo refusal on the mutating operations
#[derive(Debug, Clone)]
pub struct SyncServiceImpl<G, D, P> {
    git: G,
    dotfile_service: D,
    config: SelfieConfig,
    sudo_policy: SudoPolicy<P>,
}

impl<G, D, P> SyncServiceImpl<G, D, P>
where
    G: GitSyncProvider + Clone + Send + Sync + 'static,
    D: DotfileService + Clone + Send + Sync + 'static,
    P: Privilege,
{
    /// Create a new sync service instance.
    ///
    /// `sudo_policy` is its own rather than being read back out of
    /// `dotfile_service`: [`DotfileService`] is a port about dotfiles, and giving
    /// it a "what privilege am I running with" accessor would put a question
    /// there that has nothing to do with the port's job.
    pub fn new(
        git: G,
        dotfile_service: D,
        config: SelfieConfig,
        sudo_policy: SudoPolicy<P>,
    ) -> Self {
        Self {
            git,
            dotfile_service,
            config,
            sudo_policy,
        }
    }

    async fn check_push(&self, root: &Path) -> Result<(), SyncError> {
        blocking_git(crate::git::adapter::PUSH.label, {
            let git = self.git.clone();
            let root = root.to_path_buf();
            move || git.check_push(&root)
        })
        .await
        .map_err(SyncError::GitError)
    }

    /// Create an event stream from an async operation.
    ///
    /// Delegates to the shared [`create_event_stream`] utility.
    fn create_event_stream<Func, Fut>(f: Func) -> EventStream
    where
        Func: FnOnce(mpsc::Sender<PackageEvent>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        crate::package::event::create_event_stream(f)
    }
}

/// Run a blocking git operation on the tokio blocking thread pool.
///
/// Git operations do filesystem and network I/O that can block the async
/// executor. This helper moves them to a dedicated thread via
/// [`tokio::task::spawn_blocking`].
async fn blocking_git<F, T>(op: &'static str, f: F) -> Result<T, GitSyncError>
where
    F: FnOnce() -> Result<T, GitSyncError> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f).await.map_err(|e| {
        let message = if e.is_cancelled() {
            "blocking task was canceled".to_string()
        } else if e.is_panic() {
            let panic = e.into_panic();
            if let Some(s) = panic.downcast_ref::<&str>() {
                format!("blocking task panicked: {s}")
            } else if let Some(s) = panic.downcast_ref::<String>() {
                format!("blocking task panicked: {s}")
            } else {
                "blocking task panicked".to_string()
            }
        } else {
            format!("blocking task failed: {e}")
        };
        GitSyncError::OperationFailed {
            operation: op,
            message: BoundedText::of(&message),
        }
    })?
}

impl<G, D, P> SyncService for SyncServiceImpl<G, D, P>
where
    G: GitSyncProvider + Clone + Send + Sync + 'static,
    D: DotfileService + Clone + Send + Sync + 'static,
    P: Privilege + Send + Sync,
{
    async fn status(&self) -> EventStream {
        let git = self.git.clone();
        let dotfile_service = self.dotfile_service.clone();
        let config = self.config.clone();

        Self::create_event_stream(move |tx| async move {
            let sender = EventSender::new_with_context(
                tx,
                OperationType::SyncStatus,
                String::new(),
                config.environment().to_string(),
                OperationContext::default(),
            );

            sender.send_started().await;

            // Step 1: Get repo status
            let repo_info = match blocking_git("discover repository", {
                let git = git.clone();
                let dir = config.package_directory().to_path_buf();
                move || git.discover_repo(&dir)
            })
            .await
            {
                Ok(info) => info,
                Err(e) => {
                    sender
                        .send_completed(OperationResult::Failure(OperationFailure::Git(
                            GitFailure::at(GitStep::Discover, e),
                        )))
                        .await;
                    return;
                }
            };

            let (repo_status, upstream, push) = match blocking_git("status", {
                let git = git.clone();
                let root = repo_info.root.clone();
                move || {
                    Ok((
                        git.repo_status(&root)?,
                        git.upstream(&root)?,
                        git.push_destination(&root)?,
                    ))
                }
            })
            .await
            {
                Ok(status) => status,
                Err(e) => {
                    sender
                        .send_completed(OperationResult::Failure(OperationFailure::Git(
                            GitFailure::at(GitStep::Status, e),
                        )))
                        .await;
                    return;
                }
            };

            let fs = crate::fs::RealFileSystem;
            let PrivateFiles {
                files: private_files,
                unread: unread_specs,
            } = SpecDirectories::resolve(
                &fs,
                &repo_info.root,
                config.package_directory(),
                &config.dotfiles_directory(),
            )
            .read()
            .private_among(&fs, config.environment(), sent_paths(&repo_status.changes));
            sender
                .send(PackageEvent::SyncRepoStatus {
                    operation_info: sender.operation_info(),
                    repo_root: repo_info.root,
                    branch: repo_info.branch,
                    added_count: repo_status.count_of(ChangeType::Added),
                    modified_count: repo_status.count_of(ChangeType::Modified),
                    deleted_count: repo_status.count_of(ChangeType::Deleted),
                    staged_count: repo_status.staged_count(),
                    upstream,
                    pulls_from: repo_info.pulls_from,
                    push,
                    private_files,
                    unread_specs,
                })
                .await;

            // Step 2: Check dotfile drift (non-fatal — drift is supplementary info,
            // unlike git status which is required for sync to function)
            let drift_stream = dotfile_service.check_drift().await;
            let summary = collect_drift_summary(drift_stream).await;

            // What drift warned about, the packages and entries it refused and the
            // specs it skipped limit what its summary covers, so they are sent ahead of it,
            // in the order drift reported them: a skipped spec comes before the
            // warning it explains.
            for relayed in summary.relayed {
                match relayed {
                    RelayedDriftEvent::Warning(warning) => sender.send_warning(warning).await,
                    RelayedDriftEvent::SkippedSpec { level, error } => {
                        sender.send_spec_skipped(level, error).await;
                    }
                    RelayedDriftEvent::PackagesRefused {
                        kind,
                        reason,
                        packages,
                    } => {
                        sender.send_refused_group(kind, reason, packages).await;
                    }
                    RelayedDriftEvent::DotfileRefused {
                        package,
                        spec_target,
                        refusal,
                    } => {
                        sender
                            .send_dotfile_refused(&package, SpelledPath::new(&spec_target), refusal)
                            .await;
                    }
                }
            }

            // A canceled drift check ends the status run as canceled. Reporting a
            // summary and a completion would put a zero-count drift report and
            // "Sync status complete" in front of someone who pressed Ctrl+C, and the
            // CLI maps this event to exit 130.
            if let Some(reason) = summary.canceled {
                sender.send_canceled(reason).await;
                return;
            }

            // Counted with the relayed warnings, which it is one of: a summary
            // under a failed check must not read as a clean run.
            let mut warned = summary.warned;
            if let Some(error) = summary.error {
                sender
                    .send_warning(Message::from(
                        Parts::new()
                            .text("Drift check failed: ")
                            .append(error.parts()),
                    ))
                    .await;
                warned += 1;
            }

            // A check that reported no result is a failed one.
            let drift_outcome = summary.outcome.unwrap_or(Outcome::Failed);
            sender
                .send(PackageEvent::SyncDriftSummary {
                    operation_info: sender.operation_info(),
                    new_targets: summary.new_targets,
                    drifted_targets: summary.drifted_targets,
                    matches_not_recorded_count: summary.matches_not_recorded,
                    total_deployed: summary.total_deployed,
                    refused_count: summary.refused_count,
                    warned,
                    unverified_count: summary.unverified,
                    orphan_count: summary.orphan_count,
                    unjudged_count: summary.unjudged_count,
                    drift_outcome,
                })
                .await;

            sender
                .send_completed(OperationResult::Success(
                    OperationSuccess::SyncStatusReported {
                        drift_check: DriftCheck::new(drift_outcome, summary.refused_count),
                    },
                ))
                .await;
        })
    }

    async fn prepare_push(
        &self,
        options: &PushOptions,
        before_asking: &BeforeAsking,
    ) -> Result<PrepareResult, SyncError> {
        // Ahead of the git work, because the CLI prompts per proposed commit
        // between prepare and execute. Refusing at `execute_push` alone would
        // walk the user through every one of those prompts and then discard the
        // answers.
        if let Some(refusal) = self.sudo_policy.refusal(WriteScope::Repository) {
            return Err(SyncError::Privilege(refusal));
        }

        let given_message = match &options.mode {
            PushMode::PerPackage => None,
            PushMode::Batch { message } => message.as_deref(),
        };
        if given_message.is_some_and(is_blank_message) {
            return Err(SyncError::BlankMessage);
        }

        let repo_info = blocking_git("discover repository", {
            let git = self.git.clone();
            let dir = self.config.package_directory().to_path_buf();
            move || git.discover_repo(&dir)
        })
        .await
        .map_err(|e| match e {
            GitSyncError::NotARepo { path } => SyncError::NotARepo(NotARepository { path }),
            other => SyncError::GitError(other),
        })?;

        let (status, upstream, push) = blocking_git("status", {
            let git = self.git.clone();
            let root = repo_info.root.clone();
            move || {
                Ok((
                    git.repo_status(&root)?,
                    git.upstream(&root)?,
                    git.push_destination(&root)?,
                ))
            }
        })
        .await
        .map_err(SyncError::GitError)?;

        let ahead = push.unpushed(&upstream).map_err(SyncError::GitError)?;
        // Ahead of the validation, the grouping and `--include-ungrouped`: nothing
        // about such a path makes a commit able to hold it.
        let (mut changes, mut nested) = (Vec::new(), Vec::new());
        let (mut untracked, mut staged) = (Vec::new(), Vec::new());
        for change in status.changes {
            match change.unrecordable {
                None => changes.push(change),
                Some(crate::git::Unrecordable::NestedRepository) => nested.push(change),
                Some(crate::git::Unrecordable::RemovedFromIndex) => untracked.push(change),
                Some(crate::git::Unrecordable::OnlyStaged) => staged.push(change),
            }
        }
        let mut left_out = Vec::new();
        left_out.extend(leave_out(LeftOutReason::NestedRepository, nested));
        left_out.extend(leave_out(LeftOutReason::RemovedFromIndex, untracked));

        // Validated before any commit is proposed. The spec directories are read once,
        // for the validation, the grouping and the private files.
        let (commits, private) = if changes.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            let specs = SpecDirectories::resolve(
                &crate::fs::RealFileSystem,
                &repo_info.root,
                self.config.package_directory(),
                &self.config.dotfiles_directory(),
            )
            .read();
            let owners = specs.owners(changes.iter().map(|change| change.path.as_path()));
            let (committed, held): (Vec<_>, Vec<_>) = with_owners(changes, &owners)
                .into_iter()
                .partition(|(owner, _)| options.include_ungrouped || *owner != Owner::Ungrouped);
            let (unowned, replacing): (Vec<_>, Vec<_>) = held
                .into_iter()
                .map(|(_, change)| change)
                .partition(|change| owners.of(&change.path) == Owner::Ungrouped);
            left_out.extend(leave_out(LeftOutReason::NoPackage, unowned));
            left_out.extend(leave_out(LeftOutReason::ReplacesUnowned, replacing));

            let files: Vec<PathChange> =
                committed.iter().map(|(_, change)| change.clone()).collect();
            validate_changes_against(
                &crate::fs::RealFileSystem,
                &specs,
                &files,
                self.config.environment(),
            )?;
            let commits = propose_commits(committed, &options.mode);
            let private = private_warnings(
                &crate::fs::RealFileSystem,
                self.config.environment(),
                &specs,
                &commits,
            );
            (commits, private)
        };
        // git cannot hold a staged file above or below one it commits, so staging the
        // commit drops it from the index.
        let (dropped, staged): (Vec<_>, Vec<_>) = staged.into_iter().partition(|change| {
            let committed = commits.iter().flat_map(|commit| &commit.files);
            committed
                .filter(|other| other.kind != ChangeType::Deleted)
                .any(|other| one_replaces(&other.path, &change.path))
        });
        left_out.extend(leave_out(LeftOutReason::MatchesLastCommit, staged));

        let mut warnings = Vec::new();
        // Pushing the commits already made would drop the message silently. With
        // none waiting nothing is pushed, so a scheduled push stays clean.
        if commits.is_empty() && ahead != Some(0) && given_message.is_some() {
            if !options.push_waiting {
                return Err(SyncError::UnusedMessage {
                    ahead,
                    warnings: left_out,
                });
            }
            warnings.push(PushWarning::UnusedMessage);
        }
        let creates = match (&push.target, &upstream) {
            (
                PushTarget::Upstream,
                Upstream::Missing(MissingUpstream::UpstreamGone {
                    branch,
                    remote,
                    remote_branch,
                    ..
                }),
            ) => Some(PushWarning::CreatesUpstream {
                branch: branch.clone(),
                remote: remote.clone(),
                remote_branch: remote_branch.clone(),
            }),
            (
                PushTarget::Other {
                    branch,
                    to,
                    waiting: Waiting::NotThere,
                },
                _,
            ) => Some(PushWarning::CreatesBranch {
                branch: branch.clone(),
                to: to.clone(),
            }),
            _ => None,
        };
        if ahead != Some(0) || !commits.is_empty() {
            warnings.extend(creates);
        }
        warnings.extend(left_out);
        if !dropped.is_empty() {
            let files = dropped.into_iter().map(|change| change.path).collect();
            warnings.push(PushWarning::DroppedFromIndex { files });
        }
        warnings.extend(private);

        // Asked only when there is something to commit, and last, since it goes to
        // the remote: what git would refuse then leaves no commit behind, and the
        // caller has prompted for nothing. A branch with no commit cannot be asked
        // about.
        let ask_about = match (&push.target, &upstream) {
            _ if push.unborn => None,
            (
                PushTarget::Upstream,
                Upstream::Missing(MissingUpstream::NoUpstream { branch, .. }),
            )
            | (
                PushTarget::Other {
                    branch,
                    waiting: Waiting::NotThere | Waiting::Uncounted,
                    ..
                }
                | PushTarget::Unresolved { branch, .. },
                _,
            ) => Some(branch),
            _ => None,
        };

        if let Some(branch) = ask_about
            && !commits.is_empty()
        {
            before_asking(branch);
            self.check_push(&repo_info.root).await?;
        }

        Ok(PrepareResult {
            pending_commits: commits,
            ahead,
            warnings,
        })
    }

    async fn execute_push(&self, commits: Vec<ConfirmedCommit>) -> EventStream {
        // Checked again here, not only in `prepare_push`. The two are separate
        // trait methods and the MCP server calls them as separate tool
        // invocations, so nothing guarantees the query ran first.
        let refusal = self.sudo_policy.refusal(WriteScope::Repository);
        let git = self.git.clone();
        let config = self.config.clone();

        Self::create_event_stream(move |tx| async move {
            let sender = EventSender::new_with_context(
                tx,
                OperationType::SyncPush,
                String::new(),
                config.environment().to_string(),
                OperationContext::default(),
            );

            sender.send_started().await;

            if let Some(refusal) = refusal {
                sender
                    .send_completed(OperationResult::Failure(OperationFailure::Privilege(
                        refusal,
                    )))
                    .await;
                return;
            }

            // Every message is checked before the first commit, so a blank one
            // late in the list does not leave the earlier commits made.
            if commits.iter().any(|c| is_blank_message(&c.message)) {
                sender
                    .send_completed(OperationResult::Failure(
                        OperationFailure::BlankCommitMessage,
                    ))
                    .await;
                return;
            }

            let repo_info = match blocking_git("discover repository", {
                let git = git.clone();
                let dir = config.package_directory().to_path_buf();
                move || git.discover_repo(&dir)
            })
            .await
            {
                Ok(info) => info,
                Err(e) => {
                    sender
                        .send_completed(OperationResult::Failure(OperationFailure::Git(
                            GitFailure::at(GitStep::Discover, e),
                        )))
                        .await;
                    return;
                }
            };

            // Checked before the first commit, so that a push with nowhere to go
            // leaves no local commit behind. Git is not asked again whether it would
            // push the branch: `prepare_push` has where that was in doubt, and asking
            // goes to the remote.
            if let Err(e) = blocking_git("status", {
                let git = git.clone();
                let root = repo_info.root.clone();
                move || git.push_destination(&root)?.unpushed(&git.upstream(&root)?)
            })
            .await
            {
                sender
                    .send_completed(OperationResult::Failure(OperationFailure::Git(
                        GitFailure::at(GitStep::CheckStatus, e),
                    )))
                    .await;
                return;
            }

            let total_steps = commits.len() + 1; // +1 for the push step

            for (i, commit) in commits.into_iter().enumerate() {
                let ConfirmedCommit { files, message } = commit;

                sender
                    .send_progress(
                        i + 1,
                        total_steps,
                        StepKind::Local,
                        Parts::new()
                            .text("Committing: ")
                            .name(message.trim_end_matches(['\r', '\n'])),
                    )
                    .await;

                // The commit is handed the same files it staged, so it records
                // those and nothing else the index holds, or it is not made.
                if let Err(e) = blocking_git("stage", {
                    let git = git.clone();
                    let root = repo_info.root.clone();
                    let files = files.clone();
                    move || git.stage_files(&root, &files)
                })
                .await
                {
                    sender
                        .send_completed(OperationResult::Failure(OperationFailure::Git(
                            GitFailure::at(GitStep::Stage, e).after_commits(i),
                        )))
                        .await;
                    return;
                }

                // Commit — clone message for the closure, keep original for the event
                let msg = message.clone();
                match blocking_git("commit", {
                    let git = git.clone();
                    let root = repo_info.root.clone();
                    let files = files.clone();
                    move || git.commit(&root, &files, &msg)
                })
                .await
                {
                    Ok(commit_id) => {
                        let package_name = extract_package_name_from_message(&message)
                            .unwrap_or(&message)
                            .to_string();
                        sender
                            .send(PackageEvent::SyncCommitCreated {
                                operation_info: sender.operation_info(),
                                package_name,
                                message: format!("{commit_id} {message}"),
                                files,
                            })
                            .await;
                    }
                    Err(e) => {
                        sender
                            .send_completed(OperationResult::Failure(OperationFailure::Git(
                                GitFailure::at(GitStep::Commit, e).after_commits(i),
                            )))
                            .await;
                        return;
                    }
                }
            }

            // Counted before the push, to include unpushed commits made earlier.
            let (push_remote, ahead_before_push) = blocking_git("status", {
                let git = git.clone();
                let root = repo_info.root.clone();
                move || {
                    let push = git.push_destination(&root)?;
                    let ahead = push.unpushed(&git.upstream(&root)?).ok().flatten();
                    Ok((push.remote, ahead))
                }
            })
            .await
            .unwrap_or_default();

            // Push all commits
            let step = sender
                .send_waiting_progress(
                    total_steps,
                    total_steps,
                    Parts::new()
                        .text("Pushing to ")
                        .append(remote_label(push_remote.as_deref())),
                )
                .await;

            let pushed = blocking_git(crate::git::adapter::PUSH.label, {
                let git = git.clone();
                let root = repo_info.root.clone();
                move || git.push(&root)
            })
            .await;
            sender.send_step_ended(step, git_ending(&pushed)).await;
            if let Err(e) = pushed {
                sender
                    .send_completed(OperationResult::Failure(OperationFailure::Git(
                        GitFailure::at(GitStep::Push, e),
                    )))
                    .await;
                return;
            }

            sender
                .send_completed(OperationResult::Success(
                    OperationSuccess::SyncPushComplete {
                        commits_pushed: ahead_before_push,
                        steps_completed: StepCount::new(total_steps, total_steps),
                    },
                ))
                .await;
        })
    }

    async fn pull(&self) -> EventStream {
        let refusal = self.sudo_policy.refusal(WriteScope::Repository);
        let git = self.git.clone();
        let config = self.config.clone();

        Self::create_event_stream(move |tx| async move {
            let sender = EventSender::new_with_context(
                tx,
                OperationType::SyncPull,
                String::new(),
                config.environment().to_string(),
                OperationContext::default(),
            );

            sender.send_started().await;

            if let Some(refusal) = refusal {
                sender
                    .send_completed(OperationResult::Failure(OperationFailure::Privilege(
                        refusal,
                    )))
                    .await;
                return;
            }

            // Step 1: Discover repo
            let repo_info = match blocking_git("discover repository", {
                let git = git.clone();
                let dir = config.package_directory().to_path_buf();
                move || git.discover_repo(&dir)
            })
            .await
            {
                Ok(info) => info,
                Err(e) => {
                    sender
                        .send_completed(OperationResult::Failure(OperationFailure::Git(
                            GitFailure::at(GitStep::Discover, e),
                        )))
                        .await;
                    return;
                }
            };

            // Step 2: Refuse what the fetch and merge could not end well.
            // Unstaged changes are fine: git merge --ff-only refuses when one
            // would be overwritten. A staged change, a deletion included,
            // indicates an in-progress commit that shouldn't be disrupted. An
            // upstream that is gone here may be back on the remote, so only the
            // fetch below can refuse that.
            if let Err(e) = blocking_git("status", {
                let git = git.clone();
                let root = repo_info.root.clone();
                move || {
                    if git.repo_status(&root)?.has_staged_changes() {
                        return Err(GitSyncError::StagedChanges);
                    }
                    git.upstream(&root)?.check_pullable()
                }
            })
            .await
            {
                sender
                    .send_completed(OperationResult::Failure(OperationFailure::Git(
                        GitFailure::at(GitStep::CheckStatus, e),
                    )))
                    .await;
                return;
            }

            // Step 3: Fetch
            let step = sender
                .send_waiting_progress(
                    1,
                    3,
                    Parts::new().text("Fetching from ").append(remote_label(
                        repo_info.pulls_from.as_ref().map(|from| &*from.remote),
                    )),
                )
                .await;
            let fetched = blocking_git(crate::git::adapter::FETCH.label, {
                let git = git.clone();
                let root = repo_info.root.clone();
                move || git.fetch(&root)
            })
            .await;
            sender.send_step_ended(step, git_ending(&fetched)).await;
            match fetched {
                Ok(Fetched::Found) => {}
                Ok(Fetched::OnlyKeptCommits(gone)) => {
                    sender.send_warning(gone.parts()).await;
                }
                Err(e) => {
                    sender
                        .send_completed(OperationResult::Failure(OperationFailure::Git(
                            GitFailure::at(GitStep::Fetch, e),
                        )))
                        .await;
                    return;
                }
            }

            // Step 4: Fast-forward merge
            // A local `git merge --ff-only`: nothing outside selfie is waited on.
            sender
                .send_progress(2, 3, StepKind::Local, "Merging remote changes")
                .await;
            match blocking_git("fast-forward", {
                let git = git.clone();
                let root = repo_info.root.clone();
                move || git.fast_forward(&root)
            })
            .await
            {
                Ok(FastForwardResult::AlreadyUpToDate) => {
                    sender
                        .send_completed(OperationResult::Success(
                            OperationSuccess::SyncPullUpToDate {
                                steps_completed: StepCount::new(3, 3),
                            },
                        ))
                        .await;
                }
                Ok(FastForwardResult::Advanced {
                    from,
                    to,
                    commit_count,
                }) => {
                    // Diff old HEAD vs new HEAD to see what changed
                    let changed_files = match blocking_git(crate::git::adapter::DIFF_NAME_STATUS, {
                        let git = git.clone();
                        let root = repo_info.root.clone();
                        move || git.diff_commits(&root, &from, &to)
                    })
                    .await
                    {
                        Ok(files) => files,
                        Err(e) => {
                            sender
                                .send_warning(
                                    Parts::new()
                                        .text("Failed to compute diff: ")
                                        .append(e.parts())
                                        .text(". Change summary may be incomplete."),
                                )
                                .await;
                            Vec::new()
                        }
                    };

                    // One read of the spec directories for both consumers.
                    let owners = SpecDirectories::resolve(
                        &crate::fs::RealFileSystem,
                        &repo_info.root,
                        config.package_directory(),
                        &config.dotfiles_directory(),
                    )
                    .read()
                    .owners(changed_files.iter().map(|file| file.path.as_path()));

                    let (packages_updated, packages_added, packages_removed) =
                        categorize_pull_changes(&changed_files, &owners);

                    if has_dotfile_changes(&changed_files, &owners, &packages_removed) {
                        sender
                            .send_warning(sources_changed(config.global_options()))
                            .await;
                    }

                    sender
                        .send_completed(OperationResult::Success(
                            OperationSuccess::SyncPullComplete {
                                commits_pulled: commit_count,
                                packages_updated,
                                packages_added,
                                packages_removed,
                                steps_completed: StepCount::new(3, 3),
                            },
                        ))
                        .await;
                }
                Ok(FastForwardResult::Diverged) => {
                    sender
                        .send_completed(OperationResult::Failure(OperationFailure::Git(
                            GitFailure::at(GitStep::FastForward, GitSyncError::Diverged),
                        )))
                        .await;
                }
                Err(e) => {
                    sender
                        .send_completed(OperationResult::Failure(OperationFailure::Git(
                            GitFailure::at(GitStep::FastForward, e),
                        )))
                        .await;
                }
            }
        })
    }
}

// ─── File grouping and commit message generation ─────────────────────────────

// Both flavors leave the package unresolvable, but only one destroys a file, so
// the refusals do not say the same thing. Two capitalizations of one file name
// cannot both survive a checkout on a case-insensitive file system; two
// extensions can, and telling someone their `.yml`/`.yaml` pair will be
// discarded sends them looking for a difference that is not there.
fn name_collision_message(names: &[String]) -> crate::parts::Message {
    use crate::parts::Parts;

    let mut folded: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
    folded.sort();
    let capitalization_differs = folded.windows(2).any(|pair| pair[0] == pair[1]);

    let joined = Parts::joined(names, " and ", |name| Parts::new().name(name.as_str()));

    if capitalization_differs {
        joined.text(
            " fold to one package name, and checking this out on a case-insensitive file \
             system discards one of them. Rename all but one before pushing.",
        )
    } else {
        joined.text(
            " name the same package under different extensions, so no command can resolve \
             it. Rename or remove all but one before pushing.",
        )
    }
    .into()
}

/// Validate all changed YAML package files in the spec directories `specs` lists,
/// returning [`SyncError::ValidationFailed`] if any have errors.
///
/// Only non-deleted specs in the package or dotfiles directory are validated —
/// deleted files are obviously not parseable, and neither a dotfile source nor
/// YAML belonging to some other tool has this schema to validate against. A
/// spec in the dotfiles directory is validated as a standalone dotfile spec.
///
/// Informational notices are excluded. This is a gate on pushing, and an `Info`
/// issue is by definition not a defect — a package with a provider-sourced
/// dotfile always carries one, so counting it here would block `sync push` for
/// every correct package that uses the feature.
///
/// The failures [`SyncError::ValidationFailed`] carries are one group per file,
/// sorted by path. A file git and the spec directory spell differently, as on a
/// case-insensitive volume, is one group under the directory's spelling.
fn validate_changes_against<F: crate::fs::FileSystem + ?Sized>(
    fs: &F,
    specs: &SpecListing,
    changes: &[PathChange],
    environment: &str,
) -> Result<(), SyncError> {
    use super::port::{PackageValidationFailure, PackageValidationIssue, PushIssueCategory};

    let mut failures: Vec<PackageValidationFailure> = Vec::new();

    let repo_root = &specs.directories.repo_root;
    let table = &specs.table;

    // Only a spec by its place is parsed as one. Anything else ending in `.yml`
    // belongs to someone else -- a CI workflow, a linter config, a Compose file --
    // and parsing it as a package refuses the push over fields it was never going to
    // have. A dotfiles spec whose name a package spec claims is one deploy does not
    // use, so it is not checked, as validate skips it.
    let owners = specs.owners([]);
    let spec_origin = |path: &Path| match owners.of(path) {
        Owner::Spec {
            origin: crate::package::SpecOrigin::DotfilesDirectory,
            package,
        } if table.is_set_aside(&package) => None,
        Owner::Spec { origin, .. } => Some(origin),
        Owner::Source { .. } | Owner::Ungrouped => None,
    };

    // The spec directories are scanned whether or not a spec in them changed. A
    // collision is a property of a directory, not of any one file, so the
    // per-file loop below cannot see it: each colliding file is individually
    // valid, and a push carrying nothing but dotfile sources touches none of
    // them. Refusing the push is the only place the damage can still be
    // prevented, since the machine that loses a spec is the one that pulls.
    // Scanning the repo root instead would report two unrelated YAML files as one
    // package.
    for (_name, files) in table.ambiguous() {
        // Refused whether or not its files deploy anything, since the machine that
        // pulls cannot resolve the name either way.
        let names: Vec<String> = files
            .iter()
            .filter_map(|file| file.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        let relative = files[0].strip_prefix(repo_root).unwrap_or(&files[0]);
        failures.push(PackageValidationFailure {
            path: relative.to_path_buf(),
            issues: vec![PackageValidationIssue {
                level: crate::validation::ValidationLevel::Error,
                category: PushIssueCategory::NameCollision,
                field: "-".to_string(),
                message: name_collision_message(&names).into(),
                location: None,
                suggestion: None,
            }],
        });
    }

    // Asked only when a spec changed, since only a changed spec is refused for it.
    let changes_a_spec = changes
        .iter()
        .any(|change| change.kind != ChangeType::Deleted && spec_origin(&change.path).is_some());
    let across = if changes_a_spec {
        collisions_across(fs, specs, environment)
    } else {
        std::collections::BTreeMap::new()
    };

    // `validated` holds the files already validated. Two changes that name one
    // file, such as two spellings on a case-insensitive volume, validate it
    // once, so its issues are never listed twice.
    let mut validated = std::collections::HashSet::new();
    for PathChange { path, kind, .. } in changes {
        if *kind == ChangeType::Deleted {
            continue;
        }
        let Some(origin) = spec_origin(path) else {
            continue;
        };

        let abs_path = repo_root.join(path);
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(crate::package::spec_name_from_file_name);
        // The listed file that is this file. Failures are reported under it, so
        // git's spelling and the directory's spelling of one file on a
        // case-insensitive volume give one group, as the collision above is
        // reported under the directory's.
        let listed = name
            .as_deref()
            .and_then(|name| table.listed_as(fs, origin, name, &abs_path));
        let reported = listed.unwrap_or(&abs_path);
        if !validated.insert(reported.clone()) {
            continue;
        }
        let path_buf = reported
            .strip_prefix(repo_root)
            .unwrap_or(reported)
            .to_path_buf();

        let package = match load_spec(fs, &abs_path, origin) {
            Ok(package) => package,
            Err(issue) => {
                failures.push(PackageValidationFailure {
                    path: path_buf,
                    issues: vec![issue],
                });
                continue;
            }
        };

        let result = package.validate_on(fs, environment);
        let issues: Vec<PackageValidationIssue> = result
            .issues()
            .all_issues()
            .iter()
            .filter_map(push_issue)
            .collect();

        // The same question deploy asks, so a push cannot ship a file the machine
        // receiving it will refuse. Asked here rather than read off a severity: a
        // level says how bad a file is, and what push needs to know is whether it
        // will deploy.
        //
        let mut issues = issues;
        if let Some(refusal) = package.spec_refusal(environment) {
            issues.extend(deploy_refusal_issue(&refusal, &issues));
        }
        // A changed spec deploying a file another spec deploys would be refused
        // with it on the machine that pulls. Only a changed spec is refused here: a
        // collision between two unchanged specs is not this push's to block.
        // Matched through the listed file, so a change spelled differently from
        // it still finds its collisions. Only a used file has any.
        if let Some(found) = listed.and_then(|file| across.get(file)) {
            issues.extend(found.iter().filter_map(push_issue));
        }

        if !issues.is_empty() {
            failures.push(PackageValidationFailure {
                path: path_buf,
                issues,
            });
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        // Collision entries are pushed ahead of the changed files, so this sort
        // interleaves them by path. It is stable so that a collision's issue stays
        // ahead of the issues of a changed file at the same path.
        failures.sort_by(|a, b| a.path.cmp(&b.path));
        // One group per path: a collision is reported at the first of its files,
        // which can also be a changed spec with errors of its own.
        let failures = failures.into_iter().fold(
            Vec::<PackageValidationFailure>::new(),
            |mut merged, failure| {
                match merged.last_mut() {
                    Some(last) if last.path == failure.path => last.issues.extend(failure.issues),
                    _ => merged.push(failure),
                }
                merged
            },
        );
        Err(SyncError::ValidationFailed { failures })
    }
}

// Deploy's refusal as a push issue, unless the validator already reported every
// problem in it. Rules that reach push as validation errors arrive twice
// otherwise, once in the validator's words and once in deploy's, and a reader
// cannot tell that both name one problem.
//
// Matched on the field each problem sits at, not on wording: the two describe
// one key differently (the validator gives the anchor advice as a suggestion),
// and a refusal covering several keys has no single validator message to match.
fn deploy_refusal_issue(
    refusal: &crate::package::SpecRefusal,
    issues: &[super::port::PackageValidationIssue],
) -> Option<super::port::PackageValidationIssue> {
    let reported = |field: &String| {
        issues.iter().any(|issue| {
            issue.level == crate::validation::ValidationLevel::Error && issue.field == *field
        })
    };
    // Per reason, so a reason the validator already reported is left out while
    // one it did not is still said.
    let unreported = refusal.retain(|reason| !reason.fields().iter().all(reported))?;
    Some(super::port::PackageValidationIssue {
        level: crate::validation::ValidationLevel::Error,
        category: super::port::PushIssueCategory::DeployRefusal,
        field: "-".to_string(),
        message: crate::parts::Message::from(
            crate::parts::Parts::new()
                .text("'selfie dotfiles deploy' would refuse this package: ")
                .append(crate::parts::Composed::parts(&unreported)),
        )
        .into(),
        location: None,
        // A refusal carries its remedy in its message.
        suggestion: None,
    })
}

/// The warning that `changes` are left out for `reason`, if there are any.
fn leave_out(
    reason: LeftOutReason,
    changes: impl IntoIterator<Item = PathChange>,
) -> Option<PushWarning> {
    let paths: Vec<PathBuf> = changes.into_iter().map(|change| change.path).collect();
    (!paths.is_empty()).then_some(PushWarning::LeftOut(LeftOut { reason, paths }))
}

/// Whether one of two paths is above the other, so that git cannot hold both.
fn one_replaces(one: &Path, other: &Path) -> bool {
    one != other && (one.starts_with(other) || other.starts_with(one))
}

/// Each of `changes` with the owner whose commit it goes in.
// git cannot hold a file beside a directory of the same name. An added path that is
// above or below a deleted one replaces it, so the commit of the deletion takes it,
// whatever owns it by its place.
fn with_owners(changes: Vec<PathChange>, owners: &Owners) -> Vec<(Owner, PathChange)> {
    let deleted: Vec<PathBuf> = changes
        .iter()
        .filter(|change| change.kind == ChangeType::Deleted)
        .map(|change| change.path.clone())
        .collect();
    let owner = |change: &PathChange| {
        let replaced = deleted
            .iter()
            .find(|path| change.kind == ChangeType::Added && one_replaces(path, &change.path));
        match replaced.map(|path| owners.of(path)) {
            None => owners.of(&change.path),
            Some(Owner::Spec { package, .. } | Owner::Source { package }) => {
                Owner::Source { package }
            }
            Some(Owner::Ungrouped) => Owner::Ungrouped,
        }
    };
    changes
        .into_iter()
        .map(|change| (owner(&change), change))
        .collect()
}

/// The commits a push in `mode` makes of `changes`. Those no package owns go in a
/// commit of their own.
fn propose_commits(changes: Vec<(Owner, PathChange)>, mode: &PushMode) -> Vec<PendingCommit> {
    let mut groups: BTreeMap<String, PackageChanges> = BTreeMap::new();
    let mut ungrouped: Vec<PathChange> = Vec::new();

    for (owner, change) in changes {
        match owner {
            Owner::Spec { package, .. } => groups.entry(package).or_default().spec.push(change),
            Owner::Source { package } => groups.entry(package).or_default().sources.push(change),
            Owner::Ungrouped => ungrouped.push(change),
        }
    }

    match mode {
        PushMode::Batch { message } => {
            let files: Vec<PathChange> = groups
                .into_values()
                .flat_map(PackageChanges::into_files)
                .chain(ungrouped)
                .collect();
            let message = message
                .clone()
                .unwrap_or_else(|| generate_batch_message(&files));
            (!files.is_empty())
                .then_some(PendingCommit {
                    name: "all".to_string(),
                    message,
                    files,
                })
                .into_iter()
                .collect()
        }
        PushMode::PerPackage => {
            let mut commits: Vec<PendingCommit> = groups
                .into_iter()
                .map(|(name, changes)| PendingCommit {
                    message: generate_commit_message(&name, &changes),
                    name,
                    files: changes.into_files(),
                })
                .collect();
            if !ungrouped.is_empty() {
                commits.push(PendingCommit {
                    name: "housekeeping".to_string(),
                    message: "chore: update miscellaneous files".to_string(),
                    files: ungrouped,
                });
            }
            commits
        }
    }
}

/// The paths of those of `changes` whose content a commit can send.
// A file removed from the index is still on disk, and neither its removal nor a push
// that leaves it out sends what is in it.
fn sent_paths(changes: &[PathChange]) -> impl Iterator<Item = &PathBuf> {
    let sent = changes.iter().filter(|change| change.sends_content());
    sent.map(|change| &change.path)
}

/// The warnings about the files of `commits` that a private entry copies.
fn private_warnings<F: crate::fs::FileSystem>(
    fs: &F,
    environment: &str,
    specs: &SpecListing,
    commits: &[PendingCommit],
) -> Vec<PushWarning> {
    let PrivateFiles { files, unread } = specs.private_among(
        fs,
        environment,
        commits.iter().flat_map(|commit| sent_paths(&commit.files)),
    );
    // One warning for the files of private entries, and one for each reason to refuse.
    let mut grouped: Vec<(PrivateBecause, Vec<PathBuf>)> = Vec::new();
    for PrivateFile { path, because } in files {
        match grouped.iter_mut().find(|(known, _)| *known == because) {
            Some((_, paths)) => paths.push(path),
            None => grouped.push((because, vec![path])),
        }
    }
    grouped
        .into_iter()
        .map(|(because, files)| PushWarning::Private { files, because })
        .chain(unread.map(PushWarning::UnreadSpecs))
        .collect()
}

// The warning that a pull changed dotfile sources, naming the deploy to run.
fn sources_changed(options: &GlobalOptions) -> Message {
    // An option's value can hold single quotes of its own once it is quoted for a
    // shell, so a command repeating one stands between backticks.
    let mark = if options.is_empty() { "'" } else { "`" };
    Parts::new()
        .text("Dotfile sources changed — run ")
        .text(mark)
        .command(SuggestedCommand::deploy_all(options))
        .text(mark)
        .text(" to deploy updates")
        .into()
}

/// Whether a pull changed a dotfile source of a package that is still there, so that
/// a deployed copy can be out of date. `removed` names the packages the pull removed.
fn has_dotfile_changes(
    changed_files: &[crate::git::ChangedFile],
    owners: &Owners,
    removed: &[String],
) -> bool {
    changed_files.iter().any(|file| {
        matches!(owners.of(&file.path), Owner::Source { package } if !removed.contains(&package))
    })
}

/// Which package a path in the repository belongs to, by where it is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Owner {
    /// The path is the spec of `package`, in the directory `origin` names.
    Spec {
        package: String,
        origin: crate::package::SpecOrigin,
    },
    /// The path is a dotfile source of `package`.
    Source { package: String },
    /// No package owns the path.
    Ungrouped,
}

/// The one answer to which package a path belongs to, from [`SpecListing::owners`].
struct Owners {
    directories: SpecDirectories,
    /// The folded names of the specs in the package directory.
    packages: BTreeSet<String>,
    /// The folded names of the specs in the dotfiles directory.
    dotfiles: BTreeSet<String>,
}

impl Owners {
    /// The owner of `path`, which is relative to the repository root. The package is
    /// named by its folded name.
    ///
    /// Directly in a spec directory, a file with a spec's name is that spec. Below
    /// one, a file at any depth is a source of the package whose spec, in that same
    /// spec directory, has the name of the first directory on the way to it.
    // The place alone decides, not the extension: `lazygit/config.yml` is a source,
    // and read as a spec it would invent a package called `config`. The same spec
    // directory is asked for the name, because a `source` is relative to its spec's
    // directory and cannot climb out of it.
    fn of(&self, path: &Path) -> Owner {
        let Some((origin, below)) = self.directories.place(path) else {
            return Owner::Ungrouped;
        };
        if let Some((package, origin)) = self.directories.spec_at(path) {
            return Owner::Spec { package, origin };
        }
        let mut components = below.components();
        let first = components
            .next()
            .and_then(|component| component.as_os_str().to_str());
        let (Some(first), Some(_)) = (first, components.next()) else {
            return Owner::Ungrouped;
        };
        let names = match origin {
            crate::package::SpecOrigin::DotfilesDirectory => &self.dotfiles,
            _ => &self.packages,
        };
        let package = first.to_lowercase();
        if names.contains(&package) {
            Owner::Source { package }
        } else {
            Owner::Ungrouped
        }
    }
}

/// The changes to one package's files.
#[derive(Debug, Default)]
struct PackageChanges {
    /// To its spec. There are two when a spec changed its spelling or directory.
    spec: Vec<PathChange>,
    /// To its dotfile sources.
    sources: Vec<PathChange>,
}

impl PackageChanges {
    /// Every change, the spec's first.
    fn into_files(self) -> Vec<PathChange> {
        self.spec.into_iter().chain(self.sources).collect()
    }
}

/// Generate a conventional commit message for a package's changes.
fn generate_commit_message(name: &str, changes: &PackageChanges) -> String {
    let PackageChanges { spec, sources } = changes;
    let has_yaml_changes = !spec.is_empty();
    let has_non_yaml_changes = !sources.is_empty();
    let has_new_yaml = spec.iter().any(|c| c.kind == ChangeType::Added);
    let has_deleted_yaml = spec.iter().any(|c| c.kind == ChangeType::Deleted);

    // One spelling of the spec removed and another added is a rename, as a
    // case-only rename is.
    if has_deleted_yaml && has_new_yaml && !has_non_yaml_changes {
        return format!("chore({name}): rename package spec");
    }

    if has_deleted_yaml && !has_non_yaml_changes {
        return format!("chore({name}): remove package spec");
    }

    // A package removed whole: its spec and every other file of the group gone.
    let mut all = spec.iter().chain(sources);
    if has_deleted_yaml && all.all(|c| c.kind == ChangeType::Deleted) {
        return format!("chore({name}): remove spec and dotfiles");
    }

    // The spec removed while some of its dotfile sources are still edited.
    if has_deleted_yaml && !has_new_yaml {
        return format!("chore({name}): remove spec, update dotfiles");
    }

    if has_new_yaml && !has_non_yaml_changes {
        return format!("feat({name}): add package spec");
    }

    if has_yaml_changes && has_non_yaml_changes {
        return format!("chore({name}): update spec and dotfiles");
    }

    if has_yaml_changes {
        return format!("chore({name}): update package spec");
    }

    // Only dotfile source changes
    format!("chore({name}): update dotfile")
}

/// Generate a batch commit message summarizing all changes.
fn generate_batch_message(entries: &[PathChange]) -> String {
    let count = entries.len();
    let label = crate::pluralize(count, "file", "files");
    format!("chore: update {count} {label}")
}

/// The collisions across specs among every spec `specs` lists that deploy would
/// use, keyed by the listed file each is an error on. A spec that does not load
/// takes no part.
fn collisions_across<F: crate::fs::FileSystem + ?Sized>(
    fs: &F,
    specs: &SpecListing,
    environment: &str,
) -> std::collections::BTreeMap<PathBuf, Vec<crate::validation::ValidationIssue>> {
    let packages: Vec<crate::package::Package> = specs
        .table
        .used_files()
        .filter_map(|(origin, file)| load_spec(fs, file, origin).ok())
        .collect();
    crate::package::validate::cross_spec_issues(&packages, environment)
}

/// The spec at `path`, read and parsed, its source set to `path` and `origin`,
/// or the issue that refuses it when it cannot be read or parsed.
fn load_spec<F: crate::fs::FileSystem + ?Sized>(
    fs: &F,
    path: &Path,
    origin: crate::package::SpecOrigin,
) -> Result<crate::package::Package, super::port::PackageValidationIssue> {
    use super::port::{PackageValidationIssue, PushIssueCategory};

    let refusal = |category, reason: Parts<'_>, location| PackageValidationIssue {
        level: crate::validation::ValidationLevel::Error,
        category,
        field: "-".to_string(),
        message: Message::from(reason).into(),
        location,
        suggestion: None,
    };
    let content = crate::package::repository::yaml::read_spec_file(fs, path)
        .map_err(|e| refusal(PushIssueCategory::FileError, e.parts(), None))?;
    // The location is its own field here, so the message does not repeat it.
    let mut package: crate::package::Package = crate::yaml::parse(&content).map_err(|e| {
        let reason = Parts::new().cause(e.unlocated());
        refusal(PushIssueCategory::ParseError, reason, e.location())
    })?;
    package.set_source(path.to_path_buf(), content, origin);
    Ok(package)
}

/// `issue` as a push reports it, or `None` for a level that does not block a
/// push.
fn push_issue(
    issue: &crate::validation::ValidationIssue,
) -> Option<super::port::PackageValidationIssue> {
    use crate::validation::ValidationLevel;

    // Exhaustive, with no wildcard, so a level added later fails the build here,
    // the one place that has to decide whether it blocks a push. A `!= Info`
    // filter would silently block every push on it.
    match issue.level() {
        ValidationLevel::Error | ValidationLevel::Warning => {}
        ValidationLevel::Info => return None,
    }
    Some(super::port::PackageValidationIssue {
        level: issue.level(),
        category: super::port::PushIssueCategory::Validation(issue.category()),
        field: issue.field().to_string(),
        message: issue.wording().clone(),
        location: issue.location(),
        suggestion: issue.suggestion().cloned(),
    })
}

/// The spec directories a push carries, and the name table of what is in them.
struct SpecListing {
    directories: SpecDirectories,
    table: crate::package::collect::NameTable<PathBuf>,
}

/// The changed files that private entries copy, and what may be missing from them.
struct PrivateFiles {
    files: Vec<PrivateFile>,
    /// The specs selfie could not read in full, when some of the files could be theirs.
    unread: Option<UnreadSpecs>,
}

impl SpecListing {
    /// Those of `files`, relative to the repository's root, that a private entry of
    /// any spec copies, in any environment, and the specs that could not say.
    // A symlink is not one: git commits where it points and not the content there. Nor
    // is a file that cannot be resolved, such as a deleted one, which has no content to
    // commit.
    //
    // git keeps no more of a mode than the execute bit, so a checkout leaves the
    // repository's copy at the umask's mode. The target of an entry that concerns
    // `environment` still tells that the file is locked down. That of another, such as a
    // shared one it overrides, says nothing about the file.
    fn private_among<'a, F: crate::fs::FileSystem>(
        &self,
        fs: &F,
        environment: &str,
        files: impl Iterator<Item = &'a PathBuf>,
    ) -> PrivateFiles {
        use crate::{
            fs::{deploy_target, target::repository_path},
            package::{ModesOnDisk, SpecOrigin},
        };

        let mut files = files.peekable();
        if files.peek().is_none() {
            return PrivateFiles {
                files: Vec::new(),
                unread: None,
            };
        }

        let SpecDirectories { repo_root, .. } = &self.directories;
        let mut private = std::collections::HashMap::new();
        let mut unread = Vec::new();
        // Every file, not only those deploy uses: which of several files claiming one
        // name is meant is unknown.
        for name in self.table.names() {
            for origin in [SpecOrigin::PackageDirectory, SpecOrigin::DotfilesDirectory] {
                for file in self.table.files(origin, name) {
                    let Ok(package) = load_spec(fs, file, origin) else {
                        unread.push(file.clone());
                        continue;
                    };
                    // A misspelled key above the entries can hide some of them.
                    if package.untrusted_keys_refusal().is_some() {
                        unread.push(file.clone());
                    }
                    let directory = file.parent().unwrap_or(repo_root);
                    let set_aside =
                        origin == SpecOrigin::DotfilesDirectory && self.table.is_set_aside(name);
                    let concerning = if set_aside {
                        Vec::new()
                    } else {
                        package.entries_concerning(fs, environment)
                    };
                    for scoped in package.scoped_entries() {
                        let Some(source) = scoped.entry.copied_file() else {
                            continue;
                        };
                        let Ok(path) = fs.canonicalize(&directory.join(source.as_path())) else {
                            continue;
                        };
                        let target = concerning
                            .iter()
                            .any(|entry| entry.is(&scoped))
                            .then(|| deploy_target(fs, scoped.entry.target().as_written()).ok())
                            .flatten();
                        let on_disk = ModesOnDisk {
                            target: target.and_then(|target| fs.target_mode(&target).ok()),
                            repository: fs.target_mode(&repository_path(&path)).ok(),
                        };
                        let Some(because) = scoped.entry.private_because(on_disk) else {
                            continue;
                        };
                        // Of two entries' reasons, the plainer one is named: a mode in the
                        // spec, then one on disk, then a refusal.
                        let known = private.get(&path);
                        let plainer = match because {
                            PrivateBecause::OwnerOnlyMode => true,
                            PrivateBecause::OwnerOnlyOnDisk => {
                                known != Some(&PrivateBecause::OwnerOnlyMode)
                            }
                            PrivateBecause::RunsCommands | PrivateBecause::Refused(_) => {
                                known.is_none()
                            }
                        };
                        if plainer {
                            private.insert(path, because);
                        }
                    }
                }
            }
        }

        let mut named = Vec::new();
        let mut unplaced = Vec::new();
        for file in files {
            let path = repo_root.join(file);
            let link = fs.symlink_refusal(&repository_path(&path));
            let Ok(resolved) = fs.canonicalize(&path) else {
                continue;
            };
            if link.is_some() {
                continue;
            }
            match private.get(&resolved) {
                Some(because) => named.push(PrivateFile {
                    path: file.clone(),
                    because: because.clone(),
                }),
                None if self.directories.spec_at(file).is_none() => unplaced.push(path),
                None => {}
            }
        }
        // Deploy refuses a source that resolves outside its spec's directory, so a spec
        // not read in full matters only to a changed file below it.
        unread.retain(|spec| {
            spec.parent()
                .is_some_and(|directory| unplaced.iter().any(|file| file.starts_with(directory)))
        });
        let unread = unread
            .iter()
            .map(|spec| spec.strip_prefix(repo_root).unwrap_or(spec).to_path_buf())
            .collect();
        PrivateFiles {
            files: named,
            unread: UnreadSpecs::of(unread),
        }
    }

    /// Who owns each path, by the specs listed and those `changed` names, which are
    /// relative to the repository root. A spec that is gone from disk counts when it
    /// is among `changed`, so a package removed whole still owns its files.
    fn owners<'p>(&self, changed: impl IntoIterator<Item = &'p Path>) -> Owners {
        use crate::package::SpecOrigin;

        let names = |claims: Vec<&str>| claims.into_iter().map(str::to_string).collect();
        let mut owners = Owners {
            directories: self.directories.clone(),
            packages: names(self.table.package_claims().map(|(name, ..)| name).collect()),
            dotfiles: names(
                self.table
                    .dotfiles_claims()
                    .map(|(name, ..)| name)
                    .collect(),
            ),
        };
        for path in changed {
            match owners.of(path) {
                Owner::Spec {
                    package,
                    origin: SpecOrigin::DotfilesDirectory,
                } => owners.dotfiles.insert(package),
                Owner::Spec { package, .. } => owners.packages.insert(package),
                Owner::Source { .. } | Owner::Ungrouped => false,
            };
        }
        owners
    }
}

/// The directories a push carries specs from, resolved.
#[derive(Debug, Clone)]
struct SpecDirectories {
    repo_root: PathBuf,
    package_dir: PathBuf,
    /// The dotfiles directory, when it is another directory inside the
    /// repository. One outside it holds nothing a push carries, and one that is
    /// the package directory holds package specs.
    dotfiles_dir: Option<PathBuf>,
}

impl SpecDirectories {
    /// The deepest spec directory containing `path`, which is relative to the
    /// repository root, and the path below it. `None` outside both.
    fn place(&self, path: &Path) -> Option<(crate::package::SpecOrigin, PathBuf)> {
        use crate::package::SpecOrigin;

        let full = self.repo_root.join(path);
        [
            (SpecOrigin::PackageDirectory, Some(&self.package_dir)),
            (SpecOrigin::DotfilesDirectory, self.dotfiles_dir.as_ref()),
        ]
        .into_iter()
        .filter_map(|(origin, dir)| Some((origin, full.strip_prefix(dir?).ok()?.to_path_buf())))
        .min_by_key(|(_, below)| below.components().count())
    }

    /// The folded name of the spec that `path`, which is relative to the repository
    /// root, is by its name and place, and which directory holds it.
    fn spec_at(&self, path: &Path) -> Option<(String, crate::package::SpecOrigin)> {
        let (origin, below) = self.place(path)?;
        let name = below.to_str().filter(|_| below.components().count() == 1)?;
        Some((crate::package::spec_name_from_file_name(name)?, origin))
    }

    /// Read each directory once, into the name table every check of a push asks.
    fn read(self) -> SpecListing {
        let dotfiles = self
            .dotfiles_dir
            .as_deref()
            .map(spec_files_in)
            .unwrap_or_default();
        let table = crate::package::collect::NameTable::of(
            spec_files_in(&self.package_dir),
            dotfiles,
            |path: &PathBuf| path.file_name().and_then(|name| name.to_str()),
        );
        SpecListing {
            directories: self,
            table,
        }
    }

    fn resolve<F: crate::fs::FileSystem + ?Sized>(
        fs: &F,
        repo_root: &Path,
        package_dir: &Path,
        dotfiles_dir: &Path,
    ) -> Self {
        // Every path is resolved before any is compared. They arrive by different
        // routes -- the git adapter canonicalizes the root it discovers, while a
        // package directory is kept as written, symlinks and all -- so one
        // symlinked path, or a `/tmp` that resolves to `/private/tmp`, makes the
        // same directory compare unequal to itself, and the per-file gate,
        // credential egress included, stops running.
        let resolve = |path: &Path| fs.canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let repo_root = resolve(repo_root);
        let identity = |path: &Path| fs.identity(path).ok();
        // Resolving links does not unify every alias: a path through a macOS
        // firmlink or a Linux bind mount stays apart from the repo root's. A
        // directory with an ancestor that is the repo root by identity is
        // respelled below the root, so every later comparison sees one spelling.
        let root = identity(&repo_root);
        let respell = |dir: PathBuf| {
            if dir.starts_with(&repo_root) || root.is_none() {
                return dir;
            }
            let below = dir
                .ancestors()
                .find(|ancestor| identity(ancestor) == root)
                .and_then(|ancestor| dir.strip_prefix(ancestor).ok())
                .map(|below| repo_root.join(below));
            below.unwrap_or(dir)
        };
        let package_dir = respell(resolve(package_dir));
        let package_identity = identity(&package_dir);
        let same_as_packages = |dir: &PathBuf| match package_identity {
            Some(packages) => identity(dir) == Some(packages),
            None => *dir == package_dir,
        };
        let dotfiles_dir = Some(respell(resolve(dotfiles_dir)))
            .filter(|dir| !same_as_packages(dir) && dir.starts_with(&repo_root));
        Self {
            repo_root,
            package_dir,
            dotfiles_dir,
        }
    }
}

/// Every entry sitting directly in `spec_dir` whose name is valid UTF-8, or none
/// when the directory cannot be read.
fn spec_files_in(spec_dir: &Path) -> Vec<PathBuf> {
    // Reading the directory rather than probing `{name}.yml` and `{name}.yaml`.
    // Those two paths answer for one capitalization only, so a spec stored as
    // `Starship.YML` left `starship/starship.toml` unmatched on a
    // case-sensitive file system and matched on a case-insensitive one -- the
    // per-machine split that folding names exists to remove.
    //
    // An unreadable directory is not this check's business to report; the
    // per-file validation already fails on anything it cannot read.
    let Ok(entries) = std::fs::read_dir(spec_dir) else {
        return Vec::new();
    };

    entries
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some())
        .map(|entry| entry.path())
        .collect()
}

/// Extract the package name from a conventional commit message.
///
/// Parses `"feat(name): ..."` or `"chore(name): ..."` → `"name"`, and
/// returns `None` for a message with no parenthesized scope.
fn extract_package_name_from_message(message: &str) -> Option<&str> {
    let start = message.find('(')?;
    let end = message.find(')')?;
    (end > start).then(|| &message[start + 1..end])
}

// How a waiting step that ran a git network call ended. Sync is not
// cancelable, so a step either finished or failed.
fn git_ending<T, E>(result: &Result<T, E>) -> StepEnding {
    match result {
        Ok(_) => StepEnding::Succeeded,
        Err(_) => StepEnding::Failed,
    }
}

// The remote a fetch or push talks to, for its waiting step.
fn remote_label(name: Option<&str>) -> Parts<'_> {
    match name {
        Some(name) => Parts::new().text("remote '").name(name).text("'"),
        None => Parts::new().text("the remote"),
    }
}

// ─── Drift summary collection ────────────────────────────────────────────────

/// A drift event `sync status` passes on to its own caller.
#[derive(Debug)]
enum RelayedDriftEvent {
    Warning(crate::package::event::Warning),
    SkippedSpec {
        level: crate::validation::ValidationLevel,
        error: crate::package::port::PackageParseError,
    },
    PackagesRefused {
        kind: crate::package::event::RefusalKind,
        reason: crate::parts::Message,
        packages: Vec<crate::package::event::RefusedPackage>,
    },
    DotfileRefused {
        package: String,
        spec_target: String,
        refusal: crate::package::event::Refusal,
    },
}

/// What `sync status` takes from a drift check.
#[derive(Debug, Default)]
struct DriftSummary {
    /// The targets of entries never deployed.
    new_targets: Vec<String>,
    drifted_targets: Vec<DriftedTarget>,
    /// How many targets match with no record of a deploy.
    matches_not_recorded: usize,
    total_deployed: usize,
    refused_count: usize,
    /// How many relayed warnings named work the check could not complete.
    warned: usize,
    /// How many secret-bearing entries the check reported without verifying.
    unverified: usize,
    /// How many orphaned targets the check reported.
    orphan_count: usize,
    /// How many recorded targets the check could not judge for orphans.
    unjudged_count: usize,
    /// How the check scored, when it reported a result.
    outcome: Option<Outcome>,
    /// The failure message, when the check failed.
    error: Option<Message>,
    /// Why the check was canceled, when it was.
    ///
    /// Distinct from `error`: a canceled check did not fail, it did not finish, and
    /// its counts describe only what it reached.
    canceled: Option<crate::package::event::Cancellation>,
    /// Warnings, refused packages and entries, and skipped specs, in the order
    /// drift reported them.
    relayed: Vec<RelayedDriftEvent>,
}

/// Collect drift information from a DotfileService event stream.
///
/// A stream that ends without a `Completed` or `Canceled` event is summarized as
/// a failed check, never a clean one.
async fn collect_drift_summary(stream: EventStream) -> DriftSummary {
    use futures::StreamExt;

    let mut summary = DriftSummary::default();
    let mut finished = false;

    futures::pin_mut!(stream);
    while let Some(event) = stream.next().await {
        finished |= matches!(
            event,
            PackageEvent::Completed { .. } | PackageEvent::Canceled { .. }
        );
        match event {
            PackageEvent::DotfileDriftDetected {
                target,
                drift_type: Some(DriftType::New),
                ..
            } => summary.new_targets.push(target),
            PackageEvent::DotfileDriftDetected {
                drift_type: Some(DriftType::MatchesNotRecorded),
                ..
            } => summary.matches_not_recorded += 1,
            PackageEvent::DotfileDriftDetected {
                target,
                drift_type,
                mode,
                ..
            } => summary.drifted_targets.push(DriftedTarget {
                target,
                drift_type,
                mode,
            }),
            PackageEvent::Warning { warning, .. } => {
                summary.warned += 1;
                summary.relayed.push(RelayedDriftEvent::Warning(warning));
            }
            PackageEvent::SpecSkipped { level, error, .. } => {
                summary
                    .relayed
                    .push(RelayedDriftEvent::SkippedSpec { level, error });
            }
            // Each refused package counts as one warning: `warned` counts what the
            // check could not complete, and every refused package is one such gap.
            PackageEvent::PackagesRefused {
                kind,
                reason,
                packages,
                ..
            } => {
                summary.warned += packages.len();
                summary.relayed.push(RelayedDriftEvent::PackagesRefused {
                    kind,
                    reason,
                    packages,
                });
            }
            // A refused entry counts as one warning, as a refused package does.
            PackageEvent::DotfileRefused {
                package,
                spec_target,
                refusal,
                ..
            } => {
                summary.warned += 1;
                summary.relayed.push(RelayedDriftEvent::DotfileRefused {
                    package,
                    spec_target,
                    refusal,
                });
            }
            PackageEvent::Completed {
                result:
                    OperationResult::Success(
                        ref success @ OperationSuccess::DotfileDriftChecked {
                            total_count,
                            refused_count,
                            unverified_count,
                            orphan_count,
                            unjudged_count,
                            ..
                        },
                    ),
                ..
            } => {
                summary.total_deployed = total_count;
                summary.refused_count = refused_count;
                summary.unverified = unverified_count;
                summary.orphan_count = orphan_count;
                summary.unjudged_count = unjudged_count;
                summary.outcome = Some(success.outcome());
            }
            PackageEvent::Completed {
                result: OperationResult::Failure(failure),
                ..
            } => {
                summary.error = Some(failure.message());
                summary.outcome = Some(Outcome::Failed);
            }
            // Recorded rather than swallowed. Under the catch-all below, an
            // interrupted drift check left the summary at its defaults and the
            // caller went on to report zero drift and a successful completion
            // (found by Copilot on PR #185).
            PackageEvent::Canceled { reason, .. } => {
                summary.canceled = Some(reason);
            }
            // Names the specs already relayed as skipped and counted as refused,
            // so it is neither relayed nor counted again.
            PackageEvent::CollisionsUnchecked { .. } => {}
            // Progress events with nothing to collect. Anything that changes what
            // the summary says needs an arm of its own above.
            _ => {}
        }
    }

    // A stream that ends without saying how the check went, as it does when the
    // task running the check panics, is a check that failed, never a clean one.
    if !finished {
        summary.error = Some(
            Parts::new()
                .text("the drift check ended without reporting a result")
                .into(),
        );
    }

    summary
}

// ─── Pull change categorization ──────────────────────────────────────────────

/// Categorize changed files from a pull into updated, added, and removed package
/// names, each package in one list.
///
/// A package is added or removed when its spec file is. Any other change to its
/// spec or to a dotfile source updates it.
fn categorize_pull_changes(
    changed_files: &[crate::git::ChangedFile],
    owners: &Owners,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    // Each package in the order git lists it, with what happened to its spec
    // files. There can be two: a spec that moved to another directory or changed
    // case is one removed and one added, and its package is still here.
    let mut packages: IndexMap<String, Vec<ChangeType>> = IndexMap::new();
    for file in changed_files {
        match owners.of(&file.path) {
            Owner::Spec { package, .. } => {
                packages.entry(package).or_default().push(file.change_type);
            }
            Owner::Source { package } => {
                packages.entry(package).or_default();
            }
            Owner::Ungrouped => {}
        }
    }

    let (mut updated, mut added, mut removed) = (Vec::new(), Vec::new(), Vec::new());
    for (name, spec) in packages {
        let every_spec_is = |kind| !spec.is_empty() && spec.iter().all(|change| *change == kind);
        if every_spec_is(ChangeType::Added) {
            added.push(name);
        } else if every_spec_is(ChangeType::Deleted) {
            removed.push(name);
        } else {
            updated.push(name);
        }
    }
    (updated, added, removed)
}

// The push gate over the spec directories at these paths, for tests that drive it
// one call at a time.
#[cfg(test)]
fn gate(
    repo_root: &Path,
    package_dir: &Path,
    dotfiles_dir: &Path,
    changes: &[PathChange],
    environment: &str,
) -> Result<(), SyncError> {
    validate_changes_against(
        &crate::fs::RealFileSystem,
        &SpecDirectories::resolve(
            &crate::fs::RealFileSystem,
            repo_root,
            package_dir,
            dotfiles_dir,
        )
        .read(),
        changes,
        environment,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // The deploy a pull offers repeats the options the run was given, between marks
    // that no quoted value ends.
    #[test]
    fn the_deploy_a_pull_offers_repeats_the_global_options() {
        let given = GlobalOptions::repeating(&crate::config::Overrides {
            package_directory: Some("my specs".into()),
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            sources_changed(&GlobalOptions::default()).to_string(),
            "Dotfile sources changed — run 'selfie dotfiles deploy' to deploy updates"
        );
        assert_eq!(
            sources_changed(&given).to_string(),
            "Dotfile sources changed — run `selfie --package-directory 'my specs' dotfiles \
             deploy` to deploy updates"
        );
    }

    // Who owns what in a repository whose root, `dir`, is the package directory, with
    // no dotfiles directory beside it.
    fn owners_in(dir: &Path) -> Owners {
        SpecDirectories::resolve(
            &crate::fs::RealFileSystem,
            dir,
            dir,
            Path::new("/nonexistent/dotfiles"),
        )
        .read()
        .owners([])
    }

    // ─── collect_drift_summary's verdict ─────────────────────────────────────

    fn op_info() -> crate::package::event::OperationInfo {
        crate::package::event::OperationInfo {
            id: uuid::Uuid::new_v4(),
            operation_type: OperationType::DotfileDrift,
            package_name: String::new(),
            environment: "test".to_string(),
            context: OperationContext::default(),
            timestamp: std::time::Instant::now(),
        }
    }

    fn drift_checked(drift: usize, orphan: usize, refused: usize) -> PackageEvent {
        PackageEvent::Completed {
            operation_info: op_info(),
            result: OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                new_count: 0,
                matches_not_recorded_count: 0,
                drift_count: drift,
                total_count: 2,
                refused_count: refused,
                unverified_count: 0,
                orphan_count: orphan,
                unjudged_count: 0,
                environment: "test".to_string(),
                steps_completed: StepCount::new(1, 1),
            }),
        }
    }

    // The summary carries the drift check's own verdict, and a check that failed
    // or reported nothing is Failed rather than left unset.
    #[tokio::test]
    async fn the_drift_summary_carries_the_checks_outcome() {
        let failed = PackageEvent::Completed {
            operation_info: op_info(),
            result: OperationResult::Failure(OperationFailure::DotfilesUnlisted),
        };
        let cases = [
            (
                "clean",
                vec![drift_checked(0, 0, 0)],
                Some(Outcome::Clean),
                0,
            ),
            (
                "orphan only",
                vec![drift_checked(0, 1, 0)],
                Some(Outcome::Found),
                1,
            ),
            (
                "refused",
                vec![drift_checked(0, 0, 1)],
                Some(Outcome::Failed),
                0,
            ),
            ("failed", vec![failed], Some(Outcome::Failed), 0),
            ("no result", vec![], None, 0),
        ];
        for (name, events, outcome, orphans) in cases {
            let summary = collect_drift_summary(Box::pin(futures::stream::iter(events))).await;
            assert_eq!(summary.outcome, outcome, "{name}");
            assert_eq!(summary.orphan_count, orphans, "{name}");
        }
    }

    // ─── ownership tests ─────────────────────────────────────────────────────

    // Create a temp dir with YAML spec files.
    fn repo_with_specs(specs: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().to_path_buf();
        for spec in specs {
            std::fs::write(root.join(spec), "name: test\n").unwrap();
        }
        (temp, root)
    }

    // A letter for the owner's kind and the package it names, `-` for none.
    fn owned(owners: &Owners, path: &str) -> String {
        owner_text(&owners.of(Path::new(path)))
    }

    fn owner_text(owner: &Owner) -> String {
        match owner {
            Owner::Spec { package, .. } => format!("spec {package}"),
            Owner::Source { package } => format!("source {package}"),
            Owner::Ungrouped => "-".to_string(),
        }
    }

    // Specs in `selfie/packages` and `selfie/dotfiles`, as a repository of dotfiles
    // with other things in it has them.
    #[test]
    fn a_paths_place_below_a_spec_directory_names_its_package() {
        let root = tempfile::tempdir().unwrap();
        let (packages, dotfiles) = (
            root.path().join("selfie/packages"),
            root.path().join("selfie/dotfiles"),
        );
        for (dir, specs) in [
            (
                &packages,
                &["Nvim.YML", "lua.yml", "lazygit.yaml", "selfie.yml"][..],
            ),
            (&dotfiles, &["gemrc.yml"]),
        ] {
            std::fs::create_dir_all(dir).unwrap();
            for spec in specs {
                std::fs::write(dir.join(spec), "name: x\n").unwrap();
            }
        }
        let gone = ["selfie/packages/gone.yml", "selfie/dotfiles/old.yml"];
        let owners = SpecDirectories::resolve(
            &crate::fs::RealFileSystem,
            root.path(),
            &packages,
            &dotfiles,
        )
        .read()
        .owners(gone.map(Path::new));

        for (path, owner) in [
            ("selfie/packages/Nvim.YML", "spec nvim"),
            ("selfie/packages/new.yml", "spec new"),
            ("selfie/packages/compose.yml", "spec compose"),
            ("selfie/dotfiles/gemrc.yml", "spec gemrc"),
            // A source sits at any depth, and only the first directory names it.
            ("selfie/packages/nvim/init.lua", "source nvim"),
            ("selfie/packages/Nvim/lua/init.lua", "source nvim"),
            ("selfie/packages/nvim/lua/plugins/ui.lua", "source nvim"),
            ("selfie/packages/lua/init.lua", "source lua"),
            ("selfie/packages/lazygit/config.yml", "source lazygit"),
            ("selfie/packages/lazygit/lazygit.yml", "source lazygit"),
            ("selfie/dotfiles/gemrc/conf/rc", "source gemrc"),
            // A spec the change set removes still names its sources.
            ("selfie/packages/gone/rc", "source gone"),
            ("selfie/dotfiles/old/rc", "source old"),
            // The first directory has to name a spec, in the same spec directory.
            ("selfie/packages/editors/nvim/init.lua", "-"),
            ("selfie/packages/misc/notes.yaml", "-"),
            ("selfie/packages/gemrc/rc", "-"),
            ("selfie/dotfiles/nvim/init.lua", "-"),
            ("selfie/packages/vimrc", "-"),
            ("selfie/packages/nvim", "-"),
            ("selfie/packages/.yml", "-"),
            // Nothing outside the spec directories is a package's, and no directory
            // above them is asked.
            ("README.md", "-"),
            ("nvim/init.lua", "-"),
            ("nvim.yml", "-"),
            (".github/workflows/ci.yml", "-"),
            ("selfie/notes.md", "-"),
        ] {
            assert_eq!(owned(&owners, path), owner, "{path}");
        }
    }

    // The package directory can be the repository's root, and the dotfiles directory
    // can be inside it. The deepest one containing a path decides.
    #[test]
    fn the_deepest_spec_directory_containing_a_path_decides() {
        let (root, packages) = repo_with_specs(&["bat.yml", "dotfiles.yml"]);
        let dotfiles = packages.join("dotfiles");
        std::fs::create_dir(&dotfiles).unwrap();
        std::fs::write(dotfiles.join("gemrc.yml"), "dotfiles: []\n").unwrap();
        let owners = SpecDirectories::resolve(
            &crate::fs::RealFileSystem,
            root.path(),
            &packages,
            &dotfiles,
        )
        .read()
        .owners([]);

        for (path, owner) in [
            ("bat.yml", "spec bat"),
            ("bat/themes/x", "source bat"),
            ("dotfiles/gemrc.yml", "spec gemrc"),
            ("dotfiles/gemrc/rc", "source gemrc"),
            ("dotfiles/bat/rc", "-"),
            ("README.md", "-"),
            (".github/workflows/ci.yml", "-"),
        ] {
            assert_eq!(owned(&owners, path), owner, "{path}");
        }
    }

    // A change to a nested source is announced on a pull, and one to a package the
    // pull removed is not: there is nothing of it to deploy.
    #[test]
    fn a_nested_dotfile_change_is_announced_unless_its_package_is_removed() {
        let (_temp, root) = repo_with_specs(&["nvim.yml"]);
        let changed = [crate::git::ChangedFile {
            path: PathBuf::from("nvim/lua/keys.lua"),
            change_type: ChangeType::Deleted,
        }];

        assert!(has_dotfile_changes(&changed, &owners_in(&root), &[]));
        assert!(!has_dotfile_changes(
            &changed,
            &owners_in(&root),
            &["nvim".to_string()]
        ));
    }

    // A YAML source is not announced as a new spec.
    #[test]
    fn a_yaml_source_is_a_dotfile_in_the_commit_message() {
        let changes = PackageChanges {
            spec: Vec::new(),
            sources: vec![PathChange::new(
                "lazygit/config.yml",
                ChangeType::Added,
                false,
            )],
        };
        assert_eq!(
            generate_commit_message("lazygit", &changes),
            "chore(lazygit): update dotfile"
        );
    }

    // ─── generate_commit_message tests ───────────────────────────────────────

    // The message for `entries`, those at the top being the spec.
    fn message_for(name: &str, entries: &[PathChange]) -> String {
        let (spec, sources) = entries
            .iter()
            .cloned()
            .partition(|change| change.path.components().count() == 1);
        generate_commit_message(name, &PackageChanges { spec, sources })
    }

    #[test]
    fn commit_message_new_yaml_only() {
        let entries = vec![crate::git::PathChange::new(
            "starship.yml",
            ChangeType::Added,
            false,
        )];
        assert_eq!(
            message_for("starship", &entries),
            "feat(starship): add package spec"
        );
    }

    #[test]
    fn commit_message_deleted_yaml() {
        let entries = vec![crate::git::PathChange::new(
            "old-tool.yml",
            ChangeType::Deleted,
            false,
        )];
        assert_eq!(
            message_for("old-tool", &entries),
            "chore(old-tool): remove package spec"
        );
    }

    // A spec removed with every dotfile source of its group is the package's
    // removal, not an update.
    #[test]
    fn commit_message_package_removed_whole() {
        let entries = vec![
            crate::git::PathChange::new("lazygit.yml", ChangeType::Deleted, false),
            crate::git::PathChange::new("lazygit/theme.toml", ChangeType::Deleted, false),
        ];
        assert_eq!(
            message_for("lazygit", &entries),
            "chore(lazygit): remove spec and dotfiles"
        );
    }

    // A spec removed beside an edited dotfile source says both.
    #[test]
    fn commit_message_spec_removed_dotfile_edited() {
        let entries = vec![
            crate::git::PathChange::new("alpha.yml", ChangeType::Deleted, false),
            crate::git::PathChange::new("alpha/rc", ChangeType::Modified, false),
        ];
        assert_eq!(
            message_for("alpha", &entries),
            "chore(alpha): remove spec, update dotfiles"
        );
    }

    // A spec removed under one spelling and added under another is renamed.
    #[test]
    fn commit_message_case_only_rename() {
        let entries = vec![
            crate::git::PathChange::new("Bat.yml", ChangeType::Added, true),
            crate::git::PathChange::new("bat.yml", ChangeType::Deleted, true),
        ];
        assert_eq!(
            message_for("bat", &entries),
            "chore(bat): rename package spec"
        );
    }

    #[test]
    fn commit_message_modified_yaml() {
        let entries = vec![crate::git::PathChange::new(
            "starship.yml",
            ChangeType::Modified,
            false,
        )];
        assert_eq!(
            message_for("starship", &entries),
            "chore(starship): update package spec"
        );
    }

    #[test]
    fn commit_message_dotfile_only() {
        let entries = vec![crate::git::PathChange::new(
            "starship/starship.toml",
            ChangeType::Modified,
            false,
        )];
        assert_eq!(
            message_for("starship", &entries),
            "chore(starship): update dotfile"
        );
    }

    #[test]
    fn commit_message_yaml_and_dotfile() {
        let entries = vec![
            crate::git::PathChange::new("starship.yml", ChangeType::Modified, false),
            crate::git::PathChange::new("starship/starship.toml", ChangeType::Modified, false),
        ];
        assert_eq!(
            message_for("starship", &entries),
            "chore(starship): update spec and dotfiles"
        );
    }

    // ─── generate_batch_message tests ────────────────────────────────────────

    #[test]
    fn batch_message_singular() {
        let entries = vec![crate::git::PathChange::new(
            "starship.yml",
            ChangeType::Modified,
            false,
        )];
        assert_eq!(generate_batch_message(&entries), "chore: update 1 file");
    }

    #[test]
    fn batch_message_plural() {
        let entries = vec![
            crate::git::PathChange::new("starship.yml", ChangeType::Modified, false),
            crate::git::PathChange::new("fnm.yml", ChangeType::Added, false),
        ];
        assert_eq!(generate_batch_message(&entries), "chore: update 2 files");
    }

    // ─── extract_package_name_from_message tests ─────────────────────────────

    #[test]
    fn extract_name_from_conventional_commit() {
        assert_eq!(
            extract_package_name_from_message("feat(starship): add package spec"),
            Some("starship")
        );
        assert_eq!(
            extract_package_name_from_message("chore(fnm): update dotfile"),
            Some("fnm")
        );
    }

    #[test]
    fn extract_name_fallback() {
        assert_eq!(extract_package_name_from_message("update stuff"), None);
    }

    // ─── categorize_pull_changes tests ───────────────────────────────────────

    #[test]
    fn categorize_groups_by_change_type() {
        use crate::git::{ChangeType, ChangedFile};

        let changed = vec![
            ChangedFile {
                path: PathBuf::from("starship.yml"),
                change_type: ChangeType::Modified,
            },
            ChangedFile {
                path: PathBuf::from("fnm.yml"),
                change_type: ChangeType::Added,
            },
            ChangedFile {
                path: PathBuf::from("old-tool.yml"),
                change_type: ChangeType::Deleted,
            },
        ];

        let temp = tempfile::TempDir::new().unwrap();
        let (updated, added, removed) = categorize_pull_changes(&changed, &owners_in(temp.path()));
        assert_eq!(updated, vec!["starship"]);
        assert_eq!(added, vec!["fnm"]);
        assert_eq!(removed, vec!["old-tool"]);
    }

    #[test]
    fn categorize_deduplicates_package_names() {
        use crate::git::{ChangeType, ChangedFile};

        let (_temp, root) = repo_with_specs(&["starship.yml"]);
        let changed = vec![
            ChangedFile {
                path: PathBuf::from("starship.yml"),
                change_type: ChangeType::Modified,
            },
            ChangedFile {
                path: PathBuf::from("starship/starship.toml"),
                change_type: ChangeType::Modified,
            },
        ];

        let (updated, added, removed) = categorize_pull_changes(&changed, &owners_in(&root));
        assert_eq!(updated, vec!["starship"]);
        assert!(added.is_empty());
        assert!(removed.is_empty());
    }

    // Only its spec makes a package added or removed. The specs named here are the
    // ones on disk after the pull, which is what the function is given.
    #[test]
    fn categorize_adds_and_removes_a_package_by_its_spec_alone() {
        use ChangeType::{Added, Deleted, Modified};
        type Case = (
            &'static str,
            &'static [(&'static str, ChangeType)],
            [&'static [&'static str]; 3],
        );
        let cases: [Case; 12] = [
            ("source added", &[("bat/new", Added)], [&["bat"], &[], &[]]),
            (
                "source deleted",
                &[("bat/rc", Deleted)],
                [&["bat"], &[], &[]],
            ),
            (
                "source edited",
                &[("bat/rc", Modified)],
                [&["bat"], &[], &[]],
            ),
            (
                "YAML source added",
                &[("bat/config.yml", Added)],
                [&["bat"], &[], &[]],
            ),
            (
                "source renamed",
                &[("bat/a", Deleted), ("bat/b", Added)],
                [&["bat"], &[], &[]],
            ),
            (
                "source moved to another package",
                &[("bat/rc", Deleted), ("cat/rc", Added)],
                [&["bat", "cat"], &[], &[]],
            ),
            (
                "package added with a source",
                &[("cat.yml", Added), ("cat/rc", Added)],
                [&[], &["cat"], &[]],
            ),
            (
                "source listed before its new spec",
                &[("cat/rc", Added), ("cat.yml", Added)],
                [&[], &["cat"], &[]],
            ),
            (
                "package removed",
                &[("old.yml", Deleted), ("old/rc", Deleted)],
                [&[], &[], &["old"]],
            ),
            (
                "spec renamed",
                &[("cat.yml", Added), ("old.yml", Deleted)],
                [&[], &["cat"], &["old"]],
            ),
            (
                "spec moved into the package directory",
                &[("a/bat.yml", Deleted), ("bat.yml", Added)],
                [&[], &["bat"], &[]],
            ),
            (
                "spec edited and a source added",
                &[("bat.yml", Modified), ("bat/new", Added)],
                [&["bat"], &[], &[]],
            ),
        ];
        let (_temp, root) = repo_with_specs(&["bat.yml", "cat.yml"]);
        for (case, changed, [updated, added, removed]) in cases {
            let changed: Vec<_> = changed
                .iter()
                .map(|&(path, change_type)| crate::git::ChangedFile {
                    path: PathBuf::from(path),
                    change_type,
                })
                .collect();

            let lists = categorize_pull_changes(&changed, &owners_in(&root));

            assert_eq!(lists.0, updated, "{case}: updated");
            assert_eq!(lists.1, added, "{case}: added");
            assert_eq!(lists.2, removed, "{case}: removed");
        }
    }

    // ─── propose_commits tests ──────────────────────────────────────

    #[test]
    fn group_creates_per_package_commits() {
        let temp = tempfile::TempDir::new().unwrap();
        let changes = vec![
            crate::git::PathChange::new("starship.yml", ChangeType::Added, false),
            crate::git::PathChange::new("fnm.yml", ChangeType::Modified, false),
        ];

        let commits = propose_commits(
            with_owners(changes, &owners_in(temp.path())),
            &PushMode::PerPackage,
        );

        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].name, "fnm");
        assert_eq!(commits[1].name, "starship");
    }

    #[test]
    fn files_no_package_owns_are_one_commit_after_the_packages() {
        let temp = tempfile::TempDir::new().unwrap();
        let changes = vec![
            crate::git::PathChange::new("starship.yml", ChangeType::Added, false),
            crate::git::PathChange::new("README.md", ChangeType::Modified, false),
        ];

        let commits = propose_commits(
            with_owners(changes, &owners_in(temp.path())),
            &PushMode::PerPackage,
        );

        assert_eq!(commits.len(), 2);
        assert_eq!(commits[1].name, "housekeeping");
    }

    // The owner of each change to a path that a file and a directory take turns at is
    // the owner of what was deleted, in either direction.
    #[test]
    fn a_path_in_a_deleted_ones_place_goes_with_the_deletion() {
        use ChangeType::{Added, Deleted, Modified};

        let (_temp, root) = repo_with_specs(&["bat.yml", "nvim.yml"]);
        for (changes, expected) in [
            (
                &[("bat.yml", Deleted), ("bat.yml/inner", Added)][..],
                &["spec bat", "source bat"][..],
            ),
            (
                &[("bat/conf", Deleted), ("bat", Added)],
                &["source bat", "source bat"],
            ),
            (&[("nvim", Deleted), ("nvim/init", Added)], &["-", "-"]),
            // Beside a deletion, or changed itself, a path keeps its own owner.
            (
                &[("bat/conf", Deleted), ("nvim/init", Added)],
                &["source bat", "source nvim"],
            ),
            (
                &[("bat/conf", Deleted), ("bat/config", Added)],
                &["source bat", "source bat"],
            ),
            (
                &[("bat/conf", Deleted), ("bat", Modified)],
                &["source bat", "-"],
            ),
        ] {
            let paths = changes
                .iter()
                .map(|(path, kind)| PathChange::new(path, *kind, false))
                .collect();
            let found: Vec<String> = with_owners(paths, &owners_in(&root))
                .iter()
                .map(|(owner, _)| owner_text(owner))
                .collect();
            assert_eq!(found, expected, "{changes:?}");
        }
    }

    #[test]
    fn group_bundles_yaml_and_dotfiles_together() {
        let (_temp, root) = repo_with_specs(&["starship.yml"]);
        let changes = vec![
            crate::git::PathChange::new("starship.yml", ChangeType::Modified, false),
            crate::git::PathChange::new("starship/starship.toml", ChangeType::Modified, false),
        ];

        let commits = propose_commits(
            with_owners(changes, &owners_in(&root)),
            &PushMode::PerPackage,
        );

        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].name, "starship");
        assert_eq!(commits[0].files.len(), 2);
        assert_eq!(
            commits[0].message,
            "chore(starship): update spec and dotfiles"
        );
    }

    #[test]
    fn group_dotfile_only_change_groups_under_package() {
        // Dotfile-only changes should be grouped even when the YAML spec wasn't modified
        let (_temp, root) = repo_with_specs(&["starship.yml"]);
        let changes = vec![crate::git::PathChange::new(
            "starship/starship.toml",
            ChangeType::Modified,
            false,
        )];

        let commits = propose_commits(
            with_owners(changes, &owners_in(&root)),
            &PushMode::PerPackage,
        );

        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].name, "starship");
    }

    // ─── has_dotfile_changes tests ───────────────────────────────────────────

    #[test]
    fn dotfile_changes_detected_with_spec_on_disk() {
        use crate::git::{ChangeType, ChangedFile};

        let (_temp, root) = repo_with_specs(&["starship.yml"]);
        let files = vec![ChangedFile {
            path: PathBuf::from("starship/starship.toml"),
            change_type: ChangeType::Modified,
        }];
        assert!(has_dotfile_changes(&files, &owners_in(&root), &[]));
    }

    #[test]
    fn dotfile_only_change_detected_without_yaml_in_changeset() {
        use crate::git::{ChangeType, ChangedFile};

        // starship.yml exists on disk but is NOT in the changeset
        let (_temp, root) = repo_with_specs(&["starship.yml"]);
        let files = vec![ChangedFile {
            path: PathBuf::from("starship/starship.toml"),
            change_type: ChangeType::Modified,
        }];
        assert!(has_dotfile_changes(&files, &owners_in(&root), &[]));
    }

    #[test]
    fn no_dotfile_changes_for_unrelated_subdirectory() {
        use crate::git::{ChangeType, ChangedFile};

        let temp = tempfile::TempDir::new().unwrap();
        let files = vec![ChangedFile {
            path: PathBuf::from("docs/sync.md"),
            change_type: ChangeType::Modified,
        }];
        assert!(!has_dotfile_changes(&files, &owners_in(temp.path()), &[]));
    }

    #[test]
    fn no_dotfile_changes_for_root_non_yaml() {
        use crate::git::{ChangeType, ChangedFile};

        let temp = tempfile::TempDir::new().unwrap();
        let files = vec![
            ChangedFile {
                path: PathBuf::from("README.md"),
                change_type: ChangeType::Modified,
            },
            ChangedFile {
                path: PathBuf::from(".gitignore"),
                change_type: ChangeType::Modified,
            },
        ];
        assert!(!has_dotfile_changes(&files, &owners_in(temp.path()), &[]));
    }

    #[test]
    fn no_dotfile_changes_for_yaml_only() {
        use crate::git::{ChangeType, ChangedFile};

        let temp = tempfile::TempDir::new().unwrap();
        let files = vec![ChangedFile {
            path: PathBuf::from("starship.yml"),
            change_type: ChangeType::Modified,
        }];
        assert!(!has_dotfile_changes(&files, &owners_in(temp.path()), &[]));
    }

    // ─── collect_drift_summary tests ──────────────────────────────────────────

    fn test_operation_info() -> crate::package::event::OperationInfo {
        crate::package::event::OperationInfo {
            id: uuid::Uuid::new_v4(),
            operation_type: OperationType::DotfileDrift,
            package_name: String::new(),
            environment: "test".to_string(),
            context: OperationContext::default(),
            timestamp: std::time::Instant::now(),
        }
    }

    fn events_to_stream(events: Vec<PackageEvent>) -> EventStream {
        Box::pin(futures::stream::iter(events))
    }

    #[tokio::test]
    async fn collect_drift_summary_surfaces_failure() {
        let events = vec![PackageEvent::Completed {
            operation_info: test_operation_info(),
            result: OperationResult::Failure(OperationFailure::DotfilesUnlisted),
        }];

        let summary = collect_drift_summary(events_to_stream(events)).await;

        assert!(summary.drifted_targets.is_empty());
        assert_eq!(summary.total_deployed, 0);
        assert_eq!(
            summary.error.map(|error| error.to_string()).as_deref(),
            Some(
                "Could not list every dotfile directory, so this listing would be missing entries"
            )
        );
    }

    // A stream that ends with no completion is a check that never finished, as
    // when the task running it panics.
    #[tokio::test]
    async fn collect_drift_summary_counts_a_stream_that_just_ends_as_failed() {
        let summary = collect_drift_summary(events_to_stream(Vec::new())).await;

        assert!(
            summary.error.is_some(),
            "a check that never finished must not read as clean"
        );
    }

    // What drift warned about and the specs it skipped limit its summary, and
    // both travel in the order drift reported them rather than grouped by
    // kind: an implementation that relayed every skipped spec ahead of every
    // warning would still pass a test that sent only one of each.
    #[tokio::test]
    async fn collect_drift_summary_keeps_warnings_and_skipped_specs_in_order() {
        let skipped = crate::package::port::PackageParseError::new(
            PathBuf::from("/packages/bat.yml"),
            crate::package::port::PackageParseKind::Unreadable(
                crate::package::port::UnreadableSpecFile::CannotCreateIn {
                    directory: "/packages".into(),
                    cause: std::sync::Arc::new(std::io::Error::from(
                        std::io::ErrorKind::PermissionDenied,
                    )),
                },
            ),
        );
        let events = vec![
            PackageEvent::Warning {
                operation_info: test_operation_info(),
                warning: "first warning".into(),
            },
            PackageEvent::SpecSkipped {
                operation_info: test_operation_info(),
                level: crate::validation::ValidationLevel::Error,
                error: skipped,
            },
            PackageEvent::Warning {
                operation_info: test_operation_info(),
                warning: "second warning".into(),
            },
            PackageEvent::Completed {
                operation_info: test_operation_info(),
                result: OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                    new_count: 0,
                    matches_not_recorded_count: 0,
                    drift_count: 0,
                    total_count: 0,
                    refused_count: 0,
                    unverified_count: 0,
                    orphan_count: 0,
                    unjudged_count: 0,
                    environment: "test".to_string(),
                    steps_completed: crate::package::event::StepCount::new(0, 0),
                }),
            },
        ];

        let summary = collect_drift_summary(events_to_stream(events)).await;

        assert_eq!(summary.relayed.len(), 3, "{summary:?}");
        assert!(
            matches!(
                &summary.relayed[0],
                RelayedDriftEvent::Warning(warning) if warning.to_string() == "first warning"
            ),
            "{summary:?}"
        );
        assert!(
            matches!(
                &summary.relayed[1],
                RelayedDriftEvent::SkippedSpec { error, .. }
                    if error.package_path() == std::path::Path::new("/packages/bat.yml")
            ),
            "{summary:?}"
        );
        assert!(
            matches!(
                &summary.relayed[2],
                RelayedDriftEvent::Warning(warning) if warning.to_string() == "second warning"
            ),
            "{summary:?}"
        );
    }

    // Packages refused whole are relayed in their place among the warnings, and
    // each package counts as one warning.
    #[tokio::test]
    async fn collect_drift_summary_relays_grouped_refusals_in_order() {
        use crate::package::event::{RefusalKind, RefusedPackage};

        let package = |name: &str| RefusedPackage {
            name: name.to_string(),
            paths: vec![PathBuf::from(format!("/packages/{name}.yml"))],
        };
        // The reason names its key as a name, which the relay must keep.
        let reason: crate::parts::Message = crate::parts::Parts::new()
            .text("unknown field '")
            .name("ver\u{200B}sion")
            .text("'")
            .into();
        let events = vec![
            PackageEvent::Warning {
                operation_info: test_operation_info(),
                warning: "first warning".into(),
            },
            PackageEvent::PackagesRefused {
                operation_info: test_operation_info(),
                kind: RefusalKind::UnknownTopLevelKeys,
                reason: reason.clone(),
                packages: vec![package("a"), package("b"), package("c")],
            },
            PackageEvent::Warning {
                operation_info: test_operation_info(),
                warning: "second warning".into(),
            },
        ];

        let summary = collect_drift_summary(events_to_stream(events)).await;

        assert_eq!(summary.warned, 5, "{summary:?}");
        assert_eq!(summary.relayed.len(), 3, "{summary:?}");
        assert!(
            matches!(
                &summary.relayed[1],
                RelayedDriftEvent::PackagesRefused { packages, reason: relayed, .. }
                    if packages.len() == 3 && *relayed == reason
            ),
            "{summary:?}"
        );
        assert!(
            matches!(&summary.relayed[2], RelayedDriftEvent::Warning(w) if w.to_string() == "second warning"),
            "{summary:?}"
        );
    }

    // A refused entry is relayed in its place and counts as one warning, as a
    // refused package does.
    #[tokio::test]
    async fn collect_drift_summary_relays_a_refused_entry() {
        use crate::package::event::{Condition, Location, Refusal};

        let events = vec![
            PackageEvent::Warning {
                operation_info: test_operation_info(),
                warning: "first warning".into(),
            },
            PackageEvent::DotfileRefused {
                operation_info: test_operation_info(),
                package: "bat".to_string(),
                spec_target: "~/.batrc".to_string(),
                refusal: Refusal {
                    condition: Condition::Symlink,
                    at: Location::Target,
                    message: crate::parts::Parts::new()
                        .text("Skipping 'bat/config': a symlink")
                        .into(),
                },
            },
        ];

        let summary = collect_drift_summary(events_to_stream(events)).await;

        assert_eq!(summary.warned, 2, "{summary:?}");
        assert!(
            matches!(
                &summary.relayed[1],
                RelayedDriftEvent::DotfileRefused { spec_target, refusal, .. }
                    if spec_target == "~/.batrc" && refusal.condition == Condition::Symlink
            ),
            "{summary:?}"
        );
    }

    // A warning about the dotfiles directory is relayed whole, in its place,
    // and counts as one warning, as the deploy state's is.
    #[tokio::test]
    async fn collect_drift_summary_relays_a_dotfiles_directory_warning() {
        use crate::package::event::DotfilesDirectoryWarning;

        let warning = DotfilesDirectoryWarning::Absent {
            path: PathBuf::from("/d/dots"),
            reason: crate::fs::AbsentReason::Empty,
        };
        let events = vec![
            PackageEvent::Warning {
                operation_info: test_operation_info(),
                warning: "first warning".into(),
            },
            PackageEvent::Warning {
                operation_info: test_operation_info(),
                warning: warning.clone().into(),
            },
        ];

        let summary = collect_drift_summary(events_to_stream(events)).await;

        assert_eq!(summary.warned, 2, "{summary:?}");
        assert!(
            matches!(
                &summary.relayed[1],
                RelayedDriftEvent::Warning(
                    crate::package::event::Warning::DotfilesDirectory(relayed)
                ) if relayed.to_string() == warning.to_string()
            ),
            "{summary:?}"
        );
    }

    // A warning about the deploy state is relayed whole, in its place, and counts
    // as one warning, so a state drift could not read keeps the summary from
    // reading as clean.
    #[tokio::test]
    async fn collect_drift_summary_relays_a_deploy_state_warning() {
        use crate::dotfile_service::{DeployStateWarning, StateLoadFailure};

        let warning = DeployStateWarning::ReadingPast(StateLoadFailure::Empty {
            path: PathBuf::from("/state/deploy-state.yml"),
        });
        let events = vec![
            PackageEvent::Warning {
                operation_info: test_operation_info(),
                warning: "first warning".into(),
            },
            PackageEvent::Warning {
                operation_info: test_operation_info(),
                warning: warning.clone().into(),
            },
        ];

        let summary = collect_drift_summary(events_to_stream(events)).await;

        assert_eq!(summary.warned, 2, "{summary:?}");
        assert!(
            matches!(
                &summary.relayed[1],
                RelayedDriftEvent::Warning(
                    crate::package::event::Warning::DeployState(relayed)
                ) if relayed.to_string() == warning.to_string()
            ),
            "{summary:?}"
        );
    }

    // What `sync status` renders comes from this summary, so a refusal that stops
    // here is a refusal the status command cannot report. The count travels
    // beside the compared total and not inside it: the renderer counts what is left
    // of that total as up to date, and a refused package was never checked.
    #[tokio::test]
    async fn collect_drift_summary_carries_the_refusal_count() {
        let events = vec![PackageEvent::Completed {
            operation_info: test_operation_info(),
            result: OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                new_count: 0,
                matches_not_recorded_count: 0,
                drift_count: 0,
                total_count: 4,
                refused_count: 2,
                unverified_count: 0,
                orphan_count: 0,
                unjudged_count: 0,
                environment: "test".to_string(),
                steps_completed: crate::package::event::StepCount::new(4, 4),
            }),
        }];

        let summary = collect_drift_summary(events_to_stream(events)).await;

        assert_eq!(
            summary.refused_count, 2,
            "the refusal count must reach the status command"
        );
        assert_eq!(
            summary.total_deployed, 4,
            "the deployed total must not absorb the refusals it did not check"
        );
        assert!(summary.drifted_targets.is_empty());
        assert!(summary.error.is_none());
    }

    // The unverified count differs from every other count in the fixture, so
    // taking it from the wrong field fails here.
    #[tokio::test]
    async fn collect_drift_summary_carries_the_unverified_count() {
        let events = vec![PackageEvent::Completed {
            operation_info: test_operation_info(),
            result: OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                new_count: 0,
                matches_not_recorded_count: 0,
                drift_count: 0,
                total_count: 1,
                refused_count: 0,
                unverified_count: 3,
                orphan_count: 0,
                unjudged_count: 0,
                environment: "test".to_string(),
                steps_completed: crate::package::event::StepCount::new(1, 1),
            }),
        }];

        let summary = collect_drift_summary(events_to_stream(events)).await;

        assert_eq!(
            summary.unverified, 3,
            "the unverified count must reach status"
        );
        assert_eq!(
            summary.total_deployed, 1,
            "the deployed total must not absorb the entries it did not verify"
        );
    }

    #[tokio::test]
    async fn collect_drift_summary_returns_none_on_success() {
        let events = vec![
            PackageEvent::DotfileDriftDetected {
                operation_info: test_operation_info(),
                source: crate::package::event::DotfileSource::Recorded("bash/bashrc".to_string()),
                target: "/home/user/.bashrc".to_string(),
                drift_type: Some(DriftType::TargetChanged),
                mode: None,
            },
            PackageEvent::DotfileDriftDetected {
                operation_info: test_operation_info(),
                source: crate::package::event::DotfileSource::Recorded("bash/newrc".to_string()),
                target: "/home/user/.newrc".to_string(),
                drift_type: Some(DriftType::New),
                mode: None,
            },
            PackageEvent::DotfileDriftDetected {
                operation_info: test_operation_info(),
                source: crate::package::event::DotfileSource::Recorded("bash/samerc".to_string()),
                target: "/home/user/.samerc".to_string(),
                drift_type: Some(DriftType::MatchesNotRecorded),
                mode: None,
            },
            PackageEvent::Completed {
                operation_info: test_operation_info(),
                result: OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                    new_count: 1,
                    matches_not_recorded_count: 1,
                    drift_count: 1,
                    total_count: 3,
                    refused_count: 0,
                    unverified_count: 0,
                    orphan_count: 0,
                    unjudged_count: 0,
                    environment: "test".to_string(),
                    steps_completed: crate::package::event::StepCount::new(3, 3),
                }),
            },
        ];

        let summary = collect_drift_summary(events_to_stream(events)).await;

        assert_eq!(
            summary.drifted_targets,
            [DriftedTarget {
                target: "/home/user/.bashrc".to_string(),
                drift_type: Some(DriftType::TargetChanged),
                mode: None,
            }]
        );
        assert_eq!(summary.new_targets, ["/home/user/.newrc"]);
        assert_eq!(summary.matches_not_recorded, 1);
        assert_eq!(summary.total_deployed, 3);
        assert!(summary.error.is_none());
    }

    // The entries a drift check announces change nothing it counts.
    #[tokio::test]
    async fn collect_drift_summary_ignores_the_entry_announcement() {
        use crate::package::event::{DotfileSource, PlannedEntry, StepCount};

        let events = || {
            vec![
                PackageEvent::DotfileDriftDetected {
                    operation_info: test_operation_info(),
                    source: DotfileSource::Recorded("bash/bashrc".to_string()),
                    target: "/home/user/.bashrc".to_string(),
                    drift_type: Some(DriftType::TargetChanged),
                    mode: None,
                },
                PackageEvent::Completed {
                    operation_info: test_operation_info(),
                    result: OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                        new_count: 0,
                        matches_not_recorded_count: 0,
                        drift_count: 1,
                        total_count: 3,
                        refused_count: 0,
                        unverified_count: 0,
                        orphan_count: 0,
                        unjudged_count: 0,
                        environment: "test".to_string(),
                        steps_completed: StepCount::new(3, 3),
                    }),
                },
            ]
        };
        let mut announced = vec![PackageEvent::DotfileEntriesPlanned {
            operation_info: test_operation_info(),
            entries: vec![PlannedEntry {
                source: DotfileSource::Recorded("bash/bashrc".to_string()),
                target: "/home/user/.bashrc".to_string(),
            }],
        }];
        announced.extend(events());

        let with = collect_drift_summary(events_to_stream(announced)).await;
        let without = collect_drift_summary(events_to_stream(events())).await;

        assert_eq!(with.drifted_targets, without.drifted_targets);
        assert_eq!(
            (with.total_deployed, with.refused_count, with.warned),
            (
                without.total_deployed,
                without.refused_count,
                without.warned
            )
        );
        assert_eq!(with.relayed.len(), without.relayed.len());
    }

    // ─── status() tests ──────────────────────────────────────────────────────

    // A GitSyncProvider whose `discover_repo` and `repo_status` succeed, so
    // `status()` reaches the drift step. Nothing else about push or pull runs
    // through it.
    #[derive(Clone)]
    struct GitReachingDrift;

    impl GitSyncProvider for GitReachingDrift {
        fn discover_repo(&self, path: &Path) -> Result<crate::git::RepoInfo, GitSyncError> {
            Ok(crate::git::RepoInfo {
                root: path.to_path_buf(),
                branch: Some("main".to_string()),
                pulls_from: Some(crate::git::RemoteBranch::new("origin".to_string(), "main")),
            })
        }

        // One path of each kind, and a second deletion that is staged, so
        // each count differs from the others.
        fn repo_status(&self, _: &Path) -> Result<crate::git::RepoStatus, GitSyncError> {
            use crate::git::{ChangeType, PathChange};
            Ok(crate::git::RepoStatus {
                changes: vec![
                    PathChange::new("a.yml", ChangeType::Added, false),
                    PathChange::new("b.yml", ChangeType::Deleted, false),
                    PathChange::new("c.yml", ChangeType::Deleted, true),
                    PathChange::new("d.yml", ChangeType::Modified, true),
                    PathChange::new("e.yml", ChangeType::Modified, false),
                    PathChange::new("f.yml", ChangeType::Modified, false),
                ],
            })
        }

        fn upstream(&self, _: &Path) -> Result<crate::git::Upstream, GitSyncError> {
            Ok(crate::git::Upstream::IN_STEP)
        }

        fn push_destination(&self, _: &Path) -> Result<crate::git::PushDestination, GitSyncError> {
            Ok(crate::git::PushDestination::upstream())
        }

        fn stage_files(&self, _: &Path, _: &[PathChange]) -> Result<(), GitSyncError> {
            unreachable!("status() does not stage files")
        }

        fn commit(
            &self,
            _: &Path,
            _: &[PathChange],
            _: &str,
        ) -> Result<crate::git::CommitId, GitSyncError> {
            unreachable!("status() does not commit")
        }

        fn check_push(&self, _: &Path) -> Result<(), GitSyncError> {
            unreachable!("the branch has an upstream")
        }

        fn push(&self, _: &Path) -> Result<(), GitSyncError> {
            unreachable!("status() does not push")
        }

        fn fetch(&self, _: &Path) -> Result<crate::git::Fetched, GitSyncError> {
            unreachable!("status() does not fetch")
        }

        fn fast_forward(&self, _: &Path) -> Result<crate::git::FastForwardResult, GitSyncError> {
            unreachable!("status() does not fast-forward")
        }

        fn diff_commits(
            &self,
            _: &Path,
            _: &crate::git::CommitId,
            _: &crate::git::CommitId,
        ) -> Result<Vec<crate::git::ChangedFile>, GitSyncError> {
            unreachable!("status() does not diff commits")
        }
    }

    // A DotfileService whose `check_drift` emits a warning, a skipped spec,
    // and a second warning ahead of its completion, so `status()`'s relay
    // order can be pinned end to end rather than only inside
    // `collect_drift_summary`.
    // A DotfileService whose drift check reports itself canceled, the way an
    // interrupted one does.
    #[derive(Clone)]
    struct DriftCanceled;

    impl DotfileService for DriftCanceled {
        async fn list_of(&self, _: &str) -> EventStream {
            unreachable!("status() does not list dotfiles")
        }

        async fn check_drift_of(&self, _: &str) -> EventStream {
            unreachable!("status() checks every dotfile")
        }

        async fn list(&self) -> EventStream {
            unreachable!("status() does not list dotfiles")
        }

        async fn deploy_all(&self, _: crate::dotfile_service::port::DeployOptions) -> EventStream {
            unreachable!("status() does not deploy dotfiles")
        }

        async fn deploy(
            &self,
            _: &str,
            _: crate::dotfile_service::port::DeployOptions,
        ) -> EventStream {
            unreachable!("status() does not deploy dotfiles")
        }

        async fn check_drift(&self) -> EventStream {
            // No Completed event: a canceled run reports the cancellation instead,
            // which is exactly what the collector used to drop.
            Box::pin(futures::stream::iter(vec![PackageEvent::Canceled {
                operation_info: test_operation_info(),
                reason: crate::package::event::Cancellation::DriftCheck,
            }]))
        }

        async fn track_standalone(
            &self,
            _: &str,
            _: &str,
            _: crate::dotfile_service::port::TrackMode,
        ) -> Result<EventStream, crate::namespace::NamespaceValidationError> {
            unreachable!("status() does not track dotfiles")
        }

        async fn track_for_package(
            &self,
            _: &str,
            _: &str,
            _: crate::dotfile_service::port::TrackMode,
        ) -> EventStream {
            unreachable!("status() does not track dotfiles")
        }
    }

    #[derive(Clone)]
    struct DriftEmittingWarningsAndSkip;

    impl DotfileService for DriftEmittingWarningsAndSkip {
        async fn list_of(&self, _: &str) -> EventStream {
            unreachable!("status() does not list dotfiles")
        }

        async fn check_drift_of(&self, _: &str) -> EventStream {
            unreachable!("status() checks every dotfile")
        }

        async fn list(&self) -> EventStream {
            unreachable!("status() does not list dotfiles")
        }

        async fn deploy_all(&self, _: crate::dotfile_service::port::DeployOptions) -> EventStream {
            unreachable!("status() does not deploy dotfiles")
        }

        async fn deploy(
            &self,
            _: &str,
            _: crate::dotfile_service::port::DeployOptions,
        ) -> EventStream {
            unreachable!("status() does not deploy dotfiles")
        }

        async fn check_drift(&self) -> EventStream {
            let operation_info = test_operation_info();
            let skipped = crate::package::port::PackageParseError::new(
                PathBuf::from("/packages/bat.yml"),
                crate::package::port::PackageParseKind::Unreadable(
                    crate::package::port::UnreadableSpecFile::CannotCreateIn {
                        directory: "/packages".into(),
                        cause: std::sync::Arc::new(std::io::Error::from(
                            std::io::ErrorKind::PermissionDenied,
                        )),
                    },
                ),
            );
            let events = vec![
                PackageEvent::Warning {
                    operation_info: operation_info.clone(),
                    warning: "first warning".into(),
                },
                PackageEvent::SpecSkipped {
                    operation_info: operation_info.clone(),
                    level: crate::validation::ValidationLevel::Error,
                    error: skipped,
                },
                PackageEvent::Warning {
                    operation_info: operation_info.clone(),
                    warning: "second warning".into(),
                },
                PackageEvent::Warning {
                    operation_info: operation_info.clone(),
                    warning: crate::parts::Message::from(
                        crate::parts::Parts::new().text("a composed warning"),
                    )
                    .into(),
                },
                PackageEvent::Completed {
                    operation_info,
                    result: OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                        new_count: 0,
                        matches_not_recorded_count: 0,
                        drift_count: 0,
                        total_count: 0,
                        refused_count: 1,
                        unverified_count: 0,
                        orphan_count: 0,
                        unjudged_count: 0,
                        environment: "test".to_string(),
                        steps_completed: StepCount::new(0, 0),
                    }),
                },
            ];
            Box::pin(futures::stream::iter(events))
        }

        async fn track_standalone(
            &self,
            _: &str,
            _: &str,
            _: crate::dotfile_service::port::TrackMode,
        ) -> Result<EventStream, crate::namespace::NamespaceValidationError> {
            unreachable!("status() does not track dotfiles")
        }

        async fn track_for_package(
            &self,
            _: &str,
            _: &str,
            _: crate::dotfile_service::port::TrackMode,
        ) -> EventStream {
            unreachable!("status() does not track dotfiles")
        }
    }

    // Each changed path is counted once by its kind, and the staged ones are
    // counted apart.
    #[tokio::test]
    async fn status_counts_each_changed_path_once_by_its_kind() {
        use futures::StreamExt;

        let service = SyncServiceImpl::new(
            GitReachingDrift,
            DriftEmittingWarningsAndSkip,
            crate::config::SelfieConfigBuilder::default()
                .environment("test-env")
                .package_directory("/tmp/selfie-packages")
                .build(),
            SudoPolicy::new(
                crate::sync_service::service::credential_egress_tests::RunningAs(
                    crate::privilege::Elevation::Unprivileged,
                ),
            ),
        );

        let events: Vec<PackageEvent> = service.status().await.collect().await;

        let counts = events
            .iter()
            .find_map(|event| match event {
                PackageEvent::SyncRepoStatus {
                    added_count,
                    modified_count,
                    deleted_count,
                    staged_count,
                    ..
                } => Some((*added_count, *modified_count, *deleted_count, *staged_count)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("status() must report the repository: {events:?}"));
        assert_eq!(counts, (1, 3, 2, 2));
    }

    // A drift check that reports itself canceled ends the status run as canceled.
    // The collector's catch-all used to drop `Canceled`, so the run went on to emit a
    // zero-count drift summary and "Sync status complete" to someone who had pressed
    // Ctrl+C, and the exit code said success (found by Copilot on PR #185).
    #[tokio::test]
    async fn status_reports_a_canceled_drift_check_as_canceled() {
        use futures::StreamExt;

        let service = SyncServiceImpl::new(
            GitReachingDrift,
            DriftCanceled,
            crate::config::SelfieConfigBuilder::default()
                .environment("test-env")
                .package_directory("/tmp/selfie-packages")
                .build(),
            SudoPolicy::new(
                crate::sync_service::service::credential_egress_tests::RunningAs(
                    crate::privilege::Elevation::Unprivileged,
                ),
            ),
        );

        let events: Vec<PackageEvent> = service.status().await.collect().await;

        let reason = events
            .iter()
            .find_map(|e| match e {
                PackageEvent::Canceled { reason, .. } => Some(*reason),
                _ => None,
            })
            .unwrap_or_else(|| panic!("status() must report the cancellation: {events:?}"));
        assert_eq!(reason, crate::package::event::Cancellation::DriftCheck);

        // Neither of the two things a reader would take for an all-clear.
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, PackageEvent::SyncDriftSummary { .. })),
            "a canceled check must not report a drift summary: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, PackageEvent::Completed { .. })),
            "a canceled run must not also complete: {events:?}"
        );
    }

    // `status()` relays drift's warnings and skipped specs in the order the
    // drift check reported them, all ahead of `SyncDriftSummary`. The loop
    // that does this in `status()` could be deleted with
    // `collect_drift_summary`'s own order test still green, because that
    // test calls `collect_drift_summary` directly rather than `status()`.
    #[tokio::test]
    async fn status_relays_drift_warnings_and_skipped_specs_in_order_ahead_of_the_summary() {
        use futures::StreamExt;

        let service = SyncServiceImpl::new(
            GitReachingDrift,
            DriftEmittingWarningsAndSkip,
            crate::config::SelfieConfigBuilder::default()
                .environment("test-env")
                .package_directory("/tmp/selfie-packages")
                .build(),
            SudoPolicy::new(
                crate::sync_service::service::credential_egress_tests::RunningAs(
                    crate::privilege::Elevation::Unprivileged,
                ),
            ),
        );

        let events: Vec<PackageEvent> = service.status().await.collect().await;

        assert!(
            events
                .iter()
                .any(|e| matches!(e, PackageEvent::SyncDriftSummary { .. })),
            "status() must emit SyncDriftSummary: {events:?}"
        );

        let relayed_before_summary: Vec<&PackageEvent> = events
            .iter()
            .take_while(|e| !matches!(e, PackageEvent::SyncDriftSummary { .. }))
            .filter(|e| {
                matches!(
                    e,
                    PackageEvent::Warning { .. } | PackageEvent::SpecSkipped { .. }
                )
            })
            .collect();

        assert_eq!(relayed_before_summary.len(), 4, "{events:?}");
        assert!(
            matches!(
                relayed_before_summary[0],
                PackageEvent::Warning { warning, .. } if warning.to_string() == "first warning"
            ),
            "{events:?}"
        );
        assert!(
            matches!(relayed_before_summary[1], PackageEvent::SpecSkipped { .. }),
            "{events:?}"
        );
        assert!(
            matches!(
                relayed_before_summary[2],
                PackageEvent::Warning { warning, .. } if warning.to_string() == "second warning"
            ),
            "{events:?}"
        );
        // A warning worded from parts is re-sent as one, not as its words.
        assert!(
            matches!(
                relayed_before_summary[3],
                PackageEvent::Warning {
                    warning: crate::package::event::Warning::Message(message),
                    ..
                } if message.to_string() == "a composed warning"
            ),
            "{events:?}"
        );
    }

    // A DotfileService whose `check_drift` skips two specs and, as the real one
    // does, counts each as a refusal, so a test counting the relayed rows proves
    // each is relayed rather than only the first.
    #[derive(Clone)]
    struct DriftEmittingTwoSkippedSpecs;

    impl DotfileService for DriftEmittingTwoSkippedSpecs {
        async fn list_of(&self, _: &str) -> EventStream {
            unreachable!("status() does not list dotfiles")
        }

        async fn check_drift_of(&self, _: &str) -> EventStream {
            unreachable!("status() checks every dotfile")
        }

        async fn list(&self) -> EventStream {
            unreachable!("status() does not list dotfiles")
        }

        async fn deploy_all(&self, _: crate::dotfile_service::port::DeployOptions) -> EventStream {
            unreachable!("status() does not deploy dotfiles")
        }

        async fn deploy(
            &self,
            _: &str,
            _: crate::dotfile_service::port::DeployOptions,
        ) -> EventStream {
            unreachable!("status() does not deploy dotfiles")
        }

        async fn check_drift(&self) -> EventStream {
            let operation_info = test_operation_info();
            let skipped = |level, name: &str| PackageEvent::SpecSkipped {
                operation_info: operation_info.clone(),
                level,
                error: crate::package::port::PackageParseError::new(
                    PathBuf::from(format!("/packages/{name}.yml")),
                    crate::package::port::PackageParseKind::Unreadable(
                        crate::package::port::UnreadableSpecFile::CannotCreateIn {
                            directory: "/packages".into(),
                            cause: std::sync::Arc::new(std::io::Error::from(
                                std::io::ErrorKind::PermissionDenied,
                            )),
                        },
                    ),
                ),
            };
            let events = vec![
                skipped(crate::validation::ValidationLevel::Error, "bat"),
                skipped(crate::validation::ValidationLevel::Warning, "cat"),
                PackageEvent::Completed {
                    operation_info,
                    result: OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                        new_count: 0,
                        matches_not_recorded_count: 0,
                        drift_count: 0,
                        total_count: 0,
                        refused_count: 2,
                        unverified_count: 0,
                        orphan_count: 0,
                        unjudged_count: 0,
                        environment: "test".to_string(),
                        steps_completed: StepCount::new(0, 0),
                    }),
                },
            ];
            Box::pin(futures::stream::iter(events))
        }

        async fn track_standalone(
            &self,
            _: &str,
            _: &str,
            _: crate::dotfile_service::port::TrackMode,
        ) -> Result<EventStream, crate::namespace::NamespaceValidationError> {
            unreachable!("status() does not track dotfiles")
        }

        async fn track_for_package(
            &self,
            _: &str,
            _: &str,
            _: crate::dotfile_service::port::TrackMode,
        ) -> EventStream {
            unreachable!("status() does not track dotfiles")
        }
    }

    #[tokio::test]
    async fn status_relays_every_skipped_spec_ahead_of_the_summary() {
        use crate::validation::ValidationLevel;
        use futures::StreamExt;

        let service = SyncServiceImpl::new(
            GitReachingDrift,
            DriftEmittingTwoSkippedSpecs,
            crate::config::SelfieConfigBuilder::default()
                .environment("test-env")
                .package_directory("/tmp/selfie-packages")
                .build(),
            SudoPolicy::new(
                crate::sync_service::service::credential_egress_tests::RunningAs(
                    crate::privilege::Elevation::Unprivileged,
                ),
            ),
        );

        let events: Vec<PackageEvent> = service.status().await.collect().await;

        let relayed: Vec<ValidationLevel> = events
            .iter()
            .take_while(|e| !matches!(e, PackageEvent::SyncDriftSummary { .. }))
            .filter_map(|e| match e {
                PackageEvent::SpecSkipped { level, .. } => Some(*level),
                _ => None,
            })
            .collect();

        // Each at the level drift gave it.
        assert_eq!(
            relayed,
            [ValidationLevel::Error, ValidationLevel::Warning],
            "{events:?}"
        );
        // Drift counts each spec it could not load as a refusal, and the summary
        // carries that count.
        let refused = events.iter().find_map(|e| match e {
            PackageEvent::SyncDriftSummary { refused_count, .. } => Some(*refused_count),
            _ => None,
        });
        assert_eq!(refused, Some(2), "{events:?}");
    }

    // A DotfileService whose `check_drift` emits one warning and completes
    // cleanly, with no skipped spec at all.
    #[derive(Clone)]
    struct DriftEmittingOneWarning;

    impl DotfileService for DriftEmittingOneWarning {
        async fn list_of(&self, _: &str) -> EventStream {
            unreachable!("status() does not list dotfiles")
        }

        async fn check_drift_of(&self, _: &str) -> EventStream {
            unreachable!("status() checks every dotfile")
        }

        async fn list(&self) -> EventStream {
            unreachable!("status() does not list dotfiles")
        }

        async fn deploy_all(&self, _: crate::dotfile_service::port::DeployOptions) -> EventStream {
            unreachable!("status() does not deploy dotfiles")
        }

        async fn deploy(
            &self,
            _: &str,
            _: crate::dotfile_service::port::DeployOptions,
        ) -> EventStream {
            unreachable!("status() does not deploy dotfiles")
        }

        async fn check_drift(&self) -> EventStream {
            let operation_info = test_operation_info();
            let events = vec![
                PackageEvent::Warning {
                    operation_info: operation_info.clone(),
                    warning: "a relayed warning".into(),
                },
                PackageEvent::Completed {
                    operation_info,
                    result: OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                        new_count: 0,
                        matches_not_recorded_count: 0,
                        drift_count: 0,
                        total_count: 0,
                        refused_count: 0,
                        unverified_count: 0,
                        orphan_count: 0,
                        unjudged_count: 0,
                        environment: "test".to_string(),
                        steps_completed: StepCount::new(0, 0),
                    }),
                },
            ];
            Box::pin(futures::stream::iter(events))
        }

        async fn track_standalone(
            &self,
            _: &str,
            _: &str,
            _: crate::dotfile_service::port::TrackMode,
        ) -> Result<EventStream, crate::namespace::NamespaceValidationError> {
            unreachable!("status() does not track dotfiles")
        }

        async fn track_for_package(
            &self,
            _: &str,
            _: &str,
            _: crate::dotfile_service::port::TrackMode,
        ) -> EventStream {
            unreachable!("status() does not track dotfiles")
        }
    }

    // A DotfileService whose `check_drift` fails outright, with the failure it
    // holds: a state no run of the binary reaches today, since discovery or the
    // git status step fails first.
    #[derive(Clone)]
    struct DriftCheckFailing(OperationFailure);

    fn unlisted_package_directory() -> crate::package::port::PackageListError {
        crate::package::port::PackageListError::new(
            PathBuf::from("/p\u{200B}k"),
            crate::fs::DirectoryState::Absent(crate::fs::AbsentReason::Occupied {
                kind: "regular file",
            }),
        )
    }

    impl DotfileService for DriftCheckFailing {
        async fn list_of(&self, _: &str) -> EventStream {
            unreachable!("status() does not list dotfiles")
        }

        async fn check_drift_of(&self, _: &str) -> EventStream {
            unreachable!("status() checks every dotfile")
        }

        async fn list(&self) -> EventStream {
            unreachable!("status() does not list dotfiles")
        }

        async fn deploy_all(&self, _: crate::dotfile_service::port::DeployOptions) -> EventStream {
            unreachable!("status() does not deploy dotfiles")
        }

        async fn deploy(
            &self,
            _: &str,
            _: crate::dotfile_service::port::DeployOptions,
        ) -> EventStream {
            unreachable!("status() does not deploy dotfiles")
        }

        async fn check_drift(&self) -> EventStream {
            let events = vec![PackageEvent::Completed {
                operation_info: test_operation_info(),
                result: OperationResult::Failure(self.0.clone()),
            }];
            Box::pin(futures::stream::iter(events))
        }

        async fn track_standalone(
            &self,
            _: &str,
            _: &str,
            _: crate::dotfile_service::port::TrackMode,
        ) -> Result<EventStream, crate::namespace::NamespaceValidationError> {
            unreachable!("status() does not track dotfiles")
        }

        async fn track_for_package(
            &self,
            _: &str,
            _: &str,
            _: crate::dotfile_service::port::TrackMode,
        ) -> EventStream {
            unreachable!("status() does not track dotfiles")
        }
    }

    // The failed check's warning counts in `warned`, so the summary under it
    // cannot read as a clean run. Its words are pinned whole, so a change to how
    // it is built cannot change them.
    #[tokio::test]
    async fn status_counts_a_failed_drift_check_as_warned() {
        let events = status_under_a_failed_drift_check(OperationFailure::PackageList(
            unlisted_package_directory(),
        ))
        .await;

        let warned = events.iter().find_map(|e| match e {
            PackageEvent::SyncDriftSummary { warned, .. } => Some(*warned),
            _ => None,
        });
        assert_eq!(warned, Some(1), "{events:?}");
        let warnings: Vec<String> = events
            .iter()
            .filter_map(crate::package::event::warning_text)
            .collect();
        assert_eq!(
            warnings,
            [format!(
                "Drift check failed: {}",
                unlisted_package_directory()
            )]
        );
        // The directory is a part, so the CLI escapes it.
        let values: Vec<Vec<String>> = events
            .iter()
            .filter_map(crate::package::event::warning_values)
            .collect();
        assert_eq!(values, [["/p\u{200B}k"]]);
    }

    // What `sync status` sends when its drift check ends on `failure`.
    async fn status_under_a_failed_drift_check(failure: OperationFailure) -> Vec<PackageEvent> {
        use futures::StreamExt;

        let service = SyncServiceImpl::new(
            GitReachingDrift,
            DriftCheckFailing(failure),
            crate::config::SelfieConfigBuilder::default()
                .environment("test-env")
                .package_directory("/tmp/selfie-packages")
                .build(),
            SudoPolicy::new(
                crate::sync_service::service::credential_egress_tests::RunningAs(
                    crate::privilege::Elevation::Unprivileged,
                ),
            ),
        );
        service.status().await.collect().await
    }

    // A drift check that ends on a repository's failure names its path as a part,
    // as every failure of a Composed kind does.
    #[tokio::test]
    async fn status_names_a_failed_drift_checks_repository_path_as_a_part() {
        let refused = crate::package::port::PackageRepoError::Occupied {
            path: PathBuf::from("/p\u{200B}k/a.yml"),
        };
        let events = status_under_a_failed_drift_check(refused.clone().into()).await;

        let warnings: Vec<String> = events
            .iter()
            .filter_map(crate::package::event::warning_text)
            .collect();
        assert_eq!(warnings, [format!("Drift check failed: {refused}")]);
        let values: Vec<Vec<String>> = events
            .iter()
            .filter_map(crate::package::event::warning_values)
            .collect();
        assert_eq!(values, [["/p\u{200B}k/a.yml"]]);
    }

    // A directory outside any git repository, whole, so a change to how it is
    // built cannot change its words.
    #[test]
    fn a_directory_outside_a_repository_is_worded_whole() {
        let error = SyncError::NotARepo(NotARepository {
            path: PathBuf::from("/p\u{200B}k"),
        });
        assert_eq!(error.to_string(), "not a git repository: /p\u{200B}k");
    }

    // A relayed warning must raise `warned`, on an event stream that carries no
    // skipped spec at all.
    #[tokio::test]
    async fn status_reports_a_relayed_warning_as_warned() {
        use futures::StreamExt;

        let service = SyncServiceImpl::new(
            GitReachingDrift,
            DriftEmittingOneWarning,
            crate::config::SelfieConfigBuilder::default()
                .environment("test-env")
                .package_directory("/tmp/selfie-packages")
                .build(),
            SudoPolicy::new(
                crate::sync_service::service::credential_egress_tests::RunningAs(
                    crate::privilege::Elevation::Unprivileged,
                ),
            ),
        );

        let events: Vec<PackageEvent> = service.status().await.collect().await;

        let warned = events.iter().find_map(|e| match e {
            PackageEvent::SyncDriftSummary { warned, .. } => Some(*warned),
            _ => None,
        });

        assert_eq!(warned, Some(1), "{events:?}");
    }

    // A DotfileService whose `check_drift` emits one warning and two skipped
    // specs, so a test reading `warned` proves a skipped spec does not leak into
    // it.
    #[derive(Clone)]
    struct DriftEmittingOneWarningAndTwoSkippedSpecs;

    impl DotfileService for DriftEmittingOneWarningAndTwoSkippedSpecs {
        async fn list_of(&self, _: &str) -> EventStream {
            unreachable!("status() does not list dotfiles")
        }

        async fn check_drift_of(&self, _: &str) -> EventStream {
            unreachable!("status() checks every dotfile")
        }

        async fn list(&self) -> EventStream {
            unreachable!("status() does not list dotfiles")
        }

        async fn deploy_all(&self, _: crate::dotfile_service::port::DeployOptions) -> EventStream {
            unreachable!("status() does not deploy dotfiles")
        }

        async fn deploy(
            &self,
            _: &str,
            _: crate::dotfile_service::port::DeployOptions,
        ) -> EventStream {
            unreachable!("status() does not deploy dotfiles")
        }

        async fn check_drift(&self) -> EventStream {
            let operation_info = test_operation_info();
            let skipped = |level, name: &str| PackageEvent::SpecSkipped {
                operation_info: operation_info.clone(),
                level,
                error: crate::package::port::PackageParseError::new(
                    PathBuf::from(format!("/packages/{name}.yml")),
                    crate::package::port::PackageParseKind::Unreadable(
                        crate::package::port::UnreadableSpecFile::CannotCreateIn {
                            directory: "/packages".into(),
                            cause: std::sync::Arc::new(std::io::Error::from(
                                std::io::ErrorKind::PermissionDenied,
                            )),
                        },
                    ),
                ),
            };
            let events = vec![
                PackageEvent::Warning {
                    operation_info: operation_info.clone(),
                    warning: "a relayed warning".into(),
                },
                skipped(crate::validation::ValidationLevel::Error, "bat"),
                skipped(crate::validation::ValidationLevel::Warning, "cat"),
                PackageEvent::CollisionsUnchecked {
                    operation_info: operation_info.clone(),
                    sources: vec![crate::package::event::UncheckedSource::SpecFile {
                        base: crate::package::event::BaseKind::PackageDirectory,
                        file: "bat.yml".to_string(),
                    }],
                },
                PackageEvent::Completed {
                    operation_info,
                    result: OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                        new_count: 0,
                        matches_not_recorded_count: 0,
                        drift_count: 0,
                        total_count: 0,
                        refused_count: 2,
                        unverified_count: 0,
                        orphan_count: 0,
                        unjudged_count: 0,
                        environment: "test".to_string(),
                        steps_completed: StepCount::new(0, 0),
                    }),
                },
            ];
            Box::pin(futures::stream::iter(events))
        }

        async fn track_standalone(
            &self,
            _: &str,
            _: &str,
            _: crate::dotfile_service::port::TrackMode,
        ) -> Result<EventStream, crate::namespace::NamespaceValidationError> {
            unreachable!("status() does not track dotfiles")
        }

        async fn track_for_package(
            &self,
            _: &str,
            _: &str,
            _: crate::dotfile_service::port::TrackMode,
        ) -> EventStream {
            unreachable!("status() does not track dotfiles")
        }
    }

    // A warning raises `warned` and a skipped spec does not: drift counts an
    // unloadable spec as a refusal, and counting it as a warning too would count
    // it twice. Neither test above can catch that, because each drives a stream
    // carrying only one kind of event. The line naming what drift could not check
    // for a shared target names the same specs, so it is neither counted nor
    // relayed either.
    #[tokio::test]
    async fn status_counts_a_warning_and_not_the_skipped_specs_as_warned() {
        use futures::StreamExt;

        let service = SyncServiceImpl::new(
            GitReachingDrift,
            DriftEmittingOneWarningAndTwoSkippedSpecs,
            crate::config::SelfieConfigBuilder::default()
                .environment("test-env")
                .package_directory("/tmp/selfie-packages")
                .build(),
            SudoPolicy::new(
                crate::sync_service::service::credential_egress_tests::RunningAs(
                    crate::privilege::Elevation::Unprivileged,
                ),
            ),
        );

        let events: Vec<PackageEvent> = service.status().await.collect().await;

        let warned = events.iter().find_map(|e| match e {
            PackageEvent::SyncDriftSummary { warned, .. } => Some(*warned),
            _ => None,
        });

        assert_eq!(warned, Some(1), "{events:?}");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, PackageEvent::CollisionsUnchecked { .. })),
            "{events:?}"
        );
    }
}

#[cfg(test)]
mod push_validation_tests {
    use super::*;

    fn write_package(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(format!("{name}.yml"));
        std::fs::write(&path, body).unwrap();
        PathBuf::from(format!("{name}.yml"))
    }

    #[test]
    fn an_informational_notice_does_not_block_a_push() {
        // `validate_changes_against` fails the push on ANY issue it collects, so
        // an informational notice reaching that list would block `sync push` for
        // every package using a provider-sourced dotfile — which is every correct
        // use of the feature.
        let temp = tempfile::TempDir::new().unwrap();
        let relative = write_package(
            temp.path(),
            "creds",
            "name: creds\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - command: op read op://Private/token\n    target: ~/.creds\n",
        );

        let result = gate(
            temp.path(),
            temp.path(),
            std::path::Path::new("/nonexistent/dotfiles"),
            &[crate::git::PathChange::new(
                relative,
                ChangeType::Modified,
                false,
            )],
            "test",
        );

        assert!(
            result.is_ok(),
            "an Info-only package must be pushable, got: {result:?}"
        );
    }

    #[test]
    fn a_real_validation_error_still_blocks_a_push() {
        // The counterpart: filtering notices must not have disarmed the gate.
        let temp = tempfile::TempDir::new().unwrap();
        let relative = write_package(
            temp.path(),
            "broken",
            "name: broken\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - source: a.tpl\n    command: op read x\n    target: ~/.creds\n",
        );

        let result = gate(
            temp.path(),
            temp.path(),
            std::path::Path::new("/nonexistent/dotfiles"),
            &[crate::git::PathChange::new(
                relative,
                ChangeType::Modified,
                false,
            )],
            "test",
        );

        assert!(
            matches!(result, Err(SyncError::ValidationFailed { .. })),
            "a package with a real error must still fail, got: {result:?}"
        );
    }

    #[test]
    fn an_unparsable_package_reports_where_without_saying_it_twice() {
        // The issue carries the line and column in a field of its own, so the
        // message beside it must not restate them, and must not quote the file: a
        // spec's `command:` entries name credential stores, and this issue reaches
        // the MCP server's JSON.
        let temp = tempfile::TempDir::new().unwrap();
        let relative = write_package(
            temp.path(),
            "broken",
            "name: broken\ndotfiles:\n  - command: op read op://Private/token\n    \
             target: ~/.creds\nenvironments: {oops\n",
        );

        let result = gate(
            temp.path(),
            temp.path(),
            std::path::Path::new("/nonexistent/dotfiles"),
            &[crate::git::PathChange::new(
                relative,
                ChangeType::Modified,
                false,
            )],
            "test",
        );

        let Err(SyncError::ValidationFailed { failures, .. }) = result else {
            panic!("an unparsable package must fail the push, got: {result:?}");
        };
        let issue = failures
            .first()
            .and_then(|failure| failure.issues.first())
            .expect("the failure must carry an issue");

        assert_eq!(
            issue.category,
            crate::sync_service::PushIssueCategory::ParseError
        );
        assert_eq!(issue.message.to_string(), "unclosed bracket '{'");
        assert_eq!(
            issue.location.map(|at| at.to_string()).as_deref(),
            Some("line 5, column 15")
        );
    }

    // The failure paths a rejected push lists, in the order it lists them.
    fn failed_paths(dir: &std::path::Path, changes: &[crate::git::PathChange]) -> Vec<String> {
        let result = gate(
            dir,
            dir,
            std::path::Path::new("/nonexistent/dotfiles"),
            changes,
            "test",
        );
        let Err(SyncError::ValidationFailed { failures }) = result else {
            panic!("the push must be refused, got: {result:?}");
        };
        failures
            .into_iter()
            .map(|failure| failure.path.display().to_string())
            .collect()
    }

    // Git reports changes in an order that differs between runs; the failures a
    // push lists must not follow it.
    #[test]
    fn per_file_failures_are_listed_by_path() {
        let temp = tempfile::TempDir::new().unwrap();
        let changes: Vec<_> = ["c", "a", "b"]
            .iter()
            .map(|name| {
                let path = write_package(temp.path(), name, "environments: {oops\n");
                crate::git::PathChange::new(path, ChangeType::Modified, false)
            })
            .collect();

        assert_eq!(
            failed_paths(temp.path(), &changes),
            ["a.yml", "b.yml", "c.yml"]
        );
    }

    // A name collision takes its place in the list by its path, not ahead of the
    // changed files.
    #[test]
    fn a_name_collision_is_listed_among_the_failures_by_path() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::write(temp.path().join("m.yml"), "name: m\n").unwrap();
        std::fs::write(temp.path().join("m.yaml"), "name: m\n").unwrap();
        let broken_first = write_package(temp.path(), "a", "environments: {oops\n");
        let broken_last = write_package(temp.path(), "z", "environments: {oops\n");
        let changes = [
            crate::git::PathChange::new(broken_last, ChangeType::Modified, false),
            crate::git::PathChange::new(broken_first, ChangeType::Modified, false),
        ];

        let paths = failed_paths(temp.path(), &changes);

        assert_eq!(paths, ["a.yml", "m.yaml", "z.yml"]);
    }

    // The collision is reported at the first of its files. When that file is also
    // a changed spec with errors of its own, the path is one failure holding both.
    #[test]
    fn a_collision_and_a_changed_file_at_one_path_are_one_failure() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::write(temp.path().join("m.yml"), "name: m\n").unwrap();
        std::fs::write(temp.path().join("m.yaml"), "environments: {oops\n").unwrap();
        let changes = [crate::git::PathChange::new(
            "m.yaml",
            ChangeType::Modified,
            false,
        )];

        let result = gate(
            temp.path(),
            temp.path(),
            std::path::Path::new("/nonexistent/dotfiles"),
            &changes,
            "test",
        );
        let Err(SyncError::ValidationFailed { failures }) = result else {
            panic!("the push must be refused, got: {result:?}");
        };

        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].path, Path::new("m.yaml"));
        let categories: Vec<_> = failures[0].issues.iter().map(|i| i.category).collect();
        assert_eq!(
            categories,
            [
                crate::sync_service::PushIssueCategory::NameCollision,
                crate::sync_service::PushIssueCategory::ParseError
            ]
        );
    }

    // A mock that reads the specs that are on disk.
    fn reading_specs() -> crate::fs::MockFileSystem {
        let mut fs = crate::fs::MockFileSystem::default();
        fs.mock_no_irregular_files();
        fs.expect_read_file().returning(|path| {
            std::fs::read_to_string(path).map_err(|e| crate::fs::FileSystemError::IoError(e.into()))
        });
        fs
    }

    // With nothing changed there is nothing to be private, so no spec is read: the mock
    // answers no call.
    #[test]
    fn no_spec_is_read_when_no_file_changed() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::write(temp.path().join("bat.yml"), "name: [bat\n").unwrap();
        let specs = SpecDirectories::resolve(
            &crate::fs::RealFileSystem,
            temp.path(),
            temp.path(),
            Path::new("/nonexistent/dotfiles"),
        )
        .read();

        let private = specs.private_among(&crate::fs::MockFileSystem::new(), "test", [].iter());

        assert!(private.files.is_empty());
        assert!(private.unread.is_none());
    }

    // The failures of a push whose spec directory holds `Foo.yml`, broken, and
    // `foo.yaml`, where git names the change `foo.yml`, as it does after a
    // case-only rename on a case-insensitive volume. `same` says whether the
    // file system answers that `foo.yml` and `Foo.yml` are one file. The
    // identities are mocked, so the case runs alike on any volume.
    fn failures_after_a_case_only_rename(
        same: bool,
    ) -> Vec<crate::sync_service::PackageValidationFailure> {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::write(temp.path().join("Foo.yml"), "environments: {oops\n").unwrap();
        std::fs::write(temp.path().join("foo.yaml"), "name: foo\n").unwrap();
        let changes = [crate::git::PathChange::new(
            "foo.yml",
            ChangeType::Modified,
            false,
        )];

        let mut fs = reading_specs();
        fs.expect_identity().returning(move |path| {
            let inode = match path.file_name().and_then(|name| name.to_str()) {
                Some("Foo.yml") => 1,
                Some("foo.yaml") => 2,
                Some("foo.yml") if same => 1,
                _ => 3,
            };
            Ok(crate::fs::FileIdentity::new(1, inode))
        });
        let specs = SpecDirectories::resolve(
            &crate::fs::RealFileSystem,
            temp.path(),
            temp.path(),
            Path::new("/nonexistent/dotfiles"),
        )
        .read();

        let result = validate_changes_against(&fs, &specs, &changes, "test");
        let Err(SyncError::ValidationFailed { failures }) = result else {
            panic!("the push must be refused, got: {result:?}");
        };
        failures
    }

    // One file spelled two ways is one failure, under the directory's
    // spelling, holding the collision and the file's own issue. Which issue
    // that is depends on the volume: a parse error where `foo.yml` opens
    // `Foo.yml`, and a file error where it does not.
    #[test]
    fn two_spellings_of_one_file_are_one_failure() {
        let failures = failures_after_a_case_only_rename(true);

        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].path, Path::new("Foo.yml"));
        assert_eq!(failures[0].issues.len(), 2, "{failures:?}");
        assert_eq!(
            failures[0].issues[0].category,
            crate::sync_service::PushIssueCategory::NameCollision
        );
    }

    // Two spellings that are two files stay two failures.
    #[test]
    fn two_spellings_of_two_files_are_two_failures() {
        let paths: Vec<PathBuf> = failures_after_a_case_only_rename(false)
            .into_iter()
            .map(|failure| failure.path)
            .collect();

        assert_eq!(paths, [PathBuf::from("Foo.yml"), PathBuf::from("foo.yml")]);
    }

    // With identity unreadable, a change to a name the directory lists one file
    // for is reported under that file's spelling, the file whose collisions
    // were checked.
    #[test]
    fn a_change_to_a_names_only_file_is_reported_under_its_listed_spelling() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::write(temp.path().join("Foo.yml"), "environments: {oops\n").unwrap();
        let changes = [crate::git::PathChange::new(
            "foo.yml",
            ChangeType::Modified,
            false,
        )];
        let mut fs = reading_specs();
        fs.expect_identity()
            .returning(|_| Err(crate::fs::FileSystemError::HomeDirNotFound));
        let specs = SpecDirectories::resolve(
            &crate::fs::RealFileSystem,
            temp.path(),
            temp.path(),
            Path::new("/nonexistent/dotfiles"),
        )
        .read();

        let result = validate_changes_against(&fs, &specs, &changes, "test");
        let Err(SyncError::ValidationFailed { failures }) = result else {
            panic!("the push must be refused, got: {result:?}");
        };

        let paths: Vec<PathBuf> = failures.into_iter().map(|failure| failure.path).collect();
        assert_eq!(paths, [PathBuf::from("Foo.yml")]);
    }

    // Two changes naming one file validate it once, so its issue is listed once.
    #[test]
    fn two_changes_naming_one_file_validate_it_once() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::write(temp.path().join("Foo.yml"), "environments: {oops\n").unwrap();
        let changes = [
            crate::git::PathChange::new("Foo.yml", ChangeType::Modified, false),
            crate::git::PathChange::new("foo.yml", ChangeType::Added, false),
        ];
        let mut fs = reading_specs();
        fs.expect_identity()
            .returning(|_| Ok(crate::fs::FileIdentity::new(1, 1)));
        let specs = SpecDirectories::resolve(
            &crate::fs::RealFileSystem,
            temp.path(),
            temp.path(),
            Path::new("/nonexistent/dotfiles"),
        )
        .read();

        let result = validate_changes_against(&fs, &specs, &changes, "test");
        let Err(SyncError::ValidationFailed { failures }) = result else {
            panic!("the push must be refused, got: {result:?}");
        };

        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].path, Path::new("Foo.yml"));
        assert_eq!(failures[0].issues.len(), 1, "{failures:?}");
    }
}

#[cfg(test)]
mod credential_egress_tests {
    //! Whether a credential in a git error survives the trip to the strings the
    //! CLI prints and the MCP server serializes.
    //!
    //! These build their `GitSyncError` through [`BoundedText`], as `run_git`
    //! does, so what they prove is that **nothing downstream re-leaks** — not
    //! that redaction fires on real git output. The tests in `git::adapter` that
    //! run an actual `git` against a loopback 401 are the ones that prove that,
    //! and they are the only ones that do.

    use futures::StreamExt;

    use super::*;
    use crate::git::{
        CommitId, FastForwardResult, GitSyncError, GitSyncProvider, RepoInfo, RepoStatus,
    };
    use crate::privilege::Elevation;
    use crate::sync_service::port::PushOptions;
    use test_common::{FIXTURE_TOKEN, assert_secret_free};

    // git 2.50.1's own output for a non-interactive fetch whose remote URL
    // carries a token as its username.
    fn leaky_git_stderr() -> String {
        format!(
            "fatal: could not read Password for 'http://{FIXTURE_TOKEN}@127.0.0.1:8731': \
             terminal prompts disabled"
        )
    }

    // Which git call fails.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum FailAt {
        RepoStatus,
        Push,
        // The push is refused because the remote has new commits.
        PushRejected,
    }

    // A `GitSyncProvider` that fails one operation with git's real leaky
    // stderr, cleaned exactly as `run_git` cleans it.
    //
    // Hand-written rather than `MockGitSyncProvider` because `SyncServiceImpl`
    // requires `Clone`, which mockall does not generate.
    #[derive(Clone)]
    struct GitFailingWith {
        fail_at: FailAt,
    }

    impl GitFailingWith {
        fn error(&self) -> GitSyncError {
            GitSyncError::OperationFailed {
                operation: "git push",
                message: BoundedText::bound(leaky_git_stderr().as_bytes()),
            }
        }
    }

    impl GitSyncProvider for GitFailingWith {
        fn discover_repo(&self, path: &Path) -> Result<RepoInfo, GitSyncError> {
            Ok(RepoInfo {
                root: path.to_path_buf(),
                branch: Some("main".to_string()),
                pulls_from: Some(crate::git::RemoteBranch::new("origin".to_string(), "main")),
            })
        }

        fn repo_status(&self, _: &Path) -> Result<RepoStatus, GitSyncError> {
            if self.fail_at == FailAt::RepoStatus {
                return Err(self.error());
            }
            Ok(RepoStatus {
                changes: vec![crate::git::PathChange::new(
                    "starship.yml",
                    crate::git::ChangeType::Modified,
                    false,
                )],
            })
        }

        fn upstream(&self, _: &Path) -> Result<crate::git::Upstream, GitSyncError> {
            Ok(crate::git::Upstream::IN_STEP)
        }

        fn push_destination(&self, _: &Path) -> Result<crate::git::PushDestination, GitSyncError> {
            Ok(crate::git::PushDestination::upstream())
        }

        fn stage_files(&self, _: &Path, _: &[PathChange]) -> Result<(), GitSyncError> {
            Ok(())
        }

        fn commit(&self, _: &Path, _: &[PathChange], _: &str) -> Result<CommitId, GitSyncError> {
            Ok(CommitId("abc1234def".to_string()))
        }

        fn check_push(&self, _: &Path) -> Result<(), GitSyncError> {
            unreachable!("the branch has an upstream")
        }

        fn push(&self, _: &Path) -> Result<(), GitSyncError> {
            match self.fail_at {
                FailAt::Push => Err(self.error()),
                FailAt::PushRejected => Err(GitSyncError::PushRejected),
                FailAt::RepoStatus => Ok(()),
            }
        }

        fn fetch(&self, _: &Path) -> Result<crate::git::Fetched, GitSyncError> {
            Ok(crate::git::Fetched::Found)
        }

        fn fast_forward(&self, _: &Path) -> Result<FastForwardResult, GitSyncError> {
            Ok(FastForwardResult::AlreadyUpToDate)
        }

        fn diff_commits(
            &self,
            _: &Path,
            _: &CommitId,
            _: &CommitId,
        ) -> Result<Vec<crate::git::ChangedFile>, GitSyncError> {
            Ok(Vec::new())
        }
    }

    // Never called: neither `prepare_push` nor `execute_push` touches it.
    #[derive(Clone)]
    pub(super) struct UnusedDotfileService;

    impl DotfileService for UnusedDotfileService {
        async fn list_of(&self, _: &str) -> EventStream {
            unreachable!("status() does not list dotfiles")
        }

        async fn check_drift_of(&self, _: &str) -> EventStream {
            unreachable!("status() checks every dotfile")
        }

        async fn list(&self) -> EventStream {
            unreachable!("the push paths do not list dotfiles")
        }

        async fn deploy_all(&self, _: crate::dotfile_service::port::DeployOptions) -> EventStream {
            unreachable!("the push paths do not deploy dotfiles")
        }

        async fn deploy(
            &self,
            _: &str,
            _: crate::dotfile_service::port::DeployOptions,
        ) -> EventStream {
            unreachable!("the push paths do not deploy dotfiles")
        }

        async fn check_drift(&self) -> EventStream {
            unreachable!("only `status` checks drift")
        }

        async fn track_standalone(
            &self,
            _: &str,
            _: &str,
            _: crate::dotfile_service::port::TrackMode,
        ) -> Result<EventStream, crate::namespace::NamespaceValidationError> {
            unreachable!("the push paths do not track dotfiles")
        }

        async fn track_for_package(
            &self,
            _: &str,
            _: &str,
            _: crate::dotfile_service::port::TrackMode,
        ) -> EventStream {
            unreachable!("the push paths do not track dotfiles")
        }
    }

    // A privilege port reporting a fixed answer, so these tests do not depend on
    // how the suite was invoked.
    #[derive(Clone, Copy, Debug)]
    pub(super) struct RunningAs(pub(super) Elevation);

    impl Privilege for RunningAs {
        fn elevation(&self) -> Elevation {
            self.0
        }
    }

    fn service(
        fail_at: FailAt,
    ) -> SyncServiceImpl<GitFailingWith, UnusedDotfileService, RunningAs> {
        service_running_as(fail_at, Elevation::Unprivileged)
    }

    fn service_running_as(
        fail_at: FailAt,
        elevation: Elevation,
    ) -> SyncServiceImpl<GitFailingWith, UnusedDotfileService, RunningAs> {
        SyncServiceImpl::new(
            GitFailingWith { fail_at },
            UnusedDotfileService,
            // Built with the crate's own types: `test_common` links `selfie` as
            // an external crate, so its `SelfieConfig` is a different type here.
            crate::config::SelfieConfigBuilder::default()
                .environment("test-env")
                .package_directory("/tmp/selfie-packages")
                .build(),
            SudoPolicy::new(RunningAs(elevation)),
        )
    }

    // The event-stream exit: an `OperationFailure::Git` reaches
    // `PackageEvent::Completed`, which the CLI prints and which
    // `event_collector` serializes into the MCP tool result as
    // `{"status":"failure","error": <this>}`.
    #[tokio::test]
    async fn a_failed_push_keeps_the_credential_out_of_every_event() {
        // No new commits: a push that would make one is refused before git runs,
        // and this is about the push step's own failure.
        let stream = service(FailAt::Push).execute_push(vec![]).await;

        let events: Vec<PackageEvent> = stream.collect().await;
        assert!(!events.is_empty(), "the scan must have something to scan");

        // Every event, not the one the leak was expected in.
        for event in &events {
            assert_secret_free(&format!("{event:?}"), FIXTURE_TOKEN, "a PackageEvent Debug");
        }

        let failure = events
            .iter()
            .find_map(|e| match e {
                PackageEvent::Completed {
                    result: OperationResult::Failure(f),
                    ..
                } => Some(f),
                _ => None,
            })
            .expect("the push must have failed");

        // Exactly what `event_collector.rs` puts in the MCP JSON.
        let rendered = format!("{failure}");
        assert_secret_free(&rendered, FIXTURE_TOKEN, "the MCP-facing failure string");
        // Control: git's message really did travel this far, so the scan above
        // was not passing on an empty or generic error.
        assert!(
            rendered.contains("could not read Password"),
            "git's diagnosis must survive redaction, got: {rendered}"
        );
    }

    // The text of the failure a push ends with.
    async fn push_failure_text(fail_at: FailAt) -> String {
        let events: Vec<PackageEvent> = service(fail_at).execute_push(vec![]).await.collect().await;
        events
            .iter()
            .find_map(|e| match e {
                PackageEvent::Completed {
                    result: OperationResult::Failure(f),
                    ..
                } => Some(f.to_string()),
                _ => None,
            })
            .expect("the push must have failed")
    }

    #[tokio::test]
    async fn a_rejected_push_says_to_merge_or_rebase() {
        let text = push_failure_text(FailAt::PushRejected).await;

        assert_eq!(
            text,
            "Push failed: the remote has commits this machine lacks. Merge or rebase onto them with git, then push again. \
             Your commits are preserved locally."
        );
    }

    #[tokio::test]
    async fn a_push_that_fails_for_another_reason_gives_no_merge_advice() {
        let text = push_failure_text(FailAt::Push).await;

        assert!(!text.contains("Merge or rebase"), "got: {text}");
        assert!(
            text.ends_with("Your commits are preserved locally."),
            "got: {text}"
        );
    }

    // Each progress step's kind, "waiting" or "local", with its message.
    fn steps(events: &[PackageEvent]) -> Vec<(&'static str, String)> {
        use crate::package::event::StepKind;

        events
            .iter()
            .filter_map(|e| match e {
                PackageEvent::Progress { kind, message, .. } => {
                    let kind = match kind {
                        StepKind::Waiting(_) => "waiting",
                        StepKind::Local => "local",
                    };
                    Some((kind, message.to_string()))
                }
                _ => None,
            })
            .collect()
    }

    // How each waiting step ended, in order.
    fn endings(events: &[PackageEvent]) -> Vec<StepEnding> {
        events
            .iter()
            .filter_map(|e| match e {
                PackageEvent::StepEnded { ending, .. } => Some(*ending),
                _ => None,
            })
            .collect()
    }

    // A fetch talks to the remote and waits on it; the fast-forward that follows
    // is a local git merge.
    #[tokio::test]
    async fn a_pull_waits_on_the_fetch_and_not_the_merge() {
        // The push fixture fails only a push, so a pull reaches both steps.
        let events: Vec<PackageEvent> = service(FailAt::Push).pull().await.collect().await;

        assert_eq!(
            steps(&events),
            vec![
                ("waiting", "Fetching from remote 'origin'".to_string()),
                ("local", "Merging remote changes".to_string()),
            ],
            "{events:?}"
        );
        assert_eq!(endings(&events), vec![StepEnding::Succeeded], "{events:?}");
        let fetch = events.iter().find_map(|event| match event {
            PackageEvent::Progress { message, .. } => Some(crate::parts::values_of(message)),
            _ => None,
        });
        assert_eq!(fetch, Some(vec!["origin".to_string()]));
    }

    #[tokio::test]
    async fn a_push_waits_on_the_push_and_names_the_remote() {
        // The push step is sent before the push is tried, so a failing push
        // still shows it, and ends it as failed.
        let events: Vec<PackageEvent> = service(FailAt::Push)
            .execute_push(vec![])
            .await
            .collect()
            .await;

        assert_eq!(
            steps(&events).last(),
            Some(&("waiting", "Pushing to remote 'origin'".to_string())),
            "{events:?}"
        );
        assert_eq!(endings(&events), vec![StepEnding::Failed], "{events:?}");
    }

    mod commits {
        use super::*;
        use std::sync::{Arc, Mutex};

        // Records what each stage and commit was handed, so a test can see
        // which paths a commit was told to record.
        #[derive(Clone, Default)]
        struct RecordingGit {
            calls: Arc<Mutex<Vec<String>>>,
            // A commit of exactly this file is refused.
            refused: Option<&'static str>,
            // The branch has no upstream.
            detached: bool,
        }

        impl RecordingGit {
            fn record(&self, call: &str, files: &[PathChange]) {
                let files: Vec<_> = files.iter().map(|f| f.path.display().to_string()).collect();
                self.calls
                    .lock()
                    .unwrap()
                    .push(format!("{call} {}", files.join(" ")));
            }
        }

        impl GitSyncProvider for RecordingGit {
            fn discover_repo(&self, path: &Path) -> Result<RepoInfo, GitSyncError> {
                Ok(RepoInfo {
                    root: path.to_path_buf(),
                    branch: Some("main".to_string()),
                    pulls_from: Some(crate::git::RemoteBranch::new("origin".to_string(), "main")),
                })
            }

            fn repo_status(&self, _: &Path) -> Result<RepoStatus, GitSyncError> {
                Ok(RepoStatus::default())
            }

            fn upstream(&self, _: &Path) -> Result<crate::git::Upstream, GitSyncError> {
                Ok(if self.detached {
                    crate::git::Upstream::Missing(crate::git::MissingUpstream::DetachedHead)
                } else {
                    crate::git::Upstream::IN_STEP
                })
            }

            fn push_destination(
                &self,
                _: &Path,
            ) -> Result<crate::git::PushDestination, GitSyncError> {
                Ok(crate::git::PushDestination::upstream())
            }

            fn stage_files(&self, _: &Path, files: &[PathChange]) -> Result<(), GitSyncError> {
                self.record("stage", files);
                Ok(())
            }

            fn commit(
                &self,
                _: &Path,
                files: &[PathChange],
                _: &str,
            ) -> Result<CommitId, GitSyncError> {
                self.record("commit", files);
                if let Some(refused) = self.refused
                    && let [file] = files
                    && file.path == Path::new(refused)
                {
                    return Err(GitSyncError::NotAsListed {
                        path: refused.into(),
                    });
                }
                Ok(CommitId("abc1234def".to_string()))
            }

            fn check_push(&self, _: &Path) -> Result<(), GitSyncError> {
                unreachable!("the branch has an upstream")
            }

            fn push(&self, _: &Path) -> Result<(), GitSyncError> {
                Ok(())
            }

            fn fetch(&self, _: &Path) -> Result<crate::git::Fetched, GitSyncError> {
                Ok(crate::git::Fetched::Found)
            }

            fn fast_forward(&self, _: &Path) -> Result<FastForwardResult, GitSyncError> {
                Ok(FastForwardResult::AlreadyUpToDate)
            }

            fn diff_commits(
                &self,
                _: &Path,
                _: &CommitId,
                _: &CommitId,
            ) -> Result<Vec<crate::git::ChangedFile>, GitSyncError> {
                Ok(Vec::new())
            }
        }

        fn service(git: &RecordingGit) -> impl SyncService {
            SyncServiceImpl::new(
                git.clone(),
                UnusedDotfileService,
                crate::config::SelfieConfigBuilder::default()
                    .environment("test-env")
                    .package_directory("/tmp/selfie-packages")
                    .build(),
                SudoPolicy::new(RunningAs(Elevation::Unprivileged)),
            )
        }

        fn group(file: &str, package: &str) -> ConfirmedCommit {
            ConfirmedCommit {
                files: vec![crate::git::PathChange::new(
                    file,
                    ChangeType::Modified,
                    false,
                )],
                message: format!("chore({package}): update package spec"),
            }
        }

        async fn push(git: &RecordingGit, commits: Vec<ConfirmedCommit>) -> Vec<PackageEvent> {
            service(git).execute_push(commits).await.collect().await
        }

        fn succeeded(events: &[PackageEvent]) -> bool {
            events.iter().any(|e| {
                matches!(
                    e,
                    PackageEvent::Completed {
                        result: OperationResult::Success(_),
                        ..
                    }
                )
            })
        }

        // Nothing after the refused commit is made or pushed, and the refusal counts
        // what was made before it.
        #[tokio::test]
        async fn a_refused_commit_says_how_many_were_made_before_it() {
            let files = ["foo.yml", "bar.yml", "baz.yml"];
            for (refused, kept) in [
                ("foo.yml", ""),
                (
                    "bar.yml",
                    ". The commit made before it is in your repository and was not pushed",
                ),
                (
                    "baz.yml",
                    ". The 2 commits made before it are in your repository and were not pushed",
                ),
            ] {
                let git = RecordingGit {
                    refused: Some(refused),
                    ..RecordingGit::default()
                };

                let groups = files.map(|file| group(file, file)).to_vec();
                let events = push(&git, groups).await;

                let failure = events.iter().find_map(|event| match event {
                    PackageEvent::Completed {
                        result: OperationResult::Failure(failure),
                        ..
                    } => Some(failure.to_string()),
                    _ => None,
                });
                let refusal = GitSyncError::NotAsListed {
                    path: refused.into(),
                };
                assert_eq!(failure, Some(format!("Failed to commit: {refusal}{kept}")));
            }
        }

        // The MCP server and the CLI call this apart from `prepare_push`, so it
        // refuses by itself, before it stages anything.
        #[tokio::test]
        async fn a_push_without_an_upstream_stages_and_commits_nothing() {
            let git = RecordingGit {
                detached: true,
                ..RecordingGit::default()
            };

            let events = push(
                &git,
                vec![ConfirmedCommit {
                    files: vec![crate::git::PathChange::new(
                        "a.yml",
                        ChangeType::Modified,
                        false,
                    )],
                    message: "chore(a): update package spec".to_string(),
                }],
            )
            .await;

            assert_eq!(*git.calls.lock().unwrap(), Vec::<String>::new());
            assert!(
                matches!(
                    events.last(),
                    Some(PackageEvent::Completed {
                        result: OperationResult::Failure(OperationFailure::Git(failure)),
                        ..
                    }) if failure.step() == GitStep::CheckStatus
                        && failure.error().kind() == "detached_head"
                ),
                "{events:?}"
            );
        }

        // A commit's step names its message and the push step its remote, each
        // as a name, so a terminal can escape them. The line break a commit
        // message ends with is not part of what the step names.
        #[tokio::test]
        async fn a_pushs_steps_name_the_commit_message_and_the_remote() {
            let git = RecordingGit::default();
            let mut commit = group("a.yml", "a");
            commit.message = "fix: a\u{200B}b\n\nwhy\n".to_string();

            let events = push(&git, vec![commit]).await;

            let named: Vec<(String, Vec<String>)> = events
                .iter()
                .filter_map(|event| match event {
                    PackageEvent::Progress { message, .. } => {
                        Some((message.to_string(), crate::parts::values_of(message)))
                    }
                    _ => None,
                })
                .collect();
            let message = "fix: a\u{200B}b\n\nwhy";
            assert_eq!(
                named,
                [
                    (format!("Committing: {message}"), vec![message.to_string()]),
                    (
                        "Pushing to remote 'origin'".to_string(),
                        vec!["origin".to_string()]
                    ),
                ],
                "{events:?}"
            );
        }

        // Two groups with different files, so a commit handed every file, or
        // the first group's, is told apart from one handed its own.
        #[tokio::test]
        async fn each_commit_is_handed_exactly_the_files_it_staged() {
            let git = RecordingGit::default();

            let events = push(
                &git,
                vec![
                    group("starship.yml", "starship"),
                    ConfirmedCommit {
                        files: vec![
                            crate::git::PathChange::new("foo/rc", ChangeType::Modified, false),
                            crate::git::PathChange::new("foo.yml", ChangeType::Modified, false),
                        ],
                        message: "chore(foo): update dotfile".to_string(),
                    },
                ],
            )
            .await;

            assert!(
                succeeded(&events),
                "expected the push to succeed: {events:?}"
            );
            assert_eq!(
                *git.calls.lock().unwrap(),
                [
                    "stage starship.yml",
                    "commit starship.yml",
                    "stage foo/rc foo.yml",
                    "commit foo/rc foo.yml",
                ]
            );
        }
    }

    // selfie-adsm. Sync was not covered by selfie-tcu2's refusal: it holds a
    // `DotfileService` that carries the gate, but only ever calls `check_drift`,
    // which is correctly ungated -- so nothing in the sync path consulted it.
    // Committing and pushing as root leaves root-owned objects, refs and index
    // entries in a repository the user owns, and unlike deploy state that does
    // not self-heal.
    mod running_under_sudo {
        use super::*;

        // Panics on every call, so a passing test proves the refusal fired
        // *before* git was reached rather than merely instead of reporting its
        // result. Asserting on the returned error alone would not: a gate placed
        // after the git work returns the same error.
        #[derive(Clone)]
        struct GitThatMustNotRun;

        const NEVER: &str = "git must not be reached when the run is refused";

        impl GitSyncProvider for GitThatMustNotRun {
            fn discover_repo(&self, _: &Path) -> Result<RepoInfo, GitSyncError> {
                unreachable!("{NEVER}")
            }
            fn repo_status(&self, _: &Path) -> Result<RepoStatus, GitSyncError> {
                unreachable!("{NEVER}")
            }
            fn upstream(&self, _: &Path) -> Result<crate::git::Upstream, GitSyncError> {
                unreachable!("a refused run reads no upstream")
            }

            fn push_destination(
                &self,
                _: &Path,
            ) -> Result<crate::git::PushDestination, GitSyncError> {
                unreachable!("a refused run reads no push destination")
            }

            fn stage_files(&self, _: &Path, _: &[PathChange]) -> Result<(), GitSyncError> {
                unreachable!("{NEVER}")
            }
            fn commit(
                &self,
                _: &Path,
                _: &[PathChange],
                _: &str,
            ) -> Result<CommitId, GitSyncError> {
                unreachable!("{NEVER}")
            }
            fn check_push(&self, _: &Path) -> Result<(), GitSyncError> {
                unreachable!("the branch has an upstream")
            }

            fn push(&self, _: &Path) -> Result<(), GitSyncError> {
                unreachable!("{NEVER}")
            }
            fn fetch(&self, _: &Path) -> Result<crate::git::Fetched, GitSyncError> {
                unreachable!("{NEVER}")
            }
            fn fast_forward(&self, _: &Path) -> Result<FastForwardResult, GitSyncError> {
                unreachable!("{NEVER}")
            }
            fn diff_commits(
                &self,
                _: &Path,
                _: &CommitId,
                _: &CommitId,
            ) -> Result<Vec<crate::git::ChangedFile>, GitSyncError> {
                unreachable!("{NEVER}")
            }
        }

        fn refusing() -> SyncServiceImpl<GitThatMustNotRun, UnusedDotfileService, RunningAs> {
            SyncServiceImpl::new(
                GitThatMustNotRun,
                UnusedDotfileService,
                crate::config::SelfieConfigBuilder::default()
                    .environment("test-env")
                    .package_directory("/tmp/selfie-packages")
                    .build(),
                SudoPolicy::new(RunningAs(Elevation::Sudo)),
            )
        }

        fn refused(events: &[PackageEvent]) -> bool {
            events.iter().any(|e| {
                matches!(
                    e,
                    PackageEvent::Completed {
                        result: OperationResult::Failure(OperationFailure::Privilege(_)),
                        ..
                    }
                )
            })
        }

        // Any git call panics, so a refusal here came before git ran. A second
        // commit with a good message shows one blank message stops them all.
        #[tokio::test]
        async fn a_blank_commit_message_is_refused_before_git_runs() {
            for blank in ["", " \n\t"] {
                let unprivileged = || {
                    SyncServiceImpl::new(
                        GitThatMustNotRun,
                        UnusedDotfileService,
                        crate::config::SelfieConfigBuilder::default()
                            .environment("test-env")
                            .package_directory("/tmp/selfie-packages")
                            .build(),
                        SudoPolicy::new(RunningAs(Elevation::Unprivileged)),
                    )
                };

                let error = unprivileged()
                    .prepare_push(
                        &PushOptions {
                            mode: PushMode::Batch {
                                message: Some(blank.to_string()),
                            },
                            ..PushOptions::default()
                        },
                        &|_| {},
                    )
                    .await
                    .expect_err("a blank message must not prepare a push");
                assert!(matches!(error, SyncError::BlankMessage), "{error:?}");
                assert_eq!(error.to_string(), crate::sync_service::BLANK_COMMIT_MESSAGE);

                let commit = |message: &str| ConfirmedCommit {
                    files: vec![crate::git::PathChange::new(
                        "starship.yml",
                        ChangeType::Modified,
                        false,
                    )],
                    message: message.to_string(),
                };
                let events: Vec<PackageEvent> = unprivileged()
                    .execute_push(vec![commit("chore: update"), commit(blank)])
                    .await
                    .collect()
                    .await;
                assert!(
                    matches!(
                        events.last(),
                        Some(PackageEvent::Completed {
                            result: OperationResult::Failure(OperationFailure::BlankCommitMessage),
                            ..
                        })
                    ),
                    "{events:?}"
                );
            }
        }

        // Refused at the query step, ahead of the git work, because the CLI
        // prompts per proposed commit between prepare and execute. Gating only
        // `execute_push` would walk the user through every prompt first.
        #[tokio::test]
        async fn prepare_push_is_refused_before_git_runs() {
            let error = refusing()
                .prepare_push(&PushOptions::default(), &|_| {})
                .await
                .expect_err("a sudo run must not prepare a push");

            assert!(
                matches!(error, SyncError::Privilege(_)),
                "expected a privilege refusal, got: {error:?}"
            );
        }

        // Checked separately from `prepare_push` because the two are separate
        // trait methods, and the MCP server calls them as separate tool
        // invocations -- nothing guarantees the query ran first.
        #[tokio::test]
        async fn execute_push_is_refused_before_git_runs() {
            let events: Vec<PackageEvent> = refusing()
                .execute_push(vec![ConfirmedCommit {
                    files: vec![crate::git::PathChange::new(
                        "starship.yml",
                        ChangeType::Modified,
                        false,
                    )],
                    message: "chore(starship): update package spec".to_string(),
                }])
                .await
                .collect()
                .await;

            assert!(refused(&events), "expected a privilege refusal: {events:?}");
        }

        #[tokio::test]
        async fn pull_is_refused_before_git_runs() {
            let events: Vec<PackageEvent> = refusing().pull().await.collect().await;

            assert!(refused(&events), "expected a privilege refusal: {events:?}");
        }

        // Both controls assert the run reached *validation*, not that it
        // succeeded: these fixtures name a `starship.yml` that is not on disk, so
        // `prepare_push` always ends in `ValidationFailed`. That is the useful
        // assertion anyway -- validation runs after `discover_repo` and
        // `repo_status`, so reaching it proves the run got well past the gate and
        // did real work, which `!matches!(.., Privilege(_))` alone would not.
        //
        // Without these two, every test above would still pass if the gate
        // refused unconditionally, and `sudo` would not be what is under test.
        fn reached_validation(result: &Result<PrepareResult, SyncError>) -> bool {
            matches!(result, Err(SyncError::ValidationFailed { .. }))
        }

        #[tokio::test]
        async fn real_root_may_still_push() {
            let result = service_running_as(FailAt::Push, Elevation::Root)
                .prepare_push(&PushOptions::default(), &|_| {})
                .await;

            assert!(
                reached_validation(&result),
                "a root run with no SUDO_UID must not be refused: {result:?}"
            );
        }

        #[tokio::test]
        async fn allow_sudo_overrides_the_sync_refusal() {
            let service = SyncServiceImpl::new(
                GitFailingWith {
                    fail_at: FailAt::Push,
                },
                UnusedDotfileService,
                crate::config::SelfieConfigBuilder::default()
                    .environment("test-env")
                    .package_directory("/tmp/selfie-packages")
                    .build(),
                SudoPolicy::new(RunningAs(Elevation::Sudo)).allowing_sudo(),
            );

            let result = service.prepare_push(&PushOptions::default(), &|_| {}).await;

            assert!(
                reached_validation(&result),
                "--allow-sudo must override the gate: {result:?}"
            );
        }
    }

    // The other MCP exit. `prepare_push` returns `SyncError` directly, and
    // `selfie_sync_push` renders it into its own error JSON without ever
    // touching the event stream — so the event scan above cannot cover it.
    #[tokio::test]
    async fn a_failed_prepare_keeps_the_credential_out_of_the_returned_error() {
        let error = service(FailAt::RepoStatus)
            .prepare_push(&PushOptions::default(), &|_| {})
            .await
            .expect_err("repo_status failed, so prepare must fail");

        let rendered = error.to_string();
        assert_secret_free(&rendered, FIXTURE_TOKEN, "a SyncError Display");
        assert_secret_free(&format!("{error:?}"), FIXTURE_TOKEN, "a SyncError Debug");
        assert!(
            rendered.contains("could not read Password"),
            "git's diagnosis must survive redaction, got: {rendered}"
        );
    }
}

#[cfg(test)]
mod name_collision_tests {
    use crate::git::PathChange;
    use crate::git::{
        CommitId, FastForwardResult, GitSyncError, GitSyncProvider, RepoInfo, RepoStatus,
    };
    use std::path::Path;

    // The repo is discovered by walking up from the package directory, so a
    // package directory below the repo root leaves the two distinct. Nothing
    // else in this file models that: the other git fake returns the path it was
    // handed, which makes root and package directory the same and hides every
    // bug about confusing them.
    #[derive(Clone)]
    struct GitWithRepoAboveThePackageDir {
        status: RepoStatus,
    }

    impl GitSyncProvider for GitWithRepoAboveThePackageDir {
        fn discover_repo(&self, path: &Path) -> Result<RepoInfo, GitSyncError> {
            Ok(RepoInfo {
                root: path
                    .parent()
                    .expect("the fixture nests the package directory")
                    .to_path_buf(),
                branch: Some("main".to_string()),
                pulls_from: Some(crate::git::RemoteBranch::new("origin".to_string(), "main")),
            })
        }

        fn repo_status(&self, _: &Path) -> Result<RepoStatus, GitSyncError> {
            Ok(self.status.clone())
        }

        fn upstream(&self, _: &Path) -> Result<crate::git::Upstream, GitSyncError> {
            Ok(crate::git::Upstream::IN_STEP)
        }

        fn push_destination(&self, _: &Path) -> Result<crate::git::PushDestination, GitSyncError> {
            Ok(crate::git::PushDestination::upstream())
        }

        fn stage_files(&self, _: &Path, _: &[PathChange]) -> Result<(), GitSyncError> {
            unreachable!("preparing a push stages nothing")
        }

        fn commit(&self, _: &Path, _: &[PathChange], _: &str) -> Result<CommitId, GitSyncError> {
            unreachable!("preparing a push commits nothing")
        }

        fn check_push(&self, _: &Path) -> Result<(), GitSyncError> {
            unreachable!("the branch has an upstream")
        }

        fn push(&self, _: &Path) -> Result<(), GitSyncError> {
            unreachable!("preparing a push pushes nothing")
        }

        fn fetch(&self, _: &Path) -> Result<crate::git::Fetched, GitSyncError> {
            unreachable!("preparing a push fetches nothing")
        }

        fn fast_forward(&self, _: &Path) -> Result<FastForwardResult, GitSyncError> {
            unreachable!("preparing a push merges nothing")
        }

        fn diff_commits(
            &self,
            _: &Path,
            _: &CommitId,
            _: &CommitId,
        ) -> Result<Vec<crate::git::ChangedFile>, GitSyncError> {
            unreachable!("only pull diffs commits")
        }
    }

    // A dotfile source belongs to the package its parent directory names, and
    // the spec that answers to that name lives in the package directory. Built
    // from the repo root instead, the set is empty whenever the package
    // directory is a subdirectory, so this file is reported ungrouped and left
    // out of the push -- the user's dotfile edit silently does not sync.
    #[tokio::test]
    async fn a_dotfile_source_is_grouped_when_the_package_dir_is_below_the_repo_root() {
        use crate::sync_service::port::{PushOptions, SyncService};

        let root = tempfile::tempdir().unwrap();
        let packages = root.path().join("packages");
        std::fs::create_dir_all(packages.join("starship")).unwrap();
        std::fs::write(
            packages.join("starship.yml"),
            "name: starship\nenvironments:\n  test-env:\n    install: \"true\"\n",
        )
        .unwrap();
        std::fs::write(packages.join("starship/starship.toml"), "x = 1\n").unwrap();

        let service = super::SyncServiceImpl::new(
            GitWithRepoAboveThePackageDir {
                status: RepoStatus {
                    changes: vec![crate::git::PathChange::new(
                        "packages/starship/starship.toml",
                        crate::git::ChangeType::Modified,
                        false,
                    )],
                },
            },
            crate::sync_service::service::credential_egress_tests::UnusedDotfileService,
            crate::config::SelfieConfigBuilder::default()
                .environment("test-env")
                .package_directory(&packages)
                .build(),
            super::SudoPolicy::new(
                crate::sync_service::service::credential_egress_tests::RunningAs(
                    crate::privilege::Elevation::Unprivileged,
                ),
            ),
        );

        let prepared = service
            .prepare_push(&PushOptions::default(), &|_| {})
            .await
            .expect("the fixture is valid, so preparing must succeed");

        assert!(
            prepared.warnings.is_empty(),
            "the file belongs to `starship`, so nothing is ungrouped: {:?}",
            prepared.warnings
        );
        let names: Vec<&str> = prepared
            .pending_commits
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, vec!["starship"], "got: {names:?}");
    }

    // A spec deleted from disk is pushed as its removal. Validation skips it,
    // since there is nothing to read, so the push is not refused for it.
    #[tokio::test]
    async fn a_deleted_spec_is_prepared_as_its_removal() {
        use crate::sync_service::port::{PushOptions, SyncService};

        let root = tempfile::tempdir().unwrap();
        let packages = root.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();

        let service = super::SyncServiceImpl::new(
            GitWithRepoAboveThePackageDir {
                status: RepoStatus {
                    changes: vec![crate::git::PathChange::new(
                        "packages/starship.yml",
                        crate::git::ChangeType::Deleted,
                        false,
                    )],
                },
            },
            crate::sync_service::service::credential_egress_tests::UnusedDotfileService,
            crate::config::SelfieConfigBuilder::default()
                .environment("test-env")
                .package_directory(&packages)
                .build(),
            super::SudoPolicy::new(
                crate::sync_service::service::credential_egress_tests::RunningAs(
                    crate::privilege::Elevation::Unprivileged,
                ),
            ),
        );

        let prepared = service
            .prepare_push(&PushOptions::default(), &|_| {})
            .await
            .expect("a deleted spec is not read, so preparing must succeed");

        let messages: Vec<&str> = prepared
            .pending_commits
            .iter()
            .map(|c| c.message.as_str())
            .collect();
        assert_eq!(messages, ["chore(starship): remove package spec"]);
    }

    use super::{SpecDirectories, name_collision_message};
    use crate::package::collect::NameTable;

    // The names several of `packages` and `dotfiles` claim, with the files, as the
    // push gate is handed them.
    fn ambiguous_in(packages: &[&str], dotfiles: &[&str]) -> Vec<(String, Vec<String>)> {
        let owned = |names: &[&str]| names.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        NameTable::of(owned(packages), owned(dotfiles), |name: &String| {
            Some(name.as_str())
        })
        .ambiguous()
        .map(|(name, files)| (name.to_string(), files.to_vec()))
        .collect()
    }

    // A push ships specs to a machine that will run `deploy` on them. Sending one
    // deploy refuses means the receiving machine finds out, which is the failure
    // this guard moves earlier.
    //
    // The rule worth testing is the one validation does not already cover. A
    // shadowing key reaches push as a validation error on its own, so a fixture
    // built on one exercises the validator and reports nothing about this
    // consult -- which is what the first version of this test did.
    const UNREADABLE_TOP_LEVEL: &str = "description: !!timestamp zz\n";

    fn push_result(spec: &str) -> Result<(), super::SyncError> {
        use super::{ChangeType, gate};

        let root = tempfile::tempdir().unwrap();
        let packages = root.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::write(packages.join("myapp.yml"), spec).unwrap();

        let changes = vec![crate::git::PathChange::new(
            "packages/myapp.yml",
            ChangeType::Modified,
            false,
        )];
        gate(
            root.path(),
            &packages,
            std::path::Path::new("/nonexistent/dotfiles"),
            &changes,
            "test-env",
        )
    }

    // An environment override is a feature working as intended. Validation surfaces
    // it as a notice, which a push does not refuse; a warning would.
    #[test]
    fn a_spec_with_an_override_can_be_pushed() {
        let spec = r#"name: myapp
dotfiles:
  - source: myapp/shared
    target: ~/.x
environments:
  test-env:
    install: "true"
    dotfiles:
      - source: myapp/env
        target: ~/.x
"#;
        assert!(push_result(spec).is_ok(), "{:?}", push_result(spec));
    }

    // Push asks deploy's question, so it cannot ship a file the receiving machine
    // will refuse. Every rule deploy refuses on is also a validation error today,
    // so no file makes the consult observable; this asks the helper directly, with
    // nothing reported, whether it would append the refusal.
    #[test]
    fn a_refusal_the_validator_did_not_report_is_appended() {
        let yaml = "name: myapp\nconfigs: []\nenvironments:\n  test-env:\n    install: \"true\"\n";
        let mut package: crate::package::Package = crate::yaml::parse(yaml).unwrap();
        package.set_source(
            std::path::PathBuf::from("/packages/myapp.yml"),
            yaml.to_string(),
            crate::package::SpecOrigin::PackageDirectory,
        );
        let refusal = package
            .spec_refusal("test-env")
            .expect("configs is refused");

        let issue = super::deploy_refusal_issue(&refusal, &[]).expect("nothing reported it yet");
        assert_eq!(
            issue.category,
            crate::sync_service::PushIssueCategory::DeployRefusal
        );
    }

    // An appended refusal names each unknown key as a part, so the push table
    // escapes it.
    #[test]
    fn an_appended_refusal_names_its_keys_as_parts() {
        let yaml = "name: myapp\nenvironments:\n  test-env:\n    install: \"true\"\n    \
                    \"au\\u200Bdt\": x\n";
        let mut package: crate::package::Package = crate::yaml::parse(yaml).unwrap();
        package.set_source(
            std::path::PathBuf::from("/packages/myapp.yml"),
            yaml.to_string(),
            crate::package::SpecOrigin::PackageDirectory,
        );
        let refusal = package
            .spec_refusal("test-env")
            .expect("the unknown key is refused");

        let issue = super::deploy_refusal_issue(&refusal, &[]).expect("nothing reported it yet");
        let crate::validation::IssueMessage::Message(message) = &issue.message else {
            panic!("expected parts, got {:?}", issue.message);
        };
        assert!(
            message
                .to_string()
                .starts_with("'selfie dotfiles deploy' would refuse this package: "),
            "{message}"
        );
        assert!(
            crate::parts::values_of(message).contains(&"au\u{200B}dt".to_string()),
            "{message:?}"
        );
    }

    // A refusal with two reasons, one of them reported by the validator, appends
    // only the other, so the reported key is not said twice.
    #[test]
    fn a_refusal_appends_only_the_reasons_the_validator_did_not_report() {
        let yaml = "name: myapp\nconfigs: []\nenvironments:\n  test-env:\n    install: \"true\"\n    \
                    audt: x\n";
        let mut package: crate::package::Package = crate::yaml::parse(yaml).unwrap();
        package.set_source(
            std::path::PathBuf::from("/packages/myapp.yml"),
            yaml.to_string(),
            crate::package::SpecOrigin::PackageDirectory,
        );
        let refusal = package
            .spec_refusal("test-env")
            .expect("configs and audt are refused");
        let reported = super::super::port::PackageValidationIssue {
            level: crate::validation::ValidationLevel::Error,
            category: crate::sync_service::PushIssueCategory::Validation(
                crate::validation::ValidationErrorCategory::InvalidValue,
            ),
            field: "configs".to_string(),
            message: "m".into(),
            location: None,
            suggestion: None,
        };

        let issue = super::deploy_refusal_issue(&refusal, &[reported])
            .expect("the environment's key was not reported");
        assert!(
            issue.message.to_string().contains("unknown field 'audt'"),
            "{}",
            issue.message
        );
        assert!(
            !issue.message.to_string().contains("configs"),
            "{}",
            issue.message
        );
    }

    // With nothing reported, every reason of a refusal is appended, the last one
    // included.
    #[test]
    fn a_refusal_appends_every_reason_the_validator_did_not_report() {
        let yaml = "name: myapp\nconfigs: []\nenvironments:\n  test-env:\n    install: \"true\"\n    \
                    audt: x\n";
        let mut package: crate::package::Package = crate::yaml::parse(yaml).unwrap();
        package.set_source(
            std::path::PathBuf::from("/packages/myapp.yml"),
            yaml.to_string(),
            crate::package::SpecOrigin::PackageDirectory,
        );
        let refusal = package
            .spec_refusal("test-env")
            .expect("configs and audt are refused");

        let issue = super::deploy_refusal_issue(&refusal, &[]).expect("nothing reported either");
        assert!(
            issue
                .message
                .to_string()
                .contains("unknown field 'configs'"),
            "{}",
            issue.message
        );
        assert!(
            issue.message.to_string().contains("unknown field 'audt'"),
            "{}",
            issue.message
        );
    }

    // Only an error at the refusal's field reports it: a warning there names a
    // lesser problem, so the refusal is still appended. An error at the same
    // field is the control.
    #[test]
    fn a_warning_at_the_refused_field_does_not_report_the_refusal() {
        let yaml = "name: myapp\nconfigs: []\nenvironments:\n  test-env:\n    install: \"true\"\n";
        let mut package: crate::package::Package = crate::yaml::parse(yaml).unwrap();
        package.set_source(
            std::path::PathBuf::from("/packages/myapp.yml"),
            yaml.to_string(),
            crate::package::SpecOrigin::PackageDirectory,
        );
        let refusal = package
            .spec_refusal("test-env")
            .expect("configs is refused");
        let at = |level| super::super::port::PackageValidationIssue {
            level,
            category: crate::sync_service::PushIssueCategory::Validation(
                crate::validation::ValidationErrorCategory::InvalidValue,
            ),
            field: refusal.reasons()[0].fields()[0].clone(),
            message: "m".into(),
            location: None,
            suggestion: None,
        };

        assert!(
            super::deploy_refusal_issue(
                &refusal,
                &[at(crate::validation::ValidationLevel::Warning)]
            )
            .is_some(),
            "a warning does not report the refusal"
        );
        assert!(
            super::deploy_refusal_issue(&refusal, &[at(crate::validation::ValidationLevel::Error)])
                .is_none(),
            "control: an error at the field does"
        );
    }

    // Errors only: a missing section also draws a warning about the current
    // environment, which is a different problem.
    fn error_count(spec: &str) -> usize {
        let Err(super::SyncError::ValidationFailed { failures }) = push_result(spec) else {
            panic!("the spec must be refused");
        };
        failures
            .iter()
            .flat_map(|f| &f.issues)
            .filter(|issue| issue.level == crate::validation::ValidationLevel::Error)
            .count()
    }

    // Each problem is reported once however many keys the refusal covers, and
    // for an environment key and a missing environment as for a top-level key.
    #[test]
    fn a_push_reports_each_refused_problem_once() {
        let two_keys = "name: myapp\n_dotfiles: []\nconfigs: []\nenvironments:\n  test-env:\n    install: \"true\"\n";
        assert_eq!(error_count(two_keys), 2, "two keys, two problems");

        let environment_key =
            "name: myapp\nenvironments:\n  test-env:\n    install: \"true\"\n    audt: \"x\"\n";
        assert_eq!(error_count(environment_key), 1, "one environment key");

        let no_environments = "name: myapp\nenvironments: {}\n";
        assert_eq!(error_count(no_environments), 1, "one missing section");
    }

    // A top level selfie could not read back is reported once, not twice.
    // Validation and deploy word this one rule identically, so the deduplication
    // below keeps a single entry; two wordings would arrive as two problems and a
    // reader could not tell that one fix clears both.
    //
    // Scoped to this rule. Other rules still reach push in both wordings, which is
    // tracked separately.
    #[test]
    fn a_push_reports_an_unchecked_top_level_once() {
        let spec = format!(
            "name: myapp\n{UNREADABLE_TOP_LEVEL}environments:\n  test-env:\n    install: \"true\"\n"
        );

        let Err(super::SyncError::ValidationFailed { failures }) = push_result(&spec) else {
            panic!("a push carrying a spec deploy would refuse must be refused");
        };
        let issues: Vec<_> = failures.iter().flat_map(|f| &f.issues).collect();
        assert_eq!(
            issues.len(),
            1,
            "one problem must be reported once, got: {issues:?}"
        );
        assert!(
            issues[0]
                .message
                .to_string()
                .contains("could not be checked"),
            "the entry must name the unread top level: {issues:?}"
        );
    }

    // A rule that reaches push as a validation error must not also arrive in
    // deploy's words. Two entries naming one problem read as two problems, and a
    // reader cannot tell that fixing the key clears both.
    #[test]
    fn a_push_reports_a_shadowing_key_once() {
        let spec =
            "name: myapp\n_dotfiles: []\nenvironments:\n  test-env:\n    install: \"true\"\n";

        let Err(super::SyncError::ValidationFailed { failures }) = push_result(spec) else {
            panic!("a shadowing key must be refused");
        };
        let issues: Vec<_> = failures.iter().flat_map(|f| &f.issues).collect();
        assert_eq!(
            issues.len(),
            1,
            "one problem must be reported once, got: {issues:?}"
        );
    }

    #[test]
    fn a_push_carrying_a_clean_spec_is_allowed() {
        let spec = "name: myapp\nenvironments:\n  test-env:\n    install: \"true\"\n";
        assert!(push_result(spec).is_ok(), "a spec deploy accepts must push");
    }

    #[test]
    fn a_push_touching_a_colliding_directory_is_refused() {
        use super::{ChangeType, gate};

        let root = tempfile::tempdir().unwrap();
        let packages = root.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        let spec = "name: neovim\nenvironments:\n  test-env:\n    install: \"true\"\n";
        std::fs::write(packages.join("Neovim.yml"), spec).unwrap();
        std::fs::write(packages.join("neovim.yml"), spec).unwrap();

        if std::fs::read_dir(&packages).unwrap().count() < 2 {
            eprintln!(
                "SKIPPED a_push_touching_a_colliding_directory_is_refused: this file \
                 system folds case, so the pair cannot be created"
            );
            return;
        }

        let changes = vec![crate::git::PathChange::new(
            "packages/neovim.yml",
            ChangeType::Modified,
            false,
        )];
        // `packages`, not the root: that is where this fixture puts the specs,
        // and the scan looks where the repository loads them from.
        let result = gate(
            root.path(),
            &packages,
            std::path::Path::new("/nonexistent/dotfiles"),
            &changes,
            "test-env",
        );

        let Err(error) = result else {
            panic!("a push carrying a case collision must be refused");
        };
        let rendered = format!("{error:?}");
        assert!(rendered.contains("NameCollision"), "got: {rendered}");
        assert!(rendered.contains("Neovim.yml"), "got: {rendered}");
    }

    // Reads a real directory, so it can only run where the colliding pair can
    // exist. Skipping is loud rather than silent: a quietly-skipped test looks
    // identical to a passing one.
    #[test]
    fn a_real_directory_holding_both_capitalizations_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Neovim.yml"), "name: Neovim").unwrap();
        std::fs::write(dir.path().join("neovim.yml"), "name: neovim").unwrap();

        let entries = std::fs::read_dir(dir.path()).unwrap().count();
        if entries < 2 {
            eprintln!(
                "SKIPPED a_real_directory_holding_both_capitalizations_is_reported: \
                 this file system folds case, so the pair cannot be created"
            );
            return;
        }

        let listing = SpecDirectories::resolve(
            &crate::fs::RealFileSystem,
            dir.path(),
            dir.path(),
            std::path::Path::new("/nonexistent"),
        )
        .read();
        let groups: Vec<Vec<String>> = listing
            .table
            .ambiguous()
            .map(|(_, files)| {
                files
                    .iter()
                    .map(|file| file.file_name().unwrap().to_string_lossy().into_owned())
                    .collect()
            })
            .collect();
        assert_eq!(groups, [vec!["Neovim.yml", "neovim.yml"]]);
    }

    fn group(names: &[&str]) -> Vec<(String, Vec<String>)> {
        ambiguous_in(names, &[])
    }

    // A dotfiles name the package directory claims is set aside, so its files are
    // not an ambiguity the gate refuses, however many there are; one the package
    // directory does not claim is.
    #[test]
    fn a_set_aside_dotfiles_name_is_not_an_ambiguity() {
        assert!(ambiguous_in(&["ruby.yml"], &["ruby.yml", "ruby.yaml"]).is_empty());
        assert_eq!(
            ambiguous_in(&["ruby.yml"], &["zed.yml", "zed.yaml"]),
            vec![(
                "zed".to_string(),
                vec!["zed.yaml".to_string(), "zed.yml".to_string()]
            )]
        );
    }

    // The pair a push must refuse. Both names are reported, so the message can
    // tell the user which files to rename, and the group is keyed by the
    // package name they collide on rather than by either file name.
    #[test]
    fn names_differing_only_by_case_are_one_group() {
        assert_eq!(
            group(&["Neovim.yml", "neovim.yml"]),
            vec![(
                "neovim".to_string(),
                vec!["Neovim.yml".to_string(), "neovim.yml".to_string()]
            )]
        );
    }

    // Distinct packages must not be grouped, or every push on a healthy
    // repository is refused.
    #[test]
    fn distinct_names_do_not_collide() {
        assert!(group(&["neovim.yml", "vim.yml", "emacs.yml"]).is_empty());
    }

    // A lone file is not a collision.
    #[test]
    fn a_single_file_is_not_a_collision() {
        assert!(group(&["Neovim.yml"]).is_empty());
    }

    // The repo root arrives canonicalized from the git adapter, while a package
    // directory arrives as written, symlinks unresolved. Comparing
    // the two verbatim decides that no changed file is a spec, and the whole
    // per-file gate -- the credential-egress refusal among it -- passes a push
    // it must refuse.
    //
    // A symlink is how the two spellings are made to differ on demand; a
    // `--package-directory /tmp/...` on a host where `/tmp` resolves elsewhere
    // reaches the same state without one.
    #[test]
    fn a_package_directory_named_through_a_symlink_is_still_validated() {
        use super::{ChangeType, gate};

        let temp = tempfile::tempdir().unwrap();
        let real_root = temp.path().join("repo");
        std::fs::create_dir_all(real_root.join("packages")).unwrap();
        std::fs::write(
            real_root.join("packages/neovim.yml"),
            "name: neovim\nenvironments: {}\n",
        )
        .unwrap();

        let linked_root = temp.path().join("link");
        std::os::unix::fs::symlink(&real_root, &linked_root).unwrap();

        let repo_root = std::fs::canonicalize(&real_root).unwrap();
        let changes = vec![crate::git::PathChange::new(
            "packages/neovim.yml",
            ChangeType::Modified,
            false,
        )];
        let result = gate(
            &repo_root,
            &linked_root.join("packages"),
            std::path::Path::new("/nonexistent/dotfiles"),
            &changes,
            "test",
        );

        let Err(error) = result else {
            panic!("a spec defining no environment must be refused however its directory is named");
        };
        assert!(
            format!("{error:?}").contains("neovim.yml"),
            "got: {error:?}"
        );
    }

    // A sync repository holds more YAML than selfie's. Treating all of it as
    // specs parses a CI workflow as a package and refuses the push over fields
    // it was never going to have -- `unknown field 'jobs'`, `unknown field
    // 'on'`, `at least one environment must be defined`. The repository reads
    // specs from the package directory and looks no deeper, so that is the rule
    // the push gate has to use as well.
    //
    // Needs no particular file system: nothing here depends on how the disk
    // compares names.
    #[test]
    fn yaml_that_is_not_a_spec_does_not_fail_a_push() {
        use super::{ChangeType, gate};

        let root = tempfile::tempdir().unwrap();
        let packages = root.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::create_dir_all(root.path().join(".github/workflows")).unwrap();
        std::fs::write(
            root.path().join(".github/workflows/ci.yml"),
            "name: CI\non: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n",
        )
        .unwrap();

        let changes = vec![crate::git::PathChange::new(
            ".github/workflows/ci.yml",
            ChangeType::Modified,
            false,
        )];
        let result = gate(
            root.path(),
            &packages,
            std::path::Path::new("/nonexistent/dotfiles"),
            &changes,
            "test-env",
        );

        assert!(
            result.is_ok(),
            "a workflow file is not a package spec: {result:?}"
        );
    }

    // The other half of the same rule: a `.yml` sitting in a subdirectory of
    // the package directory is not a spec either, because the repository lists
    // that directory without descending into it.
    #[test]
    fn yaml_below_the_package_directory_is_not_a_spec() {
        use super::{ChangeType, gate};

        let root = tempfile::tempdir().unwrap();
        let packages = root.path().join("packages");
        std::fs::create_dir_all(packages.join("starship")).unwrap();
        std::fs::write(
            packages.join("starship/config.yml"),
            "format: \"$all\"\nnot_a_selfie_spec: true\n",
        )
        .unwrap();

        let changes = vec![crate::git::PathChange::new(
            "packages/starship/config.yml",
            ChangeType::Modified,
            false,
        )];
        let result = gate(
            root.path(),
            &packages,
            std::path::Path::new("/nonexistent/dotfiles"),
            &changes,
            "test-env",
        );

        assert!(
            result.is_ok(),
            "a dotfile source that happens to be YAML is not a spec: {result:?}"
        );
    }

    // A dotfile source is associated with its package by looking for a spec of
    // the same name in the repo root. Probing `{name}.yml` and `{name}.yaml`
    // answers for one capitalization only, so a spec stored as `Starship.YML`
    // left `starship/starship.toml` ungrouped and out of the push.
    //
    // Only a case-sensitive file system separates the two implementations: on
    // one that folds case, `starship.yml` resolves to `Starship.YML` and the
    // path probe is rescued by the file system rather than by being right.
    // Skipping is loud, because a quietly-skipped test reads as a passing one.
    #[test]
    fn a_dotfile_source_finds_its_spec_under_any_capitalization() {
        use super::SpecDirectories;

        let root = tempfile::tempdir().unwrap();
        let spec = "name: starship\nenvironments:\n  test-env:\n    install: \"true\"\n";
        std::fs::write(root.path().join("Starship.YML"), spec).unwrap();

        if root.path().join("starship.yml").exists() {
            eprintln!(
                "SKIPPED a_dotfile_source_finds_its_spec_under_any_capitalization: this file \
                 system folds case, so a path probe finds the spec without folding names"
            );
            return;
        }

        let owners = SpecDirectories::resolve(
            &crate::fs::RealFileSystem,
            root.path(),
            root.path(),
            std::path::Path::new("/nonexistent"),
        )
        .read()
        .owners([]);

        assert_eq!(
            owners.of(std::path::Path::new("starship/starship.toml")),
            super::Owner::Source {
                package: "starship".to_string()
            },
            "a spec stored as `Starship.YML` must answer to `starship`"
        );
    }

    // The end-to-end half of the extension case, and it runs on every machine:
    // unlike two capitalizations, `neovim.yml` and `neovim.yaml` coexist on a
    // case-insensitive file system too. Nothing here needs a skip.
    #[test]
    fn a_push_touching_two_extensions_of_one_name_is_refused() {
        use super::{ChangeType, gate};

        let root = tempfile::tempdir().unwrap();
        let spec = "name: neovim\nenvironments:\n  test-env:\n    install: \"true\"\n";
        std::fs::write(root.path().join("neovim.yml"), spec).unwrap();
        std::fs::write(root.path().join("neovim.yaml"), spec).unwrap();
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            2,
            "both files must exist for this to test anything"
        );

        let changes = vec![crate::git::PathChange::new(
            "neovim.yml",
            ChangeType::Modified,
            false,
        )];
        let result = gate(
            root.path(),
            root.path(),
            std::path::Path::new("/nonexistent/dotfiles"),
            &changes,
            "test-env",
        );

        let Err(error) = result else {
            panic!("a push carrying two extensions of one name must be refused");
        };
        let rendered = format!("{error:?}");
        assert!(rendered.contains("NameCollision"), "got: {rendered}");
        assert!(rendered.contains("neovim.yaml"), "got: {rendered}");
        assert!(rendered.contains("neovim.yml"), "got: {rendered}");
        assert!(rendered.contains("different extensions"), "got: {rendered}");
    }

    // A package name is the stem, so two extensions claim one name exactly as
    // two capitalizations do. The loader reports the ambiguity, but only on the
    // machine that already has both files; push is where it can still be kept
    // out of everyone else's clone.
    #[test]
    fn the_same_stem_under_two_extensions_is_one_package() {
        let groups = group(&["neovim.yml", "neovim.yaml"]);
        assert_eq!(groups.len(), 1, "got: {groups:?}");
        assert_eq!(groups[0].1, vec!["neovim.yaml", "neovim.yml"]);
    }

    // Every way of spelling one name lands in a single group, so the refusal
    // names all of them at once rather than surfacing a new pair per push.
    #[test]
    fn case_and_extension_differences_group_together() {
        let groups = group(&["Neovim.yml", "neovim.YAML", "neovim.yml"]);
        assert_eq!(groups.len(), 1, "got: {groups:?}");
        assert_eq!(groups[0].1.len(), 3);
    }

    // Saying a `.yml`/`.yaml` pair will be discarded on checkout is false --
    // both survive -- and sends the reader hunting for a capitalization
    // difference that is not there.
    #[test]
    fn the_extension_refusal_does_not_blame_capitalization() {
        let rendered =
            name_collision_message(&["neovim.yaml".to_string(), "neovim.yml".to_string()])
                .to_string();

        assert!(rendered.contains("different extensions"), "got: {rendered}");
        assert!(!rendered.contains("case-insensitive"), "got: {rendered}");
        assert!(!rendered.contains("discards"), "got: {rendered}");
    }

    // The case refusal keeps the consequence that makes it urgent: a file is
    // destroyed on checkout, not merely a name left unresolvable.
    #[test]
    fn the_case_refusal_names_the_file_that_is_lost() {
        let rendered =
            name_collision_message(&["Neovim.yml".to_string(), "neovim.yml".to_string()])
                .to_string();

        assert!(rendered.contains("case-insensitive"), "got: {rendered}");
        assert!(rendered.contains("discards"), "got: {rendered}");
    }

    // The refusal for files claiming one name, whole, with each file named as a
    // name so the CLI escapes it.
    #[test]
    fn a_name_collision_names_each_file_as_a_name() {
        let refusal =
            name_collision_message(&["n\u{200B}v.yaml".to_string(), "n\u{200B}v.yml".to_string()]);

        assert_eq!(
            refusal.to_string(),
            "n\u{200B}v.yaml and n\u{200B}v.yml name the same package under different \
             extensions, so no command can resolve it. Rename or remove all but one before \
             pushing."
        );
        assert_eq!(
            crate::parts::values_of(&refusal),
            ["n\u{200B}v.yaml", "n\u{200B}v.yml"]
        );
    }

    // Folding is Unicode, matching the loader's name comparison.
    #[test]
    fn folding_is_not_ascii_only() {
        assert_eq!(group(&["\u{dc}nicode.yml", "\u{fc}nicode.yml"]).len(), 1);
    }

    // Three-way collisions report every file, not just the first pair.
    #[test]
    fn every_colliding_file_is_reported() {
        let groups = group(&["NEOVIM.yml", "Neovim.yml", "neovim.yml"]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].1.len(), 3);
    }

    // A collision already on disk is not created by the push that carries it,
    // and a change to a dotfile source touches no spec at all. Scanning only
    // the directories of changed specs would look everywhere except the one
    // place specs live.
    #[test]
    fn a_push_carrying_only_dotfile_sources_still_sees_a_collision() {
        use super::{ChangeType, gate};

        let root = tempfile::tempdir().unwrap();
        let spec = "name: neovim\nenvironments:\n  test-env:\n    install: \"true\"\n";
        std::fs::write(root.path().join("Neovim.yml"), spec).unwrap();
        std::fs::write(root.path().join("neovim.yml"), spec).unwrap();

        if std::fs::read_dir(root.path()).unwrap().count() < 2 {
            eprintln!(
                "SKIPPED a_push_carrying_only_dotfile_sources_still_sees_a_collision: this \
                 file system folds case, so the pair cannot be created"
            );
            return;
        }

        std::fs::create_dir_all(root.path().join("starship")).unwrap();
        std::fs::write(root.path().join("starship/starship.toml"), "x = 1\n").unwrap();

        // Nothing here is a spec, so the per-file loop never reads the root.
        let changes = vec![crate::git::PathChange::new(
            "starship/starship.toml",
            ChangeType::Modified,
            false,
        )];
        let result = gate(
            root.path(),
            root.path(),
            std::path::Path::new("/nonexistent/dotfiles"),
            &changes,
            "test-env",
        );

        let Err(error) = result else {
            panic!("a push carrying a case collision must be refused");
        };
        let rendered = format!("{error:?}");
        assert!(rendered.contains("NameCollision"), "got: {rendered}");
        assert!(rendered.contains("Neovim.yml"), "got: {rendered}");
    }

    // The repo is discovered by walking up from the package directory, so the
    // two are the same directory only when the package directory happens to be
    // the top of the repository. Scanning the root alone looks at a directory
    // that holds no specs and lets the collision through.
    #[test]
    fn a_package_directory_below_the_repo_root_is_still_scanned() {
        use super::{ChangeType, gate};

        let root = tempfile::tempdir().unwrap();
        let packages = root.path().join("packages");
        std::fs::create_dir_all(&packages).unwrap();
        let spec = "name: neovim\nenvironments:\n  test-env:\n    install: \"true\"\n";
        std::fs::write(packages.join("neovim.yml"), spec).unwrap();
        std::fs::write(packages.join("neovim.yaml"), spec).unwrap();

        std::fs::write(root.path().join("README.md"), "hi\n").unwrap();
        let changes = vec![crate::git::PathChange::new(
            "README.md",
            ChangeType::Modified,
            false,
        )];
        let result = gate(
            root.path(),
            &packages,
            std::path::Path::new("/nonexistent/dotfiles"),
            &changes,
            "test-env",
        );

        let Err(error) = result else {
            panic!("a push must be refused over a collision in the package directory");
        };
        let rendered = format!("{error:?}");
        assert!(rendered.contains("NameCollision"), "got: {rendered}");
        assert!(rendered.contains("neovim.yaml"), "got: {rendered}");
    }
}

// Standalone dotfile specs live in the dotfiles directory, and a push carries
// them as it carries package specs: they are validated as standalone specs, their
// names group their sources, and two files claiming one name are refused.
#[cfg(test)]
mod standalone_specs {
    use std::path::{Path, PathBuf};

    use super::{ChangeType, gate};

    // A repository holding `packages/` and `dotfiles/`.
    fn repo() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let packages = root.path().join("packages");
        let dotfiles = root.path().join("dotfiles");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        (root, packages, dotfiles)
    }

    // As `dotfiles track --name` writes one: no environments.
    const STANDALONE: &str = "name: gemrc\ndotfiles:\n  - source: gemrc/rc\n    target: ~/.gemrc\n";

    fn push(root: &Path, packages: &Path, dotfiles: &Path, changed: &str) -> String {
        let changes = vec![crate::git::PathChange::new(
            changed,
            ChangeType::Modified,
            false,
        )];
        // Each issue's message as its words, so an assertion reads the sentence.
        match gate(root, packages, dotfiles, &changes, "test") {
            Ok(()) => String::new(),
            Err(crate::sync_service::SyncError::ValidationFailed { failures }) => failures
                .iter()
                .flat_map(|failure| {
                    failure.issues.iter().map(|issue| {
                        format!(
                            "{} {:?} {}: {}",
                            failure.path.display(),
                            issue.category,
                            issue.field,
                            issue.message
                        )
                    })
                })
                .collect::<Vec<_>>()
                .join("\n"),
            Err(error) => format!("{error:?}"),
        }
    }

    // The dotfiles directory configured through the `/System/Volumes/Data`
    // firmlink, which resolving links leaves apart from the repo root, is still
    // the repository's, so a broken spec in it fails the push. Skipping is loud,
    // since a quietly skipped test reads as a passing one.
    #[test]
    fn a_dotfiles_directory_reached_through_a_firmlink_is_still_gated() {
        let (root, packages, dotfiles) = repo();
        let canonical = std::fs::canonicalize(&dotfiles).unwrap();
        let alias = Path::new("/System/Volumes/Data").join(canonical.strip_prefix("/").unwrap());
        if !alias.is_dir() || std::fs::canonicalize(&alias).unwrap() == canonical {
            eprintln!(
                "SKIPPED a_dotfiles_directory_reached_through_a_firmlink_is_still_gated: this \
                 system has no firmlink that resolving links leaves apart"
            );
            return;
        }
        std::fs::write(
            dotfiles.join("gemrc.yml"),
            format!("{STANDALONE}    extra: x\n"),
        )
        .unwrap();

        let error = push(root.path(), &packages, &alias, "dotfiles/gemrc.yml");

        assert!(error.contains("dotfiles/gemrc.yml"), "{error}");
        assert!(error.contains("extra"), "{error}");
    }

    // A file system on which `/alias` is `/repo` and `/repo/also-packages` is
    // `/repo/packages`, and nothing resolves as a link.
    fn aliasing() -> crate::fs::MockFileSystem {
        let mut fs = crate::fs::MockFileSystem::new();
        fs.expect_canonicalize()
            .returning(|_| Err(crate::fs::FileSystemError::HomeDirNotFound));
        fs.expect_identity().returning(|path| {
            let inode = match path.to_str() {
                Some("/repo" | "/alias") => 1,
                Some("/repo/packages" | "/repo/also-packages") => 2,
                Some("/repo/dotfiles" | "/alias/dotfiles") => 3,
                _ => return Err(crate::fs::FileSystemError::HomeDirNotFound),
            };
            Ok(crate::fs::FileIdentity::new(1, inode))
        });
        fs
    }

    // A directory below another name for the repo root is respelled below the
    // root, so it is the repository's.
    #[test]
    fn a_directory_below_an_alias_of_the_root_is_inside_the_repository() {
        let dirs = super::SpecDirectories::resolve(
            &aliasing(),
            Path::new("/repo"),
            Path::new("/repo/packages"),
            Path::new("/alias/dotfiles"),
        );

        assert_eq!(
            dirs.dotfiles_dir.as_deref(),
            Some(Path::new("/repo/dotfiles"))
        );
    }

    // A dotfiles directory that is the package directory under another name holds
    // package specs, so the push has no dotfiles directory.
    #[test]
    fn a_dotfiles_directory_that_is_the_package_directory_is_none() {
        let dirs = super::SpecDirectories::resolve(
            &aliasing(),
            Path::new("/repo"),
            Path::new("/repo/packages"),
            Path::new("/repo/also-packages"),
        );

        assert_eq!(dirs.package_dir, Path::new("/repo/packages"));
        assert_eq!(dirs.dotfiles_dir, None);
    }

    // A package spec deploying the standalone spec's file.
    const ALSO_GEMRC: &str = "name: alpha\nenvironments:\n  test:\n    install: \"true\"\n\
                              dotfiles:\n  - source: alpha/rc\n    target: ~/.gemrc\n";

    // The machine that pulls would refuse both entries, so the push carrying the
    // changed one is refused, naming both specs.
    #[test]
    fn a_changed_spec_deploying_another_specs_file_fails_the_push() {
        let (root, packages, dotfiles) = repo();
        std::fs::write(packages.join("alpha.yml"), ALSO_GEMRC).unwrap();
        std::fs::write(dotfiles.join("gemrc.yml"), STANDALONE).unwrap();

        let error = push(root.path(), &packages, &dotfiles, "dotfiles/gemrc.yml");

        assert!(error.contains("dotfiles/gemrc.yml"), "{error}");
        assert!(error.contains("package 'alpha'"), "{error}");
        assert!(error.contains("standalone dotfile 'gemrc'"), "{error}");
    }

    // The errors a failed push reported, one per refused entry.
    fn collision_errors(error: &str) -> usize {
        error.matches("so none of them is deployed there").count()
    }

    // Two package specs meet as a package and a standalone spec do.
    #[test]
    fn two_package_specs_on_one_target_fail_the_push() {
        let (root, packages, dotfiles) = repo();
        std::fs::write(packages.join("alpha.yml"), ALSO_GEMRC).unwrap();
        std::fs::write(
            packages.join("beta.yml"),
            ALSO_GEMRC.replace("alpha", "beta"),
        )
        .unwrap();

        let error = push(root.path(), &packages, &dotfiles, "packages/beta.yml");

        assert!(error.contains("package 'alpha'"), "{error}");
        assert!(error.contains("package 'beta'"), "{error}");
        assert_eq!(collision_errors(&error), 1, "{error}");
    }

    // A push changing both members refuses each once.
    #[test]
    fn a_push_changing_both_members_refuses_each_once() {
        let (root, packages, dotfiles) = repo();
        std::fs::write(packages.join("alpha.yml"), ALSO_GEMRC).unwrap();
        std::fs::write(dotfiles.join("gemrc.yml"), STANDALONE).unwrap();
        let changes = vec![
            crate::git::PathChange::new("packages/alpha.yml", ChangeType::Modified, false),
            crate::git::PathChange::new("dotfiles/gemrc.yml", ChangeType::Added, false),
        ];

        let error = format!(
            "{:?}",
            gate(root.path(), &packages, &dotfiles, &changes, "test")
        );

        assert_eq!(collision_errors(&error), 2, "{error}");
    }

    // A machine using another environment would refuse the pair, so the push is
    // refused whichever environment this machine uses.
    #[test]
    fn a_collision_only_in_another_environment_fails_the_push() {
        let (root, packages, dotfiles) = repo();
        std::fs::write(
            packages.join("alpha.yml"),
            "name: alpha\nenvironments:\n  test:\n    install: \"true\"\n  work:\n    \
             install: \"true\"\n    dotfiles:\n      - source: alpha/rc\n        \
             target: ~/.gemrc\n",
        )
        .unwrap();
        std::fs::write(dotfiles.join("gemrc.yml"), STANDALONE).unwrap();

        let error = push(root.path(), &packages, &dotfiles, "packages/alpha.yml");

        assert!(error.contains("in environment 'work'"), "{error}");
        assert_eq!(collision_errors(&error), 1, "{error}");
    }

    // A collision between two specs this push does not touch is not its to block.
    #[test]
    fn a_collision_between_unchanged_specs_does_not_block_the_push() {
        let (root, packages, dotfiles) = repo();
        std::fs::write(packages.join("alpha.yml"), ALSO_GEMRC).unwrap();
        std::fs::write(dotfiles.join("gemrc.yml"), STANDALONE).unwrap();

        let error = push(root.path(), &packages, &dotfiles, "README.md");

        assert!(error.is_empty(), "{error}");
    }

    // A spec that does not parse deploys nothing, so it collides with nothing; the
    // changed spec beside it passes.
    #[test]
    fn an_unparsable_spec_takes_no_part_in_a_collision() {
        let (root, packages, dotfiles) = repo();
        std::fs::write(packages.join("alpha.yml"), format!("{ALSO_GEMRC}  - [\n")).unwrap();
        std::fs::write(dotfiles.join("gemrc.yml"), STANDALONE).unwrap();

        let error = push(root.path(), &packages, &dotfiles, "dotfiles/gemrc.yml");

        assert!(error.is_empty(), "{error}");
    }

    #[test]
    fn a_clean_standalone_spec_passes() {
        let (root, packages, dotfiles) = repo();
        std::fs::write(dotfiles.join("gemrc.yml"), STANDALONE).unwrap();

        let error = push(root.path(), &packages, &dotfiles, "dotfiles/gemrc.yml");

        assert!(error.is_empty(), "{error}");
    }

    #[test]
    fn a_broken_standalone_spec_fails_the_push() {
        let (root, packages, dotfiles) = repo();
        std::fs::write(
            dotfiles.join("gemrc.yml"),
            format!("{STANDALONE}    extra: x\n"),
        )
        .unwrap();

        let error = push(root.path(), &packages, &dotfiles, "dotfiles/gemrc.yml");

        assert!(error.contains("dotfiles/gemrc.yml"), "{error}");
        assert!(error.contains("extra"), "{error}");
    }

    // A directory configured as both holds package specs, as deploy reads it, so a
    // spec there declaring no environment fails as a package spec would.
    #[test]
    fn a_shared_directory_holds_package_specs() {
        let (root, packages, _dotfiles) = repo();
        std::fs::write(packages.join("gemrc.yml"), STANDALONE).unwrap();

        let error = push(root.path(), &packages, &packages, "packages/gemrc.yml");

        assert!(error.contains("environment"), "{error}");
    }

    #[test]
    fn two_files_claiming_one_standalone_name_fail_the_push() {
        let (root, packages, dotfiles) = repo();
        std::fs::write(dotfiles.join("gemrc.yml"), STANDALONE).unwrap();
        std::fs::write(dotfiles.join("gemrc.yaml"), STANDALONE).unwrap();

        let error = push(root.path(), &packages, &dotfiles, "README.md");

        assert!(error.contains("NameCollision"), "{error}");
        assert!(error.contains("dotfiles/gemrc"), "{error}");
    }

    // Deploy does not use a dotfiles name the package directory claims, so two
    // dotfiles files claiming it do not stop the push either.
    #[test]
    fn two_files_claiming_a_name_the_package_directory_holds_do_not_fail_the_push() {
        let (root, packages, dotfiles) = repo();
        std::fs::write(
            packages.join("gemrc.yml"),
            "name: gemrc\nenvironments:\n  test:\n    install: \"true\"\n",
        )
        .unwrap();
        std::fs::write(dotfiles.join("gemrc.yml"), STANDALONE).unwrap();
        std::fs::write(dotfiles.join("gemrc.yaml"), STANDALONE).unwrap();

        let error = push(root.path(), &packages, &dotfiles, "README.md");

        assert!(error.is_empty(), "{error}");
    }

    // A dotfiles directory outside the repository holds nothing a change in it
    // could belong to, so its names group nothing.
    #[test]
    fn a_dotfiles_directory_outside_the_repository_names_no_owner() {
        let (root, packages, _dotfiles) = repo();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(elsewhere.path().join("gemrc.yml"), STANDALONE).unwrap();
        let owners = super::SpecDirectories::resolve(
            &crate::fs::RealFileSystem,
            root.path(),
            &packages,
            elsewhere.path(),
        )
        .read()
        .owners([]);

        for path in ["dotfiles/gemrc/rc", "packages/gemrc/rc"] {
            assert_eq!(
                owners.of(std::path::Path::new(path)),
                super::Owner::Ungrouped,
                "{path}"
            );
        }
    }

    // Deploy does not use a dotfiles spec whose name a package spec claims, so
    // push does not check it either, as `spec validate --all` does not.
    #[test]
    fn a_standalone_spec_a_package_spec_shadows_is_not_checked() {
        let (root, packages, dotfiles) = repo();
        std::fs::write(
            packages.join("gemrc.yml"),
            "name: gemrc\nenvironments:\n  test:\n    install: \"true\"\n",
        )
        .unwrap();
        std::fs::write(
            dotfiles.join("gemrc.yml"),
            format!("{STANDALONE}    extra: x\n"),
        )
        .unwrap();

        let error = push(root.path(), &packages, &dotfiles, "dotfiles/gemrc.yml");

        assert!(error.is_empty(), "{error}");
    }
}

#[cfg(test)]
mod git_failure_words {
    // Each sync command's failure when one git step fails, whole, so a change to
    // how a git failure is built cannot change its words.

    use futures::StreamExt;

    use super::credential_egress_tests::{RunningAs, UnusedDotfileService};
    use super::*;
    use crate::git::{
        ChangedFile, CommitId, FastForwardResult, GitSyncError, GitSyncProvider, RepoInfo,
        RepoStatus,
    };
    use crate::privilege::Elevation;
    use crate::sync_service::port::PushOptions;

    // The package directory every service here is configured with.
    const PACKAGES: &str = "/tmp/selfie-packages";

    // Git's text in every failure here, naming a directory git touched.
    const GIT_TEXT: &str = "Failed to read the directory at '/q\u{200B}r'";

    // Which git step fails, and how.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Step {
        // Discovery finds no repository.
        NoRepository,
        // Discovery fails for another reason.
        Discover,
        Status,
        // The status shows a staged deletion, and nothing else staged.
        Staged,
        Push,
        Fetch,
        FastForward,
        Diverged,
        // The fast-forward succeeds and the diff after it fails.
        Diff,
    }

    #[derive(Clone)]
    struct FailingAt(Step);

    impl FailingAt {
        fn failed(&self, operation: &'static str) -> GitSyncError {
            GitSyncError::OperationFailed {
                operation,
                message: BoundedText::of(&GIT_TEXT),
            }
        }
    }

    impl GitSyncProvider for FailingAt {
        fn discover_repo(&self, path: &Path) -> Result<RepoInfo, GitSyncError> {
            match self.0 {
                Step::NoRepository => Err(GitSyncError::NotARepo {
                    path: path.to_path_buf(),
                }),
                Step::Discover => Err(self.failed("discover repository")),
                _ => Ok(RepoInfo {
                    root: path.to_path_buf(),
                    branch: Some("main".to_string()),
                    pulls_from: Some(crate::git::RemoteBranch::new("origin".to_string(), "main")),
                }),
            }
        }

        fn repo_status(&self, _: &Path) -> Result<RepoStatus, GitSyncError> {
            match self.0 {
                Step::Status => Err(self.failed("status")),
                Step::Staged => Ok(RepoStatus {
                    changes: vec![crate::git::PathChange::new(
                        "a.yml",
                        crate::git::ChangeType::Deleted,
                        true,
                    )],
                }),
                _ => Ok(RepoStatus::default()),
            }
        }

        fn upstream(&self, _: &Path) -> Result<crate::git::Upstream, GitSyncError> {
            Ok(crate::git::Upstream::IN_STEP)
        }

        fn push_destination(&self, _: &Path) -> Result<crate::git::PushDestination, GitSyncError> {
            Ok(crate::git::PushDestination::upstream())
        }

        fn stage_files(&self, _: &Path, _: &[PathChange]) -> Result<(), GitSyncError> {
            Ok(())
        }

        fn commit(&self, _: &Path, _: &[PathChange], _: &str) -> Result<CommitId, GitSyncError> {
            Ok(CommitId("abc1234def".to_string()))
        }

        fn check_push(&self, _: &Path) -> Result<(), GitSyncError> {
            unreachable!("the branch has an upstream")
        }

        fn push(&self, _: &Path) -> Result<(), GitSyncError> {
            match self.0 {
                Step::Push => Err(self.failed("git push --porcelain")),
                _ => Ok(()),
            }
        }

        fn fetch(&self, _: &Path) -> Result<crate::git::Fetched, GitSyncError> {
            match self.0 {
                Step::Fetch => Err(self.failed("git fetch")),
                _ => Ok(crate::git::Fetched::Found),
            }
        }

        fn fast_forward(&self, _: &Path) -> Result<FastForwardResult, GitSyncError> {
            match self.0 {
                Step::FastForward => Err(self.failed("git merge --ff-only")),
                Step::Diverged => Ok(FastForwardResult::Diverged),
                Step::Diff => Ok(FastForwardResult::Advanced {
                    from: CommitId("aaaaaaa".to_string()),
                    to: CommitId("bbbbbbb".to_string()),
                    commit_count: 1,
                }),
                _ => Ok(FastForwardResult::AlreadyUpToDate),
            }
        }

        fn diff_commits(
            &self,
            _: &Path,
            _: &CommitId,
            _: &CommitId,
        ) -> Result<Vec<ChangedFile>, GitSyncError> {
            match self.0 {
                Step::Diff => Err(self.failed("git diff --name-status")),
                _ => Ok(Vec::new()),
            }
        }
    }

    fn service(step: Step) -> SyncServiceImpl<FailingAt, UnusedDotfileService, RunningAs> {
        SyncServiceImpl::new(
            FailingAt(step),
            UnusedDotfileService,
            crate::config::SelfieConfigBuilder::default()
                .environment("test-env")
                .package_directory(PACKAGES)
                .build(),
            SudoPolicy::new(RunningAs(Elevation::Unprivileged)),
        )
    }

    // The sentence of the failure `events` end with.
    fn failure_of(events: &[PackageEvent]) -> String {
        events
            .iter()
            .find_map(|event| match event {
                PackageEvent::Completed {
                    result: OperationResult::Failure(failure),
                    ..
                } => Some(failure.to_string()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("the run must fail: {events:?}"))
    }

    // Every warning's text in `events`, whichever event carries it.
    fn warnings_of(events: &[PackageEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::Warning { warning, .. } => Some(warning.to_string()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn each_git_step_fails_in_its_own_words() {
        let not_a_repository = format!("not a git repository: {PACKAGES}");
        let cases: Vec<(&str, Step, String)> = vec![
            (
                "status",
                Step::NoRepository,
                format!("Failed to discover repository: {not_a_repository}"),
            ),
            (
                "status",
                Step::Status,
                format!("Failed to get repo status: status: {GIT_TEXT}"),
            ),
            (
                "push",
                Step::NoRepository,
                format!("Failed to discover repository: {not_a_repository}"),
            ),
            (
                "push",
                Step::Push,
                format!(
                    "Push failed: git push --porcelain: {GIT_TEXT}. Your commits are preserved \
                     locally."
                ),
            ),
            (
                "pull",
                Step::NoRepository,
                format!("Failed to discover repository: {not_a_repository}"),
            ),
            (
                "pull",
                Step::Discover,
                format!("Failed to discover repository: discover repository: {GIT_TEXT}"),
            ),
            (
                "pull",
                Step::Status,
                format!("Failed to check repo status: status: {GIT_TEXT}"),
            ),
            (
                "pull",
                Step::Staged,
                "Staged changes detected. Commit or unstage them before pulling.".to_string(),
            ),
            (
                "pull",
                Step::Fetch,
                format!("Fetch failed: git fetch: {GIT_TEXT}"),
            ),
            (
                "pull",
                Step::FastForward,
                format!("Fast-forward failed: git merge --ff-only: {GIT_TEXT}"),
            ),
            (
                "pull",
                Step::Diverged,
                "Remote has diverged. Resolve manually with git.".to_string(),
            ),
        ];
        for (command, step, expected) in cases {
            let service = service(step);
            let stream = match command {
                "status" => service.status().await,
                "push" => service.execute_push(vec![]).await,
                _ => service.pull().await,
            };
            let events: Vec<PackageEvent> = stream.collect().await;
            assert_eq!(failure_of(&events), expected, "{command}");
        }
    }

    // Each of pull's refusals is a typed git failure, at the step that found it
    // and with its own label, so an adapter can branch on it.
    #[tokio::test]
    async fn a_pull_refusal_is_a_typed_git_failure() {
        use crate::sync_service::port::GitStep;

        for (step, expected) in [
            (Step::Staged, (GitStep::CheckStatus, "staged_changes")),
            (Step::Diverged, (GitStep::FastForward, "diverged")),
        ] {
            let events: Vec<PackageEvent> = service(step).pull().await.collect().await;
            let OperationFailure::Git(failure) = failure_value(events) else {
                panic!("a refusal is a git failure, for {expected:?}");
            };
            assert_eq!((failure.step(), failure.error().kind()), expected);
        }
    }

    // A diff that fails after a fast-forward warns, and the pull still succeeds.
    #[tokio::test]
    async fn a_failed_diff_after_a_pull_warns_in_its_own_words() {
        let events: Vec<PackageEvent> = service(Step::Diff).pull().await.collect().await;

        assert!(
            warnings_of(&events).contains(&format!(
                "Failed to compute diff: git diff --name-status: {GIT_TEXT}. Change summary may \
                 be incomplete."
            )),
            "{events:?}"
        );
    }

    // The failure `events` end with.
    fn failure_value(events: Vec<PackageEvent>) -> OperationFailure {
        events
            .into_iter()
            .find_map(|event| match event {
                PackageEvent::Completed {
                    result: OperationResult::Failure(failure),
                    ..
                } => Some(failure),
                _ => None,
            })
            .expect("the run must fail")
    }

    // Each of `parts`, by kind, leaving out selfie's words.
    fn kinds(parts: &Parts<'_>) -> Vec<(&'static str, String)> {
        use crate::parts::Part;

        parts
            .into_iter()
            .filter_map(|part| match part {
                Part::Name(value) => Some(("name", value.to_string())),
                Part::Path(value) => Some(("path", value.display().to_string())),
                Part::Foreign(value) => Some(("foreign", value.to_string())),
                Part::Output(value) => Some(("output", value.to_string())),
                Part::SpecCommand(value) => Some(("spec command", value.as_str().to_string())),
                Part::Text(_) | Part::Command(_) => None,
            })
            .collect()
    }

    // A git failure names the repository's directory as a path, a branch as a
    // name, and git's own text as foreign, through each step's frame and
    // through prepare's error. Push's discovery runs only after prepare's own
    // discovery succeeded, so no command line reaches it, and it is checked
    // here.
    #[tokio::test]
    async fn a_git_failure_names_its_values_as_parts() {
        let foreign = || vec![("foreign", GIT_TEXT.to_string())];
        let directory = || vec![("path", PACKAGES.to_string())];
        let runs = [
            (
                service(Step::NoRepository).execute_push(vec![]).await,
                directory(),
            ),
            (service(Step::NoRepository).status().await, directory()),
            (service(Step::NoRepository).pull().await, directory()),
            (service(Step::Status).status().await, foreign()),
            (service(Step::Push).execute_push(vec![]).await, foreign()),
            (service(Step::Fetch).pull().await, foreign()),
        ];
        for (stream, expected) in runs {
            let failure = failure_value(stream.collect().await);
            assert!(matches!(failure, OperationFailure::Git(_)), "{failure:?}");
            assert_eq!(kinds(&failure.message().parts()), expected, "{failure}");
        }

        let error = service(Step::Status)
            .prepare_push(&PushOptions::default(), &|_| {})
            .await
            .expect_err("prepare must fail");
        assert_eq!(kinds(&error.parts()), foreign());
        let branch = GitSyncError::MissingUpstream(crate::git::MissingUpstream::NoRemote {
            branch: "m\u{200B}n".to_string(),
        });
        assert_eq!(kinds(&branch.parts()), [("name", "m\u{200B}n".to_string())]);
    }

    // A failed diff after a pull warns as a composed warning, so git's text in
    // it is a part of its own.
    #[tokio::test]
    async fn a_failed_diff_warns_with_gits_text_as_a_part() {
        let events: Vec<PackageEvent> = service(Step::Diff).pull().await.collect().await;

        let warning = events
            .iter()
            .find_map(|event| match event {
                PackageEvent::Warning { warning, .. } => Some(warning),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no composed warning: {events:?}"));
        assert_eq!(kinds(&warning.parts()), [("foreign", GIT_TEXT.to_string())]);
    }

    // Prepare's own git failures, with no frame of their own.
    #[tokio::test]
    async fn prepares_git_failures_are_worded_as_git_words_them() {
        for (step, expected) in [
            (Step::Discover, format!("discover repository: {GIT_TEXT}")),
            (Step::Status, format!("status: {GIT_TEXT}")),
            (
                Step::NoRepository,
                format!("not a git repository: {PACKAGES}"),
            ),
        ] {
            let error = service(step)
                .prepare_push(&PushOptions::default(), &|_| {})
                .await
                .expect_err("prepare must fail");
            assert_eq!(error.to_string(), expected);
        }
    }
}
