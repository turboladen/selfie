---
paths:
  - "crates/selfie/src/dotfile_service/**/*.rs"
  - "crates/selfie/src/package/event.rs"
  - "crates/selfie/src/package/service/sources.rs"
  - "crates/selfie/src/package/service/install.rs"
  - "crates/selfie/src/package/service/steps.rs"
  - "crates/selfie/src/commands/clean.rs"
  - "crates/selfie/src/commands/redact.rs"
  - "crates/selfie/src/commands/runner.rs"
  - "crates/selfie/src/commands/terminal.rs"
  - "crates/selfie/src/git/**/*.rs"
  - "crates/selfie/src/sync_service/**/*.rs"
  - "crates/selfie/src/fs/**/*.rs"
  - "crates/cli/src/commands/track.rs"
  - "crates/cli/src/display_manager.rs"
  - "crates/cli/src/event_processor.rs"
  - "crates/cli/src/terminal_text.rs"
  - "crates/mcp-server/src/**/*.rs"
---

# Handling secret-bearing content

A dotfile whose content comes from a `command`, or from a `source` with `vars`, is secret-bearing:
its content is a credential fetched at apply time. ADR-0003 and ADR-0004 are the contract.

## Egress cannot be enumerated by reading the code

Three separate exits for the same secret were each found by a different reviewer, none of them by
inspection: the event stream, the failure path, and `tracing`. Assume there is a fourth.

Test egress at the **boundary**, not by listing known paths:

- Scan every emitted `PackageEvent`'s `Debug` output for the secret — every event, not one field of
  one variant. A leak added to a warning or a deployed event is how this actually happens.
- **Scan for the secret as text _and_ as a byte array.** A credential renders both ways and the two
  share no characters: `Debug` on `Vec<u8>` prints `[115, 51, ...]`, and `std::process::Output`
  switches to exactly that as soon as the content is not valid UTF-8 — which selfie supports. serde
  does the same in the MCP server's JSON. A scan for the literal alone passes a leak of the whole
  credential, and did, in every leak test in this repository. `test_common::assert_secret_free` is
  the one scan; use it for an event `Debug`, a tracing buffer, or a serialized payload alike. It
  matches a window of the secret rather than the whole value, so a truncating leak fails too. It is
  **two** windows, not one, and they are not the same size: 12 _bytes_ from the secret's first
  non-whitespace byte for the byte form, taken before normalization and keeping interior whitespace;
  and 12 _characters_ for the text form, taken after it. A leak-test secret therefore has to clear
  both — high-entropy, and for a **textual** secret still 12 characters once whitespace is stripped,
  which `"abc def ghi j"` and four emoji both fail. It must also not read like a path, a package
  name, or an environment name. Too short and the helper refuses it rather than scanning weakly.
- Install a **capturing `tracing` subscriber** and assert its output is secret-free too. Event
  scanning catches library logging only because `EventSender` mirrors log calls into events; a bare
  `tracing::debug!` bypasses that entirely. Assert the captured buffer is non-empty, or the test
  passes by capturing nothing.
- Give every leak test a **positive control**: assert the run really did handle the secret (the
  target on disk equals it). A leak test that passes because the secret was never produced is worse
  than no test. A control asserts the secret **is** present, so leave it a plain `contains` —
  `assert_secret_free` is its negation and converting one inverts the test silently, which is easy
  to do when the converted assertion sits a few lines away and the helper looks like the house
  idiom. The two also constrain the secret from opposite directions: a newline-leading value
  satisfies `assert_secret_free` but breaks a control that compares against the target on disk,
  because `Debug` escapes those newlines.

## Specific traps, each of which has bitten

- **A command whose stdout becomes content goes through `CommandRunner::execute_for_content`, never
  `execute_in_dir`.** The shell writes to the same stdout the command does — a profile banner, a
  background job it started, an exit trap — and `execute_in_dir` returns all of it, which on this
  path is foreign bytes in a credentials file with the deploy reporting success. Enforced by type:
  `execute_for_content` returns `ContentOutput`, `run_capture` accepts nothing else, and
  `ContentOutput` neither wraps nor exposes a `CommandOutput`. Do not restate the guarantee as
  "profile output is discarded" — the mechanism is a descriptor plus two markers, and what it cannot
  account for is on `ContentOutput::tail_verified` and in `docs/package-files.md`.
