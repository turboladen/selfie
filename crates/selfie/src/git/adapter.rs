//! gix-based implementation of [`GitStatusProvider`] and [`GitSyncProvider`].
//!
//! Uses the `gix` crate for local git operations (discover, status, HEAD,
//! commit) and shells out to the `git` binary for:
//! - **Network operations** (push, fetch) — to leverage the user's existing
//!   SSH agent and credential helpers, which gix's transport layer doesn't
//!   automatically integrate with.
//! - **Fast-forward merge** — because it updates both the ref and the working
//!   tree, requiring checkout logic (`gix-worktree-state`) we don't pull in.
//! - **Staging** (`git add`), which runs the user's filters.
//! - **Commit counts and changed files** — the answers have to be the ones git
//!   gives under the user's settings.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::{Seek, Write},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use super::status_provider::{
    GitDirectoryStatus, GitFileStatus, GitStatusError, GitStatusProvider,
};
use super::sync_provider::{
    ChangeType, ChangedFile, CommitId, FastForwardResult, Fetched, GitSyncError, GitSyncProvider,
    InProgressOperation, MergeCommitStrategy, MissingUpstream, PathChange, PushDestination,
    PushRefusal, PushTarget, RemoteBranch, RepoInfo, RepoStatus, UncountedUpstream, Unrecordable,
    Upstream, UpstreamRemedy, Waiting,
};
use crate::commands::BoundedText;

/// Git adapter backed by the `gix` crate (local ops) and `git` CLI (network ops).
///
/// [`GixGitAdapter::default`] reads git configuration as `git` itself does:
/// the repository's, the user's global file and the system file.
#[derive(Debug, Clone, Default)]
pub struct GixGitAdapter {
    scope: ConfigScope,
}

impl GixGitAdapter {
    /// An adapter whose git reads only each repository's own configuration and
    /// none of its caller's environment. No developer's hooks, includes,
    /// excludes, attributes, identity, templates or signing key reach a test
    /// repository, and nothing an outer git exports points it elsewhere.
    ///
    /// For tests only. A user's run must read their configuration, so code
    /// outside tests uses [`GixGitAdapter::default`].
    #[doc(hidden)]
    #[must_use]
    pub fn isolated() -> Self {
        Self {
            scope: ConfigScope::Isolated,
        }
    }
}

// A scope names which git configuration the adapter's git and gix read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ConfigScope {
    // Git reads the repository's, the global and the system configuration.
    #[default]
    User,
    // Git reads the repository's configuration and nothing else.
    Isolated,
}

impl ConfigScope {
    // Have `git` read the configuration this scope names, in the repository its
    // directory is in.
    fn apply(self, git: &mut Command) {
        match self {
            Self::User => {
                for variable in REPOSITORY_VARIABLES {
                    git.env_remove(variable);
                }
            }
            Self::Isolated => isolated_environment(git),
        }
    }
}

// The variables that point git at a repository, or at another index, working
// tree or object store than the repository's own. A git hook runs its programs
// with some of them set, naming the hook's repository. Selfie's repository is
// the one its directories are in, so no git it runs may follow them, and
// `user_options` has gix ignore them too: staging in one index and committing
// from another records the named files as removed.
//
// They are what `git rev-parse --local-env-vars` lists, which git itself clears
// before it runs in another repository, without the `GIT_CONFIG*` ones. Those
// carry the user's settings, such as a credential helper given with `-c`.
const REPOSITORY_VARIABLES: [&str; 12] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

// The one recipe for an isolated git: start from an empty environment, so
// nothing the caller exports reaches git (an outer git's `GIT_DIR` or `-c`
// settings, `GIT_AUTHOR_*`, `GIT_TEMPLATE_DIR`, `EMAIL`), then add back only
// what git needs. A `HOME` and `XDG_CONFIG_HOME` of /dev/null hold no config,
// ignore or attributes file, and git 2.50 reads them as absent without a
// warning. An empty `GIT_TEMPLATE_DIR` copies no templates, also silently;
// /dev/null would warn. The identity is fixed, since no config supplies one.
fn isolated_environment(git: &mut Command) {
    git.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        git.env("PATH", path);
    }
    git.env("HOME", "/dev/null")
        .env("XDG_CONFIG_HOME", "/dev/null")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TEMPLATE_DIR", "")
        .env("GIT_AUTHOR_NAME", "selfie-test")
        .env("GIT_AUTHOR_EMAIL", "selfie-test@example.invalid")
        .env("GIT_COMMITTER_NAME", "selfie-test")
        .env("GIT_COMMITTER_EMAIL", "selfie-test@example.invalid")
        .env("GIT_TERMINAL_PROMPT", "0");
}

/// Give `git` the environment [`GixGitAdapter::isolated`] runs its git in:
/// empty apart from `PATH`, a fixed identity and settings that turn off every
/// global, system and template source.
///
/// For tests only, as [`GixGitAdapter::isolated`] is.
#[doc(hidden)]
pub fn isolate_git_config(git: &mut Command) {
    ConfigScope::Isolated.apply(git);
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// Open a `gix` repo from a path, mapping errors to `GitSyncError`.
///
/// Distinguishes "not a git repository" from real I/O or corruption errors,
/// matching the error discrimination in `GitStatusProvider::status_for_directory`.
fn open_repo(scope: ConfigScope, path: &Path) -> Result<gix::Repository, GitSyncError> {
    discover(scope, path).map_err(|e| {
        if is_no_repository(&e, path) {
            GitSyncError::NotARepo {
                path: path.to_path_buf(),
            }
        } else {
            GitSyncError::OperationFailed {
                operation: "discover repository",
                message: BoundedText::of(&e),
            }
        }
    })
}

// Whether a failed discovery means `path` is not in a repository selfie may
// open, rather than that a repository's own files could not be read. Three
// cases count: no repository above `path`; one gix found and does not trust,
// which is reported as no repository; and a `path` that is missing or is not a
// directory. gix raises the first two as its own error type, and the third only
// as an untyped message, so that one is asked of the path itself.
fn is_no_repository(error: &gix::Error, path: &Path) -> bool {
    error
        .downcast_any_ref::<gix::discover::upwards::Error>()
        .is_some()
        || !path.is_dir()
}

// These options read the user's configuration, and none of the variables that
// name a repository.
//
// `gix::discover` does not look at `GIT_DIR`, but the repository it opens takes
// its working tree and index from `GIT_WORK_TREE` and `GIT_INDEX_FILE`. gix turns
// those off in options copied for use with another repository, and keeps the
// variables that say who commits and when. The copy has no trust of its own, so
// gix opens the repository with the trust its discovery found. The replacement
// object variables, which `REPOSITORY_VARIABLES` names too, are permitted apart.
fn user_options(options: &gix::open::Options) -> gix::open::Options {
    let mut options = options.clone_without_trust();
    options.permissions.env.objects = gix::sec::Permission::Deny;
    options
}

// This is `gix::discover` without the variables that name a repository. It reads
// only the repository's own configuration when `scope` is isolated.
fn discover(scope: ConfigScope, path: &Path) -> Result<gix::Repository, gix::Error> {
    match scope {
        ConfigScope::User => {
            gix::ThreadSafeRepository::discover_opts(path, Default::default(), |options, _| {
                user_options(&options)
            })
            .map(Into::into)
        }
        ConfigScope::Isolated => {
            gix::ThreadSafeRepository::discover_opts(path, Default::default(), |_, _| {
                gix::open::Options::isolated()
            })
            .map(Into::into)
        }
    }
}

// The resolved root of the repository's work tree, or `None` for a bare one.
fn work_tree_root(repo: &gix::Repository) -> Option<PathBuf> {
    repo.workdir()
        .map(|root| std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()))
}

/// The resolved root of the git work tree around `directory`, which is the one a
/// sync of `directory` commits to. `None` when no repository is around it, or only
/// a bare one.
///
/// # Errors
///
/// What went wrong when a repository was found and could not be opened.
pub(crate) fn work_tree_around(directory: &Path) -> Result<Option<PathBuf>, BoundedText> {
    match discover(ConfigScope::User, directory) {
        Ok(repo) => Ok(work_tree_root(&repo)),
        Err(error) if is_no_repository(&error, directory) => Ok(None),
        Err(error) => Err(BoundedText::of(&error)),
    }
}

/// Whether a sync of `work_tree` could commit a file at `file`, which need not exist:
/// the index has the path, or no ignore rule covers it in each spelling git may use.
///
/// # Errors
///
/// What went wrong when the repository, its index or its ignore rules could not be
/// read.
// A sync stages what gix's status lists, with a `git add` that is not forced, so an
// ignored path reaches a commit only through the index. The rules are gix's own, as
// that status applies them: `.gitignore` files, `info/exclude` and `core.excludesFile`.
pub(crate) fn could_commit(work_tree: &Path, file: &Path) -> Result<bool, BoundedText> {
    let relative = file
        .strip_prefix(work_tree)
        .map_err(|e| BoundedText::of(&e))?;
    let path = gix::path::into_bstr(relative).map_err(|e| BoundedText::of(&e))?;
    let repo = discover(ConfigScope::User, work_tree).map_err(|e| BoundedText::of(&e))?;
    let index = repo.index_or_empty().map_err(|e| BoundedText::of(&e))?;
    // Without regard to case or normalization, since a volume can take a tracked file
    // for this one when its name differs only that way.
    let name = path.to_string();
    let tracked = index.entries().iter().any(|entry| {
        caseless::canonical_caseless_match_str(&entry.path(&index).to_string(), &name)
    });
    if tracked {
        return Ok(true);
    }
    let source = gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped;
    let mut excludes = repo
        .excludes(&index, None, source)
        .map_err(|e| BoundedText::of(&e))?;
    // Under `core.precomposeUnicode`, as git sets it on macOS, git matches the rules
    // against the precomposed path, and otherwise against the path as it is. Both have
    // to be ignored, so that the answer holds whichever git does.
    let precomposed = gix::utils::str::precompose_path(relative.into());
    for spelling in [relative, &precomposed] {
        let ignored = excludes
            .at_path(spelling, Some(gix::index::entry::Mode::FILE))
            .map_err(|e| BoundedText::of(&e))?
            .is_excluded();
        if !ignored {
            return Ok(true);
        }
    }
    Ok(false)
}

// The commit HEAD names now, whatever moved it since `repo` was opened.
fn head_commit(repo: &gix::Repository) -> Result<CommitId, GitSyncError> {
    repo.head_id()
        .map(|id| CommitId(id.to_string()))
        .map_err(|e| git_sync_err("read HEAD", e))
}

// The full name of the branch HEAD is on, such as `refs/heads/main`, with or
// without a commit. `None` when HEAD is detached or cannot be read.
fn current_ref(repo: &gix::Repository) -> Option<String> {
    let name = repo.head_name().ok().flatten()?;
    Some(name.as_bstr().to_string())
}

/// Shorthand for creating a [`GitSyncError::OperationFailed`] from any error.
fn git_sync_err(operation: &'static str, e: impl std::fmt::Display) -> GitSyncError {
    GitSyncError::OperationFailed {
        operation,
        message: BoundedText::of(&e),
    }
}

/// Run a `git` CLI command in the given directory. A failure names it by
/// `operation`, such as `git fetch`.
///
/// Stdin is set to `Stdio::null` and `GIT_TERMINAL_PROMPT=0` to prevent git
/// from blocking on credential prompts, which is critical for non-interactive
/// callers like the MCP server.
// The label is a literal rather than `args` joined, since an argument can come
// from git's own output, such as a commit ID.
fn run_git(
    scope: ConfigScope,
    repo_root: &Path,
    operation: &'static str,
    args: &[&str],
) -> Result<String, GitSyncError> {
    let stdout = git_stdout(scope, repo_root, operation, args)?;
    Ok(String::from_utf8_lossy(&stdout).trim().to_string())
}

// Run `git` as `run_git` does and hand back the bytes it printed, for output
// that names files, whose names need not be UTF-8.
fn git_stdout(
    scope: ConfigScope,
    repo_root: &Path,
    operation: &'static str,
    args: &[&str],
) -> Result<Vec<u8>, GitSyncError> {
    let output = git_output(scope, repo_root, operation, args)?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(failure(operation, &output, ""))
    }
}

// Run `git` and hand back its output whatever its exit status, for a caller
// that reads stdout of a failed run. Fails only when git cannot be started.
fn git_output(
    scope: ConfigScope,
    repo_root: &Path,
    operation: &'static str,
    args: &[&str],
) -> Result<Output, GitSyncError> {
    git_command(scope, repo_root, args)
        .output()
        .map_err(|e| GitSyncError::OperationFailed {
            operation,
            message: BoundedText::of(&e),
        })
}

// The error for a git run that exited non-zero.
//
// git's stderr is process output selfie does not control, and it reaches an AI
// assistant's transcript through the sync MCP tools. `BoundedText::bound`
// is what redacts a credential out of it and bounds what is left; there is no
// path here that hands the raw bytes on.
//
// `status_lines` is extra text for the message, which is redacted and bounded
// together with stderr.
fn failure(operation: &'static str, output: &Output, status_lines: &str) -> GitSyncError {
    GitSyncError::OperationFailed {
        operation,
        message: failure_text(output, status_lines),
    }
}

fn failure_text(output: &Output, status_lines: &str) -> BoundedText {
    let mut text = output.stderr.trim_ascii().to_vec();
    if !status_lines.is_empty() {
        if !text.is_empty() {
            text.push(b'\n');
        }
        text.extend_from_slice(status_lines.as_bytes());
    }
    BoundedText::bound(&text)
}

// The `git` command `run_git` runs, built in one place so the leak tests can
// run exactly what it runs.
fn git_command(scope: ConfigScope, repo_root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(repo_root)
        .stdin(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0");
    scope.apply(&mut command);
    command
}

// The arguments `push` runs git with. `--porcelain` puts one tab-separated
// status line per ref on stdout, which the classification below reads.
pub(crate) const PUSH: GitRun = GitRun::new("git push --porcelain", &["push", "--porcelain"]);

/// A git command selfie runs with fixed arguments, and the words a failure
/// names it by, kept together so the two cannot drift apart.
#[derive(Clone, Copy)]
pub(crate) struct GitRun {
    pub(crate) label: &'static str,
    pub(crate) args: &'static [&'static str],
}

impl GitRun {
    const fn new(label: &'static str, args: &'static [&'static str]) -> Self {
        Self { label, args }
    }
}

pub(crate) const FETCH: GitRun = GitRun::new("git fetch", &["fetch"]);
// The paths come on stdin, each ended by a NUL, because a large group's paths
// can be longer than a command line may be. Literal pathspecs keep a name such as
// `*.yml` from matching other files, and `--all` records a named path that is
// gone as removed.
const ADD: GitRun = GitRun::new(
    "git add",
    &[
        "--literal-pathspecs",
        "add",
        "--all",
        "--pathspec-from-file=-",
        "--pathspec-file-nul",
    ],
);
// Reads its paths as `ADD` does, and removes each from the index whatever is on disk.
const REMOVE: GitRun = GitRun::new(
    "git update-index",
    &["update-index", "-z", "--force-remove", "--stdin"],
);
// Followed by what to merge. Each option here overrides a git default or a user
// setting under which a pull loses or rewrites a local file, or reports success
// without pulling.
const MERGE_FF: GitRun = GitRun::new(
    "git merge --ff-only",
    &[
        // With autostash on, git stashes a conflicting edit, merges, and exits 0
        // leaving conflict markers. The key is set with `-c` because git 2.25 and
        // 2.26 fail on `--no-autostash` and ignore a key they do not know.
        "-c",
        "merge.autoStash=false",
        "merge",
        "--ff-only",
        // A `--squash` in `branch.<name>.mergeOptions` stages the changes, leaves
        // the branch where it was and exits 0.
        "--no-squash",
        // git replaces an ignored file by default, and that file's content is
        // in no commit.
        "--no-overwrite-ignore",
        // `pull.twohead` names the strategies used when none is given, and under
        // `ours` or `subtree` git makes a merge commit in spite of `--ff-only`. A
        // fast-forward runs no strategy, so which one is given does not matter.
        "-s",
        "resolve",
    ],
);
// What git calls the current branch's upstream.
const UPSTREAM: &str = "@{u}";

// Whether a branch's merge options hold a word that turns autostash on.
//
// A yes only turns autostash off, so it may be given too often: a later
// `--no-autostash`, or a word that is another option's value, does not matter.
// git accepts a prefix that names one option, and `--au` is the shortest here.
fn merges_with_autostash(options: &[String]) -> bool {
    options
        .iter()
        .any(|word| word.starts_with("--au") && "--autostash".starts_with(word.as_str()))
}

// The strategy among a branch's merge options under which `--ff-only` makes a
// merge commit. The command line cannot take it back, since git adds the
// strategies given there to the branch's.
//
// Short options can share a word, as in `-ns ours`. `--strategy` has no shorter
// form, because `--strategy-option` starts the same.
fn merge_commit_strategy(options: &[String]) -> Option<MergeCommitStrategy> {
    options.iter().enumerate().find_map(|(at, word)| {
        let attached = match word.strip_prefix("--") {
            Some("strategy") => "",
            Some(long) => long.strip_prefix("strategy=")?,
            None => word.strip_prefix('-')?.split_once('s')?.1,
        };
        let name = if attached.is_empty() {
            options.get(at + 1)?
        } else {
            attached
        };
        name.parse().ok()
    })
}

// The words of `branch.<name>.mergeOptions` for the branch HEAD names, and that
// branch.
fn branch_merge_options(
    repo: &gix::Repository,
) -> Result<Option<(String, Vec<String>)>, GitSyncError> {
    let Some(head) = repo.head_name().map_err(|e| git_sync_err("read HEAD", e))? else {
        return Ok(None);
    };
    let branch = head.shorten().to_string();
    let options = repo
        .config_snapshot()
        .string(format!("branch.{branch}.mergeOptions").as_str());
    Ok(options.map(|options| (branch, merge_option_words(&options.to_string()))))
}

// The words git reads in a `mergeOptions` value, by the rules of `split_cmdline`
// in git's alias.c. They are not a shell's, so `shlex` would miss words: `#`
// starts no comment, and a backslash in double quotes always escapes the next
// character. git refuses a value with an unclosed quote or a trailing backslash,
// so the words returned for one do not matter.
fn merge_option_words(value: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' | '\r' if quote.is_none() => words.push(std::mem::take(&mut word)),
            '\'' | '"' if quote.is_none() => quote = Some(c),
            _ if quote == Some(c) => quote = None,
            '\\' if quote != Some('\'') => word.extend(chars.next()),
            _ => word.push(c),
        }
    }
    words.push(word);
    words
}

// The commands whose arguments vary, being commit IDs or refs, so only their
// labels are fixed.
const REV_LIST_COUNT: &str = "git rev-list --count";
const AHEAD_BEHIND: &str = "git rev-list --left-right --count";
pub(crate) const DIFF_NAME_STATUS: &str = "git diff --name-status";

// Whether `git push --porcelain` refused to send `current_ref`, the branch being
// pushed, because the remote has commits it lacks. The current branch is named
// by its full ref, or as `HEAD` when a `HEAD` or `HEAD:<ref>` refspec pushed it.
// Each ref's line is `<flag>\t<from>:<to>\t<summary> (<reason>)`, and the refusal
// is a `!` flag with `[rejected] (fetch first)` or `[rejected] (non-fast-forward)`
// on the current branch's own line. git's transport.c prints these strings
// untranslated, so they hold under any locale.
fn push_was_rejected(porcelain_stdout: &str, current_ref: &str) -> bool {
    // Other lines do not count: `[remote rejected]` (a server hook or a protected
    // branch) and `[remote failure]` are not fixed by pulling, nor is a tag or
    // another branch rejected beside the current one.
    porcelain_stdout.lines().any(|line| {
        let mut fields = line.split('\t');
        let (flag, refs, status) = (fields.next(), fields.next(), fields.next());
        flag == Some("!")
            && refs
                .and_then(|refs| refs.split_once(':'))
                .is_some_and(|(from, _)| from == current_ref || from == "HEAD")
            && matches!(
                status,
                Some("[rejected] (fetch first)" | "[rejected] (non-fast-forward)")
            )
    })
}

// Whether `git push --porcelain` says it pushed the current branch, or found it
// on the remote already.
fn push_lists(porcelain_stdout: &str, current_ref: &str) -> bool {
    porcelain_stdout.lines().any(|line| {
        let mut fields = line.split('\t');
        // `git push` starts a fast-forward's line with a space.
        matches!(fields.next(), Some(" " | "+" | "*" | "="))
            && fields
                .next()
                .and_then(|refs| refs.split_once(':'))
                .is_some_and(|(from, _)| from == current_ref || from == "HEAD")
    })
}

// The `!` lines of `git push --porcelain`'s stdout: which refs failed and why.
// The `To <url>` line is left out, since a remote URL can carry a credential.
fn failed_ref_lines(porcelain_stdout: &str) -> String {
    porcelain_stdout
        .lines()
        .filter(|line| line.starts_with("!\t"))
        .collect::<Vec<_>>()
        .join("\n")
}

// gix's status of the whole repository: HEAD against the index, and the index
// against the working tree.
//
// File by file, not gix's default of one entry per new directory: a commit
// records index paths, and a directory is never one. Renames are not tracked
// for the same reason: a staged rename is the removal of one path and the
// addition of another, and its new path alone leaves the old one in the tree.
fn status_items(repo: &gix::Repository) -> Result<Vec<gix::status::Item>, String> {
    let mut iter = repo
        .status(gix::progress::Discard)
        .map_err(|e| e.to_string())?
        .untracked_files(gix::status::UntrackedFiles::Files)
        .tree_index_track_renames(gix::status::tree_index::TrackRenames::Disabled)
        .into_iter(std::iter::empty::<gix::bstr::BString>())
        .map_err(|e| e.to_string())?;
    let items = iter
        .by_ref()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    // gix skips a directory it cannot read, as git does, and only counts it. A
    // status missing part of the tree reports that part clean, and a commit
    // built from it leaves the part out, so an incomplete walk is a failure.
    // The outcome is filled once the iterator is drained; a missing one is
    // treated as incomplete too.
    let unread = iter
        .outcome_mut()
        .ok_or("gix's status did not complete")?
        .index_worktree
        .dirwalk
        .as_ref()
        .map_or(0, |walk| walk.read_dir_errors);
    if unread > 0 {
        let noun = if unread == 1 {
            "directory"
        } else {
            "directories"
        };
        return Err(format!(
            "{unread} {noun} in the working tree could not be read"
        ));
    }
    Ok(items)
}

/// Intermediate representation of gix status output for
/// [`GitStatusProvider::status_for_directory`].
struct RawStatus {
    worktree_mods: HashSet<String>,
    index_mods: HashSet<String>,
    untracked: Vec<String>,
}

/// Iterate gix status items and classify them into worktree modifications,
/// index (staged) modifications, and untracked files.
fn collect_raw_status(repo: &gix::Repository) -> Result<RawStatus, String> {
    let mut worktree_mods = HashSet::new();
    let mut index_mods = HashSet::new();
    let mut untracked = Vec::new();

    for item in status_items(repo)? {
        match item {
            gix::status::Item::IndexWorktree(iw_item) => {
                use gix::status::index_worktree::Item;
                match iw_item {
                    Item::Modification { rela_path, .. } => {
                        worktree_mods.insert(rela_path.to_string());
                    }
                    Item::DirectoryContents { entry, .. } => {
                        if entry.status == gix::dir::entry::Status::Untracked {
                            untracked.push(entry.rela_path.to_string());
                        }
                    }
                    Item::Rewrite { .. } => {}
                }
            }
            gix::status::Item::TreeIndex(change) => {
                index_mods.insert(change.location().to_string());
            }
        }
    }

    Ok(RawStatus {
        worktree_mods,
        index_mods,
        untracked,
    })
}

// Every path gix's status names, each once, with what committing it as it is
// on disk would record. A path's kind is read from HEAD's tree and the disk
// directly, never inferred from which of gix's reports named it: a file gone
// from disk is an index-to-worktree modification to gix, and a file recreated
// after `git rm` is both a staged deletion and an untracked file.
fn changed_paths(repo: &gix::Repository) -> Result<Vec<PathChange>, GitSyncError> {
    // gix's paths are relative to the working tree, wherever the caller opened
    // the repository from.
    let workdir = repo
        .workdir()
        .ok_or_else(|| git_sync_err("status", "the repository has no working tree"))?;
    // Path to whether the index differs from HEAD there. Keys come from gix's
    // bytes, since a lossy conversion of a non-UTF-8 name would lstat as absent.
    let mut staged = BTreeMap::<PathBuf, bool>::new();
    for item in status_items(repo).map_err(|e| git_sync_err("status", e))? {
        let (path, in_index_diff) = match item {
            gix::status::Item::IndexWorktree(item) => {
                use gix::status::index_worktree::Item;
                match item {
                    Item::Modification { ref status, .. } if is_inside_a_submodule(status) => {
                        continue;
                    }
                    Item::Modification { rela_path, .. } => (rela_path, false),
                    Item::DirectoryContents { entry, .. }
                        if entry.status == gix::dir::entry::Status::Untracked =>
                    {
                        (entry.rela_path, false)
                    }
                    Item::DirectoryContents { .. } | Item::Rewrite { .. } => continue,
                }
            }
            gix::status::Item::TreeIndex(change) => (change.location().to_owned(), true),
        };
        let path = gix::path::from_bstring(path).map_err(|e| git_sync_err("status", e))?;
        *staged.entry(path).or_default() |= in_index_diff;
    }

    let head_tree = head_tree(repo)?;
    let index = repo
        .index_or_empty()
        .map_err(|e| git_sync_err("status", e))?;
    let mut disk = Disk::of(repo, workdir, &index)?;
    let differing = match &head_tree {
        Some(tree) => {
            let staged = staged.iter().filter(|(_, staged)| **staged);
            differing_from(repo, tree, staged.map(|(path, _)| path.as_path()))?
        }
        None => HashSet::new(),
    };
    staged
        .into_iter()
        .map(|(path, staged)| {
            let in_head = match &head_tree {
                Some(tree) => mode_in_tree(tree, &path)?,
                None => None,
            };
            let kind = change_kind(in_head.is_some(), disk.has(&path));
            let submodule = in_head.is_some_and(|mode| mode.is_commit());
            let repository = disk.is_repository(&path);
            // A submodule that was added and is not checked out: a commit would record the
            // pointer the index has, with nothing but an empty directory on disk.
            let pointer = disk.is_plain_directory(&path)
                && disk.index_mode(&path) == Some(gix::index::entry::Mode::COMMIT);
            // A new file that was staged and then removed is on neither side. gix
            // reports no difference for a submodule that is not checked out, while a
            // commit records what is staged for it.
            let only_staged = match kind {
                ChangeType::Added => false,
                ChangeType::Deleted => in_head.is_none(),
                ChangeType::Modified => {
                    staged && submodule == repository && !differing.contains(&path)
                }
            };
            let nested = (repository || pointer) && !submodule;
            let unrecordable = if nested && kind != ChangeType::Deleted {
                Some(Unrecordable::NestedRepository)
            } else if in_head.is_some() && disk.has_unindexed(&path) {
                Some(Unrecordable::RemovedFromIndex)
            } else if only_staged {
                Some(Unrecordable::OnlyStaged)
            } else {
                None
            };
            // Every stage counts: a file in conflict is in the index too.
            let name = gix::path::into_bstr(&path).map_err(|e| git_sync_err("status", e))?;
            let in_index = index.entry_range(name.as_ref()).is_some();
            Ok(PathChange {
                untracked: in_head.is_none() && !in_index,
                path,
                kind,
                staged,
                submodule: submodule && kind != ChangeType::Deleted && (repository || pointer),
                unrecordable,
            })
        })
        .collect()
}

