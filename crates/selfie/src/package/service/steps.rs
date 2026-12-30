use std::{borrow::Cow, path::Path};

use tokio_util::sync::CancellationToken;

use crate::{
    commands::runner::{
        CommandError, CommandRunner, StreamedExit, StreamedOutput, StreamedTail, TailWindows,
        TimedOut,
    },
    config::SelfieConfig,
    package::{
        EnvironmentConfig, GetPackage,
        event::{
            ConsoleOutput, EventSender, OperationFailure, OperationResult, StepEnding, Warning,
        },
        port::{PackageError, PackageRepoError, PackageRepository},
        service::ProgressTracker,
    },
    parts::Parts,
};

/// Step to fetch a package from the repository
pub async fn fetch_package<PR>(
    repo: &PR,
    package_name: &str,
    sender: &EventSender,
    progress: &mut ProgressTracker,
) -> Result<GetPackage, PackageRepoError>
where
    PR: PackageRepository,
{
    progress
        .next(
            sender,
            Parts::new().text("Fetching package: ").name(package_name),
        )
        .await;

    match repo.get_package(package_name) {
        Ok(package) => {
            sender.send_trace("Package found").await;
            Ok(package)
        }
        Err(e) => Err(crate::package::port::with_name_hint(repo, e)),
    }
}

/// The failure a single-package command reports for a spec selfie will not
/// read, or `None` when the spec is usable in `environment`.
///
/// Ask this after loading the package and before looking up any command in it.
pub(super) fn refuse_unreadable_spec(
    package_name: &str,
    package_blob: &GetPackage,
    environment: &str,
) -> Option<OperationResult> {
    // Asked before the environment's command is looked up, because that lookup is
    // the harm: a key shadowing `environments:` makes it miss or find a decoy, and
    // what runs is not what the file's author wrote.
    //
    // A failure rather than a skip. Deploy works through every package and carries
    // on past one it will not touch; the commands asking here were given a single
    // package name, so there is nothing else to do that would make exiting 0 true.
    //
    // Shared, so a fourth command cannot answer differently about the same file.
    let refusal = package_blob.package.spec_refusal(environment)?;

    Some(OperationResult::Failure(OperationFailure::UnreadableSpec {
        package_name: package_name.to_string(),
        reason: crate::parts::Message::of(&refusal),
    }))
}

/// Shared step: build an `EnvironmentNotFound` error when the current
/// environment isn't defined in the package file.
#[allow(clippy::result_large_err)] // OperationResult is the standard error type across the service layer
pub(super) fn handle_missing_environment<T>(
    package_name: &str,
    package_blob: &GetPackage,
    current_env: &str,
) -> Result<T, Box<OperationResult>> {
    let err = missing_environment(package_name, package_blob, current_env);
    Err(Box::new(OperationResult::Failure(err.into())))
}

/// The `EnvironmentNotFound` error for a package file that does not define
/// `current_env`.
pub(super) fn missing_environment(
    package_name: &str,
    package_blob: &GetPackage,
    current_env: &str,
) -> PackageError {
    PackageError::EnvironmentNotFound {
        package_name: package_name.to_string(),
        environment: current_env.to_string(),
        available_environments: package_blob.package.environment_names_listed(current_env),
        package_file: package_blob.package.path().clone(),
        required_by: None,
    }
}

/// Step to get a specific command from environment config
pub async fn get_command<'a>(
    env_config: &'a EnvironmentConfig,
    command_type: &'static str,
    command_getter: impl FnOnce(&EnvironmentConfig) -> Option<&str>,
    sender: &EventSender,
    progress: &mut ProgressTracker,
) -> Result<&'a str, Cow<'static, str>> {
    progress
        .next(
            sender,
            Parts::new()
                .text("Checking if package has `")
                .text(command_type)
                .text("` command"),
        )
        .await;

    if let Some(cmd) = command_getter(env_config) {
        sender
            .send_trace(format!("Package has `{command_type}` command"))
            .await;
        Ok(cmd)
    } else {
        progress
            .next(
                sender,
                Parts::new()
                    .text("Package does not have `")
                    .text(command_type)
                    .text("` command"),
            )
            .await;
        Err(format!("No {command_type} command defined").into())
    }
}

