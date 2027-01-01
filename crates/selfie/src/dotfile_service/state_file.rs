//! The deploy state file: where it lives, loading it, and writing it back.
//!
//! [`LoadedState`] is what separates the two halves. Only [`load_deploy_state`]
//! builds one, so a state file selfie could not read is never written over: a
//! caller that did not get a usable load has no value to hand the writer.
//!
//! [`save_deploy_state`] accepts only a [`WritableState`], which only a
//! [`Recorder`] hands out, after it has written the state back once. Holding one
//! means the state file could be written.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    dotfile_service::state::DeployState,
    fs::{
        AbsentReason, DirectoryState,
        filesystem::{FileSystem, FileSystemError, IfPresent, Placed},
        target::{StatePathError, TargetPath, state_file_path},
    },
    parts::{Composed, Parts, SuggestedCommand},
    yaml::ParseFailure,
};

const DEPLOY_STATE_FILENAME: &str = "deploy-state.yml";

/// Where copies of overwritten targets live, relative to the state directory.
const BACKUPS_DIRNAME: &str = "backups";

/// A deploy state read from disk, or found absent, which may be written back.
///
/// An absent file and a loaded one are the same case here: both may be saved,
/// and a first run has nothing on disk to protect.
pub(crate) struct LoadedState {
    path: TargetPath,
    state: DeployState,
    // What the file held when selfie last read or wrote it, and the state it
    // parsed to. A save replaces only that file, and carries the changes made
    // since `baseline` onto whatever another run wrote in its place.
    on_disk: OnDisk,
    baseline: DeployState,
    directory_warning: Option<DeployStateWarning>,
    // Why the state directory would refuse the first write, judged once at load
    // by its permissions.
    creation_refusal: Option<StateLoadFailure>,
    // Whether the user named the state directory, rather than taking the default.
    configured: bool,
}

impl LoadedState {
    pub(super) fn state(&self) -> &DeployState {
        &self.state
    }

    /// What to tell the user about the directory this state came from, or `None`.
    ///
    /// Present when a configured `state_directory` is not there. Every caller sends
    /// it, because the load succeeds either way and an empty state that arrives
    /// silently is indistinguishable from a machine where nothing is deployed.
    pub(crate) fn directory_warning(&self) -> Option<&DeployStateWarning> {
        self.directory_warning.as_ref()
    }

    /// What a command that writes nothing tells the user about this state, or
    /// `None`: the directory's warning, or why a deploy could not write the state.
    pub(super) fn reader_warning(&self) -> Option<DeployStateWarning> {
        // A missing directory's warning already says why it cannot be created.
        self.directory_warning.clone().or_else(|| {
            self.creation_refusal
                .clone()
                .map(DeployStateWarning::DeployWouldStop)
        })
    }

    /// Where a deploy keeps a copy of a target it is about to overwrite.
    pub(super) fn backups_root(&self) -> PathBuf {
        // Derived from the loaded path, not resolved again: `state_file_path`
        // joins a separator-free filename, so replacing it names the directory
        // that same resolution produced.
        self.path.path().with_file_name(BACKUPS_DIRNAME)
    }

    pub(super) fn state_mut(&mut self) -> &mut DeployState {
        &mut self.state
    }

    /// Why the state directory's permissions would keep this state from being
    /// written, or `None` when they allow it.
    ///
    /// A permission check, made when the state was loaded: a write can still
    /// fail, as on a full disk or over an immutable state file.
    pub(crate) fn creation_refusal(&self) -> Option<&StateLoadFailure> {
        self.creation_refusal.as_ref()
    }

    fn configured(&self) -> bool {
        self.configured
    }

    /// The state alone, for a caller that only reads it.
    pub(super) fn into_state(self) -> DeployState {
        self.state
    }
}

// What was at the state file's path when selfie last read or wrote it.
#[derive(Clone)]
enum OnDisk {
    Absent,
    Holding(Arc<[u8]>),
}

/// The deploy state of a command that records what it writes.
///
/// Writes the state back once, the first time [`writable`](Self::writable) is
/// asked for it, and never before. A command asks just before its first write of
/// any kind, so a state it cannot write stops it with nothing written, and a
/// command that writes nothing never touches the state.
pub(crate) struct Recorder {
    loaded: LoadedState,
    written: bool,
}

impl Recorder {
    pub(crate) fn new(loaded: LoadedState) -> Self {
        Self {
            loaded,
            written: false,
        }
    }

    pub(crate) fn loaded(&self) -> &LoadedState {
        &self.loaded
    }

    /// The state, to change in memory; the next save writes it.
    pub(crate) fn state_mut(&mut self) -> &mut DeployState {
        self.loaded.state_mut()
    }

    /// The state as one that may be saved, writing it back first if this
    /// command has not yet.
    ///
    /// # Errors
    ///
    /// Why the state could not be written. Nothing else has been written.
    pub(crate) fn writable<F: FileSystem>(
        &mut self,
        filesystem: &F,
    ) -> Result<WritableState<'_>, StateLoadFailure> {
        if !self.written {
            write_state(filesystem, &mut self.loaded).map_err(|source| {
                // The permissions name the directory to fix and the typo to check
                // for; the write's own error is the fallback when they allow it.
                match creation_failure(filesystem, &self.loaded) {
                    Some(refusal) => refusal,
                    None => StateLoadFailure::StateNotWritable(source),
                }
            })?;
            self.written = true;
        }
        Ok(WritableState(&mut self.loaded))
    }

    /// Write the state as it now stands.
    ///
    /// # Errors
    ///
    /// [`StateSaveError`] if the state cannot be serialized or written.
    pub(crate) fn save<F: FileSystem>(&mut self, filesystem: &F) -> Result<(), StateSaveError> {
        write_state(filesystem, &mut self.loaded)?;
        self.written = true;
        Ok(())
    }
}

/// A deploy state this command has written once: the only kind
/// [`save_deploy_state`] writes.
// The field is private and only `Recorder::writable` builds one, after the
// write-back succeeded.
pub(crate) struct WritableState<'a>(&'a mut LoadedState);

impl std::ops::Deref for WritableState<'_> {
    type Target = LoadedState;

    fn deref(&self) -> &LoadedState {
        self.0
    }
}

impl WritableState<'_> {
    pub(super) fn state_mut(&mut self) -> &mut DeployState {
        self.0.state_mut()
    }
}

// Why the permissions of `loaded`'s directory would refuse the first write.
fn creation_failure<F: FileSystem>(
    filesystem: &F,
    loaded: &LoadedState,
) -> Option<StateLoadFailure> {
    let directory = state_directory_of(&loaded.path);
    creation_failure_at(filesystem, directory, loaded.configured())
}

// Where the deploy state lives, and what is known about its directory before
// the file is read.
struct Located {
    path: TargetPath,
    directory_warning: Option<DeployStateWarning>,
    creation_refusal: Option<StateLoadFailure>,
    configured: bool,
}

impl Located {
    fn holding(self, on_disk: OnDisk, state: DeployState) -> LoadedState {
        LoadedState {
            path: self.path,
            baseline: state.clone(),
            state,
            on_disk,
            directory_warning: self.directory_warning,
            creation_refusal: self.creation_refusal,
            configured: self.configured,
        }
    }
}

// The writer replaces the file by renaming a sibling into place, so the
// directory decides it, never the file's own mode.
fn creation_failure_at<F: FileSystem>(
    filesystem: &F,
    directory: &Path,
    configured: bool,
) -> Option<StateLoadFailure> {
    let refusal = filesystem.file_creation_refusal(directory)?;
    let blocked = refusal_blames(&refusal).unwrap_or(directory).to_path_buf();
    Some(StateLoadFailure::StateDirectoryNotWritable {
        directory: directory.to_path_buf(),
        blocked,
        cause: Box::new(refusal),
        configured,
    })
}

// The directory a creation refusal blames, when it names one.
fn refusal_blames(refusal: &FileSystemError) -> Option<&Path> {
    match refusal {
        FileSystemError::CannotCreateIn { path, .. } => Some(path),
        _ => None,
    }
}

// The directory above `directory` that selfie cannot search, when a stat of
// `directory` was refused for permission. The creation check already climbs to
// it, so its answer is reused.
fn unsearchable_ancestor<F: FileSystem>(
    filesystem: &F,
    directory: &Path,
    cause: &std::io::Error,
) -> Option<PathBuf> {
    if cause.kind() != std::io::ErrorKind::PermissionDenied {
        return None;
    }
    let refusal = filesystem.file_creation_refusal(directory)?;
    let blocked = refusal_blames(&refusal)?;
    // Only a directory strictly above `directory` explains the refused stat. The
    // answer comes from a second look, which can see a different tree.
    if blocked == directory || !directory.starts_with(blocked) {
        return None;
    }
    // When it finds no directory, the creation check names the topmost path it
    // could not check, which is not one to search. Its refusal also covers a
    // directory that may be searched but not written, which is not the cause.
    let unsearchable = matches!(
        filesystem.directory_state(blocked),
        DirectoryState::Directory
    ) && !filesystem.can_search(blocked);
    unsearchable.then(|| blocked.to_path_buf())
}

fn state_directory_of(path: &TargetPath) -> &Path {
    path.path().parent().unwrap_or_else(|| path.path())
}

/// What loading the deploy state produced.
pub(crate) enum StateLoad {
    /// A state that may be read and written back.
    Usable(Box<LoadedState>),
    /// A file selfie could not use, or no location to look for one.
    Unusable(StateLoadFailure),
}

