## What this is

A CLI (`selfie-cli`) over a backing library (`selfie`) for managing packages and dotfiles across
machines and operating systems.

## Commands

```bash
just check                                     # Run every CI gate, in order (see below)
just ci                                        # The same gates without writing, plus hack: run it before a push
just coverage                                  # Line coverage summary (cargo-llvm-cov); local, about weekly
just test-lib                                  # Test library only, the canonical form
just test-cli                                  # Test the CLI and selfie-escape
just test-mcp                                  # Test MCP server only
just build                                     # Build all crates
just test                                      # Run all tests
just hack                                      # Check selfie with each of its features on its own
just test-no-mocks                             # Run selfie's unit tests with with_mocks off
just clippy                                    # Lint with -D warnings, the CI form (see below)
just docs-check                                # Build the docs with warnings as errors
just typos                                     # Spell-check the tree
just deps-check                                # Check dependencies against deny.toml (needs cargo-deny and network)
just fmt                                       # cargo fmt + dprint fmt (Markdown/YAML)
just fmt-check                                 # Verify both without modifying
cargo run -p selfie-cli -- <args>              # Run the CLI (from workspace root)
just install                                   # Install the CLI and MCP server, built with the tested Cargo.lock
just sandbox-run <args>                        # Run the CLI against a throwaway sandbox (see below)
just percommit <base>                          # just clippy on every commit below the tip
just mutate <spec.toml>                        # Mutation runner (crates/xtask/README.md)
just clean-scratch [days]                      # Delete scratch idle for that many days (default 3)
```

CI runs these same recipes (`.github/workflows/ci.yml`, and `deps-check.yml` for `just deps-check`),
so `Justfile` is the one place a gate's command is written. Change a gate there, never in the
workflow. Five gate commands come with a catch:

- `cargo clippy --all-targets` **does not fail on warnings**, so it lets work pass locally that CI
  rejects. CI runs `cargo clippy --workspace --all-targets -- -D warnings`, and without
  `--workspace` a bare run skips `xtask` and `test-common`. Use the CI form when running clippy
  directly; `just check` already does.
- `cargo test -p selfie` takes no feature flag — `just test-lib` is the canonical form. Selfie's own
  unit tests need no feature of their own, because their mocks are gated `any(test, ...)`.
  `test-common`, a dev-dependency of every selfie test build, unit and integration alike, compiles
  only because `crates/test-common/Cargo.toml:7` requests `features = ["with_mocks"]`. **Do not drop
  that line**, or the build fails inside `test-common` with an error naming a crate you did not
  touch. `.claude/rules/architecture.md` explains the mechanism. Instructions that prescribe a
  `--features with_mocks` flag are out of date; the flag is unnecessary.
- **A bare `cargo build` builds only the CLI, the MCP server and `selfie`.** The root `Cargo.toml`
  sets `default-members` so that `test-common`, whose `selfie[with_mocks]` dependency would put
  mocks in the binaries, is not built with them. `just build` fails when any artifact it builds
  carries `with_mocks`. Anything that has to cover `xtask` and `test-common` too passes
  `--workspace`, as `just clippy` and `just test` do; a bare `cargo test` skips their tests. The
  test recipes build into a `test` directory under cargo's target directory, so that the test build,
  which does use `with_mocks`, never overwrites the binaries in `target/debug`. A bare `cargo test`
  does, so use the `just test-*` recipes.
- **`just hack` edits the `Cargo.toml` files while it runs** (`--no-dev-deps`), so any other cargo
  command in the same tree fails with "unlinked crate" errors. To run gates in parallel, give `hack`
  its own copy of the tree, and give each lane its own `CARGO_TARGET_DIR`.
