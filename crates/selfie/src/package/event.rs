//! How a package operation reports what it is doing.
//!
//! An operation emits [`PackageEvent`]s as it runs; a UI layer consumes the
//! stream and decides how to show them. That is what lets the CLI print progress
//! to a terminal while the MCP server collects the same events into JSON, with
//! neither choice reaching into the library.

pub mod metadata;

use crate::package::installer::InstalledBy;
use std::num::NonZeroUsize;

pub use self::metadata::OperationType;
pub use crate::package::collect::directory::{
    DotfilesDirectoryWarning, TrackDirectoryRefusal, UnreadableDotfilesDirectory,
};
pub use crate::package::collect::warning::CollectionRefusal;

/// Represents the completion status of steps in an operation
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepCount {
    pub completed: usize,
    pub total: usize,
}

impl StepCount {
    #[must_use]
    pub fn new(completed: usize, total: usize) -> Self {
        Self { completed, total }
    }
}

/// Whether a progress step waits on something outside selfie.
///
/// A consumer shows a waiting step until its [`PackageEvent::StepEnded`]; a
/// local one is detail a consumer may hide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    /// Work selfie does itself, such as reading spec files.
    Local,
    /// A configured command, a provider command or a network call that selfie
    /// has started and is waiting on. The step's message names what it waits
    /// on. Waiting steps may overlap, so each carries its own id, and exactly
    /// one [`PackageEvent::StepEnded`] with that id follows.
    Waiting(StepId),
}

/// Identifies one waiting step, from its [`StepKind::Waiting`] progress event
/// to its [`PackageEvent::StepEnded`]. Unique within the process, and a step
/// started later has a greater id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StepId(u64);

impl StepId {
    /// A fixed id, for building events in tests.
    #[cfg(any(test, feature = "with_mocks"))]
    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    fn next() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

/// How a waiting step ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepEnding {
    /// What was waited on finished and gave its answer, whatever that answer
    /// was: a check command that reports "not installed" still succeeded.
    Succeeded,
    /// What was waited on failed, timed out or could not start.
    Failed,
    /// The run was canceled while it waited.
    Canceled,
    /// Nothing it was waiting to run ran: what the step was for was refused
    /// before any command started.
    NotRun,
}

/// A spec file or directory whose entries a run could not compare with its own.
///
/// [`Display`](fmt::Display) words it as the run names it: `packages/<file>`,
/// `dotfiles/<file>`, or "the dotfiles directory".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UncheckedSource {
    /// A spec file, by the directory it is in and its file name.
    SpecFile {
        /// Which configured directory holds it.
        base: BaseKind,
        /// Its file name.
        file: String,
    },
    /// The dotfiles directory, which could not be read, so its specs are unknown.
    DotfilesDirectory,
}

impl UncheckedSource {
    /// The spec file at `path`, in the directory `base`.
    #[must_use]
    pub fn spec_file(path: &std::path::Path, base: BaseKind) -> Self {
        Self::SpecFile {
            base,
            file: path.file_name().map_or_else(
                || path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            ),
        }
    }
}

impl Composed for UncheckedSource {
    fn parts(&self) -> Parts<'_> {
        match self {
            Self::SpecFile { base, file } => Parts::new().path(std::path::PathBuf::from(format!(
                "{}/{file}",
                base.directory_name()
            ))),
            Self::DotfilesDirectory => Parts::new().text("the dotfiles directory"),
        }
    }
}

crate::parts::display_from_parts!(UncheckedSource);

/// Which configured directory a dotfile's source is read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BaseKind {
    /// The package directory, where package specs live.
    PackageDirectory,
    /// The dotfiles directory, where standalone dotfile specs live.
    DotfilesDirectory,
}

impl BaseKind {
    /// The directory's conventional name, the word selfie uses for it in a
    /// short path: "packages" or "dotfiles".
    #[must_use]
    pub fn directory_name(self) -> &'static str {
        match self {
            Self::PackageDirectory => "packages",
            Self::DotfilesDirectory => "dotfiles",
        }
    }
}

/// The directory a source is relative to, and which one it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceBase {
    /// Which configured directory this is.
    pub kind: BaseKind,
    /// The directory, as configured.
    pub directory: std::path::PathBuf,
}

/// A file in the user's repository, placed under the configured directory it
/// lies in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoPath {
    /// The directory `path` is relative to, or `None` when the file lies under
    /// neither configured directory, and `path` is then the full path.
    pub base: Option<SourceBase>,
    /// The file, relative to `base`.
    pub path: std::path::PathBuf,
}

impl RepoPath {
    /// The file's full path.
    #[must_use]
    pub fn absolute(&self) -> std::path::PathBuf {
        match &self.base {
            Some(base) => base.directory.join(&self.path),
            None => self.path.clone(),
        }
    }
}

/// Where a dotfile's content comes from, as events report it.
///
/// Converts to its kind as a label for an adapter: `file`, `template`,
/// `command` or `recorded`.
#[derive(Debug, Clone, PartialEq, Eq, strum::IntoStaticStr, strum::EnumDiscriminants)]
#[strum(serialize_all = "snake_case")]
#[strum_discriminants(derive(strum::EnumIter))]
pub enum DotfileSource {
    /// A repository file, copied as it is.
    File(RepoPath),
    /// A repository file rendered by substituting named values.
    Template {
        /// The template.
        file: RepoPath,
        /// The names of the values it substitutes.
        vars: Vec<String>,
    },
    /// A command whose output is the content.
    Command(String),
    /// A source from a deploy record that names no base: the spelling the record
    /// holds, relative to a directory that is not known.
    Recorded(String),
}

impl DotfileSource {
    /// The repository file, when the source is a file or a template.
    #[must_use]
    pub fn repo_path(&self) -> Option<&RepoPath> {
        match self {
            Self::File(file) | Self::Template { file, .. } => Some(file),
            Self::Command(_) | Self::Recorded(_) => None,
        }
    }

    /// The file's full path, when the source is a file or a template.
    #[must_use]
    pub fn absolute(&self) -> Option<std::path::PathBuf> {
        self.repo_path().map(RepoPath::absolute)
    }

    /// The directory a file or template is read from, when it lies under a
    /// configured one.
    #[must_use]
    pub fn base(&self) -> Option<&SourceBase> {
        self.repo_path().and_then(|file| file.base.as_ref())
    }
}

/// The source in full: a file's full path with any var names, the command, or
/// the recorded spelling.
impl fmt::Display for DotfileSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write(f, Self::absolute)
    }
}

impl DotfileSource {
    /// The source as a line under its base directory's heading reads it: a
    /// file's path relative to its base, or in full when it has none; otherwise
    /// as [`Display`](fmt::Display) shows it.
    #[must_use]
    pub fn relative(&self) -> impl fmt::Display + '_ {
        struct Relative<'a>(&'a DotfileSource);
        impl fmt::Display for Relative<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                // A file with no base already holds its full path, so `path` is
                // right whether or not there is one.
                self.0
                    .write(f, |source| source.repo_path().map(|file| file.path.clone()))
            }
        }
        Relative(self)
    }

    fn write(
        &self,
        f: &mut fmt::Formatter<'_>,
        path_of: impl Fn(&Self) -> Option<std::path::PathBuf>,
    ) -> fmt::Result {
        match self {
            Self::File(_) => {
                let path = path_of(self).unwrap_or_default();
                crate::package::write_file_source(f, &path.display(), &[])
            }
            Self::Template { vars, .. } => {
                let path = path_of(self).unwrap_or_default();
                let vars: Vec<&str> = vars.iter().map(String::as_str).collect();
                crate::package::write_file_source(f, &path.display(), &vars)
            }
            Self::Command(command) => crate::package::write_command_source(f, command),
            Self::Recorded(spelling) => f.write_str(spelling),
        }
    }
}

impl From<(usize, usize)> for StepCount {
    fn from((completed, total): (usize, usize)) -> Self {
        Self::new(completed, total)
    }
}

use std::{
    fmt::{self, Debug},
    pin::Pin,
    time::Instant,
};

use futures::Stream;

use crate::commands::runner::TimedOut;
use crate::fs::FileMode;
use crate::package::{PrivateBecause, SpelledPath};
use crate::parts::{Composed, Message, Parts};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Type alias for a stream of package events
///
/// This stream emits [`PackageEvent`] items as operations progress, allowing
/// consumers to react to operation updates in real-time. The stream is pinned
/// and boxed to enable dynamic dispatch and async iteration.
pub type EventStream = Pin<Box<dyn Stream<Item = PackageEvent> + Send>>;

/// Create an event stream from an async closure.
///
/// Spawns a tokio task that runs the closure with a channel sender, and returns
/// the receiving end as a pinned stream. This is the standard pattern for
/// creating event streams across all services (`PackageService`, `DotfileService`,
/// `SyncService`).
pub fn create_event_stream<F, Fut>(f: F) -> EventStream
where
    F: FnOnce(mpsc::Sender<PackageEvent>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    let rx = spawn_producer(f);
    Box::pin(futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|event| (event, rx))
    }))
}

// The event channel and the task filling it, shared by both stream constructors.
fn spawn_producer<F, Fut>(f: F) -> mpsc::Receiver<PackageEvent>
where
    F: FnOnce(mpsc::Sender<PackageEvent>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    let (tx, rx) = mpsc::channel(32);
    tokio::spawn(async move {
        f(tx).await;
    });
    rx
}

/// Create an event stream as [`create_event_stream`] does, also handing the
/// closure a [`Settle`] that waits for the stream's consumer to catch up.
pub(crate) fn create_settling_event_stream<F, Fut>(f: F) -> EventStream
where
    F: FnOnce(mpsc::Sender<PackageEvent>, Settle) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    let (settle_tx, settle) = mpsc::channel(1);
    let events = spawn_producer(move |tx| f(tx, Settle(settle_tx)));

    // `held` is a request that arrived while an event was still buffered.
    Box::pin(futures::stream::unfold(
        (events, settle, None),
        |(mut events, mut settle, mut held): (_, _, Option<oneshot::Sender<()>>)| async move {
            loop {
                // Biased toward events, so a settle is answered only once the
                // buffer is empty and the consumer is back for the next one.
                // `recv` is cancel safe: a settle that wins took no event. A
                // closed settle channel disables only its own arm.
                tokio::select! {
                    biased;
                    event = events.recv() => {
                        return event.map(|event| (event, (events, settle, held)));
                    }
                    () = std::future::ready(()), if held.is_some() => {
                        if let Some(done) = held.take() {
                            let _ = done.send(());
                        }
                    }
                    Some(done) = settle.recv(), if held.is_none() => {
                        // An event pushed between the two arms' polls is visible
                        // now, since the request was pushed after it, so the
                        // request waits for the buffer to empty. That window is
                        // a race between two threads, so no deterministic test
                        // reaches it.
                        if events.is_empty() {
                            let _ = done.send(());
                        } else {
                            held = Some(done);
                        }
                    }
                }
            }
        },
    ))
}

/// A handle that waits for a stream's consumer to catch up. Only
/// [`create_settling_event_stream`] makes one.
pub(crate) struct Settle(mpsc::Sender<oneshot::Sender<()>>);

/// How a [`Settle::settled`] wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettleOutcome {
    /// The consumer took every earlier event and asked for the next.
    CaughtUp,
    /// The run was canceled first.
    Canceled,
    /// The stream was dropped, so nothing reads it.
    Dropped,
}

impl Settle {
    /// Wait until the consumer has taken every event sent before the call and
    /// asked for the next one, and say how the wait ended. A canceled `token`
    /// ends it as [`SettleOutcome::Canceled`], even when the consumer has also caught
    /// up. While the consumer holds the stream without reading it, only the
    /// token ends the wait.
    pub(crate) async fn settled(&self, token: &CancellationToken) -> SettleOutcome {
        let (done, answered) = oneshot::channel();
        // A request left unanswered by an earlier canceled wait can still fill
        // the channel, so the send waits on the token too.
        tokio::select! {
            () = token.cancelled() => return SettleOutcome::Canceled,
            sent = self.0.send(done) => {
                if sent.is_err() {
                    return SettleOutcome::Dropped;
                }
            }
        }
        // `closed` as well as the answer: a request pushed while the stream
        // is being dropped can land after the drop drained the channel, and
        // its oneshot sender then lives as long as this handle does. That
        // window is a race between two threads, between the send's reserve
        // and its push, so no deterministic test reaches it. Biased toward the
        // token, so a canceled run never reports that it caught up.
        tokio::select! {
            biased;
            () = token.cancelled() => SettleOutcome::Canceled,
            answer = answered => match answer {
                Ok(()) => SettleOutcome::CaughtUp,
                Err(_) => SettleOutcome::Dropped,
            },
            () = self.0.closed() => SettleOutcome::Dropped,
        }
    }
}

/// Internal event sender for package operations
///
/// Provides a high-level interface for emitting package events with consistent
/// operation context. Automatically includes operation metadata in all events
/// and handles the underlying channel communication.
#[derive(Debug, Clone)]
pub(crate) struct EventSender {
    operation_info: OperationInfo,
    tx: mpsc::Sender<PackageEvent>,
}

// The one warning-level record for an event a warning travels in, so a plain
// warning and a typed one log alike.
fn log_warning(operation_info: &OperationInfo, message: &str) {
    tracing::warn!(
        operation_type = operation_info.operation_type.to_string(),
        package_name = &operation_info.package_name,
        environment = &operation_info.environment,
        message = message,
    );
}

/// Log that the packages `names` were refused whole for `reason`.
fn log_refused(
    operation_info: &OperationInfo,
    kind: RefusalKind,
    names: &[&str],
    reason: &impl std::fmt::Display,
) {
    tracing::warn!(
        operation_type = operation_info.operation_type.to_string(),
        environment = &operation_info.environment,
        kind = ?kind,
        packages = ?names,
        reason = %reason,
        "packages refused",
    );
}

impl EventSender {
    /// Create an event sender that stamps every event with this operation's
    /// context.
    pub(crate) fn new_with_context(
        tx: mpsc::Sender<PackageEvent>,
        operation_type: OperationType,
        package_name: String,
        environment: String,
        context: OperationContext,
    ) -> Self {
        let operation_info = OperationInfo {
            id: Uuid::new_v4(),
            operation_type,
            package_name,
            environment,
            context,
            timestamp: Instant::now(),
        };

        Self { operation_info, tx }
    }

    /// Send an event to every consumer on the stream.
    ///
    /// A send error is ignored: it means the consumer has disconnected, which is
    /// not a failure of the operation being reported.
    pub(crate) async fn send(&self, event: PackageEvent) {
        let _ = self.tx.send(event).await;
    }

    /// Send a started event for the operation
    pub(crate) async fn send_started(&self) {
        let operation_info = self.touch_operation_info();

        tracing::trace!(
            operation_type = operation_info.operation_type.to_string(),
            package_name = &operation_info.package_name,
            environment = &operation_info.environment,
            "operation started",
        );

        self.send(PackageEvent::Started { operation_info }).await;
    }

    /// Send a progress update
    pub(crate) async fn send_progress(
        &self,
        step: usize,
        total_steps: usize,
        kind: StepKind,
        message: impl Into<Message>,
    ) {
        let operation_info = self.touch_operation_info();
        let message = message.into();

        tracing::info!(
            operation_type = operation_info.operation_type.to_string(),
            package_name = &operation_info.package_name,
            environment = &operation_info.environment,
            message = message.to_string(),
            "operation progress",
        );

        #[allow(clippy::cast_precision_loss)]
        let percent_complete = if total_steps == 0 {
            0.0
        } else {
            step as f32 / total_steps as f32
        };
        self.send(PackageEvent::Progress {
            operation_info,
            step,
            total_steps,
            percent_complete,
            kind,
            message,
        })
        .await;
    }

    /// Send a waiting step that is not one of a numbered sequence: its `step`
    /// and `total_steps` are both 0. The caller must end it with
    /// [`send_step_ended`](Self::send_step_ended).
    #[must_use = "a waiting step must be ended with `send_step_ended`"]
    pub(crate) async fn send_waiting(&self, message: impl Into<Message>) -> StepId {
        self.send_waiting_progress(0, 0, message).await
    }

    /// Send a numbered waiting step. The caller must end it with
    /// [`send_step_ended`](Self::send_step_ended).
    #[must_use = "a waiting step must be ended with `send_step_ended`"]
    pub(crate) async fn send_waiting_progress(
        &self,
        step: usize,
        total_steps: usize,
        message: impl Into<Message>,
    ) -> StepId {
        let id = StepId::next();
        self.send_progress(step, total_steps, StepKind::Waiting(id), message)
            .await;
        id
    }

    /// End the waiting step `step`.
    pub(crate) async fn send_step_ended(&self, step: StepId, ending: StepEnding) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::StepEnded {
            operation_info,
            step,
            ending,
        })
        .await;
    }

    /// Send a completion event with the operation result
    pub(crate) async fn send_completed(&self, result: OperationResult) {
        let operation_info = self.touch_operation_info();

        tracing::info!(
            operation_type = operation_info.operation_type.to_string(),
            package_name = &operation_info.package_name,
            environment = &operation_info.environment,
            success = matches!(&result, OperationResult::Success(_)),
            "operation completed",
        );

        self.send(PackageEvent::Completed {
            operation_info,
            result,
        })
        .await;
    }

    /// Emit `message` as both a tracing record and the event variant matching
    /// `level`.
    pub(crate) async fn send_log(&self, level: LogLevel, message: impl fmt::Display) {
        let operation_info = self.touch_operation_info();
        let message = message.to_string();

        match level {
            LogLevel::Trace => {
                tracing::trace!(
                    operation_type = operation_info.operation_type.to_string(),
                    package_name = &operation_info.package_name,
                    environment = &operation_info.environment,
                    message = &message,
                );
                self.send(PackageEvent::Trace {
                    operation_info,
                    message,
                })
                .await;
            }
            LogLevel::Debug => {
                tracing::debug!(
                    operation_type = operation_info.operation_type.to_string(),
                    package_name = &operation_info.package_name,
                    environment = &operation_info.environment,
                    message = &message,
                );
                self.send(PackageEvent::Debug {
                    operation_info,
                    message,
                })
                .await;
            }
        }
    }

    /// Send a line of the output of the command waiting step `step` runs.
    pub(crate) async fn send_info(&self, step: StepId, output: ConsoleOutput) {
        let operation_info = self.touch_operation_info();

        // This records the length and never the text: a subscriber is an egress
        // of its own, and an adapter that shows the output already has it from
        // the event.
        let stream: &'static str = (&output).into();
        let text_len = output.text().len();
        tracing::info!(
            operation_type = operation_info.operation_type.to_string(),
            package_name = &operation_info.package_name,
            environment = &operation_info.environment,
            stream,
            text_len,
        );

        self.send(PackageEvent::Info {
            operation_info,
            step,
            output,
        })
        .await;
    }

    // Convenience methods for common logging levels
    pub(crate) async fn send_trace(&self, message: impl fmt::Display) {
        self.send_log(LogLevel::Trace, message).await;
    }

    pub(crate) async fn send_debug(&self, message: impl fmt::Display) {
        self.send_log(LogLevel::Debug, message).await;
    }

    /// Report what the run could not use, and so could not check for a shared
    /// target.
    pub(crate) async fn send_collisions_unchecked(&self, sources: Vec<UncheckedSource>) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::CollisionsUnchecked {
            operation_info,
            sources,
        })
        .await;
    }

    /// Report something the command goes on past, worded from parts, as a
    /// warning-level log record and the event.
    pub(crate) async fn send_warning(&self, warning: impl Into<Warning>) {
        let warning = warning.into();
        let operation_info = self.touch_operation_info();
        log_warning(&operation_info, &warning.to_string());
        self.send(PackageEvent::Warning {
            operation_info,
            warning,
        })
        .await;
    }

    /// Report a package file that could not be parsed, at the level
    /// [`SpecSkipped`](PackageEvent::SpecSkipped) gives such a file.
    ///
    /// The failure travels whole; nothing here renders a sentence.
    pub(crate) async fn send_spec_skipped(
        &self,
        level: crate::validation::ValidationLevel,
        error: crate::package::port::PackageParseError,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::SpecSkipped {
            operation_info,
            level,
            error,
        })
        .await;
    }

    /// Report packages refused whole: one event for each distinct kind and
    /// reason, in the order each pair first appears, naming every package
    /// refused for it.
    pub(crate) async fn send_packages_refused(
        &self,
        refusals: impl IntoIterator<Item = PackageRefusal>,
    ) {
        for (kind, reason, packages) in group_refusals(refusals) {
            self.send_refused_group(kind, reason, packages).await;
        }
    }

    /// Report `packages`, all refused whole as `kind` for `reason`, as one
    /// event.
    pub(crate) async fn send_refused_group(
        &self,
        kind: RefusalKind,
        reason: Message,
        packages: Vec<RefusedPackage>,
    ) {
        let operation_info = self.touch_operation_info();
        let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
        log_refused(&operation_info, kind, &names, &reason);
        self.send(PackageEvent::PackagesRefused {
            operation_info,
            kind,
            reason,
            packages,
        })
        .await;
    }

    /// Report something a validation of every spec could not validate, which its
    /// result lists too, with the log record any other operation makes of it.
    pub(crate) async fn send_unvalidated(&self, refusal: CollectionRefusal) {
        let operation_info = self.touch_operation_info();
        match &refusal {
            CollectionRefusal::UnreadableDotfilesDirectory(_) => {
                log_warning(&operation_info, &refusal.to_string());
            }
            CollectionRefusal::AmbiguousName { name, .. } => log_refused(
                &operation_info,
                RefusalKind::AmbiguousName,
                &[name],
                &refusal,
            ),
            // Reported by its event alone, as a skipped spec is everywhere.
            CollectionRefusal::UnloadableSpec { .. } => {}
        }
        self.send(PackageEvent::Unvalidated {
            operation_info,
            refusal,
        })
        .await;
    }

    /// Report the recommended packages a cancel left untried.
    pub(crate) async fn send_recommends_untried(&self, names: Vec<String>) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::RecommendsUntried {
            operation_info,
            names,
        })
        .await;
    }

    /// Send a cancellation event
    pub(crate) async fn send_canceled(&self, reason: Cancellation) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::Canceled {
            operation_info,
            reason,
        })
        .await;
    }

    /// Send package information data
    pub(crate) async fn send_package_info(&self, package_info: PackageInfoData) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::PackageInfoLoaded {
            operation_info,
            package_info,
        })
        .await;
    }

    /// Send environment status data
    pub(crate) async fn send_environment_status(&self, environment_status: EnvironmentStatusData) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::EnvironmentStatusChecked {
            operation_info,
            environment_status,
        })
        .await;
    }

    /// Send package list data
    pub(crate) async fn send_package_list(&self, package_list: PackageListData) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::PackageListLoaded {
            operation_info,
            package_list,
        })
        .await;
    }

    /// Send sorted filtered package list ready for display
    pub(crate) async fn send_package_list_ready(&self, packages: Vec<String>) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::PackageListReady {
            operation_info,
            packages,
        })
        .await;
    }

    /// Send check result data
    pub(crate) async fn send_check_result(&self, check_result: CheckResultData) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::CheckResultCompleted {
            operation_info,
            check_result,
        })
        .await;
    }

    /// Send a package's installed-by result
    pub(crate) async fn send_installed_by_result(
        &self,
        installed_by_result: InstalledByResultData,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::InstalledByResultCompleted {
            operation_info,
            installed_by_result,
        })
        .await;
    }

    /// Send validation result data
    pub(crate) async fn send_validation_result(&self, validation_result: ValidationResultData) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::ValidationResultCompleted {
            operation_info,
            validation_result,
        })
        .await;
    }

    /// Send individual package list item data (for streaming)
    pub(crate) async fn send_package_list_item(&self, package_item: PackageListItem) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::PackageListItemCompleted {
            operation_info,
            package_item,
        })
        .await;
    }

    /// Send a recommend-started event
    pub(crate) async fn send_recommend_started(&self, recommend_name: impl fmt::Display) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::RecommendStarted {
            operation_info,
            recommend_name: recommend_name.to_string(),
        })
        .await;
    }

    /// Send a recommend-succeeded event
    pub(crate) async fn send_recommend_succeeded(&self, recommend_name: impl fmt::Display) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::RecommendSucceeded {
            operation_info,
            recommend_name: recommend_name.to_string(),
        })
        .await;
    }

    /// Send a recommend-failed event
    pub(crate) async fn send_recommend_failed(
        &self,
        recommend_name: impl fmt::Display,
        error: Box<OperationFailure>,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::RecommendFailed {
            operation_info,
            recommend_name: recommend_name.to_string(),
            error,
        })
        .await;
    }

    /// Report that `package_name`, which `recommend_name` needs, settled
    /// earlier in this install run.
    pub(crate) async fn send_settled_earlier(
        &self,
        package_name: impl fmt::Display,
        recommend_name: impl fmt::Display,
        settled: Settled,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::SettledEarlier {
            operation_info,
            package_name: package_name.to_string(),
            recommend_name: recommend_name.to_string(),
            settled,
        })
        .await;
    }

    /// Report what became of `package_name` in an install over every package.
    pub(crate) async fn send_bulk_install_outcome(
        &self,
        package_name: impl fmt::Display,
        outcome: BulkOutcome,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::BulkInstallOutcome {
            operation_info,
            package_name: package_name.to_string(),
            outcome,
        })
        .await;
    }

    /// Report that an install over every package would install `package_name`,
    /// because `required_by` needs it unless that is `None`.
    pub(crate) async fn send_install_planned(
        &self,
        package_name: impl fmt::Display,
        required_by: Option<String>,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::InstallPlanned {
            operation_info,
            package_name: package_name.to_string(),
            required_by,
        })
        .await;
    }

    /// Send individual spec list item data (for streaming)
    pub(crate) async fn send_spec_list_item(&self, spec_item: SpecListItem) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::SpecListItemCompleted {
            operation_info,
            spec_item,
        })
        .await;
    }

    /// Send the dotfile listing.
    pub(crate) async fn send_dotfile_list(&self, dotfile_list: DotfileListData) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::DotfileListLoaded {
            operation_info,
            dotfile_list,
        })
        .await;
    }

    /// Send spec list summary data
    pub(crate) async fn send_spec_list(&self, spec_list: SpecListData) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::SpecListLoaded {
            operation_info,
            spec_list,
        })
        .await;
    }

    /// Send removal dependency info event
    pub(crate) async fn send_removal_dependency_info(
        &self,
        package_name: String,
        dependent_packages: Vec<String>,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::RemovalDependencyInfo {
            operation_info,
            package_name,
            dependent_packages,
        })
        .await;
    }

    /// Send dotfile cleanup info event (during package removal)
    pub(crate) async fn send_dotfile_cleanup_info(
        &self,
        package_name: String,
        dotfile_targets: Vec<String>,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::DotfileCleanupInfo {
            operation_info,
            package_name,
            dotfile_targets,
        })
        .await;
    }

    /// Send a dotfile-deploying event
    pub(crate) async fn send_dotfile_deploying(
        &self,
        source: &DotfileSource,
        target: impl fmt::Display,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::DotfileDeploying {
            operation_info,
            source: source.clone(),
            target: target.to_string(),
        })
        .await;
    }

    /// Send a dotfile-deployed event
    ///
    /// `backup` is where the target's former content was copied, or `None` when
    /// nothing was kept.
    pub(crate) async fn send_dotfile_deployed(
        &self,
        source: &DotfileSource,
        target: impl fmt::Display,
        backup: Option<&std::path::Path>,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::DotfileDeployed {
            operation_info,
            source: source.clone(),
            target: target.to_string(),
            backup: backup.map(|path| path.display().to_string()),
        })
        .await;
    }

    /// Send a dotfile-skipped event
    pub(crate) async fn send_dotfile_skipped(
        &self,
        source: &DotfileSource,
        target: impl fmt::Display,
        reason: SkipReason,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::DotfileSkipped {
            operation_info,
            source: source.clone(),
            target: target.to_string(),
            reason,
        })
        .await;
    }

    /// Report a dotfile entry refused in `package`, whose target the package file
    /// spells `spec_target`.
    pub(crate) async fn send_dotfile_refused(
        &self,
        package: &str,
        spec_target: SpelledPath<'_>,
        refusal: Refusal,
    ) {
        let operation_info = self.touch_operation_info();
        tracing::warn!(
            operation_type = operation_info.operation_type.to_string(),
            environment = &operation_info.environment,
            package,
            spec_target = spec_target.as_written(),
            condition = ?refusal.condition,
            at = ?refusal.at,
            message = %refusal.message,
        );
        self.send(PackageEvent::DotfileRefused {
            operation_info,
            package: package.to_string(),
            spec_target: spec_target.as_written().to_string(),
            refusal,
        })
        .await;
    }

    /// Report a dotfile entry in `package`, whose target the package file spells
    /// `spec_target`, where an operation selfie ran failed.
    pub(crate) async fn send_dotfile_failed(
        &self,
        package: &str,
        spec_target: SpelledPath<'_>,
        failed: FailedOperation,
    ) {
        let failure = failed.of_entry(package, spec_target);
        let operation_info = self.touch_operation_info();
        tracing::warn!(
            operation_type = operation_info.operation_type.to_string(),
            environment = &operation_info.environment,
            package,
            spec_target = spec_target.as_written(),
            operation = ?failure.operation,
            message = %failure.message,
        );
        self.send(PackageEvent::DotfileFailed {
            operation_info,
            package: package.to_string(),
            spec_target: spec_target.as_written().to_string(),
            failure,
        })
        .await;
    }

    /// Send a dotfile-conflict event
    pub(crate) async fn send_dotfile_conflict(
        &self,
        source: &DotfileSource,
        target: impl fmt::Display,
        detail: ConflictReport,
        declined: bool,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::DotfileConflict {
            operation_info,
            source: source.clone(),
            target: target.to_string(),
            detail,
            declined,
        })
        .await;
    }

    /// Send a dotfile-orphaned event
    pub(crate) async fn send_dotfile_orphaned(
        &self,
        source: &DotfileSource,
        target: impl fmt::Display,
        package: Option<&str>,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::DotfileOrphaned {
            operation_info,
            source: source.clone(),
            target: target.to_string(),
            package: package.map(str::to_string),
        })
        .await;
    }

    /// Announce the dotfile entries a run is about to walk.
    pub(crate) async fn send_dotfile_entries_planned(&self, entries: Vec<PlannedEntry>) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::DotfileEntriesPlanned {
            operation_info,
            entries,
        })
        .await;
    }

    /// Send an event naming the packages of the install whose dotfiles the deploy
    /// leaves out.
    pub(crate) async fn send_dotfiles_left_out(&self, packages: Vec<LeftOut>) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::DotfilesLeftOut {
            operation_info,
            packages,
        })
        .await;
    }

    /// Send an event naming the package whose entries the run walks next.
    pub(crate) async fn send_dotfiles_of_package(&self, package_name: impl Into<String>) {
        let operation_info = self.touch_operation_info();

        self.send(PackageEvent::DotfilesOfPackage {
            operation_info,
            package_name: package_name.into(),
        })
        .await;
    }

    /// Send a dotfile-drift-detected event for an entry whose content or mode
    /// drifted, or that is new.
    pub(crate) async fn send_dotfile_drift_detected(
        &self,
        source: &DotfileSource,
        target: impl fmt::Display,
        drift_type: Option<DriftType>,
        mode: Option<ModeDifference>,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::DotfileDriftDetected {
            operation_info,
            source: source.clone(),
            target: target.to_string(),
            drift_type,
            mode,
        })
        .await;
    }

    /// Send a dotfile-mode-set event, `dry_run` for a mode only previewed.
    pub(crate) async fn send_dotfile_mode_set(
        &self,
        source: &DotfileSource,
        target: impl fmt::Display,
        difference: ModeDifference,
        dry_run: bool,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::DotfileModeSet {
            operation_info,
            source: source.clone(),
            target: target.to_string(),
            difference,
            dry_run,
        })
        .await;
    }

    /// Send a dotfile-mode-pending event.
    pub(crate) async fn send_dotfile_mode_pending(
        &self,
        source: &DotfileSource,
        target: impl fmt::Display,
        difference: ModeDifference,
        until: PendingUntil,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::DotfileModePending {
            operation_info,
            source: source.clone(),
            target: target.to_string(),
            difference,
            until,
        })
        .await;
    }

    /// Send a post-install note event
    pub(crate) async fn send_post_install_note(
        &self,
        package_name: impl fmt::Display,
        note: impl fmt::Display,
    ) {
        let operation_info = self.touch_operation_info();
        self.send(PackageEvent::PostInstallNote {
            operation_info,
            package_name: package_name.to_string(),
            note: note.to_string(),
        })
        .await;
    }

    /// Get a snapshot of the current operation info with a fresh timestamp.
    ///
    /// Used when constructing custom event variants (e.g., `SyncRepoStatus`)
    /// that carry their own `OperationInfo` field.
    pub(crate) fn operation_info(&self) -> OperationInfo {
        self.touch_operation_info()
    }

    fn touch_operation_info(&self) -> OperationInfo {
        let mut info = self.operation_info.clone();
        info.timestamp = Instant::now();
        info
    }
}

/// Information about the operation that generated an event
#[derive(Debug, Clone)]
pub struct OperationInfo {
    /// Unique ID for the operation
    pub id: Uuid,
    /// Type of operation
    pub operation_type: OperationType,
    /// Name of the package being operated on
    pub package_name: String,
    /// Environment context
    pub environment: String,
    /// Additional operation-specific context
    pub context: OperationContext,
    /// Timestamp when the event was created
    pub timestamp: Instant,
}

/// Operation-specific data that does not belong on [`OperationInfo`].
#[derive(Debug, Clone, Default)]
pub struct OperationContext {
    /// Package file path (used by validate, create operations)
    pub package_path: Option<std::path::PathBuf>,
    /// Target environment for cross-environment operations
    pub target_environment: Option<String>,
    /// What an install was asked for beyond the package
    pub install: InstallAsked,
}

/// What an install was asked for beyond which packages to install, so that a
/// command to run it again asks for the same.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InstallAsked {
    /// Recommended packages are not installed, as in every install of all packages.
    pub skip_recommends: bool,
    /// The dotfiles of the packages it installs are deployed after it.
    pub deploy_dotfiles: bool,
}

/// Result of an operation.
///
/// Each [`OperationSuccess`] variant carries the fields a caller needs to render
/// it, so match on the variant rather than parsing a message:
///
/// ```rust
/// use selfie::package::event::{OperationResult, OperationSuccess};
///
/// fn render(result: OperationResult) -> String {
///     match result {
///         OperationResult::Success(OperationSuccess::PackageInstalled {
///             package_name,
///             was_already_installed,
///             ..
///         }) if was_already_installed => format!("{package_name} was already installed"),
///         OperationResult::Success(_) => "done".to_string(),
///         OperationResult::Failure(failure) => format!("failed: {failure}"),
///     }
/// }
/// ```
#[derive(Debug, Clone)]
pub enum OperationResult {
    Success(OperationSuccess),
    Failure(OperationFailure),
}

impl OperationResult {
    /// How the operation scores; see [`Outcome`].
    #[must_use]
    pub fn outcome(&self) -> Outcome {
        // The one verdict: the CLI's exit code and the MCP envelope both come
        // from here, so neither decides for itself what a result means.
        match self {
            OperationResult::Success(success) => success.outcome(),
            OperationResult::Failure(_) => Outcome::Failed,
        }
    }
}

/// A package an install covered whose dotfiles the deploy after it leaves out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftOut {
    pub package_name: String,
    pub reason: NotDeployedReason,
    /// The command that deploys them: for a package that is not installed, the one
    /// that runs the install again. `None` when no shell word can carry a name it
    /// needs.
    pub command: Option<crate::parts::SuggestedCommand>,
}

/// Why an install did not deploy a package's dotfiles.
///
/// Converts to a label for an adapter: `not_installed`, `no_check_command` or
/// `no_check_answer`.
// Declared in the order a run lists its left-out packages by, which is what the
// derived order compares.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, strum::IntoStaticStr, strum::VariantNames,
)]
#[strum(serialize_all = "snake_case")]
pub enum NotDeployedReason {
    /// The run neither installed it nor found it installed: it failed, or the
    /// run did not get to it.
    NotInstalled,
    /// It has no check command, so an install of every package leaves it out.
    NoCheckCommand,
    /// Its check gave no answer, so an install of every package leaves it out.
    NoCheckAnswer,
}

