//! Handler for `selfie sync status`.

use crate::terminal_text::{DisplayPath, Name, Shown, lit, padded, shown, width};
use tokio_util::sync::CancellationToken;

use selfie::{
    git::{PushDestination, PushTarget, RemoteBranch, Upstream, Waiting},
    package::{
        PrivateBecause,
        event::{DriftedTarget, OperationResult, OperationSuccess, Outcome, PackageEvent},
    },
    sync_service::SyncService,
};

use crate::{
    commands::common::create_sync_service,
    config::CliConfig,
    deploy_advice::{ForDeploy, deploy_advice, stops_deploy},
    display_manager::{DisplayManager, INDENT, shorten_path},
    entry_rows::{COLUMN_CAP, EntryOutcome},
    event_processor::{EventProcessor, Exit},
    formatters::{plural, with_quoted_command},
};

pub(crate) async fn handle_status(
    config: &CliConfig,
    display: &DisplayManager,
    cancellation_token: CancellationToken,
) -> Exit {
    let service = create_sync_service(config, cancellation_token);

    let event_stream = service.status().await;

    let display_for_handler = display.clone();
    let processor = EventProcessor::new(display.clone());
    let mut deploy_stopped = false;
    let result = processor
        .process_events(event_stream, move |event| {
            deploy_stopped |= stops_deploy(event);
            handle_status_event(event, &display_for_handler, deploy_stopped)
        })
        .await;

    result.exit
}

