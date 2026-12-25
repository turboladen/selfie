//! This module gives tests a git adapter, a `git` command and repositories that
//! read none of the developer's git configuration.

use std::path::Path;

use selfie::git::GixGitAdapter;

/// A [`GixGitAdapter`] that reads only each repository's own git
/// configuration, so a test repository picks up none of the developer's
/// global or system settings: hooks, includes, excludes, identity or signing.
///
/// Tests outside the `selfie` crate take their git adapter from here.
#[must_use]
#[expect(
    clippy::disallowed_methods,
    reason = "the one place a test obtains the isolated adapter"
)]
pub fn isolated_git_adapter() -> GixGitAdapter {
    GixGitAdapter::isolated()
}

/// A `git` command that runs as [`isolated_git_adapter`]'s git does: in an
/// environment that starts empty and adds back only `PATH`, a fixed test
/// identity and settings that turn off every global, system and template
/// source.
#[must_use]
#[expect(
    clippy::disallowed_methods,
    reason = "the one place a test obtains an isolated git command"
)]
pub fn isolated_git() -> std::process::Command {
    let mut git = std::process::Command::new("git");
    selfie::git::isolate_git_config(&mut git);
    git
}

/// Run `git` with `args` in `dir`, as a fixed identity with commit signing off
/// and no global or system configuration read, so neither the result nor the
/// run depends on the developer's git configuration: no signer, credential
/// helper or hook path of theirs is reached.
///
/// # Panics
///
/// Panics if git cannot be run or exits non-zero.
pub fn git(dir: &Path, args: &[&str]) {
    let status = isolated_git()
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.email=t@t.example",
            "-c",
            "user.name=t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed in {dir:?}");
}

/// Make `root/packages` a git repository holding what is there now as one
/// commit, with a bare clone at `root/remote.git` as its upstream `origin`. The
/// repository's own config carries a fixed identity with signing off, so a
/// commit selfie makes there does not depend on the developer's either.
///
/// # Panics
///
/// Panics if any git command fails.
pub fn package_repo_with_remote(root: impl AsRef<Path>) {
    let root = root.as_ref();
    let packages = root.join("packages");
    let remote = root.join("remote.git");
    git(&packages, &["init", "-q", "-b", "main"]);
    git(&packages, &["config", "user.email", "t@t.example"]);
    git(&packages, &["config", "user.name", "t"]);
    git(&packages, &["config", "commit.gpgsign", "false"]);
    git(&packages, &["add", "-A"]);
    git(&packages, &["commit", "-q", "-m", "init"]);
    git(
        root,
        &[
            "clone",
            "-q",
            "--bare",
            packages.to_str().unwrap(),
            remote.to_str().unwrap(),
        ],
    );
    git(
        &packages,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&packages, &["fetch", "-q", "origin"]);
    git(&packages, &["branch", "-q", "-u", "origin/main"]);
}

/// Commit `file`, holding `content`, from a second clone of the remote that
/// [`package_repo_with_remote`] made under `root`, and push it. The file is added
/// whatever the ignore rules say. The clone is made at `root/other`, so this can
/// be called once per `root`.
///
/// # Panics
///
/// Panics if the file cannot be written or any git command fails, which includes
/// a second call with the same `root`.
pub fn push_from_another_machine(root: impl AsRef<Path>, file: &str, content: &str) {
    let root = root.as_ref();
    let other = root.join("other");
    git(root, &["clone", "-q", "remote.git", "other"]);
    let path = other.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
    git(&other, &["add", "--force", file]);
    git(&other, &["commit", "-q", "-m", "from another machine"]);
    git(&other, &["push", "-q"]);
}
