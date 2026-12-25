//! Handler for `selfie sync status`.

use crate::terminal_text::{DisplayPath, Name, Shown, lit, shown};
use tokio_util::sync::CancellationToken;

use selfie::{
    git::{PushDestination, PushTarget, RemoteBranch, Upstream, Waiting},
    package::{
        PrivateBecause,
        event::{OperationResult, OperationSuccess, Outcome, PackageEvent},
    },
    sync_service::SyncService,
};

use crate::{
    commands::common::create_sync_service,
    config::CliConfig,
    display_manager::{DisplayManager, INDENT, shorten_path},
    event_processor::{EventProcessor, Exit},
    formatters::plural,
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
    let result = processor
        .process_events(event_stream, move |event| {
            handle_status_event(event, &display_for_handler)
        })
        .await;

    result.exit
}

fn handle_status_event(event: &PackageEvent, display: &DisplayManager) -> bool {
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
                    for line in tracked_lines(changes, *ahead, *behind) {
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
            drifted_targets,
            total_deployed,
            refused_count,
            warned,
            unverified_count: unverified,
            orphan_count,
            unjudged_count,
            drift_outcome,
            ..
        } => {
            display.println(lit!(""));
            // Something drift could not check is neither drifted nor clean, and
            // saying "no drift" for it answers a question nobody asked. The
            // count is reported first because it bounds what the rest of the
            // line is worth: the deployed total covers only what was examined.
            // It counts specs that could not be loaded, packages and unlistable
            // directories alike, so the line names none of them.
            if *refused_count > 0 {
                display.print_warning(shown!(
                    "{} refusal(s) left dotfiles unchecked -- see the warnings above",
                    refused_count
                ));
            }
            // The drift line is part of this command's answer, so it is on
            // stdout, marked by what it found.
            if drifted_targets.is_empty() {
                let (line, clean) =
                    no_drift_line(*total_deployed, *drift_outcome, *warned, *unverified);
                let outcome = if clean {
                    Outcome::Clean
                } else {
                    Outcome::Found
                };
                // Drift depends on the environment, so the line names it.
                display.print_result(
                    outcome,
                    shown!(
                        "{} in environment '{}'",
                        line,
                        crate::received::Operation::from(operation_info).environment
                    ),
                );
            } else {
                let count = drifted_targets.len();
                display.print_result(
                    Outcome::Found,
                    shown!(
                        "Dotfile drift in environment '{}': {} drifted out of {}",
                        crate::received::Operation::from(operation_info).environment,
                        count,
                        deployed_phrase(*total_deployed, *unverified)
                    ),
                );
                // Show drifted file paths (shortened)
                for target in drifted_targets {
                    let short = Shown::from(shorten_path(target)).painted(|s| s.yellow());
                    display.println(shown!("{}{}", INDENT, short));
                }
                display.print_suggestion(lit!(
                    "Run 'selfie apply' to redeploy or 'selfie dotfiles drift' for details"
                ));
            }
            // Their own line: an orphan is neither drift nor a gap in the check.
            if *orphan_count > 0 {
                display.print_warning(shown!(
                    "{} orphaned target(s): no entry deploys to them now -- run \
                     'selfie dotfiles drift' for details",
                    orphan_count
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

// The lines under a repository whose branch was compared with its upstream.
fn tracked_lines(changes: Option<Shown>, ahead: usize, behind: usize) -> Vec<Shown> {
    let label = |count| plural(count, lit!("commit"), lit!("commits"));
    let position = match (ahead, behind) {
        (0, 0) if changes.is_none() => {
            lit!("No uncommitted changes, up to date with remote").into()
        }
        (0, 0) => lit!("Up to date with remote").into(),
        (_, 0) => shown!("{} {} ahead of remote", ahead, label(ahead)),
        (0, _) => shown!("{} {} behind remote", behind, label(behind)),
        _ => shown!("{} ahead, {} behind remote", ahead, behind),
    };
    changes.into_iter().chain([position]).collect()
}

fn changes_or_none(changes: Option<Shown>) -> Shown {
    changes.unwrap_or_else(|| lit!("No uncommitted changes").into())
}

// The changed paths by kind, or `None` when nothing changed. A staged path is
// also counted by its kind, so the staged count follows in parentheses rather
// than as another part of the sum. Split out for the reason `no_drift_line` is.
fn changes_line(added: usize, modified: usize, deleted: usize, staged: usize) -> Option<Shown> {
    if added + modified + deleted == 0 {
        return None;
    }
    let parts = [
        (added, lit!("added")),
        (modified, lit!("modified")),
        (deleted, lit!("deleted")),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, word)| shown!("{} {}", count, word));
    let joined = crate::formatters::comma_joined(parts);
    Some(if staged > 0 {
        shown!("{} ({} staged)", joined, staged)
    } else {
        joined
    })
}

// The wording and the level for a run that found no drift.
//
// The check mark may not appear over a run that skipped something: a failed
// check, such as one that refused a spec it could not load, or another relayed
// warning keeps the line a warning that names what it covers. An orphan leaves
// the line clean, since it is reported on a line of its own, and so does an
// unverifiable secret-bearing entry, which is unverifiable by design.
//
// Split out so a test can see it: `DisplayManager` writes through a
// `MultiProgress`, which a test cannot capture.
fn no_drift_line(
    total_deployed: usize,
    drift_outcome: Outcome,
    warned: usize,
    unverified: usize,
) -> (Shown, bool) {
    let deployed = deployed_phrase(total_deployed, unverified);
    if drift_outcome == Outcome::Failed || warned > 0 {
        (
            shown!("No drift among what could be checked ({})", deployed),
            false,
        )
    } else {
        (shown!("No dotfile drift ({})", deployed), true)
    }
}

// The deployed total, and beside it the entries drift could not verify, which
// the total leaves out.
fn deployed_phrase(total_deployed: usize, unverified: usize) -> Shown {
    if unverified > 0 {
        shown!("{} deployed, {} not verifiable", total_deployed, unverified)
    } else {
        shown!("{} deployed", total_deployed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use selfie::package::event::{OperationContext, OperationInfo, OperationType};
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

        assert!(handle_status_event(&event, &display));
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

        assert!(handle_status_event(&event, &display));
    }

    #[test]
    fn the_position_line_names_each_side_that_differs() {
        let lines = [(0, 0), (1, 0), (2, 0), (0, 1), (0, 2), (2, 1)].map(|(ahead, behind)| {
            let lines = super::tracked_lines(None, ahead, behind);
            assert_eq!(lines.len(), 1);
            lines[0].to_string()
        });
        assert_eq!(
            lines,
            [
                "No uncommitted changes, up to date with remote",
                "1 commit ahead of remote",
                "2 commits ahead of remote",
                "1 commit behind remote",
                "2 commits behind remote",
                "2 ahead, 1 behind remote",
            ]
        );
        let changed = super::tracked_lines(super::changes_line(1, 0, 0, 0), 0, 0);
        assert_eq!(changed, ["1 added", "Up to date with remote"]);
    }

    // One deleted file is one change, and nothing is staged.
    #[test]
    fn one_deleted_file_is_one_change() {
        let line = super::changes_line(0, 0, 1, 0).unwrap();
        assert_eq!(line.to_string(), "1 deleted");
    }

    // The staged count is part of the line but not of the sum of kinds.
    #[test]
    fn the_staged_count_follows_the_kinds() {
        let line = super::changes_line(1, 2, 1, 1).unwrap();
        assert_eq!(
            line.to_string(),
            "1 added, 2 modified, 1 deleted (1 staged)"
        );
    }

    #[test]
    fn no_changed_path_is_no_line() {
        assert!(super::changes_line(0, 0, 0, 0).is_none());
    }

    // Copilot flagged the shipped version of this: a green check beside a
    // warning saying packages were skipped is the contradiction this branch
    // removes from `dotfiles drift`, reproduced one command over.
    #[test]
    fn a_run_that_skipped_nothing_may_report_success() {
        let (line, clean) = super::no_drift_line(5, Outcome::Clean, 0, 0);
        assert!(clean, "nothing was skipped, so the check mark is earned");
        assert!(line.contains("No dotfile drift"), "got: {line}");
    }

    #[test]
    fn a_run_that_skipped_a_package_may_not_report_success() {
        let (line, clean) = super::no_drift_line(5, Outcome::Failed, 0, 0);
        assert!(!clean, "a skipped package must not be reported as clean");
        assert!(
            line.contains("could be checked"),
            "the line must name what it covers: {line}"
        );
    }

    // A warning alone, with zero refusals, has to move the gate by itself -- a case
    // that also set a refusal would pass even if `warned` were never read.
    #[test]
    fn a_relayed_warning_alone_may_not_report_success() {
        let (line, clean) = super::no_drift_line(5, Outcome::Clean, 1, 0);
        assert!(!clean, "a relayed warning must not be reported as clean");
        assert!(
            !line.contains("No dotfile drift"),
            "the line must not claim no drift: {line}"
        );
    }

    // Orphans alone: the check was complete, so the line keeps its check mark,
    // and the orphans get a line of their own rather than a claim that the check
    // covered less than it did.
    #[test]
    fn an_orphan_alone_leaves_the_line_clean() {
        let (line, clean) = super::no_drift_line(5, Outcome::Found, 0, 0);
        assert!(clean, "an orphan must not read as a partial check");
        assert_eq!(line, "No dotfile drift (5 deployed)");
    }

    // Entries drift could not verify, and nothing else: a machine whose dotfiles
    // all come from providers. They are unverifiable by design, so the line stays
    // clean and names them.
    #[test]
    fn an_unverified_entry_is_counted_on_a_clean_line() {
        let (line, clean) = super::no_drift_line(1, Outcome::Clean, 0, 2);
        assert!(
            clean,
            "an unverified entry must not keep the line off the check mark"
        );
        assert_eq!(line, "No dotfile drift (1 deployed, 2 not verifiable)");
    }

    #[test]
    fn handles_drift_summary_no_drift() {
        let display = DisplayManager::new(false);
        let event = PackageEvent::SyncDriftSummary {
            operation_info: make_operation_info(),
            drifted_targets: vec![],
            total_deployed: 5,
            refused_count: 0,
            warned: 0,
            unverified_count: 0,
            orphan_count: 0,
            unjudged_count: 0,
            drift_outcome: Outcome::Clean,
        };

        assert!(handle_status_event(&event, &display));
    }

    #[test]
    fn handles_drift_summary_with_drift() {
        let display = DisplayManager::new(false);
        let event = PackageEvent::SyncDriftSummary {
            operation_info: make_operation_info(),
            drifted_targets: vec!["~/.config/starship.toml".to_string()],
            total_deployed: 5,
            refused_count: 0,
            warned: 0,
            unverified_count: 0,
            orphan_count: 0,
            unjudged_count: 0,
            drift_outcome: Outcome::Clean,
        };

        assert!(handle_status_event(&event, &display));
    }

    #[test]
    fn handles_drift_summary_with_an_unloaded_spec() {
        // A spec drift could not load reaches status as one refusal, and the line
        // under it must not read as clean.
        let display = DisplayManager::new(false);
        let event = PackageEvent::SyncDriftSummary {
            operation_info: make_operation_info(),
            drifted_targets: vec![],
            total_deployed: 5,
            refused_count: 1,
            warned: 0,
            unverified_count: 0,
            orphan_count: 0,
            unjudged_count: 0,
            drift_outcome: Outcome::Failed,
        };

        // What it renders is asserted against the binary's own output, since
        // `DisplayManager` cannot be captured: see
        // `sync_status_does_not_report_success_over_a_spec_it_could_not_load`.
        assert!(handle_status_event(&event, &display));
    }

    // The header is the shared handler's, shown only under `--verbose`.
    #[test]
    fn leaves_started_to_the_shared_handler() {
        let display = DisplayManager::new(false);
        let started = PackageEvent::Started {
            operation_info: make_operation_info(),
        };
        assert!(!handle_status_event(&started, &display));
    }

    #[test]
    fn does_not_handle_unknown_events() {
        let display = DisplayManager::new(false);
        let event = PackageEvent::Warning {
            operation_info: make_operation_info(),
            message: "test".to_string(),
        };
        assert!(!handle_status_event(&event, &display));
    }
}
