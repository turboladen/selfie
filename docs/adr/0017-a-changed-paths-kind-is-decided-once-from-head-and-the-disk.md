# 0017. A changed path's kind is decided once, from HEAD and what git would stage

Date: 2026-12-07

## Status

Accepted 2026-12-07.

Amended 2026-12-22: a path's kind is read from git's own staging into a private index. That replaces
a rule that predicted the staging from an `lstat` and a directory listing, and predicted wrongly for
a directory whose case changed, a `git mv` undone with `mv`, and a file or directory replaced by a
symlink or a directory. The amended rules are decided here and not implemented yet, except that
`sync push` groups its commits by rule 5 and refuses a commit that would do something else than it
listed.

Refines [0016](0016-sync-stages-with-git-and-commits-only-the-paths-it-names-natively.md), which
says how a commit is built from the paths this record hands it.
[0018](0018-sync-covers-the-spec-directories-and-a-files-place-below-one-names-its-package.md)
decides which directories are asked about, which package a path belongs to, and which paths are left
out of every commit.

Refined by
[0018](0018-sync-covers-the-spec-directories-and-a-files-place-below-one-names-its-package.md),
which limits the paths to those below the spec directories, and replaces `Modified` for a path HEAD
and the disk have and the index lacks.

## Context

Sync has to say, for each path that changed, whether a push would add, modify or delete it. Status
counts, validation, grouping, commit messages and the commit itself all depend on the answer. Two
ways of getting it fail.

**Collecting it from several lists.** git and gix report modified, staged, untracked and deleted
paths separately, and one path can be in two of them. If each consumer combines the lists for
itself, they disagree.

- A spec deleted with `rm` is both modified and deleted. Validation tries to read it, and the push
  fails with `No such file or directory`.
- One deleted file is counted as `1 modified, 1 deleted`.
- A staged deletion is in a list the pull guard does not read, so `sync pull` goes ahead over it.

**Predicting it from HEAD and the disk.** What a push commits is what `git add` records, so a rule
that looks at the disk is a prediction of `git add`. It is wrong wherever git knows something the
rule does not.

- A new file in a directory whose case changed on disk is recorded under the index's spelling of the
  directory. Looked up under the disk's spelling, it is never committed. It stays staged, and
  `sync pull` then refuses.
- `git mv bat.yml Bat.yml` followed by a plain `mv` back is a rename to git, and is counted and
  titled as something else.
- A tracked file below a directory that is now a symlink is recorded as deleted. Called modified, it
  stops the push with "beyond a symbolic link". A spec replaced by a directory stops it with "Is a
  directory".

Considered: a special case for each of these. Each is another prediction, and the next one is found
by a user.

Considered: a kind that also says where the change lives, such as deleted in the index or deleted in
the working tree. No consumer treats those differently, except to ask whether anything is staged,
and that is a question of its own.

## Decision

### 1. git stages into a private index, and selfie writes neither the user's index nor their objects

To classify, selfie copies the index into a temporary directory outside the repository, with mode
`0700`. `git add --all` runs against that copy and an empty object directory beside it, and reads
the repository's own objects as an alternate. The directory is deleted when classification ends. A
killed process leaves it for the system to clear. A clean filter the repository configures still
runs, and what it writes of its own, as LFS does, is outside this promise.

- **The copy keeps the index's modification time.** git compares that time with each file's to
  decide what to read again. A copy with a newer time makes git miss an edit that kept a file's
  size.
- **git is given the directories sync covers, never the changed paths.** `git add` refuses a named
  path that is below a symlink, and records it as removed when it is given the directory. It also
  ignores `status.showUntrackedFiles=no`, so without a scope it would read everything in a
  repository that is the user's home directory.
- **Nested repositories are excluded by pathspec**, as 0018 leaves them out. `git add` would record
  one as a gitlink, or fail if it has no commit.
- **gix's status walk still runs, as a completeness check.** `git add` skips a directory it cannot
  read and exits 0. An unread directory, or a `git add` that fails, is an error, and nothing is
  classified.

`sync status` and `sync push` classify the same way, so the counts are what a push would commit.

Considered: gix's status alone for `sync status`. It is faster, but it miscounts the cases above and
keeps a second model of the same fact.

Considered: staging into the user's own index and restoring it afterwards. A process that is killed
in between leaves the user's staged work changed.

### 2. A path's kind is its entry in the diff from HEAD to that index

An addition is `Added`, a deletion is `Deleted`, and a change of content, mode or type is
`Modified`. On an unborn branch, the diff is from the empty tree. Renames stay untracked, so a
rename is two paths. A path the diff does not name is not a change.

A path is spelled as the diff spells it. That spelling is the one shown, staged and committed. Each
entry also carries the mode and blob the index recorded.

### 3. What the user staged is a separate fact

The staged paths are the difference from HEAD to the user's own index, as a list of their own.
`sync pull` refuses when it is not empty, staged deletions included, and reads nothing else.

A path the user's index removes, and the private staging puts back, is one the disk still has and
git does not ignore. 0018 leaves such a path out of every commit and names it. `git rm --cached`
produces it, and so does `git rm` followed by writing the file again. When git ignores the file, the
private staging leaves it removed. It is then `Deleted`, and the push commits the removal.

### 4. Only what was checked and shown is committed

Push validates the changed specs, shows the commits and waits for the user. A file can change during
that time. When a group is staged for its commit, each of its paths must have the kind, mode and
blob recorded when it was classified. If one does not, selfie refuses, names the file, and asks for
the push to be run again. Nothing is pushed. The groups committed before it stay committed locally.

Considered: committing what is on disk at that moment. An unchecked spec could reach other machines.

