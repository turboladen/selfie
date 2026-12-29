//! Helps break down the pieces of running the `package installed-by` command.

use super::steps;
use crate::{
    commands::{RedactedText, runner::CommandRunner},
    config::SelfieConfig,
    package::{
        GetPackage,
        event::{
            CheckFailure, EventSender, InstalledByError, InstalledByResult, InstalledByResultData,
            OperationFailure, OperationResult, OperationSuccess, StepEnding,
        },
        port::PackageRepository,
        service::ProgressTracker,
    },
    parts::Parts,
};
use tokio_util::sync::CancellationToken;

pub(super) async fn handle_installed_by<PR, CR>(
    package_name: &str,
    repo: &PR,
    config: &SelfieConfig,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    token: &CancellationToken,
) -> OperationResult
where
    PR: PackageRepository,
    CR: CommandRunner,
{
    // Step 1: Load package from repository
    let package_blob = match steps::fetch_package(repo, package_name, sender, progress).await {
        Ok(pkg) => pkg,
        Err(err) => return OperationResult::Failure(err.into()),
    };

    if let Some(refusal) =
        steps::refuse_unreadable_spec(package_name, &package_blob, config.environment())
    {
        return refusal;
    }

    // Step 2: Get environment-specific installed-by command
    let (installed_by_command, dependencies) = match get_installed_by_command(
        package_name,
        &package_blob,
        config.environment(),
        sender,
        progress,
    )
    .await
    {
        Ok(result) => result,
        Err(result) => return *result,
    };

    // Step 3: Execute the installed-by command
    let installed_by_result = execute_installed_by_command(
        package_name,
        config.environment(),
        installed_by_command.as_deref(),
        &dependencies,
        config.package_directory(),
        command_runner,
        sender,
        progress,
        token,
    )
    .await;

    // Send the installed-by result event
    sender
        .send_installed_by_result(installed_by_result.clone())
        .await;

    // Return appropriate operation result
    OperationResult::Success(OperationSuccess::package_installed_by_checked(
        package_name.to_string(),
        config.environment().to_string(),
        installed_by_result.result,
        (progress.current_step(), progress.total_steps()).into(),
    ))
}

pub(super) async fn handle_installed_by_all<PR, CR>(
    repo: &PR,
    config: &SelfieConfig,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    token: &CancellationToken,
) -> OperationResult
where
    PR: PackageRepository,
    CR: CommandRunner,
{
    // Step 1: List all packages
    progress.next(sender, "Loading all packages").await;

    let packages = match repo.list_packages() {
        Ok(pkgs) => pkgs,
        Err(err) => return OperationResult::Failure(err.into()),
    };

    // `valid_packages` drops a file that could not be loaded, and `installed-by` is
    // a command a user runs precisely to be told what selfie found. Reporting
    // nothing would mean an unreadable spec is checked by neither this run nor
    // the user, so it warns per file the way `validate_all` does, and counts it
    // as a refusal: the run could not check everything it was asked to.
    let mut refused_count = 0;
    let unparsable: Vec<&std::path::Path> = packages
        .invalid_packages()
        .map(crate::package::port::PackageParseError::package_path)
        .collect();
    for invalid in packages.invalid_packages() {
        sender
            .send_spec_skipped(crate::validation::ValidationLevel::Error, invalid.clone())
            .await;
        refused_count += 1;
    }

    // A name several files claim is refused once when any of its files, alone,
    // would have been checked or refused: the file declares this environment, is
    // refused whole, or did not parse. A file that did not parse already has its
    // own row and count, so the refusal leaves it out, and a name with such a file
    // is not counted again. No installed-by command runs for any file of the name.
    let environment = config.environment();
    let names = packages.names();
    let loaded: Vec<&crate::package::Package> = packages.valid_packages().collect();
    let refused_names: Vec<(&String, Vec<std::path::PathBuf>, bool)> = names
        .ambiguous
        .iter()
        .filter(|(_, paths)| {
            paths.iter().any(|path| {
                loaded
                    .iter()
                    .find(|package| package.path() == path)
                    .is_none_or(|package| {
                        package.is_refused(environment)
                            || package.environments().contains_key(environment)
                    })
            })
        })
        .map(|(name, paths)| {
            let loaded_paths: Vec<std::path::PathBuf> = paths
                .iter()
                .filter(|path| !unparsable.contains(&path.as_path()))
                .cloned()
                .collect();
            let counted = loaded_paths.len() < paths.len();
            (name, loaded_paths, counted)
        })
        .collect();
    sender
        .send_packages_refused(
            refused_names
                .iter()
                .filter(|(_, loaded_paths, _)| !loaded_paths.is_empty())
                .map(
                    |(name, loaded_paths, _)| crate::package::event::PackageRefusal {
                        kind: crate::package::event::RefusalKind::AmbiguousName,
                        reason: crate::package::port::ambiguous_files_parts(
                            name,
                            &names.ambiguous[*name],
                        )
                        .into(),
                        package: crate::package::event::RefusedPackage {
                            name: (*name).clone(),
                            paths: loaded_paths.clone(),
                        },
                    },
                ),
        )
        .await;
    refused_count += refused_names
        .iter()
        .filter(|(_, _, counted)| !counted)
        .count();

    // A spec whose `environments:` a shadowing key hides parses, so it reaches
    // `valid_packages` and the filter below drops it for declaring nothing about
    // this machine -- indistinguishable from a package that genuinely declares no
    // environment here, and absent from the run with no diagnostic. `installed-by <name>`
    // refuses the same file, so this run has to say it left it out.
    //
    // Counted as a refusal, as an unparsable file is above.
    let (readable, refused) = crate::package::refusal::refuse_up_front(
        names.usable.iter().copied(),
        config.environment(),
        sender,
    )
    .await;
    refused_count += refused.len();
    let package_names: Vec<String> = readable
        .into_iter()
        .filter(|package| package.environments().contains_key(config.environment()))
        // The spec name each check looks the package up by, not the `name:`
        // field: lookup resolves a file's name, and a field that disagrees with
        // it names nothing the lookup finds.
        .map(|package| package.label())
        .collect();

    let total_packages = package_names.len();
    let max_concurrent = config.max_concurrency().get();
    let mut tally = InstalledByTally::default();

    // Check packages concurrently in chunks, bounded by max_concurrency.
    // Uses chunks+join_all (not semaphore+spawn) because the function takes
    // borrowed references that can't move into 'static tokio tasks.
    for chunk in package_names.chunks(max_concurrent) {
        if token.is_cancelled() {
            return OperationResult::Failure(OperationFailure::Canceled);
        }

        let futures: Vec<_> = chunk
            .iter()
            .map(|name| {
                check_installed_by_in_bulk(name, repo, config, command_runner, sender, token)
            })
            .collect();

        for result in futures::future::join_all(futures)
            .await
            .into_iter()
            .flatten()
        {
            tally.count(&result);
        }
    }

    OperationResult::Success(OperationSuccess::AllPackageInstalledByChecked {
        checked_count: total_packages,
        conflict_count: tally.conflicts,
        not_installed_count: tally.not_installed,
        error_count: tally.errors,
        refused_count,
        environment: config.environment().to_string(),
        steps_completed: (progress.current_step(), progress.total_steps()).into(),
    })
}

/// What the installed-by checks in a bulk run found, counted as they finish.
#[derive(Default)]
struct InstalledByTally {
    conflicts: usize,
    not_installed: usize,
    errors: usize,
}

impl InstalledByTally {
    fn count(&mut self, result: &InstalledByResult) {
        match result {
            InstalledByResult::Conflicts { .. } => self.conflicts += 1,
            InstalledByResult::NotInstalled => self.not_installed += 1,
            InstalledByResult::Error(_)
            | InstalledByResult::CouldNotRun(_)
            | InstalledByResult::Unconfigured(_) => {
                self.errors += 1;
            }
            InstalledByResult::Clean { .. } | InstalledByResult::NoInstalledByCommand => {}
        }
    }
}

