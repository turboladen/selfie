//! Shell command runner adapter implementation
//!
//! This module provides a concrete implementation of the `CommandRunner` trait
//! that executes commands through a system shell. It supports both blocking
//! and streaming execution modes with configurable timeouts.

use std::{
    collections::HashMap,
    ffi::OsString,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    process::{ExitStatus, Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use futures::{Stream, StreamExt as _};
use tokio::{io::AsyncReadExt, process::Command};
use tokio_util::{
    bytes::{Bytes, BytesMut},
    codec::{Decoder, FramedRead},
    sync::CancellationToken,
};

use super::{
    programs::{self, ProgramCopy},
    runner::{
        BoundedOutput, CommandError, CommandOutput, CommandRunner, ContentOutput, OutputChunk,
        OutputStream, StreamedExit, TailWindows, TimeLimit,
    },
    terminal::{self, Budget, PromptHandler},
};

mod content;
mod family;

pub use family::{FallbackNotice, ShellFallback};

/// Shell command runner implementation
///
/// Executes commands using a system shell (e.g., `/bin/sh`, `/bin/bash`).
/// Provides both simple execution and streaming output capabilities with
/// configurable timeouts and working directory support.
#[derive(Clone, Debug)]
pub struct ShellCommandRunner {
    /// Path to the shell executable to use for command execution
    shell: PathBuf,

    /// Default timeout for commands when no explicit timeout is provided
    default_timeout: Duration,

    /// The flag that makes `shell` a login shell, sourcing the user's profile,
    /// or `None` for a runner that sources none. A process launched from a GUI
    /// app (e.g., MCP server started by Claude Desktop) needs one, because its
    /// PATH doesn't include user-installed tools like ~/.cargo/bin, homebrew,
    /// fnm, etc.
    login_flag: Option<&'static str>,

    /// The shell a command whose stdout becomes content runs with. It differs
    /// from `shell` only when that one cannot run the content recipes.
    content_shell: PathBuf,

    /// What a login runner replaced in `SHELL`, if anything.
    fallback: Option<ShellFallback>,

    /// Who is told about `fallback` when the first command it affects runs.
    notice: Option<FallbackNotice>,

    /// Who answers a prompt a command writes to its terminal. Without one, such
    /// a command fails with [`CommandError::InputRequired`].
    prompt: Option<PromptHandler>,
}

impl ShellCommandRunner {
    /// Create a runner that invokes `shell` — `/bin/sh`, `/bin/bash` — without
    /// sourcing a login profile.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::time::Duration;
    /// use selfie::commands::ShellCommandRunner;
    ///
    /// let runner = ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(30));
    /// ```
    #[must_use]
    pub fn new(shell: &str, default_timeout: Duration) -> Self {
        // Never substituted, whatever its name: callers pass scripts standing
        // in for a shell, and a runner quietly using `/bin/sh` instead would
        // make every test of what that script does pass without running it.
        let shell = PathBuf::from(shell);
        Self {
            content_shell: shell.clone(),
            shell,
            default_timeout,
            login_flag: None,
            fallback: None,
            notice: None,
            prompt: None,
        }
    }

    /// Create a login shell command runner that sources the user's profile.
    ///
    /// Reads `SHELL` once, here. nu runs every command as `$SHELL --login -c`,
    /// and every other shell as `$SHELL -l -c`. Sourcing the login profile puts
    /// user-installed tools like `~/.cargo/bin` and homebrew paths on PATH.
    ///
    /// csh and tcsh, which refuse `-l` beside `-c`, and an unset or empty
    /// `SHELL` run every command with `/bin/sh -l -c` instead. nu runs the
    /// commands whose stdout becomes dotfile content with `/bin/sh -l -c` too.
    /// [`shell_fallback`](Self::shell_fallback) says which of these happened.
    ///
    /// Use this when the process is launched from a non-shell context
    /// (e.g., an MCP server started by a GUI application).
    #[must_use]
    pub fn login_shell(default_timeout: Duration) -> Self {
        Self::resolving_login_shell(std::env::var_os("SHELL"), default_timeout)
    }

    /// Builds a runner as [`login_shell`](Self::login_shell) does, with `shell`
    /// standing for the value of `SHELL`, which is `None` when it is unset.
    #[cfg(feature = "with_mocks")]
    #[must_use]
    pub fn login_shell_with(shell: Option<OsString>, default_timeout: Duration) -> Self {
        Self::resolving_login_shell(shell, default_timeout)
    }

    fn resolving_login_shell(shell: Option<OsString>, default_timeout: Duration) -> Self {
        let login = family::LoginShell::resolve(shell);
        Self {
            shell: login.command,
            default_timeout,
            login_flag: Some(login.login_flag),
            content_shell: login.content,
            fallback: login.fallback,
            notice: None,
            prompt: None,
        }
    }

    /// The shell `SHELL` named that this runner does not use, or `None` when
    /// it uses that shell for everything. Always `None` for a runner built with
    /// [`new`](Self::new).
    #[must_use]
    pub fn shell_fallback(&self) -> Option<&ShellFallback> {
        self.fallback.as_ref()
    }

    /// Let `handler` answer the prompts a command writes to its terminal, such
    /// as the password `sudo` asks for.
    ///
    /// Every command except one whose stdout becomes file content runs with a
    /// pseudo-terminal as its controlling terminal. A command's stdin is still
    /// closed and its stdout and stderr are still captured, so a program that
    /// checks them sees what it always did; only what it writes to `/dev/tty`
    /// reaches the handler. Text that stops without a newline and stays quiet
    /// counts as a question.
    #[must_use]
    pub fn with_prompt_handler(mut self, handler: PromptHandler) -> Self {
        self.prompt = Some(handler);
        self
    }

    /// Tell `notice` about the fallback, the first time a command runs that it
    /// affects.
    ///
    /// A command whose stdout becomes content is affected by every fallback;
    /// any other only by one that replaced the shell for every command.
    #[must_use]
    pub fn with_shell_fallback_notice(mut self, notice: FallbackNotice) -> Self {
        self.notice = Some(notice);
        self
    }

    fn announce_fallback(&self, for_content: bool) {
        let (Some(fallback), Some(notice)) = (&self.fallback, &self.notice) else {
            return;
        };
        if for_content || fallback.covers_every_command() {
            notice.tell(fallback);
        }
    }

    /// Build a `Command` with the configured shell, login flag, and command
    /// string, to run in `working_dir`.
    fn build_command(&self, command: &str, working_dir: &Path) -> Command {
        self.announce_fallback(false);
        let mut cmd = Command::new(&self.shell);
        if let Some(flag) = self.login_flag {
            cmd.arg(flag);
        }
        cmd.arg("-c")
            .arg(command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .current_dir(working_dir);
        set_pwd(&mut cmd, working_dir);
        cmd
    }

    /// Build the `Command` that runs `recipe` with the capture out of its reach.
    ///
    /// The outer shell is `/bin/sh` rather than the configured one because it must
    /// source nothing before its redirection takes effect. The four variables
    /// removed here are the ways it could be made to: `ENV` and `BASH_ENV` name a
    /// file it would source, and `SHELLOPTS`/`BASH_XTRACEFD` put its own trace
    /// output on a descriptor of the caller's choosing.
    fn build_content_command(&self, recipe: &str, working_dir: &Path, fd: u8) -> Command {
        self.announce_fallback(true);
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(content::wrapper(fd, self.login_flag.is_some()))
            .env(content::SHELL_VAR, &self.content_shell)
            .env(content::COMMAND_VAR, recipe)
            .env_remove("ENV")
            .env_remove("BASH_ENV")
            .env_remove("SHELLOPTS")
            .env_remove("BASH_XTRACEFD")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .current_dir(working_dir);
        set_pwd(&mut cmd, working_dir);
        cmd
    }

    /// Run `cmd` to completion, keeping of stdout and stderr what `P` keeps.
    ///
    /// Takes the `Command` already built and, separately, the command string to
    /// **report**. Every error below names `reported`, and this function has no
    /// access to the text the shell was actually given — which is what keeps
    /// selfie's own scaffolding out of a failure a user reads. `collect` gets
    /// `reported` for the same reason: it builds two of the five error variants
    /// itself.
    async fn run_buffered<P: PipeOutput>(
        &self,
        cmd: Command,
        reported: &str,
        working_dir: &Path,
        timeout: Duration,
        token: &CancellationToken,
        with_terminal: bool,
    ) -> Result<(ExitStatus, P, P), CommandError> {
        let working_directory = working_dir.to_path_buf();

        // Check for pre-cancellation before spawning
        if token.is_cancelled() {
            return Err(CommandError::Canceled {
                command: reported.to_string(),
                working_directory,
            });
        }

        let budget = Budget::new(timeout);
        let (mut child, has_terminal, asking) =
            self.spawn(cmd, with_terminal, reported, working_dir, &budget)?;

        // Both pipes are read *concurrently with* `wait()`, not after it. That is
        // what avoids the deadlock when a child produces more than the OS pipe
        // buffer (~64KB): a read that only started once `wait()` returned would
        // never get there, because the child cannot exit until something drains
        // the pipe it is blocked writing to.
        let pace = Pace::default();
        let stdout = P::read(child.stdout.take().map(|pipe| pace.pipe(pipe)));
        let stderr = P::read(child.stderr.take().map(|pipe| pace.pipe(pipe)));

        let outcome = tokio::select! {
            // Biased for the same reason as `execute_streaming`: a command that
            // finished inside its budget should be reported as finished, and an
            // unbiased `select!` picks at random when both arms are ready at once.
            biased;
            result = pace.run(collect(child.wait(), stdout, stderr, reported, &working_directory)) => result,
            () = budget.expired() => Err(CommandError::Timeout {
                command: reported.to_string(),
                timeout,
                limit: TimeLimit::Total,
                working_directory: working_directory.clone(),
            }),
            // Ahead of the terminal arm: Ctrl+C typed at a question cancels the
            // run, and the run should end canceled, not as a question nobody
            // could answer.
            () = token.cancelled() => Err(CommandError::Canceled {
                command: reported.to_string(),
                working_directory: working_directory.clone(),
            }),
            error = asking => Err(error),
        };

        // The child is only borrowed above, so it is still ours to kill here.
        // Every failure abandons one that may still be running — including a
        // failed read, where nothing is left draining the pipe it died on, which
        // the previous shape left running. Killing an already-exited child is a
        // no-op rather than an error (`Child::start_kill` returns `Ok` for a
        // reaped child), so this needs no guard on which failure it was.
        //
        // `a_timed_out_command_does_not_leave_its_child_running` covers the
        // timeout arm. The read-failure arm is the one no test reaches: it needs
        // a genuine pipe failure from a real child.
        if outcome.is_err() {
            abandon(&mut child, has_terminal).await;
        }

        outcome
    }

    /// Start `cmd` and return the child, whether it has a terminal, and the
    /// future that answers that terminal's prompts. The future resolves only with
    /// the failure that ends the command, and never when there is no terminal.
    fn spawn<'a>(
        &'a self,
        cmd: Command,
        with_terminal: bool,
        reported: &'a str,
        working_dir: &'a Path,
        budget: &'a Budget,
    ) -> Result<
        (
            tokio::process::Child,
            bool,
            impl Future<Output = CommandError> + 'a,
        ),
        CommandError,
    > {
        let program = program_of(&cmd);
        let Started { child, terminal } = start(cmd, with_terminal)
            .map_err(|e| spawn_error(reported, &program, working_dir, e))?;
        let has_terminal = terminal.is_some();
        let asking = terminal::watch(
            terminal,
            self.prompt.as_ref(),
            budget,
            reported,
            working_dir,
        );
        Ok((child, has_terminal, asking))
    }

    /// The default shell path, `/bin/sh`.
    #[must_use]
    pub fn default_shell() -> &'static str {
        family::FALLBACK_SHELL
    }
}

impl CommandRunner for ShellCommandRunner {
    // `which` does a native PATH lookup without spawning a subprocess, which is
    // also why it finds filesystem executables and not shell builtins.
    async fn is_command_available(&self, command: &str) -> bool {
        which::which(command).is_ok()
    }

    fn honors_set_e(&self) -> bool {
        family::honors_set_e(&self.shell)
    }

    // The trait leaves the default timeout to the implementation; this one uses
    // whatever the runner was built with.
    async fn execute(
        &self,
        command: &str,
        working_dir: &Path,
        token: &CancellationToken,
    ) -> Result<CommandOutput, CommandError> {
        self.execute_in_dir(command, working_dir, self.default_timeout, token)
            .await
    }

    async fn execute_in_dir(
        &self,
        command: &str,
        working_dir: &Path,
        timeout: Duration,
        token: &CancellationToken,
    ) -> Result<CommandOutput, CommandError> {
        let start_time = Instant::now();
        let cmd = self.build_command(command, working_dir);
        let (status, stdout, stderr) = self
            .run_buffered(cmd, command, working_dir, timeout, token, true)
            .await?;
        Ok(CommandOutput {
            output: Output {
                status,
                stdout,
                stderr,
            },
            duration: start_time.elapsed(),
        })
    }

    async fn execute_bounded(
        &self,
        command: &str,
        working_dir: &Path,
        token: &CancellationToken,
    ) -> Result<BoundedOutput, CommandError> {
        let cmd = self.build_command(command, working_dir);
        let (status, stdout, stderr) = self
            .run_buffered(cmd, command, working_dir, self.default_timeout, token, true)
            .await?;
        Ok(BoundedOutput::new(status, stdout, stderr))
    }

    // A chunk the receiver has no room for is sent with `send().await`, with the
    // budget paused while it waits, so a slow reader slows the command down and
    // is never mistaken for a command that went quiet.
    async fn execute_streaming(
        &self,
        command: &str,
        working_dir: &Path,
        timeout: Duration,
        output_sender: tokio::sync::mpsc::Sender<OutputChunk>,
        token: &CancellationToken,
    ) -> Result<StreamedExit, CommandError> {
        let working_directory = working_dir.to_path_buf();

        // Check for pre-cancellation before spawning
        if token.is_cancelled() {
            return Err(CommandError::Canceled {
                command: command.to_string(),
                working_directory,
            });
        }

        let cmd = self.build_command(command, working_dir);
        let budget = Budget::new(timeout);
        let (mut child, has_terminal, asking) =
            self.spawn(cmd, true, command, working_dir, &budget)?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CommandError::StdoutSpawn {
                command: command.to_string(),
            })?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| CommandError::StderrSpawn {
                command: command.to_string(),
            })?;

        let mut stdout_windows = TailWindows::new();
        let mut stderr_windows = TailWindows::new();

        // The frames are tapped here, ahead of the relay in `drain_and_wait`: a
        // frame restarts the budget when it is read, whether or not a receiver is
        // still there to take it.
        let pace = Pace::default();
        let frames = futures::stream::select(
            tagged_frames(pace.pipe(stdout), OutputStream::Stdout),
            tagged_frames(pace.pipe(stderr), OutputStream::Stderr),
        )
        .inspect(|_| budget.restart());

        let outcome = tokio::select! {
            // Biased so a command that finished within its budget is reported as
            // finished. Unbiased, `select!` picks at random when both arms are
            // ready at once, and a token canceled in the same instant a package
            // finished installing would report it as canceled about half the
            // time. The old shape could not do that: its cancellation arm was
            // guarded `if !process_done`, so a completed command always won.
            biased;
            result = pace.run(drain_and_wait(
                &mut child,
                frames,
                &mut stdout_windows,
                &mut stderr_windows,
                Relay {
                    sender: &output_sender,
                    budget: &budget,
                },
                command,
                &working_directory,
            )) => result,
            // The silence limit runs beside the drain rather than inside it, so
            // it also covers a child that closed its pipes and keeps running,
            // and one whose grandchild holds a pipe open after the child exits.
            () = budget.expired() => Err(CommandError::Timeout {
                command: command.to_string(),
                timeout,
                limit: TimeLimit::Silence,
                working_directory: working_directory.clone(),
            }),
            // Ahead of the terminal arm, as in `run_buffered`.
            () = token.cancelled() => Err(CommandError::Canceled {
                command: command.to_string(),
                working_directory: working_directory.clone(),
            }),
            error = asking => Err(error),
        };

        // Every failure here abandons a child that may still be running: a
        // timeout and a cancellation by definition, and a failed read because
        // nothing is draining the pipe it died on. Killing one that already
        // exited is a no-op rather than an error — `Child::start_kill` returns
        // `Ok` for a reaped child (tokio `process/mod.rs`) — so this needs no
        // guard on which failure it was.
        //
        // `a_timed_out_streaming_command_does_not_leave_its_child_running`
        // covers the timeout arm. The read-failure arm is the one no test
        // reaches: it needs a genuine pipe failure from a real child.
        if outcome.is_err() {
            abandon(&mut child, has_terminal).await;
        }

        Ok(StreamedExit::new(outcome?, stdout_windows, stderr_windows))
    }

    /// Run a command whose stdout becomes a file's content.
    async fn execute_for_content(
        &self,
        command: &str,
        working_dir: &Path,
        timeout: Duration,
        token: &CancellationToken,
    ) -> Result<ContentOutput, CommandError> {
        // Deliberately not conditioned on `self.login_flag`: a non-login shell is
        // quieter, not silent, and gating on the flag would leave every test built
        // with `ShellCommandRunner::new` passing against a splicing production
        // path.
        let markers = content::Markers::new();
        let fd = content::CAPTURE_FD;
        let recipe = content::recipe(
            family::Recipe::of(&self.content_shell),
            command,
            &markers,
            fd,
        );

        let (status, stdout, stderr) = self
            .run_buffered::<Vec<u8>>(
                self.build_content_command(&recipe, working_dir, fd),
                command,
                working_dir,
                timeout,
                token,
                false,
            )
            .await?;

        let success = status.success();
        match content::extract(stdout, &markers) {
            Some(extracted) => Ok(ContentOutput::from_capture(
                success,
                extracted.content,
                stderr,
                extracted.discarded_before,
                extracted.tail_verified,
            )),
            // A failed run's stderr holds the diagnosis — an unusable `$SHELL`, a
            // profile that exited — and reporting absent markers instead would
            // drop it. What keeps this from deploying anything is the guard: a
            // `ContentOutput` that says it failed is refused by `run_capture`
            // before its bytes are read at all. The empty buffer is belt and
            // braces, not the guarantee.
            None if !success => Ok(ContentOutput::from_capture(
                false,
                Vec::new(),
                stderr,
                0,
                false,
            )),
            None => Err(CommandError::ContentMarkersAbsent {
                command: command.to_string(),
                working_directory: working_dir.to_path_buf(),
            }),
        }
    }

    async fn locate_programs(
        &self,
        programs: &[String],
        token: &CancellationToken,
    ) -> Result<HashMap<String, Vec<ProgramCopy>>, CommandError> {
        // selfie's own `PATH` can differ from the login shell's, as it does in a
        // server a GUI app started. What the profile prints must not join it, so
        // it is read as content is. A shell that cannot run content commands, such
        // as nu, reads it as it runs an install, where the last line that
        // starts a path is the answer: another shell has a `PATH` of its own.
        let anywhere = Path::new("/");
        let failed = |cause: std::io::Error| CommandError::IoError {
            command: programs::PRINT_PATH.to_string(),
            working_directory: anywhere.to_path_buf(),
            cause: Arc::new(cause),
        };
        let timeout = self.default_timeout;
        let (success, printed) = if self.shell == self.content_shell {
            let output = self
                .execute_for_content(programs::PRINT_PATH, anywhere, timeout, token)
                .await?;
            (output.is_success(), output.into_stdout())
        } else {
            let output = self
                .execute_in_dir(programs::PRINT_PATH, anywhere, timeout, token)
                .await?;
            let mut lines = output.stdout().rsplit(|byte| *byte == b'\n');
            let last = lines.find(|line| line.starts_with(b"/"));
            (
                output.is_success() && last.is_some(),
                last.unwrap_or_default().to_vec(),
            )
        };
        if !success {
            return Err(failed(std::io::Error::other(
                "the login shell has no PATH to read",
            )));
        }
        let path = String::from_utf8_lossy(&printed).into_owned();
        let home = etcetera::home_dir().ok();
        let folders = programs::folders(path.trim_end_matches('\n'), home.as_deref());
        let names = programs.to_vec();
        // Thousands of file lookups, so off the async threads.
        let search = move || {
            let unlinked: Vec<PathBuf> = programs::HOMEBREW
                .into_iter()
                .flat_map(|prefix| programs::unlinked_folders(Path::new(prefix)))
                .collect();
            names
                .into_iter()
                .filter_map(|name| {
                    let copies = programs::copies(&name, &folders, &unlinked);
                    (!copies.is_empty()).then_some((name, copies))
                })
                .collect()
        };
        tokio::select! {
            () = token.cancelled() => Err(CommandError::Canceled {
                command: programs::PRINT_PATH.to_string(),
                working_directory: anywhere.to_path_buf(),
            }),
            found = finished_within(timeout, search) => found.map_err(failed),
        }
    }
}

