// A command selfie suggests repeats the global options the run was given, so that
// following it acts on the same repository, state and environment. Which literals
// may name a command without building one is a rule in `source_rules.rs`.

pub mod common;

use std::fs;

use common::{sandboxed_std_command, setup_default_test_config};
use tempfile::TempDir;

// The options a run is given, as a shell takes them: a relative path with a space, a
// path no shell expands, and an environment the configured repository does not have.
const OPTIONS: &str = "--package-directory 'other specs' --dotfiles-directory '~/other dots' \
                       --state-directory other-state --environment prod";

// The same options for a command that names an environment of its own.
const DIRECTORIES: &str = "--package-directory 'other specs' --dotfiles-directory '~/other dots' \
                           --state-directory other-state";

// A sandbox whose configured repository is empty, beside another holding `app`, which
// installs, `bad`, which does not, and `unsure`, which has no check command. Each has
// one private dotfile.
fn two_repositories() -> TempDir {
    let home = setup_default_test_config();
    let specs = home.path().join("other specs");
    fs::create_dir_all(&specs).unwrap();
    fs::create_dir_all(home.path().join("other dots")).unwrap();
    for (name, commands) in [
        ("app", "install: \"true\"\n    check: \"true\""),
        ("bad", "install: \"false\"\n    check: \"false\""),
        ("unsure", "install: \"true\""),
    ] {
        fs::write(specs.join(format!("{name}rc")), "from the repo\n").unwrap();
        fs::write(
            specs.join(format!("{name}.yml")),
            format!(
                "name: {name}\nenvironments:\n  prod:\n    {commands}\ndotfiles:\n  \
                 - source: {name}rc\n    target: ~/.{name}rc\n    mode: \"0600\"\n"
            ),
        )
        .unwrap();
    }
    home
}

// Run `line` in a shell started in the sandbox, with the built `selfie` first on its
// PATH, and return both streams, each line without the layout's indent.
fn run(home: &TempDir, line: &str) -> String {
    let selfie = sandboxed_std_command(home);
    let bin = std::path::Path::new(selfie.get_program()).parent().unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let out = std::process::Command::new("/bin/sh")
        .args(["-c", line])
        .env_clear()
        .envs(
            selfie
                .get_envs()
                .filter_map(|(key, value)| Some((key, value?))),
        )
        .env("PATH", path)
        .current_dir(home.path())
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let shown = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
    let lines: Vec<&str> = shown.lines().map(str::trim_start).collect();
    lines.join("\n") + "\n"
}

// Check that `line`, run where each of `files` is in the home directory, shows each of
// `advice`. `{}` stands for `options` in all of them.
fn assert_advises(options: &str, files: &[&str], line: &str, advice: &[&str]) {
    let home = two_repositories();
    for file in files {
        fs::write(home.path().join(file), "mine\n").unwrap();
    }
    let shown = run(&home, &line.replace("{}", options));
    for advice in advice {
        let advice = advice.replace("{}", options);
        assert!(shown.contains(&advice), "{line}\nlacks: {advice}\n{shown}");
    }
}

#[test]
fn a_suggested_command_repeats_the_options_the_run_was_given() {
    let cases: &[(&[&str], &str, &[&str])] = &[
        (
            &[],
            "selfie {} dotfiles drift",
            &["Run `selfie {} dotfiles deploy` to deploy them.\n"],
        ),
        (
            &[],
            "selfie {} dotfiles drift app",
            &["Run `selfie {} dotfiles deploy app` to deploy them.\n"],
        ),
        (
            &[".apprc"],
            "selfie {} dotfiles track --name app .apprc",
            &["\nselfie {} dotfiles track --package app <file>\n"],
        ),
        (
            &[".apprc"],
            "selfie {} dotfiles track --package bad '~/.apprc'",
            &["track it there with: selfie {} dotfiles track --package app '~/.apprc'\n"],
        ),
        (
            &[".newrc"],
            "selfie {} dotfiles track --mode 0600 .newrc",
            &[
                "`selfie {} dotfiles track <file> --package <package> --mode 0600`",
                "`selfie {} dotfiles track <file> --name <name> --mode 0600`",
            ],
        ),
        (
            &[".apprc"],
            "selfie {} package install --deploy-dotfiles app",
            &[
                "show the diff with: \
                 selfie {} dotfiles deploy --dry-run --show-private-diffs app\n",
                "Settle it in a terminal with: selfie {} dotfiles deploy app\n",
            ],
        ),
        (
            &[],
            "selfie {} package install --deploy-dotfiles bad",
            &["Install and deploy again with: selfie {} package install --deploy-dotfiles bad\n"],
        ),
        (
            &[],
            "selfie {} package install --all --deploy-dotfiles",
            &[
                "Install and deploy again with: \
                 selfie {} package install --deploy-dotfiles --all\n",
                "Deploy them with: selfie {} dotfiles deploy unsure\n",
            ],
        ),
        (
            &[],
            "selfie {} spec create fresh",
            &["Use `selfie {} spec edit` to customize it.\n"],
        ),
        (
            &[],
            "selfie {} spec create --interactive fresh",
            &["then edit it with `selfie {} spec edit`.\n"],
        ),
        (
            &[],
            "EDITOR=true selfie {} spec edit fresh",
            &["\nselfie {} spec create fresh\n"],
        ),
    ];
    for (files, line, advice) in cases {
        assert_advises(OPTIONS, files, line, advice);
    }
}

