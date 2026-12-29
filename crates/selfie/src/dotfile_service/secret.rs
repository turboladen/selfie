//! Deploying the secret-bearing entries of one package.
//!
//! Resolved content stays in memory throughout: compared against the target
//! directly, written owner-only, never recorded in deploy state and never put in
//! an event.

use std::path::Path;

use tokio_util::sync::CancellationToken;

use crate::{
    commands::CommandRunner,
    config::SelfieConfig,
    dotfile_service::{
        port::{Asked, ConflictDetail, ConflictResolution, put_to_resolver},
        resolve::{ResolvedContent, resolve_content},
    },
    fs::{
        filesystem::{FileSystem, FileSystemError, IfPresent, ModeSet, Placed, PrivateMode},
        target::TargetPath,
    },
    package::{
        DotfileEntry, SpelledPath,
        event::{
            ConflictReport, EntryOperation, EventSender, FailedOperation, LinkAtTarget,
            ModeDifference, PendingUntil, Refusal, Settle, SkipReason, StepEnding,
        },
    },
};

use super::appeared;
use super::classify::{SecretEntry, secret_target_link};
use super::deploy_entry::write_failure;
use super::diff::line_count;
use super::port::DeployOptions;
use super::refusal::{
    Link, TargetState, Unrun, classify_link, classify_write, read_target_state,
    readable_or_refusal, refusal_for, repository_place_refusal,
};
use super::state_file::StateLoadFailure;
use super::target_mode::{self, NotSet};
use crate::parts::{Composed as _, Message, Parts};

/// The program a command runs: its first word after any leading `NAME=value`
/// assignments, as the shell reads it, or `None` for a command the shell would
/// reject, such as one with an unclosed quote.
// Split as the shell splits, so a quoted assignment value containing spaces is one
// word. A full path and a wrapper such as `sh -c` or `env` are taken as written.
pub(super) fn program_of(command: &str) -> Option<String> {
    shlex::split(command)?
        .into_iter()
        .find(|word| !is_assignment(word))
}

/// Whether `word` is a shell variable assignment, `NAME=value`.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Every program `entry` would run: its command's, or each binding's.
pub(super) fn programs_of(entry: &DotfileEntry) -> Vec<String> {
    match entry.command() {
        Some(command) => program_of(command).into_iter().collect(),
        None => entry
            .vars()
            .values()
            .filter_map(|c| program_of(c))
            .collect(),
    }
}

/// A conflict report describing shape without revealing content.
///
/// Line counts distinguish a rotated value (1 line vs 1 line) from a hand-edited
/// file (1 line vs 12 lines), which is the distinction a user needs in order to
/// choose between overwrite and skip. They are the most this can say: anything
/// derived from the bytes themselves is content.
fn secret_conflict_report(incoming: &[u8], current: &[u8]) -> ConflictReport {
    ConflictReport::Hidden {
        resolved_lines: line_count(incoming),
        current_lines: line_count(current),
    }
}

/// Outcome of handling one secret-bearing entry.
pub(super) enum SecretOutcome {
    Deployed,
    /// The target already holds the content, or was left for the next run to
    /// tighten.
    UpToDate,
    /// A dry run found a symlink a real run would replace.
    WouldDeploy,
    /// A dry run did not run the entry's commands, so whether a real one would
    /// write it is unknown.
    Unverified,
    Conflicted,
    /// Refused for a condition at its target or its template, and already
    /// reported. The caller decides whether to abort based on `stop_on_error`.
    Refused,
    /// An operation failed without a command failing, and was already reported.
    /// The caller decides whether to abort based on `stop_on_error`.
    Failed,
    /// A command the entry ran failed. A failure like `Failed`, and carries the
    /// failed command's program so the caller can hold back that program's later
    /// commands in this run.
    CommandFailed(String),
    /// The caller's write-back before the write failed, so nothing was written.
    StateNotWritable(StateLoadFailure),
    /// The run was canceled while the entry's commands ran. Neither refused nor
    /// failed, and nothing was reported: the entry was not finished, and the run
    /// ends canceled.
    Canceled,
}

/// What [`SecretDeploy::deploy`] calls before it writes a target or asks about a
/// conflict: `Err` with the reason stops the entry with nothing written.
pub(super) type BeforeWrite<'g> = dyn FnMut() -> Result<(), StateLoadFailure> + Send + 'g;

/// A phase either lets the deploy continue, or ends it with an outcome.
///
/// `?` then reads as "stop here if this phase decided the entry's fate", which
/// is what every one of these steps does.
type Phase<T = ()> = Result<T, SecretOutcome>;

/// Why a write of a secret target did not happen.
enum NotWritten {
    /// The target lands where a push could publish it, or that could not be told.
    Refused(Refusal),
    /// The write was tried and failed.
    Failed(FileSystemError),
}

/// What the looks and the read found at a secret target just before the write.
enum Found {
    /// A symlink, which is replaced whatever it points at.
    Link(Link),
    /// The bytes of the regular file at the target, or `None` when nothing is
    /// there. `None` never stands for a target that could not be read: that is
    /// refused before a `Found` exists.
    Current(Option<Vec<u8>>),
}

/// Say that a symlinked target was replaced, naming the link and its destination.
///
/// Worded as what happened, and sent only after the write succeeds, so it can
/// never precede a refusal or a failed write.
// Deliberately not `refusal_for`: nothing was refused. The entry deployed, and
// wording it as a refusal would have the user looking for a failure that is not
// there.
//
// Names the link alone when the destination could not be read. Printing "unknown"
// would be a fact about selfie rather than about their file.
fn replaced_link_warning(target: &SecretEntry<'_>, link: &Link) -> Message {
    let what = Parts::new()
        .text("'")
        .path(target.path.path())
        .text("', which was a symlink");
    let what = match link.destination() {
        Some(dest) => what.text(" to '").path(dest).text("'"),
        None => what,
    };

    Parts::new()
        .text("Replaced ")
        .append(what)
        .text(
            ", with a regular file readable only by you. The credential was not written through \
             the link. Remove the link or point the entry somewhere else if you meant it to \
             survive.",
        )
        .into()
}

