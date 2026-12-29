// What `selfie dotfiles deploy` does with a secret-bearing entry's target, asserted against
// the real binary: the exit code and the words a user reads are the contract.

pub mod common;

use std::os::unix::fs::PermissionsExt as _;

use common::{
    CLEAN, FAILED, FOUND, SELFIE_ENV, git, git_output, sandboxed_command, setup_default_test_config,
};

// `--yes` accepts conflicts, and never one over a target selfie could not read. A
// credential there may be the only copy, and nothing about it is recorded, so an
// overwrite would destroy it for good. It is refused before the provider command
// runs, since a provider can raise an authentication prompt for a deploy that could
// only be refused.
#[test]
fn deploy_yes_refuses_a_secret_target_it_cannot_read_before_running_anything() {
    let temp = setup_default_test_config();
    let root = temp.path();
    let target = root.join("target").join("credentials");
    std::fs::create_dir_all(root.join("target")).unwrap();
    std::fs::write(
        root.join("packages/creds.yaml"),
        format!(
            "name: creds\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\ndotfiles:\n  \
             - command: \"echo token\"\n    target: \"{}\"\n",
            target.display()
        ),
    )
    .unwrap();
    std::fs::write(&target, "EXISTING").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o200)).unwrap();
    if std::fs::read(&target).is_ok() {
        eprintln!(
            "SKIP deploy_yes_refuses_a_secret_target_it_cannot_read_before_running_anything: \
             running as root, mode bits ignored"
        );
        return;
    }

    let output = sandboxed_command(&temp)
        .args(["dotfiles", "deploy", "--yes"])
        .output()
        .unwrap();
    let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o7777;
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(output.status.code(), Some(FAILED), "output:\n{all}");
    assert!(
        all.contains("could not be read")
            && all.contains(&*target.to_string_lossy())
            && all.contains("No command was run"),
        "the refusal must say the target could not be read, name it, and say nothing \
         ran:\n{all}"
    );
    assert!(
        all.contains("0 conflict(s), 1 refused"),
        "a target selfie could not read is refused, not a conflict:\n{all}"
    );
    assert_eq!(mode, 0o200, "the target's mode must be untouched");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "EXISTING");
}

// A failed operation is printed as an error, not as a warning the way a refusal
// is: the run counts it as failed and exits `FAILED`. The marker tells the two
// apart on a terminal.
#[test]
fn deploy_prints_a_failed_resolve_as_an_error() {
    let temp = setup_default_test_config();
    let target = temp.path().join("credentials");
    std::fs::write(
        temp.path().join("packages/creds.yaml"),
        format!(
            "name: creds\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\ndotfiles:\n  \
             - command: \"exit 1\"\n    target: \"{}\"\n",
            target.display()
        ),
    )
    .unwrap();

    let output = sandboxed_command(&temp)
        .args(["dotfiles", "deploy"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(FAILED), "stderr:\n{stderr}");
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains("Failed to resolve"))
        .collect();
    assert_eq!(lines.len(), 1, "one line names the failure:\n{stderr}");
    assert!(
        lines[0].contains('✗') && !lines[0].contains('⚠'),
        "a failed resolve is an error, not a warning:\n{stderr}"
    );
    assert!(!target.exists(), "nothing is written for a failed resolve");
}