- **The capture descriptor is an egress: whatever holds it receives the credential.** A startup file
  doing `exec 8>~/debug.log` is handed the content verbatim, and selfie then captures nothing and
  fails closed — the user sees a failed apply, not a silent leak. What this defends against is an
  **accidental** collision, and the write-up must say so: a hostile profile owns the session and can
  read the deployed file or wrap `op` itself, so there is no boundary here to defend. Three
  constraints on the number, all load-bearing: it must be a single digit (`dash`, `zsh` and `ksh`
  reject 10 and above, and `dash` is `/bin/sh` on Linux); it must avoid 3, 4 and 9, which convention
  has already claimed; and it must stay **fixed**, because a collision that happens on every run is
  diagnosable and documentable, while one that happens on a fraction of runs gets retried instead of
  investigated. Do not read this as new exposure: before the descriptor existed, the content
  traveled on stdout, where `exec >somewhere` in a profile collected it every time.
- **Never `#[derive(Debug)]` on a type holding secret bytes.** Hand-write it to print `<N bytes>`.
  No test can see this exit, because nothing formats the struct today — which is the argument for
  removing it by construction rather than testing for it. The exception is `BoundedText`
  (`commands/runner.rs`), which holds text selfie **forwards** rather than content it holds back.
  Its `Debug` is derived on purpose: blinding it would contain nothing, since the text is already
  bound for the terminal, and it would hide forwarded stderr from the event scan above — a secret
  arriving on stderr later would go unseen instead of caught. Apply this rule to types that hold a
  secret, not to types that carry something already on its way out.
- **No `CommandError` variant carries stdout, and only an install's output reaches `ExecutionFailed`
  or `InstallTimedOut`.** A provider's stdout _is_ the secret, and the general failure path cannot
  know which commands produce one. Three facts make up the contract, and they are enforced to
  different degrees:
  - **No `CommandError` variant has a `stdout` field.** That is enforced by construction, and it is
    what keeps a canceled or provider command's stdout, and a timed-out one's other than an
    install's, out of every failure: `OperationFailure::from(CommandError)` has nothing to read. A
    timed-out install is the exception, and its stdout reaches `InstallTimedOut` through the
    streaming step's own failure type, never through `CommandError`. A `stdout` field on
    `CommandError`, or a new variant that has one, reopens the path and needs a leak test again.
  - **`CommandFailure::ExecutionFailed` carries both pipes, each a `BoundedText`, and so do
    `CommandFailure::InstallTimedOut`, the install stopped by its timeout, and
    `OperationFailure::NotInstalledAfterInstall`, the install whose check still says no.** Each
    reaches every adapter, the MCP transcript included. The last 1000 bytes of each pipe, once
    cleaned and redacted, are always forwarded, so a short failing command that echoed a token in
    neither of the two shapes below forwards it whole. For a timed-out install they are the last
    1000 decoded bytes, and nothing is forwarded when the relay did not finish, since that timeout
    is reported with no pipes. That is the maintainer's ruling for install commands, whose output
    the terminal already shows.
  - **Only `OperationFailure::command_failed(&StreamedOutput)`,
    `OperationFailure::not_installed_after_install(.., &StreamedOutput)` and
    `OperationFailure::install_timed_out(.., StreamedTail)` build them, from an install's output.**
    `StreamedOutput` and `StreamedTail` have private fields, and only the streaming install step
    (`execute_command_streaming`) builds either, so a check's, a sources command's, a finder's or a
    provider's output cannot be passed to any of them from any crate. `execute_streaming` itself
    returns a `StreamedExit`, which no failure constructor takes, so streaming some other command
    through the public trait does not produce forwardable output either; the `compile_fail` doctests
    on `StreamedOutput` hold that. Neither the runner nor the relay holds more than the two ends of
    each pipe: each keeps them in a `TailWindows`, which holds at most about 12 KB per pipe however
    long the command runs. `execute_bounded`, which runs the check commands, keeps the same windows
    and returns a `BoundedOutput`, which no failure constructor takes. The redaction runs ahead of
    the windows, on the bytes as they arrive, because a window's edge can fall inside a URL and drop
    its `@`. The runner's windows take the command's bytes before any decoding, so
    `ExecutionFailed`'s bound counts those bytes as the redaction leaves them. Three gaps remain:
    `StreamedOutput::from_output` is `pub` but compiled only under `with_mocks`, which `just build`
    keeps out of the binaries; `StreamedOutput::new` and `StreamedTail::new` are `pub(crate)`, so a
    second caller inside `selfie` could wrap other output, and the variants are struct literals that
    any crate can write, since `BoundedText::bound` is `pub`. The `BoundedText` fields still redact
    and bound whatever any gap lets in.

  Render a `CommandError` with `to_string()`, never `{:?}`: `Display` writes the sentence its
  `Composed::parts` curates, while `Debug` prints whatever fields a future variant adds. Still
  prefer the resolve path's own error type over `from(CommandError)` or `command_failed`: those say
  "a command failed", not which entry or which var, and the resolve variants carry that.
