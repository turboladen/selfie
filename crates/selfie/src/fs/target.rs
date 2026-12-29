//! Paths selfie writes to: the three functions that construct one, the checked
//! constructor a deploy path must go through, and why the distinction between
//! them is not cosmetic.
//!
//! carries the argument for why a target must reach a
//! writer unresolved. This module is the mechanism.

use std::path::{Component, Path, PathBuf};

use crate::fs::filesystem::{EnvironmentDirectory, FileSystem, FileSystemError};
use crate::parts::{Composed, Message, Parts};
use crate::paths::{Parent, normalize_path, normalize_with};

/// The user's home directory, and nothing else.
///
/// [`expand_target_path`] takes this rather than a whole [`FileSystem`] so that
/// it *cannot* reach `canonicalize` or `expand_path`. Both resolve a path, and a
/// resolved target forfeits everything [`TargetPath`] exists to protect.
pub trait HomeDir {
    /// The user's home directory.
    ///
    /// # Errors
    ///
    /// Returns [`FileSystemError`] if the home directory cannot be determined.
    fn home(&self) -> Result<PathBuf, FileSystemError>;
}

impl<F: FileSystem + ?Sized> HomeDir for F {
    fn home(&self) -> Result<PathBuf, FileSystemError> {
        self.expand_path(Path::new("~"))
    }
}

/// A home directory that cannot be determined, so `~` stays literal.
///
/// For a caller that compares targets without knowing whose machine they will
/// deploy on, such as validation. Targets expand against it with `.` and `..`
/// resolved as text resolves them. Two that expand equal name one file on every
/// machine; two that do not may still be one file on some machine.
// "One file" assumes no directory on the way is a symlink, which text cannot see.
pub(crate) struct NoHome;

impl HomeDir for NoHome {
    fn home(&self) -> Result<PathBuf, FileSystemError> {
        Err(FileSystemError::HomeDirNotFound)
    }
}

/// A path selfie is going to write to, which nothing can resolve afterwards.
///
/// [`FileSystem::write_file_private`], [`FileSystem::write_file_no_follow`],
/// [`FileSystem::restrict_mode`] and [`FileSystem::symlink_refusal`], among others, take
/// this instead of a `&Path`, so canonicalizing and then writing fails to compile.
/// Each applies to the path **as given**.
///
/// The guarantee is that you cannot resolve one once you hold it — not that the
/// path inside was never resolved. There is no `Deref`, so `canonicalize`,
/// `exists` and `metadata` stay one explicit [`path`](TargetPath::path) away.
///
/// ```compile_fail
/// use selfie::fs::{RealFileSystem, expand_target_path};
///
/// let target = expand_target_path(&RealFileSystem, "/etc/hosts");
/// let _ = target.canonicalize();
/// ```
///
/// ```compile_fail
/// use selfie::fs::TargetPath;
///
/// let _ = TargetPath {
///     path: std::path::PathBuf::from("/etc/hosts"),
/// };
/// ```
///
/// Both must fail for the right reason and not a renamed export, so this one has
/// to build:
///
/// ```
/// use selfie::fs::{RealFileSystem, TargetPath, expand_target_path};
///
/// let target: TargetPath = expand_target_path(&RealFileSystem, "/etc/hosts");
/// assert_eq!(target.path(), std::path::Path::new("/etc/hosts"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetPath {
    path: PathBuf,
}

impl TargetPath {
    /// The path itself, for the reads and queries that do not need the guarantee.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A [`Display`](std::path::Display) for the path, as [`Path::display`] gives.
    #[must_use]
    pub fn display(&self) -> std::path::Display<'_> {
        self.path.display()
    }

    /// The key the deploy state records this target under.
    #[must_use]
    pub fn state_key(&self) -> String {
        // Every writer and reader of the deploy state takes its key from here, so
        // no two can spell one target differently.
        self.path.display().to_string()
    }
}

