//! Writing one entry to its target and recording what was written.
//!
//! The target's former content is copied aside first, when there is anywhere to
//! put it and anything worth keeping. Nothing here decides whether an entry should
//! deploy; it carries out a decision already made.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::{
    dotfile_service::{
        appeared, backup,
        diff::{line_count, unified_diff},
    },
    fs::{
        filesystem::{FileSystem, FileSystemError, IfPresent, ModeSet, Placed, WriteMode},
        mode::FileMode,
        target::TargetPath,
    },
    package::event::{
        ConflictDiff, ConflictReport, DotfileSource, EntryOperation, EventSender, FailedOperation,
        ModeDifference, PendingUntil, PrivateDiff, Refusal, RepoPath, SkipReason,
    },
    package::{DotfileEntry, ModesOnDisk, PrivateBecause, SpelledPath},
    parts::Composed as _,
};

use super::apply::EntryOutcome;
use super::refusal::{
    TargetContent, classify_write, guard_refusal, read_target_state, readable_or_refusal,
    refusal_for,
};
use super::state_file::{
    DeployStateFailure, DeployStateWarning, LoadedState, Recorded, Recorder, WritableState,
    save_deploy_state,
};
use super::target_mode::{self, NotSet};

/// Describes a single config file deployment operation
pub(super) struct DeployUnit<'a> {
    /// How events name the source.
    pub(super) event_source: &'a DotfileSource,
    pub(super) target_path: &'a TargetPath,
    /// `target_path` as the deploy state keys it.
    pub(super) target_key: &'a str,
    pub(super) source_content: &'a str,
    pub(super) source_checksum: &'a str,
    /// The source file's execute bits. A target this unit creates gets them.
    pub(super) source_execute: crate::fs::ExecuteBits,
    /// The source file's mode, or `None` when it could not be read.
    pub(super) source_mode: Option<FileMode>,
    /// The entry's `source` as the spec names it, recorded beside the checksum.
    pub(super) source: SpelledPath<'a>,
    /// The spec name of the package the entry belongs to, recorded beside the
    /// checksum. `None` for a package with no spec file behind it.
    pub(super) package: Option<&'a str>,
    /// The name of the package the entry belongs to, for a refusal to name.
    pub(super) package_name: &'a str,
    /// The entry, whose `mode` the target gets.
    pub(super) entry: &'a DotfileEntry,
    /// Where copies of overwritten targets go, or `None` if there is nowhere to
    /// put one. `Some` does not mean a copy will be made.
    // A dry run can have a root here and writes nothing: under a preview ledger
    // `deploy_and_record` never reaches the write.
    pub(super) backups: Option<&'a Path>,
}

impl DeployUnit<'_> {
    /// Why the content of the entry's files is kept out of sight, when it is, for a
    /// target at mode `target`.
    pub(super) fn private_because(&self, target: Option<FileMode>) -> Option<PrivateBecause> {
        self.entry.private_because(ModesOnDisk {
            target,
            repository: self.source_mode,
        })
    }
}

/// What the target held when the deploy decision was made, and whether that
/// answer is still current when the write comes.
#[derive(Clone, Copy)]
pub(super) enum Decided<'a> {
    /// Nothing waited between the decision and the write: this is what the write
    /// replaces, `None` for a target that was absent.
    Now(Option<&'a TargetContent>),
    /// An interactive resolver's prompt ran in between, for as long as the user
    /// took, so the target is looked at and read again before the write.
    BeforePrompt,
}

/// The deploy state an apply reads, and whether the run writes and records.
///
/// Only a real run holds [`Record`](Self::Record), so only a real run writes a
/// repository-file entry, and every such write has a state to be recorded in.
/// A secret-bearing entry's write is not gated by this type.
pub(super) enum Ledger {
    /// A real run: writes targets, and records each write in this state.
    Record(Recorder),
    /// A dry run: writes and records nothing. Holds the state it previews
    /// against, when one could be read.
    Preview(Option<LoadedState>),
}