- **Forward command output on failure only**, bounded: stderr from any failing command, and stdout
  only from a failing or timed-out install, as above. It is content selfie does not control; a
  provider run with a verbose flag can echo secret material to stderr. Every failure's sentence
  names the package file's own `command:` string only as a `SpecCommandText` part, which bounds it.
  That part is not redacted, since the command is the user's own words. `BoundedText` in
  `commands/runner.rs` is the one bound, and it cleans and redacts before it cuts. It is `pub` and
  re-exported as `selfie::commands::BoundedText`, so the CLI and the MCP server can construct one —
  this rule is followable from every crate it is scoped to. Call `BoundedText::bound` rather than
  deciding a limit per site. What it _enforces_ is uneven, and the difference is the part worth
  knowing:
  - **`CommandFailure::ExecutionFailed`'s and `CommandFailure::InstallTimedOut`'s `stdout` and
    `stderr` and the resolve path's `RunFailure::Exited` are compiler-enforced.** Their type is
    `BoundedText`, whose fields are private, so no struct-variant literal — library, adapter, or
    test — can put raw or unbounded text there. A runner error on the resolve path stays a
    `CommandError`, whose parts bound each value it names.
  - **`SourcesResult::Error` is a `String`.** It builds a `BoundedText` at the construction site and
    renders it into its sentence, because it is a rendered sentence rather than a stderr field. The
    redaction and the bound there are still something a person has to remember (selfie-k4gb); it is
    the site to check when adding a failure exit.
  - **Each path's bound counts what that path was given, never the length of the string it
    returns.** `BoundedText::bound` (`ExecutionFailed`, `NotInstalledAfterInstall`,
    `RunFailure::Exited`) counts the command's bytes after cleaning and redaction and before
    decoding. Invalid UTF-8 decodes lossily, and each bad byte becomes a 3-byte `U+FFFD`, so 2000
    bytes of binary stderr yield about 6000 bytes of text. A timed-out install's tail is bounded by
    the streaming relay, which receives text already decoded, so it counts redacted, decoded bytes.
    For invalid UTF-8 that keeps fewer of the command's bytes than `bound` would, never more. Each
    elision marker names a count in its own path's unit.
  - **It keeps both ends, not a prefix.** The surviving 2000 bytes are split between the head and
    the tail, with the elided byte count named in between, because a failing command puts its
    diagnosis last. That means **the last bytes of each pipe it forwards always survive** — a leak
    test that plants its secret at the end will now see it where a head-only cut would have dropped
    it.
  - **It bounds forwarded output, not every string in a failure.** `ExecutionFailed`'s `command` is
    a plain unbounded `String`, user-authored package-file text rather than process output. Its
    sentence and the MCP failure's `command` field carry it bounded, through `command_bounded`. A
    check or list row's `command` and `SourcesResultData`'s `sources_command` reach the MCP JSON raw
    — do not read the bullet above as a claim that they are bounded.
