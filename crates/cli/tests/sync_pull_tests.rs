// What `sync pull` does to files on this machine that the remote's commits
// touch, driven through the real binary over a real repository with a local
// bare remote.

pub mod common;

use std::fs;

use common::{CLEAN, FAILED, SELFIE_ENV, git, pushed_repo, run_sandboxed, shown, valid_spec};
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

// A clone made before the remote had any commit, once another machine has pushed
// the first ones.
#[test]
fn pull_brings_the_first_commits_to_a_clone_of_an_empty_remote() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    git(&packages, &["update-ref", "-d", "HEAD"]);
    git(&packages, &["rm", "-r", "-q", "-f", "."]);
    fs::create_dir_all(packages.join(".git/info")).unwrap();
    fs::write(packages.join(".git/info/exclude"), "/fd.yml\n").unwrap();
    fs::write(packages.join("fd.yml"), "local only\n").unwrap();
    let remote = format!("{}description: remote\n", valid_spec("fd"));
    push_from_another_machine(&temp_dir, "fd.yml", &remote);

    assert_pull_refused(&temp_dir, "fd.yml", "local only\n");

    fs::remove_file(packages.join("fd.yml")).unwrap();
    let out = run_sandboxed(&temp_dir, &["sync", "pull"]);
    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    let added = out
        .stdout
        .lines()
        .find(|line| line.trim_start().starts_with("added:"));
    assert!(
        added.is_some_and(|line| line.contains("bat") && line.contains("fd")),
        "{}",
        shown(&out)
    );
}

// The deploy offered after a pull that changed a dotfile source repeats the option
// the pull was given.
#[test]
fn the_deploy_a_pull_offers_repeats_the_environment_given() {
    let temp_dir = pushed_repo();
    push_from_another_machine(&temp_dir, "bat/rc", "x\n");

    let out = run_sandboxed(&temp_dir, &["--environment", SELFIE_ENV, "sync", "pull"]);

    let advice = format!("run `selfie --environment {SELFIE_ENV} dotfiles deploy` to deploy");
    assert!(out.stderr.contains(&advice), "{}", shown(&out));
}

// The lines under "Pulled" that name the packages a pull changed.
fn pulled_packages(temp_dir: &TempDir) -> Vec<String> {
    let out = run_sandboxed(temp_dir, &["sync", "pull"]);
    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    out.stdout
        .lines()
        .filter(|line| line.starts_with(' '))
        .map(|line| line.trim().to_string())
        .collect()
}

// A spec renamed on another machine is one package added and one removed.
#[test]
fn pull_names_both_packages_of_a_renamed_spec() {
    let temp_dir = pushed_repo();
    git(temp_dir.path(), &["clone", "-q", "remote.git", "other"]);
    let other = temp_dir.path().join("other");
    git(&other, &["mv", "bat.yml", "cat.yml"]);
    git(&other, &["commit", "-q", "-m", "rename"]);
    git(&other, &["push", "-q"]);

    assert_eq!(pulled_packages(&temp_dir), ["added: cat", "removed: bat"]);
}

// A spec whose name is not ASCII is listed like any other.
#[test]
fn pull_names_a_package_with_a_non_ascii_name() {
    let temp_dir = pushed_repo();
    push_from_another_machine(&temp_dir, "café.yml", &valid_spec("café"));

    assert_eq!(pulled_packages(&temp_dir), ["added: café"]);
}

// A dotfile source that arrives, or moves to another package, updates the
// packages it belongs to, whose specs are untouched.
#[test]
fn pull_of_a_dotfile_source_updates_its_package() {
    let temp_dir = pushed_repo();
    git(temp_dir.path(), &["clone", "-q", "remote.git", "other"]);
    let other = temp_dir.path().join("other");
    let push = |message| {
        git(&other, &["add", "-A"]);
        git(&other, &["commit", "-q", "-m", message]);
        git(&other, &["push", "-q"]);
    };
    fs::write(other.join("cat.yml"), valid_spec("cat")).unwrap();
    push("cat");
    assert_eq!(pulled_packages(&temp_dir), ["added: cat"]);

    fs::create_dir(other.join("bat")).unwrap();
    fs::write(other.join("bat/rc"), "x\n").unwrap();
    push("source");
    assert_eq!(pulled_packages(&temp_dir), ["updated: bat"]);

    fs::rename(other.join("bat"), other.join("cat")).unwrap();
    push("move");
    assert_eq!(pulled_packages(&temp_dir), ["updated: bat, cat"]);
}

// A nested source updates the package its first directory names and asks for a
// deploy. A CI workflow is nobody's, so the summary names no package for it.
#[test]
fn a_pull_reports_a_nested_source_under_its_package_and_no_other_yaml() {
    for (file, updated, notice) in [
        ("bat/fd/x", "updated: bat", true),
        (
            ".github/workflows/ci.yml",
            "Pulled 1 commit from remote",
            false,
        ),
    ] {
        let temp_dir = pushed_repo();
        push_from_another_machine(&temp_dir, file, "x\n");

        let out = run_sandboxed(&temp_dir, &["sync", "pull"]);

        assert_eq!(out.code, Some(CLEAN), "{file}: {}", shown(&out));
        assert!(shown(&out).contains(updated), "{file}: {}", shown(&out));
        let applies = shown(&out).contains("run 'selfie dotfiles deploy'");
        assert_eq!(applies, notice, "{file}: {}", shown(&out));
        for other in ["added", "ci", "updated: fd"] {
            let named = out.stdout.contains(other);
            assert!(!named, "{file}, {other}: {}", shown(&out));
        }
    }
}