impl Ledger {
    /// The state this run reads, if it has one.
    pub(super) fn loaded(&self) -> Option<&LoadedState> {
        match self {
            Ledger::Record(recorder) => Some(recorder.loaded()),
            Ledger::Preview(loaded) => loaded.as_ref(),
        }
    }
}

/// Write `unit` to its target and record it, emitting the events for each step.
///
/// The one path from a decision to deploy to a recorded deployment, whatever
/// made the decision: the entry's own drift, or an accepted conflict. Under a
/// [`Ledger::Preview`] it reports what it would do and writes nothing.
///
/// `backed_up` carries what this run has already copied aside, keyed by target,
/// so a target two entries deploy to is copied once.
pub(super) async fn deploy_and_record<F: FileSystem>(
    filesystem: &F,
    sender: &EventSender,
    ledger: &mut Ledger,
    unit: &DeployUnit<'_>,
    decided: Decided<'_>,
    backed_up: &mut HashMap<String, Option<PathBuf>>,
) -> EntryOutcome {
    let Ledger::Record(recorder) = ledger else {
        // A dry run never prompts, so what the decision read is what it previews.
        let current = match decided {
            Decided::Now(current) => current,
            Decided::BeforePrompt => None,
        };
        return skip_in_place(
            filesystem,
            sender,
            ledger,
            unit,
            current,
            SkipReason::DryRun,
        )
        .await;
    };
    // The state is written back here, ahead of the backup and the target write,
    // so a state that cannot be written stops the run before this entry writes.
    let mut loaded = match recorder.writable(filesystem) {
        Ok(loaded) => loaded,
        Err(failure) => {
            return EntryOutcome::Unrecorded(DeployStateFailure::StoppedBeforeWriting(failure));
        }
    };
    // Asked before the write, whose record would answer for itself.
    let former = match loaded.state().get(unit.target_key) {
        Some(_) => backup::Former::Tracked,
        None => backup::Former::Untracked,
    };
    match perform_deploy(filesystem, sender, unit, decided, former, backed_up).await {
        Wrote::Written => {
            match record_and_save(filesystem, &mut loaded, sender, Recorded::Deployed, unit).await {
                Some(reason) => EntryOutcome::Unrecorded(reason),
                None => EntryOutcome::Deployed,
            }
        }
        Wrote::Refused => EntryOutcome::Refused,
        Wrote::Failed => EntryOutcome::Failed,
        Wrote::Kept(during) => {
            appeared::settle(&mut RepoAppeared {
                filesystem,
                sender,
                loaded: &mut loaded,
                unit,
                during,
                mode: None,
            })
            .await
        }
    }
}

/// End an entry whose content is not written, for `reason`, giving its target, last read
/// as `current`, the mode the entry names. A target that no longer holds what was read
/// is settled as one that changed during a write. A dry run says what it would set.
pub(super) async fn skip_in_place<F: FileSystem>(
    filesystem: &F,
    sender: &EventSender,
    ledger: &mut Ledger,
    unit: &DeployUnit<'_>,
    current: Option<&TargetContent>,
    reason: SkipReason,
) -> EntryOutcome {
    let change = current.and_then(|current| {
        target_mode::difference(unit.entry, current.mode).map(|difference| (current, difference))
    });
    if let Ledger::Record(recorder) = ledger
        && let Some((current, difference)) = change
    {
        // A mode is a write too, so the state is written back ahead of it.
        let mut loaded = match recorder.writable(filesystem) {
            Ok(loaded) => loaded,
            Err(failure) => {
                return EntryOutcome::Unrecorded(DeployStateFailure::StoppedBeforeWriting(failure));
            }
        };
        let (target, content) = (unit.target_path, &current.bytes);
        match target_mode::set(filesystem, unit.source, target, content, difference) {
            Ok(ModeSet::Set) => {}
            Ok(ModeSet::Kept) => {
                return appeared::settle(&mut RepoAppeared {
                    filesystem,
                    sender,
                    loaded: &mut loaded,
                    unit,
                    during: appeared::During::Rewrite,
                    mode: None,
                })
                .await;
            }
            Err(not_set) => return mode_not_set(sender, unit, not_set).await,
        }
    }
    let outcome = match reason {
        SkipReason::DryRun => EntryOutcome::WouldDeploy,
        _ => EntryOutcome::UpToDate,
    };
    let difference = change.map(|(_, difference)| difference);
    let (source, target) = (unit.event_source, unit.target_path);
    sender
        .send_dotfile_skipped(
            source,
            target.display(),
            target_mode::skipped_for(reason, difference),
        )
        .await;
    let dry_run = matches!(ledger, Ledger::Preview(_));
    target_mode::announce(sender, source, target, difference, dry_run).await;
    outcome
}

