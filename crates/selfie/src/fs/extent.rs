//! Whether a deploy target lies in the repository that holds the specs.
//!
//! A resolved credential must never be written there, where the next push would
//! publish it. Nothing here yields a path to write through: the answer is only
//! for refusing an entry and for saying why.

use std::path::{Component, Path, PathBuf};

use crate::{
    fs::{
        FileIdentity,
        filesystem::{AbsentReason, DirectoryState, FileSystem, FileSystemError, IoFailure},
        real::TEMPORARY_PREFIX,
        target::TargetPath,
    },
    parts::{Composed, Parts},
};

/// The configured directories that hold specs and their files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryDirectories {
    /// The package directory.
    pub packages: PathBuf,
    /// The standalone dotfiles directory, whether or not it exists.
    pub dotfiles: PathBuf,
}

/// Which directory of the repository a path was found in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepositoryPart {
    /// The git work tree around the package directory, which sync commits to.
    WorkTree,
    /// The package directory, in no git work tree.
    Packages,
    /// The standalone dotfiles directory, in no git work tree.
    Dotfiles,
}

impl RepositoryPart {
    fn label(self) -> &'static str {
        match self {
            Self::WorkTree => "git repository",
            Self::Packages => "package directory",
            Self::Dotfiles => "dotfiles directory",
        }
    }
}

/// Where a deploy target is, relative to the repository.
#[derive(Debug, Clone)]
pub enum RepositoryPlace {
    /// Not in the repository, or in its work tree where git ignores and does not track
    /// both the target and the temporary file it is written through.
    Outside,
    /// In the repository, as the target spells it or through a link above it.
    Inside(InRepository),
    /// Whether the target is in the repository could not be determined.
    Unknown(Unplaced),
}

/// Why it is unknown whether a deploy target is in the repository.
#[derive(Debug, Clone)]
pub enum Unplaced {
    /// The directory the target is in, or the repository, could not be resolved.
    Unresolved(FileSystemError),
    /// A directory above the target and one of the repository have different paths and
    /// one identity, so they are one directory or the volume does not tell them apart.
    SameIdentity {
        /// The directory above the target, resolved.
        above_target: PathBuf,
        /// The directory of the repository, resolved.
        repository: PathBuf,
    },
}

crate::parts::display_from_parts!(Unplaced);

impl Composed for Unplaced {
    fn parts(&self) -> Parts<'_> {
        match self {
            Self::Unresolved(error) => error.parts(),
            Self::SameIdentity {
                above_target,
                repository,
            } => Parts::new()
                .text("'")
                .path(above_target)
                .text("' and '")
                .path(repository)
                .text(
                    "' could not be told apart on this volume, which reports the same device and \
                     inode number for both",
                ),
        }
    }
}

/// A deploy target that lies in the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InRepository {
    target: PathBuf,
    resolved: PathBuf,
    part: RepositoryPart,
    directory: PathBuf,
    remedy: Remedy,
}

impl InRepository {
    /// What the user can do about it.
    #[must_use]
    pub fn remedy(&self) -> &'static str {
        match self.remedy {
            Remedy::ReplaceLink => {
                "Point the entry's target outside it, or replace the symlink above the target with \
                 a real directory."
            }
            Remedy::IgnoreOrMovePackages => {
                "Point the entry's target outside it, have git ignore and not track both the \
                 target and '.selfie-*', the temporary file selfie writes beside it, or move your \
                 packages into a git repository of their own, such as '~/selfie-packages'."
            }
            Remedy::MoveTarget => "Point the entry's target outside it.",
        }
    }
}

// Each is offered only where doing it takes the target out of the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Remedy {
    ReplaceLink,
    IgnoreOrMovePackages,
    MoveTarget,
}

crate::parts::display_from_parts!(InRepository);

// A clause: "the target '<target>' is '<resolved>', in the git repository '<dir>'".
impl Composed for InRepository {
    fn parts(&self) -> Parts<'_> {
        let parts = Parts::new()
            .text("the target '")
            .path(&self.target)
            .text("' is ");
        let parts = if self.target == self.resolved {
            parts
        } else {
            parts.text("really '").path(&self.resolved).text("', ")
        };
        parts
            .text("in the ")
            .text(self.part.label())
            .text(" '")
            .path(&self.directory)
            .text("'")
    }
}

// One directory of the repository: its nearest existing ancestor, resolved, and the
// components below that which do not exist yet.
struct Held {
    part: RepositoryPart,
    at: Resolved,
    identity: FileIdentity,
}

impl Held {
    fn of<F: FileSystem + ?Sized>(
        fs: &F,
        part: RepositoryPart,
        at: Resolved,
    ) -> Result<Self, FileSystemError> {
        Ok(Self {
            part,
            identity: fs.identity(&at.base)?,
            at,
        })
    }

    // Whether the resolved `path` is in this directory. A missing component matches any
    // spelling some volume would take for it. On a case-sensitive volume that refuses
    // a target it need not, which is the safe direction.
    fn holds(&self, path: &Path) -> bool {
        self.holds_from(&self.at.base, path)
    }

