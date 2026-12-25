//! Git write and network operations: stage, commit, push, fetch, fast-forward,
//! diff.
//!
//! Separate from [`super::GitStatusProvider`], which is read-only status for
//! annotating output. One adapter ([`super::GixGitAdapter`]) implements both, so
//! the split exists to let each consumer see only what it needs.

use std::path::{Path, PathBuf};

use crate::commands::BoundedText;
use crate::parts::{Composed, Message, Parts, SuggestedCommand};

/// Errors from git sync operations.
///
/// [`kind`](Self::kind) is its label: the variant's name in snake_case, or the
/// [`MissingUpstream`]'s or [`PushRefusal`]'s own label.
#[derive(Debug, Clone, strum::IntoStaticStr, strum::VariantNames)]
#[strum(serialize_all = "snake_case")]
pub enum GitSyncError {
    /// The given path is not inside a git repository.
    NotARepo { path: PathBuf },

    /// The current branch has no remote branch to sync with.
    MissingUpstream(MissingUpstream),

    /// The index holds staged changes, which a pull would disturb.
    StagedChanges,

    /// Fast-forward is not possible (histories have diverged).
    Diverged,

    /// The branch's merge options name a strategy that makes a merge commit where
    /// a pull has to fast-forward, so nothing was merged.
    MergeCommitStrategy {
        branch: String,
        strategy: MergeCommitStrategy,
    },

    /// The merge ran and left the branch at `now`, not at `remote`, the commit it
    /// was to fast-forward to. `before` is where the branch was.
    NotFastForwarded {
        before: CommitId,
        now: CommitId,
        remote: CommitId,
    },

    /// The remote has commits the local branch lacks, so the push was refused.
    PushRejected,

    /// `git push` succeeded, and the user's git settings had it push other
    /// branches and not the current one, `branch`.
    BranchNotSent { branch: String },

    /// git was asked whether it would push the current branch, `branch`, and it
    /// would not, or could not find out.
    WouldNotPush {
        branch: String,
        refusal: PushRefusal,
    },

    /// git has an operation in progress, so nothing was staged or committed.
    OperationInProgress { operation: InProgressOperation },

    /// A path to stage or commit has unresolved conflicts, so the index holds
    /// no single entry to record for it. `path` is relative to the repository
    /// root.
    Conflicted { path: PathBuf },

    /// The commit would do something else to `path`, relative to the repository
    /// root, than the change it was given says, so it was not made.
    NotAsListed { path: PathBuf },

    /// `path`, relative to the repository root, is a new file that was in the index
    /// when the push listed it and is not any more, so it was not staged. It is
    /// untracked now, and the next push lists it as added.
    RemovedSinceListed { path: PathBuf },

    /// A git operation failed. `operation` names it in selfie's own words, and
    /// `message` is git's text, redacted and bounded by its [`BoundedText`] type.
    // `message` carries git's stderr, which a non-interactive git can fill with
    // a remote URL carrying a credential, so only a `BoundedText` can hold it,
    // and it enters the sentence only through `Parts::git`. `operation` is a
    // `&'static str`, so no argument list, which can hold a URL or a commit ID,
    // can become the label.
    OperationFailed {
        operation: &'static str,
        message: BoundedText,
    },
}

crate::parts::display_from_parts!(error GitSyncError);

impl GitSyncError {
    /// The label for this error, such as `"push_rejected"`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::MissingUpstream(missing) => missing.label(),
            Self::WouldNotPush { refusal, .. } => refusal.into(),
            _ => self.into(),
        }
    }

    /// Whether this error is a refusal a step made after it ran, such as a pull
    /// that found staged changes or a push whose branch has no upstream, rather
    /// than the step itself failing.
    #[must_use]
    pub fn is_refusal(&self) -> bool {
        // Exhaustive, so a new variant has to choose a side.
        match self {
            Self::MissingUpstream(_)
            | Self::StagedChanges
            | Self::Diverged
            | Self::MergeCommitStrategy { .. }
            | Self::WouldNotPush { .. } => true,
            Self::NotARepo { .. }
            | Self::NotFastForwarded { .. }
            | Self::BranchNotSent { .. }
            | Self::PushRejected
            | Self::OperationInProgress { .. }
            | Self::Conflicted { .. }
            | Self::NotAsListed { .. }
            | Self::RemovedSinceListed { .. }
            | Self::OperationFailed { .. } => false,
        }
    }
}

impl Composed for GitSyncError {
    // The repository's path is a path and the branch a name. Git's own text is
    // foreign, since it can quote any path git touched.
    fn parts(&self) -> Parts<'_> {
        match self {
            Self::NotARepo { path } => not_a_repository(path),
            Self::MissingUpstream(missing) => missing.parts(),
            Self::StagedChanges => Parts::new()
                .text("Staged changes detected. Commit or unstage them before pulling."),
            Self::Diverged => Parts::new().text("Remote has diverged. Resolve manually with git."),
            Self::MergeCommitStrategy { branch, strategy } => Parts::new()
                .text("Nothing was merged. Pulling only fast-forwards, and git makes a merge \
                       commit under the '")
                .text(<&str>::from(strategy))
                .text("' strategy, which its setting 'branch.")
                .name(branch)
                .text(".mergeOptions' names. Remove the strategy there, or merge with git."),
            Self::NotFastForwarded {
                before,
                now,
                remote,
            } => Parts::new()
                .text("git ended with the branch at ")
                .name(&now.0)
                .text(", not at the remote's ")
                .name(&remote.0)
                .text(". A merge commit or a hook can do that. The branch was at ")
                .name(&before.0)
                .text(" before the pull, and 'git reset --keep' with that commit goes back to it"),
            Self::PushRejected => {
                Parts::new().text("the remote has commits this machine lacks. Merge or rebase onto them with git, then push again")
            }
            Self::BranchNotSent { branch } => Parts::new()
                .text("'git push' succeeded and did not send branch '")
                .name(branch)
                .text("', so its commits are on this machine alone. ")
                .text(WHAT_GIT_SENDS),
            Self::WouldNotPush { branch, refusal } => match refusal {
                PushRefusal::PushRefused(message) => Parts::new()
                    .text("Nothing was committed, because git would not push branch '")
                    .name(branch)
                    .text("': ")
                    .git(message),
                PushRefusal::BranchNotSent => Parts::new()
                    .text("Nothing was committed, because 'git push' would not send branch '")
                    .name(branch)
                    .text("'. ")
                    .text(WHAT_GIT_SENDS)
                    .text("."),
                PushRefusal::RemoteUnreachable(message) => Parts::new()
                    .text("Could not ask the remote whether git would push branch '")
                    .name(branch)
                    .text("', so nothing was committed: ")
                    .git(message),
            },
            Self::OperationInProgress { operation } => Parts::new()
                .text(operation.described())
                .text(" is in progress. Finish or abort it with git first"),
            Self::Conflicted { path } => Parts::new().path(path).text(" has unresolved conflicts"),
            Self::NotAsListed { path } => Parts::new()
                .text("the commit would not do to '")
                .path(path)
                .text(
                    "' what was listed, so it was not made. The file changed since, or git \
                     records it in another way than selfie expects. Push again to see it as it \
                     is now, and if that fails too, commit it with git",
                ),
            Self::RemovedSinceListed { path } => Parts::new()
                .text("'")
                .path(path)
                .text(
                    "' was removed from git's index after the push listed it, so it was not \
                     committed. It is still on disk, so the next push adds it again, unless you \
                     delete it or add it to .gitignore first",
                ),
            Self::OperationFailed { operation, message } => {
                Parts::new().text(*operation).text(": ").git(message)
            }
        }
    }
}

