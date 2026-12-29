use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    fs::{
        DirectoryState, FileMode, FileSystem,
        filesystem::{FileSystemError, IfPresent, IoFailure, Placed, Removal},
        mode::{new_files_are_owner_only, repository_file_mode},
        target::repository_path,
    },
    package::{
        GetPackage, Package, SpecOrigin,
        port::{
            Created, ListPackagesOutput, PackageError, PackageListError, PackageParseError,
            PackageParseKind, PackageRepoError, PackageRepository, ReferencedFileError,
            RefusedChange, RefusedSpecFile, SharedName, SymlinkReason, UnreadableSpecFile,
            UntrustedLevel, UntrustedLevels, UnwritableReason,
        },
    },
    parts::Composed,
};

// What a spec write may land on, which decides what the write does with what it
// finds there.
#[derive(Clone, Copy)]
enum Over<'a> {
    // A new spec is written where nothing is.
    Nothing,
    // The file the package was parsed from still holds this text.
    Loaded(&'a str),
    // The package was not parsed from the file at the path.
    NotLoaded,
}

#[derive(Debug, Clone)]
pub struct YamlPackageRepository<F: FileSystem> {
    fs: F,
    package_dir: PathBuf,
    origin: SpecOrigin,
}

/// A [`FileSystemError`] as an [`io::Error`] with its kind intact.
///
/// The kind is the signal, not decoration: `PermissionDenied` is what tells a consumer
/// the directory is there and hiding entries rather than absent, and it is the only way
/// [`DirectoryState::Unlistable`](crate::fs::DirectoryState::Unlistable) is ever
/// reached. `io::Error::other` makes every kind `Other`, which sends an unreadable
/// directory down the "classify the path instead" route and back out as a plain
/// directory, so every listing failure in this file converts through here.
fn preserving_kind(error: FileSystemError) -> std::io::Error {
    match &error {
        FileSystemError::IoError(io) => std::io::Error::new(io.error().kind(), error.to_string()),
        _ => std::io::Error::other(error.to_string()),
    }
}

/// Every entry in the spec directory `dir`, or why it could not be listed.
///
/// Every reader of a spec directory lists it through this, so each classifies
/// a directory it cannot read the same way.
///
/// # Errors
///
/// [`PackageListError`] carrying `dir` and what is at it, when that is not a
/// directory or its entries cannot be read.
pub(crate) fn list_spec_directory<F: FileSystem + ?Sized>(
    fs: &F,
    dir: &Path,
) -> Result<Vec<PathBuf>, PackageListError> {
    // One probe, not two, and `path_exists` is not it: that answers false for a
    // dangling symlink, a symlink loop and a directory behind a parent that denies
    // access alike, so a caller acting on it cannot tell an empty path from one it
    // was not allowed to look at.
    match fs.directory_state(dir) {
        DirectoryState::Directory => {}
        // Every other state travels whole. The error carries the path and the
        // classification made here, so no consumer stats the path again: that is
        // how one of them came to call an unreadable directory "not found" and
        // offer a `mkdir -p` that cannot work.
        state => return Err(PackageListError::new(dir.to_path_buf(), state)),
    }
    fs.list_directory(dir)
        .map_err(preserving_kind)
        .map_err(|error| PackageListError::from_listing(fs, dir.to_path_buf(), &error))
}

/// The names of the packages whose spec files are in `dir`, sorted, without
/// reading any of them.
///
/// Each is the name every command knows the package by, so `Neovim.YML` is
/// `neovim`, and each appears once, even for a package with two spec files. A
/// file whose stem no command accepts as a name, such as `my pkg.yml`, is left
/// out.
///
/// # Errors
///
/// [`PackageListError`] carrying `dir` and what is at it, when that is not a
/// directory or its entries cannot be read.
pub fn package_names<F: FileSystem + ?Sized>(
    fs: &F,
    dir: &Path,
) -> Result<BTreeSet<String>, PackageListError> {
    Ok(list_spec_directory(fs, dir)?
        .iter()
        // The stem as spelled, as `load_package_from_file` checks it, so no
        // name is offered whose spec every command refuses to load.
        .filter(|path| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(crate::package::is_valid_spec_name)
        })
        .filter_map(|path| crate::package::spec_name_of(path))
        .collect())
}

impl<F: FileSystem> YamlPackageRepository<F> {
    /// A repository over `package_dir`, whose specs are of kind `origin`.
    ///
    /// The origin is asked for rather than inferred because the same type reads
    /// both configured directories and cannot tell them apart from the path.
    /// Every package this repository loads carries it.
    pub fn new(fs: F, package_dir: PathBuf, origin: SpecOrigin) -> Self {
        Self {
            fs,
            package_dir,
            origin,
        }
    }

    /// List all YAML files in a directory, in sorted path order.
    ///
    /// The sort is load-bearing, not cosmetic. `read_dir` yields entries in
    /// whatever order the filesystem stores them — insertion order on APFS,
    /// hash order on ext4 — so without it every consumer of package enumeration
    /// inherits that non-determinism.
    ///
    /// It matters most to `selfie dotfiles deploy` under `stop_on_error`: which packages
    /// get deployed before the abort would otherwise depend on inode hashing, so
    /// the same package directory failing the same way could leave two machines
    /// in different states. For a tool whose purpose is making machines
    /// converge, that is the wrong property to have. It also makes `spec list`,
    /// `validate --all`, and `installed-by --all` report in a stable order, and makes
    /// the "multiple files match this name" error name them predictably.
    fn list_yaml_files(&self, dir: &Path) -> Result<Vec<PathBuf>, PackageListError> {
        let entries = list_spec_directory(&self.fs, dir)?;

        // The same question `filter_matching_packages` and the sync guard ask,
        // so enumeration cannot admit a file name resolution rejects or skip
        // one it accepts.
        let mut yaml_files: Vec<PathBuf> = entries
            .into_iter()
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .and_then(crate::package::spec_name_from_file_name)
                    .is_some()
            })
            .collect();

        // By path rather than by package name: names come from parsing, which
        // has not happened yet and which fails for exactly the files whose
        // ordering matters least. Filename and name agree by convention, and
        // validation warns when they do not.
        yaml_files.sort();

        Ok(yaml_files)
    }

    /// Filter a list of paths to those named `{name}.yml` or `{name}.yaml`,
    /// ignoring case in both the stem and the extension.
    fn filter_matching_packages(name: &str, entries: &[PathBuf]) -> Vec<PathBuf> {
        // Case-insensitive because specs sync across machines. A directory
        // holding both `Neovim.yml` and `neovim.yml` is legal on a
        // case-sensitive file system and collapses to a single file when
        // checked out on a case-insensitive one, discarding a spec with no
        // diagnostic. Folding the two to one name turns that into an ambiguity
        // the caller is told to resolve.
        //
        // What counts as a match is `spec_name_from_file_name`, shared with the
        // sync guard so the two cannot disagree about which files are one
        // package.
        let wanted = name.to_lowercase();
        let mut matches: Vec<PathBuf> = entries
            .iter()
            .filter(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .and_then(crate::package::spec_name_from_file_name)
                    .is_some_and(|spec_name| spec_name == wanted)
            })
            .cloned()
            .collect();

        // Sorted because more than one match is rendered into the ambiguity
        // error, and `list_directory` yields file system order -- insertion
        // order on APFS, hash order on ext4. Unsorted, the same broken
        // directory names its files in a different order on each machine and
        // sometimes between runs on one.
        matches.sort();
        matches
    }

    // Returns the one file `name` names, or why there is not exactly one: nothing answers
    // to it, or several files do.
    fn resolve(&self, name: &str) -> Result<PathBuf, PackageRepoError> {
        let search_patterns = vec![format!("{}.yml", name), format!("{}.yaml", name)];

        let entries = list_spec_directory(&self.fs, &self.package_dir)?;
        let files_examined = entries.len();
        let mut package_files = Self::filter_matching_packages(name, &entries);

        if package_files.is_empty() {
            return Err(PackageError::PackageNotFound {
                name: name.to_string(),
                packages_path: self.package_dir.clone(),
                files_examined,
                search_patterns,
                declared_by: Vec::new(),
            }
            .into());
        }

        if package_files.len() > 1 {
            return Err(PackageError::MultiplePackagesFound {
                name: name.to_string(),
                packages_path: self.package_dir.clone(),
                conflicting_paths: package_files,
                files_examined,
                search_patterns,
            }
            .into());
        }

        Ok(package_files.swap_remove(0))
    }

    // Whether the spec just written at `path` shares its name with another file.
    //
    // A file with the other extension or another case can appear after the caller's
    // name check, and the write refuses only its own path. Nothing is removed. The
    // other file may be a second create that would remove its own in turn, and a
    // spec already on disk may be edited or referred to. A listing that fails cannot
    // show a second file.
    fn created_at(&self, path: &Path) -> Created {
        let Some(Err(PackageRepoError::PackageError(error))) =
            crate::package::spec_name_of(path).map(|name| self.resolve(&name))
        else {
            return Created::Alone;
        };
        match *error {
            PackageError::MultiplePackagesFound {
                name,
                packages_path,
                conflicting_paths,
                ..
            } => Created::NameShared(SharedName {
                name,
                written: path.to_path_buf(),
                directory: packages_path,
                conflicting_paths,
            }),
            _ => Created::Alone,
        }
    }

    // Load a Package from a file using the FileSystem trait
    fn load_package_from_file(&self, path: &Path) -> Result<Package, PackageParseError> {
        // Before the read, so a file no command could name is refused whatever
        // it holds. The stem as spelled, not folded: folding can turn a letter
        // into a letter plus a combining mark, which the rule refuses.
        if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
            && !crate::package::is_valid_spec_name(stem)
        {
            return Err(PackageParseError::new(
                path,
                PackageParseKind::InvalidName {
                    name: stem.to_string(),
                },
            ));
        }

        let content = read_spec_file(&self.fs, path)?;

        let mut package: Package = crate::yaml::parse(&content).map_err(|source| {
            PackageParseError::new(path, PackageParseKind::Yaml { cause: source })
        })?;
        package.set_source(path.to_path_buf(), content, self.origin);

        Ok(package)
    }

    // The one body behind `save_package` and `create_package`, so the rewrite
    // guards and the symlink rewording cover both.
    fn write_package(
        &self,
        package: &Package,
        path: &Path,
        over: Over<'_>,
    ) -> Result<Placed, PackageRepoError> {
        // A write serializes the file from the struct, dropping every key it does not
        // model. In a dotfile entry that key is what refuses the entry, so writing
        // would launder a refused entry into a deployable one: `var:` for `vars:`
        // vanishes and the next deploy writes the unrendered template over the
        // target. The guard sits here because this is where the key is destroyed,
        // so a new caller cannot forget it (selfie-6lz4).
        //
        // `unknown_entry_keys` walks every scope, so these paths are the ones
        // `selfie spec validate` reports for the same file.
        let unknown = package.unknown_entry_keys();
        let mut levels = Vec::new();
        if !unknown.is_empty() {
            // Each path names its entry, then `.` and the key. Stripped by the key
            // itself, since a key may hold a `.` of its own.
            let entries: std::collections::BTreeSet<&str> = unknown
                .iter()
                .map(|key| {
                    let suffix = format!(".{}", key.unknown.key);
                    key.field.strip_suffix(&suffix).unwrap_or(&key.field)
                })
                .collect();
            levels.push(UntrustedLevel::DotfileFields {
                entries: entries.len(),
                fields: unknown.iter().map(|key| key.field.clone()).collect(),
            });
        }

        // A `mode` that is not a mode has no value to write back.
        let modes: Vec<String> = package
            .scoped_entries()
            .filter(|scoped| scoped.entry.invalid_mode().is_some())
            .map(|scoped| format!("{}.mode", scoped.field()))
            .collect();
        if !modes.is_empty() {
            levels.push(UntrustedLevel::DotfileModes(modes));
        }

        // The same refusal above the entries. `_dotfiles:` takes every entry under
        // it, `surces:` takes the user's command text, and a top level selfie could
        // not read back may hide either (selfie-ebvx).
        //
        // Asked of `untrusted_keys_refusal`, so a writer and deploy cannot reach
        // different conclusions about one key, and every level is reported in one
        // error in the order it gives. Field names rather than the rendered
        // sentence, because this error names the file and the caller needs the
        // keys.
        if let Some(refusal) = package.untrusted_keys_refusal() {
            levels.extend(refusal.reasons().iter().filter_map(UntrustedLevel::of));
        }
        if let Some(levels) = UntrustedLevels::new(levels) {
            return Err(PackageRepoError::UntrustedKeys {
                path: path.to_path_buf(),
                levels,
            });
        }

        // Serialize the package to YAML
        let yaml_content =
            crate::yaml::serialize(package).map_err(PackageRepoError::Unserializable)?;

        // This comes after every refusal that needs no look at the file, so those
        // keep their order and kind. A rewrite asks the writer to replace only the
        // text that was loaded. Content is the test because a modification time
        // can stay the same across an edit, and an editor's save by rename changes
        // the inode of a file whose bytes it left alone.
        let if_present = match over {
            Over::Nothing => IfPresent::Keep,
            Over::Loaded(loaded) => IfPresent::ReplaceIfHolding(Arc::from(loaded.as_bytes())),
            // A package that did not come from `path` has no loaded text to
            // compare, and writing it there anyway is the blind replace the
            // comparison exists to prevent.
            Over::NotLoaded => {
                return Err(PackageRepoError::NotLoaded {
                    path: path.to_path_buf(),
                });
            }
        };

        // Write the YAML content to the specified path.
        //
        // `write_file_no_follow` rather than a plain write: a symlink at `path`
        // would otherwise be followed and the package YAML written wherever it
        // points. A link planted after the callers' checks would otherwise be
        // followed and the file created at the planter's chosen path
        // (selfie-yw7i).
        //
        // The direction is inward, so the refusal is re-worded rather than
        // rendered as-is. See `PackageRepoError::UnwritablePath`.
        self.fs
            .write_file_no_follow(&repository_path(path), yaml_content.as_bytes(), if_present)
            .map_err(|e| match &e {
                FileSystemError::SymlinkedTarget { points_to, .. } => {
                    PackageRepoError::UnwritablePath {
                        path: path.to_path_buf(),
                        reason: UnwritableReason::Symlink(SymlinkReason {
                            to: points_to.clone(),
                        }),
                    }
                }
                FileSystemError::IrregularTarget { kind, .. } => PackageRepoError::UnwritablePath {
                    path: path.to_path_buf(),
                    reason: UnwritableReason::Irregular(*kind),
                },
                // Not a refusal -- a permission problem, a full disk. The
                // filesystem's own message already names the path and the
                // failure, so it is passed through rather than reworded.
                _ => PackageRepoError::FileSystemError(e),
            })
    }
}

/// The text of the package file at `path`.
///
/// # Errors
///
/// [`PackageParseError`] when the file cannot be read, or is not a regular file.
// The only read of a package file in the crate, and the only place the
// irregular-file guard has to sit. Reading a fifo blocks until a writer arrives, so
// one `mkfifo ghost.yml` in the package directory wedges every command that
// enumerates specs. `command_timeout` does not bound it; that governs provider
// commands, not filesystem calls (selfie-h2kr). Any other way to load a spec, such
// as sync's, goes through this, so the guard is not something a caller can forget.
pub(crate) fn read_spec_file<F: FileSystem + ?Sized>(
    fs: &F,
    path: &Path,
) -> Result<String, PackageParseError> {
    if let Some(refusal) = fs.irregular_target_refusal(&repository_path(path)) {
        return Err(spec_read_failure(path, refusal));
    }

    fs.read_file(path).map_err(|e| spec_read_failure(path, e))
}

// Everything that stops a spec file reaching the parser, whether selfie declined
// the read or the read itself failed. The third wording frame on the shared
// classifier, after `IrregularTarget`'s own `Display` and
// `repository_read_refusal`: each refusal variant says selfie will not *write*
// through a *target*, false twice over on a read, so the refusals are re-worded
// rather than carried through. An `IoError` has no such wording to correct and is
// carried as it stands.
//
// Exhaustive, so a sixth variant is worded for a read here rather than inheriting
// a sentence meant for elsewhere.
fn spec_read_failure(path: &Path, failure: FileSystemError) -> PackageParseError {
    let kind = match failure {
        FileSystemError::IoError(cause) => PackageParseKind::Io { cause },
        FileSystemError::BelowNonDirectory {
            path,
            parent,
            cause,
        } => PackageParseKind::Io {
            cause: IoFailure::at(
                crate::fs::filesystem::below_non_directory_blames(&path, parent.as_deref()),
                cause,
            ),
        },
        FileSystemError::DirectoryTarget { path, cause } => PackageParseKind::Io {
            cause: IoFailure::at(&path, cause),
        },
        FileSystemError::IrregularTarget { kind, .. } => PackageParseKind::IrregularFile { kind },
        FileSystemError::SymlinkedTarget { points_to, .. } => {
            PackageParseKind::Refused(RefusedSpecFile::Symlink(SymlinkReason { to: points_to }))
        }
        // Not reachable from either call site -- neither expands a `~` -- and
        // worded so that if one ever does, it does not claim a refusal.
        FileSystemError::HomeDirNotFound | FileSystemError::NotAbsolute { .. } => {
            PackageParseKind::Unreadable(UnreadableSpecFile::HomeDirectory)
        }
        // Not reachable either: only the question about creating a file asks it.
        // The directory and the cause are kept, so the directory it names is not lost.
        FileSystemError::CannotCreateIn { path, cause } => {
            PackageParseKind::Unreadable(UnreadableSpecFile::CannotCreateIn {
                directory: path,
                cause,
            })
        }
        // Not reachable either: reading a spec asks git nothing.
        FileSystemError::Git { path, error } => {
            PackageParseKind::Unreadable(UnreadableSpecFile::Git { path, error })
        }
    };

    PackageParseError::new(path, kind)
}

