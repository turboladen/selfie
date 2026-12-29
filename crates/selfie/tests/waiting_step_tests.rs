// Which progress steps wait on something outside selfie.
//
// A step is `Waiting` only where a configured command actually starts, and its
// message names what it waits on. Each site has a control where no command
// runs, so a site that marks every step `Waiting` fails too.

use selfie::parts::values_of;
use tempfile::TempDir;
use test_common::{collect_events, create_service_test_service};

use selfie::package::{
    event::{EnvironmentStatus, PackageEvent, StepEnding, StepKind},
    service::{InstallOptions, PackageService},
};

fn write_spec(dir: &TempDir, name: &str, environment_body: &str) {
    std::fs::write(
        dir.path().join(format!("{name}.yaml")),
        format!("name: {name}\nenvironments:\n  test:\n{environment_body}"),
    )
    .unwrap();
}

// The message of each waiting step. Also asserts that every waiting step ends
// exactly once, after it starts, so each test pins that for its site.
fn waiting(events: &[PackageEvent]) -> Vec<String> {
    let mut messages = Vec::new();
    for (at, event) in events.iter().enumerate() {
        if let PackageEvent::Progress {
            kind: StepKind::Waiting(id),
            message,
            ..
        } = event
        {
            let ends: Vec<usize> = events
                .iter()
                .enumerate()
                .filter(|(_, e)| matches!(e, PackageEvent::StepEnded { step, .. } if step == id))
                .map(|(i, _)| i)
                .collect();
            assert_eq!(ends.len(), 1, "{message:?} must end once: {events:#?}");
            assert!(ends[0] > at, "{message:?} ends before it starts");
            messages.push(message.to_string());
        }
    }
    messages
}