/// A merge strategy under which `git merge --ff-only` makes a merge commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::EnumString, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum MergeCommitStrategy {
    /// Keeps the branch's files and drops every change of the remote's.
    Ours,
    Subtree,
}

const WHAT_GIT_SENDS: &str = "Git's 'push.default' and the remote's own 'push' setting choose \
                              what it sends";

/// Why git would not push the current branch, or could not say.
///
/// Its label is the variant's name in snake_case.
#[derive(Debug, Clone, strum::IntoStaticStr, strum::VariantNames)]
#[strum(serialize_all = "snake_case")]
pub enum PushRefusal {
    /// git refuses the push, for the reason it gives.
    PushRefused(BoundedText),
    /// The push would succeed without sending the branch.
    BranchNotSent,
    /// The remote could not be asked.
    RemoteUnreachable(BoundedText),
}

/// How to give a branch without an upstream one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpstreamRemedy {
    /// `remote` has a branch of the same name, which the branch can track.
    Track { remote: String },
    /// Push the branch to `remote`, which creates its upstream there.
    Push { remote: String },
    /// The branch has no commit to push to `remote` yet, so it needs one first.
    CommitThenPush { remote: String },
    /// Several remotes are configured, and none of them is the default.
    ChooseRemote,
}

impl UpstreamRemedy {
    fn parts<'a>(&'a self, branch: &'a str) -> Parts<'a> {
        let (lead, command) = match self {
            Self::Track { remote } => (
                "Set one with: ",
                SuggestedCommand::track_upstream(remote, branch),
            ),
            Self::Push { remote } => (
                "Set one with: ",
                SuggestedCommand::push_upstream(remote, branch),
            ),
            Self::CommitThenPush { remote } => (
                "Make the branch's first commit, then set one with: ",
                SuggestedCommand::push_upstream(remote, branch),
            ),
            Self::ChooseRemote => ("", None),
        };
        match command {
            Some(command) => Parts::new().text(lead).command(command),
            None => {
                Parts::new().text("Set one with 'git push -u', naming the remote and the branch.")
            }
        }
    }
}

/// Where the current branch stands against its upstream, the remote branch it
/// syncs with.
// Only `Tracked` holds counts, so a branch with nothing to be compared with
// cannot be read as zero commits ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Upstream {
    /// The upstream is there as of the last fetch or pull, and the counts are
    /// against what that saw. An upstream deleted from the remote since then
    /// still reads as tracked.
    Tracked {
        /// Commits the branch has and the upstream lacks.
        ahead: usize,
        /// Commits the upstream has and the branch lacks.
        behind: usize,
    },
    /// The upstream is configured, and no fetch keeps a copy of it to compare
    /// with. A push and a pull work, and nothing can say beforehand whether
    /// either has anything to do.
    Uncounted(UncountedUpstream),
    /// There is no remote branch to compare with.
    Missing(MissingUpstream),
}

/// An upstream the remote's fetch settings leave out, as in a clone made with
/// `--single-branch` or `--depth` for a branch pushed from it later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UncountedUpstream {
    /// The current branch.
    pub branch: String,
    /// The remote the upstream is on.
    pub remote: String,
    /// The upstream's name on the remote: a branch's own name, or the full name
    /// of any other reference.
    pub remote_branch: String,
}

crate::parts::display_from_parts!(UncountedUpstream);

impl Composed for UncountedUpstream {
    fn parts(&self) -> Parts<'_> {
        let sentence = tracks(&self.branch, &self.remote, &self.remote_branch).text(
            "', and 'git fetch' keeps no copy of that here, so the commits to push or pull \
             cannot be counted.",
        );
        // `git remote set-branches` takes branches alone.
        let command = (!self.remote_branch.starts_with("refs/"))
            .then(|| SuggestedCommand::fetch_branch(&self.remote, &self.remote_branch))
            .flatten();
        match command {
            Some(command) => sentence
                .text(" To keep one, run 'git fetch' after: ")
                .command(command),
            None => sentence,
        }
    }
}

/// Why the current branch has no remote branch to sync with, and what to do
/// about it.
///
/// [`label`](Self::label) is its label, the variant's name in snake_case.
#[derive(Debug, Clone, PartialEq, Eq, strum::IntoStaticStr, strum::VariantNames)]
#[strum(serialize_all = "snake_case")]
pub enum MissingUpstream {
    /// The upstream is configured and was not on the remote at the last fetch:
    /// it was deleted, or nothing has been pushed to it yet. A push creates it.
    UpstreamGone {
        branch: String,
        remote: String,
        remote_branch: String,
        /// The tracking ref an earlier fetch left, such as `origin/main`, which
        /// is set only by the fetch that finds the upstream gone. While that ref
        /// is there, [`GitSyncProvider::upstream`] compares with it.
        stale_ref: Option<String>,
        /// Whether a push of the branch goes to the upstream, and so creates it.
        pushed_to: bool,
        /// Whether the branch has no commit yet, so there is nothing to push.
        unborn: bool,
    },
    /// The branch has no upstream, and there is somewhere to push it. Whether
    /// git would is for [`GitSyncProvider::check_push`] to say.
    NoUpstream {
        branch: String,
        remedy: UpstreamRemedy,
        /// Whether the branch has no commit yet, so there is nothing to push.
        unborn: bool,
    },
    /// The branch has no upstream, and the repository has no remote.
    NoRemote { branch: String },
    /// HEAD is on no branch.
    DetachedHead,
}