/// What `search` returns, or an error once `limit` has passed.
// A folder on a network that does not answer can hold a search up, and nothing
// can stop it. It gets a thread of its own because a runtime waits for its
// blocking tasks as it shuts down, so one of those would keep the MCP server
// from ending.
async fn finished_within<T: Send + 'static>(
    limit: Duration,
    search: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<T> {
    let (sender, found) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("program-search".to_string())
        .spawn(move || {
            // Nobody is waiting any more once the limit has passed.
            let _ = sender.send(search());
        })?;
    match tokio::time::timeout(limit, found).await {
        Ok(Ok(found)) => Ok(found),
        Ok(Err(_)) => Err(std::io::Error::other(
            "the search of the program folders did not finish",
        )),
        Err(_) => Err(std::io::Error::other(
            "the search of the program folders took longer than `command_timeout`",
        )),
    }
}

/// A started command, and the terminal it was given.
struct Started {
    child: tokio::process::Child,
    terminal: Option<terminal::Terminal>,
}

/// Start `cmd` with a terminal of its own when `with_terminal` asks for one
/// and the system can provide one, and without one otherwise.
// stdin, stdout and stderr are set again here because `pty_process::Command`
// attaches the terminal to every descriptor the caller has not set on it, and
// the settings made on `cmd` before the conversion do not count.
fn start(cmd: Command, with_terminal: bool) -> std::io::Result<Started> {
    let Some((pty, pts)) = with_terminal.then(terminal::open).flatten() else {
        let mut cmd = cmd;
        return Ok(Started {
            child: cmd.spawn()?,
            terminal: None,
        });
    };
    let child = pty_process::Command::from(cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn(pts)
        .map_err(|error| match error {
            pty_process::Error::Io(error) => error,
            other => std::io::Error::other(other.to_string()),
        })?;
    Ok(Started {
        child,
        terminal: Some(pty),
    })
}

fn program_of(cmd: &Command) -> String {
    cmd.as_std().get_program().to_string_lossy().into_owned()
}

/// End a command that is being given up on, and every process it started when
/// it had a terminal.
// A command on its own terminal is a session leader, so the terminal's SIGINT
// does not reach the programs it started, and killing the shell alone would
// leave a `brew` or `mas` running after the run ended. The session leader's
// process group id is its pid. Killing a group that is already gone is not an
// error worth reporting.
async fn abandon(child: &mut tokio::process::Child, has_terminal: bool) {
    if has_terminal && let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    let _ = child.kill().await;
}

/// Give the shell `dir` as `PWD`, so `pwd` and `$PWD` report the directory as
/// given rather than with its symlinks resolved.
// `current_dir` leaves the child selfie's own `PWD`. sh, bash, zsh, dash and fish
// each accept an inherited `PWD` only when it names the directory they started
// in, and otherwise fall back to the physical path, so a stale value is harmless
// and a correct one keeps the logical path a `cd` would have given. It must be
// absolute for any of them to accept it.
fn set_pwd(cmd: &mut Command, dir: &Path) {
    if let Ok(absolute) = std::path::absolute(dir) {
        cmd.env("PWD", absolute);
    }
}

/// The error for a shell that could not be started: `WorkingDirectoryUnusable`
/// when `working_dir` was the cause, `SpawnFailed` naming the program otherwise.
fn spawn_error(
    command: &str,
    program: &str,
    working_dir: &Path,
    source: std::io::Error,
) -> CommandError {
    // std applies `current_dir` in the child before exec, and reports a failed
    // `chdir` as a spawn error with the same errno a missing shell produces, so
    // the error alone cannot say which failed. The kernel has already refused the
    // directory and nothing ran; this probe only picks the message, so a race
    // can misname a failure but never runs a line of the command.
    if is_unenterable(working_dir) {
        return CommandError::WorkingDirectoryUnusable(
            crate::commands::runner::UnusableDirectory::new(
                command.to_string(),
                working_dir.to_path_buf(),
                Arc::new(source),
            ),
        );
    }
    CommandError::SpawnFailed {
        command: command.to_string(),
        program: program.to_string(),
        working_directory: working_dir.to_path_buf(),
        cause: Arc::new(source),
    }
}

/// Whether `chdir` into `dir` would fail: missing, not a directory, or not
/// searchable.
// Searchable, not readable: a 0o300 directory can be entered and commands run
// in it, as they would after a `cd`. `access` checks the real uid rather than the
// effective one, which only matters for the message, not for what runs.
fn is_unenterable(dir: &Path) -> bool {
    match std::fs::metadata(dir) {
        Ok(metadata) => {
            !metadata.is_dir() || nix::unistd::access(dir, nix::unistd::AccessFlags::X_OK).is_err()
        }
        Err(_) => true,
    }
}

/// Shares a task out while one command's pipes are read, so that a command that
/// never stops writing leaves time for its timeout, for its terminal's questions,
/// and for the other commands run on the same task.
///
/// Read the pipes through [`pipe`](Self::pipe), inside [`run`](Self::run).
// tokio gives a task 128 operations each time it is polled, and once they are
// spent every timer and read in the task waits for the next poll. The runners
// poll the pipes first, so a pipe that always has more to read would spend them
// all, every time. These reads spend none, and `READS` bounds them instead.
//
// The count starts again with each poll of the whole read, not when a pipe
// pauses. Merged pipes are ready while either one is, so a pipe that paused and
// then read on would hide its pause behind the other.
#[derive(Default)]
struct Pace {
    turn: AtomicUsize,
}

impl Pace {
    /// How many reads of each pipe may complete in one poll of the command.
    const READS: u8 = 16;

    fn pipe<R>(&self, reader: R) -> Paced<'_, R> {
        Paced {
            pace: self,
            turn: 0,
            reads: 0,
            reader,
        }
    }

    /// Run `reading`, which reads the pipes this paces.
    async fn run<F: Future>(&self, reading: F) -> F::Output {
        let mut reading = std::pin::pin!(reading);
        std::future::poll_fn(|cx| {
            self.turn.fetch_add(1, Ordering::Relaxed);
            reading.as_mut().poll(cx)
        })
        .await
    }
}

/// One of a command's pipes, from [`Pace::pipe`].
struct Paced<'a, R> {
    pace: &'a Pace,
    // The poll `reads` were counted in.
    turn: usize,
    reads: u8,
    reader: R,
}

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Paced<'_, R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let turn = this.pace.turn.load(Ordering::Relaxed);
        if this.turn != turn {
            (this.turn, this.reads) = (turn, 0);
        }
        if this.reads == Pace::READS {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let read = std::future::poll_fn(|cx| Pin::new(&mut this.reader).poll_read(cx, buf));
        let read = std::pin::pin!(tokio::task::coop::unconstrained(read)).poll(cx);
        this.reads += u8::from(read.is_ready());
        read
    }
}

/// Read one of a child's pipes to the end, or fail.
///
/// **A partial buffer is dropped, never returned**: what accumulated before a
/// read failed is not the command's output. `None` is not a failure — a pipe that
/// was never captured has no output.
async fn read_stream<R>(reader: Option<R>) -> std::io::Result<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin + Send,
{
    let mut buf = Vec::new();
    if let Some(mut reader) = reader {
        reader.read_to_end(&mut buf).await?;
    }
    Ok(buf)
}

/// What a finished command keeps of one of its pipes.
trait PipeOutput: Sized {
    /// Read `reader` to the end, or fail as [`read_stream`] does.
    fn read<R>(reader: Option<R>) -> impl Future<Output = std::io::Result<Self>> + Send
    where
        R: tokio::io::AsyncRead + Unpin + Send;
}

/// Keeps the whole pipe.
impl PipeOutput for Vec<u8> {
    async fn read<R>(reader: Option<R>) -> std::io::Result<Self>
    where
        R: tokio::io::AsyncRead + Unpin + Send,
    {
        read_stream(reader).await
    }
}

/// Keeps the two ends of the pipe.
impl PipeOutput for TailWindows {
    async fn read<R>(reader: Option<R>) -> std::io::Result<Self>
    where
        R: tokio::io::AsyncRead + Unpin + Send,
    {
        let mut windows = Self::new();
        if let Some(mut reader) = reader {
            let mut buf = BytesMut::with_capacity(READ_BYTES);
            while reader.read_buf(&mut buf).await? > 0 {
                windows.push(&buf);
                buf.clear();
            }
        }
        Ok(windows)
    }
}

/// The most of a pipe [`TailWindows`] is given at once.
const READ_BYTES: usize = 8 * 1024;

