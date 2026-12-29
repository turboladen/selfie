# Package Files Reference

This document provides a comprehensive reference for creating and managing selfie package definition
files.

## Overview

Package files are YAML documents that define how to install and check packages across different
environments. They serve as the core configuration that tells selfie how you prefer to manage each
tool or library.

## File Structure

Package files follow this basic structure:

```yaml
name: package-name
description: (optional) Brief description of what this package provides
homepage: (optional) https://example.com
post_install_note: (optional) Note displayed after first-time install

dotfiles:
  - source: package-name/config.toml
    target: ~/.config/package-name/config.toml

environments:
  environment-name:
    install: command to install the package
    check: (optional) command to verify installation
    dependencies:
      - dependency-package-1
      - dependency-package-2
    recommends:
      - optional-companion-tool

  another-environment:
    install: different installation command
    check: verification command
```

## Required Fields

### `name`

The package name. It should agree with the file name without its extension. Both `.yml` and `.yaml`
are accepted.

selfie resolves a package from the **file name**, not from this field, so `Neovim.yml` answers to
`neovim` whatever `name:` says. `selfie spec validate` reports a disagreement between the two as a
warning and still loads the file. A command given a name no file answers to, but some spec's `name:`
does, says which file declares it and the name to use instead.

```yaml
name: ripgrep # for file ripgrep.yaml
```