// Whether a path differs from the index only in the files of a submodule there. A
// commit records which commit a submodule is at and nothing of its files.
fn is_inside_a_submodule(
    status: &gix::status::plumbing::index_as_worktree::EntryStatus<(), gix::submodule::Status>,
) -> bool {
    use gix::status::plumbing::index_as_worktree::{Change, EntryStatus};

    matches!(
        status,
        EntryStatus::Change(Change::SubmoduleModification(submodule))
            if submodule.checked_out_head_id == submodule.index_id
    )
}

// Those of `paths` that `tree` has and whose content or mode on disk is another,
// whatever the index holds.
fn differing_from<'a>(
    repo: &gix::Repository,
    tree: &gix::Tree<'_>,
    paths: impl Iterator<Item = &'a Path>,
) -> Result<HashSet<PathBuf>, GitSyncError> {
    use gix::status::index_worktree;

    let mut patterns = Vec::new();
    for path in paths {
        let mut pattern = gix::bstr::BString::from(":(top,literal)");
        let path = gix::path::into_bstr(path).map_err(|e| git_sync_err("status", e))?;
        pattern.extend_from_slice(&path);
        patterns.push(pattern);
    }
    // No pattern at all means every path.
    if patterns.is_empty() {
        return Ok(HashSet::new());
    }
    let index = repo
        .index_from_tree(&tree.id)
        .map_err(|e| git_sync_err("status", e))?;
    let items = repo
        .status(gix::progress::Discard)
        .map_err(|e| git_sync_err("status", e))?
        .index(gix::worktree::IndexPersistedOrInMemory::InMemory(index))
        .untracked_files(gix::status::UntrackedFiles::None)
        .into_index_worktree_iter(patterns)
        .map_err(|e| git_sync_err("status", e))?;
    let mut differing = HashSet::new();
    for item in items {
        if let index_worktree::Item::Modification {
            rela_path, status, ..
        } = item.map_err(|e| git_sync_err("status", e))?
            && !is_inside_a_submodule(&status)
        {
            let path = gix::path::from_bstring(rela_path);
            differing.insert(path.map_err(|e| git_sync_err("status", e))?);
        }
    }
    Ok(differing)
}

// HEAD's tree, or `None` on an unborn branch, which has nothing in HEAD.
fn head_tree(repo: &gix::Repository) -> Result<Option<gix::Tree<'_>>, GitSyncError> {
    let head = repo.head().map_err(|e| git_sync_err("read HEAD", e))?;
    if head.is_unborn() {
        return Ok(None);
    }
    let tree = repo.head_tree();
    tree.map(Some).map_err(|e| git_sync_err("head tree", e))
}

// The mode of the file, link or submodule `tree` holds at `path`. A directory there
// is not the path's own entry.
fn mode_in_tree(
    tree: &gix::Tree<'_>,
    path: &Path,
) -> Result<Option<gix::object::tree::EntryMode>, GitSyncError> {
    let mut components = path
        .components()
        .map(|component| component.as_os_str().as_encoded_bytes())
        .peekable();
    let mut below: Option<gix::Tree<'_>> = None;
    while let Some(name) = components.next() {
        let current = below.as_ref().unwrap_or(tree);
        let Some(entry) = current.find_entry(name) else {
            return Ok(None);
        };
        let mode = entry.mode();
        if components.peek().is_none() {
            return Ok((!mode.is_tree()).then_some(mode));
        }
        // A submodule, file or link above the path holds nothing below it in
        // this tree. Descending into a submodule would look its commit up as a
        // tree, which this repository does not have.
        if !mode.is_tree() {
            return Ok(None);
        }
        let next = entry.oid().to_owned();
        below = Some(
            tree.repo()
                .find_tree(next)
                .map_err(|e| git_sync_err("status", e))?,
        );
    }
    Ok(None)
}

// What committing a path's state on disk records against HEAD.
fn change_kind(in_head: bool, on_disk: bool) -> ChangeType {
    match (in_head, on_disk) {
        (_, false) => ChangeType::Deleted,
        (false, true) => ChangeType::Added,
        (true, true) => ChangeType::Modified,
    }
}

// Whether git takes two names that differ by case alone for one file here.
fn ignores_case(repo: &gix::Repository) -> bool {
    repo.config_snapshot().boolean("core.ignoreCase") == Some(true)
}

// Whether paths relative to one working tree are on disk, for the length of one
// operation. Each directory is listed at most once.
struct Disk<'a> {
    root: &'a Path,
    index: &'a gix::index::File,
    // A directory's entry names, precomposed, or `None` when it cannot be listed.
    listings: HashMap<PathBuf, Option<HashSet<std::ffi::OsString>>>,
    // The index's paths in lower case, when git ignores case in this repository.
    folded: Option<HashSet<Vec<u8>>>,
    // The repository's ignore rules, or `None` to ignore nothing.
    excludes: Option<gix::AttributeStack<'a>>,
}

impl<'a> Disk<'a> {
    // The disk as `repo` reads it, by its ignore rules and its case setting.
    fn of(
        repo: &'a gix::Repository,
        root: &'a Path,
        index: &'a gix::index::File,
    ) -> Result<Self, GitSyncError> {
        let excludes = repo
            .excludes(index, None, Default::default())
            .map_err(|e| git_sync_err("read the ignore rules", e))?;
        Ok(Self {
            excludes: Some(excludes),
            ..Self::new(root, index, ignores_case(repo))
        })
    }

    fn new(root: &'a Path, index: &'a gix::index::File, ignores_case: bool) -> Self {
        let folded = ignores_case.then(|| {
            let paths = index.entries().iter().map(|entry| entry.path(index));
            paths.map(|path| path.to_ascii_lowercase()).collect()
        });
        Self {
            root,
            index,
            listings: HashMap::new(),
            folded,
            excludes: None,
        }
    }

    // Whether the disk has `file`, which is exactly when staging it would
    // record content: it stats, and either the index has an entry at exactly
    // that path or each directory on the way lists every component under that
    // exact name, or the index has files below it under that name. git stages no
    // ignored file the index lacks, so the disk does not have one. A
    // case-insensitive volume stats `bat.yml` when only `Bat.yml` is there. git
    // reads an index entry's file the same way, so a plain `mv` to `Bat.yml`
    // leaves `bat.yml` present, while after `git mv` only the listing could find
    // it, and it does not.
    fn has(&mut self, file: &Path) -> bool {
        match std::fs::symlink_metadata(self.root.join(file)) {
            // Any other failure to stat leaves the path present, as one to list does.
            Err(e) => !matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ),
            // git records what is in a directory under other paths, unless it
            // records the directory as a repository.
            Ok(found) if found.is_dir() && !self.is_repository(file) => {
                self.index_mode(file) == Some(gix::index::entry::Mode::COMMIT)
            }
            Ok(_) if self.index_mode(file).is_some() => true,
            // git stages the file for the index's spelling of it, as after a `git mv`
            // to another case that a plain `mv` then undid.
            Ok(_) if self.is_indexed_in_another_case(file) => false,
            // git stages no ignored file that the index lacks.
            Ok(found) if self.is_ignored(file, found.is_dir()) => false,
            Ok(_) => {
                let mut parent = PathBuf::new();
                file.components().all(|component| {
                    let name = component.as_os_str();
                    let above = parent.clone();
                    parent.push(name);
                    self.lists(&above, name) || self.has_files_below(&parent)
                })
            }
        }
    }

    // Whether staging `file` would put it in an index that lacks it. For a file the index
    // had, that undoes a `git rm --cached`.
    fn has_unindexed(&mut self, file: &Path) -> bool {
        self.index_mode(file).is_none() && self.has(file)
    }

    // Whether `path` is a git repository of its own, a linked worktree or a
    // submodule's checkout included, whose `.git` is a file.
    fn is_repository(&self, path: &Path) -> bool {
        let path = self.root.join(path);
        std::fs::symlink_metadata(&path).is_ok_and(|found| found.is_dir())
            && std::fs::symlink_metadata(path.join(".git")).is_ok()
    }

    // Whether the index has an entry below `dir`, spelled so. git records a new file
    // there under this spelling, whatever case the directory has on disk.
    fn has_files_below(&self, dir: &Path) -> bool {
        gix::path::into_bstr(dir).is_ok_and(|path| {
            let mut below = path.into_owned();
            below.push(b'/');
            self.index.prefixed_entries_range(below.as_ref()).is_some()
        })
    }

    // Whether git takes the index's entry under another case for `file`, which has no
    // entry of its own.
    fn is_indexed_in_another_case(&self, file: &Path) -> bool {
        let Ok(path) = gix::path::into_bstr(file) else {
            return false;
        };
        let folded = self.folded.as_ref();
        folded.is_some_and(|paths| paths.contains(path.to_ascii_lowercase().as_slice()))
    }

    // Whether git ignores `file`, asked of a path the index has no entry for. Rules that
    // cannot be read ignore nothing.
    fn is_ignored(&mut self, file: &Path, is_dir: bool) -> bool {
        use gix::index::entry::Mode;

        let mode = if is_dir { Mode::DIR } else { Mode::FILE };
        self.excludes.as_mut().is_some_and(|excludes| {
            let found = excludes.at_path(file, Some(mode));
            found.is_ok_and(|found| found.is_excluded())
        })
    }

    // Whether `path` is a directory that is no repository.
    fn is_plain_directory(&self, path: &Path) -> bool {
        std::fs::symlink_metadata(self.root.join(path)).is_ok_and(|found| found.is_dir())
            && !self.is_repository(path)
    }

    // The mode of the index's entry at exactly `file`.
    fn index_mode(&self, file: &Path) -> Option<gix::index::entry::Mode> {
        let path = gix::path::into_bstr(file).ok()?;
        let range = self.index.entry_range(path.as_ref())?;
        Some(self.index.entries()[range.start].mode)
    }

    // Whether `dir` lists `name`. Both are compared precomposed, as git on
    // macOS reads names, so only spelling beyond Unicode normalization tells
    // two names apart.
    fn lists(&mut self, dir: &Path, name: &std::ffi::OsStr) -> bool {
        let root = self.root;
        let listing = self.listings.entry(dir.to_path_buf()).or_insert_with(|| {
            std::fs::read_dir(root.join(dir))
                .and_then(|entries| {
                    entries
                        .map(|entry| entry.map(|entry| precomposed(&entry.file_name())))
                        .collect()
                })
                .ok()
        });
        listing
            .as_ref()
            .is_none_or(|names| names.contains(&precomposed(name)))
    }
}

fn precomposed(name: &std::ffi::OsStr) -> std::ffi::OsString {
    gix::utils::str::precompose_os_string(std::borrow::Cow::Borrowed(name)).into_owned()
}

// The files `git diff --name-status --no-renames -z` lists: a status and a path
// for each, every field ended by a NUL and no path quoted. Only a rename or a
// copy names two paths, and `--no-renames` reports neither. `None` for output
// that is not such a list.
fn parse_name_status(output: &[u8]) -> Option<Vec<ChangedFile>> {
    if output.is_empty() {
        return Some(Vec::new());
    }
    let fields: Vec<&[u8]> = output.strip_suffix(b"\0")?.split(|b| *b == 0).collect();
    let (files, rest) = fields.as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    files
        .iter()
        .map(|[status, path]| {
            let change_type = match *status {
                b"A" => ChangeType::Added,
                b"D" => ChangeType::Deleted,
                // `T` is a file that became a symbolic link or the reverse.
                b"M" | b"T" => ChangeType::Modified,
                _ => return None,
            };
            let path = gix::path::from_byte_slice(path).ok()?;
            Some(ChangedFile {
                path: path.to_path_buf(),
                change_type,
            })
        })
        .collect()
}

// The author or committer git configuration names, owned.
fn identity<E: std::fmt::Display>(
    configured: Option<Result<gix::actor::SignatureRef<'_>, E>>,
    role: &str,
) -> Result<gix::actor::Signature, GitSyncError> {
    configured
        .ok_or_else(|| git_sync_err("commit", format!("no {role} identity is configured")))?
        .map(Into::into)
        .map_err(|e| git_sync_err("commit", e))
}

// Refuses what neither staging nor committing may write over: an operation
// git has in progress, which owns the index and its own state files, and a
// path with conflict stages, which has no single entry to record. Asked by both
// before anything is written, so a refusal leaves the repository as it was.
fn refuse_unsafe_state(
    repo: &gix::Repository,
    index: &gix::index::File,
    files: &[PathBuf],
) -> Result<(), GitSyncError> {
    if let Some(state) = repo.state() {
        return Err(GitSyncError::OperationInProgress {
            operation: in_progress_operation(state),
        });
    }
    for file in files {
        let path = gix::path::into_bstr(file).map_err(|e| git_sync_err("read path", e))?;
        // Every stage of the path: a conflict deleted on one side has no
        // stage 2, so probing for "ours" alone would miss it.
        let conflicted = index.entry_range(path.as_ref()).is_some_and(|range| {
            index.entries()[range]
                .iter()
                .any(|entry| entry.stage() != gix::index::entry::Stage::Unconflicted)
        });
        if conflicted {
            return Err(GitSyncError::Conflicted { path: file.clone() });
        }
    }
    Ok(())
}

// Each path of a tree or an index, with the mode and the object it has there.
type Entries = BTreeMap<gix::bstr::BString, (gix::index::entry::Mode, gix::ObjectId)>;

// The entries of `index` that a commit could record, which one in conflict is not.
fn entries(index: &gix::index::State) -> Entries {
    index
        .entries()
        .iter()
        .filter(|entry| entry.stage() == gix::index::entry::Stage::Unconflicted)
        .map(|entry| (entry.path(index).to_owned(), (entry.mode, entry.id)))
        .collect()
}

fn tree_entries(repo: &gix::Repository, tree: &gix::oid) -> Result<Entries, GitSyncError> {
    let index = repo
        .index_from_tree(tree)
        .map_err(|e| git_sync_err("read tree", e))?;
    Ok(entries(&index))
}

// What turns `before` into `after`. A rename is two paths.
fn differences(before: &Entries, after: &Entries) -> Vec<(gix::bstr::BString, ChangeType)> {
    let gone = before
        .keys()
        .filter(|path| !after.contains_key(*path))
        .map(|path| (path.clone(), ChangeType::Deleted));
    let there = after
        .iter()
        .filter_map(|(path, entry)| match before.get(path) {
            None => Some((path.clone(), ChangeType::Added)),
            Some(was) if was != entry => Some((path.clone(), ChangeType::Modified)),
            Some(_) => None,
        });
    gone.chain(there).collect()
}

// Writes `paths` to an unnamed temporary file, and returns it ready to be read
// from its start.
fn path_list(paths: &[u8]) -> std::io::Result<std::fs::File> {
    let mut list = tempfile::tempfile()?;
    list.write_all(paths)?;
    list.rewind()?;
    Ok(list)
}

// Whether `file` has no index entry, no entries below it and nothing on disk,
// as `git rm` leaves a path, so that `git add` would find nothing to match.
fn is_gone(
    index: &gix::index::File,
    disk: &mut Disk<'_>,
    file: &Path,
) -> Result<bool, GitSyncError> {
    let path = gix::path::into_bstr(file).map_err(|e| git_sync_err("stage", e))?;
    if index.entry_range(path.as_ref()).is_some() || disk.has_files_below(file) {
        return Ok(false);
    }
    // A path that is not provably absent is left to git, which reports what
    // is wrong with it.
    Ok(!disk.has(file))
}

// gix's name for the operation, in the port's terms.
fn in_progress_operation(state: gix::state::InProgress) -> InProgressOperation {
    use gix::state::InProgress;
    match state {
        InProgress::Merge => InProgressOperation::Merge,
        InProgress::Rebase | InProgress::RebaseInteractive => InProgressOperation::Rebase,
        InProgress::CherryPick | InProgress::CherryPickSequence => InProgressOperation::CherryPick,
        InProgress::Revert | InProgress::RevertSequence => InProgressOperation::Revert,
        InProgress::Bisect => InProgressOperation::Bisect,
        InProgress::ApplyMailbox | InProgress::ApplyMailboxRebase => {
            InProgressOperation::ApplyMailbox
        }
    }
}

// ─── GitStatusProvider (read-only, existing) ─────────────────────────────────

impl GitStatusProvider for GixGitAdapter {
    fn status_for_directory(&self, directory: &Path) -> Result<GitDirectoryStatus, GitStatusError> {
        let repo = match discover(self.scope, directory) {
            Ok(repo) => repo,
            Err(error) if is_no_repository(&error, directory) => {
                return Ok(GitDirectoryStatus {
                    in_repo: false,
                    files: HashMap::new(),
                });
            }
            Err(other) => {
                return Err(GitStatusError::StatusError(BoundedText::of(&other)));
            }
        };

        let workdir = work_tree_root(&repo)
            .ok_or_else(|| GitStatusError::StatusError(BoundedText::of(&"bare repository")))?;

        let raw = collect_raw_status(&repo)
            .map_err(|e| GitStatusError::StatusError(BoundedText::of(&e)))?;

        let mut files = HashMap::new();

        for path in &raw.untracked {
            files.insert(workdir.join(path), GitFileStatus::Untracked);
        }

        for path in &raw.worktree_mods {
            let status = if raw.index_mods.contains(path) {
                GitFileStatus::StagedAndModified
            } else {
                GitFileStatus::Modified
            };
            files.insert(workdir.join(path), status);
        }

        for path in &raw.index_mods {
            if !raw.worktree_mods.contains(path) {
                files.insert(workdir.join(path), GitFileStatus::Staged);
            }
        }

        Ok(GitDirectoryStatus {
            in_repo: true,
            files,
        })
    }
}

// ─── GitSyncProvider (write + network) ───────────────────────────────────────

impl GitSyncProvider for GixGitAdapter {
    fn discover_repo(&self, path: &Path) -> Result<RepoInfo, GitSyncError> {
        let repo = open_repo(self.scope, path)?;

        let root = work_tree_root(&repo).ok_or_else(|| GitSyncError::OperationFailed {
            operation: "discover repository",
            message: BoundedText::of(&"bare repository"),
        })?;

        // From HEAD itself, so a branch with no commit yet has its name too.
        let branch = repo
            .head_name()
            .ok()
            .flatten()
            .map(|name| name.shorten().to_string());

        let name = repo.head_name().ok().flatten();
        let name = name.as_ref().map(|name| name.as_ref());
        let pulls_from = name
            .and_then(|name| ConfiguredUpstream::of(&repo, name).ok().flatten())
            .map(|configured| RemoteBranch {
                remote: configured.remote,
                branch: configured.remote_branch,
            });

        Ok(RepoInfo {
            root,
            branch,
            pulls_from,
        })
    }

    fn repo_status(&self, repo_root: &Path) -> Result<RepoStatus, GitSyncError> {
        let repo = open_repo(self.scope, repo_root)?;

        let changes = changed_paths(&repo)?;

        Ok(RepoStatus { changes })
    }

    fn upstream(&self, repo_root: &Path) -> Result<Upstream, GitSyncError> {
        let repo = open_repo(self.scope, repo_root)?;
        let head = repo.head().map_err(|e| git_sync_err("read HEAD", e))?;
        let Some(name) = head.referent_name() else {
            return Ok(Upstream::Missing(MissingUpstream::DetachedHead));
        };
        let unborn = head.is_unborn();

        // git compares first, since it also follows an upstream that is a local
        // branch. It fails alike for every other state, in words that depend on
        // the locale, so the configuration tells those apart.
        let failure = if unborn {
            None
        } else {
            match self.ahead_behind(repo_root, UPSTREAM) {
                Ok((ahead, behind)) => return Ok(Upstream::Tracked { ahead, behind }),
                Err(error) => Some(error),
            }
        };

        let branch = name.shorten().to_string();
        if let Some(configured) = ConfiguredUpstream::of(&repo, name)? {
            let Some(tracking) = &configured.tracking else {
                return Ok(Upstream::Uncounted(UncountedUpstream {
                    branch,
                    remote: configured.remote,
                    remote_branch: configured.remote_branch,
                }));
            };
            if has_reference(&repo, tracking) {
                // An unborn branch has no commit of its own to count.
                return match failure {
                    Some(error) => Err(error),
                    None => Ok(Upstream::Tracked {
                        ahead: 0,
                        behind: self.count_commits(repo_root, &[tracking])?,
                    }),
                };
            }
            return Ok(Upstream::Missing(
                configured.gone(&repo, name, None, unborn)?,
            ));
        }

        // A push can go to a URL that no remote is named for.
        let push_remote = push_remote(&repo, name);
        if push_remote.is_none() && repo.remote_names().is_empty() {
            return Ok(Upstream::Missing(MissingUpstream::NoRemote { branch }));
        }
        let remedy = match push_remote.and_then(PushRemote::name) {
            None => UpstreamRemedy::ChooseRemote,
            Some(remote) if unborn => UpstreamRemedy::CommitThenPush { remote },
            Some(remote) if has_reference(&repo, &format!("refs/remotes/{remote}/{branch}")) => {
                UpstreamRemedy::Track { remote }
            }
            Some(remote) => UpstreamRemedy::Push { remote },
        };
        Ok(Upstream::Missing(MissingUpstream::NoUpstream {
            branch,
            remedy,
            unborn,
        }))
    }

    fn push_destination(&self, repo_root: &Path) -> Result<PushDestination, GitSyncError> {
        let repo = open_repo(self.scope, repo_root)?;
        let head = repo.head().map_err(|e| git_sync_err("read HEAD", e))?;
        let unborn = head.is_unborn();
        let Some(name) = head.referent_name() else {
            return Ok(PushDestination {
                remote: None,
                target: PushTarget::Upstream,
                ignores_refspecs: false,
                unborn,
            });
        };
        let remote = push_remote(&repo, name).and_then(PushRemote::name);
        let branch = name.shorten().to_string();
        let target = match pushed_ref(&repo, name)? {
            PushedRef::Upstream => PushTarget::Upstream,
            PushedRef::Unknown => PushTarget::Unresolved {
                branch,
                refusal: None,
            },
            PushedRef::Refused => {
                let output = self.push_without_connecting(repo_root)?;
                PushTarget::Unresolved {
                    branch,
                    refusal: Some(failure_text(&output, "")),
                }
            }
            PushedRef::Other { remote, reference } => {
                let waiting = match tracking_ref(&repo, &remote, reference.as_ref())? {
                    // A mirror's refspec keeps the remote's branch in the branch
                    // itself, which always compares as level.
                    Some(tracking) if tracking.as_ref() == name => Waiting::Uncounted,
                    Some(tracking) => {
                        let tracking = tracking.as_bstr().to_string();
                        if !has_reference(&repo, &tracking) {
                            Waiting::NotThere
                        } else if unborn {
                            Waiting::Counted(0)
                        } else {
                            let revisions = ["HEAD", "--not", &tracking];
                            Waiting::Counted(self.count_commits(repo_root, &revisions)?)
                        }
                    }
                    None => Waiting::Uncounted,
                };
                PushTarget::Other {
                    branch,
                    to: RemoteBranch::new(remote, &reference.as_bstr().to_string()),
                    waiting,
                }
            }
        };
        Ok(PushDestination {
            ignores_refspecs: has_push_refspecs(&repo, remote.as_deref())?,
            remote,
            target,
            unborn,
        })
    }

    fn stage_files(&self, repo_root: &Path, files: &[PathChange]) -> Result<(), GitSyncError> {
        let repo = open_repo(self.scope, repo_root)?;
        let index = repo
            .index_or_empty()
            .map_err(|e| git_sync_err("open index", e))?;
        let paths: Vec<_> = files.iter().map(|change| change.path.clone()).collect();
        refuse_unsafe_state(&repo, &index, &paths)?;
        // The status names the files from there, wherever the repository was opened
        // from.
        let workdir = repo
            .workdir()
            .ok_or_else(|| git_sync_err("stage", "the repository has no working tree"))?;

        // A gone path has nothing left to stage, and git refuses a pathspec
        // that matches nothing. The commit records its removal all the same,
        // because the index has no entry for it. A directory in a file's place
        // named to `git add` would stage everything in it, a nested repository
        // included, so the file is removed by name.
        let (mut added, mut removed) = (Vec::new(), Vec::new());
        let mut disk = Disk::of(&repo, workdir, &index)?;
        let head_tree = head_tree(&repo)?;
        let in_head = |file: &Path| {
            let tree = head_tree.as_ref();
            tree.map_or(Ok(None), |tree| mode_in_tree(tree, file))
        };
        for change in files {
            let file = &change.path;
            // A git repository can take a listed file's place in that time too, and
            // `git add` would stage a pointer to it.
            if !change.submodule && disk.is_repository(file) && disk.has(file) {
                return Err(GitSyncError::NotAsListed { path: file.clone() });
            }
            // The user can remove a listed file from the index while a push waits for
            // an answer, and `git add` would put it back.
            if !change.untracked && disk.has_unindexed(file) {
                let path = file.clone();
                // The next push leaves out a file HEAD has, and lists a new one again.
                return Err(if in_head(file)?.is_some() {
                    GitSyncError::NotAsListed { path }
                } else {
                    GitSyncError::RemovedSinceListed { path }
                });
            }
            let replaced = disk.is_plain_directory(file) && !disk.has(file);
            if !replaced && is_gone(&index, &mut disk, file)? {
                continue;
            }
            let list = if replaced { &mut removed } else { &mut added };
            let path = gix::path::into_bstr(file).map_err(|e| git_sync_err("stage", e))?;
            list.extend_from_slice(&path);
            list.push(0);
        }

        // git decides each path's blob, mode and entry, applying the
        // repository's attributes and clean filters, which a git-crypt or LFS
        // repository depends on to keep plaintext and large files out of
        // history. Only the named paths are given to it.
        //
        // They are written to a file git then reads, not to a pipe. A write that
        // failed partway through a pipe would leave git a shorter list, which it
        // would act on: a cut path can name a directory, and no path at all names
        // the whole tree.
        //
        // Removed last, because `git add` can refuse a path, and nothing is staged
        // then.
        for (run, paths) in [(ADD, added), (REMOVE, removed)] {
            // `git add --all` with no paths stages the whole tree.
            if paths.is_empty() {
                continue;
            }
            let list = path_list(&paths).map_err(|e| git_sync_err("list the paths to stage", e))?;
            let output = git_command(self.scope, workdir, run.args)
                .stdin(list)
                .output()
                .map_err(|e| git_sync_err(run.label, e))?;
            if !output.status.success() {
                return Err(failure(run.label, &output, ""));
            }
        }
        Ok(())
    }

