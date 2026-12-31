//! Turning a library [`EventStream`] into terminal output, the same way for every
//! CLI command.
//!
//! Every command goes through [`EventProcessor::process_events`], passing a
//! handler that returns `true` for an event it rendered itself and `false` to
//! take the default rendering.

use crate::received;
use crate::terminal_text::{
    Command, DisplayPath, Literal, Name, Output, Prose, Shown, Word, lit, noted, shown,
};
use futures::StreamExt;
use selfie::commands::{LONGEST_WORD, LineCut};
use selfie::package::{
    event::{
        BulkOutcome, CollectionRefusal, ConflictReport, ConsoleOutput, DotfileSource, DriftType,
        EventStream, LeftOut, NotDeployedReason, OperationInfo, OperationResult, OperationSuccess,
        OperationType, Outcome, PackageEvent, RefusedPackage, Settled, SkipReason, StepId,
        StepKind, Warning,
    },
    port::{PackageError, PackageParseKind},
};
use selfie::parts::{Composed, GlobalOptions, Message, SuggestedCommand};
use std::sync::{Arc, Mutex};

use crate::display_manager::Channel;
use crate::display_manager::{Diff, DisplayManager, ErrorDetail, StderrCopy};
use crate::entry_rows::{EntryOutcome, EntryRow, under_row};
use crate::source_paths;

/// How a command's run ended, as the process reports it.
///
/// | code | meaning |
/// | ---- | ------- |
/// | 0    | clean |
/// | 1    | failed, or refused part of its work; for `package check`, also a command that timed out or could not be started |
/// | 2    | usage error: a bad command line, or a prompt with no terminal |
/// | 3    | finished with something to report: a finding, or a package it could not answer for |
/// | 130  | canceled (128 + SIGINT) |
///
/// Exits compare by how much they say about the run, so the `max` of several
/// results is the one a run made of them reports: clean, then found, failed,
/// usage, and canceled highest. A failure outranks a finding and a finding a
/// clean result. A usage error ranks above a failure because it stopped the
/// run before it could fail or finish, and a cancel above everything because it
/// is how the run ended.
// A new code takes the next free value in 3-63, never 64-78 (`sysexits.h`) or
// 126 and up (reserved by the shell), and no code is renumbered or reused. The
// README's exit-code table is the public contract and changes with this enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(crate) enum Exit {
    /// Did everything asked, and found nothing to report.
    Clean,
    /// Finished with something to report: what it was asked to look for, or a
    /// package it could not answer for.
    Found,
    /// Failed, refused part of its work, or ended without saying how it went.
    Failed,
    /// Needed an answer and had no terminal to ask on.
    Usage,
    /// Interrupted.
    Canceled,
}

impl Exit {
    // No wildcard, so a new variant has to be ranked here.
    fn rank(self) -> u8 {
        match self {
            Exit::Clean => 0,
            Exit::Found => 1,
            Exit::Failed => 2,
            Exit::Usage => 3,
            Exit::Canceled => 4,
        }
    }

    /// The process exit code.
    pub(crate) fn code(self) -> i32 {
        match self {
            Exit::Clean => 0,
            Exit::Failed => 1,
            Exit::Usage => 2,
            Exit::Found => 3,
            // 128 + 2 (SIGINT), the Unix convention for Ctrl+C termination.
            Exit::Canceled => 130,
        }
    }
}

impl Ord for Exit {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.rank().cmp(&other.rank())
    }
}

impl PartialOrd for Exit {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl From<Outcome> for Exit {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Clean => Exit::Clean,
            Outcome::Found => Exit::Found,
            Outcome::Failed => Exit::Failed,
        }
    }
}

/// What processing a stream decided.
#[derive(Debug, Clone)]
pub struct EventProcessingResult {
    /// How the run ended.
    pub exit: Exit,
}

/// The package whose dotfiles an install is deploying, as its spec's file name
/// spells it. Clones share it.
#[derive(Debug, Clone, Default)]
pub(crate) struct PackageUnderway(Arc<Mutex<Option<String>>>);

impl PackageUnderway {
    /// The package, or `None` before the first.
    pub(crate) fn name(&self) -> Option<String> {
        self.0.lock().ok()?.clone()
    }

    fn begin(&self, name: &str) {
        if let Ok(mut package) = self.0.lock() {
            *package = Some(name.to_string());
        }
    }
}

/// Whether the conflict diff of a private entry is shown.
#[derive(Debug, Clone)]
pub(crate) enum PrivateDiffs {
    Shown,
    Hidden,
    /// Hidden in a run of `package install`, which has no flag that shows it.
    HiddenByInstall(PackageUnderway),
}

impl PrivateDiffs {
    /// Print on `display` what goes under the row of the conflict `report` describes.
    pub(crate) fn print_under_row(&self, report: &ConflictReport, display: &DisplayManager) {
        let diff = match report {
            // The user's own terminal, so the diff is whole: neither masked nor cut.
            ConflictReport::Diff(diff) => Diff::new(diff.as_str()),
            ConflictReport::Private { diff, .. } => match self {
                Self::Shown => Diff::new(diff.as_str()),
                Self::Hidden => {
                    print_hidden(report, display);
                    display.println(lit!("  pass --show-private-diffs to show the diff"));
                    return;
                }
                Self::HiddenByInstall(package) => {
                    print_hidden(report, display);
                    // Only ever a command for this one package: without a name it
                    // would print the private diffs of every spec.
                    if let Some(command) = package
                        .name()
                        .and_then(|name| show_diffs_of(&name, display.global_options()))
                    {
                        display
                            .println(noted(shown!("  show the diff with: {}", command), &command));
                    }
                    return;
                }
            },
            ConflictReport::Hidden { .. } => Diff::new(&report.to_string()),
        };
        display.print_diff(diff);
    }
}

// Prints what a conflict's report says of content it hides.
fn print_hidden(report: &ConflictReport, display: &DisplayManager) {
    // Not as a diff, which would indent the summary a second time.
    display.println(Shown::from(Prose::new(&report.to_string())));
}

// The command that shows the private diffs of the package `name` alone, or `None`
// when no shell word can carry the name. It is a dry run, since a user who only
// looks at a diff has not asked for anything to be written.
fn show_diffs_of(name: &str, options: &GlobalOptions) -> Option<Command> {
    crate::formatters::selfie_command(
        options,
        lit!("dotfiles deploy"),
        [
            Word::Literal(lit!("--dry-run --show-private-diffs")),
            Word::Operand(name),
        ],
    )
}

/// A reusable event processor for handling package operation events
///
/// This processor standardizes how events from the selfie library are handled
/// and displayed in the CLI, reducing boilerplate across different commands.
#[derive(Debug)]
pub struct EventProcessor {
    display: DisplayManager,
    partial: PartialLines,
    private_diffs: PrivateDiffs,
}

impl EventProcessor {
    /// Create a new event processor with the given display manager
    pub fn new(display: DisplayManager) -> Self {
        Self {
            display,
            partial: PartialLines::default(),
            private_diffs: PrivateDiffs::Hidden,
        }
    }

    /// Show or hide the conflict diffs of private entries.
    /// They are hidden unless this says otherwise.
    pub(crate) fn with_private_diffs(self, private_diffs: PrivateDiffs) -> Self {
        Self {
            private_diffs,
            ..self
        }
    }

    /// Process events from the stream with a custom event handler
    ///
    /// This allows commands to provide custom handling for specific event types
    /// while still getting the default behavior for standard events.
    ///
    /// The custom handler should return:
    /// - `true` if the event was handled (skip default handling)
    /// - `false` to use default handling for the event
    pub async fn process_events<F>(
        mut self,
        mut stream: EventStream,
        mut custom_handler: F,
    ) -> EventProcessingResult
    where
        F: FnMut(&PackageEvent) -> bool,
    {
        let mut ending = None;

        while let Some(event) = stream.next().await {
            // Scored before the custom handler, which may claim either event: the
            // exit code is the library's verdict, whoever renders it.
            // A step still open when the operation ends is cleared without a
            // result line, before anything renders the ending: only its own end
            // event says how it went. A step's unfinished lines print before
            // either, so they still carry the step's label and join its tail.
            let canceled = match &event {
                PackageEvent::Completed { result, .. } => {
                    ending = Some(Exit::from(result.outcome()));
                    self.flush(None);
                    self.display.clear_waiting();
                    false
                }
                PackageEvent::Canceled { .. } => {
                    ending = Some(Exit::Canceled);
                    self.flush(None);
                    self.display.clear_waiting();
                    true
                }
                PackageEvent::StepEnded { step, .. } => {
                    self.flush(Some(*step));
                    false
                }
                // Noted before the custom handler too, which may claim a warning:
                // the failure that follows depends on it.
                PackageEvent::Warning {
                    warning: Warning::OutputLost(_),
                    ..
                } => {
                    self.display.output_lost();
                    false
                }
                _ => false,
            };

            if !custom_handler(&event) {
                self.handle_event(event);
            }

            // Nothing after a cancellation is read, whoever rendered it.
            if canceled {
                break;
            }
        }

        self.flush(None);
        // A stream that ends without saying how the operation went, as one does when
        // the task running it panics, is a failure: nothing reported the work done.
        let exit = ending.unwrap_or_else(|| {
            self.display
                .print_error(lit!("The operation ended without reporting a result"));
            Exit::Failed
        });

        self.display.finish();

        EventProcessingResult { exit }
    }

    /// Print the unfinished lines of step `only`, or of every step when `only`
    /// is `None`.
    fn flush(&mut self, only: Option<StepId>) {
        for open in self.partial.take(only) {
            self.display.command_output(
                open.step,
                open.channel,
                open.start,
                Output::line(&open.text),
            );
            self.display
                .stream_ended(open.step, open.channel, open.streamed, open.lossy);
        }
    }

    /// Render one event the default way.
    fn handle_event(&mut self, event: PackageEvent) {
        // A line that names a source prints with its heading as one block, so a
        // conflict prompt printing on the service's thread cannot land between
        // them.
        let _block = matches!(
            event,
            PackageEvent::DotfileDeployed { .. }
                | PackageEvent::DotfileSkipped { .. }
                | PackageEvent::DotfileConflict { .. }
                | PackageEvent::DotfileOrphaned { .. }
                | PackageEvent::DotfileDriftDetected { .. }
                | PackageEvent::DotfileModeSet { .. }
                | PackageEvent::DotfileModePending { .. }
        )
        .then(|| self.display.hold_block());
        match event {
            // The header and every local step are commentary on a run, shown only
            // under `--verbose`. A step waiting on something outside selfie shows
            // at every verbosity. No command changes this for itself.
            PackageEvent::Started { operation_info } => {
                if self.display.is_verbose() {
                    self.display.print_run_note(started_line(&operation_info));
                }
            }

            PackageEvent::Progress { kind, message, .. } => match kind {
                StepKind::Waiting(step) => {
                    self.display
                        .start_waiting(step, received::composed(&message));
                }
                StepKind::Local => self.display.print_status(received::composed(&message)),
            },

            PackageEvent::StepEnded { step, ending, .. } => {
                self.display.end_waiting(step, ending);
            }

            // A configured command's own output is not the answer: stderr, and at
            // default verbosity only as the waiting spinner's latest line. A read
            // ends wherever the pipe did, so only its complete lines print here.
            PackageEvent::Info { step, output, .. } => {
                let channel = channel_of(&output);
                for piece in self.partial.push(step, channel, output.text()) {
                    match piece {
                        Piece::Line(line, start) => {
                            self.display
                                .command_output(step, channel, start, Output::line(&line));
                        }
                        Piece::Frame(frame) => {
                            self.display.command_frame(step, Output::unfinished(&frame));
                        }
                    }
                }
            }

            PackageEvent::Trace { message, .. } => {
                tracing::trace!("{}", message);
            }

            PackageEvent::Debug { message, .. } => {
                tracing::debug!("{}", message);
            }

            // One line per skipped file, whatever the reason. A source window
            // belongs to a command asked about one spec: `deploy` over N unparsable
            // specs would print N windows, which is the output that made
            // `package list` unreadable, and each is text from a file the reader
            // never asked about.
            PackageEvent::SpecSkipped { error, .. } => {
                self.display.print_warning(received::skipped_spec(&error));
            }

            PackageEvent::CollisionsUnchecked { sources, .. } => {
                self.display
                    .print_warning(received::collisions_unchecked(&sources));
            }

            PackageEvent::PackagesRefused {
                reason, packages, ..
            } => {
                for line in refused_packages_lines(&reason, &packages, self.display.is_verbose()) {
                    self.display.print_warning(line);
                }
            }

            PackageEvent::Unvalidated { refusal, .. } => {
                self.display.print_warning(unvalidated_line(&refusal));
            }

            // A warning leaves the exit code to the run's result.
            PackageEvent::Warning { warning, .. } => {
                self.display.print_warning(received::composed(&warning));
            }

            // The run's result counts each, so the exit code comes from there.
            PackageEvent::DotfileRefused { refusal, .. } => {
                source_paths::head_package(&self.display, Channel::Stderr);
                self.display
                    .print_warning(received::composed(&refusal.message));
            }
            PackageEvent::DotfileFailed { failure, .. } => {
                source_paths::head_package(&self.display, Channel::Stderr);
                self.display
                    .print_error(received::composed(&failure.message));
            }

            PackageEvent::Completed {
                operation_info,
                result,
            } => self.print_completed(&operation_info, result),

            PackageEvent::Canceled { reason, .. } => {
                self.display.print_warning(received::composed(&reason));
            }

            // The recommended package's install command is its own waiting step,
            // which names it; this announcement is detail.
            PackageEvent::RecommendStarted { recommend_name, .. } => {
                self.display.print_status(shown!(
                    "Installing recommended: {}",
                    Name::new(&recommend_name)
                ));
            }

            // `print_success` and `print_warning` add the line's mark, so the
            // message carries none of its own.
            PackageEvent::RecommendSucceeded { recommend_name, .. } => {
                self.display.print_success(Name::new(&recommend_name));
            }

            PackageEvent::RecommendFailed {
                recommend_name,
                error,
                ..
            } => {
                self.display.print_warning(shown!(
                    "{} failed: {}",
                    Name::new(&recommend_name),
                    received::failure(&error)
                ));
            }

            // Shown at every verbosity, not through `print_status`: a run that
            // skips a check or an install says why, by the maintainer's choice
            // that refines what the output contract hides by default.
            PackageEvent::SettledEarlier {
                package_name,
                settled,
                ..
            } => {
                self.display
                    .print_progress(settled_earlier_line(&package_name, settled));
            }

            PackageEvent::BulkInstallOutcome {
                package_name,
                outcome,
                ..
            } => {
                let name = Name::new(&package_name);
                match outcome {
                    BulkOutcome::Settled(Settled::Installed) => {
                        self.display.print_success(shown!("{} installed", name));
                    }
                    BulkOutcome::Settled(Settled::AlreadyInstalled) => {
                        self.display
                            .print_success(shown!("{} already installed", name));
                    }
                    BulkOutcome::Settled(Settled::Unconfirmed) => {
                        self.display.print_warning(shown!(
                            "{} installed, unconfirmed: its check gave no answer",
                            name
                        ));
                    }
                    BulkOutcome::Failed(failure) => {
                        self.display.print_error(shown!(
                            "{} failed: {}",
                            name,
                            received::failure(&failure)
                        ));
                    }
                    BulkOutcome::NotTried { needs } => {
                        self.display.print_warning(shown!(
                            "{} not tried: needs {}, which failed",
                            name,
                            Name::new(&needs)
                        ));
                    }
                }
            }

            PackageEvent::InstallPlanned {
                package_name,
                required_by,
                ..
            } => {
                let name = Name::new(&package_name);
                self.display.println(match &required_by {
                    Some(by) => shown!("  {} (needed by {})", name, Name::new(by)),
                    None => shown!("  {}", name),
                });
            }

            PackageEvent::RecommendsUntried { names, .. } => {
                self.display.print_warning(shown!(
                    "Canceled before installing recommended packages: {}",
                    crate::formatters::comma_joined(names.iter().map(|name| Name::new(name)))
                ));
            }

            // Each entry's row prints as its event arrives, in columns fixed by
            // the announcement before the first.
            PackageEvent::DotfileEntriesPlanned { entries, .. } => {
                self.display.plan_entry_columns(&entries);
            }

            PackageEvent::DotfilesLeftOut { packages, .. } => {
                print_left_out(&self.display, &packages);
            }

            // Printed above the package's first row, so a package with nothing to
            // show prints nothing.
            PackageEvent::DotfilesOfPackage { package_name, .. } => {
                self.display.begin_package(Name::new(&package_name));
                if let PrivateDiffs::HiddenByInstall(package) = &self.private_diffs {
                    package.begin(&package_name);
                }
            }

            PackageEvent::DotfileDeployed {
                source,
                target,
                backup,
                ..
            } => {
                self.print_entry_row(
                    Channel::Stdout,
                    EntryOutcome::Deployed,
                    &source,
                    &target,
                    None,
                );
                // Only when something was kept. Saying so on every deploy would
                // train the reader to skip the line that matters.
                if let Some(backup) = backup {
                    self.display.println(shown!(
                        "{}previous content copied to {}",
                        under_row(),
                        crate::display_manager::shorten_path(&backup)
                    ));
                }
            }

            PackageEvent::DotfileSkipped {
                source,
                target,
                reason,
                ..
            } => {
                // An entry the run had nothing to do for is commentary on it, so it
                // shows only under `--verbose` and on stderr: stdout reads the same
                // at every verbosity. This is asked before anything prints, since
                // the row's heading must not show without it.
                let channel = match reason {
                    SkipReason::UpToDate | SkipReason::InSync => {
                        if !self.display.is_verbose() {
                            return;
                        }
                        Channel::Stderr
                    }
                    SkipReason::PermissionsTightened
                    | SkipReason::ModeOnly
                    | SkipReason::DryRun
                    | SkipReason::SecretDryRun { .. }
                    | SkipReason::Unverifiable => Channel::Stdout,
                };
                self.print_entry_row(
                    channel,
                    EntryOutcome::from(&reason),
                    &source,
                    &target,
                    received::skip_detail(&reason),
                );
            }

            PackageEvent::DotfileConflict {
                source,
                target,
                detail,
                ..
            } => {
                // A blank line first, so the diff under the row does not read as
                // part of the row above.
                self.display.println(lit!(""));
                self.print_entry_row(
                    Channel::Stdout,
                    EntryOutcome::Conflict,
                    &source,
                    &target,
                    None,
                );
                self.private_diffs.print_under_row(&detail, &self.display);
            }

            // Under the row for the entry's content, naming the target again since a
            // conflict's diff can come between the two.
            PackageEvent::DotfileModeSet {
                target,
                difference,
                dry_run,
                ..
            } => {
                self.display.println(shown!(
                    "{}{}",
                    under_row(),
                    received::mode_set(&target, difference, dry_run)
                ));
            }

            PackageEvent::DotfileModePending {
                target,
                difference,
                until,
                ..
            } => {
                self.display.println(shown!(
                    "{}{}",
                    under_row(),
                    received::mode_pending(&target, difference, until)
                ));
            }

            // Drift is what `dotfiles drift` was asked to find: its answer.
            PackageEvent::DotfileDriftDetected {
                source,
                target,
                drift_type,
                mode,
                ..
            } => {
                // A new entry's label says all there is to say of it.
                let (outcome, detail) = match drift_type {
                    Some(DriftType::New) => (EntryOutcome::New, None),
                    Some(DriftType::MatchesNotRecorded) => {
                        (EntryOutcome::Matches, Some(lit!("not recorded").into()))
                    }
                    drift_type => (
                        EntryOutcome::Drifted,
                        Some(received::drift(drift_type.as_ref(), mode)),
                    ),
                };
                self.print_entry_row(Channel::Stdout, outcome, &source, &target, detail);
            }

            // A warning: the file is one the user may still want, and nothing
            // will manage it again unless they act.
            PackageEvent::DotfileOrphaned {
                operation_info,
                source,
                target,
                package,
            } => {
                // An orphan is part of what `dotfiles drift` is asked to find, so
                // there it is the answer. Elsewhere it is a warning about the run.
                let answer = matches!(operation_info.operation_type, OperationType::DotfileDrift);
                let channel = if answer {
                    Channel::Stdout
                } else {
                    Channel::Stderr
                };
                let source = source_paths::label(&self.display, channel, &source);
                let short_target = crate::display_manager::shorten_path(&target);
                let by = package
                    .map(|package| shown!(" by package '{}'", Name::new(&package)))
                    .unwrap_or_default();
                let line = source.noted(shown!(
                    "  Orphaned {}: deployed from {}{}, and no entry deploys to it now. selfie \
                     leaves it in place; check whether you still need it",
                    short_target,
                    source.text(),
                    by
                ));
                if answer {
                    self.display.print_result(Outcome::Found, line);
                } else {
                    self.display.print_warning(line);
                }
            }

            // One message: the printer keeps the note's line breaks and indents
            // the lines after the first under it.
            PackageEvent::PostInstallNote { note, .. } => {
                self.display.println(lit!(""));
                self.display
                    .print_info(shown!("📋 {}", received::message(note)));
            }

            PackageEvent::DotfileCleanupInfo {
                package_name,
                dotfile_targets,
                ..
            } => {
                self.display.println(lit!(""));
                self.display.print_info(shown!(
                    "Package '{}' has deployed dotfiles:",
                    Name::new(&package_name)
                ));
                for target in &dotfile_targets {
                    self.display.print_info(shown!(
                        "  - {}",
                        crate::display_manager::shorten_path(target)
                    ));
                }
                self.display.print_info(lit!(
                    "  These files were NOT removed. Delete them manually if no longer needed."
                ));
            }

            PackageEvent::PackageInfoLoaded { .. }
            | PackageEvent::EnvironmentStatusChecked { .. }
            | PackageEvent::PackageListReady { .. }
            | PackageEvent::PackageListLoaded { .. }
            | PackageEvent::CheckResultCompleted { .. }
            | PackageEvent::ValidationResultCompleted { .. }
            | PackageEvent::PackageListItemCompleted { .. }
            | PackageEvent::RemovalDependencyInfo { .. }
            | PackageEvent::SpecListItemCompleted { .. }
            | PackageEvent::SpecListLoaded { .. }
            | PackageEvent::DotfileListLoaded { .. }
            | PackageEvent::SyncRepoStatus { .. }
            | PackageEvent::SyncDriftSummary { .. }
            | PackageEvent::SyncCommitCreated { .. } => {
                // These structured events are handled by command-specific handlers
                // If no custom handler processed them, just continue
            }

            // The entry's deployed row names it, so announcing it first would print
            // the entry twice.
            PackageEvent::DotfileDeploying { .. } => {}
        }
    }

