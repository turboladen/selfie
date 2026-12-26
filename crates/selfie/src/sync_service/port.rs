//! Port for syncing package specs and dotfiles over git.

use std::future::Future;
use std::path::PathBuf;

use crate::git::sync_provider::{gone, not_there};
use crate::git::{PathChange, RemoteBranch};
use crate::package::{PrivateBecause, event::EventStream};
use crate::parts::{Composed as _, Message, Parts};

/// Errors from sync preparation operations.
#[derive(Debug)]
pub enum SyncError {
    /// The package directory is not inside a git repository.
    NotARepo(NotARepository),

    /// A git operation failed during preparation.
    GitError(crate::git::GitSyncError),

    /// One or more changed package files failed validation.
    ValidationFailed {
        /// Per-file validation failures with structured details.
        failures: Vec<PackageValidationFailure>,
    },

    /// The process reached root through `sudo`.
    ///
    /// Committing and pushing as root leaves root-owned objects, refs and index
    /// entries inside a repository the user owns, which the next ordinary `git`
    /// fails on. Deploy state written as root is replaced by the next successful
    /// run, because it comes from a user-owned temporary file; git objects are
    /// not, so this does not self-heal.
    Privilege(crate::privilege::SudoRefusal),

    /// The commit message given in [`PushMode::Batch`] is blank, as
    /// [`is_blank_message`] decides.
    BlankMessage,

    /// A commit message was given in [`PushMode::Batch`] with nothing to commit
    /// while earlier commits wait to be pushed, so the push would go ahead
    /// without the message. [`PushOptions::push_waiting`] allows that push.
    UnusedMessage {
        /// Local commits already ahead of the remote, at least one, which a
        /// push given no message pushes. `None` when they cannot be counted.
        ahead: Option<usize>,
        /// What the refused push had to say, such as which changed files no
        /// package owns.
        warnings: Vec<PushWarning>,
    },
}

crate::parts::display_from_parts!(error SyncError);

impl SyncError {
    /// The label of the git error this is, such as `"not_a_repo"`, which a
    /// failed git step's [`GitSyncError::kind`](crate::git::GitSyncError::kind)
    /// shares. `None` for a refusal that is not git's.
    #[must_use]
    pub fn kind(&self) -> Option<&'static str> {
        match self {
            // The same condition `GitSyncError::NotARepo` names, so its label is
            // taken from there rather than written twice. Only the variant is
            // read, so the path is left empty.
            Self::NotARepo(_) => Some(
                crate::git::GitSyncError::NotARepo {
                    path: PathBuf::new(),
                }
                .kind(),
            ),
            Self::GitError(error) => Some(error.kind()),
            Self::ValidationFailed { .. }
            | Self::Privilege(_)
            | Self::BlankMessage
            | Self::UnusedMessage { .. } => None,
        }
    }
}

impl crate::parts::Composed for SyncError {
    fn parts(&self) -> crate::parts::Parts<'_> {
        match self {
            Self::NotARepo(outside) => outside.parts(),
            Self::GitError(error) => error.parts(),
            Self::ValidationFailed { failures } => {
                let noun = if failures.len() == 1 {
                    "package"
                } else {
                    "packages"
                };
                Parts::new()
                    .text("validation failed for ")
                    .word(failures.len())
                    .text(" ")
                    .text(noun)
            }
            Self::Privilege(refusal) => Parts::new()
                .text(refusal.message())
                .text(". ")
                .text(refusal.suggestion()),
            Self::BlankMessage => Parts::new().text(BLANK_COMMIT_MESSAGE),
            Self::UnusedMessage { ahead, .. } => {
                let refused = "No commit can take the message given: there is nothing to commit";
                let refused = Parts::new().text(refused);
                match ahead {
                    Some(1) => refused.text(
                        ". 1 commit is already made and waiting; a push without a message pushes \
                         it",
                    ),
                    Some(n) => refused.text(". ").word(n).text(
                        " commits are already made and waiting; a push without a message pushes \
                         them",
                    ),
                    None => refused.text(
                        ". Commits already made cannot be counted; a push without a message \
                         pushes any that are waiting",
                    ),
                }
            }
        }
    }
}

