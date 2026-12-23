// Real file system adapter implementation

use std::{
    fs, io,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use etcetera::{AppStrategy, AppStrategyArgs, choose_app_strategy};

#[cfg(test)]
use super::filesystem::OwnerExecute;
use super::filesystem::{
    AbsentReason, DirectoryState, EnvironmentDirectory, ExecuteBits, FileIdentity, FileSystem,
    FileSystemError, IfPresent, IoFailure, IrregularKind, ModeSet, OpenRefusal, Placed,
    PrivateMode, Removal, RepositoryRead, TargetRead, WriteMode, parent_dir,
};
use super::mode::FileMode;
use super::target::TargetPath;

/// Real file system implementation
#[derive(Clone, Copy, Debug)]
pub struct RealFileSystem;

/// [`FileSystemError::SymlinkedTarget`] if `path`'s final component is a symlink.
///
/// `symlink_metadata` does not follow that component, so a symlink is reported as a
/// symlink rather than as whatever it points at. Returns `None` for anything else,
/// including a path that does not exist.
fn symlink_refusal(path: &Path) -> Option<FileSystemError> {
    fs::symlink_metadata(path)
        .ok()
        .filter(|metadata| metadata.file_type().is_symlink())
        .map(|_| FileSystemError::SymlinkedTarget {
            path: path.to_path_buf(),
            points_to: fs::read_link(path).ok(),
        })
}

/// How the name of the temporary file a write goes through starts. The file is beside
/// the target and holds the same content.
pub(super) const TEMPORARY_PREFIX: &str = ".selfie-";

// The error for a question about `directory` that git could not answer.
fn git_failure(directory: &Path, error: &impl std::fmt::Display) -> FileSystemError {
    FileSystemError::IoError(IoFailure::at(
        directory,
        io::Error::other(error.to_string()),
    ))
}

/// What `path` is, if it is something selfie must not read from or write to.
///
/// `fs::metadata` **follows**, unlike `symlink_refusal`'s `symlink_metadata`, and
/// the difference is the point: the hazard is what an `open` would land on, so a
/// symlink pointing at a fifo has to answer the same as a bare fifo. A dangling
/// link fails the stat and is `None` — nothing to open, and `symlink_refusal`
/// covers it.
///
/// `stat` never blocks, including on a fifo. Only `open` does, which is what makes
/// it safe to ask this question about the very targets that would hang.
// Every read of a path that selfie does not control asks this first: opening a fifo to
// read blocks, and nothing else on a read path checks.
fn irregular_kind(path: &Path) -> Option<IrregularKind> {
    irregular_of(&fs::metadata(path).ok()?)
}

/// What irregular file `metadata` describes, or `None` for a regular file, a
/// directory or a symlink.
fn irregular_of(metadata: &fs::Metadata) -> Option<IrregularKind> {
    use std::os::unix::fs::FileTypeExt as _;

    let file_type = metadata.file_type();

    if file_type.is_fifo() {
        // The blocking one: `open` waits for the other end.
        return Some(IrregularKind::Fifo);
    }
    if file_type.is_socket() {
        return Some(IrregularKind::Socket);
    }
    if file_type.is_char_device() {
        return Some(IrregularKind::CharacterDevice);
    }
    if file_type.is_block_device() {
        return Some(IrregularKind::BlockDevice);
    }

    // A **directory** is deliberately not one of these: opening one never blocks,
    // and writing to one fails `EISDIR` without touching anything.
    //
    // `a_directory_at_the_target_is_an_ordinary_error` pins that it stays an
    // `IoError` for the writers. A read names a directory as one instead
    // (`TargetRead::Directory`), and every command refuses it by name.
    None
}

/// [`FileSystemError::IrregularTarget`] for anything `irregular_kind` names.
///
/// Free function taking a `&Path`, the same shape `symlink_refusal` has, so the
/// writer can ask it of a plain path.
fn irregular_refusal(path: &Path) -> Option<FileSystemError> {
    irregular_kind(path).map(|kind| FileSystemError::IrregularTarget {
        path: path.to_path_buf(),
        kind,
    })
}

/// What the writer does with whatever is already at the target. Both flush the
/// parent directory, best effort.
#[derive(Clone, Copy)]
enum Replacement {
    /// Replace a symlink that does not resolve to an irregular target; create
    /// owner-only.
    // The deploy state, the copy kept before an overwrite, and every secret target
    // are written this way. The copy is why this flushes its parent: it lands
    // before the overwrite, so losing its directory entry to a crash that keeps
    // the overwrite destroys the only remaining copy.
    OwnerOnly(PrivateMode),
    /// Refuse a symlink.
    NoFollow(WriteMode),
}

/// Write `data` to a temporary file beside `path` and rename it into place.
///
/// # Errors
///
/// A refusal for an irregular target, or for a symlink under `NoFollow`,
/// present when checked; an irregular target under `ReplaceIfHolding` is kept
/// instead. An IO error naming `path` for anything else, including a target that
/// cannot be read back under `ReplaceIfHolding`.
fn write_by_rename(
    path: &Path,
    data: &[u8],
    how: Replacement,
    if_present: IfPresent,
) -> Result<Placed, FileSystemError> {
    write_by_rename_with(path, data, how, if_present, || {})
}

/// Create `parent`, the directory of `path`, and every directory above it that is
/// missing.
///
/// # Errors
///
/// [`FileSystemError::BelowNonDirectory`] when something else is in the way, and an IO
/// error naming `parent` for any other failure.
// A directory that could not be created is the parent's failure, so the message
// names the parent; naming the target would blame a file that was never touched.
fn create_parent(path: &Path, parent: &Path) -> Result<(), FileSystemError> {
    fs::create_dir_all(parent).map_err(|e| {
        let kind = e.kind();
        // `ENOTDIR` for a non-directory deeper up, `EEXIST` when the parent itself
        // is a file or a dangling link: `create_dir_all` reports that it found
        // something, not that it found a directory.
        let below_non_directory = kind == io::ErrorKind::NotADirectory
            || (kind == io::ErrorKind::AlreadyExists && !parent.is_dir());
        if below_non_directory {
            FileSystemError::BelowNonDirectory {
                path: path.to_path_buf(),
                parent: non_directory_ancestor(path),
                cause: Arc::new(e),
            }
        } else {
            FileSystemError::IoError(IoFailure::at(parent, e))
        }
    })
}

// `write_by_rename`, calling `before_rename` once the new content is flushed and
// before the target is looked at for the last time. Production passes nothing;
// a test passes a change to the target, landing where no double above the port
// can reach.
fn write_by_rename_with(
    path: &Path,
    data: &[u8],
    how: Replacement,
    if_present: IfPresent,
    before_rename: impl FnOnce(),
) -> Result<Placed, FileSystemError> {
    use std::io::Write as _;

    // The write, rename, fsync and chmod carry no path, so their errors name
    // the target.
    let target_err = |e: io::Error| FileSystemError::IoError(IoFailure::at(path, e));

    // A target whose directory does not exist yet is created rather than refused.
    // See `parent_dir` for why the bare-relative-name case needs normalizing.
    let parent = parent_dir(path);
    create_parent(path, parent)?;

    // Refusals are decided here, before a temporary file exists, so a refused
    // write leaves nothing beside the target. A link or fifo planted after this
    // point is never followed or opened: `Replace` renames over it, and `Keep`
    // leaves it and fails, outside the mitigation's window (`rename_keeping`).
    //
    // Symlink first: a link to a fifo would otherwise be reported as a fifo,
    // naming the wrong problem and suggesting the wrong fix. The irregular
    // check follows links, so a private write refuses a link to a fifo too:
    // renaming over a fifo, or over a link to one, would silently destroy it.
    if matches!(how, Replacement::NoFollow(_))
        && let Some(refusal) = symlink_refusal(path)
    {
        return Err(refusal);
    }
    // Under `ReplaceIfHolding` the caller read a regular file here, so a fifo,
    // socket or device node in its place is a change, kept like any other. A
    // symlink is still refused above: the caller may have read the file through
    // it, so it is not evidence of a change.
    if let Some(refusal) = irregular_refusal(path) {
        if matches!(if_present, IfPresent::ReplaceIfHolding(_)) {
            return Ok(Placed::Kept);
        }
        return Err(refusal);
    }

    // The permission bits only. setuid, setgid and sticky are not something a
    // dotfile carries, and an unprivileged in-place write clears the first two
    // anyway.
    //
    // A non-following stat, like the symlink check above: the mode has to come
    // from what is at the name, never from what a link there points at. With a
    // following stat, a link planted after that check hands its destination's
    // mode -- chosen by whoever planted it -- to the file the rename then puts
    // in the link's place.
    let existing_mode = || {
        fs::symlink_metadata(path)
            .ok()
            .filter(fs::Metadata::is_file)
            .map(|metadata| FileMode::of_bits(metadata.permissions().mode()))
    };

    // The temporary file must live in the target's own directory: elsewhere it may
    // be on another filesystem, making the rename non-atomic, or world-readable.
    let modes = Modes::of(how, existing_mode);

    // Randomly named and unlinked on drop, so it cannot collide with a concurrent
    // write and no *error* path leaves it behind. A crash is another matter: being
    // killed or losing power between here and the rename leaves a `.selfie-*` file
    // beside the target holding the complete content. For a secret it is mode
    // 0600 or 0700, so this is debris rather than disclosure, but nothing sweeps it up.
    //
    // Created through `make_in` and written through the `File`: tempfile's own
    // create and `Write` add the temporary file's path to the error. A failed
    // create names the target and the directory that refused the file.
    let mut tmp = tempfile::Builder::new()
        .prefix(TEMPORARY_PREFIX)
        .make_in(parent, |name| create_temp(name, modes.create))
        .map_err(|e| {
            FileSystemError::IoError(IoFailure::creating_temporary(
                path,
                parent,
                without_tempfile_text(e),
            ))
        })?;
    tmp.as_file_mut().write_all(data).map_err(target_err)?;
    if let Some(mode) = modes.then {
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(mode.bits()))
            .map_err(target_err)?;
    }
    // Flush before the rename: otherwise a crash can leave the target name
    // pointing at a zero-length file.
    //
    // For an ordinary target this is also what lets a caller record the write as
    // having happened. `record_and_save` records the deployment as soon as the
    // writer returns; if the write were lost to a crash while that
    // record survived, the state would claim content the target does not have,
    // and the entry would become a sticky conflict blamed on the user
    // (selfie-aub). Ordering is the fix, so it belongs here, before the record.
    tmp.as_file().sync_all().map_err(target_err)?;
    before_rename();

    // Puts the file in place by rename, so readers see either the old file or the
    // complete new one, and a symlink at the final component is replaced rather
    // than followed.
    //
    // `ReplaceIfHolding` looks after the flush, the slow part of the write, and
    // keeps an already changed target without touching it, so readers never see
    // the new file over a target that had already changed. A change landing after
    // that look is caught by the swap in `swap_if_holding`, which reads again.
    let placed = match if_present {
        IfPresent::Replace => tmp
            .persist(path)
            .map(|_| Placed::Written)
            .map_err(|e| rename_failure(path, e.error))?,
        IfPresent::ReplaceIfHolding(expected) => {
            if !still_holds(path, &expected)? {
                return Ok(Placed::Kept);
            }
            swap_if_holding(tmp, path, &expected, exchange_names)?
        }
        IfPresent::Keep => {
            rename_keeping(tmp, path, |tmp, path| tmp.persist_noclobber(path).map(drop))?
        }
    };
    if placed == Placed::Kept {
        return Ok(placed);
    }

    // The data is durable; the directory entry naming it is not. A freshly
    // created file can survive its own fsync and still vanish.
    //
    // Best-effort, deliberately: opening a directory needs read permission, so
    // a `0o300` directory refuses this open with `EACCES`, and failing here
    // would break a deploy that works today.
    // `a_write_only_parent_directory_still_succeeds` holds it. Only the
    // immediate parent; on Apple targets std's `sync_all` is `fcntl(F_FULLFSYNC)`,
    // and its failure is swallowed here like any other. Do not claim more.
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }

    Ok(Placed::Written)
}

/// Put `tmp` in place at `path` only if what it replaces holds exactly
/// `expected`: [`Placed::Kept`], with what was there put back, when it does not.
///
/// # Errors
///
/// The rename's own failure, or a failure to read what was swapped out, both
/// naming `path`. When what was swapped out cannot be put back, it is left at the
/// temporary name, the target holds the new file, and the error names the file
/// left.
// `exchange` swaps two names atomically, and is called a second time to swap
// back. A change landing at any moment before the swap is in the swapped-out
// file, so it is compared and survives. What this cannot catch is a writer
// holding the old file open and writing into it after the compare. A crash
// between the two swaps leaves the new file at `path` and the old one at the
// temporary name, where nothing sweeps it up.
//
// Dropping `tmp` unlinks its name, so it is dropped only while that name holds
// what this write may delete: the old file it matched, or its own file.
fn swap_if_holding(
    tmp: tempfile::NamedTempFile,
    path: &Path,
    expected: &[u8],
    exchange: impl Fn(&Path, &Path) -> io::Result<()>,
) -> Result<Placed, FileSystemError> {
    use std::os::unix::fs::MetadataExt as _;

    let identity = |metadata: fs::Metadata| FileIdentity::of(metadata.dev(), metadata.ino());
    let ours = tmp
        .as_file()
        .metadata()
        .map(identity)
        .map_err(|e| FileSystemError::IoError(IoFailure::at(path, e)))?;
    let names_ours = |name: &Path| fs::symlink_metadata(name).is_ok_and(|m| identity(m) == ours);
    match exchange(tmp.path(), path) {
        Ok(()) => {}
        // The target is gone since the look, which is a change like any other.
        // A temporary file that is gone is this write's own failure.
        Err(e) if e.kind() == io::ErrorKind::NotFound && names_ours(tmp.path()) => {
            return Ok(Placed::Kept);
        }
        Err(e) if swap_unsupported(&e) => {
            tracing::debug!(
                directory = %parent_dir(path).display(),
                errno = ?e.raw_os_error(),
                "no swapping rename here; renaming after the last look",
            );
            return tmp
                .persist(path)
                .map(|_| Placed::Written)
                .map_err(|e| rename_failure(path, e.error));
        }
        Err(e) => return Err(rename_failure(path, e)),
    }
    // A failure to read names the temporary file, which the operator never
    // chose; the bytes in it came from `path`.
    let held = holds(tmp.path(), expected, Links::NotFollowed, read_target).map_err(|e| match e {
        FileSystemError::IoError(e) => {
            FileSystemError::IoError(IoFailure::at(path, e.into_error()))
        }
        e => e,
    });
    if matches!(held, Ok(true)) {
        return Ok(Placed::Written);
    }
    // Another write that landed since the swap replaced this one's file, so the
    // target is theirs and stays. What the swap took out is older than it.
    if !names_ours(path) {
        return held.map(|_| Placed::Kept);
    }
    let swapped_back = exchange(tmp.path(), path);
    if swapped_back.is_err() || !names_ours(tmp.path()) {
        // The temporary name holds another writer's bytes, which dropping it
        // would delete.
        let error = swapped_back.err().unwrap_or_else(|| {
            io::Error::other("another write landed while selfie was putting the file back")
        });
        let left = tmp.into_temp_path();
        let left_at = left.to_path_buf();
        let _ = left.keep();
        return Err(FileSystemError::IoError(IoFailure::at(&left_at, error)));
    }
    held.map(|_| Placed::Kept)
}

/// Swap the files at `a` and `b`, each name ending up on the other's file.
#[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
fn exchange_names(a: &Path, b: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE).map_err(io::Error::from)
}

/// Swap the files at `a` and `b`: unsupported on this platform, which has no
/// swapping rename.
#[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
fn exchange_names(_a: &Path, _b: &Path) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(
        nix::errno::Errno::ENOSYS as i32,
    ))
}

/// Whether a swapping rename failed because the volume or sandbox cannot do one.
// Linux answers `EINVAL` for a filesystem without `RENAME_EXCHANGE`; Apple answers
// `ENOTSUP` for a volume without `RENAME_SWAP`. The rest are the exclusive
// rename's own.
fn swap_unsupported(error: &io::Error) -> bool {
    exclusive_rename_unsupported(error)
        || error.raw_os_error() == Some(nix::errno::Errno::EINVAL as i32)
}

/// Whether `path` is a regular file holding exactly `expected`.
///
/// # Errors
///
/// A failure to look or to read that says nothing about whether the file
/// changed, such as a file selfie may not read, worded to name `path`.
fn still_holds(path: &Path, expected: &[u8]) -> Result<bool, FileSystemError> {
    still_holds_with(path, expected, read_target)
}

// This is `still_holds`, reading through `read`. Production passes `read_target`; a test
// passes one that records whether it was asked, which no file system effect can
// show reliably.
fn still_holds_with(
    path: &Path,
    expected: &[u8],
    read: impl FnOnce(&Path, Links) -> Result<TargetRead, FileSystemError>,
) -> Result<bool, FileSystemError> {
    holds(path, expected, Links::NotFollowed, read)
}

// This is `remove_file_if_holding`, reading through `read` and unlinking through `unlink`,
// so a test can reach the two moments no file system effect shows.
fn remove_if_holding_with(
    path: &Path,
    expected: &[u8],
    read: impl FnOnce(&Path, Links) -> Result<TargetRead, FileSystemError>,
    unlink: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<Removal, FileSystemError> {
    if !holds(path, expected, Links::Followed, read)? {
        return Ok(Removal::Kept);
    }
    // This unlinks the name, never what a link there points at. Gone by now, or
    // turned into something a file cannot be unlinked as, means someone else
    // changed it, which is a change like any other.
    match unlink(path) {
        Ok(()) => Ok(Removal::Removed),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::IsADirectory
                    | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(Removal::Kept)
        }
        // macOS refuses to unlink a directory with `EPERM`, which also means a
        // file selfie may not remove, so what is there decides.
        Err(e) => match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => Ok(Removal::Kept),
            Err(stat) if gone(&stat) => Ok(Removal::Kept),
            _ => Err(FileSystemError::IoError(IoFailure::at(path, e))),
        },
    }
}

/// Whether a failed stat or open means nothing regular is at the path: nothing
/// there, a component that is not a directory, or a link loop.
fn gone(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    ) || e.raw_os_error() == Some(nix::errno::Errno::ELOOP as i32)
}

/// Whether a symlink at the final component is followed to what it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Links {
    NotFollowed,
    Followed,
}

/// Whether `path` names a regular file holding exactly `expected`, judging a
/// final symlink by what it names only under [`Links::Followed`].
///
/// # Errors
///
/// A failure to look or to read that says nothing about whether the file
/// changed, worded to name `path`.
// A stat comes first and opens nothing: opening a fifo releases a writer blocked
// on it, and opening a device node can act on the device. Only a regular file of
// the expected length is then read, through `read`, which opens it without
// waiting on a fifo and checks the descriptor's own type in case something else
// took its place in between. Nothing there, a component that is not a directory,
// and a link loop all mean nothing regular is there.
fn holds(
    path: &Path,
    expected: &[u8],
    links: Links,
    read: impl FnOnce(&Path, Links) -> Result<TargetRead, FileSystemError>,
) -> Result<bool, FileSystemError> {
    let tagged_error = |e: Arc<io::Error>| FileSystemError::IoError(IoFailure::at(path, e));
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() && links == Links::Followed => {
            match fs::metadata(path) {
                Ok(followed) => followed,
                Err(e) if gone(&e) => return Ok(false),
                Err(e) => return Err(tagged_error(e.into())),
            }
        }
        Ok(metadata) => metadata,
        Err(e) if gone(&e) => return Ok(false),
        Err(e) => return Err(tagged_error(e.into())),
    };
    if !metadata.is_file() || metadata.len() != expected.len() as u64 {
        return Ok(false);
    }
    match read(path, links) {
        Ok(TargetRead::Bytes { bytes: found, .. }) => Ok(found == expected),
        Ok(
            TargetRead::Absent
            | TargetRead::BelowNonDirectory { .. }
            | TargetRead::Directory
            | TargetRead::Link { .. }
            | TargetRead::Irregular { .. },
        ) => Ok(false),
        Ok(TargetRead::Unreadable(e)) => Err(tagged_error(e)),
        // A failure `read` already names a path for keeps it; one naming none
        // is named for `path`.
        Err(FileSystemError::IoError(e)) if e.path().is_some() => Err(FileSystemError::IoError(e)),
        Err(FileSystemError::IoError(e)) => Err(tagged_error(e.into_error())),
        Err(e) => Err(e),
    }
}

/// The error for a rename into `path` that failed with `error`.
fn rename_failure(path: &Path, error: io::Error) -> FileSystemError {
    // `EISDIR`: a directory took the target's place after the checks, and a file
    // cannot be renamed over one.
    if error.kind() == io::ErrorKind::IsADirectory {
        FileSystemError::DirectoryTarget {
            path: path.to_path_buf(),
            cause: Arc::new(error),
        }
    } else {
        FileSystemError::IoError(IoFailure::at(path, error))
    }
}

/// Rename `tmp` into `path` unless something is there, through `no_clobber`:
/// [`Placed::Kept`] when something is.
///
/// # Errors
///
/// The rename's own failure.
// `no_clobber` is tempfile's `persist_noclobber` in production and injected in
// tests, since no volume on a CI runner lacks an exclusive rename. tempfile tries
// `renameat2(RENAME_NOREPLACE)` on Linux and `renameatx_np(RENAME_EXCL)` on Apple,
// and falls back to `link` then `unlink` only on `ENOSYS` or `EINVAL`, which on
// Apple an unsupported volume does not return: it answers `ENOTSUP`.
fn rename_keeping(
    tmp: tempfile::NamedTempFile,
    path: &Path,
    no_clobber: impl FnOnce(tempfile::NamedTempFile, &Path) -> Result<(), tempfile::PersistError>,
) -> Result<Placed, FileSystemError> {
    let temporary = tmp.path().to_path_buf();
    let error = match no_clobber(tmp, path) {
        Ok(()) => {
            remove_second_name(&temporary, path);
            return Ok(Placed::Written);
        }
        Err(error) => error,
    };
    // The temporary file is inside `error`, so every return below unlinks it.
    if error.error.kind() == io::ErrorKind::AlreadyExists {
        return Ok(Placed::Kept);
    }
    if !exclusive_rename_unsupported(&error.error) {
        return Err(rename_failure(path, error.error));
    }
    tracing::debug!(
        directory = %parent_dir(path).display(),
        errno = ?error.error.raw_os_error(),
        "no exclusive rename here; looking once more before an ordinary rename",
    );
    // The mitigation: this volume cannot refuse the rename itself, so look once
    // more and rename only into nothing. What appears after this look is replaced.
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => error
            .file
            .persist(path)
            .map(|_| Placed::Written)
            .map_err(|e| rename_failure(path, e.error)),
        Ok(_) => Ok(Placed::Kept),
        Err(e) => Err(rename_failure(path, e)),
    }
}

