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
    assert_eq!(line.trim(), "1 file deleted, not yet committed");
}

// A spec written again after `git rm` looks as one that `git rm --cached` left on disk
// does, so it is neither checked nor pushed until the user adds it.
#[test]
fn a_spec_rewritten_after_git_rm_waits_for_git_add() {
    let valid = format!("{}description: rewritten\n", valid_spec("bat"));
    for (content, code) in [
        (valid.as_str(), CLEAN),
        ("environments: [not, a, map\n", FAILED),
    ] {
        let temp_dir = pushed_repo();
        let packages = temp_dir.path().join("packages");
        let sent = || {
            git_output(
                &temp_dir.path().join("remote.git"),
                &["show", "main:bat.yml"],
            )
        };
        let before = sent();
        git(&packages, &["rm", "-q", "bat.yml"]);
        fs::write(packages.join("bat.yml"), content).unwrap();

        let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

        assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
        let why = "because it was removed from git's index and is still on disk";
        assert_eq!(left_out(&out.stderr, why), ["bat.yml"], "{}", shown(&out));
        assert_eq!(sent(), before);

        git(&packages, &["add", "bat.yml"]);
        let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

        assert_eq!(out.code, Some(code), "{}", shown(&out));
        if code == CLEAN {
            assert_eq!(sent(), valid.trim());
        } else {
            assert!(out.stderr.contains("failed validation"), "{}", shown(&out));
            assert_eq!(sent(), before);
        }
    }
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
    assert_eq!(
        line.trim(),
        "1 file added, 1 deleted (2 staged), not yet committed"
    );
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
    assert!(!shown(&out).contains("no package owns"), "{}", shown(&out));
    assert_eq!(remote_files(&temp_dir), "fd.yml");
    assert_eq!(git_output(&packages, &["status", "--porcelain"]), "");
}

// A pushed repository with changes since: two files of the private entries of `bat`,
// one named by its spec for another environment, a link to one of them, a file private by
// its own mode, and two that are not private. The files whose entry names a mode are at
// one that answers the other way.
fn private_changes() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt as _;

    let temp_dir = setup_default_test_config();
    let packages = temp_dir.path().join("packages");
    fs::write(
        packages.join("bat.yml"),
        format!(
            "{}  elsewhere:\n    install: \"true\"\n    dotfiles:\n      - source: bat/token\n        target: ~/.token\n        \
             mode: \"0400\"\ndotfiles:\n  - source: bat/netrc\n    target: ~/.netrc\n    \
             mode: \"0600\"\n  - source: bat/key\n    target: ~/.key\n  \
             - source: bat/config\n    target: ~/.batrc\n  \
             - source: bat/shared\n    target: ~/.shared\n    mode: \"0644\"\n",
            valid_spec("bat")
        ),
    )
    .unwrap();
    fs::write(packages.join("fd.yml"), valid_spec("fd")).unwrap();
    let sources = packages.join("bat");
    fs::create_dir_all(&sources).unwrap();
    for name in ["netrc", "token", "key", "config", "shared"] {
        fs::write(sources.join(name), "old\n").unwrap();
    }
    package_repo_with_remote(&temp_dir);
    for (name, mode) in [
        ("netrc", 0o644),
        ("token", 0o644),
        ("key", 0o600),
        ("config", 0o644),
        ("shared", 0o600),
    ] {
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
            let on_disk = "commits the file of an entry with no `mode`, taken for private because \
                           only you can access the file or its target: 'bat/key'.";
            assert_eq!(out.stderr.matches(on_disk).count(), 1, "{}", shown(&out));
            for shared in ["bat/config", "bat/shared"] {
                assert!(!out.stderr.contains(shared), "{}", shown(&out));
            }
        }
    }
}

// A checkout leaves the repository's copy at the umask's mode, so the target on this
// machine says that the file is locked down. The target of an entry this environment does
// not deploy says nothing about it. Of two entries of its own for one target, which deploy
// refuses, each counts.
#[test]
fn an_owner_only_target_makes_the_file_it_is_deployed_from_private() {
    use std::os::unix::fs::PermissionsExt as _;

    let entry = |indent: &str, target: &str, mode: &str| {
        format!(
            "{indent}dotfiles:\n{indent}  - source: bat/netrc\n{indent}    target: {target}\n{mode}"
        )
    };
    let shared =
        |target: &str, mode: &str| format!("{}{}", valid_spec("bat"), entry("", target, mode));
    let of = |environment: &str| {
        format!(
            "name: bat\nenvironments:\n  {environment}:\n    install: \"true\"\n{}",
            entry("    ", "~/.netrc", "")
        )
    };
    let elsewhere = format!("{}  elsewhere:\n    install: \"true\"\n", valid_spec("bat"));
    let elsewhere = format!("{elsewhere}{}", entry("    ", "~/.netrc", ""));
    // The shared entry, and one of `environment` for the same target.
    let overridden_in = |environment: &str| {
        format!(
            "name: bat\nenvironments:\n  {environment}:\n    install: \"true\"\n    dotfiles:\n      \
             - source: bat/other\n        target: ~/.netrc\n{}",
            entry("", "~/.netrc", "")
        )
    };
    let twice = overridden_in(SELFIE_ENV).replace(
        "\ndotfiles:",
        "\n      - source: bat/netrc\n        target: ~/.netrc\ndotfiles:",
    );
    for (spec, on_target, named) in [
        (shared("~/.netrc", ""), 0o600, true),
        (twice, 0o600, true),
        (overridden_in(SELFIE_ENV), 0o600, false),
        (overridden_in("elsewhere"), 0o600, true),
        (of(SELFIE_ENV), 0o600, true),
        (elsewhere, 0o600, false),
        (shared("~/.netrc", ""), 0o644, false),
        (shared("~/.netrc", "    mode: \"0644\"\n"), 0o600, false),
        (shared("~/.absent", ""), 0o600, false),
    ] {
        for command in [&["sync", "status"][..], &["sync", "push", "--yes"]] {
            let temp_dir = changed_below(&spec);
            let set = |path: &str, mode| {
                let file = temp_dir.path().join(path);
                fs::set_permissions(file, fs::Permissions::from_mode(mode)).unwrap();
            };
            fs::write(temp_dir.path().join(".netrc"), "mine\n").unwrap();
            set(".netrc", on_target);
            set("packages/bat/netrc", 0o644);

            let out = run_sandboxed(&temp_dir, command);

            assert_eq!(
                out.stderr.contains("only you can access the"),
                named,
                "{command:?}, {on_target:o}\n{spec}\n{}",
                shown(&out)
            );
        }
    }
}