/// The git step of a sync command that failed or refused, and git's error.
///
/// Its sentence frames the error with the step, such as "Fetch failed: ",
/// and names the error's paths and git's text as parts. A refusal, such as a
/// pull that found staged changes, is its own sentence with no frame.
#[derive(Debug, Clone)]
pub struct GitFailure {
    step: GitStep,
    error: crate::git::GitSyncError,
    commits_kept: usize,
}

/// A git step a sync command runs.
///
/// [`label`](Self::label) is its label, the variant's name in snake_case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr, strum::VariantNames)]
#[strum(serialize_all = "snake_case")]
pub enum GitStep {
    /// Finding the repository that holds the package directory.
    Discover,
    /// Reading the working tree's status, for `sync status`.
    Status,
    /// Reading the working tree's status, before a pull or a push changes anything.
    CheckStatus,
    /// Staging a commit's files.
    Stage,
    /// Creating a commit.
    Commit,
    /// Pushing the commits.
    Push,
    /// Fetching from the remote.
    Fetch,
    /// Fast-forwarding to the remote branch.
    FastForward,
}

impl GitStep {
    /// The label for this step, such as `"push"`.
    #[must_use]
    pub fn label(self) -> &'static str {
        self.into()
    }
}

impl GitFailure {
    /// `error`, which `step` failed or refused with.
    #[must_use]
    pub fn at(step: GitStep, error: crate::git::GitSyncError) -> Self {
        Self {
            step,
            error,
            commits_kept: 0,
        }
    }

    /// The same failure, of a push that made `count` commits before it and did not
    /// push them.
    #[must_use]
    pub fn after_commits(self, count: usize) -> Self {
        Self {
            commits_kept: count,
            ..self
        }
    }

    /// The step that failed, or that found what a refusal refuses.
    #[must_use]
    pub fn step(&self) -> GitStep {
        self.step
    }

    /// Git's error.
    #[must_use]
    pub fn error(&self) -> &crate::git::GitSyncError {
        &self.error
    }
}

crate::parts::display_from_parts!(GitFailure);

impl crate::parts::Composed for GitFailure {
    fn parts(&self) -> crate::parts::Parts<'_> {
        let parts = self.of_the_step();
        match self.commits_kept {
            0 => parts,
            1 => parts.text(". The commit made before it is in your repository and was not pushed"),
            count => parts
                .text(". The ")
                .word(count)
                .text(" commits made before it are in your repository and were not pushed"),
        }
    }
}

impl GitFailure {
    /// What failed, without what the push did before it.
    fn of_the_step(&self) -> crate::parts::Parts<'_> {
        use crate::parts::{Composed as _, Parts};

        // A refusal is not a step that failed: the step ran and found something
        // to refuse, so the refusal reads as its own sentence, with no frame.
        if self.error.is_refusal() {
            return self.error.parts();
        }
        let frame = match self.step {
            // A failed push keeps the commits made before it, and says so.
            GitStep::Push => {
                return Parts::new()
                    .text("Push failed: ")
                    .append(self.error.parts())
                    .text(". Your commits are preserved locally.");
            }
            GitStep::Discover => "Failed to discover repository: ",
            GitStep::Status => "Failed to get repo status: ",
            GitStep::CheckStatus => "Failed to check repo status: ",
            GitStep::Stage => "Failed to stage files: ",
            GitStep::Commit => "Failed to commit: ",
            GitStep::Fetch => "Fetch failed: ",
            GitStep::FastForward => "Fast-forward failed: ",
        };
        Parts::new().text(frame).append(self.error.parts())
    }
}

/// A directory that is not inside a git repository.
#[derive(Debug, Clone)]
pub struct NotARepository {
    /// The directory, which no git repository contains.
    pub path: PathBuf,
}

crate::parts::display_from_parts!(NotARepository);

impl crate::parts::Composed for NotARepository {
    fn parts(&self) -> crate::parts::Parts<'_> {
        crate::git::sync_provider::not_a_repository(&self.path)
    }
}

/// A single package file that failed validation during sync push.
#[derive(Debug, Clone)]
pub struct PackageValidationFailure {
    /// Path to the package file relative to the repository root (e.g.,
    /// `packages/topgrade.yml`). Each file has one failure, spelled as its
    /// directory lists it when the listed file is identified, and as git names
    /// it otherwise.
    pub path: PathBuf,
    /// Structured validation issues found in this file.
    pub issues: Vec<PackageValidationIssue>,
}

