//! Static status formatting for tables and status indicators
//!
//! Pure formatting functions that produce styled text strings for use in
//! table cells and status displays. No spinner or progress bar dependency.

use crate::formatters::comma_joined;
use crate::terminal_text::{DisplayPath, Literal, Name, Paint, Shown, lit, shown, width};
use selfie::package::{
    event::EnvironmentStatus,
    installer::{InstalledBy, InstalledFrom, Installer},
};

/// Holds a status in the parts its line is built from: a fixed label, with a
/// marker before it when it has one, and any free text after it.
// The label is a `Literal`, so free text can only be the tail, which
// `label_width` leaves out.
pub(crate) struct StatusText {
    marker: Option<Literal>,
    label: Literal,
    tail: Option<Shown>,
    paint: Paint,
}

impl StatusText {
    /// Returns the text of an environment's or a dependency's status.
    pub(crate) fn of(status: &EnvironmentStatus) -> Self {
        match status {
            EnvironmentStatus::Installed => {
                Self::marked(lit!("✓"), lit!("Installed"), |s| s.green())
            }
            EnvironmentStatus::NotInstalled { exit_code } => Self::not_installed(*exit_code),
            EnvironmentStatus::Unknown(reason) => Self {
                marker: None,
                label: lit!("Unknown:"),
                tail: Some(crate::received::unknown_status(reason)),
                paint: |s| s.yellow().italic(),
            },
        }
    }

    /// Returns "Not installed", followed by the shell's diagnosis when the
    /// check's exit code names one.
    fn not_installed(exit_code: Option<i32>) -> Self {
        let diagnosis = selfie::package::event::ShellDiagnosis::of_exit_code(exit_code);
        Self {
            tail: diagnosis.map(|diagnosis| shown!("({})", crate::received::composed(&diagnosis))),
            ..Self::marked(lit!("✗"), lit!("Not installed"), |s| s.cyan())
        }
    }

    fn marked(marker: Literal, label: Literal, paint: Paint) -> Self {
        Self {
            marker: Some(marker),
            label,
            tail: None,
            paint,
        }
    }

    /// Returns the terminal columns the marker and the label take. The tail is
    /// prose that wraps wherever it starts, so a column of statuses needs room
    /// for this much alone.
    pub(crate) fn label_width(&self) -> usize {
        self.marker.map_or(0, |marker| width(&marker) + 1) + width(&self.label)
    }

    /// Returns the whole status, styled after its marker. The printer removes
    /// the styling on a stream without colors.
    pub(crate) fn shown(self) -> Shown {
        match self.marker {
            Some(marker) => shown!("{} {}", marker, self.unmarked()),
            None => self.unmarked(),
        }
    }

    /// Returns the whole status without its marker, styled.
    fn unmarked(self) -> Shown {
        // The tail ends its line, so a note after it lands under it.
        match self.tail {
            Some(tail) => shown!("{} {}", self.label, tail),
            None => self.label.into(),
        }
        .painted(self.paint)
    }
}

/// Returns a status indicator: `marker`, then `label` styled by `paint`.
fn format_status_indicator(marker: Literal, label: Literal, paint: Paint) -> Shown {
    StatusText::marked(marker, label, paint).shown()
}

/// Format an "installed" status indicator
pub(crate) fn format_installed() -> Shown {
    StatusText::of(&EnvironmentStatus::Installed).shown()
}

/// Format a "valid" status indicator (for validation results)
pub(crate) fn format_valid() -> Shown {
    format_status_indicator(lit!("✓"), lit!("Valid"), |s| s.green())
}

/// Format a "not installed" status indicator for a check that exited
/// `exit_code`.
pub(crate) fn format_not_installed(exit_code: Option<i32>) -> Shown {
    StatusText::not_installed(exit_code).shown()
}

/// Format a status check error indicator
pub(crate) fn format_status_error() -> Shown {
    format_status_indicator(lit!("✗"), lit!("Error"), |s| s.red())
}

/// Format a "clean" installed-by status indicator
pub(crate) fn format_installed_by_clean() -> Shown {
    format_status_indicator(lit!("✓"), lit!("Clean"), |s| s.green())
}

/// Format a "conflicts detected" installed-by status indicator
pub(crate) fn format_installed_by_conflicts() -> Shown {
    format_status_indicator(lit!("⚠"), lit!("Conflicts Detected"), |s| s.yellow())
}

