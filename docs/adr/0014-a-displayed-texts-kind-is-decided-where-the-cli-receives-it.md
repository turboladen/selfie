# 0014. A displayed text's kind is decided where the CLI receives it, and only the layout indents

Date: 2026-10-29

## Status

Accepted 2026-10-29.

Amended 2026-10-31: §9 hands a library sentence that names a value to the CLI as parts.

Amended 2026-11-01: §9 covers the deploy state's sentences and the filesystem errors inside them.

Amended 2026-11-01: §9 covers a directory listing's error and the sentences about a dotfiles
directory selfie cannot use, and a command part can be `mkdir -p`.

Amended 2026-11-01: §9 covers why an apply with `stop_on_error` stopped.

Amended 2026-11-01: §1.8 and §3.5 escape each verbose log record with the strict set, so a record is
one line.

Amended 2026-11-12: §1.8 covers the MCP server's stderr log, which escapes each record the same way.

Amended 2026-11-12: §2.2 lists no sentence the CLI composes from a library value's fields; each is
`Composed` (§9.7).

Amended 2026-11-19: §4.2 has `SafeTable` wrap a line too wide for its column, so its pieces keep the
continuation indent.

Amended 2026-12-22: §9 has a spec's command leave out the line breaks at its end.

Amended 2026-12-26: §5.5 defines the note under a command as marking one that would not paste and
run as shown, or that holds an invisible character, and names three limits. §4.4 gives the note its
own indent in a list.

Amended 2026-12-31: §9.5 has a suggested `selfie` command repeat the global options of the run that
suggests it.

## Context

`selfie-cli` prints text from outside selfie: spec, package and environment names, paths, spec
descriptions and commands, library messages, and what a tool printed. Any of it can carry characters
that act on the terminal instead of showing, or that make one name read as another.
`crates/cli/src/terminal_text.rs` escapes them, and every route to the terminal escapes. Three
decisions about that text are made in the wrong place.

**A text's kind is chosen call site by call site.** Each site picks an escaping function for the
value in front of it, and sites pick differently for the same value: one view escapes a dependency
name or a command as prose, so a zero-width space after `git` shows as nothing, while another
escapes the same kind of value strictly. A library sentence that interpolates a path is escaped as
prose, so an invisible character in a symlink's destination renders as nothing. The strict escape
also misses blanks that render as a space or as nothing without being controls or default-ignorable,
such as U+00A0 and U+2800, so `~/.bashrc` and `~/.bashrc` followed by U+2800 read the same.

**Continuation lines are indented in more than one layer.** An escaping function indents the lines
after the first, a printer indents them again, and some callers add their own, so a block comes out
at two different columns. An escape that skips the indent exists only to avoid the collision.

**Some guarantees rest on conventions no type reaches.**

- dialoguer prompt text and pick-list items are escaped by hand at each prompt.
- `shown!` rejects a format only when `{` is followed by an ASCII letter or `_`, so `{é}` and width
  or precision captures such as `{:>w$}` pass a value that was never checked as `Trusted`.
- `impl Trusted for &'static str` admits `Box::leak` and `String::leak`.
- Cleaning a tool's output is a step each caller must remember. A printer handed raw output escapes
  it as prose, which shows its color sequences as escapes instead of removing them.
- The test that keeps paths to `DisplayPath` finds test modules by counting braces, and braces
  inside string literals defeat it.
- Colors are switched off through `console`'s process-wide state, and the message printers style
  through that state, so no test can observe an explicit color decision.

A library value's sentence reaches the CLI whole, so a name or a path inside it is escaped as prose
while the table and the header of the same run escape it as a `Name` or a `DisplayPath`. One
environment name then has two spellings in one run: U+00A0 shows as `\u{a0}` in the header and as a
blank in the summary. A sentence the CLI composes from the value's fields instead has its wording
twice, once in each crate, and only a test holds the two copies together.

Options considered:

- **Keep the escaping functions and review call sites harder.** That is the arrangement that keeps
  producing findings; review cannot see what a type does not say.
- **Let the library return typed text.** The library also serves the MCP server, whose JSON wants
  the raw string, and presentation stays out of the library by design. Rejected.
- **Let the library return parts that say what each value is.** A part names a kind of value, such
  as a name or a path, and never an escape, so the library stays free of presentation and the MCP
  server still gets one raw string from `Display`. Chosen for the sentences §9.7 lists. This is not
  the typed text rejected above: no part carries a CLI kind or an escaped string.
- **Decide the kind in the CLI, once, where it receives each value.** Chosen.

## Decision

### 1. A kind is a type