- **Any cargo command in this repo waits on `target/`'s lock.** A `cargo-watch` the maintainer is
  running, or another agent's build, holds it — and `just check` then stalls silently rather than
  failing, so a ten-minute wait is indistinguishable from a slow compile. Point `CARGO_TARGET_DIR`
  at a directory under `~/.cache/selfie-scratch/` to take a lock of your own, and reuse it for every
  run in that worktree: a fresh directory is a cold build each time. Only a `git archive` copy needs
  a fresh one, for the reason `.claude/rules/commits.md` gives. Every other scratch directory goes
  there too: archives, binary-diff builds, `--work-dir`s. `just clean-scratch` deletes anything
  there idle for three days, and `just mutate` and `just percommit` run it first. A directory a run
  creates anywhere else is never cleaned up.

  That trades one hazard for another, and the second one lies. A target directory reused across runs
  makes `cargo doc` exit 101 complaining that it could not remove `doc/selfie` because the directory
  is not empty — that is the previous run's output, not a broken doc comment. `just docs-check`
  deletes it before building; when running `cargo doc` by hand, delete `$CARGO_TARGET_DIR/doc` first
  rather than reporting a failure it did not find.

### Running the binary by hand

`cargo run -p selfie-cli -- <args>` reads **your** config and writes **your** home directory. Path
flags do not close every route: a `~` dotfile target resolves against `HOME` whatever you pass, and
so does the deploy-state fallback whenever no `state_directory` is configured and no
`--state-directory`. Use `just sandbox-run <args>`, which mints a throwaway `HOME`, and
`sandboxed_command` in `crates/cli/tests/common.rs` for tests. Neither sandboxes **execution** —
`install`, `check` and `installed_by` commands, and any `command:` dotfile source, still run for
real on this machine, so fixtures must use inert commands such as `true` or `echo`.

An empty or unset `HOME` is not a sandbox: Rust's home lookup falls back to `getpwuid`, so selfie
reads **your** real config. Any run that changes `HOME` also sets `SELFIE_CONFIG_DIR` and
`XDG_CONFIG_HOME` to sandbox paths.

`just sandbox-run` mints a **new** `HOME` per invocation and never reuses one, and leaves it behind
under `TMPDIR` for inspection, where `just clean-scratch` deletes it after three idle days. Nothing
carries over between calls: `just sandbox-run dotfiles deploy` followed by
`just sandbox-run dotfiles drift` reads an empty deploy state, because the second run is a different
machine as far as selfie is concerned. One invocation runs exactly one selfie command, arguments
passed through verbatim, so to watch state change, drive the binary against the printed sandbox
directory yourself.

Both `just sandbox-run` and `.claude/skills/run-selfie/driver.mjs` pin `SHELL=/bin/sh`, so neither
can show shell-dependent behavior. Run the binary under `env -i` with your own `SHELL`, pointed at a
stub script that logs its argv rather than a real csh.

### Pre-commit checklist

Before every commit (unless instructed otherwise), run `just check` and fix any issues. It runs
`fmt`, `typos`, `clippy`, `build`, `test` and `docs-check`, in that order, stopping at the first
failure. It leaves out `hack`, which checks selfie with and without its one feature and is the
slowest step, and `test-no-mocks`, which runs selfie's unit tests with `with_mocks` off. CI runs
both. Run both locally when a change touches a feature gate or adds a test double: a mock gated on
the feature alone fails only under `just test-no-mocks`. It also leaves out `deps-check`, which
checks advisories, duplicate versions, licenses and sources and needs the network; CI runs it, and
it is worth running locally after any change to `Cargo.toml` or `Cargo.lock`. `Justfile` is the
source of truth for these gates — do not retype the commands. Its `fmt` step rewrites files, so
commit after it runs, then check `git status` for its output.

It needs `typos` on `PATH` (`cargo install typos-cli`), and `just hack` needs `cargo-hack`; the
recipes fail with that instruction when either is missing. Passing it means every CI job's command
except `hack` and `test-no-mocks` passed here. The two things CI pins that the local run does not
are tool versions: `typos` (the crate-ci action) and `dprint`, which CI installs at the version
named in `.github/workflows/ci.yml`. A wrap that local `dprint` accepts and CI rejects means the two
binaries differ; match CI's version rather than rewording the sentence.

