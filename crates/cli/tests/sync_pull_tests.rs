// What `sync pull` does to files on this machine that the remote's commits
// touch, driven through the real binary over a real repository with a local
// bare remote.

pub mod common;

use std::fs;

use common::{FAILED, git, pushed_repo, run_sandboxed, shown, valid_spec};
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

// Under this strategy git makes a merge commit without the remote's file and exits
// 0, which is no pull.
#[test]
fn pull_refuses_a_merge_strategy_that_drops_the_remotes_files() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    git(
        &packages,
        &["config", "branch.main.mergeOptions", "-s ours"],
    );
    push_from_another_machine(&temp_dir, "new.yml", &valid_spec("new"));

    for run in ["first", "second"] {
        let out = run_sandboxed(&temp_dir, &["sync", "pull"]);

        assert_eq!(out.code, Some(FAILED), "{run}: {}", shown(&out));
        assert!(!out.stdout.contains("Pulled"), "{run}: {}", shown(&out));
        assert!(
            out.stderr.contains("'branch.main.mergeOptions'"),
            "{run}: {}",
            shown(&out)
        );
        git(
            &packages,
            &["merge-base", "--is-ancestor", "HEAD", "origin/main"],
        );
    }

    git(
        &packages,
        &["config", "--unset", "branch.main.mergeOptions"],
    );
    let out = run_sandboxed(&temp_dir, &["sync", "pull"]);
    assert!(out.stdout.contains("added: new"), "{}", shown(&out));
}

// `merge.autoStash` does not turn a conflicting edit into a pull that reports
// success and leaves conflict markers in the spec.
#[test]
fn pull_refuses_a_conflicting_edit_when_autostash_is_configured() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    git(&packages, &["config", "merge.autoStash", "true"]);
    let edited = format!("{}description: local\n", valid_spec("bat"));
    fs::write(packages.join("bat.yml"), &edited).unwrap();
    let remote = format!("{}description: remote\n", valid_spec("bat"));
    push_from_another_machine(&temp_dir, "bat.yml", &remote);

    assert_pull_refused(&temp_dir, "bat.yml", &edited);
}

// An edit to other lines than the remote changed is refused too, although an
// autostash would merge the two. Whether they overlap is known only once git
// has already rewritten the file.
#[test]
fn pull_refuses_an_edit_to_other_lines_when_autostash_is_configured() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    git(&packages, &["config", "merge.autoStash", "true"]);
    let edited = format!("{}description: local\n", valid_spec("bat"));
    fs::write(packages.join("bat.yml"), &edited).unwrap();
    let remote = format!("# remote\n{}", valid_spec("bat"));
    push_from_another_machine(&temp_dir, "bat.yml", &remote);

    assert_pull_refused(&temp_dir, "bat.yml", &edited);
}
