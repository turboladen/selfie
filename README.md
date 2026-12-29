<div align="center">
  <img src="assets/branding/selfie-logo-horizontal.svg" alt="selfie" width="300">

**A personal package manager that remembers how you like to install things.**

</div>

If you're a polyglot developer tired of remembering whether you installed `ripgrep` via homebrew,
`jq` via apt, or `prettier` via npm, selfie is for you. The challenge gets trickier when the same
tool is available via multiple package managers you're already using, and installing it one way
conflicts with your preferred setup. Define your installation preferences once, then let selfie
handle the details.

## Quick Navigation

### 🚀 Getting Started

- [**Installation**](#installation) - Get selfie up and running
- [**Quick Start**](#quick-start) - Your first package in minutes
- [**Documentation**](#documentation) - Complete guides and references

### 📖 Core Concepts

- [**Package Files Reference**](docs/package-files.md) - Complete package definition format
- [**Example Packages**](docs/examples/) - Ready-to-use package definitions
- [**Configuration Guide**](docs/configuration.md) - Environment setup and options
- [**Git Sync Guide**](docs/sync.md) - Syncing specs across machines
- [**Where the CLI and the MCP server differ**](docs/cli-and-mcp.md) - Prompts, flags and results

### 🎯 Real-World Usage

- [**Polyglot Developer**](docs/use-cases/polyglot-developer.md) - Individual developer workflow

## The Problem

As developers, we use tools from everywhere:

- `brew install ripgrep` on macOS, but `sudo pacman -S ripgrep` on Arch
- `npm install -g prettier` for Node tools, but `pip install black` for Python formatters
- `cargo install bat` for Rust tools, but `apt install fd-find` for system utilities
- **Package manager conflicts**: `yaml-language-server` is available via homebrew, but that would
  install Node.js via homebrew too, conflicting with your `fnm`-managed Node.js versions
- **Version managers**: You use `fnm` for Node.js, `uv` for Python, `rustup` for Rust, but some
  tools want to install language runtimes via the OS package manager
- Different commands for checking if things are installed
- Different approaches across team members and environments

## The Solution

Define your packages once, install them everywhere:

```yaml
# ~/.selfie/packages/ripgrep.yaml
name: ripgrep
description: Fast text search tool
homepage: https://github.com/BurntSushi/ripgrep

environments:
  macos:
    install: brew install ripgrep
    check: which rg

  arch-linux:
    install: sudo pacman -S ripgrep
    check: which rg

  ubuntu:
    install: sudo apt install ripgrep
    check: which rg
```

Then simply:

```bash
selfie package install ripgrep
```

Selfie knows your current environment and runs the right commands. No more remembering, no more
inconsistency.

A package can also carry its dotfiles, the packages it needs, the packages that go well with it, and
a command that says how it was installed:

```yaml
dotfiles:
  - source: ripgrep/ripgreprc # a file beside this spec, in ~/.selfie/packages/ripgrep/
    target: ~/.config/ripgrep/config

environments:
  macos:
    install: brew install ripgrep
    check: which rg
    installed_by: |
      brew list ripgrep >/dev/null 2>&1 && echo homebrew
      test -x ~/.cargo/bin/rg && echo cargo
      true
    dependencies: [homebrew] # installed first
    recommends: [bat] # installed after, and allowed to fail
```

`homebrew` and `bat` are packages too, each with a spec of its own. The
[example packages](docs/examples/) include `homebrew`. `selfie dotfiles deploy ripgrep` deploys the
dotfile, and `selfie package installed-by ripgrep` reports a conflict when ripgrep was installed any
other way than through Homebrew, one of its dependencies.

## Key Benefits

- **Memory**: Never forget how you prefer to install something on all environments you work in
- **Documentation**: Your package files serve as documentation of your choices
- **Dependency tracking**: Install dependencies (that you pick) automatically before main packages
- **Portability**: Package definitions work across your different machines
- **Flexibility**: Any shell command can be a package
- **Environment-aware**: Different installation methods for macOS, Linux, CI, work, home, etc.

## How Selfie Is Different

### Why not use existing package managers?

As a developer, you can't always get everything you need from one package manager:

- **OS package managers** (apt/yum/pacman/homebrew): Great for system tools, but often have outdated
  versions of development tools, and you lose control over language runtime versions
- **Language package managers** (npm/pip/gem/cargo): Essential for language-specific tools, but
  limited to their ecosystems and don't handle system dependencies
- **Specialized tools** like Mason (Neovim): Excellent for editor tooling, but tied to specific
  applications, limited package registry, and don't work outside their context out of the box
- **Universal solutions** (Nix/Guix): Powerful but complex, steep learning curve, and can conflict
  with existing workflows

### What makes selfie different?

Selfie is a **meta-package manager** that orchestrates your existing package managers based on your
preferences and environment. Unlike traditional package managers:

- **Personal**: You control installation methods and preferences
- **Simple**: Package definitions can be as simple as a name, an environment, and an install command
- **Multi-platform**: Same package definition works anywhere you can run a shell script: macOS,
  Linux, CI, k8s, VMs, etc.
- **Multi-manager**: Use homebrew, apt, npm, cargo, etc. in the same workflow
- **Flexible**: Works with any installation method, not just package repositories

The reality is you probably need multiple package managers, but remembering which tool comes from
where, and avoiding conflicts between them, is the real challenge. Selfie solves the "which package
manager?" problem without forcing you into a single ecosystem.

## Installation

### Supported platforms

selfie runs on macOS and Linux. Windows is not supported: nothing in this project builds or tests
it, parts of the test suite do not compile there, and dotfile deployment assumes Unix file
permissions throughout. A Windows build is not expected to work, and a green one would not mean
selfie had been verified on it.

### Release Binaries

Each [release](https://github.com/turboladen/selfie/releases) has two archives per platform:

- `selfie-<target>.tar.gz` holds the `selfie` command.
- `selfie-mcp-<target>.tar.gz` holds only `selfie-mcp`, the server that lets AI assistants use
  selfie. It is optional: `selfie` does not need it.

Set `target` to your platform:

| Platform             | `target`                    |
| -------------------- | --------------------------- |
| macOS, Apple silicon | `aarch64-apple-darwin`      |
| macOS, Intel         | `x86_64-apple-darwin`       |
| Linux, x86-64        | `x86_64-unknown-linux-gnu`  |
| Linux, arm64         | `aarch64-unknown-linux-gnu` |

```bash
target=aarch64-apple-darwin
binary=selfie # or selfie-mcp
url=https://github.com/turboladen/selfie/releases/latest/download
curl -fLO "$url/$binary-$target.tar.gz" -fLO "$url/$binary-$target.tar.gz.sha256"
```

Check the download before you unpack it. The checksum shows that the file arrived intact. The
attestation shows that this repository's release workflow built it, and needs the
[GitHub CLI](https://cli.github.com/), signed in:

```bash
shasum -a 256 -c "$binary-$target.tar.gz.sha256" # or sha256sum -c
gh attestation verify "$binary-$target.tar.gz" --repo turboladen/selfie
```

Then put the binary in a directory on your `PATH`:

```bash
tar -xzf "$binary-$target.tar.gz"
mkdir -p ~/.local/bin
install -m 755 "$binary-$target/$binary" ~/.local/bin/
```

The Linux binaries need glibc 2.34 or newer, which Debian 12, Ubuntu 22.04 and RHEL 9 have. On an
older system, or one that uses musl such as Alpine, they do not run. The macOS binaries are not
notarized, so macOS may refuse to open one you downloaded with a browser. Downloading with `curl`,
as above, avoids that.

### From Source

Building selfie needs [Rust](https://rustup.rs) 1.95 or later and a C linker, such as the one in
Xcode's command line tools or Debian's `build-essential`. `selfie sync` needs git 2.25 or later.

```bash
git clone https://github.com/turboladen/selfie.git
cd selfie
cargo install --path crates/cli --locked
```

### MCP Server (for AI assistants)

The MCP server is optional and has its own [release archive](#release-binaries),
`selfie-mcp-<target>.tar.gz`. To build it from source instead:

```bash
cargo install --path crates/mcp-server --locked
```

See the [MCP server README](crates/mcp-server/README.md) for setup with Claude Desktop, Claude Code,
Cursor, etc.

### Verify Installation

```bash
selfie --help
```

### Shell Completion (Optional)

`selfie completion <shell>` prints a completion script for `bash`, `zsh`, `fish`, `powershell` or
`elvish`. Run the lines for your shell, then start a new one.

```fish
# fish
mkdir -p ~/.config/fish/completions
selfie completion fish > ~/.config/fish/completions/selfie.fish
```

```bash
# zsh
mkdir -p ~/.zfunc
selfie completion zsh > ~/.zfunc/_selfie
echo 'fpath=(~/.zfunc $fpath); autoload -U compinit && compinit' >> ~/.zshrc
```

```bash
# bash (on macOS, use ~/.bash_profile in place of ~/.bashrc)
selfie completion bash > ~/.selfie-completion.bash
echo 'source ~/.selfie-completion.bash' >> ~/.bashrc
```

These scripts complete commands and flags. To complete package names too, use the
[dynamic completions](docs/getting-started.md#1-set-up-shell-completion-optional) instead.

## Quick Start

1. **Install the selfie CLI** (see [Installation](#installation) above)

2. **Create your config file:**
   ```bash
   # Create the config directory
   mkdir -p ~/.config/selfie

   # Create your config file with your preferred settings
   cat > ~/.config/selfie/config.yaml << EOF
   # Your current environment (use whatever makes sense for you)
   environment: "macos"  # or "linux", "ubuntu", "work", "home", etc.

   # Where to store your package definition files
   package_directory: "~/.selfie/packages"
   EOF

   # Create the package directory, then verify your config is valid
   mkdir -p ~/.selfie/packages
   selfie config validate
   ```

3. **Create your first package:**
   ```bash
   selfie spec create ripgrep --interactive
   ```

4. **Install it:**
   ```bash
   selfie package install ripgrep
   ```

5. **Deploy dotfiles** (if your package has a `dotfiles` section):
   ```bash
   selfie dotfiles deploy ripgrep
   ```

   `selfie package install ripgrep --deploy-dotfiles` does both steps in one run.

## Exit codes

Every `selfie` command exits with one of these codes. Scripts and CI steps should branch on them
rather than on output text.

| Code  | Meaning                                                                                                                           |
| ----- | --------------------------------------------------------------------------------------------------------------------------------- |
| `0`   | Clean: the command did what it was asked and found nothing to report.                                                             |
| `1`   | Failed: an error, **a refusal**, a declined prompt, or a run that ends without a result.                                          |
| `2`   | Usage: the command line could not be parsed or gave `sync push` a blank `--message`, or a command had to ask and had no terminal. |
| `3`   | Found: the command finished with **something to report**: a finding, or a package it could not answer for.                        |
| `130` | Canceled (Ctrl+C). This is the usual `128 + SIGINT` value.                                                                        |

A command that has to ask a question and has no terminal to ask on, as in a script, a pipe or a CI
job, does not wait for an answer: it exits `2` and names on stderr the flag or command that does the
same thing without asking. The one exception is `dotfiles deploy`'s conflict prompt, which without a
terminal skips the conflict and reports it. Ctrl+C at a prompt exits `130`.
`spec create --interactive` asks last whether to open the editor, after the spec is written: if the
terminal fails before you answer, the run exits as the create did.

A failure outranks a finding: a command that refused part of its work exits `1` even if it also
found something. A code is never renumbered or reused. A new one takes the next free value from `3`
to `63`; `64` to `78` (the `sysexits.h` codes) and `126` and up (reserved by shells) are never used.

### What each command reports

| Command                             | Clean (`0`)                                                                                                        | Found (`3`)                                                                                                                                                                                                                               | Failed (`1`)                                                                                                                                                                                                                                                                      |
| ----------------------------------- | ------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `dotfiles deploy`                   | deployed, up to date, or conflicts skipped                                                                         | never                                                                                                                                                                                                                                     | a refused entry; a failed entry; an error; a write that could not be recorded                                                                                                                                                                                                     |
| `dotfiles drift`                    | in sync; a target that matches with no record of a deploy; nothing deploys on this machine                         | drift; an entry never deployed; an orphaned target; the orphan check could not finish and said why                                                                                                                                        | a refused entry; an error                                                                                                                                                                                                                                                         |
| `package list`                      | every row answered                                                                                                 | a row selfie could not answer for: a check with no answer, a spec that does not parse, or a refused spec ([ADR 0010](docs/adr/0010-a-package-selfie-could-not-answer-for-makes-the-run-found.md))                                         | an error in selfie; an error                                                                                                                                                                                                                                                      |
| `dotfiles list`                     | no spec refused or unreadable                                                                                      | a spec refused or unreadable; the listing still shows what it could read                                                                                                                                                                  | an error                                                                                                                                                                                                                                                                          |
| `dotfiles track`                    | tracked; already tracked                                                                                           | never                                                                                                                                                                                                                                     | declined (Esc, or a blank name); an entry that can never be deployed; two or more specs track the file; an error                                                                                                                                                                  |
| `package status`                    | the package and each dependency answered                                                                           | the package or a dependency selfie could not answer for ([ADR 0010](docs/adr/0010-a-package-selfie-could-not-answer-for-makes-the-run-found.md))                                                                                          | the package cannot be looked up or is refused; an error in selfie; an error                                                                                                                                                                                                       |
| `package install`                   | installed, including when a recommended package failed (warned)                                                    | the package's or a dependency's check gave no answer after its install command succeeded: it timed out, or its result could not be read ([ADR 0010](docs/adr/0010-a-package-selfie-could-not-answer-for-makes-the-run-found.md))          | an install command failed; the package's or a dependency's check still says not installed, could not start, or could not enter its working directory after its install command succeeded ([ADR 0010](docs/adr/0010-a-package-selfie-could-not-answer-for-makes-the-run-found.md)) |
| `package install --all`             | every missing package installed; nothing was missing; a package with no check command is left out                  | a package left out because its check gave no answer or its spec could not be used; one that installed and whose check then gave no answer ([ADR 0023](docs/adr/0023-a-bulk-install-tries-each-package-once-and-follows-no-recommends.md)) | a package failed, or was not tried because one it needs failed; with `--dry-run`, a missing package that cannot be installed here                                                                                                                                                 |
| `package install --deploy-dotfiles` | the install and the deploy are both clean; a skipped conflict is clean, and so is a package left out of the deploy | the install would exit `3` without the flag, and the deploy did not fail                                                                                                                                                                  | the install would exit `1` without the flag; a refused or failed entry; an error in the deploy                                                                                                                                                                                    |
| `package check`                     | the check command exited 0                                                                                         | the check command exited non-zero, for any reason (not installed)                                                                                                                                                                         | no check command; selfie's own timeout; the command could not be started                                                                                                                                                                                                          |
| `package installed-by`              | no conflict                                                                                                        | a conflict; not installed                                                                                                                                                                                                                 | the installed-by command exited non-zero; no installed-by command                                                                                                                                                                                                                 |
| `package installed-by --all`        | every package checked clean; a package with no installed-by command is skipped                                     | a conflict; not installed                                                                                                                                                                                                                 | an installed-by command exited non-zero; a spec left out, such as a name two files claim                                                                                                                                                                                          |
| `spec validate`                     | no warnings                                                                                                        | warnings                                                                                                                                                                                                                                  | errors; the spec does not parse                                                                                                                                                                                                                                                   |
| `config validate`                   | no warnings                                                                                                        | warnings, including unrecognized keys                                                                                                                                                                                                     | errors; the file cannot be loaded                                                                                                                                                                                                                                                 |
| `spec create`                       | created                                                                                                            | never                                                                                                                                                                                                                                     | declined at the "already exists" menu; an error                                                                                                                                                                                                                                   |
| `spec edit`                         | opened; created and opened                                                                                         | never                                                                                                                                                                                                                                     | declined creating a new spec; an error                                                                                                                                                                                                                                            |
| `spec remove`                       | removed                                                                                                            | never                                                                                                                                                                                                                                     | declined; an error                                                                                                                                                                                                                                                                |
| `sync status`                       | the repository and any drift reported                                                                              | never                                                                                                                                                                                                                                     | the drift check refused a spec, package or entry; the drift check could not run; an error                                                                                                                                                                                         |
| `sync push`                         | pushed; nothing to push                                                                                            | never                                                                                                                                                                                                                                     | an error                                                                                                                                                                                                                                                                          |

A configured command's exit status is all selfie knows about it. Your shell reports a command killed
by a signal as an ordinary non-zero status, so a check that was killed reads as "not installed". A
check that exits 127 or 126, a POSIX shell's or fish's codes for a command it could not find or
execute, also reads as "not installed", and says which. An installed-by check reports "not
installed" when its command exits 0 and prints no installer; an installed-by command that exits
non-zero is a failure. An informational note, such as the one saying `dotfiles deploy` runs a spec's
commands, never makes a run exit `3`.

`selfie dotfiles deploy <name>` matches the name against package file names, ignoring case, the same
way `selfie package install` does. A name that matches no package, names a package file that could
not be loaded, or is claimed by several package files (such as `bat.yml` and `bat.yaml`), is a
failure and exits `1` with nothing deployed. Without a name, such a set of files is refused,
counted, and the rest of the run carries on, when one of them failed to parse or declares dotfiles
for the current environment; a set that would deploy nothing here is left to
`selfie package install` to refuse. A named package that declares no dotfiles for the current
environment says so and exits `0`: there is nothing to deploy on this machine.

`selfie dotfiles drift <name>` and `selfie dotfiles list <name>` match a name the same way, and fail
the same way for one they cannot use. A drift check of one spec exits by what it found in that spec
alone: another spec selfie could not use, or refuses whole, is named in a warning and not counted.
When the spec has no dotfiles for the current environment, the check says so. It then exits `0`,
unless a target last deployed from that spec is now an orphan, or the check could not tell, which
exits `3`. A listing covers every environment, so it says a spec has no dotfiles only when it
declares none at all.

### A refusal is not a success

`selfie dotfiles deploy` exits `1` when it declines to deploy an entry, even though the rest of the
run succeeded and the command reports itself as completed. Selfie refuses an entry when it cannot
deploy it safely or unambiguously — an unrecognized key in the entry, a target it will not write to
(a symlink, whether or not its content already matches, a path outside your home directory, or a
path below something that is not a directory), a target it cannot read, or a source file that is
missing or that it cannot read. Each refusal is named in the output, and the summary line counts
them:

```
Dotfiles deployed in environment 'macos': 2 deployed, 1 up to date, 0 conflict(s), 1 refused
```

An entry whose deploy selfie started and could not finish fails rather than being refused: the
commands that produce a secret-bearing entry failed, the copy of the old target could not be kept,
the write failed, or the target's mode could not be set. Each failure names the package, the entry's
target and what selfie was doing, and the summary counts failures after refusals, only when there
are some (`1 refused, 1 failed`). A failure also exits `1`.

Whole packages are refused too, when the problem is in the file rather than in one entry: any
unrecognized key at the top level or in the environment being used, a package file selfie could not
re-read to check for one, or a package-directory spec that declares no environment. See
[Package Files](docs/package-files.md#the-same-rule-applies-to-a-packages-top-level-keys).

`selfie package install`, `check` and `installed-by` refuse the same files, and exit non-zero rather
than running a command the file's author did not write — a key hiding `environments:` costs them the
very mapping they take that command from. Each was given one package name, so a refusal leaves them
nothing to do.

`selfie dotfiles drift` follows the same rule for an entry it did not compare: an entry a deploy
would refuse, a source that escapes the package directory or cannot be read, and a target that is a
symlink, a fifo, socket or device node, a directory, below something that is not a directory, or
that it cannot read are refusals, and the check exits `1`. A secret-bearing entry is not a refusal:
drift reports it as not verifiable, since checking it would run its commands, and counts it apart.
That includes one whose target is a symlink. A dotfiles directory that exists but cannot be listed
counts as one refusal for `selfie dotfiles deploy` and `selfie dotfiles drift` without a name. Every
standalone dotfile in it was part of the run and none could be read, while the package dotfiles
still deploy or are still checked. A package file that cannot be loaded counts the same way, one
refusal each, since nothing it declares was deployed or checked: every such file in the package
directory, and one in the dotfiles directory unless the package directory already has a spec of that
name, which it only warns about.

Two things are deliberately **not** refusals, and neither of them makes the exit code non-zero:

- **A skip.** The entry was already in sync, so there was nothing to do. A symlinked target is not a
  skip even when its content matches: selfie does not read through the link to find out, and refuses
  it.
- **A conflict.** The target exists, is untracked, and differs from the repository file. Selfie
  leaves it alone and reports it, because overwriting it is your decision — see
  [Dotfiles](docs/package-files.md#dotfiles). When you do decide to overwrite, selfie copies the
  content it displaced under `state_directory` first and names the copy, so the decision is
  reversible — see [What an overwrite keeps](docs/package-files.md#what-an-overwrite-keeps).

`selfie dotfiles deploy --dry-run` follows the same rule: a refusal it can predict without writing
anything is still reported, and still exits `1`. A preview whose job is to tell you what
`dotfiles deploy` would do must not report success for a run that would refuse.

The MCP server applies the same contract: a refusal comes back as an error result with
`"status": "refused"`, so an assistant is not told the deploy worked. A result that could not answer
without refusing anything, such as an installed-by check whose command failed, is an error result
with `"status": "failed"`. A finding is a successful call with `"status": "found"`, and a canceled
operation an error result with `"status": "canceled"`. Every result also carries `outcome`:
`"clean"`, `"found"` or `"failed"`, or `"canceled"` for a canceled operation.

An MCP validation issue gives its place in the file as `line` and `column`, both null when it has
none. Each `validation_result` row carries the `path` of the spec file it is about and that spec's
own `outcome`, in the same three words.

## Documentation

### Complete Documentation

- [**Getting Started Guide**](docs/getting-started.md) - Detailed setup and first steps
- [**Configuration Guide**](docs/configuration.md) - Environment setup and options
- [**Package Files Reference**](docs/package-files.md) - Complete package definition format
- [**Git Sync Guide**](docs/sync.md) - Syncing specs across machines
- [**Where the CLI and the MCP server differ**](docs/cli-and-mcp.md) - Prompts, flags and results
- [**Example Packages**](docs/examples/) - Ready-to-use package definitions
- [**Testing in containers**](docs/containers.md) - Run the test suite on Debian and Alpine

### Use Cases

- [**Polyglot Developer**](docs/use-cases/polyglot-developer.md) - Managing tools across homebrew,
  npm, pip, cargo, etc.

### Documentation Structure

```
docs/
├── getting-started.md           # Installation and first steps
├── configuration.md             # Setup and configuration options
├── package-files.md             # Package definition reference
├── sync.md                      # Syncing specs and dotfiles with git
├── cli-and-mcp.md               # Where the CLI and the MCP server differ
├── containers.md                # Running the tests on Debian and Alpine
├── use-cases/                   # Real-world scenarios
│   └── polyglot-developer.md    # Individual developer workflow
└── examples/                    # Example package definitions
    ├── README.md                # Guide to examples
    ├── homebrew.yaml            # Dependency of the macOS examples
    ├── ripgrep.yaml             # Multi-platform text search tool
    ├── node.yaml                # Node.js with version management
    ├── docker.yaml              # Container platform setup
    └── ...                      # More tool examples
```

## Help and Support

### CLI Help

Every command has built-in help:

```bash
selfie --help                    # Main help
selfie spec --help               # Spec (definition) commands
selfie package --help            # Package (runtime) commands
selfie dotfiles --help           # Dotfile deployment, inspection and tracking
selfie sync --help               # Git sync operations
selfie spec create --help        # Specific command help
```

### Debugging

Use verbose mode for detailed output:

```bash
selfie --verbose package install package-name
```

### Common Issues

- **Permission errors**: Check if install commands need `sudo`. Do not reach for
  `sudo selfie dotfiles deploy` when a dotfile target is unwritable — selfie refuses it, because the
  run has no per-entry privilege scope and would write every `~/` entry as that user too. See
  [Configuration](docs/configuration.md#running-under-sudo).
- **Command not found**: Verify PATH includes tool installation locations
- **Package validation fails**: Use `selfie spec validate package-name`
- **Configuration issues**: Run `selfie config validate`

### Community

- **Issues**: Ask questions, report bugs and request features in [GitHub Issues](../../issues)
- **Contributing**: Open an issue before a large change so the approach can be agreed first

## Status

selfie 0.1.0 is the first release. The features below work and are covered by tests. The file
formats and command output may still change before 1.0. The [changelog](CHANGELOG.md) lists what the
release contains.

### What works

- **Packages**: install, check, list, status and installed-by, with dependencies, recommended
  packages and different commands for each environment.
- **Package files**: create, edit, search, inspect, validate and remove.
- **Dotfiles**: deploy, track, list and check for drift. selfie reports a file you changed as a
  conflict, with a diff, and overwrites it only when you accept that or pass `--yes`, which leaves a
  secret-bearing file, or one whose entry is [private](docs/package-files.md#private-entries),
  alone. It [keeps a copy](docs/package-files.md#what-an-overwrite-keeps) of an ordinary dotfile's
  old content. An entry's `mode` sets the permissions of its target.
- **Secrets in dotfiles**: content from a command, or from a template with named values, resolved at
  deploy time. selfie stores none of it in its state or backups.
- **Git sync**: push with one commit per package, fast-forward pull, and status.
- **MCP server**: tools for AI assistants covering the same areas. See its
  [README](crates/mcp-server/README.md).

### Known limitations

- **Packages**
  - selfie does not upgrade or uninstall packages.
  - There are no package groups, and `package install` has a dry run only with `--all`.
  - Commands shared by several environments have to be repeated, or reused through YAML anchors.
  - selfie reads one package directory, and does not look in its subdirectories for specs.
- **Package files**
  - Commands that rewrite a spec, such as `dotfiles track --package` and the MCP update tools, drop
    its comments and anchors. `spec edit` leaves them alone.
- **Dotfiles**
  - selfie deploys by copying. It does not create symlinks, and it refuses to write through one.
  - A `source` file has to be UTF-8 text. A
    [`command` entry](docs/package-files.md#a-source-has-to-be-utf-8-text) can deploy a binary file.
  - Drift checks cannot verify a file whose content comes from a command.
  - selfie reports a deployed file that no entry deploys to, and never deletes it.
- **Git sync**
  - `sync pull` needs the branch to have an upstream, and diverged branches have to be merged with
    git.
  - Commits made by `sync push` do not run git hooks.
  - Git operations have no timeout, so an unresponsive remote can hang a push or pull.
  - New files are missed when git's `status.showUntrackedFiles` is set to `no`.
- **Shells**
  - Commands run through your login shell, and bash, zsh and fish are fully supported. Under Elvish
    no command runs. Under xonsh and PowerShell, dotfiles whose content comes from a command do not
    deploy. See
    [how selfie picks a shell](docs/package-files.md#working-directory-and-output-handling).

### Platform support

| Platform | Support                                                         |
| -------- | --------------------------------------------------------------- |
| macOS    | Supported. selfie is developed on it; CI does not run on it.    |
| Linux    | Supported. CI builds and tests every change on Ubuntu.          |
| Windows  | Not supported. See [Supported platforms](#supported-platforms). |

## Contributing

Found a bug or want to contribute? Check out the [issues](../../issues) or submit a pull request.

## License

Licensed under the [MIT License](LICENSE).
