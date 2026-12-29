//! Reporting how far every tracked target has drifted from its source.
//!
//! Reads and compares; writes nothing, records nothing and resolves no conflict.
//! A canceled run stops between entries and says so to its caller, so a partial
//! count is never read as a clean result.

use crate::package::collect::CrossSpecCollisions;
use crate::package::collect::unchecked::{self, Checking};
use crate::package::collect::warning::CollectionRefusal;

use tokio_util::sync::CancellationToken;

use crate::{
    config::SelfieConfig,
    dotfile_service::{deploy::compute_checksum, state::DeployState},
    fs::filesystem::FileSystem,
    package::{
        Package,
        event::{DriftType, EventSender, OperationResult, OperationSuccess, StepCount},
        refusal::refuse_up_front,
    },
};

use super::classify::{
    Classified, PackageCollisions, Purpose, RepoRead, ResolvedHome, classify_entry,
    planned_entries, read_repo_file,
};
use super::deploy_run::no_dotfiles_here;
use super::orphan::{self, Catalog};
use super::state_file::{DeployStateWarning, StateLoad, load_deploy_state};
use super::target_mode::difference;

/// Which packages a drift check covers.
pub(super) enum Checked<'a> {
    /// Every package in the catalog.
    All,
    /// The packages a user asked for by name.
    Named {
        /// The name, lowercased.
        name: String,
        packages: &'a [Package],
    },
}