/// Format a "no installed-by command" status indicator
pub(crate) fn format_no_installed_by_command() -> Shown {
    format_status_indicator(lit!("⚠"), lit!("No installed-by command"), |s| s.yellow())
}

/// The status cell of a `package list` row: a few words, styled, with no
/// marker. The row's marker cell is separate.
pub(crate) fn format_list_status(status: &EnvironmentStatus) -> Shown {
    use selfie::package::event::{CheckFailure, UnknownStatus};
    match status {
        EnvironmentStatus::Installed => styled_text(lit!("Installed"), |s| s.green()),
        EnvironmentStatus::NotInstalled { exit_code } => {
            StatusText::not_installed(*exit_code).unmarked()
        }
        EnvironmentStatus::Unknown(UnknownStatus::NoCheckCommand) => {
            styled_text(lit!("No check"), |s| s.yellow())
        }
        EnvironmentStatus::Unknown(UnknownStatus::NotInEnvironment) => {
            styled_text(lit!("N/A"), |s| s.dim())
        }
        EnvironmentStatus::Unknown(UnknownStatus::CheckFailed(CheckFailure::Canceled {
            ..
        })) => styled_text(lit!("Canceled"), |s| s.yellow()),
        EnvironmentStatus::Unknown(UnknownStatus::CheckFailed(CheckFailure::TimedOut(
            timed_out,
        ))) => styled_text(crate::received::composed(timed_out), |s| s.red()),
        EnvironmentStatus::Unknown(reason) => {
            let msg = shown!("Error: {}", crate::received::unknown_status(reason));
            styled_text(msg, |s| s.red())
        }
    }
}

/// An installer's label, or the folder of a program selfie cannot place.
fn installed_from(place: &InstalledFrom) -> Shown {
    match place {
        InstalledFrom::Installer(installer) => shown!("{}", Name::new(installer.label())),
        InstalledFrom::Elsewhere(path) => shown!("{}", DisplayPath::of(path)),
    }
}

/// The lines of a `package status` card that say where the package was
/// installed from. `None` when no program of it was found.
pub(crate) fn installed_by_lines(installed_by: &InstalledBy) -> Option<Vec<Shown>> {
    let installation = match installed_by {
        InstalledBy::NothingFound => return None,
        InstalledBy::Unknown(failure) => {
            let reason = shown!("Unknown: {}", crate::received::composed(failure));
            return Some(vec![reason.painted(|s| s.yellow().italic())]);
        }
        InstalledBy::Found(installation) => installation,
    };

    let mut lines = Vec::new();
    if installation.is_conflict() {
        let expected = installation.expected().iter().copied();
        let expected: Vec<Name> = expected.map(Installer::label).map(Name::new).collect();
        let found = installation
            .programs()
            .iter()
            .filter(|program| !program.from.is_empty());
        let named = installation.programs().len() > 1;
        for program in found {
            let from = comma_joined(program.from.iter().map(installed_from));
            let line = if named {
                shown!("{}: {}", Name::new(&program.name), from)
            } else {
                from
            };
            lines.push(shown!("⚠ {}", line).painted(|s| s.yellow()));
        }
        if !expected.is_empty() {
            lines.push(shown!("(expected {})", comma_joined(expected)));
        }
    } else {
        let from = installation.from().into_iter().map(installed_from);
        lines.push(comma_joined(from));
    }
    let missing: Vec<Name> = installation
        .programs()
        .iter()
        .filter(|program| program.from.is_empty())
        .map(|program| Name::new(&program.name))
        .collect();
    if !missing.is_empty() {
        lines.push(shown!("(not found: {})", comma_joined(missing)));
    }
    Some(lines)
}

/// The installer cell of a `package list` row.
pub(crate) fn format_list_installed_by(installed_by: &InstalledBy) -> Shown {
    match installed_by {
        InstalledBy::NothingFound => styled_text(lit!("-"), |s| s.dim()),
        InstalledBy::Unknown(_) => styled_text(lit!("Unknown"), |s| s.yellow()),
        InstalledBy::Found(installation) => {
            let from = comma_joined(installation.from().into_iter().map(installed_from));
            if installation.is_conflict() {
                shown!("⚠ {}", from).painted(|s| s.yellow())
            } else {
                from
            }
        }
    }
}

