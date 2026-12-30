//! Integration tests for the package service layer business logic
//!
//! These tests focus on testing the business logic of the service layer
//! using real implementations but controlled test data. They verify that:
//!
//! 1. **Service Layer Business Logic**: Tests the core business logic without mocking
//! 2. **Event Generation**: Verifies proper event emission and metadata
//! 3. **Error Handling**: Tests various failure scenarios and error propagation
//! 4. **Progress Tracking**: Ensures operations emit proper progress events
//! 5. **Data Flow**: Validates that operations produce expected structured data
//!
//! These tests complement the unit tests by testing the full service layer
//! integration with real file system and command runner implementations.

use futures::StreamExt;
use tempfile::TempDir;
use test_common::{
    assert_failed_answer, assert_failed_operation, assert_successful_operation, collect_events,
    create_circular_dependency, create_dependency_chain, create_service_install_test_package_file,
    create_service_install_test_package_file_with_note, create_service_invalid_package_file,
    create_service_test_package_file, create_service_test_package_file_with_deps,
    create_service_test_service, get_operation_result,
};

use selfie::package::{
    ListScope,
    event::{DependencyFailure, OperationFailure, OperationResult, PackageEvent},
    service::{InstallOptions, PackageService, SpecService},
};

fn create_test_package_file(dir: &TempDir, name: &str, has_check: bool) -> std::path::PathBuf {
    create_service_test_package_file(dir, name, has_check)
}

fn create_invalid_package_file(dir: &TempDir, name: &str) -> std::path::PathBuf {
    create_service_invalid_package_file(dir, name)
}

// Event processing helpers are now provided by test_common crate

#[tokio::test]
async fn test_service_check_success() {
    // Arrange
    let temp_dir = TempDir::new().unwrap();
    create_test_package_file(&temp_dir, "test-package", true);
    let service = create_service_test_service(&temp_dir);

    // Act
    let stream = service.check("test-package").await;
    let events = collect_events(stream).await;

    // Assert
    assert_successful_operation(&events);

    // Verify we have the expected number of progress events for check operation
    let progress_events: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, PackageEvent::Progress { .. }))
        .collect();
    assert_eq!(
        progress_events.len(),
        3,
        "Should have 3 progress events for check operation"
    );
}

#[tokio::test]
async fn test_service_check_package_not_found() {
    // Arrange
    let temp_dir = TempDir::new().unwrap();
    // Don't create any package files
    let service = create_service_test_service(&temp_dir);

    // Act
    let stream = service.check("non-existent-package").await;
    let events = collect_events(stream).await;

    // Assert
    assert_failed_operation(&events);
}

#[tokio::test]
async fn test_service_check_no_check_command() {
    // Arrange
    let temp_dir = TempDir::new().unwrap();
    create_test_package_file(&temp_dir, "no-check-package", false);
    let service = create_service_test_service(&temp_dir);

    // Act
    let stream = service.check("no-check-package").await;
    let events = collect_events(stream).await;

    // Assert
    // The service should fail when no check command is defined
    let result = get_operation_result(&events);
    assert!(result.is_some());
    assert!(matches!(result, Some(OperationResult::Failure(_))));

    // Should have exactly one completed event with failure
    let completed_events: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, PackageEvent::Completed { .. }))
        .collect();
    assert_eq!(
        completed_events.len(),
        1,
        "Should have exactly one completed event"
    );
}

#[tokio::test]
async fn test_service_install_success() {
    // Arrange
    let temp_dir = TempDir::new().unwrap();
    let _ = create_service_install_test_package_file(&temp_dir, "install-package");
    let service = create_service_test_service(&temp_dir);

    // Act
    let stream = service
        .install("install-package", InstallOptions::default())
        .await;
    let events = collect_events(stream).await;

    // Assert
    assert_successful_operation(&events);

    // Verify we have progress events for install (should be 7 steps)
    let progress_events: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, PackageEvent::Progress { .. }))
        .collect();
    assert_eq!(
        progress_events.len(),
        8,
        "Should have 8 progress events for install operation (1 dep resolve + 7 install steps)"
    );
}

#[tokio::test]
async fn test_service_list_packages() {
    // Arrange
    let temp_dir = TempDir::new().unwrap();
    create_test_package_file(&temp_dir, "package-one", true);
    create_test_package_file(&temp_dir, "package-two", false);
    create_invalid_package_file(&temp_dir, "invalid-package");
    let service = create_service_test_service(&temp_dir);

    // Act
    let stream = PackageService::list(&service, ListScope::CurrentEnvironment).await;
    let events = collect_events(stream).await;

    // Assert
    assert_successful_operation(&events);

    // Should have package list data
    let list_events: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, PackageEvent::PackageListLoaded { .. }))
        .collect();
    assert_eq!(
        list_events.len(),
        1,
        "Should have exactly one package list event"
    );

    if let PackageEvent::PackageListLoaded { package_list, .. } = &list_events[0] {
        // Should have 2 valid packages
        assert_eq!(package_list.valid_packages.len(), 2);

        // Should have 1 invalid package
        assert_eq!(package_list.invalid_packages.len(), 1);

        // Packages should be sorted alphabetically
        assert_eq!(package_list.valid_packages[0].name, "package-one");
        assert_eq!(package_list.valid_packages[1].name, "package-two");

        // Verify invalid package is listed
        assert_eq!(
            package_list.invalid_packages[0]
                .package_path()
                .display()
                .to_string(),
            format!("{}/invalid-package.yml", temp_dir.path().display())
        );
    } else {
        panic!("Expected PackageListLoaded event");
    }
}

// Test the spec_info service with a real package file
// This verifies that package definition info is correctly extracted
#[tokio::test]
async fn test_service_spec_info_package() {
    // Arrange
    let temp_dir = TempDir::new().unwrap();
    create_test_package_file(&temp_dir, "info-package", true);
    let service = create_service_test_service(&temp_dir);

    // Act
    let stream = service.spec_info("info-package").await;
    let events = collect_events(stream).await;

    // Assert
    assert_successful_operation(&events);

    // Should have package info data
    let info_events: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, PackageEvent::PackageInfoLoaded { .. }))
        .collect();
    assert_eq!(
        info_events.len(),
        1,
        "Should have exactly one package info event"
    );

    if let PackageEvent::PackageInfoLoaded { package_info, .. } = &info_events[0] {
        assert_eq!(package_info.name, "info-package");
        assert_eq!(package_info.current_environment, "test");
        assert!(package_info.environments.contains(&"test".to_string()));
    } else {
        panic!("Expected PackageInfoLoaded event");
    }

    // spec_info does NOT check environment status — no EnvironmentStatusChecked events
    let env_status_events: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, PackageEvent::EnvironmentStatusChecked { .. }))
        .collect();
    assert_eq!(
        env_status_events.len(),
        0,
        "spec_info should not emit environment status events"
    );
}

// Test the validate service with a well-formed package
// This verifies that validation logic works correctly for valid packages
#[tokio::test]
async fn test_service_validate_package() {
    // Arrange
    let temp_dir = TempDir::new().unwrap();
    create_test_package_file(&temp_dir, "valid-package", true);
    let service = create_service_test_service(&temp_dir);

    // Act
    let stream = service.validate("valid-package", None).await;
    let events = collect_events(stream).await;

    // Assert
    assert_successful_operation(&events);

    // Should have validation result data
    let validation_events: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, PackageEvent::ValidationResultCompleted { .. }))
        .collect();
    assert_eq!(
        validation_events.len(),
        1,
        "Should have exactly one validation result event"
    );
}

// Each `spec validate` row carries the spec's own outcome: Failed for a spec
// with errors, Found for one with warnings.
#[tokio::test]
async fn validate_sends_the_specs_own_outcome() {
    use selfie::package::event::Outcome;

    let temp_dir = TempDir::new().unwrap();
    std::fs::write(
        temp_dir.path().join("badurl.yml"),
        "name: badurl\nhomepage: not-a-url\nenvironments:\n  test:\n    install: \"true\"\n",
    )
    .unwrap();
    std::fs::write(
        temp_dir.path().join("blank.yml"),
        "name: blank\nenvironments:\n  test:\n    install: \"\"\n",
    )
    .unwrap();
    let service = create_service_test_service(&temp_dir);

    for (name, expected) in [("badurl", Outcome::Failed), ("blank", Outcome::Found)] {
        let events = collect_events(service.validate(name, None).await).await;

        let outcomes: Vec<Outcome> = events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::ValidationResultCompleted {
                    validation_result, ..
                } => Some(validation_result.outcome),
                _ => None,
            })
            .collect();
        assert_eq!(outcomes, [expected], "{name}: {events:?}");
    }
}

// Test that all events have proper metadata and operation context
// This verifies the event system works correctly across the service layer
#[tokio::test]
async fn test_service_event_metadata() {
    // Arrange
    let temp_dir = TempDir::new().unwrap();
    create_test_package_file(&temp_dir, "metadata-test", true);
    let service = create_service_test_service(&temp_dir);

    // Act
    let stream = service.check("metadata-test").await;
    let events = collect_events(stream).await;

    // Assert - verify all events have proper metadata
    for event in &events {
        match event {
            PackageEvent::Started { operation_info, .. }
            | PackageEvent::Progress { operation_info, .. }
            | PackageEvent::Completed { operation_info, .. } => {
                assert_eq!(operation_info.package_name, "metadata-test");
                assert_eq!(operation_info.environment, "test");
            }
            PackageEvent::Debug { message, .. } => {
                // Debug events don't have operation_info in all cases, that's OK
                assert!(!message.is_empty());
            }
            PackageEvent::Trace { message, .. } => {
                // Trace events don't have operation_info in all cases, that's OK
                assert!(!message.is_empty());
            }
            _ => {
                // Other events may or may not have metadata, that's implementation dependent
            }
        }
    }
}

// Test error handling when operations fail
// This verifies that failures are properly handled and communicated through events
#[tokio::test]
async fn test_service_error_handling() {
    // Arrange
    let temp_dir = TempDir::new().unwrap();
    // Don't create any package files - this will cause repository errors
    let service = create_service_test_service(&temp_dir);

    // Act - try to check a non-existent package
    let stream = service.check("non-existent").await;
    let events = collect_events(stream).await;

    // Assert
    assert_failed_operation(&events);

    // Should still have started and completed events even for failures
    let started_events: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, PackageEvent::Started { .. }))
        .collect();
    assert_eq!(
        started_events.len(),
        1,
        "Should have started event even for failures"
    );

    let completed_events: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, PackageEvent::Completed { .. }))
        .collect();
    assert_eq!(
        completed_events.len(),
        1,
        "Should have completed event even for failures"
    );
}

// === Dependency chain integration tests ===

// Test installing a package with a single dependency.
// Both packages should be installed in the correct order.
#[tokio::test]
async fn test_service_install_single_dependency() {
    let temp_dir = TempDir::new().unwrap();
    // B has no deps, A depends on B
    let _ = create_service_test_package_file_with_deps(&temp_dir, "dep-b", &[]);
    let _ = create_service_test_package_file_with_deps(&temp_dir, "dep-a", &["dep-b"]);
    let service = create_service_test_service(&temp_dir);

    let stream = service.install("dep-a", InstallOptions::default()).await;
    let events = collect_events(stream).await;

    assert_successful_operation(&events);
}

// Test installing a package with a chain of dependencies (A->B->C).
// All three packages should be installed in dependency order.
#[tokio::test]
async fn test_service_install_chain_dependencies() {
    let temp_dir = TempDir::new().unwrap();
    create_dependency_chain(&temp_dir, &["chain-a", "chain-b", "chain-c"]);
    let service = create_service_test_service(&temp_dir);

    let stream = service.install("chain-a", InstallOptions::default()).await;
    let events = collect_events(stream).await;

    assert_successful_operation(&events);
}

// Test that installing a package with a missing dependency fails
// with a DependencyError::MissingDependency.
#[tokio::test]
async fn test_service_install_missing_dependency() {
    let temp_dir = TempDir::new().unwrap();
    // A depends on "nonexistent" which doesn't exist
    let _ =
        create_service_test_package_file_with_deps(&temp_dir, "missing-dep-a", &["nonexistent"]);
    let service = create_service_test_service(&temp_dir);

    let stream = service
        .install("missing-dep-a", InstallOptions::default())
        .await;
    let events = collect_events(stream).await;

    let result = get_operation_result(&events).expect("Should have an operation result");
    match result {
        OperationResult::Failure(failure) => {
            assert!(
                failure.is_dependency_error(),
                "Expected dependency error, got: {failure}"
            );
        }
        _ => panic!("Expected failure result"),
    }
}

// Test that circular dependencies are detected and produce a clear error.
#[tokio::test]
async fn test_service_install_circular_dependency() {
    let temp_dir = TempDir::new().unwrap();
    create_circular_dependency(&temp_dir, &["cycle-a", "cycle-b"]);
    let service = create_service_test_service(&temp_dir);

    let stream = service.install("cycle-a", InstallOptions::default()).await;
    let events = collect_events(stream).await;

    let result = get_operation_result(&events).expect("Should have an operation result");
    match result {
        OperationResult::Failure(failure) => {
            assert!(
                failure.is_dependency_error(),
                "Expected dependency error, got: {failure}"
            );
            match failure.dependency_failure().unwrap() {
                selfie::package::event::DependencyFailure::CircularDependency { cycle, .. } => {
                    assert!(cycle.len() >= 2, "Cycle should have at least 2 entries");
                }
                _ => panic!("Expected CircularDependency"),
            }
        }
        _ => panic!("Expected failure result"),
    }
}

// Test that already-installed dependencies are skipped gracefully.
#[tokio::test]
async fn test_service_install_already_installed_dependency() {
    let temp_dir = TempDir::new().unwrap();
    // Create B and A where A depends on B
    let _ = create_service_test_package_file_with_deps(&temp_dir, "installed-b", &[]);
    let _ = create_service_test_package_file_with_deps(&temp_dir, "installed-a", &["installed-b"]);
    let service = create_service_test_service(&temp_dir);

    // Install B first
    let stream = service
        .install("installed-b", InstallOptions::default())
        .await;
    let events = collect_events(stream).await;
    assert_successful_operation(&events);

    // Now install A — B should be detected as already installed
    let stream = service
        .install("installed-a", InstallOptions::default())
        .await;
    let events = collect_events(stream).await;
    assert_successful_operation(&events);
}

// Test that PackageListReady is emitted before any PackageListItemCompleted,
// and PackageListLoaded is emitted after all PackageListItemCompleted events.
#[tokio::test]
async fn test_package_list_ready_emitted_before_item_completed() {
    let temp_dir = TempDir::new().unwrap();

    // Create a couple of test packages
    let _ = create_service_test_package_file(&temp_dir, "alpha-pkg", true);
    let _ = create_service_test_package_file(&temp_dir, "beta-pkg", true);

    let service = create_service_test_service(&temp_dir);
    let mut stream = PackageService::list(&service, ListScope::CurrentEnvironment).await;

    let mut saw_ready = false;
    let mut saw_item_before_ready = false;
    let mut saw_loaded = false;
    let mut saw_item_after_loaded = false;
    let mut ready_names = Vec::new();

    while let Some(event) = stream.next().await {
        match &event {
            PackageEvent::PackageListReady { packages, .. } => {
                saw_ready = true;
                ready_names.clone_from(packages);
            }
            PackageEvent::PackageListItemCompleted { .. } => {
                if !saw_ready {
                    saw_item_before_ready = true;
                }
                if saw_loaded {
                    saw_item_after_loaded = true;
                }
            }
            PackageEvent::PackageListLoaded { .. } => {
                saw_loaded = true;
            }
            _ => {}
        }
    }

    assert!(saw_ready, "PackageListReady should be emitted");
    assert!(
        !saw_item_before_ready,
        "No PackageListItemCompleted should appear before PackageListReady"
    );
    assert!(saw_loaded, "PackageListLoaded should be emitted");
    assert!(
        !saw_item_after_loaded,
        "No PackageListItemCompleted should appear after PackageListLoaded"
    );
    assert_eq!(
        ready_names,
        ["alpha-pkg", "beta-pkg"],
        "PackageListReady should name both packages, sorted"
    );
}

// Test that PostInstallNote is emitted during a fresh install when the package has a note
#[tokio::test]
async fn test_service_install_emits_post_install_note() {
    // Arrange
    let temp_dir = TempDir::new().unwrap();
    let _ = create_service_install_test_package_file_with_note(
        &temp_dir,
        "noted-package",
        "Run 'source ~/.bashrc' to activate",
    );
    let service = create_service_test_service(&temp_dir);

    // Act
    let stream = service
        .install("noted-package", InstallOptions::default())
        .await;
    let events = collect_events(stream).await;

    // Assert
    assert_successful_operation(&events);

    // Verify PostInstallNote event was emitted
    let note_events: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, PackageEvent::PostInstallNote { .. }))
        .collect();
    assert_eq!(
        note_events.len(),
        1,
        "Should emit exactly one PostInstallNote event"
    );

    if let PackageEvent::PostInstallNote {
        package_name, note, ..
    } = &note_events[0]
    {
        assert_eq!(package_name, "noted-package");
        assert_eq!(note, "Run 'source ~/.bashrc' to activate");
    } else {
        panic!("Expected PostInstallNote event");
    }
}

// Test that PostInstallNote is NOT emitted when package is already installed
#[tokio::test]
async fn test_service_install_no_post_install_note_when_already_installed() {
    // Arrange
    let temp_dir = TempDir::new().unwrap();
    let _ = create_service_install_test_package_file_with_note(
        &temp_dir,
        "already-noted",
        "This note should not appear on reinstall",
    );
    let service = create_service_test_service(&temp_dir);

    // First install — should emit the note
    let stream = service
        .install("already-noted", InstallOptions::default())
        .await;
    let events = collect_events(stream).await;
    assert_successful_operation(&events);
    let note_count = events
        .iter()
        .filter(|e| matches!(e, PackageEvent::PostInstallNote { .. }))
        .count();
    assert_eq!(note_count, 1, "First install should emit PostInstallNote");

    // Second install — package is already installed, should NOT emit the note
    let stream = service
        .install("already-noted", InstallOptions::default())
        .await;
    let events = collect_events(stream).await;
    assert_successful_operation(&events);
    let note_count = events
        .iter()
        .filter(|e| matches!(e, PackageEvent::PostInstallNote { .. }))
        .count();
    assert_eq!(
        note_count, 0,
        "Second install should NOT emit PostInstallNote since package is already installed"
    );
}

// `install`, `check` and `installed-by` load a spec and then look up the environment's
// command in it. A key shadowing `environments:` makes that lookup miss, so the
// command they run is not the one the file's author wrote -- the install-side
// version of the harm deploy was taught to refuse.
//
// The fixture carries a real `environments:` as well as the shadowing key, so
// these tests exercise the unknown-key rule alone. A file with only
// `_environments:` would also be refused, for declaring no environment at all,
// and would pass these tests with the unknown-key rule deleted.
mod a_spec_selfie_cannot_read {
    use super::*;

    // The shadowing key appended to what `create_service_test_package_file`
    // writes for a working package, so the fixture differs from one every command
    // below accepts in exactly that key, however that helper changes. Differing
    // in one way is the whole point: a fixture that also lacks a check command is
    // refused for lacking one, and reports nothing about the rule under test.
    fn write_shadowed(dir: &TempDir, name: &str) {
        let file_path = create_test_package_file(dir, name, true);
        let mut content = std::fs::read_to_string(&file_path).unwrap();
        content.push_str("\n_environments:\n  test:\n    install: \"echo decoy\"\n");
        std::fs::write(&file_path, content).unwrap();
    }

    // The refusal names the key it refused over, which is what tells a reader
    // which of the file's rules they broke. Asserting on it is what separates
    // these tests from ones that pass on any failure at all -- a package that
    // fails to load, or an environment the config does not name, would satisfy a
    // bare "did it fail".
    // Matches the variant, not the sentence. A fixture that is refused for some
    // other reason -- a missing check command, a parse error -- renders a message
    // of its own, and a test satisfied by any failure mentioning the key would
    // accept it. The reason string is still checked, because which key selfie
    // objected to is data rather than wording.
    fn assert_refused_over_the_shadowing_key(events: &[PackageEvent]) {
        let reason = match get_operation_result(events).expect("the operation must complete") {
            OperationResult::Failure(OperationFailure::UnreadableSpec { reason, .. }) => {
                reason.to_string()
            }
            OperationResult::Failure(OperationFailure::DependencyError(
                DependencyFailure::UnreadableSpec { reason, .. },
            )) => reason.to_string(),
            other => panic!("the spec must be refused as unreadable, got: {other:?}"),
        };
        assert!(
            reason.contains("_environments"),
            "the refusal must name the key it refused over, got: {reason}"
        );
    }