/// Whether `error` says the volume cannot rename exclusively or link, rather
/// than that the rename went wrong.
// `ENOTSUP` is Apple's answer to `RENAME_EXCL` on a volume without it; `EPERM`,
// `EOPNOTSUPP` and `ENOSYS` are what `link` gives on a volume without hard links.
// `EPERM` stays although a sandbox can refuse the exclusive rename alone with it
// and allow the plain one: dropping it would fail every first write to a Linux
// volume without hard links. A slice, not a `match`: on Linux nix's `ENOTSUP` is
// an alias of `EOPNOTSUPP`, so the second pattern is unreachable there.
fn exclusive_rename_unsupported(error: &io::Error) -> bool {
    error
        .raw_os_error()
        .is_some_and(|code| UNSUPPORTED.contains(&nix::errno::Errno::from_raw(code)))
}

/// The errnos [`exclusive_rename_unsupported`] answers true for.
const UNSUPPORTED: [nix::errno::Errno; 4] = [
    nix::errno::Errno::ENOTSUP,
    nix::errno::Errno::EOPNOTSUPP,
    nix::errno::Errno::EPERM,
    nix::errno::Errno::ENOSYS,
];

/// Remove `temporary` if it is still a second name for the file now at `path`.
///
/// tempfile's link fallback ignores a failed `unlink` of the temporary name, which
/// under the private writer leaves a second name for a credential. Best effort,
/// and only when both names are one regular file, so it never removes anything a
/// successful rename freed the name for.
fn remove_second_name(temporary: &Path, path: &Path) {
    use std::os::unix::fs::MetadataExt as _;

    let identity = |metadata: &fs::Metadata| FileIdentity::of(metadata.dev(), metadata.ino());
    // Almost always gone, so the target is looked at only when it is not.
    let Ok(left) = fs::symlink_metadata(temporary) else {
        return;
    };
    let Ok(placed) = fs::symlink_metadata(path) else {
        return;
    };
    if left.is_file() && placed.is_file() && identity(&left) == identity(&placed) {
        let _ = fs::remove_file(temporary);
    }
}

/// The shallowest component of `path` that is not a directory.
///
/// `ENOTDIR` says some component is not a directory and never which, so the sentence
/// would otherwise name the path's parent whether or not that is the problem.
///
/// `None` when no component answers, which a caller must not render as a parent:
/// naming the path as its own would read as "<path> is below <path>". Reachable,
/// because a component may stop resolving between the failed stat and this walk.
fn first_non_directory_ancestor(path: &Path) -> Option<PathBuf> {
    let mut ancestors: Vec<&Path> = path.ancestors().collect();
    ancestors.reverse();
    for ancestor in ancestors {
        let Ok(metadata) = fs::symlink_metadata(ancestor) else {
            continue;
        };
        // A symlink ancestor is followed, because what makes the path fail is what
        // the link resolves to. `d/link -> d/file` produces `ENOTDIR` for anything
        // beneath it, and skipping it names nothing, which sent the sentence back to
        // the whole path and read as "<path> is below <path>".
        let is_directory = if metadata.file_type().is_symlink() {
            // An unresolvable link is not the non-directory component `ENOTDIR` is
            // about, so it is passed over rather than named.
            match fs::metadata(ancestor) {
                Ok(followed) => followed.is_dir(),
                Err(_) => continue,
            }
        } else {
            metadata.is_dir()
        };

        if !is_directory {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

/// The shallowest ancestor of `path` that is a symlink whose destination is not
/// there, or `None` when nothing above the path is one.
///
/// A path below a dangling link fails its stat with `ENOENT`, the same errno as a
/// path with nothing at it, and only the ancestors tell the two apart.
fn dangling_ancestor(path: &Path) -> Option<PathBuf> {
    let mut ancestors: Vec<&Path> = path.ancestors().skip(1).collect();
    ancestors.reverse();
    for ancestor in ancestors {
        // A relative path's shallowest ancestor is the empty path, which stats as
        // missing. It names the working directory, so it is passed over rather than
        // read as a missing ancestor that ends the walk.
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        // A missing ancestor means nothing below it exists either, and no link
        // stands in the way, so the path is simply not there.
        let Ok(metadata) = fs::symlink_metadata(ancestor) else {
            return None;
        };
        // Dangling only when the destination is not there. A link that loops, or
        // whose destination may not be searched, is not one: what is past it is
        // unknown, not missing.
        if metadata.file_type().is_symlink()
            && matches!(fs::metadata(ancestor), Err(e) if e.kind() == io::ErrorKind::NotFound)
        {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

/// The state an `ENOTDIR` implies, given what the ancestor walk found.
///
/// `None` from the walk is not an absence: `ENOTDIR` is then the only fact in hand, and
/// naming the path as its own parent produces "<path> is below <path>, which is not a
/// directory". Its own function because that arm cannot be reached through
/// [`RealFileSystem::directory_state`] without a component ceasing to resolve between
/// the stat and the walk, which no test can race, and an arm no test can reach is how
/// that sentence shipped.
fn not_a_directory_state(ancestor: Option<PathBuf>, error: io::Error) -> DirectoryState {
    match ancestor {
        Some(parent) => DirectoryState::Absent(AbsentReason::ParentNotADirectory { parent }),
        None => DirectoryState::Unknown(Arc::new(error)),
    }
}

/// What a stat says is there, in the words the refusals already use.
///
/// Reads the metadata already in hand rather than calling `irregular_kind`, which
/// takes a path and stats again — and would follow a link the caller has deliberately
/// not followed. A symlink is not among the answers: the two callers pass either an
/// `lstat` that has already been tested for one, or a followed stat, which cannot be
/// one.
fn file_kind(metadata: &fs::Metadata) -> &'static str {
    if metadata.file_type().is_file() {
        "regular file"
    } else {
        irregular_of(metadata).map_or("not a directory", IrregularKind::label)
    }
}

/// What a target that is not a regular file is, from its metadata; `None` for a
/// regular file.
///
/// Takes a non-following stat's metadata or a descriptor's, and answers for the
/// name either way: a link is reported as a link, never as what it points at.
fn not_regular(path: &Path, metadata: &fs::Metadata) -> Option<TargetRead> {
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Some(TargetRead::Link {
            points_to: fs::read_link(path).ok(),
        });
    }
    if file_type.is_dir() {
        return Some(TargetRead::Directory);
    }
    irregular_of(metadata).map(|kind| TargetRead::Irregular { kind })
}

/// What a failure to open or read a regular file that is there says: unreadable
/// when selfie may not read it, and otherwise the error, which leaves what is there
/// undetermined.
// A permission refusal is the only failure whose remedy is the file's own mode.
// `EMFILE`, `EIO` and the rest say nothing about the file, so they are not called
// unreadable. `PermissionDenied` covers both `EACCES` and `EPERM`.
fn regular_file_failure(error: io::Error) -> io::Result<TargetRead> {
    if error.kind() == io::ErrorKind::PermissionDenied {
        Ok(TargetRead::Unreadable(Arc::new(error)))
    } else {
        Err(error)
    }
}

/// What `path` holds, read without waiting on a fifo, and without following a
/// final symlink unless `links` says to: its bytes, or what is there instead.
///
/// # Errors
///
/// [`FileSystemError::IoError`] when what is there cannot be told, or a regular
/// file failed for a reason other than permission.
// The descriptor's own type, not the path's, decides what was opened: a fifo,
// socket or device planted after the caller's stat is refused before anything is
// read from it.
fn read_target(path: &Path, links: Links) -> Result<TargetRead, FileSystemError> {
    let io_error = |e: io::Error| FileSystemError::IoError(e.into());

    let mut file = match open_for_reading(path, links).map_err(io_error)? {
        Ok(file) => file,
        Err(found) => return Ok(found),
    };
    // From here a file is open, so a failure is of a file that is there.
    let failure = |e: io::Error| regular_file_failure(e).map_err(io_error);

    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(e) => return failure(e),
    };
    if let Some(found) = not_regular(path, &metadata) {
        return Ok(found);
    }

    match read_descriptor(&mut file) {
        // The mode is the fstat of the descriptor the bytes came from, so a chmod
        // or a rename after the read reaches neither.
        Ok(bytes) => Ok(TargetRead::Bytes {
            bytes,
            mode: FileMode::of_bits(metadata.permissions().mode()),
        }),
        Err(e) => failure(e),
    }
}

// The modes a write goes through.
#[derive(Debug, PartialEq, Eq)]
struct Modes {
    // What the temporary file is created at. The creating syscall applies it, so the
    // content is never briefly wider than this; the umask may restrict it further but
    // can never loosen it.
    create: u32,
    // What the file is given before the rename, past the umask.
    then: Option<FileMode>,
}

impl Modes {
    // `existing` is the mode of the regular file at the target, asked only when the
    // write keeps it.
    fn of(how: Replacement, existing: impl FnOnce() -> Option<FileMode>) -> Self {
        let through_umask = |create| Self { create, then: None };
        // Created owner-only and widened by the `fchmod`. Creating it at `mode` instead
        // would put that through the umask, stripping bits the user had set.
        let exactly = |mode| Self {
            create: 0o600,
            then: Some(mode),
        };
        match how {
            Replacement::OwnerOnly(PrivateMode::Usual(execute)) => {
                through_umask(0o600 | execute.bits())
            }
            Replacement::OwnerOnly(PrivateMode::Exactly(mode)) => {
                exactly(FileMode::of_bits(mode.bits() & 0o700))
            }
            Replacement::NoFollow(WriteMode::Exactly(mode)) => exactly(mode),
            // What an ordinary `open(O_CREAT)` gives: the umask is applied by the
            // kernel, so this is exactly what `fs::write` would have created.
            // The execute bits go through the umask too, so a source at 0o755
            // creates 0o755 under the usual umask of 0o022.
            Replacement::NoFollow(WriteMode::Usual(execute)) => match existing() {
                None => through_umask(0o666 | execute.bits()),
                Some(mode) => exactly(mode),
            },
        }
    }
}

// Create the temporary file at `name`, at `mode`. `create_new` is
// `O_CREAT | O_EXCL`, which fails on anything at the name, a symlink included,
// so the content never lands anywhere but a new file. A name that is taken
// returns `AlreadyExists`, which `make_in` answers by trying another.
//
// `Builder::permissions(..).tempfile_in(..)` cannot replace this. It wraps every
// error in tempfile's private `PathError`, whose `source()` skips the wrapped
// error, so the errno and its text cannot be recovered from what it returns.
fn create_temp(name: &Path, mode: u32) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(name)
}

// The home directory `etcetera` and `std` resolve, refused unless absolute.
fn absolute_home() -> Result<PathBuf, FileSystemError> {
    let home = etcetera::home_dir().map_err(|_| FileSystemError::HomeDirNotFound)?;
    if home.is_absolute() {
        Ok(home)
    } else {
        Err(FileSystemError::NotAbsolute {
            of: EnvironmentDirectory::Home,
            path: home,
        })
    }
}

// `error` as `make_in` returned it, without any text tempfile added. Only one
// error needs this: running out of names, which tempfile words itself with the
// directory appended. Every other error comes from `create_temp` untouched.
fn without_tempfile_text(error: io::Error) -> io::Error {
    if error.raw_os_error().is_some() {
        error
    } else {
        io::Error::new(error.kind(), "no free temporary name")
    }
}

/// The first component above `path` that is not a directory: a file, or a symlink
/// whose destination is not there. `None` when neither walk finds one.
fn non_directory_ancestor(path: &Path) -> Option<PathBuf> {
    first_non_directory_ancestor(path).or_else(|| dangling_ancestor(path))
}

/// Open `path` for reading without waiting on a fifo, and without following a
/// symlink at its final component unless `links` says to. Returns the file, or
/// what is there instead when the open finds a state of its own: nothing, a
/// link, a directory, a fifo, socket or device node.
///
/// # Errors
///
/// The open's own error when what is there is a regular file that will not open,
/// or cannot be told.
// The one open the target read and the open-only probe share, so the two cannot
// disagree about a target that has not changed.
//
// `O_NOFOLLOW` makes the open itself refuse a link at the final component, so no
// earlier check has to be current for it to be safe. `O_NONBLOCK` makes opening a
// fifo return at once instead of waiting for a writer. `O_NOCTTY` stops a terminal
// device becoming the controlling terminal on Linux. Opening a device can still
// have side effects, which is why callers ask `irregular_target_refusal` first.
fn open_for_reading(path: &Path, links: Links) -> io::Result<Result<fs::File, TargetRead>> {
    use nix::fcntl::OFlag;
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut flags = OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
    if links == Links::NotFollowed {
        flags |= OFlag::O_NOFOLLOW;
    }
    match fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits())
        .open(path)
    {
        Ok(file) => Ok(Ok(file)),
        // When links are followed, a loop is not a file to open: a link is there,
        // and the caller is told so.
        Err(e)
            if links == Links::Followed
                && e.raw_os_error() == Some(nix::errno::Errno::ELOOP as i32) =>
        {
            Ok(Err(TargetRead::Link {
                points_to: fs::read_link(path).ok(),
            }))
        }
        // `ENOENT` is also what a path below a dangling link gets, and only the
        // ancestors tell the two apart.
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Err(match dangling_ancestor(path) {
            Some(link) => TargetRead::BelowNonDirectory { parent: Some(link) },
            None => TargetRead::Absent,
        })),
        // The errno says only that some component is not a directory, so the walk
        // names which.
        Err(e) if e.kind() == io::ErrorKind::NotADirectory => {
            Ok(Err(TargetRead::BelowNonDirectory {
                parent: non_directory_ancestor(path),
            }))
        }
        // Anything else that failed to open is named from a non-following stat, so
        // the errno never has to say what is there: a link refused by `O_NOFOLLOW`
        // (`ELOOP`, or `EMLINK` on FreeBSD), a directory or fifo selfie may not
        // open, a socket, which cannot be opened at all. A regular file that will not
        // open is judged by `regular_file_failure`. A path the stat cannot reach
        // either -- a loop above it -- is the open's own error.
        Err(e) => match match links {
            Links::NotFollowed => fs::symlink_metadata(path),
            Links::Followed => fs::metadata(path),
        } {
            Ok(metadata) => match not_regular(path, &metadata) {
                Some(found) => Ok(Err(found)),
                None => regular_file_failure(e).map(Err),
            },
            Err(_) => Err(e),
        },
    }
}

/// Open the regular file at `path` itself, or say what is there instead.
///
/// # Errors
///
/// The failure of the open, naming `path`.
// Through a descriptor opened with `O_NOFOLLOW`, since a `chmod` of the path would
// follow a link put there after any check. `fchmodat` with `AT_SYMLINK_NOFOLLOW` needs
// no read permission, but Linux before 6.6 does not have it, and every caller has just
// read the file.
fn open_regular(
    path: &Path,
) -> Result<Result<(fs::File, fs::Metadata), TargetRead>, FileSystemError> {
    let failed = |e: io::Error| FileSystemError::IoError(IoFailure::at(path, e));
    let file = match open_for_reading(path, Links::NotFollowed).map_err(failed)? {
        Ok(file) => file,
        Err(found) => return Ok(Err(found)),
    };
    let metadata = file.metadata().map_err(failed)?;
    Ok(match not_regular(path, &metadata) {
        Some(found) => Err(found),
        None => Ok((file, metadata)),
    })
}

/// The error of a change of mode that met `found`, which is not a regular file, at
/// `path`.
fn not_a_file_to_chmod(path: &Path, found: TargetRead) -> FileSystemError {
    let failed = |e: io::Error| FileSystemError::IoError(IoFailure::at(path, e));
    let cause = |kind: io::ErrorKind| Arc::new(io::Error::from(kind));
    let at = path.to_path_buf();
    match found {
        TargetRead::Link { points_to } => FileSystemError::SymlinkedTarget {
            path: at,
            points_to,
        },
        TargetRead::Irregular { kind } => FileSystemError::IrregularTarget { path: at, kind },
        TargetRead::Directory => FileSystemError::DirectoryTarget {
            path: at,
            cause: cause(io::ErrorKind::IsADirectory),
        },
        TargetRead::BelowNonDirectory { parent } => FileSystemError::BelowNonDirectory {
            path: at,
            parent,
            cause: cause(io::ErrorKind::NotADirectory),
        },
        TargetRead::Unreadable(e) => failed(io::Error::new(e.kind(), e.to_string())),
        // An open never answers with bytes.
        TargetRead::Absent | TargetRead::Bytes { .. } => {
            failed(io::Error::from(io::ErrorKind::NotFound))
        }
    }
}

/// Everything in `file`, a regular file opened by [`open_for_reading`].
fn read_descriptor(file: &mut fs::File) -> io::Result<Vec<u8>> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    use std::io::Read as _;

    // `O_NONBLOCK` is there only for the open. Clearing it keeps a filesystem that
    // honors it on reads from failing one with `EAGAIN`.
    let flags = OFlag::from_bits_truncate(fcntl(&*file, FcntlArg::F_GETFL)?);
    fcntl(&*file, FcntlArg::F_SETFL(flags - OFlag::O_NONBLOCK))?;

    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

impl FileSystem for RealFileSystem {
    fn read_file(&self, path: &Path) -> Result<String, FileSystemError> {
        fs::read_to_string(path).map_err(|e| FileSystemError::IoError(e.into()))
    }

    // From the errno, with a following stat only where the errno cannot tell:
    // `EACCES` comes from the file itself or from a directory above it that may not
    // be searched, and only the second leaves what is there unknown.
    fn read_repository_file(&self, path: &Path) -> Result<String, RepositoryRead> {
        fs::read_to_string(path).map_err(|e: io::Error| {
            let kind = e.kind();
            let e = Arc::new(e);
            match kind {
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => RepositoryRead::Absent(e),
                io::ErrorKind::IsADirectory => RepositoryRead::Directory(e),
                io::ErrorKind::InvalidData => RepositoryRead::Unreadable(e),
                io::ErrorKind::PermissionDenied if fs::metadata(path).is_ok() => {
                    RepositoryRead::Unreadable(e)
                }
                _ => RepositoryRead::Undetermined(e),
            }
        })
    }

    // The descriptor's own type, not the path's, decides what was opened: a fifo,
    // socket or device planted after the caller's stat is refused before anything is
    // read from it.
    fn read_file_no_follow(&self, path: &TargetPath) -> Result<TargetRead, FileSystemError> {
        read_target(path.path(), Links::NotFollowed)
    }

    fn write_file_private_with_mode(
        &self,
        path: &TargetPath,
        data: &[u8],
        if_present: IfPresent,
        mode: PrivateMode,
    ) -> Result<Placed, FileSystemError> {
        write_by_rename(path.path(), data, Replacement::OwnerOnly(mode), if_present)
    }

    // Under `ReplaceIfHolding`, the target is looked at once more after the new
    // content is flushed and immediately before the rename, without following a
    // link and opening only a regular file. A fifo, socket or device node there
    // when the write starts is kept, as a change; a symlink is refused as always.
    fn write_file_no_follow_with_mode(
        &self,
        path: &TargetPath,
        data: &[u8],
        if_present: IfPresent,
        mode: WriteMode,
    ) -> Result<Placed, FileSystemError> {
        write_by_rename(path.path(), data, Replacement::NoFollow(mode), if_present)
    }

    // A following stat, because a dotfiles repository may hold a source as a
    // link and its content is read through that link too.
    fn execute_bits(&self, path: &Path) -> ExecuteBits {
        fs::metadata(path)
            .ok()
            .filter(fs::Metadata::is_file)
            .map_or(ExecuteBits::NONE, |metadata| {
                ExecuteBits::of_mode(metadata.permissions().mode())
            })
    }

    fn symlink_refusal(&self, path: &TargetPath) -> Option<FileSystemError> {
        symlink_refusal(path.path())
    }

    // Uses a **following** stat, unlike `symlink_refusal` above. `read_file`
    // resolves the path, so a non-following stat would see a symlink, answer
    // `None`, and let the fifo behind it block the read. The writers never open
    // the target, but they ask the same question so that a symlink to a fifo is
    // refused exactly as a fifo is, which is the documented rule. A dangling link
    // fails the stat and is `None`, which is right: nothing to open, and
    // `symlink_refusal` reports it. The two guards answer different questions and
    // need different syscalls; mirroring this one on the other reintroduces the
    // hang on the read path.
    fn irregular_target_refusal(&self, path: &TargetPath) -> Option<FileSystemError> {
        irregular_refusal(path.path())
    }

    // Everything `open_for_reading` names as a state of its own is left to the question
    // that owns it, so only a file that will not open, or cannot be told, refuses.
    fn open_for_read_refusal(&self, path: &TargetPath) -> Option<OpenRefusal> {
        match open_for_reading(path.path(), Links::NotFollowed) {
            Ok(Err(TargetRead::Unreadable(e))) => Some(OpenRefusal::Unreadable(e)),
            Ok(Ok(_))
            | Ok(Err(
                TargetRead::Bytes { .. }
                | TargetRead::Absent
                | TargetRead::BelowNonDirectory { .. }
                | TargetRead::Directory
                | TargetRead::Link { .. }
                | TargetRead::Irregular { .. },
            )) => None,
            Err(e) => Some(OpenRefusal::Undetermined(Arc::new(e))),
        }
    }

    // `access` answers for the real uid, which differs from the effective one only
    // in a setuid binary, and selfie is not installed as one. W and X are what
    // `create_dir_all` and the temporary file's creation need of the directory
    // they create in.
    fn access_refusal(&self, directory: &Path) -> Option<FileSystemError> {
        let wanted = nix::unistd::AccessFlags::W_OK | nix::unistd::AccessFlags::X_OK;
        nix::unistd::access(directory, wanted)
            .err()
            .map(|errno| FileSystemError::CannotCreateIn {
                path: directory.to_path_buf(),
                cause: Arc::new(io::Error::from(errno)),
            })
    }

    // `access(X_OK)`, for the real uid, as `access_refusal` asks.
    fn can_search(&self, directory: &Path) -> bool {
        nix::unistd::access(directory, nix::unistd::AccessFlags::X_OK).is_ok()
    }

    // A non-following stat, like `symlink_refusal`'s: a link put at the target after
    // it was read must not lend the file that replaces it its destination's mode.
    fn target_mode(&self, path: &TargetPath) -> Result<FileMode, FileSystemError> {
        let metadata =
            fs::symlink_metadata(path.path()).map_err(|e| FileSystemError::IoError(e.into()))?;
        if metadata.file_type().is_symlink() {
            return Err(FileSystemError::SymlinkedTarget {
                path: path.path().to_path_buf(),
                points_to: fs::read_link(path.path()).ok(),
            });
        }

        Ok(FileMode::of_bits(metadata.permissions().mode()))
    }

