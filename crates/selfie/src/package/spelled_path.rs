//! A path as a package file spells it.

use std::{borrow::Cow, path::Path};

/// A dotfile entry's `source` or `target`, as its package file spells it: a
/// target's `~` is not expanded, and a source is relative to the file's directory.
///
/// Whoever wrote the file chose it, so it may hold a line break or a character
/// that does not show. It has no `Display` and is not text, so a sentence names it
/// only as a path, which each adapter shows in its own way:
///
/// ```
/// use selfie::package::DotfileEntry;
/// use std::{borrow::Cow, path::Path};
///
/// let entry = DotfileEntry::new("bat/config", "~/.config/bat");
/// let path: Cow<'_, Path> = entry.target().into();
/// assert_eq!(path, Path::new("~/.config/bat"));
/// ```
///
/// ```compile_fail
/// use selfie::package::DotfileEntry;
/// use std::{borrow::Cow, path::Path};
///
/// let entry = DotfileEntry::new("bat/config", "~/.config/bat");
/// let text: Cow<'_, str> = entry.target().into();
/// ```
///
/// ```compile_fail
/// use selfie::package::DotfileEntry;
///
/// let entry = DotfileEntry::new("bat/config", "~/.config/bat");
/// let text = format!("{}", entry.target());
/// ```
///
/// [`as_written`](Self::as_written) gives the raw text, for expanding the path or
/// for an event field that holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpelledPath<'a>(&'a str);

impl<'a> SpelledPath<'a> {
    /// `path` as a package file spells it.
    #[must_use]
    pub const fn new(path: &'a str) -> Self {
        Self(path)
    }

    /// The raw text. Do not put it in a sentence, which would show what it holds
    /// unescaped.
    #[must_use]
    pub const fn as_written(self) -> &'a str {
        self.0
    }

    /// The path, unexpanded.
    #[must_use]
    pub fn as_path(self) -> &'a Path {
        Path::new(self.0)
    }
}

// What a sentence's path part is made from.
impl<'a> From<SpelledPath<'a>> for Cow<'a, Path> {
    fn from(path: SpelledPath<'a>) -> Self {
        path.as_path().into()
    }
}