    // The failure names the package that pulled the unreadable one in, so a user
    // who asked for one package is not handed the name of another with no way to
    // tell why selfie looked at it.
    fn assert_required_by(events: &[PackageEvent], expected: &str) {
        match get_operation_result(events).expect("the operation must complete") {
            OperationResult::Failure(OperationFailure::DependencyError(
                DependencyFailure::UnreadableSpec { required_by, .. },
            )) => assert_eq!(
                required_by.as_deref(),
                Some(expected),
                "the failure must name the package that required it"
            ),
            other => panic!("expected a dependency refusal, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn install_refuses_it() {
        let temp_dir = TempDir::new().unwrap();
        write_shadowed(&temp_dir, "shadowed");
        let service = create_service_test_service(&temp_dir);

        let events =
            collect_events(service.install("shadowed", InstallOptions::default()).await).await;

        assert_failed_operation(&events);
        assert_refused_over_the_shadowing_key(&events);
    }

    // A dependency's spec is read for its own `environments:` mapping, and a
    // shadowed one leaves the graph short rather than empty -- the root installs,
    // and what it needs does not. The root here is clean, so only the dependency
    // can be what stops the run.
    #[tokio::test]
    async fn install_refuses_a_dependency_carrying_it() {
        let temp_dir = TempDir::new().unwrap();
        let _ = create_service_test_package_file_with_deps(&temp_dir, "root", &["shadowed"]);
        write_shadowed(&temp_dir, "shadowed");
        let service = create_service_test_service(&temp_dir);

        let events = collect_events(service.install("root", InstallOptions::default()).await).await;

        assert_failed_operation(&events);
        assert_refused_over_the_shadowing_key(&events);
        assert_required_by(&events, "root");
    }

    #[tokio::test]
    async fn check_refuses_it() {
        let temp_dir = TempDir::new().unwrap();
        write_shadowed(&temp_dir, "shadowed");
        let service = create_service_test_service(&temp_dir);

        let events = collect_events(service.check("shadowed").await).await;

        assert_failed_operation(&events);
        assert_refused_over_the_shadowing_key(&events);
    }

    #[tokio::test]
    async fn installed_by_refuses_it() {
        let temp_dir = TempDir::new().unwrap();
        write_shadowed(&temp_dir, "shadowed");
        let service = create_service_test_service(&temp_dir);

        let events = collect_events(service.installed_by("shadowed").await).await;

        assert_failed_operation(&events);
        assert_refused_over_the_shadowing_key(&events);
    }

    // The one refused entry a listing reported, after asserting there is exactly
    // one: a listing that refused the clean spec as well would still hold this.
    fn only_refusal(refused: &[selfie::package::event::RefusedSpec]) -> String {
        assert_eq!(
            refused.len(),
            1,
            "exactly the shadowed spec is refused: {refused:?}"
        );
        assert_eq!(refused[0].package_name, "shadowed");
        assert!(
            refused[0].reason.to_string().contains("_environments"),
            "the refusal must name the key it refused over, got: {}",
            refused[0].reason
        );
        refused[0].reason.to_string()
    }

    // A listing is not refused for one spec in it. The shadowed spec leaves the
    // list of packages and joins the refusals, with or without `--all-environments`: without
    // it is where the spec would otherwise vanish, since the filter reads the
    // mapping the key shadows.
    #[tokio::test]
    async fn package_list_reports_it_as_refused() {
        for show_all in [false, true] {
            let temp_dir = TempDir::new().unwrap();
            write_shadowed(&temp_dir, "shadowed");
            create_test_package_file(&temp_dir, "clean", true);
            let service = create_service_test_service(&temp_dir);

            let scope = if show_all {
                ListScope::AllEnvironments
            } else {
                ListScope::CurrentEnvironment
            };
            let events = collect_events(PackageService::list(&service, scope).await).await;

            assert_successful_operation(&events);
            let data = events
                .iter()
                .find_map(|event| match event {
                    PackageEvent::PackageListLoaded { package_list, .. } => Some(package_list),
                    _ => None,
                })
                .expect("the listing must be sent");
            only_refusal(&data.refused);
            // The completion counts it too, since a consumer may read nothing else.
            let Some(OperationResult::Success(success)) = get_operation_result(&events) else {
                panic!("the listing must succeed");
            };
            let completion = success.to_string();
            assert!(completion.contains("1 refused package(s)"), "{completion}");
            let listed: Vec<&str> = data
                .valid_packages
                .iter()
                .map(|p| p.name.as_str())
                .collect();
            assert_eq!(listed, ["clean"], "show_all={show_all}");
            // No item is sent for it either, so its check command never ran.
            assert!(
                !events.iter().any(|event| matches!(
                    event,
                    PackageEvent::PackageListItemCompleted { package_item, .. }
                        if package_item.name == "shadowed"
                )),
                "show_all={show_all}"
            );
        }
    }

    #[tokio::test]
    async fn spec_list_reports_it_as_refused() {
        let temp_dir = TempDir::new().unwrap();
        write_shadowed(&temp_dir, "shadowed");
        create_test_package_file(&temp_dir, "clean", true);
        let service = create_service_test_service(&temp_dir);

        for show_all in [false, true] {
            let events = collect_events(SpecService::list(&service, show_all).await).await;
            assert_successful_operation(&events);
            let data = spec_list_data(&events);
            only_refusal(&data.refused);
            let Some(OperationResult::Success(success)) = get_operation_result(&events) else {
                panic!("the listing must succeed");
            };
            let completion = success.to_string();
            assert!(completion.contains("1 refused spec(s)"), "{completion}");
            assert!(data.specs.iter().all(|spec| spec.name != "shadowed"));
        }
    }

    // A search lists a refused spec as it lists a clean one: only when it
    // matches. Two refused specs, one matching, so a search ignoring its
    // pattern for refused specs lists both.
    #[tokio::test]
    async fn spec_search_reports_it_as_refused_only_when_it_matches() {
        let temp_dir = TempDir::new().unwrap();
        write_shadowed(&temp_dir, "shadowed");
        write_shadowed(&temp_dir, "unrelated");
        let service = create_service_test_service(&temp_dir);

        let events = collect_events(service.search("shad").await).await;
        assert_successful_operation(&events);
        only_refusal(&spec_list_data(&events).refused);

        let events = collect_events(service.search("no-such-pattern").await).await;
        assert_successful_operation(&events);
        let data = spec_list_data(&events);
        assert!(data.refused.is_empty(), "{:?}", data.refused);
        assert!(data.specs.is_empty());

        // The description comes from the file selfie refused, so a refused spec
        // is not matched on it. Both fixtures carry this description.
        let events = collect_events(service.search("service layer").await).await;
        let data = spec_list_data(&events);
        assert!(data.refused.is_empty(), "{:?}", data.refused);
    }

    fn spec_list_data(events: &[PackageEvent]) -> &selfie::package::event::SpecListData {
        events
            .iter()
            .find_map(|event| match event {
                PackageEvent::SpecListLoaded { spec_list, .. } => Some(spec_list),
                _ => None,
            })
            .expect("the listing must be sent")
    }

    // The rule follows the environments a listing shows. Without `--all-environments` it is
    // deploy's question here: a key only in 'work' leaves the spec readable, and a
    // spec declaring no environment is refused. With `--all-environments`, or in a search,
    // every environment is shown, so the key in 'work' refuses the spec too. A
    // spec declaring no environment is refused in both, as deploy refuses it in
    // every environment.
    fn write_mode_fixtures(dir: &TempDir) {
        std::fs::write(
            dir.path().join("partial.yml"),
            "name: partial\nenvironments:\n  test:\n    install: \"true\"\n  work:\n    \
             install: \"true\"\n    audt: x\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("noenv.yml"), "name: noenv\n").unwrap();
    }

    fn refused_names(refused: &[selfie::package::event::RefusedSpec]) -> Vec<&str> {
        let mut names: Vec<&str> = refused.iter().map(|r| r.package_name.as_str()).collect();
        names.sort_unstable();
        names
    }

    #[tokio::test]
    async fn listings_refuse_by_the_environments_they_show() {
        let temp_dir = TempDir::new().unwrap();
        write_mode_fixtures(&temp_dir);
        let service = create_service_test_service(&temp_dir);

        for (show_all, expected) in [(false, &["noenv"][..]), (true, &["noenv", "partial"])] {
            let scope = if show_all {
                ListScope::AllEnvironments
            } else {
                ListScope::CurrentEnvironment
            };
            let events = collect_events(PackageService::list(&service, scope).await).await;
            let data = events
                .iter()
                .find_map(|event| match event {
                    PackageEvent::PackageListLoaded { package_list, .. } => Some(package_list),
                    _ => None,
                })
                .expect("the listing must be sent");
            assert_eq!(
                refused_names(&data.refused),
                expected,
                "package list, all={show_all}"
            );

            let events = collect_events(SpecService::list(&service, show_all).await).await;
            let data = spec_list_data(&events);
            assert_eq!(
                refused_names(&data.refused),
                expected,
                "spec list, all={show_all}"
            );
        }

        let events = collect_events(service.search("part").await).await;
        assert_eq!(refused_names(&spec_list_data(&events).refused), ["partial"]);
        let events = collect_events(service.search("noenv").await).await;
        assert_eq!(refused_names(&spec_list_data(&events).refused), ["noenv"]);
    }

    #[tokio::test]
    async fn status_refuses_it() {
        let temp_dir = TempDir::new().unwrap();
        write_shadowed(&temp_dir, "shadowed");
        let service = create_service_test_service(&temp_dir);

        let events = collect_events(service.status("shadowed").await).await;

        assert_failed_operation(&events);
        assert_refused_over_the_shadowing_key(&events);
    }

    // The root is clean, so the dependency's status is the only place the
    // refusal can show. A status reporting the dependency from its decoy mapping
    // would read "not in current environment" or run the decoy's check.
    #[tokio::test]
    async fn status_reports_a_dependency_carrying_it_as_unknown() {
        let temp_dir = TempDir::new().unwrap();
        let _ = create_service_test_package_file_with_deps(&temp_dir, "root", &["shadowed"]);
        write_shadowed(&temp_dir, "shadowed");
        let service = create_service_test_service(&temp_dir);

        let events = collect_events(service.status("root").await).await;

        assert_successful_operation(&events);
        let statuses = events
            .iter()
            .find_map(|event| match event {
                PackageEvent::EnvironmentStatusChecked {
                    environment_status, ..
                } => Some(&environment_status.dependency_statuses),
                _ => None,
            })
            .expect("the root's status must be sent");
        assert_eq!(statuses.len(), 1);
        match &statuses[0].status {
            selfie::package::event::EnvironmentStatus::Unknown(
                unknown @ selfie::package::event::UnknownStatus::Refused { kind, .. },
            ) => {
                assert_eq!(
                    *kind,
                    selfie::package::event::RefusalKind::UnknownTopLevelKeys
                );
                let reason = unknown.to_string();
                assert!(
                    reason.starts_with("is refused: ") && reason.contains("_environments"),
                    "the status must say it is refused and name the key, got: {reason}"
                );
            }
            other => panic!("the dependency must be refused, got: {other:?}"),
        }
    }

    // Spec info describes the file rather than refusing to, and says why the
    // environments are missing. Exits 0: `spec validate` is the command whose
    // job is to fail over a file.
    #[tokio::test]
    async fn spec_info_describes_it_with_the_reason() {
        let temp_dir = TempDir::new().unwrap();
        write_shadowed(&temp_dir, "shadowed");
        let service = create_service_test_service(&temp_dir);

        let events = collect_events(service.spec_info("shadowed").await).await;

        assert_successful_operation(&events);
        let info = events
            .iter()
            .find_map(|event| match event {
                PackageEvent::PackageInfoLoaded { package_info, .. } => Some(package_info),
                _ => None,
            })
            .expect("the info must be sent");
        let reason = info
            .refusal
            .as_ref()
            .map(ToString::to_string)
            .expect("the refusal must be carried");
        assert!(reason.contains("_environments"), "got: {reason}");
        assert!(info.environments.is_empty(), "{:?}", info.environments);
        assert!(info.dotfiles.is_empty());
        assert_eq!(info.deploy_commands, 0);
    }

    // The same rule as every other command: a key in an environment this run
    // does not use leaves the spec readable here. Spec info shows it in full and
    // says, separately, that deploy would refuse it in that environment.
    #[tokio::test]
    async fn spec_info_shows_a_spec_refused_only_elsewhere_and_names_why() {
        let temp_dir = TempDir::new().unwrap();
        std::fs::write(
            temp_dir.path().join("partial.yml"),
            "name: partial\nenvironments:\n  test:\n    install: \"true\"\n    dotfiles:\n      \
             - source: t.conf\n        target: ~/.t\n  work:\n    install: \"true\"\n    \
             audt: x\n    dotfiles:\n      - source: w.conf\n        target: ~/.w\n",
        )
        .unwrap();
        let service = create_service_test_service(&temp_dir);

        let events = collect_events(service.spec_info("partial").await).await;

        assert_successful_operation(&events);
        let info = events
            .iter()
            .find_map(|event| match event {
                PackageEvent::PackageInfoLoaded { package_info, .. } => Some(package_info),
                _ => None,
            })
            .expect("the info must be sent");
        assert!(info.refusal.is_none(), "{:?}", info.refusal);
        let mut environments = info.environments.clone();
        environments.sort();
        assert_eq!(environments, ["test", "work"]);
        let elsewhere = info
            .refusal_elsewhere
            .as_ref()
            .map(ToString::to_string)
            .expect("the other environment's refusal must be carried");
        assert!(
            elsewhere.contains("work") && elsewhere.contains("audt"),
            "{elsewhere}"
        );
        // Each entry says whether deploy would deploy it where it is declared.
        let refused: Vec<(Option<&str>, bool)> = info
            .dotfiles
            .iter()
            .map(|d| (d.environment.as_deref(), d.refused))
            .collect();
        assert_eq!(refused, [(Some("test"), false), (Some("work"), true)]);
    }

    // The controls. A guard that refuses everything passes every test above and
    // is worse than no guard at all, so the same spec without the key has to
    // reach each of the three commands.
    #[tokio::test]
    async fn the_same_spec_without_the_key_still_installs() {
        let temp_dir = TempDir::new().unwrap();
        create_test_package_file(&temp_dir, "clean", true);
        let service = create_service_test_service(&temp_dir);

        let events =
            collect_events(service.install("clean", InstallOptions::default()).await).await;

        assert_successful_operation(&events);
    }

    #[tokio::test]
    async fn the_same_spec_without_the_key_still_checks() {
        let temp_dir = TempDir::new().unwrap();
        create_test_package_file(&temp_dir, "clean", true);
        let service = create_service_test_service(&temp_dir);

        let events = collect_events(service.check("clean").await).await;

        assert_successful_operation(&events);
    }

    #[tokio::test]
    async fn the_same_spec_without_the_key_still_reports_status() {
        let temp_dir = TempDir::new().unwrap();
        create_test_package_file(&temp_dir, "clean", true);
        let service = create_service_test_service(&temp_dir);

        let events = collect_events(service.status("clean").await).await;

        assert_successful_operation(&events);
    }

    #[tokio::test]
    async fn the_same_spec_without_the_key_still_has_its_environments_in_spec_info() {
        let temp_dir = TempDir::new().unwrap();
        create_test_package_file(&temp_dir, "clean", true);
        let service = create_service_test_service(&temp_dir);

        let events = collect_events(service.spec_info("clean").await).await;

        let info = events
            .iter()
            .find_map(|event| match event {
                PackageEvent::PackageInfoLoaded { package_info, .. } => Some(package_info),
                _ => None,
            })
            .expect("the info must be sent");
        assert!(info.refusal.is_none());
        assert!(!info.environments.is_empty());
    }

    // A refused spec's reason, whole, as each command hands it on: a check's
    // failure, spec info's refusal, and a listing's refused row and its gap. Each
    // is read through `to_string`, so the pins hold whatever type carries it.
    #[tokio::test]
    async fn a_refused_specs_reason_keeps_its_words() {
        let temp_dir = TempDir::new().unwrap();
        std::fs::write(
            temp_dir.path().join("hostile.yml"),
            "name: hostile\nenvironments:\n  test:\n    install: \"true\"\n    \
             check: \"true\"\n    \"w\\u200Bk\": 1\n",
        )
        .unwrap();
        let service = create_service_test_service(&temp_dir);
        let reason = "in environment 'test': unknown field 'w\u{200B}k'; expected one of: \
                      install, check, installed_by, dependencies, recommends, dotfiles";

        let events = collect_events(service.check("hostile").await).await;
        let Some(OperationResult::Failure(failure)) = get_operation_result(&events) else {
            panic!("the check must fail: {events:?}");
        };
        assert_eq!(
            failure.to_string(),
            format!("Cannot use package `hostile`: {reason}")
        );

        let events = collect_events(service.spec_info("hostile").await).await;
        let info = events
            .iter()
            .find_map(|event| match event {
                PackageEvent::PackageInfoLoaded { package_info, .. } => Some(package_info),
                _ => None,
            })
            .expect("the info must be sent");
        assert_eq!(
            info.refusal.as_ref().map(ToString::to_string).as_deref(),
            Some(reason)
        );

        let events =
            collect_events(PackageService::list(&service, ListScope::CurrentEnvironment).await)
                .await;
        let data = events
            .iter()
            .find_map(|event| match event {
                PackageEvent::PackageListLoaded { package_list, .. } => Some(package_list),
                _ => None,
            })
            .expect("the listing must be sent");
        let [refused] = data.refused.as_slice() else {
            panic!("exactly the hostile spec is refused: {:?}", data.refused);
        };
        assert_eq!(refused.reason.to_string(), reason);
        let Some(OperationResult::Success(success)) = get_operation_result(&events) else {
            panic!("the listing must succeed: {events:?}");
        };
        let Some([gap]) = success.gaps() else {
            panic!("exactly one gap: {:?}", success.gaps());
        };
        assert_eq!(gap.reason().to_string(), format!("is refused: {reason}"));
    }

    #[tokio::test]
    async fn the_same_spec_without_the_key_still_reports_its_installers() {
        let temp_dir = TempDir::new().unwrap();
        create_test_package_file(&temp_dir, "clean", true);
        let service = create_service_test_service(&temp_dir);

        let events = collect_events(service.installed_by("clean").await).await;

        assert_successful_operation(&events);
    }
}

// A root package that stops loading once its install has succeeded. Its
// recommends must still install: a failure at that point has no install left to
// fail, so it could only skip them under a successful result.
mod recommends_after_the_root_stops_loading {
    use std::{
        path::{Path, PathBuf},
        sync::Arc,
    };

    use selfie::{
        fs::RealFileSystem,
        package::{
            GetPackage, Package, SpecOrigin,
            port::{
                ListPackagesOutput, PackageListError, PackageParseError, PackageRepoError,
                PackageRepository, ReferencedFileError,
            },
            repository::YamlPackageRepository,
            service::PackageServiceImpl,
        },
    };
    use test_common::{FakeCommandRunner, config::service_test_config_with_dir};
    use tokio_util::sync::CancellationToken;

    use super::*;

    // The root fails to load from the moment its check command has run. Every
    // check in this fixture reports installed, so that is where the root's
    // install ends. Keyed to that step rather than to a read count, so the test
    // does not depend on how many times install reads the root first.
    #[derive(Debug, Clone)]
    struct RootStopsLoading {
        inner: YamlPackageRepository<RealFileSystem>,
        runner: FakeCommandRunner,
    }

    impl PackageRepository for RootStopsLoading {
        fn directory_identity(&self) -> Option<selfie::fs::FileIdentity> {
            self.inner.directory_identity()
        }

        fn locate_in_repository(
            &self,
            directories: &selfie::fs::RepositoryDirectories,
            target: &selfie::fs::TargetPath,
        ) -> selfie::fs::RepositoryPlace {
            self.inner.locate_in_repository(directories, target)
        }

        fn home_directory(&self) -> Result<PathBuf, selfie::fs::FileSystemError> {
            self.inner.home_directory()
        }

        fn new_files_are_owner_only(&self) -> bool {
            self.inner.new_files_are_owner_only()
        }

        fn referenced_mode(
            &self,
            package_path: &Path,
            relative_path: &str,
        ) -> Option<selfie::fs::FileMode> {
            self.inner.referenced_mode(package_path, relative_path)
        }

        fn get_package(&self, name: &str) -> Result<GetPackage, PackageRepoError> {
            if name == "root"
                && self
                    .runner
                    .calls()
                    .iter()
                    .any(|(command, _)| command == "check-root")
            {
                return Err(PackageRepoError::IoError(Arc::new(std::io::Error::other(
                    "the root package stopped loading",
                ))));
            }
            self.inner.get_package(name)
        }

        fn path_is_occupied(&self, path: &Path) -> bool {
            self.inner.path_is_occupied(path)
        }

        fn read_referenced_file(
            &self,
            package_path: &Path,
            relative_path: &str,
        ) -> Result<String, ReferencedFileError> {
            self.inner.read_referenced_file(package_path, relative_path)
        }

        fn list_packages(&self) -> Result<ListPackagesOutput, PackageListError> {
            self.inner.list_packages()
        }

        fn find_package_files(&self, name: &str) -> Result<Vec<PathBuf>, PackageListError> {
            self.inner.find_package_files(name)
        }

        fn save_package(&self, package: &Package, path: &Path) -> Result<(), PackageRepoError> {
            self.inner.save_package(package, path)
        }

        fn create_package(
            &self,
            package: &Package,
            path: &Path,
        ) -> Result<selfie::package::port::Created, PackageRepoError> {
            self.inner.create_package(package, path)
        }

        fn remove_package(&self, package: &Package) -> Result<(), PackageRepoError> {
            self.inner.remove_package(package)
        }

        fn find_dependent_packages(
            &self,
            target_package: &str,
        ) -> Result<(Vec<Package>, Vec<PackageParseError>), PackageRepoError> {
            self.inner.find_dependent_packages(target_package)
        }
    }

    #[tokio::test]
    async fn its_recommends_are_still_installed() {
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().to_path_buf();
        // The root has a hard dependency, and the dependency has a recommend of
        // its own. Only the root's recommend may install: recommends are one
        // level deep, and the dependency's list must neither replace the root's
        // nor join it.
        std::fs::write(
            package_dir.join("root.yml"),
            "name: root\nenvironments:\n  test:\n    check: \"check-root\"\n    install: \
             \"install-root\"\n    dependencies:\n      - dep\n    recommends:\n      - rec\n",
        )
        .unwrap();
        std::fs::write(
            package_dir.join("dep.yml"),
            "name: dep\nenvironments:\n  test:\n    check: \"check-dep\"\n    install: \
             \"install-dep\"\n    recommends:\n      - deprec\n",
        )
        .unwrap();
        for name in ["rec", "deprec"] {
            std::fs::write(
                package_dir.join(format!("{name}.yml")),
                format!(
                    "name: {name}\nenvironments:\n  test:\n    check: \"check-{name}\"\n    \
                     install: \"install-{name}\"\n"
                ),
            )
            .unwrap();
        }

        // Every check reports installed, so no install command runs.
        let runner = FakeCommandRunner::new()
            .succeeding("check-root", b"")
            .succeeding("check-dep", b"")
            .succeeding("check-rec", b"");
        let repo = RootStopsLoading {
            inner: YamlPackageRepository::new(
                RealFileSystem,
                package_dir.clone(),
                SpecOrigin::PackageDirectory,
            ),
            runner: runner.clone(),
        };
        let config = service_test_config_with_dir(&package_dir);
        let dotfiles_repo = RootStopsLoading {
            inner: YamlPackageRepository::new(
                RealFileSystem,
                config.dotfiles_directory(),
                SpecOrigin::DotfilesDirectory,
            ),
            runner: runner.clone(),
        };
        let service = PackageServiceImpl::new(
            repo,
            dotfiles_repo,
            runner,
            test_common::isolated_git_adapter(),
            config,
            CancellationToken::new(),
        );

        let events = collect_events(service.install("root", InstallOptions::default()).await).await;

        assert_successful_operation(&events);
        assert!(
            events.iter().any(|e| matches!(
                e,
                PackageEvent::RecommendSucceeded { recommend_name, .. } if recommend_name == "rec"
            )),
            "the recommend was not installed; events: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                PackageEvent::RecommendStarted { recommend_name, .. } if recommend_name == "deprec"
            )),
            "a dependency's recommend was installed; events: {events:?}"
        );
    }
}

// A Ctrl+C that lands while a recommend installs ends the stream as a
// cancellation. The handler itself returns the root's success, since recommends
// never fail the parent, so this holds only because the operation wrapper asks
// the token after the handler.
#[tokio::test]
async fn a_cancel_during_the_recommends_ends_the_stream_canceled() {
    use selfie::{
        fs::RealFileSystem,
        package::{SpecOrigin, repository::YamlPackageRepository, service::PackageServiceImpl},
    };
    use test_common::{FakeCommandRunner, config::service_test_config_with_dir};
    use tokio_util::sync::CancellationToken;

    let temp_dir = TempDir::new().unwrap();
    let package_dir = temp_dir.path().to_path_buf();
    std::fs::write(
        package_dir.join("root.yml"),
        "name: root\nenvironments:\n  test:\n    check: \"check-root\"\n    install: \
         \"install-root\"\n    recommends:\n      - rec\n",
    )
    .unwrap();
    std::fs::write(
        package_dir.join("rec.yml"),
        "name: rec\nenvironments:\n  test:\n    check: \"check-rec\"\n    install: \
         \"install-rec\"\n",
    )
    .unwrap();

    let token = CancellationToken::new();
    // The root is installed, so the recommend is the only work left, and the
    // cancel lands inside it.
    let runner = FakeCommandRunner::new()
        .succeeding("check-root", b"")
        .succeeding("check-rec", b"")
        .canceling("check-rec", &token);
    let config = service_test_config_with_dir(&package_dir);
    let service = PackageServiceImpl::new(
        YamlPackageRepository::new(
            RealFileSystem,
            package_dir.clone(),
            SpecOrigin::PackageDirectory,
        ),
        YamlPackageRepository::new(
            RealFileSystem,
            config.dotfiles_directory(),
            SpecOrigin::DotfilesDirectory,
        ),
        runner.clone(),
        test_common::isolated_git_adapter(),
        config,
        token,
    );

    let events = collect_events(service.install("root", InstallOptions::default()).await).await;

    assert!(
        runner
            .calls()
            .iter()
            .any(|(command, _)| command == "check-rec"),
        "the recommend never ran, so the cancel never landed: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PackageEvent::Canceled { .. })),
        "a canceled install must say so: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PackageEvent::Completed { .. })),
        "a canceled install must not also report a result: {events:?}"
    );
}

// `spec info` reports where each dotfile's content comes from, and how many
// commands deploy would run here to produce it. The fixture varies the count
// along each axis a wrong count could take: a template with two vars (counted
// once, it reads 1), a shared command overridden here by a plain file (counted
// from the shared list, it adds 1), and a command in another environment
// (counted across environments, it adds 1).
#[tokio::test]
async fn spec_info_reports_dotfile_sources_and_the_commands_deploy_runs() {
    let temp_dir = TempDir::new().unwrap();
    std::fs::write(
        temp_dir.path().join("sourced.yml"),
        r#"name: sourced
dotfiles:
  - source: a.tpl
    target: ~/.a
    vars:
      x: echo x
      y: echo y
  - command: echo shared
    target: ~/.b
environments:
  test:
    install: "true"
    dotfiles:
      - source: b.conf
        target: ~/.b
  other:
    install: "true"
    dotfiles:
      - command: echo other
        target: ~/.c
"#,
    )
    .unwrap();
    let service = create_service_test_service(&temp_dir);

    let events = collect_events(service.spec_info("sourced").await).await;

    assert_successful_operation(&events);
    let info = events
        .iter()
        .find_map(|event| match event {
            PackageEvent::PackageInfoLoaded { package_info, .. } => Some(package_info),
            _ => None,
        })
        .expect("the info must be sent");
    assert_eq!(
        info.deploy_commands, 2,
        "two vars, and nothing else runs here"
    );
    let rows: Vec<(Option<&str>, &str)> = info
        .dotfiles
        .iter()
        .map(|d| (d.environment.as_deref(), d.entry.target().as_written()))
        .collect();
    assert_eq!(
        rows,
        [
            (None, "~/.a"),
            (None, "~/.b"),
            (Some("test"), "~/.b"),
            (Some("other"), "~/.c"),
        ],
        "every entry in every scope is reported"
    );
}

// A package spec declaring no environment is refused by deploy, so deploy runs
// none of its commands however many its entries name, and spec info says why
// in place of the entries.
#[tokio::test]
async fn spec_info_counts_no_commands_for_a_spec_deploy_refuses() {
    let temp_dir = TempDir::new().unwrap();
    std::fs::write(
        temp_dir.path().join("unscoped.yml"),
        "name: unscoped\ndotfiles:\n  - command: echo shared\n    target: ~/.b\n",
    )
    .unwrap();
    let service = create_service_test_service(&temp_dir);

    let events = collect_events(service.spec_info("unscoped").await).await;

    let info = events
        .iter()
        .find_map(|event| match event {
            PackageEvent::PackageInfoLoaded { package_info, .. } => Some(package_info),
            _ => None,
        })
        .expect("the info must be sent");
    assert!(
        info.refusal
            .as_ref()
            .map(ToString::to_string)
            .is_some_and(|reason| reason.contains("environment")),
        "{:?}",
        info.refusal
    );
    assert!(info.dotfiles.is_empty());
    assert_eq!(info.deploy_commands, 0);
}

// `spec validate --all` validates what deploy collects: the package specs and the
// standalone dotfile specs beside them, with deploy's rules for which files it
// would use.
mod validate_all_covers_standalone_specs {
    use std::path::Path;