    // By creating a file and reading its mode back. `umask(2)` can only be read by
    // setting it, which every thread of the process shares: a file another task
    // creates in between would get the wrong mode. Linux alone reports it in `/proc`.
    fn new_file_mode(&self, path: &TargetPath) -> Result<FileMode, FileSystemError> {
        let path = path.path();
        let parent = parent_dir(path);
        create_parent(path, parent)?;
        tempfile::Builder::new()
            .prefix(TEMPORARY_PREFIX)
            .make_in(parent, |name| create_temp(name, 0o777))
            .map_err(without_tempfile_text)
            .and_then(|file| file.as_file().metadata())
            .map(|metadata| FileMode::of_bits(metadata.permissions().mode()))
            .map_err(|e| FileSystemError::IoError(IoFailure::creating_temporary(path, parent, e)))
    }

    // The bytes are read from the descriptor the `fchmod` acts on. A `chmod` of the path
    // would act on whatever has the name by then, such as a file holding a credential
    // that another program put there, which a wider mode would publish.
    //
    // What remains is a program that writes into this same file after the read. Unix
    // has no call that sets a mode only while a file holds given bytes.
    fn set_mode_if_holding(
        &self,
        path: &TargetPath,
        expected: &[u8],
        mode: FileMode,
    ) -> Result<ModeSet, FileSystemError> {
        let path = path.path();
        let failed = |e: io::Error| FileSystemError::IoError(IoFailure::at(path, e));
        let (mut file, metadata) = match open_regular(path)? {
            Ok(opened) => opened,
            Err(TargetRead::Absent) => return Ok(ModeSet::Kept),
            Err(found) => return Err(not_a_file_to_chmod(path, found)),
        };
        if metadata.len() != expected.len() as u64
            || read_descriptor(&mut file).map_err(failed)? != expected
        {
            return Ok(ModeSet::Kept);
        }
        file.set_permissions(fs::Permissions::from_mode(mode.bits()))
            .map_err(failed)?;
        Ok(ModeSet::Set)
    }

    // The mode is read from the descriptor the `fchmod` acts on, so a file put at the
    // path since any earlier look loses permissions and gains none.
    fn restrict_mode(
        &self,
        path: &TargetPath,
        mode: FileMode,
    ) -> Result<FileMode, FileSystemError> {
        let path = path.path();
        let (file, metadata) =
            open_regular(path)?.map_err(|found| not_a_file_to_chmod(path, found))?;
        let found = FileMode::of_bits(metadata.permissions().mode());
        let left = found.common(mode);
        if left != found {
            file.set_permissions(fs::Permissions::from_mode(left.bits()))
                .map_err(|e| FileSystemError::IoError(IoFailure::at(path, e)))?;
        }
        Ok(found)
    }

    fn remove_file(&self, path: &Path) -> Result<(), FileSystemError> {
        fs::remove_file(path).map_err(|e| FileSystemError::IoError(e.into()))
    }

    // A stat comes first and opens nothing, so a fifo is never waited on and
    // nothing it finds to be other than a regular file is opened. A file of the
    // expected length is then opened without waiting on a fifo, its descriptor's
    // type is checked, and only then is it read and compared. Something swapped in
    // after the stat may be opened, but is never read or removed. The unlink is a
    // separate call, so a change landing between the read and it is removed.
    fn remove_file_if_holding(
        &self,
        path: &TargetPath,
        expected: &[u8],
    ) -> Result<Removal, FileSystemError> {
        remove_if_holding_with(path.path(), expected, read_target, |path| {
            fs::remove_file(path)
        })
    }

    fn directory_state(&self, path: &Path) -> DirectoryState {
        // A trailing slash makes `lstat` follow a symlink at the final component,
        // so a dangling link reads as nothing there and a link to a file reads as
        // unknown. Components drop the slash before either stat.
        let path: PathBuf = path.components().collect();
        let path = path.as_path();
        // Two stats, and the order matters. Measured on darwin, because the reason
        // field only earns its place if these differ:
        //   self-referential link  lstat ok+link,  stat ELOOP
        //   dangling link         lstat ok+link,  stat ENOENT
        //   plain file            lstat ok,       stat ok, not a directory
        //   two levels under one  lstat ENOTDIR
        //   below a dangling link lstat ENOENT
        //   nothing               lstat ENOENT
        // The last two share an errno, so `ENOENT` alone is not an empty path: a
        // dangling link above it holds the path, and `mkdir -p` fails against it.
        let lstat = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return match dangling_ancestor(path) {
                    Some(parent) => {
                        DirectoryState::Absent(AbsentReason::ParentNotADirectory { parent })
                    }
                    None => DirectoryState::Absent(AbsentReason::Empty),
                };
            }
            Err(e) if e.kind() == io::ErrorKind::NotADirectory => {
                return not_a_directory_state(first_non_directory_ancestor(path), e);
            }
            Err(e) => return DirectoryState::Unknown(Arc::new(e)),
        };

        if lstat.is_dir() {
            return DirectoryState::Directory;
        }

        if !lstat.file_type().is_symlink() {
            return DirectoryState::Absent(AbsentReason::Occupied {
                kind: file_kind(&lstat),
            });
        }

        // A link. Follow it: `lstat` cannot tell a dangling one from a loop from one
        // pointing at a real directory.
        match fs::metadata(path) {
            Ok(followed) if followed.is_dir() => DirectoryState::Directory,
            Ok(followed) => DirectoryState::Absent(AbsentReason::Occupied {
                kind: file_kind(&followed),
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                DirectoryState::Absent(AbsentReason::DanglingSymlink {
                    points_to: fs::read_link(path).ok(),
                })
            }
            // A loop is not evidence about the directory's contents; it is a check
            // that could not be made.
            Err(e) => DirectoryState::Unknown(Arc::new(e)),
        }
    }

    fn path_exists(&self, path: &Path) -> bool {
        path.exists()
    }

    // A trailing slash makes `lstat` follow a link at the final component, so
    // components drop it first, as in `directory_state`.
    fn is_symlink(&self, path: &Path) -> bool {
        let path: PathBuf = path.components().collect();
        fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
    }

    fn expand_path(&self, path: &Path) -> Result<PathBuf, FileSystemError> {
        // By component, so `~` and `~/...` match and `~user` does not.
        let expanded = match path.strip_prefix("~") {
            Ok(rest) if rest.as_os_str().is_empty() => absolute_home()?,
            Ok(rest) => absolute_home()?.join(rest),
            Err(_) => path.to_path_buf(),
        };
        // `canonicalize` resolves a relative path against the current directory,
        // which nobody named.
        if !expanded.is_absolute() {
            return Err(FileSystemError::IoError(IoFailure::at(
                path,
                io::Error::new(io::ErrorKind::InvalidInput, "not an absolute path"),
            )));
        }
        expanded
            .canonicalize()
            .map_err(|e| FileSystemError::IoError(IoFailure::at(&expanded, e)))
    }

    fn list_directory(&self, path: &Path) -> Result<Vec<PathBuf>, FileSystemError> {
        let entries = fs::read_dir(path).map_err(|e| FileSystemError::IoError(e.into()))?;

        let mut paths = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| FileSystemError::IoError(e.into()))?;
            paths.push(entry.path());
        }

        Ok(paths)
    }

    fn canonicalize(&self, path: &Path) -> Result<PathBuf, FileSystemError> {
        path.canonicalize()
            .map_err(|e| FileSystemError::IoError(e.into()))
    }

    // Device and inode rather than a resolved path: resolving links does not
    // unify a macOS firmlink or a Linux bind mount with the path it aliases, and
    // the device and inode do.
    fn identity(&self, path: &Path) -> Result<crate::fs::FileIdentity, FileSystemError> {
        use std::os::unix::fs::MetadataExt as _;

        let metadata = fs::metadata(path).map_err(|e| FileSystemError::IoError(e.into()))?;
        Ok(crate::fs::FileIdentity::of(metadata.dev(), metadata.ino()))
    }

    // The git adapter's own discovery, so what counts as the repository here is what
    // sync commits to.
    fn git_work_tree(&self, directory: &Path) -> Result<Option<PathBuf>, FileSystemError> {
        crate::git::adapter::work_tree_around(directory)
            .map_err(|error| git_failure(directory, &error))
    }

    fn git_could_commit(&self, work_tree: &Path, file: &Path) -> Result<bool, FileSystemError> {
        crate::git::adapter::could_commit(work_tree, file)
            .map_err(|error| git_failure(work_tree, &error))
    }

    fn config_dir(&self) -> Result<PathBuf, FileSystemError> {
        // A relative directory would be searched from the current directory.
        if let Some(dir) = std::env::var_os("SELFIE_CONFIG_DIR") {
            let path = PathBuf::from(dir);
            return if path.is_absolute() {
                Ok(path)
            } else {
                Err(FileSystemError::NotAbsolute {
                    of: EnvironmentDirectory::SelfieConfigDir,
                    path,
                })
            };
        }
        // The strategy joins `.config` to the home directory, and ignores an
        // `XDG_CONFIG_HOME` that is not absolute, so only the home is checked.
        absolute_home()?;
        choose_app_strategy(AppStrategyArgs {
            top_level_domain: "net".to_string(),
            author: "turboladen".to_string(),
            app_name: "selfie".to_string(),
        })
        .map(|xdg| xdg.config_dir())
        .map_err(|_| FileSystemError::HomeDirNotFound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use tempfile::tempdir;

    // A failed rename names the target it was renaming onto, whether a
    // directory took the target's place or the rename failed for another
    // reason. It is tested on the helper, so it runs on every platform.
    #[test]
    fn a_failed_rename_names_its_target_either_way() {
        let path = Path::new("/s/deploy-state.yml");
        let refused = rename_failure(path, io::Error::from(io::ErrorKind::PermissionDenied));
        let directory = rename_failure(path, io::Error::from(io::ErrorKind::IsADirectory));

        assert!(
            matches!(&refused, FileSystemError::IoError(failure) if failure.path() == Some(path)),
            "{refused:?}"
        );
        assert_eq!(
            refused.to_string(),
            "IO error: /s/deploy-state.yml: permission denied"
        );
        assert!(
            matches!(&directory, FileSystemError::DirectoryTarget { path: at, .. } if at == path),
            "{directory:?}"
        );
        assert_eq!(
            directory.to_string(),
            "IO error: /s/deploy-state.yml: is a directory"
        );
    }

    // Tested on the helper, not through a write: reaching this case through
    // `write_file_no_follow` needs a relative path, and that needs
    // `set_current_dir`, which is process-global and would race the suite.
    // selfie-aub
    #[test]
    fn a_bare_relative_name_gets_the_current_directory_as_its_parent() {
        assert_eq!(parent_dir(Path::new("config.toml")), Path::new("."));
    }

    // The control: an ordinary path keeps its real parent, so the helper is not
    // simply answering "." for everything.
    #[test]
    fn a_nested_path_keeps_its_own_parent() {
        assert_eq!(
            parent_dir(Path::new("/pkgs/myapp/config.toml")),
            Path::new("/pkgs/myapp")
        );
        assert_eq!(parent_dir(Path::new("/config.toml")), Path::new("/"));
    }

    #[test]
    fn test_path_exists() {
        let fs = RealFileSystem;

        // Create a temporary directory
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("test.txt");

        // Path shouldn't exist yet
        assert!(!fs.path_exists(&file_path));

        // Create the file
        File::create(&file_path).unwrap();

        // Path should exist now
        assert!(fs.path_exists(&file_path));
    }

    #[test]
    fn test_list_directory() {
        let fs = RealFileSystem;

        // Create a temporary directory
        let dir = tempdir().unwrap();

        // Create some files
        let file1 = dir.path().join("file1.txt");
        let file2 = dir.path().join("file2.txt");

        File::create(&file1).unwrap();
        File::create(&file2).unwrap();

        // List directory
        let paths = fs.list_directory(dir.path()).unwrap();

        // Verify both files are listed
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&file1));
        assert!(paths.contains(&file2));
    }

    #[test]
    fn test_read_file() {
        let fs = RealFileSystem;

        // Create a temporary directory and file
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("test_read.txt");

        // Write test content
        let test_content = "Hello, world!";
        fs::write(&file_path, test_content).unwrap();

        // Test reading the file
        let content = fs.read_file(&file_path).unwrap();
        assert_eq!(content, test_content);

        // Test reading a non-existent file
        let non_existent = dir.path().join("non_existent.txt");
        let err = fs.read_file(&non_existent).unwrap_err();
        assert!(matches!(err, FileSystemError::IoError(_)));
    }

    #[test]
    fn test_remove_file() {
        let fs = RealFileSystem;

        // Create a temporary directory and file
        let temp_dir = tempdir().unwrap();
        let file_path = temp_dir.path().join("test_remove.txt");

        // Create the file
        let test_content = b"File to be removed";
        std::fs::write(&file_path, test_content).unwrap();
        assert!(file_path.exists());

        // Remove the file
        fs.remove_file(&file_path).unwrap();

        // Verify the file was removed
        assert!(!file_path.exists());

        // Test removing a non-existent file should fail
        let non_existent = temp_dir.path().join("non_existent.txt");
        let err = fs.remove_file(&non_existent).unwrap_err();
        assert!(matches!(err, FileSystemError::IoError(_)));
    }

    #[test]
    fn test_expand_path() {
        let fs = RealFileSystem;

        // Create a temporary directory
        let dir = tempdir().unwrap();
        let test_path = dir.path().join("test_dir");
        fs::create_dir(&test_path).unwrap();

        // Test expanding a real path
        let expanded = fs.expand_path(&test_path).unwrap();
        assert!(expanded.is_absolute());

        // Test expanding a non-existent path
        let non_existent = dir.path().join("non_existent");
        let err = fs.expand_path(&non_existent).unwrap_err();
        match err {
            FileSystemError::IoError(failure) => {
                assert_eq!(failure.path(), Some(non_existent.as_path()));
            }
            other => panic!("expected an IO error, got {other:?}"),
        }

        // A path that is not absolute once expanded is refused rather than
        // resolved against the current directory, whatever the home directory
        // is: `~user` is not expanded.
        for relative in ["relative", "~user/x"] {
            match fs.expand_path(Path::new(relative)).unwrap_err() {
                FileSystemError::IoError(failure) => {
                    assert_eq!(failure.path(), Some(Path::new(relative)));
                    assert_eq!(failure.error().kind(), io::ErrorKind::InvalidInput);
                }
                other => panic!("{relative}: expected an IO error, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_canonicalize() {
        let fs = RealFileSystem;

        // Create a temporary directory with a subdirectory
        let dir = tempdir().unwrap();
        let subdir = dir.path().join("subdir");
        fs::create_dir(&subdir).unwrap();

        // Test canonicalizing a real path
        let canonical = fs.canonicalize(&subdir).unwrap();
        assert!(canonical.is_absolute());

        // Test canonicalizing a non-existent path
        let non_existent = dir.path().join("non_existent");
        let err = fs.canonicalize(&non_existent).unwrap_err();
        assert!(matches!(err, FileSystemError::IoError(_)));
    }

    // A directory and a symlink to it are one file; a second directory is not.
    #[test]
    fn identity_follows_links_and_tells_directories_apart() {
        let fs = RealFileSystem;
        let dir = tempdir().unwrap();
        let one = dir.path().join("one");
        let other = dir.path().join("other");
        let link = dir.path().join("link");
        fs::create_dir(&one).unwrap();
        fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&one, &link).unwrap();

        assert_eq!(fs.identity(&one).unwrap(), fs.identity(&link).unwrap());
        assert_ne!(fs.identity(&one).unwrap(), fs.identity(&other).unwrap());
        assert!(fs.identity(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn test_config_dir() {
        let fs = RealFileSystem;

        // Just test that we get a path (without trying to verify its exact value
        // since it may vary by system)
        let config_dir = fs.config_dir().unwrap();
        assert!(config_dir.is_absolute());
        assert!(config_dir.to_string_lossy().contains("selfie"));
    }

    #[test]
    fn test_permission_denied() {
        // Mode bits do not bind root, so the read would succeed there. The skip
        // says so, since an early return is otherwise indistinguishable from a pass.
        if nix::unistd::Uid::effective().is_root() {
            eprintln!("SKIP test_permission_denied: running as root");
            return;
        }
        let fs = RealFileSystem;
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("no_access.txt");
        fs::write(&file_path, "Hello, world!").unwrap();
        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o000)).unwrap();

        let result = fs.read_file(&file_path);

        match result {
            Err(FileSystemError::IoError(error)) => {
                assert_eq!(error.error().kind(), io::ErrorKind::PermissionDenied);
            }
            other => panic!("reading a 0o000 file returned {other:?}"),
        }
    }

    #[test]
    fn test_read_file_error_handling() {
        let fs = RealFileSystem;

        // Test reading a file that doesn't exist
        let result = fs.read_file(Path::new("/nonexistent/file.txt"));
        assert!(result.is_err());

        match result.unwrap_err() {
            FileSystemError::IoError(io_error) => {
                assert_eq!(io_error.error().kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("Expected IoError with NotFound, got {other:?}"),
        }
    }

    #[test]
    fn test_list_directory_error_handling() {
        let fs = RealFileSystem;

        // Test listing a directory that doesn't exist
        let result = fs.list_directory(Path::new("/nonexistent/directory"));
        assert!(result.is_err());

        match result.unwrap_err() {
            FileSystemError::IoError(io_error) => {
                assert_eq!(io_error.error().kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("Expected IoError with NotFound, got {other:?}"),
        }
    }

    #[test]
    fn test_canonicalize_error_handling() {
        let fs = RealFileSystem;

        // Test canonicalizing a path that doesn't exist
        let result = fs.canonicalize(Path::new("/nonexistent/path"));
        assert!(result.is_err());

        match result.unwrap_err() {
            FileSystemError::IoError(io_error) => {
                assert_eq!(io_error.error().kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("Expected IoError with NotFound, got {other:?}"),
        }
    }

    #[test]
    fn test_filesystem_error_display() {
        let io_error = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "Access denied");
        let fs_error = FileSystemError::IoError(io_error.into());

        assert_eq!(fs_error.to_string(), "IO error: Access denied");

        let home_error = FileSystemError::HomeDirNotFound;
        assert_eq!(home_error.to_string(), "Home directory not found");
    }

    #[test]
    fn test_filesystem_error_from_io_error() {
        let io_error = std::io::Error::other("test error");
        let fs_error = FileSystemError::IoError(io_error.into());

        match fs_error {
            FileSystemError::IoError(inner) => {
                assert_eq!(inner.error().kind(), std::io::ErrorKind::Other);
                assert_eq!(inner.error().to_string(), "test error");
            }
            other => panic!("Expected IoError variant, got {other:?}"),
        }
    }
}

/// A [`TargetPath`] for a test fixture: the writers under test take nothing else.
#[cfg(test)]
fn tp(path: &Path) -> TargetPath {
    super::target::expand_target_path(&RealFileSystem, path.to_str().unwrap())
}

// Names of everything in `dir`, for asserting that no temporary file survived.
#[cfg(test)]
fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

// The permission bits of what `path` resolves to.
#[cfg(test)]
fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

// Answer the mode a file created at `mode` in `dir` gets under this process's umask.
#[cfg(test)]
fn created_at(dir: &Path, mode: u32) -> u32 {
    use std::os::unix::fs::OpenOptionsExt as _;

    let path = dir.join(format!("control-{mode:o}"));
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&path)
        .unwrap();
    mode_of(&path)
}

// Tests for [`FileSystem::write_file_private`].

// Grouped by what each test actually proves.

// The six tests directly below all still pass against a naive `create_dir_all` +
// `fs::write`, so they guard against gross breakage rather than against the defects
// this method exists to fix. Named as that pair rather than as a method: the
// comparison is with the implementation someone might reach for, not with an API
// the port offers.

// Everything in `unix` is load-bearing: against `create_dir_all` + `fs::write`,
// every one of them that runs here fails, and none of the six above does. Three
// are not part of that claim: the `/dev/shm` test is Linux-only,
// `refuses_a_fifo_rather_than_renaming_over_it` would hang on a following
// open rather than fail, and `target_mode_answers_every_permission_bit`
// tests the companion check rather than the writer.
#[cfg(test)]
mod private_write_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn writes_content_to_a_new_file() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("creds");

        assert_eq!(
            RealFileSystem
                .write_file_private(&tp(&target), b"secret", IfPresent::Replace)
                .unwrap(),
            Placed::Written
        );

        assert_eq!(fs::read(&target).unwrap(), b"secret");
    }

    #[test]
    fn replaces_the_content_of_an_existing_file() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("creds");
        fs::write(&target, b"a much longer previous value").unwrap();

        assert_eq!(
            RealFileSystem
                .write_file_private(&tp(&target), b"new", IfPresent::Replace)
                .unwrap(),
            Placed::Written
        );

        // Not merely overwritten in place: nothing of the old value survives.
        assert_eq!(fs::read(&target).unwrap(), b"new");
    }

    #[test]
    fn creates_missing_parent_directories() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("nested").join("deeper").join("creds");

        assert_eq!(
            RealFileSystem
                .write_file_private(&tp(&target), b"secret", IfPresent::Replace)
                .unwrap(),
            Placed::Written
        );

        assert_eq!(fs::read(&target).unwrap(), b"secret");
    }

    #[test]
    fn writes_empty_data() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("creds");

        assert_eq!(
            RealFileSystem
                .write_file_private(&tp(&target), b"", IfPresent::Replace)
                .unwrap(),
            Placed::Written
        );

        assert_eq!(fs::read(&target).unwrap(), b"");
    }

    #[test]
    fn leaves_no_temporary_file_behind_on_success() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("creds");

        assert_eq!(
            RealFileSystem
                .write_file_private(&tp(&target), b"secret", IfPresent::Replace)
                .unwrap(),
            Placed::Written
        );

        assert_eq!(entries(dir.path()), ["creds"]);
    }

    #[test]
    fn leaves_no_temporary_file_behind_when_the_rename_fails() {
        let dir = tempdir().unwrap();
        // A directory at the target path cannot be replaced by a rename, so the
        // write gets as far as the temporary file and then fails. The specific
        // error differs by platform, so only the failure itself is asserted.
        let target = dir.path().join("creds");
        fs::create_dir(&target).unwrap();

        let err = RealFileSystem.write_file_private(&tp(&target), b"secret", IfPresent::Replace);

        assert!(err.is_err());
        assert_eq!(entries(dir.path()), ["creds"]);
    }

    mod unix {
        use super::*;
        use std::os::unix::fs::MetadataExt as _;

        // The security property, asserted the only way that cannot flake: the
        // umask may restrict the mode further than the 0o600 we request, but it
        // can never loosen it, so group and other bits must be clear.
        fn assert_owner_only(path: &Path) {
            assert_eq!(
                mode_of(path) & 0o077,
                0,
                "group/other bits set on {}: {:04o}",
                path.display(),
                mode_of(path)
            );
        }

        #[test]
        fn creates_new_file_owner_only() {
            let dir = tempdir().unwrap();
            let target = dir.path().join("creds");

            assert_eq!(
                RealFileSystem
                    .write_file_private(&tp(&target), b"secret", IfPresent::Replace)
                    .unwrap(),
                Placed::Written
            );

            assert_owner_only(&target);
        }

        #[test]
        fn the_private_executable_writer_creates_an_owner_executable_file() {
            let dir = tempdir().unwrap();
            // A umask hiding group and other execute would also hide a writer that
            // set them, and one hiding the owner's would hide a writer that dropped
            // it, so either leaves this unable to tell a fault from a pass.
            if created_at(dir.path(), 0o711) != 0o711 {
                test_common::skip_unless_ci!(
                    "the_private_executable_writer_creates_an_owner_executable_file",
                    "the ambient umask clears an execute bit, so this cannot tell the owner's \
                     bit from none or from all three",
                );
            }
            let target = dir.path().join("script");

            assert_eq!(
                RealFileSystem
                    .write_file_private_with_mode(
                        &tp(&target),
                        b"secret",
                        IfPresent::Replace,
                        PrivateMode::Usual(OwnerExecute::Yes),
                    )
                    .unwrap(),
                Placed::Written
            );

            assert_owner_only(&target);
            assert_eq!(mode_of(&target), created_at(dir.path(), 0o700));
        }

        // A rewrite creates a fresh file, so the old one's mode is not inherited:
        // execute bits are gained and dropped alike. The plain writer is the
        // provided method, so its case covers the bit it passes.
        #[test]
        fn a_private_write_replaces_an_existing_files_mode() {
            let probe = tempdir().unwrap();
            if created_at(probe.path(), 0o700) != 0o700 {
                test_common::skip_unless_ci!(
                    "a_private_write_replaces_an_existing_files_mode",
                    "the ambient umask clears the owner execute bit, so this cannot tell a \
                     writer that drops it from one that sets it",
                );
            }
            // `None` is the plain writer.
            for (old_mode, execute, expected) in [
                (0o644, Some(OwnerExecute::Yes), 0o700),
                (0o755, None, 0o600),
            ] {
                let dir = tempdir().unwrap();
                let target = dir.path().join("script");
                fs::write(&target, b"old").unwrap();
                fs::set_permissions(&target, fs::Permissions::from_mode(old_mode)).unwrap();

                let written = match execute {
                    Some(execute) => RealFileSystem.write_file_private_with_mode(
                        &tp(&target),
                        b"new",
                        IfPresent::Replace,
                        PrivateMode::Usual(execute),
                    ),
                    None => {
                        RealFileSystem.write_file_private(&tp(&target), b"new", IfPresent::Replace)
                    }
                };
                assert_eq!(written.unwrap(), Placed::Written);

                assert_eq!(
                    mode_of(&target),
                    created_at(dir.path(), expected),
                    "from {old_mode:o}"
                );
                assert_eq!(fs::read(&target).unwrap(), b"new");
            }
        }

        // A given mode is the file's mode whatever the umask, whatever was there
        // before, and from both writers. 0o666 is one no usual umask leaves alone.
        #[test]
        fn a_write_at_a_given_mode_leaves_exactly_that_mode() {
            let given = FileMode::of_bits;
            for before in [None, Some(0o644), Some(0o600), Some(0o755)] {
                let dir = tempdir().unwrap();
                let target = dir.path().join("file");
                let write = |mode: Result<WriteMode, PrivateMode>| {
                    if let Some(before) = before {
                        let _ = fs::remove_file(&target);
                        fs::write(&target, b"old").unwrap();
                        fs::set_permissions(&target, fs::Permissions::from_mode(before)).unwrap();
                    }
                    let (path, replace) = (tp(&target), IfPresent::Replace);
                    let placed = match mode {
                        Ok(mode) => RealFileSystem
                            .write_file_no_follow_with_mode(&path, b"new", replace, mode),
                        Err(mode) => RealFileSystem
                            .write_file_private_with_mode(&path, b"new", replace, mode),
                    };
                    assert_eq!(placed.unwrap(), Placed::Written);
                    assert_eq!(fs::read(&target).unwrap(), b"new");
                    mode_of(&target)
                };
                for mode in [0o666, 0o644, 0o600, 0o400, 0o755] {
                    let left = write(Ok(WriteMode::Exactly(given(mode))));
                    assert_eq!(left, mode, "over {before:?}");
                }
                for (mode, expected) in [(0o600, 0o600), (0o400, 0o400), (0o755, 0o700)] {
                    let left = write(Err(PrivateMode::Exactly(given(mode))));
                    assert_eq!(left, expected, "over {before:?}");
                }
            }
        }

        // Exactly the mode asked for, past the umask, with the same file and bytes.
        #[test]
        fn setting_a_mode_changes_the_mode_and_nothing_else() {
            use std::os::unix::fs::MetadataExt as _;

            let dir = tempdir().unwrap();
            let target = dir.path().join("file");
            fs::write(&target, b"kept").unwrap();
            let inode = fs::metadata(&target).unwrap().ino();
            for mode in [0o600, 0o666, 0o400, 0o755] {
                let set = RealFileSystem
                    .set_mode_if_holding(&tp(&target), b"kept", FileMode::of_bits(mode))
                    .unwrap();
                assert_eq!(set, ModeSet::Set);
                assert_eq!(mode_of(&target), mode);
                assert_eq!(fs::read(&target).unwrap(), b"kept");
                assert_eq!(fs::metadata(&target).unwrap().ino(), inode);
            }
        }

        // Bytes of another length, and other bytes of the same length, are both a change,
        // and so is a file that is gone.
        #[test]
        fn a_file_holding_anything_else_keeps_its_mode() {
            let dir = tempdir().unwrap();
            let target = dir.path().join("file");
            let set = || {
                RealFileSystem
                    .set_mode_if_holding(&tp(&target), b"compared", FileMode::of_bits(0o644))
                    .unwrap()
            };
            for content in ["", "compared and more", "replaced"] {
                fs::write(&target, content).unwrap();
                fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
                assert_eq!(set(), ModeSet::Kept, "{content}");
                assert_eq!(mode_of(&target), 0o600, "{content}");
            }

            fs::remove_file(&target).unwrap();
            assert_eq!(set(), ModeSet::Kept);
        }

        #[test]
        fn restricting_a_mode_gives_the_file_nothing_it_lacks() {
            let dir = tempdir().unwrap();
            let target = dir.path().join("file");
            for (found, mode, left) in [
                (0o644, 0o600, 0o600),
                (0o600, 0o644, 0o600),
                (0o644, 0o700, 0o600),
                (0o400, 0o600, 0o400),
            ] {
                fs::write(&target, b"x").unwrap();
                fs::set_permissions(&target, fs::Permissions::from_mode(found)).unwrap();
                let answer = RealFileSystem
                    .restrict_mode(&tp(&target), FileMode::of_bits(mode))
                    .unwrap();
                assert_eq!((answer.bits(), mode_of(&target)), (found, left));
                fs::remove_file(&target).unwrap();
            }
        }

        // The file a link names, and a directory, keep their modes.
        #[test]
        fn a_mode_is_changed_only_on_a_regular_file() {
            let dir = tempdir().unwrap();
            let (file, link) = (dir.path().join("file"), dir.path().join("link"));
            let (folder, gone) = (dir.path().join("folder"), dir.path().join("gone"));
            fs::write(&file, b"x").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
            std::os::unix::fs::symlink(&file, &link).unwrap();
            fs::create_dir(&folder).unwrap();
            let folder_mode = mode_of(&folder);

            let mode = FileMode::of_bits(0o600);
            let set = |path: &Path| {
                RealFileSystem
                    .set_mode_if_holding(&tp(path), b"x", mode)
                    .map(drop)
            };
            let restrict = |path: &Path| RealFileSystem.restrict_mode(&tp(path), mode).map(drop);
            for change in [&set as &dyn Fn(&Path) -> _, &restrict] {
                assert!(matches!(
                    change(&link),
                    Err(FileSystemError::SymlinkedTarget { points_to: Some(to), .. }) if to == file
                ));
                assert!(matches!(
                    change(&folder),
                    Err(FileSystemError::DirectoryTarget { .. })
                ));
                assert!(matches!(
                    change(&file.join("below")),
                    Err(FileSystemError::BelowNonDirectory { .. })
                ));
            }
            assert!(matches!(restrict(&gone), Err(FileSystemError::IoError(_))));
            assert_eq!((mode_of(&file), mode_of(&folder)), (0o644, folder_mode));
        }

        #[test]
        fn target_mode_answers_every_permission_bit() {
            for mode in [0o700, 0o600, 0o710, 0o701, 0o640] {
                let dir = tempdir().unwrap();
                let target = dir.path().join("script");
                fs::write(&target, b"x").unwrap();
                fs::set_permissions(&target, fs::Permissions::from_mode(mode)).unwrap();

                let found = RealFileSystem.target_mode(&tp(&target)).unwrap();
                assert_eq!(found.bits(), mode);
            }
        }

        #[test]
        fn tightens_mode_of_an_existing_world_readable_file() {
            let dir = tempdir().unwrap();
            let target = dir.path().join("creds");
            fs::write(&target, b"old").unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();

            assert_eq!(
                RealFileSystem
                    .write_file_private(&tp(&target), b"new", IfPresent::Replace)
                    .unwrap(),
                Placed::Written
            );

            // `OpenOptions::mode` applies only when a file is created, so an
            // implementation that opens the target directly would silently leave
            // this at 0644 while passing every other test here.
            assert_owner_only(&target);
            assert_eq!(fs::read(&target).unwrap(), b"new");
        }

        #[test]
        fn replaces_a_symlink_instead_of_writing_through_it() {
            let dir = tempdir().unwrap();
            let elsewhere = dir.path().join("elsewhere");
            fs::write(&elsewhere, b"untouched").unwrap();
            let target = dir.path().join("creds");
            std::os::unix::fs::symlink(&elsewhere, &target).unwrap();

            assert_eq!(
                RealFileSystem
                    .write_file_private(&tp(&target), b"secret", IfPresent::Replace)
                    .unwrap(),
                Placed::Written
            );

            assert_eq!(fs::read(&elsewhere).unwrap(), b"untouched");
            assert!(
                !fs::symlink_metadata(&target)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(fs::read(&target).unwrap(), b"secret");
            assert_owner_only(&target);
        }

        #[test]
        fn does_not_follow_a_dangling_symlink() {
            let dir = tempdir().unwrap();
            let never_created = dir.path().join("never-created");
            let target = dir.path().join("creds");
            std::os::unix::fs::symlink(&never_created, &target).unwrap();

            assert_eq!(
                RealFileSystem
                    .write_file_private(&tp(&target), b"secret", IfPresent::Replace)
                    .unwrap(),
                Placed::Written
            );

            // `fs::write` would have created the file the symlink points at.
            assert!(!never_created.exists());
            assert_eq!(fs::read(&target).unwrap(), b"secret");
            assert_owner_only(&target);
        }

        // The parent flush must not turn a working write into a failure here either.
        // `0o300` lets selfie create a file in the directory and refuses opening it,
        // so only the flush fails.
        #[test]
        fn a_write_only_parent_directory_still_succeeds() {
            if nix::unistd::Uid::effective().is_root() {
                eprintln!("SKIP a_write_only_parent_directory_still_succeeds: running as root");
                return;
            }
            let dir = tempdir().unwrap();
            let parent = dir.path().join("write-only");
            fs::create_dir(&parent).unwrap();
            let target = parent.join("creds");
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o300)).unwrap();

            let result =
                RealFileSystem.write_file_private(&tp(&target), b"secret", IfPresent::Replace);

            // Restore before asserting, so a failure still leaves a removable
            // temporary directory behind.
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();

            assert_eq!(
                result.expect("a write-only parent directory must not fail the write"),
                Placed::Written
            );
            assert_eq!(fs::read(&target).unwrap(), b"secret");
        }

        #[test]
        fn replaces_by_rename_rather_than_truncating_in_place() {
            let dir = tempdir().unwrap();
            let target = dir.path().join("creds");
            fs::write(&target, b"old").unwrap();

            // Holding the original open keeps its inode allocated, so it cannot be
            // recycled for the replacement and make the comparison below flaky.
            let held = fs::File::open(&target).unwrap();
            let before = fs::metadata(&target).unwrap().ino();

            assert_eq!(
                RealFileSystem
                    .write_file_private(&tp(&target), b"new", IfPresent::Replace)
                    .unwrap(),
                Placed::Written
            );

            let after = fs::metadata(&target).unwrap().ino();
            assert_ne!(
                before, after,
                "target kept its inode, so it was modified in place rather than replaced"
            );
            drop(held);
        }

        // A fifo at a secret target is refused, not renamed over: the rename
        // would destroy whatever was reading it, and the secret path checks
        // for exactly this before it resolves the content.
        #[test]
        fn refuses_a_fifo_rather_than_renaming_over_it() {
            use std::os::unix::fs::FileTypeExt as _;

            let dir = tempdir().unwrap();
            let target = dir.path().join("creds");
            nix::unistd::mkfifo(&target, nix::sys::stat::Mode::S_IRWXU).unwrap();

            let err = RealFileSystem
                .write_file_private(&tp(&target), b"secret", IfPresent::Replace)
                .unwrap_err();

            match err {
                FileSystemError::IrregularTarget { kind, .. } => {
                    assert_eq!(kind, IrregularKind::Fifo);
                }
                other => panic!("expected an irregular-target refusal, got {other:?}"),
            }
            assert!(
                fs::symlink_metadata(&target).unwrap().file_type().is_fifo(),
                "the fifo must be left in place"
            );
            assert_eq!(entries(dir.path()), ["creds"]);
        }

        // The failure names the target and the directory that refused the
        // temporary file, as the ordinary writer's does, and the original
        // survives it.
        #[test]
        fn errors_when_the_parent_directory_is_not_writable() {
            if nix::unistd::Uid::effective().is_root() {
                eprintln!("SKIP errors_when_the_parent_directory_is_not_writable: running as root");
                return;
            }
            let dir = tempdir().unwrap();
            let parent = dir.path().join("locked");
            fs::create_dir(&parent).unwrap();
            let target = parent.join("creds");
            // The target must already exist for this to discriminate. Rewriting an
            // existing file needs write permission on the *file*, not on its
            // directory, so a plain `fs::write` succeeds here; an atomic replace
            // still has to create a sibling, so it cannot.
            fs::write(&target, b"old").unwrap();
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o500)).unwrap();

            let err = RealFileSystem
                .write_file_private(&tp(&target), b"secret", IfPresent::Replace)
                .unwrap_err();

            // Restore before asserting, so a failure still leaves a removable
            // temporary directory behind.
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();

            let FileSystemError::IoError(failure) = &err else {
                panic!("got {err:?}");
            };
            assert_eq!(failure.path(), Some(target.as_path()), "{err}");
            assert_eq!(
                failure.temporary_directory(),
                Some(parent.as_path()),
                "{err}"
            );
            assert_eq!(fs::read(&target).unwrap(), b"old", "target was modified");
        }

        // Pins the temporary file to the target's own directory.
        //
        // This is only observable where the target and `$TMPDIR` are on different
        // filesystems: a temporary file created anywhere else would then fail to
        // rename into place with `EXDEV`. On CI runners `/dev/shm` is a tmpfs while
        // `$TMPDIR` is not. Where that does not hold the test cannot discriminate,
        // and ends through `skip_unless_ci!`.
        #[cfg(target_os = "linux")]
        #[test]
        fn creates_the_temporary_file_in_the_targets_own_directory() {
            const NAME: &str = "creates_the_temporary_file_in_the_targets_own_directory";

            let Ok(shm) = fs::metadata("/dev/shm") else {
                test_common::skip_unless_ci!(NAME, "/dev/shm is not present");
            };
            let Ok(tmp) = fs::metadata(std::env::temp_dir()) else {
                test_common::skip_unless_ci!(NAME, "$TMPDIR is not readable");
            };
            if shm.dev() == tmp.dev() {
                test_common::skip_unless_ci!(
                    NAME,
                    "/dev/shm and $TMPDIR are on the same filesystem"
                );
            }
            let Ok(dir) = tempfile::tempdir_in("/dev/shm") else {
                test_common::skip_unless_ci!(NAME, "/dev/shm is not writable");
            };

            let target = dir.path().join("creds");

            assert_eq!(
                RealFileSystem
                    .write_file_private(&tp(&target), b"secret", IfPresent::Replace)
                    .unwrap(),
                Placed::Written
            );

            assert_eq!(fs::read(&target).unwrap(), b"secret");
            assert_owner_only(&target);
        }
    }
}

