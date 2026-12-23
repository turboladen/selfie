//! Track command handler for standalone dotfiles
//!
//! This module handles the `selfie dotfiles track <name> <file>` CLI command,
//! which starts tracking a file as a standalone dotfile by copying it into the
//! dotfiles directory and creating a YAML spec for it.

use selfie::dotfile_service::port::TrackMode;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::{
    commands::common, config::CliConfig, display_manager::DisplayManager, event_processor::Exit,
};

/// Handle the `selfie dotfiles track` command
pub(crate) async fn handle_track(
    name: &str,
    file: &str,
    mode: TrackMode,
    config: &CliConfig,
    display: &DisplayManager,
    cancellation_token: CancellationToken,
) -> Exit {
    info!("Tracking dotfile '{}' as '{}'", file, name);

    common::handle_track_standalone(name, file, mode, config, display, cancellation_token).await
}
