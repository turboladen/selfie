// An install of every package not installed: which packages it installs, what
// one failure stops, and what a dry run leaves alone.

use std::path::Path;

use selfie::commands::ShellCommandRunner;
use selfie::package::{
    event::{BulkOutcome, Coverage, OperationResult, OperationSuccess, Outcome, PackageEvent},
    service::PackageService,
};
use tempfile::TempDir;
use test_common::{
    FakeCommandRunner, collect_events, create_service_test_service,
    create_service_test_service_with_runner, get_operation_result,
};

// Writes `<name>.yml`, whose install and check run in the package directory.
fn write_spec(dir: &Path, name: &str, install: &str, check: Option<&str>, fields: &str) {
    let check = check.map_or_else(String::new, |check| format!("    check: '{check}'\n"));
    std::fs::write(
        dir.join(format!("{name}.yml")),
        format!("name: {name}\nenvironments:\n  test:\n    install: '{install}'\n{check}{fields}"),
    )
    .unwrap();
}

// A package that is not installed until its install command runs, which `log`
// records.
fn missing(dir: &Path, name: &str, fields: &str) {
    write_spec(
        dir,
        name,
        &format!("echo {name} >> log; touch {name}.ok"),
        Some(&format!("test -e {name}.ok")),
        fields,
    );
}

// A package that is not installed and whose install command, which `log`
// records, fails.
fn broken(dir: &Path, name: &str) {
    write_spec(
        dir,
        name,
        &format!("echo {name} >> log; false"),
        Some("false"),
        "",
    );
}

fn needs(names: &[&str]) -> String {
    let names: Vec<String> = names
        .iter()
        .map(|name| format!("      - {name}\n"))
        .collect();
    format!("    dependencies:\n{}", names.concat())
}

async fn run(temp: &TempDir, dry_run: bool) -> Vec<PackageEvent> {
    collect_events(create_service_test_service(temp).install_all(dry_run).await).await
}

