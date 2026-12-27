use selfie::package::{
    event::{InstalledByResultData, OperationFailure, OperationResult, PackageEvent},
    port::PackageError,
    service::PackageService,
};

use crate::formatters::comma_joined;
use crate::received::{InstalledBy, InstalledByFinding};
use crate::terminal_text::{Literal, Paint, Shown, lit, shown};
use crate::{
    commands::presentation,
    config::CliConfig,
    display_manager::DisplayManager,
    event_processor::{EventProcessor, Exit},
    status_style,
};

pub(crate) async fn handle_installed_by(
    service: &impl PackageService,
    package_name: &str,
    config: &CliConfig,
    display: &DisplayManager,
) -> Exit {
    tracing::debug!("Running installed-by command for package: {}", package_name);

    let event_stream = service.installed_by(package_name).await;

    let processor = EventProcessor::new(display.clone());
    let result = processor
        .process_events(event_stream, |event| match event {
            PackageEvent::InstalledByResultCompleted {
                installed_by_result,
                ..
            } => {
                if display.is_verbose() {
                    display_installed_by_result_card(installed_by_result, display);
                } else {
                    display_installed_by_output_only(installed_by_result, display);
                }
                true
            }
            // The summary is left to the shared handler at every outcome: it is
            // the line that names the environment the command ran in.
            PackageEvent::Completed { result, .. } => match result {
                OperationResult::Failure(failure) if failure.is_environment_error() => {
                    display_environment_error(package_name, failure, config, display);
                    true
                }
                _ => false,
            },
            _ => false,
        })
        .await;

    result.exit
}

pub(crate) async fn handle_installed_by_all(
    service: &impl PackageService,
    display: &DisplayManager,
) -> Exit {
    tracing::debug!("Running installed-by command for all packages");

    let event_stream = service.installed_by_all().await;

    let processor = EventProcessor::new(display.clone());
    let result = processor
        .process_events(event_stream, |event| match event {
            PackageEvent::InstalledByResultCompleted {
                installed_by_result,
                ..
            } => {
                display_installed_by_summary_line(installed_by_result, display);
                true
            }
            _ => false,
        })
        .await;

    result.exit
}

fn display_environment_error(
    package_name: &str,
    failure: &OperationFailure,
    config: &CliConfig,
    display: &DisplayManager,
) {
    display.print_note(lit!(""));

    if let OperationFailure::Package(PackageError::EnvironmentNotFound {
        available_environments,
        ..
    }) = failure
    {
        presentation::display_environment_summary(
            package_name,
            config.environment(),
            available_environments,
            display,
            presentation::PackageCommand::InstalledBy,
        );
    } else {
        presentation::display_generic_environment_suggestion(
            package_name,
            config.environment(),
            display,
            presentation::PackageCommand::InstalledBy,
        );
    }
}

fn display_installed_by_output_only(
    installed_by_result: &InstalledByResultData,
    display: &DisplayManager,
) {
    let installed_by = InstalledBy::from(installed_by_result);
    let name = installed_by.package;
    match installed_by.finding {
        InstalledByFinding::Clean { installed_by } => {
            display.print_success(shown!("{} — clean ({})", name, comma_joined(installed_by)));
        }
        InstalledByFinding::Conflicts { unexpected, .. } => {
            display.print_warning(shown!(
                "{} — conflicts detected: unexpected installer(s): {}",
                name,
                comma_joined(unexpected)
            ));
        }
        InstalledByFinding::NotInstalled => {
            display.print_info(shown!("{} — not installed", name));
        }
        InstalledByFinding::NoInstalledByCommand => {
            display.print_info(shown!("{} — no installed-by command defined", name));
        }
        InstalledByFinding::Error(error) => {
            display.print_error(shown!("{} — error: {}", name, error));
        }
    }
}

fn display_installed_by_summary_line(
    installed_by_result: &InstalledByResultData,
    display: &DisplayManager,
) {
    let label = |text: Literal, paint: Paint| Shown::from(text).painted(paint);
    let installed_by = InstalledBy::from(installed_by_result);

    let status = match installed_by.finding {
        InstalledByFinding::Clean { installed_by } => {
            shown!(
                "{} ({})",
                label(lit!("clean"), |s| s.green()),
                comma_joined(installed_by)
            )
        }
        InstalledByFinding::Conflicts { unexpected, .. } => shown!(
            "{} — unexpected: {}",
            label(lit!("CONFLICTS"), |s| s.red().bold()),
            comma_joined(unexpected)
        ),
        InstalledByFinding::NotInstalled => label(lit!("not installed"), |s| s.dim()),
        InstalledByFinding::NoInstalledByCommand => {
            label(lit!("no installed-by command"), |s| s.dim())
        }
        InstalledByFinding::Error(error) => {
            shown!("{}: {}", label(lit!("error"), |s| s.red()), error)
        }
    };

    display.println_after(shown!("  {}: ", installed_by.package), status);
}

