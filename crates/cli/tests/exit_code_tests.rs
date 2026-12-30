//! The exit code each command reports for a clean run, a finding, and a failure.
//!
//! Every assertion names the exact code. A test asserting only "non-zero" passes
//! for a finding and a failure alike, so it cannot tell the two apart.

pub mod common;

use common::{
    CLEAN, FAILED, FOUND, SELFIE_ENV, USAGE, sandboxed_command, set_one_second_timeout,
    setup_default_test_config, setup_test_config_with_state_directory as sandbox, write_package,
};

fn write_spec(temp: &tempfile::TempDir, name: &str, yaml: &str) {
    let packages = temp.path().join("packages");
    std::fs::create_dir_all(&packages).unwrap();
    std::fs::write(packages.join(format!("{name}.yaml")), yaml).unwrap();
}

// A package deploying `rc` to `target`, with inert commands.
fn write_dotfile_package(temp: &tempfile::TempDir, name: &str, target: &str) {
    let source_dir = temp.path().join("packages").join(name);
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("rc"), "REPO\n").unwrap();
    write_spec(
        temp,
        name,
        &format!(
            "name: {name}\ndotfiles:\n  - source: {name}/rc\n    target: \"{target}\"\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"
        ),
    );
}

// A package whose one dotfile entry carries a key selfie does not know, which
// deploy and drift both refuse.
fn write_refused_package(temp: &tempfile::TempDir) {
    let source_dir = temp.path().join("packages/refused");
    std::fs::create_dir_all(&source_dir).unwrap();
    std::fs::write(source_dir.join("rc"), "REPO\n").unwrap();
    write_spec(
        temp,
        "refused",
        &format!(
            "name: refused\ndotfiles:\n  - source: refused/rc\n    target: \"~/.refusedrc\"\n    audt: \"600\"\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"
        ),
    );
}

fn write_package_with_installed_by(temp: &tempfile::TempDir, name: &str, command: &str) {
    write_spec(
        temp,
        name,
        &format!(
            "name: {name}\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n    installed_by: \"{command}\"\n"
        ),
    );
}

