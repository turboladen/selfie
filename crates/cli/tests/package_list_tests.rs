pub mod common;

use std::fs;

use common::{
    CLEAN, FAILED, FOUND, USAGE, add_package, run_sandboxed, sandboxed_command,
    setup_default_test_config, shown,
};
use predicates::prelude::*;
use selfie::package::PackageBuilder;

const SELFIE_ENV: &str = "test-env";

#[test]
fn test_package_list_empty() {
    // Test with no packages
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");
    fs::create_dir_all(&packages_dir).unwrap();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    // Should succeed but not list any packages
    cmd.assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("No packages found."));
}

#[test]
fn test_package_list_single_package() {
    let temp_dir = setup_default_test_config();

    // Create a single package
    let package = PackageBuilder::default()
        .name("test-package")
        .environment(SELFIE_ENV, |b| b.install("echo 'Hello'"))
        .build();

    add_package(&temp_dir, &package);

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    cmd.assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("test-package"));
}

#[test]
fn test_package_list_multiple_packages() {
    let temp_dir = setup_default_test_config();

    // Create multiple packages
    let packages = vec![
        PackageBuilder::default()
            .name("package-a")
            .environment(SELFIE_ENV, |b| b.install("echo 'Install A'"))
            .build(),
        PackageBuilder::default()
            .name("package-b")
            .environment(SELFIE_ENV, |b| b.install("echo 'Install B'"))
            .build(),
        PackageBuilder::default()
            .name("package-c")
            .environment("other-env", |b| b.install("echo 'Install C'"))
            .build(),
    ];

    for package in &packages {
        add_package(&temp_dir, package);
    }

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    // Only the packages that support the current environment are listed.
    let output = cmd.assert().code(CLEAN).get_output().stdout.clone();
    let output_str = String::from_utf8_lossy(&output);
    assert!(output_str.contains("package-a"), "got:\n{output_str}");
    assert!(output_str.contains("package-b"), "got:\n{output_str}");
    // package-c supports only another environment.
    assert!(!output_str.contains("package-c"));
}

#[test]
fn test_package_list_different_environments() {
    let temp_dir = setup_default_test_config();

    // Create packages with different environment configurations
    let packages = vec![
        // Package with current environment
        PackageBuilder::default()
            .name("current-env-package")
            .environment(SELFIE_ENV, |b| b.install("echo 'Current'"))
            .build(),
        // Package with multiple environments including current
        PackageBuilder::default()
            .name("multi-env-package")
            .environment(SELFIE_ENV, |b| b.install("echo 'Multi current'"))
            .environment("other-env", |b| b.install("echo 'Multi other'"))
            .build(),
        // Package without the current environment
        PackageBuilder::default()
            .name("different-env-package")
            .environment("other-env", |b| b.install("echo 'Different'"))
            .build(),
    ];

    for package in &packages {
        add_package(&temp_dir, package);
    }

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    // Should show only packages relevant to current environment
    let output = cmd.assert().code(CLEAN).get_output().stdout.clone();
    let output_str = String::from_utf8_lossy(&output);

    // Verify only relevant packages are shown
    assert!(output_str.contains("current-env-package"));
    assert!(output_str.contains("multi-env-package"));

    // different-env-package should NOT be shown since it doesn't support current environment
    assert!(!output_str.contains("different-env-package"));
}

#[test]
fn test_package_list_with_no_color_flag() {
    let temp_dir = setup_default_test_config();

    let package = PackageBuilder::default()
        .name("test-package")
        .environment(SELFIE_ENV, |b| b.install("echo 'Hello'"))
        .build();

    add_package(&temp_dir, &package);

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["--no-color", "package", "list"]);

    // Should not contain ANSI color codes
    let output = cmd.assert().code(CLEAN).get_output().stdout.clone();
    let output_str = String::from_utf8_lossy(&output);
    assert!(!output_str.contains("\x1B["), "Output: {output_str}");
}

#[test]
fn test_package_list_shows_status() {
    let temp_dir = setup_default_test_config();

    // Create a package with a check command
    let package = PackageBuilder::default()
        .name("test-package-with-check")
        .environment(SELFIE_ENV, |b| {
            b.install("echo 'Installing'")
                .check(Some("echo 'check command' > /dev/null && exit 0"))
        })
        .build();

    add_package(&temp_dir, &package);

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    // Should contain the package name and a status indicator
    cmd.assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("test-package-with-check"))
        .stdout(predicate::str::contains("Installed"));
}

