pub mod common;

use std::{fs, io::Write};

use common::{
    CLEAN, FAILED, FOUND, SELFIE_ENV, USAGE, add_package, get_command, sandboxed_command,
    set_one_second_timeout, setup_default_test_config, setup_test_config,
};
use predicates::prelude::*;
use selfie::package::PackageBuilder;

// =============================================================================
// Configuration Error Handling Tests
// =============================================================================

#[test]
fn test_missing_config_file_error() {
    // Create a temp directory without any config file
    let temp_dir = tempfile::tempdir().unwrap();

    let mut cmd = get_command();
    cmd.env("SELFIE_CONFIG_DIR", temp_dir.path());
    cmd.args(["config", "validate"]);

    cmd.assert()
        .code(FAILED)
        .stderr(predicate::str::contains("No configuration file found"));
}

#[test]
fn test_invalid_yaml_config_error() {
    let temp_dir = tempfile::tempdir().unwrap();
    let config_dir = temp_dir.path();
    fs::create_dir_all(config_dir).unwrap();

    // Create invalid YAML config
    let config_path = config_dir.join("config.yaml");
    let mut config_file = fs::File::create(&config_path).unwrap();
    writeln!(config_file, "invalid_yaml: [unclosed bracket").unwrap();

    let mut cmd = get_command();
    cmd.env("SELFIE_CONFIG_DIR", config_dir);
    cmd.args(["config", "validate"]);

    // The parser's own sentence and where it stopped, never the line itself.
    cmd.assert()
        .code(FAILED)
        .stderr(predicate::str::contains(
            "unclosed bracket '[' at line 1, column 15",
        ))
        .stderr(predicate::str::contains("invalid_yaml").not());
}

#[test]
fn test_config_missing_required_fields_error() {
    let yaml = r#"
# Missing environment field
package_directory: "/test/packages"
command_timeout: 30
"#;

    let temp_dir = setup_test_config(yaml);
    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["config", "validate"]);

    // The issues are `config validate`'s answer, on stdout.
    cmd.assert().code(FAILED).stdout(predicate::str::contains(
        "The `environment` setting is missing",
    ));
}

#[test]
fn test_config_invalid_package_directory_error() {
    let yaml = r#"
environment: "test-env"
package_directory: "relative/path/not/absolute"
command_timeout: 30
"#;

    let temp_dir = setup_test_config(yaml);
    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["config", "validate"]);

    cmd.assert()
        .code(FAILED)
        .stdout(predicate::str::contains("is not an absolute path"));
}

// =============================================================================
// Package Directory Error Handling Tests
// =============================================================================

#[test]
fn test_package_directory_not_found_error() {
    let temp_dir = setup_default_test_config();

    // Remove the packages directory
    let packages_dir = temp_dir.path().join("packages");
    fs::remove_dir_all(&packages_dir).unwrap();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    // Nothing at the path is the one case `mkdir -p` answers, so it is the one case
    // offered the command.
    cmd.assert()
        .code(FAILED)
        .stderr(predicate::str::contains("does not exist"))
        .stderr(predicate::str::contains("mkdir -p --"))
        .stdout(predicate::str::contains("mkdir -p").not());
}

#[test]
fn test_package_directory_not_readable_error() {
    // This is platform-specific and requires special setup
    // We'll implement a simpler version by using an invalid path
    let yaml = format!(
        r#"
environment: "{SELFIE_ENV}"
package_directory: "/dev/null/nonexistent/path"
command_timeout: 30
"#
    );

    let temp_dir = setup_test_config(&yaml);
    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    // A path running through a non-directory names the component in the way, and gets
    // no `mkdir -p`: that command fails with "Not a directory" here. The second
    // assertion is the one that fails if every state is described as "not found"
    // again, since the first would still pass on a sentence carrying the path.
    cmd.assert()
        .code(FAILED)
        .stderr(predicate::str::contains(
            "is below /dev/null, which is not a directory",
        ))
        .stdout(predicate::str::contains("mkdir").not());
}

// =============================================================================
// Package File Error Handling Tests
// =============================================================================

#[test]
fn test_package_file_invalid_yaml_error() {
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");

    // Create invalid YAML package file
    let invalid_package_path = packages_dir.join("invalid-package.yaml");
    fs::write(&invalid_package_path, "name: test\nversion: [unclosed").unwrap();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    cmd.assert()
        .code(FOUND) // the list continues, names the file, and exits as a finding for it
        .stdout(predicate::str::contains("invalid-package"));
}

