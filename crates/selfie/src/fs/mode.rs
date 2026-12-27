//! A file's permission bits, as a spec writes them.

use std::{path::Path, str::FromStr};

use super::{
    filesystem::{ExecuteBits, FileSystem, OwnerExecute},
    target::repository_path,
};
use crate::parts::{Composed, Message, Parts, display_from_parts};

const PERMISSION_BITS: u32 = 0o777;
const OWNER_READ: u32 = 0o400;
const OWNER_EXECUTE: u32 = 0o100;
const NOT_OWNER: u32 = 0o077;
const READ_AND_WRITE: u32 = 0o666;

/// The read, write and execute bits of a file for its owner, group and others.
///
/// Holds no setuid, setgid or sticky bit. Reads from and displays as octal
/// digits, such as `0600`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMode(u32);

impl FileMode {
    /// The permission bits of `mode`, dropping every other bit it holds, such as
    /// the file type a `stat` answers with.
    #[must_use]
    pub fn of_bits(mode: u32) -> Self {
        Self(mode & PERMISSION_BITS)
    }

    /// The bits, as `chmod` takes them.
    #[must_use]
    pub fn bits(self) -> u32 {
        self.0
    }

    /// The permissions that both modes give.
    #[must_use]
    pub fn common(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Whether the mode gives its group and others nothing.
    #[must_use]
    pub fn is_private(self) -> bool {
        self.0 & NOT_OWNER == 0
    }

    /// Whether the owner may read the file.
    #[must_use]
    pub fn is_owner_readable(self) -> bool {
        self.0 & OWNER_READ != 0
    }

    /// Whether the owner may execute the file.
    #[must_use]
    pub fn is_executable(self) -> bool {
        self.0 & OWNER_EXECUTE != 0
    }
}

/// The mode of the regular file `path` in the repository resolves to, or `None` when it
/// resolves to none or cannot be looked at.
// A repository may hold a file as a link. `target_mode` refuses one, so the path is
// resolved first.
pub(crate) fn repository_file_mode<F: FileSystem + ?Sized>(
    filesystem: &F,
    path: &Path,
) -> Option<FileMode> {
    filesystem.execute_bits(path)?;
    let resolved = filesystem.canonicalize(path).ok()?;
    filesystem.target_mode(&repository_path(&resolved)).ok()
}

/// Whether the process's umask leaves the group and others nothing of a new file that is
/// executable by its owner at most. `false` when that cannot be told. A directory with a default ACL can give a file created in it
/// another mode than this says.
// Asked in the temporary directory, since a check or a dry run must leave the user's own
// directories alone, and `new_file_mode` would create a directory that is missing. A
// default ACL takes the umask's place in its own directory, so one on the target's
// directory, or on the temporary one, makes this answer wrong for the target.
//
// `new_file_mode` asks for every permission, and the copy of an owner-only file asks for no
// execute bit but its owner's. One that the umask leaves the others is not on that copy.
pub(crate) fn new_files_are_owner_only<F: FileSystem + ?Sized>(filesystem: &F) -> bool {
    let directory = std::env::temp_dir();
    filesystem.path_exists(&directory)
        && filesystem
            .new_file_mode(&repository_path(&directory.join("file")))
            .is_ok_and(|mode| mode.common(FileMode(READ_AND_WRITE)).is_private())
}

/// What to say of an entry whose `mode` makes the target of the repository file `file`
/// executable when the file is not, or the other way round. `None` when they agree.
pub(crate) fn execute_disagreement(
    file: &Path,
    found: ExecuteBits,
    mode: FileMode,
) -> Option<Message> {
    let executable = matches!(OwnerExecute::of(found), OwnerExecute::Yes);
    if executable == mode.is_executable() {
        return None;
    }
    // Which of the two is wrong is the user's to say.
    let (is, becomes) = if executable {
        ("' is executable", "not executable")
    } else {
        ("' is not executable", "executable")
    };
    Some(
        Parts::new()
            .text("The repository file '")
            .path(file)
            .text(is)
            .text(", but its entry's mode ")
            .word(mode)
            .text(" makes the target ")
            .text(becomes)
            .text(". The mode is used.")
            .into(),
    )
}

impl std::fmt::Display for FileMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04o}", self.0)
    }
}

impl FromStr for FileMode {
    type Err = InvalidMode;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        // The digits are checked before the parse, which would accept a sign.
        let octal = text.bytes().all(|b| matches!(b, b'0'..=b'7'));
        if !octal || !matches!(text.len(), 3 | 4) {
            return Err(InvalidMode::Malformed(text.to_string()));
        }
        let mode =
            u32::from_str_radix(text, 8).map_err(|_| InvalidMode::Malformed(text.to_string()))?;
        if mode & !PERMISSION_BITS != 0 {
            return Err(InvalidMode::SpecialBits(text.to_string()));
        }
        Ok(Self(mode))
    }
}

