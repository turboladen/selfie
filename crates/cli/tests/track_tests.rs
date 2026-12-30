//! `selfie dotfiles track` on a file some spec already covers.
//!
//! The command reports the target before it prompts for anything, so this path
//! is reachable without driving the interactive select.

pub mod common;

use common::{CLEAN, FAILED, SELFIE_ENV, USAGE, sandboxed_command, setup_default_test_config};

// Reported from the spec, not from the argument. The two differ exactly here:
// the spec holds `~/…` and the caller names the same file absolutely, which is
// what `selfie dotfiles track <tab-completed path>` produces.
#[test]
fn already_tracking_names_the_target_the_spec_holds() {
    let temp = setup_default_test_config();

    // Canonicalized because the child's `~` expansion canonicalizes too, and on
    // macOS the temp dir is reached through a symlink (`/var` -> `/private/var`).
    let home = temp.path().canonicalize().unwrap();

    let config = home.join(".config").join("bat");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("config"), "--theme=ansi").unwrap();

    let packages = home.join("packages");
    std::fs::create_dir_all(packages.join("bat")).unwrap();
    std::fs::write(packages.join("bat/config"), "--theme=ansi").unwrap();
    std::fs::write(
        packages.join("bat.yaml"),
        format!(
            "name: bat\nenvironments:\n  {SELFIE_ENV}:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"bat/config\"\n    target: \"~/.config/bat/config\"\n"
        ),
    )
    .unwrap();

    let absolute = config.join("config");
    let output = sandboxed_command(&temp)
        .env("HOME", &home)
        .args(["dotfiles", "track", absolute.to_str().unwrap()])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("~/.config/bat/config"),
        "should report the spec's target, got:\n{stdout}"
    );
    assert!(
        !stdout.contains(absolute.to_str().unwrap()),
        "should not echo the caller's absolute path, got:\n{stdout}"
    );
}

// The pre-check reports what a spec already tracks, and a spec may hold an entry
// `selfie dotfiles deploy` will always refuse — a relative target, or one naming another
// user's home. Reporting that as plain success with a clean exit tells the user the
// file is handled when no deploy will ever touch it (selfie-63yd).
//
// The library guards this for the three commands that reach it, but this answer
// is given before the library is called at all, so it needs the rule itself.
#[test]
fn already_tracking_refuses_an_entry_deploy_would_refuse() {
    let temp = setup_default_test_config();
    let home = temp.path().canonicalize().unwrap();

    let packages = home.join("packages");
    std::fs::create_dir_all(packages.join("bat")).unwrap();
    std::fs::write(packages.join("bat/config"), "--theme=ansi").unwrap();
    // A relative target: `expand_target_path` leaves it relative, so the same
    // string on the command line matches it, and `deploy_target` refuses it.
    std::fs::write(
        packages.join("bat.yaml"),
        format!(
            "name: bat\nenvironments:\n  {SELFIE_ENV}:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"bat/config\"\n    target: \"relative/config\"\n"
        ),
    )
    .unwrap();

    let output = sandboxed_command(&temp)
        .env("HOME", &home)
        .args(["dotfiles", "track", "relative/config"])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let both = format!("{stdout}{stderr}");

    assert_eq!(
        output.status.code(),
        Some(FAILED),
        "an entry that can never deploy must not exit 0, got:\n{both}"
    );
    assert!(
        both.contains("not absolute"),
        "the reason is not given, got:\n{both}"
    );
    // Asserted as an absence: a run that printed both sentences would still tell
    // the user the file is handled.
    assert!(
        !both.contains("Already tracking"),
        "still reports the entry as tracked, got:\n{both}"
    );
}

// The refusal points at the file holding the bad entry. `TargetRejection`'s own
// suggestion is advice for someone choosing a target, and the user here has one
// written down already — what they need is the path to open.
#[test]
fn already_tracking_names_the_spec_to_edit() {
    let temp = setup_default_test_config();
    let home = temp.path().canonicalize().unwrap();

    let packages = home.join("packages");
    std::fs::create_dir_all(packages.join("bat")).unwrap();
    std::fs::write(packages.join("bat/config"), "--theme=ansi").unwrap();
    std::fs::write(
        packages.join("bat.yaml"),
        format!(
            "name: bat\nenvironments:\n  {SELFIE_ENV}:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"bat/config\"\n    target: \"relative/config\"\n"
        ),
    )
    .unwrap();

    let output = sandboxed_command(&temp)
        .env("HOME", &home)
        .args(["dotfiles", "track", "relative/config"])
        .output()
        .unwrap();

    let both = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(
        both.contains("bat.yaml"),
        "the spec to edit is not named, got:\n{both}"
    );
    assert!(
        !both.contains("Use '~/.config/file'"),
        "still offers advice for choosing a target, got:\n{both}"
    );
}

