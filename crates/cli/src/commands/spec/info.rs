use crate::tables::{Cell, SafeTable};
use crate::terminal_text::{Literal, Name, Shown, lit, padded, shown, width};
use selfie::package::{
    event::{
        EnvironmentStatus, EnvironmentStatusData, OperationResult, PackageEvent, PackageInfoData,
    },
    service::SpecService,
};

use crate::{
    display_manager::{DisplayManager, shorten_path},
    entry_rows::COLUMN_CAP,
    event_processor::{EventProcessor, Exit},
    formatters::format_key,
    git_style,
    status_style::{self, StatusText},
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
                            "selfie apply would refuse this spec in another environment: {}",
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
        let text = shown!("selfie apply would refuse this spec here: {}", refusal);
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
/// how many commands apply would run for them here.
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
            shorten_path(dotfile.entry.target()).into(),
        ]);
    }
    display.println(shown!("\n{}", table));

    // A reader may take a package file for data, and applying this one runs
    // commands.
    if package_info.apply_commands > 0 {
        display.print_warning(shown!(
            "selfie apply runs {} {} in environment '{}' to produce this package's dotfiles",
            package_info.apply_commands,
            crate::formatters::plural(
                package_info.apply_commands,
                lit!("command"),
                lit!("commands")
            ),
            info.current_environment
        ));
    }
}

/// A table of `env_status`, fitted to the terminal.
pub(crate) fn create_environment_table(env_status: &EnvironmentStatusData) -> SafeTable {
    environment_table_in(SafeTable::new(), env_status)
}

// Fills `env_table`, an empty table, whose width a test sets.
fn environment_table_in(mut env_table: SafeTable, env_status: &EnvironmentStatusData) -> SafeTable {
    // Create a header for the environment table
    let environment = received::Environment::from(env_status);
    let env_header = if env_status.is_current {
        shown!("Environment: *{}", environment.name).painted(|s| s.bold().green())
    } else {
        shown!("Environment: {}", environment.name).painted(|s| s.bold())
    };
    env_table.set_header([Cell::from(env_header), lit!("").into()]);

    let format_env_key = |key: Literal| Cell::from(format_key(key));

    // Add installation status if this is the current environment and we have status
    if env_status.is_current {
        let status_text = StatusText::of(&env_status.status).shown();
        env_table.add_row([format_env_key(lit!("Status")), status_text.into()]);
    }

    // Add environment detail rows
    // A blank install still gets its row, so the user sees why install refuses.
    match environment.install_command {
        Some(install) => {
            env_table.add_command_row(lit!("Install"), install);
        }
        None => {
            env_table.add_row([
                format_env_key(lit!("Install")),
                Cell::from(lit!(
                    "none (blank: `package install` refuses it unless the check says it is \
                     installed)"
                )),
            ]);
        }
    }

    if let Some(check) = environment.check_command {
        env_table.add_command_row(lit!("Check"), check);
    }

    // A checked list shows each name with its status, an unchecked one the
    // names alone, one to a line either way. A status can end in a note under
    // its line, which must not land between two entries, so no two entries
    // share a line.
    //
    // The two cells sit in one column, so every checked name in either is
    // padded to the widest, and the statuses form one column. The width is
    // capped as the entry rows cap theirs, and lower where the terminal leaves
    // less room beside the widest label, so padding never pushes a label onto a
    // line of its own. A name wider than the cap gets one space instead.
    let checked = || {
        environment
            .dependency_statuses
            .iter()
            .chain(&environment.recommend_statuses)
    };
    let widest_label = checked()
        .map(|(_, status)| StatusText::of(status).label_width())
        .max()
        .unwrap_or(0);
    // The first column is measured by the rows so far: the keys added below are
    // narrower than the header.
    let room = env_table.second_column_room().unwrap_or(usize::MAX);
    let name_width = checked()
        .map(|(name, _)| width(name))
        .max()
        .unwrap_or(0)
        .min(COLUMN_CAP)
        .min(room.saturating_sub(SEPARATOR_WIDTH + widest_label));
    let listed = |checked: &[(Name, EnvironmentStatus)], names: Vec<Name>| -> Option<Cell> {
        if !checked.is_empty() {
            Some(Cell::list(checked.iter().map(|(name, status)| {
                format_dependency_with_status(name, status, name_width)
            })))
        } else if !names.is_empty() {
            Some(Cell::list(names))
        } else {
            None
        }
    };
    if let Some(dependencies) = listed(&environment.dependency_statuses, environment.dependencies) {
        env_table.add_row([format_env_key(lit!("Dependencies")), dependencies]);
    }
    if let Some(recommends) = listed(&environment.recommend_statuses, environment.recommends) {
        env_table.add_row([format_env_key(lit!("Recommends")), recommends]);
    }

    env_table
}