// Deploy does not use a standalone dotfile spec whose name a package spec has, so what is at
// its target says nothing about its file.
#[test]
fn the_target_of_a_spec_a_package_sets_aside_makes_no_file_private() {
    use std::os::unix::fs::PermissionsExt as _;

    for (set_aside, named) in [(false, true), (true, false)] {
        let temp_dir = setup_default_test_config();
        let packages = temp_dir.path().join("packages");
        let dots = packages.join("dots");
        let config = temp_dir.path().join(".config/selfie/config.yaml");
        let mut settings = fs::read_to_string(&config).unwrap();
        settings.push_str(&format!("\ndotfiles_directory: {}\n", dots.display()));
        fs::write(&config, settings).unwrap();
        fs::create_dir_all(dots.join("bat")).unwrap();
        let spec = "name: bat\ndotfiles:\n  - source: bat/netrc\n    target: ~/.netrc\n";
        fs::write(dots.join("bat.yml"), spec).unwrap();
        fs::write(dots.join("bat/netrc"), "old\n").unwrap();
        let package = if set_aside { "bat" } else { "fd" };
        fs::write(packages.join(format!("{package}.yml")), valid_spec(package)).unwrap();
        package_repo_with_remote(&temp_dir);
        fs::write(dots.join("bat/netrc"), "new\n").unwrap();
        let target = temp_dir.path().join(".netrc");
        fs::write(&target, "mine\n").unwrap();
        for (file, mode) in [(&target, 0o600), (&dots.join("bat/netrc"), 0o644)] {
            fs::set_permissions(file, fs::Permissions::from_mode(mode)).unwrap();
        }

        let out = run_sandboxed(&temp_dir, &["sync", "status"]);

        assert_eq!(
            out.stderr.contains("only you can access the"),
            named,
            "{set_aside}: {}",
            shown(&out)
        );
    }
}

// Two entries can copy one file. The spec's own word that it is private is the reason
// given, then the file's mode, then a refusal, in either order.
#[test]
fn a_file_two_entries_copy_is_named_once_for_the_plainer_reason() {
    use std::os::unix::fs::PermissionsExt as _;

    let by_mode = ("mode: \"0600\"", "of a private entry");
    let by_disk = ("", "only you can access the file or its target");
    let refused = ("mod: \"0600\"", "of an entry selfie refuses");
    for (plainer, other) in [(by_mode, by_disk), (by_disk, refused), (by_mode, refused)] {
        for entries in [[plainer.0, other.0], [other.0, plainer.0]] {
            let spec = |target: &str, key: &str| {
                format!("  - source: bat/netrc\n    target: ~/{target}\n    {key}\n")
            };
            let temp_dir = changed_below(&format!(
                "{}dotfiles:\n{}{}",
                valid_spec("bat"),
                spec("a", entries[0]),
                spec("b", entries[1])
            ));
            let file = temp_dir.path().join("packages/bat/netrc");
            fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();

            let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

            assert_eq!(out.code, Some(CLEAN), "{entries:?}: {}", shown(&out));
            let said = out.stderr.matches("Anyone who can read the remote").count();
            assert_eq!(said, 1, "{entries:?}: {}", shown(&out));
            assert!(
                out.stderr.contains(plainer.1),
                "{entries:?}: {}",
                shown(&out)
            );
        }
    }
}