/// A single validation issue within a package file.
#[derive(Debug, Clone)]
pub struct PackageValidationIssue {
    /// How bad it is: an error or a warning. A push never reports a notice.
    pub level: crate::validation::ValidationLevel,
    /// What kind of problem it is.
    pub category: PushIssueCategory,
    /// The YAML field path affected (e.g., `"environments.test-env.install"`).
    pub field: String,
    /// What the issue says, as parts a consumer can show by kind.
    pub message: crate::validation::IssueMessage,
    /// Where in the file the issue is, or `None` for one that does not map to a
    /// position.
    pub location: Option<crate::yaml::SourceLocation>,
    /// How to fix it, when the issue says.
    pub suggestion: Option<String>,
}

/// What kind of problem keeps a changed spec from being pushed.
///
/// [`Display`](std::fmt::Display) words it for a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushIssueCategory {
    /// An issue `selfie spec validate` reports.
    Validation(crate::validation::ValidationErrorCategory),
    /// Several spec files in one directory claim one name.
    NameCollision,
    /// The spec file could not be read.
    FileError,
    /// The spec file is not valid YAML for a package.
    ParseError,
    /// `selfie apply` would refuse the package.
    ApplyRefusal,
}

impl std::fmt::Display for PushIssueCategory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Validation(category) => write!(f, "{category}"),
            Self::NameCollision => f.write_str("name collision"),
            Self::FileError => f.write_str("file error"),
            Self::ParseError => f.write_str("parse error"),
            Self::ApplyRefusal => f.write_str("apply refusal"),
        }
    }
}

/// Whether a commit `message` says nothing: it is empty or only whitespace.
#[must_use]
pub fn is_blank_message(message: &str) -> bool {
    // Narrower than the CLI prompt's rule, which also counts characters that
    // show as nothing, such as a zero-width space. That set lives in
    // selfie-escape, which this crate does not depend on.
    message.trim().is_empty()
}

/// The refusal for a commit message [`is_blank_message`] calls blank.
pub const BLANK_COMMIT_MESSAGE: &str = "The commit message given is blank: it is empty or only \
     whitespace. Give a message that says what changed";

/// Options controlling how `sync push` behaves.
#[derive(Debug, Clone, Default)]
pub struct PushOptions {
    /// How the changes are divided into commits.
    pub mode: PushMode,
    /// Also commit the changed files no package owns: in a "housekeeping" commit
    /// of their own, or in the one commit of [`PushMode::Batch`]. Without it they
    /// are left out, and a [`PushWarning::LeftOut`] says so.
    pub include_ungrouped: bool,
    /// Push the commits already waiting when [`PushMode::Batch`] gives a message
    /// and there is nothing to commit, warning that the message was not used,
    /// instead of refusing with [`SyncError::UnusedMessage`]. It changes no other
    /// push.
    pub push_waiting: bool,
}

/// How a push divides the changes into commits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum PushMode {
    /// One commit per package, each with a generated message.
    #[default]
    PerPackage,
    /// A single commit for every change the push commits.
    Batch {
        /// The commit's message, or `None` for a generated one. A blank one is
        /// refused, and so is one given with nothing to commit while earlier
        /// commits wait to be pushed, unless [`PushOptions::push_waiting`] is
        /// set.
        message: Option<String>,
    },
}

/// What [`SyncService::prepare_push`] calls with the current branch's name before
/// it asks the remote about it.
// A name for the type, because mockall refuses a parameter spelled `dyn Fn`.
pub type BeforeAsking = dyn Fn(&str) + Send + Sync;

/// A proposed commit generated by [`SyncService::prepare_push`].
///
/// Each pending commit groups related files (typically belonging to one package)
/// with a generated conventional commit message. The caller can inspect, edit,
/// or skip individual commits before passing them to [`SyncService::execute_push`].
#[derive(Debug, Clone)]
pub struct PendingCommit {
    /// Package name, or `"housekeeping"` for ungrouped files.
    pub name: String,
    /// Generated conventional commit message.
    pub message: String,
    /// The files this commit records, relative to the repository root, and what it
    /// does to each.
    pub files: Vec<PathChange>,
}