/// Deploying the secret-bearing entries of one package.
///
/// Resolved content stays in memory: compared against the target directly, written
/// owner-only, never recorded in deploy state, never put in an event.
// Exists so the phases below can be separate methods. Each wants most of this
// context, and as free functions they carried six or seven parameters apiece.
pub(super) struct SecretDeploy<'a, F, CR> {
    /// The package file's directory. Repository sources resolve against it and
    /// provider commands run in it.
    pub(super) base_dir: &'a Path,
    /// The name of the package the entries belong to, for a refusal to name.
    pub(super) package: &'a str,
    pub(super) filesystem: &'a F,
    pub(super) runner: &'a CR,
    pub(super) config: &'a SelfieConfig,
    pub(super) sender: &'a EventSender,
    pub(super) options: &'a DeployOptions,
    /// Waited on before a conflict is put to the resolver.
    pub(super) settle: &'a Settle,
    /// The caller's live cancellation token, so Ctrl+C reaches a provider command
    /// that is blocked on a biometric or password prompt. Never a fresh token:
    /// `command_timeout` would then be the only way out of an interactive prompt.
    pub(super) token: &'a CancellationToken,
}

impl<F, CR> SecretDeploy<'_, F, CR>
where
    F: FileSystem,
    CR: CommandRunner,
{
    /// Deploy one secret-bearing entry that `classify_entry` has already accepted,
    /// so everything refusable without running a command has been refused.
    ///
    /// Short-circuits a preview, resolves, then decides against what is already
    /// on disk.
    ///
    /// Calls `before_write` just before any write to the target, including
    /// tightening the mode of one already in sync, and before asking about a
    /// conflict. An entry left exactly as it is never calls it.
    pub(super) async fn deploy(
        &self,
        target: &SecretEntry<'_>,
        before_write: &mut BeforeWrite<'_>,
    ) -> SecretOutcome {
        match self.run(target, before_write).await {
            Ok(outcome) | Err(outcome) => outcome,
        }
    }

    /// End an entry whose content could not be produced in `outcome`, already reported,
    /// taking from its target the permissions the entry's mode does not give.
    pub(super) async fn leave_unresolved(
        &self,
        target: &SecretEntry<'_>,
        before_write: &mut BeforeWrite<'_>,
        outcome: SecretOutcome,
    ) -> SecretOutcome {
        let until = PendingUntil::ContentSettled;
        match self.restrict_mode(target, before_write, until).await {
            Err(stop @ SecretOutcome::StateNotWritable(_)) => stop,
            // A mode that could not be set is reported beside the failure of the content,
            // which is what the entry ended in.
            Ok(()) | Err(_) => outcome,
        }
    }

    async fn run(
        &self,
        target: &SecretEntry<'_>,
        before_write: &mut BeforeWrite<'_>,
    ) -> Phase<SecretOutcome> {
        self.short_circuit_dry_run(target).await?;

        let mut resolved = match self.resolve(target).await {
            Ok(resolved) => resolved,
            Err(outcome @ (SecretOutcome::Failed | SecretOutcome::CommandFailed(_))) => {
                return Err(self.leave_unresolved(target, before_write, outcome).await);
            }
            // A canceled run changes nothing more, and a refused entry changes nothing.
            Err(outcome) => return Err(outcome),
        };
        for warning in std::mem::take(&mut resolved.warnings) {
            self.sender.send_warning(warning).await;
        }

        // Both questions again, immediately before the read, because the answers
        // taken when the entry was classified are older than the resolve that ran in between. A
        // fifo, socket or device node that appeared, at the target or behind a new
        // link, refuses, since the read would meet it and the writer refuse it.
        //
        // A link is replaced whatever is behind it, with nothing compared and nothing
        // put to a resolver. Skipping `settle_in_sync` matters as much as skipping the
        // read: the mode of a link's destination says nothing about the file that
        // replaces the link, and the outcome must not depend on it (ADR-0005 decision 3).
        let current = self
            .find_replacing_link(target, &resolved, before_write)
            .await?;
        self.settle_in_sync(target, &resolved, current.as_deref(), before_write)
            .await?;
        // Ahead of the conflict's question as well as the write, so no answer is
        // asked for a write that cannot happen.
        before_write().map_err(SecretOutcome::StateNotWritable)?;
        let if_present = self
            .settle_conflict(target, &resolved, current, before_write)
            .await?;

        if if_present != IfPresent::Keep {
            return Ok(self
                .rewrite(target, &resolved, if_present, before_write)
                .await);
        }
        // Nothing was there, so the write replaces nothing: a file that appeared
        // since is kept rather than overwritten unseen.
        match self.create(target, &resolved).await {
            Some(outcome) => Ok(outcome),
            None => Ok(appeared::settle(&mut SecretAppeared {
                deploy: self,
                target,
                resolved: &resolved,
                before_write,
                during: appeared::During::Write,
            })
            .await),
        }
    }

    /// Look at the target and read it, immediately before a write: its bytes, or
    /// `None` for nothing there. A link found there is replaced with the resolved
    /// content, which ends the entry, as does a refusal; both are already reported.
    async fn find_replacing_link(
        &self,
        target: &SecretEntry<'_>,
        resolved: &ResolvedContent,
        before_write: &mut BeforeWrite<'_>,
    ) -> Phase<Option<Vec<u8>>> {
        let found = match self.look(target).await? {
            Some(link) => Found::Link(link),
            None => self.read_before_write(target).await?,
        };
        match found {
            Found::Link(link) => {
                before_write().map_err(SecretOutcome::StateNotWritable)?;
                Err(self.replace_link(target, resolved, &link).await)
            }
            Found::Current(current) => Ok(current),
        }
    }

    /// Replace the link at `target` with the resolved content, and say so once it
    /// is done.
    async fn replace_link(
        &self,
        target: &SecretEntry<'_>,
        resolved: &ResolvedContent,
        link: &Link,
    ) -> SecretOutcome {
        let outcome = self.write(target, resolved).await;
        if matches!(outcome, SecretOutcome::Deployed) {
            self.sender
                .send_warning(replaced_link_warning(target, link))
                .await;
        }
        outcome
    }

    /// Read the target immediately before the write, and settle what the read found:
    /// a link to replace, a target to compare, or a refusal. A target that could not
    /// be read is refused, as the repository-file path refuses one, so it never
    /// reaches a resolver.
    ///
    /// Never replaces a link the read found without a look confirming it is still
    /// one, so whatever took its place is compared, not written over.
    async fn read_before_write(&self, target: &SecretEntry<'_>) -> Phase<Found> {
        let source = target.entry.target();
        let state = match self.read_target(target) {
            // Planted after the last look. Looked at once more, which refuses a link
            // to a fifo in the looks' own words at any timing.
            TargetState::Link(_) => match self.look(target).await? {
                Some(link) => return Ok(Found::Link(link)),
                // No link any more: something else took its place since the read,
                // perhaps the user's own file. Read again and settle that instead;
                // replacing the link the read saw would overwrite it unasked.
                None => self.read_target(target),
            },
            state => state,
        };

        // The repository-file path's classifier and refusal, so the two paths cannot
        // answer differently about one file. Everything refused here appeared since
        // the check before the command, which refuses what was already there: while
        // the command ran, while a conflict prompt was open, or during a write.
        // A link here is one again where the look just found none, and a target that
        // changes under every look is refused rather than chased.
        match readable_or_refusal(source, &target.path, state) {
            Ok(current) => Ok(Found::Current(current.map(|current| current.bytes))),
            Err(refusal) => Err(self.refuse(source, refusal).await),
        }
    }

    /// Ask again where the target lands and both of the guard's questions of it,
    /// sending the refusal when there is one: the link to replace, or `None` for a
    /// target that is not a link.
    async fn look(&self, target: &SecretEntry<'_>) -> Phase<Option<Link>> {
        // `place` asks where the target lands as well. Asking here too refuses before
        // the target is read and before anyone is asked about a conflict.
        let source = target.entry.target();
        let link = self
            .outside_repository(target)
            .and_then(|()| secret_target_link(self.filesystem, source, &target.path));
        match link {
            Ok(link) => Ok(link),
            Err(refusal) => Err(self.refuse(source, refusal).await),
        }
    }

    /// The refusal of a target that a write would put where a push could publish it.
    fn outside_repository(&self, target: &SecretEntry<'_>) -> Result<(), Refusal> {
        let place = self
            .config
            .repository_directories()
            .locate(self.filesystem, &target.path);
        let source = target.entry.target();
        match repository_place_refusal(source, &target.path, &place, Unrun::UNWRITTEN) {
            Some(refusal) => Err(refusal),
            None => Ok(()),
        }
    }

    /// Report `refusal` of the entry whose target the package file spells
    /// `entry_target`, and return the outcome it is.
    async fn refuse(&self, entry_target: SpelledPath<'_>, refusal: Refusal) -> SecretOutcome {
        self.sender
            .send_dotfile_refused(self.package, entry_target, refusal)
            .await;
        SecretOutcome::Refused
    }

    /// Report `failure` of `target`'s entry.
    async fn fail(&self, target: &SecretEntry<'_>, failure: FailedOperation) {
        self.sender
            .send_dotfile_failed(self.package, target.entry.target(), failure)
            .await;
    }

    /// The outcome of a failed write to `target`: a refusal when the write met a
    /// condition the checks refuse, else `failure`.
    async fn write_failed(
        &self,
        target: &SecretEntry<'_>,
        error: &FileSystemError,
        failure: FailedOperation,
    ) -> SecretOutcome {
        let entry_target = target.entry.target();
        match classify_write(entry_target, &target.path, error) {
            Some(refusal) => self.refuse(entry_target, refusal).await,
            None => {
                self.fail(target, failure).await;
                SecretOutcome::Failed
            }
        }
    }

    /// End a dry run here, before anything is resolved.
    ///
    /// Resolving is what runs the user's commands, and a preview must not do
    /// that: it reaches a secret store and can raise a biometric or password
    /// prompt, which would make `--dry-run` an executing operation.
    ///
    /// The cost is that a dry run usually cannot say whether this entry would
    /// change — that needs the content, and the content needs the commands. It
    /// reports what it is declining to do instead.
    ///
    /// A symlinked target is the exception: it is replaced whatever the content
    /// turns out to be, so the outcome is known without resolving anything.
    async fn short_circuit_dry_run(&self, target: &SecretEntry<'_>) -> Phase {
        if !self.options.dry_run {
            return Ok(());
        }

        // Reported as the outcome class a real run would reach, which for a link is
        // a replacement. It still says commands will run: a preview must not imply
        // the credential is already known.
        //
        // A link is always replaced, so an entry behind one would deploy whatever its
        // commands print. Any other entry could turn out to be in sync.
        let link = match &target.link {
            Some(link) => match link.destination() {
                Some(dest) => LinkAtTarget::To(dest.to_path_buf()),
                None => LinkAtTarget::DestinationUnknown,
            },
            None => LinkAtTarget::NoLink,
        };
        let reason = SkipReason::SecretDryRun {
            commands: target.entry.command_count(),
            link,
        };
        self.sender
            .send_dotfile_skipped(&target.source, target.path.display(), reason)
            .await;
        // The mode is the one thing a preview can compare without the content. What the
        // commands print decides when permissions are added, and only then.
        let steps = target_mode::while_unsettled(self.mode_difference(target));
        let (source, path) = (&target.source, &target.path);
        target_mode::announce(self.sender, source, path, steps.removal, true).await;
        let until = PendingUntil::ContentSettled;
        target_mode::announce_pending(self.sender, source, path, steps.addition, until).await;
        Err(match target.link {
            Some(_) => SecretOutcome::WouldDeploy,
            None => SecretOutcome::Unverified,
        })
    }

    /// Run the entry's commands and produce its content.
    async fn resolve(&self, target: &SecretEntry<'_>) -> Phase<ResolvedContent> {
        let step = self
            .sender
            .send_waiting(
                Parts::new()
                    .text("Running the commands that produce ")
                    .path(target.entry.target()),
            )
            .await;
        let resolved = resolve_content(
            target.entry,
            self.base_dir,
            self.filesystem,
            self.runner,
            self.config.command_timeout(),
            self.token,
        )
        .await;
        // A template that escapes or cannot be read is refused before any binding
        // runs, so the step ran nothing.
        let refusal = resolved
            .as_ref()
            .err()
            .and_then(|e| e.as_refusal(target.entry.target()));
        // Asked once, so the step's ending and the entry's outcome cannot disagree
        // about a cancel that lands between them. A refusal is checked ahead of
        // it: the resolve refuses before any binding runs, so a cancel cannot
        // have caused one.
        let canceled = self.token.is_cancelled();
        let ending = match &resolved {
            Ok(_) => StepEnding::Succeeded,
            Err(_) if refusal.is_some() => StepEnding::NotRun,
            Err(_) if canceled => StepEnding::Canceled,
            Err(_) => StepEnding::Failed,
        };
        self.sender.send_step_ended(step, ending).await;
        match resolved {
            Ok(resolved) => Ok(resolved),
            // A template that escapes or cannot be read is a condition of the
            // entry's files, and is refused as classify refuses it. The resolve
            // reads the template before any binding runs, so no command ran.
            Err(_) if let Some(refusal) = refusal => {
                Err(self.refuse(target.entry.target(), refusal).await)
            }
            // A command killed by the cancel failed only because the user asked
            // to stop, so the entry is reported as neither refused nor failed.
            Err(_) if canceled => Err(SecretOutcome::Canceled),
            Err(e) => {
                // Safe to surface: `ResolveError`'s Display names commands, var
                // names, and — on failure only — bounded stderr or the runner's
                // error, which can name a directory, a shell and an I/O cause.
                // It never carries resolved content.
                let failure = FailedOperation::new(EntryOperation::Resolve, e.parts());
                self.fail(target, failure).await;
                Err(match e.failed_command(target.entry).and_then(program_of) {
                    Some(program) => SecretOutcome::CommandFailed(program),
                    None => SecretOutcome::Failed,
                })
            }
        }
    }

    /// What is at the target: absent, readable, a directory, a link, a fifo, socket or
    /// device node, or unreadable.
    ///
    /// Conflating any two of those loses a credential.
    fn read_target(&self, target: &SecretEntry<'_>) -> TargetState {
        read_target_state(self.filesystem, &target.path)
    }

    /// Settle a target whose content already matches — including its mode.
    ///
    /// Matching content is not the whole guarantee. The private writer is the
    /// only thing that establishes owner-only permissions, so returning here
    /// without it would leave a pre-existing world-readable target
    /// world-readable while reporting it as managed. That is exactly the
    /// adoption case this design's safety rests on, and the docs promise an
    /// owner-only mode with no "unless the content already matched" attached.
    /// An owner-only target is left alone even when its owner execute bit
    /// differs from the template's: only the content is compared.
    ///
    /// Tightening is conditional: rewriting a correct file on every deploy would
    /// churn its inode and mtime and make "already in sync" a lie. A failure to
    /// read the mode is treated as "nothing to do" rather than rewriting on a
    /// guess — the content read above already succeeded, so it is close to
    /// unreachable.
    async fn settle_in_sync(
        &self,
        target: &SecretEntry<'_>,
        resolved: &ResolvedContent,
        current: Option<&[u8]>,
        before_write: &mut BeforeWrite<'_>,
    ) -> Phase {
        let Some(bytes) = current else {
            return Ok(());
        };
        if bytes != resolved.bytes.as_slice() {
            return Ok(());
        }

        match self.filesystem.target_mode(&target.path) {
            // A link put there since the read: replaced like any link, never
            // reported in sync on the strength of a file it no longer is.
            Err(refusal @ FileSystemError::SymlinkedTarget { .. }) => {
                if let Ok(Some(link)) = classify_link(Some(refusal)) {
                    before_write().map_err(SecretOutcome::StateNotWritable)?;
                    return Err(self.replace_link(target, resolved, &link).await);
                }
            }
            // An entry that names a mode is given it in place. No new content lands, so
            // there is nothing for an atomic rewrite to protect.
            Ok(_) if target.entry.mode().is_some() => {
                let difference = self.mode_difference(target);
                match self
                    .set_mode(target, resolved, difference, before_write)
                    .await?
                {
                    ModeSet::Set => {}
                    ModeSet::Kept => {
                        return Err(self.settle_changed(target, resolved, before_write).await);
                    }
                }
                let reason = target_mode::skipped_for(SkipReason::InSync, difference);
                self.sender
                    .send_dotfile_skipped(&target.source, target.path.display(), reason)
                    .await;
                self.announce(target, difference).await;
                return Err(SecretOutcome::UpToDate);
            }
            Ok(mode) if !mode.is_private() => {}
            // The content read above succeeded, so a mode that cannot be read is
            // close to unreachable, and is not a reason to rewrite on a guess. None of
            // these errors says anything about what is at the target.
            Ok(_)
            | Err(
                FileSystemError::IoError(_)
                | FileSystemError::HomeDirNotFound
                | FileSystemError::NotAbsolute { .. }
                | FileSystemError::CannotCreateIn { .. }
                | FileSystemError::Git { .. },
            ) => {
                self.sender
                    .send_dotfile_skipped(&target.source, target.path.display(), SkipReason::InSync)
                    .await;
                return Err(SecretOutcome::UpToDate);
            }
            // What is at the target bars the write, as a guard would have found.
            Err(
                refusal @ (FileSystemError::IrregularTarget { .. }
                | FileSystemError::BelowNonDirectory { .. }
                | FileSystemError::DirectoryTarget { .. }),
            ) => {
                let refusal = refusal_for(target.entry.target(), &refusal);
                return Err(self.refuse(target.entry.target(), refusal).await);
            }
        }

        // Same content, written the one way that establishes the mode atomically,
        // and only over the bytes just read: whatever replaced them since is not
        // this file's to rewrite.
        before_write().map_err(SecretOutcome::StateNotWritable)?;
        match self.place(target, resolved, IfPresent::ReplaceIfHolding(bytes.into())) {
            Ok(Placed::Written) => {}
            Ok(Placed::Kept) => {
                return Err(self.settle_changed(target, resolved, before_write).await);
            }
            Err(NotWritten::Refused(refusal)) => {
                return Err(self.refuse(target.entry.target(), refusal).await);
            }
            Err(NotWritten::Failed(e)) => {
                let failure = FailedOperation::new(EntryOperation::PermissionFix, e.parts());
                return Err(self.write_failed(target, &e, failure).await);
            }
        }

        self.sender
            .send_dotfile_skipped(
                &target.source,
                target.path.display(),
                SkipReason::PermissionsTightened,
            )
            .await;
        Err(SecretOutcome::UpToDate)
    }

    /// Settle a target that exists and differs.
    ///
    /// `auto_accept` is deliberately NOT consulted, unlike the repository-file
    /// path. It is a caller-settable parameter — the MCP server exposes it to an
    /// assistant — and honoring it would let a non-interactive caller silently
    /// overwrite a hand-edited credentials file with provider output, with no
    /// human ever seeing the conflict. A credential is not recoverable
    /// afterwards, because nothing about it was recorded.
    ///
    /// The spec is explicit: provider conflicts are never auto-resolved in
    /// non-interactive contexts; they are reported and skipped. The only way
    /// past this point is an interactive resolver actively returning Accept.
    ///
    /// Returning `Ok` means the caller may write, and says how the write treats
    /// what is at the target: `Keep` when nothing was there to begin with, and
    /// after an accepted conflict whatever [`after_prompt`](Self::after_prompt)
    /// returns, having read the target again.
    async fn settle_conflict(
        &self,
        target: &SecretEntry<'_>,
        resolved: &ResolvedContent,
        current: Option<Vec<u8>>,
        before_write: &mut BeforeWrite<'_>,
    ) -> Phase<IfPresent> {
        let Some(current) = current else {
            return Ok(IfPresent::Keep);
        };
        let report = secret_conflict_report(&resolved.bytes, &current);

        let declined = match self.ask_resolver(target, resolved, &current, &report).await {
            Asked::Answered(ConflictResolution::Accept) => {
                return self
                    .after_prompt(target, resolved, &current, before_write)
                    .await;
            }
            Asked::Answered(ConflictResolution::Skip) => true,
            Asked::Unanswered => false,
            // A run canceled before the prompt ends here, as a canceled run ends
            // at any other entry.
            Asked::Canceled => return Err(SecretOutcome::Canceled),
        };

        // Only the summary reaches the event. The values went to the resolver
        // and nowhere else.
        self.sender
            .send_dotfile_conflict(&target.source, target.path.display(), report, declined)
            .await;
        Err(self.settle_conflicting_mode(target, before_write).await)
    }

    /// End an entry whose conflict is reported and left in place, taking from its target
    /// the permissions the entry's mode does not give.
    async fn settle_conflicting_mode(
        &self,
        target: &SecretEntry<'_>,
        before_write: &mut BeforeWrite<'_>,
    ) -> SecretOutcome {
        match self
            .restrict_mode(target, before_write, PendingUntil::ConflictResolved)
            .await
        {
            Ok(()) => SecretOutcome::Conflicted,
            Err(outcome) => outcome,
        }
    }

    /// How the mode of the file at `target` differs from the one its entry names.
    /// `None` too when it cannot be read, as for a link.
    fn mode_difference(&self, target: &SecretEntry<'_>) -> Option<ModeDifference> {
        target.entry.mode()?;
        self.filesystem
            .target_mode(&target.path)
            .ok()
            .and_then(|found| target_mode::difference(target.entry, found))
    }

    /// Give a target that holds the `resolved` content the mode `difference` wants, if
    /// any. A refusal or failure ends the entry, already reported.
    async fn set_mode(
        &self,
        target: &SecretEntry<'_>,
        resolved: &ResolvedContent,
        difference: Option<ModeDifference>,
        before_write: &mut BeforeWrite<'_>,
    ) -> Phase<ModeSet> {
        let Some(difference) = difference else {
            return Ok(ModeSet::Set);
        };
        before_write().map_err(SecretOutcome::StateNotWritable)?;
        let (named, content) = (target.entry.target(), &resolved.bytes);
        match target_mode::set(self.filesystem, named, &target.path, content, difference) {
            Ok(set) => Ok(set),
            Err(not_set) => Err(self.mode_not_set(target, not_set).await),
        }
    }

    /// Take from a target, whatever it holds, the permissions its entry does not give,
    /// and report them and the ones that wait for `until`. A refusal or failure is
    /// returned already reported.
    async fn restrict_mode(
        &self,
        target: &SecretEntry<'_>,
        before_write: &mut BeforeWrite<'_>,
        until: PendingUntil,
    ) -> Phase {
        let difference = self.mode_difference(target);
        let mut steps = target_mode::while_unsettled(difference);
        if let (Some(_), Some(difference)) = (steps.removal, difference) {
            before_write().map_err(SecretOutcome::StateNotWritable)?;
            let (named, wanted) = (target.entry.target(), difference.wanted);
            steps = match target_mode::restrict(self.filesystem, named, &target.path, wanted) {
                Ok(steps) => steps,
                Err(not_set) => return Err(self.mode_not_set(target, not_set).await),
            };
        }
        self.announce(target, steps.removal).await;
        let (source, path) = (&target.source, &target.path);
        target_mode::announce_pending(self.sender, source, path, steps.addition, until).await;
        Ok(())
    }

    /// Report why `target` did not get its mode, and return the outcome it is.
    async fn mode_not_set(&self, target: &SecretEntry<'_>, not_set: NotSet) -> SecretOutcome {
        match not_set {
            NotSet::Refused(refusal) => self.refuse(target.entry.target(), refusal).await,
            NotSet::Failed(failure) => {
                self.fail(target, failure).await;
                SecretOutcome::Failed
            }
        }
    }

    async fn announce(&self, target: &SecretEntry<'_>, difference: Option<ModeDifference>) {
        target_mode::announce(self.sender, &target.source, &target.path, difference, false).await;
    }

    /// Read the target again once a resolver has accepted a conflict about
    /// `shown`, and say how the write treats what is there: replaced only while it
    /// still holds `shown`, and kept when nothing is there, so the write creates and
    /// keeps whatever appears. Anything else ends the entry here, already reported:
    /// a link is replaced, a target the looks or the read refuse is refused, the
    /// resolved content is settled as in sync, and other bytes are left in place as
    /// an unasked conflict.
    // A secret target keeps no copy, so different bytes written while the prompt
    // was open would be lost to a credential nobody was asked about.
    async fn after_prompt(
        &self,
        target: &SecretEntry<'_>,
        resolved: &ResolvedContent,
        shown: &[u8],
        before_write: &mut BeforeWrite<'_>,
    ) -> Phase<IfPresent> {
        let now = match self
            .find_replacing_link(target, resolved, before_write)
            .await?
        {
            None => return Ok(IfPresent::Keep),
            Some(now) if now == shown => return Ok(IfPresent::ReplaceIfHolding(now.into())),
            Some(now) => now,
        };
        // The same settlement as a target found in sync before the prompt, so a laxer
        // mode is tightened and a link put there since is replaced.
        self.settle_in_sync(target, resolved, Some(&now), before_write)
            .await?;
        let mut entry = SecretAppeared {
            deploy: self,
            target,
            resolved,
            before_write,
            during: appeared::During::Prompt,
        };
        Err(appeared::settle_present(&mut entry, &now).await)
    }

    /// Put the conflict to the injected resolver, if there is one, and say what
    /// came of it: [`Asked::Unanswered`] when there is no resolver.
    ///
    /// The resolver is blocking and needs `'static`, so the values are moved in
    /// as owned buffers and the borrowed `ConflictDetail` is built inside the
    /// closure. That does not prevent a resolver copying the values — only
    /// retaining the borrow — but it keeps them off the `'static` boundary, so
    /// any copy is one an adapter took on purpose.
    ///
    /// `incoming` is a clone because `resolved.bytes` is still needed to write
    /// with if the answer is Accept. That is a second copy of the secret in
    /// memory, consistent with the documented absence of any scrubbing
    /// guarantee.
    async fn ask_resolver(
        &self,
        target: &SecretEntry<'_>,
        resolved: &ResolvedContent,
        current: &[u8],
        report: &ConflictReport,
    ) -> Asked {
        let Some(resolver) = &self.options.conflict_resolver else {
            return Asked::Unanswered;
        };
        // Rendered only once a resolver will read it.
        let summary = report.to_string();

        let path = target.path.display().to_string();
        let source = target.source.clone();
        let incoming = resolved.bytes.clone();
        let current = current.to_vec();
        let mode = self.mode_difference(target);

        put_to_resolver(resolver, self.settle, self.token, move |r| {
            r.resolve(
                &path,
                ConflictDetail::Secret {
                    source: &source,
                    summary: &summary,
                    incoming: &incoming,
                    current: &current,
                    mode,
                },
            )
        })
        .await
    }

    /// Write the resolved content and report it.
    ///
    /// Owner-only and atomic: no window in which the credential is
    /// world-readable, and no interrupted write leaving a truncated one behind.
    async fn write(&self, target: &SecretEntry<'_>, resolved: &ResolvedContent) -> SecretOutcome {
        let written = self.place(target, resolved, IfPresent::Replace);
        self.report_write(target, written).await
    }

    /// Write the resolved content over the bytes `if_present` holds, and report it.
    /// A target that no longer holds them is left in place and settled as one that
    /// changed during the write.
    async fn rewrite(
        &self,
        target: &SecretEntry<'_>,
        resolved: &ResolvedContent,
        if_present: IfPresent,
        before_write: &mut BeforeWrite<'_>,
    ) -> SecretOutcome {
        let difference = self.mode_difference(target);
        match self.place(target, resolved, if_present) {
            Ok(Placed::Kept) => self.settle_changed(target, resolved, before_write).await,
            written => {
                let outcome = self.report_write(target, written).await;
                if matches!(outcome, SecretOutcome::Deployed) {
                    self.announce(target, difference).await;
                }
                outcome
            }
        }
    }

    /// Settle a target whose rewrite found it changed and left it in place: read
    /// again, in sync when it holds the content, a conflict when it differs.
    async fn settle_changed(
        &self,
        target: &SecretEntry<'_>,
        resolved: &ResolvedContent,
        before_write: &mut BeforeWrite<'_>,
    ) -> SecretOutcome {
        appeared::settle(&mut SecretAppeared {
            deploy: self,
            target,
            resolved,
            before_write,
            during: appeared::During::Rewrite,
        })
        .await
    }

    /// Write the resolved content to a target last read as absent, and report it:
    /// `None`, with nothing reported, when something is there by the time the write
    /// lands, which is left in place.
    async fn create(
        &self,
        target: &SecretEntry<'_>,
        resolved: &ResolvedContent,
    ) -> Option<SecretOutcome> {
        match self.place(target, resolved, IfPresent::Keep) {
            Ok(Placed::Kept) => None,
            written => Some(self.report_write(target, written).await),
        }
    }

    /// Write the resolved content to `target` through the private writer, with the
    /// entry's mode, or without one the mode it resolved with.
    fn place(
        &self,
        target: &SecretEntry<'_>,
        resolved: &ResolvedContent,
        if_present: IfPresent,
    ) -> Result<Placed, NotWritten> {
        // Every write of a secret target goes through here, so none can forget the
        // mode or this check. A command, or a program running beside it, can
        // link a directory above the target into the repository at any time, so an
        // answer from before the read or the prompt does not hold for the write.
        //
        // The writer resolves the path again, and follows a link above the target. A
        // link made between this check and the rename is therefore still followed.
        self.outside_repository(target)
            .map_err(NotWritten::Refused)?;
        self.filesystem
            .write_file_private_with_mode(
                &target.path,
                &resolved.bytes,
                if_present,
                match target.entry.mode() {
                    Some(mode) => PrivateMode::Exactly(mode),
                    None => PrivateMode::Usual(resolved.execute),
                },
            )
            .map_err(NotWritten::Failed)
    }

    /// Report a write of the resolved content to `target`.
    async fn report_write(
        &self,
        target: &SecretEntry<'_>,
        written: Result<Placed, NotWritten>,
    ) -> SecretOutcome {
        match written {
            Ok(Placed::Written) => {}
            // Nothing was written, so nothing is reported as deployed. Only `create`
            // and `rewrite` keep what they find, and they settle it before reporting.
            Ok(Placed::Kept) => return SecretOutcome::UpToDate,
            Err(NotWritten::Refused(refusal)) => {
                return self.refuse(target.entry.target(), refusal).await;
            }
            Err(NotWritten::Failed(e)) => {
                return self.write_failed(target, &e, write_failure(&e)).await;
            }
        }

        self.sender
            // Never a copy. ADR-0003 keeps nothing derived from a credential on
            // disk, and the former content of a secret target is the credential
            // itself -- worse to persist than the checksum that ADR already
            // refuses. Owner-only permissions do not change that.
            .send_dotfile_deployed(&target.source, target.path.display(), None)
            .await;

        // No deploy state is recorded: a stored checksum of a credential is a
        // confirmation oracle. See ADR-0003.
        SecretOutcome::Deployed
    }
}

