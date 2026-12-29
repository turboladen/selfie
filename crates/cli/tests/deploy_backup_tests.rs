// What `selfie dotfiles deploy` tells you about the content it displaced.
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

// Give the entry `one_dotfile` declares a `mode`, and put its target at `on_disk`.
fn with_modes(temp: &TempDir, target: &std::path::Path, mode: Option<&str>, on_disk: u32) {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    if let Some(mode) = mode {
        // The entry's `target` is the last line of the spec.
        let spec = temp.path().join("packages/myapp.yaml");
        let mut spec = std::fs::File::options().append(true).open(spec).unwrap();
        writeln!(spec, "    mode: \"{mode}\"").unwrap();
    }
    std::fs::set_permissions(target, std::fs::Permissions::from_mode(on_disk)).unwrap();
}

#[test]
fn an_overwrite_tells_you_where_the_previous_content_went() {
    let (temp, target) = one_dotfile("from-repo", Some("hand-edited"));

    let output = sandboxed_command(&temp)
        .args(["dotfiles", "deploy", "--yes"])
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
        .args(["dotfiles", "deploy", "--yes"])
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
// file a user is asking about when they read deploy's output; the source alone
// sends them into the packages repository to work it out.
#[test]
fn an_up_to_date_dotfile_names_its_target() {
    let (temp, _target) = one_dotfile("same", Some("same"));

    let output = sandboxed_command(&temp)
        .args(["-v", "dotfiles", "deploy", "--yes"])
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

// Neither a run nor a preview prints a private entry's file, on either stream. The
// flag shows it, and any other entry needs no flag. The run has
// no terminal, so its conflict comes from the prompt's side and the preview's from
// the event.
#[test]
fn the_diff_of_a_private_entry_needs_the_flag() {
    use test_common::secrets::{FIXTURE_TOKEN, assert_secret_free};

    let run = |mode: Option<&str>, on_disk: u32, args: &[&str]| {
        let (temp, target) = one_dotfile("registry=r\n", Some(FIXTURE_TOKEN));
        with_modes(&temp, &target, mode, on_disk);
        let output = sandboxed_command(&temp)
            .args(["dotfiles", "deploy"])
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
        for (mode, on_disk, why) in [
            (Some("0600"), 0o644, "the entry's mode makes it private"),
            (
                None,
                0o600,
                "only you can access the target or the repository file, and the entry has no mode",
            ),
        ] {
            let hidden = run(mode, on_disk, preview);
            assert_secret_free(&hidden, FIXTURE_TOKEN, "the run's output");
            assert!(
                hidden.contains("current target  : 1 line")
                    && hidden.contains(&format!("(content hidden, since {why})"))
                    && hidden.contains("pass --show-private-diffs to show the diff"),
                "{hidden}"
            );

            let flags = [preview, &["--show-private-diffs"]].concat();
            let flagged = run(mode, on_disk, &flags);
            assert!(flagged.contains(FIXTURE_TOKEN), "{flagged}");
        }

        for (mode, on_disk) in [(None, 0o644), (Some("0644"), 0o600)] {
            let shared = run(mode, on_disk, preview);
            assert!(shared.contains(FIXTURE_TOKEN), "{shared}");
            assert!(!shared.contains("--show-private-diffs"), "{shared}");
        }
    }
}

// A file whose content was up to date keeps its row when the run changes its mode, so the
// line about the mode has the row it belongs to above it.
#[test]
fn a_file_whose_mode_alone_changes_is_named_at_every_verbosity() {
    let (temp, target) = one_dotfile("same\n", Some("same\n"));
    with_modes(&temp, &target, Some("0600"), 0o644);
    let deploy = || {
        let output = sandboxed_command(&temp)
            .args(["dotfiles", "deploy"])
            .assert()
            .code(CLEAN);
        String::from_utf8_lossy(&output.get_output().stdout).into_owned()
    };

    let stdout = deploy();
    let lines: Vec<&str> = stdout.lines().collect();
    let row = lines
        .iter()
        .position(|line| line.starts_with("up to date"))
        .unwrap_or_else(|| panic!("{stdout}"));
    assert_eq!(
        lines[row + 1].trim(),
        "changed mode of ~/target/config.toml from 0644 to 0600"
    );

    let settled = deploy();
    assert!(!settled.contains("config.toml"), "{settled}");
}

// A conflict left in place can lose permissions and is given none, with `--yes` or
// without it. The entry of the target that is given none is private, so that `--yes`
// leaves its conflict too.
#[test]
fn a_conflict_left_in_place_tightens_its_mode_or_says_it_waits() {
    use std::os::unix::fs::PermissionsExt as _;

    for (wanted, found, args, says, left) in [
        (
            "0600",
            0o644,
            &["--yes"][..],
            &["changed mode of ~/target/config.toml from 0644 to 0600"][..],
            0o600,
        ),
        (
            "0600",
            0o644,
            &[],
            &["changed mode of ~/target/config.toml from 0644 to 0600"],
            0o600,
        ),
        (
            "0644",
            0o600,
            &[],
            &[
                "mode of ~/target/config.toml stays at 0600 until the conflict is resolved, then becomes 0644",
            ],
            0o600,
        ),
        (
            "0700",
            0o644,
            &["--yes"],
            &[
                "changed mode of ~/target/config.toml from 0644 to 0600",
                "mode of ~/target/config.toml stays at 0600 until the conflict is resolved, then becomes 0700",
            ],
            0o600,
        ),
        (
            "0700",
            0o644,
            &["--dry-run"],
            &[
                "would change mode of ~/target/config.toml from 0644 to 0600",
                "mode of ~/target/config.toml stays at 0600 until the conflict is resolved, then becomes 0700",
            ],
            0o644,
        ),
    ] {
        let (temp, target) = one_dotfile("from-repo\n", Some("mine\n"));
        with_modes(&temp, &target, Some(wanted), found);

        let output = sandboxed_command(&temp)
            .args(["dotfiles", "deploy"])
            .args(args)
            .assert()
            .code(CLEAN);
        let stdout = String::from_utf8_lossy(&output.get_output().stdout).into_owned();

        let modes: Vec<&str> = stdout
            .lines()
            .map(str::trim)
            .filter(|line| line.contains("mode of"))
            .collect();
        assert_eq!(modes, says, "{wanted}: {stdout}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "mine\n");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, left, "{wanted}");
    }
}

// `--yes` leaves a private entry's conflict, and the run names what would
// settle it, which is not `--yes`.
#[test]
fn yes_leaves_the_conflict_of_a_private_entry() {
    for (mode, on_disk) in [(Some("0600"), 0o644), (None, 0o600)] {
        let (temp, target) = one_dotfile("from-repo\n", Some("mine\n"));
        with_modes(&temp, &target, mode, on_disk);

        let output = sandboxed_command(&temp)
            .args(["dotfiles", "deploy", "--yes"])
            .assert()
            .code(CLEAN);
        let stderr = String::from_utf8_lossy(&output.get_output().stderr).into_owned();

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "mine\n");
        assert!(
            stderr.contains(
                "1 conflict involves a private file and was left with no terminal to ask on. Only \
                 a terminal can accept one; --yes does not."
            ),
            "{stderr}"
        );
        assert!(!stderr.contains("Pass --yes"), "{stderr}");
    }
}