/// Result of [`SyncService::prepare_push`].
///
/// Contains proposed commits for new changes, plus metadata about the
/// current branch state (e.g., how many commits are already ahead of the
/// remote). This allows callers to distinguish "nothing at all" from
/// "no new commits but existing commits need pushing."
#[derive(Debug, Clone)]
pub struct PrepareResult {
    /// Proposed commits for uncommitted changes.
    pub pending_commits: Vec<PendingCommit>,
    /// Number of local commits that the branch a push goes to lacks, or `None`
    /// when they cannot be counted. Unless this is `Some(0)`, a caller with no `pending_commits`
    /// should still call [`SyncService::execute_push`] to push existing commits.
    pub ahead: Option<usize>,
    /// Non-fatal warnings the caller should display.
    pub warnings: Vec<PushWarning>,
}

impl PrepareResult {
    /// Whether the push leaves changed paths uncommitted, so that the repository is
    /// not clean even when there is nothing to push.
    #[must_use]
    pub fn leaves_files_out(&self) -> bool {
        self.warnings
            .iter()
            .any(|warning| matches!(warning, PushWarning::LeftOut(_)))
    }
}

/// Changed paths a push does not commit, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftOut {
    pub reason: LeftOutReason,
    /// The paths, at least one, relative to the repository root.
    pub paths: Vec<PathBuf>,
}

impl LeftOut {
    /// The first of the paths, few enough to show. [`paths`](Self::paths) can hold
    /// every file of a home directory.
    #[must_use]
    pub fn shown(&self) -> &[PathBuf] {
        const MOST: usize = 20;
        &self.paths[..self.paths.len().min(MOST)]
    }

    /// How many paths [`shown`](Self::shown) lacks.
    #[must_use]
    pub fn not_shown(&self) -> usize {
        self.paths.len() - self.shown().len()
    }

    /// The reason as a sentence that counts the paths and names none.
    fn sentence(&self) -> Parts<'static> {
        let count = self.paths.len();
        let (them, each) = if count == 1 {
            ("it", "it")
        } else {
            ("them", "each")
        };
        let not_committed = Parts::new()
            .word(count)
            .text(" ")
            .text(crate::pluralize(
                count,
                "changed path is",
                "changed paths are",
            ))
            .text(" not committed, because ");
        match self.reason {
            LeftOutReason::NoPackage => not_committed
                .text("no package owns ")
                .text(them)
                .text(". Use --include-ungrouped to commit ")
                .text(them),
            LeftOutReason::ReplacesUnowned => not_committed
                .text(each)
                .text(
                    " takes the place of a deleted one that no package owns. Use \
                     --include-ungrouped to commit ",
                )
                .text(crate::pluralize(count, "both", "them together")),
            LeftOutReason::NestedRepository => not_committed
                .text(each)
                .text(" is a git repository of its own. Add ")
                .text(them)
                .text(" to .gitignore, or add ")
                .text(each)
                .text(" as a submodule and commit that with git"),
            LeftOutReason::RemovedFromIndex => not_committed
                .text(each)
                .text(" was removed from git's index and is still on disk. Run 'git add' on ")
                .text(them)
                .text(" to keep ")
                .text(them)
                .text(" in the repository, or add ")
                .text(them)
                .text(" to .gitignore to stop tracking ")
                .text(them),
            LeftOutReason::MatchesLastCommit => not_committed
                .text("on disk ")
                .text(crate::pluralize(count, "it matches", "they match"))
                .text(
                    " the last commit. Only what is staged differs: commit that with git, or \
                     drop it by running 'git restore --staged' on ",
                )
                .text(them),
        }
    }
}

/// Why a push does not commit a changed path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum LeftOutReason {
    /// No package owns it, and [`PushOptions::include_ungrouped`] is off.
    NoPackage,
    /// A package owns it, but it takes the place of a deleted path that no package
    /// owns, and [`PushOptions::include_ungrouped`] is off. The deletion is left out
    /// as [`NoPackage`](Self::NoPackage), and the two are committed together.
    ReplacesUnowned,
    /// It is a git repository of its own, which a commit would record as an empty
    /// pointer. No option includes it.
    NestedRepository,
    /// It was removed from git's index and is still on disk, not ignored, so committing
    /// it could send a file the user means to stop tracking. No option includes it.
    RemovedFromIndex,
    /// On disk it is what the last commit has, and only what is staged differs. No
    /// option includes it.
    MatchesLastCommit,
}