#[test]
fn test_package_list_shows_no_check_status() {
    let temp_dir = setup_default_test_config();

    // Create a package without a check command
    let package = PackageBuilder::default()
        .name("no-check-package")
        .environment(SELFIE_ENV, |b| b.install("echo 'Installing'"))
        .build();

    add_package(&temp_dir, &package);

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    // Should show the package name and "No check" status
    cmd.assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("no-check-package"))
        .stdout(predicate::str::contains("No check"));
}

#[test]
fn test_package_list_non_existent_directory() {
    let temp_dir = setup_default_test_config();

    // Remove the packages directory that was created
    let packages_dir = temp_dir.path().join("packages");
    fs::remove_dir_all(&packages_dir).unwrap();
    // fs::remove_dir_all(&packages_dir).ok();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    // Should fail with appropriate error about missing directory
    cmd.assert()
        .code(FAILED)
        .stderr(predicate::str::contains("does not exist"));
}

#[test]
fn test_package_list_all_flag_environment_ordering() {
    let temp_dir = setup_default_test_config();

    // Create packages with multiple environments in different orders
    let packages = vec![
        // Package where current environment is not first alphabetically
        PackageBuilder::default()
            .name("bacon")
            .environment("arch-home", |b| b.install("echo 'Install on arch'"))
            .environment(SELFIE_ENV, |b| b.install("echo 'Install on test-env'"))
            .build(),
        // Package where current environment is first alphabetically
        PackageBuilder::default()
            .name("bat")
            .environment(SELFIE_ENV, |b| b.install("echo 'Install on test-env'"))
            .environment("ubuntu-server", |b| b.install("echo 'Install on ubuntu'"))
            .build(),
    ];

    for package in &packages {
        add_package(&temp_dir, package);
    }

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list", "--all-environments"]);

    let output = cmd.assert().code(CLEAN).get_output().stdout.clone();
    let output_str = String::from_utf8_lossy(&output);

    // For bacon: current environment (test-env) should come first, then arch-home
    let bacon_line = output_str
        .lines()
        .find(|line| line.contains("bacon"))
        .expect("bacon package should be in output");

    // In streaming spinner format, environments are shown in parentheses at end of line
    assert!(
        bacon_line.contains("*test-env"),
        "Current environment should be marked for bacon: {bacon_line}"
    );
    assert!(
        bacon_line.contains("arch-home"),
        "Should contain arch-home for bacon: {bacon_line}"
    );

    // For bat: current environment (test-env) should come first, then ubuntu-server
    let bat_line = output_str
        .lines()
        .find(|line| line.contains("bat"))
        .expect("bat package should be in output");

    assert!(
        bat_line.contains("*test-env"),
        "Current environment should be marked for bat: {bat_line}"
    );
    assert!(
        bat_line.contains("ubuntu-server"),
        "Should contain ubuntu-server for bat: {bat_line}"
    );
}

#[test]
fn test_package_list_all_flag_shows_all_packages() {
    let temp_dir = setup_default_test_config();

    // Create packages with different environment support
    let packages = vec![
        // Package with current environment
        PackageBuilder::default()
            .name("current-env-package")
            .environment(SELFIE_ENV, |b| b.install("echo 'Current'"))
            .build(),
        // Package without current environment
        PackageBuilder::default()
            .name("different-env-package")
            .environment("other-env", |b| b.install("echo 'Different'"))
            .build(),
    ];

    for package in &packages {
        add_package(&temp_dir, package);
    }

    // Test default behavior (only relevant packages)
    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    let output = cmd.assert().code(CLEAN).get_output().stdout.clone();
    let output_str = String::from_utf8_lossy(&output);

    assert!(output_str.contains("current-env-package"));
    assert!(!output_str.contains("different-env-package"));

    // Test --all flag behavior (all packages)
    let mut cmd_all = sandboxed_command(&temp_dir);
    cmd_all.args(["package", "list", "--all-environments"]);

    let output_all = cmd_all.assert().code(CLEAN).get_output().stdout.clone();
    let output_all_str = String::from_utf8_lossy(&output_all);

    assert!(output_all_str.contains("current-env-package"));
    assert!(output_all_str.contains("different-env-package"));
    // In streaming format, environments are shown in parentheses on each line
    assert!(
        output_all_str.contains("other-env"),
        "Should show environment names in --all mode"
    );
}