    fn commit(
        &self,
        repo_root: &Path,
        files: &[PathChange],
        message: &str,
    ) -> Result<CommitId, GitSyncError> {
        let repo = open_repo(self.scope, repo_root)?;
        let index = repo
            .index_or_empty()
            .map_err(|e| git_sync_err("open index", e))?;
        let paths: Vec<_> = files.iter().map(|change| change.path.clone()).collect();
        refuse_unsafe_state(&repo, &index, &paths)?;

        // Only the named paths are edited. Nothing walks HEAD's tree to infer
        // deletions from what the index lacks: a walk reports directories too,
        // a directory is never an index path, and inferring would remove every
        // file below one. A path the index has no entry for is removed because
        // selfie named it, never because it is missing.
        //
        // HEAD is read once, and both the tree to edit and the parent come from
        // that read. Two reads let another writer move the branch in between,
        // and the commit would then undo that writer's change under a parent
        // the reference check accepts.
        let parent = repo
            .head()
            .map_err(|e| git_sync_err("read HEAD", e))?
            .id()
            .map(gix::Id::detach);
        let head_tree_id = match parent {
            Some(id) => repo
                .find_commit(id)
                .and_then(|commit| commit.tree_id())
                .map_err(|e| git_sync_err("head tree", e))?
                .detach(),
            None => gix::ObjectId::empty_tree(repo.object_hash()),
        };
        let mut editor = repo
            .edit_tree(head_tree_id)
            .map_err(|e| git_sync_err("edit tree", e))?;
        // Removals go first, so a file replaced by a directory of the same name
        // is removed before the files below it are added, in whatever order
        // `files` names them. A removal refuses a tree: a named directory has no
        // index entry, and removing it would take every file below it along.
        let mut upserts = Vec::with_capacity(paths.len());
        for file in &paths {
            let path = gix::path::into_bstr(file).map_err(|e| git_sync_err("commit", e))?;
            match index
                .entry_by_path_and_stage(path.as_ref(), gix::index::entry::Stage::Unconflicted)
            {
                Some(entry) => upserts.push((path, entry)),
                None => {
                    editor
                        .remove_leaf(path.as_ref())
                        .map_err(|e| git_sync_err("remove tree entry", e))?;
                }
            }
        }
        for (path, entry) in upserts {
            let kind = entry
                .mode
                .to_tree_entry_mode()
                .map(gix::object::tree::EntryKind::from)
                .ok_or_else(|| git_sync_err("commit", "an index entry has no tree mode"))?;
            editor
                .upsert(path.as_ref(), kind, entry.id)
                .map_err(|e| git_sync_err("upsert tree entry", e))?;
        }
        let tree_id = editor
            .write()
            .map_err(|e| git_sync_err("write tree", e))?
            .detach();
        // The user was shown `files`, and the files can change before the commit is
        // made. What it records is read from the two trees, so whatever happened to
        // the disk or the index in between, the commit is the one that was listed.
        let before = tree_entries(&repo, &head_tree_id)?;
        let after = tree_entries(&repo, &tree_id)?;
        // `differences` calls a pointer to a repository an addition or an edit like any
        // other. One that was not listed as a submodule took the place of a file, and HEAD
        // having a submodule there does not tell the two apart.
        for change in files.iter().filter(|change| !change.submodule) {
            let name = gix::path::into_bstr(&change.path).map_err(|e| git_sync_err("commit", e))?;
            let entry = after.get(name.as_ref());
            if entry.is_some_and(|(mode, _)| *mode == gix::index::entry::Mode::COMMIT) {
                return Err(GitSyncError::NotAsListed {
                    path: change.path.clone(),
                });
            }
        }
        let recorded = differences(&before, &after)
            .into_iter()
            .map(|(name, kind)| Ok((gix::path::from_bstring(name)?, kind)))
            .collect::<Result<BTreeMap<PathBuf, _>, gix::Error>>()
            .map_err(|e| git_sync_err("commit", e))?;
        let listed: BTreeMap<_, _> = files
            .iter()
            .map(|change| (change.path.clone(), change.kind))
            .collect();
        if let Some(path) = recorded
            .keys()
            .chain(listed.keys())
            .find(|path| recorded.get(*path) != listed.get(*path))
        {
            return Err(GitSyncError::NotAsListed { path: path.clone() });
        }

        let mut object = gix::objs::Commit {
            message: message.into(),
            tree: tree_id,
            author: identity(repo.author(), "author")?,
            committer: identity(repo.committer(), "committer")?,
            encoding: None,
            parents: parent.into_iter().collect(),
            extra_headers: Vec::new(),
        };
        // Signed before the object is written, let alone before any reference
        // moves, so a signing failure, such as an SSH agent that is locked,
        // leaves the branch where it was. The options are resolved once, since
        // `gpg.ssh.defaultKeyCommand` runs a program to find the key.
        if let Some(options) = repo
            .commit_signing_options_if_enabled()
            .map_err(|e| git_sync_err("read signing configuration", e))?
        {
            object = object
                .sign(options)
                .map_err(|e| git_sync_err("sign commit", e))?;
        }
        let commit_id = repo
            .write_object(&object)
            .map_err(|e| git_sync_err("write commit", e))?
            .detach();

        // As gix's own `commit` does: the branch moves only if it still points
        // at the parent the tree was built on.
        let expected = match parent {
            Some(parent) => gix::refs::transaction::PreviousValue::MustExistAndMatch(
                gix::refs::Target::Object(parent),
            ),
            None => gix::refs::transaction::PreviousValue::MustNotExist,
        };
        let head: gix::refs::FullName = "HEAD"
            .try_into()
            .map_err(|e| git_sync_err("update HEAD", e))?;
        let reflog = gix::reference::log::message(
            "commit",
            message.as_bytes().into(),
            usize::from(parent.is_some()),
        );
        repo.edit_reference(
            gix::refs::transaction::RefEdit::update(head, commit_id, expected, reflog)
                .with_deref(true),
        )
        .map_err(|e| git_sync_err("update HEAD", e))?;

        Ok(CommitId(commit_id.to_string()))
    }

    fn push(&self, repo_root: &Path) -> Result<(), GitSyncError> {
        match self.run_push(repo_root, PushRun::Send)? {
            PushEnd::Sent => Ok(()),
            PushEnd::NotSent { branch } => Err(GitSyncError::BranchNotSent { branch }),
            PushEnd::Rejected => Err(GitSyncError::PushRejected),
            PushEnd::Failed { output, .. } => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                Err(failure(PUSH.label, &output, &failed_ref_lines(&stdout)))
            }
        }
    }

    fn check_push(&self, repo_root: &Path) -> Result<(), GitSyncError> {
        let (branch, refusal) = match self.run_push(repo_root, PushRun::Ask)? {
            PushEnd::Sent => return Ok(()),
            PushEnd::Rejected => return Err(GitSyncError::PushRejected),
            PushEnd::NotSent { branch } => (branch, PushRefusal::BranchNotSent),
            PushEnd::Failed { branch, output } => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let message = failure_text(&output, &failed_ref_lines(&stdout));
                let refusal = if self.failed_at_the_remote(repo_root, &output)? {
                    PushRefusal::RemoteUnreachable(message)
                } else {
                    PushRefusal::PushRefused(message)
                };
                (branch, refusal)
            }
        };
        Err(GitSyncError::WouldNotPush { branch, refusal })
    }

    fn fetch(&self, repo_root: &Path) -> Result<Fetched, GitSyncError> {
        // Shells out for the same reason as push — SSH/credential integration.
        run_git(self.scope, repo_root, FETCH.label, FETCH.args)?;

        let repo = open_repo(self.scope, repo_root)?;
        let head = repo.head().map_err(|e| git_sync_err("read HEAD", e))?;
        let Some(name) = head.referent_name() else {
            return Ok(Fetched::Found);
        };
        let Some(configured) = ConfiguredUpstream::of(&repo, name)? else {
            return Ok(Fetched::Found);
        };
        if fetched_upstream(&repo)?.is_some() {
            return Ok(Fetched::Found);
        }

        // The upstream is gone. Its tracking ref is there unless the user's prune
        // settings had this fetch remove it. selfie leaves it alone: it can be the
        // last name of commits the remote dropped.
        let unborn = head.is_unborn();
        let tracking = configured
            .tracking
            .clone()
            .filter(|tracking| has_reference(&repo, tracking));
        let keeps_commits = match &tracking {
            Some(tracking) if unborn => self.count_commits(repo_root, &[tracking])? > 0,
            Some(tracking) => self.count_commits(repo_root, &[tracking, "--not", "HEAD"])? > 0,
            None => false,
        };
        // A mirror's refspec keeps the upstream in the branch itself, which is
        // no stale ref.
        let stale_ref = tracking
            .as_deref()
            .and_then(|tracking| tracking.strip_prefix("refs/remotes/"))
            .map(String::from);
        let gone = configured.gone(&repo, name, stale_ref, unborn)?;
        if keeps_commits {
            Ok(Fetched::OnlyKeptCommits(gone))
        } else {
            Err(GitSyncError::MissingUpstream(gone))
        }
    }

    fn fast_forward(&self, repo_root: &Path) -> Result<FastForwardResult, GitSyncError> {
        // Shells out because ff-merge updates both the ref AND the working tree.
        // gix can update refs, but a full working-tree checkout (handling file
        // modes, symlinks, dirty-file guards) requires gix-worktree-state which
        // we don't pull in.
        // The counts decide before git runs, so a fast-forward that fails for
        // another reason (an untracked file in the way) stays an error.
        let repo = open_repo(self.scope, repo_root)?;
        let unborn = repo
            .head()
            .map_err(|e| git_sync_err("read HEAD", e))?
            .is_unborn();
        let (upstream, (ahead, behind)) = match self.upstream(repo_root)? {
            Upstream::Tracked { ahead, behind } => (UPSTREAM.to_string(), (ahead, behind)),
            // Only the last fetch's record names what it found.
            Upstream::Uncounted(_) => {
                let fetched = fetched_upstream(&repo)?.ok_or_else(|| {
                    git_sync_err(MERGE_FF.label, "the last fetch found no upstream")
                })?;
                let counts = if unborn {
                    (0, self.count_commits(repo_root, &[&fetched])?)
                } else {
                    self.ahead_behind(repo_root, &fetched)?
                };
                (fetched, counts)
            }
            Upstream::Missing(missing) => return Err(GitSyncError::MissingUpstream(missing)),
        };
        if behind == 0 {
            return Ok(FastForwardResult::AlreadyUpToDate);
        }
        if ahead > 0 {
            return Ok(FastForwardResult::Diverged);
        }

        let old_head = if unborn {
            refuse_files_in_the_way(self.scope, &repo, repo_root, &upstream)?;
            CommitId(gix::ObjectId::empty_tree(repo.object_hash()).to_string())
        } else {
            head_commit(&repo)?
        };
        let options = branch_merge_options(&repo)?;
        // git checks out the upstream on an unborn branch, whatever the strategy.
        if !unborn
            && let Some((branch, words)) = &options
            && let Some(strategy) = merge_commit_strategy(words)
        {
            return Err(GitSyncError::MergeCommitStrategy {
                branch: branch.clone(),
                strategy,
            });
        }
        let mut merge = MERGE_FF.args.to_vec();
        // The command line overrides the branch's options and leaves the rest of
        // them, such as `--verify-signatures`, in force. The flag is given only
        // here because a git older than 2.27 fails on it, and such a git fails on
        // the configured `--autostash` too.
        if options.is_some_and(|(_, words)| merges_with_autostash(&words)) {
            merge.push("--no-autostash");
        }
        // The commit itself, so that the check below is against what was merged.
        // gix resolves no `@{u}` on a branch without a commit, and git does.
        let target = CommitId(run_git(
            self.scope,
            repo_root,
            MERGE_FF.label,
            &["rev-parse", "--verify", &upstream],
        )?);
        merge.push(&target.0);
        run_git(self.scope, repo_root, MERGE_FF.label, &merge)?;
        let new_head = head_commit(&repo)?;

        // git exits 0 for other endings than a fast-forward, and a hook can move
        // the branch after one.
        if new_head != target {
            return Err(GitSyncError::NotFastForwarded {
                before: old_head,
                now: new_head,
                remote: target,
            });
        }

        Ok(FastForwardResult::Advanced {
            from: old_head,
            to: new_head,
            // The branch had no commit of its own, so it moved by exactly these.
            commit_count: behind,
        })
    }

    fn diff_commits(
        &self,
        repo_root: &Path,
        from: &CommitId,
        to: &CommitId,
    ) -> Result<Vec<ChangedFile>, GitSyncError> {
        // git reads the user's settings here, such as the submodules they have it
        // ignore and the order they want. `--no-renames` overrides
        // `diff.renames`, since a rename pairs two paths that can name different
        // packages.
        // Without `-z` git quotes a path by `core.quotePath`, and one with a
        // newline, a tab, a quote or a backslash whatever that says.
        let output = git_stdout(
            self.scope,
            repo_root,
            DIFF_NAME_STATUS,
            &[
                "diff",
                "--name-status",
                "--no-renames",
                "-z",
                &from.0,
                &to.0,
            ],
        )?;
        parse_name_status(&output).ok_or_else(|| {
            let output = String::from_utf8_lossy(&output);
            git_sync_err(DIFF_NAME_STATUS, format!("unexpected output {output:?}"))
        })
    }
}

// Refuse a merge of `upstream` into a branch with no commit when a local file is
// where one of its files goes.
//
// `git merge` on such a branch replaces an ignored file whatever
// `--no-overwrite-ignore` says. `git checkout -B` does refuse, and skips
// `merge.verifySignatures`. With nothing staged, every file here is untracked or
// ignored, so any that is in the way holds content that is in no commit.
fn refuse_files_in_the_way(
    scope: ConfigScope,
    repo: &gix::Repository,
    repo_root: &Path,
    upstream: &str,
) -> Result<(), GitSyncError> {
    let failed = |e: &dyn std::fmt::Display| git_sync_err(MERGE_FF.label, e);
    let id = run_git(
        scope,
        repo_root,
        MERGE_FF.label,
        &["rev-parse", "--verify", upstream],
    )?;
    let tree = repo
        .rev_parse_single(id.as_str())
        .map_err(|e| failed(&e))?
        .object()
        .map_err(|e| failed(&e))?
        .peel_to_tree()
        .map_err(|e| failed(&e))?;
    let incoming = repo.index_from_tree(&tree.id).map_err(|e| failed(&e))?;

    let mut in_the_way = BTreeSet::new();
    for entry in incoming.entries() {
        let path = gix::path::from_bstr(entry.path(&incoming)).map_err(|e| failed(&e))?;
        if let Some(found) = in_the_way_of(repo_root, &path).map_err(|e| failed(&e))? {
            in_the_way.insert(found);
        }
    }
    if in_the_way.is_empty() {
        return Ok(());
    }
    let mut message = String::from(
        "The following local files would be overwritten by the pull. Move them first:",
    );
    for path in in_the_way {
        message.push_str("\n  ");
        message.push_str(&path.to_string_lossy());
    }
    Err(git_sync_err(MERGE_FF.label, message))
}

// What stands where the file `path` goes: a file or link in place of one of its
// directories, or anything but an empty directory at the path itself.
fn in_the_way_of(root: &Path, path: &Path) -> std::io::Result<Option<PathBuf>> {
    let mut at = PathBuf::new();
    for component in path.components() {
        at.push(component);
        // A link is what gets replaced, never what it points to.
        let found = match std::fs::symlink_metadata(root.join(&at)) {
            Ok(found) => found,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if !found.is_dir() {
            return Ok(Some(at));
        }
    }
    let holds_files = std::fs::read_dir(root.join(&at))?.next().is_some();
    Ok(holds_files.then_some(at))
}

// The upstream a branch's configuration names, whether or not it exists.
struct ConfiguredUpstream {
    branch: String,
    remote: String,
    // The branch on the remote, such as `main`.
    remote_branch: String,
    // The ref a fetch keeps it in, such as `refs/remotes/origin/main`, or
    // `None` when the remote's refspecs leave it out.
    tracking: Option<String>,
}

impl ConfiguredUpstream {
    // What this is once it is not on the remote. `name` is the branch it is of.
    fn gone(
        self,
        repo: &gix::Repository,
        name: &gix::refs::FullNameRef,
        stale_ref: Option<String>,
        unborn: bool,
    ) -> Result<MissingUpstream, GitSyncError> {
        Ok(MissingUpstream::UpstreamGone {
            branch: self.branch,
            remote: self.remote,
            remote_branch: self.remote_branch,
            stale_ref,
            pushed_to: matches!(pushed_ref(repo, name)?, PushedRef::Upstream),
            unborn,
        })
    }

    // `None` as well when the branch names its remote by URL, which leaves
    // nothing to compare with either. The URL can hold a credential, so it
    // stays out of every message.
    fn of(
        repo: &gix::Repository,
        name: &gix::refs::FullNameRef,
    ) -> Result<Option<Self>, GitSyncError> {
        let direction = gix::remote::Direction::Fetch;
        let Some(remote) = repo
            .branch_remote_name(name.shorten(), direction)
            .map(|remote| remote.as_bstr().to_string())
            .filter(|remote| is_remote(repo, remote))
        else {
            return Ok(None);
        };
        let Some(remote_ref) = repo
            .branch_remote_ref_name(name, direction)
            .transpose()
            .map_err(|e| git_sync_err("read upstream", e))?
        else {
            return Ok(None);
        };
        let tracking = repo
            .branch_remote_tracking_ref_name(name, direction)
            .transpose()
            .map_err(|e| git_sync_err("read upstream", e))?;
        let on_remote = RemoteBranch::new(remote, &remote_ref.as_bstr().to_string());
        Ok(Some(Self {
            branch: name.shorten().to_string(),
            remote: on_remote.remote,
            remote_branch: on_remote.branch,
            tracking: tracking.map(|tracking| tracking.as_bstr().to_string()),
        }))
    }
}

// The commit the last fetch found for the current branch's upstream, or `None`
// when the upstream was not on the remote.
//
// git leaves the middle field empty on the lines `git pull` would merge and
// writes `not-for-merge` on the others. An upstream the refspecs leave out is
// fetched too, and recorded here alone.
fn fetched_upstream(repo: &gix::Repository) -> Result<Option<String>, GitSyncError> {
    let fetched = std::fs::read(repo.git_dir().join("FETCH_HEAD"))
        .map_err(|e| git_sync_err("read FETCH_HEAD", e))?;
    Ok(String::from_utf8_lossy(&fetched).lines().find_map(|line| {
        let mut fields = line.split('\t');
        match (fields.next(), fields.next()) {
            (Some(commit), Some("")) => Some(commit.to_string()),
            _ => None,
        }
    }))
}

fn is_remote(repo: &gix::Repository, name: &str) -> bool {
    repo.remote_names().iter().any(|remote| *remote == name)
}

// A reference that cannot be read counts as there, so its error is reported
// rather than taken for a missing branch.
fn has_reference(repo: &gix::Repository, name: &str) -> bool {
    !matches!(repo.try_find_reference(name), Ok(None))
}

// Where `git push` sends a branch.
enum PushRemote {
    Named(String),
    // A URL, which can hold a credential, so it stays out of every message.
    Url,
}

impl PushRemote {
    fn name(self) -> Option<String> {
        match self {
            Self::Named(name) => Some(name),
            Self::Url => None,
        }
    }
}

// In git's order: the branch's push remote, `remote.pushDefault`, the branch's
// remote, the only remote, then `origin`. `None` when git has nowhere to push.
fn push_remote(repo: &gix::Repository, name: &gix::refs::FullNameRef) -> Option<PushRemote> {
    let direction = gix::remote::Direction::Push;
    let remote = repo
        .branch_remote_name(name.shorten(), direction)
        .map(|remote| remote.to_owned())
        .or_else(|| repo.remote_default_name(direction).map(Into::into))?;
    let configured = remote.as_bstr().to_string();
    if is_remote(repo, &configured) {
        return Some(PushRemote::Named(configured));
    }
    match remote {
        gix::remote::Name::Url(_) => Some(PushRemote::Url),
        gix::remote::Name::Symbol(_) => None,
    }
}

// The reference a `git push` of a branch updates.
enum PushedRef {
    // The upstream, or what git makes the upstream of a branch that has none.
    Upstream,
    Other {
        remote: String,
        reference: gix::refs::FullName,
    },
    // git's settings make it refuse.
    Refused,
    // No setting read here says.
    Unknown,
}

// Follows `git push`, not `@{push}`, which differs when the remote pushed to is
// not the upstream's. Under `push.default=simple` git then pushes to the branch's
// own name, while `@{push}` fails. Under `upstream` it refuses, while `@{push}`
// names the upstream.
//
// The answer decides what to count against and is never a reason not to push:
// whether a push goes ahead is git's to say.
fn pushed_ref(
    repo: &gix::Repository,
    name: &gix::refs::FullNameRef,
) -> Result<PushedRef, GitSyncError> {
    use gix::{push::Default as PushDefault, remote::Direction};

    let remote_name = |direction| {
        repo.branch_remote_name(name.shorten(), direction)
            .map(|remote| remote.as_bstr().to_owned())
            .or_else(|| repo.remote_default_name(direction))
    };
    let to_the_fetch_remote = remote_name(Direction::Push) == remote_name(Direction::Fetch);
    let upstream = repo
        .branch_remote_ref_name(name, Direction::Fetch)
        .transpose()
        .map_err(|e| git_sync_err("read upstream", e))?;
    if upstream.is_none() && to_the_fetch_remote {
        return Ok(PushedRef::Upstream);
    }

    let remote = match push_remote(repo, name) {
        Some(PushRemote::Named(remote)) => Some(remote),
        None if repo.remote_names().is_empty() && upstream.is_none() => {
            return Ok(PushedRef::Upstream);
        }
        Some(PushRemote::Url) | None => None,
    };
    let is_mirror = remote.as_deref().is_some_and(|remote| {
        let key = format!("remote.{remote}.mirror");
        repo.config_snapshot().boolean(key.as_str()) == Some(true)
    });
    // git then sends what the refspecs say, whatever `push.default` is. They bear on
    // each other, so working them out takes a copy of git's rules: the count is made
    // without them, and `sync status` says so.
    let has_refspecs = has_push_refspecs(repo, remote.as_deref())?;

    let reference = if is_mirror {
        name.to_owned()
    } else if has_refspecs {
        if to_the_fetch_remote {
            return Ok(PushedRef::Upstream);
        }
        name.to_owned()
    } else {
        let setting = repo.config_snapshot().string("push.default");
        let setting = match setting {
            None => PushDefault::Simple,
            Some(value) => {
                match gix::config::tree::Push::DEFAULT.try_into_default(value) {
                    Ok(setting) => setting,
                    // git fails on it in its own words.
                    Err(_) => return Ok(PushedRef::Unknown),
                }
            }
        };
        match setting {
            PushDefault::Nothing => return Ok(PushedRef::Refused),
            PushDefault::Upstream if to_the_fetch_remote => return Ok(PushedRef::Upstream),
            PushDefault::Upstream => return Ok(PushedRef::Refused),
            PushDefault::Simple
                if to_the_fetch_remote && upstream.as_ref().map(|u| u.as_ref()) != Some(name) =>
            {
                return Ok(PushedRef::Refused);
            }
            PushDefault::Simple | PushDefault::Current | PushDefault::Matching => name.to_owned(),
        }
    };
    if to_the_fetch_remote && upstream.as_ref() == Some(&reference) {
        return Ok(PushedRef::Upstream);
    }
    Ok(match remote {
        Some(remote) => PushedRef::Other { remote, reference },
        None => PushedRef::Unknown,
    })
}

fn has_push_refspecs(repo: &gix::Repository, remote: Option<&str>) -> Result<bool, GitSyncError> {
    let Some(remote) = remote else {
        return Ok(false);
    };
    let remote = find_remote(repo, remote)?;
    Ok(!remote.refspecs(gix::remote::Direction::Push).is_empty())
}

fn find_remote<'repo>(
    repo: &'repo gix::Repository,
    remote: &str,
) -> Result<gix::Remote<'repo>, GitSyncError> {
    repo.find_remote(remote)
        .map_err(|e| git_sync_err("read remote", e))
}

// Where a fetch from `remote` keeps its `reference`, or `None` when the remote's
// refspecs leave it out.
fn tracking_ref(
    repo: &gix::Repository,
    remote: &str,
    reference: &gix::refs::FullNameRef,
) -> Result<Option<gix::refs::FullName>, GitSyncError> {
    let remote = find_remote(repo, remote)?;
    let specs = remote.refspecs(gix::remote::Direction::Fetch);
    let group = gix::refspec::MatchGroup::from_fetch_specs(specs.iter().map(|spec| spec.to_ref()));
    let item = gix::refspec::match_group::Item {
        full_ref_name: reference.as_bstr(),
        target: None,
        object: None,
    };
    let matched = group.match_lhs(std::iter::once(item));
    Ok(matched
        .mappings
        .into_iter()
        .find_map(|mapping| gix::refs::FullName::try_from(mapping.rhs?.into_owned()).ok()))
}

// What a `git push` is run for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PushRun {
    // To learn what the push would do, changing nothing.
    Ask,
    Send,
}

impl PushRun {
    // Neither run names a remote or a refspec: git's settings choose both.
    fn args(self) -> Vec<&'static str> {
        let mut args = PUSH.args.to_vec();
        if self == Self::Ask {
            // The pre-push hook is the real push's to run, once.
            args.extend(["--dry-run", "--no-verify"]);
        }
        args
    }
}