    use selfie::{
        config::SelfieConfigBuilder,
        package::event::{OperationSuccess, Outcome, SpecUse},
    };
    use test_common::create_test_service_with_config;

    use super::*;

    struct Dirs {
        _temp: TempDir,
        packages: std::path::PathBuf,
        dotfiles: std::path::PathBuf,
    }

    fn dirs() -> Dirs {
        let temp = TempDir::new().unwrap();
        let packages = temp.path().join("packages");
        let dotfiles = temp.path().join("dotfiles");
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        Dirs {
            _temp: temp,
            packages,
            dotfiles,
        }
    }

    impl Dirs {
        fn service(&self) -> impl SpecService {
            create_test_service_with_config(
                SelfieConfigBuilder::default()
                    .environment("test")
                    .package_directory(&self.packages)
                    .dotfiles_directory(self.dotfiles.clone())
                    .build(),
            )
        }
    }

    // A spec as `dotfiles track` writes one: no environments, one entry, and its
    // source beside it.
    fn write_standalone(dir: &Path, name: &str, extra_entry_key: &str) {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(dir.join(name).join("rc"), "x").unwrap();
        std::fs::write(
            dir.join(format!("{name}.yml")),
            format!(
                "name: {name}\ndotfiles:\n  - source: {name}/rc\n    target: ~/.{name}rc\n\
                 {extra_entry_key}"
            ),
        )
        .unwrap();
    }

    // A package spec whose name matches its file, so it carries no warning of
    // its own.
    fn write_package(dir: &Path, file: &str, extra: &str) {
        let name = Path::new(file).file_stem().unwrap().to_str().unwrap();
        std::fs::write(
            dir.join(file),
            format!("name: {name}\nenvironments:\n  test:\n    install: \"true\"\n{extra}"),
        )
        .unwrap();
    }