// A tracked target that is a symlink is reported by the two library track
// commands. This answer is given before the library is reached, so without its
// own check the command a user is most likely to run stays the silent one.
#[cfg(unix)]
#[test]
fn already_tracking_reports_a_symlinked_target() {
    let temp = setup_default_test_config();
    let home = temp.path().canonicalize().unwrap();

    let config = home.join(".config").join("bat");
    std::fs::create_dir_all(&config).unwrap();
    let destination = home.join("real-config");
    std::fs::write(&destination, "--theme=ansi").unwrap();
    std::os::unix::fs::symlink(&destination, config.join("config")).unwrap();

    let packages = home.join("packages");
    std::fs::create_dir_all(packages.join("bat")).unwrap();
    std::fs::write(packages.join("bat/config"), "--theme=ansi").unwrap();
    std::fs::write(
        packages.join("bat.yaml"),
        format!(
            "name: bat\nenvironments:\n  {SELFIE_ENV}:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"bat/config\"\n    target: \"~/.config/bat/config\"\n"
        ),
    )
    .unwrap();

    let output = sandboxed_command(&temp)
        .env("HOME", &home)
        .args(["dotfiles", "track", config.join("config").to_str().unwrap()])
        .output()
        .unwrap();

    let both = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        output.status.code(),
        Some(CLEAN),
        "an idempotent track must not be refused, got:\n{both}"
    );
    assert!(
        both.contains("symlink"),
        "the symlinked target is not reported, got:\n{both}"
    );
    assert!(
        both.contains("Already tracking"),
        "the entry is tracked and must still be reported so, got:\n{both}"
    );
}

// The control for the test above. Without it the report could be unconditional and
// that test would still pass, which is the whole failure mode a symlink fixture
// cannot see on its own.
#[test]
fn already_tracking_says_nothing_about_a_plain_target() {
    let temp = setup_default_test_config();
    let home = temp.path().canonicalize().unwrap();

    let config = home.join(".config").join("bat");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("config"), "--theme=ansi").unwrap();

    let packages = home.join("packages");
    std::fs::create_dir_all(packages.join("bat")).unwrap();
    std::fs::write(packages.join("bat/config"), "--theme=ansi").unwrap();
    std::fs::write(
        packages.join("bat.yaml"),
        format!(
            "name: bat\nenvironments:\n  {SELFIE_ENV}:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: \"bat/config\"\n    target: \"~/.config/bat/config\"\n"
        ),
    )
    .unwrap();

    let output = sandboxed_command(&temp)
        .env("HOME", &home)
        .args(["dotfiles", "track", config.join("config").to_str().unwrap()])
        .output()
        .unwrap();

    let both = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(output.status.code(), Some(CLEAN), "got:\n{both}");
    assert!(
        both.contains("Already tracking"),
        "the entry is tracked and must be reported so, got:\n{both}"
    );
    assert!(
        !both.contains("symlink"),
        "an ordinary target was reported as a symlink, got:\n{both}"
    );
}