/// End an entry whose conflict is reported and left in place, taking from its target,
/// last read as `current`, the permissions the entry's mode does not give. A dry run says
/// what it would take.
pub(super) async fn leave_conflict<F: FileSystem>(
    filesystem: &F,
    sender: &EventSender,
    ledger: &mut Ledger,
    unit: &DeployUnit<'_>,
    current: Option<&TargetContent>,
) -> EntryOutcome {
    let read = current.and_then(|current| target_mode::difference(unit.entry, current.mode));
    // Read again, since a prompt can have waited for hours: a mode the user tightened
    // meanwhile must not be loosened, and one that was the entry's when the question was
    // asked can have been given permissions since. A target that no longer answers is left
    // to the write to refuse.
    let difference = unit.entry.mode().and_then(|_| {
        filesystem
            .target_mode(unit.target_path)
            .map_or(read, |now| target_mode::difference(unit.entry, now))
    });
    let failed = match ledger {
        Ledger::Preview(_) => {
            let steps = target_mode::while_unsettled(difference);
            let (source, target) = (unit.event_source, unit.target_path);
            target_mode::announce(sender, source, target, steps.removal, true).await;
            target_mode::announce_pending(
                sender,
                source,
                target,
                steps.addition,
                PendingUntil::ConflictResolved,
            )
            .await;
            None
        }
        Ledger::Record(recorder) => {
            // A mode is a write too, so the state is written back ahead of it.
            if target_mode::while_unsettled(difference).removal.is_some()
                && let Err(failure) = recorder.writable(filesystem)
            {
                return EntryOutcome::Unrecorded(DeployStateFailure::StoppedBeforeWriting(failure));
            }
            restrict_mode(filesystem, sender, unit, difference).await
        }
    };
    failed.unwrap_or(EntryOutcome::Conflicted)
}

/// Take from `unit`'s target the permissions its entry does not give, when `difference`
/// names any, and report them and the ones that wait. When that did not work, reports
/// why and returns what the entry ends in.
async fn restrict_mode<F: FileSystem>(
    filesystem: &F,
    sender: &EventSender,
    unit: &DeployUnit<'_>,
    difference: Option<ModeDifference>,
) -> Option<EntryOutcome> {
    let (source, target) = (unit.event_source, unit.target_path);
    let mut steps = target_mode::while_unsettled(difference);
    if steps.removal.is_some() {
        steps = match target_mode::restrict(filesystem, unit.source, target, difference?.wanted) {
            Ok(steps) => steps,
            Err(not_set) => return Some(mode_not_set(sender, unit, not_set).await),
        };
    }
    target_mode::announce(sender, source, target, steps.removal, false).await;
    target_mode::announce_pending(
        sender,
        source,
        target,
        steps.addition,
        PendingUntil::ConflictResolved,
    )
    .await;
    None
}

/// Report why `unit`'s target did not get its mode, and return what the entry ends in.
async fn mode_not_set(
    sender: &EventSender,
    unit: &DeployUnit<'_>,
    not_set: NotSet,
) -> EntryOutcome {
    let (package, target) = (unit.package_name, unit.entry.target());
    match not_set {
        NotSet::Refused(refusal) => {
            sender.send_dotfile_refused(package, target, refusal).await;
            EntryOutcome::Refused
        }
        NotSet::Failed(failure) => {
            sender.send_dotfile_failed(package, target, failure).await;
            EntryOutcome::Failed
        }
    }
}