| Kind          | What it holds                                                                              | What it escapes                            |
| ------------- | ------------------------------------------------------------------------------------------ | ------------------------------------------ |
| `Name`        | a spec, package, environment or file-stem name; a list item; a line of foreign text (§9.1) | the strict set, line breaks included       |
| `DisplayPath` | a path or a dotfile source                                                                 | the strict set                             |
| `Prose`       | a library sentence, description, note or refusal reason                                    | the guard set and a tab; line breaks kept  |
| `Output`      | what a tool printed                                                                        | cleaned as rule 5 says, then the guard set |
| `Content`     | one line of file content, as in a diff                                                     | the base set, a tab kept                   |
| `Command`     | a command for the user to run, or one a spec runs                                          | §5                                         |
| `Literal`     | selfie's own text                                                                          | nothing                                    |

1. Every text from outside selfie reaches the terminal as one of these kinds. A printer, a table
   cell and a prompt accept a kind or a `Shown` for any text they show, never a `String`, a `&str`
   or an `impl Display`. A value a prompt hands back rather than shows, such as a `Choice`'s raw
   value or a suggestion's original bytes (§6), stays raw: it is never written to the terminal as it
   is.
2. A kind holds its escaped text and is built only by its constructor. Its constructor is the only
   escaping call for that kind.
3. Escaping is one private function taking a `Policy` enum, with one variant per distinct escape:
   `Strict`, which `Name` and `DisplayPath` share; `Content`; `Prose`; `Output`; `CommandLine`, for
   a command selfie composes (§5.3); and `Guard`, which the printer's guard and a command a spec's
   author wrote (§5.4) share, since they escape the same set. The kind constructors and the guard
   are its only callers, with the verbose log's record escape (§1.8).
4. Three sets, each decided by one function and pinned by one test table:
   - the **guard set**, what can act on the terminal or reorder text: general category Cc other than
     a newline and a tab, Zl, Zp, the bidi controls (U+061C, U+200E, U+200F, U+202A to U+202E,
     U+2066 to U+2069) and the tag characters (U+E0000 to U+E007F). Joiners, variation selectors and
     emoji sequences render;
   - the **base set**: Cc, Cf, Zl, Zp and every default-ignorable code point;
   - the **strict set**: the base set, every Zs other than U+0020, and U+2800. The blanks are added
     only for names and paths, where two values that read alike are two different things. In file
     content U+00A0 and U+3000 are ordinary French and CJK text, so `Content` takes the base set.
5. `Output` is cleaned line by line before it is escaped: every ANSI escape sequence is removed;
   only the text after a line's last carriage return is kept, unless that text shows nothing, in
   which case the last part that shows is kept, so a progress meter ending in a bare carriage return
   shows its final state; a tab becomes a space; and every other control character is dropped. The
   whole output is trimmed of blank space around it. An `Output` part (§9.1) is a failure's reason,
   where losing the error is worse than showing progress, so it keeps each part of a redrawn line
   that shows, with `|` between two; and it is cleaned on each side of the marker for a cut, which
   always shows. No control character survives cleaning, so `Output` then needs only the guard set.
6. A `Shown` is a line assembled by `shown!` from values that are `Trusted`. `Trusted` is
   implemented for the kinds, `Literal` included, `Shown`, `SafeTable`, the integer and float types,
   and a reference to any of them, which `shown!` needs because it checks each argument by
   reference. It is implemented for nothing else.
7. A list of names is shown by joining `Name` values with a `Literal` separator. No function escapes
   and joins in one step.
8. The verbose log is the one writer whose input is not a `Shown`. tracing formats each event
   itself, so `LogEvent`, the writer `VerboseLog` makes, holds the whole record and escapes it with
   the strict set, every escape sequence, line break and tab included, keeping only the line break
   that ends it. Once tracing has formatted a message, a value inside it cannot be told from the
   format string, so selfie's own text in a record is escaped the same way. The log is never colored
   (§8), so no styling has to survive, and nothing of an event that passes through the writer
   reaches the terminal raw, whichever field it came from and whether tracing formatted it with
   `Display` or `Debug`. A value can still hold text that reads as another field, such as
   `key=value`, inside its own record, and a value holding a backslash and an `n` reads like one
   holding a line feed: the log is for reading, not for recovering a value's bytes. The MCP server's
   stderr log writes each of its records through `LogEvent` too, since a client may show that stream
   on a terminal, and so do its panic hook and its report of a startup error.

### 2. The kind is decided where the CLI receives a value

1. The library keeps plain strings. One module in `crates/cli` maps each library field the CLI
   displays to its kind: `PackageInfoData::description` to `Prose`, `EnvironmentStatusData`'s
   dependency names to `Name`, its `install_command` and `CheckResultData::check_command` to
   `Command`. Command handlers read the mapped values and never format the raw field.
