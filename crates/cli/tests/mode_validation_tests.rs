// What `spec validate` says about an entry's `mode`.

pub mod common;

use std::{
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt as _,
};

use common::{
    CLEAN, FAILED, FOUND, SELFIE_ENV, run_sandboxed, run_sandboxed_under_umask,
    setup_default_test_config, shown, valid_spec,
};

// Validates a package whose one entry is `entry`, with `app/run` in the repository at
// `in_repository`, under a umask that lets others read a new file.
fn validated(entry: &str, in_repository: u32) -> common::RunOutput {
    let spec = format!("{}dotfiles:\n{entry}", valid_spec("app"));
    validated_spec(&spec, in_repository)
}

// The same with an entry of this environment for the target `~/run`.
fn validated_overridden(entry: &str, in_repository: u32) -> common::RunOutput {
    let own = "    dotfiles:\n      - source: app/run\n        target: ~/run\n";
    let spec = format!("{}{own}dotfiles:\n{entry}", valid_spec("app"));
    validated_spec(&spec, in_repository)
}

fn validated_spec(spec: &str, in_repository: u32) -> common::RunOutput {
    let temp = setup_default_test_config();
    let packages = temp.path().join("packages");
    fs::create_dir(packages.join("app")).unwrap();
    fs::write(packages.join("app/run"), "x\n").unwrap();
    let mode = Permissions::from_mode(in_repository);
    fs::set_permissions(packages.join("app/run"), mode).unwrap();
    fs::write(packages.join("app.yml"), spec).unwrap();
    run_sandboxed_under_umask(&temp, "022", &["spec", "validate", "app"])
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

// Deploy does not deploy a shared entry that this environment overrides, however the two
// spell the target, so its mode draws a notice and deploy says nothing of it. Each entry
// of this environment draws the warning, also the second of two for one target, and so does
// a shared one that only another environment overrides.
#[test]
fn a_doubtful_mode_of_an_overridden_shared_entry_is_a_notice() {
    let other = |target: &str| format!("      - source: app/other\n        target: {target}\n");
    // `warned` is what deploy says once it has deployed an entry with the mode: about the
    // first on every run, and about the second when it next reads the target.
    for (mode, says, warned) in [
        (
            "0600",
            "is executable, but its entry's mode",
            "is executable, but its entry's mode",
        ),
        (
            "0300",
            "does not let you read the target",
            "could not be read",
        ),
    ] {
        for (environment, absolute, second, levels, code) in [
            (SELFIE_ENV, false, false, &["INFO"][..], CLEAN),
            (SELFIE_ENV, true, false, &["INFO"], CLEAN),
            (SELFIE_ENV, false, true, &["WARN", "INFO"], FAILED),
            ("elsewhere", false, false, &["WARN"], FOUND),
        ] {
            let temp = setup_default_test_config();
            let packages = temp.path().join("packages");
            fs::create_dir(packages.join("app")).unwrap();
            fs::write(packages.join("app/other"), "y\n").unwrap();
            fs::write(packages.join("app/run"), "x\n").unwrap();
            fs::set_permissions(packages.join("app/run"), Permissions::from_mode(0o755)).unwrap();
            // The home directory is compared with its links resolved.
            let home = temp.path().canonicalize().unwrap();
            let mut own = if absolute {
                other(&home.join("run").display().to_string())
            } else {
                other("~/run")
            };
            if second {
                own += &format!(
                    "      - source: app/run\n        target: ~/run\n        mode: \"{mode}\"\n"
                );
            }
            let spec = format!(
                "name: app\ndotfiles:\n  - source: app/run\n    target: ~/run\n    mode: \
                 \"{mode}\"\nenvironments:\n  {environment}:\n    install: \"true\"\n    \
                 dotfiles:\n{own}"
            );
            fs::write(packages.join("app.yml"), &spec).unwrap();

            for asked in ["app", "--all"] {
                let run = run_sandboxed(&temp, &["spec", "validate", asked]);

                let output = shown(&run);
                assert_eq!(run.code, Some(code), "{asked}\n{spec}{output}");
                let found: Vec<&str> = output
                    .lines()
                    .filter(|line| line.contains(says))
                    .filter_map(|line| line.split(['│', '┆']).nth(1).map(str::trim))
                    .collect();
                // `--all` counts the notices of a valid spec and does not list them.
                if asked == "--all" && code == CLEAN {
                    assert!(output.contains("notice(s)"), "{spec}{output}");
                } else {
                    assert_eq!(found, levels, "{asked}\n{spec}{output}");
                }
            }
            if environment != SELFIE_ENV {
                continue;
            }
            let target = temp.path().join("run");
            for _ in 0..2 {
                // Under umask 077 a new target would have the mode 0600 without the entry.
                let run = run_sandboxed_under_umask(&temp, "022", &["dotfiles", "deploy"]);

                let case = format!("{spec}{}", shown(&run));
                if second {
                    assert_eq!(run.code, Some(FAILED), "{case}");
                    assert!(
                        run.stderr.contains(
                            "environments.test-env.dotfiles[0] and \
                             environments.test-env.dotfiles[1] both deploy to"
                        ),
                        "{case}"
                    );
                    assert!(!target.exists(), "{case}");
                } else {
                    assert_eq!(run.code, Some(CLEAN), "{case}");
                    let deployed = fs::metadata(&target).unwrap().permissions().mode();
                    assert_eq!(deployed & 0o777, 0o644, "{case}");
                    assert_eq!(fs::read_to_string(&target).unwrap(), "y\n", "{case}");
                    assert!(!shown(&run).contains(warned), "{case}");
                }
            }
        }
    }
}

// Every value that is not a mode fails the spec, and an entry whose content comes from a
// command takes only an owner-only one. That holds for a shared entry this environment
// overrides too, since no machine can use it.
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
        let expected = if valid { CLEAN } else { FAILED };
        let shared = format!("{entry}{mode}\n");
        for overridden in [false, true] {
            let run = if overridden {
                validated_overridden(&shared, 0o644)
            } else {
                validated(&shared, 0o644)
            };
            let case = format!("{shared}{overridden}: {}", shown(&run));
            assert_eq!(run.code, Some(expected), "{case}");
        }
    }
}