/// Step to execute a command in the package directory, streaming its output
/// for real-time feedback. `package_name` names the package the command
/// belongs to, in its step.
#[allow(clippy::too_many_arguments)]
pub async fn execute_command_streaming<CR>(
    command_runner: &CR,
    package_name: &str,
    cmd: &str,
    command_type: &'static str,
    config: &SelfieConfig,
    sender: &EventSender,
    progress: &mut ProgressTracker,
    token: &CancellationToken,
) -> Result<StreamedOutput, StreamingFailure>
where
    CR: CommandRunner,
{
    use crate::commands::runner::OutputChunk;
    use tokio::sync::mpsc;

    // Check for potentially unsafe multi-line scripts and send warning if needed
    check_command_safety(command_runner, cmd, sender).await;

    let is_final_execution = progress.current_step() + 1 == progress.total_steps();

    let step = progress
        .next_waiting(
            sender,
            Parts::new()
                .text("Running the ")
                .text(command_type)
                .text(" command for ")
                .name(package_name),
        )
        .await;

    let (tx, mut rx) = mpsc::channel::<OutputChunk>(RELAY_CHUNKS);

    // Clone the sender for the async task
    let sender_clone = sender.clone();

    // Spawn a task to handle the streaming output. It keeps the ends of each
    // pipe, and nothing more, for a command that runs into its timeout.
    let output_task = tokio::spawn(async move {
        let (mut stdout, mut stderr) = (TailWindows::new(), TailWindows::new());
        while let Some(chunk) = rx.recv().await {
            match chunk {
                OutputChunk::Stdout(line) => {
                    stdout.push(line.as_bytes());
                    sender_clone
                        .send_info(step, ConsoleOutput::Stdout(line))
                        .await;
                }
                OutputChunk::Stderr(line) => {
                    stderr.push(line.as_bytes());
                    sender_clone
                        .send_info(step, ConsoleOutput::Stderr(line))
                        .await;
                }
            }
        }
        (stdout, stderr)
    });

    // The package directory is the child's working directory, never a `cd`
    // pasted in front of the command. `cd dir && cmd` guards only the command's
    // first line: if the `cd` fails, the later lines run wherever selfie started.
    let result = command_runner
        .execute_streaming(
            cmd,
            config.package_directory(),
            config.command_timeout(),
            tx,
            token,
        )
        .await;

    let windows = report_relay_end(output_task.await, sender).await;

    // Ended before anything else is said about the command, so a consumer
    // closes the step before it reports the result.
    sender
        .send_step_ended(
            step,
            ending_of(&result, StreamedExit::is_success, StepEnding::Failed),
        )
        .await;

    match result {
        Ok(output) => {
            if output.is_success() {
                if is_final_execution {
                    sender
                        .send_debug("Final command execution completed successfully")
                        .await;
                }
            } else {
                // A command killed by a signal has no exit code to name.
                let how = output.code().map_or_else(Parts::new, |code| {
                    Parts::new().text(" with exit code ").word(code)
                });
                sender
                    .send_warning(
                        Parts::new()
                            .text("The `")
                            .text(command_type)
                            .text("` command failed")
                            .append(how),
                    )
                    .await;
            }
            Ok(StreamedOutput::new(output))
        }
        Err(error) => Err(StreamingFailure::of(error, windows)),
    }
}

// How many chunks of a command's output wait between the runner and the task that
// relays them. A chunk is one read of a pipe, about 8 KB at most, so this bounds
// the command's output held here to about 32 KB. When the relay falls behind, the
// runner waits for it, with the command's timeout paused.
const RELAY_CHUNKS: usize = 4;

/// How a streamed command failed without exiting.
#[derive(Debug)]
pub(crate) enum StreamingFailure {
    /// The command ran into its timeout, and `tail` is what it had printed.
    TimedOut {
        timed_out: TimedOut,
        tail: StreamedTail,
    },
    /// Any other runner failure, which carries none of the command's output.
    Command(CommandError),
}