fn endings(events: &[PackageEvent]) -> Vec<StepEnding> {
    events
        .iter()
        .filter_map(|e| match e {
            PackageEvent::StepEnded { ending, .. } => Some(*ending),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_check_waits_on_its_check_command_and_names_the_package() {
    let dir = TempDir::new().unwrap();
    write_spec(&dir, "bat", "    install: \"true\"\n    check: \"true\"\n");
    let service = create_service_test_service(&dir);

    let events = collect_events(service.check("bat").await).await;

    let waits = waiting(&events);
    assert_eq!(waits.len(), 1, "{events:#?}");
    assert!(waits[0].contains("check command for bat"), "{waits:?}");
}

// Control: an install asks whether the package is already installed, through
// the same check step, before it knows whether a check command exists. With
// none, that step runs nothing, so the install command is the only wait.
#[tokio::test]
async fn a_check_step_with_no_check_command_does_not_wait() {
    let dir = TempDir::new().unwrap();
    write_spec(&dir, "bat", "    install: \"true\"\n");
    let service = create_service_test_service(&dir);

    let events = collect_events(service.install("bat", InstallOptions::default()).await).await;

    let waits = waiting(&events);
    assert_eq!(waits.len(), 1, "{events:#?}");
    assert!(waits[0].contains("install command for bat"), "{waits:?}");
}

#[tokio::test]
async fn an_installed_by_check_waits_on_its_installed_by_command_and_names_the_package() {
    let dir = TempDir::new().unwrap();
    write_spec(
        &dir,
        "bat",
        "    install: \"true\"\n    installed_by: \"echo brew\"\n",
    );
    let service = create_service_test_service(&dir);

    let events = collect_events(service.installed_by("bat").await).await;

    let waits = waiting(&events);
    assert_eq!(waits.len(), 1, "{events:#?}");
    assert!(
        waits[0].contains("installed-by command for bat"),
        "{waits:?}"
    );
}

// Control: with no installed-by command nothing runs, so nothing waits.
#[tokio::test]
async fn an_installed_by_check_with_no_installed_by_command_does_not_wait() {
    let dir = TempDir::new().unwrap();
    write_spec(&dir, "bat", "    install: \"true\"\n");
    let service = create_service_test_service(&dir);

    let events = collect_events(service.installed_by("bat").await).await;

    assert!(waiting(&events).is_empty(), "{events:#?}");
}

// One waiting line per package, each naming its own, so N lines are not N copies
// of one.
#[tokio::test]
async fn an_installed_by_check_of_every_package_names_each_one() {
    let dir = TempDir::new().unwrap();
    write_spec(
        &dir,
        "bat",
        "    install: \"true\"\n    installed_by: \"echo brew\"\n",
    );
    write_spec(
        &dir,
        "fd",
        "    install: \"true\"\n    installed_by: \"echo brew\"\n",
    );
    let service = create_service_test_service(&dir);

    let events = collect_events(service.installed_by_all().await).await;

    let mut waits = waiting(&events);
    waits.sort();
    assert_eq!(waits.len(), 2, "{events:#?}");
    assert!(
        waits[0].contains("for bat") && waits[1].contains("for fd"),
        "{waits:?}"
    );
}

#[tokio::test]
async fn an_install_waits_on_its_install_command_and_names_the_package() {
    let dir = TempDir::new().unwrap();
    write_spec(&dir, "bat", "    install: \"true\"\n");
    let service = create_service_test_service(&dir);

    let events = collect_events(service.install("bat", InstallOptions::default()).await).await;

    assert!(
        waiting(&events)
            .iter()
            .any(|message| message.contains("install command for bat")),
        "{events:#?}"
    );
}

#[tokio::test]
async fn a_status_waits_on_the_check_commands_it_runs() {
    let dir = TempDir::new().unwrap();
    write_spec(&dir, "bat", "    install: \"true\"\n    check: \"true\"\n");
    let service = create_service_test_service(&dir);

    let events = collect_events(service.status("bat").await).await;

    let waits = waiting(&events);
    assert_eq!(waits.len(), 1, "{events:#?}");
    assert!(waits[0].contains("bat"), "{waits:?}");
}

// With no check command, the status still waits on the login shell for its
// `PATH`.
#[tokio::test]
async fn a_status_with_nothing_to_check_waits_on_the_program_lookup() {
    let dir = TempDir::new().unwrap();
    write_spec(&dir, "bat", "    install: \"true\"\n");
    let service = create_service_test_service(&dir);

    let events = collect_events(service.status("bat").await).await;

    assert_eq!(
        waiting(&events),
        ["Looking for installed programs".to_string()]
    );
}

// Dependencies and recommends with no check command add nothing to wait on.
#[tokio::test]
async fn a_status_whose_dependencies_have_no_check_waits_on_the_program_lookup() {
    let dir = TempDir::new().unwrap();
    write_spec(
        &dir,
        "top",
        "    install: \"true\"\n    dependencies: [nocheck]\n    recommends: [nocheck2]\n",
    );
    write_spec(&dir, "nocheck", "    install: \"true\"\n");
    write_spec(&dir, "nocheck2", "    install: \"true\"\n");
    let service = create_service_test_service(&dir);

    let events = collect_events(service.status("top").await).await;

    assert_eq!(
        waiting(&events),
        ["Looking for installed programs".to_string()]
    );
}

// The step names exactly the packages whose check runs, and the statuses keep
// the order the spec lists the dependencies in.
#[tokio::test]
async fn a_status_names_only_the_checks_it_runs() {
    let dir = TempDir::new().unwrap();
    write_spec(
        &dir,
        "mixed",
        "    install: \"true\"\n    check: \"true\"\n    dependencies: [nocheck, withcheck, alsocheck]\n",
    );
    write_spec(&dir, "nocheck", "    install: \"true\"\n");
    write_spec(
        &dir,
        "withcheck",
        "    install: \"true\"\n    check: \"false\"\n",
    );
    write_spec(
        &dir,
        "alsocheck",
        "    install: \"true\"\n    check: \"true\"\n",
    );
    let service = create_service_test_service(&dir);

    let events = collect_events(service.status("mixed").await).await;

    assert_eq!(
        waiting(&events),
        vec!["Running the check commands for mixed, withcheck, alsocheck".to_string()]
    );
    // Each status beside its own name: the two checks answer differently, so a
    // status put back against the wrong dependency shows.
    let statuses: Vec<(&str, &EnvironmentStatus)> = events
        .iter()
        .find_map(|e| match e {
            PackageEvent::EnvironmentStatusChecked {
                environment_status, ..
            } => Some(
                environment_status
                    .dependency_statuses
                    .iter()
                    .map(|d| (d.name.as_str(), &d.status))
                    .collect(),
            ),
            _ => None,
        })
        .expect("a status");
    let names: Vec<&str> = statuses.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, ["nocheck", "withcheck", "alsocheck"]);
    assert!(
        matches!(statuses[0].1, EnvironmentStatus::Unknown(_)),
        "{statuses:?}"
    );
    assert!(
        matches!(statuses[1].1, EnvironmentStatus::NotInstalled { .. }),
        "{statuses:?}"
    );
    assert!(
        matches!(statuses[2].1, EnvironmentStatus::Installed),
        "{statuses:?}"
    );
}

#[tokio::test]
async fn a_listing_waits_on_its_check_commands_and_counts_them() {
    let dir = TempDir::new().unwrap();
    write_spec(&dir, "bat", "    install: \"true\"\n    check: \"true\"\n");
    write_spec(&dir, "fd", "    install: \"true\"\n");
    let service = create_service_test_service(&dir);

    let events = collect_events(
        service
            .list(selfie::package::ListScope::CurrentEnvironment)
            .await,
    )
    .await;

    assert_eq!(waiting(&events), vec!["Checking 1 package".to_string()]);
}

// With no check command to run, the listing still waits on the login shell for
// its `PATH`.
#[tokio::test]
async fn a_listing_with_no_check_commands_waits_on_the_program_lookup() {
    let dir = TempDir::new().unwrap();
    write_spec(&dir, "fd", "    install: \"true\"\n");
    let service = create_service_test_service(&dir);

    let events = collect_events(
        service
            .list(selfie::package::ListScope::CurrentEnvironment)
            .await,
    )
    .await;

    assert_eq!(
        waiting(&events),
        ["Looking for installed programs".to_string()]
    );
}

// Control: no package is for this environment, so the listing runs nothing.
#[tokio::test]
async fn a_listing_of_other_environments_does_not_wait() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("fd.yml"),
        "name: fd\nenvironments:\n  other:\n    install: \"true\"\n",
    )
    .unwrap();
    let service = create_service_test_service(&dir);

    let events = collect_events(
        service
            .list(selfie::package::ListScope::AllEnvironments)
            .await,
    )
    .await;

    assert!(waiting(&events).is_empty(), "{events:#?}");
}

