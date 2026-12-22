// What `sync pull` does to files on this machine that the remote's commits
// touch, driven through the real binary over a real repository with a local
// bare remote.

pub mod common;

use std::fs;

use common::{FAILED, git, pushed_repo, run_sandboxed, shown};
use tempfile::TempDir;
use test_common::push_from_another_machine;

// Runs `sync pull` and checks that it fails naming `file`, a path in the package
// directory, and leaves it holding `content`.
fn assert_pull_refused(temp_dir: &TempDir, file: &str, content: &str) {
    let out = run_sandboxed(temp_dir, &["sync", "pull"]);

    assert_eq!(
        fs::read_to_string(temp_dir.path().join("packages").join(file)).unwrap(),
        content
    );
    assert_eq!(out.code, Some(FAILED), "{}", shown(&out));
    assert!(
        out.stderr.lines().any(|line| line.ends_with(file)),
        "{}",
        shown(&out)
    );
    assert!(!out.stdout.contains("Pulled"), "{}", shown(&out));
}

// The bytes of an ignored file are in no commit, so a pull that replaced them
// would lose them for good.
#[test]
fn pull_refuses_to_replace_an_ignored_local_file() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    fs::write(packages.join(".gitignore"), ".env\n").unwrap();
    git(&packages, &["add", ".gitignore"]);
    git(&packages, &["commit", "-q", "-m", "ignore"]);
    git(&packages, &["push", "-q"]);
    fs::write(packages.join(".env"), "local only\n").unwrap();
    push_from_another_machine(&temp_dir, ".env", "remote\n");

    assert_pull_refused(&temp_dir, ".env", "local only\n");
}