2. A library value's `Display` is `Prose`. Where that sentence names a value, the library hands it
   over as parts (§9) and the CLI renders them. The CLI composes no library sentence from a value's
   fields, and a library sentence that names a `PackageListError`, or an error holding one, appends
   its parts rather than formatting it into text.
3. A name inside a sentence the CLI composes is a `Name`, whatever the sentence around it is.

### 3. Only the layout indents

1. No kind and no `shown!` indents. `Prose` and `Output` keep their line breaks and their own
   leading whitespace, and add nothing.
2. The layer that places text on the screen hangs its continuation lines at the column where the
   text starts: a message printer under the text after its mark, a table inside the cell (§4), an
   entry row under the source column. Each text is indented by exactly one layer.
3. A block the library laid out, such as a secret conflict's summary, keeps its own indentation, and
   the layout adds only its column. Printed at column 0, it is unchanged.
4. A block whose lines must stay together, such as a diff, is rendered whole and then written in one
   draw, so no other line lands between two of its rows and a spinner does not redraw inside it.
5. A verbose log record is one line: every line break in it is escaped (§1.8), so a logged value
   cannot start a line that passes for a log line or for selfie's result line, and the log indents
   nothing. A log macro therefore never formats a value with pretty `Debug` (`{:#?}`), whose line
   breaks would show as escapes.

### 4. One table style

1. Every table is a `SafeTable`: comfy-table's `UTF8_FULL_CONDENSED` with rounded corners, fitted to
   the terminal, with no separators between rows. Only `crates/cli/src/tables.rs` builds a
   comfy-table `Table`.
2. A cell takes a kind. A multi-line cell has its continuation lines indented two columns inside the
   cell by `SafeTable`, which is the layout layer for a table. With no row separators, a continued
   line is told from the next row by that indent and by the empty cells beside it. A line too wide
   for its column is wrapped by `SafeTable`, not by comfy-table, so every piece after a cell's first
   line keeps the indent and its styling.
3. `apply` and `dotfiles drift` keep their streaming aligned columns
   (`crates/cli/src/entry_rows.rs`) and do not become `SafeTable`s. Each of their rows prints as its
   entry is processed, in columns fixed from the planned entries before the first row; a `SafeTable`
   renders only once every row is known, which would hold the whole run's output until it ends. They
   take the same kinds, and a detail's continuation lines hang under the source column.
4. A cell that lists values shows one to a line. A value's status can end in a command and its note
   (§9.4), which ends the line it is on, so a list joined on one line would put the next value after
   the note. Each value starts at the cell's edge and its note two columns inside it, so a note
   cannot read as another value.

### 5. A displayed command stays runnable

Being executable matters most and readability second, so a command is never escaped as a `Name`: a
`Name`'s escape writes an invisible character as text such as `\u{200b}`, which changes the command
when it is pasted.

1. A command selfie composes, such as a remedy or a suggestion naming `selfie spec edit`, is built
   from `Literal` words, with each argument from outside selfie quoted as one shell word.
   `selfie::fs` exports one helper that quotes a word with `shlex::try_quote`, and
   `selfie::fs::shell_quote` calls it for a path after holding a leading `~/` outside the quotes, so
   the shell still expands it. A name argument goes to the word helper, not to `shell_quote`, so a
   name starting with `~` is quoted whole. `selfie::fs::shell_operand` calls the word helper for a
   name passed as a command's operand, after `--` when it starts with a dash, so the library's
   sentences and the CLI's commands name one operand the same way. `selfie-cli` quotes only through
   these three and does not depend on `shlex` itself.
2. `try_quote` (shlex 2.0.1) refuses only a string holding NUL. It leaves a word bare only when
   every byte is ASCII and in its safe set; any byte at or above 0x80 makes it quote, so `café`
   comes back as `'café'`. Inside the quotes it emits every byte other than the quote characters as
   it is, including a newline and the control bytes U+0001 to U+001F and U+007F, because no portable
   quoting exists for controls. Quoting therefore does not make an argument safe to print.
3. A composed command is one line. After quoting, it escapes the guard set, a newline and a tab:
   every Cc character, Zl, Zp, the bidi controls and the tag characters. An argument holding one of
   those, a newline included, is shown escaped and is not runnable as shown; no form of it is both
   safe to print and pasteable. When `try_quote` refuses an argument, which happens only for one
   holding NUL, no command is shown, as the library offers no remedy for such a path.
4. A command a spec's author wrote, such as an install or check command, is already shell text and
   is not quoted, since quoting would make it one word. It escapes the guard set only, so its line
   breaks and tabs are kept, and §3 lays out its lines. Inside a library sentence (§9.4) it is shown
   on one line instead: a line break or a tab in it shows as an escape, so the sentence stays one
   line and the note follows it.
