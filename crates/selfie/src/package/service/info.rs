//!
//! Helpers for spec info and package status operations.
//!
//! `handle_spec_info` — loads the package definition and emits `PackageInfoLoaded` (no runtime
//! commands).
//!
//! `handle_status` — loads the package and checks installation status for the current environment.
//!

use std::path::Path;

use tokio_util::sync::CancellationToken;

use crate::{
    commands::runner::CommandRunner,
    config::SelfieConfig,
    package::{
        event::{
            CheckResult, DependencyStatus, EnvironmentStatus, EnvironmentStatusData, EventSender,
            Gap, OperationResult, OperationSuccess, PackageInfoData, ScopedDotfile, StepEnding,
            UnknownStatus,
        },
        git::GitStatusProvider,
        installer::Located,
        port::PackageRepository,
        service::ProgressTracker,
    },
    parts::{Message, Parts},
};

// A repository's home directory, asked as `HomeDir` asks for one.
pub(super) struct RepoHome<'a, R>(pub(super) &'a R);

impl<R: PackageRepository> crate::fs::target::HomeDir for RepoHome<'_, R> {
    fn home(&self) -> Result<std::path::PathBuf, crate::fs::filesystem::FileSystemError> {
        self.0.home_directory()
    }
}

/// Spec-only info: load package definition and emit `PackageInfoLoaded`.
/// Does NOT execute any commands or check installation status.
pub(super) async fn handle_spec_info<PR, G>(
    package_name: &str,
    repo: &PR,
    config: &SelfieConfig,
    git: &G,
    sender: &EventSender,
    progress: &mut ProgressTracker,
) -> OperationResult
where
    PR: PackageRepository,
    G: GitStatusProvider,
{
    // Step 1: Fetch package
    progress.next(sender, "Loading package definition").await;

    let package_blob = match repo.get_package(package_name) {
        Ok(pkg) => {
            sender
                .send_debug(format!("Successfully loaded package: {package_name}"))
                .await;
            pkg
        }
        Err(err) => {
            return OperationResult::Failure(
                crate::package::port::with_name_hint(repo, err).into(),
            );
        }
    };

    // Step 2: Send package information data
    progress.next(sender, "Gathering package information").await;

    // Look up git status for the package file
    let file_git_status = match git.status_for_directory(config.package_directory()) {
        Ok(dir_status) => Some(dir_status.status_for_file(package_blob.package.path())),
        Err(e) => {
            sender.send_warning(git_status_unavailable(&e)).await;
            None
        }
    };

    // The rule every other command asks: what deploy would say about this spec
    // here. A refused spec is still described, since its name and description
    // came through, but what the key may be hiding is left out rather than shown
    // as the file's, and deploy would run none of its commands.
    let package = &package_blob.package;
    let refusal = package.spec_refusal(config.environment());
    let (environments, dotfiles, deploy_commands, refusal_elsewhere) = if refusal.is_some() {
        (Vec::new(), Vec::new(), 0, None)
    } else {
        (
            package.environment_names_listed(config.environment()),
            package
                .dotfiles_for_listing(config.environment())
                .into_iter()
                .map(|(scope, entry)| ScopedDotfile {
                    environment: scope.map(str::to_string),
                    entry: entry.clone(),
                    refused: scope.is_some_and(|environment| package.is_refused(environment)),
                })
                .collect(),
            // The current environment's effective set, overrides replacing the
            // shared entries they target, against the home deploy uses, since that
            // is what a run deploys.
            package
                .dotfiles_for_environment(&RepoHome(repo), config.environment())
                .iter()
                .map(crate::package::DotfileEntry::command_count)
                .sum(),
            package
                .untrusted_keys_refusal()
                .map(|reason| crate::parts::Message::of(&reason)),
        )
    };

    let package_info = PackageInfoData {
        name: package_blob.package.name().to_string(),
        description: package_blob
            .package
            .description()
            .map(std::string::ToString::to_string),
        homepage: package_blob
            .package
            .homepage()
            .map(std::string::ToString::to_string),
        environments,
        current_environment: config.environment().to_string(),
        git_status: file_git_status,
        refusal: refusal.map(|reason| crate::parts::Message::of(&reason)),
        refusal_elsewhere,
        dotfiles,
        deploy_commands,
    };

    sender.send_package_info(package_info).await;

    sender
        .send_debug(format!("Spec info retrieved for: {package_name}"))
        .await;

    OperationResult::Success(OperationSuccess::spec_info_retrieved(
        package_name.to_string(),
        config.environment().to_string(),
        (progress.current_step(), progress.total_steps()).into(),
    ))
}