// How a push ended for the current branch. `branch` is empty on a detached HEAD.
enum PushEnd {
    Sent,
    // git succeeded, and the branch is not among what it pushed.
    NotSent { branch: String },
    Rejected,
    Failed { branch: String, output: Output },
}

impl GixGitAdapter {
    // Runs the push, or the dry run that asks about it.
    //
    // Shells out because gix's transport layer (blocking-network-client)
    // doesn't automatically integrate with the user's SSH agent and
    // credential helpers the way the git CLI does.
    fn run_push(&self, repo_root: &Path, run: PushRun) -> Result<PushEnd, GitSyncError> {
        let output = git_output(self.scope, repo_root, PUSH.label, &run.args())?;

        // The porcelain status lines tell the endings apart rather than git's
        // messages, so this holds under any locale and leaves git's own error
        // text, which is relayed to the user, in their language.
        let stdout = String::from_utf8_lossy(&output.stdout);
        let repo = open_repo(self.scope, repo_root).ok();
        let current = repo.and_then(|repo| current_ref(&repo));
        let branch = current
            .as_deref()
            .map(|name| name.strip_prefix("refs/heads/").unwrap_or(name))
            .unwrap_or_default()
            .to_string();
        let current = current.as_deref();
        if !output.status.success() {
            // A detached HEAD has no branch to pull into, so it keeps the
            // generic failure.
            if current.is_some_and(|current| push_was_rejected(&stdout, current)) {
                return Ok(PushEnd::Rejected);
            }
            return Ok(PushEnd::Failed { branch, output });
        }
        // git exits 0 when its settings send other branches and not this one, as
        // `push.default=matching` does for a branch the remote lacks.
        if current.is_some_and(|current| !push_lists(&stdout, current)) {
            return Ok(PushEnd::NotSent { branch });
        }
        Ok(PushEnd::Sent)
    }

    // Whether a failed dry run got as far as the remote and failed there, not on
    // git's own settings.
    //
    // git exits 128 for both, and its words depend on the locale. With every
    // protocol disallowed it cannot connect, so it repeats a refusal of its own
    // and says something else in place of a failure to connect.
    fn failed_at_the_remote(
        &self,
        repo_root: &Path,
        failed: &Output,
    ) -> Result<bool, GitSyncError> {
        if failed.status.code() != Some(128) {
            return Ok(false);
        }
        Ok(self.push_without_connecting(repo_root)?.stderr != failed.stderr)
    }

    // A dry run that git keeps from reaching any remote. It fails either way: with
    // git's refusal when the settings make it refuse, and at connecting otherwise.
    fn push_without_connecting(&self, repo_root: &Path) -> Result<Output, GitSyncError> {
        git_command(self.scope, repo_root, &PushRun::Ask.args())
            .env("GIT_ALLOW_PROTOCOL", "none")
            .output()
            .map_err(|e| git_sync_err(PUSH.label, e))
    }

    // How many commits `revisions`, as `git rev-list` reads them, name.
    //
    // Both counts come from git because push and pull decide on them, and gix
    // answers differently in four cases. For a missing commit object git fails,
    // while gix takes it for the end of history and returns a count. git applies
    // `.git/info/grafts`. git fails for a `branch.<name>.merge` without
    // `refs/heads/`, and counts nothing for an upstream ref that names a tree.
    fn count_commits(&self, repo_root: &Path, revisions: &[&str]) -> Result<usize, GitSyncError> {
        let args = [&["rev-list", "--count"], revisions].concat();
        let count = run_git(self.scope, repo_root, REV_LIST_COUNT, &args)?;
        count
            .parse()
            .map_err(|_| git_sync_err(REV_LIST_COUNT, format!("unexpected output {count:?}")))
    }

