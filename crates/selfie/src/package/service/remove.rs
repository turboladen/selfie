//!
//! Helps break down the pieces of running the `package remove` command.
//!

use crate::{
    config::SelfieConfig,
    package::{
        GetPackage, Package,
        event::{EventSender, OperationFailure, OperationResult, OperationSuccess},
        port::{PackageParseError, PackageRepoError, PackageRepository},
        service::ProgressTracker,
    },
    parts::{Composed, Message, Parts},
};

/// What a removal of one spec found before anything is removed: the spec as it
/// was loaded, and what was found to depend on it.
///
/// Outside selfie, only [`SpecService::prepare_removal`](super::SpecService::prepare_removal)
/// builds one, for a caller that shows it to the user and then hands it to
/// [`SpecService::remove_shown`](super::SpecService::remove_shown).
#[derive(Debug)]
pub struct RemovalPlan {
    package_name: String,
    shown: GetPackage,
    dependents: Vec<Package>,
    unreadable: Vec<PackageParseError>,
    scan_failure: Option<PackageRepoError>,
}

impl RemovalPlan {
    /// The package's name, as the removal was asked for it.
    #[must_use]
    pub fn package_name(&self) -> &str {
        &self.package_name
    }

    /// The spec as it was loaded.
    #[must_use]
    pub fn shown(&self) -> &GetPackage {
        &self.shown
    }

    /// The packages found to depend on the spec.
    #[must_use]
    pub fn dependents(&self) -> &[Package] {
        &self.dependents
    }

    /// The specs that could not be read while looking for dependents. Any of them
    /// may depend on the spec, so a non-empty list means the scan is incomplete.
    #[must_use]
    pub fn unreadable(&self) -> &[PackageParseError] {
        &self.unreadable
    }

    /// Why the scan for dependents could not run at all, when it could not. Then
    /// nothing is known about dependents.
    #[must_use]
    pub fn scan_failure(&self) -> Option<&PackageRepoError> {
        self.scan_failure.as_ref()
    }
}

/// Scan for what depends on `shown`, loaded under `package_name`.
pub(super) fn plan_removal<PR>(package_name: &str, shown: GetPackage, repo: &PR) -> RemovalPlan
where
    PR: PackageRepository,
{
    let (dependents, unreadable, scan_failure) = match repo.find_dependent_packages(package_name) {
        Ok((dependents, unreadable)) => (dependents, unreadable, None),
        Err(err) => (Vec::new(), Vec::new(), Some(err)),
    };
    RemovalPlan {
        package_name: package_name.to_string(),
        shown,
        dependents,
        unreadable,
        scan_failure,
    }
}

/// Scan for dependents again, for a removal shown to the user before it runs:
/// the failure refusing it when a package depends on the spec that `plan` did
/// not list, or when the scan cannot run.
pub(super) fn dependents_since<PR>(plan: &RemovalPlan, repo: &PR) -> Option<OperationFailure>
where
    PR: PackageRepository,
{
    // Only new dependents refuse. A spec that became unreadable since the plan
    // could hide one too, but the plan already showed whether the first scan
    // was complete, and that is what the user confirmed against.
    let dependents = match repo.find_dependent_packages(&plan.package_name) {
        Ok((dependents, _)) => dependents,
        Err(err) => return Some(err.into()),
    };
    // Compared by file, not by `name:` field: two files may declare one name, and
    // a listed dependent may change its `name:` while the prompt waits.
    let added: Vec<String> = dependents
        .iter()
        .filter(|found| {
            !plan
                .dependents
                .iter()
                .any(|shown| shown.path() == found.path())
        })
        .map(|found| found.name().to_string())
        .collect();
    (!added.is_empty()).then(|| OperationFailure::DependentsAppeared {
        package_name: plan.package_name.clone(),
        added,
    })
}