impl Upstream {
    // A branch level with its upstream, for fixtures about something else.
    #[cfg(test)]
    pub(crate) const IN_STEP: Self = Self::Tracked {
        ahead: 0,
        behind: 0,
    };

    /// The label for this state: `"tracked"`, or the label of what is missing.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Tracked { .. } => "tracked",
            Self::Uncounted(_) => "uncounted",
            Self::Missing(missing) => missing.label(),
        }
    }

    /// How many commits a push to the upstream would send, or `None` when they
    /// cannot be counted, which is no reason to skip the push. A push can go
    /// elsewhere: see [`PushDestination::unpushed`].
    ///
    /// # Errors
    ///
    /// Why there is nowhere to push the branch.
    pub fn unpushed(&self) -> Result<Option<usize>, GitSyncError> {
        match self {
            Self::Tracked { ahead, .. } => Ok(Some(*ahead)),
            Self::Uncounted(_) => Ok(None),
            // Not counted against the remote's tracking refs: any of them can be
            // stale, and would hide commits the remote lacks.
            Self::Missing(
                MissingUpstream::UpstreamGone { unborn, .. }
                | MissingUpstream::NoUpstream { unborn, .. },
            ) => Ok(unborn.then_some(0)),
            Self::Missing(
                missing @ (MissingUpstream::NoRemote { .. } | MissingUpstream::DetachedHead),
            ) => Err(GitSyncError::MissingUpstream(missing.clone())),
        }
    }

    /// Whether a pull has an upstream to fetch. One that is gone counts, since it
    /// can be back on the remote.
    ///
    /// # Errors
    ///
    /// Why there is none, when no upstream is configured.
    pub fn check_pullable(&self) -> Result<(), GitSyncError> {
        match self {
            Self::Tracked { .. }
            | Self::Uncounted(_)
            | Self::Missing(MissingUpstream::UpstreamGone { .. }) => Ok(()),
            Self::Missing(
                missing @ (MissingUpstream::NoUpstream { .. }
                | MissingUpstream::NoRemote { .. }
                | MissingUpstream::DetachedHead),
            ) => Err(GitSyncError::MissingUpstream(missing.clone())),
        }
    }
}

impl MissingUpstream {
    /// The label for this state, such as `"no_upstream"`.
    #[must_use]
    pub fn label(&self) -> &'static str {
        self.into()
    }
}

/// A branch on a named remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteBranch {
    /// The remote's name.
    pub remote: String,
    /// The branch's name on the remote, or the full name of any other reference.
    pub branch: String,
}

impl RemoteBranch {
    // `reference` is a full name, such as `refs/heads/main`.
    pub(crate) fn new(remote: String, reference: &str) -> Self {
        Self {
            remote,
            branch: reference
                .strip_prefix("refs/heads/")
                .unwrap_or(reference)
                .to_string(),
        }
    }
}

/// Where `git push` sends the current branch, which git's settings can make
/// another place than the upstream.
#[derive(Debug, Clone)]
pub struct PushDestination {
    /// The remote's name. `None` when that is a URL, or nowhere.
    pub remote: Option<String>,
    /// What on that remote the branch is sent to.
    pub target: PushTarget,
    /// Whether `remote` has push refspecs (`remote.<name>.push`). git sends what they
    /// say, and `target` leaves them out of account.
    pub ignores_refspecs: bool,
    /// Whether the branch has no commit yet, so there is nothing to push.
    pub unborn: bool,
}

/// What a push of the current branch is sent to.
#[derive(Debug, Clone)]
pub enum PushTarget {
    /// The upstream, so [`Upstream`] says how the two compare. Also what a branch
    /// with no upstream has while no setting names another remote to push to.
    Upstream,
    /// Another branch than the upstream.
    Other {
        /// The current branch.
        branch: String,
        to: RemoteBranch,
        waiting: Waiting,
    },
    /// Nothing here says where, so only a push can tell.
    Unresolved {
        /// The current branch.
        branch: String,
        /// Why git would refuse the push, in its words. `None` when it might not.
        refusal: Option<BoundedText>,
    },
}

/// What waits to be pushed to a branch that is not the upstream, as of the last
/// fetch from its remote or push to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waiting {
    /// This many commits.
    Counted(usize),
    /// The remote's fetch settings keep no copy of the branch to compare with.
    Uncounted,
    /// There is no copy here, because the remote lacks the branch or because
    /// nothing has been fetched from it.
    NotThere,
}

impl PushDestination {
    // A push that goes to the upstream, for fixtures about something else.
    #[cfg(test)]
    pub(crate) fn upstream() -> Self {
        Self {
            remote: Some("origin".to_string()),
            target: PushTarget::Upstream,
            ignores_refspecs: false,
            unborn: false,
        }
    }

    /// The label for what is known of the destination: `"counted"`,
    /// `"uncounted"`, `"not_there"` or `"unresolved"`. `None` when it is the
    /// upstream, whose own label says that.
    #[must_use]
    pub fn label(&self) -> Option<&'static str> {
        match &self.target {
            PushTarget::Upstream => None,
            PushTarget::Other { waiting, .. } => Some(match waiting {
                Waiting::Counted(_) => "counted",
                Waiting::Uncounted => "uncounted",
                Waiting::NotThere => "not_there",
            }),
            PushTarget::Unresolved { .. } => Some("unresolved"),
        }
    }

    /// How many commits a push would send, or `None` when they cannot be
    /// counted, which is no reason to skip the push. `upstream` is the current
    /// branch's.
    ///
    /// # Errors
    ///
    /// Why there is nowhere to push the branch.
    pub fn unpushed(&self, upstream: &Upstream) -> Result<Option<usize>, GitSyncError> {
        match &self.target {
            PushTarget::Upstream => upstream.unpushed(),
            _ if self.unborn => Ok(Some(0)),
            PushTarget::Other {
                waiting: Waiting::Counted(waiting),
                ..
            } => Ok(Some(*waiting)),
            PushTarget::Other { .. } | PushTarget::Unresolved { .. } => Ok(None),
        }
    }

    /// That push refspecs are left out of what is said of the destination. `None` when
    /// there are none.
    #[must_use]
    pub fn refspecs_message(&self) -> Option<Message> {
        let remote = self.remote.as_deref().filter(|_| self.ignores_refspecs)?;
        let parts = Parts::new().text("Remote '").name(remote).text(
            "' has a push setting (remote.<name>.push), which is not counted here, so \
                 'git push' can send something else. To see what, run 'git push --dry-run'.",
        );
        Some(parts.into())
    }

    /// Why there is no count of the commits waiting. `None` when there is one, or
    /// when a push goes to the upstream, which says so itself.
    #[must_use]
    pub fn uncounted_message(&self) -> Option<Message> {
        let parts = match &self.target {
            PushTarget::Upstream
            | PushTarget::Other {
                waiting: Waiting::Counted(_),
                ..
            } => return None,
            PushTarget::Other {
                branch,
                to,
                waiting: Waiting::Uncounted,
            } => goes_to(branch, to).text(
                "', and 'git fetch' keeps no copy of that here, so the commits to push cannot be \
                 counted.",
            ),
            PushTarget::Other {
                branch,
                to,
                waiting: Waiting::NotThere,
            } => not_there(branch, to)
                .text(". Pushing a commit creates it unless the remote already has it."),
            PushTarget::Unresolved {
                branch,
                refusal: Some(reason),
            } => Parts::new()
                .text("git would not push branch '")
                .name(branch)
                .text("': ")
                .git(reason),
            PushTarget::Unresolved {
                branch,
                refusal: None,
            } => Parts::new()
                .text("The commits to push cannot be counted. Git's settings send branch '")
                .name(branch)
                .text("' somewhere other than its upstream, and nothing here says what is there."),
        };
        Some(parts.into())
    }
}

