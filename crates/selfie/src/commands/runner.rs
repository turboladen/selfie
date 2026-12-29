//! Command execution abstractions and types
//!
//! This module provides the core abstractions for executing system commands
//! in a cross-platform manner. It implements the Command Runner port pattern
//! to allow different command execution strategies while maintaining a consistent interface.

use std::{
    borrow::Cow,
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    process::Output,
    sync::Arc,
    time::Duration,
};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::programs::ProgramCopy;
use super::redact::{Redactor, Sink, redact, redact_diff_line};
use crate::dotfile_service::diff::diff_lines;

/// A chunk of output from a running command
///
/// Represents either stdout or stderr output from a command execution.
/// This allows for streaming output processing and distinguishing between
/// standard output and error streams.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum OutputChunk {
    /// Standard output content
    Stdout(String),
    /// Standard error content
    Stderr(String),
}

/// Port for command execution, in buffered and streaming forms.
///
/// A non-zero exit is **not** an error for the `execute*` methods. It is
/// reported through the output's own `is_success`, such as
/// [`CommandOutput::is_success`] and [`StreamedExit::is_success`], so their
/// `# Errors` sections list only the ways a command fails to run to completion.
/// Those ways are the same for all of them: its working directory cannot be
/// entered ([`CommandError::WorkingDirectoryUnusable`], and then no part of it
/// runs), it cannot be started or dies part-way through, it times out, it is
/// canceled via `token`, or an output stream cannot be read to the end
/// ([`CommandError::OutputReadFailed`]). The last includes stderr on a command
/// whose correctness depends only on stdout — the runner reports what it could
/// not read, and does not decide which stream a caller cared about. Each
/// `execute*` method below names only what it adds to that set.
///
/// The buffered methods hold the command's entire output in memory, and nothing
/// bounds it. A size check applied by a caller, such as the dotfile content cap,
/// bounds what selfie compares and writes, not what it allocates.
/// [`execute_bounded`](CommandRunner::execute_bounded) and
/// [`execute_streaming`](CommandRunner::execute_streaming) keep no more of
/// each pipe than [`BoundedText::bound`] keeps of the whole pipe, however long
/// the command runs.
///
/// [`is_command_available`](CommandRunner::is_command_available) and
/// [`honors_set_e`](CommandRunner::honors_set_e) are the exceptions to both:
/// they run no command.
#[cfg_attr(any(test, feature = "with_mocks"), mockall::automock)]
pub trait CommandRunner: Send + Sync {
    /// Whether `command` exists as a filesystem executable on `PATH`.
    ///
    /// Shell builtins are not detected. Use it to confirm a package manager is
    /// present — `brew`, `npm`, `apt` — before trying to install with it.
    fn is_command_available(&self, command: &str) -> impl Future<Output = bool> + Send;

    /// Whether a script that says `set -e` stops at its first failing command
    /// when this runner runs it.
    fn honors_set_e(&self) -> bool;

    /// Run a command in `working_dir` to completion, buffering its output.
    ///
    /// For commands that produce little output and need no real-time feedback.
    /// The timeout is whatever the implementation defaults to; use
    /// [`execute_in_dir`](CommandRunner::execute_in_dir) to set one.
    ///
    /// # Errors
    ///
    /// [`CommandError`], for any of the failures listed on the trait.
    fn execute(
        &self,
        command: &str,
        working_dir: &Path,
        token: &CancellationToken,
    ) -> impl Future<Output = Result<CommandOutput, CommandError>> + Send;

    /// Like [`execute`](CommandRunner::execute), with an explicit timeout. The
    /// command is terminated if it does not finish within `timeout`. The error
    /// is [`CommandError::Timeout`] with [`TimeLimit::Total`].
    ///
    /// # Errors
    ///
    /// [`CommandError`], for any of the failures listed on the trait.
    fn execute_in_dir(
        &self,
        command: &str,
        working_dir: &Path,
        timeout: Duration,
        token: &CancellationToken,
    ) -> impl Future<Output = Result<CommandOutput, CommandError>> + Send;

    /// Like [`execute`](CommandRunner::execute), but keeping only the start and
    /// end of each pipe, however much the command prints.
    ///
    /// For a command whose exit status is the answer and whose output is only
    /// shown. A caller that reads the output for its meaning needs all of it, and
    /// so needs [`execute`](CommandRunner::execute).
    ///
    /// # Errors
    ///
    /// [`CommandError`], for any of the failures listed on the trait.
    fn execute_bounded(
        &self,
        command: &str,
        working_dir: &Path,
        token: &CancellationToken,
    ) -> impl Future<Output = Result<BoundedOutput, CommandError>> + Send;

    /// Run a command in `working_dir`, relaying stdout and stderr through
    /// `output_sender` as they arrive.
    ///
    /// For long-running commands that need real-time feedback. Every chunk is
    /// delivered while the receiver lives: a receiver that falls behind slows
    /// the command down rather than losing output. Once the receiver is gone,
    /// chunks are discarded and the command still runs to completion. Either
    /// way, the returned [`StreamedExit`] holds the exit status and each pipe
    /// bounded as [`BoundedText::bound`] bounds the whole pipe, and nothing else
    /// of the output.
    ///
    /// `timeout` bounds silence, not run time: the command is terminated once
    /// it has written nothing to stdout or stderr for `timeout`, and a command
    /// that keeps writing is never terminated by it. Time spent waiting for the
    /// receiver to take output does not count. The error is
    /// [`CommandError::Timeout`] with [`TimeLimit::Silence`].
    ///
    /// # Errors
    ///
    /// [`CommandError`], for any of the failures listed on the trait, plus
    /// failure to capture stdout or stderr from the child.
    fn execute_streaming(
        &self,
        command: &str,
        working_dir: &Path,
        timeout: Duration,
        output_sender: mpsc::Sender<OutputChunk>,
        token: &CancellationToken,
    ) -> impl Future<Output = Result<StreamedExit, CommandError>> + Send;

    /// Execute a command whose stdout becomes a file's content.
    ///
    /// Like [`execute_in_dir`](CommandRunner::execute_in_dir), except that the
    /// captured stdout is the command's **own**: an implementation running
    /// commands through a shell must return nothing the shell, the profile it
    /// sources, or a process either started wrote to the stdout the command
    /// inherited. Separate method and separate type so the difference is a
    /// compile error rather than a convention.
    ///
    /// # Errors
    ///
    /// Returns [`CommandError`] for everything `execute_in_dir` does, plus
    /// [`CommandError::ContentMarkersAbsent`] when the command **succeeded** but
    /// its output could not be told from the shell's — content that might carry a
    /// foreign prefix is not content. A command that *failed* is reported as a
    /// failure instead, so its stderr survives.
    fn execute_for_content(
        &self,
        command: &str,
        working_dir: &Path,
        timeout: Duration,
        token: &CancellationToken,
    ) -> impl Future<Output = Result<ContentOutput, CommandError>> + Send;

    /// Find every copy of each of `programs` on this machine, in the folders
    /// the user's commands would find them in and the usual install folders.
    /// A program with no copy is left out of the answer.
    ///
    /// # Errors
    ///
    /// Returns [`CommandError`] when the folders to search could not be read, so
    /// that nothing can be said about any program.
    fn locate_programs(
        &self,
        programs: &[String],
        token: &CancellationToken,
    ) -> impl Future<Output = Result<HashMap<String, Vec<ProgramCopy>>, CommandError>> + Send;
}

/// Result of executing a command
///
/// Contains the complete output and metadata from a command execution,
/// including exit status, stdout, stderr, and execution duration.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandOutput {
    /// The process output containing exit status and output streams
    pub(crate) output: Output,

    /// How long the command took to execute
    pub(crate) duration: Duration,
}

impl CommandOutput {
    /// Build a `CommandOutput` from its parts.
    ///
    /// For test doubles that stand in for a real runner. Gated behind
    /// `with_mocks` so that production code cannot fabricate the result of a
    /// command that never ran.
    #[cfg(feature = "with_mocks")]
    #[must_use]
    pub fn from_parts(
        status: std::process::ExitStatus,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        duration: Duration,
    ) -> Self {
        Self {
            output: Output {
                status,
                stdout,
                stderr,
            },
            duration,
        }
    }

    /// The command's exit code, or `None` when it exited on a signal and so
    /// has none.
    #[must_use]
    pub fn code(&self) -> Option<i32> {
        self.output.status.code()
    }

    /// Get the raw stdout bytes
    ///
    /// Returns the complete stdout output as a byte slice. Use [`stdout_str`](Self::stdout_str)
    /// for UTF-8 string representation.
    #[must_use]
    pub fn stdout(&self) -> &[u8] {
        &self.output.stdout
    }

    /// Take ownership of the stdout bytes, consuming the output.
    ///
    /// For a caller that keeps stdout rather than reading it in place.
    /// [`stdout`](Self::stdout) plus `to_vec` leaves both copies alive at once,
    /// which on the dotfile provider path means the whole credential exists twice
    /// at peak — and a second buffer is a second thing to reason about for
    /// zeroization. Nothing bounds either copy: the runner buffers a command's
    /// entire output before any caller's size cap can run, so the saving is
    /// 2×N → N for arbitrary N, not a fixed amount.
    #[must_use]
    pub fn into_stdout(self) -> Vec<u8> {
        self.output.stdout
    }

    /// Get stdout as a UTF-8 string
    ///
    /// Converts stdout bytes to a string, replacing invalid UTF-8 sequences
    /// with replacement characters. Always succeeds.
    #[must_use]
    pub fn stdout_str(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.output.stdout)
    }

    /// Get the raw stderr bytes
    ///
    /// Returns the complete stderr output as a byte slice. Use [`stderr_str`](Self::stderr_str)
    /// for UTF-8 string representation.
    #[must_use]
    pub fn stderr(&self) -> &[u8] {
        &self.output.stderr
    }

    /// Get stderr as a UTF-8 string
    ///
    /// Converts stderr bytes to a string, replacing invalid UTF-8 sequences
    /// with replacement characters. Always succeeds.
    #[must_use]
    pub fn stderr_str(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.output.stderr)
    }

    /// Check if the command executed successfully
    ///
    /// Returns `true` if the command exited with status code 0, `false` otherwise.
    #[must_use]
    pub fn is_success(&self) -> bool {
        self.output.status.success()
    }
}

