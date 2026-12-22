//! Port for syncing package specs and dotfiles over git.

use std::future::Future;
use std::path::PathBuf;

use crate::package::event::EventStream;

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
            Self::ValidationFailed { .. } | Self::Privilege(_) => None,
        }
    }
}

impl crate::parts::Composed for SyncError {
    fn parts(&self) -> crate::parts::Parts<'_> {
        use crate::parts::Parts;

        match self {
            Self::NotARepo(outside) => outside.parts(),
            Self::GitError(error) => error.parts(),
            Self::ValidationFailed { failures } => {
                let noun = if failures.len() == 1 {
                    "package"
                } else {
                    "packages"
                };
                Parts::new().text(format!("validation failed for {} {noun}", failures.len()))
            }
            Self::Privilege(refusal) => {
                Parts::new().text(format!("{}. {}", refusal.message(), refusal.suggestion()))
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
    /// Reading the working tree's status, before a pull.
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
        Self { step, error }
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
        use crate::parts::Parts;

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

/// Options controlling how `sync push` behaves.
#[derive(Debug, Clone, Default)]
pub struct PushOptions {
    /// Create a single commit for all changes instead of per-package commits.
    pub batch: bool,
    /// Override the commit message (only meaningful with `batch = true`).
    pub message: Option<String>,
    /// Skip per-commit prompts — use generated messages as-is.
    pub auto_accept: bool,
    /// Include non-package files in a "housekeeping" commit.
    pub include_ungrouped: bool,
}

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
    /// Files to stage for this commit (relative to repo root).
    pub files: Vec<PathBuf>,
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
    /// Number of local commits already ahead of the remote.
    /// When this is > 0 and `pending_commits` is empty, the caller should
    /// still call [`SyncService::execute_push`] to push existing commits.
    pub ahead: usize,
    /// Non-fatal warnings the caller should display (e.g., ungrouped files skipped).
    pub warnings: Vec<String>,
}

/// A commit confirmed by the caller, with a potentially edited message.
///
/// Created from a [`PendingCommit`] after the caller has had a chance to
/// review and optionally edit the message.
#[derive(Debug, Clone)]
pub struct ConfirmedCommit {
    /// Files to stage for this commit (relative to repo root).
    pub files: Vec<PathBuf>,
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
    /// which names the changed files only their owner can access, then the drift check's own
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
    /// step, not a long-running operation.
    fn prepare_push(
        &self,
        options: &PushOptions,
    ) -> impl Future<Output = Result<PrepareResult, SyncError>> + Send;

    /// Stage, commit, and push the confirmed commits.
    ///
    /// Emits [`SyncCommitCreated`](crate::package::event::PackageEvent::SyncCommitCreated)
    /// for each commit, then a completion event with the push result.
    fn execute_push(
        &self,
        commits: Vec<ConfirmedCommit>,
    ) -> impl Future<Output = EventStream> + Send;

    /// Fetch and fast-forward merge from the remote.
    ///
    /// Refuses if there are staged changes (indicating an in-progress commit).
    /// Modified and untracked files are allowed — `git merge --ff-only` handles
    /// them safely (fails if they'd conflict). Emits progress events during
    /// fetch and merge, then a completion event with what changed.
    fn pull(&self) -> impl Future<Output = EventStream> + Send;
}