/// Check the installers of a single package within a bulk operation, and return what it found.
///
/// Errors are emitted as events rather than propagated, so the bulk
/// operation can continue with remaining packages. `None` when the run was
/// canceled before this package was checked.
async fn check_installed_by_in_bulk<PR, CR>(
    package_name: &str,
    repo: &PR,
    config: &SelfieConfig,
    command_runner: &CR,
    sender: &EventSender,
    token: &CancellationToken,
) -> Option<InstalledByResult>
where
    PR: PackageRepository,
    CR: CommandRunner,
{
    if token.is_cancelled() {
        return None;
    }

    // Each concurrent check gets its own progress tracker (3 steps: fetch + env check + run)
    let mut pkg_progress = ProgressTracker::new(3);

    let package_blob =
        match steps::fetch_package(repo, package_name, sender, &mut pkg_progress).await {
            Ok(pkg) => pkg,
            Err(_) => {
                let installed_by_result = InstalledByResultData {
                    package_name: package_name.to_string(),
                    environment: config.environment().to_string(),
                    installed_by_command: None,
                    result: InstalledByResult::Error(InstalledByError::PackageNotLoaded),
                };
                let result = installed_by_result.result.clone();
                sender.send_installed_by_result(installed_by_result).await;
                return Some(result);
            }
        };

    let (installed_by_command, dependencies) = match get_installed_by_command(
        package_name,
        &package_blob,
        config.environment(),
        sender,
        &mut pkg_progress,
    )
    .await
    {
        Ok(result) => result,
        Err(_) => {
            let installed_by_result = InstalledByResultData {
                package_name: package_name.to_string(),
                environment: config.environment().to_string(),
                installed_by_command: None,
                result: InstalledByResult::Unconfigured(
                    crate::parts::Parts::new()
                        .text("Environment '")
                        .name(config.environment())
                        .text("' not configured for package '")
                        .name(package_name)
                        .text("'")
                        .into(),
                ),
            };
            let result = installed_by_result.result.clone();
            sender.send_installed_by_result(installed_by_result).await;
            return Some(result);
        }
    };

    let installed_by_result = execute_installed_by_command(
        package_name,
        config.environment(),
        installed_by_command.as_deref(),
        &dependencies,
        config.package_directory(),
        command_runner,
        sender,
        &mut pkg_progress,
        token,
    )
    .await;

    let result = installed_by_result.result.clone();
    sender.send_installed_by_result(installed_by_result).await;
    Some(result)
}