/// Why the deploy state could not be used. Each message names its remedy.
#[derive(Debug, Clone)]
pub enum StateLoadFailure {
    /// The file has no location.
    Locate(StatePathError),
    /// Something that is not a directory occupies the state directory's path.
    StateDirectoryOccupied { path: PathBuf, reason: AbsentReason },
    /// The state directory could not be read or could not be classified, so
    /// selfie cannot tell whether a state it must not overwrite is in there.
    StateDirectoryUnreadable {
        path: PathBuf,
        /// The directory above `path` that may not be searched, when that is
        /// what kept `path` from being checked.
        blocked: Option<PathBuf>,
        cause: Arc<std::io::Error>,
    },
    /// The state directory does not accept a new file, or is not there and
    /// cannot be created, so the deploy state cannot be written.
    StateDirectoryNotWritable {
        directory: PathBuf,
        /// The directory that refused: `directory` itself, or the nearest of its
        /// ancestors that exists.
        blocked: PathBuf,
        /// Why `blocked` refused, as the filesystem refused it.
        // Boxed: the error is large, and a loaded state carries this failure.
        cause: Box<FileSystemError>,
        /// Whether the user named `directory`, which makes a typo worth a word.
        configured: bool,
    },
    /// The state file could not be written, though the permissions allow it.
    StateNotWritable(StateSaveError),
    /// Something that is not a regular file sits at the path.
    Irregular {
        path: PathBuf,
        kind: crate::fs::IrregularKind,
    },
    /// The file exists and could not be read.
    Read {
        path: PathBuf,
        cause: FileSystemError,
    },
    /// The file exists and holds nothing.
    Empty { path: PathBuf },
    /// The file exists and is not a deploy state selfie can read.
    Parse { path: PathBuf, cause: ParseFailure },
}

crate::parts::display_from_parts!(error StateLoadFailure);

impl Composed for StateLoadFailure {
    fn parts(&self) -> Parts<'_> {
        let parts = Parts::new();
        match self {
            Self::Locate(error) => parts
                .text("Cannot locate the deploy state file: ")
                .append(error.parts()),
            Self::StateDirectoryOccupied { path, reason } => parts
                .text("Cannot use the deploy state: '")
                .path(path)
                .text("' ")
                .append(reason.parts())
                .text(". Remove it, or point state_directory elsewhere"),
            Self::StateDirectoryUnreadable {
                path,
                blocked,
                cause,
            } => {
                let parts = parts.text("Cannot use the deploy state: '").path(path);
                match blocked {
                    Some(blocked) => parts
                        .text("' could not be checked, because selfie cannot search '")
                        .path(blocked)
                        .text("' (")
                        .cause(&**cause)
                        .text("). Make '")
                        .path(blocked)
                        .text("' searchable, or point state_directory elsewhere"),
                    None => parts
                        .text("' could not be checked: ")
                        .cause(&**cause)
                        .text(". Point state_directory at a directory selfie can read"),
                }
            }
            Self::StateDirectoryNotWritable {
                directory,
                blocked,
                cause,
                configured,
            } => not_writable_parts(directory, blocked, cause, *configured),
            Self::StateNotWritable(error) => {
                let parts = parts
                    .text("The deploy state cannot be written: ")
                    .append(error.parts());
                // A file another run keeps changing, or changed into one selfie
                // cannot read, has its own remedy, which its parts already name.
                match error {
                    StateSaveError::Serialize(_) | StateSaveError::Write { .. } => parts.text(
                        ". Free the space or lift the lock that stops it, or point \
                         state_directory elsewhere",
                    ),
                    StateSaveError::Changed(_) | StateSaveError::Contended { .. } => parts,
                }
            }
            Self::Irregular { path, kind } => parts
                .text("Cannot read the deploy state: '")
                .path(path)
                .text("' is a ")
                .text(kind.label())
                .text(". Remove it, or point state_directory elsewhere"),
            Self::Read { path, cause } => parts
                .text("Cannot read deploy state '")
                .path(path)
                .text("': ")
                .append(cause.parts())
                .text(". Fix the file's permissions, or move it aside"),
            Self::Empty { path } => parts
                .text("Deploy state '")
                .path(path)
                .text("' is empty. Delete it to start over, or restore it from a backup"),
            Self::Parse { path, cause } => parts
                .text("Cannot parse deploy state '")
                .path(path)
                .text("': ")
                .cause(cause)
                .text(". Repair the file, or move it aside to start over"),
        }
    }
}

fn not_writable_parts<'a>(
    directory: &'a Path,
    blocked: &'a Path,
    refusal: &'a FileSystemError,
    configured: bool,
) -> Parts<'a> {
    // `blocked` names the directory, so a refusal naming it gives only its cause.
    let why = match refusal {
        FileSystemError::CannotCreateIn { cause, .. } => Parts::new().cause(&**cause),
        other => other.parts(),
    };
    let lead = Parts::new()
        .text("The deploy state cannot be written: the state directory '")
        .path(directory);
    if directory == blocked {
        return lead
            .text("' does not accept a new file (")
            .append(why)
            .text("). Make it writable, or point state_directory elsewhere");
    }
    let typo = if configured {
        "Correct state_directory if that path is a typo, or make"
    } else {
        "Make"
    };
    lead.text("' is not there, and selfie cannot create it under '")
        .path(blocked)
        .text("' (")
        .append(why)
        .text("). ")
        .text(typo)
        .text(" '")
        .path(blocked)
        .text("' writable")
}

/// Why the deploy state could not be written.
#[derive(Debug, Clone)]
pub enum StateSaveError {
    /// selfie's own state would not serialize: a bug, not a filesystem condition.
    Serialize(crate::yaml::SerializeFailure),
    /// The write failed.
    Write {
        path: PathBuf,
        cause: FileSystemError,
    },
    /// Another writer changed the file since selfie read it, into something
    /// selfie cannot read. Nothing was written over it.
    Changed(Box<StateLoadFailure>),
    /// Another writer changed the file before every one of selfie's attempts
    /// to write it. Nothing was written over it.
    Contended { path: PathBuf },
}

crate::parts::display_from_parts!(error StateSaveError);

impl Composed for StateSaveError {
    fn parts(&self) -> Parts<'_> {
        match self {
            Self::Serialize(failure) => Parts::new()
                .text("Cannot serialize the deploy state: ")
                .cause(failure),
            Self::Write { path, cause } => Parts::new()
                .text("Cannot write deploy state '")
                .path(path)
                .text("': ")
                .append(cause.parts()),
            // The cause names the file.
            Self::Changed(cause) => Parts::new()
                .text("Another writer changed the deploy state after selfie read it, so selfie left it as it is: ")
                .append(cause.parts()),
            Self::Contended { path } => Parts::new().text("Deploy state '").path(path).text(
                "' kept changing while selfie wrote it, so it was left as another writer \
                     put it. Run the command again once the other selfie run finishes",
            ),
        }
    }
}

/// Something about the deploy state a command goes on past, and tells the user.
#[derive(Debug, Clone)]
pub enum DeployStateWarning {
    /// The configured state directory is not there yet, so nothing shows as
    /// deployed. `cannot_create` says why the first write could not create it,
    /// when it could not.
    NotThereYet {
        directory: PathBuf,
        cannot_create: Option<StateLoadFailure>,
    },
    /// A command that only reads the state could not use it, and goes on as
    /// though nothing had been deployed.
    ReadingPast(StateLoadFailure),
    /// A command that writes nothing found a state a deploy could not write.
    DeployWouldStop(StateLoadFailure),
    /// A target was deployed or found in sync, and the state recording it could
    /// not be written.
    NotRecorded {
        recorded: Recorded,
        target: PathBuf,
        error: StateSaveError,
    },
    /// The state could not be written after the run's housekeeping, which the
    /// next deploy redoes.
    Untidied(StateSaveError),
}

crate::parts::display_from_parts!(DeployStateWarning);

impl Composed for DeployStateWarning {
    fn parts(&self) -> Parts<'_> {
        let parts = Parts::new();
        match self {
            Self::NotThereYet {
                directory,
                cannot_create: None,
            } => parts.text("state_directory '").path(directory).text(
                "' is not there yet, so nothing shows as deployed; selfie creates it on the \
                 first write. Correct the setting if that path is a typo",
            ),
            Self::NotThereYet {
                directory,
                cannot_create: Some(failure),
            } => parts
                .text("state_directory '")
                .path(directory)
                .text("' is not there yet, so nothing shows as deployed. ")
                .append(failure.parts()),
            Self::ReadingPast(failure) => parts
                .append(failure.parts())
                .text("; continuing as though nothing had been deployed"),
            Self::DeployWouldStop(failure) => parts.append(failure.parts()).text(
                ". A real deploy stops before its first write, including recording a file already \
                 in place",
            ),
            // `error` already names the state file, so the sentence does not repeat it.
            Self::NotRecorded {
                recorded,
                target,
                error,
            } => parts
                .word(recorded)
                .text(" '")
                .path(target)
                .text("' but cannot record it: ")
                .append(error.parts()),
            Self::Untidied(error) => parts
                .text(
                    "Could not tidy the deploy state after the run, so the next deploy tries \
                     again: ",
                )
                .append(error.parts()),
        }
    }
}

/// What a target was when deploy recorded it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    /// The target was written.
    Deployed,
    /// The target already matched its source and was left alone.
    InSync,
}

impl std::fmt::Display for Recorded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Recorded::Deployed => write!(f, "Deployed"),
            Recorded::InSync => write!(f, "Found in sync"),
        }
    }
}