### Running `/code-review` and dep bumps

- **`/code-review` forks with the _session's_ cwd, not the worktree you are thinking about.** Put
  the checkout on the target branch first, or pass an explicit target; with `--fix` it edits
  whatever tree it landed in. It once reviewed an already-merged branch 42 commits behind `main`.
- **A `/code-review` launched by a teammate reports to the lead's session, not the teammate.** The
  lead relays the findings; a teammate waiting on its own notification waits forever.
- **CI's toolchain runs ahead of local.** `main` can go red with no code change. Run
  `rustup update stable`, then check clippy against a pristine `git archive` of `origin/main` to
  tell a toolchain break from your own.
- **A `failure` on a `main` CI run can be the `macos` job canceled by the next push.** Read
  `gh run view <id> --json jobs` before treating it as a broken build.
- **A dep bump needing code migration does not go on the dependabot branch** — it force-pushes over
  you. Open your own branch carrying the bump plus the migration, with `Closes #<N>` in the body.

`dprint fmt` reformats every Markdown and YAML file in the repo, not just the ones you edited.
Commit that: unformatted files anywhere are a miss, and the fix belongs in whatever PR finds it.

### Documentation rule

When adding user-facing features, update `docs/` before considering the feature complete:

- `docs/package-files.md` — New YAML fields or behaviors
- `docs/configuration.md` — New config settings
- `README.md` — Status section and examples

Prose uses **US spelling** — behavior, serialized, normalization, judgment. `typos` runs with
`locale = "en-us"`, so it rejects most British forms, but it accepts the British forms of the verb
"cancel"; `_typos.toml` rejects those by hand. Any other British form the locale accepts still
passes.

`typos` also rejects a **deliberate** misspelling in a fixture, which unknown-key tests need — this
paragraph tripped it once already. Probe with `echo <word> | typos -` and pick one it does not know
(`audt` passes; a transposed `check` does not) rather than widening `_typos.toml`. Misspelling a
_required_ field is the wrong fixture anyway — that fails the parse; only optional keys fail
silently.

## Guidelines

When generating code, use Rust's `stdlib` when possible, `tokio` when async makes sense, and common
third-party libraries. Use the `console` and `dialoguer` crates for working with stdout/stderr/the
console. Use the `tracing` crate for logging. Use `clap` for CLI and argument parsing. Use `shlex`
(`split`, `try_quote`) for shell words and quoting; do not hand-roll either. Use `anyhow` and
`thiserror` for error handling. Use `assert_cmd` and `mockall` for testing. Always use the latest
versions of Rust and libraries.

clap drops `requires = "x"` when `x` conflicts with an argument already given, so the flag is
accepted without `x`. Add `conflicts_with` for that argument too, and test the refused combination.

Read prompt keys with `console`'s `read_key_raw` under `typed_line`'s `RawInput` guard. crossterm
buffers keys ahead of the next prompt and blocks mid-sequence; rustyline and crossterm retry the
cancellation wakeup's EINTR; reedline queries the cursor on stdout, which breaks a redirected run.
Test terminal drawing on a `vt100::Parser` screen and assert its rows and cursor, not the bytes
written (`typed_line.rs` tests, `prompt_signal_tests.rs`).

Don’t implement any backward compatibility when changing existing code. Reuse existing code when
possible. Keep the codebase DRY and lean toward following the KISS principle. Lean towards using
third party libraries for substantial features and functionality, so we can keep the codebase small.

When you write tests for cli commands, lean on the Hexagonal ability to mock out interfaces. We
shouldn't be running commands in tests that alter our development environment.

## Project Organization

There are multiple crates in the repo, all under the `crates/` subdirectory:

1. `selfie-cli` (in `cli/`) which is the main UI (a CLI) for selfie,
2. `selfie` which is the library containing the core logic for selfie,
3. `selfie-mcp` (in `mcp-server/`) which is an MCP server exposing selfie to AI assistants,
4. `test-common` which are helper types and functions to use in tests (since setting up for testing
   often requires the same type of set up),
5. `xtask`, the verification instruments behind `just percommit` and `just mutate`.
6. `selfie-escape` (in `escape/`), the character sets and escaping loop behind the CLI's terminal
   text and both binaries' stderr logs. The `selfie` library depends on it too, for its test of
   whether text shows anything.

`selfie-mcp` has no library target, so tests that build a `SelfieServer` live in-crate
(`crates/mcp-server/src/server/*_tests.rs`), and `crates/mcp-server/tests/` holds only tests that
spawn the built binary over stdio.

The CLI and MCP server are both "driving adapters" in hexagonal terms — they consume the same
`PackageService` trait but present results differently (terminal output vs structured JSON). Keep
logic in the `selfie` library; in general, `selfie` shouldn't write to stdout/stderr because it
doesn't know if it will be called from a GUI, a TUI, a CLI app, an MCP server, or even from some
other language.

Additionally, `assets/branding` contains logos and icons can be used in documentation and such.

## Rules

Detailed instructions live in `.claude/rules/`, scoped by the files they apply to so they load when
they are relevant rather than in every session:

- `architecture.md` — hexagonal design, key abstractions, boundary rules, MCP server, Rust gotchas
- `comments.md` — a doc comment answers the caller, a body comment the next maintainer
- `commits.md` — one commit per problem solved; group them on the branch before merging
- `domain.md` — what packages, environments and dotfiles are; configuration keys
- `secrets.md` — handling credential-bearing dotfile content; egress, permissions, path rules
- `testing.md` — why a green test proves little here, and the mutation practice that does
- `units.md` — how a session scopes, bounds and finishes a unit of work; review rounds, bead hygiene
- `verification.md` — confirm before asserting; verify in a copy, never in a shared tree

`comments.md`, `commits.md`, `units.md` and `verification.md` have no `paths:` key and load every
session. The rest load when you touch matching files. Read the relevant rule before working in an
area rather than inferring the convention from nearby code.

A problem found while doing other work goes in a **bead**, not a PR description or a code comment. A
PR body is read once and buried; a bead is queryable and shows up in `bd ready`.

<!-- BEGIN BEADS INTEGRATION v:1 profile:minimal hash:ca08a54f -->

## Beads Issue Tracker

This project uses **bd (beads)** for issue tracking. Run `bd prime` to see full workflow context and
commands.

### Quick Reference

```bash
bd ready              # Find available work
bd show <id>          # View issue details
bd update <id> --claim  # Claim work
bd close <id>         # Complete work
```

### Rules

- Use `bd` for ALL task tracking — do NOT use TodoWrite, TaskCreate, or markdown TODO lists
- Run `bd prime` for detailed command reference and session close protocol
- Use `bd remember` for persistent knowledge
- A bead's DESIGN block is a note from a past session, not authority. Verify its claims against the
  tree and against this file before planning around them — one carried a dependency constraint that
  was wrong on both counts

## Session Completion

A work session ends with the work pushed, because unpushed commits are stranded on this machine.
Before ending one:

1. File issues for anything that needs follow-up.
2. Run the quality gates if code changed.
3. Close finished beads and update in-progress ones.
4. Push:
   ```bash
   git pull --rebase
   bd dolt push
   git push
   git status  # shows "up to date with origin"
   ```
5. Drop the stashes this session created, leaving any other, and prune remote branches.
6. Confirm every change is committed and pushed.
7. Hand off context for the next session.

Push yourself; do not end with "ready to push when you are". If the push fails, resolve the cause
and retry. The exception is a locked 1Password agent, which a session cannot unlock: leave the work
committed locally and ask the maintainer to unlock it.

<!-- END BEADS INTEGRATION -->