impl StreamingFailure {
    // Only a timeout keeps the tail. A cancel is the user's own act, and a
    // command that asked for input already names its question. A relay that did
    // not finish leaves no tail, so the timeout is reported with no pipes rather
    // than with empty ones, which would say the command printed nothing.
    // The windows are bounded only here, so a command that succeeds never pays
    // for it.
    fn of(error: CommandError, windows: Option<(TailWindows, TailWindows)>) -> Self {
        match (error, windows) {
            (
                CommandError::Timeout {
                    command,
                    timeout,
                    limit,
                    ..
                },
                Some((stdout, stderr)),
            ) => StreamingFailure::TimedOut {
                timed_out: TimedOut::new(command, timeout, limit),
                tail: StreamedTail::new(stdout, stderr),
            },
            (error, _) => StreamingFailure::Command(error),
        }
    }
}

impl From<StreamingFailure> for OperationFailure {
    fn from(failure: StreamingFailure) -> Self {
        match failure {
            StreamingFailure::TimedOut { timed_out, tail } => {
                OperationFailure::install_timed_out(timed_out, tail)
            }
            StreamingFailure::Command(error) => error.into(),
        }
    }
}

/// Warn when the task relaying a command's output did not finish cleanly, and
/// give back the ends of each pipe when it did.
///
/// The warning is a fixed sentence and never the [`JoinError`] itself.
///
/// [`JoinError`]: tokio::task::JoinError
// A `JoinError`'s `Display` renders the panic payload, and the task that panicked
// was holding the command's output, so the payload can be derived from a
// credential. Only `is_cancelled` is read.
async fn report_relay_end(
    result: Result<(TailWindows, TailWindows), tokio::task::JoinError>,
    sender: &EventSender,
) -> Option<(TailWindows, TailWindows)> {
    let join_error = match result {
        Ok(windows) => return Some(windows),
        Err(join_error) => join_error,
    };
    let message = if join_error.is_cancelled() {
        "The task relaying the command's output was canceled, so some of it may not have been shown"
    } else {
        "The task relaying the command's output failed, so some of it may not have been shown"
    };
    sender
        .send_warning(Warning::OutputLost(
            crate::parts::Parts::new().text(message).into(),
        ))
        .await;
    None
}

/// How a waiting step that ran a command ended, given what the command
/// returned and whether `succeeded` says its output is a zero exit.
/// `on_nonzero` is the ending for a non-zero exit: a failure for an install
/// or an installed-by check.
pub(crate) fn ending_of<T>(
    result: &Result<T, CommandError>,
    succeeded: impl Fn(&T) -> bool,
    on_nonzero: StepEnding,
) -> StepEnding {
    match result {
        Ok(output) if succeeded(output) => StepEnding::Succeeded,
        Ok(_) => on_nonzero,
        Err(CommandError::Canceled { .. }) => StepEnding::Canceled,
        Err(_) => StepEnding::Failed,
    }
}

/// Warn when `command` has several lines and nothing stops it at the first line
/// that fails.
///
/// Sends at most one warning, and never changes the command.
async fn check_command_safety<CR>(command_runner: &CR, command: &str, sender: &EventSender)
where
    CR: CommandRunner,
{
    let command = command.trim();
    if !command.contains('\n') || wrapped_script_stops_on_failure(command) {
        return;
    }

    if !command_runner.honors_set_e() {
        sender
            .send_warning(
                "Multi-line shell command detected without error handling. \
                    Your login shell does not stop at the first failure when a script \
                    says 'set -e'. Consider wrapping the script in \
                    /bin/bash -c 'set -e ...'. This prevents subsequent commands from \
                    running after a failure.",
            )
            .await;
    } else if !turns_on_errexit(command) {
        sender
            .send_warning(
                "Multi-line shell command detected without error handling. \
                    Consider adding 'set -e' at the beginning of your script to \
                    ensure it exits on the first command failure. This prevents \
                    subsequent commands from running after a failure.",
            )
            .await;
    }
}

