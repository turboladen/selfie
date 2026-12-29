//! These tests check which directory each command actually reads when a flag
//! and the configuration file disagree.
//!
//! The unit tests over `resolve_config` prove that function applies its
//! overrides. They would all still pass if nothing downstream ever received the
//! result, so these drive the real binary instead and assert on what it printed
//! or wrote.
//!
//! Every test runs under `sandboxed_command`, which is also what makes them
//! safe: without it they would read the developer's own config and write their
//! own home directory.

pub mod common;

use std::{fs, path::Path};

use common::{CLEAN, FAILED, SELFIE_ENV, USAGE, sandboxed_command};
use predicates::prelude::*;
use tempfile::TempDir;

// A fixture with two of everything, so an applied override and an ignored one
// look different. One package directory named in the config file and one
// reachable only through `-p`; one dotfiles directory found by the sibling
// default and one reachable only through `--dotfiles-directory`.
fn fixture() -> TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();

    for dir in [
        ".config/selfie",
        "config-packages/sentinel",
        "flag-packages",
        "dotfiles",
        "flag-dotfiles",
        "flag-state",
        "config-dotfiles",
        "config-state",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }

    fs::write(
        root.join(".config/selfie/config.yaml"),
        format!(
            "environment: {SELFIE_ENV}\npackage_directory: {}\n",
            root.join("config-packages").display()
        ),
    )
    .unwrap();

    write_package(
        root,
        "config-packages/from-config-pkg.yaml",
        "from-config-pkg",
    );
    write_package(root, "flag-packages/from-flag-pkg.yaml", "from-flag-pkg");

    // The `~` target is the one thing no path flag redirects, so the fixture
    // always carries one.
    fs::write(root.join("config-packages/sentinel/file.txt"), "sentinel\n").unwrap();
    write_dotfile_package(
        root,
        "config-packages/sentinel-pkg.yaml",
        "sentinel-pkg",
        "sentinel/file.txt",
        "~/sentinel-target",
    );

    fs::write(root.join("dotfiles/default-src.txt"), "default\n").unwrap();
    write_dotfile_package(
        root,
        "dotfiles/default-dotfile.yaml",
        "default-dotfile",
        "default-src.txt",
        "~/default-dotfile-target",
    );

    fs::write(root.join("flag-dotfiles/flagged-src.txt"), "flagged\n").unwrap();
    write_dotfile_package(
        root,
        "flag-dotfiles/flagged-dotfile.yaml",
        "flagged-dotfile",
        "flagged-src.txt",
        "~/flagged-dotfile-target",
    );

    fs::write(root.join("config-dotfiles/config-src.txt"), "from config\n").unwrap();
    write_dotfile_package(
        root,
        "config-dotfiles/config-dotfile.yaml",
        "config-dotfile",
        "config-src.txt",
        "~/config-dotfile-target",
    );

    temp
}

// The same fixture with both optional directories named in the config file.
//
// Without it, the flag tests for `--dotfiles-directory` and `--state-directory`
// only prove the flag beats a *derived default*: the file states no opinion on
// either field, so "the flag won" and "the file won" produce the same directory
// and neither test can tell them apart. This is the axis those two flags have to
// vary along.
fn fixture_naming_both_directories_in_the_config_file() -> TempDir {
    let temp = fixture();
    let root = temp.path();

    let config = root.join(".config/selfie/config.yaml");
    let mut yaml = fs::read_to_string(&config).unwrap();
    yaml.push_str(&format!(
        "dotfiles_directory: {}\nstate_directory: {}\n",
        root.join("config-dotfiles").display(),
        root.join("config-state").display()
    ));
    fs::write(&config, yaml).unwrap();

    temp
}

// `true` rather than anything observable: the sandbox does not sandbox
// execution, so whatever goes here runs for real on the machine under test.
fn package_yaml(name: &str) -> String {
    format!("name: {name}\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n")
}

fn write_package(root: &Path, path: &str, name: &str) {
    fs::write(root.join(path), package_yaml(name)).unwrap();
}