    // The same, were `dir` the existing part of this directory.
    fn holds_from(&self, dir: &Path, path: &Path) -> bool {
        path.strip_prefix(dir)
            .is_ok_and(|below| starts_with_folded(below, &self.at.missing))
    }
}

// A directory above the resolved `path` that shares its identity with one of `held`,
// where `path` would be in that one if the two were one directory.
//
// Resolving links does not unify a firmlink or a bind mount with what it aliases, nor
// two spellings of one directory on every case-insensitive volume, so a shared identity
// can mean one directory. It can also be a coincidence, on a volume whose inode numbers
// are not stable, so it is grounds to refuse and not to say where the target is.
fn sharing_identity<'a, F: FileSystem + ?Sized>(
    fs: &F,
    path: &Path,
    held: impl Iterator<Item = &'a Held> + Clone,
) -> Option<Unplaced> {
    path.ancestors().find_map(|dir| {
        let identity = fs.identity(dir).ok()?;
        let held = held
            .clone()
            .find(|held| held.identity == identity && held.holds_from(dir, path))?;
        Some(Unplaced::SameIdentity {
            above_target: dir.to_path_buf(),
            repository: held.at.base.clone(),
        })
    })
}

impl RepositoryDirectories {
    /// Where a file written at `target` would land, and whether a push could then
    /// publish it.
    ///
    /// Anywhere in the package or dotfiles directory is inside. Elsewhere in the work
    /// tree, a target is outside when git ignores and does not track both it and the
    /// temporary file a write puts beside it.
    ///
    /// Follows every link above the target and not one at the target itself,
    /// which a secret write replaces. Directories that do not exist yet are taken
    /// to be created where the target names them.
    pub fn locate<F: FileSystem + ?Sized>(&self, fs: &F, target: &TargetPath) -> RepositoryPlace {
        let path = target.path();
        let (Some(spelled), Some(name)) = (path.parent(), path.file_name()) else {
            return RepositoryPlace::Outside;
        };
        // Resolved on every call, never kept for a run: a directory missing at the
        // start can exist by a later write, and then has an identity to compare.
        let (parent, held) = match resolved(fs, spelled)
            .and_then(|parent| self.held(fs).map(|held| (parent.path(), held)))
        {
            Ok(both) => both,
            Err(error) => return RepositoryPlace::Unknown(Unplaced::Unresolved(error)),
        };
        let resolved = parent.join(name);
        let holding: Vec<&Held> = held.iter().filter(|held| held.holds(&parent)).collect();
        let Some(widest) = holding.first() else {
            return sharing_identity(fs, &parent, held.iter())
                .map_or(RepositoryPlace::Outside, RepositoryPlace::Unknown);
        };
        // Git's ignore rules do not excuse the package and dotfiles directories. What
        // selfie finds there it reads back as a spec or a source, so a credential could
        // replace its own template, or be copied to another target in the clear.
        let only_in_tree = holding
            .iter()
            .all(|held| held.part == RepositoryPart::WorkTree);
        if only_in_tree {
            // A write holds the credential in a temporary file beside the target until
            // the rename, and one that is killed leaves that file behind. A push or a
            // `git add` that finds it would publish it, so it has to be ignored too. The
            // `X`s stand for its random characters.
            let temporary = parent.join(format!("{TEMPORARY_PREFIX}XXXXXX"));
            let tree = &widest.at.base;
            let could_commit = fs
                .git_could_commit(tree, &resolved)
                .and_then(|target| Ok(target || fs.git_could_commit(tree, &temporary)?));
            match could_commit {
                Ok(true) => {}
                Ok(false) => {
                    let directories = held
                        .iter()
                        .filter(|held| held.part != RepositoryPart::WorkTree);
                    return sharing_identity(fs, &parent, directories)
                        .map_or(RepositoryPlace::Outside, RepositoryPlace::Unknown);
                }
                Err(error) => return RepositoryPlace::Unknown(Unplaced::Unresolved(error)),
            }
        }
        let remedy = if self.enters_by_link(fs, spelled, widest) {
            Remedy::ReplaceLink
        } else if only_in_tree {
            Remedy::IgnoreOrMovePackages
        } else {
            // Moving the packages would take this target along, or leave it in the
            // dotfiles directory.
            Remedy::MoveTarget
        };
        // The narrowest is named, since for a target in the package or dotfiles
        // directory that is the reason, whatever git ignores.
        let named = holding.last().unwrap_or(widest);
        RepositoryPlace::Inside(InRepository {
            target: path.to_path_buf(),
            resolved,
            part: named.part,
            directory: named.at.path(),
            remedy,
        })
    }

