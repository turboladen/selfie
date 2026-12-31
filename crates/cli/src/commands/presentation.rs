//! How commands lay out what they print: tables, field styling, and the
//! report for a package that does not support the current environment.

use selfie::parts::GlobalOptions;

use crate::formatters::selfie_command;
use crate::terminal_text::{Literal, Name, Paint, Shown, Word, lit, noted, shown};

use crate::display_manager::{DisplayManager, INDENT};
use crate::tables::SafeTable;

/// The package command a report is about.
#[derive(Clone, Copy)]
pub(crate) enum PackageCommand {
    Install,
    Check,
}

impl PackageCommand {
    /// Returns the command's name, as `selfie package` takes it.
    pub(crate) fn word(self) -> Literal {
        match self {
            Self::Install => lit!("install"),
            Self::Check => lit!("check"),
        }
    }
}

/// How a table row turned out, which decides its marker.
pub(crate) enum RowResult {
    Success,
    Failure,
    Warning,
}

impl From<selfie::package::event::Outcome> for RowResult {
    /// The marker for a row whose operation ended with `outcome`.
    fn from(outcome: selfie::package::event::Outcome) -> Self {
        use selfie::package::event::Outcome;
        match outcome {
            Outcome::Clean => Self::Success,
            Outcome::Found => Self::Warning,
            Outcome::Failed => Self::Failure,
        }
    }
}

/// The color of a row that turned out as `result`.
fn row_color(result: &RowResult) -> Paint {
    match result {
        RowResult::Success => |s| s.green(),
        RowResult::Warning => |s| s.yellow(),
        RowResult::Failure => |s| s.red(),
    }
}

/// `text` in the color of a row that turned out as `result`.
pub(crate) fn paint_row_text(text: impl Into<Shown>, result: &RowResult) -> Shown {
    crate::status_style::styled_text(text, row_color(result))
}

/// The marker cell for a row.
pub(crate) fn row_marker(result: &RowResult) -> Shown {
    let marker = match result {
        RowResult::Success => lit!("✓"),
        RowResult::Warning => lit!("⚠"),
        RowResult::Failure => lit!("✗"),
    };
    let color = row_color(result);
    Shown::from(marker).painted(color).painted(|s| s.bold())
}

/// Environment names in the order given, with the current environment marked `*`.
pub(crate) fn format_environment_names(
    environments: &[String],
    current_environment: &str,
) -> Shown {
    let names = environments.iter().map(|env_name| {
        if env_name == current_environment {
            shown!("*{}", Name::new(env_name)).painted(|s| s.bold().green())
        } else {
            Shown::from(Name::new(env_name)).painted(|s| s.dim().green())
        }
    });
    crate::formatters::comma_joined(names)
}

/// Display environment error with available environments for a specific package
pub(crate) fn display_environment_summary(
    package_name: &str,
    current_environment: &str,
    available_environments: &[String],
    display: &DisplayManager,
    command: PackageCommand,
) {
    if available_environments.is_empty() {
        display_generic_environment_suggestion(package_name, current_environment, display, command);
    } else {
        display.print_error(shown!(
            "Package '{}' doesn't support environment '{}'.",
            Name::new(package_name),
            Name::new(current_environment)
        ));
        display.print_note(shown!("{}Available environments for this package:", INDENT));

        let mut table = SafeTable::new();
        // Printed on stderr, so sized to the terminal stderr is on.
        table.use_stderr();
        table.set_header([lit!("Environment")]);

        // The current environment is never among them: its absence is the error.
        for env in available_environments {
            table.add_row([Name::new(env)]);
        }

        display.print_note(shown!("{}", table));

        display.print_suggestion(in_another_environment(
            command,
            display.global_options(),
            |command| shown!("{} with one of the environments above", command),
        ));
    }
}

/// Report that `package_name` has no `command` command in `environment`,
/// naming the environments that have one (stderr).
pub(crate) fn display_missing_command(
    display: &DisplayManager,
    command: PackageCommand,
    package_name: &str,
    environment: &str,
    others: &[String],
) {
    display.print_error(shown!(
        "No {} command defined for '{}' in environment '{}'.",
        command.word(),
        Name::new(package_name),
        Name::new(environment)
    ));
    if !others.is_empty() {
        display.print_note(shown!(
            "Environments with {} commands: {}",
            command.word(),
            crate::formatters::comma_joined(others.iter().map(|other| Name::new(other)))
        ));
    }
}

/// Display generic environment suggestion when specific environment info is not available
pub(crate) fn display_generic_environment_suggestion(
    package_name: &str,
    current_environment: &str,
    display: &DisplayManager,
    command: PackageCommand,
) {
    display.print_error(shown!(
        "Package '{}' doesn't support environment '{}'.",
        Name::new(package_name),
        Name::new(current_environment)
    ));
    display.print_note(shown!("{}Try one of these options:", INDENT));
    display.print_note(in_another_environment(
        command,
        display.global_options(),
        |line| {
            shown!(
                "{}• {} to {} with a different environment",
                INDENT,
                line,
                command.word()
            )
        },
    ));
    display.print_note(with_placeholders(
        display.global_options(),
        lit!("spec info"),
        [lit!("<package>")],
        |line| {
            shown!(
                "{}• {} to see which environments this package supports",
                INDENT,
                line
            )
        },
    ));
}

// `sentence` of `command` with a placeholder for its environment and its package.
// The options it repeats leave the environment out, since naming another is the
// advice.
fn in_another_environment(
    command: PackageCommand,
    options: &GlobalOptions,
    sentence: impl FnOnce(Shown) -> Shown,
) -> Shown {
    with_placeholders(
        &options.without_environment(),
        lit!("package"),
        [command.word(), lit!("--environment <env> <package>")],
        sentence,
    )
}

