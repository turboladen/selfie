// What `status` and `list` say about where a package was installed from.

use std::path::{Path, PathBuf};

use selfie::{
    commands::CommandError,
    package::{
        ListScope,
        event::{Coverage, OperationResult, OperationSuccess, Outcome, PackageEvent},
        installer::{InstalledBy, InstalledFrom, Installer},
        service::PackageService,
    },
};
use tempfile::TempDir;
use test_common::{
    FakeCommandRunner, collect_events, create_service_test_service_with_runner as service,
    get_operation_result,
};

const BREW_RG: &str = "/opt/homebrew/Cellar/ripgrep/15.0.0/bin/rg";
const CARGO_RG: &str = "/Users/u/.cargo/bin/rg";

// Writes `<name>.yml` with `keys` at its top level and `install` in its `test`
// environment.
fn write_spec(dir: &Path, name: &str, keys: &str, install: &str) {
    std::fs::write(
        dir.join(format!("{name}.yml")),
        format!("name: {name}\n{keys}environments:\n  test:\n    install: \"{install}\"\n"),
    )
    .unwrap();
}

fn unreadable_path() -> CommandError {
    CommandError::ContentMarkersAbsent {
        command: "printenv PATH".to_string(),
        working_directory: PathBuf::from("/"),
    }
}

fn completed(events: &[PackageEvent]) -> &OperationSuccess {
    match get_operation_result(events) {
        Some(OperationResult::Success(success)) => success,
        other => panic!("the run must complete successfully: {other:?}"),
    }
}

fn warnings(events: &[PackageEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            PackageEvent::Warning { warning, .. } => Some(warning.to_string()),
            _ => None,
        })
        .collect()
}

async fn status(temp: &TempDir, runner: FakeCommandRunner, name: &str) -> InstalledBy {
    let events = collect_events(service(temp, runner).status(name).await).await;
    assert_eq!(completed(&events).outcome(), Outcome::Clean, "{events:?}");
    events
        .iter()
        .find_map(|event| match event {
            PackageEvent::EnvironmentStatusChecked {
                environment_status, ..
            } => Some(environment_status.installed_by.clone()),
            _ => None,
        })
        .expect("a status is sent")
}

// Each package a listing of `scope` shows with its installer, and its result.
async fn list(
    temp: &TempDir,
    runner: FakeCommandRunner,
    scope: ListScope,
) -> (Vec<(String, InstalledBy)>, OperationSuccess) {
    let events = collect_events(service(temp, runner).list(scope).await).await;
    let mut rows: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            PackageEvent::PackageListLoaded { package_list, .. } => Some(package_list),
            _ => None,
        })
        .flat_map(|list| &list.valid_packages)
        .map(|item| (item.name.clone(), item.installed_by.clone()))
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    (rows, completed(&events).clone())
}

fn from(installed_by: &InstalledBy) -> Vec<InstalledFrom> {
    match installed_by {
        InstalledBy::Found(installation) => installation.from().into_iter().cloned().collect(),
        other => panic!("a program was found: {other:?}"),
    }
}

#[tokio::test]
async fn a_status_names_the_installer_of_the_listed_program() {
    let temp = TempDir::new().unwrap();
    let install = "brew install ripgrep";
    write_spec(temp.path(), "ripgrep", "executables: [rg]\n", install);
    write_spec(temp.path(), "plain", "", "brew install plain");
    // A copy under the package's own name says nothing once the spec lists others.
    let runner = FakeCommandRunner::new()
        .with_program("rg", BREW_RG)
        .with_program("ripgrep", "/Users/u/.cargo/bin/ripgrep")
        .with_program("plain", "/opt/homebrew/Cellar/plain/1/bin/plain");

    for name in ["ripgrep", "plain"] {
        let found = status(&temp, runner.clone(), name).await;
        assert!(!found.is_conflict(), "{found:?}");
        assert_eq!(
            from(&found),
            [InstalledFrom::Installer(Installer::Homebrew)]
        );
    }
}

// A conflict is an answer, so the run is clean.
#[tokio::test]
async fn a_second_copy_is_a_conflict() {
    let temp = TempDir::new().unwrap();
    let install = "brew install ripgrep";
    write_spec(temp.path(), "ripgrep", "executables: [rg]\n", install);
    let runner = FakeCommandRunner::new()
        .with_program("rg", BREW_RG)
        .with_program("rg", CARGO_RG);

    assert!(status(&temp, runner, "ripgrep").await.is_conflict());
}

#[tokio::test]
async fn a_package_with_no_program_found_has_no_installer() {
    let temp = TempDir::new().unwrap();
    write_spec(temp.path(), "app", "", "brew install --cask app");
    write_spec(temp.path(), "fonts", "executables: []\n", "true");
    let runner = FakeCommandRunner::new().with_program("fonts", "/opt/homebrew/bin/fonts");

    for name in ["app", "fonts"] {
        let found = status(&temp, runner.clone(), name).await;
        assert!(matches!(found, InstalledBy::NothingFound), "{found:?}");
    }
}

// A failed lookup says so, and does not change how a status scores.
#[tokio::test]
async fn a_failed_lookup_is_unknown() {
    let temp = TempDir::new().unwrap();
    write_spec(temp.path(), "fd", "", "brew install fd");
    let runner = FakeCommandRunner::new().failing_to_locate(unreadable_path());

    let found = status(&temp, runner.clone(), "fd").await;
    assert!(matches!(found, InstalledBy::Unknown(_)), "{found:?}");

    let (rows, success) = list(&temp, runner.clone(), ListScope::CurrentEnvironment).await;
    assert!(matches!(rows[0].1, InstalledBy::Unknown(_)), "{rows:?}");
    assert_eq!(success.outcome(), Outcome::Clean);
    let events = collect_events(
        service(&temp, runner)
            .list(ListScope::CurrentEnvironment)
            .await,
    )
    .await;
    let warnings = warnings(&events);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("Could not look up what installed the packages: "),
        "{warnings:?}"
    );
}

