use crate::terminal_text::{Name, lit, shown};
use selfie::{
    install_deploy::InstallDeployService,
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
    event_processor::{EventProcessor, Exit, PackageUnderway, PrivateDiffs, print_not_deployed},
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
    show_install(processor, stream, name, config, display).await
}

/// Install packages, then deploy the dotfiles of those that ended installed.
pub(crate) async fn handle_install_and_deploy(
    service: &impl InstallDeployService,
    what: Install<'_>,
    config: &CliConfig,
    display: &DisplayManager,
) -> Exit {
    let private_diffs = PrivateDiffs::HiddenByInstall(PackageUnderway::default());
    let (resolver, unasked) = InteractiveConflictResolver::new(display, private_diffs.clone());
    let (name, stream) = match what {
        Install::One { name, options } => {
            info!("Installing package and deploying dotfiles: {}", name);
            let stream = service.install(name, options, Some(resolver)).await;
            (Some(name), stream)
        }
        Install::All { dry_run } => {
            info!("Installing every package and deploying dotfiles, dry run: {dry_run}");
            (None, service.install_all(dry_run, Some(resolver)).await)
        }
    };
    let processor = EventProcessor::new(display.clone()).with_private_diffs(private_diffs);
    let exit = show_install(processor, stream, name, config, display).await;
    if let Ok(unasked) = unasked.lock() {
        unasked.report_after_install(display);
    }
    exit
}

/// Show an install as it runs: of the package `name`, or of every package.
async fn show_install(
    processor: EventProcessor,
    stream: EventStream,
    name: Option<&str>,
    config: &CliConfig,
    display: &DisplayManager,
) -> Exit {
    let mut notes = Vec::new();
    let result = processor
        .process_events(stream, |event| match event {
            // The prompt already showed a conflict the resolver declined.
            PackageEvent::DotfileConflict { declined, .. } => *declined,
            PackageEvent::PostInstallNote {
                package_name, note, ..
            } => {
                notes.push((package_name.clone(), note.clone()));
                false
            }
            PackageEvent::Completed { result, .. } => {
                let (install, not_deployed) = match result {
                    // A deploy that ran has a result of its own to show, so the
                    // default rendering shows both.
                    OperationResult::InstallAndDeploy(both) if both.deploy.is_none() => {
                        (&both.install, both.not_deployed.as_slice())
                    }
                    result => (result, [].as_slice()),
                };
                // An environment error says how to fix the spec.
                let (Some(name), OperationResult::Failure(failure)) = (name, install) else {
                    return false;
                };
                if !failure.is_environment_error() {
                    return false;
                }
                display_environment_error(name, failure, config, display);
                print_not_deployed(display, not_deployed);
                true
            }
            _ => false,
        })
        .await;

    // Each note printed when its package installed, and the installs after it
    // may have scrolled it away. A run over one package shows few enough lines
    // to need no second copy.
    if name.is_none() {
        for (package_name, note) in &notes {
            display.println(lit!(""));
            display.print_info(shown!(
                "📋 {}: {}",
                Name::new(package_name),
                crate::sentence::message(note)
            ));
        }
    }

    result.exit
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