    fn results(events: &[PackageEvent]) -> Vec<(String, Outcome)> {
        events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::ValidationResultCompleted {
                    validation_result, ..
                } => Some((
                    validation_result.package_name.clone(),
                    validation_result.outcome,
                )),
                _ => None,
            })
            .collect()
    }

    // The issues the run reported for `name`, as (field, message).
    fn issues_of(events: &[PackageEvent], name: &str) -> Vec<(String, String)> {
        events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::ValidationResultCompleted {
                    validation_result, ..
                } if validation_result.package_name == name => Some(&validation_result.issues),
                _ => None,
            })
            .flat_map(|issues| {
                issues
                    .iter()
                    .map(|issue| (issue.field.clone(), issue.message.to_string()))
            })
            .collect()
    }

    // Two specs deploying one file are an error on each, naming both, as deploy's
    // refusal names them; a package and a standalone spec meet too.
    #[tokio::test]
    async fn validate_all_reports_a_collision_across_specs_on_each_member() {
        let dirs = dirs();
        write_package(
            &dirs.packages,
            "alpha.yml",
            "dotfiles:\n  - source: alpha/rc\n    target: ~/.gemrc\n",
        );
        write_standalone(&dirs.dotfiles, "gem", "");

        let events = collect_events(dirs.service().validate_all().await).await;

        assert_failed_answer(&events);
        for name in ["alpha", "gem"] {
            let issues = issues_of(&events, name);
            assert!(
                issues
                    .iter()
                    .any(|(field, message)| field == "dotfiles[0].target"
                        && message.contains("package 'alpha' (dotfiles[0])")
                        && message.contains("standalone dotfile 'gem' (dotfiles[0])")
                        && message.contains("environment 'test'")),
                "{name}: {issues:?}"
            );
        }
    }

    // Standalone specs declare no environment and deploy in every one, so two of
    // them meeting are reported with nothing else in the repository.
    #[tokio::test]
    async fn validate_all_reports_two_standalone_specs_on_one_target() {
        let dirs = dirs();
        write_standalone(&dirs.dotfiles, "gem", "");
        std::fs::write(
            dirs.dotfiles.join("other.yml"),
            "name: other\ndotfiles:\n  - source: gem/rc\n    target: ~/.gemrc\n",
        )
        .unwrap();

        let events = collect_events(dirs.service().validate_all().await).await;

        assert_failed_answer(&events);
        for name in ["gem", "other"] {
            let issues = issues_of(&events, name);
            assert!(
                issues
                    .iter()
                    .any(|(_, message)| message.contains("environment 'test'")),
                "{name}: {issues:?}"
            );
        }
    }

    // A pair whose targets meet only on some home directory is not one file on
    // every machine, so validation, which knows no home, reports no collision.
    #[tokio::test]
    async fn validate_all_compares_targets_without_a_home() {
        let dirs = dirs();
        write_package(
            &dirs.packages,
            "alpha.yml",
            "dotfiles:\n  - source: alpha/rc\n    target: ~/.x\n",
        );
        write_package(
            &dirs.packages,
            "beta.yml",
            "dotfiles:\n  - source: beta/rc\n    target: /home/me/.x\n",
        );

        let events = collect_events(dirs.service().validate_all().await).await;

        assert_successful_operation(&events);
        assert_eq!(
            results(&events),
            [
                ("alpha".to_string(), Outcome::Clean),
                ("beta".to_string(), Outcome::Clean)
            ]
        );
    }

    // On the home `/home/me`, alpha's `test` entry overrides its shared `~/.x`, so
    // the shared entry is not one file with beta's on every machine. Validation
    // cannot rule that home out, so the pair is not reported.
    #[tokio::test]
    async fn a_shared_entry_an_environment_may_override_takes_no_part() {
        let dirs = dirs();
        std::fs::write(
            dirs.packages.join("alpha.yml"),
            "name: alpha\ndotfiles:\n  - source: alpha/rc\n    target: ~/.x\nenvironments:\n  \
             test:\n    install: \"true\"\n    dotfiles:\n      - source: alpha/me\n        \
             target: /home/me/.x\n",
        )
        .unwrap();
        write_package(
            &dirs.packages,
            "beta.yml",
            "dotfiles:\n  - source: beta/rc\n    target: ~/.x\n",
        );

        let events = collect_events(dirs.service().validate_all().await).await;

        assert_successful_operation(&events);
        assert!(issues_of(&events, "beta").is_empty(), "{events:?}");
    }

    // A pair meeting at one target in two environments is one error per member,
    // naming both environments.
    #[tokio::test]
    async fn one_collision_in_two_environments_is_one_error_naming_both() {
        let dirs = dirs();
        std::fs::write(
            dirs.packages.join("alpha.yml"),
            "name: alpha\ndotfiles:\n  - source: alpha/rc\n    target: ~/.gemrc\n\
             environments:\n  test:\n    install: \"true\"\n  work:\n    install: \"true\"\n",
        )
        .unwrap();
        write_standalone(&dirs.dotfiles, "gem", "");

        let events = collect_events(dirs.service().validate_all().await).await;

        for name in ["alpha", "gem"] {
            let issues = issues_of(&events, name);
            assert_eq!(issues.len(), 1, "{name}: {issues:?}");
            assert!(
                issues[0].1.contains("in environment 'test', 'work'"),
                "{name}: {issues:?}"
            );
        }
    }

    // A package refused whole deploys nothing, so the spec sharing its target is
    // not reported; the refused one fails for its own reason.
    #[tokio::test]
    async fn a_package_refused_whole_takes_no_part() {
        let dirs = dirs();
        write_package(
            &dirs.packages,
            "alpha.yml",
            "configs: []\ndotfiles:\n  - source: alpha/rc\n    target: ~/.gemrc\n",
        );
        write_standalone(&dirs.dotfiles, "gem", "");

        let events = collect_events(dirs.service().validate_all().await).await;

        assert!(issues_of(&events, "gem").is_empty(), "{events:?}");
        assert!(
            results(&events).contains(&("alpha".to_string(), Outcome::Failed)),
            "{events:?}"
        );
    }

    // Three members are named in one sentence, each with its entry.
    #[tokio::test]
    async fn three_specs_on_one_target_are_named_together() {
        let dirs = dirs();
        for name in ["alpha.yml", "beta.yml"] {
            write_package(
                &dirs.packages,
                name,
                "dotfiles:\n  - source: x/rc\n    target: ~/.gemrc\n",
            );
        }
        write_standalone(&dirs.dotfiles, "gem", "");

        let events = collect_events(dirs.service().validate_all().await).await;

        let issues = issues_of(&events, "beta");
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(
            issues[0].1.starts_with(
                "Dotfile entries package 'alpha' (dotfiles[0]), package 'beta' (dotfiles[0]) \
                 and standalone dotfile 'gem' (dotfiles[0]) all deploy to '~/.gemrc' in \
                 environment 'test', so none of them is deployed there"
            ),
            "{issues:?}"
        );
    }

    #[tokio::test]
    async fn a_clean_standalone_spec_is_valid() {
        let dirs = dirs();
        write_standalone(&dirs.dotfiles, "gemrc", "");

        let events = collect_events(dirs.service().validate_all().await).await;

        assert_successful_operation(&events);
        assert_eq!(results(&events), [("gemrc".to_string(), Outcome::Clean)]);
    }

    #[tokio::test]
    async fn a_broken_standalone_spec_fails_the_run() {
        let dirs = dirs();
        write_standalone(&dirs.dotfiles, "gemrc", "    extra: x\n");

        let events = collect_events(dirs.service().validate_all().await).await;

        assert_failed_answer(&events);
        assert_eq!(results(&events), [("gemrc".to_string(), Outcome::Failed)]);
    }

    // The package spec wins the name, as it does for deploy, so the dotfiles copy
    // is warned about and its own defect is not reported.
    #[tokio::test]
    async fn a_standalone_spec_a_package_spec_shadows_is_warned_about_and_not_validated() {
        let dirs = dirs();
        write_package(&dirs.packages, "gemrc.yml", "");
        write_standalone(&dirs.dotfiles, "gemrc", "    extra: x\n");

        let events = collect_events(dirs.service().validate_all().await).await;

        assert_successful_operation(&events);
        assert_eq!(results(&events), [("gemrc".to_string(), Outcome::Clean)]);
        let warnings: Vec<String> = events
            .iter()
            .filter_map(test_common::warning_text)
            .collect();
        assert!(
            warnings
                .iter()
                .any(|m| m.contains("'gemrc'") && m.contains("packages/")),
            "{warnings:?}"
        );
    }

    // The validation results' files, each with whether selfie uses it.
    fn files(events: &[PackageEvent]) -> Vec<(std::path::PathBuf, SpecUse)> {
        events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::ValidationResultCompleted {
                    validation_result, ..
                } => Some((validation_result.path.clone(), validation_result.spec_use)),
                _ => None,
            })
            .collect()
    }

    // Each spec behind a package spec that does not parse has a result of its own,
    // counted in the run's, so one run finds what is wrong with both files.
    #[tokio::test]
    async fn a_standalone_spec_behind_an_unparsable_package_spec_is_validated() {
        let dirs = dirs();
        std::fs::write(dirs.packages.join("gemrc.yml"), "name: [unclosed\n").unwrap();
        write_standalone(&dirs.dotfiles, "gemrc", "    extra: x\n");

        let events = collect_events(dirs.service().validate_all().await).await;

        assert_eq!(results(&events), [("gemrc".to_string(), Outcome::Failed)]);
        assert_eq!(
            files(&events),
            [(dirs.dotfiles.join("gemrc.yml"), SpecUse::SetAside)]
        );
        let Some(OperationResult::Success(OperationSuccess::SpecsValidated {
            validated_count,
            error_count,
            unvalidated,
            ..
        })) = test_common::get_operation_result(&events)
        else {
            panic!("validation must answer: {events:?}");
        };
        assert_eq!((*validated_count, *error_count), (1, 1));
        assert_eq!(unvalidated.len(), 1, "the package spec: {unvalidated:?}");
    }

    // Validating the one name finds the same spec, says why it is not used, and
    // still fails over the package spec. Names fold case, so either spelling does.
    #[tokio::test]
    async fn validating_a_name_an_unparsable_package_spec_claims_validates_both_files() {
        for name in ["gemrc", "GemRC"] {
            let dirs = dirs();
            std::fs::write(dirs.packages.join("gemrc.yml"), "name: [unclosed\n").unwrap();
            write_standalone(&dirs.dotfiles, "gemrc", "    extra: x\n");
            // Another name in the same state is no part of this run.
            std::fs::write(dirs.packages.join("other.yml"), "name: [unclosed\n").unwrap();
            write_standalone(&dirs.dotfiles, "other", "");

            let events = collect_events(dirs.service().validate(name, None).await).await;

            assert_eq!(results(&events), [("gemrc".to_string(), Outcome::Failed)]);
            assert_eq!(
                files(&events),
                [(dirs.dotfiles.join("gemrc.yml"), SpecUse::SetAside)]
            );
            let warnings: Vec<String> = events
                .iter()
                .filter_map(test_common::warning_text)
                .collect();
            assert_eq!(
                warnings,
                [
                    "Not using 'gemrc' from dotfiles/: packages/ has a spec by that name that \
                     could not be loaded"
                ]
            );
            let Some(OperationResult::Failure(failure)) =
                test_common::get_operation_result(&events)
            else {
                panic!("the package spec fails the run: {events:?}");
            };
            assert!(
                failure.to_string().contains("packages/gemrc.yml"),
                "{failure}"
            );
        }
    }

    // A dotfiles spec that does not parse either has no result, and both forms name
    // it with its reason, so one run finds what is wrong with both files.
    #[tokio::test]
    async fn both_forms_name_an_unparsable_spec_behind_an_unparsable_package_spec() {
        let dirs = dirs();
        std::fs::write(dirs.packages.join("gemrc.yml"), "name: [unclosed\n").unwrap();
        let behind = dirs.dotfiles.join("gemrc.yml");
        std::fs::write(&behind, "name: [unclosed\n").unwrap();

        let all = collect_events(dirs.service().validate_all().await).await;
        let one = collect_events(dirs.service().validate("gemrc", None).await).await;

        for events in [all, one] {
            assert!(files(&events).is_empty(), "{events:?}");
            let skipped: Vec<&Path> = events
                .iter()
                .filter_map(|event| match event {
                    PackageEvent::SpecSkipped {
                        level: selfie::validation::ValidationLevel::Warning,
                        error,
                        ..
                    } => Some(error.package_path()),
                    _ => None,
                })
                .collect();
            assert_eq!(skipped, [behind.as_path()]);
            assert!(
                events
                    .iter()
                    .filter_map(test_common::warning_text)
                    .any(|warning| warning.starts_with("Not using 'gemrc' from dotfiles/")),
                "{events:?}"
            );
        }
    }

    // The file name is what the package spec claims, so both forms name the spec by
    // it, whatever its `name:` says. The mismatch is an issue of its own.
    #[tokio::test]
    async fn both_forms_name_a_set_aside_spec_by_its_file() {
        let dirs = dirs();
        std::fs::write(dirs.packages.join("Creds.yml"), "name: [unclosed\n").unwrap();
        std::fs::write(dirs.dotfiles.join("Creds.yml"), "name: other\n").unwrap();

        let all = collect_events(dirs.service().validate_all().await).await;
        let one = collect_events(dirs.service().validate("creds", None).await).await;

        for events in [all, one] {
            assert_eq!(results(&events), [("Creds".to_string(), Outcome::Found)]);
        }
    }

    // A dotfiles directory that cannot be listed may hold a spec by the name, so the
    // run says it was not checked, as `--all` does.
    #[tokio::test]
    async fn an_unparsable_package_spec_with_an_unlistable_dotfiles_directory_says_so() {
        use std::os::unix::fs::PermissionsExt;

        let dirs = dirs();
        std::fs::write(dirs.packages.join("gemrc.yml"), "name: [unclosed\n").unwrap();
        // Another name's failure is no part of this run.
        std::fs::write(dirs.packages.join("other.yml"), "name: [unclosed\n").unwrap();
        std::fs::set_permissions(&dirs.dotfiles, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root lists it anyway, and then there is nothing to test.
        let listable = std::fs::read_dir(&dirs.dotfiles).is_ok();

        let events = collect_events(dirs.service().validate("gemrc", None).await).await;
        std::fs::set_permissions(&dirs.dotfiles, std::fs::Permissions::from_mode(0o755)).unwrap();
        if listable {
            return;
        }

        let warnings: Vec<String> = events
            .iter()
            .filter_map(test_common::warning_text)
            .collect();
        let [warning] = warnings.as_slice() else {
            panic!("one warning, about the directory: {warnings:?}");
        };
        assert!(
            warning.starts_with("Failed to load standalone dotfiles: ")
                && warning.contains(&dirs.dotfiles.display().to_string()),
            "{warning}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, PackageEvent::SpecSkipped { .. })),
            "{events:?}"
        );
        assert!(matches!(
            test_common::get_operation_result(&events),
            Some(OperationResult::Failure(_))
        ));
    }

    // With no dotfiles spec by the name, the package spec's failure is all there is
    // to say: a dotfiles directory that is not there has nothing to do with it.
    #[tokio::test]
    async fn an_unparsable_package_spec_with_nothing_behind_it_draws_no_warning() {
        let dirs = dirs();
        std::fs::write(dirs.packages.join("gemrc.yml"), "name: [unclosed\n").unwrap();
        std::fs::remove_dir(&dirs.dotfiles).unwrap();

        let events = collect_events(dirs.service().validate("gemrc", None).await).await;

        let warnings: Vec<String> = events
            .iter()
            .filter_map(test_common::warning_text)
            .collect();
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    // A package spec that loads, or several that claim the name, leaves the
    // dotfiles copy unvalidated, for one name as for all.
    #[tokio::test]
    async fn a_standalone_spec_behind_any_other_claim_is_not_validated() {
        let broken = "name: [unclosed\n";
        let good = "name: gemrc\nenvironments:\n  test:\n    install: \"true\"\n";
        for (claimants, used) in [
            (vec![("gemrc.yml", good)], vec!["gemrc.yml"]),
            (vec![("gemrc.yml", broken), ("gemrc.yaml", good)], vec![]),
            (vec![("gemrc.yml", broken), ("gemrc.yaml", broken)], vec![]),
        ] {
            let dirs = dirs();
            for (file, body) in &claimants {
                std::fs::write(dirs.packages.join(file), body).unwrap();
            }
            write_standalone(&dirs.dotfiles, "gemrc", "    extra: x\n");
            let expected: Vec<_> = used
                .iter()
                .map(|file| (dirs.packages.join(file), SpecUse::Used))
                .collect();

            let all = collect_events(dirs.service().validate_all().await).await;
            let one = collect_events(dirs.service().validate("gemrc", None).await).await;

            assert_eq!(files(&all), expected, "{claimants:?}");
            assert_eq!(files(&one), expected, "{claimants:?}");
        }
    }

    // Deploy deploys nothing from a spec behind an unparsable package spec, so one
    // sharing its target collides with nothing.
    #[tokio::test]
    async fn a_standalone_spec_behind_an_unparsable_package_spec_collides_with_nothing() {
        let dirs = dirs();
        std::fs::write(dirs.packages.join("gemrc.yml"), "name: [unclosed\n").unwrap();
        write_standalone(&dirs.dotfiles, "gemrc", "");
        write_package(
            &dirs.packages,
            "beta.yml",
            "dotfiles:\n  - command: echo beta\n    target: ~/.gemrcrc\n",
        );

        let all = collect_events(dirs.service().validate_all().await).await;
        let one = collect_events(dirs.service().validate("gemrc", None).await).await;

        for (events, names) in [(&all, vec!["beta", "gemrc"]), (&one, vec!["gemrc"])] {
            let expected: Vec<_> = names
                .into_iter()
                .map(|name| (name.to_string(), Outcome::Clean))
                .collect();
            assert_eq!(results(events), expected);
        }
    }

    // Two files claiming one name are refused, as install refuses them, and
    // neither is validated: which one a report describes would be a guess. The
    // failure names the cause. Both files are install-only, so deploy would let
    // the ambiguity through, and a count that ignored it would pass the run.
    #[tokio::test]
    async fn an_ambiguous_name_fails_the_run_without_validating_either_file() {
        let dirs = dirs();
        write_package(&dirs.packages, "dup.yml", "");
        write_package(&dirs.packages, "dup.yaml", "    audt: x\n");

        let events = collect_events(dirs.service().validate_all().await).await;

        assert_failed_answer(&events);
        assert!(results(&events).is_empty(), "{:?}", results(&events));
        assert!(
            events.iter().any(|event| matches!(
                event,
                PackageEvent::Unvalidated {
                    refusal: refusal @ selfie::package::event::CollectionRefusal::AmbiguousName { name, paths, .. },
                    ..
                } if refusal.to_string().contains("dup.yaml")
                    && refusal.to_string().contains("dup.yml")
                    && name == "dup"
                    && paths.len() == 2
            )),
            "the failure must name the ambiguous files: {events:#?}"
        );
    }

    // A spec whose mapping cannot be trusted is validated whatever environments
    // it appears to declare, since those are what the key may be hiding.
    #[tokio::test]
    async fn a_refused_spec_for_another_environment_is_still_validated() {
        let dirs = dirs();
        std::fs::write(
            dirs.packages.join("elsewhere.yml"),
            "name: elsewhere\nenvironments:\n  other:\n    install: \"true\"\n\
             _environments:\n  test:\n    install: \"echo decoy\"\n",
        )
        .unwrap();

        let events = collect_events(dirs.service().validate_all().await).await;

        assert_failed_answer(&events);
        assert_eq!(
            results(&events),
            [("elsewhere".to_string(), Outcome::Failed)]
        );
    }

    // A dotfiles directory selfie cannot list may hold specs it never saw, so
    // the run cannot say every spec is valid.
    #[tokio::test]
    async fn an_unlistable_dotfiles_directory_fails_the_run() {
        use std::os::unix::fs::PermissionsExt;

        let dirs = dirs();
        write_package(&dirs.packages, "clean.yml", "");
        std::fs::set_permissions(&dirs.dotfiles, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root lists it anyway, and then there is nothing to test.
        let listable = std::fs::read_dir(&dirs.dotfiles).is_ok();

        let events = collect_events(dirs.service().validate_all().await).await;
        std::fs::set_permissions(&dirs.dotfiles, std::fs::Permissions::from_mode(0o755)).unwrap();
        if listable {
            return;
        }

        assert_failed_answer(&events);
        assert!(
            events.iter().any(|event| matches!(
                event,
                PackageEvent::Unvalidated { refusal, .. }
                    if refusal.to_string().contains("standalone dotfiles")
            )),
            "the event must say which directory could not be read"
        );
    }

    // Every refusal the result lists has an event saying so, and nothing else
    // does: a warning no result lists keeps the kind every consumer shows.
    #[tokio::test]
    async fn exactly_what_the_result_lists_is_sent_as_unvalidated() {
        let dirs = dirs();
        write_package(&dirs.packages, "dup.yml", "");
        write_package(&dirs.packages, "dup.yaml", "");
        write_package(&dirs.packages, "good.yml", "");
        std::fs::write(dirs.packages.join("creds.yml"), "name: [unclosed\n").unwrap();
        // Set aside for a spec that loads, and for one that does not.
        std::fs::write(dirs.dotfiles.join("good.yml"), "name: [unclosed\n").unwrap();
        std::fs::write(dirs.dotfiles.join("creds.yml"), "name: creds\n").unwrap();

        let events = collect_events(dirs.service().validate_all().await).await;

        let sent: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                PackageEvent::Unvalidated { refusal, .. } => Some(format!("{refusal:?}")),
                _ => None,
            })
            .collect();
        let Some(OperationResult::Success(OperationSuccess::SpecsValidated {
            unvalidated, ..
        })) = test_common::get_operation_result(&events)
        else {
            panic!("no result: {events:?}");
        };
        let listed: Vec<String> = unvalidated.iter().map(|r| format!("{r:?}")).collect();
        assert_eq!(sent, listed);
        assert_eq!(sent.len(), 2, "{sent:?}");

        let warnings: Vec<String> = events
            .iter()
            .filter_map(test_common::warning_text)
            .collect();
        assert!(
            warnings
                .iter()
                .any(|warning| warning.starts_with("Not using 'creds' from dotfiles/")),
            "{warnings:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, PackageEvent::SpecSkipped { .. }))
                .count(),
            1,
            "the unparsable dotfiles/good.yml: {events:?}"
        );
    }

    // Deploy ignores an unparsable dotfiles spec whose name a package spec
    // claims, so the run reports it without failing over it.
    #[tokio::test]
    async fn an_unparsable_standalone_spec_a_package_spec_shadows_does_not_fail_the_run() {
        let dirs = dirs();
        write_package(&dirs.packages, "gemrc.yml", "");
        std::fs::write(dirs.dotfiles.join("gemrc.yml"), "name: [unclosed\n").unwrap();

        let events = collect_events(dirs.service().validate_all().await).await;

        assert_successful_operation(&events);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, PackageEvent::SpecSkipped { .. })),
            "the file is still reported"
        );
    }

    // A key deploy would refuse in another machine's environment is reported
    // from this one.
    #[tokio::test]
    async fn a_spec_refused_only_in_another_environment_is_validated() {
        let dirs = dirs();
        std::fs::write(
            dirs.packages.join("elsewhere.yml"),
            "name: elsewhere\nenvironments:\n  other:\n    install: \"true\"\n    audt: x\n",
        )
        .unwrap();

        let events = collect_events(dirs.service().validate_all().await).await;

        let results = results(&events);
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0], ("elsewhere".to_string(), Outcome::Failed));
    }

    // A mistyped name is answered about the package directory, whatever is wrong
    // with the dotfiles directory.
    #[tokio::test]
    async fn spec_validate_of_a_missing_name_names_the_package_directory() {
        let dirs = dirs();
        std::fs::remove_dir(&dirs.dotfiles).unwrap();
        std::os::unix::fs::symlink(dirs.packages.join("gone"), &dirs.dotfiles).unwrap();

        let events = collect_events(dirs.service().validate("typo", None).await).await;

        assert_failed_operation(&events);
        let Some(OperationResult::Failure(failure)) = get_operation_result(&events) else {
            panic!("the run must fail");
        };
        let message = failure.to_string();
        assert!(
            message.contains("not found") && message.contains(&*dirs.packages.to_string_lossy()),
            "{message}"
        );
    }

    // A dotfiles directory selfie cannot list says nothing about a mistyped
    // name, so the answer is still the package directory's.
    #[tokio::test]
    async fn spec_validate_of_a_missing_name_with_an_unreadable_dotfiles_directory_names_the_package_directory()
     {
        use std::os::unix::fs::PermissionsExt;

        let dirs = dirs();
        std::fs::set_permissions(&dirs.dotfiles, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it anyway, and then there is nothing to test.
        let listable = std::fs::read_dir(&dirs.dotfiles).is_ok();

        let events = collect_events(dirs.service().validate("typo", None).await).await;
        std::fs::set_permissions(&dirs.dotfiles, std::fs::Permissions::from_mode(0o755)).unwrap();
        if listable {
            return;
        }

        assert_failed_operation(&events);
        let Some(OperationResult::Failure(failure)) = get_operation_result(&events) else {
            panic!("the run must fail");
        };
        let message = failure.to_string();
        assert!(
            message.contains("not found") && message.contains(&*dirs.packages.to_string_lossy()),
            "{message}"
        );
    }

    #[tokio::test]
    async fn spec_validate_finds_a_standalone_spec_by_name() {
        let dirs = dirs();
        write_standalone(&dirs.dotfiles, "gemrc", "");

        let events = collect_events(dirs.service().validate("gemrc", None).await).await;

        assert_successful_operation(&events);
        assert_eq!(results(&events), [("gemrc".to_string(), Outcome::Clean)]);
    }

    // `spec validate <name>` judges the spec against the others as `--all` does,
    // and attaches only its own collisions.
    fn names_both_specs(issues: &[(String, String)]) -> bool {
        issues.iter().any(|(field, message)| {
            field == "dotfiles[0].target"
                && message.contains("package 'alpha' (dotfiles[0])")
                && message.contains("standalone dotfile 'gem' (dotfiles[0])")
        })
    }

    fn write_colliding_pair(dirs: &Dirs) {
        write_package(
            &dirs.packages,
            "alpha.yml",
            "dotfiles:\n  - source: alpha/rc\n    target: ~/.gemrc\n",
        );
        write_standalone(&dirs.dotfiles, "gem", "");
    }

    // The warnings the run sent saying what it could not check, as sent.
    fn unchecked(events: &[PackageEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(test_common::warning_text)
            .filter(|words| words.starts_with("Could not check"))
            .collect()
    }

    #[tokio::test]
    async fn validating_a_spec_by_name_reports_a_collision_with_another_spec() {
        let dirs = dirs();
        write_colliding_pair(&dirs);

        for name in ["alpha", "gem"] {
            let events = collect_events(dirs.service().validate(name, None).await).await;

            assert_failed_answer(&events);
            // Only the named spec has a result.
            assert_eq!(
                results(&events),
                [(name.to_string(), Outcome::Failed)],
                "{name}"
            );
            let issues = issues_of(&events, name);
            assert_eq!(issues.len(), 1, "{name}: {issues:?}");
            assert!(names_both_specs(&issues), "{name}: {issues:?}");
        }
    }

    // Two package specs deploying one file, `aaa` sorting before `zeta`.
    fn write_two_colliding_packages(dirs: &Dirs) {
        for file in ["aaa.yml", "zeta.yml"] {
            write_package(
                &dirs.packages,
                file,
                "dotfiles:\n  - source: rc\n    target: ~/.gemrc\n",
            );
        }
    }

    // What a collision of `aaa`'s and `zeta`'s entries says, members in collection
    // order, whichever of the two a run is about.
    const AAA_AND_ZETA: &str = "Dotfile entries package 'aaa' (dotfiles[0]) and package 'zeta' \
                                (dotfiles[0]) both deploy to '~/.gemrc' in environment 'test', so \
                                none of them is deployed there";

    // The named spec is judged where collection lists it, so a run about the spec
    // listed first still names it first.
    #[tokio::test]
    async fn a_collision_names_its_members_in_collection_order() {
        let dirs = dirs();
        write_two_colliding_packages(&dirs);

        let events = collect_events(dirs.service().validate("aaa", None).await).await;

        assert_eq!(
            issues_of(&events, "aaa"),
            [("dotfiles[0].target".to_string(), AAA_AND_ZETA.to_string())]
        );
    }

    #[tokio::test]
    async fn validating_a_spec_by_name_beside_specs_that_do_not_collide_is_clean() {
        let dirs = dirs();
        write_package(
            &dirs.packages,
            "alpha.yml",
            "dotfiles:\n  - source: alpha/rc\n    target: ~/.alpharc\n",
        );
        write_standalone(&dirs.dotfiles, "gem", "");

        let events = collect_events(dirs.service().validate("alpha", None).await).await;

        assert_successful_operation(&events);
        assert_eq!(results(&events), [("alpha".to_string(), Outcome::Clean)]);
    }

    // Two specs that deploy one target in different environments never meet, so
    // neither is an error on the other.
    #[tokio::test]
    async fn specs_deploying_one_target_in_different_environments_do_not_collide() {
        let dirs = dirs();
        for (name, environment) in [("alpha", "test"), ("beta", "work")] {
            std::fs::write(
                dirs.packages.join(format!("{name}.yml")),
                format!(
                    "name: {name}\nenvironments:\n  {environment}:\n    install: \"true\"\n    \
                     dotfiles:\n      - source: {name}/rc\n        target: ~/.gemrc\n"
                ),
            )
            .unwrap();
        }

        let events = collect_events(dirs.service().validate("alpha", None).await).await;

        assert_eq!(results(&events), [("alpha".to_string(), Outcome::Clean)]);
    }

    // A neighbor that does not parse takes no part, and is named once as a spec no
    // collision was checked against. Its fault is not the named spec's.
    #[tokio::test]
    async fn an_unparsable_neighbor_is_named_unchecked_and_does_not_fail_the_named_spec() {
        let dirs = dirs();
        write_package(
            &dirs.packages,
            "alpha.yml",
            "dotfiles:\n  - source: alpha/rc\n    target: ~/.alpharc\n",
        );
        std::fs::write(dirs.packages.join("broken.yml"), "environments: {oops\n").unwrap();

        let events = collect_events(dirs.service().validate("alpha", None).await).await;

        assert_successful_operation(&events);
        assert_eq!(results(&events), [("alpha".to_string(), Outcome::Clean)]);
        let named = unchecked(&events);
        assert_eq!(named.len(), 1, "{events:?}");
        assert!(
            named[0].contains("packages/broken.yml") && named[0].contains("could not be loaded"),
            "{named:?}"
        );
        // A run for one name says nothing more about a file that is another name's.
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, PackageEvent::SpecSkipped { .. })),
            "{events:?}"
        );
    }

    // The collision with the specs that did load is still found.
    #[tokio::test]
    async fn a_collision_is_found_beside_an_unparsable_neighbor() {
        let dirs = dirs();
        write_colliding_pair(&dirs);
        std::fs::write(dirs.packages.join("broken.yml"), "environments: {oops\n").unwrap();

        let events = collect_events(dirs.service().validate("alpha", None).await).await;

        assert_failed_answer(&events);
        assert!(names_both_specs(&issues_of(&events, "alpha")), "{events:?}");
        assert_eq!(unchecked(&events).len(), 1, "{events:?}");
    }

    // An unparsable file beside a file of the same name is refused as both an
    // ambiguity and an unloadable spec, and is named once.
    #[tokio::test]
    async fn a_file_refused_twice_is_named_once() {
        let dirs = dirs();
        write_package(
            &dirs.packages,
            "alpha.yml",
            "dotfiles:\n  - source: alpha/rc\n    target: ~/.alpharc\n",
        );
        std::fs::write(dirs.packages.join("tool.yml"), "environments: {oops\n").unwrap();
        std::fs::write(dirs.packages.join("tool.yaml"), "environments: {oops\n").unwrap();

        let events = collect_events(dirs.service().validate("alpha", None).await).await;

        let named = unchecked(&events);
        for file in ["tool.yml", "tool.yaml"] {
            let mentions = named.iter().filter(|line| line.contains(file)).count();
            assert_eq!(mentions, 1, "{file}: {named:?}");
        }
    }

    // A spec with no entries cannot share a target, so nothing is unchecked for it.
    #[tokio::test]
    async fn a_spec_with_no_entries_is_not_told_what_could_not_be_checked() {
        let dirs = dirs();
        write_package(&dirs.packages, "loner.yml", "");
        // Another spec has an entry, which would make the run say what it could not
        // check if the gate looked at every spec instead of this one.
        write_package(
            &dirs.packages,
            "other.yml",
            "dotfiles:\n  - source: other/rc\n    target: ~/.otherrc\n",
        );
        std::fs::write(dirs.packages.join("broken.yml"), "environments: {oops\n").unwrap();

        let events = collect_events(dirs.service().validate("loner", None).await).await;

        assert_eq!(results(&events), [("loner".to_string(), Outcome::Clean)]);
        assert!(unchecked(&events).is_empty(), "{events:?}");
    }

    // Two files claiming a name that deploy only in another environment are
    // ignored by a deploy here, but a collision in that environment can still hide
    // in them, so they are named.
    #[tokio::test]
    async fn files_claiming_one_name_are_named_even_when_they_deploy_elsewhere() {
        let dirs = dirs();
        write_package(
            &dirs.packages,
            "alpha.yml",
            "dotfiles:\n  - source: alpha/rc\n    target: ~/.alpharc\n",
        );
        for file in ["gem.yml", "gem.yaml"] {
            std::fs::write(
                dirs.packages.join(file),
                "name: gem\nenvironments:\n  work:\n    install: \"true\"\n    dotfiles:\n      - \
                 source: gem/rc\n        target: ~/.alpharc\n",
            )
            .unwrap();
        }

        let events = collect_events(dirs.service().validate("alpha", None).await).await;

        let named = unchecked(&events);
        assert_eq!(named.len(), 1, "{named:?}");
        assert!(
            named[0].contains("packages/gem.yml") && named[0].contains("packages/gem.yaml"),
            "{named:?}"
        );
    }

    // Puts a directory's mode back when dropped, so a failing assertion cannot leave
    // a directory no one can remove.
    struct RestoreMode(std::path::PathBuf);

    impl Drop for RestoreMode {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    // A dotfiles directory that exists and cannot be listed hides specs: the run
    // names it once, and the named spec's result stands.
    #[tokio::test]
    async fn an_unlistable_dotfiles_directory_is_named_once() {
        use std::os::unix::fs::PermissionsExt;

        let dirs = dirs();
        write_package(
            &dirs.packages,
            "alpha.yml",
            "dotfiles:\n  - source: alpha/rc\n    target: ~/.alpharc\n",
        );
        let _restore = RestoreMode(dirs.dotfiles.clone());
        std::fs::set_permissions(&dirs.dotfiles, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root lists it anyway, and then there is nothing to test.
        if std::fs::read_dir(&dirs.dotfiles).is_ok() {
            eprintln!("SKIP: running as root, so the dotfiles directory is listable");
            return;
        }

        let events = collect_events(dirs.service().validate("alpha", None).await).await;

        assert_eq!(results(&events), [("alpha".to_string(), Outcome::Clean)]);
        let about_the_directory: Vec<_> = events
            .iter()
            .filter_map(test_common::warning_text)
            .filter(|words| words.contains("dotfiles"))
            .collect();
        assert_eq!(about_the_directory.len(), 1, "{about_the_directory:?}");
        assert!(
            about_the_directory[0].starts_with("Could not check the standalone dotfiles"),
            "{about_the_directory:?}"
        );
    }

    // An entry in an environment other than the one in use can meet a spec that could
    // not be read, since validation compares in every environment any spec declares.
    #[tokio::test]
    async fn an_entry_in_another_environment_is_told_what_could_not_be_checked() {
        let dirs = dirs();
        std::fs::write(
            dirs.packages.join("alpha.yml"),
            "name: alpha\nenvironments:\n  test:\n    install: \"true\"\n  work:\n    install: \
             \"true\"\n    dotfiles:\n      - source: alpha/rc\n        target: ~/.gemrc\n",
        )
        .unwrap();
        std::fs::write(dirs.packages.join("beta.yml"), "environments: {oops\n").unwrap();

        let events = collect_events(dirs.service().validate("alpha", None).await).await;

        let named = unchecked(&events);
        assert_eq!(named.len(), 1, "{events:?}");
        assert!(named[0].contains("packages/beta.yml"), "{named:?}");
    }

    // With the package directory gone, a name several standalone files claim is still
    // used by none of them: they are named as not checked, and no collision is
    // reported against one deploy would never use.
    #[tokio::test]
    async fn files_claiming_one_standalone_name_are_not_compared_when_the_package_directory_is_gone()
     {
        let dirs = dirs();
        write_standalone(&dirs.dotfiles, "alpha", "");
        for file in ["gem.yml", "gem.yaml"] {
            std::fs::write(
                dirs.dotfiles.join(file),
                "name: gem\ndotfiles:\n  - source: alpha/rc\n    target: ~/.alpharc\n",
            )
            .unwrap();
        }
        std::fs::remove_dir_all(&dirs.packages).unwrap();

        let events = collect_events(dirs.service().validate("alpha", None).await).await;

        assert_eq!(results(&events), [("alpha".to_string(), Outcome::Clean)]);
        let named = unchecked(&events);
        assert_eq!(named.len(), 1, "{named:?}");
        assert!(
            named[0].contains("dotfiles/gem.yml") && named[0].contains("dotfiles/gem.yaml"),
            "{named:?}"
        );
    }

    // When the package directory cannot be listed, the standalone specs are still
    // compared with each other.
    #[tokio::test]
    async fn standalone_specs_are_compared_when_the_package_directory_is_gone() {
        let dirs = dirs();
        write_standalone(&dirs.dotfiles, "gem", "");
        std::fs::write(
            dirs.dotfiles.join("other.yml"),
            "name: other\ndotfiles:\n  - source: gem/rc\n    target: ~/.gemrc\n",
        )
        .unwrap();
        std::fs::remove_dir_all(&dirs.packages).unwrap();

        let events = collect_events(dirs.service().validate("gem", None).await).await;

        assert_failed_answer(&events);
        assert!(
            issues_of(&events, "gem")
                .iter()
                .any(|(_, message)| message.contains("standalone dotfile 'other'")),
            "{events:?}"
        );
    }

    // A dotfiles directory that cannot be read hides specs. The run says so as
    // `--all` does, and the named spec's result stands.
    #[tokio::test]
    async fn an_unreadable_dotfiles_directory_is_said_and_does_not_change_the_result() {
        let dirs = dirs();
        write_package(
            &dirs.packages,
            "alpha.yml",
            "dotfiles:\n  - source: alpha/rc\n    target: ~/.alpharc\n",
        );
        std::fs::remove_dir_all(&dirs.dotfiles).unwrap();
        std::fs::write(&dirs.dotfiles, "not a directory").unwrap();

        let events = collect_events(dirs.service().validate("alpha", None).await).await;

        assert_eq!(results(&events), [("alpha".to_string(), Outcome::Clean)]);
        assert!(
            events.iter().any(|event| matches!(
                event,
                PackageEvent::Warning {
                    warning: selfie::package::event::Warning::DotfilesDirectory(warning),
                    ..
                } if warning.to_string().contains("is not a directory")
            )),
            "{events:?}"
        );
    }

    // A spec with no entry in any environment cannot collide, so what collection
    // found about the dotfiles directory is nothing to it.
    #[tokio::test]
    async fn a_spec_that_cannot_collide_hears_nothing_about_the_dotfiles_directory() {
        let dirs = dirs();
        write_package(&dirs.packages, "loner.yml", "");
        std::fs::remove_dir_all(&dirs.dotfiles).unwrap();
        std::fs::write(&dirs.dotfiles, "not a directory").unwrap();

        let events = collect_events(dirs.service().validate("loner", None).await).await;

        assert_eq!(results(&events), [("loner".to_string(), Outcome::Clean)]);
        assert!(
            !events
                .iter()
                .any(|event| test_common::warning_text(event).is_some()),
            "{events:?}"
        );
    }

    // Create and update judge the spec they write against the others, as
    // `spec validate <name>` does: a collision the write brings in is refused, and
    // one the file already had is reported.
    mod writes {
        use selfie::namespace::{NameLocation, NamespaceValidationError, Remedy};
        use selfie::package::{
            DotfileEntry, PackageBuilder, SpecOrigin,
            event::{AddEnvironment, PackageUpdateFields, SpecWrite, ValidationIssueData},
        };

        use super::*;

        const COLLISION: &str = "so none of them is deployed there";

        fn add(environment: &str) -> PackageUpdateFields {
            PackageUpdateFields {
                add_environment: Some(AddEnvironment {
                    name: environment.to_string(),
                    install: "true".to_string(),
                    check: None,
                    installed_by: None,
                    dependencies: Vec::new(),
                    recommends: Vec::new(),
                }),
                ..PackageUpdateFields::default()
            }
        }

        fn remove(environment: &str) -> PackageUpdateFields {
            PackageUpdateFields {
                remove_environment: Some(environment.to_string()),
                ..PackageUpdateFields::default()
            }
        }

        fn describe(description: &str) -> PackageUpdateFields {
            PackageUpdateFields {
                description: Some(description.to_string()),
                ..PackageUpdateFields::default()
            }
        }

        // The issues a refused write failed with, or a panic naming what it did.
        fn refused(events: &[PackageEvent], action: SpecWrite) -> Vec<ValidationIssueData> {
            match get_operation_result(events) {
                Some(OperationResult::Failure(OperationFailure::InvalidSpec {
                    action: refused_as,
                    issues,
                    ..
                })) if *refused_as == action => issues.clone(),
                other => panic!("expected the write to be refused as invalid, got {other:?}"),
            }
        }

        // The cross-spec issues among `issues`, as (field, message).
        fn collisions(issues: &[ValidationIssueData]) -> Vec<(String, String)> {
            issues
                .iter()
                .filter(|issue| issue.message.to_string().contains(COLLISION))
                .map(|issue| (issue.field.clone(), issue.message.to_string()))
                .collect()
        }

        // Every cross-spec issue any validation result the run sent carried.
        fn reported(events: &[PackageEvent], name: &str) -> Vec<(String, String)> {
            issues_of(events, name)
                .into_iter()
                .filter(|(_, message)| message.contains(COLLISION))
                .collect()
        }

        // A package spec declaring no environment, with one shared `target`, which
        // collection leaves out of every scan as a spec deploy refuses whole.
        fn write_without_environments(dirs: &Dirs, target: &str) -> std::path::PathBuf {
            let path = dirs.packages.join("alpha.yml");
            std::fs::write(
                &path,
                format!(
                    "name: alpha\nenvironments: {{}}\ndotfiles:\n  - source: alpha/rc\n    \
                     target: {target}\n"
                ),
            )
            .unwrap();
            path
        }

        // The alpha collision with the standalone `gem`, as validate words it.
        fn names_alpha_and_gem(collisions: &[(String, String)]) -> bool {
            collisions.len() == 1 && names_both_specs(collisions)
        }

        #[tokio::test]
        async fn updating_a_spec_into_a_collision_is_refused_and_writes_nothing() {
            let dirs = dirs();
            // The neighbor is standalone, so the scan has to read the dotfiles
            // directory to find it.
            write_standalone(&dirs.dotfiles, "gem", "");
            let path = write_without_environments(&dirs, "~/.gemrc");
            let before = std::fs::read(&path).unwrap();

            let events = collect_events(dirs.service().update("alpha", add("test")).await).await;

            let issues = refused(&events, SpecWrite::Update);
            assert!(names_alpha_and_gem(&collisions(&issues)), "{issues:?}");
            assert_eq!(std::fs::read(&path).unwrap(), before, "nothing was written");
        }

        #[tokio::test]
        async fn updating_into_a_collision_with_a_package_spec_is_refused() {
            let dirs = dirs();
            write_package(
                &dirs.packages,
                "beta.yml",
                "dotfiles:\n  - source: beta/rc\n    target: ~/.gemrc\n",
            );
            let path = write_without_environments(&dirs, "~/.gemrc");
            let before = std::fs::read(&path).unwrap();

            let events = collect_events(dirs.service().update("alpha", add("test")).await).await;

            let issues = refused(&events, SpecWrite::Update);
            let found = collisions(&issues);
            assert_eq!(found.len(), 1, "{issues:?}");
            assert!(
                found[0].1.contains("package 'beta' (dotfiles[0])"),
                "{found:?}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), before, "nothing was written");
        }

        // Validation's identity resolves `..` as text, so the two are one target.
        #[tokio::test]
        async fn a_target_equal_once_dot_dot_is_resolved_is_refused_as_a_collision() {
            let dirs = dirs();
            write_standalone(&dirs.dotfiles, "gem", "");
            let path = write_without_environments(&dirs, "~/x/../.gemrc");
            let before = std::fs::read(&path).unwrap();

            let events = collect_events(dirs.service().update("alpha", add("test")).await).await;

            let issues = refused(&events, SpecWrite::Update);
            assert_eq!(collisions(&issues).len(), 1, "{issues:?}");
            assert_eq!(std::fs::read(&path).unwrap(), before, "nothing was written");
        }

        #[tokio::test]
        async fn updating_a_spec_that_already_collides_saves_and_reports_it() {
            let dirs = dirs();
            write_colliding_pair(&dirs);

            let events =
                collect_events(dirs.service().update("alpha", describe("renamed")).await).await;

            assert_successful_operation(&events);
            let written = std::fs::read_to_string(dirs.packages.join("alpha.yml")).unwrap();
            assert!(written.contains("renamed"), "{written}");
            assert_eq!(results(&events), [("alpha".to_string(), Outcome::Failed)]);
            assert!(
                names_alpha_and_gem(&reported(&events, "alpha")),
                "{events:?}"
            );
        }

        // The update adds an environment the collision is then also found in, which
        // changes its message, and the collision is still the one the file had.
        #[tokio::test]
        async fn adding_an_environment_to_a_spec_that_already_collides_saves_and_reports_it() {
            let dirs = dirs();
            write_colliding_pair(&dirs);

            let events = collect_events(dirs.service().update("alpha", add("b")).await).await;

            assert_successful_operation(&events);
            let written = std::fs::read_to_string(dirs.packages.join("alpha.yml")).unwrap();
            assert!(written.contains("b:"), "{written}");
            assert!(
                names_alpha_and_gem(&reported(&events, "alpha")),
                "{events:?}"
            );
        }

        // An unknown key in `test` has deploy refuse alpha there, so on this machine
        // only gem deploys `~/.gemrc`, though alpha's shared entry collides with it
        // in `a`. Removing `test` takes the key with it, and alpha's shared entry
        // then takes part in `test`, where deploy would refuse gem's too.
        #[tokio::test]
        async fn removing_the_environment_that_hid_a_collision_is_refused() {
            let dirs = dirs();
            write_standalone(&dirs.dotfiles, "gem", "");
            let path = dirs.packages.join("alpha.yml");
            std::fs::write(
                &path,
                "name: alpha\nenvironments:\n  a:\n    install: \"true\"\n  test:\n    \
                 install: \"true\"\n    audt: x\ndotfiles:\n  - source: alpha/rc\n    \
                 target: ~/.gemrc\n",
            )
            .unwrap();
            let before = std::fs::read(&path).unwrap();

            let events = collect_events(dirs.service().update("alpha", remove("test")).await).await;

            let issues = refused(&events, SpecWrite::Update);
            let found = collisions(&issues);
            assert!(names_alpha_and_gem(&found), "{issues:?}");
            // The refusal names where the update brought the collision in, not `a`,
            // where it was already.
            assert!(found[0].1.contains("in environment 'test',"), "{found:?}");
            assert_eq!(std::fs::read(&path).unwrap(), before, "nothing was written");
        }

        // `keeper` declares `a`, so `a` is still asked after alpha drops it, and
        // alpha keeps a shared entry, so the scan still runs.
        #[tokio::test]
        async fn removing_the_environment_that_held_a_collision_saves_with_none_reported() {
            let dirs = dirs();
            write_standalone(&dirs.dotfiles, "gem", "");
            std::fs::write(
                dirs.packages.join("keeper.yml"),
                "name: keeper\nenvironments:\n  a:\n    install: \"true\"\n",
            )
            .unwrap();
            write_package(
                &dirs.packages,
                "alpha.yml",
                "  a:\n    install: \"true\"\n    dotfiles:\n      - source: alpha/rc\n        \
                 target: ~/.gemrc\ndotfiles:\n  - source: alpha/other\n    target: ~/.otherrc\n",
            );
            let control = collect_events(dirs.service().validate("alpha", None).await).await;
            assert_eq!(
                reported(&control, "alpha").len(),
                1,
                "control: the collision is there before the update"
            );

            let events = collect_events(dirs.service().update("alpha", remove("a")).await).await;

            assert_successful_operation(&events);
            let written = std::fs::read_to_string(dirs.packages.join("alpha.yml")).unwrap();
            assert!(!written.contains("~/.gemrc"), "{written}");
            assert_eq!(reported(&events, "alpha"), Vec::new());
        }

        // `beta` declares `test` and `prod`, so both are asked before the update, and
        // alpha's shared entry already meets beta's in each: deploy refuses both entries
        // in `prod` whether or not alpha declares it. Adding `prod` brings in nothing.
        #[tokio::test]
        async fn adding_an_environment_another_spec_already_collides_in_saves_and_reports_it() {
            let dirs = dirs();
            std::fs::write(
                dirs.packages.join("beta.yml"),
                "name: beta\nenvironments:\n  prod:\n    install: \"true\"\n  test:\n    \
                 install: \"true\"\ndotfiles:\n  - source: beta/rc\n    target: ~/.gemrc\n",
            )
            .unwrap();
            write_package(
                &dirs.packages,
                "alpha.yml",
                "dotfiles:\n  - source: alpha/rc\n    target: ~/.gemrc\n",
            );

            let events = collect_events(dirs.service().update("alpha", add("prod")).await).await;

            assert_successful_operation(&events);
            let written = std::fs::read_to_string(dirs.packages.join("alpha.yml")).unwrap();
            assert!(written.contains("prod:"), "{written}");
            let found = reported(&events, "alpha");
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(
                found[0].1.contains("in environment 'test', 'prod',"),
                "{found:?}"
            );
        }

        // An entry with no collision, so the run is about what it could not check.
        #[tokio::test]
        async fn updating_beside_a_spec_that_does_not_parse_says_what_it_could_not_check() {
            let dirs = dirs();
            write_package(
                &dirs.packages,
                "alpha.yml",
                "dotfiles:\n  - source: alpha/rc\n    target: ~/.alpharc\n",
            );
            std::fs::write(dirs.packages.join("beta.yml"), "name: [unclosed\n").unwrap();

            let events =
                collect_events(dirs.service().update("alpha", describe("renamed")).await).await;

            assert_successful_operation(&events);
            let lines = unchecked(&events);
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(
                lines[0].contains("packages/beta.yml")
                    && lines[0].contains("an entry deploying to a target this spec deploys"),
                "{lines:?}"
            );
        }

        fn a_package(dirs: &Dirs, name: &str, target: &str) -> selfie::package::Package {
            PackageBuilder::default()
                .name(name)
                .environment("test", |b| b.install("true"))
                .dotfiles(vec![DotfileEntry::new(format!("{name}/rc"), target)])
                .path(dirs.packages.join(format!("{name}.yml")))
                .origin(SpecOrigin::PackageDirectory)
                .build()
        }

        #[tokio::test]
        async fn creating_a_spec_that_collides_is_refused() {
            let dirs = dirs();
            write_standalone(&dirs.dotfiles, "gem", "");
            let package = a_package(&dirs, "alpha", "~/.gemrc");

            let events = collect_events(
                dirs.service()
                    .create(package)
                    .await
                    .expect("the name is free"),
            )
            .await;

            let issues = refused(&events, SpecWrite::Create);
            assert!(names_alpha_and_gem(&collisions(&issues)), "{issues:?}");
            assert!(
                !dirs.packages.join("alpha.yml").exists(),
                "nothing was written"
            );
        }

        // A standalone spec's name is taken for a package too, whichever extension
        // the standalone file has. The refusal comes from the service, so no
        // adapter can leave it out.
        #[tokio::test]
        async fn creating_a_package_named_like_a_standalone_spec_is_refused() {
            let dirs = dirs();
            write_standalone(&dirs.dotfiles, "gem", "");
            std::fs::rename(
                dirs.dotfiles.join("gem.yml"),
                dirs.dotfiles.join("gem.yaml"),
            )
            .unwrap();
            let package = a_package(&dirs, "gem", "~/.gemrc");

            let Err(NamespaceValidationError::Conflict(conflict)) =
                dirs.service().create(package).await
            else {
                panic!("a taken name is a conflict");
            };

            assert_eq!(conflict.found_in, NameLocation::Dotfiles);
            assert_eq!(conflict.paths(), [dirs.dotfiles.join("gem.yaml")]);
            assert!(
                !dirs.packages.join("gem.yml").exists(),
                "nothing was written"
            );
        }

        // A package spec that does not parse holds its name, so a create writes no
        // second spec beside it.
        #[tokio::test]
        async fn creating_a_package_beside_one_that_does_not_parse_is_refused() {
            let dirs = dirs();
            let broken = dirs.packages.join("gem.yaml");
            std::fs::write(&broken, "name: [unclosed\n").unwrap();
            let package = a_package(&dirs, "gem", "~/.gemrc");

            let Err(NamespaceValidationError::Conflict(conflict)) =
                dirs.service().create(package).await
            else {
                panic!("a taken name is a conflict");
            };

            assert_eq!(conflict.found_in, NameLocation::Packages);
            assert_eq!(conflict.paths(), std::slice::from_ref(&broken));
            assert_eq!(conflict.remedy(), Remedy::FixOrRemoveTheFile);
            assert_eq!(
                conflict.to_string(),
                format!(
                    "The name 'gem' is taken by a package spec that could not be loaded ({}).",
                    broken.display()
                )
            );
            assert!(
                !dirs.packages.join("gem.yml").exists(),
                "nothing was written"
            );
        }

        // Every later command finds a spec by its file name, so that is the name a
        // create checks: `bar.yml` for a package called `gem` collides with an
        // existing `bar`, and writing it would leave two files claiming `bar`.
        #[tokio::test]
        async fn a_create_checks_the_file_name_not_the_name_field() {
            let dirs = dirs();
            let existing = dirs.packages.join("bar.yaml");
            std::fs::write(&existing, "name: bar\n").unwrap();
            let package = PackageBuilder::default()
                .name("gem")
                .environment("test", |b| b.install("true"))
                .path(dirs.packages.join("bar.yml"))
                .build();

            let Err(NamespaceValidationError::Conflict(conflict)) =
                dirs.service().create(package).await
            else {
                panic!("a taken name is a conflict");
            };

            assert_eq!(conflict.name, "bar");
            assert_eq!(conflict.paths(), [existing]);
            assert!(
                !dirs.packages.join("bar.yml").exists(),
                "nothing was written"
            );
        }

        // A package directory that does not exist yet holds no name, and the save
        // creates it. Refusing would leave a fresh machine unable to create its
        // first package.
        #[tokio::test]
        async fn a_create_makes_the_package_directory_that_is_not_there() {
            let dirs = dirs();
            std::fs::remove_dir(&dirs.packages).unwrap();
            let package = a_package(&dirs, "gem", "~/.gemrc");

            let stream = dirs.service().create(package).await;
            let events = collect_events(stream.expect("the name is free")).await;

            assert_successful_operation(&events);
            assert!(dirs.packages.join("gem.yml").exists());
        }

        // The check a caller makes ahead of a create gives the create's answer, for
        // a free name and for a taken one.
        #[tokio::test]
        async fn the_check_ahead_of_a_create_answers_as_the_create_does() {
            let dirs = dirs();
            write_standalone(&dirs.dotfiles, "gem", "");
            let service = dirs.service();

            assert!(service.check_new_name("free").is_ok());
            let asked = service.check_new_name("gem").unwrap_err().to_string();
            let Err(refused) = service.create(a_package(&dirs, "gem", "~/.gemrc")).await else {
                panic!("a taken name is refused");
            };
            assert_eq!(asked, refused.to_string());
        }

        // An update and a create name the members in collection order too, the
        // created spec where its file will be listed.
        #[tokio::test]
        async fn writes_name_a_collision_s_members_in_collection_order() {
            let dirs = dirs();
            write_two_colliding_packages(&dirs);

            let events = collect_events(dirs.service().update("aaa", describe("x")).await).await;
            assert_eq!(
                reported(&events, "aaa"),
                [("dotfiles[0].target".to_string(), AAA_AND_ZETA.to_string())]
            );

            let package = a_package(&dirs, "mmm", "~/.gemrc");
            let events = collect_events(
                dirs.service()
                    .create(package)
                    .await
                    .expect("the name is free"),
            )
            .await;
            assert_eq!(
                collisions(&refused(&events, SpecWrite::Create)),
                [(
                    "dotfiles[0].target".to_string(),
                    "Dotfile entries package 'aaa' (dotfiles[0]), package 'mmm' (dotfiles[0]) \
                     and package 'zeta' (dotfiles[0]) all deploy to '~/.gemrc' in environment \
                     'test', so none of them is deployed there"
                        .to_string()
                )]
            );
        }
    }
}

// A failed install command's warning names the command that failed, since the
// warning carries nothing else to locate it by.
#[tokio::test]
async fn a_failed_command_warning_names_the_command() {
    let temp_dir = TempDir::new().unwrap();
    std::fs::write(
        temp_dir.path().join("broken.yaml"),
        "name: broken\nenvironments:\n  test:\n    install: \"exit 3\"\n    check: \"false\"\n",
    )
    .unwrap();
    let service = create_service_test_service(&temp_dir);

    let events = collect_events(service.install("broken", InstallOptions::default()).await).await;

    let warnings: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            PackageEvent::Warning { warning, .. } => Some(warning.to_string()),
            _ => None,
        })
        .filter(|warning| warning.contains("failed with exit code"))
        .collect();
    assert_eq!(
        warnings,
        vec!["The `install` command failed with exit code 3"],
        "{events:#?}"
    );
}