/// What a write did, before anything is recorded.
enum Wrote {
    Written,
    /// Refused, and already reported.
    Refused,
    /// The copy or the write failed, and was already reported.
    Failed,
    /// The target no longer held what it was last read as holding, and the write
    /// left it as it was. Nothing is reported yet.
    Kept(appeared::During),
}

/// A repository-file entry whose write left in place what it found at its target.
struct RepoAppeared<'a, 'w, F> {
    filesystem: &'a F,
    sender: &'a EventSender,
    loaded: &'a mut WritableState<'w>,
    unit: &'a DeployUnit<'a>,
    // The window in which the target changed, which a warning names.
    during: appeared::During,
    // The target's mode when `reread` read it, `None` before that.
    mode: Option<FileMode>,
}

impl<F: FileSystem> appeared::Appeared for RepoAppeared<'_, '_, F> {
    type Outcome = EntryOutcome;

    fn content(&self) -> &[u8] {
        self.unit.source_content.as_bytes()
    }

    fn target(&self) -> &TargetPath {
        self.unit.target_path
    }

    fn during(&self) -> appeared::During {
        self.during
    }

    fn sender(&self) -> &EventSender {
        self.sender
    }

    async fn reread(&mut self) -> Result<Option<Vec<u8>>, EntryOutcome> {
        match read_again(self.filesystem, self.unit) {
            Ok(current) => Ok(current.map(|current| {
                self.mode = Some(current.mode);
                current.bytes
            })),
            Err(refusal) => {
                self.sender
                    .send_dotfile_refused(self.unit.package_name, self.unit.entry.target(), refusal)
                    .await;
                Err(EntryOutcome::Refused)
            }
        }
    }

    async fn failed(&mut self, failure: FailedOperation) -> EntryOutcome {
        self.sender
            .send_dotfile_failed(self.unit.package_name, self.unit.entry.target(), failure)
            .await;
        EntryOutcome::Failed
    }

    // Recorded in sync even for a tracked entry whose record differs, which the
    // next run would call a conflict: the target holds exactly the source.
    async fn in_sync(&mut self) -> EntryOutcome {
        if let Some(reason) = record_and_save(
            self.filesystem,
            self.loaded,
            self.sender,
            Recorded::InSync,
            self.unit,
        )
        .await
        {
            return EntryOutcome::Unrecorded(reason);
        }
        let (source, target) = (self.unit.event_source, self.unit.target_path);
        let difference = self.mode_difference();
        if let Some(difference) = difference {
            // The state was written back before the write that found what appeared.
            match target_mode::set(
                self.filesystem,
                self.unit.source,
                target,
                self.content(),
                difference,
            ) {
                Ok(ModeSet::Set) => {}
                // Changed once more, so what is there is not what this entry holds. The
                // next run compares it.
                Ok(ModeSet::Kept) => {
                    if let Some(outcome) = self.restrict_mode(Some(difference)).await {
                        return outcome;
                    }
                    let warning = appeared::warning(target, self.during);
                    self.sender.send_composed_warning(warning).await;
                    return EntryOutcome::Conflicted;
                }
                Err(not_set) => return mode_not_set(self.sender, self.unit, not_set).await,
            }
        }
        let reason = target_mode::skipped_for(SkipReason::InSync, difference);
        self.sender
            .send_dotfile_skipped(source, target.display(), reason)
            .await;
        target_mode::announce(self.sender, source, target, difference, false).await;
        EntryOutcome::UpToDate
    }

    async fn conflict(&mut self, current: &[u8]) -> EntryOutcome {
        self.sender
            .send_dotfile_conflict(
                self.unit.event_source,
                self.unit.target_path.display(),
                conflict_report(current, self.mode, self.unit),
                false,
            )
            .await;
        self.restrict_mode(self.mode_difference())
            .await
            .unwrap_or(EntryOutcome::Conflicted)
    }
}