/// Something a prepared push has to say to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushWarning {
    /// Changed paths the push does not commit.
    LeftOut(LeftOut),
    /// Staged files that are on disk no more and in no commit, which leave git's index
    /// because a commit puts a directory in a file's place, or a file in a directory's.
    DroppedFromIndex {
        /// The files, at least one, relative to the repository root.
        files: Vec<PathBuf>,
    },
    /// Files in the proposed commits that private entries copy.
    Private {
        /// The files, at least one, relative to the repository root.
        files: Vec<PathBuf>,
        /// What makes them private.
        because: PrivateBecause,
    },
    /// Specs selfie could not read in full, so [`Private`](Self::Private) may be missing some of
    /// the files.
    UnreadSpecs(UnreadSpecs),
    /// The upstream is gone from the remote, and pushing makes it again.
    CreatesUpstream {
        /// The local branch.
        branch: String,
        /// The remote it tracks.
        remote: String,
        /// The branch of `remote` it tracks.
        remote_branch: String,
    },
    /// The push goes to another branch than the upstream, one with no copy here,
    /// and makes it unless the remote has it.
    CreatesBranch {
        /// The local branch.
        branch: String,
        to: RemoteBranch,
    },
    /// The commit message given, which [`PushOptions::push_waiting`] let the push
    /// go ahead without.
    UnusedMessage,
}

/// What becomes of a prepared push, which decides how its warnings read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushFate {
    /// The caller goes on to commit, or to ask about the commits.
    GoingAhead,
    /// The caller refuses the push, so nothing is committed.
    Refused,
}

/// A changed file that a private entry of some spec copies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivateFile {
    /// The file, relative to the repository root.
    pub path: PathBuf,
    /// What makes it private.
    pub because: PrivateBecause,
}

/// Specs that did not load, or that hold keys selfie does not know outside their entries,
/// so which of the changed files below them are private is unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadSpecs(Vec<PathBuf>);

impl UnreadSpecs {
    /// `specs`, relative to the repository root, or `None` when there are none.
    #[must_use]
    pub fn of(specs: Vec<PathBuf>) -> Option<Self> {
        (!specs.is_empty()).then_some(Self(specs))
    }

    /// The specs, at least one, relative to the repository root.
    #[must_use]
    pub fn specs(&self) -> &[PathBuf] {
        &self.0
    }

    /// What the user is told of them.
    #[must_use]
    pub fn sentence(&self) -> Message {
        self.parts().into()
    }

    fn parts(&self) -> Parts<'_> {
        let specs = crate::pluralize(self.0.len(), "the spec", "the specs");
        let below = crate::pluralize(self.0.len(), "its directory", "their directories");
        Parts::new()
            .text("Could not read all of ")
            .text(specs)
            .text(" ")
            .append(quoted(&self.0))
            .text(", so selfie cannot tell whether the changed files below ")
            .text(below)
            .text(" are private.")
    }
}

// The paths as a sentence lists them.
fn quoted(paths: &[PathBuf]) -> Parts<'_> {
    Parts::joined(paths, ", ", |path| {
        Parts::new().text("'").path(path.as_path()).text("'")
    })
}