// The line for each kind of failed entry opens with the package and the target as
// the spec spells it. Each kind runs with an absolute target, which a write's error
// repeats, and with one under `~`, and both lines open alike.
#[cfg(unix)]
#[test]
fn the_line_of_a_failed_entry_opens_with_its_package_and_target() {
    use std::os::unix::fs::PermissionsExt as _;

    let source = "source: rc";
    let secret = "command: \"echo x\"";
    // The sentence's start, where the content comes from, and the entry's file.
    let kinds = [
        ("Failed to write: ", source, "shut/new"),
        ("Failed to set its mode: ", secret, "shut/lax"),
        (
            "Failed to resolve its content: ",
            "command: \"exit 1\"",
            "open/unresolved",
        ),
        (
            "Failed to keep a copy of it before overwriting it: ",
            source,
            "open/edited",
        ),
    ];
    for absolute in [true, false] {
        for (sentence, content, file) in kinds {
            let temp = setup_default_test_config();
            let root = temp.path();
            let (shut, state) = (root.join("shut"), root.join("state"));
            for dir in [&shut, &root.join("open"), &state] {
                std::fs::create_dir_all(dir).unwrap();
            }
            std::fs::write(shut.join("lax"), "x\n").unwrap();
            std::fs::set_permissions(shut.join("lax"), std::fs::Permissions::from_mode(0o644))
                .unwrap();
            std::fs::write(root.join("open/edited"), "edited\n").unwrap();
            // A file where the copies go, so no copy can be kept.
            std::fs::write(state.join("backups"), "").unwrap();
            std::fs::write(root.join("packages/rc"), "x\n").unwrap();
            let target = if absolute {
                root.join(file).display().to_string()
            } else {
                format!("~/{file}")
            };
            std::fs::write(
                root.join("packages/pk.yaml"),
                format!(
                    "name: pk\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n\
                     dotfiles:\n  - {content}\n    target: \"{target}\"\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o555)).unwrap();
            // Root ignores the mode, so a write there would not fail.
            if std::fs::write(shut.join("probe"), "x").is_ok() {
                return;
            }

            let output = sandboxed_command(&temp)
                .args(["dotfiles", "deploy", "--yes", "--state-directory"])
                .arg(&state)
                .output()
                .unwrap();
            std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o755)).unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);

            let lines: Vec<&str> = stderr
                .lines()
                .filter(|line| line.contains(sentence))
                .collect();
            assert_eq!(lines.len(), 1, "{sentence}{target}:\n{stderr}");
            let opening = format!("'pk' dotfile '{target}': {sentence}");
            assert!(lines[0].contains(&opening), "{}", lines[0]);
            assert_eq!(lines[0].matches("'pk'").count(), 1, "{}", lines[0]);
        }
    }
}

// A secret-bearing conflict with no terminal to ask on is left alone, and the run
// says only a terminal can accept it: `--yes` does not.
#[test]
fn deploy_without_a_terminal_says_only_a_terminal_accepts_a_secret_conflict() {
    let temp = setup_default_test_config();
    let target = temp.path().join("credentials");
    std::fs::write(
        temp.path().join("packages/creds.yaml"),
        format!(
            "name: creds\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\ndotfiles:\n  \
             - command: \"echo token\"\n    target: \"{}\"\n",
            target.display()
        ),
    )
    .unwrap();
    std::fs::write(&target, "EXISTING").unwrap();

    let out = common::run_sandboxed(&temp, &["dotfiles", "deploy"]);

    assert_eq!(out.code, Some(CLEAN), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains(
            "1 secret-bearing conflict was left as it is with no terminal to ask on. Only a \
             terminal can accept one; --yes does not."
        ),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains("Pass --yes"), "{}", out.stderr);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "EXISTING");
}

// A secret-bearing entry never keeps a copy, so its deployed row is the only
// line naming it. The row carries the command that produced the content, and
// the content itself appears nowhere in the output.
#[test]
fn a_plain_deploy_names_a_deployed_secret_target_without_its_content() {
    let temp = setup_default_test_config();
    let target = temp.path().join("credentials");
    std::fs::write(
        temp.path().join("packages/creds.yaml"),
        format!(
            "name: creds\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\ndotfiles:\n  \
             - command: \"printf resolvedvalue\"\n    target: \"{}\"\n",
            target.display()
        ),
    )
    .unwrap();

    let out = common::run_sandboxed(&temp, &["dotfiles", "deploy"]);

    assert_eq!(out.code, Some(CLEAN), "{}{}", out.stdout, out.stderr);
    let row = out
        .stdout
        .lines()
        .find(|line| line.starts_with("deployed "))
        .unwrap_or_else(|| panic!("no deployed row:\n{}", out.stdout));
    assert!(row.contains("command: printf resolvedvalue"), "{row}");
    assert!(
        !out.stdout.contains("previous content copied to"),
        "{}",
        out.stdout
    );
    // Once, in the command's label.
    assert_eq!(
        out.stdout.matches("resolvedvalue").count(),
        1,
        "{}",
        out.stdout
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "resolvedvalue");
}

