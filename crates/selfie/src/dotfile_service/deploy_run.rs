//! Deploying every entry of every selected package.
//!
//! Walks the packages an operation covers and sends each entry down the path its
//! content source calls for. Three things stop the run before the end: the caller
//! canceling, the deploy state failing to write, and any refusal or failure while
//! `stop_on_error` is on.

use crate::package::collect::CrossSpecCollisions;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use tokio_util::sync::CancellationToken;

use crate::{
    commands::CommandRunner,
    config::SelfieConfig,
    dotfile_service::{
        deploy::{DeployDecision, compute_checksum, deploy_decision},
        port::{Asked, ConflictDetail, ConflictResolution, put_to_resolver},
        state::DeployState,
    },
    fs::{
        filesystem::FileSystem,
        mode::{execute_disagreement, new_files_are_owner_only, repository_file_mode},
    },
    package::{
        Package,
        event::{
            Condition, ConflictReport, DryRunCounts, EventSender, Location, OperationFailure,
            OperationResult, OperationSuccess, Refusal, Settle, StepCount,
        },
        protect_target_advice,
        refusal::refuse_up_front,
    },
    parts::{Composed, Message, Parts},
};

use super::classify::{
    Classified, PackageCollisions, Purpose, RepoFile, RepoRead, ResolvedHome, classify_entry,
    planned_entries, read_repo_file,
};
use super::deploy_entry::{
    Decided, DeployUnit, Ledger, conflict_report, deploy_and_record, leave_conflict,
    record_and_save, skip_in_place,
};
use super::orphan::{self, Catalog};
use super::port::DeployOptions;
use super::secret::{SecretDeploy, SecretOutcome, programs_of};
use super::state_file::{
    DeployStateFailure, DeployStateWarning, LoadedState, Recorded, Recorder, StateLoad,
    load_deploy_state,
};
use super::target_mode;
use crate::package::collect::warning::CollectionRefusal;

/// What a deploy covers.
pub(super) enum Scope {
    /// Every package. Carries what collecting them refused, each counted as one
    /// refusal before any package is looked at.
    All(Vec<CollectionRefusal>),
    /// Packages asked for by name, with case folded, and what collecting every
    /// package refused. Those refusals count for nothing here; each is only named
    /// as a spec no target was compared with. A package with nothing to deploy
    /// here is worth saying so.
    Named(String, Vec<CollectionRefusal>),
    /// The packages an install ended with, whose user named at most one of them.
    /// Each package's entries follow an event naming it, and having nothing to
    /// deploy here is said only when it is true of all of them.
    Installed {
        /// The packages' names, with case folded.
        names: Vec<String>,
        /// Names no collected package answers to, each with why. Each counts as
        /// one refusal.
        missing: Vec<(String, OperationFailure)>,
        /// What collecting every package refused, which counts for nothing, as in
        /// [`Scope::Named`].
        refusals: Vec<CollectionRefusal>,
    },
}

impl Scope {
    /// The packages this covers by name, or `None` when it covers every package.
    fn names(&self) -> Option<&[String]> {
        match self {
            Self::All(_) => None,
            Self::Named(name, _) => Some(std::slice::from_ref(name)),
            Self::Installed { names, .. } => Some(names),
        }
    }
}

/// Why a deploy stopped before its last entry.
///
/// Each stop other than the deploy state's is worded once, as a
/// [`DeployStop`], so no two sites that stop a run can describe the same stop
/// differently. The deploy state's stop is a [`DeployStateFailure`].
enum Stop {
    /// The caller canceled the run.
    Canceled,
    /// An entry, a package or a collection refusal stopped the run while
    /// `stop_on_error` is on.
    Refused(DeployStop),
    /// The deploy state could not be written, before a write or after one.
    /// Stops the run whatever `stop_on_error` says.
    Unrecorded(DeployStateFailure),
}

impl Stop {
    /// The run's failure, or `None` for a canceled run, which reports none.
    fn into_failure(self) -> Option<OperationFailure> {
        match self {
            Self::Canceled => None,
            Self::Unrecorded(failure) => Some(OperationFailure::DeployState(failure)),
            Self::Refused(stop) => Some(OperationFailure::Stopped(stop)),
        }
    }
}