// Up to the quote that closes the remote's name, which the caller writes.
fn goes_to<'a>(branch: &'a str, to: &'a RemoteBranch) -> Parts<'a> {
    Parts::new()
        .text("A push of branch '")
        .name(branch)
        .text("' goes to '")
        .name(&to.branch)
        .text("' on remote '")
        .name(&to.remote)
}

// The clause every sentence about a destination with no copy here opens with.
pub(crate) fn not_there<'a>(branch: &'a str, to: &'a RemoteBranch) -> Parts<'a> {
    goes_to(branch, to).text("', which has no copy here")
}

/// What a fetch found of the current branch's upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetched {
    /// The upstream, or that none is configured to look for.
    Found,
    /// The upstream is gone, and an earlier fetch left commits of it here that
    /// the branch lacks. [`GitSyncProvider::fast_forward`] can still merge them.
    OnlyKeptCommits(MissingUpstream),
}

// The clause every sentence about an upstream that is gone opens with.
pub(crate) fn gone<'a>(branch: &'a str, remote: &'a str, remote_branch: &'a str) -> Parts<'a> {
    tracks(branch, remote, remote_branch).text("', which was not there at the last fetch")
}

// Up to the quote that closes the remote's name, which the caller writes.
fn tracks<'a>(branch: &'a str, remote: &'a str, remote_branch: &'a str) -> Parts<'a> {
    Parts::new()
        .text("Branch '")
        .name(branch)
        .text("' tracks '")
        .name(remote_branch)
        .text("' on remote '")
        .name(remote)
}

crate::parts::display_from_parts!(MissingUpstream);

impl Composed for MissingUpstream {
    fn parts(&self) -> Parts<'_> {
        match self {
            Self::NoRemote { branch } => {
                let sentence = Parts::new().text("Branch '").name(branch).text(
                    "' has no upstream, and the repository has no remote. Add one with \
                         'git remote add origin <url>'",
                );
                match SuggestedCommand::push_upstream("origin", branch) {
                    Some(command) => sentence
                        .text(", then set the upstream with: ")
                        .command(command),
                    None => sentence,
                }
            }
            Self::NoUpstream {
                branch,
                remedy,
                unborn: _,
            } => Parts::new()
                .text("Branch '")
                .name(branch)
                .text("' has no upstream, so there is nothing to pull from or compare with. ")
                .append(remedy.parts(branch)),
            Self::UpstreamGone {
                branch,
                remote,
                remote_branch,
                stale_ref,
                pushed_to,
                unborn: _,
            } => {
                let sentence = gone(branch, remote, remote_branch);
                let Some(stale_ref) = stale_ref else {
                    return sentence.text(if *pushed_to {
                        ". Pushing a commit creates it; to track another branch, run \
                         'git branch -u'."
                    } else {
                        ". A push does not create it, because git's settings send the branch \
                         elsewhere; to track another branch, run 'git branch -u'."
                    });
                };
                let sentence = sentence.text(". '").name(stale_ref).text(if *pushed_to {
                    "' here is left from an earlier fetch, and 'sync status' and 'sync push' \
                     compare with it."
                } else {
                    "' here is left from an earlier fetch, and 'sync status' compares with it."
                });
                // The ref can be the last name of commits the remote dropped.
                match SuggestedCommand::remove_tracking_ref(stale_ref) {
                    Some(command) => sentence
                        .text(" Once your branch has its commits, remove it with: ")
                        .command(command),
                    None => sentence,
                }
            }
            Self::DetachedHead => Parts::new().text(
                "HEAD is detached, so there is no branch to sync. Finish any rebase or bisect \
                 in progress, or check out a branch with 'git switch'.",
            ),
        }
    }
}

/// An operation git can leave in progress, which owns the index until it is
/// finished or aborted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InProgressOperation {
    Merge,
    Rebase,
    CherryPick,
    Revert,
    Bisect,
    /// `git am`, applying patches from a mailbox.
    ApplyMailbox,
}

impl InProgressOperation {
    /// The operation as the subject of a sentence, such as "a merge".
    #[must_use]
    pub const fn described(self) -> &'static str {
        match self {
            Self::Merge => "a merge",
            Self::Rebase => "a rebase",
            Self::CherryPick => "a cherry-pick",
            Self::Revert => "a revert",
            Self::Bisect => "a bisect",
            Self::ApplyMailbox => "a git am",
        }
    }
}

/// The sentence saying no git repository holds `path`, with the path a part
/// of its own.
pub(crate) fn not_a_repository(path: &Path) -> Parts<'_> {
    Parts::new().text("not a git repository: ").path(path)
}

/// Information about a discovered git repository.
#[derive(Debug, Clone)]
pub struct RepoInfo {
    /// Absolute path to the repository root (workdir).
    pub root: PathBuf,
    /// Current branch name (e.g., `"main"`), if on a branch.
    pub branch: Option<String>,
    /// The current branch's upstream, whose remote a fetch talks to. `None` when
    /// there is none on a named remote.
    pub pulls_from: Option<RemoteBranch>,
}

/// The repository's uncommitted changes.
#[derive(Debug, Clone, Default)]
pub struct RepoStatus {
    /// Every changed path, sorted by path, each named once.
    pub changes: Vec<PathChange>,
}