/// How a command exited, with each pipe redacted and bounded.
/// [`CommandRunner::execute_bounded`] returns one.
///
/// A pipe that shows nothing, because it holds only whitespace and escape
/// sequences, is empty here however long it was.
///
/// No failure takes one, so its stdout cannot be forwarded as an install's is:
///
/// ```compile_fail
/// use selfie::commands::BoundedOutput;
/// use selfie::package::event::OperationFailure;
///
/// fn forward(output: &BoundedOutput) -> OperationFailure {
///     OperationFailure::command_failed(String::new(), output)
/// }
/// ```
// `StreamedOutput`'s passing doctest is the control for the one above: it makes
// the same `command_failed` call with the type that is accepted. This is not a
// `StreamedExit`, because `StreamedOutput::new` takes one of those.
#[derive(Debug)]
pub struct BoundedOutput {
    status: std::process::ExitStatus,
    stdout: BoundedText,
    stderr: BoundedText,
}

impl BoundedOutput {
    pub(crate) fn new(
        status: std::process::ExitStatus,
        stdout: TailWindows,
        stderr: TailWindows,
    ) -> Self {
        Self {
            status,
            stdout: stdout.finish_or_empty(),
            stderr: stderr.finish_or_empty(),
        }
    }

    /// Bound a buffered `output`, for test doubles.
    // As with `StreamedExit::from_output`, no failure takes the result, so the
    // gate for test doubles is enough.
    #[cfg(any(test, feature = "with_mocks"))]
    #[must_use]
    pub fn from_output(output: &CommandOutput) -> Self {
        let (mut stdout, mut stderr) = (TailWindows::new(), TailWindows::new());
        stdout.push(output.stdout());
        stderr.push(output.stderr());
        Self::new(output.output.status, stdout, stderr)
    }

    /// Whether the command exited with status zero.
    #[must_use]
    pub fn is_success(&self) -> bool {
        self.status.success()
    }

    /// The command's exit code, or `None` when it exited on a signal and so
    /// has none.
    #[must_use]
    pub fn code(&self) -> Option<i32> {
        self.status.code()
    }

    /// Take the command's stdout and stderr, in that order.
    #[must_use]
    pub fn into_pipes(self) -> (BoundedText, BoundedText) {
        (self.stdout, self.stderr)
    }
}

/// What a command produced when its stdout is destined for a file.
///
/// Distinct from [`CommandOutput`] because the two carry different guarantees
/// about the same bytes: this one's stdout is the command's own. It must not
/// wrap or expose a `CommandOutput`, or the unseparated capture is back within
/// reach of the resolve path.
///
/// Holds a credential. It is compared and written, never recorded or rendered.
pub struct ContentOutput {
    /// The command's own stdout.
    stdout: Vec<u8>,

    /// The command's stderr, forwarded on failure only.
    ///
    /// **Not separated**: a profile writes to stderr through the same inherited
    /// descriptor and selfie cannot tell those bytes apart.
    stderr: Vec<u8>,

    /// Whether the command exited zero.
    success: bool,

    /// Bytes that reached the capture descriptor before the command's output.
    ///
    /// Should be zero — the shell's own output goes elsewhere — so a non-zero
    /// value means something wrote where only the command should be able to.
    discarded_before: usize,

    /// Whether the end of the command's output was identified.
    ///
    /// False means selfie captured the command's output but could not establish
    /// where it stopped, so anything the shell wrote afterwards — an exit trap
    /// the command itself installed, for instance — is part of `stdout`. The
    /// content is still returned; the caller reports the uncertainty.
    tail_verified: bool,
}

/// Prints lengths, never content. **Never derive this**: a derived `Debug` is an
/// exit for the credential, opened by the first `{:?}` or `unwrap()` on a
/// `Result<ContentOutput, _>`.
impl std::fmt::Debug for ContentOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContentOutput")
            .field("stdout", &format_args!("<{} bytes>", self.stdout.len()))
            .field("stderr", &format_args!("<{} bytes>", self.stderr.len()))
            .field("success", &self.success)
            .field("discarded_before", &self.discarded_before)
            .field("tail_verified", &self.tail_verified)
            .finish()
    }
}

impl ContentOutput {
    /// Build a `ContentOutput` from what a runner captured.
    ///
    /// Crate-internal: the shell adapter is the only production caller, being the
    /// only code that can separate a command's output from its shell's.
    pub(crate) fn from_capture(
        success: bool,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        discarded_before: usize,
        tail_verified: bool,
    ) -> Self {
        Self {
            stdout,
            stderr,
            success,
            discarded_before,
            tail_verified,
        }
    }

    /// Build a `ContentOutput` from its parts.
    ///
    /// For test doubles that stand in for a real runner, and gated for the same
    /// reason [`CommandOutput::from_parts`] is: production code must not be able
    /// to declare that a command's output was separated when no command ran.
    #[cfg(feature = "with_mocks")]
    #[must_use]
    pub fn from_parts(
        success: bool,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        discarded_before: usize,
        tail_verified: bool,
    ) -> Self {
        Self::from_capture(success, stdout, stderr, discarded_before, tail_verified)
    }

    /// Whether the command exited zero.
    #[must_use]
    pub fn is_success(&self) -> bool {
        self.success
    }

    /// Take the command's own stdout.
    ///
    /// Consuming rather than borrowing, so a credential is not left alive in two
    /// buffers at once — see [`CommandOutput::into_stdout`].
    #[must_use]
    pub fn into_stdout(self) -> Vec<u8> {
        self.stdout
    }

    /// The command's stderr.
    #[must_use]
    pub fn stderr(&self) -> &[u8] {
        &self.stderr
    }

    /// How many bytes reached the capture channel before the command's output.
    #[must_use]
    pub fn discarded_before(&self) -> usize {
        self.discarded_before
    }

    /// Whether the end of the command's own output was identified.
    #[must_use]
    pub fn tail_verified(&self) -> bool {
        self.tail_verified
    }
}

/// Which of a command's two output streams something happened to.
///
/// Carried by [`CommandError::OutputReadFailed`] so a failure names the pipe it
/// happened on. Deliberately a tag and nothing more — it holds no bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    /// The command's standard output.
    Stdout,
    /// The command's standard error.
    Stderr,
}

impl std::fmt::Display for OutputStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        })
    }
}

/// A command that could not enter the directory it was to run in: it is
/// missing, not a directory, or not searchable. No part of the command ran.
///
/// Its sentence names the command, the directory and why.
#[derive(Debug, Clone)]
pub struct UnusableDirectory {
    command: String,
    working_directory: PathBuf,
    cause: Arc<std::io::Error>,
}

impl UnusableDirectory {
    /// Records that `command` could not enter `working_directory`, for `cause`.
    #[must_use]
    pub fn new(
        command: impl Into<String>,
        working_directory: impl Into<PathBuf>,
        cause: Arc<std::io::Error>,
    ) -> Self {
        Self {
            command: command.into(),
            working_directory: working_directory.into(),
            cause,
        }
    }

    /// The command that could not run.
    #[must_use]
    pub fn command(&self) -> &str {
        &self.command
    }

    /// The directory it could not enter.
    #[must_use]
    pub fn working_directory(&self) -> &Path {
        &self.working_directory
    }

    /// Why the directory could not be entered, such as a missing directory or
    /// a denied search.
    #[must_use]
    pub fn cause(&self) -> &std::io::Error {
        &self.cause
    }

    /// The command as this failure's sentence shows it, cut to its share of
    /// the bound.
    #[must_use]
    pub fn command_bounded(&self) -> crate::parts::SpecCommandText {
        crate::parts::SpecCommandText::within(&self.command, self.shares()[0])
    }

    /// The directory as this failure's sentence shows it, cut to its share of
    /// the bound.
    #[must_use]
    pub fn working_directory_bounded(&self) -> String {
        crate::parts::cut_path(&self.working_directory, self.shares()[1])
            .unwrap_or_else(|| self.working_directory.display().to_string())
    }

    // Returns the bytes the sentence gives the command, the directory and the
    // cause, which share the bound one diagnostic keeps.
    fn shares(&self) -> [usize; 3] {
        crate::parts::shares(
            [
                self.command.len(),
                // Measured as shown: a byte that is not UTF-8 shows as U+FFFD.
                self.working_directory.to_string_lossy().len(),
                crate::parts::cause_words(&*self.cause).len(),
            ],
            MAX_BOUNDED_BYTES,
        )
    }
}

crate::parts::display_from_parts!(UnusableDirectory);

impl crate::parts::Composed for UnusableDirectory {
    // The command is the spec's own and the directory a path, so each is a part
    // of its own. Either can be long, and so can the cause, so the three share
    // the bound one diagnostic keeps.
    fn parts(&self) -> crate::parts::Parts<'_> {
        let cause = crate::parts::cause_words(&*self.cause);
        let [command, directory, why] = self.shares();
        crate::parts::Parts::new()
            .text("Cannot run '")
            .spec_command_within(&self.command, command)
            .text("' in ")
            .path_within(&self.working_directory, directory)
            .text(": ")
            .cause_within(&cause, why)
    }
}

/// Which `command_timeout` limit stopped a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum TimeLimit {
    /// The command ran for `command_timeout` in total.
    Total,
    /// The command wrote nothing to stdout or stderr for `command_timeout`.
    Silence,
}

/// A command selfie stopped at one of the two `command_timeout` limits, named by [`TimeLimit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimedOut {
    command: String,
    timeout: Duration,
    limit: TimeLimit,
}

impl TimedOut {
    /// Records that `command` was stopped after `timeout`, by `limit`.
    #[must_use]
    pub fn new(command: impl Into<String>, timeout: Duration, limit: TimeLimit) -> Self {
        Self {
            command: command.into(),
            timeout,
            limit,
        }
    }

    /// The command that was stopped.
    #[must_use]
    pub fn command(&self) -> &str {
        &self.command
    }

    /// How long it ran before it was stopped.
    #[must_use]
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Which limit stopped it.
    #[must_use]
    pub fn limit(&self) -> TimeLimit {
        self.limit
    }

    /// The command as this failure's sentence shows it, bounded.
    #[must_use]
    pub fn command_bounded(&self) -> crate::parts::SpecCommandText {
        crate::parts::SpecCommandText::of(&self.command)
    }
}

crate::parts::display_from_parts!(TimedOut);

impl crate::parts::Composed for TimedOut {
    fn parts(&self) -> crate::parts::Parts<'_> {
        timed_out_parts(&self.command, self.timeout, self.limit)
    }
}

