// The `mode` the track commands give an entry, through the binary, so that each umask is
// a real one.

pub mod common;

use std::{
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt as _,
    path::Path,
};

use common::{
    CLEAN, FAILED, FOUND, RunOutput, SELFIE_ENV, run_sandboxed, run_sandboxed_under_umask,
    run_sandboxed_with_env, setup_test_config_with_state_directory, shown, valid_spec,
};
use tempfile::TempDir;

const USAGE: i32 = 2;

// A sandbox with a package `app` and a file `~/rc` at `mode`.
fn sandbox(mode: u32) -> TempDir {
    let temp = setup_test_config_with_state_directory();
    fs::create_dir_all(temp.path().join("dotfiles")).unwrap();
    fs::write(temp.path().join("packages/app.yml"), valid_spec("app")).unwrap();
    let file = temp.path().join("rc");
    fs::write(&file, "content\n").unwrap();
    fs::set_permissions(&file, Permissions::from_mode(mode)).unwrap();
    temp
}

// The commands that track `~/rc` without a question, with the spec each writes and the copy it makes.
const COMMANDS: [(&[&str], &str, &str); 2] = [
    (
        &["dotfiles", "track", "~/rc", "--name", "rc"],
        "dotfiles/rc.yml",
        "dotfiles/rc/rc",
    ),
    (
        &["dotfiles", "track", "~/rc", "--package", "app"],
        "packages/app.yml",
        "packages/app/rc",
    ),
];

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

// The value of the `mode` key in the one entry of `spec`.
fn written_mode(spec: &Path) -> Option<String> {
    let text = fs::read_to_string(spec).unwrap();
    text.lines().find_map(|line| {
        let value = line.trim().strip_prefix("mode: ")?;
        Some(value.trim_matches(['"', '\'']).to_string())
    })
}

// Asserts that `run` tracked the file, at `on_disk`, with `mode`, and said so.
fn assert_wrote(run: &RunOutput, spec: &Path, on_disk: u32, mode: Option<&str>, case: &str) {
    assert_eq!(run.code, Some(CLEAN), "{case}: {}", shown(run));
    assert_eq!(written_mode(spec).as_deref(), mode, "{case}");
    let said = run
        .stdout
        .lines()
        .find(|line| line.contains("Now tracking"))
        .unwrap_or_else(|| panic!("{case}: {}", shown(run)));
    match mode {
        Some(mode) => assert!(
            said.ends_with(&format!(" with mode {mode}")),
            "{case}: {said}"
        ),
        None => assert!(!said.contains("mode"), "{case}: {said}"),
    }
    // Only a private entry's copy is warned about. An entry with no mode is private when
    // the file, whose copy then has the same mode, is.
    let private = mode.map_or(on_disk & 0o077 == 0, |mode| mode.ends_with("00"));
    assert_eq!(
        run.stderr.contains("is private"),
        private,
        "{case}: {}",
        shown(run)
    );
}

// A private mode is written under every umask, umask 077 included, where each new file
// has one. Any other mode is written only when the umask would not give it.
#[test]
fn track_writes_the_mode_a_new_file_would_not_get() {
    for (umask, on_disk, written) in [
        ("022", 0o600, Some("0600")),
        ("022", 0o700, Some("0700")),
        ("022", 0o644, None),
        ("022", 0o755, None),
        ("022", 0o640, Some("0640")),
        ("022", 0o664, Some("0664")),
        ("077", 0o600, Some("0600")),
        ("077", 0o700, Some("0700")),
        ("077", 0o644, Some("0644")),
        ("077", 0o755, Some("0755")),
    ] {
        for (command, spec, copy) in COMMANDS {
            let case = format!("{umask}, {on_disk:o}, {command:?}");
            let temp = sandbox(on_disk);

            let run = run_sandboxed_under_umask(&temp, umask, command);

            assert_wrote(&run, &temp.path().join(spec), on_disk, written, &case);
            let copied = mode_of(&temp.path().join(copy));
            assert_eq!(copied & 0o100, on_disk & 0o100, "{case}");
            if on_disk & 0o077 == 0 {
                assert_eq!(copied, on_disk, "{case}");
            }
        }
    }
}

// What the umask gives is asked beside the copy, where track writes anyway, and leaves
// nothing there. No usual umask gives a new file 0604.
#[test]
fn track_needs_no_temporary_directory() {
    for (on_disk, written) in [(0o600, "0600"), (0o604, "0604")] {
        for (command, spec, copy) in COMMANDS {
            let temp = sandbox(on_disk);
            let missing = temp.path().join("missing");
            let env = [("TMPDIR", missing.to_str().unwrap())];

            let run = run_sandboxed_with_env(&temp, command, &env);

            let case = format!("{on_disk:o}, {command:?}");
            assert_wrote(&run, &temp.path().join(spec), on_disk, Some(written), &case);
            let beside = temp.path().join(copy);
            let beside = fs::read_dir(beside.parent().unwrap()).unwrap();
            let names: Vec<_> = beside.map(|entry| entry.unwrap().file_name()).collect();
            assert_eq!(names, ["rc"], "{case}");
        }
    }
}