// Tests for [`FileSystem::write_file_no_follow`].

// The plain-file tests below hold equally for a naive `create_dir_all` + `fs::write`,
// so they guard against gross breakage rather than against the defects this method
// exists to fix.

// In `unix`, each group fails against a different neighbor, which is why all of
// them are here. The three symlink refusal tests fail against the naive pair,
// which follows the link. The two mode tests fail against
// [`FileSystem::write_file_private`], which would tighten a dotfile nobody asked to
// have tightened. `replaces_by_rename_rather_than_truncating_in_place`,
// `errors_when_the_parent_directory_is_not_writable` and
// `a_read_only_existing_file_is_replaced_and_keeps_its_mode` fail against a writer
// that truncates the existing file in place, which is the one a partial write
// damages. `a_symlinked_parent_directory_is_still_followed` passes against all of
// them: it pins a documented limitation so it cannot later be overstated.
#[cfg(test)]
mod no_follow_write_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn execute_bits_reads_only_the_execute_bits_of_a_regular_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("script");
        fs::write(&file, b"x").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o4751)).unwrap();

        assert_eq!(RealFileSystem.execute_bits(&file).bits(), 0o111 & 0o751);
    }

    // A directory, a missing path and a dangling link carry no execute bits, so
    // nothing selfie copies or creates from one becomes executable.
    #[test]
    fn execute_bits_is_none_for_anything_but_a_regular_file() {
        let dir = tempdir().unwrap();
        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("missing"), &dangling).unwrap();

        for path in [
            dir.path().to_path_buf(),
            dir.path().join("missing"),
            dangling,
        ] {
            assert_eq!(
                RealFileSystem.execute_bits(&path),
                ExecuteBits::NONE,
                "{path:?}"
            );
        }
    }

    // A source kept in the repository as a link is read through it, so its mode
    // comes from the same file its content does.
    #[test]
    fn execute_bits_follows_a_link_to_the_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("script");
        fs::write(&file, b"x").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o751)).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();

        assert_eq!(RealFileSystem.execute_bits(&link).bits(), 0o111 & 0o751);
    }

    #[test]
    fn the_executable_writer_creates_a_new_file_with_the_execute_bits_given() {
        let dir = tempdir().unwrap();

        let target = dir.path().join("script");
        assert_eq!(
            RealFileSystem
                .write_file_no_follow_with_mode(
                    &tp(&target),
                    b"new",
                    IfPresent::Replace,
                    WriteMode::Usual(ExecuteBits::of_mode(0o101))
                )
                .unwrap(),
            Placed::Written
        );

        assert_eq!(mode_of(&target), created_at(dir.path(), 0o666 | 0o101));
    }

    #[test]
    fn the_executable_writer_leaves_an_existing_files_mode_alone() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("script");
        fs::write(&target, b"old").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();

        assert_eq!(
            RealFileSystem
                .write_file_no_follow_with_mode(
                    &tp(&target),
                    b"new",
                    IfPresent::Replace,
                    WriteMode::Usual(ExecuteBits::of_mode(0o755)),
                )
                .unwrap(),
            Placed::Written
        );

        assert_eq!(mode_of(&target), 0o640);
        assert_eq!(fs::read(&target).unwrap(), b"new");
    }

    #[test]
    fn writes_content_to_a_new_file() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("config");

        assert_eq!(
            RealFileSystem
                .write_file_no_follow(&tp(&target), b"content", IfPresent::Replace)
                .unwrap(),
            Placed::Written
        );

        assert_eq!(fs::read(&target).unwrap(), b"content");
    }

    #[test]
    fn replaces_the_content_of_an_existing_file() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("config");
        fs::write(&target, b"a much longer previous value").unwrap();

        assert_eq!(
            RealFileSystem
                .write_file_no_follow(&tp(&target), b"new", IfPresent::Replace)
                .unwrap(),
            Placed::Written
        );

        // Nothing of the old value survives past the new one.
        assert_eq!(fs::read(&target).unwrap(), b"new");
    }

    #[test]
    fn creates_missing_parent_directories() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("nested").join("deeper").join("config");

        assert_eq!(
            RealFileSystem
                .write_file_no_follow(&tp(&target), b"content", IfPresent::Replace)
                .unwrap(),
            Placed::Written
        );

        assert_eq!(fs::read(&target).unwrap(), b"content");
    }

    #[test]
    fn writes_empty_data() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("config");

        assert_eq!(
            RealFileSystem
                .write_file_no_follow(&tp(&target), b"", IfPresent::Replace)
                .unwrap(),
            Placed::Written
        );

        assert_eq!(fs::read(&target).unwrap(), b"");
    }

    #[test]
    fn leaves_no_temporary_file_behind_on_success() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("config");

        assert_eq!(
            RealFileSystem
                .write_file_no_follow(&tp(&target), b"content", IfPresent::Replace)
                .unwrap(),
            Placed::Written
        );

        assert_eq!(entries(dir.path()), ["config"]);
    }

    #[test]
    fn leaves_no_temporary_file_behind_when_the_rename_fails() {
        let dir = tempdir().unwrap();
        // A directory at the target cannot be replaced by a rename, so the write
        // gets as far as the temporary file and then fails.
        let target = dir.path().join("config");
        fs::create_dir(&target).unwrap();

        let err = RealFileSystem.write_file_no_follow(&tp(&target), b"content", IfPresent::Replace);

        assert!(err.is_err());
        assert_eq!(entries(dir.path()), ["config"]);
    }

    #[test]
    fn a_directory_at_the_target_is_named_as_a_directory() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("config");
        fs::create_dir(&target).unwrap();

        let err = RealFileSystem
            .write_file_no_follow(&tp(&target), b"content", IfPresent::Replace)
            .unwrap_err();

        // Named as what is there. Misclassifying it would report "target is a
        // symlink" for a path that is nothing of the kind.
        assert!(
            matches!(err, FileSystemError::DirectoryTarget { .. }),
            "expected a directory at the target, got {err:?}"
        );
    }

    mod unix {
        use super::*;

        #[test]
        fn refuses_a_symlink_and_leaves_its_destination_alone() {
            let dir = tempdir().unwrap();
            let destination = dir.path().join("destination");
            fs::write(&destination, b"untouched").unwrap();
            let target = dir.path().join("config");
            std::os::unix::fs::symlink(&destination, &target).unwrap();

            let err = RealFileSystem
                .write_file_no_follow(&tp(&target), b"content", IfPresent::Replace)
                .unwrap_err();

            assert!(matches!(err, FileSystemError::SymlinkedTarget { .. }));
            assert_eq!(fs::read(&destination).unwrap(), b"untouched");
            assert!(
                fs::symlink_metadata(&target)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "the link itself must be left in place"
            );
        }

        #[test]
        fn refuses_a_dangling_symlink_without_creating_its_destination() {
            let dir = tempdir().unwrap();
            let never_created = dir.path().join("never-created");
            let target = dir.path().join("config");
            std::os::unix::fs::symlink(&never_created, &target).unwrap();

            let err = RealFileSystem
                .write_file_no_follow(&tp(&target), b"content", IfPresent::Replace)
                .unwrap_err();

            assert!(matches!(err, FileSystemError::SymlinkedTarget { .. }));
            // `fs::write` would have created the file the link points at, which is
            // the case a caller cannot see by looking at the target afterwards.
            assert!(!never_created.exists());
        }

        #[test]
        fn the_refusal_names_the_destination() {
            let dir = tempdir().unwrap();
            let destination = dir.path().join("destination");
            let target = dir.path().join("config");
            std::os::unix::fs::symlink(&destination, &target).unwrap();

            match RealFileSystem
                .write_file_no_follow(&tp(&target), b"content", IfPresent::Replace)
                .unwrap_err()
            {
                FileSystemError::SymlinkedTarget { path, points_to } => {
                    // Without the destination a user is told their deploy was
                    // refused but not where the link would have sent it, which is
                    // the one fact they need in order to act.
                    assert_eq!(path, target);
                    assert_eq!(points_to.as_deref(), Some(destination.as_path()));
                }
                other => panic!("expected SymlinkedTarget, got {other:?}"),
            }
        }

        // An executable dotfile stays executable, and so do the group and other
        // bits the user set; `write_file_private` would discard the mode.

        // The fixture has bits an ordinary umask strips: a writer passing the
        // mode through the creating `open` comes back `0o745` under `022` and
        // would pass at `0o755`. Where the umask strips nothing the two are
        // indistinguishable, so the test skips instead of asserting vacuously.

        // The control creates a file through `open` with the fixture mode, so
        // it shows whether this umask strips anything. `fs::write` asks for
        // `0o666`, which has no execute bit to strip, so a control made with it
        // could never come back `0o767` and the guard would never fire.
        #[test]
        fn leaves_an_existing_files_mode_alone() {
            let dir = tempdir().unwrap();
            if created_at(dir.path(), 0o767) == 0o767 {
                test_common::skip_unless_ci!(
                    "leaves_an_existing_files_mode_alone",
                    "the ambient umask strips no bits from 0o767, so this cannot tell the two apart",
                );
            }

            let target = dir.path().join("script");
            fs::write(&target, b"old").unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o767)).unwrap();

            assert_eq!(
                RealFileSystem
                    .write_file_no_follow(&tp(&target), b"new", IfPresent::Replace)
                    .unwrap(),
                Placed::Written
            );

            assert_eq!(mode_of(&target), 0o767);
        }

        #[test]
        fn creates_a_new_file_at_the_umask_default_not_owner_only() {
            let dir = tempdir().unwrap();
            // The control establishes what an ordinary write produces here. Without
            // it, an implementation that made every target owner-only would pass
            // under a restrictive umask, which is the vacuous pass this guards
            // against -- an ordinary dotfile is not a credential and this method
            // must not quietly tighten one.
            let control = dir.path().join("control");
            // `fs::write` rather than a port method: the control has to be an
            // *ordinary* write, and every writer the port still offers has a
            // property under test here.
            fs::write(&control, b"x").unwrap();
            if mode_of(&control) & 0o077 == 0 {
                test_common::skip_unless_ci!(
                    "creates_a_new_file_at_the_umask_default_not_owner_only",
                    "the ambient umask makes ordinary writes owner-only, so this cannot tell the \
                     two apart",
                );
            }

            let target = dir.path().join("config");
            assert_eq!(
                RealFileSystem
                    .write_file_no_follow(&tp(&target), b"content", IfPresent::Replace)
                    .unwrap(),
                Placed::Written
            );

            assert_eq!(mode_of(&target), mode_of(&control));
        }

        #[test]
        fn a_symlinked_parent_directory_is_still_followed() {
            let dir = tempdir().unwrap();
            let real = dir.path().join("real");
            fs::create_dir(&real).unwrap();
            let linked = dir.path().join("linked");
            std::os::unix::fs::symlink(&real, &linked).unwrap();

            assert_eq!(
                RealFileSystem
                    .write_file_no_follow(
                        &tp(&linked.join("config")),
                        b"content",
                        IfPresent::Replace
                    )
                    .unwrap(),
                Placed::Written
            );

            // Asserted rather than only documented, so the limitation cannot be
            // quietly overstated later: the symlink check covers the final
            // component only.
            assert!(real.join("config").exists());
        }

        #[test]
        fn replaces_by_rename_rather_than_truncating_in_place() {
            use std::os::unix::fs::MetadataExt as _;

            let dir = tempdir().unwrap();
            let target = dir.path().join("config");
            fs::write(&target, b"old").unwrap();

            // Holding the original open keeps its inode allocated, so it cannot be
            // recycled for the replacement and make the comparison below flaky.
            let held = fs::File::open(&target).unwrap();
            let before = fs::metadata(&target).unwrap().ino();

            assert_eq!(
                RealFileSystem
                    .write_file_no_follow(&tp(&target), b"new", IfPresent::Replace)
                    .unwrap(),
                Placed::Written
            );

            // A truncate-in-place writer that fails part way leaves the user's
            // file holding whatever it got to. Replacing the name is what makes a
            // partial write land in the temporary file instead.
            let after = fs::metadata(&target).unwrap().ino();
            assert_ne!(
                before, after,
                "target kept its inode, so it was modified in place rather than replaced"
            );
            drop(held);
        }

        // Rewriting an existing file needs write permission on the file, not on
        // its directory, so a truncate-in-place writer succeeds here. An atomic
        // replace has to create a sibling, so it cannot, and the original must
        // survive the failure untouched.
        //
        // The failure has to say which file it was writing: an apply over many
        // dotfiles otherwise reports "Permission denied" and nothing else. It
        // names the directory too, since that is what refused the temporary file.
        #[test]
        fn errors_when_the_parent_directory_is_not_writable() {
            if nix::unistd::Uid::effective().is_root() {
                eprintln!("SKIP errors_when_the_parent_directory_is_not_writable: running as root");
                return;
            }
            let dir = tempdir().unwrap();
            let parent = dir.path().join("locked");
            fs::create_dir(&parent).unwrap();
            let target = parent.join("config");
            fs::write(&target, b"old").unwrap();
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o500)).unwrap();

            let err = RealFileSystem
                .write_file_no_follow(&tp(&target), b"new", IfPresent::Replace)
                .unwrap_err();

            // Restore before asserting, so a failure still leaves a removable
            // temporary directory behind.
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();

            let FileSystemError::IoError(failure) = &err else {
                panic!("got {err:?}");
            };
            assert_eq!(failure.path(), Some(target.as_path()), "{err}");
            assert_eq!(
                failure.temporary_directory(),
                Some(parent.as_path()),
                "{err}"
            );
            assert_eq!(fs::read(&target).unwrap(), b"old", "target was modified");
        }

        // The directory, not the file, decides whether a name can be replaced, so
        // a read-only target is replaced and comes back read-only.
        #[test]
        fn a_read_only_existing_file_is_replaced_and_keeps_its_mode() {
            if nix::unistd::Uid::effective().is_root() {
                eprintln!(
                    "SKIP a_read_only_existing_file_is_replaced_and_keeps_its_mode: running as root"
                );
                return;
            }
            let dir = tempdir().unwrap();
            let target = dir.path().join("config");
            fs::write(&target, b"old").unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o444)).unwrap();

            assert_eq!(
                RealFileSystem
                    .write_file_no_follow(&tp(&target), b"new", IfPresent::Replace)
                    .unwrap(),
                Placed::Written
            );

            assert_eq!(fs::read(&target).unwrap(), b"new");
            assert_eq!(mode_of(&target), 0o444);
        }

        // The directory fsync must not turn a working write into a failure.
        //
        // Opening a directory needs read permission; writing a file in it needs
        // write and execute. So `0o300` is a directory selfie can write into and
        // cannot open -- only the directory fsync fails, with `EACCES`. Making
        // that fatal would break deploys into any write-only directory.
        //
        // The mode is the whole fixture: at `0o700` this passes against a fatal
        // implementation too, and proves nothing. selfie-aub
        #[test]
        fn a_write_only_parent_directory_still_succeeds() {
            if nix::unistd::Uid::effective().is_root() {
                eprintln!("SKIP a_write_only_parent_directory_still_succeeds: running as root");
                return;
            }
            let dir = tempdir().unwrap();
            let parent = dir.path().join("write-only");
            fs::create_dir(&parent).unwrap();
            let target = parent.join("config");
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o300)).unwrap();

            let result =
                RealFileSystem.write_file_no_follow(&tp(&target), b"content", IfPresent::Replace);

            // Restore before asserting, so a failure still leaves a removable
            // temporary directory behind.
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();

            assert_eq!(
                result.expect("a write-only parent directory must not fail the write"),
                Placed::Written
            );
            assert_eq!(fs::read(&target).unwrap(), b"content");
        }
    }
}