impl RepoStatus {
    /// Returns `true` if any path changed, untracked files included.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        !self.changes.is_empty()
    }

    /// Returns `true` if the working tree is completely clean.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        !self.is_dirty()
    }

    /// Returns `true` if the index differs from HEAD at any path, a staged
    /// deletion included.
    #[must_use]
    pub fn has_staged_changes(&self) -> bool {
        self.changes.iter().any(|change| change.staged)
    }

    /// How many changed paths are of `kind`.
    #[must_use]
    pub fn count_of(&self, kind: ChangeType) -> usize {
        self.changes
            .iter()
            .filter(|change| change.kind == kind)
            .count()
    }

    /// How many changed paths are staged, whatever their kind.
    #[must_use]
    pub fn staged_count(&self) -> usize {
        self.changes.iter().filter(|change| change.staged).count()
    }
}

/// One changed path, and what committing it as it is on disk records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathChange {
    /// The path relative to the repository root, spelled as git names it.
    pub path: PathBuf,
    /// The path's state on disk measured against HEAD: `Deleted` when it is absent
    /// from disk, a directory took its place, or git ignores it and the index lacks it,
    /// `Added` when HEAD lacks it, and `Modified` otherwise.
    pub kind: ChangeType,
    /// Whether the index differs from HEAD at this path.
    pub staged: bool,
    /// Whether neither HEAD nor the index has the path. A file added with
    /// `git add --intent-to-add` is in the index, though it is not `staged`.
    pub untracked: bool,
    /// Whether the path is a submodule, on disk and in HEAD both. A commit of it records
    /// which commit the submodule is at, and of any other path never does.
    pub submodule: bool,
    /// Why no commit can record the path, when none can.
    pub unrecordable: Option<Unrecordable>,
}

/// Why no commit records a changed path as it is on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unrecordable {
    /// It is a git repository of its own that HEAD has no submodule for, or a
    /// submodule that was added and is neither committed nor checked out. A commit
    /// would record an empty pointer to it.
    NestedRepository,
    /// HEAD and the disk have it, the index does not, and git does not ignore it. The
    /// user may have untracked it, or removed it and written it again, and nothing
    /// tells the two apart.
    RemovedFromIndex,
    /// On disk it is as HEAD has it, or is on neither side, and only the index
    /// differs. A commit of what is on disk has nothing to record for it.
    OnlyStaged,
}

impl PathChange {
    /// Whether a commit of this change can record what the file holds on disk.
    #[must_use]
    pub fn sends_content(&self) -> bool {
        self.kind != ChangeType::Deleted && self.unrecordable.is_none()
    }

    /// A change to `path`, for a test double of [`GitSyncProvider`]. An added path that
    /// is not staged is untracked.
    #[cfg(any(test, feature = "with_mocks"))]
    #[must_use]
    pub fn new(path: impl Into<PathBuf>, kind: ChangeType, staged: bool) -> Self {
        Self {
            path: path.into(),
            kind,
            staged,
            untracked: kind == ChangeType::Added && !staged,
            submodule: false,
            unrecordable: None,
        }
    }
}

/// Opaque commit identifier.
///
/// Wraps a hex string to avoid leaking `gix` types through the port boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitId(pub String);

impl std::fmt::Display for CommitId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Show abbreviated hash (first 7 chars), like git's short SHA
        write!(f, "{}", &self.0[..self.0.len().min(7)])
    }
}

/// Result of a fast-forward pull attempt.
#[derive(Debug, Clone)]
pub enum FastForwardResult {
    /// Successfully fast-forwarded.
    Advanced {
        /// Where the branch was, or the empty tree when it had no commit. Either
        /// one can be given to [`GitSyncProvider::diff_commits`].
        from: CommitId,
        to: CommitId,
        commit_count: usize,
    },
    /// Already up to date — no new commits.
    AlreadyUpToDate,
    /// Cannot fast-forward (diverged histories).
    Diverged,
}

/// A file that changed between two commits.
#[derive(Debug, Clone)]
pub struct ChangedFile {
    /// Path relative to the repository root.
    pub path: PathBuf,
    /// Type of change.
    pub change_type: ChangeType,
}

/// What a change does to a path: between two commits, or between HEAD and
/// the working tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum ChangeType {
    Added,
    Modified,
    Deleted,
}

/// Port for git write and sync operations.
///
/// Provides the operations needed by [`crate::sync_service::SyncService`] to
/// stage, commit, push, and pull changes in the packages repository.
///
/// This trait is intentionally synchronous — git operations are brief filesystem
/// I/O that can be wrapped in `spawn_blocking` at the call site if needed.
#[cfg_attr(any(test, feature = "with_mocks"), mockall::automock)]
pub trait GitSyncProvider: Send + Sync {
    /// Discover the git repository containing the given path.
    ///
    /// Walks up from `path` until a `.git` directory is found.
    fn discover_repo(&self, path: &Path) -> Result<RepoInfo, GitSyncError>;

    /// Get the working tree status for the repository.
    fn repo_status(&self, repo_root: &Path) -> Result<RepoStatus, GitSyncError>;

    /// Where the current branch stands against its upstream, as of the last
    /// fetch. It does not talk to the remote.
    ///
    /// # Errors
    ///
    /// [`GitSyncError::OperationFailed`] when the upstream is there and could
    /// not be compared with.
    fn upstream(&self, repo_root: &Path) -> Result<Upstream, GitSyncError>;

    /// Where [`push`](Self::push) sends the current branch, and what waits to be
    /// sent there. It does not talk to the remote. A detached HEAD, which has no
    /// branch to send, gives [`PushTarget::Upstream`].
    ///
    /// # Errors
    ///
    /// [`GitSyncError::OperationFailed`] when git's settings could not be read, or
    /// the branch there could not be compared with.
    fn push_destination(&self, repo_root: &Path) -> Result<PushDestination, GitSyncError>;

    /// Stage `files`, relative to the repository root, as `git add` stages
    /// them: the repository's attributes and filters apply, a symlink is
    /// staged as a link, and a path gone from the working tree is staged as
    /// removed. A path already gone from the index too is left as it is. No
    /// other index entry changes.
    ///
    /// # Errors
    ///
    /// [`GitSyncError::OperationInProgress`] and [`GitSyncError::Conflicted`]
    /// as [`commit`](Self::commit) gives them, [`GitSyncError::NotAsListed`] when
    /// a path that is on disk and not ignored has no index entry, unless `files`
    /// lists it as [`untracked`](PathChange::untracked), or when a git repository
    /// is in the place of a path that `files` does not list as a
    /// [`submodule`](PathChange::submodule),
    /// [`GitSyncError::RemovedSinceListed`] when the path with no index entry is one
    /// HEAD lacks, and
    /// [`GitSyncError::OperationFailed`] when git refuses a path, such as one beyond
    /// a symlink. In each case the index is left as it was.
    fn stage_files(&self, repo_root: &Path, files: &[PathChange]) -> Result<(), GitSyncError>;

