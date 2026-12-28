pub mod common;

use common::{
    CLEAN, FAILED, FOUND, SELFIE_ENV, USAGE, add_package, sandboxed_command,
    setup_default_test_config,
};
use predicates::prelude::*;
use selfie::package::PackageBuilder;

#[test]
fn test_package_install() {
    let temp_dir = setup_default_test_config();

    // Create a single package
    let package = PackageBuilder::default()
        .name("test-package")
        .environment(SELFIE_ENV, |b| {
            b.install("touch test-package.installed")
                .check_some("test -e test-package.installed")
        })
        .build();
    add_package(&temp_dir, &package);

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "install", "test-package"]);

    cmd.assert().code(CLEAN).stdout(predicate::str::contains(
        "Package 'test-package' installation completed successfully",
    ));
}

#[test]
fn test_failing_recommend_does_not_fail_parent_install() {
    let temp_dir = setup_default_test_config();

    // Create parent package that recommends a broken package
    let parent = PackageBuilder::default()
        .name("parent-pkg")
        .environment(SELFIE_ENV, |b| {
            b.install("touch parent-pkg.installed")
                .check_some("test -e parent-pkg.installed")
                .recommends(vec!["broken-rec"])
        })
        .build();
    add_package(&temp_dir, &parent);

    // Create a broken recommended package
    let broken = PackageBuilder::default()
        .name("broken-rec")
        .environment(SELFIE_ENV, |b| b.install("exit 1").check_some("exit 1"))
        .build();
    add_package(&temp_dir, &broken);

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "install", "parent-pkg"]);

    // Parent should succeed even though recommend failed. The recommend's
    // install is a waiting step naming it, and its failure a warning, both on
    // stderr.
    cmd.assert()
        .code(CLEAN)
        .stderr(predicate::str::contains(
            "Running the install command for broken-rec",
        ))
        .stderr(predicate::str::contains("broken-rec failed"))
        .stdout(predicate::str::contains("broken-rec failed").not());
}

#[test]
fn test_no_recommends_flag_skips_recommends() {
    let temp_dir = setup_default_test_config();

    let parent = PackageBuilder::default()
        .name("skip-rec-pkg")
        .environment(SELFIE_ENV, |b| {
            b.install("touch skip-rec-pkg.installed")
                .check_some("test -e skip-rec-pkg.installed")
                .recommends(vec!["some-rec"])
        })
        .build();
    add_package(&temp_dir, &parent);

    let rec = PackageBuilder::default()
        .name("some-rec")
        .environment(SELFIE_ENV, |b| {
            b.install("echo 'Installing rec'").check_some("exit 1")
        })
        .build();
    add_package(&temp_dir, &rec);

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "install", "skip-rec-pkg", "--no-recommends"]);

    // Should succeed without any recommend output
    cmd.assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("Installing recommended").not());
}

// The install command runs with the package directory as its working
// directory, and still does when that directory's name holds a quote and a
// space.
#[test]
fn package_install_runs_in_a_package_directory_with_a_quote_and_a_space() {
    let temp_dir = tempfile::tempdir().unwrap();
    let package_dir = temp_dir.path().join("it's a dir");
    std::fs::create_dir_all(&package_dir).unwrap();
    std::fs::write(package_dir.join("here.marker"), "").unwrap();
    std::fs::write(
        package_dir.join("marked.yaml"),
        format!(
            "name: marked\nenvironments:\n  {SELFIE_ENV}:\n    install: \"test -f ./here.marker\"\n"
        ),
    )
    .unwrap();
    let config_dir = temp_dir.path().join(".config").join("selfie");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.yaml"),
        format!(
            "environment: {SELFIE_ENV}\npackage_directory: \"{}\"\n",
            package_dir.display()
        ),
    )
    .unwrap();

    let mut cmd = sandboxed_command(&temp_dir);
    cmd.args(["package", "install", "marked"]);

    cmd.assert().code(CLEAN).stdout(predicate::str::contains(
        "Package 'marked' installation completed successfully",
    ));
}

// Adds a package whose install and check commands are `install` and `check`,
// needing `dependencies`.
fn add_with(
    temp_dir: &tempfile::TempDir,
    name: &str,
    install: &str,
    check: Option<&str>,
    dependencies: &[&str],
) {
    let package = PackageBuilder::default()
        .name(name)
        .environment(SELFIE_ENV, |b| {
            b.install(install)
                .check(check)
                .dependencies(dependencies.to_vec())
        })
        .build();
    add_package(temp_dir, &package);
}

