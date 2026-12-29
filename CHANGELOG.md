# Changelog

All notable changes to selfie are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - Unreleased

This is the first release. selfie records how you like to install each tool and where your dotfiles
go, then does both on any of your macOS and Linux machines. It runs the package managers you already
use instead of replacing them.

### Added

#### Release binaries

- Each release has prebuilt archives for macOS and Linux on x86-64 and arm64, with `selfie` and
  `selfie-mcp` in separate archives, each with a SHA-256 checksum and a provenance attestation. The
  Linux binaries need glibc 2.34 or newer.

#### Packages

- A package is one YAML file with an install command for each environment you name, such as `macos`,
  `ubuntu` or `work`. Each environment can also have a check command, an installed-by command,
  dependencies and recommended packages.
- `selfie package install` installs a package and its dependencies, skips what is already installed,
  and runs the check again afterward to confirm the install took. A recommended package that fails
  is a warning, and `--no-recommends` skips them all. Each package, dependency and recommended
  package is shown by its spec file's name, spelled as the file is, however another spec spells it.
- `selfie package install --all` installs every package whose check says it is not installed. It
  goes on past a failure, tries each package once, and lists what failed at the end. A package whose
  check gave no answer at first is not reported for it when a later check in the run answers. Adding
  `--dry-run` shows what it would install.
- `selfie package install --deploy-dotfiles`, for one package or with `--all`, goes on to deploy the
  dotfiles of every package that ends the run installed. A conflict is asked about as
  `selfie dotfiles deploy` asks, and each package left out is named with a command that deploys its
  dotfiles. The install reports what it reports without the flag, and a cancel during the deploy
  keeps its result. A package's files deploy after those of the packages it depends on. The MCP
  install tools take `deploy_dotfiles`.
- `selfie package list`, `status` and `check` report what is installed on this machine.
  `package list --not-installed` lists only the packages that are not installed.
- `selfie package list` and `status` show what installed each package, such as Homebrew or Cargo,
  and warn when a tool has two copies or came from another installer than the spec uses.
  `package list --conflicts` lists only those. A spec's `executables` names its programs when they
  differ from the package's name.
- `selfie package installed-by` reports where a package was installed from and flags conflicting
  installers.
- Commands run in the package directory through your login shell. A command that asks for a password
  can ask it on your terminal.
- `selfie spec create`, `edit`, `remove`, `list`, `search`, `info` and `validate` manage the package
  files. Validation reports unknown keys, circular or missing dependencies, and two specs that
  deploy the same file.
- `--all` stands for every package a command can act on, in place of one named:
  `spec validate --all` checks every spec file, and `package installed-by --all` checks the
  installers of every package for the current environment. `spec list` and `package list` take
  `--all-environments` to list the other environments too. A gap in another environment, such as a
  blank install command or a dependency with no entry for it, is a notice and blocks nothing.

#### Dotfiles

- `selfie dotfiles deploy` copies dotfiles from your repository to their targets. A file you changed
  by hand is shown as a conflict with a diff, and is never overwritten without your say.
- An overwrite of an ordinary dotfile first keeps a copy of the content it replaces. The copy of a
  file selfie had no record of is never pruned.
- An entry's `mode`, such as `"0600"`, is set on its target by every `selfie dotfiles deploy`, and
  `selfie dotfiles drift` reports a target with another mode. A conflicting target can lose
  permissions to it and gains none until you resolve the conflict. An owner-only `mode` makes the
  entry private: selfie hides its diff unless you ask for it, `--yes` never overwrites its target,
  and `sync push` warns when it commits its file. An entry with no `mode` is private while its
  target or its repository file is owner-only. `dotfiles deploy` and `spec validate` warn when the
  repository file is owner-only and the target can be open to others.
- A dotfile can be shared by every environment, overridden in one, or present in only one.
- A dotfile's content can come from a command, or from a template whose named values come from
  commands, so a credential can stay in your password manager. These files are readable only by you,
  and selfie never prints or records their content unless you ask to see it at a conflict prompt.
  selfie refuses to write one where `selfie sync push` could publish it.
- `selfie dotfiles drift` reports deployed files that differ from the repository, and files selfie
  deployed that no entry deploys to. An entry never deployed is listed as `new` and counted apart. A
  file that already matches, but that selfie has no record of deploying, is listed as `matches` and
  is not drift.
- `selfie dotfiles drift` and `selfie dotfiles list` take the name of one package or standalone
  dotfile spec, and the MCP tools take `name`.
- `selfie dotfiles track` brings an existing file under management, in a package with `--package` or
  as a spec of its own with `--name`, and asks which when you give neither. It writes the entry's
  `mode` when only you can access the file, or when your umask would give a new file another mode;
  `--mode` and `--no-mode` override that.
- Commands that write dotfiles or sync refuse to run under `sudo` unless you pass `--allow-sudo`.

#### Sync

- `selfie sync push` commits changed specs and dotfiles, one conventional commit per package, and
  pushes them. `--batch` makes a single commit instead. On a branch with no upstream, it first asks
  git, and commits nothing if git would not push the branch.
- A push refuses a commit message it cannot use, such as a blank one, and commits nothing.
  `--push-waiting` lets a scheduled `--batch --message` push send commits left from an earlier run
  when there is nothing new to commit.
- `selfie sync pull` fetches and fast-forwards, then lists the packages added, updated and removed.
  It refuses to replace an untracked or ignored local file, or to autostash a conflicting edit.
- When git's settings push a branch somewhere other than its upstream, `sync push` and `sync status`
  count what is waiting to be sent there. With no local copy to count against, push asks git before
  it commits.
- `sync push` does not commit the content of a file you removed from git's index with
  `git rm --cached` and that your last commit has. It commits the removal when git ignores the file,
  and otherwise leaves the file out and names it. An earlier commit that holds the file is pushed as
  it is.
- `selfie sync status` shows the state of the repository, and which dotfiles are new or have drifted
  and why.
- Credentials in URLs and in `user@host:path` remotes are shown as `***` in git errors and in your
  commands' output. A dotfile diff sent to an assistant hides whatever stands before an `@`.

#### MCP server

- `selfie-mcp` gives AI assistants tools for specs, packages, dotfiles, sync and configuration over
  stdio.
- Every result says whether the call was clean, found something, failed or was canceled.
- An install command, or the check of one package, that asks for input, such as a password, fails
  the call, and `run_in_terminal` names the command to run where you can type. It adds
  `--no-recommends` when the call installs no recommended packages. When the tools that check every
  package meet a check that asks, they report that it gave no answer and name no command.
- Canceling an install, check, installed-by or dotfile call stops the commands it started.
- A secret-bearing dotfile's content is never sent to the assistant, and an assistant cannot
  overwrite a conflicting one. The diff of a private entry is withheld too, and only you can accept
  its conflict.

#### Configuration

- One file, `~/.config/selfie/config.yaml`, names the environment and the package directory. Every
  other setting has a default.
- Global flags override the environment and the directories for a single run, and can replace the
  file entirely.
- `selfie config validate` checks the file and reports settings selfie does not recognize.
- Exit codes are the same for every command: `0` clean, `1` failed, `2` usage, `3` something to
  report, and `130` canceled.
- Shell completion for bash, zsh and fish includes package names. Static completion scripts are
  available for bash, zsh, fish, PowerShell and Elvish from `selfie completion <shell>`, which
  `selfie --help` lists.

[0.1.0]: https://github.com/turboladen/selfie/releases/tag/v0.1.0
