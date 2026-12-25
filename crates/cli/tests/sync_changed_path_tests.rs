// Each changed path's kind, driven through the real binary over a real
// repository with a local bare remote, as a user meets it.

pub mod common;

use std::fs;
use std::path::Path;

use common::{
    CLEAN, FAILED, SELFIE_ENV, USAGE, git, git_output, package_repo_with_remote, pushed_repo,
    run_sandboxed, setup_default_test_config, shown, valid_spec,
};
use tempfile::TempDir;

// Returns the file names the remote's `main` holds.
fn remote_files(temp_dir: &TempDir) -> String {
    git_output(
        &temp_dir.path().join("remote.git"),
        &["ls-tree", "--name-only", "main"],
    )
}

// A spec deleted with a plain `rm` is pushed as its removal, not refused for
// a file it cannot read.
#[test]
fn a_spec_removed_from_disk_is_pushed_as_its_removal() {
    let temp_dir = pushed_repo();
    fs::remove_file(temp_dir.path().join("packages/bat.yml")).unwrap();

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    assert!(
        out.stdout.contains("chore(bat): remove package spec"),
        "{}",
        shown(&out)
    );
    assert_eq!(remote_files(&temp_dir), "fd.yml");
}

// `sync status` counts one deleted file once.
#[test]
fn a_spec_removed_from_disk_is_one_deleted_change_in_status() {
    let temp_dir = pushed_repo();
    fs::remove_file(temp_dir.path().join("packages/bat.yml")).unwrap();

    let out = run_sandboxed(&temp_dir, &["sync", "status"]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    let line = out
        .stdout
        .lines()
        .find(|line| line.contains("deleted"))
        .unwrap_or_else(|| panic!("no changes line: {}", shown(&out)));
    assert_eq!(line.trim(), "1 deleted");
}

// A spec written again after `git rm` is on disk, so a broken one is refused
// and nothing reaches the remote.
#[test]
fn a_broken_spec_rewritten_after_git_rm_is_refused() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    git(&packages, &["rm", "-q", "bat.yml"]);
    fs::write(packages.join("bat.yml"), "environments: [not, a, map\n").unwrap();
    let before = git_output(&temp_dir.path().join("remote.git"), &["rev-parse", "main"]);

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(out.code, Some(FAILED), "{}", shown(&out));
    assert!(out.stderr.contains("failed validation"), "{}", shown(&out));
    assert!(out.stderr.contains("bat.yml"), "{}", shown(&out));
    assert_eq!(
        git_output(&temp_dir.path().join("remote.git"), &["rev-parse", "main"]),
        before
    );
}

// A valid spec written again after `git rm` is pushed as an update holding
// the new content, not as a removal.
#[test]
fn a_valid_spec_rewritten_after_git_rm_is_pushed_as_an_update() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    git(&packages, &["rm", "-q", "bat.yml"]);
    let rewritten = format!("{}description: rewritten\n", valid_spec("bat"));
    fs::write(packages.join("bat.yml"), &rewritten).unwrap();

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    assert!(
        out.stdout.contains("chore(bat): update package spec"),
        "{}",
        shown(&out)
    );
    assert_eq!(
        git_output(
            &temp_dir.path().join("remote.git"),
            &["show", "main:bat.yml"]
        ),
        rewritten.trim()
    );
}

// A spec whose command redirects to a relative path, a variable or from a file,
// or substitutes with backticks, validates and pushes.
#[test]
fn a_spec_with_redirects_and_backticks_validates_and_is_pushed() {
    let temp_dir = pushed_repo();
    let spec = valid_spec("bat").replace(
        "\"true\"",
        "\"echo x > out.txt; echo x >> $GITHUB_PATH; cat < out.txt; echo `date`\"",
    );
    assert!(spec.contains("> out.txt"), "{spec}");
    fs::write(temp_dir.path().join("packages/bat.yml"), &spec).unwrap();

    let validate = run_sandboxed(&temp_dir, &["spec", "validate", "bat"]);
    let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(validate.code, Some(CLEAN), "{}", shown(&validate));
    assert_eq!(push.code, Some(CLEAN), "{}", shown(&push));
    assert_eq!(
        git_output(
            &temp_dir.path().join("remote.git"),
            &["show", "main:bat.yml"]
        ),
        spec.trim()
    );
}