/// Expand a deploy target without resolving its final component.
///
/// Expands a leading `~` and resolves `.`/`..` textually. It does **not**
/// canonicalize, and must not be made to: every writer this feeds refuses or
/// replaces a symlink at the path as given, and `canonicalize` returns the
/// link's destination, so the writer would be looking at an ordinary file. That
/// is why this takes a [`HomeDir`] rather than a [`FileSystem`].
///
/// Two consequences of never touching the filesystem, both intended: a symlinked
/// *parent* directory is still followed, and `a/link/../b` becomes `a/b` rather
/// than wherever `link` points.
///
/// Extra slashes after `~/` are dropped, as a shell drops them: `~//x` is `~/x`.
///
/// A relative result, from a `~` with no home directory to expand it or from a
/// target that was never absolute, keeps what text alone cannot resolve: a `..`
/// with nothing before it to remove is kept, and so is one that would remove a
/// leading `~` the target was written with. Two targets that expand equal then name
/// one file whatever the home directory turns out to be.
///
/// `~user` is not supported. It falls through to the literal path, which is then
/// relative. This function does **not** refuse it: [`deploy_target`] does, by
/// name, and every path that deploys or tracks obtains its target from there
/// instead. Callers that only compare or display a target use this one
/// deliberately, because a spec may hold an entry the rule refuses and a
/// comparison still has to answer.
// Canonicalization would forfeit the guarantee exactly when it *succeeds*: a
// dangling link fails to canonicalize and so still reaches the writer
// unresolved. So reintroducing a resolve here is caught only by the tests whose
// links resolve, and not by the others — do not read a green run on a
// dangling-link fixture as covering it.
#[must_use]
pub fn expand_target_path<H: HomeDir + ?Sized>(home: &H, target: &str) -> TargetPath {
    let raw = if target.starts_with('~') {
        // Only the leading `~` component is expanded; everything after it is
        // joined unresolved, which is the whole point. A bare `~` or `~/` is the
        // whole path, so expansion does reach the final component there -- those
        // are directories and fail the write anyway.
        let (tilde, rest) = match target.split_once('/') {
            Some((tilde, rest)) => (tilde, Some(rest)),
            None => (target, None),
        };

        let expanded = if tilde == "~" { home.home().ok() } else { None };

        match expanded {
            // `~//x` leaves `/x` after the first slash, and joining an absolute
            // path replaces the home directory. A shell reads `~//x` as `~/x`.
            Some(home) => match rest {
                Some(rest) => home.join(rest.trim_start_matches('/')),
                None => home,
            },
            // No home directory, or a `~user` form. Falling back to the literal
            // path leaves it relative, and `deploy_target` then refuses it --
            // better than writing a credential into a directory literally named
            // `~` beneath the current directory.
            None => PathBuf::from(target),
        }
    } else {
        PathBuf::from(target)
    };

    TargetPath {
        path: normalize_target(&raw),
    }
}

// `normalize_path`, except on a relative path. There a `..` that has nothing to
// remove is kept, and so is one that would remove the leading `~` of a target
// written with one: `~` stands for a directory of unknown depth, so dropping either
// would merge `~/../a/.x` with `~/../../a/.x` and `~/../~/.x` with `~/.x`, pairs
// that are two files on every machine. Whether the target is `~`-rooted is read off
// what was written, not off the normalized shape, so `./~/../x` is a directory
// named `~` and normalizes to `x`. An absolute path is unaffected, since a `..` at
// its root is the root.
fn normalize_target(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return normalize_path(path);
    }
    let tilde_rooted = path.components().next() == Some(Component::Normal("~".as_ref()));
    normalize_with(path, |parts| match parts {
        [Component::Normal(_)] if tilde_rooted => Parent::Keep,
        [.., Component::Normal(_)] => Parent::Pop,
        _ => Parent::Keep,
    })
}

/// A path *inside* a directory selfie manages, taken exactly as given.
///
/// The weakest of the three constructors, and the only one not about a deploy
/// target. It promises less than the others:
///
/// - No [`TargetRejection`] rule: it neither requires an absolute path nor
///   refuses `~user/…`.
/// - No expansion and no normalization. A leading `~` stays a literal `~`.
/// - No I/O, so it cannot resolve anything. What goes in is what the writer sees.
///
/// **Never call this on a user-supplied deploy target** — that is
/// [`deploy_target`]'s job, and routing one through here drops the rule every
/// command applies to targets. Its inputs are paths selfie built itself from a
/// configured directory plus already-validated components.
// It exists because the writers and refusal checks take a `TargetPath`, and
// selfie also reads and writes paths it composed itself — `track`'s copy into
// the dotfiles repository, the YAML `save_package` writes, the repository files
// `deploy` and `drift` read. Those need the same no-symlink, no-fifo treatment.
//
// `pub(crate)` and not re-exported, so `expand_target_path` remains the only
// constructor reachable outside this crate.
#[must_use]
pub(crate) fn repository_path(path: &Path) -> TargetPath {
    TargetPath {
        path: path.to_path_buf(),
    }
}