/// Runtime status: load package and check installation status for the current environment.
pub(super) async fn handle_status<PR, CR>(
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
    // Step 1: Fetch package
    progress.next(sender, "Loading package definition").await;

    let package_blob = match repo.get_package(package_name) {
        Ok(pkg) => {
            sender
                .send_debug(format!("Successfully loaded package: {package_name}"))
                .await;
            pkg
        }
        Err(err) => {
            return OperationResult::Failure(
                crate::package::port::with_name_hint(repo, err).into(),
            );
        }
    };

    let current_env = config.environment();
    if let Some(failure) =
        super::steps::refuse_unreadable_spec(package_name, &package_blob, current_env)
    {
        return failure;
    }

    // Step 2: Check installation status for the current environment. The
    // dependencies and recommends are looked up first, so the step is marked
    // waiting only when a check command will actually run, and names whose.
    let env_config = package_blob.package.environments().get(current_env);
    let looked_up = env_config.map(|env| {
        (
            look_up_dependencies(env.dependencies(), current_env, repo),
            look_up_dependencies(env.recommends(), current_env, repo),
        )
    });
    let mut checked: Vec<&str> = Vec::new();
    if env_config.is_some_and(|env| env.check().is_some()) {
        checked.push(package_name);
    }
    if let Some((dependencies, recommends)) = &looked_up {
        for (name, lookup) in dependencies.iter().chain(recommends) {
            if matches!(lookup, DependencyLookup::Check(_)) && !checked.contains(&name.as_str()) {
                checked.push(name);
            }
        }
    }
    let step = if env_config.is_none() {
        progress.next(sender, "Checking installation status").await;
        None
    } else if checked.is_empty() {
        // Reading the login shell's `PATH` runs a command even with no check to
        // run.
        let label = "Looking for installed programs";
        Some(progress.next_waiting(sender, label).await)
    } else {
        Some(progress.next_waiting(sender, checks_label(&checked)).await)
    };

    // The package and each dependency selfie did not answer for. Recommends are
    // never covered.
    let gaps = if let (Some(env_config), Some((dependencies, recommends))) = (env_config, looked_up)
    {
        let package_dir = config.package_directory();
        let programs = package_blob.package.programs();
        let (status, located) = futures::join!(
            get_installation_status(
                package_name,
                current_env,
                env_config,
                package_dir,
                command_runner,
                token,
            ),
            Located::find(command_runner, &programs, token),
        );
        let installed_by = located.judge(&programs, env_config.install());
        let max_concurrent = config.max_concurrency().get();
        let dependency_statuses = check_dependency_statuses(
            dependencies,
            current_env,
            package_dir,
            command_runner,
            token,
            max_concurrent,
        )
        .await;
        let recommend_statuses = check_dependency_statuses(
            recommends,
            current_env,
            package_dir,
            command_runner,
            token,
            max_concurrent,
        )
        .await;

        // Ended before the status is sent, so a consumer closes the step
        // before it shows the answer.
        if let Some(step) = step {
            let ending = if token.is_cancelled() {
                StepEnding::Canceled
            } else {
                StepEnding::Succeeded
            };
            sender.send_step_ended(step, ending).await;
        }

        let gaps = Gap::one_per_package(
            status.gap(package_name).into_iter().chain(
                dependency_statuses
                    .iter()
                    .filter_map(|dependency| dependency.status.gap(&dependency.name)),
            ),
        );

        let environment_status = EnvironmentStatusData {
            environment_name: current_env.to_string(),
            is_current: true,
            install_command: env_config.install().map(str::to_string),
            check_command: env_config.check().map(std::string::ToString::to_string),
            dependencies: env_config.dependencies().to_vec(),
            dependency_statuses,
            recommends: env_config.recommends().to_vec(),
            recommend_statuses,
            status,
            installed_by,
        };

        sender.send_environment_status(environment_status).await;
        gaps
    } else {
        sender
            .send_warning(Message::from(
                Parts::new()
                    .text("Package '")
                    .name(package_name)
                    .text("' has no configuration for environment '")
                    .name(current_env)
                    .text("'"),
            ))
            .await;
        Vec::new()
    };

    sender
        .send_debug(format!("Package status checked for: {package_name}"))
        .await;

    OperationResult::Success(OperationSuccess::package_status_checked(
        package_name.to_string(),
        config.environment().to_string(),
        gaps,
        (progress.current_step(), progress.total_steps()).into(),
    ))
}