Considered: committing the checked content. Selfie would have to keep file contents while it waits,
and would commit something no longer on disk.

### 5. An addition is committed with the deletions it replaces

git cannot record a file beside a directory of the same name. So when an added path is a parent of a
deleted one, or is below it, both go in the deletion's group, whichever package the added path would
otherwise belong to. A deletion here is one of a path HEAD has: a new file that was staged and then
removed is not one, and changes no other path's group. When the group is left out because no package
owns the deleted path, a package's file in it is left out too, and push says that is why.

When a package's directory is replaced by a symlink, the link is therefore in that package's commit,
even without `--include-ungrouped`. The commit then matches the disk. Committing only the removals
would delete the files on other machines and put nothing in their place. The push preview shows it
before anything is committed: the package's commit lists the link as an added path, marked as a
symlink, beside each file it removes. The commit records where the link points, not what is there.

Considered: committing only the removals, or refusing the push until `--include-ungrouped` is given.
The first loses the files on other machines, and the second stops every package for one link.

### 6. A temporary index is named to git in one place

Selfie's git commands run without the caller's `GIT_INDEX_FILE` and the other variables that name a
repository, and gix ignores them. A command on a temporary index clears them first, then sets
`GIT_INDEX_FILE` and the object directory variables to absolute paths selfie made. One function
builds such a command, from a type only selfie can create, so no inherited value can reach git. gix
is given the index's path as an argument.

### 7. Every changed spec that is not deleted is validated

`sync push` validates every changed spec it would commit whose kind is `Added` or `Modified`, a
conflicted file and a file whose type changed included. A spec replaced by a directory is `Deleted`,
and there is nothing to validate.

Validation is where git's spelling of a path meets the spec table's. A changed spec is reported
under the table's listed file in the same directory that is the same file: the one spelled as git
spells it, else the one `FileSystem::identity` shows is the same file, else, when identity cannot be
read, the name's only listed file. With no such file, it is reported under git's path. The
cross-spec collision check reads the same listed file, and a name collision is reported under it.
Two changes are validated as one file only when `identity` shows they are one. Failures merge by
equal paths, never by display text.

### 8. Status counts entries

`sync status` counts the changed paths by kind, so `added`, `modified` and `deleted` sum to the
number of changed paths a push may commit. The paths 0018 leaves out have their own count. `staged`
counts the list in rule 3 apart from that sum. A staged path need not be a changed one: an edit
staged and then reverted on disk is staged, and a push has nothing to commit for it.

### The cases

| Case                                                  | Entries                                       | Outcome                                                                                                          |
| ----------------------------------------------------- | --------------------------------------------- | ---------------------------------------------------------------------------------------------------------------- |
| New file in a directory whose case changed on disk    | `Added`, in the index's spelling              | Committed under that spelling                                                                                    |
| `git mv bat.yml Bat.yml`, then a plain `mv` back      | `bat.yml` `Deleted`, `Bat.yml` `Added`        | Committed as a rename; the file on disk keeps its old case                                                       |
| A plain `mv bat.yml Bat.yml`, case-insensitive volume | `bat.yml` `Modified` if edited, else none     | An edit under the old spelling, or no change                                                                     |
| Tracked `bat/conf`, where `bat` is now a symlink      | `bat/conf` `Deleted`, `bat` `Added`           | One commit with both                                                                                             |
| `bat.yml` replaced by a directory                     | `bat.yml` `Deleted`, `bat.yml/inner` `Added`  | One commit with both. An empty directory gives the deletion alone                                                |
| `git rm --cached`, file ignored                       | `Deleted`                                     | The removal is committed; the file stays on disk                                                                 |
| `git rm --cached`, file not ignored                   | None, or `Modified` if it was edited as well  | Left out and named; the staged removal stays                                                                     |
| `git rm`, then the file written again, not ignored    | None, or `Modified` if its content is changed | Left out and named; the staged removal stays                                                                     |
| New file staged, then deleted from disk               | None                                          | Counted as staged; nothing to commit                                                                             |
| Untracked nested repository                           | None                                          | Left out and named, as 0018 says                                                                                 |
| File in conflict                                      | `Modified`, or `Deleted` if it is gone        | The commit is refused, as [0016](0016-sync-stages-with-git-and-commits-only-the-paths-it-names-natively.md) says |

### Out of scope

- A case-insensitive volume with `core.ignoreCase` false. git then treats two spellings as two
  paths, and so does selfie.
- `GitStatusProvider::status_for_directory`, which badges files in listings. It reads gix's status
  and keeps its own four states.
- What is inside a submodule. A submodule HEAD records is classified by its own entry, so an edited
  file inside one is no change.

## Consequences

- Selfie has no rule of its own about case, Unicode spelling, symlinks or directories when it
  decides a path's kind. It gives git's answer.
- `sync status` reads and compresses every new or edited file it covers. 3,000 small files and one
  of 100 MB took 4.5 seconds and 124 MB of temporary space, and a clean tree took 0.02 seconds.
- `sync status` runs the repository's clean filters on changed files, so in a locked git-crypt
  repository it can fail. A filter that stores files of its own, as LFS does, still stores them.
- One file git cannot read, anywhere sync covers, fails status and push.
- An editor that saves a file while a push waits at a prompt costs the user a second run.
- Deleting a spec with `git rm` and writing it again needs a `git add` before a push.
- A case-only rename made with `git mv` is a `Deleted` path and an `Added` one, and `sync push`
  titles the commit as a rename. One made outside git on a case-insensitive volume is not a rename
  to git, so sync does not record it.
- A repository with a sparse index is refused, since gix does not diff one.