/// Why a deploy with `stop_on_error` on stopped, other than over the deploy
/// state: after a refused or failed entry, or before deploying anything.
#[derive(Debug, Clone)]
pub enum DeployStop {
    /// An entry was refused or failed.
    Entry {
        /// The entry's target, as the package file spells it.
        target: PathBuf,
    },
    /// A package was refused whole. Packages are judged before any is walked,
    /// so nothing was deployed.
    Package {
        /// The package's name.
        name: String,
    },
    /// Collecting the packages refused something, before anything was deployed.
    Collection(CollectionRefusal),
}

crate::parts::display_from_parts!(DeployStop);

impl Composed for DeployStop {
    fn parts(&self) -> Parts<'_> {
        let before = || Parts::new().text("Stopped before deploying anything: ");
        let parts = match self {
            Self::Entry { target } => Parts::new()
                .text("Stopped after failing to deploy dotfile '")
                .path(target)
                .text("'"),
            Self::Package { name } => before().text("package '").name(name).text("' is refused"),
            Self::Collection(CollectionRefusal::UnreadableDotfilesDirectory(_)) => {
                before().text("the standalone dotfiles directory could not be read")
            }
            Self::Collection(CollectionRefusal::AmbiguousName { name, .. }) => before()
                .text("several spec files claim the name '")
                .name(name)
                .text("'"),
            Self::Collection(CollectionRefusal::UnloadableSpec { error, .. }) => before()
                .text("spec '")
                .path(error.package_path())
                .text("' could not be loaded"),
        };
        parts.text(" (stop_on_error is enabled)")
    }
}

/// The warning for a package asked for by name that has no dotfiles in
/// `environment`. `so` is what that leaves the command, such as "nothing to
/// deploy".
pub(super) fn no_dotfiles_here<'a>(
    package: &'a Package,
    environment: &'a str,
    so: &'static str,
) -> Parts<'a> {
    Parts::new()
        .text("Package '")
        .name(package.label())
        .text("' has no dotfiles for environment '")
        .name(environment)
        .text("'; ")
        .text(so)
}

/// How one entry ended, for the loop to tally once.
pub(super) enum EntryOutcome {
    Deployed,
    /// The target already holds what would be written.
    UpToDate,
    /// A dry run found that a real one would write it.
    WouldDeploy,
    /// A dry run did not run its commands, so whether a real one would write it
    /// is unknown.
    Unverified,
    Conflicted,
    /// Refused, and already reported.
    Refused,
    /// An operation on it failed, and was already reported.
    Failed,
    /// The run was canceled before the entry finished. Counted as nothing.
    Canceled,
    /// The deploy state could not be written, before the entry's write or after
    /// it. Carries why the run stops.
    Unrecorded(DeployStateFailure),
}

/// What a deploy did with each entry, counted as it goes.
#[derive(Default)]
struct DeployTally {
    deployed: usize,
    /// Entries whose target already holds what would be written.
    up_to_date: usize,
    /// What a dry run found it would do. Zero in a run that writes.
    previewed: DryRunCounts,
    conflicts: usize,
    /// Entries, packages and directories this run was asked to deploy and
    /// declined to.
    refused: usize,
    /// Entries where an operation this run tried failed.
    failed: usize,
    /// Orphaned targets whose files are still there. Not an outcome of any entry,
    /// so no part of the step count.
    orphaned: usize,
}

/// How an entry, package or directory the run did not finish ended.
#[derive(Clone, Copy)]
enum Unfinished {
    Refused,
    Failed,
}

impl DeployTally {
    /// Count one refusal or failure, and return the stop it calls for, if any: a
    /// canceled run stops, and otherwise `stop_on_error` decides.
    // One method for both kinds, so a failure cannot get past `stop_on_error` by a
    // path of its own. Cancellation is asked first. Ctrl+C kills a provider
    // command, which then fails, and blaming `stop_on_error` for that sends the
    // user looking for a problem in the package file that is not there.
    fn unfinished(
        &mut self,
        kind: Unfinished,
        config: &SelfieConfig,
        token: &CancellationToken,
        cause: Stop,
    ) -> Option<Stop> {
        match kind {
            Unfinished::Refused => self.refused += 1,
            Unfinished::Failed => self.failed += 1,
        }
        if token.is_cancelled() {
            Some(Stop::Canceled)
        } else if config.stop_on_error() {
            Some(cause)
        } else {
            None
        }
    }

