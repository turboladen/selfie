//! DotfileService port (trait) for dotfile deployment operations
//!
//! This module defines the hexagonal architecture port for dotfile deployment.
//! The [`DotfileService`] trait abstracts dotfile deployment, allowing
//! different implementations and enabling comprehensive testing through mocking.

use std::future::Future;
use std::sync::Arc;

use crate::fs::FileMode;
use crate::namespace::NamespaceValidationError;
use crate::package::event::{
    ConflictReport, DotfileSource, EventStream, ModeDifference, Settle, SettleOutcome,
};
use tokio_util::sync::CancellationToken;

/// The user's chosen resolution for a dotfile conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictResolution {
    /// Overwrite the target with the source (repo wins).
    Accept,
    /// Keep the target as-is and skip this dotfile.
    Skip,
}

/// What a conflict resolver is given to decide with.
///
/// Ordinary files carry the report of the conflict. Secret-bearing files carry the two
/// values plus a summary that describes their shape without revealing either.
///
/// The values reach the resolver and nothing else. The resolver is an optional
/// dependency the calling adapter injects, so an adapter that supplies none —
/// the MCP server, for instance — cannot receive secret content at all. That is
/// what makes an opt-in reveal safe to offer without it becoming a leak into
/// structured output.
pub enum ConflictDetail<'a> {
    /// A repository file's conflict, and the repository path it came from.
    File {
        /// Where the content comes from.
        source: &'a DotfileSource,
        /// The report the conflict's event carries when it is not accepted. It says
        /// whether the entry is private.
        report: &'a ConflictReport,
        /// How the target's mode differs from the one the entry names. An Accept sets
        /// it. A Skip sets it only when that gives no permission.
        mode: Option<ModeDifference>,
    },
    /// The two candidate contents, plus a non-revealing structural summary.
    ///
    /// Borrowed rather than owned. This does not stop a resolver copying the
    /// values — the CLI's reveal path necessarily does, to show them to a human.
    /// What it buys is that the values are never moved wholesale across the
    /// `'static` boundary the blocking resolver call requires, so the only copy
    /// that exists is one an adapter took deliberately.
    Secret {
        /// Where the content comes from: the command, or the template and its
        /// var names.
        source: &'a DotfileSource,
        /// The structural summary, which reveals neither value.
        summary: &'a str,
        /// The resolved content an Accept would write.
        incoming: &'a [u8],
        /// The target's bytes as read. A target that could not be read is refused
        /// and never reaches a resolver, so an empty slice is an empty file.
        current: &'a [u8],
        /// The mode, as for [`File`](Self::File).
        mode: Option<ModeDifference>,
    },
}

/// Port for resolving dotfile conflicts interactively.
///
/// The library calls [`resolve`](ConflictResolver::resolve) when a conflict is
/// detected. The CLI adapter prompts the user with `dialoguer`; tests can return
/// a fixed answer; the MCP server supplies no resolver at all.
pub trait ConflictResolver: Send + Sync {
    /// Decide what to do about the conflict at `target`.
    ///
    /// [`Accept`](ConflictResolution::Accept) overwrites the target as `detail`
    /// showed it; a target that changes before the write may be settled by what it
    /// then holds rather than overwritten.
    /// [`Skip`](ConflictResolution::Skip) keeps it, and the conflict is then
    /// reported with `declined` set, which tells a consumer the conflict was
    /// already put to whoever decides and need not be shown again. So return
    /// `Skip` only after presenting the conflict; a prompt dismissed,
    /// interrupted or left unanswered once the conflict is shown is a `Skip`.
    /// A resolver that cannot present conflicts should not be supplied. A
    /// conflict a resolver gave no answer for, as when it panicked, is reported
    /// undeclined and skipped.
    ///
    /// Called only once the run's event stream has handed over every event sent
    /// before the conflict and its consumer has asked for the next. A consumer
    /// that handles each event before asking for the next has then handled
    /// them all. A consumer that reads ahead of what it has handled gets no
    /// such guarantee. Not called at all once the run is canceled or its stream
    /// is dropped: the conflict then goes unasked.
    fn resolve(&self, target: &str, detail: ConflictDetail<'_>) -> ConflictResolution;

    /// Hear the entries a deploy is about to walk, before any of them can be
    /// put to [`resolve`](ConflictResolver::resolve). Called once per run, on
    /// the library's task, just before the run announces the same entries as a
    /// [`PackageEvent::DotfileEntriesPlanned`](crate::package::event::PackageEvent::DotfileEntriesPlanned)
    /// event. Must return promptly. Does nothing unless implemented.
    fn planned(&self, _entries: &[crate::package::event::PlannedEntry]) {}
}

/// What came of putting a conflict to a resolver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asked {
    /// The resolver answered.
    Answered(ConflictResolution),
    /// Nobody answered: the resolver panicked, or nothing read the stream, so
    /// it was not asked.
    Unanswered,
    /// The run was canceled before the resolver was asked.
    Canceled,
}