impl<F: FileSystem> RepoAppeared<'_, '_, F> {
    // How the mode of what appeared differs from the one the entry names.
    fn mode_difference(&self) -> Option<ModeDifference> {
        self.mode
            .and_then(|found| target_mode::difference(self.unit.entry, found))
    }

    // The state was written back before the write that found what appeared.
    async fn restrict_mode(&self, difference: Option<ModeDifference>) -> Option<EntryOutcome> {
        restrict_mode(self.filesystem, self.sender, self.unit, difference).await
    }
}

/// Deploy a single config file to its target path and emit events. Records
/// nothing.
async fn perform_deploy<F: FileSystem>(
    filesystem: &F,
    sender: &EventSender,
    unit: &DeployUnit<'_>,
    decided: Decided<'_>,
    former: backup::Former,
    backed_up: &mut HashMap<String, Option<PathBuf>>,
) -> Wrote {
    sender
        .send_dotfile_deploying(unit.event_source, unit.target_path.display())
        .await;

    let current = match last_read(filesystem, unit, decided) {
        Ok(current) => current,
        Err(refusal) => {
            sender
                .send_dotfile_refused(unit.package_name, unit.entry.target(), refusal)
                .await;
            return Wrote::Refused;
        }
    };
    let bytes = current.as_ref().map(|current| current.bytes.as_slice());
    let (if_present, during) = if_present(bytes);

    // `kept` is `Some` only for the entry that actually made the copy, so only it
    // prunes, and only once the write below has landed.
    let mut inserted = false;
    let (backup, kept) = match backed_up.get(unit.target_key) {
        // This run has already settled this target. Report the copy it made --
        // which holds what the target held before the run touched it -- and make
        // no second one. `None` means the run found nothing there to keep.
        //
        // Without this, two entries naming one target destroy the very thing the
        // copy exists for: the first copies the user's file, the second finds the
        // first entry's output, copies that, and the prune deletes the user's.
        // Two entries can name one target -- an apply covers every package, and
        // the only same-target check anywhere looks inside a single package.
        Some(existing) => (existing.clone(), None),
        None => match keep_current(filesystem, unit, bytes, former) {
            Ok(kept) => {
                let path = kept.as_ref().map(|kept| kept.path().to_path_buf());
                // Recorded before the write, not after: a copy that was made and a
                // target write that then failed still holds what the target held,
                // so a later entry for this target must report it.
                backed_up.insert(unit.target_key.to_string(), path.clone());
                inserted = true;
                (path, kept)
            }
            // Left out of `backed_up`, so an entry that kept no copy does not mark
            // the target as settled for a later one.
            Err(failure) => {
                sender
                    .send_dotfile_failed(unit.package_name, unit.entry.target(), failure)
                    .await;
                return Wrote::Failed;
            }
        },
    };

    // Refuses a symlinked target rather than writing through it: the content would
    // otherwise land wherever the link points, which may be a path chosen by
    // whoever planted it.
    // Without a `mode` in the entry, a target created here takes the source's execute
    // bits, so a script in the repository deploys runnable, and an existing one keeps
    // its own mode.
    let written = filesystem.write_file_no_follow_with_mode(
        unit.target_path,
        unit.source_content.as_bytes(),
        if_present,
        match unit.entry.mode() {
            Some(mode) => WriteMode::Exactly(mode),
            None => WriteMode::Usual(unit.source_execute),
        },
    );
    if let Ok(Placed::Kept) = written {
        // What this entry recorded does not cover what the target holds now, so it
        // goes, and a later entry for the target makes a copy of its own. The copy
        // itself stays on disk with any earlier one, as after a failed write: it may
        // be the only record of what the target held before it changed.
        if inserted {
            backed_up.remove(unit.target_key);
        }
        return Wrote::Kept(during);
    }
    if let Err(e) = written {
        // Neither arm records a deployment. A refusal, and all but one failure, leaves
        // the target as it was, so an earlier record still describes it. The exception
        // is a changed file that could not be put back: the target then holds the new
        // content, and the error names the file holding the old. An earlier record is
        // stale then, so the next run reports a conflict, whichever content it finds.
        // The error names its path in both arms, so neither repeats it.
        return match classify_write(unit.source, unit.target_path, &e) {
            // A refusal is not a failure: "Failed to write" would read as something
            // going wrong rather than as selfie declining. Reaching this arm means
            // what refused the write appeared after `classify_entry`'s checks.
            Some(refusal) => {
                sender
                    .send_dotfile_refused(unit.package_name, unit.entry.target(), refusal)
                    .await;
                Wrote::Refused
            }
            None => {
                sender
                    .send_dotfile_failed(unit.package_name, unit.entry.target(), write_failure(&e))
                    .await;
                Wrote::Failed
            }
        };
    }

    // Only now that the overwrite has landed is an earlier copy redundant. Before
    // this point either copy may be the only record of content the target no longer
    // holds: the earlier one always, and this run's when the target changed under the
    // write. Every return above therefore leaves both, and the next successful
    // overwrite removes all but the newest and the `.original` copies. Do not delete
    // either on the way out: a delete path fails too, and losing a copy is worse than
    // keeping a redundant one.
    if let Some(kept) = kept
        && let Some(stale) = kept.prune_earlier(filesystem)
    {
        sender.send_composed_warning(stale).await;
    }

    sender
        .send_dotfile_deployed(
            unit.event_source,
            unit.target_path.display(),
            backup.as_deref(),
        )
        .await;
    let difference = current
        .as_ref()
        .and_then(|current| target_mode::difference(unit.entry, current.mode));
    let (source, target) = (unit.event_source, unit.target_path);
    target_mode::announce(sender, source, target, difference, false).await;
    Wrote::Written
}