// The sudo refusal is decided by `SUDO_UID` against the effective uid, not by
// holding privilege, so a test can set the variable and drive the real binary.
// Both track commands must stop before the service starts: the gate is in the
// library and refuses either way, but a run that prints its operation header
// first has announced work it is about to decline. The header shows only under
// `--verbose`, so the commands run with it, or its absence would prove nothing.
#[test]
fn track_commands_refuse_under_sudo_before_the_service_starts() {
    let temp = setup_default_test_config();
    let home = temp.path().canonicalize().unwrap();
    std::fs::write(home.join("thing.toml"), "x = 1").unwrap();

    let packages = home.join("packages");
    std::fs::create_dir_all(&packages).unwrap();
    std::fs::write(
        packages.join("bat.yaml"),
        format!("name: bat\nenvironments:\n  {SELFIE_ENV}:\n    install: \"echo i\"\n"),
    )
    .unwrap();

    // A uid that is not this process's, which is what makes `classify` answer
    // `Sudo`. 0 serves unless the suite itself runs as root, in which case the
    // run is not the one this test is about.
    if nix::unistd::Uid::effective().is_root() {
        eprintln!(
            "SKIP track_commands_refuse_under_sudo_before_the_service_starts: running as root"
        );
        return;
    }

    for args in [
        vec!["-v", "dotfiles", "track", "~/thing.toml", "--name", "thing"],
        vec![
            "-v",
            "dotfiles",
            "track",
            "~/thing.toml",
            "--package",
            "bat",
        ],
    ] {
        let output = sandboxed_command(&temp)
            .env("HOME", &home)
            .env("SUDO_UID", "0")
            .args(&args)
            .output()
            .unwrap();

        let both = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        assert_eq!(
            output.status.code(),
            Some(FAILED),
            "{args:?} must refuse under sudo, got:\n{both}"
        );
        // Exit 1 alone proves almost nothing -- a missing config or an unreadable
        // spec satisfies it -- so the refusal itself is asserted, and only then
        // the absence this commit is about.
        assert!(
            both.contains("Refusing to run under sudo"),
            "{args:?} failed for some other reason, got:\n{both}"
        );
        assert!(
            // The header reads "<Operation> package '<name>' in environment '<env>'".
            !both.contains(" in environment '"),
            "{args:?} announced work it then declined, got:\n{both}"
        );
    }
}

// **stderr** is not a terminal and stdin is left alone. The picker prompts on
// `Term::stderr`, so `selfie dotfiles track x 2>log` from a real terminal is the commonest way
// to hit the spin, and a guard testing stdin lets it through: stdin is a tty there.
//
// What this proves depends on where it runs. Attached to a terminal it discriminates:
// a guard testing stdin passes, the prompt spins, and the deadline fails the test.
// Under a runner that already gives the suite no terminal on stdin, both guards
// refuse and it proves only that the command ends and says why. Kept rather than left
// out, because the case it covers is the one a user meets.
#[test]
fn track_without_a_terminal_on_stderr_refuses_rather_than_prompting_forever() {
    use std::io::Read as _;

    let temp = setup_default_test_config();
    let home = temp.path().canonicalize().unwrap();
    let untracked = home.join("untracked.conf");
    std::fs::write(&untracked, "x").unwrap();

    let mut child = common::sandboxed_std_command(&temp)
        .env("HOME", &home)
        .args(["dotfiles", "track", untracked.to_str().unwrap()])
        // Inherited deliberately: the subject is stderr.
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };

    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();

    let status = status.expect("the command must end rather than prompt with no terminal");
    // 2, a usage error: the question needs a terminal, and nothing was tracked.
    assert_eq!(status.code(), Some(USAGE), "{stderr}");
    assert!(
        stderr.contains("needs a terminal"),
        "the refusal must say what is missing, got:\n{stderr}"
    );
}