    fn into_success(self, environment: &str, dry_run: bool) -> OperationSuccess {
        // Every count belongs in the total: leaving `refused` or `failed` out would
        // shrink the step count by exactly that many, so a run that refused two of
        // three entries would report (1/1) and the two refusals would vanish from
        // the summary as well as from the counters.
        //
        // That makes this "outcomes recorded" rather than "entries seen": a package
        // refused whole for a top-level unknown key contributes one outcome and no
        // entries.
        let total = self.deployed
            + self.up_to_date
            + self.previewed.would_deploy
            + self.previewed.unverified
            + self.conflicts
            + self.refused
            + self.failed;
        OperationSuccess::DotfilesDeployed {
            deployed_count: self.deployed,
            up_to_date_count: self.up_to_date,
            dry_run: dry_run.then_some(self.previewed),
            conflict_count: self.conflicts,
            refused_count: self.refused,
            failed_count: self.failed,
            orphan_count: self.orphaned,
            environment: environment.to_string(),
            steps_completed: StepCount::new(total, total),
        }
    }
}

/// Everything a deploy needs that does not vary from package to package.
///
/// Grouped because they travel together: `handle_deploy` needs all seven, and
/// builds a [`SecretDeploy`] from them once per package.
// Passed individually, these exceed clippy's too_many_arguments limit.
#[derive(Clone, Copy)]
pub(super) struct DeployContext<'a, F, CR> {
    pub(super) filesystem: &'a F,
    pub(super) runner: &'a CR,
    pub(super) config: &'a SelfieConfig,
    pub(super) sender: &'a EventSender,
    pub(super) options: &'a DeployOptions,
    /// Waited on before a conflict is put to the resolver.
    pub(super) settle: &'a Settle,
    /// The caller's live token. See [`SecretDeploy::token`].
    pub(super) token: &'a CancellationToken,
}