// A check that reports "not installed" gave its answer: its step succeeded.
#[tokio::test]
async fn a_check_that_answers_no_still_succeeds() {
    let dir = TempDir::new().unwrap();
    write_spec(&dir, "bat", "    install: \"true\"\n    check: \"false\"\n");
    let service = create_service_test_service(&dir);

    let events = collect_events(service.check("bat").await).await;

    waiting(&events);
    assert_eq!(endings(&events), vec![StepEnding::Succeeded], "{events:#?}");
}

// An install command that exits non-zero ends its step as failed.
#[tokio::test]
async fn a_failing_install_ends_its_step_as_failed() {
    let dir = TempDir::new().unwrap();
    write_spec(&dir, "bat", "    install: \"false\"\n");
    let service = create_service_test_service(&dir);

    let events = collect_events(service.install("bat", InstallOptions::default()).await).await;

    waiting(&events);
    assert_eq!(endings(&events), vec![StepEnding::Failed], "{events:#?}");
}

// A step ends before the answer it produced is sent, so a consumer closes the
// step's line before it shows the answer.
#[tokio::test]
async fn a_step_ends_before_its_answer_is_sent() {
    let dir = TempDir::new().unwrap();
    write_spec(&dir, "bat", "    install: \"true\"\n    check: \"true\"\n");
    let service = create_service_test_service(&dir);

    let position = |events: &[PackageEvent], answer: fn(&PackageEvent) -> bool| {
        let ended = events
            .iter()
            .position(|e| matches!(e, PackageEvent::StepEnded { .. }))
            .expect("a step ended");
        let answered = events.iter().position(answer).expect("an answer was sent");
        (ended, answered)
    };

    let events = collect_events(service.check("bat").await).await;
    let (ended, answered) = position(&events, |e| {
        matches!(e, PackageEvent::CheckResultCompleted { .. })
    });
    assert!(ended < answered, "{events:#?}");

    let events = collect_events(service.status("bat").await).await;
    let (ended, answered) = position(&events, |e| {
        matches!(e, PackageEvent::EnvironmentStatusChecked { .. })
    });
    assert!(ended < answered, "{events:#?}");
}