A name uses only letters, digits, `-`, `_`, `.`, `@` and `+`. It may not start or end with a dot,
and may not itself end in `.yml` or `.yaml`, so `python3.11.yml`, `node@20.yml` and `g++.yml` are
packages named `python3.11`, `node@20` and `g++`. The Hangul fillers U+115F, U+1160, U+3164 and
U+FFA0 count as letters to Unicode but show as nothing, so a name may not hold them. The same rule
covers the `name:` field, which `selfie spec validate` reports, and the file name, which selfie
checks as it loads the directory. A file whose name breaks it, such as `my app.yml` or
`.hidden.yml`, is not loaded: every command that lists specs reports it as a spec that could not be
loaded (the MCP server's `kind` is `invalid_name`), and it deploys and installs nothing until it is
renamed. A package that lists it as a dependency reports that dependency as one it cannot use.
`selfie spec create` and the MCP server's `selfie_spec_create` refuse such a name rather than write
the file. A create judges the file it writes the way every later command finds the spec, by its file
name: it refuses a file name the loader would not read or one outside the package directory, looks
up the name the file name gives, and reports the created package under that name.
`selfie spec create --interactive` asks for the package name before anything else, checks that name,
and writes the spec to `<name>.yml`. A suggested answer, such as the configured environment or the
check command, is filled in ready to edit: clear the check command to leave the spec without one. A
suggestion holding a character the terminal would not show as written is shown escaped above an
empty prompt instead: Enter there keeps the configured environment, while a package name shown that
way can never be valid, so Enter asks for one again. The package name, environment and install
command cannot be left empty.

Names are compared ignoring case, so `neovim` and `Neovim` are one package: a spec stored as
`Neovim.yml` answers to either. The extension folds the same way, and does not distinguish one
package from another — `Neovim.YML`, `neovim.yml` and `neovim.yaml` all name the package `neovim`.

A directory holding two of them is reported as ambiguous rather than resolved silently, and
`selfie sync push` refuses to carry it. No command uses either file: `dotfiles deploy` and
`dotfiles drift` refuse the name when one of its files fails to parse or declares dotfiles for the
environment in use, `package installed-by --all` refuses it once and exits 1 when one of its files
fails to parse, is refused or declares the environment in use, every command naming it fails,
`package list`, `spec list` and `spec search` show each file as a refused row (`package list` exits
3 until one is removed), and the interactive pickers do not offer it.

Two capitalizations of one name are worse than two extensions, and the refusals say so. `neovim.yml`
and `neovim.yaml` both survive any checkout, and the package is merely unresolvable until one of
them is renamed. `Neovim.yml` and `neovim.yml` cannot both survive a checkout on a case-insensitive
file system: cloning that directory there keeps one file and discards the other with no diagnostic.
That makes the capitalization half a portability requirement rather than a style preference.

### `environments`

A map of environment names to their installation configurations. At least one environment must be
defined, and `spec validate`, `dotfiles deploy`, `package install`, `package check` and
`package installed-by` all refuse a package-directory spec that declares none. A standalone dotfile
spec in the dotfiles directory declares none by design — see
[And a package spec has to declare an environment at all](#and-a-package-spec-has-to-declare-an-environment-at-all).

```yaml
environments:
  macos:
    install: brew install ripgrep
    check: which rg
```

## Optional Fields

### `description`

Brief description of what the package provides.

```yaml
description: Fast text search tool that respects gitignore
```

### `homepage`

URL to the package's homepage or repository.

```yaml
homepage: https://github.com/BurntSushi/ripgrep
```

### `executables`

The programs the package installs, when their names differ from the package's:

```yaml
name: ripgrep
executables: [rg]
```

selfie looks for these programs to tell where the package was installed from. Without this key, it
looks for one named after the package. A package can list several, such as `[node, npm, npx]`; list
the ones worth checking, not every program it installs. An empty list, `[]`, says that the package
installs no program, for a package whose name is also some other tool's command.

Each entry is a file name with no folder, listed once. `selfie spec validate` reports any other as
an error.

#### Where a package was installed from

`selfie package status` and `selfie package list` show what installed each package, such as
`homebrew`, `cargo`, `bun`, `uv` or `npm`. selfie works it out from the paths of the package's
programs. It searches the folders of your login shell's `PATH`, then the folders installers usually
use, and follows each link to its file. A program in a folder selfie does not recognize shows that
folder, and a package with no program found, such as an app or a font, shows none.

A `⚠` marks a conflict:

- a program has copies from two installers;
- a program came from an installer that the environment's `install` command does not name, such as a
  `cargo` copy of a package that installs with `brew install`; or
- the package's programs came from different installers.

A copy that is part of macOS, or inside an app, counts only when there is no other. A formula that
Homebrew does not link, such as `curl`, counts beside those copies but not beside another
installer's, since it is often there only as a dependency. An `install` command that names no
package manager, such as `curl … | sh`, expects none in particular, and what an `echo` or `printf`
prints is not read as one.

`selfie package list --conflicts` lists only the packages with a conflict. It exits `0`, since a
conflict is an answer, and `3` when selfie cannot say: it could not read your login shell's `PATH`,
the search took longer than `command_timeout`, or a spec's `executables` holds something that is not
a program's name.

### `dotfiles`

A list of dotfile mappings that define files to deploy from your dotfiles repository to their target
locations. Unlike environment-specific fields, `dotfiles` is a top-level field that applies across
all environments.

Every entry has a `target` — the destination path, either `~/…` or absolute — plus one of three ways
of saying where the content comes from.

Prefer `~/` for anything under your home directory. `~/.gemrc` names the same file on every machine;
`/Users/you/.gemrc` names it on one. An absolute path is for destinations that are genuinely the
same everywhere, such as `/etc/nginx.conf`. selfie deploys as whoever runs it and never elevates, so
a target like that one needs write access you may not have.

**`sudo selfie dotfiles deploy` is not the answer, and selfie refuses it.** There is no per-entry
privilege scope, so the whole run would be written by whoever sudo switched to — including every
`~/` entry, leaving files you no longer own in your own home directory. Worse, `~` may not even mean
your home directory: expansion reads `$HOME`, and on a machine whose sudoers policy resets it, the
dotfiles land in `/root` and the run reports success. A target you cannot write stays one failed
entry, which is the smaller problem. The same refusal covers `selfie dotfiles track`. `--allow-sudo`
overrides it, for the case where you do mean every target to be written by that user.
`sudo -u alice` is refused on the same grounds, and for the same reason.

The `~user/…` form — another user's home directory — is **not** supported. selfie expands `~/` for
whoever is running it and nothing else. `selfie spec validate` reports a `~alice/.gemrc` target as
an error, and `selfie dotfiles deploy` refuses it rather than deploying it somewhere. Extra slashes
after the `~` change nothing, as in a shell: `~//.gemrc` is `~/.gemrc`.

```yaml
dotfiles:
  # 1. A repository file, copied as-is.
  - source: fnm/fish-conf.fish
    target: ~/.config/fish/conf.d/fnm.fish

  # 2. A repository file rendered as a template, with named values from commands.
  - source: rubygems/credentials.tpl
    target: ~/.gem/credentials
    vars:
      api_key: op read op://Private/rubygems/token
      corp_token: teller get GEMSERVER_TOKEN

  # 3. A command whose entire standard output is the file.
  - command: op read op://Private/ssh-key/private
    target: ~/.ssh/id_ed25519
```

- `source` — Relative path from the YAML file's parent directory (source files are colocated
  alongside their package or dotfile definition)
- `command` — A command whose stdout becomes the whole file
- `vars` — A map of names to commands, rendering `source` as a template
- `mode` — Optional. The target's permissions, as a quoted string of three or four octal digits,
  such as `"0600"`, which [every deploy sets](#the-mode-of-a-target)

Set **exactly one** of `source` or `command`. `vars` goes only with `source`: with `command` there
is no template to render, and that combination is rejected rather than ignored.

The quotes around a `mode` are required, because YAML reads an unquoted `0600` as the number six
hundred. An entry whose `mode` is unquoted, sets the setuid, setgid or sticky bit, or is anything
else than three or four octal digits is an error, and the entry is skipped rather than deployed. So
is one with `command` or `vars` whose `mode` gives the group or others anything: its content may be
a credential.

Any other key inside a dotfile entry — except an underscore-prefixed [YAML anchor](#yaml-anchors)
that is not named after one of these fields — is an error, and the entry is skipped rather than
deployed. Only `target` is required, so a misspelling would otherwise be dropped silently: writing
`var:` for `vars:` would leave a valid-looking repository-file entry and deploy the template
_unrendered_, placeholders and all, over the file it was meant to fill in. See
[Unrecognized keys](#unrecognized-keys).

Dotfiles are deployed with `selfie dotfiles deploy`. `selfie package install` writes none of them
unless you pass `--deploy-dotfiles`; see
[Deploying dotfiles after an install](#deploying-dotfiles-after-an-install).

See [Dotfile Deployment](#dotfile-deployment) below for the full workflow, and
[Provider-sourced and templated dotfiles](#provider-sourced-and-templated-dotfiles) for entries
whose content comes from a command.

#### Environment-specific dotfiles

The top-level `dotfiles` list is **shared** — it applies in every environment. When a config must
differ per machine, add a `dotfiles` list inside an `environments.<name>` block. For the active
environment, its entries are combined with the shared ones by `target`:

- an entry whose `target` matches a shared entry **overrides** it (a variant), and
- an entry with a new `target` is **added** for that environment only (present only there).

```yaml
dotfiles:
  - source: bat/config # shared: deployed in every environment
    target: ~/.config/bat/config

environments:
  macos-home:
    install: brew install bat
  macos-work:
    install: brew install bat
    dotfiles:
      - source: bat/work.config # overrides the shared bat config on work only
        target: ~/.config/bat/config
      - source: zscaler/work.conf # present only on work
        target: ~/.config/zscaler/config
```

An environment entry overrides a shared entry when the two targets name the same file once `~` is
expanded and `.` and `..` are resolved, however each is spelled: `~/.x`, `~/./.x` and `/home/you/.x`
(when your home is `/home/you`) are one target. Any other pair of entries that deploy to the same
file in one environment is an error: two shared entries, or two entries in one environment.
Deploying either would leave the other reported as drifted on every run, so `selfie dotfiles deploy`
refuses every entry in the group, writes none of them, counts each one it would have deployed as a
refusal and exits non-zero; `selfie dotfiles drift` refuses the same entries. `selfie spec validate`
reports the group as an error naming each entry. Validation compares targets without knowing your
home directory, so two shared entries `~/.x` and `/home/you/.x` pass it, while `dotfiles deploy` and
`drift` still refuse the pair.

The same holds across specs. When two specs, packages or standalone dotfiles, each deploy to one
file in the environment in use, `selfie dotfiles deploy` deploys neither: it refuses every such
entry, names every spec and entry deploying there, and exits non-zero, and `selfie dotfiles drift`
refuses the same entries. Deploying one package by name refuses its entry too, since writing it
would overwrite the other spec's file. Neither spec takes precedence; remove one of the entries. A
package selfie refuses whole takes no part, since nothing of it deploys. A spec selfie could not
read, or one of several files claiming one name, takes no part either, because its targets are
unknown: `dotfiles deploy` and `drift` still deploy and check the rest, and say which specs no
target was compared with. `selfie spec validate --all` reports such a pair as an error on each spec,
for every environment where they meet, comparing targets without your home directory as validation
always does, so a shared entry that an environment entry may override on some home takes no part.
`selfie spec validate <name>` checks the spec against the others the same way and reports its own
entries only, so a pair is an error on the spec you named. A spec selfie could not read takes no
part there either. When the spec you named has a dotfile entry in any environment it declares, the
run names each place it could not check, and why, and warns about a dotfiles directory that is not
there; a spec with no dotfile entry cannot share a target and hears neither. None of that changes
the result for the spec you named. `selfie sync push` refuses a push that changes one of the pair,
and lets through one that changes neither.

`selfie spec validate` reports each override as an informational note, which never fails validation
or `selfie sync push`. A shared and an environment entry that are one file only for a particular
home, such as `~/.x` and `/home/you/.x`, get a note naming that home, when that home is `/root` or a
directory directly in `/Users`, `/home` or `/var/home`. A pair implying any other home, such as
`/usr/local/bin/tool` and `~/bin/tool`, gets no note; `dotfiles deploy` still overrides correctly on
a machine where the two are one file. One that meets only after a `..` climbs out of home and back
in, such as `~/../you/.x`, is not reported.

There is intentionally no way to _exclude_ a shared entry from a single environment: a config that
is not universal belongs in the relevant `environments.<name>.dotfiles` lists rather than the shared
list. Per-machine differences that a single portable file can express — `~`-relative paths, runtime
evaluation like `$(brew --prefix)`, or git's native `includeIf` for identity — are preferable to a
variant.

### `post_install_note`

An optional message displayed to the user after a fresh install. Use this for important setup steps
that can't be automated, like adding shell integrations or restarting services.

```yaml
post_install_note: |
  Add this to your shell profile to activate fnm:
    eval "$(fnm env --use-on-cd)"
```

The note is only shown on first-time installs, not on subsequent runs where the check command
already passes.

## Environment Configuration

Each environment must have an `install` command. Everything else is optional: a `check` command, an
`installed_by` command, `dependencies`, `recommends`, and `dotfiles`.

An environment accepts only `install`, `check`, `installed_by`, `dependencies`, `recommends` and
`dotfiles`. `selfie spec validate` reports any other key and names the environment it is in, so a
misspelled optional key such as `audt:` is caught rather than ignored.

`selfie dotfiles deploy` refuses a package with such a key in the environment being deployed, rather
than deploying from it. An `_dotfiles:` there would otherwise leave that environment's list empty,
so the shared entry would deploy over the file the environment meant to override. A key in an
environment the run does not deploy is left alone. The commands that rewrite a package file —
`selfie dotfiles track` when it adds the file to an existing package, and the MCP
`selfie_spec_update`, `selfie_spec_update_batch` and `selfie_dotfiles_track` tools — refuse for the
same reason: the key is not modeled, so rewriting from the struct would delete it silently. The same
refusal covers a key at the file's top level, where a rewrite would take every entry under it.

The commands that only read a package say what selfie would refuse instead of reading the file
anyway. A command about the current environment asks what `selfie dotfiles deploy` asks here: an
unrecognized key at the top level or in this environment, or a package spec that declares no
environment at all. A command that shows every environment refuses a file with an unrecognized key
in any of them, or a package spec that declares no environment at all, since a deploy refuses that
one in every environment.

- `selfie package list` lists such a package as refused, with the reason, and exits `3`
  ([ADR 0010](adr/0010-a-package-selfie-could-not-answer-for-makes-the-run-found.md));
  `selfie spec list` lists it the same way and exits `0`. With `--all-environments` they show every
  environment and take the second rule.
- `selfie spec search` shows every environment, so it takes the second rule, and lists a refused
  package when its file name matches.
- `selfie dotfiles list` shows every environment, so it takes the second rule too: such a package is
  a refused row, with the reason, in place of its entries, and the listing exits `3` like
  `selfie package list`, as it does for a file that does not parse, while still listing every entry
  it could read. An invalid entry inside a spec it can read is shown as a row and leaves the exit at
  `0`. A standalone dotfile spec declares no environment by design and is listed.
- `selfie package status` fails on a package a deploy would refuse and exits `1`. It reports a
  dependency a deploy would refuse as unknown, with the reason, and exits `3`
  ([ADR 0010](adr/0010-a-package-selfie-could-not-answer-for-makes-the-run-found.md)).
- `selfie spec info` describes a package a deploy would refuse but shows the reason in place of its
  environments and dotfiles, and exits `0`. When a deploy would refuse the package only in another
  environment, it shows everything, marks that environment's dotfile entries as refused, and adds a
  line naming the reason.
- `selfie spec remove` reports a package it will not read as one that may depend on the package
  being removed, and counts it as a dependent when its file names that package.

`selfie spec edit` refuses the same way. A file that will not parse is not an absent package, and
treating it as one offered to create a template over the file the user opened the editor to repair.

A file with unrecognized keys at more than one level is refused once, naming every one, so it is
fixed in one pass. The top level comes first, then each environment in name order, then a top level
selfie could not read back, whose parse failure ends the message. A rewrite names dotfile entries
first, ahead of all of these. A command about the current environment names only that environment.
The MCP tools' `refused[].kind` is the first reason's kind, and `reason` names them all.

`selfie spec create` and the MCP server's `selfie_spec_create` check a new spec as
`selfie spec validate` checks it, before writing it. The check against other specs for a shared
target finds nothing for the specs they write, which have no dotfile entries; a spec created through
the library with an entry another spec deploys is refused. A spec with an error, such as no
environment at all, is not written: the run exits 1 and lists every issue on stderr (the MCP result
carries them under `issues`). A spec with only warnings, such as a command that does not parse as
POSIX sh or a blank install command such as the template's `# TODO`, is written, and the warnings
are listed on stderr; the run still exits 0. Configuring only environments other than the current
one is a notice: `spec validate` shows it, and it neither changes the exit code nor stops
`sync push`. An install command given to the MCP tools `selfie_spec_create` or `selfie_spec_update`
is refused when it is blank, since it would put a command that runs nothing where one was meant.

The MCP tools `selfie_spec_update` and `selfie_spec_update_batch` validate the whole updated spec
the same way. An error on a field the update wrote writes nothing and returns every issue under
`issues`, and so does an error the save would refuse whatever the update wrote, such as an unknown
key in the file. An error on any other field was already in the spec and does not stop the update.
The updated spec is compared with the other specs as `selfie spec validate` compares it. An update
that brings in a shared target is refused, even though it wrote no dotfile entry: giving a spec with
no environment its first one, or removing the environment where an unknown key had
`selfie dotfiles deploy` refuse the spec, puts the spec's shared entries back in play. A shared
target the spec already had is reported and does not stop the update. When the spec has a dotfile
entry, each spec the comparison could not read comes back as a warning. Every other issue, warnings,
notices, and such an error, comes back as a `validation_result` entry in the result's `data`, sent
before the spec is saved. `selfie_spec_update_batch` puts that entry under `validation_result` in
the matching `results` entry, which has no such key when there is nothing to report. It puts the
update's warnings, such as a spec the comparison could not read, under `warnings`, as the same
`warning` and `spec_skipped` rows `selfie_spec_update` returns, and an entry with none has no such
key. The entry's `outcome` is the spec's own, as `selfie_spec_validate` scores it; the result's
`outcome` says how the update went.

A package directory that does not exist yet holds no names, so it does not stop
`selfie spec create`, `selfie dotfiles track --name` or the MCP tools that check a new name: the
first spec saved there creates it. Something other than a directory at that path, such as a regular
file or a symlink to nothing, is refused, because the directory cannot be created through it.

Creating a package refuses too when a file is already at that path and selfie cannot read it. Only a
name with no file behind it is a create; anything else — a file that will not parse, one selfie
refused to open, two files claiming the same name — is left as it is, and no second file is created
beside it to claim the same name. When the one file claiming a name could not be loaded, the refusal
names it and says to fix or remove it, or to choose a different name. `selfie dotfiles track --name`
and the MCP tools that check a new name say the same, for a file in `packages/` or `dotfiles/`.

`selfie spec create` and `selfie spec edit` also refuse when the path is already taken, which is not
the same question as whether the name is. Names are compared ignoring case and extension, so an
existing `Neovim.yml` or `neovim.yaml` answers to `neovim` and the name check finds it. What that
check cannot see is a path the file system matches and selfie's names do not: on macOS, a file or
directory whose name spells the same letters in a different Unicode normalization, such as a
decomposed `é`, or something created after the name check. So selfie asks the file system about the
path as well, and declines: the path is already taken by something selfie did not find under that
name, and selfie will not write over it. A symlink at the path counts as taken whether or not it
points anywhere. Something that appears at the path after that check, while selfie is writing the
spec, is left as it is, and the command fails saying so; run it again to see what is there.

A second file can still claim the name while selfie writes the new spec, such as a `tool.yaml` that
a `git pull` brings in beside the `tool.yml` being created. Once the spec is written, selfie looks
once more in the same directory. When another file claims the name, the command fails, says which
file it wrote, and names every file that claims the name. It removes none of them, so rename or
remove all but one. `selfie spec edit`, when it creates the spec, then opens no editor.
`selfie dotfiles track --name` does the same and keeps its copy too, because either spec may use it.

The rewriting commands also refuse a file selfie could not read back, even though no key is known to
be wrong with it, and so does a deploy — a rewrite would delete whatever the file carries that
selfie does not model, and a deploy would write content the unread key may have changed. What
differs is the cost of the refusal: a declined write costs a retry, while a declined deploy leaves
the machine without the file until the spec is corrected.

They also refuse to save a file that changed after selfie read it, such as one an editor saved, a
`git pull` updated, or another selfie run rewrote while the command was running, and a file that was
removed in that time. Nothing is written over the change: the command fails, exits 1 and names the
file. Running it again reads the file as it is now: it makes the change to what the file holds, or
says why it cannot, for one that was removed. selfie tells a change by the file's content, so a save
that left the bytes as they were does not count as one. It looks at the file once more after writing
the new content and immediately before putting it in place. A change made between that look and the
rename may still be replaced, and that includes another selfie run saving the same spec at the same
instant. `selfie_spec_update_batch` saves its specs one at a time, in order, so the specs before a
refused one are already saved; run the refused ones again.

`selfie spec remove` and the MCP `selfie_spec_remove` refuse the same way: they delete the spec only
if it still holds what selfie read. The CLI compares with the file as it loaded it, before listing
what depends on it and asking for confirmation, so an edit saved while the question waits is kept,
and the command fails and names the file; run it again to be asked about the file as it is now. A
spec that is a symlink is compared by what it points at, and only the link is removed. A second file
claiming the same name, such as a `tool.yaml` beside `tool.yml`, appearing while the question waits
makes the name ambiguous, and the removal refuses rather than delete one of the two. If another file
has taken the name instead, such as a `tool.yaml` that replaced `tool.yml`, the removal refuses and
names it. The packages listed as depending on it are those found when the question was asked; one
that comes to depend on it while the question waits is not listed. The list of dotfiles the spec
deployed, which you may want to delete by hand, is shown only once the spec is gone. A change made
in the instant between the last look and the deletion may still be deleted.

`selfie spec edit` is not among them, because it does not rewrite. It opens an existing file exactly
as written, so anchors, comments and key order survive editing, and a file carrying a key selfie
would refuse to write can still be opened to fix it. Only a package that does not exist yet is
written before the editor opens.

The rewriting commands named above write the file back from selfie's own model of it, and that model
holds no comments and no anchors, and keeps the order of only one thing, the environments. A rewrite
that succeeds therefore drops every comment and replaces every anchor reference with the value it
expanded to. It writes the top-level keys, and the keys inside each environment and each dotfile
entry, in selfie's own order. The environments stay in the order the file gives them, except that
environments brought in through a merge key (`<<:`) are written after the ones the mapping spells
out, where they then stay. A top-level key beginning with `_`, which selfie allows as an anchor
definition, is dropped the same way unless its name shadows a real field, in which case the rewrite
is refused. `selfie spec create` writes only a file that does not exist yet, so nothing is lost
there.

Keys beginning with `_` are treated as YAML anchor definitions and allowed, unless the rest of the
name matches a real field — `_check:` cannot be told apart from a misspelling of `check:` and is
refused.

### `install`

Command(s) to install the package. Can be a single command or multi-line script.

**Single command:**

```yaml
install: brew install ripgrep
```

**Multi-line script:**

```yaml
install: |
  curl -Lo ripgrep.tar.gz https://github.com/BurntSushi/ripgrep/releases/download/13.0.0/ripgrep-13.0.0-x86_64-unknown-linux-musl.tar.gz \
    && tar xzf ripgrep.tar.gz \
    && sudo cp ripgrep-13.0.0-x86_64-unknown-linux-musl/rg /usr/local/bin/
```

A blank command counts as no command at all: one with nothing in it but whitespace, invisible
characters such as a zero-width space, or a comment. `install: ""` is one, and so is the `# TODO`
placeholder `selfie spec create` writes. A package whose install is blank can be installed only by
already being installed: `selfie package install` runs its check, and refuses it unless the check
says it is installed. A blank `check` or `installed_by` behaves as a missing one does when a command
runs, and `selfie spec validate` adds a note about it.

`selfie package install` decides this for the package and every dependency before it installs
anything, and refuses one that cannot be installed, naming it and the package that requires it. A
dependency with no entry for the current environment is refused the same way. A recommend that
cannot be installed is reported as a failed recommend, and none of its dependencies are installed.
`selfie spec validate` reports a blank install as a warning for the current environment and as a
note for another, and a blank check or installed-by command as a note, since leaving one out is
valid. A command that is only a comment is blank in any shell's syntax, since every shell selfie
runs commands through reads `#` as a comment.

> **Working Directory**: All install, check and installed-by commands automatically run in the
> package directory (where the `.yaml` file is located). This means you can use relative paths like
> `./scripts/install.sh` without needing to manually change directories.

**Multi-step with error handling (recommended):**

```yaml
install: |
  set -e
  echo "Downloading Node.js..."
  curl -fsSL https://deb.nodesource.com/setup_20.x | sudo -E bash -
  echo "Installing Node.js..."
  sudo apt-get install -y nodejs
  echo "Verifying installation..."
  node --version
```

> **Important:** For multi-line scripts, consider adding `set -e` at the beginning to ensure the
> script exits immediately if any command fails. This prevents subsequent commands from running
> after a failure, which is critical for package installation integrity. Selfie will warn you if it
> detects multi-line commands without error handling to help you write safer installation scripts.
> fish has no equivalent: there `set -e` prints an error and the script carries on. If your login
> shell is fish, give the script to bash, which works under every login shell:

```yaml
install: |
  /bin/bash -c 'set -e
    brew install fnm
    mkdir -p "$HOME/.config/fish/completions"
    fnm completions --shell fish > "$HOME/.config/fish/completions/fnm.fish"'
```

The script sits between single quotes, so write each single quote inside it as `'\''`. fish also
reads `\\` between single quotes as one backslash, so under fish write `\\\\` where the script needs
`\\`.

### `check`

Optional command to verify the package is installed correctly. Should exit with code 0 if installed,
non-zero if not. If not given, executing the `check` command will always behave as if the package is
not yet installed.

Any non-zero exit means "not installed", including the two codes a POSIX shell or fish reserves for
a command it could not run: 127 when a command in the check was not found, and 126 when it could not
be executed. csh and tcsh exit 1 for a missing command, so under them no diagnosis is shown.
`package list`, `package check`, `package status` and `package install` say which, as in
`Not installed (command not found, exit code 127)`. That is the expected answer for a check such as
`~/.local/bin/jq --version` before the tool is installed, and a sign of a misspelled check
otherwise.

`selfie package install` runs the check again right after a successful install command, in the same
session, to confirm the install took. If the check still says the package is not installed, the
install fails (exit `1`), and no package that depends on it is installed. So the check has to pass
as soon as the install command returns. If the check then gives no answer, because it timed out or
its result could not be read, the install is reported as unconfirmed and exits `3`. A check that
could not start at all fails the install.

**Simple binary check:**

```yaml
check: which rg
```

**Version verification:**

```yaml
check: node --version | grep -q "v20"
```

**Complex verification:**

```yaml
check: |
  which docker && \
    docker --version && \
    docker info > /dev/null 2>&1
```

**Service status check:**

```yaml
check: systemctl is-active --quiet docker
```

A service-state check like this one can fail right after the install, before the service has
started, and so fail the install. Where that can happen, check the installed binary instead, as in
`check: command -v docker`.

### `installed_by`

Optional command that reports how the package was installed, so that you can find a tool installed
by the wrong package manager, or by two of them. `selfie package installed-by <name>` runs it, and
`selfie package installed-by --all` runs every `installed_by` command for the current environment.

```yaml
environments:
  macos:
    install: brew install ripgrep
    installed_by: |
      brew list ripgrep >/dev/null 2>&1 && echo homebrew
      test -x ~/.cargo/bin/rg && echo cargo
      true
    dependencies:
      - homebrew
```

Each line the command prints on stdout is the name of one installer. Blank lines are ignored. selfie
expects an installer to be the package's own name or one of the `dependencies` listed for that
environment, ignoring case. Any other installer is a conflict, even when it is the only one. The
example is clean when it prints `homebrew`, and a conflict when it prints `cargo`. Without the
`homebrew` dependency, `homebrew` would be a conflict too.

| The command                              | Result        | Exit code |
| ---------------------------------------- | ------------- | --------- |
| prints only expected installers          | clean         | `0`       |
| prints an installer that is not expected | conflict      | `3`       |
| prints nothing and exits 0               | not installed | `3`       |
| exits non-zero, whatever it printed      | failed        | `1`       |

The final `true` makes the command exit 0 when the package is missing. Without it, a check that
finds nothing exits non-zero, which reports a failure instead of "not installed".

With no `installed_by` command, `selfie package installed-by <name>` fails, and `--all` skips the
package.

### `dependencies`

List of other selfie packages that must be installed before this package.

```yaml
dependencies:
  - node
  - python
  - homebrew
```

Dependencies are installed in the order listed, and selfie will recursively install their
dependencies first.

### `recommends`

Optional list of packages to install as soft dependencies. Unlike `dependencies`, a recommend
failure does **not** prevent the parent package from succeeding.

```yaml
recommends:
  - node # Useful companion, but fnm works without it
  - yarn # Nice to have alongside
```

**Key differences from `dependencies`:**

| Behavior         | `dependencies` | `recommends`      |
| ---------------- | -------------- | ----------------- |
| Install order    | Before parent  | After parent      |
| Failure handling | Parent fails   | Warning only      |
| Depth            | Recursive      | One level only    |
| Skip flag        | —              | `--no-recommends` |

Recommends are installed by default. To skip them:

```bash
selfie package install fnm --no-recommends
```

Recommends are only one level deep — a recommended package's own recommends are not followed. This
keeps installation predictable and avoids deep recursive recommend chains.

Recommends install after the parent, one at a time, in the order listed.

`selfie package install --all` does not follow recommends. A recommended package that is not
installed is installed as a package of its own, if it has an entry for the environment and a check
command.

A package that settled earlier in the same run, under the parent or an earlier recommend, is not
checked or installed again. selfie prints one line naming it and saying how it settled, such as
`dep: installed earlier in this run`, and reports its outcome once, under the first of the parent
and its recommends, in the order listed, that settled it. A package that failed to install is not
remembered: the next recommend that needs it tries it again.

Pressing Ctrl+C while recommends install ends the run as canceled, and selfie names every recommend
it did not try: one it had not started, or one stopped before installing the next of its packages. A
recommend whose own command the Ctrl+C interrupted is reported as failed.

### Checking the dependency graph

`selfie spec validate` resolves a package spec as `selfie package install` would, in every
environment the spec declares, not only the current one; `--all` resolves every package spec. It
reports these as errors in the current environment, because install refuses each one there:

- a circular dependency, including one that runs through `recommends`, such as `fish` recommending
  `fish-fisher` while `fish-fisher` depends on `fish`;
- a dependency with no spec in the package directory;
- a dependency, direct or indirect, that cannot be installed in that environment, such as one with
  no entry for it.

A recommend that install would skip is a warning in the current environment: one with no spec, or
one that cannot be installed there.

In any other environment, each of these is a note, which does not change the exit code. Each issue
names its environment and has the category `dependency`.

Each environment is resolved on its own, and resolving one stops at its first circular dependency or
dependency with no spec. That is then the only dependency issue reported for that environment, so
one run may not list every environment a missing spec affects. Validate again after fixing it.

`selfie sync push` does not resolve dependencies, so none of these stops a push.

## Command Execution

### Working Directory

All install, check and installed-by commands automatically run in the **package directory** (where
the `.yaml` file is located). This means you can use relative paths to reference scripts,
configuration files, or other resources without needing to manually change directories.

If selfie cannot enter the package directory, because it is missing, is not a directory, or is not
searchable, the command fails before any of it runs, and the error names the directory. A directory
you can enter but not list still runs the command, as it would after a `cd`.

The command runs through your login shell, so a shell startup file that changes directory moves it
before it runs; see [Working directory and output handling](#working-directory-and-output-handling).

**Example with relative paths:**

```yaml
environments:
  macos:
    install: |
      set -e

      # These paths are relative to the package directory
      source ./scripts/common.sh
      ./scripts/macos_install.sh
    check: ./scripts/check.sh

  ubuntu:
    install: ./scripts/ubuntu_install.sh
    check: ./scripts/check.sh
```

**Directory structure:**

```
package-directory/
├── my-package.yaml        # Package definition
├── other-package.yaml     # Other packages
└── scripts/               # Scripts directory
    ├── common.sh          # Shared utilities
    ├── macos_install.sh   # macOS installation
    ├── ubuntu_install.sh  # Ubuntu installation
    └── check.sh           # Verification script
```

### Error Handling

For multi-line scripts, consider adding proper error handling to ensure scripts exit immediately if
any command fails:

```yaml
install: |
  set -e  # Exit on first error
  echo "Installing package..."
  command1
  command2
  echo "Installation complete"
```

If your login shell is fish, wrap the script in `/bin/bash -c 'set -e ...'`, as
[`install`](#install) shows.

### Commands that ask for a password

A command can ask a question through the terminal, as `sudo` does for a password or `mas` does for
an Apple ID. selfie runs every command with a terminal of its own, apart from the one a dotfile
`command:` source runs. A question the command writes there, and then waits on with the line
unfinished, is asked on your terminal with the spinner paused, and what you type goes back to the
command. What you type is not shown, except for a yes-or-no confirmation such as `[y/N]`. A control
character typed or pasted into the answer, or one that reorders text, is dropped and never reaches
the command. Backspace, Ctrl+U and Ctrl+W correct the answer before it is sent. An answer that is
not shown ends at the first line break, and anything already typed or pasted after that is
discarded. Ctrl+C at the question cancels the run.

- The command's stdin is still closed, and its stdout and stderr are still captured, so a program
  that checks whether they are terminals sees what it always did. Only what it writes to `/dev/tty`
  reaches you.
- When selfie has no terminal to ask on, such as in a pipe or a CI job, or when it is driven through
  the MCP server, the command is ended and the run fails naming the question. The MCP server's
  result then has `kind: "input_required"` and `run_in_terminal`, the `selfie package install`
  command for you to run where you can type. It has `--no-recommends` when the install was asked to
  skip the recommended packages, was one of every package, or stopped at a recommended package,
  whose own recommends it does not install. It has `--deploy-dotfiles` when it was asked to deploy
  dotfiles. A check that asks while selfie checks every package is reported as giving no answer,
  with no command.
- The command's shell is a session leader on that terminal, so when it exits the kernel hangs up its
  background jobs. A job that has to outlive the command ignores SIGHUP, for example with `nohup`.

### Command Output

**Your commands' output is shown to whoever is running selfie. Write them as if everything they
print will be read.**

- **`install` output is shown as the command runs**, on stderr, both its stdout and its stderr. On a
  terminal the latest line appears beside the spinner; with `--verbose` every line is printed. When
  the command fails, its last output is printed with the error. With `--verbose`, which already
  printed every line, the error does not repeat them, unless some of the output failed to reach
  selfie. When selfie is driven through its MCP server rather than the terminal, a successful
  install's output is not sent to the AI assistant at all. An install that exits non-zero, or whose
  check then says it is not installed, carries the first and last 1000 bytes of each stream in its
  result, as described below, and so does one that is stopped by its timeout, for what it had
  printed by then.
- **`check` output is displayed** when you run `selfie package check`, so that a check reporting
  "not installed" can tell you why: a passing check's output on stdout with its result, a failing
  check's error output on stderr. `--verbose` adds the full result card.

This is deliberate: watching an install run and reading a check's explanation are the point. But it
means **a command that prints a credential prints it to the terminal, and can send it to a connected
MCP client**: in the bounded output of an install that fails, in the names an installed-by command
prints or its bounded error output, in a failing dotfile command's bounded error output, and in the
text of a prompt a command shows when it asks for input. If a command needs a token, pass it through
the environment or have the command read it directly — do not `echo` it.

Failure reports are narrower. When a command exits non-zero, what selfie reports about the failure
itself is the command and its exit code — and its standard error, cut to 2000 bytes of what the
command wrote. A failing install's report also carries its standard output, cut the same way, for an
MCP client that was shown none of it while it ran; the terminal does not repeat it. A failing check,
`command` or `vars` dotfile entry, or `installed_by` command never repeats its standard output, and
the same limit applies to its standard error and to the message a failing `installed_by` command
produces.

The cut keeps **both ends** — the first 1000 bytes and the last 1000 — and replaces the middle with
a marker naming how much went:

```text
… (3200 bytes elided) …
```

Both ends, because a failing command usually explains itself on its last line. A `brew install` that
prints pages of `==> Downloading` progress and then one `Error:` line keeps that `Error:` line;
cutting only the first 2000 bytes would have kept the progress and dropped the reason. The head is
worth keeping too, since it is where a command says what it was attempting.

Output that is valid UTF-8 is cut between characters, so no character is split. Output that is not
valid UTF-8 is cut on byte boundaries and then decoded, so the head can end mid-character and the
tail can begin mid-character. An install stopped by its timeout is cut after its output is decoded,
so its cuts always fall between characters, whatever it printed. Output only slightly over the limit
is passed through whole, since eliding it would cost more in marker text than it saved.

The 2000 counts what the command wrote, once URL credentials are
[redacted](#credentials-in-command-output), not the length of the message you read: invalid UTF-8 is
replaced character by character, so binary output can render longer than the bytes it came from. An
install stopped by its timeout is the exception: its 2000 counts the decoded text, so output that is
not valid UTF-8 keeps fewer of the command's own bytes.

What `selfie package check` shows of a check's output, with or without `--verbose`, is cut the same
way: stdout and stderr each to 2000 bytes, keeping both ends.

A failure that names the command itself, such as a check that timed out, cuts a command longer than
2000 bytes the same way, inside the command, so the words around it stay whole. A failure that also
names a working directory selfie could not enter gives the command, the directory and the reason a
share each of the 2000 bytes. One short enough to fit its share is kept whole and leaves the rest to
the others; one that is cut keeps the same number of bytes at each end, and adds the marker naming
how many went. A cut directory is shown as text, since it no longer names a file. A directory whose
name is not valid UTF-8 is measured as it is shown, each such byte as the three-byte `U+FFFD`, and
is cut between characters, so an end can keep a byte or two less than its half of the share. A check
that could not run splits the bound the same way: the program that would not start, the command and
the reason when the shell could not be started, and the command and the reason when an I/O error
stopped it or its output could not be read.

Where that standard error travels depends on which report carries it. A check failure shows it in
the terminal only — the value an MCP client receives names the command and its exit code and stops
there. An install that fails, is stopped by its timeout, or whose check then says it is not
installed sends its bounded standard output and standard error to a connected MCP client too. An
`installed_by` error is different: its message reaches a connected MCP client as well, which is why
the same limit applies to it. Anything else you see about a failed command reached you through one
of the channels above, as it ran.

#### Credentials in command output

A command that fails while contacting a remote often names its URL, and a URL can carry a
credential. So before selfie shows a command's output, it removes escape sequences and control
characters, and then replaces two things with `***`:

- **In a URL**, whatever stands between the `://` and the last `@` before the next `/`, `?` or `#`.
  When no `@` stands there, and what does is not a plain host or `host:digits`, it is the last `@`
  of the word, since a password can hold those characters.
- **In a `user@host:path`**, the user, which goes back to the delimiter before it, such as a `=`, a
  `,` or a quote. A `/` or a `:` in it makes the text something else, and nothing is replaced.

The user name goes too, since a personal access token is usually the _username_:

```text
fatal: could not read Password for 'https://***@github.com': terminal prompts disabled
```

This covers an install's output as the terminal shows it, what a failed install, `check`,
`installed_by` or dotfile command reports, a passing check's output, the names an `installed_by`
command prints, a question a command asks on its terminal, and
[git's own errors](sync.md#credentials-in-git-error-messages) — in the terminal and through the MCP
server. It does not cover **what a `command` or `vars` dotfile entry prints to standard output**.
That is the file's content, and it is deployed byte for byte.

A [conflict's diff](#conflict-detection) that the MCP server returns hides more: whatever stands
before an `@` in a word, back to the start of the word, a `://`, or a `=` or `,` in a path. A
dotfile's lines go to an assistant there, and one such as `proxy = alice:<password>@proxy.corp:8080`
holds a credential in neither shape. An email address and a `package@version` lose their start too.

| Text                                             | In a command's output               | In a dotfile diff                   |
| ------------------------------------------------ | ----------------------------------- | ----------------------------------- |
| `https://user:tok@host/x`                        | `https://***@host/x`                | `https://***@host/x`                |
| `https://tok@host/pkg@latest`                    | `https://***@host/pkg@latest`       | `https://***@host/pkg@latest`       |
| `git+https://tok@host`                           | `git+https://***@host`              | `git+https://***@host`              |
| `https://user:p@ss@host`                         | `https://***@host`                  | `https://***@host`                  |
| `https://user:pa/ss@host`                        | `https://***@host`                  | `https://***@host`                  |
| `https://user:pa?ss@host`                        | `https://***@host`                  | `https://***@host`                  |
| `https://user:pa#ss@host`                        | `https://***@host`                  | `https://***@host`                  |
| `ssh://user:#tok@host/`                          | `ssh://***@host/`                   | `ssh://***@host/`                   |
| `https://user:p@ss/tok@host`                     | `https://***@ss/tok@host`           | `https://***@ss/tok@host`           |
| `https://a.example/x,https://tok@b`              | `https://a.example/x,https://***@b` | `https://a.example/x,https://***@b` |
| `git@github.com:o/r.git`                         | `***@github.com:o/r.git`            | `***@github.com:o/r.git`            |
| `tok@[::1]:o/r.git`                              | `***@[::1]:o/r.git`                 | `***@[::1]:o/r.git`                 |
| `x=tok@host:y`                                   | `x=***@host:y`                      | `***@host:y`                        |
| `https://a.example/?next=tok@b:y`                | `https://a.example/?next=***@b:y`   | `https://a.example/?next=***@b:y`   |
| `note@example.com:12`                            | `***@example.com:12`                | `***@example.com:12`                |
| `pkg@latest:x`                                   | `***@latest:x`                      | `***@latest:x`                      |
| `image@sha256:<digest>`                          | `***@sha256:<digest>`               | `***@sha256:<digest>`               |
| `user:tok@host`                                  | unchanged                           | `***@host`                          |
| `tok@host`                                       | unchanged                           | `***@host`                          |
| `tok@host/path`                                  | unchanged                           | `***@host/path`                     |
| `insteadOf=tok@github.com:`                      | unchanged                           | `***@github.com:`                   |
| `https://host:8080/a@b`                          | unchanged                           | unchanged                           |
| `https://a.example?u=me@b`                       | unchanged                           | `https://***@b`                     |
| `https://host/pkg@latest/x`                      | unchanged                           | unchanged                           |
| `https://a.example/tok@b/x`                      | unchanged                           | unchanged                           |
| `dir=/Users/me/GoogleDrive-me@example.com/notes` | unchanged                           | unchanged                           |
| `{"path":"/h/u@x/.a"}`                           | unchanged                           | unchanged                           |
| `a/h/u@x:12`                                     | unchanged                           | unchanged                           |
| `github.com/x/y@latest`                          | unchanged                           | unchanged                           |
| `node_modules/@scope/pkg`                        | unchanged                           | unchanged                           |
| `user@example.com`                               | unchanged                           | `***@example.com`                   |
| `python@3.14`                                    | unchanged                           | `***@3.14`                          |
| `npm:python@3.14`                                | unchanged                           | `***@3.14`                          |
| `image:tag@sha256:<digest>`                      | unchanged                           | `***@sha256:<digest>`               |

**In a command's output it covers these two shapes, not credentials in general.** A bare token, a
`name:secret@host` or a `token@host` with no `://` before it, an `Authorization` header, a
`?access_token=…` parameter and a secret in a URL's path are not replaced. Nor is what follows an
unescaped `/`, `?` or `#` in a password when an `@` or what reads as a host and port stands before
it, as in `https://user:12/<rest>@host`, or a password that holds a space. In the other direction, a
few harmless texts have one of the shapes and are hidden, as the table shows.

While output is still arriving, the last word is left out as long as it may turn out to hold a
credential. A short word shows.

In a word longer than 8 KiB, the part after a `://` or around an `@` whose end selfie has yet to
read reads as `***`. A user that is longer than 8 KiB itself shows its start.

The command itself is still named as your package file spells it.

Treat selfie's error output as safer than the command's own, not as a guarantee.

If a dotfile's content is itself a secret, use a `command` or `vars` dotfile entry rather than an
install command — selfie treats those as secret-bearing and never puts their content in a message, a
log line, or an error. See
[Provider-sourced and templated dotfiles](#provider-sourced-and-templated-dotfiles).

## Advanced Features

### Environment Variables

You can use environment variables in your commands:

```yaml
install: |
  set -e

  export VERSION=${TERRAFORM_VERSION:-1.6.0}
  wget https://releases.hashicorp.com/terraform/${VERSION}/terraform_${VERSION}_linux_amd64.zip
  unzip terraform_${VERSION}_linux_amd64.zip
  sudo mv terraform /usr/local/bin/
```

### Conditional Logic

Use shell conditionals for platform-specific behavior within an environment:

```yaml
install: |
  if [[ "$OSTYPE" == "darwin"* ]]; then
    brew install postgresql
  else
    sudo apt-get install postgresql-client
  fi
```

### User-specific Installation

Install tools in user space rather than system-wide:

```yaml
install: |
  mkdir -p ~/.local/bin \
    && curl -Lo ~/.local/bin/jq https://github.com/stedolan/jq/releases/download/jq-1.6/jq-linux64 \
    && chmod +x ~/.local/bin/jq
check: ~/.local/bin/jq --version
```

### Post-installation Setup

Perform additional configuration after installation:

```yaml
install: |
  set -e
  brew install docker

  # Start Docker Desktop
  open /Applications/Docker.app

  # Wait for Docker to start
  while ! docker info > /dev/null 2>&1; do
    echo "Waiting for Docker to start..."
    sleep 5
  done

  echo "Docker is ready!"
```

## Dotfile Deployment

Packages can declare dotfiles that should be deployed to specific locations on your system. This is
useful for shell integrations, editor configs, tool settings, and anything that lives outside the
package directory.

### How It Works

1. **Define** dotfile mappings in your package YAML (the `dotfiles` field)
2. **Store** source files alongside the YAML definition (in a subdirectory named after the package)
3. **Deploy** with `selfie dotfiles deploy`

### Directory Structure

Source files are colocated with their YAML definitions. Package dotfiles live under `packages/`, and
standalone dotfiles (not tied to any package) live under `dotfiles/`:

```
~/.selfie/
├── packages/              # Package definitions (package_directory)
│   ├── fnm.yaml
│   ├── fnm/               # Source files for fnm package
│   │   ├── fish-conf.fish
│   │   └── zsh-conf.zsh
│   ├── starship.yaml
│   └── starship/          # Source files for starship package
│       └── starship.toml
└── dotfiles/              # Standalone dotfile definitions (dotfiles_directory)
    ├── dprint.yaml
    └── dprint/            # Source files for standalone dprint dotfile
        └── dprint.jsonc
```

### Example Package with Dotfiles

```yaml
name: starship
description: Cross-shell prompt
homepage: https://starship.rs

post_install_note: |
  Restart your shell or source your profile to activate starship.

dotfiles:
  - source: starship/starship.toml
    target: ~/.config/starship.toml

environments:
  macos:
    install: brew install starship
    check: which starship
    recommends:
      - nerd-fonts
```

### Deploying Dotfiles

```bash
# Deploy all dotfiles from all packages
selfie dotfiles deploy

# Deploy dotfiles for a specific package only. The name is matched against package
# file names, ignoring case; a name matching no package is an error.
selfie dotfiles deploy starship

# Preview what would change without writing files
selfie dotfiles deploy --dry-run

# Overwrite even if target was modified locally
selfie dotfiles deploy --yes
```

Each file `selfie dotfiles deploy` writes gets a `deployed` row naming its source and target,
followed by the summary count. When the write replaced content, the row is followed by a line naming
the copy kept (see [What an overwrite keeps](#what-an-overwrite-keeps)). A conflict you accept at
the prompt prints its `conflict` row and then the `deployed` row.

A file that is already up to date is only counted. `selfie -v dotfiles deploy` lists each one in an
`up to date` row on stderr. The exception is a file whose content was up to date and whose
permissions selfie changed: its row shows at every verbosity.

Under `--dry-run` each file that would be written gets a `would deploy` row. A dry run does not run
the commands behind a secret-bearing entry, so it shows that entry as `unverified`, or as
`would deploy` when a symlink is at the target, which a real run always replaces.

### Deploying Dotfiles After an Install

`--deploy-dotfiles` installs packages and then deploys their dotfiles:

```bash
# One package, with its dependencies and recommends
selfie package install starship --deploy-dotfiles

# Every package in the environment, such as on a new machine
selfie package install --all --deploy-dotfiles

# Show what both would do
selfie package install --all --dry-run --deploy-dotfiles
```

The run deploys the dotfiles of every package it installed or found already installed. For one
package, that is the package, its dependencies and its recommends. With `--all`, it is every package
whose check says it is installed, including those that were installed before the run. Standalone
dotfiles belong to no package and are not deployed.

The install reports what it reports without the flag, and the deploy starts once it has ended. A
package's files deploy after those of the packages it depends on. Pressing Ctrl+C while packages
install deploys nothing. Pressing it during the deploy leaves the packages installed and their
result on screen, and the run exits `130`. Otherwise the exit code is the worse of the two.

When an install fails, the packages that did install still get their files, and selfie names those
it left out that have dotfiles in this environment. With `--all`, a package with no check command,
or whose check gave no answer, is left out too, since selfie cannot tell whether it is installed.
Each comes with a command to run: for a package that is not installed, the same install again, and
otherwise `selfie dotfiles deploy <name>`. When no package is installed at the end, selfie says that
no dotfiles were deployed.

Each target is handled as `selfie dotfiles deploy` handles it without `--yes`. A conflict is asked
about, one file at a time; with no terminal to ask on, it is left as it is and the run still exits
`0`, naming for each package with such a conflict the `selfie dotfiles deploy <name>` that settles
it. A refused or failed entry makes the run exit `1`. Under `sudo` the run is
[refused](configuration.md#running-under-sudo) before anything installs.

### Conflict Detection

Selfie tracks checksums of deployed files. If you modify a deployed file locally _and_ the source
file changes, selfie detects this as a conflict and shows the difference, with the target on the `-`
side and the repository file on the `+` side. When both changed to the same content, as after you
copy an edit into the repository by hand, there is nothing to resolve: the file is up to date, and
the deploy records what it now holds. A conflict looks like this:

```
ℹ Packages: ~/.selfie/packages
conflict      starship/starship.toml → ~/.config/starship.toml
  --- ~/.config/starship.toml
  +++ starship/starship.toml
  ──────────────────────────────────────────────────────────────────────
  @@ -1 +1 @@
  -format = "$all"
  +format = "$directory$git_branch$character"
  ──────────────────────────────────────────────────────────────────────
? How should this conflict be resolved? ›
❯ Skip (keep target as-is)
  Accept (overwrite target; anything it would destroy is copied aside first)
```

The prompt appears only in a terminal; a run without one skips the conflict, reports it, and ends by
saying what would settle it: `--yes` for a repository file; a terminal for a
[private entry](#private-entries), which `--yes` never overwrites.

Without `--yes`, conflicts are reported but the target file is left untouched. With `--dry-run` they
are reported the same way, diff included, and you are not asked to resolve them: nothing would be
written either way.

When the entry is [private](#private-entries), its files may hold a credential, so the conflict
shows how many lines each side has instead of the diff:

```
conflict      npm/npmrc → ~/.npmrc
  target exists and differs from the repository file

  repository file : 1 line
  current target  : 2 lines
  (content hidden, since the entry's mode makes it private)
  pass --show-private-diffs to show the diff
```

`selfie dotfiles deploy --show-private-diffs`, with or without `--dry-run`, shows such a diff like
any other. At a prompt you can also pick "Show the hidden diff, then choose", which asks once more
before printing it, and is offered only when stdout is a terminal too. Either way the content stays
in your scrollback and in any recording of the session.

The MCP server's `selfie_dotfiles_deploy` returns the same line counts and the reason for such a
conflict, and has no parameter that returns the diff. Its `auto_accept`, like `--yes`, leaves such a
conflict alone; to accept it, run `selfie dotfiles deploy <name>` in a terminal. For any other
conflict it returns the diff, with [whatever stands before an `@`](#credentials-in-command-output)
in a URL or an address shown as `***`, control characters shown as escapes such as `\u{1b}`, and the
middle of a long diff cut out.

A repository-file target that selfie cannot read is not a conflict, and it is not empty. That
includes a target behind a parent directory selfie is not allowed to search, or below a symlink
loop: selfie cannot tell what is there, so it does not write there. selfie refuses the entry with a
warning naming the target and the read error, shows no diff, and writes nothing; `--yes` does not
lift that, and `selfie dotfiles drift` reports the same warning, counts the entry as refused, and
exits `1` rather than calling the target changed. A target below a regular file, where nothing can
be written, is refused the same way, before anything is written, with a warning naming the file in
the way; drift refuses it too rather than calling it untracked. Make the target readable, or point
the entry elsewhere, and deploy again. A secret-bearing entry refuses an unreadable target the same
way, [before running its commands](#deploy-behavior-and-permissions).

### Orphaned targets

When you change an entry's `target`, remove an entry, or remove a package, the file selfie last
deployed there stays on disk and nothing manages it any more. selfie calls such a file _orphaned_.
It never deletes or changes one: the file may still be something you want. `selfie dotfiles deploy`,
`selfie dotfiles deploy <name>` and `selfie dotfiles drift`, with or without a name, report each
orphaned file that is still there:

```
⚠   Orphaned ~/.config/old.toml: deployed from myapp/config.toml by package 'myapp', and no entry deploys to it now. selfie leaves it in place; check whether you still need it
```

The summary counts them as `N orphaned`. An orphan is neither drift nor a refusal.
`selfie dotfiles deploy` still exits `0` over one, since it was asked to deploy, and
`selfie dotfiles drift` exits `3`, since finding one is what it was asked to do (see
[Exit codes](../README.md#exit-codes)). The warning repeats on every run until you delete the file
or point an entry at it again.

A target counts as orphaned when no entry of any package deploys to it in the current environment,
whether or not that entry could deploy this time. A target only another environment deploys to is
therefore reported after you switch environments. A target that another package still deploys to is
not an orphan, and neither is the same file reached under another spelling: through a symlinked
directory, or by a change of case alone on a case-insensitive volume.

`selfie dotfiles deploy <name>` and `selfie dotfiles drift <name>` report only the targets their own
package last deployed. A record naming no package, as a state file from an earlier version of selfie
holds, is reported by both commands without a name and never with one. When a package's spec is
gone, its name is unknown, so only a run without a name reports its files. A deploy names the
package on a record whose target exactly one package deploys to, which an orphan's never is: it
fills in a missing name and replaces the name of a package that no longer deploys there.
`selfie dotfiles deploy <name>` does this only for its own package's targets. An older version of
selfie that rewrites the state file drops every record's package; the next deploy names it again
only where exactly one package deploys to the target. The warning names the source, directory and
package the target was last deployed or found in sync from. A deploy that finds the target in sync
after its spec moves between the package and dotfiles directories, or is renamed, updates all three,
while a dry run and `selfie dotfiles drift` leave them as they were.

Once the file is gone, `selfie dotfiles deploy` drops selfie's record of it and says nothing. A dry
run and `selfie dotfiles drift` change nothing, and a run that stops part way drops nothing. A
target selfie cannot check, or one below a symlink whose destination is missing, as when the link
points into a volume that is not mounted, counts as still there. So does a target below a regular
file, where nothing can be: its warning repeats until the file in the way is gone. A target on a
volume reached by its own path, such as `/Volumes/Backup/app.conf`, looks gone while the volume is
unmounted, so a deploy run then drops its record and the file is not reported once the volume is
back. Dropping a record by mistake would cost little anyway: without one, a target whose content
differs from its source is a conflict, never overwritten.

selfie does not judge orphans at all when it cannot see every entry, and says so once, naming the
reason, whenever some record is in question. That happens when a spec could not be loaded, several
spec files claim a name selfie would deploy from, a dotfiles/ spec is unused because packages/ has a
spec by the same name, a package is refused whole, a dotfiles directory cannot be read, a configured
`dotfiles_directory` is missing, or a `~` target cannot be resolved for want of a home directory. It
also happens when no package deploys anything in the current environment, which is what a mistyped
`package_directory` looks like. `selfie dotfiles drift` exits `3` when it could not judge a record,
since part of what it was asked went unanswered, except when it checks every spec and no package
deploys anything here: then there was nothing to judge, and it exits `0`. With a name, it exits `3`
there too, since it found the spec and could not judge a target last deployed from it.

### How targets are written

Every target, repository-file or secret, is written to a temporary file beside it and renamed into
place, so a reader sees either the old file or the complete new one, and an interrupted
`selfie dotfiles deploy` leaves the old file intact. What an interruption can leave behind is the
temporary file itself, a `.selfie-*` name beside the target holding whatever had been written so far
(readable only by you when it holds a secret); nothing sweeps those up.

A target whose entry has a [`mode`](#the-mode-of-a-target) gets that mode. Without one, a
repository-file target keeps its permission bits across the rewrite. A new one is created the way an
ordinary write would create it, plus the source file's execute bits, so an executable script in the
repository deploys as an executable; your umask applies to both. Only a newly created target takes
them: an existing target keeps its own mode; to make one executable, `chmod` it in place or name a
`mode`. A track carries the target's execute bits into a new copy in the same way, except that the
copy for a private entry is [owner-only](#the-mode-a-track-writes).

The directory, not the file, decides whether a name can be replaced: a read-only target (mode
`0444`) is replaced like any other once selfie decides to write it, and a write to a target inside a
directory you cannot write to fails with a permission error even when the file itself is writable.
In a directory with the sticky bit set, such as a shared drop directory, a target owned by someone
else fails the same way, because replacing a name there requires owning the file.

Because the target is replaced rather than rewritten, any other hard link to it keeps the old
content, and the new file does not carry over the old one's extended attributes, ACLs, or ownership:
a target owned by another user, or given another group, comes back owned by you. A dotfile kept as a
hard link into another directory stops being one on the first deploy that writes it.

A target that was not there when selfie looked is created without replacing anything. If a file
appears there before selfie's write lands, an app writing its first config for example, selfie
leaves it in place and writes nothing to that target in this run: a file with different content is
reported as a conflict, with a warning, even under `--yes` or a resolver that accepts; one that
already matches is in sync, except that a secret-bearing one that is not owner-only, and whose entry
has no `mode`, is left with a warning, for the next run to tighten; a symlink at a secret-bearing
target is replaced as any is, unless a fifo, socket or device node is behind it, which is refused.
The next `selfie dotfiles deploy` treats it as any other existing target. On a volume that supports
neither an exclusive rename nor, on Linux, hard links, or in a sandbox that refuses the exclusive
rename, selfie looks once more just before an ordinary rename, which narrows the window rather than
closing it.

### The mode of a target

Give an entry a `mode` and `selfie dotfiles deploy` sets it on the target on **every** run, past
your umask:

```yaml
dotfiles:
  - source: ssh/config
    target: ~/.ssh/config
    mode: "0600"
```

A target that is already in sync gets its mode too. When a deploy had to change the mode, a line
under the entry's row says so:

```
up to date    ssh/config → ~/.ssh/config
              changed mode of ~/.ssh/config from 0644 to 0600
```

A dry run says `would change mode of …` and changes nothing.

A target left in place as a [conflict](#conflict-detection) may hold something you locked down, so a
deploy takes permissions away from it but gives it none:

- the permissions the entry's `mode` does not give are removed at once, under `--yes` and through
  the MCP server as well, so `"0600"` on a target at `0644` is set in full;
- the ones it would add wait. A deploy says so, and drift goes on reporting the difference.

With `"0700"` on a target at `0644`, both happen:

```
conflict      bin/backup → ~/bin/backup
              changed mode of ~/bin/backup from 0644 to 0600
              mode of ~/bin/backup stays at 0600 until the conflict is resolved, then becomes 0700
```

The same happens to the target of an entry with `command` or `vars` when its commands fail, or are
not run because an earlier one failed: a locked password manager does not leave a target at `0644`
that should be `0600`. A dry run does not run those commands, so it says which permissions apply
removes in any case, and which wait until the content is settled.

Accepting the repository's content sets the mode with it. Keeping the target's content keeps the
mode too, until the two agree. The prompt says what your answer does to the mode.

`selfie dotfiles drift` reports a target whose mode is not the one its entry names, whether or not
the content differs too:

```
drifted       ssh/config → ~/.ssh/config  mode is 0644, not 0600
```

For an entry with `command` or `vars`, whose content drift does not compare, that row is about the
mode alone.

A deploy reads a target before it sets its mode, so a mode that takes your own read access away,
such as `0200`, makes the next deploy refuse the target as unreadable. `selfie spec validate` warns
about such a mode, or gives a note for an entry this environment does not deploy, because only
another environment has it or an entry of this one overrides it. A mode a deploy may not change, as
for a file another user owns, counts the entry as failed.

The `mode` also decides whether the target is executable, whatever the repository file's own execute
bit, which Git does record, says. While the two disagree, `selfie spec validate` and every
`selfie dotfiles deploy` warn, since one of them is probably a mistake. For an entry this
environment does not deploy, `spec validate` gives a note instead and `selfie dotfiles deploy` says
nothing:

```
The repository file 'bin/backup' is executable, but its entry's mode 0600 makes the target not executable. The mode is used.
```

selfie reads the bit from the file in your working copy. To settle it, change the mode or `chmod`
the repository file.

An entry without a `mode` whose repository file only you can access gets a warning from
`selfie spec validate`, since selfie does not carry that protection to the target.
`selfie dotfiles deploy` gives it too, except when the target is owner-only itself, or when your
umask closes a new one to others. `spec validate` gives a note instead when your umask does that,
and for an entry this environment does not deploy:

```
Only you can access the repository file 'netrc/netrc', but its entry has no mode, so your umask decides whether others can access a new target. To keep others out of the target, give the entry mode: "0600".
```

An entry without a `mode` is written as described [above](#how-targets-are-written): a deploy does
not look after its mode, and drift compares its content only.

### Private entries

selfie takes the content of a **private** entry for a possible credential. An entry is private when:

- its `mode` gives the group and others nothing: `"0600"`, `"0700"`, `"0400"` and the like; or
- it has no `mode`, and its target or its repository file gives them nothing on this machine.

An entry whose `mode` gives the group or others anything, such as `"0644"`, is not private, whatever
the files on disk are. For a private entry:

- a conflict shows how many lines each side has instead of the diff, in the terminal unless you pass
  `--show-private-diffs`, and always through the MCP server;
- `--yes`, and the MCP server's `auto_accept`, leave its conflict alone, so that only you, in a
  terminal, can accept one;
- `selfie sync status` and `selfie sync push` warn when its repository file is about to be pushed,
  and say what makes it private. They also take the file of an entry `selfie dotfiles deploy`
  refuses for private, whether for an invalid `mode`, a misspelled key or any other fault in the
  entry.

An entry with `command` or `vars` is always private, and stricter still: see
[What is shown, and what is not](#what-is-shown-and-what-is-not).

**Do not rely on the files on disk alone. Git keeps no more of a file's permissions than the execute
bit, so the `mode` key is the only thing that travels to your other machines.** There, the clone and
any new target get the permissions your umask gives, usually readable by everyone. Even on this
machine, a pull or a checkout that changes the repository file resets its permissions, and only an
owner-only target still protects the entry. Once neither file is owner-only, the entry is not
private:

- a conflict prints the diff, credentials included, and the MCP server returns it to the assistant;
- `--yes` and `auto_accept` overwrite the target;
- a push sends the file with no warning.

If a file holds something others should not read, give its entry `mode: "0600"`. That includes an
entry you turn from a template into a plain file by deleting its `vars`, whose target still holds
the old values until the next deploy. If your umask is `077`, every file you create is owner-only,
so every entry without a `mode` is private; give an entry `mode: "0644"` to see its diffs and have
`--yes` accept them. That also lets others on the machine read the target.

A private entry is still stored in your repository as plain text, and a push still sends it. To keep
a secret out of the repository, [take it from a command](#provider-sourced-and-templated-dotfiles).

### What an overwrite keeps

[Writing a target](#how-targets-are-written) replaces it, so what it held is gone once the write
lands. Before selfie overwrites a target whose content differs from what it is about to write, it
copies that content to `<state_directory>/backups/`, and the deploy names the copy:

```
deployed      starship/starship.toml → ~/.config/starship.toml
              previous content copied to ~/.local/state/selfie/backups/starship.toml-3f9a1c…/20260920T143005.117Z-8b2e41
```

The directory is named after the target's file name and a checksum of its full path, so two targets
with the same file name never share one. The copy is named for the moment it was made, so a listing
sorts oldest first, and the trailing characters keep two copies made in the same millisecond apart.

What the copy holds is what the write is about to destroy, read immediately before it — not what a
conflict prompt showed you. Those differ if you edit the target while the prompt is open, and it is
the newer bytes that would otherwise be lost. If the target stops being readable in that window,
selfie refuses the entry and leaves it alone rather than overwriting content it cannot copy first.

That covers an accepted conflict — at the prompt, with `--yes`, or through the MCP server — and it
covers the quieter case as well: when a repository file changes and you have not touched the target,
selfie refreshes it with no prompt at all, and the copy is the only record of what was there.

An edit saved after that read, while selfie is writing, is in no copy, so selfie does not overwrite
it, not even with `--yes`. The write swaps its file in, compares what it swapped out, and puts that
back if it differs. The target keeps the edit, the entry is reported as a conflict with a warning
that the target changed while selfie was writing it, and the next deploy asks about it. The copy
already made stays as well, and holds what the target held before the edit. A target that was
removed in that moment is not created again: the entry counts as failed, and the next deploy creates
it. A program that already had the old file open and writes into it after the swap is not seen, and
on a volume that cannot swap files selfie only looks once more just before an ordinary rename.

Two things are **not** copied because there is nothing to keep: a target that did not exist, and a
target that already holds what is being written.

A [provider-sourced or templated entry](#no-deploy-state-and-what-follows-from-it) is not copied for
a different reason. There _is_ something to keep — the credential the target already held — and
selfie deliberately refuses to keep it, because a plaintext copy of a credential on disk is worse
than the checksum it already declines to store.

**The copy of a file selfie did not have on record is kept for good.** The first time an entry
overwrites a file you already had, the copy's name ends in `.original`, and no later overwrite
removes it. The same goes for any later overwrite of a target the deploy state has no entry for, as
after that state is lost. Content that already has such a copy is not copied again, and the deploy
names the one it has.

**One other copy survives per target.** An overwrite keeps its copy first and removes the previous
one only once the write has landed, so the surviving copy always holds the content the most recent
_successful_ overwrite displaced. An overwrite that fails, or that leaves an edited target alone,
leaves both copies in place rather than consuming the older one, which may be the only record of
content the target no longer holds; the next successful overwrite reduces them to one again. A
target that two entries deploy to in the same run is copied once, before the first write, and both
lines name that one copy.

Copies are keyed by target path, so retargeting an entry leaves the old target's directory and its
copy behind for good — nothing prunes a path selfie is no longer asked to deploy to. Over a long
life the directory holds copies for every target _ever_ deployed, not only for those currently
deployed.

If selfie cannot write the copy it **does not overwrite** the target rather than proceeding without
it. The target is left exactly as it was, the entry counts as failed ("Failed to keep a copy of …"),
and the run exits `1`. The message names the path to fix and says how: give your user write and
search access to a directory, remount a read-only file system, move something out of the way, or
free space. To keep copies elsewhere instead, point `state_directory` (or `--state-directory`) at a
writable directory. Then deploy again.

Recovering is a `cp` — nothing reads these files and no command manages them:

```bash
ls ~/.local/state/selfie/backups/            # find the directory for your target
dir=~/.local/state/selfie/backups/<directory>
cp "$dir/$(ls -t "$dir" | head -1)" ~/.config/starship.toml
```

`ls -t | head -1` takes the newest, which is what the target held when the last overwrite began,
unless that content already had an `.original` copy; the deploy names the right one either way. For
the file you had before selfie, take the one ending in `.original` instead.

Deleting a copy by hand is safe, and there is no retention setting: beyond replacing the most recent
one, selfie prunes nothing. See [`state_directory`](configuration.md#state_directory) for what that
directory discloses and where not to put it.

### Symlinked targets

This section covers repository-file entries — a `source` with no `vars`. Provider-sourced and
templated entries never write through a link either. Their link is replaced rather than refused,
except when a fifo, socket or device node sits behind it, which refuses before any command runs; and
a link selfie sees at either of its two checks is not read through. See
[Deploy behavior and permissions](#deploy-behavior-and-permissions).

selfie deploys by copying, so a symlink at a target is not a supported setup. When one is there,
`selfie dotfiles deploy` **refuses and skips that entry** with a warning naming the target and where
the link points. The link and the file it points at are both left exactly as they were, and a
dangling link's destination is not created. `selfie dotfiles deploy --dry-run` reports the same
refusal rather than previewing a deploy that would not happen.

```
⚠ Skipping 'git/gitconfig': /home/you/.gitconfig: target is a symlink to '/home/you/Sync/gitconfig' and selfie will not write through it
```

Writing through the link would send the content somewhere other than the path you configured —
possibly somewhere chosen by whoever created the link. Replacing the link instead would discard it
on the first deploy after any edit to the repository file, which is not selfie's to decide.

The refusal applies to every symlinked target, **including one whose contents already match** and
one selfie deployed before you replaced it with a link. selfie does not read the target to find out:
reading through the link would compare a file you never asked selfie to manage, and no answer could
change the outcome, since selfie will not write through the link either way. A refusal counts as
one, so [the run exits non-zero](../README.md#a-refusal-is-not-a-success) on every run while the
link is there. `--yes` does not lift the refusal, and neither does answering an interactive conflict
prompt — in fact you will not be asked, since a refused entry is settled before the prompt.

**No deployment is recorded for a symlinked target** that selfie has not deployed before. One it did
deploy keeps its record, since removing it would claim selfie never deployed there, which is false.
Either way the entry stays refused until the link is dealt with.

To put a target under selfie's management, replace the symlink with a regular file
(`rm ~/.gitconfig` before the next `selfie dotfiles deploy`, which then writes it), or point the
entry's `target` at the path the link points to.

A symlinked **parent directory** is still followed for these entries. Only the final component is
checked. A secret-bearing entry is refused when following one leads
[into your repository](#a-credential-is-never-written-into-the-repository).

### Fifo, socket and device targets

A target that is a named pipe (fifo), a socket, or a device node is refused rather than written to,
by `selfie dotfiles deploy`, `selfie dotfiles drift` and `selfie dotfiles track` alike:

```
⚠ Skipping 'myapp/config.toml': /home/you/.config/myapp/config.toml: target resolves to a named pipe (fifo) and selfie will not write to it
```

For a repository-file entry, a symlink pointing at one of these is refused as a
[symlinked target](#symlinked-targets): the link is what you would replace. For a secret-bearing
entry, whose link is otherwise replaced, it is refused as what the link resolves to — the message
says _resolves to_ for that reason. `selfie dotfiles drift` counts every such target as refused,
because it did not compare it, so a drift check that meets one exits non-zero. A **directory** at
the target is not in this group, and is refused as what it is — "a directory is at the target
'<path>', and a file cannot replace a directory" — by `selfie dotfiles deploy`,
`selfie dotfiles drift` and `selfie dotfiles track`. For a secret-bearing entry it is refused before
any command runs, since nothing should be fetched for a target that cannot receive it.
Provider-sourced and templated entries refuse these targets too, and so does the deploy-state file:
selfie renames nothing over a pipe, socket or device that is there when it checks.

#### `selfie dotfiles track` refuses a symlinked target

Tracking a symlinked target **fails** rather than recording it:

```
✗ /home/you/.gitconfig: target is a symlink to '/home/you/Sync/gitconfig' and selfie will not write through it. Replace the symlink with a regular file, or track the path it points to.
```

The refusal is deliberate, and it is stricter than a warning would be, because there is no
configuration in which tracking a symlinked target does what you asked. `selfie dotfiles deploy`
will refuse to write through it, so the entry would be either permanently inert or permanently
broken.

Tracking reads the target to copy it into your dotfiles repository, and reading a symlink follows
it. Accepting one would therefore copy the contents of **the file the link points at** — which you
did not name, and which `selfie sync push` would then commit to your remote — and record a
deployment that never happened. Refusing before any of that is the point.

A dangling link is refused the same way, and is reported as a symlink rather than as a missing file.

#### `selfie dotfiles drift` reports the symlink refusal

`drift` refuses a symlinked target exactly where `dotfiles deploy` does, which is everywhere, using
the same wording:

```
⚠ Skipping 'myapp/config.toml': /home/you/.gitconfig: target is a symlink to '/home/you/Sync/gitconfig' and selfie will not write through it
```

It prints no drift line for the entry. A drift type would have to come from reading through the
link, which compares the link's destination rather than the target. Instead the entry is counted as
refused and left out of the total it checked, so the summary never claims a file it did not compare,
and the check [exits non-zero](../README.md#a-refusal-is-not-a-success) until the link is dealt
with. [Symlinked targets](#symlinked-targets) explains what clears it.

`selfie sync status` carries the same refusal forward among the warnings it relays and counts it as
a refusal that left dotfiles unchecked.

### Files in your repository

The same two hazards exist on the other side of the copy, in the repository selfie reads from.

A source that is a named pipe (fifo), a socket, or a device node is refused wherever selfie would
read it — `selfie dotfiles deploy`, `selfie dotfiles drift`, `selfie spec validate`, and the
template behind a [`vars:` entry](#provider-sourced-and-templated-dotfiles):

```
⚠ Skipping 'myapp/config.toml': the repository file is a named pipe (fifo) and selfie will not read it. Replace it with a regular file.
```

Git cannot store these, so a clone will not produce one — a local `mkfifo` or a restored backup can.

A symlink at a path selfie is about to write **into** your repository is also refused, which covers
`selfie dotfiles track` and `selfie spec create`/`update`/`edit`:

```
✗ Cannot write the tracked copy at '/home/you/dotfiles/gitconfig/gitconfig': it is a symlink to '/tmp/elsewhere'. Remove it, or track under a different name.
```

This holds wherever selfie writes a file itself. Git sync and the post-save formatter run through
separate tools and are not covered.

#### A source has to be UTF-8 text

selfie reads a `source` file as UTF-8 text, and the template behind a
[`vars:` entry](#provider-sourced-and-templated-dotfiles) the same way. A font, an image or any
other binary file is refused by `selfie dotfiles deploy` and `selfie dotfiles drift`, which both
exit non-zero and count the entry as refused:

```
⚠ Cannot read source '/home/you/.selfie/packages/myfont/MyFont.otf': IO error: stream did not contain valid UTF-8
```

`selfie spec validate` does not check a source's encoding, so it reports such a spec as valid.

`selfie dotfiles track` refuses a target that is not UTF-8 text, because `selfie dotfiles deploy`
could not read the copy back. Nothing is copied and no spec is written:

```
✗ Cannot read target file: it is not UTF-8 text (invalid utf-8 sequence of 1 bytes from index 7)
```

To deploy a binary file, use a whole-file `command` that prints it. selfie writes a command's output
byte for byte, and the command runs in the package file's directory, so the path is the one a
`source` would name:

```yaml
dotfiles:
  - command: cat myfont/MyFont.otf
    target: ~/Library/Fonts/MyFont.otf
```

selfie handles that entry as it handles every
[provider-sourced one](#provider-sourced-and-templated-dotfiles): the target is created readable
only by its owner, an overwrite keeps no copy of what was there, no deploy state is recorded, and
`selfie dotfiles drift` reports the entry as not verifiable.

### When a spec will not parse

A command that names one spec prints the lines around the failure, with a caret under the column the
parser stopped at:

```
✗ Parse error in package `creds`: unclosed bracket '{'
  /home/you/.selfie/packages/creds.yml:5:15
  3 |   - command: op read op://vault/private/token
  4 |     target: ~/.npmrc
  5 | environments: {oops
    |               ^
```

That window is a span of lines, so it shows whatever the neighboring lines hold — including a
`command:` naming a credential store, or a `vars:` value. That is deliberate: the file is your own,
the terminal is yours, and you are being sent to open it. **The same failure reported by the MCP
server carries the reason, the line and the column and none of the file's text**, because a tool
answer travels further than your terminal does.

`selfie_spec_validate_all`, `selfie_dotfiles_deploy`, `selfie_dotfiles_list`,
`selfie_dotfiles_drift`, `selfie_package_installed_by_all` and `selfie_spec_remove` report each spec
file they could not load as a `spec_skipped` row, whose `level` is `error` for a file selfie would
use and `warning` for a dotfiles spec whose name a package spec claims. `selfie_spec_list` and
`selfie_package_list` return no such row: they list the file in their summary's `invalid_packages`,
which has no `level`.

Commands that enumerate specs keep one line per file — a window for each would bury the list they
exist to print. `selfie spec validate --all` names the broken file in its results, with the line and
column; `selfie spec validate <name>` shows you the lines around it.

### Package files that are not regular files

The hazards above are about your dotfiles repository. Selfie refuses a package file that is a named
pipe (fifo), a socket, or a device node in the same way:

```
⚠ Invalid: /home/you/.selfie/packages/ghost.yml — the package file is a named pipe (fifo), not a regular file. Replace it with a regular file or remove it from the package directory.
```

Commands that enumerate specs continue with the rest and name the file they skipped:

- `selfie spec list`
- `selfie spec search`
- `selfie package list`
- `selfie spec validate --all`
- `selfie package installed-by --all`
- `selfie dotfiles list`
- `selfie dotfiles deploy`
- `selfie dotfiles drift`
- `selfie sync status`
- `selfie dotfiles track`
- `selfie spec create --interactive`, when it offers the dependency picker

A command that names that one spec fails instead, because the file it was asked about is the file it
cannot read — `selfie spec info ghost`, `selfie package check ghost`, `selfie package status ghost`.

`selfie spec remove ghost` is in that second group, so it will not delete the file. Use `rm`.

### Provider-sourced and templated dotfiles

Where a config file holds a credential, the value can come from a command run at deploy time instead
of being stored in the repository. selfie implements no secret storage of its own — it runs whatever
command you configure, the same way it delegates install and check.

#### A worked template

`packages/rubygems/credentials.tpl`, committed to the repository, contains names and never values:

```
---
:rubygems_api_key: {{ api_key }}
https://gems.internal.corp: Bearer {{ corp_token }}
```

`packages/rubygems.yml`:

```yaml
name: rubygems
environments:
  macos-home:
    install: brew install ruby
dotfiles:
  - source: rubygems/credentials.tpl
    target: ~/.gem/credentials
    vars:
      api_key: op read op://Private/rubygems/token
      corp_token: teller get GEMSERVER_TOKEN
```

The template names values, not stores. Two different tools contribute to one file here, which a
single vendor's own inject command cannot express. Switching to `pass`, `vault`, or `sops` means
changing the right-hand sides; the template is untouched. Because `vars` can appear in an
`environments.<name>.dotfiles` block, the same template can be fed by 1Password on one machine and
something else on another.

#### Substitution rules

- `{{ name }}` is replaced only when `name` is declared in `vars`. Whitespace inside the braces is
  optional.
- Names match `[A-Za-z_][A-Za-z0-9_]*`. A name that does not — `not-a-name`, say — makes the whole
  entry undeployable, because its placeholder could only ever be copied out verbatim.
  `selfie dotfiles deploy` skips the entry **before running any of its commands**, so no credential
  is fetched for a value that could not be used.
- Any other placeholder-like text is left exactly as written, so a file that legitimately contains
  brace syntax passes through unchanged and no escape mechanism is needed.
- Every declared name must appear at least once in the template; an unused name is a validation
  error. This is what catches misspellings — a typo in the template leaves that placeholder literal,
  and the correctly-spelled declared name is then unused.
- Substitution is **single-pass**. A value containing `{{ … }}` is not rescanned.
- There are no conditionals, loops, includes, or expressions. This is substitution, not a templating
  language.

#### Values are substituted verbatim

selfie does not escape a value for the target file's format. A value containing characters
significant to that format can produce a malformed file, and selfie will not detect it.

A value containing a line break is more than a correctness problem: because it is spliced in raw, it
can add structure rather than merely corrupt it — in a credentials file, an extra entry naming a
host you did not configure. Such a value produces a warning naming the binding and is then
substituted as given, since refusing outright would break legitimate multi-line values like private
keys.

#### Working directory and output handling

Both `vars` commands and a whole-file `command` run with their working directory set to the package
file's parent directory — the same base that `source` paths resolve against. They run through a
shell, so pipes, redirection, and `$(…)` are available.

That shell is your **login shell**. It is the same shell `selfie package install`, `check` and
`installed-by` use, and the same one the MCP server uses, so a command written in fish or zsh syntax
behaves identically however you invoke it. Selfie picks the invocation by the file name of `SHELL`:

| `SHELL`                                          | Commands run as     | `vars` and a whole-file `command` run as |
| ------------------------------------------------ | ------------------- | ---------------------------------------- |
| `csh` or `tcsh`                                  | `/bin/sh -l -c`     | `/bin/sh -l -c`                          |
| `nu`                                             | `$SHELL --login -c` | `/bin/sh -l -c`                          |
| unset or empty                                   | `/bin/sh -l -c`     | `/bin/sh -l -c`                          |
| any other shell, such as `bash`, `zsh` or `fish` | `$SHELL -l -c`      | `$SHELL -l -c`                           |

csh and tcsh refuse `-l` alongside `-c`, and selfie captures a command's output with a POSIX sh or
fish script that nu cannot run, which is why those shells are replaced. When selfie replaces your
shell it warns once, the first time a command it affects runs. Because the login profile is sourced,
anything your profile _sets_ rather than exports — `SSH_AUTH_SOCK`, `OP_*` variables, PATH additions
— is available to a provider command.

**Only what your command itself writes to stdout becomes the file's content.** The shell's own
output does not: selfie hands the shell a stdout of `/dev/null` and captures the command's on a
separate descriptor, so a banner from `.zprofile`, a version manager's notice, a background job your
profile started, and anything your profile prints as the shell exits are all discarded rather than
deployed. This holds whether the profile writes before your command, while it is running, or after
it finishes.

Three cases remain, and they are not covered:

- If your **command** installs its own `EXIT` trap (or, under `fish`, exits outright), selfie loses
  the marker it uses to find the end of the output, and whatever the shell prints after the command
  is appended to the content. selfie cannot tell those bytes from the command's, so it deploys them
  and warns that it could not establish where the output ended.
- **A startup file that redirects file descriptor 8 receives your content.** That is the descriptor
  the content travels on. If your `.zprofile` or `.bashrc` does `exec 8>somewhere`, that file gets
  the credential and selfie's own capture comes up empty, so the deploy fails and nothing is
  deployed. 8 is chosen to be one nothing much wants — not 3 or 4, the conventional first free
  descriptors, and not 9, which `flock` uses — but if you have taken it, take it back. This is a
  known limit, not a defended boundary: a startup file you did not write can read the deployed
  credential anyway. A startup file that redirects stdout, as `exec >somewhere` does, receives none
  of the content.
- **stderr is not separated at all.** A profile writing to stderr is mixed with the command's, which
  selfie forwards (truncated) only when the command fails.

Keep login-shell output on stderr or guard it on the shell being interactive if you want a quiet
run. The deployed file is correct either way.

Your command is passed through unchanged, and on every shell but `fish` it is the last thing the
shell is given, so a trailing comment or line continuation is harmless. Under `fish` the command is
run inside a block, so a command whose last line ends in a backslash is refused outright with
`Missing end to balance this begin` rather than deploying anything.

On every shell but `fish`, your command cannot write to the descriptor its own output travels on:
selfie closes it before the command runs. Under `fish` it stays open, but inside the block that
descriptor **is** the command's stdout, so writing to it is writing to stdout — there is nothing
there a command could not already reach.

A command that `cd`s, or a profile that does, still changes the working directory the command ends
up in. The same holds for install, check and installed-by commands: they start in the package
directory, and a shell startup file that `cd`s (a login profile, fish's `config.fish`, zsh's
`.zshenv`, or a file named by `BASH_ENV`) moves them before they run.

Content is written byte for byte, including any trailing newline. `op read` commonly appends one; if
your existing target lacks it you will get a conflict on first deploy. Strip it in your own command
if you do not want it.

Zero-length output is an error, for both a whole-file command and an individual binding, regardless
of exit code. Writing an empty file over a credentials target is destructive, and empty output
almost always means a failure that did not set a non-zero status. Whitespace-only output is content,
not empty.

Output selfie could not read to the end is an error too, and nothing is written. A command can run
correctly and still have the pipe carrying its output fail part-way through; what was read by then
is a prefix of the credential, not the credential, and the size limit below cannot catch it because
a truncated value is smaller, not larger. The same applies to an individual binding, where a
truncated value is still non-empty and so clears the zero-length check above as well.

`command_timeout` (default 60s, enough for a biometric prompt) applies **per command**, so an entry
with several bindings can take longer in total.

Resolved content larger than 8 MiB is rejected with an error. Note what that does and does not do:
it bounds what selfie compares and writes, **not** what the command produces. The command's whole
output is buffered before the check can run — as it already is for every install and check command —
so this is not a memory bound against a genuinely unbounded provider.

A failing command counts as a failed entry. `stop_on_error`, which defaults to false, decides
whether it also ends the deploy; if it does, no later entry is reached. If it does not, every later
entry whose command or template binding runs the same program is refused with "an earlier `op`
command failed; no command was run", naming the program, and none of its commands runs: the cause of
one failure, such as a locked vault, usually fails that program's other commands too. Entries
running another program, and repository files, still deploy. When a binding fails, the error names
that binding and the remaining bindings for that entry are not run.

Ctrl+C during `selfie dotfiles deploy` cancels a provider command that is still running, as it does
during `install` and `check` — so a command waiting on a biometric or password prompt can be escaped
without waiting out `command_timeout`. The run stops there and reports itself as canceled; whatever
had already been deployed stays deployed and stays recorded.

Ctrl+C during `selfie dotfiles drift` stops the check between entries. Drift reads and checksums
every tracked file, so on a large repository this is the difference between stopping and waiting out
the whole tree. No drift counts are reported for a run stopped this way: a partial count would read
as a clean bill of health for the entries it never reached.

#### No deploy state, and what follows from it

Ordinary dotfiles record a checksum of what was deployed, which is how selfie later distinguishes a
changed repository file from a target you edited. Secret-bearing entries record **nothing**: a
stored checksum of a credential is a confirmation oracle — anyone able to read the state file could
test guesses against it offline.

Instead the content is resolved into memory at deploy time and compared with the target directly.
Identical content is skipped, an absent target is written, and any difference is a conflict.

Consequences worth knowing before you adopt this:

- A rotated secret produces a conflict rather than refreshing silently.
- Editing a template also produces a conflict, for the same reason.
- selfie cannot tell those two apart from a target you hand-edited, and deliberately does not guess.
- Every deploy runs the commands, which may prompt for authentication. Results are never cached: a
  cache would be a secret at rest.
- `selfie dotfiles drift` reports these entries as provider-sourced and unverifiable rather than
  checking them, unless the target's mode is not the one the entry's `mode` names, which is drift.
  Checking would mean resolving, which would run your commands from a read-only command. They are
  counted as not verifiable, apart from the entries drift compared, and are not refusals, so they do
  not make the check exit non-zero. An entry `selfie dotfiles deploy` would refuse without running
  anything — a target it will not write to, a template escaping the package directory or missing,
  unreadable or a fifo, a directory or a fifo at the target, a target it cannot read, a target below
  a regular file or a dangling symlink — is reported by drift as that same refusal, worded for a
  check that writes and runs nothing, and does make it exit `1`. A symlink at the target is reported
  as unverifiable whatever it points at: drift does not follow it.
- Overwriting one keeps **no copy** of what was there, unlike
  [every other overwrite](#what-an-overwrite-keeps). The content a secret target already held is
  itself a credential, and a plaintext copy of it on disk is worse than the checksum this section
  refuses. The prompt says so before you accept, and accepting is the only way past the conflict.
- Accepting answers for the content the prompt described. selfie reads the target again after you
  answer and overwrites it only if it still holds those bytes when the write lands: the write swaps
  its file in, compares what it swapped out, and puts that back if it differs, in which case the
  target is left as an unasked conflict. A program that already had the old file open and writes
  into it after that is not seen, and on a volume that cannot swap files selfie only looks once more
  just before an ordinary rename. Tightening an in-sync target's permissions rewrites it the same
  way. A target that now holds the resolved content is in sync, and is tightened to owner-only as
  any in-sync target is. Other changed content is left in place and reported as a conflict, which
  the next deploy asks about. A target that was removed is created, and anything that appears there
  first is kept. One that became a symlink is replaced, as below. Anything listed below as refused
  before a command runs is refused here too, such as a directory, a fifo, or a target selfie cannot
  read.

#### Deploy behavior and permissions

Targets are created readable only by their owner (mode `0600` on Unix, or `0700` for an executable
template, as below) and put in place atomically, so there is no window in which the content is
world-readable and no interrupted write can leave a truncated credential. An entry with a
[`mode`](#the-mode-of-a-target), which has to be an owner-only one, gets that mode instead, and the
rest of what this section says about execute bits is for an entry without one.

A `source` plus `vars` entry also takes its template's owner execute bit, so an executable script
that substitutes a token deploys at mode `0700`. Only the owner's bit is carried: a group or other
execute bit on the template never reaches the target, and your umask applies. A `command` entry has
no template, so its target never gets an execute bit. Every write takes the template's bit, whether
it creates the target, rewrites it, or tightens its permissions, so a rewrite of a target you made
executable by hand drops the bit when the template does not have it. A target that is already
owner-only and holds the resolved content is in sync and is not written, so it keeps its mode:
`selfie dotfiles deploy` decides that by content alone. To make one already deployed executable,
`chmod u+x` it.

A symlink **at the target** is replaced rather than written through: writing through the link would
send the credential wherever the link points. A symlinked **parent directory** is still followed,
unless it leads [into your repository](#a-credential-is-never-written-into-the-repository).

For a secret-bearing entry, an existing target selfie cannot read is refused, as a repository-file
entry's is: a warning names the target and the error, nothing is written, the entry counts as
refused, and neither `--yes` nor an interactive prompt can accept an overwrite. selfie opens the
target without reading it before running any command, so an unreadable target is refused with no
provider command run and no authentication prompt raised, and a dry run and `selfie dotfiles drift`
refuse it too. A target that becomes unreadable while the commands run is refused by the read that
follows them. A symlink does not reach that case: one selfie has seen is replaced without being
read.

Note this differs from a repository-file entry, which is [refused and skipped](#symlinked-targets)
rather than replaced. Neither writes through the link. They differ in what happens next because the
costs differ: a skipped repository file is still in the repository, whereas a skipped credential
leaves you without the file and with nothing recorded about it.

The link is replaced whatever it points at — a file, a directory, or nothing — and whether or not
the destination already holds the same content, and whatever its permissions are. The one exception
is a fifo, socket or device node behind it, which is refused before any command runs. The
replacement lands on the link itself, so what it pointed at is left alone. selfie does not read
through a link it has seen: doing so would show you a file the link's author chose rather than one
you deployed. It looks once before running the commands, again immediately before the read, and once
more after you accept a conflict, and the read itself refuses to follow a link, so a link is never
read through whenever it appeared; one that appears after the last look is replaced the same way.
After the replacement succeeds selfie warns, naming the link and where it pointed, so a link you
created deliberately is not removed silently.

These refuse before any command runs, because a provider command can raise a biometric prompt for a
deploy that would only be refused:

- A fifo, socket or device node, whether it is at the target or behind a link, because the writer
  refuses one either way.
- A **directory at the target itself**, because a file cannot replace a directory. A directory
  _behind a link_ is not refused, since the replacement lands on the link.
- A target below a regular file or a dangling symlink, where nothing can be. The warning names what
  is in the way.
- A target that exists and cannot be opened for reading. A rename could often still replace it, but
  selfie will not overwrite a credential it cannot see.
- A plain target selfie cannot classify at all, such as one it has no permission to look at.
- A target that lies in your repository, as the next section describes, or whose directory selfie
  cannot resolve to find out.

A directory or a fifo that appears while the commands run is refused when selfie reads the target.

With `stop_on_error` set, any of these refusals stops the rest of the run.

#### A credential is never written into the repository

`selfie sync push` publishes what is in your repository, so selfie refuses a secret-bearing entry
whose target is really in there, unless git ignores it. That can happen without the target looking
like it: GNU Stow links whole directories by default, so with `~/.config/foo` linked to
`~/selfie/packages/foo`, a target of `~/.config/foo/token` is a file of the package directory. A
template can even be its own target that way.

```
⚠ Skipping '~/.config/foo/token': the target '/home/you/.config/foo/token' is really '/home/you/selfie/packages/foo/token', in the package directory '/home/you/selfie/packages', so selfie will not write a credential there. No command was run. Point the entry's target outside it, or replace the symlink above the target with a real directory.
```

The repository is the package directory, the dotfiles directory, and the whole git work tree around
the package directory, which is what `selfie sync push` commits to. selfie follows every symlink
above the target to find out where the file would land, and does so for directories that do not
exist yet, since the write would create them. It asks before running any command and again just
before writing.

A target in the work tree is allowed when git ignores and does not track both the target and
`.selfie-*`, since no push publishes them then. selfie writes the content to a file named `.selfie-`
and random characters beside the target, then renames it, and a write that is killed leaves that
file behind. Ignoring the target's whole directory covers both. `.gitignore` files,
`.git/info/exclude` and your global excludes file all count, and a file git already tracks is
refused whatever they say. Inside the package and dotfiles directories a target is refused even when
git ignores it, because selfie reads what is there back as specs and sources. Ignoring the target is
up to you to keep: a rule removed later, or a `git add --force`, lets the next push publish the
credential.

`selfie dotfiles deploy`, `selfie dotfiles deploy --dry-run` and `selfie dotfiles drift` all refuse
such an entry, and `selfie spec validate` reports it as an error. `--yes` does not lift the refusal.
When selfie cannot find out where the target would land, cannot resolve one of those directories or
read the git repository, or cannot tell two directories apart because the volume gives both one
inode number, `dotfiles deploy` and `drift` refuse the entry and validation reports a warning.
Validation looks at the entries this machine's environment uses, since where a target lands depends
on the machine. `selfie sync push` does not make this check on the specs it pushes.

If your home directory is itself the git repository that holds your packages, every target under it
is in the repository, so a secret-bearing entry there is refused until git ignores its target. Add
the target and `.selfie-*` to `.gitignore`, or move the packages into a repository of their own,
such as `~/selfie-packages`.

A repository-file entry holds no credential, and still deploys below a linked directory.

#### What is shown, and what is not

Resolved content never appears in selfie's output — not in a progress message, a log line, an error,
or the MCP server's JSON. A conflict is reported with the target path, the command or template that
produced the content, and a line count for each side:

```
CONFLICT  ~/.gem/credentials
  rubygems/credentials.tpl (vars: api_key, corp_token)
  target exists and differs from resolved output

  resolved output : 3 lines
  current target  : 12 lines
  (content hidden)
  no copy of the current target is kept
```

Line counts are enough to tell a rotated token (1 line vs 1 line) from a hand-edited file (1 line vs
12 lines). Lines are counted as `wc -l` counts them, so a trailing newline does not start another
line, except that a last line with no newline still counts: `token` and `token` followed by a
newline are both 1 line, and an empty file is 0 lines. Command strings and var names **are** shown:
they come from the package file and are references, not credentials.

At an interactive prompt `selfie dotfiles deploy` offers to reveal the two values, behind its own
warning and its own keypress. It is never the default and is never reachable by accepting one. The
MCP server provides no interactive resolver at all, so it cannot reach that path.

`--yes` / `auto_accept` does **not** apply to these entries. For an ordinary dotfile it forces the
overwrite of a conflicting target, never of a target that is a symlink, which a deploy refuses, or
of a [private entry](#private-entries); for a secret-bearing one the conflict is always reported and
skipped, and only an interactive answer can overwrite. The reason is asymmetric risk: an ordinary
target that gets overwritten wrongly can be recovered from the repository, whereas a credential can
not, because selfie recorded nothing about it. This matters most for non-interactive callers such as
the MCP server, which can set the flag but has no human behind it.

`--dry-run` does not run any provider or `vars` command. That means it usually cannot tell you
whether a secret-bearing entry would change — knowing that needs the content, and the content needs
the commands — so it reports the entry and how many commands it is declining to run. The
alternative, a preview that reaches your secret store and raises a biometric prompt, would make
`--dry-run` an executing operation.

A symlinked target is the exception, because its outcome does not depend on the content: the preview
says it would replace the link, and a destination that cannot receive the credential is refused in a
preview exactly as in a real run. A preview counts a replacement it would make the way it counts any
deploy it would make, as `would deploy`, so `--dry-run` never reports a deployment for a run that
wrote nothing. An entry whose outcome needs the content is counted as not verifiable.

A dry run does still apply every check that can be made without running anything — a target selfie
will not deploy to, whether it is not absolute or names another user's home with `~user/`; a
template escaping the package directory — and reports the same refusal a real deploy would. A dry
run stops where a real run would: by default it carries on and lists every refusal, and with
`stop_on_error` set it ends at the first one, as the deploy you are about to perform would.

#### Diagnostics do not carry line numbers

Most package validation errors report the YAML line and column they came from. Dotfile entries do
not: their fields are plain strings rather than the span-carrying type the rest of the schema uses,
so a dotfile diagnostic names a field path such as `dotfiles[0].vars` instead of a location. This is
a known gap rather than an intentional design.

#### Limitations

- **A command's stderr is forwarded when it fails.** A provider run with a verbose or debug flag can
  echo secret material to stderr, and that text will appear in the failure message, up to the limit
  described under [Command Output](#command-output). It is not forwarded when the command succeeds.
- **Do not put a literal secret in a var command.** `echo hunter2` stores the secret in the package
  file and exposes it in process listings. A binding should retrieve a value, never contain one.
- **Resolved values are not reliably erasable from process memory.** String and buffer reallocation
  can leave copies behind; selfie makes no scrubbing guarantee.
- **`selfie dotfiles deploy` executes commands from package files**, rather than only copying data
  out of them. `selfie spec validate` reports how many commands a package will run, and
  `selfie spec info` lists each dotfile's content source (a repository file, a template and its var
  names, or a command) and warns how many commands `selfie dotfiles deploy` would run in the current
  environment. Treat a package directory you did not write as code, not as data.

### Drift Detection

Check whether deployed dotfiles have been modified since they were last deployed:

```bash
# Dedicated drift check (shows per-file status)
selfie dotfiles drift

# Check one package or standalone dotfile spec
selfie dotfiles drift neovim

# Or use --dry-run for a preview of what would change
selfie dotfiles deploy --dry-run
```

### Listing Tracked Dotfiles

See all dotfile mappings across packages and standalone dotfiles:

```bash
selfie dotfiles list

# List one package or standalone dotfile spec
selfie dotfiles list neovim
```

The list shows what `selfie dotfiles deploy` would use, and says what a deploy says about the rest:
a standalone spec whose name a package spec also has is left out with a deploy's warning, and every
file of a name several files claim is a refused row. With a name, the list leaves out every other
spec, and a name several files claim is an error, as it is for `selfie dotfiles deploy <name>`.

The `Mode` column holds the entry's [`mode`](#the-mode-of-a-target), and is empty for an entry
without one. An entry is [private](#private-entries) when that mode is owner-only, or when its
content comes from `command` or `vars`. One with no mode is private while its file on disk is
owner-only, which this table does not show.

### Tracking New Files

Start tracking an existing config file so it can be deployed to other machines:

```bash
# Interactive — prompts where to track the file, so it needs a terminal
selfie dotfiles track ~/.config/starship.toml

# Track as a standalone dotfile (in dotfiles/ directory)
selfie dotfiles track ~/.config/starship.toml --name starship

# Add to an existing package (in packages/ directory)
selfie dotfiles track ~/.config/starship.toml --package starship
```

Each form copies the file into the repo, creates or updates the YAML spec with the source→target
mapping, and records initial deploy state for drift detection.

#### The mode a track writes

A track gives the new entry a [`mode`](#the-mode-of-a-target), and says so, in two cases:

- only you can access the file (mode `0600`, `0700` or `0400`, for example), whatever your umask is;
- a new file would not get the file's mode from your umask. Under the usual umask `022` a new file
  is `0644`, or `0755` when it is executable, so a file at `0640` gets `mode: "0640"`.

Otherwise the entry has no `mode`. Two flags decide it for you:

```bash
# The entry gets this mode, whatever the file's is
selfie dotfiles track ~/.netrc --name netrc --mode 0600

# The entry gets no mode, so it is private only while the file is owner-only
selfie dotfiles track ~/.config/starship.toml --name starship --no-mode
```

The MCP server's `selfie_dotfiles_track` takes the same two as `mode` and `no_mode`. A track changes
only the repository, so when `--mode` names a mode the file does not have, the next
`selfie dotfiles deploy` sets it. For a file that is already tracked, a flag asking for something
other than what its entry has fails: edit the entry instead.

When the entry is [private](#private-entries), by its mode or because only you can access the file,
the copy is created owner-only as well, with your execute bit if the entry has it, and a warning
says that the copy's content will be committed with the repository. Git does not record who may read
a file, so a clone has the copy at your usual permissions. If the file holds a secret, delete the
copy and its entry before you commit, and use an entry with
[`command` or `vars`](#provider-sourced-and-templated-dotfiles) instead.

The file has to be UTF-8 text. [A source has to be UTF-8 text](#a-source-has-to-be-utf-8-text) shows
the refusal and how to deploy a binary file instead.

A few file names are instructions to the tools that walk a repository, about the files beside them:
`.git`, `.gitignore` and `.gitattributes` for git, and `.ignore`, `.rgignore` and `.fdignore` for
search tools, in any case. A copy under one of those names would stop being data: a copied
`.gitignore` makes `git add` silently skip the sources it names, so a fresh clone is missing them. A
track stores such a copy without its leading dot, so `~/.config/fish/.gitignore` is copied as
`fish/gitignore`, and the spec's `source` names that file while its `target` keeps the real name.
`selfie spec validate` warns about any source under one of those names, so a spec written by hand
that names one is flagged too.

A file the package already deploys in the current environment is reported as already tracked, and
nothing is copied or added. An entry under `environments.<name>.dotfiles` counts when `<name>` is
the current environment; one scoped to another environment does not, so the track adds a shared
entry, which that environment's entry overrides. The entry's target counts however it is spelled, so
`~/.gemrc` and the absolute path to the same file are one target.

A file another spec already deploys, in any environment, is refused instead:
`selfie dotfiles deploy` refuses two specs deploying one file, so a second entry for it would deploy
neither. The refusal names the spec that has it and, for a package, the
`selfie dotfiles track --package` command that tracks into it. A spec selfie could not read, or one
of several files claiming one name, may track the file as well; the track names each one it could
not check and goes on.

Those three steps are ordered so a failure leaves little behind. A spec that cannot be saved takes
the copy with it: selfie removes the file it had just written, so a retry after fixing the cause
does not trip over a file you never knowingly created. If that removal fails too, or selfie cannot
read the copy back to be sure it is its own, selfie says so and names the file to check. The causes
are ordinary ones: a permission problem, a spec carrying a key selfie will not rewrite, or an
existing spec that changed after selfie read it, which is left as it is. If the copy itself is
refused, no spec is written, so no entry ever names a file that is not there.

The copy stays when another spec takes the new spec's name while selfie is writing it, whether at
the same path or under another spelling. That spec may use the copy, so selfie says where the copy
is and leaves it to you. When the new spec was written as well, the deployment is not recorded. Run
`selfie dotfiles deploy` once one file claims the name, and it records the deployment.

The deploy state is recorded last, and a failure there leaves work in place too: the copy and the
spec entry are both correct and only the record is missing. Selfie says so and names both files. Run
`selfie dotfiles deploy` once the state file can be written: the target already matches the copy, so
it records the deployment without asking. Running the track again does not finish the job. With
`--package` or with neither flag, `selfie dotfiles track` reports the entry as already tracked and
records nothing; with `--name` it refuses, because the spec it would create is now there. The
exception to both is a target selfie could never deploy to — a relative path, or one naming another
user's home — which is refused before either answer is reached.

The recorded `target` is `~/…` whenever the file lives under your home directory, whichever form you
passed on the command line — so a spec tracked on one machine works on the next. A file elsewhere is
recorded absolute. The path is also normalized, so `~/.config/../.gemrc` is recorded as `~/.gemrc`.

A target selfie could not deploy to is never recorded: a relative path, or one naming another user's
home with `~user/`, fails with the reason instead of becoming an entry every later
`selfie dotfiles deploy` refuses.

### Validation Rules for Dotfiles

- Exactly one of `source` and `command` — setting both is an error, and so is setting neither
- `source` must not be empty
- `source` must not contain path traversal sequences (`../`)
- `source` must be relative; a path starting with `/` or `~` is an error
- `command` accompanies no `vars`: there is no template to render them into
- Each `vars` name must match `[A-Za-z_][A-Za-z0-9_]*`, or its placeholder would survive into the
  deployed file
- `target` must be an absolute path or start with `~/` — see [Dotfiles](#dotfiles) for which to use
- `target` must not use the `~user/…` form; selfie does not resolve another user's home directory
- `mode` must be a quoted string of three or four octal digits, without the setuid, setgid or sticky
  bit, and must give the group and others nothing in an entry with `command` or `vars`
- A dotfile entry accepts only `source`, `command`, `vars`, `target` and `mode`

Selfie validates these rules when you run `selfie spec validate`, which reports the line each
problem is on. A package assembled by another tool rather than parsed from a file has no line to
report, and shows `-` instead.

#### Unrecognized keys

Every field of a dotfile entry except `target` is optional, so a misspelled key would otherwise be
dropped without a word. Writing `var:` instead of `vars:` would leave a template looking like an
ordinary repository file and deploy it **unrendered** — with a literal `{{ api_key }}` — over the
target.

An entry carrying a key selfie does not recognize is therefore refused. The same applies to an
anchor inside the entry whose name matches one of the entry's fields, such as `_vars` — see
[YAML anchors](#yaml-anchors) — and to a `vars` name that cannot be substituted, such as
`not-a-name`, which would leave its placeholder in the deployed file:

- `selfie spec validate` reports an error naming the entry and the key, such as `dotfiles[0].var` or
  `environments.macos.dotfiles[1].var`.
- `selfie dotfiles deploy` **refuses that entry** with a warning naming its target, and continues
  with the rest of the package. Only the offending entry is refused; the package's other dotfiles
  and its install and check commands are unaffected. A refused entry makes the run
  [exit non-zero](../README.md#a-refusal-is-not-a-success), so a script cannot mistake it for a
  clean deploy.
- Commands that rewrite the file **refuse to save** it, naming the key:
  `selfie dotfiles track --package` and the `selfie_spec_update` MCP tool. A rewrite is produced
  from the fields selfie understands, so saving would delete the unrecognized key and quietly turn
  an entry that was being skipped into one that deploys. They refuse in the same way over a `mode`
  that is not a file mode, which saving would delete.

  Correct the key in your editor. `selfie spec edit` opens an existing package file exactly as it is
  written, without saving it first, so it opens an affected file too. `selfie spec remove` is
  unaffected — it deletes the file rather than rewriting it.

## YAML anchors

Keys beginning with an underscore are ignored by selfie, so a package file can define YAML anchors
and reuse them with aliases. This works at the top level of the file, inside an individual
environment, and inside an individual dotfile entry, and an underscore-prefixed key is not reported
as an unrecognized key — with one exception, described below: an anchor whose name matches a real
field **at its own level**, such as `_vars` inside an entry, `_check` inside an environment, or
`_dotfiles` at the top level.

```yaml
_brew: &brew brew install ripgrep
_target: &target ~/.config/bat/config

name: ripgrep
environments:
  macos:
    install: *brew
  work-macos:
    install: *brew
dotfiles:
  - source: bat/config
    target: *target
```

Any other unrecognized key is an error — see [Unrecognized keys](#unrecognized-keys). Anchors are a
convenience for writing the file; they are resolved when it is read, and are not preserved if selfie
rewrites the file (for example via `selfie dotfiles track --package`).

### An anchor inside an entry may not be named after one of that entry's fields

Inside a dotfile entry, an underscore-prefixed key whose remaining name is `source`, `command`,
`vars`, `target` or `mode` is an **error**, and the entry is skipped rather than deployed:

```yaml
dotfiles:
  # Refused: is `_vars` an anchor, or a typo for `vars`?
  - source: rubygems/credentials.tpl
    target: ~/.gem/credentials
    _vars: &v
      api_key: op read op://Private/rubygems/token
```

Nothing in the file can tell those two readings apart, and they have opposite consequences. Read as
an anchor, the entry has no `vars` at all, so it is an ordinary repository file — and selfie deploys
the template **unrendered**, with a literal `{{ api_key }}` where the credential belongs, over your
credentials file. That is the same hazard as writing `var:` for `vars:`, which is why it gets the
same treatment: `selfie spec validate` reports it, `selfie dotfiles deploy` skips the entry, and
commands that rewrite the file refuse to save it. See [Unrecognized keys](#unrecognized-keys).

The fix depends on which you meant, and selfie says so rather than guessing:

```
'_vars' cannot be told apart from a misspelling of the 'vars' field; rename it, or correct it to 'vars'. Anchors are legal here; only a name matching a field of this entry is refused
```

`selfie dotfiles list` shows the first sentence only, since a table cell has no room for the second.

**Rename the anchor** — `_creds: &v` works exactly as well — or, if you meant the field, drop the
underscore. Only these four names are affected inside a dotfile entry:

- `_brew`, `_anchor`, `_targets` inside an entry are fine — none of them is a field name.
- `_target: &target …` at the **top level** of the file is fine, as in the example above. Top-level
  keys are a different namespace, and `target` is not a top-level field.

### The same rule applies to a package's top-level keys

A package file accepts `name`, `homepage`, `description`, `executables`, `dotfiles`,
`post_install_note` and `environments`. Any other key at the top level is refused — a misspelling
such as `configs:`, and an underscore-prefixed anchor whose name is one of those fields
(`_dotfiles`, `_name`, …). An anchor whose name is not a field, such as `_brew:` or `_target:`, is
legal and left alone.

```yaml
name: myapp
# Refused: is `_dotfiles` an anchor, or a typo for `dotfiles`?
_dotfiles:
  - source: myapp/config.toml
    target: ~/.config/myapp/config.toml
# Refused: nothing reads `configs`, so these entries would never deploy.
configs:
  - source: myapp/other.toml
    target: ~/.config/myapp/other.toml
```

Both cases bite the same way. The keys selfie reads are not the ones you wrote, so
`selfie dotfiles deploy` has less to deploy than the file appears to describe — and with
`_dotfiles:` as the only dotfiles key, **nothing at all** to deploy, a run that looks completely
successful and did nothing.

`selfie dotfiles deploy` therefore **refuses the whole package** and names every such key:

```
⚠ Skipping package 'myapp': '_dotfiles' cannot be told apart from a misspelling of the 'dotfiles' field; rename it, or correct it to 'dotfiles'. Anchors are legal here; only a name matching a top-level field is refused. Unknown field 'configs'; expected one of: name, homepage, description, executables, dotfiles, post_install_note, environments
```

When several packages are refused for the same reason, `selfie dotfiles deploy`,
`selfie dotfiles drift`, `selfie package installed-by --all` and `selfie sync status` print one line
naming them all, such as `⚠ Skipping 3 packages (a, b, c): unknown field 'version'; …`, so the
finding you ran the command for is not buried under copies of one sentence. With `--verbose` each
package gets its own line. Every package refused whole is reported before anything is deployed.

The refusal covers the package rather than a single entry, because the problem is in the file's top
level: there is no entry to attach it to, and the entries the file does have may not be the ones you
wrote. It counts as a refusal, so [the run exits non-zero](../README.md#a-refusal-is-not-a-success).
`selfie spec validate` reports the same keys in the same words, and the commands that rewrite a
package file refuse them too — all three agree on the set.

`selfie package install`, `check` and `installed-by` refuse the same file rather than skipping it,
because each was given one package name and has nothing else to do:

```
Cannot use package `myapp`: unknown field 'configs'; expected one of: name, homepage, description, executables, dotfiles, post_install_note, environments
```

They ask before looking up the command they are about to run, since that lookup is where the harm
is: an `_environments:` anchor costs them the mapping the command comes from, so what runs is not
what you wrote. `install` asks it of every package in the dependency graph, because a hidden
`environments:` is also a hidden `dependencies:` list.

Checking those keys means reading the file a second time, and a file selfie can load as a package
can still fail that second read — a mapping used as a key is one way. The package is then
**refused** and [the run exits non-zero](../README.md#a-refusal-is-not-a-success):

```
⚠ Skipping package 'myapp': its top-level keys could not be checked, so an unrecognized one -- a misspelling, or an anchor named after a real field -- cannot be ruled out. The re-read failed with: …
```

Whether the package appears to have anything to deploy makes no difference, because the key that
could not be ruled out is what decides whether the entries selfie did read are the right ones. A
hidden `_dotfiles:` empties the list, so the package deploys nothing while the run reports success.
A hidden `_environments:` costs the environment mapping, so the shared entry deploys onto the target
an override was written for — the file looks like it has one dotfile and deploys the wrong content
to it, and a decoy `environments:` alongside keeps every check that reads that mapping quiet.

The cost is real and accepted: a package whose YAML is perfectly legal stops deploying because a
check could not run. Correcting the construct that fails the second read — the mapping used as a
key, in the example above — restores it. `selfie spec validate` reports the failed read as an error
and calls the package invalid, carrying the same clause shown above behind the package's name. No
key of the top level was examined, so an unrecognized one cannot be ruled out, and an unrecognized
one refuses the package.

The field lists differ by level, and that is deliberate: `target` is a field of a dotfile _entry_
and not a top-level field, so `_target: &target …` at the top level is an ordinary anchor — the
example above depends on it — while `_target:` inside an entry is refused.

### And to the keys inside an environment

The third list is an environment's own fields — `_install`, `_check`, `_installed_by`,
`_dependencies`, `_recommends` or `_dotfiles` inside an `environments.<env>` mapping:

```yaml
name: myapp
environments:
  work:
    install: brew install myapp
    # Refused: is `_dotfiles` an anchor, or a typo for `dotfiles`?
    _dotfiles:
      - source: myapp/work.toml
        target: ~/.config/myapp/config.toml
```

Read as an anchor, that environment has **no dotfiles of its own**, so the shared entry deploys on
the work machine instead of the one written for it — the same silence as the top-level case, with
the wrong file in place rather than no file.

`selfie spec validate` reports it as `environments.work._dotfiles`. `selfie dotfiles deploy` refuses
the package too, but only when the environment carrying the key is the one being deployed — a key in
an environment this machine does not use cannot affect what it deploys. Run `selfie spec validate`
after editing an environment to catch the ones a deploy leaves alone.

`_target: &target …` inside an environment is an ordinary anchor, as at the top level: `target` is
not a field of an environment either.

### And a package spec has to declare an environment at all

`selfie dotfiles deploy` refuses a spec in the **package directory** whose `environments:` block is
absent, empty or null, whatever dotfiles it lists:

```
⚠ Skipping package 'myapp': At least one environment must be defined. Add an 'environments' section with at least one environment.
```

`selfie spec validate` already errors on that file, so this is a deploy agreeing with it rather than
a rule of its own. A package with nowhere to install itself is a spec half-written, and deploying
its dotfiles while the install half is unusable reports a run as complete that is not.

A spec in the **dotfiles directory** is exempt, because `selfie dotfiles track --name` writes it
with no environments on purpose: it deploys from the shared `dotfiles` list on every machine, so an
environment would have nothing to say about it. If you want a dotfile deployed without an install
command, that is where it belongs.

`selfie spec validate --all` checks every package spec, whatever environments it declares, and a
package spec with no entry for the current environment draws a notice. It checks the dotfiles
directory's specs as well, with every rule except the two about environments, and
`selfie spec validate <name>` finds one when the package directory has no spec by that name. It
reads the two directories as `selfie dotfiles deploy` does. A dotfiles spec whose name a package
spec also claims is not used, so it is reported with a warning and not validated, and it does not
fail the run even when it cannot be parsed. When the package spec could not be loaded, the dotfiles
spec is still not used, but both commands check it, so that one run finds what is wrong with both
files. Its result shows its file beside the name the two share, and counts toward the run. When it
cannot be parsed either, it has no result, and a warning names the file and says why. A dotfiles
directory that cannot be listed may hold such a spec, so both commands say so. A name that several
files in one directory claim fails the run and neither file is validated. A dotfiles directory that
cannot be listed fails the run, since it may hold specs that were never checked.

## Common Patterns

### Package Managers

#### Homebrew (macOS)

```yaml
environments:
  macos:
    install: brew install package-name
    check: brew list package-name
```

#### APT (Ubuntu/Debian)

```yaml
environments:
  ubuntu:
    install: |
      sudo apt update \
        && sudo apt install -y package-name
    check: dpkg -l | grep -q package-name
```

#### Pacman (Arch Linux)

```yaml
environments:
  arch:
    install: sudo pacman -S package-name
    check: pacman -Q package-name
```

#### npm (Node.js)

```yaml
environments:
  macos:
    install: npm install -g package-name
    check: npm list -g package-name
    dependencies:
      - node
```

#### pip (Python)

```yaml
environments:
  macos:
    install: pip3 install package-name
    check: pip3 show package-name
    dependencies:
      - python
```

#### Cargo (Rust)

```yaml
environments:
  macos:
    install: cargo install package-name
    check: cargo install --list | grep -q package-name
    dependencies:
      - rust
```

### Direct Downloads

#### GitHub Releases

```yaml
install: |
  set -e
  LATEST=$(curl -s https://api.github.com/repos/owner/repo/releases/latest | jq -r .tag_name)
  curl -Lo binary https://github.com/owner/repo/releases/download/${LATEST}/binary-linux-amd64
  sudo install binary /usr/local/bin/
```

#### Installer Scripts

```yaml
install: |
  set -e
  curl -fsSL https://get.example.com | bash
  source ~/.bashrc
```

#### Container Images

```yaml
install: docker pull alpine:latest
check: docker images | grep -q alpine
dependencies:
  - docker
```

### Language Runtimes

#### Node.js with Version Management

```yaml
environments:
  macos:
    install: |
      set -e

      # Install nvm if not present
      if ! command -v nvm &> /dev/null; then
        curl -o- https://raw.githubusercontent.com/nvm-sh/nvm/v0.39.0/install.sh | bash
        source ~/.bashrc
      fi

      nvm install 20
      nvm use 20
      nvm alias default 20
    check: node --version | grep -q "v20"
```

#### Python with Virtual Environment

```yaml
install: |
  set -e
  python3 -m venv ~/.virtualenvs/myproject
  source ~/.virtualenvs/myproject/bin/activate
  pip install -r requirements.txt
check: |
  set -e
  source ~/.virtualenvs/myproject/bin/activate
  python -c "import required_package"
```

## Validation Rules

Selfie validates package files according to these rules:

### Required Fields

- `name` must be present and match filename
- `environments` must contain at least one environment
- Each environment must have an `install` command

### Naming Conventions

- Package names should be lowercase with hyphens (kebab-case)
- Environment names should be descriptive and consistent
- Avoid special characters in names

### Dependencies

- Dependencies must reference valid package names
- Circular dependencies are not allowed
- Dependencies should exist in the package directory

### Commands

- Install and check commands should be valid shell scripts
- Selfie runs a command through your login shell, which may be fish or zsh rather than POSIX sh, so
  it never refuses a command for its syntax. A command that does not parse as POSIX sh, such as one
  with a quote left open, a trailing backslash or an empty pipeline stage (`| |`), is reported as a
  warning, which is fine if your shell accepts it. Quotes are read as a POSIX shell reads them, so
  an escaped quote (`it\'s`), `'it'\''s'` and an apostrophe in a `#` comment draw no warning. A
  command with a heredoc (`<<`) is not checked for quotes at all, because its body is raw text
- Multi-line commands should consider including `set -e` for proper error handling (stops execution
  on first failure)
- Commands should handle errors appropriately and provide meaningful error messages
- Long-running commands should provide progress feedback

## Best Practices

### 1. Make Commands Idempotent

Ensure install commands can be run multiple times safely:

```yaml
install: |
  if ! command -v tool &> /dev/null; then
    curl -Lo tool https://example.com/tool
    sudo install tool /usr/local/bin/
  fi
```

### 2. Provide Clear Error Messages

Help users understand what went wrong:

```yaml
install: |
  if ! command -v curl &> /dev/null; then
    echo "Error: curl is required but not installed"
    exit 1
  fi
  # ... rest of installation
```

### 3. Use Specific Versions

Pin to specific versions for reproducibility:

```yaml
install: |
  VERSION=1.21.5
  curl -Lo go.tar.gz https://go.dev/dl/go${VERSION}.linux-amd64.tar.gz
  sudo tar -C /usr/local -xzf go.tar.gz
```

### 4. Use External Scripts for Complex Installations

For complex multi-step installations, consider using external shell scripts. Install, check and
installed-by commands run in the package directory, so you can reference scripts using relative
paths:

```yaml
environments:
  ubuntu:
    install: ./my-package/ubuntu_install.sh
    check: ./my-package/check.sh

  macos:
    install: |
      # Multi-line scripts also run in package directory
      source ./my-package/common.sh
      ./my-package/macos_install.sh
    check: ./my-package/check.sh
```

**Benefits of external scripts:**

- Better code organization and reusability
- IDE syntax highlighting and linting
- Easier testing and debugging
- Version control friendly
- Shared utilities across environments

**Example structure:**

```
package-directory/
├── my-package.yaml        # Package definition (must be at root)
├── other-package.yaml     # Other packages also at root
└── my-package/            # Scripts directory named after package
    ├── common.sh          # Shared utilities
    ├── ubuntu_install.sh  # Ubuntu-specific installation
    ├── macos_install.sh   # macOS-specific installation
    └── check.sh           # Shared verification script
```

**Script path approaches:**

```yaml
# Recommended: Use relative paths (commands run in package directory)
install: ./my-package/ubuntu_install.sh

# Alternative: Multi-line with relative paths
install: |
  set -e
  source ./my-package/common.sh
  ./my-package/ubuntu_install.sh

# Absolute paths work too, of course
install: /absolute/path/to/packages/my-package/ubuntu_install.sh
```

**Script patterns:**

```bash
#!/bin/bash
set -e

# Get the directory where this script is located
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/common.sh"

log_info "Installing my-package..."
# Installation logic here
verify_installation
```

See `docs/examples/docker-scripted.yaml` and `docs/examples/docker-scripted/` for a complete
example.

### 5. Handle Different Architectures

Account for different CPU architectures:

```yaml
install: |
  ARCH=$(uname -m)
  case $ARCH in
    x86_64) ARCH=amd64 ;;
    aarch64) ARCH=arm64 ;;
    *) echo "Unsupported architecture: $ARCH"; exit 1 ;;
  esac
  curl -Lo binary https://example.com/binary-linux-${ARCH}
```

### 6. Cleanup After Installation

Remove temporary files:

```yaml
install: |
  cd /tmp
  curl -Lo installer.tar.gz https://example.com/installer.tar.gz
  tar xzf installer.tar.gz
  sudo ./install.sh
  rm -rf installer.tar.gz install.sh
```

### 7. Verify Installation

Add verification steps to install commands:

```yaml
install: |
  brew install package-name
  if ! command -v package-name &> /dev/null; then
    echo "Installation failed: package-name not found in PATH"
    exit 1
  fi
  echo "Successfully installed package-name"
```

## Troubleshooting

### Common Issues

#### Package Not Found

```
Error: Package 'package-name' not found
```

- Ensure the package file exists in your package directory
- Check that the filename matches the package name
- Verify the file has a `.yml` or `.yaml` extension, and is not in a subdirectory

#### Validation Errors

```
Error: Package validation failed
```

- Run `selfie spec validate package-name` for detailed errors
- Check YAML syntax with a YAML validator
- Ensure all required fields are present

#### Installation Failures

```
Error: Installation command failed
```

- Run with `--verbose` flag for detailed output
- Check that all dependencies are installed
- Verify commands work in your shell manually
- Ensure you have necessary permissions

#### Check Command Failures

```
Warning: Check command failed
```

- Verify the check command syntax
- Test the check command manually
- Ensure the check command matches the actual installation location

### Debugging Tips

1. **Use verbose mode**: `selfie --verbose package install package-name`
2. **Test commands manually**: Run install/check commands in your shell
3. **Check dependencies**: Ensure all dependencies are properly installed
4. **Validate syntax**: Use `selfie spec validate package-name`
5. **Check permissions**: Ensure you have necessary permissions for installation paths
6. **Review logs**: Check system logs for additional error information

## Examples

See the [examples directory](examples/) for complete package definitions covering:

- A package manager (Homebrew)
- A command-line tool (ripgrep)
- Language runtimes and their version managers (fnm, Node.js, uv)
- A container platform (Docker), written inline and with external scripts

## Migration from Other Tools

### From Homebrew Bundle

Convert `Brewfile` entries:

```ruby
# Brewfile
brew "ripgrep"
cask "docker"
```

```yaml
# ripgrep.yaml
name: ripgrep
environments:
  macos:
    install: brew install ripgrep
    check: which rg
```

### From package.json

Convert global npm packages:

```json
{
  "devDependencies": {
    "typescript": "^5.0.0"
  }
}
```

```yaml
# typescript.yaml
name: typescript
environments:
  macos:
    install: npm install -g typescript@5.0.0
    check: which tsc
    dependencies: [node]
```

### From requirements.txt

Convert Python packages:

```
black==23.0.0
flake8==6.0.0
```

```yaml
# black.yaml
name: black
environments:
  macos:
    install: pip install black==23.0.0
    check: which black
    dependencies: [python]
```