/// Put a conflict to `resolver` off the async runtime, since a resolver
/// blocks on whoever decides, and say what came of it. `ask` builds the detail
/// and calls the resolver.
pub(crate) async fn put_to_resolver<F>(
    resolver: &Arc<dyn ConflictResolver>,
    settle: &Settle,
    token: &CancellationToken,
    ask: F,
) -> Asked
where
    F: FnOnce(&dyn ConflictResolver) -> ConflictResolution + Send + 'static,
{
    // A resolver runs on a blocking thread and may present output, which would
    // interleave with a consumer still rendering earlier events. With nothing
    // reading the stream, there is nobody to present the conflict to.
    match settle.settled(token).await {
        SettleOutcome::CaughtUp => {}
        SettleOutcome::Canceled => return Asked::Canceled,
        SettleOutcome::Dropped => return Asked::Unanswered,
    }
    let resolver = Arc::clone(resolver);
    tokio::task::spawn_blocking(move || ask(resolver.as_ref()))
        .await
        .map_or(Asked::Unanswered, Asked::Answered)
}

/// Options for dotfile deploy operations
#[derive(Clone, Default)]
pub struct DeployOptions {
    /// Show what would change without writing
    pub dry_run: bool,
    /// Auto-accept overwrite for conflicts (--yes flag), except one whose content
    /// may be a credential; see `conflict_resolver`.
    pub auto_accept: bool,
    /// Interactive conflict resolver. When set, a conflict is put to it first.
    /// A conflict it answers Skip for is reported as a `DotfileConflict` event
    /// marked `declined`, and skipped; a consumer whose resolver showed it need
    /// not show it again. A conflict it gives no answer for is reported
    /// undeclined, and skipped.
    ///
    /// For an ordinary repository-file conflict this is ignored when
    /// `auto_accept` is true. For a
    /// [private](crate::package::DotfileEntry::private_because) entry it is the **only**
    /// way to accept an overwrite: `auto_accept` is not consulted there at all, so
    /// a caller that supplies no resolver always gets the conflict reported and
    /// skipped.
    ///
    /// With a resolver, the run waits at each conflict until the stream's
    /// consumer has taken every earlier event and asked for the next. A
    /// consumer that keeps the stream but stops reading it holds the run there.
    /// Dropping the stream ends the wait and leaves the conflict unasked;
    /// canceling the run ends the wait and stops the run at that entry.
    pub conflict_resolver: Option<Arc<dyn ConflictResolver>>,
}

impl std::fmt::Debug for DeployOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeployOptions")
            .field("dry_run", &self.dry_run)
            .field("auto_accept", &self.auto_accept)
            .field(
                "conflict_resolver",
                &self.conflict_resolver.as_ref().map(|_| "<resolver>"),
            )
            .finish()
    }
}

/// Port for dotfile deployment operations (Hexagonal Architecture)
///
/// This trait abstracts dotfile deployment operations to allow different
/// implementations and enable comprehensive testing through mocking.
///
/// Operations:
/// - `deploy_all` / `deploy` — Deploy dotfiles to target locations
/// - `check_drift` / `check_drift_of` — Detect changes since last deploy
/// - `list` / `list_of` — Every dotfile entry declared, without running anything
/// - `track_standalone` — Start tracking a file as a standalone dotfile
/// - `track_for_package` — Add a file to an existing package's dotfiles
#[cfg_attr(any(test, feature = "with_mocks"), mockall::automock)]
pub trait DotfileService: Send + Sync {
    /// Deploy all dotfiles from all packages
    fn deploy_all(&self, options: DeployOptions) -> impl Future<Output = EventStream> + Send;