// Validation refuses the name, but a listing reads the spec all the same, and
// leaving the name out would show the package as having no conflict.
#[tokio::test]
async fn a_name_that_is_no_programs_leaves_its_package_unknown() {
    let temp = TempDir::new().unwrap();
    let keys = "executables: [fd, bin/rg]\n";
    write_spec(temp.path(), "bad", keys, "brew install bad");
    write_spec(temp.path(), "fd", "", "brew install fd");
    let runner = FakeCommandRunner::new().with_program("fd", "/opt/homebrew/Cellar/fd/1/bin/fd");

    let found = status(&temp, runner.clone(), "bad").await;
    assert!(matches!(found, InstalledBy::Unknown(_)), "{found:?}");

    let (rows, success) = list(&temp, runner.clone(), ListScope::Conflicts).await;
    let names: Vec<_> = rows.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["bad"]);
    assert_eq!(success.outcome(), Outcome::Found);
    assert!(
        success
            .to_string()
            .ends_with("could not answer for: bad (what installed it is unknown)"),
        "{success}"
    );

    for scope in [ListScope::CurrentEnvironment, ListScope::Conflicts] {
        let events = collect_events(service(&temp, runner.clone()).list(scope).await).await;
        assert_eq!(
            warnings(&events),
            [
                "Could not look up what installed 'bad': the spec lists 'bin/rg', which is not a \
                 program's name"
            ],
            "{scope:?}"
        );
    }
}

// A spec that lists no programs needs no lookup, so a failed one says nothing
// about it.
#[tokio::test]
async fn a_failed_lookup_leaves_a_package_with_no_programs_alone() {
    let temp = TempDir::new().unwrap();
    write_spec(temp.path(), "fd", "", "brew install fd");
    write_spec(
        temp.path(),
        "font",
        "executables: []\n",
        "brew install font",
    );
    let runner = FakeCommandRunner::new().failing_to_locate(unreadable_path());

    let (rows, _) = list(&temp, runner, ListScope::Conflicts).await;

    let names: Vec<_> = rows.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["fd"]);
}

#[tokio::test]
async fn conflicts_lists_only_those_and_counts_the_rest() {
    let temp = TempDir::new().unwrap();
    let install = "brew install ripgrep";
    write_spec(temp.path(), "ripgrep", "executables: [rg]\n", install);
    write_spec(temp.path(), "fd", "", "brew install fd");
    write_spec(temp.path(), "app", "", "brew install --cask app");
    let runner = FakeCommandRunner::new()
        .with_program("rg", CARGO_RG)
        .with_program("fd", "/opt/homebrew/Cellar/fd/1/bin/fd");

    let (rows, success) = list(&temp, runner.clone(), ListScope::Conflicts).await;
    let names: Vec<_> = rows.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["ripgrep"]);
    assert_eq!(success.outcome(), Outcome::Clean);
    assert_eq!(
        success.to_string(),
        "1 of 3 packages has conflicting installers in environment 'test'"
    );

    // Control: a plain listing shows all three.
    let (rows, _) = list(&temp, runner, ListScope::CurrentEnvironment).await;
    assert_eq!(rows.len(), 3, "{rows:?}");
}

// Asked for conflicts, a package selfie could not look up has no answer.
#[tokio::test]
async fn conflicts_with_a_failed_lookup_is_found() {
    let temp = TempDir::new().unwrap();
    write_spec(temp.path(), "fd", "", "brew install fd");
    let runner = FakeCommandRunner::new().failing_to_locate(unreadable_path());

    let (rows, success) = list(&temp, runner, ListScope::Conflicts).await;

    assert_eq!(rows.len(), 1, "{rows:?}");
    let gaps: Vec<_> = success
        .gaps()
        .unwrap_or_default()
        .iter()
        .map(|gap| (gap.package_name(), gap.coverage()))
        .collect();
    assert_eq!(gaps, [("fd", Coverage::Unanswered)]);
    assert_eq!(success.outcome(), Outcome::Found);
}

// A bug that ends a package's check leaves its installer unknown too, so the
// listing keeps the package and the run fails.
#[tokio::test]
async fn conflicts_with_a_crashed_check_fails() {
    let temp = TempDir::new().unwrap();
    write_spec(
        temp.path(),
        "fd",
        "",
        "brew install fd\"\n    check: \"fd -V",
    );
    let runner = FakeCommandRunner::new().panicking("fd -V");

    let (rows, success) = list(&temp, runner, ListScope::Conflicts).await;

    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(success.outcome(), Outcome::Failed);
}

// Only the current environment's install command says where a package should
// come from, so a package of another environment is not looked for.
#[tokio::test]
async fn a_package_of_another_environment_has_no_installer() {
    let temp = TempDir::new().unwrap();
    std::fs::write(
        temp.path().join("fd.yml"),
        "name: fd\nenvironments:\n  other:\n    install: \"brew install fd\"\n",
    )
    .unwrap();
    let runner = FakeCommandRunner::new().with_program("fd", "/Users/u/.cargo/bin/fd");

    let (rows, _) = list(&temp, runner, ListScope::AllEnvironments).await;

    assert!(matches!(rows[0].1, InstalledBy::NothingFound), "{rows:?}");
}