// The columns of the colon and the space `format_dependency_with_status` puts
// between a name and its status.
const SEPARATOR_WIDTH: usize = 2;

// Returns `name` and its colon, padded so that the status after them starts
// `name_width` + `SEPARATOR_WIDTH` columns in, followed by the status.
fn format_dependency_with_status(
    name: &Name,
    status: &EnvironmentStatus,
    name_width: usize,
) -> Shown {
    shown!(
        "{} {}",
        padded(&shown!("{}:", name), name_width + 1),
        StatusText::of(status).shown()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display_manager::column;
    use selfie::package::event::DependencyStatus;
    use selfie::package::event::EnvironmentStatus;
    use test_common::TEST_ENV;

    fn checked(name: &str, status: EnvironmentStatus) -> DependencyStatus {
        DependencyStatus {
            name: name.to_string(),
            status,
        }
    }

    // The current environment, holding these checked dependencies and
    // recommends.
    fn env_with(
        dependency_statuses: Vec<DependencyStatus>,
        recommend_statuses: Vec<DependencyStatus>,
    ) -> EnvironmentStatusData {
        EnvironmentStatusData {
            environment_name: TEST_ENV.to_string(),
            is_current: true,
            install_command: None,
            check_command: None,
            dependencies: Vec::new(),
            dependency_statuses,
            recommends: Vec::new(),
            recommend_statuses,
            status: EnvironmentStatus::Installed,
        }
    }

    // The table on a terminal `width` columns wide, without its styling.
    fn rendered(env_status: &EnvironmentStatusData, width: usize) -> String {
        let table = SafeTable::new().with_width(u16::try_from(width).unwrap());
        let table = environment_table_in(table, env_status).to_string();
        console::strip_ansi_codes(&table).into_owned()
    }

    fn line_with<'t>(table: &'t str, name: &str) -> &'t str {
        table
            .lines()
            .find(|line| line.contains(name))
            .unwrap_or_else(|| panic!("{name:?} not in\n{table}"))
    }

    // How far after `name` its status, starting with `mark`, starts on the line
    // that holds them both.
    fn status_offset(table: &str, name: &str, mark: &str) -> usize {
        let line = line_with(table, name);
        assert!(line.contains(mark), "{name}{mark}:\n{table}");
        column(line, mark) - column(line, name)
    }

    // Dependencies and recommends whose statuses were not checked are listed
    // by name, one to a line, so an invisible character in one shows as an
    // escape.
    #[test]
    fn unchecked_dependencies_are_listed_as_names() {
        let env_status = EnvironmentStatusData {
            environment_name: TEST_ENV.to_string(),
            is_current: false,
            install_command: None,
            check_command: None,
            dependencies: vec!["z\u{200B}w".to_string(), "git".to_string()],
            dependency_statuses: Vec::new(),
            recommends: vec!["r\u{200B}s".to_string()],
            recommend_statuses: Vec::new(),
            status: EnvironmentStatus::NotInstalled { exit_code: Some(1) },
        };

        let table = console::strip_ansi_codes(&create_environment_table(&env_status).to_string())
            .into_owned();

        // One name to a line.
        let lines: Vec<&str> = table.lines().collect();
        let at = lines
            .iter()
            .position(|line| line.contains(r"z\u{200b}w"))
            .unwrap_or_else(|| panic!("{table}"));
        assert!(!lines[at].contains("git"), "{table}");
        assert!(lines[at + 1].contains("git"), "{table}");
        assert!(table.contains(r"r\u{200b}s"), "{table}");
        assert!(!table.contains('\u{200B}'), "{table:?}");
    }

    // Checked dependencies and recommends are listed one to a line too, each
    // with its status, so a note after one status lands under its own entry.
    #[test]
    fn checked_dependencies_are_listed_one_to_a_line() {
        let mut env_status = EnvironmentStatusData {
            environment_name: TEST_ENV.to_string(),
            is_current: true,
            install_command: None,
            check_command: None,
            dependencies: Vec::new(),
            dependency_statuses: Vec::new(),
            recommends: Vec::new(),
            recommend_statuses: Vec::new(),
            status: EnvironmentStatus::Installed,
        };
        env_status.dependency_statuses = vec![
            DependencyStatus {
                name: "x".to_string(),
                status: EnvironmentStatus::Unknown(
                    selfie::package::event::UnknownStatus::NoCheckCommand,
                ),
            },
            DependencyStatus {
                name: "y".to_string(),
                status: EnvironmentStatus::Installed,
            },
        ];

        let table = console::strip_ansi_codes(&create_environment_table(&env_status).to_string())
            .into_owned();

        let lines: Vec<&str> = table.lines().collect();
        let at = lines
            .iter()
            .position(|line| line.contains("x: Unknown: no check command"))
            .unwrap_or_else(|| panic!("{table}"));
        assert!(lines[at + 1].contains("y: "), "{table}");
        assert!(!lines[at].contains("y: "), "{table}");
        // Both entries start at the cell's left edge.
        assert_eq!(lines[at].find("x: "), lines[at + 1].find("y: "), "{table}");
    }

    // Every checked status in the Dependencies and Recommends cells starts at
    // one column, the widest name's colon followed by one space. The widest
    // name is in Recommends, so padding each cell on its own misaligns them.
    // It holds a zero-width space, 17 columns as its escape shows and 9 if it
    // were measured raw. The accented name has the most bytes (27) and the
    // most characters (18), so measuring either pads the widest name, and
    // each CJK character takes two columns.
    #[test]
    fn checked_statuses_line_up_across_dependencies_and_recommends() {
        let accented = "e\u{301}".repeat(9);
        let env_status = env_with(
            vec![
                checked("eza", EnvironmentStatus::Installed),
                checked(
                    "日本語ツール",
                    EnvironmentStatus::NotInstalled { exit_code: Some(1) },
                ),
                checked(&accented, EnvironmentStatus::Installed),
            ],
            vec![
                checked("zero\u{200B}width", EnvironmentStatus::Installed),
                checked(
                    "abcdefghij",
                    EnvironmentStatus::Unknown(
                        selfie::package::event::UnknownStatus::NoCheckCommand,
                    ),
                ),
            ],
        );

        let table = rendered(&env_status, 200);
        let widest = line_with(&table, r"zero\u{200b}width");
        assert!(widest.contains(r"zero\u{200b}width: ✓"), "{table}");
        let status_column = column(widest, "✓");
        for (name, status) in [
            ("eza", "✓"),
            ("日本語ツール", "✗"),
            (accented.as_str(), "✓"),
            ("abcdefghij", "Unknown"),
        ] {
            assert_eq!(
                column(line_with(&table, name), status),
                status_column,
                "{table}"
            );
        }
    }

    // A name wider than the entry rows' column cap does not push every other
    // status past it: a short name is padded to the cap, and the wide name
    // gets one space after its colon.
    #[test]
    fn a_very_wide_name_pads_the_others_only_to_the_cap() {
        let wide = "w".repeat(COLUMN_CAP + 10);
        let env_status = env_with(
            vec![checked("eza", EnvironmentStatus::Installed)],
            vec![checked(&wide, EnvironmentStatus::Installed)],
        );

        let table = rendered(&env_status, 200);

        assert_eq!(
            status_offset(&table, "eza:", "✓"),
            COLUMN_CAP + 2,
            "{table}"
        );
        assert!(
            line_with(&table, &wide).contains(&format!("{wide}: ✓")),
            "{table}"
        );
    }

    // On a terminal too narrow for the padding a long name asks for, each short
    // name's status stays on its name's line: padded as far as the widest status
    // leaves room for, and not at all when it leaves none.
    #[test]
    fn padding_never_moves_a_status_off_its_names_line() {
        let not_installed = || EnvironmentStatus::NotInstalled { exit_code: Some(1) };
        let env_status = env_with(
            vec![
                checked("eza", EnvironmentStatus::Installed),
                checked("bat", not_installed()),
                checked(&"w".repeat(30), EnvironmentStatus::Installed),
            ],
            Vec::new(),
        );
        let widest = console::measure_text_width(&StatusText::of(&not_installed()).shown());
        let header = "Environment: *".len() + TEST_ENV.len();

        // The columns the value column has beyond the widest status, and the
        // width the short names are padded to there. The table's frame takes 7.
        for (spare, padded_to) in [(50, 30), (32, 30), (31, 29), (12, 10), (5, 3), (4, 3)] {
            let table = rendered(&env_status, header + 7 + widest + spare);

            for (name, status) in [("eza:", "✓ Installed"), ("bat:", "✗ Not installed")] {
                assert_eq!(
                    status_offset(&table, name, status),
                    padded_to + 2,
                    "{spare} spare:\n{table}"
                );
            }
        }
    }

    // A long reason a status is unknown wraps, and costs no row its padding: the
    // short names stay aligned with the long one. Where only unknown statuses
    // are listed, each one's label still stays on its name's line.
    #[test]
    fn a_long_unknown_reason_does_not_remove_the_padding() {
        use selfie::package::event::UnknownStatus;
        use selfie::package::port::{PackageError, PackageRepoError};

        let long = "w".repeat(30);
        let unknown = || {
            EnvironmentStatus::Unknown(UnknownStatus::LookupFailed(
                PackageRepoError::from(PackageError::PackageNotFound {
                    name: "gone".to_string(),
                    packages_path: format!("/{}", "p".repeat(80)).into(),
                    files_examined: 0,
                    search_patterns: Vec::new(),
                    declared_by: Vec::new(),
                })
                .into_lookup_failure()
                .expect("a lookup returns this error"),
            ))
        };

        let env_status = env_with(
            vec![
                checked("eza", EnvironmentStatus::Installed),
                checked("gone", unknown()),
                checked(&long, EnvironmentStatus::Installed),
            ],
            Vec::new(),
        );
        let table = rendered(&env_status, 120);
        for (name, status) in [("eza:", "✓"), ("gone:", "Unknown:"), (&long, "✓")] {
            assert_eq!(status_offset(&table, name, status), 32, "{table}");
        }

        // The value column has 31 columns here, so the label's 8 leave the
        // names 21 and the separator 2.
        let env_status = env_with(
            vec![checked("gone", unknown()), checked(&long, unknown())],
            Vec::new(),
        );
        let table = rendered(&env_status, 60);
        assert_eq!(status_offset(&table, "gone:", "Unknown:"), 23, "{table}");
    }

    // Free text after a status's label costs no row its padding. On 80 columns,
    // whichever kinds of status are listed together, every status starts two
    // columns past the widest name, for short names and for one of 30 columns.
    #[test]
    fn every_mix_of_statuses_lines_up_at_80_columns() {
        use selfie::package::event::UnknownStatus;
        use selfie::package::port::{PackageError, PackageRepoError};

        let unknown = PackageRepoError::from(PackageError::PackageNotFound {
            name: "gone".to_string(),
            packages_path: format!("/{}", "p".repeat(80)).into(),
            files_examined: 0,
            search_patterns: Vec::new(),
            declared_by: Vec::new(),
        })
        .into_lookup_failure()
        .expect("a lookup returns this error");
        let kinds = [
            ("eza", "✓ Installed", EnvironmentStatus::Installed),
            (
                "bat",
                "✗ Not installed",
                EnvironmentStatus::NotInstalled { exit_code: Some(1) },
            ),
            (
                "ripgrep",
                "✗ Not installed",
                EnvironmentStatus::NotInstalled {
                    exit_code: Some(127),
                },
            ),
            (
                "gone",
                "Unknown:",
                EnvironmentStatus::Unknown(UnknownStatus::LookupFailed(unknown)),
            ),
        ];

        for mix in 1_usize..16 {
            for long_first in [false, true] {
                let mut listed: Vec<_> = (0..kinds.len())
                    .filter(|kind| mix & (1 << kind) != 0)
                    .map(|kind| {
                        let (name, label, status) = kinds[kind].clone();
                        (name.to_string(), label, status)
                    })
                    .collect();
                if long_first {
                    listed[0].0 = "w".repeat(30);
                }
                let widest = listed.iter().map(|(name, ..)| name.len()).max().unwrap();
                let mut env_status = env_with(
                    listed
                        .iter()
                        .map(|(name, _, status)| checked(name, status.clone()))
                        .collect(),
                    Vec::new(),
                );
                env_status.environment_name = "macos".to_string();

                let table = rendered(&env_status, 80);

                for (name, label, _) in &listed {
                    assert_eq!(
                        status_offset(&table, &format!("{name}:"), label),
                        widest + 2,
                        "{name}:\n{table}"
                    );
                }
            }
        }
    }

    // An install command that reads as another gets an `Escaped` row right
    // under it, whose lines start where the command's do and keep its line
    // breaks; a check command that reads as written gets none. A tab is kept
    // in the command, which the table expands, and escaped in the note.
    #[test]
    fn a_command_that_reads_as_another_gets_an_escaped_row() {
        let env_status = EnvironmentStatusData {
            environment_name: TEST_ENV.to_string(),
            is_current: false,
            install_command: Some("echo a\u{200B}b\n\tdone".to_string()),
            check_command: Some("true".to_string()),
            dependencies: Vec::new(),
            dependency_statuses: Vec::new(),
            recommends: Vec::new(),
            recommend_statuses: Vec::new(),
            status: EnvironmentStatus::NotInstalled { exit_code: Some(1) },
        };

        let table = console::strip_ansi_codes(&create_environment_table(&env_status).to_string())
            .into_owned();
        let lines: Vec<&str> = table.lines().collect();
        let at = |needle: &str| {
            lines
                .iter()
                .position(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("{needle:?} not in\n{table}"))
        };

        let install = at("Install");
        let escaped = at("Escaped");
        assert!(lines[install].contains("echo a\u{200B}b"), "{table}");
        assert!(lines[install + 1].contains("done"), "{table}");
        assert_eq!(escaped, install + 2, "{table}");
        assert!(lines[escaped].contains(r"echo a\u{200b}b"), "{table}");
        assert!(lines[escaped + 1].contains(r"\tdone"), "{table}");
        assert_eq!(
            column(lines[escaped], "echo"),
            column(lines[install], "echo")
        );
        assert!(lines[escaped + 2].contains("Check"), "{table}");
        assert_eq!(table.matches("Escaped").count(), 1, "{table}");
        assert!(!table.contains('\t'), "{table:?}");
    }

    // A block-scalar command's final line break shows no empty row: the
    // Escaped row follows the install command's last line, and Check follows
    // the note's. The blank line inside the command stays, in both.
    #[test]
    fn a_block_scalar_command_shows_no_empty_row() {
        let env_status = EnvironmentStatusData {
            environment_name: TEST_ENV.to_string(),
            is_current: false,
            install_command: Some("echo a\u{200B}b\n\necho c\n".to_string()),
            check_command: Some("true\n".to_string()),
            dependencies: vec!["git".to_string()],
            dependency_statuses: Vec::new(),
            recommends: Vec::new(),
            recommend_statuses: Vec::new(),
            status: EnvironmentStatus::NotInstalled { exit_code: Some(1) },
        };

        let table = console::strip_ansi_codes(&create_environment_table(&env_status).to_string())
            .into_owned();
        let lines: Vec<&str> = table.lines().collect();
        let at = |needle: &str| {
            lines
                .iter()
                .position(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("{needle:?} not in\n{table}"))
        };

        let install = at("Install");
        assert!(lines[install + 2].contains("echo c"), "{table}");
        assert_eq!(at("Escaped"), install + 3, "{table}");
        assert!(lines[install + 5].contains("echo c"), "{table}");
        assert_eq!(at("Check"), install + 6, "{table}");
        assert_eq!(at("Dependencies"), install + 7, "{table}");
    }

    #[test]
    fn test_format_status_functions() {
        let status = EnvironmentStatus::Installed;
        let result = StatusText::of(&status).shown();
        assert!(result.contains("Installed"));

        let status = EnvironmentStatus::NotInstalled { exit_code: Some(1) };
        let result = StatusText::of(&status).shown();
        assert!(result.contains("Not installed"));
    }

    #[test]
    fn test_format_environment_names() {
        let environments = vec![TEST_ENV.to_string(), "alt-test-env".to_string()];
        let result = presentation::format_environment_names(&environments, TEST_ENV);
        assert!(!result.is_empty());
    }

    #[test]
    fn test_format_dependency_with_status_installed() {
        let dep = DependencyStatus {
            name: "git".to_string(),
            status: EnvironmentStatus::Installed,
        };
        let result = format_dependency_with_status(&Name::new(&dep.name), &dep.status, 0);
        assert!(result.starts_with("git: "));
        assert!(result.contains("Installed"));
    }

    #[test]
    fn test_format_dependency_with_status_not_installed() {
        let dep = DependencyStatus {
            name: "curl".to_string(),
            status: EnvironmentStatus::NotInstalled { exit_code: Some(1) },
        };
        let result = format_dependency_with_status(&Name::new(&dep.name), &dep.status, 0);
        assert!(result.starts_with("curl: "));
        assert!(result.contains("Not installed"));
    }

    // A dependency no spec answers to, and one whose spec answered and could
    // not be loaded, each print the error that says which.
    #[test]
    fn test_format_dependency_with_status_unknown() {
        use selfie::package::event::UnknownStatus;
        use selfie::package::port::{PackageError, PackageRepoError};

        let missing = DependencyStatus {
            name: "missing".to_string(),
            status: EnvironmentStatus::Unknown(UnknownStatus::LookupFailed(
                PackageRepoError::from(PackageError::PackageNotFound {
                    name: "missing".to_string(),
                    packages_path: "/packages".into(),
                    files_examined: 0,
                    search_patterns: Vec::new(),
                    declared_by: Vec::new(),
                })
                .into_lookup_failure()
                .expect("a lookup returns this error"),
            )),
        };
        let result = format_dependency_with_status(&Name::new(&missing.name), &missing.status, 0);
        let result = console::strip_ansi_codes(&result);
        assert!(result.starts_with("missing: "), "{result}");
        assert!(
            result.contains("Unknown: Package `missing` not found in path /packages"),
            "{result}"
        );

        let source = selfie::yaml::parse::<selfie::package::Package>("name: broken\nx: {oops\n")
            .expect_err("the fixture must not parse");
        let broken = DependencyStatus {
            name: "broken".to_string(),
            status: EnvironmentStatus::Unknown(UnknownStatus::LookupFailed(
                PackageRepoError::from(PackageError::ParseError {
                    name: "broken".to_string(),
                    packages_path: "/packages".into(),
                    failed_file: "/packages/broken.yml".into(),
                    cause: selfie::package::port::PackageParseError::new(
                        "/packages/broken.yml",
                        selfie::package::port::PackageParseKind::Yaml { cause: source },
                    ),
                })
                .into_lookup_failure()
                .expect("a lookup returns this error"),
            )),
        };
        let result = format_dependency_with_status(&Name::new(&broken.name), &broken.status, 0);
        let result = console::strip_ansi_codes(&result);
        assert!(result.starts_with("broken: Unknown: "), "{result}");
        assert!(result.contains("/packages/broken.yml"), "{result}");
    }
}