/// Why selfie will not deploy to a target.
///
/// The whole rule, and the only wording any command uses to refuse one, so
/// `selfie spec validate`, `selfie dotfiles deploy`, `dotfiles drift` and the track
/// commands cannot describe the same target differently.
///
/// The three causes are not all decidable at the same time, which is deliberate:
/// [`of`](TargetRejection::of) reads the target as written and so can run
/// offline, while [`NoHome`](TargetRejection::NoHome) depends on the machine and
/// can only be seen after expansion. They render alike because they answer the
/// same user question.
///
/// Its sentence says what is wrong, phrased to read after `"Dotfile "`, after
/// `"Skipping 'X': "` and after `"Cannot track 'X': "` alike: it starts
/// lowercase with the subject it is about and ends without punctuation. What to
/// do about it is [`suggestion`](Self::suggestion), so a caller that shows both
/// supplies the stop between them.
// Not an `Error`: every caller puts the sentence in a frame of its own, and an
// `Error` would reach a user bare through `?`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetRejection {
    /// `~user/...`. Selfie does not resolve another user's home directory.
    NamedUserHome,
    /// Neither absolute nor `~/`-relative.
    Relative,
    /// `~/...`, but there is no usable home directory to expand it against, for
    /// the reason held. Machine state rather than a defect in the spec, and so
    /// never produced by [`of`](TargetRejection::of).
    // A `Message` and not the `FileSystemError` it words, which has no equality.
    NoHome(Message),
}

impl TargetRejection {
    /// The rule applied to the target *as written*.
    ///
    /// Needs no home directory, so `selfie spec validate` applies offline the
    /// same rule deploy applies at deploy time. Cannot return
    /// [`NoHome`](Self::NoHome): that one is machine state, not spec state, and
    /// only [`deploy_target`]'s post-expansion check can see it.
    #[must_use]
    pub fn of(target: &str) -> Option<Self> {
        // A bare `~` and a `~/…` are the supported forms. `starts_with('~')`
        // alone would admit `~alice/.gemrc`, which cannot deploy.
        if target == "~" || target.starts_with("~/") {
            return None;
        }

        if target.starts_with('~') {
            return Some(Self::NamedUserHome);
        }

        if Path::new(target).is_absolute() {
            return None;
        }

        Some(Self::Relative)
    }

    /// What to write instead.
    #[must_use]
    pub fn suggestion(&self) -> &'static str {
        match self {
            Self::NamedUserHome => {
                "Use '~/…' for your own home directory, or an absolute path like '/etc/config'."
            }
            Self::Relative => {
                "Use '~/.config/file' for a path under your home directory, or an absolute path \
                 like '/etc/config'."
            }
            Self::NoHome(_) => {
                "Set HOME to an absolute path, or write the target as an absolute path."
            }
        }
    }
}

crate::parts::display_from_parts!(TargetRejection);

impl Composed for TargetRejection {
    fn parts(&self) -> Parts<'_> {
        let parts = Parts::new();
        match self {
            Self::NamedUserHome => parts.text(
                "target uses the '~user' form; selfie does not resolve another user's home \
                 directory",
            ),
            Self::Relative => {
                parts.text("target path is not absolute; it must be absolute or start with '~/'")
            }
            Self::NoHome(cause) => parts
                .text("target starts with '~/', which cannot be expanded: ")
                .append(cause.parts()),
        }
    }
}