    /// Commit `files`, which [`stage_files`](Self::stage_files) staged.
    ///
    /// The new commit's tree is its parent's with only `files` changed: each one
    /// recorded as staged, or removed when the index has no entry for it. What the
    /// commit does to its parent is what `files` says, path for path. Every
    /// other staged change stays staged and uncommitted. The commit is signed
    /// when the repository's git configuration says to, and no hook runs.
    /// Returns the new commit's ID.
    ///
    /// # Errors
    ///
    /// [`GitSyncError::OperationInProgress`] while git has a merge, rebase or
    /// similar operation unfinished, [`GitSyncError::Conflicted`] for a path with
    /// unresolved conflicts, and [`GitSyncError::NotAsListed`] when the commit would
    /// record another change than `files` lists, or none, as when a file was removed
    /// or restored since, or would record a submodule at a path that `files` does not
    /// list as one. A path with no index entry that is a directory in the parent's
    /// tree gives [`GitSyncError::OperationFailed`]: it is refused
    /// rather than removed with everything below it. None of these writes
    /// anything, and neither does a signing failure: the branch moves only after
    /// the commit is complete, and only if it still points at the parent.
    fn commit(
        &self,
        repo_root: &Path,
        files: &[PathChange],
        message: &str,
    ) -> Result<CommitId, GitSyncError>;

    /// Push as the user's git settings say to.
    ///
    /// # Errors
    ///
    /// [`GitSyncError::BranchNotSent`] when git succeeds and the current branch is
    /// not among what it pushed.
    fn push(&self, repo_root: &Path) -> Result<(), GitSyncError>;

    /// Ask git whether [`push`](Self::push) would send the current branch as it
    /// is, changing nothing here or on the remote. This contacts the remote as a
    /// push does, so it can ask for a credential or a key.
    ///
    /// Not for a branch that has no commit: git refuses to push one, whatever it
    /// would do with the first commit.
    ///
    /// # Errors
    ///
    /// [`GitSyncError::WouldNotPush`] when git would not, or the remote could not
    /// be asked, and [`GitSyncError::PushRejected`] when the remote's branch has
    /// commits this one lacks.
    fn check_push(&self, repo_root: &Path) -> Result<(), GitSyncError>;

    /// Fetch from the remote.
    ///
    /// # Errors
    ///
    /// [`GitSyncError::MissingUpstream`] when the upstream is gone from the
    /// remote and nothing fetched from it before is left to merge.
    fn fetch(&self, repo_root: &Path) -> Result<Fetched, GitSyncError>;

    /// Attempt a fast-forward merge of the upstream, as the
    /// [`fetch`](Self::fetch) called just before found it.
    ///
    /// Returns the result indicating success, already-up-to-date, or diverged.
    ///
    /// # Errors
    ///
    /// [`GitSyncError::NotFastForwarded`] when the merge ran and the branch is not
    /// at the upstream's commit. That is the one failure that can leave the branch
    /// moved.
    ///
    /// Fails, leaving the branch and every file as they were, when the merge
    /// brings in a change to a file that has a local edit, or would replace an
    /// untracked or ignored file. The error names the file.
    fn fast_forward(&self, repo_root: &Path) -> Result<FastForwardResult, GitSyncError>;

    /// Diff two commits and return the list of changed files.
    fn diff_commits(
        &self,
        repo_root: &Path,
        from: &CommitId,
        to: &CommitId,
    ) -> Result<Vec<ChangedFile>, GitSyncError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    // The label sets are the MCP contract for a failed sync step, so each label
    // is pinned. A rename here is a change an MCP client sees.
    #[test]
    fn every_git_sync_error_and_step_has_its_label() {
        use strum::VariantNames;

        assert_eq!(
            GitSyncError::VARIANTS,
            [
                "not_a_repo",
                "missing_upstream",
                "staged_changes",
                "diverged",
                "merge_commit_strategy",
                "not_fast_forwarded",
                "push_rejected",
                "branch_not_sent",
                "would_not_push",
                "operation_in_progress",
                "conflicted",
                "not_as_listed",
                "removed_since_listed",
                "operation_failed",
            ]
        );
        assert_eq!(GitSyncError::PushRejected.kind(), "push_rejected");
        assert_eq!(
            crate::sync_service::port::GitStep::VARIANTS,
            [
                "discover",
                "status",
                "check_status",
                "stage",
                "commit",
                "push",
                "fetch",
                "fast_forward",
            ]
        );
        assert_eq!(crate::sync_service::port::GitStep::Push.label(), "push");
    }

    fn no_upstream(remedy: UpstreamRemedy) -> GitSyncError {
        GitSyncError::MissingUpstream(MissingUpstream::NoUpstream {
            branch: "m n".to_string(),
            remedy,
            unborn: false,
        })
    }

    fn would_not_push(refusal: PushRefusal) -> GitSyncError {
        GitSyncError::WouldNotPush {
            branch: "m n".to_string(),
            refusal,
        }
    }

    #[test]
    fn a_push_git_would_not_make_is_labeled_by_its_reason() {
        use strum::VariantNames;

        let refusals = [
            PushRefusal::PushRefused(BoundedText::of(&"no")),
            PushRefusal::BranchNotSent,
            PushRefusal::RemoteUnreachable(BoundedText::of(&"no")),
        ];
        let kinds = refusals.map(|refusal| {
            let error = would_not_push(refusal);
            assert!(error.is_refusal());
            error.kind()
        });
        assert_eq!(
            kinds,
            ["push_refused", "branch_not_sent", "remote_unreachable"]
        );
        assert_eq!(PushRefusal::VARIANTS, kinds);
    }

    fn uncounted(remote_branch: &str) -> UncountedUpstream {
        UncountedUpstream {
            branch: "m n".to_string(),
            remote: "o".to_string(),
            remote_branch: remote_branch.to_string(),
        }
    }

    // Only a branch can be added to what a remote fetches, so another
    // reference, such as a pull request's, gets no command.
    #[test]
    fn an_uncounted_upstream_names_the_command_that_keeps_a_copy() {
        assert_eq!(
            uncounted("b").to_string(),
            "Branch 'm n' tracks 'b' on remote 'o', and 'git fetch' keeps no copy of that here, \
             so the commits to push or pull cannot be counted. To keep one, run 'git fetch' \
             after: git remote set-branches --add o b"
        );
        assert_eq!(
            uncounted("refs/pull/1/head").to_string(),
            "Branch 'm n' tracks 'refs/pull/1/head' on remote 'o', and 'git fetch' keeps no copy \
             of that here, so the commits to push or pull cannot be counted."
        );
    }