// The one place this sentence is written: `TimedOut` and `CommandError::Timeout`
// both render it, so every path a timeout reaches the user by says the same.
// Every runner selfie builds takes its timeout from `command_timeout`. The
// command is the spec's own, and its part bounds it, since it is unbounded and
// every adapter renders the sentence.
fn timed_out_parts(command: &str, timeout: Duration, limit: TimeLimit) -> crate::parts::Parts<'_> {
    // `command_timeout` is whole seconds, so only a test builds anything else.
    let (amount, unit) = if timeout.subsec_nanos() == 0 {
        (timeout.as_secs(), "second")
    } else {
        (
            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            "millisecond",
        )
    };
    let plural = if amount == 1 { "" } else { "s" };
    let what = match limit {
        TimeLimit::Total => "timed out after",
        TimeLimit::Silence => "produced no output for",
    };
    crate::parts::Parts::new()
        .text("`")
        .spec_command(command)
        .text("` ")
        .text(what)
        .text(" ")
        .word(amount)
        .text(" ")
        .text(unit)
        .text(plural)
        .text(", the limit `command_timeout` sets")
}

/// Errors that can occur during command execution
///
/// Represents all possible failure modes when executing system commands,
/// providing detailed context for debugging and error handling.
#[derive(Debug, Clone)]
pub enum CommandError {
    /// Command execution exceeded its time limit, which `limit` names
    Timeout {
        command: String,
        timeout: Duration,
        limit: TimeLimit,
        working_directory: PathBuf,
    },

    /// IO error occurred while running the command
    IoError {
        command: String,
        working_directory: PathBuf,
        cause: Arc<std::io::Error>,
    },

    /// The program that runs the command, normally a shell, could not be
    /// started. No part of the command ran.
    SpawnFailed {
        command: String,
        program: String,
        working_directory: PathBuf,
        cause: Arc<std::io::Error>,
    },

    /// The directory the command was to run in could not be entered. No part of
    /// the command ran.
    WorkingDirectoryUnusable(UnusableDirectory),

    /// One of the command's output pipes could not be read to the end.
    ///
    /// Whatever had been buffered when the read failed is **not** the command's
    /// output, so it is dropped rather than returned. Nothing distinguishes "the
    /// command produced this" from "the pipe failed and this is what we got",
    /// and callers act on that output: one uses it as an executable path, one
    /// writes it to a credentials file, and two read a verdict out of it.
    ///
    /// Reported for stderr as well as stdout, including on commands whose
    /// correctness depends only on stdout.
    // Being lenient about stderr would need either a per-stream flag on
    // `CommandOutput` — the ignorable-by-default shape this variant exists to
    // avoid — or a selfie-authored marker spliced into bytes every consumer
    // treats as the process's own, which would then reach the CLI and the MCP
    // server's JSON as if the command had emitted it.
    //
    // Carries no output bytes by construction, which
    // `OperationFailure::from(CommandError)` depends on and this variant's
    // `Display` has to satisfy.
    OutputReadFailed {
        command: String,
        working_directory: PathBuf,
        stream: OutputStream,
        cause: Arc<std::io::Error>,
    },

    /// Command was canceled via a cancellation token
    Canceled {
        command: String,
        working_directory: PathBuf,
    },

    /// A content command's own output could not be told from the shell's.
    ///
    /// Raised by [`execute_for_content`](CommandRunner::execute_for_content) when
    /// the markers that delimit the command's output are missing from what was
    /// captured — a shell that never ran the command, a profile that redirected
    /// the shell's output wholesale, or a shell whose syntax the implementation
    /// guessed wrong. Fails closed: the capture may carry a foreign prefix, and
    /// there is no way to find out which bytes are the command's.
    ///
    /// Carries no output bytes, like every other variant here.
    ContentMarkersAbsent {
        command: String,
        working_directory: PathBuf,
    },

    /// The command asked for input on its terminal and nothing could answer.
    ///
    /// Raised when a command writes a question to `/dev/tty` and the runner has
    /// no [`PromptHandler`](crate::commands::PromptHandler), or its handler
    /// declined. The command is ended, so nothing it started afterward ran.
    /// Carries the question and no command output.
    InputRequired {
        command: String,
        working_directory: PathBuf,
        prompt: BoundedText,
    },

    /// Failed to capture stdout during streaming execution
    StdoutSpawn { command: String },

    /// Failed to capture stderr during streaming execution
    StderrSpawn { command: String },
}

crate::parts::display_from_parts!(error CommandError);

impl crate::parts::Composed for CommandError {
    // Every sentence names the spec's own command, a part of its own that
    // bounds it, and otherwise only selfie's words and an `io::Error`, so none
    // carries the command's output. Where the command shares a sentence with a
    // cause or a program, which can be long too, they split one bound.
    fn parts(&self) -> crate::parts::Parts<'_> {
        use crate::parts::{Parts, shares};

        match self {
            Self::Timeout {
                command,
                timeout,
                limit,
                ..
            } => timed_out_parts(command, *timeout, *limit),
            Self::IoError { command, cause, .. } => {
                let cause = crate::parts::cause_words(&**cause);
                let [ran, why] = shares([command.len(), cause.len()], MAX_BOUNDED_BYTES);
                Parts::new()
                    .text("IO Error executing command '")
                    .spec_command_within(command, ran)
                    .text("': ")
                    .cause_within(&cause, why)
            }
            Self::SpawnFailed {
                command,
                program,
                cause,
                ..
            } => {
                let cause = crate::parts::cause_words(&**cause);
                let [shell, ran, why] = shares(
                    [program.len(), command.len(), cause.len()],
                    MAX_BOUNDED_BYTES,
                );
                Parts::new()
                    .text("Could not start '")
                    .path_within(Path::new(program), shell)
                    .text("' to run '")
                    .spec_command_within(command, ran)
                    .text("': ")
                    .cause_within(&cause, why)
            }
            Self::WorkingDirectoryUnusable(unusable) => unusable.parts(),
            Self::OutputReadFailed {
                command,
                stream,
                cause,
                ..
            } => {
                let cause = crate::parts::cause_words(&**cause);
                let [ran, why] = shares([command.len(), cause.len()], MAX_BOUNDED_BYTES);
                Parts::new()
                    .text("Failed reading ")
                    .word(stream)
                    .text(" of command '")
                    .spec_command_within(command, ran)
                    .text("': ")
                    .cause_within(&cause, why)
            }
            Self::Canceled { command, .. } => Parts::new()
                .text("Command canceled: ")
                .spec_command(command),
            Self::ContentMarkersAbsent { command, .. } => Parts::new()
                .text("Could not separate the output of command '")
                .spec_command(command)
                .text("' from the shell's"),
            Self::InputRequired {
                command, prompt, ..
            } => {
                let [ran, asked] =
                    shares([command.len(), prompt.as_str().len()], MAX_BOUNDED_BYTES);
                Parts::new()
                    .text("Command '")
                    .spec_command_within(command, ran)
                    .text("' asked for input on its terminal, and nothing answered it: ")
                    .output_within(prompt.as_str(), asked)
            }
            Self::StdoutSpawn { command } => Parts::new()
                .text("Failed spawning stdout during command: ")
                .spec_command(command),
            Self::StderrSpawn { command } => Parts::new()
                .text("Failed spawning stderr during command: ")
                .spec_command(command),
        }
    }
}

/// How a command that selfie streamed exited, with the start and end of each
/// pipe. [`CommandRunner::execute_streaming`] returns one.
///
/// Each pipe reads as [`BoundedText::bound`] bounds the whole of it, and nothing
/// else of the output is kept. No failure takes one: see [`StreamedOutput`].
#[derive(Debug)]
pub struct StreamedExit {
    status: std::process::ExitStatus,
    stdout: TailWindows,
    stderr: TailWindows,
}

impl StreamedExit {
    pub(crate) fn new(
        status: std::process::ExitStatus,
        stdout: TailWindows,
        stderr: TailWindows,
    ) -> Self {
        Self {
            status,
            stdout,
            stderr,
        }
    }

    /// Bound a buffered `output` as though it had been streamed, for test
    /// doubles.
    // This is a test double's gate. A `StreamedExit` reaches no failure, so
    // unlike `StreamedOutput::from_output` it needs no stricter one.
    #[cfg(any(test, feature = "with_mocks"))]
    #[must_use]
    pub fn from_output(output: CommandOutput) -> Self {
        let (mut stdout, mut stderr) = (TailWindows::new(), TailWindows::new());
        stdout.push(output.stdout());
        stderr.push(output.stderr());
        Self::new(output.output.status, stdout, stderr)
    }

    /// Whether the command exited with status zero.
    #[must_use]
    pub fn is_success(&self) -> bool {
        self.status.success()
    }

    /// The command's exit code, or `None` when it exited on a signal and so
    /// has none.
    #[must_use]
    pub fn code(&self) -> Option<i32> {
        self.status.code()
    }

    /// The command's stdout, bounded anew on each call.
    #[must_use]
    pub fn bounded_stdout(&self) -> BoundedText {
        self.stdout.clone().finish()
    }

    /// The command's stderr, bounded anew on each call.
    #[must_use]
    pub fn bounded_stderr(&self) -> BoundedText {
        self.stderr.clone().finish()
    }

    // How many bytes each pipe carried in all, kept or not.
    #[cfg(test)]
    pub(crate) fn totals(&self) -> (u64, u64) {
        (self.stdout.total(), self.stderr.total())
    }

    // How many bytes both pipes' windows have reserved. A buffer never gives
    // capacity back, so this is also the most they ever held.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.stdout.capacity() + self.stderr.capacity()
    }
}

