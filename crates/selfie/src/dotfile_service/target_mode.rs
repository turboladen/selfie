//! Giving a target the mode its entry names, whether or not its content is
//! written.

use crate::{
    fs::{FileMode, FileSystem, FileSystemError, ModeSet, TargetPath},
    package::{
        DotfileEntry, SpelledPath,
        event::{
            DotfileSource, EntryOperation, EventSender, FailedOperation, ModeDifference, ModeSteps,
            PendingUntil, Refusal, SkipReason,
        },
    },
    parts::Composed as _,
};

use super::refusal::classify_write;

/// How `found`, the mode of the target, differs from the one `entry` names, or
/// `None` when it does not or `entry` names none.
pub(super) fn difference(entry: &DotfileEntry, found: FileMode) -> Option<ModeDifference> {
    entry
        .mode()
        .and_then(|wanted| ModeDifference::between(found, wanted))
}

/// Why a target did not get its mode.
pub(super) enum NotSet {
    /// What is at the target is not a file selfie sets a mode on.
    Refused(Refusal),
    /// The operation failed.
    Failed(FailedOperation),
}

/// Set the mode `difference` wants on `target`, if it still holds `content`, the bytes
/// that were compared. `named` is how a refusal names the entry.
pub(super) fn set<F: FileSystem>(
    filesystem: &F,
    named: SpelledPath<'_>,
    target: &TargetPath,
    content: &[u8],
    difference: ModeDifference,
) -> Result<ModeSet, NotSet> {
    filesystem
        .set_mode_if_holding(target, content, difference.wanted)
        .map_err(|error| not_set(named, target, &error))
}

/// Take from `target`, whatever it holds, the permissions that `wanted` does not give:
/// the removal is what was taken, and the addition is what waits.
pub(super) fn restrict<F: FileSystem>(
    filesystem: &F,
    named: SpelledPath<'_>,
    target: &TargetPath,
    wanted: FileMode,
) -> Result<ModeSteps, NotSet> {
    filesystem
        .restrict_mode(target, wanted)
        .map(|found| while_unsettled(ModeDifference::between(found, wanted)))
        .map_err(|error| not_set(named, target, &error))
}

fn not_set(named: SpelledPath<'_>, target: &TargetPath, error: &FileSystemError) -> NotSet {
    match classify_write(named, target, error) {
        Some(refusal) => NotSet::Refused(refusal),
        None => NotSet::Failed(FailedOperation::new(
            EntryOperation::PermissionFix,
            error.parts(),
        )),
    }
}

/// What becomes of the mode of a target whose content a run does not settle, since it
/// conflicts or could not be produced: the removal is made now, and the addition once the
/// content is settled.
// The content is not known to be the entry's. Taking permissions away exposes nothing.
// Giving one could publish what the user locked down.
pub(super) fn while_unsettled(difference: Option<ModeDifference>) -> ModeSteps {
    difference.map(ModeDifference::steps).unwrap_or_default()
}

/// Why an entry whose content is not written is reported as skipped: `reason`, unless
/// the target already holds the content and `difference` is what the run changes.
pub(super) fn skipped_for(reason: SkipReason, difference: Option<ModeDifference>) -> SkipReason {
    match reason {
        SkipReason::UpToDate | SkipReason::InSync if difference.is_some() => SkipReason::ModeOnly,
        reason => reason,
    }
}

/// Report the permissions withheld from the target, if any are.
pub(super) async fn announce_pending(
    sender: &EventSender,
    source: &DotfileSource,
    target: &TargetPath,
    addition: Option<ModeDifference>,
    until: PendingUntil,
) {
    if let Some(difference) = addition {
        sender
            .send_dotfile_mode_pending(source, target.display(), difference, until)
            .await;
    }
}

/// Report the mode a run set, or with `dry_run` would set, if any.
pub(super) async fn announce(
    sender: &EventSender,
    source: &DotfileSource,
    target: &TargetPath,
    difference: Option<ModeDifference>,
    dry_run: bool,
) {
    if let Some(difference) = difference {
        sender
            .send_dotfile_mode_set(source, target.display(), difference, dry_run)
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{MockFileSystem, target::repository_path};
    use std::path::{Path, PathBuf};

    fn set_failing_with(error: FileSystemError) -> NotSet {
        let mut fs = MockFileSystem::new();
        fs.expect_set_mode_if_holding()
            .return_once(move |_, _, _| Err(error))
            .times(1);
        let difference = ModeDifference {
            found: FileMode::of_bits(0o644),
            wanted: FileMode::of_bits(0o600),
        };
        let target = repository_path(Path::new("/home/me/.npmrc"));
        set(
            &fs,
            SpelledPath::new("npm/npmrc"),
            &target,
            b"x",
            difference,
        )
        .expect_err("the port failed")
    }

    // A link put there since the read is a refusal, as it is for a write. A mode that
    // may not be changed is a failure.
    #[test]
    fn a_mode_that_is_not_set_is_refused_or_failed_by_what_stopped_it() {
        let link = FileSystemError::SymlinkedTarget {
            path: PathBuf::from("/home/me/.npmrc"),
            points_to: None,
        };
        assert!(matches!(set_failing_with(link), NotSet::Refused(_)));

        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let failed = set_failing_with(FileSystemError::IoError(denied.into()));
        assert!(matches!(failed, NotSet::Failed(_)));
    }
}
