//!
//! Helps break down the pieces of running the `package list` command.
//!

use std::collections::HashMap;
use std::sync::Arc;

use futures::FutureExt as _;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::{
    commands::runner::CommandRunner,
    config::SelfieConfig,
    package::{
        event::{
            CheckFailure, CheckFault, EnvironmentStatus, EventSender, Gap, ListCounts, ListScope,
            OperationFailure, OperationResult, OperationSuccess, PackageListData, PackageListItem,
            RefusedSpec, StepEnding, UnknownStatus,
        },
        installer::{InstalledBy, Located},
        port::{PackageParseError, PackageRepository},
        service::ProgressTracker,
    },
    parts::{Composed as _, Message, Parts},
};

/// Why a check's task gave no result.
// A `JoinError`'s `Display` renders the panic payload, which may quote the
// package or its command. Only `is_cancelled` is read.
fn fault_of(join_error: &tokio::task::JoinError) -> CheckFault {
    if join_error.is_cancelled() {
        CheckFault::TaskCanceled
    } else {
        CheckFault::TaskPanicked
    }
}

/// A package's identity, kept beside its check task's handle so a task that
/// panics is still listed under its own name.
struct PackageMetadata {
    spec_name: String,
    name: String,
    environments: Vec<String>,
    check_command: Option<String>,
}

/// Every spec a command over all packages reads, with the status of each
/// package.
pub(super) struct Scan {
    /// Each package selfie can read, in alphabetical order.
    pub packages: Vec<ScannedPackage>,
    /// Spec files that did not parse.
    pub invalid: Vec<PackageParseError>,
    /// Specs selfie refuses whole.
    pub refused: Vec<RefusedSpec>,
    /// How many readable packages declare each environment.
    pub environment_stats: HashMap<String, usize>,
    /// Why no package's programs could be looked for, when that is so.
    pub lookup_failure: Option<CheckFailure>,
}

/// A package a [`Scan`] read, and what its check said.
pub(super) struct ScannedPackage {
    /// The name its spec file is looked up by, which its `name:` field may
    /// not match.
    pub spec_name: String,
    pub item: PackageListItem,
}