// With no terminal to ask on, the commands named instead do what was asked for.
#[test]
fn track_without_a_terminal_names_commands_with_the_flag_that_was_typed() {
    for (flags, flag) in [
        (&[][..], ""),
        (&["--mode", "600"], " --mode 0600"),
        (&["--no-mode"], " --no-mode"),
    ] {
        let temp = sandbox(0o644);

        let run = run_sandboxed(&temp, &[&["dotfiles", "track", "~/rc"], flags].concat());

        assert_eq!(run.code, Some(USAGE), "{}", shown(&run));
        for command in [
            "`selfie dotfiles track <file> --package <package>",
            "`selfie dotfiles track <file> --name <name>",
        ] {
            let named = format!("{command}{flag}`");
            assert!(run.stderr.contains(&named), "{named}: {}", shown(&run));
        }
    }
}

// `--mode` and `--no-mode` win over the file's mode, and the copy follows the entry.
#[test]
fn the_flags_override_the_detected_mode() {
    for (on_disk, flags, written, copied) in [
        (0o644, &["--mode", "600"][..], Some("0600"), 0o600),
        (0o600, &["--mode", "0644"], Some("0644"), 0o644),
        (0o644, &["--mode", "0755"], Some("0755"), 0o755),
        (0o755, &["--mode", "0644"], Some("0644"), 0o644),
        (0o600, &["--no-mode"], None, 0o600),
        (0o640, &["--no-mode"], None, 0o644),
    ] {
        for (command, spec, copy) in COMMANDS {
            let case = format!("{on_disk:o}, {flags:?}, {command:?}");
            let temp = sandbox(on_disk);

            let run = run_sandboxed_under_umask(&temp, "022", &[command, flags].concat());

            assert_wrote(&run, &temp.path().join(spec), on_disk, written, &case);
            assert_eq!(mode_of(&temp.path().join(copy)), copied, "{case}");
            // Track leaves the file itself alone.
            assert_eq!(mode_of(&temp.path().join("rc")), on_disk, "{case}");
            let drifted = written.is_some_and(|mode| mode != format!("{on_disk:04o}"));
            let drift = run_sandboxed(&temp, &["dotfiles", "drift"]);
            let expected = if drifted { FOUND } else { CLEAN };
            assert_eq!(drift.code, Some(expected), "{case}: {}", shown(&drift));
        }
    }
}

#[test]
fn a_mode_that_is_not_one_and_both_flags_at_once_are_refused() {
    for (flags, said) in [
        (&["--mode", "0800"][..], "not three or four octal digits"),
        (&["--mode", "4755"], "sets the setuid, setgid or sticky bit"),
        (&["--mode", "0600", "--no-mode"], "cannot be used with"),
    ] {
        for (command, spec, copy) in COMMANDS {
            let temp = sandbox(0o644);
            let before = fs::read(temp.path().join(spec)).ok();

            let run = run_sandboxed(&temp, &[command, flags].concat());

            assert_eq!(run.code, Some(USAGE), "{}", shown(&run));
            assert!(run.stderr.contains(said), "{}", shown(&run));
            assert_eq!(fs::read(temp.path().join(spec)).ok(), before);
            assert!(!temp.path().join(copy).exists());
        }
    }
}

// An entry that is there keeps its mode, so asking for another one fails.
#[test]
fn tracking_again_does_not_change_the_mode() {
    let temp = sandbox(0o600);
    let first = ["dotfiles", "track", "~/rc", "--package", "app"];
    assert_eq!(run_sandboxed(&temp, &first).code, Some(CLEAN));
    let spec = temp.path().join("packages/app.yml");
    let before = fs::read(&spec).unwrap();

    for track in [&first[..], &["dotfiles", "track", "~/rc"]] {
        for flags in [&[][..], &["--mode", "0600"]] {
            let run = run_sandboxed(&temp, &[track, flags].concat());
            assert_eq!(run.code, Some(CLEAN), "{flags:?}: {}", shown(&run));
            let said = "Already tracking '~/rc' in spec 'app' with mode 0600";
            assert!(shown(&run).contains(said), "{}", shown(&run));
        }
        for flags in [&["--mode", "0644"][..], &["--no-mode"]] {
            let run = run_sandboxed(&temp, &[track, flags].concat());
            assert_eq!(run.code, Some(FAILED), "{flags:?}: {}", shown(&run));
            let said = "'~/rc' is already tracked with mode 0600, and tracking it again does not \
                        change its entry. Edit the entry's `mode` in ";
            assert!(run.stderr.contains(said), "{}", shown(&run));
        }
    }
    assert_eq!(fs::read(&spec).unwrap(), before);
}

// The entry the current environment deploys is the one a flag is compared with, not the
// shared entry it overrides.
#[test]
fn track_answers_with_the_mode_of_this_environments_entry() {
    let temp = sandbox(0o600);
    fs::write(
        temp.path().join("packages/app.yml"),
        format!(
            "name: app\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n    dotfiles:\n      \
             - source: app/rc\n        target: ~/rc\n        mode: \"0600\"\ndotfiles:\n  \
             - source: app/rc\n    target: ~/rc\n    mode: \"0644\"\n"
        ),
    )
    .unwrap();

    for (mode, code) in [("0600", CLEAN), ("0644", FAILED)] {
        let run = run_sandboxed(&temp, &["dotfiles", "track", "~/rc", "--mode", mode]);
        assert_eq!(run.code, Some(code), "{mode}: {}", shown(&run));
        assert!(shown(&run).contains("with mode 0600"), "{}", shown(&run));
    }
}
