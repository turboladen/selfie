# 0018. Sync covers the spec directories, and a file's place below one names its package

Date: 2026-12-22

## Status

Accepted 2026-12-22. `sync push` follows rule 2, and rule 3 for nested repositories and for paths
the index lacks. The rest is decided here and not implemented yet.

Refines [0017](0017-a-changed-paths-kind-is-decided-once-from-head-and-the-disk.md), which decides
what each changed path is: this record decides which paths are asked about and whose they are, and
what sync does with a file removed only from the index. Uses the names decided in
[0012](0012-which-spec-files-are-packages-is-decided-once-from-the-files-names.md). Staging and the
commit stay as [0016](0016-sync-stages-with-git-and-commits-only-the-paths-it-names-natively.md) has
them.

## Context

Sync needs an answer to two questions: which files in the repository it may see and commit, and
which package a file belongs to. Without a rule for each, a user meets these failures.

- **New files are missed.** With `status.showUntrackedFiles=no`, common where the repository is the
  home directory, a new spec is never reported and `sync push` says there is nothing to push.
- **Reading everything is worse.** Walking the whole working tree regardless of that setting makes
  `sync status` fail on the first directory it cannot read, such as one under `~/Library`, and lets
  `--batch` stage all of `$HOME`.
- **Files are committed unseen.** The CLI preview shows a message and a count, the MCP result shows
  only messages, and `--batch` takes files that belong to no package without saying so. Only a file
  its owner alone can access is named.
- **Files go to the wrong package, or to none.** Only a file's parent directory is asked, so
  `packages/nvim/lua/init.lua` is ungrouped, or is committed as package `lua` when one exists. Any
  YAML file is taken for a spec, so `.github/workflows/ci.yml` is committed as
  `feat(ci): add package spec`.
- **A nested clone is committed as an empty pointer.** `git add` records
  `packages/tmux/plugins/tpm`, a repository of its own, as a gitlink. Other machines get an empty
  directory. If the clone has no commit, `git add` fails and the push stops.
- **An index-only removal is undone.** After `git rm --cached`, a push stages the file again, or
  fails when `.gitignore` matches it.

Two ownership rules a reader is likely to reinvent do not work. "The outermost directory that has a
spec's name" also reads directories above the spec directory: with specs in
`~/dotfiles/selfie/packages` and one named `selfie.yml`, every change belongs to `selfie`. "The
first directory below a spec directory, else the parent directory" gives the same wrong answer one
level down.

## Decision

A **spec directory** is the package directory, or the dotfiles directory when it is inside the
repository. The paths **in scope** are those below a spec directory.

### 1. Sync commits only paths in scope

- New files are looked for only in scope, whatever `status.showUntrackedFiles` says, and no
  directory outside it is walked. A directory in scope that cannot be read is still an error.
- No flag or setting widens the scope. `--include-ungrouped` and `--batch` choose among paths in
  scope.
- A tracked file that changed outside the scope is left to git. `sync status` and `sync push` say
  how many there are, so neither calls the repository clean. A new file outside is not seen.
- `sync pull` still refuses when anything in the repository is staged. That compares HEAD with the
  index and walks nothing.
- If the package directory resolves to a path outside the repository found for it, sync refuses.

When the package directory is the repository's root, the scope is the whole repository.

Considered: committing tracked files outside with `--include-ungrouped`. An edited README would be
committed and a new one never seen, so one flag would mean two things. Considered: a setting that
names further directories. It is one more thing to configure and validate, for files plain git
already handles.

### 2. A file belongs to the package its place below the spec directory names

Take the file's path relative to the deepest spec directory containing it.

- **One component that is a spec file name:** it is that package's spec.
- **Two or more components, the first naming a spec in that same directory:** it is a source of that
  package, at any depth and with any extension.
- **Anything else:** it is ungrouped.

Names fold as in 0012. The names are those of the specs on disk plus those the change set adds or
deletes, so a package removed whole keeps its files. Directories above the spec directory are never
read. The rule needs the same directory because a `source` is relative to its spec's directory and
cannot climb out of it.

The directory alone decides, not what a spec declares. A source kept elsewhere, such as
`editors/nvim/init.lua` or `vimrc` beside `nvim.yml`, deploys but is ungrouped, and the push warning
names it.

Considered: giving a source to the one spec that declares it. Grouping would then depend on parsing
every spec, and has no answer for a source two specs declare, or for a spec that is deleted or does
not parse. Considered: refusing a push whose spec declares such a source. It blocks the push over a
layout that works, where naming the file is enough.

Push validation, grouping, commit messages, the pull summary and the "Dotfile sources changed"
notice all use this one answer: spec of a package, source of a package, or ungrouped.

### 3. A path sync cannot record faithfully is left out and named

Such a path is in no commit, whatever the flags, and is not validated. Its index entry is not
touched, a warning names it with its remedy, and the rest of the push goes on.

- **A nested repository**, unless HEAD already records a gitlink at that path. The remedy is to
  ignore it, or to add it as a submodule and commit that with git, since `.gitmodules` is at the
  repository's root and can be out of scope.
- **A path HEAD has, the index lacks and the disk has**, when git does not ignore it. Removing it
  with `git rm --cached` leaves the same state as `git rm` followed by writing the file again, so
  selfie cannot tell which was meant. The remedy is `git add` to keep the file, or an ignore rule to
  stop tracking it.