/// Read every spec and run the check of each package in the current
/// environment, up to `max_concurrency` at a time.
///
/// With `reported`, the names to be checked and each package that scope shows
/// are sent as events, and [`ListScope::AllEnvironments`] reads every
/// environment's packages. With `None`, no package is sent.
///
/// # Errors
///
/// The failure of reading the package directory.
pub(super) async fn scan_packages<PR, CR>(
    repo: &PR,
    config: &SelfieConfig,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    reported: Option<ListScope>,
    token: &CancellationToken,
) -> Result<Scan, Box<OperationFailure>>
where
    PR: PackageRepository,
    CR: CommandRunner + Clone + 'static,
{
    let show_all = reported == Some(ListScope::AllEnvironments);
    // An install run reports no package, so it has no use for an installer.
    let locates = reported.is_some();

    // Step 1: Load, process, sort, filter packages and emit ready event
    progress.next(sender, "Loading packages").await;

    let list_output = match repo.list_packages() {
        Ok(output) => {
            sender.send_debug("Successfully loaded package list").await;
            output
        }
        Err(err) => {
            return Err(Box::new(err.into()));
        }
    };

    // A name several files claim is no package: each loaded file of it is a
    // refused row, and one that did not parse keeps its own failure row.
    let names = list_output.names();
    let valid_packages = names.usable;
    // The failures themselves, not a path and a rendered sentence beside them:
    // both of those are derived from this value, so carrying them separately keeps
    // a duplicate nothing enforces.
    let invalid: Vec<PackageParseError> = list_output.invalid_packages().cloned().collect();

    // Sort packages alphabetically by name before processing
    let mut sorted_packages: Vec<_> = valid_packages.into_iter().collect();
    sorted_packages.sort_by(|a, b| a.name().cmp(b.name()));

    // Refused specs are separated before anything reads the environment mapping.
    // A key shadowing `environments:` makes the filter below miss, and the spec
    // would vanish from the listing with nothing said. The rule follows the
    // environments the listing shows: deploy's question in this one, and any
    // environment's with `--all-environments`.
    let shown = if show_all {
        crate::package::refusal::Shown::Every
    } else {
        crate::package::refusal::Shown::Current(config.environment())
    };
    let (sorted_packages, refused) =
        crate::package::refusal::separate_refused(sorted_packages, shown);
    let refused: Vec<RefusedSpec> = names
        .rows
        .into_iter()
        .chain(refused.into_iter().map(|(_, spec)| spec))
        .collect();

    // Calculate environment statistics from all valid packages (before filtering)
    let mut environment_stats: HashMap<String, usize> = HashMap::new();
    for package in &sorted_packages {
        for env_name in package.environments().keys() {
            *environment_stats.entry(env_name.clone()).or_insert(0) += 1;
        }
    }

    // Filter packages based on show_all flag
    let packages_to_process: Vec<_> = sorted_packages
        .into_iter()
        .filter(|package| show_all || package.environments().contains_key(config.environment()))
        .collect();

    // Name every package to be checked before any check begins.
    if reported.is_some() {
        let ready_names: Vec<String> = packages_to_process
            .iter()
            .map(|package| package.name().to_string())
            .collect();
        sender.send_package_list_ready(ready_names).await;
    }

    // The programs to look for, in one lookup that answers for every package.
    let programs: Vec<String> = packages_to_process
        .iter()
        .filter(|package| locates && package.environments().contains_key(config.environment()))
        .flat_map(|package| package.programs())
        .collect();

    // Step 2: Check package status in parallel. Waiting when some package's
    // check command will run.
    let with_checks = packages_to_process
        .iter()
        .filter(|package| {
            package
                .environments()
                .get(config.environment())
                .is_some_and(|env| env.check().is_some())
        })
        .count();
    let step = if with_checks > 0 {
        let step = progress
            .next_waiting(
                sender,
                Parts::new()
                    .text("Checking ")
                    .word(with_checks)
                    .text(" ")
                    .text(crate::pluralize(with_checks, "package", "packages")),
            )
            .await;
        Some(step)
    } else if !programs.is_empty() {
        // Reading the login shell's `PATH` runs a command even with no check to
        // run.
        let label = "Looking for installed programs";
        Some(progress.next_waiting(sender, label).await)
    } else {
        progress.next(sender, "Checking package status").await;
        None
    };

    // Shared, so that the first package whose check has answered starts the
    // lookup, and every other one takes its result.
    let located = {
        let command_runner = command_runner.clone();
        let token = token.clone();
        async move { Located::find(&command_runner, &programs, &token).await }
            .boxed()
            .shared()
    };

    // Limit concurrent subprocess spawns to avoid exhausting file descriptors.
    let semaphore = Arc::new(Semaphore::new(config.max_concurrency().get()));
    let package_dir: Arc<std::path::Path> = Arc::from(config.package_directory().as_path());

    // Create parallel tasks for status checking with order preservation. Each
    // handle travels with its package's identity, so a task that panics is
    // still listed under its own name.
    let check_futures: Vec<_> = packages_to_process
        .iter()
        .enumerate()
        .map(|(index, package)| {
            let package_name = package.name().to_string();
            let package_environments = package.environment_names_listed(config.environment());
            let current_env = config.environment().to_string();

            // Determine status based on environment support and check command
            let env_config = package.environments().get(config.environment());
            let check_command = env_config.and_then(|ec| ec.check()).map(str::to_string);
            let supports_current_env = env_config.is_some();
            let install_command = env_config.and_then(|ec| ec.install()).map(str::to_string);
            let programs = package.programs();
            let located = located.clone();

            let command_runner = command_runner.clone();
            let package_dir = Arc::clone(&package_dir);
            let sender = sender.clone();
            let token = token.clone();
            let semaphore = semaphore.clone();
            let metadata = PackageMetadata {
                spec_name: package
                    .spec_name_as_spelled()
                    .unwrap_or_else(|| package_name.clone()),
                name: package_name.clone(),
                environments: package_environments.clone(),
                check_command: check_command.clone(),
            };

            let handle = tokio::spawn(async move {
                let status = if let Some(ref cmd) = check_command {
                    // Acquire permit before spawning a subprocess
                    let _permit = semaphore
                        .acquire()
                        .await
                        .expect("semaphore is never closed");
                    let check_result = super::check::execute_check_command_quiet(
                        &package_name,
                        &current_env,
                        Some(cmd.as_str()),
                        &package_dir,
                        &command_runner,
                        &token,
                    )
                    .await;
                    EnvironmentStatus::from(&check_result.result)
                } else if supports_current_env {
                    EnvironmentStatus::Unknown(UnknownStatus::NoCheckCommand)
                } else {
                    // Shown only under `--all-environments`: the spec decides there is
                    // nothing to check here.
                    EnvironmentStatus::Unknown(UnknownStatus::NotInEnvironment)
                };

                let installed_by = if supports_current_env {
                    located.await.judge(&programs, install_command.as_deref())
                } else {
                    InstalledBy::NothingFound
                };

                // Create the package list item
                let package_item = PackageListItem {
                    installed_by,
                    check_command,
                    name: package_name,
                    environments: package_environments,
                    status,
                };

                // Stream the individual result immediately. One the scope leaves
                // out is not sent, since the final listing holds every item sent.
                if reported.is_some_and(|scope| scope.shows(&package_item)) {
                    sender.send_package_list_item(package_item.clone()).await;
                }

                (index, package_item)
            });
            (metadata, handle)
        })
        .collect();

    // Wait for all tasks and collect results in original order
    let mut results: Vec<(usize, ScannedPackage)> = Vec::new();
    for (i, (metadata, handle)) in check_futures.into_iter().enumerate() {
        let spec_name = metadata.spec_name;
        match handle.await {
            Ok((index, item)) => results.push((index, ScannedPackage { spec_name, item })),
            Err(join_error) => {
                let failure = CheckFailure::Internal(fault_of(&join_error));
                // Named from the metadata that travels with the handle, so the CLI
                // resolves the right spinner. The installer is unknown too, so a
                // listing of conflicts keeps the package.
                let package_item = PackageListItem {
                    installed_by: InstalledBy::Unknown(failure.clone()),
                    check_command: metadata.check_command,
                    name: metadata.name,
                    environments: metadata.environments,
                    status: EnvironmentStatus::Unknown(UnknownStatus::CheckFailed(failure)),
                };
                if reported.is_some() {
                    sender.send_package_list_item(package_item.clone()).await;
                }
                results.push((
                    i,
                    ScannedPackage {
                        spec_name,
                        item: package_item,
                    },
                ));
            }
        }
    }

    // Every check has answered, each in its own item; one that errored is that
    // item's answer, not a failure of the step.
    if let Some(step) = step {
        let ending = if token.is_cancelled() {
            StepEnding::Canceled
        } else {
            StepEnding::Succeeded
        };
        sender.send_step_ended(step, ending).await;
    }

    // Sort by original index to maintain alphabetical order for final summary
    results.sort_by_key(|(index, _)| *index);
    Ok(Scan {
        packages: results.into_iter().map(|(_, package)| package).collect(),
        invalid,
        refused,
        environment_stats,
        // Read without waiting: with no package that asked, nothing was looked for.
        lookup_failure: located.peek().and_then(Located::failure).cloned(),
    })
}