impl PushWarning {
    /// The warning as sentences for the user, true of a push with this `fate`.
    #[must_use]
    pub fn sentence(&self, fate: PushFate) -> Message {
        match self {
            Self::LeftOut(left_out) => left_out.sentence(),
            Self::CreatesUpstream {
                branch,
                remote,
                remote_branch,
            } => gone(branch, remote, remote_branch).text(match fate {
                PushFate::GoingAhead => ", so this push creates it",
                PushFate::Refused => ", so a push would create it",
            }),
            Self::CreatesBranch { branch, to } => not_there(branch, to).text(match fate {
                PushFate::GoingAhead => {
                    ", so this push creates it unless the remote already has it"
                }
                PushFate::Refused => ", so a push would create it unless the remote already has it",
            }),
            Self::UnusedMessage => Parts::new().text(
                "The commit message given was not used: there is nothing to commit, so only \
                 commits already made are pushed",
            ),
            Self::UnreadSpecs(specs) => specs.parts(),
            Self::DroppedFromIndex { files } => {
                let drops = match fate {
                    PushFate::GoingAhead => "This push drops",
                    PushFate::Refused => "A push would drop",
                };
                let (what, whose, they) = if files.len() == 1 {
                    ("the staged file", "its", "It is")
                } else {
                    ("staged files", "their", "They are")
                };
                Parts::new()
                    .text(drops).text(" ").text(what).text(" ")
                    .append(quoted(files))
                    .text(" from git's index, because what it commits takes ").text(whose).text(" place: git cannot hold a file and a directory of the same name. ").text(they).text(" neither on disk nor in a commit.")
            }
            Self::Private { files, because } => {
                let commits = match fate {
                    PushFate::GoingAhead => "This push commits",
                    PushFate::Refused => "A push would commit",
                };
                let what = crate::pluralize(files.len(), "the file", "files");
                let of = Parts::new().text(commits).text(" ").text(what).text(" ");
                let of = match because {
                    PrivateBecause::OwnerOnlyMode | PrivateBecause::RunsCommands => {
                        of.text("of a private entry")
                    }
                    PrivateBecause::OwnerOnlyOnDisk => {
                        of.text("of an entry with no `mode`, taken for private because only you can access the file or its target")
                    }
                    PrivateBecause::Refused(reason) => of
                        .text("of an entry selfie refuses, so taken for private (")
                        .append(reason.parts())
                        .text(")"),
                };
                of.text(": ").append(quoted(files)).text(
                    ". Anyone who can read the remote can read what it pushes, so keep a file \
                     that holds a secret out of the repository.",
                )
            }
        }
        .into()
    }
}

/// A commit confirmed by the caller, with a potentially edited message.
///
/// Created from a [`PendingCommit`] after the caller has had a chance to
/// review and optionally edit the message.
#[derive(Debug, Clone)]
pub struct ConfirmedCommit {
    /// The files to stage for this commit, as [`PendingCommit::files`] gave them.
    pub files: Vec<PathChange>,
    /// Final commit message (may have been edited by the user).
    pub message: String,
}

/// Port for the sync workflow — status, push and pull — so the CLI and MCP
/// server can drive it without knowing about git.
///
/// Push is two-phase on purpose: [`prepare_push`](Self::prepare_push) returns
/// proposed commits without touching git state, and
/// [`execute_push`](Self::execute_push) performs them, so a caller can ask the
/// user to confirm in between.
#[cfg_attr(any(test, feature = "with_mocks"), mockall::automock)]
pub trait SyncService: Send + Sync {
    /// Get combined repo status and dotfile drift summary.
    ///
    /// Emits [`SyncRepoStatus`](crate::package::event::PackageEvent::SyncRepoStatus),
    /// which names the changed files that private entries copy, then the drift check's own
    /// [`Warning`](crate::package::event::PackageEvent::Warning),
    /// [`ComposedWarning`](crate::package::event::PackageEvent::ComposedWarning),
    /// [`PackagesRefused`](crate::package::event::PackageEvent::PackagesRefused),
    /// [`DotfileRefused`](crate::package::event::PackageEvent::DotfileRefused)
    /// and [`SpecSkipped`](crate::package::event::PackageEvent::SpecSkipped)
    /// events in the order the drift check reported them, then
    /// [`SyncDriftSummary`](crate::package::event::PackageEvent::SyncDriftSummary),
    /// then completes.
    fn status(&self) -> impl Future<Output = EventStream> + Send;

    /// Analyze uncommitted changes and generate per-package commit proposals.
    ///
    /// This is a **non-mutating query** — no git state is changed. Returns a
    /// [`PrepareResult`] containing proposed commits and branch state metadata.
    ///
    /// Errors are returned directly (not as events) because this is a preparation
    /// step, not a long-running operation. A push with nowhere to go, from a
    /// detached HEAD or with no remote, is one, whether or not there is anything
    /// to push.
    ///
    /// With changes to commit on a branch that has no upstream, or that is pushed
    /// to a branch with no copy here, this asks git whether it would push the
    /// branch, which contacts the remote, and git's refusal is an error. `before_asking` is called with the branch's name just
    /// before that, and not otherwise, so a caller can say why git may ask for a
    /// key or a credential.
    ///
    /// # Errors
    ///
    /// [`SyncError::BlankMessage`] for a blank [`PushMode::Batch`] message,
    /// [`SyncError::UnusedMessage`] for one given with nothing to commit while
    /// earlier commits wait and [`PushOptions::push_waiting`] is not set, and
    /// otherwise the [`SyncError`] naming what kept the push from being prepared.
    fn prepare_push(
        &self,
        options: &PushOptions,
        before_asking: &BeforeAsking,
    ) -> impl Future<Output = Result<PrepareResult, SyncError>> + Send;