fn run(temp: &tempfile::TempDir, args: &[&str]) -> (Option<i32>, String) {
    let output = sandboxed_command(temp).args(args).output().unwrap();
    (
        output.status.code(),
        format!(
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    )
}

// Deploys `app` to `~/.apprc` and then edits the deployed file.
fn drifted() -> tempfile::TempDir {
    let temp = sandbox();
    write_dotfile_package(&temp, "app", "~/.apprc");
    let (code, output) = run(&temp, &["dotfiles", "deploy", "-y"]);
    assert_eq!(code, Some(CLEAN), "{output}");
    std::fs::write(temp.path().join(".apprc"), "EDITED\n").unwrap();
    temp
}

// ── dotfiles drift ──────────────────────────────────────────────────────────

#[test]
fn drift_exits_clean_when_nothing_drifted() {
    let temp = sandbox();
    write_dotfile_package(&temp, "app", "~/.apprc");
    let (code, output) = run(&temp, &["dotfiles", "deploy", "-y"]);
    assert_eq!(code, Some(CLEAN), "{output}");

    let (code, output) = run(&temp, &["dotfiles", "drift"]);
    assert_eq!(code, Some(CLEAN), "{output}");
}

#[test]
fn drift_exits_three_when_a_target_drifted() {
    let temp = drifted();

    let (code, output) = run(&temp, &["dotfiles", "drift"]);
    assert_eq!(code, Some(FOUND), "{output}");
    assert!(output.contains("1 drifted"), "{output}");
}

// An entry never deployed is a finding, counted apart from drift, with the command
// that deploys it.
#[test]
fn drift_exits_three_when_an_entry_is_only_new() {
    let temp = sandbox();
    write_dotfile_package(&temp, "app", "~/.apprc");

    let (code, output) = run(&temp, &["dotfiles", "drift"]);

    assert_eq!(code, Some(FOUND), "{output}");
    assert!(output.contains("1 new, 0 drifted out of 1"), "{output}");
    assert!(
        output.lines().any(|line| line.starts_with("new ")
            && line.contains("app/rc → ")
            && line.ends_with("/.apprc")),
        "{output}"
    );
    assert!(output.contains("Run 'selfie dotfiles deploy'"), "{output}");
    assert!(!output.contains("not tracked"), "{output}");
}

// A target selfie has no record of may hold content the user wrote, so it is not
// new, and the advice says that deploying asks first.
#[test]
fn drift_does_not_call_an_existing_target_new() {
    let temp = sandbox();
    write_dotfile_package(&temp, "app", "~/.apprc");
    std::fs::write(temp.path().join(".apprc"), "MINE\n").unwrap();

    let (code, output) = run(&temp, &["dotfiles", "drift"]);

    assert_eq!(code, Some(FOUND), "{output}");
    assert!(output.contains("0 new, 1 drifted out of 1"), "{output}");
    assert!(output.contains("not tracked"), "{output}");
    assert!(output.contains(REDEPLOY), "{output}");
}

const REDEPLOY: &str =
    "Run 'selfie dotfiles deploy' to redeploy; it asks before it overwrites a file you changed.";

// Both commands name the way out of drift, in the same words, and neither names it
// while deploy would refuse to run.
#[test]
fn drift_and_sync_status_offer_deploy_for_drift_unless_it_would_refuse() {
    let temp = drifted();
    let git = |args: &[&str]| common::git(temp.path(), args);
    git(&["init", "-q", "-b", "main"]);

    for command in [["dotfiles", "drift"], ["sync", "status"]] {
        let (_, output) = run(&temp, &command);
        assert!(output.contains(REDEPLOY), "{command:?}: {output}");
    }

    std::fs::write(temp.path().join("state/deploy-state.yml"), "not: [valid\n").unwrap();
    let (code, output) = run(&temp, &["dotfiles", "deploy"]);
    assert_eq!(code, Some(FAILED), "control: deploy refuses: {output}");
    for command in [["dotfiles", "drift"], ["sync", "status"]] {
        let (_, output) = run(&temp, &command);
        assert!(output.contains("1 drifted"), "{command:?}: {output}");
        assert!(
            !output.contains("selfie dotfiles deploy"),
            "{command:?}: {output}"
        );
    }
}

const RECORDS: &str =
    "'selfie dotfiles deploy' records the ones that match, without changing those files.";

// A target that already matches is no drift, whoever put it there, so with nothing
// else to report drift is clean. A deploy then records it and leaves the file alone.
#[test]
fn drift_exits_clean_when_a_matching_target_is_only_unrecorded() {
    let temp = sandbox();
    write_dotfile_package(&temp, "app", "~/.apprc");
    let target = temp.path().join(".apprc");
    std::fs::write(&target, "REPO\n").unwrap();
    let written = std::fs::metadata(&target).unwrap().modified().unwrap();

    let (code, output) = run(&temp, &["dotfiles", "drift"]);

    assert_eq!(code, Some(CLEAN), "{output}");
    assert!(
        output.contains("0 new, 0 drifted out of 1, 1 matching but not recorded"),
        "{output}"
    );
    assert!(
        output
            .lines()
            .any(|line| line.starts_with("matches ") && line.ends_with("  not recorded")),
        "{output}"
    );
    assert!(output.contains(RECORDS), "{output}");

    let (code, output) = run(&temp, &["dotfiles", "deploy"]);
    assert_eq!(code, Some(CLEAN), "{output}");
    assert_eq!(
        std::fs::metadata(&target).unwrap().modified().unwrap(),
        written,
        "the file is left alone"
    );
    let (code, output) = run(&temp, &["dotfiles", "drift"]);
    assert_eq!(code, Some(CLEAN), "{output}");
    assert!(!output.contains("not recorded"), "{output}");
}

// Where deploy cannot record a matching target, drift neither calls it settled nor
// says that deploy records it, and `sync status` agrees.
#[test]
fn drift_exits_three_for_a_matching_target_deploy_cannot_record() {
    for absent in [true, false] {
        let temp = setup_default_test_config();
        let shut = temp.path().join("shut");
        let state = if absent {
            shut.join("state")
        } else {
            shut.clone()
        };
        let config = temp.path().join(".config/selfie/config.yaml");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str(&format!("state_directory: {}\n", state.display()));
        std::fs::write(config, text).unwrap();
        write_dotfile_package(&temp, "app", "~/.apprc");
        std::fs::write(temp.path().join(".apprc"), "REPO\n").unwrap();
        common::git(temp.path(), &["init", "-q", "-b", "main"]);
        let locked = test_common::LockedDir::create(&shut, 0o500);
        if !locked.refuses_new_files() {
            eprintln!("SKIP: this user can write into a 0o500 directory");
            return;
        }

        let (code, output) = run(&temp, &["dotfiles", "deploy"]);
        assert_eq!(code, Some(FAILED), "control: deploy stops: {output}");
        let (code, drift) = run(&temp, &["dotfiles", "drift"]);
        assert_eq!(code, Some(FOUND), "absent {absent}: {drift}");
        let (_, status) = run(&temp, &["sync", "status"]);
        for output in [drift, status] {
            assert!(output.contains("1 drifted"), "absent {absent}: {output}");
            assert!(output.contains("not tracked"), "absent {absent}: {output}");
            assert!(
                output.contains("deploy state cannot be written"),
                "absent {absent}: {output}"
            );
            assert!(
                !output.contains("'selfie dotfiles deploy'"),
                "absent {absent}: {output}"
            );
        }
    }
}

// A matching target beside a drifted one changes neither the finding nor its count.
#[test]
fn drift_exits_three_when_a_matching_target_is_beside_a_drifted_one() {
    let temp = drifted();
    write_dotfile_package(&temp, "same", "~/.samerc");
    std::fs::write(temp.path().join(".samerc"), "REPO\n").unwrap();

    let (code, output) = run(&temp, &["dotfiles", "drift"]);

    assert_eq!(code, Some(FOUND), "{output}");
    assert!(
        output.contains("0 new, 1 drifted out of 2, 1 matching but not recorded"),
        "{output}"
    );
    assert!(output.contains(REDEPLOY), "{output}");
    assert!(output.contains(RECORDS), "{output}");
}

#[test]
fn drift_exits_one_when_it_refused_an_entry() {
    let temp = sandbox();
    write_refused_package(&temp);

    let (code, output) = run(&temp, &["dotfiles", "drift"]);
    assert_eq!(code, Some(FAILED), "{output}");
}

// Deploys `app` to `~/.old`, then moves the entry to `~/.new` without deploying
// again, so the record for `~/.old` is one no entry produces.
fn retargeted() -> tempfile::TempDir {
    let temp = sandbox();
    write_dotfile_package(&temp, "app", "~/.old");
    let (code, output) = run(&temp, &["dotfiles", "deploy", "-y"]);
    assert_eq!(code, Some(CLEAN), "{output}");
    write_dotfile_package(&temp, "app", "~/.new");
    temp
}

// A configured dotfiles directory that is missing keeps the orphan check from
// seeing every entry. Drift says so, and a run that could not answer part of
// what it was asked is not clean. It is not a refusal either.
#[test]
fn drift_exits_three_when_it_could_not_check_for_orphans() {
    let temp = retargeted();
    // Deploys the new target. Left undeployed it is drift, which exits as a finding by
    // itself and hides whether the unjudged record is counted at all.
    let (code, output) = run(&temp, &["dotfiles", "deploy", "-y"]);
    assert_eq!(code, Some(CLEAN), "{output}");
    let config = temp.path().join(".config/selfie/config.yaml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str(&format!(
        "dotfiles_directory: {}\n",
        temp.path().join("no-such-dir").display()
    ));
    std::fs::write(config, text).unwrap();

    let (code, output) = run(&temp, &["dotfiles", "drift"]);
    assert!(
        output.contains("Not checking 1 deployed target(s) for orphans"),
        "{output}"
    );
    assert!(output.contains("0 drifted"), "{output}");
    assert!(output.contains("1 not checked for orphans"), "{output}");
    assert_eq!(code, Some(FOUND), "{output}");
}