impl<F: FileSystem> PackageRepository for YamlPackageRepository<F> {
    fn directory_identity(&self) -> Option<crate::fs::FileIdentity> {
        self.fs.identity(&self.package_dir).ok()
    }

    fn locate_in_repository(
        &self,
        directories: &crate::fs::RepositoryDirectories,
        target: &crate::fs::TargetPath,
    ) -> crate::fs::RepositoryPlace {
        directories.locate(&self.fs, target)
    }

    fn home_directory(&self) -> Result<PathBuf, FileSystemError> {
        crate::fs::target::HomeDir::home(&self.fs)
    }

    fn new_files_are_owner_only(&self) -> bool {
        new_files_are_owner_only(&self.fs)
    }

    fn referenced_mode(&self, package_path: &Path, relative_path: &str) -> Option<FileMode> {
        let base_dir = package_path.parent().unwrap_or_else(|| Path::new("."));
        let resolved = base_dir.join(relative_path);
        crate::paths::is_within(&resolved, base_dir)
            .then(|| repository_file_mode(&self.fs, &resolved))
            .flatten()
    }

    fn read_referenced_file(
        &self,
        package_path: &Path,
        relative_path: &str,
    ) -> Result<String, ReferencedFileError> {
        let base_dir = package_path.parent().unwrap_or_else(|| Path::new("."));
        let resolved = base_dir.join(relative_path);

        // A package names its referenced files with paths relative to its own
        // directory, and nothing stops one naming `../../../etc/passwd`. Reading
        // it would let validation report the contents of an arbitrary file.
        //
        // Lexical, so it rules out a written traversal and not a symlink planted
        // inside the package directory — see `crate::paths::is_within`.
        if !crate::paths::is_within(&resolved, base_dir) {
            return Err(ReferencedFileError::OutsidePackage {
                relative_path: relative_path.into(),
            });
        }

        // `spec validate` reads templates through here, and reading a fifo blocks
        // until a writer arrives — so a fifo template wedged `selfie spec validate`
        // with no timeout, the same hang deploy and drift have. Same guard, same
        // position: after containment, immediately before the read.
        if let Some(refusal) = self
            .fs
            .irregular_target_refusal(&repository_path(&resolved))
        {
            return Err(ReferencedFileError::Irregular(refusal));
        }

        self.fs
            .read_file(&resolved)
            .map_err(ReferencedFileError::Unreadable)
    }

    // A path can be taken by something that answers to no package name at all:
    // a directory, a `.txt` file, or a spec the name folding does not reach.
    // Only the file system knows, so ask it rather than compare names.
    // `path_exists` follows links, so a dangling one is asked about separately.
    fn path_is_occupied(&self, path: &Path) -> bool {
        self.fs.path_exists(path) || self.fs.symlink_refusal(&repository_path(path)).is_some()
    }

    fn get_package(&self, name: &str) -> Result<GetPackage, PackageRepoError> {
        let package_file = self.resolve(name)?;
        let package = self
            .load_package_from_file(&package_file)
            .map_err(|source| {
                PackageError::unloadable(name, &self.package_dir, &package_file, source)
            })?;

        Ok(GetPackage::from_existing(package, package_file))
    }

    fn list_packages(&self) -> Result<ListPackagesOutput, PackageListError> {
        let yaml_files = self.list_yaml_files(&self.package_dir)?;

        // Parse each file into a Package
        let mut packages: Vec<Result<Package, PackageParseError>> = Vec::new();

        for path in yaml_files {
            packages.push(self.load_package_from_file(&path));
        }

        Ok(ListPackagesOutput(packages))
    }

    fn find_package_files(&self, name: &str) -> Result<Vec<PathBuf>, PackageListError> {
        let entries = list_spec_directory(&self.fs, &self.package_dir)?;
        Ok(Self::filter_matching_packages(name, &entries))
    }

    fn save_package(&self, package: &Package, path: &Path) -> Result<(), PackageRepoError> {
        let over = match package.raw_yaml() {
            Some(loaded) if package.path() == path => Over::Loaded(loaded),
            _ => Over::NotLoaded,
        };
        match self.write_package(package, path, over)? {
            Placed::Written => Ok(()),
            Placed::Kept => Err(PackageRepoError::ChangedSinceLoad {
                path: path.to_path_buf(),
                refused: RefusedChange::Write,
            }),
        }
    }

    // `IfPresent::Keep` is the whole mechanism: the rename into place refuses an
    // existing name, within that variant's guarantee per volume.
    fn create_package(&self, package: &Package, path: &Path) -> Result<Created, PackageRepoError> {
        match self.write_package(package, path, Over::Nothing)? {
            Placed::Written => Ok(self.created_at(path)),
            Placed::Kept => Err(PackageRepoError::Occupied {
                path: path.to_path_buf(),
            }),
        }
    }

    fn remove_package(&self, package: &Package) -> Result<(), PackageRepoError> {
        let path = package.path();
        // Only a spec this repository loaded from its own directory is removed: the loaded
        // text is what the removal is checked against, and a spec from another
        // directory, handed in through the public trait, is another repository's.
        let loaded = package.raw_yaml().filter(|_| {
            package.origin() == self.origin && path.parent() == Some(self.package_dir.as_path())
        });
        let (Some(loaded), Some(name)) = (loaded, package.spec_name()) else {
            return Err(PackageRepoError::NotLoaded {
                path: path.to_path_buf(),
            });
        };
        // Removing this file must remove the package. A second file answering to
        // the name refuses as the lookup's own ambiguity, and another file now
        // answering to it alone refuses naming that file. The same file under
        // another spelling, as a case-insensitive volume allows, is the same file
        // by identity. A name that answers to nothing is left to the comparison
        // below, which finds the file gone.
        match self.resolve(&name) {
            Ok(answering)
                if answering != *path && !crate::fs::same_file(&self.fs, &answering, path) =>
            {
                return Err(PackageRepoError::AnotherFileAnswers {
                    path: path.to_path_buf(),
                    answering,
                });
            }
            Err(err) if !err.means_no_such_package() => return Err(err),
            Ok(_) | Err(_) => {}
        }
        match self
            .fs
            .remove_file_if_holding(&repository_path(path), loaded.as_bytes())?
        {
            Removal::Removed => Ok(()),
            Removal::Kept => Err(PackageRepoError::ChangedSinceLoad {
                path: path.to_path_buf(),
                refused: RefusedChange::Removal,
            }),
        }
    }

    fn find_dependent_packages(
        &self,
        target_package: &str,
    ) -> Result<(Vec<Package>, Vec<PackageParseError>), PackageRepoError> {
        let mut dependents = Vec::new();

        // Get all packages and check their dependencies
        let package_list = self.list_packages()?;

        // A spec that did not load may well name the target. Carrying the
        // failures out lets the caller say so rather than count them as absent.
        let mut unreadable: Vec<PackageParseError> =
            package_list.invalid_packages().cloned().collect();

        let target = target_package.to_lowercase();
        let ambiguous = package_list.names().ambiguous;
        for package in package_list.valid_packages() {
            let spec_name = package.spec_name();
            // The target itself is skipped by its spec name, as lookup resolves
            // it, with case folded; its `name:` field may say something else.
            if spec_name.as_deref() == Some(target.as_str()) {
                continue;
            }

            // A file of a name several files claim is used by no command, but
            // becomes the package once the others are removed. A spec whose
            // mapping a shadowing key may hide can name the target where this loop
            // cannot see it. Either is reported with the specs that did not load,
            // once, and still checked below: reporting a dependency the file may
            // not really have is the safe direction. The shadowing rule is asked
            // of every environment, since the loop reads every one.
            // The refusal owns what it names, so the name and the files are copied
            // out of the listing, which other files of the same name share.
            let reason = match spec_name
                .as_ref()
                .and_then(|name| ambiguous.get_key_value(name))
            {
                Some((name, files)) => Some(RefusedSpecFile::AmbiguousName {
                    name: name.clone(),
                    paths: files.clone(),
                }),
                None => package
                    .untrusted_keys_refusal()
                    .map(|reason| RefusedSpecFile::UntrustedKeys(reason.parts().into())),
            };
            if let Some(reason) = reason {
                unreadable.push(PackageParseError::new(
                    package.path().clone(),
                    PackageParseKind::Refused(reason),
                ));
            }

            // Check all environments for dependencies
            if package.environments().values().any(|env_config| {
                env_config
                    .dependencies()
                    .iter()
                    .any(|dependency| dependency.to_lowercase() == target)
            }) {
                dependents.push(package.clone());
            }
        }

        Ok((dependents, unreadable))
    }
}

#[cfg(test)]
mod tests {

    // Package identity ignores case. These pin the matcher directly, because
    // the callers turn two matches into MultiplePackagesFound and one into a
    // load, so a matcher regression surfaces as a confusing error rather than
    // as a wrong match.
    mod case_insensitive_names {
        use super::super::YamlPackageRepository;
        use std::path::PathBuf;

        // More than one match is rendered into the ambiguity error, and
        // `list_directory` yields file system order -- insertion order on
        // APFS, hash order on ext4. Unsorted, the same broken directory names
        // its files differently on each machine, and the user comparing two
        // machines' output cannot tell that from a real difference.
        #[test]
        fn matches_come_back_sorted_whatever_order_the_directory_gave() {
            assert_eq!(
                matches("neovim", &["neovim.yml", "Neovim.yml", "neovim.yaml"]),
                vec!["Neovim.yml", "neovim.yaml", "neovim.yml"]
            );
            // The same set, handed over in a different order.
            assert_eq!(
                matches("neovim", &["neovim.yaml", "neovim.yml", "Neovim.yml"]),
                vec!["Neovim.yml", "neovim.yaml", "neovim.yml"]
            );
        }

        fn matches(name: &str, files: &[&str]) -> Vec<String> {
            let entries: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
            YamlPackageRepository::<crate::fs::MockFileSystem>::filter_matching_packages(
                name, &entries,
            )
            .iter()
            .map(|p| p.display().to_string())
            .collect()
        }

        // The whole point: a differently-capitalized file answers to the name,
        // so it can be read and reported instead of looking absent.
        #[test]
        fn a_name_matches_a_file_stored_under_another_case() {
            assert_eq!(matches("neovim", &["Neovim.yml"]), vec!["Neovim.yml"]);
            assert_eq!(matches("Neovim", &["neovim.yml"]), vec!["neovim.yml"]);
        }

        // Two files folding to one name is the ambiguity the caller reports.
        #[test]
        fn both_capitalizations_match_and_leave_the_caller_to_report_ambiguity() {
            assert_eq!(
                matches("neovim", &["Neovim.yml", "neovim.yml"]).len(),
                2,
                "both must match, or the collision is invisible"
            );
        }

        #[test]
        fn the_extension_folds_too() {
            assert_eq!(matches("neovim", &["neovim.YML"]), vec!["neovim.YML"]);
            assert_eq!(matches("neovim", &["neovim.YAML"]), vec!["neovim.YAML"]);
        }

        // Names allow any Unicode alphanumeric, so folding cannot be ASCII-only.
        #[test]
        fn folding_is_not_ascii_only() {
            assert_eq!(
                matches("\u{fc}nicode", &["\u{dc}nicode.yml"]),
                vec!["\u{dc}nicode.yml"]
            );
        }

        // Folding case must not widen matching in any other direction.
        #[test]
        fn unrelated_names_and_extensions_still_do_not_match() {
            assert!(matches("neovim", &["neovim-extra.yml"]).is_empty());
            assert!(matches("neovim", &["vim.yml"]).is_empty());
            assert!(matches("neovim", &["neovim.txt"]).is_empty());
            assert!(matches("neovim", &["neovim"]).is_empty());
        }
    }
    use mockall::*;

    use super::*;
    use crate::fs::filesystem::MockFileSystem;
    use crate::fs::real::RealFileSystem;
    use crate::package::Environments;
    use crate::package::port::PackageRepoError;
    use tempfile::TempDir;

    // The levels an `UntrustedKeys` refusal names, in order; empty for any other
    // error.
    fn levels(err: &PackageRepoError) -> &[UntrustedLevel] {
        match err {
            PackageRepoError::UntrustedKeys { levels, .. } => levels.levels(),
            _ => &[],
        }
    }

    #[test]
    fn test_get_package_success() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        fs.mock_no_irregular_files();
        let package_dir = PathBuf::from("/test/packages");

        // Mock path_exists for directory
        fs.expect_path_exists()
            .with(predicate::eq(package_dir.clone()))
            .returning(|_| true);

        // Mock list_directory to return the package file
        let package_path = package_dir.join("ripgrep.yaml");
        let package_path_for_list = package_path.clone();
        fs.expect_list_directory()
            .with(predicate::eq(package_dir.clone()))
            .returning(move |_| Ok(vec![package_path_for_list.clone()]));

        let yaml = r"
            name: ripgrep

            environments:
              mac:
                install: brew install ripgrep
        ";

        fs.mock_read_file(package_path, yaml);

        let repo =
            YamlPackageRepository::new(fs, package_dir.clone(), SpecOrigin::PackageDirectory);
        let package = repo.get_package("ripgrep").unwrap();