/// Remove the package `package_name` names, for a caller that shows nothing
/// first: load and scan, report what the scan could not read, then remove.
pub(super) async fn handle_remove<PR>(
    package_name: &str,
    repo: &PR,
    config: &SelfieConfig,
    sender: &EventSender,
    progress: &mut ProgressTracker,
) -> OperationResult
where
    PR: PackageRepository,
{
    progress.next(sender, "Loading package").await;
    let shown = match repo.get_package(package_name) {
        Ok(shown) => shown,
        Err(err) => {
            return OperationResult::Failure(
                crate::package::port::with_name_hint(repo, err).into(),
            );
        }
    };
    progress
        .next(sender, "Checking for dependent packages")
        .await;
    let plan = plan_removal(package_name, shown, repo);
    if let Some(err) = &plan.scan_failure {
        sender
            .send_composed_warning(Message::from(
                Parts::new()
                    .text("Failed to check for dependent packages: ")
                    .append(err.parts()),
            ))
            .await;
    }
    // A spec selfie could not read may name this package, so an empty dependent
    // list under one of these is silence rather than a clearance. The caller is
    // told, and decides.
    //
    // `SpecSkipped` rather than a rendered warning: a terminal wants one line
    // and a structured consumer wants the kind and the location as fields, and
    // a sentence composed here gives the second one nothing to branch on.
    for invalid in &plan.unreadable {
        sender
            .send_spec_skipped(crate::validation::ValidationLevel::Error, invalid.clone())
            .await;
    }
    remove_planned(plan, repo, config, sender, progress).await
}

