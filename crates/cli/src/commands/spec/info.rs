use crate::tables::{Cell, SafeTable};
use crate::terminal_text::{Literal, Name, lit, shown};
use selfie::package::{
    event::{OperationResult, PackageEvent, PackageInfoData},
    service::SpecService,
};

use crate::{
    display_manager::{DisplayManager, shorten_path},
    event_processor::{EventProcessor, Exit},
    formatters::format_key,
    git_style, status_style,
};

use crate::commands::presentation;
use crate::received;

pub(crate) async fn handle_info(
    service: &impl SpecService,
    package_name: &str,
    display: &DisplayManager,
) -> Exit {
    tracing::debug!("Getting package definition for: {package_name}");

    // Status message:
    display.print_status(shown!("Getting info for {}...", Name::new(package_name)));

    // Call the service's spec_info method to get an event stream
    let event_stream = service.spec_info(package_name).await;

    // Process the event stream with custom handling for structured data
    let processor = EventProcessor::new(display.clone());
    let result = processor
        .process_events(event_stream, |event| {
            match event {
                PackageEvent::PackageInfoLoaded { package_info, .. } => {
                    let info = received::Info::from(package_info);
                    let table = create_package_info_table(package_info, &info);
                    display.println(shown!("{}", table));
                    print_dotfiles(package_info, &info, display);
                    if let Some(reason) = info.refusal_elsewhere {
                        display.print_info(shown!(
                            "selfie dotfiles deploy would refuse this spec in another environment: {}",
                            reason
                        ));
                    }
                    true // Handled
                }
                PackageEvent::Completed {
                    result: OperationResult::Success(_),
                    ..
                } => true,
                PackageEvent::Completed { .. } => false,
                _ => false, // Use default handling for other events
            }
        })
        .await;
    result.exit
}

fn create_package_info_table(package_info: &PackageInfoData, info: &received::Info) -> SafeTable {
    let mut table = SafeTable::new();
    let key = |name: Literal| Cell::from(format_key(name));

    table.add_row([key(lit!("Name")), info.name.clone().into()]);
    if let Some(description) = &info.description {
        table.add_row([key(lit!("Description")), description.clone().into()]);
    }

    if let Some(homepage) = info.homepage.clone() {
        table.add_row([
            key(lit!("Homepage")),
            Cell::painted(homepage, |s| s.underlined().blue()),
        ]);
    }

    // A refused spec's environments cannot be trusted, so the reason stands in
    // for them rather than an empty list that reads as "declares none".
    if let Some(refusal) = &info.refusal {
        let text = shown!(
            "selfie dotfiles deploy would refuse this spec here: {}",
            refusal
        );
        table.add_row([
            key(lit!("Refused")),
            status_style::styled_text(text, |s| s.red()).into(),
        ]);
    } else {
        let env_names = presentation::format_environment_names(
            &package_info.environments,
            &package_info.current_environment,
        );
        table.add_row([key(lit!("Environments")), env_names.into()]);
    }

    if let Some(git_status) = &package_info.git_status {
        table.add_row([
            key(lit!("Git Status")),
            git_style::format_git_status_long(git_status).into(),
        ]);
    }

    table
}

/// The spec's dotfile entries and where each one's content comes from, then
/// how many commands deploy would run for them here.
fn print_dotfiles(package_info: &PackageInfoData, info: &received::Info, display: &DisplayManager) {
    if package_info.dotfiles.is_empty() {
        return;
    }

    let mut table = SafeTable::new();
    table.set_header([lit!("Environment"), lit!("Content"), lit!("Target")]);
    for dotfile in &package_info.dotfiles {
        table.add_row([
            match (&dotfile.environment, dotfile.refused) {
                (Some(environment), true) => shown!("{} (refused)", Name::new(environment)),
                (Some(environment), false) => Name::new(environment).into(),
                (None, _) => lit!("(shared)").into(),
            }
            .into(),
            Cell::from(crate::commands::dotfiles::list::source_cell(&dotfile.entry)),
            shorten_path(dotfile.entry.target().as_written()).into(),
        ]);
    }
    display.println(shown!("\n{}", table));

    // A reader may take a package file for data, and deploying this one runs
    // commands.
    if package_info.deploy_commands > 0 {
        display.print_warning(shown!(
            "selfie dotfiles deploy runs {} {} in environment '{}' to produce this package's dotfiles",
            package_info.deploy_commands,
            crate::formatters::plural(
                package_info.deploy_commands,
                lit!("command"),
                lit!("commands")
            ),
            info.current_environment
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_common::TEST_ENV;

    #[test]
    fn test_format_environment_names() {
        let environments = vec![TEST_ENV.to_string(), "alt-test-env".to_string()];
        let result = presentation::format_environment_names(&environments, TEST_ENV);
        assert!(!result.is_empty());
    }
}
