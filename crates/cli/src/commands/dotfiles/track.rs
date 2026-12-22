//! Track command handler for standalone dotfiles
//!
//! This module handles the `selfie dotfiles track <name> <file>` CLI command,
//! which starts tracking a file as a standalone dotfile by copying it into the
//! dotfiles directory and creating a YAML spec for it.

use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::{
    commands::common, config::CliConfig, display_manager::DisplayManager, event_processor::Exit,
};

/// Handle the `selfie dotfiles track` command
pub(crate) async fn handle_track(
    name: &str,
    file: &str,
    config: &CliConfig,
    display: &DisplayManager,
    cancellation_token: CancellationToken,
) -> Exit {
    info!("Tracking dotfile '{}' as '{}'", file, name);

    common::handle_track_standalone(name, file, config, display, cancellation_token).await
}