fn write_dotfile_package(root: &Path, path: &str, name: &str, source: &str, target: &str) {
    fs::write(
        root.join(path),
        format!(
            "{}dotfiles:\n  - source: {source}\n    target: {target}\n",
            package_yaml(name)
        ),
    )
    .unwrap();
}

#[test]
fn the_package_directory_flag_beats_the_config_file() {
    let temp = fixture();

    sandboxed_command(&temp)
        .arg("-p")
        .arg(temp.path().join("flag-packages"))
        .args(["package", "list"])
        .assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("from-flag-pkg"))
        .stdout(predicate::str::contains("from-config-pkg").not());
}

// The flag is global, so clap accepts it on either side of the subcommand. A
// user who puts it on the right and gets the config file's directory has no way
// to tell that from the flag being ignored altogether.
#[test]
fn the_package_directory_flag_works_after_the_subcommand() {
    let temp = fixture();

    sandboxed_command(&temp)
        .args(["package", "list", "-p"])
        .arg(temp.path().join("flag-packages"))
        .assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("from-flag-pkg"))
        .stdout(predicate::str::contains("from-config-pkg").not());
}

// The control. Without it the two tests above could pass on a build that reads
// the flag directory unconditionally and never consults the config file at all.
#[test]
fn without_a_flag_the_config_files_package_directory_decides() {
    let temp = fixture();

    sandboxed_command(&temp)
        .args(["package", "list"])
        .assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("from-config-pkg"))
        .stdout(predicate::str::contains("from-flag-pkg").not());
}

// A file may carry only some settings and leave the rest to flags.
#[test]
fn a_partial_config_file_takes_the_rest_from_flags() {
    let temp = fixture();
    fs::write(
        temp.path().join(".config/selfie/config.yaml"),
        "cli:\n  verbose: false\n",
    )
    .unwrap();

    sandboxed_command(&temp)
        .args(["--environment", SELFIE_ENV, "-p"])
        .arg(temp.path().join("flag-packages"))
        .args(["package", "list"])
        .assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("from-flag-pkg"));
}

// Its control: with nothing to fill the gap, the run names both settings, the
// file and the flag for each.
#[test]
fn a_partial_config_file_without_flags_names_both_settings() {
    let temp = fixture();
    let config = temp.path().join(".config/selfie/config.yaml");
    fs::write(&config, "cli:\n  verbose: false\n").unwrap();

    sandboxed_command(&temp)
        .args(["package", "list"])
        .assert()
        .code(FAILED)
        .stderr(predicate::str::contains(config.display().to_string()))
        .stderr(predicate::str::contains("`environment:` (--environment)"))
        .stderr(predicate::str::contains(
            "`package_directory:` (--package-directory)",
        ))
        .stderr(predicate::str::contains("No configuration file found").not());
}

// A misspelled key is reported before the refusal it leads to, since it is
// likely the setting the run is missing.
#[test]
fn a_misspelled_required_key_is_named_before_the_refusal() {
    let temp = fixture();
    fs::write(
        temp.path().join(".config/selfie/config.yaml"),
        format!(
            "envronment: {SELFIE_ENV}\npackage_directory: {}\n",
            temp.path().join("config-packages").display()
        ),
    )
    .unwrap();

    sandboxed_command(&temp)
        .args(["package", "list"])
        .assert()
        .code(FAILED)
        .stderr(predicate::str::contains(
            "`envronment` is not a recognized setting",
        ))
        .stderr(predicate::str::contains("`environment:` (--environment)"));
}

// An empty flag counts as not given, so the file's value stands. Taken as given,
// `--environment ''` would match no package and list nothing as relevant.
#[test]
fn an_empty_environment_flag_keeps_the_files_value() {
    let temp = fixture();

    sandboxed_command(&temp)
        .args(["--environment", "", "package", "list"])
        .assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("from-config-pkg"));
}

// The path flags never deliver an empty value: the argument parser refuses one
// before selfie sees it, unlike `--environment`.
#[test]
fn an_empty_package_directory_flag_is_refused_by_the_parser() {
    let temp = fixture();

    sandboxed_command(&temp)
        .args(["-p", "", "package", "list"])
        .assert()
        .code(USAGE)
        .stderr(predicate::str::contains("a value is required"));
}

