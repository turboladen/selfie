//! Drift check command handler for dotfiles
//!
//! This module handles the `selfie dotfiles drift` CLI command, which checks
//! all deployed dotfiles for drift between repo sources, deployed targets,
//! and the last-known deploy state checksums.

use selfie::{
    dotfile_service::port::DotfileService,
    package::event::{OperationResult, OperationSuccess, PackageEvent},
};
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::{
    commands::common::create_dotfile_service,
    config::CliConfig,
    deploy_advice::{ForDeploy, deploy_advice, stops_deploy},
    display_manager::DisplayManager,
    event_processor::{EventProcessor, Exit},
};

/// Handle the `selfie dotfiles drift` command
///
/// Drives a `DotfileServiceImpl`, which compares current file contents against
/// stored deploy-state checksums: for the spec `name` names, or for every dotfile
/// entry across packages and the standalone dotfiles directory without one.
pub(crate) async fn handle_drift(
    name: Option<&str>,
    config: &CliConfig,
    display: &DisplayManager,
    cancellation_token: CancellationToken,
) -> Exit {
    info!("Checking dotfile drift");

    let service = create_dotfile_service(config, cancellation_token);
    let event_stream = match name {
        Some(name) => service.check_drift_of(name).await,
        None => service.check_drift().await,
    };

    // The default rendering prints the summary at the level of the library's
    // verdict: drift or an orphan found is a warning, a refusal an error.
    let processor = EventProcessor::new(display.clone());
    let mut deploy_stopped = false;
    let mut found = ForDeploy::default();
    let result = processor
        .process_events(event_stream, |event| {
            deploy_stopped |= stops_deploy(event);
            if let PackageEvent::Completed {
                result:
                    OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                        new_count,
                        matches_not_recorded_count,
                        drift_count,
                        ..
                    }),
                ..
            } = event
                && !deploy_stopped
            {
                found = ForDeploy {
                    new: *new_count,
                    drifted: *drift_count,
                    matches_not_recorded: *matches_not_recorded_count,
                };
            }
            false
        })
        .await;
    for advice in deploy_advice(found, name, display.global_options()) {
        display.print_suggestion(advice);
    }

    result.exit
}
