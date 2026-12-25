// What the sync commands do when the current branch has no remote branch to
// sync with, driven through the real binary over a real repository with a
// local bare remote.

pub mod common;

use std::fs;

use common::{
    CLEAN, FAILED, RunOutput, USAGE, git, git_output, pushed_repo, run_sandboxed, valid_spec,
};
use tempfile::TempDir;
use test_common::push_from_another_machine;

// A way for the branch to have nothing to sync with, and what selfie says.
struct State {
    name: &'static str,
    // git commands that turn a pushed repository into this state.
    setup: &'static [&'static [&'static str]],
    says: &'static str,
}

const NO_REMOTE: State = State {
    name: "no remote",
    setup: &[&["remote", "remove", "origin"]],
    says: "Branch 'main' has no upstream, and the repository has no remote. Add one with \
           'git remote add origin <url>', then set the upstream with: git push -u origin main",
};
const NEVER_PUSHED: State = State {
    name: "a remote and no upstream",
    setup: &[
        &["branch", "--unset-upstream"],
        &["update-ref", "-d", "refs/remotes/origin/main"],
    ],
    says: "Branch 'main' has no upstream, so there is nothing to pull from or compare \
           with. Set one with: git push -u origin main",
};
const NOT_TRACKED: State = State {
    name: "a remote branch of the same name that is not the upstream",
    setup: &[&["branch", "--unset-upstream"]],
    says: "Branch 'main' has no upstream, so there is nothing to pull from or compare \
           with. Set one with: git branch -u origin/main",
};
const DETACHED: State = State {
    name: "a detached HEAD",
    setup: &[&["checkout", "-q", "--detach"]],
    says: "HEAD is detached, so there is no branch to sync. Finish any rebase or bisect in \
           progress, or check out a branch with 'git switch'.",
};
const REFUSED: [State; 4] = [NO_REMOTE, NEVER_PUSHED, NOT_TRACKED, DETACHED];
// Where no push can go, whatever git's settings say.
const NOWHERE_TO_PUSH: [State; 2] = [NO_REMOTE, DETACHED];

const GONE: &str = "Branch 'main' tracks 'main' on remote 'origin', which was not there at the \
                    last fetch. Pushing a commit creates it; to track another branch, run \
                    'git branch -u'.";

// The same, while the ref an earlier fetch left is still here.
const GONE_WITH_REF: &str = "Branch 'main' tracks 'main' on remote 'origin', which was not there \
                             at the last fetch. 'origin/main' here is left from an earlier \
                             fetch, and 'sync status' and 'sync push' compare with it. Once your \
                             branch has its commits, remove it with: git branch -dr origin/main";

// What `GONE_WITH_REF` tells the user to run.
fn remove_the_stale_ref(temp_dir: &TempDir) {
    let packages = temp_dir.path().join("packages");
    git(&packages, &["branch", "-dr", "origin/main"]);
}

fn repo_in(state: &State) -> TempDir {
    let temp_dir = pushed_repo();
    for args in state.setup {
        git(&temp_dir.path().join("packages"), args);
    }
    temp_dir
}

// Deletes the remote's only branch. The local tracking ref goes too when
// `pruned`, as after a fetch that prunes.
fn delete_remote_branch(temp_dir: &TempDir, pruned: bool) {
    git(
        &temp_dir.path().join("remote.git"),
        &["update-ref", "-d", "refs/heads/main"],
    );
    if pruned {
        git(&temp_dir.path().join("packages"), &["fetch", "-q", "-p"]);
    }
}

fn edit_bat(temp_dir: &TempDir) {
    let edited = format!("{}description: edited\n", valid_spec("bat"));
    fs::write(temp_dir.path().join("packages/bat.yml"), edited).unwrap();
}

fn assert_says(out: &RunOutput, code: i32, says: &str, case: &str) {
    let shown = common::shown(out);
    assert_eq!(out.code, Some(code), "{case}: {shown}");
    assert!(shown.contains(says), "{case}: {shown}");
    // The dotfiles line counts what is up to date, which is about no branch.
    let about_the_branch: Vec<&str> = shown
        .lines()
        .filter(|line| !line.contains("Dotfiles in "))
        .collect();
    for claim in ["Nothing to push", "p to date", "fatal:"] {
        assert!(
            !about_the_branch.iter().any(|line| line.contains(claim)),
            "{case} says {claim:?}: {shown}"
        );
    }
}

// The run found nothing to send, so it did not contact a remote either.
fn assert_nothing_to_push(out: &RunOutput, case: &str) {
    let shown = common::shown(out);
    assert_eq!(out.code, Some(CLEAN), "{case}: {shown}");
    assert!(shown.contains("Nothing to push"), "{case}: {shown}");
    for claim in ["Pushing", "Asking", "creates it"] {
        assert!(!shown.contains(claim), "{case} says {claim:?}: {shown}");
    }
}

// As `assert_says`, for a failure that relays git's own words.
fn assert_git_refused(out: &RunOutput, says: &str, case: &str) {
    let shown = common::shown(out);
    assert_eq!(out.code, Some(FAILED), "{case}: {shown}");
    // git and selfie both wrap lines.
    let words = shown.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(words.contains(says), "{case}: {shown}");
    for claim in ["Nothing to push", "p to date", "Pushed"] {
        assert!(!shown.contains(claim), "{case} says {claim:?}: {shown}");
    }
}

// A push that has nowhere to go is refused each time it runs, before it
// commits or stages anything.
#[test]
fn a_push_with_nowhere_to_go_is_refused_every_time_and_commits_nothing() {
    for state in &NOWHERE_TO_PUSH {
        let temp_dir = repo_in(state);
        let packages = temp_dir.path().join("packages");
        edit_bat(&temp_dir);
        let head = git_output(&packages, &["rev-parse", "HEAD"]);

        for run in ["first", "second"] {
            let case = format!("{}, {run} run", state.name);
            let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

            assert_says(&out, FAILED, state.says, &case);
            assert_eq!(
                git_output(&packages, &["rev-parse", "HEAD"]),
                head,
                "{case}"
            );
            assert_eq!(
                git_output(&packages, &["diff", "--cached", "--name-only"]),
                "",
                "{case}"
            );
        }
    }
}

// The commit is on this machine alone, so a clean tree is not nothing to push.
#[test]
fn a_push_of_an_unpushed_commit_with_nowhere_to_go_is_refused() {
    for state in &NOWHERE_TO_PUSH {
        let temp_dir = repo_in(state);
        let packages = temp_dir.path().join("packages");
        edit_bat(&temp_dir);
        git(&packages, &["commit", "-q", "-a", "-m", "unpushed"]);

        let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

        assert_says(&out, FAILED, state.says, state.name);
    }
}

#[test]
fn a_pull_without_an_upstream_is_refused_in_the_same_words() {
    for state in &REFUSED {
        let temp_dir = repo_in(state);

        let out = run_sandboxed(&temp_dir, &["sync", "pull"]);

        assert_says(&out, FAILED, state.says, state.name);
        assert!(!common::shown(&out).contains("Fetching"), "{}", state.name);
    }
}

// Status answered what it was asked, so it exits 0 as it does over uncommitted
// changes, unpushed commits and drift.
#[test]
fn status_reports_the_missing_upstream_on_stdout() {
    for state in &REFUSED {
        let temp_dir = repo_in(state);

        let out = run_sandboxed(&temp_dir, &["sync", "status"]);

        assert_says(&out, CLEAN, state.says, state.name);
        assert!(out.stdout.contains(state.says), "{}", state.name);
        assert!(!out.stdout.contains("✓ Repository"), "{}", state.name);
        assert!(
            out.stdout.contains("No uncommitted changes"),
            "{}",
            state.name
        );
    }
}

// A repository `git init` has just made holds no commit, so there is nothing
// `git push -u` could push yet.
#[test]
fn a_branch_without_a_commit_is_told_to_commit_first() {
    let temp_dir = common::setup_default_test_config();
    let packages = temp_dir.path().join("packages");
    let remote = temp_dir.path().join("remote.git");
    fs::write(packages.join("bat.yml"), valid_spec("bat")).unwrap();
    git(&packages, &["init", "-q", "-b", "main"]);
    git(
        &packages,
        &["init", "-q", "--bare", remote.to_str().unwrap()],
    );
    git(
        &packages,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    let says = "Branch 'main' has no upstream, so there is nothing to pull from or compare with. \
                Make the branch's first commit, then set one with: git push -u origin main";

    let pull = run_sandboxed(&temp_dir, &["sync", "pull"]);
    assert_says(&pull, FAILED, says, "pull");
    let status = run_sandboxed(&temp_dir, &["sync", "status"]);
    assert_says(&status, CLEAN, says, "status");
    assert!(status.stdout.contains("(main)"), "{}", status.stdout);

    // git cannot be asked about a branch with no commit, so the push makes one
    // first. It is still waiting on the next run, which must not pass over it.
    for args in [
        &["config", "user.email", "t@t.example"][..],
        &["config", "user.name", "t"],
        &["config", "commit.gpgsign", "false"],
    ] {
        git(&packages, args);
    }
    for run in ["first", "second"] {
        let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
        assert_git_refused(&push, "has no upstream branch", run);
        assert_eq!(
            git_output(&packages, &["rev-list", "--count", "HEAD"]),
            "1",
            "{run}"
        );
    }
    git(&packages, AUTO);
    let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
    assert_says(&push, CLEAN, "Pushed ", "allowed");
    assert_eq!(
        git_output(&remote, &["rev-parse", "main"]),
        git_output(&packages, &["rev-parse", "HEAD"])
    );
}

// The upstream is configured, so the push goes where the user said, and
// creates the branch there.
#[test]
fn a_push_creates_an_upstream_branch_that_is_gone() {
    for edited in [true, false] {
        let temp_dir = pushed_repo();
        let packages = temp_dir.path().join("packages");
        delete_remote_branch(&temp_dir, true);
        if edited {
            edit_bat(&temp_dir);
        }

        let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

        let shown = common::shown(&out);
        assert_eq!(out.code, Some(CLEAN), "{shown}");
        assert!(!shown.contains("Nothing to push"), "{shown}");
        assert!(
            shown.contains("was not there at the last fetch, so this push creates it"),
            "{shown}"
        );
        assert_eq!(
            git_output(&temp_dir.path().join("remote.git"), &["rev-parse", "main"]),
            git_output(&packages, &["rev-parse", "HEAD"]),
        );
        assert!(shown.contains("Pushed to remote"), "{shown}");
    }
}

// What waits cannot be counted here, and a push without the message would send
// it, so the message is refused or reported as unused, never dropped.
#[test]
fn a_message_with_nothing_to_commit_is_not_dropped_when_nothing_can_be_counted() {
    let temp_dir = pushed_repo();
    delete_remote_branch(&temp_dir, true);
    let args = ["sync", "push", "--batch", "--yes", "--message", "nightly"];
    let remote_heads = || {
        git_output(
            &temp_dir.path().join("remote.git"),
            &["for-each-ref", "refs/heads"],
        )
    };

    let refused = run_sandboxed(&temp_dir, &args);
    assert_says(
        &refused,
        FAILED,
        "Commits already made cannot be counted; a push without a message pushes any that are \
         waiting",
        "refused",
    );
    assert_eq!(remote_heads(), "");

    let pushed = run_sandboxed(&temp_dir, &[&args[..], &["--push-waiting"]].concat());
    assert_says(&pushed, CLEAN, "message given was not used", "pushed");
    assert!(remote_heads().contains("refs/heads/main"));
}

// A push that cannot ask for the messages commits nothing, so it creates nothing.
#[test]
fn a_refused_push_does_not_say_that_it_creates_the_upstream() {
    let temp_dir = pushed_repo();
    delete_remote_branch(&temp_dir, true);
    edit_bat(&temp_dir);

    let out = run_sandboxed(&temp_dir, &["sync", "push"]);

    assert_says(&out, USAGE, "so a push would create it", "no terminal");
    assert!(!out.stderr.contains("this push"), "{}", common::shown(&out));
}

// The remote answers the fetch without the branch, whether or not the tracking
// ref from an earlier fetch is still here. That ref is the user's to remove, and
// until then the status and the push compare with it, as git does.
#[test]
fn a_pull_from_an_upstream_that_is_gone_fails() {
    for pruned in [true, false] {
        let case = format!("pruned: {pruned}");
        let temp_dir = pushed_repo();
        let packages = temp_dir.path().join("packages");
        delete_remote_branch(&temp_dir, pruned);

        let pull = run_sandboxed(&temp_dir, &["sync", "pull"]);

        if pruned {
            assert_says(&pull, FAILED, GONE, &case);
        } else {
            assert_says(&pull, FAILED, GONE_WITH_REF, &case);
            git(&packages, &["rev-parse", "--verify", "origin/main"]);
            let status = run_sandboxed(&temp_dir, &["sync", "status"]);
            assert!(
                status.stdout.contains("Up to date with origin/main"),
                "{}",
                status.stdout
            );
            remove_the_stale_ref(&temp_dir);
        }
        let status = run_sandboxed(&temp_dir, &["sync", "status"]);
        assert_says(&status, CLEAN, GONE, &case);
        let push = common::shown(&run_sandboxed(&temp_dir, &["sync", "push", "--yes"]));
        assert!(push.contains("Pushed to remote"), "{push}");
    }
}

// Another machine's commit, fetched here and not merged, is on no other ref
// once the remote's branch is deleted.
fn repo_with_a_fetched_commit_of_a_deleted_branch() -> (TempDir, String) {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    let other = temp_dir.path().join("other");
    git(temp_dir.path(), &["clone", "-q", "remote.git", "other"]);
    for args in [
        &["config", "user.email", "t@t.example"][..],
        &["config", "user.name", "t"],
        &["config", "commit.gpgsign", "false"],
        &["commit", "-q", "--allow-empty", "-m", "theirs"],
        &["push", "-q"],
    ] {
        git(&other, args);
    }
    git(&packages, &["fetch", "-q"]);
    delete_remote_branch(&temp_dir, false);
    let theirs = git_output(&packages, &["rev-parse", "origin/main"]);
    (temp_dir, theirs)
}

// The pull takes those commits in, so the push that creates the branch again
// sends them.
#[test]
fn a_pull_brings_in_the_fetched_commits_of_a_branch_that_is_gone() {
    let (temp_dir, theirs) = repo_with_a_fetched_commit_of_a_deleted_branch();
    let packages = temp_dir.path().join("packages");

    let pull = run_sandboxed(&temp_dir, &["sync", "pull"]);

    assert_says(&pull, CLEAN, GONE_WITH_REF, "pull");
    let shown = common::shown(&pull);
    assert!(shown.contains("Pulled 1 commit"), "{shown}");
    assert_eq!(git_output(&packages, &["rev-parse", "origin/main"]), theirs);

    edit_bat(&temp_dir);
    let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
    assert_says(&push, CLEAN, "Pushed 1 commit", "push");
    let remote = temp_dir.path().join("remote.git");
    let containing = ["branch", "--contains", &theirs, "--format=%(refname)"];
    assert_eq!(git_output(&remote, &containing), "refs/heads/main");
}

// Commits on both sides cannot be fast-forwarded, so the pull is refused as for
// any diverged branch, and the ref that holds the other side is kept.
#[test]
fn a_pull_of_a_diverged_branch_that_is_gone_says_so_and_keeps_its_ref() {
    let (temp_dir, theirs) = repo_with_a_fetched_commit_of_a_deleted_branch();
    let packages = temp_dir.path().join("packages");
    git(&packages, &["commit", "-q", "--allow-empty", "-m", "mine"]);

    let pull = run_sandboxed(&temp_dir, &["sync", "pull"]);

    assert_says(&pull, FAILED, GONE_WITH_REF, "pull");
    assert_says(&pull, FAILED, "Remote has diverged", "pull");
    assert_eq!(git_output(&packages, &["rev-parse", "origin/main"]), theirs);
}

// Settings that let a push go out from a branch with no upstream.
const AUTO: &[&str] = &["config", "push.autoSetupRemote", "true"];
const CURRENT: &[&str] = &["config", "push.default", "current"];

// git decides whether the push sets an upstream: only `push.autoSetupRemote`
// does. A clean tree is pushed too, since nothing here says what the remote has.
#[test]
fn a_push_without_an_upstream_goes_where_gits_settings_send_it() {
    for (setting, upstream) in [(AUTO, "refs/heads/main"), (CURRENT, "")] {
        let temp_dir = repo_in(&NEVER_PUSHED);
        let packages = temp_dir.path().join("packages");
        let remote = temp_dir.path().join("remote.git");
        git(&packages, setting);
        git(&packages, &["commit", "-q", "--allow-empty", "-m", "mine"]);

        for run in ["committed", "edited"] {
            if run == "edited" {
                edit_bat(&temp_dir);
            }
            let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

            let case = format!("{setting:?}, {run}");
            assert_says(&push, CLEAN, "Pushed ", &case);
            assert_eq!(
                git_output(&remote, &["rev-parse", "main"]),
                git_output(&packages, &["rev-parse", "HEAD"]),
                "{case}"
            );
            let set = ["config", "--default", "", "branch.main.merge"];
            assert_eq!(git_output(&packages, &set), upstream, "{case}");
        }
    }
}

// `git pull` has no upstream to pull from under either setting.
#[test]
fn a_pull_without_an_upstream_is_refused_under_gits_push_settings() {
    let says = NEVER_PUSHED.says;
    for setting in [AUTO, CURRENT] {
        let temp_dir = repo_in(&NEVER_PUSHED);
        git(&temp_dir.path().join("packages"), setting);

        let status = run_sandboxed(&temp_dir, &["sync", "status"]);
        assert_says(&status, CLEAN, says, "status");
        let pull = run_sandboxed(&temp_dir, &["sync", "pull"]);
        assert_says(&pull, FAILED, says, "pull");
        assert!(!common::shown(&pull).contains("Fetching"));
    }
}

// git's own order: the branch's push remote, then `remote.pushDefault`.
#[test]
fn a_push_without_an_upstream_names_the_remote_git_picks() {
    for key in ["remote.pushDefault", "branch.main.pushRemote"] {
        let temp_dir = repo_in(&NEVER_PUSHED);
        let packages = temp_dir.path().join("packages");
        let backup = temp_dir.path().join("backup.git");
        let url = backup.to_str().unwrap();
        git(&packages, &["init", "-q", "--bare", url]);
        git(&packages, &["remote", "add", "backup", url]);
        git(&packages, &["config", key, "backup"]);
        git(&packages, AUTO);

        let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

        assert_says(&push, CLEAN, "Pushing to remote 'backup'", key);
        assert_eq!(
            git_output(&backup, &["rev-parse", "main"]),
            git_output(&packages, &["rev-parse", "HEAD"])
        );
    }
}

// A branch can be pushed to another remote than the one its upstream is on, and
// each command names the one it talks to.
#[test]
fn push_and_pull_each_name_the_remote_they_use() {
    for key in ["remote.pushDefault", "branch.main.pushRemote"] {
        for gone in [false, true] {
            let case = format!("{key}, upstream gone: {gone}");
            let temp_dir = pushed_repo();
            let packages = temp_dir.path().join("packages");
            let backup = temp_dir.path().join("backup.git");
            let url = backup.to_str().unwrap();
            git(&packages, &["init", "-q", "--bare", url]);
            git(&packages, &["remote", "add", "backup", url]);
            git(&packages, &["config", key, "backup"]);
            if gone {
                git(&packages, CURRENT);
                delete_remote_branch(&temp_dir, true);
            }
            edit_bat(&temp_dir);

            let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

            assert_says(&push, CLEAN, "Pushing to remote 'backup'", &case);
            assert_eq!(
                git_output(&backup, &["rev-parse", "main"]),
                git_output(&packages, &["rev-parse", "HEAD"]),
                "{case}"
            );
            // The upstream is on the other remote, so this push creates nothing there.
            let shown = common::shown(&push);
            assert!(!shown.contains("on remote 'origin'"), "{case}: {shown}");
            let pull = common::shown(&run_sandboxed(&temp_dir, &["sync", "pull"]));
            assert!(
                pull.contains("Fetching from remote 'origin'"),
                "{case}: {pull}"
            );
        }
    }
}

// The settings that send a push to `backup`, with the upstream on `origin`.
const TO_BACKUP: [&str; 2] = ["branch.main.pushRemote", "remote.pushDefault"];

// A repository level with its upstream whose pushes go to an empty `backup.git`.
fn repo_pushed_to_backup(key: &str) -> TempDir {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    let backup = temp_dir.path().join("backup.git");
    let url = backup.to_str().unwrap();
    git(&packages, &["init", "-q", "--bare", url]);
    git(&packages, &["remote", "add", "backup", url]);
    git(&packages, &["config", key, "backup"]);
    temp_dir
}

// The branches of the bare repository `name`, by name and commit.
fn branches_of(temp_dir: &TempDir, name: &str) -> String {
    let format = "--format=%(refname:short) %(objectname)";
    git_output(&temp_dir.path().join(name), &["for-each-ref", format])
}

fn main_at_head(temp_dir: &TempDir) -> String {
    let packages = temp_dir.path().join("packages");
    format!("main {}", git_output(&packages, &["rev-parse", "HEAD"]))
}

// The upstream has every commit and the push remote has none, so there is
// something to push. Once it is there, there is not.
#[test]
fn a_clean_branch_its_push_remote_lacks_is_sent_there() {
    for key in TO_BACKUP {
        let temp_dir = repo_pushed_to_backup(key);
        let origin = branches_of(&temp_dir, "remote.git");

        let push = run_sandboxed(&temp_dir, &["sync", "push"]);

        assert_says(&push, CLEAN, "Pushing to remote 'backup'", key);
        let creates = "A push of branch 'main' goes to 'main' on remote 'backup', which has no \
                       copy here, so this push creates it unless the remote already has it";
        assert!(push.stderr.contains(creates), "{key}: {}", push.stderr);
        assert_eq!(
            branches_of(&temp_dir, "backup.git"),
            main_at_head(&temp_dir)
        );
        assert_eq!(branches_of(&temp_dir, "remote.git"), origin, "{key}");

        let again = run_sandboxed(&temp_dir, &["sync", "push"]);
        let shown = common::shown(&again);
        assert_eq!(again.code, Some(CLEAN), "{key}: {shown}");
        assert!(shown.contains("Nothing to push"), "{key}: {shown}");
        assert!(!shown.contains("creates it"), "{key}: {shown}");
    }
}

// A commit counts as waiting until the push remote has it, whatever the upstream
// has.
#[test]
fn commits_wait_for_the_push_remote_and_not_for_the_upstream() {
    let nightly = ["sync", "push", "--batch", "--yes", "--message", "nightly"];
    for key in TO_BACKUP {
        let temp_dir = repo_pushed_to_backup(key);
        let packages = temp_dir.path().join("packages");
        git(&packages, &["commit", "-q", "--allow-empty", "-m", "mine"]);
        git(&packages, &["push", "-q", "backup", "main"]);

        // `backup` has the commit and `origin` lacks it.
        for args in [&["sync", "push"][..], &nightly] {
            let push = run_sandboxed(&temp_dir, args);
            let shown = common::shown(&push);
            assert_eq!(push.code, Some(CLEAN), "{key}: {shown}");
            assert!(shown.contains("Nothing to push"), "{key}: {shown}");
        }

        // `origin` has the next commit and `backup` lacks it.
        git(&packages, &["commit", "-q", "--allow-empty", "-m", "next"]);
        git(&packages, &["push", "-q", "origin", "main"]);
        let refused = run_sandboxed(&temp_dir, &nightly);
        assert_says(
            &refused,
            FAILED,
            "1 commit is already made and waiting",
            key,
        );
        let push = run_sandboxed(&temp_dir, &[&nightly[..], &["--push-waiting"]].concat());
        assert_says(&push, CLEAN, "1 existing commit not yet pushed", key);
        assert!(push.stdout.contains("Pushed 1 commit to remote"), "{key}");
        assert_eq!(
            branches_of(&temp_dir, "backup.git"),
            main_at_head(&temp_dir)
        );
    }
}

// With no copy of the push remote's branch here, git is asked before anything is
// committed, as it is for a branch with no upstream.
#[test]
fn a_push_to_a_remote_without_the_branch_asks_before_it_commits() {
    for key in TO_BACKUP {
        let temp_dir = repo_pushed_to_backup(key);
        let packages = temp_dir.path().join("packages");
        edit_bat(&temp_dir);
        let head = git_output(&packages, &["rev-parse", "HEAD"]);

        // git sends nothing the remote lacks under `matching`.
        git(&packages, &["config", "push.default", "matching"]);
        let refused = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
        assert_eq!(refused.code, Some(FAILED), "{}", common::shown(&refused));
        assert!(refused.stderr.contains("Nothing was committed"), "{key}");
        assert_eq!(git_output(&packages, &["rev-parse", "HEAD"]), head, "{key}");

        git(&packages, &["config", "--unset", "push.default"]);
        let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
        assert_says(&push, CLEAN, "Asking the remote whether", key);
        assert!(push.stderr.contains("on remote 'backup'"), "{key}");
        assert_eq!(
            branches_of(&temp_dir, "backup.git"),
            main_at_head(&temp_dir)
        );

        // The branch is there now, so git is not asked and nothing is created.
        git(&packages, &["rm", "-q", "bat.yml"]);
        let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
        assert_says(&push, CLEAN, "Pushed 1 commit to remote", key);
        for claim in ["Asking", "creates it"] {
            assert!(!push.stderr.contains(claim), "{key}: {}", push.stderr);
        }
    }
}

// A repository pushed to `backup` that shares only the branch `other` with it, under
// the setting that makes git send the branches the two share and exit 0.
fn repo_backup_shares_another_branch_with() -> TempDir {
    let temp_dir = repo_pushed_to_backup("remote.pushDefault");
    let packages = temp_dir.path().join("packages");
    git(&packages, &["config", "push.default", "matching"]);
    git(&packages, &["branch", "other"]);
    git(&packages, &["push", "-q", "backup", "other"]);
    temp_dir
}

// Nothing here says what `backup` has of the branch, whether it was never fetched or
// its fetch settings leave the branch out, and whether or not there is an upstream.
#[test]
fn a_push_remote_with_no_copy_of_the_branch_here_is_asked_before_a_commit() {
    let left_out = "+refs/heads/x:refs/remotes/backup/x";
    for upstream in [true, false] {
        for fetched in [true, false] {
            let case = format!("upstream: {upstream}, fetched: {fetched}");
            let temp_dir = repo_backup_shares_another_branch_with();
            let packages = temp_dir.path().join("packages");
            if !fetched {
                git(&packages, &["config", "remote.backup.fetch", left_out]);
            }
            if !upstream {
                git(&packages, &["branch", "-q", "--unset-upstream"]);
            }
            edit_bat(&temp_dir);
            let head = git_output(&packages, &["rev-parse", "HEAD"]);

            let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

            let says = "Nothing was committed, because 'git push' would not send branch 'main'";
            assert_git_refused(&push, says, &case);
            let after = git_output(&packages, &["rev-parse", "HEAD"]);
            assert_eq!(after, head, "{case}");
        }
    }
}

// The copy is from an earlier push, so git is not asked, as for an upstream.
#[test]
fn a_commit_git_leaves_out_because_the_push_remote_lost_the_branch_is_reported_each_time() {
    let temp_dir = repo_backup_shares_another_branch_with();
    let packages = temp_dir.path().join("packages");
    git(
        &packages,
        &["update-ref", "refs/remotes/backup/main", "HEAD"],
    );
    edit_bat(&temp_dir);

    for run in ["first", "second"] {
        let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

        let says = "'git push' succeeded and did not send branch 'main', so its commits are on \
                    this machine alone.";
        assert_git_refused(&push, says, run);
        assert_eq!(
            git_output(
                &packages,
                &["rev-list", "--count", "refs/remotes/backup/main..HEAD"]
            ),
            "1",
            "{run}"
        );
    }
}

#[test]
fn a_push_remote_that_lost_the_branch_gets_it_back_with_the_next_commit() {
    let temp_dir = repo_pushed_to_backup("remote.pushDefault");
    let packages = temp_dir.path().join("packages");
    git(&packages, &["push", "-q", "backup", "main"]);
    let backup = temp_dir.path().join("backup.git");
    git(&backup, &["update-ref", "-d", "refs/heads/main"]);

    let clean = run_sandboxed(&temp_dir, &["sync", "push"]);
    assert_nothing_to_push(&clean, "clean");

    edit_bat(&temp_dir);
    let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
    assert_says(&push, CLEAN, "Pushed 1 commit to remote", "edited");
    assert_eq!(
        branches_of(&temp_dir, "backup.git"),
        main_at_head(&temp_dir)
    );
}

// Commits `backup` has from another machine, and one that cannot be reached, make no
// difference to a push with nothing to send.
#[test]
fn a_clean_push_level_with_its_push_remote_does_not_contact_it() {
    for reachable in [true, false] {
        let case = format!("reachable: {reachable}");
        let temp_dir = repo_pushed_to_backup("remote.pushDefault");
        let packages = temp_dir.path().join("packages");
        git(&packages, &["push", "-q", "backup", "main"]);
        if reachable {
            git(
                &packages,
                &["commit", "-q", "--allow-empty", "-m", "theirs"],
            );
            git(&packages, &["push", "-q", "../backup.git", "main"]);
            git(&packages, &["reset", "-q", "--hard", "HEAD~1"]);
        } else {
            git(&packages, &["remote", "set-url", "backup", "/nonexistent"]);
        }

        let push = run_sandboxed(&temp_dir, &["sync", "push"]);

        assert_nothing_to_push(&push, &case);
    }
}

// The message of a scheduled push is refused only when a commit waits.
#[test]
fn a_scheduled_push_with_nothing_waiting_for_its_push_remote_succeeds() {
    let nightly = ["sync", "push", "--batch", "--yes", "--message", "nightly"];
    let temp_dir = repo_pushed_to_backup("remote.pushDefault");
    git(
        &temp_dir.path().join("packages"),
        &["push", "-q", "backup", "main"],
    );

    let push = run_sandboxed(&temp_dir, &nightly);

    assert_nothing_to_push(&push, "nightly");
}

#[test]
fn a_commit_for_an_unreachable_push_remote_is_made_and_sent_later() {
    let temp_dir = repo_pushed_to_backup("remote.pushDefault");
    let packages = temp_dir.path().join("packages");
    git(&packages, &["push", "-q", "backup", "main"]);
    git(&packages, &["remote", "set-url", "backup", "/nonexistent"]);
    edit_bat(&temp_dir);

    let offline = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
    assert_eq!(offline.code, Some(FAILED), "{}", common::shown(&offline));
    assert_eq!(
        git_output(&packages, &["rev-list", "--count", "backup/main..HEAD"]),
        "1"
    );

    git(&packages, &["remote", "set-url", "backup", "../backup.git"]);
    let online = run_sandboxed(&temp_dir, &["sync", "push"]);
    assert_says(&online, CLEAN, "Pushed 1 commit to remote", "online");
    assert_eq!(
        branches_of(&temp_dir, "backup.git"),
        main_at_head(&temp_dir)
    );
}

#[test]
fn status_says_which_remote_each_count_is_about() {
    for key in TO_BACKUP {
        let temp_dir = repo_pushed_to_backup(key);
        let packages = temp_dir.path().join("packages");
        let status = |code_says: [&str; 2], success: bool| {
            let out = run_sandboxed(&temp_dir, &["sync", "status"]);
            let shown = common::shown(&out);
            assert_eq!(out.code, Some(CLEAN), "{key}: {shown}");
            for says in code_says {
                assert!(out.stdout.contains(says), "{key}: {says:?}: {shown}");
            }
            assert_eq!(
                out.stdout.contains("✓ Repository"),
                success,
                "{key}: {shown}"
            );
            assert!(!shown.contains("Up to date with"), "{key}: {shown}");
        };
        let level = "  Pull from 'main' on remote 'origin': up to date\n";

        let absent = "⚠ A push of branch 'main' goes to 'main' on remote 'backup', which has no \
                      copy here. Pushing a commit creates it unless the remote already has it.";
        status([absent, level], false);

        git(&packages, &["push", "-q", "backup", "main"]);
        status(
            [
                "  Push to 'main' on remote 'backup': up to date as of the last fetch from 'backup'\n",
                level,
            ],
            true,
        );

        git(&packages, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git(&packages, &["commit", "-q", "--allow-empty", "-m", "two"]);
        git(&packages, &["push", "-q", "origin", "main"]);
        status(
            [
                "  Push to 'main' on remote 'backup': 2 commits ahead as of the last fetch from 'backup'\n",
                level,
            ],
            true,
        );

        git(&packages, &["push", "-q", "backup", "main"]);
        git(&packages, &["reset", "-q", "--hard", "HEAD~1"]);
        status(
            [
                "  Push to 'main' on remote 'backup': up to date as of the last fetch from 'backup'\n",
                "  Pull from 'main' on remote 'origin': 1 commit behind\n",
            ],
            true,
        );
    }
}

// The count is of the upstream or of the push remote's branch, whatever the refspecs
// send, and the status says that they are left out of it.
#[test]
fn a_push_refspec_is_left_out_of_the_count_and_status_says_so() {
    let says = |remote: &str| {
        format!(
            "⚠ Remote '{remote}' has a push setting (remote.<name>.push), which is not counted \
             here, so 'git push' can send something else. To see what, run 'git push --dry-run'."
        )
    };
    for remote in ["origin", "backup"] {
        let temp_dir = if remote == "backup" {
            repo_pushed_to_backup("remote.pushDefault")
        } else {
            pushed_repo()
        };
        let packages = temp_dir.path().join("packages");
        git(&packages, &["push", "-q", remote, "main"]);
        let key = format!("remote.{remote}.push");
        git(&packages, &["config", &key, "HEAD:refs/heads/trunk"]);

        let status = run_sandboxed(&temp_dir, &["sync", "status"]);
        let clean = run_sandboxed(&temp_dir, &["sync", "push"]);

        let shown = common::shown(&status);
        assert_eq!(status.code, Some(CLEAN), "{shown}");
        assert!(status.stdout.contains("up to date"), "{shown}");
        assert_eq!(status.stdout.matches(&says(remote)).count(), 1, "{shown}");
        assert_nothing_to_push(&clean, remote);

        // git is given the push, so what it sends is what the refspec says.
        git(&packages, &["commit", "-q", "--allow-empty", "-m", "mine"]);
        let push = run_sandboxed(&temp_dir, &["sync", "push"]);
        assert_says(&push, CLEAN, "Pushed ", remote);
        let bare = if remote == "backup" {
            "backup.git"
        } else {
            "remote.git"
        };
        let sent = git_output(&temp_dir.path().join(bare), &["rev-parse", "trunk"]);
        assert_eq!(sent, git_output(&packages, &["rev-parse", "HEAD"]));
    }

    let plain = pushed_repo();
    let status = run_sandboxed(&plain, &["sync", "status"]);
    assert!(!status.stdout.contains("push setting"), "{}", status.stdout);
}

// The push goes elsewhere, so it does not bring back the upstream that is gone.
#[test]
fn an_upstream_that_is_gone_is_not_said_to_be_created_by_a_push_elsewhere() {
    for pruned in [true, false] {
        let temp_dir = repo_pushed_to_backup("remote.pushDefault");
        let packages = temp_dir.path().join("packages");
        git(&packages, &["push", "-q", "backup", "main"]);
        delete_remote_branch(&temp_dir, pruned);

        let pull = run_sandboxed(&temp_dir, &["sync", "pull"]);

        let says = if pruned {
            "A push does not create it, because git's settings send the branch elsewhere"
        } else {
            "'origin/main' here is left from an earlier fetch, and 'sync status' compares with it."
        };
        assert_says(&pull, FAILED, says, "pull");
        if pruned {
            let status = run_sandboxed(&temp_dir, &["sync", "status"]);
            assert!(status.stdout.contains(says), "{}", status.stdout);
            let counted = "Push to 'main' on remote 'backup': up to date";
            assert!(status.stdout.contains(counted), "{}", status.stdout);
        }
    }
}

// git refuses to push under each of these settings, so a clean tree is not
// nothing to push, and the reason given is git's.
#[test]
fn a_push_git_has_no_destination_for_gives_gits_reason() {
    const NOTHING: &[&str] = &["config", "push.default", "nothing"];
    const UPSTREAM: &[&str] = &["config", "push.default", "upstream"];
    const RENAMED: &[&str] = &["branch", "-q", "-u", "origin/trunk"];
    for (key, setting, reason) in [
        (None, NOTHING, "push.default is \"nothing\""),
        (
            None,
            RENAMED,
            "does not match the name of your current branch",
        ),
        (
            Some("remote.pushDefault"),
            NOTHING,
            "push.default is \"nothing\"",
        ),
        (
            Some("remote.pushDefault"),
            UPSTREAM,
            "You are pushing to remote 'backup'",
        ),
        (
            Some("branch.main.pushRemote"),
            UPSTREAM,
            "You are pushing to remote 'backup'",
        ),
    ] {
        let temp_dir = key.map_or_else(pushed_repo, repo_pushed_to_backup);
        let packages = temp_dir.path().join("packages");
        git(&packages, &["push", "-q", "origin", "main:trunk"]);
        git(&packages, setting);
        let head = git_output(&packages, &["rev-parse", "HEAD"]);
        let case = format!("{key:?}, {setting:?}");
        let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");

        let clean = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
        assert_git_refused(&clean, reason, &case);
        let status = run_sandboxed(&temp_dir, &["sync", "status"]);
        assert_eq!(
            status.code,
            Some(CLEAN),
            "{case}: {}",
            common::shown(&status)
        );
        let stdout = words(&status.stdout);
        assert!(
            stdout.contains("git would not push branch 'main':"),
            "{case}: {stdout}"
        );
        assert!(stdout.contains(reason), "{case}: {stdout}");
        assert!(
            stdout.contains("on remote 'origin': up to date"),
            "{case}: {stdout}"
        );

        edit_bat(&temp_dir);
        let edited = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
        assert_git_refused(&edited, reason, &case);
        assert!(
            words(&edited.stderr).contains("Nothing was committed"),
            "{case}"
        );
        assert_eq!(
            git_output(&packages, &["rev-parse", "HEAD"]),
            head,
            "{case}"
        );
    }
}

// Under `push.default=current` a push goes to the branch's own name, so an
// upstream of another name says nothing of what waits.
#[test]
fn a_push_to_another_branch_of_the_same_remote_is_counted_there() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    git(&packages, &["push", "-q", "origin", "main:trunk"]);
    git(&packages, &["branch", "-q", "-u", "origin/trunk"]);
    git(&packages, CURRENT);
    git(&packages, &["commit", "-q", "--allow-empty", "-m", "mine"]);
    git(&packages, &["push", "-q", "origin", "main:trunk"]);

    let status = run_sandboxed(&temp_dir, &["sync", "status"]);
    for says in [
        "Push to 'main' on remote 'origin': 1 commit ahead",
        "Pull from 'trunk' on remote 'origin': up to date",
    ] {
        assert!(status.stdout.contains(says), "{says:?}: {}", status.stdout);
    }
    let push = run_sandboxed(&temp_dir, &["sync", "push"]);
    assert_says(&push, CLEAN, "Pushed 1 commit to remote", "push");
}

// The remotes and settings of a push from a branch with no upstream, and what the
// refusal says. git is asked before anything is committed, so each run leaves the
// edit as it was.
#[test]
fn a_push_git_would_not_make_commits_nothing() {
    const NO_UPSTREAM: &str = "git would not push branch 'main': fatal: The current branch main \
                               has no upstream branch.";
    const NOT_SENT: &str = "Nothing was committed, because 'git push' would not send branch \
                            'main'.";
    const REFUSED: &str = "Nothing was committed, because git would not push branch 'main': ";
    const UNREACHABLE: &str = "Could not ask the remote whether git would push branch 'main', so \
                               nothing was committed: ";
    const OTHER: &[&str] = &["push", "-q", "origin", "main:other"];
    const DROP_MAIN: &[&str] = &["-C", "../remote.git", "update-ref", "-d", "refs/heads/main"];
    const MATCHING: &[&str] = &["config", "push.default", "matching"];
    let cases: [(&[&[&str]], &str); 9] = [
        (&[], NO_UPSTREAM),
        (&[&["config", "push.default", "upstream"]], NO_UPSTREAM),
        (&[AUTO, &["config", "push.default", "nothing"]], REFUSED),
        (&[OTHER, DROP_MAIN, MATCHING], NOT_SENT),
        (&[DROP_MAIN, MATCHING], REFUSED),
        (
            &[OTHER, &["config", "remote.origin.push", "refs/tags/*"]],
            NOT_SENT,
        ),
        (
            &[
                AUTO,
                &["remote", "rename", "origin", "a"],
                &["remote", "add", "b", "/dev/null"],
            ],
            "No configured push destination",
        ),
        (
            &[CURRENT, &["remote", "set-url", "origin", "/nonexistent"]],
            UNREACHABLE,
        ),
        (
            &[&["remote", "set-url", "origin", "/nonexistent"]],
            NO_UPSTREAM,
        ),
    ];
    for (setup, says) in cases {
        let temp_dir = repo_in(&NEVER_PUSHED);
        let packages = temp_dir.path().join("packages");
        for args in setup {
            git(&packages, args);
        }
        edit_bat(&temp_dir);
        let head = git_output(&packages, &["rev-parse", "HEAD"]);

        for run in ["first", "second"] {
            let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

            let case = format!("{setup:?}, {run} run");
            assert_git_refused(&push, says, &case);
            assert_eq!(
                git_output(&packages, &["rev-parse", "HEAD"]),
                head,
                "{case}"
            );
            assert_eq!(
                git_output(&packages, &["status", "--porcelain"]),
                "M bat.yml",
                "{case}"
            );
        }
    }
}

// The remote's branch has commits of its own, which only the remote can say.
#[test]
fn a_push_the_remote_would_reject_commits_nothing() {
    let temp_dir = repo_in(&NOT_TRACKED);
    let packages = temp_dir.path().join("packages");
    git(&packages, CURRENT);
    push_from_another_machine(&temp_dir, "fd.yml", "# theirs\n");
    edit_bat(&temp_dir);
    let head = git_output(&packages, &["rev-parse", "HEAD"]);

    let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    let says = "the remote has commits this machine lacks";
    assert_says(&push, FAILED, says, "push");
    assert_eq!(git_output(&packages, &["rev-parse", "HEAD"]), head);
}

// Asking contacts the remote, so a line on stderr comes before it, and nothing
// claims it when git is not asked.
#[test]
fn a_push_says_so_before_it_asks_the_remote() {
    const ASKING: &str = "Asking the remote whether it will accept branch 'main'...";
    let asked = |temp_dir: &TempDir, args: &[&str]| {
        let args = [&["sync", "push", "--yes"], args].concat();
        let out = run_sandboxed(temp_dir, &args);
        assert_eq!(out.code, Some(CLEAN), "{}", common::shown(&out));
        assert!(!out.stdout.contains("Asking"), "{}", out.stdout);
        out.stderr.matches(ASKING).count()
    };
    for args in [&[][..], &["--batch"]] {
        let temp_dir = repo_in(&NEVER_PUSHED);
        git(&temp_dir.path().join("packages"), CURRENT);
        edit_bat(&temp_dir);
        assert_eq!(asked(&temp_dir, args), 1, "no upstream, {args:?}");
        assert_eq!(asked(&temp_dir, args), 0, "nothing to commit, {args:?}");

        let temp_dir = pushed_repo();
        edit_bat(&temp_dir);
        assert_eq!(asked(&temp_dir, args), 0, "an upstream, {args:?}");
    }

    // The line is there to explain a wait, so a remote that fails has it too.
    let temp_dir = repo_in(&NEVER_PUSHED);
    let packages = temp_dir.path().join("packages");
    git(&packages, CURRENT);
    git(&packages, &["remote", "set-url", "origin", "/nonexistent"]);
    edit_bat(&temp_dir);
    let out = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
    let (line, refusal) = (
        out.stderr.find(ASKING),
        out.stderr.find("Could not ask the remote"),
    );
    assert!(line.is_some() && line < refusal, "{}", out.stderr);
}

// The commit is on this machine alone, and each run says the push failed.
#[test]
fn a_waiting_commit_git_refuses_to_push_is_never_passed_over() {
    let temp_dir = repo_in(&NEVER_PUSHED);
    let packages = temp_dir.path().join("packages");
    git(&packages, &["commit", "-q", "--allow-empty", "-m", "mine"]);

    for run in ["first", "second"] {
        let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
        assert_git_refused(&push, "has no upstream branch", run);
    }
    git(&packages, AUTO);

    let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_says(&push, CLEAN, "Pushed ", "allowed");
    assert_eq!(
        git_output(&temp_dir.path().join("remote.git"), &["rev-parse", "main"]),
        git_output(&packages, &["rev-parse", "HEAD"])
    );
}

// git exits 0 here and prints nothing about the branch.
#[test]
fn a_push_that_leaves_the_branch_out_fails_though_git_succeeds() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    let remote = temp_dir.path().join("remote.git");
    git(&packages, &["branch", "other"]);
    let other = "refs/heads/other";
    git(&packages, &["config", "remote.origin.push", other]);
    let pushed = git_output(&remote, &["rev-parse", "main"]);
    edit_bat(&temp_dir);

    for run in ["first", "second"] {
        let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

        let says = "'git push' succeeded and did not send branch 'main', so its commits are on \
                    this machine alone.";
        assert_git_refused(&push, says, run);
        assert_eq!(git_output(&remote, &["rev-parse", "main"]), pushed, "{run}");
        assert_eq!(
            git_output(&packages, &["rev-list", "--count", "origin/main..HEAD"]),
            "1",
            "{run}"
        );
    }
}

// Every way git has of sending a branch that has no upstream. Only the edit has
// git asked first, so only then is the remote contacted twice, and the pre-push
// hook runs for the push alone.
#[test]
fn a_push_git_makes_without_an_upstream_is_asked_about_once() {
    let cases: [(&str, &[&[&str]], &str); 6] = [
        ("autoSetupRemote", &[AUTO], "remote.git"),
        ("current", &[CURRENT], "remote.git"),
        (
            "a push remote that is not the fetch remote",
            &[
                &["config", "branch.main.remote", "origin"],
                &["config", "remote.pushDefault", "backup"],
            ],
            "backup.git",
        ),
        (
            "a push refspec",
            &[&["config", "remote.origin.push", "HEAD:refs/heads/main"]],
            "remote.git",
        ),
        (
            "matching",
            &[&["config", "push.default", "matching"]],
            "remote.git",
        ),
        (
            "a push refspec that renames",
            &[&["config", "remote.origin.push", "refs/heads/*:refs/heads/*"]],
            "remote.git",
        ),
    ];
    for (case, setup, to) in cases {
        let temp_dir = repo_in(&NEVER_PUSHED);
        let packages = temp_dir.path().join("packages");
        let backup = temp_dir.path().join("backup.git");
        let url = backup.to_str().unwrap();
        git(&packages, &["init", "-q", "--bare", "-b", "main", url]);
        git(&packages, &["remote", "add", "backup", url]);
        for args in setup {
            git(&packages, args);
        }
        let log = temp_dir.path().join("contacts");
        let receive = format!("echo contact >> '{}'; git-receive-pack", log.display());
        for remote in ["origin", "backup"] {
            let key = format!("remote.{remote}.receivepack");
            git(&packages, &["config", &key, &receive]);
        }
        let hooked = temp_dir.path().join("hooked");
        write_pre_push_hook(&packages, &hooked);
        edit_bat(&temp_dir);

        let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

        assert_says(&push, CLEAN, "Pushed ", case);
        assert_eq!(
            git_output(&temp_dir.path().join(to), &["rev-parse", "main"]),
            git_output(&packages, &["rev-parse", "HEAD"]),
            "{case}"
        );
        assert_eq!(git_output(&packages, &["status", "--porcelain"]), "");
        let lines = |file| fs::read_to_string(file).unwrap().lines().count();
        assert_eq!(lines(&log), 2, "{case}");
        assert_eq!(lines(&hooked), 1, "{case}");
    }
}

fn write_pre_push_hook(repo: &std::path::Path, log: &std::path::Path) {
    let hooks = repo.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("pre-push");
    fs::write(
        &hook,
        format!("#!/bin/sh\necho ran >> '{}'\n", log.display()),
    )
    .unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(&hook, mode).unwrap();
}

// The remote was made again, empty. A tracking ref of another branch it had
// still names every commit here, which says nothing about the remote now.
#[test]
fn a_push_to_a_remote_made_again_ignores_stale_tracking_refs() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    let remote = temp_dir.path().join("remote.git");
    git(&packages, &["push", "-q", "origin", "main:dev"]);
    delete_remote_branch(&temp_dir, false);
    git(&remote, &["update-ref", "-d", "refs/heads/dev"]);
    let pull = run_sandboxed(&temp_dir, &["sync", "pull"]);
    assert_says(&pull, FAILED, GONE_WITH_REF, "pull");
    remove_the_stale_ref(&temp_dir);