#[test]
fn the_dotfiles_directory_flag_beats_the_sibling_default() {
    let temp = fixture();

    sandboxed_command(&temp)
        .arg("--dotfiles-directory")
        .arg(temp.path().join("flag-dotfiles"))
        .args(["dotfiles", "list"])
        .assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("flagged-src.txt"))
        .stdout(predicate::str::contains("default-src.txt").not());
}

// Asserts on names, not on emptiness: a dotfiles directory that does not exist
// is dropped without any message, so an empty listing cannot be told apart from
// one the flag redirected correctly.
#[test]
fn without_a_flag_the_sibling_dotfiles_directory_decides() {
    let temp = fixture();

    sandboxed_command(&temp)
        .args(["dotfiles", "list"])
        .assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("default-src.txt"))
        .stdout(predicate::str::contains("flagged-src.txt").not());
}

// The pair above only pits the flag against a derived default. This pits it
// against a directory the file names outright, which is the case the flag exists
// for and the one a wrong-way merge would break.
#[test]
fn the_dotfiles_directory_flag_beats_the_config_file() {
    let temp = fixture_naming_both_directories_in_the_config_file();

    sandboxed_command(&temp)
        .arg("--dotfiles-directory")
        .arg(temp.path().join("flag-dotfiles"))
        .args(["dotfiles", "list"])
        .assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("flagged-src.txt"))
        .stdout(predicate::str::contains("config-src.txt").not());
}

// Its control, and the proof that the file's own value is reachable — without
// it, the test above could pass on a build that ignores the file entirely.
// Asserting the sibling default is absent too pins the second half of the order.
#[test]
fn without_a_flag_the_config_files_dotfiles_directory_decides() {
    let temp = fixture_naming_both_directories_in_the_config_file();

    sandboxed_command(&temp)
        .args(["dotfiles", "list"])
        .assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("config-src.txt"))
        .stdout(predicate::str::contains("flagged-src.txt").not())
        .stdout(predicate::str::contains("default-src.txt").not());
}

// The control the four state tests below share. Each of them is about *where*
// the file landed, so it names the fixture's entry rather than asserting that a
// file exists: any recorded entry writes the file, so existence alone stays
// green when the sentinel's package stopped loading and another entry deployed.
// The entry is named by its key, the target expanded against `home`. The source
// path also appears in the file, as a value, so matching on it would pass a
// state keyed the wrong way round. `home` is canonicalized because the key is:
// `~` expands through a canonicalizing lookup, and on macOS a sandbox minted as
// `/var/...` is written as `/private/var/...`. Without that, the substring
// match passes on the suffix alone.
fn assert_state_records_the_fixture(state_file: &Path, home: &Path) {
    let home = home.canonicalize().unwrap();
    let state = fs::read_to_string(state_file).unwrap_or_else(|e| {
        panic!(
            "deploy state should be readable at {}: {e}",
            state_file.display()
        )
    });
    let key = format!("{}:", home.join("sentinel-target").display());
    assert!(
        state.contains(&key),
        "deploy state at {} should record the fixture's dotfile under its target; got:\n{state}",
        state_file.display()
    );
    assert!(
        !state.contains("sentinel/file.txt:"),
        "deploy state at {} is keyed by source rather than by target; got:\n{state}",
        state_file.display()
    );
}

#[test]
fn the_state_directory_flag_decides_where_deploy_state_lands() {
    let temp = fixture();

    sandboxed_command(&temp)
        .arg("--state-directory")
        .arg(temp.path().join("flag-state"))
        .args(["dotfiles", "deploy", "-y"])
        .assert()
        .code(CLEAN);

    assert_state_records_the_fixture(
        &temp.path().join("flag-state/deploy-state.yml"),
        temp.path(),
    );
    // Paired with the assertion above: on its own, an absent fallback file is
    // also what a run that never reached the state write would leave behind.
    assert!(
        !temp.path().join(".local/state/selfie").exists(),
        "the flag should have kept deploy state out of the home fallback"
    );
}