// No push sends what is in a file removed from the index, ignored or not, so neither
// status nor a push says that one would.
#[test]
fn a_private_file_removed_from_the_index_is_not_said_to_be_sent() {
    for ignored in [false, true] {
        let temp_dir = private_changes();
        let packages = temp_dir.path().join("packages");
        git(&packages, &["rm", "-q", "--cached", "bat/netrc"]);
        if ignored {
            fs::create_dir_all(packages.join(".git/info")).unwrap();
            fs::write(packages.join(".git/info/exclude"), "netrc\n").unwrap();
        }

        let status = run_sandboxed(&temp_dir, &["sync", "status"]);
        assert!(status.stderr.contains("bat/token"), "{}", shown(&status));
        assert!(!shown(&status).contains("bat/netrc"), "{}", shown(&status));

        let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
        assert_eq!(push.code, Some(CLEAN), "{}", shown(&push));
        let said = "commits the file of a private entry: 'bat/token'.";
        assert!(push.stderr.contains(said), "{}", shown(&push));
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

// A warning refuses the push of a changed spec. The mode of a shared entry that this
// environment overrides draws none, also when the two targets are one file only for this
// home directory.
#[test]
fn an_unreadable_mode_refuses_a_push_only_for_an_entry_used_here() {
    for (environment, absolute, code) in [
        (SELFIE_ENV, false, CLEAN),
        (SELFIE_ENV, true, CLEAN),
        ("elsewhere", false, FAILED),
    ] {
        let temp_dir = changed_below(&spec_with_mode("\"0600\""));
        let packages = temp_dir.path().join("packages");
        let target = if absolute {
            // The home directory is compared with its links resolved.
            let home = temp_dir.path().canonicalize().unwrap();
            home.join(".netrc").display().to_string()
        } else {
            "~/.netrc".to_string()
        };
        fs::write(packages.join("bat/other"), "other\n").unwrap();
        let spec = format!(
            "name: bat\ndotfiles:\n  - source: bat/netrc\n    target: ~/.netrc\n    mode: \
             \"0200\"\nenvironments:\n  {environment}:\n    install: \"true\"\n    dotfiles:\n      \
             - source: bat/other\n        target: {target}\n"
        );
        fs::write(packages.join("bat.yml"), spec).unwrap();

        let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

        let case = format!("{environment}, {target}: {}", shown(&out));
        assert_eq!(out.code, Some(code), "{case}");
        let refused = out.stderr.contains("does not let you read the target");
        assert_eq!(refused, code == FAILED, "{case}");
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
    let on_disk = "'bat/key' has changed. Its entry has no `mode`, and only you can access the file or \
                   its target, so it is taken for private. A push would send its content to the \
                   remote.";
    assert_eq!(out.stderr.matches(on_disk).count(), 1, "{}", shown(&out));
    for shared in ["bat/config", "bat/shared"] {
        assert!(!out.stderr.contains(shared), "{}", shown(&out));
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
            let why = "it is a git repository of its own";
            assert_eq!(left_out(&out.stderr, why), ["bat/plugin"], "{case}");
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

// What the preview in `stdout` lists: a letter for the change and the path, as
// `git show --name-status` gives them.
fn listed(stdout: &str) -> Vec<String> {
    let marks = [("added:", "A"), ("modified:", "M"), ("deleted:", "D")];
    stdout
        .lines()
        .filter_map(|line| {
            let (mark, path) = line.trim().split_once(' ')?;
            let (_, letter) = marks.iter().find(|(name, _)| *name == mark)?;
            Some(format!("{letter}\t{}", path.trim()))
        })
        .collect()
}

// The paths `stderr` lists below the warning that gives `why`, or none without one.
fn left_out(stderr: &str, why: &str) -> Vec<String> {
    let mut lines = stderr.lines();
    let Some(warning) = lines.find(|line| line.contains(why)) else {
        return Vec::new();
    };
    let paths: Vec<_> = lines
        .map_while(|line| line.strip_prefix("     "))
        .map(str::to_string)
        .collect();
    let noun = if paths.len() == 1 {
        "changed path is"
    } else {
        "changed paths are"
    };
    let count = format!("{} {noun} not committed", paths.len());
    assert!(warning.contains(&count), "{stderr}");
    paths
}

// The preview lists what the commits record, path for path: not an edit staged and
// then reverted on disk, nor a new file staged and then deleted, and a file a
// directory replaced as deleted. A file no package owns is committed only when that is
// asked for, in one commit or in several, and is named otherwise.
#[test]
fn a_push_commits_the_paths_it_lists_and_names_the_ones_it_leaves_out() {
    for batch in [false, true] {
        for include in [false, true] {
            let case = format!("batch: {batch}, include: {include}");
            let temp_dir = pushed_repo();
            let packages = temp_dir.path().join("packages");
            fs::create_dir(packages.join("bat")).unwrap();
            for source in ["bat/config", "bat/theme"] {
                fs::write(packages.join(source), "x\n").unwrap();
            }
            git(&packages, &["add", "bat"]);
            git(&packages, &["commit", "-q", "-m", "sources"]);
            git(&packages, &["push", "-q"]);
            let spec = fs::read(packages.join("bat.yml")).unwrap();
            fs::write(packages.join("bat.yml"), "x\n").unwrap();
            fs::write(packages.join("bat/ghost"), "x\n").unwrap();
            git(&packages, &["add", "bat.yml", "bat/ghost"]);
            fs::write(packages.join("bat.yml"), spec).unwrap();
            fs::remove_file(packages.join("bat/ghost")).unwrap();
            fs::write(packages.join("bat/config"), "y\n").unwrap();
            fs::remove_file(packages.join("bat/theme")).unwrap();
            fs::create_dir(packages.join("bat/theme")).unwrap();
            fs::write(packages.join("bat/theme/dark"), "x\n").unwrap();
            fs::remove_file(packages.join("fd.yml")).unwrap();
            fs::write(packages.join("README.md"), "x\n").unwrap();
            fs::write(packages.join("notes"), "x\n").unwrap();
            git(&packages, &["add", "notes"]);
            let mut args = vec!["sync", "push", "--yes"];
            args.extend(batch.then_some("--batch"));
            args.extend(include.then_some("--include-ungrouped"));

            let out = run_sandboxed(&temp_dir, &args);

            assert_eq!(out.code, Some(CLEAN), "{case}: {}", shown(&out));
            let commits = match (batch, include) {
                (true, _) => 1,
                (false, false) => 2,
                (false, true) => 3,
            };
            let range = format!("HEAD~{commits}..HEAD");
            let log = ["log", "--format=", "--name-status", "--no-renames", &range];
            let recorded = git_output(&packages, &log);
            let mut recorded: Vec<_> = recorded.lines().filter(|line| !line.is_empty()).collect();
            let mut preview = listed(&out.stdout);
            recorded.sort_unstable();
            preview.sort_unstable();
            assert_eq!(preview, recorded, "{case}: {}", shown(&out));

            let mut expected = vec![
                "A\tbat/theme/dark",
                "D\tbat/theme",
                "D\tfd.yml",
                "M\tbat/config",
            ];
            let mut no_package = vec!["README.md", "notes"];
            if include {
                expected.extend(["A\tREADME.md", "A\tnotes"]);
                expected.sort_unstable();
                no_package.clear();
            }
            assert_eq!(preview, expected, "{case}");
            let left_out = |why| left_out(&out.stderr, why);
            assert_eq!(left_out("no package owns"), no_package, "{case}");
            assert_eq!(left_out("last commit"), ["bat/ghost", "bat.yml"], "{case}");
        }
    }
}

// A spec replaced by a directory is one commit that says so, with what is in the
// directory, which no package would own by its place.
#[test]
fn a_spec_replaced_by_a_directory_is_pushed_in_one_commit() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    fs::remove_file(packages.join("bat.yml")).unwrap();
    fs::create_dir(packages.join("bat.yml")).unwrap();
    fs::write(packages.join("bat.yml/inner"), "x\n").unwrap();

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    let expected = ["D\tbat.yml", "A\tbat.yml/inner"];
    assert_eq!(listed(&out.stdout), expected, "{}", shown(&out));
    let log = ["log", "-1", "--format=", "--name-status"];
    assert_eq!(git_output(&packages, &log), expected.join("\n"));
    assert_eq!(git_output(&packages, &["status", "--porcelain"]), "");
}

// A home directory's worth of files left out is counted, and the first are named.
#[test]
fn a_push_names_only_the_first_of_many_paths_left_out() {
    let temp_dir = pushed_repo();
    for n in 100..125 {
        fs::write(temp_dir.path().join(format!("packages/{n}")), "x\n").unwrap();
    }

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    let mut lines = out.stderr.lines();
    let warning = lines.next().unwrap_or_default();
    assert!(
        warning.contains("25 changed paths are not committed, because no package owns them"),
        "{}",
        shown(&out)
    );
    let mut expected: Vec<_> = (100..120).map(|n| format!("     {n}")).collect();
    expected.push("     and 5 more".to_string());
    assert_eq!(lines.collect::<Vec<_>>(), expected);
}

// git records a new file in a directory whose case changed under the spelling it has for
// the directory, and the list has the one on disk. That commit is refused rather than
// made as something else, and the output says what became of the one before it.
#[test]
fn a_new_file_in_a_directory_renamed_by_case_is_refused_when_git_spells_it_otherwise() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    fs::create_dir(packages.join("fd")).unwrap();
    fs::write(packages.join("fd/config"), "x\n").unwrap();
    git(&packages, &["add", "fd"]);
    git(&packages, &["commit", "-q", "-m", "source"]);
    git(&packages, &["push", "-q"]);
    fs::rename(packages.join("fd"), packages.join("tmp")).unwrap();
    fs::rename(packages.join("tmp"), packages.join("Fd")).unwrap();
    fs::write(packages.join("Fd/new"), "x\n").unwrap();
    let edited = format!("{}description: x\n", valid_spec("bat"));
    fs::write(packages.join("bat.yml"), edited).unwrap();
    let before = git_output(&packages, &["rev-parse", "origin/main"]);

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    // A case-sensitive volume has two directories, and git records what is listed.
    if !packages.join("fd").exists() {
        assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
        assert_eq!(git_output(&packages, &["status", "--porcelain"]), "");
        return;
    }
    assert_eq!(out.code, Some(FAILED), "{}", shown(&out));
    assert!(
        out.stderr.contains(&not_as_listed("Fd/new", 1)),
        "{}",
        shown(&out)
    );
    let subjects = ["log", "--format=%s", "origin/main..HEAD"];
    assert_eq!(
        git_output(&packages, &subjects),
        "chore(bat): update package spec"
    );
    let remote = git_output(&temp_dir.path().join("remote.git"), &["rev-parse", "main"]);
    assert_eq!(remote, before);

    // The file is staged under git's spelling now, and that is what is listed.
    let again = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(again.code, Some(CLEAN), "{}", shown(&again));
    assert_eq!(listed(&again.stdout), ["A\tfd/new"], "{}", shown(&again));
    let remote = git_output(
        &temp_dir.path().join("remote.git"),
        &["ls-tree", "--name-only", "main", "fd/"],
    );
    assert_eq!(remote, "fd/config\nfd/new");
}

// What a push says when the commit it was to make would not do to `path` what it
// listed, after it made `kept` commits.
fn not_as_listed(path: &str, kept: usize) -> String {
    let kept = match kept {
        0 => "",
        1 => ". The commit made before it is in your repository and was not pushed",
        _ => unreachable!("no test makes more"),
    };
    format!(
        "Failed to commit: the commit would not do to '{path}' what was listed, so it was not \
         made. The file changed since, or git records it in another way than selfie expects. \
         Push again to see it as it is now, and if that fails too, commit it with git{kept}"
    )
}

// A file that replaces a directory with the files of two packages removes both, and one
// package's commit lists only its own. It is refused, and no removal goes out that its
// commit did not show.
#[test]
fn a_file_in_the_place_of_two_packages_files_is_refused() {
    let temp_dir = setup_default_test_config();
    let packages = temp_dir.path().join("packages");
    let config = temp_dir.path().join(".config/selfie/config.yaml");
    let mut settings = fs::read_to_string(&config).unwrap();
    settings.push_str(&format!(
        "\ndotfiles_directory: {}\n",
        packages.join("dots").display()
    ));
    fs::write(&config, settings).unwrap();
    fs::create_dir(packages.join("dots")).unwrap();
    for name in ["one", "two"] {
        let spec = format!("name: {name}\n");
        fs::write(packages.join(format!("dots/{name}.yml")), spec).unwrap();
    }
    package_repo_with_remote(&temp_dir);
    let before = git_output(&packages, &["rev-parse", "HEAD"]);
    fs::remove_dir_all(packages.join("dots")).unwrap();
    fs::write(packages.join("dots"), "x\n").unwrap();

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(out.code, Some(FAILED), "{}", shown(&out));
    let refusal = not_as_listed("dots/two.yml", 0);
    assert!(out.stderr.contains(&refusal), "{}", shown(&out));
    assert_eq!(git_output(&packages, &["rev-parse", "HEAD"]), before);

    // One commit for all packages holds the file and both removals.
    let batch = run_sandboxed(&temp_dir, &["sync", "push", "--yes", "--batch"]);

    assert_eq!(batch.code, Some(CLEAN), "{}", shown(&batch));
    let log = ["log", "-1", "--format=", "--name-status", "--no-renames"];
    assert_eq!(
        git_output(&packages, &log),
        "A\tdots\nD\tdots/one.yml\nD\tdots/two.yml"
    );
}

// Committing the removal of a file leaves what is staged in its directory's place in the
// index, so that is still named.
#[test]
fn a_staged_file_where_a_directory_was_removed_is_named_beside_the_removal() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    fs::create_dir_all(packages.join("bat/themes")).unwrap();
    fs::write(packages.join("bat/themes/a"), "x\n").unwrap();
    git(&packages, &["add", "bat"]);
    git(&packages, &["commit", "-q", "-m", "source"]);
    git(&packages, &["push", "-q"]);
    fs::remove_dir_all(packages.join("bat/themes")).unwrap();
    fs::write(packages.join("bat/themes"), "x\n").unwrap();
    git(&packages, &["add", "bat"]);
    fs::remove_file(packages.join("bat/themes")).unwrap();

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    assert_eq!(listed(&out.stdout), ["D\tbat/themes/a"], "{}", shown(&out));
    let why = "because on disk it matches the last commit";
    assert_eq!(
        left_out(&out.stderr, why),
        ["bat/themes"],
        "{}",
        shown(&out)
    );
    let staged = ["diff", "--cached", "--name-status"];
    assert_eq!(git_output(&packages, &staged), "A\tbat/themes");
}

// git cannot hold a staged file beside a directory of its name, or in one a file replaces,
// so the push that commits the other drops it. Its content is nowhere else by then. A
// staged file that nothing replaces stays, as `why` says.
#[test]
fn a_staged_file_the_push_drops_from_the_index_is_named() {
    let why = "because on disk it matches the last commit";
    for (staged, committed) in [
        ("bat", "bat/lua/init.lua"),
        ("bat/lua/init.lua", "bat/lua"),
        ("bat/gone", "bat/init.lua"),
    ] {
        let temp_dir = pushed_repo();
        let packages = temp_dir.path().join("packages");
        let write = |file: &str| {
            fs::create_dir_all(packages.join(file).parent().unwrap()).unwrap();
            fs::write(packages.join(file), "x\n").unwrap();
        };
        write(staged);
        git(&packages, &["add", staged]);
        fs::remove_file(packages.join(staged)).unwrap();
        if staged.starts_with(committed) {
            fs::remove_dir(packages.join(committed)).unwrap();
        }
        write(committed);

        let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

        assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
        assert_eq!(listed(&out.stdout), [format!("A\t{committed}")]);
        let in_index = git_output(&packages, &["ls-files"]);
        let kept = in_index.lines().any(|file| file == staged);
        assert_eq!(kept, staged == "bat/gone", "{in_index}");
        let says = format!("This push drops the staged file '{staged}' from git's index");
        assert_eq!(out.stderr.contains(&says), !kept, "{}", shown(&out));
        let left: &[&str] = if kept { &[staged] } else { &[] };
        assert_eq!(left_out(&out.stderr, why), left, "{}", shown(&out));
    }
}

// A file the user stopped tracking may hold what they mean to keep from the remote, so
// no push stages it, edited or not and whatever the flags. The rest of its package goes.
#[test]
fn a_file_removed_from_the_index_alone_is_never_pushed() {
    let flags: [&[&str]; 3] = [&[], &["--batch"], &["--batch", "--include-ungrouped"]];
    for flags in flags {
        for content in ["old\n", "token\n"] {
            let temp_dir = setup_default_test_config();
            let packages = temp_dir.path().join("packages");
            fs::write(packages.join("bat.yml"), valid_spec("bat")).unwrap();
            fs::create_dir(packages.join("bat")).unwrap();
            for file in ["bat/config", "bat/theme", "note"] {
                fs::write(packages.join(file), "old\n").unwrap();
            }
            package_repo_with_remote(&temp_dir);
            git(&packages, &["rm", "-q", "--cached", "bat/config", "note"]);
            for file in ["bat/config", "note"] {
                fs::write(packages.join(file), content).unwrap();
            }
            fs::write(packages.join("bat/theme"), "new\n").unwrap();

            let out = run_sandboxed(&temp_dir, &[&["sync", "push", "--yes"], flags].concat());

            assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
            assert_eq!(listed(&out.stdout), ["M\tbat/theme"], "{}", shown(&out));
            let why = "because each was removed from git's index and is still on disk";
            let left = left_out(&out.stderr, why);
            assert_eq!(left, ["bat/config", "note"], "{}", shown(&out));
            let remote = temp_dir.path().join("remote.git");
            for file in ["bat/config", "note"] {
                let sent = git_output(&remote, &["show", &format!("main:{file}")]);
                assert_eq!(sent, "old", "{file}");
                assert_eq!(fs::read_to_string(packages.join(file)).unwrap(), content);
            }
            let staged = ["diff", "--cached", "--name-status"];
            assert_eq!(git_output(&packages, &staged), "D\tbat/config\nD\tnote");
        }
    }
}

// git refuses to stage a file beyond a symlink. The push stops there, and says that the
// commit before it was made.
#[test]
fn a_source_beyond_a_symlink_stops_the_push_after_the_commits_before_it() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    fs::write(packages.join("fd.yml"), valid_spec("fd")).unwrap();
    fs::create_dir(packages.join("fd")).unwrap();
    fs::write(packages.join("fd/config"), "x\n").unwrap();
    git(&packages, &["add", "fd", "fd.yml"]);
    git(&packages, &["commit", "-q", "-m", "fd"]);
    git(&packages, &["push", "-q"]);
    let elsewhere = temp_dir.path().join("elsewhere");
    fs::rename(packages.join("fd"), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, packages.join("fd")).unwrap();
    fs::write(elsewhere.join("config"), "y\n").unwrap();
    let edited = format!("{}description: x\n", valid_spec("bat"));
    fs::write(packages.join("bat.yml"), edited).unwrap();

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(out.code, Some(FAILED), "{}", shown(&out));
    for part in [
        "Failed to stage files: git add: ",
        "is beyond a symbolic link",
        ". The commit made before it is in your repository and was not pushed",
    ] {
        assert!(out.stderr.contains(part), "{part}: {}", shown(&out));
    }
}

// A file removed from the index and ignored is one the user stopped tracking. A push
// commits its removal, edited or not, and never touches the file. The next has nothing
// to say of it.
#[test]
fn an_ignored_file_removed_from_the_index_is_pushed_as_a_removal() {
    for content in ["x\n", "token\n"] {
        let temp_dir = pushed_repo();
        let packages = temp_dir.path().join("packages");
        fs::write(packages.join("fd.yml"), valid_spec("fd")).unwrap();
        fs::create_dir(packages.join("fd")).unwrap();
        fs::write(packages.join("fd/config"), "x\n").unwrap();
        fs::write(packages.join(".gitignore"), "/fd/\n").unwrap();
        git(&packages, &["add", "-f", "fd", "fd.yml", ".gitignore"]);
        git(&packages, &["commit", "-q", "-m", "fd"]);
        git(&packages, &["push", "-q"]);
        git(&packages, &["rm", "-q", "--cached", "fd/config"]);
        fs::write(packages.join("fd/config"), content).unwrap();

        let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

        assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
        assert_eq!(listed(&out.stdout), ["D\tfd/config"], "{}", shown(&out));
        assert_eq!(remote_files(&temp_dir), ".gitignore\nbat.yml\nfd.yml");
        assert_eq!(
            fs::read_to_string(packages.join("fd/config")).unwrap(),
            content
        );
        assert_eq!(git_output(&packages, &["status", "--porcelain"]), "");

        let again = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
        assert_eq!(again.code, Some(CLEAN), "{}", shown(&again));
        assert!(!shown(&again).contains("fd/config"), "{}", shown(&again));
    }
}

// `git mv` to another case, undone with a plain `mv`, is still a rename to git.
#[test]
fn a_case_only_rename_undone_on_disk_is_pushed_as_the_rename_git_has() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    git(&packages, &["mv", "bat.yml", "Bat.yml"]);
    fs::rename(packages.join("Bat.yml"), packages.join("tmp")).unwrap();
    fs::rename(packages.join("tmp"), packages.join("bat.yml")).unwrap();
    if !packages.join("Bat.yml").exists() {
        return;
    }

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    let log = ["log", "-1", "--format=", "--name-status", "--no-renames"];
    assert_eq!(git_output(&packages, &log), "A\tBat.yml\nD\tbat.yml");
    let mut preview = listed(&out.stdout);
    preview.sort_unstable();
    assert_eq!(preview, ["A\tBat.yml", "D\tbat.yml"], "{}", shown(&out));
}