The same state on a path git ignores is a deletion: it is committed as one, and the file stays on
disk. This replaces 0017's `Modified` for both forms.

Considered: always committing the removal. The next push would add a file git does not ignore back
again, and a spec deleted with `git rm` and rewritten would be pushed as deleted. Considered: always
leaving the file out. The user would have to commit by hand the usual case, untracking a file they
have just ignored.

### 4. Every path a push commits is shown

The CLI preview lists each commit's paths, each marked added, modified or deleted, before any prompt
and also under `--yes`. The MCP result lists the same for each commit. No list is shortened.
Ungrouped paths are committed only with `--include-ungrouped`, with or without `--batch`; without
it, a warning names each one as not committed. A push commits exactly the listed paths.

### 5. A pull reports a package added or removed only by its spec

A package here is a name the spec directories claim, as 0012 classifies them, read once at the
commit the pull started from and once at the commit it ended on. A package is **added** when no file
claimed its name before the pull and one does after, and **removed** when one did before and none
does after. It is **updated** when its name is claimed on both sides and the pulled commits change a
spec of its that is not set aside on both sides, or any other file of its. Each package is in one
list. An ungrouped or out-of-scope path is not reported.

A change only to a dotfiles spec that 0012 sets aside before and after the pull is not reported:
that file is not a package, and nothing selfie does reads it. Adding or deleting the package spec
that shadows it is an update, since the name is claimed on both sides.

### The cases

Specs are in `packages/` unless the row says otherwise.

| Case                                                                           | Outcome                                                                                                                  |
| ------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------ |
| Repository is `~`, hides untracked files, specs in `~/.config/selfie/packages` | New specs and sources are found. `~/Library` is not read. `--batch` cannot reach the rest of `$HOME`. (1)                |
| Specs in `~/dotfiles/selfie/packages`, one named `selfie.yml`                  | Only `selfie.yml` and files below `packages/selfie/` belong to `selfie`. (2)                                             |
| `nvim/init.lua`, `nvim/lua/init.lua`, `nvim/lua/plugins/ui.lua`                | All belong to `nvim`, even when `lua.yml` exists. (2)                                                                    |
| `editors/nvim/init.lua`, with no `editors.yml`                                 | Ungrouped. (2)                                                                                                           |
| `vimrc` or `editors/nvim/init.lua`, declared as a source by `nvim.yml`         | Ungrouped, and named by the push warning when it changed. (2, 4)                                                         |
| Untracked clone at `tmux/plugins/tpm`                                          | Left out and named; the rest of `tmux` is committed. (3)                                                                 |
| Submodule already in HEAD, moved to another commit                             | Committed with its package as a modification. (3)                                                                        |
| `packages/compose.yml`, not meant as a spec                                    | It is a spec by its place (0012), so it is validated, and a failure refuses the push.                                    |
| `lazygit/config.yml`                                                           | A source of `lazygit`; not validated. (2)                                                                                |
| `misc/notes.yaml`, with no `misc.yml`                                          | Ungrouped; not validated. (2)                                                                                            |
| `README.md`, `docs/`, `.github/workflows/ci.yml` beside `packages/`            | Out of scope: never committed. Counted as left to git when tracked and changed; not seen when new. (1)                   |
| The same files when the package directory is the repository's root             | In scope and ungrouped: listed, and committed only with `--include-ungrouped`. (1, 2, 4)                                 |
| `git rm --cached`, file ignored                                                | Committed as a deletion; the file stays on disk. (3)                                                                     |
| `git rm --cached`, file not ignored                                            | Left out and named; the staged removal stays. (3)                                                                        |
| Pull adds, changes or deletes only `nvim/lua/keys.lua`                         | `updated: nvim`, and the notice to run `selfie dotfiles deploy`. (5)                                                     |
| Pull deletes `nvim.yml` and everything below `nvim/`                           | `removed: nvim`. (5)                                                                                                     |
| Pull changes only `dotfiles/nvim.yml`, while `packages/nvim.yml` exists        | Not reported: the file is set aside before and after. (5)                                                                |
| Pull adds or deletes `packages/nvim.yml`, while `dotfiles/nvim.yml` exists     | `updated: nvim`. (5)                                                                                                     |
| `sync status`                                                                  | Counts in-scope paths by kind, as 0017 does. Left-out paths, and tracked changes out of scope, each get their own count. |

## Consequences

- The failures in the context are each settled by one rule: hidden new files by 1, unseen files by
  4, nested sources and stray YAML by 2, nested clones and index-only removals by 3.
- A repository that keeps specs in a subdirectory needs plain git for its README, CI files and root
  `.gitattributes`. A new one of those is not mentioned at all. For `.gitattributes` that matters:
  content that its filters encrypted can reach the remote before the file that says how to decrypt
  it.
- A default push can send a spec without a source kept outside its package's own directory. The
  warning names the file, and until it is committed `selfie dotfiles deploy` fails for that entry on
  a machine that pulls.
- Deleting a spec and writing it again needs a `git add` before a push when the deletion was staged.
- The MCP tool prepares and commits in one call, so its list arrives after the push. It tells the
  user what was sent; only the CLI preview comes in time to stop it.
- Committing an index-only removal deletes the file on every machine that pulls it, as git does.
- A first push of a large package prints a long list.
- `sync status` and `sync push` read tracked files across the repository to count changes out of
  scope, as `git status` does.

Reopen when specs can live in subdirectories, or when a spec directory can be in another repository.