// The other half of the pair, and the proof that the fallback is reachable at
// all. It also demonstrates why `HOME` has to be part of the sandbox: without
// the flag, deploy state is written under the home directory.
#[test]
fn without_a_flag_deploy_state_lands_under_home() {
    let temp = fixture();

    sandboxed_command(&temp)
        .args(["dotfiles", "deploy", "-y"])
        .assert()
        .code(CLEAN);

    assert_state_records_the_fixture(
        &temp.path().join(".local/state/selfie/deploy-state.yml"),
        temp.path(),
    );
    // The negative half its three siblings each carry: without it the test also
    // passes on a build that writes the state file everywhere it can name.
    assert!(
        !temp.path().join("flag-state/deploy-state.yml").exists(),
        "the fallback should be the only place deploy state was written"
    );
}

// Same axis as the dotfiles pair: the two tests above only pit the flag against
// the home fallback, which a build that ignored `state_directory` in the file
// would also satisfy.
#[test]
fn the_state_directory_flag_beats_the_config_file() {
    let temp = fixture_naming_both_directories_in_the_config_file();

    sandboxed_command(&temp)
        .arg("--state-directory")
        .arg(temp.path().join("flag-state"))
        .args(["dotfiles", "deploy", "-y"])
        .assert()
        .code(CLEAN);

    assert_state_records_the_fixture(
        &temp.path().join("flag-state/deploy-state.yml"),
        temp.path(),
    );
    assert!(
        !temp.path().join("config-state/deploy-state.yml").exists(),
        "the flag should have kept deploy state out of the file's directory"
    );
}

// A state directory selfie is told to use is selfie's to create, by flag exactly as
// by config file. The run creates it and records the deploy in it.
#[test]
fn a_state_directory_flag_naming_a_missing_directory_creates_it() {
    let temp = fixture();
    let missing = temp.path().join("no-such-state");

    sandboxed_command(&temp)
        .arg("--state-directory")
        .arg(&missing)
        .args(["dotfiles", "deploy", "-y"])
        .assert()
        .code(CLEAN);

    assert_state_records_the_fixture(&missing.join("deploy-state.yml"), temp.path());
}

// What a flag cannot make selfie do: put its state where a file already is. Named
// in the refusal, and the deploy does not happen, because a run that cannot record
// what it did must not do it.
#[test]
fn a_state_directory_flag_naming_a_file_is_refused() {
    let temp = fixture();
    let occupied = temp.path().join("a-file-not-a-directory");
    std::fs::write(&occupied, "not a directory").unwrap();

    sandboxed_command(&temp)
        .arg("--state-directory")
        .arg(&occupied)
        .args(["dotfiles", "deploy", "-y"])
        .assert()
        .code(FAILED)
        .stderr(predicate::str::contains(occupied.to_str().unwrap()))
        .stderr(predicate::str::contains("is a regular file"));

    assert!(
        !temp.path().join("sentinel-target").exists(),
        "a dotfile was deployed by a run that could not record it"
    );
}

// A `~` in a flag value is expanded as it is in the file. No shell expands the
// `~` after `=`, so taken as written it would name `./~/state` under the working
// directory.
#[test]
fn a_tilde_state_directory_flag_lands_under_home() {
    let temp = fixture();

    sandboxed_command(&temp)
        .current_dir(temp.path())
        .args(["--state-directory=~/state", "dotfiles", "deploy", "-y"])
        .assert()
        .code(CLEAN);

    assert_state_records_the_fixture(&temp.path().join("state/deploy-state.yml"), temp.path());
    assert!(
        !temp.path().join("~").exists(),
        "a directory literally named `~` was created in the working directory"
    );
}

// `~name` is another user's home, which selfie does not look up, so it stays
// relative and is refused as one. It is not taken from the working directory,
// which would create `./~nosuchuser`.
#[test]
fn a_tilde_user_state_directory_is_refused_and_creates_nothing() {
    let temp = fixture();

    sandboxed_command(&temp)
        .current_dir(temp.path())
        .args([
            "--state-directory=~nosuchuser/state",
            "dotfiles",
            "deploy",
            "-y",
        ])
        .assert()
        .code(FAILED)
        .stderr(predicate::str::contains("~nosuchuser/state"))
        .stderr(predicate::str::contains("not an absolute path"));

    assert!(
        !temp.path().join("~nosuchuser").exists(),
        "a directory named `~nosuchuser` was created in the working directory"
    );
    assert!(
        !temp.path().join("sentinel-target").exists(),
        "a dotfile was deployed by a run that could not record it"
    );
}