// Everything `output` printed, as its words. A table wraps its cells, so a sentence
// is looked for without the layout.
fn words(output: &std::process::Output) -> String {
    let all = [&output.stdout[..], &output.stderr[..]].concat();
    String::from_utf8_lossy(&all)
        .split_whitespace()
        .filter(|word| !["\u{2502}", "\u{2506}"].contains(word))
        .collect::<Vec<_>>()
        .join(" ")
}

// The target is below a symlink loop, so where it lands cannot be found out. Deploy
// refuses it, and validate says so without failing a spec that has nothing wrong.
#[test]
fn a_secret_whose_place_is_unknown_is_a_warning_to_validate() {
    let temp = setup_default_test_config();
    let root = temp.path();
    std::fs::create_dir_all(root.join(".config")).unwrap();
    std::os::unix::fs::symlink(root.join(".config/foo"), root.join(".config/foo")).unwrap();
    std::fs::write(
        root.join("packages/foo.yaml"),
        format!(
            "name: foo\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\ndotfiles:\n  \
             - command: \"touch ~/ran\"\n    target: ~/.config/foo/token\n"
        ),
    )
    .unwrap();

    let output = sandboxed_command(&temp)
        .args(["dotfiles", "deploy"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(FAILED), "{output:?}");
    assert!(!root.join("ran").exists());

    let output = sandboxed_command(&temp)
        .args(["spec", "validate", "foo"])
        .output()
        .unwrap();
    let all = words(&output);
    assert_eq!(output.status.code(), Some(FOUND), "{all}");
    assert!(all.contains("selfie could not determine whether"), "{all}");
    assert!(
        all.contains("so a deploy will not write a credential there"),
        "{all}"
    );
}

// Deploy refuses the entry when `~` cannot be expanded, so validation says so. A
// target refused for its text alone has an error of its own, and no warning with it.
#[test]
fn a_secret_whose_home_cannot_be_expanded_is_a_warning_to_validate() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().display();
    std::fs::create_dir_all(temp.path().join(".config/selfie")).unwrap();
    std::fs::create_dir_all(temp.path().join("packages")).unwrap();
    // Nothing here needs a home directory but the target.
    std::fs::write(
        temp.path().join(".config/selfie/config.yaml"),
        format!(
            "environment: {SELFIE_ENV}\npackage_directory: {root}/packages\n\
             dotfiles_directory: {root}/dotfiles\nstate_directory: {root}/state\n"
        ),
    )
    .unwrap();
    let run = |target: &str, args: &[&str]| {
        std::fs::write(
            temp.path().join("packages/foo.yaml"),
            format!(
                "name: foo\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\ndotfiles:\n  \
                 - command: \"echo x\"\n    target: {target}\n"
            ),
        )
        .unwrap();
        let output = sandboxed_command(&temp)
            .env("HOME", "h")
            .current_dir(temp.path())
            .args(args)
            .output()
            .unwrap();
        (output.status.code(), words(&output))
    };
    let reason = "target starts with '~/', which cannot be expanded: Home directory 'h' is not \
                  an absolute path";
    let warning = "selfie could not determine whether the target";

    let (code, all) = run("~/token", &["dotfiles", "deploy"]);
    assert_eq!(code, Some(FAILED), "{all}");
    assert!(all.contains(reason), "{all}");

    let (code, all) = run("~/token", &["spec", "validate", "foo"]);
    assert_eq!(code, Some(FOUND), "{all}");
    assert!(
        all.contains(&format!("{warning} '~/token' is in the repository")),
        "{all}"
    );
    assert!(all.contains(reason), "{all}");

    let (code, all) = run("token", &["spec", "validate", "foo"]);
    assert_eq!(code, Some(FAILED), "{all}");
    assert!(!all.contains(warning), "{all}");
}