/// Why a command that records what it writes stopped over the deploy state.
#[derive(Debug, Clone)]
pub enum DeployStateFailure {
    /// The state could not be used, so the command did nothing.
    Unusable(StateLoadFailure),
    /// A deploy could not write the state back before its first write, so
    /// nothing was written.
    StoppedBeforeWriting(StateLoadFailure),
    /// A deploy wrote `target` and could not record it, and stopped there.
    StoppedAfterRecording { target: PathBuf },
    /// A track could not write the state back before its first write, so
    /// nothing was tracked.
    NothingTracked(StateLoadFailure),
    /// A track wrote the copy at `copy` and the entry in `spec_path`, and could
    /// not record the deployment of `target`.
    TrackUnrecorded {
        error: StateSaveError,
        /// The deploy that records it, or `None` when no shell word can carry the
        /// spec's name.
        record: Option<SuggestedCommand>,
        /// The target as the spec spells it, such as `~/.bashrc`: the spelling
        /// as written, not a resolved path.
        target: String,
        spec_path: PathBuf,
        copy: PathBuf,
    },
}

crate::parts::display_from_parts!(error DeployStateFailure);

impl Composed for DeployStateFailure {
    fn parts(&self) -> Parts<'_> {
        let parts = Parts::new();
        match self {
            Self::Unusable(failure) => failure.parts(),
            Self::StoppedBeforeWriting(failure) => parts
                .text("Stopped with nothing written. ")
                .append(failure.parts()),
            Self::StoppedAfterRecording { target } => parts
                .text("Stopped after failing to record '")
                .path(target)
                .text(
                    "' in the deploy state; the next run re-evaluates it once the state can be \
                     written",
                ),
            Self::NothingTracked(failure) => {
                parts.text("Nothing was tracked. ").append(failure.parts())
            }
            Self::TrackUnrecorded {
                error,
                record,
                target,
                spec_path,
                copy,
            } => parts
                .text("Tracked '")
                .path(Path::new(target))
                .text("': the copy at '")
                .path(copy)
                .text("' and the entry in '")
                .path(spec_path)
                .text("' are written. ")
                .append(unrecorded_parts(
                    Some(error.parts()),
                    record.as_ref(),
                    "the state file can be written",
                )),
        }
    }
}

// What a track that wrote its copy and its spec says of the deployment it did not
// record: why, when the sentences ahead do not say, and `record`, the deploy that
// records it once `when` holds. The command ends the text, since its name can hold
// any delimiter.
pub(crate) fn unrecorded_parts<'a>(
    why: Option<Parts<'a>>,
    record: Option<&SuggestedCommand>,
    when: &'static str,
) -> Parts<'a> {
    let said = Parts::new().text("The deployment was not recorded");
    let said = match why {
        Some(why) => said.text(": ").append(why),
        None => said,
    }
    .text(".");
    // A name holding NUL has no shell word, so no command is offered.
    match record {
        Some(command) => said
            .text(" Once ")
            .text(when)
            .text(", record the deployment with: ")
            .command(command.clone()),
        None => said,
    }
}

/// What selfie makes of a state directory, given what is at its path.
pub(crate) enum StateDirectoryVerdict {
    /// A directory selfie can use.
    InUse,
    /// Nothing is there. selfie creates the directory on the first write, so a
    /// configured path is worth a warning only because it may be a typo.
    NotThereYet,
    /// Something at the path stops selfie using it, and a run is refused.
    Refused(StateLoadFailure),
}

/// The verdict on the state directory at `directory`, whose state is `state`.
/// `filesystem` is asked which directory above it blocked the check, when one did.
pub(crate) fn state_directory_verdict<F: FileSystem>(
    filesystem: &F,
    directory: &Path,
    state: DirectoryState,
) -> StateDirectoryVerdict {
    // Every consumer of the state directory asks this, so a run and a check of
    // the configuration agree about one path.
    let unreadable = |blocked, cause| {
        StateDirectoryVerdict::Refused(StateLoadFailure::StateDirectoryUnreadable {
            path: directory.to_path_buf(),
            blocked,
            cause,
        })
    };
    match state {
        // A `0o000` state directory is a `Directory` here, and the read that
        // follows refuses it, naming the state file rather than the directory.
        DirectoryState::Directory => StateDirectoryVerdict::InUse,
        // The first write creates the directory, so nothing needs doing here.
        DirectoryState::Absent(AbsentReason::Empty) => StateDirectoryVerdict::NotThereYet,
        // Creating cannot help: something else holds the path. `create_dir_all`
        // fails here, and it would fail after the run had already deployed.
        DirectoryState::Absent(reason) => {
            StateDirectoryVerdict::Refused(StateLoadFailure::StateDirectoryOccupied {
                path: directory.to_path_buf(),
                reason,
            })
        }
        // A path selfie cannot classify may hold a state it must not overwrite, so it
        // refuses rather than starting from an empty one and writing over whatever is
        // there.
        DirectoryState::Unlistable(cause) => unreadable(None, cause),
        DirectoryState::Unknown(cause) => {
            unreadable(unsearchable_ancestor(filesystem, directory, &cause), cause)
        }
    }
}

/// Where the deploy state lives, with a warning about its directory when one is
/// worth making.
fn deploy_state_path<F: FileSystem>(
    filesystem: &F,
    state_directory: Option<&Path>,
) -> Result<Located, StateLoadFailure> {
    let path = state_file_path(filesystem, state_directory, DEPLOY_STATE_FILENAME)
        .map_err(StateLoadFailure::Locate)?;
    // The state directory is selfie's own, so selfie creates it — whether the user
    // configured the path or took the default. `write_file_private` creates the
    // parent on the first write, so an absent directory needs nothing done here
    // and a read before that first write has nothing to read either way.
    //
    // Checked after the path rule above, so a relative value is reported as
    // relative rather than as absent. The directory is the resolved file's parent
    // rather than the configured value, so the default gets the same checks: a file
    // in the way would otherwise surface as a write error after the run had done
    // its work.
    let directory = state_directory_of(&path).to_path_buf();
    let configured = state_directory.is_some();
    let creation_refusal = || creation_failure_at(filesystem, &directory, configured);
    match state_directory_verdict(
        filesystem,
        &directory,
        filesystem.directory_state(&directory),
    ) {
        StateDirectoryVerdict::InUse => Ok(Located {
            creation_refusal: creation_refusal(),
            path,
            directory_warning: None,
            configured,
        }),
        // Said out loud when the user named the path, because the two ways to reach
        // this are a first run and a typo, and they are indistinguishable from the
        // run's output otherwise: a mistyped directory reports every deployed
        // dotfile as untracked, and a `deploy -y` then overwrites edited targets
        // instead of reporting conflicts. An unnamed default needs no warning, since
        // a first run is its ordinary state and nothing was typed to get it wrong.
        StateDirectoryVerdict::NotThereYet => {
            // Says it will be created only when it can be: a drift run over an
            // uncreatable path must not promise a first write that will fail.
            let creation_refusal = creation_refusal();
            let directory_warning = configured.then(|| DeployStateWarning::NotThereYet {
                directory: directory.clone(),
                cannot_create: creation_refusal.clone(),
            });
            Ok(Located {
                path,
                directory_warning,
                creation_refusal,
                configured,
            })
        }
        StateDirectoryVerdict::Refused(failure) => Err(failure),
    }
}

/// Load the deploy state.
///
/// An absent file is the ordinary first run and is usable with nothing in it.
/// A file that cannot be located, read or parsed, or that is empty, is
/// unusable, and the failure says which because the fixes differ.
pub(crate) fn load_deploy_state<F: FileSystem>(
    filesystem: &F,
    state_directory: Option<&Path>,
) -> StateLoad {
    let located = match deploy_state_path(filesystem, state_directory) {
        Ok(located) => located,
        Err(failure) => return StateLoad::Unusable(failure),
    };
    match read_state(filesystem, &located.path) {
        Ok((on_disk, state)) => StateLoad::Usable(Box::new(located.holding(on_disk, state))),
        Err(failure) => StateLoad::Unusable(failure),
    }
}

// The state file at `path`: what it holds and what that parses to, or why it
// cannot be used.
fn read_state<F: FileSystem>(
    filesystem: &F,
    path: &TargetPath,
) -> Result<(OnDisk, DeployState), StateLoadFailure> {
    // Ahead of the read: `read_file` opens the path, and opening a fifo blocks
    // until a writer arrives, which hangs every dotfile command before it does
    // any work. A missing path answers `None` here, so an absent file goes on
    // to the read and is told apart from an unreadable one by the error kind.
    //
    // There is no existence probe: the port's `path_exists` answers false for
    // any path it cannot stat, which read a state file beneath an inaccessible
    // parent as absent and let a run deploy what it could never record.
    match filesystem.irregular_target_refusal(path) {
        Some(FileSystemError::IrregularTarget { path, kind }) => {
            return Err(StateLoadFailure::Irregular { path, kind });
        }
        Some(source) => {
            return Err(StateLoadFailure::Read {
                path: path.path().to_path_buf(),
                cause: source,
            });
        }
        None => {}
    }
    let content = match filesystem.read_file(path.path()) {
        Ok(content) => content,
        // A file that is not there is the ordinary first run. Only that one
        // condition is absence; a permission failure on the file or any parent
        // is a file selfie cannot read.
        Err(FileSystemError::IoError(e)) if e.error().kind() == std::io::ErrorKind::NotFound => {
            return Ok((OnDisk::Absent, DeployState::empty()));
        }
        Err(source) => {
            return Err(StateLoadFailure::Read {
                path: path.path().to_path_buf(),
                cause: source,
            });
        }
    };

    // A zero-length file is what a rename lost to a crash leaves behind. It is
    // checked before the parse because the parser's sentence for it describes a
    // shape problem, while the remedy is to delete or restore the file.
    if content.trim().is_empty() {
        return Err(StateLoadFailure::Empty {
            path: path.path().to_path_buf(),
        });
    }

    // The failure's message reaches the MCP server's JSON. No credential can be
    // in it -- secret-bearing entries record nothing (ADR-0003) -- but the file
    // names every repository-file dotfile on the machine, each with a checksum,
    // which is why `save_deploy_state` writes it owner-only.
    //
    // `crate::yaml::parse` is what keeps the file's keys and values out:
    // serde-saphyr's `Display` interpolates parsed content into several messages,
    // and the duplicate-key one quotes the key. A line, a column, and the single
    // character a scanner failure stopped on still get through; the reasoning for
    // accepting those is on `ParseFailure`.
    match crate::yaml::parse(&content) {
        Ok(state) => Ok((OnDisk::Holding(Arc::from(content.into_bytes())), state)),
        Err(source) => Err(StateLoadFailure::Parse {
            path: path.path().to_path_buf(),
            cause: source,
        }),
    }
}