/// A secret-bearing entry whose target holds bytes nobody has seen: left in place
/// by its write, or changed while its conflict prompt was open.
struct SecretAppeared<'a, 'b, 'g, F, CR> {
    deploy: &'a SecretDeploy<'b, F, CR>,
    target: &'a SecretEntry<'a>,
    resolved: &'a ResolvedContent,
    before_write: &'a mut BeforeWrite<'g>,
    // The window in which the target changed, which a warning names.
    during: appeared::During,
}

impl<F, CR> appeared::Appeared for SecretAppeared<'_, '_, '_, F, CR>
where
    F: FileSystem,
    CR: CommandRunner,
{
    type Outcome = SecretOutcome;

    fn content(&self) -> &[u8] {
        &self.resolved.bytes
    }

    fn target(&self) -> &TargetPath {
        &self.target.path
    }

    fn sender(&self) -> &EventSender {
        self.deploy.sender
    }

    fn during(&self) -> appeared::During {
        self.during
    }

    // A link is replaced whenever it is found, as for any secret target, so one
    // that appeared settles here.
    async fn reread(&mut self) -> Result<Option<Vec<u8>>, SecretOutcome> {
        self.deploy
            .find_replacing_link(self.target, self.resolved, self.before_write)
            .await
    }

    async fn failed(&mut self, failure: FailedOperation) -> SecretOutcome {
        self.deploy.fail(self.target, failure).await;
        SecretOutcome::Failed
    }

    // Matching content at a laxer mode is left for the next run, whose in-sync path
    // tightens it: tightening means a replacing write, which could destroy whatever
    // the writer of this file puts there next.
    async fn in_sync(&mut self) -> SecretOutcome {
        // A named mode is set in place, which writes over nothing.
        let (deploy, target) = (self.deploy, self.target);
        let difference = deploy.mode_difference(target);
        let warning = appeared::warning(&target.path, self.during);
        match deploy
            .set_mode(target, self.resolved, difference, self.before_write)
            .await
        {
            Ok(ModeSet::Set) => {}
            // Changed once more, so what is there is not what this entry holds. The next
            // run compares it.
            Ok(ModeSet::Kept) => {
                if let Err(outcome) = deploy
                    .restrict_mode(target, self.before_write, PendingUntil::ConflictResolved)
                    .await
                {
                    return outcome;
                }
                deploy.sender.send_warning(warning).await;
                return SecretOutcome::Conflicted;
            }
            Err(outcome) => return outcome,
        }
        if matches!(
            deploy.filesystem.target_mode(&target.path),
            Ok(mode) if mode.is_private()
        ) {
            let reason = target_mode::skipped_for(SkipReason::InSync, difference);
            deploy
                .sender
                .send_dotfile_skipped(&target.source, target.path.display(), reason)
                .await;
            deploy.announce(target, difference).await;
        } else {
            deploy.sender.send_warning(warning).await;
        }
        SecretOutcome::UpToDate
    }

    // Only the path and the summary reach the events, as for any conflict.
    async fn conflict(&mut self, current: &[u8]) -> SecretOutcome {
        let report = secret_conflict_report(&self.resolved.bytes, current);
        self.deploy
            .sender
            .send_dotfile_conflict(
                &self.target.source,
                self.target.path.display(),
                report,
                false,
            )
            .await;
        self.deploy
            .settle_conflicting_mode(self.target, self.before_write)
            .await
    }
}