/// The output of an install command, which selfie streamed to its caller as it
/// ran: its exit status and each pipe, bounded.
///
/// Its fields are private and no public function builds one outside test
/// doubles, so a failure built through
/// [`OperationFailure::command_failed`](crate::package::event::OperationFailure::command_failed)
/// or
/// [`OperationFailure::not_installed_after_install`](crate::package::event::OperationFailure::not_installed_after_install)
/// carries an install's stdout and no other command's.
/// [`CommandRunner::execute_streaming`] returns a [`StreamedExit`], which no
/// failure accepts:
///
/// ```compile_fail
/// use selfie::commands::CommandRunner;
/// use selfie::package::event::OperationFailure;
/// use std::{path::Path, time::Duration};
///
/// async fn forward(runner: &impl CommandRunner) -> OperationFailure {
///     let (sender, _) = tokio::sync::mpsc::channel(1);
///     let token = tokio_util::sync::CancellationToken::new();
///     let dir = Path::new(".");
///     let exit = runner.execute_streaming("op read x", dir, Duration::ZERO, sender, &token);
///     OperationFailure::command_failed(String::new(), &exit.await.unwrap())
/// }
/// ```
///
/// ```compile_fail
/// use selfie::commands::{StreamedExit, StreamedOutput};
///
/// fn wrap(exit: StreamedExit) -> StreamedOutput {
///     StreamedOutput::new(exit)
/// }
/// ```
///
/// A streamed install's output does reach a failure:
///
/// ```
/// # // This control uses every import and call the two cases above do, so
/// # // neither can fail on a renamed export instead of on the boundary.
/// use selfie::commands::{CommandRunner, StreamedExit, StreamedOutput};
/// use selfie::package::event::OperationFailure;
/// use std::{path::Path, time::Duration};
///
/// async fn succeeded(runner: &impl CommandRunner) -> bool {
///     let (sender, _) = tokio::sync::mpsc::channel(1);
///     let token = tokio_util::sync::CancellationToken::new();
///     let dir = Path::new(".");
///     let exit = runner.execute_streaming("op read x", dir, Duration::ZERO, sender, &token);
///     let exit: StreamedExit = exit.await.unwrap();
///     exit.is_success()
/// }
///
/// fn forward(output: &StreamedOutput) -> OperationFailure {
///     OperationFailure::command_failed(String::new(), output)
/// }
/// ```
// Only the streaming install step, `execute_command_streaming`, wraps a
// `StreamedExit` as one. The type marks the one command output whose stdout a
// failure may forward, by the ruling for install commands, and
// `OperationFailure::command_failed` takes nothing else. Each pipe is bounded
// once, here, rather than on every read.
#[derive(Debug)]
pub struct StreamedOutput {
    status: std::process::ExitStatus,
    stdout: BoundedText,
    stderr: BoundedText,
}

impl StreamedOutput {
    pub(crate) fn new(exit: StreamedExit) -> Self {
        Self {
            status: exit.status,
            stdout: exit.stdout.finish(),
            stderr: exit.stderr.finish(),
        }
    }

    /// Wrap `output` as though it had been streamed, for test doubles.
    // Gated on the feature alone, as `CommandOutput::from_parts` is, so that
    // production code cannot pass another command's output off as streamed.
    #[cfg(feature = "with_mocks")]
    #[must_use]
    pub fn from_output(output: CommandOutput) -> Self {
        Self::new(StreamedExit::from_output(output))
    }

    /// Whether the command exited with status zero.
    #[must_use]
    pub fn is_success(&self) -> bool {
        self.status.success()
    }

    /// The command's exit code, or `None` when it exited on a signal and so
    /// has none.
    #[must_use]
    pub fn code(&self) -> Option<i32> {
        self.status.code()
    }

    /// The command's stdout, bounded.
    #[must_use]
    pub fn stdout(&self) -> &BoundedText {
        &self.stdout
    }

    /// The command's stderr, bounded.
    #[must_use]
    pub fn stderr(&self) -> &BoundedText {
        &self.stderr
    }
}

/// How many bytes a [`BoundedText`] keeps across both ends together when it
/// cuts: input bytes for [`BoundedText::bound`], and decoded bytes for a
/// streamed command's tail. A text over it by less than the marker's length is
/// kept whole, and a sentence's share of the bound keeps less.
///
/// Also stated as a number wherever a reader of a bounded failure needs to know
/// how much of it they are seeing: `docs/package-files.md`,
/// [`BoundedText::bound`]'s doc, and the MCP server's `selfie_package_install`
/// description and `command_failure_fields` doc. Change them all together.
// `pub(crate)` deliberately: `BoundedText` is the public surface, and exporting
// the number would pin 2000 as API for no caller that needs it. The cost is
// that `selfie-cli` and `selfie-mcp` can call `BoundedText::bound` but cannot
// assert the bound without hardcoding 2000, so a test of the limit itself
// belongs in this crate.
pub(crate) const MAX_BOUNDED_BYTES: usize = 2000;

/// How many input bytes survive at each end when [`BoundedText::bound`] elides.
///
/// Derived from [`MAX_BOUNDED_BYTES`] rather than written as a number so the two
/// cannot drift: head plus tail is the total, so keeping both ends splits the
/// bound instead of doubling it.
const BOUNDED_END_BYTES: usize = MAX_BOUNDED_BYTES / 2;

/// Text selfie does not control, with its escape sequences and control characters
/// removed, credentials redacted, and its length bounded before it enters a
/// diagnostic.
///
/// Use it for any text a command, git or a library wrote. Two things are replaced
/// with `***`: the user and password of a URL, and the user of `user@host:path`. A
/// credential anywhere else in the text, such as a bare token,
/// `name:secret@host` or `?access_token=<token>`, is not found.
///
/// Never build content from one, since it alters the text.
///
/// Outside the `selfie` crate, [`BoundedText::bound`] and [`BoundedText::of`]
/// are the only ways to build one, so a field of this type, such as
/// `CommandFailure::ExecutionFailed`'s `stdout` and `stderr`, cannot be given
/// raw text.
///
/// Bounding a rendered message is not the same as bounding the command:
/// `ExecutionFailed`'s `command` field is a plain `String` and stays unbounded.
// Lives beside `CommandError`: the resolve path and the general failure path
// forward the same bytes and must treat them alike. Other modules of this crate
// go through `bound`, `of` or `text_within`, which keeps a sentence's share.
// Every constructor redacts, so no site can pick one that only bounds.
//
// `Debug` is derived on purpose, unlike `ResolvedContent`. The leak tests scan an
// event's `Debug` output for a secret literal, so a hand-written `Debug` printing
// `<N bytes>` would hide forwarded stderr from that scan. Replacing the derive
// fails `a_failing_check_still_reports_why_it_failed`. It does not guard that
// test's neighbor, which carries its own inline positive control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedText {
    // Both are boxed, so an error type carrying a bounded text stays small.
    text: Box<str>,
    cut: Option<Box<Cut>>,
    altered: bool,
}

// Where `CutText::cut` put the marker in its text: the kept head ends at
// `head_end` and the kept tail starts at `tail_start`, both byte offsets into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cut {
    head_end: usize,
    elided: u64,
    tail_start: usize,
}

// A text cut in its middle, or whole when `cut` is `None`. It says nothing about
// redaction: only `BoundedText`, built from one, does.
struct CutText {
    text: String,
    cut: Option<Cut>,
}

impl CutText {
    // Cuts `text` on character boundaries, so no character is split into U+FFFD.
    // Each end keeps at most `share / 2` of its bytes, plus one marker when it
    // cuts.
    fn cut_within(text: &str, share: usize) -> Self {
        let end = share / 2;
        if text.len() <= 2 * end {
            return Self::whole(text.to_string());
        }
        let mut head = end;
        while !text.is_char_boundary(head) {
            head -= 1;
        }
        let mut tail = text.len() - end;
        while !text.is_char_boundary(tail) {
            tail += 1;
        }
        Self::elided(
            Cow::Borrowed(text),
            &text[..head],
            tail - head,
            &text[tail..],
        )
    }

    // Keeps `end` bytes at each end of `bytes`. Valid UTF-8 is cut between
    // characters, as `cut_within` cuts it.
    fn keeping_ends(bytes: &[u8], end: usize) -> Self {
        if let Ok(text) = std::str::from_utf8(bytes) {
            return Self::cut_within(text, 2 * end);
        }
        // Borrowed, not allocated, whenever the input is valid UTF-8.
        let whole = String::from_utf8_lossy(bytes);

        if bytes.len() <= 2 * end {
            return Self::whole(whole.into_owned());
        }

        let head = String::from_utf8_lossy(&bytes[..end]);
        let tail = String::from_utf8_lossy(&bytes[bytes.len() - end..]);
        Self::elided(whole, &head, bytes.len() - 2 * end, &tail)
    }

    // `head`, the marker naming the `elided` bytes between, then `tail`; or
    // `whole`, when the marker would cost more bytes than the cut saved.
    fn elided(whole: Cow<'_, str>, head: &str, elided: usize, tail: &str) -> Self {
        let cut = Self::cut(head, elided as u64, tail);
        if cut.text.len() < whole.len() {
            cut
        } else {
            Self::whole(whole.into_owned())
        }
    }

    // Builds a text kept whole, with no marker in it.
    fn whole(text: String) -> Self {
        Self { text, cut: None }
    }

    // Builds `head`, the marker naming the `elided` bytes between, then `tail`.
    // It is the one way to build a text with a marker in it, so its span is
    // always recorded.
    fn cut(head: &str, elided: u64, tail: &str) -> Self {
        let text = format!("{head}{}{tail}", Elision(elided));
        let cut = Cut {
            head_end: head.len(),
            elided,
            tail_start: text.len() - tail.len(),
        };
        Self {
            text,
            cut: Some(cut),
        }
    }
}

/// The two ways a [`BoundedText`] holds its input, from [`BoundedText::ends`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ends<'a> {
    /// The whole input, redacted and decoded.
    Whole(&'a str),
    /// The redacted input's first and last bytes, with `elided` bytes of it cut
    /// from between them. The text renders them as `head`, an [`Elision`], then
    /// `tail`. For valid UTF-8 all three count the same bytes. For invalid
    /// input `head` and `tail` are decoded, so each replaced byte grows to three,
    /// while `elided` counts the input's bytes.
    Cut {
        head: &'a str,
        elided: u64,
        tail: &'a str,
    },
}

/// Renders the marker that stands for a number of elided bytes, as a
/// [`BoundedText`] spells it between the ends it kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Elision(pub u64);

impl std::fmt::Display for Elision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "… ({} bytes elided) …", self.0)
    }
}