// Targets that are neither absent nor a regular file.

// Unix-only: fifos, sockets and device nodes are Unix file types, and
// `irregular_target_refusal` answers `None` everywhere else by construction.

// A fifo is the reason this exists. Opening one blocks until the other end is
// opened — for reading *and* for writing — so a test that reaches the unguarded
// path does not fail, it **hangs**, and a hang is scored as neither pass nor
// fail. Every test here that could reach an open runs the call on a blocking
// thread and times out the handle, so the failure mode is a failed assertion
// rather than a wedged run. `tokio::time::timeout` around the call itself would
// not do: these are synchronous, so the future polls the blocking call inline
// and the timer never gets to run.
#[cfg(test)]
mod irregular_targets {
    use super::*;
    use std::io::Read as _;
    use std::time::Duration;
    use tempfile::tempdir;

    // A `TargetPath` for `path`, unresolved as the type requires.
    fn tp(path: &Path) -> TargetPath {
        crate::fs::target::expand_target_path(&RealFileSystem, path.to_str().unwrap())
    }

    // A fifo, and a scoped temp dir to keep it in.
    fn fifo_in(dir: &Path) -> PathBuf {
        let path = dir.join("target");
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).unwrap();
        path
    }

    // Run a blocking filesystem call with a deadline.
    //
    // Returns `None` if it did not finish, which is how a regression that
    // reintroduces the hang reports itself as a test failure. The blocked thread
    // is left behind deliberately: it cannot be canceled, and the process is
    // about to end.
    fn with_deadline<T, F>(f: F) -> Option<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(5)).ok()
    }

    #[test]
    fn a_fifo_is_named_as_one() {
        let dir = tempdir().unwrap();
        let fifo = fifo_in(dir.path());

        match irregular_refusal(&fifo) {
            Some(FileSystemError::IrregularTarget { kind, path }) => {
                assert_eq!(kind, IrregularKind::Fifo);
                assert_eq!(path, fifo);
            }
            other => panic!("expected an irregular-target refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_socket_is_named_as_one() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("target");
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();

        match irregular_refusal(&path) {
            Some(FileSystemError::IrregularTarget { kind, .. }) => {
                assert_eq!(kind, IrregularKind::Socket)
            }
            other => panic!("expected an irregular-target refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_character_device_is_named_as_one() {
        match irregular_refusal(Path::new("/dev/null")) {
            Some(FileSystemError::IrregularTarget { kind, .. }) => {
                assert_eq!(kind, IrregularKind::CharacterDevice);
            }
            other => panic!("expected an irregular-target refusal, got {other:?}"),
        }
    }

    // The controls: an ordinary target, and one that is not there yet.
    #[test]
    fn a_regular_file_and_an_absent_path_are_not_refused() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("regular");
        fs::write(&file, b"content").unwrap();

        assert!(irregular_refusal(&file).is_none());
        assert!(irregular_refusal(&dir.path().join("absent")).is_none());
    }

    // A symlink to a fifo is refused, because the read that follows would follow
    // the link and block on the fifo.
    //
    // The whole reason this question is asked with a *following* stat. With
    // `symlink_metadata` — the syscall `symlink_refusal` uses — this answers
    // `None`, the target read follows the link, and apply hangs exactly as it
    // did before the guard existed. The guard would have looked present and
    // done nothing.
    #[test]
    fn a_symlink_to_a_fifo_is_refused() {
        let dir = tempdir().unwrap();
        let fifo = fifo_in(dir.path());
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&fifo, &link).unwrap();

        match irregular_refusal(&link) {
            Some(FileSystemError::IrregularTarget { kind, .. }) => {
                assert_eq!(kind, IrregularKind::Fifo);
            }
            other => panic!("a link to a fifo must be refused, got {other:?}"),
        }
    }

    // A symlink to a regular file is not this check's business.
    //
    // It is `symlink_refusal`'s, and answering here too would report one problem
    // in two voices.
    #[test]
    fn a_symlink_to_a_regular_file_is_left_to_the_symlink_check() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("regular");
        fs::write(&file, b"content").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();

        assert!(irregular_refusal(&link).is_none());
        assert!(symlink_refusal(&link).is_some(), "control: it is a symlink");
    }

    // A dangling link has nothing to open, so it is not irregular.
    #[test]
    fn a_dangling_symlink_is_not_irregular() {
        let dir = tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &link).unwrap();

        assert!(irregular_refusal(&link).is_none());
        assert!(symlink_refusal(&link).is_some(), "control: it is a symlink");
    }

    // The writer refuses a fifo with no reader, and does not block doing it: the
    // refusal comes from a stat, and a stat never blocks on a fifo.
    #[test]
    fn the_writer_refuses_a_readerless_fifo_without_blocking() {
        let dir = tempdir().unwrap();
        let fifo = fifo_in(dir.path());

        let result = with_deadline(move || {
            RealFileSystem.write_file_no_follow(&tp(&fifo), b"data", IfPresent::Replace)
        })
        .expect("writing a readerless fifo must not block");

        match result {
            Err(FileSystemError::IrregularTarget { kind, .. }) => {
                assert_eq!(kind, IrregularKind::Fifo);
            }
            other => panic!("expected an irregular-target refusal, got {other:?}"),
        }
    }

    // A fifo with a reader attached is refused the same way, and the reader
    // receives nothing: the refusal precedes any open of the target. The reader
    // is opened by this thread -- a reader thread could not signal readiness,
    // because its own open would block until a writer arrived.
    #[test]
    fn the_writer_refuses_a_fifo_that_has_a_reader() {
        use std::os::unix::fs::OpenOptionsExt as _;

        let dir = tempdir().unwrap();
        let fifo = fifo_in(dir.path());

        let mut reader = fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits())
            .open(&fifo)
            .expect("a reader may open a fifo with O_NONBLOCK before any writer");

        let target = fifo.clone();
        let result = with_deadline(move || {
            RealFileSystem.write_file_no_follow(&tp(&target), b"data", IfPresent::Replace)
        })
        .expect("the open cannot block while a reader is attached");

        match result {
            Err(FileSystemError::IrregularTarget { kind, .. }) => {
                assert_eq!(kind, IrregularKind::Fifo);
            }
            other => panic!("expected an irregular-target refusal, got {other:?}"),
        }

        let mut buf = [0u8; 16];
        let read = reader.read(&mut buf);
        assert!(
            matches!(&read, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
                || matches!(&read, Ok(0)),
            "nothing may reach the reader: the refusal must precede the write, got {read:?}"
        );
    }

    // The writer refuses a character device rather than writing to it.
    #[test]
    fn the_writer_refuses_a_character_device() {
        let err = RealFileSystem
            .write_file_no_follow(&tp(Path::new("/dev/null")), b"data", IfPresent::Replace)
            .unwrap_err();

        match err {
            FileSystemError::IrregularTarget { kind, .. } => {
                assert_eq!(kind, IrregularKind::CharacterDevice);
            }
            other => panic!("expected an irregular-target refusal, got {other:?}"),
        }
    }
}

// The target reader. Each refusal is asserted by variant, because the classifier
// above it maps variants to states: a link read as `NotFound` would deploy over it.
#[cfg(test)]
mod no_follow_read_tests {
    use super::*;
    use std::time::Duration;
    use tempfile::tempdir;

    fn tp(path: &Path) -> TargetPath {
        crate::fs::target::expand_target_path(&RealFileSystem, path.to_str().unwrap())
    }

    fn read(path: &Path) -> Result<TargetRead, FileSystemError> {
        RealFileSystem.read_file_no_follow(&tp(path))
    }

    // Followed, a link is read as what it names: a link to a socket, which cannot
    // be opened, is named from a following stat, and a link loop is a link. The
    // removal's look depends on both, since either is a change.
    #[test]
    fn a_followed_link_is_named_by_what_it_points_at() {
        let dir = tempdir().unwrap();
        let socket = dir.path().join("socket");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let to_socket = dir.path().join("to-socket");
        std::os::unix::fs::symlink(&socket, &to_socket).unwrap();
        let looped = dir.path().join("loop");
        std::os::unix::fs::symlink(&looped, &looped).unwrap();
        let file = dir.path().join("file");
        fs::write(&file, b"bytes").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o751)).unwrap();
        let to_file = dir.path().join("to-file");
        std::os::unix::fs::symlink(&file, &to_file).unwrap();

        assert!(
            matches!(
                read_target(&to_socket, Links::Followed),
                Ok(TargetRead::Irregular {
                    kind: crate::fs::IrregularKind::Socket
                })
            ),
            "{:?}",
            read_target(&to_socket, Links::Followed)
        );
        assert!(
            matches!(
                read_target(&looped, Links::Followed),
                Ok(TargetRead::Link { .. })
            ),
            "{:?}",
            read_target(&looped, Links::Followed)
        );
        assert!(
            matches!(
                read_target(&to_file, Links::Followed),
                Ok(TargetRead::Bytes { ref bytes, mode })
                    if bytes == b"bytes" && mode.bits() == 0o751
            ),
            "{:?}",
            read_target(&to_file, Links::Followed)
        );
        // Control: not followed, the same link is a link.
        assert!(matches!(
            read_target(&to_file, Links::NotFollowed),
            Ok(TargetRead::Link { .. })
        ));
    }

    #[test]
    fn a_regular_file_is_read() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("target");
        fs::write(&file, b"\xffbytes").unwrap();

        assert!(matches!(
            read(&file).unwrap(),
            TargetRead::Bytes { bytes, .. } if bytes == b"\xffbytes"
        ));
    }

    // The mode is that of the file read, each bit on its own.
    #[test]
    fn a_regular_files_mode_comes_with_its_bytes() {
        for mode in [
            0o600, 0o700, 0o640, 0o620, 0o610, 0o604, 0o602, 0o601, 0o751,
        ] {
            let dir = tempdir().unwrap();
            let file = dir.path().join("target");
            fs::write(&file, b"x").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();

            let read = read(&file).unwrap();
            assert!(
                matches!(read, TargetRead::Bytes { mode: found, .. } if found.bits() == mode),
                "{mode:o}: {read:?}"
            );
        }
    }

    #[test]
    fn a_symlink_is_refused_and_its_destination_is_not_read() {
        let dir = tempdir().unwrap();
        let destination = dir.path().join("destination");
        fs::write(&destination, b"SOMEONE ELSE'S").unwrap();
        let link = dir.path().join("target");
        std::os::unix::fs::symlink(&destination, &link).unwrap();

        assert!(matches!(
            read(&link).unwrap(),
            TargetRead::Link { points_to: Some(found) } if found == destination
        ));
    }

    // A dangling link is a link, not an absent target: reading it as absent would
    // send a deploy to create whatever it points at.
    #[test]
    fn a_dangling_symlink_is_refused_as_a_link() {
        let dir = tempdir().unwrap();
        let link = dir.path().join("target");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &link).unwrap();

        assert!(matches!(read(&link), Ok(TargetRead::Link { .. })));
    }

    // `ELOOP` from a loop above the target is not a link at the target, and must
    // not be reported as one.
    #[test]
    fn a_loop_above_the_target_is_an_io_error() {
        let dir = tempdir().unwrap();
        let looped = dir.path().join("loop");
        std::os::unix::fs::symlink(&looped, &looped).unwrap();

        assert!(matches!(
            read(&looped.join("target")),
            Err(FileSystemError::IoError(_))
        ));
    }

    // Returns inside the deadline rather than waiting for a writer, and names the
    // fifo rather than handing back the nothing a non-blocking read of it yields.
    #[test]
    fn a_readerless_fifo_is_refused_without_blocking() {
        let dir = tempdir().unwrap();
        let fifo = dir.path().join("target");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(read(&fifo));
        });
        let result = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reading a readerless fifo must not block");

        assert!(matches!(
            result.unwrap(),
            TargetRead::Irregular {
                kind: crate::fs::IrregularKind::Fifo
            }
        ));
    }

    // A fifo selfie may not open is still named as one: the open fails with
    // `EACCES`, and the non-following stat says what is there.
    #[test]
    fn a_fifo_that_cannot_be_opened_is_still_a_fifo() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempdir().unwrap();
        let fifo = dir.path().join("target");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IWUSR).unwrap();
        fs::set_permissions(&fifo, fs::Permissions::from_mode(0o200)).unwrap();
        let opens = {
            use std::os::unix::fs::OpenOptionsExt as _;
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits())
                .open(&fifo)
                .is_ok()
        };
        if opens {
            eprintln!("SKIP a_fifo_that_cannot_be_opened_is_still_a_fifo: running as root");
            return;
        }

        assert!(matches!(
            read(&fifo).unwrap(),
            TargetRead::Irregular {
                kind: crate::fs::IrregularKind::Fifo
            }
        ));
    }

    #[test]
    fn a_directory_is_named_as_one() {
        let dir = tempdir().unwrap();
        assert!(matches!(read(dir.path()).unwrap(), TargetRead::Directory));
    }

    // A directory selfie may not open is still a directory, not a read that failed:
    // the remedy is to move it, not to fix its permissions.
    #[test]
    fn a_directory_that_cannot_be_opened_is_still_a_directory() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempdir().unwrap();
        let closed = dir.path().join("target");
        fs::create_dir(&closed).unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o300)).unwrap();
        let opens = fs::File::open(&closed).is_ok();
        let answer = read(&closed);
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
        if opens {
            eprintln!(
                "SKIP a_directory_that_cannot_be_opened_is_still_a_directory: running as root"
            );
            return;
        }

        assert!(matches!(answer.unwrap(), TargetRead::Directory));
    }

    #[test]
    fn nothing_there_is_absent() {
        let dir = tempdir().unwrap();
        assert!(matches!(
            read(&dir.path().join("absent")).unwrap(),
            TargetRead::Absent
        ));
    }

    // Below a regular file nothing can be, and the read says so, naming the file:
    // `ENOTDIR`, which the open would otherwise fold into "nothing there".
    #[test]
    fn a_path_below_a_regular_file_names_the_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, b"plain").unwrap();
        assert!(matches!(
            read(&file.join("target")).unwrap(),
            TargetRead::BelowNonDirectory { parent: Some(parent) } if parent == file
        ));
    }
}