    /// Print how an operation ended.
    fn print_completed(&self, operation_info: &OperationInfo, result: OperationResult) {
        match result {
            // The level follows the library's verdict, so a run that refused
            // part of its work reads as an error and one that found drift as
            // a warning. The exit code was scored in `process_events`.
            // The summary is the answer, so it goes to stdout at every outcome,
            // marked by it. A run that failed on a success, as a refusal does,
            // also joins the error summary. An `OperationFailure` is an error,
            // not an answer, and stays on stderr below.
            OperationResult::Success(success) => {
                let outcome = success.outcome();
                let line = received::success(&success);
                // Unmarked by its clean outcome, whose check mark would read as a
                // deploy that went well.
                if matches!(success, OperationSuccess::NoPackageToDeploy { .. }) {
                    self.display.print_info(line);
                    return;
                }
                if outcome == Outcome::Failed {
                    self.display
                        .collect_error(ErrorDetail::of(operation_info, line.clone()));
                }
                self.display.print_result(outcome, line);
            }
            OperationResult::Failure(err) => {
                use selfie::package::event::{CommandFailure, OperationFailure};

                // Collect structured error detail for end-of-operation summary
                // The summary collects the line printed below, so the
                // two name a spec alike.
                let message = received::failure(&err);
                let detail = ErrorDetail::of(operation_info, message.clone());
                // An install that failed or timed out carries its pipes.
                let install = match &err {
                    OperationFailure::CommandError(failure) => {
                        failure.install_pipes().map(|(_, stderr)| (failure, stderr))
                    }
                    _ => None,
                };
                let stderr_lines: Vec<Output> = install
                    .map(|(_, stderr)| stderr.as_str().lines().map(Output::line).collect())
                    .unwrap_or_default();
                // A timeout's bound is of the text the step streamed; a failed
                // exit's is of the bytes the runner captured.
                let bounded_stderr = install.map(|(failure, stderr)| {
                    let copy = match failure {
                        CommandFailure::InstallTimedOut { .. } => StderrCopy::Relayed,
                        _ => StderrCopy::Captured,
                    };
                    (stderr.clone(), copy)
                });
                // The command as the sentence bounds it, so the summary carries
                // no more of a long command than the error does.
                let error_detail = match install {
                    Some((failure, _)) => ErrorDetail {
                        command: Some(Command::written(failure.command_bounded().as_str())),
                        exit_code: match failure {
                            CommandFailure::ExecutionFailed { exit_code, .. } => *exit_code,
                            _ => None,
                        },
                        stderr: Some(stderr_lines.clone()),
                        ..detail
                    },
                    None => detail,
                };
                self.display.collect_error(error_detail);

                match err {
                    // The library's sentence, so its hint about a `name:` field
                    // reaches the terminal.
                    OperationFailure::Package(PackageError::PackageNotFound { .. }) => {
                        self.display.print_error(message.clone());
                    }
                    OperationFailure::PackageList(listing) => {
                        // The reason, not "not found". A plain file or a dangling
                        // link at the path is not a missing directory, and saying
                        // it is sends the user to a `mkdir -p` that fails with
                        // "File exists" or "No such file or directory". The
                        // repository classified the path once and the error carries
                        // the answer, so this renders it rather than looking again.
                        self.display.print_error(shown!(
                            "Package directory at {}",
                            received::composed(&listing)
                        ));
                        // `selfie config` requires a subcommand and has only
                        // one, `validate`, so it is not a way to set the
                        // directory — naming it here sends a reader whose
                        // directory is already missing to a usage error.
                        // The global flag is per-run and the file is the
                        // durable fix, so both are named.
                        let settings = lit!(
                            "Edit 'package_directory' in your config file, or name another for this run with the global flag 'selfie --package-directory <path> …'"
                        );
                        // `mkdir -p` answers an empty path and nothing else, so
                        // the remedy comes from the reason rather than being
                        // offered for every state. The two settings are named
                        // either way, since they are the fix when no command is.
                        let mkdir = match listing.state() {
                            selfie::fs::DirectoryState::Absent(reason) if reason.creatable() => {
                                SuggestedCommand::make_directory(listing.path())
                            }
                            _ => None,
                        };
                        let suggestion = match mkdir {
                            // The command ends the sentence, and nothing may
                            // follow it on its line. A shell word ends at
                            // whitespace, so a comma or a period touching the
                            // closing quote is inside the word, and the pasted
                            // command creates a directory whose name carries it.
                            Some(mkdir) => {
                                let shown = received::suggested(&mkdir);
                                crate::terminal_text::noted(
                                    shown!("{}. Or create it with: {}", settings, shown),
                                    &shown,
                                )
                            }
                            None => settings.into(),
                        };
                        self.display.print_suggestion(suggestion);
                    }
                    OperationFailure::Uncreatable { .. } => {
                        self.display.print_error(message.clone());
                    }
                    OperationFailure::Privilege(refusal) => {
                        self.display
                            .print_error(received::message(refusal.message()));
                        self.display
                            .print_suggestion(received::message(refusal.suggestion()));
                    }
                    // A parse failure reaches only this arm. The two
                    // commands that render a failure themselves --
                    // commands/package/check.rs and install.rs --
                    // gate on `failure.is_environment_error()`, which a
                    // `ParseError` does not satisfy, so neither of them sees one.
                    OperationFailure::Package(PackageError::ParseError {
                        name,
                        failed_file,
                        cause,
                        ..
                    }) => {
                        // Built from the parts rather than from `Display`,
                        // which interpolates the whole chain including the
                        // "at line N, column M" suffix. The location header
                        // below states it once, so `Display` would say it
                        // twice.
                        match cause.kind() {
                            PackageParseKind::Yaml { cause: failure } => {
                                self.display.print_error(shown!(
                                    "Parse error in package `{}`: {}",
                                    Name::new(&name),
                                    received::message(failure.reason())
                                ));

                                if let Some(at) = failure.location() {
                                    self.display.print_error_context(shown!(
                                        "{}:{}:{}",
                                        DisplayPath::of(&failed_file),
                                        at.line(),
                                        at.column()
                                    ));
                                    if let Some(window) =
                                        crate::snippet::window(&failed_file, at.line(), at.column())
                                    {
                                        self.display.print_error_context(window);
                                    }
                                }
                            }
                            // Every kind but `Yaml` is routed to
                            // another variant before it gets here, so this
                            // is growth insurance rather than a live case.
                            other => {
                                self.display.print_error(shown!(
                                    "Parse error in package `{}`: {}",
                                    Name::new(&name),
                                    received::composed(other)
                                ));
                            }
                        }
                    }
                    // The command's own stderr, bounded: at normal verbosity its
                    // output is hidden while it runs, and the tail its step showed
                    // may be stdout alone. What the step already showed is left
                    // out, which under `--verbose` is every line it streamed.
                    OperationFailure::CommandError(_) if bounded_stderr.is_some() => {
                        self.display.print_error(message.clone());
                        if let Some((stderr, copy)) = &bounded_stderr {
                            self.display.print_command_stderr(stderr, *copy);
                        }
                    }
                    OperationFailure::InvalidSpec { ref issues, .. } => {
                        self.display.print_error(message.clone());
                        crate::commands::validation_display::print_issues(&self.display, issues);
                    }
                    _ => {
                        self.display.print_error(message.clone());
                    }
                }
            }
        }
    }

    /// Print the row of an entry `outcome` describes on `channel`, its source's
    /// heading first when the base directory changed there.
    fn print_entry_row(
        &self,
        channel: Channel,
        outcome: EntryOutcome,
        source: &DotfileSource,
        target: &str,
        detail: Option<Shown>,
    ) {
        let source = source_paths::label(&self.display, channel, source);
        source_paths::head_package(&self.display, channel);
        self.display.print_entry_row(
            channel,
            &EntryRow {
                outcome,
                source,
                target: crate::display_manager::shorten_path(target),
                detail,
            },
        );
    }
}

/// Name each package in `left` on stderr, with the command that deploys its
/// dotfiles.
fn print_left_out(display: &DisplayManager, left: &[LeftOut]) {
    // One line for all of them, since one command, the install itself, settles them.
    let not_installed: Vec<&LeftOut> = left
        .iter()
        .filter(|package| package.reason == NotDeployedReason::NotInstalled)
        .collect();
    if let Some(first) = not_installed.first() {
        let names = not_installed
            .iter()
            .map(|package| Name::new(&package.package_name));
        let line = shown!(
            "Dotfiles not deployed for packages this run neither installed nor found installed: {}",
            crate::formatters::comma_joined(names)
        );
        display.print_warning(with_command(
            line,
            lit!("Install and deploy again with"),
            first.command.as_ref(),
        ));
    }
    for package in left {
        let why = match package.reason {
            NotDeployedReason::NotInstalled => continue,
            NotDeployedReason::NoCheckCommand => lit!("it has no check command"),
            NotDeployedReason::NoCheckAnswer => lit!("its check gave no answer"),
        };
        let line = shown!(
            "Dotfiles of {} not deployed: {}, so selfie cannot tell whether it is installed",
            Name::new(&package.package_name),
            why
        );
        display.print_warning(with_command(
            line,
            lit!("Deploy them with"),
            package.command.as_ref(),
        ));
    }
}

// `line` followed by a sentence offering `command`, which `lead` introduces.
fn with_command(line: Shown, lead: Literal, command: Option<&SuggestedCommand>) -> Shown {
    match command.map(crate::sentence::suggested) {
        Some(command) => noted(shown!("{}. {}: {}", line, lead, command), &command),
        None => shown!("{}. No command can carry its name", line),
    }
}

/// Returns the pipe `output` came from, as the stream its lines belong to.
fn channel_of(output: &ConsoleOutput) -> Channel {
    match output {
        ConsoleOutput::Stdout(_) => Channel::Stdout,
        ConsoleOutput::Stderr(_) => Channel::Stderr,
    }
}

/// Sets how many bytes an unfinished line may hold before it prints as a line
/// anyway.
// A line of one word is then as long as the redaction reads whole.
const LINE_CAP: usize = LONGEST_WORD;

/// Holds what one read of a command's output completed.
#[derive(Debug)]
enum Piece {
    /// A line, ended by a newline or by the cap, and the byte offset in its
    /// pipe's stream where it starts.
    Line(String, u64),
    /// The unfinished line, for the spinner to show as a terminal would. It is
    /// never printed.
    // The next read may redraw it, so a printed frame would show text the
    // terminal no longer has.
    Frame(String),
}

/// Holds the unfinished last line of each open step's pipes.
#[derive(Debug, Default)]
struct PartialLines {
    open: Vec<OpenLine>,
}

/// Holds the unfinished last line of one step's pipe, and what the pipe has
/// streamed so far.
#[derive(Debug)]
struct OpenLine {
    step: StepId,
    channel: Channel,
    text: String,
    /// Counts the bytes the pipe has streamed.
    streamed: u64,
    /// Gives the stream offset where the unfinished line starts.
    // It is `streamed - text.len()` after every line the buffer gives out. Only
    // dropping redrawn frames moves the text's start past it, since the line
    // still began where its first frame did.
    // Shortening a held word does not move it, since what stays after a cut is the
    // end of the stream as it came. Escape sequences dropped from that word can,
    // but the bound of a stream that has any is compared as text.
    start: u64,
    /// Says that the stream held a U+FFFD, which may be one its decoding put
    /// there.
    lossy: bool,
}

// Each buffer belongs to one step's pipe, so output another step or pipe writes
// between the two halves of a line joins neither. A `Vec` keeps the order the
// pipes first wrote in, so a run that ends prints its fragments in a fixed order.
impl PartialLines {
    /// Add `text`, the next read from `step`'s `pipe`, and return what it
    /// completed: its lines, then the unfinished line as a frame if the read
    /// added to it. An unfinished line that reaches [`LINE_CAP`] bytes is
    /// returned as a line instead, less a word or an escape sequence it ends
    /// inside of, unless it holds a carriage return: then the frames already
    /// redrawn are dropped, and only a frame that alone reaches the cap is
    /// returned as a line.
    fn push(&mut self, step: StepId, channel: Channel, text: &str) -> Vec<Piece> {
        let index = match self
            .open
            .iter()
            .position(|open| open.step == step && open.channel == channel)
        {
            Some(index) => index,
            None => {
                self.open.push(OpenLine {
                    step,
                    channel,
                    text: String::new(),
                    streamed: 0,
                    start: 0,
                    lossy: false,
                });
                self.open.len() - 1
            }
        };
        let open = &mut self.open[index];
        open.text.push_str(text);
        open.streamed += text.len() as u64;
        open.lossy |= text.contains('\u{FFFD}');
        let buffer = &mut open.text;
        // A line is split as `str::lines` splits text and keeps any carriage
        // returns; `Output::line` keeps the text after the last. Its start is its
        // byte position in the stream, which a failure's bound counts alike,
        // never a running sum of line lengths, which a `\r\n` or a dropped frame
        // would throw off.
        let mut pieces: Vec<Piece> = Vec::new();
        if let Some(end) = buffer.rfind('\n') {
            let base = open.streamed - buffer.len() as u64;
            let mut at = 0;
            for line in buffer[..=end].split_inclusive('\n') {
                let start = if at == 0 {
                    open.start
                } else {
                    base + at as u64
                };
                at += line.len();
                let line = line.strip_suffix('\n').unwrap_or(line);
                let line = line.strip_suffix('\r').unwrap_or(line);
                pieces.push(Piece::Line(line.to_owned(), start));
            }
            buffer.drain(..=end);
            open.start = open.streamed - buffer.len() as u64;
        }
        // A progress bar redraws with `\r` and may end no line until it is
        // done. Once its frames reach the cap, those already redrawn are dropped,
        // keeping the frame being drawn, or the last complete one when the next
        // has not begun. The cap then prints a frame only when one frame alone
        // reaches it.
        //
        // A command that never ends a line still streams, and the buffer stays
        // bounded. The cut never lands inside a character, and an escape
        // sequence or a word it would split moves on to the next line whole: the
        // second half of a URL would show its credential. One word that may hold
        // a credential stays in the buffer until it ends, shortened as it grows.
        while open.text.len() >= LINE_CAP {
            let buffer = &mut open.text;
            match LineCut::of(buffer) {
                LineCut::Drop(redrawn) => drop(buffer.drain(..redrawn)),
                LineCut::At(cut) => {
                    let rest = buffer.split_off(cut);
                    pieces.push(Piece::Line(std::mem::replace(buffer, rest), open.start));
                    open.start = open.streamed - open.text.len() as u64;
                }
                LineCut::Hold(held) => *buffer = held,
            }
        }
        // The spinner shows what a terminal would show now: `Output::unfinished`
        // keeps the frame being drawn, or the last complete one before the next
        // begins. A read that only ended lines leaves the spinner on its last. A
        // buffer holding only an escape the cap carried shows as blank, since
        // `Output::unfinished` strips a cut sequence, and the spinner skips it.
        let added = &text[text.rfind('\n').map_or(0, |end| end + 1)..];
        if !added.is_empty() && !open.text.is_empty() {
            pieces.push(Piece::Frame(open.text.clone()));
        }
        pieces
    }

    /// Remove and return the unfinished lines of step `only`, or of every step
    /// when `only` is `None`.
    fn take(&mut self, only: Option<StepId>) -> Vec<OpenLine> {
        let (taken, kept) = std::mem::take(&mut self.open)
            .into_iter()
            .partition(|open| only.is_none_or(|only| open.step == only));
        self.open = kept;
        taken
    }
}

/// The line saying that `package_name` settled earlier in the install run, and
/// how.
fn settled_earlier_line(package_name: &str, settled: Settled) -> Shown {
    let name = Name::new(package_name);
    match settled {
        Settled::Installed => shown!("{}: installed earlier in this run", name),
        Settled::AlreadyInstalled => {
            shown!("{}: already installed, as found earlier in this run", name)
        }
        Settled::Unconfirmed => shown!(
            "{}: installed earlier in this run, unconfirmed: its check gave no answer",
            name
        ),
    }
}

/// The header line for an operation: what it is, on which package, in which
/// environment.
pub(crate) fn started_line(operation_info: &OperationInfo) -> Shown {
    let operation = Prose::new(&operation_info.operation_type.to_string().to_title_case());
    let names = received::Operation::from(operation_info);
    // An operation over every package has no package name to give.
    if operation_info.package_name.is_empty() {
        shown!("{} in environment '{}'", operation, names.environment)
    } else {
        shown!(
            "{} package '{}' in environment '{}'",
            operation,
            names.package,
            names.environment
        )
    }
}

/// Extension trait to add title case conversion to strings
trait ToTitleCase {
    fn to_title_case(&self) -> String;
}

impl ToTitleCase for str {
    fn to_title_case(&self) -> String {
        // Replace underscores with spaces and convert to title case
        let cleaned = self.replace('_', " ");
        let mut chars = cleaned.chars();
        match chars.next() {
            None => String::new(),
            Some(first) => {
                first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
            }
        }
    }
}

/// The warning lines for packages refused for `reason`: one line naming them
/// all, or under `verbose` one line per package.
pub(crate) fn refused_packages_lines(
    reason: &Message,
    packages: &[RefusedPackage],
    verbose: bool,
) -> Vec<Shown> {
    let one = |package: &RefusedPackage| refused_package_line(&package.name, reason);
    match packages {
        [] => Vec::new(),
        [package] => vec![one(package)],
        _ if verbose => packages.iter().map(one).collect(),
        _ => vec![shown!(
            "Skipping {} packages ({}): {}",
            packages.len(),
            crate::formatters::comma_joined(packages.iter().map(|p| Name::new(&p.name))),
            received::composed(reason)
        )],
    }
}