/// Core logic for checking drift, or `None` if the run was canceled part way.
///
/// `None` says the run was left early and the counts are partial. Only the
/// caller can report that, and it must not infer it from the token: a run that
/// finished its orphan check is a whole answer even if the token was canceled
/// after it, and a collection failure is not a cancellation whatever the token
/// says.
///
/// `collection_refusals` is what collecting the catalog's packages refused, such
/// as a dotfiles directory it could not list or a name several spec files claim.
/// Each is named as something no target was compared with, and in a check of
/// everything each counts as one refusal.
pub(super) async fn handle_check_drift<F>(
    checked: Checked<'_>,
    catalog: Catalog<'_>,
    filesystem: &F,
    config: &SelfieConfig,
    sender: &EventSender,
    token: &CancellationToken,
    collection_refusals: &[CollectionRefusal],
) -> Option<OperationResult>
where
    F: FileSystem,
{
    // Drift only reads, so an unusable state file is reported and the check runs
    // against an empty one: every entry then shows as untracked, which is the
    // honest answer while the file cannot be read.
    //
    // `recordable` says whether a deploy could record an entry: the state was read,
    // and its directory's permissions let it be written.
    let (deploy_state, recordable) = match load_deploy_state(
        filesystem,
        config.state_directory().map(std::path::PathBuf::as_path),
    ) {
        StateLoad::Usable(loaded) => {
            if let Some(warning) = loaded.reader_warning() {
                sender.send_warning(warning).await;
            }
            let recordable = loaded.creation_refusal().is_none();
            (loaded.into_state(), recordable)
        }
        StateLoad::Unusable(failure) => {
            sender
                .send_warning(DeployStateWarning::ReadingPast(failure))
                .await;
            (DeployState::empty(), false)
        }
    };

    // One refusal for each thing collection refused, as deploy counts them: a drift
    // report missing every standalone dotfile, or a package it never examined,
    // must not read as all clear. A check by name found its package, so it lost
    // nothing to them.
    let mut tally = DriftTally {
        refused: match checked {
            Checked::All => collection_refusals.len(),
            Checked::Named { .. } => 0,
        },
        ..DriftTally::default()
    };

    // A guard at each place a cancel can land, because a `for` body's first
    // statement never runs over an empty set. This one stops a cancel that arrived
    // before or during the state load above before any package is read, so such a
    // run never reports zero counts and exit 0 for a check that examined nothing.
    if token.is_cancelled() {
        return None;
    }
    // Sent where deploy sends it, once the run is known to carry on. A check by
    // name sent no finding about another spec, so it says why for each.
    let selected = match &checked {
        Checked::All => {
            unchecked::send_unchecked_line(sender, collection_refusals, catalog.packages, config)
                .await;
            catalog.packages
        }
        Checked::Named { packages, .. } => {
            let places = unchecked::beside(
                collection_refusals,
                catalog.packages,
                packages,
                config.environment(),
            );
            unchecked::send_unchecked_warnings(sender, &places, packages, config, Checking::Drift)
                .await;
            packages
        }
    };

    // Asked once, so every package compares targets against the same home.
    let home = ResolvedHome::of(filesystem);
    let repository = config.repository_directories();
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
    // The same question deploy asks, so the two commands cannot answer
    // differently about one file. Drift reporting a package clean while deploy
    // refuses it is worse than either answer alone: it sends a reader to run the
    // command that will not run. A package refused whole has no entry examined
    // at all, so its reason is reported against the package.
    let (packages, refused) = refuse_up_front(selected, config.environment(), sender).await;
    tally.refused += refused.len();
    // As deploy announces: only for a run still going.
    if token.is_cancelled() {
        return None;
    }
    sender
        .send_dotfile_entries_planned(planned_entries(
            packages.iter().copied(),
            &home,
            &across,
            config,
        ))
        .await;

    for package in packages {
        // Between packages, for a run whose entries are few or absent.
        if token.is_cancelled() {
            return None;
        }

        // Source paths resolve relative to the YAML file's parent directory
        let base_dir = super::classify::base_dir(package);
        let source_base = super::classify::source_base(config, package);

        // The same collisions deploy refuses, so drift refuses the same entries.
        let collisions = PackageCollisions::of(package, &home, config.environment(), &across);

        let dotfiles = package.effective_dotfiles(&home, Some(config.environment()));
        // Zero counts alone would read as a package found in sync.
        if dotfiles.is_empty() && matches!(checked, Checked::Named { .. }) {
            sender
                .send_warning(no_dotfiles_here(
                    package,
                    config.environment(),
                    "nothing to check",
                ))
                .await;
        }
        for scoped in &dotfiles {
            // Between entries. Drift reads and checksums every tracked file, so
            // over a large repository an unchecked run goes on long after the
            // receiver is gone.
            if token.is_cancelled() {
                return None;
            }

            // Refused for the same reasons deploy refuses it, in the same order. A
            // drift check that described an undeployable entry differently would
            // send the user looking for a different problem from the one deploy
            // reports, and every refusal counts: a green result over an entry drift
            // never examined is a false success.
            let repo = match classify_entry(
                filesystem,
                &base_dir,
                source_base.as_ref(),
                *scoped,
                &collisions,
                &repository,
                Purpose::Check,
            ) {
                Ok(Classified::RepoFile(repo)) => repo,
                // Secret-bearing entries hold no deploy state, so there is nothing
                // to compare against, and resolving them here would run the user's
                // commands: leaking content into a read-only operation and
                // prompting for authentication. Classified first all the same, so
                // an entry deploy would refuse is reported as refused rather than as
                // merely unverifiable.
                //
                // Reported as unverifiable rather than counted as drift or as a
                // refusal. Either would leave `dotfiles drift` permanently dirty on
                // any machine with one provider-sourced dotfile (ADR-0003).
                Ok(Classified::SecretBearing(secret)) => {
                    // The mode takes no command to compare, so one that differs from
                    // the entry's `mode` is drift.
                    let mode = filesystem
                        .target_mode(&secret.path)
                        .ok()
                        .and_then(|found| difference(scoped.entry, found));
                    if mode.is_some() {
                        sender
                            .send_dotfile_drift_detected(
                                &secret.source,
                                secret.path.display(),
                                None,
                                mode,
                            )
                            .await;
                        tally.compared += 1;
                        tally.drifted += 1;
                        continue;
                    }
                    sender
                        .send_dotfile_skipped(
                            &secret.source,
                            secret.path.display(),
                            crate::package::event::SkipReason::Unverifiable,
                        )
                        .await;
                    tally.unverified += 1;
                    continue;
                }
                Err(refusal) => {
                    sender
                        .send_dotfile_refused(package.name(), scoped.entry.target(), refusal)
                        .await;
                    tally.refused += 1;
                    continue;
                }
            };
            let RepoRead {
                source_content,
                current,
                ..
            } = match read_repo_file(filesystem, &repo) {
                Ok(read) => read,
                Err(refusal) => {
                    sender
                        .send_dotfile_refused(package.name(), scoped.entry.target(), refusal)
                        .await;
                    tally.refused += 1;
                    continue;
                }
            };
            let source_checksum = compute_checksum(source_content.as_bytes());
            let mode = current
                .as_ref()
                .and_then(|current| difference(scoped.entry, current.mode));
            let target_checksum = current.map(|current| compute_checksum(&current.bytes));

            tally.compared += 1;
            let drift = deploy_state
                .detect_drift(
                    &repo.target.state_key(),
                    &source_checksum,
                    target_checksum.as_deref(),
                )
                .map(|drift| match drift {
                    // Both names promise that a deploy settles the entry, and deploy
                    // stops while it cannot read or write the records.
                    DriftType::New | DriftType::MatchesNotRecorded if !recordable => {
                        DriftType::NotTracked
                    }
                    // Only the content matches, and a deploy would change the file.
                    DriftType::MatchesNotRecorded if mode.is_some() => DriftType::NotTracked,
                    drift => drift,
                });
            if drift.is_some() || mode.is_some() {
                let counted = match drift {
                    Some(DriftType::New) => &mut tally.new,
                    Some(DriftType::MatchesNotRecorded) => &mut tally.matches_not_recorded,
                    _ => &mut tally.drifted,
                };
                *counted += 1;
                sender
                    .send_dotfile_drift_detected(
                        &repo.event_source,
                        repo.target.display(),
                        drift,
                        mode,
                    )
                    .await;
            }
        }
    }

    // The orphan check is part of the answer, so a cancel that arrives before it
    // leaves the answer partial.
    if token.is_cancelled() {
        return None;
    }
    // Drift reports and writes nothing, so a gone orphan's record is left for a
    // deploy to drop.
    let owners = match checked {
        Checked::All => None,
        Checked::Named { name, .. } => Some([name]),
    };
    let findings = orphan::check(
        filesystem,
        catalog,
        config,
        &deploy_state,
        owners.as_ref().map(<[String; 1]>::as_slice),
        sender,
    )
    .await;
    tally.orphaned = findings.reported;
    tally.unjudged = findings.unjudged;
    // The token is asked again after the orphans are reported: a cancel that
    // arrived while they were being checked leaves the answer partial.
    if token.is_cancelled() {
        return None;
    }

    Some(OperationResult::Success(
        tally.into_success(config.environment()),
    ))
}

/// What a drift check found for each entry, counted as it goes.
#[derive(Default)]
struct DriftTally {
    /// Entries never deployed, with nothing at their targets.
    new: usize,
    /// Entries with no record whose targets already match.
    matches_not_recorded: usize,
    drifted: usize,
    /// Entries compared against their source, and nothing else. `sync status`
    /// takes the entries in place from this, so an entry refused or reported
    /// unverified never reaches it.
    compared: usize,
    refused: usize,
    unverified: usize,
    /// Orphaned targets whose files are still there. Neither drift nor a refusal.
    orphaned: usize,
    /// Recorded targets the orphan check could not judge.
    unjudged: usize,
}

impl DriftTally {
    fn into_success(self, environment: &str) -> OperationSuccess {
        OperationSuccess::DotfileDriftChecked {
            new_count: self.new,
            matches_not_recorded_count: self.matches_not_recorded,
            drift_count: self.drifted,
            total_count: self.compared,
            refused_count: self.refused,
            unverified_count: self.unverified,
            orphan_count: self.orphaned,
            unjudged_count: self.unjudged,
            environment: environment.to_string(),
            steps_completed: StepCount::new(self.compared, self.compared),
        }
    }
}