/// How an operation ended: clean, a finding, or a failure.
///
/// A canceled operation has no outcome: it ends with
/// [`PackageEvent::Canceled`] rather than a result.
///
/// Converts to a label for an adapter: `clean`, `found` or `failed`.
// Declared from best to worst, which is what the derived order compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum Outcome {
    /// Did everything it was asked, and found nothing to report.
    Clean,
    /// Finished with something to report: something it was asked to look for,
    /// such as drift or an installed-by conflict, or a package it could not answer
    /// for.
    Found,
    /// Did not do everything it was asked: it failed, or refused part of the
    /// work.
    Failed,
}

/// Counts what a dry run of a deploy found it would do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DryRunCounts {
    /// Entries a real run would write.
    pub would_deploy: usize,
    /// Secret-bearing entries whose commands did not run, so whether a real run
    /// would write them is unknown.
    pub unverified: usize,
}

/// Typed success information for operations
#[derive(Debug, Clone)]
pub enum OperationSuccess {
    /// Package check operation completed
    PackageChecked {
        package_name: String,
        environment: String,
        verdict: CheckVerdict,
        steps_completed: StepCount,
    },
    /// Package installed-by operation completed
    PackageInstalledByChecked {
        package_name: String,
        environment: String,
        installed_by_result: InstalledByResult,
        steps_completed: StepCount,
    },
    /// Every package with an entry for this environment had its installers checked,
    /// and what the checks found.
    AllPackageInstalledByChecked {
        /// Packages checked, including those with no installed-by command.
        checked_count: usize,
        /// Packages installed from a source they do not expect.
        conflict_count: usize,
        /// Packages nothing provides.
        not_installed_count: usize,
        /// Packages whose installed-by check could not run.
        error_count: usize,
        /// Spec files left out because they could not be loaded or selfie will
        /// not read them.
        refused_count: usize,
        environment: String,
        steps_completed: StepCount,
    },
    /// Package installation operation completed
    PackageInstalled {
        package_name: String,
        environment: String,
        was_already_installed: bool,
        executable_path: Option<String>,
        /// Each package in the run, this one or a dependency, that installed and
        /// whose check then gave no answer. Recommends are never covered.
        gaps: Vec<Gap>,
        steps_completed: StepCount,
    },
    /// An install of every package not installed completed, or a dry run of one.
    ///
    /// Each list holds package names in the order the run reached them.
    AllPackagesInstalled {
        /// Whether nothing was installed, and the lists say what would be.
        dry_run: bool,
        /// What the checks said before anything installed.
        counts: ListCounts,
        /// The packages that were not installed and now are.
        installed: Vec<String>,
        /// Other packages whose install ran because one of those needs them,
        /// such as a dependency with no check command.
        dependencies: Vec<String>,
        /// Packages that failed, or that cannot be installed here.
        failed: Vec<String>,
        /// Packages nothing ran for, because one they need failed.
        not_tried: Vec<String>,
        /// Packages left alone because they have no check command to say
        /// whether they are installed.
        no_check: Vec<String>,
        /// Each package left out because selfie could not tell whether it is
        /// installed, and each that installed and whose check then gave no
        /// answer.
        gaps: Vec<Gap>,
        environment: String,
        steps_completed: StepCount,
    },
    /// Package validation operation completed
    PackageValidated {
        package_name: String,
        environment: String,
        /// How the validation scored: failed with errors, found warnings, or
        /// clean.
        outcome: Outcome,
        /// Errors found; nonzero exactly when `outcome` is `Failed`.
        error_count: usize,
        warning_count: Option<usize>,
        steps_completed: StepCount,
    },
    /// Spec info retrieval operation completed (definition only, no runtime check)
    SpecInfoRetrieved {
        package_name: String,
        environment: String,
        steps_completed: StepCount,
    },
    /// Package status check operation completed (install status only)
    PackageStatusChecked {
        package_name: String,
        environment: String,
        /// The package and each dependency selfie did not answer for.
        /// Recommends are never covered.
        gaps: Vec<Gap>,
        steps_completed: StepCount,
    },
    /// Package list generation operation completed
    PackageListGenerated {
        /// Which packages the listing was asked for.
        scope: ListScope,
        /// Counted over every package checked, shown or not.
        counts: ListCounts,
        invalid_count: usize,
        /// Specs the listing reported as refused. Each is also a gap, which makes
        /// the listing Found; none is counted by
        /// [`refused_count`](OperationSuccess::refused_count), which is for work
        /// an operation refused to do.
        refused_specs: usize,
        /// Every listed package selfie did not answer for: a check that gave no
        /// answer, a spec that does not parse, a refused spec, or an error in
        /// selfie.
        gaps: Vec<Gap>,
        environment: String,
        steps_completed: StepCount,
    },
    /// The dotfile listing completed.
    DotfilesListed {
        /// How many packages the table lists.
        package_count: usize,
        /// The specs the listing could not read, one per package: a refused spec,
        /// or a file that does not parse.
        gaps: Vec<Gap>,
    },
    /// Package creation operation completed
    PackageCreated {
        package_name: String,
        file_path: std::path::PathBuf,
        environment: String,
        steps_completed: StepCount,
    },
    /// Package update operation completed
    PackageUpdated {
        package_name: String,
        environment: String,
        steps_completed: StepCount,
    },
    /// Package removal operation completed
    PackageRemoved {
        package_name: String,
        file_path: std::path::PathBuf,
        environment: String,
        dependent_packages: Vec<String>,
        steps_completed: StepCount,
    },
    /// Spec list generation operation completed
    SpecListGenerated {
        valid_count: usize,
        invalid_count: usize,
        /// Specs the listing reported as refused. Reported, not failed: a listing
        /// that shows a refused spec has done what it was asked, so these are
        /// not counted by [`refused_count`](OperationSuccess::refused_count).
        refused_specs: usize,
        environment: String,
        steps_completed: StepCount,
    },
    /// Bulk spec validation operation completed
    SpecsValidated {
        validated_count: usize,
        /// Specs validated with errors.
        error_count: usize,
        /// What the run could not validate, in the order it was found: spec files
        /// that could not be read or parsed, names several spec files claim, and
        /// dotfiles directories that could not be read, so that their specs were
        /// not validated. Each is an error.
        unvalidated: Vec<CollectionRefusal>,
        /// Specs validated with warnings.
        warning_count: usize,
        /// Warnings about the run that belong neither to a validated spec nor to
        /// anything in `unvalidated`, such as a missing dotfiles directory or a
        /// dotfiles spec that could not be parsed under a name a package spec
        /// already claims.
        other_warning_count: usize,
        environment: String,
        steps_completed: StepCount,
    },
    /// A deploy after an install that left no package installed, so it had none to
    /// deploy the dotfiles of.
    NoPackageToDeploy {
        /// Whether the install was a dry run, which counts a package it would
        /// install as installed.
        dry_run: bool,
    },
    /// Dotfile deploy operation completed
    DotfilesDeployed {
        deployed_count: usize,
        /// Entries whose target already holds what would be written.
        ///
        /// Distinct from `refused_count`: an entry counted here needed no work,
        /// which is not the same as one selfie declined to touch.
        up_to_date_count: usize,
        /// What a dry run found it would do, or `None` for a run that writes.
        dry_run: Option<DryRunCounts>,
        conflict_count: usize,
        /// What selfie was asked to deploy and declined to, for a condition it
        /// found. A failed operation is counted in `failed_count` instead.
        ///
        /// Usually an entry, but **not always one**: a package refused whole for
        /// a top-level key that hides a real field contributes 1 here and no
        /// entries at all, because its `dotfiles` list was swallowed by the very
        /// key being refused. A dotfiles directory that exists and could not be
        /// listed also contributes 1 and no entries. So this counts *outcomes*, matching
        /// `steps_completed`, and does not equal a number of dotfile entries.
        ///
        /// Non-zero makes [`outcome`](OperationSuccess::outcome) Failed: the run
        /// did not do what was asked.
        refused_count: usize,
        /// Entries selfie tried to deploy where an operation it ran failed: the
        /// resolve, the backup, the write or the permission fix.
        ///
        /// Non-zero makes [`outcome`](OperationSuccess::outcome) Failed too.
        failed_count: usize,
        /// Recorded targets no entry deploys to any more whose files are still
        /// there. Reported, never removed, and not a refusal.
        orphan_count: usize,
        environment: String,
        steps_completed: StepCount,
    },
    /// Dotfile drift check operation completed
    DotfileDriftChecked {
        /// Entries never deployed, with nothing at their targets. Compared, so in
        /// `total_count`, and not in `drift_count`.
        new_count: usize,
        /// Entries selfie has no record of deploying whose targets already match.
        /// In `total_count` and not in `drift_count`: nothing differs, so they
        /// leave [`outcome`](OperationSuccess::outcome) Clean.
        matches_not_recorded_count: usize,
        drift_count: usize,
        /// How many entries drift compared against their source. Refused and
        /// unverified entries are counted apart and never here.
        total_count: usize,
        /// What drift refused to check, each for a reason deploy would refuse it
        /// too: a spec that could not be loaded; a name several spec files claim;
        /// a package refused whole; an entry that cannot deploy, whose target
        /// selfie will not write to or cannot read, or whose source escapes the
        /// package directory or cannot be read; or a dotfiles directory that exists
        /// and could not be listed.
        ///
        /// Its own field rather than part of `total_count`: `sync status`
        /// counts what is left of that total as up to date, so a refusal counted
        /// there would report an entry nobody checked as one that is in place. Deploy's total
        /// does include its refusals, because that one feeds a step count and
        /// records outcomes rather than entries.
        refused_count: usize,
        /// Secret-bearing entries drift reported without checking, since their
        /// content comes from running commands. Not a refusal, and not a sign the
        /// check is incomplete: such an entry is unverifiable by design.
        // Counting one as a refusal would fail every drift check on a machine that
        // has one (ADR-0003).
        unverified_count: usize,
        /// Recorded targets no entry deploys to any more whose files are still
        /// there. Not drift and not a refusal.
        orphan_count: usize,
        /// Recorded targets the orphan check could not judge, because something
        /// it warned about kept it from seeing every entry. Not a refusal.
        unjudged_count: usize,
        environment: String,
        steps_completed: StepCount,
    },
    /// Dotfile tracking operation completed
    DotfileTracked {
        /// Name of the spec (package or standalone dotfile)
        name: String,
        /// Where the file was copied to in the repo
        source_path: std::path::PathBuf,
        /// The original target path being tracked
        target_path: String,
        /// The entry's `mode`, which an entry already there keeps
        mode: Option<FileMode>,
        /// Whether the file was already tracked (no-op)
        was_already_tracked: bool,
        environment: String,
        steps_completed: StepCount,
    },
    /// Sync push completed — all commits created and pushed to remote
    SyncPushComplete {
        /// How many commits the upstream lacked before the push, or `None` when
        /// they could not be counted.
        commits_pushed: Option<usize>,
        steps_completed: StepCount,
    },
    /// Sync pull completed — new commits pulled from remote
    SyncPullComplete {
        commits_pulled: usize,
        packages_updated: Vec<String>,
        packages_added: Vec<String>,
        packages_removed: Vec<String>,
        steps_completed: StepCount,
    },
    /// Sync pull found no new changes
    SyncPullUpToDate { steps_completed: StepCount },
    /// Sync push found no changes to commit
    SyncNothingToPush { steps_completed: StepCount },
    /// Sync status reported the repository and what the drift check said.
    SyncStatusReported { drift_check: DriftCheck },
}

/// How much of what `sync status` asked the drift check answered. Drift it found
/// is an answer; [`DotfileDriftChecked`](OperationSuccess::DotfileDriftChecked)
/// scores that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriftCheck {
    /// It answered for everything it looked at.
    Complete,
    /// It refused this many specs, packages and entries.
    Refused(NonZeroUsize),
    /// It failed, or reported no result.
    Failed,
}

impl DriftCheck {
    /// The check that scored `outcome` and refused `refused_count`.
    pub(crate) fn new(outcome: Outcome, refused_count: usize) -> Self {
        match (NonZeroUsize::new(refused_count), outcome) {
            (Some(refused), _) => Self::Refused(refused),
            (None, Outcome::Failed) => Self::Failed,
            (None, Outcome::Clean | Outcome::Found) => Self::Complete,
        }
    }
}

/// Typed failure information for operations
///
/// [`kind`](Self::kind) is its label, the variant's name in snake_case.
#[derive(Debug, Clone, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum OperationFailure {
    /// Package-related issues (environment, loading, parsing)
    Package(crate::package::port::PackageError),
    /// Command execution issues
    CommandError(CommandFailure),
    /// Dependency resolution issues
    DependencyError(DependencyFailure),
    /// Package listing/directory issues
    PackageList(crate::package::port::PackageListError),
    /// A repository refused or failed to read, write or remove a spec, for a
    /// reason other than the package's own or the listing's.
    Repository(RepositoryFailure),
    /// The process holds privilege it must not write dotfiles with.
    ///
    /// Typed so a test can assert the refusal happened without matching on its
    /// wording, and so an adapter can render the two halves of
    /// [`SudoRefusal`](crate::privilege::SudoRefusal) in its own channels.
    Privilege(crate::privilege::SudoRefusal),
    /// A command was given a spec selfie will not read.
    ///
    /// Typed so a test can assert the refusal happened without matching on its
    /// wording, and so an adapter reporting structure rather than prose has the
    /// package and the reason as separate fields.
    UnreadableSpec {
        package_name: String,
        reason: Message,
    },
    /// A spec write that validation refused, so nothing was written.
    ///
    /// `issues` lists every issue the validation found, errors first, then
    /// warnings and notices, in the shape a validation result carries.
    // Typed so an adapter can render each issue in its own channel, and an MCP
    // client gets the fields rather than a sentence to parse.
    InvalidSpec {
        /// Whether the spec was being created or updated.
        action: SpecWrite,
        package_name: String,
        issues: Vec<ValidationIssueData>,
    },
    /// A spec write refused because selfie could not tell which spec directory
    /// the spec belongs in, so it could not compare the spec with the others.
    /// Nothing was written.
    UnplacedSpec(UnplacedWrite),
    /// A spec `spec create` refuses to write for its name or its path, before
    /// anything is looked up or written.
    Uncreatable {
        package_name: String,
        reason: Uncreatable,
    },
    /// A command named a package it could not find.
    // Typed so an adapter can tell a typo from a spec that failed to load
    // without parsing the sentence.
    NoSuchPackage {
        name: String,
        reason: NoSuchPackageReason,
        /// The specs whose `name:` field answers to the name, which the
        /// sentence points at when no file is named for it.
        declared_by: Vec<crate::package::port::NameDeclaration>,
    },
    /// An install command succeeded and the package's check command, run
    /// afterwards, still says it is not installed.
    NotInstalledAfterInstall {
        package_name: String,
        check_command: String,
        /// The check's exit code, `None` when it reported none.
        exit_code: Option<i32>,
        /// The package that needs this one, when it is a dependency of the
        /// package being installed.
        required_by: Option<String>,
        /// The install command's stdout and stderr, each bounded as
        /// [`CommandFailure::ExecutionFailed`]'s are, since its output is why
        /// the check may still say no.
        stdout: crate::commands::BoundedText,
        stderr: crate::commands::BoundedText,
    },
    /// A command that records what it writes stopped over the deploy state.
    DeployState(crate::dotfile_service::DeployStateFailure),
    /// A standalone dotfile could not be tracked into a dotfiles directory
    /// selfie could not read.
    UnusableDotfilesDirectory(TrackDirectoryRefusal),
    /// A deploy with `stop_on_error` on stopped over a refusal: after a
    /// refused or failed entry, or before deploying anything.
    Stopped(crate::dotfile_service::DeployStop),
    /// A track refused or failed: what was in the way of the copy or the spec,
    /// and what became of anything it had already written.
    Track(crate::parts::Message),
    /// A new spec was written, and another file of its directory claims its
    /// name. Nothing was removed.
    NameShared {
        /// The spec written, and every file claiming its name.
        shared: crate::package::port::SharedName,
        /// What a track left beside the spec, `None` for a create.
        track: Option<crate::dotfile_service::track::UnrecordedTrack>,
    },
    /// A sync command's git step failed.
    Git(crate::sync_service::port::GitFailure),
    /// A check gave no answer, for a reason that is not the command's own
    /// failure: it was canceled, could not start, or its result could not be
    /// read, or selfie failed running it.
    Check(CheckFailure),
    /// A spec update named an environment the spec does not have, or added
    /// one it already has. Nothing was written.
    SpecUpdate(SpecUpdateRefusal),
    /// A confirmed removal found packages depending on the spec that were not
    /// listed when the removal was shown. Nothing was removed.
    DependentsAppeared {
        package_name: String,
        /// The dependents the removal was not shown, by name.
        added: Vec<String>,
    },
    /// The install command a caller gave is blank, as opposed to one a spec
    /// already holds. Nothing was written.
    BlankInstallCommand,
    /// A push was given a blank commit message. Nothing was committed.
    BlankCommitMessage,
    /// A dotfile directory could not be listed, so a listing of every entry
    /// would be missing some.
    DotfilesUnlisted,
    /// The run was canceled before it finished.
    // The operation wrapper reports a canceled run as `PackageEvent::Canceled`
    // and drops the handler's result, so this fills that result and no adapter
    // is sent it.
    Canceled,
}

/// Why a spec update refuses the environment it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecUpdateRefusal {
    /// The update edits or removes an environment the spec does not have.
    EnvironmentNotFound {
        environment: String,
        package: String,
    },
    /// The update adds an environment the spec already has.
    EnvironmentExists {
        environment: String,
        package: String,
    },
    /// The update sets a field an environment holds, and names no environment.
    EnvironmentNotNamed,
}

crate::parts::display_from_parts!(SpecUpdateRefusal);

impl Composed for SpecUpdateRefusal {
    fn parts(&self) -> Parts<'_> {
        let (environment, package, verdict) = match self {
            Self::EnvironmentNotFound {
                environment,
                package,
            } => (environment, package, "' not found in package '"),
            Self::EnvironmentExists {
                environment,
                package,
            } => (environment, package, "' already exists in package '"),
            Self::EnvironmentNotNamed => {
                return Parts::new().text(
                    "Environment-scoped fields (install, check, installed_by, dependencies, \
                     recommends) require an environment target",
                );
            }
        };
        Parts::new()
            .text("Environment '")
            .name(environment)
            .text(verdict)
            .name(package)
            .text("'")
    }
}

/// Why `spec create` refuses a spec by its name or its path.
///
/// [`kind`](Self::kind) is its label, the variant's name in snake_case.
#[derive(Debug, Clone, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum Uncreatable {
    /// The package name breaks the spec-name rule.
    InvalidName,
    /// The spec's path is not directly in the package directory.
    OutsidePackageDirectory {
        path: std::path::PathBuf,
        directory: std::path::PathBuf,
    },
    /// The spec's file name is not one the loader reads as a spec.
    UnloadableFileName { path: std::path::PathBuf },
}

impl Uncreatable {
    /// The label for this refusal, such as `"invalid_name"`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        self.into()
    }

    /// The sentence refusing to create `package_name` for this reason.
    #[must_use]
    pub fn refusal(&self, package_name: &str) -> Message {
        self.refusal_parts(package_name).into()
    }

    fn refusal_parts<'a>(&'a self, package_name: &'a str) -> Parts<'a> {
        let refusing = Parts::new()
            .text("Refusing to create '")
            .name(package_name)
            .text("': ");
        match self {
            Self::InvalidName => refusing
                .text("it is not a valid spec name. Rename it: ")
                .text(crate::package::SPEC_NAME_RULE)
                .text("."),
            Self::OutsidePackageDirectory { path, directory } => refusing
                .path(path)
                .text(" is not directly in the package directory ")
                .path(directory)
                .text(", where every spec has to be."),
            Self::UnloadableFileName { path } => {
                refusing.text("selfie would not load ").path(path).text(
                    " as a spec. Its name before the .yml or .yaml extension has to follow the \
                     rule for a package name.",
                )
            }
        }
    }
}

/// A write to a spec that validation can refuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecWrite {
    Create,
    Update,
}

/// Why a named package could not be found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoSuchPackageReason {
    /// No spec file has the name.
    NotFound,
    /// No spec file that could be listed has the name, and a dotfiles directory
    /// could not be listed, so the package may be in it.
    MaybeInUnlistableDirectory,
    /// No spec file that could be listed has the name, and a dotfiles directory
    /// could not be classified at all, so nothing is known about what is at its
    /// path.
    ///
    /// Separate from [`MaybeInUnlistableDirectory`](Self::MaybeInUnlistableDirectory)
    /// because that one asserts a directory is there holding entries selfie cannot
    /// see. A symlink loop establishes no such thing, and saying so sends the user
    /// to look inside a directory that may not exist.
    MaybeInUncheckableDirectory,
    /// A spec file has the name and could not be loaded.
    NotLoaded,
    /// More than one spec file in one directory claims the name, so none is
    /// used.
    Ambiguous {
        /// The files claiming it, sorted.
        conflicting_paths: Vec<std::path::PathBuf>,
    },
}

/// Command execution failure details
#[derive(Debug, Clone, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum CommandFailure {
    /// A command ran and exited non-zero.
    ///
    /// Carries both of the command's pipes, each bounded, so the failure stays
    /// diagnosable. This variant is cloned into [`PackageEvent::Completed`], which
    /// every adapter receives, so whatever the command printed within the bound,
    /// a credential included, reaches every one of them. The last bytes of each
    /// pipe are always kept.
    ///
    /// Build it with [`OperationFailure::command_failed`], which takes only a
    /// [`StreamedOutput`](crate::commands::StreamedOutput): the output of a
    /// command selfie streamed to its caller as it ran. The
    /// [`BoundedText`](crate::commands::BoundedText) fields have a private field,
    /// so nothing can put unbounded text in them.
    ExecutionFailed {
        command: String,
        exit_code: Option<i32>,
        stdout: crate::commands::BoundedText,
        stderr: crate::commands::BoundedText,
    },
    /// A command ran past its timeout and was stopped.
    TimedOut(TimedOut),
    /// An install command ran past its timeout and was stopped, with what it
    /// had printed by then.
    ///
    /// Its label is `timed_out`, as [`TimedOut`](Self::TimedOut)'s is. Each pipe
    /// keeps the first and last 1000 bytes of its decoded text, and like
    /// [`ExecutionFailed`](Self::ExecutionFailed) this reaches every adapter,
    /// so whatever the command printed within the bound, a credential included,
    /// reaches every one of them.
    // Built by `OperationFailure::install_timed_out`, which takes only a
    // `StreamedTail`, so only the streaming install step can supply the pipes.
    #[strum(serialize = "timed_out")]
    InstallTimedOut {
        timed_out: TimedOut,
        stdout: crate::commands::BoundedText,
        stderr: crate::commands::BoundedText,
    },
    /// A command could not enter the directory it was to run in.
    WorkingDirectoryUnusable(crate::commands::runner::UnusableDirectory),
}

/// Dependency resolution failure details
#[derive(Debug, Clone)]
pub enum DependencyFailure {
    /// A circular dependency was detected in the dependency graph
    CircularDependency {
        package_name: String,
        cycle: Vec<String>,
    },
    /// A required dependency was not found in the repository
    MissingDependency {
        package_name: String,
        dependency_name: String,
    },
    /// A package in the graph carries a spec selfie refuses to read
    ///
    /// Resolution stops rather than skipping the package, so nothing installs
    /// from a graph selfie knows to be incomplete.
    // `environments:` is the mapping a shadowing key hides, and that mapping is
    // where dependencies are declared -- so continuing would build a graph short
    // by an unknown number of edges and say nothing about it.
    UnreadableSpec {
        package_name: String,
        /// The package that pulled this one into the graph, when one did.
        ///
        /// `None` when the user named this package themselves.
        required_by: Option<String>,
        reason: Message,
    },
}

crate::parts::display_from_parts!(OperationFailure);

impl Composed for OperationFailure {
    fn parts(&self) -> Parts<'_> {
        match self {
            OperationFailure::Package(error) => error.parts(),
            // The sentence alone, as a failure that is not a command's own reads:
            // the directory, not the command, is what failed.
            OperationFailure::CommandError(
                unusable @ CommandFailure::WorkingDirectoryUnusable(_),
            ) => unusable.parts(),
            OperationFailure::CommandError(failure) => {
                Parts::new().text("Command error: ").append(failure.parts())
            }
            OperationFailure::DependencyError(failure) => failure.parts(),
            OperationFailure::PackageList(error) => error.parts(),
            OperationFailure::Repository(error) => error.parts(),
            // Both halves, because this is the one-string rendering an adapter
            // falls back to when it has nowhere separate to put a suggestion.
            OperationFailure::Privilege(refusal) => Parts::new()
                .text(refusal.message())
                .text(". ")
                .text(refusal.suggestion()),
            OperationFailure::UnreadableSpec {
                package_name,
                reason,
            } => Parts::new()
                .text("Cannot use package `")
                .name(package_name)
                .text("`: ")
                .append(reason.parts()),
            OperationFailure::InvalidSpec {
                action,
                package_name,
                issues,
            } => invalid_spec_parts(*action, package_name, issues),
            OperationFailure::UnplacedSpec(write) => write.parts(),
            OperationFailure::Uncreatable {
                package_name,
                reason,
            } => reason.refusal_parts(package_name),
            OperationFailure::NoSuchPackage {
                name,
                reason,
                declared_by,
            } => no_such_package_parts(name, reason, declared_by),
            OperationFailure::NotInstalledAfterInstall {
                package_name,
                check_command,
                exit_code,
                required_by,
                ..
            } => {
                let by = crate::package::port::required_by_parts(required_by.as_deref());
                // The clause is a parenthetical, so it closes with a comma.
                let close = if required_by.is_some() { "," } else { "" };
                Parts::new()
                    .text("The install command for '")
                    .name(package_name)
                    .text("'")
                    .append(by)
                    .text(close)
                    .text(" succeeded, but its check command `")
                    .spec_command(check_command)
                    .text("` still says it is not installed")
                    .append(exit_note(*exit_code))
            }
            OperationFailure::DeployState(failure) => failure.parts(),
            OperationFailure::UnusableDotfilesDirectory(refusal) => refusal.parts(),
            OperationFailure::Stopped(stop) => stop.parts(),
            OperationFailure::Track(message) => message.parts(),
            OperationFailure::NameShared { shared, track } => match track {
                None => shared.parts(),
                Some(track) => shared.parts().text(" ").append(track.parts()),
            },
            OperationFailure::Git(failure) => failure.parts(),
            OperationFailure::Check(failure) => failure.parts(),
            OperationFailure::SpecUpdate(refusal) => refusal.parts(),
            OperationFailure::DependentsAppeared {
                package_name,
                added,
            } => Parts::new()
                .text("'")
                .name(package_name)
                .text(
                    "' was not removed: these depend on it and were not listed when the \
                     removal was confirmed: ",
                )
                .append(Parts::joined(added, ", ", |name| {
                    Parts::new().text("'").name(name).text("'")
                }))
                .text(". Run the command again to see them"),
            OperationFailure::BlankInstallCommand => Parts::new().text(
                "The install command given is blank: it is empty, or only whitespace, \
                 invisible characters or a comment. Give a command that installs the package",
            ),
            OperationFailure::BlankCommitMessage => {
                Parts::new().text(crate::sync_service::port::BLANK_COMMIT_MESSAGE)
            }
            OperationFailure::DotfilesUnlisted => Parts::new().text(
                "Could not list every dotfile directory, so this listing would be missing \
                 entries",
            ),
            OperationFailure::Canceled => Parts::new().text("Operation canceled"),
        }
    }
}

// The sentence refusing a spec write that validation refused, counting the
// errors among `issues`.
fn invalid_spec_parts<'a>(
    action: SpecWrite,
    package_name: &'a str,
    issues: &[ValidationIssueData],
) -> Parts<'a> {
    let errors = issues
        .iter()
        .filter(|issue| issue.level == crate::validation::ValidationLevel::Error)
        .count();
    // A create validates the whole spec, as `spec validate` does. An update
    // writes the whole spec, so required fields, URLs and environment contents
    // are checked across all of it, and an error can sit in a field the update
    // never touched. Only command syntax is narrowed, to the environments the
    // update changed, so the count can be lower than `spec validate`'s.
    let (verb, verdict) = match action {
        SpecWrite::Create => ("create", "': it would not pass spec validate ("),
        SpecWrite::Update => ("update", "': the updated spec would not pass validation ("),
    };
    Parts::new()
        .text("Refusing to ")
        .text(verb)
        .text(" '")
        .name(package_name)
        .text(verdict)
        .word(errors)
        .text(" ")
        .text(crate::pluralize(errors, "error", "errors"))
        .text("), so nothing was written")
}

impl CommandFailure {
    /// The label for this failure, such as `"execution_failed"`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        self.into()
    }

    /// The bounded stdout and stderr of an install command that exited non-zero,
    /// or that was stopped by its timeout once selfie had collected its output,
    /// and `None` for any other failure, which carries none of a command's
    /// output. A timeout whose output could not be collected is a plain
    /// [`TimedOut`](Self::TimedOut) and gives `None`.
    #[must_use]
    pub fn install_pipes(
        &self,
    ) -> Option<(&crate::commands::BoundedText, &crate::commands::BoundedText)> {
        match self {
            CommandFailure::ExecutionFailed { stdout, stderr, .. }
            | CommandFailure::InstallTimedOut { stdout, stderr, .. } => Some((stdout, stderr)),
            CommandFailure::TimedOut(_) | CommandFailure::WorkingDirectoryUnusable(_) => None,
        }
    }

    /// The command as this failure's sentence shows it, bounded.
    #[must_use]
    pub fn command_bounded(&self) -> crate::parts::SpecCommandText {
        match self {
            CommandFailure::ExecutionFailed { command, .. } => {
                crate::parts::SpecCommandText::of(command)
            }
            CommandFailure::TimedOut(timed_out)
            | CommandFailure::InstallTimedOut { timed_out, .. } => timed_out.command_bounded(),
            CommandFailure::WorkingDirectoryUnusable(unusable) => unusable.command_bounded(),
        }
    }
}

crate::parts::display_from_parts!(CommandFailure);

impl Composed for CommandFailure {
    // Every sentence here names the spec's own `command:` string, which is
    // unbounded; its part bounds it.
    fn parts(&self) -> Parts<'_> {
        match self {
            CommandFailure::ExecutionFailed {
                command, exit_code, ..
            } => {
                let parts = Parts::new()
                    .text("Command `")
                    .spec_command(command)
                    .text("` failed");
                match exit_code {
                    Some(code) => parts.text(" with exit code ").word(code),
                    None => parts,
                }
            }
            CommandFailure::TimedOut(timed_out)
            | CommandFailure::InstallTimedOut { timed_out, .. } => timed_out.parts(),
            CommandFailure::WorkingDirectoryUnusable(unusable) => unusable.parts(),
        }
    }
}

crate::parts::display_from_parts!(DependencyFailure);

// Every dependency failure starts with the words "Dependency error: ". The frame
// is the failure's own, so it is written once whatever carries it.
impl Composed for DependencyFailure {
    fn parts(&self) -> Parts<'_> {
        let parts = Parts::new().text("Dependency error: ");
        match self {
            DependencyFailure::CircularDependency {
                package_name,
                cycle,
            } => parts
                .text("Circular dependency detected for package `")
                .name(package_name)
                .text("`: ")
                .append(Parts::joined(cycle, " -> ", |name| Parts::new().name(name))),
            DependencyFailure::MissingDependency {
                package_name,
                dependency_name,
            } => parts
                .text("Package `")
                .name(package_name)
                .text("` depends on `")
                .name(dependency_name)
                .text("`, which was not found"),
            DependencyFailure::UnreadableSpec {
                package_name,
                required_by: Some(parent),
                reason,
            } => parts
                .text("Package `")
                .name(parent)
                .text("` depends on `")
                .name(package_name)
                .text(
                    "`, which carries a spec selfie will not read, so its dependencies are \
                     unknown: ",
                )
                .append(reason.parts()),
            DependencyFailure::UnreadableSpec {
                package_name,
                required_by: None,
                reason,
            } => parts
                .text("Package `")
                .name(package_name)
                .text("` carries a spec selfie will not read, so its dependencies are unknown: ")
                .append(reason.parts()),
        }
    }
}

// The sentence saying `name` names no package selfie can use, for `reason`,
// with the hint naming each of `declared_by`. `Display` and `message` both
// write it, so the two cannot word it differently.
fn no_such_package_parts<'a>(
    name: &'a str,
    reason: &'a NoSuchPackageReason,
    declared_by: &'a [crate::package::port::NameDeclaration],
) -> Parts<'a> {
    let hint = || crate::package::port::name_field_hint_parts(declared_by);
    let not_found = || {
        Parts::new()
            .text("No package named '")
            .name(name)
            .text("' was found")
    };
    match reason {
        NoSuchPackageReason::NotFound => not_found().append(hint()),
        NoSuchPackageReason::MaybeInUnlistableDirectory => not_found()
            .append(hint())
            .text(". A dotfiles directory could not be listed, so it may be there."),
        NoSuchPackageReason::MaybeInUncheckableDirectory => not_found().append(hint()).text(
            ". A dotfiles directory could not be checked, so whether it is there is unknown.",
        ),
        NoSuchPackageReason::NotLoaded => Parts::new()
            .text("Package '")
            .name(name)
            .text("' could not be loaded"),
        NoSuchPackageReason::Ambiguous { conflicting_paths } => {
            crate::package::port::ambiguous_files_parts(name, conflicting_paths)
        }
    }
}

/// The clauses naming a run's gaps: "; could not answer for: a (timed out)"
/// for the unanswered, and "; selfie failed for: b (…)" for the errors, each
/// package a name and each reason in brief. Empty when there are none.
fn gap_clauses(gaps: &[Gap]) -> Parts<'_> {
    let mut parts = Parts::new();
    for (coverage, lead) in [
        (Coverage::Unanswered, "could not answer for"),
        (Coverage::Error, "selfie failed for"),
    ] {
        let mut named = Gap::with_coverage(gaps, coverage).peekable();
        if named.peek().is_some() {
            parts =
                parts
                    .text("; ")
                    .text(lead)
                    .text(": ")
                    .append(Parts::joined(named, ", ", |gap| {
                        Parts::new()
                            .name(gap.package_name())
                            .text(" (")
                            .text(gap.reason().brief())
                            .text(")")
                    }));
        }
    }
    parts
}

/// What a validation of every spec found for one spec, or for one file or
/// directory it could not validate, in the words its summary counts by.
///
/// [`Display`](fmt::Display) gives that word: "valid", "warnings", "errors",
/// "unparsable", "ambiguous" or "unlistable".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecStatus {
    /// Validated with nothing worse than a notice.
    Valid,
    /// Validated with warnings and no errors.
    Warnings,
    /// Validated with errors.
    Errors,
    /// A spec file that could not be loaded.
    Unparsable,
    /// A name several spec files claim.
    Ambiguous,
    /// A dotfiles directory that could not be read, whether it could not be
    /// listed or not even checked.
    Unlistable,
}

impl fmt::Display for SpecStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Valid => "valid",
            Self::Warnings => "warnings",
            Self::Errors => "errors",
            Self::Unparsable => "unparsable",
            Self::Ambiguous => "ambiguous",
            Self::Unlistable => "unlistable",
        })
    }
}

/// What a validation of every spec could not validate, counted as its summary
/// counts it.
struct UnvalidatedCounts {
    /// Spec files that could not be loaded.
    unparsable: usize,
    /// Names several files claim, and dotfiles directories that could not be
    /// read.
    uncollected: usize,
}

impl UnvalidatedCounts {
    fn of(unvalidated: &[CollectionRefusal]) -> Self {
        let mut counts = Self {
            unparsable: 0,
            uncollected: 0,
        };
        for refusal in unvalidated {
            // No catch-all, so a new status has to say here which count it joins.
            match refusal.status() {
                SpecStatus::Unparsable => counts.unparsable += 1,
                SpecStatus::Ambiguous | SpecStatus::Unlistable => counts.uncollected += 1,
                // A refusal is never a validated spec's status.
                SpecStatus::Valid | SpecStatus::Warnings | SpecStatus::Errors => {}
            }
        }
        counts
    }