    // Whether a symlink takes the path into `held`, so that replacing the link would
    // take it out again. The link can point at `held` itself or below it. One that
    // the configured directories are spelled through as well, such as a home
    // directory that is a link, does not count: the repository is behind it too.
    fn enters_by_link<F: FileSystem + ?Sized>(&self, fs: &F, spelled: &Path, held: &Held) -> bool {
        spelled
            .ancestors()
            .take_while(|dir| resolved(fs, dir).is_ok_and(|dir| held.holds(&dir.path())))
            .last()
            .is_some_and(|entry| {
                fs.is_symlink(entry)
                    && ![&self.packages, &self.dotfiles]
                        .iter()
                        .any(|configured| configured.starts_with(entry))
            })
    }

    // Where a target may be refused. The whole work tree counts because a push can
    // commit a path anywhere in it that git does not ignore. This may narrow to the two
    // directories once sync commits nothing outside them.
    fn held<F: FileSystem + ?Sized>(&self, fs: &F) -> Result<Vec<Held>, FileSystemError> {
        let packages = resolved(fs, &self.packages)?;
        let dotfiles = resolved(fs, &self.dotfiles)?;
        // Sync commits only to the work tree around the package directory. One around
        // the dotfiles directory alone does not count: that directory defaults to the
        // packages' sibling, so in a home directory that is a work tree it would make
        // moving the packages out no remedy at all.
        let tree = fs.git_work_tree(&packages.base)?.map(|base| {
            let missing = PathBuf::new();
            (RepositoryPart::WorkTree, Resolved { base, missing })
        });
        // The work tree first, which `locate` relies on: it holds the package directory.
        tree.into_iter()
            .chain([
                (RepositoryPart::Packages, packages),
                (RepositoryPart::Dotfiles, dotfiles),
            ])
            .map(|(part, at)| Held::of(fs, part, at))
            .collect()
    }
}

// A path with every link resolved as far down as it exists, and the rest of it.
struct Resolved {
    base: PathBuf,
    missing: PathBuf,
}

impl Resolved {
    // Joining an empty path would add a trailing slash.
    fn path(&self) -> PathBuf {
        if self.missing.as_os_str().is_empty() {
            self.base.clone()
        } else {
            self.base.join(&self.missing)
        }
    }
}

// Whether `path` starts with the components of `prefix`, ignoring case and Unicode
// normalization. By full case folding, since no pair of case conversions matches every
// spelling: `\u{1e9e}` lowercases to `\u{df}`, which folds to `ss`.
fn starts_with_folded(path: &Path, prefix: &Path) -> bool {
    let same = |a: Component<'_>, b: Component<'_>| {
        let [a, b] = [a, b].map(|part| part.as_os_str().to_string_lossy().into_owned());
        caseless::canonical_caseless_match_str(&a, &b)
    };
    let mut parts = path.components();
    prefix
        .components()
        .all(|wanted| parts.next().is_some_and(|part| same(part, wanted)))
}

// The resolved `path`, or an error that names it.
fn canonical<F: FileSystem + ?Sized>(fs: &F, path: &Path) -> Result<PathBuf, FileSystemError> {
    fs.canonicalize(path).map_err(|error| match error {
        FileSystemError::IoError(failure) if failure.path().is_none() => {
            FileSystemError::IoError(IoFailure::at(path, failure.into_error()))
        }
        error => error,
    })
}