// A spec with nothing for this machine's environment draws a notice, which
// neither fails validation nor stops the push.
#[test]
fn a_spec_for_another_environment_only_validates_and_is_pushed() {
    let temp_dir = pushed_repo();
    let spec = valid_spec("bat").replace(SELFIE_ENV, "elsewhere");
    fs::write(temp_dir.path().join("packages/bat.yml"), &spec).unwrap();

    let validate = run_sandboxed(&temp_dir, &["spec", "validate", "bat"]);
    let all = run_sandboxed(&temp_dir, &["spec", "validate", "--all"]);
    let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(validate.code, Some(CLEAN), "{}", shown(&validate));
    assert!(
        shown(&validate).contains("is not configured"),
        "{}",
        shown(&validate)
    );
    assert_eq!(all.code, Some(CLEAN), "{}", shown(&all));
    assert_eq!(push.code, Some(CLEAN), "{}", shown(&push));
    assert_eq!(
        git_output(
            &temp_dir.path().join("remote.git"),
            &["show", "main:bat.yml"]
        ),
        spec.trim()
    );
}

// A stub for a machine not set up yet is a notice, and the spec is pushed.
#[test]
fn a_blank_install_for_another_environment_is_pushed() {
    let temp_dir = pushed_repo();
    let spec = format!(
        "{}  elsewhere:\n    install: \"# TODO\"\n",
        valid_spec("bat")
    );
    fs::write(temp_dir.path().join("packages/bat.yml"), &spec).unwrap();

    let validate = run_sandboxed(&temp_dir, &["spec", "validate", "bat"]);
    let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(validate.code, Some(CLEAN), "{}", shown(&validate));
    assert!(shown(&validate).contains("blank"), "{}", shown(&validate));
    assert_eq!(push.code, Some(CLEAN), "{}", shown(&push));
}

// A staged deletion is a staged change, so pull refuses it as it refuses a
// staged edit.
#[test]
fn pull_refuses_when_the_only_staged_change_is_a_deletion() {
    let temp_dir = pushed_repo();
    git(&temp_dir.path().join("packages"), &["rm", "-q", "bat.yml"]);

    let out = run_sandboxed(&temp_dir, &["sync", "pull"]);

    assert_eq!(out.code, Some(FAILED), "{}", shown(&out));
    assert!(
        shown(&out).contains("Staged changes detected"),
        "{}",
        shown(&out)
    );
}

// A case-only rename is one deleted and one added path, on a volume that
// finds the old spelling by its case too, and pushes as a rename.
#[test]
fn a_case_only_rename_is_counted_and_pushed_as_a_rename() {
    let temp_dir = pushed_repo();
    git(
        &temp_dir.path().join("packages"),
        &["mv", "bat.yml", "Bat.yml"],
    );

    let status = run_sandboxed(&temp_dir, &["sync", "status"]);
    let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(status.code, Some(CLEAN), "{}", shown(&status));
    let line = status
        .stdout
        .lines()
        .find(|line| line.contains("added"))
        .unwrap_or_else(|| panic!("no changes line: {}", shown(&status)));
    assert_eq!(line.trim(), "1 added, 1 deleted (2 staged)");
    assert_eq!(push.code, Some(CLEAN), "{}", shown(&push));
    assert!(
        push.stdout.contains("chore(bat): rename package spec"),
        "{}",
        shown(&push)
    );
    assert_eq!(remote_files(&temp_dir), "Bat.yml\nfd.yml");
}

// A broken spec renamed by case alone is validated once, so its one failure
// is listed once.
#[test]
fn a_broken_spec_renamed_by_case_is_one_failure() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    git(&packages, &["mv", "bat.yml", "Bat.yml"]);
    fs::write(packages.join("Bat.yml"), "environments: [not, a, map\n").unwrap();

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(out.code, Some(FAILED), "{}", shown(&out));
    assert!(
        out.stderr.contains("1 changed package failed validation"),
        "{}",
        shown(&out)
    );
    assert_eq!(out.stderr.matches("Bat.yml").count(), 1, "{}", shown(&out));
}