/// Core logic for deploying config files
///
/// Deploys every package in `packages`, over the scope `scope` says. `None`
/// when the run was canceled part way, so the caller reports a cancellation
/// rather than a result.
pub(super) async fn handle_deploy<F, CR>(
    packages: &[Package],
    ctx: &DeployContext<'_, F, CR>,
    scope: Scope,
    catalog: Catalog<'_>,
) -> Option<OperationResult>
where
    F: FileSystem,
    CR: CommandRunner,
{
    let DeployContext {
        filesystem,
        runner,
        config,
        sender,
        options,
        settle,
        token,
    } = *ctx;

    // A run that writes refuses to start over a state file it could not read:
    // proceeding would deploy files it can never record, and the next run would
    // re-evaluate every one of them as untracked. A dry run writes nothing, so it
    // warns instead and previews against an empty state.
    //
    // A state that loads but cannot be written is found by the `Recorder`, which
    // writes it back just before the run's first write of any kind. A dry run
    // writes nothing, so it asks the permissions instead and says what a real run
    // would meet.
    let mut ledger =
        match load_deploy_state(filesystem, config.state_directory().map(PathBuf::as_path)) {
            StateLoad::Usable(loaded) => {
                let warning = if options.dry_run {
                    loaded.reader_warning()
                } else {
                    loaded.directory_warning().cloned()
                };
                if let Some(warning) = warning {
                    sender.send_warning(warning).await;
                }
                if options.dry_run {
                    Ledger::Preview(Some(*loaded))
                } else {
                    Ledger::Record(Recorder::new(*loaded))
                }
            }
            StateLoad::Unusable(failure) if options.dry_run => {
                sender
                    .send_warning(DeployStateWarning::ReadingPast(failure))
                    .await;
                Ledger::Preview(None)
            }
            StateLoad::Unusable(failure) => {
                return Some(OperationResult::Failure(OperationFailure::DeployState(
                    DeployStateFailure::Unusable(failure),
                )));
            }
        };
    // What a dry run over an unusable state file reads drift against.
    let empty = DeployState::empty();

    // Owned rather than borrowed from `ledger`, which is mutably borrowed inside
    // the loop. Taken from the loaded state rather than resolved again, so the
    // copies land beside the state file this run is updating.
    //
    // `None` only where the state could not be loaded at all, which is a dry run
    // and nothing else. A dry run over a state file selfie *can* read still has a
    // root here; what keeps it from writing a copy is its preview ledger, under
    // which `deploy_and_record` never reaches the write.
    let backups_root: Option<PathBuf> = ledger.loaded().map(LoadedState::backups_root);
    // Targets this run has settled, and where each one's former content went.
    let mut backed_up: HashMap<String, Option<PathBuf>> = HashMap::new();

    // Refusals are counted apart from skips because a caller cannot act on a
    // number that means both "nothing to do" and "selfie declined": that
    // conflation is what let `selfie dotfiles deploy` exit 0 having deployed nothing
    // (selfie-c28).
    let mut tally = DeployTally::default();
    // Whether an in-sync record's base, source or package was set or corrected,
    // for the one save at the end.
    let mut placed = false;

    // Set when the run stops early. Held rather than returned so every stop
    // reports through the one failure below.
    //
    // Every refusal and failure goes through `DeployTally::unfinished`, which
    // decides whether it stops the run. A failed state record stops the run whatever
    // `stop_on_error` says, because the next entry would fail the same way.
    let mut stopped: Option<Stop> = None;

    // Known before any package is looked at, so under `stop_on_error` the run
    // stops before it deploys anything: no package is walked once `stopped` is set
    // here.
    let refusals = match &scope {
        Scope::All(refusals) => refusals.as_slice(),
        Scope::Named(..) | Scope::Installed { .. } => &[],
    };
    for refusal in refusals {
        stopped = tally.unfinished(
            Unfinished::Refused,
            config,
            token,
            Stop::Refused(DeployStop::Collection(refusal.clone())),
        );
        if stopped.is_some() {
            break;
        }
    }
    if let Scope::Installed { missing, .. } = &scope {
        for (name, failure) in missing {
            sender.send_warning(failure.message()).await;
            stopped = tally.unfinished(
                Unfinished::Refused,
                config,
                token,
                Stop::Refused(DeployStop::Package { name: name.clone() }),
            );
            if stopped.is_some() {
                break;
            }
        }
    }
    // A run that carries on deploys targets it could not compare with what
    // collection refused, so it says so, naming each. A stopped run deploys
    // nothing, so it has nothing to say. A named run sent no warning of its own
    // for a spec of another name, so it says why for each; a run over everything
    // already did, and names them in one line.
    // A run canceled by now, during the state load, deploys nothing either.
    if stopped.is_none() && !token.is_cancelled() {
        match &scope {
            Scope::All(refusals) => {
                crate::package::collect::unchecked::send_unchecked_line(
                    sender, refusals, packages, config,
                )
                .await;
            }
            Scope::Named(_, refusals) | Scope::Installed { refusals, .. } => {
                let places = crate::package::collect::unchecked::beside(
                    refusals,
                    catalog.packages,
                    packages,
                    config.environment(),
                );
                crate::package::collect::unchecked::send_unchecked_warnings(
                    sender,
                    &places,
                    packages,
                    config,
                    crate::package::collect::unchecked::Checking::Deploy,
                )
                .await;
            }
        }
    }

    // Packages refused whole are known before any is walked, through the one
    // function that answers whether deploy refuses a package at all, so they are
    // reported together and, under `stop_on_error`, stop the run before anything
    // deploys. A `configs:` or a `_dotfiles:` anchor leaves the list selfie read
    // empty or short, so the `is_empty` check below would pass over such a package
    // in silence (selfie-g199, selfie-jt6m).
    let packages = if stopped.is_some() {
        Vec::new()
    } else {
        let (packages, refused) = refuse_up_front(packages, config.environment(), sender).await;
        for package in &refused {
            stopped = tally.unfinished(
                Unfinished::Refused,
                config,
                token,
                Stop::Refused(DeployStop::Package {
                    name: package.name().to_string(),
                }),
            );
            if stopped.is_some() {
                break;
            }
        }
        if stopped.is_some() {
            Vec::new()
        } else {
            packages
        }
    };

    // The programs whose commands have failed in this run. A failure is usually
    // shared by that program's later commands: a locked vault or a dismissed
    // biometric prompt fails every later `op read` the same way, each after its own
    // prompt or `command_timeout`. So a later entry running one of these programs
    // is refused without running anything, while other programs' entries and
    // repository files still deploy. A dry run runs no command, so never adds one.
    let mut failed_programs: BTreeSet<String> = BTreeSet::new();

    // Asked once, so every package compares targets against the same home.
    let home = ResolvedHome::of(filesystem);
    let repository = config.repository_directories();
    // Over every collected package, not only the ones this run deploys.
    let across = CrossSpecCollisions::of(
        catalog.packages.iter().map(|package| {
            (
                package,
                package.effective_dotfiles(&home, Some(config.environment())),
            )
        }),
        &home,
        config.environment(),
    );

    // Announced only once the run is known to walk, so a stopped or canceled run
    // announces nothing. The resolver hears it first, on this task, so a
    // conflict put to it on the first entry can already lay itself out.
    if stopped.is_none() && !token.is_cancelled() {
        let entries = planned_entries(packages.iter().copied(), &home, &across, config);
        if let Some(resolver) = &options.conflict_resolver {
            resolver.planned(&entries);
        }
        sender.send_dotfile_entries_planned(entries).await;
    }

    if stopped.is_none()
        && !token.is_cancelled()
        && matches!(scope, Scope::Installed { .. })
        && !packages.is_empty()
        && packages.iter().all(|package| {
            package
                .effective_dotfiles(&home, Some(config.environment()))
                .is_empty()
        })
    {
        sender
            .send_warning(
                Parts::new()
                    .text("No package in this run has dotfiles for environment '")
                    .name(config.environment())
                    .text("'; nothing to deploy"),
            )
            .await;
    }

    'packages: for package in packages {
        let dotfiles = package.effective_dotfiles(&home, Some(config.environment()));
        let package_name = package.spec_name();
        let collisions = PackageCollisions::of(package, &home, config.environment(), &across);

        if dotfiles.is_empty() {
            // A named package with nothing for this environment would otherwise
            // complete with every count at zero, which reads as "already up to
            // date". The run says so instead, and does not fail: on a machine
            // where the package declares nothing, nothing to deploy is the right
            // answer.
            if matches!(scope, Scope::Named(..)) {
                sender
                    .send_warning(no_dotfiles_here(
                        package,
                        config.environment(),
                        "nothing to deploy",
                    ))
                    .await;
            }
            continue;
        }
        if matches!(scope, Scope::Installed { .. })
            && let Some(name) = package.spec_name_as_spelled()
        {
            sender.send_dotfiles_of_package(name).await;
        }

        // Source paths resolve relative to the YAML file's parent directory,
        // so packages/fnm.yaml with source "fnm/init.fish" → packages/fnm/init.fish
        let base_dir = super::classify::base_dir(package);
        let source_base = super::classify::source_base(config, package);

        let secret_deploy = SecretDeploy {
            base_dir: &base_dir,
            package: package.name(),
            filesystem,
            runner,
            config,
            sender,
            options,
            settle,
            token,
        };

        for scoped in &dotfiles {
            let entry = scoped.entry;
            // Between entries: refuse to start another entry's commands once the
            // user has asked to stop. The *mid-command* case cannot be caught
            // here: the resolve of a command the cancel killed returns
            // `SecretOutcome::Canceled`, which stops the run without counting the entry.
            if token.is_cancelled() {
                stopped = Some(Stop::Canceled);
                break 'packages;
            }
            // The stop any refusal of this entry calls for, when `stop_on_error`
            // is on.
            let failed = || {
                Stop::Refused(DeployStop::Entry {
                    target: entry.target().as_path().into(),
                })
            };

            // Settled once for the entry, and tallied once below, so every way an
            // entry can end reports, counts and stops through one place.
            let outcome = 'entry: {
                let classified = match classify_entry(
                    filesystem,
                    &base_dir,
                    source_base.as_ref(),
                    *scoped,
                    &collisions,
                    &repository,
                    Purpose::Deploy,
                ) {
                    Ok(classified) => classified,
                    Err(refusal) => {
                        sender
                            .send_dotfile_refused(package.name(), entry.target(), refusal)
                            .await;
                        break 'entry EntryOutcome::Refused;
                    }
                };

                let repo = match classified {
                    Classified::RepoFile(repo) => repo,
                    // Secret-bearing entries resolve their content by running
                    // commands, compare it in memory, and record nothing.
                    Classified::SecretBearing(secret) => {
                        // A secret-bearing entry records nothing, but its write is a
                        // write, so the state is written back before it as before any.
                        let mut write_back = || match &mut ledger {
                            Ledger::Record(recorder) => recorder.writable(filesystem).map(|_| ()),
                            Ledger::Preview(_) => Ok(()),
                        };
                        let ended = if let Some(program) = programs_of(entry)
                            .into_iter()
                            .find(|program| failed_programs.contains(program))
                        {
                            let refusal = Refusal::found(
                                (Condition::EarlierProgramFailed, Location::Entry),
                                super::refusal::skipping(entry.target())
                                    .text("an earlier `")
                                    .name(program.as_str())
                                    .text("` command failed; no command was run"),
                            );
                            sender
                                .send_dotfile_refused(package.name(), entry.target(), refusal)
                                .await;
                            secret_deploy
                                .leave_unresolved(&secret, &mut write_back, SecretOutcome::Refused)
                                .await
                        } else {
                            secret_deploy.deploy(&secret, &mut write_back).await
                        };
                        break 'entry match ended {
                            SecretOutcome::Deployed => EntryOutcome::Deployed,
                            SecretOutcome::UpToDate => EntryOutcome::UpToDate,
                            SecretOutcome::WouldDeploy => EntryOutcome::WouldDeploy,
                            SecretOutcome::Unverified => EntryOutcome::Unverified,
                            SecretOutcome::Conflicted => EntryOutcome::Conflicted,
                            SecretOutcome::Refused => EntryOutcome::Refused,
                            SecretOutcome::Failed => EntryOutcome::Failed,
                            SecretOutcome::CommandFailed(program) => {
                                failed_programs.insert(program);
                                EntryOutcome::Failed
                            }
                            SecretOutcome::StateNotWritable(failure) => EntryOutcome::Unrecorded(
                                DeployStateFailure::StoppedBeforeWriting(failure),
                            ),
                            SecretOutcome::Canceled => EntryOutcome::Canceled,
                        };
                    }
                };

                let RepoRead {
                    source_content,
                    source_execute,
                    current,
                } = match read_repo_file(filesystem, &repo) {
                    Ok(read) => read,
                    Err(refusal) => {
                        sender
                            .send_dotfile_refused(package.name(), entry.target(), refusal)
                            .await;
                        break 'entry EntryOutcome::Refused;
                    }
                };
                if let Some(mode) = entry.mode()
                    && let Some(warning) =
                        execute_disagreement(&repo.source_path, source_execute, mode)
                {
                    sender.send_warning(warning).await;
                }
                let source_mode = repository_file_mode(filesystem, &repo.source_path);
                if let Some(found) = source_mode
                    && let Some(warning) = entry.exposed_target(
                        &repo.source_path,
                        found,
                        current.as_ref().map(|current| current.mode),
                    )
                    && (current.is_some() || !new_files_are_owner_only(filesystem))
                {
                    let advised = warning
                        .parts()
                        .text(" ")
                        .append(protect_target_advice(found));
                    sender.send_warning(Message::from(advised)).await;
                }
                let RepoFile {
                    source,
                    event_source,
                    target: target_path,
                    ..
                } = repo;
                let source_checksum = compute_checksum(source_content.as_bytes());

                let bytes = current.as_ref().map(|current| current.bytes.as_slice());
                let target_checksum = bytes.map(compute_checksum);

                // State is keyed by the expanded target, the one path that has one
                // file and one checksum however many sources name it.
                let target_key = target_path.state_key();
                let unit = DeployUnit {
                    event_source: &event_source,
                    target_path: &target_path,
                    target_key: &target_key,
                    source_content: &source_content,
                    source_checksum: &source_checksum,
                    source_execute,
                    source_mode,
                    source,
                    package: package_name.as_deref(),
                    package_name: package.name(),
                    entry,
                    backups: backups_root.as_deref(),
                };

                let state = ledger.loaded().map_or(&empty, LoadedState::state);
                let drift =
                    state.detect_drift(&target_key, &source_checksum, target_checksum.as_deref());
                let recorded = state
                    .get(&target_key)
                    .is_some_and(|entry| entry.checksum() == source_checksum);
                let decision = deploy_decision(drift.as_ref(), target_checksum.is_some());

                // Every arm that writes names what the target held when it decided, and
                // the one write below carries it out, so the two ways to reach a write
                // cannot count or record it differently.
                let decided = match decision {
                    DeployDecision::Deploy => Decided::Now(current.as_ref()),
                    DeployDecision::Skip(reason) => {
                        // Record in-sync content the state does not hold: an untracked
                        // target's, or what a target and its source both changed to.
                        // Under an old checksum, the source's next change would read as
                        // one on both sides. A symlinked target never reaches here: the
                        // guard above refused it before the read.
                        if !recorded && let Ledger::Record(recorder) = &mut ledger {
                            let mut loaded = match recorder.writable(filesystem) {
                                Ok(loaded) => loaded,
                                Err(failure) => {
                                    break 'entry EntryOutcome::Unrecorded(
                                        DeployStateFailure::StoppedBeforeWriting(failure),
                                    );
                                }
                            };
                            if let Some(reason) = record_and_save(
                                filesystem,
                                &mut loaded,
                                sender,
                                Recorded::InSync,
                                &unit,
                            )
                            .await
                            {
                                break 'entry EntryOutcome::Unrecorded(reason);
                            }
                        }
                        // A tracked record names the directory, source and package
                        // this entry is read from now, whether it named none or
                        // others, so an orphan it later becomes is shown where its
                        // spec last was. The package moves with the other two because
                        // the orphan check that also names it can stop early.
                        // A spec moved between the two directories with its content
                        // unchanged reaches only this arm. Only in memory: the run
                        // saves once at its end, and a failure to save it costs
                        // nothing but the location, so it never stops the run.
                        if let crate::package::event::DotfileSource::File(
                            crate::package::event::RepoPath {
                                base: Some(base),
                                path,
                            },
                        ) = &event_source
                            && let Ledger::Record(recorder) = &mut ledger
                        {
                            placed |= recorder.state_mut().place(
                                &target_key,
                                &path.to_string_lossy(),
                                base.kind,
                                package_name.as_deref(),
                            );
                        }

                        break 'entry skip_in_place(
                            filesystem,
                            sender,
                            &mut ledger,
                            &unit,
                            current.as_ref(),
                            reason,
                        )
                        .await;
                    }
                    DeployDecision::Conflict => {
                        // Built only where it is read. It renders two whole files, and
                        // a run that accepts without asking reads it nowhere.
                        //
                        // An absent target decides `Deploy`, so a conflict always has
                        // bytes; the default is never reached.
                        let mode = current.as_ref().map(|current| current.mode);
                        let render = || conflict_report(bytes.unwrap_or_default(), mode, &unit);
                        // Rendered at most once. A declined conflict reaches the
                        // resolver branch and then the reported-conflict branch, and
                        // both read the report.
                        let mut rendered: Option<ConflictReport> = None;

                        // Determine whether to accept: --yes flag, interactive
                        // resolver, or neither (report the conflict).
                        //
                        // A dry run accepts nothing, whatever else was asked for,
                        // and is asked first for that reason. It writes nothing, so
                        // there is no answer to honor, and an accept would carry the
                        // entry to the write's dry-run preview and report it as
                        // skipped -- leaving the summary at zero conflicts. The preview
                        // someone runs to see what `--yes` would overwrite is the one
                        // place that count has to be right.
                        let mut decided = Decided::Now(current.as_ref());
                        let mut declined = false;
                        let accept = if options.dry_run {
                            false
                        } else if options.auto_accept && unit.private_because(mode).is_none() {
                            // A conflict whose content is hidden is not accepted unseen:
                            // whoever asked for this may never have been told what the
                            // target holds, so only the resolver can accept it.
                            true
                        } else if let Some(resolver) = &options.conflict_resolver {
                            // Written back before the prompt, so no answer is asked for
                            // a write that cannot happen.
                            if let Ledger::Record(recorder) = &mut ledger
                                && let Err(failure) = recorder.writable(filesystem)
                            {
                                break 'entry EntryOutcome::Unrecorded(
                                    DeployStateFailure::StoppedBeforeWriting(failure),
                                );
                            }
                            // The prompt waits on the user, so what the decision read
                            // may no longer be at the target when the write comes.
                            decided = Decided::BeforePrompt;
                            let src = event_source.clone();
                            let tgt = target_path.display().to_string();
                            let report = rendered.get_or_insert_with(&render).clone();
                            let mode = mode.and_then(|found| target_mode::difference(entry, found));
                            let answer = put_to_resolver(resolver, settle, token, move |r| {
                                r.resolve(
                                    &tgt,
                                    ConflictDetail::File {
                                        source: &src,
                                        report: &report,
                                        mode,
                                    },
                                )
                            })
                            .await;
                            // A run canceled before the prompt ends here, as a
                            // canceled run ends at any other entry.
                            if answer == Asked::Canceled {
                                break 'entry EntryOutcome::Canceled;
                            }
                            declined = answer == Asked::Answered(ConflictResolution::Skip);
                            answer == Asked::Answered(ConflictResolution::Accept)
                        } else {
                            false
                        };

                        if accept {
                            decided
                        } else {
                            sender
                                .send_dotfile_conflict(
                                    &event_source,
                                    target_path.display(),
                                    rendered.take().unwrap_or_else(render),
                                    declined,
                                )
                                .await;
                            break 'entry leave_conflict(
                                filesystem,
                                sender,
                                &mut ledger,
                                &unit,
                                current.as_ref(),
                            )
                            .await;
                        }
                    }
                };

                deploy_and_record(
                    filesystem,
                    sender,
                    &mut ledger,
                    &unit,
                    decided,
                    &mut backed_up,
                )
                .await
            };

            match outcome {
                EntryOutcome::Deployed => tally.deployed += 1,
                EntryOutcome::UpToDate => tally.up_to_date += 1,
                EntryOutcome::WouldDeploy => tally.previewed.would_deploy += 1,
                EntryOutcome::Unverified => tally.previewed.unverified += 1,
                EntryOutcome::Conflicted => tally.conflicts += 1,
                EntryOutcome::Refused => {
                    if let Some(stop) =
                        tally.unfinished(Unfinished::Refused, config, token, failed())
                    {
                        stopped = Some(stop);
                        break 'packages;
                    }
                }
                EntryOutcome::Failed => {
                    if let Some(stop) =
                        tally.unfinished(Unfinished::Failed, config, token, failed())
                    {
                        stopped = Some(stop);
                        break 'packages;
                    }
                }
                EntryOutcome::Unrecorded(reason) => {
                    stopped = Some(Stop::Unrecorded(reason));
                    break 'packages;
                }
                EntryOutcome::Canceled => {
                    stopped = Some(Stop::Canceled);
                    break 'packages;
                }
            }
        }
    }

    // Cancellation arriving once the *last* entry has started is seen by nothing
    // above: the loop's guard sits at the top of each entry, so when there is no
    // next entry it never runs again, and a command that finishes despite the
    // cancellation leaves `stopped` as `None`. The run would then report success
    // for a run the user interrupted — and for a provider entry that means a
    // credential written to disk after Ctrl+C, with nothing in the stream saying
    // so.
    //
    // Does not overwrite an existing reason: `stop_on_error` names the entry that
    // failed, which is more specific than this.
    if stopped.is_none() && token.is_cancelled() {
        stopped = Some(Stop::Canceled);
    }

    if let Some(stop) = stopped {
        return stop.into_failure().map(OperationResult::Failure);
    }

    // Orphans are judged after the entries, so a record this run just wrote is
    // judged as written. A run that stopped part way neither reports nor drops
    // anything.
    let findings = orphan::check(
        filesystem,
        catalog,
        config,
        ledger.loaded().map_or(&empty, LoadedState::state),
        scope.names(),
        sender,
    )
    .await;
    // The token is asked again after the orphans are reported: a cancel that
    // arrived while they were being sent must still stop the run before it writes.
    if token.is_cancelled() {
        return None;
    }
    tally.orphaned = findings.reported;
    // A dry run has no state to change, or leaves the one it read alone. The tidy
    // writes the state only when it changed something.
    if let Ledger::Record(recorder) = &mut ledger
        && (findings.settle(recorder.state_mut()) | placed)
        && let Err(e) = recorder.save(filesystem)
    {
        // Every deployment is already recorded; only the housekeeping is lost,
        // and the next run redoes it.
        sender.send_warning(DeployStateWarning::Untidied(e)).await;
    }

    Some(OperationResult::Success(
        tally.into_success(config.environment(), options.dry_run),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    // A refused stop is the run's failure, worded by its DeployStop, and a
    // canceled run reports none.
    #[test]
    fn a_stop_is_the_runs_failure() {
        let stop = DeployStop::Package {
            name: "tool".to_string(),
        };

        assert!(matches!(
            Stop::Refused(stop).into_failure(),
            Some(OperationFailure::Stopped(DeployStop::Package { name })) if name == "tool"
        ));
        assert!(Stop::Canceled.into_failure().is_none());
    }
}