// `installed-by --all` reports the packages it leaves out once per reason, naming
// each, and counts every one as a refusal.
#[tokio::test]
async fn an_installed_by_check_of_every_package_groups_the_packages_it_refuses() {
    let temp_dir = TempDir::new().unwrap();
    for (name, key) in [("a", "version"), ("b", "audt"), ("c", "version")] {
        std::fs::write(
            temp_dir.path().join(format!("{name}.yaml")),
            format!("name: {name}\n{key}: 1\nenvironments:\n  test:\n    install: \"true\"\n"),
        )
        .unwrap();
    }
    let service = create_service_test_service(&temp_dir);

    let events = collect_events(service.installed_by_all().await).await;

    let refused: Vec<(String, Vec<String>)> = events
        .iter()
        .filter_map(|e| match e {
            PackageEvent::PackagesRefused {
                reason, packages, ..
            } => Some((
                reason.to_string(),
                packages.iter().map(|p| p.name.clone()).collect(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(refused.len(), 2, "{refused:#?}");
    assert!(refused[0].0.contains("version"), "{refused:#?}");
    assert_eq!(refused[0].1, ["a", "c"]);
    assert_eq!(refused[1].1, ["b"]);
    match get_operation_result(&events) {
        Some(OperationResult::Success(
            selfie::package::event::OperationSuccess::AllPackageInstalledByChecked {
                refused_count,
                ..
            },
        )) => assert_eq!(*refused_count, 3, "{events:#?}"),
        other => panic!("expected an installed-by result, got {other:?}"),
    }
}

// A cancel during the recommends names every recommend it left untried, in
// the order listed. The cancel lands in `r1`, which started, so it is not
// named; `r2`, `r3` and `r4` come after it and never start or run a command.
#[tokio::test]
async fn a_cancel_during_the_recommends_names_the_ones_left_untried() {
    use selfie::{
        config::SelfieConfigBuilder,
        fs::RealFileSystem,
        package::{SpecOrigin, repository::YamlPackageRepository, service::PackageServiceImpl},
    };
    use test_common::FakeCommandRunner;
    use tokio_util::sync::CancellationToken;

    let temp_dir = TempDir::new().unwrap();
    let package_dir = temp_dir.path().to_path_buf();
    std::fs::write(
        package_dir.join("root.yml"),
        "name: root\nenvironments:\n  test:\n    check: \"check-root\"\n    install: \
         \"install-root\"\n    recommends:\n      - r1\n      - r2\n      - r3\n      - r4\n",
    )
    .unwrap();
    for name in ["r1", "r2", "r3", "r4"] {
        std::fs::write(
            package_dir.join(format!("{name}.yml")),
            format!(
                "name: {name}\nenvironments:\n  test:\n    check: \"check-{name}\"\n    \
                 install: \"install-{name}\"\n"
            ),
        )
        .unwrap();
    }

    let token = CancellationToken::new();
    let runner = FakeCommandRunner::new()
        .succeeding("check-root", b"")
        .succeeding("check-r1", b"")
        .canceling("check-r1", &token);
    let config = SelfieConfigBuilder::default()
        .environment("test")
        .package_directory(&package_dir)
        .build();
    let service = PackageServiceImpl::new(
        YamlPackageRepository::new(
            RealFileSystem,
            package_dir.clone(),
            SpecOrigin::PackageDirectory,
        ),
        YamlPackageRepository::new(
            RealFileSystem,
            config.dotfiles_directory(),
            SpecOrigin::DotfilesDirectory,
        ),
        runner.clone(),
        test_common::isolated_git_adapter(),
        config,
        token,
    );

    let events = collect_events(service.install("root", InstallOptions::default()).await).await;

    assert!(
        events.iter().any(|e| matches!(
            e,
            PackageEvent::RecommendStarted { recommend_name, .. } if recommend_name == "r1"
        )),
        "control: the first recommend started, so the cancel landed inside it: {events:#?}"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            PackageEvent::RecommendStarted { recommend_name, .. } if recommend_name != "r1"
        )),
        "no recommend after the cancel may start: {events:#?}"
    );
    let ran: Vec<String> = runner
        .calls()
        .into_iter()
        .map(|(command, _)| command)
        .collect();
    assert!(
        ran.iter().any(|command| command == "check-r1"),
        "control: {ran:?}"
    );
    assert!(
        !ran.iter().any(|command| ["r2", "r3", "r4"]
            .iter()
            .any(|name| command.ends_with(name))),
        "no command may run for a recommend after the cancel: {ran:?}"
    );
    let untried: Vec<&Vec<String>> = events
        .iter()
        .filter_map(|e| match e {
            PackageEvent::RecommendsUntried { names, .. } => Some(names),
            _ => None,
        })
        .collect();
    assert_eq!(
        untried,
        [&vec!["r2".to_string(), "r3".to_string(), "r4".to_string()]],
        "{events:#?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PackageEvent::Canceled { .. })),
        "{events:#?}"
    );
}

// A recommend the cancel stops part way, here between its dependency and
// itself, is named with the untried ones and not reported as failed.
#[tokio::test]
async fn a_recommend_the_cancel_stops_part_way_is_named_untried() {
    use selfie::{
        fs::RealFileSystem,
        package::{SpecOrigin, repository::YamlPackageRepository, service::PackageServiceImpl},
    };
    use test_common::{FakeCommandRunner, config::service_test_config_with_dir};
    use tokio_util::sync::CancellationToken;

    let temp_dir = TempDir::new().unwrap();
    let package_dir = temp_dir.path().to_path_buf();
    std::fs::write(
        package_dir.join("root.yml"),
        "name: root\nenvironments:\n  test:\n    check: \"check-root\"\n    install: \
         \"install-root\"\n    recommends:\n      - rec\n",
    )
    .unwrap();
    std::fs::write(
        package_dir.join("rec.yml"),
        "name: rec\nenvironments:\n  test:\n    check: \"check-rec\"\n    install: \
         \"install-rec\"\n    dependencies:\n      - dep\n",
    )
    .unwrap();
    std::fs::write(
        package_dir.join("dep.yml"),
        "name: dep\nenvironments:\n  test:\n    check: \"check-dep\"\n    install: \
         \"install-dep\"\n",
    )
    .unwrap();

    let token = CancellationToken::new();
    let runner = FakeCommandRunner::new()
        .succeeding("check-root", b"")
        .succeeding("check-dep", b"")
        .canceling("check-dep", &token);
    let config = service_test_config_with_dir(&package_dir);
    let service = PackageServiceImpl::new(
        YamlPackageRepository::new(
            RealFileSystem,
            package_dir.clone(),
            SpecOrigin::PackageDirectory,
        ),
        YamlPackageRepository::new(
            RealFileSystem,
            config.dotfiles_directory(),
            SpecOrigin::DotfilesDirectory,
        ),
        runner.clone(),
        test_common::isolated_git_adapter(),
        config,
        token,
    );

    let events = collect_events(service.install("root", InstallOptions::default()).await).await;

    assert!(
        events.iter().any(|e| matches!(
            e,
            PackageEvent::RecommendStarted { recommend_name, .. } if recommend_name == "rec"
        )),
        "control: the recommend started before the cancel: {events:#?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PackageEvent::RecommendFailed { .. })),
        "{events:#?}"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            PackageEvent::RecommendsUntried { names, .. } if names == &["rec".to_string()]
        )),
        "{events:#?}"
    );
}

// A recommend whose own command ran and failed is reported failed, and is not
// among the untried, whether the cancel interrupted the command or landed while
// the command failed for its own reason. Only what happened decides it, never
// the token's state afterwards.
#[tokio::test]
async fn a_recommend_whose_command_failed_under_a_cancel_is_reported_failed() {
    use selfie::{
        commands::CommandError,
        fs::RealFileSystem,
        package::{SpecOrigin, repository::YamlPackageRepository, service::PackageServiceImpl},
    };
    use test_common::{FakeCommandRunner, config::service_test_config_with_dir};
    use tokio_util::sync::CancellationToken;

    for (case, interrupted) in [
        ("interrupted", true),
        ("failed as the cancel landed", false),
    ] {
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().to_path_buf();
        std::fs::write(
            package_dir.join("root.yml"),
            "name: root\nenvironments:\n  test:\n    check: \"check-root\"\n    install: \
             \"install-root\"\n    recommends:\n      - rec\n",
        )
        .unwrap();
        std::fs::write(
            package_dir.join("rec.yml"),
            "name: rec\nenvironments:\n  test:\n    check: \"check-rec\"\n    install: \
             \"install-rec\"\n",
        )
        .unwrap();

        let token = CancellationToken::new();
        let runner = FakeCommandRunner::new()
            .succeeding("check-root", b"")
            .failing("check-rec", b"");
        let runner = if interrupted {
            runner.erroring(
                "install-rec",
                CommandError::Canceled {
                    command: "install-rec".to_string(),
                    working_directory: package_dir.clone(),
                },
            )
        } else {
            runner.failing("install-rec", b"no such formula")
        }
        .canceling("install-rec", &token);
        let config = service_test_config_with_dir(&package_dir);
        let service = PackageServiceImpl::new(
            YamlPackageRepository::new(
                RealFileSystem,
                package_dir.clone(),
                SpecOrigin::PackageDirectory,
            ),
            YamlPackageRepository::new(
                RealFileSystem,
                config.dotfiles_directory(),
                SpecOrigin::DotfilesDirectory,
            ),
            runner,
            test_common::isolated_git_adapter(),
            config,
            token,
        );

        let events = collect_events(service.install("root", InstallOptions::default()).await).await;

        assert!(
            events.iter().any(|e| matches!(
                e,
                PackageEvent::RecommendFailed { recommend_name, .. } if recommend_name == "rec"
            )),
            "{case}: the recommend must be reported failed: {events:#?}"
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                PackageEvent::RecommendsUntried { names, .. } if names.iter().any(|n| n == "rec")
            )),
            "{case}: a recommend that ran is not untried: {events:#?}"
        );
    }
}