// Files written where HEAD has a submodule leave status, push and pull
// working. The submodule's commit is not in the repository, as a real
// submodule's is not.
#[test]
fn files_replacing_a_submodule_are_pushed() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    git(
        &packages,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000,1234567890123456789012345678901234567890,nvim",
        ],
    );
    git(&packages, &["commit", "-q", "-m", "submodule"]);
    git(&packages, &["push", "-q"]);
    git(&packages, &["rm", "-q", "--cached", "nvim"]);
    fs::create_dir(packages.join("nvim")).unwrap();
    fs::write(packages.join("nvim/init.lua"), "-- init\n").unwrap();

    let status = run_sandboxed(&temp_dir, &["sync", "status"]);
    let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes", "--include-ungrouped"]);
    let pull = run_sandboxed(&temp_dir, &["sync", "pull"]);

    assert_eq!(status.code, Some(CLEAN), "{}", shown(&status));
    assert_eq!(push.code, Some(CLEAN), "{}", shown(&push));
    assert_eq!(pull.code, Some(CLEAN), "{}", shown(&pull));
    assert_eq!(
        git_output(
            &temp_dir.path().join("remote.git"),
            &["ls-tree", "-r", "--name-only", "main"]
        ),
        "bat.yml\nfd.yml\nnvim/init.lua"
    );
}

// Renames `bat.yml` to `Bat.yml` with a plain rename, as `mv` does, writing
// `content` first. Returns whether the volume still finds `bat.yml`, as a
// case-insensitive one does; git then records the file under `bat.yml`.
fn rename_by_case_outside_git(packages: &Path, content: &str) -> bool {
    fs::write(packages.join("bat.yml"), content).unwrap();
    fs::rename(packages.join("bat.yml"), packages.join("tmp.yml")).unwrap();
    fs::rename(packages.join("tmp.yml"), packages.join("Bat.yml")).unwrap();
    fs::symlink_metadata(packages.join("bat.yml")).is_ok()
}

// A broken spec renamed by case outside git is validated and refused, whether
// git records it under its old spelling or its new one.
#[test]
fn a_broken_spec_renamed_by_case_outside_git_is_refused() {
    let temp_dir = pushed_repo();
    rename_by_case_outside_git(
        &temp_dir.path().join("packages"),
        "environments: [not, a, map\n",
    );
    let before = git_output(&temp_dir.path().join("remote.git"), &["rev-parse", "main"]);

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(out.code, Some(FAILED), "{}", shown(&out));
    assert!(out.stderr.contains("parse error"), "{}", shown(&out));
    assert_eq!(
        git_output(&temp_dir.path().join("remote.git"), &["rev-parse", "main"]),
        before
    );
}

// A valid spec renamed by case outside git is pushed as git records it: an
// update of `bat.yml` where the volume still finds that spelling, a rename
// where it does not.
#[test]
fn a_valid_spec_renamed_by_case_outside_git_is_pushed_as_git_records_it() {
    let temp_dir = pushed_repo();
    let content = format!("{}description: renamed\n", valid_spec("bat"));
    let folds_case = rename_by_case_outside_git(&temp_dir.path().join("packages"), &content);

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    let (message, spelling) = if folds_case {
        ("chore(bat): update package spec", "bat.yml")
    } else {
        ("chore(bat): rename package spec", "Bat.yml")
    };
    assert!(out.stdout.contains(message), "{}", shown(&out));
    assert_eq!(
        git_output(
            &temp_dir.path().join("remote.git"),
            &["show", &format!("main:{spelling}")]
        ),
        content.trim()
    );
}

// A package removed whole with `rm`, its spec and its dotfile sources, is one
// removal commit for that package, with nothing left ungrouped.
#[test]
fn a_package_removed_whole_is_one_removal_commit() {
    let temp_dir = setup_default_test_config();
    let packages = temp_dir.path().join("packages");
    fs::write(packages.join("lazygit.yml"), valid_spec("lazygit")).unwrap();
    fs::write(packages.join("fd.yml"), valid_spec("fd")).unwrap();
    fs::create_dir(packages.join("lazygit")).unwrap();
    fs::write(packages.join("lazygit/config.yml"), "gui: {}\n").unwrap();
    fs::write(packages.join("lazygit/theme.toml"), "dark = true\n").unwrap();
    package_repo_with_remote(&temp_dir);
    fs::remove_file(packages.join("lazygit.yml")).unwrap();
    fs::remove_dir_all(packages.join("lazygit")).unwrap();

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    assert!(
        out.stdout
            .contains("chore(lazygit): remove spec and dotfiles (3 files)"),
        "{}",
        shown(&out)
    );
    assert!(!shown(&out).contains("not associated"), "{}", shown(&out));
    assert_eq!(remote_files(&temp_dir), "fd.yml");
    assert_eq!(git_output(&packages, &["status", "--porcelain"]), "");
}