    /// Stage, commit, and push the confirmed commits.
    ///
    /// Emits [`SyncCommitCreated`](crate::package::event::PackageEvent::SyncCommitCreated)
    /// for each commit, then a completion event with the push result. Refuses
    /// before the first commit when the push has nowhere to go. Whether git would
    /// push a branch with no upstream is asked by [`prepare_push`](Self::prepare_push)
    /// alone: a commit made here stays when git then refuses the push.
    ///
    /// When any commit's message is blank, the operation fails and nothing is
    /// staged, committed or pushed.
    fn execute_push(
        &self,
        commits: Vec<ConfirmedCommit>,
    ) -> impl Future<Output = EventStream> + Send;

    /// Fetch and fast-forward merge from the remote.
    ///
    /// Refuses if there are staged changes (indicating an in-progress commit),
    /// if the current branch has no upstream, and if the fetch finds the
    /// upstream gone from the remote.
    /// Modified, untracked and ignored files are allowed, unless the merge brings
    /// in a change to one of them: then the pull fails and changes no file. Emits
    /// progress events during fetch and merge, then a completion event with what
    /// changed.
    fn pull(&self) -> impl Future<Output = EventStream> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parts::Part;

    fn left_out(reason: LeftOutReason, count: usize) -> LeftOut {
        LeftOut {
            reason,
            paths: (0..count).map(|n| PathBuf::from(n.to_string())).collect(),
        }
    }

    // The sentence stays short however many paths there are.
    #[test]
    fn paths_left_out_are_counted_with_what_to_do_about_them() {
        for (reason, count, says) in [
            (
                LeftOutReason::NoPackage,
                1,
                "1 changed path is not committed, because no package owns it. Use \
                 --include-ungrouped to commit it",
            ),
            (
                LeftOutReason::NoPackage,
                3000,
                "3000 changed paths are not committed, because no package owns them. Use \
                 --include-ungrouped to commit them",
            ),
            (
                LeftOutReason::ReplacesUnowned,
                1,
                "1 changed path is not committed, because it takes the place of a deleted one that \
                 no package owns. Use --include-ungrouped to commit both",
            ),
            (
                LeftOutReason::ReplacesUnowned,
                2,
                "2 changed paths are not committed, because each takes the place of a deleted one \
                 that no package owns. Use --include-ungrouped to commit them together",
            ),
            (
                LeftOutReason::NestedRepository,
                1,
                "1 changed path is not committed, because it is a git repository of its own. Add \
                 it to .gitignore, or add it as a submodule and commit that with git",
            ),
            (
                LeftOutReason::NestedRepository,
                2,
                "2 changed paths are not committed, because each is a git repository of its own. \
                 Add them to .gitignore, or add each as a submodule and commit that with git",
            ),
            (
                LeftOutReason::RemovedFromIndex,
                1,
                "1 changed path is not committed, because it was removed from git's index and is \
                 still on disk. Run 'git add' on it to keep it in the repository, or add it to \
                 .gitignore to stop tracking it",
            ),
            (
                LeftOutReason::RemovedFromIndex,
                2,
                "2 changed paths are not committed, because each was removed from git's index and \
                 is still on disk. Run 'git add' on them to keep them in the repository, or add \
                 them to .gitignore to stop tracking them",
            ),
            (
                LeftOutReason::MatchesLastCommit,
                1,
                "1 changed path is not committed, because on disk it matches the last commit. \
                 Only what is staged differs: commit that with git, or drop it by running 'git restore \
                 --staged' on it",
            ),
            (
                LeftOutReason::MatchesLastCommit,
                2,
                "2 changed paths are not committed, because on disk they match the last commit. \
                 Only what is staged differs: commit that with git, or drop it by running 'git restore \
                 --staged' on them",
            ),
        ] {
            let warning = PushWarning::LeftOut(left_out(reason, count));
            for fate in [PushFate::GoingAhead, PushFate::Refused] {
                assert_eq!(warning.sentence(fate).to_string(), says);
            }
        }
    }