// Files left out keep the tree from being clean, so a push with nothing else to do
// does not call it that. A message given for them is refused while a commit waits,
// and the refusal names them.
#[test]
fn a_push_that_leaves_everything_out_does_not_call_the_tree_clean() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    let before = git_output(&packages, &["rev-parse", "HEAD"]);
    fs::write(packages.join("README.md"), "x\n").unwrap();
    let nightly = ["sync", "push", "--yes", "--batch", "--message", "nightly"];
    let names_it = |stderr: &str| left_out(stderr, "no package owns") == ["README.md"];

    for args in [&nightly[..3], &nightly[..4], &nightly] {
        let out = run_sandboxed(&temp_dir, args);

        assert_eq!(out.code, Some(CLEAN), "{args:?}: {}", shown(&out));
        assert!(names_it(&out.stderr), "{args:?}: {}", shown(&out));
        assert!(
            out.stdout
                .contains("Nothing to push — no package has changes"),
            "{args:?}: {}",
            shown(&out)
        );
        assert!(!shown(&out).contains("clean"), "{args:?}: {}", shown(&out));
    }
    assert_eq!(git_output(&packages, &["rev-parse", "HEAD"]), before);

    git(
        &packages,
        &["commit", "-q", "--allow-empty", "-m", "waiting"],
    );
    let refused = run_sandboxed(&temp_dir, &nightly);
    assert_eq!(refused.code, Some(FAILED), "{}", shown(&refused));
    assert!(names_it(&refused.stderr), "{}", shown(&refused));
    assert!(
        refused
            .stderr
            .contains("1 commit is already made and waiting"),
        "{}",
        shown(&refused)
    );
}