/// The constructor a deploy or track path must use.
///
/// Says *when* to call it rather than only what it does, because the question
/// this module exists to answer is "what must I call before writing to a
/// target?" and [`expand_target_path`] is the wrong answer to it. That one is
/// for callers who only compare or display a target; this one is for callers who
/// are going to act on it.
///
/// Applies [`TargetRejection::of`] first, then expands, then re-checks that what
/// came back is absolute. The re-check is not redundant: a `~/…` whose home
/// directory cannot be determined falls through to the literal relative path,
/// which the textual rule cannot see. It is also what keeps "a [`TargetPath`]
/// from `deploy_target` is absolute" true if the rule and the expander ever
/// drift apart.
///
/// Mints nothing itself -- it delegates to [`expand_target_path`], so the set of
/// functions that construct a [`TargetPath`] is unchanged.
///
/// # Errors
///
/// [`TargetRejection`] naming the form that was refused.
pub fn deploy_target<H: HomeDir + ?Sized>(
    home: &H,
    target: &str,
) -> Result<TargetPath, TargetRejection> {
    if let Some(rejection) = TargetRejection::of(target) {
        return Err(rejection);
    }

    let path = expand_target_path(home, target);

    if !path.path().is_absolute() {
        // The expansion answers a path either way, so the home directory is asked
        // again for what was wrong with it. One that is given and still leaves
        // the target relative is itself relative.
        let cause = home.home().map_or_else(
            |error| error,
            |path| FileSystemError::NotAbsolute {
                of: EnvironmentDirectory::Home,
                path,
            },
        );
        return Err(TargetRejection::NoHome(cause.parts().into()));
    }

    Ok(path)
}

// The form of `target` to record in a spec: `~`-relative when it names a path
// under the home directory, so the entry means the same file on another machine.
// The inverse of `expand_target_path`. A target outside the home directory is left
// absolute -- `/etc/nginx.conf` names the same file everywhere -- and so is one
// with no home directory to measure against. Home is taken as `expand_path` gives
// it, which canonicalizes, so a `$HOME` with a symlinked component named
// unresolved records absolute.

// Takes the expansion, never the string it came from: what is recorded has to be
// derived from the `TargetPath` the target rule checked, or a rule landing on one
// expansion and not the other makes the two disagree (selfie-uhs7).
#[must_use]
pub(crate) fn portable_target<H: HomeDir + ?Sized>(home_dir: &H, expanded: &TargetPath) -> String {
    let Ok(home) = home_dir.home() else {
        return expanded.display().to_string();
    };

    collapse_home(&home, expanded.path())
}

// Comparison must stay component-wise. `/home/steven` is not under `/home/steve`,
// but a byte-prefix strip yields `~n/.gemrc` -- a path that deploys somewhere
// else and reports success.
fn collapse_home(home: &Path, expanded: &Path) -> String {
    // A home with no normal component -- `HOME=/`, a container running as root --
    // would put every absolute path under it, `/etc/nginx.conf` included.
    if !home
        .components()
        .any(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return expanded.to_string_lossy().into_owned();
    }

    match expanded.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => Path::new("~").join(rest).to_string_lossy().into_owned(),
        Err(_) => expanded.to_string_lossy().into_owned(),
    }
}

/// Why the deploy state has no directory. Each message names the fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatePathError {
    /// No `state_directory` is configured and the home directory cannot be
    /// determined, for the reason held, so neither route to a path is open.
    // A `Message` for the reason `TargetRejection::NoHome` holds one.
    NoHome(Message),
    /// The configured `state_directory` is not an absolute path.
    NotAbsolute(PathBuf),
}

crate::parts::display_from_parts!(error StatePathError);

impl crate::parts::Composed for StatePathError {
    fn parts(&self) -> crate::parts::Parts<'_> {
        let parts = crate::parts::Parts::new();
        match self {
            Self::NoHome(cause) => parts
                .text(
                    "no state_directory is configured and the home directory cannot be determined: ",
                )
                .append(cause.parts())
                .text(". Set state_directory in the config, or fix HOME"),
            Self::NotAbsolute(path) => not_absolute_parts("state_directory", path),
        }
    }
}

// The sentence for a directory setting that is not absolute, or, when its `~`
// could not be expanded, for that and the reason.
pub(crate) fn unusable_setting_parts<'a>(
    key: &'static str,
    path: &'a Path,
    unexpanded: Option<&'a FileSystemError>,
) -> crate::parts::Parts<'a> {
    match unexpanded {
        Some(error) => crate::parts::Parts::new()
            .text(key)
            .text(" '")
            .path(path)
            .text("' cannot be expanded: ")
            .append(crate::parts::Composed::parts(error)),
        None => not_absolute_parts(key, path),
    }
}