#[test]
fn test_package_file_missing_required_fields_error() {
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");

    // Create package file with name but no environments for the current env
    let invalid_yaml = r#"
name: "incomplete-package"
# No environments defined
"#;
    let invalid_package_path = packages_dir.join("incomplete-package.yaml");
    fs::write(&invalid_package_path, invalid_yaml).unwrap();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    // The package parses, and deploy refuses it for declaring no environment.
    // The listing says so rather than leaving it out, and exits as a finding for it.
    cmd.assert()
        .code(FOUND)
        .stdout(predicate::str::contains(
            "incomplete-package ┆ refused (incomplete-package.yaml)",
        ))
        .stdout(predicate::str::contains(
            "At least one environment must be defined",
        ));
}

// The terminal shows the library's hint when a `name:` field answers the name.
#[test]
fn spec_info_by_a_name_field_suggests_the_file_name() {
    let temp_dir = setup_default_test_config();
    fs::write(
        temp_dir.path().join("packages").join("nvim.yml"),
        format!("name: NeoVim\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
    )
    .unwrap();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["spec", "info", "neovim"]);

    cmd.assert().code(FAILED).stderr(predicate::str::contains(
        "packages/nvim.yml declares `name: NeoVim`; a package is named by its file, so use 'nvim'",
    ));
}

// A named deploy prints the same hint.
#[test]
fn deploy_by_a_name_field_suggests_the_file_name() {
    let temp_dir = setup_default_test_config();
    fs::write(
        temp_dir.path().join("packages").join("nvim.yml"),
        format!("name: NeoVim\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
    )
    .unwrap();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["dotfiles", "deploy", "neovim"]);

    cmd.assert().code(FAILED).stderr(predicate::str::contains(
        "packages/nvim.yml declares `name: NeoVim`; a package is named by its file, so use 'nvim'",
    ));
}

#[test]
fn test_package_not_found_error() {
    let temp_dir = setup_default_test_config();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["spec", "info", "nonexistent-package"]);

    cmd.assert().code(FAILED).stderr(predicate::str::contains(
        "Package `nonexistent-package` not found in path",
    ));
}

#[test]
fn test_package_validation_error() {
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");

    // Create an invalid package file
    let invalid_yaml = r#"
name: "invalid-package"
environments:
  test-env:
    # Missing install command
    check: "echo 'checking'"
"#;
    let invalid_package_path = packages_dir.join("invalid-package.yaml");
    fs::write(&invalid_package_path, invalid_yaml).unwrap();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["spec", "validate", "invalid-package"]);

    cmd.assert()
        .code(FAILED)
        .stderr(predicate::str::contains("Parse error in package"));
}

// =============================================================================
// Command Execution Error Handling Tests
// =============================================================================

#[test]
fn test_package_check_command_failure() {
    let temp_dir = setup_default_test_config();

    // Create package with failing check command
    let package = PackageBuilder::default()
        .name("failing-check-package")
        .environment(SELFIE_ENV, |builder| {
            builder.install("echo 'installed'").check_some("exit 1") // This command will fail
        })
        .build();

    add_package(&temp_dir, &package);

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "check", "failing-check-package"]);

    // A check that ran and exited non-zero answered the question: not installed.
    // That is the finding `check` was asked for, so it exits as a finding and reports the
    // result, not a command error.
    cmd.assert()
        .code(FOUND)
        .stderr(predicate::str::contains("Check failed"))
        .stderr(predicate::str::contains("Command error").not());
}

#[test]
fn test_package_check_command_timeout() {
    let temp_dir = setup_default_test_config();
    // The check sleeps past the timeout.
    set_one_second_timeout(&temp_dir);

    let package = PackageBuilder::default()
        .name("timeout-package")
        .environment(SELFIE_ENV, |builder| {
            builder.install("echo 'installed'").check_some("sleep 5")
        })
        .build();

    add_package(&temp_dir, &package);

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "check", "timeout-package"]);

    // A check that never finished could not answer, so it is a failure, not a
    // finding. It says it timed out, names the setting, and does not call a
    // command that ran too long an invalid one.
    cmd.assert()
        .code(FAILED)
        .stderr(predicate::str::contains(
            "`sleep 5` timed out after 1 second, the limit `command_timeout` sets",
        ))
        .stderr(predicate::str::contains("Invalid command").not());
}

