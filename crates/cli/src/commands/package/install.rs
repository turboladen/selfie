use crate::terminal_text::{Name, lit, shown};
use selfie::{
    install_deploy::{InstallDeployService, InstallThenDeploy},
    package::{
        event::{EventStream, OperationFailure, OperationResult, PackageEvent},
        port::PackageError,
        service::{InstallOptions, PackageService},
    },
};
use tracing::info;

use crate::{
    commands::{dotfiles::deploy::InteractiveConflictResolver, presentation},
    config::CliConfig,
    display_manager::DisplayManager,
    event_processor::{EventProcessor, Exit, PackageUnderway, PrivateDiffs},
};

/// What `package install` was asked to install.
pub(crate) enum Install<'a> {
    /// One named package.
    One {
        name: &'a str,
        options: InstallOptions,
    },
    /// Every package that is not installed, or with `dry_run` what that would do.
    All { dry_run: bool },
}

/// Install packages.
pub(crate) async fn handle_install(
    service: &impl PackageService,
    what: Install<'_>,
    config: &CliConfig,
    display: &DisplayManager,
) -> Exit {
    let (name, stream) = match what {
        Install::One { name, options } => {
            info!("Installing package: {}", name);
            (Some(name), service.install(name, options).await)
        }
        Install::All { dry_run } => {
            info!("Installing every package not installed, dry run: {dry_run}");
            (None, service.install_all(dry_run).await)
        }
    };
    let processor = EventProcessor::new(display.clone());
    let (exit, notes) = show_install(processor, stream, name, config, display).await;
    recap(&notes, display);
    exit
}

/// Install packages, then deploy the dotfiles of those that ended installed.
///
/// The exit is the worse of the two.
pub(crate) async fn handle_install_and_deploy(
    service: &impl InstallDeployService,
    what: Install<'_>,
    config: &CliConfig,
    display: &DisplayManager,
) -> Exit {
    let (name, InstallThenDeploy { install, deploy }) = match what {
        Install::One { name, options } => {
            info!("Installing package and deploying dotfiles: {}", name);
            (Some(name), service.install(name, options).await)
        }
        Install::All { dry_run } => {
            info!("Installing every package and deploying dotfiles, dry run: {dry_run}");
            (None, service.install_all(dry_run).await)
        }
    };
    let processor = EventProcessor::new(display.clone());
    let (installed, notes) = show_install(processor, install, name, config, display).await;

    let private_diffs = PrivateDiffs::HiddenByInstall(PackageUnderway::default());
    let (resolver, unasked) = InteractiveConflictResolver::new(display, private_diffs.clone());
    let Some(events) = deploy.start(Some(resolver)) else {
        recap(&notes, display);
        return installed;
    };
    let deployed = EventProcessor::new(display.clone())
        .with_private_diffs(private_diffs)
        // The prompt already showed a conflict the resolver declined.
        .process_events(
            events,
            |event| matches!(event, PackageEvent::DotfileConflict { declined, .. } if *declined),
        )
        .await;
    if let Ok(unasked) = unasked.lock() {
        unasked.report_after_install(display);
    }
    // Last of all, since the deploy's rows and prompts would scroll it away.
    recap(&notes, display);
    installed.max(deployed.exit)
}

/// A package's name and its post-install note.
type Note = (String, String);

/// Print each of `notes` again, for the end of a run.
fn recap(notes: &[Note], display: &DisplayManager) {
    for (package_name, note) in notes {
        display.println(lit!(""));
        display.print_info(shown!(
            "📋 {}: {}",
            Name::new(package_name),
            crate::sentence::message(note)
        ));
    }
}

/// Show an install as it runs: of the package `name`, or of every package.
///
/// Returns the notes to [`recap`] when the run ends, none for one package.
async fn show_install(
    processor: EventProcessor,
    stream: EventStream,
    name: Option<&str>,
    config: &CliConfig,
    display: &DisplayManager,
) -> (Exit, Vec<Note>) {
    let mut notes = Vec::new();
    let result = processor
        .process_events(stream, |event| match event {
            PackageEvent::PostInstallNote {
                package_name, note, ..
            } => {
                notes.push((package_name.clone(), note.clone()));
                false
            }
            PackageEvent::Completed { result, .. } => {
                // An environment error says how to fix the spec.
                let (Some(name), OperationResult::Failure(failure)) = (name, result) else {
                    return false;
                };
                if !failure.is_environment_error() {
                    return false;
                }
                display_environment_error(name, failure, config, display);
                true
            }
            _ => false,
        })
        .await;

    // Each note printed when its package installed, and the installs after it
    // may have scrolled it away. A run over one package shows few enough lines
    // to need no second copy.
    if name.is_some() {
        notes.clear();
    }
    (result.exit, notes)
}

/// Display environment error with helpful suggestions from the typed failure data
///
/// The failure names the package it is about, which may be a dependency or a
/// recommend of `package_name`, the package the user asked for.
fn display_environment_error(
    package_name: &str,
    failure: &OperationFailure,
    config: &CliConfig,
    display: &DisplayManager,
) {
    display.print_note(lit!(""));

    match failure {
        OperationFailure::Package(PackageError::EnvironmentNotFound {
            package_name: failing,
            available_environments,
            required_by,
            ..
        }) => {
            presentation::display_environment_summary(
                failing,
                config.environment(),
                available_environments,
                display,
                presentation::PackageCommand::Install,
            );
            display_required_by(display, required_by.as_deref());
        }
        OperationFailure::Package(PackageError::NoInstallCommand {
            package_name: failing,
            environment,
            other_envs_with_install,
            required_by,
            ..
        }) => {
            presentation::display_missing_command(
                display,
                presentation::PackageCommand::Install,
                failing,
                environment,
                other_envs_with_install,
            );
            display_required_by(display, required_by.as_deref());
        }
        _ => {
            presentation::display_generic_environment_suggestion(
                package_name,
                config.environment(),
                display,
                presentation::PackageCommand::Install,
            );
        }
    }
}