pub(super) async fn handle_list<PR, CR>(
    repo: &PR,
    config: &SelfieConfig,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    scope: ListScope,
    token: &CancellationToken,
) -> OperationResult
where
    PR: PackageRepository,
    CR: CommandRunner + Clone + 'static,
{
    let scan = match scan_packages(
        repo,
        config,
        command_runner,
        sender,
        progress,
        Some(scope),
        token,
    )
    .await
    {
        Ok(scan) => scan,
        Err(failure) => return OperationResult::Failure(*failure),
    };
    let Scan {
        packages,
        invalid,
        refused,
        environment_stats,
        lookup_failure,
    } = scan;
    let mut valid_package_items: Vec<PackageListItem> =
        packages.into_iter().map(|package| package.item).collect();

    // Counted before the scope leaves any package out, so a summary can say how
    // many were checked.
    let counts = ListCounts::of(&valid_package_items);
    valid_package_items.retain(|item| scope.shows(item));

    // Every row the listing prints is covered, and each one selfie did not
    // answer for is a gap, classified by the one rule every command uses.
    let mut gaps = listing_gaps(
        &valid_package_items,
        &invalid,
        &refused,
        config.package_directory(),
    );
    // Asked for conflicts, a package whose installer selfie could not look up
    // has no answer, whatever its check said.
    if scope == ListScope::Conflicts {
        gaps =
            Gap::one_per_package(
                gaps.into_iter()
                    .chain(valid_package_items.iter().filter_map(
                        |item| match &item.installed_by {
                            InstalledBy::Unknown(failure) => Gap::new(
                                &item.name,
                                UnknownStatus::InstallerUnknown(failure.clone()),
                            ),
                            InstalledBy::NothingFound | InstalledBy::Found(_) => None,
                        },
                    )),
            );
    }
    if !token.is_cancelled() {
        // One lookup serves every package, so when it fails one warning does too.
        // Any other reason is one package's own.
        if let Some(failure) = lookup_failure {
            let warning = Parts::new()
                .text("Could not look up what installed the packages: ")
                .append(failure.parts());
            sender.send_warning(Message::from(warning)).await;
        } else {
            for item in &valid_package_items {
                // A crashed check is a gap already.
                if let InstalledBy::Unknown(failure) = &item.installed_by
                    && !matches!(failure, CheckFailure::Internal(_))
                {
                    let warning = Parts::new()
                        .text("Could not look up what installed '")
                        .name(&item.name)
                        .text("': ")
                        .append(failure.parts());
                    sender.send_warning(Message::from(warning)).await;
                }
            }
        }
    }

    // Counted before the vector moves
    let refused_count = refused.len();
    let invalid_count = invalid.len();

    let package_list_data = PackageListData {
        scope,
        counts,
        valid_packages: valid_package_items,
        invalid_packages: invalid,
        refused,
        current_environment: config.environment().to_string(),
        package_directory: config.package_directory().display().to_string(),
        environment_stats,
    };

    // Send final summary data event (CLI can use this for invalid packages and stats)
    sender.send_package_list(package_list_data).await;

    sender
        .send_debug("Package listing completed successfully")
        .await;

    OperationResult::Success(OperationSuccess::package_list_generated(
        scope,
        counts,
        invalid_count,
        refused_count,
        gaps,
        config.environment().to_string(),
        (progress.current_step(), progress.total_steps()).into(),
    ))
}