    /// Whether a run with `error_count` specs with errors, and these, failed.
    fn fail_with(&self, error_count: usize) -> bool {
        error_count + self.unparsable + self.uncollected > 0
    }
}

impl From<Outcome> for SpecStatus {
    /// The status of a spec whose validation came out as `outcome`.
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Clean => Self::Valid,
            Outcome::Found => Self::Warnings,
            Outcome::Failed => Self::Errors,
        }
    }
}

/// A listing's counts as "3 valid package(s) and 1 refused package(s)", naming
/// the invalid and refused counts only when either is not zero.
fn listing_counts(
    valid: usize,
    invalid: usize,
    refused: usize,
    noun: &'static str,
) -> Parts<'static> {
    let mut counts = vec![(valid, " valid ")];
    counts.extend(
        [(invalid, " invalid "), (refused, " refused ")]
            .iter()
            .filter(|(count, _)| *count > 0),
    );
    let last = counts.len() - 1;
    counts
        .into_iter()
        .enumerate()
        .fold(Parts::new(), |parts, (index, (count, kind))| {
            let separator = match index {
                0 => "",
                index if index == last => " and ",
                _ => ", ",
            };
            parts
                .text(separator)
                .word(count)
                .text(kind)
                .text(noun)
                .text("(s)")
        })
}

// "8 of 133 packages are not installed".
fn not_installed_counts(counts: ListCounts) -> Parts<'static> {
    Parts::new()
        .word(counts.not_installed)
        .text(" of ")
        .word(counts.listed)
        .text(" ")
        .text(crate::pluralize(counts.listed, "package", "packages"))
        .text(" ")
        .text(crate::pluralize(counts.not_installed, "is", "are"))
        .text(" not installed")
}

// " (2 have no check command)", for packages the listing leaves out although
// they may not be installed.
fn no_check_clause(count: usize) -> Parts<'static> {
    if count == 0 {
        return Parts::new();
    }
    Parts::new()
        .text(" (")
        .word(count)
        .text(" ")
        .text(crate::pluralize(count, "has", "have"))
        .text(" no check command)")
}

// "; failed: a, b", for packages a summary names only when there are some.
fn names_clause<'a>(lead: &'static str, names: &'a [String]) -> Parts<'a> {
    if names.is_empty() {
        return Parts::new();
    }
    Parts::new()
        .text("; ")
        .text(lead)
        .text(": ")
        .append(Parts::joined(names, ", ", |name| Parts::new().name(name)))
}

// ", 3 orphaned", for a count a summary names only when there is one.
fn clause_unless_zero(count: usize, what: &'static str) -> Parts<'static> {
    if count == 0 {
        return Parts::new();
    }
    Parts::new().text(", ").word(count).text(what)
}

crate::parts::display_from_parts!(OperationSuccess);

impl Composed for OperationSuccess {
    // Each message names the environment when the answer depends on it, and
    // never a step count: the count is `steps_completed`, a field for whoever
    // wants it.
    fn parts(&self) -> Parts<'_> {
        match self {
            OperationSuccess::PackageChecked {
                package_name,
                environment,
                verdict,
                ..
            } => package_named(package_name)
                .text(" check completed ")
                .append(verdict.parts())
                .append(in_environment(environment)),
            OperationSuccess::AllPackageInstalledByChecked {
                checked_count,
                conflict_count,
                not_installed_count,
                error_count,
                refused_count,
                environment,
                ..
            } => Parts::new()
                .text("Installed-by check completed for ")
                .word(checked_count)
                .text(" package(s)")
                .append(in_environment(environment))
                .text(": ")
                .word(conflict_count)
                .text(" with conflicts, ")
                .word(not_installed_count)
                .text(" not installed, ")
                .word(error_count)
                .text(" could not be checked, ")
                .word(refused_count)
                .text(" spec(s) left out"),
            OperationSuccess::PackageInstalledByChecked {
                package_name,
                environment,
                installed_by_result,
                ..
            } => package_named(package_name)
                .append(match installed_by_result {
                    InstalledByResult::NotInstalled => Parts::new()
                        .text(" installed-by check completed and found it not installed"),
                    InstalledByResult::NoInstalledByCommand => {
                        Parts::new().text(" has no installed-by command defined")
                    }
                    InstalledByResult::Clean { .. }
                    | InstalledByResult::Conflicts { .. }
                    | InstalledByResult::Error(_)
                    | InstalledByResult::CouldNotRun(_)
                    | InstalledByResult::Unconfigured(_) => Parts::new()
                        .text(" installed-by check completed ")
                        .text(installed_by_result.label()),
                })
                .append(in_environment(environment)),
            OperationSuccess::PackageInstalled {
                package_name,
                environment,
                was_already_installed,
                executable_path,
                gaps,
                ..
            } => {
                // The path follows the environment, so the environment clause
                // does not read as part of it. A run with gaps never says
                // "successfully".
                let (status, at) = match (*was_already_installed, gaps.is_empty()) {
                    (true, _) => ("was already installed", executable_path.as_deref()),
                    (false, true) => ("installation completed successfully", None),
                    (false, false) => ("installed", None),
                };
                let at = at.map_or_else(Parts::new, |path| {
                    Parts::new().text(", at ").path(std::path::Path::new(path))
                });
                package_named(package_name)
                    .text(" ")
                    .text(status)
                    .append(in_environment(environment))
                    .append(at)
                    .append(gap_clauses(gaps))
            }
            OperationSuccess::AllPackagesInstalled {
                dry_run,
                counts,
                installed,
                dependencies,
                failed,
                not_tried,
                no_check,
                gaps,
                environment,
                ..
            } => {
                let packages = |count| crate::pluralize(count, "package", "packages");
                let lead = if counts.not_installed == 0 {
                    Parts::new()
                        .text("Nothing to install among ")
                        .word(counts.listed)
                        .text(" ")
                        .text(packages(counts.listed))
                } else {
                    let of = if installed.len() == counts.not_installed {
                        Parts::new()
                    } else {
                        Parts::new().text(" of ").word(counts.not_installed)
                    };
                    Parts::new()
                        .text(if *dry_run {
                            "Would install "
                        } else {
                            "Installed "
                        })
                        .word(installed.len())
                        .append(of)
                        .text(" ")
                        .text(packages(counts.not_installed))
                };
                lead.append(in_environment(environment))
                    .append(names_clause("needed by them", dependencies))
                    .append(names_clause(
                        if *dry_run { "cannot install" } else { "failed" },
                        failed,
                    ))
                    .append(names_clause("not tried", not_tried))
                    .append(names_clause("left out with no check command", no_check))
                    .append(gap_clauses(gaps))
            }
            OperationSuccess::PackageValidated {
                package_name,
                environment,
                outcome,
                error_count,
                warning_count,
                ..
            } => {
                let status = match outcome {
                    Outcome::Failed => Parts::new()
                        .text("validation failed with ")
                        .word(error_count)
                        .text(" error(s) and ")
                        .word(warning_count.unwrap_or(0))
                        .text(" warning(s)"),
                    Outcome::Found => Parts::new()
                        .text("validation completed with ")
                        .word(warning_count.unwrap_or(0))
                        .text(" warning(s)"),
                    Outcome::Clean => Parts::new().text("validation completed successfully"),
                };
                package_named(package_name)
                    .text(" ")
                    .append(status)
                    .append(in_environment(environment))
            }
            OperationSuccess::SpecInfoRetrieved { package_name, .. } => {
                package_named(package_name).text(" spec info retrieved successfully")
            }
            OperationSuccess::PackageStatusChecked {
                package_name,
                environment,
                gaps,
                ..
            } => {
                let status = if gaps.is_empty() {
                    " status checked successfully"
                } else {
                    " status checked"
                };
                package_named(package_name)
                    .text(status)
                    .append(in_environment(environment))
                    .append(gap_clauses(gaps))
            }
            OperationSuccess::PackageListGenerated {
                scope: ListScope::NotInstalled,
                counts,
                gaps,
                environment,
                ..
            } => not_installed_counts(*counts)
                .append(in_environment(environment))
                .append(no_check_clause(counts.no_check))
                .append(gap_clauses(gaps)),
            OperationSuccess::PackageListGenerated {
                scope: ListScope::Conflicts,
                counts,
                gaps,
                environment,
                ..
            } => Parts::new()
                .word(counts.conflicts)
                .text(" of ")
                .word(counts.listed)
                .text(" ")
                .text(crate::pluralize(counts.listed, "package", "packages"))
                .text(" ")
                .text(crate::pluralize(counts.conflicts, "has", "have"))
                .text(" conflicting installers")
                .append(in_environment(environment))
                .append(gap_clauses(gaps)),
            OperationSuccess::PackageListGenerated {
                scope: ListScope::CurrentEnvironment | ListScope::AllEnvironments,
                counts,
                invalid_count,
                refused_specs,
                gaps,
                environment,
                ..
            } => {
                let status =
                    listing_counts(counts.listed, *invalid_count, *refused_specs, "package");
                Parts::new()
                    .text("Package listing completed with ")
                    .append(status)
                    .append(in_environment(environment))
                    .append(gap_clauses(gaps))
            }
            OperationSuccess::PackageCreated {
                package_name,
                file_path,
                ..
            } => package_named(package_name)
                .text(" created at ")
                .path(file_path),
            OperationSuccess::PackageUpdated { package_name, .. } => {
                package_named(package_name).text(" updated successfully")
            }
            OperationSuccess::PackageRemoved {
                package_name,
                file_path,
                dependent_packages,
                ..
            } => {
                let dependents = if dependent_packages.is_empty() {
                    Parts::new()
                } else {
                    Parts::new()
                        .text(" (had ")
                        .word(dependent_packages.len())
                        .text(" dependent package(s))")
                };
                package_named(package_name)
                    .text(" removed from ")
                    .path(file_path)
                    .append(dependents)
            }
            OperationSuccess::SpecListGenerated {
                valid_count,
                invalid_count,
                refused_specs,
                environment,
                ..
            } => {
                let status = listing_counts(*valid_count, *invalid_count, *refused_specs, "spec");
                Parts::new()
                    .text("Spec listing completed with ")
                    .append(status)
                    .append(in_environment(environment))
            }
            OperationSuccess::SpecsValidated {
                validated_count,
                error_count,
                unvalidated,
                warning_count,
                other_warning_count,
                environment,
                ..
            } => {
                // Worded by each status's own word, which is the word a result
                // row with that status shows, so a count and its rows cannot
                // drift apart.
                use SpecStatus::{Ambiguous, Errors, Unlistable, Unparsable, Warnings};
                let counts = UnvalidatedCounts::of(unvalidated);
                let (unparsable_count, uncollected_count) = (counts.unparsable, counts.uncollected);
                let validated = Parts::new()
                    .word(validated_count)
                    .text(" package(s) validated");
                let mut status = if counts.fail_with(*error_count) {
                    validated
                        .text(", ")
                        .word(error_count)
                        .text(" with ")
                        .word(Errors)
                        .text(", ")
                        .word(warning_count)
                        .text(" with ")
                        .word(Warnings)
                        .text(", ")
                        .word(unparsable_count)
                        .text(" ")
                        .word(Unparsable)
                        .text(", ")
                        .word(uncollected_count)
                        .text(" ")
                        .word(Ambiguous)
                        .text(" or ")
                        .word(Unlistable)
                } else if *warning_count > 0 {
                    validated
                        .text(", ")
                        .word(warning_count)
                        .text(" with ")
                        .word(Warnings)
                } else {
                    validated.text(" successfully")
                };
                if *other_warning_count > 0 {
                    status = status
                        .text(", ")
                        .word(other_warning_count)
                        .text(" other warning(s)");
                }
                Parts::new()
                    .text("Spec validation completed")
                    .append(in_environment(environment))
                    .text(": ")
                    .append(status)
            }
            OperationSuccess::DotfilesDeployed {
                deployed_count,
                up_to_date_count,
                dry_run,
                conflict_count,
                refused_count,
                failed_count,
                orphan_count,
                environment,
                ..
            } => {
                let (lead, written, unverified) = match dry_run {
                    None => (
                        "Dotfiles deployed",
                        Parts::new().word(deployed_count).text(" deployed"),
                        0,
                    ),
                    Some(DryRunCounts {
                        would_deploy,
                        unverified,
                    }) => (
                        "Dotfiles dry run",
                        Parts::new().word(would_deploy).text(" would deploy"),
                        *unverified,
                    ),
                };
                Parts::new()
                    .text(lead)
                    .append(in_environment(environment))
                    .text(": ")
                    .append(written)
                    .text(", ")
                    .word(up_to_date_count)
                    .text(" up to date, ")
                    .word(conflict_count)
                    .text(" conflict(s), ")
                    .word(refused_count)
                    .text(" refused")
                    .append(clause_unless_zero(*failed_count, " failed"))
                    .append(clause_unless_zero(unverified, " not verifiable"))
                    .append(clause_unless_zero(*orphan_count, " orphaned"))
            }
            OperationSuccess::DotfileDriftChecked {
                new_count,
                matches_not_recorded_count,
                drift_count,
                total_count,
                refused_count,
                unverified_count,
                orphan_count,
                unjudged_count,
                environment,
                ..
            } => Parts::new()
                .text("Dotfile drift check")
                .append(in_environment(environment))
                .text(": ")
                .word(new_count)
                .text(" new, ")
                .word(drift_count)
                .text(" drifted out of ")
                .word(total_count)
                .append(clause_unless_zero(
                    *matches_not_recorded_count,
                    " matching but not recorded",
                ))
                .text(", ")
                .word(refused_count)
                .text(" refused, ")
                .word(unverified_count)
                .text(" not verifiable")
                .append(clause_unless_zero(*orphan_count, " orphaned"))
                .append(clause_unless_zero(
                    *unjudged_count,
                    " not checked for orphans",
                )),
            OperationSuccess::DotfileTracked {
                name,
                target_path,
                was_already_tracked,
                mode,
                ..
            } => {
                let lead = if *was_already_tracked {
                    "Already tracking '"
                } else {
                    "Now tracking '"
                };
                Parts::new()
                    .text(lead)
                    .path(std::path::Path::new(target_path))
                    .text("' in spec '")
                    .name(name)
                    .text("'")
                    .append(match mode {
                        Some(mode) => Parts::new().text(" with mode ").word(mode),
                        None => Parts::new(),
                    })
            }
            OperationSuccess::SyncPushComplete { commits_pushed, .. } => {
                let Some(count) = commits_pushed else {
                    return Parts::new()
                        .text("Pushed to remote; the commits it lacked could not be counted");
                };
                let label = crate::pluralize(*count, "commit", "commits");
                Parts::new()
                    .text("Pushed ")
                    .word(count)
                    .text(" ")
                    .text(label)
                    .text(" to remote")
            }
            OperationSuccess::SyncPullComplete {
                commits_pulled,
                packages_updated,
                packages_added,
                packages_removed,
                ..
            } => {
                let label = crate::pluralize(*commits_pulled, "commit", "commits");
                let pulled = Parts::new()
                    .text("Pulled ")
                    .word(commits_pulled)
                    .text(" ")
                    .text(label)
                    .text(" from remote");
                let clauses: Vec<_> = [
                    ("updated", packages_updated),
                    ("added", packages_added),
                    ("removed", packages_removed),
                ]
                .into_iter()
                .filter(|(_, names)| !names.is_empty())
                .collect();
                if clauses.is_empty() {
                    return pulled;
                }
                let clauses = Parts::joined(clauses, "; ", |(lead, names)| {
                    Parts::new()
                        .text(lead)
                        .text(": ")
                        .append(Parts::joined(names, ", ", |name| Parts::new().name(name)))
                });
                pulled.text(" (").append(clauses).text(")")
            }
            OperationSuccess::SyncPullUpToDate { .. } => {
                Parts::new().text("Already up to date with remote")
            }
            OperationSuccess::NoPackageToDeploy { dry_run: false } => Parts::new().text(
                "No dotfiles deployed: the install neither installed a package nor found one installed",
            ),
            OperationSuccess::NoPackageToDeploy { dry_run: true } => Parts::new().text(
                "No dotfiles to deploy: the install would not install a package and found none installed",
            ),
            OperationSuccess::SyncNothingToPush { .. } => {
                Parts::new().text("Nothing to push — working tree is clean")
            }
            OperationSuccess::SyncStatusReported { drift_check } => match drift_check {
                DriftCheck::Complete => Parts::new().text("Sync status complete"),
                DriftCheck::Refused(refused) => Parts::new()
                    .text("Sync status complete, but ")
                    .word(refused)
                    .text(" refusal(s) left dotfiles unchecked"),
                DriftCheck::Failed => {
                    Parts::new().text("Sync status complete, but the drift check failed")
                }
            },
            OperationSuccess::DotfilesListed {
                package_count,
                gaps,
            } => Parts::new()
                .text("Listed dotfiles across ")
                .word(package_count)
                .text(" package(s)")
                .append(gap_clauses(gaps)),
        }
    }
}

// "Package 'name'", the way a summary about one package opens.
fn package_named(name: &str) -> Parts<'_> {
    Parts::new().text("Package '").name(name).text("'")
}

// " in environment 'name'", the clause naming the environment an answer
// depends on.
fn in_environment(environment: &str) -> Parts<'_> {
    Parts::new()
        .text(" in environment '")
        .name(environment)
        .text("'")
}

// Conversions from existing error types to typed failures
impl From<crate::package::port::PackageError> for OperationFailure {
    fn from(err: crate::package::port::PackageError) -> Self {
        OperationFailure::Package(err)
    }
}

impl From<crate::commands::runner::CommandError> for OperationFailure {
    fn from(err: crate::commands::runner::CommandError) -> Self {
        match err {
            crate::commands::runner::CommandError::Timeout {
                command,
                timeout,
                limit,
                ..
            } => OperationFailure::CommandError(CommandFailure::TimedOut(TimedOut::new(
                command, timeout, limit,
            ))),
            crate::commands::runner::CommandError::WorkingDirectoryUnusable(unusable) => {
                OperationFailure::CommandError(CommandFailure::WorkingDirectoryUnusable(unusable))
            }
            // The rest render as the check failure they classify as, whose
            // `Display` bounds the sentence.
            other => OperationFailure::from(&CheckFailure::from(&other)),
        }
    }
}

impl OperationSuccess {
    /// Creates a package check success result
    #[must_use]
    pub fn package_checked(
        package_name: String,
        environment: String,
        verdict: CheckVerdict,
        steps_completed: StepCount,
    ) -> Self {
        OperationSuccess::PackageChecked {
            package_name,
            environment,
            verdict,
            steps_completed,
        }
    }

    /// Creates a package installed-by success result
    #[must_use]
    pub fn package_installed_by_checked(
        package_name: String,
        environment: String,
        installed_by_result: InstalledByResult,
        steps_completed: StepCount,
    ) -> Self {
        OperationSuccess::PackageInstalledByChecked {
            package_name,
            environment,
            installed_by_result,
            steps_completed,
        }
    }

    /// Create a `PackageInstalled` success variant
    #[must_use]
    pub fn package_installed(
        package_name: String,
        environment: String,
        was_already_installed: bool,
        executable_path: Option<String>,
        gaps: Vec<Gap>,
        steps_completed: StepCount,
    ) -> Self {
        OperationSuccess::PackageInstalled {
            package_name,
            environment,
            was_already_installed,
            executable_path,
            gaps,
            steps_completed,
        }
    }

    /// Create a `PackageValidated` success variant
    #[must_use]
    pub fn package_validated(
        package_name: String,
        environment: String,
        outcome: Outcome,
        error_count: usize,
        warning_count: Option<usize>,
        steps_completed: StepCount,
    ) -> Self {
        OperationSuccess::PackageValidated {
            package_name,
            environment,
            outcome,
            error_count,
            warning_count,
            steps_completed,
        }
    }

    /// Create a `SpecInfoRetrieved` success variant
    #[must_use]
    pub fn spec_info_retrieved(
        package_name: String,
        environment: String,
        steps_completed: StepCount,
    ) -> Self {
        OperationSuccess::SpecInfoRetrieved {
            package_name,
            environment,
            steps_completed,
        }
    }

    /// Create a `PackageStatusChecked` success variant
    #[must_use]
    pub fn package_status_checked(
        package_name: String,
        environment: String,
        gaps: Vec<Gap>,
        steps_completed: StepCount,
    ) -> Self {
        OperationSuccess::PackageStatusChecked {
            package_name,
            environment,
            gaps,
            steps_completed,
        }
    }

    /// Create a `SpecsValidated` success variant
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn specs_validated(
        validated_count: usize,
        error_count: usize,
        unvalidated: Vec<CollectionRefusal>,
        warning_count: usize,
        other_warning_count: usize,
        environment: String,
        steps_completed: StepCount,
    ) -> Self {
        OperationSuccess::SpecsValidated {
            validated_count,
            error_count,
            unvalidated,
            warning_count,
            other_warning_count,
            environment,
            steps_completed,
        }
    }

    /// Create a `SpecListGenerated` success variant
    #[must_use]
    pub fn spec_list_generated(
        valid_count: usize,
        invalid_count: usize,
        refused_specs: usize,
        environment: String,
        steps_completed: StepCount,
    ) -> Self {
        OperationSuccess::SpecListGenerated {
            valid_count,
            invalid_count,
            refused_specs,
            environment,
            steps_completed,
        }
    }

    /// Create a `PackageListGenerated` success variant
    #[must_use]
    pub fn package_list_generated(
        scope: ListScope,
        counts: ListCounts,
        invalid_count: usize,
        refused_specs: usize,
        gaps: Vec<Gap>,
        environment: String,
        steps_completed: StepCount,
    ) -> Self {
        OperationSuccess::PackageListGenerated {
            scope,
            counts,
            invalid_count,
            refused_specs,
            gaps,
            environment,
            steps_completed,
        }
    }

    /// Create a `PackageCreated` success variant
    #[must_use]
    pub fn package_created(
        package_name: String,
        file_path: std::path::PathBuf,
        environment: String,
        steps_completed: StepCount,
    ) -> Self {
        OperationSuccess::PackageCreated {
            package_name,
            file_path,
            environment,
            steps_completed,
        }
    }

    /// Create a `PackageUpdated` success variant
    #[must_use]
    pub fn package_updated(
        package_name: String,
        environment: String,
        steps_completed: StepCount,
    ) -> Self {
        OperationSuccess::PackageUpdated {
            package_name,
            environment,
            steps_completed,
        }
    }

    /// Create a `PackageRemoved` success variant
    #[must_use]
    pub fn package_removed(
        package_name: String,
        file_path: std::path::PathBuf,
        environment: String,
        dependent_packages: Vec<String>,
        steps_completed: StepCount,
    ) -> Self {
        OperationSuccess::PackageRemoved {
            package_name,
            file_path,
            environment,
            dependent_packages,
            steps_completed,
        }
    }

    /// Checks if this is a package check success
    #[must_use]
    pub fn is_package_check(&self) -> bool {
        matches!(self, OperationSuccess::PackageChecked { .. })
    }

    /// Checks if this is a package installed-by success
    #[must_use]
    pub fn is_package_installed_by(&self) -> bool {
        matches!(self, OperationSuccess::PackageInstalledByChecked { .. })
    }

    /// Checks if this is a package installation success
    #[must_use]
    pub fn is_package_install(&self) -> bool {
        matches!(self, OperationSuccess::PackageInstalled { .. })
    }

    /// Checks if this is a package validation success
    #[must_use]
    pub fn is_package_validation(&self) -> bool {
        matches!(self, OperationSuccess::PackageValidated { .. })
    }

    /// Checks if this is a package update success
    #[must_use]
    pub fn is_package_update(&self) -> bool {
        matches!(self, OperationSuccess::PackageUpdated { .. })
    }

    /// Checks if this is a package remove success
    #[must_use]
    pub fn is_package_remove(&self) -> bool {
        matches!(self, OperationSuccess::PackageRemoved { .. })
    }

    /// Gets the package name from the success result if available
    #[must_use]
    pub fn package_name(&self) -> Option<&str> {
        match self {
            OperationSuccess::PackageChecked { package_name, .. }
            | OperationSuccess::PackageInstalledByChecked { package_name, .. }
            | OperationSuccess::PackageInstalled { package_name, .. }
            | OperationSuccess::PackageValidated { package_name, .. }
            | OperationSuccess::SpecInfoRetrieved { package_name, .. }
            | OperationSuccess::PackageStatusChecked { package_name, .. }
            | OperationSuccess::PackageCreated { package_name, .. }
            | OperationSuccess::PackageUpdated { package_name, .. }
            | OperationSuccess::PackageRemoved { package_name, .. } => Some(package_name),
            OperationSuccess::DotfileTracked { name, .. } => Some(name),
            OperationSuccess::AllPackageInstalledByChecked { .. }
            | OperationSuccess::AllPackagesInstalled { .. }
            | OperationSuccess::PackageListGenerated { .. }
            | OperationSuccess::DotfilesListed { .. }
            | OperationSuccess::SpecListGenerated { .. }
            | OperationSuccess::SpecsValidated { .. }
            | OperationSuccess::DotfilesDeployed { .. }
            | OperationSuccess::DotfileDriftChecked { .. }
            | OperationSuccess::SyncPushComplete { .. }
            | OperationSuccess::SyncPullComplete { .. }
            | OperationSuccess::SyncPullUpToDate { .. }
            | OperationSuccess::NoPackageToDeploy { .. }
            | OperationSuccess::SyncNothingToPush { .. }
            | OperationSuccess::SyncStatusReported { .. } => None,
        }
    }

    /// Whether this success also refused to do something it was asked to do.
    ///
    /// The one place that question is answered. [`outcome`](Self::outcome)
    /// scores such a success Failed, and that is what decides an exit code or a
    /// result envelope; ask this only to tell a refusal apart from other
    /// failures. An operation that completed while declining part of its work is
    /// still a completed operation, which is why this is a property of a success.
    ///
    /// True only for the variants [`refused_count`](Self::refused_count) answers for;
    /// every other variant is false. Give a variant a refusal count when it gains
    /// refusals, rather than teaching an adapter to look for them.
    #[must_use]
    pub fn had_refusals(&self) -> bool {
        self.refused_count().is_some_and(|count| count > 0)
    }

    /// Whether an operation this success ran on part of its work failed.
    ///
    /// Like [`had_refusals`](Self::had_refusals), it makes
    /// [`outcome`](Self::outcome) Failed. True only for the variants
    /// [`failed_count`](Self::failed_count) answers for.
    #[must_use]
    pub fn had_failures(&self) -> bool {
        self.failed_count().is_some_and(|count| count > 0)
    }

    /// How many parts of its work this success tried and failed, for operations
    /// that count them apart from refusals. `None` where the question does not
    /// deploy; [`DotfilesDeployed`](Self::DotfilesDeployed) and
    /// [`AllPackagesInstalled`](Self::AllPackagesInstalled) answer it. The second
    /// counts its packages not tried too.
    #[must_use]
    pub fn failed_count(&self) -> Option<usize> {
        // Every variant listed, as in `refused_count`, so an operation that gains
        // failures has to say so here rather than reach an adapter reporting none.
        match self {
            OperationSuccess::DotfilesDeployed { failed_count, .. } => Some(*failed_count),
            OperationSuccess::AllPackagesInstalled {
                failed, not_tried, ..
            } => Some(failed.len() + not_tried.len()),
            OperationSuccess::DotfileDriftChecked { .. }
            | OperationSuccess::AllPackageInstalledByChecked { .. }
            | OperationSuccess::PackageChecked { .. }
            | OperationSuccess::PackageInstalledByChecked { .. }
            | OperationSuccess::PackageInstalled { .. }
            | OperationSuccess::PackageValidated { .. }
            | OperationSuccess::PackageRemoved { .. }
            | OperationSuccess::PackageCreated { .. }
            | OperationSuccess::SpecInfoRetrieved { .. }
            | OperationSuccess::PackageStatusChecked { .. }
            | OperationSuccess::SpecsValidated { .. }
            | OperationSuccess::PackageUpdated { .. }
            | OperationSuccess::DotfileTracked { .. }
            | OperationSuccess::SyncPushComplete { .. }
            | OperationSuccess::SyncPullComplete { .. }
            | OperationSuccess::SyncPullUpToDate { .. }
            | OperationSuccess::NoPackageToDeploy { .. }
            | OperationSuccess::SyncNothingToPush { .. }
            | OperationSuccess::SyncStatusReported { .. }
            | OperationSuccess::PackageListGenerated { .. }
            | OperationSuccess::DotfilesListed { .. }
            | OperationSuccess::SpecListGenerated { .. } => None,
        }
    }

    /// How many refusals this success carries, for operations that count them.
    ///
    /// `None` where the question does not apply. Four variants answer it:
    /// [`DotfilesDeployed`](Self::DotfilesDeployed),
    /// [`DotfileDriftChecked`](Self::DotfileDriftChecked),
    /// [`AllPackageInstalledByChecked`](Self::AllPackageInstalledByChecked) and
    /// [`SyncStatusReported`](Self::SyncStatusReported). `Some(0)` is distinct from
    /// `None`, being a run that could have refused something and did not.
    ///
    /// Exists so an adapter can report the number rather than the fact. The MCP
    /// server puts it in its own JSON field: an assistant told only that
    /// something was refused has to parse the count out of a prose message,
    /// which is the failure mode structured output exists to avoid.
    #[must_use]
    pub fn refused_count(&self) -> Option<usize> {
        // Every variant listed, with no catch-all: a variant added later is then a
        // compile error here rather than a silent `None`, which is how an operation
        // that counts refusals would otherwise reach an adapter reporting none.
        match self {
            OperationSuccess::DotfilesDeployed { refused_count, .. }
            | OperationSuccess::DotfileDriftChecked { refused_count, .. }
            | OperationSuccess::AllPackageInstalledByChecked { refused_count, .. } => {
                Some(*refused_count)
            }
            OperationSuccess::SyncStatusReported { drift_check } => Some(match drift_check {
                DriftCheck::Refused(refused) => refused.get(),
                DriftCheck::Complete | DriftCheck::Failed => 0,
            }),
            OperationSuccess::PackageChecked { .. }
            | OperationSuccess::AllPackagesInstalled { .. }
            | OperationSuccess::PackageInstalledByChecked { .. }
            | OperationSuccess::PackageInstalled { .. }
            | OperationSuccess::PackageValidated { .. }
            | OperationSuccess::PackageRemoved { .. }
            | OperationSuccess::PackageCreated { .. }
            | OperationSuccess::SpecInfoRetrieved { .. }
            | OperationSuccess::PackageStatusChecked { .. }
            | OperationSuccess::SpecsValidated { .. }
            | OperationSuccess::PackageUpdated { .. }
            | OperationSuccess::DotfileTracked { .. }
            | OperationSuccess::SyncPushComplete { .. }
            | OperationSuccess::SyncPullComplete { .. }
            | OperationSuccess::SyncPullUpToDate { .. }
            | OperationSuccess::NoPackageToDeploy { .. }
            | OperationSuccess::SyncNothingToPush { .. } => None,
            // A spec a listing refuses is not work refused: `package list` reports
            // it as a gap, and `spec list` shows it. Counting it here would fail a
            // listing for showing a broken file.
            OperationSuccess::PackageListGenerated { .. }
            | OperationSuccess::DotfilesListed { .. }
            | OperationSuccess::SpecListGenerated { .. } => None,
        }
    }

    /// How many entries a drift check reported without verifying, for the one
    /// operation that counts them. `None` for every other operation.
    #[must_use]
    pub fn unverified_count(&self) -> Option<usize> {
        match self {
            OperationSuccess::DotfileDriftChecked {
                unverified_count, ..
            } => Some(*unverified_count),
            // Every variant listed, as in `refused_count`, so a variant that comes to
            // count unverified entries is a compile error here rather than a silent
            // `None`.
            OperationSuccess::DotfilesDeployed { .. }
            | OperationSuccess::PackageChecked { .. }
            | OperationSuccess::PackageInstalledByChecked { .. }
            | OperationSuccess::AllPackageInstalledByChecked { .. }
            | OperationSuccess::AllPackagesInstalled { .. }
            | OperationSuccess::PackageInstalled { .. }
            | OperationSuccess::PackageValidated { .. }
            | OperationSuccess::PackageRemoved { .. }
            | OperationSuccess::PackageCreated { .. }
            | OperationSuccess::SpecInfoRetrieved { .. }
            | OperationSuccess::PackageStatusChecked { .. }
            | OperationSuccess::PackageListGenerated { .. }
            | OperationSuccess::DotfilesListed { .. }
            | OperationSuccess::SpecListGenerated { .. }
            | OperationSuccess::SpecsValidated { .. }
            | OperationSuccess::PackageUpdated { .. }
            | OperationSuccess::DotfileTracked { .. }
            | OperationSuccess::SyncPushComplete { .. }
            | OperationSuccess::SyncPullComplete { .. }
            | OperationSuccess::SyncPullUpToDate { .. }
            | OperationSuccess::NoPackageToDeploy { .. }
            | OperationSuccess::SyncNothingToPush { .. }
            | OperationSuccess::SyncStatusReported { .. } => None,
        }
    }

    /// How many orphaned targets whose files are still there the operation
    /// reported, for the two that look for them. `None` for every other
    /// operation.
    #[must_use]
    pub fn orphan_count(&self) -> Option<usize> {
        match self {
            OperationSuccess::DotfilesDeployed { orphan_count, .. }
            | OperationSuccess::DotfileDriftChecked { orphan_count, .. } => Some(*orphan_count),
            // Every variant listed, as in `refused_count`.
            OperationSuccess::PackageChecked { .. }
            | OperationSuccess::PackageInstalledByChecked { .. }
            | OperationSuccess::AllPackageInstalledByChecked { .. }
            | OperationSuccess::AllPackagesInstalled { .. }
            | OperationSuccess::PackageInstalled { .. }
            | OperationSuccess::PackageValidated { .. }
            | OperationSuccess::PackageRemoved { .. }
            | OperationSuccess::PackageCreated { .. }
            | OperationSuccess::SpecInfoRetrieved { .. }
            | OperationSuccess::PackageStatusChecked { .. }
            | OperationSuccess::PackageListGenerated { .. }
            | OperationSuccess::DotfilesListed { .. }
            | OperationSuccess::SpecListGenerated { .. }
            | OperationSuccess::SpecsValidated { .. }
            | OperationSuccess::PackageUpdated { .. }
            | OperationSuccess::DotfileTracked { .. }
            | OperationSuccess::SyncPushComplete { .. }
            | OperationSuccess::SyncPullComplete { .. }
            | OperationSuccess::SyncPullUpToDate { .. }
            | OperationSuccess::NoPackageToDeploy { .. }
            | OperationSuccess::SyncNothingToPush { .. }
            | OperationSuccess::SyncStatusReported { .. } => None,
        }
    }

    /// The packages this operation covers that selfie did not answer for, or
    /// `None` for an operation that covers no packages.
    #[must_use]
    pub fn gaps(&self) -> Option<&[Gap]> {
        // Every variant listed, as in `refused_count`.
        match self {
            OperationSuccess::PackageChecked { .. }
            | OperationSuccess::PackageInstalledByChecked { .. }
            | OperationSuccess::AllPackageInstalledByChecked { .. }
            | OperationSuccess::PackageValidated { .. }
            | OperationSuccess::PackageRemoved { .. }
            | OperationSuccess::PackageCreated { .. }
            | OperationSuccess::SpecInfoRetrieved { .. }
            | OperationSuccess::SpecListGenerated { .. }
            | OperationSuccess::SpecsValidated { .. }
            | OperationSuccess::PackageUpdated { .. }
            | OperationSuccess::DotfileTracked { .. }
            | OperationSuccess::DotfilesDeployed { .. }
            | OperationSuccess::DotfileDriftChecked { .. }
            | OperationSuccess::SyncPushComplete { .. }
            | OperationSuccess::SyncPullComplete { .. }
            | OperationSuccess::SyncPullUpToDate { .. }
            | OperationSuccess::NoPackageToDeploy { .. }
            | OperationSuccess::SyncNothingToPush { .. }
            | OperationSuccess::SyncStatusReported { .. } => None,
            OperationSuccess::PackageStatusChecked { gaps, .. }
            | OperationSuccess::PackageListGenerated { gaps, .. }
            | OperationSuccess::DotfilesListed { gaps, .. }
            | OperationSuccess::AllPackagesInstalled { gaps, .. }
            | OperationSuccess::PackageInstalled { gaps, .. } => Some(gaps),
        }
    }