5. A note under a command, labeled `Escaped:`, marks one that would not paste and run as shown, or
   that holds an invisible character. These give a note:
   - a control character such as ESC shows as `\u{1b}`, so it gives a note;
   - a tab in a command shown on several lines is drawn as spaces, so it gives one. The two can run
     differently: `<<-EOF` strips leading tabs and not spaces, so a heredoc indented with tabs can
     end where one drawn the same way does not;
   - a line break or a tab shown as `\n` or `\t` in a command on one line gives one, since it reads
     like a command that spells out those two characters. That holds for a dotfile's command source,
     where `echo a` then `echo b` shows as `echo a\necho b`, for a command inside a sentence, and
     for a suggested command such as `mkdir -p -- '/d/a\tb'`;
   - an invisible character, or a blank other than a space, such as U+200B, U+00A0 or an emoji
     joiner, gives one. Rules 3 and 4 leave those as they are, so the command still runs, but a
     reader cannot see them.

   The note is the whole command with the strict set escaped, except that a spec's command shown on
   several lines keeps its line breaks, so each line of the note sits under the line it explains; §3
   lays the note out. `Command::note` is the one place that decides it.

   The note has three known limits:
   - a space at the end of a line in a command shown on several lines gives no note and does not
     show, because a table pads each line with spaces. `echo \` before a line break continues the
     line and `echo \` before a space and a line break does not, yet the two are drawn alike, and so
     are a heredoc's `EOF` and `EOF` followed by a space;
   - a note does not say which of its escapes the command spells out itself, because a backslash is
     never escaped. On one line, a command holding a tab and a spelled-out `\n` reads like one
     holding a spelled-out `\t` and a line break, note included;
   - the indent §3 gives a command's lines after the first gives no note. `cat <<EOF`, `hello` and
     `EOF` copied from a table row have an indented `EOF`, which does not end the heredoc, so the
     command does not run as copied.

### 6. Only DisplayManager builds a prompt

1. `DisplayManager` owns the prompt methods, and nothing else constructs a dialoguer widget. Each
   method builds its widget and asks it through `DisplayManager::prompt`, which stays the one door
   to the terminal, with its `Prompt` trait private to `display_manager.rs`. So each method refuses
   when there is no terminal, ends the run on Ctrl+C, and keeps a spinner from drawing over the
   question; under test it takes its answer from the display's script, as every prompt does; and
   each returns `Result<_, PromptFailure>`:
   - `confirm(text: Shown, default: bool) -> Result<bool, PromptFailure>`, where `default` is the
     answer Enter gives, since a confirm without one ignores Enter;
   - `select(text: Shown, choices: &[Choice<T>]) -> Result<T, PromptFailure>`, and a multi-select of
     the same shape, where a `Choice` pairs the text it shows with the raw value it returns;
   - `fuzzy_select` of the same shape, returning `Result<Option<T>, PromptFailure>`, which is `None`
     when Esc declines, for a list long enough to filter;
   - `input(text: Shown, suggested: Suggestion, blank: Blank) -> Result<String, PromptFailure>`,
     where `Blank::Refused` prints the warning it carries and asks again on a blank answer, a kept
     suggestion included, and `Blank::Allowed` returns it for the caller to judge.

   A `Choice` shows a `Name` (`Choice::named`) or selfie's own `Literal` (`Choice::labeled`), so no
   other kind reaches a menu.
2. `input` decides how a suggestion is offered. When escaping it as a `Name` leaves it unchanged, it
   is pre-filled. Otherwise the prompt starts empty and a note above it shows the suggestion
   escaped. What an empty answer then means depends on whether the suggestion's bytes could be a
   valid answer. A `Suggestion` carries the suggested text and says which, and the caller builds it:
   - When they could, an empty answer returns them. `sync push`'s commit message is this case, and
     so is `spec create`'s environment name: an environment name is any YAML key, and the suggestion
     is the configured environment, which the user chose.
   - When they could not, the prompt offers no default, and an empty answer means what an empty
     answer means at that prompt. `track`'s spec name is this case: the spec-name rule refuses every
     character the strict set escapes, so a suggestion escaping would change can never be accepted,
     and an empty answer declines.

   No prompt pre-fills escaped text, and none hides a suggestion: the note always shows it.
3. Prompts draw on stderr, so their theme follows stderr's color decision (§8): `ColorfulTheme` when
   stderr gets colors, `SimpleTheme` when it does not. The methods choose it, and callers do not.
4. `crates/cli/clippy.toml` bans the constructors (`new` and `with_theme`) of `Confirm`, `Select`,
   `FuzzySelect`, `MultiSelect`, `Input`, `Sort` and `Password`, beside its existing bans on their
   `interact` methods. The prompt module in `display_manager.rs` holds the one `#[expect]`. That
   module holds the terminal's input raw while dialoguer asks, because dialoguer sets raw mode only
   around each key and the terminal echoes what arrives between two.