#[cfg(test)]
mod tests {
    // Leading assignments are the environment, not the program, however many.
    #[test]
    fn a_program_is_the_first_word_after_any_assignments() {
        let program = |command| super::program_of(command);
        assert_eq!(program("op read a").as_deref(), Some("op"));
        assert_eq!(program("OP_ACCOUNT=me op read a").as_deref(), Some("op"));
        assert_eq!(program("A=1 _B=2 gh auth token").as_deref(), Some("gh"));
        // Not an assignment: nothing before the `=`, or a name that is not one.
        assert_eq!(program("=x op").as_deref(), Some("=x"));
        assert_eq!(program("1A=x op").as_deref(), Some("1A=x"));
    }

    // A quoted assignment value is one word however many spaces it holds, in
    // single or double quotes, so the program is still the word after it.
    #[test]
    fn a_quoted_assignment_value_with_spaces_is_one_word() {
        let program = |command| super::program_of(command);
        assert_eq!(
            program("VAULT_ADDR='https://x/path with spaces' op read x").as_deref(),
            Some("op")
        );
        assert_eq!(
            program("VAULT_ADDR=\"https://x/path with spaces\" op read x").as_deref(),
            Some("op")
        );
        // A command the shell would reject names no program.
        assert_eq!(program("VAULT_ADDR='unclosed op read x"), None);
    }