    /// How this success scores; see [`Outcome`].
    ///
    /// [`Outcome::Failed`] when the operation refused part of its work or
    /// selfie failed for a package it covers, and [`Outcome::Found`] when it
    /// finished with something to report: a finding, or a package it could not
    /// answer for. A failure outranks a finding.
    #[must_use]
    pub fn outcome(&self) -> Outcome {
        // Refusals and failures are answered once, by `had_refusals` and
        // `had_failures`, for every variant.
        if self.had_refusals() || self.had_failures() {
            return Outcome::Failed;
        }
        // The gaps are totaled once, for every variant, from their coverage.
        let gaps = self.gaps().unwrap_or_default();
        if gaps.iter().any(|gap| gap.coverage() == Coverage::Error) {
            return Outcome::Failed;
        }
        let own = self.own_outcome();
        if own == Outcome::Clean && !gaps.is_empty() {
            return Outcome::Found;
        }
        own
    }

    /// How the variant scores on its own, before its gaps.
    fn own_outcome(&self) -> Outcome {
        // Every variant listed, as in `refused_count`, so a variant added later has
        // to say how it scores rather than inherit `Clean`.
        match self {
            // Records the orphan check could not judge leave part of the question
            // unanswered, which the run warned about: a finding, not a refusal.
            OperationSuccess::DotfileDriftChecked {
                new_count,
                drift_count,
                orphan_count,
                unjudged_count,
                ..
            } => {
                if *new_count > 0 || *drift_count > 0 || *orphan_count > 0 || *unjudged_count > 0 {
                    Outcome::Found
                } else {
                    Outcome::Clean
                }
            }
            // Deploy is asked to deploy, not to find anything. A conflict left for
            // the user and an orphan are reported, and the README promises neither
            // makes the exit code non-zero.
            OperationSuccess::DotfilesDeployed { .. } => Outcome::Clean,
            OperationSuccess::PackageInstalledByChecked {
                installed_by_result,
                ..
            } => {
                match installed_by_result {
                    InstalledByResult::Clean { .. } => Outcome::Clean,
                    InstalledByResult::Conflicts { .. } | InstalledByResult::NotInstalled => {
                        Outcome::Found
                    }
                    // None of these answers the question: an installed-by check that exited
                    // non-zero reported an error, one that could not run gave nothing, and a
                    // package with no installed-by command has nothing to run.
                    InstalledByResult::Error(_)
                    | InstalledByResult::CouldNotRun(_)
                    | InstalledByResult::Unconfigured(_)
                    | InstalledByResult::NoInstalledByCommand => Outcome::Failed,
                }
            }
            // A package with no installed-by command is left out of every count: across
            // many packages, not having one is ordinary.
            OperationSuccess::AllPackageInstalledByChecked {
                conflict_count,
                not_installed_count,
                error_count,
                ..
            } => {
                if *error_count > 0 {
                    Outcome::Failed
                } else if *conflict_count > 0 || *not_installed_count > 0 {
                    Outcome::Found
                } else {
                    Outcome::Clean
                }
            }
            OperationSuccess::PackageChecked { verdict, .. } => match verdict {
                CheckVerdict::Installed => Outcome::Clean,
                CheckVerdict::NotInstalled { .. } => Outcome::Found,
            },
            OperationSuccess::PackageValidated { outcome, .. } => *outcome,
            // A spec that could not be read, or a name several files claim, is an
            // error like a spec with errors: the run could not validate it.
            OperationSuccess::SpecsValidated {
                error_count,
                unvalidated,
                warning_count,
                other_warning_count,
                ..
            } => {
                if UnvalidatedCounts::of(unvalidated).fail_with(*error_count) {
                    Outcome::Failed
                } else if *warning_count > 0 || *other_warning_count > 0 {
                    Outcome::Found
                } else {
                    Outcome::Clean
                }
            }
            OperationSuccess::PackageInstalled { .. }
            | OperationSuccess::AllPackagesInstalled { .. }
            | OperationSuccess::SpecInfoRetrieved { .. }
            | OperationSuccess::PackageStatusChecked { .. }
            | OperationSuccess::PackageListGenerated { .. }
            | OperationSuccess::DotfilesListed { .. }
            | OperationSuccess::PackageCreated { .. }
            | OperationSuccess::PackageUpdated { .. }
            | OperationSuccess::PackageRemoved { .. }
            | OperationSuccess::SpecListGenerated { .. }
            | OperationSuccess::DotfileTracked { .. }
            | OperationSuccess::SyncPushComplete { .. }
            | OperationSuccess::SyncPullComplete { .. }
            | OperationSuccess::SyncPullUpToDate { .. }
            | OperationSuccess::NoPackageToDeploy { .. }
            | OperationSuccess::SyncNothingToPush { .. } => Outcome::Clean,
            // Drift is beside what status is asked for, so finding it is an
            // answer, while a check that failed left part of the answer out.
            OperationSuccess::SyncStatusReported { drift_check } => match drift_check {
                DriftCheck::Refused(_) | DriftCheck::Failed => Outcome::Failed,
                DriftCheck::Complete => Outcome::Clean,
            },
        }
    }

    /// Gets the environment from the success result if available
    #[must_use]
    pub fn environment(&self) -> Option<&str> {
        match self {
            OperationSuccess::PackageChecked { environment, .. }
            | OperationSuccess::PackageInstalledByChecked { environment, .. }
            | OperationSuccess::AllPackageInstalledByChecked { environment, .. }
            | OperationSuccess::AllPackagesInstalled { environment, .. }
            | OperationSuccess::PackageInstalled { environment, .. }
            | OperationSuccess::PackageValidated { environment, .. }
            | OperationSuccess::SpecInfoRetrieved { environment, .. }
            | OperationSuccess::PackageStatusChecked { environment, .. }
            | OperationSuccess::PackageListGenerated { environment, .. }
            | OperationSuccess::SpecListGenerated { environment, .. }
            | OperationSuccess::SpecsValidated { environment, .. }
            | OperationSuccess::PackageCreated { environment, .. }
            | OperationSuccess::PackageUpdated { environment, .. }
            | OperationSuccess::PackageRemoved { environment, .. }
            | OperationSuccess::DotfilesDeployed { environment, .. }
            | OperationSuccess::DotfileDriftChecked { environment, .. }
            | OperationSuccess::DotfileTracked { environment, .. } => Some(environment),
            OperationSuccess::DotfilesListed { .. }
            | OperationSuccess::SyncPushComplete { .. }
            | OperationSuccess::SyncPullComplete { .. }
            | OperationSuccess::SyncPullUpToDate { .. }
            | OperationSuccess::NoPackageToDeploy { .. }
            | OperationSuccess::SyncNothingToPush { .. }
            | OperationSuccess::SyncStatusReported { .. } => None,
        }
    }

    /// Gets the steps completed from the success result
    #[must_use]
    pub fn steps_completed(&self) -> Option<StepCount> {
        match self {
            OperationSuccess::PackageChecked {
                steps_completed, ..
            }
            | OperationSuccess::PackageInstalledByChecked {
                steps_completed, ..
            }
            | OperationSuccess::AllPackageInstalledByChecked {
                steps_completed, ..
            }
            | OperationSuccess::AllPackagesInstalled {
                steps_completed, ..
            }
            | OperationSuccess::PackageInstalled {
                steps_completed, ..
            }
            | OperationSuccess::PackageValidated {
                steps_completed, ..
            }
            | OperationSuccess::SpecInfoRetrieved {
                steps_completed, ..
            }
            | OperationSuccess::PackageStatusChecked {
                steps_completed, ..
            }
            | OperationSuccess::PackageListGenerated {
                steps_completed, ..
            }
            | OperationSuccess::PackageCreated {
                steps_completed, ..
            }
            | OperationSuccess::PackageUpdated {
                steps_completed, ..
            }
            | OperationSuccess::PackageRemoved {
                steps_completed, ..
            }
            | OperationSuccess::SpecListGenerated {
                steps_completed, ..
            }
            | OperationSuccess::SpecsValidated {
                steps_completed, ..
            }
            | OperationSuccess::DotfilesDeployed {
                steps_completed, ..
            }
            | OperationSuccess::DotfileDriftChecked {
                steps_completed, ..
            }
            | OperationSuccess::DotfileTracked {
                steps_completed, ..
            }
            | OperationSuccess::SyncPushComplete {
                steps_completed, ..
            }
            | OperationSuccess::SyncPullComplete {
                steps_completed, ..
            }
            | OperationSuccess::SyncPullUpToDate {
                steps_completed, ..
            }
            | OperationSuccess::SyncNothingToPush {
                steps_completed, ..
            } => Some(*steps_completed),
            OperationSuccess::DotfilesListed { .. }
            | OperationSuccess::NoPackageToDeploy { .. }
            | OperationSuccess::SyncStatusReported { .. } => None,
        }
    }
}

impl OperationFailure {
    /// This failure's sentence, with the same words as its `Display`, naming as
    /// parts every value its kind names as parts.
    #[must_use]
    pub fn message(&self) -> Message {
        Message::of(self)
    }

    /// The label for this failure, such as `"not_installed_after_install"`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        self.into()
    }

    /// Creates an environment not found error
    #[must_use]
    pub fn environment_not_found(
        package_name: String,
        environment: String,
        available_environments: Vec<String>,
        package_file: std::path::PathBuf,
        required_by: Option<String>,
    ) -> Self {
        OperationFailure::Package(crate::package::port::PackageError::EnvironmentNotFound {
            package_name,
            environment,
            available_environments,
            package_file,
            required_by,
        })
    }

    /// Creates a no check command error
    #[must_use]
    pub fn no_check_command(
        package_name: String,
        environment: String,
        package_file: std::path::PathBuf,
        other_envs_with_check: Vec<String>,
    ) -> Self {
        OperationFailure::Package(crate::package::port::PackageError::NoCheckCommand {
            package_name,
            environment,
            package_file,
            other_envs_with_check,
        })
    }

    /// Creates a no install command error
    #[must_use]
    pub fn no_install_command(
        package_name: String,
        environment: String,
        package_file: std::path::PathBuf,
        other_envs_with_install: Vec<String>,
        required_by: Option<String>,
    ) -> Self {
        OperationFailure::Package(crate::package::port::PackageError::NoInstallCommand {
            package_name,
            environment,
            package_file,
            other_envs_with_install,
            required_by,
        })
    }

    /// Creates a package not found error
    #[must_use]
    pub fn package_not_found(
        name: String,
        packages_path: std::path::PathBuf,
        files_examined: usize,
        search_patterns: Vec<String>,
    ) -> Self {
        OperationFailure::Package(crate::package::port::PackageError::PackageNotFound {
            name,
            packages_path,
            files_examined,
            search_patterns,
            declared_by: Vec::new(),
        })
    }

    /// The failure of `command`, which ran and exited non-zero with `output`.
    ///
    /// Both pipes arrive bounded, as the runner kept them. The output must be a
    /// [`StreamedOutput`](crate::commands::StreamedOutput), so a check's, an
    /// installed-by check's, a finder's or a provider's output cannot reach a failure this
    /// way: see [`CommandFailure::ExecutionFailed`].
    #[must_use]
    pub fn command_failed(command: String, output: &crate::commands::StreamedOutput) -> Self {
        OperationFailure::CommandError(CommandFailure::ExecutionFailed {
            command,
            exit_code: output.code(),
            stdout: output.stdout().clone(),
            stderr: output.stderr().clone(),
        })
    }

    /// The failure of an install command that ran into its timeout, carrying
    /// what it had printed by then.
    ///
    /// The output must be a [`StreamedTail`](crate::commands::StreamedTail), so
    /// a check's, an installed-by check's, a finder's or a provider's output cannot reach a
    /// failure this way: see [`CommandFailure::InstallTimedOut`].
    #[must_use]
    pub fn install_timed_out(timed_out: TimedOut, tail: crate::commands::StreamedTail) -> Self {
        let (stdout, stderr) = tail.into_parts();
        OperationFailure::CommandError(CommandFailure::InstallTimedOut {
            timed_out,
            stdout,
            stderr,
        })
    }

    /// The failure of an install of `package_name` whose command succeeded
    /// with `install`, but whose `check_command` still says it is not
    /// installed. Both of the install command's pipes arrive bounded, as the
    /// runner kept them.
    #[must_use]
    pub fn not_installed_after_install(
        package_name: String,
        check_command: String,
        exit_code: Option<i32>,
        required_by: Option<String>,
        install: &crate::commands::StreamedOutput,
    ) -> Self {
        OperationFailure::NotInstalledAfterInstall {
            package_name,
            check_command,
            exit_code,
            required_by,
            stdout: install.stdout().clone(),
            stderr: install.stderr().clone(),
        }
    }

    /// Checks if this is an environment-related error
    #[must_use]
    pub fn is_environment_error(&self) -> bool {
        matches!(
            self,
            OperationFailure::Package(
                crate::package::port::PackageError::EnvironmentNotFound { .. }
                    | crate::package::port::PackageError::NoCheckCommand { .. }
                    | crate::package::port::PackageError::NoInstallCommand { .. }
            )
        )
    }

    /// Checks if this is a package-related error
    #[must_use]
    pub fn is_package_error(&self) -> bool {
        matches!(
            self,
            OperationFailure::Package(
                crate::package::port::PackageError::PackageNotFound { .. }
                    | crate::package::port::PackageError::MultiplePackagesFound { .. }
                    | crate::package::port::PackageError::ParseError { .. }
                    | crate::package::port::PackageError::UnreadableFile { .. }
                    | crate::package::port::PackageError::UnusableName { .. }
                    | crate::package::port::PackageError::PackagePathOccupied { .. }
            )
        )
    }

    /// Checks if this is a command-related error
    #[must_use]
    pub fn is_command_error(&self) -> bool {
        matches!(self, OperationFailure::CommandError(_))
    }

    /// Checks if this is a dependency-related error
    #[must_use]
    pub fn is_dependency_error(&self) -> bool {
        matches!(self, OperationFailure::DependencyError(_))
    }

    /// Gets the package error details if this is a package error
    #[must_use]
    pub fn package_error(&self) -> Option<&crate::package::port::PackageError> {
        match self {
            OperationFailure::Package(pkg_err) => Some(pkg_err),
            _ => None,
        }
    }

    /// Gets the dependency failure details if this is a dependency error
    #[must_use]
    pub fn dependency_failure(&self) -> Option<&DependencyFailure> {
        match self {
            OperationFailure::DependencyError(dep_err) => Some(dep_err),
            _ => None,
        }
    }

    /// Creates a circular dependency error
    #[must_use]
    pub fn circular_dependency(package_name: String, cycle: Vec<String>) -> Self {
        OperationFailure::DependencyError(DependencyFailure::CircularDependency {
            package_name,
            cycle,
        })
    }

    /// Creates a missing dependency error
    #[must_use]
    pub fn missing_dependency(package_name: String, dependency_name: String) -> Self {
        OperationFailure::DependencyError(DependencyFailure::MissingDependency {
            package_name,
            dependency_name,
        })
    }

    /// Creates a failure for a package whose spec selfie refuses to read
    #[must_use]
    pub fn unreadable_spec(
        package_name: String,
        required_by: Option<String>,
        reason: Message,
    ) -> Self {
        OperationFailure::DependencyError(DependencyFailure::UnreadableSpec {
            package_name,
            required_by,
            reason,
        })
    }
}

/// A spec write selfie refused because it could not tell which spec directory
/// the spec belongs in.
#[derive(Debug, Clone)]
pub struct UnplacedWrite {
    /// Whether the spec was being created or updated.
    pub action: SpecWrite,
    /// The spec's name.
    pub package_name: String,
    /// The file the spec would have been written to.
    pub path: std::path::PathBuf,
}

crate::parts::display_from_parts!(UnplacedWrite);

impl Composed for UnplacedWrite {
    fn parts(&self) -> Parts<'_> {
        let verb = match self.action {
            SpecWrite::Create => "create",
            SpecWrite::Update => "update",
        };
        Parts::new()
            .text("Refusing to ")
            .text(verb)
            .text(" '")
            .name(&self.package_name)
            .text("': selfie could not tell which spec directory ")
            .path(&self.path)
            .text(
                " belongs in, so it could not compare it with the other specs, and nothing was \
                 written",
            )
    }
}

/// A repository's failure that is neither a package's own nor a listing's,
/// which [`OperationFailure`] carries as variants of their own.
// Built only by `From<PackageRepoError> for OperationFailure`, which routes the
// package and listing variants elsewhere, so the field stays private.
#[derive(Debug, Clone)]
pub struct RepositoryFailure(crate::package::port::PackageRepoError);

impl RepositoryFailure {
    /// The repository's error.
    #[must_use]
    pub fn error(&self) -> &crate::package::port::PackageRepoError {
        &self.0
    }
}

crate::parts::display_from_parts!(RepositoryFailure);

impl Composed for RepositoryFailure {
    fn parts(&self) -> Parts<'_> {
        self.0.parts()
    }
}

impl From<crate::package::port::PackageRepoError> for OperationFailure {
    fn from(err: crate::package::port::PackageRepoError) -> Self {
        match err {
            crate::package::port::PackageRepoError::PackageError(pkg_err) => {
                OperationFailure::Package(*pkg_err)
            }
            crate::package::port::PackageRepoError::PackageListError(list_err) => {
                OperationFailure::PackageList(list_err)
            }
            // Each is its own sentence, with no prefix added here. `UnwritablePath`
            // is worded for the direction it refuses, and a file system error's own
            // "target" wording must not be put in front of it. Named one by one, so
            // a new variant has to choose where it goes.
            error @ (crate::package::port::PackageRepoError::IoError(_)
            | crate::package::port::PackageRepoError::FileSystemError(_)
            | crate::package::port::PackageRepoError::Unserializable(_)
            | crate::package::port::PackageRepoError::UntrustedKeys { .. }
            | crate::package::port::PackageRepoError::UnwritablePath { .. }
            | crate::package::port::PackageRepoError::Occupied { .. }
            | crate::package::port::PackageRepoError::ChangedSinceLoad { .. }
            | crate::package::port::PackageRepoError::NotLoaded { .. }
            | crate::package::port::PackageRepoError::AnotherFileAnswers { .. }) => {
                OperationFailure::Repository(RepositoryFailure(error))
            }
        }
    }
}

impl From<crate::package::port::PackageListError> for OperationFailure {
    fn from(err: crate::package::port::PackageListError) -> Self {
        OperationFailure::PackageList(err)
    }
}

/// How a package settled earlier in an install run.
///
/// Converts to a label for an adapter: `installed`, `already_installed` or
/// `unconfirmed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum Settled {
    /// Its install command ran and its check confirmed it.
    Installed,
    /// Its check found it already installed.
    AlreadyInstalled,
    /// Its install command ran and its check gave no answer, so the install
    /// is unconfirmed.
    Unconfirmed,
}

/// What became of one package in an install over every package.
#[derive(Debug, Clone)]
pub enum BulkOutcome {
    /// It is installed now, or its check gave no answer after its install.
    Settled(Settled),
    /// It could not be installed.
    Failed(Box<OperationFailure>),
    /// Nothing of it ran, because the package `needs` failed and it depends on
    /// that one.
    NotTried {
        /// The package that failed.
        needs: String,
    },
}

/// Something a command goes on past, as its sentence.
// A kind has a variant of its own only when an adapter tells it apart from the
// others; every other warning is its `Message`.
#[derive(Debug, Clone)]
pub enum Warning {
    /// About the deploy state.
    DeployState(crate::dotfile_service::DeployStateWarning),
    /// About a standalone dotfiles directory the command could not use.
    DotfilesDirectory(DotfilesDirectoryWarning),
    /// Says that a streamed command's output did not all reach the caller,
    /// because the task relaying it did not finish. It comes before the end of
    /// the step that ran the command.
    OutputLost(crate::parts::Message),
    /// Any other warning, as its sentence.
    Message(crate::parts::Message),
}

crate::parts::display_from_parts!(Warning);

impl Composed for Warning {
    fn parts(&self) -> Parts<'_> {
        match self {
            Self::DeployState(warning) => warning.parts(),
            Self::DotfilesDirectory(warning) => warning.parts(),
            Self::OutputLost(message) | Self::Message(message) => message.parts(),
        }
    }
}

impl From<crate::dotfile_service::DeployStateWarning> for Warning {
    fn from(warning: crate::dotfile_service::DeployStateWarning) -> Self {
        Self::DeployState(warning)
    }
}

impl From<DotfilesDirectoryWarning> for Warning {
    fn from(warning: DotfilesDirectoryWarning) -> Self {
        Self::DotfilesDirectory(warning)
    }
}

impl From<crate::parts::Message> for Warning {
    fn from(message: crate::parts::Message) -> Self {
        Self::Message(message)
    }
}

impl From<&'static str> for Warning {
    fn from(text: &'static str) -> Self {
        Self::Message(text.into())
    }
}

impl From<Parts<'_>> for Warning {
    fn from(parts: Parts<'_>) -> Self {
        Self::Message(parts.into())
    }
}

/// What a cancellation stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cancellation {
    /// An operation, before it did anything.
    BeforeStart,
    /// An operation under way, other than those below.
    Operation,
    /// A deploy.
    Deploy,
    /// A drift check.
    DriftCheck,
}

crate::parts::display_from_parts!(Cancellation);

impl Composed for Cancellation {
    fn parts(&self) -> Parts<'_> {
        Parts::new().text(match self {
            Self::BeforeStart => "Operation canceled before start",
            Self::Operation => "Operation canceled",
            Self::Deploy => "Deploy canceled",
            Self::DriftCheck => "Drift check canceled",
        })
    }
}

/// Events that can be emitted during package operations
#[derive(Debug, Clone)]
pub enum PackageEvent {
    /// Operation has started
    Started { operation_info: OperationInfo },

    /// Progress update
    Progress {
        operation_info: OperationInfo,
        step: usize,
        total_steps: usize,
        percent_complete: f32,
        /// Whether the step waits on something outside selfie.
        kind: StepKind,
        /// What the step is doing, for one line: selfie's words with each name
        /// and path as a part.
        message: Message,
    },

    /// A waiting step ended.
    StepEnded {
        operation_info: OperationInfo,
        step: StepId,
        ending: StepEnding,
    },

    /// Operation completed
    Completed {
        operation_info: OperationInfo,
        result: OperationResult,
    },

    /// Operation was canceled
    Canceled {
        operation_info: OperationInfo,
        reason: Cancellation,
    },

    /// Trace-level message
    Trace {
        operation_info: OperationInfo,
        message: String,
    },

    /// Debug-level message
    Debug {
        operation_info: OperationInfo,
        message: String,
    },

    /// Informational message with console output
    Info {
        operation_info: OperationInfo,
        /// The waiting step whose command wrote it.
        step: StepId,
        output: ConsoleOutput,
    },

    /// Something the command went on past.
    Warning {
        operation_info: OperationInfo,
        warning: Warning,
    },

    /// Package information loaded
    PackageInfoLoaded {
        operation_info: OperationInfo,
        package_info: PackageInfoData,
    },

    /// Environment status checked
    EnvironmentStatusChecked {
        operation_info: OperationInfo,
        environment_status: EnvironmentStatusData,
    },

    /// The names of the packages the listing will check, sorted and filtered,
    /// sent before any check begins.
    PackageListReady {
        operation_info: OperationInfo,
        packages: Vec<String>,
    },

    /// Every dotfile entry selfie could read across both directories.
    DotfileListLoaded {
        operation_info: OperationInfo,
        dotfile_list: DotfileListData,
    },

    /// Package list loaded
    PackageListLoaded {
        operation_info: OperationInfo,
        package_list: PackageListData,
    },

    /// Check result completed
    CheckResultCompleted {
        operation_info: OperationInfo,
        check_result: CheckResultData,
    },

    /// A package's installed-by result
    InstalledByResultCompleted {
        operation_info: OperationInfo,
        installed_by_result: InstalledByResultData,
    },

    /// Validation result completed
    ValidationResultCompleted {
        operation_info: OperationInfo,
        validation_result: ValidationResultData,
    },

    /// Individual package list item completed (for streaming)
    PackageListItemCompleted {
        operation_info: OperationInfo,
        package_item: PackageListItem,
    },

    /// Information about dependent packages found during removal
    RemovalDependencyInfo {
        operation_info: OperationInfo,
        package_name: String,
        dependent_packages: Vec<String>,
    },

    /// Info about config files that may need cleanup after package removal
    DotfileCleanupInfo {
        operation_info: OperationInfo,
        package_name: String,
        dotfile_targets: Vec<String>,
    },

    /// Individual spec list item completed (for streaming)
    SpecListItemCompleted {
        operation_info: OperationInfo,
        spec_item: SpecListItem,
    },

    /// Spec list loaded (summary data)
    SpecListLoaded {
        operation_info: OperationInfo,
        spec_list: SpecListData,
    },

    /// A recommended (soft) dependency install is starting
    RecommendStarted {
        operation_info: OperationInfo,
        recommend_name: String,
    },

    /// A recommended (soft) dependency installed successfully
    RecommendSucceeded {
        operation_info: OperationInfo,
        recommend_name: String,
    },

    /// A package file was found but could not be turned into a package
    ///
    /// Carries the failure itself rather than a rendered sentence, so a consumer
    /// renders it the way its own surface wants.
    // A terminal wants one line; a structured consumer wants the reason, the kind
    // and the location as separate fields. Neither shape can be recovered from the
    // other, so the event carries neither.
    //
    // Its own variant rather than a typed `Warning`. That variant's message field
    // is shared by dozens of unrelated callers, almost none of them about parse
    // failures, so typing it would reach far past this problem.
    SpecSkipped {
        operation_info: OperationInfo,
        /// `Warning` for a dotfiles spec whose name a package spec claims,
        /// which selfie would not have used even if it had parsed, and `Error`
        /// for any other file. It describes the file, not the operation: a
        /// listing or a removal carries on past an `Error`.
        level: crate::validation::ValidationLevel,
        error: crate::package::port::PackageParseError,
    },

    /// Spec files and directories the run could not use, so whether an entry
    /// it deployed or checked shares a target with one of them was not
    /// checked. Sent once per run, after the reasons each could not be used,
    /// by a deploy over every package and by a drift check. A deploy of one
    /// package, and a validation of one spec, send a `Warning` for each instead,
    /// saying why it could not be used.
    CollisionsUnchecked {
        operation_info: OperationInfo,
        /// What could not be used, in the order collection found it.
        sources: Vec<UncheckedSource>,
    },

    /// Packages selfie refused whole, all for one reason.
    ///
    /// Sent once per distinct reason, before any package is acted on, so a
    /// consumer can say the reason once and name every package it refused.
    PackagesRefused {
        operation_info: OperationInfo,
        /// What selfie objected to, for a consumer that branches on it.
        kind: RefusalKind,
        /// The objection as a clause, which a consumer puts after the package
        /// names and a colon.
        reason: Message,
        /// Every package refused for this reason, in the order they were met.
        packages: Vec<RefusedPackage>,
    },

    /// A file, name or directory a validation of every spec could not validate.
    ///
    /// The run's [`SpecsValidated`](OperationSuccess::SpecsValidated) result lists
    /// the same refusal in `unvalidated`, so a consumer that shows the result does
    /// not need this event. A run that ends without that result, such as a canceled
    /// one, reports the refusal here only.
    Unvalidated {
        operation_info: OperationInfo,
        refusal: CollectionRefusal,
    },

    /// Recommended packages a cancel kept from being tried, in the order the
    /// package lists them: not started, or stopped before installing the next
    /// of their packages. One whose own command was interrupted is reported
    /// failed instead.
    RecommendsUntried {
        operation_info: OperationInfo,
        names: Vec<String>,
    },

    /// A recommended (soft) dependency failed to install (non-fatal)
    RecommendFailed {
        operation_info: OperationInfo,
        recommend_name: String,
        /// Why it failed, as the failure itself, so a consumer renders it as it
        /// renders any other.
        error: Box<OperationFailure>,
    },

    /// A package a recommend needs settled earlier in the same install run, so
    /// the recommend neither checks nor installs it again.
    ///
    /// Not a warning, and it changes no result: the package's outcome was
    /// reported under the graph that settled it.
    SettledEarlier {
        operation_info: OperationInfo,
        package_name: String,
        recommend_name: String,
        settled: Settled,
    },

    /// What became of one package in an install over every package, sent as
    /// soon as it is known.
    BulkInstallOutcome {
        operation_info: OperationInfo,
        package_name: String,
        outcome: BulkOutcome,
    },

    /// A package a dry run of an install over every package would install.
    InstallPlanned {
        operation_info: OperationInfo,
        package_name: String,
        /// The package that needs it, when it is there only as a dependency:
        /// the checks did not say it is missing.
        required_by: Option<String>,
    },

    /// A config file is about to be deployed
    DotfileDeploying {
        operation_info: OperationInfo,
        source: DotfileSource,
        target: String,
    },

    /// A config file was deployed successfully
    DotfileDeployed {
        operation_info: OperationInfo,
        source: DotfileSource,
        target: String,
        /// Where the content the target held before this run wrote to it was
        /// copied, so a consumer can tell the user how to get it back.
        ///
        /// `None` when nothing was kept: the target did not exist, it already
        /// held what was written, or the entry is secret-bearing and so is never
        /// copied. A target two entries deploy to in one run is copied once, and
        /// both events name that one copy.
        backup: Option<String>,
    },

    /// A config file was left as it is, with nothing wrong: already current, a
    /// dry run, or content selfie does not check without running commands.
    DotfileSkipped {
        operation_info: OperationInfo,
        source: DotfileSource,
        target: String,
        reason: SkipReason,
    },

    /// A dotfile entry selfie found a condition in and did not deploy or
    /// compare. Nothing was written for it. Most refusals come before anything
    /// runs; a secret-bearing entry's commands can run first, when the condition
    /// appears at its target while they run.
    DotfileRefused {
        operation_info: OperationInfo,
        /// The package the entry belongs to.
        package: String,
        /// The entry's target as the package file spells it, before `~` is
        /// expanded, since a refusal can come before the target is expanded.
        spec_target: String,
        refusal: Refusal,
    },

    /// A dotfile entry selfie tried to deploy, where an operation it ran failed.
    DotfileFailed {
        operation_info: OperationInfo,
        /// The package the entry belongs to.
        package: String,
        /// The entry's target as the package file spells it, before `~` is
        /// expanded.
        spec_target: String,
        failure: Failure,
    },

    /// A conflict was detected between repo and deployed version
    DotfileConflict {
        operation_info: OperationInfo,
        source: DotfileSource,
        target: String,
        /// How the two sides differ, as far as selfie may show it.
        detail: ConflictReport,
        /// Whether the [`ConflictResolver`](crate::dotfile_service::port::ConflictResolver)
        /// answered [`Skip`](crate::dotfile_service::port::ConflictResolution::Skip).
        /// By that trait's contract the resolver had presented the conflict, so
        /// a consumer whose resolver it was need not show it again.
        declined: bool,
    },

    /// A target selfie deployed that no entry deploys to any more, whose file is
    /// still there. selfie leaves the file alone.
    DotfileOrphaned {
        operation_info: OperationInfo,
        /// The source the target was last deployed from, relative to the base
        /// directory it was recorded against, or as its spec spelled it for a
        /// record that names no base.
        source: DotfileSource,
        target: String,
        /// The spec name of the package that last deployed it, or `None` where
        /// the record does not say.
        package: Option<String>,
    },

    /// The dotfile entries a deploy or drift run is about to walk, in the order
    /// it walks them, sent once before the first entry's event.
    ///
    /// Each is spelled as that entry's events will spell it, so a consumer can
    /// lay out what follows. It is a forecast and nothing more: an entry refused
    /// by what is found at its target, or one a drift check finds in sync, gets
    /// no deployed, skipped, conflict or drift event, and a later event may spell
    /// an entry differently. An entry refused before anything is read is not
    /// listed.
    DotfileEntriesPlanned {
        operation_info: OperationInfo,
        entries: Vec<PlannedEntry>,
    },

    /// The packages of an install whose dotfiles the deploy after it leaves out, by
    /// reason and then by name. Sent once, before the first entry's event, and only
    /// when there are any. A package with no dotfiles in the environment, or whose
    /// spec could not be used, is not here.
    DotfilesLeftOut {
        operation_info: OperationInfo,
        packages: Vec<LeftOut>,
    },

    /// The events for this package's dotfile entries follow, up to the next of
    /// these. Sent by an install that deploys, for each package with an entry in
    /// the environment.
    DotfilesOfPackage {
        operation_info: OperationInfo,
        package_name: String,
    },

    /// A deploy gave a target that was already there the mode its entry names, or a
    /// dry run found that it would. Follows the event saying what became of the
    /// target's content, if anything did.
    DotfileModeSet {
        operation_info: OperationInfo,
        source: DotfileSource,
        target: String,
        difference: ModeDifference,
        /// Whether the mode was only previewed.
        dry_run: bool,
    },

    /// A deploy, or a dry run of one, withheld from a target whose content it did not
    /// settle the permissions its entry's mode gives and the target does not. `until`
    /// says what gives them. Follows the entry's own event, and the [`DotfileModeSet`]
    /// for the permissions the run took away, if any; `difference.found` is the mode
    /// after that.
    ///
    /// [`DotfileModeSet`]: Self::DotfileModeSet
    DotfileModePending {
        operation_info: OperationInfo,
        source: DotfileSource,
        target: String,
        difference: ModeDifference,
        until: PendingUntil,
    },

    /// An entry whose target does not match its repo source, in its content, its
    /// mode or both, or that selfie has no record of deploying. One event per
    /// entry.
    DotfileDriftDetected {
        operation_info: OperationInfo,
        /// The repository file the target was compared against.
        source: DotfileSource,
        target: String,
        /// How the target and its source stand against the last deploy, with
        /// [`DriftType::New`] or [`DriftType::MatchesNotRecorded`] for an entry
        /// that is not drift. `None` when only the mode differs.
        drift_type: Option<DriftType>,
        /// How the target's mode differs from the one its entry names.
        mode: Option<ModeDifference>,
    },

    /// Post-install note to display to user
    PostInstallNote {
        operation_info: OperationInfo,
        package_name: String,
        note: String,
    },

    /// Git repository status for sync status command
    SyncRepoStatus {
        operation_info: OperationInfo,
        repo_root: std::path::PathBuf,
        branch: Option<String>,
        /// Changed paths on disk that HEAD lacks, staged or not.
        added_count: usize,
        /// Changed paths HEAD has and the disk still has.
        modified_count: usize,
        /// Changed paths that a commit would remove: absent from disk, or ignored
        /// and removed from the index. The three counts sum to the number of changed
        /// paths.
        deleted_count: usize,
        /// Changed paths whose index entry differs from HEAD, counted apart
        /// from the three above.
        staged_count: usize,
        /// Where the branch stands against the remote branch it syncs with.
        upstream: crate::git::Upstream,
        /// The upstream's own name, when it is on a named remote.
        pulls_from: Option<crate::git::RemoteBranch>,
        /// Where a push sends the branch. Unless that is the upstream, `upstream`
        /// says nothing of the commits waiting to be pushed.
        push: crate::git::PushDestination,
        /// Changed files that a private entry of some spec copies. Each may hold a
        /// credential, and a push would send its content to the remote.
        private_files: Vec<crate::sync_service::port::PrivateFile>,
        /// The specs that did not load, so `private_files` may be missing some.
        /// `None` when no changed file could be theirs.
        unread_specs: Option<crate::sync_service::port::UnreadSpecs>,
    },