#[test]
fn test_package_list_all_flag_not_relevant_status() {
    let temp_dir = setup_default_test_config();

    // Create a package that doesn't support the current environment
    let package_not_relevant = PackageBuilder::default()
        .name("not-relevant-package")
        .environment("other-env", |b| {
            b.install("echo 'Install on other-env'")
                .check(Some("echo 'check on other-env'"))
        })
        .build();

    // Create a package that supports current environment but has no check
    let package_no_check = PackageBuilder::default()
        .name("no-check-package")
        .environment(SELFIE_ENV, |b| b.install("echo 'Install on test-env'"))
        .build();

    add_package(&temp_dir, &package_not_relevant);
    add_package(&temp_dir, &package_no_check);

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list", "--all-environments"]);

    let output = cmd.assert().code(CLEAN).get_output().stdout.clone();
    let output_str = String::from_utf8_lossy(&output);

    // Package not relevant to current environment should show N/A
    let not_relevant_line = output_str
        .lines()
        .find(|line| line.contains("not-relevant-package"))
        .expect("not-relevant-package should be in output");
    assert!(
        not_relevant_line.contains("N/A"),
        "Package not relevant should show N/A: {not_relevant_line}"
    );

    // Package with no check command should show "No check"
    let no_check_line = output_str
        .lines()
        .find(|line| line.contains("no-check-package"))
        .expect("no-check-package should be in output");
    assert!(
        no_check_line.contains("No check"),
        "Package with no check should show 'No check': {no_check_line}"
    );
}

#[test]
fn test_package_list_default_behavior_filters_by_environment() {
    let temp_dir = setup_default_test_config();

    // Create a package that supports current environment but has no check
    let package_no_check = PackageBuilder::default()
        .name("no-check-package")
        .environment(SELFIE_ENV, |b| b.install("echo 'Install on test-env'"))
        .build();

    // Create a package that supports current environment with check
    let package_with_check = PackageBuilder::default()
        .name("with-check-package")
        .environment(SELFIE_ENV, |b| {
            b.install("echo 'Install on test-env'")
                .check(Some("echo 'check on test-env'"))
        })
        .build();

    add_package(&temp_dir, &package_no_check);
    add_package(&temp_dir, &package_with_check);

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    let output = cmd.assert().code(CLEAN).get_output().stdout.clone();
    let output_str = String::from_utf8_lossy(&output);

    // Both packages should be shown since they support current environment
    assert!(output_str.contains("no-check-package"));
    assert!(output_str.contains("with-check-package"));

    // Package with no check command should show "No check"
    let no_check_line = output_str
        .lines()
        .find(|line| line.contains("no-check-package"))
        .expect("no-check-package should be in output");
    assert!(
        no_check_line.contains("No check"),
        "Package with no check should show 'No check': {no_check_line}"
    );
}

#[test]
fn test_package_list_environment_mismatch_shows_stats() {
    let temp_dir = setup_default_test_config();

    // Create packages that support different environments but not the current one
    let packages = vec![
        PackageBuilder::default()
            .name("macos-package")
            .environment("macos", |b| b.install("echo 'Install on macOS'"))
            .build(),
        PackageBuilder::default()
            .name("ubuntu-package")
            .environment("ubuntu", |b| b.install("echo 'Install on Ubuntu'"))
            .environment("debian", |b| b.install("echo 'Install on Debian'"))
            .build(),
        PackageBuilder::default()
            .name("multi-env-package")
            .environment("windows", |b| b.install("echo 'Install on Windows'"))
            .environment("macos", |b| b.install("echo 'Install on macOS'"))
            .environment("ubuntu", |b| b.install("echo 'Install on Ubuntu'"))
            .build(),
    ];

    for package in packages {
        add_package(&temp_dir, &package);
    }

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    cmd.assert()
        .code(CLEAN)
        .stdout(predicate::str::contains(
            "No packages found for environment 'test-env'.",
        ))
        .stdout(predicate::str::contains(
            "Packages by environment in this directory:",
        ))
        .stdout(predicate::str::contains("Environment"))
        .stdout(predicate::str::contains("Package Count"))
        .stdout(predicate::str::contains("macos"))
        .stdout(predicate::str::contains("ubuntu"))
        .stdout(predicate::str::contains("windows"))
        .stdout(predicate::str::contains("debian"))
        // The advice is about the run, not the answer, so it is on stderr.
        .stderr(predicate::str::contains("Suggestion"))
        .stderr(predicate::str::contains("--environment <env>"))
        .stderr(predicate::str::contains("--all-environments"))
        .stdout(predicate::str::contains("Suggestion").not());
}