    use super::*;

    // selfie-ir68.21. Both sides render a line count, on the only line a user gets
    // before choosing whether to overwrite a credential that nothing recorded and
    // nothing can recover. Each side is asserted at one line AND at two, by
    // swapping the arguments, so a fix to one site cannot pass by being checked at
    // the other.

    // The fixtures are unterminated, so `wc -l` alone would count each one short.
    #[test]
    fn a_one_line_side_reads_line_and_a_two_line_side_reads_lines() {
        let one: &[u8] = b"token";
        let two: &[u8] = b"token\nsecond";

        let summary = secret_conflict_report(one, two).to_string();
        // The trailing newline is part of the assertion: "1 line" is a prefix of
        // "1 lines", so a match without it would hold for the bug.
        assert!(
            summary.contains("resolved output : 1 line\n"),
            "the resolved side is not singular: {summary}"
        );
        assert!(
            summary.contains("current target  : 2 lines\n"),
            "the current side is not plural: {summary}"
        );

        let swapped = secret_conflict_report(two, one).to_string();
        assert!(
            swapped.contains("resolved output : 2 lines\n"),
            "the resolved side is not plural: {swapped}"
        );
        assert!(
            swapped.contains("current target  : 1 line\n"),
            "the current side is not singular: {swapped}"
        );
    }

