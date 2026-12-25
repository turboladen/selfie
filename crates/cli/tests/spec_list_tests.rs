pub mod common;

use std::fs;

use common::{CLEAN, sandboxed_command, setup_default_test_config};
use predicates::prelude::*;

// `spec list` prints its own `Invalid: {path}` label before the reason, so a
// reason that named the file as well would print it twice. Nothing about the
// layout stops that; what stops it is that a parse failure has no path in its
// wording, and this is the render site where that shows.
#[test]
fn an_invalid_spec_is_named_once_in_the_listing() {
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");
    fs::create_dir_all(&packages_dir).unwrap();
    fs::write(
        packages_dir.join("broken.yml"),
        "name: broken\nenvironments: [oops\n",
    )
    .unwrap();

    let output = sandboxed_command(&temp_dir)
        .args(["spec", "list"])
        .assert()
        .code(CLEAN)
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8(output).expect("stdout must be UTF-8");

    assert_eq!(
        stdout.matches("broken.yml").count(),
        1,
        "the spec must be named exactly once, got: {stdout}"
    );
}

// A spec file names credential stores in its `command:` entries, and the listing
// is one of the places a parse failure is rendered for a person to read.
#[test]
fn an_invalid_spec_does_not_quote_its_own_contents() {
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");
    fs::create_dir_all(&packages_dir).unwrap();
    fs::write(
        packages_dir.join("creds.yml"),
        "name: creds\ndotfiles:\n  - command: op read op://vault/private/token\n    \
         target: ~/.creds\nenvironments: {oops\n",
    )
    .unwrap();

    sandboxed_command(&temp_dir)
        .args(["spec", "list"])
        .assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("creds.yml"))
        .stdout(predicate::str::contains("op://").not())
        .stdout(predicate::str::contains("vault").not());
}

// One spec file, with its environments in neither name order nor current-first
// order, read by every command that lists them. `test-env` is the environment
// the sandbox is configured as.
#[test]
fn every_listing_names_the_current_environment_first_then_the_rest_by_name() {
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");
    fs::create_dir_all(&packages_dir).unwrap();
    fs::write(
        packages_dir.join("tool.yml"),
        "name: tool\nenvironments:\n\
         \x20 zed:\n    install: \"true\"\n    dotfiles:\n      - source: z\n        target: ~/z\n\
         \x20 test-env:\n    install: \"true\"\n    dotfiles:\n      - source: t\n        target: ~/t\n\
         \x20 arch:\n    install: \"true\"\n    dotfiles:\n      - source: a\n        target: ~/a\n",
    )
    .unwrap();
    let stdout = |args: &[&str]| {
        let output = sandboxed_command(&temp_dir)
            .args(args)
            .assert()
            .code(CLEAN)
            .get_output()
            .stdout
            .clone();
        String::from_utf8(output).expect("stdout must be UTF-8")
    };

    for args in [
        &["spec", "list"][..],
        &["package", "list", "--all-environments"],
        &["spec", "info", "tool"],
    ] {
        let shown = stdout(args);
        assert!(shown.contains("*test-env, arch, zed"), "{args:?}: {shown}");
    }

    for args in [&["dotfiles", "list"][..], &["spec", "info", "tool"]] {
        let shown = stdout(args);
        let row = |target: &str| {
            shown
                .lines()
                .position(|line| line.contains(target))
                .unwrap_or_else(|| panic!("{args:?}: no row for {target}: {shown}"))
        };
        assert!(row("~/t") < row("~/a"), "{args:?}: {shown}");
        assert!(row("~/a") < row("~/z"), "{args:?}: {shown}");
    }
}

// The lists a refused command prints as its remedy. Neither spec writes `arch`
// and `zed` in name order.
#[test]
fn a_refused_command_names_the_other_environments_by_name() {
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");
    fs::create_dir_all(&packages_dir).unwrap();
    let others = "  zed:\n    install: \"true\"\n    check: \"true\"\n\
                  \x20 arch:\n    install: \"true\"\n    check: \"true\"\n";
    fs::write(
        packages_dir.join("elsewhere.yml"),
        format!("name: elsewhere\nenvironments:\n{others}"),
    )
    .unwrap();
    fs::write(
        packages_dir.join("bare.yml"),
        format!("name: bare\nenvironments:\n{others}  test-env:\n    install: \"\"\n"),
    )
    .unwrap();
    let stderr = |args: &[&str]| {
        let output = sandboxed_command(&temp_dir)
            .args(args)
            .assert()
            .failure()
            .get_output()
            .stderr
            .clone();
        String::from_utf8(output).expect("stderr must be UTF-8")
    };

    let missing = stderr(&["package", "check", "elsewhere"]);
    let row = |name: &str| {
        missing
            .find(name)
            .unwrap_or_else(|| panic!("{name} not listed: {missing}"))
    };
    assert!(row("arch") < row("zed"), "{missing}");

    for (command, verb) in [("check", "check"), ("install", "install")] {
        let shown = stderr(&["package", command, "bare"]);
        assert!(
            shown.contains(&format!("Environments with {verb} commands: arch, zed")),
            "{command}: {shown}"
        );
    }
}