// A file staged and then restored on disk gives the commit nothing to record, so it
// is not listed as part of it. It stays staged, and a push with nothing else to do
// does not call the tree clean.
#[test]
fn a_staged_edit_reverted_on_disk_is_not_listed_as_committed() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    let original = fs::read(packages.join("bat.yml")).unwrap();
    let edited = format!("{}description: x\n", valid_spec("bat"));
    fs::write(packages.join("bat.yml"), edited).unwrap();
    git(&packages, &["add", "bat.yml"]);
    fs::write(packages.join("bat.yml"), original).unwrap();
    let fd = format!("{}description: x\n", valid_spec("fd"));
    fs::write(packages.join("fd.yml"), fd).unwrap();
    let names_it = |stderr: &str| left_out(stderr, "matches the last commit") == ["bat.yml"];

    let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes", "--batch"]);
    assert_eq!(push.code, Some(CLEAN), "{}", shown(&push));
    assert_eq!(listed(&push.stdout), ["M\tfd.yml"], "{}", shown(&push));
    assert!(names_it(&push.stderr), "{}", shown(&push));
    let log = ["log", "-1", "--format=", "--name-status"];
    assert_eq!(git_output(&packages, &log), "M\tfd.yml");

    let again = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
    assert_eq!(again.code, Some(CLEAN), "{}", shown(&again));
    assert!(names_it(&again.stderr), "{}", shown(&again));
    assert!(!shown(&again).contains("clean"), "{}", shown(&again));
    assert_eq!(
        git_output(&packages, &["diff", "--cached", "--name-only"]),
        "bat.yml"
    );
}

