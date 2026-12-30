//! What `selfie dotfiles drift <name>` and `selfie dotfiles list <name>` print and
//! exit with.

pub mod common;

use common::{
    CLEAN, FAILED, FOUND, SELFIE_ENV, sandboxed_command,
    setup_test_config_with_state_directory as sandbox,
};
use tempfile::TempDir;

fn run(temp: &TempDir, args: &[&str]) -> (Option<i32>, String, String) {
    let output = sandboxed_command(temp).args(args).output().unwrap();
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

// Write `<name>.yml` in `directory` of `temp`, with one entry for each of `entries`,
// each deploying a file of its own to `~/<entry>`.
fn spec(temp: &TempDir, directory: &str, name: &str, entries: &[&str]) {
    let directory = temp.path().join(directory);
    std::fs::create_dir_all(&directory).unwrap();
    let mut yaml = format!("name: {name}\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n");
    if !entries.is_empty() {
        yaml.push_str("dotfiles:\n");
    }
    for entry in entries {
        std::fs::write(directory.join(entry), "REPO\n").unwrap();
        yaml.push_str(&format!("  - source: {entry}\n    target: ~/{entry}\n"));
    }
    std::fs::write(directory.join(format!("{name}.yml")), yaml).unwrap();
}

// The packages `alpha`, `clean` and `bare`, which has no dotfiles, and the
// standalone `starship`, deployed. `alpha`'s and `starship`'s targets then change.
fn deployed() -> TempDir {
    let temp = sandbox();
    spec(&temp, "packages", "alpha", &["alpharc"]);
    spec(&temp, "packages", "clean", &["cleanrc"]);
    spec(&temp, "packages", "bare", &[]);
    spec(&temp, "dotfiles", "starship", &["starshiprc"]);
    let (code, stdout, stderr) = run(&temp, &["dotfiles", "deploy", "-y"]);
    assert_eq!(code, Some(CLEAN), "{stdout}{stderr}");
    for target in ["alpharc", "starshiprc"] {
        std::fs::write(temp.path().join(target), "EDITED\n").unwrap();
    }
    temp
}

// A drift row names a target by its path with links resolved, which a temporary
// `HOME` does not shorten to `~`.
#[test]
fn drift_prints_only_the_named_spec_s_entries() {
    let temp = deployed();
    for (name, shown, hidden) in [
        ("alpha", "/alpharc", "/starshiprc"),
        ("starship", "/starshiprc", "/alpharc"),
    ] {
        let (code, stdout, stderr) = run(&temp, &["dotfiles", "drift", name]);
        assert_eq!(code, Some(FOUND), "{stdout}{stderr}");
        assert!(stdout.contains(shown), "{stdout}");
        assert!(!stdout.contains(hidden), "{stdout}");
    }

    let (code, stdout, stderr) = run(&temp, &["dotfiles", "drift", "clean"]);
    assert_eq!(code, Some(CLEAN), "{stdout}{stderr}");

    let (_, stdout, _) = run(&temp, &["dotfiles", "drift"]);
    assert!(stdout.contains("/alpharc") && stdout.contains("/starshiprc"));
}

// The advice a named check gives deploys that spec alone, for each thing it can
// find: a drifted entry, a new one, and one that matches with no record.
#[test]
fn drift_of_one_spec_advises_deploying_that_spec() {
    let temp = deployed();
    let advice = |args: &[&str]| run(&temp, args).2;

    let stderr = advice(&["dotfiles", "drift", "alpha"]);
    assert!(
        stderr.contains("Run `selfie dotfiles deploy alpha` to redeploy;"),
        "{stderr}"
    );
    let stderr = advice(&["dotfiles", "drift"]);
    assert!(
        stderr.contains("Run 'selfie dotfiles deploy' to redeploy;"),
        "{stderr}"
    );

    std::fs::remove_file(temp.path().join("state/deploy-state.yml")).unwrap();
    let stderr = advice(&["dotfiles", "drift", "clean"]);
    assert!(
        stderr.contains("`selfie dotfiles deploy clean` records the ones that match"),
        "{stderr}"
    );
    std::fs::remove_file(temp.path().join("cleanrc")).unwrap();
    let stderr = advice(&["dotfiles", "drift", "clean"]);
    assert!(
        stderr.contains("Run `selfie dotfiles deploy clean` to deploy them."),
        "{stderr}"
    );

    // Quoted for a shell, so the command runs as shown.
    spec(&temp, "packages", "-dash", &["dashrc"]);
    let stderr = advice(&["dotfiles", "drift", "--", "-dash"]);
    assert!(
        stderr.contains("Run `selfie dotfiles deploy -- -dash` to deploy them."),
        "{stderr}"
    );
}

#[test]
fn list_prints_only_the_named_spec_s_entries() {
    let temp = deployed();
    for (name, shown, hidden) in [
        ("alpha", "~/alpharc", "~/starshiprc"),
        ("starship", "~/starshiprc", "~/alpharc"),
    ] {
        let (code, stdout, stderr) = run(&temp, &["dotfiles", "list", name]);
        assert_eq!(code, Some(CLEAN), "{stdout}{stderr}");
        assert!(stdout.contains(shown), "{stdout}");
        assert!(!stdout.contains(hidden), "{stdout}");
        assert!(stdout.contains("1 dotfile across 1 package"), "{stdout}");
    }
}

// An unknown name fails both commands with the error `dotfiles deploy` prints.
#[test]
fn an_unknown_name_is_deploy_s_error() {
    let temp = deployed();
    let (code, _, expected) = run(&temp, &["dotfiles", "deploy", "ghost"]);
    assert_eq!(code, Some(FAILED));
    assert!(
        expected.contains("No package named 'ghost' was found"),
        "{expected}"
    );

    for command in ["drift", "list"] {
        let (code, stdout, stderr) = run(&temp, &["dotfiles", command, "ghost"]);
        assert_eq!(code, Some(FAILED), "{command}: {stdout}{stderr}");
        assert_eq!(stderr, expected, "{command}");
        assert_eq!(stdout, "", "{command}");
    }
}

// A spec with no dotfiles is known, so neither command fails, and each says why it
// shows nothing.
#[test]
fn a_spec_with_no_dotfiles_says_so() {
    let temp = deployed();

    let (code, stdout, stderr) = run(&temp, &["dotfiles", "drift", "bare"]);
    assert_eq!(code, Some(CLEAN), "{stdout}{stderr}");
    assert!(
        stderr.contains(&format!(
            "Package 'bare' has no dotfiles for environment '{SELFIE_ENV}'; nothing to check"
        )),
        "{stderr}"
    );

    let (code, stdout, stderr) = run(&temp, &["dotfiles", "list", "bare"]);
    assert_eq!(code, Some(CLEAN), "{stdout}{stderr}");
    assert!(
        stdout.contains("Package 'bare' has no dotfiles."),
        "{stdout}"
    );
}

// A spec whose entries are gone still has the target it last deployed reported, so
// having nothing to check does not make the check clean.
#[test]
fn drift_of_a_spec_with_no_dotfiles_still_finds_its_orphans() {
    let temp = deployed();
    spec(&temp, "packages", "clean", &[]);

    let (code, stdout, stderr) = run(&temp, &["dotfiles", "drift", "clean"]);

    assert_eq!(code, Some(FOUND), "{stdout}{stderr}");
    assert!(stderr.contains("nothing to check"), "{stderr}");
    assert!(
        format!("{stdout}{stderr}").contains("/cleanrc"),
        "{stdout}{stderr}"
    );
}

// A listing labels each entry with its spec file's name, the one the command takes,
// whatever `name:` the file declares.
#[test]
fn list_labels_entries_by_spec_file_name() {
    let temp = sandbox();
    spec(&temp, "packages", "neovim", &["neovimrc"]);
    let file = temp.path().join("packages/neovim.yml");
    let yaml = std::fs::read_to_string(&file).unwrap();
    std::fs::write(
        temp.path().join("packages/nvim.yml"),
        yaml.replace("neovimrc", "nvimrc"),
    )
    .unwrap();

    let row = |args: &[&str]| {
        let (code, stdout, stderr) = run(&temp, args);
        assert_eq!(code, Some(CLEAN), "{stdout}{stderr}");
        stdout
            .lines()
            .find(|line| line.contains("~/nvimrc"))
            .unwrap_or_else(|| panic!("no row: {stdout}"))
            .to_string()
    };
    for args in [&["dotfiles", "list", "nvim"][..], &["dotfiles", "list"]] {
        let row = row(args);
        assert!(row.contains("nvim "), "{row}");
        assert!(!row.contains("neovim"), "{row}");
    }
}