impl BoundedText {
    /// Clean and redact `bytes` and bound them, keeping **both ends** and eliding the
    /// middle.
    ///
    /// Keeps 1000 bytes at each end, 2000 in all, and replaces what is between
    /// them with a marker naming how many bytes went. Both ends, because
    /// a failing command puts its diagnosis at the end — `brew` prints pages of
    /// `==> Downloading` and then one `Error:` line — while the head is where a
    /// command names what it was doing.
    ///
    /// **The bound is on the byte count of the redacted input, not on the length
    /// of the string this returns.** Invalid UTF-8 decodes lossily and each bad
    /// byte becomes a 3-byte `U+FFFD`, so 2000 bytes of binary input yield about
    /// 6000 bytes of text. `as_str().len()` is not bounded; what is bounded is
    /// how much of the command's output survives.
    ///
    /// An input barely over the bound is returned whole, since eliding it would
    /// spend more bytes on the marker than the elision saved.
    // Valid UTF-8 is cut between characters, so no character becomes U+FFFD.
    // Anything else is cut as bytes and then decoded, since it has no character
    // boundaries to keep; the tail's cut can land mid-character at the start of
    // what it keeps.
    //
    // The whole-input comparison is against the decoded length, because for
    // invalid UTF-8 the decoded string is already longer than the input no
    // matter what this does.
    #[must_use]
    pub fn bound(bytes: &[u8]) -> Self {
        Self::redacted_ends(bytes, BOUNDED_END_BYTES)
    }

    // `bound` for text, such as an error's cause, that is one of the values a
    // sentence's bound is shared among.
    pub(crate) fn text_within(text: &str, share: usize) -> Self {
        Self::redacted_ends(text.as_bytes(), share / 2)
    }

    /// Redact the content of a unified `diff` and bound it to the length that
    /// [`bound`](Self::bound) does. Everything before an `@` that may be a credential
    /// is hidden, an email address or a `package@version` included. Hunk headers and the marker that
    /// opens each line are kept, and a control character shows as an escape such
    /// as `\u{1b}`, since the files hold it.
    // Redacted as plain text, a hunk header's `@@` reads as a user and an `@`, and so
    // does a content line's marker with what follows it: `-git@host` would become
    // `***@host`, which does not say which side the line is from.
    #[must_use]
    pub fn of_diff(diff: &str) -> Self {
        let mut text = Vec::with_capacity(diff.len());
        let mut altered = false;
        // The two split `diff` into the same lines. The raw one has the line break.
        for (raw, line) in diff.split_inclusive('\n').zip(diff_lines(diff)) {
            let (marker, content) = line.split_marker();
            let line_break = &raw[marker.len() + content.len()..];
            let shown = redact_diff_line(content);
            altered |= matches!(shown, Cow::Owned(_));
            text.extend_from_slice(marker.as_bytes());
            text.extend_from_slice(shown.as_bytes());
            text.extend_from_slice(line_break.as_bytes());
        }
        Self::from_redacted(CutText::keeping_ends(&text, BOUNDED_END_BYTES), altered)
    }

    // Redacts `bytes`, then keeps `end` bytes at each end.
    fn redacted_ends(bytes: &[u8], end: usize) -> Self {
        // Redact first, then bound. The bound keeps both ends and elides the
        // middle, so a cut falling inside a URL strands `https://user:TOK` in
        // the kept head with the `@` gone. Bounding first can manufacture a leak
        // that the redaction then has no anchor left to find.
        let text = redact(bytes);
        let altered = matches!(text, Cow::Owned(_));
        Self::from_redacted(CutText::keeping_ends(&text, end), altered)
    }

    // Takes a text cut from input that has been through the redaction, which
    // changed it if `altered`. Nothing else builds a `BoundedText`.
    fn from_redacted(CutText { text, cut }: CutText, altered: bool) -> Self {
        Self {
            text: text.into(),
            cut: cut.map(Box::new),
            altered,
        }
    }

    /// Tell the input's kept ends apart: the whole input, or its head and tail
    /// with the count of bytes cut from between them.
    #[must_use]
    pub fn ends(&self) -> Ends<'_> {
        match self.cut.as_deref() {
            None => Ends::Whole(&self.text),
            Some(cut) => Ends::Cut {
                head: &self.text[..cut.head_end],
                elided: cut.elided,
                tail: &self.text[cut.tail_start..],
            },
        }
    }

    /// Whether part of the input was redacted or removed, in the text kept or in
    /// what was cut. Positions in the text are then not positions in the input.
    #[must_use]
    pub fn is_altered(&self) -> bool {
        self.altered
    }

    /// `text` rendered, redacted and bounded, as [`bound`](Self::bound) does
    /// its bytes. An error that prints its cause only in the alternate form
    /// (`{:#}`) keeps it.
    // A gix error is one: without the alternate form it prints only its
    // outermost context. Other types print the same either way.
    #[must_use]
    pub fn of(text: &impl std::fmt::Display) -> Self {
        Self::bound(format!("{text:#}").as_bytes())
    }

    /// Borrow the bounded text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Take the bounded text, for a diagnostic whose field is a `String`.
    #[must_use]
    pub fn into_string(self) -> String {
        self.text.into()
    }
}

impl std::fmt::Display for BoundedText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// `text` cut to `share` bytes as a [`BoundedText`] is, but not redacted.
///
/// For the user's own words only, such as a spec's command or a path. Text a
/// command, git or a library wrote goes through [`BoundedText`].
// A `String` and not a `BoundedText`, so that type always means redacted. The
// user wrote these words in their own files, and redacting them would misquote a
// command such as `brew install python@3.14`.
pub(crate) fn own_words_within(text: &str, share: usize) -> String {
    CutText::cut_within(text, share).text
}

/// At least how many bytes [`PipeEnds`] keeps from the start of a long text.
const HEAD_KEEP: usize = BOUNDED_END_BYTES + 4;

/// At least how many bytes [`PipeEnds`] keeps from the end of a long text.
const TAIL_KEEP: usize = BOUNDED_END_BYTES + 4;

/// The start and end of a pipe's bytes as they arrive in pieces, kept so that
/// [`finish`](Self::finish) gives what [`BoundedText::bound`] gives for the
/// whole pipe, without holding the whole pipe.
///
/// Holds at most about 12 KB, however long the pipe.
// The redaction runs ahead of the windows, because a window's edge can fall
// inside a URL just as the bound's cut can, and drops the `@` for good.
#[derive(Clone)]
pub(crate) struct TailWindows(Redactor<PipeEnds>);

// It prints lengths only, because the windows hold bytes `finish` elides or
// redacts.
impl std::fmt::Debug for TailWindows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (settled, held) = self.0.settled();
        f.debug_struct("TailWindows")
            .field("settled", settled)
            .field("held", &format_args!("<{held} bytes>"))
            .finish()
    }
}

impl TailWindows {
    // The most bytes held at once, the carry aside.
    #[cfg(test)]
    pub(crate) const MOST_HELD: usize = PipeEnds::MOST_HELD + super::redact::LONGEST_WORD;

    pub(crate) fn new() -> Self {
        Self(Redactor::new(PipeEnds::new()))
    }

    /// Add the next piece of the pipe.
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.0.push(bytes);
    }

    /// The pipe redacted and bounded, as [`BoundedText::bound`] does it whole.
    pub(crate) fn finish(self) -> BoundedText {
        let (ends, altered) = self.0.finish();
        BoundedText::from_redacted(ends.bounded(), altered)
    }

    /// Like [`finish`](Self::finish), but empty when the pipe shows nothing.
    // A reader falls back to the other pipe when one is empty, and the elision
    // marker would make a long run of blank lines look like output.
    pub(crate) fn finish_or_empty(self) -> BoundedText {
        let (ends, altered) = self.0.finish();
        if ends.shows_nothing() {
            return BoundedText::bound(b"");
        }
        BoundedText::from_redacted(ends.bounded(), altered)
    }

    // How many bytes the pipe carried, less what the redaction took.
    #[cfg(test)]
    fn total(&self) -> u64 {
        let (settled, held) = self.0.settled();
        settled.total + held as u64
    }

    #[cfg(test)]
    fn capacity(&self) -> usize {
        let (settled, held) = self.0.settled();
        settled.capacity() + held
    }
}

/// The start and end of a run of redacted bytes, enough of each for
/// [`bounded`](Self::bounded) to cut them as [`BoundedText::bound`] cuts the
/// whole run.
///
/// Holds at most `HEAD_KEEP + 3 * TAIL_KEEP` bytes, about 4 KB, plus a carry of
/// at most 3, however long the run.
#[derive(Clone)]
struct PipeEnds {
    // The head and tail each keep a few bytes past where `bound` cuts, so the
    // character boundaries `bounded` looks for are always inside them. Both are
    // reserved once and never grow.
    head: Vec<u8>,
    tail: Vec<u8>,
    // A `u64`, so a pipe past 4 GiB counts true on a 32-bit target too.
    total: u64,
    // `bound` cuts valid UTF-8 between characters and anything else as raw
    // bytes, so the windows track whether every byte so far is UTF-8, and carry
    // the start of a character whose other bytes have not arrived yet.
    valid: bool,
    carry: ([u8; 3], usize),
    // Whether every character so far is whitespace, including those dropped from
    // between the windows. It means nothing once `valid` is false.
    blank: bool,
}

// It prints lengths only, because the windows and the carry hold bytes
// `bounded` elides.
impl std::fmt::Debug for PipeEnds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipeEnds")
            .field("head", &format_args!("<{} bytes>", self.head.len()))
            .field("tail", &format_args!("<{} bytes>", self.tail.len()))
            .field("total", &self.total)
            .field("valid", &self.valid)
            .finish_non_exhaustive()
    }
}

impl Sink for PipeEnds {
    fn push(&mut self, bytes: &[u8]) {
        self.track(bytes);
        self.total += bytes.len() as u64;
        self.keep(bytes);
    }
}

impl PipeEnds {
    // The most bytes the two windows ever hold together, the carry aside.
    #[cfg(test)]
    const MOST_HELD: usize = HEAD_KEEP + 3 * TAIL_KEEP;

    fn new() -> Self {
        Self {
            head: Vec::with_capacity(HEAD_KEEP),
            tail: Vec::with_capacity(3 * TAIL_KEEP),
            total: 0,
            valid: true,
            carry: ([0; 3], 0),
            blank: true,
        }
    }

    // Add `bytes`, already counted and tracked, to the windows.
    //
    // Nothing is dropped until the pipe is past `HEAD_KEEP + 2 * TAIL_KEEP`
    // bytes, because a pipe barely over the bound is returned whole, and that
    // needs all of it. A piece that would push the tail past its reservation is
    // cut to its own last `TAIL_KEEP` bytes first.
    fn keep(&mut self, bytes: &[u8]) {
        let mut rest = bytes;
        if self.head.len() < HEAD_KEEP {
            let take = (HEAD_KEEP - self.head.len()).min(rest.len());
            self.head.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
        }
        if self.tail.len() + rest.len() <= 2 * TAIL_KEEP {
            self.tail.extend_from_slice(rest);
        } else if rest.len() >= TAIL_KEEP {
            self.tail.clear();
            self.tail.extend_from_slice(&rest[rest.len() - TAIL_KEEP..]);
        } else {
            self.tail.extend_from_slice(rest);
            let cut = self.tail.len() - TAIL_KEEP;
            self.tail.drain(..cut);
        }
    }