/// Write the deploy state, owner-only.
///
/// Used for every save after a [`Recorder`] has written the state back.
///
/// Owner-only because the file names every repository-file dotfile selfie
/// manages here, with checksums: no credentials, but a reconnaissance aid on a
/// shared host.
///
/// When another writer changed the file since this run last read or wrote it,
/// the two sets of changes are merged target by target, as
/// [`DeployState::rebase`] describes, rather than this run's replacing the
/// other's, as far as [`IfPresent::ReplaceIfHolding`] guarantees. A state file
/// that is a symlink is replaced by a regular file without that check.
///
/// # Errors
///
/// [`StateSaveError`] if the state cannot be serialized or the write fails, or
/// if another writer changed the file into one selfie cannot read or kept
/// changing it. In those last two cases the file is left as that writer put it.
pub(super) fn save_deploy_state<F: FileSystem>(
    filesystem: &F,
    loaded: &mut WritableState<'_>,
) -> Result<(), StateSaveError> {
    write_state(filesystem, loaded.0)
}

// How many times a save writes before it gives up on a file another writer keeps
// changing. Each retry follows a change that writer made, so this bounds how long
// two runs race, not how often one fails.
const SAVE_ATTEMPTS: usize = 4;

fn write_state<F: FileSystem>(
    filesystem: &F,
    loaded: &mut LoadedState,
) -> Result<(), StateSaveError> {
    // A record only lies when it outlives the write it describes. Both writers
    // flush the file, and try to flush its parent, before returning, and a target
    // is written before its record, so the state is no more durable than the
    // writes it records unless a target's parent cannot be opened for the flush.
    // Keep that order (selfie-aub).
    let path = loaded.path.path().to_path_buf();
    // Two selfie runs each load the file, change it and save it. A blind replace
    // drops whatever the other saved in between, so the write replaces only the
    // bytes this run last saw, and on finding others re-reads them and carries
    // this run's changes across.
    let mut linked = false;
    for _ in 0..SAVE_ATTEMPTS {
        let yaml = crate::yaml::serialize(&loaded.state).map_err(StateSaveError::Serialize)?;
        // A link at the path is replaced outright. The private writer keeps a
        // link under `ReplaceIfHolding`, since it is not the file that was read,
        // so a linked state file would otherwise never save.
        let if_present = match (&loaded.on_disk, linked) {
            (_, true) => IfPresent::Replace,
            (OnDisk::Absent, false) => IfPresent::Keep,
            (OnDisk::Holding(bytes), false) => IfPresent::ReplaceIfHolding(Arc::clone(bytes)),
        };
        let placed = filesystem
            .write_file_private(&loaded.path, yaml.as_bytes(), if_present)
            .map_err(|source| StateSaveError::Write {
                path: path.clone(),
                cause: source,
            })?;
        if placed == Placed::Written {
            loaded.on_disk = OnDisk::Holding(Arc::from(yaml.into_bytes()));
            loaded.baseline = loaded.state.clone();
            return Ok(());
        }
        linked = matches!(
            filesystem.symlink_refusal(&loaded.path),
            Some(FileSystemError::SymlinkedTarget { .. })
        );
        let (on_disk, fresh) = read_state(filesystem, &loaded.path)
            .map_err(|cause| StateSaveError::Changed(Box::new(cause)))?;
        let baseline = std::mem::replace(&mut loaded.baseline, fresh.clone());
        loaded.state.rebase(&baseline, fresh);
        loaded.on_disk = on_disk;
    }
    Err(StateSaveError::Contended { path })
}

