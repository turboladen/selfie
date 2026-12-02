use crate::tables::{Cell, SafeTable};
use crate::terminal_text::DisplayPath;
use crate::terminal_text::{Name, Shown, lit, shown};
use selfie::package::{
    event::{PackageEvent, SpecListData},
    service::SpecService,
};

use crate::{
    commands::presentation::format_environment_names,
    display_manager::DisplayManager,
    event_processor::{EventProcessor, Exit},
    git_style,
};

pub(crate) async fn handle_list(
    service: &impl SpecService,
    display: &DisplayManager,
    show_all: bool,
) -> Exit {
    tracing::debug!("Running spec list command (show_all={show_all})");

    display.print_status(lit!("Loading specs..."));

    let event_stream = service.list(show_all).await;

    let processor = EventProcessor::new(display.clone());
    let result = processor
        .process_events(event_stream, |event| handle_spec_list_event(event, display))
        .await;
    result.exit
}

pub(super) fn handle_spec_list_event(event: &PackageEvent, display: &DisplayManager) -> bool {
    match event {
        PackageEvent::SpecListLoaded { spec_list, .. } => {
            display_spec_list(spec_list, display);
            true
        }
        PackageEvent::SpecListItemCompleted { .. } => {
            true // Consumed — we display everything in the summary
        }
        _ => false,
    }
}

fn display_spec_list(data: &SpecListData, display: &DisplayManager) {
    if data.specs.is_empty() && data.invalid_packages.is_empty() && data.refused.is_empty() {
        display.print_info(lit!("No specs found."));
        return;
    }

    if !data.specs.is_empty() {
        let mut table = SafeTable::new();
        table.set_header([
            lit!("Name"),
            lit!("Description"),
            lit!("Environments"),
            lit!("Git"),
        ]);

        for spec in &data.specs {
            let git_col = spec
                .git_status
                .as_ref()
                .map(git_style::format_git_status_short)
                .unwrap_or_default();
            let item = crate::received::SpecItem::from(spec);
            table.add_row([
                Cell::painted(item.name, |s| s.bold()),
                item.description.into(),
                format_environment_names(&spec.environments, &data.current_environment).into(),
                git_col.into(),
            ]);
        }

        display.println(shown!("{}", table));
    }

    // Show invalid packages
    for invalid in &data.invalid_packages {
        let text = shown!(
            "Invalid: {} — {}",
            DisplayPath::of(invalid.package_path()),
            crate::received::composed(invalid)
        );
        print_issue_line(display, text);
    }

    for refused in &data.refused {
        let text = shown!(
            "Refused: {} ({}) — {}",
            Name::new(&refused.package_name),
            DisplayPath::of(&refused.path),
            crate::received::composed(&refused.reason)
        );
        print_issue_line(display, text);
    }

    // Summary
    let summary = if data.show_all {
        shown!("{} spec(s) across all environments", data.specs.len())
    } else {
        shown!(
            "{} spec(s) in environment '{}'",
            data.specs.len(),
            Name::new(&data.current_environment),
        )
    };
    display.println(shown!("\n{}", summary));
}

// Prints an invalid or refused spec's line under the table. Both cases share
// this one sentence, so they cannot drift apart. The lines after its first
// start under its text, past the mark.
fn print_issue_line(display: &DisplayManager, text: Shown) {
    display.println_after(
        shown!("  {} ", Shown::from(lit!("⚠")).painted(|s| s.yellow())),
        text.painted(|s| s.dim()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_text::Prose;

    // A refusal's continuation lines start under its text, past the mark, and
    // are indented once.
    #[test]
    fn an_issue_line_indents_its_continuation_once() {
        let display = DisplayManager::new(false);
        print_issue_line(
            &display,
            shown!("Refused: {}", Shown::from(Prose::new("a\nb"))),
        );

        assert_eq!(display.written(), ["  ⚠ Refused: a\n    b"]);
    }

    use selfie::package::event::{
        OperationContext, OperationInfo, SpecListItem, metadata::OperationType,
    };
    use std::time::Instant;
    use uuid::Uuid;

    fn test_op_info() -> OperationInfo {
        OperationInfo {
            id: Uuid::new_v4(),
            operation_type: OperationType::SpecList,
            package_name: String::new(),
            environment: "test".to_string(),
            context: OperationContext::default(),
            timestamp: Instant::now(),
        }
    }

    #[test]
    fn test_handle_spec_list_event_consumes_item() {
        let event = PackageEvent::SpecListItemCompleted {
            operation_info: test_op_info(),
            spec_item: SpecListItem {
                name: "node".to_string(),
                description: Some("Node.js runtime".to_string()),
                environments: vec!["macos".to_string()],
                git_status: None,
            },
        };
        let display = DisplayManager::new(false);
        assert!(handle_spec_list_event(&event, &display));
    }

    #[test]
    fn test_handle_spec_list_event_consumes_loaded() {
        let display = DisplayManager::new(false);
        let event = PackageEvent::SpecListLoaded {
            operation_info: test_op_info(),
            spec_list: SpecListData {
                specs: vec![],
                invalid_packages: vec![],
                refused: vec![],
                current_environment: "test".to_string(),
                package_directory: "/tmp/packages".to_string(),
                environment_stats: Default::default(),
                show_all: false,
            },
        };
        assert!(handle_spec_list_event(&event, &display));
    }

    #[test]
    fn test_handle_spec_list_event_defers_other() {
        let display = DisplayManager::new(false);
        let event = PackageEvent::Debug {
            operation_info: test_op_info(),
            message: "some debug".to_string(),
        };
        assert!(!handle_spec_list_event(&event, &display));
    }
}
