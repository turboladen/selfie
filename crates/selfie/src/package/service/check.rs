//! Helps break down the pieces of running the `package check` command.

use super::steps;
use crate::{
    commands::{
        BoundedText, redact_urls,
        runner::{CommandError, CommandRunner},
    },
    config::SelfieConfig,
    package::{
        GetPackage,
        event::{
            CheckFailure, CheckResult, CheckResultData, CheckVerdict, EventSender, OperationResult,
            OperationSuccess, StepEnding,
        },
        port::{PackageError, PackageRepository},
        service::ProgressTracker,
    },
};
use std::path::Path;
use tokio_util::sync::CancellationToken;

pub(super) async fn handle_check<PR, CR>(
    package_name: &str,
    repo: &PR,
    config: &SelfieConfig,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    token: &CancellationToken,
) -> OperationResult
where
    PR: PackageRepository + Clone,
    CR: CommandRunner + Clone,
{
    // Step 1: Load package from repository
    let package_blob = match load_package(package_name, repo, sender, progress).await {
        Ok(pkg) => pkg,
        Err(result) => return *result,
    };

    if let Some(refusal) =
        steps::refuse_unreadable_spec(package_name, &package_blob, config.environment())
    {
        return refusal;
    }

    // Step 2: Get environment-specific check command
    let check_command = match get_check_command(
        package_name,
        &package_blob,
        config.environment(),
        sender,
        progress,
    )
    .await
    {
        Ok(cmd) => cmd,
        Err(result) => return *result,
    };

    // Step 3: Execute the check command. A check that could not start is the
    // directory's, the shell's or the cancellation's failure, not the check
    // command's, so it is reported as such rather than as an invalid command.
    let check_result = match execute_check_command(
        package_name,
        config.environment(),
        check_command.as_deref(),
        config.package_directory(),
        command_runner,
        sender,
        progress,
        &format!("Running the check command for {package_name}"),
        token,
    )
    .await
    {
        Ok(check_result) => check_result,
        Err(err) => {
            // The row says why the check gave no answer; the run still fails
            // as the error does.
            sender
                .send_check_result(could_not_run(
                    package_name,
                    config.environment(),
                    check_command.as_deref(),
                    &err,
                ))
                .await;
            return OperationResult::Failure(err.into());
        }
    };

    // Step 4: Send the check result event
    sender.send_check_result(check_result.clone()).await;

    // Return appropriate operation result
    create_operation_result(&check_result, package_name, progress)
}

async fn load_package<PR>(
    package_name: &str,
    repo: &PR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
) -> Result<GetPackage, Box<OperationResult>>
where
    PR: PackageRepository,
{
    progress.next(sender, "Loading package definition").await;

    match repo.get_package(package_name) {
        Ok(pkg) => {
            sender
                .send_debug(format!("Successfully loaded package: {package_name}"))
                .await;
            Ok(pkg)
        }
        Err(err) => Err(Box::new(OperationResult::Failure(
            crate::package::port::with_name_hint(repo, err).into(),
        ))),
    }
}

async fn get_check_command(
    package_name: &str,
    package_blob: &GetPackage,
    current_env: &str,
    sender: &EventSender,
    progress: &mut ProgressTracker,
) -> Result<Option<String>, Box<OperationResult>> {
    progress.next(sender, "Checking package environment").await;

    // Get environment configuration
    let Some(env_config) = package_blob.package.environments().get(current_env) else {
        return steps::handle_missing_environment(package_name, package_blob, current_env);
    };

    // Get check command from environment
    match env_config.check() {
        Some(check_cmd) => {
            sender
                .send_debug(format!(
                    "Found check command for environment '{current_env}': {check_cmd}"
                ))
                .await;
            Ok(Some(check_cmd.to_string()))
        }
        None => handle_missing_check_command(package_name, package_blob, current_env, sender).await,
    }
}

async fn handle_missing_check_command(
    package_name: &str,
    package_blob: &GetPackage,
    current_env: &str,
    sender: &EventSender,
) -> Result<Option<String>, Box<OperationResult>> {
    // Find other environments that do have check commands
    let other_envs_with_check: Vec<String> = package_blob
        .package
        .environments_listed(current_env)
        .into_iter()
        .filter_map(|(env_name, env_config)| {
            if env_config.check().is_some() {
                Some(env_name.to_string())
            } else {
                None
            }
        })
        .collect();

    let err = PackageError::NoCheckCommand {
        package_name: package_name.to_string(),
        environment: current_env.to_string(),
        package_file: package_blob.package.path().clone(),
        other_envs_with_check,
    };

    // Send structured result for no check command
    let check_result = CheckResultData {
        package_name: package_name.to_string(),
        environment: current_env.to_string(),
        check_command: None,
        result: CheckResult::NoCheckCommand,
    };
    sender.send_check_result(check_result).await;

    Err(Box::new(OperationResult::Failure(err.into())))
}