/// Run a child to completion while both its pipes drain, or report the first
/// thing that went wrong.
///
/// # Errors
///
/// [`CommandError::OutputReadFailed`] naming the pipe that failed, or
/// [`CommandError::IoError`] if waiting on the child itself failed.
// Generic over the three futures rather than taking a child, so a read failure --
// which no real child can be made to produce on demand -- is testable.
//
// `try_join3` polls all three concurrently, avoiding the ~64KB pipe-buffer
// deadlock, and returns the first error. Returning early matters because the pipe
// reads are the only thing draining the child.
//
// Do not read the pipes in a `tokio::spawn`. That makes a `JoinError` reachable,
// whose `Display` renders the panic payload of the task holding this command's
// bytes into `CommandError::OutputReadFailed` and on to the MCP server's JSON.
async fn collect<S, O, E, P>(
    wait: S,
    stdout: O,
    stderr: E,
    command: &str,
    working_directory: &Path,
) -> Result<(ExitStatus, P, P), CommandError>
where
    S: Future<Output = std::io::Result<ExitStatus>>,
    O: Future<Output = std::io::Result<P>>,
    E: Future<Output = std::io::Result<P>>,
{
    let read_failed = |stream: OutputStream| {
        move |source: std::io::Error| CommandError::OutputReadFailed {
            command: command.to_string(),
            working_directory: working_directory.to_path_buf(),
            stream,
            cause: Arc::new(source),
        }
    };

    futures::future::try_join3(
        async {
            wait.await.map_err(|e| CommandError::IoError {
                command: command.to_string(),
                working_directory: working_directory.to_path_buf(),
                cause: Arc::new(e),
            })
        },
        async { stdout.await.map_err(read_failed(OutputStream::Stdout)) },
        async { stderr.await.map_err(read_failed(OutputStream::Stderr)) },
    )
    .await
}

/// Cuts a pipe into frames whose decoding does not depend on where the cuts fell.
///
/// The property relied on is that framing never *adds* a replacement character:
/// `lossy(a) + lossy(b) == lossy(a + b)` for any two consecutive frames. That is
/// what makes it safe to decode each frame on its own and relay it.
///
/// Yields raw bytes rather than a `String`, so the runner's windows count the
/// command's own bytes while only the relayed copy is decoded.
// Not the stronger "a frame never ends inside a character". A frame can end
// inside an invalid sequence, at the boundary of its maximal subpart, which costs
// nothing. What never happens is a valid character being split -- the case that
// would turn one character into two `U+FFFD`.
//
// The boundary rule is `std`'s: `str::from_utf8` reports how far the input was
// valid and whether the trailing bytes were incomplete or invalid. This is the
// adapter onto `Decoder`; it does not parse UTF-8 itself. Framing at a fixed byte
// count instead splits any straddling character into two `U+FFFD`s.
struct Utf8Boundary;

impl Utf8Boundary {
    /// How many leading bytes of `src` can be handed over without cutting a
    /// character in half. `0` means "nothing yet — read more".
    fn boundary(src: &[u8]) -> usize {
        match std::str::from_utf8(src) {
            Ok(_) => src.len(),
            Err(e) => match e.error_len() {
                // The tail is a prefix of a character whose remaining bytes have
                // not arrived. Keeping it buffered is the whole point of this type.
                None => e.valid_up_to(),
                // Genuinely invalid, and no later byte can repair it. Hand it over
                // with the valid prefix so it becomes one `U+FFFD` in place and
                // the scan resumes after it, rather than stalling the stream.
                Some(invalid) => e.valid_up_to() + invalid,
            },
        }
    }
}

impl Decoder for Utf8Boundary {
    type Item = Bytes;

    // `Decoder` requires `From<std::io::Error>`, so this cannot be `Infallible`.
    // Nothing here constructs one, and that matters: such an error would become
    // `CommandError::OutputReadFailed`'s `source`, whose `Display` reaches
    // `PackageEvent::Completed`, the CLI and the MCP server's JSON — and this is
    // the one place on the streaming path where a constructible error and the
    // process's raw bytes are in scope together. If a fallible case is ever
    // added, its message must be a fixed `&'static str` and must never embed
    // `src`. `decode_returns_ok_for_every_input` pins the stronger property the
    // code has today: no input makes this return `Err` at all.
    type Error = std::io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Bytes>, Self::Error> {
        let take = Self::boundary(src);
        if take == 0 {
            // Either nothing buffered, or only a partial character. Both mean
            // "ask for more bytes"; `decode_eof` handles the case where there
            // are none left to ask for.
            return Ok(None);
        }
        Ok(Some(src.split_to(take).freeze()))
    }

    fn decode_eof(&mut self, src: &mut BytesMut) -> Result<Option<Bytes>, Self::Error> {
        if let Some(frame) = self.decode(src)? {
            return Ok(Some(frame));
        }
        if src.is_empty() {
            return Ok(None);
        }
        // A partial character at EOF: nothing is coming to complete it. Hand it
        // over so it decodes to `U+FFFD` rather than vanishing — without this,
        // `FramedRead` reports "bytes remaining on stream" and the tail is lost.
        Ok(Some(src.split_to(src.len()).freeze()))
    }
}

/// One frame of a child's output, tagged with the pipe it came from.
///
/// The tag rides on the **error** as well as the value. Merging the two pipes
/// erases which one an item came from, and
/// [`CommandError::OutputReadFailed`] names the stream that failed.
type TaggedFrame = Result<(OutputStream, Bytes), (OutputStream, std::io::Error)>;

/// Frame one of a child's pipes, tagging every frame with `stream`.
fn tagged_frames<R>(reader: R, stream: OutputStream) -> impl Stream<Item = TaggedFrame>
where
    R: tokio::io::AsyncRead,
{
    FramedRead::new(reader, Utf8Boundary).map(move |frame| match frame {
        Ok(bytes) => Ok((stream, bytes)),
        Err(source) => Err((stream, source)),
    })
}

/// Drain `frames` while the child runs, and give back its exit status.
///
/// # Errors
///
/// [`CommandError::OutputReadFailed`] naming the pipe that failed, or
/// [`CommandError::IoError`] if waiting on the child itself failed.
// `try_join!`, not `join!`. The pump is the only thing draining the pipes, and a
// child blocked writing to a full one cannot exit until something does -- so a
// `join!` turns a read failure into a wait for the entire remaining timeout,
// reported as `CommandError::Timeout`. `try_join!` returns the read failure at
// once, and the caller kills the child it left behind.
//
// The success path still requires both: the status and both pipes at EOF. That
// avoids the ~64KB pipe-buffer deadlock, and is why a grandchild holding the pipe
// open runs into the caller's silence limit rather than hanging past it.
async fn drain_and_wait<S>(
    child: &mut tokio::process::Child,
    frames: S,
    stdout_windows: &mut TailWindows,
    stderr_windows: &mut TailWindows,
    relay: Relay<'_>,
    command: &str,
    working_directory: &Path,
) -> Result<std::process::ExitStatus, CommandError>
where
    S: Stream<Item = TaggedFrame>,
{
    let pump = async {
        let mut frames = std::pin::pin!(frames);

        while let Some(frame) = frames.next().await {
            let (stream, bytes) =
                frame.map_err(|(stream, source)| CommandError::OutputReadFailed {
                    command: command.to_string(),
                    working_directory: working_directory.to_path_buf(),
                    stream,
                    cause: Arc::new(source),
                })?;

            // The windows keep the ends of the raw bytes, so a failure's bound
            // counts what the command printed...
            match stream {
                OutputStream::Stdout => stdout_windows.push(&bytes),
                OutputStream::Stderr => stderr_windows.push(&bytes),
            }

            // ...and only the relayed copy is decoded. `Utf8Boundary` frames so
            // that decoding one frame at a time gives the same text as decoding
            // the whole stream, so the only bytes this replaces are ones the
            // command itself emitted invalid.
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let chunk = match stream {
                OutputStream::Stdout => OutputChunk::Stdout(text),
                OutputStream::Stderr => OutputChunk::Stderr(text),
            };

            relay.send(chunk).await;
        }

        Ok(())
    };

    let wait = async {
        child.wait().await.map_err(|e| CommandError::IoError {
            command: command.to_string(),
            working_directory: working_directory.to_path_buf(),
            cause: Arc::new(e),
        })
    };

    let (status, ()) = tokio::try_join!(wait, pump)?;
    Ok(status)
}

// The pump hands a command's output to the receiver through this, and a wait
// for the receiver pauses the budget.
struct Relay<'a> {
    sender: &'a tokio::sync::mpsc::Sender<OutputChunk>,
    budget: &'a Budget,
}

