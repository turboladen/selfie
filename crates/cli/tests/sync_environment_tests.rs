// What the user's git configuration and environment may and may not change
// about a sync, driven through the real binary over a real repository with a
// local bare remote.

pub mod common;

use std::fs;

use common::{CLEAN, git, git_output, pushed_repo, run_sandboxed_from, shown, valid_spec};
use tempfile::TempDir;

// Makes another repository of the user's in the sandbox, holding one committed
// file.
fn other_repo(temp_dir: &TempDir) -> std::path::PathBuf {
    let other = temp_dir.path().join("other");
    fs::create_dir(&other).unwrap();
    git(&other, &["init", "-q", "-b", "main"]);
    fs::write(other.join("other.txt"), "x\n").unwrap();
    git(&other, &["add", "other.txt"]);
    git(&other, &["commit", "-q", "-m", "init"]);
    other
}

// Edits `bat.yml` in the package repository, and returns its new text.
fn edit_bat(temp_dir: &TempDir) -> String {
    let edited = format!("{}description: edited\n", valid_spec("bat"));
    fs::write(temp_dir.path().join("packages/bat.yml"), &edited).unwrap();
    edited
}

// A git hook runs its programs with variables naming the hook's repository,
// its index and its working tree. Selfie syncs the repository the package
// directory is in, so a push from another repository's hook commits the edit
// to the package repository, and leaves the other one's index and history
// alone. Each variable is given alone, since one that is still followed can
// hide behind another, and the relative spelling is the one hooks get.
#[test]
fn a_push_ignores_variables_that_name_another_repository() {
    // `OTHER` stands for the other repository's path.
    let cases = [
        ("GIT_DIR", "OTHER/.git"),
        ("GIT_WORK_TREE", "OTHER"),
        ("GIT_INDEX_FILE", "OTHER/.git/index"),
        ("GIT_INDEX_FILE", ".git/index"),
        ("GIT_OBJECT_DIRECTORY", "OTHER/.git/objects"),
        ("GIT_COMMON_DIR", "OTHER/.git"),
    ];
    for (variable, value) in cases {
        let temp_dir = pushed_repo();
        let other = other_repo(&temp_dir);
        let value = value.replace("OTHER", other.to_str().unwrap());
        let case = format!("{variable}={value}");
        let index = fs::read(other.join(".git/index")).unwrap();
        let head = git_output(&other, &["rev-parse", "HEAD"]);
        let edited = edit_bat(&temp_dir);

        let out = run_sandboxed_from(
            &temp_dir,
            &other,
            &["sync", "push", "--yes"],
            &[(variable, &value)],
        );

        assert_eq!(out.code, Some(CLEAN), "{case}: {}", shown(&out));
        let remote = temp_dir.path().join("remote.git");
        assert_eq!(
            git_output(&remote, &["show", "--format=%s", "--name-status", "main"]),
            "chore(bat): update package spec\n\nM\tbat.yml",
            "{case}: {}",
            shown(&out)
        );
        assert_eq!(
            git_output(&remote, &["show", "main:bat.yml"]),
            edited.trim(),
            "{case}"
        );
        assert_eq!(
            git_output(
                &temp_dir.path().join("packages"),
                &["status", "--porcelain"]
            ),
            "",
            "{case}: the package repository is clean after its push"
        );
        assert!(
            fs::read(other.join(".git/index")).unwrap() == index,
            "{case}: the other repository's index changed"
        );
        assert_eq!(git_output(&other, &["rev-parse", "HEAD"]), head, "{case}");
    }
}

// `git replace` swaps one commit for another when a repository is read, and two
// variables turn that off or look for the swaps elsewhere. They describe the
// repository they were set for, so the package repository's own swaps apply.
#[test]
fn a_status_ignores_variables_about_replaced_commits() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    edit_bat(&temp_dir);
    git(&packages, &["commit", "-q", "-a", "-m", "edit"]);
    git(&packages, &["replace", "HEAD", "HEAD^"]);

    for env in [
        &[][..],
        &[("GIT_NO_REPLACE_OBJECTS", "1")],
        &[("GIT_REPLACE_REF_BASE", "refs/elsewhere/")],
    ] {
        let out = run_sandboxed_from(&temp_dir, &packages, &["sync", "status"], env);
        assert_eq!(out.code, Some(CLEAN), "{env:?}: {}", shown(&out));
        // The replaced commit lacks the edit, so the index differs from it.
        assert!(
            out.stdout.contains("1 modified"),
            "{env:?}: {}",
            shown(&out)
        );
    }
}