/// The status step's label: the packages whose checks run, the first few by
/// name and the rest counted, so the line stays one terminal line long.
fn checks_label<'a>(checked: &[&'a str]) -> Parts<'a> {
    const NAMED: usize = 3;
    let commands = if checked.len() == 1 {
        "command"
    } else {
        "commands"
    };
    let names = Parts::joined(checked.iter().take(NAMED), ", ", |name| {
        Parts::new().name(*name)
    });
    let label = Parts::new()
        .text("Running the check ")
        .text(commands)
        .text(" for ")
        .append(names);
    match checked.len().saturating_sub(NAMED) {
        0 => label,
        more => label.text(" and ").word(more).text(" more"),
    }
}

/// What looking a dependency up found, before any command runs.
enum DependencyLookup {
    /// The dependency has a check command, still to run.
    Check(String),
    /// The dependency's status is known without running anything.
    Known(EnvironmentStatus),
}

/// Look each of `dependencies` up, in order, running nothing.
fn look_up_dependencies<PR: PackageRepository>(
    dependencies: &[String],
    current_env: &str,
    repo: &PR,
) -> Vec<(String, DependencyLookup)> {
    dependencies
        .iter()
        .map(|name| (name.clone(), look_up_dependency(name, current_env, repo)))
        .collect()
}

fn look_up_dependency<PR: PackageRepository>(
    dep_name: &str,
    current_env: &str,
    repo: &PR,
) -> DependencyLookup {
    let dep_package = match repo.get_package(dep_name) {
        Ok(pkg) => pkg,
        Err(err) => {
            let unknown = match err.into_lookup_failure() {
                Ok(failure) => UnknownStatus::LookupFailed(failure),
                Err(error) => UnknownStatus::Error(error),
            };
            return DependencyLookup::Known(EnvironmentStatus::Unknown(unknown));
        }
    };

    // The refusal is asked before the lookup below, which a shadowing key makes
    // miss or find a decoy.
    if let Some(reason) = dep_package.package.spec_refusal(current_env) {
        return DependencyLookup::Known(EnvironmentStatus::Unknown(UnknownStatus::Refused {
            kind: reason.kind(),
            reason: crate::parts::Message::of(&reason),
        }));
    }

    let Some(env_config) = dep_package.package.environments().get(current_env) else {
        return DependencyLookup::Known(EnvironmentStatus::Unknown(
            UnknownStatus::NotInEnvironment,
        ));
    };

    match env_config.check() {
        Some(command) => DependencyLookup::Check(command.to_string()),
        None => DependencyLookup::Known(EnvironmentStatus::from(&CheckResult::NoCheckCommand)),
    }
}

/// The status of each looked-up dependency, in the order given, running the
/// check commands at most `max_concurrent` at a time.
async fn check_dependency_statuses<CR: CommandRunner>(
    looked_up: Vec<(String, DependencyLookup)>,
    current_env: &str,
    package_dir: &Path,
    command_runner: &CR,
    token: &CancellationToken,
    max_concurrent: usize,
) -> Vec<DependencyStatus> {
    // Each lookup becomes its status in one pass, so every dependency has
    // exactly one. The semaphore bounds the commands alone, so a known status
    // never takes a slot a command could use. `join_all` answers in the order
    // it was given.
    let slots = tokio::sync::Semaphore::new(max_concurrent.max(1));
    let statuses = looked_up.into_iter().map(|(name, lookup)| {
        let slots = &slots;
        async move {
            let status = match lookup {
                DependencyLookup::Known(status) => status,
                DependencyLookup::Check(command) => {
                    let _slot = slots
                        .acquire()
                        .await
                        .expect("the semaphore is never closed");
                    let result = super::check::execute_check_command_quiet(
                        &name,
                        current_env,
                        Some(&command),
                        package_dir,
                        command_runner,
                        token,
                    )
                    .await;
                    EnvironmentStatus::from(&result.result)
                }
            };
            DependencyStatus { name, status }
        }
    });
    futures::future::join_all(statuses).await
}

async fn get_installation_status(
    package_name: &str,
    environment: &str,
    env_config: &crate::package::EnvironmentConfig,
    package_dir: &Path,
    command_runner: &impl CommandRunner,
    token: &CancellationToken,
) -> EnvironmentStatus {
    let check_cmd = env_config.check().map(str::to_string);
    let result = super::check::execute_check_command_quiet(
        package_name,
        environment,
        check_cmd.as_deref(),
        package_dir,
        command_runner,
        token,
    )
    .await;
    EnvironmentStatus::from(&result.result)
}

