//! Git status formatting for tables and status displays
//!
//! Provides short (for list tables) and long (for info displays) formatted
//! representations of git file status, following the pattern in `status_style.rs`.

use crate::status_style::styled_text;
use crate::terminal_text::{Shown, lit};
use selfie::package::git::GitFileStatus;

/// Format git status as a short indicator for list table columns.
///
/// Returns single-character or short indicators:
/// - Clean → `✓`
/// - Modified → `M`
/// - Staged → `S`
/// - StagedAndModified → `SM`
/// - Untracked → `?`
/// - NotInRepo → `--`
pub(crate) fn format_git_status_short(status: &GitFileStatus) -> Shown {
    match status {
        GitFileStatus::Clean => styled_text(lit!("✓"), |s| s.dim().green()),
        GitFileStatus::Modified => styled_text(lit!("M"), |s| s.yellow()),
        GitFileStatus::Staged => styled_text(lit!("S"), |s| s.green()),
        GitFileStatus::StagedAndModified => styled_text(lit!("SM"), |s| s.yellow()),
        GitFileStatus::Untracked => styled_text(lit!("?"), |s| s.red()),
        GitFileStatus::NotInRepo => styled_text(lit!("--"), |s| s.dim()),
    }
}

/// Format git status as a descriptive label for info table rows.
///
/// Returns full descriptions like "Modified (unstaged)", "Staged", etc.
pub(crate) fn format_git_status_long(status: &GitFileStatus) -> Shown {
    match status {
        GitFileStatus::Clean => styled_text(lit!("Clean"), |s| s.dim().green()),
        GitFileStatus::Modified => styled_text(lit!("Modified (unstaged)"), |s| s.yellow()),
        GitFileStatus::Staged => styled_text(lit!("Staged"), |s| s.green()),
        GitFileStatus::StagedAndModified => styled_text(lit!("Staged + Modified"), |s| s.yellow()),
        GitFileStatus::Untracked => styled_text(lit!("Untracked"), |s| s.red()),
        GitFileStatus::NotInRepo => styled_text(lit!("Not in repo"), |s| s.dim()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The words each status prints once its styling is stripped.
    const STATUSES: [(GitFileStatus, &str, &str); 6] = [
        (GitFileStatus::Clean, "✓", "Clean"),
        (GitFileStatus::Modified, "M", "Modified (unstaged)"),
        (GitFileStatus::Staged, "S", "Staged"),
        (GitFileStatus::StagedAndModified, "SM", "Staged + Modified"),
        (GitFileStatus::Untracked, "?", "Untracked"),
        (GitFileStatus::NotInRepo, "--", "Not in repo"),
    ];

    #[test]
    fn each_status_reads_as_its_words() {
        for (status, short, long) in &STATUSES {
            let shown_short = format_git_status_short(status);
            let shown_long = format_git_status_long(status);
            assert_eq!(console::strip_ansi_codes(&shown_short), *short);
            assert_eq!(console::strip_ansi_codes(&shown_long), *long);
        }
    }

    // Every status carries its styling; the printer removes it for a stream
    // without colors.
    #[test]
    fn each_status_is_painted() {
        for (status, _, _) in &STATUSES {
            let short = format_git_status_short(status);
            let long = format_git_status_long(status);
            assert!(short.contains("\x1b["), "{status:?}: {short}");
            assert!(long.contains("\x1b["), "{status:?}: {long}");
        }
    }
}