- **Streamed command output reaches every adapter's event stream raw, and each adapter decides who
  sees it.** `execute_command_streaming` sends every chunk of an install command's stdout **and**
  stderr as `PackageEvent::Info`, on success and on failure alike, unbounded and unredacted. A chunk
  ends wherever the read did, so it cannot be redacted alone. The CLI joins the chunks into lines,
  cuts a line that is too long where `LineCut::of` says, and shows only `Output`s: every line under
  `--verbose`, the latest one beside the spinner on a terminal, and a failed step's last ten. The
  MCP server drops them in `event_to_json`'s exhaustive match, so an MCP client sees an install's
  output only in a failure's bounded pipes. Only the adapter enforces that: a new adapter, or an MCP
  path that bypasses `collect_events`, must decide again. The `tracing` mirror in `send_info`
  records the pipe and the decoded text's length, never the text. A dotfile provider does not use
  this path; the resolve path runs its own non-streaming execution.

## Redacting a command's output

ADR 0019 is the decision, and the table under "Credentials in command output" in
`docs/package-files.md` is the rule by example, which `the_documented_table_is_the_rule` reads.
Neither list is repeated here: change the rule, the table and the ADR together.

- **Two shapes are hidden, and nothing else**: what stands before the `@` in a URL's authority, and
  the user of a `user@host:path`. The user name goes with the password, since a personal access
  token is normally the _username_. This covers shapes, not credentials, so a bare token shows, and
  so does a URL with JSON-escaped slashes (selfie-2jh7). Do not add known token prefixes: that is an
  allowlist, which fails open for every provider not on it while looking complete.
- **`gix::url` is a test oracle and must not decide.** It refuses a URL with an invalid byte, a `%`
  with no digits after it, or a quote after its port, which is how git prints one, so a rule that
  asked it first would show each of those. `a_credential_that_a_url_parser_finds_is_hidden` holds
  the rule to whatever it does find, and `a_credential_that_a_url_parser_misses_is_hidden` holds the
  difference. `gix::Url`'s redacting `Display` is no substitute either: it blanks only the password.
- **Clean before redacting.** An escape sequence inside `https://` or before an `@` hides the
  credential from the rule and not from a reader. `Redactor` in `commands/redact.rs` runs the
  `Cleaner` itself, so no caller can do the two in the other order. The cleaner leaves no control
  character but a line break, a carriage return or a tab, whatever the bytes are, and removing a
  part never joins the bytes around it into a character. Judge what a command printed (blank, equal
  to a name) only after cleaning it: a line that holds only a color reset is not empty before.
- **Redact before bounding, or before any other cut.** A cut inside a URL strands `https://user:TOK`
  with no `@` left to find, so cutting first can _manufacture_ a leak. `BoundedText::redacted_ends`
  does it in that order, and `a_credential_across_the_cut_is_redacted_before_the_bound` pins it.
  `TailWindows`, and `LastBytes` in `commands/terminal.rs`, sit behind a `Redactor` for the same
  reason. Text that is still arriving is cut only where `LineCut::of` says.
- **Pick the constructor by what the text is.** Each one redacts, so none only bounds:
  - `BoundedText::bound` for a command's bytes, and `BoundedText::of` for an error or other
    `Display` value, git's included.
  - `BoundedText::of_diff` for a unified diff of a dotfile, and only for that. It escapes control
    characters where the others remove them.
  - `RedactedText::new` for one whole line that is not bounded, such as a line of a sources
    command's output.
  - `TerminalPrompt::new` for a question a command asks on its terminal.
  - `redact_urls` for a `String` that no type protects. Prefer the types.

  Never build deployed content from any of these, since they alter the text.