// The sentence for a directory setting `key` whose value `path` is not
// absolute, worded alike for every directory setting.
pub(crate) fn not_absolute_parts<'a>(key: &'static str, path: &'a Path) -> crate::parts::Parts<'a> {
    crate::parts::Parts::new()
        .text(key)
        .text(" '")
        .path(path)
        .text(
            "' is not an absolute path. Use an absolute path; a leading `~` or `~/` is \
             expanded, but only when the home directory can be determined, and `~user` is not",
        )
}

/// The directory the deploy state lives in: `configured` as given, or the
/// XDG state home fallback under the home directory.
///
/// # Errors
///
/// [`StatePathError`] if `configured` is not absolute, or if it is absent and
/// the home directory cannot be determined.
pub fn state_directory<H: HomeDir + ?Sized>(
    home: &H,
    configured: Option<&Path>,
) -> Result<PathBuf, StatePathError> {
    // Used exactly as given, so what comes back is only as unresolved as the
    // caller was configured with. A relative value would resolve against the
    // process working directory, and a `~` naming another user is left as
    // written, so `~user/state` would otherwise land in `./~user/state`.
    if let Some(configured) = configured {
        if !configured.is_absolute() {
            return Err(StatePathError::NotAbsolute(configured.to_path_buf()));
        }
        return Ok(configured.to_path_buf());
    }

    // XDG_STATE_HOME (`~/.local/state/selfie`) per the XDG Base Directory
    // Specification: deploy state is per-machine, non-portable data.
    //
    // `home()` expands `~` alone rather than the whole path, because
    // `expand_path` canonicalizes and a canonicalized state path lets
    // `write_file_private` replace what a planted symlink points at.
    let home = home
        .home()
        .map_err(|error| StatePathError::NoHome(error.parts().into()))?;
    Ok(home.join(".local").join("state").join("selfie"))
}

