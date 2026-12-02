use selfie::package::{
    event::{CheckResult, CheckResultData, OperationFailure, OperationResult, PackageEvent},
    port::PackageError,
    service::PackageService,
};

use crate::received::{Check, CheckAnswer};
use crate::terminal_text::{Literal, Shown, lit, shown};
use crate::{
    commands::presentation,
    config::CliConfig,
    display_manager::DisplayManager,
    event_processor::{EventProcessor, Exit},
    status_style,
};

pub(crate) async fn handle_check(
    service: &impl PackageService,
    package_name: &str,
    config: &CliConfig,
    display: &DisplayManager,
) -> Exit {
    tracing::debug!("Running check command for package: {}", package_name);

    let event_stream = service.check(package_name).await;

    let verbose = display.is_verbose();

    let processor = EventProcessor::new(display.clone());
    let result = processor
        .process_events(event_stream, |event| match event {
            // No check command means no answer: the failure that follows
            // explains it on stderr, and a card on stdout would offer an answer.
            PackageEvent::CheckResultCompleted { check_result, .. }
                if matches!(check_result.result, CheckResult::NoCheckCommand) =>
            {
                true
            }
            PackageEvent::CheckResultCompleted { check_result, .. } => {
                if verbose {
                    display_check_result_card(check_result, config, display);
                } else {
                    display_check_output_only(check_result, display);
                }
                true
            }
            // The summary is the result every run prints, so a success is left to
            // the shared handler.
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

/// Display environment error with helpful suggestions from the typed failure data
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
            config,
            display,
            presentation::PackageCommand::Check,
        );
    } else if let OperationFailure::Package(PackageError::NoCheckCommand {
        environment,
        other_envs_with_check,
        ..
    }) = failure
    {
        // The environment is there; only its check command is missing, so the
        // environment advice below would be false.
        presentation::display_missing_command(
            display,
            presentation::PackageCommand::Check,
            package_name,
            environment,
            other_envs_with_check,
        );
    } else {
        presentation::display_generic_environment_suggestion(
            package_name,
            config.environment(),
            config,
            display,
            presentation::PackageCommand::Check,
        );
    }
}

fn display_check_output_only(check_result: &CheckResultData, display: &DisplayManager) {
    match Check::from(check_result).answer {
        CheckAnswer::Installed { output } => {
            if let Some(output) = output {
                display.print_info(shown!("Check output: {}", output));
            }
        }
        // Not installed: the check's own output explains the answer, so it
        // is a warning, on stderr, beside the result line on stdout.
        CheckAnswer::NotInstalled { output, .. } => match output {
            Some(output) => display.print_warning(shown!("Check failed: {}", output)),
            None => display.print_warning(lit!("Check failed with no output")),
        },
        // For other cases, don't show additional output in non-verbose mode
        CheckAnswer::None => {}
    }
}

