// What `selfie apply` does with a secret-bearing entry's target, asserted against
// the real binary: the exit code and the words a user reads are the contract.

pub mod common;

use std::os::unix::fs::PermissionsExt as _;

use common::{CLEAN, FAILED, SELFIE_ENV, sandboxed_command, setup_default_test_config};

// `--yes` accepts conflicts, and never one over a target selfie could not read. A
// credential there may be the only copy, and nothing about it is recorded, so an
// overwrite would destroy it for good. It is refused before the provider command
// runs, since a provider can raise an authentication prompt for a deploy that could
// only be refused.
#[test]
fn apply_yes_refuses_a_secret_target_it_cannot_read_before_running_anything() {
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
            "SKIP apply_yes_refuses_a_secret_target_it_cannot_read_before_running_anything: \
             running as root, mode bits ignored"
        );
        return;
    }

    let output = sandboxed_command(&temp)
        .args(["apply", "--yes"])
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
fn apply_prints_a_failed_resolve_as_an_error() {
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

    let output = sandboxed_command(&temp).arg("apply").output().unwrap();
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
        ("Failed to tighten permissions: ", secret, "shut/lax"),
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
                .args(["apply", "--yes", "--state-directory"])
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
fn apply_without_a_terminal_says_only_a_terminal_accepts_a_secret_conflict() {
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

    let out = common::run_sandboxed(&temp, &["apply"]);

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
fn a_plain_apply_names_a_deployed_secret_target_without_its_content() {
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

    let out = common::run_sandboxed(&temp, &["apply"]);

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
