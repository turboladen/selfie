// `package install --deploy-dotfiles`, run as a user runs it. How the packages
// and targets are picked is tested in the library.

pub mod common;

use std::fs;

use common::{
    CLEAN, FAILED, SELFIE_ENV, USAGE, run_sandboxed, run_sandboxed_with_env, sandboxed_std_command,
    setup_test_config_with_state_directory, shown,
};
use tempfile::TempDir;

const FLAG: &str = "--deploy-dotfiles";

// Write a package that installs by touching a file its check looks for, needs
// `needs`, and deploys `~/.<name>rc`.
fn write(home: &TempDir, name: &str, install: &str, needs: &str) {
    let packages = home.path().join("packages");
    fs::create_dir_all(&packages).unwrap();
    fs::write(packages.join(format!("{name}rc")), "from the repo\n").unwrap();
    fs::write(
        packages.join(format!("{name}.yml")),
        format!(
            "name: {name}\nenvironments:\n  {SELFIE_ENV}:\n    install: \"{install}\"\n    \
             check: \"test -e {name}.ok\"\n    dependencies: [{needs}]\n\
             dotfiles:\n  - source: {name}rc\n    target: ~/.{name}rc\n"
        ),
    )
    .unwrap();
}

fn app_and_lib() -> TempDir {
    let home = setup_test_config_with_state_directory();
    write(&home, "lib", "touch lib.ok", "");
    write(&home, "app", "touch app.ok", "lib");
    home
}

fn target(home: &TempDir, name: &str) -> Option<String> {
    fs::read_to_string(home.path().join(format!(".{name}rc"))).ok()
}