    // The labels are the MCP contract for a repository's upstream, and a
    // refused push or pull carries the label the status does. A push has
    // somewhere to go unless there is no remote or no branch.
    // Each destination a push can have, with its label, its count and what is said
    // where there is no count. The upstream has seven commits waiting, which none
    // but the first may answer with.
    #[test]
    fn each_push_destination_counts_its_own_commits_and_says_why_it_cannot() {
        let upstream = Upstream::Tracked {
            ahead: 7,
            behind: 0,
        };
        let other = |waiting| PushTarget::Other {
            branch: "a".to_string(),
            to: RemoteBranch::new("o".to_string(), "refs/heads/b"),
            waiting,
        };
        let unresolved = |refusal: Option<&str>| PushTarget::Unresolved {
            branch: "a".to_string(),
            refusal: refusal.map(|reason| BoundedText::of(&reason)),
        };
        let goes = "A push of branch 'a' goes to 'b' on remote 'o'";
        for (target, label, unpushed, says) in [
            (PushTarget::Upstream, None, Some(7), None),
            (other(Waiting::Counted(2)), Some("counted"), Some(2), None),
            (
                other(Waiting::Uncounted),
                Some("uncounted"),
                None,
                Some(format!(
                    "{goes}, and 'git fetch' keeps no copy of that here, so the commits to push \
                     cannot be counted."
                )),
            ),
            (
                other(Waiting::NotThere),
                Some("not_there"),
                None,
                Some(format!(
                    "{goes}, which has no copy here. Pushing a commit creates it unless the \
                     remote already has it."
                )),
            ),
            (
                unresolved(Some("fatal: no")),
                Some("unresolved"),
                None,
                Some("git would not push branch 'a': fatal: no".to_string()),
            ),
            (
                unresolved(None),
                Some("unresolved"),
                None,
                Some(
                    "The commits to push cannot be counted. Git's settings send branch 'a' \
                     somewhere other than its upstream, and nothing here says what is there."
                        .to_string(),
                ),
            ),
        ] {
            let elsewhere = !matches!(target, PushTarget::Upstream);
            let mut push = PushDestination {
                remote: None,
                target,
                ignores_refspecs: false,
                unborn: false,
            };
            assert_eq!(push.label(), label);
            assert_eq!(push.unpushed(&upstream).ok(), Some(unpushed), "{label:?}");
            assert_eq!(push.uncounted_message().map(|m| m.to_string()), says);

            // A branch with no commit has nothing waiting, wherever it goes.
            push.unborn = true;
            let none = if elsewhere { Some(0) } else { unpushed };
            assert_eq!(push.unpushed(&upstream).ok(), Some(none), "{label:?}");
        }
    }

    #[test]
    fn push_refspecs_left_out_of_account_are_named_by_their_remote() {
        let mut push = PushDestination::upstream();
        assert!(push.refspecs_message().is_none());

        push.ignores_refspecs = true;

        assert_eq!(
            push.refspecs_message().unwrap().to_string(),
            "Remote 'origin' has a push setting (remote.<name>.push), which is not counted here, \
             so 'git push' can send something else. To see what, run 'git push --dry-run'."
        );
    }

    #[test]
    fn each_upstream_state_has_one_label_and_says_whether_a_push_can_go() {
        use strum::VariantNames;

        assert_eq!(
            MissingUpstream::VARIANTS,
            ["upstream_gone", "no_upstream", "no_remote", "detached_head"]
        );
        let tracked = Upstream::Tracked {
            ahead: 2,
            behind: 1,
        };
        assert_eq!(tracked.label(), "tracked");
        assert_eq!(tracked.unpushed().ok(), Some(Some(2)));

        let branch = || "main".to_string();
        let gone = MissingUpstream::UpstreamGone {
            branch: branch(),
            remote: "o".to_string(),
            remote_branch: "b".to_string(),
            stale_ref: None,
            pushed_to: true,
            unborn: false,
        };
        assert_eq!(Upstream::Missing(gone).unpushed().ok(), Some(None));
        let uncounted = Upstream::Uncounted(uncounted("b"));
        assert_eq!(uncounted.label(), "uncounted");
        assert_eq!(uncounted.unpushed().ok(), Some(None));

        for missing in [
            MissingUpstream::NoRemote { branch: branch() },
            MissingUpstream::DetachedHead,
        ] {
            let label = missing.label();
            let upstream = Upstream::Missing(missing);
            assert_eq!(upstream.label(), label);
            let refusal = upstream.unpushed().expect_err(label);
            assert_eq!(refusal.kind(), label);
            assert!(refusal.is_refusal(), "{label}");
        }

        // Git may push a branch with no upstream. A pull has nothing to fetch.
        for (unborn, unpushed) in [(false, None), (true, Some(0))] {
            let missing = MissingUpstream::NoUpstream {
                branch: branch(),
                remedy: UpstreamRemedy::ChooseRemote,
                unborn,
            };
            let upstream = Upstream::Missing(missing);
            assert_eq!(upstream.unpushed().ok(), Some(unpushed));
            let refusal = upstream.check_pullable().expect_err("no upstream");
            assert_eq!(refusal.kind(), "no_upstream");
        }
    }