fn display_installed_by_result_card(
    installed_by_result: &InstalledByResultData,
    display: &DisplayManager,
) {
    let installed_by = InstalledBy::from(installed_by_result);

    // The status and what the installed-by check found, as fields after the common ones.
    let status: Vec<(Literal, Shown)> = match installed_by.finding {
        InstalledByFinding::Clean { installed_by } => vec![
            (lit!("Status"), status_style::format_installed_by_clean()),
            (lit!("Installed by"), comma_joined(installed_by)),
        ],
        InstalledByFinding::Conflicts {
            installed_by,
            expected,
            unexpected,
        } => vec![
            (
                lit!("Status"),
                status_style::format_installed_by_conflicts(),
            ),
            (lit!("Installed by"), comma_joined(installed_by)),
            (lit!("Expected"), comma_joined(expected)),
            (lit!("Unexpected"), comma_joined(unexpected)),
        ],
        InstalledByFinding::NotInstalled => {
            vec![(lit!("Status"), status_style::format_not_installed(None))]
        }
        InstalledByFinding::NoInstalledByCommand => {
            vec![(
                lit!("Status"),
                status_style::format_no_installed_by_command(),
            )]
        }
        InstalledByFinding::Error(error) => vec![
            (lit!("Status"), status_style::format_status_error()),
            (lit!("Details"), error),
        ],
    };

    display
        .result_card(lit!("Installed By"))
        .field(lit!("Package"), installed_by.package)
        .field(lit!("Environment"), installed_by.environment)
        .command_if(lit!("Command"), installed_by.command)
        .styled_fields(status)
        .print();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display_manager::column;
    use selfie::commands::{BoundedText, RedactedText};
    use selfie::package::event::{CheckFailure, InstalledByError, InstalledByResult};

    // Every view of an installed-by result shows the package's name and installers as names,
    // so an invisible character in one shows as an escape in each, whatever
    // the command found.
    #[test]
    fn each_installed_by_view_shows_names_and_installers_escaped() {
        let failure = CheckFailure::TimedOut(selfie::commands::runner::TimedOut::new(
            "sleep 9",
            std::time::Duration::from_secs(1),
            selfie::commands::runner::TimeLimit::Total,
        ));
        let results = [
            InstalledByResult::Clean {
                installed_by: vec![RedactedText::new("brew\u{200B}")],
            },
            InstalledByResult::Conflicts {
                installed_by: ["brew\u{200B}", "npm"].map(RedactedText::new).to_vec(),
                expected: vec!["npm".to_string()],
            },
            InstalledByResult::NotInstalled,
            InstalledByResult::NoInstalledByCommand,
            InstalledByResult::Error(InstalledByError::PackageNotLoaded),
            InstalledByResult::CouldNotRun(failure),
        ];
        for result in results {
            let names_installers = matches!(
                result,
                InstalledByResult::Clean { .. } | InstalledByResult::Conflicts { .. }
            );
            let data = InstalledByResultData {
                package_name: "p\u{200B}".to_string(),
                environment: "test".to_string(),
                installed_by_command: None,
                result,
            };
            let views: [&dyn Fn(&DisplayManager); 3] = [
                &|display| display_installed_by_output_only(&data, display),
                &|display| display_installed_by_summary_line(&data, display),
                &|display| display_installed_by_result_card(&data, display),
            ];
            for view in views {
                let display = DisplayManager::new(false);
                view(&display);
                let text: String = display
                    .printed()
                    .into_iter()
                    .map(|(_, line)| line + "\n")
                    .collect();

                assert!(text.contains("p\\u{200b}"), "{text:?}");
                if names_installers {
                    assert!(text.contains("brew\\u{200b}"), "{text:?}");
                }
                assert!(!text.contains('\u{200B}'), "{text:?}");
            }
        }
    }

    // A conflict calls what the command printed installers, in the line and in the card.
    #[test]
    fn a_conflict_names_what_it_found_as_installers() {
        let data = InstalledByResultData {
            package_name: "p".to_string(),
            environment: "test".to_string(),
            installed_by_command: None,
            result: InstalledByResult::Conflicts {
                installed_by: ["brew", "npm"].map(RedactedText::new).to_vec(),
                expected: vec!["npm".to_string()],
            },
        };
        let display = DisplayManager::new(false);
        display_installed_by_output_only(&data, &display);
        display_installed_by_result_card(&data, &display);
        let text: String = display
            .printed()
            .into_iter()
            .map(|(_, line)| line + "\n")
            .collect();

        for expected in [
            "unexpected installer(s): brew",
            "Installed By",
            "Installed by",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        assert!(!text.to_lowercase().contains("source"), "{text}");
    }

    // An installed-by check that could not run shows its command as prose in each of the
    // three places an installed-by result is shown.
    #[test]
    fn an_installed_by_check_that_could_not_run_shows_its_command_escaped_in_every_view() {
        // A command holding a carriage return and an escape sequence: as prose
        // both show as escapes, where a tool's output would keep only the text
        // after the return and drop the sequence.
        let failure = CheckFailure::TimedOut(selfie::commands::runner::TimedOut::new(
            "sleep 9 # A\rB\u{1b}[2Jtail",
            std::time::Duration::from_secs(1),
            selfie::commands::runner::TimeLimit::Total,
        ));
        let data = InstalledByResultData {
            package_name: "p".to_string(),
            environment: "test".to_string(),
            installed_by_command: Some("sleep 9".to_string()),
            result: InstalledByResult::CouldNotRun(failure),
        };
        let display = DisplayManager::new(false);
        display_installed_by_output_only(&data, &display);
        display_installed_by_summary_line(&data, &display);
        display_installed_by_result_card(&data, &display);

        let printed = display.printed();
        let shown = printed
            .iter()
            .filter(|(_, line)| line.contains(r"# A\rB\u{1b}[2Jtail"))
            .count();
        assert_eq!(shown, 3, "{printed:?}");
    }

    // An installed-by check that could not run prints, in each of the three places an
    // installed-by result is shown, what a failed installed-by command prints around its own
    // sentence.
    #[test]
    fn an_installed_by_check_that_could_not_run_prints_as_an_installed_by_check_error() {
        let failure = CheckFailure::TimedOut(selfie::commands::runner::TimedOut::new(
            "sleep 9",
            std::time::Duration::from_secs(1),
            selfie::commands::runner::TimeLimit::Total,
        ));
        let row = |result| InstalledByResultData {
            package_name: "p".to_string(),
            environment: "test".to_string(),
            installed_by_command: Some("sleep 9".to_string()),
            result,
        };
        // What each place prints, with `sentence` replaced by one word.
        let printed = |data: &InstalledByResultData, sentence: &str| {
            let display = DisplayManager::new(false);
            display_installed_by_output_only(data, &display);
            display_installed_by_summary_line(data, &display);
            display_installed_by_result_card(data, &display);
            display
                .printed()
                .into_iter()
                .map(|(stream, line)| (stream, line.replace(sentence, "SENTENCE")))
                .collect::<Vec<_>>()
        };
        let failed = InstalledByError::CommandFailed {
            exit_code: Some(3),
            stderr: BoundedText::bound(b"locked"),
        };

        let could_not_run = printed(
            &row(InstalledByResult::CouldNotRun(failure.clone())),
            &failure.to_string(),
        );
        let error = printed(
            &row(InstalledByResult::Error(failed.clone())),
            &failed.to_string(),
        );

        assert_eq!(could_not_run, error);
        assert_eq!(
            could_not_run
                .iter()
                .filter(|(_, line)| line.contains("SENTENCE"))
                .count(),
            3,
            "{could_not_run:?}"
        );
    }

    // An installed-by error's lines after the first continue under its first: in the
    // summary line under `error`, past the package's name, and in the card
    // under the Details value.
    #[test]
    fn an_installed_by_check_error_continues_under_its_text() {
        let data = InstalledByResultData {
            package_name: "pkg".to_string(),
            environment: "test".to_string(),
            installed_by_command: None,
            result: InstalledByResult::Error(InstalledByError::CommandFailed {
                exit_code: None,
                stderr: BoundedText::bound(b"e1\ne2"),
            }),
        };

        let display = DisplayManager::new(false);
        display_installed_by_summary_line(&data, &display);
        let summary = display.written().join("\n");
        assert!(
            summary.starts_with("  pkg: error: Installed-by command failed: e1"),
            "{summary:?}"
        );
        assert_eq!(
            column(&summary, "e2"),
            column(&summary, "error"),
            "{summary:?}"
        );

        let display = DisplayManager::new(false);
        display_installed_by_result_card(&data, &display);
        let details = display
            .written()
            .into_iter()
            .find(|line| line.contains("Details"))
            .expect("the card has details");
        assert_eq!(
            column(&details, "e2"),
            column(&details, "Installed-by command"),
            "{details:?}"
        );
    }
}