// `deploy_stopped` says whether an earlier event reported a state that `selfie dotfiles
// deploy` refuses to run with.
fn handle_status_event(
    event: &PackageEvent,
    display: &DisplayManager,
    deploy_stopped: bool,
) -> bool {
    match event {
        PackageEvent::SyncRepoStatus {
            repo_root,
            branch,
            added_count,
            modified_count,
            deleted_count,
            staged_count,
            upstream,
            pulls_from,
            push,
            private_files,
            unread_specs,
            ..
        } => {
            let short_root = shorten_path(&repo_root.to_string_lossy());
            let branch_str = branch.as_deref().map_or_else(
                || lit!("(detached)").into(),
                |branch| Shown::from(Name::new(branch)),
            );

            let changes =
                changes_line(*added_count, *modified_count, *deleted_count, *staged_count);
            let repository = shown!("Repository: {} ({})", short_root, branch_str);
            // The check mark is for a tree with nothing to commit on a branch
            // that was compared with its upstream.
            match upstream {
                _ if !matches!(push.target, PushTarget::Upstream) => {
                    print_two_remotes(
                        display,
                        repository,
                        changes,
                        upstream,
                        pulls_from.as_ref(),
                        push,
                    );
                }
                Upstream::Tracked { ahead, behind } => {
                    if changes.is_none() {
                        display.print_success(repository);
                    } else {
                        display.print_info(repository);
                    }
                    let position = position_line(pulls_from.as_ref(), *ahead, *behind);
                    for line in [changes_or_none(changes), position] {
                        display.println(shown!("{}{}", INDENT, line));
                    }
                }
                Upstream::Uncounted(uncounted) => {
                    display.print_info(repository);
                    display.println(shown!("{}{}", INDENT, changes_or_none(changes)));
                    display.print_result(Outcome::Found, crate::received::composed(uncounted));
                }
                Upstream::Missing(missing) => {
                    display.print_info(repository);
                    display.println(shown!("{}{}", INDENT, changes_or_none(changes)));
                    // Part of this command's answer, as the drift line is, so it
                    // is on stdout.
                    display.print_result(Outcome::Found, crate::received::composed(missing));
                }
            }
            if let Some(message) = push.refspecs_message() {
                display.print_result(Outcome::Found, crate::received::composed(&message));
            }
            for file in private_files {
                let path = DisplayPath::of(&file.path);
                display.print_warning(match &file.because {
                    PrivateBecause::OwnerOnlyMode | PrivateBecause::RunsCommands => shown!(
                        "'{}' is the file of a private entry and has changed. A push would send \
                         its content to the remote.",
                        path
                    ),
                    PrivateBecause::OwnerOnlyOnDisk => shown!(
                        "'{}' has changed. Its entry has no `mode`, and only you can access the \
                         file or its target, so it is taken for private. A push would send its \
                         content to the remote.",
                        path
                    ),
                    PrivateBecause::Refused(reason) => shown!(
                        "'{}' has changed, and selfie refuses its entry, so it is taken for \
                         private: {}. A push would send its content to the remote.",
                        path,
                        crate::received::composed(reason)
                    ),
                });
            }
            if let Some(unread) = unread_specs {
                display.print_warning(crate::received::composed(&unread.sentence()));
            }
            true
        }

        PackageEvent::SyncDriftSummary {
            operation_info,
            new_targets,
            drifted_targets,
            matches_not_recorded_count,
            total_deployed,
            refused_count,
            warned,
            unverified_count: unverified,
            orphan_count,
            unjudged_count,
            drift_outcome,
        } => {
            display.println(lit!(""));
            // Something drift could not check is neither drifted nor up to date.
            // The count is reported first because it bounds what the rest of the
            // line is worth: the counts there cover only what was examined.
            // It counts specs that could not be loaded, packages and unlistable
            // directories alike, so the line names none of them.
            if *refused_count > 0 {
                display.print_warning(shown!(
                    "{} refusal(s) left dotfiles unchecked -- see the warnings above",
                    refused_count
                ));
            }
            // The line and its rows are part of this command's answer, so they are
            // on stdout, marked by what was found.
            let counts = DotfileCounts {
                new: new_targets.len(),
                drifted: drifted_targets.len(),
                matches_not_recorded: *matches_not_recorded_count,
                compared: *total_deployed,
                unverified: *unverified,
                partial: *drift_outcome == Outcome::Failed || *warned > 0,
            };
            // What is new and what drifted depend on the environment, so the line
            // names it.
            let environment = crate::received::Operation::from(operation_info).environment;
            display.print_result(
                counts.outcome(),
                shown!("Dotfiles in '{}'{}", environment, counts.phrase()),
            );
            for row in target_rows(new_targets, drifted_targets) {
                display.println(shown!("{}{}", INDENT, row));
            }
            // Advice about the answer, so on stderr.
            let drift = |sentence: fn(Shown) -> Shown| {
                with_quoted_command(display.global_options(), lit!("dotfiles drift"), sentence)
            };
            let details = (counts.drifted > 0)
                .then(|| drift(|command| shown!("Run {} for details.", command)));
            let deploy = if deploy_stopped {
                ForDeploy::default()
            } else {
                ForDeploy {
                    new: counts.new,
                    drifted: counts.drifted,
                    matches_not_recorded: counts.matches_not_recorded,
                }
            };
            for advice in
                details
                    .into_iter()
                    .chain(deploy_advice(deploy, None, display.global_options()))
            {
                display.print_note(shown!("{}{}", INDENT, advice));
            }
            // Their own line: an orphan is neither drift nor a gap in the check.
            if *orphan_count > 0 {
                display.print_warning(shown!(
                    "{} orphaned target(s): no entry deploys to them now -- {}",
                    orphan_count,
                    drift(|command| shown!("run {} for details", command))
                ));
            }
            if *unjudged_count > 0 {
                display.print_warning(shown!(
                    "{} deployed target(s) not checked for orphans -- see the \
                     warnings above",
                    unjudged_count
                ));
            }
            true
        }

        // The rows above are the answer, so the completion prints no line. A
        // failed one still fails the run: the verdict is read before this handler.
        PackageEvent::Completed {
            result: OperationResult::Success(OperationSuccess::SyncStatusReported { .. }),
            ..
        } => true,

        _ => false,
    }
}