// A push names the files only their owner can access, whether it groups them by
// package or not, and says nothing of the others. The deleted one has no content to
// push, and a link is committed as a link.
#[test]
fn a_push_names_the_files_only_their_owner_can_access() {
    use std::os::unix::fs::PermissionsExt as _;

    for batch in [&[][..], &["--batch"]] {
        let temp_dir = pushed_repo();
        let sources = temp_dir.path().join("packages/bat");
        fs::create_dir_all(&sources).unwrap();
        for (name, mode) in [("netrc", 0o600), ("config", 0o644)] {
            fs::write(sources.join(name), "x\n").unwrap();
            fs::set_permissions(sources.join(name), fs::Permissions::from_mode(mode)).unwrap();
        }
        std::os::unix::fs::symlink("netrc", sources.join("link")).unwrap();
        fs::remove_file(temp_dir.path().join("packages/fd.yml")).unwrap();

        let out = run_sandboxed(&temp_dir, &[&["sync", "push", "--yes"], batch].concat());

        assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
        let named: Vec<&str> = out
            .stderr
            .lines()
            .filter(|line| line.contains("only you can access"))
            .collect();
        assert_eq!(named.len(), 1, "{}", shown(&out));
        assert!(
            named[0].contains("This push commits a file only you can access: 'bat/netrc'."),
            "{}",
            shown(&out)
        );
    }
}

// A push refused for want of a terminal to ask on commits nothing, so its warning
// says what a push would commit.
#[test]
fn a_refused_push_says_which_owner_only_files_a_push_would_commit() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp_dir = pushed_repo();
    let sources = temp_dir.path().join("packages/bat");
    fs::create_dir_all(&sources).unwrap();
    fs::write(sources.join("netrc"), "x\n").unwrap();
    fs::set_permissions(sources.join("netrc"), fs::Permissions::from_mode(0o600)).unwrap();
    let before = remote_files(&temp_dir);

    let out = run_sandboxed(&temp_dir, &["sync", "push"]);

    assert_eq!(out.code, Some(USAGE), "{}", shown(&out));
    assert!(
        out.stderr.contains("needs a terminal to ask on"),
        "{}",
        shown(&out)
    );
    let named: Vec<&str> = out
        .stderr
        .lines()
        .filter(|line| line.contains("only you can access"))
        .collect();
    assert_eq!(named.len(), 1, "{}", shown(&out));
    assert!(
        named[0].ends_with(
            "A push would commit a file only you can access: 'bat/netrc'. Anyone who can read \
             the remote can read what it pushes, so keep a file that holds a secret out of the \
             repository."
        ),
        "{}",
        shown(&out)
    );
    assert_eq!(remote_files(&temp_dir), before);
}

// Status names each changed file only its owner can access, before any push. A
// committed one is not a change, and nothing else about access is said.
#[test]
fn status_names_the_changed_files_only_their_owner_can_access() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    fs::set_permissions(packages.join("fd.yml"), fs::Permissions::from_mode(0o600)).unwrap();
    fs::create_dir_all(packages.join("bat")).unwrap();
    for (name, mode) in [("netrc", 0o600), ("config", 0o644)] {
        fs::write(packages.join("bat").join(name), "x\n").unwrap();
        fs::set_permissions(
            packages.join("bat").join(name),
            fs::Permissions::from_mode(mode),
        )
        .unwrap();
    }

    let out = run_sandboxed(&temp_dir, &["sync", "status"]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    let named: Vec<&str> = out
        .stderr
        .lines()
        .filter(|line| line.contains("Only you can access"))
        .collect();
    assert_eq!(named.len(), 1, "{}", shown(&out));
    assert!(
        named[0].contains(
            "Only you can access 'bat/netrc', which has changed. A push would send its content \
             to the remote."
        ),
        "{}",
        shown(&out)
    );
}

// A push with no such file says nothing about access.
#[test]
fn a_push_of_shared_files_does_not_mention_access() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp_dir = pushed_repo();
    let spec = temp_dir.path().join("packages/bat.yml");
    fs::write(&spec, format!("{}description: x\n", valid_spec("bat"))).unwrap();
    fs::set_permissions(&spec, fs::Permissions::from_mode(0o644)).unwrap();

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    assert!(!out.stderr.contains("only you"), "{}", shown(&out));
}
