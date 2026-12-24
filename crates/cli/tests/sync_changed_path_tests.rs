// Each changed path's kind, driven through the real binary over a real
// repository with a local bare remote, as a user meets it.

pub mod common;

use std::fs;
use std::path::Path;

use common::{
    CLEAN, FAILED, SELFIE_ENV, USAGE, git, git_output, package_repo_with_remote, pushed_repo,
    run_sandboxed, sandboxed_command, setup_default_test_config, shown, valid_spec,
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

// A pushed repository with changes since: two files of the private entries of `bat`,
// one named by its spec for another environment, a link to one of them, and a file no
// private entry copies. The private ones are at 0644 on disk and the other at 0600, so
// a mode read from disk answers the other way.
fn private_changes() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt as _;

    let temp_dir = setup_default_test_config();
    let packages = temp_dir.path().join("packages");
    fs::write(
        packages.join("bat.yml"),
        format!(
            "{}  elsewhere:\n    install: \"true\"\n    dotfiles:\n      - source: bat/token\n        target: ~/.token\n        \
             mode: \"0400\"\ndotfiles:\n  - source: bat/netrc\n    target: ~/.netrc\n    \
             mode: \"0600\"\n  - source: bat/config\n    target: ~/.batrc\n",
            valid_spec("bat")
        ),
    )
    .unwrap();
    fs::write(packages.join("fd.yml"), valid_spec("fd")).unwrap();
    let sources = packages.join("bat");
    fs::create_dir_all(&sources).unwrap();
    for name in ["netrc", "token", "config"] {
        fs::write(sources.join(name), "old\n").unwrap();
    }
    package_repo_with_remote(&temp_dir);
    for (name, mode) in [("netrc", 0o644), ("token", 0o644), ("config", 0o600)] {
        fs::write(sources.join(name), "new\n").unwrap();
        fs::set_permissions(sources.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }
    std::os::unix::fs::symlink("netrc", sources.join("link")).unwrap();
    temp_dir
}

// A push names the changed files its specs call private, whether it groups them by
// package or not, and says nothing of the others. The deleted one has no content to
// push, and a link is committed as a link.
#[test]
fn a_push_names_the_files_of_private_entries() {
    for batch in [&[][..], &["--batch"]] {
        for deleted in [false, true] {
            let temp_dir = private_changes();
            if deleted {
                fs::remove_file(temp_dir.path().join("packages/bat/token")).unwrap();
            }

            let out = run_sandboxed(&temp_dir, &[&["sync", "push", "--yes"], batch].concat());

            assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
            let expected = if deleted {
                "commits the file of a private entry: 'bat/netrc'."
            } else {
                "commits files of a private entry: 'bat/netrc', 'bat/token'."
            };
            let named = out.stderr.matches("of a private entry").count();
            assert_eq!(named, 1, "{}", shown(&out));
            assert!(out.stderr.contains(expected), "{}", shown(&out));
        }
    }
}

// A pushed repository whose committed `bat.yml` is `spec`, with one file of it changed
// since.
fn changed_below(spec: &str) -> tempfile::TempDir {
    let temp_dir = setup_default_test_config();
    let packages = temp_dir.path().join("packages");
    fs::write(packages.join("bat.yml"), spec).unwrap();
    fs::create_dir(packages.join("bat")).unwrap();
    fs::write(packages.join("bat/netrc"), "old\n").unwrap();
    package_repo_with_remote(&temp_dir);
    fs::write(packages.join("bat/netrc"), "new\n").unwrap();
    temp_dir
}

// A spec that does not load cannot say which of its files are private, so status and a
// push both say that, in the same words, and once.
#[test]
fn a_spec_that_does_not_load_is_named_by_status_and_push() {
    let said = "Could not read all of the spec 'bat.yml', so selfie cannot tell whether the changed \
                files below its directory are private.";
    for command in [&["sync", "status"][..], &["sync", "push", "--yes"]] {
        let temp_dir = changed_below("name: [bat\n");

        let out = run_sandboxed(&temp_dir, command);

        assert_eq!(out.stderr.matches(said).count(), 1, "{}", shown(&out));
        assert!(!out.stderr.contains("private entry"), "{}", shown(&out));
    }
}

// A changed spec is not one of the files below it, and a deleted file has no content to
// push, so neither leaves a question open.
#[test]
fn a_spec_that_does_not_load_is_not_named_when_no_changed_file_could_be_its() {
    let temp_dir = changed_below("name: [bat\n");
    let packages = temp_dir.path().join("packages");
    fs::remove_file(packages.join("bat/netrc")).unwrap();
    fs::write(packages.join("fd.yml"), valid_spec("fd")).unwrap();

    for command in [&["sync", "status"][..], &["sync", "push", "--yes"]] {
        let out = run_sandboxed(&temp_dir, command);
        assert!(!out.stderr.contains("cannot tell"), "{}", shown(&out));
    }
}

// Reading a fifo waits for a writer that never comes, so the runs are bounded: without
// the guard they are killed and exit with no code.
#[test]
fn a_fifo_named_like_a_spec_is_named_and_never_waited_on() {
    let temp_dir = changed_below(&valid_spec("bat"));
    let packages = temp_dir.path().join("packages");
    let ghost = packages.join("ghost.yml");
    nix::unistd::mkfifo(&ghost, nix::sys::stat::Mode::S_IRWXU).unwrap();
    let run = |args: &[&str]| {
        let out = sandboxed_command(&temp_dir)
            .args(args)
            .timeout(std::time::Duration::from_secs(20))
            .output()
            .unwrap();
        let printed = [out.stdout, out.stderr].concat();
        (out.status.code(), String::from_utf8(printed).unwrap())
    };
    let said = "Could not read all of the spec 'ghost.yml', so selfie cannot tell whether the \
                changed files below its directory are private.";

    // The drift check refuses the fifo as well, which is what fails the status.
    let (code, status) = run(&["sync", "status"]);
    assert_eq!(code, Some(FAILED), "{status}");
    assert_eq!(status.matches(said).count(), 1, "{status}");

    // A changed spec makes the push look for collisions in every other spec too.
    fs::write(
        packages.join("fd.yml"),
        format!("{}# changed\n", valid_spec("fd")),
    )
    .unwrap();
    let (code, push) = run(&["sync", "push", "--yes"]);
    assert_eq!(code, Some(0), "{push}");
    assert_eq!(push.matches(said).count(), 1, "{push}");

    let (code, clean) = run(&["sync", "status"]);
    assert_eq!(code, Some(FAILED), "{clean}");
    assert!(!clean.contains("Could not read"), "{clean}");
}

fn spec_with(extra: &str) -> String {
    format!(
        "{}dotfiles:\n  - source: bat/netrc\n    target: ~/.netrc\n    {extra}\n",
        valid_spec("bat")
    )
}

fn spec_with_mode(mode: &str) -> String {
    spec_with(&format!("mode: {mode}"))
}

// Whoever wrote an entry selfie refuses may have meant to keep its file private, so it is
// taken for private, and the warning says why.
#[test]
fn the_file_of_a_refused_entry_is_named_as_private() {
    for (extra, reason) in [
        ("mode: 0600", "'mode' is a number without quotes"),
        ("mode: \"4644\"", "setuid, setgid or sticky"),
        ("mod: \"0600\"", "'mod'"),
        (
            "command: op read x",
            "set exactly one of 'source' or 'command'",
        ),
        (
            "vars: {k: op read x}\n    mode: \"0644\"",
            "which lets the group or others reach a file",
        ),
    ] {
        for (command, said) in [
            (
                &["sync", "status"][..],
                "'bat/netrc' has changed, and selfie refuses its entry, so it is taken for \
                 private: ",
            ),
            (
                &["sync", "push", "--yes"],
                "This push commits the file of an entry selfie refuses, so taken for private (",
            ),
        ] {
            let temp_dir = changed_below(&spec_with(extra));
            let out = run_sandboxed(&temp_dir, command);
            let warnings: Vec<&str> = out
                .stderr
                .lines()
                .filter(|line| line.contains(said))
                .collect();
            let [warning] = warnings[..] else {
                panic!("{extra}: {}", shown(&out));
            };
            assert!(warning.contains(reason), "{extra}: {warning}");
            assert!(!out.stderr.contains("cannot tell"), "{}", shown(&out));
        }
    }
    let temp_dir = changed_below(&spec_with_mode("\"0644\""));
    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
    assert!(!out.stderr.contains("private"), "{}", shown(&out));
}

// A misspelled key above the entries can hide the entry that would call a file private.
#[test]
fn a_spec_with_an_unknown_key_above_its_entries_is_named() {
    let hidden = spec_with_mode("\"0600\"").replace("dotfiles:", "dotfilez:");
    for command in [&["sync", "status"][..], &["sync", "push", "--yes"]] {
        let out = run_sandboxed(&changed_below(&hidden), command);
        let said = "Could not read all of the spec 'bat.yml', so selfie cannot tell whether";
        assert_eq!(out.stderr.matches(said).count(), 1, "{}", shown(&out));
    }
}

// A push that carries the spec itself is refused for the mode, before it warns.
#[test]
fn a_push_of_a_spec_with_an_unusable_mode_is_refused() {
    for (mode, reason) in [
        ("0600", "'mode' is a number without quotes"),
        ("\"4755\"", "setuid, setgid or sticky"),
        (
            "\"0200\"",
            "'mode' is '0200', which does not let you read the target",
        ),
    ] {
        let temp_dir = changed_below(&spec_with_mode("\"0600\""));
        let spec = temp_dir.path().join("packages/bat.yml");
        fs::write(spec, spec_with_mode(mode)).unwrap();
        let remote = temp_dir.path().join("remote.git");
        let before = git_output(&remote, &["rev-parse", "main"]);

        let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

        assert_eq!(out.code, Some(FAILED), "{}", shown(&out));
        assert!(out.stderr.contains(reason), "{}", shown(&out));
        assert_eq!(git_output(&remote, &["rev-parse", "main"]), before);
    }
}

// Status names each changed file its specs call private, before any push.
#[test]
fn status_names_the_changed_files_of_private_entries() {
    let temp_dir = private_changes();

    let out = run_sandboxed(&temp_dir, &["sync", "status"]);

    let named: Vec<&str> = out
        .stderr
        .lines()
        .filter(|line| line.contains("of a private entry"))
        .collect();
    assert_eq!(named.len(), 2, "{}", shown(&out));
    for (line, file) in named.iter().zip(["bat/netrc", "bat/token"]) {
        assert!(
            line.contains(&format!(
                "'{file}' is the file of a private entry and has changed. A push would send its \
                 content to the remote."
            )),
            "{}",
            shown(&out)
        );
    }
}

// A push refused for want of a terminal to ask on commits nothing, so its warning
// says what a push would commit.
#[test]
fn a_refused_push_says_which_private_files_a_push_would_commit() {
    let temp_dir = private_changes();
    let before = remote_files(&temp_dir);

    let out = run_sandboxed(&temp_dir, &["sync", "push"]);

    assert_eq!(out.code, Some(USAGE), "{}", shown(&out));
    assert!(
        out.stderr.contains("needs a terminal to ask on"),
        "{}",
        shown(&out)
    );
    let said = "A push would commit files of a private entry: 'bat/netrc', 'bat/token'. Anyone \
                who can read the remote can read what it pushes, so keep a file that holds a \
                secret out of the repository.";
    assert_eq!(out.stderr.matches(said).count(), 1, "{}", shown(&out));
    assert_eq!(remote_files(&temp_dir), before);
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

// A git clone below a package is named and left out, whatever the flags, and the
// rest of the package is pushed. git would record an empty pointer to one with a
// commit, and refuse one without.
#[test]
fn a_nested_clone_is_left_out_of_a_push_and_named() {
    for has_commit in [false, true] {
        for flags in [
            &[][..],
            &["--include-ungrouped"],
            &["--batch", "--include-ungrouped"],
        ] {
            let case = format!("commit: {has_commit}, {flags:?}");
            let temp_dir = pushed_repo();
            let clone = temp_dir.path().join("packages/bat/plugin");
            fs::create_dir_all(&clone).unwrap();
            fs::write(temp_dir.path().join("packages/bat/config"), "x\n").unwrap();
            git(&clone, &["init", "-q"]);
            if has_commit {
                git(&clone, &["commit", "-q", "--allow-empty", "-m", "x"]);
            }

            let args = [&["sync", "push", "--yes"], flags].concat();
            let out = run_sandboxed(&temp_dir, &args);

            assert_eq!(out.code, Some(CLEAN), "{case}: {}", shown(&out));
            let named = "Not committed, because it is a git repository of its own: 'bat/plugin'.";
            assert!(out.stderr.contains(named), "{case}: {}", shown(&out));
            assert_eq!(
                git_output(
                    &temp_dir.path().join("remote.git"),
                    &["ls-tree", "-r", "--name-only", "main"]
                ),
                "bat.yml\nbat/config\nfd.yml",
                "{case}"
            );
        }
    }
}

// The repository has its specs in `packages/`, `nvim` and `lua` both being packages.
// Each file goes in its package's commit by its place, and what no package owns stays
// here, YAML included.
#[test]
fn each_file_is_committed_with_the_package_its_place_names() {
    let temp_dir = setup_default_test_config();
    let root = temp_dir.path().join("packages");
    let packages = root.join("packages");
    let config = temp_dir.path().join(".config/selfie/config.yaml");
    let settings = fs::read_to_string(&config).unwrap();
    let configured = settings.replace(root.to_str().unwrap(), packages.to_str().unwrap());
    assert_ne!(configured, settings);
    fs::write(&config, configured).unwrap();
    fs::create_dir_all(&packages).unwrap();
    for name in ["nvim", "lua"] {
        fs::write(packages.join(format!("{name}.yml")), valid_spec(name)).unwrap();
    }
    package_repo_with_remote(&temp_dir);
    for file in [
        ".github/workflows/ci.yml",
        "README.md",
        "nvim/init.lua",
        "packages/editors/nvim/init.lua",
        "packages/lua/init.lua",
        "packages/misc/notes.yaml",
        "packages/nvim/init.lua",
        "packages/nvim/lua/init.lua",
        "packages/nvim/lua/plugins/ui.lua",
    ] {
        fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
        fs::write(root.join(file), "x\n").unwrap();
    }

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    let log = ["log", "-2", "--format=%s", "--name-only", "--reverse"];
    assert_eq!(
        git_output(&root, &log),
        "chore(lua): update dotfile\n\npackages/lua/init.lua\n\
         chore(nvim): update dotfile\n\npackages/nvim/init.lua\n\
         packages/nvim/lua/init.lua\npackages/nvim/lua/plugins/ui.lua"
    );
    assert_eq!(
        git_output(&root, &["status", "--porcelain", "-uall"]),
        "?? .github/workflows/ci.yml\n?? README.md\n?? nvim/init.lua\n\
         ?? packages/editors/nvim/init.lua\n?? packages/misc/notes.yaml"
    );
}