// A file `bat` no package owns is replaced by the package's directory. The two go
// together, so without the flag both wait, each named with its own reason.
#[test]
fn a_package_file_in_an_ungrouped_ones_place_waits_with_it() {
    for include in [false, true] {
        let temp_dir = pushed_repo();
        let packages = temp_dir.path().join("packages");
        fs::write(packages.join("bat"), "x\n").unwrap();
        git(&packages, &["add", "bat"]);
        git(&packages, &["commit", "-q", "-m", "bat"]);
        git(&packages, &["push", "-q"]);
        fs::remove_file(packages.join("bat")).unwrap();
        fs::create_dir(packages.join("bat")).unwrap();
        fs::write(packages.join("bat/config"), "x\n").unwrap();

        let mut args = vec!["sync", "push", "--yes"];
        args.extend(include.then_some("--include-ungrouped"));

        let out = run_sandboxed(&temp_dir, &args);

        assert_eq!(out.code, Some(CLEAN), "{include}: {}", shown(&out));
        let unowned = left_out(&out.stderr, "because no package owns");
        let replacing = left_out(&out.stderr, "takes the place of a deleted one");
        if include {
            assert_eq!(listed(&out.stdout), ["D\tbat", "A\tbat/config"]);
            assert!(
                unowned.is_empty() && replacing.is_empty(),
                "{}",
                shown(&out)
            );
            assert_eq!(git_output(&packages, &["status", "--porcelain"]), "");
        } else {
            assert_eq!(unowned, ["bat"], "{}", shown(&out));
            assert_eq!(replacing, ["bat/config"], "{}", shown(&out));
            assert!(listed(&out.stdout).is_empty(), "{}", shown(&out));
        }
    }
}