// The row's Package column is the file's own name, so a reason that named the file
// again would print it twice across one line. The reason has no path in it, and
// this is where that shows.
#[test]
fn an_invalid_package_row_names_the_file_once_and_fits_one_line() {
    let temp_dir = setup_default_test_config();
    // A valid package beside the broken one: the listing has to carry on past it.
    add_package(
        &temp_dir,
        &PackageBuilder::default()
            .name("valid-package")
            .environment(SELFIE_ENV, |b| b.install("echo 'Valid'"))
            .build(),
    );
    let packages_dir = temp_dir.path().join("packages");
    fs::create_dir_all(&packages_dir).unwrap();
    fs::write(
        packages_dir.join("broken.yml"),
        "name: broken\ndotfiles:\n  - command: op read op://vault/private/token\n    \
         target: ~/.creds\nenvironments: {oops\n",
    )
    .unwrap();

    let output = sandboxed_command(&temp_dir)
        .args(["package", "list"])
        .assert()
        .code(FOUND)
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8(output).expect("stdout must be UTF-8");

    assert!(
        stdout.contains("valid-package"),
        "the valid package must still be listed, got: {stdout}"
    );
    let row = stdout
        .lines()
        .find(|line| line.contains("broken"))
        .unwrap_or_else(|| panic!("the invalid package must be listed, got: {stdout}"));

    assert_eq!(
        row.matches("broken").count(),
        1,
        "the file must be named once in the row, got: {row}"
    );
    // The whole listing, not the row alone: text the row does not have room for
    // lands on the lines after it, so a scan bounded by the row reports a clean
    // run over a message that quoted the spec.
    //
    // Fragments no path can hold, because the listing also prints the sandbox
    // directory and a bare word could match its random name.
    assert!(
        !stdout.contains("op://") && !stdout.contains("op read"),
        "the listing must not quote the file, got: {stdout}"
    );
    // The whole reason, head and tail, on the row the name column is on. A message
    // that still carried a source snippet would put its tail on later lines, and
    // the column layout would survive that unremarked.
    assert!(
        row.contains("YAML parsing error") && row.contains("at line 5, column 15"),
        "the row must carry the entire reason, got: {row}"
    );
}

// A spec carrying a key that shadows `environments:` parses, and every command
// reading its environments must say so rather than read the decoy. The fixture
// keeps a real `environments:` too, so the refusal comes from the key alone.
mod a_spec_selfie_will_not_read {
    use super::*;

    fn write_shadowed(temp_dir: &tempfile::TempDir) {
        fs::write(
            temp_dir.path().join("packages").join("shadowed.yml"),
            format!(
                "name: shadowed\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n\
                 _environments:\n  {SELFIE_ENV}:\n    install: \"echo decoy\"\n"
            ),
        )
        .unwrap();
    }

    fn combined(output: &std::process::Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    #[test]
    fn package_list_names_it_as_refused_and_exits_3() {
        let temp_dir = setup_default_test_config();
        write_shadowed(&temp_dir);

        let output = sandboxed_command(&temp_dir)
            .args(["package", "list"])
            .output()
            .unwrap();

        let text = combined(&output);
        assert_eq!(output.status.code(), Some(FOUND), "{text}");
        assert!(text.contains("shadowed"), "{text}");
        assert!(text.contains("refused"), "{text}");
        assert!(text.contains("_environments"), "{text}");
        assert!(
            text.contains("0 valid package(s) and 1 refused package(s)"),
            "{text}"
        );
        assert!(!text.contains("No packages found"), "{text}");
    }

    #[test]
    fn spec_list_names_it_as_refused() {
        let temp_dir = setup_default_test_config();
        write_shadowed(&temp_dir);

        let output = sandboxed_command(&temp_dir)
            .args(["spec", "list"])
            .output()
            .unwrap();

        let text = combined(&output);
        assert_eq!(output.status.code(), Some(CLEAN), "{text}");
        assert!(text.contains("Refused: shadowed"), "{text}");
        assert!(text.contains("_environments"), "{text}");
    }

    // Described with the reason in place of the environments, and exits clean.
    #[test]
    fn spec_info_shows_the_reason_instead_of_the_environments() {
        let temp_dir = setup_default_test_config();
        write_shadowed(&temp_dir);

        let output = sandboxed_command(&temp_dir)
            .args(["spec", "info", "shadowed"])
            .output()
            .unwrap();

        let text = combined(&output);
        assert_eq!(output.status.code(), Some(CLEAN), "{text}");
        assert!(text.contains("Refused"), "{text}");
        assert!(text.contains("_environments"), "{text}");
        assert!(!text.contains("Environments"), "{text}");
    }

    #[test]
    fn package_status_refuses_it_and_exits_1() {
        let temp_dir = setup_default_test_config();
        write_shadowed(&temp_dir);

        let output = sandboxed_command(&temp_dir)
            .args(["package", "status", "shadowed"])
            .output()
            .unwrap();

        let text = combined(&output);
        assert_eq!(output.status.code(), Some(FAILED), "{text}");
        assert!(text.contains("_environments"), "{text}");
    }
}

// The listing is a table: a package's status and, under `--all-environments`, its
// environments are cells of their own, and an unreadable or refused spec is a
// row whose Status says why.
mod table {
    use super::*;