// A blank command is one with no words once whitespace and comments are set
// aside. It runs nothing, so install, check and installed-by treat it as no command
// rather than running it and reporting what an empty shell returns.
mod blank_commands {
    use selfie::{
        fs::RealFileSystem,
        package::{
            Package,
            event::{InstalledByResult, OperationSuccess},
            git_adapter::GixGitStatusProvider,
            port::PackageError,
            repository::YamlPackageRepository,
            service::PackageServiceImpl,
        },
    };
    use test_common::{FakeCommandRunner, create_service_test_service_with_runner};

    use super::*;

    fn service(
        dir: &TempDir,
        runner: &FakeCommandRunner,
    ) -> PackageServiceImpl<
        YamlPackageRepository<RealFileSystem>,
        FakeCommandRunner,
        GixGitStatusProvider,
    > {
        create_service_test_service_with_runner(dir, runner.clone())
    }

    // A spec named `name` whose `test` environment holds `body`.
    fn spec(dir: &TempDir, name: &str, body: &str) {
        std::fs::write(
            dir.path().join(format!("{name}.yml")),
            format!("name: {name}\nenvironments:\n  test:\n{body}"),
        )
        .unwrap();
    }

    fn failure(events: &[PackageEvent]) -> &OperationFailure {
        match get_operation_result(events) {
            Some(OperationResult::Failure(failure)) => failure,
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_blank_install_refuses_and_runs_nothing() {
        for blank in ["\"\"", "\"   \"", "\"# TODO\""] {
            let dir = TempDir::new().unwrap();
            spec(&dir, "app", &format!("    install: {blank}\n"));
            let runner = FakeCommandRunner::new();

            let events = collect_events(
                service(&dir, &runner)
                    .install("app", InstallOptions::default())
                    .await,
            )
            .await;

            assert!(
                matches!(
                    failure(&events),
                    OperationFailure::Package(PackageError::NoInstallCommand { .. })
                ),
                "{blank}: {events:?}"
            );
            assert_eq!(runner.calls(), Vec::new(), "{blank}");
        }
    }

    // A blank install is refused before anything runs, so the dependency ahead of
    // it in the install order is not installed for a package that cannot be.
    #[tokio::test]
    async fn a_blank_install_is_refused_before_its_dependencies_install() {
        let dir = TempDir::new().unwrap();
        spec(
            &dir,
            "app",
            "    install: \"# TODO\"\n    dependencies: [dep]\n",
        );
        spec(
            &dir,
            "dep",
            "    install: \"install-dep\"\n    check: \"check-dep\"\n",
        );
        let runner = FakeCommandRunner::new()
            .failing("check-dep", b"")
            .succeeding("install-dep", b"");

        let events = collect_events(
            service(&dir, &runner)
                .install("app", InstallOptions::default())
                .await,
        )
        .await;

        let OperationFailure::Package(PackageError::NoInstallCommand { package_name, .. }) =
            failure(&events)
        else {
            panic!("expected no install command: {events:?}");
        };
        assert_eq!(package_name, "app");
        assert_eq!(runner.calls(), Vec::new(), "{events:?}");
    }

    // An installed dependency whose spec still has a placeholder install does not
    // block what depends on it: its check says it is installed, so nothing about
    // it needs installing. The check runs once, before anything installs.
    #[tokio::test]
    async fn an_installed_dependency_with_a_blank_install_does_not_block() {
        let dir = TempDir::new().unwrap();
        spec(
            &dir,
            "app",
            "    install: \"install-app\"\n    dependencies: [pre]\n",
        );
        spec(
            &dir,
            "pre",
            "    install: \"# TODO\"\n    check: \"check-pre\"\n",
        );
        // `app` has no check, so nothing verifies its install and the run turns
        // on `pre` alone.
        let runner = FakeCommandRunner::new()
            .succeeding("check-pre", b"")
            .succeeding("install-app", b"");

        let events = collect_events(
            service(&dir, &runner)
                .install("app", InstallOptions::default())
                .await,
        )
        .await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(_))
            ),
            "{events:?}"
        );
        let commands: Vec<String> = runner.calls().into_iter().map(|(c, _)| c).collect();
        assert_eq!(
            commands.first().map(String::as_str),
            Some("check-pre"),
            "{commands:?}"
        );
        assert_eq!(
            commands.iter().filter(|c| *c == "check-pre").count(),
            1,
            "{commands:?}"
        );
        assert!(
            commands.contains(&"install-app".to_string()),
            "{commands:?}"
        );
    }

    // A dependency whose install is blank and whose check says it is not installed
    // cannot be installed, so it is refused, named with the package that requires
    // it, before anything installs.
    #[tokio::test]
    async fn a_dependency_that_cannot_be_installed_is_refused_first_and_named() {
        let dir = TempDir::new().unwrap();
        spec(
            &dir,
            "app",
            "    install: \"install-app\"\n    dependencies: [first, pre]\n",
        );
        spec(&dir, "first", "    install: \"install-first\"\n");
        spec(&dir, "pre", "    install: \"\"\n    check: \"check-pre\"\n");
        let runner = FakeCommandRunner::new()
            .failing("check-pre", b"")
            .succeeding("install-first", b"")
            .succeeding("install-app", b"");

        let events = collect_events(
            service(&dir, &runner)
                .install("app", InstallOptions::default())
                .await,
        )
        .await;

        let OperationFailure::Package(PackageError::NoInstallCommand {
            package_name,
            required_by,
            ..
        }) = failure(&events)
        else {
            panic!("expected no install command: {events:?}");
        };
        assert_eq!(package_name, "pre");
        assert_eq!(required_by.as_deref(), Some("app"));
        let commands: Vec<String> = runner.calls().into_iter().map(|(c, _)| c).collect();
        assert_eq!(commands, ["check-pre"], "nothing may install: {events:?}");
    }

    // A blank install whose check cannot answer reports why it could not, here a
    // timeout naming `command_timeout`, rather than sending the user to write an
    // install command. Nothing installs.
    #[tokio::test]
    async fn a_blank_install_whose_check_times_out_reports_the_timeout() {
        use selfie::{
            commands::runner::{CommandError, TimedOut},
            package::event::CommandFailure,
        };

        let dir = TempDir::new().unwrap();
        spec(
            &dir,
            "app",
            "    install: \"install-app\"\n    dependencies: [slow]\n",
        );
        spec(
            &dir,
            "slow",
            "    install: \"# TODO\"\n    check: \"check-slow\"\n",
        );
        let runner = FakeCommandRunner::new()
            .erroring(
                "check-slow",
                CommandError::Timeout {
                    command: "check-slow".to_string(),
                    timeout: std::time::Duration::from_secs(1),
                    limit: selfie::commands::runner::TimeLimit::Total,
                    working_directory: std::path::PathBuf::from("/"),
                },
            )
            .succeeding("install-app", b"");

        let events = collect_events(
            service(&dir, &runner)
                .install("app", InstallOptions::default())
                .await,
        )
        .await;

        assert!(
            matches!(
                failure(&events),
                OperationFailure::CommandError(CommandFailure::TimedOut(timed_out))
                    if *timed_out == TimedOut::new(
                        "check-slow",
                        std::time::Duration::from_secs(1),
                        selfie::commands::runner::TimeLimit::Total,
                    )
            ),
            "{events:?}"
        );
        let commands: Vec<String> = runner.calls().into_iter().map(|(c, _)| c).collect();
        assert_eq!(commands, ["check-slow"], "nothing may install: {events:?}");
    }

    // A dependency with no entry for this environment is refused before anything
    // installs, named with the package that requires it.
    #[tokio::test]
    async fn a_dependency_missing_this_environment_is_refused_first() {
        let dir = TempDir::new().unwrap();
        spec(
            &dir,
            "app",
            "    install: \"install-app\"\n    dependencies: [first, elsewhere]\n",
        );
        spec(&dir, "first", "    install: \"install-first\"\n");
        std::fs::write(
            dir.path().join("elsewhere.yml"),
            "name: elsewhere\nenvironments:\n  other:\n    install: \"true\"\n",
        )
        .unwrap();
        let runner = FakeCommandRunner::new();

        let events = collect_events(
            service(&dir, &runner)
                .install("app", InstallOptions::default())
                .await,
        )
        .await;

        let OperationFailure::Package(PackageError::EnvironmentNotFound {
            package_name,
            required_by,
            ..
        }) = failure(&events)
        else {
            panic!("expected environment not found: {events:?}");
        };
        assert_eq!(package_name, "elsewhere");
        assert_eq!(required_by.as_deref(), Some("app"));
        assert_eq!(runner.calls(), Vec::new(), "nothing may run: {events:?}");
    }

    // A recommend is judged the same way: one that cannot be installed fails as a
    // recommend, and its dependencies are not installed for it.
    #[tokio::test]
    async fn a_recommend_that_cannot_be_installed_installs_none_of_its_dependencies() {
        let dir = TempDir::new().unwrap();
        spec(
            &dir,
            "root",
            "    install: \"install-root\"\n    recommends: [rec]\n",
        );
        spec(
            &dir,
            "rec",
            "    install: \"# TODO\"\n    dependencies: [rdep]\n",
        );
        spec(&dir, "rdep", "    install: \"install-rdep\"\n");
        let runner = FakeCommandRunner::new().succeeding("install-root", b"");

        let events = collect_events(
            service(&dir, &runner)
                .install("root", InstallOptions::default())
                .await,
        )
        .await;

        assert!(
            events.iter().any(|e| matches!(
                e,
                PackageEvent::RecommendFailed { recommend_name, .. } if recommend_name == "rec"
            )),
            "{events:?}"
        );
        let commands: Vec<String> = runner.calls().into_iter().map(|(c, _)| c).collect();
        assert!(
            !commands.contains(&"install-rdep".to_string()),
            "{commands:?}"
        );
    }

    // The worst case: a real install beside a blank check. The blank check is no
    // check, so the install runs.
    #[tokio::test]
    async fn a_blank_check_does_not_make_install_think_it_is_installed() {
        let dir = TempDir::new().unwrap();
        spec(
            &dir,
            "app",
            "    install: \"install-app\"\n    check: \"\"\n",
        );
        let runner = FakeCommandRunner::new().succeeding("install-app", b"");

        let events = collect_events(
            service(&dir, &runner)
                .install("app", InstallOptions::default())
                .await,
        )
        .await;

        // The install runs first, with no check before it. (Locating the
        // installed executable runs `which` afterwards.)
        let commands: Vec<String> = runner.calls().into_iter().map(|(c, _)| c).collect();
        assert_eq!(
            commands.first().map(String::as_str),
            Some("install-app"),
            "{commands:?}"
        );
        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(
                    OperationSuccess::PackageInstalled {
                        was_already_installed: false,
                        ..
                    }
                ))
            ),
            "{events:?}"
        );
    }

    // An environment whose check is blank is not offered as one that has a check.
    #[tokio::test]
    async fn a_blank_check_refuses_and_is_not_offered_elsewhere() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("app.yml"),
            "name: app\nenvironments:\n  test:\n    install: \"true\"\n    check: \" \"\n  \
             other:\n    install: \"true\"\n    check: \"# later\"\n  third:\n    install: \
             \"true\"\n    check: \"check-app\"\n",
        )
        .unwrap();
        let runner = FakeCommandRunner::new();

        let events = collect_events(service(&dir, &runner).check("app").await).await;

        let OperationFailure::Package(PackageError::NoCheckCommand {
            other_envs_with_check,
            ..
        }) = failure(&events)
        else {
            panic!("expected no check command: {events:?}");
        };
        assert_eq!(other_envs_with_check, &["third".to_string()]);
        assert_eq!(runner.calls(), Vec::new());
    }

    #[tokio::test]
    async fn a_blank_installed_by_command_is_no_installed_by_command() {
        let dir = TempDir::new().unwrap();
        spec(
            &dir,
            "app",
            "    install: \"true\"\n    installed_by: \"\"\n",
        );
        let runner = FakeCommandRunner::new();

        let events = collect_events(service(&dir, &runner).installed_by("app").await).await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(
                    OperationSuccess::PackageInstalledByChecked {
                        installed_by_result: InstalledByResult::NoInstalledByCommand,
                        ..
                    }
                ))
            ),
            "{events:?}"
        );
        assert_eq!(runner.calls(), Vec::new());
    }

    // spec create's template writes its install and check as comments, which run
    // nothing, so installing it refuses as having no install command.
    #[tokio::test]
    async fn the_spec_create_template_does_not_install() {
        let dir = TempDir::new().unwrap();
        let template = Package::new_template("fresh");
        let yaml = selfie::yaml::serialize(&template)
            .unwrap()
            .replace("default:", "test:");
        std::fs::write(dir.path().join("fresh.yml"), yaml).unwrap();
        let runner = FakeCommandRunner::new();

        let events = collect_events(
            service(&dir, &runner)
                .install("fresh", InstallOptions::default())
                .await,
        )
        .await;

        assert!(
            matches!(
                failure(&events),
                OperationFailure::Package(PackageError::NoInstallCommand { .. })
            ),
            "{events:?}"
        );
        assert_eq!(runner.calls(), Vec::new());
    }
}