#[test]
fn test_package_install_missing_environment_error() {
    let temp_dir = setup_default_test_config();

    // Create package without the current environment
    let package = PackageBuilder::default()
        .name("wrong-env-package")
        .environment("different-env", |builder| {
            builder.install("echo 'installed'")
        })
        .build();

    add_package(&temp_dir, &package);

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "install", "wrong-env-package"]);

    cmd.assert()
        .code(FAILED)
        .stderr(predicate::str::contains("doesn't support environment"))
        .stderr(predicate::str::contains("Available environments"))
        .stdout(predicate::str::is_empty());
}

// =============================================================================
// CLI Argument Error Handling Tests
// =============================================================================

#[test]
fn test_invalid_command_error() {
    let mut cmd = get_command();
    cmd.arg("invalid-command");

    cmd.assert()
        .code(USAGE)
        .stderr(predicate::str::contains("unrecognized subcommand"));
}

#[test]
fn test_invalid_subcommand_error() {
    let mut cmd = get_command();
    cmd.args(["package", "invalid-subcommand"]);

    cmd.assert()
        .code(USAGE)
        .stderr(predicate::str::contains("unrecognized subcommand"));
}

#[test]
fn test_missing_required_argument_error() {
    let mut cmd = get_command();
    cmd.args(["package", "install"]); // Missing package_name

    cmd.assert()
        .code(USAGE)
        .stderr(predicate::str::contains("required"));
}

#[test]
fn test_invalid_flag_combination_error() {
    let mut cmd = get_command();
    cmd.args(["--invalid-flag", "package", "list"]);

    cmd.assert()
        .code(USAGE)
        .stderr(predicate::str::contains("unexpected"));
}

// =============================================================================
// Environment-Specific Error Handling Tests
// =============================================================================

#[test]
fn test_environment_override_error() {
    let temp_dir = setup_default_test_config();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["-e", "nonexistent-env", "package", "list"]);

    // An environment no package names is not an error.
    cmd.assert().code(CLEAN);
}

#[test]
fn test_invalid_package_directory_override_error() {
    let temp_dir = setup_default_test_config();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["-p", "/dev/null/nonexistent", "package", "list"]);

    // The message and its remedy both go to stderr, and nothing to stdout. The
    // remedy is also asserted for what it must *not* name: `selfie config` takes
    // a subcommand, so it cannot set the directory.
    cmd.assert()
        .code(FAILED)
        .stderr(predicate::str::contains(
            "is below /dev/null, which is not a directory",
        ))
        .stderr(predicate::str::contains(
            "selfie --package-directory <path>",
        ))
        .stderr(predicate::str::contains("selfie config --package-directory").not())
        .stdout(predicate::str::is_empty());
}

// =============================================================================
// Multiple Package Error Handling Tests
// =============================================================================

#[test]
fn test_duplicate_package_names_error() {
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");

    // Create two files with the same package name
    let package1 = PackageBuilder::default()
        .name("duplicate-package")
        .environment(SELFIE_ENV, |builder| builder.install("echo 'v1'"))
        .build();

    let package2 = PackageBuilder::default()
        .name("duplicate-package")
        .environment(SELFIE_ENV, |builder| builder.install("echo 'v2'"))
        .build();

    // Save as different filenames but same package name
    let yaml1 = selfie::yaml::serialize(&package1).unwrap();
    let yaml2 = selfie::yaml::serialize(&package2).unwrap();

    fs::write(packages_dir.join("duplicate-v1.yaml"), yaml1).unwrap();
    fs::write(packages_dir.join("duplicate-v2.yaml"), yaml2).unwrap();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["spec", "info", "duplicate-package"]);

    cmd.assert()
        .code(FAILED)
        .stderr(predicate::str::contains("not found in path"));
}

// =============================================================================
// Signal/Interrupt Error Handling Tests
// =============================================================================

#[test]
#[ignore = "hard to do"]
fn test_graceful_interruption_handling() {
    // This test would require spawning the process and sending signals
    // It's complex to implement reliably in integration tests
    // For now, we'll document it as a manual test case
    todo!("Implement with proper process control");
}

// =============================================================================
// File System Permission Error Handling Tests
// =============================================================================