impl serde::Serialize for FileMode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// Why a value is not a [`FileMode`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidMode {
    /// A number, which YAML does not read as octal digits.
    Number,
    /// Neither text nor a number.
    NotText,
    /// Text that is not three or four octal digits.
    Malformed(String),
    /// Octal digits that set the setuid, setgid or sticky bit.
    SpecialBits(String),
}

impl InvalidMode {
    /// What to write instead.
    #[must_use]
    pub fn suggestion(&self) -> &'static str {
        match self {
            Self::Number => "Put the mode in quotes, as in mode: \"0600\".",
            Self::NotText | Self::Malformed(_) => {
                "Use three or four octal digits in quotes, as in mode: \"0600\"."
            }
            Self::SpecialBits(_) => "Use a mode from \"0000\" to \"0777\".",
        }
    }
}

display_from_parts!(InvalidMode);

impl std::error::Error for InvalidMode {}

impl Composed for InvalidMode {
    fn parts(&self) -> Parts<'_> {
        let parts = Parts::new();
        match self {
            Self::Number => parts.text(
                "'mode' is a number without quotes, which YAML does not read as octal digits",
            ),
            Self::NotText => parts.text("'mode' is not text"),
            Self::Malformed(text) => parts
                .text("'mode' is '")
                .name(text.as_str())
                .text("', which is not three or four octal digits"),
            Self::SpecialBits(text) => parts
                .text("'mode' is '")
                .name(text.as_str())
                .text("', which sets the setuid, setgid or sticky bit"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_or_four_octal_digits_are_a_mode_and_display_as_four() {
        for (text, bits, shown) in [
            ("600", 0o600, "0600"),
            ("0600", 0o600, "0600"),
            ("0755", 0o755, "0755"),
            ("000", 0, "0000"),
            ("0777", 0o777, "0777"),
        ] {
            let mode: FileMode = text.parse().unwrap();
            assert_eq!((mode.bits(), mode.to_string().as_str()), (bits, shown));
        }
    }

    // Only the owner's bit is compared, since git records no other.
    #[test]
    fn a_disagreement_about_the_execute_bit_names_the_file_and_both_values() {
        let said = |found, mode| {
            let found = ExecuteBits::of_mode(found);
            execute_disagreement(Path::new("bin/run"), found, FileMode::of_bits(mode))
                .map(|message| message.to_string())
        };

        assert_eq!(
            said(0o755, 0o600).unwrap(),
            "The repository file 'bin/run' is executable, but its entry's mode 0600 makes the \
             target not executable. The mode is used."
        );
        assert_eq!(
            said(0o644, 0o755).unwrap(),
            "The repository file 'bin/run' is not executable, but its entry's mode 0755 makes \
             the target executable. The mode is used."
        );
        for (found, mode) in [
            (0o755, 0o700),
            (0o644, 0o600),
            (0o744, 0o755),
            (0o654, 0o611),
        ] {
            assert_eq!(said(found, mode), None, "{found:o}, {mode:o}");
        }
    }

    #[test]
    fn anything_else_is_refused_with_its_reason() {
        for text in [
            "",
            "0",
            "60",
            "00600",
            "0800",
            "0o600",
            "+600",
            "-600",
            " 600",
            "u+rw",
            "６００",
        ] {
            assert_eq!(
                text.parse::<FileMode>(),
                Err(InvalidMode::Malformed(text.to_string())),
                "{text:?}"
            );
        }
        for text in ["1600", "2755", "4755", "7777"] {
            assert_eq!(
                text.parse::<FileMode>(),
                Err(InvalidMode::SpecialBits(text.to_string()))
            );
        }
    }

    #[test]
    fn a_mode_is_private_when_group_and_others_have_nothing() {
        for (bits, private, executable) in [
            (0o600, true, false),
            (0o700, true, true),
            (0o400, true, false),
            (0o000, true, false),
            (0o640, false, false),
            (0o604, false, false),
            (0o610, false, false),
            (0o601, false, false),
            (0o755, false, true),
            (0o655, false, false),
        ] {
            let mode = FileMode::of_bits(bits);
            assert_eq!(
                (mode.is_private(), mode.is_executable()),
                (private, executable),
                "{mode}"
            );
        }
    }

    #[test]
    fn only_the_permission_bits_are_kept() {
        assert_eq!(FileMode::of_bits(0o104_755).bits(), 0o755);
    }
}