/// The warning that git's status of the package directory is unknown, for
/// `error`, with git's text a part of its own.
pub(super) fn git_status_unavailable(error: &crate::git::GitStatusError) -> Parts<'_> {
    use crate::parts::Composed as _;

    Parts::new()
        .text("Git status unavailable: ")
        .append(error.parts())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        commands::{BoundedOutput, CommandOutput, MockCommandRunner},
        config::SelfieConfigBuilder,
        package::{
            GetPackage, PackageBuilder,
            event::{PackageEvent, metadata::OperationType},
            git::{GitDirectoryStatus, GitFileStatus, GitStatusError, MockGitStatusProvider},
            port::{MockPackageRepository, PackageError},
        },
    };
    use std::collections::HashMap;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Output;
    use tokio::sync::mpsc;

    // A runner that finds no copy of any program.
    fn runner_finding_nothing() -> MockCommandRunner {
        let mut runner = MockCommandRunner::new();
        runner
            .expect_locate_programs()
            .returning(|_, _| Box::pin(async { Ok(HashMap::new()) }));
        runner
    }

    // The step's label names the first three packages and counts the rest, so it
    // stays one line however many dependencies a package has.
    #[test]
    fn the_status_step_names_three_checks_and_counts_the_rest() {
        let label = |checked: &[&str]| checks_label(checked).to_string();

        assert_eq!(label(&["a"]), "Running the check command for a");
        assert_eq!(
            label(&["a", "b", "c"]),
            "Running the check commands for a, b, c"
        );
        assert_eq!(
            label(&["a", "b", "c", "d", "e"]),
            "Running the check commands for a, b, c and 2 more"
        );
    }

    fn test_sender() -> (EventSender, mpsc::Receiver<PackageEvent>) {
        let (tx, rx) = mpsc::channel(256);
        let sender = EventSender::new_with_context(
            tx,
            OperationType::SpecInfo,
            "test-pkg".to_string(),
            "test".to_string(),
            crate::package::event::OperationContext::default(),
        );
        (sender, rx)
    }

    #[tokio::test]
    async fn test_spec_info_includes_git_status() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let pkg_path = temp_dir.path().join("test-pkg.yml");
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(temp_dir.path())
            .build();

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| b.install("echo install"))
            .path(&pkg_path)
            .build();

        let mut mock_repo = MockPackageRepository::new();
        mock_repo
            .expect_home_directory()
            .returning(|| Err(crate::fs::filesystem::FileSystemError::HomeDirNotFound));
        let package_clone = package.clone();
        mock_repo.expect_get_package().returning(move |_| {
            Ok(crate::package::GetPackage::from_existing(
                package_clone.clone(),
                pkg_path.clone(),
            ))
        });

        let mut mock_git = MockGitStatusProvider::new();
        let mut files = HashMap::new();
        files.insert(package.path().clone(), GitFileStatus::Modified);
        mock_git.expect_status_for_directory().returning(move |_| {
            Ok(GitDirectoryStatus {
                in_repo: true,
                files: files.clone(),
            })
        });

        let (sender, mut rx) = test_sender();
        let mut progress = ProgressTracker::new(2);

        let result = handle_spec_info(
            "test-pkg",
            &mock_repo,
            &config,
            &mock_git,
            &sender,
            &mut progress,
        )
        .await;

        assert!(matches!(result, OperationResult::Success(_)));

        drop(sender);
        let mut found_info = false;
        while let Some(event) = rx.recv().await {
            if let PackageEvent::PackageInfoLoaded { package_info, .. } = event {
                assert_eq!(package_info.git_status, Some(GitFileStatus::Modified));
                found_info = true;
            }
        }
        assert!(found_info, "Expected PackageInfoLoaded event");
    }

    // The count is deploy's, so it takes deploy's home: a shared `~/.c` and an
    // environment `/home/me/.c` are one entry on that home, and one command.
    #[tokio::test]
    async fn spec_info_counts_commands_against_the_real_home() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let pkg_path = temp_dir.path().join("creds.yml");
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(temp_dir.path())
            .build();
        let yaml = r#"
name: creds
dotfiles:
  - command: op read shared
    target: ~/.c
environments:
  test:
    install: echo i
    dotfiles:
      - command: op read test
        target: /home/me/.c