// These tests pin the open-only probe. It must refuse exactly what the read would
// fail to open, and answer everything the read names as a state of its own with
// `None`.
#[cfg(test)]
mod open_for_read_tests {
    use super::*;
    use std::time::Duration;
    use tempfile::tempdir;

    fn probe(path: &Path) -> Option<OpenRefusal> {
        RealFileSystem.open_for_read_refusal(&crate::fs::target::repository_path(path))
    }

    #[test]
    fn a_file_it_may_not_read_is_refused_and_one_it_may_is_not() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("creds");
        std::fs::write(&file, "x").unwrap();
        assert!(probe(&file).is_none());

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o200)).unwrap();
        if std::fs::read(&file).is_ok() {
            eprintln!("SKIP a_file_it_may_not_read_is_refused: mode bits do not bite");
            return;
        }
        // A file is there, so the refusal says it is unreadable, not unknown.
        assert!(
            matches!(probe(&file), Some(OpenRefusal::Unreadable(_))),
            "a file the read cannot open must be refused as unreadable"
        );
    }

    // Each of these is a state the read reports without an error, so the probe
    // leaves it to the question that owns it.
    #[test]
    fn nothing_there_a_link_and_a_path_below_a_file_are_not_refusals() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("plain");
        std::fs::write(&file, "x").unwrap();
        let unreadable = dir.path().join("unreadable");
        std::fs::write(&unreadable, "x").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o200)).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&unreadable, &link).unwrap();

        assert!(probe(&dir.path().join("absent")).is_none());
        assert!(probe(&file.join("below")).is_none());
        assert!(
            probe(&link).is_none(),
            "a link is left to the symlink question, even one to a file that would refuse"
        );
    }

    // A directory the open is refused on, and a socket, which cannot be opened at
    // all, are states the read names. The probe must not word either as a file that
    // could not be read.
    #[test]
    fn a_directory_or_socket_that_will_not_open_is_not_a_refusal() {
        let dir = tempdir().unwrap();
        let closed = dir.path().join("closed");
        std::fs::create_dir(&closed).unwrap();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
        let socket = dir.path().join("sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();

        let closed_answer = probe(&closed);
        let socket_answer = probe(&socket);
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert!(closed_answer.is_none(), "got: {closed_answer:?}");
        assert!(socket_answer.is_none(), "got: {socket_answer:?}");
    }

    // `O_NONBLOCK` is what keeps this from waiting for a writer.
    #[test]
    fn a_fifo_is_opened_without_waiting() {
        let dir = tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(probe(&fifo).is_none()).unwrap());
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(true));
    }
}

#[cfg(test)]
mod directory_state_tests {
    use super::*;
    use tempfile::tempdir;

    // Against the real file system rather than a mock: every one of these is a
    // statement about what two syscalls return for a shape on disk, and a mock would
    // only restate the expectation.
    //
    // The errnos are the ones darwin returns, measured rather than assumed: reading a
    // reason off the wrong errno reports a dangling link as "nothing there".

    #[test]
    fn a_directory_is_a_directory() {
        let dir = tempdir().unwrap();
        assert!(matches!(
            RealFileSystem.directory_state(dir.path()),
            DirectoryState::Directory
        ));
    }

    #[test]
    fn nothing_at_the_path_is_absent_and_empty() {
        let dir = tempdir().unwrap();
        match RealFileSystem.directory_state(&dir.path().join("nowhere")) {
            DirectoryState::Absent(AbsentReason::Empty) => {}
            other => panic!("expected an empty path, got {other:?}"),
        }
    }

    #[test]
    fn a_plain_file_is_absent_and_occupied() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("plain");
        std::fs::write(&file, "x").unwrap();
        match RealFileSystem.directory_state(&file) {
            DirectoryState::Absent(AbsentReason::Occupied { kind }) => {
                assert_eq!(kind, "regular file");
            }
            other => panic!("expected an occupied path, got {other:?}"),
        }
    }

    #[test]
    fn a_fifo_is_absent_and_occupied_by_name() {
        let dir = tempdir().unwrap();
        let pipe = dir.path().join("pipe");
        nix::unistd::mkfifo(pipe.as_path(), nix::sys::stat::Mode::S_IRWXU).unwrap();
        match RealFileSystem.directory_state(&pipe) {
            DirectoryState::Absent(AbsentReason::Occupied { kind }) => {
                assert_eq!(kind, "named pipe (fifo)");
            }
            other => panic!("expected a fifo, got {other:?}"),
        }
    }

    // The case `selfie-l600` is about. A following stat answers `NotFound` here, so a
    // classifier that followed first would call this empty and offer a `mkdir -p` that
    // fails with "No such file or directory".
    #[test]
    fn a_dangling_symlink_is_absent_as_a_link_and_names_its_destination() {
        let dir = tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &link).unwrap();
        match RealFileSystem.directory_state(&link) {
            DirectoryState::Absent(AbsentReason::DanglingSymlink { points_to }) => {
                assert!(
                    points_to.is_some_and(|p| p.ends_with("nowhere")),
                    "the destination must be named"
                );
            }
            other => panic!("expected a dangling link, got {other:?}"),
        }
    }

    // A trailing slash makes a stat follow the link, where it would answer
    // "nothing there". The same link must classify the same way with or without
    // one, and so must a link to a file.
    #[test]
    fn a_trailing_slash_does_not_change_what_a_link_is() {
        let dir = tempdir().unwrap();
        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &dangling).unwrap();
        let file = dir.path().join("plain");
        std::fs::write(&file, "x").unwrap();
        let to_file = dir.path().join("to-file");
        std::os::unix::fs::symlink(&file, &to_file).unwrap();

        let slashed = |path: &Path| PathBuf::from(format!("{}/", path.display()));
        assert!(matches!(
            RealFileSystem.directory_state(&slashed(&dangling)),
            DirectoryState::Absent(AbsentReason::DanglingSymlink { .. })
        ));
        assert!(matches!(
            RealFileSystem.directory_state(&slashed(&to_file)),
            DirectoryState::Absent(AbsentReason::Occupied { .. })
        ));
    }

    #[test]
    fn a_symlink_to_a_directory_is_a_directory() {
        let dir = tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(matches!(
            RealFileSystem.directory_state(&link),
            DirectoryState::Directory
        ));
    }

    // A loop is a check that could not be made, not evidence about contents. Calling
    // it unlistable would claim a directory is there.
    #[test]
    fn a_symlink_loop_is_unknown() {
        let dir = tempdir().unwrap();
        let link = dir.path().join("loop");
        std::os::unix::fs::symlink(&link, &link).unwrap();
        match RealFileSystem.directory_state(&link) {
            DirectoryState::Unknown(_) => {}
            other => panic!("expected unknown, got {other:?}"),
        }
    }

    // A dangling link above the path answers `ENOENT`, as an empty path does, and
    // `mkdir -p` cannot create through it. The link is named as the component in the
    // way, which is not the empty reason a creation command answers.
    #[test]
    fn a_path_below_a_dangling_symlink_names_the_link_rather_than_being_empty() {
        let dir = tempdir().unwrap();
        let link = dir.path().join("dangling-link");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &link).unwrap();

        // Relative as well as absolute: a relative path's shallowest ancestor is the
        // empty path, which must not end the walk before the link is reached.
        let relative_link = relative_to_working_directory(&link);
        for (path, named) in [
            (link.join("child"), link.clone()),
            (relative_link.join("child"), relative_link.clone()),
        ] {
            match RealFileSystem.directory_state(&path) {
                DirectoryState::Absent(AbsentReason::ParentNotADirectory { parent }) => {
                    assert_eq!(
                        parent,
                        named,
                        "the link must be named for {}",
                        path.display()
                    );
                }
                other => panic!(
                    "{} is below a dangling link, not empty, got {other:?}",
                    path.display()
                ),
            }
        }
    }

    // `path` spelled relative to the process's working directory, by climbing to the
    // root with `..` and descending again, so a test can drive a relative path
    // without changing the working directory every other test shares.
    fn relative_to_working_directory(path: &Path) -> PathBuf {
        let cwd = std::env::current_dir().unwrap();
        let mut relative = PathBuf::new();
        for _ in cwd.components().skip(1) {
            relative.push("..");
        }
        relative.join(path.strip_prefix("/").unwrap())
    }

    // The control: a path genuinely missing below a real directory, below a live
    // symlink to one, and below a parent that is missing too, stays empty and keeps
    // the creation command. The live link is what fails if the walk stops following
    // symlinks and calls every one of them dangling.
    #[test]
    fn a_missing_path_below_a_real_directory_stays_empty() {
        let dir = tempdir().unwrap();
        let real = dir.path().join("real-dir");
        std::fs::create_dir(&real).unwrap();
        let live = dir.path().join("live-link");
        std::os::unix::fs::symlink(&real, &live).unwrap();

        for path in [
            real.join("child"),
            live.join("child"),
            dir.path().join("missing-dir").join("child"),
        ] {
            assert!(
                matches!(
                    RealFileSystem.directory_state(&path),
                    DirectoryState::Absent(AbsentReason::Empty)
                ),
                "{} must be empty",
                path.display()
            );
        }
    }

    // Two levels below the offending file on purpose: an implementation that returned
    // `path.parent()` would name `plain/under`, which is a directory nobody created
    // and not the problem.
    #[test]
    fn a_path_under_a_plain_file_names_the_file_not_its_parent() {
        let dir = tempdir().unwrap();
        let plain = dir.path().join("plain");
        std::fs::write(&plain, "x").unwrap();
        match RealFileSystem.directory_state(&plain.join("under").join("deep")) {
            DirectoryState::Absent(AbsentReason::ParentNotADirectory { parent }) => {
                assert_eq!(parent, plain, "the sentence must name the file in the way");
            }
            other => panic!("expected a non-directory component, got {other:?}"),
        }
    }

    // The fallback, in two halves, because the file system cannot be made to produce it:
    // reaching it through `directory_state` needs a component to stop resolving between
    // its stat and the walk, which no test can race. The walk's half is that a path whose
    // every component is a directory gives it nothing to name.
    #[test]
    fn a_walk_that_finds_no_non_directory_component_names_nothing() {
        let dir = tempdir().unwrap();

        assert_eq!(first_non_directory_ancestor(dir.path()), None);
    }

    // The mapping's half, which is the one that decides what a user reads. Nothing to
    // name is a check that could not be completed, not a path below itself.
    #[test]
    fn a_nameless_ancestor_is_unknown_rather_than_its_own_parent() {
        let error = io::Error::from(io::ErrorKind::NotADirectory);

        match not_a_directory_state(None, error) {
            DirectoryState::Unknown(_) => {}
            other => panic!("nothing to name is not an absence, got {other:?}"),
        }
    }

    // The control: when the walk does name a component, that component is the answer.
    #[test]
    fn a_named_ancestor_is_the_absent_reason() {
        let error = io::Error::from(io::ErrorKind::NotADirectory);

        match not_a_directory_state(Some(PathBuf::from("/blocker")), error) {
            DirectoryState::Absent(AbsentReason::ParentNotADirectory { parent }) => {
                assert_eq!(parent, PathBuf::from("/blocker"));
            }
            other => panic!("a named component is an absence, got {other:?}"),
        }
    }

    // A symlink to a regular file is a non-directory component like any other, and the
    // easiest one for the walk to skip: `lstat` says "symlink", a walk that passes over
    // symlinks finds no deeper ancestor, and the sentence then names the whole path as
    // being below itself.
    #[test]
    fn a_symlinked_file_in_the_path_is_named_rather_than_skipped() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "x").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();

        match RealFileSystem.directory_state(&link.join("under").join("deep")) {
            DirectoryState::Absent(AbsentReason::ParentNotADirectory { parent }) => {
                assert_eq!(
                    parent, link,
                    "the link in the way must be named, not the path"
                );
            }
            other => panic!("expected a non-directory component, got {other:?}"),
        }
    }

    // A symlink to a real directory is not in the way, so the walk passes it and
    // names what actually is. Without this, returning the first symlink of any kind
    // would pass the test above.
    #[test]
    fn a_symlinked_directory_in_the_path_is_passed_over() {
        let dir = tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let file = real.join("file");
        std::fs::write(&file, "x").unwrap();

        match RealFileSystem.directory_state(&link.join("file").join("deep")) {
            DirectoryState::Absent(AbsentReason::ParentNotADirectory { parent }) => {
                assert_eq!(
                    parent,
                    link.join("file"),
                    "the file below the link is what is in the way"
                );
            }
            other => panic!("expected a non-directory component, got {other:?}"),
        }
    }

    // What makes "one classifier" checkable rather than a promise in a comment. The
    // two entry points must agree for every shape that is not a listing failure.
    #[test]
    fn the_two_constructors_agree() {
        let dir = tempdir().unwrap();
        let plain = dir.path().join("plain");
        std::fs::write(&plain, "x").unwrap();
        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &dangling).unwrap();

        let loop_link = dir.path().join("loop");
        std::os::unix::fs::symlink(&loop_link, &loop_link).unwrap();

        for path in [
            plain.clone(),
            dangling.join("child"),
            dangling,
            dir.path().join("absent"),
            plain.join("under").join("deep"),
            // A loop is the shape a caller is most likely to see classified two ways,
            // because it is the one that reaches both routes as an error rather than
            // as an absence.
            loop_link,
        ] {
            let classified = RealFileSystem.directory_state(&path);
            // The error a listing would have reported for this shape.
            let listing_error = std::fs::read_dir(&path).unwrap_err();
            let mapped = DirectoryState::from_listing(&RealFileSystem, &path, &listing_error);
            assert_eq!(
                discriminant(&classified),
                discriminant(&mapped),
                "the two constructors disagree about {}: {classified:?} against {mapped:?}",
                path.display()
            );
        }
    }

    // The one shape the two constructors are *meant* to answer differently, asserted
    // rather than left out, so the exception is visible beside the agreement.
    //
    // Only a listing can discover that a directory will not open its entries. The
    // port stats the path, finds a directory, and says so; the listing already
    // failed, and says unlistable. A change making the port guess at this would show
    // up here as the two answers converging.
    #[test]
    fn an_unlistable_directory_is_the_one_disagreement() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads a 0o000 directory, so the fixture cannot be built for a
        // privileged user and the case is skipped rather than passing vacuously.
        let Err(listing_error) = std::fs::read_dir(&locked) else {
            eprintln!("SKIP: this user can list a 0o000 directory");
            return;
        };

        let from_port = RealFileSystem.directory_state(&locked);
        let from_listing = DirectoryState::from_listing(&RealFileSystem, &locked, &listing_error);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(discriminant(&from_port), "directory");
        assert_eq!(discriminant(&from_listing), "unlistable");
    }

    // Compared by state rather than by `Debug`, because two `io::Error`s with the same
    // kind do not format identically.
    fn discriminant(state: &DirectoryState) -> String {
        match state {
            DirectoryState::Directory => "directory".to_string(),
            DirectoryState::Absent(AbsentReason::Empty) => "empty".to_string(),
            DirectoryState::Absent(AbsentReason::Occupied { kind }) => format!("occupied:{kind}"),
            DirectoryState::Absent(AbsentReason::DanglingSymlink { .. }) => "dangling".to_string(),
            DirectoryState::Absent(AbsentReason::ParentNotADirectory { parent }) => {
                format!("parent:{}", parent.display())
            }
            DirectoryState::Unlistable(_) => "unlistable".to_string(),
            DirectoryState::Unknown(_) => "unknown".to_string(),
        }
    }

    // The directory `file_creation_refusal` blamed, or `None` when it allowed one.
    fn blamed(directory: &Path) -> Option<PathBuf> {
        match RealFileSystem.file_creation_refusal(directory) {
            None => None,
            Some(FileSystemError::CannotCreateIn { path, .. }) => Some(path),
            Some(other) => panic!("not a creation refusal: {other:?}"),
        }
    }

    #[test]
    fn a_writable_directory_allows_a_new_file() {
        let dir = tempdir().unwrap();
        assert_eq!(blamed(dir.path()), None);
    }

    // The first run: nothing is there, and the parent takes it.
    #[test]
    fn a_missing_directory_under_a_writable_one_allows_a_new_file() {
        let dir = tempdir().unwrap();
        assert_eq!(blamed(&dir.path().join("state").join("deeper")), None);
    }

    #[test]
    fn a_directory_that_refuses_writes_is_blamed() {
        let dir = tempdir().unwrap();
        let locked = test_common::LockedDir::create(&dir.path().join("locked"), 0o500);
        if !locked.refuses_new_files() {
            eprintln!("SKIP: this user can write into a 0o500 directory");
            return;
        }
        assert_eq!(blamed(locked.path()), Some(locked.path().to_path_buf()));
    }

    // Nothing below a directory that may not be searched can be stat'ed, so that
    // directory is blamed for every path below it, however deep, rather than the
    // path the walk stopped at.
    #[test]
    fn a_directory_that_may_not_be_searched_is_blamed_for_paths_below_it() {
        let dir = tempdir().unwrap();
        let locked = test_common::LockedDir::create(&dir.path().join("locked"), 0o600);
        if !locked.refuses_new_files() {
            eprintln!("SKIP: this user can write into a 0o600 directory");
            return;
        }
        for below in [
            locked.path().join("state"),
            locked.path().join("state/deeper"),
        ] {
            assert_eq!(
                blamed(&below),
                Some(locked.path().to_path_buf()),
                "{below:?}"
            );
        }
    }

    // A link whose destination may not be searched was itself lstat'ed, so it is
    // the path refused, for itself and below it, and the walk does not climb past
    // it to the writable directory holding it.
    #[test]
    fn a_link_into_an_unsearchable_directory_is_refused_as_the_link() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("locked/inner")).unwrap();
        let locked = test_common::LockedDir::create(&dir.path().join("locked"), 0o600);
        if !locked.refuses_new_files() {
            eprintln!("SKIP: this user can write into a 0o600 directory");
            return;
        }
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(locked.path().join("inner"), &link).unwrap();

        let slashed = PathBuf::from(format!("{}/", link.display()));
        for below in [link.clone(), slashed, link.join("state")] {
            assert_eq!(blamed(&below), Some(link.clone()), "{below:?}");
        }
    }

    // A missing directory is judged by the nearest ancestor that exists, which is
    // where creating it would start, and the refusal names that ancestor.
    #[test]
    fn a_missing_directory_is_judged_by_its_nearest_existing_ancestor() {
        let dir = tempdir().unwrap();
        let locked = test_common::LockedDir::create(&dir.path().join("locked"), 0o500);
        if !locked.refuses_new_files() {
            eprintln!("SKIP: this user can write into a 0o500 directory");
            return;
        }
        assert_eq!(
            blamed(&locked.path().join("state")),
            Some(locked.path().to_path_buf())
        );
    }

    // A dangling symlink where the directory would go makes `create_dir_all` fail
    // with EEXIST, so it is refused, and so is a path below it.
    #[test]
    fn a_dangling_symlink_in_the_way_is_refused() {
        let dir = tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("gone"), &link).unwrap();

        assert_eq!(blamed(&link), Some(link.clone()));
        assert_eq!(blamed(&link.join("state")), Some(link));
    }

    // A relative path is created under the working directory, which the test
    // process can write to.
    #[test]
    fn a_missing_relative_directory_is_judged_by_the_working_directory() {
        assert_eq!(blamed(Path::new("no-such-dir-xyz/state")), None);
    }

    // A file where a directory would have to be created passes the permission
    // check on its own mode, so it is refused for what it is.
    #[test]
    fn a_file_in_the_way_is_refused_whatever_its_mode() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "x").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();

        // The file is refused whether it sits at the path itself or above it.
        for directory in [file.clone(), file.join("state")] {
            let refusal = RealFileSystem.file_creation_refusal(&directory);

            let Some(FileSystemError::CannotCreateIn { path, cause }) = refusal else {
                panic!("a file in the way must be refused: {refusal:?}");
            };
            assert_eq!(path, file);
            assert_eq!(cause.kind(), io::ErrorKind::NotADirectory);
        }
    }
}

// These tests pin the answers the port gives where an operation fails, so a caller
// never has to look again to learn what the failure found.
#[cfg(test)]
mod typed_failure_tests {
    use super::*;
    use tempfile::tempdir;

    fn target(path: &Path) -> TargetPath {
        crate::fs::target::repository_path(path)
    }

    // Mode bits do not bind root, so each test that relies on them skips there.
    fn root() -> bool {
        nix::unistd::Uid::effective().is_root()
    }

    #[test]
    fn a_regular_file_that_will_not_open_reads_as_unreadable() {
        if root() {
            return;
        }
        let dir = tempdir().unwrap();
        let file = dir.path().join("creds");
        fs::write(&file, "x").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();

        let read = RealFileSystem.read_file_no_follow(&target(&file));

        assert!(matches!(read, Ok(TargetRead::Unreadable(_))), "{read:?}");
    }

    // A path below a symlink whose destination is gone fails with `ENOENT`, as a path
    // with nothing at it does, but nothing can be written there either: the link is
    // what is in the way, and the read and the writer both name it.
    #[test]
    fn a_path_below_a_dangling_link_names_the_link() {
        let dir = tempdir().unwrap();
        let link = dir.path().join("d");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &link).unwrap();
        let path = link.join("config");

        let read = RealFileSystem.read_file_no_follow(&target(&path));
        let written = RealFileSystem.write_file_no_follow(&target(&path), b"x", IfPresent::Replace);

