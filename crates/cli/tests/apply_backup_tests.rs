// What `selfie apply` tells you about the content it displaced.
//
// Asserted against the real binary's stdout rather than the event processor,
// because `DisplayManager` prints with `println!` and offers nothing to capture,
// so an in-process test cannot see the line a user reads.

pub mod common;

use common::{CLEAN, SELFIE_ENV, sandboxed_command, setup_test_config};
use tempfile::TempDir;

// A sandbox holding one package with one dotfile, its source, and its target.
//
// Returns the temp dir and the target path. `state_directory` is configured
// because a directory named in the config has to exist already, and the copies
// live inside it.
fn one_dotfile(
    source_content: &str,
    target_content: Option<&str>,
) -> (TempDir, std::path::PathBuf) {
    let temp = setup_test_config("");
    let root = temp.path();
    let target = root.join("target").join("config.toml");

    for dir in [
        root.join("packages").join("myapp"),
        root.join("state"),
        root.join("target"),
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }

    std::fs::write(
        root.join(".config/selfie/config.yaml"),
        format!(
            "environment: {SELFIE_ENV}\npackage_directory: {}\nstate_directory: {}\n",
            root.join("packages").display(),
            root.join("state").display()
        ),
    )
    .unwrap();

    std::fs::write(root.join("packages/myapp/config.toml"), source_content).unwrap();
    std::fs::write(
        root.join("packages/myapp.yaml"),
        format!(
            "name: myapp\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\ndotfiles:\n  \
             - source: \"myapp/config.toml\"\n    target: \"{}\"\n",
            target.display()
        ),
    )
    .unwrap();

    if let Some(content) = target_content {
        std::fs::write(&target, content).unwrap();
    }

    (temp, target)
}

#[test]
fn an_overwrite_tells_you_where_the_previous_content_went() {
    let (temp, target) = one_dotfile("from-repo", Some("hand-edited"));

    let output = sandboxed_command(&temp)
        .args(["apply", "--yes"])
        .assert()
        .code(CLEAN);
    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();

    assert!(
        stdout.contains("previous content copied to"),
        "the run must say where the displaced content went:\n{stdout}"
    );
    assert!(
        stdout.contains("state/backups"),
        "the copy must be named under the state directory:\n{stdout}"
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "from-repo");

    // The path it printed has to be the copy that exists, holding what was
    // displaced. A line naming a path nobody can open is worse than no line.
    let line = stdout
        .lines()
        .find(|line| line.contains("previous content copied to"))
        .expect("the line was found above");
    let printed = line
        .rsplit_once("copied to ")
        .expect("the line names a path")
        .1
        .trim();
    let resolved = printed.replacen('~', temp.path().to_str().unwrap(), 1);
    assert_eq!(
        std::fs::read_to_string(&resolved).unwrap(),
        "hand-edited",
        "printed {printed}"
    );
}

// Nothing was displaced, so nothing is announced. A line on every deploy would
// train the reader to skip the one that matters.
#[test]
fn deploying_to_a_new_target_announces_no_copy() {
    let (temp, _target) = one_dotfile("from-repo", None);

    let output = sandboxed_command(&temp)
        .args(["apply", "--yes"])
        .assert()
        .code(CLEAN);
    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();

    assert!(
        !stdout.contains("previous content copied to"),
        "nothing was at the target:\n{stdout}"
    );
    assert!(
        !temp.path().join("state/backups").exists(),
        "no copy may be written for a target that did not exist"
    );
}

// Under `--verbose` an up-to-date entry is reported by where it is deployed. The target is the
// file a user is asking about when they read apply's output; the source alone
// sends them into the packages repository to work it out.
#[test]
fn an_up_to_date_dotfile_names_its_target() {
    let (temp, _target) = one_dotfile("same", Some("same"));

    let output = sandboxed_command(&temp)
        .args(["-v", "apply", "--yes"])
        .assert()
        .code(CLEAN);
    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();

    let up_to_date: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("up to date "))
        .collect();
    assert_eq!(up_to_date.len(), 1, "one entry, one row:\n{stderr}");
    assert!(
        up_to_date[0].ends_with("→ ~/target/config.toml"),
        "the row must name the target:\n{stderr}"
    );
}

// Neither a run nor a preview prints a file only its owner can access, on either
// stream. The flag shows it, and a target others can read needs no flag. The run has
// no terminal, so its conflict comes from the prompt's side and the preview's from
// the event.
#[test]
fn an_owner_only_targets_diff_needs_the_flag() {
    use std::os::unix::fs::PermissionsExt as _;
    use test_common::secrets::{FIXTURE_TOKEN, assert_secret_free};

    let run = |mode: u32, args: &[&str]| {
        let (temp, target) = one_dotfile("registry=r\n", Some(FIXTURE_TOKEN));
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode)).unwrap();
        let output = sandboxed_command(&temp)
            .arg("apply")
            .args(args)
            .assert()
            .code(CLEAN);
        let output = output.get_output();
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };

    for preview in [&[][..], &["--dry-run"]] {
        let hidden = run(0o600, preview);
        assert_secret_free(&hidden, FIXTURE_TOKEN, "the run's output");
        assert!(
            hidden.contains("current target  : 1 line")
                && hidden.contains("pass --show-private-diffs to show the diff"),
            "{hidden}"
        );

        let flagged = run(0o600, &[preview, &["--show-private-diffs"]].concat());
        assert!(flagged.contains(FIXTURE_TOKEN), "{flagged}");

        let shared = run(0o644, preview);
        assert!(shared.contains(FIXTURE_TOKEN), "{shared}");
        assert!(!shared.contains("--show-private-diffs"), "{shared}");
    }
}

// `--yes` leaves a conflict over an owner-only file, and the run names what would
// settle it, which is not `--yes`.
#[test]
fn yes_leaves_a_conflict_over_an_owner_only_target() {
    use std::os::unix::fs::PermissionsExt as _;

    let (temp, target) = one_dotfile("from-repo\n", Some("mine\n"));
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();

    let output = sandboxed_command(&temp)
        .args(["apply", "--yes"])
        .assert()
        .code(CLEAN);
    let stderr = String::from_utf8_lossy(&output.get_output().stderr).into_owned();

    assert_eq!(std::fs::read_to_string(&target).unwrap(), "mine\n");
    assert!(
        stderr.contains(
            "1 conflict involves a file only you can access and was left with no terminal to ask \
             on. Only a terminal can accept one; --yes does not."
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("Pass --yes"), "{stderr}");
}