    // Keep `valid` true only while every byte so far, `piece` included, is
    // UTF-8 or the start of a character still arriving.
    fn track(&mut self, piece: &[u8]) {
        if !self.valid {
            return;
        }
        let (carry, carried) = &mut self.carry;
        let mut rest = piece;
        if *carried > 0 {
            // Finish the carried character from the piece's first bytes, so the
            // rest is checked in place rather than copied behind the carry.
            let mut joined = [0; 6];
            let take = (joined.len() - *carried).min(rest.len());
            joined[..*carried].copy_from_slice(&carry[..*carried]);
            joined[*carried..*carried + take].copy_from_slice(&rest[..take]);
            let joined = &joined[..*carried + take];
            let done = match std::str::from_utf8(joined) {
                Ok(_) => joined.len(),
                Err(e) if e.valid_up_to() > 0 => e.valid_up_to(),
                Err(e) if e.error_len().is_none() => {
                    // Still incomplete, and the piece is used up.
                    carry[..joined.len()].copy_from_slice(joined);
                    *carried = joined.len();
                    return;
                }
                Err(_) => {
                    self.valid = false;
                    return;
                }
            };
            self.blank = self.blank && is_blank(&joined[..done]);
            rest = &rest[done - *carried..];
            *carried = 0;
        }
        if let Err(e) = std::str::from_utf8(rest) {
            if e.error_len().is_some() {
                self.valid = false;
            } else {
                let start = e.valid_up_to();
                *carried = rest.len() - start;
                carry[..*carried].copy_from_slice(&rest[start..]);
                rest = &rest[..start];
            }
        }
        self.blank = self.blank && is_blank(rest);
    }

    // Whether the run is only whitespace. An invalid byte shows as U+FFFD.
    fn shows_nothing(&self) -> bool {
        self.blank && self.utf8()
    }

    // Whether the whole pipe so far is UTF-8. A character still arriving makes
    // it not, since nothing may come to finish it.
    fn utf8(&self) -> bool {
        self.valid && self.carry.1 == 0
    }

    // The run cut as `bound` cuts it once redacted.
    fn bounded(&self) -> CutText {
        if !self.dropped() {
            let mut whole = self.head.clone();
            whole.extend_from_slice(&self.tail);
            return CutText::keeping_ends(&whole, BOUNDED_END_BYTES);
        }
        // The cut is `keeping_ends`'s, which `the_windows_bound_bytes_as_bound_does`
        // holds the two to: raw bytes, moved to character boundaries when the
        // pipe is UTF-8, as `cut_within` moves them.
        let mut head = BOUNDED_END_BYTES;
        let mut at = self.tail.len() - BOUNDED_END_BYTES;
        if self.utf8() {
            // The head window can end inside a character and the tail window
            // start inside one, so each is read as its longest valid run.
            let prefix = self.head.utf8_chunks().next().map_or("", |c| c.valid());
            head = prefix.floor_char_boundary(head);
            let suffix = self.tail.utf8_chunks().last().map_or("", |c| c.valid());
            let skipped = self.tail.len() - suffix.len();
            at = skipped + suffix.ceil_char_boundary(at.saturating_sub(skipped));
        }
        let elided = self.total - (head + self.tail.len() - at) as u64;
        // `bound` keeps a text whole when its cut would not be shorter. Past the
        // windows the elided middle is over 1000 bytes and decodes to at least
        // as many, while the marker and the two seams cost far less.
        debug_assert!(elided > HEAD_KEEP as u64, "{elided} bytes elided");
        CutText::cut(
            &String::from_utf8_lossy(&self.head[..head]),
            elided,
            &String::from_utf8_lossy(&self.tail[at..]),
        )
    }

    // Whether any byte of the pipe is in neither window.
    fn dropped(&self) -> bool {
        self.total > (self.head.len() + self.tail.len()) as u64
    }

    #[cfg(test)]
    fn capacity(&self) -> usize {
        self.head.capacity() + self.tail.capacity()
    }
}

// Whether `text` is UTF-8 and only whitespace.
fn is_blank(text: &[u8]) -> bool {
    std::str::from_utf8(text).is_ok_and(|text| text.trim().is_empty())
}

/// What a streamed command had printed when selfie stopped it, such as an
/// install that ran into its timeout: the first and last 1000 bytes of each
/// pipe's decoded text.
///
/// Only the streaming install step builds one, so a value of this type cannot
/// hold a check's, an installed-by check's or a finder's output.
// The counterpart of `StreamedOutput` for a command that has no exit status to
// report. `OperationFailure::install_timed_out` takes nothing else.
#[derive(Debug, Clone)]
pub struct StreamedTail {
    stdout: BoundedText,
    stderr: BoundedText,
}

impl StreamedTail {
    pub(crate) fn new(stdout: TailWindows, stderr: TailWindows) -> Self {
        Self {
            stdout: stdout.finish(),
            stderr: stderr.finish(),
        }
    }

    /// The command's stdout, bounded.
    #[must_use]
    pub fn stdout(&self) -> &BoundedText {
        &self.stdout
    }

    /// The command's stderr, bounded.
    #[must_use]
    pub fn stderr(&self) -> &BoundedText {
        &self.stderr
    }