/// Whether a POSIX shell given `script` is told to exit at the first failure.
fn turns_on_errexit(script: &str) -> bool {
    let mut lines = script
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    let Some(first) = lines.next() else {
        return false;
    };
    first.starts_with("set -e")
        || first.starts_with("set -o errexit")
        || lines.any(|line| line == "set -e" || line == "set -o errexit")
}

/// Whether `command` is nothing but a POSIX shell's `-c` with a script that
/// exits at the first failure, such as `/bin/bash -c 'set -e ...'`.
// The login shell only starts such a command, so what it makes of `set -e` does
// not matter. A word after the script is refused, because it can be a further
// command on its own line, which the script's errexit does not cover.
fn wrapped_script_stops_on_failure(command: &str) -> bool {
    let Some(words) = shlex::split(command) else {
        return false;
    };
    let mut words = words.iter().map(String::as_str);
    let is_posix_shell = words
        .next()
        .and_then(|program| Path::new(program).file_name()?.to_str())
        .is_some_and(|name| matches!(name, "sh" | "bash" | "zsh" | "dash" | "ksh"));
    if !is_posix_shell {
        return false;
    }

    let mut errexit = false;
    while let Some(word) = words.next() {
        let Some(flags) = word.strip_prefix('-').filter(|f| !f.starts_with('-')) else {
            return false;
        };
        errexit |= flags.contains('e');
        if flags.contains('o') {
            errexit |= words.next() == Some("errexit");
        }
        if flags.contains('c') {
            let script = words.next().unwrap_or_default();
            return words.next().is_none() && (errexit || turns_on_errexit(script));
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::event::{
        EventSender, OperationContext, PackageEvent, metadata::OperationType,
    };
    use tokio::sync::mpsc;

    // The relay task holds the command's output, so a panic payload can be
    // derived from a credential. Neither the warning event nor its tracing
    // mirror may carry it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_relay_panic_reports_no_payload() {
        const SECRET: &str = "s3cr3t-v4lue-DO-NOT-LEAK";
        let (tx, mut rx) = mpsc::channel::<PackageEvent>(10);
        let sender = EventSender::new_with_context(
            tx,
            OperationType::PackageInstall,
            "test".to_string(),
            "test".to_string(),
            OperationContext::default(),
        );
        let log = test_common::capture_tracing(tracing::Level::TRACE);
        let panicked: Result<(TailWindows, TailWindows), _> =
            tokio::spawn(async { panic!("relay held TOKEN={SECRET}") }).await;

        let tail = report_relay_end(panicked, &sender).await;
        drop(sender);

        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        test_common::assert_secret_free(&format!("{events:?}"), SECRET, "the events");
        let logged = log.text();
        test_common::assert_secret_free(&logged, SECRET, "the tracing log");
        // Positive controls: the failure was reported, once, and logged.
        let warnings = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    PackageEvent::Warning {
                        warning: Warning::OutputLost(_),
                        ..
                    }
                )
            })
            .count();
        assert_eq!(warnings, 1, "{events:?}");
        assert!(!logged.is_empty(), "nothing was logged");
        assert!(tail.is_none(), "{tail:?}");
    }

    fn timeout(limit: crate::commands::runner::TimeLimit) -> CommandError {
        CommandError::Timeout {
            command: "install-app".to_string(),
            timeout: std::time::Duration::from_secs(2),
            limit,
            working_directory: "/p".into(),
        }
    }

    fn windows_of(stdout: &str, stderr: &str) -> (TailWindows, TailWindows) {
        let (mut out, mut err) = (TailWindows::new(), TailWindows::new());
        out.push(stdout.as_bytes());
        err.push(stderr.as_bytes());
        (out, err)
    }

    // A relay that did not finish leaves no tail, and a timeout without one is
    // reported as the runner's own error, with no pipes, rather than as a
    // command that printed nothing.
    #[tokio::test]
    async fn a_relay_that_failed_gives_a_timeout_with_no_tail() {
        let (tx, mut rx) = mpsc::channel::<PackageEvent>(10);
        let sender = EventSender::new_with_context(
            tx,
            OperationType::PackageInstall,
            "test".to_string(),
            "test".to_string(),
            OperationContext::default(),
        );
        let panicked: Result<(TailWindows, TailWindows), _> =
            tokio::spawn(async { panic!("the relay failed") }).await;

        let tail = report_relay_end(panicked, &sender).await;

        assert!(tail.is_none(), "{tail:?}");
        assert!(matches!(
            rx.recv().await,
            Some(PackageEvent::Warning {
                warning: Warning::OutputLost(_),
                ..
            })
        ));
        let failure =
            StreamingFailure::of(timeout(crate::commands::runner::TimeLimit::Silence), tail);
        assert!(
            matches!(
                failure,
                StreamingFailure::Command(CommandError::Timeout { .. })
            ),
            "{failure:?}"
        );
        // Control: a relay that finished does give its windows back.
        let finished = tokio::spawn(async { (TailWindows::new(), TailWindows::new()) }).await;
        assert!(report_relay_end(finished, &sender).await.is_some());
    }

    // Only a timeout carries the tail; any other runner error drops it.
    #[test]
    fn an_error_other_than_a_timeout_carries_no_tail() {
        let canceled = CommandError::Canceled {
            command: "install-app".to_string(),
            working_directory: "/p".into(),
        };

        let failure = StreamingFailure::of(canceled, Some(windows_of("out", "err")));

        assert!(
            matches!(
                failure,
                StreamingFailure::Command(CommandError::Canceled { .. })
            ),
            "{failure:?}"
        );
    }

    // A runner's total timeout carries the tail too, and each pipe's output
    // lands in its own field.
    #[tokio::test]
    async fn a_total_timeout_carries_both_pipes() {
        use crate::commands::runner::{MockCommandRunner, OutputChunk, TimeLimit};

        let mut runner = MockCommandRunner::new();
        runner
            .expect_execute_streaming()
            .returning(|_, _, _, output_sender, _| {
                output_sender
                    .try_send(OutputChunk::Stdout("out-a\n".to_string()))
                    .unwrap();
                output_sender
                    .try_send(OutputChunk::Stderr("err-b\n".to_string()))
                    .unwrap();
                Box::pin(async { Err(timeout(TimeLimit::Total)) })
            });
        let config = crate::config::SelfieConfigBuilder::default()
            .environment("test")
            .package_directory("/p")
            .build();
        let (tx, _rx) = mpsc::channel::<PackageEvent>(1000);
        let sender = EventSender::new_with_context(
            tx,
            OperationType::PackageInstall,
            "test".to_string(),
            "test".to_string(),
            OperationContext::default(),
        );
        let mut progress = crate::package::service::ProgressTracker::new(1);

        let failure = execute_command_streaming(
            &runner,
            "app",
            "install-app",
            "install",
            &config,
            &sender,
            &mut progress,
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();

        let StreamingFailure::TimedOut { timed_out, tail } = failure else {
            panic!("expected a timeout with its tail, got {failure:?}");
        };
        assert_eq!(timed_out.limit(), TimeLimit::Total);
        assert_eq!(tail.stdout().as_str(), "out-a\n");
        assert_eq!(tail.stderr().as_str(), "err-b\n");
    }

    // The sentence `check_command_safety` warns with for a login shell that
    // honors `set -e` or does not, or `None` when it sends no event.
    async fn safety_warning(command: &str, honors_set_e: bool) -> Option<String> {
        let mut runner = crate::commands::runner::MockCommandRunner::new();
        runner.expect_honors_set_e().return_const(honors_set_e);
        let (tx, mut rx) = mpsc::channel::<PackageEvent>(10);
        let sender = EventSender::new_with_context(
            tx,
            OperationType::PackageInstall,
            "test".to_string(),
            "test".to_string(),
            OperationContext::default(),
        );

        check_command_safety(&runner, command, &sender).await;

        match rx.try_recv() {
            Ok(PackageEvent::Warning { warning, .. }) => Some(warning.to_string()),
            Ok(event) => panic!("expected a warning event, got: {event:?}"),
            Err(_) => None,
        }
    }

    #[tokio::test]
    async fn a_single_line_command_gives_no_warning() {
        for honors_set_e in [true, false] {
            assert_eq!(safety_warning("echo hello\n", honors_set_e).await, None);
        }
    }

    #[tokio::test]
    async fn a_multi_line_command_without_errexit_warns() {
        for command in [
            "echo hello\necho world",
            "#!/bin/bash\n# Install it\ncurl -o a.tar.gz https://example.com/a\ntar -xzf a.tar.gz",
        ] {
            for honors_set_e in [true, false] {
                let warning = safety_warning(command, honors_set_e).await.expect(command);
                assert!(
                    warning.contains("Multi-line shell command detected"),
                    "{warning}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_bare_set_e_counts_only_in_a_shell_that_honors_it() {
        for command in [
            "set -e\necho hello",
            "set -euo pipefail\necho hello",
            "set -o errexit\necho hello",
            "# Install it\nset -e\necho hello",
            "echo start\nset -e\necho hello",
        ] {
            assert_eq!(safety_warning(command, true).await, None, "{command}");

            let warning = safety_warning(command, false).await.expect(command);
            assert!(warning.contains("/bin/bash -c"), "{warning}");
        }
    }

    #[tokio::test]
    async fn a_wrapped_script_with_errexit_gives_no_warning_in_any_shell() {
        for command in [
            "/bin/bash -c 'set -e\n  brew install bat\n  echo \"done\"'\n",
            "bash -c '\n  set -e\n  brew install bat'",
            "# Install it\nsh -c 'set -o errexit\nbrew install bat'",
            "/bin/bash -ec 'brew install bat\necho done'",
            "/bin/bash -e -c 'brew install bat\necho done'",
            "zsh -o errexit -c 'brew install bat\necho done'",
        ] {
            for honors_set_e in [true, false] {
                assert_eq!(
                    safety_warning(command, honors_set_e).await,
                    None,
                    "{command}"
                );
            }
        }
    }

    // Each of these mentions `set -e` or a wrapper, and still runs on past a
    // failure in fish.
    #[tokio::test]
    async fn a_wrapper_that_does_not_cover_the_whole_command_warns() {
        for command in [
            "/bin/bash -c 'brew install bat\necho done'",
            "/bin/bash -c 'set -e; brew install bat'\necho done",
            "brew install bat\n/bin/bash -c 'set -e; echo done'",
            "fish -c 'set -e\nbrew install bat'",
            "/bin/bash install.sh -c 'set -e\nbrew install bat'",
            "/bin/bash -c 'set -e\nbrew install bat",
        ] {
            assert!(safety_warning(command, false).await.is_some(), "{command}");
        }
    }

    // Install commands run through a real `/bin/sh`, in a package directory the
    // test controls.
    mod package_directory {
        use std::path::Path;
        use std::time::Duration;

        use super::*;
        use crate::commands::ShellCommandRunner;
        use crate::config::SelfieConfigBuilder;

        // Run `cmd` as an install command with `package_dir` configured.
        async fn install(
            package_dir: &Path,
            cmd: &str,
        ) -> Result<StreamedOutput, StreamingFailure> {
            let (tx, _rx) = mpsc::channel::<PackageEvent>(1000);
            install_reporting_to(tx, package_dir, cmd).await
        }

        // The same, with the events sent to `tx`.
        async fn install_reporting_to(
            tx: mpsc::Sender<PackageEvent>,
            package_dir: &Path,
            cmd: &str,
        ) -> Result<StreamedOutput, StreamingFailure> {
            let config = SelfieConfigBuilder::default()
                .environment("test")
                .package_directory(package_dir)
                .build();
            let runner = ShellCommandRunner::new(
                ShellCommandRunner::default_shell(),
                Duration::from_secs(5),
            );
            let sender = EventSender::new_with_context(
                tx,
                OperationType::PackageInstall,
                "test".to_string(),
                "test".to_string(),
                OperationContext::default(),
            );
            let mut progress = crate::package::service::ProgressTracker::new(1);

            execute_command_streaming(
                &runner,
                "bat",
                cmd,
                "install",
                &config,
                &sender,
                &mut progress,
                &CancellationToken::new(),
            )
            .await
        }

        // A consumer that reads no events holds the command back, so its output
        // stays in the command and not in selfie's memory. The command writes
        // 4 MB and then a marker: the marker is absent while nobody reads, and
        // appears once somebody does.
        #[tokio::test]
        async fn output_nobody_reads_holds_the_command_back() {
            let temp = tempfile::tempdir().unwrap();
            let marker = temp.path().join("wrote-it-all");
            let (tx, mut rx) = mpsc::channel::<PackageEvent>(10);
            let package_dir = temp.path().to_path_buf();
            let run = tokio::spawn(async move {
                let cmd = "head -c 4000000 /dev/zero | tr '\\0' a && touch wrote-it-all";
                install_reporting_to(tx, &package_dir, cmd).await
            });

            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(!marker.exists(), "selfie took all 4 MB with nobody reading");

            let mut relayed = 0;
            while let Some(event) = rx.recv().await {
                if let PackageEvent::Info {
                    output: ConsoleOutput::Stdout(text),
                    ..
                } = event
                {
                    relayed += text.len();
                }
            }
            assert!(run.await.unwrap().unwrap().is_success());
            assert_eq!(relayed, 4_000_000);
            assert!(marker.exists());
        }

        fn assert_names(failure: &StreamingFailure, dir: &Path) {
            let StreamingFailure::Command(error @ CommandError::WorkingDirectoryUnusable(_)) =
                failure
            else {
                panic!("expected WorkingDirectoryUnusable, got: {failure:?}");
            };
            let rendered = error.to_string();
            assert!(
                rendered.contains(&dir.display().to_string()),
                "the failure must name the directory: {rendered}"
            );
        }

        #[tokio::test]
        async fn a_multi_line_install_in_a_missing_package_directory_runs_no_line() {
            let temp = tempfile::tempdir().unwrap();
            let missing = temp.path().join("packages");
            let markers = tempfile::tempdir().unwrap();
            let (command, first, second) = test_common::two_marking_lines(markers.path());

            let error = install(&missing, &command).await.unwrap_err();

            assert_names(&error, &missing);
            assert!(!first.exists(), "the first line ran");
            assert!(!second.exists(), "the second line ran");
        }

        #[tokio::test]
        async fn a_multi_line_install_in_an_unenterable_package_directory_runs_no_line() {
            let temp = tempfile::tempdir().unwrap();
            let locked = test_common::LockedDir::create(&temp.path().join("packages"), 0o000);
            if !locked.holds() {
                eprintln!(
                    "SKIP a_multi_line_install_in_an_unenterable_package_directory_runs_no_line: \
                     still readable"
                );
                return;
            }
            let markers = tempfile::tempdir().unwrap();
            let (command, first, second) = test_common::two_marking_lines(markers.path());

            let error = install(locked.path(), &command).await.unwrap_err();

            assert_names(&error, locked.path());
            assert!(!first.exists(), "the first line ran");
            assert!(!second.exists(), "the second line ran");
        }

        #[tokio::test]
        async fn an_install_runs_in_a_package_directory_whose_name_has_a_quote_and_a_space() {
            let temp = tempfile::tempdir().unwrap();
            let package_dir = temp.path().join("it's a dir");
            std::fs::create_dir(&package_dir).unwrap();
            std::fs::write(package_dir.join("here.marker"), "").unwrap();

            let output = install(&package_dir, "test -f ./here.marker")
                .await
                .unwrap();

            assert!(output.is_success(), "stderr: {}", output.stderr());
        }
    }
}
