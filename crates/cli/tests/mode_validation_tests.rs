// What `spec validate` says about an entry's `mode`.

pub mod common;

use std::{
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt as _,
};

use common::{
    CLEAN, FAILED, FOUND, SELFIE_ENV, run_sandboxed, setup_default_test_config, shown, valid_spec,
};

// Validates a package whose one entry is `entry`, with `app/run` in the repository at
// `in_repository`.
fn validated(entry: &str, in_repository: u32) -> common::RunOutput {
    let temp = setup_default_test_config();
    let packages = temp.path().join("packages");
    fs::create_dir(packages.join("app")).unwrap();
    fs::write(packages.join("app/run"), "x\n").unwrap();
    let mode = Permissions::from_mode(in_repository);
    fs::set_permissions(packages.join("app/run"), mode).unwrap();
    let spec = format!("{}dotfiles:\n{entry}", valid_spec("app"));
    fs::write(packages.join("app.yml"), spec).unwrap();
    run_sandboxed(&temp, &["spec", "validate", "app"])
}

// The warning names the file and both values. A mode that agrees, no mode, and a source
// that is not there each have nothing to disagree with.
#[test]
fn a_mode_that_disagrees_with_the_files_execute_bit_is_a_warning() {
    let entry = |source: &str, mode: &str| {
        format!("  - source: {source}\n    target: ~/run\n    mode: \"{mode}\"\n")
    };
    for (entry, in_repository, said) in [
        (
            entry("app/run", "0600"),
            0o755,
            Some("'app/run' is executable, but its entry's mode 0600"),
        ),
        (
            entry("app/run", "0755"),
            0o644,
            Some("'app/run' is not executable, but its entry's mode 0755"),
        ),
        (entry("app/run", "0700"), 0o755, None),
        (entry("app/run", "0600"), 0o644, None),
        (entry("app", "0755"), 0o644, None),
        (entry("app/missing", "0755"), 0o644, None),
        (
            "  - source: app/run\n    target: ~/run\n".to_string(),
            0o755,
            None,
        ),
    ] {
        let run = validated(&entry, in_repository);

        // A table wraps the message over several lines.
        let output = shown(&run);
        let text: Vec<&str> = output
            .split_whitespace()
            .filter(|word| !word.contains('│'))
            .collect();
        let text = text.join(" ");
        match said {
            Some(said) => {
                assert_eq!(run.code, Some(FOUND), "{entry}{output}");
                assert!(text.contains(said), "{entry}{output}");
            }
            None => {
                assert_eq!(run.code, Some(CLEAN), "{entry}{output}");
                assert!(!text.contains("executable"), "{entry}{output}");
            }
        }
    }
}

// An entry only another environment deploys draws a notice, which does not change the exit
// code, and one of this environment a warning.
#[test]
fn a_doubtful_mode_for_another_environment_is_a_notice() {
    for (mode, environment, code, says) in [
        ("0600", SELFIE_ENV, FOUND, "is executable"),
        ("0600", "elsewhere", CLEAN, "is executable"),
        ("0300", SELFIE_ENV, FOUND, "does not let you read"),
        ("0300", "elsewhere", CLEAN, "does not let you read"),
    ] {
        let temp = setup_default_test_config();
        let packages = temp.path().join("packages");
        fs::create_dir(packages.join("app")).unwrap();
        fs::write(packages.join("app/run"), "x\n").unwrap();
        fs::set_permissions(packages.join("app/run"), Permissions::from_mode(0o755)).unwrap();
        let spec = format!(
            "name: app\nenvironments:\n  {environment}:\n    install: \"true\"\n    dotfiles:\n      \
             - source: app/run\n        target: ~/run\n        mode: \"{mode}\"\n"
        );
        fs::write(packages.join("app.yml"), spec).unwrap();

        let run = run_sandboxed(&temp, &["spec", "validate", "app"]);

        let output = shown(&run);
        assert_eq!(run.code, Some(code), "{mode}, {environment}: {output}");
        let words: Vec<&str> = output
            .split_whitespace()
            .filter(|word| !word.contains('│'))
            .collect();
        assert!(
            words.join(" ").contains(says),
            "{mode}, {environment}: {output}"
        );
    }
}

// Every value that is not a mode fails the spec, and an entry whose content comes from a
// command takes only an owner-only one.
#[test]
fn a_mode_selfie_cannot_use_fails_the_spec() {
    let file = "  - source: app/run\n    target: ~/run\n    mode: ";
    let command = "  - command: echo x\n    target: ~/run\n    mode: ";
    for (entry, mode, valid) in [
        (file, "\"0600\"", true),
        (file, "\"600\"", true),
        (file, "0600", false),
        (file, "600", false),
        (file, "\"4600\"", false),
        (file, "\"rw\"", false),
        (command, "\"0400\"", true),
        (command, "\"0640\"", false),
        (command, "\"0604\"", false),
    ] {
        let run = validated(&format!("{entry}{mode}\n"), 0o644);
        let expected = if valid { CLEAN } else { FAILED };
        assert_eq!(run.code, Some(expected), "{entry}{mode}: {}", shown(&run));
    }
}