// Whitespace names no directory, so the flag counts as not given and the
// file's value stands, as it does for `--environment`.
#[test]
fn a_whitespace_package_directory_flag_keeps_the_files_value() {
    let temp = fixture();

    sandboxed_command(&temp)
        .current_dir(temp.path())
        .args(["-p", " ", "package", "list"])
        .assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("from-config-pkg"));
}

// A relative path flag is taken from the working directory, as any command's
// path argument is.
#[test]
fn a_relative_package_directory_flag_is_taken_from_the_working_directory() {
    let temp = fixture();

    sandboxed_command(&temp)
        .current_dir(temp.path())
        .args(["-p", "flag-packages", "package", "list"])
        .assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("from-flag-pkg"));
}

// A relative state directory would move with the working directory. Made
// absolute when it is given, it cannot.
#[test]
fn a_relative_state_directory_flag_is_taken_from_the_working_directory() {
    let temp = fixture();

    sandboxed_command(&temp)
        .current_dir(temp.path())
        .args(["--state-directory", "rel-state", "dotfiles", "deploy", "-y"])
        .assert()
        .code(CLEAN);

    assert_state_records_the_fixture(&temp.path().join("rel-state/deploy-state.yml"), temp.path());
}

#[test]
fn without_a_flag_the_config_files_state_directory_decides() {
    let temp = fixture_naming_both_directories_in_the_config_file();

    sandboxed_command(&temp)
        .args(["dotfiles", "deploy", "-y"])
        .assert()
        .code(CLEAN);

    assert_state_records_the_fixture(
        &temp.path().join("config-state/deploy-state.yml"),
        temp.path(),
    );
    assert!(
        !temp.path().join(".local/state/selfie").exists(),
        "the file's directory should have kept deploy state out of the home fallback"
    );
}

// No path flag redirects a `~` dotfile target; only `HOME` does. This is the
// property the whole sandbox rests on, so it gets its own test rather than
// being assumed by the others.
#[test]
fn a_tilde_target_is_written_under_the_sandboxed_home() {
    let temp = fixture();

    sandboxed_command(&temp)
        .arg("--state-directory")
        .arg(temp.path().join("flag-state"))
        .args(["dotfiles", "deploy", "-y"])
        .assert()
        .code(CLEAN);

    let target = temp.path().join("sentinel-target");
    assert!(
        target.exists(),
        "a ~ target should resolve against the sandboxed HOME"
    );
    assert_eq!(fs::read_to_string(target).unwrap(), "sentinel\n");
}

// Deliberate, and easy to mistake for a precedence bug: `config validate`
// reloads the file so that a flag cannot mask a problem in what is on disk.
// Anyone using it to confirm their flags took effect is reading the wrong
// answer, which is what this pins.
#[test]
fn config_validate_reports_the_file_not_the_flag() {
    let temp = fixture();

    sandboxed_command(&temp)
        .arg("-p")
        .arg(temp.path().join("flag-packages"))
        .args(["config", "validate"])
        .assert()
        .code(CLEAN)
        .stdout(predicate::str::contains("config-packages"))
        .stdout(predicate::str::contains("flag-packages").not());
}

