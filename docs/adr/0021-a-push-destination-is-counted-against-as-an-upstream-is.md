# 0021. A push destination is counted against as an upstream is

## Status

Accepted.

Refines [0016](0016-sync-stages-with-git-and-commits-only-the-paths-it-names-natively.md), which
decides that a push goes where git's settings send it and that git is asked before a commit it might
not push.

## Context

Git can send a branch somewhere other than its upstream. `branch.<name>.pushRemote` and
`remote.pushDefault` name another remote, and `push.default` and `remote.<name>.push` can name
another branch. `sync push` and `sync status` need to know what is waiting to be sent there, and no
git command says it: `@{push}` disagrees with `git push` under several settings.

What is known here of any remote branch is the remote-tracking ref, a copy as of the last fetch from
that remote or push to it. The copy of an upstream is refreshed by `sync pull`. The copy of a branch
on a separate push remote is refreshed only by a push, or by a fetch the user runs. Either can be
out of date, and a count against it is then wrong in the same way.

Four ways of treating the difference were considered, and three of treating push refspecs.

- **Never trust a count of zero elsewhere**, and run `git push` every time. A clean tree then
  contacts the push remote on each run, fails when that remote is unreachable or ahead, and refuses
  the message of a scheduled `--batch --message` push, since something might be waiting.
- **Ask git before every commit pushed elsewhere**, with a dry run. A machine that is offline then
  cannot commit at all, where a branch pushed to its upstream commits and is pushed later.
- **Fetch the push remote in `sync pull`.** `git pull` does not. A fetch without pruning keeps the
  copy of a deleted branch, so the count stays wrong, and pruning removes refs, which 0016 leaves to
  the user.
- **Treat it as an upstream**, with the same limits. This is what was chosen.
- **Work push refspecs out here.** They bear on each other: the first pattern that matches wins, a
  pattern overrides `:`, two sources for one destination are refused, and a destination another
  refspec claims or deletes is lost to the branch. A reading of them is a copy of git's rules, and
  each rule it lacks gives a wrong count.
- **Ask git about push refspecs**, with a dry run on every push. git's answer is about one push and
  not about what waits: Gerrit's `refs/for/main` is new each time, a branch that is only behind
  reads as a failure, and a clean push contacts the remote on each run.
- **Leave push refspecs out of the count.** This is what was chosen. Few repositories set them, and
  the count then has one meaning that can be stated.

## Decision

### 1. The commits waiting are counted against the local copy

A push destination with a copy here is counted against that copy. Zero is "Nothing to push": the
remote is not contacted, and the run exits 0. Status says that the count is as of the last fetch,
and names the remote. `sync pull` fetches from the upstream's remote alone.

### 2. Git is asked first only when there is no copy

With changes to commit and no copy of the destination here, selfie asks git whether it would push
the branch, with `git push --dry-run`, and commits nothing when git refuses, would not send the
branch, or cannot reach the remote. There is no copy when nothing has been fetched from the remote
or pushed to it, and when the remote's fetch settings leave the branch out. With a copy, git is not
asked, and a commit can be made offline.

### 3. Git answers when the destination cannot be worked out

Settings can make git refuse, or name a place only git can tell, such as a URL. selfie claims no
count then. A push with changes to commit asks git first, as in rule 2, and one with none runs
`git push`. Either way the answer reported is git's.

### Push refspecs are not interpreted in 0.1.0

`remote.<name>.push` changes nothing in the rules above. On the upstream's remote the branch is
counted against its upstream, and on a separate push remote against the branch of the same name.
`git push` still follows the refspecs, so what is sent can be something else than what was counted.
`sync status` says so whenever the push remote has any.

### The cases

The branch is `main` and its upstream is on `origin`, unless the row says otherwise. "Elsewhere"
means that `remote.pushDefault` is `backup`.

| Case                                                                                       | Outcome                                                                                                        |
| ------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------- |
| No upstream, pushed elsewhere, no copy, `push.default=matching`, `backup` lacks the branch | Git is asked and would not send it, so nothing is committed. (2)                                               |
| The same, and the fetch settings of `backup` leave the branch out                          | The same. (2)                                                                                                  |
| The same, and a copy of the branch that `backup` has lost since                            | Committed. Git does not send it, the push fails and says so, and the commit stays on this machine. (1, 2)      |
| Clean tree, pushed elsewhere, copy level with the branch, `backup` has lost the branch     | "Nothing to push", exit 0. The next commit brings the branch back. (1)                                         |
| Clean tree, pushed elsewhere, copy level, `backup` unreachable or with newer commits       | "Nothing to push", exit 0. The remote is not contacted. (1)                                                    |
| Clean tree, pushed elsewhere, copy level, `--batch --message`                              | "Nothing to push", exit 0, as for a branch level with its upstream. (1)                                        |
| Changes to commit, pushed elsewhere, a copy here, `backup` unreachable                     | Committed. The push fails, and the next `sync push` sends the commit. (1, 2)                                   |
| Changes to commit, pushed elsewhere, no copy, `backup` unreachable                         | Nothing is committed. (2)                                                                                      |
| `push.default=nothing`                                                                     | No count, and git's refusal is reported. With changes, nothing is committed. (3)                               |
| `remote.origin.push` is `HEAD`, the upstream is `origin/trunk` and level                   | "Nothing to push", exit 0, though `git push` would send to `origin/main`. (1)                                  |
| `remote.origin.push` is `refs/heads/other`, with changes to commit                         | Committed. git does not send the branch, the push fails and says so, and the commit stays on this machine. (1) |
| `remote.origin.push` is `HEAD:refs/for/main`, as for Gerrit                                | Committed and sent. The commits count as waiting until the upstream has them. (1)                              |
| `remote.backup.push` is `refs/heads/main:refs/heads/trunk`, pushed elsewhere               | Counted against `main` on `backup`, or git is asked first when that has no copy here. (1, 2)                   |

## Consequences

- One rule covers both kinds of remote, so a run that is quiet with an upstream is quiet with a push
  remote, and a scheduled push behaves the same with either.
- A stale copy of a branch deleted on the push remote reads as nothing to push until the next
  commit. `git fetch --prune backup` corrects it sooner.
- With `push.default=matching` and such a copy, selfie commits, git refuses or leaves the branch
  out, and the commit stays on this machine. The push fails and says so on each run.
- A branch with no copy here cannot be committed to offline, because git cannot be asked.
- With a push refspec the count can be wrong either way: "Nothing to push" while git would send
  something, or commits waiting that git has already sent or never sends.
- A `+` refspec forces. With a commit made on a branch that is behind, `sync push` then rewinds the
  remote, as `git push` does.
- Every other setting is read by selfie, so the reading can differ from git's. A test compares the
  two over each `push.default` and push remote.