// The deploy state file's path: `state_directory` plus the filename, joined
// unresolved.
//
// `filename` holds no separator, so anything a caller needs beside this file --
// the backups directory, say -- is one `with_file_name` away and comes from this
// same resolution rather than a second one.
pub(crate) fn state_file_path<H: HomeDir + ?Sized>(
    home: &H,
    configured: Option<&Path>,
    filename: &str,
) -> Result<TargetPath, StatePathError> {
    Ok(TargetPath {
        path: state_directory(home, configured)?.join(filename),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // What text alone can resolve, and what it must keep. Each row is a target as
    // written and the key it normalizes to.
    #[test]
    fn a_target_keeps_what_text_cannot_resolve() {
        for (written, key) in [
            ("/../a", "/a"),         // a `..` at the root is the root
            ("/a/./b/../c", "/a/c"), // absolute, resolved as before
            ("a/../..", ".."),       // nothing left to remove: kept
            ("~/a/../.x", "~/.x"),   // below home: resolved
            ("~/../a/.x", "~/../a/.x"),
            ("~/../~/..", "~/.."), // the second `~` is a directory named `~`
            ("./~/../x", "x"),     // not `~`-rooted as written
        ] {
            assert_eq!(
                normalize_target(Path::new(written)),
                Path::new(key),
                "{written}"
            );
        }
        assert_ne!(
            normalize_target(Path::new("./~/../x")),
            normalize_target(Path::new("~/../x"))
        );
    }

    // A home directory already in hand, where a mock cannot serve:
    // `mock_expand_path` answers once, and both a rule table expanding `~`
    // repeatedly and a `portable_target` call whose expansion also asks need one
    // that always answers.
    struct KnownHome(PathBuf);

    impl HomeDir for KnownHome {
        fn home(&self) -> Result<PathBuf, FileSystemError> {
            Ok(self.0.clone())
        }
    }
    use crate::fs::MockFileSystem;

    #[test]
    fn an_absolute_target_is_left_alone() {
        let fs = MockFileSystem::default();
        let result = expand_target_path(&fs, "/tmp/some/file");
        assert_eq!(result.path(), Path::new("/tmp/some/file"));
    }

    #[test]
    fn a_leading_tilde_expands_and_the_rest_is_joined() {
        let mut fs = MockFileSystem::default();
        fs.mock_expand_path("~", "/home/user");
        let result = expand_target_path(&fs, "~/test-file");
        assert_eq!(result.path(), Path::new("/home/user/test-file"));
    }

    #[test]
    fn a_named_tilde_is_not_expanded() {
        let fs = MockFileSystem::default();
        let result = expand_target_path(&fs, "~alice/test-file");
        assert_eq!(result.path(), Path::new("~alice/test-file"));
    }

    // A filesystem whose home directory cannot be determined.
    //
    // The only fixture that reaches `deploy_target`'s post-expansion re-check:
    // every other input is decided by `TargetRejection::of` before expansion.
    fn no_home() -> MockFileSystem {
        let mut fs = MockFileSystem::default();
        fs.expect_expand_path().returning(|_| {
            Err(FileSystemError::IoError(
                std::io::Error::other("no home").into(),
            ))
        });
        fs
    }

    #[test]
    fn a_named_user_target_is_refused_by_name() {
        let fs = MockFileSystem::default();
        assert_eq!(
            deploy_target(&fs, "~alice/.gemrc"),
            Err(TargetRejection::NamedUserHome)
        );
        // No slash is the other form the old validator accepted, since it tested
        // `starts_with('~')`. It never reaches the expander -- `of` refuses it
        // first, which is why this fixture needs no mocked home directory.
        assert_eq!(
            deploy_target(&fs, "~alice"),
            Err(TargetRejection::NamedUserHome)
        );
    }

    #[test]
    fn a_relative_target_is_refused() {
        let fs = MockFileSystem::default();
        assert_eq!(
            deploy_target(&fs, "relative/path.txt"),
            Err(TargetRejection::Relative)
        );
        assert_eq!(deploy_target(&fs, ""), Err(TargetRejection::Relative));
    }

    // The reason `deploy_target` re-checks after expanding rather than trusting
    // the textual rule: `~/…` is a supported form, so the rule passes it, and
    // only expansion can discover there is no home directory to expand it
    // against. Refusing it as `NoHome` rather than as `Relative` is the point --
    // the path the user wrote does start with `~/`, so telling them it is not
    // absolute describes a rule their input appears to satisfy.
    #[test]
    fn a_tilde_target_with_no_home_directory_is_refused() {
        let rejection = deploy_target(&no_home(), "~/.gemrc").unwrap_err();
        assert_eq!(
            rejection.to_string(),
            "target starts with '~/', which cannot be expanded: IO error: no home"
        );
    }

    // A home directory that is not absolute is named, and as a path, so the CLI
    // escapes it, whether the file system refuses it or hands it back.
    #[test]
    fn a_tilde_target_under_a_relative_home_names_the_home_directory() {
        struct RefusedHome;
        impl HomeDir for RefusedHome {
            fn home(&self) -> Result<PathBuf, FileSystemError> {
                Err(FileSystemError::NotAbsolute {
                    of: EnvironmentDirectory::Home,
                    path: "h".into(),
                })
            }
        }

        for rejection in [
            deploy_target(&RefusedHome, "~/.gemrc").unwrap_err(),
            deploy_target(&KnownHome("h".into()), "~/.gemrc").unwrap_err(),
        ] {
            let message = Message::from(rejection.parts());
            assert_eq!(
                message.to_string(),
                "target starts with '~/', which cannot be expanded: Home directory 'h' is not an \
                 absolute path"
            );
            assert_eq!(crate::parts::values_of(&message), ["h"]);
        }
    }

    #[test]
    fn an_absolute_target_and_a_tilde_target_are_accepted() {
        let fs = MockFileSystem::default();
        assert_eq!(
            deploy_target(&fs, "/etc/hosts").unwrap().path(),
            Path::new("/etc/hosts")
        );

        // The control: a `deploy_target` that refused everything would pass the
        // three tests above and fail here, and so would one that stopped
        // expanding.
        let mut fs = MockFileSystem::default();
        fs.mock_expand_path("~", "/home/user");
        assert_eq!(
            deploy_target(&fs, "~/test-file").unwrap().path(),
            Path::new("/home/user/test-file")
        );
    }

    // Extra slashes after `~` mean what they mean to a shell: `~//x` is `~/x`.
    // `Path::join` replaces its base when handed an absolute path, so joining
    // the `/x` left after the first slash would deploy to `/x`, outside the home
    // directory. The single-slash row is the control.
    #[test]
    fn extra_slashes_after_the_tilde_stay_under_the_home_directory() {
        for (target, expected) in [
            ("~//.gemrc", "/home/user/.gemrc"),
            ("~///.gemrc", "/home/user/.gemrc"),
            ("~//", "/home/user"),
            ("~/.gemrc", "/home/user/.gemrc"),
        ] {
            let mut fs = MockFileSystem::default();
            fs.mock_expand_path("~", "/home/user");
            assert_eq!(
                deploy_target(&fs, target).unwrap().path(),
                Path::new(expected),
                "target: {target}"
            );
        }
    }

    // The refusal for `~user/…` must name the unsupported form. Restating the
    // absoluteness rule describes a rule the input visibly satisfies -- it starts
    // with `~` -- so a message that does that has to fail here.
    #[test]
    fn the_named_user_refusal_does_not_restate_the_absoluteness_rule() {
        let message = TargetRejection::NamedUserHome.to_string();
        assert!(message.contains("~user"), "got: {message}");
        assert!(!message.contains("is not absolute"), "got: {message}");
        assert!(!message.contains("must be absolute"), "got: {message}");
    }

    // The textual rule and the whole rule must agree on every target, or a spec
    // passes `selfie spec validate` and then fails to deploy (selfie-jlum).
    //
    // Catches `of` wrongly *accepting* a form expansion cannot make absolute.
    // It does not catch `of` wrongly rejecting a good form -- both sides then
    // agree on "refused" -- so the accept assertions in
    // `an_absolute_target_and_a_tilde_target_are_accepted` cover that, and
    // `a_named_user_target_is_refused_by_name` catches a downgrade to `Relative`.
    //
    // `../x` pins the agreement, not what normalization does with `..`.
    #[test]
    fn the_textual_rule_and_the_deploy_rule_agree() {
        // `KnownHome` rather than a mock: `mock_expand_path` is `return_once`, and
        // this table expands `~` more than once.
        let fs = KnownHome(PathBuf::from("/home/user"));

        for target in [
            "~", "~/", "~/x", "~alice", "~alice/x", "/x", "x", "", "./x", "../x", "~/../..",
        ] {
            assert_eq!(
                TargetRejection::of(target).is_none(),
                deploy_target(&fs, target).is_ok(),
                "the two rules disagree about {target:?}"
            );
        }
    }

    fn collapsed(home: &str, expanded: &str) -> String {
        collapse_home(Path::new(home), Path::new(expanded))
    }

    #[test]
    fn a_target_under_home_is_recorded_with_a_tilde() {
        assert_eq!(
            collapsed(
                "/Users/sloveless",
                "/Users/sloveless/.config/ghostty/config"
            ),
            "~/.config/ghostty/config"
        );
    }

    #[test]
    fn a_home_that_is_only_a_string_prefix_is_not_collapsed() {
        assert_eq!(
            collapsed("/home/steve", "/home/steven/.gemrc"),
            "/home/steven/.gemrc"
        );
        assert_eq!(
            collapsed("/Users/sloveless", "/Users/sloveless-old/.config/x"),
            "/Users/sloveless-old/.config/x"
        );
    }

    #[test]
    fn a_root_home_does_not_swallow_a_system_path() {
        assert_eq!(collapsed("/", "/etc/nginx.conf"), "/etc/nginx.conf");
    }

    #[test]
    fn a_target_outside_home_is_recorded_unchanged() {
        assert_eq!(
            collapsed("/home/steve", "/etc/nginx.conf"),
            "/etc/nginx.conf"
        );
    }

    #[test]
    fn home_itself_collapses_to_a_bare_tilde() {
        assert_eq!(collapsed("/home/steve", "/home/steve"), "~");
    }

    #[test]
    fn a_hand_written_tilde_target_round_trips_unchanged() {
        // `KnownHome` rather than a mock, for the reason
        // `the_textual_rule_and_the_deploy_rule_agree` gives: the expansion and
        // the collapse each ask for home, and `mock_expand_path` answers once.
        let fs = KnownHome(PathBuf::from("/home/user"));
        assert_eq!(
            portable_target(&fs, &expand_target_path(&fs, "~/.config/bat/config")),
            "~/.config/bat/config"
        );
    }

    // `docs/package-files.md` promises this. It holds only transitively, through
    // `expand_target_path`'s `normalize_path`, so nothing else asserts it.
    #[test]
    fn a_recorded_target_is_normalized() {
        let fs = KnownHome(PathBuf::from("/home/user"));
        assert_eq!(
            portable_target(&fs, &expand_target_path(&fs, "~/.config/../.gemrc")),
            "~/.gemrc"
        );
    }

    #[test]
    fn a_target_is_recorded_as_given_when_there_is_no_home() {
        let mut fs = MockFileSystem::default();
        fs.expect_expand_path().returning(|_| {
            Err(FileSystemError::IoError(
                std::io::Error::other("no home").into(),
            ))
        });
        assert_eq!(
            portable_target(&fs, &expand_target_path(&fs, "/Users/sloveless/.gemrc")),
            "/Users/sloveless/.gemrc"
        );
    }

    // `repository_path` must stay the identity on the path it is handed. Written
    // as an absence test on purpose: the risk it guards is not a wrong result
    // today but someone later "unifying" the three constructors by routing this
    // one through `expand_target_path`. Each row below is a transformation that
    // function performs and this one must not, so the unification fails here
    // rather than silently rewriting a repository path.
    //
    // The `~` row is the one that bites hardest: a dotfiles directory literally
    // named `~` is legal, and expanding it would send a track copy into the home
    // directory instead.
    #[test]
    fn a_repository_path_is_taken_exactly_as_given() {
        for raw in [
            "/pkgs/fnm/config.fish",   // absolute, untouched
            "~/pkgs/fnm/config.fish",  // no tilde expansion
            "~alice/pkgs/config.fish", // no named-user handling
            "pkgs/fnm/config.fish",    // relative is accepted, not refused
            "/pkgs/./fnm/../fnm/c",    // no normalization
            "",                        // no emptiness rule
        ] {
            assert_eq!(
                repository_path(Path::new(raw)).path(),
                Path::new(raw),
                "repository_path transformed {raw:?}"
            );
        }
    }

    // A home directory is mocked here and ignored by construction: the function
    // takes no `HomeDir`, so this asserts the *type* cannot reach one. If someone
    // gives it a `HomeDir` parameter, this stops compiling rather than silently
    // starting to expand.
    #[test]
    fn a_repository_path_needs_no_home_directory() {
        let raw = Path::new("~/pkgs/config.fish");
        assert_eq!(repository_path(raw).path(), raw);
    }

    #[test]
    fn a_configured_state_directory_is_used_as_given() {
        let fs = MockFileSystem::default();
        let state_dir = PathBuf::from("/var/state");
        let result = state_file_path(&fs, Some(&state_dir), "deploy-state.yml").unwrap();
        assert_eq!(result.path(), Path::new("/var/state/deploy-state.yml"));
    }

    // A relative configured directory is refused rather than joined: it would
    // resolve against the process working directory, and `~/state` typed into a
    // flag is relative because nothing expands it. The mock has no expectations,
    // so consulting the home directory here would panic.
    #[test]
    fn a_relative_state_directory_is_refused() {
        let fs = MockFileSystem::default();
        for relative in ["relative/state", "~/state"] {
            let error = state_file_path(&fs, Some(Path::new(relative)), "deploy-state.yml")
                .expect_err("a relative directory must be refused");
            assert_eq!(error, StatePathError::NotAbsolute(PathBuf::from(relative)));
            let message = error.to_string();
            assert!(
                message.contains(relative) && message.contains("not an absolute path"),
                "{message}"
            );
        }
    }

    #[test]
    fn a_state_path_with_no_home_directory_says_why() {
        assert_eq!(
            state_file_path(&no_home(), None, "deploy-state.yml")
                .unwrap_err()
                .to_string(),
            "no state_directory is configured and the home directory cannot be determined: \
             IO error: no home. Set state_directory in the config, or fix HOME"
        );
    }

    #[test]
    fn the_default_state_path_lands_under_xdg_state_home() {
        let mut fs = MockFileSystem::default();
        fs.mock_expand_path("~", "/home/user");
        let result = state_file_path(&fs, None, "deploy-state.yml").unwrap();
        assert_eq!(
            result.path(),
            Path::new("/home/user/.local/state/selfie/deploy-state.yml")
        );
    }
}