impl Relay<'_> {
    // Hand `chunk` to the receiver, waiting for room rather than dropping it.
    //
    // The budget is paused only while selfie waits on its reader, and resumed
    // rather than restarted: the next frame read restarts it. A receiver that is
    // gone takes nothing, and the pump must keep draining anyway, or the child
    // dies writing to a closed pipe.
    async fn send(&self, chunk: OutputChunk) {
        use tokio::sync::mpsc::error::TrySendError;

        // `try_send` first, so the budget is paused only when the receiver really
        // has no room, never for a chunk it takes at once. A receiver that stays
        // alive and never reads holds the command, its budget paused, until the
        // command is canceled.
        if let Err(TrySendError::Full(chunk)) = self.sender.try_send(chunk) {
            let _paused = self.budget.pause();
            let _ = self.sender.send(chunk).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::BoundedText;
    use std::path::PathBuf;

    fn token() -> CancellationToken {
        CancellationToken::new()
    }

    // An `AsyncRead` that yields `bytes` and then fails.
    //
    // Stands in for a pipe that dies part-way through, which cannot be provoked
    // reliably from a real child process.
    struct FailingReader {
        bytes: Vec<u8>,
        fail: bool,
    }

    impl FailingReader {
        fn failing_after(bytes: &[u8]) -> Self {
            Self {
                bytes: bytes.to_vec(),
                fail: true,
            }
        }

        // The control: the same bytes, then a clean EOF.
        fn clean(bytes: &[u8]) -> Self {
            Self {
                bytes: bytes.to_vec(),
                fail: false,
            }
        }
    }

    impl tokio::io::AsyncRead for FailingReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if !self.bytes.is_empty() {
                // Only what fits: `put_slice` panics past the remaining capacity,
                // which today's 7-byte fixtures never reach but a realistic one
                // would. The rest is handed over on the next poll.
                let n = self.bytes.len().min(buf.remaining());
                let taken: Vec<u8> = self.bytes.drain(..n).collect();
                buf.put_slice(&taken);
                return std::task::Poll::Ready(Ok(()));
            }
            if self.fail {
                return std::task::Poll::Ready(Err(std::io::Error::other("pipe died")));
            }
            std::task::Poll::Ready(Ok(())) // EOF
        }
    }

    // A pipe that read to the end, for driving [`collect`].
    async fn read_ok(bytes: &'static [u8]) -> std::io::Result<Vec<u8>> {
        Ok(bytes.to_vec())
    }

    // A pipe that died part-way through.
    async fn read_failed() -> std::io::Result<Vec<u8>> {
        Err(std::io::Error::other("pipe died"))
    }

    // A child whose `wait()` itself failed, which must stay distinguishable
    // from a pipe that failed.
    async fn wait_failed() -> std::io::Result<std::process::ExitStatus> {
        Err(std::io::Error::other("wait died"))
    }

    async fn wait_ok() -> std::io::Result<std::process::ExitStatus> {
        Ok(exit_status(0))
    }

    fn exit_status(code: i32) -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt as _;
        std::process::ExitStatus::from_raw(code << 8)
    }

    // ---- T1: a failed read is an error, not a short buffer -------------------

    #[tokio::test]
    async fn a_failed_stdout_read_is_an_error_not_a_short_buffer() {
        let result = read_stream(Some(FailingReader::failing_after(b"partial"))).await;

        assert!(
            result.is_err(),
            "a read that failed part-way returned {result:?} as though it were the whole output"
        );
    }

    #[tokio::test]
    async fn a_read_that_reaches_eof_returns_every_byte() {
        // Control for the test above: without this, a `read_stream` that always
        // failed would pass it.
        let bytes = read_stream(Some(FailingReader::clean(b"partial")))
            .await
            .unwrap();

        assert_eq!(bytes, b"partial");
    }

    #[tokio::test]
    async fn a_failed_read_keeps_no_windows() {
        let failed = TailWindows::read(Some(FailingReader::failing_after(b"partial"))).await;
        // Control: the same bytes read to the end.
        let clean = TailWindows::read(Some(FailingReader::clean(b"partial"))).await;

        assert!(failed.is_err(), "{failed:?}");
        assert_eq!(clean.unwrap().finish().as_str(), "partial");
    }

    #[tokio::test]
    async fn an_uncaptured_pipe_is_empty_rather_than_an_error() {
        let bytes = read_stream(Option::<FailingReader>::None).await.unwrap();

        assert!(bytes.is_empty());
    }

    // Whether a timer beside `reading`, polled after it as the runners poll their
    // timeout, ends it. One thread, so that nothing but a yield can let it.
    fn a_timer_ends<Fut>(reading: impl FnOnce() -> Fut + Send + 'static) -> bool
    where
        Fut: Future,
    {
        let ended = test_common::within_deadline(Duration::from_secs(10), || {
            let mut runtime = tokio::runtime::Builder::new_current_thread();
            let ended = runtime.enable_all().build().unwrap().block_on(async {
                tokio::select! {
                    biased;
                    _ = reading() => false,
                    () = tokio::time::sleep(Duration::from_millis(50)) => true,
                }
            });
            std::future::ready(ended)
        });
        ended.unwrap_or(false)
    }

    // The twelve pipes of six commands run on one task, as a status runs its checks.
    // tokio charges each read of `repeat` to the task.
    #[test]
    fn pipes_that_never_run_dry_leave_time_for_a_timer() {
        async fn drain() {
            let pace = Pace::default();
            let mut pipe = pace.pipe(tokio::io::repeat(b'y'));
            pace.run(async { while pipe.read(&mut [0; 8]).await.unwrap() > 0 {} })
                .await;
        }

        assert!(a_timer_ends(|| futures::future::join_all(
            (0..12).map(|_| drain())
        )));
    }

    // Nothing but the pipe itself is there to wake the task again after it pauses.
    #[test]
    fn a_paused_pipe_is_read_to_its_end() {
        let read = test_common::within_deadline(Duration::from_secs(10), || async {
            let pace = Pace::default();
            let mut pipe = pace.pipe(tokio::io::repeat(b'y').take(1000));
            pace.run(async {
                let mut read = 0;
                loop {
                    match pipe.read(&mut [0; 8]).await.unwrap() {
                        0 => return read,
                        n => read += n,
                    }
                }
            })
            .await
        });

        assert_eq!(read, Some(1000));
    }

    // A pipe that always has another byte, and that tokio does not charge for, so
    // only its pace can stop it.
    struct NeverDry;

    impl tokio::io::AsyncRead for NeverDry {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            buf.put_slice(b"y");
            Poll::Ready(Ok(()))
        }
    }

    // Two pipes, the first of them five reads ahead, so that the two do not use up
    // their reads at the same moment.
    async fn out_of_step(pace: &Pace) -> [Paced<'_, NeverDry>; 2] {
        let mut ahead = pace.pipe(NeverDry);
        for _ in 0..5 {
            ahead.read_u8().await.unwrap();
        }
        [ahead, pace.pipe(NeverDry)]
    }

    // Nobody receives the output, so the relay never waits.
    #[test]
    fn a_streaming_commands_pipes_out_of_step_leave_time_for_a_timer() {
        assert!(a_timer_ends(|| async {
            let mut child = Command::new("sleep")
                .arg("30")
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let (sender, _) = tokio::sync::mpsc::channel(1);
            let relay = Relay {
                sender: &sender,
                budget: &Budget::new(Duration::from_secs(30)),
            };
            let (mut out, mut err) = (TailWindows::new(), TailWindows::new());
            let pace = Pace::default();
            pace.run(async {
                let [stdout, stderr] = out_of_step(&pace).await;
                let frames = futures::stream::select(
                    tagged_frames(stdout, OutputStream::Stdout),
                    tagged_frames(stderr, OutputStream::Stderr),
                );
                let dir = Path::new("/");
                drain_and_wait(&mut child, frames, &mut out, &mut err, relay, "c", dir).await
            })
            .await
        }));
    }

    fn a_timer_ends_reading<P: PipeOutput>() -> bool {
        a_timer_ends(|| async {
            let pace = Pace::default();
            pace.run(async {
                let [stdout, stderr] = out_of_step(&pace).await;
                let (stdout, stderr) = (P::read(Some(stdout)), P::read(Some(stderr)));
                collect(std::future::pending(), stdout, stderr, "c", Path::new("/")).await
            })
            .await
        })
    }

    #[test]
    fn a_buffered_commands_pipes_out_of_step_leave_time_for_a_timer() {
        assert!(a_timer_ends_reading::<Vec<u8>>());
    }

    #[test]
    fn a_bounded_commands_pipes_out_of_step_leave_time_for_a_timer() {
        assert!(a_timer_ends_reading::<TailWindows>());
    }

    // Runs a command that never stops writing to either pipe under a one second
    // limit, and returns its error, or `None` when nothing ended it.
    fn endless_writer<F, Fut>(run: F) -> Option<CommandError>
    where
        F: FnOnce(ShellCommandRunner, &'static str) -> Fut + Send + 'static,
        Fut: Future<Output = CommandError>,
    {
        test_common::within_deadline(Duration::from_secs(20), || async {
            let limit = Duration::from_secs(1);
            let runner = ShellCommandRunner::new(ShellCommandRunner::default_shell(), limit);
            run(runner, "yes & yes >&2").await
        })
    }

    #[test]
    fn a_buffered_command_that_never_stops_writing_times_out() {
        let error = endless_writer(|runner, command| async move {
            let run = runner.execute(command, Path::new("."), &token()).await;
            run.unwrap_err()
        });

        assert!(
            matches!(error, Some(CommandError::Timeout { .. })),
            "{error:?}"
        );
    }

    #[test]
    fn a_bounded_command_that_never_stops_writing_times_out() {
        let error = endless_writer(|runner, command| async move {
            let run = runner
                .execute_bounded(command, Path::new("."), &token())
                .await;
            run.unwrap_err()
        });

        assert!(
            matches!(error, Some(CommandError::Timeout { .. })),
            "{error:?}"
        );
    }

    // ---- Deciding whether a command's output is trustworthy ------------------
    //
    // These drive `collect`, which `run_buffered` calls. The shape they replaced
    // could only be tested beside its call site, and its own doc comment said so:
    // reverting the decision at the call site would have failed none of them.

    #[tokio::test]
    async fn a_failing_stdout_read_is_reported_as_output_read_failed_naming_the_stream() {
        let error = collect(
            wait_ok(),
            read_failed(),
            read_ok(b"err"),
            "which ripgrep",
            Path::new("/pkg"),
        )
        .await
        .unwrap_err();

        match &error {
            CommandError::OutputReadFailed {
                command,
                working_directory,
                stream,
                ..
            } => {
                assert_eq!(*stream, OutputStream::Stdout);
                assert_eq!(command, "which ripgrep");
                assert_eq!(working_directory, Path::new("/pkg"));
            }
            other => panic!("expected OutputReadFailed, got: {other:?}"),
        }
        assert!(error.to_string().contains("stdout"), "{error}");
        assert!(error.to_string().contains("which ripgrep"), "{error}");
    }

    #[tokio::test]
    async fn a_failing_stderr_read_is_an_error_even_though_stdout_read_fine() {
        // Reported for stderr too, on a command whose correctness depends only on
        // stdout. The runner reports what it could not read; it does not decide
        // which stream a caller cared about.
        let error = collect(
            wait_ok(),
            read_ok(b"out"),
            read_failed(),
            "cmd",
            Path::new("/pkg"),
        )
        .await
        .unwrap_err();

        assert!(
            matches!(
                error,
                CommandError::OutputReadFailed {
                    stream: OutputStream::Stderr,
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("stderr"), "{error}");
    }

    #[tokio::test]
    async fn a_failed_wait_is_an_io_error_not_a_read_failure() {
        // The two must stay distinguishable: one says the command could not be
        // run to completion, the other that selfie does not have its output.
        let error = collect(
            wait_failed(),
            read_ok(b"out"),
            read_ok(b"err"),
            "cmd",
            Path::new("/pkg"),
        )
        .await
        .unwrap_err();

        assert!(matches!(error, CommandError::IoError { .. }), "{error:?}");
    }

    #[tokio::test]
    async fn output_read_failed_does_not_render_the_bytes_that_were_read() {
        // `OutputReadFailed`'s `Display` reaches `PackageEvent::Completed`, the
        // CLI and the MCP server's JSON, and the stream it names is one a
        // credential can travel on. Whatever had been buffered is dropped rather
        // than reported, so there is nothing for the message to carry.
        const SECRET: &str = "hunter2-Zk9xQw-vault-token";

        let error = collect(
            wait_ok(),
            async { Err(std::io::Error::other("pipe died")) },
            read_ok(SECRET.as_bytes()),
            "op read x",
            Path::new("/pkg"),
        )
        .await
        .unwrap_err();
        let rendered = error.to_string();

        assert!(!rendered.contains(SECRET), "{rendered}");
        // Positive control: without this the assertion above passes against an
        // error that renders nothing at all.
        assert!(rendered.contains("pipe died"), "{rendered}");
    }

    #[tokio::test]
    async fn collect_returns_both_buffers_and_the_status_when_nothing_failed() {
        // Control for the four above: they would all pass against a `collect`
        // that failed unconditionally.
        let (status, stdout, stderr) = collect(
            wait_ok(),
            read_ok(b"out"),
            read_ok(b"err"),
            "cmd",
            Path::new("/pkg"),
        )
        .await
        .unwrap();

        assert_eq!(stdout, b"out");
        assert_eq!(stderr, b"err");
        assert!(status.success());
    }

    // ---- T5: the deadlock this shape exists to avoid -------------------------

    // Writes well past the ~64KB pipe buffer on **both** streams.
    //
    // Shared by the buffered and streaming deadlock tests so the two cannot
    // drift into measuring different amounts of output.
    const BOTH_PIPES_PAST_THE_BUFFER: &str = "for i in $(seq 1 4000); do \
         echo 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'; \
         echo 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb' >&2; \
         done";

    // 1023 ASCII bytes, then a two-byte `é`, then an invalid `0xFF`, then more
    // ASCII. The `é` straddles the 1024-byte read boundary.
    //
    // The `0xFF` gives the relayed text exactly one U+FFFD that belongs there,
    // so a test can count replacement characters and tell a split `é` from the
    // command's own invalid byte.
    //
    // **Octal, not `\xNN`.** Hex escapes are a bash/BSD extension; `/bin/sh` is
    // dash on Debian, whose `printf` emits `\xc3` as five literal characters.
    const SPLIT_CHARACTER: &str = "printf 'a%.0s' $(seq 1 1023); printf '\\303\\251'; \
         printf '\\377'; printf 'b%.0s' $(seq 1 100)";

    // Exactly what [`SPLIT_CHARACTER`] writes to stdout.
    fn split_character_bytes() -> Vec<u8> {
        let mut expected = vec![b'a'; 1023];
        expected.extend_from_slice("é".as_bytes());
        expected.push(0xff);
        expected.extend(std::iter::repeat_n(b'b', 100));
        expected
    }

    #[tokio::test]
    async fn a_command_writing_past_the_pipe_buffer_on_both_streams_completes() {
        // The OS pipe buffer is ~64KB. A child that fills both pipes blocks until
        // something drains them, so a runner that reads only after `wait()`
        // returns — or that drains one stream fully before the other — deadlocks.
        // Nothing in this repository covered that: the largest existing output
        // test writes ~9KB, to stdout only.
        //
        // The timeout is what turns a deadlock into a failed assertion instead of
        // a hung suite.
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(30));
        let command = BOTH_PIPES_PAST_THE_BUFFER;

        let output = tokio::time::timeout(
            Duration::from_secs(20),
            runner.execute_in_dir(command, Path::new("."), Duration::from_secs(20), &token()),
        )
        .await
        .expect("reading both pipes deadlocked")
        .expect("command failed");

        // Positive control: without these the test passes even if the command
        // never exceeded the pipe buffer, which is the only thing it is for.
        assert!(
            output.stdout().len() > 200_000,
            "stdout was only {} bytes, under the pipe buffer",
            output.stdout().len()
        );
        assert!(
            output.stderr().len() > 200_000,
            "stderr was only {} bytes, under the pipe buffer",
            output.stderr().len()
        );
    }

    #[tokio::test]
    async fn a_bounded_command_past_the_pipe_buffer_keeps_what_bounding_it_whole_keeps() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(30));
        let command = format!("{BOTH_PIPES_PAST_THE_BUFFER}; echo last; exit 3");

        let bounded = runner
            .execute_bounded(&command, Path::new("."), &token())
            .await
            .unwrap();
        let whole = runner
            .execute(&command, Path::new("."), &token())
            .await
            .unwrap();

        assert_eq!(bounded.code(), Some(3));
        let (stdout, stderr) = bounded.into_pipes();
        assert_eq!(stdout.as_str(), BoundedText::bound(whole.stdout()).as_str());
        assert_eq!(stderr.as_str(), BoundedText::bound(whole.stderr()).as_str());
        // Positive control: the middle was cut, and each pipe is its own.
        assert!(stdout.as_str().contains("bytes elided"), "{stdout}");
        assert!(stdout.as_str().ends_with("a\nlast\n"), "{stdout}");
        assert!(stderr.as_str().ends_with("b\n"), "{stderr}");
    }

    #[tokio::test]
    async fn a_buffered_command_hangs_on_a_grandchild_only_until_its_timeout() {
        // selfie-b7mv, the buffered half of the streaming test of the same name.
        //
        // The timeout and cancellation arms must not sit inside a `select!` that
        // `child.wait()` can win. A grandchild inheriting the stdout pipe keeps it
        // open after the shell exits, so `wait()` returns in milliseconds and the
        // reads that follow would have no deadline: the command would run to
        // completion and be reported as a success.
        //
        // The grandchild ignores SIGHUP, which the terminal sends when the shell
        // exits; otherwise it would end there and release the pipe on its own.
        let marker = long_sleep(1);
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(30));
        let started = Instant::now();

        let result = runner
            .execute_in_dir(
                &format!("trap '' HUP; {marker} & echo started"),
                Path::new("."),
                Duration::from_secs(2),
                &token(),
            )
            .await;
        let took = started.elapsed();
        kill_processes_matching(&marker);

        assert!(
            stopped_by(&result, TimeLimit::Total),
            "a command past its timeout was reported as: {result:?}"
        );
        assert!(
            took < UNENFORCED_BOUND,
            "the timeout was not enforced; took {took:?}"
        );
    }

    // The shell is a session leader on its own terminal, so the kernel hangs up
    // its process group when it exits. A background job that does not ignore
    // SIGHUP ends with the command instead of outliving it.
    #[tokio::test]
    async fn a_background_job_is_hung_up_when_its_command_ends() {
        // A job that outlived the command would hold the output pipe open, and the
        // 20s limit would stop the command with a timeout, which the `unwrap`
        // reports. The process table says whether the job itself is gone.
        let marker = long_sleep(2);
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(30));

        let output = runner
            .execute_in_dir(
                &format!("{marker} & echo started"),
                Path::new("."),
                Duration::from_secs(20),
                &token(),
            )
            .await;
        let survived = !gone_within(&marker, REAPING_GRACE).await;
        kill_processes_matching(&marker);

        assert_eq!(output.unwrap().stdout_str(), "started\n");
        assert!(!survived, "the background job outlived its command");
    }

    // Is a process whose command line contains `marker` still running?
    //
    // **The marker has to be the command the shell execs**, not a comment beside
    // it. `sh -c 'sleep 30 # marker'` replaces the shell with `sleep 30` and the
    // comment is gone, so `pgrep -f marker` finds nothing either way. An unusual
    // sleep duration is the marker instead, because it *is* the exec'd command.
    //
    // The callers run it through `exec`, which is load-bearing: relying on a shell
    // to *choose* to exec a lone command is an optimization `bash` and `dash`
    // differ on, and without it this passed on macOS and failed on Ubuntu.
    fn a_process_matching(marker: &str) -> bool {
        let found = std::process::Command::new("pgrep")
            // `-x` anchors: the whole command line must be the marker, so an
            // unrelated process merely *containing* it - a shell running this
            // very test, an editor, a grep - is not mistaken for the child.
            // The dot is escaped because these patterns are regexes.
            .args(["-x", "-f", &marker.replace('.', "\\.")])
            .output()
            .expect("pgrep is not available");
        !found.stdout.is_empty()
    }

    // Kill anything left over, so a failing assertion does not also leak a
    // process into the developer's session.
    fn kill_processes_matching(marker: &str) {
        let _ = std::process::Command::new("pkill")
            .args(["-x", "-f", &marker.replace('.', "\\.")])
            .output();
    }

    // Kills every process matching its marker when dropped, for a test that can
    // panic before reaching its own cleanup.
    struct KillOnDrop<'a>(&'a str);

    impl Drop for KillOnDrop<'_> {
        fn drop(&mut self) {
            kill_processes_matching(self.0);
        }
    }

    // A sleep command line no other process, test or run shares: the tag names the
    // test and the process id names the test binary, so two suites running at once
    // never match, or kill, each other's children. It outlives every bound below.
    fn long_sleep(tag: u8) -> String {
        // One digit, so the tag and the process id cannot run into each other:
        // tag 12 of pid 345 would otherwise be tag 1 of pid 2345.
        assert!(tag < 10, "a sleep tag is one digit, got {tag}");
        format!("sleep 60.{tag}{}", std::process::id())
    }

    // The most a command that should have been stopped after a few seconds may
    // take before its stop counts as not enforced. A command whose limit never
    // fires waits out a child that lives for 60s, so it overshoots this bound
    // while a loaded machine has half a minute of slack.
    const UNENFORCED_BOUND: Duration = Duration::from_secs(30);

    // How long a killed or hung-up process may take to leave the process table on
    // a loaded machine.
    const REAPING_GRACE: Duration = Duration::from_secs(10);

    // Waits up to `grace` for no process to match `marker`, and reports whether
    // that happened.
    async fn gone_within(marker: &str, grace: Duration) -> bool {
        let deadline = Instant::now() + grace;
        loop {
            if !a_process_matching(marker) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn a_timed_out_command_does_not_leave_its_child_running() {
        // Abandoning the child would leave a process holding pipes nobody reads
        // for as long as it wants. Without this, deleting the kill above fails
        // no test — the error is returned either way, and only the process table
        // shows the difference.
        // The command ignores SIGHUP, which an ignored disposition carries through
        // `exec`: the terminal's hang-up would otherwise end the child on its own
        // and hide a missing kill. An unusual duration makes it both findable and
        // self-limiting if the assertion below fails.
        let marker = long_sleep(3);
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(30));

        let result = runner
            .execute_in_dir(
                &format!("trap '' HUP; exec {marker}"),
                Path::new("."),
                Duration::from_millis(300),
                &token(),
            )
            .await;

        assert!(stopped_by(&result, TimeLimit::Total), "{result:?}");
        let survived = !gone_within(&marker, REAPING_GRACE).await;
        kill_processes_matching(&marker);
        assert!(!survived, "the timed-out command's child is still running");
    }

    #[tokio::test]
    async fn a_timed_out_streaming_command_does_not_leave_its_child_running() {
        // The streaming half of the test above. Distinct markers so the two
        // cannot see each other's child when the suite runs them in parallel.
        let marker = long_sleep(4);
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(30));
        let (tx, _rx) = tokio::sync::mpsc::channel(10);

        let result = runner
            .execute_streaming(
                &format!("trap '' HUP; exec {marker}"),
                Path::new("."),
                Duration::from_millis(300),
                tx,
                &token(),
            )
            .await;

        assert!(stopped_by(&result, TimeLimit::Silence), "{result:?}");
        let survived = !gone_within(&marker, REAPING_GRACE).await;
        kill_processes_matching(&marker);
        assert!(!survived, "the timed-out command's child is still running");
    }

    // These tests will actually run commands on the system
    // They could be skipped in CI environments if necessary
    #[tokio::test]
    async fn test_shell_command_runner_basic() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(10));
        let token = token();

        // Test a basic echo command
        let result = runner.execute("echo hello", Path::new("."), &token).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.stdout_str().contains("hello"));
        assert!(output.is_success());

        // Test command failure
        let result = runner.execute("exit 1", Path::new("."), &token).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(!output.is_success());
        assert_eq!(output.code(), Some(1));
    }

    #[tokio::test]
    async fn test_command_availability() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(10));

        // "ls" is a filesystem binary on all target platforms
        assert!(runner.is_command_available("ls").await);

        // A random string should not be a valid command
        let random_cmd = "xyzabc123notarealcommand";
        assert!(!runner.is_command_available(random_cmd).await);
    }

    // This test relies on timing and could be flaky
    // Consider skipping or adjusting in CI environments
    #[tokio::test]
    async fn test_timeout() {
        let runner = ShellCommandRunner::new(
            ShellCommandRunner::default_shell(),
            Duration::from_millis(100),
        );
        let token = token();

        // Command that should timeout (sleep for 1s)
        let result = runner
            .execute_in_dir("sleep 1", Path::new("."), Duration::from_millis(10), &token)
            .await;
        assert!(matches!(result, Err(CommandError::Timeout { .. })));
    }

    // Error handling tests
    #[tokio::test]
    async fn test_command_timeout_error() {
        let runner = ShellCommandRunner::new(
            ShellCommandRunner::default_shell(),
            Duration::from_millis(50),
        );
        let token = token();

        // Create a command that will timeout
        let result = runner
            .execute_in_dir("sleep 1", Path::new("."), Duration::from_millis(10), &token)
            .await;

        assert!(result.is_err());
        let error = result.unwrap_err();
        match error {
            CommandError::Timeout { .. } => {
                // Expected timeout error
            }
            _ => panic!("Expected CommandError::Timeout, got: {error:?}"),
        }
    }

    #[tokio::test]
    async fn test_command_io_error() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let token = token();

        // Try to execute a command that doesn't exist
        let result = runner
            .execute("nonexistent_command_12345_xyz", Path::new("."), &token)
            .await;

        // Command might succeed but with non-zero exit code, or fail
        if let Ok(output) = result {
            // If command executes, it should fail (non-zero exit code)
            assert!(!output.is_success());
        }
        // If result is Err, that's also acceptable for this test
    }

    #[tokio::test]
    async fn test_command_permission_denied() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let token = token();

        // Try to access a file that should not be accessible
        let result = runner
            .execute(
                "cat /root/.ssh/id_rsa 2>/dev/null || echo 'permission denied'",
                Path::new("."),
                &token,
            )
            .await;

        // This should either succeed with "permission denied" message or fail
        // Either way, we're testing that the command runner handles the scenario
        if let Ok(output) = result {
            assert!(
                output.stdout_str().contains("permission denied")
                    || !output.stderr_str().is_empty()
            );
        }
        // If it fails, that's also acceptable for this test
    }

    #[tokio::test]
    async fn test_command_invalid_syntax() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let token = token();

        // Try to execute a command with invalid syntax
        let result = runner
            .execute(
                "if [ 1 -eq 1 ; then echo 'unclosed'",
                Path::new("."),
                &token,
            )
            .await;

        // This should fail due to invalid shell syntax
        if let Ok(output) = result {
            // Some shells might handle this gracefully
            assert!(!output.is_success());
        }
        // If it errors, that's also expected
    }

    #[tokio::test]
    async fn test_error_display_formatting() {
        // Test that our error types format correctly
        let timeout_error = CommandError::Timeout {
            command: "test-command".to_string(),
            timeout: Duration::from_millis(100),
            limit: TimeLimit::Total,
            working_directory: PathBuf::from("/tmp"),
        };
        assert!(
            timeout_error
                .to_string()
                .contains("timed out after 100 milliseconds, the limit `command_timeout` sets")
        );
        assert!(timeout_error.to_string().contains("test-command"));

        let io_error = std::io::Error::other("test error");
        let cmd_error = CommandError::IoError {
            command: "test-command".to_string(),
            working_directory: PathBuf::from("/tmp"),
            cause: Arc::new(io_error),
        };
        assert!(cmd_error.to_string().contains("test-command"));

        let canceled_error = CommandError::Canceled {
            command: "test-command".to_string(),
            working_directory: PathBuf::from("/tmp"),
        };
        assert!(canceled_error.to_string().contains("Command canceled"));
        assert!(canceled_error.to_string().contains("test-command"));

        let stdout_error = CommandError::StdoutSpawn {
            command: "echo out".to_string(),
        };
        assert_eq!(
            stdout_error.to_string(),
            "Failed spawning stdout during command: echo out"
        );

        let stderr_error = CommandError::StderrSpawn {
            command: "echo err".to_string(),
        };
        assert_eq!(
            stderr_error.to_string(),
            "Failed spawning stderr during command: echo err"
        );
    }

    #[tokio::test]
    async fn test_command_with_large_output() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let token = token();

        // Generate a large amount of output to test buffering
        let result = runner
            .execute(
                "for i in $(seq 1 1000); do echo \"Line $i\"; done",
                Path::new("."),
                &token,
            )
            .await;

        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.is_success());
        assert!(output.stdout_str().lines().count() >= 1000);
    }

    #[tokio::test]
    async fn test_command_output_methods() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let token = token();

        // Test that our output methods work correctly
        let result = runner
            .execute("echo 'test output'", Path::new("."), &token)
            .await;

        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.is_success());
        assert!(output.stdout_str().contains("test output"));

        // Test that stderr_str() method exists and returns a string
        let _stderr = output.stderr_str(); // Just verify the method works
    }

    #[tokio::test]
    async fn test_command_exit_code_handling() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let token = token();

        // Command that exits with non-zero status
        let result = runner.execute("exit 42", Path::new("."), &token).await;

        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(!output.is_success());
        assert_eq!(output.code(), Some(42));
    }

    #[tokio::test]
    async fn execute_in_dir_runs_the_command_there() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("marker.txt"), "").unwrap();

        let output = runner
            .execute_in_dir(
                "test -f marker.txt",
                dir.path(),
                Duration::from_secs(5),
                &token(),
            )
            .await
            .unwrap();

        assert!(
            output.is_success(),
            "command should run in the directory it was given"
        );
    }

    // A directory reached through a symlink, and the link's path.
    fn linked_dir(temp: &Path) -> PathBuf {
        let real = temp.join("real");
        std::fs::create_dir(&real).unwrap();
        let link = temp.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        link
    }

    #[tokio::test]
    async fn pwd_reports_the_directory_as_given_not_resolved() {
        // Without `PWD` set, the shell reports the physical path, `real`.
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let temp = tempfile::tempdir().unwrap();
        let link = linked_dir(temp.path());

        let output = runner
            .execute_in_dir(
                "pwd; echo \"$PWD\"",
                &link,
                Duration::from_secs(5),
                &token(),
            )
            .await
            .unwrap();

        let expected = format!("{0}\n{0}\n", link.display());
        assert_eq!(output.stdout_str(), expected);
    }

    #[tokio::test]
    async fn a_content_command_s_pwd_is_the_directory_as_given() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let temp = tempfile::tempdir().unwrap();
        let link = linked_dir(temp.path());

        let output = runner
            .execute_for_content("pwd", &link, Duration::from_secs(5), &token())
            .await
            .unwrap();

        assert_eq!(
            String::from_utf8(output.into_stdout()).unwrap(),
            format!("{}\n", link.display())
        );
    }

    #[tokio::test]
    async fn execute_in_dir_resolves_relative_paths_against_that_directory() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("marker.txt"), "found-me").unwrap();

        let output = runner
            .execute_in_dir(
                "cat marker.txt",
                dir.path(),
                Duration::from_secs(5),
                &token(),
            )
            .await
            .unwrap();

        assert!(output.is_success());
        assert_eq!(output.stdout_str(), "found-me");
    }

    // Asserts `error` blames `dir`, by variant and in the message a user reads.
    fn assert_unusable(error: &CommandError, dir: &Path) {
        match error {
            CommandError::WorkingDirectoryUnusable(unusable) => {
                assert_eq!(unusable.working_directory(), dir);
            }
            other => panic!("expected WorkingDirectoryUnusable, got: {other:?}"),
        }
        let rendered = error.to_string();
        assert!(
            rendered.contains(&dir.display().to_string()),
            "the message must name the directory: {rendered}"
        );
    }

    #[tokio::test]
    async fn execute_in_dir_names_a_missing_directory() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");

        let error = runner
            .execute_in_dir("echo hi", &missing, Duration::from_secs(5), &token())
            .await
            .unwrap_err();

        assert_unusable(&error, &missing);
    }

    #[tokio::test]
    async fn execute_in_dir_names_a_file_given_as_its_directory() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a-file");
        std::fs::write(&file, "").unwrap();
        // Executable, so only the not-a-directory check can refuse it: a search
        // permission check alone would pass.
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();

        let error = runner
            .execute_in_dir("echo hi", &file, Duration::from_secs(5), &token())
            .await
            .unwrap_err();

        assert_unusable(&error, &file);
    }

    #[tokio::test]
    async fn execute_in_dir_names_a_directory_it_cannot_enter() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let dir = tempfile::tempdir().unwrap();
        let locked = test_common::LockedDir::create(&dir.path().join("locked"), 0o000);
        if !locked.holds() {
            eprintln!("SKIP execute_in_dir_names_a_directory_it_cannot_enter: still readable");
            return;
        }

        let error = runner
            .execute_in_dir("echo hi", locked.path(), Duration::from_secs(5), &token())
            .await
            .unwrap_err();

        assert_unusable(&error, locked.path());
    }

    #[tokio::test]
    async fn execute_in_dir_runs_in_a_directory_it_can_enter_but_not_list() {
        // Search permission is what entering needs. A 0o300 directory runs its
        // commands, as it would after a `cd`.
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let dir = tempfile::tempdir().unwrap();
        let unlistable = test_common::LockedDir::create(&dir.path().join("unlistable"), 0o300);

        let output = runner
            .execute_in_dir("true", unlistable.path(), Duration::from_secs(5), &token())
            .await
            .unwrap();

        assert!(output.is_success());
    }

    #[tokio::test]
    async fn a_shell_that_cannot_start_is_not_blamed_on_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let runner = ShellCommandRunner::new(
            &dir.path().join("no-such-shell").to_string_lossy(),
            Duration::from_secs(5),
        );

        let error = runner
            .execute_in_dir("echo hi", dir.path(), Duration::from_secs(5), &token())
            .await
            .unwrap_err();

        let shell = dir.path().join("no-such-shell");
        match &error {
            CommandError::SpawnFailed { program, .. } => {
                assert_eq!(program, &shell.to_string_lossy());
            }
            other => panic!("expected SpawnFailed, got: {other:?}"),
        }
        assert!(
            error.to_string().contains(&shell.display().to_string()),
            "the message must name the shell: {error}"
        );
    }

    #[tokio::test]
    async fn execute_streaming_runs_in_the_directory_it_was_given() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("marker.txt"), "").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(10);

        let output = runner
            .execute_streaming(
                "test -f marker.txt",
                dir.path(),
                Duration::from_secs(5),
                tx,
                &token(),
            )
            .await
            .unwrap();

        assert!(output.is_success());
    }

    #[tokio::test]
    async fn a_streaming_command_in_a_missing_directory_runs_no_line() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("does-not-exist");
        let markers = tempfile::tempdir().unwrap();
        let (command, first, second) = test_common::two_marking_lines(markers.path());
        let (tx, _rx) = tokio::sync::mpsc::channel(10);

        let error = runner
            .execute_streaming(&command, &missing, Duration::from_secs(5), tx, &token())
            .await
            .unwrap_err();

        assert_unusable(&error, &missing);
        assert!(!first.exists(), "the first line ran");
        assert!(!second.exists(), "the second line ran");
    }

    #[tokio::test]
    async fn execute_for_content_names_a_missing_directory() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");

        let error = runner
            .execute_for_content("echo hi", &missing, Duration::from_secs(5), &token())
            .await
            .unwrap_err();

        assert_unusable(&error, &missing);
    }

    #[tokio::test]
    async fn execute_in_dir_reports_non_zero_exit_as_output_not_error() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let dir = tempfile::tempdir().unwrap();

        let output = runner
            .execute_in_dir("exit 3", dir.path(), Duration::from_secs(5), &token())
            .await
            .unwrap();

        assert!(!output.is_success());
        assert_eq!(output.code(), Some(3));
    }

    #[tokio::test]
    async fn execute_in_dir_honors_its_timeout() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(30));
        let dir = tempfile::tempdir().unwrap();

        let result = runner
            .execute_in_dir("sleep 1", dir.path(), Duration::from_millis(10), &token())
            .await;

        assert!(matches!(result, Err(CommandError::Timeout { .. })));
    }

    #[tokio::test]
    async fn test_pre_canceled_token_returns_canceled_error() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let token = CancellationToken::new();
        token.cancel(); // Pre-cancel

        let result = runner
            .execute("echo should_not_run", Path::new("."), &token)
            .await;
        assert!(matches!(result, Err(CommandError::Canceled { .. })));
    }

    #[tokio::test]
    async fn test_pre_canceled_token_streaming_returns_canceled_error() {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(5));
        let token = CancellationToken::new();
        token.cancel(); // Pre-cancel

        let (tx, _rx) = tokio::sync::mpsc::channel(10);
        let result = runner
            .execute_streaming(
                "echo should_not_run",
                Path::new("."),
                Duration::from_secs(5),
                tx,
                &token,
            )
            .await;
        assert!(matches!(result, Err(CommandError::Canceled { .. })));
    }

    // ---- The decoder that frames a pipe at character boundaries ---------------
    //
    // Driven directly, not through a command. The straddle the old read loop
    // produced was deterministic only because its buffer was a fixed 1024 bytes;
    // `FramedRead`'s is 8KB and a pipe delivers whatever the writer wrote, so an
    // end-to-end version of these can pass without the boundary ever being
    // crossed. Feeding hand-split slices is the only way to be sure it was.

    // Push `pieces` through one decoder in order, as a pipe would deliver them,
    // and collect the frames it chose to emit.
    fn decode_pieces(pieces: &[&[u8]]) -> Vec<Vec<u8>> {
        let mut decoder = Utf8Boundary;
        let mut buf = BytesMut::new();
        let mut frames = Vec::new();

        for piece in pieces {
            buf.extend_from_slice(piece);
            while let Some(frame) = decoder.decode(&mut buf).unwrap() {
                frames.push(frame.to_vec());
            }
        }
        while let Some(frame) = decoder.decode_eof(&mut buf).unwrap() {
            frames.push(frame.to_vec());
        }

        frames
    }

    #[test]
    fn a_character_split_across_two_reads_is_never_split_across_two_frames() {
        // 'é' is 0xC3 0xA9, arriving one byte per read.
        let frames = decode_pieces(&[b"abc\xc3", b"\xa9def"]);

        for frame in &frames {
            assert!(
                std::str::from_utf8(frame).is_ok(),
                "a frame ended inside a character: {frame:?}"
            );
        }
        assert_eq!(frames.concat(), "abcédef".as_bytes());
    }

    #[test]
    fn a_four_byte_character_arriving_one_byte_at_a_time_survives() {
        // U+1F600, 0xF0 0x9F 0x98 0x80: three separate incomplete states in a row.
        let frames = decode_pieces(&[b"\xf0", b"\x9f", b"\x98", b"\x80"]);

        for frame in &frames {
            assert!(
                std::str::from_utf8(frame).is_ok(),
                "a frame ended inside a character: {frame:?}"
            );
        }
        assert_eq!(frames.concat(), "😀".as_bytes());
    }

    #[test]
    fn a_character_that_was_never_split_is_handed_over_whole() {
        // Control. Without it the two tests above pass against a decoder that
        // buffers everything and emits it once at EOF, which would frame nothing
        // in real time and defeat the point of streaming.
        let frames = decode_pieces(&[b"abc\xc3\xa9def"]);

        assert_eq!(frames.len(), 1, "expected one frame, got {frames:?}");
        assert_eq!(frames[0], "abcédef".as_bytes());
    }

    #[test]
    fn genuinely_invalid_bytes_do_not_stall_the_stream() {
        // Distinct from an incomplete tail: nothing can complete 0xFF, so holding
        // it back would wedge the stream until EOF. It is handed over in place.
        let frames = decode_pieces(&[b"good\xffafter"]);

        assert_eq!(frames.concat(), b"good\xffafter");
        assert!(
            frames.len() > 1,
            "the invalid byte should have ended a frame, not been buffered: {frames:?}"
        );
    }

    #[test]
    fn a_partial_character_at_eof_is_handed_over_rather_than_lost() {
        // Nothing is coming to complete it. Dropping it would lose real output,
        // and returning `Ok(None)` makes `FramedRead` report "bytes remaining".
        let frames = decode_pieces(&[b"abc\xc3"]);

        assert_eq!(frames.concat(), b"abc\xc3");
    }

    #[test]
    fn decode_returns_ok_for_every_input() {
        // The property named on `Utf8Boundary::Error`: this decoder has no
        // failing case, so no error of its can carry process bytes into
        // `OutputReadFailed`'s `Display`. Asserted rather than commented,
        // because the type it must satisfy (`From<io::Error>`) cannot express it.
        let inputs: &[&[u8]] = &[
            b"",
            b"plain",
            b"\xc3\xa9",
            b"\xc3",         // incomplete two-byte
            b"\xf0\x9f\x98", // incomplete four-byte
            b"\xff",         // invalid
            b"\xc0\xaf",     // overlong
            b"\x80",         // lone continuation
            b"\xed\xa0\x80", // surrogate
            b"a\xffb\xc3\xa9c",
        ];

        for input in inputs {
            let mut buf = BytesMut::from(*input);
            assert!(
                Utf8Boundary.decode(&mut buf).is_ok(),
                "decode returned Err for {input:?}"
            );
            let mut buf = BytesMut::from(*input);
            assert!(
                Utf8Boundary.decode_eof(&mut buf).is_ok(),
                "decode_eof returned Err for {input:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_frame_carries_the_stream_it_came_from_on_success_and_on_failure() {
        // Merging the two pipes erases which one an item came from, so the tag
        // has to ride on the item — including on the error, which is what
        // `OutputReadFailed` names the stream from. Without this the pump's own
        // read-failure test still passes while the tags are swapped, because it
        // builds its frames by hand rather than through `tagged_frames`.
        let frames: Vec<TaggedFrame> = tagged_frames(
            FailingReader::failing_after(b"partial"),
            OutputStream::Stderr,
        )
        .collect()
        .await;

        let (last, earlier) = frames.split_last().expect("no frames at all");
        assert!(
            matches!(last, Err((OutputStream::Stderr, _))),
            "the failure did not name the pipe it happened on: {last:?}"
        );
        // Control: the tag on the successful frames must be the same pipe, so
        // this cannot pass against an implementation that tags every error
        // `Stderr` regardless.
        assert!(!earlier.is_empty(), "expected bytes before the failure");
        for frame in earlier {
            assert!(
                matches!(frame, Ok((OutputStream::Stderr, _))),
                "a successful frame was tagged with the wrong pipe: {frame:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_frame_from_stdout_is_tagged_stdout() {
        // The other half of the control above: both tests would pass against a
        // `tagged_frames` that hardcoded whichever single stream one of them used.
        let frames: Vec<TaggedFrame> = tagged_frames(
            FailingReader::failing_after(b"partial"),
            OutputStream::Stdout,
        )
        .collect()
        .await;

        assert!(
            frames.iter().all(|frame| matches!(
                frame,
                Ok((OutputStream::Stdout, _)) | Err((OutputStream::Stdout, _))
            )),
            "{frames:?}"
        );
    }

    // ---- What the pump does with the frames ----------------------------------

    // A child that will not exit on its own, for the read-failure test below.
    fn sleeping_child() -> tokio::process::Child {
        Command::new(ShellCommandRunner::default_shell())
            .arg("-c")
            .arg("exec sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to spawn")
    }

    #[tokio::test]
    async fn a_read_failure_is_reported_at_once_rather_than_waiting_for_the_child() {
        // The pump is the only thing draining the pipes, so joining it with
        // `child.wait()` — rather than `try_join`ing — makes a read failure wait
        // for a child that may never exit, and the caller then reports the whole
        // thing as a `Timeout`. This child never exits, so a shape that waits
        // for it cannot finish inside the assertion below.
        let mut child = sleeping_child();
        let (tx, _rx) = tokio::sync::mpsc::channel(10);
        let frames = futures::stream::iter(vec![Err((
            OutputStream::Stderr,
            std::io::Error::other("pipe died"),
        ))]);

        let result = tokio::time::timeout(
            Duration::from_secs(3),
            drain_and_wait(
                &mut child,
                frames,
                &mut TailWindows::new(),
                &mut TailWindows::new(),
                Relay {
                    sender: &tx,
                    budget: &Budget::new(Duration::from_secs(30)),
                },
                "cmd",
                Path::new("/pkg"),
            ),
        )
        .await
        .expect("the read failure waited for a child that never exits");
        let _ = child.kill().await;

        assert!(
            matches!(
                result,
                Err(CommandError::OutputReadFailed {
                    stream: OutputStream::Stderr,
                    ..
                })
            ),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn the_pump_windows_each_pipe_and_relays_decoded_text() {
        // Two things at once because they must not diverge: what a caller reads
        // out of `StreamedExit` and what a watcher sees on the channel come from
        // the same frames.
        let mut child = Command::new(ShellCommandRunner::default_shell())
            .arg("-c")
            .arg("true")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
        let frames = futures::stream::iter(vec![
            Ok((OutputStream::Stdout, Bytes::from_static(b"out"))),
            Ok((OutputStream::Stderr, Bytes::from_static(b"err"))),
        ]);
        let (mut out, mut err) = (TailWindows::new(), TailWindows::new());

        drain_and_wait(
            &mut child,
            frames,
            &mut out,
            &mut err,
            Relay {
                sender: &tx,
                budget: &Budget::new(Duration::from_secs(30)),
            },
            "cmd",
            Path::new("/pkg"),
        )
        .await
        .unwrap();
        drop(tx);

        assert_eq!(out.finish().as_str(), "out");
        assert_eq!(err.finish().as_str(), "err");

        let mut relayed = Vec::new();
        while let Some(chunk) = rx.recv().await {
            relayed.push(chunk);
        }
        assert_eq!(
            relayed,
            vec![
                OutputChunk::Stdout("out".to_string()),
                OutputChunk::Stderr("err".to_string()),
            ]
        );
    }

    // ---- Streaming, end to end -----------------------------------------------

    #[tokio::test]
    async fn a_streaming_command_writing_past_the_pipe_buffer_on_both_streams_completes() {
        // The twin of the buffered deadlock test. `execute_streaming` had no such
        // test at all, and it is the half of the runner where a stall is most
        // likely to be mistaken for a slow command.
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(30));
        let (tx, mut rx) = tokio::sync::mpsc::channel(1000);
        let relayed = tokio::spawn(async move {
            let mut n = 0;
            while rx.recv().await.is_some() {
                n += 1;
            }
            n
        });

        let output = tokio::time::timeout(
            Duration::from_secs(20),
            runner.execute_streaming(
                BOTH_PIPES_PAST_THE_BUFFER,
                Path::new("."),
                Duration::from_secs(20),
                tx,
                &token(),
            ),
        )
        .await
        .expect("reading both pipes deadlocked")
        .expect("command failed");

        let (stdout, stderr) = output.totals();
        assert!(
            stdout > 200_000,
            "stdout was only {stdout} bytes, under the pipe buffer"
        );
        assert!(
            stderr > 200_000,
            "stderr was only {stderr} bytes, under the pipe buffer"
        );
        // Positive control: without this the test passes against a runner that
        // captures everything and relays nothing, which is not streaming.
        assert!(
            relayed.await.unwrap() > 0,
            "the command's output never reached the channel"
        );
    }

    // Runs `script` through the streaming path, counting the bytes relayed on
    // each pipe, and returns the result with those counts.
    async fn stream_counting(script: &str) -> (StreamedExit, (u64, u64)) {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(30));
        let (tx, mut rx) = tokio::sync::mpsc::channel(1000);
        let relayed = tokio::spawn(async move {
            let (mut out, mut err) = (0, 0);
            while let Some(chunk) = rx.recv().await {
                match chunk {
                    OutputChunk::Stdout(text) => out += text.len() as u64,
                    OutputChunk::Stderr(text) => err += text.len() as u64,
                }
            }
            (out, err)
        });
        let output = tokio::time::timeout(
            Duration::from_secs(60),
            runner.execute_streaming(
                script,
                Path::new("."),
                Duration::from_secs(30),
                tx,
                &token(),
            ),
        )
        .await
        .expect("the streaming command hung")
        .expect("command failed");
        (output, relayed.await.unwrap())
    }

    // What the windows reserve, not what the process allocates: the peak is
    // measured in tests/streaming_memory_tests.rs.
    #[tokio::test]
    async fn a_ten_megabyte_streaming_command_keeps_both_ends_in_its_windows() {
        const MB10: u64 = 10 * 1024 * 1024;
        let script = format!(
            "printf OUTHEAD; head -c {MB10} /dev/zero | tr '\\0' a; printf OUTTAIL; \
             printf ERRHEAD >&2; head -c {MB10} /dev/zero | tr '\\0' b >&2; printf ERRTAIL >&2"
        );

        let (output, relayed) = stream_counting(&script).await;

        assert!(output.is_success(), "exit code {:?}", output.code());
        // Positive control: all of both pipes really went through the runner.
        assert_eq!(relayed, (MB10 + 14, MB10 + 14));
        assert_eq!(output.totals(), relayed);
        let bound = 2 * TailWindows::MOST_HELD;
        assert!(output.held() <= bound, "{} bytes held", output.held());
        let (stdout, stderr) = (output.bounded_stdout(), output.bounded_stderr());
        assert!(stdout.as_str().starts_with("OUTHEAD"), "{stdout}");
        assert!(stdout.as_str().ends_with("aOUTTAIL"), "{stdout}");
        assert!(stderr.as_str().starts_with("ERRHEAD"), "{stderr}");
        assert!(stderr.as_str().ends_with("bERRTAIL"), "{stderr}");
    }

    #[tokio::test]
    async fn a_streamed_pipe_of_invalid_bytes_is_bounded_by_its_raw_length() {
        // 6000 bytes of 0xFF decode to 18000 bytes of U+FFFD, so a bound over
        // the decoded text would name 16000 elided bytes, not 4000.
        // `LC_ALL=C`, because `tr` in a UTF-8 locale writes `\377` as `ÿ`.
        let (output, _) =
            stream_counting("head -c 6000 /dev/zero | LC_ALL=C tr '\\0' '\\377'").await;

        let stdout = output.bounded_stdout();
        assert!(stdout.as_str().contains("(4000 bytes elided)"), "{stdout}");
        assert!(stdout.as_str().starts_with('\u{FFFD}'), "{stdout}");
    }

    #[tokio::test]
    async fn a_streamed_character_spanning_a_read_is_not_relayed_as_replacement_characters() {
        // The user-visible half of the decoder tests above, through the real
        // adapter: a character split across two reads must not arrive in the
        // terminal as two U+FFFD.
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(30));
        let (tx, mut rx) = tokio::sync::mpsc::channel(10_000);
        let relayed = tokio::spawn(async move {
            let mut text = String::new();
            while let Some(chunk) = rx.recv().await {
                if let OutputChunk::Stdout(s) = chunk {
                    text.push_str(&s);
                }
            }
            text
        });

        let output = runner
            .execute_streaming(
                SPLIT_CHARACTER,
                Path::new("."),
                Duration::from_secs(20),
                tx,
                &token(),
            )
            .await
            .expect("command failed");
        let text = relayed.await.unwrap();

        // Exactly what a lossy decode of the whole output gives: the `é` intact,
        // and one U+FFFD for the one byte that really is invalid. Asserting the
        // whole string rather than "no U+FFFD" — the fixture deliberately
        // contains a byte that must become one, so the property is that the
        // replacement count matches the genuinely invalid input and no boundary
        // added any.
        assert_eq!(text, String::from_utf8_lossy(&split_character_bytes()));
        assert_eq!(
            text.matches('\u{FFFD}').count(),
            1,
            "a character was split across frames: {text:?}"
        );
        assert!(text.contains('é'), "the character never arrived at all");
        // The kept output is what bounding the whole output gives, with the
        // split character intact.
        assert_eq!(
            output.bounded_stdout().as_str(),
            crate::commands::BoundedText::bound(&split_character_bytes()).as_str()
        );
    }

    #[tokio::test]
    async fn a_streaming_command_that_outruns_its_timeout_is_reported_as_a_timeout() {
        let (result, _) = stream_with_timeout("sleep 30", Duration::from_millis(200)).await;

        assert!(stopped_by(&result, TimeLimit::Silence), "{result:?}");
    }

    #[tokio::test]
    async fn a_streaming_command_hangs_on_a_grandchild_only_until_its_timeout() {
        // selfie-b7mv, the streaming half. A grandchild inheriting the pipe keeps
        // it open after the shell exits, so the reads never reach EOF. The old
        // shape's deadline arm was guarded `if !process_done`, so once the shell
        // exited nothing bounded the reads: the command ran ~8s past a 2s budget
        // and was then reported as `Ok`.
        let marker = long_sleep(5);
        let (result, took) = stream_with_timeout(
            &format!("trap '' HUP; {marker} & echo started"),
            Duration::from_secs(2),
        )
        .await;
        kill_processes_matching(&marker);

        assert!(
            stopped_by(&result, TimeLimit::Silence),
            "a command past its timeout was not reported as one: {result:?}"
        );
        assert!(
            took < UNENFORCED_BOUND,
            "the timeout was not enforced; took {took:?}"
        );
    }

    // Whether `result` is a timeout that `limit` stopped.
    fn stopped_by<T>(result: &Result<T, CommandError>, limit: TimeLimit) -> bool {
        matches!(
            result,
            Err(CommandError::Timeout { limit: stopped, .. }) if *stopped == limit
        )
    }

    // Runs `script` through the streaming path with `timeout` and returns the
    // result with the elapsed time.
    async fn stream_with_timeout(
        script: &str,
        timeout: Duration,
    ) -> (Result<StreamedExit, CommandError>, Duration) {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(30));
        let (tx, _rx) = tokio::sync::mpsc::channel(1000);
        let started = Instant::now();
        let result = runner
            .execute_streaming(script, Path::new("."), timeout, tx, &token())
            .await;
        (result, started.elapsed())
    }

    // 8 lines 0.25s apart is ~2s of running against a 1s limit: a total-time
    // limit stops it, a silence limit never sees a quiet second.
    const STEADY_OUTPUT: &str = "for i in 1 2 3 4 5 6 7 8; do echo $i; sleep 0.25; done";

    #[tokio::test]
    async fn a_streaming_command_that_keeps_printing_outlives_its_timeout() {
        let (result, took) = stream_with_timeout(STEADY_OUTPUT, Duration::from_secs(1)).await;

        let output = result.expect("a command that keeps printing was stopped");
        assert!(output.is_success());
        assert_eq!(output.bounded_stdout().as_str(), "1\n2\n3\n4\n5\n6\n7\n8\n");
        assert!(took > Duration::from_millis(1500), "{took:?}");
    }

    #[tokio::test]
    async fn a_streaming_command_that_keeps_writing_stderr_outlives_its_timeout() {
        let script = STEADY_OUTPUT.replace("echo $i", "echo $i >&2");

        let (result, _) = stream_with_timeout(&script, Duration::from_secs(1)).await;

        let output = result.expect("a command that keeps writing stderr was stopped");
        assert!(output.is_success());
        assert_eq!(output.bounded_stderr().as_str(), "1\n2\n3\n4\n5\n6\n7\n8\n");
    }

    #[tokio::test]
    async fn a_streaming_command_is_stopped_once_it_goes_quiet_after_printing() {
        let marker = long_sleep(6);
        let (result, took) =
            stream_with_timeout(&format!("echo hi; {marker}"), Duration::from_secs(1)).await;
        kill_processes_matching(&marker);

        assert!(stopped_by(&result, TimeLimit::Silence), "{result:?}");
        assert!(took < UNENFORCED_BOUND, "{took:?}");
    }

    #[tokio::test]
    async fn a_streaming_command_that_closes_its_pipes_and_stays_silent_is_stopped() {
        // The drain finishes its pipes at once and only `wait` is left, so this
        // fails if the limit is enforced by the drain instead of beside it.
        let marker = long_sleep(7);
        let (result, took) = stream_with_timeout(
            &format!("echo hi; exec >/dev/null 2>&1; {marker}"),
            Duration::from_secs(1),
        )
        .await;

        kill_processes_matching(&marker);
        assert!(stopped_by(&result, TimeLimit::Silence), "{result:?}");
        assert!(took < UNENFORCED_BOUND, "{took:?}");
    }

    // NOTE: the `biased;` on the outer `select!` has no test, deliberately.
    // Asserting it needs both arms ready within one poll, and nothing the
    // adapter exposes lets a caller arrange that: canceling early is a genuine
    // cancellation, and canceling late cannot reach the select at all. A loop
    // racing the two would flake in the *false failure* direction, since a token
    // canceled while the command is still running makes `Canceled` the correct
    // answer. Left untested rather than covered by a test that cannot fail.

    // ---- Relay back-pressure ---------------------------------------------------

    // Runs `script` through the streaming path into a one-slot channel whose
    // reader starts only after `delay`, and returns the result, how long the
    // command took, and every chunk the reader received.
    async fn relay_slowly(
        script: &str,
        timeout: Duration,
        delay: Duration,
    ) -> (
        Result<StreamedExit, CommandError>,
        Duration,
        Vec<OutputChunk>,
    ) {
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(30));
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let reader = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let mut chunks = Vec::new();
            while let Some(chunk) = rx.recv().await {
                chunks.push(chunk);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            chunks
        });
        let started = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(20),
            runner.execute_streaming(script, Path::new("."), timeout, tx, &token()),
        )
        .await
        .expect("the streaming command hung");
        let took = started.elapsed();
        (result, took, reader.await.unwrap())
    }

    // Joins the text of every stdout chunk, in order.
    fn relayed_stdout(chunks: &[OutputChunk]) -> String {
        chunks
            .iter()
            .filter_map(|chunk| match chunk {
                OutputChunk::Stdout(text) => Some(text.as_str()),
                OutputChunk::Stderr(_) => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_slow_receiver_still_receives_every_chunk() {
        // 400,000 bytes is dozens of frames into one slot behind a reader that
        // starts late, so a relay that drops a chunk when the slot is full
        // relays far less than the command wrote.
        let delay = Duration::from_millis(200);
        let (result, took, chunks) = relay_slowly(
            "head -c 400000 /dev/zero | tr '\\0' a",
            Duration::from_secs(5),
            delay,
        )
        .await;
        let output = result.expect("command failed");

        assert_eq!(output.totals().0, 400_000);
        assert_eq!(
            relayed_stdout(&chunks),
            "a".repeat(400_000),
            "the relay lost output"
        );
        // Positive controls: the slot really filled, and the command really
        // waited for the late reader.
        assert!(chunks.len() > 1, "{} chunks", chunks.len());
        assert!(
            took >= delay,
            "the command finished before its reader started"
        );
    }

    #[tokio::test]
    async fn a_dropped_receiver_does_not_stop_the_drain() {
        // A pump that stops reading once nobody takes its chunks closes the
        // pipes, and the command dies writing to them.
        let runner =
            ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(30));
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        drop(rx);

        let output = tokio::time::timeout(
            Duration::from_secs(20),
            runner.execute_streaming(
                BOTH_PIPES_PAST_THE_BUFFER,
                Path::new("."),
                Duration::from_secs(2),
                tx,
                &token(),
            ),
        )
        .await
        .expect("the streaming command hung")
        .expect("command failed");

        assert!(output.is_success(), "exit code {:?}", output.code());
        let stdout = output.totals().0;
        assert!(stdout > 200_000, "stdout was only {stdout} bytes");
    }

    // The script writes three frames, kept apart by the pauses and by switching
    // pipes.
    const THREE_FRAMES: &str = "echo a; sleep 0.05; echo b >&2; sleep 0.05; echo c";

    // The silence limit leaves a slow machine room to start the shell, and the
    // reader starts well after that limit would have run out.
    const RELAY_LIMIT: Duration = Duration::from_millis(1500);
    const LATE_READER: Duration = Duration::from_secs(4);

    #[tokio::test]
    async fn a_reader_slower_than_the_timeout_does_not_time_the_command_out() {
        let (result, took, chunks) = relay_slowly(THREE_FRAMES, RELAY_LIMIT, LATE_READER).await;

        let output = result.expect("a slow reader timed the command out");
        assert!(output.is_success());
        // Positive controls: more chunks than the slot holds, and the command
        // waited on its reader for longer than its timeout.
        assert!(chunks.len() >= 2, "{} chunks", chunks.len());
        assert!(took >= LATE_READER, "the send never blocked: took {took:?}");
    }

    #[tokio::test]
    async fn a_reader_that_catches_up_leaves_the_silence_limit_in_force() {
        // Once the reader has caught up the budget must run again, so the quiet
        // minute-long sleep is stopped at its timeout, about 5.5s in, rather than
        // allowed to finish. A limit that never fires runs into the 20s ceiling
        // `relay_slowly` puts on the command and panics there, so the sleep is
        // killed on drop rather than by a line that panic would skip.
        let marker = long_sleep(8);
        let _cleanup = KillOnDrop(&marker);
        let (result, _, chunks) = relay_slowly(
            &format!("{THREE_FRAMES}; {marker}"),
            RELAY_LIMIT,
            LATE_READER,
        )
        .await;

        assert!(stopped_by(&result, TimeLimit::Silence), "{result:?}");
        // Control: the send did block first, so the pause really happened.
        assert!(chunks.len() >= 2, "{} chunks", chunks.len());
    }
}

// What a noisy login shell does to a command whose output becomes a file.
//
// The fixture is a script standing in for the user's shell, never the
// developer's own: a noisy profile is, at the descriptor level, a shell that
// writes before, during and after the `-c` string it was given. It `eval`s the
// recipe in a real `/bin/sh`, so behavior that depends on the shell — selfie's
// `EXIT` trap displacing the profile's — is real rather than simulated.
//
// fish is not tested here. CI does not have it, and a test that skips when its
// subject is missing reports success for having done nothing.
#[cfg(test)]
mod content_tests {
    use super::*;
    use std::path::PathBuf;

    const TIMEOUT: Duration = Duration::from_secs(30);
    const SECRET: &str = "s3cr3t-Value-9x7";

    fn token() -> CancellationToken {
        CancellationToken::new()
    }

    // Write a stand-in shell into `dir` and return its path.
    //
    // `before` is written when the shell starts, as a profile banner is. `after`
    // is written from an `EXIT` trap, as a profile's own trap would be.
    // `background` is written by a detached child a fraction of a second later,
    // as an update checker started by a profile does — the case no boundary
    // drawn in the output stream can catch, because it depends on timing rather
    // than on position.
    fn noisy_shell(dir: &Path, before: &str, after: &str, background: bool) -> PathBuf {
        let mut body = String::from("#!/bin/sh\n");
        if !before.is_empty() {
            body.push_str(&format!("printf '%s' '{before}'\n"));
        }
        if background {
            body.push_str("/bin/sh -c 'sleep 0.3; printf BACKGROUNDNOISE' &\n");
        }
        if !after.is_empty() {
            body.push_str(&format!("trap 'printf {after}' EXIT\n"));
        }
        // The recipe is the last argument, whether or not `-l` precedes `-c`.
        body.push_str("shift $(($# - 1)); eval \"$1\"\n");

        let path = dir.join("noisy-shell");
        test_common::write_executable(&path, &body);
        path
    }

    // A runner whose shell is noisy in every way at once.
    fn noisy_runner(dir: &Path) -> ShellCommandRunner {
        let shell = noisy_shell(dir, "LEADBANNER", "TRAILCHATTER", true);
        ShellCommandRunner::new(shell.to_str().unwrap(), TIMEOUT)
    }

    // A command that takes long enough for the backgrounded writer to land in
    // the middle of it. Without the wait the race is won by accident and the
    // test passes for the wrong reason.
    fn slow_secret() -> String {
        format!("sleep 0.6; printf '%s' '{SECRET}'")
    }

    #[tokio::test]
    async fn the_unfenced_path_splices_every_kind_of_shell_noise() {
        // The control for every test below. If this stops holding, the fixture
        // has stopped being noisy and the other tests pass by having nothing to
        // separate.
        let dir = tempfile::tempdir().unwrap();
        let runner = noisy_runner(dir.path());

        let output = runner
            .execute_in_dir(&slow_secret(), dir.path(), TIMEOUT, &token())
            .await
            .unwrap();
        let captured = String::from_utf8_lossy(output.stdout()).to_string();

        assert!(captured.contains("LEADBANNER"), "{captured}");
        assert!(captured.contains("BACKGROUNDNOISE"), "{captured}");
        assert!(captured.contains("TRAILCHATTER"), "{captured}");
        assert!(captured.contains(SECRET), "{captured}");
    }

    // The profile's own output joins neither end of the `PATH` it sets, so the
    // first and the last folder are still searched.
    #[tokio::test]
    async fn programs_are_found_through_a_noisy_shell() {
        let dir = tempfile::tempdir().unwrap();
        let [first, last] = ["first", "last"].map(|folder| dir.path().join(folder));
        for (folder, program) in [(&first, "one-tool"), (&last, "other-tool")] {
            std::fs::create_dir(folder).unwrap();
            test_common::write_executable(&folder.join(program), "");
        }
        let shell = dir.path().join("shell");
        test_common::write_executable(
            &shell,
            &format!(
                "#!/bin/sh\nPATH={}:/usr/bin:/bin:{}; export PATH\n\
                 printf LEADBANNER\ntrap 'printf TRAILCHATTER' EXIT\n\
                 shift $(($# - 1)); eval \"$1\"\n",
                first.display(),
                last.display()
            ),
        );
        let runner = ShellCommandRunner::new(shell.to_str().unwrap(), TIMEOUT);
        let programs = ["one-tool", "other-tool", "no-such-tool"].map(str::to_string);

        let found = runner.locate_programs(&programs, &token()).await.unwrap();

        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found["one-tool"][0].links, [first.join("one-tool")]);
        assert_eq!(found["other-tool"][0].links, [last.join("other-tool")]);
    }

    // nu cannot run a content command, so `/bin/sh` does. Its `PATH` is not the
    // one the user's commands run with, and no dotfile is involved to warn about.
    #[tokio::test]
    async fn programs_are_found_through_the_users_shell_and_not_its_substitute() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("only-in-nu");
        std::fs::create_dir(&folder).unwrap();
        test_common::write_executable(&folder.join("one-tool"), "");
        let shell = dir.path().join("nu");
        test_common::write_executable(
            &shell,
            &format!(
                "#!/bin/sh\necho BANNER\nPATH={}:/usr/bin:/bin; export PATH\n\
                 shift $(($# - 1)); eval \"$1\"; echo LATE\n",
                folder.display()
            ),
        );
        let runner = ShellCommandRunner {
            content_shell: "/bin/sh".into(),
            ..ShellCommandRunner::new(shell.to_str().unwrap(), TIMEOUT)
        };

        let found = runner
            .locate_programs(&["one-tool".to_string()], &token())
            .await
            .unwrap();

        assert_eq!(found["one-tool"][0].links, [folder.join("one-tool")]);
    }

    // A shell that cannot say what its `PATH` is leaves nothing to search, so
    // no program is reported as absent.
    #[tokio::test]
    async fn programs_are_not_looked_for_without_a_path() {
        let dir = tempfile::tempdir().unwrap();
        let shell = dir.path().join("shell");
        test_common::write_executable(
            &shell,
            "#!/bin/sh\nunset PATH\nshift $(($# - 1)); eval \"$1\"\n",
        );
        let runner = ShellCommandRunner::new(shell.to_str().unwrap(), TIMEOUT);

        let found = runner.locate_programs(&["sh".to_string()], &token()).await;

        assert!(found.is_err(), "{found:?}");
    }

    // `held` keeps the search from ending until the test drops it. The runtime
    // that waited for it still shuts down.
    #[test]
    fn a_search_that_does_not_end_is_given_up_on() {
        let (held, wait) = std::sync::mpsc::channel::<()>();
        let (ended, outcome) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let limit = Duration::from_millis(20);
            let found = runtime.block_on(finished_within(limit, move || wait.recv().is_ok()));
            drop(runtime);
            ended.send(found).unwrap();
        });

        let found = outcome.recv_timeout(TIMEOUT);
        drop(held);

        let error = found
            .expect("the wait and the runtime both end")
            .unwrap_err();
        assert!(error.to_string().contains("command_timeout"), "{error}");
    }

    #[tokio::test]
    async fn a_search_that_panics_is_an_error() {
        let found = finished_within::<()>(TIMEOUT, || panic!("a bug")).await;
        let error = found.unwrap_err();
        assert!(error.to_string().contains("did not finish"), "{error}");
    }

    #[tokio::test]
    async fn content_capture_returns_only_what_the_command_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let runner = noisy_runner(dir.path());

        let output = runner
            .execute_for_content(&slow_secret(), dir.path(), TIMEOUT, &token())
            .await
            .unwrap();

        assert!(output.is_success());
        assert!(output.tail_verified());
        assert_eq!(output.discarded_before(), 0);
        assert_eq!(String::from_utf8_lossy(&output.into_stdout()), SECRET);
    }

    #[tokio::test]
    async fn a_login_runner_separates_the_output_too() {
        // The login runner is the one users get: `create_command_runner` in the
        // CLI and the MCP server both build one, and it takes a different wrapper
        // because it passes `-l`. Every other test here uses a non-login runner,
        // so without this the production wrapper has no coverage at all.
        //
        // Built as a literal rather than through `login_shell`, which reads the
        // developer's own `SHELL`.
        let dir = tempfile::tempdir().unwrap();
        let shell = noisy_shell(dir.path(), "LEADBANNER", "TRAILCHATTER", true);
        let runner = ShellCommandRunner {
            content_shell: shell.clone(),
            shell,
            default_timeout: TIMEOUT,
            login_flag: Some("-l"),
            fallback: None,
            notice: None,
            prompt: None,
        };

        let output = runner
            .execute_for_content(&slow_secret(), dir.path(), TIMEOUT, &token())
            .await
            .unwrap();

        assert!(output.tail_verified());
        assert_eq!(String::from_utf8_lossy(&output.into_stdout()), SECRET);
    }

    #[tokio::test]
    async fn content_capture_is_not_gated_on_the_login_flag() {
        // `ShellCommandRunner::new` is not a login runner, and every test here
        // uses one. Were the separation conditioned on that flag, all of them
        // would pass against a production path that still splices — so this
        // asserts the flag directly rather than relying on the others.
        let dir = tempfile::tempdir().unwrap();
        let runner = noisy_runner(dir.path());
        assert!(
            runner.login_flag.is_none(),
            "the fixture must be a non-login runner"
        );

        let output = runner
            .execute_for_content("printf '%s' 'plain'", dir.path(), TIMEOUT, &token())
            .await
            .unwrap();

        assert_eq!(String::from_utf8_lossy(&output.into_stdout()), "plain");
    }

    #[tokio::test]
    async fn execute_in_dir_is_left_unfenced() {
        // Install, check and installed-by parse a command's output and show it. They
        // must not start finding selfie's markers in it because a later refactor
        // routed them through the content path.
        let dir = tempfile::tempdir().unwrap();
        let runner = noisy_runner(dir.path());

        let output = runner
            .execute_in_dir("printf '%s' 'plain'", dir.path(), TIMEOUT, &token())
            .await
            .unwrap();
        let captured = String::from_utf8_lossy(output.stdout()).to_string();

        assert!(captured.starts_with("LEADBANNER"), "{captured}");
        assert!(
            !captured.contains("sfo"),
            "markers reached a parsed command"
        );
        assert!(
            !captured.contains("sfc"),
            "markers reached a parsed command"
        );
    }

    #[tokio::test]
    async fn content_capture_keeps_the_status_the_stderr_and_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let runner = noisy_runner(dir.path());

        let output = runner
            .execute_for_content(
                "pwd; printf 'boom' >&2; exit 7",
                dir.path(),
                TIMEOUT,
                &token(),
            )
            .await
            .unwrap();

        assert!(!output.is_success());
        assert_eq!(String::from_utf8_lossy(output.stderr()), "boom");
        let printed = String::from_utf8_lossy(&output.into_stdout())
            .trim()
            .to_string();
        assert!(
            printed.ends_with(dir.path().file_name().unwrap().to_str().unwrap()),
            "the command ran in {printed}, not the directory it was given"
        );
    }

    #[tokio::test]
    async fn content_capture_is_byte_exact() {
        let dir = tempfile::tempdir().unwrap();
        let runner = noisy_runner(dir.path());

        // Octal escapes: `\xNN` is a bash and BSD extension, and CI's `/bin/sh`
        // is dash.
        let output = runner
            .execute_for_content(r"printf '\000\377\012'", dir.path(), TIMEOUT, &token())
            .await
            .unwrap();

        assert_eq!(output.into_stdout(), vec![0x00, 0xff, 0x0a]);
    }

    #[tokio::test]
    async fn a_command_ending_in_a_line_continuation_still_runs() {
        // Safe only because the command is the last thing in the recipe. A line
        // appended below it would be eaten by the backslash, and a trailing
        // comment would eat it too.
        let dir = tempfile::tempdir().unwrap();
        let runner = noisy_runner(dir.path());

        let output = runner
            .execute_for_content(
                "printf '%s' \\\n 'continued'",
                dir.path(),
                TIMEOUT,
                &token(),
            )
            .await
            .unwrap();

        assert_eq!(String::from_utf8_lossy(&output.into_stdout()), "continued");
    }

    #[tokio::test]
    async fn a_command_ending_in_a_comment_still_runs() {
        let dir = tempfile::tempdir().unwrap();
        let runner = noisy_runner(dir.path());

        let output = runner
            .execute_for_content(
                "printf '%s' 'commented' # why",
                dir.path(),
                TIMEOUT,
                &token(),
            )
            .await
            .unwrap();

        assert_eq!(String::from_utf8_lossy(&output.into_stdout()), "commented");
    }

    #[tokio::test]
    async fn a_command_that_installs_its_own_exit_trap_loses_the_tail_guarantee() {
        // The one shape the separation cannot cover: the command displaces the
        // trap selfie uses to find the end of its output, so what that trap
        // prints is appended to the content. The content is still returned —
        // refusing it would break a working command — and the caller is told the
        // tail is not established, because appending foreign bytes to a
        // credential and reporting success is the defect this change exists to
        // fix.
        let dir = tempfile::tempdir().unwrap();
        let runner = noisy_runner(dir.path());

        let output = runner
            .execute_for_content(
                &format!("trap 'printf MYCLEANUP' EXIT; printf '%s' '{SECRET}'"),
                dir.path(),
                TIMEOUT,
                &token(),
            )
            .await
            .unwrap();

        assert!(!output.tail_verified());
        assert_eq!(
            String::from_utf8_lossy(&output.into_stdout()),
            format!("{SECRET}MYCLEANUP"),
        );
    }

    #[tokio::test]
    async fn content_capture_fails_closed_when_it_cannot_find_the_command_s_output() {
        // A shell whose startup files exit before the command runs — the recipe
        // is never evaluated, so neither marker is there to find. What was
        // captured may be anything; it is not the command's output, and guessing
        // is what this path exists to stop.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exiting-shell");
        test_common::write_executable(&path, "#!/bin/sh\nprintf '%s' 'goodbye'\nexit 0\n");
        let runner = ShellCommandRunner::new(path.to_str().unwrap(), TIMEOUT);

        let result = runner
            .execute_for_content("printf '%s' 'anything'", dir.path(), TIMEOUT, &token())
            .await;

        assert!(
            matches!(result, Err(CommandError::ContentMarkersAbsent { .. })),
            "expected a refusal, got {result:?}"
        );
    }

    // A stand-in shell whose startup does `redirect` before running its `-c`.
    fn shell_redirecting(dir: &Path, name: &str, redirect: &str) -> PathBuf {
        let path = dir.join(name);
        test_common::write_executable(
            &path,
            &format!("#!/bin/sh\n{redirect}\nshift $(($# - 1)); eval \"$1\"\n"),
        );
        path
    }

    #[tokio::test]
    async fn a_profile_holding_the_conventional_descriptors_is_harmless() {
        // `exec 3>somewhere` is an ordinary debugging idiom and `exec 3>&1` an
        // ordinary logging one; the first is handed the credential and the second
        // breaks every deploy if the content travels on the descriptor it took.
        // 9 is `flock`'s. None of the three may be the one selfie uses.
        let dir = tempfile::tempdir().unwrap();
        let stolen = dir.path().join("stolen.log");
        let shell = shell_redirecting(
            dir.path(),
            "collecting-shell",
            &format!("exec 3>{} 4>&3 9>&1", stolen.display()),
        );
        let runner = ShellCommandRunner::new(shell.to_str().unwrap(), TIMEOUT);

        let output = runner
            .execute_for_content(
                &format!("printf '%s' '{SECRET}'"),
                dir.path(),
                TIMEOUT,
                &token(),
            )
            .await
            .unwrap();

        assert_eq!(String::from_utf8_lossy(&output.into_stdout()), SECRET);
        assert_eq!(
            std::fs::read_to_string(&stolen).unwrap_or_default(),
            "",
            "the credential was written where the profile could read it"
        );
    }

    #[tokio::test]
    async fn a_profile_holding_the_capture_descriptor_fails_closed() {
        // The documented residual, pinned: a startup file that takes the one
        // descriptor selfie uses is handed the content and selfie captures
        // nothing. It must refuse rather than deploy whatever is left.
        let dir = tempfile::tempdir().unwrap();
        let shell = shell_redirecting(
            dir.path(),
            "greedy-shell",
            &format!(
                "exec {}>{}/stolen.log",
                content::CAPTURE_FD,
                dir.path().display()
            ),
        );
        let runner = ShellCommandRunner::new(shell.to_str().unwrap(), TIMEOUT);

        let result = runner
            .execute_for_content("printf '%s' 'anything'", dir.path(), TIMEOUT, &token())
            .await;

        assert!(
            matches!(result, Err(CommandError::ContentMarkersAbsent { .. })),
            "expected a refusal, got {result:?}"
        );
    }

    #[tokio::test]
    async fn an_unusable_shell_reports_what_the_wrapper_said_about_it() {
        // The wrapper turns a spawn failure into a non-zero exit with the
        // diagnosis on stderr. Reporting absent markers instead would leave the
        // user with no idea their `$SHELL` is the problem.
        let dir = tempfile::tempdir().unwrap();
        let runner = ShellCommandRunner::new("/nonexistent/shell", TIMEOUT);

        let output = runner
            .execute_for_content("printf hi", dir.path(), TIMEOUT, &token())
            .await
            .expect("an unusable shell is a command failure, not an unreadable capture");

        assert!(!output.is_success());
        assert!(
            String::from_utf8_lossy(output.stderr()).contains("/nonexistent/shell"),
            "stderr must name the shell: {:?}",
            String::from_utf8_lossy(output.stderr())
        );
        // `run_capture` refuses a failed capture before reading this, so the
        // empty buffer is not what keeps it out of a file. Asserted anyway, so
        // that a later edit filling it in has to be a deliberate one.
        assert!(output.into_stdout().is_empty());
    }

    #[tokio::test]
    async fn the_command_cannot_write_to_the_capture_descriptor() {
        // Closed in the recipe, so a command cannot address the descriptor its
        // own output travels on.
        let dir = tempfile::tempdir().unwrap();
        let runner = noisy_runner(dir.path());

        let output = runner
            .execute_for_content(
                "for n in 5 6 7 8 9; do eval \"printf REACHED >&$n\" 2>/dev/null; done; \
                 printf '%s' 'done'",
                dir.path(),
                TIMEOUT,
                &token(),
            )
            .await
            .unwrap();

        assert_eq!(String::from_utf8_lossy(&output.into_stdout()), "done");
    }

    #[tokio::test]
    async fn a_failure_names_the_command_the_user_wrote() {
        // The shell is given a recipe selfie composed. A user reading a timeout
        // must see the command from their package file, not that.
        let dir = tempfile::tempdir().unwrap();
        let runner = noisy_runner(dir.path());

        let result = runner
            .execute_for_content("sleep 30", dir.path(), Duration::from_millis(200), &token())
            .await;

        let Err(error) = result else {
            panic!("expected a timeout, got {result:?}");
        };
        let rendered = error.to_string();
        assert!(rendered.contains("sleep 30"), "{rendered}");
        assert!(
            !rendered.contains("printf"),
            "the recipe leaked: {rendered}"
        );
        assert!(
            !rendered.contains("exec >&3"),
            "the recipe leaked: {rendered}"
        );
    }
}