fn create_operation_result(
    check_result: &CheckResultData,
    package_name: &str,
    progress: &ProgressTracker,
) -> OperationResult {
    let checked = |verdict| {
        OperationResult::Success(OperationSuccess::package_checked(
            package_name.to_string(),
            check_result.environment.clone(),
            verdict,
            (progress.current_step(), progress.total_steps()).into(),
        ))
    };
    match &check_result.result {
        CheckResult::Success { .. } => checked(CheckVerdict::Installed),
        // A check that ran and exited non-zero answered the question: the
        // package is not installed. `stdout` stays in the `CheckResult` this was
        // built from, which `selfie package check` displays deliberately, and is
        // not copied into the completion, which reaches every adapter.
        CheckResult::Failed {
            stderr, exit_code, ..
        } => checked(CheckVerdict::NotInstalled {
            command: check_result
                .check_command
                .as_deref()
                .unwrap_or("unknown command")
                .to_string(),
            exit_code: *exit_code,
            stderr: stderr.clone(),
        }),
        CheckResult::CouldNotRun(failure) => OperationResult::Failure(failure.into()),
        // A package with no check command is answered before any command runs,
        // so this result never reaches here.
        CheckResult::NoCheckCommand => OperationResult::Failure("Unexpected check result".into()),
    }
}

/// Execute a check command in `package_dir`, advancing progress, and return
/// structured results.
///
/// A failure that stops every command in `package_dir` is returned as the error
/// instead of recorded as the check's result: the directory cannot be entered,
/// the shell cannot start, or the operation was canceled.
///
/// # Errors
///
/// The [`CommandError`] that kept the check from starting, when no later command
/// in `package_dir` could start either.
#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_check_command<CR>(
    package_name: &str,
    environment: &str,
    check_command: Option<&str>,
    package_dir: &Path,
    command_runner: &CR,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    step_description: &str,
    token: &CancellationToken,
) -> Result<CheckResultData, CommandError>
where
    CR: CommandRunner,
{
    // Waiting only when a command will actually run.
    let step = if check_command.is_some() {
        Some(progress.next_waiting(sender, step_description).await)
    } else {
        progress.next(sender, step_description).await;
        None
    };

    let result = run_check(
        package_name,
        environment,
        check_command,
        package_dir,
        command_runner,
        token,
    )
    .await;
    if let Some(step) = step {
        let ending = match &result {
            Ok(data) => check_ending(&data.result, token),
            Err(CommandError::Canceled { .. }) => StepEnding::Canceled,
            Err(_) => StepEnding::Failed,
        };
        sender.send_step_ended(step, ending).await;
    }
    result
}

/// How a waiting step that ran a check command ended. Any exit status is the
/// check's answer; only a command that could not give one failed.
pub(super) fn check_ending(result: &CheckResult, token: &CancellationToken) -> StepEnding {
    match result {
        // A timeout is the check's own failure, whatever else canceled the run.
        CheckResult::CouldNotRun(CheckFailure::TimedOut(_)) => StepEnding::Failed,
        CheckResult::CouldNotRun(_) if token.is_cancelled() => StepEnding::Canceled,
        CheckResult::CouldNotRun(_) => StepEnding::Failed,
        CheckResult::Success { .. } | CheckResult::Failed { .. } | CheckResult::NoCheckCommand => {
            StepEnding::Succeeded
        }
    }
}

/// Execute a check command in `package_dir` without updating progress
///
/// This is useful for bulk operations like package listing where individual
/// check progress updates would be too noisy.
pub(super) async fn execute_check_command_quiet<CR>(
    package_name: &str,
    environment: &str,
    check_command: Option<&str>,
    package_dir: &Path,
    command_runner: &CR,
    token: &CancellationToken,
) -> CheckResultData
where
    CR: CommandRunner,
{
    run_check(
        package_name,
        environment,
        check_command,
        package_dir,
        command_runner,
        token,
    )
    .await
    .unwrap_or_else(|err| could_not_run(package_name, environment, check_command, &err))
}

/// The result of a check that could not run, recording why.
fn could_not_run(
    package_name: &str,
    environment: &str,
    check_command: Option<&str>,
    err: &CommandError,
) -> CheckResultData {
    CheckResultData {
        package_name: package_name.to_string(),
        environment: environment.to_string(),
        check_command: check_command.map(str::to_string),
        result: CheckResult::CouldNotRun(CheckFailure::from(err)),
    }
}

/// Run a check, returning as an error only a failure that stops every command
/// in `package_dir`, cancellation included, and recording any other as the
/// check's result.
async fn run_check<CR>(
    package_name: &str,
    environment: &str,
    check_command: Option<&str>,
    package_dir: &Path,
    command_runner: &CR,
    token: &CancellationToken,
) -> Result<CheckResultData, CommandError>
where
    CR: CommandRunner,
{
    let Some(cmd) = check_command else {
        return Ok(CheckResultData {
            package_name: package_name.to_string(),
            environment: environment.to_string(),
            check_command: None,
            result: CheckResult::NoCheckCommand,
        });
    };

    // Any exit status is an answer, whatever produced it: the user's shell
    // reports a check killed by a signal as an ordinary non-zero status, so a
    // kill cannot be told from an exit.
    let result = match command_runner.execute(cmd, package_dir, token).await {
        Ok(output) if output.is_success() => CheckResult::Success {
            stdout: bound_output(output.stdout()),
            stderr: bound_output(output.stderr()),
        },
        Ok(output) => CheckResult::Failed {
            stdout: bound_output(output.stdout()),
            stderr: bound_output(output.stderr()),
            exit_code: output.code(),
        },
        Err(
            err @ (CommandError::WorkingDirectoryUnusable(_)
            | CommandError::SpawnFailed { .. }
            | CommandError::Canceled { .. }),
        ) => return Err(err),
        Err(err) => CheckResult::CouldNotRun(CheckFailure::from(&err)),
    };

    Ok(CheckResultData {
        package_name: package_name.to_string(),
        environment: environment.to_string(),
        check_command: Some(cmd.to_string()),
        result,
    })
}

