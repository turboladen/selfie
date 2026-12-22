pub mod common;

use std::fs;

use common::{
    CLEAN, FAILED, SELFIE_ENV, git, sandboxed_command, setup_default_test_config,
    setup_test_config_with_state_directory,
};

fn sandbox_with_one_unparsable_spec_in_a_git_repo() -> tempfile::TempDir {
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");
    fs::write(packages_dir.join("broken.yml"), "environments: {oops\n").unwrap();

    git(temp_dir.path(), &["init", "-q", "-b", "main"]);
    git(temp_dir.path(), &["config", "user.email", "t@t.example"]);
    git(temp_dir.path(), &["config", "user.name", "t"]);
    git(temp_dir.path(), &["config", "commit.gpgsign", "false"]);
    git(temp_dir.path(), &["add", "-A"]);
    git(temp_dir.path(), &["commit", "-q", "-m", "init"]);

    temp_dir
}

// Reproduces the defect Copilot found on this branch: `sync status` printed
// "No dotfile drift" directly under the warning naming a spec it could not
// load. The unit tests on `no_drift_line` cover the renderer's gate in
// isolation; this drives the real binary so a wrong gate cannot pass by
// itself.
#[test]
fn sync_status_does_not_report_success_over_a_spec_it_could_not_load() {
    let temp_dir = sandbox_with_one_unparsable_spec_in_a_git_repo();

    let output = sandboxed_command(&temp_dir)
        .args(["sync", "status"])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    assert!(
        text.contains("broken.yml"),
        "must name the spec it could not load: {text}"
    );
    assert!(
        !text.contains("No dotfile drift"),
        "must not claim a clean repository over an unloaded spec: {text}"
    );
    // The spec is one refusal, and the summary says what it covers.
    assert!(
        text.contains("1 refusal(s) left dotfiles unchecked")
            && text.contains("No drift among what could be checked"),
        "must render the refusal and the bounded line: {text}"
    );
    // The repository is still reported, and the refusal fails the run.
    assert!(text.contains("Repository: "), "{text}");
    assert_eq!(output.status.code(), Some(FAILED), "output was: {text}");
}