        assert_eq!(package.package.name(), "ripgrep");
        assert_eq!(package.package.environments().len(), 1);
    }

    // The lookup's not-found failure for `requested`, with its hint, over a
    // `packages` directory holding each of `specs` as (file stem, `name:` value).
    fn lookup_failure_for(specs: &[(&str, &str)], requested: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let packages = dir.path().join("packages");
        std::fs::create_dir(&packages).unwrap();
        for (stem, declared) in specs {
            std::fs::write(
                packages.join(format!("{stem}.yml")),
                format!("name: {declared}\nenvironments:\n  test:\n    install: \"true\"\n"),
            )
            .unwrap();
        }
        let repo = YamlPackageRepository::new(
            RealFileSystem,
            packages.clone(),
            SpecOrigin::PackageDirectory,
        );
        let error =
            crate::package::port::with_name_hint(&repo, repo.get_package(requested).unwrap_err());
        let message = error.to_string();
        message[message.find("Package `").unwrap()..]
            .replace(&packages.display().to_string(), "DIR")
    }

    // The named lookup behind every other command carries the same hint.
    #[test]
    fn a_lookup_by_a_name_field_suggests_the_file_name() {
        assert_eq!(
            lookup_failure_for(&[("nvim", "NeoVim")], "neovim"),
            "Package `neovim` not found in path DIR. packages/nvim.yml declares `name: \
             NeoVim`; a package is named by its file, so use 'nvim'"
        );
    }

    // With no `name:` field answering, the sentence carries no hint.
    #[test]
    fn a_lookup_by_an_unknown_name_has_no_hint() {
        assert_eq!(
            lookup_failure_for(&[("nvim", "nvim")], "neovim"),
            "Package `neovim` not found in path DIR"
        );
    }

    // Two specs declaring the name are both named, and each name to use once.
    #[test]
    fn two_specs_declaring_a_name_are_joined() {
        assert_eq!(
            lookup_failure_for(&[("nvim", "neovim"), ("vi", "NeoVim")], "neovim"),
            "Package `neovim` not found in path DIR. packages/nvim.yml declares `name: \
             neovim` and packages/vi.yml declares `name: NeoVim`; a package is named by its \
             file, so use 'nvim' or 'vi'"
        );
    }

    // A `name:` holding an escape and a newline is carried as the file writes it,
    // as a name part, so each adapter escapes it as it escapes a name: the CLI
    // shows both as escapes, and the file's text cannot drive the terminal.
    #[test]
    fn a_control_character_in_a_name_field_is_carried_as_written() {
        let message =
            lookup_failure_for(&[("nvim", "\"neo\\u001b[2J\\nvim\"")], "neo\u{1b}[2J\nvim");
        assert!(
            message.contains("declares `name: neo\u{1b}[2J\nvim`"),
            "{message:?}"
        );
    }

    #[test]
    fn test_get_package_not_found() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        // Mock filesystem to simulate package not found
        let package_dir = PathBuf::from("/test/packages");

        // Mock path_exists for directory
        fs.expect_path_exists()
            .with(predicate::eq(package_dir.clone()))
            .returning(|_| true);

        fs.expect_list_directory()
            .with(predicate::eq(package_dir.clone()))
            .returning(|_| Ok(vec![PathBuf::from("/test/packages/other.yaml")]));

        let repo =
            YamlPackageRepository::new(fs, package_dir.clone(), SpecOrigin::PackageDirectory);
        let result = repo.get_package("nonexistent");

        assert!(matches!(
            result,
            Err(PackageRepoError::PackageError(ref box_error))
            if matches!(**box_error, PackageError::PackageNotFound { .. })
        ));
    }

    #[test]
    fn test_get_package_directory_not_found() {
        let mut fs = MockFileSystem::default();
        let package_dir = PathBuf::from("/test/nonexistent");

        fs.mock_directory_state(DirectoryState::Absent(crate::fs::AbsentReason::Empty));

        let repo =
            YamlPackageRepository::new(fs, package_dir.clone(), SpecOrigin::PackageDirectory);
        let result = repo.get_package("ripgrep");

        assert!(
            matches!(&result, Err(PackageRepoError::PackageListError(listing)) if listing.is_absent()),
            "expected an absent package directory, got {result:?}"
        );
    }

    #[test]
    fn test_get_package_multiple_found() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");

        // Create multiple mock package files with the same name
        let yaml_path = package_dir.join("ripgrep.yaml");
        let yml_path = package_dir.join("ripgrep.yml");

        // Mock path_exists for directory
        fs.expect_path_exists()
            .with(predicate::eq(package_dir.clone()))
            .returning(|_| true);

        // Mock list_directory to return both files
        let long_path_for_list = yaml_path.clone();
        let short_path_for_list = yml_path.clone();
        fs.expect_list_directory()
            .with(predicate::eq(package_dir.clone()))
            .returning(move |_| {
                Ok(vec![
                    long_path_for_list.clone(),
                    short_path_for_list.clone(),
                ])
            });

        let repo =
            YamlPackageRepository::new(fs, package_dir.clone(), SpecOrigin::PackageDirectory);
        let result = repo.get_package("ripgrep");

        assert!(matches!(
            result,
            Err(PackageRepoError::PackageError(ref box_error))
            if matches!(**box_error, PackageError::MultiplePackagesFound { .. })
        ));
    }

    #[test]
    fn test_find_package_files() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");

        let yaml_path = package_dir.join("ripgrep.yaml");
        let yml_path = package_dir.join("other.yml");

        // Mock path_exists for directory check only
        fs.expect_path_exists()
            .with(predicate::eq(package_dir.clone()))
            .returning(|_| true);

        // Mock list_directory to return all files in the package dir
        let yaml_clone = yaml_path.clone();
        let yml_clone = yml_path.clone();
        fs.expect_list_directory()
            .with(predicate::eq(package_dir.clone()))
            .returning(move |_| Ok(vec![yaml_clone.clone(), yml_clone.clone()]));

        let repo =
            YamlPackageRepository::new(fs, package_dir.clone(), SpecOrigin::PackageDirectory);

        // Should find ripgrep.yaml
        let files = repo.find_package_files("ripgrep").unwrap();
        assert_eq!(files.len(), 1, "{:#?}", files);
        assert_eq!(files[0], yaml_path);

        // Should find other.yml
        let files = repo.find_package_files("other").unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0], yml_path);

        // Should not find nonexistent
        let files = repo.find_package_files("nonexistent").unwrap();
        assert_eq!(files.len(), 0);
    }

    #[test]
    fn test_list_packages() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        fs.mock_no_irregular_files();
        let package_dir = PathBuf::from("/test/packages");

        fs.expect_path_exists()
            .with(predicate::eq(package_dir.clone()))
            .returning(|_| true);

        // Add valid package files
        let package1 = r"
            name: ripgrep

            environments:
              test-env:
                install: brew install ripgrep
        ";

        let package2 = r"
            name: fzf

            environments:
              other-env:
                install: brew install fzf
        ";

        fs.mock_list_directory(
            package_dir.clone(),
            &[
                package_dir.join("ripgrep.yaml"),
                package_dir.join("fzf.yml"),
                package_dir.join("invalid.yaml"),
            ],
        );

        fs.mock_read_file(package_dir.join("ripgrep.yaml"), package1);
        fs.mock_read_file(package_dir.join("fzf.yml"), package2);
        fs.mock_read_file(package_dir.join("invalid.yaml"), "not valid yaml: :");

        let repo =
            YamlPackageRepository::new(fs, package_dir.clone(), SpecOrigin::PackageDirectory);
        let package_output = repo.list_packages().unwrap();

        // Should find both valid packages
        assert_eq!(
            package_output.valid_packages().collect::<Vec<_>>().len(),
            2,
            "{:#?}",
            package_output
        );
        assert_eq!(
            package_output.invalid_packages().collect::<Vec<_>>().len(),
            1,
            "{:#?}",
            package_output
        );
        assert_eq!(package_output.len(), 3, "{:#?}", package_output);

        // Check package details
        let ripgrep = package_output.get("ripgrep").unwrap();
        let fzf = package_output.get("fzf").unwrap();

        assert!(ripgrep.environments().contains_key("test-env"));

        assert!(fzf.environments().contains_key("other-env"));
    }

    // Listed out of order, with a mixed-case extension, two files for one
    // package, entries that name no package, and stems no command accepts.
    #[test]
    fn package_names_are_folded_sorted_unique_and_valid() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let dir = PathBuf::from("/test/dir");
        let cloned = dir.clone();
        fs.expect_list_directory()
            .with(predicate::eq(dir.clone()))
            .returning(move |_| {
                Ok(vec![
                    cloned.join("zzz.yml"),
                    cloned.join("Neovim.YML"),
                    cloned.join("readme.md"),
                    cloned.join("aaa.yaml"),
                    cloned.join("neovim.yaml"),
                    cloned.join(".yml"),
                    cloned.join("my pkg.yml"),
                    cloned.join("trailing..yml"),
                ])
            });

        assert_eq!(
            Vec::from_iter(super::package_names(&fs, &dir).unwrap()),
            ["aaa", "neovim", "zzz"]
        );
    }

    #[test]
    fn list_yaml_files_returns_them_in_sorted_order() {
        // `read_dir` yields filesystem order — insertion order on APFS, hash
        // order on ext4 — so this is the invariant that stops package
        // enumeration inheriting it. Returned here deliberately unsorted, the
        // way a real filesystem may.
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let dir = PathBuf::from("/test/dir");
        let cloned = dir.clone();

        fs.expect_list_directory()
            .with(predicate::eq(dir.clone()))
            .returning(move |_| {
                Ok(vec![
                    cloned.join("zzz.yml"),
                    cloned.join("mmm.yaml"),
                    cloned.join("aaa.yml"),
                ])
            });

        let repo =
            YamlPackageRepository::new(fs, PathBuf::from("/dummy"), SpecOrigin::PackageDirectory);
        let yaml_files = repo.list_yaml_files(&dir).unwrap();

        assert_eq!(
            yaml_files,
            vec![
                dir.join("aaa.yml"),
                dir.join("mmm.yaml"),
                dir.join("zzz.yml"),
            ],
            "enumeration must not depend on the order the filesystem happens to \
             return entries in"
        );
    }

    #[test]
    fn test_list_yaml_files() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let dir = PathBuf::from("/test/dir");
        let cloned = dir.clone();

        fs.expect_list_directory()
            .with(predicate::eq(dir.clone()))
            .returning(move |_| {
                Ok(vec![
                    cloned.join("file1.yaml"),
                    cloned.join("file2.yml"),
                    cloned.join("file3.txt"),
                    cloned.join("file4.YAML"),
                    cloned.join("file5.YML"),
                ])
            });

        let repo = YamlPackageRepository::new(
            fs,
            Path::new("/dummy").to_path_buf(),
            SpecOrigin::PackageDirectory,
        ); // Path doesn't matter here
        let yaml_files = repo.list_yaml_files(&dir).unwrap();

        // Should find all yaml/yml files regardless of case
        assert_eq!(yaml_files.len(), 4);

        // Check each expected file is found
        assert!(yaml_files.contains(&dir.join("file1.yaml")));
        assert!(yaml_files.contains(&dir.join("file2.yml")));
        assert!(yaml_files.contains(&dir.join("file4.YAML")));
        assert!(yaml_files.contains(&dir.join("file5.YML")));

        // Check that non-yaml file is not included
        assert!(!yaml_files.contains(&dir.join("file3.txt")));
    }

    // Both halves of one listing: the files that parsed, and the file that did
    // not. A listing that reported only the first half could not tell a caller
    // that anything was missing from it.
    #[test]
    fn test_list_packages_reports_both_the_parsed_and_the_unparsable() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        fs.mock_no_irregular_files();
        let package_dir = PathBuf::from("/test/packages");

        fs.expect_path_exists()
            .with(predicate::eq(package_dir.clone()))
            .returning(|_| true);

        // Add valid and invalid package files
        let ripgrep_package = r"
            name: ripgrep

            environments:
              test-env:
                install: brew install ripgrep
        ";

        let fzf_package = r"
            name: fzf

            environments:
              other-env:
                install: brew install fzf
        ";

        fs.mock_list_directory(
            package_dir.clone(),
            &[
                package_dir.join("ripgrep.yaml"),
                package_dir.join("fzf.yml"),
                package_dir.join("invalid.yaml"),
            ],
        );

        fs.mock_read_file(package_dir.join("ripgrep.yaml"), ripgrep_package);
        fs.mock_read_file(package_dir.join("fzf.yml"), fzf_package);
        fs.mock_read_file(package_dir.join("invalid.yaml"), "not valid yaml: :");

        let repo =
            YamlPackageRepository::new(fs, package_dir.clone(), SpecOrigin::PackageDirectory);
        let output = repo.list_packages().unwrap();

        let names: Vec<&str> = output.valid_packages().map(Package::name).collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"ripgrep"));
        assert!(names.contains(&"fzf"));

        let invalid: Vec<_> = output.invalid_packages().collect();
        assert_eq!(invalid.len(), 1, "the unparsable file must be reported");
        assert_eq!(invalid[0].package_path(), package_dir.join("invalid.yaml"));
    }

    // A stem the spec-name rule refuses is reported against its file, and never
    // read: `my tool.yml` has no content mocked, so a read would fail the test for
    // a different reason. The dotted and Homebrew-style names are the controls.
    #[test]
    fn a_spec_file_whose_stem_breaks_the_name_rule_is_refused_unread() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        fs.mock_no_irregular_files();
        let package_dir = PathBuf::from("/test/packages");
        let legal = ["python3.11", "node@20", "g++"];

        let mut listing = vec![package_dir.join("my tool.yml")];
        for name in legal {
            let path = package_dir.join(format!("{name}.yml"));
            fs.mock_read_file(
                path.clone(),
                format!("name: {name}\nenvironments:\n  test-env:\n    install: echo\n"),
            );
            listing.push(path);
        }
        fs.mock_list_directory(package_dir.clone(), &listing);

        let repo =
            YamlPackageRepository::new(fs, package_dir.clone(), SpecOrigin::PackageDirectory);
        let output = repo.list_packages().unwrap();

        let mut names: Vec<&str> = output.valid_packages().map(Package::name).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["g++", "node@20", "python3.11"]);

        let invalid: Vec<_> = output.invalid_packages().collect();
        assert_eq!(invalid.len(), 1, "got: {invalid:?}");
        assert_eq!(invalid[0].package_path(), package_dir.join("my tool.yml"));
        assert_eq!(invalid[0].kind().label(), "invalid_name");
        let message = invalid[0].to_string();
        assert!(message.contains("'my tool'"), "got: {message}");
        assert!(message.contains("'.', '@' and '+'"), "got: {message}");
    }

    #[test]
    fn test_package_parse_error_handling() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        fs.mock_no_irregular_files();
        let package_dir = PathBuf::from("/test/packages");
        let package_path = package_dir.join("invalid.yaml");

        fs.expect_path_exists()
            .with(predicate::eq(package_dir.clone()))
            .returning(|_| true);

        fs.expect_path_exists()
            .with(predicate::eq(package_path.clone()))
            .returning(|_| true);

        fs.expect_path_exists()
            .with(predicate::eq(package_dir.join("invalid.yml")))
            .returning(|_| false);

        // Mock invalid YAML content
        let invalid_yaml = "invalid: yaml: content: [";

        fs.mock_list_directory(package_dir.clone(), std::slice::from_ref(&package_path));
        fs.mock_read_file(package_path.clone(), invalid_yaml);

        let repo =
            YamlPackageRepository::new(fs, package_dir.clone(), SpecOrigin::PackageDirectory);
        let result = repo.get_package("invalid");

        assert!(result.is_err());
        match result.unwrap_err() {
            PackageRepoError::PackageError(box_error) => match *box_error {
                PackageError::ParseError {
                    name,
                    packages_path,
                    cause: source,
                    ..
                } => {
                    assert_eq!(name, "invalid");
                    assert_eq!(packages_path, package_dir);
                    assert!(
                        matches!(source.kind(), PackageParseKind::Yaml { .. }),
                        "expected a YAML parse failure, got: {source:?}"
                    );
                    assert_eq!(source.package_path(), package_path);
                }
                _ => panic!("Expected ParseError"),
            },
            _ => panic!("Expected PackageError"),
        }
    }

    #[test]
    fn test_directory_not_found_error() {
        let mut fs = MockFileSystem::default();
        let nonexistent_dir = PathBuf::from("/nonexistent");

        fs.mock_directory_state(DirectoryState::Absent(crate::fs::AbsentReason::Empty));

        let repo =
            YamlPackageRepository::new(fs, nonexistent_dir.clone(), SpecOrigin::PackageDirectory);
        let result = repo.list_packages();

        assert!(result.is_err());
        let error = result.unwrap_err();
        assert!(error.is_absent(), "expected an absence, got {error:?}");
        assert_eq!(error.path(), nonexistent_dir);
    }

    // A lookup by name lists the same directory as a full listing, so it must
    // classify an unreadable one the same way. As a bare IO error it would tell
    // `spec info` a different story from `spec list` about one directory.
    #[test]
    fn a_named_lookup_classifies_an_unreadable_directory_as_a_listing_does() {
        use std::os::unix::fs::PermissionsExt as _;

        use crate::fs::RealFileSystem;

        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&locked).is_ok() {
            eprintln!("SKIP: this user can list a 0o000 directory");
            return;
        }

        let repo = YamlPackageRepository::new(
            RealFileSystem,
            locked.clone(),
            SpecOrigin::PackageDirectory,
        );
        let result = repo.get_package("vim");
        // Restored before asserting, so a failure leaves a directory TempDir can
        // remove.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        match result {
            Err(PackageRepoError::PackageListError(error)) => {
                assert!(
                    matches!(error.state(), DirectoryState::Unlistable(_)),
                    "got {:?}",
                    error.state()
                );
                assert_eq!(error.path(), locked);
            }
            Err(other) => panic!("expected a listing error, got {other:?}"),
            Ok(_) => panic!("an unreadable directory must not answer a lookup"),
        }
    }

    // An unreadable directory must arrive as `Unlistable`, not as `Directory`.
    //
    // The route was broken: the listing error was rebuilt with `io::Error::other`,
    // which makes every kind `Other`, so `from_listing` recognized nothing, fell
    // through to classifying the path, and answered "a directory" — the state meaning
    // "it lists fine". Every consumer reached the right answer by accident through
    // that arm, and `Unlistable` was unreachable in production while its tests passed.
    // Driven through the repository, because the flattening sat between it and the
    // port and a port-level test cannot see it.
    #[test]
    fn an_unreadable_directory_arrives_as_unlistable_through_the_repository() {
        use std::os::unix::fs::PermissionsExt as _;

        use crate::fs::RealFileSystem;

        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads a 0o000 directory, so the fixture cannot be built for a
        // privileged user and the case is skipped rather than passing vacuously.
        if std::fs::read_dir(&locked).is_ok() {
            eprintln!("SKIP: this user can list a 0o000 directory");
            return;
        }

        let repo = YamlPackageRepository::new(
            RealFileSystem,
            locked.clone(),
            SpecOrigin::PackageDirectory,
        );
        let error = repo.list_packages().unwrap_err();
        let state = error.state().clone();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            matches!(state, DirectoryState::Unlistable(_)),
            "an unreadable directory must be unlistable, got {state:?}"
        );
    }

    // A listing's error is worded with its "IO error: ", and with the path it is
    // about when it names one.
    #[test]
    fn a_failed_listing_is_worded_with_the_path_its_error_names() {
        use crate::fs::IoFailure;

        let listed = |path: Option<&'static str>| {
            let mut fs = MockFileSystem::default();
            fs.mock_directory_state(DirectoryState::Directory);
            fs.expect_list_directory().returning(move |_| {
                let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
                Err(FileSystemError::IoError(match path {
                    Some(path) => IoFailure::at(Path::new(path), denied),
                    None => denied.into(),
                }))
            });
            list_spec_directory(&fs, Path::new("/specs"))
                .unwrap_err()
                .to_string()
        };

        assert_eq!(
            listed(None),
            "/specs could not be listed: IO error: permission denied"
        );
        assert_eq!(
            listed(Some("/elsewhere")),
            "/specs could not be listed: IO error: /elsewhere: permission denied"
        );
    }

    // The reason an absent directory is absent survives the trip out through
    // `PackageListError` and back, which is what lets a caller word a remedy. Before
    // this, every absence arrived as "not found" and a caller could only guess.
    //
    // Driven against the real file system, because the claim is about what two
    // syscalls say for a shape on disk and a mock would restate the expectation.
    #[test]
    fn every_absent_reason_survives_the_listing_error() {
        use crate::fs::{AbsentReason, RealFileSystem};

        let dir = tempfile::tempdir().unwrap();
        let occupied = dir.path().join("a-file");
        std::fs::write(&occupied, "x").unwrap();
        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &dangling).unwrap();

        // Named rather than matched, so a failure says which reason came back.
        fn name(reason: &AbsentReason) -> &'static str {
            match reason {
                AbsentReason::Empty => "empty",
                AbsentReason::Occupied { .. } => "occupied",
                AbsentReason::DanglingSymlink { .. } => "dangling",
                AbsentReason::ParentNotADirectory { .. } => "parent-not-a-directory",
            }
        }

        let cases = [
            (dir.path().join("nothing"), "empty"),
            (occupied.clone(), "occupied"),
            (dangling, "dangling"),
            (
                occupied.join("under").join("deep"),
                "parent-not-a-directory",
            ),
        ];

        for (path, expected) in cases {
            let repo = YamlPackageRepository::new(
                RealFileSystem,
                path.clone(),
                SpecOrigin::PackageDirectory,
            );
            let error = repo.list_packages().unwrap_err();
            match error.state().clone() {
                DirectoryState::Absent(reason) => assert_eq!(
                    name(&reason),
                    expected,
                    "{} came back with the wrong reason",
                    path.display()
                ),
                other => panic!("{} came back as {other:?}", path.display()),
            }
        }
    }

    // A directory selfie cannot read is not an absent one. Calling it "not found"
    // would tell the user to create a directory that is already there, and would
    // let a caller skip a repository that may be hiding specs.
    //
    // The fixture is `Unknown`, which is what the port returns for a path it could not
    // stat: a symlink loop, or a directory behind a parent that denies traversal.
    // `Unlistable` would be a state no real file system hands this call, and a test
    // resting on one proves only that the mock was set up.
    #[test]
    fn a_directory_that_cannot_be_reached_is_an_io_error_not_absent() {
        let mut fs = MockFileSystem::default();
        let unreachable_dir = PathBuf::from("/locked/packages");

        fs.mock_directory_state(DirectoryState::Unknown(Arc::new(std::io::Error::from(
            std::io::ErrorKind::PermissionDenied,
        ))));

        let repo = YamlPackageRepository::new(fs, unreachable_dir, SpecOrigin::PackageDirectory);

        let error = repo.list_packages().unwrap_err();
        assert!(
            !error.is_absent(),
            "a path selfie could not stat is not an absence: {error:?}"
        );
        assert!(
            matches!(error.state(), DirectoryState::Unknown(io) if io.kind() == std::io::ErrorKind::PermissionDenied),
            "the kind must survive: {error:?}"
        );
    }

    #[test]
    fn test_multiple_packages_found_error() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");

        fs.expect_path_exists()
            .with(predicate::eq(package_dir.clone()))
            .returning(|_| true);

        let file1 = package_dir.join("duplicate.yaml");
        let file2 = package_dir.join("duplicate.yml");

        fs.expect_path_exists()
            .with(predicate::eq(file1.clone()))
            .returning(|_| true);
        fs.expect_path_exists()
            .with(predicate::eq(file2.clone()))
            .returning(|_| true);

        // Create multiple files with the same package name
        let package_yaml = r"
            name: duplicate

            environments:
              test-env:
                install: echo test
        ";

        fs.mock_list_directory(package_dir.clone(), &[file1.clone(), file2.clone()]);
        fs.mock_read_file(file1, package_yaml);
        fs.mock_read_file(file2, package_yaml);

        let repo =
            YamlPackageRepository::new(fs, package_dir.clone(), SpecOrigin::PackageDirectory);
        let result = repo.get_package("duplicate");

        assert!(result.is_err());
        match result.unwrap_err() {
            PackageRepoError::PackageError(box_error) => match *box_error {
                PackageError::MultiplePackagesFound {
                    name,
                    packages_path,
                    ..
                } => {
                    assert_eq!(name, "duplicate");
                    assert_eq!(packages_path, package_dir);
                }
                _ => panic!("Expected MultiplePackagesFound error"),
            },
            _ => panic!("Expected PackageError"),
        }
    }

    // `spec validate` reads templates through `read_referenced_file`, and reading
    // a fifo blocks until a writer arrives. Before the guard this wedged the
    // command with no timeout, reproduced as `selfie spec validate` printing
    // "Validating creds..." and never returning.
    //
    // A real filesystem and a real fifo: `MockFileSystem` cannot block, so a
    // mocked fixture would pass against the unguarded code and prove nothing.
    // The deadline is what turns a regression into a failure instead of a wedged
    // suite -- the read blocks on this thread, so no async timeout would fire.
    #[test]
    fn a_fifo_template_is_refused_by_validate() {
        use std::sync::mpsc;

        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().join("packages");
        std::fs::create_dir_all(package_dir.join("creds")).unwrap();
        let template = package_dir.join("creds/credentials.tpl");
        nix::unistd::mkfifo(&template, nix::sys::stat::Mode::S_IRWXU).unwrap();

        let package_path = package_dir.join("creds.yml");
        let repo =
            YamlPackageRepository::new(RealFileSystem, package_dir, SpecOrigin::PackageDirectory);

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(
                repo.read_referenced_file(&package_path, "creds/credentials.tpl")
                    .map_err(|e| e.to_string()),
            );
        });

        let result = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("reading a fifo template must not block");
        let message = result.expect_err("a fifo template must be refused");
        assert_eq!(
            message,
            "IO error: the repository file is a named pipe (fifo) and selfie will not read it. \
             Replace it with a regular file."
        );
    }

    // A template path is the package author's text, so each place the issue names
    // it is a path part, which a terminal shows escaped, and its words are fixed.
    #[test]
    fn a_template_outside_the_package_is_named_as_a_path() {
        let source = "../t\u{200B}pl";
        let repo = YamlPackageRepository::new(
            MockFileSystem::default(),
            PathBuf::from("/packages"),
            SpecOrigin::PackageDirectory,
        );
        let error = repo
            .read_referenced_file(Path::new("/packages/p.yml"), source)
            .expect_err("a template outside the package must be refused");
        let vars = std::collections::BTreeMap::new();
        let reference = crate::package::validate::TemplateReference {
            field: "dotfiles[0]".to_string(),
            source: crate::package::SpelledPath::new(source),
            vars: &vars,
        };

        let issue = crate::package::validate::unreadable_template_issue(&reference, &error);

        assert_eq!(
            issue.message(),
            "Dotfile template '../t\u{200B}pl' cannot be read: IO error: '../t\u{200B}pl' escapes \
             the package directory"
        );
        assert_eq!(
            crate::parts::values_of(&issue.wording().parts().into()),
            [source, source]
        );
    }

    // A spec file the enumeration will read, and one it must refuse. Only
    // `good.yml` gets a `read_file` expectation, so any attempt to read the
    // irregular one fails the test on an unexpected call -- which is the actual
    // invariant, since the read is what blocks. A mock cannot block, so this
    // pins the guard's position and its wording while the real-fifo tests below
    // pin the absence of the hang.
    fn fs_with_one_irregular_spec(
        package_dir: &Path,
        good: &Path,
        irregular: &Path,
        kind: crate::fs::IrregularKind,
    ) -> MockFileSystem {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        fs.mock_path_exists(package_dir, true);
        fs.mock_list_directory(package_dir, &[good, irregular]);
        fs.mock_read_file(
            good,
            "name: good\n\nenvironments:\n  test-env:\n    install: true\n",
        );

        let irregular_owned = irregular.to_path_buf();
        fs.expect_irregular_target_refusal()
            .returning(move |target| {
                (target.path() == irregular_owned).then(|| FileSystemError::IrregularTarget {
                    path: irregular_owned.clone(),
                    kind,
                })
            });
        fs
    }

    #[test]
    fn a_fifo_spec_is_reported_rather_than_read() {
        let package_dir = PathBuf::from("/test/packages");
        let good = package_dir.join("good.yml");
        let ghost = package_dir.join("ghost.yml");
        let fs =
            fs_with_one_irregular_spec(&package_dir, &good, &ghost, crate::fs::IrregularKind::Fifo);

        let output = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory)
            .list_packages()
            .expect("listing must succeed despite the fifo");

        // The control. If the guard refused everything, or the fixture never
        // reached a read, this is what notices.
        let valid: Vec<_> = output.valid_packages().collect();
        assert_eq!(valid.len(), 1);
        assert_eq!(valid[0].name(), "good");
        assert!(valid[0].environments().contains_key("test-env"));

        let invalid: Vec<_> = output.invalid_packages().collect();
        assert_eq!(invalid.len(), 1);
        assert_eq!(invalid[0].package_path(), ghost);

        let message = invalid[0].to_string();
        assert!(message.contains("named pipe (fifo)"), "got: {message}");
        // It was never parsed, so it must not be described as a parse failure --
        // a regression routing the refusal back through `YamlParse` would
        // otherwise satisfy every other assertion here.
        assert!(!message.contains("YAML"), "got: {message}");
        assert!(!message.contains("parsing"), "got: {message}");
    }

    // The single-package path, which wraps the refusal in a `PackageError` of
    // its own. It carries the same two negative assertions as the listing test
    // above, and they are the point: `PackageError::ParseError` renders as
    // "Parse error in package `ghost`", so routing a refused file through it
    // tells the user to go inspect YAML syntax in a file selfie never opened.
    #[test]
    fn get_package_refuses_a_fifo_spec() {
        let package_dir = PathBuf::from("/test/packages");
        let good = package_dir.join("good.yml");
        let ghost = package_dir.join("ghost.yml");
        let fs =
            fs_with_one_irregular_spec(&package_dir, &good, &ghost, crate::fs::IrregularKind::Fifo);

        let error = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory)
            .get_package("ghost")
            .expect_err("a fifo spec must be refused");

        let message = error.to_string();
        assert!(message.contains("named pipe (fifo)"), "got: {message}");
        assert!(message.contains("ghost"), "got: {message}");
        assert!(!message.contains("Parse error"), "got: {message}");
        assert!(!message.contains("YAML"), "got: {message}");
        assert!(!message.contains("parsing"), "got: {message}");
    }

    // The kind is carried through from the classifier rather than hardcoded to
    // the fifo case, which is the only one anyone reproduces.
    #[test]
    fn a_socket_spec_is_refused_too() {
        let package_dir = PathBuf::from("/test/packages");
        let good = package_dir.join("good.yml");
        let sock = package_dir.join("sock.yml");
        let fs = fs_with_one_irregular_spec(
            &package_dir,
            &good,
            &sock,
            crate::fs::IrregularKind::Socket,
        );

        let output = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory)
            .list_packages()
            .expect("listing must succeed despite the socket");

        let invalid: Vec<_> = output.invalid_packages().collect();
        assert_eq!(invalid.len(), 1);
        let message = invalid[0].to_string();
        assert!(message.contains("socket"), "got: {message}");
        assert!(!message.contains("fifo"), "got: {message}");
    }

    // The fail-closed arm. Nothing returns a non-`IrregularTarget` refusal from
    // `irregular_target_refusal` today, so the input is synthetic -- the point is
    // that narrowing the guard to the one variant it expects would let a future
    // variant through and un-guard the read. `ghost.yml` is deliberately made
    // readable and parseable, so a guard that stops matching yields `Ok` and
    // fails this on its own assertion rather than on an unexpected mock call.
    #[test]
    fn a_non_irregular_refusal_still_refuses() {
        let package_dir = PathBuf::from("/test/packages");
        let ghost = package_dir.join("ghost.yml");

        let mut fs = MockFileSystem::default();

        fs.mock_directories_exist();
        fs.mock_path_exists(&package_dir, true);
        fs.mock_list_directory(&package_dir, &[&ghost]);
        fs.mock_read_file(
            &ghost,
            "name: ghost\n\nenvironments:\n  test-env:\n    install: true\n",
        );

        let ghost_owned = ghost.clone();
        fs.expect_irregular_target_refusal().returning(move |_| {
            Some(FileSystemError::SymlinkedTarget {
                path: ghost_owned.clone(),
                points_to: None,
            })
        });

        let output = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory)
            .list_packages()
            .expect("listing must succeed");

        let invalid: Vec<_> = output.invalid_packages().collect();
        assert_eq!(output.valid_packages().count(), 0);
        assert_eq!(invalid.len(), 1);

        // Counts alone would also be satisfied by a regression that reclassified
        // this as an ordinary parse failure, so the wording is asserted too. It
        // must describe declining the file -- every `FileSystemError` refusal is
        // worded for the deploy side and says selfie will not write through a
        // target, which is false twice over here -- and must not name the path, since
        // every caller renders it beside one. Rendering the filesystem error
        // verbatim would print it twice.
        let message = invalid[0].to_string();
        assert!(message.contains("symlink"), "got: {message}");
        assert!(message.contains("will not use"), "got: {message}");
        assert!(!message.contains("write"), "got: {message}");
        assert!(!message.contains("target"), "got: {message}");
        assert_eq!(message.matches("ghost.yml").count(), 0, "got: {message}");
    }

    // The read path against a real file system, holding the producers to the
    // constraint the type cannot carry: nothing may hand `Io` a payload that
    // already names the file. `RealFileSystem::write_file_private` re-tags its io
    // errors with the target, so a read-side re-tag is a plausible edit rather than
    // a hypothetical, and `skipped_spec_warning` would then print the path twice.
    //
    // Invalid UTF-8 rather than a permission bit: `read_to_string` refuses it for
    // every user, so the assertion cannot go vacuous when the suite runs as root.
    #[test]
    fn a_real_unreadable_spec_is_named_once() {
        let temp = TempDir::new().unwrap();
        let package_dir = temp.path().join("packages");
        std::fs::create_dir_all(&package_dir).unwrap();
        let ghost = package_dir.join("ghost.yml");
        std::fs::write(&ghost, [b'n', b'a', b'm', b'e', b':', b' ', 0xff, 0xfe]).unwrap();

        let output = YamlPackageRepository::new(
            crate::fs::real::RealFileSystem,
            package_dir,
            SpecOrigin::PackageDirectory,
        )
        .list_packages()
        .expect("listing must succeed despite the unreadable spec");

        let invalid: Vec<_> = output.invalid_packages().collect();
        assert_eq!(invalid.len(), 1, "the spec must be reported as invalid");

        let message = crate::package::service::skipped_spec_warning(invalid[0]).to_string();
        let path = ghost.display().to_string();
        assert_eq!(
            message.matches(path.as_str()).count(),
            1,
            "the read path re-tagged its error with the file: {message}"
        );
        // Naming the file once is also what an empty reason would do, so the count
        // above needs a reason beside it to be worth anything.
        assert!(
            message.contains("UTF-8"),
            "the warning must say why the file could not be read: {message}"
        );
    }

    // A read that fails is not a parse failure, and `get_package` is where saying
    // so matters: `PackageError::ParseError` renders as "Parse error in package
    // `ghost`", sending the reader to inspect YAML in a file that never opened.
    #[test]
    fn get_package_reports_a_failed_read_as_unreadable() {
        let package_dir = PathBuf::from("/test/packages");
        let ghost = package_dir.join("ghost.yml");

        let mut fs = MockFileSystem::default();

        fs.mock_directories_exist();
        fs.mock_path_exists(&package_dir, true);
        fs.mock_list_directory(&package_dir, &[&ghost]);
        fs.expect_irregular_target_refusal().returning(|_| None);
        fs.expect_read_file().returning(|_| {
            Err(FileSystemError::IoError(
                std::io::Error::other("permission denied").into(),
            ))
        });

        let error = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory)
            .get_package("ghost")
            .expect_err("an unreadable spec must be an error");

        let message = error.to_string();
        assert!(message.contains("permission denied"), "got: {message}");
        assert!(!message.contains("Parse error"), "got: {message}");
        assert!(!message.contains("YAML"), "got: {message}");
    }

    // A refusal the read path cannot produce today, worded so that if one ever
    // arrives it does not claim selfie declined to read a file it never reached.
    #[test]
    fn a_read_that_could_not_be_attempted_does_not_claim_a_refusal() {
        let error = spec_read_failure(
            Path::new("/test/packages/ghost.yml"),
            FileSystemError::HomeDirNotFound,
        );

        let message = error.to_string();
        assert!(message.contains("could not be read"), "got: {message}");
        assert!(!message.contains("will not read"), "got: {message}");
        assert_eq!(message.matches("ghost.yml").count(), 0, "got: {message}");
    }

    // A read failure is an IO error of the package file, labeled `io`, whether
    // or not its error names a path, and a path it names stays in its message.
    #[test]
    fn a_read_failure_is_an_io_error_naming_any_path_it_carries() {
        let spec = Path::new("/test/packages/ghost.yml");
        let error = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);

        let named = spec_read_failure(
            spec,
            FileSystemError::IoError(IoFailure::at(Path::new("/elsewhere/tpl"), error())),
        );
        let bare = spec_read_failure(spec, FileSystemError::IoError(error().into()));
        let directory = spec_read_failure(
            spec,
            FileSystemError::DirectoryTarget {
                path: spec.to_path_buf(),
                cause: error().into(),
            },
        );
        let below = spec_read_failure(
            spec,
            FileSystemError::BelowNonDirectory {
                path: Path::new("/test/file/sub/ghost.yml").to_path_buf(),
                parent: Some(Path::new("/test/file").to_path_buf()),
                cause: error().into(),
            },
        );

        for (failure, text) in [
            (
                &named,
                "I/O error reading the package file: /elsewhere/tpl: permission denied",
            ),
            (
                &bare,
                "I/O error reading the package file: permission denied",
            ),
            (
                &directory,
                "I/O error reading the package file: /test/packages/ghost.yml: permission denied",
            ),
            (
                &below,
                "I/O error reading the package file: /test/file: permission denied",
            ),
        ] {
            assert_eq!(failure.kind().label(), "io");
            assert_eq!(failure.kind().to_string(), text);
            let PackageParseKind::Io { cause } = failure.kind() else {
                panic!("expected an IO error, got {failure:?}");
            };
            assert_eq!(cause.error().kind(), std::io::ErrorKind::PermissionDenied);
        }
    }

    // The two tests below use a real fifo because `MockFileSystem` cannot block:
    // a mocked fixture passes against the unguarded code and proves nothing about
    // the hang. The deadline is what turns a regression into a failure rather
    // than a wedged suite; the read blocks on the spawned thread, so no async
    // timeout would fire.
    fn package_dir_with_a_fifo_spec() -> (TempDir, PathBuf) {
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().join("packages");
        std::fs::create_dir_all(&package_dir).unwrap();
        std::fs::write(
            package_dir.join("good.yml"),
            "name: good\n\nenvironments:\n  test-env:\n    install: true\n",
        )
        .unwrap();
        nix::unistd::mkfifo(
            &package_dir.join("ghost.yml"),
            nix::sys::stat::Mode::S_IRWXU,
        )
        .unwrap();
        (temp_dir, package_dir)
    }

    #[test]
    fn a_fifo_spec_does_not_block_list_packages() {
        use std::sync::mpsc;

        let (_temp_dir, package_dir) = package_dir_with_a_fifo_spec();
        let repo =
            YamlPackageRepository::new(RealFileSystem, package_dir, SpecOrigin::PackageDirectory);

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(repo.list_packages().map(|output| {
                (
                    output.valid_packages().count(),
                    output
                        .invalid_packages()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>(),
                )
            }));
        });

        let (valid, invalid) = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("enumerating a fifo spec must not block")
            .expect("listing must succeed despite the fifo");

        assert_eq!(valid, 1);
        assert_eq!(invalid.len(), 1);
        assert!(invalid[0].contains("named pipe (fifo)"), "got: {invalid:?}");
    }

    #[test]
    fn a_fifo_spec_does_not_block_get_package() {
        use std::sync::mpsc;

        let (_temp_dir, package_dir) = package_dir_with_a_fifo_spec();
        let repo =
            YamlPackageRepository::new(RealFileSystem, package_dir, SpecOrigin::PackageDirectory);

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(repo.get_package("ghost").map_err(|e| e.to_string()));
        });

        let message = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("reading a fifo spec must not block")
            .expect_err("a fifo spec must be refused");

        assert!(message.contains("named pipe (fifo)"), "got: {message}");
    }

    // A spec selfie refuses is reported with the specs that did not load, never
    // counted as not depending. Where its mapping does name the target, it is a
    // dependent as well: over-reporting a dependency is the safe direction. The
    // clean spec is the control. Names differ in case, as lookup ignores it, and
    // the target's own spec is not its dependent however it is spelled.
    #[test]
    fn a_refused_spec_is_reported_rather_than_cleared() {
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().join("packages");
        std::fs::create_dir_all(&package_dir).unwrap();
        let shadow = "_environments:\n  test:\n    install: \"true\"\n";
        std::fs::write(
            package_dir.join("clean.yml"),
            "name: clean\nenvironments:\n  test:\n    install: \"true\"\n    \
             dependencies: [Target-Package]\n",
        )
        .unwrap();
        std::fs::write(
            package_dir.join("a.yml"),
            format!(
                "name: a\nenvironments:\n  test:\n    install: \"true\"\n    \
                 dependencies: [target-package]\n{shadow}"
            ),
        )
        .unwrap();
        std::fs::write(
            package_dir.join("shadowed.yml"),
            format!("name: shadowed\nenvironments:\n  test:\n    install: \"true\"\n{shadow}"),
        )
        .unwrap();
        std::fs::write(
            package_dir.join("target-package.yml"),
            "name: TARGET-package\nenvironments:\n  test:\n    install: \"true\"\n    \
             dependencies: [target-package]\n",
        )
        .unwrap();
        let repo =
            YamlPackageRepository::new(RealFileSystem, package_dir, SpecOrigin::PackageDirectory);

        let (dependents, unreadable) = repo.find_dependent_packages("target-package").unwrap();

        let mut names: Vec<&str> = dependents.iter().map(Package::name).collect();
        names.sort_unstable();
        assert_eq!(names, ["a", "clean"]);
        let mut refused: Vec<String> = unreadable
            .iter()
            .map(|error| {
                assert!(
                    matches!(error.kind(), PackageParseKind::Refused(reason) if reason.to_string().contains("_environments")),
                    "{:?}",
                    error.kind()
                );
                error.package_path().file_name().unwrap().to_string_lossy().into_owned()
            })
            .collect();
        refused.sort_unstable();
        assert_eq!(refused, ["a.yml", "shadowed.yml"]);
    }

    // A file both ambiguous and carrying a shadowing key is reported once.
    #[test]
    fn an_ambiguous_shadowed_dependent_is_reported_once() {
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().join("packages");
        std::fs::create_dir_all(&package_dir).unwrap();
        let body =
            "environments:\n  test:\n    install: echo d\n    dependencies:\n      - target\n";
        std::fs::write(package_dir.join("dep.yml"), format!("name: dep\n{body}")).unwrap();
        std::fs::write(
            package_dir.join("dep.yaml"),
            format!("name: dep\n_environments: x\n{body}"),
        )
        .unwrap();
        let repo =
            YamlPackageRepository::new(RealFileSystem, package_dir, SpecOrigin::PackageDirectory);

        let (_, unreadable) = repo.find_dependent_packages("target").unwrap();

        assert_eq!(unreadable.len(), 2, "{unreadable:?}");
    }

    // The target is left out by its file's name, not its `name:` field, so a
    // target declaring another name still does not count as its own dependent.
    #[test]
    fn the_target_is_skipped_by_its_spec_name() {
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().join("packages");
        std::fs::create_dir_all(&package_dir).unwrap();
        std::fs::write(
            package_dir.join("nvim.yml"),
            "name: neovim\nenvironments:\n  test:\n    install: echo n\n    dependencies:\n      - nvim\n",
        )
        .unwrap();
        let repo =
            YamlPackageRepository::new(RealFileSystem, package_dir, SpecOrigin::PackageDirectory);

        let (dependents, _) = repo.find_dependent_packages("nvim").unwrap();

        assert!(dependents.is_empty(), "{dependents:?}");
    }

    #[test]
    fn test_find_dependent_packages_no_dependencies() {
        // Test finding dependents when there are none
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().join("packages");
        std::fs::create_dir_all(&package_dir).unwrap();

        // Create a simple package with no dependencies
        let package_content = r"
name: simple-package

environments:
  test:
    install: echo 'install'
    dependencies: []
";
        std::fs::write(
            package_dir.join("simple-package.yml"),
            package_content.trim(),
        )
        .unwrap();

        let fs = RealFileSystem;
        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);

        let (dependents, _unreadable) = repo.find_dependent_packages("target-package").unwrap();
        assert!(dependents.is_empty());
    }

    // A file of an ambiguous name is used by no command, but becomes the package
    // once the others go, so it is reported as a spec selfie cannot rely on, and
    // still checked.
    #[test]
    fn an_ambiguous_dependent_is_reported_and_still_checked() {
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().join("packages");
        std::fs::create_dir_all(&package_dir).unwrap();
        std::fs::write(
            package_dir.join("target-package.yml"),
            "name: target-package\nenvironments:\n  test:\n    install: echo t\n",
        )
        .unwrap();
        for ext in ["yml", "yaml"] {
            std::fs::write(
                package_dir.join(format!("dep.{ext}")),
                "name: dep\nenvironments:\n  test:\n    install: echo d\n    dependencies:\n      - target-package\n",
            )
            .unwrap();
        }
        let repo =
            YamlPackageRepository::new(RealFileSystem, package_dir, SpecOrigin::PackageDirectory);

        let (dependents, unreadable) = repo.find_dependent_packages("target-package").unwrap();

        assert_eq!(dependents.len(), 2);
        assert_eq!(unreadable.len(), 2, "{unreadable:?}");
        assert!(
            unreadable
                .iter()
                .all(|failure| failure.to_string().contains("dep.yaml, dep.yml")),
            "{unreadable:?}"
        );
    }

    #[test]
    fn test_find_dependent_packages_with_dependencies() {
        // Test finding dependents when there are some
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().join("packages");
        std::fs::create_dir_all(&package_dir).unwrap();

        // Create target package
        let target_content = r"
name: target-package

environments:
  test:
    install: echo 'install target'
    dependencies: []
";
        std::fs::write(
            package_dir.join("target-package.yml"),
            target_content.trim(),
        )
        .unwrap();

        // Create dependent package
        let dependent_content = r"
name: dependent-package

environments:
  test:
    install: echo 'install dependent'
    dependencies:
      - target-package
";
        std::fs::write(
            package_dir.join("dependent-package.yml"),
            dependent_content.trim(),
        )
        .unwrap();

        // Create another package without dependency
        let independent_content = r"
name: independent-package

environments:
  test:
    install: echo 'install independent'
    dependencies: []
";
        std::fs::write(
            package_dir.join("independent-package.yml"),
            independent_content.trim(),
        )
        .unwrap();

        let fs = RealFileSystem;
        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);

        let (dependents, _unreadable) = repo.find_dependent_packages("target-package").unwrap();
        assert_eq!(dependents.len(), 1);
        assert_eq!(dependents[0].name(), "dependent-package");
    }

    #[test]
    fn test_find_dependent_packages_multiple_environments() {
        // Test that dependencies are found across different environments
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().join("packages");
        std::fs::create_dir_all(&package_dir).unwrap();

        // Create target package
        let target_content = r"
name: target-package

environments:
  test:
    install: echo 'install target'
    dependencies: []
";
        std::fs::write(
            package_dir.join("target-package.yml"),
            target_content.trim(),
        )
        .unwrap();

        // Create dependent package with dependency in production environment
        let dependent_content = r"
name: multi-env-package

environments:
  test:
    install: echo 'install test'
    dependencies: []
  production:
    install: echo 'install prod'
    dependencies:
      - target-package
";
        std::fs::write(
            package_dir.join("multi-env-package.yml"),
            dependent_content.trim(),
        )
        .unwrap();

        let fs = RealFileSystem;
        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);

        let (dependents, _unreadable) = repo.find_dependent_packages("target-package").unwrap();
        assert_eq!(dependents.len(), 1);
        assert_eq!(dependents[0].name(), "multi-env-package");
    }

    #[test]
    fn test_find_dependent_packages_excludes_target_package() {
        // Test that the target package itself is not included in dependents
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().join("packages");
        std::fs::create_dir_all(&package_dir).unwrap();

        // Create a self-referencing package (edge case)
        let self_ref_content = r"
name: self-package

environments:
  test:
    install: echo 'install'
    dependencies:
      - self-package
";
        std::fs::write(
            package_dir.join("self-package.yml"),
            self_ref_content.trim(),
        )
        .unwrap();

        let fs = RealFileSystem;
        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);

        let (dependents, _unreadable) = repo.find_dependent_packages("self-package").unwrap();
        assert!(dependents.is_empty());
    }

    #[test]
    fn test_find_dependent_packages_multiple_dependents() {
        // Test finding multiple packages that depend on the same target
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().join("packages");
        std::fs::create_dir_all(&package_dir).unwrap();

        // Create target package
        let target_content = r"
name: shared-lib

environments:
  test:
    install: echo 'install shared-lib'
    dependencies: []
";
        std::fs::write(package_dir.join("shared-lib.yml"), target_content.trim()).unwrap();

        // Create first dependent package
        let dependent1_content = r"
name: app-one

environments:
  test:
    install: echo 'install app-one'
    dependencies:
      - shared-lib
";
        std::fs::write(package_dir.join("app-one.yml"), dependent1_content.trim()).unwrap();

        // Create second dependent package
        let dependent2_content = r"
name: app-two

environments:
  test:
    install: echo 'install app-two'
    dependencies:
      - shared-lib
      - some-other-lib
";
        std::fs::write(package_dir.join("app-two.yml"), dependent2_content.trim()).unwrap();

        let fs = RealFileSystem;
        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);

        let (dependents, _unreadable) = repo.find_dependent_packages("shared-lib").unwrap();
        assert_eq!(dependents.len(), 2);
        let names: Vec<String> = dependents.iter().map(|p| p.name().to_string()).collect();
        assert!(names.contains(&"app-one".to_string()));
        assert!(names.contains(&"app-two".to_string()));
    }

    #[test]
    // The unreadable file is reported, not ignored. It may well name the target,
    // so counting it as "does not depend on this" is what let `spec remove`
    // print a clearance it had no basis for.
    fn test_find_dependent_packages_reports_the_spec_it_could_not_read() {
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().join("packages");
        std::fs::create_dir_all(&package_dir).unwrap();

        // Create a valid package
        let valid_content = r"
name: valid-package

environments:
  test:
    install: echo 'install valid'
    dependencies:
      - target-package
";
        std::fs::write(package_dir.join("valid-package.yml"), valid_content.trim()).unwrap();

        // Create an invalid package file
        let invalid_content = "invalid: yaml: content: [unclosed";
        std::fs::write(package_dir.join("invalid-package.yml"), invalid_content).unwrap();

        let fs = RealFileSystem;
        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);

        let (dependents, unreadable) = repo.find_dependent_packages("target-package").unwrap();

        // The readable dependent still comes back: reporting the unreadable file
        // must not cost the caller the rest of the answer.
        assert_eq!(dependents.len(), 1);
        assert_eq!(dependents[0].name(), "valid-package");

        assert_eq!(unreadable.len(), 1, "the unreadable file must be reported");
        assert!(
            unreadable[0]
                .package_path()
                .ends_with("invalid-package.yml"),
            "got: {}",
            unreadable[0].package_path().display()
        );
    }

    #[test]
    fn test_error_display_formatting() {
        let package_dir = PathBuf::from("/packages");

        // Test PackageNotFound error
        let not_found_error = PackageError::PackageNotFound {
            name: "missing".to_string(),
            packages_path: package_dir.clone(),
            files_examined: 0,
            search_patterns: vec!["missing.yml".to_string()],
            declared_by: Vec::new(),
        };
        assert!(not_found_error.to_string().contains("missing"));
        assert!(not_found_error.to_string().contains("/packages"));

        // Test MultiplePackagesFound error
        let multiple_error = PackageError::MultiplePackagesFound {
            name: "duplicate".to_string(),
            packages_path: package_dir.clone(),
            conflicting_paths: vec![
                PathBuf::from("/packages/duplicate.yml"),
                PathBuf::from("/packages/duplicate.yaml"),
            ],
            files_examined: 2,
            search_patterns: vec!["duplicate.yml".to_string(), "duplicate.yaml".to_string()],
        };
        assert!(multiple_error.to_string().contains("duplicate"));
        assert!(
            multiple_error
                .to_string()
                .contains("Multiple packages found")
        );

        // An absent package directory names its path and what is there instead.
        let dir_error = PackageListError::new(
            package_dir.clone(),
            DirectoryState::Absent(crate::fs::AbsentReason::Empty),
        );
        assert!(dir_error.to_string().contains("/packages"));
        assert!(dir_error.to_string().contains("does not exist"));
    }

    #[test]
    fn test_save_package_success() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");
        let package_path = PathBuf::from("/test/packages/test-package.yml");

        // Create a test package
        let package = Package::new(
            "test-package".to_string(),
            None,
            None,
            Vec::new(),
            None,
            Environments::new(),
            package_path.clone(),
        );

        let package = loaded_from(package, &package_path);
        // Mock the write operation
        fs.mock_write_file_no_follow(&package_path);

        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);

        // Test saving the package
        let result = repo.save_package(&package, &package_path);
        assert!(result.is_ok());
    }

    // A package named `name` with nothing in it, to be written at `path`.
    fn empty_package(name: &str, path: &Path) -> Package {
        crate::package::PackageBuilder::default()
            .name(name)
            .path(path)
            .build()
    }

    // Returns `package` as if loaded from `path`, holding the text a save would
    // write.
    fn loaded_from(package: Package, path: &Path) -> Package {
        let text = crate::yaml::serialize(&package).unwrap();
        loaded_with_text(package, path, &text)
    }

    // Returns `package` as if it had been parsed from `text` at `path`.
    fn loaded_with_text(mut package: Package, path: &Path, text: &str) -> Package {
        package.set_source(
            path.to_path_buf(),
            text.to_string(),
            SpecOrigin::PackageDirectory,
        );
        package
    }

    // A rewrite hands the writer the text the package was loaded from, and a
    // writer that kept what it found, because the file no longer held that text,
    // wrote nothing: the save refuses as a change.
    #[test]
    fn save_package_refuses_a_file_that_changed_since_it_was_loaded() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");
        let package_path = package_dir.join("app.yml");
        let package = loaded_with_text(
            empty_package("app", &package_path),
            &package_path,
            "name: app\n",
        );
        fs.expect_write_file_no_follow()
            .times(1)
            .withf(|_, _, if_present| {
                *if_present == IfPresent::ReplaceIfHolding(Arc::from(&b"name: app\n"[..]))
            })
            .returning(|_, _, _| Ok(Placed::Kept));

        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);
        let err = repo
            .save_package(&package, &package_path)
            .expect_err("a write that kept what was there must not report a save");

        assert!(
            matches!(&err, PackageRepoError::ChangedSinceLoad { path, refused: RefusedChange::Write }
                if *path == package_path),
            "got: {err:?}"
        );
    }

    // The choice each writer hands the file system, pinned on a mock so it does
    // not depend on what the test volume can do: a rewrite replaces only what it
    // loaded, a create never replaces.
    #[test]
    fn save_replaces_what_it_loaded_and_create_keeps() {
        for create in [false, true] {
            let mut fs = MockFileSystem::default();
            fs.mock_directories_exist();
            let package_dir = PathBuf::from("/test/packages");
            let package_path = package_dir.join("app.yml");
            let package = empty_package("app", &package_path);
            let (package, expected) = if create {
                (package, IfPresent::Keep)
            } else {
                let text = crate::yaml::serialize(&package).unwrap();
                (
                    loaded_with_text(package, &package_path, &text),
                    IfPresent::ReplaceIfHolding(Arc::from(text.as_bytes())),
                )
            };
            fs.expect_write_file_no_follow()
                .times(1)
                .withf(move |_, _, if_present| *if_present == expected)
                .returning(|_, _, _| Ok(Placed::Written));
            // A create lists the directory again for another file of the name.
            let listed = package_path.clone();
            fs.expect_list_directory()
                .times(usize::from(create))
                .returning(move |_| Ok(vec![listed.clone()]));

            let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);
            let result = if create {
                repo.create_package(&package, &package_path).map(drop)
            } else {
                repo.save_package(&package, &package_path)
            };
            assert!(result.is_ok(), "create={create}: {result:?}");
        }
    }

    // A save is a rewrite of what was loaded. A package that was never loaded, or
    // was loaded from another path, has nothing to tell a change by, and the file
    // is not touched.
    #[test]
    fn save_package_refuses_a_package_that_was_not_loaded() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        fs.expect_write_file_no_follow().never();
        let package_dir = PathBuf::from("/test/packages");
        let package_path = package_dir.join("app.yml");

        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);
        let err = repo
            .save_package(&empty_package("app", &package_path), &package_path)
            .expect_err("a package that was never loaded must not be saved");

        assert!(
            matches!(&err, PackageRepoError::NotLoaded { path } if *path == package_path),
            "got: {err:?}"
        );
    }

    #[test]
    fn save_package_refuses_a_path_the_package_was_not_loaded_from() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");
        let loaded_path = package_dir.join("a.yml");
        let other_path = package_dir.join("b.yml");
        let package = loaded_from(empty_package("a", &loaded_path), &loaded_path);
        fs.expect_write_file_no_follow().never();

        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);
        let err = repo
            .save_package(&package, &other_path)
            .expect_err("a save to another path must not be written");

        assert!(
            matches!(&err, PackageRepoError::NotLoaded { path } if *path == other_path),
            "got: {err:?}"
        );
    }

    // The guards that need no look at the file refuse before the write, so a spec
    // carrying a key selfie would drop is reported as that, whatever the file now
    // holds.
    #[test]
    fn save_package_reports_an_unknown_key_before_the_write() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        fs.expect_write_file_no_follow().never();
        let package_dir = PathBuf::from("/test/packages");
        let package_path = package_dir.join("app.yml");
        let text = "name: app\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
                    - source: app.tpl\n    target: ~/.app\n    var:\n      k: v\n";
        let package = loaded_with_text(crate::yaml::parse(text).unwrap(), &package_path, text);

        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);
        let err = repo
            .save_package(&package, &package_path)
            .expect_err("an unknown key must refuse the save");

        assert!(
            matches!(levels(&err), [UntrustedLevel::DotfileFields { .. }]),
            "got: {err:?}"
        );
    }

    // The value is not in the struct, so a rewrite would lose it, in either scope.
    #[test]
    fn save_package_refuses_a_mode_that_is_not_one() {
        let temp = TempDir::new().unwrap();
        let package_dir = temp.path().to_path_buf();
        let package_path = package_dir.join("app.yml");
        let text = "name: app\nenvironments:\n  test:\n    install: echo i\n    dotfiles:\n      \
                    - source: b\n        target: ~/.b\n        mode: 0600\ndotfiles:\n  \
                    - source: a\n    target: ~/.a\n    mode: \"0600\"\n";
        std::fs::write(&package_path, text).unwrap();
        let package = loaded_with_text(crate::yaml::parse(text).unwrap(), &package_path, text);

        let repo =
            YamlPackageRepository::new(RealFileSystem, package_dir, SpecOrigin::PackageDirectory);
        let err = repo.save_package(&package, &package_path).unwrap_err();

        let expected = "environments.test.dotfiles[0].mode".to_string();
        assert_eq!(levels(&err), [UntrustedLevel::DotfileModes(vec![expected])]);
        assert_eq!(std::fs::read_to_string(&package_path).unwrap(), text);
    }

    // A real file, and a real directory, at the path a new spec would take: both
    // are left exactly as they were, and the refusal names the path.
    #[test]
    fn create_package_leaves_whatever_is_at_the_path() {
        let temp = TempDir::new().unwrap();
        let package_dir = temp.path().to_path_buf();
        let file = package_dir.join("app.yml");
        std::fs::write(&file, "name: app # the user's own\n").unwrap();
        let directory = package_dir.join("dir.yml");
        std::fs::create_dir(&directory).unwrap();
        let repo =
            YamlPackageRepository::new(RealFileSystem, package_dir, SpecOrigin::PackageDirectory);

        for (name, path) in [("app", &file), ("dir", &directory)] {
            let err = repo
                .create_package(&empty_package(name, path), path)
                .expect_err("an occupied path must refuse the create");
            assert!(
                matches!(&err, PackageRepoError::Occupied { path: refused } if refused == path),
                "got: {err:?}"
            );
            assert!(
                err.to_string().contains(&path.display().to_string()),
                "the refusal must name the path: {err}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "name: app # the user's own\n"
        );
        assert!(directory.is_dir());
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
    }

    // A link at the path occupies it whether or not it resolves: a dangling one
    // is something a write there would refuse.
    #[test]
    fn a_dangling_link_occupies_its_path() {
        let temp = TempDir::new().unwrap();
        let package_dir = temp.path().to_path_buf();
        let link = package_dir.join("app.yml");
        std::os::unix::fs::symlink(package_dir.join("nowhere.yml"), &link).unwrap();
        let repo = YamlPackageRepository::new(
            RealFileSystem,
            package_dir.clone(),
            SpecOrigin::PackageDirectory,
        );

        assert!(repo.path_is_occupied(&link));
        assert!(!repo.path_is_occupied(&package_dir.join("free.yml")));
    }

    // The control: where nothing is, the create writes the spec.
    #[test]
    fn create_package_writes_where_nothing_is() {
        let temp = TempDir::new().unwrap();
        let package_dir = temp.path().to_path_buf();
        let path = package_dir.join("app.yml");
        let repo =
            YamlPackageRepository::new(RealFileSystem, package_dir, SpecOrigin::PackageDirectory);

        let created = repo.create_package(&empty_package("app", &path), &path);
        assert!(matches!(created, Ok(Created::Alone)), "{created:?}");

        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("name: app")
        );
    }

    // A create reports the clash when one listing after the write shows several files
    // of its name, and names each. It removes none, whichever sorts first and however a
    // volume spells the new file: a removal has no expectation here and would fail.
    #[test]
    fn a_created_spec_that_shares_its_name_stays_and_every_file_is_named() {
        for (listed, clash) in [
            (&["app.yml"][..], false),
            // Alone under another spelling, it is still the only file of the name.
            (&["App.yml"], false),
            (&["app.yml", "other.yml"], false),
            (&["app.yaml", "app.yml"], true),
            (&["App.yaml", "app.yml"], true),
            (&["app.YML", "app.yaml"], true),
            (&["APP.yml", "app.yaml", "app.yml"], true),
        ] {
            let mut fs = MockFileSystem::default();
            fs.mock_directories_exist();
            let package_dir = PathBuf::from("/test/packages");
            let path = package_dir.join("app.yml");
            let files: Vec<PathBuf> = listed.iter().map(|file| package_dir.join(file)).collect();
            fs.expect_write_file_no_follow()
                .times(1)
                .returning(|_, _, _| Ok(Placed::Written));
            let answer = files.clone();
            fs.expect_list_directory()
                .times(1)
                .returning(move |_| Ok(answer.clone()));

            let result = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory)
                .create_package(&empty_package("app", &path), &path);

            let named = match &result {
                Ok(Created::Alone) => None,
                Ok(Created::NameShared(shared)) => {
                    assert_eq!(shared.written, path, "{listed:?}");
                    Some(&shared.conflicting_paths)
                }
                Err(other) => panic!("{listed:?}: {other:?}"),
            };
            assert_eq!(named, clash.then_some(&files), "{listed:?}");
        }
    }

    // A listing that fails after the write cannot show a second file.
    #[test]
    fn a_created_spec_stands_when_the_directory_cannot_be_listed_again() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");
        let path = package_dir.join("app.yml");
        fs.mock_write_file_no_follow(&path);
        fs.expect_list_directory().times(1).returning(|_| {
            Err(FileSystemError::IoError(
                std::io::Error::from(std::io::ErrorKind::PermissionDenied).into(),
            ))
        });

        let created = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory)
            .create_package(&empty_package("app", &path), &path);
        assert!(matches!(created, Ok(Created::Alone)), "{created:?}");
    }

    // A create runs the rewrite guards too, before anything is written.
    #[test]
    fn create_package_refuses_an_entry_carrying_an_unrecognized_key() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");
        let package_path = package_dir.join("creds.yml");
        fs.expect_write_file_no_follow().times(0);

        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);
        let err = repo
            .create_package(&package_with_typo(), &package_path)
            .expect_err("a package with an unrecognized dotfile key must not be written");

        assert!(
            matches!(levels(&err), [UntrustedLevel::DotfileFields { .. }]),
            "got: {err:?}"
        );
    }

    // A package YAML with one well-formed dotfile and one carrying `var:`.
    fn package_with_typo() -> Package {
        crate::yaml::parse(
            "name: creds\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - source: creds.tpl\n    target: ~/.creds\n    var:\n      k: op read x\n",
        )
        .expect("fixture must parse — the typo is a validation error, not a parse error")
    }

    // A file selfie could not read back is refused too, and this is the half that
    // was inverted: the guard passed exactly when selfie knew least, so the
    // rewrite dropped the key that made the file unreadable in the first place.
    //
    // `times(0)` is the assertion that matters. Refusing after the write would
    // already have destroyed the user's text.
    #[test]
    fn save_package_refuses_a_file_whose_top_level_could_not_be_read() {
        let yaml = "name: creds\ndescription: !!timestamp zz\nenvironments:\n  work:\n    install: \"echo i\"\n";
        let mut package: Package = crate::yaml::parse(yaml).expect("fixture must parse");
        package.set_source(
            PathBuf::from("/test/packages/creds.yml"),
            yaml.to_string(),
            SpecOrigin::PackageDirectory,
        );
        assert!(
            matches!(
                package.top_level_keys(),
                crate::package::TopLevelKeys::Unchecked(_)
            ),
            "fixture must reach the unchecked state, got: {:?}",
            package.top_level_keys()
        );

        let mut fs = MockFileSystem::default();

        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");
        fs.expect_write_file_no_follow().times(0);

        let repo =
            YamlPackageRepository::new(fs, package_dir.clone(), SpecOrigin::PackageDirectory);
        let err = repo
            .save_package(&package, &package_dir.join("creds.yml"))
            .expect_err("a file selfie could not read back must not be rewritten");

        assert!(
            matches!(levels(&err), [UntrustedLevel::UncheckedTopLevel(_)]),
            "got: {err:?}"
        );
        // Not the found-keys variant: that one names keys, and here there are
        // none to name -- claiming otherwise would send the user looking.
        let rendered = err.to_string();
        assert!(
            !rendered.contains("unrecognized"),
            "the refusal must not claim it found keys, got: {err}"
        );
        // The parse failure has to come last, so the remedy is the part the reader
        // reaches first. Both messages that carry a parse failure order it this way.
        let remedy = rendered
            .find("simplify it until selfie can read it")
            .expect("the refusal must give a remedy");
        let failure = rendered
            .find("The read failed with:")
            .expect("the refusal must carry the parse failure");
        assert!(
            remedy < failure,
            "the remedy must precede the parse failure, got: {rendered}"
        );
    }

    // The positive half of the same boundary: a top-level key still gets the
    // top-level variant. Narrowing the guard to fix the environment case could
    // otherwise have disabled it outright, and every other test here would pass.
    #[test]
    fn save_package_refuses_a_top_level_key_carrying_an_anchor_name() {
        let yaml = "name: creds\n_dotfiles:\n  - source: a\n    target: ~/.a\nenvironments:\n  work:\n    install: \"echo i\"\n";
        let mut package: Package = crate::yaml::parse(yaml).expect("fixture must parse");
        package.set_source(
            PathBuf::from("/test/packages/creds.yml"),
            yaml.to_string(),
            SpecOrigin::PackageDirectory,
        );

        let mut fs = MockFileSystem::default();

        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");

        fs.expect_write_file_no_follow().times(0);

        let repo =
            YamlPackageRepository::new(fs, package_dir.clone(), SpecOrigin::PackageDirectory);
        let err = repo
            .save_package(&package, &package_dir.join("creds.yml"))
            .expect_err("a package with an unrecognized top-level key must not be rewritten");

        assert!(
            matches!(levels(&err), [UntrustedLevel::TopLevelFields(_)]),
            "got: {err:?}"
        );
        assert!(
            err.to_string().contains("_dotfiles"),
            "the refusal must name the key, got: {err}"
        );
    }

    // Every environment carrying a key is named, so the user fixes both in one
    // pass. The two keys differ, so a refusal naming one twice cannot pass.
    #[test]
    fn save_package_names_every_environment_carrying_an_unrecognized_key() {
        let package = loaded(
            "name: creds\nenvironments:\n  work:\n    install: \"echo i\"\n    surces: \"x\"\n  \
             home:\n    install: \"echo i\"\n    chk: \"x\"\n",
        );
        let (repo, package_path) = refusing_repo();

        let err = repo
            .save_package(&package, &package_path)
            .expect_err("a package with unrecognized environment keys must not be rewritten");

        let rendered = err.to_string();
        assert!(
            rendered.contains("environments.home.chk")
                && rendered.contains("environments.work.surces"),
            "got: {rendered}"
        );
    }

    // The fixture must carry its raw YAML, as a loaded package does. Without
    // `set_source` the top-level check has nothing to read and goes quiet, which
    // hid the guard ordering below entirely.
    //
    // selfie-nr4b, the same laundering one level up. `surces:` is not modeled, so
    // serializing from the struct drops the user's installed-by command with no message.
    //
    // `times(0)` is again the assertion that matters: refusing after the write
    // would already have destroyed the text.
    #[test]
    fn save_package_refuses_an_environment_carrying_an_unrecognized_key() {
        let package = loaded(
            "name: creds\nenvironments:\n  work:\n    install: \"echo i\"\n    surces: \"brew \
             list myapp\"\n",
        );
        let (repo, package_path) = refusing_repo();

        let err = repo
            .save_package(&package, &package_path)
            .expect_err("a package with an unrecognized environment key must not be rewritten");

        assert!(
            matches!(levels(&err), [UntrustedLevel::EnvironmentFields(_)]),
            "got: {err:?}"
        );
        // Not the dotfile-entry variant: that one says the rewrite would make an
        // entry deployable, which is not what is at stake for a setting.
        assert!(
            !err.to_string().contains("deployable"),
            "the refusal must not describe an entry, got: {err}"
        );
        // Names the environment, not just the key: a package may define several
        // and only one carries it.
        assert!(
            err.to_string().contains("environments.work.surces"),
            "the diagnostic must name the environment and the key, got: {err}"
        );
    }

    // Build a loaded package, carrying its raw YAML as the repository's own reads
    // do. A package without stored source has no top-level keys to judge.
    fn loaded(yaml: &str) -> Package {
        let mut package: Package = crate::yaml::parse(yaml).expect("fixture must parse");
        package.set_source(
            PathBuf::from("/test/packages/creds.yml"),
            yaml.to_string(),
            SpecOrigin::PackageDirectory,
        );
        package
    }

    fn refusing_repo() -> (YamlPackageRepository<MockFileSystem>, PathBuf) {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");
        fs.expect_write_file_no_follow().times(0);
        let repo =
            YamlPackageRepository::new(fs, package_dir.clone(), SpecOrigin::PackageDirectory);
        (repo, package_dir.join("creds.yml"))
    }

    // The walk covers every environment rather than stopping at the first, so a
    // truncated walk rewrites the file and destroys the installed-by command. `alpha` is
    // clean, so only a walk reaching `work` refuses.
    //
    // Name order is pinned separately, by
    // `a_listing_names_every_offending_environment_in_name_order`, which covers the
    // walk this path reads.
    #[test]
    fn save_package_refuses_a_key_in_an_environment_that_does_not_sort_first() {
        let package = loaded(
            "name: creds\nenvironments:\n  alpha:\n    install: \"echo i\"\n  work:\n    \
             install: \"echo i\"\n    surces: \"brew list myapp\"\n",
        );
        let (repo, package_path) = refusing_repo();

        let err = repo
            .save_package(&package, &package_path)
            .expect_err("a key in any environment must refuse the rewrite");

        assert!(
            err.to_string().contains("environments.work.surces"),
            "the diagnostic must name the environment carrying the key, got: {err}"
        );
    }

    // A file that is both unreadable at the top level and carrying an
    // environment's own key reports both, the key first: renaming `surces:` is a
    // change a reader can make at once, and the unread top level's parse failure
    // has to end the message.
    #[test]
    fn save_package_reports_an_environment_key_ahead_of_an_unread_top_level() {
        let package = loaded(
            "name: creds\ndescription: !!timestamp zz\nenvironments:\n  work:\n    install: \"echo \
             i\"\n    surces: \"brew list myapp\"\n",
        );
        let (repo, package_path) = refusing_repo();

        let err = repo
            .save_package(&package, &package_path)
            .expect_err("both rules refuse the rewrite");

        assert!(
            matches!(
                levels(&err),
                [
                    UntrustedLevel::EnvironmentFields(_),
                    UntrustedLevel::UncheckedTopLevel(_)
                ]
            ),
            "both levels, the environment's own key first, got: {err:?}"
        );
        assert!(
            err.to_string().contains("environments.work.surces"),
            "the diagnostic must name the key to fix, got: {err}"
        );
    }

    // An entry key, a top-level key and an environment key are all named in one
    // refusal, each with the harm its own level does, under one remedy.
    #[test]
    fn save_package_names_every_level_carrying_an_unknown_key() {
        let package = loaded(
            "name: creds\nconfigs: []\nenvironments:\n  work:\n    install: \"echo i\"\n    \
             surces: \"brew list myapp\"\ndotfiles:\n  - source: a.tpl\n    target: ~/.a\n    \
             var:\n      k: v\n",
        );
        let (repo, package_path) = refusing_repo();

        let err = repo
            .save_package(&package, &package_path)
            .expect_err("unknown keys at three levels must refuse the rewrite");
        let message = err.to_string();

        assert!(
            matches!(
                levels(&err),
                [
                    UntrustedLevel::DotfileFields { .. },
                    UntrustedLevel::TopLevelFields(_),
                    UntrustedLevel::EnvironmentFields(_)
                ]
            ),
            "got: {err:?}"
        );
        crate::package::assert_in_order(
            &message,
            &[
                "unrecognized dotfiles[0].var",
                "silently make the entry deployable",
                ". Unrecognized configs",
                "everything under it",
                ". Unrecognized environments.work.surces",
                "whatever it was set to",
            ],
        );
        let path = package_path.display().to_string();
        assert!(
            message.ends_with(&format!(
                "Edit {path} directly to correct or remove the keys."
            )),
            "got: {message}"
        );
        assert_eq!(
            message.matches("refusing to rewrite").count(),
            1,
            "{message}"
        );
        assert_eq!(message.matches("Edit ").count(), 1, "{message}");
        assert_eq!(message.matches(path.as_str()).count(), 2, "{message}");
    }

    // An entry key beside a top level selfie could not read: both are named, and
    // the remedy covers both while the parse failure still ends the message.
    #[test]
    fn save_package_names_entry_keys_and_an_unread_top_level() {
        let package = loaded(
            "name: creds\ndescription: !!timestamp zz\nenvironments:\n  work:\n    install: \
             \"echo i\"\ndotfiles:\n  - source: a.tpl\n    target: ~/.a\n    var:\n      k: v\n",
        );
        let (repo, package_path) = refusing_repo();

        let err = repo
            .save_package(&package, &package_path)
            .expect_err("both levels refuse the rewrite");
        let message = err.to_string();

        assert!(
            matches!(
                levels(&err),
                [
                    UntrustedLevel::DotfileFields { .. },
                    UntrustedLevel::UncheckedTopLevel(_)
                ]
            ),
            "got: {err:?}"
        );
        crate::package::assert_in_order(
            &message,
            &[
                "unrecognized dotfiles[0].var",
                ". Its top level could not be read back, so any other key",
                "to correct or remove the key, and simplify it until selfie can read it.",
                "The read failed with:",
            ],
        );
        assert_eq!(message.matches("Edit ").count(), 1, "{message}");
    }

    // The remedy counts the keys the message names, not the levels: two entry
    // keys at one level ask for both to be fixed.
    #[test]
    fn a_rewrite_refusal_naming_several_keys_says_keys() {
        let (repo, package_path) = refusing_repo();
        let package = loaded(
            "name: creds\nenvironments:\n  work:\n    install: \"echo i\"\ndotfiles:\n  - source: \
             a\n    target: ~/.a\n    var: x\n    vrs: y\n",
        );

        let err = repo
            .save_package(&package, &package_path)
            .expect_err("two entry keys refuse the rewrite");
        let message = err.to_string();

        assert!(
            matches!(levels(&err), [UntrustedLevel::DotfileFields { .. }]),
            "got: {err:?}"
        );
        assert!(
            message.contains("delete the keys and silently make the entry deployable"),
            "two keys in one entry make one entry deployable, got: {message}"
        );
        assert!(
            message.ends_with(&format!(
                "Edit {} directly to correct or remove the keys.",
                package_path.display()
            )),
            "got: {message}"
        );
    }

    // A key holding a `.` of its own still names the entry it sits in, so one
    // entry with two keys, one of them dotted, is one entry made deployable.
    #[test]
    fn a_dotted_entry_key_still_names_one_entry() {
        let (repo, package_path) = refusing_repo();
        let package = loaded(
            "name: creds\nenvironments:\n  work:\n    install: \"echo i\"\ndotfiles:\n  - source: \
             a\n    target: ~/.a\n    a.b: x\n    var: y\n",
        );

        let message = repo
            .save_package(&package, &package_path)
            .expect_err("two entry keys refuse the rewrite")
            .to_string();

        assert!(message.contains("dotfiles[0].a.b"), "got: {message}");
        assert!(
            message.contains("delete the keys and silently make the entry deployable"),
            "one entry carries both keys, got: {message}"
        );
    }

    // Each level's clause agrees with its own count: two entries, two top-level
    // keys and two environment keys each read in the plural.
    #[test]
    fn each_rewrite_clause_agrees_with_its_own_count() {
        let (repo, package_path) = refusing_repo();
        let package = loaded(
            "name: creds\nconfigs: []\nextras: []\nenvironments:\n  work:\n    install: \"echo \
             i\"\n    surces: x\n    chk: y\ndotfiles:\n  - source: a\n    target: ~/.a\n    var: \
             x\n  - source: b\n    target: ~/.b\n    var: y\n",
        );

        let message = repo
            .save_package(&package, &package_path)
            .expect_err("keys at three levels refuse the rewrite")
            .to_string();

        crate::package::assert_in_order(
            &message,
            &[
                "unrecognized dotfiles[0].var, dotfiles[1].var. Saving would delete the keys and \
                 silently make the entries deployable",
                "Unrecognized configs, extras. Saving would delete the keys and everything under \
                 them",
                "Unrecognized environments.work.surces, environments.work.chk. Saving would delete \
                 the keys and whatever they were set to",
            ],
        );
    }

    // A refusal with no level is not representable, so none renders a message
    // naming nothing.
    #[test]
    fn an_empty_level_list_is_not_a_refusal() {
        assert!(UntrustedLevels::new(Vec::new()).is_none());
        assert!(
            UntrustedLevels::new(vec![UntrustedLevel::UncheckedTopLevel(
                crate::yaml::parse::<serde_json::Value>("[").unwrap_err(),
            )])
            .is_some()
        );
    }

    // A single level with one key renders in exactly these words, each sentence
    // written out.
    #[test]
    fn a_single_key_rewrite_refusal_reads_in_these_words() {
        let env = "environments:\n  work:\n    install: \"echo i\"\n";
        let path = "/test/packages/creds.yml";
        let cases = [
            (
                format!(
                    "name: creds\n{env}dotfiles:\n  - source: a\n    target: ~/.a\n    var: x\n"
                ),
                format!(
                    "refusing to rewrite {path}: unrecognized dotfiles[0].var. Saving would \
                     delete the key and silently make the entry deployable. Edit {path} \
                     directly to correct or remove the key."
                ),
            ),
            (
                format!("name: creds\nconfigs: []\n{env}"),
                format!(
                    "refusing to rewrite {path}: unrecognized configs. Saving would delete the \
                     key and everything under it. Edit {path} directly to correct or remove \
                     the key."
                ),
            ),
            (
                format!("name: creds\n{env}    surces: x\n"),
                format!(
                    "refusing to rewrite {path}: unrecognized environments.work.surces. Saving \
                     would delete the key and whatever it was set to. Edit {path} directly to \
                     correct or remove the key."
                ),
            ),
        ];
        for (yaml, expected) in cases {
            let (repo, package_path) = refusing_repo();
            let err = repo
                .save_package(&loaded(&yaml), &package_path)
                .expect_err(&yaml);
            assert_eq!(err.to_string(), expected);
        }

        let unread = loaded(&format!("name: creds\ndescription: !!timestamp zz\n{env}"));
        let (repo, package_path) = refusing_repo();
        let message = repo
            .save_package(&unread, &package_path)
            .expect_err("an unread top level refuses the rewrite")
            .to_string();
        let prefix = format!(
            "refusing to rewrite {path}: its top level could not be read back, so any key \
             selfie does not model would be dropped without warning. Edit {path} directly, or \
             simplify it until selfie can read it. The read failed with: "
        );
        assert!(message.starts_with(&prefix), "got: {message}");
    }

    #[test]
    fn save_package_refuses_an_entry_carrying_an_unrecognized_key() {
        // Saving rewrites the file from the struct, which drops `var:` entirely.
        // The entry would stop being refused and the next deploy would write the
        // unrendered template over the credentials target — so the write must not
        // happen at all. `times(0)` is the assertion that matters: refusing after
        // writing would already have destroyed the key.
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");
        let package_path = package_dir.join("creds.yml");

        fs.expect_write_file_no_follow().times(0);

        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);
        let err = repo
            .save_package(&package_with_typo(), &package_path)
            .expect_err("a package with an unrecognized dotfile key must not be rewritten");

        assert!(
            matches!(levels(&err), [UntrustedLevel::DotfileFields { .. }]),
            "got: {err:?}"
        );
        assert!(
            err.to_string().contains("dotfiles[0].var"),
            "the diagnostic must name the offending key, got: {err}"
        );
    }

    #[test]
    fn save_package_refuses_an_entry_carrying_an_anchor_that_collides_with_a_field() {
        // Same hazard as `var:`, reached a different way: a rewrite drops `_vars`
        // and the entry stops being refused, so the next deploy writes the
        // unrendered template over the credentials target. The refusal has to
        // cover it, or the fix for selfie-kj5y is undone by the first `selfie
        // spec edit`.
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");
        let package_path = package_dir.join("creds.yml");

        fs.expect_write_file_no_follow().times(0);

        let package: Package = crate::yaml::parse(
            "name: creds\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - source: creds.tpl\n    target: ~/.creds\n    _vars:\n      k: op read x\n",
        )
        .expect("fixture must parse — the collision is a validation error, not a parse error");

        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);
        let err = repo
            .save_package(&package, &package_path)
            .expect_err("a colliding anchor must not be rewritten away");

        assert!(
            err.to_string().contains("dotfiles[0]._vars"),
            "the diagnostic must name the offending key, got: {err}"
        );
    }

    #[test]
    fn save_package_refuses_an_environment_scoped_entry_carrying_an_unrecognized_key() {
        // The guard has to reach `environments.<env>.dotfiles` too. Kept separate
        // from the shared-dotfiles test because dropping the environments loop from
        // `validate_unknown_dotfile_fields` leaves that one green — someone
        // deleting the loop would otherwise see every save test still pass.
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");
        let package_path = package_dir.join("creds.yml");

        fs.expect_write_file_no_follow().times(0);

        let package: Package = crate::yaml::parse(
            "name: creds\nenvironments:\n  test:\n    install: echo i\n    dotfiles:\n      \
             - source: creds.tpl\n        target: ~/.creds\n        var:\n          k: op read x\n",
        )
        .expect("fixture must parse");

        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);
        let err = repo
            .save_package(&package, &package_path)
            .expect_err("an environment-scoped unrecognized key must not be rewritten");

        assert!(
            err.to_string()
                .contains("environments.test.dotfiles[0].var"),
            "the diagnostic must name the environment and entry, got: {err}"
        );
    }

    #[test]
    fn save_package_still_writes_a_package_whose_dotfiles_are_all_recognized() {
        // Control for the test above: the guard must refuse the typo, not every
        // package that happens to declare dotfiles.
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");
        let package_path = package_dir.join("creds.yml");

        fs.mock_write_file_no_follow(&package_path);

        let package: Package = crate::yaml::parse(
            "name: creds\nenvironments:\n  test:\n    install: echo i\ndotfiles:\n  \
             - source: creds.tpl\n    target: ~/.creds\n    vars:\n      k: op read x\n",
        )
        .unwrap();
        let package = loaded_from(package, &package_path);

        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);
        assert!(repo.save_package(&package, &package_path).is_ok());
    }

    #[test]
    fn test_save_package_filesystem_error() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");
        let package_path = PathBuf::from("/test/packages/test-package.yml");

        // Create a test package
        let package = Package::new(
            "test-package".to_string(),
            None,
            None,
            Vec::new(),
            None,
            Environments::new(),
            package_path.clone(),
        );

        let package = loaded_from(package, &package_path);
        // Mock the write to fail
        let expected = package_path.clone();
        fs.expect_write_file_no_follow()
            .withf(move |target, _, _| target.path() == expected)
            .returning(|_, _, _| {
                Err(crate::fs::filesystem::FileSystemError::IoError(
                    std::io::Error::new(std::io::ErrorKind::PermissionDenied, "Permission denied")
                        .into(),
                ))
            });

        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);

        // Test saving the package should fail
        let result = repo.save_package(&package, &package_path);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            PackageRepoError::FileSystemError(_)
        ));
    }

    // Parses `yaml` as a package, saves it, and returns the text the save wrote.
    fn saved_yaml(yaml: &str) -> String {
        let package: Package = crate::yaml::parse(yaml).expect("fixture must parse");
        let package_dir = PathBuf::from("/test/packages");
        let package_path = package_dir.join("myapp.yml");

        let written = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let sink = Arc::clone(&written);
        fs.expect_write_file_no_follow()
            .returning(move |_, data, _| {
                sink.lock().unwrap().extend_from_slice(data);
                Ok(crate::fs::Placed::Written)
            });
        let package = loaded_from(package, &package_path);

        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);
        repo.save_package(&package, &package_path)
            .expect("the fixture must save");
        let bytes = written.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    // Where each named environment starts in `text`, in `names` order.
    fn environment_offsets(text: &str, names: &[&str]) -> Vec<usize> {
        names
            .iter()
            .map(|name| {
                text.find(&format!("  {name}:\n"))
                    .unwrap_or_else(|| panic!("{name} missing from:\n{text}"))
            })
            .collect()
    }

    // A rewrite keeps the environments in the order the file gives them. The names
    // are in neither sorted nor reverse-sorted order, so a save that sorted them,
    // or reversed them, would put them somewhere else.
    #[test]
    fn save_package_writes_environments_in_the_order_the_file_gives_them() {
        let text = saved_yaml(
            "name: myapp\nenvironments:\n  zeta:\n    install: \"echo z\"\n  alpha:\n    \
             install: \"echo a\"\n  mid:\n    install: \"echo m\"\n",
        );

        let offsets = environment_offsets(&text, &["zeta", "alpha", "mid"]);
        assert!(
            offsets.windows(2).all(|pair| pair[0] < pair[1]),
            "the environments must keep the file's order, got:\n{text}"
        );
    }

    // Environments brought in by a merge key come after the ones the mapping spells
    // out, and a rewrite writes them there. The docs say so, and this holds them to
    // it.
    #[test]
    fn save_package_puts_merged_environments_after_explicit_ones() {
        let text = saved_yaml(
            "name: myapp\n_shared: &shared\n  merged:\n    install: \"echo m\"\nenvironments:\n  \
             <<: *shared\n  zeta:\n    install: \"echo z\"\n  alpha:\n    install: \"echo a\"\n",
        );

        let offsets = environment_offsets(&text, &["zeta", "alpha", "merged"]);
        assert!(
            offsets.windows(2).all(|pair| pair[0] < pair[1]),
            "the merged environment must follow the explicit ones, got:\n{text}"
        );
    }

    // Builds a repository whose write fails with `refusal`, and returns the
    // rendered error from `save_package`.
    fn save_package_refused_with(refusal: FileSystemError) -> String {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let package_dir = PathBuf::from("/test/packages");
        let package_path = package_dir.join("test-package.yml");

        let package = Package::new(
            "test-package".to_string(),
            None,
            None,
            Vec::new(),
            None,
            Environments::new(),
            package_path.clone(),
        );

        fs.expect_write_file_no_follow()
            .returning(move |_, _, _| Err(refusal.clone()));
        let package = loaded_from(package, &package_path);

        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);
        repo.save_package(&package, &package_path)
            .unwrap_err()
            .to_string()
    }

    // selfie-yw7i. A package file is written *into* selfie's own package
    // directory, so a refusal must describe that file -- but both refusal
    // variants say "target" in their `Display`, having been written for a dotfile
    // target. Rendering either verbatim tells someone who ran `selfie spec
    // update` that their "target" is a symlink.
    //
    // Asserted as an absence, which is what makes it bite: the natural regression
    // is a reversion to `PackageRepoError::FileSystemError`, whose passthrough
    // `Display` puts the word straight back.
    #[test]
    fn a_refused_package_path_does_not_call_it_a_target() {
        for refusal in [
            FileSystemError::SymlinkedTarget {
                path: PathBuf::from("/test/packages/test-package.yml"),
                points_to: Some(PathBuf::from("/tmp/planted")),
            },
            FileSystemError::IrregularTarget {
                path: PathBuf::from("/test/packages/test-package.yml"),
                kind: crate::fs::IrregularKind::Fifo,
            },
        ] {
            let message = save_package_refused_with(refusal);
            assert!(
                !message.contains("target"),
                "refusal calls a package file a target: {message}"
            );
            assert!(
                message.contains("test-package.yml"),
                "refusal does not name the package file: {message}"
            );
        }
    }

    // The control for the test above: a failure that is *not* a refusal keeps the
    // filesystem's own message, so the mapping is narrow rather than swallowing
    // every write error into one rephrased variant.
    #[test]
    fn a_package_write_failure_that_is_not_a_refusal_is_passed_through() {
        let message = save_package_refused_with(FileSystemError::IoError(
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "Permission denied").into(),
        ));
        assert!(message.contains("Permission denied"), "got: {message}");
    }

    #[test]
    fn test_remove_package_success() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        fs.mock_no_irregular_files();
        let package_dir = PathBuf::from("/test/packages");
        let package_name = "test-package";
        let package_path = package_dir.join("test-package.yml");

        // Mock get_package to return a valid package
        let package_yaml = r#"