/// How a write treats what is at its target when it lands, given what the last
/// read found there, and the window a target it keeps has changed in.
// Never `Replace`: the decision, and any copy made, came from the bytes last read.
// Anything else at the target when the write lands has been neither judged nor
// copied, so it is kept rather than destroyed.
fn if_present(current: Option<&[u8]>) -> (IfPresent, appeared::During) {
    match current {
        None => (IfPresent::Keep, appeared::During::Write),
        Some(bytes) => (
            IfPresent::ReplaceIfHolding(bytes.into()),
            appeared::During::Rewrite,
        ),
    }
}

/// Copy the target's content aside, if this overwrite would destroy any.
///
/// `Ok(None)` when there is nothing to keep: nowhere to put a copy, no target,
/// or the target already holds what is about to be written.
///
/// # Errors
///
/// The failure of the copy, which could not be written. Nothing has been
/// written to the target.
fn keep_current<F: FileSystem>(
    filesystem: &F,
    unit: &DeployUnit<'_>,
    current: Option<&[u8]>,
    former: backup::Former,
) -> Result<Option<backup::Kept>, FailedOperation> {
    let Some(root) = unit.backups else {
        return Ok(None);
    };
    // Nothing there: nothing to keep, and the write creates it.
    let Some(current) = current else {
        return Ok(None);
    };

    // Decided from the bytes rather than from the deploy decision. A refresh whose
    // repository file changed is `Deploy` and overwrites differing content with no
    // prompt at all, so gating on an accepted conflict would leave the commonest
    // overwrite uncovered.
    if current == unit.source_content.as_bytes() {
        return Ok(None);
    }

    backup::keep(filesystem, root, unit.target_key, current, former).map(Some)
}

/// What the target holds as its write is about to happen: `None` for nothing
/// there.
///
/// # Errors
///
/// The refusal of the entry for what a read made now found instead of a file.
fn last_read<'d, F: FileSystem>(
    filesystem: &F,
    unit: &DeployUnit<'_>,
    decided: Decided<'d>,
) -> Result<Option<Cow<'d, TargetContent>>, Refusal> {
    match decided {
        Decided::Now(current) => Ok(current.map(Cow::Borrowed)),
        // Read again rather than reuse the bytes the decision was made from: the
        // earlier read is what the user was shown, and this one is what the write
        // is about to destroy. Copying the first would keep bytes that are still
        // reachable and lose the ones that are not.
        Decided::BeforePrompt => {
            read_again(filesystem, unit).map(|current| current.map(Cow::Owned))
        }
    }
}

