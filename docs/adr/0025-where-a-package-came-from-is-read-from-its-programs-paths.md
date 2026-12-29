# 0025. Where a package came from is read from its programs' paths

Date: 2026-12-28

## Status

Accepted. Refines [0006](0006-command-output-contract.md) and
[0010](0010-a-package-selfie-could-not-answer-for-makes-the-run-found.md): a conflict between
installers is an answer, and `package list --conflicts` has a gap of its own.

## Context

A tool can be installed twice, or by a package manager other than the one its spec uses. The wrong
copy then runs, or an upgrade changes the copy nobody uses. selfie can say so only if it knows what
installed each program.

Options considered and rejected:

- **A command in each spec that prints the installers.** Its author repeats the same tests for every
  package and has to keep them in step with the install command, so most specs would have none.
  Whatever a login shell prints as it starts also reaches the command's output, where it reads as
  another installer.
- **Asking each package manager what it installed.** It takes a slow command for each manager, and
  none of them says which copy runs.
- **Taking the expected installer from `dependencies`.** A package can depend on `homebrew` and
  still install with a script, and one that installs with `brew` need not say so.
- **A command of its own for the answer.** It is one more fact about a package's state, which
  `package status` and `package list` already show.

## Decision

1. **A spec's `executables` names the programs to look for.** Without that key, selfie looks for one
   with the package's own name. An empty list says that the package installs none.
2. **selfie looks in every folder of the login shell's `PATH`, then in the folders installers
   usually use**: `/opt/homebrew/bin`, `/usr/local/bin`, `/home/linuxbrew/.linuxbrew/bin`, and
   `.cargo/bin`, `.bun/bin`, `.local/bin` and `go/bin` in the home directory. It follows each link
   to its file, so two links to one file are one copy.
3. **The path names the installer.** A path selfie does not recognize is shown as its folder.
4. **A copy that is part of macOS, or inside an app, counts only when there is no other.** macOS
   ships a copy of many tools, and an app can put its own folder on `PATH`. On Linux a copy in a
   system folder always counts, because that is where the system's package manager installs.
5. **A formula Homebrew does not link counts only when there is no other copy than those.** Homebrew
   leaves a formula that macOS also ships, such as `curl`, out of its shared folder. It is often
   there as another formula's dependency, so it says nothing beside a copy from another installer.
6. **The install command names the expected installers**, by the package managers it runs. One that
   runs none selfie knows, such as `curl … | sh`, names none.
7. **A package conflicts** when a program has copies from two installers, when a program came from
   an installer that the install command does not name, or when its programs came from different
   installers. An unrecognized folder alone is no conflict, and neither is a listed program that is
   missing: the check command decides whether a package is installed.
8. **Verdicts.** A conflict is an answer, so `package status`, `package list` and
   `package list --conflicts` stay Clean. When selfie cannot read the login shell's `PATH`, cannot
   search its folders within `command_timeout`, or finds a name in `executables` that is not a
   program's, the installer is unknown, with the reason. For `--conflicts` that is a gap and makes
   the run Found. For the other two it changes nothing, since the package's status was answered.

## Consequences

- A script that wants to act on conflicts reads the `package list --conflicts` output or the MCP
  tool's `conflicts_count`, since the exit code does not tell them apart.
- A package that installs no program, such as an app or a font, shows no installer.
- A package manager selfie does not know shows as a folder, and never as a conflict on its own,
  until selfie learns its path and its command.
- `package status` and `package list` read the login shell's `PATH` once in each run, also when no
  package has a check command.