    // selfie-ir68.24. A trailing newline ends a line and does not start one, so an
    // ordinary one-line file is "1 line", and an empty one is "0 lines". Asserted
    // on both sides by swapping the arguments.
    #[test]
    fn a_trailing_newline_does_not_start_a_line() {
        for (content, expected) in [
            (&b"token\n"[..], "1 line\n"),
            (&b"token\nsecond\n"[..], "2 lines\n"),
            (&b""[..], "0 lines\n"),
        ] {
            let other: &[u8] = b"x";
            let resolved = secret_conflict_report(content, other).to_string();
            assert!(
                resolved.contains(&format!("resolved output : {expected}")),
                "{content:?}: {resolved}"
            );
            let current = secret_conflict_report(other, content).to_string();
            assert!(
                current.contains(&format!("current target  : {expected}")),
                "{content:?}: {current}"
            );
        }
    }

    // A link selfie could not read still names the link, with no destination clause.
    //
    // Driven here rather than through a real link: `read_link` succeeds on a dangling
    // link, so a file-system fixture always reaches the `Some` arm and this one is
    // unreachable from an integration test.
    #[test]
    fn a_replacement_warning_omits_a_destination_it_could_not_read() {
        let entry = DotfileEntry::new("creds.tpl", "~/.config/app/creds");
        let target = SecretEntry {
            entry: &entry,
            source: crate::package::event::DotfileSource::Command("op read x".to_string()),
            path: crate::fs::target::repository_path(std::path::Path::new(
                "/home/u/.config/app/creds",
            )),
            // Deliberately no link, and not what either call below reads. The warning
            // takes its link as the second argument, because the deploy path hands it
            // the answer from the ask before the read rather than this one, which is
            // older than the resolve. A warning reading the field instead would name no
            // destination here, and the first assertion below would fail.
            link: None,
        };
        let link_to = |points_to: Option<&str>| {
            classify_link(Some(crate::fs::FileSystemError::SymlinkedTarget {
                path: std::path::PathBuf::from("/home/u/.config/app/creds"),
                points_to: points_to.map(std::path::PathBuf::from),
            }))
            .expect("a symlink refusal")
            .expect("is a link")
        };

        // One target, two links: the calls differ only in the argument, so the
        // difference between the messages isolates the destination clause.
        let with_destination =
            replaced_link_warning(&target, &link_to(Some("/home/u/.ssh/id_ed25519"))).to_string();
        let without = replaced_link_warning(&target, &link_to(None)).to_string();

        assert!(
            with_destination.contains("symlink to '/home/u/.ssh/id_ed25519'"),
            "got: {with_destination}"
        );
        // The pair is the assertion: the same call without a destination keeps the
        // link and drops only the clause naming where it pointed.
        assert!(without.contains("which was a symlink,"), "got: {without}");
        assert!(
            !without.contains("symlink to"),
            "no destination clause when the link could not be read: {without}"
        );
        assert!(
            without.contains("/home/u/.config/app/creds"),
            "the link itself is still named: {without}"
        );
    }