    /// Dotfile drift summary for sync status command
    SyncDriftSummary {
        operation_info: OperationInfo,
        /// The targets of entries never deployed, with nothing there now.
        new_targets: Vec<String>,
        /// The targets that drifted. New ones are not among them.
        drifted_targets: Vec<DriftedTarget>,
        /// Entries selfie has no record of deploying whose targets already match.
        /// Not among the drifted ones.
        matches_not_recorded_count: usize,
        /// Entries the check compared, those of the three fields above included.
        total_deployed: usize,
        /// What the drift run could not check at all: specs it could not load,
        /// names several spec files claim, packages, entries, or a dotfiles
        /// directory that exists and could not be listed.
        ///
        /// Without it this summary reports a clean run for a package `deploy`
        /// refuses, which is the answer that sends a reader to run the command
        /// that will not run.
        refused_count: usize,
        /// How many warnings named work the drift check could not complete: each
        /// one the check relayed, such as a configured dotfiles directory that
        /// does not exist or a deploy state file it could not read, and the
        /// warning status itself sends when the check failed outright.
        // Its own field, apart from `refused_count`, which counts work selfie
        // refused: without it this summary reports a clean run under a warning
        // that named a problem the count does not capture.
        warned: usize,
        /// How many secret-bearing entries the drift check reported without
        /// verifying, since checking one would run its commands. Not counted in
        /// `total_deployed` or `refused_count`.
        unverified_count: usize,
        /// Recorded targets no entry deploys to any more whose files are still
        /// there. Not drift and not a refusal.
        orphan_count: usize,
        /// Recorded targets the drift check could not judge for orphans.
        unjudged_count: usize,
        /// How the drift check itself scored: [`Outcome::Failed`] when it refused
        /// something, failed, or ended without a result.
        drift_outcome: Outcome,
    },

    /// A commit was created during sync push
    SyncCommitCreated {
        operation_info: OperationInfo,
        package_name: String,
        message: String,
        /// Every path the commit records, and what it does to each.
        files: Vec<crate::git::PathChange>,
    },
}

/// Structured data for package information
#[derive(Debug, Clone)]
pub struct PackageInfoData {
    pub name: String,
    pub description: Option<String>,
    pub homepage: Option<String>,
    pub environments: Vec<String>,
    pub current_environment: String,
    pub git_status: Option<super::git::GitFileStatus>,
    /// Why `selfie dotfiles deploy` would refuse this spec in the current environment,
    /// when it would. `environments` and `dotfiles` are then empty, because
    /// neither can be trusted, and `deploy_commands` is zero.
    pub refusal: Option<Message>,
    /// Why deploy would refuse this spec in another environment it declares, when
    /// it would there and not here.
    pub refusal_elsewhere: Option<Message>,
    /// Every dotfile entry the spec declares, shared and per environment.
    pub dotfiles: Vec<ScopedDotfile>,
    /// How many commands `selfie dotfiles deploy` would run in the current environment to
    /// produce this spec's dotfile content: one per `command` entry and one per
    /// template var. Zero when deploy would refuse the spec.
    pub deploy_commands: usize,
}

/// A dotfile entry and the environment that declares it.
#[derive(Debug, Clone)]
pub struct ScopedDotfile {
    /// The declaring environment, or `None` for a shared entry.
    pub environment: Option<String>,
    pub entry: crate::package::DotfileEntry,
    /// Whether deploy refuses the package in the declaring environment, so the
    /// entry would not deploy there.
    pub refused: bool,
}

/// Structured data for environment status
#[derive(Debug, Clone)]
pub struct EnvironmentStatusData {
    pub environment_name: String,
    pub is_current: bool,
    /// The install command, or `None` when it is blank, as `check_command` is `None`
    /// when there is no check.
    pub install_command: Option<String>,
    pub check_command: Option<String>,
    pub dependencies: Vec<String>,
    pub dependency_statuses: Vec<DependencyStatus>,
    pub recommends: Vec<String>,
    pub recommend_statuses: Vec<DependencyStatus>,
    pub status: EnvironmentStatus,
    /// Where the package's programs were installed from.
    pub installed_by: InstalledBy,
}

/// Status of a package in an environment
#[derive(Debug, Clone)]
pub enum EnvironmentStatus {
    Installed,
    /// The check ran and failed: it exited non-zero, or ended on a signal.
    NotInstalled {
        /// The check's exit code, or `None` when it ended on a signal. A code
        /// the shell reserves names a [`ShellDiagnosis`].
        exit_code: Option<i32>,
    },
    /// selfie could not tell, for the reason given.
    Unknown(UnknownStatus),
}

impl EnvironmentStatus {
    /// The gap this status leaves for `package_name`, or `None` when selfie
    /// answered for it.
    #[must_use]
    pub fn gap(&self, package_name: &str) -> Option<Gap> {
        // Installed and not installed are answers, and carry no reason to
        // classify. Every other status is decided by its reason's coverage,
        // the one classifier.
        let EnvironmentStatus::Unknown(reason) = self else {
            return None;
        };
        Gap::new(package_name, reason.clone())
    }
}

impl From<&CheckResult> for EnvironmentStatus {
    fn from(result: &CheckResult) -> Self {
        match result {
            CheckResult::Success { .. } => EnvironmentStatus::Installed,
            CheckResult::Failed { exit_code, .. } => EnvironmentStatus::NotInstalled {
                exit_code: *exit_code,
            },
            CheckResult::NoCheckCommand => {
                EnvironmentStatus::Unknown(UnknownStatus::NoCheckCommand)
            }
            CheckResult::CouldNotRun(failure) => {
                EnvironmentStatus::Unknown(UnknownStatus::CheckFailed(failure.clone()))
            }
        }
    }
}

/// What a check's exit code says when the shell running it reserves that code:
/// a command in the check was not found, or could not be executed.
///
/// A check that exits this way still says the package is not installed. The
/// diagnosis is a hint for the reader, since a misspelled check and a tool not
/// yet installed both exit 127.
// POSIX reserves exactly these two codes. 128 and up mean a signal, which says
// nothing about whether the command could be found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::FromRepr)]
#[repr(i32)]
pub enum ShellDiagnosis {
    /// The shell found no command by that name, and exited 127.
    CommandNotFound = 127,
    /// The shell found the command and could not execute it, and exited 126.
    CommandNotExecutable = 126,
}

impl ShellDiagnosis {
    /// The diagnosis for a check that exited `exit_code`, or `None` for a code
    /// the shell does not reserve, or for a check that ended on a signal.
    #[must_use]
    pub fn of_exit_code(exit_code: Option<i32>) -> Option<Self> {
        Self::from_repr(exit_code?)
    }

    /// The exit code this diagnosis is read from.
    #[must_use]
    pub fn exit_code(self) -> i32 {
        self as i32
    }
}

/// Words a not-installed check's exit code as a parenthetical that follows a
/// sentence, such as " (command not found, exit code 127)" or " (exit code 5)".
/// A check that ended on a signal gets nothing.
fn exit_note(exit_code: Option<i32>) -> Parts<'static> {
    match (ShellDiagnosis::of_exit_code(exit_code), exit_code) {
        (Some(diagnosis), _) => Parts::new().text(" (").append(diagnosis.words()).text(")"),
        (None, Some(code)) => Parts::new().text(" (exit code ").word(code).text(")"),
        (None, None) => Parts::new(),
    }
}

crate::parts::display_from_parts!(ShellDiagnosis);

impl Composed for ShellDiagnosis {
    fn parts(&self) -> Parts<'_> {
        self.words()
    }
}

impl ShellDiagnosis {
    fn words(self) -> Parts<'static> {
        let words = match self {
            Self::CommandNotFound => "command not found",
            Self::CommandNotExecutable => "command not executable",
        };
        Parts::new()
            .text(words)
            .text(", exit code ")
            .word(self.exit_code())
    }
}

/// Whether selfie answered for a package a command covers, ordered by severity:
/// answered, then unanswered, then an error.
// The derived order follows declaration order, so the variants are declared
// least severe first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Coverage {
    /// selfie established the package's state, or its spec decides there is
    /// nothing to check.
    Answered,
    /// selfie could not establish the package's state; the reason says why.
    Unanswered,
    /// Something went wrong in selfie itself.
    Error,
}

/// A package a command covers that selfie did not answer for, and why. Its
/// coverage is never [`Coverage::Answered`].
// Every gap comes from `Gap::new`, which refuses a reason that leaves the
// package answered, so no gap is answered by construction.
#[derive(Debug, Clone)]
pub struct Gap {
    package_name: String,
    reason: UnknownStatus,
}

impl Gap {
    /// The gap `reason` leaves for `package_name`, or `None` when the reason
    /// leaves the package answered.
    pub(crate) fn new(package_name: &str, reason: UnknownStatus) -> Option<Self> {
        (reason.coverage() != Coverage::Answered).then(|| Self {
            package_name: package_name.to_string(),
            reason,
        })
    }

    /// The gap a spec file that does not parse leaves for the package `name`.
    /// `directory` is the one the file was read from.
    pub(crate) fn unparsable(
        name: &str,
        failure: &crate::package::port::PackageParseError,
        directory: &std::path::Path,
    ) -> Option<Self> {
        let lookup = crate::package::port::LookupFailure::unloadable(
            name,
            directory,
            failure.package_path(),
            failure.clone(),
        );
        Self::new(name, UnknownStatus::LookupFailed(lookup))
    }

    /// The package selfie did not answer for.
    #[must_use]
    pub fn package_name(&self) -> &str {
        &self.package_name
    }

    /// Why selfie did not answer for it.
    #[must_use]
    pub fn reason(&self) -> &UnknownStatus {
        &self.reason
    }

    /// Whether the gap is unanswered or an error; never answered.
    #[must_use]
    pub fn coverage(&self) -> Coverage {
        self.reason.coverage()
    }

    /// One gap per package from `gaps`, in the order each package was first
    /// seen: its most severe gap, the first of those when several tie.
    // A package is listed more than once as a dependency named twice, or as a
    // dependency of itself. An error fails the run, so keeping the first gap
    // blindly could turn Failed into Found.
    pub(crate) fn one_per_package(gaps: impl IntoIterator<Item = Gap>) -> Vec<Gap> {
        let mut kept: Vec<Gap> = Vec::new();
        for gap in gaps {
            match kept
                .iter_mut()
                .find(|seen| seen.package_name == gap.package_name)
            {
                None => kept.push(gap),
                Some(seen) => {
                    if gap.coverage() > seen.coverage() {
                        *seen = gap;
                    }
                }
            }
        }
        kept
    }

    /// The gaps in `gaps` whose coverage is `coverage`, in order.
    pub fn with_coverage(gaps: &[Gap], coverage: Coverage) -> impl Iterator<Item = &Gap> {
        gaps.iter().filter(move |gap| gap.coverage() == coverage)
    }
}

/// Why selfie could not tell whether a package is installed.
///
/// [`Display`](fmt::Display) words the reason for a person. [`kind`](Self::kind)
/// is its label: the label of the failure it carries, or for the other kinds,
/// the variant's name in snake_case.
#[derive(Debug, Clone)]
pub enum UnknownStatus {
    /// The package's spec could not be looked up.
    LookupFailed(crate::package::port::LookupFailure),
    /// The spec loaded and selfie refuses it whole.
    Refused {
        /// Which refusal it is.
        kind: RefusalKind,
        /// The objection as a clause.
        reason: Message,
    },
    /// The spec declares nothing for the current environment.
    NotInEnvironment,
    /// The spec declares no check command for the current environment.
    NoCheckCommand,
    /// The check command gave no answer.
    CheckFailed(CheckFailure),
    /// A listing of conflicts could not tell what installed the package.
    InstallerUnknown(CheckFailure),
    /// The lookup returned an error no lookup is expected to return. It is
    /// reported as itself, with no label.
    Error(crate::package::port::PackageRepoError),
}

impl UnknownStatus {
    /// The label for this reason, such as `"not_found"` or `"timed_out"`, or
    /// `None` for an [`Error`](Self::Error), which has none.
    #[must_use]
    pub fn kind(&self) -> Option<&'static str> {
        Some(match self {
            Self::LookupFailed(failure) => failure.kind(),
            Self::CheckFailed(failure) | Self::InstallerUnknown(failure) => failure.kind(),
            Self::Refused { .. } => "refused",
            Self::NotInEnvironment => "not_in_environment",
            Self::NoCheckCommand => "no_check_command",
            Self::Error(_) => return None,
        })
    }

    /// A few words for this reason, such as "does not parse" or "timed out",
    /// for a summary that names many packages. [`Display`](fmt::Display)
    /// carries the detail.
    #[must_use]
    pub fn brief(&self) -> &'static str {
        use crate::package::port::{LookupFailure, PackageParseKind};

        match self {
            Self::LookupFailed(LookupFailure::NotFound(_)) => "no spec has the name",
            Self::LookupFailed(LookupFailure::AmbiguousName(_)) => "several files claim the name",
            Self::LookupFailed(LookupFailure::Unloadable(spec)) => match spec.failure().kind() {
                PackageParseKind::Yaml { .. } => "does not parse",
                PackageParseKind::InvalidName { .. } => "its file name is not a spec name",
                PackageParseKind::IrregularFile { .. }
                | PackageParseKind::Refused { .. }
                | PackageParseKind::Unreadable { .. }
                | PackageParseKind::Io { .. } => "could not be read",
            },
            Self::LookupFailed(LookupFailure::PackageDirectoryUnreadable(_)) => {
                "the package directory could not be read"
            }
            Self::Refused { .. } => "refused",
            Self::NotInEnvironment => "not in this environment",
            Self::NoCheckCommand => "no check command",
            Self::CheckFailed(CheckFailure::TimedOut(_)) => "timed out",
            Self::CheckFailed(CheckFailure::InputRequired { .. }) => {
                "its check asked for input there was no terminal to give"
            }
            Self::CheckFailed(CheckFailure::CouldNotStart { .. }) => "its check could not start",
            Self::CheckFailed(CheckFailure::WorkingDirectoryUnusable(_)) => {
                "its working directory is unusable"
            }
            Self::CheckFailed(CheckFailure::ResultUnreadable { .. }) => {
                "its check's result could not be read"
            }
            Self::CheckFailed(CheckFailure::Canceled { .. }) => "canceled",
            Self::CheckFailed(CheckFailure::Internal(_)) => "selfie failed running its check",
            Self::InstallerUnknown(_) => "what installed it is unknown",
            Self::Error(_) => "an unexpected lookup error",
        }
    }

    /// Whether this reason leaves the package answered, unanswered, or is an
    /// error in selfie.
    #[must_use]
    pub fn coverage(&self) -> Coverage {
        // One reason per line, so each classification is its own line to
        // change and to test.
        match self {
            Self::NoCheckCommand => Coverage::Answered,
            Self::NotInEnvironment => Coverage::Answered,
            Self::LookupFailed(_) => Coverage::Unanswered,
            Self::Refused { .. } => Coverage::Unanswered,
            Self::Error(_) => Coverage::Error,
            Self::CheckFailed(failure) | Self::InstallerUnknown(failure) => match failure {
                CheckFailure::TimedOut(_) => Coverage::Unanswered,
                CheckFailure::InputRequired { .. } => Coverage::Unanswered,
                CheckFailure::CouldNotStart { .. } => Coverage::Unanswered,
                CheckFailure::WorkingDirectoryUnusable(_) => Coverage::Unanswered,
                CheckFailure::ResultUnreadable { .. } => Coverage::Unanswered,
                // A canceled run ends Canceled through the stream, so this
                // class never decides an exit.
                CheckFailure::Canceled { .. } => Coverage::Unanswered,
                CheckFailure::Internal(_) => Coverage::Error,
            },
        }
    }
}

crate::parts::display_from_parts!(UnknownStatus);

impl Composed for UnknownStatus {
    fn parts(&self) -> Parts<'_> {
        match self {
            Self::LookupFailed(failure) => failure.parts(),
            Self::Refused { reason, .. } => {
                Parts::new().text("is refused: ").append(reason.parts())
            }
            Self::NotInEnvironment => Parts::new().text("not in current environment"),
            Self::NoCheckCommand => Parts::new().text("no check command"),
            Self::CheckFailed(failure) | Self::InstallerUnknown(failure) => failure.parts(),
            Self::Error(error) => error.parts(),
        }
    }
}

/// Installation status of a dependency package
#[derive(Debug, Clone)]
pub struct DependencyStatus {
    pub name: String,
    pub status: EnvironmentStatus,
}

/// Which packages a package listing shows
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListScope {
    /// Every package that supports the current environment.
    #[default]
    CurrentEnvironment,
    /// Every package, whatever environments it supports.
    AllEnvironments,
    /// The current environment's packages that are not installed, with those
    /// selfie could not answer for. A package with no check command is left out.
    NotInstalled,
    /// The current environment's packages with a program that something other
    /// than the one expected installer put there, with those whose installer
    /// selfie could not look up.
    Conflicts,
}

impl ListScope {
    /// Whether a listing of this scope shows `item`.
    pub(crate) fn shows(self, item: &PackageListItem) -> bool {
        let status = &item.status;
        match self {
            ListScope::CurrentEnvironment | ListScope::AllEnvironments => true,
            // A package selfie could not answer for may be missing, and it
            // decides the run's outcome, so its row has to be there.
            ListScope::NotInstalled => {
                matches!(status, EnvironmentStatus::NotInstalled { .. })
                    || matches!(status, EnvironmentStatus::Unknown(reason)
                        if reason.coverage() != Coverage::Answered)
            }
            ListScope::Conflicts => {
                item.installed_by.is_conflict()
                    || matches!(item.installed_by, InstalledBy::Unknown(_))
            }
        }
    }
}

/// How many packages a listing checked, and how many of them had each status a
/// summary counts
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ListCounts {
    /// Every package listed, before a scope leaves any out.
    pub listed: usize,
    /// Packages whose check says they are not installed.
    pub not_installed: usize,
    /// Packages with no check command.
    pub no_check: usize,
    /// Packages with conflicting installers.
    pub conflicts: usize,
}

impl ListCounts {
    /// Count `items`, which must be every package listed.
    #[must_use]
    pub fn of<'a>(items: impl IntoIterator<Item = &'a PackageListItem>) -> Self {
        let items: Vec<_> = items.into_iter().collect();
        let count = |wanted: fn(&EnvironmentStatus) -> bool| {
            items.iter().filter(|item| wanted(&item.status)).count()
        };
        Self {
            listed: items.len(),
            conflicts: items
                .iter()
                .filter(|item| item.installed_by.is_conflict())
                .count(),
            not_installed: count(|status| matches!(status, EnvironmentStatus::NotInstalled { .. })),
            no_check: count(|status| {
                matches!(
                    status,
                    EnvironmentStatus::Unknown(UnknownStatus::NoCheckCommand)
                )
            }),
        }
    }
}

/// Structured data for package list
#[derive(Debug, Clone)]
pub struct PackageListData {
    /// Which packages the listing was asked for.
    pub scope: ListScope,
    /// Counted over every package checked, including those `scope` leaves out of
    /// `valid_packages`.
    pub counts: ListCounts,
    /// The packages `scope` shows, sorted by package name.
    pub valid_packages: Vec<PackageListItem>,
    pub invalid_packages: Vec<crate::package::port::PackageParseError>,
    /// Packages that parsed and that selfie will not read in the environments the
    /// listing shows: the current one, or any of them under `--all-environments`. Listed
    /// whatever the environment filter, since a refused file cannot say which
    /// environments it declares.
    pub refused: Vec<RefusedSpec>,
    pub current_environment: String,
    pub package_directory: String,
    pub environment_stats: std::collections::HashMap<String, usize>,
}

/// Information about a package in the list
#[derive(Debug, Clone)]
pub struct PackageListItem {
    pub name: String,
    pub environments: Vec<String>,
    /// The check command run for this item, when there is one.
    pub check_command: Option<String>,
    pub status: EnvironmentStatus,
    /// Where the package's programs were installed from.
    pub installed_by: InstalledBy,
}

/// Information about a spec (definition only, no runtime status)
#[derive(Debug, Clone)]
pub struct SpecListItem {
    pub name: String,
    pub description: Option<String>,
    pub environments: Vec<String>,
    pub git_status: Option<super::git::GitFileStatus>,
}

/// Structured data for spec list
#[derive(Debug, Clone)]
pub struct SpecListData {
    pub specs: Vec<SpecListItem>,
    pub invalid_packages: Vec<crate::package::port::PackageParseError>,
    /// Specs that parsed and that selfie will not read in the environments the
    /// listing shows: the current one, or any of them under `--all-environments` and in a
    /// search. Listed whatever the filter, as unparsable specs are.
    pub refused: Vec<RefusedSpec>,
    pub current_environment: String,
    pub package_directory: String,
    pub environment_stats: std::collections::HashMap<String, usize>,
    pub show_all: bool,
}

/// Every dotfile entry selfie could read, and where it read them from.
///
/// Carries the packages rather than flattened rows: an adapter renders a
/// dotfile entry from [`content_source`](crate::package::DotfileEntry::content_source),
/// and the terminal wants one sentence where a structured consumer wants the
/// kind and its parts as fields. Flattening here would pick one of those.
///
/// Specs that did not parse are not in this list and are not counted as absent:
/// they leave as [`SpecSkipped`](PackageEvent::SpecSkipped) while the listing
/// runs.
#[derive(Debug, Clone)]
pub struct DotfileListData {
    /// The environment this machine is configured as, which a listing names first.
    pub current_environment: String,
    /// Packages declaring at least one dotfile entry.
    pub packages: Vec<crate::package::Package>,
    /// Packages whose file selfie will not read at the top level.
    ///
    /// Separate from [`packages`](Self::packages) because their entry list is
    /// not short, it is untrustworthy: the key that shadows `dotfiles:` leaves
    /// selfie reading an empty list from a file that declares several. Showing
    /// them as ordinary packages with nothing in them is what sends a user
    /// looking for a dotfile the listing says does not exist.
    pub refused: Vec<RefusedSpec>,
    /// Where the package specs were read from.
    pub package_directory: String,
    /// Where the standalone dotfile specs were read from.
    pub dotfiles_directory: String,
}

/// A package the listing could not trust, and why.
#[derive(Debug, Clone)]
pub struct RefusedSpec {
    /// The package's declared name.
    pub package_name: String,
    /// The file it was read from.
    pub path: std::path::PathBuf,
    /// What selfie objected to, for a consumer that branches on it.
    pub kind: RefusalKind,
    /// What selfie objected to, as a clause for display.
    pub reason: Message,
    /// Every file that claims the package's name, when `kind` is
    /// [`RefusalKind::AmbiguousName`]; empty otherwise.
    pub claimants: Vec<std::path::PathBuf>,
}

impl RefusedSpec {
    /// The file at `path`, one of `files` that all claim the name `name`, so none
    /// of them is used. Named by the name they claim.
    pub(crate) fn ambiguous_file(
        name: &str,
        path: &std::path::Path,
        files: &[std::path::PathBuf],
    ) -> Self {
        Self {
            package_name: name.to_string(),
            path: path.to_path_buf(),
            kind: RefusalKind::AmbiguousName,
            reason: crate::package::port::ambiguous_files_parts(name, files).into(),
            claimants: files.to_vec(),
        }
    }

    /// The same refusal under the name of the spec's file, spelled as the file is.
    pub(crate) fn named_by_file(mut self) -> Self {
        if let Some(name) = crate::package::spec_name_as_spelled(&self.path) {
            self.package_name = name;
        }
        self
    }

    /// The gap this refusal leaves in a listing's coverage.
    pub(crate) fn gap(&self) -> Option<Gap> {
        Gap::new(
            &self.package_name,
            UnknownStatus::Refused {
                kind: self.kind,
                reason: self.reason.clone(),
            },
        )
    }

    pub(crate) fn new(
        package: &crate::package::Package,
        refusal: &crate::package::SpecRefusal,
    ) -> Self {
        Self {
            package_name: package.name().to_string(),
            path: package.path().to_path_buf(),
            kind: refusal.kind(),
            reason: Message::of(refusal),
            claimants: Vec::new(),
        }
    }
}

/// Why selfie refused a whole package.
///
/// Converts to a label for an adapter, the variant's name in snake_case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum RefusalKind {
    /// The file carries top-level keys a package does not accept.
    UnknownTopLevelKeys,
    /// An environment mapping carries keys an environment does not accept.
    UnknownEnvironmentKeys,
    /// The file's top-level keys could not be read back, so an unrecognized one
    /// cannot be ruled out.
    UncheckedTopLevel,
    /// The spec declares no environment.
    NoEnvironments,
    /// Several spec files in one directory claim the package's name, so none of
    /// them is used.
    AmbiguousName,
}

/// A package a [`PackageEvent::PackagesRefused`] names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedPackage {
    /// The package's name.
    pub name: String,
    /// The spec file it was read from, or every file claiming the name for
    /// [`RefusalKind::AmbiguousName`].
    pub paths: Vec<std::path::PathBuf>,
}

/// A target `sync status` lists as drifted, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftedTarget {
    pub target: String,
    /// How its content stands against the last deploy. `None` when only the mode
    /// differs.
    pub drift_type: Option<DriftType>,
    /// How its mode differs from the one its entry names.
    pub mode: Option<ModeDifference>,
}

/// How an entry's target and source stand against what selfie last deployed
/// there.
///
/// [`Display`](fmt::Display) words it for a person: "repo changed". It
/// converts to a label for an adapter: `"repo_changed"`.
#[derive(Debug, Clone, PartialEq, Eq, strum::IntoStaticStr, strum::EnumIter)]
#[strum(serialize_all = "snake_case")]
pub enum DriftType {
    /// The source changed since the last deploy; the target did not.
    RepoChanged,
    /// The target changed since the last deploy; the source did not.
    TargetChanged,
    /// The source and the target both changed since the last deploy, and
    /// differ.
    BothChanged,
    /// The target exists and does not match its entry, and selfie has no record
    /// of deploying to it. Also what every entry with no record has while the
    /// records cannot be read or written.
    NotTracked,
    /// The target already matches its entry, and selfie has no record of
    /// deploying to it. Not drift: a deploy records it and leaves the file alone.
    MatchesNotRecorded,
    /// The entry has never been deployed: nothing is at its target, and selfie
    /// has no record of deploying to it. Counted apart from the entries that
    /// drifted.
    New,
}

impl std::fmt::Display for DriftType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DriftType::RepoChanged => write!(f, "repo changed"),
            DriftType::TargetChanged => write!(f, "target changed"),
            DriftType::BothChanged => write!(f, "both changed"),
            DriftType::NotTracked => write!(f, "not tracked"),
            DriftType::MatchesNotRecorded => write!(f, "matches, not recorded"),
            DriftType::New => write!(f, "new"),
        }
    }
}

/// A target's mode and the one its entry names, which differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeDifference {
    /// The mode the target had.
    pub found: FileMode,
    /// The mode the entry names.
    pub wanted: FileMode,
}

impl ModeDifference {
    /// The difference between `found` and `wanted`, or `None` when they are the same.
    #[must_use]
    pub fn between(found: FileMode, wanted: FileMode) -> Option<Self> {
        (found != wanted).then_some(Self { found, wanted })
    }

    /// The change as a step that gives no permission and one that takes none away.
    #[must_use]
    pub fn steps(self) -> ModeSteps {
        let kept = self.found.common(self.wanted);
        ModeSteps {
            removal: Self::between(self.found, kept),
            addition: Self::between(kept, self.wanted),
        }
    }
}

/// What a target's withheld permissions wait for.
///
/// Converts to a label for an adapter: `"conflict_resolved"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum PendingUntil {
    /// The target's conflict is resolved.
    ConflictResolved,
    /// A deploy gets the entry's content and settles it against the target's: the
    /// commands behind it failed, or a dry run did not run them.
    ContentSettled,
}

/// A change of mode in two steps, each `None` when it would change nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModeSteps {
    /// Takes permissions away and gives none.
    pub removal: Option<ModeDifference>,
    /// Follows the removal, giving permissions and taking none away.
    pub addition: Option<ModeDifference>,
}

/// A dotfile entry a run is about to walk, as its events will name it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedEntry {
    /// The source, as the entry's events will carry it.
    pub source: DotfileSource,
    /// The expanded target, as the entry's events will carry it.
    pub target: String,
}

/// How a dotfile's target differs from what selfie would write.
///
/// [`Display`](fmt::Display) renders it for any reader: the diff, masked and
/// bounded, or how many lines each side holds where the content may be a
/// credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictReport {
    /// A unified diff from the target to the repository file. Empty when the
    /// two sides decode to the same text, which two different binary files can.
    Diff(ConflictDiff),
    /// The conflict of a private entry that copies a repository file, whose content
    /// may be a credential. A consumer whose output goes beyond the user's own
    /// terminal should show the counts and not the diff.
    Private {
        /// What makes it private.
        because: PrivateBecause,
        /// The diff [`Diff`](Self::Diff) would hold.
        diff: PrivateDiff,
        /// Lines in the repository file.
        resolved_lines: usize,
        /// Lines in the target as it is.
        current_lines: usize,
    },
    /// A secret-bearing entry's conflict, which shows no content: only how many
    /// lines each side holds.
    Hidden {
        /// Lines in the content a deploy would write.
        resolved_lines: usize,
        /// Lines in the target as it is.
        current_lines: usize,
    },
}

/// The diff of an entry that is not private.
///
/// [`Display`](fmt::Display) replaces what stands before an `@`, which may be a
/// credential, with `***`, writes control characters as escapes, and cuts out the
/// middle of a long diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictDiff(String);

impl ConflictDiff {
    /// Hold `diff`, a unified diff.
    #[must_use]
    pub fn new(diff: String) -> Self {
        Self(diff)
    }

    /// The whole diff, nothing masked or cut, for the user's own terminal.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ConflictDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&crate::commands::BoundedText::of_diff(&self.0), f)
    }
}

/// The diff of a private entry.
///
/// [`Debug`] leaves the content out, and there is no `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct PrivateDiff(String);

impl PrivateDiff {
    /// Mark `diff` as a private entry's.
    #[must_use]
    pub fn new(diff: String) -> Self {
        Self(diff)
    }

    /// The whole diff, content included, for the user's own terminal.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for PrivateDiff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PrivateDiff(<hidden>)")
    }
}

impl fmt::Display for ConflictReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // One closure for every side, so they cannot pluralize differently. It can be
        // the only information a user gets before deciding whether to overwrite a
        // credential nothing recorded, so it should not read as though selfie cannot
        // count.
        let count = |n: usize| format!("{n} {}", crate::pluralize(n, "line", "lines"));
        match self {
            Self::Diff(diff) => fmt::Display::fmt(diff, f),
            Self::Private {
                because,
                diff: _,
                resolved_lines,
                current_lines,
            } => write!(
                f,
                "  target exists and differs from the repository file\n\n  \
                 repository file : {}\n  current target  : {}\n  \
                 (content hidden, since {})",
                count(*resolved_lines),
                count(*current_lines),
                because.clause(),
            ),
            // Says that nothing is kept, because every other overwrite selfie
            // performs does keep a copy. A user who has seen that line elsewhere
            // would otherwise assume this overwrite is recoverable too, and
            // accepting is the only way past a secret conflict. It does not name
            // the entry's source: every consumer is handed that separately.
            Self::Hidden {
                resolved_lines,
                current_lines,
            } => write!(
                f,
                "  target exists and differs from resolved output\n\n  \
                 resolved output : {}\n  current target  : {}\n  (content hidden)\n  \
                 no copy of the current target is kept",
                count(*resolved_lines),
                count(*current_lines),
            ),
        }
    }
}

/// Why a dotfile was left as it is.
///
/// [`Display`](fmt::Display) words the reason as a clause for a person. It
/// converts to a label for an adapter: `"up_to_date"`.
#[derive(Debug, Clone, PartialEq, Eq, strum::IntoStaticStr, strum::EnumDiscriminants)]
#[strum(serialize_all = "snake_case")]
#[strum_discriminants(derive(strum::EnumIter))]
pub enum SkipReason {
    /// The target holds what its source does, and selfie has a record of
    /// deploying it.
    UpToDate,
    /// The target already holds what would be written.
    InSync,
    /// A secret-bearing target already held what would be written; only its
    /// permissions were rewritten, to owner-only with the owner execute bit the
    /// entry carries.
    PermissionsTightened,
    /// The target already held what would be written, and only its mode differs from
    /// the one the entry names. The mode change is reported next.
    ModeOnly,
    /// A dry run: the repository file would have been written.
    DryRun,
    /// A dry run of a secret-bearing entry: nothing ran, so its content and
    /// whether it differs are unknown.
    SecretDryRun {
        /// How many commands the deploy would run.
        commands: usize,
        /// What the deploy would do about a symlink at the target.
        link: LinkAtTarget,
    },
    /// A secret-bearing entry `dotfiles drift` reports without checking, since
    /// checking would run its commands.
    Unverifiable,
}

/// Why selfie did not deploy or compare a dotfile entry: what it found, where,
/// and the sentence that says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// What selfie found. One state on disk is one condition, whichever check
    /// found it.
    pub condition: Condition,
    /// Where it was found.
    pub at: Location,
    /// The refusal as a sentence for a person, with its remedy where it has one.
    pub message: crate::parts::Message,
}

impl Refusal {
    /// A refusal for `condition` found `at`, worded by `message`.
    pub(crate) fn found(
        (condition, at): (Condition, Location),
        message: impl Into<crate::parts::Message>,
    ) -> Self {
        Self {
            condition,
            at,
            message: message.into(),
        }
    }
}

/// A condition under which selfie will not deploy or compare a dotfile entry.
///
/// Converts to a label for an adapter: `"not_a_directory"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr, strum::EnumIter)]
#[strum(serialize_all = "snake_case")]
pub enum Condition {
    /// Two or more of the package's entries deploy to one target here.
    Collision,
    /// The package file spells the entry wrongly: an unknown key, a wrong
    /// combination of keys, or a var name that cannot be substituted.
    InvalidEntry,
    /// The target is not one selfie deploys to: relative, or `~user/...`.
    TargetRule,
    /// The source or template lies outside the package directory.
    Escapes,
    /// A credential would be written into the repository that holds the specs.
    InRepository,
    /// A symlink is there.
    Symlink,
    /// A fifo, socket or device node is there, or behind a symlink there.
    Irregular,
    /// A directory is there.
    Directory,
    /// A component above the target is not a directory, so nothing can be
    /// written there.
    NotADirectory,
    /// Nothing is there.
    Absent,
    /// Something is there and could not be read.
    Unreadable,
    /// selfie could not find out what is there.
    Undetermined,
    /// An earlier command of the same program failed in this run, so this
    /// entry's commands were not run.
    EarlierProgramFailed,
}

/// An operation selfie ran on a dotfile entry that failed: what it was, the
/// error, and the sentence that says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// What selfie was doing.
    pub operation: EntryOperation,
    /// The error the operation returned, as a sentence fragment.
    pub error: crate::parts::Message,
    /// The failure as a sentence for a person, whole: it names the package, the
    /// target and the operation, and gives the remedy where there is one.
    pub message: crate::parts::Message,
}

/// A failed operation on a dotfile entry, before the entry is named.
/// [`EventSender::send_dotfile_failed`] names it and sends the [`Failure`].
#[derive(Debug, Clone)]
pub(crate) struct FailedOperation {
    operation: EntryOperation,
    error: crate::parts::Message,
    remedy: Option<crate::parts::Message>,
}

impl FailedOperation {
    /// A failure of `operation` with `error`, a sentence fragment.
    pub(crate) fn new(operation: EntryOperation, error: Parts<'_>) -> Self {
        Self {
            operation,
            error: error.into(),
            remedy: None,
        }
    }

    /// The same failure with `remedy`, one or more sentences, after the error.
    pub(crate) fn with_remedy(self, remedy: Parts<'_>) -> Self {
        Self {
            remedy: Some(remedy.into()),
            ..self
        }
    }

    /// The failure of the entry of `package` whose target the package file
    /// spells `spec_target`.
    pub(crate) fn of_entry(self, package: &str, spec_target: SpelledPath<'_>) -> Failure {
        // Named even where the error names the same path, so that a target reads
        // the same way however the package file spells it.
        let sentence = Parts::new()
            .text("'")
            .name(package)
            .text("' dotfile '")
            .path(spec_target)
            .text("'")
            .text(": ")
            .text(match self.operation {
                EntryOperation::Resolve => "Failed to resolve its content",
                EntryOperation::Backup => "Failed to keep a copy of it before overwriting it",
                EntryOperation::Write => "Failed to write",
                EntryOperation::PermissionFix => "Failed to set its mode",
            })
            .text(": ")
            .append(self.error.parts());
        let sentence = match &self.remedy {
            Some(remedy) => sentence.text(". ").append(remedy.parts()),
            None => sentence,
        };
        Failure {
            operation: self.operation,
            message: sentence.into(),
            error: self.error,
        }
    }
}

