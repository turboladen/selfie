# 0016. Sync stages with git and commits only the paths it names, natively

## Status

Accepted. Staging, the commit and its refusals, signing and the preconditions are implemented. The
deadline on shell-outs is decided here and not implemented yet.

Amended 2026-12-22: a group is staged and committed in one call, under the index's own lock, so a
commit that is refused or fails leaves the user's index as it was. Decided here and not implemented
yet.

Refined by [0017](0017-a-changed-paths-kind-is-decided-once-from-head-and-the-disk.md), which
decides what each changed path is, and that only what was checked and shown is committed.

## Context

`selfie sync push` stages the files it groups by package and commits each group. Its commit was
built from the whole index: it upserted every index entry into HEAD's tree, then removed every path
it found in HEAD that the index lacked. That design fails in two independent ways.

- **It commits what the user staged.** A file the user had staged for their own reasons lands in
  selfie's commit under a package's message, including a file selfie reported as ungrouped and
  excluded. An unresolved merge is flattened into a single-parent commit, and a sparse index loses
  its excluded trees.
- **It deletes whole directories.** gix's breadth-first tree traversal records directories as well
  as files. A directory such as `packages` is never an index path, so the deletion pass removes it,
  and with it every file below. In the usual nested layout, one changed dotfile produced a commit
  that deleted every tracked file, and the push sent it to the remote.

Building the commit from the whole index also skips everything `git commit` does around the object:
hooks, signing, and the refusal to make a partial commit mid-merge.

Staging was native too, and it reproduced `git add` only in part. It read through a symlink and
staged the bytes of whatever the link named, a key outside the repository included. It left the
entry's stat and the index's cached trees stale, so git reported a committed file as modified and
the user's next `git commit` reverted selfie's. And it applied none of the repository's attributes:
no clean filter, so a git-crypt repository's plaintext would be pushed and an LFS file committed
whole, no eol conversion, no `core.fileMode`, no clearing of an intent-to-add entry. Each of those
is a behavior `git add` already has.

Three ways to create the commit were considered, and two ways to stage.

- **Shell out to `git commit --only -- <paths>`.** git limits the commit to the named paths, refuses
  mid-merge, and runs hooks and signing as the user configured them. It was rejected because it
  moves the one write selfie must get right outside the library's control. Its behavior then depends
  on the git binary on `PATH`, on its version, and on whatever hooks the repository carries, all
  running inside an MCP tool call.
- **Repair the native builder, but keep the whole-index model.** Skipping directories in the
  deletion walk fixes the data loss. It leaves the user's staged work, the merge state, and signing
  as they are.
- **A native commit over named paths.** The commit starts from HEAD's tree and changes only the
  paths selfie names. Preconditions and signing are explicit steps of the commit, not side effects
  of a model that reads the whole index.

For staging, a native implementation means reimplementing `git add`: the filter pipeline, attribute
lookup, eol conversion, file modes, symlinks and the index's extensions. Every part left out is a
way to commit something other than what git would, and the clean-filter case leaks a secret. Running
`git add` for the named paths takes all of it from git, and it stays limited to those paths, so it
reintroduces none of the whole-index problems.

## Decision

**Staging runs `git add` for the named paths. The commit is native gix. Network operations shell out
to git.**

### Staging is `git add` over the named paths

Staging runs git for exactly the paths of one group, non-interactively and reading the user's git
configuration, as push and fetch do. Deleted paths are removed with
`git update-index --force-remove`, and then the others are staged with
`git --literal-pathspecs add --all`. A deleted path is removed by name because `git add` refuses one
that is below a symlink. The paths are given on stdin, since a large group's can be longer than a
command line may be. Literal pathspecs keep a file name such as `*.yml` from matching other files.
What a path's blob, mode and index entry are is git's decision, so attributes, filters and symlinks
are handled as `git add` handles them, and git maintains the index's extensions. Staging runs no
hook.

### A group is staged and committed in one call, under the index's lock

The port has one method for a group, and it works as `git commit --only` does:

1. The identity and the signing configuration are read.
2. `index.lock` is taken, and the user's index is copied into it, modification time included. From
   here, any other git command that writes the index refuses.
3. An operation in progress or a conflicted path refuses the group.
4. The group is staged into the locked copy, and each path is compared with what the push checked.
5. The commit is built, signed and written, and the branch moves.
6. The locked copy is renamed over the user's index.

So the user's index changes only after the branch has moved. After a refused or failed commit it is
byte for byte what it was, and a blob already written is left for git's own cleanup. After a commit,
the group's paths match the new HEAD, and everything else the user staged is still staged. The
working tree is never written.

Selfie removes the lock when it exits, on Ctrl+C included. A killed process leaves `index.lock`,
which git names and asks the user to remove, as after a killed `git commit`. A process killed
between steps 5 and 6 leaves the commit made and the index behind it, so `git status` shows the
commit reversed until `git reset`.

Considered: staging in one call and committing in another. The user's index can change between the
two, and a commit that fails leaves the group staged, which undoes a removal staged with
`git rm --cached`.

Considered: taking the lock only for the rename. An index changed by another git command in the
meantime would then have to be merged or overwritten.

### A commit changes only the paths it names