5. A text answer is read by the CLI's own line reader (`typed_line.rs`), not dialoguer's `Input`,
   whose key loop inserts every character that is not an ASCII control and so echoes a C1 control, a
   bidi control, a line separator or a tag character raw as it is typed or pasted. The reader keeps
   only what `terminal_text::in_line_set` allows — the set `Policy::CommandLine` escapes, read the
   other way — so a line break and a tab are dropped with the guard set, while a character that
   renders as nothing is kept. It reads keys through console with the terminal's input held raw for
   the whole line, so nothing typed during a redraw is echoed, and keys typed past Enter are left
   for the next prompt. A hidden answer, such as the password a command asks for, goes through the
   same reader, which then writes nothing for a key. When a hidden prompt ends, input that has
   arrived and not been read is discarded, because the rest of a paste may be secret too and the
   next prompt or the shell would show it. A part of the paste that arrives later is not caught.
   `fuzzy_select` filters its menu through the same reader, not dialoguer's `FuzzySelect`, whose
   filter keeps those same characters and whose terminal echoes what arrives between two keys.

### 7. The remaining guarantees are checked, not trusted

1. `shown!` accepts a format whose only placeholders are `{}`, with `{{` and `}}` as literal braces.
   Any other character after an unescaped `{` fails to compile. This rejects named, inline, width
   and precision arguments alike.
2. `Literal` is built by `lit!`, which takes a string-literal token, so a leaked `String` cannot
   become one. Its constructor can run in a `const`, so a constant such as a diff separator is a
   `Literal`.
3. `Shown::__assembled` and `Literal`'s constructor are hidden, and a test rejects a direct call to
   either outside `terminal_text.rs`.
4. A path's text is taken for display only in `DisplayPath`. The test enforcing it parses each
   source file with `syn` to find the items under `#[cfg(test)]` and skip them, then walks every
   other item's tokens, macro arguments included, for a `.display()` call outside `DisplayPath`.
   String literals are single tokens and comments are not tokens, so neither can hide or fake a
   call. A clippy ban does not fit: it fires on the paths tests format into fixtures, and an
   `#[expect]` over a test module silences the CLI's other method bans along with it. The same walk
   holds the rest of this decision where no type can:
   - only the layout modules call `Shown::hang`, whose loop `hang_text` is private to
     `terminal_text.rs`, and no `lit!` or `shown!` literal outside them indents the line after a
     line break (§3);
   - no tracing macro in the CLI or the library formats a value with pretty `Debug` (`{:#?}`), since
     a verbose log record is one line (§3.5);
   - the hidden constructors are called only in `terminal_text.rs`, test code included (§7.3), and
     only `tables.rs` builds a comfy-table table (§4.1);
   - a kind is built from one value, never from a string composed by `format!` or a join (§1.7);
   - `Prose`, `Output`, `Content` and a written `Command`, which escape less than a `Name`, are
     built only where the CLI receives a value or lays one out (§2.1);
   - a library value's sentence goes through `sentence`, which accepts only the library's values
     that are not `Composed`, or through `composed`, which accepts only a `Composed` value and shows
     its parts through `rendered`, which takes a `&Parts`; a sentence the library hands over as a
     string goes through `message`, whose argument must be read from a field named as a sentence,
     such as a message or a reason (§2.2, §9);
   - no printer, cell or choice takes a string or an `impl Display` (§1.1);
   - nothing sets `console`'s color state or styles through it, only `DisplayManager`'s guarded
     writers write to a stream, and only `display_manager.rs` uses indicatif, whose bars also write
     (§8).

   A test over all three crates refuses a literal that writes out a `selfie` command, outside a
   listed function that only names one or that puts one together (§9.5).

   An exemption names its file and enclosing function, and must match, so a stale one fails.
5. `to_string_lossy` is not gated. It also converts file names for completion and for name
   suggestions, which no syntax tells apart from display, and its result is a `String`, which no
   printer accepts (§1.1).

### 8. Colors are decided per stream

`DisplayManager` decides once, at construction, whether stdout and whether stderr get colors, from
the configured setting and what `console` decides for that stream, and styles every text it writes
with that stream's answer forced. It never sets `console`'s process-wide color state, so a test can
build a display with colors forced on and see them. The spinner and the prompts, which draw on
stderr and are styled by indicatif and dialoguer, take stderr's answer through what they are given:
a styled spinner template and `ColorfulTheme` when stderr gets colors, a plain template and
`SimpleTheme` when it does not. A source rule (§7.4) keeps every write behind the writer that
applies the stream's answer, and keeps `console`'s process-wide state from being set or styled
through. The verbose log is the exception: it is never colored, whatever stderr's answer, since its
writer escapes every escape sequence (§1.8).