// A sandbox whose deploy state file cannot be parsed, and no drift to report
// otherwise. `bat` declares no dotfiles at all, so drift's only finding is
// the deploy-state warning -- a relayed warning `handle_check_drift` raises
// with no refusal and no unloaded spec attached to it, unlike the other two
// scenarios in this file.
fn sandbox_with_an_unparsable_deploy_state_in_a_git_repo() -> tempfile::TempDir {
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");
    let state_dir = temp_dir.path().join("state");
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(
        packages_dir.join("bat.yml"),
        format!("name: bat\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
    )
    .unwrap();
    fs::write(state_dir.join("deploy-state.yml"), "not: [valid\n").unwrap();
    fs::write(
        temp_dir
            .path()
            .join(".config")
            .join("selfie")
            .join("config.yaml"),
        format!(
            "environment: {SELFIE_ENV}\npackage_directory: {}\nstate_directory: {}\n",
            packages_dir.display(),
            state_dir.display(),
        ),
    )
    .unwrap();

    git(temp_dir.path(), &["init", "-q", "-b", "main"]);
    git(temp_dir.path(), &["config", "user.email", "t@t.example"]);
    git(temp_dir.path(), &["config", "user.name", "t"]);
    git(temp_dir.path(), &["config", "commit.gpgsign", "false"]);
    git(temp_dir.path(), &["add", "-A"]);
    git(temp_dir.path(), &["commit", "-q", "-m", "init"]);

    temp_dir
}

// A relayed warning has to move the gate regardless of what it is about. An
// unparsable deploy state raises no refusal and no unloaded spec, so only
// the new warning count can catch it.
#[test]
fn sync_status_does_not_report_success_over_an_unparsable_deploy_state() {
    let temp_dir = sandbox_with_an_unparsable_deploy_state_in_a_git_repo();

    let output = sandboxed_command(&temp_dir)
        .args(["sync", "status"])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    assert!(
        text.contains("Cannot parse deploy state"),
        "must name the corrupted deploy state: {text}"
    );
    assert!(
        !text.contains("No dotfile drift"),
        "must not claim a clean repository over a warning it could not act on: {text}"
    );
    // Drift itself is clean over this warning, so status is too.
    assert_eq!(output.status.code(), Some(CLEAN), "output was: {text}");
}

// A sandbox whose `dotfiles_directory` is configured but not there, with no
// drift to report otherwise. `bat` declares no dotfiles at all, so drift's
// only finding is the directory warning, which reaches this check only
// because the dotfiles repository is now attached whether or not its
// directory exists.
fn sandbox_with_a_missing_dotfiles_directory_in_a_git_repo(leaf: &str) -> tempfile::TempDir {
    let temp_dir = setup_default_test_config();
    let packages_dir = temp_dir.path().join("packages");
    fs::write(
        packages_dir.join("bat.yml"),
        format!("name: bat\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
    )
    .unwrap();
    fs::write(
        temp_dir
            .path()
            .join(".config")
            .join("selfie")
            .join("config.yaml"),
        format!(
            "environment: {SELFIE_ENV}\npackage_directory: {}\ndotfiles_directory: {}\n",
            packages_dir.display(),
            temp_dir.path().join(leaf).display(),
        ),
    )
    .unwrap();

    git(temp_dir.path(), &["init", "-q", "-b", "main"]);
    git(temp_dir.path(), &["config", "user.email", "t@t.example"]);
    git(temp_dir.path(), &["config", "user.name", "t"]);
    git(temp_dir.path(), &["config", "commit.gpgsign", "false"]);
    git(temp_dir.path(), &["add", "-A"]);
    git(temp_dir.path(), &["commit", "-q", "-m", "init"]);

    temp_dir
}

// Reproduces the headline defect Copilot found on this branch: a warning
// about a missing configured dotfiles directory raises no count, so `sync
// status` still printed "No dotfile drift" directly under it.
#[test]
fn sync_status_does_not_report_success_over_a_missing_dotfiles_directory() {
    let temp_dir = sandbox_with_a_missing_dotfiles_directory_in_a_git_repo("missing-dots");

    let output = sandboxed_command(&temp_dir)
        .args(["sync", "status"])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    assert!(
        text.contains("missing-dots"),
        "must name the configured dotfiles directory: {text}"
    );
    assert!(
        !text.contains("No dotfile drift"),
        "must not claim a clean repository over a warning it could not act on: {text}"
    );
    // Drift itself is clean over this warning, so status is too.
    assert_eq!(output.status.code(), Some(CLEAN), "output was: {text}");
}

// The relayed warning names the directory as a path, as drift itself does:
// U+200B in it shows escaped in the sentence, and the `mkdir -p` it offers
// has the note that spells the command out.
#[test]
fn sync_status_names_a_missing_dotfiles_directory_as_a_path() {
    let temp_dir = sandbox_with_a_missing_dotfiles_directory_in_a_git_repo("missing-d\u{200B}ots");

    let output = sandboxed_command(&temp_dir)
        .args(["--no-color", "sync", "status"])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    assert!(
        text.contains(r"missing-d\u{200b}ots does not exist"),
        "must name the directory escaped: {text}"
    );
    assert!(
        text.lines()
            .any(|line| line.contains("Escaped: mkdir -p -- ")
                && line.contains(r"missing-d\u{200b}ots")),
        "must spell the command out under it: {text}"
    );
}

// A sandbox whose one dotfile is deployed and matches, in a committed
// repository.
fn deployed_in_a_git_repo() -> tempfile::TempDir {
    let temp_dir = setup_test_config_with_state_directory();
    let packages = temp_dir.path().join("packages");
    fs::create_dir_all(packages.join("app")).unwrap();
    fs::write(packages.join("app/rc"), "REPO\n").unwrap();
    fs::write(
        packages.join("app.yml"),
        format!(
            "name: app\ndotfiles:\n  - source: app/rc\n    target: ~/.apprc\n\
             environments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"
        ),
    )
    .unwrap();
    // Not tracked, so that a packages directory git cannot list leaves
    // `git status` working.
    fs::write(temp_dir.path().join(".gitignore"), "*\n").unwrap();
    git(temp_dir.path(), &["init", "-q", "-b", "main"]);
    let applied = sandboxed_command(&temp_dir)
        .args(["apply", "-y"])
        .output()
        .unwrap();
    assert_eq!(applied.status.code(), Some(CLEAN), "{applied:?}");
    temp_dir
}

// Drift is reported and leaves the run clean. Without it the line is another,
// so the drift was seen.
#[test]
fn sync_status_exits_clean_over_drift() {
    let temp_dir = deployed_in_a_git_repo();
    for (content, line) in [
        ("REPO\n", "No dotfile drift"),
        ("EDITED\n", "1 drifted out of 1"),
    ] {
        fs::write(temp_dir.path().join(".apprc"), content).unwrap();

        let output = sandboxed_command(&temp_dir)
            .args(["sync", "status"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);

        assert!(stdout.contains(line), "{output:?}");
        assert_eq!(output.status.code(), Some(CLEAN), "{output:?}");
    }
}

// A drift check that cannot list the packages gives no answer, which fails the
// run after the repository is reported.
#[test]
fn sync_status_exits_one_when_the_drift_check_cannot_run() {
    let temp_dir = deployed_in_a_git_repo();
    let packages = temp_dir.path().join("packages");
    let locked = test_common::LockedDir::create(&packages, 0o111);
    // Root lists it whatever its mode.
    if !locked.holds() {
        return;
    }

    let output = sandboxed_command(&temp_dir)
        .args(["sync", "status"])
        .output()
        .unwrap();

    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Repository: "),
        "{output:?}"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Drift check failed: "),
        "{output:?}"
    );
    assert_eq!(output.status.code(), Some(FAILED), "{output:?}");
}
