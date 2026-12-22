# 0017. A changed path's kind is decided once, from HEAD and the disk

Date: 2026-12-07

## Status

Accepted 2026-12-07.

Refines [0016](0016-sync-stages-with-git-and-commits-only-the-paths-it-names-natively.md): staging
and the commit are unchanged, and this record decides which paths they are handed and what each one
is.

Refined by
[0018](0018-sync-covers-the-spec-directories-and-a-files-place-below-one-names-its-package.md),
which limits the paths to those below the spec directories, and replaces `Modified` for a path HEAD
and the disk have and the index lacks.

## Context

`GitSyncProvider::repo_status` describes the repository's changes as four lists: `modified`,
`staged`, `untracked` and `deleted`. Each list is filled by a different source. `modified` holds
every path gix's index-to-worktree status names, `staged` every path its HEAD-to-index status names
except staged deletions, `untracked` the files its directory walk finds, and `deleted` the output of
`git ls-files --deleted` plus the staged deletions. One path can sit in two lists, and every
consumer decides for itself what that means.

- **`sync push` refuses a spec deleted with `rm`.** gix reports a file missing from the worktree as
  a modification, so the path is both `modified` and `deleted`. `collect_changed_files` turns that
  into two entries, and validation reads the `Modified` one. Deleting `alpha.yml` and running
  `selfie sync push --yes` fails with `alpha.yml: failed to read: No such file or directory`.
- **Dropping the duplicate is not a fix.** After `git rm alpha.yml` and writing a new `alpha.yml`,
  the path is a staged deletion and an untracked file. Only the untracked entry makes validation
  read the new file. A rule that "a deleted path is only deleted" commits a broken spec under a
  "remove package spec" message.
- **A non-ASCII path is reported under a second name.** `git ls-files --deleted` runs without `-z`,
  so git quotes `alpha/café.conf` as `"alpha/caf\303\251.conf"`. The quoted spelling matches
  nothing. `sync push` warns that one file belongs to no package, and with `--include-ungrouped` it
  announces one deleted file as "2 files".
- **`sync status` counts one file twice.** `SyncRepoStatus` carries the four lists' lengths, so a
  deleted file shows as `1 modified, 1 deleted`, and a file removed with `git rm --cached` as
  `1 untracked, 1 deleted`. The MCP server's `sync_repo_status` row carries the same counts.
- **`sync pull` does not see a staged deletion.** Its guard refuses when `staged` is non-empty, and
  staged deletions are kept out of `staged`. After `git rm beta.yml`, `sync pull` fetches and
  fast-forwards. A staged modification is refused with "Staged changes detected".
- **One file's validation failures arrive as two groups.** Failures merge when their display strings
  are equal. A name collision is reported at the file the spec table lists, spelled as the directory
  lists it, and a changed spec at the path git names, spelled as the index has it. After a case-only
  rename on a case-insensitive volume, `Foo.yml`'s collision and `foo.yml`'s parse error are two
  groups, and the summary says two packages failed.

The bug is the shape. A path's state is a set of facts spread over four lists, and each consumer
reassembles them differently.

These options were considered.

- **Patch each consumer.** Deduplicate in `collect_changed_files`, add `-z` to `ls-files`, and
  subtract one list from another in the status counts. Each patch is a new copy of the rule, and the
  second bullet above shows one patch breaking a case another relied on.
- **One kind per path that names where the change lives:** `Added`, `Modified`, `DeletedInWorktree`,
  `DeletedInIndex`, and `Recreated` for a path removed from the index but present on disk. This
  answers the double count, but crosses two questions in one enum. No consumer treats `Recreated`
  differently from `Modified`, or `DeletedInIndex` differently from `DeletedInWorktree`, except to
  ask whether anything is staged. A new file staged and then deleted from disk would need a sixth
  variant.
- **Two facts read directly, plus whether the index differs.** What a push commits for a path is the
  path's state on disk measured against HEAD, because staging runs `git add --all` over it. So the
  kind is decided from two facts: whether HEAD has the path, and whether the disk has it. Whether
  the change is staged is a separate yes or no, which only the pull guard and the status count read.
  Chosen.

gix can tell a worktree deletion from a content change on its own. Its index-to-worktree status
yields `EntryStatus::Change(Change::Removed)` for an index entry whose file is gone, distinct from
`Change::Modification` and `Change::Type` (gix-status 0.37, `src/index_as_worktree/types.rs`), and
it never yields `NeedsUpdate` entries to the caller (gix 0.90, `src/status/iter/mod.rs`). So
`git ls-files --deleted` is not needed. It is still not the test used here. A path removed from the
index has no index entry, so gix says nothing about its file, and the directory walk leaves out a
file that `.gitignore` matches. Reading the disk answers both cases, and it is the test staging
already uses to decide that a path is gone.

## Decision

### `repo_status` returns one entry per changed path

`RepoStatus` holds `changes`, a list of `PathChange { path, kind, staged }` sorted by path with no
path twice, beside `ahead` and `behind`. `kind` is the existing `ChangeType` (`Added`, `Modified`,
`Deleted`), which pull's diff already uses. The four lists, `FileChangeKind` in the sync service,
and `git ls-files --deleted` are removed.

