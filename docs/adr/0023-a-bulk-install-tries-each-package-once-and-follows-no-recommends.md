# 0023. A bulk install tries each package once and follows no recommends

Date: 2026-12-28

## Status

Accepted. Refines [0006](0006-command-output-contract.md) and
[0010](0010-a-package-selfie-could-not-answer-for-makes-the-run-found.md) with a row for
`package install --all`, and
[0011](0011-an-install-run-settles-each-package-once-and-installs-recommends-in-order.md) §3 and §5
for that command only. An install of one named package is unchanged.

## Context

`selfie package install --all` installs every package in the environment whose check says it is not
installed. Each has a dependency graph of its own, and the graphs overlap heavily: most packages
need the same package manager.

0011 decides how one named package and its recommends share what they settle. It never records a
failure, so the next graph that needs a failed package runs its commands again. A root has a handful
of recommends, so that costs little. A bulk run has as many graphs as there are missing packages. On
a new machine where the package manager's installer fails, retrying would run that installer once
for every package that needs it, and could ask for a password each time.

Options considered and rejected:

- **Retry a failure for every graph, as 0011 does.** A brief network failure can pass within the
  run. It also repeats a lasting failure, and its output, tens of times.
- **Stop at the first failure.** One package that cannot be installed here would keep every other
  from installing.
- **Follow recommends.** A recommend with an entry for the environment is one of the packages the
  run already covers. Following it as well would report one failure twice, as a warning and as a
  failure.

## Decision

1. **The checks run first, and decide what the run installs.** It installs the packages whose check
   says not installed, in alphabetical order, each with its dependencies first, one at a time. A
   package's check runs again just before its install, since an earlier install in the run may have
   provided it.
2. **Each package is tried at most once, failures included.** A package that needs a failed one is
   not tried, and names the package that failed. A run goes on past a failure to every package that
   does not need it.
3. **Recommends are not followed.** `--no-recommends` with `--all` is a usage error. A circular
   dependency that runs through a recommend still fails its packages, since an install of any one of
   them by name refuses it and `spec validate` reports it as an error.
4. **A package the checks did not find missing installs only as a dependency.** That is one with no
   check command, or one whose check gave no answer. It is treated as an install of one package
   treats it, and reported apart from the packages the run was asked for.
5. **A package with no check command is named and never changes the exit code.** The spec decides
   there is nothing to check, which 0010 §1 calls answered.
6. **Verdicts.** Any package that failed or was not tried makes the run Failed. Otherwise a gap
   makes it Found. The gaps are the rows `package list` could not answer for, less those the run
   then settled, and each package that installed and whose check then gave no answer. Everything
   else is Clean, including a run with nothing to install.
7. **`--dry-run` runs the checks and no install command.** It names what would install, in order,
   and is Failed when a missing package cannot be installed here. It works only with `--all`.
8. **Every package gets a line of its own**, so a run prints no "installed earlier in this run"
   line.

## Consequences

- A failure that would have passed on a second try leaves the packages that need it for the next
  run. Running the command again tries only what is still missing.
- A bulk run is slower than one that installs independent packages together. Package managers
  serialize on their own locks, as 0011 says.
- A package with no check command is never installed by a bulk run unless another package needs it.
- A repository with a spec that does not parse keeps the exit code at 3 after every install
  succeeds, as it keeps `package list` at 3.