#[test]
fn test_config_file_read_permission_denied() {
    // This requires platform-specific permission manipulation
    // We'll implement a simpler version using an invalid path
    let mut cmd = get_command();
    cmd.env("SELFIE_CONFIG_DIR", "/dev/null");
    cmd.args(["config", "validate"]);

    cmd.assert()
        .code(FAILED)
        .stderr(predicate::str::contains("No configuration file found"));
}

// =============================================================================
// Edge Case Error Handling Tests
// =============================================================================

#[test]
fn test_empty_package_name_error() {
    let temp_dir = setup_default_test_config();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["spec", "info", ""]);

    cmd.assert()
        .code(FAILED)
        .stderr(predicate::str::contains("not found in path"));
}

#[test]
fn test_package_name_with_special_characters() {
    let temp_dir = setup_default_test_config();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["spec", "info", "package/with/slashes"]);

    cmd.assert()
        .code(FAILED)
        .stderr(predicate::str::contains("not found in path"));
}

#[test]
fn test_very_long_package_name_error() {
    let temp_dir = setup_default_test_config();
    let long_name = "a".repeat(1000);

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["spec", "info", &long_name]);

    cmd.assert()
        .code(FAILED)
        .stderr(predicate::str::contains("not found in path"));
}

// =============================================================================
// Resource Exhaustion Error Handling Tests
// =============================================================================

#[test]
fn test_large_number_of_invalid_packages() {
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");

    // Create many invalid package files
    for i in 0..10 {
        let invalid_yaml = format!("name: invalid-{i}\nversion: [unclosed");
        let path = packages_dir.join(format!("invalid-{i}.yaml"));
        fs::write(&path, invalid_yaml).unwrap();
    }

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    // Should handle all invalid packages gracefully
    cmd.assert()
        .code(FOUND)
        .stdout(predicate::str::contains("invalid-"));
}

// =============================================================================
// Output Format Error Handling Tests
// =============================================================================

#[test]
fn test_broken_terminal_output_handling() {
    // Test that the CLI handles broken pipe/terminal issues gracefully
    let temp_dir = setup_default_test_config();

    let package = PackageBuilder::default()
        .name("test-package")
        .environment(SELFIE_ENV, |builder| builder.install("echo 'test'"))
        .build();

    add_package(&temp_dir, &package);

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    // Should succeed even if output handling has issues
    cmd.assert().code(CLEAN);
}

// =============================================================================
// Comprehensive Error Recovery Tests
// =============================================================================

#[test]
fn test_partial_package_directory_corruption() {
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");

    // Add some valid packages
    let valid_package = PackageBuilder::default()
        .name("valid-package")
        .environment(SELFIE_ENV, |builder| builder.install("echo 'valid'"))
        .build();

    add_package(&temp_dir, &valid_package);

    // Add some corrupted files
    fs::write(
        packages_dir.join("corrupted1.yaml"),
        "invalid yaml content [[[",
    )
    .unwrap();
    fs::write(
        packages_dir.join("corrupted2.yaml"),
        "name: test\nversion: ",
    )
    .unwrap();

    // Add non-yaml files that should be ignored
    fs::write(
        packages_dir.join("README.txt"),
        "This is not a package file",
    )
    .unwrap();
    fs::write(packages_dir.join("backup.bak"), "old config").unwrap();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    // Should list valid packages and report errors for invalid ones
    cmd.assert()
        .code(FOUND)
        .stdout(predicate::str::contains("valid-package"))
        .stdout(predicate::str::contains("corrupted"));
}

#[test]
fn test_mixed_error_scenarios_resilience() {
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");

    // Create a mix of valid, invalid, and problematic packages
    let valid_package = PackageBuilder::default()
        .name("working-package")
        .environment(SELFIE_ENV, |builder| builder.install("echo 'works'"))
        .build();

    add_package(&temp_dir, &valid_package);

    // Invalid YAML
    fs::write(
        packages_dir.join("bad-yaml.yaml"),
        "name: test\nversion: [unclosed",
    )
    .unwrap();

    // Missing required fields
    fs::write(packages_dir.join("incomplete.yaml"), "name: incomplete").unwrap();

    // Valid structure but invalid data
    let invalid_data = r#"
name: "invalid-data"
version: "not-a-version"
environments:
  test-env:
    install: ""
"#;
    fs::write(packages_dir.join("invalid-data.yaml"), invalid_data).unwrap();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    // Should show the working package and report all errors
    cmd.assert()
        .code(FOUND)
        .stdout(predicate::str::contains("working-package"));
}