    fn listing(args: &[&str]) -> String {
        let temp_dir = setup_default_test_config();
        let packages = temp_dir.path().join("packages");
        fs::write(
            packages.join("bat.yaml"),
            "name: bat\nenvironments:\n  test-env:\n    install: \"true\"\n    check: \"true\"\n  other-env:\n    install: \"true\"\n",
        )
        .unwrap();
        fs::write(packages.join("broken.yaml"), "name: [unterminated\n").unwrap();
        fs::write(packages.join("noenv.yaml"), "name: noenv\n").unwrap();
        let output = sandboxed_command(&temp_dir).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(FOUND), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        // Paths printed in a row are relative to the package directory.
        assert!(
            !stdout
                .lines()
                .any(|l| l.contains("┆") && l.contains(temp_dir.path().to_str().unwrap())),
            "{stdout}"
        );
        stdout
    }

    fn row<'a>(stdout: &'a str, name: &str) -> Vec<&'a str> {
        let line = stdout
            .lines()
            .find(|l| l.contains(&format!(" {name} ")) && l.contains('┆'))
            .unwrap_or_else(|| panic!("no row for {name}:\n{stdout}"));
        line.trim_matches(|c| c == '│' || c == ' ')
            .split('┆')
            .map(str::trim)
            .collect()
    }

    #[test]
    fn all_puts_status_and_environments_in_their_own_cells() {
        let stdout = listing(&["package", "list", "--all-environments"]);

        let bat = row(&stdout, "bat");
        assert_eq!(bat[1], "bat", "{bat:?}");
        assert_eq!(bat[2], "Installed", "{bat:?}");
        assert!(
            bat[4].contains("*test-env") && bat[4].contains("other-env"),
            "{bat:?}"
        );
        assert!(!stdout.contains("Installed ("), "{stdout}");
    }

    // Control: without `--all-environments` there is no Environments column.
    #[test]
    fn without_all_there_is_no_environments_column() {
        let stdout = listing(&["package", "list"]);

        assert!(!stdout.contains("Environments"), "{stdout}");
        assert_eq!(row(&stdout, "bat").len(), 4, "{stdout}");
    }

    #[test]
    fn an_unreadable_or_refused_spec_is_a_row_saying_why() {
        let all = listing(&["package", "list", "--all-environments"]);
        let broken = row(&all, "broken");
        assert!(broken[2].starts_with("unparsable: "), "{broken:?}");
        assert_eq!(broken[3], "-", "{broken:?}");

        // A spec with no environment is refused for this one, and for every
        // one under `--all-environments`, where it has no environments to show.
        for args in [
            &["package", "list"][..],
            &["package", "list", "--all-environments"],
        ] {
            let stdout = listing(args);
            let noenv = row(&stdout, "noenv");
            assert!(
                noenv[2].starts_with("refused (noenv.yaml): ")
                    && noenv[2].contains("At least one environment"),
                "{args:?}: {noenv:?}"
            );
        }
        assert_eq!(row(&all, "noenv")[3], "-", "{all}");
    }

    // A spec with no environment alone makes `--all-environments` exit 3, as it does without
    // `--all-environments`: the listing found a spec selfie will not read.
    #[test]
    fn all_exits_3_for_a_spec_declaring_no_environment() {
        let temp_dir = setup_default_test_config();
        let packages = temp_dir.path().join("packages");
        fs::write(
            packages.join("bat.yaml"),
            "name: bat\nenvironments:\n  test-env:\n    install: \"true\"\n",
        )
        .unwrap();
        fs::write(packages.join("noenv.yaml"), "name: noenv\n").unwrap();

        let output = sandboxed_command(&temp_dir)
            .args(["package", "list", "--all-environments"])
            .output()
            .unwrap();

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(FOUND), "{output:?}");
        assert!(
            stdout.contains("1 valid package(s) and 1 refused package(s)"),
            "{stdout}"
        );
    }

    // The directory a refused row's path is relative to is named before the
    // table, so output cut short still says where the file is.
    #[test]
    fn the_package_directory_is_named_before_the_table() {
        let stdout = listing(&["package", "list"]);

        let directory = stdout
            .lines()
            .position(|l| l.starts_with("Packages: "))
            .unwrap_or_else(|| panic!("{stdout}"));
        let first_row = stdout.lines().position(|l| l.contains('┆')).unwrap();
        assert!(directory < first_row, "{stdout}");
    }

    // The counts are the summary line's, printed once.
    #[test]
    fn the_counts_are_printed_once() {
        let stdout = listing(&["package", "list"]);

        assert_eq!(stdout.matches("refused package(s)").count(), 1, "{stdout}");
    }
}