/// Returns the gaps among a listing's rows. A valid row is judged by its
/// status, a spec that does not parse by its lookup failure, and a refused spec
/// by its refusal.
pub(super) fn listing_gaps<'a>(
    valid: impl IntoIterator<Item = &'a PackageListItem>,
    invalid: &[PackageParseError],
    refused: &[RefusedSpec],
    package_directory: &std::path::Path,
) -> Vec<Gap> {
    let valid_rows = valid.into_iter().map(|item| item.status.gap(&item.name));
    let invalid_rows = invalid
        .iter()
        .map(|failure| Gap::unparsable(&failure.display_name(), failure, package_directory));
    let refused_rows = refused.iter().map(RefusedSpec::gap);
    valid_rows
        .chain(invalid_rows)
        .chain(refused_rows)
        .flatten()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        commands::runner::{CommandError, CommandOutput, CommandRunner},
        config::SelfieConfigBuilder,
        package::{PackageBuilder, port::MockPackageRepository},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::mpsc;

    // What a panicked check task says: an escape sequence and a line break, which
    // a payload quoting a package's own text could hold.
    const PANIC_WORDS: &str = "\u{1b}[31mthe check task\npanicked";

    // A cloneable command runner that tracks peak concurrency.
    #[derive(Clone)]
    struct ConcurrencyTrackingRunner {
        current: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
        delay: std::time::Duration,
        // Whether `execute` panics, as a bug in a check task would.
        panics: bool,
        // Whether `execute` cancels the operation's token, as a caller canceling
        // mid-run would.
        cancels: bool,
    }

    impl ConcurrencyTrackingRunner {
        fn new(delay: std::time::Duration) -> Self {
            Self {
                current: Arc::new(AtomicUsize::new(0)),
                peak: Arc::new(AtomicUsize::new(0)),
                delay,
                panics: false,
                cancels: false,
            }
        }

        fn peak(&self) -> usize {
            self.peak.load(Ordering::SeqCst)
        }
    }

    impl CommandRunner for ConcurrencyTrackingRunner {
        async fn locate_programs(
            &self,
            _programs: &[String],
            _token: &tokio_util::sync::CancellationToken,
        ) -> Result<
            std::collections::HashMap<String, Vec<crate::commands::ProgramCopy>>,
            CommandError,
        > {
            Ok(std::collections::HashMap::new())
        }

        async fn is_command_available(&self, _command: &str) -> bool {
            true
        }

        fn honors_set_e(&self) -> bool {
            true
        }

        async fn execute(
            &self,
            _command: &str,
            _working_dir: &std::path::Path,
            token: &CancellationToken,
        ) -> Result<CommandOutput, CommandError> {
            assert!(!self.panics, "{PANIC_WORDS}");
            if self.cancels {
                token.cancel();
            }
            let active = self.current.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(active, Ordering::SeqCst);

            tokio::time::sleep(self.delay).await;

            self.current.fetch_sub(1, Ordering::SeqCst);

            Ok(CommandOutput {
                output: std::process::Output {
                    status: std::os::unix::process::ExitStatusExt::from_raw(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                },
                duration: self.delay,
            })
        }

        async fn execute_in_dir(
            &self,
            command: &str,
            working_dir: &std::path::Path,
            _timeout: std::time::Duration,
            token: &CancellationToken,
        ) -> Result<CommandOutput, CommandError> {
            self.execute(command, working_dir, token).await
        }

        async fn execute_bounded(
            &self,
            command: &str,
            working_dir: &std::path::Path,
            token: &CancellationToken,
        ) -> Result<crate::commands::BoundedOutput, CommandError> {
            self.execute(command, working_dir, token)
                .await
                .map(|output| crate::commands::BoundedOutput::from_output(&output))
        }

        async fn execute_streaming(
            &self,
            _command: &str,
            _working_dir: &std::path::Path,
            _timeout: std::time::Duration,
            _output_sender: tokio::sync::mpsc::Sender<crate::commands::runner::OutputChunk>,
            _token: &CancellationToken,
        ) -> Result<crate::commands::StreamedExit, CommandError> {
            unimplemented!("not needed for list tests")
        }

        async fn execute_for_content(
            &self,
            _command: &str,
            _working_dir: &std::path::Path,
            _timeout: std::time::Duration,
            _token: &CancellationToken,
        ) -> Result<crate::commands::runner::ContentOutput, CommandError> {
            unimplemented!("listing runs no content commands")
        }
    }

    fn test_sender() -> (
        EventSender,
        mpsc::Receiver<crate::package::event::PackageEvent>,
    ) {
        let (tx, rx) = mpsc::channel(256);
        let sender = EventSender::new_with_context(
            tx,
            crate::package::event::metadata::OperationType::PackageList,
            String::new(),
            "test".to_string(),
            crate::package::event::OperationContext::default(),
        );
        (sender, rx)
    }

    #[tokio::test]
    async fn a_canceled_check_task_is_told_from_a_panicked_one() {
        let task = tokio::spawn(std::future::pending::<()>());
        task.abort();
        let canceled = task.await.expect_err("an aborted task gives no result");
        assert_eq!(fault_of(&canceled), CheckFault::TaskCanceled);

        let panicked = tokio::spawn(async { panic!("{PANIC_WORDS}") })
            .await
            .expect_err("a panicked task gives no result");
        assert_eq!(fault_of(&panicked), CheckFault::TaskPanicked);
    }

    // A check task that panics is listed, its item says the fault is selfie's,
    // and the listing fails: a selfie bug never reads as a finding.
    #[tokio::test]
    async fn a_panicked_check_task_is_listed_and_fails_the_listing() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(temp_dir.path())
            .build();
        let package = PackageBuilder::default()
            .name("pkg")
            .environment("test", |b| {
                b.install("echo install").check_some("echo check")
            })
            .path(temp_dir.path().join("pkg.yml"))
            .build();
        let mut mock_repo = MockPackageRepository::new();
        mock_repo.expect_list_packages().returning(move || {
            Ok(crate::package::port::ListPackagesOutput(vec![Ok(
                package.clone()
            )]))
        });
        let runner = ConcurrencyTrackingRunner {
            panics: true,
            ..ConcurrencyTrackingRunner::new(std::time::Duration::ZERO)
        };
        let (sender, mut rx) = test_sender();
        let mut progress = ProgressTracker::new(2);

        let result = handle_list(
            &mock_repo,
            &config,
            &runner,
            &sender,
            &mut progress,
            ListScope::CurrentEnvironment,
            &CancellationToken::new(),
        )
        .await;
        drop(sender);

        assert!(
            matches!(
                &result,
                OperationResult::Success(OperationSuccess::PackageListGenerated {
                    counts: ListCounts { listed: 1, .. },
                    gaps,
                    ..
                }) if matches!(
                    &gaps[..],
                    [gap] if gap.package_name() == "pkg"
                        && gap.coverage() == crate::package::event::Coverage::Error
                )
            ),
            "{result:?}"
        );
        assert_eq!(result.outcome(), crate::package::event::Outcome::Failed);
        let mut listed = None;
        while let Some(event) = rx.recv().await {
            if let crate::package::event::PackageEvent::PackageListLoaded { package_list, .. } =
                event
            {
                listed = Some(package_list.valid_packages);
            }
        }
        let listed = listed.expect("the summary must be sent");
        let [item] = &listed[..] else {
            panic!("one package is listed: {listed:?}");
        };
        let EnvironmentStatus::Unknown(UnknownStatus::CheckFailed(failure)) = &item.status else {
            panic!("the item carries the check's failure: {item:?}");
        };
        assert_eq!(failure.kind(), "internal");
        // The panic's own words may come from the package or the command, so none
        // of them is shown.
        assert_eq!(
            failure.to_string(),
            "selfie failed while running the check, which is a bug in selfie and not in the \
             check command: the task running the check panicked"
        );
    }

    // A listing canceled while its checks run still ends with the summary, and
    // the summary holds every item sent, in name order. An adapter that builds
    // its rows from the summary loses none of them.
    #[tokio::test]
    async fn a_canceled_listing_still_sends_every_item_in_its_summary() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(temp_dir.path())
            .build();
        let packages: Vec<_> = ["zeta", "alpha", "mid"]
            .into_iter()
            .map(|name| {
                PackageBuilder::default()
                    .name(name)
                    .environment("test", |b| {
                        b.install("echo install").check_some("echo check")
                    })
                    .path(temp_dir.path().join(format!("{name}.yml")))
                    .build()
            })
            .collect();
        let mut mock_repo = MockPackageRepository::new();
        mock_repo.expect_list_packages().returning(move || {
            Ok(crate::package::port::ListPackagesOutput(
                packages.iter().cloned().map(Ok).collect(),
            ))
        });
        let runner = ConcurrencyTrackingRunner {
            cancels: true,
            ..ConcurrencyTrackingRunner::new(std::time::Duration::ZERO)
        };
        let (sender, mut rx) = test_sender();
        let mut progress = ProgressTracker::new(2);
        let token = CancellationToken::new();

        handle_list(
            &mock_repo,
            &config,
            &runner,
            &sender,
            &mut progress,
            ListScope::CurrentEnvironment,
            &token,
        )
        .await;
        drop(sender);

        assert!(token.is_cancelled(), "the run must have been canceled");
        let mut streamed = Vec::new();
        let mut listed = None;
        while let Some(event) = rx.recv().await {
            match event {
                crate::package::event::PackageEvent::PackageListItemCompleted {
                    package_item,
                    ..
                } => {
                    assert!(listed.is_none(), "an item arrived after the summary");
                    streamed.push(package_item.name);
                }
                crate::package::event::PackageEvent::PackageListLoaded { package_list, .. } => {
                    listed = Some(package_list.valid_packages);
                }
                _ => {}
            }
        }
        let listed: Vec<String> = listed
            .expect("the summary must be sent")
            .into_iter()
            .map(|item| item.name)
            .collect();
        assert_eq!(listed, ["alpha", "mid", "zeta"]);
        streamed.sort();
        assert_eq!(streamed, listed);
    }

    #[tokio::test]
    async fn test_concurrent_checks_limited_by_semaphore() {
        let max_parallel = 2;
        let num_packages = 6;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(temp_dir.path())
            .max_concurrency_unchecked(max_parallel)
            .build();

        let packages: Vec<_> = (0..num_packages)
            .map(|i| {
                PackageBuilder::default()
                    .name(&format!("pkg-{i}"))
                    .environment("test", |b| {
                        b.install("echo install").check_some("echo check")
                    })
                    .path(temp_dir.path().join(format!("pkg-{i}.yml")))
                    .build()
            })
            .collect();

        let mut mock_repo = MockPackageRepository::new();
        let packages_clone = packages.clone();
        mock_repo.expect_list_packages().returning(move || {
            Ok(crate::package::port::ListPackagesOutput(
                packages_clone.iter().cloned().map(Ok).collect(),
            ))
        });

        let runner = ConcurrencyTrackingRunner::new(std::time::Duration::from_millis(50));

        let (sender, _rx) = test_sender();
        let mut progress = ProgressTracker::new(2);
        let token = CancellationToken::new();

        let result = handle_list(
            &mock_repo,
            &config,
            &runner,
            &sender,
            &mut progress,
            ListScope::CurrentEnvironment,
            &token,
        )
        .await;

        assert!(matches!(result, OperationResult::Success(_)));

        let peak_value = runner.peak();
        assert!(
            peak_value <= max_parallel,
            "Peak concurrency {peak_value} exceeded limit {max_parallel}"
        );
        assert!(
            peak_value > 1,
            "Expected some parallelism (peak was {peak_value}), \
             suggests semaphore might be too restrictive"
        );
    }

    // Each status decides whether `NotInstalled` shows the row. Every other scope
    // shows them all.
    #[test]
    fn not_installed_shows_what_is_missing_or_unanswered() {
        let unknown = |failure| EnvironmentStatus::Unknown(UnknownStatus::CheckFailed(failure));
        for (status, shown) in [
            (EnvironmentStatus::Installed, false),
            (EnvironmentStatus::NotInstalled { exit_code: Some(1) }, true),
            (EnvironmentStatus::NotInstalled { exit_code: None }, true),
            (
                EnvironmentStatus::Unknown(UnknownStatus::NoCheckCommand),
                false,
            ),
            (
                unknown(CheckFailure::ResultUnreadable {
                    message: Parts::new().text("unreadable").into(),
                }),
                true,
            ),
            (
                unknown(CheckFailure::Internal(CheckFault::TaskPanicked)),
                true,
            ),
        ] {
            let item = PackageListItem {
                name: "p".to_string(),
                environments: Vec::new(),
                check_command: None,
                status,
                installed_by: InstalledBy::NothingFound,
            };
            let status = &item.status;
            assert_eq!(ListScope::NotInstalled.shows(&item), shown, "{status:?}");
            assert!(ListScope::CurrentEnvironment.shows(&item), "{status:?}");
            assert!(ListScope::AllEnvironments.shows(&item), "{status:?}");
        }
    }

    // A package the scope leaves out is counted, and is neither sent nor listed.
    #[tokio::test]
    async fn a_package_left_out_is_counted_and_not_sent() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(temp_dir.path())
            .build();
        let package = PackageBuilder::default()
            .name("installed")
            .environment("test", |b| {
                b.install("echo install").check_some("echo check")
            })
            .path(temp_dir.path().join("installed.yml"))
            .build();
        let mut mock_repo = MockPackageRepository::new();
        mock_repo.expect_list_packages().returning(move || {
            Ok(crate::package::port::ListPackagesOutput(vec![Ok(
                package.clone()
            )]))
        });
        let (sender, mut rx) = test_sender();

        let result = handle_list(
            &mock_repo,
            &config,
            &ConcurrencyTrackingRunner::new(std::time::Duration::ZERO),
            &sender,
            &mut ProgressTracker::new(2),
            ListScope::NotInstalled,
            &CancellationToken::new(),
        )
        .await;
        drop(sender);

        assert_eq!(result.outcome(), crate::package::event::Outcome::Clean);
        let mut listed = None;
        while let Some(event) = rx.recv().await {
            match event {
                crate::package::event::PackageEvent::PackageListItemCompleted {
                    package_item,
                    ..
                } => panic!("an installed package was sent: {package_item:?}"),
                crate::package::event::PackageEvent::PackageListLoaded { package_list, .. } => {
                    listed = Some(package_list);
                }
                _ => {}
            }
        }
        let listed = listed.expect("the summary must be sent");
        assert!(listed.valid_packages.is_empty(), "{listed:?}");
        assert_eq!(listed.counts.listed, 1);
    }
}