    // Both pipes, moved out, for the failure that carries them.
    pub(crate) fn into_parts(self) -> (BoundedText, BoundedText) {
        (self.stdout, self.stderr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use test_common::FIXTURE_TOKEN;

    use crate::commands::redact_urls;

    // The diff's own lines survive the redaction of what they hold: hunk headers,
    // and the marker of a line whose content is masked from its first character.
    #[test]
    fn a_diffs_structure_survives_its_redaction() {
        let diff = "--- /h/.gitconfig\n+++ gitconfig\n@@ -1,2 +1 @@\n-tok@host.example:r\n\
                    +https://u:tok@host.example/r\n plain\n";

        let bounded = BoundedText::of_diff(diff);

        assert_eq!(
            bounded.as_str(),
            "--- /h/.gitconfig\n+++ gitconfig\n@@ -1,2 +1 @@\n-***@host.example:r\n\
             +https://***@host.example/r\n plain\n"
        );
        assert!(bounded.is_altered());
        assert!(!BoundedText::of_diff("@@ -1 +1 @@\n-a\n+b\n").is_altered());
    }

    // The text `unified_diff` renders is what this is given: labels, a change in the
    // middle of each file, a CRLF line and a last line with no line break. Whatever
    // it masks, no line loses its marker or its break.
    #[test]
    fn a_rendered_diff_keeps_every_line_and_marker() {
        let old = format!("a\r\n{FIXTURE_TOKEN}@old:r\nb\nc\nd\ne\nf\ng\nh\ni\nlast@old:x");
        let new = "a\r\ngit@new:x\nb\nc\nd\ne\nf\ng\nh\ni\nlast@new:x";
        let diff = crate::dotfile_service::diff::unified_diff(&old, new, "/h/u@x/.a", "a");

        let shown = BoundedText::of_diff(&diff);

        assert_eq!(
            shown.as_str(),
            "--- /h/u@x/.a\n+++ a\n@@ -1,5 +1,5 @@\n a\r\n-***@old:r\n+***@new:x\n b\n c\n d\n\
             @@ -8,4 +8,4 @@\n g\n h\n i\n-***@old:x\n\\ No newline at end of file\n\
             +***@new:x\n\\ No newline at end of file\n"
        );
    }

    // Only line numbers make a header, so a line dressed as one is redacted.
    #[test]
    fn a_line_that_only_starts_like_a_hunk_header_is_redacted() {
        assert_eq!(
            BoundedText::of_diff("@@ -1 +1 @@ u:tok@host\n").as_str(),
            "***@ -1 +1 ***@ ***@host\n"
        );
    }

    // A diff shows the control characters its files hold, and hides the ones in the
    // user and password of a URL with the rest of it.
    #[test]
    fn a_diff_escapes_control_characters_and_drops_none() {
        let (start, end) = FIXTURE_TOKEN.split_at(FIXTURE_TOKEN.len() - 4);
        let diff = format!(
            "--- a\n+++ b\n@@ -1,3 +1 @@\n-x\u{1b}[0m\u{7}\ty\r\n\
             -\u{1b}[1mhttps://user:{start}\u{1b}[1;31m{end}@host/p\u{1b}[0m\n\
             +\u{1b}]8;;https://{FIXTURE_TOKEN}@host/\u{7}x\n"
        );

        let shown = BoundedText::of_diff(&diff);

        assert_eq!(
            shown.as_str(),
            "--- a\n+++ b\n@@ -1,3 +1 @@\n-x\\u{1b}[0m\\u{7}\ty\r\n\
             -\\u{1b}[1mhttps://***@host/p\\u{1b}[0m\n\
             +\\u{1b}]8;;https://***@host/\\u{7}x\n"
        );
        assert!(BoundedText::of_diff("@@ -1 +1 @@\n+a\u{7}\n").is_altered());
        // A sequence that splits a credential hides no part of it from the rules.
        assert_eq!(
            BoundedText::of_diff("@@ -1 +1 @@\n+to\u{1b}[0mk@host:p\n").as_str(),
            "@@ -1 +1 @@\n+***@host:p\n"
        );
    }

    // Every way of building one removes escape sequences before it redacts, a
    // sequence cut by a read included.
    #[test]
    fn every_bounded_text_is_cleaned_before_it_is_redacted() {
        let text = format!("get \u{1b}[4m{FIXTURE_TOKEN}\u{1b}[0m@host:r\u{7} \u{1b}[31mred\n");
        for (name, bounded) in [
            ("bound", BoundedText::bound(text.as_bytes())),
            ("of", BoundedText::of(&text)),
            ("text_within", BoundedText::text_within(&text, 1000)),
            ("windows", windows_of(text.as_bytes(), 4096).finish()),
            ("windows, small", windows_of(text.as_bytes(), 1).finish()),
        ] {
            assert_eq!(bounded.as_str(), "get ***@host:r red\n", "{name}");
            assert!(bounded.is_altered(), "{name}");
        }
        assert!(BoundedText::bound(b"\x1B[31mred").is_altered());
    }

    // Rendering then bounding is the same bound as on the bytes.
    #[test]
    fn of_bounds_what_it_renders() {
        let long = "Z".repeat(MAX_BOUNDED_BYTES * 3);

        let bounded = BoundedText::of(&long);

        assert_eq!(
            bounded.as_str(),
            BoundedText::bound(long.as_bytes()).as_str()
        );
        assert!(bounded.as_str().contains("bytes elided"));
    }

    #[test]
    fn bound_does_not_split_a_multibyte_character_at_the_head_cut() {
        // A multi-byte character straddling a cut would panic a string slice.
        // Places one across the head cut: its first byte is the last one kept.
        let mut input = vec![b'a'; BOUNDED_END_BYTES - 1];
        input.extend_from_slice("é".as_bytes());
        input.extend(std::iter::repeat_n(b'b', MAX_BOUNDED_BYTES * 2));

        let bounded = BoundedText::bound(&input);

        assert!(bounded.as_str().contains("bytes elided"));
        assert!(
            !bounded.as_str().contains('\u{FFFD}'),
            "{}",
            bounded.as_str()
        );
    }

    #[test]
    fn bound_does_not_split_a_multibyte_character_at_the_tail_cut() {
        // The second cut, which the head-only shape did not have. Here the
        // character's *second* byte is the first one the tail keeps, so the
        // decode starts mid-character rather than ending mid-character.
        let mut input = vec![b'a'; MAX_BOUNDED_BYTES * 2];
        input.extend_from_slice("é".as_bytes());
        input.extend(std::iter::repeat_n(b'b', BOUNDED_END_BYTES - 1));

        let bounded = BoundedText::bound(&input);

        assert!(bounded.as_str().contains("bytes elided"));
        assert!(
            !bounded.as_str().contains('\u{FFFD}'),
            "{}",
            bounded.as_str()
        );
    }

    #[test]
    fn bound_leaves_short_input_alone() {
        assert_eq!(
            BoundedText::bound(b"not logged in").as_str(),
            "not logged in"
        );
    }

    #[test]
    fn bound_keeps_the_end_where_a_failing_command_says_why() {
        // The reason this type keeps both ends. A head-only cut kept `brew`'s
        // download chatter and dropped the `Error:` line it prints last, which
        // is the one thing the reader needed. This test fails against that
        // shape, which is the point of it existing.
        const REASON: &str = "Error: No available formula with the name \"foo\"";

        let mut input = Vec::new();
        while input.len() < MAX_BOUNDED_BYTES * 4 {
            input.extend_from_slice(b"==> Downloading https://ghcr.io/v2/homebrew/core/foo\n");
        }
        input.extend_from_slice(REASON.as_bytes());

        let bounded = BoundedText::bound(&input);

        assert!(
            bounded.as_str().contains(REASON),
            "the failure's reason was elided: {}",
            bounded.as_str()
        );
        assert!(
            bounded.as_str().starts_with("==> Downloading"),
            "the head should survive too: {}",
            bounded.as_str()
        );
    }

    #[test]
    fn bound_cuts_a_long_input_from_the_middle() {
        // The cut is the point of the type; without this the tests above pass
        // against an implementation that marks the output as elided without
        // cutting it. The marker carries no 'x', so the count measures only
        // surviving input, and it must come to the bound rather than twice it -
        // keeping both ends splits the budget, it does not double it.
        let input = vec![b'x'; MAX_BOUNDED_BYTES * 3];

        let bounded = BoundedText::bound(&input);

        assert_eq!(
            bounded.as_str().chars().filter(|c| *c == 'x').count(),
            MAX_BOUNDED_BYTES,
            "exactly the bound should survive, split across the two ends"
        );
        assert!(
            bounded.as_str().starts_with('x') && bounded.as_str().ends_with('x'),
            "both ends should be kept, so neither is the marker"
        );
    }

    #[test]
    fn bound_names_how_many_bytes_it_elided() {
        // "(truncated)" told a reader nothing about scale. Losing 40 bytes and
        // losing 400 KB should not look the same.
        let input = vec![b'x'; MAX_BOUNDED_BYTES * 3];

        let bounded = BoundedText::bound(&input);

        assert!(
            bounded
                .as_str()
                .contains(&format!("… ({} bytes elided) …", MAX_BOUNDED_BYTES * 2)),
            "{}",
            bounded.as_str()
        );
    }

    #[test]
    fn bound_returns_an_input_barely_over_the_bound_whole() {
        // Eliding one byte would spend ~20 on the marker, making the "bounded"
        // string longer than the input it bounded. Below that crossover the
        // input is returned as-is.
        let input = vec![b'x'; MAX_BOUNDED_BYTES + 1];

        let bounded = BoundedText::bound(&input);

        assert_eq!(
            bounded.as_str().chars().filter(|c| *c == 'x').count(),
            input.len()
        );
        assert!(!bounded.as_str().contains("elided"));
        assert!(bounded.as_str().len() <= String::from_utf8_lossy(&input).len());
    }

    #[test]
    fn bound_counts_input_bytes_not_output_length() {
        // Locks the caveat on `bound`: the limit is on what goes in. Every byte
        // here is invalid UTF-8 and decodes to a 3-byte U+FFFD, so the input is
        // at the bound and untouched while the string is three times longer.
        // A reader who assumes `as_str().len() <= MAX_BOUNDED_BYTES` is wrong,
        // and this is where they find out.
        let input = vec![0xff; MAX_BOUNDED_BYTES];

        let bounded = BoundedText::bound(&input);

        assert!(
            !bounded.as_str().ends_with("… (truncated)"),
            "input was at the bound, so nothing should have been cut"
        );
        assert_eq!(bounded.as_str().chars().count(), MAX_BOUNDED_BYTES);
        assert_eq!(bounded.as_str().len(), MAX_BOUNDED_BYTES * 3);
    }

    // The credential straddles the elision cut, so a bound that ran first would
    // keep the start of the token in the head with the `@` in the elided middle,
    // leaving the redaction nothing to anchor on.
    //
    // The fixture has to be placed, not guessed: `assert_secret_free` matches a
    // twelve-character window, so the cut must fall exactly twelve characters
    // into the token. Any later and the whole credential lands in the elided
    // middle, and the test passes whichever runs first.
    #[test]
    fn a_credential_across_the_cut_is_redacted_before_the_bound() {
        const SCAN_WINDOW: usize = 12;
        const URL_PREFIX: &str = "https://user:";

        let head = "b".repeat(BOUNDED_END_BYTES - URL_PREFIX.len() - SCAN_WINDOW - 1);
        let tail = "c".repeat(MAX_BOUNDED_BYTES * 2);
        let text = format!("{head} {URL_PREFIX}{FIXTURE_TOKEN}@host/repo.git {tail}");
        // Positive control: cut where the bound cuts it, the text leaks.
        assert!(text[..BOUNDED_END_BYTES].ends_with(&FIXTURE_TOKEN[..SCAN_WINDOW]));

        let bounded = [
            ("bound", BoundedText::bound(text.as_bytes())),
            ("of", BoundedText::of(&text)),
            (
                "text_within",
                BoundedText::text_within(&text, MAX_BOUNDED_BYTES),
            ),
            ("windows", windows_of(text.as_bytes(), 4096).finish()),
            ("windows, small", windows_of(text.as_bytes(), 1).finish()),
        ];
        for (name, bounded) in bounded {
            test_common::assert_secret_free(&format!("{bounded:?}"), FIXTURE_TOKEN, name);
            assert!(bounded.as_str().contains(" https://***@host/"), "{name}");
            assert!(bounded.as_str().contains("bytes elided"), "{name}");
        }
    }

    // An error that prints its cause only in the alternate form keeps it.
    #[test]
    fn of_keeps_the_cause_an_error_prints_only_when_asked() {
        struct Chained;
        impl std::fmt::Display for Chained {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(if f.alternate() {
                    "Failed to open repository: permission denied"
                } else {
                    "Failed to open repository"
                })
            }
        }

        assert_eq!(
            BoundedText::of(&Chained).as_str(),
            "Failed to open repository: permission denied"
        );
    }

    // The user's own command is quoted as written, and only cut.
    #[test]
    fn own_words_are_cut_and_not_redacted() {
        assert_eq!(
            own_words_within("brew install python@3.14", 100),
            "brew install python@3.14"
        );
        assert!(own_words_within(&"w@x ".repeat(100), 40).contains("bytes elided"));
    }

    // A text of about `len` bytes cycling through `pattern`, cut on a character
    // boundary, so characters of every width land on every cut across sizes.
    fn text_of(pattern: &str, len: usize) -> String {
        let mut text: String = pattern.chars().cycle().take(len).collect();
        text.truncate(text.floor_char_boundary(len));
        text
    }

    // `bytes` pushed into windows in pieces of `step` bytes, cut anywhere, so
    // a piece can end inside a character.
    fn windows_of(bytes: &[u8], step: usize) -> TailWindows {
        let mut windows = TailWindows::new();
        for piece in bytes.chunks(step) {
            windows.push(piece);
        }
        windows
    }

    // The windows of the whole pipe once it has ended.
    fn ends_of(windows: &TailWindows) -> PipeEnds {
        windows.0.clone().finish().0
    }

    // Multibyte text with `byte` written at both of `bound`'s cut points, so a
    // cut on character boundaries and a cut on raw bytes disagree there.
    fn invalid_at_the_cuts(len: usize, byte: u8) -> Vec<u8> {
        let mut bytes = text_of("ab€c😀dé\n", len).into_bytes();
        let len = bytes.len();
        for at in [BOUNDED_END_BYTES, len.saturating_sub(BOUNDED_END_BYTES)] {
            if at < len {
                bytes[at] = byte;
            }
        }
        bytes
    }

    // The lengths to sweep: every length near the bound's thresholds and the
    // windows' edges, and a stride between them.
    fn sweep() -> Vec<usize> {
        let dense = [0..=40, 995..=1010, 1990..=2040, 2990..=3040];
        let mut sizes: Vec<usize> = dense.into_iter().flatten().collect();
        sizes.extend((41..9_000).step_by(97));
        sizes.push(100_000);
        sizes
    }

    // Returns `ends` rendered back into one text, as the marker joins them.
    fn reassembled(ends: Ends<'_>) -> String {
        match ends {
            Ends::Whole(text) => text.to_string(),
            Ends::Cut { head, elided, tail } => format!("{head}{}{tail}", Elision(elided)),
        }
    }

    // Every way of building a bounded text records its ends: they reassemble to
    // its text, and they are cut exactly when the text holds a marker.
    #[test]
    fn every_bounded_text_tells_its_ends_apart() {
        let long = "0123456789\n".repeat(400);
        let mut emoji = vec![b'a'; 999];
        emoji.extend("😀".as_bytes());
        emoji.extend(vec![b'b'; 3000]);
        let mut invalid = vec![b'x'; 2500];
        invalid[1200] = 0xFF;
        let mut cases: Vec<(&str, BoundedText)> = vec![
            ("short", BoundedText::bound(b"not logged in")),
            ("barely over", BoundedText::bound(&[b'y'; 2010])),
            ("long", BoundedText::bound(long.as_bytes())),
            ("split character", BoundedText::bound(&emoji)),
            ("invalid", BoundedText::bound(&invalid)),
            ("short invalid", BoundedText::bound(b"a\xFFb")),
            ("within", BoundedText::text_within(&long, 100)),
            ("of", BoundedText::of(&long)),
        ];
        for step in [7, 4096] {
            cases.push((
                "windows dropped",
                windows_of(long.as_bytes(), step).finish(),
            ));
            cases.push(("windows whole", windows_of(b"short\n", step).finish()));
            cases.push(("windows split character", windows_of(&emoji, step).finish()));
            cases.push(("windows invalid", windows_of(&invalid, step).finish()));
        }
        for (name, bounded) in &cases {
            let ends = bounded.ends();
            assert_eq!(reassembled(ends), bounded.as_str(), "{name}");
            let marked = bounded.as_str().contains("bytes elided");
            assert_eq!(matches!(ends, Ends::Cut { .. }), marked, "{name}");
        }
        let elided = |bounded: &BoundedText| match bounded.ends() {
            Ends::Cut { elided, .. } => elided,
            Ends::Whole(_) => 0,
        };
        assert_eq!(elided(&cases[2].1), (long.len() - 2000) as u64);
    }

    // For any pipe, valid UTF-8 or not, and any way of cutting it into pieces,
    // the windows give what bounding the whole pipe gives.
    #[test]
    fn the_windows_bound_bytes_as_bound_does() {
        let mut dropped = 0;
        let mut whole = 0;
        for size in sweep() {
            // Credentials of every shape, so each cut falls inside one, and one
            // longer than the windows with no `/` or space to settle it.
            let url = text_of("https://us😀er:to,k=en@host/a@b?u=x@y git@h:p\n", size);
            let long = format!("https://{}@host/r", text_of("ab€c😀dé", size));
            let unended = format!("x https://{}", text_of("ab€c@😀dé", size));
            let mut invalid_url = url.clone().into_bytes();
            if let Some(byte) = invalid_url.get_mut(size / 3) {
                *byte = 0xC3;
            }
            let inputs: [(&str, Vec<u8>); 11] = [
                ("urls", url.into_bytes()),
                ("one long userinfo", long.into_bytes()),
                ("at signs with no end", unended.into_bytes()),
                ("urls and an invalid byte", invalid_url),
                ("ascii", text_of("0123456789\n", size).into_bytes()),
                ("multibyte", text_of("ab€c😀dé\n", size).into_bytes()),
                ("two-byte", text_of("é", size).into_bytes()),
                ("x and 0xFF", b"x\xFF".repeat(size / 2)),
                ("continuation at the cuts", invalid_at_the_cuts(size, 0x80)),
                (
                    "truncated lead at the cuts",
                    invalid_at_the_cuts(size, 0xC3),
                ),
                ("multibyte ending in a lead", {
                    let mut bytes = text_of("ab€c😀dé\n", size).into_bytes();
                    bytes.push(0xC3);
                    bytes
                }),
            ];
            for (name, bytes) in inputs {
                for step in [1, 3, 7, 997, 1004, 4096, usize::MAX] {
                    let windows = windows_of(&bytes, step);
                    if ends_of(&windows).dropped() {
                        dropped += 1;
                    } else {
                        whole += 1;
                    }
                    assert_eq!(
                        windows.clone().finish().as_str(),
                        BoundedText::bound(&bytes).as_str(),
                        "{name}, {} bytes, pieces of {step}",
                        bytes.len()
                    );
                    assert_eq!(
                        windows.finish().is_altered(),
                        BoundedText::bound(&bytes).is_altered(),
                        "{name}, {} bytes, pieces of {step}",
                        bytes.len()
                    );
                }
            }
        }
        // Both of `finish`'s routes ran.
        assert!(dropped > 0 && whole > 0, "{dropped} dropped, {whole} whole");
    }

    // Whether a pipe shows anything is judged on all of it, the bytes between the
    // windows included, and does not depend on how it was cut into pieces.
    #[test]
    fn a_pipe_that_shows_nothing_finishes_empty_wherever_it_is_cut() {
        const LONG: usize = 9_000;
        let blank = "\n \t\u{a0}\u{3000}".repeat(LONG / 8);
        let middle = |shown: &[u8]| [blank.as_bytes(), shown, blank.as_bytes()].concat();
        let cases: [(&str, Vec<u8>, bool); 9] = [
            ("empty", Vec::new(), true),
            ("short", b" \n".to_vec(), true),
            ("long", blank.clone().into_bytes(), true),
            ("colored", middle(b"\x1b[32m\x1b[0m"), true),
            ("one letter", middle(b"x"), false),
            ("one wide letter", middle("é".as_bytes()), false),
            ("one invalid byte", middle(b"\xFF"), false),
            (
                "ends in a lead",
                [blank.as_bytes(), b"\xE3"].concat(),
                false,
            ),
            ("short text", b"\x1b[32m ok\x1b[0m".to_vec(), false),
        ];
        for (name, bytes, shows_nothing) in cases {
            let shown = redact_urls(&String::from_utf8_lossy(&bytes)).into_owned();
            assert_eq!(shown.trim().is_empty(), shows_nothing, "{name}: fixture");
            let whole = BoundedText::bound(&bytes);
            let expected = if shows_nothing { "" } else { whole.as_str() };
            for step in [1, 2, 3, 7, 4096, usize::MAX] {
                let finished = windows_of(&bytes, step).finish_or_empty();
                assert_eq!(finished.as_str(), expected, "{name}, pieces of {step}");
                // The redaction passes on whole words, so only pieces given to the
                // ends directly split a character.
                let mut ends = PipeEnds::new();
                shown.as_bytes().chunks(step).for_each(|p| ends.push(p));
                assert_eq!(ends.shows_nothing(), shows_nothing, "{name}, by {step}");
            }
        }
    }

    // The windows hold bytes that `finish` elides, so their `Debug` shows none
    // of the text.
    #[test]
    fn the_windows_debug_shows_no_text() {
        const SECRET: &str = "7Qx9Lm2Vb8Rt4Kp6Zw3NfHj";
        let text = format!("{}{SECRET}{}", "a".repeat(1100), "b".repeat(1300));
        let windows = windows_of(text.as_bytes(), 64);

        test_common::assert_secret_free(&format!("{windows:?}"), SECRET, "the windows' Debug");
        // Positive control: nothing was dropped, so the tail still holds it.
        let ends = ends_of(&windows);
        test_common::assert_secret_free(&format!("{ends:?}"), SECRET, "the ends' Debug");
        assert!(!ends.dropped());
        assert!(
            ends.tail
                .windows(SECRET.len())
                .any(|w| w == SECRET.as_bytes()),
            "the secret never reached the tail"
        );
        test_common::assert_secret_free(windows.finish().as_str(), SECRET, "the bounded text");
    }

    // The carry holds the start of a character, and `Debug` prints neither it
    // nor any other byte.
    #[test]
    fn the_windows_debug_shows_no_carried_byte() {
        let windows = windows_of(b"MARK\xC3", 64);
        let shown = format!("{windows:?}");

        // Positive control: the last byte is carried, not taken for invalid.
        let ends = ends_of(&windows);
        assert!(ends.valid && !ends.utf8(), "the last byte was not carried");
        for byte in ["MARK", "195", "c3", "C3", "77, 65"] {
            assert!(!shown.contains(byte), "{byte:?} in {shown}");
        }
    }

    // The prompt a command wrote is its output, so it is an output part, less
    // its credentials and within its share of the sentence's bound.
    #[test]
    fn an_unanswered_prompt_is_an_output_part() {
        use crate::parts::{Composed as _, Part};

        let asked = |command: &str, prompt: &str| {
            let error = CommandError::InputRequired {
                command: command.to_string(),
                working_directory: "/w".into(),
                prompt: BoundedText::bound(prompt.as_bytes()),
            };
            let parts = error.parts();
            let output: Vec<String> = parts
                .into_iter()
                .filter_map(|part| match part {
                    Part::Output(text) => Some(text.as_str().to_string()),
                    _ => None,
                })
                .collect();
            assert_eq!(output.len(), 1, "{parts:?}");
            output.concat()
        };

        assert_eq!(asked("ask", "Pass\u{200B}word: "), "Pass\u{200B}word: ");
        assert_eq!(
            asked("ask", "Go to https://me:hunter2@x.test? "),
            "Go to https://***@x.test? "
        );
        let long = format!("start{}end", "a".repeat(10 * MAX_BOUNDED_BYTES));
        // A command as long takes half of the sentence's bound.
        let kept = asked(&long, &long);
        assert!(kept.len() < MAX_BOUNDED_BYTES / 2 + 100, "{}", kept.len());
        assert!(kept.starts_with("start") && kept.ends_with("end"), "{kept}");
    }

    // However long the pipe and however it is cut, no more is held than the
    // windows reserve at the start and the word being read.
    #[test]
    fn ten_megabytes_never_grow_the_windows() {
        let bound = TailWindows::MOST_HELD;
        // Large pieces take the replacing route, single bytes the draining one.
        for (len, step) in [(10_000_000, 65_536), (10_000_000, 8192), (1_000_000, 1)] {
            let bytes = text_of("ab€c😀dé\n", len).into_bytes();
            let mut windows = TailWindows::new();
            for (n, piece) in bytes.chunks(step).enumerate() {
                windows.push(piece);
                assert!(
                    windows.capacity() <= bound,
                    "{} bytes held after {} pieces of {step}, of {len}",
                    windows.capacity(),
                    n + 1
                );
            }
            assert_eq!(windows.total(), bytes.len() as u64);
            assert!(ends_of(&windows).dropped(), "a long pipe dropped nothing");
            assert_eq!(
                windows.finish().as_str(),
                BoundedText::bound(&bytes).as_str()
            );
        }
    }
}