// A package directory that is not absolute once its `~` is expanded would be read
// from the current directory, so the run is refused before any spec is read. The
// start directory holds a spec at the path the setting names, and at the path a
// relative HOME would expand `~/pkgs` to, so a run that read either would list
// it. `~` cannot expand when HOME names a directory that does not exist or is
// relative; an unset HOME falls back to the user database, so it is not a case.
#[test]
fn a_package_directory_that_is_not_absolute_is_refused_before_anything_is_read() {
    // A `~` that cannot be expanded says why; the rest ask for an absolute path.
    let not_absolute = "is not an absolute path";
    let cases = [
        (
            "~/pkgs",
            Some("missing"),
            "cannot be expanded: IO error: {root}/no-such-home: No such file or directory",
        ),
        (
            "~/pkgs",
            Some("~"),
            "cannot be expanded: Home directory '~' is not an absolute path",
        ),
        (
            "~/pkgs",
            Some("h"),
            "cannot be expanded: Home directory 'h' is not an absolute path",
        ),
        ("~~/pkgs", None, not_absolute),
        ("pkgs", None, not_absolute),
    ];
    for (setting, home, why) in cases {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join(".config/selfie")).unwrap();
        fs::write(
            root.join(".config/selfie/config.yaml"),
            format!("environment: {SELFIE_ENV}\npackage_directory: \"{setting}\"\n"),
        )
        .unwrap();
        let start = root.join("start");
        for stray in [start.join(setting), start.join("h/pkgs")] {
            fs::create_dir_all(&stray).unwrap();
            fs::write(
                stray.join("stray.yaml"),
                format!("name: stray\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
            )
            .unwrap();
        }

        let mut command = sandboxed_command(&temp);
        match home {
            Some("missing") => command.env("HOME", root.join("no-such-home")),
            Some(relative) => command.env("HOME", relative),
            None => &mut command,
        };
        let output = command
            .current_dir(&start)
            .args(["spec", "list"])
            .output()
            .unwrap();

        let case = format!("{setting} with HOME {home:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(FAILED), "{case}: {stderr}");
        assert!(
            stderr.contains(&format!(
                "The configuration file {} cannot be used: package_directory '{setting}' {}",
                root.join(".config/selfie/config.yaml").display(),
                why.replace("{root}", &root.display().to_string())
            )),
            "{case}: {stderr}"
        );
        assert!(!stdout.contains("stray"), "{case}: {stdout}");
        assert!(!stderr.contains("stray"), "{case}: {stderr}");
    }
}

// A flag is held to the same rule as the file, and the refusal names the flag
// the value came from rather than the file, which may name a usable directory.
#[test]
fn a_flag_that_is_not_absolute_is_refused_naming_the_flag() {
    for (flag, key) in [
        ("--package-directory", "package_directory"),
        ("--dotfiles-directory", "dotfiles_directory"),
        ("--state-directory", "state_directory"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join(".config/selfie")).unwrap();
        fs::create_dir_all(root.join("packages")).unwrap();
        fs::write(
            root.join(".config/selfie/config.yaml"),
            format!(
                "environment: {SELFIE_ENV}\npackage_directory: {}\n",
                root.join("packages").display()
            ),
        )
        .unwrap();

        let output = sandboxed_command(&temp)
            .env("HOME", "relative-home")
            .current_dir(root)
            .args([&format!("{flag}=~/flagged"), "spec", "list"])
            .output()
            .unwrap();

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(FAILED), "{flag}: {stderr}");
        assert!(
            stderr.contains(&format!(
                "The {flag} flag cannot be used: {key} '~/flagged' cannot be expanded: Home \
                 directory 'relative-home' is not an absolute path"
            )),
            "{flag}: {stderr}"
        );
    }
}

// A `~/` target under a HOME that is not absolute is refused naming HOME's value,
// by every command that would act on the target. The last case is a target a spec
// already tracks, which the CLI answers itself.
#[test]
fn a_tilde_target_under_a_relative_home_is_refused_naming_home() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join(".config/selfie")).unwrap();
    fs::create_dir_all(root.join("packages")).unwrap();
    fs::create_dir_all(root.join("dotfiles")).unwrap();
    fs::write(
        root.join(".config/selfie/config.yaml"),
        format!(
            "environment: {SELFIE_ENV}\npackage_directory: {0}/packages\n\
             dotfiles_directory: {0}/dotfiles\nstate_directory: {0}/state\n",
            root.display()
        ),
    )
    .unwrap();
    fs::write(root.join("packages/rc"), "x\n").unwrap();
    fs::write(
        root.join("packages/app.yml"),
        format!(
            "name: app\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n\
             dotfiles:\n  - source: rc\n    target: ~/.apprc\n"
        ),
    )
    .unwrap();

    for args in [
        &["dotfiles", "deploy"][..],
        &["dotfiles", "drift"][..],
        &["dotfiles", "track", "~/.newrc", "--name", "new"][..],
        &["dotfiles", "track", "~/.newrc", "--package", "app"][..],
        &["dotfiles", "track", "~/.apprc"][..],
    ] {
        let output = sandboxed_command(&temp)
            .env("HOME", "h")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();

        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(FAILED), "{args:?}: {text}");
        assert!(
            text.contains(
                "target starts with '~/', which cannot be expanded: Home directory 'h' is not an \
                 absolute path"
            ),
            "{args:?}: {text}"
        );
    }
}