// The repository's lines when a push goes to another branch than the upstream, so
// each count names the branch it is about.
fn print_two_remotes(
    display: &DisplayManager,
    repository: Shown,
    changes: Option<Shown>,
    upstream: &Upstream,
    pulls_from: Option<&RemoteBranch>,
    push: &PushDestination,
) {
    let waiting = match &push.target {
        PushTarget::Other {
            to,
            waiting: Waiting::Counted(count),
            ..
        } => Some((to, *count)),
        _ => None,
    };
    let behind = match upstream {
        Upstream::Tracked { behind, .. } => Some(*behind),
        Upstream::Uncounted(_) | Upstream::Missing(_) => None,
    };
    if changes.is_none() && waiting.is_some() && behind.is_some() {
        display.print_success(repository);
    } else {
        display.print_info(repository);
    }
    let label = |count| plural(count, lit!("commit"), lit!("commits"));
    let named = |of: &RemoteBranch| {
        shown!(
            "'{}' on remote '{}'",
            Name::new(&of.branch),
            Name::new(&of.remote)
        )
    };
    // `sync pull` fetches from the upstream's remote alone, so the line says how old
    // this count can be.
    let push_line = waiting.map(|(to, count)| {
        let standing = match count {
            0 => lit!("up to date").into(),
            _ => shown!("{} {} ahead", count, label(count)),
        };
        shown!(
            "Push to {}: {} as of the last fetch from '{}'",
            named(to),
            standing,
            Name::new(&to.remote)
        )
    });
    // An upstream that is a local branch is on no remote.
    let from = pulls_from.map_or_else(|| lit!("the upstream").into(), named);
    let pull_line = behind.map(|count| match count {
        0 => shown!("Pull from {}: up to date", from),
        _ => shown!("Pull from {}: {} {} behind", from, count, label(count)),
    });
    for line in [Some(changes_or_none(changes)), push_line, pull_line]
        .into_iter()
        .flatten()
    {
        display.println(shown!("{}{}", INDENT, line));
    }
    if let Some(message) = push.uncounted_message() {
        display.print_result(Outcome::Found, crate::received::composed(&message));
    }
    match upstream {
        Upstream::Tracked { .. } => {}
        Upstream::Uncounted(uncounted) => {
            display.print_result(Outcome::Found, crate::received::composed(uncounted));
        }
        Upstream::Missing(missing) => {
            display.print_result(Outcome::Found, crate::received::composed(missing));
        }
    }
}

// Where the branch stands against its upstream, by the upstream's name. An
// upstream that is a local branch is on no remote and has none here.
fn position_line(upstream: Option<&RemoteBranch>, ahead: usize, behind: usize) -> Shown {
    let label = |count| plural(count, lit!("commit"), lit!("commits"));
    let name = upstream.map_or_else(
        || lit!("the upstream").into(),
        |of| shown!("{}/{}", Name::new(&of.remote), Name::new(&of.branch)),
    );
    match (ahead, behind) {
        (0, 0) => shown!("Up to date with {}", name),
        (_, 0) => shown!("{} {} ahead of {}", ahead, label(ahead), name),
        (0, _) => shown!("{} {} behind {}", behind, label(behind), name),
        _ => shown!("{} ahead, {} behind {}", ahead, behind, name),
    }
}

fn changes_or_none(changes: Option<Shown>) -> Shown {
    changes.unwrap_or_else(|| lit!("No uncommitted changes").into())
}

// The changed paths by kind, or `None` when nothing changed. A staged path is
// also counted by its kind, so the staged count follows in parentheses rather
// than as another part of the sum.
fn changes_line(added: usize, modified: usize, deleted: usize, staged: usize) -> Option<Shown> {
    let kinds = [
        (added, lit!("added")),
        (modified, lit!("modified")),
        (deleted, lit!("deleted")),
    ];
    // The first count says what is counted.
    let mut parts = kinds.into_iter().filter(|(count, _)| *count > 0);
    let (count, word) = parts.next()?;
    let files = plural(count, lit!("file"), lit!("files"));
    let first = shown!("{} {} {}", count, files, word);
    let joined = crate::formatters::comma_joined(
        std::iter::once(first).chain(parts.map(|(count, word)| shown!("{} {}", count, word))),
    );
    let staged = match staged {
        0 => Shown::default(),
        _ => shown!(" ({} staged)", staged),
    };
    Some(shown!("{}{}, not yet committed", joined, staged))
}

