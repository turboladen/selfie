// A command that needs to ask and has no terminal to ask on ends as a usage
// error, names what to run instead, and changes nothing.
//
// The test process gives `selfie` no terminal on stderr, which is what the
// prompt door checks, so every run here is the no-terminal case.

pub mod common;

use std::fs;

use common::{
    SELFIE_ENV, USAGE, package_repo_with_remote, run_sandboxed, setup_default_test_config,
};

fn write_spec(temp: &tempfile::TempDir, name: &str) -> std::path::PathBuf {
    let path = temp.path().join("packages").join(format!("{name}.yml"));
    fs::write(
        &path,
        format!("name: {name}\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
    )
    .unwrap();
    path
}

fn package_files(temp: &tempfile::TempDir) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(temp.path().join("packages"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

// Refused before the name check or any prompt text, so the run says only why.
#[test]
fn spec_create_interactive_without_a_terminal_is_a_usage_error() {
    let temp = setup_default_test_config();

    let out = run_sandboxed(&temp, &["spec", "create", "fresh", "--interactive"]);

    assert_eq!(out.code, Some(USAGE), "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr
            .contains("spec create --interactive needs a terminal"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("Leave off --interactive"),
        "{}",
        out.stderr
    );
    assert_eq!(out.stdout, "");
    assert!(
        package_files(&temp).is_empty(),
        "{:?}",
        package_files(&temp)
    );
}

#[test]
fn spec_edit_of_a_new_name_without_a_terminal_is_a_usage_error() {
    let temp = setup_default_test_config();

    let out = common::sandboxed_std_command(&temp)
        .env("EDITOR", "true")
        .args(["spec", "edit", "fresh"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(out.status.code(), Some(USAGE), "{stderr}");
    assert!(stderr.contains("needs a terminal"), "{stderr}");
    assert!(stderr.contains("selfie spec create fresh"), "{stderr}");
    assert!(
        package_files(&temp).is_empty(),
        "{:?}",
        package_files(&temp)
    );
}

#[test]
fn spec_remove_without_a_terminal_is_a_usage_error_and_keeps_the_file() {
    let temp = setup_default_test_config();
    let path = write_spec(&temp, "tool");

    let out = run_sandboxed(&temp, &["spec", "remove", "tool"]);

    assert_eq!(out.code, Some(USAGE), "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("Pass --yes"), "{}", out.stderr);
    assert!(path.exists(), "the spec must not be removed unasked");
}

fn head_of_packages(temp: &tempfile::TempDir) -> Vec<u8> {
    head_of(temp, "packages")
}

fn head_of(temp: &tempfile::TempDir, repository: &str) -> Vec<u8> {
    common::isolated_git()
        .arg("-C")
        .arg(temp.path().join(repository))
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap()
        .stdout
}

// A blank --message is a bad command line, as --message without --batch is, and
// is refused before anything is committed.
#[test]
fn sync_push_with_a_blank_message_is_a_usage_error_and_commits_nothing() {
    let temp = setup_default_test_config();
    write_spec(&temp, "bat");
    package_repo_with_remote(&temp);
    write_spec(&temp, "fd");
    let before = head_of_packages(&temp);
    let push = |message| {
        run_sandboxed(
            &temp,
            &["sync", "push", "--batch", "--yes", "--message", message],
        )
    };

    for blank in ["", " \t"] {
        let out = push(blank);

        assert_eq!(out.code, Some(USAGE), "{}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("commit message given is blank"),
            "{}",
            out.stderr
        );
        assert_eq!(out.stdout, "");
        assert_eq!(head_of_packages(&temp), before, "nothing may be committed");
    }

    // The control: the same push with a message commits.
    let out = push("add fd");
    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
    assert_ne!(head_of_packages(&temp), before);
}

// With nothing to commit, no commit can take --message. Pushing the commits
// already made would drop it, so the push is refused and says how many wait.
// With none waiting there is nothing to push, and a scheduled push stays clean.
#[test]
fn sync_push_with_a_message_and_nothing_to_commit_pushes_nothing() {
    let temp = setup_default_test_config();
    write_spec(&temp, "bat");
    package_repo_with_remote(&temp);
    let push = |extra: &[&str]| {
        run_sandboxed(
            &temp,
            &[&["sync", "push", "--batch", "--yes"], extra].concat(),
        )
    };

    let out = push(&["--message", "mine"]);
    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("Nothing to push"), "{}", out.stdout);
    assert_eq!(out.stderr, "");

    let committed = common::isolated_git()
        .arg("-C")
        .arg(temp.path().join("packages"))
        .args(["commit", "-q", "--allow-empty", "-m", "earlier"])
        .status()
        .unwrap();
    assert!(committed.success());
    let before = head_of(&temp, "remote.git");

    let out = push(&["--message", "mine"]);
    assert_eq!(out.code, Some(1), "{}{}", out.stdout, out.stderr);
    for said in ["1 commit is already made and waiting", "--push-waiting"] {
        assert!(out.stderr.contains(said), "{said}: {}", out.stderr);
    }
    assert_eq!(out.stdout, "");
    assert_eq!(
        head_of(&temp, "remote.git"),
        before,
        "nothing may be pushed"
    );

    // Without the message, the waiting commit is pushed.
    let out = push(&[]);
    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
    assert_eq!(head_of(&temp, "remote.git"), head_of_packages(&temp));
}

// The scheduled job's flags: --push-waiting pushes the commits an earlier push
// left and warns that the message was not used. Every other push it makes is the
// one it makes without the flag.
#[test]
fn sync_push_waiting_pushes_the_commits_a_message_cannot_go_on() {
    let temp = setup_default_test_config();
    write_spec(&temp, "bat");
    package_repo_with_remote(&temp);
    let unused = "The commit message given was not used";
    let nightly = |message: &str| {
        run_sandboxed(
            &temp,
            &[
                "sync",
                "push",
                "--batch",
                "--yes",
                "--push-waiting",
                "--message",
                message,
            ],
        )
    };

    let out = nightly("nightly");
    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("Nothing to push"), "{}", out.stdout);
    assert_eq!(
        out.stderr, "",
        "nothing waits, so nothing is worth a warning"
    );

    let committed = common::isolated_git()
        .arg("-C")
        .arg(temp.path().join("packages"))
        .args(["commit", "-q", "--allow-empty", "-m", "earlier"])
        .status()
        .unwrap();
    assert!(committed.success());
    let before = head_of(&temp, "remote.git");

    let out = nightly(" ");
    assert_eq!(out.code, Some(USAGE), "{}{}", out.stdout, out.stderr);
    assert_eq!(head_of(&temp, "remote.git"), before);

    let out = nightly("nightly");
    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
    assert_eq!(out.stderr.matches(unused).count(), 1, "{}", out.stderr);
    assert!(out.stdout.contains("1 existing commit"), "{}", out.stdout);
    assert_ne!(head_of(&temp, "remote.git"), before);
    assert_eq!(head_of(&temp, "remote.git"), head_of_packages(&temp));

    // With something to commit the message is used, so nothing warns.
    write_spec(&temp, "fd");
    let out = nightly("nightly");
    assert_eq!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
    assert!(!out.stderr.contains(unused), "{}", out.stderr);
    assert!(out.stdout.contains("nightly"), "{}", out.stdout);
    assert_eq!(head_of(&temp, "remote.git"), head_of_packages(&temp));
}

// The commit-message prompt is the only one sync push has; --yes skips it.
#[test]
fn sync_push_without_a_terminal_is_a_usage_error_and_commits_nothing() {
    let temp = setup_default_test_config();
    write_spec(&temp, "bat");
    package_repo_with_remote(&temp);
    write_spec(&temp, "fd");
    let before = head_of_packages(&temp);

    let out = run_sandboxed(&temp, &["sync", "push"]);

    assert_eq!(out.code, Some(USAGE), "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("Pass --yes"), "{}", out.stderr);
    // The preview exists to be confirmed, so a run that cannot ask prints none.
    assert_eq!(out.stdout, "");
    assert_eq!(
        head_of_packages(&temp),
        before,
        "nothing may be committed unasked"
    );
}