The paths are those gix's status names, merged by their exact bytes: every HEAD-to-index change,
every index-to-worktree item, and every untracked file. Renames stay untracked, as 0016 requires, so
a rename is two paths.

### The kind is decided from HEAD and the disk

| HEAD has the path | the disk has the path | kind       |
| ----------------- | --------------------- | ---------- |
| yes               | yes                   | `Modified` |
| no                | yes                   | `Added`    |
| either            | no                    | `Deleted`  |

- **HEAD has the path** when HEAD's tree holds a non-directory entry at it. An unborn branch has
  none. A path below a submodule, file or link in HEAD's tree is not in HEAD, since HEAD records
  nothing below it and the submodule's commit is not in this repository.
- **The disk has the path** exactly when staging it would record content. That is when `lstat` on it
  succeeds and either the index has an entry at exactly that path, which git reads
  case-insensitively under `core.ignoreCase`, or each directory on the way lists each of its
  components under that exact name. So on a case-insensitive volume, a plain `mv bat.yml Bat.yml`
  leaves `bat.yml` present, since git records `Bat.yml`'s content under it, and `git mv` leaves it
  absent, since nothing would be recorded under it. Names are compared after Unicode precomposition,
  as git on macOS reads them. A directory at the path counts as present. `lstat` failing with
  not-found or not-a-directory means absent. Any other failure, to stat or to list, counts as
  present, so a path selfie cannot prove absent is never treated as deleted. gix's status meets an
  unreadable directory first and fails, so `sync status` and `sync push` stop with that error before
  any path is classified. Staging decides that a path is gone by the same test.
- **`staged`** is true when the HEAD-to-index status names the path, so a staged deletion is staged.

A path that is absent from both HEAD and the disk is a new file staged and then removed. It is
`Deleted`. Its commit has nothing to record, and 0016 already reports such a package as having
nothing to commit.

### Any path present on disk is validated

`sync push` validates every changed spec whose kind is not `Deleted`, and only `Deleted` means
absent. A file rewritten after `git rm`, a conflicted file and a file whose type changed are all
validated, because each is on disk.

### Every consumer reads the same entries

- **Push grouping and commit messages** read `kind` per path.
- **A batch commit** takes every entry's path, and its message counts entries, so one file is one
  file.
- **`sync status`** counts entries by kind, so `added`, `modified` and `deleted` sum to the number
  of changed paths. It counts `staged` entries separately and does not add them to that total.
  `SyncRepoStatus` and the MCP `sync_repo_status` row carry `added_count`, `modified_count`,
  `deleted_count` and `staged_count`. `untracked_count` is gone: a new file is `added` whether or
  not it is staged, since a push commits it either way.
- **`sync pull`** refuses when any entry is staged, staged deletions included.

### Two spellings of one file meet only in validation

An entry's path is spelled as git names it. Staging and the commit look the path up in the index, so
selfie never respells it. git itself has one known limit here: under `core.ignoreCase`, a new file
in a directory whose case changed on disk is recorded under the index's spelling of the directory.
Classifying each path from what staging would record, rather than from the disk, is left to a
follow-up.

Validation is where git's spelling meets the spec table's. A changed spec is reported under the
table's listed file in the same directory that is the same file: the one spelled as git spells it,
else the one `FileSystem::identity` shows is the same file, else, when identity cannot be read, the
name's only listed file. With no such file, it is reported under git's path. The cross-spec
collision check reads the same listed file, and a file two changes name is validated once. A name
collision is reported under the table's file as well. `PackageValidationFailure.path` becomes a
`PathBuf`, and failures merge by equal paths, never by display text. On a case-sensitive volume, two
spellings are two files with two identities, so they stay two groups.

### Out of scope

- A case-insensitive volume with `core.ignoreCase` false. git then treats two spellings as two
  paths, and so does selfie.
- `GitStatusProvider::status_for_directory`, which badges files in listings. It reads the same gix
  status and keeps its own four states.
- What `sync push` does with a file removed from the index with `git rm --cached` and left on disk.
  Under this record it is `Modified` and staged, so a push stages it again and reports nothing to
  commit, and when `.gitignore` matches it, staging fails. 0018 decides what sync does instead.
- Submodules. A submodule's path is classified like any other, and nothing here inspects its
  contents. Files written where HEAD has a submodule are `Added`.

## Consequences

- The status counts are `added`, `modified`, `deleted` and `staged`. An MCP client that reads
  `untracked_count` breaks, and no compatibility field is kept.
- A deleted spec pushes as a deletion, and a file recreated after `git rm` is validated, by one
  rule.
- `repo_status` makes one `lstat` and one tree lookup per changed path, and lists each directory on
  the way to a changed path at most once per call. A repository with thousands of changed files pays
  for that once per status.
- A case-only rename made with `git mv` is a `Deleted` path and an `Added` one, and `sync push`
  titles the commit as a rename of the spec. One made outside git on a case-insensitive volume is a
  `Modified` path under the old spelling, as git records it.
- Presence is read after gix's status, so a file created or deleted between the two reads is
  classified by the later read. The commit stages from disk too, so the later read is the one the
  commit agrees with.
- `sync pull` refuses when the only staged change is a deletion.
- Validation calls `identity` on each changed spec that has a fold-equal file listed beside it, so a
  validation failure costs a `stat` or two more.
