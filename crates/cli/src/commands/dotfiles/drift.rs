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
    apply_advice::{ForApply, apply_advice, stops_apply},
    commands::common::create_dotfile_service,
    config::CliConfig,
    display_manager::DisplayManager,
    event_processor::{EventProcessor, Exit},
};

/// Handle the `selfie dotfiles drift` command
///
/// Creates a `DotfileServiceImpl` and calls `check_drift()`, which walks all
/// dotfile entries across packages and the standalone dotfiles directory,
/// comparing current file contents against stored deploy-state checksums.
pub(crate) async fn handle_drift(
    config: &CliConfig,
    display: &DisplayManager,
    cancellation_token: CancellationToken,
) -> Exit {
    info!("Checking dotfile drift");

    let service = create_dotfile_service(config, cancellation_token);
    let event_stream = service.check_drift().await;

    // The default rendering prints the summary at the level of the library's
    // verdict: drift or an orphan found is a warning, a refusal an error.
    let processor = EventProcessor::new(display.clone());
    let mut apply_stopped = false;
    let mut found = ForApply::default();
    let result = processor
        .process_events(event_stream, |event| {
            apply_stopped |= stops_apply(event);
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
                && !apply_stopped
            {
                found = ForApply {
                    new: *new_count,
                    drifted: *drift_count,
                    matches_not_recorded: *matches_not_recorded_count,
                };
            }
            false
        })
        .await;
    for advice in apply_advice(found) {
        display.print_suggestion(advice);
    }

    result.exit
}