    let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    assert_says(&push, CLEAN, "so this push creates it", "push");
    assert_eq!(
        git_output(&remote, &["rev-parse", "main"]),
        git_output(&packages, &["rev-parse", "HEAD"])
    );
}

// The control: a branch with no commit gives git nothing to push.
#[test]
fn a_clean_push_from_a_clone_of_an_empty_remote_has_nothing_to_push() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    delete_remote_branch(&temp_dir, false);
    fs::remove_dir_all(&packages).unwrap();
    git(temp_dir.path(), &["clone", "-q", "remote.git", "packages"]);

    let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);

    let shown = common::shown(&push);
    assert_eq!(push.code, Some(CLEAN), "{shown}");
    assert!(shown.contains("Nothing to push"), "{shown}");
}

#[test]
fn status_reports_an_upstream_that_is_gone() {
    let temp_dir = pushed_repo();
    delete_remote_branch(&temp_dir, true);

    let out = run_sandboxed(&temp_dir, &["sync", "status"]);

    assert_says(&out, CLEAN, GONE, "status");
}

// A clone of one branch keeps no copy of a second branch pushed from it. The
// upstream is set, so push and pull work, and no command claims a count.
#[test]
fn a_branch_a_single_branch_clone_does_not_fetch_still_syncs() {
    let temp_dir = pushed_repo();
    let packages = temp_dir.path().join("packages");
    let remote = temp_dir.path().join("remote.git");
    let url = format!("file://{}", remote.display());
    let clone = ["clone", "-q", "--depth", "1", &url, "packages"];
    fs::remove_dir_all(&packages).unwrap();
    git(temp_dir.path(), &clone);
    for args in [
        &["config", "user.email", "t@t.example"][..],
        &["config", "user.name", "t"],
        &["config", "commit.gpgsign", "false"],
        &["checkout", "-q", "-b", "feature"],
        &["push", "-q", "-u", "origin", "feature"],
    ] {
        git(&packages, args);
    }
    let says = "Branch 'feature' tracks 'feature' on remote 'origin', and 'git fetch' keeps no \
                copy of that here, so the commits to push or pull cannot be counted. To keep \
                one, run 'git fetch' after: git remote set-branches --add origin feature";

    let status = run_sandboxed(&temp_dir, &["sync", "status"]);
    assert_says(&status, CLEAN, says, "status");

    // An edit, a commit already made, and nothing at all.
    edit_bat(&temp_dir);
    for case in ["edited", "committed", "in step"] {
        if case == "committed" {
            git(&packages, &["commit", "-q", "--allow-empty", "-m", "mine"]);
        }
        let push = run_sandboxed(&temp_dir, &["sync", "push", "--yes"]);
        let pushed = "Pushed to remote; the commits it lacked could not be counted";
        assert_says(&push, CLEAN, pushed, case);
        assert_eq!(
            git_output(&remote, &["rev-parse", "feature"]),
            git_output(&packages, &["rev-parse", "HEAD"]),
            "{case}"
        );
    }

    let pull = run_sandboxed(&temp_dir, &["sync", "pull"]);
    assert_eq!(pull.code, Some(CLEAN), "{}", common::shown(&pull));
    assert!(common::shown(&pull).contains("Already up to date"));
}

// The control: with an upstream in place, each command works.
#[test]
fn an_ordinary_repository_syncs() {
    let temp_dir = pushed_repo();
    let run = |args: &[&str]| {
        let out = run_sandboxed(&temp_dir, args);
        assert_eq!(out.code, Some(CLEAN), "{}", common::shown(&out));
        common::shown(&out)
    };

    assert!(
        run(&["sync", "status"])
            .contains("   No uncommitted changes\n   Up to date with origin/main\n")
    );
    assert!(run(&["sync", "push", "--yes"]).contains("Nothing to push"));
    assert!(run(&["sync", "pull"]).contains("Already up to date"));
    edit_bat(&temp_dir);
    assert!(run(&["sync", "push", "--yes"]).contains("Pushed 1 commit"));
}