// Without a mode, nothing keeps the target of an owner-only file from others.
#[test]
fn an_owner_only_file_without_a_mode_is_a_warning() {
    let entry = "  - source: app/run\n    target: ~/run\n";
    for (entry, in_repository, advised) in [
        (entry.to_string(), 0o600, Some("0600")),
        (entry.to_string(), 0o700, Some("0700")),
        (entry.to_string(), 0o644, None),
        (format!("{entry}    mode: \"0600\"\n"), 0o600, None),
        (format!("{entry}    mode: \"0644\"\n"), 0o600, None),
    ] {
        let run = validated(&entry, in_repository);

        let output = shown(&run);
        let words: Vec<&str> = output
            .split_whitespace()
            .filter(|word| !word.contains('│'))
            .collect();
        let text = words.join(" ");
        let case = format!("{entry}{in_repository:o}: {output}");
        let code = if advised.is_some() { FOUND } else { CLEAN };
        assert_eq!(run.code, Some(code), "{case}");
        assert_eq!(
            text.contains("Only you can access the repository file 'app/run'"),
            advised.is_some(),
            "{case}"
        );
        if let Some(mode) = advised {
            assert!(
                text.contains(&format!("give the entry mode: \"{mode}\"")),
                "{case}"
            );
        }
    }
}

// The level follows the environment, as a doubtful mode's does.
#[test]
fn an_owner_only_file_of_another_environment_is_a_notice() {
    for (environment, code) in [(SELFIE_ENV, FOUND), ("elsewhere", CLEAN)] {
        let temp = setup_default_test_config();
        let packages = temp.path().join("packages");
        fs::create_dir(packages.join("app")).unwrap();
        fs::write(packages.join("app/run"), "x\n").unwrap();
        fs::set_permissions(packages.join("app/run"), Permissions::from_mode(0o600)).unwrap();
        let spec = format!(
            "name: app\nenvironments:\n  {environment}:\n    install: \"true\"\n    dotfiles:\n      \
             - source: app/run\n        target: ~/run\n"
        );
        fs::write(packages.join("app.yml"), spec).unwrap();

        let run = run_sandboxed_under_umask(&temp, "022", &["spec", "validate", "app"]);

        let output = shown(&run);
        assert_eq!(run.code, Some(code), "{environment}: {output}");
        assert!(output.contains("Only you"), "{environment}: {output}");
    }
}