// A new file or link that was staged and then removed is in no commit, so it decides
// nothing for the package's file that took its place. Staging that file drops it from
// the index, and nothing is left to warn about.
#[test]
fn a_staged_path_that_was_never_committed_does_not_hold_back_what_replaced_it() {
    for link in [false, true] {
        let temp_dir = pushed_repo();
        let packages = temp_dir.path().join("packages");
        let path = packages.join("nvim");
        if link {
            std::os::unix::fs::symlink("elsewhere", &path).unwrap();
        } else {
            fs::write(&path, "x\n").unwrap();
        }
        git(&packages, &["add", "nvim"]);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("init.lua"), "-- init\n").unwrap();
        fs::write(packages.join("nvim.yml"), valid_spec("nvim")).unwrap();

        let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

        assert_eq!(out.code, Some(CLEAN), "link: {link}: {}", shown(&out));
        let expected = ["A\tnvim.yml", "A\tnvim/init.lua"];
        assert_eq!(listed(&out.stdout), expected, "{}", shown(&out));
        assert!(!out.stderr.contains("not committed"), "{}", shown(&out));
        let log = ["log", "-1", "--format=", "--name-status"];
        assert_eq!(git_output(&packages, &log), expected.join("\n"));
        assert_eq!(git_output(&packages, &["status", "--porcelain"]), "");
    }
}