// What the drift check counted, for the line that sums it up.
#[derive(Debug, Clone, Copy)]
struct DotfileCounts {
    new: usize,
    drifted: usize,
    // Entries whose targets match with no record of a deploy.
    matches_not_recorded: usize,
    // Every entry compared, those counted above included.
    compared: usize,
    // Entries drift does not verify, by design. Not in `compared`.
    unverified: usize,
    // Whether the check left something out: it failed, refused something, or
    // relayed a warning.
    partial: bool,
}

impl DotfileCounts {
    // The check mark may not appear over a partial check. An orphan leaves the
    // line clean, since it is reported on a line of its own. So does an entry that
    // is unverifiable by design, and a target that matches with no record.
    fn outcome(self) -> Outcome {
        if self.new > 0 || self.drifted > 0 || self.partial {
            Outcome::Found
        } else {
            Outcome::Clean
        }
    }

    // What follows the environment's name.
    fn phrase(self) -> Shown {
        let scope = if self.partial {
            lit!(", among what could be checked")
        } else {
            lit!("")
        };
        // A check that failed part way can have listed targets and no total.
        let up_to_date = self
            .compared
            .saturating_sub(self.new + self.drifted + self.matches_not_recorded);
        let matching = match self.matches_not_recorded {
            0 => Shown::default(),
            count => shown!(", {} matching but not recorded", count),
        };
        let unverified = match self.unverified {
            0 => Shown::default(),
            count => shown!(", {} not verifiable", count),
        };
        shown!(
            "{}: {} new, {} drifted, {} up to date{}{}",
            scope,
            self.new,
            self.drifted,
            up_to_date,
            matching,
            unverified
        )
    }
}