    // Every git sync error, whole.
    #[test]
    fn each_git_sync_error_is_worded_whole() {
        let cases = [
            (
                GitSyncError::NotARepo {
                    path: PathBuf::from("/r\u{200B}p"),
                },
                "not a git repository: /r\u{200B}p",
            ),
            (
                GitSyncError::MissingUpstream(MissingUpstream::NoRemote {
                    branch: "m\u{200B}n".to_string(),
                }),
                "Branch 'm\u{200B}n' has no upstream, and the repository has no remote. Add \
                 one with 'git remote add origin <url>', then set the upstream with: \
                 git push -u origin 'm\u{200B}n'",
            ),
            (
                no_upstream(UpstreamRemedy::Track {
                    remote: "o".to_string(),
                }),
                "Branch 'm n' has no upstream, so there is nothing to pull from or compare with. Set \
                 one with: git branch -u 'o/m n'",
            ),
            (
                no_upstream(UpstreamRemedy::Push {
                    remote: "o".to_string(),
                }),
                "Branch 'm n' has no upstream, so there is nothing to pull from or compare with. Set \
                 one with: git push -u o 'm n'",
            ),
            (
                no_upstream(UpstreamRemedy::CommitThenPush {
                    remote: "o".to_string(),
                }),
                "Branch 'm n' has no upstream, so there is nothing to pull from or compare with. Make \
                 the branch's first commit, then set one with: git push -u o 'm n'",
            ),
            (
                no_upstream(UpstreamRemedy::ChooseRemote),
                "Branch 'm n' has no upstream, so there is nothing to pull from or compare with. Set \
                 one with 'git push -u', naming the remote and the branch.",
            ),
            (
                GitSyncError::MissingUpstream(MissingUpstream::UpstreamGone {
                    branch: "a".to_string(),
                    remote: "o".to_string(),
                    remote_branch: "b".to_string(),
                    stale_ref: None,
                    pushed_to: true,
                    unborn: false,
                }),
                "Branch 'a' tracks 'b' on remote 'o', which was not there at the last fetch. \
                 Pushing a commit creates it; to track another branch, run 'git branch -u'.",
            ),
            (
                GitSyncError::MissingUpstream(MissingUpstream::DetachedHead),
                "HEAD is detached, so there is no branch to sync. Finish any rebase or bisect \
                 in progress, or check out a branch with 'git switch'.",
            ),
            (
                GitSyncError::StagedChanges,
                "Staged changes detected. Commit or unstage them before pulling.",
            ),
            (
                GitSyncError::Diverged,
                "Remote has diverged. Resolve manually with git.",
            ),
            (
                GitSyncError::MergeCommitStrategy {
                    branch: "m\u{200B}n".to_string(),
                    strategy: MergeCommitStrategy::Ours,
                },
                "Nothing was merged. Pulling only fast-forwards, and git makes a merge commit \
                 under the 'ours' strategy, which its setting 'branch.m\u{200B}n.mergeOptions' \
                 names. Remove the strategy there, or merge with git.",
            ),
            (
                GitSyncError::NotFastForwarded {
                    before: CommitId("a1".to_string()),
                    now: CommitId("b2".to_string()),
                    remote: CommitId("c3".to_string()),
                },
                "git ended with the branch at b2, not at the remote's c3. A merge commit or a \
                 hook can do that. The branch was at a1 before the pull, and 'git reset --keep' \
                 with that commit goes back to it",
            ),
            (
                GitSyncError::PushRejected,
                "the remote has commits this machine lacks. Merge or rebase onto them with git, then push again",
            ),
            (
                GitSyncError::BranchNotSent {
                    branch: "m\u{200B}n".to_string(),
                },
                "'git push' succeeded and did not send branch 'm\u{200B}n', so its commits are \
                 on this machine alone. Git's 'push.default' and the remote's own 'push' \
                 setting choose what it sends",
            ),
            (
                would_not_push(PushRefusal::PushRefused(BoundedText::of(&"fatal: no"))),
                "Nothing was committed, because git would not push branch 'm n': fatal: no",
            ),
            (
                would_not_push(PushRefusal::BranchNotSent),
                "Nothing was committed, because 'git push' would not send branch 'm n'. Git's \
                 'push.default' and the remote's own 'push' setting choose what it sends.",
            ),
            (
                would_not_push(PushRefusal::RemoteUnreachable(BoundedText::of(
                    &"fatal: no route",
                ))),
                "Could not ask the remote whether git would push branch 'm n', so nothing was \
                 committed: fatal: no route",
            ),
            (
                GitSyncError::OperationInProgress {
                    operation: InProgressOperation::CherryPick,
                },
                "a cherry-pick is in progress. Finish or abort it with git first",
            ),
            (
                GitSyncError::Conflicted {
                    path: PathBuf::from("c/f\u{200B}o"),
                },
                "c/f\u{200B}o has unresolved conflicts",
            ),
            (
                GitSyncError::NotAsListed {
                    path: PathBuf::from("c/f\u{200B}o"),
                },
                "the commit would not do to 'c/f\u{200B}o' what was listed, so it was not made. \
                 The file changed since, or git records it in another way than selfie expects. \
                 Push again to see it as it is now, and if that fails too, commit it with git",
            ),
            (
                GitSyncError::RemovedSinceListed {
                    path: PathBuf::from("c/f\u{200B}o"),
                },
                "'c/f\u{200B}o' was removed from git's index after the push listed it, so it was \
                 not committed. It is still on disk, so the next push adds it again, unless you \
                 delete it or add it to .gitignore first",
            ),
            (
                GitSyncError::OperationFailed {
                    operation: "git fetch",
                    message: BoundedText::of(&"cannot read '/q\u{200B}r'"),
                },
                "git fetch: cannot read '/q\u{200B}r'",
            ),
        ];
        for (error, sentence) in cases {
            assert_eq!(error.to_string(), sentence);
        }
        let status =
            super::super::GitStatusError::StatusError(BoundedText::of(&"cannot read '/q'"));
        assert_eq!(
            status.to_string(),
            "failed to query git status: cannot read '/q'"
        );
    }

    #[test]
    fn commit_id_display_abbreviates() {
        let id = CommitId("abc1234def5678".to_string());
        assert_eq!(format!("{id}"), "abc1234");
    }

    #[test]
    fn commit_id_display_short_hash() {
        let id = CommitId("abc".to_string());
        assert_eq!(format!("{id}"), "abc");
    }

    #[test]
    fn repo_status_clean_when_empty() {
        let status = RepoStatus::default();
        assert!(status.is_clean());
        assert!(!status.is_dirty());
        assert!(!status.has_staged_changes());
    }

    #[test]
    fn repo_status_dirty_with_an_unstaged_change() {
        let status = RepoStatus {
            changes: vec![PathChange::new("new.yml", ChangeType::Added, false)],
        };
        assert!(status.is_dirty());
        assert!(!status.is_clean());
        assert!(!status.has_staged_changes());
    }

    // A staged deletion is a staged change, as a staged edit is.
    #[test]
    fn a_staged_deletion_is_a_staged_change() {
        let status = RepoStatus {
            changes: vec![
                PathChange::new("a.yml", ChangeType::Modified, false),
                PathChange::new("b.yml", ChangeType::Deleted, true),
                PathChange::new("c.yml", ChangeType::Added, false),
            ],
        };
        assert!(status.has_staged_changes());
        assert_eq!(status.staged_count(), 1);
        assert_eq!(status.count_of(ChangeType::Deleted), 1);
        assert_eq!(status.count_of(ChangeType::Added), 1);
    }
}