name: test-package

environments:
  default:
    install: echo "install"
    check: echo "check"
"#;

        // Set up mocks for get_package operation
        fs.expect_path_exists()
            .with(mockall::predicate::eq(package_dir.clone()))
            .returning(|_| true);

        let package_path_for_list = package_path.clone();
        fs.expect_list_directory()
            .with(mockall::predicate::eq(package_dir.clone()))
            .returning(move |_| Ok(vec![package_path_for_list.clone()]));

        let package_path_for_read = package_path.clone();
        fs.expect_read_file()
            .with(mockall::predicate::eq(package_path_for_read.clone()))
            .returning(move |_| Ok(package_yaml.to_string()));

        // Mock the remove_file operation
        let expected_path = package_path.clone();
        fs.expect_remove_file_if_holding()
            .times(1)
            .withf(move |path, expected| {
                path.path() == expected_path && expected == package_yaml.as_bytes()
            })
            .returning(|_, _| Ok(Removal::Removed));

        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);
        let loaded = repo.get_package(package_name).unwrap();

        // Test removing the package
        let result = repo.remove_package(loaded.package());
        assert!(result.is_ok());
    }

    #[test]
    fn test_remove_package_filesystem_error() {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        fs.mock_no_irregular_files();
        let package_dir = PathBuf::from("/test/packages");
        let package_name = "test-package";
        let package_path = package_dir.join("test-package.yml");

        // Mock get_package to return a valid package
        let package_yaml = r#"
name: test-package

environments:
  default:
    install: echo "install"
    check: echo "check"
"#;

        // Set up mocks for get_package operation
        fs.expect_path_exists()
            .with(mockall::predicate::eq(package_dir.clone()))
            .returning(|_| true);

        let package_path_for_list = package_path.clone();
        fs.expect_list_directory()
            .with(mockall::predicate::eq(package_dir.clone()))
            .returning(move |_| Ok(vec![package_path_for_list.clone()]));

        let package_path_for_read = package_path.clone();
        fs.expect_read_file()
            .with(mockall::predicate::eq(package_path_for_read.clone()))
            .returning(move |_| Ok(package_yaml.to_string()));

        // The removal fails.
        fs.expect_remove_file_if_holding().returning(|_, _| {
            Err(crate::fs::filesystem::FileSystemError::IoError(
                std::io::Error::new(std::io::ErrorKind::PermissionDenied, "Permission denied")
                    .into(),
            ))
        });

        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);
        let loaded = repo.get_package(package_name).unwrap();

        // Test removing package should fail due to filesystem error
        let result = repo.remove_package(loaded.package());
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            PackageRepoError::FileSystemError(_)
        ));
    }

    // A package with no loaded text, or loaded by another repository or from
    // another directory, has nothing this repository can tell a change by, and
    // the file at its path is not touched.
    #[test]
    fn remove_package_refuses_a_package_this_repository_did_not_load() {
        let package_dir = PathBuf::from("/test/packages");
        let in_dir = package_dir.join("app.yml");
        let elsewhere = PathBuf::from("/test/dotfiles/app.yml");
        let loaded_at = |path: &Path, origin: SpecOrigin| {
            let mut package = empty_package("app", path);
            package.set_source(path.to_path_buf(), "name: app\n".to_string(), origin);
            package
        };
        for (package, path) in [
            (empty_package("app", &in_dir), in_dir.clone()),
            (
                loaded_at(&elsewhere, SpecOrigin::PackageDirectory),
                elsewhere.clone(),
            ),
            (
                loaded_at(&in_dir, SpecOrigin::DotfilesDirectory),
                in_dir.clone(),
            ),
        ] {
            let mut fs = MockFileSystem::default();
            fs.expect_remove_file_if_holding().never();
            let repo =
                YamlPackageRepository::new(fs, package_dir.clone(), SpecOrigin::PackageDirectory);

            let err = repo
                .remove_package(&package)
                .expect_err("a package this repository did not load must not be removed");

            assert!(
                matches!(&err, PackageRepoError::NotLoaded { path: refused } if *refused == path),
                "{path:?}: {err:?}"
            );
        }
    }

    // The file system kept what it found, because it was not the loaded file:
    // the removal refuses as a change.
    #[test]
    fn remove_package_reports_a_kept_file_as_changed() {
        let package_dir = PathBuf::from("/test/packages");
        let path = package_dir.join("app.yml");
        let mut package = empty_package("app", &path);
        package.set_source(
            path.clone(),
            "name: app\n".to_string(),
            SpecOrigin::PackageDirectory,
        );
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let listed = path.clone();
        fs.expect_list_directory()
            .returning(move |_| Ok(vec![listed.clone()]));
        fs.expect_remove_file_if_holding()
            .times(1)
            .returning(|_, _| Ok(Removal::Kept));
        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);

        let err = repo
            .remove_package(&package)
            .expect_err("a kept file must not be reported removed");

        assert!(
            matches!(&err, PackageRepoError::ChangedSinceLoad { path: removed, refused: RefusedChange::Removal }
                if *removed == path),
            "{err:?}"
        );
    }

    // A second file answering to the name means removing the loaded one would
    // not remove the package: the lookup's own ambiguity refuses, and nothing is
    // removed.
    #[test]
    fn remove_package_refuses_when_a_second_file_answers_to_the_name() {
        let package_dir = PathBuf::from("/test/packages");
        let path = package_dir.join("app.yml");
        let mut package = empty_package("app", &path);
        package.set_source(
            path.clone(),
            "name: app\n".to_string(),
            SpecOrigin::PackageDirectory,
        );
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        let listed = vec![path.clone(), package_dir.join("app.yaml")];
        fs.expect_list_directory()
            .returning(move |_| Ok(listed.clone()));
        fs.expect_remove_file_if_holding().never();
        let repo = YamlPackageRepository::new(fs, package_dir, SpecOrigin::PackageDirectory);

        let err = repo
            .remove_package(&package)
            .expect_err("an ambiguous name must not be removed");

        assert!(
            matches!(&err, PackageRepoError::PackageError(e)
                if matches!(**e, PackageError::MultiplePackagesFound { .. })),
            "{err:?}"
        );
    }

    // The sentences a spec file's read failure gives, whole, so a change to how
    // they are built cannot change their words.
    #[test]
    fn a_spec_files_read_failures_are_worded_whole() {
        let spec = Path::new("/test/packages/ghost.yml");
        let cause = || Arc::new(std::io::Error::other("the cause"));
        let cases = [
            (
                spec_read_failure(
                    spec,
                    FileSystemError::SymlinkedTarget {
                        path: spec.to_path_buf(),
                        points_to: Some(PathBuf::from("/elsewhere/x.yml")),
                    },
                ),
                "selfie will not use the package file: it is a symlink to '/elsewhere/x.yml'",
            ),
            (
                spec_read_failure(
                    spec,
                    FileSystemError::SymlinkedTarget {
                        path: spec.to_path_buf(),
                        points_to: None,
                    },
                ),
                "selfie will not use the package file: it is a symlink",
            ),
            (
                spec_read_failure(spec, FileSystemError::HomeDirNotFound),
                "the package file could not be read: the home directory could not be determined",
            ),
            (
                spec_read_failure(
                    spec,
                    FileSystemError::CannotCreateIn {
                        path: PathBuf::from("/test/packages"),
                        cause: cause(),
                    },
                ),
                "the package file could not be read: /test/packages: the cause",
            ),
            (
                spec_read_failure(
                    spec,
                    FileSystemError::IrregularTarget {
                        path: spec.to_path_buf(),
                        kind: crate::fs::IrregularKind::Fifo,
                    },
                ),
                "the package file is a named pipe (fifo), not a regular file. Replace it with a \
                 regular file or remove it from the package directory.",
            ),
            (
                PackageParseError::new(
                    spec,
                    PackageParseKind::InvalidName {
                        name: "g\u{200B}host".to_string(),
                    },
                ),
                "its name 'g\u{200B}host' is not a valid spec name. Rename the file: use only \
                 letters other than the invisible Hangul fillers, digits, '-', '_', '.', '@' and \
                 '+', with no dot at the start or end and no '.yml' or '.yaml' ending.",
            ),
        ];
        for (error, sentence) in cases {
            assert_eq!(error.to_string(), sentence);
        }
    }

    // A package directory named `p<U+200B>k` holding a target spec `t`, two files
    // claiming the name `m`, and a `g` with the unknown key `bo<U+200B>gus` in the
    // environment `w<U+200B>k`, and the refusals a scan for `t`'s dependents gives.
    fn dependent_scan_refusals() -> (TempDir, PathBuf, Vec<PackageParseError>) {
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().join("p\u{200B}k");
        std::fs::create_dir_all(&package_dir).unwrap();
        let spec = "environments:\n  test:\n    install: \"true\"\n";
        std::fs::write(package_dir.join("t.yml"), format!("name: t\n{spec}")).unwrap();
        std::fs::write(package_dir.join("m.yml"), format!("name: m\n{spec}")).unwrap();
        std::fs::write(package_dir.join("m.yaml"), format!("name: m\n{spec}")).unwrap();
        std::fs::write(
            package_dir.join("g.yml"),
            "name: g\nenvironments:\n  \"w\\u200Bk\":\n    install: \"true\"\n    \"bo\\u200Bgus\": 1\n",
        )
        .unwrap();
        let repo = YamlPackageRepository::new(
            RealFileSystem,
            package_dir.clone(),
            SpecOrigin::PackageDirectory,
        );
        let (_, unreadable) = repo.find_dependent_packages("t").unwrap();
        (temp_dir, package_dir, unreadable)
    }

    // The two refusals the dependent scan gives a spec that loaded, whole.
    #[test]
    fn a_dependent_scans_refusals_are_worded_whole() {
        let (_temp_dir, package_dir, unreadable) = dependent_scan_refusals();

        let mut reasons: Vec<String> = unreadable.iter().map(ToString::to_string).collect();
        reasons.sort_unstable();
        let ambiguity = format!(
            "selfie will not use the package file: Multiple packages found with name `m` in path \
             {}: m.yaml, m.yml. Names are compared ignoring case, and `.yml` and `.yaml` name the \
             same package, so these files all claim one name. Rename or remove all but one.",
            package_dir.display()
        );
        assert_eq!(
            reasons,
            [
                ambiguity.clone(),
                ambiguity,
                "selfie will not use the package file: in environment 'w\u{200B}k': unknown field \
                 'bo\u{200B}gus'; expected one of: install, check, installed_by, dependencies, recommends, \
                 dotfiles"
                    .to_string(),
            ]
        );
    }

    // The dependent scan's refusals name the environment, the unknown key, the
    // directory and the files as parts, not inside selfie's words.
    #[test]
    fn a_dependent_scans_refusals_name_their_values_as_parts() {
        let (_temp_dir, package_dir, unreadable) = dependent_scan_refusals();

        let mut values: Vec<Vec<String>> = unreadable
            .iter()
            .map(|error| crate::parts::values_of(&error.parts().into()))
            .collect();
        values.sort_unstable();
        let directory = package_dir.display().to_string();
        let ambiguity = vec![
            "m".to_string(),
            directory,
            "m.yaml".to_string(),
            "m.yml".to_string(),
        ];
        assert_eq!(
            values,
            [
                ambiguity.clone(),
                ambiguity,
                vec!["w\u{200B}k".to_string(), "bo\u{200B}gus".to_string()]
            ]
        );
    }
}