/// Say which package needs the one the failure is about, when it is a dependency
/// or a recommend.
fn display_required_by(display: &DisplayManager, required_by: Option<&str>) {
    if let Some(required_by) = required_by {
        display.print_note(shown!(
            "{}'{}' requires it.",
            crate::display_manager::INDENT,
            crate::terminal_text::Shown::from(Name::new(required_by))
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_display() -> DisplayManager {
        DisplayManager::new(false)
    }

    #[tokio::test]
    async fn test_handle_install_basic() {
        let temp_dir = tempfile::tempdir().unwrap();
        let config = CliConfig::wrap_for_test(test_common::test_config_with_dir(temp_dir.path()));
        let service = test_common::create_test_service(&temp_dir);
        let display = create_display();

        // This will fail without proper setup, but tests that the function can be called
        let _result = handle_install(
            &service,
            Install::One {
                name: "test-package",
                options: InstallOptions::default(),
            },
            &config,
            &display,
        )
        .await;
    }

    // The exit is the worse of the two operations', a cancel being worst, and that of
    // the install when no deploy starts.
    #[tokio::test]
    async fn an_install_and_its_deploy_exit_with_the_worse_of_the_two() {
        use selfie::{
            install_deploy::{DeployStep, MockInstallDeployService},
            package::event::Cancellation,
        };

        let info = || test_common::create_test_operation_info("package_install", "app", "test");
        let completed = |result| PackageEvent::Completed {
            operation_info: info(),
            result,
        };
        let clean = || completed(OperationResult::Success(test_common::plain_success()));
        let failed = || {
            completed(OperationResult::Failure(test_common::worded_failure(
                "broke",
            )))
        };
        let canceled = || PackageEvent::Canceled {
            operation_info: info(),
            reason: Cancellation::Deploy,
        };
        let stream = |event| -> EventStream { Box::pin(futures::stream::iter([event])) };
        let config = CliConfig::wrap_for_test(test_common::test_config());

        for (install, deploy, expected) in [
            (clean(), Some(clean()), Exit::Clean),
            (clean(), Some(failed()), Exit::Failed),
            (failed(), Some(clean()), Exit::Failed),
            (clean(), Some(canceled()), Exit::Canceled),
            (failed(), Some(canceled()), Exit::Canceled),
            (failed(), None, Exit::Failed),
            (canceled(), None, Exit::Canceled),
        ] {
            let what = format!("{install:?} then {deploy:?}");
            let mut service = MockInstallDeployService::new();
            service.expect_install().return_once(move |_, _| {
                Box::pin(async move {
                    InstallThenDeploy {
                        install: stream(install),
                        deploy: DeployStep::new(move |_| deploy.map(stream)),
                    }
                })
            });

            let exit = handle_install_and_deploy(
                &service,
                Install::One {
                    name: "app",
                    options: InstallOptions::default(),
                },
                &config,
                &create_display(),
            )
            .await;

            assert_eq!(exit, expected, "{what}");
        }
    }

    // The notes of an `--all` run are still printed again when no deploy starts.
    #[tokio::test]
    async fn the_notes_are_repeated_when_no_deploy_starts() {
        use selfie::install_deploy::{DeployStep, MockInstallDeployService};

        let operation_info =
            || test_common::create_test_operation_info("package_install", "", "test");
        let events = [
            PackageEvent::PostInstallNote {
                operation_info: operation_info(),
                package_name: "app".to_string(),
                note: "Restart the shell".into(),
            },
            PackageEvent::Completed {
                operation_info: operation_info(),
                result: OperationResult::Success(test_common::plain_success()),
            },
        ];
        let mut service = MockInstallDeployService::new();
        service.expect_install_all().return_once(move |_| {
            Box::pin(async move {
                InstallThenDeploy {
                    install: Box::pin(futures::stream::iter(events)),
                    deploy: DeployStep::new(|_| None),
                }
            })
        });
        let config = CliConfig::wrap_for_test(test_common::test_config());
        let display = create_display();

        let what = Install::All { dry_run: false };
        let exit = handle_install_and_deploy(&service, what, &config, &display).await;

        assert_eq!(exit, Exit::Clean);
        let printed = display.printed();
        let last = &printed.last().expect("the run must print").1;
        assert!(last.contains("app: Restart the shell"), "{printed:?}");
    }

    #[test]
    fn test_installation_display() {
        let display = create_display();

        // Test that DisplayManager output methods don't panic
        display.print_progress(crate::terminal_text::lit!("test progress"));
        display.println(lit!("test output line"));
        display.print_info(crate::terminal_text::lit!("test info"));
        display.print_success(crate::terminal_text::lit!("test success"));
        display.print_error(crate::terminal_text::lit!("test error"));

        // Test that clone shares state
        let display2 = display.clone();
        display2.print_progress(crate::terminal_text::lit!("cloned display output"));
    }
}