async fn get_installed_by_command(
    package_name: &str,
    package_blob: &GetPackage,
    current_env: &str,
    sender: &EventSender,
    progress: &mut ProgressTracker,
) -> Result<(Option<String>, Vec<String>), Box<OperationResult>> {
    progress.next(sender, "Checking package environment").await;

    // Get environment configuration
    let Some(env_config) = package_blob.package().environments().get(current_env) else {
        return steps::handle_missing_environment(package_name, package_blob, current_env);
    };

    let dependencies = env_config.dependencies().to_vec();

    // Get installed-by command from environment (it's optional)
    match env_config.installed_by() {
        Some(installed_by_cmd) => {
            sender
                .send_debug(format!(
                    "Found installed-by command for environment '{current_env}': {installed_by_cmd}"
                ))
                .await;
            Ok((Some(installed_by_cmd.to_string()), dependencies))
        }
        None => {
            sender
                .send_debug(format!(
                    "No installed-by command defined for environment '{current_env}'"
                ))
                .await;
            Ok((None, dependencies))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_installed_by_command<CR>(
    package_name: &str,
    environment: &str,
    installed_by_command: Option<&str>,
    dependencies: &[String],
    package_dir: &std::path::Path,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    token: &CancellationToken,
) -> InstalledByResultData
where
    CR: CommandRunner,
{
    // Waiting only when a command will actually run.
    let Some(cmd) = installed_by_command else {
        progress.next(sender, "No installed-by command").await;
        return InstalledByResultData {
            package_name: package_name.to_string(),
            environment: environment.to_string(),
            installed_by_command: None,
            result: InstalledByResult::NoInstalledByCommand,
        };
    };

    let step = progress
        .next_waiting(
            sender,
            Parts::new()
                .text("Running the installed-by command for ")
                .name(package_name),
        )
        .await;

    let result = command_runner.execute(cmd, package_dir, token).await;
    // A non-zero exit is an installed-by error, so the step failed.
    sender
        .send_step_ended(
            step,
            steps::ending_of(
                &result,
                crate::commands::CommandOutput::is_success,
                StepEnding::Failed,
            ),
        )
        .await;
    match result {
        Ok(output) => {
            if output.is_success() {
                // Redacted here, since both the terminal and the MCP client show
                // the installers. An installer that is a package name, `python@3.14`
                // included, is unchanged, so it still matches the names below.
                // Trimmed after that, since a line may hold only escape sequences.
                let stdout = output.stdout_str();
                let installed_by: Vec<RedactedText> = stdout
                    .lines()
                    .map(|line| RedactedText::new(line).trimmed())
                    .filter(|installer| !installer.as_ref().is_empty())
                    .collect();

                if installed_by.is_empty() {
                    InstalledByResultData {
                        package_name: package_name.to_string(),
                        environment: environment.to_string(),
                        installed_by_command: Some(cmd.to_string()),
                        result: InstalledByResult::NotInstalled,
                    }
                } else {
                    // Cross-reference the installers with dependencies + package name
                    let expected: Vec<String> = dependencies
                        .iter()
                        .chain(std::iter::once(&package_name.to_string()))
                        .cloned()
                        .collect();

                    let has_unexpected = installed_by.iter().any(|installer| {
                        !InstalledByResult::is_expected_installer(installer.as_ref(), &expected)
                    });

                    if has_unexpected {
                        InstalledByResultData {
                            package_name: package_name.to_string(),
                            environment: environment.to_string(),
                            installed_by_command: Some(cmd.to_string()),
                            result: InstalledByResult::Conflicts {
                                installed_by,
                                expected,
                            },
                        }
                    } else {
                        InstalledByResultData {
                            package_name: package_name.to_string(),
                            environment: environment.to_string(),
                            installed_by_command: Some(cmd.to_string()),
                            result: InstalledByResult::Clean { installed_by },
                        }
                    }
                }
            } else {
                InstalledByResultData {
                    package_name: package_name.to_string(),
                    environment: environment.to_string(),
                    installed_by_command: Some(cmd.to_string()),
                    result: InstalledByResult::Error(InstalledByError::CommandFailed {
                        exit_code: output.code(),
                        stderr: crate::commands::BoundedText::bound(output.stderr()),
                    }),
                }
            }
        }
        // The command gave no answer, so the result says why as a check does.
        Err(err) => InstalledByResultData {
            package_name: package_name.to_string(),
            environment: environment.to_string(),
            installed_by_command: Some(cmd.to_string()),
            result: InstalledByResult::CouldNotRun(CheckFailure::from(&err)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        commands::runner::{CommandOutput, MockCommandRunner},
        config::SelfieConfigBuilder,
        package::{
            GetPackage, PackageBuilder,
            event::{InstalledByResult, OperationResult, OperationSuccess},
            port::MockPackageRepository,
        },
    };
    use std::os::unix::process::ExitStatusExt;
    use std::process::Output;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    fn mock_command_output(stdout: &str, success: bool) -> CommandOutput {
        let exit_code = if success { 0 } else { 1 };
        CommandOutput {
            output: Output {
                status: std::process::ExitStatus::from_raw(exit_code * 256),
                stdout: stdout.as_bytes().to_vec(),
                stderr: Vec::new(),
            },
            duration: std::time::Duration::from_millis(10),
        }
    }

    fn test_config(dir: &std::path::Path) -> crate::config::SelfieConfig {
        SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(dir)
            .build()
    }

    fn test_sender() -> (
        EventSender,
        mpsc::Receiver<crate::package::event::PackageEvent>,
    ) {
        let (tx, rx) = mpsc::channel(256);
        let sender = EventSender::new_with_context(
            tx,
            crate::package::event::metadata::OperationType::PackageInstalledBy,
            "test-pkg".to_string(),
            "test".to_string(),
            crate::package::event::OperationContext::default(),
        );
        (sender, rx)
    }

    #[tokio::test]
    async fn test_handle_installed_by_no_installed_by_command() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| {
                b.install("echo install").check_some("echo check")
            })
            .path(temp_dir.path().join("test-pkg.yml"))
            .build();

        let mut mock_repo = MockPackageRepository::new();
        mock_repo.expect_get_package().returning(move |_| {
            Ok(GetPackage::from_existing(
                package.clone(),
                temp_dir.path().join("test-pkg.yml"),
            ))
        });

        let mock_runner = MockCommandRunner::new();

        let (sender, _rx) = test_sender();
        let mut progress = ProgressTracker::new(3);
        let token = CancellationToken::new();

        let result = handle_installed_by(
            "test-pkg",
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        match result {
            OperationResult::Success(OperationSuccess::PackageInstalledByChecked {
                installed_by_result,
                ..
            }) => {
                assert!(matches!(
                    installed_by_result,
                    InstalledByResult::NoInstalledByCommand
                ));
            }
            other => panic!("Expected PackageInstalledByChecked success, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_handle_installed_by_clean_result() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| {
                b.install("echo install")
                    .check_some("echo check")
                    .installed_by_some("echo test-pkg")
            })
            .path(temp_dir.path().join("test-pkg.yml"))
            .build();

        let pkg_clone = package.clone();
        let pkg_path = temp_dir.path().join("test-pkg.yml");

        let mut mock_repo = MockPackageRepository::new();
        mock_repo.expect_get_package().returning(move |_| {
            Ok(GetPackage::from_existing(
                pkg_clone.clone(),
                pkg_path.clone(),
            ))
        });

        let mut mock_runner = MockCommandRunner::new();
        mock_runner
            .expect_execute()
            .returning(|_, _, _| Box::pin(async { Ok(mock_command_output("test-pkg\n", true)) }));

        let (sender, _rx) = test_sender();
        let mut progress = ProgressTracker::new(3);
        let token = CancellationToken::new();

        let result = handle_installed_by(
            "test-pkg",
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        match result {
            OperationResult::Success(OperationSuccess::PackageInstalledByChecked {
                installed_by_result,
                ..
            }) => {
                assert!(matches!(
                    installed_by_result,
                    InstalledByResult::Clean { .. }
                ));
            }
            other => panic!("Expected PackageInstalledByChecked clean, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_handle_installed_by_empty_output_means_not_installed() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| {
                b.install("echo install")
                    .check_some("echo check")
                    .installed_by_some("echo ''")
            })
            .path(temp_dir.path().join("test-pkg.yml"))
            .build();

        let pkg_clone = package.clone();
        let pkg_path = temp_dir.path().join("test-pkg.yml");

        let mut mock_repo = MockPackageRepository::new();
        mock_repo.expect_get_package().returning(move |_| {
            Ok(GetPackage::from_existing(
                pkg_clone.clone(),
                pkg_path.clone(),
            ))
        });

        let mut mock_runner = MockCommandRunner::new();
        mock_runner
            .expect_execute()
            .returning(|_, _, _| Box::pin(async { Ok(mock_command_output("", true)) }));

        let (sender, _rx) = test_sender();
        let mut progress = ProgressTracker::new(3);
        let token = CancellationToken::new();

        let result = handle_installed_by(
            "test-pkg",
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        match result {
            OperationResult::Success(OperationSuccess::PackageInstalledByChecked {
                installed_by_result,
                ..
            }) => {
                assert!(matches!(
                    installed_by_result,
                    InstalledByResult::NotInstalled
                ));
            }
            other => panic!("Expected PackageInstalledByChecked NotInstalled, got: {other:?}"),
        }
    }

    // An installed-by check that gave no answer counts toward the run's errors.
    #[test]
    fn an_installed_by_check_that_gave_no_answer_counts_as_an_error() {
        let mut tally = InstalledByTally::default();
        tally.count(&InstalledByResult::CouldNotRun(CheckFailure::TimedOut(
            crate::commands::runner::TimedOut::new(
                "c",
                std::time::Duration::from_secs(1),
                crate::commands::runner::TimeLimit::Total,
            ),
        )));
        assert_eq!(tally.errors, 1);
    }

    // A package with nothing for the current environment, checked with the
    // rest, is an error that names the environment and the package as names,
    // in its words, and is counted where an error is.
    #[tokio::test]
    async fn an_unconfigured_environment_is_named_as_a_name() {
        use crate::parts::{Composed as _, Part};

        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = crate::config::SelfieConfigBuilder::default()
            .environment("w\u{200B}k")
            .package_directory(temp_dir.path())
            .build();
        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("other", |b| b.install("true").installed_by_some("true"))
            .path(temp_dir.path().join("test-pkg.yml"))
            .build();
        let pkg_path = temp_dir.path().join("test-pkg.yml");
        let mut mock_repo = MockPackageRepository::new();
        mock_repo
            .expect_get_package()
            .returning(move |_| Ok(GetPackage::from_existing(package.clone(), pkg_path.clone())));
        let (sender, _rx) = test_sender();

        let result = check_installed_by_in_bulk(
            "test-pkg",
            &mock_repo,
            &config,
            &MockCommandRunner::new(),
            &sender,
            &CancellationToken::new(),
        )
        .await;

        let Some(InstalledByResult::Unconfigured(message)) = result else {
            panic!("expected an unconfigured environment, got: {result:?}");
        };
        assert_eq!(
            message.to_string(),
            "Environment 'w\u{200B}k' not configured for package 'test-pkg'"
        );
        let names: Vec<String> = message
            .parts()
            .into_iter()
            .filter_map(|part| match part {
                Part::Name(name) => Some(name.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(names, ["w\u{200B}k", "test-pkg"]);
        let mut tally = InstalledByTally::default();
        tally.count(&InstalledByResult::Unconfigured(message));
        assert_eq!(tally.errors, 1);
    }

    #[tokio::test]
    async fn test_handle_installed_by_error_on_nonzero_exit() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| {
                b.install("echo install")
                    .check_some("echo check")
                    .installed_by_some("false")
            })
            .path(temp_dir.path().join("test-pkg.yml"))
            .build();

        let pkg_clone = package.clone();
        let pkg_path = temp_dir.path().join("test-pkg.yml");

        let mut mock_repo = MockPackageRepository::new();
        mock_repo.expect_get_package().returning(move |_| {
            Ok(GetPackage::from_existing(
                pkg_clone.clone(),
                pkg_path.clone(),
            ))
        });

        let mut mock_runner = MockCommandRunner::new();
        mock_runner
            .expect_execute()
            .returning(|_, _, _| Box::pin(async { Ok(mock_command_output("", false)) }));

        let (sender, _rx) = test_sender();
        let mut progress = ProgressTracker::new(3);
        let token = CancellationToken::new();

        let result = handle_installed_by(
            "test-pkg",
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        match result {
            OperationResult::Success(OperationSuccess::PackageInstalledByChecked {
                installed_by_result,
                ..
            }) => {
                assert!(matches!(installed_by_result, InstalledByResult::Error(_)));
            }
            other => panic!("Expected PackageInstalledByChecked Error, got: {other:?}"),
        }
    }

    // An installed-by check whose shell ended on a signal names no exit code, and one that
    // exited names its code.
    #[tokio::test]
    async fn an_installed_by_check_ended_by_a_signal_names_no_exit_code() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let (sender, _rx) = test_sender();
        let token = CancellationToken::new();

        // A raw wait status of 9 is death by SIGKILL; 3 << 8 is exit code 3.
        let mut messages = Vec::new();
        for raw in [9, 3 << 8] {
            let mut mock_runner = MockCommandRunner::new();
            mock_runner.expect_execute().returning(move |_, _, _| {
                Box::pin(async move {
                    Ok(CommandOutput {
                        output: Output {
                            status: std::process::ExitStatus::from_raw(raw),
                            stdout: Vec::new(),
                            stderr: Vec::new(),
                        },
                        duration: std::time::Duration::from_millis(10),
                    })
                })
            });
            let mut progress = ProgressTracker::new(3);
            let data = execute_installed_by_command(
                "test-pkg",
                "test",
                Some("a"),
                &[],
                temp_dir.path(),
                &mock_runner,
                &sender,
                &mut progress,
                &token,
            )
            .await;
            match data.result {
                InstalledByResult::Error(error) => messages.push(error.to_string()),
                other => panic!("Expected InstalledByResult::Error, got: {other:?}"),
            }
        }

        assert_eq!(
            messages,
            [
                "Installed-by command failed",
                "Installed-by command failed (exit code 3)"
            ]
        );
    }

    // What a failing installed-by command wrote is a part of its own, apart from
    // selfie's words, so a carriage return in it cannot act on them. A credential
    // in it is gone before the text is cut, so one longer than the bound leaves no
    // piece of itself.
    #[tokio::test]
    async fn a_failing_installed_by_commands_stderr_is_an_output_part() {
        use crate::parts::{Composed as _, Part};

        let temp_dir = tempfile::TempDir::new().unwrap();
        let (sender, _rx) = test_sender();
        let mut mock_runner = MockCommandRunner::new();
        mock_runner.expect_execute().returning(|_, _, _| {
            Box::pin(async {
                Ok(CommandOutput {
                    output: Output {
                        status: std::process::ExitStatus::from_raw(3 << 8),
                        stdout: Vec::new(),
                        stderr: format!("10%\rno https://u:{}@h/x", "hunter2".repeat(500))
                            .into_bytes(),
                    },
                    duration: std::time::Duration::from_millis(10),
                })
            })
        });

        let data = execute_installed_by_command(
            "test-pkg",
            "test",
            Some("a"),
            &[],
            temp_dir.path(),
            &mock_runner,
            &sender,
            &mut ProgressTracker::new(3),
            &CancellationToken::new(),
        )
        .await;

        let InstalledByResult::Error(error) = data.result else {
            panic!("expected an error, got: {:?}", data.result);
        };
        let (mut words, mut output) = (String::new(), Vec::new());
        for part in &error.parts() {
            match part {
                Part::Text(text) => words.push_str(text),
                Part::Output(text) => output.push(text.to_string()),
                other => panic!("unexpected part: {other:?}"),
            }
        }
        assert_eq!(words, "Installed-by command failed (exit code 3): ");
        assert_eq!(output, ["10%\rno https://***@h/x"]);
    }

    #[tokio::test]
    async fn a_failing_installed_by_commands_stderr_is_bounded() {
        // The error's sentence is serialized straight into the MCP JSON, so an
        // unbounded stderr here is unbounded egress to an assistant.
        //
        // Counts surviving bytes rather than checking for the marker: an
        // implementation that appends the marker without cutting passes a suffix
        // check, and that is exactly the defect the marker-only tests missed. The
        // fixture byte is 'Z' because the message prefix "Installed-by command failed
        // (exit code 1): " contains an 'x' -- counting 'x' reads one too many and
        // measures the prefix as well as the stderr.
        use crate::commands::runner::MAX_BOUNDED_BYTES;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| {
                b.install("echo install")
                    .check_some("echo check")
                    .installed_by_some("false")
            })
            .path(temp_dir.path().join("test-pkg.yml"))
            .build();

        let pkg_clone = package.clone();
        let pkg_path = temp_dir.path().join("test-pkg.yml");

        let mut mock_repo = MockPackageRepository::new();
        mock_repo.expect_get_package().returning(move |_| {
            Ok(GetPackage::from_existing(
                pkg_clone.clone(),
                pkg_path.clone(),
            ))
        });

        let mut mock_runner = MockCommandRunner::new();
        mock_runner.expect_execute().returning(|_, _, _| {
            Box::pin(async {
                Ok(CommandOutput {
                    output: Output {
                        status: std::process::ExitStatus::from_raw(256),
                        stdout: Vec::new(),
                        stderr: vec![b'Z'; MAX_BOUNDED_BYTES * 3],
                    },
                    duration: std::time::Duration::from_millis(10),
                })
            })
        });

        let (sender, _rx) = test_sender();
        let mut progress = ProgressTracker::new(3);
        let token = CancellationToken::new();

        let result = handle_installed_by(
            "test-pkg",
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        match result {
            OperationResult::Success(OperationSuccess::PackageInstalledByChecked {
                installed_by_result,
                ..
            }) => match installed_by_result {
                InstalledByResult::Error(error) => {
                    let message = error.to_string();
                    assert!(
                        message.contains("bytes elided"),
                        "not marked as elided: {message}"
                    );
                    assert_eq!(
                        message.chars().filter(|c| *c == 'Z').count(),
                        MAX_BOUNDED_BYTES,
                        "exactly the bound should survive"
                    );
                }
                other => panic!("Expected InstalledByResult::Error, got: {other:?}"),
            },
            other => panic!("Expected PackageInstalledByChecked, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_failing_installed_by_commands_error_message_is_bounded() {
        // The sibling of the test above, for an installed-by check that gave no answer. Every
        // `CommandError` embeds the package file's own `command:` string, which is
        // unbounded, so the failure it becomes renders untrusted text too.
        use crate::commands::runner::{CommandError, MAX_BOUNDED_BYTES};

        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| {
                b.install("echo install")
                    .check_some("echo check")
                    .installed_by_some("false")
            })
            .path(temp_dir.path().join("test-pkg.yml"))
            .build();

        let pkg_clone = package.clone();
        let pkg_path = temp_dir.path().join("test-pkg.yml");

        let mut mock_repo = MockPackageRepository::new();
        mock_repo.expect_get_package().returning(move |_| {
            Ok(GetPackage::from_existing(
                pkg_clone.clone(),
                pkg_path.clone(),
            ))
        });

        let mut mock_runner = MockCommandRunner::new();
        mock_runner.expect_execute().returning(|_, _, _| {
            Box::pin(async {
                Err(CommandError::Timeout {
                    command: "Z".repeat(MAX_BOUNDED_BYTES * 3),
                    timeout: std::time::Duration::from_secs(5),
                    limit: crate::commands::runner::TimeLimit::Total,
                    working_directory: std::path::PathBuf::from("/pkg"),
                })
            })
        });

        let (sender, _rx) = test_sender();
        let mut progress = ProgressTracker::new(3);
        let token = CancellationToken::new();

        let result = handle_installed_by(
            "test-pkg",
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        match result {
            OperationResult::Success(OperationSuccess::PackageInstalledByChecked {
                installed_by_result,
                ..
            }) => {
                match installed_by_result {
                    InstalledByResult::CouldNotRun(failure) => {
                        let message = failure.to_string();
                        assert!(
                            message.contains("bytes elided"),
                            "not marked as elided: {message}"
                        );
                        // 'Z' appears only in the oversized command string, so
                        // the count measures surviving input and nothing else.
                        // The command is bounded on its own, so the sentence
                        // around it takes nothing from the budget.
                        assert_eq!(
                            message.chars().filter(|c| *c == 'Z').count(),
                            MAX_BOUNDED_BYTES,
                            "the head and tail together should come to the bound"
                        );
                    }
                    other => panic!("Expected InstalledByResult::CouldNotRun, got: {other:?}"),
                }
            }
            other => panic!("Expected PackageInstalledByChecked, got: {other:?}"),
        }
    }

    // An installed-by check that gave no answer says why as a check failure, with the label
    // a check gives the same cause, not as a sentence among other errors.
    #[tokio::test]
    async fn an_installed_by_check_that_gave_no_answer_is_a_typed_failure() {
        use crate::commands::runner::CommandError;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());
        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| {
                b.install("echo install").installed_by_some("sleep 9")
            })
            .path(temp_dir.path().join("test-pkg.yml"))
            .build();
        let pkg_path = temp_dir.path().join("test-pkg.yml");
        let mut mock_repo = MockPackageRepository::new();
        mock_repo
            .expect_get_package()
            .returning(move |_| Ok(GetPackage::from_existing(package.clone(), pkg_path.clone())));
        let errors = [
            (
                CommandError::Timeout {
                    command: "sleep 9".to_string(),
                    timeout: std::time::Duration::from_secs(1),
                    limit: crate::commands::runner::TimeLimit::Total,
                    working_directory: std::path::PathBuf::from("/pkg"),
                },
                "timed_out",
            ),
            (
                CommandError::WorkingDirectoryUnusable(
                    crate::commands::runner::UnusableDirectory::new(
                        "sleep 9",
                        "/pkg",
                        std::sync::Arc::new(std::io::Error::other("gone")),
                    ),
                ),
                "working_directory_unusable",
            ),
            (
                CommandError::SpawnFailed {
                    command: "sleep 9".to_string(),
                    program: "/bin/sh".to_string(),
                    working_directory: std::path::PathBuf::from("/pkg"),
                    cause: std::sync::Arc::new(std::io::Error::other("no shell")),
                },
                "could_not_start",
            ),
            (
                CommandError::Canceled {
                    command: "sleep 9".to_string(),
                    working_directory: std::path::PathBuf::from("/pkg"),
                },
                "canceled",
            ),
        ];

        for (error, kind) in errors {
            let mut mock_runner = MockCommandRunner::new();
            mock_runner.expect_execute().returning(move |_, _, _| {
                let error = error.clone();
                Box::pin(async move { Err(error) })
            });
            let (sender, _rx) = test_sender();

            let result = handle_installed_by(
                "test-pkg",
                &mock_repo,
                &config,
                &mock_runner,
                &sender,
                &mut ProgressTracker::new(3),
                &CancellationToken::new(),
            )
            .await;

            let OperationResult::Success(OperationSuccess::PackageInstalledByChecked {
                installed_by_result,
                ..
            }) = result
            else {
                panic!("Expected PackageInstalledByChecked, got: {result:?}");
            };
            let InstalledByResult::CouldNotRun(failure) = installed_by_result else {
                panic!("Expected CouldNotRun, got: {installed_by_result:?}");
            };
            assert_eq!(failure.kind(), kind);
            assert!(failure.to_string().contains("sleep 9"), "{failure}");
        }
    }

    #[tokio::test]
    async fn test_handle_installed_by_case_insensitive_matching() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| {
                b.install("echo install")
                    .check_some("echo check")
                    .installed_by_some("echo Bun")
                    .dependencies(vec!["bun"])
            })
            .path(temp_dir.path().join("test-pkg.yml"))
            .build();

        let pkg_clone = package.clone();
        let pkg_path = temp_dir.path().join("test-pkg.yml");

        let mut mock_repo = MockPackageRepository::new();
        mock_repo.expect_get_package().returning(move |_| {
            Ok(GetPackage::from_existing(
                pkg_clone.clone(),
                pkg_path.clone(),
            ))
        });

        let mut mock_runner = MockCommandRunner::new();
        mock_runner
            .expect_execute()
            .returning(|_, _, _| Box::pin(async { Ok(mock_command_output("Bun\n", true)) }));

        let (sender, _rx) = test_sender();
        let mut progress = ProgressTracker::new(3);
        let token = CancellationToken::new();

        let result = handle_installed_by(
            "test-pkg",
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        match result {
            OperationResult::Success(OperationSuccess::PackageInstalledByChecked {
                installed_by_result,
                ..
            }) => {
                // "Bun" should match dependency "bun" case-insensitively → Clean
                assert!(
                    matches!(installed_by_result, InstalledByResult::Clean { .. }),
                    "Expected Clean for case-insensitive match, got: {installed_by_result:?}"
                );
            }
            other => panic!("Expected PackageInstalledByChecked clean, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_handle_installed_by_all_happy_path() {
        use crate::package::port::ListPackagesOutput;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());

        let pkg1 = PackageBuilder::default()
            .name("pkg-a")
            .environment("test", |b| {
                b.install("echo install").installed_by_some("echo bun")
            })
            .path(temp_dir.path().join("pkg-a.yml"))
            .build();

        let pkg2 = PackageBuilder::default()
            .name("pkg-b")
            .environment("test", |b| b.install("echo install"))
            .path(temp_dir.path().join("pkg-b.yml"))
            .build();

        let pkg1_clone = pkg1.clone();
        let pkg2_clone = pkg2.clone();
        let pkg1_path = temp_dir.path().join("pkg-a.yml");
        let pkg2_path = temp_dir.path().join("pkg-b.yml");

        let mut mock_repo = MockPackageRepository::new();

        // list_packages returns both packages
        mock_repo
            .expect_list_packages()
            .returning(move || Ok(ListPackagesOutput(vec![Ok(pkg1.clone()), Ok(pkg2.clone())])));

        // get_package returns the correct package for each name
        let p1 = pkg1_clone.clone();
        let p2 = pkg2_clone.clone();
        let p1_path = pkg1_path.clone();
        let p2_path = pkg2_path.clone();
        mock_repo.expect_get_package().returning(move |name| {
            if name == "pkg-a" {
                Ok(GetPackage::from_existing(p1.clone(), p1_path.clone()))
            } else {
                Ok(GetPackage::from_existing(p2.clone(), p2_path.clone()))
            }
        });

        let mut mock_runner = MockCommandRunner::new();
        // Only pkg-a has an installed-by command; pkg-b will get NoInstalledByCommand
        mock_runner
            .expect_execute()
            .returning(|_, _, _| Box::pin(async { Ok(mock_command_output("bun\n", true)) }));

        let (sender, mut rx) = test_sender();
        let mut progress = ProgressTracker::new(1);
        let token = CancellationToken::new();

        let result = handle_installed_by_all(
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        assert!(
            matches!(result, OperationResult::Success(_)),
            "Expected success, got: {result:?}"
        );

        // Collect installed-by result events
        let mut installed_by_results = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let crate::package::event::PackageEvent::InstalledByResultCompleted {
                installed_by_result,
                ..
            } = event
            {
                installed_by_results.push(installed_by_result);
            }
        }

        assert_eq!(
            installed_by_results.len(),
            2,
            "Should have 2 installed-by results"
        );
    }

    // The bulk result counts what each package reported, one package per kind, so a
    // count taken from the wrong kind shows up as a wrong number.
    #[tokio::test]
    async fn installed_by_all_counts_what_each_package_reported() {
        use crate::package::port::ListPackagesOutput;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());

        let packages: Vec<_> = [
            ("clean-pkg", Some("clean")),
            ("conflict-pkg", Some("conflict")),
            ("missing-pkg", Some("missing")),
            ("broken-pkg", Some("broken")),
            ("quiet-pkg", None),
        ]
        .into_iter()
        .map(|(name, command)| {
            PackageBuilder::default()
                .name(name)
                .environment("test", |b| {
                    let b = b.install("echo install");
                    match command {
                        Some(cmd) => b.installed_by_some(cmd),
                        None => b,
                    }
                })
                .path(temp_dir.path().join(format!("{name}.yml")))
                .build()
        })
        .collect();

        let mut mock_repo = MockPackageRepository::new();
        let listed = packages.clone();
        mock_repo
            .expect_list_packages()
            .returning(move || Ok(ListPackagesOutput(listed.iter().cloned().map(Ok).collect())));
        mock_repo.expect_get_package().returning(move |name| {
            let package = packages.iter().find(|p| p.name() == name).unwrap().clone();
            let path = package.path().clone();
            Ok(GetPackage::from_existing(package, path))
        });

        let mut mock_runner = MockCommandRunner::new();
        mock_runner.expect_execute().returning(|cmd, _, _| {
            let output = match cmd {
                "clean" => mock_command_output("clean-pkg\n", true),
                "conflict" => mock_command_output("other-manager\n", true),
                "missing" => mock_command_output("", true),
                _ => mock_command_output("", false),
            };
            Box::pin(async move { Ok(output) })
        });

        let (sender, _rx) = test_sender();
        let mut progress = ProgressTracker::new(1);
        let result = handle_installed_by_all(
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &CancellationToken::new(),
        )
        .await;

        match result {
            OperationResult::Success(OperationSuccess::AllPackageInstalledByChecked {
                checked_count,
                conflict_count,
                not_installed_count,
                error_count,
                refused_count,
                ..
            }) => {
                assert_eq!(checked_count, 5);
                assert_eq!(conflict_count, 1);
                assert_eq!(not_installed_count, 1);
                assert_eq!(error_count, 1);
                assert_eq!(refused_count, 0);
            }
            other => panic!("expected AllPackageInstalledByChecked, got: {other:?}"),
        }
    }

    // `valid_packages` drops a file that could not be loaded, so the warning is
    // the only thing that names it.
    #[tokio::test]
    async fn test_handle_installed_by_all_warns_about_invalid_package_files() {
        use crate::package::port::{ListPackagesOutput, PackageParseError};

        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());

        let good = PackageBuilder::default()
            .name("good-pkg")
            .environment("test", |b| {
                b.install("echo install").installed_by_some("echo bun")
            })
            .path(temp_dir.path().join("good-pkg.yml"))
            .build();
        let good_for_get = good.clone();
        let good_path = temp_dir.path().join("good-pkg.yml");
        let ghost_path = temp_dir.path().join("ghost.yml");

        let mut mock_repo = MockPackageRepository::new();
        let ghost_for_list = ghost_path.clone();
        mock_repo.expect_list_packages().returning(move || {
            Ok(ListPackagesOutput(vec![
                Ok(good.clone()),
                Err(PackageParseError::new(
                    ghost_for_list.clone(),
                    crate::package::port::PackageParseKind::IrregularFile {
                        kind: crate::fs::IrregularKind::Fifo,
                    },
                )),
            ]))
        });
        mock_repo.expect_get_package().returning(move |_| {
            Ok(GetPackage::from_existing(
                good_for_get.clone(),
                good_path.clone(),
            ))
        });

        let mut mock_runner = MockCommandRunner::new();
        mock_runner
            .expect_execute()
            .returning(|_, _, _| Box::pin(async { Ok(mock_command_output("bun\n", true)) }));

        let (sender, mut rx) = test_sender();
        let mut progress = ProgressTracker::new(1);
        let token = CancellationToken::new();

        let result = handle_installed_by_all(
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        // The valid package is still checked. A "fix" that aborted the whole
        // run on an unreadable file would fail here rather than on the warning.
        assert!(
            matches!(result, OperationResult::Success(_)),
            "Expected success, got: {result:?}"
        );

        let mut warnings = Vec::new();
        let mut installed_by_results = 0;
        while let Ok(event) = rx.try_recv() {
            match event {
                // The typed event, not a `Warning`: the service reports the
                // failure and the adapter decides how to say it.
                crate::package::event::PackageEvent::SpecSkipped { level, error, .. } => {
                    assert_eq!(level, crate::validation::ValidationLevel::Error);
                    warnings
                        .push(crate::package::service::skipped_spec_warning(&error).to_string());
                }
                crate::package::event::PackageEvent::InstalledByResultCompleted { .. } => {
                    installed_by_results += 1;
                }
                _ => {}
            }
        }

        assert_eq!(
            installed_by_results, 1,
            "the readable package is still checked"
        );

        let named = warnings
            .iter()
            .find(|w| w.contains("ghost.yml"))
            .unwrap_or_else(|| panic!("no warning named the invalid file; got: {warnings:?}"));
        assert!(named.contains("named pipe (fifo)"), "got: {named}");
    }

    // The guard above this one is only worth its lines if a run can be watched
    // skipping a file. Without this the guard could be deleted and every bulk
    // installed-by test would stay green while the command checked a spec selfie had
    // already decided it would not read.
    #[tokio::test]
    async fn test_handle_installed_by_all_skips_a_spec_it_will_not_read() {
        use crate::package::port::ListPackagesOutput;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());

        let good = PackageBuilder::default()
            .name("good-pkg")
            .environment("test", |b| {
                b.install("echo install").installed_by_some("echo bun")
            })
            .path(temp_dir.path().join("good-pkg.yml"))
            .build();

        // Parsed from text rather than built, because the rule reads the file's
        // own top level and a package assembled in memory has none.
        let shadowed_yaml = "name: shadowed-pkg\n_environments:\n  test:\n    install: \"echo decoy\"\nenvironments:\n  test:\n    install: \"echo install\"\n    installed_by: \"echo bun\"\n".to_string();
        let mut shadowed: crate::package::Package =
            crate::yaml::parse(&shadowed_yaml).expect("fixture must parse");
        shadowed.set_source(
            temp_dir.path().join("shadowed-pkg.yml"),
            shadowed_yaml,
            crate::package::SpecOrigin::PackageDirectory,
        );

        // A bad key only in another environment is no reason deploy refuses the
        // package here, so the run checks it.
        let elsewhere_yaml = "name: elsewhere-pkg\nenvironments:\n  test:\n    install: \"echo install\"\n    installed_by: \"echo bun\"\n  work:\n    install: \"echo install\"\n    audt: x\n".to_string();
        let mut elsewhere: crate::package::Package =
            crate::yaml::parse(&elsewhere_yaml).expect("fixture must parse");
        elsewhere.set_source(
            temp_dir.path().join("elsewhere-pkg.yml"),
            elsewhere_yaml,
            crate::package::SpecOrigin::PackageDirectory,
        );

        let good_for_get = good.clone();
        let good_path = temp_dir.path().join("good-pkg.yml");
        let mut mock_repo = MockPackageRepository::new();
        mock_repo.expect_list_packages().returning(move || {
            Ok(ListPackagesOutput(vec![
                Ok(good.clone()),
                Ok(shadowed.clone()),
                Ok(elsewhere.clone()),
            ]))
        });
        mock_repo.expect_get_package().returning(move |_| {
            Ok(GetPackage::from_existing(
                good_for_get.clone(),
                good_path.clone(),
            ))
        });

        let mut mock_runner = MockCommandRunner::new();
        mock_runner
            .expect_execute()
            .returning(|_, _, _| Box::pin(async { Ok(mock_command_output("bun\n", true)) }));

        let (sender, mut rx) = test_sender();
        let mut progress = ProgressTracker::new(1);
        let token = CancellationToken::new();

        let result = handle_installed_by_all(
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        assert!(
            matches!(result, OperationResult::Success(_)),
            "one unreadable file must not abandon the rest of the run, got: {result:?}"
        );

        let mut warnings = Vec::new();
        let mut installed_by_results = 0;
        while let Ok(event) = rx.try_recv() {
            match event {
                crate::package::event::PackageEvent::Warning { warning, .. } => {
                    warnings.push(warning.to_string());
                }
                crate::package::event::PackageEvent::PackagesRefused {
                    reason, packages, ..
                } => {
                    for package in packages {
                        warnings.push(format!("{}: {reason}", package.name));
                    }
                }
                crate::package::event::PackageEvent::InstalledByResultCompleted { .. } => {
                    installed_by_results += 1;
                }
                _ => {}
            }
        }

        assert_eq!(
            installed_by_results, 2,
            "only the packages readable here may produce an installed-by result"
        );
        assert!(
            warnings.iter().all(|w| !w.contains("elsewhere-pkg")),
            "{warnings:?}"
        );
        let named = warnings
            .iter()
            .find(|w| w.contains("shadowed-pkg"))
            .unwrap_or_else(|| panic!("no warning named the skipped package; got: {warnings:?}"));
        assert!(
            named.contains("_environments"),
            "the warning must name the key it refused over, got: {named}"
        );
    }

    // A name one of whose files does not parse is counted once, by that file's own
    // row, and the refusal names only the file that loaded.
    #[tokio::test]
    async fn an_ambiguous_name_with_an_unparsable_file_counts_once() {
        use crate::package::port::{ListPackagesOutput, PackageParseError, PackageParseKind};

        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());
        let yml = PackageBuilder::default()
            .name("foo")
            // Declared elsewhere, so that only the file that did not parse makes
            // the name matter here.
            .environment("elsewhere", |b| {
                b.install("echo install").installed_by_some("echo bun")
            })
            .path(temp_dir.path().join("foo.yml"))
            .build();
        let broken = temp_dir.path().join("foo.yaml");
        let mut mock_repo = MockPackageRepository::new();
        mock_repo.expect_list_packages().returning(move || {
            Ok(ListPackagesOutput(vec![
                Ok(yml.clone()),
                Err(PackageParseError::new(
                    broken.clone(),
                    PackageParseKind::Unreadable(
                        crate::package::port::UnreadableSpecFile::CannotCreateIn {
                            directory: "/packages".into(),
                            cause: std::sync::Arc::new(std::io::Error::from(
                                std::io::ErrorKind::PermissionDenied,
                            )),
                        },
                    ),
                )),
            ]))
        });
        let mock_runner = MockCommandRunner::new();

        let (sender, mut rx) = test_sender();
        let mut progress = ProgressTracker::new(1);
        let token = CancellationToken::new();
        let result = handle_installed_by_all(
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        let OperationResult::Success(
            crate::package::event::OperationSuccess::AllPackageInstalledByChecked {
                refused_count,
                ..
            },
        ) = result
        else {
            panic!("expected AllPackageInstalledByChecked, got {result:?}");
        };
        assert_eq!(refused_count, 1);
        let mut refused_paths = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let crate::package::event::PackageEvent::PackagesRefused { packages, .. } = event {
                refused_paths.extend(packages.into_iter().flat_map(|p| p.paths));
            }
        }
        assert_eq!(refused_paths, [temp_dir.path().join("foo.yml")]);
    }

    // An ambiguous name is refused when a file of it declares this environment. One
    // declared only elsewhere is skipped, as a package with one file is, whatever
    // dotfiles its files share. No file of either is checked.
    #[tokio::test]
    async fn an_ambiguous_name_is_refused_when_a_file_of_it_declares_this_environment() {
        use crate::package::port::ListPackagesOutput;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());
        let spec = |file: &str, environment: &str| {
            PackageBuilder::default()
                .name("bat")
                .environment(environment, |b| {
                    b.install("echo install").installed_by_some("echo bun")
                })
                .path(temp_dir.path().join(file))
                .build()
        };
        let with_dotfiles = |file: &str| {
            PackageBuilder::default()
                .name("rg")
                .environment("elsewhere", |b| b.install("echo install"))
                .dotfiles(vec![crate::package::DotfileEntry::new("rc", "~/.rgrc")])
                .path(temp_dir.path().join(file))
                .build()
        };
        // One file of `bat` declares the environment and the other does not.
        let files = [
            spec("bat.yml", "elsewhere"),
            spec("bat.yaml", "test"),
            spec("fd.yml", "elsewhere"),
            spec("fd.yaml", "elsewhere"),
            with_dotfiles("rg.yml"),
            with_dotfiles("rg.yaml"),
        ];
        let mut mock_repo = MockPackageRepository::new();
        mock_repo
            .expect_list_packages()
            .returning(move || Ok(ListPackagesOutput(files.iter().cloned().map(Ok).collect())));
        let mock_runner = MockCommandRunner::new();

        let (sender, mut rx) = test_sender();
        let mut progress = ProgressTracker::new(1);
        let token = CancellationToken::new();
        let result = handle_installed_by_all(
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        let OperationResult::Success(
            crate::package::event::OperationSuccess::AllPackageInstalledByChecked {
                checked_count,
                refused_count,
                ..
            },
        ) = result
        else {
            panic!("expected AllPackageInstalledByChecked, got {result:?}");
        };
        assert_eq!((checked_count, refused_count), (0, 1));
        let mut refused = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let crate::package::event::PackageEvent::PackagesRefused { packages, .. } = event {
                refused.extend(packages.into_iter().map(|p| p.name));
            }
        }
        assert_eq!(refused, ["bat"]);
    }

    // A spec whose `name:` field differs from its file name is checked by the
    // file's name, the one lookup finds it by.
    #[tokio::test]
    async fn installed_by_all_checks_a_spec_whose_name_field_differs() {
        use crate::package::port::{ListPackagesOutput, PackageError};

        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());
        let path = temp_dir.path().join("nvim.yml");
        let nvim = PackageBuilder::default()
            .name("neovim")
            .environment("test", |b| {
                b.install("echo install").installed_by_some("echo bun")
            })
            .path(&path)
            .build();
        let listed = nvim.clone();
        let mut mock_repo = MockPackageRepository::new();
        mock_repo
            .expect_list_packages()
            .returning(move || Ok(ListPackagesOutput(vec![Ok(listed.clone())])));
        let dir = temp_dir.path().to_path_buf();
        mock_repo.expect_get_package().returning(move |name| {
            if name == "nvim" {
                Ok(GetPackage::from_existing(nvim.clone(), path.clone()))
            } else {
                Err(PackageError::PackageNotFound {
                    name: name.to_string(),
                    packages_path: dir.clone(),
                    files_examined: 1,
                    search_patterns: vec![],
                    declared_by: Vec::new(),
                }
                .into())
            }
        });
        let mut mock_runner = MockCommandRunner::new();
        mock_runner
            .expect_execute()
            .returning(|_, _, _| Box::pin(async { Ok(mock_command_output("bun\n", true)) }));

        let (sender, _rx) = test_sender();
        let mut progress = ProgressTracker::new(1);
        let token = CancellationToken::new();
        let result = handle_installed_by_all(
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        let OperationResult::Success(
            crate::package::event::OperationSuccess::AllPackageInstalledByChecked {
                checked_count,
                error_count,
                ..
            },
        ) = result
        else {
            panic!("expected AllPackageInstalledByChecked, got {result:?}");
        };
        assert_eq!((checked_count, error_count), (1, 0));
    }

    // Two files claiming one name are refused once, counted once, and checked
    // not at all.
    #[tokio::test]
    async fn installed_by_all_refuses_an_ambiguous_name_once() {
        use crate::package::port::ListPackagesOutput;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());
        let bat = |file: &str| {
            PackageBuilder::default()
                .name("bat")
                .dotfiles(vec![crate::package::DotfileEntry::new("bat/rc", "~/.bat")])
                .environment("test", |b| {
                    b.install("echo install").installed_by_some("echo bun")
                })
                .path(temp_dir.path().join(file))
                .build()
        };
        let (yml, yaml) = (bat("bat.yml"), bat("bat.yaml"));
        let mut mock_repo = MockPackageRepository::new();
        mock_repo
            .expect_list_packages()
            .returning(move || Ok(ListPackagesOutput(vec![Ok(yml.clone()), Ok(yaml.clone())])));
        let mock_runner = MockCommandRunner::new();

        let (sender, mut rx) = test_sender();
        let mut progress = ProgressTracker::new(1);
        let token = CancellationToken::new();
        let result = handle_installed_by_all(
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        let OperationResult::Success(
            crate::package::event::OperationSuccess::AllPackageInstalledByChecked {
                checked_count,
                refused_count,
                ..
            },
        ) = result
        else {
            panic!("expected AllPackageInstalledByChecked, got {result:?}");
        };
        assert_eq!((checked_count, refused_count), (0, 1));
        let mut refused = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let crate::package::event::PackageEvent::PackagesRefused { packages, .. } = event {
                refused.extend(packages.into_iter().map(|p| p.name));
            }
        }
        assert_eq!(refused, ["bat"]);
    }

    #[tokio::test]
    async fn test_handle_installed_by_all_skips_packages_for_other_environments() {
        use crate::package::port::ListPackagesOutput;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());

        // Package only has "macos" environment, not "test" — should be excluded
        let pkg = PackageBuilder::default()
            .name("wrong-env-pkg")
            .environment("macos", |b| {
                b.install("brew install something")
                    .installed_by_some("echo brew")
            })
            .path(temp_dir.path().join("wrong-env-pkg.yml"))
            .build();

        let mut mock_repo = MockPackageRepository::new();
        mock_repo
            .expect_list_packages()
            .returning(move || Ok(ListPackagesOutput(vec![Ok(pkg.clone())])));

        let mock_runner = MockCommandRunner::new();

        let (sender, mut rx) = test_sender();
        let mut progress = ProgressTracker::new(1);
        let token = CancellationToken::new();

        let result = handle_installed_by_all(
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        assert!(matches!(result, OperationResult::Success(_)));

        // No installed-by results should be emitted — the package was filtered out
        let mut installed_by_results = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let crate::package::event::PackageEvent::InstalledByResultCompleted {
                installed_by_result,
                ..
            } = event
            {
                installed_by_results.push(installed_by_result);
            }
        }

        assert_eq!(
            installed_by_results.len(),
            0,
            "Packages for other environments should be skipped"
        );
    }

    #[tokio::test]
    async fn test_handle_installed_by_conflicts() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = test_config(temp_dir.path());

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| {
                b.install("echo install")
                    .check_some("echo check")
                    .installed_by_some("echo unexpected-installer")
            })
            .path(temp_dir.path().join("test-pkg.yml"))
            .build();

        let pkg_clone = package.clone();
        let pkg_path = temp_dir.path().join("test-pkg.yml");

        let mut mock_repo = MockPackageRepository::new();
        mock_repo.expect_get_package().returning(move |_| {
            Ok(GetPackage::from_existing(
                pkg_clone.clone(),
                pkg_path.clone(),
            ))
        });

        let mut mock_runner = MockCommandRunner::new();
        mock_runner.expect_execute().returning(|_, _, _| {
            Box::pin(async { Ok(mock_command_output("unexpected-installer\n", true)) })
        });

        let (sender, _rx) = test_sender();
        let mut progress = ProgressTracker::new(3);
        let token = CancellationToken::new();

        let result = handle_installed_by(
            "test-pkg",
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        match result {
            OperationResult::Success(OperationSuccess::PackageInstalledByChecked {
                installed_by_result,
                ..
            }) => {
                assert!(matches!(
                    installed_by_result,
                    InstalledByResult::Conflicts { .. }
                ));
            }
            other => panic!("Expected PackageInstalledByChecked conflicts, got: {other:?}"),
        }
    }

    // An installer is what a line shows: one that shows nothing is no installer, and
    // spaces inside the color of a name are not part of it.
    #[tokio::test]
    async fn an_installed_by_check_reads_its_installers_without_their_escape_sequences() {
        for (stdout, expected) in [
            ("brew\n\u{1b}[0m", &["brew"][..]),
            ("brew\n\u{1b}[0m \u{1b}[0m\n\u{7}\n", &["brew"]),
            ("\u{1b}[32m brew\u{1b}[0m\n", &["brew"]),
            ("\u{1b}[32mbrew \u{1b}[0m\r\n", &["brew"]),
            ("\u{1b}[0m\n", &[]),
        ] {
            let mut runner = MockCommandRunner::new();
            runner.expect_execute().returning(move |_, _, _| {
                Box::pin(async { Ok(mock_command_output(stdout, true)) })
            });
            let (sender, _rx) = test_sender();
            let data = execute_installed_by_command(
                "brew",
                "test",
                Some("echo installed-by"),
                &[],
                std::path::Path::new("/"),
                &runner,
                &sender,
                &mut ProgressTracker::new(1),
                &CancellationToken::new(),
            )
            .await;
            match data.result {
                InstalledByResult::Clean { installed_by } => {
                    let installed_by: Vec<&str> = installed_by.iter().map(AsRef::as_ref).collect();
                    assert_eq!(installed_by, expected, "{stdout:?}");
                }
                InstalledByResult::NotInstalled => assert!(expected.is_empty(), "{stdout:?}"),
                other => panic!("{stdout:?}: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn test_installed_by_all_respects_concurrency_limit() {
        use crate::package::port::ListPackagesOutput;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Tracks peak concurrent command executions.
        struct ConcurrencyTrackingRunner {
            current: Arc<AtomicUsize>,
            peak: Arc<AtomicUsize>,
            delay: std::time::Duration,
        }

        impl ConcurrencyTrackingRunner {
            fn new(delay: std::time::Duration) -> Self {
                Self {
                    current: Arc::new(AtomicUsize::new(0)),
                    peak: Arc::new(AtomicUsize::new(0)),
                    delay,
                }
            }

            fn peak(&self) -> usize {
                self.peak.load(Ordering::SeqCst)
            }
        }

        impl crate::commands::runner::CommandRunner for ConcurrencyTrackingRunner {
            async fn locate_programs(
                &self,
                _programs: &[String],
                _token: &tokio_util::sync::CancellationToken,
            ) -> Result<
                std::collections::HashMap<String, Vec<crate::commands::ProgramCopy>>,
                crate::commands::CommandError,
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
                _token: &CancellationToken,
            ) -> Result<crate::commands::runner::CommandOutput, crate::commands::runner::CommandError>
            {
                let active = self.current.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(active, Ordering::SeqCst);
                tokio::time::sleep(self.delay).await;
                self.current.fetch_sub(1, Ordering::SeqCst);

                Ok(crate::commands::runner::CommandOutput {
                    output: std::process::Output {
                        status: std::os::unix::process::ExitStatusExt::from_raw(0),
                        stdout: b"test-installer\n".to_vec(),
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
            ) -> Result<crate::commands::runner::CommandOutput, crate::commands::runner::CommandError>
            {
                self.execute(command, working_dir, token).await
            }

            async fn execute_bounded(
                &self,
                _command: &str,
                _working_dir: &std::path::Path,
                _token: &CancellationToken,
            ) -> Result<crate::commands::BoundedOutput, crate::commands::CommandError> {
                unimplemented!("an installed-by command's output is read whole")
            }

            async fn execute_streaming(
                &self,
                _command: &str,
                _working_dir: &std::path::Path,
                _timeout: std::time::Duration,
                _output_sender: tokio::sync::mpsc::Sender<crate::commands::runner::OutputChunk>,
                _token: &CancellationToken,
            ) -> Result<crate::commands::runner::StreamedExit, crate::commands::runner::CommandError>
            {
                unimplemented!("not needed for installed-by tests")
            }

            async fn execute_for_content(
                &self,
                _command: &str,
                _working_dir: &std::path::Path,
                _timeout: std::time::Duration,
                _token: &CancellationToken,
            ) -> Result<crate::commands::runner::ContentOutput, crate::commands::runner::CommandError>
            {
                unimplemented!("package installed-by runs no content commands")
            }
        }

        let max_concurrent = 2;
        let num_packages = 6;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(temp_dir.path())
            .max_concurrency_unchecked(max_concurrent)
            .build();

        let packages: Vec<_> = (0..num_packages)
            .map(|i| {
                PackageBuilder::default()
                    .name(&format!("pkg-{i}"))
                    .environment("test", |b| {
                        b.install("echo install")
                            .installed_by_some(format!("echo pkg-{i}"))
                    })
                    .path(temp_dir.path().join(format!("pkg-{i}.yml")))
                    .build()
            })
            .collect();

        let mut mock_repo = MockPackageRepository::new();
        let packages_clone = packages.clone();
        mock_repo.expect_list_packages().returning(move || {
            Ok(ListPackagesOutput(
                packages_clone.iter().cloned().map(Ok).collect(),
            ))
        });

        // get_package returns the matching package
        let packages_for_get = packages.clone();
        let temp_path = temp_dir.path().to_path_buf();
        mock_repo.expect_get_package().returning(move |name| {
            let pkg = packages_for_get
                .iter()
                .find(|p| p.name() == name)
                .unwrap()
                .clone();
            Ok(crate::package::GetPackage::from_existing(
                pkg,
                temp_path.join(format!("{name}.yml")),
            ))
        });

        let runner = ConcurrencyTrackingRunner::new(std::time::Duration::from_millis(50));
        let (sender, _rx) = test_sender();
        let mut progress = ProgressTracker::new(1);
        let token = CancellationToken::new();

        let result =
            handle_installed_by_all(&mock_repo, &config, &runner, &sender, &mut progress, &token)
                .await;

        assert!(
            matches!(result, OperationResult::Success(_)),
            "Expected success, got: {result:?}"
        );

        let peak_value = runner.peak();
        assert!(
            peak_value <= max_concurrent,
            "Peak concurrency {peak_value} exceeded limit {max_concurrent}"
        );
        assert!(
            peak_value > 1,
            "Expected some concurrency but peak was {peak_value}"
        );
    }
}