        assert!(
            matches!(&read, Ok(TargetRead::BelowNonDirectory { parent: Some(p) }) if *p == link),
            "{read:?}"
        );
        assert!(
            matches!(
                &written,
                Err(FileSystemError::BelowNonDirectory { parent: Some(p), .. }) if *p == link
            ),
            "{written:?}"
        );
        assert!(
            !dir.path().join("nowhere").exists(),
            "the destination is not created"
        );
    }

    // A link whose destination fails for a reason other than "not there" is not
    // dangling: a link to itself fails with `ELOOP`, and what is past it is unknown,
    // so the walk must not name it as the component in the way.
    #[test]
    fn a_looping_link_above_a_path_is_not_dangling() {
        let dir = tempdir().unwrap();
        let looping = dir.path().join("l");
        std::os::unix::fs::symlink(&looping, &looping).unwrap();
        let gone = dir.path().join("g");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &gone).unwrap();

        assert_eq!(dangling_ancestor(&looping.join("config")), None);
        // Control: a link whose destination is missing is still named.
        assert_eq!(dangling_ancestor(&gone.join("config")), Some(gone));
    }

    // Only a permission refusal makes a file that is there unreadable. Any other
    // failure says nothing about the file, so what is there stays undetermined.
    #[test]
    fn only_a_permission_refusal_makes_a_file_unreadable() {
        use nix::errno::Errno;

        for errno in [Errno::EACCES, Errno::EPERM] {
            let error = io::Error::from_raw_os_error(errno as i32);
            assert!(
                matches!(regular_file_failure(error), Ok(TargetRead::Unreadable(_))),
                "{errno}"
            );
        }
        for errno in [Errno::EIO, Errno::EMFILE, Errno::EINTR] {
            let error = io::Error::from_raw_os_error(errno as i32);
            assert!(regular_file_failure(error).is_err(), "{errno}");
        }
    }

    // The direct parent a file: `create_dir_all` answers `EEXIST`. A file further
    // up: `ENOTDIR`. Both are one condition.
    #[test]
    fn a_write_below_a_file_says_so_and_names_the_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("a-file");
        fs::write(&file, "PLAIN").unwrap();

        for path in [file.join("config"), file.join("deeper").join("config")] {
            let written =
                RealFileSystem.write_file_no_follow(&target(&path), b"x", IfPresent::Replace);
            assert!(
                matches!(
                    &written,
                    Err(FileSystemError::BelowNonDirectory { parent: Some(parent), .. })
                        if *parent == file
                ),
                "{path:?}: {written:?}"
            );
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), "PLAIN");
    }

    #[test]
    fn a_write_over_a_directory_says_a_directory_is_there() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("inner"), "kept").unwrap();

        let written = RealFileSystem.write_file_private(&target(&path), b"x", IfPresent::Replace);

        assert!(
            matches!(written, Err(FileSystemError::DirectoryTarget { .. })),
            "{written:?}"
        );
        assert_eq!(fs::read_to_string(path.join("inner")).unwrap(), "kept");
    }

    // A directory selfie cannot write to is a failure of the write, not a
    // condition of what is there.
    #[test]
    fn a_write_into_an_unwritable_directory_is_a_plain_io_error() {
        if root() {
            return;
        }
        let dir = tempdir().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();

        let written = RealFileSystem.write_file_no_follow(
            &target(&locked.join("config")),
            b"x",
            IfPresent::Replace,
        );
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();

        assert!(
            matches!(written, Err(FileSystemError::IoError(_))),
            "{written:?}"
        );
    }

    // A failed write names the path it failed on: the target, or the directory
    // it could not create.
    #[test]
    fn a_failed_write_names_the_path_it_failed_on() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "x").unwrap();
        let occupied = dir.path().join("occupied");
        fs::create_dir(&occupied).unwrap();
        let write = |path: &Path| {
            RealFileSystem
                .write_file_private(&target(path), b"x", IfPresent::Replace)
                .unwrap_err()
        };

        // The file is what has to move, so it is named at every depth below it,
        // never a directory under it that does not exist.
        for below in [
            write(&file.join("sub").join("config")),
            write(&file.join("sub").join("deeper").join("config")),
        ] {
            let FileSystemError::BelowNonDirectory { cause, .. } = &below else {
                panic!("expected a non-directory above, got {below:?}");
            };
            let message = below.to_string();
            assert_eq!(message, format!("IO error: {}: {cause}", file.display()));
            assert!(!message.contains("sub"), "{message}");
        }
        match write(&occupied) {
            FileSystemError::DirectoryTarget { path, .. } => assert_eq!(path, occupied),
            other => panic!("expected a directory at the target, got {other:?}"),
        }

        fs::create_dir(dir.path().join("locked")).unwrap();
        fs::write(dir.path().join("locked").join("present"), "old").unwrap();
        let locked = test_common::LockedDir::create(&dir.path().join("locked"), 0o555);
        if !locked.refuses_new_files() {
            eprintln!("SKIP the 0o555 cases: this user can write into a 0o555 directory");
            return;
        }
        // A directory that refuses the temporary file is named beside the
        // target, whether or not a target is already there. A directory that
        // could not be created is named alone.
        let locked_dir = dir.path().join("locked");
        let into_locked = write(&locked_dir.join("config"));
        let over_present = write(&locked_dir.join("present"));
        let below_locked = write(&locked_dir.join("sub").join("config"));
        drop(locked);
        for (error, named, temporary_in) in [
            (
                into_locked,
                locked_dir.join("config"),
                Some(locked_dir.as_path()),
            ),
            (
                over_present,
                locked_dir.join("present"),
                Some(locked_dir.as_path()),
            ),
            (below_locked, locked_dir.join("sub"), None),
        ] {
            match error {
                FileSystemError::IoError(failure) => {
                    assert_eq!(failure.path(), Some(named.as_path()));
                    assert_eq!(failure.temporary_directory(), temporary_in);
                }
                other => panic!("expected a plain IO error, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_repository_read_says_what_it_found() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "PLAIN").unwrap();
        let not_utf8 = dir.path().join("binary");
        fs::write(&not_utf8, b"\xff\xfe").unwrap();
        let read = |path: &Path| RealFileSystem.read_repository_file(path);

        assert!(matches!(
            read(&dir.path().join("missing")),
            Err(RepositoryRead::Absent(_))
        ));
        assert!(matches!(
            read(&file.join("below")),
            Err(RepositoryRead::Absent(_))
        ));
        assert!(matches!(
            read(dir.path()),
            Err(RepositoryRead::Directory(_))
        ));
        assert!(matches!(
            read(&not_utf8),
            Err(RepositoryRead::Unreadable(_))
        ));
        assert_eq!(read(&file).unwrap(), "PLAIN");

        if !root() {
            let denied = dir.path().join("denied");
            fs::write(&denied, "x").unwrap();
            fs::set_permissions(&denied, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(matches!(read(&denied), Err(RepositoryRead::Unreadable(_))));
        }
    }

    // `EACCES` from a directory above the file, which may not be searched, leaves
    // what is there unknown.
    #[test]
    fn a_repository_read_below_an_unsearchable_directory_is_undetermined() {
        if root() {
            return;
        }
        let dir = tempdir().unwrap();
        let closed = dir.path().join("closed");
        fs::create_dir(&closed).unwrap();
        fs::write(closed.join("file"), "x").unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();

        let read = RealFileSystem.read_repository_file(&closed.join("file"));
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();

        assert!(
            matches!(read, Err(RepositoryRead::Undetermined(_))),
            "{read:?}"
        );
    }
}

// Tests for `IfPresent::Keep`. The first four run the platform's exclusive rename
// on the platform they run on: `renameat2(RENAME_NOREPLACE)` on Linux, in CI, and
// `renameatx_np(RENAME_EXCL)` on macOS. A regular file at the target passes every
// refusal check, so only the rename can refuse it.
#[cfg(test)]
mod keep_write_tests {
    use std::os::unix::fs::{MetadataExt as _, symlink};

    use super::*;
    use tempfile::tempdir;

    // Both writers, so a test cannot pass for one and miss the other.
    fn writers() -> [(&'static str, Replacement); 2] {
        [
            (
                "private",
                Replacement::OwnerOnly(PrivateMode::Usual(OwnerExecute::No)),
            ),
            (
                "no-follow",
                Replacement::NoFollow(WriteMode::Usual(ExecuteBits::NONE)),
            ),
        ]
    }

    #[test]
    fn keep_leaves_a_regular_file_present_at_the_rename() {
        for (name, how) in writers() {
            let dir = tempdir().unwrap();
            let target = dir.path().join("config");
            fs::write(&target, b"written by an app").unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();

            let result = write_by_rename(&target, b"from selfie", how, IfPresent::Keep);

            assert!(matches!(result, Ok(Placed::Kept)), "{name}: {result:?}");
            assert_eq!(fs::read(&target).unwrap(), b"written by an app", "{name}");
            assert_eq!(mode_of(&target), 0o640, "{name}");
            assert_eq!(entries(dir.path()), ["config"], "{name}: debris left");
        }
    }

    // The no-follow writer refuses a link before the rename, so only the private
    // writer reaches the rename with one there.
    #[test]
    fn keep_leaves_a_dangling_link_present_at_the_rename() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("creds");
        symlink(dir.path().join("nowhere"), &target).unwrap();

        let result = write_by_rename(
            &target,
            b"secret",
            Replacement::OwnerOnly(PrivateMode::Usual(OwnerExecute::No)),
            IfPresent::Keep,
        );

        assert!(matches!(result, Ok(Placed::Kept)), "{result:?}");
        assert_eq!(fs::read_link(&target).unwrap(), dir.path().join("nowhere"));
        assert!(
            !dir.path().join("nowhere").exists(),
            "wrote through the link"
        );
        assert_eq!(entries(dir.path()), ["creds"]);
    }

    #[test]
    fn keep_creates_an_absent_target_as_replace_does() {
        for (name, how) in writers() {
            let dir = tempdir().unwrap();
            let kept = dir.path().join("kept");
            let replaced = dir.path().join("replaced");

            assert_eq!(
                write_by_rename(&kept, b"content", how, IfPresent::Keep).unwrap(),
                Placed::Written
            );
            assert_eq!(
                write_by_rename(&replaced, b"content", how, IfPresent::Replace).unwrap(),
                Placed::Written
            );

            assert_eq!(fs::read(&kept).unwrap(), b"content", "{name}");
            assert_eq!(mode_of(&kept), mode_of(&replaced), "{name}");
            assert_eq!(entries(dir.path()), ["kept", "replaced"], "{name}");
        }
    }

    #[test]
    fn keep_leaves_a_directory_present_at_the_rename() {
        for (name, how) in writers() {
            let dir = tempdir().unwrap();
            let target = dir.path().join("config");
            fs::create_dir(&target).unwrap();
            fs::write(target.join("inside"), b"kept").unwrap();

            let result = write_by_rename(&target, b"from selfie", how, IfPresent::Keep);

            assert!(matches!(result, Ok(Placed::Kept)), "{name}: {result:?}");
            assert_eq!(fs::read(target.join("inside")).unwrap(), b"kept", "{name}");
            assert_eq!(entries(dir.path()), ["config"], "{name}: debris left");
        }
    }

    // A temporary file beside `target`, as the writer makes one.
    fn temporary_beside(target: &Path, data: &[u8]) -> tempfile::NamedTempFile {
        use std::io::Write as _;

        let mut tmp = tempfile::Builder::new()
            .prefix(".selfie-")
            .tempfile_in(target.parent().unwrap())
            .unwrap();
        tmp.write_all(data).unwrap();
        tmp
    }

    // What `persist_noclobber` returns on a volume that cannot rename exclusively.
    fn unsupported(
        errno: nix::errno::Errno,
    ) -> impl FnOnce(tempfile::NamedTempFile, &Path) -> Result<(), tempfile::PersistError> {
        move |file, _| {
            Err(tempfile::PersistError {
                error: io::Error::from_raw_os_error(errno as i32),
                file,
            })
        }
    }

    #[test]
    fn an_unsupported_exclusive_rename_falls_back_to_a_rename_when_the_target_is_still_absent() {
        use nix::errno::Errno;

        // Literals, not `UNSUPPORTED`: dropping one from the set must fail here.
        for errno in [
            Errno::ENOTSUP,
            Errno::EOPNOTSUPP,
            Errno::EPERM,
            Errno::ENOSYS,
        ] {
            let dir = tempdir().unwrap();
            let target = dir.path().join("config");
            let tmp = temporary_beside(&target, b"from selfie");

            assert_eq!(
                rename_keeping(tmp, &target, unsupported(errno)).unwrap(),
                Placed::Written
            );

            assert_eq!(fs::read(&target).unwrap(), b"from selfie", "{errno}");
            assert_eq!(entries(dir.path()), ["config"], "{errno}: debris left");
        }
    }

    #[test]
    fn an_unsupported_exclusive_rename_keeps_what_the_last_look_finds() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("config");
        let tmp = temporary_beside(&target, b"from selfie");
        let planted = target.clone();
        let refuse = unsupported(nix::errno::Errno::ENOTSUP);

        let result = rename_keeping(tmp, &target, move |file, path| {
            fs::write(&planted, b"written by an app").unwrap();
            refuse(file, path)
        });

        assert!(matches!(result, Ok(Placed::Kept)), "{result:?}");
        assert_eq!(fs::read(&target).unwrap(), b"written by an app");
        assert_eq!(entries(dir.path()), ["config"], "debris left");
    }

    #[test]
    fn exclusive_rename_unsupported_is_false_for_any_other_failure() {
        use nix::errno::Errno;

        for errno in [Errno::EEXIST, Errno::EACCES, Errno::EXDEV, Errno::EIO] {
            let error = io::Error::from_raw_os_error(errno as i32);
            assert!(!exclusive_rename_unsupported(&error), "{errno}");
        }
        assert!(!exclusive_rename_unsupported(&io::Error::other("no errno")));
    }

    // The cleanup after tempfile's link fallback removes the temporary name only
    // while it is a second name for the file just put in place.
    #[test]
    fn a_second_name_is_removed_only_when_it_is_the_placed_file() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("config");
        let linked = dir.path().join(".selfie-linked");
        let other = dir.path().join(".selfie-other");
        fs::write(&target, b"placed").unwrap();
        fs::hard_link(&target, &linked).unwrap();
        fs::write(&other, b"someone else's").unwrap();

        remove_second_name(&linked, &target);
        remove_second_name(&other, &target);

        assert!(!linked.exists(), "the second name survived");
        assert_eq!(fs::read(&other).unwrap(), b"someone else's");
        assert_eq!(fs::metadata(&target).unwrap().nlink(), 1);
    }
}

// A rewrite that replaces only the bytes it read, through both writers, and the look
// it takes just before the rename.
#[cfg(test)]
mod replace_if_holding_tests {
    use std::os::unix::fs::{FileTypeExt as _, symlink};
    use std::time::Duration;

    use super::*;
    use tempfile::tempdir;

    fn holding(bytes: &[u8]) -> IfPresent {
        IfPresent::ReplaceIfHolding(Arc::from(bytes))
    }

    fn writers() -> [(&'static str, Replacement); 2] {
        [
            (
                "private",
                Replacement::OwnerOnly(PrivateMode::Usual(OwnerExecute::No)),
            ),
            (
                "no-follow",
                Replacement::NoFollow(WriteMode::Usual(ExecuteBits::NONE)),
            ),
        ]
    }

    #[test]
    fn a_file_holding_the_expected_bytes_is_replaced() {
        for (name, how) in writers() {
            let dir = tempdir().unwrap();
            let target = dir.path().join("spec.yml");
            fs::write(&target, b"as loaded").unwrap();

            let result = write_by_rename(&target, b"rewritten", how, holding(b"as loaded"));

            assert!(matches!(result, Ok(Placed::Written)), "{name}: {result:?}");
            assert_eq!(fs::read(&target).unwrap(), b"rewritten", "{name}");
        }
    }

    // Other bytes, nothing at all, a directory or a fifo: none is what was read, so
    // each is left as it is, and the write leaves no temporary file behind.
    #[test]
    fn anything_but_the_expected_bytes_is_kept() {
        for (name, how) in writers() {
            let dir = tempdir().unwrap();
            let edited = dir.path().join("edited.yml");
            fs::write(&edited, b"edited by hand").unwrap();
            let not_utf8 = dir.path().join("binary.yml");
            fs::write(&not_utf8, b"\xff\xfe").unwrap();
            let removed = dir.path().join("removed.yml");
            let directory = dir.path().join("directory.yml");
            fs::create_dir(&directory).unwrap();
            let fifo = dir.path().join("fifo.yml");
            nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();

            for (target, found) in [
                (&edited, Some(&b"edited by hand"[..])),
                (&not_utf8, Some(&b"\xff\xfe"[..])),
                (&removed, None),
                (&directory, None),
                (&fifo, None),
            ] {
                let result = write_by_rename(target, b"rewritten", how, holding(b"as loaded"));

                assert!(matches!(result, Ok(Placed::Kept)), "{name}: {result:?}");
                // Reading the fifo back would block, so the directory and the fifo
                // are checked after the loop instead.
                if found.is_some() || !target.exists() {
                    assert_eq!(
                        fs::read(target).ok().as_deref(),
                        found,
                        "{name}: {target:?}"
                    );
                }
            }
            assert!(directory.is_dir(), "{name}: the directory was replaced");
            assert!(
                fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo(),
                "{name}: the fifo was replaced"
            );
            assert_eq!(
                entries(dir.path()),
                ["binary.yml", "directory.yml", "edited.yml", "fifo.yml"],
                "{name}: debris left"
            );
        }
    }

    // The look before the rename finds a directory, a link and a fifo not to be the
    // expected file, and answers about the fifo at once.
    #[test]
    fn the_last_look_reports_what_is_not_a_regular_file_as_changed() {
        let dir = tempdir().unwrap();
        let directory = dir.path().join("dir.yml");
        fs::create_dir(&directory).unwrap();
        let file = dir.path().join("file.yml");
        fs::write(&file, b"as loaded").unwrap();
        let link = dir.path().join("link.yml");
        symlink(&file, &link).unwrap();
        let fifo = dir.path().join("fifo.yml");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();

        for target in [directory, link] {
            assert!(
                !still_holds(&target, b"as loaded").unwrap(),
                "{target:?} was taken for the expected file"
            );
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(still_holds(&fifo, b"as loaded").map_err(drop)));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(10)),
            Ok(Ok(false)),
            "the look at a fifo must answer at once, and answer that it changed"
        );
    }

    // A file selfie may not read is not known to have changed. The write refuses,
    // naming the file, and leaves it.
    #[test]
    fn an_unreadable_file_is_refused_naming_it() {
        if nix::unistd::Uid::effective().is_root() {
            return;
        }
        let dir = tempdir().unwrap();
        let target = dir.path().join("spec.yml");
        fs::write(&target, b"as loaded").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o000)).unwrap();

        let result = write_by_rename(
            &target,
            b"rewritten",
            Replacement::NoFollow(WriteMode::Usual(ExecuteBits::NONE)),
            holding(b"as loaded"),
        );

        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        match result {
            Err(FileSystemError::IoError(e)) => {
                assert_eq!(e.path(), Some(target.as_path()), "{e:?}");
            }
            other => panic!("expected a read failure naming the file, got {other:?}"),
        }
        assert_eq!(fs::read(&target).unwrap(), b"as loaded");
        assert_eq!(entries(dir.path()), ["spec.yml"], "debris left");
    }

    // A change landing after the new content is flushed, while the rename has not
    // happened yet, is the case the look before the rename exists for.
    #[test]
    fn a_change_made_after_the_flush_is_kept() {
        for (name, how) in writers() {
            let dir = tempdir().unwrap();
            let target = dir.path().join("spec.yml");
            fs::write(&target, b"as loaded").unwrap();

            let result =
                write_by_rename_with(&target, b"rewritten", how, holding(b"as loaded"), || {
                    fs::write(&target, b"edited by hand").unwrap();
                });

            assert!(matches!(result, Ok(Placed::Kept)), "{name}: {result:?}");
            assert_eq!(fs::read(&target).unwrap(), b"edited by hand", "{name}");
            assert_eq!(entries(dir.path()), ["spec.yml"], "{name}: debris left");
        }
    }

    // The last look opens only a regular file: opening a fifo would release a
    // writer blocked on it, and opening a device node can act on the device. What
    // it would open with is replaced by one that records the call.
    #[test]
    fn the_last_look_opens_only_a_regular_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("file.yml");
        fs::write(&file, b"as loaded").unwrap();
        let fifo = dir.path().join("fifo.yml");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let directory = dir.path().join("dir.yml");
        fs::create_dir(&directory).unwrap();
        let link = dir.path().join("link.yml");
        symlink(&file, &link).unwrap();
        let absent = dir.path().join("absent.yml");

        for target in [&fifo, &directory, &link, &absent] {
            let mut opened = false;
            let held = still_holds_with(target, b"as loaded", |path, links| {
                opened = true;
                read_target(path, links)
            });
            assert!(matches!(held, Ok(false)), "{target:?}: {held:?}");
            assert!(!opened, "{target:?} was opened");
        }

        // Control: a regular file is opened, and its bytes decide.
        let mut opened = false;
        let held = still_holds_with(&file, b"as loaded", |path, links| {
            opened = true;
            read_target(path, links)
        });
        assert!(matches!(held, Ok(true)), "{held:?}");
        assert!(opened, "the regular file was not read");
    }

    // A read that fails names the file it read, once.
    #[test]
    fn a_failed_read_names_the_file_it_read() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("config");
        fs::write(&file, b"as loaded").unwrap();

        let held = still_holds_with(&file, b"as loaded", |_, _| {
            Err(FileSystemError::IoError(
                io::Error::other("the read failed").into(),
            ))
        });

        match held {
            Err(FileSystemError::IoError(e)) => {
                assert_eq!(e.path(), Some(file.as_path()));
                assert_eq!(e.error().to_string(), "the read failed");
            }
            other => panic!("expected the read failure, got {other:?}"),
        }
    }

    // A read failure that already names a path keeps it.
    #[test]
    fn a_read_failure_naming_its_own_path_keeps_it() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("config");
        fs::write(&file, b"as loaded").unwrap();
        let other = dir.path().join("other");

        let held = still_holds_with(&file, b"as loaded", |_, _| {
            Err(FileSystemError::IoError(IoFailure::at(
                &other,
                io::Error::other("the read failed"),
            )))
        });

        match held {
            Err(FileSystemError::IoError(e)) => {
                assert_eq!(e.path(), Some(other.as_path()))
            }
            other => panic!("expected the read failure, got {other:?}"),
        }
    }

    // A file of another length has changed whatever its mode, so one selfie may
    // not read is kept as a change rather than refused as unreadable: the length
    // settles it before any read.
    #[test]
    fn an_unreadable_file_of_another_length_is_kept_as_changed() {
        if nix::unistd::Uid::effective().is_root() {
            return;
        }
        let dir = tempdir().unwrap();
        let target = dir.path().join("spec.yml");
        fs::write(&target, b"as loaded, then edited").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o000)).unwrap();

        let result = write_by_rename(
            &target,
            b"rewritten",
            Replacement::NoFollow(WriteMode::Usual(ExecuteBits::NONE)),
            holding(b"as loaded"),
        );

        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(result, Ok(Placed::Kept)), "{result:?}");
        assert_eq!(fs::read(&target).unwrap(), b"as loaded, then edited");
    }

    // A link loop above the file means the path no longer leads to the file that
    // was read, so the last look answers that it changed.
    #[test]
    fn a_link_loop_above_the_file_is_a_change() {
        let dir = tempdir().unwrap();
        let looped = dir.path().join("loop");
        symlink(&looped, &looped).unwrap();

        assert!(matches!(
            still_holds(&looped.join("spec.yml"), b"as loaded"),
            Ok(false)
        ));
    }

    #[test]
    fn the_expected_bytes_are_not_printed() {
        assert_eq!(
            format!("{:?}", holding(b"pl4nted-t0ken")),
            "ReplaceIfHolding(13 bytes)"
        );
    }
}