/// An operation selfie runs on a dotfile entry, which can fail.
///
/// Converts to a label for an adapter: `"permission_fix"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr, strum::EnumIter)]
#[strum(serialize_all = "snake_case")]
pub enum EntryOperation {
    /// Running the commands that produce a secret-bearing entry's content.
    Resolve,
    /// Keeping a copy of the target before overwriting it.
    Backup,
    /// Writing the target.
    Write,
    /// Giving a target the mode its entry names, or narrowing an in-sync
    /// secret-bearing target's to owner-only.
    PermissionFix,
}

/// Where selfie found a [`Condition`].
///
/// Converts to a label for an adapter: `"above_target"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr, strum::EnumIter)]
#[strum(serialize_all = "snake_case")]
pub enum Location {
    /// The entry as the package file spells it.
    Entry,
    /// The repository file a repository-file entry copies.
    Source,
    /// The template a template entry renders.
    Template,
    /// The target.
    Target,
    /// A directory above the target.
    AboveTarget,
}

/// Whether a symlink is at a secret-bearing entry's target, which its deploy
/// would replace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkAtTarget {
    /// No symlink is at the target.
    NoLink,
    /// A symlink is at the target, and this is its destination as the link
    /// spells it.
    To(std::path::PathBuf),
    /// A symlink whose destination could not be read.
    DestinationUnknown,
}

impl Composed for SkipReason {
    fn parts(&self) -> Parts<'_> {
        match self {
            Self::UpToDate => Parts::new().text("already up to date"),
            Self::InSync => Parts::new().text("already in sync"),
            Self::ModeOnly => Parts::new().text("content already up to date"),
            Self::PermissionsTightened => {
                Parts::new().text("already in sync (permissions set to owner-only)")
            }
            Self::DryRun => Parts::new().text("dry run"),
            Self::SecretDryRun {
                commands,
                link: LinkAtTarget::NoLink,
            } => Parts::new()
                .text("dry run: would run ")
                .word(commands)
                .text(" command(s); content not resolved, so no comparison is possible"),
            Self::SecretDryRun { commands, link } => {
                let destination = match link {
                    LinkAtTarget::To(path) => {
                        Parts::new().text(" to '").path(path.as_path()).text("'")
                    }
                    LinkAtTarget::NoLink | LinkAtTarget::DestinationUnknown => Parts::new(),
                };
                Parts::new()
                    .text("dry run: would run ")
                    .word(commands)
                    .text(" command(s), then replace the symlink")
                    .append(destination)
                    .text(" with a regular file readable only by you")
            }
            Self::Unverifiable => {
                Parts::new().text("provider-sourced (not verifiable without resolving)")
            }
        }
    }
}

crate::parts::display_from_parts!(SkipReason);

/// Carries one package refused whole, before refusals are grouped by reason.
pub(crate) struct PackageRefusal {
    pub(crate) kind: RefusalKind,
    pub(crate) reason: Message,
    pub(crate) package: RefusedPackage,
}

impl From<&RefusedSpec> for PackageRefusal {
    fn from(spec: &RefusedSpec) -> Self {
        Self {
            kind: spec.kind,
            reason: spec.reason.clone(),
            package: RefusedPackage {
                name: spec.package_name.clone(),
                paths: vec![spec.path.clone()],
            },
        }
    }
}

/// `refusals` grouped by kind and reason, in the order each pair first appears,
/// with each group's packages in the order they came. Two reasons with the same
/// words are one reason, and the group keeps the first one's parts.
// Compared by words, not by `Message`'s equality, which also compares each
// part's kind: two producers wording one reason with different parts would
// otherwise split a group, and deploy would say the same reason twice.
fn group_refusals(
    refusals: impl IntoIterator<Item = PackageRefusal>,
) -> Vec<(RefusalKind, Message, Vec<RefusedPackage>)> {
    // Each group keeps its reason's words beside the reason, so each refusal's
    // words are rendered once.
    let mut groups: Vec<(RefusalKind, String, Message, Vec<RefusedPackage>)> = Vec::new();
    for refusal in refusals {
        let words = refusal.reason.to_string();
        match groups
            .iter_mut()
            .find(|(kind, key, _, _)| *kind == refusal.kind && *key == words)
        {
            Some((_, _, _, packages)) => packages.push(refusal.package),
            None => groups.push((refusal.kind, words, refusal.reason, vec![refusal.package])),
        }
    }
    groups
        .into_iter()
        .map(|(kind, _, reason, packages)| (kind, reason, packages))
        .collect()
}

/// Structured data for check results
#[derive(Debug, Clone)]
pub struct CheckResultData {
    pub package_name: String,
    pub environment: String,
    pub check_command: Option<String>,
    pub result: CheckResult,
}

/// Result of a check operation
///
/// A check's `stdout` and `stderr` are each bounded as [`BoundedText`] bounds
/// text, and a stream that held only whitespace is empty.
///
/// [`BoundedText`]: crate::commands::BoundedText
#[derive(Debug, Clone)]
pub enum CheckResult {
    /// The check ran and said the package is installed.
    Success {
        stdout: crate::commands::BoundedText,
        stderr: crate::commands::BoundedText,
    },
    /// The check ran and said the package is not installed.
    Failed {
        stdout: crate::commands::BoundedText,
        stderr: crate::commands::BoundedText,
        exit_code: Option<i32>,
    },
    /// The package declares no check command here.
    NoCheckCommand,
    /// The check gave no answer, for the reason carried.
    CouldNotRun(CheckFailure),
}

/// Why a check or installed-by command gave no answer.
///
/// [`Display`](fmt::Display) words it for a person. [`kind`](Self::kind) is
/// its label, the variant's name in snake_case.
#[derive(Debug, Clone, strum::IntoStaticStr, strum::VariantNames)]
#[strum(serialize_all = "snake_case")]
pub enum CheckFailure {
    /// The run was canceled while the check ran.
    Canceled {
        /// The error's sentence, naming the command as a part of its own.
        message: Message,
    },
    /// selfie could not start the check, or could not attach to its output
    /// once it had, so the check may not have run at all.
    CouldNotStart {
        /// The error's sentence, naming the command as a part of its own.
        message: Message,
    },
    /// The directory the check was to run in could not be entered. No part of
    /// the check ran.
    WorkingDirectoryUnusable(crate::commands::runner::UnusableDirectory),
    /// The check ran past `command_timeout` and was stopped.
    TimedOut(TimedOut),
    /// The command asked for input on its terminal, such as a password, and the
    /// run could not answer it, so it was ended.
    InputRequired {
        /// The error's sentence, naming the command and what it asked.
        message: Message,
    },
    /// The check started, and selfie could not read its result to the end:
    /// its output, or its exit status.
    ResultUnreadable {
        /// The error's sentence, naming the command as a part of its own.
        message: Message,
    },
    /// selfie failed while running the check, which is a bug in selfie and not
    /// in the check command.
    Internal(CheckFault),
}

/// What went wrong inside selfie while it ran a check.
// It holds no text, so a panic's own words, which may quote a package or its
// command, cannot reach a sentence through it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckFault {
    /// The task running the check panicked.
    TaskPanicked,
    /// The task running the check was canceled before it answered.
    TaskCanceled,
    /// A check with no command reached the code that reports a check's result.
    NoCheckCommand,
}

impl CheckFault {
    fn words(self) -> &'static str {
        match self {
            Self::TaskPanicked => "the task running the check panicked",
            Self::TaskCanceled => "the task running the check was canceled",
            Self::NoCheckCommand => "the package has no check command",
        }
    }
}

impl CheckFailure {
    /// The label for this failure, such as `"could_not_start"`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        self.into()
    }
}

crate::parts::display_from_parts!(CheckFailure);

impl Composed for CheckFailure {
    fn parts(&self) -> Parts<'_> {
        match self {
            Self::Canceled { message }
            | Self::InputRequired { message }
            | Self::CouldNotStart { message }
            | Self::ResultUnreadable { message } => message.parts(),
            Self::WorkingDirectoryUnusable(unusable) => unusable.parts(),
            Self::TimedOut(timed_out) => timed_out.parts(),
            Self::Internal(fault) => Parts::new()
                .text(
                    "selfie failed while running the check, which is a bug in selfie and not in \
                     the check command: ",
                )
                .text(fault.words()),
        }
    }
}

impl From<&CheckFailure> for OperationFailure {
    fn from(failure: &CheckFailure) -> Self {
        match failure {
            CheckFailure::TimedOut(timed_out) => {
                OperationFailure::CommandError(CommandFailure::TimedOut(timed_out.clone()))
            }
            CheckFailure::WorkingDirectoryUnusable(unusable) => OperationFailure::CommandError(
                CommandFailure::WorkingDirectoryUnusable(unusable.clone()),
            ),
            // Each of these sentences names the command already.
            CheckFailure::Canceled { .. }
            | CheckFailure::InputRequired { .. }
            | CheckFailure::CouldNotStart { .. }
            | CheckFailure::ResultUnreadable { .. }
            | CheckFailure::Internal(_) => OperationFailure::Check(failure.clone()),
        }
    }
}

impl From<&crate::commands::runner::CommandError> for CheckFailure {
    fn from(err: &crate::commands::runner::CommandError) -> Self {
        use crate::commands::runner::CommandError;

        // Every variant is listed, with no `_` arm, so a new `CommandError` is a
        // compile error here and not a silent relabeling. The messages are the
        // error's `Display`, and a variant whose `Display` carried command output
        // would leak it to every adapter, operation failures included. Each one
        // names the command and otherwise only text selfie chose: an `io::Error`,
        // the stream that failed, or the program that would not start. Check that
        // before extending.
        match err {
            CommandError::Canceled { .. } => Self::Canceled {
                message: Message::of(err),
            },
            CommandError::SpawnFailed { .. }
            | CommandError::StdoutSpawn { .. }
            | CommandError::StderrSpawn { .. } => Self::CouldNotStart {
                message: Message::of(err),
            },
            CommandError::WorkingDirectoryUnusable(unusable) => {
                Self::WorkingDirectoryUnusable(unusable.clone())
            }
            CommandError::Timeout {
                command,
                timeout,
                limit,
                ..
            } => Self::TimedOut(TimedOut::new(command.clone(), *timeout, *limit)),
            CommandError::InputRequired { .. } => Self::InputRequired {
                message: Message::of(err),
            },
            CommandError::OutputReadFailed { .. }
            | CommandError::ContentMarkersAbsent { .. }
            | CommandError::IoError { .. } => Self::ResultUnreadable {
                message: Message::of(err),
            },
        }
    }
}

/// What a check that ran found.
///
/// Carries no stdout, since a check command may print a credential. The full
/// output travels only in [`PackageEvent::CheckResultCompleted`].
#[derive(Debug, Clone)]
pub enum CheckVerdict {
    /// The check command succeeded.
    Installed,
    /// The check command ran and exited non-zero.
    NotInstalled {
        command: String,
        exit_code: Option<i32>,
        stderr: crate::commands::BoundedText,
    },
}

crate::parts::display_from_parts!(CheckVerdict);

impl Composed for CheckVerdict {
    fn parts(&self) -> Parts<'_> {
        match self {
            CheckVerdict::Installed => Parts::new().text("successfully"),
            CheckVerdict::NotInstalled { exit_code, .. } => Parts::new()
                .text("and found it not installed")
                .append(exit_note(*exit_code)),
        }
    }
}

/// Structured data for installed-by results
#[derive(Debug, Clone)]
pub struct InstalledByResultData {
    pub package_name: String,
    pub environment: String,
    pub installed_by_command: Option<String>,
    pub result: InstalledByResult,
}

/// What a package's installed-by command found
#[derive(Debug, Clone)]
pub enum InstalledByResult {
    /// Every installer the installed-by command printed is expected.
    /// `installed_by` holds its lines.
    Clean {
        installed_by: Vec<crate::commands::RedactedText>,
    },
    Conflicts {
        installed_by: Vec<crate::commands::RedactedText>,
        expected: Vec<String>,
    },
    NotInstalled,
    NoInstalledByCommand,
    /// The check failed, for the reason carried.
    Error(InstalledByError),
    /// The installed-by command gave no answer, for a reason selfie names.
    CouldNotRun(CheckFailure),
    /// The spec configures nothing for the current environment, so there was
    /// no installed-by command to run. The message names the environment and the
    /// package.
    Unconfigured(Message),
}

impl InstalledByResult {
    /// What the check found, in the words its summary uses, such as "clean" or
    /// "with conflicts". It names none of the values the result holds.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Clean { .. } => "clean",
            Self::Conflicts { .. } => "with conflicts",
            Self::NotInstalled => "not installed",
            Self::NoInstalledByCommand => "no installed-by command defined",
            Self::Error(_) | Self::CouldNotRun(_) | Self::Unconfigured(_) => "with errors",
        }
    }

    /// Whether `installer` is one of `expected`, ignoring ASCII case: an
    /// installed-by check finding any other installer has a conflict.
    #[must_use]
    pub fn is_expected_installer(installer: &str, expected: &[String]) -> bool {
        expected
            .iter()
            .any(|expected| installer.eq_ignore_ascii_case(expected))
    }
}

/// Why an installed-by check failed.
///
/// [`Display`](fmt::Display) words it for a person.
// No variant holds a `String`: what a command printed is a `BoundedText`, so it
// is redacted and then bounded before it can reach an event.
#[derive(Debug, Clone)]
pub enum InstalledByError {
    /// The installed-by command ended with a failure status.
    CommandFailed {
        /// `None` when a signal ended the command.
        exit_code: Option<i32>,
        /// What the command wrote to its stderr.
        stderr: crate::commands::BoundedText,
    },
    /// The package's spec could not be loaded, so no installed-by command ran.
    PackageNotLoaded,
}

crate::parts::display_from_parts!(InstalledByError);

impl Composed for InstalledByError {
    fn parts(&self) -> Parts<'_> {
        match self {
            Self::CommandFailed { exit_code, stderr } => {
                let failed = Parts::new().text("Installed-by command failed");
                let failed = match exit_code {
                    Some(code) => failed.text(" (exit code ").word(code).text(")"),
                    None => failed,
                };
                // A colon with nothing after it would end the line in a blank. A
                // stderr past the bound counts as output even when both ends it
                // keeps are blank: what was cut from between them is not known to
                // be blank, and the marker is what says it is missing.
                if selfie_escape::shows_nothing(stderr.as_str()) {
                    failed
                } else {
                    failed.text(": ").output(stderr)
                }
            }
            Self::PackageNotLoaded => Parts::new().text("Failed to load package"),
        }
    }
}

/// Whether selfie uses a validated spec file for the name it claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecUse {
    /// Every command uses it.
    Used,
    /// No command uses it: it is in the dotfiles directory, and a package spec
    /// that could not be loaded claims its name.
    SetAside,
}

/// Structured data for validation results
#[derive(Debug, Clone)]
pub struct ValidationResultData {
    pub package_name: String,
    /// The spec file validated. Two results can share a name, and never a file.
    pub path: std::path::PathBuf,
    /// Whether selfie uses the file for its name.
    pub spec_use: SpecUse,
    pub environment: String,
    /// How this spec's validation scored: failed with errors, found warnings,
    /// or clean. A notice alone leaves it clean.
    pub outcome: Outcome,
    pub issues: Vec<ValidationIssueData>,
}

/// Individual validation issue
#[derive(Debug, Clone)]
pub struct ValidationIssueData {
    pub category: crate::validation::ValidationErrorCategory,
    pub field: String,
    /// What the issue says, as parts a consumer can show by kind.
    pub message: crate::validation::IssueMessage,
    pub level: crate::validation::ValidationLevel,
    pub suggestion: Option<String>,
    /// Where in the file the issue is, when the file says.
    pub location: Option<crate::yaml::SourceLocation>,
}

impl From<&crate::validation::ValidationIssue> for ValidationIssueData {
    fn from(issue: &crate::validation::ValidationIssue) -> Self {
        Self {
            category: issue.category(),
            field: issue.field().to_string(),
            message: issue.wording().clone(),
            level: issue.level(),
            suggestion: issue.suggestion().map(std::string::ToString::to_string),
            location: issue.location(),
        }
    }
}

/// Log levels for the `EventSender` log method
#[derive(Debug, Clone, Copy)]
pub enum LogLevel {
    Trace,
    Debug,
}

/// A piece of a command's output, tagged with the pipe it came from.
#[derive(Debug, Clone, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum ConsoleOutput {
    Stdout(String),
    Stderr(String),
}

impl ConsoleOutput {
    /// The output's text, whichever pipe it came from.
    #[must_use]
    pub fn text(&self) -> &str {
        match self {
            Self::Stdout(text) | Self::Stderr(text) => text,
        }
    }
}

/// Structured update fields for modifying a package
#[derive(Debug, Clone, Default)]
pub struct PackageUpdateFields {
    /// Top-level: update package description
    pub description: Option<String>,
    /// Top-level: update package homepage
    pub homepage: Option<String>,
    /// Environment-scoped: update install command (requires environment).
    /// `Option<String>` because install is a required field — it can be replaced but not removed.
    pub install: Option<String>,
    /// Environment-scoped: update check command (requires environment).
    /// `Option<Option<String>>`: None=unchanged, Some(None)=remove, Some(Some(val))=set.
    pub check: Option<Option<String>>,
    /// Environment-scoped: update installed-by command (requires environment).
    /// `Option<Option<String>>`: None=unchanged, Some(None)=remove, Some(Some(val))=set.
    pub installed_by: Option<Option<String>>,
    /// Environment-scoped: update dependencies (requires environment)
    pub dependencies: Option<Vec<String>>,
    /// Environment-scoped: update recommends (requires environment)
    pub recommends: Option<Vec<String>>,
    /// Target environment for environment-scoped fields
    pub environment: Option<String>,
    /// Add a new environment configuration
    pub add_environment: Option<AddEnvironment>,
    /// Remove an environment configuration
    pub remove_environment: Option<String>,
}

/// Configuration for adding a new environment
#[derive(Debug, Clone)]
pub struct AddEnvironment {
    pub name: String,
    pub install: String,
    pub check: Option<String>,
    pub installed_by: Option<String>,
    pub dependencies: Vec<String>,
    pub recommends: Vec<String>,
}

// The words of a warning event, whichever of the two warning events `event` is,
// or `None` for any other event. Test-common links its own copy of selfie, so its
// `PackageEvent` is a different type inside this crate, and the crate's own tests
// need this copy. Keep it in step with `test_common::warning_text`, in
// test-common/src/events.rs.
#[cfg(test)]
pub(crate) fn warning_text(event: &PackageEvent) -> Option<String> {
    match event {
        PackageEvent::Warning { warning, .. } => Some(warning.to_string()),
        _ => None,
    }
}

// The values a warning event names as parts, or `None` for any other event.
#[cfg(test)]
pub(crate) fn warning_values(event: &PackageEvent) -> Option<Vec<String>> {
    match event {
        PackageEvent::Warning { warning, .. } => Some(crate::parts::values_of(
            &crate::parts::Message::from(warning.parts()),
        )),
        _ => None,
    }
}