// A missing directory below a link still lands wherever the link points once a write
// creates it, so failing to resolve the whole path must not read as "elsewhere". A
// link whose destination is gone is such a failure, not a missing directory: where it
// points is somewhere else.
fn resolved<F: FileSystem + ?Sized>(fs: &F, path: &Path) -> Result<Resolved, FileSystemError> {
    for ancestor in path.ancestors() {
        match fs.directory_state(ancestor) {
            DirectoryState::Directory | DirectoryState::Unlistable(_) => {
                return Ok(Resolved {
                    base: canonical(fs, ancestor)?,
                    missing: path
                        .strip_prefix(ancestor)
                        .unwrap_or(Path::new(""))
                        .to_path_buf(),
                });
            }
            DirectoryState::Absent(AbsentReason::DanglingSymlink { .. }) => {
                canonical(fs, ancestor)?;
            }
            DirectoryState::Absent(_) => {}
            DirectoryState::Unknown(error) => {
                return Err(FileSystemError::IoError(IoFailure::at(ancestor, error)));
            }
        }
    }
    Ok(Resolved {
        base: path.to_path_buf(),
        missing: PathBuf::new(),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::{
        fs::{MockFileSystem, RealFileSystem, target::repository_path},
        git::{GitSyncProvider as _, GixGitAdapter},
        parts::Part,
    };

    // A home and a repository beside it, with the package directory inside.
    struct Fixture {
        root: TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempdir().unwrap();
            fs::create_dir_all(root.path().join("repo/packages/foo")).unwrap();
            fs::create_dir_all(root.path().join("home/.config")).unwrap();
            Self { root }
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.root.path().join(relative)
        }

        fn git_init(&self, relative: &str) {
            self.git_directory(&format!("{relative}/.git"));
        }

        // The least gix takes for a repository.
        fn git_directory(&self, relative: &str) {
            let git = self.path(relative);
            fs::create_dir_all(git.join("objects")).unwrap();
            fs::create_dir_all(git.join("refs")).unwrap();
            fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        }

        fn locate(&self, target: &str) -> RepositoryPlace {
            self.locate_from("repo/packages", "repo/dotfiles", target)
        }

        fn locate_from(&self, packages: &str, dotfiles: &str, target: &str) -> RepositoryPlace {
            let directories = RepositoryDirectories {
                packages: self.path(packages),
                dotfiles: self.path(dotfiles),
            };
            directories.locate(&RealFileSystem, &repository_path(&self.path(target)))
        }

        fn real(&self, relative: &str) -> PathBuf {
            self.root.path().canonicalize().unwrap().join(relative)
        }
    }

    #[track_caller]
    fn inside(place: RepositoryPlace) -> InRepository {
        match place {
            RepositoryPlace::Inside(found) => found,
            other => panic!("expected a target in the repository, got {other:?}"),
        }
    }

    #[track_caller]
    fn assert_outside(place: RepositoryPlace) {
        assert!(matches!(place, RepositoryPlace::Outside), "{place:?}");
    }

    #[test]
    fn a_target_below_a_link_into_the_packages_is_inside() {
        let fixture = Fixture::new();
        symlink(
            fixture.path("repo/packages/foo"),
            fixture.path("home/.config/foo"),
        )
        .unwrap();

        let found = inside(fixture.locate("home/.config/foo/token"));
        assert_eq!(found.part, RepositoryPart::Packages);
        assert_eq!(found.resolved, fixture.real("repo/packages/foo/token"));
        assert!(found.remedy().contains("symlink"));

        assert_outside(fixture.locate("home/.config/bar/token"));
    }

    // A write creates the missing directories below the link, in the repository.
    #[test]
    fn a_missing_directory_below_the_link_is_inside() {
        let fixture = Fixture::new();
        symlink(
            fixture.path("repo/packages/foo"),
            fixture.path("home/.config/foo"),
        )
        .unwrap();

        let found = inside(fixture.locate("home/.config/foo/a/b/token"));
        assert_eq!(found.resolved, fixture.real("repo/packages/foo/a/b/token"));
    }

    // The dotfiles directory does not exist in this fixture, and a write would
    // create it.
    #[test]
    fn a_target_in_a_missing_dotfiles_directory_is_inside() {
        let fixture = Fixture::new();
        let found = inside(fixture.locate("repo/dotfiles/x/token"));
        assert_eq!(found.part, RepositoryPart::Dotfiles);
    }

    // The rest of the work tree counts. A target in the package or dotfiles directory
    // is refused for being there, so the refusal names that directory.
    #[test]
    fn the_whole_work_tree_is_inside() {
        let fixture = Fixture::new();
        assert_outside(fixture.locate("repo/elsewhere/token"));

        fixture.git_init("repo");
        // Moving the packages helps only a target in neither directory.
        for (target, part, directory, remedy) in [
            (
                "repo/elsewhere/token",
                RepositoryPart::WorkTree,
                "repo",
                Remedy::IgnoreOrMovePackages,
            ),
            (
                "repo/packages/foo/token",
                RepositoryPart::Packages,
                "repo/packages",
                Remedy::MoveTarget,
            ),
            (
                "repo/dotfiles/token",
                RepositoryPart::Dotfiles,
                "repo/dotfiles",
                Remedy::MoveTarget,
            ),
        ] {
            let found = inside(fixture.locate(target));
            assert_eq!(found.part, part, "{target}");
            assert_eq!(found.directory, fixture.real(directory), "{target}");
            assert_eq!(found.remedy, remedy, "{target}");
        }
        assert_outside(fixture.locate("home/.config/token"));
    }

    // Following the link gives the held directory itself, so nothing about the
    // resolved path says a link was crossed.
    #[test]
    fn a_link_to_the_held_directory_itself_gets_the_link_remedy() {
        let fixture = Fixture::new();
        fixture.git_init("repo");
        symlink(fixture.path("repo"), fixture.path("home/dots")).unwrap();
        let found = inside(fixture.locate("home/dots/token"));
        assert_eq!(found.part, RepositoryPart::WorkTree);
        assert!(found.remedy().contains("symlink"), "{}", found.remedy());

        let fixture = Fixture::new();
        symlink(
            fixture.path("repo/packages"),
            fixture.path("home/.config/foo"),
        )
        .unwrap();
        let found = inside(fixture.locate("home/.config/foo/new/token"));
        assert_eq!(found.part, RepositoryPart::Packages);
        assert!(found.remedy().contains("symlink"), "{}", found.remedy());
    }

    // The packages are behind the same link as the target, so replacing it would not
    // part the two.
    #[test]
    fn a_link_the_packages_are_behind_too_does_not_get_the_link_remedy() {
        let fixture = Fixture::new();
        fixture.git_init("home");
        fs::create_dir_all(fixture.path("home/packages")).unwrap();
        symlink(fixture.path("home"), fixture.path("alias")).unwrap();

        let found =
            inside(fixture.locate_from("alias/packages", "alias/dotfiles", "alias/.config/token"));
        assert!(
            found.remedy().contains("of their own"),
            "{}",
            found.remedy()
        );
    }

    // The packages are in `outer/inner`, `outer` is a repository, and `inner` holds
    // each shape a `.git` can have. The work tree has to be the one sync publishes: a
    // `.git` that is no repository is passed over, and the repository around it is
    // the one a target must stay out of.
    #[test]
    fn the_work_tree_is_the_one_sync_commits_to() {
        type Shape = fn(&Fixture);
        let shapes: [(&str, Shape, Option<&str>); 8] = [
            ("no .git", |_| {}, Some("outer")),
            (
                "a .git directory with only a HEAD",
                |it| {
                    fs::create_dir(it.path("outer/inner/.git")).unwrap();
                    fs::write(it.path("outer/inner/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
                },
                Some("outer"),
            ),
            (
                "an empty .git directory",
                |it| fs::create_dir(it.path("outer/inner/.git")).unwrap(),
                Some("outer"),
            ),
            (
                "a .git file naming a directory that is gone",
                |it| fs::write(it.path("outer/inner/.git"), "gitdir: /gone/x\n").unwrap(),
                Some("outer"),
            ),
            (
                "a repository",
                |it| it.git_init("outer/inner"),
                Some("outer/inner"),
            ),
            (
                "a submodule",
                |it| {
                    it.git_directory("outer/.git/modules/inner");
                    fs::write(
                        it.path("outer/inner/.git"),
                        "gitdir: ../.git/modules/inner\n",
                    )
                    .unwrap();
                },
                Some("outer/inner"),
            ),
            (
                "a linked work tree",
                |it| {
                    let private = it.path("outer/.git/worktrees/inner");
                    fs::create_dir_all(&private).unwrap();
                    fs::write(private.join("HEAD"), "ref: refs/heads/other\n").unwrap();
                    fs::write(private.join("commondir"), "../..\n").unwrap();
                    let file = it.path("outer/inner/.git");
                    fs::write(private.join("gitdir"), format!("{}\n", file.display())).unwrap();
                    fs::write(&file, format!("gitdir: {}\n", private.display())).unwrap();
                },
                Some("outer/inner"),
            ),
            // Sync refuses a bare repository, so nothing is published.
            (
                "a bare repository",
                |it| it.git_directory("outer/inner"),
                None,
            ),
        ];
        for (name, shape, expected) in shapes {
            let fixture = Fixture::new();
            fs::create_dir_all(fixture.path("outer/inner/packages")).unwrap();
            fixture.git_init("outer");
            shape(&fixture);

            let expected = expected.map(|dir| fixture.real(dir));
            let packages = fixture.path("outer/inner/packages");
            assert_eq!(
                RealFileSystem.git_work_tree(&packages).unwrap(),
                expected,
                "{name}"
            );
            assert_eq!(
                GixGitAdapter::isolated()
                    .discover_repo(&packages)
                    .ok()
                    .map(|repo| repo.root),
                expected,
                "{name}: sync"
            );
            let place = fixture.locate_from(
                "outer/inner/packages",
                "outer/inner/dotfiles",
                "outer/token",
            );
            if expected == Some(fixture.real("outer")) {
                assert_eq!(inside(place).directory, fixture.real("outer"), "{name}");
            } else {
                assert_outside(place);
            }
        }
    }

    // The home directory is a work tree, and the packages are in a repository of
    // their own inside it, as the refusal advises. The dotfiles directory is then
    // their sibling, in the home directory's work tree, which sync never commits to.
    #[test]
    fn the_work_tree_around_only_the_dotfiles_directory_does_not_count() {
        let fixture = Fixture::new();
        fixture.git_init("home");
        fixture.git_init("home/selfie-packages");
        let locate =
            |target: &str| fixture.locate_from("home/selfie-packages", "home/dotfiles", target);

        assert_outside(locate("home/.config/foo/token"));
        // Both directories themselves still count.
        assert_eq!(
            inside(locate("home/dotfiles/token")).part,
            RepositoryPart::Dotfiles
        );
        assert_eq!(
            inside(locate("home/selfie-packages/token")).part,
            RepositoryPart::Packages
        );
    }

    // Whether git would publish the path decides, whatever part of it exists yet.
    #[test]
    fn an_ignored_path_in_the_work_tree_is_outside() {
        let git_says = |rules: &[(&str, &str)], target: &str| {
            let fixture = Fixture::new();
            fixture.git_init("repo");
            fs::create_dir_all(fixture.path("repo/etc")).unwrap();
            fs::create_dir_all(fixture.path("repo/.git/info")).unwrap();
            for (file, text) in rules {
                fs::write(fixture.path(file), text).unwrap();
            }
            fixture.locate(target)
        };
        let ignore = "repo/.gitignore";
        for (rules, target) in [
            (&[(ignore, "token\n.selfie-*\n")][..], "repo/etc/token"),
            (&[(ignore, "/etc/new/\n")], "repo/etc/new/deep/token"),
            (&[("repo/etc/.gitignore", "*\n")], "repo/etc/token"),
            (
                &[("repo/.git/info/exclude", "token\n.selfie-*\n")],
                "repo/etc/token",
            ),
        ] {
            let place = git_says(rules, target);
            assert!(
                matches!(place, RepositoryPlace::Outside),
                "{rules:?}: {place:?}"
            );
        }
        for (rules, target) in [
            (&[][..], "repo/etc/token"),
            // The temporary file a write puts beside the target is not ignored.
            (&[(ignore, "token\n")], "repo/etc/token"),
            (&[(ignore, "*\n!token\n")], "repo/token"),
            (
                &[
                    (ignore, "token\n.selfie-*\n"),
                    ("repo/etc/.gitignore", "!token\n"),
                ],
                "repo/etc/token",
            ),
            // A pattern for a directory does not match the file.
            (&[(ignore, "token/\n.selfie-*\n")], "repo/etc/token"),
        ] {
            assert_eq!(
                inside(git_says(rules, target)).part,
                RepositoryPart::WorkTree,
                "{rules:?}"
            );
        }
    }

    // Git matches its rules against the precomposed name or the name as it is,
    // depending on its settings, so a rule has to cover both.
    #[test]
    fn a_target_is_ignored_only_in_every_spelling_git_may_use() {
        let (composed, decomposed) = ("\u{e9}", "e\u{301}");
        for (pattern, target, outside) in [
            (composed.to_owned(), composed, true),
            (format!("{composed}\n{decomposed}"), decomposed, true),
            (decomposed.to_owned(), decomposed, false),
            (composed.to_owned(), decomposed, false),
            (decomposed.to_owned(), composed, false),
        ] {
            let fixture = Fixture::new();
            fixture.git_init("repo");
            let rules = format!("{pattern}\n.selfie-*\n");
            fs::write(fixture.path("repo/.gitignore"), rules).unwrap();
            let place = fixture.locate(&format!("repo/{target}"));
            assert_eq!(
                matches!(place, RepositoryPlace::Outside),
                outside,
                "{pattern:?} {target:?}: {place:?}"
            );
        }
    }

    // A file the index holds is committed whatever the rules say, and a volume can take
    // it for the target when the names differ only in normalization or case.
    #[test]
    fn a_target_tracked_under_another_spelling_is_inside() {
        let (composed, decomposed) = ("\u{e9}", "e\u{301}");
        for (tracked, target) in [
            (composed, composed),
            (composed, decomposed),
            (decomposed, composed),
            ("TOKEN", "token"),
        ] {
            let fixture = Fixture::new();
            fixture.git_init("repo");
            fs::write(fixture.path("repo/.gitignore"), "*\n").unwrap();
            assert_outside(fixture.locate(&format!("repo/{target}")));
            fs::write(fixture.path("repo").join(tracked), "").unwrap();
            // Without this, git on macOS records the composed name for either.
            let added = test_common::isolated_git()
                .current_dir(fixture.path("repo"))
                .args(["-c", "core.precomposeUnicode=false", "add", "--force", "--"])
                .arg(tracked)
                .status()
                .unwrap();
            assert!(added.success(), "{tracked:?}");
            assert_eq!(
                inside(fixture.locate(&format!("repo/{target}"))).part,
                RepositoryPart::WorkTree,
                "{tracked:?} {target:?}"
            );
        }
    }

    // Selfie reads these two directories back, so ignoring them in git is not enough.
    #[test]
    fn an_ignored_path_in_the_configured_directories_is_inside() {
        let fixture = Fixture::new();
        fixture.git_init("repo");
        fs::write(fixture.path("repo/.gitignore"), "token\n.selfie-*\n").unwrap();
        assert_outside(fixture.locate("repo/token"));
        for (target, part) in [
            ("repo/packages/foo/token", RepositoryPart::Packages),
            ("repo/dotfiles/token", RepositoryPart::Dotfiles),
        ] {
            assert_eq!(inside(fixture.locate(target)).part, part);
        }
    }

    // The ignore rules cannot be read, or the index cannot.
    #[test]
    fn an_ignore_state_that_cannot_be_read_is_unknown() {
        for (file, text) in [("repo/.gitignore", None), ("repo/.git/index", Some("junk"))] {
            let fixture = Fixture::new();
            fixture.git_init("repo");
            match text {
                Some(text) => fs::write(fixture.path(file), text).unwrap(),
                None => {
                    use std::os::unix::fs::PermissionsExt as _;
                    fs::write(fixture.path(file), "token\n").unwrap();
                    let unreadable = fs::Permissions::from_mode(0o000);
                    fs::set_permissions(fixture.path(file), unreadable).unwrap();
                }
            }
            let place = fixture.locate("repo/token");
            assert!(
                matches!(place, RepositoryPlace::Unknown(Unplaced::Unresolved(_))),
                "{file}: {place:?}"
            );
        }
    }

    // An ignored path is let through only once nothing says it may be in the package
    // directory by another name.
    #[test]
    fn an_ignored_path_sharing_the_packages_identity_is_unknown() {
        let fixture = Fixture::new();
        fixture.git_init("repo");
        fs::write(fixture.path("repo/.gitignore"), "alias/\n").unwrap();
        fs::create_dir(fixture.path("repo/alias")).unwrap();
        assert_outside(fixture.locate("repo/alias/token"));

        let mut filesystem = MockFileSystem::new();
        let shared = RealFileSystem
            .identity(&fixture.path("repo/packages"))
            .unwrap();
        let alias = fixture.real("repo/alias");
        filesystem
            .expect_identity()
            .withf(move |path| path == alias)
            .returning(move |_| Ok(shared));
        forward_the_rest(&mut filesystem);
        let directories = RepositoryDirectories {
            packages: fixture.path("repo/packages"),
            dotfiles: fixture.path("repo/dotfiles"),
        };
        let target = repository_path(&fixture.path("repo/alias/token"));
        let place = directories.locate(&filesystem, &target);
        assert!(
            matches!(
                place,
                RepositoryPlace::Unknown(Unplaced::SameIdentity { .. })
            ),
            "{place:?}"
        );
    }

    // The target names the real directory by another route, so comparing the
    // configured spelling would find nothing.
    #[test]
    fn a_configured_directory_that_fails_to_resolve_is_unknown() {
        for failing in ["repo/packages", "repo/dotfiles"] {
            let fixture = Fixture::new();
            fs::create_dir(fixture.path("repo/dotfiles")).unwrap();
            let mut filesystem = MockFileSystem::new();
            let refused = fixture.path(failing);
            filesystem
                .expect_canonicalize()
                .withf(move |path| path == refused)
                .returning(|_| {
                    let error = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
                    Err(FileSystemError::IoError(error.into()))
                });
            forward_the_rest(&mut filesystem);
            let directories = RepositoryDirectories {
                packages: fixture.path("repo/packages"),
                dotfiles: fixture.path("repo/dotfiles"),
            };
            let target = repository_path(&fixture.path("home/.config/token"));
            match directories.locate(&filesystem, &target) {
                RepositoryPlace::Unknown(error) => {
                    assert!(error.to_string().contains(failing), "{error}");
                }
                other => panic!("{failing}: {other:?}"),
            }
        }
    }

    // A dangling link is there, so it is not a directory yet to be made. Making its
    // destination later puts a target spelled that way in the dotfiles directory.
    #[test]
    fn a_configured_directory_that_is_a_dangling_link_is_unknown() {
        let fixture = Fixture::new();
        symlink(fixture.path("home/later"), fixture.path("repo/dotfiles")).unwrap();
        let place = fixture.locate("home/later/token");
        assert!(matches!(place, RepositoryPlace::Unknown(_)), "{place:?}");
    }

    // A repository is there and what it holds is unknown, so every target might be in
    // it.
    #[test]
    fn a_repository_that_cannot_be_opened_is_unknown() {
        let fixture = Fixture::new();
        fixture.git_init("repo");
        fs::write(fixture.path("repo/.git/config"), "[core\n").unwrap();
        let place = fixture.locate("home/.config/token");
        let RepositoryPlace::Unknown(why) = place else {
            panic!("{place:?}");
        };
        // What git said about it is git's text in the sentence, not selfie's words.
        let parts = why.parts();
        let foreign: Vec<_> = parts
            .into_iter()
            .filter_map(|part| match part {
                Part::Foreign(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(foreign.len(), 1, "{parts:?}");
        assert!(foreign[0].contains("configuration"), "{foreign:?}");
    }

    // The dotfiles directory is missing, so it has no identity to compare. A
    // case-insensitive volume would create all of these in it: another case, the
    // accent as one character or two, and letters whose full case folding is several.
    #[test]
    fn another_spelling_of_a_missing_directory_is_inside() {
        let fixture = Fixture::new();
        let locate =
            |dotfiles: &str, target: &str| fixture.locate_from("repo/packages", dotfiles, target);
        for (dotfiles, target) in [
            ("repo/dotfiles", "repo/DotFiles/x/token"),
            ("repo/new/dotfiles", "repo/NEW/Dotfiles/token"),
            ("repo/caf\u{e9}", "repo/CAFE\u{301}/token"),
            ("repo/stra\u{df}e", "repo/STRASSE/token"),
            ("repo/stra\u{df}e", "repo/STRA\u{1e9e}E/token"),
            ("repo/o\u{fb03}ce", "repo/OFFICE/token"),
        ] {
            let found = inside(locate(dotfiles, target));
            assert_eq!(found.part, RepositoryPart::Dotfiles, "{target}");
        }
        assert_outside(locate("repo/dotfiles", "repo/dotfiles2/token"));
        assert_outside(locate("repo/new/dotfiles", "repo/new/token"));
    }

    // The configured path is a link and the target names the real directory, so
    // neither spelling is a prefix of the other.
    #[test]
    fn a_repository_configured_through_a_link_holds_its_real_paths() {
        let fixture = Fixture::new();
        symlink(fixture.path("repo"), fixture.path("home/dots")).unwrap();

        for target in ["repo/packages/foo/token", "home/dots/packages/foo/token"] {
            inside(fixture.locate_from("home/dots/packages", "home/dots/dotfiles", target));
        }
    }

    // On a case-sensitive volume the other spelling is another directory, so there
    // is nothing to compare.
    #[test]
    fn another_capitalization_of_the_repository_is_inside() {
        let fixture = Fixture::new();
        if !fixture.path("REPO").exists() {
            return;
        }
        inside(fixture.locate("REPO/Packages/foo/token"));
        inside(fixture.locate_from("REPO/Packages", "repo/dotfiles", "repo/packages/foo/token"));
    }

    // The `/System/Volumes/Data` firmlink on macOS aliases a directory in a way that
    // resolving links does not undo, so only identity says the two may be one.
    #[test]
    fn a_target_reached_through_a_firmlink_is_not_outside() {
        let fixture = Fixture::new();
        let real = fixture.real("repo/packages/foo");
        let alias = Path::new("/System/Volumes/Data").join(real.strip_prefix("/").unwrap());
        if !alias
            .canonicalize()
            .is_ok_and(|resolved| !resolved.starts_with(&real))
        {
            eprintln!(
                "SKIPPED a_target_reached_through_a_firmlink_is_not_outside: this system has no \
                 firmlink that resolving links leaves apart"
            );
            return;
        }
        symlink(&alias, fixture.path("home/.config/foo")).unwrap();
        let place = fixture.locate("home/.config/foo/token");
        assert!(
            matches!(
                place,
                RepositoryPlace::Unknown(Unplaced::SameIdentity { .. })
            ),
            "{place:?}"
        );
    }

    // Everything `mock` does not already answer, asked of the real file system.
    fn forward_the_rest(mock: &mut MockFileSystem) {
        mock.expect_directory_state()
            .returning(|path| RealFileSystem.directory_state(path));
        mock.expect_identity()
            .returning(|path| RealFileSystem.identity(path));
        mock.expect_git_work_tree()
            .returning(|path| RealFileSystem.git_work_tree(path));
        mock.expect_git_could_commit()
            .returning(|tree, file| RealFileSystem.git_could_commit(tree, file));
        mock.expect_canonicalize()
            .returning(|path| RealFileSystem.canonicalize(path));
        mock.expect_is_symlink()
            .returning(|path| RealFileSystem.is_symlink(path));
    }

    // Some FUSE and network volumes give two directories one identity. The target is
    // still refused, without claiming it is in a repository it is nowhere near.
    #[test]
    fn a_directory_sharing_only_an_identity_is_unknown() {
        let fixture = Fixture::new();
        let (config, packages) = (fixture.real("home/.config"), fixture.real("repo/packages"));
        let mut filesystem = MockFileSystem::new();
        let shared = RealFileSystem.identity(&packages).unwrap();
        let colliding = config.clone();
        filesystem
            .expect_identity()
            .withf(move |path| path == colliding)
            .returning(move |_| Ok(shared));
        forward_the_rest(&mut filesystem);
        let directories = RepositoryDirectories {
            packages: packages.clone(),
            dotfiles: fixture.path("repo/dotfiles"),
        };
        let locate =
            |target: &str| directories.locate(&filesystem, &repository_path(&fixture.path(target)));

        match locate("home/.config/foo/token") {
            RepositoryPlace::Unknown(why) => assert_eq!(
                why.to_string(),
                format!(
                    "'{}' and '{}' could not be told apart on this volume, which reports the \
                     same device and inode number for both",
                    config.display(),
                    packages.display()
                )
            ),
            other => panic!("{other:?}"),
        }
        // The paths settle these two, whatever the identities say.
        inside(locate("repo/packages/foo/token"));
        assert_outside(locate("home/token"));
    }

    // A link at the target is replaced, so where it points does not matter.
    #[test]
    fn a_link_at_the_target_itself_is_not_followed() {
        let fixture = Fixture::new();
        fs::write(fixture.path("repo/packages/foo/token"), "x").unwrap();
        symlink(
            fixture.path("repo/packages/foo/token"),
            fixture.path("home/token"),
        )
        .unwrap();
        assert_outside(fixture.locate("home/token"));
    }

    #[test]
    fn a_directory_that_cannot_be_resolved_is_unknown() {
        let fixture = Fixture::new();
        symlink(fixture.path("home/loop"), fixture.path("home/loop")).unwrap();
        let place = fixture.locate("home/loop/token");
        assert!(matches!(place, RepositoryPlace::Unknown(_)), "{place:?}");
    }
}