// A row for each new target and then each drifted one, which says why in the
// words `dotfiles drift` uses.
fn target_rows(new: &[String], drifted: &[DriftedTarget]) -> Vec<Shown> {
    let labels = [
        (!new.is_empty()).then_some(EntryOutcome::New),
        (!drifted.is_empty()).then_some(EntryOutcome::Drifted),
    ];
    let label_width = labels
        .into_iter()
        .flatten()
        .map(|outcome| width(&outcome.label()))
        .max()
        .unwrap_or_default();
    let label =
        |outcome: EntryOutcome| padded(&outcome.label(), label_width).painted(|s| s.yellow());
    let shortened: Vec<DisplayPath> = drifted.iter().map(|d| shorten_path(&d.target)).collect();
    let target_width = shortened
        .iter()
        .map(|target| width(target).min(COLUMN_CAP))
        .max()
        .unwrap_or_default();

    let new_rows = new
        .iter()
        .map(|target| shown!("{}  {}", label(EntryOutcome::New), shorten_path(target)));
    let drifted_rows = drifted.iter().zip(&shortened).map(|(drifted, target)| {
        shown!(
            "{}  {}  {}",
            label(EntryOutcome::Drifted),
            padded(target, target_width),
            crate::received::drift(drifted.drift_type.as_ref(), drifted.mode)
        )
    });
    new_rows.chain(drifted_rows).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display_manager::Channel;
    use selfie::package::event::{DriftType, OperationContext, OperationInfo, OperationType};
    use std::path::PathBuf;

    fn make_operation_info() -> OperationInfo {
        OperationInfo {
            id: uuid::Uuid::new_v4(),
            operation_type: OperationType::SyncStatus,
            package_name: String::new(),
            environment: "test".to_string(),
            context: OperationContext::default(),
            timestamp: std::time::Instant::now(),
        }
    }

    #[test]
    fn handles_sync_repo_status_clean() {
        let display = DisplayManager::new(false);
        let event = PackageEvent::SyncRepoStatus {
            operation_info: make_operation_info(),
            repo_root: PathBuf::from("/tmp/repo"),
            branch: Some("main".to_string()),
            added_count: 0,
            modified_count: 0,
            deleted_count: 0,
            staged_count: 0,
            upstream: Upstream::Tracked {
                ahead: 0,
                behind: 0,
            },
            push: selfie::git::PushDestination {
                remote: Some("origin".to_string()),
                target: PushTarget::Upstream,
                ignores_refspecs: false,
                unborn: false,
            },
            pulls_from: None,
            private_files: Vec::new(),
            unread_specs: None,
        };

        assert!(handle_status_event(&event, &display, false));
    }

    #[test]
    fn handles_sync_repo_status_with_changes() {
        let display = DisplayManager::new(false);
        let event = PackageEvent::SyncRepoStatus {
            operation_info: make_operation_info(),
            repo_root: PathBuf::from("/tmp/repo"),
            branch: Some("main".to_string()),
            added_count: 0,
            modified_count: 3,
            deleted_count: 0,
            staged_count: 1,
            upstream: Upstream::Tracked {
                ahead: 2,
                behind: 0,
            },
            push: selfie::git::PushDestination {
                remote: Some("origin".to_string()),
                target: PushTarget::Upstream,
                ignores_refspecs: false,
                unborn: false,
            },
            pulls_from: None,
            private_files: Vec::new(),
            unread_specs: None,
        };

        assert!(handle_status_event(&event, &display, false));
    }

    #[test]
    fn the_position_line_names_the_upstream_and_each_side_that_differs() {
        let main = RemoteBranch {
            remote: "origin".to_string(),
            branch: "main".to_string(),
        };
        let lines = [(0, 0), (1, 0), (2, 0), (0, 1), (0, 2), (2, 1)]
            .map(|(ahead, behind)| position_line(Some(&main), ahead, behind).to_string());
        assert_eq!(
            lines,
            [
                "Up to date with origin/main",
                "1 commit ahead of origin/main",
                "2 commits ahead of origin/main",
                "1 commit behind origin/main",
                "2 commits behind origin/main",
                "2 ahead, 1 behind origin/main",
            ]
        );
        // An upstream that is a local branch is on no remote.
        assert_eq!(position_line(None, 0, 0), "Up to date with the upstream");
    }

    // The first count names files, whichever kind comes first, and the staged
    // count is not part of the sum.
    #[test]
    fn the_changes_line_says_what_is_counted() {
        for (counts, line) in [
            ((5, 0, 0, 0), "5 files added, not yet committed"),
            ((0, 0, 1, 0), "1 file deleted, not yet committed"),
            (
                (1, 2, 1, 1),
                "1 file added, 2 modified, 1 deleted (1 staged), not yet committed",
            ),
        ] {
            let (added, modified, deleted, staged) = counts;
            let shown = changes_line(added, modified, deleted, staged).unwrap();
            assert_eq!(shown, line);
        }
        assert!(changes_line(0, 0, 0, 0).is_none());
    }

    fn drift_summary(new: &[&str], drifted: Vec<DriftedTarget>) -> PackageEvent {
        PackageEvent::SyncDriftSummary {
            operation_info: make_operation_info(),
            new_targets: new.iter().map(ToString::to_string).collect(),
            drifted_targets: drifted,
            matches_not_recorded_count: 0,
            total_deployed: 5,
            refused_count: 0,
            warned: 0,
            unverified_count: 0,
            orphan_count: 0,
            unjudged_count: 0,
            drift_outcome: Outcome::Clean,
        }
    }

    fn drifted(target: &str, drift_type: Option<DriftType>) -> DriftedTarget {
        DriftedTarget {
            target: target.to_string(),
            drift_type,
            mode: None,
        }
    }

    // What the handler printed for `event`, without the marks.
    fn printed(event: &PackageEvent) -> Vec<(Channel, String)> {
        let display = DisplayManager::new(false);
        assert!(handle_status_event(event, &display, false));
        display.printed()
    }

    fn out(line: &str) -> (Channel, String) {
        (Channel::Stdout, line.to_string())
    }

    fn err(line: &str) -> (Channel, String) {
        (Channel::Stderr, line.to_string())
    }

    #[test]
    fn everything_up_to_date_is_one_line() {
        assert_eq!(
            printed(&drift_summary(&[], vec![])),
            [
                out(""),
                out("Dotfiles in 'test': 0 new, 0 drifted, 5 up to date")
            ]
        );
    }

    // New targets alone: the advice is to deploy, and it goes to stderr.
    #[test]
    fn new_targets_are_listed_with_the_command_that_deploys_them() {
        assert_eq!(
            printed(&drift_summary(&["/etc/a", "/etc/b"], vec![])),
            [
                out(""),
                out("Dotfiles in 'test': 2 new, 0 drifted, 3 up to date"),
                out("   new  /etc/a"),
                out("   new  /etc/b"),
                err("   Run 'selfie dotfiles deploy' to deploy them."),
            ]
        );
    }

    // Each drifted row says why, in a column of its own.
    #[test]
    fn drifted_targets_say_why() {
        let mode = DriftedTarget {
            mode: Some(selfie::package::event::ModeDifference {
                found: "0644".parse().unwrap(),
                wanted: "0600".parse().unwrap(),
            }),
            ..drifted("/etc/longer", None)
        };
        assert_eq!(
            printed(&drift_summary(
                &[],
                vec![drifted("/etc/a", Some(DriftType::RepoChanged)), mode]
            )),
            [
                out(""),
                out("Dotfiles in 'test': 0 new, 2 drifted, 3 up to date"),
                out("   drifted  /etc/a       repo changed"),
                out("   drifted  /etc/longer  mode is 0644, not 0600"),
                err("   Run 'selfie dotfiles drift' for details."),
                err(
                    "   Run 'selfie dotfiles deploy' to redeploy; it asks before it overwrites a file you \
                     changed."
                ),
            ]
        );
    }

    #[test]
    fn new_and_drifted_targets_line_up_and_name_both_commands() {
        assert_eq!(
            printed(&drift_summary(
                &["/etc/a"],
                vec![drifted("/etc/b", Some(DriftType::NotTracked))]
            )),
            [
                out(""),
                out("Dotfiles in 'test': 1 new, 1 drifted, 3 up to date"),
                out("   new      /etc/a"),
                out("   drifted  /etc/b  not tracked"),
                err("   Run 'selfie dotfiles drift' for details."),
                err(
                    "   Run 'selfie dotfiles deploy' to deploy the new ones and redeploy the drifted ones; \
                     it asks before it overwrites a file you changed."
                ),
            ]
        );
    }

    // Each command the summary names repeats the options the run was given.
    #[test]
    fn the_commands_named_repeat_the_global_options() {
        let options = selfie::parts::GlobalOptions::repeating(&selfie::config::Overrides {
            environment: Some("prod".to_string()),
            ..Default::default()
        })
        .unwrap();
        let display = DisplayManager::new(false).with_global_options(options);
        let mut event = drift_summary(&[], vec![drifted("/etc/b", Some(DriftType::NotTracked))]);
        if let PackageEvent::SyncDriftSummary { orphan_count, .. } = &mut event {
            *orphan_count = 1;
        }

        assert!(handle_status_event(&event, &display, false));

        let printed = display.printed();
        for advice in [
            "   Run `selfie --environment prod dotfiles drift` for details.",
            "   Run `selfie --environment prod dotfiles deploy` to redeploy; it asks before it \
             overwrites a file you changed.",
            "1 orphaned target(s): no entry deploys to them now -- run \
             `selfie --environment prod dotfiles drift` for details",
        ] {
            assert!(printed.contains(&err(advice)), "{advice}\n{printed:?}");
        }
    }

    // A target that matches with no record is counted on a clean line, out of what is
    // up to date, and the note says that deploying leaves the file alone.
    #[test]
    fn a_matching_unrecorded_target_is_counted_on_a_clean_line() {
        let mut event = drift_summary(&[], vec![]);
        if let PackageEvent::SyncDriftSummary {
            matches_not_recorded_count,
            ..
        } = &mut event
        {
            *matches_not_recorded_count = 2;
        }
        assert_eq!(
            printed(&event),
            [
                out(""),
                out(
                    "Dotfiles in 'test': 0 new, 0 drifted, 3 up to date, 2 matching but not \
                     recorded"
                ),
                err(
                    "   'selfie dotfiles deploy' records the ones that match, without changing those files."
                ),
            ]
        );
        let counts = DotfileCounts {
            matches_not_recorded: 2,
            ..CHECKED
        };
        assert_eq!(counts.outcome(), Outcome::Clean);
    }

    const CHECKED: DotfileCounts = DotfileCounts {
        new: 0,
        drifted: 0,
        matches_not_recorded: 0,
        compared: 5,
        unverified: 0,
        partial: false,
    };

    // The check mark is for a whole check that found nothing: each of the other
    // counts takes it away by itself.
    #[test]
    fn only_a_whole_check_that_found_nothing_is_clean() {
        assert_eq!(CHECKED.outcome(), Outcome::Clean);
        for counts in [
            DotfileCounts { new: 1, ..CHECKED },
            DotfileCounts {
                drifted: 1,
                ..CHECKED
            },
            DotfileCounts {
                partial: true,
                ..CHECKED
            },
        ] {
            assert_eq!(counts.outcome(), Outcome::Found, "{counts:?}");
        }
    }

    // A refusal and a relayed warning each make the line say what it covers, and
    // an orphan does not. The refusal is counted ahead of the line.
    #[test]
    fn a_partial_check_names_what_it_covers() {
        const PARTIAL: &str =
            "Dotfiles in 'test', among what could be checked: 0 new, 0 drifted, 5 up to date";
        const WHOLE: &str = "Dotfiles in 'test': 0 new, 0 drifted, 5 up to date";
        for (refused, warnings, outcome, line) in [
            (1, 0, Outcome::Failed, PARTIAL),
            (0, 1, Outcome::Clean, PARTIAL),
            (0, 0, Outcome::Found, WHOLE),
        ] {
            let mut event = drift_summary(&[], vec![]);
            if let PackageEvent::SyncDriftSummary {
                refused_count,
                warned,
                drift_outcome,
                ..
            } = &mut event
            {
                *refused_count = refused;
                *warned = warnings;
                *drift_outcome = outcome;
            }
            let refusal = err("1 refusal(s) left dotfiles unchecked -- see the warnings above");
            let expected: Vec<_> = [out("")]
                .into_iter()
                .chain((refused > 0).then_some(refusal))
                .chain([out(line)])
                .collect();
            assert_eq!(printed(&event), expected);
        }
    }

    // Entries drift could not verify are unverifiable by design, so the line stays
    // clean and names them.
    #[test]
    fn an_unverified_entry_is_counted_on_a_clean_line() {
        let counts = DotfileCounts {
            unverified: 2,
            ..CHECKED
        };
        assert_eq!(counts.outcome(), Outcome::Clean);
        assert_eq!(
            counts.phrase(),
            ": 0 new, 0 drifted, 5 up to date, 2 not verifiable"
        );
    }

    // The header is the shared handler's, shown only under `--verbose`.
    #[test]
    fn leaves_started_to_the_shared_handler() {
        let display = DisplayManager::new(false);
        let started = PackageEvent::Started {
            operation_info: make_operation_info(),
        };
        assert!(!handle_status_event(&started, &display, false));
    }

    #[test]
    fn does_not_handle_unknown_events() {
        let display = DisplayManager::new(false);
        let event = PackageEvent::Warning {
            operation_info: make_operation_info(),
            warning: "test".into(),
        };
        assert!(!handle_status_event(&event, &display, false));
    }
}
