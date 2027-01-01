# 0024. An install that deploys dotfiles is two operations

Date: 2026-12-30

## Status

Accepted. Refines [0006](0006-command-output-contract.md) for `package install --deploy-dotfiles`,
and leaves [0011](0011-an-install-run-settles-each-package-once-and-installs-recommends-in-order.md)
and [0023](0023-a-bulk-install-tries-each-package-once-and-follows-no-recommends.md) as they are.

## Context

`selfie package install --deploy-dotfiles` installs packages and then deploys their dotfiles. The
deploy needs to know what the install came to for every package it met, and that includes packages
whose own failure is not the run's failure, such as a recommend's dependency.

An install can end in many ways: a graph that does not resolve, a check that refuses it, an install
command that fails, a recommend that does any of these, a cancel. A result that has to describe both
the install and the deploy for each of those has more cases than either, and a cancel of one has
nowhere to put what the other had finished.

Options considered and rejected:

- **One operation whose result holds both.** Every adapter then handles a third kind of result, and
  a cancel during the deploy discards the install's result, since a canceled operation has none.
- **The adapter runs an install and then `dotfiles deploy`.** Each adapter would work out from
  events which packages to deploy, and the CLI and the MCP server could answer differently.

## Decision

1. **The install and the deploy are two operations, each with its own events and result.** The
   install reports exactly what it reports without the flag. One port starts both, and holds back
   the deploy until the install has ended.
2. **The install keeps one record of each package it read**, and in it the strongest thing learned
   of a package stands: a later check that answers replaces an earlier one that did not. Of two
   definite answers the later stands, so a package that one check found installed and a later one
   found missing is left out. A check that gave no answer replaces nothing, so a package that an
   earlier check found installed is still deployed. The deploy and the list of packages left out
   both derive from that record and from nothing else.
3. **The record is handed over just before the install's result is sent.** An install that was
   canceled, was refused or read no spec hands over none, and no deploy starts. In every other case
   the deploy starts, so that the packages left out, and a package directory it cannot read, are
   always reported in one place.
4. **A package is identified by its spec's file name, ignoring case.** Names that differ only in
   case are one package from the moment they enter the record, and it is shown as its file spells
   it.
5. **Dependencies deploy first.** The order comes from the dependencies in the specs the deploy
   reads, following a chain through packages it does not deploy, and then from the names. The order
   the install met the packages in plays no part.
6. **Each package left out is named with a command that deploys its dotfiles.** For one that is not
   installed, that is the same install again without `--dry-run`, which installs and deploys. For
   one whose check could not answer, it is `selfie dotfiles deploy <name>`. An operation carries
   what its install was asked for, so that any command selfie offers to run it again asks for the
   same.
7. **A deploy that no package reached says that no dotfiles were deployed, and why.** It never
   reports a count of zero, which reads as a deploy that went well.
8. **The exit code is the worse of the two**, by the ranking in 0006, where a cancel is worst. The
   MCP result holds each operation's result as its own tool gives it, and `status` and `outcome` are
   the worse of the two.
9. **Under sudo the install is refused before it starts**, since a run that installs and then
   refuses to write the dotfiles has done half of what was asked.

## Consequences

- A cancel during the deploy leaves the install's result printed, and exits `130`.
- A cancel that lands after the last package has installed and before the install's result is sent
  still discards that result, with the flag and without it.
- The MCP protocol gives a canceled call no response, so an assistant that cancels during the deploy
  does not receive the install's result.
- The deploy reads the specs again after the install, so it sees what the install commands changed.
  A spec that an install command removed is reported and fails the deploy.
- A command that selfie offers repeats the global options the run was given, such as
  `--package-directory`, by
  [0014](0014-a-displayed-texts-kind-is-decided-where-the-cli-receives-it.md) §9.5.