// A command that runs past `command_timeout` is reported as having timed out, by
// one value whichever command it was, never as an invalid command.
mod timeouts {
    use std::{path::PathBuf, time::Duration};

    use selfie::{
        commands::runner::{CommandError, TimeLimit, TimedOut},
        package::event::CommandFailure,
    };
    use test_common::{FakeCommandRunner, create_service_test_service_with_runner};

    use super::*;

    fn timing_out(command: &str, limit: TimeLimit) -> FakeCommandRunner {
        FakeCommandRunner::new().erroring(
            command,
            CommandError::Timeout {
                command: command.to_string(),
                timeout: Duration::from_secs(2),
                limit,
                working_directory: PathBuf::from("/"),
            },
        )
    }

    async fn run(
        runner: FakeCommandRunner,
        check: bool,
    ) -> Vec<selfie::package::event::PackageEvent> {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("app.yml"),
            "name: app\nenvironments:\n  test:\n    install: \"install-app\"\n    check: \
             \"check-app\"\n",
        )
        .unwrap();
        let service = create_service_test_service_with_runner(&dir, runner);
        if check {
            collect_events(service.check("app").await).await
        } else {
            collect_events(service.install("app", InstallOptions::default()).await).await
        }
    }

    fn timed_out(events: &[selfie::package::event::PackageEvent]) -> TimedOut {
        match get_operation_result(events) {
            Some(OperationResult::Failure(OperationFailure::CommandError(
                CommandFailure::TimedOut(timed_out),
            ))) => timed_out.clone(),
            other => panic!("expected a timeout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_check_that_times_out_fails_as_a_timeout() {
        let events = run(timing_out("check-app", TimeLimit::Total), true).await;

        assert_eq!(
            timed_out(&events),
            TimedOut::new("check-app", Duration::from_secs(2), TimeLimit::Total)
        );
    }

    // An install's timeout, with the pipes it carries.
    fn install_timed_out(
        events: &[selfie::package::event::PackageEvent],
    ) -> (TimedOut, String, String) {
        match get_operation_result(events) {
            Some(OperationResult::Failure(OperationFailure::CommandError(
                CommandFailure::InstallTimedOut {
                    timed_out,
                    stdout,
                    stderr,
                },
            ))) => (
                timed_out.clone(),
                stdout.as_str().to_string(),
                stderr.as_str().to_string(),
            ),
            other => panic!("expected an install's timeout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_install_that_times_out_fails_as_the_same_timeout() {
        for limit in [TimeLimit::Silence, TimeLimit::Total] {
            // The pre-install check answers "not installed", so the install runs.
            let runner = timing_out("install-app", limit).failing("check-app", b"");

            let events = run(runner, false).await;

            // The fake prints nothing before it times out, so both pipes are empty.
            assert_eq!(
                install_timed_out(&events),
                (
                    TimedOut::new("install-app", Duration::from_secs(2), limit),
                    String::new(),
                    String::new()
                )
            );
        }
    }
}

// A check that gave no answer says why: a canceled check reads as canceled, and
// one that could not start or enter its directory says so, in `package check`,
// in `package list` and in a dependency's status.
mod checks_that_gave_no_answer {
    use std::{path::PathBuf, time::Duration};

    use selfie::{
        commands::runner::{CommandError, TimeLimit, TimedOut},
        package::event::{
            CheckFailure, CheckResult, CheckVerdict, EnvironmentStatus, OperationSuccess,
            UnknownStatus,
        },
    };
    use test_common::{FakeCommandRunner, create_service_test_service_with_runner};

    use super::*;

    fn canceled(command: &str) -> FakeCommandRunner {
        FakeCommandRunner::new().erroring(
            command,
            CommandError::Canceled {
                command: command.to_string(),
                working_directory: PathBuf::from("/"),
            },
        )
    }

    fn timing_out(command: &str, limit: TimeLimit) -> FakeCommandRunner {
        FakeCommandRunner::new().erroring(
            command,
            CommandError::Timeout {
                command: command.to_string(),
                timeout: Duration::from_secs(2),
                limit,
                working_directory: PathBuf::from("/"),
            },
        )
    }

    // Writes a spec for `app`, whose check is `check-app`.
    fn app(dir: &TempDir) {
        std::fs::write(
            dir.path().join("app.yml"),
            "name: app\nenvironments:\n  test:\n    install: \"install-app\"\n    check: \
             \"check-app\"\n",
        )
        .unwrap();
    }

    // Runs `package check app` and returns the row it sent, with every event.
    async fn checked(runner: FakeCommandRunner) -> (Option<CheckResult>, Vec<PackageEvent>) {
        let dir = TempDir::new().unwrap();
        app(&dir);
        let service = create_service_test_service_with_runner(&dir, runner);
        let events = collect_events(service.check("app").await).await;
        let row = events.iter().find_map(|event| match event {
            PackageEvent::CheckResultCompleted { check_result, .. } => {
                Some(check_result.result.clone())
            }
            _ => None,
        });
        (row, events)
    }

    // Output long enough to be cut, with a mark at each end and filler between.
    fn long_output() -> String {
        format!("HEAD-MARK{}TAIL-MARK", "x".repeat(10_000))
    }

    // Asserts that `shown` kept both ends of `long_output` and cut the middle once.
    fn assert_cut_at_both_ends(shown: &str) {
        assert!(shown.contains("HEAD-MARK"), "{shown}");
        assert!(shown.contains("TAIL-MARK"), "{shown}");
        assert_eq!(shown.matches("bytes elided").count(), 1, "{shown}");
        assert!(!shown.contains(&"x".repeat(1500)), "{shown}");
    }

    // A passing check's stdout reaches the row cut at both ends.
    #[tokio::test]
    async fn a_passing_checks_long_stdout_is_cut_at_both_ends() {
        let runner = FakeCommandRunner::new().succeeding("check-app", long_output().as_bytes());

        let (row, _) = checked(runner).await;

        let Some(CheckResult::Success { stdout, .. }) = row else {
            panic!("expected a passing check, got {row:?}");
        };
        assert_cut_at_both_ends(&stdout.to_string());
    }

    // A failing check's stdout reaches the row cut at both ends.
    #[tokio::test]
    async fn a_failing_checks_long_stdout_is_cut_at_both_ends() {
        let runner = FakeCommandRunner::new().failing_with_stdout(
            "check-app",
            long_output().as_bytes(),
            b"",
        );

        let (row, _) = checked(runner).await;

        let Some(CheckResult::Failed { stdout, .. }) = row else {
            panic!("expected a failing check, got {row:?}");
        };
        assert_cut_at_both_ends(&stdout.to_string());
    }

    // A failing check's stderr reaches the row cut at both ends.
    #[tokio::test]
    async fn a_failing_checks_long_stderr_is_cut_at_both_ends() {
        let runner = FakeCommandRunner::new().failing("check-app", long_output().as_bytes());

        let (row, _) = checked(runner).await;

        let Some(CheckResult::Failed { stderr, .. }) = row else {
            panic!("expected a failing check, got {row:?}");
        };
        assert_cut_at_both_ends(&stderr.to_string());
    }

    // Output within the bound is kept whole.
    #[tokio::test]
    async fn a_passing_checks_short_stdout_is_kept_whole() {
        let runner = FakeCommandRunner::new().succeeding("check-app", b"app 1.2.3\n");

        let (row, _) = checked(runner).await;

        let Some(CheckResult::Success { stdout, .. }) = row else {
            panic!("expected a passing check, got {row:?}");
        };
        assert_eq!(stdout.to_string(), "app 1.2.3\n");
    }

    // A long run of blank stderr reaches the row blank, not as an elision
    // marker, so a reader can still fall back to what the check put on stdout.
    #[tokio::test]
    async fn a_failing_checks_long_blank_stderr_stays_blank() {
        let runner = FakeCommandRunner::new().failing_with_stdout(
            "check-app",
            b"app is missing\n",
            " \n".repeat(2000).as_bytes(),
        );

        let (row, _) = checked(runner).await;

        let Some(CheckResult::Failed { stdout, stderr, .. }) = row else {
            panic!("expected a failing check, got {row:?}");
        };
        assert_eq!(stderr.to_string(), "");
        assert_eq!(stdout.to_string(), "app is missing\n");
    }

    // The stderr the completion carries is the row's already-cut text. A second
    // cut would still leave one marker, but it would count the bytes the first
    // marker took up, so the marker has to name the bytes the command wrote
    // past the bound: 10018 written, 2000 kept.
    #[tokio::test]
    async fn a_failing_checks_completion_cuts_stderr_once() {
        let runner = FakeCommandRunner::new().failing("check-app", long_output().as_bytes());

        let (_, events) = checked(runner).await;

        let verdict = events
            .iter()
            .find_map(|event| match event {
                PackageEvent::Completed {
                    result:
                        OperationResult::Success(OperationSuccess::PackageChecked {
                            verdict: verdict @ CheckVerdict::NotInstalled { .. },
                            ..
                        }),
                    ..
                } => Some(verdict),
                _ => None,
            })
            .expect("a failing check completes as not installed");
        let shown = format!("{verdict:?}");
        assert_cut_at_both_ends(&shown);
        assert!(shown.contains("(8018 bytes elided)"), "{shown}");
    }

    // A check the run's cancellation stopped sends a row that says canceled,
    // and the run still fails as a canceled one.
    #[tokio::test]
    async fn a_canceled_check_sends_a_canceled_row_and_fails() {
        let (row, events) = checked(canceled("check-app")).await;

        assert!(
            matches!(
                row,
                Some(CheckResult::CouldNotRun(CheckFailure::Canceled { .. }))
            ),
            "{row:?}"
        );
        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Failure(_))
            ),
            "{events:?}"
        );
    }

    // A check whose working directory could not be entered sends a row naming
    // the directory, and the run still fails.
    #[tokio::test]
    async fn a_check_in_an_unusable_directory_sends_its_row_and_fails() {
        let runner = FakeCommandRunner::new().erroring(
            "check-app",
            CommandError::WorkingDirectoryUnusable(
                selfie::commands::runner::UnusableDirectory::new(
                    "check-app".to_string(),
                    PathBuf::from("/gone"),
                    std::sync::Arc::new(std::io::Error::from(std::io::ErrorKind::NotFound)),
                ),
            ),
        );

        let (row, events) = checked(runner).await;

        match row {
            Some(CheckResult::CouldNotRun(CheckFailure::WorkingDirectoryUnusable(unusable))) => {
                assert_eq!(unusable.working_directory(), PathBuf::from("/gone"));
            }
            other => panic!("expected an unusable working directory, got {other:?}"),
        }
        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Failure(_))
            ),
            "{events:?}"
        );
    }

    // A listing whose check was canceled reports the item canceled, not as a check
    // command that failed.
    #[tokio::test]
    async fn a_canceled_check_is_listed_as_canceled() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("app.yml"),
            "name: app\nenvironments:\n  test:\n    install: \"install-app\"\n    check: \
             \"check-app\"\n",
        )
        .unwrap();
        let runner = canceled("check-app");
        let service = create_service_test_service_with_runner(&dir, runner);

        let events = collect_events(
            selfie::package::PackageService::list(&service, ListScope::CurrentEnvironment).await,
        )
        .await;

        let status = events
            .iter()
            .find_map(|event| match event {
                PackageEvent::PackageListItemCompleted { package_item, .. } => {
                    Some(package_item.status.clone())
                }
                _ => None,
            })
            .expect("the item must be listed");
        assert!(
            matches!(
                status,
                EnvironmentStatus::Unknown(UnknownStatus::CheckFailed(
                    CheckFailure::Canceled { .. }
                ))
            ),
            "{status:?}"
        );
    }

    // Runs `package status app` and returns each dependency's status.
    async fn dependency_statuses(
        dir: &TempDir,
        runner: FakeCommandRunner,
    ) -> Vec<selfie::package::event::DependencyStatus> {
        let service = create_service_test_service_with_runner(dir, runner);
        let events = collect_events(service.status("app").await).await;
        events
            .into_iter()
            .find_map(|event| match event {
                PackageEvent::EnvironmentStatusChecked {
                    environment_status, ..
                } => Some(environment_status.dependency_statuses),
                _ => None,
            })
            .expect("the package's status must be sent")
    }

    // Writes specs for `app` and for `dep`, its dependency, whose check is
    // `check-dep`.
    fn app_and_dep(dir: &TempDir) {
        std::fs::write(
            dir.path().join("app.yml"),
            "name: app\nenvironments:\n  test:\n    install: \"install-app\"\n    \
             dependencies: [dep]\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("dep.yml"),
            "name: dep\nenvironments:\n  test:\n    install: \"install-dep\"\n    check: \
             \"check-dep\"\n",
        )
        .unwrap();
    }

    // A dependency whose check times out is unknown because it timed out, and
    // carries the timeout itself.
    #[tokio::test]
    async fn a_dependency_check_that_times_out_is_unknown_as_a_timeout() {
        use selfie::package::event::{CheckFailure, EnvironmentStatus, UnknownStatus};

        let dir = TempDir::new().unwrap();
        app_and_dep(&dir);

        let statuses = dependency_statuses(&dir, timing_out("check-dep", TimeLimit::Total)).await;

        assert!(
            matches!(
                &statuses[..],
                [dep] if matches!(
                    &dep.status,
                    EnvironmentStatus::Unknown(UnknownStatus::CheckFailed(
                        CheckFailure::TimedOut(timed_out)
                    )) if *timed_out == TimedOut::new("check-dep", Duration::from_secs(2), TimeLimit::Total)
                )
            ),
            "{statuses:?}"
        );
    }

    // A dependency whose check was canceled is unknown because it was canceled,
    // not because its check command is broken.
    #[tokio::test]
    async fn a_canceled_dependency_check_is_unknown_as_canceled() {
        use selfie::package::event::{CheckFailure, EnvironmentStatus, UnknownStatus};

        let dir = TempDir::new().unwrap();
        app_and_dep(&dir);
        let runner = canceled("check-dep");

        let statuses = dependency_statuses(&dir, runner).await;

        assert!(
            matches!(
                &statuses[..],
                [dep] if matches!(
                    &dep.status,
                    EnvironmentStatus::Unknown(UnknownStatus::CheckFailed(
                        CheckFailure::Canceled { .. }
                    ))
                )
            ),
            "{statuses:?}"
        );
        assert_eq!(
            match &statuses[0].status {
                EnvironmentStatus::Unknown(unknown) => unknown.kind().unwrap_or_default(),
                other => panic!("{other:?}"),
            },
            "canceled"
        );
    }
}