// A check's output bounded, or empty when it is only whitespace. A reader
// falls back to the other stream when one is blank, and the elision marker
// would make a long run of blank lines look like output.
fn bound_output(bytes: &[u8]) -> BoundedText {
    if redact_urls(&String::from_utf8_lossy(bytes))
        .trim()
        .is_empty()
    {
        BoundedText::bound(b"")
    } else {
        BoundedText::bound(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::ShellCommandRunner;
    use crate::package::event::ShellDiagnosis;

    // The result a real `/bin/sh` check gives, run in `dir`.
    async fn result_of(check: &str, dir: &Path) -> CheckResult {
        let runner = ShellCommandRunner::new(
            ShellCommandRunner::default_shell(),
            std::time::Duration::from_secs(30),
        );
        execute_check_command_quiet(
            "p",
            "e",
            Some(check),
            dir,
            &runner,
            &CancellationToken::new(),
        )
        .await
        .result
    }

    fn exit_code_of(result: &CheckResult) -> Option<i32> {
        match result {
            CheckResult::Failed { exit_code, .. } => *exit_code,
            other => panic!("expected a failed check, got: {other:?}"),
        }
    }

    // A check whose shell ended on a signal has no exit code, so none is
    // published in place of one.
    #[tokio::test]
    async fn a_check_ended_by_a_signal_has_no_exit_code() {
        let dir = tempfile::TempDir::new().unwrap();

        let result = result_of("kill -9 $$", dir.path()).await;

        assert_eq!(exit_code_of(&result), None);
    }

    // The shell itself answers 127 for a command it cannot find and 126 for
    // one it cannot execute, and each check still says not installed. The
    // shell is pinned to `/bin/sh`: csh answers 1 for a missing command.
    #[tokio::test]
    async fn a_check_the_shell_cannot_run_fails_with_its_diagnosis() {
        let dir = tempfile::TempDir::new().unwrap();
        // A relative path reaches the script with no quoting, whatever the
        // temporary directory is called.
        std::fs::write(dir.path().join("not-executable.sh"), "#!/bin/sh\ntrue\n").unwrap();
        let missing = format!("selfie-no-such-command-{}", std::process::id());

        let not_found = result_of(&missing, dir.path()).await;
        let not_executable = result_of("./not-executable.sh", dir.path()).await;
        let exited = result_of("exit 1", dir.path()).await;

        assert_eq!(
            ShellDiagnosis::of_exit_code(exit_code_of(&not_found)),
            Some(ShellDiagnosis::CommandNotFound)
        );
        assert_eq!(
            ShellDiagnosis::of_exit_code(exit_code_of(&not_executable)),
            Some(ShellDiagnosis::CommandNotExecutable)
        );
        assert_eq!(exit_code_of(&exited), Some(1));
    }

    // A check that timed out ends its step failed even when the run was
    // canceled meanwhile; any other check that gave no answer then ends it
    // canceled.
    #[test]
    fn a_timed_out_check_ends_its_step_failed_even_once_canceled() {
        let token = CancellationToken::new();
        token.cancel();

        let timed_out = check_ending(
            &CheckResult::CouldNotRun(CheckFailure::TimedOut(
                crate::commands::runner::TimedOut::new(
                    "c",
                    std::time::Duration::from_secs(1),
                    crate::commands::runner::TimeLimit::Total,
                ),
            )),
            &token,
        );
        let unreadable = check_ending(
            &CheckResult::CouldNotRun(CheckFailure::ResultUnreadable {
                message: crate::parts::Parts::new().text("m").into(),
            }),
            &token,
        );

        assert_eq!(timed_out, StepEnding::Failed);
        assert_eq!(unreadable, StepEnding::Canceled);
    }

    // A stream of blank lines and escape sequences shows nothing, however long it
    // is, so the reader falls back to the other stream.
    #[test]
    fn a_stream_that_shows_nothing_is_empty() {
        let blank = "\n".repeat(3000);
        for shows_nothing in [blank.clone(), format!("\u{1b}[32m{blank}\u{1b}[0m")] {
            assert_eq!(bound_output(shows_nothing.as_bytes()).as_str(), "");
        }
        assert_eq!(bound_output(b"\x1b[32m ok\x1b[0m").as_str(), " ok");
    }
}