// A dotfiles directory the user set is held to the same rule, and stops every
// command, as the package directory does, even one that reads no standalone
// dotfiles. HOME names a directory that does not exist, so `~` cannot expand.
#[test]
fn a_set_dotfiles_directory_that_is_not_absolute_stops_every_command() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join(".config/selfie")).unwrap();
    fs::create_dir_all(root.join("packages")).unwrap();
    fs::write(
        root.join(".config/selfie/config.yaml"),
        format!(
            "environment: {SELFIE_ENV}\npackage_directory: {}\ndotfiles_directory: \"~/dots\"\n",
            root.join("packages").display()
        ),
    )
    .unwrap();
    let start = root.join("start");
    fs::create_dir_all(start.join("~/dots")).unwrap();

    for args in [&["spec", "list"][..], &["dotfiles", "list"][..]] {
        let output = sandboxed_command(&temp)
            .env("HOME", root.join("no-such-home"))
            .current_dir(&start)
            .args(args)
            .output()
            .unwrap();

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(FAILED), "{args:?}: {stderr}");
        assert!(
            stderr.contains(&format!(
                "dotfiles_directory '~/dots' cannot be expanded: IO error: {}: No such file",
                root.join("no-such-home").display()
            )),
            "{args:?}: {stderr}"
        );
    }
}

// A configuration directory that is not absolute would be searched from the
// current directory, so selfie refuses it before reading a configuration there:
// one under a relative HOME, which a relative XDG_CONFIG_HOME does not replace,
// and a relative SELFIE_CONFIG_DIR. HOME stays set throughout, so nothing falls
// back to the user database and the real home directory.
#[test]
fn a_configuration_directory_that_is_not_absolute_is_refused() {
    let cases = [
        (
            &[("HOME", "h"), ("XDG_CONFIG_HOME", "x")][..],
            "h/.config/selfie",
            "✗ Cannot find the configuration file: Home directory 'h' is not an absolute path",
        ),
        (
            &[("SELFIE_CONFIG_DIR", "cfg")],
            "cfg",
            "✗ Cannot find the configuration file: SELFIE_CONFIG_DIR 'cfg' is not an \
             absolute path",
        ),
    ];
    for (env, stray_config, refusal) in cases {
        let temp = tempfile::tempdir().unwrap();
        let start = temp.path().join("start");
        let stray_packages = start.join("stray-packages");
        fs::create_dir_all(&stray_packages).unwrap();
        fs::write(
            stray_packages.join("stray.yaml"),
            format!("name: stray\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
        )
        .unwrap();
        for directory in [start.join(stray_config), start.join("x/selfie")] {
            fs::create_dir_all(&directory).unwrap();
            fs::write(
                directory.join("config.yaml"),
                format!(
                    "environment: {SELFIE_ENV}\npackage_directory: {}\n",
                    stray_packages.display()
                ),
            )
            .unwrap();
        }

        let mut command = sandboxed_command(&temp);
        if env.iter().all(|(name, _)| *name != "SELFIE_CONFIG_DIR") {
            command.env_remove("SELFIE_CONFIG_DIR");
        }
        for (name, value) in env {
            command.env(name, value);
        }
        let output = command
            .current_dir(&start)
            .args(["spec", "list"])
            .output()
            .unwrap();

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(FAILED), "{env:?}: {stderr}");
        // The refusal is the whole line, so it says what selfie was looking for.
        assert!(
            stderr.lines().any(|line| line == refusal),
            "{env:?}: {stderr}"
        );
        assert!(!stdout.contains("stray"), "{env:?}: {stdout}");
        assert!(!stderr.contains("stray"), "{env:?}: {stderr}");
    }
}