// Every step about a package names it as a name, so a terminal can show an
// invisible character in it. The steps of selfie's own words name nothing.
#[tokio::test]
async fn a_step_names_its_package_as_a_name() {
    let dir = TempDir::new().unwrap();
    write_spec(
        &dir,
        "bat",
        "    install: \"true\"\n    check: \"test -e there || { touch there; false; }\"\n    \
         installed_by: \"echo brew\"\n",
    );
    // With a blank install command, a package's check runs before any install.
    write_spec(&dir, "fd", "    install: \"\"\n    check: \"true\"\n");
    write_spec(
        &dir,
        "rg",
        "    install: \"\"\n    check: \"true\"\n    dependencies: [fd]\n",
    );
    let service = create_service_test_service(&dir);
    // Each step that says something about a value, with the values it names.
    let named = |events: &[PackageEvent]| -> Vec<(String, Vec<String>)> {
        events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::Progress { message, .. } => {
                    let text = message.to_string();
                    ["bat", "fd", "rg"]
                        .iter()
                        .any(|name| text.contains(name))
                        .then(|| (text, values_of(message)))
                }
                _ => None,
            })
            .collect()
    };
    let step = |text: &str, names: &[&str]| {
        let names = names.iter().map(ToString::to_string).collect();
        (text.to_string(), names)
    };

    let events = collect_events(service.install("bat", InstallOptions::default()).await).await;
    assert_eq!(
        named(&events),
        [
            step("Fetching package: bat", &["bat"]),
            step("Checking whether bat is already installed", &["bat"]),
            step("Running the install command for bat", &["bat"]),
            step("Verifying the installation of bat", &["bat"]),
        ],
        "{events:#?}"
    );
    let events = collect_events(service.check("bat").await).await;
    assert_eq!(
        named(&events),
        [step("Running the check command for bat", &["bat"])]
    );
    let events = collect_events(service.installed_by("bat").await).await;
    assert_eq!(
        named(&events),
        [
            step("Fetching package: bat", &["bat"]),
            step("Running the installed-by command for bat", &["bat"]),
        ]
    );
    let events = collect_events(service.install("rg", InstallOptions::default()).await).await;
    assert_eq!(
        named(&events),
        [
            step("Checking whether fd is already installed", &["fd"]),
            step("Checking whether rg is already installed", &["rg"]),
            step("Fetching package: fd", &["fd"]),
            step("Fetching package: rg", &["rg"]),
        ],
        "{events:#?}"
    );
    let events = collect_events(service.status("rg").await).await;
    assert_eq!(
        named(&events),
        [step("Running the check commands for rg, fd", &["rg", "fd"])]
    );
}