// The companion case, with both streams redirected, which is what a script or a CI
// job looks like. Without the guard the picker can wait forever for a key, because
// console answers a read from no terminal at once with a key nothing acts on.
//
// So the assertion that matters is that the process ends at all, and the deadline is
// what makes it one. `assert_cmd`'s own runner would hang the suite, which is why
// this drives the child directly and kills it rather than waiting.
#[test]
fn track_without_a_terminal_refuses_rather_than_prompting_forever() {
    use std::io::Read as _;

    let temp = setup_default_test_config();
    let home = temp.path().canonicalize().unwrap();
    let untracked = home.join("untracked.conf");
    std::fs::write(&untracked, "x").unwrap();

    let mut child = common::sandboxed_std_command(&temp)
        .env("HOME", &home)
        .args(["dotfiles", "track", untracked.to_str().unwrap()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };

    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();

    let status = status.expect("the command must end rather than prompt with no terminal");
    // 2, a usage error: the question needs a terminal, and nothing was tracked.
    assert_eq!(status.code(), Some(USAGE), "{stderr}");
    assert!(
        stderr.contains("needs a terminal"),
        "the refusal must say what is missing, got:\n{stderr}"
    );
    assert!(
        stderr.contains("selfie dotfiles track"),
        "the refusal must name a command that works instead, got:\n{stderr}"
    );
}

// A second track of one name is refused with the shared fact and a track's
// remedy for it.
#[test]
fn a_second_track_of_a_name_says_the_spec_exists() {
    let temp_dir = setup_default_test_config();
    std::fs::create_dir_all(temp_dir.path().join("dotfiles")).unwrap();
    let first = temp_dir.path().join(".first-rc");
    let second = temp_dir.path().join(".second-rc");
    std::fs::write(&first, "a\n").unwrap();
    std::fs::write(&second, "b\n").unwrap();

    let tracked = sandboxed_command(&temp_dir)
        .args(["dotfiles", "track", first.to_str().unwrap(), "--name", "rc"])
        .output()
        .unwrap();
    assert_eq!(tracked.status.code(), Some(CLEAN), "{tracked:?}");

    let output = sandboxed_command(&temp_dir)
        .args([
            "dotfiles",
            "track",
            second.to_str().unwrap(),
            "--name",
            "rc",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(FAILED), "{stderr}");
    assert!(
        stderr.contains("A dotfile spec named 'rc' already exists"),
        "{stderr}"
    );
    assert!(stderr.contains("Remove it first"), "{stderr}");
    assert!(!stderr.contains("Cannot use name"), "{stderr}");
}

// Control: a name a package already has gets the package sentence, and the
// remedy a track has for it.
#[test]
fn tracking_under_a_package_name_says_it_is_a_package() {
    let temp_dir = setup_default_test_config();
    std::fs::create_dir_all(temp_dir.path().join("dotfiles")).unwrap();
    std::fs::write(
        temp_dir.path().join("packages").join("bat.yaml"),
        format!("name: bat\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
    )
    .unwrap();
    let file = temp_dir.path().join(".batrc");
    std::fs::write(&file, "a\n").unwrap();

    let output = sandboxed_command(&temp_dir)
        .args(["dotfiles", "track", file.to_str().unwrap(), "--name", "bat"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(FAILED), "{stderr}");
    assert!(stderr.contains("'bat' is already a package"), "{stderr}");
    assert!(
        stderr.contains("selfie dotfiles track --package bat <file>"),
        "the remedy is the package's own track command: {stderr}"
    );
    assert!(!stderr.contains("dotfile spec named"), "{stderr}");
}

// A fresh machine has no package directory yet. That is no packages to offer, not
// a failure: the run gets as far as choosing a destination, which with no terminal
// it refuses, rather than ending on the directory.
#[test]
fn track_before_the_package_directory_exists_gets_to_choosing_a_destination() {
    let temp = setup_default_test_config();
    std::fs::remove_dir(temp.path().join("packages")).unwrap();
    std::fs::write(temp.path().join(".rc"), "x").unwrap();

    let output = sandboxed_command(&temp)
        .args(["dotfiles", "track", "~/.rc"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(USAGE), "stderr:\n{stderr}");
    assert!(
        stderr.contains("Choosing where to track a file needs a terminal"),
        "stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("Failed to list packages"),
        "a missing package directory must not end the run, stderr:\n{stderr}"
    );
}

// A file a package spec and a standalone spec both track is reported against
// each of them, not only the first one scanned, and the run fails.
#[test]
fn track_names_every_spec_that_already_tracks_the_file() {
    let temp = setup_default_test_config();
    let home = temp.path().canonicalize().unwrap();
    std::fs::write(home.join(".apprc"), "x").unwrap();
    std::fs::write(
        home.join("packages/app.yaml"),
        format!(
            "name: app\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\ndotfiles:\n  \
             - source: \"app/rc\"\n    target: \"~/.apprc\"\n"
        ),
    )
    .unwrap();
    std::fs::create_dir_all(home.join("dotfiles")).unwrap();
    std::fs::write(
        home.join("dotfiles/solo.yaml"),
        "name: solo\ndotfiles:\n  - source: \"solo/rc\"\n    target: \"~/.apprc\"\n",
    )
    .unwrap();

    let output = sandboxed_command(&temp)
        .env("HOME", &home)
        .args(["dotfiles", "track", "~/.apprc"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    // Two specs deploying one file is not a handled file.
    assert_eq!(output.status.code(), Some(FAILED), "{stdout}{stderr}");
    for spec in ["app", "solo"] {
        assert!(
            stdout.contains(&format!("Already tracking '~/.apprc' in spec '{spec}'")),
            "{spec}:\n{stdout}{stderr}"
        );
    }
    assert!(
        stderr.contains("2 specs track this file: app, solo"),
        "{stderr}"
    );
}

// A tracker is named by its file, the name selfie finds it by, and a spec the
// scan could not read is reported even when another spec tracks the file.
#[test]
fn an_existing_tracker_is_named_by_its_file_beside_a_spec_that_did_not_load() {
    let temp = setup_default_test_config();
    let home = temp.path().canonicalize().unwrap();
    std::fs::write(home.join(".apprc"), "x").unwrap();
    std::fs::write(
        home.join("packages/bar.yaml"),
        format!(
            "name: foo\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\ndotfiles:\n  \
             - source: \"bar/rc\"\n    target: \"~/.apprc\"\n"
        ),
    )
    .unwrap();
    std::fs::write(home.join("packages/broken.yaml"), "{{{\n").unwrap();

    let output = sandboxed_command(&temp)
        .env("HOME", &home)
        .args(["dotfiles", "track", "~/.apprc"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(CLEAN), "{stdout}{stderr}");
    assert!(
        stdout.contains("Already tracking '~/.apprc' in spec 'bar'"),
        "{stdout}{stderr}"
    );
    assert!(stderr.contains("broken.yaml"), "{stderr}");
}

// With the dotfiles directory set to the package directory, both scans list the
// same spec; it is one tracker, not two.
#[test]
fn a_spec_both_scans_list_is_one_tracker() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let packages = home.join("packages");
    std::fs::create_dir_all(home.join(".config/selfie")).unwrap();
    std::fs::create_dir_all(&packages).unwrap();
    std::fs::write(
        home.join(".config/selfie/config.yaml"),
        format!(
            "environment: {SELFIE_ENV}\npackage_directory: {0}\ndotfiles_directory: {0}\n",
            packages.display()
        ),
    )
    .unwrap();
    std::fs::write(home.join(".apprc"), "x").unwrap();
    std::fs::write(
        packages.join("app.yaml"),
        format!(
            "name: app\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\ndotfiles:\n  \
             - source: \"app/rc\"\n    target: \"~/.apprc\"\n"
        ),
    )
    .unwrap();

    let output = sandboxed_command(&temp)
        .env("HOME", &home)
        .args(["dotfiles", "track", "~/.apprc"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(CLEAN), "{stdout}{stderr}");
    assert_eq!(
        stdout
            .matches("Already tracking '~/.apprc' in spec 'app'")
            .count(),
        1,
        "{stdout}{stderr}"
    );
}

// Two dotfile specs claiming the name: the conflict says the extra files must go,
// and the remedy neither says "it" of several files nor offers a removal that
// would still leave the name taken. One claimant keeps "Remove it first".
#[test]
fn dotfiles_track_over_a_name_several_specs_claim_gets_one_remedy() {
    let temp = setup_default_test_config();
    let home = temp.path().canonicalize().unwrap();
    let dotfiles = home.join("dotfiles");
    std::fs::create_dir_all(&dotfiles).unwrap();
    let spec = "name: dup\ndotfiles:\n  - source: a\n    target: ~/.a\n";
    std::fs::write(dotfiles.join("dup.yml"), spec).unwrap();
    std::fs::write(dotfiles.join("dup.yaml"), spec).unwrap();
    std::fs::write(dotfiles.join("solo.yml"), spec.replace("dup", "solo")).unwrap();
    let file = home.join(".zz");
    std::fs::write(&file, "x").unwrap();

    let track = |name: &str| {
        let output = sandboxed_command(&temp)
            .env("HOME", &home)
            .args(["dotfiles", "track", file.to_str().unwrap(), "--name", name])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(FAILED), "{output:?}");
        String::from_utf8_lossy(&output.stderr).into_owned()
    };

    let several = track("dup");
    assert!(
        several.contains("all but one must be removed. Choose a different name."),
        "{several}"
    );
    assert!(!several.contains("Remove it first"), "{several}");
    let solo = track("solo");
    assert!(
        solo.contains("Remove it first or choose a different name."),
        "{solo}"
    );
}

// A dotfiles directory that is a dangling symlink is named by the link's
// destination as a path: U+200B in the destination shows escaped in the
// warning `track` prints before it asks anything.
#[cfg(unix)]
#[test]
fn a_dangling_dotfiles_directory_names_its_destination_as_a_path() {
    let temp = common::setup_test_config("");
    let home = temp.path();
    std::os::unix::fs::symlink(home.join("g\u{200B}one"), home.join("dotfiles")).unwrap();
    std::fs::write(
        home.join(".config/selfie/config.yaml"),
        format!(
            "environment: {SELFIE_ENV}\npackage_directory: {}\ndotfiles_directory: {}\n",
            home.join("packages").display(),
            home.join("dotfiles").display()
        ),
    )
    .unwrap();
    let untracked = home.join("untracked.conf");
    std::fs::write(&untracked, "x").unwrap();

    let output = common::run_sandboxed(
        &temp,
        &[
            "--no-color",
            "dotfiles",
            "track",
            untracked.to_str().unwrap(),
        ],
    );
    let both = format!("{}{}", output.stdout, output.stderr);

    assert!(!both.contains('\u{200B}'), "a raw U+200B: {both:?}");
    let warning = both
        .lines()
        .find(|line| line.contains("The dotfiles directory at"))
        .unwrap_or_else(|| panic!("no warning about the dotfiles directory: {both}"));
    assert!(
        warning.contains(r"is a symlink to nothing: it points at ")
            && warning.contains(r"g\u{200b}one. A standalone dotfile"),
        "{warning}"
    );
}

// A dotfiles directory selfie cannot check is named once, as a path: U+200B in
// it shows escaped and never raw in the warning `track` prints before it asks
// anything.
#[cfg(unix)]
#[test]
fn an_uncheckable_dotfiles_directory_is_named_once_as_a_path() {
    let temp = common::setup_test_config("");
    let home = temp.path();
    let dotfiles = home.join("l\u{200B}oop");
    std::os::unix::fs::symlink(&dotfiles, &dotfiles).unwrap();
    std::fs::write(
        home.join(".config/selfie/config.yaml"),
        format!(
            "environment: {SELFIE_ENV}\npackage_directory: {}\ndotfiles_directory: {}\n",
            home.join("packages").display(),
            dotfiles.display()
        ),
    )
    .unwrap();
    let untracked = home.join("untracked.conf");
    std::fs::write(&untracked, "x").unwrap();

    let output = common::run_sandboxed(
        &temp,
        &[
            "--no-color",
            "dotfiles",
            "track",
            untracked.to_str().unwrap(),
        ],
    );
    let both = format!("{}{}", output.stdout, output.stderr);

    let warning = both
        .lines()
        .find(|line| line.contains("The dotfiles directory could not be checked"))
        .unwrap_or_else(|| panic!("no warning about the dotfiles directory: {both}"));
    assert_eq!(warning.matches(r"l\u{200b}oop").count(), 1, "{warning}");
    assert!(!both.contains('\u{200B}'), "a raw U+200B: {both:?}");
}

// A track's failure names the target as a path, on either entry point, so a
// U+200B in it shows escaped and nothing of it reaches the line raw.
#[test]
fn a_track_failure_names_its_target_as_a_path() {
    let temp = setup_default_test_config();
    let home = temp.path().canonicalize().unwrap();
    std::fs::create_dir_all(home.join("dotfiles")).unwrap();
    std::fs::create_dir_all(home.join("d\u{200B}ir")).unwrap();
    let packages = home.join("packages");
    std::fs::create_dir_all(&packages).unwrap();
    std::fs::write(
        packages.join("bat.yaml"),
        format!("name: bat\nenvironments:\n  {SELFIE_ENV}:\n    install: \"echo i\"\n"),
    )
    .unwrap();
    let directory = home.join("d\u{200B}ir");

    for (args, spelled) in [
        (
            vec![
                "dotfiles",
                "track",
                directory.to_str().unwrap(),
                "--name",
                "n",
            ],
            r"d\u{200b}ir'",
        ),
        (
            vec!["dotfiles", "track", "t\u{200B}x", "--package", "bat"],
            r"'t\u{200b}x'",
        ),
    ] {
        let output = sandboxed_command(&temp)
            .env("HOME", &home)
            .args(&args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert_eq!(output.status.code(), Some(FAILED), "{args:?}: {stderr}");
        assert!(!stderr.contains('\u{200B}'), "{args:?}: {stderr:?}");
        assert!(stderr.contains(spelled), "{args:?}: {stderr}");
    }
}

// The remedy for a target another package deploys is a command part: the
// sentence names the target escaped, and the command, which keeps its operand
// runnable, is followed by its note with the operand escaped.
#[test]
fn a_tracked_elsewhere_remedy_carries_its_note() {
    let temp = setup_default_test_config();
    let home = temp.path().canonicalize().unwrap();
    std::fs::create_dir_all(home.join("dotfiles")).unwrap();
    let target = home.join("t\u{200B}racked");
    std::fs::write(&target, "x").unwrap();
    let packages = home.join("packages");
    std::fs::create_dir_all(packages.join("pk")).unwrap();
    std::fs::write(packages.join("pk").join("rc"), "x").unwrap();
    std::fs::write(
        packages.join("pk.yaml"),
        format!(
            "name: pk\nenvironments:\n  {SELFIE_ENV}:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: pk/rc\n    target: \"~/t\\u200Bracked\"\n"
        ),
    )
    .unwrap();

    let output = sandboxed_command(&temp)
        .env("HOME", &home)
        .args(["dotfiles", "track", target.to_str().unwrap(), "--name", "n"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let spelled = format!("{}/t\\u{{200b}}racked", home.display());

    assert_eq!(output.status.code(), Some(FAILED), "{stderr}");
    assert!(
        stderr.contains(&format!("Cannot track '{spelled}'")),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "Escaped: selfie dotfiles track --package pk '{spelled}'"
        )),
        "{stderr}"
    );
}

// An already-tracked target that is a symlink is reported with its path as a
// path, by the CLI's own check before tracking and by the library's, so a U+200B
// in it shows escaped.
#[cfg(unix)]
#[test]
fn an_already_tracked_symlink_is_named_as_a_path() {
    let temp = setup_default_test_config();
    let home = temp.path().canonicalize().unwrap();
    std::fs::write(home.join("elsewhere"), "x").unwrap();
    let link = home.join("l\u{200B}nk");
    std::os::unix::fs::symlink(home.join("elsewhere"), &link).unwrap();
    let packages = home.join("packages");
    std::fs::create_dir_all(packages.join("pk")).unwrap();
    std::fs::write(packages.join("pk").join("rc"), "x").unwrap();
    std::fs::write(
        packages.join("pk.yaml"),
        format!(
            "name: pk\nenvironments:\n  {SELFIE_ENV}:\n    install: \"echo i\"\ndotfiles:\n  \
             - source: pk/rc\n    target: \"~/l\\u200Bnk\"\n"
        ),
    )
    .unwrap();
    let spelled = format!("{}/l\\u{{200b}}nk: target is a symlink", home.display());

    for args in [
        vec!["dotfiles", "track", link.to_str().unwrap()],
        vec![
            "dotfiles",
            "track",
            link.to_str().unwrap(),
            "--package",
            "pk",
        ],
    ] {
        let output = sandboxed_command(&temp)
            .env("HOME", &home)
            .args(&args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(stderr.contains(&spelled), "{args:?}: {stderr}");
        assert!(!stderr.contains('\u{200B}'), "{args:?}: {stderr:?}");
    }
}

// A sandbox with a package `bat`, a package `-bat`, and an untracked `~/rc`, whose
// home holds nothing else a track could write to.
fn flag_sandbox() -> tempfile::TempDir {
    let temp = common::setup_test_config_with_state_directory();
    for name in ["bat", "-bat"] {
        std::fs::write(
            temp.path().join(format!("packages/{name}.yml")),
            common::valid_spec(name),
        )
        .unwrap();
    }
    std::fs::create_dir_all(temp.path().join("dotfiles")).unwrap();
    std::fs::write(temp.path().join("rc"), "x\n").unwrap();
    temp
}

// Every file under `dir`, with its content, in path order.
fn files_under(dir: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let content = std::fs::read(&path).unwrap();
                found.push((path, content));
            }
        }
    }
    found.sort();
    found
}

// `--package` adds the entry to the package and creates no standalone spec. A
// package whose name starts with a dash is named as the suggested command names it.
#[test]
fn track_with_package_adds_the_file_to_that_package() {
    for (flag, name) in [
        (&["--package", "bat"][..], "bat"),
        (&["--package=-bat"], "-bat"),
    ] {
        let temp = flag_sandbox();

        let run = common::run_sandboxed(&temp, &[&["dotfiles", "track", "~/rc"], flag].concat());

        assert_eq!(run.code, Some(CLEAN), "{}", common::shown(&run));
        let spec = temp.path().join(format!("packages/{name}.yml"));
        let spec = std::fs::read_to_string(spec).unwrap();
        assert!(spec.contains("target: ~/rc"), "{spec}");
        let copy = temp.path().join(format!("packages/{name}/rc"));
        assert_eq!(std::fs::read(copy).unwrap(), b"x\n");
        assert_eq!(files_under(&temp.path().join("dotfiles")), []);
    }
}

// `--name` creates the standalone spec under that name, not the file's, and leaves
// every package as it was.
#[test]
fn track_with_name_creates_a_standalone_spec() {
    let temp = flag_sandbox();
    let packages = files_under(&temp.path().join("packages"));

    let run = common::run_sandboxed(&temp, &["dotfiles", "track", "~/rc", "--name", "shell"]);

    assert_eq!(run.code, Some(CLEAN), "{}", common::shown(&run));
    let spec = std::fs::read_to_string(temp.path().join("dotfiles/shell.yml")).unwrap();
    assert!(spec.contains("target: ~/rc"), "{spec}");
    let copy = temp.path().join("dotfiles/shell/rc");
    assert_eq!(std::fs::read(copy).unwrap(), b"x\n");
    assert_eq!(files_under(&temp.path().join("packages")), packages);
}

// The two flags name different destinations, so neither wins.
#[test]
fn track_refuses_package_and_name_together() {
    let temp = flag_sandbox();
    let before = files_under(temp.path());

    let run = common::run_sandboxed(
        &temp,
        &[
            "dotfiles",
            "track",
            "~/rc",
            "--package",
            "bat",
            "--name",
            "shell",
        ],
    );

    assert_eq!(run.code, Some(USAGE), "{}", common::shown(&run));
    assert!(
        run.stderr.contains("cannot be used with"),
        "{}",
        common::shown(&run)
    );
    assert_eq!(files_under(temp.path()), before);
}

// With neither flag the destination has to be asked for. With no terminal nothing is
// written, and the refusal names both flags.
#[test]
fn track_with_no_flag_and_no_terminal_writes_nothing() {
    let temp = flag_sandbox();
    let before = files_under(temp.path());

    let run = common::run_sandboxed(&temp, &["dotfiles", "track", "~/rc"]);

    assert_eq!(run.code, Some(USAGE), "{}", common::shown(&run));
    for named in ["needs a terminal", "--package <package>", "--name <name>"] {
        assert!(run.stderr.contains(named), "{}", common::shown(&run));
    }
    assert_eq!(files_under(temp.path()), before);
}

// A file a spec tracks leaves nothing to ask, so no terminal is needed to say so.
#[test]
fn track_with_no_flag_and_no_terminal_reports_a_tracked_file() {
    let temp = flag_sandbox();
    let first = common::run_sandboxed(&temp, &["dotfiles", "track", "~/rc", "--package", "bat"]);
    assert_eq!(first.code, Some(CLEAN), "{}", common::shown(&first));
    let before = files_under(temp.path());

    let run = common::run_sandboxed(&temp, &["dotfiles", "track", "~/rc"]);

    assert_eq!(run.code, Some(CLEAN), "{}", common::shown(&run));
    let shown = common::shown(&run);
    assert!(
        shown.contains("Already tracking '~/rc' in spec 'bat'"),
        "{shown}"
    );
    assert_eq!(files_under(temp.path()), before);
}