    /// How many commits HEAD has and `other` lacks, then the reverse, or the
    /// error git gave, which for `@{u}` includes there being no upstream.
    fn ahead_behind(&self, repo_root: &Path, other: &str) -> Result<(usize, usize), GitSyncError> {
        let range = format!("HEAD...{other}");
        let args = ["rev-list", "--left-right", "--count", &range];
        let counts = run_git(self.scope, repo_root, AHEAD_BEHIND, &args)?;
        let mut parts = counts.split_whitespace().map(str::parse::<usize>);
        match (parts.next(), parts.next()) {
            (Some(Ok(ahead)), Some(Ok(behind))) => Ok((ahead, behind)),
            _ => Err(git_sync_err(
                AHEAD_BEHIND,
                format!("unexpected output {counts:?}"),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use test_common::{FIXTURE_TOKEN, assert_secret_free};

    // This returns this crate's own adapter, isolated.
    // `test_common::isolated_git_adapter` builds the adapter of the `selfie`
    // that test-common links, which is a different crate from the one these
    // tests compile.
    fn isolated() -> GixGitAdapter {
        GixGitAdapter {
            scope: ConfigScope::Isolated,
        }
    }

    // Run `git` with `args` in `path` as this crate's isolated adapter runs it.
    fn git(path: &Path, args: &[&str]) -> Result<String, GitSyncError> {
        run_git(ConfigScope::Isolated, path, "git", args)
    }

    // Create a temporary git repo, returning the tempdir handle and its path.
    // `gix::init` would read the developer's `init.defaultBranch`, so the repo
    // is created with isolated options instead.
    fn init_repo() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::TempDir::new().unwrap();
        gix::ThreadSafeRepository::init_opts(
            temp.path(),
            gix::create::Kind::WithWorktree,
            gix::create::Options::default(),
            gix::open::Options::isolated(),
        )
        .unwrap();
        let path = temp.path().to_path_buf();
        (temp, path)
    }

    // Create a temporary git repo with an empty initial commit, so a commit
    // made in it has a parent.
    fn init_repo_for_commits() -> (tempfile::TempDir, PathBuf) {
        let (temp, path) = init_repo();
        // gix, opened isolated, reads no identity from the environment, so the
        // repository carries one for the adapter's commits.
        configure_identity(&path);
        git(&path, &["commit", "--allow-empty", "-m", "initial"]).unwrap();
        (temp, path)
    }

    // git's own list decides which variables name a repository, so one it adds
    // fails here until selfie clears it too. An older git lists fewer.
    #[test]
    fn every_variable_git_ties_to_a_repository_is_cleared() {
        let (_temp, path) = init_repo();

        let listed = git(&path, &["rev-parse", "--local-env-vars"]).unwrap();

        assert!(listed.lines().any(|name| name == "GIT_DIR"), "{listed}");
        for name in listed
            .lines()
            .filter(|name| !name.starts_with("GIT_CONFIG"))
        {
            assert!(REPOSITORY_VARIABLES.contains(&name), "{name}");
        }
    }

    // ─── parse_name_status tests ────────────────────────────────────────────

    #[test]
    fn name_status_records_become_changed_files() {
        let changes = parse_name_status(b"A\0new\nline.yml\0M\0\xff.yml\0D\0 d \0T\0t\0").unwrap();

        let changes: Vec<_> = changes
            .iter()
            .map(|change| {
                (
                    change.path.as_os_str().as_encoded_bytes(),
                    change.change_type,
                )
            })
            .collect();
        assert_eq!(
            changes,
            [
                (&b"new\nline.yml"[..], ChangeType::Added),
                (b"\xff.yml", ChangeType::Modified),
                (b" d ", ChangeType::Deleted),
                (b"t", ChangeType::Modified),
            ]
        );
        assert!(parse_name_status(b"").unwrap().is_empty());
    }

    // A record selfie does not know fails the read, so no path is taken for a
    // status or left out unsaid.
    #[test]
    fn name_status_output_of_another_shape_is_refused() {
        for output in [
            &b"R100\0old.yml\0new.yml\0"[..],
            b"R100\0old.yml\0new.yml\0M\0a.yml\0",
            b"M\0a.yml",
            b"M\0",
            b"M\ta.yml\n",
            b"X\0a.yml\0",
        ] {
            assert!(parse_name_status(output).is_none(), "{output:?}");
        }
    }

    // ─── GitStatusProvider tests ─────────────────────────────────────────────

    #[test]
    fn non_git_directory_returns_not_in_repo() {
        let temp = tempfile::TempDir::new().unwrap();
        let result = isolated().status_for_directory(temp.path()).unwrap();
        assert!(!result.in_repo);
        assert!(result.files.is_empty());
    }

    // Discovery outside any repository is answered as "not a repository", not
    // as a failed operation.
    #[test]
    fn discovering_outside_a_repository_is_not_a_repo() {
        let temp = tempfile::TempDir::new().unwrap();
        match isolated().discover_repo(temp.path()) {
            Err(GitSyncError::NotARepo { path }) => assert_eq!(path, temp.path()),
            other => panic!("expected NotARepo, got {other:?}"),
        }
    }

    // A path that is missing, or is a file, is not in a repository either.
    #[test]
    fn discovering_from_a_missing_path_or_a_file_is_not_a_repo() {
        let temp = tempfile::TempDir::new().unwrap();
        let file = temp.path().join("file");
        std::fs::write(&file, "x").unwrap();

        for path in [temp.path().join("missing"), file] {
            match isolated().discover_repo(&path) {
                Err(GitSyncError::NotARepo { path: reported }) => assert_eq!(reported, path),
                other => panic!("expected NotARepo for {path:?}, got {other:?}"),
            }
            let status = isolated().status_for_directory(&path).unwrap();
            assert!(!status.in_repo, "{path:?}");
        }
    }

    #[test]
    fn git_repo_detected_as_in_repo() {
        let (_temp, path) = init_repo();
        let result = isolated().status_for_directory(&path).unwrap();
        assert!(result.in_repo);
    }

    #[test]
    fn untracked_file_detected() {
        let (_temp, path) = init_repo();
        let file_path = path.join("untracked.yml");
        fs::write(&file_path, "name: untracked\n").unwrap();

        let result = isolated().status_for_directory(&path).unwrap();

        assert!(result.in_repo);
        assert_eq!(result.status_for_file(&file_path), GitFileStatus::Untracked);
    }

    // ─── GitSyncProvider tests ───────────────────────────────────────────────

    #[test]
    fn discover_repo_not_found() {
        let temp = tempfile::TempDir::new().unwrap();
        assert!(isolated().discover_repo(temp.path()).is_err());
    }

    #[test]
    fn discover_repo_finds_root() {
        let (_temp, path) = init_repo();
        let info = isolated().discover_repo(&path).unwrap();

        let expected = std::fs::canonicalize(&path).unwrap();
        assert_eq!(info.root, expected);
    }

    #[test]
    fn repo_status_clean() {
        let (_temp, path) = init_repo();
        let status = isolated().repo_status(&path).unwrap();
        assert!(status.is_clean());
    }

    #[test]
    fn repo_status_detects_untracked() {
        let (_temp, path) = init_repo();
        fs::write(path.join("new.yml"), "name: new\n").unwrap();

        assert_eq!(
            changes(&path),
            [PathChange::new("new.yml", ChangeType::Added, false)]
        );
    }

    // A directory in the working tree that cannot be read fails both statuses,
    // rather than leaving its files out and reporting the rest. A readable
    // untracked file beside it shows the walk ran and found something.
    #[test]
    fn an_unreadable_directory_fails_the_status() {
        if nix::unistd::Uid::effective().is_root() {
            return;
        }
        let (_temp, path) = init_repo();
        fs::write(path.join("seen.yml"), "x").unwrap();
        let locked = path.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("hidden.yml"), "x").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let sync = isolated().repo_status(&path);
        let status = isolated().status_for_directory(&path);

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        let expected = "1 directory in the working tree could not be read";
        match sync {
            Err(GitSyncError::OperationFailed { message, .. }) => {
                assert_eq!(message.as_str(), expected);
            }
            other => panic!("expected the sync status to fail, got {other:?}"),
        }
        match status {
            Err(GitStatusError::StatusError(message)) => assert_eq!(message.as_str(), expected),
            other => panic!("expected the directory status to fail, got {other:?}"),
        }
        // The control: with the directory readable, the same status sees both.
        assert_eq!(
            changes(&path),
            [
                PathChange::new("locked/hidden.yml", ChangeType::Added, false),
                PathChange::new("seen.yml", ChangeType::Added, false),
            ]
        );
    }

    // A new directory of dotfile sources is reported file by file, since a
    // commit records index paths and a directory is never one.
    #[test]
    fn a_new_directory_reports_each_file_untracked() {
        let (_temp, path) = init_repo_for_commits();
        fs::create_dir_all(path.join("packages/nvim/lua")).unwrap();
        fs::write(path.join("packages/nvim/lua/init.lua"), "-- a\n").unwrap();
        fs::write(path.join("packages/nvim/lua/keys.lua"), "-- b\n").unwrap();

        assert_eq!(
            changes(&path),
            [
                PathChange::new("packages/nvim/lua/init.lua", ChangeType::Added, false),
                PathChange::new("packages/nvim/lua/keys.lua", ChangeType::Added, false),
            ]
        );
    }

    // A clone in the working tree cannot be recorded, whether it has a commit or not
    // and whether it is staged or not, nor can one that is staged and not checked out. A
    // submodule HEAD has can be, and so can a directory that is no repository, one in a
    // tracked file's place included.
    #[test]
    fn a_nested_repository_is_unrecordable_unless_head_has_it_as_a_submodule() {
        let (_temp, path) = init_repo_for_commits();
        for clone in [
            "unborn", "tmux/tpm", "staged", "module", "added", "replaced",
        ] {
            fs::create_dir_all(path.join(clone)).unwrap();
            git(&path.join(clone), &["init", "-q"]).unwrap();
            if clone != "unborn" {
                commit_empty(&path.join(clone));
            }
        }
        fs::write(path.join("swapped"), "x").unwrap();
        let replaced = path.join("replaced");
        fs::rename(&replaced, path.join("aside")).unwrap();
        fs::write(&replaced, "x").unwrap();
        git(&path, &["add", "module", "swapped", "replaced"]).unwrap();
        git(&path, &["commit", "-q", "-m", "module"]).unwrap();
        commit_empty(&path.join("module"));
        fs::remove_file(&replaced).unwrap();
        fs::rename(path.join("aside"), &replaced).unwrap();
        git(&path, &["add", "staged", "added", "replaced"]).unwrap();
        // What is left of a submodule that is not checked out is an empty directory.
        for emptied in ["added", "replaced"] {
            fs::remove_dir_all(path.join(emptied)).unwrap();
            fs::create_dir(path.join(emptied)).unwrap();
        }
        fs::remove_file(path.join("swapped")).unwrap();
        fs::create_dir(path.join("swapped")).unwrap();
        fs::write(path.join("swapped/file"), "x").unwrap();
        fs::create_dir(path.join("plain")).unwrap();
        fs::write(path.join("plain/file"), "x").unwrap();

        let found: Vec<_> = changes(&path)
            .into_iter()
            .map(|change| (change.path, change.kind, change.unrecordable))
            .collect();

        let nested = Some(Unrecordable::NestedRepository);
        assert_eq!(
            found,
            [
                (PathBuf::from("added"), ChangeType::Added, nested),
                (PathBuf::from("module"), ChangeType::Modified, None),
                (PathBuf::from("plain/file"), ChangeType::Added, None),
                (PathBuf::from("replaced"), ChangeType::Modified, nested),
                (PathBuf::from("staged"), ChangeType::Added, nested),
                (PathBuf::from("swapped"), ChangeType::Deleted, None),
                (PathBuf::from("swapped/file"), ChangeType::Added, None),
                (PathBuf::from("tmux/tpm"), ChangeType::Added, nested),
                (PathBuf::from("unborn"), ChangeType::Added, nested),
            ]
        );
    }

    // The kinds the status gives are those of the commit made from it. A path that only
    // the index changes is told apart, and stays staged beside another staged file.
    #[test]
    fn a_commit_records_the_kinds_the_status_gave() {
        use ChangeType::{Added, Deleted, Modified};

        let (_temp, path) = init_repo_for_commits();
        let write = |file: &str, text: &str| fs::write(path.join(file), text).unwrap();
        fs::create_dir(path.join("dir")).unwrap();
        for file in [
            "restored", "uncached", "edited", "mode", "gone", "swapped", "emptied", "dir/a",
            "beside",
        ] {
            write(file, "one\n");
        }
        git(&path, &["add", "."]).unwrap();
        git(&path, &["commit", "-q", "-m", "files"]).unwrap();
        for file in ["restored", "edited", "mode", "ghost", "beside"] {
            write(file, "two\n");
        }
        git(&path, &["add", "."]).unwrap();
        git(&path, &["rm", "-q", "--cached", "uncached"]).unwrap();
        write("restored", "one\n");
        write("edited", "six\n");
        write("mode", "one\n");
        fs::set_permissions(path.join("mode"), fs::Permissions::from_mode(0o755)).unwrap();
        for file in ["ghost", "gone", "swapped", "emptied"] {
            fs::remove_file(path.join(file)).unwrap();
        }
        fs::create_dir_all(path.join("swapped/clone")).unwrap();
        write("swapped/file", "x");
        fs::create_dir_all(path.join("emptied/clone")).unwrap();
        for clone in ["swapped/clone", "emptied/clone"] {
            git(&path.join(clone), &["init", "-q"]).unwrap();
            commit_empty(&path.join(clone));
        }
        fs::remove_dir_all(path.join("dir")).unwrap();
        write("dir", "x");
        write("new", "x");

        let (listed, left): (Vec<_>, Vec<_>) = changes(&path)
            .into_iter()
            .filter(|change| change.path != Path::new("beside"))
            .partition(|change| change.unrecordable.is_none());
        let left: Vec<_> = left
            .iter()
            .map(|change| (change.path.to_str().unwrap(), change.unrecordable))
            .collect();
        let (nested, staged) = (
            Some(Unrecordable::NestedRepository),
            Some(Unrecordable::OnlyStaged),
        );
        assert_eq!(
            left,
            [
                ("emptied/clone", nested),
                ("ghost", staged),
                ("restored", staged),
                ("swapped/clone", nested),
                ("uncached", Some(Unrecordable::RemovedFromIndex)),
            ]
        );
        assert_eq!(
            listed,
            [
                PathChange::new("dir", Added, false),
                PathChange::new("dir/a", Deleted, false),
                PathChange::new("edited", Modified, true),
                PathChange::new("emptied", Deleted, false),
                PathChange::new("gone", Deleted, false),
                PathChange::new("mode", Modified, true),
                PathChange::new("new", Added, false),
                PathChange::new("swapped", Deleted, false),
                PathChange::new("swapped/file", Added, false),
            ]
        );

        isolated().stage_files(&path, &listed).unwrap();
        isolated().commit(&path, &listed, "x").unwrap();
        assert_eq!(
            head_changes(&path),
            "A\tdir\nD\tdir/a\nM\tedited\nD\temptied\nD\tgone\nM\tmode\nA\tnew\nD\tswapped\n\
             A\tswapped/file"
        );
        let staged = git(&path, &["diff", "--cached", "--name-only"]).unwrap();
        assert_eq!(staged, "beside\nghost\nrestored\nuncached");
    }

    // What the index holds for a submodule that is not checked out is what a commit
    // records, so it is no leftover of the index alone.
    #[test]
    fn a_commit_staged_for_a_submodule_that_is_not_checked_out_is_recorded() {
        let (_temp, path) = init_repo_for_commits();
        let at = |commit: char| format!("160000,{},module", commit.to_string().repeat(40));
        let stage = |commit| {
            git(
                &path,
                &["update-index", "--add", "--cacheinfo", &at(commit)],
            )
            .unwrap();
        };
        fs::create_dir(path.join("module")).unwrap();
        stage('1');
        git(&path, &["commit", "-q", "-m", "module"]).unwrap();
        stage('2');

        assert_eq!(
            changes(&path),
            [PathChange {
                submodule: true,
                ..PathChange::new("module", ChangeType::Modified, true)
            }]
        );
    }

    // A file that changed since it was listed makes no commit of something else.
    #[test]
    fn a_commit_that_would_not_do_what_was_listed_is_not_made() {
        let listed = [
            PathChange::new("packages/bar.yml", ChangeType::Modified, false),
            PathChange::new("packages/foo/rc", ChangeType::Modified, false),
        ];
        let paths = listed.each_ref().map(|change| change.path.clone());
        let edit = |path: &Path| {
            for file in &paths {
                fs::write(path.join(file), "edited\n").unwrap();
            }
        };
        let removed: fn(&Path) = |file| fs::remove_file(file).unwrap();
        let reverted: fn(&Path) = |file| fs::write(file, "a\n").unwrap();
        for change in [removed, reverted] {
            let (_temp, path) = nested_repo();
            edit(&path);
            change(&path.join("packages/foo/rc"));
            let before = head(&path);
            isolated().stage_files(&path, &listed).unwrap();

            let result = isolated().commit(&path, &listed, "x");

            assert!(
                matches!(&result, Err(GitSyncError::NotAsListed { path }) if *path == paths[1]),
                "{result:?}"
            );
            assert_eq!(head(&path), before);
        }
    }

    fn commit_empty(repo: &Path) {
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        let commit = ["commit", "-q", "--allow-empty", "-m", "x"];
        git(repo, &[&identity[..], &commit].concat()).unwrap();
    }

    // A tracked file whose directory is replaced by a link, here to a directory
    // holding a key, still stats through the link. Staging it would read
    // through the link, so git refuses, and the index keeps what it had.
    #[test]
    fn a_path_beyond_a_symlink_is_refused_and_nothing_is_staged() {
        let (_temp, path) = init_repo_for_commits();
        fs::create_dir_all(path.join("ssh")).unwrap();
        fs::write(path.join("ssh/config"), "Host a\n").unwrap();
        git(&path, &["add", "ssh/config"]).unwrap();
        git(&path, &["commit", "-m", "add ssh config"]).unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        fs::write(outside.path().join("config"), "k7Qz-private-ssh-config\n").unwrap();
        fs::remove_dir_all(path.join("ssh")).unwrap();
        std::os::unix::fs::symlink(outside.path(), path.join("ssh")).unwrap();

        let result = isolated().stage_files(
            &path,
            &[PathChange::new("ssh/config", ChangeType::Modified, false)],
        );

        assert!(
            matches!(
                &result,
                Err(GitSyncError::OperationFailed {
                    operation: "git add",
                    ..
                })
            ),
            "{result:?}"
        );
        assert_eq!(
            git(&path, &["cat-file", "-p", ":ssh/config"]).unwrap(),
            "Host a"
        );
    }

    // git reuses an index's cached subtree ids when it writes a tree, so an
    // index whose entries changed under a still-valid cache makes the user's
    // next `git commit` record the old subtree, silently reverting selfie's
    // commit. The fixture's own `git commit` populates that cache.
    #[test]
    fn a_later_git_commit_keeps_what_selfie_committed() {
        let (_temp, path) = nested_repo();
        fs::write(path.join("packages/foo/rc"), "b\n").unwrap();
        stage_and_commit(&path, &["packages/foo/rc"]).unwrap();

        fs::write(path.join("notes.txt"), "note\n").unwrap();
        git(&path, &["add", "notes.txt"]).unwrap();
        git(&path, &["commit", "-m", "the user's own commit"]).unwrap();

        assert_eq!(head_changes(&path), "A\tnotes.txt");
        assert_eq!(git(&path, &["show", "HEAD:packages/foo/rc"]).unwrap(), "b");
    }

    // An intent-to-add entry left in place makes git leave the path out of the
    // next tree it writes, so the user's next commit would delete it.
    #[test]
    fn an_intent_to_add_path_survives_the_users_next_commit() {
        let (_temp, path) = nested_repo();
        fs::write(path.join("packages/foo/new"), "n\n").unwrap();
        git(&path, &["add", "-N", "packages/foo/new"]).unwrap();
        stage_and_commit(&path, &["packages/foo/new"]).unwrap();

        fs::write(path.join("notes.txt"), "note\n").unwrap();
        git(&path, &["add", "notes.txt"]).unwrap();
        git(&path, &["commit", "-m", "the user's own commit"]).unwrap();

        assert_eq!(head_changes(&path), "A\tnotes.txt");
    }

    // The new content is a different size from the old, because git trusts a
    // size mismatch without rehashing: a stale stat then reads as a change.
    #[test]
    fn a_staged_file_does_not_read_as_modified() {
        let (_temp, path) = init_repo_for_commits();
        fs::write(path.join("foo.yml"), "name: foo\n").unwrap();
        git(&path, &["add", "foo.yml"]).unwrap();
        git(&path, &["commit", "-m", "add foo"]).unwrap();
        fs::write(path.join("foo.yml"), "name: foo\n# a longer body\n").unwrap();
        fs::write(path.join("new.yml"), "name: new\n").unwrap();

        isolated()
            .stage_files(&path, &untracked(["foo.yml", "new.yml"]))
            .unwrap();

        // Unstaged changes only: anything here means the index disagrees with a
        // working tree that matches it.
        assert_eq!(git(&path, &["diff-files", "--name-only"]).unwrap(), "");
        assert_eq!(
            git(&path, &["status", "--porcelain"]).unwrap(),
            "M  foo.yml\nA  new.yml"
        );
    }

    // The link points outside the repository at bytes that must never reach a
    // blob, as a link to a private key would.
    #[test]
    fn a_symlink_is_staged_as_a_link_not_as_what_it_names() {
        let (_temp, path) = init_repo_for_commits();
        let outside = tempfile::TempDir::new().unwrap();
        let secret = outside.path().join("id_key");
        fs::write(&secret, "k7Qz-private-key-bytes\n").unwrap();
        std::os::unix::fs::symlink(&secret, path.join("link")).unwrap();

        isolated().stage_files(&path, &untracked(["link"])).unwrap();

        let entry = git(&path, &["ls-files", "-s", "link"]).unwrap();
        assert!(entry.starts_with("120000 "), "staged as {entry:?}");
        let blob = git(&path, &["cat-file", "-p", ":link"]).unwrap();
        assert_eq!(blob, secret.to_str().unwrap());
    }

    // A dangling link is still a link: reading through it finds nothing, and a
    // stage that followed it would remove a tracked link from the index.
    #[test]
    fn a_dangling_symlink_stays_staged() {
        let (_temp, path) = init_repo_for_commits();
        std::os::unix::fs::symlink(path.join("nowhere"), path.join("dangling")).unwrap();
        git(&path, &["add", "dangling"]).unwrap();
        git(&path, &["commit", "-m", "add link"]).unwrap();

        isolated()
            .stage_files(&path, &untracked(["dangling"]))
            .unwrap();

        let entry = git(&path, &["ls-files", "-s", "dangling"]).unwrap();
        assert!(entry.starts_with("120000 "), "staged as {entry:?}");
        assert_eq!(git(&path, &["status", "--porcelain"]).unwrap(), "");
    }

    // A fifo has no blob, and git leaves one out rather than wait on it. The
    // regular file beside it is still staged.
    #[test]
    fn a_fifo_is_left_unstaged() {
        let (_temp, path) = init_repo_for_commits();
        fs::write(path.join("a.yml"), "name: a\n").unwrap();
        nix::unistd::mkfifo(&path.join("pipe"), nix::sys::stat::Mode::S_IRWXU).unwrap();

        isolated()
            .stage_files(&path, &untracked(["a.yml", "pipe"]))
            .unwrap();

        assert_eq!(git(&path, &["ls-files"]).unwrap(), "a.yml");
    }

    // A clean filter is how a git-crypt repository keeps plaintext out of
    // history. This one upper-cases, so the blob shows whether it ran.
    #[test]
    fn a_clean_filter_decides_the_staged_blob() {
        let (_temp, path) = init_repo_for_commits();
        fs::write(path.join(".gitattributes"), "*.secret filter=shout\n").unwrap();
        git(&path, &["config", "filter.shout.clean", "tr a-z A-Z"]).unwrap();
        git(&path, &["config", "filter.shout.smudge", "cat"]).unwrap();
        fs::write(path.join("token.secret"), "plaintext\n").unwrap();

        isolated()
            .stage_files(&path, &untracked(["token.secret"]))
            .unwrap();

        assert_eq!(
            git(&path, &["cat-file", "-p", ":token.secret"]).unwrap(),
            "PLAINTEXT"
        );
    }

    // `x*.yml` is a file name, not a pattern: `xa.yml` beside it must stay
    // untracked.
    #[test]
    fn a_name_with_a_glob_character_stages_only_itself() {
        let (_temp, path) = init_repo_for_commits();
        fs::write(path.join("x*.yml"), "s\n").unwrap();
        fs::write(path.join("xa.yml"), "t\n").unwrap();

        isolated()
            .stage_files(&path, &untracked(["x*.yml"]))
            .unwrap();

        assert_eq!(git(&path, &["ls-files"]).unwrap(), "x*.yml");
    }

    // `git add --all` with no paths stages the whole tree, so an empty list
    // must never reach git.
    #[test]
    fn staging_no_paths_changes_nothing() {
        let (_temp, path) = init_repo_for_commits();
        fs::write(path.join("a.yml"), "name: a\n").unwrap();

        isolated().stage_files(&path, &[]).unwrap();

        assert_eq!(git(&path, &["ls-files"]).unwrap(), "");
    }

    // A freshly filled dotfiles repository can push thousands of files in one
    // group, and their names together exceed what a command line may hold: 1 MiB
    // on macOS and 2 MiB on Linux by default. The names here come to over 3 MiB.
    // The untracked file beside them shows that only named paths are staged.
    #[test]
    fn a_group_longer_than_a_command_line_is_staged() {
        let (_temp, path) = init_repo_for_commits();
        let below: PathBuf = ["a", "b", "c"]
            .iter()
            .map(|name| name.repeat(200))
            .collect();
        fs::create_dir_all(path.join(&below)).unwrap();
        let files: Vec<PathBuf> = (0..4000)
            .map(|n| below.join(format!("{n:0>200}")))
            .collect();
        for file in &files {
            fs::write(path.join(file), "").unwrap();
        }
        fs::write(path.join("notes.txt"), "note\n").unwrap();
        let length: usize = files.iter().map(|file| file.as_os_str().len()).sum();
        assert!(length > 3 * 1024 * 1024, "{length}");

        isolated().stage_files(&path, &untracked(&files)).unwrap();

        let staged = git(&path, &["ls-files"]).unwrap();
        assert_eq!(staged.lines().map(PathBuf::from).collect::<Vec<_>>(), files);
    }

    // Each path reaches git as it is, whatever characters it holds: git reads a
    // list of paths with its own quoting rules unless it is told not to, and a
    // newline would end a path in one that is read line by line.
    #[test]
    fn a_name_git_would_quote_is_staged_as_itself() {
        let (_temp, path) = init_repo_for_commits();
        let names = [
            "\"quoted\"",
            "#hash",
            "-dash",
            ":(top)magic",
            "trailing space ",
            "back\\slash",
            "new\nline",
        ];
        for name in names {
            fs::write(path.join(name), "x\n").unwrap();
        }
        fs::write(path.join("line"), "not named\n").unwrap();

        isolated().stage_files(&path, &untracked(names)).unwrap();

        let staged = git(&path, &["ls-files", "-z"]).unwrap();
        let mut staged: Vec<&str> = staged.split_terminator('\0').collect();
        staged.sort_unstable();
        let mut expected = names;
        expected.sort_unstable();
        assert_eq!(staged, expected);
    }

    #[test]
    fn stage_files_works() {
        let (_temp, path) = init_repo_for_commits();
        fs::write(path.join("test.yml"), "name: test\n").unwrap();

        isolated()
            .stage_files(&path, &untracked(["test.yml"]))
            .unwrap();

        // On an unborn branch, so HEAD has nothing and the file is added.
        assert_eq!(
            changes(&path),
            [PathChange::new("test.yml", ChangeType::Added, true)]
        );
    }

    // A packages repository in the nested layout, committed once, as sync
    // push finds it.
    fn nested_repo() -> (tempfile::TempDir, PathBuf) {
        let (temp, path) = init_repo_for_commits();
        fs::create_dir_all(path.join("packages/foo")).unwrap();
        fs::write(path.join("packages/foo.yml"), "name: foo\n").unwrap();
        fs::write(path.join("packages/foo/rc"), "a\n").unwrap();
        fs::write(path.join("packages/foo/old"), "old\n").unwrap();
        fs::write(path.join("packages/bar.yml"), "name: bar\n").unwrap();
        git(&path, &["add", "-A"]).unwrap();
        git(&path, &["commit", "-m", "init"]).unwrap();
        (temp, path)
    }

    // `files` as a status lists new files that nobody has staged.
    fn untracked<P: Into<PathBuf>>(files: impl IntoIterator<Item = P>) -> Vec<PathChange> {
        files
            .into_iter()
            .map(|file| PathChange::new(file, ChangeType::Added, false))
            .collect()
    }

    // Stages and commits `files` as sync push does, through the adapter alone.
    fn stage_and_commit(path: &Path, files: &[&str]) -> Result<CommitId, GitSyncError> {
        let files: Vec<PathChange> = changes(path)
            .into_iter()
            .filter(|change| files.iter().any(|file| change.path == Path::new(file)))
            .collect();
        isolated().stage_files(path, &files)?;
        isolated().commit(path, &files, "chore(foo): update dotfile")
    }

    fn head(path: &Path) -> String {
        git(path, &["rev-parse", "HEAD"]).unwrap()
    }

    // What the commit at HEAD changed, as git reports it.
    fn head_changes(path: &Path) -> String {
        git(path, &["diff", "--name-status", "HEAD~1", "HEAD"]).unwrap()
    }

    // Every path and blob in a commit's tree, so a comparison sees any path
    // that was dropped, not only the ones the diff names.
    fn tree_listing(path: &Path, rev: &str) -> Vec<String> {
        git(path, &["ls-tree", "-r", rev])
            .unwrap()
            .lines()
            .map(String::from)
            .collect()
    }

    // The nested layout is where a commit built from the whole index deletes
    // every file: the commit has to change the one path and leave every other
    // entry, nested or not, exactly as the parent had it.
    #[test]
    fn commit_over_a_nested_path_changes_only_that_path() {
        let (_temp, path) = nested_repo();
        fs::write(path.join("packages/foo/rc"), "b\n").unwrap();

        stage_and_commit(&path, &["packages/foo/rc"]).unwrap();

        assert_eq!(head_changes(&path), "M\tpackages/foo/rc");
        let before = tree_listing(&path, "HEAD~1");
        let after = tree_listing(&path, "HEAD");
        let unchanged = |listing: &[String]| -> Vec<String> {
            listing
                .iter()
                .filter(|line| !line.ends_with("\tpackages/foo/rc"))
                .cloned()
                .collect()
        };
        assert_eq!(after.len(), before.len());
        assert_eq!(unchanged(&after), unchanged(&before));
        assert_eq!(git(&path, &["status", "--porcelain"]).unwrap(), "");
    }

    // The user's own staged work, an addition and a deletion, both of paths
    // selfie does not name. Neither may ride in selfie's commit, and both must
    // still be staged afterwards.
    #[test]
    fn commit_leaves_what_the_user_staged_out() {
        let (_temp, path) = nested_repo();
        fs::write(path.join("notes.txt"), "note\n").unwrap();
        git(&path, &["add", "notes.txt"]).unwrap();
        git(&path, &["rm", "-q", "--cached", "packages/bar.yml"]).unwrap();
        fs::write(path.join("packages/foo/rc"), "b\n").unwrap();

        stage_and_commit(&path, &["packages/foo/rc"]).unwrap();

        assert_eq!(head_changes(&path), "M\tpackages/foo/rc");
        let status = git(&path, &["status", "--porcelain"]).unwrap();
        assert!(status.contains("A  notes.txt"), "status: {status}");
        assert!(status.contains("D  packages/bar.yml"), "status: {status}");
    }

    // A path selfie names and deleted is removed; its sibling in the same
    // directory is not. The group names the unchanged sibling too, as a
    // package's group does, so the removal must come from the named path.
    #[test]
    fn commit_records_a_deletion_selfie_staged() {
        let (_temp, path) = nested_repo();
        fs::remove_file(path.join("packages/foo/old")).unwrap();

        stage_and_commit(&path, &["packages/foo/old", "packages/foo/rc"]).unwrap();

        assert_eq!(head_changes(&path), "D\tpackages/foo/old");
        assert!(
            tree_listing(&path, "HEAD")
                .iter()
                .any(|line| line.ends_with("\tpackages/foo/rc"))
        );
    }

    // `git rm` takes a path out of the index and the working tree alike, so
    // git has nothing to match it against. The group also names a modified
    // file, which must still be staged and committed beside the removal.
    #[test]
    fn a_path_removed_with_git_rm_is_committed_as_removed() {
        let (_temp, path) = nested_repo();
        git(&path, &["rm", "-q", "packages/bar.yml"]).unwrap();
        fs::write(path.join("packages/foo/rc"), "b\n").unwrap();

        stage_and_commit(&path, &["packages/bar.yml", "packages/foo/rc"]).unwrap();

        assert_eq!(
            head_changes(&path),
            "D\tpackages/bar.yml\nM\tpackages/foo/rc"
        );
    }

    // A commit names paths, so a staged rename has to be reported as both of
    // them: grouped by its new path alone, the old one stays in the tree.
    #[test]
    fn a_staged_rename_reports_both_paths() {
        let (_temp, path) = nested_repo();
        git(&path, &["mv", "packages/bar.yml", "packages/baz.yml"]).unwrap();

        assert_eq!(
            changes(&path),
            [
                PathChange::new("packages/bar.yml", ChangeType::Deleted, true),
                PathChange::new("packages/baz.yml", ChangeType::Added, true),
            ]
        );
    }

    // `git rm` leaves the path in neither the index nor the working tree, so
    // it is a staged deletion, which sync does not try to read.
    #[test]
    fn a_path_removed_with_git_rm_is_a_staged_deletion() {
        let (_temp, path) = nested_repo();
        git(&path, &["rm", "-q", "packages/bar.yml"]).unwrap();

        assert_eq!(
            changes(&path),
            [PathChange::new(
                "packages/bar.yml",
                ChangeType::Deleted,
                true
            )]
        );
    }

    // gix reports a file gone from disk as an index-to-worktree modification.
    // It is one entry, a deletion, never also a modification to read.
    #[test]
    fn a_file_removed_from_disk_is_one_unstaged_deletion() {
        let (_temp, path) = nested_repo();
        fs::remove_file(path.join("packages/bar.yml")).unwrap();

        assert_eq!(
            changes(&path),
            [PathChange::new(
                "packages/bar.yml",
                ChangeType::Deleted,
                false
            )]
        );
    }

    // A case-only rename is a deletion of the old spelling and an addition of
    // the new one, even on a volume that finds the old spelling by its case.
    #[test]
    fn a_case_only_rename_is_a_deletion_and_an_addition() {
        let (_temp, path) = nested_repo();
        git(&path, &["mv", "packages/bar.yml", "packages/Bar.yml"]).unwrap();

        assert_eq!(
            changes(&path),
            [
                PathChange::new("packages/Bar.yml", ChangeType::Added, true),
                PathChange::new("packages/bar.yml", ChangeType::Deleted, true),
            ]
        );
    }

    // Files where HEAD has a submodule are new: HEAD holds nothing below a
    // submodule, and its commit is not in this repository.
    #[test]
    fn files_where_head_has_a_submodule_are_added() {
        let (_temp, path) = nested_repo();
        let elsewhere = "1234567890123456789012345678901234567890";
        git(
            &path,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{elsewhere},nvim"),
            ],
        )
        .unwrap();
        git(&path, &["commit", "-q", "-m", "submodule"]).unwrap();
        git(&path, &["rm", "-q", "--cached", "nvim"]).unwrap();
        fs::create_dir(path.join("nvim")).unwrap();
        fs::write(path.join("nvim/init.lua"), "x\n").unwrap();

        assert_eq!(
            changes(&path),
            [
                PathChange::new("nvim", ChangeType::Deleted, true),
                PathChange::new("nvim/init.lua", ChangeType::Added, false),
            ]
        );
    }

    // Staging from a subdirectory reads and stages each path against the
    // working tree, so a new file is staged rather than taken for gone, and an
    // edited one is found.
    #[test]
    fn staging_from_a_subdirectory_reads_the_working_tree() {
        let (_temp, path) = nested_repo();
        fs::write(path.join("packages/new.yml"), "name: new\n").unwrap();
        fs::write(path.join("packages/bar.yml"), "name: bar2\n").unwrap();

        isolated()
            .stage_files(
                &path.join("packages"),
                &[
                    PathChange::new("packages/bar.yml", ChangeType::Modified, false),
                    PathChange::new("packages/new.yml", ChangeType::Added, false),
                ],
            )
            .unwrap();

        assert_eq!(
            git(&path, &["diff", "--cached", "--name-only"]).unwrap(),
            "packages/bar.yml\npackages/new.yml"
        );
    }

    // Opened from a subdirectory, the status still reads each path against the
    // working tree, so an edited file there is not mistaken for a deletion.
    #[test]
    fn a_status_opened_from_a_subdirectory_reads_the_working_tree() {
        let (_temp, path) = nested_repo();
        fs::write(path.join("packages/bar.yml"), "name: bar2\n").unwrap();

        assert_eq!(
            changes(&path.join("packages")),
            [PathChange::new(
                "packages/bar.yml",
                ChangeType::Modified,
                false
            )]
        );
    }

    // `git rm --cached` keeps the file on disk, which is the same state as a file
    // written again after `git rm`. Neither is recordable, whatever is in the file.
    #[test]
    fn a_file_the_index_alone_lacks_is_removed_from_the_index() {
        let (_temp, path) = nested_repo();
        let spec = path.join("packages/bar.yml");
        let same = fs::read_to_string(&spec).unwrap();

        for removal in [&["rm", "-q", "--cached"][..], &["rm", "-q"]] {
            for content in [same.as_str(), "name: bar2\n"] {
                git(&path, &[removal, &["packages/bar.yml"]].concat()).unwrap();
                fs::write(&spec, content).unwrap();

                assert_eq!(
                    changes(&path),
                    [PathChange {
                        unrecordable: Some(Unrecordable::RemovedFromIndex),
                        ..PathChange::new("packages/bar.yml", ChangeType::Modified, true)
                    }],
                    "{removal:?} {content:?}"
                );
                fs::write(&spec, &same).unwrap();
                git(&path, &["reset", "-q", "--hard"]).unwrap();
            }
        }
    }

    // The list was made while the index had the file, and the user removed it from there
    // before answering. Nothing is staged, the other file included.
    #[test]
    fn a_listed_file_removed_from_the_index_since_is_not_staged_again() {
        for new_content in [false, true] {
            let (_temp, path) = nested_repo();
            fs::write(path.join("packages/bar.yml"), "name: bar2\n").unwrap();
            fs::write(path.join("packages/a.yml"), "name: a\n").unwrap();
            let listed = changes(&path);
            assert_eq!(
                listed,
                [
                    PathChange::new("packages/a.yml", ChangeType::Added, false),
                    PathChange::new("packages/bar.yml", ChangeType::Modified, false),
                ]
            );
            git(&path, &["rm", "-q", "--cached", "packages/bar.yml"]).unwrap();
            if new_content {
                fs::write(path.join("packages/bar.yml"), "name: bar3\n").unwrap();
            }

            let result = isolated().stage_files(&path, &listed);

            assert!(
                matches!(&result, Err(GitSyncError::NotAsListed { path }) if *path == listed[1].path),
                "{result:?}"
            );
            let staged = ["diff", "--cached", "--name-status"];
            assert_eq!(git(&path, &staged).unwrap(), "D\tpackages/bar.yml");
        }
    }

    // A new file is in no commit, so only the list says that the index had it. It is
    // refused when the index had it and lacks it now, whether HEAD has any commit or not,
    // and nothing beside it is staged. One that was never staged goes in. After
    // `git add -N` the index has a file that does not count as staged.
    #[test]
    fn a_listed_new_file_removed_from_the_index_since_is_not_staged_again() {
        for unborn in [false, true] {
            for (add, staged) in [
                (None, false),
                (Some(&["add"][..]), true),
                (Some(&["add", "-N"]), false),
            ] {
                let (_temp, path) = if unborn { init_repo() } else { nested_repo() };
                let commit = git(&path, &["rev-parse", "--verify", "-q", "HEAD"]);
                assert_eq!(commit.is_err(), unborn, "{commit:?}");
                fs::write(path.join("a.yml"), "name: a\n").unwrap();
                fs::write(path.join("token"), "x\n").unwrap();
                if let Some(add) = add {
                    git(&path, &[add, &["token"]].concat()).unwrap();
                }
                let listed = changes(&path);
                assert_eq!(
                    listed,
                    [
                        PathChange::new("a.yml", ChangeType::Added, false),
                        PathChange {
                            untracked: add.is_none(),
                            ..PathChange::new("token", ChangeType::Added, staged)
                        },
                    ]
                );
                if add.is_some() {
                    git(&path, &["rm", "-q", "--cached", "token"]).unwrap();
                }

                let result = isolated().stage_files(&path, &listed);

                let case = format!("unborn: {unborn}, {add:?}: {result:?}");
                let now = git(&path, &["status", "--porcelain"]).unwrap();
                if add.is_some() {
                    let refused = Path::new("token");
                    assert!(
                        matches!(&result, Err(GitSyncError::RemovedSinceListed { path }) if path == refused),
                        "{case}"
                    );
                    assert_eq!(now, "?? a.yml\n?? token", "{case}");
                } else {
                    assert!(result.is_ok(), "{case}");
                    assert_eq!(now, "A  a.yml\nA  token", "{case}");
                }
            }
        }
    }

    // A git repository in the place of a listed file would be recorded as a pointer to it,
    // which is an addition or an edit as the file was. Staging refuses and leaves the index
    // alone, and so does a commit of one that reached the index anyway. A submodule that HEAD
    // has in the file's place makes no difference.
    #[test]
    fn a_repository_in_the_place_of_a_listed_file_is_not_committed() {
        for (file, kind) in [
            ("packages/plugin", ChangeType::Added),
            ("packages/bar.yml", ChangeType::Modified),
            ("packages/module", ChangeType::Modified),
        ] {
            let (_temp, path) = nested_repo();
            let module = path.join("packages/module");
            fs::create_dir(&module).unwrap();
            git(&module, &["init", "-q"]).unwrap();
            commit_empty(&module);
            git(&path, &["add", "packages/module"]).unwrap();
            git(&path, &["commit", "-q", "-m", "module"]).unwrap();
            if path.join(file) == module {
                fs::remove_dir_all(&module).unwrap();
            }
            fs::write(path.join(file), "listed\n").unwrap();
            let listed = changes(&path);
            assert_eq!(listed, [PathChange::new(file, kind, false)]);
            let clone = path.join(file);
            fs::remove_file(&clone).unwrap();
            fs::create_dir(&clone).unwrap();
            git(&clone, &["init", "-q"]).unwrap();
            // One commit more than the submodule, so that the pointer is another.
            commit_empty(&clone);
            commit_empty(&clone);
            let before = head(&path);
            let refuses = |result: Result<(), GitSyncError>| {
                assert!(
                    matches!(&result, Err(GitSyncError::NotAsListed { path }) if path == Path::new(file)),
                    "{file}: {result:?}"
                );
                assert_eq!(head(&path), before);
            };

            refuses(isolated().stage_files(&path, &listed));
            assert_eq!(
                git(&path, &["diff", "--cached", "--name-only"]).unwrap(),
                ""
            );

            git(&path, &["add", file]).unwrap();
            let staged = git(&path, &["ls-files", "-s", file]).unwrap();
            assert!(staged.starts_with("160000 "), "control: {staged}");
            refuses(isolated().commit(&path, &listed, "x").map(|_| ()));
        }
    }

    // The index holds a file in conflict under another stage. Removing it from there takes
    // a file HEAD lacks out of the index as `git rm --cached` does any other.
    #[test]
    fn a_new_file_in_conflict_is_not_untracked() {
        let (_temp, path) = nested_repo();
        fs::write(path.join("token"), "x\n").unwrap();
        let blob = git(&path, &["hash-object", "-w", "token"]).unwrap();
        fs::write(path.join("info"), format!("100644 {blob} 3\ttoken\n")).unwrap();
        let read = fs::File::open(path.join("info")).unwrap();
        let stage = &["update-index", "--index-info"];
        let staged = git_command(ConfigScope::Isolated, &path, stage)
            .stdin(read)
            .status()
            .unwrap();
        assert!(staged.success());
        fs::remove_file(path.join("info")).unwrap();

        let listed = changes(&path);

        let [change] = &listed[..] else {
            panic!("{listed:?}");
        };
        assert_eq!(change.path, Path::new("token"));
        assert_eq!(change.kind, ChangeType::Added);
        assert!(!change.untracked, "{change:?}");
        git(&path, &["rm", "-q", "--cached", "token"]).unwrap();
        let result = isolated().stage_files(&path, &listed);
        assert!(
            matches!(&result, Err(GitSyncError::RemovedSinceListed { path }) if path == Path::new("token")),
            "{result:?}"
        );
    }

    // Ignored as well, the listed edit would be recorded as a removal, so the commit is
    // refused and the file stays out of the index.
    #[test]
    fn a_listed_file_untracked_and_ignored_since_is_not_committed() {
        let (_temp, path) = nested_repo();
        fs::write(path.join("packages/bar.yml"), "name: bar2\n").unwrap();
        let listed = changes(&path);
        git(&path, &["rm", "-q", "--cached", "packages/bar.yml"]).unwrap();
        fs::create_dir_all(path.join(".git/info")).unwrap();
        fs::write(path.join(".git/info/exclude"), "bar.yml\n").unwrap();
        let before = git(&path, &["rev-parse", "HEAD"]).unwrap();

        isolated().stage_files(&path, &listed).unwrap();
        let result = isolated().commit(&path, &listed, "x");

        assert!(
            matches!(result, Err(GitSyncError::NotAsListed { .. })),
            "{result:?}"
        );
        assert_eq!(git(&path, &["rev-parse", "HEAD"]).unwrap(), before);
        let staged = ["diff", "--cached", "--name-status"];
        assert_eq!(git(&path, &staged).unwrap(), "D\tpackages/bar.yml");
    }

    // git stages no ignored file that the index lacks, so what is left is the removal,
    // wherever the rule is and whatever stands in the file's place. An ignored file that
    // is still in the index is tracked as any other.
    #[test]
    fn an_ignored_file_the_index_lacks_is_deleted() {
        let clone_in_its_place = |spec: &Path| {
            fs::remove_file(spec).unwrap();
            fs::create_dir(spec).unwrap();
            git(spec, &["init", "-q"]).unwrap();
            commit_empty(spec);
        };
        for (ignored_by, rule) in [
            (".git/info/exclude", "/packages/bar.yml\n"),
            (".git/info/exclude", "/packages/\n"),
            ("packages/.gitignore", "*\n"),
        ] {
            for clone in [false, true] {
                let (_temp, path) = nested_repo();
                let spec = path.join("packages/bar.yml");
                fs::create_dir_all(path.join(".git/info")).unwrap();
                fs::write(path.join(ignored_by), rule).unwrap();
                fs::write(&spec, "name: bar2\n").unwrap();
                let tracked = PathChange::new("packages/bar.yml", ChangeType::Modified, false);
                assert_eq!(changes(&path), [tracked], "{rule:?}");
                git(&path, &["rm", "-q", "--cached", "-f", "packages/bar.yml"]).unwrap();
                if clone {
                    clone_in_its_place(&spec);
                }

                let removed = [PathChange::new(
                    "packages/bar.yml",
                    ChangeType::Deleted,
                    true,
                )];
                assert_eq!(changes(&path), removed, "{rule:?} {clone}");
                isolated().stage_files(&path, &removed).unwrap();
                isolated().commit(&path, &removed, "x").unwrap();
                assert_eq!(head_changes(&path), "D\tpackages/bar.yml");
                assert!(spec.exists());
            }
        }
    }

    // A file staged and edited again is one entry, staged.
    #[test]
    fn an_edit_staged_and_edited_again_is_one_staged_modification() {
        let (_temp, path) = nested_repo();
        fs::write(path.join("packages/bar.yml"), "name: bar\n# a\n").unwrap();
        assert_eq!(
            changes(&path),
            [PathChange::new(
                "packages/bar.yml",
                ChangeType::Modified,
                false
            )]
        );

        git(&path, &["add", "packages/bar.yml"]).unwrap();
        fs::write(path.join("packages/bar.yml"), "name: bar\n# b\n").unwrap();
        assert_eq!(
            changes(&path),
            [PathChange::new(
                "packages/bar.yml",
                ChangeType::Modified,
                true
            )]
        );
    }

    // A new file staged and then deleted from disk was never in HEAD and is
    // not on disk. It is a deletion that only the index has.
    #[test]
    fn a_new_file_staged_then_removed_is_a_staged_deletion() {
        let (_temp, path) = nested_repo();
        fs::write(path.join("packages/new.yml"), "name: new\n").unwrap();
        git(&path, &["add", "packages/new.yml"]).unwrap();
        fs::remove_file(path.join("packages/new.yml")).unwrap();

        assert_eq!(
            changes(&path),
            [PathChange {
                unrecordable: Some(Unrecordable::OnlyStaged),
                ..PathChange::new("packages/new.yml", ChangeType::Deleted, true)
            }]
        );
    }

    // A non-ASCII name is reported once, spelled as the index spells it, and
    // not again in git's quoted form.
    #[test]
    fn a_removed_non_ascii_path_is_reported_once_in_its_own_spelling() {
        let (_temp, path) = nested_repo();
        fs::write(path.join("packages/foo/caf\u{e9}.conf"), "x\n").unwrap();
        git(&path, &["add", "-A"]).unwrap();
        git(&path, &["commit", "-q", "-m", "add"]).unwrap();
        fs::remove_file(path.join("packages/foo/caf\u{e9}.conf")).unwrap();

        assert_eq!(
            changes(&path),
            [PathChange::new(
                "packages/foo/caf\u{e9}.conf",
                ChangeType::Deleted,
                false
            )]
        );
    }

    #[test]
    fn a_paths_kind_comes_from_head_and_the_disk() {
        assert_eq!(change_kind(true, true), ChangeType::Modified);
        assert_eq!(change_kind(false, true), ChangeType::Added);
        assert_eq!(change_kind(true, false), ChangeType::Deleted);
        assert_eq!(change_kind(false, false), ChangeType::Deleted);
    }

    // Only "nothing is there" makes a path absent: a missing file, or a path
    // running through a file.
    #[test]
    fn a_missing_path_is_absent() {
        let temp = tempfile::TempDir::new().unwrap();
        fs::write(temp.path().join("file"), "x").unwrap();

        let index = no_index();
        let mut disk = Disk::new(temp.path(), &index, false);
        assert!(!disk.has(Path::new("missing")));
        assert!(!disk.has(Path::new("file/below")));
        assert!(disk.has(Path::new("file")));
    }

    fn no_index() -> gix::index::File {
        gix::index::File::from_state(
            gix::index::State::new(gix::hash::Kind::Sha1),
            "/nonexistent/index",
        )
    }

    // A path the index has at exactly that spelling is present when it stats,
    // though its directory lists it under another case, as git reads it after
    // a plain `mv bar.yml Bar.yml` on a case-insensitive volume. The listing is
    // seeded so the case runs alike on any volume.
    #[test]
    fn an_indexed_path_that_stats_is_present_whatever_its_listing() {
        let (_temp, path) = nested_repo();
        let index = gix::open_opts(&path, gix::open::Options::isolated())
            .unwrap()
            .index_or_empty()
            .unwrap();
        let mut disk = Disk::new(&path, &index, false);
        disk.listings.insert(
            PathBuf::from("packages"),
            Some(["Bar.yml"].iter().map(std::ffi::OsString::from).collect()),
        );

        assert!(disk.has(Path::new("packages/bar.yml")));
    }

    // A path that stats but that its directory does not list under that exact
    // name is absent, as `bat.yml` is beside `Bat.yml` on a case-insensitive
    // volume. The listing is seeded so the case runs alike on any volume.
    #[test]
    fn a_name_its_directory_does_not_list_is_absent() {
        let temp = tempfile::TempDir::new().unwrap();
        fs::create_dir(temp.path().join("nvim")).unwrap();
        fs::write(temp.path().join("nvim/init.lua"), "x").unwrap();
        fs::write(temp.path().join("bat.yml"), "x").unwrap();
        let listed = |names: &[&str]| Some(names.iter().map(std::ffi::OsString::from).collect());

        let index = no_index();
        let mut disk = Disk::new(temp.path(), &index, false);
        disk.listings
            .insert(PathBuf::new(), listed(&["Bat.yml", "Nvim"]));

        assert!(!disk.has(Path::new("bat.yml")));
        assert!(!disk.has(Path::new("nvim/init.lua")));
    }

    // git records a directory as a repository's commit or not at all, so one is present
    // only when it is a repository or the index has it as one.
    #[test]
    fn a_directory_is_present_only_as_a_repository() {
        let (_temp, path) = init_repo();
        for dir in ["plain", "clone", "module"] {
            fs::create_dir(path.join(dir)).unwrap();
        }
        git(&path.join("clone"), &["init", "-q"]).unwrap();
        let module = "160000,1234567890123456789012345678901234567890,module";
        git(&path, &["update-index", "--add", "--cacheinfo", module]).unwrap();
        let repo = open_repo(ConfigScope::Isolated, &path).unwrap();
        let index = repo.index_or_empty().unwrap();

        let mut disk = Disk::new(&path, &index, false);

        assert!(!disk.has(Path::new("plain")));
        assert!(disk.has(Path::new("clone")));
        assert!(disk.has(Path::new("module")));
    }

    #[test]
    fn a_file_in_an_unlistable_directory_is_present() {
        if nix::unistd::Uid::effective().is_root() {
            return;
        }
        let temp = tempfile::TempDir::new().unwrap();
        let hidden = temp.path().join("hidden");
        fs::create_dir(&hidden).unwrap();
        fs::write(hidden.join("file"), "x").unwrap();
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o100)).unwrap();