// Advice to name another environment repeats the directories alone.
#[test]
fn advice_to_change_the_environment_does_not_repeat_it() {
    let home = two_repositories();
    let shown = run(
        &home,
        &format!("selfie {DIRECTORIES} --environment staging package check app"),
    );
    let advice = format!("selfie {DIRECTORIES} package check --environment <env> <package>");

    assert!(shown.contains(&advice), "{shown}");
}

// A standalone track into a directory that is also the package directory is refused
// with the track into a package to run instead.
#[test]
fn a_track_into_a_shared_directory_repeats_the_options() {
    let shared = "--package-directory 'other specs' --dotfiles-directory 'other specs'";

    assert_advises(
        shared,
        &[".newrc"],
        "selfie {} --environment prod dotfiles track --name new .newrc",
        &[
            "`selfie --package-directory 'other specs' --dotfiles-directory 'other specs' \
           --environment prod dotfiles track <file> --package <name>`",
        ],
    );
}

// The advice runs as printed and acts on what the run acted on: the deploy a drift
// check offers writes the target and records it in the same state directory, so the
// next check finds nothing new.
#[test]
fn the_deploy_a_drift_check_offers_deploys_what_it_found() {
    let home = two_repositories();
    let drift = format!("selfie {OPTIONS} dotfiles drift app");
    let shown = run(&home, &drift);
    let command = shown.split('`').nth(1).unwrap_or_else(|| panic!("{shown}"));

    let deployed = run(&home, command);

    let target = fs::read_to_string(home.path().join(".apprc"));
    assert_eq!(
        target.ok().as_deref(),
        Some("from the repo\n"),
        "{deployed}"
    );
    assert!(home.path().join("other-state").is_dir(), "{deployed}");
    let again = run(&home, &drift);
    assert!(!again.contains("dotfiles deploy"), "{again}");
}

// A directory whose path is not text cannot stand in a command, so the advice names
// the option instead of another directory.
#[test]
fn an_option_whose_value_is_not_text_is_named_and_left_out() {
    let home = two_repositories();
    let state = "--state-directory \"$(printf 'st\\377')\"";
    let options = "--package-directory 'other specs' --environment prod";

    let shown = run(&home, &format!("selfie {options} {state} dotfiles drift"));

    let advice = format!(
        "Run `selfie {options} dotfiles deploy` to deploy them.\n\
         Repeat --state-directory by hand: its value cannot be written as text.\n"
    );
    assert!(shown.contains(&advice), "{shown}");
}

// A repeated value holding a tab shows it as an escape, and the note says that the
// command would not paste and run as shown.
#[test]
fn a_repeated_value_that_shows_escaped_has_the_note() {
    let home = two_repositories();
    let state = "--state-directory \"$(printf 'st\\tate')\"";
    let options = "--package-directory 'other specs' --environment prod";

    let shown = run(&home, &format!("selfie {options} {state} dotfiles drift"));

    let command = r"selfie --package-directory 'other specs' --state-directory 'st\tate' --environment prod dotfiles deploy";
    let advice = format!("Run `{command}` to deploy them.\nEscaped: {command}\n");
    assert!(shown.contains(&advice), "{shown}");
}

// A value from the configuration file is not repeated, since the command reads the
// file for itself.
#[test]
fn a_run_given_no_option_suggests_none() {
    let home = two_repositories();
    let config = home.path().join(".config/selfie/config.yaml");
    let specs = home.path().join("other specs");
    fs::write(
        config,
        format!(
            "environment: prod\npackage_directory: {}\n",
            specs.display()
        ),
    )
    .unwrap();

    let shown = run(&home, "selfie dotfiles drift");

    assert!(
        shown.contains("Run 'selfie dotfiles deploy' to deploy them.\n"),
        "{shown}"
    );
}