### 9. A library sentence that names a value is handed over as parts

1. `selfie::parts` defines `Part`, `Parts`, `Message` and the trait `Composed`. A `Parts` is an
   ordered list of `Part`s, and a `Part` is one of:

   | Part              | What it holds                                                                |
   | ----------------- | ---------------------------------------------------------------------------- |
   | `Text(Cow<str>)`  | selfie's words, a count it formats, or text from outside it that carries no  |
   |                   | value, such as an operating system's error or a gated parse failure          |
   | `Name(Cow<str>)`  | an environment, package or spec name                                         |
   | `Path(Cow<Path>)` | a path, including one spelled as the spec spells it, such as `~/.bashrc`     |
   | `Command(..)`     | a command for the user to run: a program from a closed enum, `selfie` with a |
   |                   | subcommand or `mkdir -p --`, and one or two operands                         |
   | `Foreign(..)`     | text another program or library wrote that can quote a value selfie cannot   |
   |                   | pull out as a part of its own, such as git's error                           |
   | `Output(..)`      | what a command a spec runs printed, quoted inside a sentence                 |
   | `SpecCommand(..)` | a command a spec's author wrote, without the line breaks at its end, bounded |
   |                   | to the length a diagnostic keeps, both ends kept                             |

   A foreign part's `ForeignText` and a spec command's `SpecCommandText` are built only in
   `selfie::parts`, by the builders that take what feeds each, so the compiler keeps any other code
   from making one. A part says what a value is, never how to escape it. Text from outside selfie is
   one of three, by whether it can quote a value:
   - `Text` is outside text that carries no value. An operating system's error, through std, is a
     description and an error number and names no path; selfie names the path itself, as a `Path`. A
     `ParseFailure` is gated to selfie's own vocabulary and carries no file content.
   - `Foreign` is outside text that can quote a value: git's and gix's messages, which name any path
     git touched. Git's text reaches a part only from a `BoundedText`, which has already redacted
     and bounded it.
   - `Output` is what a command the user wrote printed, relayed as that command's output. The
     cleaning §1.5 gives a tool's output is what makes it readable; the strict escape would show a
     colored tool's escape sequences as escapes. The stderr of a failed dotfile command, and the
     prompt of a command nothing answered, enter their sentences as an `Output` part, built only
     from a `BoundedText`. It is a part apart from selfie's words, so a carriage return in it cannot
     erase them.

   A library added later is sorted by the same test.
2. A `Composed` type's sentence is its `parts`, and its `Display` writes those parts and nothing
   else: a `Text`, a `Name`, a `Foreign`, an `Output` or a `SpecCommand` as it is, a `Path` through
   `Path::display`, and a `Command` as its program's words followed by the operands' shell words
   (§9.5), `selfie <subcommand> <words>` or `mkdir -p -- <word>`. A `Composed` type has no other
   source for its sentence: it takes its `Display` from the one shared implementation that writes
   its parts, and has no `#[error]` attribute and no `Display` arm of its own. An error type among
   them implements `std::error::Error` by hand. A `Message` is a `Composed` value whose parts were
   fixed when it was built, from the parts a builder wrote, for a sentence an event carries past the
   values it names. It holds its own copy of each, is not derived from a typed value, and two are
   equal when their words and values are, however a builder split its text.
3. A sentence that embeds another `Composed` value appends that value's parts in place, so a path
   inside a nested cause stays a `Path`. A `Text` is a literal in the source, one of a closed set of
   values selfie words itself, such as a count, a file mode or a label, or an error from a closed
   list whose text names no value. The builders take nothing else as words, so a `String` handed to
   one fails to compile. No label or error on those lists owns text written at run time, which the
   compiler checks, apart from two errors. An `io::Error` can, and a source rule (§7.4) refuses one
   built in shipped code with a message that is not a literal, apart from the few it names. A YAML
   parse failure can hold the parser's own sentence, which only a gate naming the parser errors that
   cannot quote the file can build. This stops a value formatted into selfie's words by accident.
   Text given a static lifetime on purpose passes, since the compiler cannot tell it from a literal.
   A source rule refuses a leaked string, and text kept in a `static` is left to review. So is an
   `io::Error` converted from a dependency's error, which can name a path. The source rule sees the
   constructors of an `io::Error` and not a conversion into one.