// The install is reported in full first, its result included. Then each package's
// rows stand under its name, dependencies first, and a package with nothing to show
// has no line of its own.
#[test]
fn an_install_deploys_its_packages_dotfiles_under_their_names() {
    let home = app_and_lib();

    let out = run_sandboxed(&home, &["package", "install", "app", FLAG]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    assert_eq!(target(&home, "app").as_deref(), Some("from the repo\n"));
    assert_eq!(target(&home, "lib").as_deref(), Some("from the repo\n"));
    let plain = run_sandboxed(&app_and_lib(), &["package", "install", "app"]);
    assert!(out.stdout.starts_with(&plain.stdout), "{}", out.stdout);
    assert!(
        plain.stdout.contains("completed successfully"),
        "{}",
        plain.stdout
    );
    let order: Vec<_> = [
        "Dotfiles of lib:",
        "/.librc",
        "Dotfiles of app:",
        "/.apprc",
        "Dotfiles deployed",
    ]
    .iter()
    .map(|text| {
        out.stdout
            .find(text)
            .unwrap_or_else(|| panic!("{text}: {out:?}"))
    })
    .collect();
    assert!(order.is_sorted(), "{}", out.stdout);

    let again = run_sandboxed(&home, &["package", "install", "app", FLAG]);
    assert_eq!(again.code, Some(CLEAN), "{}", shown(&again));
    assert!(!shown(&again).contains("Dotfiles of"), "{}", shown(&again));
}

#[test]
fn an_install_without_the_flag_deploys_nothing() {
    let home = app_and_lib();

    let out = run_sandboxed(&home, &["package", "install", "app"]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    assert_eq!(target(&home, "app"), None);
    assert!(!shown(&out).contains("otfiles"), "{}", shown(&out));
}

// With no terminal the conflicts stay, the run is clean, and the advice names a
// command the user can run for each package that had one: an install takes no
// `--yes`, and a deploy without a name would reach packages outside the run.
#[test]
fn a_conflict_with_no_terminal_is_left_and_reported() {
    let home = app_and_lib();
    write(&home, "clean", "touch clean.ok", "app");
    let lib = home.path().join("packages/lib.yml");
    let two = fs::read_to_string(&lib).unwrap() + "  - source: librc\n    target: ~/.lib2rc\n";
    fs::write(lib, two).unwrap();
    for name in ["lib", "lib2", "app"] {
        fs::write(home.path().join(format!(".{name}rc")), "mine\n").unwrap();
    }

    let out = run_sandboxed(&home, &["package", "install", "clean", FLAG]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    assert_eq!(target(&home, "lib").as_deref(), Some("mine\n"));
    assert_eq!(target(&home, "clean").as_deref(), Some("from the repo\n"));
    assert!(out.stdout.contains("+from the repo"), "{}", out.stdout);
    let advice: Vec<&str> = out
        .stderr
        .lines()
        .filter_map(|line| line.split_once("Suggestion: "))
        .map(|(_, advice)| advice)
        .collect();
    assert_eq!(
        advice,
        [
            "2 conflicts were left as they are with no terminal to ask on. \
             Settle them in a terminal with: selfie dotfiles deploy lib",
            "1 conflict was left as it is with no terminal to ask on. \
             Settle it in a terminal with: selfie dotfiles deploy app",
        ],
        "{}",
        shown(&out)
    );
    assert!(!shown(&out).contains("--yes"), "{}", shown(&out));
}

// Run the command `stdout` offers for the hidden diff of `lib`, whose other target
// `~/.lib2rc` is absent, and check that it shows that diff and deploys nothing.
fn follow_the_hint(home: &TempDir, stdout: &str) {
    let command = stdout
        .lines()
        .find_map(|line| line.strip_prefix("  show the diff with: selfie "))
        .unwrap_or_else(|| panic!("no command: {stdout}"));
    assert_eq!(
        command,
        "dotfiles deploy --dry-run --show-private-diffs lib"
    );

    let words: Vec<&str> = command.split(' ').collect();
    let diffs = run_sandboxed(home, &words);

    assert!(diffs.stdout.contains("-mine lib"), "{}", shown(&diffs));
    assert!(!shown(&diffs).contains("mine other"), "{}", shown(&diffs));
    assert_eq!(target(home, "lib2"), None, "{}", shown(&diffs));
    assert_eq!(target(home, "lib").as_deref(), Some("mine lib\n"));
}

// The hidden diff of a private entry names the command that shows it, since an
// install takes no `--show-private-diffs`. The command shows that package's private
// files and no other's, and writes nothing.
#[test]
fn a_private_conflict_names_the_command_that_shows_its_diff() {
    let home = app_and_lib();
    write(&home, "other", "touch other.ok", "");
    for name in ["lib", "other"] {
        let spec = home.path().join(format!("packages/{name}.yml"));
        let private = fs::read_to_string(&spec).unwrap() + "    mode: \"0600\"\n";
        fs::write(spec, private).unwrap();
        fs::write(
            home.path().join(format!(".{name}rc")),
            format!("mine {name}\n"),
        )
        .unwrap();
    }
    let lib = home.path().join("packages/lib.yml");
    let two = fs::read_to_string(&lib).unwrap() + "  - source: librc\n    target: ~/.lib2rc\n";
    fs::write(lib, two).unwrap();

    let out = run_sandboxed(&home, &["package", "install", "app", FLAG]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    assert!(!shown(&out).contains("mine"), "{}", shown(&out));
    fs::remove_file(home.path().join(".lib2rc")).unwrap();
    follow_the_hint(&home, &out.stdout);
}

// A dry run asks about nothing and leaves nothing unsettled, so it offers a way to
// look at the diff and no command that writes.
#[test]
fn a_dry_run_offers_no_command_that_writes() {
    let home = app_and_lib();
    let spec = home.path().join("packages/lib.yml");
    let entries = fs::read_to_string(&spec).unwrap()
        + "    mode: \"0600\"\n  - source: librc\n    target: ~/.lib2rc\n";
    fs::write(spec, entries).unwrap();
    fs::write(home.path().join(".librc"), "mine lib\n").unwrap();

    let out = run_sandboxed(&home, &["package", "install", "--all", "--dry-run", FLAG]);

    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    let offered: Vec<_> = out
        .stdout
        .lines()
        .chain(out.stderr.lines())
        .filter(|line| line.contains("selfie dotfiles deploy"))
        .collect();
    assert_eq!(offered.len(), 1, "{}", shown(&out));
    assert!(!out.stderr.contains("Suggestion"), "{}", shown(&out));
    follow_the_hint(&home, &out.stdout);
}

#[test]
fn a_failed_install_deploys_the_rest_and_names_what_it_left_out() {
    let home = app_and_lib();
    write(&home, "bad", "false", "");
    write(&home, "app", "touch app.ok", "lib, bad");

    let out = run_sandboxed(&home, &["package", "install", "app", FLAG]);

    assert_eq!(out.code, Some(FAILED), "{}", shown(&out));
    assert_eq!(target(&home, "lib").as_deref(), Some("from the repo\n"));
    assert_eq!(target(&home, "app"), None);
    assert!(
        out.stderr.contains(
            "Dotfiles not deployed for packages this run neither installed nor found installed: app, bad. \
             Install and deploy again with: selfie package install --deploy-dotfiles app"
        ),
        "{}",
        out.stderr
    );
}

// `--all` repeats each post-install note once the deploy is over, after its result
// and the advice for a conflict. One package's note prints once, as it installs.
#[test]
fn the_notes_are_repeated_after_everything_the_deploy_says() {
    // One file takes both streams, so their lines keep the order they printed in.
    let interleaved = |what: &str| {
        let home = app_and_lib();
        let spec = home.path().join("packages/app.yml");
        let noted = fs::read_to_string(&spec).unwrap() + "post_install_note: Restart the shell\n";
        fs::write(spec, noted).unwrap();
        fs::write(home.path().join(".librc"), "mine\n").unwrap();
        let log = home.path().join("log");
        let file = fs::File::create(&log).unwrap();
        let status = sandboxed_std_command(&home)
            .args(["package", "install", what, FLAG])
            .stdin(std::process::Stdio::null())
            .stdout(file.try_clone().unwrap())
            .stderr(file)
            .status()
            .unwrap();
        let log = fs::read_to_string(log).unwrap();
        assert_eq!(status.code(), Some(CLEAN), "{log}");
        log
    };

    let log = interleaved("--all");
    assert_eq!(log.matches("Restart the shell").count(), 2, "{log}");
    let order: Vec<_> = [
        "Installed 2 packages",
        "Dotfiles deployed in",
        "Suggestion: ",
        "app: Restart the shell",
    ]
    .iter()
    .map(|text| log.find(text).unwrap_or_else(|| panic!("{text}: {log}")))
    .collect();
    assert!(order.is_sorted(), "{log}");

    let log = interleaved("app");
    assert_eq!(log.matches("Restart the shell").count(), 1, "{log}");
}

// The help for a spec with no entry here is the one a plain install gives, and
// the package is still named as left out.
#[test]
fn an_environment_error_keeps_its_help() {
    let home = app_and_lib();
    fs::write(
        home.path().join("packages/other.yml"),
        "name: other\nenvironments:\n  elsewhere:\n    install: \"true\"\ndotfiles:\n  - source: librc\n    target: ~/.otherrc\n",
    )
    .unwrap();

    let plain = run_sandboxed(&home, &["package", "install", "other"]);
    let out = run_sandboxed(&home, &["package", "install", "other", FLAG]);

    assert_eq!(out.code, Some(FAILED), "{}", shown(&out));
    assert!(plain.stderr.contains("Available environments"), "{plain:?}");
    assert!(out.stderr.starts_with(&plain.stderr), "{}", out.stderr);
    assert!(
        out.stderr.contains("found installed: other"),
        "{}",
        out.stderr
    );
    assert_eq!(target(&home, "other"), None);
    // Not marked as a deploy that went well.
    assert!(out.stdout.contains("ℹ No dotfiles deployed"), "{out:?}");
}

#[test]
fn a_refused_entry_fails_the_run() {
    let home = app_and_lib();
    fs::remove_file(home.path().join("packages/librc")).unwrap();

    let out = run_sandboxed(&home, &["package", "install", "app", FLAG]);

    assert_eq!(out.code, Some(FAILED), "{}", shown(&out));
    assert!(out.stderr.contains("Dotfiles of lib:"), "{}", out.stderr);
    assert_eq!(target(&home, "app").as_deref(), Some("from the repo\n"));
}

// `--all` covers a package that was installed before the run, and names one
// with no check with the command that deploys it. The preview writes nothing.
#[test]
fn installing_all_deploys_every_installed_package() {
    let home = app_and_lib();
    fs::write(home.path().join("packages/lib.ok"), "").unwrap();
    fs::write(
        home.path().join("packages/left.yml"),
        format!(
            "name: left\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n\
             dotfiles:\n  - source: librc\n    target: ~/.leftrc\n"
        ),
    )
    .unwrap();

    let preview = run_sandboxed(&home, &["package", "install", "--all", "--dry-run", FLAG]);
    assert_eq!(preview.code, Some(CLEAN), "{}", shown(&preview));
    assert!(
        preview.stdout.contains("Would install 1 package"),
        "{preview:?}"
    );
    assert_eq!(
        preview.stdout.matches("would deploy ").count(),
        2,
        "{preview:?}"
    );
    assert_eq!(target(&home, "lib"), None);
    assert!(!home.path().join("packages/app.ok").exists());

    let out = run_sandboxed(&home, &["package", "install", "--all", FLAG]);
    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    assert!(target(&home, "lib").is_some() && target(&home, "app").is_some());
    assert!(
        out.stderr.contains(
            "Dotfiles of left not deployed: it has no check command, so selfie cannot tell \
             whether it is installed. Deploy them with: selfie dotfiles deploy left"
        ),
        "{}",
        out.stderr
    );
}

// Refused before the install, unless `--allow-sudo` says the user meant it. A
// plain install is never refused.
#[test]
fn under_sudo_the_flag_is_refused_before_anything_installs() {
    let home = app_and_lib();
    let sudo = [("SUDO_UID", "0")];

    for args in [
        ["package", "install", "app", FLAG],
        ["package", "install", "--all", FLAG],
    ] {
        let out = run_sandboxed_with_env(&home, &args, &sudo);
        assert_eq!(out.code, Some(FAILED), "{}", shown(&out));
        assert!(out.stderr.contains("Refusing to run under sudo"), "{out:?}");
        assert!(!home.path().join("packages/lib.ok").exists());
    }

    let args = ["--allow-sudo", "package", "install", "app", FLAG];
    let out = run_sandboxed_with_env(&home, &args, &sudo);
    assert_eq!(out.code, Some(CLEAN), "{}", shown(&out));
    assert!(target(&home, "app").is_some());
}

#[test]
fn the_flag_does_not_open_a_dry_run_of_one_package() {
    let home = app_and_lib();

    let out = run_sandboxed(&home, &["package", "install", "app", "--dry-run", FLAG]);

    assert_eq!(out.code, Some(USAGE), "{}", shown(&out));
}

// With the package directory unreadable after the install, the run fails and says so,
// where the same install without the flag is clean.
#[test]
fn specs_that_cannot_be_read_after_the_install_fail_the_run() {
    use std::os::unix::fs::PermissionsExt as _;

    let home = setup_test_config_with_state_directory();
    let packages = home.path().join("packages");
    fs::create_dir_all(&packages).unwrap();
    // It has no check, so the run leaves it out and the install half is clean.
    fs::write(
        packages.join("unchecked.yml"),
        format!("name: unchecked\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
    )
    .unwrap();
    // Its check makes the directory unlistable once the scan has read it.
    fs::write(
        packages.join("old.yml"),
        format!(
            "name: old\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n    \
             check: \"chmod 300 .\"\n"
        ),
    )
    .unwrap();

    let plain = run_sandboxed(&home, &["package", "install", "--all"]);
    let open = || fs::set_permissions(&packages, fs::Permissions::from_mode(0o700)).unwrap();
    open();
    let out = run_sandboxed(&home, &["package", "install", "--all", FLAG]);
    open();

    assert_eq!(plain.code, Some(CLEAN), "{}", shown(&plain));
    assert_eq!(out.code, Some(FAILED), "{}", shown(&out));
    assert!(
        out.stderr.contains("could not be listed"),
        "{}",
        shown(&out)
    );
}