// Each dependency selfie cannot look up is unknown for what its lookup was
// about: none answers to the name, two files claim it, or one answered and
// would not parse, which carries the parse failure and its location.
#[tokio::test]
async fn status_classifies_each_dependency_it_could_not_look_up() {
    use selfie::package::{
        event::{EnvironmentStatus, UnknownStatus},
        port::LookupFailure,
    };

    let temp_dir = TempDir::new().unwrap();
    let _ = create_service_test_package_file_with_deps(
        &temp_dir,
        "root",
        &["broken", "absent", "twice"],
    );
    std::fs::write(
        temp_dir.path().join("broken.yaml"),
        "name: broken\nenvironments: {oops\n",
    )
    .unwrap();
    for file in ["twice.yml", "twice.yaml"] {
        std::fs::write(
            temp_dir.path().join(file),
            "name: twice\nenvironments:\n  test:\n    install: \"true\"\n",
        )
        .unwrap();
    }
    let service = create_service_test_service(&temp_dir);

    let events = collect_events(service.status("root").await).await;

    let statuses = events
        .iter()
        .find_map(|event| match event {
            PackageEvent::EnvironmentStatusChecked {
                environment_status, ..
            } => Some(&environment_status.dependency_statuses),
            _ => None,
        })
        .expect("the root's status must be sent");
    let status_of = |name: &str| {
        &statuses
            .iter()
            .find(|dep| dep.name == name)
            .unwrap_or_else(|| panic!("no status for {name}: {statuses:?}"))
            .status
    };
    match status_of("broken") {
        EnvironmentStatus::Unknown(UnknownStatus::LookupFailed(LookupFailure::Unloadable(
            spec,
        ))) => {
            assert!(
                matches!(
                    spec.failure().kind(),
                    selfie::package::port::PackageParseKind::Yaml { cause: source }
                        if source.location().is_some()
                ),
                "{spec:?}"
            );
        }
        other => panic!("an unparsable dependency is unloadable, got {other:?}"),
    }
    assert!(
        matches!(
            status_of("absent"),
            EnvironmentStatus::Unknown(UnknownStatus::LookupFailed(LookupFailure::NotFound(_)))
        ),
        "{statuses:?}"
    );
    match status_of("twice") {
        EnvironmentStatus::Unknown(UnknownStatus::LookupFailed(LookupFailure::AmbiguousName(
            name,
        ))) => assert_eq!(name.conflicting_paths().len(), 2, "{name:?}"),
        other => panic!("a name two files claim is ambiguous, got {other:?}"),
    }
}

// `spec create` checks the new spec's path is free and then writes it. Whatever
// appears there in between is the user's, and the write leaves it.
mod a_spec_path_taken_during_create {
    use std::os::unix::fs::MetadataExt as _;
    use std::path::PathBuf;

    use selfie::package::PackageBuilder;
    use test_common::{
        FakeCommandRunner, Plant, PlantsBeforeWrite, config::service_test_config_with_dir,
        create_service_with_fs_and_runner,
    };

    use super::*;

    // What a create saw when `plant` appeared at the spec path just before the
    // write, after every check.
    struct Created {
        _dir: TempDir,
        path: PathBuf,
        fs: PlantsBeforeWrite,
        events: Vec<PackageEvent>,
    }

    async fn create_with(plant: Plant) -> Created {
        create_with_plant_named("myapp.yml", plant).await
    }

    // As `create_with`, with the plant at `file` in the spec's directory.
    async fn create_with_plant_named(file: &str, plant: Plant) -> Created {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("myapp.yml");
        let fs = PlantsBeforeWrite::new(&path, plant).landing_at(&dir.path().join(file));
        let service = create_service_with_fs_and_runner(
            service_test_config_with_dir(dir.path()),
            fs.clone(),
            FakeCommandRunner::new(),
        );
        let package = PackageBuilder::default()
            .name("myapp")
            .environment("test", |b| b.install("true"))
            .path(&path)
            .build();
        let events = collect_events(service.create(package).await.expect("the name is free")).await;
        assert!(
            fs.planted(),
            "control: the spec write was reached and the plant made"
        );
        Created {
            _dir: dir,
            path,
            fs,
            events,
        }
    }

    // The failure a race reports: something appeared, nothing was written over it,
    // and no claim about what it is. The occupant may be another create's spec for
    // the same name, so neither "the name is free" nor "remove it" may appear.
    fn assert_refused_as_appeared(created: &Created) {
        let expected = format!(
            "something appeared at {} while selfie was writing the spec there; nothing was \
             written over it. Run the command again to see what is there.",
            created.path.display()
        );
        match get_operation_result(&created.events) {
            Some(OperationResult::Failure(failure @ OperationFailure::Repository(_))) => {
                assert_eq!(failure.to_string(), expected);
            }
            other => panic!("an appeared spec must refuse the create, got {other:?}"),
        }
    }

    // A file is kept byte for byte.
    #[tokio::test]
    async fn a_file_is_kept_and_the_create_refused() {
        let created = create_with(Plant::File("name: someone-elses\n", 0o644)).await;

        assert_refused_as_appeared(&created);
        assert_eq!(
            std::fs::read_to_string(&created.path).unwrap(),
            "name: someone-elses\n"
        );
        assert_eq!(
            created.fs.planted_inode(),
            Some(std::fs::symlink_metadata(&created.path).unwrap().ino()),
            "the planted spec was replaced by a file with the same bytes"
        );
    }

    // A spec for the same name under the other extension leaves the created spec's
    // own path free, so both are on disk. The create fails, naming both and
    // saying which one it wrote.
    #[tokio::test]
    async fn a_sibling_claiming_the_name_fails_the_create_and_both_are_kept() {
        let created =
            create_with_plant_named("myapp.yaml", Plant::File("name: someone-elses\n", 0o644))
                .await;

        let Some(OperationResult::Failure(failure)) = get_operation_result(&created.events) else {
            panic!("a claimed name fails the create: {:?}", created.events);
        };
        assert_eq!(
            failure.to_string(),
            format!(
                "The spec was saved at {}, but another file claims its name: Multiple packages \
                 found with name `myapp` in path {}: myapp.yaml, myapp.yml. Names are compared \
                 ignoring case, and `.yml` and `.yaml` name the same package, so these files all \
                 claim one name. Rename or remove all but one.",
                created.path.display(),
                created.path.parent().unwrap().display()
            )
        );
        let sibling = created.path.with_extension("yaml");
        let OperationFailure::NameShared { shared, track } = failure else {
            panic!("got {failure:?}");
        };
        assert_eq!(
            shared.conflicting_paths,
            [sibling.clone(), created.path.clone()]
        );
        assert_eq!((&shared.written, track), (&created.path, &None));
        assert!(created.path.exists(), "the created spec is gone");
        assert_eq!(
            std::fs::read_to_string(&sibling).unwrap(),
            "name: someone-elses\n"
        );
    }

    // A directory is kept.
    #[tokio::test]
    async fn a_directory_is_kept_and_the_create_refused() {
        let created = create_with(Plant::Directory).await;

        assert_refused_as_appeared(&created);
        assert!(created.path.is_dir());
        assert_eq!(std::fs::read_dir(&created.path).unwrap().count(), 0);
    }

    // A dangling link is refused as a link, with nothing created where it points.
    #[tokio::test]
    async fn a_dangling_link_is_refused_and_not_followed() {
        let created = create_with(Plant::DanglingLink).await;
        let path = &created.path;

        match get_operation_result(&created.events) {
            Some(OperationResult::Failure(failure)) => {
                let said = failure.to_string();
                assert!(
                    said.contains(&format!("refusing to write {}", path.display()))
                        && said.contains("it is a symlink"),
                    "a dangling link must refuse as a link: {said}"
                );
            }
            other => panic!("a dangling link must refuse the create, got {other:?}"),
        }
        assert!(
            std::fs::symlink_metadata(path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            !path.with_extension("nowhere").exists(),
            "the link's destination was created"
        );
    }
}

// An update loads a spec, changes it and writes it back. An edit that lands on the
// spec in between is the user's, and the save refuses rather than writing over
// it. The MCP update tools reach the same code.
mod a_spec_changed_after_it_was_loaded {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use selfie::package::event::PackageUpdateFields;
    use test_common::{
        FakeCommandRunner, PlantsBeforeWrite, ReleaseFifo, Rewrite,
        config::service_test_config_with_dir, create_service_with_fs_and_runner, within_deadline,
    };

    use super::*;

    const LOADED: &str = "name: myapp\nenvironments:\n  test:\n    install: \"true\"\n";
    const EDITED: &str =
        "name: myapp\ndescription: edited by hand\nenvironments:\n  test:\n    install: \"true\"\n";

    // Returns the path at which `update_with` puts the spec in `dir`.
    fn spec_path(dir: &Path) -> PathBuf {
        dir.join("myapp.yml")
    }

    // Writes a spec holding `LOADED` at `spec_path(dir)`, then updates its
    // description through a file system that applies `rewrite` just before the
    // spec is written back.
    async fn update_with(dir: &Path, rewrite: Rewrite) -> (PlantsBeforeWrite, Vec<PackageEvent>) {
        let path = spec_path(dir);
        std::fs::write(&path, LOADED).unwrap();
        let fs = PlantsBeforeWrite::rewritten_before_write(&path, rewrite);
        let service = create_service_with_fs_and_runner(
            service_test_config_with_dir(dir),
            fs.clone(),
            FakeCommandRunner::new(),
        );
        let fields = PackageUpdateFields {
            description: Some("set by selfie".to_string()),
            ..PackageUpdateFields::default()
        };
        let events = collect_events(service.update("myapp", fields).await).await;
        assert!(
            fs.rewritten(),
            "control: the spec was changed after the load"
        );
        (fs, events)
    }

    fn assert_refused_as_changed(path: &Path, events: &[PackageEvent]) {
        let expected = format!(
            "{} changed after selfie read it, so nothing was written to it. Run the command \
             again, which reads the file as it is now.",
            path.display()
        );
        match get_operation_result(events) {
            Some(OperationResult::Failure(failure @ OperationFailure::Repository(_))) => {
                assert_eq!(failure.to_string(), expected);
            }
            other => panic!("a changed spec must refuse the update, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_update_does_not_overwrite_a_spec_edited_after_it_was_loaded() {
        let dir = TempDir::new().unwrap();
        let path = spec_path(dir.path());
        let (_, events) = update_with(dir.path(), Rewrite::File(EDITED)).await;

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            EDITED,
            "the edit made after the load was overwritten"
        );
        assert_refused_as_changed(&path, &events);
    }

    #[tokio::test]
    async fn an_update_does_not_recreate_a_spec_removed_after_it_was_loaded() {
        let dir = TempDir::new().unwrap();
        let path = spec_path(dir.path());
        let (_, events) = update_with(dir.path(), Rewrite::Removed).await;

        assert!(
            std::fs::symlink_metadata(&path).is_err(),
            "the spec removed after the load was written again"
        );
        assert_refused_as_changed(&path, &events);
    }

    // A fifo in the spec's place is a change, and the save refuses it as one
    // without opening it: a read of a fifo blocks until a writer arrives.
    #[test]
    fn an_update_refuses_a_fifo_at_the_spec_after_it_was_loaded() {
        use std::os::unix::fs::FileTypeExt as _;

        let dir = TempDir::new().unwrap();
        let path = spec_path(dir.path());
        let _release = ReleaseFifo(path.clone());
        let root = dir.path().to_path_buf();
        let (_, events) = within_deadline(Duration::from_secs(10), move || async move {
            update_with(&root, Rewrite::Fifo).await
        })
        .expect("the update must not block on the fifo");

        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_fifo(),
            "the fifo was replaced"
        );
        assert_refused_as_changed(&path, &events);
    }

    // Replaced by rename with the bytes that were loaded: a new inode and a later
    // modification time, and nothing a rewrite would discard. The save goes ahead.
    #[tokio::test]
    async fn an_update_saves_over_a_spec_rewritten_with_the_bytes_it_loaded() {
        let dir = TempDir::new().unwrap();
        let path = spec_path(dir.path());
        let (fs, events) = update_with(dir.path(), Rewrite::File(LOADED)).await;

        let ((inode_before, mtime_before), (inode_after, mtime_after)) = fs
            .stamps()
            .expect("control: the rewrite recorded its stamps");
        assert_ne!(inode_before, inode_after, "control: the inode moved");
        assert_ne!(
            mtime_before, mtime_after,
            "control: the modification time moved"
        );

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(_))
            ),
            "{events:?}"
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("set by selfie"),
            "the update was not saved"
        );
    }
}

// A remove loads a spec, lists what depends on it, and deletes the file. An edit
// that lands on the spec in between is the user's, and the removal refuses rather
// than deleting it. The MCP remove tool reaches the same code.
mod a_spec_changed_before_removal {
    use std::os::unix::fs::{FileTypeExt as _, symlink};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use test_common::{
        FakeCommandRunner, PlantsBeforeWrite, ReleaseFifo, Rewrite,
        config::service_test_config_with_dir, create_service_with_fs_and_runner, within_deadline,
    };

    use super::*;

    const LOADED: &str = "name: myapp\nenvironments:\n  test:\n    install: \"true\"\n";
    const EDITED: &str =
        "name: myapp\ndescription: edited by hand\nenvironments:\n  test:\n    install: \"true\"\n";

    // Returns the path at which `remove_with` puts the spec in `dir`.
    fn spec_path(dir: &Path) -> PathBuf {
        dir.join("myapp.yml")
    }

    // Writes a spec holding `LOADED` at `spec_path(dir)` and removes it through a
    // file system that applies `rewrite` just before the removal reaches it, after
    // the load, the dependents scan and the name's second lookup.
    async fn remove_with(dir: &Path, rewrite: Rewrite) -> (PlantsBeforeWrite, Vec<PackageEvent>) {
        let path = spec_path(dir);
        std::fs::write(&path, LOADED).unwrap();
        let fs = PlantsBeforeWrite::rewritten_before_remove(&path, rewrite);
        let service = create_service_with_fs_and_runner(
            service_test_config_with_dir(dir),
            fs.clone(),
            FakeCommandRunner::new(),
        );
        let events = collect_events(service.remove("myapp").await).await;
        assert!(
            fs.rewritten(),
            "control: the spec was changed just before the removal"
        );
        (fs, events)
    }

    fn assert_refused_as_changed(path: &Path, events: &[PackageEvent]) {
        let expected = format!(
            "{} changed after selfie read it, so it was not removed. Run the command again, \
             which reads the file as it is now.",
            path.display()
        );
        match get_operation_result(events) {
            Some(OperationResult::Failure(failure @ OperationFailure::Repository(_))) => {
                assert_eq!(failure.to_string(), expected);
            }
            other => panic!("a changed spec must refuse the removal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_remove_does_not_delete_a_spec_edited_after_it_was_loaded() {
        let dir = TempDir::new().unwrap();
        let path = spec_path(dir.path());
        let (_, events) = remove_with(dir.path(), Rewrite::File(EDITED)).await;

        assert_eq!(
            std::fs::read_to_string(&path).ok().as_deref(),
            Some(EDITED),
            "the edit made after the load was removed"
        );
        assert_refused_as_changed(&path, &events);
    }

    // The file the user asked to remove is gone, but the package may not be: a
    // checkout can have renamed it. So this is a change, and a rerun says what is
    // there now.
    #[tokio::test]
    async fn a_remove_of_a_spec_already_gone_is_refused_as_changed() {
        let dir = TempDir::new().unwrap();
        let path = spec_path(dir.path());
        let (_, events) = remove_with(dir.path(), Rewrite::Removed).await;

        assert!(std::fs::symlink_metadata(&path).is_err());
        assert_refused_as_changed(&path, &events);
    }

    // A fifo in the spec's place is a change, refused without opening it: a read
    // of a fifo blocks until a writer arrives.
    #[test]
    fn a_remove_refuses_a_fifo_at_the_spec() {
        let dir = TempDir::new().unwrap();
        let path = spec_path(dir.path());
        let _release = ReleaseFifo(path.clone());
        let root = dir.path().to_path_buf();
        let (_, events) = within_deadline(Duration::from_secs(10), move || async move {
            remove_with(&root, Rewrite::Fifo).await
        })
        .expect("the removal must not block on the fifo");

        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_fifo(),
            "the fifo was removed"
        );
        assert_refused_as_changed(&path, &events);
    }

    // Replaced by rename with the bytes that were loaded: a new inode and a later
    // modification time, and nothing a removal would lose. The removal goes ahead.
    #[tokio::test]
    async fn a_remove_deletes_a_spec_rewritten_with_the_bytes_it_loaded() {
        let dir = TempDir::new().unwrap();
        let path = spec_path(dir.path());
        let (fs, events) = remove_with(dir.path(), Rewrite::File(LOADED)).await;

        let ((inode_before, mtime_before), (inode_after, mtime_after)) = fs
            .stamps()
            .expect("control: the rewrite recorded its stamps");
        assert_ne!(inode_before, inode_after, "control: the inode moved");
        assert_ne!(
            mtime_before, mtime_after,
            "control: the modification time moved"
        );
        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(_))
            ),
            "{events:?}"
        );
        assert!(!path.exists(), "the unchanged spec was not removed");
    }

    // Cleanup advice is about a spec that is gone. A refused removal sends none:
    // following it would delete dotfiles the spec, kept, still deploys.
    #[tokio::test]
    async fn a_refused_removal_sends_no_cleanup_advice() {
        const WITH_DOTFILES: &str = "name: myapp\ndotfiles:\n- source: myapp/rc\n  \
                                     target: ~/.myapprc\nenvironments:\n  test:\n    \
                                     install: \"true\"\n";
        let advice = |events: &[PackageEvent]| {
            events
                .iter()
                .filter(|event| {
                    matches!(
                        event,
                        PackageEvent::DotfileCleanupInfo { .. }
                            | PackageEvent::RemovalDependencyInfo { .. }
                    )
                })
                .count()
        };
        let run = |rewrite: Option<Rewrite>| async move {
            let dir = TempDir::new().unwrap();
            let path = spec_path(dir.path());
            std::fs::write(&path, WITH_DOTFILES).unwrap();
            std::fs::write(
                dir.path().join("user.yml"),
                "name: user\nenvironments:\n  test:\n    install: \"true\"\n    \
                 dependencies: [myapp]\n",
            )
            .unwrap();
            let fs = match rewrite {
                Some(rewrite) => PlantsBeforeWrite::rewritten_before_remove(&path, rewrite),
                // A double aimed at a path nothing removes, so nothing changes.
                None => PlantsBeforeWrite::rewritten_before_remove(
                    &path.with_extension("x"),
                    Rewrite::Removed,
                ),
            };
            let service = create_service_with_fs_and_runner(
                service_test_config_with_dir(dir.path()),
                fs,
                FakeCommandRunner::new(),
            );
            collect_events(service.remove("myapp").await).await
        };

        let removed = run(None).await;
        assert!(
            matches!(
                get_operation_result(&removed),
                Some(OperationResult::Success(_))
            ),
            "{removed:?}"
        );
        assert_eq!(
            advice(&removed),
            2,
            "control: a removal sends both: {removed:?}"
        );

        let refused = run(Some(Rewrite::File(EDITED))).await;
        assert!(
            matches!(
                get_operation_result(&refused),
                Some(OperationResult::Failure(_))
            ),
            "{refused:?}"
        );
        assert_eq!(
            advice(&refused),
            0,
            "a refused removal sent advice: {refused:?}"
        );
    }

    // Another file answering to the name when the removal comes means removing the
    // loaded one would not remove the package. The refusal names that file, and
    // neither file is touched.
    #[tokio::test]
    async fn a_remove_refuses_when_another_file_now_answers_to_the_name() {
        let dir = TempDir::new().unwrap();
        let path = spec_path(dir.path());
        std::fs::write(&path, LOADED).unwrap();
        let service = create_service_with_fs_and_runner(
            service_test_config_with_dir(dir.path()),
            selfie::fs::RealFileSystem,
            FakeCommandRunner::new(),
        );
        let plan = service.prepare_removal("myapp").await.unwrap();
        std::fs::remove_file(&path).unwrap();
        let answering = path.with_extension("yaml");
        std::fs::write(&answering, LOADED).unwrap();

        let events = collect_events(service.remove_shown(plan).await).await;

        match get_operation_result(&events) {
            Some(OperationResult::Failure(failure)) => {
                let message = failure.to_string();
                assert!(
                    message.starts_with(&format!("{} now answers", answering.display())),
                    "{message}"
                );
            }
            other => panic!("another file answering must refuse the removal, got {other:?}"),
        }
        assert!(answering.exists(), "the file now answering was removed");
    }

    // On a volume that ignores case, a spec renamed only in case is the same file
    // under another spelling, and is removed as itself.
    #[tokio::test]
    async fn a_spec_renamed_only_in_case_is_still_removed() {
        let dir = TempDir::new().unwrap();
        let path = spec_path(dir.path());
        std::fs::write(&path, LOADED).unwrap();
        let renamed = dir.path().join("MyApp.yml");
        if !renamed.exists() {
            // A case-sensitive volume: the two spellings are two files.
            return;
        }
        let service = create_service_with_fs_and_runner(
            service_test_config_with_dir(dir.path()),
            selfie::fs::RealFileSystem,
            FakeCommandRunner::new(),
        );
        let plan = service.prepare_removal("myapp").await.unwrap();
        std::fs::rename(&path, &renamed).unwrap();

        let events = collect_events(service.remove_shown(plan).await).await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(_))
            ),
            "{events:?}"
        );
        assert!(
            std::fs::read_dir(dir.path()).unwrap().next().is_none(),
            "the renamed spec was not removed"
        );
    }

    // A spec that is a symlink is read through the link, so the link is compared
    // by what it points at, and only the link is removed.
    #[tokio::test]
    async fn removing_a_symlinked_spec_removes_the_link_only() {
        let dir = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let destination = elsewhere.path().join("myapp.yml");
        std::fs::write(&destination, LOADED).unwrap();
        let link = spec_path(dir.path());
        symlink(&destination, &link).unwrap();
        let service = create_service_with_fs_and_runner(
            service_test_config_with_dir(dir.path()),
            selfie::fs::RealFileSystem,
            FakeCommandRunner::new(),
        );

        let events = collect_events(service.remove("myapp").await).await;

        assert!(
            matches!(
                get_operation_result(&events),
                Some(OperationResult::Success(_))
            ),
            "{events:?}"
        );
        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "the link remains"
        );
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            LOADED,
            "the link's destination was touched"
        );
    }
}