// `sentence` of the selfie command of `subcommand` and `words`, which are its flags
// and its placeholders, in the color of a command to try, then the command's note.
fn with_placeholders<const N: usize>(
    options: &GlobalOptions,
    subcommand: Literal,
    words: [Literal; N],
    sentence: impl FnOnce(Shown) -> Shown,
) -> Shown {
    let command = selfie_command(options, subcommand, words.map(Word::Literal))
        .expect("selfie's words hold no NUL");
    let painted = shown!("{}", command).painted(|s| s.yellow());
    noted(sentence(painted), &command)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The note on a repeated option that shows escaped goes under the finished
    // sentence, so no word of the sentence reads as part of the command.
    #[test]
    fn a_suggestion_ends_before_the_note_on_its_command() {
        let options = GlobalOptions::repeating(&selfie::config::Overrides {
            package_directory: Some("/x/a\u{A0}b".into()),
            ..Default::default()
        })
        .unwrap();
        let display = DisplayManager::new(false).with_global_options(options);

        for others in [&["other".to_string()][..], &[]] {
            display_environment_summary("app", "prod", others, &display, PackageCommand::Check);
        }

        let printed = display.printed();
        let notes: Vec<&str> = printed
            .iter()
            .flat_map(|(_, text)| text.lines())
            .filter(|line| line.contains("Escaped: "))
            .collect();
        assert_eq!(notes.len(), 3, "{printed:?}");
        for note in notes {
            assert!(note.ends_with("<package>"), "{note}");
        }
    }

    // Each word a report names is a `selfie package` subcommand, so the enum
    // cannot drift from the CLI. The match fails to compile when a variant is
    // added without a row here.
    #[test]
    fn each_package_command_word_is_a_subcommand() {
        use clap::CommandFactory;

        let cli = crate::cli::ClapCli::command();
        let package = cli
            .find_subcommand("package")
            .expect("selfie has a package command");
        for command in [PackageCommand::Install, PackageCommand::Check] {
            match command {
                PackageCommand::Install | PackageCommand::Check => {}
            }
            let word = command.word().as_str();
            assert!(package.find_subcommand(word).is_some(), "{word}");
        }
    }

    // An environment the package does not support is a failure, so every line
    // explaining it, the table and the suggestion included, is on stderr.
    #[test]
    fn an_environment_summary_is_all_on_stderr() {
        use crate::display_manager::Channel;

        let display = DisplayManager::new(false);

        display_environment_summary(
            "bat",
            "test",
            &["macos".to_string(), "linux".to_string()],
            &display,
            PackageCommand::Check,
        );

        let printed = display.printed();
        assert!(printed.len() > 3, "{printed:?}");
        assert!(
            printed.iter().all(|(stream, _)| *stream == Channel::Stderr),
            "{printed:?}"
        );
        assert!(
            printed
                .iter()
                .any(|(_, line)| line.contains("doesn't support environment 'test'")),
            "{printed:?}"
        );
    }

    // The generic form, for a package that lists no environments, as well.
    #[test]
    fn a_generic_environment_suggestion_is_all_on_stderr() {
        use crate::display_manager::Channel;

        let display = DisplayManager::new(false);

        display_generic_environment_suggestion("bat", "test", &display, PackageCommand::Check);

        let printed = display.printed();
        assert!(printed.len() > 2, "{printed:?}");
        assert!(
            printed.iter().all(|(stream, _)| *stream == Channel::Stderr),
            "{printed:?}"
        );
    }

    // The library orders the names, so the table keeps the order it is given.
    #[test]
    fn the_environment_summary_keeps_the_order_it_is_given() {
        let display = DisplayManager::new(false);

        display_environment_summary(
            "tool",
            "work",
            &["zeta".to_string(), "alpha".to_string()],
            &display,
            PackageCommand::Install,
        );

        let printed: String = display
            .printed()
            .into_iter()
            .map(|(_, line)| line)
            .collect::<Vec<_>>()
            .join("\n");
        let zeta = printed.find("zeta").expect("zeta listed");
        let alpha = printed.find("alpha").expect("alpha listed");
        assert!(zeta < alpha, "{printed}");
    }

    #[test]
    fn test_format_environment_names() {
        // Test environment name formatting without filesystem operations
        let environments = vec!["test".to_string(), "production".to_string()];

        let result = format_environment_names(&environments, "test");

        // Just test that it doesn't panic and returns something
        assert!(!result.is_empty());
        assert!(result.contains("test"));
    }

    // The spec file's order, on every surface: the same file must not list its
    // environments one way here and another way in the MCP server's answer. The
    // current environment is marked where it stands, not moved to the front.
    #[test]
    fn test_format_environment_names_ordering() {
        let environments = vec!["zeta".to_string(), "alpha".to_string(), "mid".to_string()];

        let result = format_environment_names(&environments, "mid");

        assert_eq!(console::strip_ansi_codes(&result), "zeta, alpha, *mid");
    }

    #[test]
    fn test_format_environment_names_single_environment() {
        let environments = vec!["macos-work".to_string()];
        let result = format_environment_names(&environments, "macos-work");

        assert_eq!(console::strip_ansi_codes(&result), "*macos-work");
    }

    #[test]
    fn test_format_environment_names_current_not_present() {
        let environments = vec!["arch-home".to_string(), "ubuntu-server".to_string()];
        let result = format_environment_names(&environments, "macos-work");

        // Should not contain asterisk since current environment is not in the list
        assert!(!result.contains('*'));
        assert_eq!(
            console::strip_ansi_codes(&result),
            "arch-home, ubuntu-server"
        );
    }
}
