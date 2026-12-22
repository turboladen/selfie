//! Unified diff generation for config conflict display.
//!
//! When a config file has diverged on both the source and target sides, selfie
//! shows the user a diff so they can understand the conflict before deciding
//! what to do. This module wraps the [`similar`] crate's line-level diff engine
//! with selfie-specific labeling conventions (source path vs target path).

use similar::TextDiff;

/// Produce a unified diff between two strings, labeled with source/target paths.
///
/// Each label is kept to its header line: a line break in it is written as
/// `\n` or `\r`.
pub fn unified_diff(old: &str, new: &str, old_label: &str, new_label: &str) -> String {
    let diff = TextDiff::from_lines(old, new);
    let mut output = String::new();

    if diff.ratio() == 1.0 {
        return output; // Identical
    }

    // A path may hold a line break. Written raw, the rest of the label would
    // become a line of its own, which a reader of the diff takes for a hunk or
    // content line.
    let one_line = |label: &str| label.replace('\r', "\\r").replace('\n', "\\n");
    output.push_str(&format!("--- {}\n", one_line(old_label)));
    output.push_str(&format!("+++ {}\n", one_line(new_label)));

    for hunk in diff.unified_diff().context_radius(3).iter_hunks() {
        output.push_str(&hunk.to_string());
    }

    output
}

/// One line of a unified diff, without its line break.
#[derive(Debug, PartialEq, Eq)]
pub enum DiffLine<'a> {
    /// The old file's name, without the `--- ` before it.
    OldFile(&'a str),
    /// The new file's name, without the `+++ ` before it.
    NewFile(&'a str),
    /// A hunk header, whole.
    Hunk(&'a str),
    /// A removed line, its `-` included.
    Removed(&'a str),
    /// An added line, its `+` included.
    Added(&'a str),
    /// Any other line, whole.
    Context(&'a str),
}

impl<'a> DiffLine<'a> {
    /// The line as the text it marks and what the diff itself wrote before that.
    /// A hunk header is all the diff's own.
    pub(crate) fn split_marker(&self) -> (&'a str, &'a str) {
        match *self {
            Self::OldFile(name) => ("--- ", name),
            Self::NewFile(name) => ("+++ ", name),
            Self::Hunk(line) => (line, ""),
            Self::Removed(line) | Self::Added(line) => line.split_at(1),
            Self::Context(line) => line.split_at(usize::from(line.starts_with(' '))),
        }
    }
}

/// The lines of `diff`, a unified diff, classified.
// Classified by where a line stands as well as by how it starts. Only lines before
// the first hunk can name a file: after it, a removed line whose content starts
// `-- ` reads `--- `, and an added one starting `++ ` reads `+++ `, and both are
// content.
pub fn diff_lines(diff: &str) -> impl Iterator<Item = DiffLine<'_>> {
    let mut in_hunks = false;
    diff.lines().map(move |line| {
        if is_hunk_header(line) {
            in_hunks = true;
            return DiffLine::Hunk(line);
        }
        if !in_hunks {
            if let Some(rest) = line.strip_prefix("--- ") {
                return DiffLine::OldFile(rest);
            }
            if let Some(rest) = line.strip_prefix("+++ ") {
                return DiffLine::NewFile(rest);
            }
        }
        if line.starts_with('-') {
            DiffLine::Removed(line)
        } else if line.starts_with('+') {
            DiffLine::Added(line)
        } else {
            DiffLine::Context(line)
        }
    })
}

// Nothing but line numbers after the `@@`. The redaction of a diff leaves a header
// alone, so a line that only starts like one must not pass for one.
fn is_hunk_header(line: &str) -> bool {
    line.starts_with("@@ ")
        && line
            .chars()
            .all(|c| c.is_ascii_digit() || " @+-,".contains(c))
}

/// How many lines `content` holds, for a conflict whose content is not shown.
pub(super) fn line_count(content: &[u8]) -> usize {
    // Each piece `split_inclusive` yields is one line with its newline, so a
    // trailing newline ends a line rather than starting one, as `wc -l` counts. An
    // unterminated last line is a piece too, which `wc -l` would drop: "0 lines" for
    // content that is not empty would read as an empty file.
    content.split_inclusive(|&byte| byte == b'\n').count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_identical_files_produce_no_diff() {
        let diff = unified_diff("hello\nworld\n", "hello\nworld\n", "source", "target");
        assert!(diff.is_empty() || diff.trim().is_empty());
    }

    #[test]
    fn test_different_files_produce_diff() {
        let diff = unified_diff("hello\nworld\n", "hello\nearth\n", "source", "target");
        assert!(diff.contains("-world"));
        assert!(diff.contains("+earth"));
    }

    // A label holding a line break stays on its header line.
    #[test]
    fn a_label_holding_a_line_break_stays_on_its_line() {
        let diff = unified_diff("a\n", "b\n", "~/.a\n@@ -9 +9 @@", "src\r\nx");

        let lines: Vec<&str> = diff.lines().collect();
        assert_eq!(lines[0], "--- ~/.a\\n@@ -9 +9 @@");
        assert_eq!(lines[1], "+++ src\\r\\nx");
        assert_eq!(lines[2], "@@ -1 +1 @@");
    }

    // A content line that starts like a file header is content once the first
    // hunk has begun.
    #[test]
    fn a_diff_names_files_only_before_its_first_hunk() {
        let diff = "--- a\n+++ b\n@@ -1 +1 @@\n--- gone\n+++ added\n x\n";

        let lines: Vec<DiffLine<'_>> = diff_lines(diff).collect();

        assert_eq!(
            lines,
            [
                DiffLine::OldFile("a"),
                DiffLine::NewFile("b"),
                DiffLine::Hunk("@@ -1 +1 @@"),
                DiffLine::Removed("--- gone"),
                DiffLine::Added("+++ added"),
                DiffLine::Context(" x"),
            ]
        );
    }

    #[test]
    fn test_diff_includes_file_labels() {
        let diff = unified_diff("a\n", "b\n", "repo/file.txt", "~/.config/file.txt");
        assert!(diff.contains("repo/file.txt"));
        assert!(diff.contains("~/.config/file.txt"));
    }
}