4. The CLI renders a `Parts` in one function in `sentence.rs`, and shows a `Composed` value by
   rendering its parts: `Text` as `Prose`, `Name` as `Name`, `Path` as `DisplayPath`, `SpecCommand`
   as a written `Command` on one line (§5.4), without the line breaks at its end, which its part
   leaves out (§9.1), `Foreign` as one `Name` for each of its lines, so its line breaks stay and the
   rest of each line takes the strict set, `Output` as `Output` (§1.5), and `Command` as a `Command`
   of selfie's `Literal` words and the part's shell word, with the program's words from an
   exhaustive match. A command that has a note (§5.5) is followed by it under the line that holds
   it, which ends at the first line break after the command or at the end of the sentence. A value
   whose parts can hold a command therefore ends the line it is shown on. A sentence that ends in a
   `Text` leaves out the line breaks at its end, as `message` does, before escaping. The match has
   no catch-all, so a new part fails to compile until the CLI says how to show it. A `Composed` type
   is not a `Sentence` (§2.2), so `sentence()` refuses it at compile time, and a source rule (§7.4)
   keeps every `Composed` type off the list of `Sentence`s.
5. A `Command` part is a `SuggestedCommand`, built only by its constructors.
   `SuggestedCommand::deploy` quotes a name as one shell word, after `--` when it starts with a
   dash, through `selfie::fs::shell_operand`; `make_directory` quotes a path through
   `selfie::fs::shell_quote`, which keeps a leading `~/` outside the quotes; `track_for_package`
   quotes a spec name as the value of `--package` through `selfie::fs::shell_option`, joined with
   `=` when the name starts with a dash, and quotes a target as `deploy` quotes a name. Each refuses
   an operand that holds NUL, since no shell word can carry one. A part therefore always holds its
   operands' words, and the CLI shows them and never quotes an operand again, so the library's
   `Display` and the CLI quote each once, the same way. A sentence that offers a command leaves out
   the clause offering it when the constructor refuses. The program is a closed enum, and the CLI's
   match over it has no catch-all.

   A `selfie` command repeats the `GlobalOptions` of the run that suggests it, right after `selfie`:
   `--package-directory`, `--dotfiles-directory`, `--state-directory` and `--environment`, each only
   when the command line gave it, with its value as it was typed. Without them the command would act
   on the configured repository and environment instead of the run's. A value from the configuration
   file is not repeated, since the command reads that file itself. An option whose value is not
   valid UTF-8 is left out, since its text would name another path, and a line under the sentence
   names it for the user to repeat by hand. A `mkdir` for such a path is not offered. `--verbose`
   and `--no-color` do not change what a command acts on, and `--allow-sudo` accepts a risk for one
   run, so none of the three is repeated. A command that names an environment to try instead leaves
   `--environment` out. Every constructor of a `selfie` command takes the options, and so does the
   CLI's own `formatters::selfie_command`, so a command cannot be built without deciding them. A
   source rule (§7.4) refuses a `selfie` command written out in a literal, outside the functions it
   lists. The MCP server takes no global options, so its commands repeat none.

   Two limits follow from showing a value inside a command. A value that holds a control character,
   such as a tab, is shown escaped with the note of §5.5, and is not rewritten into a form that
   would run. A value that holds a backtick is quoted correctly for a shell, but in a command set
   between backticks inside a sentence it reads as the closing one.
6. The MCP server writes each value's `Display`, which is its parts written raw. It therefore shows
   the same words as the CLI, without the CLI's escapes.
