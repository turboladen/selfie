# Git Sync

Selfie can sync your package specs and dotfiles across machines using git. The `selfie sync`
commands are thin wrappers around git that generate useful per-package commits automatically.

## Prerequisites

Sync needs git 2.25 or later.

Your package directory must be inside a git repository whose current branch has an upstream, the
remote branch it syncs with. Selfie discovers the repo by walking up from `package_directory`, and
by nothing else: it ignores `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE` and the other variables
that point git at a repository, so a sync run from another repository's git hook still syncs your
packages.

`selfie sync push` honors `GIT_AUTHOR_*` and `GIT_COMMITTER_*` as git does, including when it runs
from another repository's hook. Git sets `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL` and `GIT_AUTHOR_DATE`
for its commit hooks, so a push from one records the author and date of the commit that triggered
it.

A clone's branch has an upstream already. For a new repository, make the first commit and push it
with git, which sets the upstream:

```bash
cd ~/selfie-packages
git init
git add .
git commit -m "Initial package definitions"
git remote add origin git@github.com:you/selfie-packages.git
git push -u origin HEAD
```

Selfie never sets the upstream itself. Until the branch has one, `sync pull` refuses and says what
to do. `sync push` works when git would push the branch without one, as it does with
`push.autoSetupRemote` on. See [`selfie sync push`](#selfie-sync-push).

If `dotfiles_directory` is a sibling inside the same repo (the recommended layout), it gets synced
automatically.

## Commands

### `selfie sync status`

Shows the state of the repository, then how your dotfiles stand on this machine:

```
✓ Repository: ~/selfie-packages (main)
   No uncommitted changes
   Up to date with origin/main

✓ Dotfiles in 'macos': 0 new, 0 drifted, 5 up to date
```

When changes exist:

```
ℹ Repository: ~/selfie-packages (main)
   1 file added, 2 modified (1 staged), not yet committed
   Up to date with origin/main

⚠ Dotfiles in 'macos': 1 new, 1 drifted, 3 up to date
   new      ~/.config/bat/config
   drifted  ~/.config/starship.toml  target changed
   Run 'selfie dotfiles drift' for details.
   Run 'selfie dotfiles deploy' to deploy the new ones and redeploy the drifted ones; it asks before it overwrites a file you changed.
```

A new entry has never been deployed, and nothing is at its target. A drifted one says why, in the
words `selfie dotfiles drift` uses; [Drift types](cli-and-mcp.md#drift-types) lists them.

A target that already matches, with no record of selfie deploying it, is not drift. The line counts
it apart, as in `3 up to date, 2 matching but not recorded`, and still reads as clean.
`selfie dotfiles drift` lists such targets, and `selfie dotfiles deploy` records them without
changing them.

When the branch has no upstream, there is nothing to count commits against, so the status says that
in place of "up to date":

```
ℹ Repository: ~/selfie-packages (main)
   No uncommitted changes
⚠ Branch 'main' has no upstream, so there is nothing to pull from or compare with. Set one with: git push -u origin main
```

It reports a repository with no remote, a detached HEAD, and an upstream that was not on the remote
at the last fetch the same way. Reporting any of these exits `0`, as reporting uncommitted changes
or unpushed commits does.

Status compares with the last fetch, as `git status` does, and so does push. Neither one fetches. If
the remote's branch has moved or been deleted since, they do not know it until `sync pull` or
`git fetch` runs.

Git can push a branch to another remote than it pulls from, by `branch.<name>.pushRemote` or
`remote.pushDefault`. Commits waiting to be pushed are then counted against the branch a push goes
to, and commits to pull against the upstream, and the status names both:

```
✓ Repository: ~/selfie-packages (main)
   No uncommitted changes
   Push to 'main' on remote 'backup': 2 commits ahead as of the last fetch from 'backup'
   Pull from 'main' on remote 'origin': up to date
```

The same goes for `push.default = current` with an upstream of another name. Until the push remote's
branch has been pushed or fetched here there is nothing to count against, and the status says so.
`sync pull` fetches from the upstream's remote alone, as `git pull` does. Only `git fetch backup` or
a push refreshes the copy of the other one, so the status says how old the count can be. When git's
settings make it refuse to push the branch, as `push.default = nothing` does, the status gives git's
reason in place of a count.

The count ignores push refspecs, the `remote.<name>.push` setting. git follows them, so with one set
`git push` can send another branch, or this branch to another place, than the one the count is
about. The commits waiting are counted against the upstream, or against the branch of the same name
on a separate push remote, and the status says that the setting is not counted. `sync push` goes by
the same count, so it can say "Nothing to push" while `git push` would send something, or push and
report the same commits again when the setting sends them to a branch of another name. Run
`git push --dry-run` to see what git would do.

An upstream can be configured and still have no copy here to count against. A clone made with
`--depth` or `--single-branch` fetches only the branch it was made from, so a branch you push from
it later is one. The status says so, and names the `git remote set-branches` command that ends it.
Push and pull work without that. Push cannot tell whether there is anything to push, so it runs
`git push` every time and reports no count.

The changes line counts each changed path once, by what a push would record for it: added (on disk
and not in the last commit), modified, or deleted (gone from disk, or removed from git's index and
ignored). The count in parentheses says how many of those paths are staged.

A changed file that a [private entry](package-files.md#private-entries) copies may hold a secret, so
a warning names each one under the repository's lines. The MCP server's `selfie_sync_status` lists
them as `private_files`. When a spec does not load, or has an unknown key outside its dotfile
entries, one more warning says that selfie cannot tell whether the changed files below its directory
are private; the MCP server returns it in `unread_specs`. See
[Files of private entries](#selfie-sync-push).

The dotfiles line sums up the drift check. Above it, in the order the drift check reported them,
`sync status` prints everything that check warned about, such as a package it would refuse, and
every spec it could not load. It leaves out drift's line naming the specs no target was compared
with, since those specs are already named and counted. A spec that could not be loaded is named
there and counted among the refusals, and any other relayed warning, such as a configured dotfiles
directory that does not exist, is counted too. When either count is non-zero, the line says that it
covers what could be checked: `Dotfiles in 'macos', among what could be checked: …`. An orphaned
target, one selfie deployed that no entry deploys to any more, is neither: it gets a line of its
own, `N orphaned target(s)`, and leaves the summary line as it is.

An entry the drift check refused without comparing, such as a
[symlinked target](package-files.md#symlinked-targets), appears among the relayed warnings and is
counted as a refusal that left dotfiles unchecked, not as drift.

The counts cover only entries the check compared. A secret-bearing entry, whose content comes from
running a command, cannot be compared without running it, so the line names it separately, as in
`0 new, 0 drifted, 3 up to date, 2 not verifiable`. That is informational: such an entry is
unverifiable by design, so it does not keep the line from reading as clean.

New and drifted entries do not change the exit code, which stays `0`. A refusal, or a drift check
that could not run, exits `1`, since part of the answer is missing. Use `selfie dotfiles drift` in a
script that branches on drift.

### `selfie sync push`

Groups changed files by package and generates conventional commit messages:

```bash
selfie sync push          # Per-package commits, prompts for each message
selfie sync push -y       # Accept generated messages without prompting
selfie sync push --batch  # Single commit for all packages
selfie sync push --batch --message "update all specs"
selfie sync push --include-ungrouped  # Also commit files no package owns
selfie sync push --batch --message "nightly" --yes --push-waiting  # For a scheduled job
```

A blank `--message`, one that is empty or only whitespace, is refused with exit code 2 before
anything is committed, as `--message` without `--batch` is. When there is nothing to commit but
earlier commits wait to be pushed, a `--message` is refused with exit code 1, since no commit could
carry it. The refusal says how many commits are waiting, or that they cannot be counted, as when the
remote branch is gone. `selfie sync push` without a message pushes them, and so does adding
`--push-waiting`. With none waiting there is nothing to push, and the run exits 0.

**Scheduled pushes.** Give a job that runs unattended `--push-waiting`:

```cron
0 2 * * * selfie sync push --batch --message "nightly" --yes --push-waiting
```

Suppose one night's push fails after the commit is made, because the network is down. The commit
stays on this machine, and the next night there may be nothing new to commit. Without the flag that
run refuses the message and exits 1, and so does every run after it until something changes. With
the flag it pushes the waiting commit, warns that the message was not used, and exits 0. The flag
changes no other push: a message is used whenever there is something to commit, and a blank one is
still refused.

**File grouping rules:**

A file's place below a **spec directory** decides. That is the package directory, or the dotfiles
directory when it is inside the repository.

- A YAML file directly in a spec directory is a spec, and its package is the file stem
  (`starship.yml` -> `starship`)
- A file at any depth below a directory named for a spec is a source of that package, when the
  directory and the spec are in the same spec directory: `nvim/lua/init.lua` -> `nvim` beside
  `nvim.yml`, even when there is a `lua.yml`
- Anything else belongs to no package, such as a README, a CI workflow, or a source a spec declares
  outside its own directory (`editors/nvim/init.lua`)

Files that belong to no package are "ungrouped". They are committed only with `--include-ungrouped`,
with or without `--batch`. Otherwise a warning says how many are not committed and names the
first 20. When a package's file takes the place of a deleted ungrouped one, such as
`starship/starship.toml` where the file `starship` was, the two are committed together, so both wait
for `--include-ungrouped`. A second warning names the package's file.

**Every file is shown.** Before any prompt, and with `--yes` too, push lists each commit with every
file in it, marked added, modified or deleted:

```text
ℹ 1 commit to push:

  1. chore(starship): update spec and dotfiles (2 files)
     modified: starship.yml
     added:    starship/starship.toml
```

A file that a directory replaced is listed as deleted, beside each file added in the directory.

The list is read from what is on disk, and each commit is compared with it before it is made. A
commit that would do something else is not made, and push stops, names the file and pushes nothing.
That happens when a file changes in kind while push waits for your answers, such as one that is
removed or restored, when a git repository takes a listed file's place, or when you remove a listed
file from git's index. A file that is edited again is committed as it is on disk then. It also
happens for two changes that git records in another way:

- A new file in a directory you renamed by case alone outside git, on a volume that ignores case.
  git keeps the old spelling of the directory. Push again, and the file is listed under that
  spelling and committed.
- A file that takes the place of a directory with files of more than one package. Push with
  `--batch`, which commits them together.

**Conventional commit messages** are generated automatically:

| Change                       | Message                                      |
| ---------------------------- | -------------------------------------------- |
| New YAML file                | `feat(starship): add package spec`           |
| Modified YAML                | `chore(starship): update package spec`       |
| Deleted YAML                 | `chore(old-tool): remove package spec`       |
| Renamed YAML                 | `chore(bat): rename package spec`            |
| Package removed whole        | `chore(lazygit): remove spec and dotfiles`   |
| YAML removed, dotfile edited | `chore(alpha): remove spec, update dotfiles` |
| Dotfile source only          | `chore(starship): update dotfile`            |
| Both YAML and dotfile        | `chore(starship): update spec and dotfiles`  |

Before proposing commits, push validates every changed spec in the package directory and in the
dotfiles directory, and refuses to push one with errors or warnings. The dotfiles directory counts
only when it is inside the repository, since push carries nothing outside it. A spec there is
checked as a standalone dotfile spec, which declares no environments, unless a package spec has its
name: `selfie dotfiles deploy` does not use it then, so push neither checks it nor scans its name
for collisions.

**What a commit records.** Each commit records exactly the files in its group, staged from disk as
`git add` stages them, so your `.gitattributes` filters (git-crypt, LFS) and line-ending settings
apply, and a symlink is committed as a link. Nothing else goes in: anything you had already staged
that selfie did not group stays staged and out of selfie's commits. A file in a group is committed
as it is on disk, so a partial `git add -p` of it is replaced by the whole file.

Push goes where `git push` goes. Your git settings choose the remote and what is sent, and selfie
adds nothing to them. What is waiting to be pushed is counted there too, so a branch your upstream
has in full is still pushed to a push remote that lacks it, and "Nothing to push" means that the
place a push goes to has everything as of the last fetch or push. Push refuses, exits `1` and
commits nothing when the repository has no remote or HEAD is detached.

When the branch has no upstream and there are changes to commit, push first asks git whether it
would push the branch, by running `git push --dry-run`. If git would refuse, or would push other
branches and not this one, push says so, exits `1` and commits nothing. By default git refuses such
a branch. Settings such as these let it go:

- `push.autoSetupRemote = true`, which needs git 2.37 or later, pushes to the branch of the same
  name and makes that the upstream.
- `push.default = current` pushes to the branch of the same name and sets no upstream, so
  `sync pull` still refuses.

Push asks in the same way when it goes to a branch other than the upstream that has no copy here,
and when git's settings name no place it can push the branch to. There is no copy until the branch
is pushed or fetched, or when the remote's fetch settings leave it out.

A branch on a push remote that does have a copy here is treated as an upstream is. selfie commits
without asking, so you can commit offline and push later. When the copy says that the remote has
everything, there is nothing to push. If the branch has been deleted there since, the next commit
brings it back, or `git fetch --prune backup` corrects the copy sooner. The exception is
`push.default = matching`: git leaves out a branch the remote lacks, so the push fails and says so,
and the commit stays on this machine.

Asking contacts the remote, so such a push of new changes contacts it twice, and can ask for a key
or a credential twice. A line on stderr says so before it asks. If the remote cannot be reached,
nothing is committed. A `pre-push` hook runs once, for the push itself.

git cannot be asked about a branch with no commit yet, so there push commits first. When git refuses
a push after a commit was made, the commit stays on your branch, and the next `sync push` tries
again. Push also fails when `git push` succeeds without sending the current branch, as it can with
`push.default = matching` or a `remote.<name>.push` setting.

An upstream that is configured and has no copy here, because you cloned an empty repository or
removed the remote-tracking branch of a deleted one, is created by the push, which says so first.
Without an upstream to count against, push runs `git push` even with nothing to commit, and reports
no count.

Push stops at the first group it cannot stage or commit, and pushes nothing. Before anything of that
group is staged, it stops while git has a merge, rebase, cherry-pick, revert, bisect or `git am` in
progress, or when a file in the group has unresolved conflicts. It also stops when `git add` refuses
a path, such as one beyond a symlink, and leaves the index as it was. A commit that fails after
staging, for example on a signing error, leaves that group's files staged. The groups before it stay
committed locally, the message says how many there are, and the next `sync push` that gets past the
failure pushes them. A path that is on disk what the last commit has, such as an edit you staged and
then reverted, or a new file you staged and then deleted, is left out with a warning, and what is
staged stays staged. The exception is a file you staged and deleted whose name a directory in the
commit now has, or whose directory a file in the commit replaced. git cannot hold both, so staging
the commit drops yours from the index, and a warning names it first. To keep what is in it, press
Ctrl+C at a message prompt and run `git show :<path>`, which prints it.

**Files removed from git's index.** After `git rm --cached`, a file is still on disk and still in
your last commit. Push does not commit what is in it:

- When git ignores the file, push commits its removal and leaves the file on your disk. Other
  machines lose the file from their clone at their next pull. The removal of a file that no package
  owns needs `--include-ungrouped`, like any other change to one. Without the flag, push leaves it
  out with a warning, and it stays staged.
- When git does not ignore it, push leaves it out with a warning, whatever the flags, and what is
  staged stays staged. Add it to `.gitignore` to stop tracking it, or run `git add` on it to keep
  it. A file you removed with `git rm` and then wrote again looks the same to git, so it waits for
  `git add` too.

This takes nothing out of the commits you already have. When one that was never pushed holds the
file, the next push sends that commit, and what was in the file with it. To keep a secret from the
remote, rewrite that commit with git before you push. A new file that is in no commit is only
untracked once it is out of the index, so the next push lists it as added unless git ignores it.

**Git repositories inside yours.** A clone below a package, such as a plugin manager in
`tmux/plugins/tpm`, is never committed, whatever the flags: git would record an empty pointer to it,
and other machines would get an empty directory. Push names it and commits the rest. Add it to
`.gitignore`, or add it as a submodule and commit that with git. A submodule you added and have not
committed is left out and named too, checked out or not, until you run `git commit`. A submodule
already in your last commit is pushed as usual when it is at another commit. Changes to the files
inside it are its own, and neither `sync status` nor push counts them.

**Files of private entries.** An entry's `mode` protects the file on your machines and not in the
repository, so the file of a [private entry](package-files.md#private-entries) goes to the remote
like any other. Before it proposes commits, push prints a warning naming every such file it would
commit, whichever environment the entry is for. A file whose entry has no `mode` is named, in a
warning of its own, when only you can access the file or the target it is deployed to in this
environment. Git keeps no more of a file's permissions than the execute bit, so on your other
machines neither may be owner-only and push then says nothing: the `mode` key is the only thing that
travels. The file of an entry `selfie dotfiles deploy` refuses, for a misspelled key or an invalid
`mode` for example, is named too, with the reason, since the entry may have meant to be private.
Another warning names each spec that does not load, or that has an unknown key outside its dotfile
entries, when a changed file below its directory could be its. When a file holds a secret, press
Ctrl+C at any of the message prompts: nothing is committed or pushed until you have answered them
all. The prompt edits the message and asks nothing else, so an `n` typed there becomes part of it
and the commit is made. Once you have stopped the push, deploy that file with a
[`command` or `vars` entry](package-files.md#provider-sourced-and-templated-dotfiles) instead. `-y`
prints the warning and pushes.

**Signing and hooks.** A commit is signed when your git configuration sets `commit.gpgSign`, using
the same `gpg.format`, `gpg.ssh.program` and `user.signingKey` settings `git commit` reads. If
signing fails, for example because your SSH agent is locked, no commit is made and the branch does
not move. Git hooks such as `pre-commit` and `commit-msg` do **not** run for selfie's commits.

When prompting, each prompt starts with the generated message filled in: press Enter to accept it,
or edit it. A message holding a character the terminal would not show as written is shown escaped
above an empty prompt instead, and Enter keeps it as generated.

**Flags:**

| Flag                     | Effect                                                       |
| ------------------------ | ------------------------------------------------------------ |
| `--batch`                | Single commit for all packages                               |
| `--message "..."` / `-m` | Override message (only with `--batch`)                       |
| `--yes` / `-y`           | Accept all generated messages                                |
| `--include-ungrouped`    | Also commit changed files that no package owns               |
| `--push-waiting`         | Push commits already waiting even if `--message` goes unused |

### `selfie sync pull`

Fetches and fast-forward merges from the remote:

```bash
selfie sync pull
```

Refuses if there are staged changes (indicating an in-progress commit), a deletion staged with
`git rm` included. Other local changes are allowed through, unless the pull brings in a change to
the same file. Then it is refused, changes none of your files, and names the file. That covers an
unstaged edit, even one to other lines than the remote changed and even when git is set to
autostash; an untracked file; and a file your ignore rules cover, which `git merge` on its own would
replace. Move a file aside, or set an edit aside with `git stash`, then pull again and put it back.

Pull only fast-forwards. It refuses, and merges nothing, when `branch.<name>.mergeOptions` names the
`ours` or `subtree` merge strategy, because git makes a merge commit under those, and under `ours`
drops the remote's changes. A `pull.twohead` setting is ignored. If the branch still ends anywhere
but at the remote's commit, as it can when a `post-merge` hook commits, the pull fails and says
where the branch is and where it was.

After pulling, shows what changed:

```
✓ Pulled 3 commits from remote
  updated: starship, alacritty
  added: fnm
```

A spec renamed from `bat.yml` to `cat.yml` shows as `added: cat` and `removed: bat`. A package
counts as added or removed only when its spec is. A change to one of its dotfile sources shows it as
updated.

Pull also refuses, before it fetches, when the current branch has no upstream.

A branch with no commit yet, as in a clone of a repository that was empty, gets the remote's commits
from its first pull. That pull refuses, and names the file, when any local file is where one of the
remote's goes.

When the fetch finds that the upstream is no longer on the remote, the pull says so and fails.
Selfie itself never removes a branch or tag, but the fetch is git's and follows your git settings:
with `fetch.prune` or `remote.<name>.prune` on, git removes the remote-tracking branch of a deleted
one. With neither, the remote-tracking branch from an earlier fetch, such as `origin/main`, stays,
and `sync status` goes on comparing with it, as `sync push` does when it pushes there. The message
names the command that removes it:

```bash
git branch -dr origin/main
```

After that, status reports that the upstream is gone, and the next push creates it if your pushes go
there.

An earlier fetch can have left commits in that remote-tracking branch that your branch lacks. Pull
then fast-forwards to them, with the same message as a warning. If your branch has commits of its
own as well, the pull refuses as for any diverged branch. Merge or rebase before you push or remove
the remote-tracking branch then, because it can be the last name those commits have.

If dotfile source files changed, suggests redeploying:

```
⚠ Dotfile sources changed — run 'selfie dotfiles deploy' to deploy updates
```

## Typical Workflow

```bash
# On machine A: make changes, then commit and push them
selfie sync status        # See what changed
selfie sync push          # Per-package commits, pushed to the remote

# On machine B: pull and deploy
selfie sync pull          # Get latest specs
selfie dotfiles deploy              # Deploy updated dotfiles
```

## MCP Tools

The MCP server exposes three sync tools for AI assistant integration:

| Tool                 | Parameters                                                          | Notes                   |
| -------------------- | ------------------------------------------------------------------- | ----------------------- |
| `selfie_sync_status` | none                                                                | Returns structured JSON |
| `selfie_sync_push`   | `batch`, `message`, `messages`, `include_ungrouped`, `push_waiting` | Commits and pushes      |
| `selfie_sync_pull`   | none                                                                | Returns what changed    |

The `messages` parameter on `selfie_sync_push` is a map of package name to custom commit message,
allowing AI assistants to provide meaningful messages without interactive prompting. Names are
compared ignoring case, and a package the map leaves out gets its generated message.

A message the push could not use is refused before anything is committed, and the error names the
argument: `message` without `batch`, `messages` with `batch`, a blank message in either, two names
in `messages` that differ only in case, a name in it with nothing to commit, or `message` with
nothing to commit while earlier commits wait to be pushed. When commits are waiting, as after a push
that failed, the refusal for either of the last two says how many, and a call without the unused
message pushes them. When they cannot be counted, as when the remote branch is gone, both are
refused as well, and the refusal says that. With nothing to commit and nothing waiting, neither is
refused: the call succeeds with status `nothing_to_push`.

`push_waiting` is `--push-waiting`: with `message` and nothing to commit, the waiting commits are
pushed and `warnings` in the result says the message was not used. It does not apply to `messages`.

The tool prepares and commits in one call, so it lists what it committed instead of asking first:
each `sync_commit_created` row has `files`, each with its `path` and a `change` of `added`,
`modified` or `deleted`. The rows cover only the commits that this call made. `result` says whether
the push went through, and commits that an earlier call left waiting are pushed without a row. What
is left out is in [`left_out`](cli-and-mcp.md#files-a-push-leaves-out).

[Where the CLI and the MCP server differ](cli-and-mcp.md) lists the other differences.

## Two files claiming one package name

`selfie sync push` refuses to push a package directory, or a dotfiles directory inside the
repository, holding two specs that resolve to the same package name, unless the package directory
has a spec by that name, which the dotfiles copies do not replace. A name is the filename without
its extension, compared ignoring case, so all of these are one package:

- `Neovim.yml` and `neovim.yml` — the capitalization differs
- `neovim.yml` and `neovim.yaml` — the extension differs
- `Neovim.YML` and `neovim.yaml` — both differ

Rename or remove all but one before pushing. The refusal says which files collided.

Both flavors leave the package unresolvable, and the first also destroys a file: two capitalizations
of one filename cannot both survive a checkout on a case-insensitive file system, so a clone there
keeps one and discards the other with no diagnostic. Two extensions both survive. The refusals say
different things for that reason.

## Limitations

- **No merge conflict resolution** — if the remote has diverged, you need to resolve manually with
  git.
- **No multi-repo sync** — `package_directory` and `dotfiles_directory` must be in the same
  repository.
- **No network auth management** — configure SSH keys or credential helpers yourself.

## Credentials in git error messages

When a git operation fails, selfie forwards git's own stderr into the error it reports — to the
terminal, and to an AI assistant through the sync MCP tools. A remote URL can carry a credential:
`https://<token>@github.com/you/repo.git` is what `gh auth setup-git` writes, and a git that cannot
prompt for a password — which is how the MCP server runs it — names that URL in the failure. So the
user and password in it are replaced with `***` first, and the message is truncated if it is very
long:

```text
fatal: could not read Password for 'http://***@github.com': terminal prompts disabled
```

An SSH-style remote such as `git@github.com:you/repo.git` reads as `***@github.com:you/repo.git`,
because the user in one can be a token too.

[Credentials in command output](package-files.md#credentials-in-command-output) says what is
recognized and what is not. The rules are the same for every command selfie reports on.