// Runs `selfie package install` with `args`, and returns its stdout and stderr
// once it exits with `code`.
fn install(temp_dir: &tempfile::TempDir, args: &[&str], code: i32) -> (String, String) {
    let mut cmd = sandboxed_command(temp_dir);
    cmd.args(["package", "install"]).args(args);
    let assert = cmd.assert().code(code);
    let output = assert.get_output();
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn install_all_dry_run_lists_what_would_install_and_installs_nothing() {
    let temp_dir = setup_default_test_config();
    add_with(
        &temp_dir,
        "absent",
        "touch absent.ok",
        Some("test -e absent.ok"),
        &["helper"],
    );
    add_with(&temp_dir, "helper", "touch helper.ok", None, &[]);
    add_with(&temp_dir, "present", "true", Some("true"), &[]);

    // A second dry run answers the same, so the first installed nothing.
    for _ in 0..2 {
        let (stdout, _) = install(&temp_dir, &["--all", "--dry-run"], CLEAN);
        assert!(
            stdout.contains("  helper (needed by absent)\n  absent\n"),
            "{stdout}"
        );
        assert!(
            stdout.contains("Would install 1 package in environment"),
            "{stdout}"
        );
        assert!(!stdout.contains("present"), "{stdout}");
    }
}

#[test]
fn install_all_installs_then_finds_nothing_to_install() {
    let temp_dir = setup_default_test_config();
    add_with(
        &temp_dir,
        "absent",
        "touch absent.ok",
        Some("test -e absent.ok"),
        &[],
    );

    let (stdout, _) = install(&temp_dir, &["--all"], CLEAN);
    assert!(stdout.contains("✓ absent installed"), "{stdout}");
    assert!(
        stdout.contains("Installed 1 package in environment"),
        "{stdout}"
    );

    let (stdout, _) = install(&temp_dir, &["--all"], CLEAN);
    assert!(
        stdout.contains("Nothing to install among 1 package"),
        "{stdout}"
    );
}

#[test]
fn install_all_goes_on_past_a_failure_and_exits_one() {
    let temp_dir = setup_default_test_config();
    add_with(&temp_dir, "bad", "false", Some("false"), &[]);
    add_with(&temp_dir, "blocked", "true", Some("false"), &["bad"]);
    add_with(
        &temp_dir,
        "good",
        "touch good.ok",
        Some("test -e good.ok"),
        &[],
    );

    let (stdout, stderr) = install(&temp_dir, &["--all"], FAILED);

    assert!(stderr.contains("bad failed: "), "{stderr}");
    assert!(
        stderr.contains("blocked not tried: needs bad, which failed"),
        "{stderr}"
    );
    assert!(stdout.contains("✓ good installed"), "{stdout}");
    assert!(
        stdout.contains("Installed 1 of 3 packages in environment")
            && stdout.contains("; failed: bad; not tried: blocked"),
        "{stdout}"
    );
}

#[test]
fn install_all_exits_three_over_a_spec_it_cannot_read() {
    let temp_dir = setup_default_test_config();
    add_with(
        &temp_dir,
        "absent",
        "touch absent.ok",
        Some("test -e absent.ok"),
        &[],
    );
    std::fs::write(temp_dir.path().join("packages/torn.yml"), "name: [").unwrap();

    let (stdout, _) = install(&temp_dir, &["--all"], FOUND);

    assert!(stdout.contains("Installed 1 package"), "{stdout}");
    assert!(stdout.contains("could not answer for: torn"), "{stdout}");
}

#[test]
fn install_all_repeats_each_note_after_the_summary() {
    let temp_dir = setup_default_test_config();
    let package = PackageBuilder::default()
        .name("noted")
        .environment(SELFIE_ENV, |b| {
            b.install("touch noted.ok").check_some("test -e noted.ok")
        })
        .post_install_note("Restart the shell")
        .build();
    add_package(&temp_dir, &package);

    let (stdout, _) = install(&temp_dir, &["--all"], CLEAN);

    let (_, after) = stdout.split_once("Installed 1 package").unwrap();
    assert!(after.contains("noted: Restart the shell"), "{stdout}");
}

#[test]
fn install_all_refuses_flags_and_names_that_do_not_go_with_it() {
    let temp_dir = setup_default_test_config();
    add_with(
        &temp_dir,
        "absent",
        "touch absent.ok",
        Some("test -e absent.ok"),
        &[],
    );

    for args in [
        &[][..],
        &["absent", "--all"],
        &["absent", "--dry-run"],
        &["--all", "--no-recommends"],
    ] {
        install(&temp_dir, args, USAGE);
    }
    // A dry run asked for beside a name installs nothing.
    let (stdout, _) = install(&temp_dir, &["--all", "--dry-run"], CLEAN);
    assert!(stdout.contains("Would install 1 package"), "{stdout}");
}