// Two files claiming one name are no package: each is a refused row naming both
// files, no check of either runs, and the listing is Found until one is removed.
#[test]
fn an_ambiguous_name_is_listed_as_refused_rows() {
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");
    fs::create_dir_all(&packages_dir).unwrap();
    let marker = temp_dir.path().join("checked");
    for ext in ["yml", "yaml"] {
        fs::write(
            packages_dir.join(format!("bat.{ext}")),
            format!(
                "name: bat\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n    check: \"touch {}\"\n",
                marker.display()
            ),
        )
        .unwrap();
    }

    let output = sandboxed_command(&temp_dir)
        .args(["package", "list"])
        .assert()
        .code(FOUND)
        .get_output()
        .clone();

    let both = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(both.contains("bat.yaml, bat.yml"), "{both}");
    assert!(!marker.exists(), "no check of an ambiguous name may run");
}

// A refused row of an ambiguous name is labeled by the name the files claim, not
// by a `name:` field that says something else.
#[test]
fn an_ambiguous_row_is_labeled_by_the_files_name() {
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");
    fs::create_dir_all(&packages_dir).unwrap();
    for ext in ["yml", "yaml"] {
        fs::write(
            packages_dir.join(format!("nvim.{ext}")),
            format!("name: neovim\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
        )
        .unwrap();
    }

    let output = sandboxed_command(&temp_dir)
        .args(["package", "list"])
        .assert()
        .code(FOUND)
        .get_output()
        .clone();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("nvim"), "{stdout}");
    assert!(!stdout.contains("neovim"), "{stdout}");
}

// The status cell of the row whose name is `name`, in a listing's table.
fn status_cell<'a>(listing: &'a str, name: &str) -> &'a str {
    let row = listing
        .lines()
        .find(|line| {
            line.split('┆')
                .nth(1)
                .is_some_and(|cell| cell.trim() == name)
        })
        .unwrap_or_else(|| panic!("no row for {name} in:\n{listing}"));
    row.split('┆')
        .nth(2)
        .unwrap_or_else(|| panic!("no status cell in: {row}"))
        .trim()
        .trim_end_matches('│')
        .trim()
}

// A check the shell cannot run still lists as not installed, and the row
// names what the shell said. An ordinary non-zero exit lists plainly. The
// listing's exit status is the same either way.
#[test]
fn a_check_the_shell_cannot_run_lists_its_diagnosis() {
    let temp_dir = setup_default_test_config();
    // Checks run in the package directory, so a relative path reaches the
    // script with no quoting, whatever the temporary directory is called.
    let packages = temp_dir.path().join("packages");
    fs::create_dir_all(&packages).unwrap();
    fs::write(packages.join("not-executable.sh"), "#!/bin/sh\ntrue\n").unwrap();
    let missing = format!("selfie-no-such-command-{}", std::process::id());
    for (name, check) in [
        ("missing", missing.as_str()),
        ("unexecutable", "./not-executable.sh"),
        ("exits-one", "exit 1"),
        ("present", "true"),
    ] {
        let package = PackageBuilder::default()
            .name(name)
            .environment(SELFIE_ENV, |b| b.install("true").check_some(check))
            .build();
        add_package(&temp_dir, &package);
    }

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "list"]);

    let output = cmd.assert().code(CLEAN).get_output().stdout.clone();
    let listing = String::from_utf8_lossy(&output);
    assert_eq!(
        status_cell(&listing, "missing"),
        "Not installed (command not found, exit code 127)"
    );
    assert_eq!(
        status_cell(&listing, "unexecutable"),
        "Not installed (command not executable, exit code 126)"
    );
    assert_eq!(status_cell(&listing, "exits-one"), "Not installed");
    assert_eq!(status_cell(&listing, "present"), "Installed");
}