/// `text` styled by `paint`.
pub(crate) fn styled_text(text: impl Into<Shown>, paint: Paint) -> Shown {
    text.into().painted(paint)
}

#[cfg(test)]
mod tests {
    use super::*;

    // A check that timed out on a long command shows a bounded sentence in its
    // status cell, though the cell unwraps the timeout to print it.
    #[test]
    fn a_timed_out_check_status_is_bounded() {
        use selfie::commands::runner::TimedOut;
        use selfie::package::event::{CheckFailure, EnvironmentStatus, UnknownStatus};

        let long = "Z".repeat(30_000);
        let status = EnvironmentStatus::Unknown(UnknownStatus::CheckFailed(
            CheckFailure::TimedOut(TimedOut::new(
                long,
                std::time::Duration::from_secs(1),
                selfie::commands::runner::TimeLimit::Total,
            )),
        ));

        let cell = format_list_status(&status);

        assert!(cell.contains("bytes elided"), "{}", &cell[..80]);
        assert!(cell.matches('Z').count() < 3_000, "{}", &cell[..80]);
    }

    // A not-installed row names the shell's diagnosis for 127 and 126, and an
    // ordinary exit code, or none, adds nothing. Both renderers that show a
    // status word it the same way.
    #[test]
    fn a_not_installed_status_names_the_shells_diagnosis() {
        use selfie::package::event::EnvironmentStatus;

        let cases = [
            (
                Some(127),
                "Not installed (command not found, exit code 127)",
            ),
            (
                Some(126),
                "Not installed (command not executable, exit code 126)",
            ),
            (Some(1), "Not installed"),
            (Some(128), "Not installed"),
            (None, "Not installed"),
        ];
        for (exit_code, expected) in cases {
            let status = EnvironmentStatus::NotInstalled { exit_code };
            assert_eq!(
                console::strip_ansi_codes(&format_list_status(&status)),
                expected,
                "{exit_code:?}"
            );
            assert_eq!(
                console::strip_ansi_codes(&StatusText::of(&status).shown()),
                format!("✗ {expected}"),
                "{exit_code:?}"
            );
        }
    }

    #[test]
    fn test_format_installed() {
        let result = format_installed();
        assert!(result.contains("Installed"));
        assert!(result.contains("✓"));
    }

    #[test]
    fn test_format_not_installed() {
        let result = format_not_installed(None);
        assert!(result.contains("Not installed"));
        assert!(result.contains("✗"));
    }

    #[test]
    fn test_format_status_error() {
        let result = format_status_error();
        assert!(result.contains("Error"));
    }

    #[test]
    fn test_format_valid() {
        let result = format_valid();
        assert!(result.contains("Valid"));
        assert!(result.contains("✓"));
    }

    #[test]
    fn test_format_installed_by_clean() {
        let result = format_installed_by_clean();
        assert!(result.contains("Clean"));
        assert!(result.contains("✓"));
    }

    #[test]
    fn test_format_installed_by_conflicts() {
        let result = format_installed_by_conflicts();
        assert!(result.contains("Conflicts Detected"));
        assert!(result.contains("⚠"));
    }

    #[test]
    fn test_format_no_installed_by_command() {
        let result = format_no_installed_by_command();
        assert!(result.contains("No installed-by command"));
        assert!(result.contains("⚠"));
    }

    // Every status carries its styling; the printer removes it for a stream
    // without colors.
    #[test]
    fn each_status_is_painted() {
        use selfie::package::event::{EnvironmentStatus, UnknownStatus};

        let statuses = [
            format_installed(),
            format_valid(),
            format_not_installed(None),
            format_not_installed(Some(127)),
            format_status_error(),
            format_installed_by_clean(),
            format_installed_by_conflicts(),
            format_no_installed_by_command(),
            format_list_status(&EnvironmentStatus::Installed),
            format_list_status(&EnvironmentStatus::NotInstalled { exit_code: None }),
            format_list_status(&EnvironmentStatus::Unknown(UnknownStatus::NoCheckCommand)),
            format_list_status(&EnvironmentStatus::Unknown(UnknownStatus::NotInEnvironment)),
        ];
        for status in &statuses {
            assert!(status.contains("\x1b["), "{status}");
        }
    }
}