/// Remove the spec `plan` describes, if the file still holds what was loaded and
/// no second file answers to its name, then report what the removal leaves
/// behind.
pub(super) async fn remove_planned<PR>(
    plan: RemovalPlan,
    repo: &PR,
    config: &SelfieConfig,
    sender: &EventSender,
    progress: &mut ProgressTracker,
) -> OperationResult
where
    PR: PackageRepository,
{
    progress.next(sender, "Removing package file").await;
    let RemovalPlan {
        package_name,
        shown,
        dependents,
        ..
    } = plan;
    // Everything below uses one path: the one the package was loaded from, which
    // is the file the repository removes.
    let file_path = shown.package().path().clone();

    if let Err(err) = repo.remove_package(shown.package()) {
        return OperationResult::Failure(err.into());
    }

    // These are sent only now, about a spec that is gone: before the removal they would tell
    // the user to delete dotfiles a spec that was kept still deploys.
    let dependent_names: Vec<String> = dependents.iter().map(|p| p.name().to_string()).collect();
    if !dependent_names.is_empty() {
        sender
            .send_removal_dependency_info(package_name.clone(), dependent_names.clone())
            .await;
    }

    // The list covers shared and environment-specific entries, deduped by target, since an
    // environment override shares a target with the shared entry it replaces.
    let dotfiles = shown.package().dotfiles_with_scope();
    if !dotfiles.is_empty() {
        // Definition order is kept (shared first, then environments). Targets are
        // compared by spelling, not by expanded target: this lists what the spec
        // names in every environment, so `~/.x` and its absolute form both show.
        let mut seen = std::collections::HashSet::new();
        let dotfile_targets: Vec<String> = dotfiles
            .iter()
            .map(|(_, c)| c.target().as_written().to_string())
            .filter(|t| seen.insert(t.clone()))
            .collect();
        sender
            .send_dotfile_cleanup_info(package_name.clone(), dotfile_targets)
            .await;
    }

    sender
        .send_debug(format!(
            "Package '{}' removed from {}",
            package_name,
            file_path.display()
        ))
        .await;

    OperationResult::Success(OperationSuccess::package_removed(
        package_name,
        file_path,
        config.environment().to_string(),
        dependent_names,
        (progress.current_step(), progress.total_steps()).into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::SelfieConfigBuilder,
        package::{
            DotfileEntry, GetPackage, PackageBuilder,
            event::{OperationContext, OperationResult},
            port::MockPackageRepository,
            service::ProgressTracker,
        },
    };
    use std::path::PathBuf;
    use tokio::sync::mpsc;

    fn test_config() -> crate::config::SelfieConfig {
        SelfieConfigBuilder::default()
            .environment("test-env")
            .package_directory("/test/packages")
            .build()
    }

    fn test_sender() -> (
        EventSender,
        mpsc::Receiver<crate::package::event::PackageEvent>,
    ) {
        let (tx, rx) = mpsc::channel(32);
        let sender = EventSender::new_with_context(
            tx,
            crate::package::event::metadata::OperationType::PackageRemove,
            "test-pkg".to_string(),
            "test-env".to_string(),
            OperationContext::default(),
        );
        (sender, rx)
    }

    #[tokio::test]
    async fn test_remove_success() {
        let mut mock_repo = MockPackageRepository::new();
        let config = test_config();
        let (sender, _rx) = test_sender();
        let mut progress = ProgressTracker::new(3);

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test-env", |b| b.install("brew install test"))
            .path("/test/packages/test-pkg.yml")
            .build();

        let get_package =
            GetPackage::from_existing(package, PathBuf::from("/test/packages/test-pkg.yml"));

        mock_repo
            .expect_get_package()
            .return_once(move |_| Ok(get_package));

        mock_repo
            .expect_find_dependent_packages()
            .return_once(|_| Ok((vec![], Vec::new())));

        mock_repo.expect_remove_package().return_once(|_| Ok(()));

        let result = handle_remove("test-pkg", &mock_repo, &config, &sender, &mut progress).await;

        assert!(matches!(result, OperationResult::Success(_)));
    }

    // The library's own report of what it could not read. The CLI cannot cover
    // this: it names those files before the prompt and suppresses the service's
    // repeat, so deleting the emission below left every CLI assertion passing.
    //
    // A typed event rather than a rendered warning, because the consumer that
    // needs this most is the one with no terminal to read prose on.
    #[tokio::test]
    async fn an_unreadable_spec_is_reported_and_the_removal_still_completes() {
        let mut mock_repo = MockPackageRepository::new();
        let config = test_config();
        let (sender, mut rx) = test_sender();
        let mut progress = ProgressTracker::new(3);

        let package = PackageBuilder::default()
            .name("target-pkg")
            .environment("test-env", |b| b.install("brew install target"))
            .path("/test/packages/target-pkg.yml")
            .build();
        let get_package =
            GetPackage::from_existing(package, PathBuf::from("/test/packages/target-pkg.yml"));

        mock_repo
            .expect_get_package()
            .return_once(move |_| Ok(get_package));

        mock_repo.expect_find_dependent_packages().return_once(|_| {
            Ok((
                vec![],
                vec![crate::package::port::PackageParseError::new(
                    "/test/packages/ghost.yml",
                    crate::package::port::PackageParseKind::IrregularFile {
                        kind: crate::fs::IrregularKind::Fifo,
                    },
                )],
            ))
        });

        mock_repo.expect_remove_package().return_once(|_| Ok(()));

        let result = handle_remove("target-pkg", &mock_repo, &config, &sender, &mut progress).await;

        // Soft, not fatal: an unreadable spec is a gap in what selfie can say
        // about the removal, not a reason to refuse the removal itself.
        assert!(matches!(result, OperationResult::Success(_)));

        drop(sender);
        let mut skipped = Vec::new();
        while let Some(event) = rx.recv().await {
            if let crate::package::event::PackageEvent::SpecSkipped { level, error, .. } = event {
                assert_eq!(level, crate::validation::ValidationLevel::Error);
                skipped.push(error);
            }
        }

        assert_eq!(skipped.len(), 1, "the unreadable spec must be reported");
        assert!(
            skipped[0].package_path().ends_with("ghost.yml"),
            "got: {}",
            skipped[0].package_path().display()
        );
    }

    #[tokio::test]
    async fn test_remove_with_dependents() {
        let mut mock_repo = MockPackageRepository::new();
        let config = test_config();
        let (sender, mut rx) = test_sender();
        let mut progress = ProgressTracker::new(3);

        let package = PackageBuilder::default()
            .name("target-pkg")
            .environment("test-env", |b| b.install("brew install target"))
            .path("/test/packages/target-pkg.yml")
            .build();

        let get_package =
            GetPackage::from_existing(package, PathBuf::from("/test/packages/target-pkg.yml"));

        let dependent = PackageBuilder::default()
            .name("dependent-pkg")
            .environment("test-env", |b| {
                b.install("brew install dependent")
                    .dependencies(vec!["target-pkg"])
            })
            .path("/test/packages/dependent-pkg.yml")
            .build();

        mock_repo
            .expect_get_package()
            .return_once(move |_| Ok(get_package));

        mock_repo
            .expect_find_dependent_packages()
            .return_once(move |_| Ok((vec![dependent], Vec::new())));

        mock_repo.expect_remove_package().return_once(|_| Ok(()));

        let result = handle_remove("target-pkg", &mock_repo, &config, &sender, &mut progress).await;

        // Should still succeed
        assert!(matches!(result, OperationResult::Success(_)));

        // Check that RemovalDependencyInfo was sent
        let mut found_dep_info = false;
        // Drain events from the channel
        while let Ok(event) = rx.try_recv() {
            if let crate::package::event::PackageEvent::RemovalDependencyInfo {
                dependent_packages,
                ..
            } = event
            {
                assert_eq!(dependent_packages, vec!["dependent-pkg".to_string()]);
                found_dep_info = true;
            }
        }
        assert!(found_dep_info, "Expected RemovalDependencyInfo event");
    }

    #[tokio::test]
    async fn test_remove_not_found() {
        let mut mock_repo = MockPackageRepository::new();
        // The not-found failure asks the listing for a `name:` hint.
        mock_repo
            .expect_list_packages()
            .returning(|| Ok(crate::package::port::ListPackagesOutput(Vec::new())));
        let config = test_config();
        let (sender, _rx) = test_sender();
        let mut progress = ProgressTracker::new(3);

        mock_repo.expect_get_package().return_once(|_| {
            Err(crate::package::port::PackageRepoError::from(
                crate::package::port::PackageError::PackageNotFound {
                    name: "nonexistent".to_string(),
                    packages_path: PathBuf::from("/test/packages"),
                    files_examined: 0,
                    search_patterns: vec!["nonexistent.yml".to_string()],
                    declared_by: Vec::new(),
                },
            ))
        });

        let result =
            handle_remove("nonexistent", &mock_repo, &config, &sender, &mut progress).await;

        assert!(matches!(result, OperationResult::Failure(_)));
    }

    #[tokio::test]
    async fn test_remove_with_configs_emits_cleanup_info() {
        let mut mock_repo = MockPackageRepository::new();
        let config = test_config();
        let (sender, mut rx) = test_sender();
        let mut progress = ProgressTracker::new(3);

        let package = PackageBuilder::default()
            .name("cfg-pkg")
            .environment("test-env", |b| b.install("brew install cfg-pkg"))
            .dotfiles(vec![
                DotfileEntry::new("vimrc", "~/.vimrc"),
                DotfileEntry::new("gitconfig", "~/.gitconfig"),
            ])
            .path("/test/packages/cfg-pkg.yml")
            .build();

        let get_package =
            GetPackage::from_existing(package, PathBuf::from("/test/packages/cfg-pkg.yml"));

        mock_repo
            .expect_get_package()
            .return_once(move |_| Ok(get_package));

        mock_repo
            .expect_find_dependent_packages()
            .return_once(|_| Ok((vec![], Vec::new())));

        mock_repo.expect_remove_package().return_once(|_| Ok(()));

        let result = handle_remove("cfg-pkg", &mock_repo, &config, &sender, &mut progress).await;

        assert!(matches!(result, OperationResult::Success(_)));

        // Check that DotfileCleanupInfo was emitted
        let mut found_cleanup_info = false;
        while let Ok(event) = rx.try_recv() {
            if let crate::package::event::PackageEvent::DotfileCleanupInfo {
                package_name,
                dotfile_targets,
                ..
            } = event
            {
                assert_eq!(package_name, "cfg-pkg");
                assert_eq!(dotfile_targets, vec!["~/.vimrc", "~/.gitconfig"]);
                found_cleanup_info = true;
            }
        }
        assert!(found_cleanup_info, "Expected DotfileCleanupInfo event");
    }

    #[tokio::test]
    async fn test_remove_cleanup_includes_environment_dotfiles_deduped() {
        let mut mock_repo = MockPackageRepository::new();
        let config = test_config();
        let (sender, mut rx) = test_sender();
        let mut progress = ProgressTracker::new(3);

        let package = PackageBuilder::default()
            .name("cfg-pkg")
            .dotfiles(vec![DotfileEntry::new(
                "bat/config",
                "~/.config/bat/config",
            )])
            .environment("work", |b| {
                b.install("brew install cfg-pkg").dotfiles(vec![
                    // overrides the shared target -> deduped in cleanup
                    DotfileEntry::new("bat/work.config", "~/.config/bat/config"),
                    // environment-only target -> must appear in cleanup
                    DotfileEntry::new("zscaler/w.conf", "~/.config/zscaler/config"),
                ])
            })
            .path("/test/packages/cfg-pkg.yml")
            .build();

        let get_package =
            GetPackage::from_existing(package, PathBuf::from("/test/packages/cfg-pkg.yml"));

        mock_repo
            .expect_get_package()
            .return_once(move |_| Ok(get_package));
        mock_repo
            .expect_find_dependent_packages()
            .return_once(|_| Ok((vec![], Vec::new())));
        mock_repo.expect_remove_package().return_once(|_| Ok(()));

        let _ = handle_remove("cfg-pkg", &mock_repo, &config, &sender, &mut progress).await;

        let mut found = false;
        while let Ok(event) = rx.try_recv() {
            if let crate::package::event::PackageEvent::DotfileCleanupInfo {
                dotfile_targets, ..
            } = event
            {
                assert_eq!(
                    dotfile_targets,
                    vec!["~/.config/bat/config", "~/.config/zscaler/config"],
                    "cleanup includes the environment-only target and dedupes the override"
                );
                found = true;
            }
        }
        assert!(found, "Expected DotfileCleanupInfo event");
    }

    // The warning for a dependency scan that failed, whole, so a change to how it
    // is built cannot change its words.
    #[tokio::test]
    async fn a_failed_dependency_scan_is_worded_whole() {
        let mut mock_repo = MockPackageRepository::new();
        let (sender, mut rx) = test_sender();
        let package = PackageBuilder::default()
            .name("target-pkg")
            .environment("test-env", |b| b.install("brew install target"))
            .path("/test/packages/target-pkg.yml")
            .build();
        let get_package =
            GetPackage::from_existing(package, PathBuf::from("/test/packages/target-pkg.yml"));
        mock_repo
            .expect_get_package()
            .return_once(move |_| Ok(get_package));
        let scan_failure = || {
            crate::package::port::PackageRepoError::PackageListError(
                crate::package::port::PackageListError::new(
                    PathBuf::from("/p\u{200B}k"),
                    crate::fs::DirectoryState::Absent(crate::fs::AbsentReason::Occupied {
                        kind: "regular file",
                    }),
                ),
            )
        };
        mock_repo
            .expect_find_dependent_packages()
            .return_once(move |_| Err(scan_failure()));
        mock_repo.expect_remove_package().returning(|_| Ok(()));

        handle_remove(
            "target-pkg",
            &mock_repo,
            &test_config(),
            &sender,
            &mut ProgressTracker::new(3),
        )
        .await;

        drop(sender);
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        let warnings: Vec<String> = events
            .iter()
            .filter_map(crate::package::event::warning_text)
            .collect();
        assert_eq!(
            warnings,
            [format!(
                "Failed to check for dependent packages: {}",
                scan_failure()
            )]
        );
        // The directory is a part, so the CLI escapes it.
        let values: Vec<Vec<String>> = events
            .iter()
            .filter_map(crate::package::event::warning_values)
            .collect();
        assert_eq!(values, [["/p\u{200B}k"]]);
    }
}