// GNU stow's default layout: `~/.config/foo` is a link to the package's own
// directory, so a credential deployed below it would be a file of the repository,
// which the next push publishes. Every command that looks at the entry refuses it,
// and none runs its command, which would leave a marker.
#[test]
fn a_secret_below_a_link_into_the_repository_is_refused_by_every_command() {
    let marker = "touch ~/ran && echo token";
    let forms = [
        format!("- command: \"{marker}\"\n    target: ~/.config/foo/token"),
        format!(
            "- source: foo/conf\n    target: ~/.config/foo/conf\n    vars:\n      token: \
             \"{marker}\""
        ),
    ];
    for form in forms {
        let temp = setup_default_test_config();
        let root = temp.path();
        let stored = root.join("packages/foo");
        std::fs::create_dir_all(&stored).unwrap();
        std::fs::write(stored.join("conf"), "token = {{ token }}\n").unwrap();
        std::fs::create_dir_all(root.join(".config")).unwrap();
        std::os::unix::fs::symlink(&stored, root.join(".config/foo")).unwrap();
        std::fs::write(
            root.join("packages/foo.yaml"),
            format!(
                "name: foo\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\ndotfiles:\n  \
                 {form}\n"
            ),
        )
        .unwrap();

        let commands: [&[&str]; 6] = [
            &["dotfiles", "deploy"],
            &["dotfiles", "deploy", "--yes"],
            &["dotfiles", "deploy", "--dry-run"],
            &["dotfiles", "drift"],
            &["spec", "validate", "foo"],
            &["spec", "validate", "--all"],
        ];
        for args in commands {
            let output = sandboxed_command(&temp).args(args).output().unwrap();
            let all = words(&output);
            assert_eq!(output.status.code(), Some(FAILED), "{args:?}:\n{all}");
            assert!(
                all.contains("Point the entry's target outside it"),
                "{args:?}:\n{all}"
            );
            // Drift would have written nothing in any case, so it does not say so.
            assert_eq!(
                all.contains("will not write a credential there"),
                args != ["dotfiles", "drift"],
                "{args:?}:\n{all}"
            );
            assert!(!root.join("ran").exists(), "{args:?} ran the command");
            let names: Vec<_> = std::fs::read_dir(&stored)
                .unwrap()
                .map(|file| file.unwrap().file_name())
                .collect();
            assert_eq!(names, ["conf"], "{args:?} wrote into the repository");
            assert_eq!(
                std::fs::read_to_string(stored.join("conf")).unwrap(),
                "token = {{ token }}\n",
                "{args:?} replaced the template"
            );
        }

        // The control: with a real directory there instead, the entry deploys.
        std::fs::remove_file(root.join(".config/foo")).unwrap();
        for args in [&["spec", "validate", "foo"][..], &["dotfiles", "deploy"]] {
            let output = sandboxed_command(&temp).args(args).output().unwrap();
            assert_eq!(output.status.code(), Some(CLEAN), "{args:?}: {output:?}");
        }
        assert!(
            root.join("ran").exists(),
            "the control must run the command"
        );
        assert!(!stored.join("token").exists());
    }
}