"#;
        let mut package: crate::package::Package = crate::yaml::parse(yaml).unwrap();
        package.set_source(
            pkg_path.clone(),
            yaml.to_string(),
            crate::package::SpecOrigin::PackageDirectory,
        );

        let mut mock_repo = MockPackageRepository::new();
        mock_repo
            .expect_home_directory()
            .returning(|| Ok(std::path::PathBuf::from("/home/me")));
        mock_repo.expect_get_package().returning(move |_| {
            Ok(crate::package::GetPackage::from_existing(
                package.clone(),
                pkg_path.clone(),
            ))
        });
        let mut mock_git = MockGitStatusProvider::new();
        mock_git.expect_status_for_directory().returning(|_| {
            Ok(GitDirectoryStatus {
                in_repo: false,
                files: HashMap::new(),
            })
        });

        let (sender, mut rx) = test_sender();
        let mut progress = ProgressTracker::new(2);
        handle_spec_info(
            "creds",
            &mock_repo,
            &config,
            &mock_git,
            &sender,
            &mut progress,
        )
        .await;

        drop(sender);
        let mut counted = None;
        while let Some(event) = rx.recv().await {
            if let PackageEvent::PackageInfoLoaded { package_info, .. } = event {
                counted = Some(package_info.deploy_commands);
            }
        }
        assert_eq!(counted, Some(1));
    }

    #[tokio::test]
    async fn test_spec_info_git_error_emits_warning_and_none() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let pkg_path = temp_dir.path().join("test-pkg.yml");
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(temp_dir.path())
            .build();

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| b.install("echo install"))
            .path(&pkg_path)
            .build();

        let mut mock_repo = MockPackageRepository::new();
        mock_repo
            .expect_home_directory()
            .returning(|| Err(crate::fs::filesystem::FileSystemError::HomeDirNotFound));
        let package_clone = package.clone();
        mock_repo.expect_get_package().returning(move |_| {
            Ok(crate::package::GetPackage::from_existing(
                package_clone.clone(),
                pkg_path.clone(),
            ))
        });

        let mut mock_git = MockGitStatusProvider::new();
        mock_git.expect_status_for_directory().returning(|_| {
            Err(GitStatusError::StatusError(
                crate::commands::BoundedText::of(&"simulated failure"),
            ))
        });

        let (sender, mut rx) = test_sender();
        let mut progress = ProgressTracker::new(2);

        let result = handle_spec_info(
            "test-pkg",
            &mock_repo,
            &config,
            &mock_git,
            &sender,
            &mut progress,
        )
        .await;

        assert!(matches!(result, OperationResult::Success(_)));

        drop(sender);
        let mut found_info = false;
        let mut found_warning = false;
        while let Some(event) = rx.recv().await {
            match event {
                PackageEvent::PackageInfoLoaded { package_info, .. } => {
                    assert_eq!(package_info.git_status, None);
                    found_info = true;
                }
                PackageEvent::Warning { warning, .. } => {
                    assert_eq!(
                        warning.to_string(),
                        "Git status unavailable: failed to query git status: simulated failure"
                    );
                    found_warning = true;
                }
                _ => {}
            }
        }
        assert!(found_info, "Expected PackageInfoLoaded event");
        assert!(found_warning, "Expected Warning event for git failure");
    }

    fn mock_command_output(success: bool) -> BoundedOutput {
        let exit_code = if success { 0 } else { 1 };
        BoundedOutput::from_output(&CommandOutput {
            output: Output {
                status: std::process::ExitStatus::from_raw(exit_code * 256),
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
            duration: std::time::Duration::from_millis(10),
        })
    }

    fn status_test_sender() -> (EventSender, mpsc::Receiver<PackageEvent>) {
        let (tx, rx) = mpsc::channel(256);
        let sender = EventSender::new_with_context(
            tx,
            OperationType::PackageStatus,
            "test-pkg".to_string(),
            "test".to_string(),
            crate::package::event::OperationContext::default(),
        );
        (sender, rx)
    }

    #[tokio::test]
    async fn test_status_checks_dependency_statuses() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let pkg_path = temp_dir.path().join("test-pkg.yml");
        let dep_path = temp_dir.path().join("dep-pkg.yml");
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(temp_dir.path())
            .build();

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| {
                b.install("echo install")
                    .check_some("echo check")
                    .dependencies(vec!["dep-pkg"])
            })
            .path(&pkg_path)
            .build();

        let dep_package = PackageBuilder::default()
            .name("dep-pkg")
            .environment("test", |b| {
                b.install("echo install-dep").check_some("echo check-dep")
            })
            .path(&dep_path)
            .build();

        let mut mock_repo = MockPackageRepository::new();
        let pkg_clone = package.clone();
        let dep_clone = dep_package.clone();
        mock_repo.expect_get_package().returning(move |name: &str| {
            if name == "test-pkg" {
                Ok(GetPackage::from_existing(
                    pkg_clone.clone(),
                    pkg_path.clone(),
                ))
            } else if name == "dep-pkg" {
                Ok(GetPackage::from_existing(
                    dep_clone.clone(),
                    dep_path.clone(),
                ))
            } else {
                Err(PackageError::PackageNotFound {
                    name: name.to_string(),
                    packages_path: temp_dir.path().to_path_buf(),
                    files_examined: 0,
                    search_patterns: vec![],
                    declared_by: Vec::new(),
                }
                .into())
            }
        });

        let mut mock_runner = runner_finding_nothing();
        mock_runner
            .expect_execute_bounded()
            .returning(|_, _, _| Box::pin(async { Ok(mock_command_output(true)) }));

        let (sender, mut rx) = status_test_sender();
        let mut progress = ProgressTracker::new(2);
        let token = CancellationToken::new();

        let result = handle_status(
            "test-pkg",
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        assert!(matches!(result, OperationResult::Success(_)));

        drop(sender);
        let mut found_env_status = false;
        while let Some(event) = rx.recv().await {
            if let PackageEvent::EnvironmentStatusChecked {
                environment_status, ..
            } = event
                && environment_status.is_current
            {
                assert_eq!(environment_status.dependency_statuses.len(), 1);
                assert_eq!(environment_status.dependency_statuses[0].name, "dep-pkg");
                assert!(matches!(
                    environment_status.dependency_statuses[0].status,
                    EnvironmentStatus::Installed
                ));
                found_env_status = true;
            }
        }
        assert!(found_env_status, "Expected EnvironmentStatusChecked event");
    }

    #[tokio::test]
    async fn test_status_dep_not_found() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let pkg_path = temp_dir.path().join("test-pkg.yml");
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(temp_dir.path())
            .build();

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| {
                b.install("echo install")
                    .check_some("echo check")
                    .dependencies(vec!["missing-dep"])
            })
            .path(&pkg_path)
            .build();

        let mut mock_repo = MockPackageRepository::new();
        let pkg_clone = package.clone();
        mock_repo.expect_get_package().returning(move |name: &str| {
            if name == "test-pkg" {
                Ok(GetPackage::from_existing(
                    pkg_clone.clone(),
                    pkg_path.clone(),
                ))
            } else {
                Err(PackageError::PackageNotFound {
                    name: name.to_string(),
                    packages_path: temp_dir.path().to_path_buf(),
                    files_examined: 0,
                    search_patterns: vec![],
                    declared_by: Vec::new(),
                }
                .into())
            }
        });

        let mut mock_runner = runner_finding_nothing();
        mock_runner
            .expect_execute_bounded()
            .returning(|_, _, _| Box::pin(async { Ok(mock_command_output(true)) }));

        let (sender, mut rx) = status_test_sender();
        let mut progress = ProgressTracker::new(2);
        let token = CancellationToken::new();

        let result = handle_status(
            "test-pkg",
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        assert!(matches!(result, OperationResult::Success(_)));

        drop(sender);
        let mut found = false;
        while let Some(event) = rx.recv().await {
            if let PackageEvent::EnvironmentStatusChecked {
                environment_status, ..
            } = event
                && environment_status.is_current
            {
                assert_eq!(environment_status.dependency_statuses.len(), 1);
                assert_eq!(
                    environment_status.dependency_statuses[0].name,
                    "missing-dep"
                );
                assert!(matches!(
                    &environment_status.dependency_statuses[0].status,
                    EnvironmentStatus::Unknown(UnknownStatus::LookupFailed(
                        crate::package::port::LookupFailure::NotFound(_)
                    ))
                ));
                found = true;
            }
        }
        assert!(found, "Expected EnvironmentStatusChecked event");
    }

    // An error a lookup does not return is shown as itself, with no label, and
    // never as an unreadable package directory.
    #[tokio::test]
    async fn a_dependency_error_no_lookup_returns_is_shown_as_itself() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let pkg_path = temp_dir.path().join("test-pkg.yml");
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(temp_dir.path())
            .build();

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| {
                b.install("echo install")
                    .check_some("echo check")
                    .dependencies(vec!["missing-dep"])
            })
            .path(&pkg_path)
            .build();

        let mut mock_repo = MockPackageRepository::new();
        let pkg_clone = package.clone();
        mock_repo.expect_get_package().returning(move |name: &str| {
            if name == "test-pkg" {
                Ok(GetPackage::from_existing(
                    pkg_clone.clone(),
                    pkg_path.clone(),
                ))
            } else {
                Err(PackageError::NoCheckCommand {
                    package_name: name.to_string(),
                    environment: "test".to_string(),
                    package_file: temp_dir.path().join("missing-dep.yml"),
                    other_envs_with_check: vec![],
                }
                .into())
            }
        });

        let mut mock_runner = runner_finding_nothing();
        mock_runner
            .expect_execute_bounded()
            .returning(|_, _, _| Box::pin(async { Ok(mock_command_output(true)) }));

        let (sender, mut rx) = status_test_sender();
        let mut progress = ProgressTracker::new(2);
        let token = CancellationToken::new();

        let result = handle_status(
            "test-pkg",
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        assert!(matches!(result, OperationResult::Success(_)));

        drop(sender);
        let mut found = false;
        while let Some(event) = rx.recv().await {
            if let PackageEvent::EnvironmentStatusChecked {
                environment_status, ..
            } = event
                && environment_status.is_current
            {
                assert_eq!(environment_status.dependency_statuses.len(), 1);
                assert_eq!(
                    environment_status.dependency_statuses[0].name,
                    "missing-dep"
                );
                match &environment_status.dependency_statuses[0].status {
                    EnvironmentStatus::Unknown(unknown @ UnknownStatus::Error(_)) => {
                        assert_eq!(unknown.kind(), None);
                        assert!(
                            unknown.to_string().starts_with("No check command defined"),
                            "{unknown}"
                        );
                    }
                    other => panic!("expected the error as itself, got {other:?}"),
                }
                found = true;
            }
        }
        assert!(found, "Expected EnvironmentStatusChecked event");
    }

    #[tokio::test]
    async fn test_status_dep_not_in_current_env() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let pkg_path = temp_dir.path().join("test-pkg.yml");
        let dep_path = temp_dir.path().join("dep-pkg.yml");
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(temp_dir.path())
            .build();

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| {
                b.install("echo install")
                    .check_some("echo check")
                    .dependencies(vec!["dep-pkg"])
            })
            .path(&pkg_path)
            .build();

        // dep-pkg only has "other-env", not "test"
        let dep_package = PackageBuilder::default()
            .name("dep-pkg")
            .environment("other-env", |b| b.install("echo install-dep"))
            .path(&dep_path)
            .build();

        let mut mock_repo = MockPackageRepository::new();
        let pkg_clone = package.clone();
        let dep_clone = dep_package.clone();
        mock_repo.expect_get_package().returning(move |name: &str| {
            if name == "test-pkg" {
                Ok(GetPackage::from_existing(
                    pkg_clone.clone(),
                    pkg_path.clone(),
                ))
            } else if name == "dep-pkg" {
                Ok(GetPackage::from_existing(
                    dep_clone.clone(),
                    dep_path.clone(),
                ))
            } else {
                Err(PackageError::PackageNotFound {
                    name: name.to_string(),
                    packages_path: temp_dir.path().to_path_buf(),
                    files_examined: 0,
                    search_patterns: vec![],
                    declared_by: Vec::new(),
                }
                .into())
            }
        });

        let mut mock_runner = runner_finding_nothing();
        mock_runner
            .expect_execute_bounded()
            .returning(|_, _, _| Box::pin(async { Ok(mock_command_output(true)) }));

        let (sender, mut rx) = status_test_sender();
        let mut progress = ProgressTracker::new(2);
        let token = CancellationToken::new();

        let result = handle_status(
            "test-pkg",
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        assert!(matches!(result, OperationResult::Success(_)));

        drop(sender);
        let mut found = false;
        while let Some(event) = rx.recv().await {
            if let PackageEvent::EnvironmentStatusChecked {
                environment_status, ..
            } = event
                && environment_status.is_current
            {
                assert_eq!(environment_status.dependency_statuses.len(), 1);
                assert!(matches!(
                    &environment_status.dependency_statuses[0].status,
                    EnvironmentStatus::Unknown(UnknownStatus::NotInEnvironment)
                ));
                found = true;
            }
        }
        assert!(found, "Expected EnvironmentStatusChecked event");
    }

    #[tokio::test]
    async fn test_status_dep_not_installed() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let pkg_path = temp_dir.path().join("test-pkg.yml");
        let dep_path = temp_dir.path().join("dep-pkg.yml");
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(temp_dir.path())
            .build();

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| {
                b.install("echo install")
                    .check_some("echo check")
                    .dependencies(vec!["dep-pkg"])
            })
            .path(&pkg_path)
            .build();

        let dep_package = PackageBuilder::default()
            .name("dep-pkg")
            .environment("test", |b| {
                b.install("echo install-dep").check_some("false")
            })
            .path(&dep_path)
            .build();

        let mut mock_repo = MockPackageRepository::new();
        let pkg_clone = package.clone();
        let dep_clone = dep_package.clone();
        mock_repo.expect_get_package().returning(move |name: &str| {
            if name == "test-pkg" {
                Ok(GetPackage::from_existing(
                    pkg_clone.clone(),
                    pkg_path.clone(),
                ))
            } else if name == "dep-pkg" {
                Ok(GetPackage::from_existing(
                    dep_clone.clone(),
                    dep_path.clone(),
                ))
            } else {
                Err(PackageError::PackageNotFound {
                    name: name.to_string(),
                    packages_path: temp_dir.path().to_path_buf(),
                    files_examined: 0,
                    search_patterns: vec![],
                    declared_by: Vec::new(),
                }
                .into())
            }
        });

        let mut mock_runner = runner_finding_nothing();
        // Main package check succeeds, dep check fails
        mock_runner.expect_execute_bounded().returning(|cmd, _, _| {
            let success = cmd != "false";
            Box::pin(async move { Ok(mock_command_output(success)) })
        });

        let (sender, mut rx) = status_test_sender();
        let mut progress = ProgressTracker::new(2);
        let token = CancellationToken::new();

        let result = handle_status(
            "test-pkg",
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        assert!(matches!(result, OperationResult::Success(_)));

        drop(sender);
        let mut found = false;
        while let Some(event) = rx.recv().await {
            if let PackageEvent::EnvironmentStatusChecked {
                environment_status, ..
            } = event
                && environment_status.is_current
            {
                assert_eq!(environment_status.dependency_statuses.len(), 1);
                assert!(matches!(
                    environment_status.dependency_statuses[0].status,
                    EnvironmentStatus::NotInstalled { .. }
                ));
                found = true;
            }
        }
        assert!(found, "Expected EnvironmentStatusChecked event");
    }

    #[tokio::test]
    async fn test_status_no_deps_empty_statuses() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let pkg_path = temp_dir.path().join("test-pkg.yml");
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory(temp_dir.path())
            .build();

        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| {
                b.install("echo install").check_some("echo check")
            })
            .path(&pkg_path)
            .build();

        let mut mock_repo = MockPackageRepository::new();
        let pkg_clone = package.clone();
        mock_repo.expect_get_package().returning(move |_| {
            Ok(GetPackage::from_existing(
                pkg_clone.clone(),
                pkg_path.clone(),
            ))
        });

        let mut mock_runner = runner_finding_nothing();
        mock_runner
            .expect_execute_bounded()
            .returning(|_, _, _| Box::pin(async { Ok(mock_command_output(true)) }));

        let (sender, mut rx) = status_test_sender();
        let mut progress = ProgressTracker::new(2);
        let token = CancellationToken::new();

        let result = handle_status(
            "test-pkg",
            &mock_repo,
            &config,
            &mock_runner,
            &sender,
            &mut progress,
            &token,
        )
        .await;

        assert!(matches!(result, OperationResult::Success(_)));

        drop(sender);
        let mut found = false;
        while let Some(event) = rx.recv().await {
            if let PackageEvent::EnvironmentStatusChecked {
                environment_status, ..
            } = event
                && environment_status.is_current
            {
                assert!(environment_status.dependency_statuses.is_empty());
                found = true;
            }
        }
        assert!(found, "Expected EnvironmentStatusChecked event");
    }

    // The warning for a package with no configuration for the environment in use,
    // whole, so a change to how it is built cannot change its words.
    #[tokio::test]
    async fn an_unconfigured_environment_is_worded_whole() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let pkg_path = temp_dir.path().join("test-pkg.yml");
        let config = SelfieConfigBuilder::default()
            .environment("w\u{200B}k")
            .package_directory(temp_dir.path())
            .build();
        let package = PackageBuilder::default()
            .name("test-pkg")
            .environment("test", |b| b.install("echo install"))
            .path(&pkg_path)
            .build();
        let mut mock_repo = MockPackageRepository::new();
        mock_repo
            .expect_get_package()
            .returning(move |_| Ok(GetPackage::from_existing(package.clone(), pkg_path.clone())));
        let (sender, mut rx) = status_test_sender();

        handle_status(
            "test-pkg",
            &mock_repo,
            &config,
            &runner_finding_nothing(),
            &sender,
            &mut ProgressTracker::new(2),
            &CancellationToken::new(),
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
            ["Package 'test-pkg' has no configuration for environment 'w\u{200B}k'"]
        );
        // The package and the environment are names, so the CLI escapes them.
        let names: Vec<String> = events
            .iter()
            .flat_map(|event| match event {
                PackageEvent::Warning { warning, .. } => crate::parts::Composed::parts(warning)
                    .into_iter()
                    .filter_map(|part| match part {
                        crate::parts::Part::Name(name) => Some(name.to_string()),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(names, ["test-pkg", "w\u{200B}k"]);
    }
}