7. These types are `Composed`: `OperationSuccess`; the deploy state's `StateLoadFailure`,
   `StateSaveError`, `DeployStateWarning`, `DeployStateFailure` and `DeployStateNotice`; the
   `FileSystemError`, `IoFailure`, `AbsentReason` and `StatePathError` values those hold; a
   directory listing's `PackageListError` and the `DirectoryState` it holds; the name check's
   `NamespaceValidationError`; the `UnreadableDotfilesDirectory` a collection refuses; the
   `DotfilesDirectoryWarning` a command reading standalone dotfiles sends; the
   `TrackDirectoryRefusal` a standalone track gives over a directory it could not use; the
   `ApplyStop` an apply with `stop_on_error` gives for a stop other than the deploy state's; the
   `Message` a dotfile entry's `Refusal` carries as its sentence and its `Failure` as its sentence
   and its error, and the `Message` a track's `OperationFailure::Track` carries; the `Warning` a
   `PackageEvent::Warning` carries; the `Cancellation` a `PackageEvent::Canceled` carries; a
   package's `PackageError`; a repository's `PackageRepoError`, with the `UnwritableReason` it
   carries, and the `LookupFailure` that holds one; a `DependencyFailure`, with the `Message` an
   unreadable dependency's reason is; a spec file's read failure, `PackageParseError`, and the
   `PackageParseKind` it holds, with the `RefusedSpecFile`, `UnreadableSpecFile` and `SymlinkReason`
   that kind carries; the `Message` a not-found failure appends to name a spec file declaring the
   name; the `CollectionRefusal` a collection gives; the `UnplacedWrite` a spec write refused as
   unplaced carries; the `SyncError` a sync gives, with the `NotARepository` it refuses a directory
   outside any git repository with; a git sync's `GitSyncError`, a git status's `GitStatusError`,
   and the `GitFailure` a sync step fails with; a command's `TimedOut` and `UnusableDirectory`, and
   the `CommandFailure` an operation fails with when a command did; the `CommandError` a check's
   command fails with, the `CheckFailure` a check gives no answer with, with the `Message` its cause
   is, and the `UnknownStatus` a dependency's status is when selfie could not answer for it; the
   `OperationFailure` an operation fails with, with `Uncreatable`'s refusal; the `Message` that
   words an unknown key, naming it as a `Name`; and a validation issue's message, `IssueMessage`,
   which is a `Message` naming values as parts, the deploy state's notice or a `DirectoryIssue`, and
   which the issue's event payload carries; the `Message` a refused spec's reason is: a refused row,
   a `PackagesRefused` event, `spec info`'s refusals and the reason of the failure for a spec selfie
   will not use; the `Message` the warning that a run skips a spec file is; the `NamespaceConflict`
   that says a name is taken, naming each file that claims it; the sentence of a not-found failure,
   which names its hint's `name:` value as a `Name`; the `ConfigLoadError` loading the configuration
   gives; the `Message` that warns a run did not check collisions with sources it could not use,
   naming each `UncheckedSource`; and the `SkipReason` an entry row gives, naming a secret dry run's
   link destination as a path.
8. A new library sentence that names a value the CLI shows elsewhere as a `Name` or a `DisplayPath`
   is `Composed`. The CLI does not compose a new one from the value's fields. A refusal, a failure
   or a warning an event carries is a `Message` or another `Composed` type, not a `String`. An event
   may carry an `OperationFailure` itself, as a failed recommend does, when the CLI shows it through
   `received::failure`. Every warning travels as a `PackageEvent::Warning`, sent through
   `send_warning`. Its `Warning` has a variant of its own only for a kind an adapter tells apart,
   the deploy state's, the dotfiles directory's or the one for lost output, and is otherwise a
   `Message`. A step's progress text is a `Message`, whose values are names and paths, so it stays
   on one line. These stay plain strings: a suggestion, and a sentence the CLI words itself.

## Consequences

- Each kind has one constructor and one policy, so the CLI has one way to show a name, a path, a
  sentence, a tool's output, a line of content and a command. An escaping helper on the side has no
  printer to hand its `String` to.
- A test reading back what a printer wrote strips selfie's styling from the one `Shown` the printer
  was given; no printer builds a second, plain copy for it.
- A name or a path in a success summary, a deploy-state warning or failure, a filesystem error, a
  directory listing's error, a warning or refusal about the dotfiles directory, or a configuration
  issue that reports the deploy state or a directory has the spelling the table and the header give
  it. Those sentences are worded once, in the library.
- The spec-name rule refuses the four Hangul fillers (U+115F, U+1160, U+3164 and U+FFA0). They are
  the only strict-set characters `char::is_alphanumeric` admits, and refusing them is what makes
  §6.2's case for `track` hold.

Costs:

- Nearly every print call site changes. `print_warning(format!(..))` becomes a `shown!` over kinds,
  which is longer to write.
- A command with a note takes two lines or more, the command and its escaped note. Under a
  tab-indented heredoc or a multi-line command source the note looks like a copy of the command.
  That is accepted: it is what tells the command from a plain one that is drawn the same way and
  runs differently.
- A path converted by `to_string_lossy` and written into a `Prose` sentence is escaped at prose
  strictness. §2.2 keeps paths out of sentences where it matters, and no gate enforces it.
- Homoglyphs, such as a Cyrillic `а` in place of a Latin `a`, are not escaped by any kind.
- `syn` becomes a direct dev-dependency of `selfie-cli`.
- A `Composed` type writes its sentence as a builder chain instead of one format string, which reads
  worse than the sentence it builds. An error type among them writes `Display` and
  `std::error::Error` by hand instead of deriving them with thiserror.

Out of scope: the MCP server, which writes JSON and no terminal apart from its stderr log (§1.8);
the library's `Display` implementations, which stay for logs and the MCP server; and non-UTF-8
paths, which `DisplayPath` shows lossily, so two of them can read alike.

Reopen when selfie gains a second terminal renderer, such as a TUI, or when a part has to carry
something other than what a value is, such as emphasis or a link.