// The same for a spec that was staged and then removed: it lends its package to
// nothing in the directory now there, which waits for the flag.
#[test]
fn a_spec_that_was_never_committed_owns_nothing_in_its_place() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    let before = git_output(&packages, &["rev-parse", "HEAD"]);
    fs::write(packages.join("foo.yml"), valid_spec("foo")).unwrap();
    git(&packages, &["add", "foo.yml"]);
    fs::remove_file(packages.join("foo.yml")).unwrap();
    fs::create_dir(packages.join("foo.yml")).unwrap();
    fs::write(packages.join("foo.yml/x"), "x\n").unwrap();

    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    assert_eq!(left_out(&out.stderr, "no package owns"), ["foo.yml/x"]);
    assert_eq!(
        left_out(&out.stderr, "matches the last commit"),
        ["foo.yml"]
    );
    assert_eq!(git_output(&packages, &["rev-parse", "HEAD"]), before);

    let all = run_sandboxed(&temp_dir, &["sync", "push", "--yes", "--include-ungrouped"]);

    assert_eq!(all.code, Some(CLEAN), "{}", shown(&all));
    assert_eq!(listed(&all.stdout), ["A\tfoo.yml/x"], "{}", shown(&all));
    assert!(!all.stderr.contains("not committed"), "{}", shown(&all));
    assert_eq!(git_output(&packages, &["status", "--porcelain"]), "");
}

// A submodule that was added and is not checked out is an empty directory with a pointer in
// the index. It is left out and named, and does not keep the rest from going.
#[test]
fn an_added_submodule_that_is_not_checked_out_is_left_out() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    fs::create_dir_all(packages.join("bat/sub")).unwrap();
    let pointer = format!("160000,{},bat/sub", "1".repeat(40));
    git(
        &packages,
        &["update-index", "--add", "--cacheinfo", &pointer],
    );
    fs::write(packages.join("bat/rc"), "x\n").unwrap();

    let args = ["sync", "push", "--yes", "--include-ungrouped"];
    let out = run_sandboxed(&temp_dir, &args);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    assert_eq!(listed(&out.stdout), ["A\tbat/rc"], "{}", shown(&out));
    let why = "is a git repository of its own";
    assert_eq!(left_out(&out.stderr, why), ["bat/sub"], "{}", shown(&out));
    let staged = ["diff", "--cached", "--name-status"];
    assert_eq!(git_output(&packages, &staged), "A\tbat/sub");
}

// A commit records which commit a submodule is at and nothing about its files, so an
// edited or a new file inside one is no change to status or push. A new commit is.
#[test]
fn files_changed_inside_a_submodule_are_no_change() {
    // `bat/plugin` belongs to a package, and `plugin` to none.
    for place in ["bat/plugin", "plugin"] {
        let temp_dir = pushed_repo();
        let packages = temp_dir.path().join("packages");
        let submodule = packages.join(place);
        fs::create_dir_all(&submodule).unwrap();
        git(&submodule, &["init", "-q"]);
        fs::write(submodule.join("tracked"), "x\n").unwrap();
        git(&submodule, &["add", "tracked"]);
        git(&submodule, &["commit", "-q", "-m", "x"]);
        let modules = format!("[submodule \"plugin\"]\n\tpath = {place}\n\turl = ./{place}\n");
        fs::write(packages.join(".gitmodules"), modules).unwrap();
        git(&packages, &["add", ".gitmodules", place]);
        git(&packages, &["commit", "-q", "-m", "submodule"]);
        git(&packages, &["push", "-q"]);
        fs::write(submodule.join("tracked"), "y\n").unwrap();
        fs::write(submodule.join("untracked"), "x\n").unwrap();
        let seen = git_output(&packages, &["status", "--porcelain"]);
        assert_eq!(seen, format!("M {place}"), "git sees the edits");

        let status = run_sandboxed(&temp_dir, &["sync", "status"]);
        let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

        for (out, says) in [
            (&status, "No uncommitted changes"),
            (&push, "working tree is clean"),
        ] {
            assert_eq!(out.code, Some(CLEAN), "{place}: {}", shown(out));
            assert!(out.stdout.contains(says), "{place}: {}", shown(out));
            assert!(!shown(out).contains(place), "{place}: {}", shown(out));
        }

        git(&submodule, &["commit", "-q", "-a", "-m", "y"]);
        let args = ["sync", "push", "--yes", "--include-ungrouped"];
        let moved = run_sandboxed(&temp_dir, &args);
        assert_eq!(moved.code, Some(CLEAN), "{place}: {}", shown(&moved));
        assert_eq!(listed(&moved.stdout), [format!("M\t{place}")]);
    }
}