/// What the target holds now: `None` for nothing there.
///
/// # Errors
///
/// The refusal of the entry for what the read found instead of a file.
fn read_again<F: FileSystem>(
    filesystem: &F,
    unit: &DeployUnit<'_>,
) -> Result<Option<TargetContent>, Refusal> {
    // The guard first, as before every read of a target: a fifo or device
    // node put in place during a prompt must not be opened at all.
    if let Some(refusal) = guard_refusal(filesystem, unit.target_path) {
        return Err(refusal_for(unit.source, &refusal));
    }
    readable_or_refusal(
        unit.source,
        unit.target_path,
        read_target_state(filesystem, unit.target_path),
    )
}

/// The report of a conflict between `unit`'s source and `current`, the bytes of the
/// target, whose mode is `mode`.
pub(super) fn conflict_report(
    current: &[u8],
    mode: Option<FileMode>,
    unit: &DeployUnit<'_>,
) -> ConflictReport {
    let diff = conflict_diff(current, unit);
    let Some(because) = unit.private_because(mode) else {
        return ConflictReport::Diff(ConflictDiff::new(diff));
    };
    ConflictReport::Private {
        because,
        diff: PrivateDiff::new(diff),
        resolved_lines: line_count(unit.source_content.as_bytes()),
        current_lines: line_count(current),
    }
}

/// The diff a conflict between `current`, the target's bytes, and `unit`'s
/// source shows.
fn conflict_diff(current: &[u8], unit: &DeployUnit<'_>) -> String {
    // Lossy only for display: the decision compared the raw bytes.
    unified_diff(
        &String::from_utf8_lossy(current),
        unit.source_content,
        &unit.target_path.display().to_string(),
        // Relative, as the line above the diff names it.
        &unit.event_source.relative().to_string(),
    )
}

/// The failure of a write to a target, named by `error`.
pub(super) fn write_failure(error: &FileSystemError) -> FailedOperation {
    FailedOperation::new(EntryOperation::Write, error.parts())
}