- **A diff sent over MCP hides more.** `redact_diff_line` hides everything before an `@` in a word,
  because `proxy = alice:<password>@proxy.corp:8080` is an ordinary line of a dotfile. It looks in
  the cleaned text and in the raw line, and replaces what it finds in the **raw** line, mapped back
  through `CleanLine`'s `origins`. Do not return the cleaned text: a diff must show the control
  characters its files hold, as escapes, or a reader approves content they never saw.
- **The CLI builds an `Output` only from the library's `RedactedText`.** `on_screen` in
  `terminal_text.rs` takes nothing else, and the `PARSER` rule in `crates/cli/tests/source_rules.rs`
  keeps a second escape parser out of the CLI. A second one reads some sequence differently, and
  that difference is where a credential shows.

These still show text without redaction. Check the list before adding to it:

- `PackageEvent::Info`, to any adapter that reads it, as above.
- The path `which` prints, which `find_executable_path` keeps as `executable_path`. An "already
  installed" result names it in the terminal and in the MCP `message`, and a debug event repeats it.
- A conflict's diff in the terminal, which is the user's own files, with control characters escaped.
  `ConflictDiff::as_str` is the raw text for that; its `Display` is the redacted one, for MCP. A
  diff for a secret-bearing entry or an owner-only file shows only when the user asks the prompt to
  reveal it.
- The commands a package file spells, which are the user's own words.

## Entries that hold a secret

- **`auto_accept` must not apply to secret-bearing entries.** Their conflicts are always reported
  and skipped without an interactive resolver. Default-false is not the same as cannot-be-set-true,
  and MCP exposes it as a caller-settable parameter.

## Paths and permissions

- **Never canonicalize a target path to write, read, remove or record through it.** Resolving one is
  allowed only to compare where it is, as the placement check does for the directory above a secret
  target and the orphan check does for a recorded target, and the resolved path is then used only in
  that comparison and in messages. `write_file_private`'s symlink guarantee applies to the path _as
  given_. Canonicalization forfeits it exactly when it **succeeds**: `canonicalize` resolves the
  link and hands the writer the destination, so the writer sees an ordinary file and the guarantee
  is gone. A path that fails to canonicalize — a dangling link — is the _safe_ input, because it
  reaches the writer unresolved. Do not read this backwards; it has been stated backwards before.