/// The warning line for the one package `name`, refused for `reason`.
fn refused_package_line(name: &str, reason: &impl Composed) -> Shown {
    shown!(
        "Skipping package '{}': {}",
        Name::new(name),
        received::composed(reason)
    )
}

/// The warning line for something a validation of every spec could not validate,
/// for a run whose result does not list it.
pub(crate) fn unvalidated_line(refusal: &CollectionRefusal) -> Shown {
    match refusal {
        CollectionRefusal::UnloadableSpec { error, .. } => received::skipped_spec(error),
        CollectionRefusal::AmbiguousName { name, .. } => refused_package_line(name, refusal),
        CollectionRefusal::UnreadableDotfilesDirectory(_) => received::composed(refusal),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;
    use selfie::package::event::{ConsoleOutput, StepEnding, StepId};

    // A cancel outranks a usage error, a usage error a failure, a failure a
    // finding, and a finding a clean result. Each pair is compared in both
    // orders, so a tie in the ranking fails one of them whichever way `max`
    // breaks it.
    #[test]
    fn exits_rank_canceled_usage_failed_found_clean() {
        let ranked = [
            Exit::Canceled,
            Exit::Usage,
            Exit::Failed,
            Exit::Found,
            Exit::Clean,
        ];
        for (i, higher) in ranked.iter().enumerate() {
            for lower in &ranked[i + 1..] {
                assert_eq!(higher.max(lower), higher, "{higher:?} over {lower:?}");
                assert_eq!(lower.max(higher), higher, "{higher:?} over {lower:?}");
            }
        }
    }

    #[test]
    fn test_to_title_case() {
        assert_eq!("check".to_title_case(), "Check");
        assert_eq!("install".to_title_case(), "Install");
        assert_eq!("VALIDATE".to_title_case(), "Validate");
        assert_eq!("".to_title_case(), "");
    }

    #[test]
    fn test_event_processor_creation() {
        let display = DisplayManager::new(false);
        let processor = EventProcessor::new(display);

        // Just verify it can be created
        assert!(std::mem::size_of_val(&processor) > 0);
    }

    #[tokio::test]
    async fn test_process_empty_stream() {
        let display = DisplayManager::new(false);
        let processor = EventProcessor::new(display);

        let events: Vec<PackageEvent> = vec![];
        let event_stream = Box::pin(stream::iter(events));
        let result = processor.process_events(event_stream, |_event| false).await;

        // Nothing reported a result, so nothing reported success either.
        assert_eq!(result.exit, Exit::Failed);
    }

    // The line naming a package stands above its first row on each stream, and a
    // package that shows no row gets none.
    #[test]
    fn a_package_is_named_above_its_first_row_on_each_stream() {
        let display = DisplayManager::new(false);
        let mut processor = EventProcessor::new(display.clone());
        let info = make_operation_info("app");
        let row = |target: &str| previewed(package_file("/r/p/rc"), target);
        for event in [
            PackageEvent::DotfilesOfPackage {
                operation_info: info.clone(),
                package_name: "silent".to_string(),
            },
            PackageEvent::DotfilesOfPackage {
                operation_info: info,
                package_name: "app".to_string(),
            },
            row("~/.a"),
            row("~/.b"),
        ] {
            processor.handle_event(event);
        }

        let printed = lines(&display);
        let named: Vec<usize> = printed
            .iter()
            .enumerate()
            .filter(|(_, line)| line.contains("Dotfiles of"))
            .map(|(at, _)| at)
            .collect();
        assert_eq!(named.len(), 1, "{printed:?}");
        assert!(
            printed[named[0]].contains("Dotfiles of app:"),
            "{printed:?}"
        );
        assert!(printed[named[0] + 1].contains("~/.a"), "{printed:?}");

        assert!(display.take_package(Channel::Stdout).is_none());
        assert!(display.take_package(Channel::Stderr).is_some());
    }

    // Each package left out is named once, with a command that deploys its dotfiles.
    // Those not installed share the one that runs the install again.
    #[test]
    fn packages_left_out_are_named_with_the_command_that_deploys_them() {
        let display = DisplayManager::new(false);
        let again = {
            let mut install =
                test_common::create_test_operation_info("package_install", "app", "test");
            install.context.install.deploy_dotfiles = true;
            SuggestedCommand::for_operation(&GlobalOptions::default(), &install)
        };
        let left = [
            ("a", NotDeployedReason::NotInstalled, again.clone()),
            ("d", NotDeployedReason::NotInstalled, again),
            (
                "b",
                NotDeployedReason::NoCheckCommand,
                SuggestedCommand::deploy(&GlobalOptions::default(), "b"),
            ),
            ("c", NotDeployedReason::NoCheckAnswer, None),
        ]
        .map(|(name, reason, command)| LeftOut {
            package_name: name.to_string(),
            reason,
            command,
        });

        print_left_out(&display, &left);

        let printed: Vec<String> = display
            .printed()
            .into_iter()
            .map(|(_, line)| line)
            .collect();
        assert_eq!(printed.len(), 3, "{printed:?}");
        assert!(
            printed[0].ends_with(
                "installed: a, d. Install and deploy again with: \
                 selfie package install --deploy-dotfiles app"
            ),
            "{printed:?}"
        );
        assert!(printed[1].contains("no check command"), "{printed:?}");
        assert!(
            printed[1].ends_with("Deploy them with: selfie dotfiles deploy b"),
            "{printed:?}"
        );
        assert!(printed[2].contains("gave no answer"), "{printed:?}");
        assert!(
            printed[2].ends_with("No command can carry its name"),
            "{printed:?}"
        );
    }

    // A stream that starts and then stops, as one does when the task running the
    // operation panics, exits 1 rather than 0.
    #[tokio::test]
    async fn a_stream_that_ends_without_a_result_exits_one() {
        let events = vec![PackageEvent::Started {
            operation_info: make_operation_info("panicked"),
        }];

        let processor = EventProcessor::new(DisplayManager::new(false));
        let result = processor
            .process_events(Box::pin(stream::iter(events)), |_event| false)
            .await;

        assert_eq!(result.exit, Exit::Failed);
    }

    fn drift_checked(drift: usize, refused: usize) -> PackageEvent {
        use selfie::package::event::{OperationResult, OperationSuccess, StepCount};

        PackageEvent::Completed {
            operation_info: make_operation_info("drift"),
            result: OperationResult::Success(OperationSuccess::DotfileDriftChecked {
                new_count: 0,
                matches_not_recorded_count: 0,
                drift_count: drift,
                total_count: 1,
                refused_count: refused,
                unverified_count: 0,
                orphan_count: 0,
                unjudged_count: 0,
                environment: "test".to_string(),
                steps_completed: StepCount::new(1, 1),
            }),
        }
    }

    // The verdict is taken before the command's own handler sees the event, so a
    // handler that renders the completion itself cannot lose the exit code.
    #[tokio::test]
    async fn a_claimed_completion_still_exits_with_its_outcome() {
        for (event, expected) in [
            (drift_checked(0, 0), Exit::Clean),
            (drift_checked(1, 0), Exit::Found),
            (drift_checked(1, 1), Exit::Failed),
        ] {
            let processor = EventProcessor::new(DisplayManager::new(false));
            let result = processor
                .process_events(Box::pin(stream::iter(vec![event])), |_event| true)
                .await;
            assert_eq!(result.exit, expected);
        }
    }

    // A cancellation a handler claims still exits 130, and nothing after it is
    // read.
    #[tokio::test]
    async fn a_claimed_cancellation_exits_130_and_stops() {
        let events = vec![
            PackageEvent::Canceled {
                operation_info: make_operation_info("canceled"),
                reason: selfie::package::event::Cancellation::Operation,
            },
            drift_checked(0, 0),
        ];

        let mut completions_seen = 0;
        let processor = EventProcessor::new(DisplayManager::new(false));
        let result = processor
            .process_events(Box::pin(stream::iter(events)), |event| {
                if matches!(event, PackageEvent::Completed { .. }) {
                    completions_seen += 1;
                }
                true
            })
            .await;

        assert_eq!(result.exit, Exit::Canceled);
        assert_eq!(completions_seen, 0);
    }

    // Control: a custom handler claiming the completion still counts as a result,
    // so the check above cannot be satisfied by failing every claimed stream.
    #[tokio::test]
    async fn a_claimed_completion_is_still_a_result() {
        use selfie::package::event::OperationResult;

        let events = vec![PackageEvent::Completed {
            operation_info: make_operation_info("claimed"),
            result: OperationResult::Success(test_common::plain_success()),
        }];

        let processor = EventProcessor::new(DisplayManager::new(false));
        let result = processor
            .process_events(Box::pin(stream::iter(events)), |_event| true)
            .await;

        assert_eq!(result.exit, Exit::Clean);
    }

    #[tokio::test]
    async fn test_custom_handler_behavior() {
        let display = DisplayManager::new(false);
        let processor = EventProcessor::new(display);

        let events: Vec<PackageEvent> = vec![];
        let event_stream = Box::pin(stream::iter(events));

        // Test that custom handler gets called with None for empty stream
        let mut handler_called = false;
        let result = processor
            .process_events(event_stream, |_event| {
                handler_called = true;
                true
            })
            .await;

        assert_eq!(result.exit, Exit::Failed);
        // Handler should not be called for empty stream
        assert!(!handler_called);
    }

    fn step(kind: StepKind, message: impl Into<selfie::parts::Message>) -> PackageEvent {
        PackageEvent::Progress {
            operation_info: make_operation_info("bat"),
            step: 1,
            total_steps: 2,
            percent_complete: 0.5,
            kind,
            message: message.into(),
        }
    }

    // What the shared handler printed for `events` on `display`. A stream with no
    // completion also gets "ended without reporting a result", which is left out
    // here: these streams are cut short on purpose.
    async fn printed_for(
        display: DisplayManager,
        events: Vec<PackageEvent>,
    ) -> Vec<(crate::display_manager::Channel, String)> {
        let processor = EventProcessor::new(display.clone());
        processor
            .process_events(Box::pin(stream::iter(events)), |_event| false)
            .await;
        display
            .printed()
            .into_iter()
            .filter(|(_, line)| line != "The operation ended without reporting a result")
            .collect()
    }

    fn verbose() -> DisplayManager {
        DisplayManager::new(false).with_verbosity(crate::display_manager::Verbosity::Verbose)
    }

    #[tokio::test]
    async fn a_waiting_step_prints_at_normal_verbosity_on_stderr() {
        use crate::display_manager::Channel;

        let printed = printed_for(
            DisplayManager::new(false),
            vec![step(
                StepKind::Waiting(StepId::from_raw(1)),
                "Running the check command for bat",
            )],
        )
        .await;
        assert_eq!(
            printed,
            vec![(
                Channel::Stderr,
                "Running the check command for bat...".to_string()
            )]
        );
    }

    // A name or a path in a step's message shows escaped, on both routes: a
    // waiting step's progress line and a local step's status line. One row per
    // kind of source: a target path, a package name, a count, a remote's name,
    // and the local install and commit steps.
    #[tokio::test]
    async fn a_progress_message_shows_on_one_line_escaped() {
        use selfie::parts::{Message, Part, Parts};

        let message =
            |parts: Vec<Part<'static>>| -> Message { parts.into_iter().collect::<Parts>().into() };
        let text = |text: &'static str| Part::Text(text.into());
        let name = |name: &'static str| Part::Name(name.into());
        let target = Part::Path(std::path::Path::new("~/.a\u{A0}b\nc\n").into());
        let rows = [
            (
                message(vec![text("Running the commands that produce "), target]),
                r"Running the commands that produce ~/.a\u{a0}b\nc\n",
            ),
            (
                message(vec![
                    text("Running the install command for "),
                    name("z\u{200B}w"),
                ]),
                r"Running the install command for z\u{200b}w",
            ),
            ("Checking 3 packages".into(), "Checking 3 packages"),
            (
                message(vec![
                    text("Pushing to remote '"),
                    name("or\u{2800}igin"),
                    text("'"),
                ]),
                r"Pushing to remote 'or\u{2800}igin'",
            ),
            (
                message(vec![
                    text("Checking whether "),
                    name("t\u{200B}x"),
                    text(" is already installed"),
                ]),
                r"Checking whether t\u{200b}x is already installed",
            ),
            (
                message(vec![text("Committing: "), name("fix\nbody")]),
                r"Committing: fix\nbody",
            ),
        ];
        for (message, shown) in rows {
            let waiting = printed_for(
                verbose(),
                vec![step(
                    StepKind::Waiting(StepId::from_raw(1)),
                    message.clone(),
                )],
            )
            .await;
            let local = printed_for(verbose(), vec![step(StepKind::Local, message.clone())]).await;

            let lines = |printed: &[(crate::display_manager::Channel, String)]| -> Vec<String> {
                printed
                    .iter()
                    .map(|(_, line)| line.trim().to_string())
                    .collect()
            };
            assert_eq!(lines(&waiting), [format!("{shown}...")], "{message:?}");
            assert_eq!(lines(&local), [shown.to_string()], "{message:?}");
        }
    }

    #[tokio::test]
    async fn a_local_step_is_hidden_unless_verbose() {
        use crate::display_manager::Channel;

        let normal = printed_for(
            DisplayManager::new(false),
            vec![step(StepKind::Local, "Loading packages")],
        )
        .await;
        assert!(normal.is_empty(), "{normal:?}");

        let shown = printed_for(verbose(), vec![step(StepKind::Local, "Loading packages")]).await;
        assert_eq!(
            shown,
            vec![(Channel::Stderr, "Loading packages".to_string())]
        );
    }

    #[tokio::test]
    async fn the_header_prints_only_when_verbose_on_stderr() {
        use crate::display_manager::Channel;

        let started = || PackageEvent::Started {
            operation_info: make_operation_info("bat"),
        };
        let normal = printed_for(DisplayManager::new(false), vec![started()]).await;
        assert!(normal.is_empty(), "{normal:?}");

        let shown = printed_for(verbose(), vec![started()]).await;
        assert_eq!(
            shown,
            vec![(
                Channel::Stderr,
                "Package check package 'bat' in environment 'test'".to_string()
            )]
        );
    }

    fn refused(names: &[&str]) -> PackageEvent {
        PackageEvent::PackagesRefused {
            operation_info: make_operation_info(""),
            kind: selfie::package::event::RefusalKind::UnknownTopLevelKeys,
            reason: test_common::message("unknown field 'version'"),
            packages: names
                .iter()
                .map(|name| RefusedPackage {
                    name: (*name).to_string(),
                    paths: vec![std::path::PathBuf::from(format!("/p/{name}.yml"))],
                })
                .collect(),
        }
    }

    // Packages refused for one reason are one line on stderr, a single package
    // is named in a sentence of its own, `--verbose` gives each its own line, and
    // an empty group prints nothing.
    #[tokio::test]
    async fn refused_packages_print_one_line_unless_verbose() {
        use crate::display_manager::Channel;

        let lines = |printed: Vec<(Channel, String)>| -> Vec<String> {
            assert!(
                printed
                    .iter()
                    .all(|(channel, _)| *channel == Channel::Stderr),
                "{printed:?}"
            );
            printed.into_iter().map(|(_, line)| line).collect()
        };

        let grouped =
            lines(printed_for(DisplayManager::new(false), vec![refused(&["a", "b", "c"])]).await);
        assert_eq!(grouped.len(), 1, "{grouped:?}");
        assert!(
            grouped[0].contains("Skipping 3 packages (a, b, c): unknown field 'version'"),
            "{grouped:?}"
        );

        let single = lines(printed_for(DisplayManager::new(false), vec![refused(&["a"])]).await);
        assert_eq!(single.len(), 1, "{single:?}");
        assert!(
            single[0].contains("Skipping package 'a': unknown field 'version'"),
            "{single:?}"
        );

        let empty = lines(printed_for(DisplayManager::new(false), vec![refused(&[])]).await);
        assert!(empty.is_empty(), "{empty:?}");

        let each = lines(printed_for(verbose(), vec![refused(&["a", "b", "c"])]).await);
        let each: Vec<&String> = each.iter().filter(|l| l.contains("Skipping")).collect();
        assert_eq!(each.len(), 3, "{each:?}");
        for (line, name) in each.iter().zip(["a", "b", "c"]) {
            assert!(
                line.contains(&format!(
                    "Skipping package '{name}': unknown field 'version'"
                )),
                "{each:?}"
            );
        }
    }

    // The recommends a cancel left untried are named together, on stderr.
    #[tokio::test]
    async fn untried_recommends_are_named_on_stderr() {
        use crate::display_manager::Channel;

        let printed = printed_for(
            DisplayManager::new(false),
            vec![PackageEvent::RecommendsUntried {
                operation_info: make_operation_info("root"),
                names: vec!["r2".to_string(), "r3".to_string()],
            }],
        )
        .await;

        assert_eq!(printed.len(), 1, "{printed:?}");
        assert_eq!(printed[0].0, Channel::Stderr);
        assert!(
            printed[0]
                .1
                .contains("Canceled before installing recommended packages: r2, r3"),
            "{printed:?}"
        );
    }

    // A recommend's verdict line is marked once, by the display: the message
    // the display marks carries no mark of its own.
    #[tokio::test]
    async fn a_recommend_verdict_carries_one_mark() {
        use crate::display_manager::Channel;

        let info = || make_operation_info("root");
        for (event, channel, expected) in [
            (
                PackageEvent::RecommendSucceeded {
                    operation_info: info(),
                    recommend_name: "rec".to_string(),
                },
                Channel::Stdout,
                "rec",
            ),
            (
                PackageEvent::RecommendFailed {
                    operation_info: info(),
                    recommend_name: "rec".to_string(),
                    error: Box::new(test_common::worded_failure("no such formula")),
                },
                Channel::Stderr,
                "rec failed: no such formula",
            ),
        ] {
            let printed = printed_for(DisplayManager::new(false), vec![event]).await;

            assert_eq!(printed.len(), 1, "{printed:?}");
            assert_eq!(printed[0].0, channel, "{printed:?}");
            assert_eq!(printed[0].1, expected, "{printed:?}");
            assert!(
                !printed[0].1.contains('✓') && !printed[0].1.contains('⚠'),
                "{printed:?}"
            );
        }
    }

    // A package settled earlier in the run gets one line at default verbosity,
    // on stderr, saying how it settled. None claims success, and an
    // unconfirmed install never reads as a confirmed one.
    #[tokio::test]
    async fn a_settled_earlier_line_names_the_package_on_stderr() {
        use crate::display_manager::Channel;
        use selfie::package::event::Settled;

        for (settled, expected) in [
            (Settled::Installed, "dep: installed earlier in this run"),
            (
                Settled::AlreadyInstalled,
                "dep: already installed, as found earlier in this run",
            ),
            (
                Settled::Unconfirmed,
                "dep: installed earlier in this run, unconfirmed: its check gave no answer",
            ),
        ] {
            let printed = printed_for(
                DisplayManager::new(false),
                vec![PackageEvent::SettledEarlier {
                    operation_info: make_operation_info("root"),
                    package_name: "dep".to_string(),
                    recommend_name: "rec".to_string(),
                    settled,
                }],
            )
            .await;

            assert_eq!(printed.len(), 1, "{settled:?}: {printed:?}");
            assert_eq!(printed[0].0, Channel::Stderr, "{settled:?}");
            assert_eq!(printed[0].1.trim(), expected, "{settled:?}");
            assert!(!printed[0].1.contains("successfully"), "{printed:?}");
        }
    }

    // A name the CLI puts in its own sentence is escaped as a name, so an
    // invisible character or a line break in a recommend or a settled package
    // shows as an escape and the line stays one line.
    #[tokio::test]
    async fn names_in_recommend_and_settled_lines_are_escaped_as_names() {
        use selfie::package::event::Settled;

        let events = vec![
            PackageEvent::RecommendSucceeded {
                operation_info: make_operation_info("root"),
                recommend_name: "r\u{200B}a\nb".to_string(),
            },
            PackageEvent::RecommendFailed {
                operation_info: make_operation_info("root"),
                recommend_name: "r\u{200B}a\nb".to_string(),
                error: Box::new(test_common::worded_failure("no such formula")),
            },
            PackageEvent::SettledEarlier {
                operation_info: make_operation_info("root"),
                package_name: "d\u{200B}e\nf".to_string(),
                recommend_name: "rec".to_string(),
                settled: Settled::Installed,
            },
        ];
        let printed = printed_for(DisplayManager::new(false), events).await;

        let lines: Vec<&str> = printed.iter().map(|(_, line)| line.trim()).collect();
        assert_eq!(
            lines,
            [
                r"r\u{200b}a\nb",
                r"r\u{200b}a\nb failed: no such formula",
                r"d\u{200b}e\nf: installed earlier in this run",
            ],
            "{printed:?}"
        );
    }

    // A parse failure's location line names the file as a path, so an
    // invisible character in it shows as its escape.
    #[tokio::test]
    async fn a_parse_failures_location_names_the_file_escaped() {
        use selfie::package::event::OperationFailure;
        use selfie::package::port::{PackageError, PackageParseError, PackageParseKind};

        let source = selfie::yaml::parse::<selfie::package::Package>("name: [\n")
            .expect_err("the fixture must not parse");
        let failed = PackageEvent::Completed {
            operation_info: make_operation_info("broken"),
            result: OperationResult::Failure(OperationFailure::Package(PackageError::ParseError {
                name: "broken".to_string(),
                packages_path: "/p".into(),
                failed_file: "/p/a\u{200B}b.yml".into(),
                cause: PackageParseError::new(
                    "/p/a\u{200B}b.yml",
                    PackageParseKind::Yaml { cause: source },
                ),
            })),
        };

        let printed = printed_for(DisplayManager::new(false), vec![failed]).await;

        let location = printed
            .iter()
            .map(|(_, line)| line.as_str())
            .find(|line| line.starts_with("/p/a"))
            .unwrap_or_else(|| panic!("no location line in {printed:?}"));
        assert!(location.starts_with(r"/p/a\u{200b}b.yml:"), "{location}");
    }

    // The error summary collects the line printed for a failure, so a refusal
    // the CLI composes names its spec there as it does on the error line.
    #[tokio::test]
    async fn the_error_summary_collects_the_composed_refusal() {
        use selfie::package::event::{OperationFailure, Uncreatable};

        let events: Vec<PackageEvent> = ["a\u{200B}b", "c\u{200B}d"]
            .into_iter()
            .map(|name| PackageEvent::Completed {
                operation_info: make_operation_info(name),
                result: OperationResult::Failure(OperationFailure::Uncreatable {
                    package_name: name.to_string(),
                    reason: Uncreatable::InvalidName,
                }),
            })
            .collect();
        let display = DisplayManager::new(false);
        let display_clone = display.clone();
        EventProcessor::new(display)
            .process_events(Box::pin(stream::iter(events)), |_event| false)
            .await;

        let messages: Vec<String> = display_clone
            .collected_errors()
            .iter()
            .map(|error| error.message.to_string())
            .collect();
        assert!(
            messages[0].starts_with(r"Refusing to create 'a\u{200b}b'"),
            "{messages:?}"
        );
        assert!(
            messages.iter().all(|m| !m.contains('\u{200B}')),
            "{messages:?}"
        );
    }

    // The error summary names each package as a name, so one holding an
    // invisible character shows it as an escape.
    #[tokio::test]
    async fn an_error_summary_names_each_package_escaped() {
        use selfie::package::event::OperationResult;

        let events: Vec<PackageEvent> = ["a\u{200B}b", "c\nd"]
            .into_iter()
            .map(|name| PackageEvent::Completed {
                operation_info: make_operation_info(name),
                result: OperationResult::Failure(test_common::worded_failure("failed")),
            })
            .collect();
        let display = DisplayManager::new(false);
        let display_clone = display.clone();
        EventProcessor::new(display)
            .process_events(Box::pin(stream::iter(events)), |_event| false)
            .await;

        let names: Vec<String> = display_clone
            .collected_errors()
            .iter()
            .map(|error| error.package_name.to_string())
            .collect();
        assert_eq!(names, [r"a\u{200b}b", r"c\nd"]);
    }

    #[test]
    fn the_header_names_the_package_only_when_there_is_one() {
        assert_eq!(
            started_line(&make_operation_info("")),
            "Package check in environment 'test'"
        );
    }

    // A command's own output is hidden at default verbosity without a terminal,
    // and never printed on stdout.
    #[tokio::test]
    async fn command_output_is_hidden_at_normal_verbosity() {
        let info = PackageEvent::Info {
            operation_info: make_operation_info("bat"),
            step: StepId::from_raw(1),
            output: ConsoleOutput::Stdout("==> Pouring bat".to_string()),
        };
        let printed = printed_for(DisplayManager::new(false), vec![info]).await;
        assert!(printed.is_empty(), "{printed:?}");
    }

    fn info(id: u64, output: ConsoleOutput) -> PackageEvent {
        PackageEvent::Info {
            operation_info: make_operation_info("bat"),
            step: StepId::from_raw(id),
            output,
        }
    }

    fn out(text: &str) -> ConsoleOutput {
        ConsoleOutput::Stdout(text.to_string())
    }

    fn err(text: &str) -> ConsoleOutput {
        ConsoleOutput::Stderr(text.to_string())
    }

    // Returns the waiting step `id`, which runs `package`'s install command.
    fn installing(id: u64, package: &str) -> PackageEvent {
        let message: selfie::parts::Parts = [
            selfie::parts::Part::Text("Running the install command for ".into()),
            selfie::parts::Part::Name(package.into()),
        ]
        .into_iter()
        .collect();
        step(StepKind::Waiting(StepId::from_raw(id)), message)
    }

    // Returns `line` as `--verbose` prints it without a terminal, labeled with
    // `package`'s install step.
    fn labeled(package: &str, line: &str) -> String {
        format!("  Running the install command for {package} │ {line}")
    }

    // Returns the command output lines in `printed`, which are the labeled ones.
    fn output_lines(printed: &[(crate::display_manager::Channel, String)]) -> Vec<String> {
        printed
            .iter()
            .filter(|(_, line)| line.contains('│'))
            .map(|(_, line)| line.clone())
            .collect()
    }

    // Returns a processor on `display` whose step 1 runs bat's install command.
    fn running_bat(display: &DisplayManager) -> EventProcessor {
        let mut processor = EventProcessor::new(display.clone());
        processor.handle_event(installing(1, "bat"));
        processor
    }

    // Returns the text of each line in `printed`.
    fn texts(printed: &[(crate::display_manager::Channel, String)]) -> Vec<&str> {
        printed.iter().map(|(_, line)| line.as_str()).collect()
    }

    // Returns where the first line containing `needle` is in `lines`.
    fn index_of(lines: &[&str], needle: &str) -> usize {
        lines
            .iter()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("no line containing {needle:?} in {lines:?}"))
    }

    fn failed_with_stderr(stderr: &[u8]) -> PackageEvent {
        use selfie::package::event::{CommandFailure, OperationFailure};

        PackageEvent::Completed {
            operation_info: make_operation_info("bat"),
            result: OperationResult::Failure(OperationFailure::CommandError(
                CommandFailure::ExecutionFailed {
                    command: "brew install bat".to_string(),
                    exit_code: Some(1),
                    stdout: selfie::commands::BoundedText::bound(b""),
                    stderr: selfie::commands::BoundedText::bound(stderr),
                },
            )),
        }
    }

    // A line the command wrote in two reads prints once, whole.
    #[tokio::test]
    async fn a_line_split_across_two_reads_prints_once() {
        let printed = printed_for(
            verbose(),
            vec![
                installing(1, "bat"),
                info(1, out("Downloading foo")),
                info(1, out(" done\n")),
            ],
        )
        .await;
        assert_eq!(
            output_lines(&printed),
            [labeled("bat", "Downloading foo done")]
        );
    }

    // A read holding several lines prints each as it arrives.
    #[tokio::test]
    async fn several_lines_in_one_read_print_separately() {
        let display = verbose();
        let mut processor = running_bat(&display);
        processor.handle_event(info(1, out("a\nb\n")));
        assert_eq!(
            output_lines(&display.printed()),
            [labeled("bat", "a"), labeled("bat", "b")]
        );
    }

    // A last line with no newline prints when its step ends, still labeled
    // with the step.
    #[tokio::test]
    async fn a_final_fragment_prints_when_its_step_ends() {
        let printed = printed_for(
            verbose(),
            vec![
                installing(1, "bat"),
                info(1, out("x\n")),
                info(1, out("tail")),
                ended(1, StepEnding::Succeeded),
            ],
        )
        .await;
        assert_eq!(
            output_lines(&printed),
            [labeled("bat", "x"), labeled("bat", "tail")]
        );
    }

    // A failed step's tail holds its whole last line, even one with no newline
    // that reached stderr in two reads. The tail prints when the step ends,
    // before the failure, and the failure's stderr leaves it out.
    #[tokio::test]
    async fn a_failed_steps_tail_holds_the_whole_last_line() {
        let display = DisplayManager::new(false).drawing_as_a_terminal();
        let printed = printed_for(
            display,
            vec![
                installing(1, "bat"),
                info(1, err("Error: no ")),
                info(1, err("bottle")),
                ended(1, StepEnding::Failed),
                failed_with_stderr(b"Error: no bottle"),
            ],
        )
        .await;
        let lines = texts(&printed);
        let bottle: Vec<usize> = (0..lines.len())
            .filter(|&i| lines[i].contains("bottle"))
            .collect();
        assert_eq!(bottle.len(), 1, "{lines:?}");
        assert_eq!(lines[bottle[0]].trim(), "Error: no bottle", "{lines:?}");
        assert!(
            bottle[0] < index_of(&lines, "brew install bat"),
            "{lines:?}"
        );
    }

    // A timed-out install's stderr leaves out the lines its step's tail already
    // showed, and reprints only the older ones.
    #[tokio::test]
    async fn a_timed_out_installs_stderr_leaves_out_its_step_tail() {
        use selfie::commands::runner::{TimeLimit, TimedOut};
        use selfie::package::event::{CommandFailure, OperationFailure};

        let lines: Vec<String> = (1..=12).map(|i| format!("err-{i}\n")).collect();
        let mut events = vec![installing(1, "bat")];
        events.extend(lines.iter().map(|line| info(1, err(line))));
        events.push(ended(1, StepEnding::Failed));
        events.push(PackageEvent::Completed {
            operation_info: make_operation_info("bat"),
            result: OperationResult::Failure(OperationFailure::CommandError(
                CommandFailure::InstallTimedOut {
                    timed_out: TimedOut::new(
                        "brew install bat",
                        std::time::Duration::from_secs(60),
                        TimeLimit::Silence,
                    ),
                    stdout: selfie::commands::BoundedText::bound(b""),
                    stderr: selfie::commands::BoundedText::bound(lines.concat().as_bytes()),
                },
            )),
        });
        let display = DisplayManager::new(false).drawing_as_a_terminal();

        let printed = printed_for(display, events).await;

        let lines = texts(&printed);
        let joined = lines.join("\n");
        for i in 1..=12 {
            let line = format!("err-{i}");
            let count = joined.lines().filter(|shown| shown.trim() == line).count();
            assert_eq!(count, 1, "{line} in {lines:?}");
        }
        // The two lines older than the step's 10-line tail come after the error,
        // and the tail before it.
        let error = joined.find("brew install bat").expect("the error printed");
        let at = |line: &str| {
            joined
                .lines()
                .scan(0, |offset, shown| {
                    let start = *offset;
                    *offset += shown.len() + 1;
                    Some((start, shown))
                })
                .find(|(_, shown)| shown.trim() == line)
                .map(|(start, _)| start)
                .unwrap_or_else(|| panic!("no {line} in {lines:?}"))
        };
        assert!(at("err-3") < error && error < at("err-1"), "{lines:?}");
        assert!(error < at("err-2"), "{lines:?}");
    }

    // Returns an install of bat that exited with `code`, its stderr `stderr`.
    fn exited_with(code: i32, stderr: &[u8]) -> PackageEvent {
        use selfie::package::event::{CommandFailure, OperationFailure};

        PackageEvent::Completed {
            operation_info: make_operation_info("bat"),
            result: OperationResult::Failure(OperationFailure::CommandError(
                CommandFailure::ExecutionFailed {
                    command: "brew install bat".to_string(),
                    exit_code: Some(code),
                    stdout: selfie::commands::BoundedText::bound(b""),
                    stderr: selfie::commands::BoundedText::bound(stderr),
                },
            )),
        }
    }

    // Returns the text of every printed line: what follows the last `│ ` of a
    // labeled line, and any other line trimmed.
    fn shown_texts(printed: &[(crate::display_manager::Channel, String)]) -> Vec<String> {
        printed
            .iter()
            .flat_map(|(_, entry)| entry.split('\n'))
            .map(|line| match line.rfind("│ ") {
                Some(at) => line[at + "│ ".len()..].to_string(),
                None => line.trim().to_string(),
            })
            .collect()
    }

    // Returns how many of `texts` are exactly `text`.
    fn count_of(texts: &[String], text: &str) -> usize {
        texts.iter().filter(|shown| *shown == text).count()
    }

    // Returns how many of `texts` contain `needle`.
    fn count_containing(texts: &[String], needle: &str) -> usize {
        texts.iter().filter(|shown| shown.contains(needle)).count()
    }

    // Returns where the first of `texts` containing `needle` is.
    fn at(texts: &[String], needle: &str) -> usize {
        texts
            .iter()
            .position(|text| text.contains(needle))
            .unwrap_or_else(|| panic!("no line containing {needle:?} in {texts:?}"))
    }

    // Returns the events of an install of bat whose step streamed `reads`, one
    // Info event each, failed, and then reported `failure`, in the order the
    // library sends them.
    fn failed_install(reads: Vec<ConsoleOutput>, failure: PackageEvent) -> Vec<PackageEvent> {
        let mut events = vec![installing(1, "bat")];
        events.extend(reads.into_iter().map(|read| info(1, read)));
        events.push(ended(1, StepEnding::Failed));
        events.push(failure);
        events
    }

    // Returns the events of an install whose step streamed `reads` to stderr
    // and then exited 1, with those reads as its stderr.
    fn stderr_failure(reads: &[String]) -> Vec<PackageEvent> {
        failed_install(
            reads.iter().map(|read| err(read)).collect(),
            exited_with(1, reads.concat().as_bytes()),
        )
    }

    // Returns the text of each line a terminal at normal verbosity shows for
    // `events`.
    async fn normal_texts(events: Vec<PackageEvent>) -> Vec<String> {
        let display = DisplayManager::new(false).drawing_as_a_terminal();
        shown_texts(&printed_for(display, events).await)
    }

    // Returns `count` stderr lines named `name-1` onward, each padded with dots
    // to `width` bytes and ended by `end`.
    fn padded_lines(name: &str, count: usize, width: usize, end: &str) -> Vec<String> {
        (1..=count)
            .map(|i| {
                let label = format!("{name}-{i:02}");
                format!(
                    "{label}{}{end}",
                    ".".repeat(width - label.len() - end.len())
                )
            })
            .collect()
    }

    // Asserts that each of `lines` shows exactly once in `texts`.
    fn assert_each_once(texts: &[String], lines: &[String]) {
        for line in lines {
            let line = line.trim_end();
            assert_eq!(count_of(texts, line), 1, "{line} in {texts:?}");
        }
    }

    // Returns the events of fifteen stderr lines, each its own read, from an
    // install that exits 3.
    fn fifteen_lines_exit_3() -> Vec<PackageEvent> {
        let lines: Vec<String> = (1..=15).map(|i| format!("err-{i}\n")).collect();
        failed_install(
            lines.iter().map(|line| err(line)).collect(),
            exited_with(3, lines.concat().as_bytes()),
        )
    }

    // At normal verbosity the tail showed only the last ten lines, so the
    // failure still prints the five older ones, each once.
    #[tokio::test]
    async fn a_normal_failure_prints_the_lines_its_tail_left_out() {
        let texts = normal_texts(fifteen_lines_exit_3()).await;
        let lines: Vec<String> = (1..=15).map(|i| format!("err-{i}")).collect();
        assert_each_once(&texts, &lines);
    }

    // A redacted stderr has no positions to compare with the step's tail. The
    // lines the tail showed are still left out, and the older ones print once.
    #[tokio::test]
    async fn a_redacted_stderr_prints_only_the_lines_its_tail_left_out() {
        let mut lines: Vec<String> = (1..=15).map(|i| format!("err-{i}\n")).collect();
        lines[1] = "old https://user:pass@host/a\n".to_string();
        lines[13] = "new https://user:pass@host/b\n".to_string();
        let texts = normal_texts(stderr_failure(&lines)).await;

        assert_eq!(count_containing(&texts, "old "), 1, "{texts:?}");
        assert_eq!(count_of(&texts, "old https://***@host/a"), 1, "{texts:?}");
        assert_eq!(count_of(&texts, "new https://***@host/b"), 1, "{texts:?}");
        for i in (1..=15).filter(|i| ![2, 14].contains(i)) {
            assert_eq!(count_of(&texts, &format!("err-{i}")), 1, "{i}: {texts:?}");
        }

        // A relay that lost output proves nothing about what was shown, so all
        // of the bound prints.
        let mut events = stderr_failure(&lines);
        events.insert(events.len() - 2, output_lost());
        let texts = normal_texts(events).await;
        assert_eq!(count_of(&texts, "new https://***@host/b"), 2, "{texts:?}");

        // The step skips a line that shows as blank, so one between the lines it
        // showed, or after them, does not make the failure repeat them. Ten
        // lines or fewer were all shown, whatever ends or redraws them.
        for blank in [
            "\n",
            "\n\n",
            "  \n",
            " \t\n",
            "\r\n",
            "\u{1b}[0m\n",
            " \r \n",
        ] {
            for end in ["\n", "\r\n", "\rdone\n"] {
                let lines = [
                    format!("get https://user:pass@host/a{end}"),
                    format!("Error: A{end}"),
                    blank.to_string(),
                    format!("Error: B{end}"),
                    blank.to_string(),
                ];
                let texts = normal_texts(stderr_failure(&lines)).await;
                let shown = texts
                    .iter()
                    .filter(|text| {
                        text.starts_with("get ") || text.starts_with("Error: ") || *text == "done"
                    })
                    .count();
                assert_eq!(shown, 3, "{blank:?}, {end:?}: {texts:?}");
            }
        }
    }

    // A stderr the bound cut prints only the lines the step's tail did not
    // show, with no marker when the tail showed everything the bound elided,
    // whether its lines end in a newline or a carriage return and newline, and
    // whether they arrive one to a read or all in one.
    #[tokio::test]
    async fn a_cut_stderr_prints_only_the_lines_its_tail_left_out() {
        for (end, one_read) in [("\n", false), ("\r\n", false), ("\n", true), ("\r\n", true)] {
            let lines = padded_lines("line", 12, 180, end);
            let reads = if one_read {
                vec![lines.concat()]
            } else {
                lines.clone()
            };
            let texts = normal_texts(stderr_failure(&reads)).await;
            assert_each_once(&texts, &lines);
            assert_eq!(
                count_containing(&texts, "bytes elided"),
                0,
                "{end:?}: {texts:?}"
            );
            assert!(
                at(&texts, "brew install bat") < at(&texts, "line-01"),
                "{end:?}: {texts:?}"
            );
        }
    }

    // A long stderr line the step's tail showed whole, in pieces or not, is
    // not printed again, nor are the lines before it.
    #[tokio::test]
    async fn a_long_stderr_line_its_tail_showed_prints_once() {
        let mut short = padded_lines("short", 5, 20, "\n");
        short.push(format!("long-start{}", "x".repeat(LINE_CAP)));
        short.push(format!("{}long-end\n", "x".repeat(900)));
        let one_write = vec![format!("long-start{}long-end\n", "x".repeat(4980))];
        let three_k = vec![format!("long-start{}long-end\n", "x".repeat(2980))];
        for (case, reads) in [
            ("after short lines", short),
            ("one write", one_write),
            ("3000 bytes", three_k),
        ] {
            let texts = normal_texts(stderr_failure(&reads)).await;
            assert_eq!(
                count_containing(&texts, "long-start"),
                1,
                "{case}: {texts:?}"
            );
            assert_eq!(count_containing(&texts, "long-end"), 1, "{case}: {texts:?}");
            assert_eq!(
                count_containing(&texts, "bytes elided"),
                0,
                "{case}: {texts:?}"
            );
            // Only the first case streams short lines, and each shows once.
            let expected = usize::from(case == "after short lines");
            for i in 1..=5 {
                let line = format!("short-{i:02}{}", ".".repeat(11));
                assert_eq!(count_of(&texts, &line), expected, "{case}: {texts:?}");
            }
        }
    }

    // A long URL that may still hold a credential is shortened while it is held.
    // Every line after it keeps its place in the stream, and the failure prints
    // the URL's line, which the bound cuts, and only the lines the step's tail
    // left out.
    #[tokio::test]
    async fn the_lines_after_a_shortened_url_show_once() {
        let long = "k".repeat(LINE_CAP + 800);
        for after in 1..=12 {
            let mut reads = vec![
                "first\n".to_string(),
                format!("https://{long}"),
                long.clone(),
                format!(" cut {}half", "w ".repeat(LINE_CAP / 2)),
                "rest\nlast-0\n".to_string(),
            ];
            reads.extend((1..=after).map(|i| format!("last-{i}\n")));
            let last: Vec<String> = (0..=after).map(|i| format!("last-{i}")).collect();

            let stream = reads.concat();
            let mut partial = PartialLines::default();
            let mut pieces = reads
                .iter()
                .flat_map(|read| partial.push(StepId::from_raw(1), Channel::Stderr, read))
                .filter_map(|piece| match piece {
                    Piece::Line(line, start) => Some((line, usize::try_from(start).unwrap())),
                    Piece::Frame(_) => None,
                });
            assert_eq!(pieces.next(), Some(("first".to_string(), 0)));
            let (url, start) = pieces.next().unwrap();
            assert!(url.starts_with("https://*** cut w "), "{url}");
            assert_eq!(start, "first\n".len());
            let (lines, starts): (Vec<_>, Vec<_>) = pieces.unzip();
            assert_eq!(lines[0], "halfrest");
            assert_eq!(lines[1..], last);
            for (line, start) in lines.iter().zip(starts) {
                assert_eq!(stream.find(&format!("{line}\n")), Some(start), "{line}");
            }

            let texts = normal_texts(stderr_failure(&reads)).await;
            let failure = at(&texts, "brew install bat") + 1;
            assert_eq!(texts[failure], "first");
            assert!(texts[failure + 1].starts_with("https://***k"), "{texts:?}");
            let left_out = last.len().saturating_sub(10);
            assert_eq!(texts[failure + 2..], last[..left_out]);
            assert_each_once(&texts, &last);
        }
    }

    // A long line among warnings shows in the step's tail, and the failure
    // prints only the warning older than the tail.
    #[tokio::test]
    async fn a_long_line_among_warnings_shows_once_in_the_tail() {
        let mut reads = padded_lines("warn", 6, 300, "\n");
        reads.push(format!("json-start{}", "x".repeat(LINE_CAP)));
        reads.push(format!("{}json-end\n", "x".repeat(900)));
        reads.extend(padded_lines("after", 3, 400, "\n"));
        let texts = normal_texts(stderr_failure(&reads)).await;
        assert_each_once(&texts, &padded_lines("warn", 6, 300, "\n"));
        assert_each_once(&texts, &padded_lines("after", 3, 400, "\n"));
        assert_eq!(count_containing(&texts, "json-start"), 1, "{texts:?}");
        assert_eq!(count_containing(&texts, "json-end"), 1, "{texts:?}");
        assert!(
            at(&texts, "brew install bat") < at(&texts, "warn-01"),
            "{texts:?}"
        );
    }

    // A failure that carries no stderr leaves its long stderr line in the
    // step's tail, which shows it.
    #[tokio::test]
    async fn a_long_stderr_line_shows_when_the_failure_carries_no_stderr() {
        use selfie::commands::runner::{TimeLimit, TimedOut};
        use selfie::package::event::{CommandFailure, OperationFailure};

        let failure = PackageEvent::Completed {
            operation_info: make_operation_info("bat"),
            result: OperationResult::Failure(OperationFailure::CommandError(
                CommandFailure::TimedOut(TimedOut::new(
                    "brew install bat",
                    std::time::Duration::from_secs(60),
                    TimeLimit::Silence,
                )),
            )),
        };
        let reads = vec![
            err(&format!("long-start{}", "x".repeat(LINE_CAP))),
            err(&format!("{}long-end\n", "x".repeat(900))),
        ];
        let texts = normal_texts(failed_install(reads, failure)).await;
        assert_eq!(count_containing(&texts, "long-start"), 1, "{texts:?}");
        assert_eq!(count_containing(&texts, "long-end"), 1, "{texts:?}");
    }

    // When the tail's oldest stderr line lies in what the bound elided, the
    // failure prints the kept head and a marker for only the bytes the tail
    // did not show.
    #[tokio::test]
    async fn a_partly_shown_elision_counts_only_what_the_tail_left_out() {
        // All in one read, each line's start is its position in that read, so
        // a carriage return before each newline must not move it.
        for (end, one_read) in [("\n", false), ("\r\n", true)] {
            let lines = padded_lines("line", 20, 150, end);
            let reads = if one_read {
                vec![lines.concat()]
            } else {
                lines.clone()
            };
            let texts = normal_texts(stderr_failure(&reads)).await;
            assert_eq!(
                count_containing(&texts, "(500 bytes elided)"),
                1,
                "{end:?}: {texts:?}"
            );
            assert_eq!(
                count_containing(&texts, "bytes elided"),
                1,
                "{end:?}: {texts:?}"
            );
            assert_each_once(&texts, &lines[..6]);
            assert_each_once(&texts, &lines[10..]);
        }
    }

    // A stderr whose stream the CLI saw only in part prints whole, so nothing
    // the step did not show is hidden, whether the bound kept it whole or cut
    // it.
    #[tokio::test]
    async fn a_stderr_streamed_only_in_part_prints_whole() {
        let lines: Vec<String> = (1..=5).map(|i| format!("err-{i}\n")).collect();
        let events = failed_install(
            lines[..3].iter().map(|line| err(line)).collect(),
            exited_with(1, lines.concat().as_bytes()),
        );
        let texts = normal_texts(events).await;
        assert_eq!(count_of(&texts, "err-4"), 1, "{texts:?}");
        assert_eq!(count_of(&texts, "err-5"), 1, "{texts:?}");
        assert_eq!(count_of(&texts, "err-1"), 2, "{texts:?}");

        let lines = padded_lines("line", 30, 100, "\n");
        let events = failed_install(
            lines[..25].iter().map(|line| err(line)).collect(),
            exited_with(1, lines.concat().as_bytes()),
        );
        let texts = normal_texts(events).await;
        assert_each_once(&texts, &lines[26..]);
    }

    // When the tail showed less than the bound kept at the end, the failure
    // prints the head, the whole marker, and the kept end's lines the tail
    // left out.
    #[tokio::test]
    async fn a_cut_stderr_prints_the_kept_end_its_tail_left_out() {
        let mut reads = padded_lines("long", 2, 1200, "\n");
        let short = padded_lines("short", 15, 20, "\n");
        reads.extend(short.iter().cloned());
        let texts = normal_texts(stderr_failure(&reads)).await;
        assert_each_once(&texts, &short);
        let elided = reads.concat().len() - 2000;
        assert_eq!(
            count_containing(&texts, &format!("({elided} bytes elided)")),
            1,
            "{texts:?}"
        );
    }

    // A progress bar whose redrawn frames the buffer dropped still counts
    // them, so the lines after it start where the stream has them, whether
    // they arrive with the bar's newline or after it.
    #[tokio::test]
    async fn lines_after_dropped_frames_keep_their_place() {
        let frames: Vec<String> = (0..300)
            .map(|i| format!("\r{i:04} frames drawn so far"))
            .collect();
        let new: Vec<String> = (1..=10).map(|i| format!("new-{i:02}\n")).collect();
        let with_newline = [vec![format!("\n{}", new[0])], new[1..].to_vec()].concat();
        let after_newline = [vec!["\n".to_string()], new.clone()].concat();
        for (case, rest) in [
            ("with the newline", with_newline),
            ("after it", after_newline),
        ] {
            let mut reads = vec!["old\n".to_string()];
            reads.extend(frames.iter().cloned());
            reads.extend(rest);
            let texts = normal_texts(stderr_failure(&reads)).await;
            // The marker joins the head's last frame to the kept tail's, and
            // counts every elided byte, which only the right starts give.
            let elided = reads.concat().len() - 2000;
            let marker = format!("({elided} bytes elided)");
            assert_eq!(count_containing(&texts, &marker), 1, "{case}: {texts:?}");
            let joined = &texts[at(&texts, &marker)];
            assert!(
                joined.ends_with("0299 frames drawn so far"),
                "{case}: {joined}"
            );
            assert_each_once(&texts, &new);
        }
    }

    // Returns a stderr of a 1000-byte line ending in an emoji the bound's head
    // cut splits, then ten 300-byte lines, the first holding an invalid byte.
    fn lossy_stderr() -> Vec<u8> {
        let mut bytes = "a".repeat(999).into_bytes();
        bytes.extend("😀\n".as_bytes());
        for i in 1..=10 {
            let mut line = format!("b-{i:02}").into_bytes();
            line.resize(299, b'b');
            if i == 1 {
                line[100] = 0xFF;
            }
            line.push(b'\n');
            bytes.extend(line);
        }
        bytes
    }

    // A stream with invalid UTF-8 in it cannot be matched by position against
    // a bound cut from the captured bytes, so the failure leaves out, as text,
    // the lines its step's tail showed.
    #[tokio::test]
    async fn a_lossy_stream_against_a_captured_cut_leaves_out_what_the_tail_showed() {
        let bytes = lossy_stderr();
        let streamed = String::from_utf8_lossy(&bytes).into_owned();
        let events = failed_install(vec![err(&streamed)], exited_with(1, &bytes));
        let texts = normal_texts(events).await;
        for i in 1..=10 {
            let label = format!("b-{i:02}");
            let lines = texts.iter().filter(|text| text.starts_with(&label)).count();
            assert_eq!(lines, 1, "{label}: {texts:?}");
        }
        // The whole bound prints, its marker counting every elided byte, less
        // the lines the tail showed.
        let elided = bytes.len() - 2000;
        let marker = format!("({elided} bytes elided)");
        assert_eq!(count_containing(&texts, &marker), 1, "{texts:?}");
    }

    // A line in the kept head that a later line repeats still prints when the
    // stream is matched as text: only the kept tail's lines can be the tail's.
    #[tokio::test]
    async fn a_lossy_match_as_text_keeps_an_older_copy() {
        let mut reads = vec![
            "dup\n".to_string(),
            format!("{}\u{FFFD}\n", "x".repeat(2497)),
        ];
        reads.extend((1..=8).map(|i| format!("l-{i}\n")));
        reads.push("dup\n".to_string());
        let texts = normal_texts(stderr_failure(&reads)).await;
        assert_eq!(count_of(&texts, "dup"), 2, "{texts:?}");
        for i in 1..=8 {
            assert_eq!(count_of(&texts, &format!("l-{i}")), 1, "l-{i}: {texts:?}");
        }
    }

    // A timeout's bound is cut from the text the step streamed, so even a lossy
    // stream matches it by position.
    #[tokio::test]
    async fn a_lossy_timeout_is_matched_by_position() {
        use selfie::commands::runner::{TimeLimit, TimedOut};
        use selfie::package::event::{CommandFailure, OperationFailure};

        let streamed = String::from_utf8_lossy(&lossy_stderr()).into_owned();
        let timed_out = PackageEvent::Completed {
            operation_info: make_operation_info("bat"),
            result: OperationResult::Failure(OperationFailure::CommandError(
                CommandFailure::InstallTimedOut {
                    timed_out: TimedOut::new(
                        "brew install bat",
                        std::time::Duration::from_secs(60),
                        TimeLimit::Silence,
                    ),
                    stdout: selfie::commands::BoundedText::bound(b""),
                    stderr: selfie::commands::BoundedText::bound(streamed.as_bytes()),
                },
            )),
        };
        let texts = normal_texts(failed_install(vec![err(&streamed)], timed_out)).await;
        for i in 1..=10 {
            let label = format!("b-{i:02}");
            let lines = texts.iter().filter(|text| text.starts_with(&label)).count();
            assert_eq!(lines, 1, "{label}: {texts:?}");
        }
        // Only the five bytes of the emoji line the head did not keep are
        // elided from what the tail did not show.
        assert_eq!(count_containing(&texts, "(5 bytes elided)"), 1, "{texts:?}");
    }

    // A carriage return in the kept tail's first line does not erase the
    // marker or the end of the head it follows.
    #[tokio::test]
    async fn a_redrawn_line_at_the_cut_keeps_the_marker() {
        let lines: Vec<String> = (1..=100)
            .map(|k| {
                let body = if k == 80 {
                    format!("l080 {}\rl080 redrawn", "a".repeat(20))
                } else {
                    format!("l{k:03}")
                };
                format!("{body}{}\n", "z".repeat(47 - body.len()))
            })
            .collect();
        let texts = normal_texts(stderr_failure(&lines)).await;
        assert_eq!(count_containing(&texts, "bytes elided"), 1, "{texts:?}");
        let joined = &texts[at(&texts, "bytes elided")];
        assert!(joined.starts_with("l021"), "{joined}");
        assert!(joined.contains("l080 redrawn"), "{joined}");
        for k in (1..=21).chain(81..=100) {
            assert_eq!(
                count_containing(&texts, &format!("l{k:03}")),
                1,
                "l{k:03}: {texts:?}"
            );
        }
        assert_eq!(count_containing(&texts, "l050"), 0, "{texts:?}");
    }

    // A short stderr holding invalid UTF-8 is kept whole by the bound, so it
    // still prints only the lines the tail left out.
    #[tokio::test]
    async fn a_short_lossy_stderr_prints_only_what_the_tail_left_out() {
        let mut bytes = b"x\xFFy\n".to_vec();
        for i in 1..=10 {
            bytes.extend(format!("err-{i}\n").into_bytes());
        }
        let streamed = String::from_utf8_lossy(&bytes).into_owned();
        let texts =
            normal_texts(failed_install(vec![err(&streamed)], exited_with(1, &bytes))).await;
        assert_eq!(count_of(&texts, "x\u{FFFD}y"), 1, "{texts:?}");
        let lines: Vec<String> = (1..=10).map(|i| format!("err-{i}")).collect();
        assert_each_once(&texts, &lines);
    }

    // A failure is matched against its own step: an earlier failed step's
    // tail does not hide a later failure's stderr.
    #[tokio::test]
    async fn a_failure_is_matched_against_its_own_step() {
        use selfie::commands::runner::{TimeLimit, TimedOut};
        use selfie::package::event::{CommandFailure, OperationFailure};

        let timed_out = PackageEvent::Completed {
            operation_info: make_operation_info("bat"),
            result: OperationResult::Failure(OperationFailure::CommandError(
                CommandFailure::TimedOut(TimedOut::new(
                    "brew install bat",
                    std::time::Duration::from_secs(60),
                    TimeLimit::Silence,
                )),
            )),
        };
        let events = vec![
            installing(1, "bat"),
            info(1, err("x\n")),
            ended(1, StepEnding::Failed),
            timed_out,
            installing(2, "bat"),
            ended(2, StepEnding::Failed),
            exited_with(1, b"x\n"),
        ];
        let texts = normal_texts(events).await;
        // The summary of both failures that ends the run is left out.
        let texts = &texts[..at(&texts, "── Errors")];
        assert_eq!(count_of(texts, "x"), 2, "{texts:?}");
    }

    // A line the step's tail showed hides only its own copy at the end of the
    // failure's stderr: an older line with the same text still prints.
    #[tokio::test]
    async fn a_repeated_stderr_line_older_than_the_tail_still_prints() {
        let mut lines = vec!["dup\n".to_string()];
        lines.extend((1..=10).map(|i| format!("l-{i}\n")));
        lines.push("dup\n".to_string());
        let texts = normal_texts(stderr_failure(&lines)).await;
        assert_eq!(count_of(&texts, "dup"), 2, "{texts:?}");
        assert_eq!(count_of(&texts, "l-1"), 1, "{texts:?}");
        assert_eq!(count_of(&texts, "l-2"), 1, "{texts:?}");
    }

    // A stdout line in the step's tail does not hide a stderr line with the
    // same text, once the stderr line has left the tail.
    #[tokio::test]
    async fn a_stdout_tail_line_does_not_hide_the_same_stderr_line() {
        let mut reads = vec![err("Error 1\n")];
        reads.extend((1..=9).map(|i| out(&format!("s-{i}\n"))));
        reads.push(out("Error 1\n"));
        let texts = normal_texts(failed_install(reads, exited_with(1, b"Error 1\n"))).await;
        assert_eq!(count_of(&texts, "Error 1"), 2, "{texts:?}");
        let last = texts.iter().rposition(|t| t == "Error 1").unwrap();
        assert!(at(&texts, "brew install bat") < last, "{texts:?}");
    }

    // Under `--verbose` every stderr line printed as it came, so the failure
    // reprints none of them, not even those older than the step's tail.
    #[tokio::test]
    async fn a_verbose_failure_prints_each_stderr_line_once() {
        let texts = shown_texts(&printed_for(verbose(), fifteen_lines_exit_3()).await);
        let lines: Vec<String> = (1..=15).map(|i| format!("err-{i}")).collect();
        assert_each_once(&texts, &lines);
        assert_eq!(count_containing(&texts, "brew install bat"), 1, "{texts:?}");
    }

    // Under `--verbose` a long stderr line prints once, as its pieces came, and
    // the failure adds no bounded copy of it.
    #[tokio::test]
    async fn a_verbose_long_stderr_line_prints_once() {
        let reads = [
            format!("long-start{}", "x".repeat(LINE_CAP)),
            format!("{}long-end\n", "x".repeat(900)),
        ];
        let texts = shown_texts(&printed_for(verbose(), stderr_failure(&reads)).await);
        assert_eq!(count_containing(&texts, "long-start"), 1, "{texts:?}");
        assert_eq!(count_containing(&texts, "long-end"), 1, "{texts:?}");
        assert_eq!(count_containing(&texts, "bytes elided"), 0, "{texts:?}");
    }

    // Builds the warning the library sends when its relay did not finish.
    fn output_lost() -> PackageEvent {
        PackageEvent::Warning {
            operation_info: make_operation_info("bat"),
            warning: Warning::OutputLost(
                std::iter::once(selfie::parts::Part::Text("some output was lost".into()))
                    .collect::<selfie::parts::Parts>()
                    .into(),
            ),
        }
    }

    // Under `--verbose` a stderr whose relay did not finish still prints with
    // the failure, since some of it never printed.
    #[tokio::test]
    async fn a_verbose_failure_whose_relay_did_not_finish_prints_its_stderr() {
        let lines: Vec<String> = (1..=5).map(|i| format!("err-{i}\n")).collect();
        let mut events = vec![installing(1, "bat")];
        events.extend(lines[..3].iter().map(|line| info(1, err(line))));
        events.push(output_lost());
        events.push(ended(1, StepEnding::Failed));
        events.push(exited_with(1, lines.concat().as_bytes()));
        let texts = shown_texts(&printed_for(verbose(), events).await);
        assert_eq!(count_of(&texts, "err-4"), 1, "{texts:?}");
        assert_eq!(count_of(&texts, "err-5"), 1, "{texts:?}");
    }

    // Under `--verbose` a lossy stream against a bound of the captured bytes
    // printed every line as it came, so the failure prints none again.
    #[tokio::test]
    async fn a_verbose_lossy_failure_prints_each_line_once() {
        let bytes = lossy_stderr();
        let streamed = String::from_utf8_lossy(&bytes).into_owned();
        let events = failed_install(vec![err(&streamed)], exited_with(1, &bytes));
        let texts = shown_texts(&printed_for(verbose(), events).await);
        for i in 1..=10 {
            let label = format!("b-{i:02}");
            let lines = texts.iter().filter(|text| text.starts_with(&label)).count();
            assert_eq!(lines, 1, "{label}: {texts:?}");
        }
        assert_eq!(count_containing(&texts, "bytes elided"), 0, "{texts:?}");
    }

    // A fragment still open when the operation completes prints before the
    // result, labeled with its step.
    #[tokio::test]
    async fn a_fragment_open_at_the_completion_prints_before_it() {
        let printed = printed_for(
            verbose(),
            vec![installing(1, "bat"), info(1, out("frag")), checked()],
        )
        .await;
        assert_eq!(output_lines(&printed), [labeled("bat", "frag")]);
        let lines = texts(&printed);
        assert!(
            index_of(&lines, "frag") < index_of(&lines, "check completed"),
            "{lines:?}"
        );
    }

    // A cancellation is one sentence that names what stopped, once.
    #[tokio::test]
    async fn a_cancellation_prints_what_it_stopped_once() {
        use selfie::package::event::Cancellation;

        for (reason, expected) in [
            (Cancellation::BeforeStart, "Operation canceled before start"),
            (Cancellation::Operation, "Operation canceled"),
            (Cancellation::Deploy, "Deploy canceled"),
            (Cancellation::DriftCheck, "Drift check canceled"),
        ] {
            let printed = printed_for(
                verbose(),
                vec![PackageEvent::Canceled {
                    operation_info: make_operation_info("bat"),
                    reason,
                }],
            )
            .await;
            assert_eq!(texts(&printed), [expected]);
        }
    }

    // A fragment still open when the operation is canceled prints, labeled
    // with its step.
    #[tokio::test]
    async fn a_fragment_open_at_cancel_prints() {
        let printed = printed_for(
            verbose(),
            vec![
                installing(1, "bat"),
                info(1, out("frag")),
                PackageEvent::Canceled {
                    operation_info: make_operation_info("bat"),
                    reason: selfie::package::event::Cancellation::Operation,
                },
            ],
        )
        .await;
        assert_eq!(output_lines(&printed), [labeled("bat", "frag")]);
    }

    // A fragment still open when the stream ends without a result prints,
    // labeled with its step.
    #[tokio::test]
    async fn a_fragment_open_when_the_stream_ends_prints() {
        let printed =
            printed_for(verbose(), vec![installing(1, "bat"), info(1, out("frag"))]).await;
        assert_eq!(output_lines(&printed), [labeled("bat", "frag")]);
    }

    // A line another step writes between the halves of one step's line joins
    // neither, and each prints under its own step.
    #[tokio::test]
    async fn interleaved_steps_keep_their_own_lines() {
        let printed = printed_for(
            verbose(),
            vec![
                installing(1, "bat"),
                installing(2, "fd"),
                info(1, out("Down")),
                info(2, out("other\n")),
                info(1, out("load\n")),
            ],
        )
        .await;
        assert_eq!(
            output_lines(&printed),
            [labeled("fd", "other"), labeled("bat", "Download")]
        );
    }

    // A stderr line written between the halves of a stdout line joins neither.
    #[tokio::test]
    async fn stdout_and_stderr_of_one_step_keep_their_own_lines() {
        let printed = printed_for(
            verbose(),
            vec![
                installing(1, "bat"),
                info(1, out("a")),
                info(1, err("err\n")),
                info(1, out("b\n")),
            ],
        )
        .await;
        assert_eq!(
            output_lines(&printed),
            [labeled("bat", "err"), labeled("bat", "ab")]
        );
    }

    // A progress bar that starts each frame with a carriage return shows the
    // frame being drawn in its step's spinner, and prints nothing.
    #[tokio::test]
    async fn a_bar_that_leads_with_a_carriage_return_shows_in_the_spinner() {
        let display = DisplayManager::new(false).drawing_as_a_terminal();
        let mut processor = running_bat(&display);
        processor.handle_event(info(1, out("\r 10%")));
        assert_eq!(display.waiting_messages(), [" 10%"]);
        processor.handle_event(info(1, out("\r 55%\r 70%")));
        assert_eq!(display.waiting_messages(), [" 70%"]);
        assert!(
            !display.printed().iter().any(|(_, line)| line.contains('%')),
            "{:?}",
            display.printed()
        );
    }

    // A progress bar that ends each frame with a carriage return shows each
    // frame in its step's spinner as it arrives.
    #[tokio::test]
    async fn a_bar_that_ends_with_a_carriage_return_shows_in_the_spinner() {
        let display = DisplayManager::new(false).drawing_as_a_terminal();
        let mut processor = running_bat(&display);
        processor.handle_event(info(1, out(" 10%\r")));
        assert_eq!(display.waiting_messages(), [" 10%"]);
        processor.handle_event(info(1, out(" 55%\r")));
        assert_eq!(display.waiting_messages(), [" 55%"]);
    }

    // Under `--verbose` a progress bar prints one line, its last frame, however
    // many frames it drew.
    #[tokio::test]
    async fn a_bar_under_verbose_prints_one_line() {
        let mut events = vec![installing(1, "bat")];
        events.extend((0..100).map(|percent| info(1, out(&format!("\r{percent}%")))));
        events.push(info(1, out("\r100%\n")));
        let printed = printed_for(verbose(), events).await;
        assert_eq!(output_lines(&printed), [labeled("bat", "100%")]);
    }

    // A failed bar's frames stay out of its step's tail, so its last frame
    // prints once, from the tail, and the failure's stderr repeats none of it.
    #[tokio::test]
    async fn a_failed_bar_prints_once() {
        let display = DisplayManager::new(false).drawing_as_a_terminal();
        let printed = printed_for(
            display,
            vec![
                installing(1, "bat"),
                info(1, err("\r10%")),
                info(1, err("\r55%")),
                info(1, err("\r100%\nboom\n")),
                ended(1, StepEnding::Failed),
                failed_with_stderr(b"\r10%\r55%\r100%\nboom\n"),
            ],
        )
        .await;
        let shown: Vec<&str> = texts(&printed)
            .into_iter()
            .map(str::trim)
            .filter(|line| line.contains('%') || line.contains("boom"))
            .collect();
        assert_eq!(shown, ["100%", "boom"], "{printed:?}");
    }

    // A fragment with no line end shows in its step's spinner while the
    // command works, and prints nothing until its line ends.
    #[tokio::test]
    async fn a_fragment_with_no_line_end_shows_in_the_spinner() {
        let display = DisplayManager::new(false).drawing_as_a_terminal();
        let mut processor = running_bat(&display);
        processor.handle_event(info(1, out("Compiling foo")));
        assert_eq!(display.waiting_messages(), ["Compiling foo"]);
        assert!(
            !display
                .printed()
                .iter()
                .any(|(_, line)| line.contains("Compiling")),
            "{:?}",
            display.printed()
        );
    }

    // Under `--verbose` a bar shows in the spinner after its step's subject,
    // prints nothing while it draws, and leaves the spinner on the subject once
    // its line prints.
    #[tokio::test]
    async fn a_bar_shows_after_the_subject_under_verbose() {
        let display = verbose().drawing_as_a_terminal();
        let mut processor = running_bat(&display);
        processor.handle_event(info(1, out("\r 10%")));
        assert_eq!(
            display.waiting_messages(),
            ["Running the install command for bat │  10%"]
        );
        assert!(
            !display.printed().iter().any(|(_, line)| line.contains('%')),
            "{:?}",
            display.printed()
        );
        processor.handle_event(info(1, out("\r100%\n")));
        assert_eq!(
            display.waiting_messages(),
            ["Running the install command for bat"]
        );
    }

    // Under `--verbose` two steps drawing at once each show their own frame
    // after their own subject.
    #[tokio::test]
    async fn concurrent_bars_keep_their_subjects_under_verbose() {
        let display = verbose().drawing_as_a_terminal();
        let mut processor = running_bat(&display);
        processor.handle_event(installing(2, "fd"));
        processor.handle_event(info(1, out("\r 10%")));
        processor.handle_event(info(2, out("\r 20%")));
        assert_eq!(
            display.waiting_messages(),
            [
                "Running the install command for bat │  10%",
                "Running the install command for fd │  20%",
            ]
        );
    }

    // A bar that redraws past the cap without ever ending a line prints only
    // its last frame, when its step ends, at either verbosity, and whether its
    // frames start or end with the carriage return.
    #[tokio::test]
    async fn a_long_bar_with_no_line_end_prints_only_its_last_frame() {
        let frames = || (0..600).map(|i| info(1, err(&format!("\r{i:04} frames drawn so far"))));
        assert!(600 * "\r0000 frames drawn so far".len() > LINE_CAP);

        let mut events = vec![installing(1, "bat")];
        events.extend(frames());
        events.push(ended(1, StepEnding::Succeeded));
        let printed = printed_for(verbose(), events).await;
        assert_eq!(
            output_lines(&printed),
            [labeled("bat", "0599 frames drawn so far")]
        );

        let mut events = vec![installing(1, "bat")];
        // One read, so the cap meets a buffer that ends at a carriage return.
        let trailing: String = (0..600)
            .map(|i| format!("{i:04} frames drawn so far\r"))
            .collect();
        events.push(info(1, err(&trailing)));
        events.push(ended(1, StepEnding::Succeeded));
        let printed = printed_for(verbose(), events).await;
        assert_eq!(
            output_lines(&printed),
            [labeled("bat", "0599 frames drawn so far")]
        );

        let mut events = vec![installing(1, "bat")];
        events.extend(frames());
        events.push(ended(1, StepEnding::Failed));
        let printed = printed_for(DisplayManager::new(false).drawing_as_a_terminal(), events).await;
        let drawn: Vec<&str> = texts(&printed)
            .into_iter()
            .filter(|line| line.contains("frames drawn"))
            .map(str::trim)
            .collect();
        assert_eq!(drawn, ["0599 frames drawn so far"], "{printed:?}");
    }

    // An escape sequence the cap would cut moves whole onto the next line, so
    // neither line shows a piece of it.
    #[tokio::test]
    async fn an_escape_sequence_cut_by_the_cap_stays_whole() {
        let long = "x".repeat(LINE_CAP - 3);
        let printed = printed_for(
            verbose(),
            vec![
                installing(1, "bat"),
                info(1, out(&format!("{long}\u{1b}[3"))),
                info(1, out("2mred\u{1b}[0m\n")),
            ],
        )
        .await;
        assert_eq!(
            output_lines(&printed),
            [labeled("bat", &long), labeled("bat", "red")]
        );
    }

    // A URL the cap would cut moves whole onto the next line, so neither line
    // shows its credential, also when an escape sequence splits its scheme. One
    // that fills the cap waits for its end.
    #[tokio::test]
    async fn a_url_cut_by_the_cap_shows_no_credential() {
        let plain = "https://user:hunter2@host/r";
        let titled = "https:\u{1b}]0;a b\u{7}//user:hunter2@host/r";
        for (url, before) in [plain, titled]
            .into_iter()
            .flat_map(|url| (1..=url.len()).map(move |before| (url, before)))
        {
            let long = format!("{} ", "x".repeat(LINE_CAP - before - 1));
            let (first, rest) = url.split_at(before);
            let printed = printed_for(
                verbose(),
                vec![
                    installing(1, "bat"),
                    info(1, out(&format!("{long}{first}"))),
                    info(1, out(&format!("{rest}\n"))),
                ],
            )
            .await;
            let lines = output_lines(&printed).concat();
            assert!(!lines.contains("hunter2"), "cut after {before} bytes");
            assert_eq!(
                lines.matches("://***@host").count(),
                1,
                "cut after {before} bytes"
            );
        }

        let printed = printed_for(
            verbose(),
            vec![
                installing(1, "bat"),
                info(1, out(&format!("https://{}", "k".repeat(LINE_CAP)))),
                info(1, out("@host/r\n")),
            ],
        )
        .await;
        assert_eq!(
            output_lines(&printed),
            [labeled("bat", "https://***@host/r")]
        );
    }

    // The spinner gets its frame less a last word that may hold a credential.
    #[tokio::test]
    async fn the_spinner_waits_for_a_url_to_end() {
        let display = DisplayManager::new(false).drawing_as_a_terminal();
        let mut processor = running_bat(&display);
        processor.handle_event(info(1, out("get https:\u{1b}[0m//user:hunter2")));
        assert_eq!(display.waiting_messages(), ["get "]);
    }

    // An escape sequence whose end has yet to arrive does not make the word
    // before it a complete one.
    #[test]
    fn a_frame_shows_no_token_before_a_cut_escape_sequence() {
        for (gap, at) in [
            "]0;a b\u{1b}\\",
            "]0;a b\u{7}",
            "Pq a b\u{1b}\\",
            "[38;5;1m",
        ]
        .into_iter()
        .flat_map(|gap| (1..=gap.len() + 36).map(move |at| (gap, at)))
        {
            let text = format!("get x=hunter2hunter2hunter2\u{1b}{gap}@host:r");
            let at = at.min(text.len());
            let mut partial = PartialLines::default();
            let pieces = partial.push(StepId::from_raw(1), Channel::Stdout, &text[..at]);
            let [Piece::Frame(frame)] = pieces.as_slice() else {
                panic!("{pieces:?}");
            };
            let shown = Output::unfinished(frame);
            // A user of 19 bytes is the longest not taken for a token.
            assert!(shown.as_str().len() < 26, "{at} bytes: {shown}");
        }
    }

    // A buffer full of escape sequences holds only the start of a token, which
    // waits for the rest of it.
    #[test]
    fn a_token_after_many_escape_sequences_is_not_cut() {
        let colors = "\u{1b}[0m".repeat(LINE_CAP / 4);
        for (start, end) in [("", "@host:r\n"), ("https://", "@host/r\n")] {
            for text in [
                format!("{start}{colors}hunter2"),
                format!("{start}hunter2{colors}"),
                format!("{start}hu{colors}nter2"),
            ] {
                let mut partial = PartialLines::default();
                let mut push =
                    |text: &str| partial.push(StepId::from_raw(1), Channel::Stdout, text);
                let first = push(&text);
                assert!(!first.iter().any(|piece| matches!(piece, Piece::Line(..))));
                let last = push(end);
                let [Piece::Line(line, _)] = last.as_slice() else {
                    panic!("{last:?}");
                };
                let shown = format!("{start}***{}", end.trim_end());
                assert_eq!(Output::line(line).as_str(), shown);
            }
        }
        // A `:` alone is held as well.
        let mut partial = PartialLines::default();
        partial.push(StepId::from_raw(1), Channel::Stdout, &format!(":{colors}"));
        assert_eq!(partial.open[0].text, ":");
    }

    // A megabyte of JSON on one line, with no space in it, prints as a few long
    // lines or is held, and never fills the buffer, however small the reads are.
    #[test]
    fn a_line_with_no_space_in_it_prints_in_few_pieces() {
        let started = std::time::Instant::now();
        for unit in [r#""key","#, r#""key":"value","#, r#"{"n":1},"#] {
            let text = unit.repeat(1024 * 1024 / unit.len());
            let mut partial = PartialLines::default();
            let mut lines = 0;
            for read in text.as_bytes().chunks(1000) {
                let read = std::str::from_utf8(read).unwrap();
                let pieces = partial.push(StepId::from_raw(1), Channel::Stdout, read);
                lines += pieces
                    .iter()
                    .filter(|piece| matches!(piece, Piece::Line(..)))
                    .count();
                assert!(partial.open[0].text.len() < LINE_CAP);
            }
            assert!(lines <= 300, "{unit}: {lines} lines");
        }
        // One large read can need more than one cut.
        let read = format!("{},{}", "k".repeat(3000), r#"{"n":1},"#.repeat(LINE_CAP));
        let mut partial = PartialLines::default();
        partial.push(StepId::from_raw(1), Channel::Stdout, &read);
        assert!(partial.open[0].text.len() < LINE_CAP);
        // Reading the line again from its start on every read takes minutes.
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
    }

    // A word that may hold a credential is never printed before it ends, and the
    // buffer stays short however long it grows and whatever it is made of. The
    // lines after it keep their place in the stream.
    #[test]
    fn a_held_word_never_fills_the_buffer() {
        for unit in ["k", "\u{1b}[0m", "k@"] {
            let mut partial = PartialLines::default();
            let mut streamed = 0;
            let mut push = |text: &str| {
                streamed += text.len() as u64;
                let pieces = partial.push(StepId::from_raw(1), Channel::Stdout, text);
                assert!(partial.open[0].text.len() < 3 * LINE_CAP);
                (pieces, streamed)
            };
            push("https://us:");
            for _ in 0..100 {
                let (pieces, _) = push(&unit.repeat(400));
                assert!(
                    !pieces.iter().any(|piece| matches!(piece, Piece::Line(..))),
                    "{pieces:?}"
                );
            }
            let (pieces, before) = push("hunter2@host/r\nsame read\n");
            let [Piece::Line(..), Piece::Line(same, start)] = pieces.as_slice() else {
                panic!("{pieces:?}");
            };
            let same_start = before - "same read\n".len() as u64;
            assert_eq!((same.as_str(), *start), ("same read", same_start));
            let (pieces, _) = push("next\n");
            let [Piece::Line(next, start)] = pieces.as_slice() else {
                panic!("{pieces:?}");
            };
            assert_eq!((next.as_str(), *start), ("next", before));
        }
    }

    // A sequence can be longer than the cap and hold a carriage return. None of its
    // text prints, it splits no credential, and it takes no room.
    #[test]
    fn a_long_sequence_splits_no_credential() {
        let long = "k\r".repeat(2 * LINE_CAP);
        for (open, close) in [
            ("\u{1b}]0;", "\u{7}"),
            ("\u{9d}0;", "\u{9c}"),
            ("\u{1b}P", "\u{1b}\\"),
            ("\u{1b}_", "\u{1b}\\"),
            ("\u{1b}^", "\u{1b}\\"),
            ("\u{1b}X", "\u{1b}\\"),
        ] {
            for (before, after) in [
                ("https:", "//user:hunter2@host/r"),
                ("https://user:hun", "ter2@host/r"),
                ("get hunter2hunter2hunter2", "@host:r"),
            ] {
                let text = format!("{before}{open}{long}{close}{after}\n");
                let mut partial = PartialLines::default();
                let mut printed = String::new();
                let mut read = String::new();
                for c in text.chars() {
                    read.push(c);
                    if read.len() < 1000 && c != '\n' {
                        continue;
                    }
                    for piece in partial.push(StepId::from_raw(1), Channel::Stdout, &read) {
                        let shown = match piece {
                            Piece::Line(line, _) => Output::line(&line),
                            Piece::Frame(frame) => {
                                let shown = Output::unfinished(&frame);
                                assert!(!shown.as_str().contains("hun"), "{shown}");
                                continue;
                            }
                        };
                        printed.push_str(shown.as_str());
                    }
                    read.clear();
                    assert!(partial.open[0].text.len() < LINE_CAP);
                }
                let end = &after[after.find('@').unwrap()..];
                assert!(
                    printed.ends_with(&format!("***{end}")),
                    "{open:?} {printed}"
                );
                assert!(
                    !printed.contains("hun") && !printed.contains('k'),
                    "{printed}"
                );
            }
        }
    }

    // A bar whose frames are too wide for two to fit under the cap still prints
    // only its last frame.
    #[tokio::test]
    async fn a_bar_of_wide_frames_prints_only_its_last_frame() {
        let mut events = vec![installing(1, "bat")];
        let frames: Vec<String> = ['a', 'b', 'c', 'd', 'e']
            .into_iter()
            .map(|c| c.to_string().repeat(2100))
            .collect();
        events.extend(
            frames
                .iter()
                .map(|frame| info(1, out(&format!("\r{frame}")))),
        );
        events.push(ended(1, StepEnding::Succeeded));
        let printed = printed_for(verbose(), events).await;
        assert_eq!(output_lines(&printed), [labeled("bat", &frames[4])]);
    }

    // A finished escape sequence before the cap is no reason to carry
    // anything: the line goes out whole.
    #[tokio::test]
    async fn a_finished_escape_at_the_cap_goes_out_with_its_line() {
        let long = format!("{}\u{1b}[31mred", "x".repeat(LINE_CAP - 8));
        let printed = printed_for(verbose(), vec![installing(1, "bat"), info(1, out(&long))]).await;
        let lines = output_lines(&printed);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].ends_with("xred"), "{lines:?}");
    }

    // A bar whose frames total exactly the cap drops its redrawn frame rather
    // than printing a frame while it draws.
    #[tokio::test]
    async fn a_bar_at_exactly_the_cap_prints_nothing_while_it_draws() {
        let display = verbose();
        let mut processor = running_bat(&display);
        let frame = format!("\r{}", "a".repeat(LINE_CAP / 2 - 1));
        processor.handle_event(info(1, out(&frame)));
        processor.handle_event(info(1, out(&frame)));
        assert_eq!(2 * frame.len(), LINE_CAP);
        assert!(
            output_lines(&display.printed()).is_empty(),
            "{:?}",
            display.printed()
        );
    }

    // Output that never ends a line prints once it reaches the cap, while the
    // step is still running, and not a byte before.
    #[tokio::test]
    async fn a_flood_with_no_line_end_streams_at_the_cap() {
        for (bytes, expected) in [(LINE_CAP, 1), (LINE_CAP - 1, 0)] {
            let display = verbose();
            let mut processor = running_bat(&display);
            let flood = ".".repeat(bytes);
            for piece in flood.as_bytes().chunks(512) {
                let piece = std::str::from_utf8(piece).unwrap();
                processor.handle_event(info(1, out(piece)));
            }
            let printed = output_lines(&display.printed());
            assert_eq!(printed.len(), expected, "{bytes} bytes");
            if expected == 1 {
                assert_eq!(printed[0], labeled("bat", &flood));
            }
        }
    }

    // A failed command's bounded stderr prints with its error, at every
    // verbosity: while it ran, its output was hidden.
    #[tokio::test]
    async fn a_failed_command_shows_its_stderr_at_normal_verbosity() {
        use crate::display_manager::Channel;
        use selfie::package::event::{CommandFailure, OperationFailure};

        let failed = PackageEvent::Completed {
            operation_info: make_operation_info("bat"),
            result: OperationResult::Failure(OperationFailure::CommandError(
                CommandFailure::ExecutionFailed {
                    command: "brew install bat".to_string(),
                    exit_code: Some(1),
                    stdout: selfie::commands::BoundedText::bound(b"==> Pouring bat"),
                    stderr: selfie::commands::BoundedText::bound(b"Error: no bottle"),
                },
            )),
        };
        let printed = printed_for(DisplayManager::new(false), vec![failed]).await;
        assert!(
            printed.contains(&(Channel::Stderr, "Error: no bottle".to_string())),
            "{printed:?}"
        );
        // The stdout tail is for an adapter that did not stream the command's
        // output, and the terminal already showed it.
        assert!(
            !printed.iter().any(|(_, line)| line.contains("Pouring")),
            "{printed:?}"
        );
    }

    // A timed-out install's bounded stderr prints with its error, as a failed
    // one's does, and its stdout tail does not.
    #[tokio::test]
    async fn a_timed_out_install_shows_its_stderr_at_normal_verbosity() {
        use crate::display_manager::Channel;
        use selfie::commands::runner::{TimeLimit, TimedOut};
        use selfie::package::event::{CommandFailure, OperationFailure};

        let timed_out = PackageEvent::Completed {
            operation_info: make_operation_info("bat"),
            result: OperationResult::Failure(OperationFailure::CommandError(
                CommandFailure::InstallTimedOut {
                    timed_out: TimedOut::new(
                        "brew install bat",
                        std::time::Duration::from_secs(60),
                        TimeLimit::Silence,
                    ),
                    stdout: selfie::commands::BoundedText::bound(b"==> Pouring bat"),
                    stderr: selfie::commands::BoundedText::bound(b"Waiting for lock"),
                },
            )),
        };
        let display = DisplayManager::new(false);
        let printed = printed_for(display.clone(), vec![timed_out]).await;
        assert!(
            printed.contains(&(Channel::Stderr, "Waiting for lock".to_string())),
            "{printed:?}"
        );
        assert!(
            !printed.iter().any(|(_, line)| line.contains("Pouring")),
            "{printed:?}"
        );
        // The summary names the command and its stderr, and no exit code.
        let errors = display.collected_errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(
            errors[0]
                .command
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("brew install bat")
        );
        assert_eq!(errors[0].exit_code, None);
        assert_eq!(
            errors[0]
                .stderr
                .iter()
                .flatten()
                .map(Output::as_str)
                .collect::<Vec<_>>(),
            ["Waiting for lock"]
        );
    }

    // An orphaned target deployed from a command holding an invisible character
    // names the command in its warning, and the escaped command follows on the
    // warning's next line.
    #[tokio::test]
    async fn an_orphan_from_a_command_that_reads_as_another_notes_the_command() {
        let orphaned = PackageEvent::DotfileOrphaned {
            operation_info: make_operation_info("bat"),
            source: DotfileSource::Command("echo a\u{200B}b".to_string()),
            target: "/x/.batrc".to_string(),
            package: None,
        };

        let printed = printed_for(DisplayManager::new(false), vec![orphaned]).await;

        let warning = printed
            .iter()
            .map(|(_, line)| line.as_str())
            .find(|line| line.contains("Orphaned"))
            .unwrap_or_else(|| panic!("{printed:?}"));
        let lines: Vec<&str> = warning.lines().collect();
        assert_eq!(lines.len(), 2, "{warning}");
        assert!(
            lines[0].contains("deployed from command: echo a\u{200B}b,"),
            "{warning}"
        );
        assert_eq!(
            lines[1].trim_start(),
            "Escaped: echo a\\u{200b}b",
            "{warning}"
        );
    }

    fn checked() -> PackageEvent {
        use selfie::package::event::{CheckVerdict, OperationSuccess};

        PackageEvent::Completed {
            operation_info: make_operation_info("bat"),
            result: OperationResult::Success(OperationSuccess::PackageChecked {
                package_name: "bat".to_string(),
                environment: "test".to_string(),
                verdict: CheckVerdict::Installed,
                steps_completed: (1, 1).into(),
            }),
        }
    }

    fn ended(id: u64, ending: StepEnding) -> PackageEvent {
        PackageEvent::StepEnded {
            operation_info: make_operation_info("bat"),
            step: StepId::from_raw(id),
            ending,
        }
    }

    // A step that ended collapses to its line when its end arrives, so the line
    // comes before the completion.
    #[tokio::test]
    async fn an_ended_step_collapses_before_the_completion_prints() {
        let display = DisplayManager::new(false).drawing_as_a_terminal();
        let events = vec![
            step(
                StepKind::Waiting(StepId::from_raw(1)),
                "Running the check command for bat",
            ),
            ended(1, StepEnding::Succeeded),
            checked(),
        ];
        let printed = printed_for(display.clone(), events).await;

        let lines: Vec<&str> = printed.iter().map(|(_, line)| line.as_str()).collect();
        assert!(
            lines
                .first()
                .is_some_and(|l| l.starts_with("✓ Running the check command for bat (")),
            "{lines:?}"
        );
        assert!(display.waiting_messages().is_empty());
    }

    // The completion says nothing about a step still open: it is cleared
    // without a line, since only the step's own end says how it went.
    #[tokio::test]
    async fn a_step_open_at_the_completion_is_cleared_without_a_line() {
        let display = DisplayManager::new(false).drawing_as_a_terminal();
        let events = vec![
            step(
                StepKind::Waiting(StepId::from_raw(1)),
                "Running the check command for bat",
            ),
            checked(),
        ];
        let printed = printed_for(display.clone(), events).await;

        assert!(
            !printed.iter().any(|(_, l)| l.contains("Running the check")),
            "{printed:?}"
        );
        assert!(display.waiting_messages().is_empty());
    }

    // A mode's line names its target, since a conflict's diff can come between it and
    // the entry's row.
    #[tokio::test]
    async fn a_mode_is_reported_with_both_values() {
        use selfie::package::event::{DotfileSource, DriftType, ModeDifference, PendingUntil};

        let difference = ModeDifference {
            found: "0644".parse().unwrap(),
            wanted: "0600".parse().unwrap(),
        };
        let source = || DotfileSource::Recorded("bat/config".to_string());
        let set = |dry_run| PackageEvent::DotfileModeSet {
            operation_info: make_operation_info("bat"),
            source: source(),
            target: "/h/.batrc".to_string(),
            difference,
            dry_run,
        };
        let drifted = |drift_type| PackageEvent::DotfileDriftDetected {
            operation_info: make_operation_info("bat"),
            source: source(),
            target: "/h/.batrc".to_string(),
            drift_type,
            mode: Some(difference),
        };
        let events = vec![
            set(false),
            set(true),
            PackageEvent::DotfileModePending {
                operation_info: make_operation_info("bat"),
                source: source(),
                target: "/h/.batrc".to_string(),
                difference,
                until: PendingUntil::ConflictResolved,
            },
            PackageEvent::DotfileModePending {
                operation_info: make_operation_info("bat"),
                source: source(),
                target: "/h/.batrc".to_string(),
                difference,
                until: PendingUntil::ContentSettled,
            },
            drifted(None),
            drifted(Some(DriftType::RepoChanged)),
        ];
        let printed = printed_for(DisplayManager::new(false), events).await;

        let lines: Vec<&str> = printed.iter().map(|(_, line)| line.trim()).collect();
        assert_eq!(
            lines[..4],
            [
                "changed mode of /h/.batrc from 0644 to 0600",
                "would change mode of /h/.batrc from 0644 to 0600",
                "mode of /h/.batrc stays at 0644 until the conflict is resolved, then becomes 0600",
                "mode of /h/.batrc stays at 0644 until its content is settled, then becomes 0600",
            ]
        );
        let details: Vec<&str> = lines
            .iter()
            .filter_map(|line| line.split_once("/h/.batrc  "))
            .map(|(_, detail)| detail)
            .collect();
        assert_eq!(
            details,
            [
                "mode is 0644, not 0600",
                "repo changed, mode is 0644, not 0600"
            ]
        );
    }

    // A line naming a source waits for a block the conflict prompt holds, so it
    // cannot print between the prompt's heading and its line.
    #[tokio::test]
    async fn a_source_line_waits_for_the_prompts_block() {
        use selfie::package::event::{BaseKind, DotfileSource, RepoPath, SourceBase};

        let display = DisplayManager::new(false);
        let mut processor = EventProcessor::new(display.clone());
        let skipped = PackageEvent::DotfileSkipped {
            operation_info: make_operation_info("bat"),
            source: DotfileSource::File(RepoPath {
                base: Some(SourceBase {
                    kind: BaseKind::PackageDirectory,
                    directory: "/r/p".into(),
                }),
                path: "bat/config".into(),
            }),
            target: "/h/.config/bat/config".to_string(),
            reason: selfie::package::event::SkipReason::DryRun,
        };

        let held = display.hold_block();
        let printer = std::thread::spawn(move || processor.handle_event(skipped));
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(display.printed().is_empty(), "{:?}", display.printed());
        drop(held);
        printer.join().unwrap();

        assert_eq!(display.printed().len(), 2, "{:?}", display.printed());
    }

    // A provider command that fails is never shown as done, even though deploy
    // itself completes.
    #[tokio::test]
    async fn a_failed_provider_step_never_shows_done() {
        use selfie::package::event::OperationSuccess;

        let display = DisplayManager::new(false).drawing_as_a_terminal();
        let events = vec![
            step(
                StepKind::Waiting(StepId::from_raw(1)),
                "Running the commands that produce ~/.creds",
            ),
            ended(1, StepEnding::Failed),
            PackageEvent::Warning {
                operation_info: make_operation_info("bat"),
                warning: "Failed to resolve '~/.creds': no session".into(),
            },
            PackageEvent::Completed {
                operation_info: make_operation_info("bat"),
                result: OperationResult::Success(OperationSuccess::DotfilesDeployed {
                    deployed_count: 0,
                    up_to_date_count: 0,
                    dry_run: None,
                    conflict_count: 0,
                    refused_count: 1,
                    failed_count: 0,
                    orphan_count: 0,
                    environment: "test".to_string(),
                    steps_completed: (1, 1).into(),
                }),
            },
        ];
        let printed = printed_for(display, events).await;

        let lines: Vec<&str> = printed.iter().map(|(_, line)| line.as_str()).collect();
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("✗ Running the commands")),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|l| l.starts_with('✓')), "{lines:?}");
    }

    // A refused entry and a failed one each print the library's sentence on
    // stderr, with nothing added: the sentence names the entry itself.
    #[tokio::test]
    async fn a_refused_or_failed_entry_prints_its_sentence_on_stderr() {
        use crate::display_manager::Channel;
        use selfie::package::event::{Condition, EntryOperation, Failure, Location, Refusal};

        let refused = PackageEvent::DotfileRefused {
            operation_info: make_operation_info("bat"),
            package: "bat".to_string(),
            spec_target: "~/.batrc".to_string(),
            refusal: Refusal {
                condition: Condition::Symlink,
                at: Location::Target,
                message: test_common::message("Skipping 'bat/config': a symlink is there"),
            },
        };
        let failed = PackageEvent::DotfileFailed {
            operation_info: make_operation_info("bat"),
            package: "bat".to_string(),
            spec_target: "~/.creds".to_string(),
            failure: Failure {
                operation: EntryOperation::Write,
                error: test_common::message("disk full"),
                message: test_common::message(
                    "'bat' dotfile '~/.creds': Failed to write: disk full",
                ),
            },
        };
        let printed = printed_for(DisplayManager::new(false), vec![refused, failed]).await;

        for sentence in [
            "Skipping 'bat/config': a symlink is there",
            "'bat' dotfile '~/.creds': Failed to write: disk full",
        ] {
            assert!(
                printed
                    .iter()
                    .any(|(stream, line)| *stream == Channel::Stderr && line == sentence),
                "{sentence}: {printed:?}"
            );
        }
    }

    // A summary is the answer at every outcome, so it goes to stdout; an error
    // is not, and stays on stderr.
    #[tokio::test]
    async fn a_found_summary_goes_to_stdout_and_a_failure_to_stderr() {
        use crate::display_manager::Channel;
        use selfie::package::event::{CheckVerdict, OperationSuccess};

        let found = PackageEvent::Completed {
            operation_info: make_operation_info("bat"),
            result: OperationResult::Success(OperationSuccess::PackageChecked {
                package_name: "bat".to_string(),
                environment: "test".to_string(),
                verdict: CheckVerdict::NotInstalled {
                    command: "false".to_string(),
                    exit_code: Some(1),
                    stderr: selfie::commands::BoundedText::bound(b""),
                },
                steps_completed: (1, 1).into(),
            }),
        };
        let printed = printed_for(DisplayManager::new(false), vec![found]).await;
        assert!(
            printed
                .iter()
                .any(|(stream, line)| *stream == Channel::Stdout && line.contains("'bat'")),
            "{printed:?}"
        );
        assert!(
            printed.iter().all(|(stream, _)| *stream == Channel::Stdout),
            "{printed:?}"
        );

        let failed = PackageEvent::Completed {
            operation_info: make_operation_info("bat"),
            result: OperationResult::Failure(test_common::worded_failure("broken")),
        };
        let printed = printed_for(DisplayManager::new(false), vec![failed]).await;
        assert_eq!(printed, vec![(Channel::Stderr, "broken".to_string())]);
    }

    // A spec refused as invalid is an error, not an answer: the summary and every
    // issue go to stderr, and nothing goes to stdout.
    #[tokio::test]
    async fn invalid_spec_prints_each_issue_on_stderr() {
        use crate::display_manager::Channel;
        use selfie::package::event::{OperationFailure, ValidationIssueData};
        use selfie::validation::ValidationLevel;

        let issue = |level, field: &str| ValidationIssueData {
            category: selfie::validation::ValidationErrorCategory::CommandSyntax,
            field: field.to_string(),
            message: "Unmatched double quote in command".into(),
            level,
            suggestion: Some("Add a closing double quote.".to_string()),
            location: None,
        };
        let failed = PackageEvent::Completed {
            operation_info: make_operation_info("tool"),
            result: OperationResult::Failure(OperationFailure::InvalidSpec {
                action: selfie::package::event::SpecWrite::Create,
                package_name: "tool".to_string(),
                issues: vec![
                    issue(ValidationLevel::Error, "environments.work.install"),
                    issue(ValidationLevel::Warning, "environments.work.check"),
                ],
            }),
        };

        let printed = printed_for(DisplayManager::new(false), vec![failed]).await;

        assert_eq!(
            printed,
            vec![
                (
                    Channel::Stderr,
                    "Refusing to create 'tool': it would not pass spec validate (1 error), so \
                     nothing was written"
                        .to_string()
                ),
                (
                    Channel::Stderr,
                    "ERROR environments.work.install: Unmatched double quote in command. Add a \
                     closing double quote."
                        .to_string()
                ),
                (
                    Channel::Stderr,
                    "WARN environments.work.check: Unmatched double quote in command. Add a \
                     closing double quote."
                        .to_string()
                ),
            ]
        );
    }

    fn make_operation_info(package_name: &str) -> selfie::package::event::OperationInfo {
        use selfie::package::event::OperationContext;
        use selfie::package::event::OperationType;

        selfie::package::event::OperationInfo {
            id: uuid::Uuid::new_v4(),
            operation_type: OperationType::PackageCheck,
            package_name: package_name.to_string(),
            environment: "test".to_string(),
            context: OperationContext::default(),
            timestamp: std::time::Instant::now(),
        }
    }

    #[tokio::test]
    async fn a_failed_completion_produces_a_failure_result() {
        use selfie::package::event::OperationResult;

        let op = make_operation_info("nonexistent-test-package");

        let events: Vec<PackageEvent> = vec![
            PackageEvent::Started {
                operation_info: op.clone(),
            },
            PackageEvent::Progress {
                operation_info: op.clone(),
                step: 1,
                total_steps: 2,
                percent_complete: 0.5,
                kind: selfie::package::event::StepKind::Local,
                message: "Loading package file".into(),
            },
            PackageEvent::Completed {
                operation_info: op,
                result: OperationResult::Failure(test_common::worded_failure("Package not found")),
            },
        ];

        let display = DisplayManager::new(false);
        let processor = EventProcessor::new(display);
        let event_stream = Box::pin(stream::iter(events));
        let result = processor.process_events(event_stream, |_event| false).await;

        assert_eq!(result.exit, Exit::Failed);
    }

    // The CLI half of the sudo refusal: exit non-zero, and put the two halves of
    // the refusal in their own channels rather than one blob. Constructed as a
    // stream rather than driven through a service, per the event-consumer
    // convention.
    #[tokio::test]
    async fn a_privilege_refusal_exits_non_zero_and_keeps_its_suggestion() {
        use selfie::package::event::{OperationFailure, OperationResult};
        use selfie::privilege::{Elevation, Privilege, SudoPolicy, WriteScope};

        // Minted through the policy rather than constructed here: `SudoRefusal`'s
        // field is private, so the library is the only thing that can produce
        // one. An adapter cannot fabricate a refusal that never happened.
        struct UnderSudo;
        impl Privilege for UnderSudo {
            fn elevation(&self) -> Elevation {
                Elevation::Sudo
            }
        }
        let refusal = SudoPolicy::new(UnderSudo)
            .refusal(WriteScope::Dotfiles)
            .expect("a sudo run must be refused");

        let events: Vec<PackageEvent> = vec![PackageEvent::Completed {
            operation_info: make_operation_info("dotfiles"),
            result: OperationResult::Failure(OperationFailure::Privilege(refusal)),
        }];

        let display = DisplayManager::new(false);
        let display_for_assert = display.clone();
        let processor = EventProcessor::new(display);
        let event_stream = Box::pin(stream::iter(events));
        let result = processor.process_events(event_stream, |_event| false).await;

        assert_eq!(result.exit, Exit::Failed);

        // The collected detail carries both halves, so `--verbose` summaries and
        // the MCP server's JSON still say what to do about it.
        let collected = display_for_assert.collected_errors();
        let message = collected
            .first()
            .expect("an error was collected")
            .message
            .to_string();
        assert!(message.contains("under sudo"), "got: {message}");
        assert!(message.contains("--allow-sudo"), "got: {message}");
    }

    #[tokio::test]
    async fn test_custom_handler_counts_event_types() {
        use selfie::package::event::OperationResult;

        let op = make_operation_info("nonexistent-test-package");

        let events: Vec<PackageEvent> = vec![
            PackageEvent::Started {
                operation_info: op.clone(),
            },
            PackageEvent::Progress {
                operation_info: op.clone(),
                step: 1,
                total_steps: 3,
                percent_complete: 1.0 / 3.0,
                kind: selfie::package::event::StepKind::Local,
                message: "Step 1".into(),
            },
            PackageEvent::Progress {
                operation_info: op.clone(),
                step: 2,
                total_steps: 3,
                percent_complete: 2.0 / 3.0,
                kind: selfie::package::event::StepKind::Local,
                message: "Step 2".into(),
            },
            PackageEvent::Completed {
                operation_info: op,
                result: OperationResult::Failure(test_common::worded_failure("Failed")),
            },
        ];

        let display = DisplayManager::new(false);
        let processor = EventProcessor::new(display);

        let mut started_events_seen = 0;
        let mut progress_events_seen = 0;
        let mut completed_events_seen = 0;

        let event_stream = Box::pin(stream::iter(events));
        let result = processor
            .process_events(event_stream, |event| match event {
                PackageEvent::Started { .. } => {
                    started_events_seen += 1;
                    false
                }
                PackageEvent::Progress { .. } => {
                    progress_events_seen += 1;
                    false
                }
                PackageEvent::Completed { .. } => {
                    completed_events_seen += 1;
                    false
                }
                _ => false,
            })
            .await;

        assert_eq!(started_events_seen, 1);
        assert_eq!(progress_events_seen, 2);
        assert_eq!(completed_events_seen, 1);
        assert_eq!(result.exit, Exit::Failed);
    }

    #[tokio::test]
    async fn test_canceled_event_stops_processing_with_exit_130() {
        use selfie::package::event::{OperationResult, OperationSuccess};

        let op = make_operation_info("cancel-test-package");

        // Canceled followed by Completed — the Completed should never be processed
        let events: Vec<PackageEvent> = vec![
            PackageEvent::Started {
                operation_info: op.clone(),
            },
            PackageEvent::Canceled {
                operation_info: op.clone(),
                reason: selfie::package::event::Cancellation::Operation,
            },
            PackageEvent::Completed {
                operation_info: op,
                result: OperationResult::Success(OperationSuccess::package_checked(
                    "cancel-test-package".to_string(),
                    "test".to_string(),
                    selfie::package::event::CheckVerdict::Installed,
                    (1, 1).into(),
                )),
            },
        ];

        let display = DisplayManager::new(false);
        let processor = EventProcessor::new(display);
        let event_stream = Box::pin(stream::iter(events));

        let mut events_after_cancel = 0;
        let result = processor
            .process_events(event_stream, |event| {
                if matches!(event, PackageEvent::Completed { .. }) {
                    events_after_cancel += 1;
                }
                false
            })
            .await;

        // Should use exit code 130 (128 + SIGINT)
        assert_eq!(result.exit, Exit::Canceled);
        // Completed event after Canceled should not have been processed
        assert_eq!(events_after_cancel, 0);
    }

    #[tokio::test]
    async fn test_completed_failure_collects_error_detail() {
        use selfie::package::event::{CommandFailure, OperationFailure, OperationResult};

        let op = make_operation_info("fail-pkg");

        let events: Vec<PackageEvent> = vec![PackageEvent::Completed {
            operation_info: op,
            result: OperationResult::Failure(OperationFailure::CommandError(
                CommandFailure::ExecutionFailed {
                    command: "brew install fail-pkg".to_string(),
                    exit_code: Some(1),
                    stdout: selfie::commands::BoundedText::bound(b""),
                    stderr: selfie::commands::BoundedText::bound(b"not found"),
                },
            )),
        }];

        let display = DisplayManager::new(false);
        let display_clone = display.clone();
        let processor = EventProcessor::new(display);
        let event_stream = Box::pin(stream::iter(events));
        processor.process_events(event_stream, |_event| false).await;

        let errors = display_clone.collected_errors();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].package_name.to_string(), "fail-pkg");
        assert_eq!(
            errors[0]
                .command
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("brew install fail-pkg")
        );
        assert_eq!(errors[0].exit_code, Some(1));
        assert_eq!(
            errors[0]
                .stderr
                .iter()
                .flatten()
                .map(Output::as_str)
                .collect::<Vec<_>>(),
            ["not found"]
        );
    }

    // A long install command is named in the summary as the error sentence
    // bounds it, keeping both ends, never whole.
    #[tokio::test]
    async fn a_failure_summary_names_a_long_command_in_its_bounded_form() {
        use selfie::package::event::{CommandFailure, OperationFailure, OperationResult};

        let command = format!("head-{}-tail", "z".repeat(3_000));
        let events = vec![PackageEvent::Completed {
            operation_info: make_operation_info("bat"),
            result: OperationResult::Failure(OperationFailure::CommandError(
                CommandFailure::ExecutionFailed {
                    command: command.clone(),
                    exit_code: Some(1),
                    stdout: selfie::commands::BoundedText::bound(b""),
                    stderr: selfie::commands::BoundedText::bound(b"e"),
                },
            )),
        }];
        let display = DisplayManager::new(false);

        let _ = printed_for(display.clone(), events).await;

        let errors = display.collected_errors();
        let named = errors[0]
            .command
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        assert!(named.len() < 2_100, "{} bytes", named.len());
        assert!(
            named.starts_with("head-") && named.ends_with("-tail"),
            "{named}"
        );
        assert!(named.contains("bytes elided"), "{named}");
    }

    // A completed deploy that refused an entry exits non-zero.
    //
    // The library counts the refusal; this asserts the adapter acts on it. A
    // script checking `$?` is the caller this matters for.
    #[tokio::test]
    async fn a_completed_deploy_that_refused_something_exits_non_zero() {
        use selfie::package::event::{OperationResult, OperationSuccess, StepCount};

        let events: Vec<PackageEvent> = vec![PackageEvent::Completed {
            operation_info: make_operation_info("deploy"),
            result: OperationResult::Success(OperationSuccess::DotfilesDeployed {
                deployed_count: 0,
                up_to_date_count: 0,
                dry_run: None,
                conflict_count: 0,
                refused_count: 1,
                failed_count: 0,
                orphan_count: 0,
                environment: "test".to_string(),
                steps_completed: StepCount::new(1, 1),
            }),
        }];

        let display = DisplayManager::new(false);
        let display_clone = display.clone();
        let processor = EventProcessor::new(display);
        let event_stream = Box::pin(stream::iter(events));
        let result = processor.process_events(event_stream, |_event| false).await;

        assert_eq!(result.exit, Exit::Failed);
        assert_eq!(
            display_clone.collected_errors().len(),
            1,
            "the refusal belongs in the end-of-run summary too"
        );
    }

    // Control: the same event with nothing refused still exits 0.
    //
    // Without this, an implementation that failed every completed deploy would
    // satisfy the test above.
    #[tokio::test]
    async fn a_completed_deploy_that_refused_nothing_exits_zero() {
        use selfie::package::event::{OperationResult, OperationSuccess, StepCount};

        let events: Vec<PackageEvent> = vec![PackageEvent::Completed {
            operation_info: make_operation_info("deploy"),
            result: OperationResult::Success(OperationSuccess::DotfilesDeployed {
                deployed_count: 1,
                up_to_date_count: 0,
                dry_run: None,
                conflict_count: 0,
                refused_count: 0,
                failed_count: 0,
                orphan_count: 0,
                environment: "test".to_string(),
                steps_completed: StepCount::new(1, 1),
            }),
        }];

        let display = DisplayManager::new(false);
        let processor = EventProcessor::new(display);
        let event_stream = Box::pin(stream::iter(events));
        let result = processor.process_events(event_stream, |_event| false).await;

        assert_eq!(result.exit, Exit::Clean);
    }

    #[tokio::test]
    async fn test_completed_failure_without_a_command_collects_error_detail() {
        use selfie::package::event::OperationResult;

        let op = make_operation_info("plain-fail");

        let events: Vec<PackageEvent> = vec![PackageEvent::Completed {
            operation_info: op,
            result: OperationResult::Failure(test_common::worded_failure("something went wrong")),
        }];

        let display = DisplayManager::new(false);
        let display_clone = display.clone();
        let processor = EventProcessor::new(display);
        let event_stream = Box::pin(stream::iter(events));
        processor.process_events(event_stream, |_event| false).await;

        let errors = display_clone.collected_errors();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].package_name.to_string(), "plain-fail");
        assert_eq!(errors[0].message.to_string(), "something went wrong");
        assert!(errors[0].command.is_none());
        assert!(errors[0].exit_code.is_none());
    }

    #[test]
    fn test_title_case_with_different_operations() {
        // Test the ToTitleCase trait with operation names that might come from the system
        assert_eq!("package_check".to_title_case(), "Package check");
        assert_eq!("package_install".to_title_case(), "Package install");
        assert_eq!("package_validate".to_title_case(), "Package validate");
        assert_eq!("PACKAGE_LIST".to_title_case(), "Package list");
    }

    fn file_under(
        kind: selfie::package::event::BaseKind,
        directory: &str,
        path: &str,
    ) -> selfie::package::event::DotfileSource {
        use selfie::package::event::{DotfileSource, RepoPath, SourceBase};

        DotfileSource::File(RepoPath {
            base: Some(SourceBase {
                kind,
                directory: directory.into(),
            }),
            path: path.into(),
        })
    }

    fn package_file(path: &str) -> selfie::package::event::DotfileSource {
        file_under(
            selfie::package::event::BaseKind::PackageDirectory,
            "/r/p",
            path,
        )
    }

    fn dotfiles_file(path: &str) -> selfie::package::event::DotfileSource {
        file_under(
            selfie::package::event::BaseKind::DotfilesDirectory,
            "/r/d",
            path,
        )
    }

    fn previewed(source: selfie::package::event::DotfileSource, target: &str) -> PackageEvent {
        PackageEvent::DotfileSkipped {
            operation_info: make_operation_info("p"),
            source,
            target: target.to_string(),
            reason: selfie::package::event::SkipReason::DryRun,
        }
    }

    fn announced(entries: &[(selfie::package::event::DotfileSource, &str)]) -> PackageEvent {
        PackageEvent::DotfileEntriesPlanned {
            operation_info: make_operation_info("p"),
            entries: entries
                .iter()
                .map(|(source, target)| selfie::package::event::PlannedEntry {
                    source: source.clone(),
                    target: target.to_string(),
                })
                .collect(),
        }
    }

    fn lines(display: &DisplayManager) -> Vec<String> {
        display.printed().into_iter().map(|(_, l)| l).collect()
    }

    // The announced entries fix one set of columns for the whole run, so rows
    // under different headings line up with each other.
    #[test]
    fn rows_under_every_heading_share_the_announced_columns() {
        let display = DisplayManager::new(false);
        let mut processor = EventProcessor::new(display.clone());
        let entries = [
            (package_file("a"), "/h/.a"),
            (package_file("bat/config"), "/h/.config/bat/config"),
            (dotfiles_file("zshrc"), "/h/.zshrc"),
        ];

        processor.handle_event(announced(&entries));
        for (source, target) in &entries {
            processor.handle_event(previewed(source.clone(), target));
        }

        assert_eq!(
            lines(&display),
            vec![
                "Packages: /r/p",
                "would deploy  a          → /h/.a",
                "would deploy  bat/config → /h/.config/bat/config",
                "Dotfiles: /r/d",
                "would deploy  zshrc      → /h/.zshrc",
            ]
        );
    }

    // A file the run had nothing to do for prints nothing, not even its base
    // directory's heading, and the first row that does print still gets one. A
    // file whose permissions the run changed is no such file.
    #[test]
    fn an_up_to_date_file_prints_neither_a_row_nor_a_heading() {
        let up_to_date = |reason| PackageEvent::DotfileSkipped {
            operation_info: make_operation_info("p"),
            source: package_file("a"),
            target: "/h/.a".to_string(),
            reason,
        };
        let display = DisplayManager::new(false);
        let mut processor = EventProcessor::new(display.clone());

        processor.handle_event(up_to_date(SkipReason::UpToDate));
        processor.handle_event(up_to_date(SkipReason::InSync));
        assert_eq!(lines(&display), Vec::<String>::new());

        processor.handle_event(up_to_date(SkipReason::PermissionsTightened));
        assert_eq!(
            lines(&display),
            vec![
                "Packages: /r/p",
                "up to date    a → /h/.a  already in sync (permissions set to owner-only)",
            ]
        );
    }

    // A conflict's block, its row and the diff under it, starts with a blank
    // line, so the diff does not read as part of the row above.
    #[test]
    fn a_conflict_block_is_set_off_from_the_row_above() {
        let display = DisplayManager::new(false);
        let mut processor = EventProcessor::new(display.clone());
        processor.handle_event(previewed(package_file("a"), "/h/.a"));

        processor.handle_event(PackageEvent::DotfileConflict {
            operation_info: make_operation_info("p"),
            source: package_file("b"),
            target: "/h/.b".to_string(),
            detail: ConflictReport::Diff(selfie::package::event::ConflictDiff::new(String::new())),
            declined: false,
        });

        let lines = lines(&display);
        assert_eq!(lines[1], "would deploy  a → /h/.a");
        assert_eq!(lines[2], "", "{lines:?}");
        assert_eq!(lines[3], "conflict      b → /h/.b", "{lines:?}");
    }

    fn private_conflict(diff: &str) -> PackageEvent {
        PackageEvent::DotfileConflict {
            operation_info: make_operation_info("p"),
            source: package_file("b"),
            target: "/h/.b".to_string(),
            detail: ConflictReport::Private {
                because: selfie::package::PrivateBecause::OwnerOnlyMode,
                diff: selfie::package::event::PrivateDiff::new(diff.to_string()),
                resolved_lines: 1,
                current_lines: 2,
            },
            declined: false,
        }
    }

    // What the conflict of a repository file whose diff is `diff` shows, for a private
    // entry or for any other.
    fn conflict_shown(private: bool, private_diffs: PrivateDiffs, diff: &str) -> String {
        let mut event = private_conflict(diff);
        if !private && let PackageEvent::DotfileConflict { detail, .. } = &mut event {
            *detail =
                ConflictReport::Diff(selfie::package::event::ConflictDiff::new(diff.to_string()));
        }
        let display = DisplayManager::new(false);
        let mut processor = EventProcessor::new(display.clone()).with_private_diffs(private_diffs);
        processor.handle_event(event);
        lines(&display).join("\n")
    }

    // A diff the terminal shows is whole and unmasked, where the report's own
    // rendering would be neither.
    #[test]
    fn a_conflict_diff_is_shown_whole() {
        let long = "x".repeat(3000);
        let diff = format!("@@ -1 +1 @@\n-git@old\n+{long}\n");
        for (private, private_diffs) in [
            (false, PrivateDiffs::Hidden),
            (false, PrivateDiffs::Shown),
            (true, PrivateDiffs::Shown),
        ] {
            let shown = conflict_shown(private, private_diffs, &diff);
            assert!(shown.contains("-git@old"), "{shown}");
            assert!(shown.contains(&long), "{shown}");
            assert!(!shown.contains("--show-private-diffs"), "{shown}");
        }
    }

    // The command an install offers for a hidden diff names the package whose
    // conflict it is, whatever the name holds. With no package to name there is no
    // command, since one without a name shows every spec's private files.
    #[test]
    fn a_diff_an_install_hides_is_shown_by_a_command_for_its_package_alone() {
        for (names, command) in [
            (vec!["lib"], Some("lib")),
            (vec!["lib", "app"], Some("app")),
            (vec!["-lib"], Some("-- -lib")),
            (vec!["my app; ls"], Some("'my app; ls'")),
            (vec!["a\0b"], None),
            (vec![], None),
        ] {
            let display = DisplayManager::new(false);
            let hidden = PrivateDiffs::HiddenByInstall(PackageUnderway::default());
            let mut processor = EventProcessor::new(display.clone()).with_private_diffs(hidden);
            for name in &names {
                processor.handle_event(PackageEvent::DotfilesOfPackage {
                    operation_info: make_operation_info("asked-for"),
                    package_name: (*name).to_string(),
                });
            }
            processor.handle_event(private_conflict("@@ -1 +1 @@\n-token\n+x\n"));

            let lines = lines(&display);
            assert!(!lines.concat().contains("token"), "{lines:?}");
            let offered: Vec<&String> = lines
                .iter()
                .filter(|line| line.contains("--show-private-diffs"))
                .collect();
            let expected: Vec<String> = command
                .map(|name| {
                    format!(
                        "  show the diff with: selfie dotfiles deploy --dry-run --show-private-diffs {name}"
                    )
                })
                .into_iter()
                .collect();
            assert_eq!(offered, expected.iter().collect::<Vec<_>>(), "{names:?}");
        }
    }

    // A private entry shows line counts, why, and the flag that
    // shows the diff.
    #[test]
    fn the_conflict_of_a_private_entry_names_the_flag_instead_of_its_content() {
        let shown = conflict_shown(true, PrivateDiffs::Hidden, "@@ -1 +1 @@\n-token\n+x\n");

        assert!(!shown.contains("token"), "{shown}");
        assert!(
            shown.ends_with(
                "  target exists and differs from the repository file\n\n  \
                 repository file : 1 line\n  current target  : 2 lines\n  \
                 (content hidden, since the entry's mode makes it private)\n  \
                 pass --show-private-diffs to show the diff"
            ),
            "{shown}"
        );
    }

    // With no announcement, columns have no width and a row reads single-spaced.
    #[test]
    fn a_row_with_no_announcement_reads_single_spaced() {
        let display = DisplayManager::new(false);
        let mut processor = EventProcessor::new(display.clone());

        processor.handle_event(previewed(package_file("bat/config"), "/h/.b"));

        assert_eq!(
            lines(&display),
            vec!["Packages: /r/p", "would deploy  bat/config → /h/.b"]
        );
    }

    // `process_events`, the path a command takes, prints each row while the
    // stream is still open and before the next event exists, so nothing is
    // held until the run ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rows_stream_through_process_events() {
        use selfie::package::event::OperationResult;
        use std::time::{Duration, Instant};

        let display = DisplayManager::new(false);
        let (send, receive) = futures::channel::mpsc::unbounded::<PackageEvent>();
        let processing = tokio::spawn(
            EventProcessor::new(display.clone()).process_events(Box::pin(receive), |_| false),
        );
        let printed = |row: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if lines(&display).iter().any(|line| line.contains(row)) {
                    return true;
                }
                if Instant::now() > deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        send.unbounded_send(announced(&[
            (package_file("a"), "/h/.a"),
            (package_file("b"), "/h/.b"),
        ]))
        .unwrap();
        send.unbounded_send(previewed(package_file("a"), "/h/.a"))
            .unwrap();
        assert!(
            printed("a → /h/.a"),
            "the first row was held: {:?}",
            lines(&display)
        );
        send.unbounded_send(previewed(package_file("b"), "/h/.b"))
            .unwrap();
        assert!(
            printed("b → /h/.b"),
            "the second row was held: {:?}",
            lines(&display)
        );
        send.unbounded_send(PackageEvent::Completed {
            operation_info: make_operation_info("p"),
            result: OperationResult::Success(test_common::plain_success()),
        })
        .unwrap();
        drop(send);
        processing.await.unwrap();
    }
}
