//! Track-dotfile command handler for adding dotfiles to packages
//!
//! This module handles the `selfie package track-dotfile <pkg> <file>` CLI
//! command, which adds a config file to an existing package's dotfiles list.

use selfie::dotfile_service::port::TrackMode;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::{
    commands::common, config::CliConfig, display_manager::DisplayManager, event_processor::Exit,
};

/// Handle the `selfie package track-dotfile` command
pub(crate) async fn handle_track_dotfile(
    package_name: &str,
    file: &str,
    mode: TrackMode,
    config: &CliConfig,
    display: &DisplayManager,
    cancellation_token: CancellationToken,
) -> Exit {
    info!("Adding '{}' to package '{}' dotfiles", file, package_name);
    common::handle_track_for_package(
        package_name,
        file,
        mode,
        config,
        display,
        cancellation_token,
    )
    .await
}