        let index = no_index();
        let mut disk = Disk::new(temp.path(), &index, false);
        let file = disk.has(Path::new("hidden/file"));

        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(file);
    }

    // A name written decomposed is present under its own spelling and, where
    // the volume finds it by its composed spelling as APFS does, under that one
    // too.
    #[test]
    fn a_decomposed_name_is_listed_under_its_composed_spelling() {
        let temp = tempfile::TempDir::new().unwrap();
        fs::write(temp.path().join("e\u{301}te\u{301}.yml"), "x").unwrap();

        let index = no_index();
        let mut disk = Disk::new(temp.path(), &index, false);
        assert!(disk.has(Path::new("e\u{301}te\u{301}.yml")));
        if fs::symlink_metadata(temp.path().join("\u{e9}t\u{e9}.yml")).is_ok() {
            assert!(disk.has(Path::new("\u{e9}t\u{e9}.yml")));
        }
    }

    // A path that cannot be looked at is not proven absent, so it is never
    // mistaken for a deletion.
    #[test]
    fn a_path_that_cannot_be_looked_at_is_not_absent() {
        if nix::unistd::Uid::effective().is_root() {
            return;
        }
        let temp = tempfile::TempDir::new().unwrap();
        let locked = temp.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("file"), "x").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let present = Disk::new(temp.path(), &no_index(), false).has(Path::new("locked/file"));

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(present);
    }

    // Returns each changed path `path`'s status names, in the order it lists
    // them.
    fn changes(path: &Path) -> Vec<PathChange> {
        isolated().repo_status(path).unwrap().changes
    }

    // Deleting a package's only file leaves no path for git add, which must
    // then not run at all: with no paths it would stage the whole tree.
    #[test]
    fn a_group_of_only_removed_paths_stages_nothing_else() {
        let (_temp, path) = nested_repo();
        git(&path, &["rm", "-q", "packages/bar.yml"]).unwrap();
        fs::write(path.join("notes.txt"), "note\n").unwrap();

        stage_and_commit(&path, &["packages/bar.yml"]).unwrap();

        assert_eq!(head_changes(&path), "D\tpackages/bar.yml");
        assert_eq!(
            git(&path, &["status", "--porcelain"]).unwrap(),
            "?? notes.txt"
        );
    }

    // A directory is never an index path, so a named one has no entry. The
    // commit refuses it rather than remove every file below it.
    #[test]
    fn a_named_directory_is_refused_rather_than_removed() {
        let (_temp, path) = nested_repo();
        let before = head(&path);

        let result = isolated().commit(
            &path,
            &[PathChange::new("packages/foo", ChangeType::Deleted, false)],
            "chore(foo): x",
        );

        assert!(
            matches!(
                &result,
                Err(GitSyncError::OperationFailed {
                    operation: "remove tree entry",
                    ..
                })
            ),
            "{result:?}"
        );
        assert_eq!(head(&path), before);
    }

    // A tracked file replaced by a directory of the same name. The group names
    // the new file first, so the old file's removal must not take it along.
    #[test]
    fn a_file_replaced_by_a_directory_commits_the_file_below_it() {
        let (_temp, path) = init_repo_for_commits();
        fs::write(path.join("x"), "file\n").unwrap();
        git(&path, &["add", "x"]).unwrap();
        git(&path, &["commit", "-q", "-m", "add x"]).unwrap();
        fs::remove_file(path.join("x")).unwrap();
        fs::create_dir(path.join("x")).unwrap();
        fs::write(path.join("x/a"), "a\n").unwrap();

        stage_and_commit(&path, &["x/a", "x"]).unwrap();

        let listing = tree_listing(&path, "HEAD");
        assert_eq!(listing.len(), 1, "{listing:?}");
        assert!(listing[0].ends_with("\tx/a"), "{listing:?}");
    }

    #[test]
    fn the_first_commit_has_no_parent() {
        let (_temp, path) = init_repo();
        configure_identity(&path);
        fs::write(path.join("a.yml"), "name: a\n").unwrap();

        let id = stage_and_commit(&path, &["a.yml"]).unwrap();

        assert_eq!(head(&path), id.0);
        assert_eq!(git(&path, &["rev-list", "--count", "HEAD"]).unwrap(), "1");
        assert_eq!(tree_listing(&path, "HEAD").len(), 1);
    }

    // A real conflicting merge: git's state files mark it in progress, and
    // the index holds the conflict. Neither staging nor committing may write.
    #[test]
    fn a_merge_in_progress_refuses_staging_and_committing() {
        let (_temp, path) = nested_repo();
        git(&path, &["switch", "-q", "-c", "other"]).unwrap();
        fs::write(path.join("packages/foo/rc"), "theirs\n").unwrap();
        git(&path, &["commit", "-q", "-am", "theirs"]).unwrap();
        git(&path, &["switch", "-q", "-"]).unwrap();
        fs::write(path.join("packages/foo/rc"), "ours\n").unwrap();
        git(&path, &["commit", "-q", "-am", "ours"]).unwrap();
        git(&path, &["merge", "other"]).unwrap_err();
        let before = head(&path);
        let index_before = git(&path, &["ls-files", "-s"]).unwrap();
        fs::write(path.join("packages/foo.yml"), "name: foo\n# edited\n").unwrap();

        let listed = [PathChange::new(
            "packages/foo.yml",
            ChangeType::Modified,
            false,
        )];
        let staged = isolated().stage_files(&path, &listed);
        let committed = isolated().commit(&path, &listed, "chore: x");

        for result in [staged.map(|()| None), committed.map(Some)] {
            assert!(
                matches!(
                    result,
                    Err(GitSyncError::OperationInProgress {
                        operation: InProgressOperation::Merge
                    })
                ),
                "expected the merge refusal: {result:?}"
            );
        }
        assert_eq!(head(&path), before);
        assert_eq!(git(&path, &["ls-files", "-s"]).unwrap(), index_before);
        assert!(path.join(".git/MERGE_HEAD").exists());
    }

    // A conflict with no operation in progress, as `git stash pop` leaves one.
    #[test]
    fn a_conflicted_path_is_refused() {
        let (_temp, path) = nested_repo();
        fs::write(path.join("packages/foo/rc"), "stashed\n").unwrap();
        git(&path, &["stash", "-q"]).unwrap();
        fs::write(path.join("packages/foo/rc"), "committed\n").unwrap();
        git(&path, &["commit", "-q", "-am", "committed"]).unwrap();
        git(&path, &["stash", "pop", "-q"]).unwrap_err();
        let before = head(&path);

        let result = stage_and_commit(&path, &["packages/foo/rc"]);

        assert!(
            matches!(&result, Err(GitSyncError::Conflicted { path }) if path == Path::new("packages/foo/rc")),
            "expected the conflict refusal: {result:?}"
        );
        assert_eq!(head(&path), before);
    }

    #[test]
    fn an_unchanged_tree_is_not_committed() {
        let (_temp, path) = nested_repo();
        let before = head(&path);

        let listed = PathChange::new("packages/foo/rc", ChangeType::Modified, false);
        let result = isolated().commit(&path, &[listed], "x");

        assert!(
            matches!(result, Err(GitSyncError::NotAsListed { .. })),
            "{result:?}"
        );
        assert_eq!(head(&path), before);
    }

    // A throwaway SSH key configured in the repository alone, as a user's
    // own signing setup would be, with an allowed-signers file so git can
    // verify the result.
    fn configure_ssh_signing(path: &Path, keys: &Path) {
        let key = keys.join("key");
        let status = std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "selfie-test", "-f"])
            .arg(&key)
            .status()
            .unwrap();
        assert!(status.success());
        let public = fs::read_to_string(keys.join("key.pub")).unwrap();
        let signers = keys.join("allowed_signers");
        fs::write(&signers, format!("selfie-test@example.invalid {public}")).unwrap();
        for (name, value) in [
            ("gpg.format", "ssh"),
            ("user.signingkey", key.to_str().unwrap()),
            ("gpg.ssh.allowedSignersFile", signers.to_str().unwrap()),
            ("commit.gpgsign", "true"),
        ] {
            git(path, &["config", name, value]).unwrap();
        }
    }

    #[test]
    fn a_commit_is_signed_when_the_repository_says_to() {
        let (_temp, path) = nested_repo();
        let keys = tempfile::TempDir::new().unwrap();
        configure_ssh_signing(&path, keys.path());
        fs::write(path.join("packages/foo/rc"), "b\n").unwrap();

        stage_and_commit(&path, &["packages/foo/rc"]).unwrap();

        // `verify-commit` exits non-zero on an unsigned or unverifiable commit.
        git(&path, &["verify-commit", "HEAD"]).unwrap();
        assert_eq!(head_changes(&path), "M\tpackages/foo/rc");
    }

    // A signer that fails, as `op-ssh-sign` does with its agent locked. The
    // branch must not move to an unsigned commit.
    #[test]
    fn a_failed_signature_leaves_the_branch_where_it_was() {
        let (_temp, path) = nested_repo();
        let keys = tempfile::TempDir::new().unwrap();
        configure_ssh_signing(&path, keys.path());
        git(&path, &["config", "gpg.ssh.program", "false"]).unwrap();
        fs::write(path.join("packages/foo/rc"), "b\n").unwrap();
        let before = head(&path);

        let result = stage_and_commit(&path, &["packages/foo/rc"]);

        assert!(
            matches!(
                &result,
                Err(GitSyncError::OperationFailed {
                    operation: "sign commit",
                    ..
                })
            ),
            "{result:?}"
        );
        assert_eq!(head(&path), before);
    }

    // gix and git agree on what HEAD names. One handle reads every state, since a
    // pull reads HEAD again after git has moved it.
    #[test]
    fn head_reads_as_git_reads_it() {
        let (_temp, path) = init_repo();
        configure_identity(&path);
        let repo = open_repo(ConfigScope::Isolated, &path).unwrap();
        let states: [(&str, &[&str]); 7] = [
            ("unborn", &["checkout", "--orphan", "topic-é"]),
            ("first commit", &["commit", "--allow-empty", "-m", "one"]),
            ("moved", &["commit", "--allow-empty", "-m", "two"]),
            ("packed", &["pack-refs", "--all"]),
            ("moved after packing", &["reset", "--hard", "HEAD~1"]),
            ("detached", &["checkout", "--detach"]),
            ("alias", &["symbolic-ref", "HEAD", "refs/heads/alias"]),
        ];
        for (state, args) in states {
            if state == "alias" {
                let alias = ["symbolic-ref", "refs/heads/alias", "refs/heads/topic-é"];
                git(&path, &alias).unwrap();
            }
            git(&path, args).unwrap();

            let commit = git(&path, &["rev-parse", "--verify", "HEAD"]).ok();
            assert_eq!(commit.is_none(), state == "unborn");
            assert_eq!(head_commit(&repo).ok().map(|id| id.0), commit, "{state}");
            let branch = git(&path, &["symbolic-ref", "--quiet", "HEAD"]).ok();
            assert_eq!(branch.is_none(), state == "detached");
            assert_eq!(current_ref(&repo), branch, "{state}");
        }
    }

    // Every path is the name git has recorded, whatever `core.quotePath` says. The
    // tree is written without the files, since a file system can refuse a name or
    // respell it.
    #[test]
    fn diff_commits_reports_each_path_as_git_records_it() {
        let names = [
            "a\nb.yml",
            "a\tb.yml",
            "a\"b.yml",
            "a\\b.yml",
            "a b .yml",
            "café.yml",
            "cafe\u{301}.yml",
        ];
        for quote_path in ["true", "false"] {
            let (_temp, path) = init_repo_for_commits();
            git(&path, &["config", "core.quotePath", quote_path]).unwrap();
            git(&path, &["config", "core.precomposeUnicode", "false"]).unwrap();
            let from = CommitId(head(&path));
            fs::write(path.join("content"), "name: x\n").unwrap();
            let blob = git(&path, &["hash-object", "-w", "content"]).unwrap();
            for name in names {
                let add = [
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    "100644",
                    &blob,
                    name,
                ];
                git(&path, &add).unwrap();
            }
            git(&path, &["commit", "-m", "names"]).unwrap();

            let changes = isolated()
                .diff_commits(&path, &from, &CommitId(head(&path)))
                .unwrap();

            let mut paths: Vec<_> = changes.iter().map(|c| c.path.to_str().unwrap()).collect();
            paths.sort_unstable();
            let mut expected = names;
            expected.sort_unstable();
            assert_eq!(paths, expected, "{quote_path}");
        }
    }

    // Whatever `diff.renames` says, a renamed file is the removal of one path and
    // the addition of another, and a copy is an addition.
    #[test]
    fn diff_commits_reports_a_rename_as_both_of_its_paths() {
        for setting in ["true", "false", "copies"] {
            let (_temp, path) = init_repo_for_commits();
            git(&path, &["config", "diff.renames", setting]).unwrap();
            fs::write(path.join("bat.yml"), "name: bat\n").unwrap();
            git(&path, &["add", "bat.yml"]).unwrap();
            git(&path, &["commit", "-m", "bat"]).unwrap();
            let from = CommitId(head(&path));
            git(&path, &["mv", "bat.yml", "cat.yml"]).unwrap();
            fs::write(path.join("copy.yml"), "name: bat\n").unwrap();
            git(&path, &["add", "copy.yml"]).unwrap();
            git(&path, &["commit", "-m", "cat"]).unwrap();

            let changes = isolated()
                .diff_commits(&path, &from, &CommitId(head(&path)))
                .unwrap();

            let changes: Vec<_> = changes
                .iter()
                .map(|change| (change.path.to_str().unwrap(), change.change_type))
                .collect();
            assert_eq!(
                changes,
                [
                    ("bat.yml", ChangeType::Deleted),
                    ("cat.yml", ChangeType::Added),
                    ("copy.yml", ChangeType::Added),
                ],
                "{setting}"
            );
        }
    }

    #[test]
    fn diff_commits_detects_changes() {
        let (_temp, path) = init_repo_for_commits();

        // First commit
        fs::write(path.join("a.yml"), "name: a\n").unwrap();
        git(&path, &["add", "a.yml"]).unwrap();
        git(&path, &["commit", "-m", "first"]).unwrap();
        let first = head(&path);

        // Second commit
        fs::write(path.join("b.yml"), "name: b\n").unwrap();
        git(&path, &["add", "b.yml"]).unwrap();
        git(&path, &["commit", "-m", "second"]).unwrap();
        let second = head(&path);

        let changes = isolated()
            .diff_commits(&path, &CommitId(first), &CommitId(second))
            .unwrap();

        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, PathBuf::from("b.yml"));
        assert_eq!(changes[0].change_type, ChangeType::Added);
    }

    // ─── Credential redaction, end to end through the real `git` ─────────────
    //
    // These are the only tests that prove redaction fires on output a real
    // `git` actually produced. Everything else in this change exercises
    // `BoundedText` on strings a test wrote.

    // A loopback server answering every request `401 Basic`, returning its port.
    //
    // A 401 is what puts git on the path that leaks: it has a username from the
    // URL, needs a password, cannot prompt, and names the URL in the failure.
    // Against a refused port git fails earlier and strips the userinfo, so a
    // listener is required.
    //
    // Loops on `accept` because git makes more than one connection. The thread is
    // deliberately not joined -- it blocks in `accept` until the binary exits.
    fn spawn_401_server() -> u16 {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                // Drain enough of the request that the client can finish sending;
                // only the response matters.
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\n\
                      WWW-Authenticate: Basic realm=\"git\"\r\n\
                      Content-Length: 0\r\n\
                      Connection: close\r\n\r\n",
                );
            }
        });

        port
    }

    // A repo whose `origin` carries `FIXTURE_TOKEN` as the URL's username —
    // the shape `gh auth setup-git` writes, and the one that leaks.
    fn repo_with_a_credential_bearing_remote(port: u16) -> (tempfile::TempDir, PathBuf) {
        let (temp, path) = init_repo_for_commits();
        let url = format!("http://{FIXTURE_TOKEN}@127.0.0.1:{port}/o/r.git");

        git(&path, &["remote", "add", "origin", &url]).unwrap();
        // Repo-local, so an ambient credential helper cannot answer the prompt
        // and dissolve the premise…
        git(&path, &["config", "credential.helper", ""]).unwrap();
        // …and so an ambient proxy cannot turn this loopback request into real
        // network egress, which in a security test is the worse failure.
        git(&path, &["config", "http.proxy", ""]).unwrap();
        // A libcurl that strips credentials from CURLINFO_EFFECTIVE_URL makes
        // git treat every response as a redirect and rebuild its credential
        // from the stripped URL, losing the username. Configured here as well,
        // git applies it to the rebuilt credential and still names the token.
        // On an unpatched libcurl the URL's own userinfo is the token too, so
        // both routes give the same text.
        git(&path, &["config", "credential.username", FIXTURE_TOKEN]).unwrap();

        // `git push` refuses before contacting the remote without an upstream,
        // so set one without needing a fetch to succeed first.
        let branch = git(&path, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        git(
            &path,
            &["config", &format!("branch.{branch}.remote"), "origin"],
        )
        .unwrap();
        git(
            &path,
            &[
                "config",
                &format!("branch.{branch}.merge"),
                &format!("refs/heads/{branch}"),
            ],
        )
        .unwrap();

        (temp, path)
    }

    // The premise: on *this* machine, with the environment `run_git` gives git,
    // the raw stderr really does contain the token.
    //
    // Without this the leak tests below pass whenever git stops leaking -- or,
    // far more likely, whenever something answers the credential prompt so git
    // never names the URL. A leak test that passes because the secret was never
    // produced is worse than no test.
    //
    // It runs the command `run_git` runs, built by the same `git_command`.
    fn assert_git_really_leaks_the_token(repo_root: &Path, args: &[&str]) {
        let output = git_command(ConfigScope::Isolated, repo_root, args)
            .output()
            .expect("spawn git");
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(
            stderr.contains(FIXTURE_TOKEN),
            "PREMISE GONE: raw `git {}` stderr no longer contains the URL's \
             username, so the redaction assertions below would pass without \
             proving anything.\n\nBefore concluding that git changed, check \
             this machine for something that answered the credential prompt or \
             rewrote the request: GIT_ASKPASS, SSH_ASKPASS, core.askPass, a \
             global or system credential.helper, url.*.insteadOf, or \
             http_proxy/https_proxy. A libcurl that strips credentials from \
             the effective URL drops the URL's username, which \
             credential.username in the fixture is there to restore.\n\ngit said: {stderr}",
            args.join(" ")
        );
    }

    #[test]
    fn a_failed_fetch_keeps_the_remote_url_credential_out_of_the_error() {
        let port = spawn_401_server();
        let (_temp, path) = repo_with_a_credential_bearing_remote(port);

        assert_git_really_leaks_the_token(&path, &["fetch"]);

        let error = isolated()
            .fetch(&path)
            .expect_err("a 401 with no password must fail");

        assert_secret_free(&error.to_string(), FIXTURE_TOKEN, "a GitSyncError Display");
        assert_secret_free(&format!("{error:?}"), FIXTURE_TOKEN, "a GitSyncError Debug");
        // The other direction: redaction must not have blanked the diagnosis.
        // Left a plain `contains` deliberately — `assert_secret_free` is its
        // negation, and converting one inverts the test silently.
        assert!(
            error.to_string().contains("127.0.0.1"),
            "the error must stay diagnosable, got: {error}"
        );
    }

    #[test]
    fn a_failed_push_keeps_the_remote_url_credential_out_of_the_error() {
        let port = spawn_401_server();
        let (_temp, path) = repo_with_a_credential_bearing_remote(port);

        assert_git_really_leaks_the_token(&path, PUSH.args);

        let error = isolated()
            .push(&path)
            .expect_err("a 401 with no password must fail");

        assert_secret_free(&error.to_string(), FIXTURE_TOKEN, "a GitSyncError Display");
        assert_secret_free(&format!("{error:?}"), FIXTURE_TOKEN, "a GitSyncError Debug");
        assert!(
            error.to_string().contains("127.0.0.1"),
            "the error must stay diagnosable, got: {error}"
        );
    }

    // ─── message locale and result classification ───────────────────────────

    #[test]
    fn push_was_rejected_reads_the_status_line_of_the_current_branch() {
        let main = "refs/heads/main";
        let line = |refs: &str, status: &str| format!("!\t{refs}\t{status}\nDone\n");
        let on_main = |status: &str| line("refs/heads/main:refs/heads/main", status);

        assert!(push_was_rejected(
            &on_main("[rejected] (fetch first)"),
            main
        ));
        assert!(push_was_rejected(
            &on_main("[rejected] (non-fast-forward)"),
            main
        ));
        // A `HEAD` refspec prints `HEAD` as the local side.
        assert!(push_was_rejected(
            &line("HEAD:refs/heads/main", "[rejected] (fetch first)"),
            main
        ));
        assert!(!push_was_rejected(
            &on_main("[remote rejected] (pre-receive hook declined)"),
            main
        ));
        assert!(!push_was_rejected(
            &on_main("[remote failure] (timeout)"),
            main
        ));
        assert!(!push_was_rejected(
            &on_main("[rejected] (already exists)"),
            main
        ));
        // A tag or another branch rejected beside the current one is not the
        // current branch being behind.
        assert!(!push_was_rejected(
            &line("refs/tags/v1:refs/tags/v1", "[rejected] (already exists)"),
            main
        ));
        assert!(!push_was_rejected(
            &line(
                "refs/heads/other:refs/heads/other",
                "[rejected] (fetch first)"
            ),
            main
        ));
        assert!(!push_was_rejected(
            "=\trefs/heads/main:refs/heads/main\t[up to date]\nDone\n",
            main
        ));
        assert!(!push_was_rejected("", main));
    }

    #[test]
    fn a_failure_with_no_stderr_starts_at_its_status_lines() {
        use std::os::unix::process::ExitStatusExt;
        let output = Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: Vec::new(),
            stderr: Vec::new(),
        };

        let error = failure(PUSH.label, &output, "!\tx:y\t[rejected] (z)");

        assert!(
            matches!(
                &error,
                GitSyncError::OperationFailed { message, .. }
                    if message.as_str() == "!\tx:y\t[rejected] (z)"
            ),
            "got: {error:?}"
        );
    }

    #[test]
    fn failed_ref_lines_keeps_only_the_failed_refs() {
        let stdout = "To https://user:tok@host/r\n!\trefs/heads/main:refs/heads/main\t[remote rejected] (hook)\n \trefs/heads/x:refs/heads/x\ta..b\nDone\n";

        assert_eq!(
            failed_ref_lines(stdout),
            "!\trefs/heads/main:refs/heads/main\t[remote rejected] (hook)"
        );
    }

    // A bare remote and a clone of it with one pushed commit, so `@{u}` exists.
    fn clone_with_upstream() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::TempDir::new().unwrap();
        let remote = temp.path().join("remote.git");
        let local = temp.path().join("local");
        fs::create_dir(&remote).unwrap();
        git(&remote, &["init", "--bare", "--initial-branch=main"]).unwrap();
        fs::create_dir(&local).unwrap();
        git(&local, &["init", "--initial-branch=main"]).unwrap();
        configure_identity(&local);
        git(
            &local,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .unwrap();
        git(&local, &["commit", "--allow-empty", "-m", "one"]).unwrap();
        git(&local, &["push", "-u", "origin", "main"]).unwrap();
        (temp, remote, local)
    }

    fn configure_identity(path: &Path) {
        git(
            path,
            &["config", "user.email", "selfie-test@example.invalid"],
        )
        .unwrap();
        git(path, &["config", "user.name", "selfie-test"]).unwrap();
        git(path, &["config", "commit.gpgsign", "false"]).unwrap();
    }

    // A second clone of the remote, made once.
    fn other_clone(temp: &Path, remote: &Path) -> PathBuf {
        let other = temp.join("other");
        if !other.exists() {
            git(
                temp,
                &["clone", remote.to_str().unwrap(), other.to_str().unwrap()],
            )
            .unwrap();
            configure_identity(&other);
        }
        other
    }

    // The second clone adds a commit to the remote.
    fn advance_remote(temp: &Path, remote: &Path) {
        let other = other_clone(temp, remote);
        git(&other, &["commit", "--allow-empty", "-m", "remote work"]).unwrap();
        git(&other, &["push"]).unwrap();
    }

    // The second clone commits `file` holding `content` and pushes it, whatever
    // any ignore rule says, and the local clone fetches it.
    fn remote_writes(temp: &Path, remote: &Path, local: &Path, file: &str, content: &str) {
        let other = other_clone(temp, remote);
        let path = other.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
        git(&other, &["add", "--force", file]).unwrap();
        git(&other, &["commit", "-m", "remote work"]).unwrap();
        git(&other, &["push"]).unwrap();
        git(local, &["fetch"]).unwrap();
    }

    #[test]
    fn fast_forward_reports_up_to_date_from_an_unmoved_head() {
        let (_temp, _remote, local) = clone_with_upstream();

        let result = isolated().fast_forward(&local).unwrap();
        assert!(
            matches!(result, FastForwardResult::AlreadyUpToDate),
            "got {result:?}"
        );
    }

    #[test]
    fn fast_forward_reports_up_to_date_when_only_ahead() {
        let (_temp, _remote, local) = clone_with_upstream();
        git(&local, &["commit", "--allow-empty", "-m", "local"]).unwrap();

        let result = isolated().fast_forward(&local).unwrap();
        assert!(
            matches!(result, FastForwardResult::AlreadyUpToDate),
            "got {result:?}"
        );
    }

    #[test]
    fn fast_forward_advances_over_new_remote_commits() {
        let (temp, remote, local) = clone_with_upstream();
        advance_remote(temp.path(), &remote);
        git(&local, &["fetch"]).unwrap();
        let before = head(&local);

        let result = isolated().fast_forward(&local).unwrap();

        // The change summary is computed between these two commits.
        let FastForwardResult::Advanced {
            from,
            to,
            commit_count: 1,
        } = result
        else {
            panic!("got {result:?}");
        };
        let after = git(&local, &["rev-parse", "origin/main"]).unwrap();
        assert_eq!((from.0, to.0), (before, after));
    }

    #[test]
    fn fast_forward_that_fails_without_divergence_is_an_error() {
        let (temp, remote, local) = clone_with_upstream();
        // The remote adds a file that an untracked local file is in the way of,
        // so the fast-forward is refused although nothing has diverged.
        remote_writes(temp.path(), &remote, &local, "f", "remote");
        fs::write(local.join("f"), "local").unwrap();

        let result = isolated().fast_forward(&local);

        assert!(
            matches!(result, Err(GitSyncError::OperationFailed { .. })),
            "got {result:?}"
        );
    }

    // Runs a fast-forward and checks that it is refused by an error naming
    // `named`, with `kept` still holding `content`, HEAD where it was and nothing
    // stashed.
    fn assert_refused(local: &Path, kept: &str, content: &str, named: &str) {
        let before = head(local);

        let result = isolated().fast_forward(local);

        assert_eq!(fs::read_to_string(local.join(kept)).unwrap(), content);
        assert_eq!(head(local), before);
        assert_eq!(git(local, &["stash", "list"]).unwrap(), "");
        let error = result.expect_err("the merge touches the file").to_string();
        assert!(
            error.lines().any(|line| line.trim() == named),
            "{named} is not named: {error}"
        );
    }

    // A clone whose branch has no commit, of a remote whose first commit adds
    // `file`, which has been fetched.
    fn unborn_behind_a_first_commit(file: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let (temp, remote, local) = clone_with_upstream();
        remote_writes(temp.path(), &remote, &local, file, "remote");
        git(&local, &["update-ref", "-d", "HEAD"]).unwrap();
        git(&local, &["read-tree", "--empty"]).unwrap();
        for entry in fs::read_dir(&local).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                fs::remove_file(path).unwrap();
            }
        }
        (temp, remote, local)
    }

    #[test]
    fn fast_forward_gives_a_branch_without_a_commit_its_first() {
        let (_temp, _remote, local) = unborn_behind_a_first_commit("d/f");
        // An empty directory holds nothing to lose.
        fs::create_dir_all(local.join("d/f")).unwrap();

        let result = isolated().fast_forward(&local).unwrap();

        let FastForwardResult::Advanced {
            from,
            to,
            commit_count,
        } = result
        else {
            panic!("got {result:?}");
        };
        assert_eq!(to.0, head(&local));
        assert_eq!(
            commit_count.to_string(),
            git(&local, &["rev-list", "--count", "HEAD"]).unwrap()
        );
        assert_eq!(fs::read_to_string(local.join("d/f")).unwrap(), "remote");
        assert_eq!(git(&local, &["status", "--porcelain"]).unwrap(), "");
        let changed = isolated().diff_commits(&local, &from, &to).unwrap();
        let tracked = git(&local, &["ls-files"]).unwrap();
        assert_eq!(
            changed
                .iter()
                .map(|file| (file.path.to_str().unwrap(), file.change_type))
                .collect::<Vec<_>>(),
            tracked
                .lines()
                .map(|path| (path, ChangeType::Added))
                .collect::<Vec<_>>()
        );
    }

    // Nothing here names the upstream except the last fetch's record.
    #[test]
    fn fast_forward_gives_a_branch_without_a_commit_an_upstream_no_ref_keeps() {
        let (_temp, _remote, local) = single_branch_clone();
        let pushed = head(&local);
        git(&local, &["update-ref", "-d", "HEAD"]).unwrap();
        assert_eq!(upstream(&local).label(), "uncounted");
        isolated().fetch(&local).unwrap();

        let result = isolated().fast_forward(&local).unwrap();

        assert!(
            matches!(result, FastForwardResult::Advanced { .. }),
            "got {result:?}"
        );
        assert_eq!(head(&local), pushed);
    }

    // git's own merge replaces an ignored file on such a branch.
    #[test]
    fn fast_forward_of_a_branch_without_a_commit_keeps_every_local_file() {
        for (local_file, remote_file) in [
            ("private", "private"),
            ("private", "private/conf"),
            ("private/key", "private"),
        ] {
            for ignored in [true, false] {
                let (_temp, _remote, local) = unborn_behind_a_first_commit(remote_file);
                if ignored {
                    fs::create_dir_all(local.join(".git/info")).unwrap();
                    fs::write(local.join(".git/info/exclude"), "/private\n").unwrap();
                }
                let kept = local.join(local_file);
                fs::create_dir_all(kept.parent().unwrap()).unwrap();
                fs::write(&kept, "local only").unwrap();

                let result = isolated().fast_forward(&local);

                assert_eq!(fs::read_to_string(&kept).unwrap(), "local only");
                assert!(git(&local, &["rev-parse", "-q", "--verify", "HEAD"]).is_err());
                let error = result.expect_err("a local file is in the way").to_string();
                assert!(
                    error.lines().any(|line| line.trim() == "private"),
                    "{error}"
                );
            }
        }
    }

    // A link to a directory is replaced by the directory the remote has.
    #[cfg(unix)]
    #[test]
    fn fast_forward_of_a_branch_without_a_commit_keeps_a_link() {
        let (temp, _remote, local) = unborn_behind_a_first_commit("private/conf");
        fs::create_dir_all(local.join(".git/info")).unwrap();
        fs::write(local.join(".git/info/exclude"), "/private\n").unwrap();
        std::os::unix::fs::symlink(temp.path(), local.join("private")).unwrap();

        let error = isolated().fast_forward(&local).unwrap_err().to_string();

        assert_eq!(fs::read_link(local.join("private")).unwrap(), temp.path());
        assert!(
            error.lines().any(|line| line.trim() == "private"),
            "{error}"
        );
    }

    #[test]
    fn fast_forward_of_a_branch_without_a_commit_checks_signatures() {
        let (_temp, _remote, local) = unborn_behind_a_first_commit("f");
        git(&local, &["config", "merge.verifySignatures", "true"]).unwrap();

        let result = isolated().fast_forward(&local);

        assert!(
            matches!(result, Err(GitSyncError::OperationFailed { .. })),
            "got {result:?}"
        );
        assert!(git(&local, &["rev-parse", "-q", "--verify", "HEAD"]).is_err());
    }

    // There is nothing to merge with, so git runs no strategy.
    #[test]
    fn fast_forward_of_a_branch_without_a_commit_ignores_the_merge_strategy() {
        for (key, value) in [
            ("branch.main.mergeOptions", "-s ours"),
            ("pull.twohead", "ours"),
        ] {
            let (_temp, _remote, local) = unborn_behind_a_first_commit("f");
            git(&local, &["config", key, value]).unwrap();

            isolated().fast_forward(&local).expect(key);

            let upstream = git(&local, &["rev-parse", "origin/main"]).unwrap();
            assert_eq!(head(&local), upstream, "{key}");
            assert_eq!(fs::read_to_string(local.join("f")).unwrap(), "remote");
        }
    }

    // `remote_file` arrives while an ignored local file is at `local_file`.
    fn assert_an_ignored_file_is_kept(local_file: &str, remote_file: &str) {
        let (temp, remote, local) = clone_with_upstream();
        fs::create_dir_all(local.join(".git/info")).unwrap();
        fs::write(local.join(".git/info/exclude"), "/private\n").unwrap();
        let kept = local.join(local_file);
        fs::create_dir_all(kept.parent().unwrap()).unwrap();
        fs::write(&kept, "local only").unwrap();
        git(&local, &["check-ignore", local_file]).unwrap();
        remote_writes(temp.path(), &remote, &local, remote_file, "remote");

        assert_refused(&local, local_file, "local only", "private");
    }

    #[test]
    fn fast_forward_keeps_an_ignored_file_the_remote_adds() {
        assert_an_ignored_file_is_kept("private", "private");
    }

    #[test]
    fn fast_forward_keeps_an_ignored_file_where_the_remote_adds_a_directory() {
        assert_an_ignored_file_is_kept("private", "private/conf");
    }

    #[test]
    fn fast_forward_keeps_an_ignored_directory_where_the_remote_adds_a_file() {
        assert_an_ignored_file_is_kept("private/key", "private");
    }

    // The remote changes a line that has a local edit, with the git setting `key`
    // at `value`. With autostash on, git puts the edit back as conflict markers
    // and exits 0.
    fn assert_a_conflicting_edit_is_kept(key: &str, value: &str) {
        let (temp, remote, local) = clone_with_upstream();
        remote_writes(temp.path(), &remote, &local, "bat.yml", "one\n");
        isolated().fast_forward(&local).unwrap();
        remote_writes(temp.path(), &remote, &local, "bat.yml", "remote\n");
        fs::write(local.join("bat.yml"), "local\n").unwrap();
        git(&local, &["config", key, value]).unwrap();

        assert_refused(&local, "bat.yml", "local\n", "bat.yml");
    }

    #[test]
    fn fast_forward_refuses_a_conflicting_edit_when_autostash_is_configured() {
        assert_a_conflicting_edit_is_kept("merge.autoStash", "true");
    }

    #[test]
    fn fast_forward_refuses_a_conflicting_edit_when_the_branch_autostashes() {
        assert_a_conflicting_edit_is_kept("branch.main.mergeOptions", "--autostash");
    }

    #[test]
    fn fast_forward_refuses_a_conflicting_edit_when_the_branch_abbreviates_autostash() {
        assert_a_conflicting_edit_is_kept("branch.main.mergeOptions", "--no-edit --auto");
    }

    #[test]
    fn fast_forward_refuses_a_conflicting_edit_when_autostash_follows_a_hash() {
        assert_a_conflicting_edit_is_kept("branch.main.mergeOptions", "--stat # --autostash");
    }

    // The answers in this table are git 2.54.0's: each value was set on a branch
    // with a conflicting edit, and `git merge` either stashed the edit or did not.
    #[test]
    fn merge_options_are_read_as_git_reads_them() {
        let (_temp, path) = init_repo_for_commits();
        let branch = git(&path, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        let key = format!("branch.{branch}.mergeOptions");
        for (value, stashes) in [
            ("--autostash", true),
            ("--auto", true),
            ("--au", true),
            ("--no-autostash --autostash", true),
            ("--stat # --autostash", true),
            ("--stat #x --autostash", true),
            ("'--autostash'", true),
            (r#""--autostash""#, true),
            ("--auto'stash'", true),
            (r#""--auto"stash"#, true),
            (r"--auto\stash", true),
            (r#""--auto\stash""#, true),
            (r#""it's" --autostash"#, true),
            ("--stat\t--autostash", true),
            ("--stat\n--autostash", true),
            ("--stat\r--autostash", true),
            ("--stat", false),
            ("--no-autostash", false),
            ("--a", false),
            ("--autostash-x", false),
            ("--autostash=1", false),
            ("#--autostash", false),
            (r"'--auto\stash'", false),
            (r#""--stat --autostash""#, false),
            (r"--stat\ --autostash", false),
            ("--stat\\\n--autostash", false),
            ("--stat\u{b}--autostash", false),
        ] {
            git(&path, &["config", &key, value]).unwrap();
            let repo = open_repo(ConfigScope::Isolated, &path).unwrap();

            assert_eq!(
                branch_merge_options(&repo)
                    .unwrap()
                    .is_some_and(|(_, words)| merges_with_autostash(&words)),
                stashes,
                "{value:?}"
            );
        }
    }

    // Turning autostash off leaves the branch's other merge options in force: the
    // remote's commit is unsigned, so `--verify-signatures` refuses it.
    #[test]
    fn fast_forward_keeps_the_other_merge_options() {
        let (temp, remote, local) = clone_with_upstream();
        remote_writes(temp.path(), &remote, &local, "bat.yml", "remote\n");
        let options = "--autostash --verify-signatures";
        git(&local, &["config", "branch.main.mergeOptions", options]).unwrap();
        let before = head(&local);

        let error = isolated()
            .fast_forward(&local)
            .expect_err("the commit is unsigned")
            .to_string();

        assert!(error.contains("does not have a GPG signature"), "{error}");
        assert_eq!(head(&local), before);
    }

    // `git merge --ff-only` makes a merge commit under either strategy, and `ours`
    // drops the remote's file with it.
    #[test]
    fn fast_forward_refuses_a_strategy_that_makes_a_merge_commit() {
        for (options, name) in [
            ("-s ours", "'ours'"),
            ("--strategy=ours", "'ours'"),
            ("--no-stat -ns ours", "'ours'"),
            ("-s subtree", "'subtree'"),
        ] {
            let (temp, remote, local) = clone_with_upstream();
            remote_writes(temp.path(), &remote, &local, "bat.yml", "remote\n");
            git(&local, &["config", "branch.main.mergeOptions", options]).unwrap();
            let before = head(&local);

            let error = isolated().fast_forward(&local).expect_err(options);

            assert_eq!(error.kind(), "merge_commit_strategy", "{options}");
            assert!(error.is_refusal());
            assert!(error.to_string().contains(name), "{options}: {error}");
            assert_eq!(head(&local), before, "{options}");
            assert_eq!(git(&local, &["status", "--porcelain"]).unwrap(), "");
        }
    }

    // No strategy runs for a fast-forward, so none of these is a reason to refuse.
    #[test]
    fn fast_forward_reaches_the_upstream_under_every_other_merge_setting() {
        for (key, value) in [
            ("pull.twohead", "ours"),
            ("pull.twohead", "subtree"),
            ("pull.octopus", "ours"),
            ("branch.main.mergeOptions", "-s octopus"),
            ("branch.main.mergeOptions", "-X ours"),
            ("branch.main.mergeOptions", "--no-ff"),
            ("merge.ff", "false"),
            ("pull.ff", "false"),
            ("pull.rebase", "true"),
            ("branch.main.rebase", "true"),
        ] {
            let (temp, remote, local) = clone_with_upstream();
            remote_writes(temp.path(), &remote, &local, "bat.yml", "remote\n");
            git(&local, &["config", key, value]).unwrap();

            isolated().fast_forward(&local).expect(key);

            let upstream = git(&local, &["rev-parse", "origin/main"]).unwrap();
            assert_eq!(head(&local), upstream, "{key} {value}");
            let pulled = fs::read_to_string(local.join("bat.yml")).unwrap();
            assert_eq!(pulled, "remote\n", "{key} {value}");
        }
    }

    #[test]
    fn merge_commit_strategies_are_read_as_git_reads_them() {
        use MergeCommitStrategy::{Ours, Subtree};
        for (options, strategy) in [
            ("-s ours", Some(Ours)),
            ("-sours", Some(Ours)),
            ("-ns ours", Some(Ours)),
            ("-qnsours", Some(Ours)),
            ("--strategy ours", Some(Ours)),
            ("--strategy=subtree", Some(Subtree)),
            ("-s resolve -s 'subtree'", Some(Subtree)),
            ("--stat --strategy", None),
            ("-s", None),
            ("-s octopus", None),
            ("-s oursx", None),
            ("-s Ours", None),
            ("-X ours", None),
            ("-Xours", None),
            ("-X subtree", None),
            ("--strategy-option=ours", None),
            ("--strategy-option ours", None),
            ("--squash ours", None),
            ("ours", None),
            ("", None),
        ] {
            assert_eq!(
                merge_commit_strategy(&merge_option_words(options)),
                strategy,
                "{options}"
            );
        }
    }

    // git exits 0 here, and only the branch's place says that the pull did not end
    // where the remote is.
    #[cfg(unix)]
    #[test]
    fn a_merge_that_ends_elsewhere_than_the_upstream_is_an_error() {
        let (temp, remote, local) = clone_with_upstream();
        remote_writes(temp.path(), &remote, &local, "bat.yml", "remote\n");
        let hook = local.join(".git/hooks/post-merge");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(&hook, "#!/bin/sh\ngit commit -q --allow-empty -m hook\n").unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(&hook, mode).unwrap();
        let was = head(&local);

        let error = isolated().fast_forward(&local).unwrap_err();

        let GitSyncError::NotFastForwarded {
            before,
            now,
            remote,
        } = &error
        else {
            panic!("got {error:?}");
        };
        assert_eq!(before.0, was);
        assert_eq!(now.0, head(&local));
        assert_eq!(
            remote.0,
            git(&local, &["rev-parse", "origin/main"]).unwrap()
        );
        assert!(!error.is_refusal());
        // What the message says to run.
        git(&local, &["reset", "--keep", &before.0]).unwrap();
        assert_eq!(head(&local), was);
    }

    // With `--squash` among the branch's merge options, git stages the remote's
    // changes, leaves HEAD where it was and exits 0.
    #[test]
    fn fast_forward_moves_the_branch_when_squash_is_configured() {
        let (temp, remote, local) = clone_with_upstream();
        remote_writes(temp.path(), &remote, &local, "bat.yml", "remote\n");
        git(&local, &["config", "branch.main.mergeOptions", "--squash"]).unwrap();

        isolated().fast_forward(&local).unwrap();

        assert_eq!(
            head(&local),
            git(&local, &["rev-parse", "origin/main"]).unwrap()
        );
        assert_eq!(git(&local, &["status", "--porcelain"]).unwrap(), "");
    }

    #[test]
    fn fast_forward_without_an_upstream_is_an_error_not_up_to_date() {
        let (_temp, _remote, local) = clone_with_upstream();
        git(&local, &["branch", "--unset-upstream"]).unwrap();

        let result = isolated().fast_forward(&local);

        assert!(
            matches!(
                result,
                Err(GitSyncError::MissingUpstream(
                    MissingUpstream::NoUpstream { .. }
                ))
            ),
            "got {result:?}"
        );
    }

    fn upstream(path: &Path) -> Upstream {
        isolated().upstream(path).unwrap()
    }

    #[test]
    fn a_tracked_branch_has_its_counts() {
        let (temp, remote, local) = clone_with_upstream();
        assert_eq!(upstream(&local), Upstream::IN_STEP);

        advance_remote(temp.path(), &remote);
        for message in ["a", "b"] {
            git(&local, &["commit", "--allow-empty", "-m", message]).unwrap();
        }
        git(&local, &["fetch"]).unwrap();

        assert_eq!(
            upstream(&local),
            Upstream::Tracked {
                ahead: 2,
                behind: 1
            }
        );
    }

    // The upstream can be another local branch, which has no remote of its own.
    #[test]
    fn a_branch_tracking_a_local_one_has_its_counts() {
        let (_temp, _remote, local) = clone_with_upstream();
        git(&local, &["checkout", "-b", "topic", "--track", "main"]).unwrap();
        git(&local, &["commit", "--allow-empty", "-m", "a"]).unwrap();

        assert_eq!(
            upstream(&local),
            Upstream::Tracked {
                ahead: 1,
                behind: 0
            }
        );
    }

    #[test]
    fn a_branch_without_an_upstream_says_how_to_set_one() {
        let (_temp, remote, local) = clone_with_upstream();
        let origin = || "origin".to_string();
        let remedy = || match upstream(&local) {
            Upstream::Missing(MissingUpstream::NoUpstream { branch, remedy, .. }) => {
                assert_eq!(branch, "main");
                remedy
            }
            other => panic!("got {other:?}"),
        };

        git(&local, &["branch", "--unset-upstream"]).unwrap();
        assert_eq!(remedy(), UpstreamRemedy::Track { remote: origin() });

        git(&local, &["update-ref", "-d", "refs/remotes/origin/main"]).unwrap();
        assert_eq!(remedy(), UpstreamRemedy::Push { remote: origin() });

        // With several remotes, `origin` is the default, and without it none is.
        git(&local, &["remote", "add", "b", remote.to_str().unwrap()]).unwrap();
        assert_eq!(remedy(), UpstreamRemedy::Push { remote: origin() });
        git(&local, &["remote", "rename", "origin", "a"]).unwrap();
        assert_eq!(remedy(), UpstreamRemedy::ChooseRemote);

        // A URL names no remote, and it can carry a credential.
        let url = "https://user:secret@h.invalid/r";
        git(&local, &["config", "remote.pushDefault", url]).unwrap();
        assert_eq!(remedy(), UpstreamRemedy::ChooseRemote);
        git(&local, &["config", "remote.pushDefault", "b"]).unwrap();
        let b = "b".to_string();
        assert_eq!(remedy(), UpstreamRemedy::Push { remote: b });
    }

    // git keeps no tracking ref for a remote named by URL, and the URL can hold
    // a credential, so it is in no part of the answer.
    #[test]
    fn a_branch_that_names_its_remote_by_url_has_no_upstream() {
        let (_temp, _remote, local) = clone_with_upstream();
        let url = "https://user:secret@h.invalid/r";
        git(&local, &["config", "branch.main.remote", url]).unwrap();

        let upstream = upstream(&local);

        assert!(
            matches!(
                upstream,
                Upstream::Missing(MissingUpstream::NoUpstream { .. })
            ),
            "{upstream:?}"
        );
        assert!(!format!("{upstream:?}").contains("secret"), "{upstream:?}");
    }

    #[test]
    fn a_branch_in_a_repository_without_a_remote_has_nowhere_to_go() {
        let (_temp, path) = init_repo_for_commits();
        git(&path, &["branch", "-M", "main"]).unwrap();

        let branch = "main".to_string();
        assert_eq!(
            upstream(&path),
            Upstream::Missing(MissingUpstream::NoRemote { branch })
        );
    }

    // Detached with its commits already pushed, and with one that is not.
    #[test]
    fn a_detached_head_has_no_upstream() {
        let detached = Upstream::Missing(MissingUpstream::DetachedHead);
        let (_temp, _remote, local) = clone_with_upstream();
        git(&local, &["checkout", "--detach"]).unwrap();
        assert_eq!(upstream(&local), detached);

        git(&local, &["commit", "--allow-empty", "-m", "a"]).unwrap();
        assert_eq!(upstream(&local), detached);
    }

    // Another branch of the remote holds every commit here, and may be gone as
    // well, so nothing is claimed about what a push would send.
    #[test]
    fn an_upstream_that_is_gone_counts_nothing_as_pushed() {
        let (_temp, remote, local) = clone_with_upstream();
        git(&local, &["push", "origin", "main:kept"]).unwrap();
        git(&remote, &["update-ref", "-d", "refs/heads/main"]).unwrap();
        git(&local, &["fetch", "--prune"]).unwrap();

        let upstream = upstream(&local);

        assert_eq!(
            upstream,
            Upstream::Missing(MissingUpstream::UpstreamGone {
                branch: "main".to_string(),
                remote: "origin".to_string(),
                remote_branch: "main".to_string(),
                stale_ref: None,
                pushed_to: true,
                unborn: false,
            })
        );
        assert_eq!(upstream.unpushed().ok(), Some(None));
    }

    // A clone of an empty remote has its upstream configured and nothing on
    // either side yet.
    #[test]
    fn a_clone_of_an_empty_remote_has_an_upstream_that_is_gone() {
        let temp = tempfile::TempDir::new().unwrap();
        git(temp.path(), &["init", "--bare", "-b", "main", "remote.git"]).unwrap();
        git(temp.path(), &["clone", "remote.git", "local"]).unwrap();
        let local = temp.path().join("local");

        let upstream = upstream(&local);

        assert!(
            matches!(
                upstream,
                Upstream::Missing(MissingUpstream::UpstreamGone { unborn: true, .. })
            ),
            "{upstream:?}"
        );
        let info = isolated().discover_repo(&local).unwrap();
        assert_eq!(info.branch.as_deref(), Some("main"));
    }

    // A branch with no commit yet lacks everything its upstream has.
    #[test]
    fn a_branch_without_a_commit_is_behind_an_upstream_that_has_some() {
        let (_temp, _remote, local) = clone_with_upstream();
        git(&local, &["update-ref", "-d", "HEAD"]).unwrap();

        assert_eq!(
            upstream(&local),
            Upstream::Tracked {
                ahead: 0,
                behind: 1
            }
        );
    }

    // An upstream that is there and cannot be compared with is an error, which
    // no state of its own can hide.
    #[test]
    fn an_upstream_that_cannot_be_read_is_an_error() {
        let (_temp, _remote, local) = clone_with_upstream();
        let missing_commit = "1".repeat(40);
        for content in [missing_commit.as_str(), "not a commit"] {
            fs::write(local.join(".git/refs/remotes/origin/main"), content).unwrap();

            let status = isolated().upstream(&local);

            assert!(
                matches!(
                    status,
                    Err(GitSyncError::OperationFailed { operation, .. })
                        if operation == AHEAD_BEHIND
                ),
                "{content}: {status:?}"
            );
        }
    }

    // Newer versions of git also keep the remote's HEAD, which is left out.
    fn tracking_refs(path: &Path) -> Vec<String> {
        git(
            path,
            &["for-each-ref", "--format=%(refname)", "refs/remotes"],
        )
        .unwrap()
        .lines()
        .filter(|name| !name.ends_with("/HEAD"))
        .map(String::from)
        .collect()
    }

    fn is_gone(result: &Result<Fetched, GitSyncError>) -> bool {
        matches!(result, Err(error) if error.kind() == "upstream_gone")
    }

    // Every ref here is the user's to remove, the upstream's own included, and
    // while it is there the upstream reads as tracked. The command the failure
    // names removes that one alone.
    #[test]
    fn a_fetch_that_misses_the_upstream_fails_and_keeps_every_ref() {
        let (_temp, remote, local) = clone_with_upstream();
        git(&local, &["config", "fetch.pruneTags", "true"]).unwrap();
        git(&local, &["tag", "mine"]).unwrap();
        for name in ["kept", "other"] {
            git(&local, &["push", "origin", &format!("main:{name}")]).unwrap();
        }
        for name in ["main", "other"] {
            git(
                &remote,
                &["update-ref", "-d", &format!("refs/heads/{name}")],
            )
            .unwrap();
        }

        let fetched = isolated().fetch(&local);

        assert!(is_gone(&fetched), "{fetched:?}");
        assert_eq!(
            tracking_refs(&local),
            ["kept", "main", "other"].map(|name| format!("refs/remotes/origin/{name}"))
        );
        assert_eq!(upstream(&local), Upstream::IN_STEP);

        let says = fetched.unwrap_err().to_string();
        assert!(says.ends_with("git branch -dr origin/main"), "{says}");
        git(&local, &["branch", "-dr", "origin/main"]).unwrap();
        assert_eq!(
            tracking_refs(&local),
            ["refs/remotes/origin/kept", "refs/remotes/origin/other"]
        );
        assert_eq!(upstream(&local).label(), "upstream_gone");
        assert_eq!(git(&local, &["tag"]).unwrap(), "mine");
    }

    // An earlier fetch's commits are all new to a branch that has none.
    #[test]
    fn a_fetch_that_misses_the_upstream_keeps_commits_for_a_branch_without_one() {
        let (_temp, remote, local) = clone_with_upstream();
        let kept = head(&local);
        git(&local, &["update-ref", "-d", "HEAD"]).unwrap();
        git(&remote, &["update-ref", "-d", "refs/heads/main"]).unwrap();

        let fetched = isolated().fetch(&local);

        assert!(
            matches!(fetched, Ok(Fetched::OnlyKeptCommits(_))),
            "{fetched:?}"
        );
        isolated().fast_forward(&local).unwrap();
        assert_eq!(head(&local), kept);
    }

    // The user's prune settings reach the fetch, and the upstream it removed the
    // ref of is reported as gone with no ref left to name.
    #[test]
    fn a_fetch_that_prunes_the_gone_upstream_reports_it_without_a_ref() {
        for key in ["fetch.prune", "remote.origin.prune"] {
            let (_temp, remote, local) = clone_with_upstream();
            git(&local, &["config", key, "true"]).unwrap();
            git(&local, &["push", "origin", "main:kept"]).unwrap();
            git(&remote, &["update-ref", "-d", "refs/heads/main"]).unwrap();

            let fetched = isolated().fetch(&local);

            assert!(is_gone(&fetched), "{key}: {fetched:?}");
            assert_eq!(tracking_refs(&local), ["refs/remotes/origin/kept"], "{key}");
            assert_eq!(upstream(&local).label(), "upstream_gone", "{key}");
            let says = fetched.unwrap_err().to_string();
            assert!(
                says.contains("Pushing a commit creates it"),
                "{key}: {says}"
            );
            assert!(!says.contains("git branch -dr"), "{key}: {says}");
        }
    }

    // The tracking ref can be the last name of commits the remote dropped.
    #[test]
    fn a_fetch_that_misses_the_upstream_keeps_commits_only_its_ref_names() {
        let (temp, remote, local) = clone_with_upstream();
        advance_remote(temp.path(), &remote);
        git(&local, &["fetch"]).unwrap();
        git(&remote, &["update-ref", "-d", "refs/heads/main"]).unwrap();

        let theirs = git(&local, &["rev-parse", "origin/main"]).unwrap();

        let fetched = isolated().fetch(&local).unwrap();

        assert!(
            matches!(&fetched, Fetched::OnlyKeptCommits(gone) if gone.label() == "upstream_gone"),
            "{fetched:?}"
        );
        assert_eq!(tracking_refs(&local), ["refs/remotes/origin/main"]);

        let merged = isolated().fast_forward(&local).unwrap();
        assert!(
            matches!(merged, FastForwardResult::Advanced { .. }),
            "{merged:?}"
        );
        assert_eq!(head(&local), theirs);
        assert_eq!(tracking_refs(&local), ["refs/remotes/origin/main"]);
    }

    // A mirror's refspec keeps the upstream in the branch itself.
    #[test]
    fn a_fetch_that_misses_the_upstream_keeps_the_branch() {
        let (_temp, remote, local) = clone_with_upstream();
        let mirror = "+refs/heads/*:refs/heads/*";
        git(&local, &["config", "remote.origin.fetch", mirror]).unwrap();
        git(&remote, &["update-ref", "-d", "refs/heads/main"]).unwrap();

        let fetched = isolated().fetch(&local);

        assert!(is_gone(&fetched), "{fetched:?}");
        let says = fetched.unwrap_err().to_string();
        assert!(!says.contains("git branch -dr"), "{says}");
        git(&local, &["rev-parse", "--verify", "refs/heads/main"]).unwrap();
    }

    // A clone of one branch, on a second branch pushed from it. git records the
    // upstream and has no tracking ref for it.
    fn single_branch_clone() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let (temp, remote, _) = clone_with_upstream();
        let local = temp.path().join("single");
        let url = format!("file://{}", remote.display());
        let to = local.to_str().unwrap();
        git(temp.path(), &["clone", "--depth", "1", &url, to]).unwrap();
        configure_identity(&local);
        git(&local, &["checkout", "-b", "feature"]).unwrap();
        git(&local, &["commit", "--allow-empty", "-m", "f"]).unwrap();
        git(&local, &["push", "-u", "origin", "feature"]).unwrap();
        (temp, remote, local)
    }

    // The second clone adds a commit to the remote's `feature`.
    fn advance_feature(temp: &Path, remote: &Path) {
        let other = other_clone(temp, remote);
        git(&other, &["checkout", "feature"]).unwrap();
        git(&other, &["commit", "--allow-empty", "-m", "theirs"]).unwrap();
        git(&other, &["push"]).unwrap();
    }

    // The command the state suggests ends it.
    #[test]
    fn an_upstream_no_refspec_covers_is_uncounted_until_it_is_fetched() {
        let (_temp, _remote, local) = single_branch_clone();
        let expected = UncountedUpstream {
            branch: "feature".to_string(),
            remote: "origin".to_string(),
            remote_branch: "feature".to_string(),
        };
        assert_eq!(upstream(&local), Upstream::Uncounted(expected));

        let add = ["remote", "set-branches", "--add", "origin", "feature"];
        git(&local, &add).unwrap();
        git(&local, &["fetch"]).unwrap();

        assert_eq!(upstream(&local), Upstream::IN_STEP);
    }

    // The fetch records what it found in FETCH_HEAD alone, which is enough to
    // fast-forward to and to tell a branch that diverged.
    #[test]
    fn fast_forward_follows_an_uncounted_upstream() {
        let (temp, remote, local) = single_branch_clone();
        let pull = || {
            isolated().fetch(&local).unwrap();
            isolated().fast_forward(&local).unwrap()
        };
        assert!(matches!(pull(), FastForwardResult::AlreadyUpToDate));

        advance_feature(temp.path(), &remote);
        let result = pull();
        assert!(
            matches!(
                result,
                FastForwardResult::Advanced {
                    commit_count: 1,
                    ..
                }
            ),
            "{result:?}"
        );
        assert_eq!(
            head(&local),
            git(&remote, &["rev-parse", "feature"]).unwrap()
        );

        advance_feature(temp.path(), &remote);
        git(&local, &["commit", "--allow-empty", "-m", "mine"]).unwrap();
        assert!(matches!(pull(), FastForwardResult::Diverged));
    }

    #[test]
    fn a_fetch_that_misses_an_uncounted_upstream_fails() {
        let (_temp, remote, local) = single_branch_clone();
        git(&remote, &["update-ref", "-d", "refs/heads/feature"]).unwrap();

        let fetched = isolated().fetch(&local);

        assert!(is_gone(&fetched), "{fetched:?}");
    }

    // The branch's own remote is named, not the first one git lists.
    #[test]
    fn a_repository_names_the_remote_its_branch_syncs_with() {
        let (_temp, remote, local) = clone_with_upstream();
        let url = remote.to_str().unwrap();
        git(&local, &["remote", "add", "a", url]).unwrap();
        git(&local, &["remote", "rename", "origin", "z"]).unwrap();
        let names = || {
            let info = isolated().discover_repo(&local).unwrap();
            let push = isolated().push_destination(&local).unwrap();
            (info.pulls_from.map(|from| from.remote), push.remote)
        };
        let named = |name: &str| Some(name.to_string());

        assert_eq!(names(), (named("z"), named("z")));
        // git pushes to another remote than it fetches from when told to.
        git(&local, &["config", "remote.pushDefault", "a"]).unwrap();
        assert_eq!(names(), (named("z"), named("a")));
        git(&local, &["config", "branch.main.pushRemote", "z"]).unwrap();
        assert_eq!(names(), (named("z"), named("z")));
        git(&local, &["config", "--unset", "branch.main.pushRemote"]).unwrap();
        git(&local, &["config", "--unset", "remote.pushDefault"]).unwrap();
        git(&local, &["branch", "--unset-upstream"]).unwrap();
        assert_eq!(names(), (None, None));
    }

    // `git push` itself is asked where it sends the branch, under each setting that
    // bears on it, and selfie's answer has to be the same.
    #[test]
    fn a_push_destination_is_where_git_push_goes() {
        const BACKUP: &[&str] = &["config", "remote.pushDefault", "backup"];
        const BRANCH: &[&str] = &["config", "branch.main.pushRemote", "backup"];
        const DEFAULTS: [&str; 6] = ["", "simple", "current", "upstream", "matching", "nothing"];
        // Nothing below sends anything, so the cases share a repository, and each
        // starts from its own configuration.
        let (temp, _remote, local) = clone_with_upstream();
        git(temp.path(), &["init", "-q", "--bare", "backup.git"]).unwrap();
        let backup = temp.path().join("backup.git");
        git(
            &local,
            &["remote", "add", "backup", backup.to_str().unwrap()],
        )
        .unwrap();
        // `matching` sends only what the remote has already.
        git(&local, &["push", "-q", "backup", "main"]).unwrap();
        git(&local, &["push", "-q", "origin", "main:trunk"]).unwrap();
        let config = local.join(".git/config");
        let plain = fs::read(&config).unwrap();

        let mut seen = std::collections::BTreeMap::new();
        for push_remote in [None, Some(BACKUP), Some(BRANCH)] {
            for upstream_branch in ["main", "trunk"] {
                for default in DEFAULTS {
                    let case = format!("{push_remote:?} {upstream_branch} {default:?}");
                    fs::write(&config, &plain).unwrap();
                    let merge = format!("refs/heads/{upstream_branch}");
                    git(&local, &["config", "branch.main.merge", &merge]).unwrap();
                    if let Some(setting) = push_remote {
                        git(&local, setting).unwrap();
                    }
                    if !default.is_empty() {
                        git(&local, &["config", "push.default", default]).unwrap();
                    }
                    let to = if push_remote.is_some() {
                        "backup"
                    } else {
                        "origin"
                    };
                    let push = isolated().push_destination(&local).unwrap();
                    let args = ["push", "--porcelain", "--dry-run"];
                    let output = git_output(ConfigScope::Isolated, &local, "push", &args).unwrap();

                    let listed = String::from_utf8_lossy(&output.stdout);
                    // The first field pair is `source:destination`.
                    let sent = listed.lines().find_map(|line| {
                        let (source, sent) = line.split('\t').nth(1)?.split_once(':')?;
                        let of_main = ["refs/heads/main", "HEAD"].contains(&source);
                        of_main.then(|| sent.trim_start_matches("refs/heads/").to_string())
                    });
                    let label = match &push.target {
                        PushTarget::Upstream => {
                            assert_eq!(sent.as_deref(), Some(upstream_branch), "{case}");
                            "upstream"
                        }
                        PushTarget::Other { to: other, .. } => {
                            assert_eq!(other.remote, to, "{case}");
                            assert_eq!(sent.as_ref(), Some(&other.branch), "{case}");
                            "other"
                        }
                        PushTarget::Unresolved { refusal: None, .. } => {
                            panic!("{case}: git pushes to a named remote")
                        }
                        PushTarget::Unresolved {
                            refusal: Some(reason),
                            ..
                        } => {
                            let stderr = String::from_utf8_lossy(&output.stderr);
                            let said = BoundedText::of(&stderr.trim());
                            assert_eq!(reason.to_string(), said.to_string(), "{case}");
                            "refused"
                        }
                    };
                    assert_eq!(
                        label == "refused",
                        output.status.code() == Some(128),
                        "{case}"
                    );
                    assert_eq!(push.remote.as_deref(), Some(to), "{case}");
                    *seen.entry(label).or_insert(0) += 1;
                }
            }
        }
        let expected = [("other", 18), ("refused", 12), ("upstream", 6)];
        assert_eq!(seen, expected.into());
    }

    // Whatever a push refspec sends and `push.default` is, the count is of the upstream,
    // or of the branch of the same name on a separate push remote.
    #[test]
    fn a_push_refspec_does_not_change_what_a_push_is_counted_against() {
        let specs = [
            "refs/heads/main:refs/heads/trunk",
            "refs/heads/other",
            "HEAD",
            "HEAD:refs/for/main",
            ":refs/heads/main",
        ];
        for spec in specs {
            for default in ["simple", "nothing"] {
                let (temp, _remote, local) = clone_with_upstream();
                git(temp.path(), &["init", "-q", "--bare", "backup.git"]).unwrap();
                git(&local, &["remote", "add", "backup", "../backup.git"]).unwrap();
                git(&local, &["push", "-q", "backup", "main"]).unwrap();
                git(&local, &["push", "-q", "origin", "main:trunk"]).unwrap();
                git(&local, &["config", "branch.main.merge", "refs/heads/trunk"]).unwrap();
                git(&local, &["commit", "-q", "--allow-empty", "-m", "mine"]).unwrap();
                git(&local, &["config", "push.default", default]).unwrap();
                let destination = || isolated().push_destination(&local).unwrap();
                for remote in ["origin", "backup"] {
                    let key = format!("remote.{remote}.push");
                    git(&local, &["config", &key, spec]).unwrap();
                }

                let to_origin = destination();
                git(&local, &["config", "remote.pushDefault", "backup"]).unwrap();
                let to_backup = destination();

                let case = format!("{spec} {default}");
                assert!(
                    matches!(to_origin.target, PushTarget::Upstream),
                    "{case}: {to_origin:?}"
                );
                let PushTarget::Other { to, waiting, .. } = &to_backup.target else {
                    panic!("{case}: {to_backup:?}");
                };
                assert_eq!((&*to.remote, &*to.branch), ("backup", "main"), "{case}");
                assert_eq!(*waiting, Waiting::Counted(1), "{case}");
                assert!(to_origin.ignores_refspecs, "{case}");
                assert!(to_backup.ignores_refspecs, "{case}");
            }
        }
    }

    // The counts are against the copy of the push remote's branch, whatever that
    // remote's refspec calls it.
    #[test]
    fn what_waits_is_counted_against_the_push_remotes_branch() {
        let (temp, _remote, local) = clone_with_upstream();
        git(temp.path(), &["init", "-q", "--bare", "backup.git"]).unwrap();
        let backup = temp.path().join("backup.git");
        git(
            &local,
            &["remote", "add", "backup", backup.to_str().unwrap()],
        )
        .unwrap();
        git(&local, &["config", "remote.pushDefault", "backup"]).unwrap();
        let waiting = || match isolated().push_destination(&local).unwrap().target {
            PushTarget::Other { waiting, .. } => waiting,
            other => panic!("{other:?}"),
        };
        let refspec = |spec: &str| {
            git(&local, &["config", "remote.backup.fetch", spec]).unwrap();
        };

        assert_eq!(waiting(), Waiting::NotThere);
        refspec("+refs/heads/*:refs/kept/*");
        git(&local, &["push", "-q", "backup", "main"]).unwrap();
        git(&local, &["commit", "--allow-empty", "-m", "mine"]).unwrap();
        assert_eq!(waiting(), Waiting::Counted(1));
        refspec("+refs/heads/other:refs/remotes/backup/other");
        assert_eq!(waiting(), Waiting::Uncounted);
        refspec("+refs/*:refs/*");
        assert_eq!(waiting(), Waiting::Uncounted);
    }

    // A URL can hold a credential, and nothing is kept of what is at one.
    #[test]
    fn a_push_to_a_url_is_not_counted_against_the_upstream() {
        let (_temp, _remote, local) = clone_with_upstream();
        let url = "https://user:secret@h.invalid/r";
        git(&local, &["config", "remote.pushDefault", url]).unwrap();

        let push = isolated().push_destination(&local).unwrap();

        assert_eq!(push.unpushed(&upstream(&local)).ok(), Some(None));
        assert_eq!(push.label(), Some("unresolved"));
        let told = format!("{push:?}{}", push.uncounted_message().unwrap());
        assert!(!told.contains("secret"), "{told}");
    }

    // git can push to a URL in place of a remote's name. The URL stays out of the
    // answer because it can hold a credential.
    #[test]
    fn a_branch_with_somewhere_to_push_needs_no_named_remote() {
        let (_temp, _remote, local) = clone_with_upstream();
        git(&local, &["remote", "remove", "origin"]).unwrap();
        assert_eq!(upstream(&local).label(), "no_remote");
        assert!(upstream(&local).unpushed().is_err());
        // A name no remote has is not somewhere to push.
        git(&local, &["config", "remote.pushDefault", "absent"]).unwrap();
        assert_eq!(upstream(&local).label(), "no_remote");

        let url = "https://user:secret@h.invalid/r";
        git(&local, &["config", "remote.pushDefault", url]).unwrap();

        let upstream = upstream(&local);
        assert_eq!(upstream.label(), "no_upstream");
        assert_eq!(upstream.unpushed().ok(), Some(None));
        assert!(!format!("{upstream:?}").contains("secret"), "{upstream:?}");
        assert_eq!(isolated().push_destination(&local).unwrap().remote, None);
    }

    // Asking changes nothing: not the remote, nor the upstream that
    // `push.autoSetupRemote` has the push itself set.
    #[test]
    fn asking_about_a_push_sends_nothing() {
        let (_temp, remote, local) = clone_with_upstream();
        git(&local, &["branch", "--unset-upstream"]).unwrap();
        git(&local, &["config", "push.autoSetupRemote", "true"]).unwrap();
        git(&local, &["commit", "--allow-empty", "-m", "mine"]).unwrap();
        let before = git(&remote, &["rev-parse", "main"]).unwrap();

        isolated().check_push(&local).unwrap();

        assert_eq!(git(&remote, &["rev-parse", "main"]).unwrap(), before);
        assert_eq!(upstream(&local).label(), "no_upstream");
        isolated().push(&local).unwrap();
        assert_eq!(git(&remote, &["rev-parse", "main"]).unwrap(), head(&local));
        assert_eq!(upstream(&local), Upstream::IN_STEP);
    }

    #[test]
    fn a_push_lists_the_branch_only_when_git_sent_it_or_had_it_there() {
        let main = "refs/heads/main";
        for flag in [" ", "+", "*", "="] {
            for from in [main, "HEAD"] {
                let stdout = format!("To /r\n{flag}\t{from}:refs/heads/x\t[new branch]\nDone\n");
                assert!(push_lists(&stdout, main), "{stdout}");
            }
        }
        for line in [
            "!\trefs/heads/main:refs/heads/main\t[rejected] (fetch first)",
            "-\t:refs/heads/main\t[deleted]",
            "*\trefs/heads/other:refs/heads/main\t[new branch]",
            "*\trefs/tags/main:refs/tags/main\t[new tag]",
            "Would set upstream of 'main' to 'main' of 'origin'",
            "",
        ] {
            let stdout = format!("To /r\n{line}\nDone\n");
            assert!(!push_lists(&stdout, main), "{stdout}");
        }
    }

    #[test]
    fn fast_forward_reports_a_diverged_branch() {
        let (temp, remote, local) = clone_with_upstream();
        advance_remote(temp.path(), &remote);
        git(&local, &["commit", "--allow-empty", "-m", "local"]).unwrap();
        git(&local, &["fetch"]).unwrap();

        let result = isolated().fast_forward(&local).unwrap();
        assert!(
            matches!(result, FastForwardResult::Diverged),
            "got {result:?}"
        );
    }

    #[test]
    fn a_push_the_remote_is_ahead_of_is_rejected_with_the_pull_advice() {
        let (temp, remote, local) = clone_with_upstream();
        advance_remote(temp.path(), &remote);
        git(&local, &["commit", "--allow-empty", "-m", "local"]).unwrap();

        let error = isolated().push(&local).expect_err("push must be rejected");

        assert!(matches!(error, GitSyncError::PushRejected), "got: {error}");
    }

    #[test]
    fn a_push_by_a_head_refspec_that_the_remote_is_ahead_of_is_rejected() {
        let (temp, remote, local) = clone_with_upstream();
        advance_remote(temp.path(), &remote);
        git(&local, &["commit", "--allow-empty", "-m", "local"]).unwrap();
        git(
            &local,
            &["config", "remote.origin.push", "HEAD:refs/heads/main"],
        )
        .unwrap();

        let error = isolated().push(&local).expect_err("push must be rejected");

        assert!(matches!(error, GitSyncError::PushRejected), "got: {error}");
    }

    #[test]
    fn a_push_the_remote_refuses_gives_no_merge_advice() {
        let (_temp, remote, local) = clone_with_upstream();
        // The isolated template directory is empty, so the bare remote has no
        // hooks directory yet.
        fs::create_dir_all(remote.join("hooks")).unwrap();
        let hook = remote.join("hooks/pre-receive");
        fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        git(&local, &["commit", "--allow-empty", "-m", "local"]).unwrap();

        let error = isolated().push(&local).expect_err("the hook must refuse");

        assert!(
            matches!(error, GitSyncError::OperationFailed { .. }),
            "got: {error}"
        );
        assert!(
            !error.to_string().contains("Merge or rebase"),
            "got: {error}"
        );
    }

    #[test]
    fn a_rejected_tag_beside_a_pushed_branch_gives_no_merge_advice() {
        let (_temp, remote, local) = clone_with_upstream();
        // The remote already has `v1` at the first commit; the local `v1` is on a
        // newer one, and the push refspecs send both it and the branch.
        git(&remote, &["tag", "v1"]).unwrap();
        git(&local, &["commit", "--allow-empty", "-m", "local"]).unwrap();
        git(&local, &["tag", "v1"]).unwrap();
        for refspec in ["refs/heads/main", "refs/tags/v1"] {
            git(
                &local,
                &[
                    "config",
                    "--add",
                    "remote.origin.push",
                    &format!("{refspec}:{refspec}"),
                ],
            )
            .unwrap();
        }

        let error = isolated()
            .push(&local)
            .expect_err("the tag must be rejected");

        assert!(
            matches!(error, GitSyncError::OperationFailed { .. }),
            "got: {error}"
        );
        assert!(
            !error.to_string().contains("Merge or rebase"),
            "got: {error}"
        );
        assert!(
            error.to_string().contains("refs/tags/v1:refs/tags/v1"),
            "the failed ref must be named, got: {error}"
        );
    }

    #[test]
    fn a_refused_push_names_the_ref_and_the_reason() {
        let (_temp, remote, local) = clone_with_upstream();
        fs::create_dir_all(remote.join("hooks")).unwrap();
        let hook = remote.join("hooks/pre-receive");
        fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        git(&local, &["commit", "--allow-empty", "-m", "local"]).unwrap();

        let error = isolated().push(&local).expect_err("the hook must refuse");

        assert!(
            error
                .to_string()
                .contains("[remote rejected] (pre-receive hook declined)"),
            "got: {error}"
        );
    }

    #[test]
    fn a_push_accepted_by_the_remote_succeeds() {
        let (_temp, _remote, local) = clone_with_upstream();
        git(&local, &["commit", "--allow-empty", "-m", "local"]).unwrap();

        isolated().push(&local).unwrap();
    }
}