// Deploy does not copy the file of a shared entry that this environment overrides, however
// the two spell the target. An override in another environment leaves it deployed here.
#[test]
fn an_owner_only_file_of_an_overridden_shared_entry_is_a_notice() {
    for (environment, absolute, code) in [
        (SELFIE_ENV, false, CLEAN),
        (SELFIE_ENV, true, CLEAN),
        ("elsewhere", false, FOUND),
    ] {
        let temp = setup_default_test_config();
        let packages = temp.path().join("packages");
        fs::create_dir(packages.join("app")).unwrap();
        fs::write(packages.join("app/other"), "y\n").unwrap();
        fs::write(packages.join("app/run"), "x\n").unwrap();
        fs::set_permissions(packages.join("app/run"), Permissions::from_mode(0o600)).unwrap();
        let target = if absolute {
            // The home directory is compared with its links resolved.
            let home = temp.path().canonicalize().unwrap();
            home.join("run").display().to_string()
        } else {
            "~/run".to_string()
        };
        let spec = format!(
            "name: app\ndotfiles:\n  - source: app/run\n    target: ~/run\nenvironments:\n  \
             {environment}:\n    install: \"true\"\n    dotfiles:\n      - source: app/other\n        \
             target: {target}\n"
        );
        fs::write(packages.join("app.yml"), spec).unwrap();

        let run = run_sandboxed_under_umask(&temp, "022", &["spec", "validate", "app"]);

        let output = shown(&run);
        let case = format!("{environment}, {target}: {output}");
        assert_eq!(run.code, Some(code), "{case}");
        assert!(output.contains("Only you"), "{case}");
    }
}

// Two entries of this environment for one target are an error, and the second draws the
// warning all the same.
#[test]
fn an_owner_only_file_of_a_second_entry_for_one_target_is_a_warning() {
    let temp = setup_default_test_config();
    let packages = temp.path().join("packages");
    fs::create_dir(packages.join("app")).unwrap();
    fs::write(packages.join("app/other"), "y\n").unwrap();
    fs::write(packages.join("app/run"), "x\n").unwrap();
    fs::set_permissions(packages.join("app/run"), Permissions::from_mode(0o600)).unwrap();
    let spec = format!(
        "name: app\ndotfiles:\n  - source: app/run\n    target: ~/run\nenvironments:\n  \
         {SELFIE_ENV}:\n    install: \"true\"\n    dotfiles:\n      - source: app/other\n        \
         target: ~/run\n      - source: app/run\n        target: ~/run\n"
    );
    fs::write(packages.join("app.yml"), spec).unwrap();

    let run = run_sandboxed_under_umask(&temp, "022", &["spec", "validate", "app"]);

    let output = shown(&run);
    assert_eq!(run.code, Some(FAILED), "{output}");
    let said: Vec<(&str, &str)> = output
        .lines()
        .filter(|line| line.contains("Only you"))
        .map(|line| {
            let cells: Vec<&str> = line.split(['│', '┆']).map(str::trim).collect();
            (cells[1], cells[3])
        })
        .collect();
    assert_eq!(
        said,
        [
            ("WARN", "environments.test-env.dotfiles[1].source"),
            ("INFO", "dotfiles[0].source"),
        ],
        "{output}"
    );
}

// Under a umask that closes every new file to others, the target cannot come out open, so
// validation only notes it and deploy says nothing. A target that is there already and open
// still draws deploy's warning.
#[test]
fn a_umask_that_keeps_others_out_turns_the_warning_into_a_notice() {
    for (umask, code, on_target, warned) in [
        ("022", FOUND, None, true),
        ("027", FOUND, None, true),
        ("044", FOUND, None, true),
        ("062", FOUND, None, true),
        ("066", CLEAN, None, false),
        ("077", CLEAN, None, false),
        ("077", CLEAN, Some(0o644), true),
    ] {
        let temp = setup_default_test_config();
        let packages = temp.path().join("packages");
        fs::create_dir(packages.join("app")).unwrap();
        fs::write(packages.join("app/run"), "x\n").unwrap();
        fs::set_permissions(packages.join("app/run"), Permissions::from_mode(0o600)).unwrap();
        let entry = "dotfiles:\n  - source: app/run\n    target: ~/run\n";
        let spec = format!("{}{entry}", valid_spec("app"));
        fs::write(packages.join("app.yml"), spec).unwrap();
        if let Some(on_target) = on_target {
            fs::write(temp.path().join("run"), "x\n").unwrap();
            fs::set_permissions(temp.path().join("run"), Permissions::from_mode(on_target))
                .unwrap();
        }

        let validated = run_sandboxed_under_umask(&temp, umask, &["spec", "validate", "app"]);
        let deployed = run_sandboxed_under_umask(&temp, umask, &["dotfiles", "deploy"]);

        let output = shown(&validated);
        assert_eq!(validated.code, Some(code), "{umask}: {output}");
        assert!(output.contains("Only you can access"), "{umask}: {output}");
        let output = shown(&deployed);
        assert_eq!(deployed.code, Some(CLEAN), "{umask}: {output}");
        assert_eq!(
            output.contains("Only you can access"),
            warned,
            "{umask}, {on_target:?}: {output}"
        );
    }
}