// `package check` words a check the shell could not run as the listing does,
// and still finds the package not installed.
#[test]
fn package_check_names_the_shells_diagnosis() {
    let temp_dir = setup_default_test_config();
    let missing = format!("selfie-no-such-command-{}", std::process::id());
    let package = PackageBuilder::default()
        .name("missing")
        .environment(SELFIE_ENV, |b| b.install("true").check_some(&missing))
        .build();
    add_package(&temp_dir, &package);

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "check", "missing"]);

    let output = cmd.assert().code(FOUND).get_output().clone();
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        all.contains("found it not installed (command not found, exit code 127)"),
        "got:\n{all}"
    );
}

// The listings take `--all-environments`. `--all` means every package a command
// can act on, in place of one named, so a listing has no such flag.
#[test]
fn a_listing_has_no_all_flag() {
    let temp_dir = setup_default_test_config();
    add_package(
        &temp_dir,
        &PackageBuilder::default()
            .name("away")
            .environment("elsewhere", |env| env.install("true"))
            .build(),
    );

    for group in ["package", "spec"] {
        let old = run_sandboxed(&temp_dir, &[group, "list", "--all"]);
        assert_eq!(old.code, Some(USAGE), "{group}: {}", shown(&old));
        assert!(
            old.stderr.contains("unexpected argument '--all'"),
            "{group}: {}",
            shown(&old)
        );

        let here = run_sandboxed(&temp_dir, &[group, "list"]);
        assert!(!here.stdout.contains("away"), "{group}: {}", shown(&here));
        let every = run_sandboxed(&temp_dir, &[group, "list", "--all-environments"]);
        assert_eq!(every.code, Some(CLEAN), "{group}: {}", shown(&every));
        assert!(every.stdout.contains("away"), "{group}: {}", shown(&every));
    }
}

// Adds one package per `(name, check)`, each for the current environment.
fn add_checked(temp_dir: &tempfile::TempDir, packages: &[(&str, Option<&str>)]) {
    for (name, check) in packages {
        let package = PackageBuilder::default()
            .name(name)
            .environment(SELFIE_ENV, |b| b.install("true").check(*check))
            .build();
        add_package(temp_dir, &package);
    }
}