// These tests cover a removal that deletes only the bytes it read, and the look
// it takes first.
#[cfg(test)]
mod remove_if_holding_tests {
    use std::os::unix::fs::{FileTypeExt as _, symlink};

    use super::*;
    use tempfile::tempdir;

    fn remove(path: &Path, expected: &[u8]) -> Result<Removal, FileSystemError> {
        RealFileSystem.remove_file_if_holding(&crate::fs::target::repository_path(path), expected)
    }

    #[test]
    fn a_file_holding_the_expected_bytes_is_removed() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("spec.yml");
        fs::write(&file, b"as loaded").unwrap();

        assert!(matches!(remove(&file, b"as loaded"), Ok(Removal::Removed)));
        assert!(fs::symlink_metadata(&file).is_err(), "the file remains");
    }

    // Other bytes, nothing, a directory, a fifo, a dangling link and a link loop:
    // none is the expected file, so each is left as it is.
    #[test]
    fn anything_but_the_expected_file_is_kept() {
        let dir = tempdir().unwrap();
        let edited = dir.path().join("edited.yml");
        fs::write(&edited, b"edited by hand").unwrap();
        let absent = dir.path().join("absent.yml");
        let directory = dir.path().join("dir.yml");
        fs::create_dir(&directory).unwrap();
        let fifo = dir.path().join("fifo.yml");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let dangling = dir.path().join("dangling.yml");
        symlink(dir.path().join("nowhere"), &dangling).unwrap();
        let looped = dir.path().join("loop.yml");
        symlink(&looped, &looped).unwrap();

        for target in [&edited, &absent, &directory, &fifo, &dangling, &looped] {
            let result = remove(target, b"as loaded");
            assert!(
                matches!(result, Ok(Removal::Kept)),
                "{target:?}: {result:?}"
            );
        }
        assert_eq!(fs::read(&edited).unwrap(), b"edited by hand");
        assert!(directory.is_dir());
        assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
        assert!(fs::symlink_metadata(&dangling).unwrap().is_symlink());
        assert!(fs::symlink_metadata(&looped).unwrap().is_symlink());
    }

    // A link is judged by the file it names, and only the link is removed.
    #[test]
    fn a_link_is_compared_through_and_only_the_link_is_removed() {
        let dir = tempdir().unwrap();
        let destination = dir.path().join("elsewhere.yml");
        fs::write(&destination, b"as loaded").unwrap();
        let link = dir.path().join("spec.yml");
        symlink(&destination, &link).unwrap();

        assert!(matches!(remove(&link, b"as loaded"), Ok(Removal::Removed)));
        assert!(fs::symlink_metadata(&link).is_err(), "the link remains");
        assert_eq!(fs::read(&destination).unwrap(), b"as loaded");
    }

    // Nothing but a regular file, or a link to one, is opened: opening a fifo
    // would release a writer blocked on it, and opening a device node can act on
    // the device. The opener is replaced by one that records the call.
    #[test]
    fn the_look_opens_only_a_regular_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("file.yml");
        fs::write(&file, b"as loaded").unwrap();
        let fifo = dir.path().join("fifo.yml");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let directory = dir.path().join("dir.yml");
        fs::create_dir(&directory).unwrap();
        let fifo_link = dir.path().join("fifo-link.yml");
        symlink(&fifo, &fifo_link).unwrap();
        let file_link = dir.path().join("file-link.yml");
        symlink(&file, &file_link).unwrap();

        for target in [&fifo, &directory, &fifo_link] {
            let mut opened = false;
            let result = remove_if_holding_with(
                target,
                b"as loaded",
                |path, links| {
                    opened = true;
                    read_target(path, links)
                },
                |_| panic!("{target:?} was removed"),
            );
            assert!(
                matches!(result, Ok(Removal::Kept)),
                "{target:?}: {result:?}"
            );
            assert!(!opened, "{target:?} was opened");
        }

        // Control: a regular file, and a link to one, are opened, following a link,
        // since the removal judges a link by the file it names.
        for (target, expected_links) in [(&file, Links::Followed), (&file_link, Links::Followed)] {
            let mut opened_with = None;
            let result = remove_if_holding_with(
                target,
                b"as loaded",
                |path, links| {
                    opened_with = Some(links);
                    read_target(path, links)
                },
                |_| Ok(()),
            );
            assert!(
                matches!(result, Ok(Removal::Removed)),
                "{target:?}: {result:?}"
            );
            assert_eq!(opened_with, Some(expected_links), "{target:?}");
        }
    }

    // A file gone by the time it is unlinked was changed by someone else, and is
    // reported as kept, not as an error.
    #[test]
    fn a_file_gone_at_the_unlink_is_kept() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("spec.yml");
        fs::write(&file, b"as loaded").unwrap();

        // A directory, or a component above that is no longer one, took its
        // place: that is a change as well.
        for kind in [
            io::ErrorKind::NotFound,
            io::ErrorKind::IsADirectory,
            io::ErrorKind::NotADirectory,
        ] {
            let result = remove_if_holding_with(&file, b"as loaded", read_target, |_| {
                Err(io::Error::from(kind))
            });

            assert!(matches!(result, Ok(Removal::Kept)), "{kind:?}: {result:?}");
        }
    }

    // A directory that took the file's place before the unlink is a change, even
    // where the unlink refuses it with `EPERM`, as macOS does.
    #[test]
    fn a_directory_at_the_unlink_is_kept_whatever_the_errno() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("spec.yml");
        fs::write(&file, b"as loaded").unwrap();

        let result = remove_if_holding_with(&file, b"as loaded", read_target, |path| {
            fs::remove_file(path).unwrap();
            fs::create_dir(path).unwrap();
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        });

        assert!(matches!(result, Ok(Removal::Kept)), "{result:?}");
        assert!(file.is_dir(), "the directory was removed");
    }

    // A path that no longer leads anywhere when the unlink fails, here because a
    // file took its parent directory's place, is gone like a missing file.
    #[test]
    fn a_path_gone_when_the_unlink_fails_is_kept() {
        let dir = tempdir().unwrap();
        let parent = dir.path().join("packages");
        fs::create_dir(&parent).unwrap();
        let file = parent.join("spec.yml");
        fs::write(&file, b"as loaded").unwrap();

        let result = remove_if_holding_with(&file, b"as loaded", read_target, |_| {
            fs::remove_dir_all(&parent).unwrap();
            fs::write(&parent, b"not a directory").unwrap();
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        });

        assert!(matches!(result, Ok(Removal::Kept)), "{result:?}");
    }

    // A file whose length is not the expected one is not read: the stat already
    // says it changed.
    #[test]
    fn a_file_of_another_length_is_kept_without_reading_it() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("spec.yml");
        fs::write(&file, b"as loaded, then edited").unwrap();

        let result = remove_if_holding_with(
            &file,
            b"as loaded",
            |_, _| panic!("a file of another length was read"),
            |_| panic!("a file of another length was removed"),
        );

        assert!(matches!(result, Ok(Removal::Kept)), "{result:?}");
    }

    // A link that takes the file's place between the stat and the open is found by
    // the read: something else is there, so it is kept.
    #[test]
    fn a_link_swapped_in_before_the_open_is_kept() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("spec.yml");
        fs::write(&file, b"as loaded").unwrap();

        let result = remove_if_holding_with(
            &file,
            b"as loaded",
            |_, _| Ok(TargetRead::Link { points_to: None }),
            |_| panic!("the swapped-in link was removed"),
        );

        assert!(matches!(result, Ok(Removal::Kept)), "{result:?}");
    }

    // Any other failure to unlink, and a file selfie may not read, is refused as
    // itself, naming the file.
    #[test]
    fn a_failure_to_read_or_unlink_names_the_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("spec.yml");
        fs::write(&file, b"as loaded").unwrap();

        let unlink_refused = remove_if_holding_with(&file, b"as loaded", read_target, |_| {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        });
        match unlink_refused {
            Err(FileSystemError::IoError(e)) => {
                assert_eq!(e.path(), Some(file.as_path()), "{e:?}");
            }
            other => panic!("expected the unlink failure, got {other:?}"),
        }

        if nix::unistd::Uid::effective().is_root() {
            return;
        }
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = remove(&file, b"as loaded");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        match unreadable {
            Err(FileSystemError::IoError(e)) => {
                assert_eq!(e.path(), Some(file.as_path()), "{e:?}");
            }
            other => panic!("expected the read failure, got {other:?}"),
        }
        assert!(file.exists(), "the unreadable file was removed");
    }
}

// The swap a rewrite that replaces only the bytes it read puts its file in place
// with, through an `exchange` that lets a change land at the last instant.
#[cfg(test)]
mod swap_if_holding_tests {
    use std::cell::Cell;
    use std::os::unix::fs::symlink;

    use super::*;
    use tempfile::{TempDir, tempdir};

    // A directory holding `spec.yml` at "as loaded" and a flushed temporary file
    // beside it holding "rewritten", as `write_by_rename` leaves them.
    fn staged() -> (TempDir, PathBuf, tempfile::NamedTempFile) {
        use std::io::Write as _;
        let dir = tempdir().unwrap();
        let target = dir.path().join("spec.yml");
        fs::write(&target, b"as loaded").unwrap();
        let mut tmp = tempfile::Builder::new()
            .prefix(".selfie-")
            .tempfile_in(dir.path())
            .unwrap();
        tmp.write_all(b"rewritten").unwrap();
        (dir, target, tmp)
    }

    // This lists the names in `dir`, sorted.
    fn names(dir: &TempDir) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    // Runs `change` on the first call only, then swaps for real.
    fn changing_first(change: impl Fn(&Path)) -> impl Fn(&Path, &Path) -> io::Result<()> {
        changing_around_first(change, |_| {})
    }

    // Runs `before` ahead of the first swap and `after` once that swap is done,
    // then swaps for real on every later call.
    fn changing_around_first(
        before: impl Fn(&Path),
        after: impl Fn(&Path),
    ) -> impl Fn(&Path, &Path) -> io::Result<()> {
        let called = Cell::new(false);
        move |a, b| {
            if called.replace(true) {
                return exchange_names(a, b);
            }
            before(b);
            exchange_names(a, b)?;
            after(b);
            Ok(())
        }
    }

    #[test]
    fn an_unchanged_file_is_replaced_and_nothing_is_left_beside_it() {
        let (dir, target, tmp) = staged();

        let placed = swap_if_holding(tmp, &target, b"as loaded", exchange_names).unwrap();

        assert_eq!(placed, Placed::Written);
        assert_eq!(fs::read(&target).unwrap(), b"rewritten");
        assert_eq!(names(&dir), ["spec.yml"]);
    }

    #[test]
    fn a_change_landing_at_the_rename_itself_is_kept() {
        for (name, change) in [
            (
                "in place",
                (|path: &Path| fs::write(path, b"theirs").unwrap()) as fn(&Path),
            ),
            ("by rename", |path: &Path| {
                let theirs = path.with_file_name("theirs.tmp");
                fs::write(&theirs, b"theirs").unwrap();
                fs::rename(&theirs, path).unwrap();
            }),
        ] {
            let (dir, target, tmp) = staged();

            let placed =
                swap_if_holding(tmp, &target, b"as loaded", changing_first(change)).unwrap();

            assert_eq!(placed, Placed::Kept, "{name}");
            assert_eq!(fs::read(&target).unwrap(), b"theirs", "{name}");
            assert_eq!(names(&dir), ["spec.yml"], "{name}");
        }
    }

    #[test]
    fn a_link_put_there_at_the_rename_is_put_back() {
        let (dir, target, tmp) = staged();
        let elsewhere = dir.path().join("elsewhere");
        fs::write(&elsewhere, b"as loaded").unwrap();

        let placed = swap_if_holding(
            tmp,
            &target,
            b"as loaded",
            changing_first(|path| {
                fs::remove_file(path).unwrap();
                symlink("elsewhere", path).unwrap();
            }),
        )
        .unwrap();

        assert_eq!(placed, Placed::Kept);
        assert_eq!(fs::read_link(&target).unwrap(), Path::new("elsewhere"));
        assert_eq!(fs::read(&elsewhere).unwrap(), b"as loaded");
    }

    #[test]
    fn a_file_removed_at_the_rename_is_not_recreated() {
        let (dir, target, tmp) = staged();

        let placed = swap_if_holding(
            tmp,
            &target,
            b"as loaded",
            changing_first(|path| fs::remove_file(path).unwrap()),
        )
        .unwrap();

        assert_eq!(placed, Placed::Kept);
        assert!(names(&dir).is_empty(), "{:?}", names(&dir));
    }

    #[test]
    fn a_volume_that_cannot_swap_is_written_by_an_ordinary_rename() {
        for errno in [nix::errno::Errno::EINVAL, nix::errno::Errno::ENOTSUP] {
            let (dir, target, tmp) = staged();

            let placed = swap_if_holding(tmp, &target, b"as loaded", |_, _| {
                Err(io::Error::from_raw_os_error(errno as i32))
            })
            .unwrap();

            assert_eq!(placed, Placed::Written, "{errno}");
            assert_eq!(fs::read(&target).unwrap(), b"rewritten", "{errno}");
            assert_eq!(names(&dir), ["spec.yml"], "{errno}");
        }
    }

    #[test]
    fn any_other_swap_failure_is_an_error_naming_the_target() {
        let (_dir, target, tmp) = staged();

        let error = swap_if_holding(tmp, &target, b"as loaded", |_, _| {
            Err(io::Error::from_raw_os_error(nix::errno::Errno::EIO as i32))
        })
        .unwrap_err();

        let FileSystemError::IoError(failure) = error else {
            panic!("{error:?}");
        };
        assert_eq!(failure.path(), Some(target.as_path()));
        assert_eq!(fs::read(&target).unwrap(), b"as loaded");
    }

    // The other writer's bytes are at the temporary name by then, so failing to
    // swap them back must leave them there.
    #[test]
    fn bytes_that_cannot_be_put_back_are_left_beside_the_target() {
        let (dir, target, tmp) = staged();
        let calls = Cell::new(0);

        let error = swap_if_holding(tmp, &target, b"as loaded", |a, b| {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                fs::write(b, b"theirs").unwrap();
                return exchange_names(a, b);
            }
            Err(io::Error::from_raw_os_error(nix::errno::Errno::EIO as i32))
        })
        .unwrap_err();

        let FileSystemError::IoError(failure) = error else {
            panic!("{error:?}");
        };
        let left = failure.path().unwrap().to_path_buf();
        assert_ne!(left, target);
        assert_eq!(fs::read(&left).unwrap(), b"theirs");
        assert_eq!(fs::read(&target).unwrap(), b"rewritten");
        assert_eq!(names(&dir).len(), 2, "{:?}", names(&dir));
    }

    // Puts `content` at `path` by rename, as an editor's save does.
    fn saved_by_rename(path: &Path, content: &str) {
        let staged = path.with_file_name("saved.tmp");
        fs::write(&staged, content).unwrap();
        fs::rename(&staged, path).unwrap();
    }

    // A save landing after the swap is newer than anything this write saw, so it
    // stays at the target and this write is kept.
    #[test]
    fn a_save_landing_after_the_swap_stays() {
        let (dir, target, tmp) = staged();

        let placed = swap_if_holding(
            tmp,
            &target,
            b"as loaded",
            changing_around_first(
                |path| fs::write(path, b"theirs").unwrap(),
                |path| saved_by_rename(path, "newer"),
            ),
        )
        .unwrap();

        assert_eq!(placed, Placed::Kept);
        assert_eq!(fs::read(&target).unwrap(), b"newer");
        assert_eq!(names(&dir), ["spec.yml"]);
    }

    // A save landing just before the swap back would be swapped onto the
    // temporary name; it is left there, never deleted, and the error names it.
    #[test]
    fn a_save_landing_before_the_swap_back_is_left_beside_the_target() {
        let (_dir, target, tmp) = staged();
        let calls = Cell::new(0);

        let error = swap_if_holding(tmp, &target, b"as loaded", |a, b| {
            calls.set(calls.get() + 1);
            match calls.get() {
                1 => fs::write(b, b"theirs").unwrap(),
                _ => saved_by_rename(b, "newer"),
            }
            exchange_names(a, b)
        })
        .unwrap_err();

        let FileSystemError::IoError(failure) = error else {
            panic!("{error:?}");
        };
        let left = failure.path().unwrap().to_path_buf();
        assert_ne!(left, target);
        assert_eq!(fs::read(&left).unwrap(), b"newer");
        assert_eq!(fs::read(&target).unwrap(), b"theirs");
    }

    // A temporary file that vanished is this write's failure, not a change at
    // the target, which still holds what the caller read.
    #[test]
    fn a_vanished_temporary_file_is_an_error_not_a_change() {
        let (_dir, target, tmp) = staged();

        let error = swap_if_holding(tmp, &target, b"as loaded", |a, b| {
            fs::remove_file(a).unwrap();
            exchange_names(a, b)
        })
        .unwrap_err();

        let FileSystemError::IoError(failure) = error else {
            panic!("{error:?}");
        };
        assert_eq!(failure.path(), Some(target.as_path()));
        assert_eq!(fs::read(&target).unwrap(), b"as loaded");
    }

    // The tests above swap for real, so they mean something only where the
    // volume holding the temporary directory can swap. Say so when it cannot.
    #[test]
    fn this_volume_can_swap() {
        let dir = tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        fs::write(&a, b"a").unwrap();
        fs::write(&b, b"b").unwrap();

        exchange_names(&a, &b).expect("the temporary directory's volume cannot swap files");

        assert_eq!(fs::read(&a).unwrap(), b"b");
        assert_eq!(fs::read(&b).unwrap(), b"a");
    }

    // The real swap, through `write_by_rename_with`: an unchanged target is
    // replaced on this volume, with no temporary file left beside it.
    #[test]
    fn both_writers_replace_an_unchanged_file_through_the_swap() {
        for how in [
            Replacement::OwnerOnly(PrivateMode::Usual(OwnerExecute::No)),
            Replacement::NoFollow(WriteMode::Usual(ExecuteBits::NONE)),
        ] {
            let (dir, target, tmp) = staged();
            drop(tmp);

            let placed = write_by_rename_with(
                &target,
                b"rewritten",
                how,
                IfPresent::ReplaceIfHolding(Arc::from(&b"as loaded"[..])),
                || {},
            )
            .unwrap();

            assert_eq!(placed, Placed::Written);
            assert_eq!(fs::read(&target).unwrap(), b"rewritten");
            assert_eq!(names(&dir), ["spec.yml"]);
        }
    }
}

#[cfg(test)]
mod temp_file_tests {
    use super::*;
    use tempfile::tempdir;

    // The mode reaches the creating syscall, so it applies before any byte is
    // written. A mode with an execute bit and a group bit tells it apart from
    // any default under any umask.
    #[test]
    fn a_temporary_file_is_created_at_the_mode_asked_for() {
        let dir = tempdir().unwrap();
        let expected = created_at(dir.path(), 0o751);

        let name = dir.path().join(".selfie-mode");
        create_temp(&name, 0o751).unwrap();

        assert_eq!(mode_of(&name), expected);
    }

    // Created exclusively: a link planted at the name is not followed, and a file
    // already there is not reused, so the content goes nowhere but a new file.
    #[test]
    fn a_temporary_file_is_never_opened_through_what_is_at_its_name() {
        let dir = tempdir().unwrap();
        let elsewhere = dir.path().join("elsewhere");
        fs::write(&elsewhere, "theirs").unwrap();
        let linked = dir.path().join(".selfie-linked");
        std::os::unix::fs::symlink(&elsewhere, &linked).unwrap();
        let dangling = dir.path().join(".selfie-dangling");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &dangling).unwrap();
        let existing = dir.path().join(".selfie-existing");
        fs::write(&existing, "kept").unwrap();

        for name in [&linked, &dangling, &existing] {
            let error = create_temp(name, 0o600).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{name:?}");
        }
        assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "theirs");
        assert!(!dir.path().join("nowhere").exists());
        assert_eq!(fs::read_to_string(&existing).unwrap(), "kept");
    }

    // Each way of writing creates at the mode its contract names, and a mode past the
    // umask is applied only after the content is flushed, so that file starts
    // owner-only. Distinct execute bits tell the arms apart.
    #[test]
    fn each_replacement_creates_its_temporary_file_at_its_own_mode() {
        let mode = FileMode::of_bits;
        let usual = WriteMode::Usual(ExecuteBits::of_mode(0o111));
        for (how, existing, create, then) in [
            (
                Replacement::OwnerOnly(PrivateMode::Usual(OwnerExecute::Yes)),
                None,
                0o700,
                None,
            ),
            (
                Replacement::OwnerOnly(PrivateMode::Usual(OwnerExecute::No)),
                Some(0o644),
                0o600,
                None,
            ),
            (
                Replacement::OwnerOnly(PrivateMode::Exactly(mode(0o400))),
                Some(0o644),
                0o600,
                Some(0o400),
            ),
            // A mode for more than the owner loses the rest.
            (
                Replacement::OwnerOnly(PrivateMode::Exactly(mode(0o755))),
                None,
                0o600,
                Some(0o700),
            ),
            (Replacement::NoFollow(usual), None, 0o777, None),
            (
                Replacement::NoFollow(usual),
                Some(0o755),
                0o600,
                Some(0o755),
            ),
            (
                Replacement::NoFollow(WriteMode::Exactly(mode(0o644))),
                Some(0o600),
                0o600,
                Some(0o644),
            ),
        ] {
            assert_eq!(
                Modes::of(how, || existing.map(mode)),
                Modes {
                    create,
                    then: then.map(mode)
                },
            );
        }
    }

    // tempfile wraps the one error it builds itself, running out of names, in
    // text naming the directory. 65536 collisions in a row cannot be arranged,
    // so the error is built here as tempfile builds it: a wrapper with no OS
    // error number.
    #[test]
    fn an_error_tempfile_worded_keeps_its_kind_and_loses_its_text() {
        let wrapped = io::Error::new(
            io::ErrorKind::AlreadyExists,
            "too many temporary files exist at path \"/d\"",
        );
        let plain = without_tempfile_text(wrapped);
        assert_eq!(plain.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(plain.to_string(), "no free temporary name");

        let os = without_tempfile_text(io::Error::from_raw_os_error(13));
        assert_eq!(os.raw_os_error(), Some(13));
    }
}