// One of each way a check can give no answer, in declaration order, for the
// tests that table them.
#[cfg(test)]
pub(crate) fn every_check_failure() -> [CheckFailure; 6] {
    [
        CheckFailure::TimedOut(TimedOut::new(
            "c",
            std::time::Duration::from_secs(1),
            crate::commands::runner::TimeLimit::Total,
        )),
        CheckFailure::CouldNotStart {
            message: crate::parts::Parts::new().text("m").into(),
        },
        CheckFailure::WorkingDirectoryUnusable(crate::commands::runner::UnusableDirectory::new(
            "c",
            "/nowhere",
            std::sync::Arc::new(std::io::Error::other("gone")),
        )),
        CheckFailure::ResultUnreadable {
            message: crate::parts::Parts::new().text("m").into(),
        },
        CheckFailure::Canceled {
            message: crate::parts::Parts::new().text("m").into(),
        },
        CheckFailure::Internal(CheckFault::TaskPanicked),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    // Only the two codes the shell reserves for a command it could not run
    // name a diagnosis. Their neighbors, a signal's 128 and up, and a check
    // with no code name none.
    #[test]
    fn only_the_shells_reserved_exit_codes_name_a_diagnosis() {
        let cases = [
            (Some(127), Some(ShellDiagnosis::CommandNotFound)),
            (Some(126), Some(ShellDiagnosis::CommandNotExecutable)),
            (Some(125), None),
            (Some(128), None),
            (Some(137), None),
            (Some(2), None),
            (Some(1), None),
            (Some(0), None),
            (Some(-1), None),
            (None, None),
        ];
        for (code, expected) in cases {
            assert_eq!(ShellDiagnosis::of_exit_code(code), expected, "{code:?}");
        }
    }

    #[test]
    fn a_shell_diagnosis_names_its_cause_and_code() {
        assert_eq!(
            ShellDiagnosis::CommandNotFound.to_string(),
            "command not found, exit code 127"
        );
        assert_eq!(
            ShellDiagnosis::CommandNotExecutable.to_string(),
            "command not executable, exit code 126"
        );
    }

    // A check that said not installed keeps its exit code as a status, and a
    // check that ended on a signal keeps none.
    #[test]
    fn a_not_installed_status_keeps_the_checks_exit_code() {
        for code in [Some(127), Some(126), Some(1), None] {
            let result = CheckResult::Failed {
                stdout: crate::commands::BoundedText::bound(b""),
                stderr: crate::commands::BoundedText::bound(b""),
                exit_code: code,
            };
            let status = EnvironmentStatus::from(&result);
            assert!(
                matches!(status, EnvironmentStatus::NotInstalled { exit_code } if exit_code == code),
                "{code:?}: {status:?}"
            );
        }
    }

    // `package check` words its verdict with the same diagnosis a listing row
    // shows, and an ordinary code as the code alone.
    #[test]
    fn a_not_installed_verdict_names_the_shells_diagnosis() {
        let verdict = |exit_code| {
            CheckVerdict::NotInstalled {
                command: "c".to_string(),
                exit_code,
                stderr: crate::commands::BoundedText::bound(b""),
            }
            .to_string()
        };
        assert_eq!(
            verdict(Some(127)),
            "and found it not installed (command not found, exit code 127)"
        );
        assert_eq!(
            verdict(Some(126)),
            "and found it not installed (command not executable, exit code 126)"
        );
        assert_eq!(verdict(Some(1)), "and found it not installed (exit code 1)");
        assert_eq!(verdict(None), "and found it not installed");
    }

    // A secret dry run names the link it would replace as a path part, never
    // as words of its sentence: the fixture destination holds U+200B, which
    // `values_of` refuses in a text part. The words around it stay the same.
    #[test]
    fn a_secret_dry_run_names_its_link_destination_as_a_path() {
        let reason = SkipReason::SecretDryRun {
            commands: 2,
            link: LinkAtTarget::To("/x/de\u{200b}st".into()),
        };
        assert_eq!(
            crate::parts::values_of(&Message::of(&reason)),
            ["/x/de\u{200b}st"]
        );
        assert_eq!(
            reason.to_string(),
            "dry run: would run 2 command(s), then replace the symlink to '/x/de\u{200b}st' \
             with a regular file readable only by you"
        );
    }

    // A dotfiles directory that could not be listed does not hide a `name:`
    // field the packages already answer with.
    #[test]
    fn a_maybe_elsewhere_failure_carries_the_name_field_hint() {
        let failure = OperationFailure::NoSuchPackage {
            name: "neovim".to_string(),
            reason: NoSuchPackageReason::MaybeInUnlistableDirectory,
            declared_by: vec![crate::package::port::NameDeclaration {
                path: "/repo/packages/nvim.yml".into(),
                name: "neovim".to_string(),
            }],
        };

        assert_eq!(
            failure.to_string(),
            "No package named 'neovim' was found. packages/nvim.yml declares `name: neovim`; a \
             package is named by its file, so use 'nvim'. A dotfiles directory could not be \
             listed, so it may be there."
        );
    }

    // A package seen first unanswered and then as an error keeps the error, so
    // the status fails rather than reading as a finding.
    #[test]
    fn a_package_seen_twice_keeps_its_most_severe_gap() {
        let gap = |name: &str, reason: UnknownStatus| {
            EnvironmentStatus::Unknown(reason).gap(name).unwrap()
        };
        let unanswered = UnknownStatus::CheckFailed(CheckFailure::CouldNotStart {
            message: crate::parts::Parts::new().text("no shell").into(),
        });
        let error = UnknownStatus::Error(
            crate::package::port::PackageError::PackagePathOccupied {
                name: "dep".to_string(),
                file_path: "/p/dep.yml".into(),
            }
            .into(),
        );

        let gaps = Gap::one_per_package(vec![
            gap("dep", unanswered.clone()),
            gap("pkg", unanswered),
            gap("dep", error),
        ]);

        let named: Vec<(&str, Coverage)> = gaps
            .iter()
            .map(|gap| (gap.package_name(), gap.coverage()))
            .collect();
        assert_eq!(
            named,
            [("dep", Coverage::Error), ("pkg", Coverage::Unanswered)]
        );
        let success = OperationSuccess::package_status_checked(
            "pkg".into(),
            "test".into(),
            gaps,
            (1, 1).into(),
        );
        assert_eq!(success.outcome(), Outcome::Failed);
    }

    // Every reason a status can carry, and every way a check can give no
    // answer, has exactly one coverage, and only an answered reason leaves no
    // gap. The install table's unconfirmed rows rely on this: a timed-out check
    // and an unreadable result are unanswered, so each gives a gap.
    #[test]
    fn every_reason_has_one_coverage() {
        use crate::package::port::{PackageError, PackageRepoError};

        let not_found = PackageRepoError::from(PackageError::PackageNotFound {
            name: "p".to_string(),
            packages_path: "/packages".into(),
            files_examined: 0,
            search_patterns: Vec::new(),
            declared_by: Vec::new(),
        })
        .into_lookup_failure()
        .expect("a lookup returns this error");
        let cases = [
            (UnknownStatus::NoCheckCommand, Coverage::Answered),
            (UnknownStatus::NotInEnvironment, Coverage::Answered),
            (UnknownStatus::LookupFailed(not_found), Coverage::Unanswered),
            (
                UnknownStatus::Refused {
                    kind: RefusalKind::UnknownTopLevelKeys,
                    reason: Parts::new().text("r").into(),
                },
                Coverage::Unanswered,
            ),
            (
                UnknownStatus::Error(PackageRepoError::IoError(std::sync::Arc::new(
                    std::io::Error::other("e"),
                ))),
                Coverage::Error,
            ),
            (
                UnknownStatus::InstallerUnknown(CheckFailure::ResultUnreadable {
                    message: Parts::new().text("r").into(),
                }),
                Coverage::Unanswered,
            ),
        ];
        // In `every_check_failure`'s order.
        let check_coverage = [
            Coverage::Unanswered,
            Coverage::Unanswered,
            Coverage::Unanswered,
            Coverage::Unanswered,
            Coverage::Unanswered,
            Coverage::Error,
        ];
        let checks = every_check_failure()
            .into_iter()
            .map(UnknownStatus::CheckFailed)
            .zip(check_coverage);

        for (reason, expected) in cases.into_iter().chain(checks) {
            assert_eq!(reason.coverage(), expected, "{reason:?}");
            let status = EnvironmentStatus::Unknown(reason);
            let gap = status.gap("p");
            assert_eq!(gap.is_none(), expected == Coverage::Answered, "{status:?}");
            if let Some(gap) = gap {
                assert_eq!(gap.package_name(), "p");
                assert_eq!(gap.coverage(), expected);
            }
        }
        for status in [
            EnvironmentStatus::Installed,
            EnvironmentStatus::NotInstalled {
                exit_code: Some(127),
            },
        ] {
            assert!(status.gap("p").is_none());
        }
    }

    // Each check failure whole, built as a check builds it from the runner's
    // error, and as an operation failure words it, with its message in the same
    // words. Each command holds U+200B.
    #[test]
    fn a_check_failures_words_are_pinned() {
        use crate::commands::runner::{CommandError, OutputStream, UnusableDirectory};
        use std::sync::Arc;
        use std::time::Duration;

        let command = || "c #\u{200B}".to_string();
        let wd = || std::path::PathBuf::from("/w\u{200B}d");
        let cause = || Arc::new(std::io::Error::other("the cause"));
        let timed_out = "`c #\u{200B}` timed out after 1 second, the limit `command_timeout` sets";
        let unusable = "Cannot run 'c #\u{200B}' in /w\u{200B}d: the cause";
        let cases: Vec<(CommandError, String, String)> = vec![
            (
                CommandError::Canceled {
                    command: command(),
                    working_directory: wd(),
                },
                "Command canceled: c #\u{200B}".to_string(),
                "Command canceled: c #\u{200B}".to_string(),
            ),
            (
                CommandError::SpawnFailed {
                    command: command(),
                    program: "/bin/s\u{200B}h".to_string(),
                    working_directory: wd(),
                    cause: cause(),
                },
                "Could not start '/bin/s\u{200B}h' to run 'c #\u{200B}': the cause".to_string(),
                "Could not start '/bin/s\u{200B}h' to run 'c #\u{200B}': the cause".to_string(),
            ),
            (
                CommandError::StdoutSpawn { command: command() },
                "Failed spawning stdout during command: c #\u{200B}".to_string(),
                "Failed spawning stdout during command: c #\u{200B}".to_string(),
            ),
            (
                CommandError::StderrSpawn { command: command() },
                "Failed spawning stderr during command: c #\u{200B}".to_string(),
                "Failed spawning stderr during command: c #\u{200B}".to_string(),
            ),
            (
                CommandError::OutputReadFailed {
                    command: command(),
                    working_directory: wd(),
                    stream: OutputStream::Stdout,
                    cause: cause(),
                },
                "Failed reading stdout of command 'c #\u{200B}': the cause".to_string(),
                "Failed reading stdout of command 'c #\u{200B}': the cause".to_string(),
            ),
            (
                CommandError::ContentMarkersAbsent {
                    command: command(),
                    working_directory: wd(),
                },
                "Could not separate the output of command 'c #\u{200B}' from the shell's"
                    .to_string(),
                "Could not separate the output of command 'c #\u{200B}' from the shell's"
                    .to_string(),
            ),
            (
                CommandError::IoError {
                    command: command(),
                    working_directory: wd(),
                    cause: cause(),
                },
                "IO Error executing command 'c #\u{200B}': the cause".to_string(),
                "IO Error executing command 'c #\u{200B}': the cause".to_string(),
            ),
            (
                CommandError::Timeout {
                    command: command(),
                    timeout: Duration::from_secs(1),
                    limit: crate::commands::runner::TimeLimit::Total,
                    working_directory: wd(),
                },
                timed_out.to_string(),
                format!("Command error: {timed_out}"),
            ),
            (
                CommandError::WorkingDirectoryUnusable(UnusableDirectory::new(
                    command(),
                    wd(),
                    cause(),
                )),
                unusable.to_string(),
                unusable.to_string(),
            ),
        ];
        for (error, check_words, failure_words) in cases {
            let check = CheckFailure::from(&error);
            assert_eq!(check.to_string(), check_words, "{error:?}");
            assert_eq!(
                UnknownStatus::CheckFailed(check.clone()).to_string(),
                check_words
            );
            let failure = OperationFailure::from(&check);
            assert_eq!(failure.to_string(), failure_words, "{error:?}");
            assert_eq!(failure.message().to_string(), failure_words, "{error:?}");
        }

        for (fault, words) in [
            (
                CheckFault::TaskPanicked,
                "the task running the check panicked",
            ),
            (
                CheckFault::TaskCanceled,
                "the task running the check was canceled",
            ),
            (
                CheckFault::NoCheckCommand,
                "the package has no check command",
            ),
        ] {
            assert_eq!(
                CheckFailure::Internal(fault).to_string(),
                format!(
                    "selfie failed while running the check, which is a bug in selfie and not in \
                     the check command: {words}"
                )
            );
        }
    }

    // A check failure names the spec's command as a spec command, and the
    // program that would not start as a path, whichever runner error it came
    // from.
    #[test]
    fn a_check_failures_values_are_parts() {
        use crate::commands::runner::CommandError;
        use crate::parts::Part;

        let failure = CheckFailure::from(&CommandError::SpawnFailed {
            command: "c\u{200B}md".to_string(),
            program: "/bin/s\u{200B}h".to_string(),
            working_directory: "/w".into(),
            cause: std::sync::Arc::new(std::io::Error::other("the cause")),
        });
        let kinds: Vec<(&str, String)> = failure
            .parts()
            .into_iter()
            .filter_map(|part| match part {
                Part::SpecCommand(command) => Some(("spec command", command.as_str().into())),
                Part::Path(path) => Some(("path", path.display().to_string())),
                Part::Name(name) => Some(("name", name.to_string())),
                Part::Text(_) | Part::Command(_) | Part::Foreign(_) | Part::Output(_) => None,
            })
            .collect();
        assert_eq!(
            kinds,
            [
                ("path", "/bin/s\u{200B}h".to_string()),
                ("spec command", "c\u{200B}md".to_string())
            ]
        );
        assert_eq!(
            crate::parts::values_of(&UnknownStatus::CheckFailed(failure).parts().into()),
            ["/bin/s\u{200B}h", "c\u{200B}md"]
        );
    }

    // A check whose program would not start names the program, the command and
    // the cause, any of which can be long. They split one diagnostic's bound,
    // each cut to the same number of bytes at both ends of its share with one
    // marker, and the cut program names no file, so it is a name.
    #[test]
    fn a_check_that_could_not_start_stays_within_the_bound() {
        use crate::commands::runner::{CommandError, MAX_BOUNDED_BYTES};
        use crate::parts::Part;

        let command = format!("chead{}ctail", "c".repeat(3000));
        let program = format!("/phead{}ptail", "p".repeat(3000));
        let cause = format!("ehead{}etail", "e".repeat(3000));
        let failure = CheckFailure::from(&CommandError::SpawnFailed {
            command: command.clone(),
            program: program.clone(),
            working_directory: "/w".into(),
            cause: std::sync::Arc::new(std::io::Error::other(cause.clone())),
        });

        // All three are longer than a third of the bound, so each gets a third.
        let end = MAX_BOUNDED_BYTES / 3 / 2;
        let cut = |value: &str| {
            format!(
                "{}… ({} bytes elided) …{}",
                &value[..end],
                value.len() - 2 * end,
                &value[value.len() - end..]
            )
        };
        assert_eq!(
            failure.to_string(),
            format!(
                "Could not start '{}' to run '{}': {}",
                cut(&program),
                cut(&command),
                cut(&cause)
            )
        );
        assert!(
            failure
                .parts()
                .into_iter()
                .all(|part| !matches!(part, Part::Path(_))),
            "{failure:?}"
        );
    }

    // Each operation failure that words its own fields, whole, so a change to
    // how it is built cannot change its words.
    #[test]
    fn an_operation_failures_own_words_are_pinned() {
        use std::path::PathBuf;

        let installed =
            |required_by: Option<&str>, exit_code| OperationFailure::NotInstalledAfterInstall {
                package_name: "p".to_string(),
                check_command: "c".to_string(),
                exit_code,
                required_by: required_by.map(str::to_string),
                stdout: crate::commands::BoundedText::bound(b""),
                stderr: crate::commands::BoundedText::bound(b""),
            };
        let missing = |reason| OperationFailure::NoSuchPackage {
            name: "p".to_string(),
            reason,
            declared_by: Vec::new(),
        };
        let uncreatable = |reason| OperationFailure::Uncreatable {
            package_name: "p".to_string(),
            reason,
        };
        let invalid = |action| OperationFailure::InvalidSpec {
            action,
            package_name: "p".to_string(),
            issues: Vec::new(),
        };
        let invalid_name = format!(
            "Refusing to create 'p': it is not a valid spec name. Rename it: {}.",
            crate::package::SPEC_NAME_RULE
        );
        let cases: Vec<(OperationFailure, &str)> = vec![
            (
                OperationFailure::UnreadableSpec {
                    package_name: "p".to_string(),
                    reason: Parts::new().text("r").into(),
                },
                "Cannot use package `p`: r",
            ),
            (
                invalid(SpecWrite::Create),
                "Refusing to create 'p': it would not pass spec validate (0 errors), so nothing \
                 was written",
            ),
            (
                invalid(SpecWrite::Update),
                "Refusing to update 'p': the updated spec would not pass validation (0 errors), \
                 so nothing was written",
            ),
            (uncreatable(Uncreatable::InvalidName), &invalid_name),
            (
                uncreatable(Uncreatable::OutsidePackageDirectory {
                    path: PathBuf::from("/a/p.yml"),
                    directory: PathBuf::from("/b"),
                }),
                "Refusing to create 'p': /a/p.yml is not directly in the package directory /b, \
                 where every spec has to be.",
            ),
            (
                uncreatable(Uncreatable::UnloadableFileName {
                    path: PathBuf::from("/b/p.txt"),
                }),
                "Refusing to create 'p': selfie would not load /b/p.txt as a spec. Its name \
                 before the .yml or .yaml extension has to follow the rule for a package name.",
            ),
            (
                installed(None, None),
                "The install command for 'p' succeeded, but its check command `c` still says it \
                 is not installed",
            ),
            (
                installed(Some("q"), Some(1)),
                "The install command for 'p', which `q` requires, succeeded, but its check \
                 command `c` still says it is not installed (exit code 1)",
            ),
            (
                installed(None, Some(127)),
                "The install command for 'p' succeeded, but its check command `c` still says it \
                 is not installed (command not found, exit code 127)",
            ),
            (
                installed(None, Some(126)),
                "The install command for 'p' succeeded, but its check command `c` still says it \
                 is not installed (command not executable, exit code 126)",
            ),
            (
                missing(NoSuchPackageReason::NotFound),
                "No package named 'p' was found",
            ),
            (
                missing(NoSuchPackageReason::MaybeInUnlistableDirectory),
                "No package named 'p' was found. A dotfiles directory could not be listed, so it \
                 may be there.",
            ),
            (
                missing(NoSuchPackageReason::MaybeInUncheckableDirectory),
                "No package named 'p' was found. A dotfiles directory could not be checked, so \
                 whether it is there is unknown.",
            ),
            (
                missing(NoSuchPackageReason::NotLoaded),
                "Package 'p' could not be loaded",
            ),
            (
                OperationFailure::BlankInstallCommand,
                "The install command given is blank: it is empty, or only whitespace, invisible \
                 characters or a comment. Give a command that installs the package",
            ),
            (
                OperationFailure::BlankCommitMessage,
                "The commit message given is blank: it is empty or only whitespace. Give a \
                 message that says what changed",
            ),
            (
                OperationFailure::DotfilesUnlisted,
                "Could not list every dotfile directory, so this listing would be missing \
                 entries",
            ),
            (OperationFailure::Canceled, "Operation canceled"),
            (
                OperationFailure::SpecUpdate(SpecUpdateRefusal::EnvironmentNotNamed),
                "Environment-scoped fields (install, check, installed_by, dependencies, recommends) \
                 require an environment target",
            ),
        ];
        for (failure, words) in &cases {
            assert_eq!(failure.to_string(), *words, "{failure:?}");
        }
    }

    // Each status selfie could not answer for, whole, in the words a status
    // cell and a gap's summary build on.
    #[test]
    fn an_unknown_status_is_worded_whole() {
        let refused = UnknownStatus::Refused {
            kind: RefusalKind::UnknownTopLevelKeys,
            reason: Parts::new()
                .text("unknown field '")
                .name("k\u{200B}y")
                .text("'")
                .into(),
        };
        assert_eq!(
            refused.to_string(),
            "is refused: unknown field 'k\u{200B}y'"
        );
        assert_eq!(
            UnknownStatus::NotInEnvironment.to_string(),
            "not in current environment"
        );
        assert_eq!(
            UnknownStatus::NoCheckCommand.to_string(),
            "no check command"
        );
    }

    // Each command failure whole, through every type that carries it, and the
    // failure's message in the same words as its Display.
    #[test]
    fn a_command_failures_words_are_pinned() {
        use crate::commands::runner::{CommandError, UnusableDirectory};
        use std::time::Duration;

        let timed_out = TimedOut::new(
            "sleep 5 #\u{200B}",
            Duration::from_secs(1),
            crate::commands::runner::TimeLimit::Total,
        );
        let timed_out_words =
            "`sleep 5 #\u{200B}` timed out after 1 second, the limit `command_timeout` sets";
        assert_eq!(timed_out.to_string(), timed_out_words);
        let timeout = CommandError::Timeout {
            command: "sleep 5 #\u{200B}".to_string(),
            timeout: Duration::from_secs(1),
            limit: crate::commands::runner::TimeLimit::Total,
            working_directory: "/p".into(),
        };
        assert_eq!(timeout.to_string(), timed_out_words);

        let unusable = UnusableDirectory::new(
            "check #\u{200B}",
            "/g\u{200B}ne",
            std::sync::Arc::new(std::io::Error::other("missing")),
        );
        let unusable_words = "Cannot run 'check #\u{200B}' in /g\u{200B}ne: missing";
        assert_eq!(unusable.to_string(), unusable_words);

        let failures = [
            (
                CommandFailure::ExecutionFailed {
                    command: "false #\u{200B}".to_string(),
                    exit_code: Some(127),
                    stdout: crate::commands::BoundedText::bound(b""),
                    stderr: crate::commands::BoundedText::bound(b"e"),
                },
                "Command error: Command `false #\u{200B}` failed with exit code 127".to_string(),
            ),
            (
                CommandFailure::ExecutionFailed {
                    command: "false #\u{200B}".to_string(),
                    exit_code: None,
                    stdout: crate::commands::BoundedText::bound(b""),
                    stderr: crate::commands::BoundedText::bound(b"e"),
                },
                "Command error: Command `false #\u{200B}` failed".to_string(),
            ),
            (
                CommandFailure::InstallTimedOut {
                    timed_out: timed_out.clone(),
                    stdout: crate::commands::BoundedText::bound(b"o"),
                    stderr: crate::commands::BoundedText::bound(b"e"),
                },
                format!("Command error: {timed_out_words}"),
            ),
            (
                CommandFailure::TimedOut(timed_out),
                format!("Command error: {timed_out_words}"),
            ),
            (
                CommandFailure::WorkingDirectoryUnusable(unusable),
                unusable_words.to_string(),
            ),
        ];
        for (failure, words) in failures {
            let failure = OperationFailure::CommandError(failure);
            assert_eq!(failure.to_string(), words);
            assert_eq!(failure.message().to_string(), words);
        }
    }

    // A command failure names the spec's command as a spec command and the
    // directory as a path, in its message as in its parts.
    #[test]
    fn a_command_failures_values_are_parts() {
        use crate::commands::runner::UnusableDirectory;
        use crate::parts::Part;

        let kinds = |failure: &OperationFailure| -> Vec<(&'static str, String)> {
            failure
                .message()
                .parts()
                .into_iter()
                .filter_map(|part| match part {
                    Part::SpecCommand(command) => Some(("spec command", command.as_str().into())),
                    Part::Path(path) => Some(("path", path.display().to_string())),
                    Part::Name(name) => Some(("name", name.to_string())),
                    Part::Text(_) | Part::Command(_) | Part::Foreign(_) | Part::Output(_) => None,
                })
                .collect()
        };
        let command = || ("spec command", "c\u{200B}md".to_string());
        let cases = [
            (
                CommandFailure::ExecutionFailed {
                    command: "c\u{200B}md".to_string(),
                    exit_code: Some(1),
                    stdout: crate::commands::BoundedText::bound(b""),
                    stderr: crate::commands::BoundedText::bound(b""),
                },
                vec![command()],
            ),
            (
                CommandFailure::TimedOut(TimedOut::new(
                    "c\u{200B}md",
                    std::time::Duration::from_secs(1),
                    crate::commands::runner::TimeLimit::Total,
                )),
                vec![command()],
            ),
            (
                CommandFailure::InstallTimedOut {
                    timed_out: TimedOut::new(
                        "c\u{200B}md",
                        std::time::Duration::from_secs(1),
                        crate::commands::runner::TimeLimit::Silence,
                    ),
                    stdout: crate::commands::BoundedText::bound(b""),
                    stderr: crate::commands::BoundedText::bound(b""),
                },
                vec![command()],
            ),
            (
                CommandFailure::WorkingDirectoryUnusable(UnusableDirectory::new(
                    "c\u{200B}md",
                    "/g\u{200B}ne",
                    std::sync::Arc::new(std::io::Error::other("missing")),
                )),
                vec![command(), ("path", "/g\u{200B}ne".to_string())],
            ),
        ];
        for (failure, expected) in cases {
            assert_eq!(kinds(&OperationFailure::CommandError(failure)), expected);
        }
    }

    // A command longer than a diagnostic keeps is cut inside its own part,
    // keeping both ends, so the sentence around it stays whole and bounded.
    #[test]
    fn a_long_command_is_bounded_inside_its_part() {
        let long = format!("head{}tail", "x".repeat(3000));
        let sentence = TimedOut::new(
            long,
            std::time::Duration::from_secs(1),
            crate::commands::runner::TimeLimit::Total,
        )
        .to_string();

        assert!(sentence.starts_with("`head"), "{sentence}");
        assert!(
            sentence.ends_with("tail` timed out after 1 second, the limit `command_timeout` sets"),
            "{sentence}"
        );
        assert!(sentence.contains("bytes elided"), "{sentence}");
        assert!(
            sentence.len() < crate::commands::runner::MAX_BOUNDED_BYTES + 200,
            "{} bytes",
            sentence.len()
        );
    }

    // An unusable directory's sentence names three values that can each be
    // long. They split one diagnostic's bound: the short command keeps its
    // length, the directory and the cause each keep the same number of bytes
    // at both ends and add one marker, and the cut directory names no file, so
    // it is a name rather than a path.
    #[test]
    fn a_long_directory_and_cause_share_the_bound() {
        use crate::commands::runner::{MAX_BOUNDED_BYTES, UnusableDirectory};
        use crate::parts::Part;

        let directory = format!("/dhead{}dtail", "d".repeat(3000));
        let cause = format!("chead{}ctail", "c".repeat(3000));
        let unusable = UnusableDirectory::new(
            "true",
            directory.clone(),
            std::sync::Arc::new(std::io::Error::other(cause.clone())),
        );
        let sentence = unusable.to_string();

        // "true" keeps 4 bytes, and the other two split what is left.
        let end = (MAX_BOUNDED_BYTES - 4) / 2 / 2;
        let cut = |value: &str| {
            format!(
                "{}… ({} bytes elided) …{}",
                &value[..end],
                value.len() - 2 * end,
                &value[value.len() - end..]
            )
        };
        assert_eq!(
            sentence,
            format!("Cannot run 'true' in {}: {}", cut(&directory), cut(&cause))
        );
        let kinds: Vec<&str> = unusable
            .parts()
            .into_iter()
            .filter_map(|part| match part {
                Part::Path(_) => Some("path"),
                Part::Name(_) => Some("name"),
                _ => None,
            })
            .collect();
        assert_eq!(kinds, ["name"]);
    }

    // A directory that is not UTF-8 is decoded before it is cut, so its share
    // counts the bytes it shows: a byte that decodes to a three-byte U+FFFD
    // takes three bytes of the share, and no character is split.
    #[cfg(unix)]
    #[test]
    fn a_long_directory_that_is_not_utf8_is_cut_as_shown() {
        use crate::commands::runner::UnusableDirectory;
        use std::os::unix::ffi::OsStrExt;

        let mut bytes = b"/".to_vec();
        bytes.extend(std::iter::repeat_n(0xFF, 1500));
        let directory = std::path::Path::new(std::ffi::OsStr::from_bytes(&bytes));
        let unusable = UnusableDirectory::new(
            "true",
            directory,
            std::sync::Arc::new(std::io::Error::other("gone")),
        );

        // "true" and "gone" keep 4 bytes each, which leaves the directory 1992
        // bytes, 996 at each end: "/" and 331 U+FFFD at the head, 332 at the
        // tail, of the 4501 bytes it decodes to.
        let replacement = "\u{FFFD}";
        assert_eq!(
            unusable.to_string(),
            format!(
                "Cannot run 'true' in /{}… (2511 bytes elided) …{}: gone",
                replacement.repeat(331),
                replacement.repeat(332)
            )
        );
    }

    // A cause that ends in a line break is shown without it, since the
    // sentence could go on after it.
    #[test]
    fn a_trimmed_cause_of_an_unusable_directory() {
        let unusable = crate::commands::runner::UnusableDirectory::new(
            "true",
            "/d",
            std::sync::Arc::new(std::io::Error::other("gone\r\n")),
        );

        assert_eq!(unusable.to_string(), "Cannot run 'true' in /d: gone");
    }

    // A directory that is not valid UTF-8 cannot be shown as itself, so even
    // when it is short it enters as a name.
    #[cfg(unix)]
    #[test]
    fn a_directory_that_is_not_utf8_is_a_name() {
        use crate::commands::runner::UnusableDirectory;
        use crate::parts::Part;
        use std::os::unix::ffi::OsStrExt;

        let directory = std::path::Path::new(std::ffi::OsStr::from_bytes(b"/d\xffx"));
        let unusable = UnusableDirectory::new(
            "true",
            directory,
            std::sync::Arc::new(std::io::Error::other("gone")),
        );

        let names: Vec<String> = unusable
            .parts()
            .into_iter()
            .filter_map(|part| match part {
                Part::Name(name) => Some(name.to_string()),
                Part::Path(path) => panic!("a path: {path:?}"),
                _ => None,
            })
            .collect();
        assert_eq!(names, ["/d\u{FFFD}x"]);
    }

    // The one sentence for a timeout: it says the command timed out, how long it
    // had in whole units, and which setting to raise.
    #[test]
    fn a_timeout_names_its_duration_and_the_setting() {
        let render = |timeout| {
            TimedOut::new(
                "sleep 5",
                std::time::Duration::from_millis(timeout),
                crate::commands::runner::TimeLimit::Total,
            )
            .to_string()
        };

        assert_eq!(
            render(1000),
            "`sleep 5` timed out after 1 second, the limit `command_timeout` sets"
        );
        assert!(
            render(2000).contains("after 2 seconds,"),
            "{}",
            render(2000)
        );
        assert!(
            render(100).contains("after 100 milliseconds,"),
            "{}",
            render(100)
        );
        assert!(
            !OperationFailure::CommandError(CommandFailure::TimedOut(TimedOut::new(
                "sleep 5",
                std::time::Duration::from_secs(1),
                crate::commands::runner::TimeLimit::Total,
            )))
            .to_string()
            .contains("Invalid command")
        );
    }

    // The CLI prints these sentences for a skipped entry, so each is pinned.
    #[test]
    fn a_skip_reason_reads_as_a_sentence() {
        let cases = [
            (SkipReason::UpToDate, "already up to date"),
            (SkipReason::InSync, "already in sync"),
            (SkipReason::ModeOnly, "content already up to date"),
            (
                SkipReason::PermissionsTightened,
                "already in sync (permissions set to owner-only)",
            ),
            (SkipReason::DryRun, "dry run"),
            (
                SkipReason::SecretDryRun {
                    commands: 2,
                    link: LinkAtTarget::NoLink,
                },
                "dry run: would run 2 command(s); content not resolved, so no comparison is possible",
            ),
            (
                SkipReason::SecretDryRun {
                    commands: 1,
                    link: LinkAtTarget::To("/etc/real".into()),
                },
                "dry run: would run 1 command(s), then replace the symlink to '/etc/real' with a \
                 regular file readable only by you",
            ),
            (
                SkipReason::SecretDryRun {
                    commands: 1,
                    link: LinkAtTarget::DestinationUnknown,
                },
                "dry run: would run 1 command(s), then replace the symlink with a regular file \
                 readable only by you",
            ),
            (
                SkipReason::Unverifiable,
                "provider-sourced (not verifiable without resolving)",
            ),
        ];
        for (reason, sentence) in cases {
            assert_eq!(reason.to_string(), sentence, "{reason:?}");
        }
    }

    #[test]
    fn test_step_count_usize_usage() {
        // Test direct usize construction
        let step_count = StepCount::new(7usize, 10usize);
        assert_eq!(step_count.completed, 7);
        assert_eq!(step_count.total, 10);

        // Test From<(usize, usize)> conversion
        let step_count_from_usize: StepCount = (3usize, 5usize).into();
        assert_eq!(step_count_from_usize.completed, 3);
        assert_eq!(step_count_from_usize.total, 5);

        // Test with large usize values (that would fit in usize but not necessarily u32 on 64-bit)
        let large_step_count = StepCount::new(1_000_000, 2_000_000);
        assert_eq!(large_step_count.completed, 1_000_000);
        assert_eq!(large_step_count.total, 2_000_000);
    }

    // One of every `CommandError`, each naming `command`, with the label its
    // check failure takes.
    fn every_command_error(
        command: &str,
    ) -> Vec<(crate::commands::runner::CommandError, &'static str)> {
        use crate::commands::runner::{CommandError, OutputStream};
        use std::{path::PathBuf, sync::Arc, time::Duration};

        let io = || Arc::new(std::io::Error::other("e"));
        let cmd = || command.to_string();
        let dir = || PathBuf::from("/p");
        vec![
            (
                CommandError::Canceled {
                    command: cmd(),
                    working_directory: dir(),
                },
                "canceled",
            ),
            (
                CommandError::SpawnFailed {
                    command: cmd(),
                    program: "sh".to_string(),
                    working_directory: dir(),
                    cause: io(),
                },
                "could_not_start",
            ),
            (
                CommandError::StdoutSpawn { command: cmd() },
                "could_not_start",
            ),
            (
                CommandError::StderrSpawn { command: cmd() },
                "could_not_start",
            ),
            (
                CommandError::WorkingDirectoryUnusable(
                    crate::commands::runner::UnusableDirectory::new(cmd(), dir(), io()),
                ),
                "working_directory_unusable",
            ),
            (
                CommandError::Timeout {
                    command: cmd(),
                    timeout: Duration::from_secs(1),
                    limit: crate::commands::runner::TimeLimit::Total,
                    working_directory: dir(),
                },
                "timed_out",
            ),
            (
                CommandError::OutputReadFailed {
                    command: cmd(),
                    working_directory: dir(),
                    stream: OutputStream::Stdout,
                    cause: io(),
                },
                "result_unreadable",
            ),
            (
                CommandError::ContentMarkersAbsent {
                    command: cmd(),
                    working_directory: dir(),
                },
                "result_unreadable",
            ),
            (
                CommandError::IoError {
                    command: cmd(),
                    working_directory: dir(),
                    cause: io(),
                },
                "result_unreadable",
            ),
        ]
    }

    // Every `CommandError` maps to one `CheckFailure`, by the table ADR 0009 sets.
    #[test]
    fn every_command_error_maps_to_its_check_failure() {
        use crate::commands::runner::CommandError;

        let unusable_directory = CommandError::WorkingDirectoryUnusable(
            crate::commands::runner::UnusableDirectory::new(
                "check-x",
                "/p",
                std::sync::Arc::new(std::io::Error::other("e")),
            ),
        );
        let cases = every_command_error("check-x");
        for (error, kind) in &cases {
            let failure = CheckFailure::from(error);
            assert_eq!(failure.kind(), *kind, "{error:?}");
            // The sentence is the error's own, whichever fields it is built from.
            assert_eq!(failure.to_string(), error.to_string(), "{error:?}");
        }
        // The working directory's fields travel, for a consumer that names them.
        let CheckFailure::WorkingDirectoryUnusable(unusable) =
            CheckFailure::from(&unusable_directory)
        else {
            panic!("expected an unusable working directory");
        };
        assert_eq!(
            (unusable.command(), unusable.working_directory()),
            ("check-x", std::path::Path::new("/p"))
        );
    }

    // A command failure's sentence is bounded wherever it renders, on the check
    // side and the operation side, since it names the spec's unbounded command.
    #[test]
    fn a_command_failures_sentence_is_bounded() {
        let long = "Z".repeat(30_000);
        let execution = |exit_code| CommandFailure::ExecutionFailed {
            command: long.clone(),
            exit_code,
            stdout: crate::commands::BoundedText::bound(b""),
            stderr: crate::commands::BoundedText::bound(b""),
        };
        // The inner types bound their own sentence, so an adapter that unwraps a
        // variant cannot print it whole either.
        let mut sentences = vec![
            execution(Some(1)).to_string(),
            execution(None).to_string(),
            TimedOut::new(
                long.clone(),
                std::time::Duration::from_secs(1),
                crate::commands::runner::TimeLimit::Total,
            )
            .to_string(),
            crate::commands::runner::UnusableDirectory::new(
                long.clone(),
                "/p",
                std::sync::Arc::new(std::io::Error::other("e")),
            )
            .to_string(),
        ];
        for (error, _) in every_command_error(&long) {
            sentences.push(CheckFailure::from(&error).to_string());
            sentences.push(OperationFailure::from(error).to_string());
        }
        for sentence in sentences {
            assert!(sentence.contains("bytes elided"), "{}", &sentence[..80]);
            assert!(sentence.matches('Z').count() < 3_000, "{}", &sentence[..80]);
        }
    }

    // An unusable working directory is one typed value on the check side and on
    // the operation side, built from one error, and the operation failure reads
    // as the error's own sentence with no "Command error:" prefix.
    #[test]
    fn an_unusable_directory_is_one_value_and_one_sentence_on_both_sides() {
        use crate::commands::runner::{CommandError, UnusableDirectory};

        let err = CommandError::WorkingDirectoryUnusable(UnusableDirectory::new(
            "check-x",
            "/gone",
            std::sync::Arc::new(std::io::Error::other("missing")),
        ));
        let sentence = "Cannot run 'check-x' in /gone: missing";
        assert_eq!(err.to_string(), sentence);

        let check = CheckFailure::from(&err);
        let from_check = OperationFailure::from(&check);
        let from_error = OperationFailure::from(err.clone());

        // The same command and directory on each side, and the same sentence.
        let fields = |u: &UnusableDirectory| {
            (
                u.command().to_string(),
                u.working_directory().to_path_buf(),
                u.to_string(),
            )
        };
        let expected = ("check-x".to_string(), "/gone".into(), sentence.to_string());
        let CheckFailure::WorkingDirectoryUnusable(unusable) = &check else {
            panic!("expected an unusable working directory, got {check:?}");
        };
        assert_eq!(fields(unusable), expected);
        assert_eq!(unusable.cause().to_string(), "missing");
        for failure in [&from_check, &from_error] {
            let OperationFailure::CommandError(CommandFailure::WorkingDirectoryUnusable(unusable)) =
                failure
            else {
                panic!("expected an unusable working directory, got {failure:?}");
            };
            assert_eq!(fields(unusable), expected);
            assert_eq!(failure.to_string(), sentence);
        }
    }

    // A package that cannot be written as YAML fails as that, not as an I/O
    // error, and the sentence names the failure's class.
    #[test]
    fn an_unserializable_package_is_not_an_io_error() {
        let failure =
            OperationFailure::from(crate::package::port::PackageRepoError::Unserializable(
                crate::yaml::SerializeFailure::Value,
            ));

        assert_eq!(
            failure.to_string(),
            "The package cannot be written as YAML: a value in it has a shape YAML cannot hold"
        );
    }

    // Each refusal's label is pinned, since an MCP client branches on it.
    #[test]
    fn every_uncreatable_reason_has_its_label() {
        let cases = [
            (Uncreatable::InvalidName, "invalid_name"),
            (
                Uncreatable::OutsidePackageDirectory {
                    path: "/x/a.yml".into(),
                    directory: "/p".into(),
                },
                "outside_package_directory",
            ),
            (
                Uncreatable::UnloadableFileName {
                    path: "/p/a b.yml".into(),
                },
                "unloadable_file_name",
            ),
        ];
        for (reason, label) in cases {
            assert_eq!(reason.kind(), label, "{reason:?}");
            // The failure reads as its reason's sentence, which the CLI's own
            // name check shares.
            let failure = OperationFailure::Uncreatable {
                package_name: "x y".to_string(),
                reason: reason.clone(),
            };
            assert_eq!(failure.message(), reason.refusal("x y"), "{reason:?}");
        }
        assert_eq!(
            crate::package::spec_name_refusal("x y").map(|reason| reason.refusal("x y")),
            Some(Uncreatable::InvalidName.refusal("x y"))
        );
        assert!(
            Uncreatable::InvalidName
                .refusal("x y")
                .to_string()
                .contains("it is not a valid spec name")
        );
    }

    // The label set is the MCP contract, so each label is pinned.
    #[test]
    fn every_check_failure_has_its_label() {
        let cases = [
            (
                CheckFailure::Canceled {
                    message: crate::parts::Parts::new().text("m").into(),
                },
                "canceled",
            ),
            (
                CheckFailure::CouldNotStart {
                    message: crate::parts::Parts::new().text("m").into(),
                },
                "could_not_start",
            ),
            (
                CheckFailure::from(
                    &crate::commands::runner::CommandError::WorkingDirectoryUnusable(
                        crate::commands::runner::UnusableDirectory::new(
                            "c".to_string(),
                            "/p",
                            std::sync::Arc::new(std::io::Error::other("e")),
                        ),
                    ),
                ),
                "working_directory_unusable",
            ),
            (
                CheckFailure::TimedOut(TimedOut::new(
                    "c",
                    std::time::Duration::from_secs(1),
                    crate::commands::runner::TimeLimit::Total,
                )),
                "timed_out",
            ),
            (
                CheckFailure::ResultUnreadable {
                    message: crate::parts::Parts::new().text("m").into(),
                },
                "result_unreadable",
            ),
            (CheckFailure::Internal(CheckFault::TaskPanicked), "internal"),
        ];
        for (failure, label) in cases {
            assert_eq!(failure.kind(), label, "{failure:?}");
        }
    }

    #[test]
    fn test_operation_success_display() {
        let step_count = StepCount::new(2, 3);

        let success = OperationSuccess::PackageChecked {
            package_name: "test-package".to_string(),
            environment: "test".to_string(),
            verdict: CheckVerdict::Installed,
            steps_completed: step_count,
        };

        assert_eq!(
            format!("{success}"),
            "Package 'test-package' check completed successfully in environment 'test'"
        );
    }

    // An install that found the package names where, after the environment, so
    // the clause is not read as part of the path.
    #[test]
    fn an_already_installed_package_names_its_path_last() {
        let message = OperationSuccess::PackageInstalled {
            package_name: "bat".to_string(),
            environment: "mac".to_string(),
            was_already_installed: true,
            executable_path: Some("/opt/bin/bat".to_string()),
            gaps: Vec::new(),
            steps_completed: StepCount::new(4, 4),
        }
        .to_string();

        assert_eq!(
            message,
            "Package 'bat' was already installed in environment 'mac', at /opt/bin/bat"
        );
    }

    // Every variant's message, with a step count no other field could produce:
    // none may carry the count, and exactly the variants whose answer depends on
    // the environment name it.
    #[test]
    fn a_message_names_the_environment_it_depends_on_and_no_step_count() {
        let steps = StepCount::new(7, 9);
        let name = || "pkg".to_string();
        let env = || "env-x".to_string();
        let path = || std::path::PathBuf::from("/p/pkg.yaml");
        // (message, names the environment)
        let cases: Vec<(OperationSuccess, bool)> = vec![
            (
                OperationSuccess::PackageChecked {
                    package_name: name(),
                    environment: env(),
                    verdict: CheckVerdict::Installed,
                    steps_completed: steps,
                },
                true,
            ),
            (
                OperationSuccess::AllPackageInstalledByChecked {
                    checked_count: 1,
                    conflict_count: 2,
                    not_installed_count: 3,
                    error_count: 4,
                    refused_count: 5,
                    environment: env(),
                    steps_completed: steps,
                },
                true,
            ),
            (
                OperationSuccess::PackageInstalledByChecked {
                    package_name: name(),
                    environment: env(),
                    installed_by_result: InstalledByResult::NoInstalledByCommand,
                    steps_completed: steps,
                },
                true,
            ),
            (
                OperationSuccess::PackageInstalled {
                    package_name: name(),
                    environment: env(),
                    was_already_installed: true,
                    executable_path: Some("/bin/pkg".to_string()),
                    gaps: Vec::new(),
                    steps_completed: steps,
                },
                true,
            ),
            (
                OperationSuccess::PackageValidated {
                    package_name: name(),
                    environment: env(),
                    outcome: Outcome::Failed,
                    error_count: 2,
                    warning_count: Some(1),
                    steps_completed: steps,
                },
                true,
            ),
            // Each status writes its own message, so each gets a row.
            (
                OperationSuccess::PackageValidated {
                    package_name: name(),
                    environment: env(),
                    outcome: Outcome::Found,
                    error_count: 0,
                    warning_count: Some(1),
                    steps_completed: steps,
                },
                true,
            ),
            (
                OperationSuccess::PackageValidated {
                    package_name: name(),
                    environment: env(),
                    outcome: Outcome::Clean,
                    error_count: 0,
                    warning_count: None,
                    steps_completed: steps,
                },
                true,
            ),
            (
                OperationSuccess::SpecInfoRetrieved {
                    package_name: name(),
                    environment: env(),
                    steps_completed: steps,
                },
                false,
            ),
            (
                OperationSuccess::PackageStatusChecked {
                    package_name: name(),
                    environment: env(),
                    gaps: Vec::new(),
                    steps_completed: steps,
                },
                true,
            ),
            (
                OperationSuccess::PackageListGenerated {
                    scope: ListScope::CurrentEnvironment,
                    counts: ListCounts {
                        listed: 1,
                        ..ListCounts::default()
                    },
                    invalid_count: 2,
                    refused_specs: 3,
                    gaps: Vec::new(),
                    environment: env(),
                    steps_completed: steps,
                },
                true,
            ),
            (
                OperationSuccess::PackageCreated {
                    package_name: name(),
                    file_path: path(),
                    environment: env(),
                    steps_completed: steps,
                },
                false,
            ),
            (
                OperationSuccess::PackageUpdated {
                    package_name: name(),
                    environment: env(),
                    steps_completed: steps,
                },
                false,
            ),
            (
                OperationSuccess::PackageRemoved {
                    package_name: name(),
                    file_path: path(),
                    environment: env(),
                    dependent_packages: vec!["dep".to_string()],
                    steps_completed: steps,
                },
                false,
            ),
            (
                OperationSuccess::SpecListGenerated {
                    valid_count: 1,
                    invalid_count: 2,
                    refused_specs: 3,
                    environment: env(),
                    steps_completed: steps,
                },
                true,
            ),
            (
                OperationSuccess::SpecsValidated {
                    validated_count: 1,
                    error_count: 2,
                    unvalidated: vec![unparsable_spec(), ambiguous_name(), unlistable_directory()],
                    warning_count: 5,
                    other_warning_count: 6,
                    environment: env(),
                    steps_completed: steps,
                },
                true,
            ),
            (
                OperationSuccess::DotfilesDeployed {
                    deployed_count: 1,
                    up_to_date_count: 2,
                    dry_run: None,
                    conflict_count: 3,
                    refused_count: 4,
                    failed_count: 0,
                    orphan_count: 5,
                    environment: env(),
                    steps_completed: steps,
                },
                true,
            ),
            (
                OperationSuccess::DotfileDriftChecked {
                    new_count: 0,
                    matches_not_recorded_count: 0,
                    drift_count: 1,
                    total_count: 2,
                    refused_count: 3,
                    unverified_count: 4,
                    orphan_count: 5,
                    unjudged_count: 6,
                    environment: env(),
                    steps_completed: steps,
                },
                true,
            ),
            (
                OperationSuccess::DotfileTracked {
                    name: name(),
                    source_path: path(),
                    target_path: "~/.pkg".to_string(),
                    mode: None,
                    was_already_tracked: false,
                    environment: env(),
                    steps_completed: steps,
                },
                false,
            ),
            (
                OperationSuccess::SyncPushComplete {
                    commits_pushed: Some(2),
                    steps_completed: steps,
                },
                false,
            ),
            (
                OperationSuccess::SyncPullUpToDate {
                    steps_completed: steps,
                },
                false,
            ),
            (
                OperationSuccess::SyncNothingToPush {
                    steps_completed: steps,
                },
                false,
            ),
        ];

        for (success, names_environment) in cases {
            let message = success.to_string();
            assert!(
                !message.contains("steps") && !message.contains("7/9"),
                "{message}"
            );
            assert_eq!(
                message.contains("in environment 'env-x'"),
                names_environment,
                "{message}"
            );
        }
    }

    #[test]
    fn test_operation_success_package_installed() {
        let step_count = StepCount::new(1, 1);

        let success = OperationSuccess::PackageInstalled {
            package_name: "test-package".to_string(),
            environment: "test".to_string(),
            was_already_installed: false,
            executable_path: None,
            gaps: Vec::new(),
            steps_completed: step_count,
        };

        assert_eq!(
            format!("{success}"),
            "Package 'test-package' installation completed successfully in environment 'test'"
        );
    }

    // Compile-time exhaustiveness guard: if a new `PackageError` variant is added,
    // this match will fail to compile, reminding you to update
    // `OperationFailure::is_environment_error()` and `is_package_error()`.
    #[test]
    fn all_package_error_variants_are_categorized() {
        use crate::package::port::PackageError;

        fn categorize(err: &PackageError) -> &'static str {
            match err {
                // Environment-related (matched by is_environment_error)
                PackageError::EnvironmentNotFound { .. }
                | PackageError::NoCheckCommand { .. }
                | PackageError::NoInstallCommand { .. } => "environment",
                // Package-related (matched by is_package_error)
                PackageError::PackageNotFound { .. }
                | PackageError::MultiplePackagesFound { .. }
                | PackageError::ParseError { .. }
                | PackageError::UnreadableFile { .. }
                | PackageError::UnusableName { .. }
                | PackageError::PackagePathOccupied { .. } => "package",
            }
        }
        // The exhaustive match above is the real test — it forces a compile
        // error when new variants are added to PackageError.
        let _ = categorize;
    }

    fn drift(drift: usize, orphan: usize, refused: usize, unverified: usize) -> OperationSuccess {
        OperationSuccess::DotfileDriftChecked {
            new_count: 0,
            matches_not_recorded_count: 0,
            drift_count: drift,
            total_count: 3,
            refused_count: refused,
            unverified_count: unverified,
            orphan_count: orphan,
            unjudged_count: 0,
            environment: "test".to_string(),
            steps_completed: StepCount::new(1, 1),
        }
    }

    fn deployed(conflict: usize, orphan: usize, refused: usize) -> OperationSuccess {
        OperationSuccess::DotfilesDeployed {
            deployed_count: 1,
            up_to_date_count: 0,
            dry_run: None,
            conflict_count: conflict,
            refused_count: refused,
            failed_count: 0,
            orphan_count: orphan,
            environment: "test".to_string(),
            steps_completed: StepCount::new(1, 1),
        }
    }

    fn installed_by_checked(result: InstalledByResult) -> OperationSuccess {
        OperationSuccess::PackageInstalledByChecked {
            package_name: "p".to_string(),
            environment: "test".to_string(),
            installed_by_result: result,
            steps_completed: StepCount::new(1, 1),
        }
    }

    fn validated(outcome: Outcome) -> OperationSuccess {
        OperationSuccess::PackageValidated {
            package_name: "p".to_string(),
            environment: "test".to_string(),
            outcome,
            error_count: 0,
            warning_count: None,
            steps_completed: StepCount::new(1, 1),
        }
    }

    fn specs_validated(errors: usize, warnings: usize) -> OperationSuccess {
        OperationSuccess::SpecsValidated {
            validated_count: 3,
            error_count: errors,
            unvalidated: Vec::new(),
            warning_count: warnings,
            other_warning_count: 0,
            environment: "test".to_string(),
            steps_completed: StepCount::new(1, 1),
        }
    }

    fn unparsable_spec() -> CollectionRefusal {
        CollectionRefusal::UnloadableSpec {
            error: crate::package::port::PackageParseError::new(
                "/p/broken.yml",
                crate::package::port::PackageParseKind::Unreadable(
                    crate::package::port::UnreadableSpecFile::CannotCreateIn {
                        directory: "/packages".into(),
                        cause: std::sync::Arc::new(std::io::Error::from(
                            std::io::ErrorKind::PermissionDenied,
                        )),
                    },
                ),
            ),
            base: BaseKind::PackageDirectory,
        }
    }

    fn ambiguous_name() -> CollectionRefusal {
        CollectionRefusal::AmbiguousName {
            name: "nv".to_string(),
            paths: vec!["/p/nv.yaml".into(), "/p/nv.yml".into()],
            base: BaseKind::PackageDirectory,
        }
    }

    fn unlistable_directory() -> CollectionRefusal {
        CollectionRefusal::UnreadableDotfilesDirectory(UnreadableDotfilesDirectory::Unlistable(
            crate::package::port::PackageListError::new(
                "/d".into(),
                crate::fs::DirectoryState::Unlistable(std::sync::Arc::new(std::io::Error::from(
                    std::io::ErrorKind::PermissionDenied,
                ))),
            ),
        ))
    }

    // The summary counts a spec file that could not be loaded apart from a name or
    // a directory, though all three travel in one list.
    #[test]
    fn a_validation_summary_counts_unparsable_specs_apart_from_the_rest() {
        let success = OperationSuccess::specs_validated(
            1,
            0,
            vec![ambiguous_name(), unparsable_spec(), unlistable_directory()],
            0,
            0,
            "test".to_string(),
            StepCount::new(1, 1),
        );

        assert_eq!(
            success.to_string(),
            "Spec validation completed in environment 'test': 1 package(s) validated, 0 with \
             errors, 0 with warnings, 1 unparsable, 2 ambiguous or unlistable"
        );
    }

    fn all_installed_by_checked(
        conflicts: usize,
        not_installed: usize,
        errors: usize,
        refused: usize,
    ) -> OperationSuccess {
        OperationSuccess::AllPackageInstalledByChecked {
            checked_count: 4,
            conflict_count: conflicts,
            not_installed_count: not_installed,
            error_count: errors,
            refused_count: refused,
            environment: "test".to_string(),
            steps_completed: StepCount::new(1, 1),
        }
    }

    fn sync_status(drift_outcome: Outcome, refused_count: usize) -> OperationSuccess {
        OperationSuccess::SyncStatusReported {
            drift_check: DriftCheck::new(drift_outcome, refused_count),
        }
    }

    // Each counted variant along every axis that scores it, plus a mixed case
    // per variant so the precedence is pinned, not just each axis alone.
    #[test]
    fn each_success_scores_by_what_it_found() {
        let cases = [
            ("drift clean", drift(0, 0, 0, 0), Outcome::Clean),
            ("drift unverified only", drift(0, 0, 0, 2), Outcome::Clean),
            ("drift drifted", drift(1, 0, 0, 0), Outcome::Found),
            ("drift orphan", drift(0, 1, 0, 0), Outcome::Found),
            ("drift refused", drift(0, 0, 1, 0), Outcome::Failed),
            (
                "drift with unjudged records",
                OperationSuccess::DotfileDriftChecked {
                    new_count: 0,
                    matches_not_recorded_count: 0,
                    drift_count: 0,
                    total_count: 3,
                    refused_count: 0,
                    unverified_count: 0,
                    orphan_count: 0,
                    unjudged_count: 2,
                    environment: "test".to_string(),
                    steps_completed: StepCount::new(1, 1),
                },
                Outcome::Found,
            ),
            (
                "drift with matching unrecorded entries only",
                OperationSuccess::DotfileDriftChecked {
                    new_count: 0,
                    matches_not_recorded_count: 2,
                    drift_count: 0,
                    total_count: 3,
                    refused_count: 0,
                    unverified_count: 0,
                    orphan_count: 0,
                    unjudged_count: 0,
                    environment: "test".to_string(),
                    steps_completed: StepCount::new(1, 1),
                },
                Outcome::Clean,
            ),
            (
                "drift with new entries only",
                OperationSuccess::DotfileDriftChecked {
                    new_count: 2,
                    matches_not_recorded_count: 0,
                    drift_count: 0,
                    total_count: 3,
                    refused_count: 0,
                    unverified_count: 0,
                    orphan_count: 0,
                    unjudged_count: 0,
                    environment: "test".to_string(),
                    steps_completed: StepCount::new(1, 1),
                },
                Outcome::Found,
            ),
            (
                "drift refused and drifted",
                drift(2, 1, 1, 0),
                Outcome::Failed,
            ),
            ("deploy clean", deployed(0, 0, 0), Outcome::Clean),
            ("deploy conflict", deployed(1, 0, 0), Outcome::Clean),
            ("deploy orphan", deployed(0, 1, 0), Outcome::Clean),
            ("deploy refused", deployed(0, 0, 1), Outcome::Failed),
            (
                "deploy refused and conflicted",
                deployed(1, 1, 1),
                Outcome::Failed,
            ),
            (
                "installed-by clean",
                installed_by_checked(InstalledByResult::Clean {
                    installed_by: vec![crate::commands::RedactedText::new("brew")],
                }),
                Outcome::Clean,
            ),
            (
                "installed-by conflict",
                installed_by_checked(InstalledByResult::Conflicts {
                    installed_by: vec![crate::commands::RedactedText::new("npm")],
                    expected: vec!["brew".to_string()],
                }),
                Outcome::Found,
            ),
            (
                "installed-by not installed",
                installed_by_checked(InstalledByResult::NotInstalled),
                Outcome::Found,
            ),
            (
                "installed-by error",
                installed_by_checked(InstalledByResult::Error(InstalledByError::PackageNotLoaded)),
                Outcome::Failed,
            ),
            (
                "installed-by that could not run",
                installed_by_checked(InstalledByResult::CouldNotRun(CheckFailure::TimedOut(
                    TimedOut::new(
                        "c",
                        std::time::Duration::from_secs(1),
                        crate::commands::runner::TimeLimit::Total,
                    ),
                ))),
                Outcome::Failed,
            ),
            (
                "installed-by no command",
                installed_by_checked(InstalledByResult::NoInstalledByCommand),
                Outcome::Failed,
            ),
            ("validated", validated(Outcome::Clean), Outcome::Clean),
            (
                "validated with warnings",
                validated(Outcome::Found),
                Outcome::Found,
            ),
            (
                "validated with errors",
                validated(Outcome::Failed),
                Outcome::Failed,
            ),
            ("all validated", specs_validated(0, 0), Outcome::Clean),
            (
                "all validated with warnings about the run",
                OperationSuccess::specs_validated(
                    3,
                    0,
                    Vec::new(),
                    0,
                    1,
                    "test".to_string(),
                    StepCount::new(1, 1),
                ),
                Outcome::Found,
            ),
            // A spec that could not be read, or a name several files claim, fails
            // the run like a spec with errors.
            (
                "a spec could not be read",
                OperationSuccess::specs_validated(
                    3,
                    0,
                    vec![unparsable_spec()],
                    0,
                    0,
                    "test".to_string(),
                    StepCount::new(1, 1),
                ),
                Outcome::Failed,
            ),
            (
                "a name several files claim",
                OperationSuccess::specs_validated(
                    3,
                    0,
                    vec![ambiguous_name()],
                    0,
                    0,
                    "test".to_string(),
                    StepCount::new(1, 1),
                ),
                Outcome::Failed,
            ),
            (
                "a dotfiles directory that could not be listed",
                OperationSuccess::specs_validated(
                    3,
                    0,
                    vec![unlistable_directory()],
                    0,
                    0,
                    "test".to_string(),
                    StepCount::new(1, 1),
                ),
                Outcome::Failed,
            ),
            (
                "all validated with warnings",
                specs_validated(0, 2),
                Outcome::Found,
            ),
            (
                "all validated with errors",
                specs_validated(1, 2),
                Outcome::Failed,
            ),
            (
                "installed-by all clean",
                all_installed_by_checked(0, 0, 0, 0),
                Outcome::Clean,
            ),
            (
                "installed-by all conflict",
                all_installed_by_checked(1, 0, 0, 0),
                Outcome::Found,
            ),
            (
                "installed-by all not installed",
                all_installed_by_checked(0, 1, 0, 0),
                Outcome::Found,
            ),
            (
                "installed-by all error",
                all_installed_by_checked(0, 0, 1, 0),
                Outcome::Failed,
            ),
            (
                "installed-by all refused",
                all_installed_by_checked(0, 0, 0, 1),
                Outcome::Failed,
            ),
            (
                "installed-by all refused and conflicted",
                all_installed_by_checked(1, 1, 0, 1),
                Outcome::Failed,
            ),
            (
                "check installed",
                OperationSuccess::package_checked(
                    "p".to_string(),
                    "test".to_string(),
                    CheckVerdict::Installed,
                    StepCount::new(1, 1),
                ),
                Outcome::Clean,
            ),
            (
                "check not installed",
                OperationSuccess::package_checked(
                    "p".to_string(),
                    "test".to_string(),
                    CheckVerdict::NotInstalled {
                        command: "false".to_string(),
                        exit_code: Some(1),
                        stderr: crate::commands::BoundedText::bound(b""),
                    },
                    StepCount::new(1, 1),
                ),
                Outcome::Found,
            ),
            (
                "sync status, clean",
                sync_status(Outcome::Clean, 0),
                Outcome::Clean,
            ),
            (
                "sync status, drift",
                sync_status(Outcome::Found, 0),
                Outcome::Clean,
            ),
            (
                "sync status, a refusal",
                sync_status(Outcome::Failed, 1),
                Outcome::Failed,
            ),
            (
                "sync status, no drift answer",
                sync_status(Outcome::Failed, 0),
                Outcome::Failed,
            ),
        ];
        for (name, success, expected) in cases {
            assert_eq!(success.outcome(), expected, "{name}");
            assert_eq!(
                OperationResult::Success(success).outcome(),
                expected,
                "{name}, through OperationResult"
            );
        }
    }

    // A canceled run names what it stopped, in the words both adapters show.
    #[test]
    fn a_cancellation_names_what_it_stopped() {
        for (cancellation, sentence) in [
            (Cancellation::BeforeStart, "Operation canceled before start"),
            (Cancellation::Operation, "Operation canceled"),
            (Cancellation::Deploy, "Deploy canceled"),
            (Cancellation::DriftCheck, "Drift check canceled"),
        ] {
            assert_eq!(cancellation.to_string(), sentence);
        }
    }

    #[test]
    fn every_failure_is_failed() {
        let failure = OperationResult::Failure(OperationFailure::Canceled);
        assert_eq!(failure.outcome(), Outcome::Failed);
    }

    fn refusal(kind: RefusalKind, reason: &'static str, name: &str) -> PackageRefusal {
        PackageRefusal {
            kind,
            reason: reason.into(),
            package: RefusedPackage {
                name: name.to_string(),
                paths: vec![std::path::PathBuf::from(format!("/p/{name}.yml"))],
            },
        }
    }

    fn names(packages: &[RefusedPackage]) -> Vec<&str> {
        packages.iter().map(|p| p.name.as_str()).collect()
    }

    // Packages refused for one reason form one group, whatever lies between
    // them, and groups come in the order each reason first appears. The reason
    // shared by three packages comes second, so a grouping that put the larger
    // group first would fail.
    #[test]
    fn refusals_group_by_reason_in_first_seen_order() {
        let groups = group_refusals([
            refusal(
                RefusalKind::UnknownTopLevelKeys,
                "unknown field `audt`",
                "a",
            ),
            refusal(
                RefusalKind::UnknownTopLevelKeys,
                "unknown field `version`",
                "b",
            ),
            refusal(
                RefusalKind::UnknownTopLevelKeys,
                "unknown field `version`",
                "c",
            ),
            refusal(
                RefusalKind::UnknownTopLevelKeys,
                "unknown field `audt`",
                "d",
            ),
            refusal(
                RefusalKind::UnknownTopLevelKeys,
                "unknown field `version`",
                "e",
            ),
        ]);

        assert_eq!(groups.len(), 2, "{groups:?}");
        assert_eq!(groups[0].1.to_string(), "unknown field `audt`");
        assert_eq!(names(&groups[0].2), ["a", "d"]);
        assert_eq!(groups[1].1.to_string(), "unknown field `version`");
        assert_eq!(names(&groups[1].2), ["b", "c", "e"]);
    }

    // One sentence under two kinds is two groups, so a consumer branching on the
    // kind never sees a package filed under another's.
    #[test]
    fn one_reason_under_two_kinds_is_two_groups() {
        let groups = group_refusals([
            refusal(RefusalKind::UnknownTopLevelKeys, "same words", "a"),
            refusal(RefusalKind::NoEnvironments, "same words", "b"),
        ]);

        assert_eq!(groups.len(), 2, "{groups:?}");
        assert_eq!(groups[0].0, RefusalKind::UnknownTopLevelKeys);
        assert_eq!(groups[1].0, RefusalKind::NoEnvironments);
    }

    // Two reasons with the same words are one group, whichever parts each was
    // built from, and the group keeps the first reason's parts.
    #[test]
    fn one_reason_built_two_ways_is_one_group() {
        let named = PackageRefusal {
            reason: Parts::new()
                .text("unknown field '")
                .name("k\u{200B}y")
                .text("'")
                .into(),
            ..refusal(RefusalKind::UnknownTopLevelKeys, "", "a")
        };
        let first = named.reason.clone();
        let groups = group_refusals([
            named,
            refusal(
                RefusalKind::UnknownTopLevelKeys,
                "unknown field 'k\u{200B}y'",
                "b",
            ),
        ]);

        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(names(&groups[0].2), ["a", "b"]);
        assert_eq!(groups[0].1, first);
    }

    fn deployed_with(refused_count: usize, failed_count: usize) -> OperationSuccess {
        OperationSuccess::DotfilesDeployed {
            deployed_count: 1,
            up_to_date_count: 0,
            dry_run: None,
            conflict_count: 0,
            refused_count,
            failed_count,
            orphan_count: 0,
            environment: "test".to_string(),
            steps_completed: StepCount::new(2, 2),
        }
    }

    // A failure alone makes a deploy Failed, as a refusal alone does, and neither
    // makes a clean run anything but Clean.
    #[test]
    fn a_failed_entry_alone_makes_a_deploy_failed() {
        assert_eq!(deployed_with(0, 1).outcome(), Outcome::Failed);
        assert_eq!(deployed_with(1, 0).outcome(), Outcome::Failed);
        assert_eq!(deployed_with(0, 0).outcome(), Outcome::Clean);
        assert!(deployed_with(0, 1).had_failures() && !deployed_with(0, 1).had_refusals());
    }

    // The summary names failed entries only when there are some.
    #[test]
    fn the_deploy_summary_names_failures_only_when_there_are_some() {
        let none = deployed_with(1, 0).to_string();
        let one = deployed_with(0, 1).to_string();

        assert!(!none.contains("failed"), "{none}");
        assert!(none.ends_with("1 refused"), "{none}");
        assert!(one.contains("0 refused, 1 failed"), "{one}");
    }

    // A failure's message has its `Display`'s words, and names as parts what
    // each Composed kind names.
    #[test]
    fn a_failures_message_keeps_its_words() {
        // Each holds U+200B, so a kind worded as text makes `values_of` panic.
        let named: Vec<(OperationFailure, &[&str])> = vec![
            (
                OperationFailure::Package(
                    crate::package::port::PackageError::PackagePathOccupied {
                        name: "a\u{200B}b".to_string(),
                        file_path: "/p\u{200B}k/a.yml".into(),
                    },
                ),
                &["a\u{200B}b", "/p\u{200B}k/a.yml"],
            ),
            (
                OperationFailure::missing_dependency(
                    "a\u{200B}b".to_string(),
                    "d\u{200B}p".to_string(),
                ),
                &["a\u{200B}b", "d\u{200B}p"],
            ),
            (
                OperationFailure::PackageList(crate::package::port::PackageListError::new(
                    "/p\u{200B}k".into(),
                    crate::fs::DirectoryState::Absent(crate::fs::AbsentReason::Occupied {
                        kind: "regular file",
                    }),
                )),
                &["/p\u{200B}k"],
            ),
            (
                OperationFailure::from(crate::package::port::PackageRepoError::Occupied {
                    path: "/p\u{200B}k/a.yml".into(),
                }),
                &["/p\u{200B}k/a.yml"],
            ),
            (
                OperationFailure::UnplacedSpec(UnplacedWrite {
                    action: SpecWrite::Update,
                    package_name: "a\u{200B}b".to_string(),
                    path: "/p\u{200B}k/a.yml".into(),
                }),
                &["a\u{200B}b", "/p\u{200B}k/a.yml"],
            ),
            (
                OperationFailure::DeployState(
                    crate::dotfile_service::DeployStateFailure::StoppedAfterRecording {
                        target: "/t\u{200B}x".into(),
                    },
                ),
                &["/t\u{200B}x"],
            ),
            (
                OperationFailure::UnusableDotfilesDirectory(
                    crate::package::collect::directory::TrackDirectoryRefusal::SharedWithPackages(
                        "/p\u{200B}k".into(),
                    ),
                ),
                &["/p\u{200B}k"],
            ),
            (
                OperationFailure::Stopped(crate::dotfile_service::DeployStop::Package {
                    name: "a\u{200B}b".to_string(),
                }),
                &["a\u{200B}b"],
            ),
            (
                OperationFailure::Track(Message::from(
                    Parts::new()
                        .text("Cannot track ")
                        .path(std::path::Path::new("/t\u{200B}x")),
                )),
                &["/t\u{200B}x"],
            ),
            (
                OperationFailure::NameShared {
                    shared: crate::package::port::SharedName {
                        name: "a\u{200B}b".to_string(),
                        written: "/p\u{200B}k/w.yml".into(),
                        directory: "/p\u{200B}k".into(),
                        conflicting_paths: vec!["/p\u{200B}k/w.yml".into()],
                    },
                    track: Some(crate::dotfile_service::track::UnrecordedTrack {
                        name: "a\u{200B}b".to_string(),
                        copy: "/p\u{200B}k/copy".into(),
                    }),
                },
                &[
                    "/p\u{200B}k/w.yml",
                    "a\u{200B}b",
                    "/p\u{200B}k",
                    "w.yml",
                    "/p\u{200B}k/copy",
                ],
            ),
            (
                OperationFailure::UnreadableSpec {
                    package_name: "a\u{200B}b".to_string(),
                    reason: Parts::new().text("unknown field 'bogus'").into(),
                },
                &["a\u{200B}b"],
            ),
        ];
        // A not-found failure, for each reason, with a hint naming a declaring
        // file and its `name:` value.
        let declared = vec![crate::package::port::NameDeclaration {
            path: "/h/p\u{200B}k/bar.yml".into(),
            name: "ze\u{200B}o".to_string(),
        }];
        let hinted: &[&str] = &["ze\u{200B}o", "p\u{200B}k/bar.yml", "ze\u{200B}o", "bar"];
        let not_found = [
            (NoSuchPackageReason::NotFound, hinted),
            (NoSuchPackageReason::MaybeInUnlistableDirectory, hinted),
            (NoSuchPackageReason::MaybeInUncheckableDirectory, hinted),
            (NoSuchPackageReason::NotLoaded, &["ze\u{200B}o"][..]),
            (
                NoSuchPackageReason::Ambiguous {
                    conflicting_paths: vec![
                        "/p\u{200B}k/ze.yml".into(),
                        "/p\u{200B}k/Ze.yaml".into(),
                    ],
                },
                &["ze\u{200B}o", "/p\u{200B}k", "ze.yml", "Ze.yaml"][..],
            ),
        ]
        .map(|(reason, values)| {
            (
                OperationFailure::NoSuchPackage {
                    name: "ze\u{200B}o".to_string(),
                    reason,
                    declared_by: declared.clone(),
                },
                values,
            )
        });
        for (failure, named) in named
            .iter()
            .map(|(f, n)| (f, *n))
            .chain(not_found.iter().map(|(f, n)| (f, *n)))
        {
            let message = failure.message();
            assert_eq!(crate::parts::values_of(&message), named, "{failure}");
        }
    }

    // Each operation failure that words a value from its own fields names it as
    // a part: a package, a requiring package, a spec's check command and a path.
    // Each value holds U+200B, so one flattened into the text fails `values_of`.
    #[test]
    fn an_operation_failure_names_each_of_its_own_values_as_a_part() {
        let installed = |required_by: Option<&str>| OperationFailure::NotInstalledAfterInstall {
            package_name: "p\u{200B}k".to_string(),
            check_command: "ch\u{200B}eck".to_string(),
            exit_code: Some(1),
            required_by: required_by.map(str::to_string),
            stdout: crate::commands::BoundedText::bound(b""),
            stderr: crate::commands::BoundedText::bound(b""),
        };
        let invalid = |action| OperationFailure::InvalidSpec {
            action,
            package_name: "p\u{200B}k".to_string(),
            issues: Vec::new(),
        };
        let uncreatable = |reason| OperationFailure::Uncreatable {
            package_name: "p\u{200B}k".to_string(),
            reason,
        };
        let cases: [(OperationFailure, &[&str]); 7] = [
            (installed(None), &["p\u{200B}k", "ch\u{200B}eck"]),
            (
                installed(Some("ap\u{200B}p")),
                &["p\u{200B}k", "ap\u{200B}p", "ch\u{200B}eck"],
            ),
            (invalid(SpecWrite::Create), &["p\u{200B}k"]),
            (invalid(SpecWrite::Update), &["p\u{200B}k"]),
            (uncreatable(Uncreatable::InvalidName), &["p\u{200B}k"]),
            (
                uncreatable(Uncreatable::OutsidePackageDirectory {
                    path: "/o\u{200B}t/p.yml".into(),
                    directory: "/p\u{200B}d".into(),
                }),
                &["p\u{200B}k", "/o\u{200B}t/p.yml", "/p\u{200B}d"],
            ),
            (
                uncreatable(Uncreatable::UnloadableFileName {
                    path: "/p\u{200B}d/.p.yml".into(),
                }),
                &["p\u{200B}k", "/p\u{200B}d/.p.yml"],
            ),
        ];
        for (failure, named) in cases {
            let message = failure.message();
            assert_eq!(crate::parts::values_of(&message), named, "{failure}");
        }
    }

    // A check command named by an install that did not take is bounded as
    // every spec command a sentence names is, so a long one cannot fill the
    // terminal or an MCP reply.
    #[test]
    fn a_check_command_after_an_install_is_bounded() {
        let long = "x".repeat(crate::commands::runner::MAX_BOUNDED_BYTES * 3);
        let failure = OperationFailure::NotInstalledAfterInstall {
            package_name: "pk".to_string(),
            check_command: long.clone(),
            exit_code: None,
            required_by: None,
            stdout: crate::commands::BoundedText::bound(b""),
            stderr: crate::commands::BoundedText::bound(b""),
        };

        let words = failure.to_string();

        assert!(words.contains("bytes elided"), "{words}");
        assert!(
            words.len() < crate::commands::runner::MAX_BOUNDED_BYTES + 200,
            "{}",
            words.len()
        );
    }

    // A spec write refused as unplaced, whole for each action, so a change to how
    // it is built cannot change its words.
    #[test]
    fn an_unplaced_spec_write_is_worded_whole() {
        let refused = |action| {
            OperationFailure::UnplacedSpec(UnplacedWrite {
                action,
                package_name: "myapp".to_string(),
                path: "/p\u{200B}k/myapp.yml".into(),
            })
            .to_string()
        };
        assert_eq!(
            refused(SpecWrite::Create),
            "Refusing to create 'myapp': selfie could not tell which spec directory \
             /p\u{200B}k/myapp.yml belongs in, so it could not compare it with the other specs, \
             and nothing was written"
        );
        assert_eq!(
            refused(SpecWrite::Update),
            "Refusing to update 'myapp': selfie could not tell which spec directory \
             /p\u{200B}k/myapp.yml belongs in, so it could not compare it with the other specs, \
             and nothing was written"
        );
    }
}

