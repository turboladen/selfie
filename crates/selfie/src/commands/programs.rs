//! Finds every copy of a program in the folders a login shell searches.

use std::path::{Path, PathBuf};

/// One copy of a program on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramCopy {
    /// The file itself, every link followed.
    pub file: PathBuf,
    /// Each path it was found at, in the order the folders are searched.
    pub links: Vec<PathBuf>,
    /// Whether Homebrew has it and leaves it out of its shared folder, and it was
    /// found nowhere else.
    pub unlinked: bool,
}

/// Prints the login shell's `PATH`. `env` finds `printenv`, so an alias or a
/// function of that name does not run.
pub(super) const PRINT_PATH: &str = "/usr/bin/env printenv PATH";

/// Where Homebrew installs: on Apple silicon, on an Intel Mac and on Linux.
pub(super) const HOMEBREW: [&str; 3] =
    ["/opt/homebrew", "/usr/local", "/home/linuxbrew/.linuxbrew"];

/// Where installers put programs, under the home directory. A folder missing
/// from `PATH` can still hold a second copy.
const HOME_FOLDERS: [&str; 4] = [".cargo/bin", ".bun/bin", ".local/bin", "go/bin"];

/// The folders to search: those of `path`, a `PATH` value, then the usual
/// install folders, each once. A relative folder is left out, since it names a
/// different place in each directory.
pub(super) fn folders(path: &str, home: Option<&Path>) -> Vec<PathBuf> {
    let usual = HOMEBREW.map(|prefix| Path::new(prefix).join("bin"));
    let under_home = home
        .into_iter()
        .flat_map(|home| HOME_FOLDERS.map(|folder| home.join(folder)));
    let mut folders: Vec<PathBuf> = Vec::new();
    for folder in std::env::split_paths(path).chain(usual).chain(under_home) {
        if folder.is_absolute() && !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    folders
}

/// The program folders of the formulas Homebrew has under `prefix` and does not
/// link into its shared one.
pub(super) fn unlinked_folders(prefix: &Path) -> Vec<PathBuf> {
    let Ok(formulas) = prefix.join("opt").read_dir() else {
        return Vec::new();
    };
    let linked = prefix.join("var/homebrew/linked");
    let mut folders: Vec<PathBuf> = formulas
        .flatten()
        .filter(|formula| !linked.join(formula.file_name()).exists())
        .map(|formula| formula.path().join("bin"))
        .collect();
    folders.sort_unstable();
    folders
}

/// Every copy of `program` in `folders`, then in `unlinked`: each executable
/// file once, with the paths that lead to it.
pub(super) fn copies(program: &str, folders: &[PathBuf], unlinked: &[PathBuf]) -> Vec<ProgramCopy> {
    let mut copies: Vec<ProgramCopy> = Vec::new();
    let places = folders
        .iter()
        .map(|folder| (folder, false))
        .chain(unlinked.iter().map(|folder| (folder, true)));
    for (folder, unlinked) in places {
        let link = folder.join(program);
        if !is_executable(&link) {
            continue;
        }
        let Ok(file) = link.canonicalize() else {
            continue;
        };
        match copies.iter_mut().find(|copy| copy.file == file) {
            Some(copy) => copy.links.push(link),
            None => copies.push(ProgramCopy {
                file,
                links: vec![link],
                unlinked,
            }),
        }
    }
    copies
}

// Whether this user can run it, as a shell decides which copies to skip.
fn is_executable(path: &Path) -> bool {
    path.is_file() && nix::unistd::access(path, nix::unistd::AccessFlags::X_OK).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    fn file(path: &Path, mode: u32) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn each_file_is_one_copy_with_every_path_to_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let [a, b, c] = ["a", "b", "c"].map(|folder| root.join(folder));
        file(&root.join("real/rg"), 0o755);
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        symlink(root.join("real/rg"), a.join("rg")).unwrap();
        symlink(root.join("real/rg"), b.join("rg")).unwrap();
        file(&c.join("rg"), 0o755);

        assert_eq!(
            copies("rg", &[a.clone(), b.clone()], &[b.clone(), c.clone()]),
            [
                ProgramCopy {
                    file: root.join("real/rg"),
                    links: vec![a.join("rg"), b.join("rg"), b.join("rg")],
                    unlinked: false,
                },
                ProgramCopy {
                    file: c.join("rg"),
                    links: vec![c.join("rg")],
                    unlinked: true,
                },
            ]
        );
    }

    #[test]
    fn only_an_executable_file_is_a_copy() {
        let temp = tempfile::tempdir().unwrap();
        let [plain, folder, dangling, empty] =
            ["plain", "folder", "dangling", "empty"].map(|name| temp.path().join(name));
        file(&plain.join("rg"), 0o644);
        std::fs::create_dir_all(folder.join("rg")).unwrap();
        std::fs::create_dir_all(&dangling).unwrap();
        symlink("/nowhere/rg", dangling.join("rg")).unwrap();
        std::fs::create_dir_all(&empty).unwrap();

        assert_eq!(copies("rg", &[plain, folder, dangling, empty], &[]), []);
    }

    #[test]
    fn only_a_formula_homebrew_does_not_link_has_an_unlinked_folder() {
        let temp = tempfile::tempdir().unwrap();
        let prefix = temp.path();
        for folder in ["opt/curl", "opt/jq", "var/homebrew/linked/jq"] {
            std::fs::create_dir_all(prefix.join(folder)).unwrap();
        }

        assert_eq!(unlinked_folders(prefix), [prefix.join("opt/curl/bin")]);
        assert_eq!(
            unlinked_folders(&prefix.join("missing")),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn the_usual_folders_follow_path_and_none_repeats() {
        let found = folders("/x:.:/usr/local/bin:/x:", Some(Path::new("/home/u")));
        assert_eq!(
            found,
            [
                "/x",
                "/usr/local/bin",
                "/opt/homebrew/bin",
                "/home/linuxbrew/.linuxbrew/bin",
                "/home/u/.cargo/bin",
                "/home/u/.bun/bin",
                "/home/u/.local/bin",
                "/home/u/go/bin",
            ]
            .map(PathBuf::from)
        );
    }
}