// Runs `selfie package list` with `flags`, and returns its stdout and stderr
// once it exits with `code`.
fn list(temp_dir: &tempfile::TempDir, flags: &[&str], code: i32) -> (String, String) {
    let mut cmd = sandboxed_command(temp_dir);
    cmd.args(["package", "list"]).args(flags);
    let assert = cmd.assert().code(code);
    let output = assert.get_output();
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

// Writes a spec whose install command is `brew`, never run here, and puts its
// program where `folder` says, under the sandbox's home directory.
fn add_program(temp_dir: &tempfile::TempDir, name: &str, folder: &str) {
    let spec = format!(
        "name: {name}\nenvironments:\n  test-env:\n    install: \"brew install {name}\"\n    check: \"true\"\n"
    );
    fs::create_dir_all(temp_dir.path().join("packages")).unwrap();
    fs::write(temp_dir.path().join(format!("packages/{name}.yml")), spec).unwrap();
    let folder = temp_dir.path().join(folder);
    fs::create_dir_all(&folder).unwrap();
    test_common::write_executable(&folder.join(name), "");
}

// A conflict is an answer, so finding one is clean.
#[test]
fn conflicts_lists_only_the_packages_from_another_installer() {
    let temp_dir = setup_default_test_config();
    add_program(&temp_dir, "sandbox-stray", ".cargo/bin");
    add_program(&temp_dir, "sandbox-placed", ".local/bin");

    let (stdout, _) = list(&temp_dir, &["--conflicts"], CLEAN);
    assert!(stdout.contains("┆ ⚠ cargo "), "{stdout}");
    assert!(!stdout.contains("sandbox-placed"), "{stdout}");
    assert!(
        stdout.contains("1 of 2 packages has conflicting installers in environment 'test-env'"),
        "{stdout}"
    );

    // Control: a plain listing shows both, the second with its folder, which
    // names no installer and so is no conflict.
    let (stdout, _) = list(&temp_dir, &[], CLEAN);
    assert!(stdout.contains("┆ ⚠ cargo "), "{stdout}");
    assert!(stdout.contains("/.local/bin "), "{stdout}");
}

#[test]
fn conflicts_is_refused_with_either_other_flag() {
    let temp_dir = setup_default_test_config();

    for other in ["--not-installed", "--all-environments"] {
        let (_, stderr) = list(&temp_dir, &["--conflicts", other], USAGE);
        assert!(stderr.contains("cannot be used with"), "{other}: {stderr}");
    }
}

#[test]
fn a_status_card_says_what_installed_the_package() {
    let temp_dir = setup_default_test_config();
    add_program(&temp_dir, "sandbox-stray", ".cargo/bin");
    add_checked(&temp_dir, &[("sandbox-absent", Some("true"))]);
    let card = |name: &str| {
        let mut command = sandboxed_command(&temp_dir);
        let assert = command.args(["package", "status", name]).assert();
        let output = assert.code(CLEAN).get_output().stdout.clone();
        String::from_utf8(output).unwrap()
    };

    let stray = card("sandbox-stray");
    assert!(stray.contains("⚠ cargo"), "{stray}");
    assert!(stray.contains("(expected homebrew)"), "{stray}");

    // Control: with no program found there is nothing to say.
    let absent = card("sandbox-absent");
    assert!(!absent.contains("Installed by"), "{absent}");
}

const SUGGESTED: &str = "Add --not-installed to list only";

// Packages that are not installed are the answer, so finding some is clean.
#[test]
fn not_installed_lists_only_those_and_counts_the_rest() {
    let temp_dir = setup_default_test_config();
    add_checked(
        &temp_dir,
        &[
            ("absent-tool", Some("false")),
            ("present-tool", Some("true")),
            ("unchecked-tool", None),
        ],
    );

    let (stdout, stderr) = list(&temp_dir, &["--not-installed"], CLEAN);

    assert!(stdout.contains("absent-tool"), "{stdout}");
    assert!(!stdout.contains("present-tool"), "{stdout}");
    assert!(!stdout.contains("unchecked-tool"), "{stdout}");
    assert!(
        stdout.contains(
            "1 of 3 packages is not installed in environment 'test-env' (1 has no check command)"
        ),
        "{stdout}"
    );
    assert!(!stderr.contains(SUGGESTED), "{stderr}");
}

// A directory whose packages are all installed is not an empty one.
#[test]
fn not_installed_with_nothing_missing_says_so() {
    let temp_dir = setup_default_test_config();
    add_checked(&temp_dir, &[("a", Some("true")), ("b", Some("true"))]);

    let (stdout, _) = list(&temp_dir, &["--not-installed"], CLEAN);

    assert!(
        stdout.contains("0 of 2 packages are not installed in environment 'test-env'"),
        "{stdout}"
    );
    assert!(!stdout.contains("No packages found"), "{stdout}");
    assert!(!stdout.contains("check command"), "{stdout}");
}

// A spec selfie could not read may be for a package that is not installed.
#[test]
fn not_installed_keeps_a_spec_it_could_not_read() {
    let temp_dir = setup_default_test_config();
    add_checked(&temp_dir, &[("present-tool", Some("true"))]);
    fs::write(temp_dir.path().join("packages/broken.yml"), "name: [").unwrap();

    let (stdout, _) = list(&temp_dir, &["--not-installed"], FOUND);

    assert!(stdout.contains("unparsable"), "{stdout}");
    assert!(stdout.contains("could not answer for: broken"), "{stdout}");
    assert!(!stdout.contains("present-tool"), "{stdout}");
}

#[test]
fn not_installed_is_refused_with_all_environments() {
    let temp_dir = setup_default_test_config();

    let (_, stderr) = list(&temp_dir, &["--not-installed", "--all-environments"], USAGE);

    assert!(stderr.contains("cannot be used with"), "{stderr}");
}

// The suggestion is advice, so it goes to stderr, and only the plain listing of
// a package that is not installed gives it.
#[test]
fn a_plain_listing_suggests_the_flag_when_something_is_not_installed() {
    let temp_dir = setup_default_test_config();
    add_checked(&temp_dir, &[("present-tool", Some("true"))]);
    let (_, stderr) = list(&temp_dir, &[], CLEAN);
    assert!(!stderr.contains(SUGGESTED), "{stderr}");

    add_checked(&temp_dir, &[("absent-tool", Some("false"))]);
    let (stdout, stderr) = list(&temp_dir, &[], CLEAN);
    assert!(stderr.contains("1 package is not installed."), "{stderr}");
    assert!(stderr.contains(SUGGESTED), "{stderr}");
    assert!(!stdout.contains(SUGGESTED), "{stdout}");

    let (_, stderr) = list(&temp_dir, &["--all-environments"], CLEAN);
    assert!(!stderr.contains(SUGGESTED), "{stderr}");
}
