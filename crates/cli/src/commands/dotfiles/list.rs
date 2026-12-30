//! List command handler for dotfiles
//!
//! This module handles the `selfie dotfiles list` CLI command, which shows
//! all dotfile mappings defined across packages and the standalone dotfiles
//! directory. This is a fast, file-only operation — no commands are executed.

use crate::terminal_text::shown;
use selfie::dotfile_service::port::DotfileService;
use selfie::package::{
    ContentSource, Package, SpecOrigin,
    event::{BaseKind, DotfileListData, OperationResult, PackageEvent},
};
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::{
    commands::common::create_dotfile_service,
    config::CliConfig,
    display_manager::{DisplayManager, DisplayPath, shorten_path},
    event_processor::{EventProcessor, Exit},
    source_paths::base_directory_line,
    tables::{Cell, SafeTable},
    terminal_text::{Name, Shown, lit},
};

/// Handle the `selfie dotfiles list` command
///
/// Lists the dotfiles of the spec `name` names, or of every spec in both
/// directories without one, and reports what it could not read. This command
/// runs nothing: it renders var names and command strings, never a resolved
/// value, so it cannot leak a secret or raise an authentication prompt.
pub(crate) async fn handle_list(
    name: Option<&str>,
    config: &CliConfig,
    display: &DisplayManager,
    cancellation_token: CancellationToken,
) -> Exit {
    info!("Listing dotfiles");

    let service = create_dotfile_service(config, cancellation_token);
    let event_stream = match name {
        Some(name) => service.list_of(name).await,
        None => service.list().await,
    };

    let name_for_handler = name.map(ToString::to_string);
    let config_for_handler = config.clone();
    let display_for_handler = display.clone();
    let processor = EventProcessor::new(display.clone());
    let result = processor
        .process_events(event_stream, |event| match event {
            PackageEvent::DotfileListLoaded { dotfile_list, .. } => {
                render_listing(
                    dotfile_list,
                    name_for_handler.as_deref(),
                    &config_for_handler,
                    &display_for_handler,
                );
                true
            }
            // A clean completion is not printed: it repeats the count the table
            // just gave, and `spec search` suppresses its own for the same
            // reason. A completion that names what it could not read, or a
            // failure, still prints.
            PackageEvent::Completed {
                result: OperationResult::Success(success),
                ..
            } if success.gaps().is_none_or(<[_]>::is_empty) => true,
            _ => false,
        })
        .await;

    result.exit
}

/// Render the table, or say there is nothing to put in one. `name` is the one
/// spec the user asked for, if any.
fn render_listing(
    data: &DotfileListData,
    name: Option<&str>,
    config: &CliConfig,
    display: &DisplayManager,
) {
    // Before the table, and before the empty-listing line: a refused package may
    // be the only reason the table is short, and saying "no dotfiles found" over
    // one is the answer this reporting exists to stop.
    for refused in &data.refused {
        display.print_warning(shown!(
            "Cannot read the dotfiles in '{}' ({}): {}",
            Name::new(&refused.package_name),
            DisplayPath::of(&refused.path),
            crate::received::composed(&refused.reason)
        ));
    }

    if data.packages.is_empty() {
        if data.refused.is_empty() {
            display.print_info(match name {
                Some(name) => shown!("Package '{}' has no dotfiles.", Name::new(name)),
                None => lit!("No dotfiles found in any packages.").into(),
            });
        }
        return;
    }

    print_base_directories(config, display, &data.packages);

    let mut table = SafeTable::new();
    table.set_header([
        lit!("Package"),
        lit!("Environment"),
        lit!("Content"),
        lit!("Target"),
        lit!("Mode"),
    ]);

    let mut total = 0;
    for pkg in &data.packages {
        let label = pkg.label();
        for (scope, entry) in pkg.dotfiles_for_listing(&data.current_environment) {
            table.add_row([
                Cell::from(Name::new(&label)),
                scope.map_or_else(|| lit!("(shared)").into(), |scope| Name::new(scope).into()),
                source_cell(entry).into(),
                shorten_path(entry.target().as_written()).into(),
                entry
                    .mode()
                    .map_or_else(Shown::default, |mode| Name::new(&mode.to_string()).into())
                    .into(),
            ]);
            total += 1;
        }
    }

    display.println(shown!("{}", table));
    display.print_info(shown!(
        "{} {} across {} {}",
        total,
        crate::formatters::plural(total, lit!("dotfile"), lit!("dotfiles")),
        data.packages.len(),
        crate::formatters::plural(data.packages.len(), lit!("package"), lit!("packages"))
    ));
}

/// Where `entry`'s content comes from, as a table cell: var names and command
/// strings, never a resolved value. A command that has a note has it on the
/// cell's second line.
pub(crate) fn source_cell(entry: &selfie::package::DotfileEntry) -> Shown {
    // A refused entry is shown as the reason it was refused rather than omitted:
    // it is in the package file, `selfie dotfiles deploy` will report skipping it, and a
    // listing that hid it would leave the user looking for a dotfile the table
    // says does not exist. The brief form, since a cell cannot hold the anchor
    // advice.
    match entry.content_source() {
        Ok(ContentSource::Provider(command)) => {
            crate::source_paths::command_source(command).with_note()
        }
        Ok(source) => DisplayPath::new(&source.to_string()).into(),
        Err(invalid) => DisplayPath::new(&invalid.brief()).into(),
    }
}

/// Print the base directories above the table so relative source paths have context.
fn print_base_directories(config: &CliConfig, display: &DisplayManager, packages: &[Package]) {
    let has = |origin| packages.iter().any(|p| p.origin() == origin);

    if has(SpecOrigin::PackageDirectory) {
        display.print_info(base_directory_line(
            BaseKind::PackageDirectory,
            config.package_directory(),
        ));
    }
    if has(SpecOrigin::DotfilesDirectory) {
        display.print_info(base_directory_line(
            BaseKind::DotfilesDirectory,
            &config.selfie_config().dotfiles_directory(),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(yaml: &str) -> selfie::package::DotfileEntry {
        selfie::yaml::parse(yaml).expect("an entry")
    }

    // A command source holding an invisible character has its escaped note on
    // the cell's second line, and a plain one has a single line.
    #[test]
    fn a_command_source_cell_carries_its_note() {
        assert_eq!(
            source_cell(&entry("command: \"echo a\\u200Bb\"\ntarget: ~/.x\n")),
            "command: echo a\u{200B}b\nEscaped: echo a\\u{200b}b"
        );
        assert_eq!(
            source_cell(&entry("command: echo token\ntarget: ~/.x\n")),
            "command: echo token"
        );
    }
}