    /// Deploy dotfiles for a specific package
    fn deploy(
        &self,
        name: &str,
        options: DeployOptions,
    ) -> impl Future<Output = EventStream> + Send;

    /// Check for drift between deployed files and repo sources
    fn check_drift(&self) -> impl Future<Output = EventStream> + Send;

    /// Check the one spec `name` names, package or standalone, for drift.
    ///
    /// The name is a spec file's name, ignoring case. Reports that spec's entries
    /// and the orphans recorded for it, and counts nothing about any other spec.
    /// A name no usable spec has fails as it does for [`deploy`](Self::deploy). A
    /// spec with no dotfiles in this environment is a warning, and its orphans are
    /// still reported.
    fn check_drift_of(&self, name: &str) -> impl Future<Output = EventStream> + Send;

    /// Every dotfile entry declared across both directories.
    ///
    /// Reads files and runs nothing, so it cannot leak a provider's secret or
    /// raise an authentication prompt. A spec that did not parse is reported as
    /// [`SpecSkipped`](crate::package::event::PackageEvent::SpecSkipped) rather
    /// than dropped, because a listing missing a package silently is one the
    /// caller reads as the whole picture.
    fn list(&self) -> impl Future<Output = EventStream> + Send;

    /// The dotfile entries declared by the one spec `name` names, package or
    /// standalone.
    ///
    /// The name is a spec file's name, ignoring case. The listing is empty when
    /// the spec declares no dotfiles. A name no usable spec has fails as it does
    /// for [`deploy`](Self::deploy).
    fn list_of(&self, name: &str) -> impl Future<Output = EventStream> + Send;

    /// Track a file as a standalone dotfile.
    ///
    /// Copies the file at `target_path` into the dotfiles directory under a new
    /// spec named `name`, writes the spec, and records initial deploy state.
    ///
    /// The writes are ordered so a failure leaves nothing to clean up: a refused
    /// copy writes no spec, and a spec that cannot be saved has the copy removed
    /// again. There are two partial outcomes. When the deploy state cannot be
    /// written, the copy and the entry are correct, the failure names both, and a
    /// deploy records the deployment. When another spec takes `name` while this one
    /// is written, the copy stays, because either spec may use it, and so does any
    /// spec that was written; the failure says what is there. The deployment is not
    /// recorded, and a deploy records it once one file claims the name. A second
    /// call is refused: the spec is there.
    ///
    /// # Errors
    ///
    /// [`NamespaceValidationError`] when a spec in the package directory or the
    /// dotfiles directory claims `name`, or when selfie cannot read one of those
    /// directories and so cannot tell. No event is sent and nothing is written.
    fn track_standalone(
        &self,
        name: &str,
        target_path: &str,
        mode: TrackMode,
    ) -> impl Future<Output = Result<EventStream, NamespaceValidationError>> + Send;

    /// Add a file to an existing package's dotfiles.
    ///
    /// Copies the file at `target_path` into the package's directory beside the
    /// YAML, adds a `dotfiles` entry, saves it, and records initial deploy state.
    ///
    /// Orders its writes and reports an unrecorded deployment as
    /// [`track_standalone`](Self::track_standalone) does. A second call reports the
    /// target as already tracked and records nothing, so only a deploy finishes an
    /// unrecorded track — unless the target rule refuses it, which an existing entry
    /// with a relative or `~user/…` target meets before that answer.
    fn track_for_package(
        &self,
        package_name: &str,
        target_path: &str,
        mode: TrackMode,
    ) -> impl Future<Output = EventStream> + Send;
}

/// The `mode` a track gives the entry it writes.
///
/// A track that finds the file already tracked writes nothing, so it fails when
/// this asks for a mode the entry does not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrackMode {
    /// The file's own mode, when only its owner has any access or when a new file
    /// would not get that mode by itself. No `mode` otherwise.
    #[default]
    Detect,
    /// This mode, whatever the file's is.
    Set(FileMode),
    /// No `mode`, whatever the file's is.
    Omit,
}