// A home directory that is the git repository holding the packages, pushed to a bare
// remote, with `files` in it and a secret entry whose target is `~/etc/token`.
fn home_repository(files: &[(&str, &str)]) -> tempfile::TempDir {
    let temp = setup_default_test_config();
    let home = temp.path();
    std::fs::create_dir_all(home.join("etc")).unwrap();
    std::fs::write(
        home.join("packages/foo.yaml"),
        format!(
            "name: foo\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\ndotfiles:\n  \
             - command: \"touch ~/ran && echo inert-credential\"\n    target: ~/etc/token\n"
        ),
    )
    .unwrap();
    git(home, &["init", "-q", "-b", "main"]);
    // Not in a `.gitignore`, so that each case says all that one holds.
    std::fs::create_dir_all(home.join(".git/info")).unwrap();
    std::fs::write(home.join(".git/info/exclude"), "/remote.git/\n/ran\n").unwrap();
    for (file, text) in files {
        let file = home.join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    for (key, value) in [
        ("user.email", "t@t.example"),
        ("user.name", "t"),
        ("commit.gpgsign", "false"),
    ] {
        git(home, &["config", key, value]);
    }
    git(home, &["add", "-A"]);
    git(home, &["commit", "-q", "-m", "init"]);
    git(home, &["init", "-q", "--bare", "remote.git"]);
    let remote = home.join("remote.git");
    git(home, &["remote", "add", "origin", remote.to_str().unwrap()]);
    git(home, &["push", "-q", "-u", "origin", "main"]);
    temp
}

// The sandboxed binary, with the home's own `.gitconfig` read when it has one.
fn with_user_git_config(temp: &tempfile::TempDir) -> assert_cmd::Command {
    let mut command = sandboxed_command(temp);
    let config = temp.path().join(".gitconfig");
    if config.exists() {
        command.env("GIT_CONFIG_GLOBAL", config);
    }
    command
}

// Push a change to the spec, so that there is something to commit, and return every
// path the remote then holds.
fn push_a_change(temp: &tempfile::TempDir) -> String {
    let spec = temp.path().join("packages/foo.yaml");
    let text = std::fs::read_to_string(&spec).unwrap();
    std::fs::write(&spec, format!("{text}description: changed\n")).unwrap();
    let output = with_user_git_config(temp)
        .args(["sync", "push", "--yes"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(CLEAN), "{output:?}");
    let remote = temp.path().join("remote.git");
    assert!(
        git_output(&remote, &["show", "main:packages/foo.yaml"]).contains("changed"),
        "the push must have published something"
    );
    git_output(&remote, &["ls-tree", "-r", "--name-only", "main"])
}

// Each place git reads ignore rules from. The last two are the global excludes
// file at its default path and where `core.excludesFile` puts it.
#[test]
fn a_secret_git_ignores_deploys_and_is_not_pushed() {
    let info = "/remote.git/\n/ran\n/etc/token\n.selfie-*\n";
    for files in [
        &[(".gitignore", "/etc/token\n.selfie-*\n")][..],
        &[("etc/.gitignore", "*\n")],
        &[(".git/info/exclude", info)],
        &[(".config/git/ignore", "token\n.selfie-*\n")],
        &[
            (".gitconfig", "[core]\n\texcludesFile = ~/global-ignore\n"),
            ("global-ignore", "token\n.selfie-*\n"),
        ],
    ] {
        let temp = home_repository(files);
        for args in [
            &["spec", "validate", "foo"][..],
            &["dotfiles", "drift"],
            &["dotfiles", "deploy"],
        ] {
            let output = with_user_git_config(&temp).args(args).output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(CLEAN),
                "{files:?} {args:?}: {output:?}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(temp.path().join("etc/token")).unwrap(),
            "inert-credential\n",
            "{files:?}"
        );

        let published = push_a_change(&temp);
        assert!(!published.contains("etc/token"), "{files:?}: {published}");
    }
}

// The control has no rule at all. With only the target ignored, the temporary file it
// is written through could be pushed. A later rule can take a path back out, and git
// commits a file it tracks whatever the rules say.
#[test]
fn a_secret_git_could_commit_is_refused() {
    for (files, tracked) in [
        (&[][..], false),
        (&[(".gitignore", "token\n")], false),
        (&[(".gitignore", "token\n.selfie-*\n!/etc/token\n")], false),
        (
            &[
                (".gitignore", "token\n.selfie-*\n"),
                ("etc/.gitignore", "!token\n"),
            ],
            false,
        ),
        (&[(".gitignore", "token\n.selfie-*\n")], true),
    ] {
        let temp = home_repository(files);
        let home = temp.path();
        if tracked {
            std::fs::write(home.join("etc/token"), "before\n").unwrap();
            git(home, &["add", "--force", "etc/token"]);
            git(home, &["commit", "-q", "-m", "track it"]);
        }
        for args in [
            &["dotfiles", "deploy"][..],
            &["dotfiles", "deploy", "--yes"],
            &["dotfiles", "drift"],
            &["spec", "validate", "foo"],
        ] {
            let output = sandboxed_command(&temp).args(args).output().unwrap();
            let all = words(&output);
            assert_eq!(
                output.status.code(),
                Some(FAILED),
                "{files:?} {args:?}: {all}"
            );
            assert!(
                all.contains(
                    "have git ignore and not track both the target and '.selfie-*', the temporary \
                     file selfie writes beside it, or move your packages"
                ),
                "{files:?} {args:?}: {all}"
            );
        }
        assert!(!home.join("ran").exists(), "{files:?}");
        let left = std::fs::read_to_string(home.join("etc/token")).ok();
        assert_eq!(left.as_deref(), tracked.then_some("before\n"), "{files:?}");
    }
}