    // The replaced-link warning, with and without the link's destination, whole.
    #[test]
    fn a_replacement_warning_is_worded_whole() {
        let entry = DotfileEntry::new("creds.tpl", "~/my creds");
        let target = SecretEntry {
            entry: &entry,
            source: crate::package::event::DotfileSource::Command("op read x".to_string()),
            path: crate::fs::target::repository_path(std::path::Path::new("/home/u/my creds")),
            link: None,
        };
        let link_to = |points_to: Option<&str>| {
            classify_link(Some(crate::fs::FileSystemError::SymlinkedTarget {
                path: std::path::PathBuf::from("/home/u/my creds"),
                points_to: points_to.map(std::path::PathBuf::from),
            }))
            .expect("a symlink refusal")
            .expect("is a link")
        };

        assert_eq!(
            replaced_link_warning(&target, &link_to(Some("/home/u/my vault"))).to_string(),
            "Replaced '/home/u/my creds', which was a symlink to '/home/u/my vault', with a \
             regular file readable only by you. The credential was not written through the \
             link. Remove the link or point the entry somewhere else if you meant it to survive."
        );
        assert_eq!(
            replaced_link_warning(&target, &link_to(None)).to_string(),
            "Replaced '/home/u/my creds', which was a symlink, with a regular file readable only \
             by you. The credential was not written through the link. Remove the link or point \
             the entry somewhere else if you meant it to survive."
        );
    }

    // The replaced link and its destination are path parts.
    #[test]
    fn a_replacement_warning_names_its_paths_as_parts() {
        let entry = DotfileEntry::new("creds.tpl", "~/c\u{200B}reds");
        let target = SecretEntry {
            entry: &entry,
            source: crate::package::event::DotfileSource::Command("op read x".to_string()),
            path: crate::fs::target::repository_path(std::path::Path::new("/h/c\u{200B}reds")),
            link: None,
        };
        let link = classify_link(Some(crate::fs::FileSystemError::SymlinkedTarget {
            path: std::path::PathBuf::from("/h/c\u{200B}reds"),
            points_to: Some(std::path::PathBuf::from("/h/v\u{200B}ault")),
        }))
        .expect("a symlink refusal")
        .expect("is a link");

        assert_eq!(
            crate::parts::values_of(&replaced_link_warning(&target, &link)),
            ["/h/c\u{200B}reds", "/h/v\u{200B}ault"]
        );
    }
}