fn display_check_result_card(
    check_result: &CheckResultData,
    config: &CliConfig,
    display: &DisplayManager,
) {
    let use_colors = config.use_colors();
    let check = Check::from(check_result);

    // The status and what the check printed, as fields after the common ones.
    let status: Vec<(Literal, Shown)> = match check.answer {
        CheckAnswer::Installed { output } => {
            let mut fields = vec![(lit!("Status"), status_style::format_installed(use_colors))];
            if let Some(output) = output {
                fields.push((lit!("Output"), output.into()));
            }
            fields
        }
        CheckAnswer::NotInstalled { output, exit_code } => {
            let mut fields = vec![(
                lit!("Status"),
                status_style::format_not_installed(exit_code, use_colors),
            )];
            // A shell diagnosis already names its code in the status.
            if let Some(output) = output {
                fields.push((lit!("Details"), output.into()));
            } else if let Some(code) = exit_code
                && selfie::package::event::ShellDiagnosis::of_exit_code(exit_code).is_none()
            {
                fields.push((lit!("Details"), shown!("Exit code {}", code)));
            }
            fields
        }
        // No answer, so no card: the failure that follows says why on stderr.
        CheckAnswer::None => return,
    };

    display
        .result_card(lit!("Check Results"))
        .field(lit!("Package"), check.package)
        .field(lit!("Environment"), check.environment)
        .command_if(lit!("Command"), check.command)
        .styled_fields(status)
        .print();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display_manager::{Channel, column};
    use selfie::commands::BoundedText;

    // What a check printed continues under its first line in the card, past
    // its key, whether the check passed or failed.
    #[test]
    fn a_check_output_continues_under_its_first_line() {
        let config = CliConfig::wrap_for_test(test_common::test_config_with_dir(
            std::path::Path::new("/packages"),
        ));
        let results = [
            (
                CheckResult::Success {
                    stdout: BoundedText::bound(b"o1\no2\n"),
                    stderr: BoundedText::bound(b""),
                },
                "Output",
            ),
            (
                CheckResult::Failed {
                    stdout: BoundedText::bound(b""),
                    stderr: BoundedText::bound(b"o1\no2\n"),
                    exit_code: Some(1),
                },
                "Details",
            ),
        ];
        for (result, key) in results {
            let check = CheckResultData {
                package_name: "pkg".to_string(),
                environment: "test".to_string(),
                check_command: None,
                result,
            };
            let display = DisplayManager::new(false);

            display_check_result_card(&check, &config, &display);

            let line = display
                .written()
                .into_iter()
                .find(|line| line.contains(key))
                .expect("the card shows the output");
            assert!(line.starts_with(&format!("   {key}: o1")), "{line:?}");
            assert_eq!(column(&line, "o2"), column(&line, "o1"), "{line:?}");
        }
    }

    // A block-scalar check command's final line break shows no empty line in
    // the card: Status follows the command's last line.
    #[test]
    fn a_block_scalar_check_command_shows_no_empty_line() {
        let config = CliConfig::wrap_for_test(test_common::test_config_with_dir(
            std::path::Path::new("/packages"),
        ));
        let check = CheckResultData {
            package_name: "pkg".to_string(),
            environment: "test".to_string(),
            check_command: Some("true\n".to_string()),
            result: CheckResult::Success {
                stdout: BoundedText::bound(b""),
                stderr: BoundedText::bound(b""),
            },
        };
        let display = DisplayManager::new(false);

        display_check_result_card(&check, &config, &display);

        let written = display.written().join("\n");
        let lines: Vec<&str> = written.lines().collect();
        let command = lines
            .iter()
            .position(|line| line.contains("Command: true"))
            .unwrap_or_else(|| panic!("{written}"));
        assert!(lines[command + 1].contains("Status"), "{written}");
    }

    // A check command ending in a carriage return that ends no line runs with
    // it, so the card shows it escaped.
    #[test]
    fn a_check_command_keeps_a_final_carriage_return() {
        let config = CliConfig::wrap_for_test(test_common::test_config_with_dir(
            std::path::Path::new("/packages"),
        ));
        let check = CheckResultData {
            package_name: "pkg".to_string(),
            environment: "test".to_string(),
            check_command: Some("true\r".to_string()),
            result: CheckResult::Failed {
                stdout: BoundedText::bound(b""),
                stderr: BoundedText::bound(b""),
                exit_code: Some(127),
            },
        };
        let display = DisplayManager::new(false);

        display_check_result_card(&check, &config, &display);

        let written = display.written().join("\n");
        assert!(written.contains(r"Command: true\r"), "{written}");
    }

    // A failed check whose stderr is only blank space shows in its card what it
    // printed on stdout instead, and with neither, its exit code; never an empty
    // Details.
    #[test]
    fn a_failed_check_with_blank_stderr_falls_back() {
        let config = CliConfig::wrap_for_test(test_common::test_config_with_dir(
            std::path::Path::new("/packages"),
        ));
        let details = |stdout: &str| {
            let check = CheckResultData {
                package_name: "pkg".to_string(),
                environment: "test".to_string(),
                check_command: None,
                result: CheckResult::Failed {
                    stdout: BoundedText::bound(stdout.as_bytes()),
                    stderr: BoundedText::bound(b" \n\n"),
                    exit_code: Some(3),
                },
            };
            let display = DisplayManager::new(false);
            display_check_result_card(&check, &config, &display);
            display
                .written()
                .into_iter()
                .find(|line| line.contains("Details"))
                .expect("the card has details")
        };

        assert_eq!(details("from stdout\n"), "   Details: from stdout");
        assert_eq!(details("\n"), "   Details: Exit code 3");
    }

    // A silent check the shell could not run names its code once, in the
    // status, and adds no Details repeating it.
    #[test]
    fn a_silent_check_with_a_shell_diagnosis_names_its_code_once() {
        let config = CliConfig::wrap_for_test(test_common::test_config_with_dir(
            std::path::Path::new("/packages"),
        ));
        let check = CheckResultData {
            package_name: "pkg".to_string(),
            environment: "test".to_string(),
            check_command: None,
            result: CheckResult::Failed {
                stdout: BoundedText::bound(b""),
                stderr: BoundedText::bound(b""),
                exit_code: Some(127),
            },
        };
        let display = DisplayManager::new(false);

        display_check_result_card(&check, &config, &display);

        let written = display.written().join("\n");
        assert_eq!(written.matches("127").count(), 1, "{written}");
        assert!(
            written.contains("Not installed (command not found, exit code 127)"),
            "{written}"
        );
        assert!(!written.contains("Details"), "{written}");
    }

    // Without the card, a failed check whose stderr is only blank space warns
    // with what it printed on stdout instead, and with neither, says it printed
    // nothing; never an empty warning.
    #[test]
    fn a_failed_check_with_blank_stderr_warns_with_what_it_printed() {
        let warning = |stdout: &str| {
            let check = CheckResultData {
                package_name: "pkg".to_string(),
                environment: "test".to_string(),
                check_command: None,
                result: CheckResult::Failed {
                    stdout: BoundedText::bound(stdout.as_bytes()),
                    stderr: BoundedText::bound(b" \n\n"),
                    exit_code: Some(3),
                },
            };
            let display = DisplayManager::new(false);
            display_check_output_only(&check, &display);
            display.printed()
        };

        assert_eq!(
            warning("from stdout\n"),
            [(Channel::Stderr, "Check failed: from stdout".to_string())]
        );
        assert_eq!(
            warning("\n"),
            [(Channel::Stderr, "Check failed with no output".to_string())]
        );
    }
}