// The packages whose install command ran, in order.
fn log(temp: &TempDir) -> Vec<String> {
    std::fs::read_to_string(temp.path().join("log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

struct Report {
    installed: Vec<String>,
    dependencies: Vec<String>,
    failed: Vec<String>,
    not_tried: Vec<String>,
    no_check: Vec<String>,
    gaps: Vec<(String, Coverage)>,
    outcome: Outcome,
}

fn report(events: &[PackageEvent]) -> Report {
    let Some(OperationResult::Success(success)) = get_operation_result(events) else {
        panic!("the run must complete: {events:?}");
    };
    let OperationSuccess::AllPackagesInstalled {
        installed,
        dependencies,
        failed,
        not_tried,
        no_check,
        gaps,
        ..
    } = success
    else {
        panic!("not a bulk install: {success:?}");
    };
    Report {
        installed: installed.clone(),
        dependencies: dependencies.clone(),
        failed: failed.clone(),
        not_tried: not_tried.clone(),
        no_check: no_check.clone(),
        gaps: gaps
            .iter()
            .map(|gap| (gap.package_name().to_string(), gap.coverage()))
            .collect(),
        outcome: success.outcome(),
    }
}

// What the run said of each package as it went, in order.
fn outcomes(events: &[PackageEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            PackageEvent::BulkInstallOutcome {
                package_name,
                outcome,
                ..
            } => Some(match outcome {
                BulkOutcome::Settled(how) => format!("{package_name} {how:?}"),
                BulkOutcome::Failed(_) => format!("{package_name} failed"),
                BulkOutcome::NotTried { needs } => format!("{package_name} needs {needs}"),
            }),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn only_packages_not_installed_install() {
    let temp = TempDir::new().unwrap();
    missing(temp.path(), "b", "");
    missing(temp.path(), "a", "");
    write_spec(
        temp.path(),
        "present",
        "echo present >> log",
        Some("true"),
        "",
    );
    write_spec(temp.path(), "unchecked", "echo unchecked >> log", None, "");

    let events = run(&temp, false).await;

    assert_eq!(log(&temp), ["a", "b"]);
    let report = report(&events);
    assert_eq!(report.installed, ["a", "b"]);
    assert_eq!(report.no_check, ["unchecked"]);
    // A package with no check command is an answer the spec gives.
    assert_eq!(report.outcome, Outcome::Clean);
    assert_eq!(outcomes(&events), ["a Installed", "b Installed"]);
}

// `zlib` sorts last, so each of the others reaches it first as a dependency.
#[tokio::test]
async fn a_shared_dependency_installs_once_and_before_what_needs_it() {
    let temp = TempDir::new().unwrap();
    missing(temp.path(), "a", &needs(&["zlib"]));
    missing(temp.path(), "b", &needs(&["zlib"]));
    missing(temp.path(), "zlib", "");

    let events = run(&temp, false).await;

    assert_eq!(log(&temp), ["zlib", "a", "b"]);
    assert_eq!(report(&events).installed, ["zlib", "a", "b"]);
}

#[tokio::test]
async fn a_failed_dependency_is_tried_once_and_stops_only_what_needs_it() {
    let temp = TempDir::new().unwrap();
    missing(temp.path(), "a", &needs(&["zlib"]));
    missing(temp.path(), "b", &needs(&["a"]));
    missing(temp.path(), "c", "");
    missing(temp.path(), "d", &needs(&["zlib"]));
    broken(temp.path(), "zlib");

    let events = run(&temp, false).await;

    assert_eq!(log(&temp), ["zlib", "c"]);
    let report = report(&events);
    assert_eq!(report.failed, ["zlib"]);
    assert_eq!(report.not_tried, ["a", "b", "d"]);
    assert_eq!(report.installed, ["c"]);
    assert_eq!(report.outcome, Outcome::Failed);
    // `b` needs `a`, and names the package that failed rather than the one in
    // between.
    assert_eq!(
        outcomes(&events),
        [
            "zlib failed",
            "a needs zlib",
            "b needs zlib",
            "c Installed",
            "d needs zlib"
        ]
    );
}

#[tokio::test]
async fn a_package_an_earlier_install_provides_does_not_install_again() {
    let temp = TempDir::new().unwrap();
    write_spec(
        temp.path(),
        "bundle",
        "echo bundle >> log; touch bundle.ok tool.ok",
        Some("test -e bundle.ok"),
        "",
    );
    missing(temp.path(), "tool", "");

    let events = run(&temp, false).await;

    assert_eq!(log(&temp), ["bundle"]);
    assert_eq!(report(&events).installed, ["bundle", "tool"]);
    assert_eq!(outcomes(&events)[1], "tool AlreadyInstalled");
}

#[tokio::test]
async fn a_cycle_and_a_missing_dependency_fail_only_their_own_packages() {
    let temp = TempDir::new().unwrap();
    missing(temp.path(), "a", &needs(&["b"]));
    missing(temp.path(), "b", &needs(&["a"]));
    missing(temp.path(), "c", &needs(&["nowhere"]));
    missing(temp.path(), "d", "");

    let report = report(&run(&temp, false).await);

    assert_eq!(log(&temp), ["d"]);
    assert_eq!(report.failed, ["a", "b", "c"]);
    assert_eq!(report.installed, ["d"]);
}

#[tokio::test]
async fn a_dependency_that_cannot_be_installed_here_is_the_one_that_failed() {
    let temp = TempDir::new().unwrap();
    missing(temp.path(), "first", "");
    missing(temp.path(), "a", &needs(&["first", "blank"]));
    write_spec(temp.path(), "blank", "# TODO", Some("false"), "");

    for dry_run in [true, false] {
        let events = run(&temp, dry_run).await;
        let report = report(&events);
        assert_eq!(report.failed, ["blank"], "dry run {dry_run}");
        assert_eq!(report.not_tried, ["a"], "dry run {dry_run}");
        assert_eq!(report.installed, ["first"], "dry run {dry_run}");
        assert_eq!(report.outcome, Outcome::Failed);
    }
}

// The recommend has no check command, so nothing but the recommend asks for it.
#[tokio::test]
async fn recommends_are_not_followed() {
    let temp = TempDir::new().unwrap();
    missing(temp.path(), "a", "    recommends:\n      - unchecked\n");
    write_spec(temp.path(), "unchecked", "echo unchecked >> log", None, "");

    let events = run(&temp, false).await;

    assert_eq!(log(&temp), ["a"]);
    assert_eq!(report(&events).no_check, ["unchecked"]);
}

// A dependency with no check command installs, as it does for one package, and
// is then no longer one the run left out.
#[tokio::test]
async fn an_unchecked_dependency_installs_and_is_counted_apart() {
    let temp = TempDir::new().unwrap();
    missing(temp.path(), "a", &needs(&["unchecked"]));
    write_spec(temp.path(), "unchecked", "echo unchecked >> log", None, "");

    let planned = report(&run(&temp, true).await);
    assert_eq!(planned.dependencies, ["unchecked"]);

    let report = report(&run(&temp, false).await);
    assert_eq!(log(&temp), ["unchecked", "a"]);
    assert_eq!(report.installed, ["a"]);
    assert_eq!(report.dependencies, ["unchecked"]);
    assert!(report.no_check.is_empty(), "{:?}", report.no_check);
}

// A package whose check gave no answer, and a spec that does not parse, are
// named and not installed, and make the run Found.
#[tokio::test]
async fn a_package_selfie_could_not_answer_for_is_left_out_and_found() {
    let temp = TempDir::new().unwrap();
    write_spec(temp.path(), "slow", "install-slow", Some("slow-check"), "");
    std::fs::write(temp.path().join("torn.yml"), "name: [").unwrap();
    let runner = FakeCommandRunner::new().erroring(
        "slow-check",
        selfie::commands::runner::CommandError::StdoutSpawn {
            command: "slow-check".to_string(),
        },
    );

    let service = create_service_test_service_with_runner(&temp, runner.clone());
    let events = collect_events(service.install_all(false).await).await;

    let report = report(&events);
    assert_eq!(
        report.gaps,
        [
            ("slow".to_string(), Coverage::Unanswered),
            ("torn".to_string(), Coverage::Unanswered)
        ]
    );
    assert_eq!(report.outcome, Outcome::Found);
    assert!(report.installed.is_empty());
    assert_eq!(runner.call_count(), 1, "{:?}", runner.calls());
}

#[tokio::test]
async fn a_dry_run_plans_in_install_order_and_installs_nothing() {
    let temp = TempDir::new().unwrap();
    missing(temp.path(), "a", &needs(&["unchecked", "zlib"]));
    missing(temp.path(), "zlib", "");
    write_spec(temp.path(), "unchecked", "echo unchecked >> log", None, "");

    let events = run(&temp, true).await;

    assert!(log(&temp).is_empty(), "{:?}", log(&temp));
    let planned: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            PackageEvent::InstallPlanned {
                package_name,
                required_by,
                ..
            } => Some((package_name.as_str(), required_by.as_deref())),
            _ => None,
        })
        .collect();
    assert_eq!(
        planned,
        [("unchecked", Some("a")), ("zlib", None), ("a", None)]
    );
    assert_eq!(report(&events).outcome, Outcome::Clean);
}

#[tokio::test]
async fn a_cancel_stops_the_packages_after_it() {
    let temp = TempDir::new().unwrap();
    write_spec(temp.path(), "a", "install-a", Some("check"), "");
    write_spec(temp.path(), "b", "install-b", Some("check"), "");
    let token = tokio_util::sync::CancellationToken::new();
    let runner = FakeCommandRunner::new()
        .failing("check", b"")
        .failing("install-a", b"")
        .canceling("install-a", &token);

    let service = create_service_test_service_with_runner(&temp, runner.clone())
        .with_cancellation(token.clone());
    let events = collect_events(service.install_all(false).await).await;

    assert!(
        events
            .iter()
            .any(|event| matches!(event, PackageEvent::Canceled { .. })),
        "{events:?}"
    );
    assert!(outcomes(&events).is_empty(), "{:?}", outcomes(&events));
    let ran = |command: &str| runner.calls().iter().any(|(called, _)| called == command);
    assert!(ran("install-a"));
    assert!(!ran("install-b"), "{:?}", runner.calls());
}

// The check answers "not installed" until the install runs, then hangs past the
// runner's limit, so only the check after the install gives no answer.
#[tokio::test]
async fn an_install_its_check_cannot_confirm_is_found_and_serves_its_dependents() {
    let temp = TempDir::new().unwrap();
    write_spec(
        temp.path(),
        "a",
        "touch a.ok",
        Some("test -e a.ok || exit 1; sleep 30"),
        "",
    );
    missing(temp.path(), "b", &needs(&["a"]));
    let runner = ShellCommandRunner::new(
        ShellCommandRunner::default_shell(),
        std::time::Duration::from_secs(1),
    );

    let service = create_service_test_service_with_runner(&temp, runner);
    let events = collect_events(service.install_all(false).await).await;

    let report = report(&events);
    assert_eq!(report.installed, ["a", "b"]);
    assert_eq!(report.gaps, [("a".to_string(), Coverage::Unanswered)]);
    assert_eq!(report.outcome, Outcome::Found);
    assert_eq!(outcomes(&events), ["a Unconfirmed", "b Installed"]);
}

// A dependency is looked up without regard to case, so each spelling names the
// one package and it is still tried once.
#[tokio::test]
async fn a_dependency_spelled_in_another_case_is_the_same_package() {
    let temp = TempDir::new().unwrap();
    missing(temp.path(), "a", &needs(&["ZLIB", "Zlib"]));
    missing(temp.path(), "b", &needs(&["zLib"]));
    broken(temp.path(), "zlib");
    missing(temp.path(), "c", &needs(&["GOOD", "good"]));
    missing(temp.path(), "good", "");

    let report = report(&run(&temp, false).await);

    assert_eq!(log(&temp), ["zlib", "good", "c"]);
    assert_eq!(report.failed, ["zlib"]);
    assert_eq!(report.not_tried, ["a", "b"]);
    assert_eq!(report.installed, ["good", "c"]);
    assert!(report.dependencies.is_empty(), "{:?}", report.dependencies);
}

// `a.yml` says it is `b`, whose own file says it is installed. That answer is
// not one about `a.yml`.
#[tokio::test]
async fn an_unanswered_package_named_like_an_installed_one_is_still_a_gap() {
    let temp = TempDir::new().unwrap();
    std::fs::write(
        temp.path().join("a.yml"),
        "name: b\nenvironments:\n  test:\n    install: install-a\n    check: slow-check\n",
    )
    .unwrap();
    write_spec(temp.path(), "b", "install-b", Some("true"), "");
    let runner = FakeCommandRunner::new().succeeding("true", b"").erroring(
        "slow-check",
        selfie::commands::runner::CommandError::StdoutSpawn {
            command: "slow-check".to_string(),
        },
    );

    let service = create_service_test_service_with_runner(&temp, runner);
    let report = report(&collect_events(service.install_all(false).await).await);

    assert_eq!(report.gaps, [("a".to_string(), Coverage::Unanswered)]);
    assert_eq!(report.outcome, Outcome::Found);
}

// Each spec the run could not answer for is named by its file, spelled as the file
// is, whatever its `name:` says and whichever way it went unanswered.
#[tokio::test]
async fn an_unanswered_spec_is_named_by_its_file() {
    let temp = TempDir::new().unwrap();
    let environments = "environments:\n  test:\n    install: \"true\"\n    check: slow-check\n";
    for (file, name, extra) in [
        ("Slow", "other", ""),
        ("Refused", "another", "extras: {}\n"),
    ] {
        std::fs::write(
            temp.path().join(format!("{file}.yml")),
            format!("name: {name}\n{environments}{extra}"),
        )
        .unwrap();
    }
    let runner = FakeCommandRunner::new().erroring(
        "slow-check",
        selfie::commands::runner::CommandError::StdoutSpawn {
            command: "slow-check".to_string(),
        },
    );

    for dry_run in [true, false] {
        let service = create_service_test_service_with_runner(&temp, runner.clone());
        let report = report(&collect_events(service.install_all(dry_run).await).await);
        let named: Vec<&str> = report.gaps.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(named, ["Slow", "Refused"], "dry run {dry_run}");
    }
}

// A package with a blank install command can only be found installed. The scan
// got no such answer, so a dry run refuses what needs it, as a real run does.
#[tokio::test]
async fn a_dry_run_refuses_what_only_an_unanswered_check_could_allow() {
    let temp = TempDir::new().unwrap();
    write_spec(
        temp.path(),
        "a",
        "install-a",
        Some("check-a"),
        &needs(&["blank"]),
    );
    write_spec(temp.path(), "blank", "# TODO", Some("slow-check"), "");
    let runner = FakeCommandRunner::new().failing("check-a", b"").erroring(
        "slow-check",
        selfie::commands::runner::CommandError::StdoutSpawn {
            command: "slow-check".to_string(),
        },
    );

    for dry_run in [true, false] {
        let service = create_service_test_service_with_runner(&temp, runner.clone());
        let report = report(&collect_events(service.install_all(dry_run).await).await);
        assert_eq!(report.failed, ["blank"], "dry run {dry_run}");
        assert_eq!(report.not_tried, ["a"], "dry run {dry_run}");
        assert!(report.installed.is_empty(), "dry run {dry_run}");
    }
}