// What `load_deploy_state` reports, and what it stays quiet about.
//
// At this layer rather than through a service, because the path-resolution branch
// is unreachable from an integration test: those always configure a
// `state_directory`, and only an unset one with no determinable home reaches it.
// That the outcomes actually leave the library as events and results is covered
// per command in `tests/dotfile_service_tests.rs`.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SelfieConfigBuilder;
    use crate::fs::{AbsentReason, DirectoryState, MockFileSystem};

    const STATE_DIR: &str = "/state";
    const STATE_FILE: &str = "/state/deploy-state.yml";

    // A state error that names its cause in its message does not also chain it.
    #[test]
    fn every_state_error_names_its_cause_once() {
        let cause = || FileSystemError::IoError(std::io::Error::other("the cause").into());
        let errors: Vec<Box<dyn std::error::Error>> = vec![
            Box::new(StateLoadFailure::Read {
                path: STATE_FILE.into(),
                cause: cause(),
            }),
            Box::new(StateSaveError::Write {
                path: STATE_FILE.into(),
                cause: cause(),
            }),
            Box::new(StateLoadFailure::StateNotWritable(StateSaveError::Write {
                path: STATE_FILE.into(),
                cause: cause(),
            })),
        ];
        for error in errors {
            let message = error.to_string();
            assert_eq!(message.matches("the cause").count(), 1, "{message}");
            assert!(error.source().is_none(), "{message} also chains its cause");
        }
    }

    // Track's remedy is a command that runs as shown: a name the shell would split
    // is quoted, a leading dash is ended as an option, and a name holding NUL gets
    // no command at all.
    #[test]
    fn a_track_that_could_not_record_names_a_runnable_deploy() {
        let remedy = |name: &str| {
            DeployStateFailure::TrackUnrecorded {
                error: StateSaveError::Serialize(crate::yaml::SerializeFailure::Value),
                record: SuggestedCommand::deploy(&crate::parts::GlobalOptions::default(), name),
                target: "~/.apprc".to_string(),
                spec_path: "/p/app.yml".into(),
                copy: "/d/apprc".into(),
            }
            .to_string()
        };

        assert!(
            remedy("my app")
                .ends_with("record the deployment with: selfie dotfiles deploy 'my app'"),
            "{}",
            remedy("my app")
        );
        assert!(
            remedy("-x").ends_with("record the deployment with: selfie dotfiles deploy -- -x"),
            "{}",
            remedy("-x")
        );
        assert!(
            remedy("tool").ends_with("record the deployment with: selfie dotfiles deploy tool"),
            "{}",
            remedy("tool")
        );
        assert!(
            !remedy("a\0b").contains("selfie dotfiles deploy"),
            "{}",
            remedy("a\0b")
        );
    }

    // A filesystem on which the state directory is a directory. Every test whose
    // subject is the state file rather than the directory starts here.
    fn under_a_state_directory() -> MockFileSystem {
        let mut fs = MockFileSystem::default();
        fs.mock_directories_exist();
        fs.mock_creatable_directories();
        fs
    }

    // A configured directory that is not there is selfie's to create, exactly as
    // the default is, so the load is usable and empty and the first write creates
    // the directory. This is the behavior ADR-0005 decision 8.2 settles: refusing
    // here made a configured `state_directory` a setting the user had to create by
    // hand before any dotfile command would run.
    #[test]
    fn a_configured_state_directory_that_is_not_there_is_created_rather_than_refused() {
        let mut fs = MockFileSystem::default();
        fs.mock_directory_state(DirectoryState::Absent(AbsentReason::Empty));
        fs.mock_creatable_directories();
        fs.mock_no_irregular_files();
        fs.expect_read_file().returning(|_| {
            Err(FileSystemError::IoError(
                std::io::Error::new(std::io::ErrorKind::NotFound, "No such file").into(),
            ))
        });

        let state = state_of(load_deploy_state(&fs, Some(Path::new(STATE_DIR))));

        assert!(
            state.entries().is_empty(),
            "a directory that is not there holds no state: {state:?}"
        );
    }

    // Creating it is right, and saying nothing about it is not: a mistyped
    // `state_directory` reaches exactly this arm, and the run then reports every
    // deployed dotfile as untracked. The warning names the path and the setting, so
    // the two ways to get here can be told apart from the output.
    #[test]
    fn a_configured_state_directory_that_is_not_there_is_warned_about() {
        let mut fs = MockFileSystem::default();
        fs.mock_directory_state(DirectoryState::Absent(AbsentReason::Empty));
        fs.mock_creatable_directories();
        fs.mock_no_irregular_files();
        fs.expect_read_file().returning(|_| {
            Err(FileSystemError::IoError(
                std::io::Error::new(std::io::ErrorKind::NotFound, "No such file").into(),
            ))
        });

        let StateLoad::Usable(loaded) = load_deploy_state(&fs, Some(Path::new(STATE_DIR))) else {
            panic!("a directory that is not there is selfie's to create");
        };
        let warning = loaded
            .directory_warning()
            .expect("a configured directory that is not there is worth a word")
            .to_string();

        assert!(
            warning.contains(STATE_DIR) && warning.contains("state_directory"),
            "the warning must name the path and the setting: {warning}"
        );
    }

    // The warning promises the first write creates the directory only when it can.
    // Where the parent refuses, it says why instead, so `dotfiles drift` does not
    // promise a write `deploy` will refuse.
    #[test]
    fn a_state_directory_that_cannot_be_created_is_not_promised_a_first_write() {
        let mut fs = MockFileSystem::default();
        fs.mock_directory_state(DirectoryState::Absent(AbsentReason::Empty));
        fs.expect_file_creation_refusal().returning(|_| {
            Some(FileSystemError::CannotCreateIn {
                path: PathBuf::from("/"),
                cause: std::sync::Arc::new(std::io::Error::from(
                    std::io::ErrorKind::PermissionDenied,
                )),
            })
        });
        fs.mock_no_irregular_files();
        fs.expect_read_file().returning(|_| {
            Err(FileSystemError::IoError(
                std::io::Error::new(std::io::ErrorKind::NotFound, "No such file").into(),
            ))
        });

        let StateLoad::Usable(loaded) = load_deploy_state(&fs, Some(Path::new(STATE_DIR))) else {
            panic!("a directory that is not there still loads as empty");
        };
        let warning = loaded
            .directory_warning()
            .expect("a word about the directory")
            .to_string();

        assert!(
            !warning.contains("creates it on the first write"),
            "the warning promises a write that cannot happen: {warning}"
        );
        assert!(warning.contains("cannot create it under '/'"), "{warning}");
    }

    // A state directory under one that may not be searched is blamed on that
    // directory, the one to fix, not on the state directory the walk could not stat.
    #[test]
    fn an_unsearchable_parent_is_the_directory_named_as_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let locked = test_common::LockedDir::create(&dir.path().join("locked"), 0o600);
        if !locked.refuses_new_files() {
            eprintln!("SKIP: this user can write into a 0o600 directory");
            return;
        }
        let directory = locked.path().join("state");

        let Some(StateLoadFailure::StateDirectoryNotWritable { blocked, .. }) =
            creation_failure_at(&crate::fs::RealFileSystem, &directory, true)
        else {
            panic!("a state directory under an unsearchable one cannot be created");
        };

        assert_eq!(blocked, locked.path());
    }

    // A state directory the load cannot check because a directory above it may
    // not be searched names that directory as the one to fix, however far below
    // it the state directory is.
    #[test]
    fn an_unreadable_state_directory_names_the_unsearchable_directory_above_it() {
        let dir = tempfile::tempdir().unwrap();
        let locked = test_common::LockedDir::create(&dir.path().join("locked"), 0o600);
        if !locked.refuses_search() {
            eprintln!("SKIP: this user can search a 0o600 directory");
            return;
        }

        for directory in [
            locked.path().join("state"),
            locked.path().join("a").join("b").join("state"),
        ] {
            let StateLoad::Unusable(failure) =
                load_deploy_state(&crate::fs::RealFileSystem, Some(&directory))
            else {
                panic!("{directory:?}: a state directory that cannot be checked is refused");
            };
            let message = failure.to_string();
            assert!(
                matches!(failure, StateLoadFailure::StateDirectoryUnreadable { .. }),
                "{message}"
            );
            let locked = locked.path().display();
            assert!(
                message.contains(&format!("selfie cannot search '{locked}'")),
                "{message}"
            );
            assert!(
                message.contains(&format!("Make '{locked}' searchable")),
                "{message}"
            );
            assert!(
                !message.contains("at a directory selfie can read"),
                "{message}"
            );
        }
    }

    // A state directory that could not be checked for any reason but permission
    // has no directory above it to blame, so the sentence names the state
    // directory and asks nothing of the filesystem. The mock has no expectations,
    // so a question to it fails the test.
    #[test]
    fn a_state_directory_that_failed_to_stat_otherwise_is_named_itself() {
        let fs = MockFileSystem::default();
        let error = std::sync::Arc::new(std::io::Error::from_raw_os_error(5));

        let StateDirectoryVerdict::Refused(failure) =
            state_directory_verdict(&fs, Path::new(STATE_DIR), DirectoryState::Unknown(error))
        else {
            panic!("a state directory that could not be checked is refused");
        };

        let message = failure.to_string();
        assert!(
            message.starts_with("Cannot use the deploy state: '/state' could not be checked: "),
            "{message}"
        );
        assert!(
            message.ends_with(". Point state_directory at a directory selfie can read"),
            "{message}"
        );
        assert!(!message.contains("search"), "{message}");
    }

    // The typo remedy is offered only for a directory the user named: the default
    // has no setting to correct.
    #[test]
    fn only_a_configured_state_directory_is_offered_the_typo_remedy() {
        let sentence = |configured| {
            StateLoadFailure::StateDirectoryNotWritable {
                directory: "/home/me/.local/state/selfie".into(),
                blocked: "/home/me/.local".into(),
                cause: Box::new(FileSystemError::CannotCreateIn {
                    path: "/home/me/.local".into(),
                    cause: std::sync::Arc::new(std::io::Error::from(
                        std::io::ErrorKind::PermissionDenied,
                    )),
                }),
                configured,
            }
            .to_string()
        };

        assert!(
            sentence(true).contains("Correct state_directory"),
            "{}",
            sentence(true)
        );
        assert!(
            !sentence(false).contains("state_directory if"),
            "{}",
            sentence(false)
        );
        assert!(
            sentence(false).contains("Make '/home/me/.local' writable"),
            "{}",
            sentence(false)
        );
    }

    // The default path gets none, because a first run is its ordinary state and
    // nothing was typed to get it wrong. This is the control: without it, warning on
    // every state directory would pass the test above.
    #[test]
    fn an_unset_default_state_directory_is_not_warned_about() {
        let mut fs = MockFileSystem::default();
        fs.mock_directory_state(DirectoryState::Absent(AbsentReason::Empty));
        fs.mock_creatable_directories();
        fs.mock_no_irregular_files();
        fs.expect_read_file().returning(|_| {
            Err(FileSystemError::IoError(
                std::io::Error::new(std::io::ErrorKind::NotFound, "No such file").into(),
            ))
        });
        fs.expect_expand_path()
            .returning(|_| Ok(PathBuf::from("/home/me")));

        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory("/packages")
            .build();

        let StateLoad::Usable(loaded) =
            load_deploy_state(&fs, config.state_directory().map(PathBuf::as_path))
        else {
            panic!("the default is selfie's to create");
        };

        assert!(
            loaded.directory_warning().is_none(),
            "an unset default is silent: {:?}",
            loaded.directory_warning()
        );
    }

    // The same for the default path, which no setting names. Both take one rule.
    #[test]
    fn a_default_state_directory_that_is_not_there_is_created_rather_than_refused() {
        let mut fs = MockFileSystem::default();
        fs.mock_directory_state(DirectoryState::Absent(AbsentReason::Empty));
        fs.mock_creatable_directories();
        fs.mock_no_irregular_files();
        fs.expect_read_file().returning(|_| {
            Err(FileSystemError::IoError(
                std::io::Error::new(std::io::ErrorKind::NotFound, "No such file").into(),
            ))
        });
        fs.expect_expand_path()
            .returning(|_| Ok(PathBuf::from("/home/me")));

        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory("/packages")
            .build();

        let state = state_of(load_deploy_state(
            &fs,
            config.state_directory().map(PathBuf::as_path),
        ));

        assert!(state.entries().is_empty(), "got: {state:?}");
    }

    // A path something else occupies is still refused, and this is what makes the
    // change above a narrowing rather than a removal: creating the directory is the
    // remedy for nothing being there, and no remedy at all for a file in the way.
    // `create_dir_all` fails on it, and it would fail after the run had deployed.
    #[test]
    fn a_state_directory_with_a_file_in_the_way_is_refused() {
        let mut fs = MockFileSystem::default();
        fs.mock_directory_state(DirectoryState::Absent(AbsentReason::Occupied {
            kind: "regular file",
        }));

        let message = failure_of(load_deploy_state(&fs, Some(Path::new(STATE_DIR))));

        assert!(
            message.contains(STATE_DIR) && message.contains("is a regular file"),
            "the refusal must name the path and what is there: {message}"
        );
        assert!(
            !message.contains("does not exist") && !message.contains("is not there"),
            "a path something occupies was reported as absent: {message}"
        );
    }

    // A path nothing is known about may hold a deploy state, and starting from an
    // empty one would write over it. Refuses rather than guessing it is empty.
    #[test]
    fn a_state_directory_that_cannot_be_checked_is_refused() {
        let mut fs = MockFileSystem::default();
        fs.mock_directory_state(DirectoryState::Unknown(std::sync::Arc::new(
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        )));
        // Asked for a directory above to blame. Nothing in this mock is a
        // directory, so the creation check's answer is the topmost path it could
        // not check, which is not one to search, and the sentence names the state
        // directory.
        fs.expect_file_creation_refusal().returning(|_| {
            Some(FileSystemError::CannotCreateIn {
                path: "/".into(),
                cause: std::sync::Arc::new(std::io::Error::from(
                    std::io::ErrorKind::PermissionDenied,
                )),
            })
        });

        let message = failure_of(load_deploy_state(&fs, Some(Path::new(STATE_DIR))));

        assert!(
            message.contains(STATE_DIR) && message.contains("could not be checked"),
            "got: {message}"
        );
        assert!(!message.contains("search"), "got: {message}");
    }

    // A creation check that blames the state directory itself, or a directory
    // not above it, does not explain the refused stat, so the sentence names the
    // state directory alone, even when that path is a directory by now.
    #[test]
    fn a_blamed_directory_that_is_not_above_the_state_directory_is_not_named() {
        for blamed in [STATE_DIR, "/elsewhere"] {
            let mut fs = MockFileSystem::default();
            fs.expect_directory_state().returning(|path| {
                if path == Path::new(STATE_DIR) {
                    DirectoryState::Unknown(std::sync::Arc::new(std::io::Error::from(
                        std::io::ErrorKind::PermissionDenied,
                    )))
                } else {
                    DirectoryState::Directory
                }
            });
            fs.expect_file_creation_refusal().returning(move |_| {
                Some(FileSystemError::CannotCreateIn {
                    path: blamed.into(),
                    cause: std::sync::Arc::new(std::io::Error::from(
                        std::io::ErrorKind::PermissionDenied,
                    )),
                })
            });

            let message = failure_of(load_deploy_state(&fs, Some(Path::new(STATE_DIR))));

            assert!(
                message.contains("could not be checked"),
                "{blamed}: {message}"
            );
            assert!(!message.contains("search"), "{blamed}: {message}");
        }
    }

    // The creation check refuses a directory that may be searched but not
    // written, and a directory that may be searched does not explain a refused
    // stat below it. Only the one that may not be searched is named.
    #[test]
    fn a_blamed_directory_is_named_only_when_it_may_not_be_searched() {
        for searchable in [true, false] {
            let mut fs = MockFileSystem::default();
            fs.expect_directory_state().returning(|path| {
                if path == Path::new(STATE_DIR) {
                    DirectoryState::Unknown(std::sync::Arc::new(std::io::Error::from(
                        std::io::ErrorKind::PermissionDenied,
                    )))
                } else {
                    DirectoryState::Directory
                }
            });
            fs.expect_file_creation_refusal().returning(|_| {
                Some(FileSystemError::CannotCreateIn {
                    path: "/".into(),
                    cause: std::sync::Arc::new(std::io::Error::from(
                        std::io::ErrorKind::PermissionDenied,
                    )),
                })
            });
            fs.expect_can_search().returning(move |_| searchable);

            let message = failure_of(load_deploy_state(&fs, Some(Path::new(STATE_DIR))));

            assert_eq!(
                message.contains("selfie cannot search '/'"),
                !searchable,
                "searchable {searchable}: {message}"
            );
        }
    }

    // A filesystem with the state directory but no state file in it: the stat
    // finds nothing irregular and the read reports `NotFound`.
    fn filesystem_without_the_state_file() -> MockFileSystem {
        let mut fs = under_a_state_directory();
        fs.mock_no_irregular_files();
        fs.expect_read_file().returning(|_| {
            Err(FileSystemError::IoError(
                std::io::Error::new(std::io::ErrorKind::NotFound, "No such file").into(),
            ))
        });
        fs
    }

    // A state file that exists and reads back as `content`.
    fn filesystem_holding(content: &str) -> MockFileSystem {
        let mut fs = under_a_state_directory();
        fs.mock_no_irregular_files();
        fs.mock_read_file(PathBuf::from(STATE_FILE), content);
        fs
    }

    // The message of a load that must have failed.
    #[track_caller]
    fn failure_of(load: StateLoad) -> String {
        match load {
            StateLoad::Unusable(failure) => failure.to_string(),
            StateLoad::Usable(_) => panic!("the load was usable, so nothing was reported"),
        }
    }

    // The state of a load that must have succeeded.
    #[track_caller]
    fn state_of(load: StateLoad) -> DeployState {
        match load {
            StateLoad::Usable(loaded) => loaded.into_state(),
            StateLoad::Unusable(failure) => panic!("the load failed: {failure}"),
        }
    }

    // Text that must never reach a message. `KEY` is shaped like a path a real
    // state file holds; `VALUE` like a checksum. Both are distinctive enough
    // that a `contains` cannot match selfie's own wording.
    const KEY: &str = "zzz-recon-marker/id_rsa.conf";
    const VALUE: &str = "zzz-value-marker-9c1f";

    // The malformed shapes, built once. Each test below picks the shapes whose
    // error class it is about, so a fixture written slightly differently in two
    // places cannot make two tests disagree about what they cover.
    fn duplicate_key(key: &str) -> String {
        format!(
            "deployed:\n  {key}:\n    source: s\n    checksum: a\n    \
             deployed_at: b\n  {key}:\n    source: s\n    checksum: c\n    \
             deployed_at: d\n"
        )
    }

    fn entry_is_a_scalar(key: &str, value: &str) -> String {
        format!("deployed:\n  {key}: {value}\n")
    }

    fn entry_is_missing_a_field(key: &str, value: &str) -> String {
        format!("deployed:\n  {key}:\n    source: {value}\n")
    }

    fn unclosed_bracket(key: &str, value: &str) -> String {
        format!("{key}: [unclosed {value}\n")
    }

    const VALID_STATE_YAML: &str = "deployed:\n  /home/u/.config/app.toml:\n    source: myapp/config.toml\n    \
         checksum: abc\n    deployed_at: \"2026-01-01T00:00:00+00:00\"\n";

    // The positive control for every test below.
    //
    // Without it they would all pass against a `load_deploy_state` that reported
    // a failure unconditionally.
    #[test]
    fn a_valid_state_file_loads_its_entries() {
        let fs = filesystem_holding(VALID_STATE_YAML);

        let state = state_of(load_deploy_state(&fs, Some(Path::new(STATE_DIR))));

        assert!(state.get("/home/u/.config/app.toml").is_some());
    }

    // The first-run case, and the one branch that must stay usable and silent.
    //
    // Reporting it would fire on every fresh machine, for the ordinary condition
    // of never having deployed anything.
    #[test]
    fn an_absent_state_file_is_usable_and_empty() {
        let fs = filesystem_without_the_state_file();

        let state = state_of(load_deploy_state(&fs, Some(Path::new(STATE_DIR))));

        assert!(state.entries().is_empty());
    }

    // Absence is one error kind, not every failure to reach the file. A state
    // file beneath a parent the process cannot search, or one it cannot open,
    // is unusable: reading it as absent would let a run deploy what it can never
    // record. The test above is the control that `NotFound` alone stays usable.
    #[test]
    fn a_state_file_that_cannot_be_reached_is_unusable_not_absent() {
        let mut fs = under_a_state_directory();
        fs.mock_no_irregular_files();
        fs.expect_read_file().returning(|_| {
            Err(FileSystemError::IoError(
                std::io::Error::new(std::io::ErrorKind::PermissionDenied, "Permission denied")
                    .into(),
            ))
        });

        let message = failure_of(load_deploy_state(&fs, Some(Path::new(STATE_DIR))));

        assert!(
            message.contains("Cannot read deploy state") && message.contains(STATE_FILE),
            "an unreachable file must be reported as unreadable, and named: {message}"
        );
    }

    // A file that exists and holds nothing is not a first run: a first run has no
    // file. Whitespace is nothing too, since the writer never emits a bare
    // newline. Both are reported as empty rather than as a shape problem, because
    // the remedy is to delete or restore the file rather than to repair it.
    #[test]
    fn an_empty_state_file_is_unusable_not_a_first_run() {
        for (name, content) in [("zero bytes", ""), ("whitespace only", "\n  \n")] {
            let fs = filesystem_holding(content);

            let message = failure_of(load_deploy_state(&fs, Some(Path::new(STATE_DIR))));

            assert!(
                message.contains("is empty") && message.contains(STATE_FILE),
                "{name}: must say the file is empty and name it: {message}"
            );
        }
    }

    // A document with no `deployed` mapping is a parse failure, not an empty
    // state: `deployed` has no default, so a comment-only or null document
    // cannot read as "nothing deployed".
    #[test]
    fn a_document_without_a_deployed_mapping_does_not_parse() {
        for (name, content) in [("comment only", "# nothing here\n"), ("null", "~\n")] {
            let fs = filesystem_holding(content);

            let message = failure_of(load_deploy_state(&fs, Some(Path::new(STATE_DIR))));

            assert!(
                message.contains("Cannot parse"),
                "{name}: must be a parse failure: {message}"
            );
        }
    }

    #[test]
    fn an_unparsable_state_file_is_named_in_the_message() {
        let fs = filesystem_holding("{{{{not valid yaml!!! garbage $$$");

        let message = failure_of(load_deploy_state(&fs, Some(Path::new(STATE_DIR))));

        assert!(
            message.contains(STATE_FILE),
            "the message must name the file: {message}"
        );
    }

    // The two conditions are distinguished, not merely both reported.
    //
    // Repairing malformed YAML and fixing permissions are different jobs, so one
    // message for both sends the reader to the wrong one. Asserted in a single test
    // because the property is that the two *differ*, which neither alone can see.
    #[test]
    fn an_unreadable_state_file_is_named_differently_from_an_unparsable_one() {
        let mut unreadable = under_a_state_directory();
        unreadable.mock_no_irregular_files();
        unreadable.expect_read_file().returning(|_| {
            Err(FileSystemError::IoError(
                std::io::Error::other("permission denied").into(),
            ))
        });
        let unreadable_message =
            failure_of(load_deploy_state(&unreadable, Some(Path::new(STATE_DIR))));

        let corrupt = filesystem_holding("{{{{not valid yaml!!! garbage $$$");
        let corrupt_message = failure_of(load_deploy_state(&corrupt, Some(Path::new(STATE_DIR))));

        assert!(
            unreadable_message.contains("Cannot read"),
            "an I/O failure must say so: {unreadable_message}"
        );
        assert!(
            corrupt_message.contains("Cannot parse"),
            "a malformed file must say so: {corrupt_message}"
        );
        assert_ne!(
            unreadable_message, corrupt_message,
            "two different conditions reported identically"
        );
    }

    // A fifo at the state path is refused before it is opened. The mock has no
    // `read_file` expectation, so reaching the read is a panic rather than a
    // hang, and the failure names what was found rather than a read error.
    #[test]
    fn a_fifo_at_the_state_path_is_refused_before_it_is_read() {
        let mut fs = under_a_state_directory();
        fs.expect_irregular_target_refusal().returning(|path| {
            Some(FileSystemError::IrregularTarget {
                path: path.path().to_path_buf(),
                kind: crate::fs::IrregularKind::Fifo,
            })
        });

        let message = failure_of(load_deploy_state(&fs, Some(Path::new(STATE_DIR))));

        assert!(
            message.contains("named pipe (fifo)") && message.contains(STATE_FILE),
            "the refusal must say what sits at the path, and where: {message}"
        );
        assert!(
            !message.contains("Cannot read deploy state '"),
            "a fifo was reported as a failed read: {message}"
        );
    }

    // Reachable only with no configured `state_directory` and no determinable home.
    //
    // `home()` is not on `FileSystem` -- it comes from the blanket `HomeDir` impl,
    // whose body is `expand_path("~")` -- so this stubs the method that one calls.
    // `MockFileSystem` has no `expect_home` to stub.
    #[test]
    fn a_state_file_whose_location_cannot_be_resolved_names_the_fix() {
        let mut fs = MockFileSystem::default();
        fs.expect_expand_path().returning(|_| {
            Err(FileSystemError::IoError(
                std::io::Error::other("no home").into(),
            ))
        });
        let config = SelfieConfigBuilder::default()
            .environment("test")
            .package_directory("/packages")
            .build();

        let message = failure_of(load_deploy_state(
            &fs,
            config.state_directory().map(PathBuf::as_path),
        ));

        assert!(
            message.contains("Cannot locate"),
            "the message must say the file could not be located: {message}"
        );
        // The branch fires only when both routes to a path are closed, so the
        // fix is one of exactly two things and the message must name both.
        assert!(
            message.contains("state_directory") && message.contains("HOME"),
            "the message must say what would fix it: {message}"
        );
    }

    // A duplicated key must not reach the message.
    //
    // serde-saphyr interpolates a duplicated key into that error's own text, and
    // no snippet option governs it, so the classifier has to keep it out.
    //
    // The controls below are part of the assertion: an inverted `contains` passes
    // just as well against an empty message or an unreached branch.
    #[test]
    fn a_duplicate_key_does_not_reach_the_message() {
        let fs = filesystem_holding(&duplicate_key(KEY));

        let message = failure_of(load_deploy_state(&fs, Some(Path::new(STATE_DIR))));

        assert!(
            !message.contains(KEY),
            "the duplicated key was quoted into the message: {message}"
        );
        // `contains("line")` would pass on "at line , column " and on "line 0,
        // column 0" -- the sentinel the classifier's own guard exists to drop --
        // so the coordinates are asserted exactly.
        assert!(
            message.contains(STATE_FILE)
                && message.contains("Cannot parse")
                && message.contains("a key is listed twice")
                && message.contains("at line 6, column 3"),
            "the message must still identify the file, the condition and where: {message}"
        );
    }

    // The malformed shapes a deploy state file can take, scanned for their own
    // content.
    //
    // The uncovered arms of `ParseFailure::of` are worth naming, since a partial
    // list reads as a complete one: `MergeKeyNotAllowed`, the unbalanced-container
    // group, the two alias groups and `Eof` have no row, and `InvalidScalar` and
    // `IndentationError` cannot fire while every field here is a `String`.
    //
    // Every marker sits on the line its parse fails at, so a returning snippet
    // would quote it and fail the scan below.
    #[test]
    fn no_malformed_state_file_shape_quotes_its_contents() {
        const DUPLICATE: &str = "a key is listed twice";
        const WRONG_SHAPE: &str = "the file has the wrong shape";
        // The parser's own words. Only the bracket character reaches the message,
        // never the key or value the row plants around it.
        const UNCLOSED: &str = "unclosed bracket";
        const TABS: &str = "tabs disallowed within this context";

        let entry = "{source: x, checksum: y, deployed_at: z}";
        // YAML escapes, so the key this builds is ordinary UTF-8 text holding
        // U+00FF and U+00FE -- non-ASCII, not raw bytes.
        let non_ascii_key = format!("\"{KEY}\\xff\\xfe\"");

        let shapes: Vec<(&str, String, &str)> = vec![
            ("duplicate key", duplicate_key(KEY), DUPLICATE),
            (
                "duplicate key inside an anchor",
                format!("anchor: &a\n  {KEY}: 1\n  {KEY}: 2\ndeployed: *a\n"),
                DUPLICATE,
            ),
            (
                "duplicate key through a merge key",
                format!("anchor: &a\n  {KEY}: 1\n  {KEY}: 2\ndeployed:\n  <<: *a\n"),
                DUPLICATE,
            ),
            (
                "duplicate key that is itself an alias",
                format!("anchor: &a {KEY}\ndeployed:\n  *a : {entry}\n  *a : {entry}\n"),
                DUPLICATE,
            ),
            (
                "duplicate key holding non-ASCII characters",
                duplicate_key(&non_ascii_key),
                DUPLICATE,
            ),
            (
                "entry is a scalar",
                entry_is_a_scalar(KEY, VALUE),
                WRONG_SHAPE,
            ),
            (
                "field is a sequence",
                format!(
                    "deployed:\n  {KEY}:\n    source:\n      - {VALUE}\n    \
                     checksum: a\n    deployed_at: b\n"
                ),
                WRONG_SHAPE,
            ),
            (
                "field is null",
                format!(
                    "deployed:\n  {KEY}:\n    source: ~\n    checksum: a\n    \
                     deployed_at: b\n"
                ),
                "a value is empty where text is required",
            ),
            (
                "entry is missing a field",
                entry_is_missing_a_field(KEY, VALUE),
                "an entry is missing the field",
            ),
            (
                "deployed is a scalar",
                format!("deployed: {VALUE}\n"),
                WRONG_SHAPE,
            ),
            ("top level is a scalar", format!("{VALUE}\n"), WRONG_SHAPE),
            ("unclosed bracket", unclosed_bracket(KEY, VALUE), UNCLOSED),
            (
                "tab indentation",
                format!("deployed:\n\t{KEY}: {VALUE}\n"),
                TABS,
            ),
            (
                "unknown anchor",
                format!("deployed: *{KEY}\n"),
                "the file refers to an anchor it never defines",
            ),
            (
                "merge key against a scalar",
                format!("deployed:\n  {KEY}:\n    <<: {VALUE}\n"),
                "a merge key does not refer to a mapping or a list of mappings",
            ),
            (
                "!!binary that is not base64",
                format!(
                    "deployed:\n  {KEY}:\n    source: !!binary \"@@@@\"\n    \
                     checksum: a\n    deployed_at: b\n"
                ),
                "a !!binary value is not valid base64",
            ),
            (
                "!!binary that is not text",
                format!(
                    "deployed:\n  {KEY}:\n    source: !!binary \"//8=\"\n    \
                     checksum: a\n    deployed_at: b\n"
                ),
                "a !!binary value is not text",
            ),
            (
                "more than one document",
                format!("deployed: {{}}\n---\ndeployed: {VALUE}\n"),
                "the file holds more than one YAML document",
            ),
        ];

        for (name, yaml, condition) in shapes {
            let fs = filesystem_holding(&yaml);

            let message = match load_deploy_state(&fs, Some(Path::new(STATE_DIR))) {
                StateLoad::Unusable(failure) => failure.to_string(),
                StateLoad::Usable(_) => {
                    panic!("{name}: stopped being an error, so this row no longer tests anything")
                }
            };

            assert!(
                !message.contains(KEY) && !message.contains(VALUE),
                "{name}: the file's contents were quoted into the message: {message}"
            );
            assert!(
                message.contains("Cannot parse") && message.contains(STATE_FILE),
                "{name}: a malformed file must say so, and name itself: {message}"
            );
            assert!(
                message.contains(condition),
                "{name}: this row now reports a different condition, so it no \
                 longer covers the class it was added for: {message}"
            );
        }
    }

    // The classification survives, so the message is worth reading.
    //
    // Three failures a user fixes differently must not render alike. Compared
    // with the location cut off, because the three fixtures fail at three
    // different places: comparing whole messages, every kind could collapse to
    // one string and the differing line numbers would still tell them apart.
    #[test]
    fn a_parse_failure_names_its_condition() {
        let condition = |yaml: &str| {
            let fs = filesystem_holding(yaml);
            let message = failure_of(load_deploy_state(&fs, Some(Path::new(STATE_DIR))));
            let at = message
                .find(" at line ")
                .unwrap_or_else(|| panic!("a parse failure must say where it happened: {message}"));
            message[..at].to_string()
        };

        let duplicate = condition(&duplicate_key("a/b.conf"));
        let wrong_shape = condition(&entry_is_a_scalar("a/b.conf", "scalar"));
        let unparsable = condition(&unclosed_bracket("a/b.conf", "x"));

        assert_ne!(duplicate, wrong_shape);
        assert_ne!(wrong_shape, unparsable);
        assert_ne!(duplicate, unparsable);
    }

    // The two classes that forward the library's own `&'static str`.
    //
    // Those strings are the deserializer's vocabulary, not the file's -- the field
    // name comes from this crate's own derive, and "mapping start" names a YAML
    // event. Checked here rather than taken on the type's word, which is the same
    // trust the rest of this work withholds.
    #[test]
    fn no_passed_through_text_carries_input() {
        for (yaml, expected) in [
            (entry_is_a_scalar(KEY, VALUE), "expected mapping start"),
            (entry_is_missing_a_field(KEY, VALUE), "checksum"),
        ] {
            let fs = filesystem_holding(&yaml);

            let message = failure_of(load_deploy_state(&fs, Some(Path::new(STATE_DIR))));

            assert!(
                message.contains(expected),
                "the library's own text stopped being forwarded, so this test no \
                 longer proves anything about it: {message}"
            );
            assert!(
                !message.contains(KEY) && !message.contains(VALUE),
                "forwarded library text carried the file's content: {message}"
            );
        }
    }

    // A key whose length selfie does not control must not grow the message.
    //
    // An explicit key (`? <key>`) is not subject to YAML's 1024-byte simple-key
    // limit, so it can be arbitrarily long. Nothing is forwarded, so nothing
    // needs bounding.
    #[test]
    fn a_huge_duplicate_key_does_not_grow_the_message() {
        let key = "k".repeat(2500);
        let fs = filesystem_holding(&format!("? {key}\n: 1\n? {key}\n: 2\n"));

        let message = failure_of(load_deploy_state(&fs, Some(Path::new(STATE_DIR))));

        // Control: if this fixture stops producing a duplicate-key error, the
        // huge-key path goes untested and everything below still passes.
        assert!(
            message.contains("a key is listed twice"),
            "this fixture no longer exercises the huge-key path: {message}"
        );
        // Neither assertion below is redundant, and the numbers are why. The
        // invariant message measures under 200 bytes against the 300-byte bound,
        // so a leak of about 100 bytes of the key would satisfy the length check
        // alone; the scan is what catches those. The scan in turn only fires on
        // 32 consecutive key bytes, so the length check is what catches a long
        // leak that somehow broke the run up. A fragment shorter than 32 bytes
        // slips both -- the exact residual, and the reason to keep the pair.
        assert!(
            !message.contains(&"k".repeat(32)),
            "the key reached the message: {message}"
        );
        assert!(
            message.len() < 300,
            "the message grew with the file's content: {} bytes",
            message.len()
        );
    }

    // A serialization failure is typed apart from a write failure. Nothing can
    // make a map of strings fail to serialize, so this pins the wording of the
    // one arm that can fire by handing the writer a failing filesystem.
    #[test]
    fn a_failed_write_names_the_file_in_its_own_words() {
        let mut fs = filesystem_without_the_state_file();
        fs.expect_write_file_private().returning(|_, _, _| {
            Err(FileSystemError::IoError(
                std::io::Error::other("disk full").into(),
            ))
        });
        let mut loaded = match load_deploy_state(&fs, Some(Path::new(STATE_DIR))) {
            StateLoad::Usable(loaded) => loaded,
            StateLoad::Unusable(failure) => panic!("an absent file must be usable: {failure}"),
        };

        let error = save_deploy_state(&fs, &mut WritableState(&mut loaded))
            .expect_err("the write was made to fail");

        assert!(matches!(error, StateSaveError::Write { .. }));
        let message = error.to_string();
        assert!(
            message.contains("Cannot write deploy state") && message.contains(STATE_FILE),
            "{message}"
        );
        assert!(message.contains("disk full"), "{message}");
    }

    // A state file holding one record for each target named.
    fn holding_records(targets: &[&str]) -> String {
        let mut yaml = String::from("deployed:\n");
        for target in targets {
            yaml.push_str(&format!(
                "  {target}:\n    source: s\n    checksum: c\n    deployed_at: d\n"
            ));
        }
        yaml
    }

    // Each private write the save made: how it treated the target, and the
    // content it carried.
    type Writes = std::sync::Arc<std::sync::Mutex<Vec<(IfPresent, String)>>>;

    // A state file that reads as each of `reads` in turn, the last one for good,
    // and whose private writes answer each of `placed` in turn, the last one for
    // good. A link is at the path when `linked`.
    fn racing_filesystem(
        reads: Vec<Option<String>>,
        placed: Vec<Placed>,
        linked: bool,
    ) -> (MockFileSystem, Writes) {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let mut fs = under_a_state_directory();
        fs.mock_no_irregular_files();
        let read = AtomicUsize::new(0);
        fs.expect_read_file().returning(move |_| {
            let at = read.fetch_add(1, SeqCst).min(reads.len() - 1);
            reads[at].clone().ok_or_else(|| {
                FileSystemError::IoError(
                    std::io::Error::new(std::io::ErrorKind::NotFound, "No such file").into(),
                )
            })
        });
        fs.expect_symlink_refusal().returning(move |path| {
            linked.then(|| FileSystemError::SymlinkedTarget {
                path: path.path().to_path_buf(),
                points_to: None,
            })
        });
        let writes = Writes::default();
        let log = writes.clone();
        fs.expect_write_file_private()
            .returning(move |_, data, if_present| {
                let mut log = log.lock().unwrap();
                log.push((if_present, String::from_utf8(data.to_vec()).unwrap()));
                Ok(placed[(log.len() - 1).min(placed.len() - 1)])
            });
        (fs, writes)
    }

    fn loaded_from(fs: &MockFileSystem) -> LoadedState {
        match load_deploy_state(fs, Some(Path::new(STATE_DIR))) {
            StateLoad::Usable(loaded) => *loaded,
            StateLoad::Unusable(failure) => panic!("the load failed: {failure}"),
        }
    }

    fn holding(text: &str) -> IfPresent {
        IfPresent::ReplaceIfHolding(Arc::from(text.as_bytes()))
    }

    // Another run saved between this run's load and its save: the save keeps
    // that run's record and writes over only the file it re-read.
    #[test]
    fn a_save_over_a_file_another_run_changed_keeps_both_runs_records() {
        let first = holding_records(&["/t/loaded"]);
        let theirs = holding_records(&["/t/loaded", "/t/theirs"]);
        let (fs, writes) = racing_filesystem(
            vec![Some(first.clone()), Some(theirs.clone())],
            vec![Placed::Kept, Placed::Written],
            false,
        );
        let mut loaded = loaded_from(&fs);
        loaded
            .state_mut()
            .record_deployment("/t/ours", "o", "c", None, None);

        save_deploy_state(&fs, &mut WritableState(&mut loaded)).expect("the save must succeed");

        let log = writes.lock().unwrap().clone();
        assert_eq!(log.len(), 2, "{log:?}");
        assert_eq!(log[0].0, holding(&first));
        assert_eq!(log[1].0, holding(&theirs));
        for target in ["/t/loaded", "/t/theirs", "/t/ours"] {
            assert!(log[1].1.contains(target), "{target} was lost: {}", log[1].1);
        }
        // The next save compares against what this one wrote.
        save_deploy_state(&fs, &mut WritableState(&mut loaded)).expect("the save must succeed");
        assert_eq!(writes.lock().unwrap()[2].0, holding(&log[1].1));
    }

    // Nothing was there at the load, so nothing that appears since is replaced
    // unseen.
    #[test]
    fn a_save_over_an_absent_file_keeps_one_that_appeared() {
        let theirs = holding_records(&["/t/theirs"]);
        let (fs, writes) = racing_filesystem(
            vec![None, Some(theirs.clone())],
            vec![Placed::Kept, Placed::Written],
            false,
        );
        let mut loaded = loaded_from(&fs);
        loaded
            .state_mut()
            .record_deployment("/t/ours", "o", "c", None, None);

        save_deploy_state(&fs, &mut WritableState(&mut loaded)).expect("the save must succeed");

        let log = writes.lock().unwrap().clone();
        assert_eq!(log.len(), 2, "{log:?}");
        assert_eq!(log[0].0, IfPresent::Keep);
        assert_eq!(log[1].0, holding(&theirs));
        assert!(
            log[1].1.contains("/t/theirs") && log[1].1.contains("/t/ours"),
            "{}",
            log[1].1
        );
    }

    // The private writer keeps a link rather than replace it under
    // `ReplaceIfHolding`, so a linked state file is replaced outright, with the
    // records read through the link carried across.
    #[test]
    fn a_save_over_a_linked_file_replaces_the_link() {
        let first = holding_records(&["/t/loaded"]);
        let (fs, writes) = racing_filesystem(
            vec![Some(first.clone())],
            vec![Placed::Kept, Placed::Written],
            true,
        );
        let mut loaded = loaded_from(&fs);
        loaded
            .state_mut()
            .record_deployment("/t/ours", "o", "c", None, None);

        save_deploy_state(&fs, &mut WritableState(&mut loaded)).expect("the save must succeed");

        let log = writes.lock().unwrap().clone();
        assert_eq!(log.len(), 2, "{log:?}");
        assert_eq!(log[0].0, holding(&first));
        assert_eq!(log[1].0, IfPresent::Replace);
        assert!(
            log[1].1.contains("/t/loaded") && log[1].1.contains("/t/ours"),
            "{}",
            log[1].1
        );
    }

    // A file another writer left unreadable is not written over: there is no
    // state in it to carry this run's changes onto.
    #[test]
    fn a_save_over_a_file_changed_into_garbage_writes_nothing_more() {
        let (fs, writes) = racing_filesystem(
            vec![Some(holding_records(&["/t/loaded"])), Some(String::new())],
            vec![Placed::Kept, Placed::Written],
            false,
        );
        let mut loaded = loaded_from(&fs);

        let error = save_deploy_state(&fs, &mut WritableState(&mut loaded))
            .expect_err("the file is unreadable");

        assert!(
            matches!(&error, StateSaveError::Changed(cause) if matches!(**cause, StateLoadFailure::Empty { .. })),
            "{error}"
        );
        assert_eq!(writes.lock().unwrap().len(), 1);
        let message = error.to_string();
        assert!(
            message.contains(STATE_FILE) && message.contains("Another writer changed"),
            "{message}"
        );
    }

    // A file that changes before every attempt is given up on, and left as the
    // other writer put it.
    #[test]
    fn a_save_over_a_file_that_keeps_changing_gives_up() {
        let (fs, writes) = racing_filesystem(
            vec![Some(holding_records(&["/t/loaded"]))],
            vec![Placed::Kept],
            false,
        );
        let mut loaded = loaded_from(&fs);

        let error = save_deploy_state(&fs, &mut WritableState(&mut loaded))
            .expect_err("the file never stopped changing");

        assert!(matches!(error, StateSaveError::Contended { .. }), "{error}");
        assert_eq!(writes.lock().unwrap().len(), SAVE_ATTEMPTS);
        let message = error.to_string();
        assert!(
            message.contains(STATE_FILE) && message.contains("Run the command again"),
            "{message}"
        );
    }
}
