// A credential in the URL a failing command names must not reach the terminal in
// what selfie reports about the failure, and a dotfile's content must reach its
// target unaltered. These run the real binary over a real shell.

pub mod common;

use common::{CLEAN, FAILED, FOUND, SELFIE_ENV, run_sandboxed, setup_default_test_config};
use tempfile::TempDir;
use test_common::{FIXTURE_TOKEN, LEAKY_TEXT_REDACTED, assert_secret_free, leaky_text};

// A sandbox whose package `p` runs `command` as its install, check, installed-by and
// dotfile provider. The leaky text is in a file, so no command names the token.
fn sandbox(command: &str) -> TempDir {
    let temp = setup_default_test_config();
    let packages = temp.path().join("packages");
    std::fs::create_dir_all(&packages).unwrap();
    std::fs::write(packages.join("leaky.txt"), leaky_text()).unwrap();
    std::fs::write(
        packages.join("p.yaml"),
        format!(
            "name: p\nenvironments:\n  {SELFIE_ENV}:\n    install: \"{command}\"\n    \
             check: \"{command}\"\n    installed_by: \"{command}\"\ndotfiles:\n  \
             - command: \"{command}\"\n    target: \"~/deployed\"\n"
        ),
    )
    .unwrap();
    temp
}

// The redacted lines are the positive control: the run did reach the command's
// stderr and print it.
fn assert_redacted(shown: &str, context: &str) {
    assert_secret_free(shown, FIXTURE_TOKEN, context);
    for line in LEAKY_TEXT_REDACTED {
        assert!(shown.contains(line), "{context} has no {line:?}:\n{shown}");
    }
}

#[test]
fn a_failing_command_reports_its_stderr_with_no_url_credential() {
    let temp = sandbox("cat leaky.txt >&2; exit 3");
    for (args, exit) in [
        (["package", "check", "p"].as_slice(), FOUND),
        (["package", "installed-by", "p"].as_slice(), FAILED),
        (["dotfiles", "deploy", "--yes"].as_slice(), FAILED),
    ] {
        let output = run_sandboxed(&temp, args);
        let shown = format!("{}{}", output.stdout, output.stderr);

        assert_eq!(output.code, Some(exit), "{args:?}:\n{shown}");
        assert_redacted(&shown, &format!("{args:?}"));
    }
}

// The leaky lines print in the step's tail when they are its last, in the
// failure's report when later lines push them out, and as they arrive under
// `--verbose`.
#[test]
fn an_install_shows_its_output_with_no_url_credential() {
    let install = ["package", "install", "p"].as_slice();
    let verbose = ["--verbose", "package", "install", "p"].as_slice();
    for (command, args) in [
        ("cat leaky.txt; exit 3", install),
        ("cat leaky.txt >&2; exit 3", install),
        ("cat leaky.txt >&2; seq 1 20 >&2; exit 3", install),
        ("cat leaky.txt; exit 3", verbose),
    ] {
        let temp = sandbox(command);

        let output = run_sandboxed(&temp, args);

        let shown = format!("{}{}", output.stdout, output.stderr);
        assert_eq!(output.code, Some(FAILED), "{command}: {shown}");
        assert_redacted(&shown, command);
    }
}

// A successful installed-by check's stdout is its installers, which selfie prints.
#[test]
fn a_successful_installed_by_check_shows_its_installers_with_no_url_credential() {
    let temp = sandbox("cat leaky.txt");

    for args in [
        ["package", "installed-by", "p"].as_slice(),
        &["package", "installed-by", "--all"],
    ] {
        let output = run_sandboxed(&temp, args);

        let shown = format!("{}{}", output.stdout, output.stderr);
        assert_eq!(output.code, Some(FOUND), "{args:?}: {shown}");
        assert_redacted(&shown, &format!("{args:?}"));
    }
}

// A provider's stdout becomes the file, URL credentials included.
#[test]
fn a_provider_deploys_a_url_credential_byte_for_byte() {
    let temp = sandbox("cat leaky.txt");

    let output = run_sandboxed(&temp, &["dotfiles", "deploy", "--yes"]);

    let shown = format!("{}{}", output.stdout, output.stderr);
    assert_eq!(output.code, Some(CLEAN), "{shown}");
    assert_eq!(
        std::fs::read_to_string(temp.path().join("deployed")).unwrap(),
        leaky_text()
    );
    assert_secret_free(&shown, FIXTURE_TOKEN, "a successful deploy");
}

// A template's value is a command's stdout too.
#[test]
fn a_template_deploys_a_url_credential_byte_for_byte() {
    let temp = setup_default_test_config();
    let packages = temp.path().join("packages");
    let url = format!("https://user:{FIXTURE_TOKEN}@host.example/r");
    std::fs::create_dir_all(packages.join("p")).unwrap();
    std::fs::write(packages.join("url.txt"), &url).unwrap();
    std::fs::write(packages.join("p/conf.tpl"), "remote = {{ url }}\n").unwrap();
    std::fs::write(
        packages.join("p.yaml"),
        format!(
            "name: p\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\ndotfiles:\n  \
             - source: p/conf.tpl\n    target: \"~/deployed\"\n    vars:\n      \
             url: \"cat url.txt\"\n"
        ),
    )
    .unwrap();

    let output = run_sandboxed(&temp, &["dotfiles", "deploy", "--yes"]);

    let shown = format!("{}{}", output.stdout, output.stderr);
    assert_eq!(output.code, Some(CLEAN), "{shown}");
    assert_eq!(
        std::fs::read_to_string(temp.path().join("deployed")).unwrap(),
        format!("remote = {url}\n")
    );
}