    #[test]
    fn at_most_twenty_paths_left_out_are_shown() {
        for (count, shown, not_shown) in [(1, 1, 0), (20, 20, 0), (21, 20, 1), (3000, 20, 2980)] {
            let left_out = left_out(LeftOutReason::NoPackage, count);
            assert_eq!(left_out.shown(), &left_out.paths[..shown], "{count}");
            assert_eq!(left_out.not_shown(), not_shown, "{count}");
        }
    }

    // A caller escapes a name or a path for display, so each has to reach it as
    // a part of its own.
    #[test]
    fn a_push_warning_follows_the_pushs_fate_and_keeps_names_and_paths_apart() {
        let creates = PushWarning::CreatesUpstream {
            branch: "l".to_string(),
            remote: "o".to_string(),
            remote_branch: "r".to_string(),
        };
        let elsewhere = PushWarning::CreatesBranch {
            branch: "l".to_string(),
            to: RemoteBranch::new("o".to_string(), "refs/heads/r"),
        };
        let goes = "A push of branch 'l' goes to 'r' on remote 'o', which has no copy here";
        let of_files = |because| PushWarning::Private {
            files: vec![PathBuf::from("a"), PathBuf::from("b")],
            because,
        };
        let private = of_files(PrivateBecause::OwnerOnlyMode);
        let on_disk = of_files(PrivateBecause::OwnerOnlyOnDisk);
        let why = "'mode' is a number without quotes, which YAML does not read as octal digits";
        let refused = of_files(PrivateBecause::Refused(Message::of(
            &crate::fs::InvalidMode::Number,
        )));
        let unread = PushWarning::UnreadSpecs(UnreadSpecs(vec!["a.yml".into(), "b.yml".into()]));
        let gone = "Branch 'l' tracks 'r' on remote 'o', which was not there at the last fetch";
        let read = "Anyone who can read the remote can read what it pushes, so keep a file that \
                    holds a secret out of the repository.";
        let dropped = PushWarning::DroppedFromIndex {
            files: vec!["a".into(), "b".into()],
        };
        for (warning, fate, says) in [
            (
                &dropped,
                PushFate::Refused,
                "A push would drop staged files 'a', 'b' from git's index, because what it commits \
                 takes their place: git cannot hold a file and a directory of the same name. They \
                 are neither on disk nor in a commit."
                    .to_string(),
            ),
            (
                &creates,
                PushFate::GoingAhead,
                format!("{gone}, so this push creates it"),
            ),
            (
                &creates,
                PushFate::Refused,
                format!("{gone}, so a push would create it"),
            ),
            (
                &elsewhere,
                PushFate::GoingAhead,
                format!("{goes}, so this push creates it unless the remote already has it"),
            ),
            (
                &elsewhere,
                PushFate::Refused,
                format!("{goes}, so a push would create it unless the remote already has it"),
            ),
            (
                &private,
                PushFate::GoingAhead,
                format!("This push commits files of a private entry: 'a', 'b'. {read}"),
            ),
            (
                &private,
                PushFate::Refused,
                format!("A push would commit files of a private entry: 'a', 'b'. {read}"),
            ),
            (
                &on_disk,
                PushFate::GoingAhead,
                format!(
                    "This push commits files of an entry with no `mode`, taken \
                     for private because only you can access the file or its target: 'a', 'b'. {read}"
                ),
            ),
            (
                &refused,
                PushFate::GoingAhead,
                format!(
                    "This push commits files of an entry selfie refuses, so taken for private \
                     ({why}): 'a', 'b'. {read}"
                ),
            ),
            (
                &unread,
                PushFate::GoingAhead,
                "Could not read all of the specs 'a.yml', 'b.yml', so selfie cannot tell whether \
                 the changed files below their directories are private."
                    .to_string(),
            ),
        ] {
            assert_eq!(warning.sentence(fate).to_string(), says);
        }

        let kept_apart = |warning: &PushWarning| {
            (&warning.sentence(PushFate::Refused).parts())
                .into_iter()
                .filter(|part| matches!(part, Part::Name(_) | Part::Path(_)))
                .count()
        };
        for (warning, count) in [
            (&creates, 3),
            (&dropped, 2),
            (&private, 2),
            (&refused, 2),
            (&unread, 2),
        ] {
            assert_eq!(kept_apart(warning), count);
        }
    }
}