// The variables that say who commits and when are the user's configuration,
// not the name of a repository, so a commit follows them as git's does.
#[test]
fn a_commit_takes_its_identity_and_dates_from_the_environment() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    edit_bat(&temp_dir);

    let out = run_sandboxed_from(
        &temp_dir,
        &packages,
        &["sync", "push", "--yes"],
        &[
            ("GIT_AUTHOR_NAME", "Ann Author"),
            ("GIT_AUTHOR_EMAIL", "ann@example.invalid"),
            ("GIT_AUTHOR_DATE", "2001-02-03T04:05:06Z"),
            ("GIT_COMMITTER_NAME", "Cam Committer"),
            ("GIT_COMMITTER_EMAIL", "cam@example.invalid"),
            ("GIT_COMMITTER_DATE", "2002-03-04T05:06:07Z"),
        ],
    );

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    assert_eq!(
        git_output(
            &temp_dir.path().join("remote.git"),
            &["log", "-1", "--format=%an|%ae|%at|%cn|%ce|%ct", "main"]
        ),
        "Ann Author|ann@example.invalid|981173106|Cam Committer|cam@example.invalid|1015218367"
    );
}

// `EMAIL` is the address git falls back on when no configuration names one.
#[test]
fn a_commit_falls_back_on_the_email_variable() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    git(&packages, &["config", "--unset", "user.email"]);
    edit_bat(&temp_dir);

    let out = run_sandboxed_from(
        &temp_dir,
        &packages,
        &["sync", "push", "--yes"],
        &[("EMAIL", "fallback@example.invalid")],
    );

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    assert_eq!(
        git_output(
            &temp_dir.path().join("remote.git"),
            &["log", "-1", "--format=%an|%ae", "main"]
        ),
        "t|fallback@example.invalid"
    );
}

// `status.showUntrackedFiles=no` only changes what `git status` displays, and
// `git add` still adds new files, so `sync status` counts a new spec under it.
#[test]
fn a_new_spec_is_counted_when_git_status_hides_untracked_files() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    git(&packages, &["config", "status.showUntrackedFiles", "no"]);
    fs::write(packages.join("jq.yml"), valid_spec("jq")).unwrap();

    let status = run_sandboxed_from(&temp_dir, &packages, &["sync", "status"], &[]);
    assert_eq!(status.code, Some(CLEAN), "{}", shown(&status));
    assert!(status.stdout.contains("1 added"), "{}", shown(&status));
}

// What each kind of push commits is the same whether or not `git status` hides
// new files: the setting decides nothing for selfie. The files cover each way
// a push treats a new one: a spec, a dotfile source, YAML outside the spec
// directory, files of no package, and an ignored file no push may take.
#[test]
fn hiding_untracked_files_does_not_change_what_a_push_commits() {
    // The commits a push with `flags` adds to the remote, oldest first, each
    // as its subject and the paths it changes.
    let pushed = |hidden: bool, flags: &[&str]| -> String {
        let temp_dir = pushed_repo();
        let packages = temp_dir.path().join("packages");
        fs::create_dir_all(packages.join(".git/info")).unwrap();
        fs::write(packages.join(".git/info/exclude"), "secret.txt\n").unwrap();
        for (file, content) in [
            ("jq.yml", valid_spec("jq").as_str()),
            ("bat/config", "x\n"),
            ("work/ci.yml", "x: 1\n"),
            ("work/deep/notes.md", "x\n"),
            ("loose.txt", "x\n"),
            ("secret.txt", "x\n"),
        ] {
            let path = packages.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        if hidden {
            git(&packages, &["config", "status.showUntrackedFiles", "no"]);
        }
        // The setting is in force exactly when git lists none of them.
        let listed = git_output(&packages, &["status", "--porcelain"]);
        assert_eq!(listed.is_empty(), hidden, "{listed}");

        let args = [&["sync", "push", "--yes"], flags].concat();
        let out = run_sandboxed_from(&temp_dir, &packages, &args, &[]);
        assert_eq!(out.code, Some(CLEAN), "{flags:?}: {}", shown(&out));
        let log = ["log", "--reverse", "--format=* %s", "--name-status"];
        git_output(
            &temp_dir.path().join("remote.git"),
            &[&log[..], &["main", "--not", ":/^init"]].concat(),
        )
        .replace("\n\n", "\n")
    };

    let packages = "* chore(bat): update dotfile\nA\tbat/config\n\
                    * feat(ci): add package spec\nA\twork/ci.yml\n\
                    * feat(jq): add package spec\nA\tjq.yml";
    let ungrouped = "* chore: update miscellaneous files\n\
                     A\tloose.txt\nA\twork/deep/notes.md";
    let batch = "* chore: update 5 files\nA\tbat/config\nA\tjq.yml\nA\tloose.txt\n\
                 A\twork/ci.yml\nA\twork/deep/notes.md";
    for (flags, expected) in [
        (&[][..], packages.to_owned()),
        (&["--include-ungrouped"], format!("{packages}\n{ungrouped}")),
        (&["--batch"], batch.to_owned()),
        (&["--batch", "--include-ungrouped"], batch.to_owned()),
    ] {
        assert_eq!(pushed(false, flags), expected, "{flags:?}, shown");
        assert_eq!(pushed(true, flags), expected, "{flags:?}, hidden");
    }
}
