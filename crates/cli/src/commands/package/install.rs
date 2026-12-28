use crate::terminal_text::{Name, lit, shown};
use selfie::package::{
    event::{OperationFailure, OperationResult, PackageEvent},
    port::PackageError,
    service::{InstallOptions, PackageService},
};
use tracing::info;

use crate::{
    commands::presentation,
    config::CliConfig,
    display_manager::DisplayManager,
    event_processor::{EventProcessor, Exit},
};

pub(crate) async fn handle_install(
    service: &impl PackageService,
    package_name: &str,
    options: InstallOptions,
    config: &CliConfig,
    display: &DisplayManager,
) -> Exit {
    info!("Installing package: {}", package_name);

    let event_stream = service.install(package_name, options).await;

    let processor = EventProcessor::new(display.clone());
    let result = processor
        .process_events(event_stream, |event| {
            // Check for environment errors in Completed events
            if let PackageEvent::Completed {
                result: OperationResult::Failure(failure),
                ..
            } = event
                && failure.is_environment_error()
            {
                display_environment_error(package_name, failure, config, display);
                return true;
            }

            false
        })
        .await;

    result.exit
}

/// Install every package that is not installed, or show what that would do.
pub(crate) async fn handle_install_all(
    service: &impl PackageService,
    dry_run: bool,
    display: &DisplayManager,
) -> Exit {
    info!("Installing every package not installed, dry run: {dry_run}");

    let event_stream = service.install_all(dry_run).await;

    let mut notes = Vec::new();
    let processor = EventProcessor::new(display.clone());
    let result = processor
        .process_events(event_stream, |event| {
            if let PackageEvent::PostInstallNote {
                package_name, note, ..
            } = event
            {
                notes.push((package_name.clone(), note.clone()));
            }
            false
        })
        .await;

    // Each note printed when its package installed, and the installs after it
    // may have scrolled it away.
    for (package_name, note) in &notes {
        display.println(lit!(""));
        display.print_info(shown!(
            "📋 {}: {}",
            Name::new(package_name),
            crate::sentence::message(note)
        ));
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
            "test-package",
            InstallOptions::default(),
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