// A command that died on a signal has no exit code, and a failure must not
// invent one.
#[cfg(test)]
mod command_failed_tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt as _;

    fn failed(status: std::process::ExitStatus) -> OperationFailure {
        // The struct literal, not `from_parts`, which only the `with_mocks`
        // feature provides; a unit test must build without it.
        let output = crate::commands::CommandOutput {
            output: std::process::Output {
                status,
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
            duration: std::time::Duration::ZERO,
        };
        OperationFailure::command_failed(
            "install-x".to_string(),
            &crate::commands::StreamedOutput::new(crate::commands::StreamedExit::from_output(
                output,
            )),
        )
    }

    #[test]
    fn a_command_killed_by_a_signal_reports_no_exit_code() {
        // A raw wait status of 9 is death by SIGKILL; 3 << 8 is exit code 3.
        let killed = failed(std::process::ExitStatus::from_raw(9));
        let exited = failed(std::process::ExitStatus::from_raw(3 << 8));

        let code = |failure: &OperationFailure| match failure {
            OperationFailure::CommandError(CommandFailure::ExecutionFailed {
                exit_code, ..
            }) => *exit_code,
            other => panic!("expected an execution failure, got {other:?}"),
        };
        assert_eq!(code(&killed), None);
        assert!(!killed.to_string().contains("exit code"), "{killed}");
        // Control: a command that exited names its code.
        assert_eq!(code(&exited), Some(3));
        assert!(
            exited.to_string().ends_with("failed with exit code 3"),
            "{exited}"
        );
    }
}

// These run on tokio's paused clock, where time moves only once every task is
// idle, so a timeout that elapses shows the producer ran as far as it could.
// No fixture here runs a command or sleeps for real.
#[cfg(test)]
mod settle_tests {
    use super::*;
    use futures::StreamExt;
    use std::time::Duration;

    fn sender(tx: mpsc::Sender<PackageEvent>) -> EventSender {
        EventSender::new_with_context(
            tx,
            metadata::OperationType::DotfileDeploy,
            String::new(),
            "test".to_string(),
            OperationContext::default(),
        )
    }

    fn message(event: Option<PackageEvent>) -> String {
        match event {
            Some(PackageEvent::Trace { message, .. }) => message,
            other => panic!("expected a trace event, got {other:?}"),
        }
    }

    // This says whether `signal` is still unsent once every other task has run
    // as far as it can.
    async fn not_yet<T>(signal: &mut oneshot::Receiver<T>) -> bool {
        tokio::time::timeout(Duration::from_secs(1), signal)
            .await
            .is_err()
    }

    // This returns what `signal` carried, if it was sent by the time every other
    // task ran as far as it can.
    async fn arrives<T>(signal: &mut oneshot::Receiver<T>) -> Option<T> {
        tokio::time::timeout(Duration::from_secs(1), signal)
            .await
            .ok()?
            .ok()
    }

    // Repeated so that an unbiased select, which answers a settle before a
    // buffered event half the time, fails here too.
    #[tokio::test(start_paused = true)]
    async fn a_settle_waits_until_the_consumer_asks_after_the_last_event() {
        for _ in 0..32 {
            let (passed_tx, mut passed) = oneshot::channel();
            let mut stream = create_settling_event_stream(move |tx, settle| async move {
                let sender = sender(tx);
                sender.send_trace("a").await;
                sender.send_trace("b").await;
                let _ = passed_tx.send(settle.settled(&CancellationToken::new()).await);
                sender.send_trace("c").await;
            });

            assert!(
                not_yet(&mut passed).await,
                "settled before anything was read"
            );
            assert_eq!(message(stream.next().await), "a");
            assert!(not_yet(&mut passed).await, "settled with b unread");
            assert_eq!(message(stream.next().await), "b");
            assert!(
                not_yet(&mut passed).await,
                "settled before the consumer asked again"
            );
            assert_eq!(message(stream.next().await), "c");
            assert_eq!(passed.try_recv(), Ok(SettleOutcome::CaughtUp));
            assert!(stream.next().await.is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_whose_settle_is_dropped_yields_every_event() {
        let stream = create_settling_event_stream(|tx, settle| async move {
            drop(settle);
            let sender = sender(tx);
            for n in 0..40 {
                sender.send_trace(n).await;
            }
        });

        let messages: Vec<String> = stream
            .map(|event| message(Some(event)))
            .collect::<Vec<_>>()
            .await;

        assert_eq!(messages, (0..40).map(|n| n.to_string()).collect::<Vec<_>>());
    }

    // A settle asked for before the stream is dropped, and one asked for after,
    // both return. The race where a request lands after the drop has drained the
    // channel needs two threads, so no test here reaches it.
    #[tokio::test(start_paused = true)]
    async fn a_settle_returns_once_the_stream_is_dropped() {
        for asked_after_drop in [false, true] {
            let (go_tx, go) = oneshot::channel::<()>();
            let (returned_tx, mut returned) = oneshot::channel();
            let mut stream = create_settling_event_stream(move |tx, settle| async move {
                sender(tx).send_trace("a").await;
                if asked_after_drop {
                    let _ = go.await;
                }
                let _ = returned_tx.send(settle.settled(&CancellationToken::new()).await);
            });

            assert_eq!(message(stream.next().await), "a");
            drop(stream);
            let _ = go_tx.send(());

            assert_eq!(
                arrives(&mut returned).await,
                Some(SettleOutcome::Dropped),
                "asked after the drop: {asked_after_drop}"
            );
        }
    }

    // A consumer that holds the stream without reading it cannot hold the run
    // past a cancellation. The second wait finds the first one's request still
    // in the channel, so it is the send that has to give way to the token.
    #[tokio::test(start_paused = true)]
    async fn a_canceled_token_ends_a_settle_the_consumer_never_answers() {
        let token = CancellationToken::new();
        let run_token = token.clone();
        let (returned_tx, mut returned) = oneshot::channel();
        let _stream = create_settling_event_stream(move |tx, settle| async move {
            sender(tx).send_trace("a").await;
            let first = settle.settled(&run_token).await;
            let second = settle.settled(&run_token).await;
            let _ = returned_tx.send((first, second));
        });

        assert!(not_yet(&mut returned).await, "settled with nothing read");
        token.cancel();

        assert_eq!(
            arrives(&mut returned).await,
            Some((SettleOutcome::Canceled, SettleOutcome::Canceled))
        );
    }

    // A canceled run never settles as caught up, even when the consumer has
    // answered too. Repeated so that an unbiased select, which picks between
    // ready arms at random, fails here too.
    #[tokio::test(start_paused = true)]
    async fn a_canceled_run_settles_as_canceled_when_the_consumer_has_answered() {
        for _ in 0..32 {
            let token = CancellationToken::new();
            let run_token = token.clone();
            let (returned_tx, mut returned) = oneshot::channel();
            let mut stream = create_settling_event_stream(move |_tx, settle| async move {
                let _ = returned_tx.send(settle.settled(&run_token).await);
            });

            assert!(not_yet(&mut returned).await, "settled with nothing read");
            token.cancel();
            // Answers the waiting request before the producer runs again.
            assert!(stream.next().await.is_none());

            assert_eq!(arrives(&mut returned).await, Some(SettleOutcome::Canceled));
        }
    }

    // Every dependency failure's sentence, whole, as the failure that carries it
    // writes it, so a change to how they are built cannot change their words.
    #[test]
    fn a_dependency_failures_sentences_are_worded_whole() {
        let reason = "Parse error in package `b` from /p/b.yml: the package file could not be read";
        let cases = [
            (
                DependencyFailure::CircularDependency {
                    package_name: "a".to_string(),
                    cycle: vec!["a".to_string(), "b".to_string(), "a".to_string()],
                },
                "Dependency error: Circular dependency detected for package `a`: a -> b -> a"
                    .to_string(),
            ),
            (
                DependencyFailure::MissingDependency {
                    package_name: "a".to_string(),
                    dependency_name: "b".to_string(),
                },
                "Dependency error: Package `a` depends on `b`, which was not found".to_string(),
            ),
            (
                DependencyFailure::UnreadableSpec {
                    package_name: "b".to_string(),
                    required_by: Some("a".to_string()),
                    reason: Parts::new().text(reason).into(),
                },
                format!(
                    "Dependency error: Package `a` depends on `b`, which carries a spec selfie will \
                     not read, so its dependencies are unknown: {reason}"
                ),
            ),
            (
                DependencyFailure::UnreadableSpec {
                    package_name: "b".to_string(),
                    required_by: None,
                    reason: Parts::new().text(reason).into(),
                },
                format!(
                    "Dependency error: Package `b` carries a spec selfie will not read, so its \
                     dependencies are unknown: {reason}"
                ),
            ),
        ];
        for (failure, sentence) in cases {
            assert_eq!(
                OperationFailure::DependencyError(failure).to_string(),
                sentence
            );
        }
    }

    // Every name a dependency failure gives is a name part, and an unreadable
    // spec's reason keeps the parts of the failure it came from, so a value
    // holding U+200B never sits inside selfie's words.
    #[test]
    fn a_dependency_failure_names_its_values_as_parts() {
        use crate::parts::Part;

        let reason: Message = Parts::new()
            .text("Parse error in package `")
            .name("b\u{200B}")
            .text("` from ")
            .path(std::path::Path::new("/p\u{200B}k/b.yml"))
            .into();
        let cases = [
            (
                DependencyFailure::CircularDependency {
                    package_name: "a\u{200B}".to_string(),
                    cycle: vec!["a\u{200B}".to_string(), "b\u{200B}".to_string()],
                },
                vec![
                    ("name", "a\u{200B}"),
                    ("name", "a\u{200B}"),
                    ("name", "b\u{200B}"),
                ],
            ),
            (
                DependencyFailure::MissingDependency {
                    package_name: "a\u{200B}".to_string(),
                    dependency_name: "b\u{200B}".to_string(),
                },
                vec![("name", "a\u{200B}"), ("name", "b\u{200B}")],
            ),
            (
                DependencyFailure::UnreadableSpec {
                    package_name: "b\u{200B}".to_string(),
                    required_by: Some("a\u{200B}".to_string()),
                    reason: reason.clone(),
                },
                vec![
                    ("name", "a\u{200B}"),
                    ("name", "b\u{200B}"),
                    ("name", "b\u{200B}"),
                    ("path", "/p\u{200B}k/b.yml"),
                ],
            ),
            (
                DependencyFailure::UnreadableSpec {
                    package_name: "b\u{200B}".to_string(),
                    required_by: None,
                    reason,
                },
                vec![
                    ("name", "b\u{200B}"),
                    ("name", "b\u{200B}"),
                    ("path", "/p\u{200B}k/b.yml"),
                ],
            ),
        ];
        // A value written as text has no part, so it is missing from the list.
        for (failure, expected) in cases {
            let kinds: Vec<(&str, String)> = failure
                .parts()
                .into_iter()
                .filter_map(|part| match part {
                    Part::Name(value) => Some(("name", value.to_string())),
                    Part::Path(value) => Some(("path", value.display().to_string())),
                    Part::Foreign(value) => Some(("foreign", value.to_string())),
                    Part::Output(value) => Some(("output", value.to_string())),
                    Part::SpecCommand(value) => Some(("spec command", value.as_str().to_string())),
                    Part::Text(_) | Part::Command(_) => None,
                })
                .collect();
            let expected: Vec<(&str, String)> = expected
                .into_iter()
                .map(|(kind, value)| (kind, value.to_string()))
                .collect();
            assert_eq!(kinds, expected, "{failure}");
        }
    }

    // A dependency failure, alone or carried by the failure that holds it, says
    // "Dependency error: " once, since the frame belongs to the dependency
    // failure alone.
    #[test]
    fn a_dependency_error_says_so_once() {
        let dependency = || DependencyFailure::MissingDependency {
            package_name: "a".to_string(),
            dependency_name: "b".to_string(),
        };

        assert_eq!(
            dependency()
                .to_string()
                .matches("Dependency error: ")
                .count(),
            1
        );
        assert_eq!(
            OperationFailure::DependencyError(dependency())
                .to_string()
                .matches("Dependency error: ")
                .count(),
            1
        );
    }
}

// The `tracing` mirror of a command's output is an egress of its own, so it
// records the pipe and the text's length and never the text.
#[cfg(test)]
mod info_tracing_tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn send_info_logs_the_length_and_never_the_text() {
        const SECRET: &str = "s3cr3t-v4lue-DO-NOT-LEAK";
        let line = format!("TOKEN={SECRET}");
        let (tx, mut rx) = mpsc::channel(2);
        let sender = EventSender::new_with_context(
            tx,
            metadata::OperationType::PackageInstall,
            "p".to_string(),
            "test".to_string(),
            OperationContext::default(),
        );
        let log = test_common::capture_tracing(tracing::Level::INFO);

        sender
            .send_info(StepId::from_raw(1), ConsoleOutput::Stdout(line.clone()))
            .await;

        let logged = log.text();
        test_common::assert_secret_free(&logged, SECRET, "the tracing log");
        assert!(
            logged.contains(&format!("text_len={}", line.len())),
            "the length was not logged: {logged}"
        );
        assert!(logged.contains("stream=\"stdout\""), "{logged}");
        // Positive control: the event itself still carries the text, for the
        // adapter that shows it.
        let event = rx.recv().await;
        assert!(format!("{event:?}").contains(SECRET), "{event:?}");
    }
}