- **`expand_target_path` is on the credential path.** Both repository-file and secret-bearing
  entries go through it (selfie-4m9 unified them by bringing the repository path up to the secret
  path's behavior, never the reverse). It must never resolve the **final component**, and never
  canonicalize the path as a whole — for any caller, for any reason. Duplicate detection comparing
  unresolved paths is a known cost and is not a reason to.
- **`TargetPath` (`fs/target.rs`) is what enforces that, and it enforces exactly one half.**
  `write_file_private`, `write_file_no_follow`, `symlink_refusal` and `target_mode` take a
  `TargetPath` rather than a `&Path`, so a call site that canonicalizes and then writes fails to
  build. Be precise about what that buys, because the wrong summary invites the wrong fix:
  - The guarantee is **you cannot resolve a `TargetPath` once you hold one** — there is no `Deref`,
    so `Path`'s own `canonicalize`, `exists` and `metadata` are not _on_ the type. They are still
    one explicit `.path()` away; what the newtype removes is reaching them by autoderef. It is _not_
    "the path inside was never resolved" either: `expand_target_path` is `pub` and takes a `&str`,
    so feeding it a canonicalized path mints a `TargetPath` around one. Both gaps take deliberate
    steps instead of one accidental token, which is the whole gain.
  - It does **not** stop someone editing `expand_target_path` itself. That half is held by the
    expansion and refusal tests, and by the expander taking a `HomeDir` — a trait with one method,
    `home()` — instead of a `FileSystem`, so neither `canonicalize` nor `expand_path` is reachable
    from inside it. There is no longer a resolving call in that function to defend.
  - **A deploy or track path must obtain its target from `deploy_target`; `expand_target_path` is
    for callers that only compare or display one.** Four functions hand out a `TargetPath` and only
    three construct one — the count is of **functions**, not of `TargetPath { … }` literals, of
    which `state_file_path` holds one — and the four promise different things, so do not collapse
    them into a list:
    - `deploy_target` is the **strongest** and the only one a deploy or track path may use. It
      refuses `~user/…` and anything not absolute _before_ expanding, and re-checks absoluteness
      after — so a `~/…` that could not be expanded for want of a home directory is refused rather
      than written relative to the current directory. It mints nothing: it calls
      `expand_target_path` and adds the rule.
    - `expand_target_path` **mints**, and is unresolved by construction — it takes a `HomeDir`
      rather than a `FileSystem`, so neither `canonicalize` nor `expand_path` is reachable from
      inside it. It says nothing about whether the path can be _deployed to_: `~alice/.gemrc` comes
      back as the literal relative path. Callers that only compare or display a target use it
      deliberately.
    - `state_file_path` joins `state_directory` exactly as given in its configured branch, so what
      comes back is only as unresolved as the caller was configured with — and it is documented as
      such where it lives.
    - `repository_path` is the **weakest**, and the only one not about a deploy target: it is the
      identity on the `&Path` it is handed. No target rule, no expansion, no normalization. It
      exists because the writers and the refusal checks take a `TargetPath`, and selfie also writes
      to and reads from paths it composed itself — `track`'s copy into the dotfiles repository,
      `save_package`'s YAML, and the repository files `apply` and `dotfiles drift` read back — which
      need the same no-symlink, no-fifo treatment. It is `pub(crate)` and not re-exported, so
      `expand_target_path` stays the only constructor reachable outside the crate —
      `state_file_path` is `pub(crate)` too, and `deploy_target` mints nothing. Never route a
      user-supplied target through it: that drops the rule every command applies to targets, and
      `deploy_target` is what a deploy or track _target_ must use. Its inputs are paths built from a
      configured directory plus already validated components.
- **Secret targets are written with the private writer (`write_file_private` /
  `write_file_private_with_mode`), never the no-follow writer or any other** — temp file in the
  target's own directory, readable by its owner alone, then rename. `PrivateMode::Usual` is `0600`
  plus a template's owner execute bit, and `PrivateMode::Exactly` is the owner's bits of an entry's
  `mode`, so `0700` at most: neither can name a group or other bit. Symlink-safe is **not** the same
  as owner-only: `write_file_no_follow` also refuses to follow a link, and creates at
  `0666 & ~umask`. Refusing to follow a link is the weaker of the two properties a credential needs.
  The port offers **exactly these two kinds of writer** and no plain following one — `write_file`
  was removed once its last three call sites moved, so "selfie never writes through a symlink" holds
  by construction rather than by review of the call sites (selfie-yw7i). Adding a following writer
  back reopens every site at once.
- **Owner-only means `& 0o077 == 0`, not `& 0o007`.** Group-readable leaks a credential to exactly
  the people you are hiding it from on a shared machine.
- **All package-relative source paths go through `crate::paths` containment.** This guard has been
  re-established in this repository three times — `fd494e1`, PRs #30/#34, and the dotfiles work. It
  is lexical and does not follow symlinks; say that rather than claiming more. Its three callers are
  `within_package`, the YAML repository's read of a file a package names, and track's copy into the
  repository. `is_within` carries the reasoning, and
  `a_symlinked_source_escapes_the_containment_guard` pins it as an executable fact — it asserts the
  escape **succeeds**, so strengthening the guard must delete the test and the prose together.
- **An irregular target is refused everywhere a symlinked one is, and the two questions take
  different stats on purpose.** A fifo, socket or device node at a target is refused by `apply`,
  `dotfiles drift` and `dotfiles track` through `refusal::guard_refusal`; apply and drift word it
  with `refusal::refusal_for`, track with its own remedy, and drift counts it as refused. Those
  three refuse a link to one as a link, without asking what is behind it. The secret path, which
  replaces links, asks both questions through `refusal::guard_target` and refuses a link whose
  destination is one. The symlink question (`symlink_refusal`) uses `symlink_metadata`, which does
  **not** follow, because it is about the name. The irregular question (`irregular_target_refusal`)
  uses `metadata`, which **does** follow, because the hazard is what an `open` lands on. Swapping
  the second for a non-following stat lets a secret entry's link to a fifo through its check: the
  provider command runs, and the writer refuses the link only afterwards, as a failed write.
  `read_file_no_follow` is the second layer for a read, not a reason to drop the first: opening a
  device node can have side effects, which only the stat avoids.
- **A symlinked dotfile target is refused for repository-file content, and every command says so the
  same way.** `apply`, `dotfiles drift` and `dotfiles track` all ask `refusal::guard_refusal` before
  they read the target, so a link is refused whether or not its content matches, and none of them
  reads through it to find out. Drift counts the refusal rather than reporting a drift type computed
  from the destination. Apply and drift ask all of this through `classify::classify_entry`, so drift
  refuses a secret-bearing entry, before calling it unverifiable, wherever apply would refuse it
  without running anything, except behind a link: drift asks `guard_refusal`, which does not follow
  one, and reports a linked target as unverified. A secret-bearing entry is the exception: its link
  is **always replaced**, whatever it points at and whatever the destination's mode, because
  following it would send a credential where the link's author pointed and refusing would leave it
  undeployed. The replacement lands on the link, never on the destination, which is why a directory
  behind a link is no obstacle. What refuses before anything runs is what a write could never land
  on: a fifo, socket or device node, at the target or behind a link alike; a directory **at** the
  target, since a file cannot replace one; a target below a regular file or a dangling link, where
  nothing can be created; and a plain target selfie could not classify, since that is where the
  write goes. An existing target selfie cannot read is refused there too, as a repository-file
  entry's is: `FileSystem::open_for_read_refusal` opens it without reading a byte, never follows a
  final link and never waits on a fifo, so no provider command runs, and no prompt appears, for a
  target that would then be refused. The resolver never sees an unreadable target, so a conflict
  reveal can never show one as empty. A link present at either check is never read through, not for
  a comparison and not for the owner-only check, which does not follow either: a link put at the
  target after the read is replaced, never reported in sync on its destination's mode. Both
  questions are asked before the provider command and again immediately before the read, because the
  first answers are stale by the time the target is read, and the read refuses a target that became
  unreadable in between. An accepted conflict asks them once more, with another read, after the
  prompt, since the user answered about the bytes read before it. That last look replaces a link and
  refuses what the looks refuse, as every look does. Of what the read then finds, the write replaces
  only the bytes the prompt showed, and creates with `IfPresent::Keep` when nothing is there. The
  resolved content goes through `settle_in_sync` like any in-sync target, and other bytes are left
  in place as an unasked conflict. The write is `IfPresent::ReplaceIfHolding` with the bytes read,
  as is the in-sync tightening rewrite, so a change landing before the rename is kept: the writer
  swaps its file in, compares what it swapped out and swaps back on a mismatch. A kept rewrite
  settles through `appeared::settle` as `During::Rewrite`. What stays open is a writer that already
  holds the old file and writes into it after the compare, and a volume that cannot swap. The read
  itself is `read_file_no_follow`, which opens with `O_NOFOLLOW` and `O_NONBLOCK` and checks the
  descriptor's type, so a link or fifo planted after the last check is refused by the read rather
  than followed or waited on; a link it finds is replaced like one a check found. The checks stay:
  opening a device node can have side effects, and they word the refusal. The warning naming the
  link and its destination is sent **after** the write succeeds, worded as what happened, so it can
  never precede a refusal or a failed write. ADR-0005 decision 3 records all of it. Track's refusal
  sits ahead of every write it performs, so nothing is copied, written or recorded for a link:
  accepting one would copy the link's destination into the dotfiles repository, where `sync push`
  commits it. Do not relax that ordering.