// Control: with nothing deployable in this environment there is nothing the check
// missed, so it stays clean.
#[test]
fn drift_exits_clean_when_nothing_deploys_here() {
    let temp = sandbox();
    write_dotfile_package(&temp, "app", "~/.apprc");
    let (code, output) = run(&temp, &["dotfiles", "deploy", "-y"]);
    assert_eq!(code, Some(CLEAN), "{output}");
    write_spec(
        &temp,
        "app",
        &format!("name: app\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
    );

    let (code, output) = run(&temp, &["dotfiles", "drift"]);
    assert!(
        output.contains("Not checking 1 deployed target(s) for orphans"),
        "{output}"
    );
    assert_eq!(code, Some(CLEAN), "{output}");
}

// A refusal outranks a finding: the answer has a hole in it, whatever else it
// found.
#[test]
fn drift_exits_one_when_it_refused_an_entry_and_found_drift() {
    let temp = drifted();
    write_refused_package(&temp);

    let (code, output) = run(&temp, &["dotfiles", "drift"]);
    assert_eq!(code, Some(FAILED), "{output}");
    assert!(output.contains("1 drifted"), "{output}");
}

// ── deploy ───────────────────────────────────────────────────────────────────

// The README promises a conflict does not make deploy exit non-zero: deploy is
// asked to deploy, and leaving a target for the user to decide about is part of
// that job.
#[test]
fn deploy_exits_clean_over_a_conflict_it_left_alone() {
    let temp = sandbox();
    write_dotfile_package(&temp, "app", "~/.apprc");
    std::fs::write(temp.path().join(".apprc"), "MINE\n").unwrap();

    let out = common::run_sandboxed(&temp, &["dotfiles", "deploy"]);
    let output = format!("stdout:\n{}\nstderr:\n{}", out.stdout, out.stderr);
    assert_eq!(out.code, Some(CLEAN), "{output}");
    assert!(output.contains("1 conflict(s)"), "{output}");
    // Nobody chose to leave it, so the run says what would settle it, on stderr.
    assert!(
        out.stderr
            .contains("1 conflict was left as it is with no terminal to ask on. Pass --yes"),
        "{output}"
    );
    assert!(!out.stdout.contains("Pass --yes"), "{output}");
    assert_eq!(
        std::fs::read_to_string(temp.path().join(".apprc")).unwrap(),
        "MINE\n",
        "the conflicting target must be left alone"
    );
}

#[test]
fn deploy_exits_one_when_it_refused_an_entry() {
    let temp = sandbox();
    write_refused_package(&temp);

    let (code, output) = run(&temp, &["dotfiles", "deploy", "-y"]);
    assert_eq!(code, Some(FAILED), "{output}");
}

// Make the sandbox's state directory mode 0o500, which a run can read but not
// record in. `None` when this user can write into it anyway, as root can, so the
// caller skips.
fn read_only_state_directory(temp: &tempfile::TempDir) -> Option<test_common::LockedDir> {
    let locked = test_common::LockedDir::create(&temp.path().join("state"), 0o500);
    locked.refuses_new_files().then_some(locked)
}

// A deploy deploy could not record is never made: the run stops before it writes.
#[test]
fn deploy_exits_one_without_deploying_when_the_state_directory_refuses_writes() {
    let temp = sandbox();
    write_dotfile_package(&temp, "app", "~/.apprc");
    let Some(_locked) = read_only_state_directory(&temp) else {
        eprintln!("SKIP: this user can write into a 0o500 directory");
        return;
    };

    let (code, output) = run(&temp, &["dotfiles", "deploy", "-y"]);
    assert_eq!(code, Some(FAILED), "{output}");
    assert!(
        output.contains("deploy state cannot be written"),
        "{output}"
    );
    assert!(!temp.path().join(".apprc").exists(), "{output}");
}

// ── package installed-by ───────────────────────────────────────────────────────────

#[test]
fn installed_by_exits_clean_when_the_only_installer_is_the_package() {
    let temp = sandbox();
    write_package_with_installed_by(&temp, "tool", "echo tool");

    let (code, output) = run(&temp, &["package", "installed-by", "tool"]);
    assert_eq!(code, Some(CLEAN), "{output}");
}

#[test]
fn installed_by_exits_three_on_a_conflict() {
    let temp = sandbox();
    write_package_with_installed_by(&temp, "tool", "echo other-manager");

    let (code, output) = run(&temp, &["package", "installed-by", "tool"]);
    assert_eq!(code, Some(FOUND), "{output}");
}

#[test]
fn installed_by_exits_three_when_nothing_provides_the_package() {
    let temp = sandbox();
    write_package_with_installed_by(&temp, "tool", "true");

    let (code, output) = run(&temp, &["package", "installed-by", "tool"]);
    assert_eq!(code, Some(FOUND), "{output}");
}

#[test]
fn installed_by_exits_one_when_its_command_fails() {
    let temp = sandbox();
    write_package_with_installed_by(&temp, "tool", "false");

    let (code, output) = run(&temp, &["package", "installed-by", "tool"]);
    assert_eq!(code, Some(FAILED), "{output}");
}

#[test]
fn installed_by_all_exits_clean_when_every_package_is_clean() {
    let temp = sandbox();
    write_package_with_installed_by(&temp, "tool", "echo tool");
    // No installed-by command: ordinary across many packages, so it counts for nothing.
    write_spec(
        &temp,
        "quiet",
        &format!("name: quiet\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
    );

    let (code, output) = run(&temp, &["package", "installed-by", "--all"]);
    assert_eq!(code, Some(CLEAN), "{output}");
}

#[test]
fn installed_by_all_exits_three_when_one_package_has_a_conflict() {
    let temp = sandbox();
    write_package_with_installed_by(&temp, "tool", "echo tool");
    write_package_with_installed_by(&temp, "other", "echo other-manager");

    let (code, output) = run(&temp, &["package", "installed-by", "--all"]);
    assert_eq!(code, Some(FOUND), "{output}");
    // The run says what it concluded, not only the per-package lines.
    assert!(output.contains("1 with conflicts"), "{output}");
}

// A spec it could not load is a package it could not check, so the answer has a
// hole in it even though the rest found a conflict.
#[test]
fn installed_by_all_exits_one_over_a_spec_it_could_not_load() {
    let temp = sandbox();
    write_package_with_installed_by(&temp, "other", "echo other-manager");
    write_spec(&temp, "broken", "name: broken\nenvironments: [\n");

    let (code, output) = run(&temp, &["package", "installed-by", "--all"]);
    assert_eq!(code, Some(FAILED), "{output}");
}

// Two files claiming one name are a package it could not check, whether or not
// they deploy a dotfile, and when a misspelled key hides the environments of both.
#[test]
fn installed_by_all_exits_one_over_an_ambiguous_name() {
    for hidden in [false, true] {
        let temp = sandbox();
        write_package_with_installed_by(&temp, "tool", "echo tool");
        let packages = temp.path().join("packages");
        if hidden {
            let spec = std::fs::read_to_string(packages.join("tool.yaml")).unwrap();
            let spec = spec.replace("environments:", "environment:");
            std::fs::write(packages.join("tool.yaml"), spec).unwrap();
        }
        std::fs::copy(packages.join("tool.yaml"), packages.join("tool.yml")).unwrap();

        let (code, output) = run(&temp, &["package", "installed-by", "--all"]);
        assert_eq!(code, Some(FAILED), "{output}");
        assert!(output.contains("1 spec(s) left out"), "{output}");
        assert!(output.contains("Skipping package 'tool'"), "{output}");
    }
}

// Like `package check` with no check command: nothing can answer the question.
#[test]
fn installed_by_exits_one_without_an_installed_by_command() {
    let temp = sandbox();
    write_spec(
        &temp,
        "tool",
        &format!("name: tool\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
    );

    let (code, output) = run(&temp, &["package", "installed-by", "tool"]);
    assert_eq!(code, Some(FAILED), "{output}");
}

// A package with no entry for this environment. The installed-by and check handlers
// render this failure themselves, so it reaches the exit code only because the
// verdict is taken before any handler sees the event.
#[test]
fn installed_by_exits_one_for_a_package_not_declared_here() {
    let temp = sandbox();
    write_spec(
        &temp,
        "elsewhere",
        "name: elsewhere\nenvironments:\n  other-env:\n    install: \"true\"\n    installed_by: \"echo elsewhere\"\n",
    );

    let (code, output) = run(&temp, &["package", "installed-by", "elsewhere"]);
    assert_eq!(code, Some(FAILED), "{output}");
}

// `sources` and `audit` are not keys selfie knows, so a spec carrying one is refused
// like one with any other unknown key. The refusal names the key and lists
// `installed_by`, the key to write instead, and nothing in the spec runs.
#[test]
fn a_spec_with_a_sources_or_audit_key_is_refused_and_told_which_keys_exist() {
    for key in ["sources", "audit"] {
        let temp = sandbox();
        let ran = temp.path().join("ran");
        let touch = format!("touch '{}'", ran.display());
        write_spec(
            &temp,
            "tool",
            &format!(
                "name: tool\nenvironments:\n  {SELFIE_ENV}:\n    install: \"{touch}\"\n    {key}: \"{touch}\"\n"
            ),
        );

        let told = format!(
            "unknown field '{key}'; expected one of: install, check, installed_by, dependencies, \
             recommends, dotfiles"
        );
        for args in [
            &["package", "installed-by", "tool"][..],
            &["package", "installed-by", "--all"],
            &["package", "install", "tool"],
            &["spec", "validate", "tool"],
        ] {
            let (code, output) = run(&temp, args);
            assert_eq!(code, Some(FAILED), "{args:?}: {output}");
            assert!(output.contains(&told), "{args:?}: {output}");
        }
        assert!(!ran.exists(), "a command of the refused spec ran");
    }
}

// `_sources` misspells no key of an environment, so it is an ordinary key there, and
// `_installed_by` cannot be told from the key it resembles, so its spec is refused.
#[test]
fn an_underscore_key_is_refused_only_when_it_resembles_installed_by() {
    let spec = |key: &str| {
        format!(
            "name: tool\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n    installed_by: \"echo tool\"\n    {key}: \"x\"\n"
        )
    };
    let temp = sandbox();
    write_spec(&temp, "tool", &spec("_sources"));
    let (code, output) = run(&temp, &["package", "installed-by", "tool"]);
    assert_eq!(code, Some(CLEAN), "{output}");

    write_spec(&temp, "tool", &spec("_installed_by"));
    let (code, output) = run(&temp, &["package", "installed-by", "tool"]);
    assert_eq!(code, Some(FAILED), "{output}");
    assert!(
        output.contains("'_installed_by' cannot be told apart from a misspelling"),
        "{output}"
    );
}

// The subcommand has one name. `sources` and `audit` are usage errors, not aliases.
#[test]
fn package_sources_and_package_audit_are_not_commands() {
    let temp = sandbox();
    write_package_with_installed_by(&temp, "tool", "echo tool");

    for name in ["sources", "audit"] {
        let (code, output) = run(&temp, &["package", name, "tool"]);
        assert_eq!(code, Some(USAGE), "{output}");
        assert!(
            output.contains(&format!("unrecognized subcommand '{name}'")),
            "{output}"
        );
    }
}

// ── package install ─────────────────────────────────────────────────────────

// A blank install runs nothing, so it is refused as no install command rather
// than reported as installed.
#[test]
fn install_exits_one_for_a_blank_install_command() {
    let temp = sandbox();
    write_spec(
        &temp,
        "tool",
        &format!("name: tool\nenvironments:\n  {SELFIE_ENV}:\n    install: \"\"\n"),
    );

    let (code, output) = run(&temp, &["package", "install", "tool"]);
    assert_eq!(code, Some(FAILED), "{output}");
    assert!(output.contains("No install command defined"), "{output}");
    assert!(!output.contains("completed successfully"), "{output}");
}

// A fresh spec from `spec create` holds `# TODO` placeholders, which run nothing,
// so installing it is refused rather than reported as already installed.
#[test]
fn install_exits_one_for_a_fresh_spec_create_template() {
    let temp = sandbox();
    let (code, output) = run(&temp, &["spec", "create", "tool"]);
    assert_eq!(code, Some(CLEAN), "{output}");

    let (code, output) = run(&temp, &["package", "install", "tool"]);
    assert_eq!(code, Some(FAILED), "{output}");
    assert!(
        output.contains("No install command defined for 'tool'"),
        "{output}"
    );
    assert!(!output.contains("already installed"), "{output}");
}

// The refusal names the dependency it is about and the package that requires
// it, not the package named on the command line.
#[test]
fn install_names_the_dependency_that_cannot_be_installed() {
    let temp = sandbox();
    write_spec(
        &temp,
        "app",
        &format!(
            "name: app\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n    dependencies: [dep]\n"
        ),
    );
    write_spec(
        &temp,
        "dep",
        &format!("name: dep\nenvironments:\n  {SELFIE_ENV}:\n    install: \"# TODO\"\n"),
    );

    let (code, output) = run(&temp, &["package", "install", "app"]);
    assert_eq!(code, Some(FAILED), "{output}");
    assert!(
        output.contains("No install command defined for 'dep'"),
        "{output}"
    );
    assert!(output.contains("'app' requires it"), "{output}");
    assert!(!output.contains("defined for 'app'"), "{output}");
}

// ── package check ───────────────────────────────────────────────────────────

fn write_checked_package(temp: &tempfile::TempDir, check: &str) {
    write_package(temp, "tool", "true", Some(check), &[]);
}

#[test]
fn check_exits_clean_when_installed() {
    let temp = sandbox();
    write_checked_package(&temp, "true");

    let (code, output) = run(&temp, &["package", "check", "tool"]);
    assert_eq!(code, Some(CLEAN), "{output}");
}

#[test]
fn check_exits_three_when_not_installed() {
    let temp = sandbox();
    write_checked_package(&temp, "false");

    let (code, output) = run(&temp, &["package", "check", "tool"]);
    assert_eq!(code, Some(FOUND), "{output}");
}

// A check that exits 127, as `tool --version` does when tool is missing, has
// answered: not installed.
#[test]
fn check_exits_three_when_its_command_is_missing() {
    let temp = sandbox();
    write_checked_package(&temp, "exit 127");

    let (code, output) = run(&temp, &["package", "check", "tool"]);
    assert_eq!(code, Some(FOUND), "{output}");
}

// A check killed by a signal exited non-zero like any other: not installed. The
// shell kills itself, so nothing outside the check is touched.
#[test]
fn check_exits_three_when_its_command_is_killed() {
    let temp = sandbox();
    write_checked_package(&temp, "kill -TERM $$");

    let (code, output) = run(&temp, &["package", "check", "tool"]);
    assert_eq!(code, Some(FOUND), "{output}");
}

#[test]
fn check_exits_one_without_a_check_command() {
    let temp = sandbox();
    write_spec(
        &temp,
        "tool",
        &format!("name: tool\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
    );

    let (code, output) = run(&temp, &["package", "check", "tool"]);
    assert_eq!(code, Some(FAILED), "{output}");
}

#[test]
fn check_exits_one_for_a_package_not_declared_here() {
    let temp = sandbox();
    write_spec(
        &temp,
        "elsewhere",
        "name: elsewhere\nenvironments:\n  other-env:\n    install: \"true\"\n    check: \"true\"\n",
    );

    let (code, output) = run(&temp, &["package", "check", "elsewhere"]);
    assert_eq!(code, Some(FAILED), "{output}");
}

// ── spec validate ───────────────────────────────────────────────────────────

#[test]
fn spec_validate_exits_clean_for_a_valid_spec() {
    let temp = sandbox();
    write_spec(
        &temp,
        "tool",
        &format!("name: tool\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
    );

    let (code, output) = run(&temp, &["spec", "validate", "tool"]);
    assert_eq!(code, Some(CLEAN), "{output}");
}

// A homepage that is not http draws a warning: the spec is usable, and the
// warning is the finding.
#[test]
fn spec_validate_exits_three_on_a_warning() {
    let temp = sandbox();
    write_spec(
        &temp,
        "tool",
        &format!(
            "name: tool\nhomepage: \"ftp://example.com\"\nenvironments:\n  {SELFIE_ENV}:\n    \
             install: \"true\"\n"
        ),
    );

    let (code, output) = run(&temp, &["spec", "validate", "tool"]);
    assert_eq!(code, Some(FOUND), "{output}");

    let (code, output) = run(&temp, &["spec", "validate", "--all"]);
    assert_eq!(code, Some(FOUND), "{output}");
}

// Commands run through the user's own shell, so one that does not parse as POSIX
// sh is a warning, which is a finding, never an error: fish's `\'` inside
// single quotes, and a trailing backslash.
#[test]
fn spec_validate_exits_three_for_a_command_that_is_not_posix_sh() {
    for install in [r#"echo 'it\'s fish'"#, r"echo foo \"] {
        let temp = sandbox();
        write_spec(
            &temp,
            "tool",
            &format!(
                "name: tool\nenvironments:\n  {SELFIE_ENV}:\n    install: '{}'\n",
                install.replace('\'', "''")
            ),
        );

        let (code, output) = run(&temp, &["spec", "validate", "tool"]);
        assert_eq!(code, Some(FOUND), "{install}: {output}");
        // The reassurance is part of the message, so the table, which shows no
        // suggestions, carries it too.
        assert!(
            output.contains("does not parse as POSIX sh"),
            "{install}: {output}"
        );
        assert!(
            output.contains("This is fine if your shell accepts it"),
            "{install}: {output}"
        );
    }
}

// An unparsable dotfiles/ spec that a packages/ spec of the same name shadows is
// reported as a warning, and a run that reports one is not clean.
#[test]
fn spec_validate_all_exits_three_over_a_shadowed_unparsable_spec() {
    let temp = sandbox();
    let dotfiles = temp.path().join("dotfiles");
    std::fs::create_dir_all(&dotfiles).unwrap();
    let config = temp.path().join(".config/selfie/config.yaml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str(&format!("dotfiles_directory: {}\n", dotfiles.display()));
    std::fs::write(config, text).unwrap();
    write_spec(
        &temp,
        "tool",
        &format!("name: tool\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
    );
    std::fs::write(dotfiles.join("tool.yaml"), "name: tool\nenvironments: [\n").unwrap();

    let (code, output) = run(&temp, &["spec", "validate", "--all"]);
    assert_eq!(code, Some(FOUND), "{output}");
    // The one validated spec is clean, and the summary does not count it as a
    // spec with warnings.
    assert!(
        output.contains("1 package(s) validated successfully"),
        "{output}"
    );
    assert!(output.contains("other warning(s)"), "{output}");
}

// A command-sourced dotfile draws a notice that deploy will run commands. Every
// such spec carries one, so it must not count as a warning.
#[test]
fn spec_validate_exits_clean_over_a_notice_alone() {
    let temp = sandbox();
    write_spec(
        &temp,
        "tool",
        &format!(
            "name: tool\ndotfiles:\n  - command: \"echo value\"\n    target: \"~/.toolrc\"\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"
        ),
    );

    let (code, output) = run(&temp, &["spec", "validate", "tool"]);
    assert_eq!(code, Some(CLEAN), "{output}");
    assert!(
        output.contains("'selfie dotfiles deploy' executes 1 command(s)"),
        "the notice must still be shown: {output}"
    );
}

// An invalid homepage is an error found by validation itself, on a spec that
// parses.
#[test]
fn spec_validate_exits_one_on_an_error() {
    let temp = sandbox();
    write_spec(
        &temp,
        "tool",
        &format!(
            "name: tool\nhomepage: \"not a url\"\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"
        ),
    );

    let (code, output) = run(&temp, &["spec", "validate", "tool"]);
    assert_eq!(code, Some(FAILED), "{output}");
    assert!(output.contains("Invalid URL"), "{output}");
}

// A spec missing its install command does not parse, which is a failure before
// validation runs.
#[test]
fn spec_validate_exits_one_on_a_spec_that_does_not_parse() {
    let temp = sandbox();
    write_spec(
        &temp,
        "tool",
        &format!("name: tool\nenvironments:\n  {SELFIE_ENV}:\n    check: \"true\"\n"),
    );

    let (code, output) = run(&temp, &["spec", "validate", "tool"]);
    assert_eq!(code, Some(FAILED), "{output}");
}

// ── config validate ─────────────────────────────────────────────────────────

// The default config names no state directory, so no "not there yet" warning
// can make the clean case a finding.
#[test]
fn config_validate_exits_clean_for_a_clean_file() {
    let temp = setup_default_test_config();

    let (code, output) = run(&temp, &["config", "validate"]);
    assert_eq!(code, Some(CLEAN), "{output}");
    assert!(output.contains("Configuration is valid."), "{output}");
}

// A run that writes anything stops over this state directory, and one that
// writes nothing does not, so the configuration is usable, with a warning.
#[test]
fn config_validate_exits_three_when_the_state_directory_refuses_writes() {
    let temp = sandbox();
    let Some(_locked) = read_only_state_directory(&temp) else {
        eprintln!("SKIP: this user can write into a 0o500 directory");
        return;
    };

    let (code, output) = run(&temp, &["config", "validate"]);
    assert_eq!(code, Some(FOUND), "{output}");
    assert!(
        output.contains("deploy state cannot be written"),
        "{output}"
    );
}

// An unknown top-level key is a warning: the file is usable, and says so.
#[test]
fn config_validate_exits_three_on_a_warning() {
    let temp = setup_default_test_config();
    let config = temp.path().join(".config/selfie/config.yaml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str("configs_directory: /tmp\n");
    std::fs::write(config, text).unwrap();

    let (code, output) = run(&temp, &["config", "validate"]);
    assert_eq!(code, Some(FOUND), "{output}");
    assert!(
        output.contains("Configuration is usable, with warnings."),
        "{output}"
    );
    assert!(!output.contains("Configuration is valid."), "{output}");
}

// ── spec create ─────────────────────────────────────────────────────────────

#[test]
fn spec_create_exits_clean_when_it_writes_the_spec() {
    let temp = sandbox();

    let (code, output) = run(&temp, &["spec", "create", "tool"]);
    assert_eq!(code, Some(CLEAN), "{output}");
    assert!(temp.path().join("packages/tool.yml").exists(), "{output}");
}

// Without a terminal the "already exists" menu cannot be asked: a usage error,
// naming what to run instead. It wrote nothing, which a script must not read as
// success.
#[test]
fn spec_create_exits_two_when_it_cannot_ask_about_a_taken_name() {
    let temp = sandbox();
    write_spec(
        &temp,
        "tool",
        &format!("name: tool\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
    );

    let (code, output) = run(&temp, &["spec", "create", "tool"]);
    assert_eq!(code, Some(USAGE), "{output}");
    assert!(output.contains("'tool' is already a package"), "{output}");
    assert!(output.contains("selfie spec edit tool"), "{output}");
}

fn stdout_of(temp: &tempfile::TempDir, args: &[&str]) -> (Option<i32>, String) {
    let output = sandboxed_command(temp).args(args).output().unwrap();
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

// A listing that could not answer for a package has a gap in its answer, and
// its summary on stdout names the package and why.
#[test]
fn list_exits_three_when_a_check_timed_out() {
    let temp = setup_default_test_config();
    set_one_second_timeout(&temp);
    write_package(&temp, "slow", "true", Some("exec sleep 30"), &[]);
    write_package(&temp, "fast", "true", Some("true"), &[]);

    let (code, stdout) = stdout_of(&temp, &["package", "list"]);
    assert_eq!(code, Some(FOUND), "{stdout}");
    // A loaded machine can run `true` past the one-second limit too, which puts `fast`
    // ahead of `slow` in the summary.
    let summary = stdout
        .lines()
        .find(|line| line.contains("could not answer for: "))
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(summary.contains("slow (timed out)"), "{stdout}");
}

// A spec that does not parse is a row the listing could not answer for.
#[test]
fn list_exits_three_for_a_broken_spec() {
    let temp = setup_default_test_config();
    write_package(&temp, "fine", "true", Some("true"), &[]);
    write_spec(&temp, "broken", "name: [unterminated\n");

    let (code, stdout) = stdout_of(&temp, &["package", "list"]);
    assert_eq!(code, Some(FOUND), "{stdout}");
    assert!(
        stdout.contains("could not answer for: broken ("),
        "{stdout}"
    );
}

// Installed, not installed and no check command are all answers.
#[test]
fn list_exits_clean_when_every_check_answered() {
    let temp = setup_default_test_config();
    write_package(&temp, "present", "true", Some("true"), &[]);
    write_package(&temp, "absent", "true", Some("false"), &[]);
    write_package(&temp, "unchecked", "true", None, &[]);

    let (code, stdout) = stdout_of(&temp, &["package", "list"]);
    assert_eq!(code, Some(CLEAN), "{stdout}");
}

// A status that could not answer for a dependency says which on stdout, in
// one line beside the table.
#[test]
fn status_exits_three_for_a_missing_dependency_and_names_it() {
    let temp = setup_default_test_config();
    write_package(&temp, "app", "true", Some("true"), &["missing"]);

    let (code, stdout) = stdout_of(&temp, &["package", "status", "app"]);
    assert_eq!(code, Some(FOUND), "{stdout}");
    let naming = stdout
        .lines()
        .filter(|line| line.contains("could not answer for: missing ("))
        .count();
    assert_eq!(naming, 1, "{stdout}");
}

// A package named on the command line that selfie cannot look up fails the
// run: the request itself failed.
#[test]
fn status_exits_one_for_a_missing_package() {
    let temp = setup_default_test_config();

    let (code, stdout) = stdout_of(&temp, &["package", "status", "nosuch"]);
    assert_eq!(code, Some(FAILED), "{stdout}");
}

// A named package selfie refuses fails the run, as it does in every command.
#[test]
fn status_exits_one_for_a_refused_package() {
    let temp = setup_default_test_config();
    write_spec(&temp, "noenv", "name: noenv\n");

    let (code, stdout) = stdout_of(&temp, &["package", "status", "noenv"]);
    assert_eq!(code, Some(FAILED), "{stdout}");
}

// An install command that succeeded did not install the package when its check
// still says it is not installed.
#[test]
fn install_exits_one_when_its_check_still_says_not_installed() {
    let temp = setup_default_test_config();
    write_package(&temp, "tool", "true", Some("false"), &[]);

    let output = sandboxed_command(&temp)
        .args(["package", "install", "tool"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(FAILED), "{stderr}");
    assert!(
        stderr.contains("its check command `false` still says it is not installed"),
        "{stderr}"
    );
}

// Control: an install its check confirms is clean. The check fails before the
// install, which creates the marker it then finds.
#[test]
fn install_exits_clean_when_its_check_confirms_it() {
    let temp = setup_default_test_config();
    write_package(
        &temp,
        "tool",
        "touch installed",
        Some("test -e installed"),
        &[],
    );

    let (code, stdout) = stdout_of(&temp, &["package", "install", "tool"]);
    assert_eq!(code, Some(CLEAN), "{stdout}");
}

// An install whose check gave no answer afterwards may have worked, but
// nothing confirmed it: a finding, named on stdout. The check fails fast before
// the install, which creates the marker, and times out after it.
#[test]
fn install_exits_three_when_its_check_times_out() {
    let temp = setup_default_test_config();
    set_one_second_timeout(&temp);
    write_package(
        &temp,
        "tool",
        "touch started",
        Some("test -e started && exec sleep 30"),
        &[],
    );

    let (code, stdout) = stdout_of(&temp, &["package", "install", "tool"]);
    assert_eq!(code, Some(FOUND), "{stdout}");
    assert!(
        stdout.contains("; could not answer for: tool ("),
        "{stdout}"
    );
}