The tree starts from HEAD's tree, or the empty tree for a first commit. For each named path, it
records the entry in the locked copy, or removes the path when the copy has none. No other path is
read or written, so nothing is ever deleted by inference from what the index lacks. Every other
index entry stays staged and uncommitted.

A path the user staged belongs to selfie's commit only when selfie groups it into that commit. The
grouping already reads staged changes, and that does not change.

### A commit refuses rather than guesses

A group is refused, and neither the index nor the branch changes, when:

- a merge, rebase, cherry-pick, revert, bisect or `git am` is in progress;
- a named path has conflict stages in the index;
- a named path is not what it was when the push checked it, as 0017 says.

Each refusal stops the push. A package whose files match the last commit, as an edit staged and then
reverted leaves them, has no changed path under 0017, so no commit is proposed for it and it holds
back no other package.

### Signing follows the user's git configuration

When `commit.gpgSign` is set, the commit is signed with gix's signing support, configured from the
same keys git reads: `gpg.format`, that format's program (`gpg.ssh.program` for SSH), and
`user.signingKey` or `gpg.ssh.defaultKeyCommand`. The commit object is written without moving any
reference, signed, and then HEAD's branch is moved by an update that requires it to still point at
the parent the commit was built on. A signing failure therefore leaves HEAD where it was, and the
error says why.

### Hooks are not run

A native commit runs no `pre-commit`, `commit-msg` or other hook. Running them later means running
them from the library under a deadline, with their output treated as foreign text. That is follow-up
work.

### Network operations and the fast-forward shell out

`push`, `fetch` and the fast-forward in `sync pull` keep running the git CLI. That gives SSH-agent
and credential-helper integration exactly as the user's own git has it, and git's own guards when a
fast-forward would overwrite local changes in the working tree. Each shell-out runs under a
deadline, so a remote that accepts a connection and never answers cannot hang an MCP tool call. A
fetch legitimately takes longer than a package check, so the deadline is a setting of its own rather
than `command_timeout`.

### Preconditions are checked before anything is written

A push that cannot happen does not leave local commits behind as a side effect. `sync push` refuses
before staging anything when there is no remote or HEAD is detached. For any other branch with no
upstream, and for one whose push does not go to its upstream, selfie asks git whether it would be
pushed, with `git push --dry-run`, and commits nothing when git refuses or would not send the
branch. It does not work the answer out from the configuration: `push.default`,
`push.autoSetupRemote`, `remote.pushDefault` and `remote.<name>.push` all bear on it, and any
reading of them is a copy of git's rules that can be wrong. The cost is a second connection to the
remote. The choice of remote, of what is sent, and whether an upstream is set are git's. selfie does
not work against the user's git configuration unless there is a reason to.

Two pushes can still fail after a commit: one from a branch that had no commit, which git cannot be
asked about, and one that git refuses for a reason that arose since it was asked. The commit stays,
and the next push tries again, because a branch with no upstream is never counted as having nothing
to push. `git push` can also exit 0 without sending the current branch, so a push succeeds only when
git's own report lists it.

What waits to be pushed is counted against the branch `git push` updates, and what a pull would
bring against the upstream. The two differ when a push remote is set. selfie reads that destination
from git's settings, because no git command gives it: `@{push}` fails under the default
`push.default` when the push remote is not the upstream's, where `git push` succeeds, and under
`push.default=upstream` it names the upstream, where `git push` refuses. The reading decides only
what to count. A test compares it with what `git push` does under each setting, and a refusal is
always reported in git's words.

A count against a branch that is not the upstream is shown by status and never used to skip a push.
Only the upstream's remote is fetched by `sync pull`, as by `git pull`, so the copy of another one
can go on naming commits that its remote has since lost.

For the same reason, selfie itself never removes a ref, and the fetch in `sync pull` follows the
user's `fetch.prune` settings. When a fetch finds the upstream gone from the remote, it says so.
When the remote-tracking branch is still there, it names the command that removes it, and until the
user runs that, status and push compare with the ref, as git does. `sync pull` keeps its refusal
when changes are staged. `DirtyWorkingTree` and `RepoStatus::has_uncommitted_changes` are removed,
because the fast-forward's own guard covers what they would check.

## Consequences

- A sync commit can never contain a path selfie did not name, and can never delete a path it did not
  name. Both are properties of the tree builder, each pinned by a test and a mutation that breaks
  it.
- Signed repositories keep getting signed commits. That depends on gix's signing code, which is
  young. If it fails with a signing program git accepts, the object and reference step can move to
  `git commit-tree -S` and `git update-ref` without changing the tree builder.
- Hooks are bypassed. A repository that relies on a `pre-commit` or `commit-msg` hook gets selfie
  commits that the hook never saw. That is documented in `docs/sync.md` until hook support lands.
- Enabling gix's `command` feature adds `gix-command` to the dependency tree.
- Staging depends on the git CLI, as push and fetch already do, and on its version.
- While a commit waits on a signing prompt, other git commands that write the index refuse, as they
  do during `git commit`.
- The library now reproduces git's commit semantics instead of borrowing them. Any later commit
  behavior, such as `commit.cleanup` or `core.hooksPath`, is work selfie has to do, rather than
  something it inherits from git.
- Push and fetch keep depending on the git CLI. Moving them to gix waits until gix's push protocol
  is complete enough to replace it.