/// Record `unit` in the loaded state and write the state back. On failure,
/// warns with what happened to the target and returns the reason the run stops.
// Only a real run's ledger hands out the state this takes. The state is written
// after every record, so a run that cannot write it has recorded everything
// before the failing entry. Stopping on the first failure keeps the
// unrecorded set to one entry: a state directory that refused this write
// refuses the next one too. An unrecorded target is re-evaluated by the next
// run as untracked: one whose content still matches its source is recorded
// silently through the in-sync skip arm, and only one whose source has
// changed since is asked about.
pub(super) async fn record_and_save<F: FileSystem>(
    filesystem: &F,
    loaded: &mut WritableState<'_>,
    sender: &EventSender,
    recorded: Recorded,
    unit: &DeployUnit<'_>,
) -> Option<DeployStateFailure> {
    // With a base, the record holds the path relative to it, which is what the
    // base means; the spec's spelling is relative to the spec file instead.
    let (source, base) = match unit.event_source {
        DotfileSource::File(RepoPath {
            base: Some(base),
            path,
        }) => (path.to_string_lossy(), Some(base.kind)),
        // A template is never recorded; it takes the secret-bearing path.
        DotfileSource::File(RepoPath { base: None, .. })
        | DotfileSource::Template { .. }
        | DotfileSource::Command(_)
        | DotfileSource::Recorded(_) => {
            (std::borrow::Cow::Borrowed(unit.source.as_written()), None)
        }
    };
    loaded.state_mut().record_deployment(
        unit.target_key,
        &source,
        unit.source_checksum,
        unit.package,
        base,
    );
    let Err(e) = save_deploy_state(filesystem, loaded) else {
        return None;
    };
    let target = unit.target_path.path().to_path_buf();
    sender
        .send_composed_warning(DeployStateWarning::NotRecorded {
            recorded,
            target: target.clone(),
            error: e,
        })
        .await;
    Some(DeployStateFailure::StoppedAfterRecording { target })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{MockFileSystem, target::repository_path};
    use crate::package::event::{OperationContext, OperationType};

    const KEY: &str = "/home/me/.config/app.toml";

    fn sender() -> EventSender {
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        EventSender::new_with_context(
            tx,
            OperationType::DotfileApply,
            String::new(),
            String::new(),
            OperationContext::default(),
        )
    }

    // Deploy one repository file to `KEY`, which the decision found absent, through
    // `fs`, with `backed_up` as the run has it so far.
    async fn deploy_absent(
        fs: &MockFileSystem,
        backed_up: &mut HashMap<String, Option<PathBuf>>,
    ) -> Wrote {
        let target = repository_path(Path::new(KEY));
        let source = DotfileSource::File(RepoPath {
            base: None,
            path: PathBuf::from("/repo/app.toml"),
        });
        let unit = DeployUnit {
            event_source: &source,
            target_path: &target,
            target_key: KEY,
            source_content: "content",
            source_checksum: "checksum",
            source_execute: crate::fs::ExecuteBits::NONE,
            source_mode: None,
            source: SpelledPath::new("app.toml"),
            package: None,
            package_name: "app",
            entry: &DotfileEntry::new("app.toml", "~/.config/app.toml"),
            backups: Some(Path::new("/state/backups")),
        };
        let former = backup::Former::Untracked;
        perform_deploy(fs, &sender(), &unit, Decided::Now(None), former, backed_up).await
    }

    // A target an earlier entry already settled is still written as the last read
    // found it, here the decision's own: one that found it absent keeps what is there. Two entries reach this arm only when they share a
    // deploy-state key, which apply refuses as a collision first, so it is held
    // here rather than through apply.
    #[tokio::test]
    async fn a_target_already_settled_and_last_read_as_absent_keeps_what_is_there() {
        let mut fs = MockFileSystem::new();
        fs.expect_write_file_no_follow_with_mode()
            .withf(|_, _, if_present, _| *if_present == IfPresent::Keep)
            .times(1)
            .returning(|_, _, _, _| Ok(Placed::Written));
        let mut backed_up = HashMap::from([(KEY.to_string(), None)]);

        let wrote = deploy_absent(&fs, &mut backed_up).await;

        assert!(matches!(wrote, Wrote::Written));
    }

    // The `None` an entry records says the run found nothing to keep at the target.
    // Once something has appeared there, that is false, so the entry takes it back.
    #[tokio::test]
    async fn a_write_that_kept_what_appeared_leaves_the_target_unsettled() {
        let mut fs = MockFileSystem::new();
        fs.expect_write_file_no_follow_with_mode()
            .times(1)
            .returning(|_, _, _, _| Ok(Placed::Kept));
        let mut backed_up = HashMap::new();

        let wrote = deploy_absent(&fs, &mut backed_up).await;

        assert!(matches!(wrote, Wrote::Kept(appeared::During::Write)));
        assert!(!backed_up.contains_key(KEY), "{backed_up:?}");
    }

    // What an earlier entry recorded is that entry's, and still true: its copy
    // holds what the target held before the run touched it.
    #[tokio::test]
    async fn a_write_that_kept_what_appeared_leaves_the_earlier_copy_recorded() {
        let mut fs = MockFileSystem::new();
        fs.expect_write_file_no_follow_with_mode()
            .times(1)
            .returning(|_, _, _, _| Ok(Placed::Kept));
        let copy = PathBuf::from("/state/backups/app.toml/copy");
        let mut backed_up = HashMap::from([(KEY.to_string(), Some(copy.clone()))]);

        let wrote = deploy_absent(&fs, &mut backed_up).await;

        assert!(matches!(wrote, Wrote::Kept(appeared::During::Write)));
        assert_eq!(backed_up.get(KEY), Some(&Some(copy)), "{backed_up:?}");
    }
}
