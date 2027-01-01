//! Text from outside selfie, made safe to show on a terminal.
//!
//! A file name, a spec's text, a library message naming either, or a file's
//! content can carry characters that act on the terminal instead of showing:
//! an escape sequence that clears the screen or retitles the window, a carriage
//! return, a bidi override that shows `txt.exe` as `exe.txt`, or an invisible
//! character that makes one name read as another. Each is written as an escape
//! a reader can see: control characters as their Rust escapes (`\t`, `\u{1b}`),
//! everything else as its code point (`\u{202e}`).
//!
//! What a text is decides how much is escaped, and each kind of text is a type
//! that holds its escaped form: a [`Name`] or a [`DisplayPath`] escapes
//! strictly, since an invisible character, or a blank other than a space, in it
//! makes it read as another; a [`Content`] line of a file keeps its tabs;
//! [`Prose`] and a tool's [`Output`] escape only what can act on the terminal
//! or reorder the text, so emoji sequences and joiners render. A [`Command`]
//! escapes no more than that, and its note says when it would not paste and run
//! as it is shown, or holds a character that cannot be seen. selfie's own text is
//! a [`Literal`].

use std::borrow::Cow;
use std::fmt;

use selfie::commands::{BoundedText, Elision, Ends, RedactedText, open_word_start};
use selfie::parts::{GlobalOptions, SuggestedCommand};
use selfie_escape::{Sgr, escape_with, in_base_set, in_guard_set, in_strict_set, shows_nothing};

// One variant per distinct escape. `Name` and `DisplayPath` share `Strict`.
#[derive(Clone, Copy)]
enum Policy {
    // The strict set, a newline and a tab included, so the text stays on one
    // line.
    Strict,
    // The base set except a tab: one line of file content.
    Content,
    // The guard set and a tab; a newline stays.
    Prose,
    // The guard set, a newline and a tab kept, with selfie's own SGR sequences
    // handled as the `Sgr` says. A command a spec's author wrote takes it with
    // `Sgr::Escape`.
    Guard(Sgr),
    // This escapes the guard set, a newline and a tab, for a command on one
    // line. It escapes neither an invisible character nor a blank, so a command
    // holding only those still pastes as it runs; its note shows them.
    CommandLine,
}

// The one escaping function. Its callers are the kind constructors,
// `Name::is_plain`, `Command::note` and `guard`.
fn escape(text: &str, policy: Policy) -> Cow<'_, str> {
    match policy {
        Policy::Strict => escape_with(text, in_strict_set, Sgr::Escape),
        Policy::Content => escape_with(text, |c| c != '\t' && in_base_set(c), Sgr::Escape),
        Policy::Prose => escape_with(text, |c| c == '\t' || in_guard_set(c), Sgr::Escape),
        Policy::Guard(sgr) => escape_with(text, in_guard_set, sgr),
        Policy::CommandLine => escape_with(text, |c| !in_line_set(c), Sgr::Escape),
    }
}

/// Whether `c` belongs on one line of terminal text: it is neither a control,
/// a line break or a tab included, nor one of the characters `in_guard_set`
/// names. A character that renders as nothing is in the set, since it does not
/// act on the terminal. [`Policy::CommandLine`] escapes its complement.
pub(crate) fn in_line_set(c: char) -> bool {
    !(c.is_control() || in_guard_set(c))
}

/// The last line of `text`, which is where text drawn after it starts.
pub(crate) fn last_line(text: &str) -> &str {
    text.rsplit_once('\n').map_or(text, |(_, last)| last)
}

// `line`, one line of a command's output, as a terminal would leave it: only the
// text after its last carriage return kept, tabs and line breaks as spaces, and
// what could still reorder the text written as an escape.
//
// Give it, as `every_state`, only text of a `RedactedText` or a `BoundedText`: it
// neither redacts nor removes an escape sequence. The library does both with one
// parser. A second parser would leave text of a sequence it does not know in the
// middle of a URL, where the redaction no longer finds it.
fn on_screen(line: &str) -> String {
    // A carriage return redraws the line in place, so only the text after the
    // last one is still on screen: a progress meter shows its final state. A
    // part of invisible characters covers nothing, so it is passed over for one
    // that shows, and is kept only on a line where no part does.
    let states = || line.rsplit('\r');
    let shown = states()
        .find(|part| !shows_nothing(part))
        .or_else(|| states().find(|part| !part.trim().is_empty()))
        .unwrap_or_default()
        .replace(['\t', '\n'], " ");
    escape_with(&shown, in_guard_set, Sgr::Escape).into_owned()
}

// `line`, one line of a command's output, with the text each carriage return
// would redraw kept: its parts that show, in order, with ` | ` between two.
fn every_state(line: &str) -> String {
    let mut states = line.split('\r').filter(|part| !shows_nothing(part));
    let Some(first) = states.next() else {
        return on_screen(line);
    };
    // The blanks between two parts padded one to cover the other.
    let shown = states
        .fold(first.to_string(), |shown, state| {
            format!("{} | {}", shown.trim_end(), state.trim_start())
        })
        .replace(['\t', '\n'], " ");
    escape_with(&shown, in_guard_set, Sgr::Escape).into_owned()
}

/// Returns every line of `text`, each as [`Output::line`] shows one.
pub(crate) fn bound_lines(text: &BoundedText) -> Vec<Output> {
    lines_of(text.ends(), on_screen)
}

/// Returns the lines of what `text` holds of the first `at` bytes of its input,
/// or `None` when `at` is past its end or inside a character. The marker counts
/// only the elided bytes among those `at`.
///
/// Positions in the input are only known for a `text` whose
/// [`BoundedText::is_altered`] is false.
pub(crate) fn bound_lines_until(text: &BoundedText, at: u64) -> Option<Vec<Output>> {
    fn cut(text: &str, at: u64) -> Option<&str> {
        text.get(..usize::try_from(at).ok()?)
    }
    let ends = match text.ends() {
        Ends::Whole(text) => Ends::Whole(cut(text, at)?),
        Ends::Cut { head, elided, tail } => match at.checked_sub(head.len() as u64) {
            None | Some(0) => Ends::Whole(cut(head, at)?),
            Some(past) if past <= elided => Ends::Cut {
                head,
                elided: past,
                tail: "",
            },
            Some(past) => Ends::Cut {
                head,
                elided,
                tail: cut(tail, past - elided)?,
            },
        },
    };
    Some(lines_of(ends, on_screen))
}

// Returns the lines of `ends`, a `BoundedText`'s, each cleaned by `clean`, with a
// marker for the bytes cut from between them. The line the marker joins is
// cleaned in its parts, so a carriage return in the kept tail cannot erase the
// marker or the head's end.
//
// Nothing here redacts. The ends were redacted as one text, before the cut, and a
// second pass over one of them reads it without what stood beside it: the
// `user@host:path` of a path cut after a slash would show as a credential.
fn lines_of(ends: Ends, clean: fn(&str) -> String) -> Vec<Output> {
    let cleaned =
        |text: &str| -> Vec<Output> { text.lines().map(|line| Output(clean(line))).collect() };
    let (head, elided, tail) = match ends {
        Ends::Whole(text) => return cleaned(text),
        Ends::Cut { head, elided, tail } => (head, elided, tail),
    };
    // `before` keeps its last line break, so a blank line that ends it counts.
    let (before, head_end) = head.split_at(head.rfind('\n').map_or(0, |at| at + 1));
    let (tail_start, after) = tail.split_once('\n').unwrap_or((tail, ""));
    let mut lines = cleaned(before);
    lines.push(Output(format!(
        "{}{}{}",
        clean(head_end),
        Elision(elided),
        clean(tail_start)
    )));
    lines.extend(cleaned(after));
    lines
}

/// `block`, text a printer is about to write, as the stream gets it. Every
/// part of it from outside selfie must already have been escaped: this is a
/// second guard behind that, which escapes anything that could still act on
/// the terminal except a newline or a tab. selfie's own color and weight
/// sequences are kept when `colors` is on and removed when it is off.
pub(crate) fn guard(block: &str, colors: bool) -> Cow<'_, str> {
    escape(
        block,
        Policy::Guard(if colors { Sgr::Keep } else { Sgr::Strip }),
    )
}

/// How a caller styles text: a color, a weight, or both.
// A style in and a style out, never the styled text, so a paint cannot put
// other text in place of the text it styles.
pub(crate) type Paint = fn(console::Style) -> console::Style;

// `text` styled by `paint`, the styling written whatever the stream.
fn painted(text: String, paint: Paint) -> String {
    paint(console::Style::new().force_styling(true))
        .apply_to(text)
        .to_string()
}

// Returns `text` with `column` spaces after each line break, so every line
// after the first starts `column` columns in. An empty line stays empty.
fn hang_text(text: &str, column: usize) -> String {
    let indent = " ".repeat(column);
    let mut lines = text.split('\n');
    let mut hung = lines.next().unwrap_or_default().to_string();
    for line in lines {
        hung.push('\n');
        // Spaces on an empty line are trailing space, which shows nothing.
        if !line.is_empty() {
            hung.push_str(&indent);
        }
        hung.push_str(line);
    }
    hung
}

/// Text safe to print: every part of it from outside selfie has been escaped,
/// and only selfie styled it.
///
/// The printers that keep styling take this type, so text from outside selfie
/// reaches them only as one of the kinds, such as a [`Name`] or [`Prose`], or
/// through [`shown!`], whose arguments must each be [`Trusted`]; selfie's own
/// text reaches them as a [`Literal`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub(crate) struct Shown(String);

impl Shown {
    /// `items` joined by `separator`, each shown as it is.
    pub(crate) fn join(
        items: impl IntoIterator<Item = impl Into<Shown>>,
        separator: Literal,
    ) -> Self {
        Self(
            items
                .into_iter()
                .map(|item| item.into().0)
                .collect::<Vec<_>>()
                .join(separator.as_str()),
        )
    }

    /// `self` as [`guard`] leaves it: selfie's own styling kept when `colors`
    /// and removed otherwise.
    #[must_use]
    pub(crate) fn guarded(self, colors: bool) -> Self {
        Self(guard(&self.0, colors).into_owned())
    }

    /// `self` with `column` spaces after each line break, so its continuation
    /// lines start `column` columns in. An empty line stays empty.
    // Only the layout that places a text calls this, with the column where the
    // text starts.
    #[must_use]
    pub(crate) fn hang(self, column: usize) -> Self {
        if column == 0 || !self.0.contains('\n') {
            return self;
        }
        Self(hang_text(&self.0, column))
    }

    /// Returns `self` with each tab replaced by the spaces that reach the next
    /// tab stop, every eight columns from the start of the tab's line. Columns
    /// are counted as a terminal shows them, so styling takes none.
    // A layout that measures text to place it calls this, since a raw tab
    // takes one column in a measurement and up to eight on the terminal.
    #[must_use]
    pub(crate) fn tabs_expanded(self) -> Self {
        const TAB_STOP: usize = 8;
        if !self.0.contains('\t') {
            return self;
        }
        let mut expanded = String::with_capacity(self.0.len() + TAB_STOP);
        let mut line_start = 0;
        for (index, part) in self.0.split('\t').enumerate() {
            if index > 0 {
                let column = console::measure_text_width(&expanded[line_start..]);
                expanded.push_str(&" ".repeat(TAB_STOP - column % TAB_STOP));
            }
            if let Some(at) = part.rfind('\n') {
                line_start = expanded.len() + at + 1;
            }
            expanded.push_str(part);
        }
        Self(expanded)
    }

    /// Each line of `self`, as [`str::lines`] splits it.
    pub(crate) fn split_lines(&self) -> impl Iterator<Item = Shown> + '_ {
        self.0.lines().map(|line| Self(line.to_string()))
    }

    /// `self` styled by `paint`, whatever the stream. The printer removes the
    /// styling when the stream it writes to has colors off.
    #[must_use]
    pub(crate) fn painted(self, paint: Paint) -> Self {
        Self(painted(self.0, paint))
    }

    /// Returns the text, escapes and styling included.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the text, escapes and styling included, without copying it.
    pub(crate) fn into_string(self) -> String {
        self.0
    }

    // Only `shown!` calls this, once it has checked that every argument is
    // `Trusted`. A test holds every other file to that.
    #[doc(hidden)]
    pub(crate) fn __assembled(text: String) -> Self {
        Self(text)
    }
}

impl From<Literal> for Shown {
    fn from(text: Literal) -> Self {
        Self(text.0.to_string())
    }
}

impl fmt::Display for Shown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::ops::Deref for Shown {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl PartialEq<&str> for Shown {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

// `Trusted` requires this trait, which only this module can name, so no other
// module can implement `Trusted` for a type of its own. Its name is its own, so
// rustc's note on a refused implementation names no other crate's trait.
mod sealed {
    #[diagnostic::on_unimplemented(
        message = "only terminal_text.rs implements Trusted, and not for `{Self}`"
    )]
    pub trait TerminalTextSeal {}
}

/// A value [`shown!`] may format: text already safe to print, or a number.
///
/// Only this module implements it.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not Trusted, so shown! cannot format it",
    label = "escape it first, or write selfie's own text with lit!"
)]
pub(crate) trait Trusted: fmt::Display + sealed::TerminalTextSeal {}

macro_rules! trusted {
    ($($trusted:ty),*) => { $(impl sealed::TerminalTextSeal for $trusted {} impl Trusted for $trusted {})* };
}
// A `SafeTable` escapes every cell not built from a `Shown`, so a rendered
// table may be printed.
trusted!(Shown, Literal, crate::tables::SafeTable);
trusted!(
    u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize, f32, f64
);
impl<T: Trusted + ?Sized> sealed::TerminalTextSeal for &T {}
impl<T: Trusted + ?Sized> Trusted for &T {}

#[doc(hidden)]
pub(crate) fn trusted<T: Trusted>(value: T) -> T {
    value
}

// Whether every placeholder in `format` is `{}`, with `{{` as a literal brace.
// Any other placeholder can bring in a value `trusted` never saw: `{name}`
// captures a variable, and a width or precision argument such as `{:w$}` or
// `{:.*}` is read without the check. An index such as `{0}` is refused too,
// so the rule stays one a reader can check by eye.
#[doc(hidden)]
pub(crate) const fn only_empty_placeholders(format: &str) -> bool {
    let bytes = format.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if i + 1 == bytes.len() || (bytes[i + 1] != b'{' && bytes[i + 1] != b'}') {
                return false;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    true
}

/// Format a [`Shown`] from [`Trusted`] arguments, each placed by a `{}`.
///
/// A format with any other placeholder, such as `{name}`, `{0}`, `{:>4}` or
/// `{:.2}`, does not compile. `{{` and `}}` are literal braces.
macro_rules! shown {
    ($format:literal $(, $argument:expr)* $(,)?) => {{
        const _: () = assert!(
            $crate::terminal_text::only_empty_placeholders($format),
            "shown! takes only {{}} placeholders, so each argument is checked as Trusted"
        );
        $crate::terminal_text::Shown::__assembled(format!(
            $format $(, $crate::terminal_text::trusted(&$argument))*
        ))
    }};
}
pub(crate) use shown;

/// Holds selfie's own text, which is shown as it is written. Only [`lit!`]
/// makes one, from a string literal in selfie's source. The printer's guard
/// still escapes a control character or a color sequence in it that selfie's
/// own styling does not write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Literal(&'static str);

impl Literal {
    // Only `lit!` calls this, with a string-literal token: a `&'static str`
    // can also come from `String::leak`. A test holds every other file to
    // that.
    #[doc(hidden)]
    pub(crate) const fn __from_literal(text: &'static str) -> Self {
        Self(text)
    }

    /// Returns the text.
    pub(crate) const fn as_str(self) -> &'static str {
        self.0
    }
}

impl fmt::Display for Literal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// Makes a [`Literal`] from one string literal, and works in a `const`.
///
/// Anything but a string literal does not compile: a variable or a macro call
/// gets this macro's own error, and a literal of another type, such as `1` or
/// `b"x"`, gets rustc's type error.
macro_rules! lit {
    ($text:literal) => {
        $crate::terminal_text::Literal::__from_literal($text)
    };
    ($($other:tt)*) => {
        compile_error!("lit! takes one string literal")
    };
}
pub(crate) use lit;

// Each kind holds its escaped text, and only its constructors, below, build
// one. Each is `Trusted`, so `shown!` formats it, and becomes a `Shown` as it
// is.
macro_rules! kinds {
    ($($(#[$meta:meta])* $kind:ident;)*) => {$(
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
        pub(crate) struct $kind(String);

        impl fmt::Display for $kind {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        trusted!($kind);

        impl From<$kind> for Shown {
            fn from(text: $kind) -> Self {
                Self(text.0)
            }
        }
    )*};
}

kinds! {
    /// Holds a spec, package, environment or file-stem name, or a list item, on
    /// one line, with every invisible or controlling character, and every blank
    /// other than a space, shown as an escape.
    Name;
    /// Holds a path or a dotfile source, escaped as a [`Name`] is.
    // Escaped rather than dropped: dropping would show `evil\rgood` as the name
    // of a real file `evilgood`. Two names can still read alike in two ways,
    // both accepted: a backslash is not escaped, so a name holding the six
    // characters `\u{1b}` reads like one holding ESC, and `DisplayPath::of`
    // shows a path that is not UTF-8 lossily, so two such names can show the
    // same replacement characters.
    DisplayPath;
    /// Holds a library sentence, description, note or refusal reason. What
    /// could act on the terminal or reorder the text is escaped, a tab
    /// included, and its line breaks are kept.
    Prose;
    /// Holds one line of file content, as in a diff. A control, format or
    /// invisible character shows as an escape, a tab stays a tab, and a blank
    /// such as U+00A0 shows as written.
    Content;
    /// Holds what a tool printed, as a terminal would leave it: its colors are
    /// removed, a line redrawn by carriage returns shows its final state, or in
    /// [`Output::reason`] each of its states, tabs become spaces, no control character is left but the line breaks between
    /// its lines, what could reorder the text is escaped, and a URL's user name
    /// and password show as `***`.
    Output;
}

/// Holds a command for the user to run, or one a spec runs, escaped only where
/// showing it would act on the terminal or reorder the text, or break the one
/// line it is shown on. [`Command::note`] says when it would not paste and run
/// as it is shown, or holds a character that cannot be seen.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Command {
    shown: String,
    // Whether an escape stands in `shown` for a character of the command. The
    // escaped text alone cannot tell, since a command may hold the characters
    // `\u{1b}` or `\n` itself.
    altered: bool,
    // The flags the run was given that the command had to leave out.
    unwritable: Vec<&'static str>,
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.shown)
    }
}

trusted!(Command);

impl From<Command> for Shown {
    fn from(command: Command) -> Self {
        Self(command.shown)
    }
}

impl Name {
    /// Escapes `text`.
    pub(crate) fn new(text: &str) -> Self {
        Self(escape(text, Policy::Strict).into_owned())
    }

    /// Whether `text` shows as written when escaped as a name: nothing in it
    /// acts on the terminal, renders as nothing, or reads as another name.
    pub(crate) fn is_plain(text: &str) -> bool {
        matches!(escape(text, Policy::Strict), Cow::Borrowed(_))
    }

    /// Whether `text` holds nothing a reader would see as a name: each of its
    /// characters is whitespace or one a name's escape writes out, such as a
    /// Hangul filler. An empty `text` is blank.
    pub(crate) fn is_blank(text: &str) -> bool {
        shows_nothing(text)
    }
}

impl DisplayPath {
    /// Escapes `text`.
    pub(crate) fn new(text: &str) -> Self {
        Self(escape(text, Policy::Strict).into_owned())
    }

    /// Returns the escaped text.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// Shows `path`'s text as [`DisplayPath::new`] does.
    pub(crate) fn of(path: &std::path::Path) -> Self {
        // The one place outside tests a path's text is taken for display; the
        // rule in tests/source_rules.rs holds every other one to it.
        Self::new(&path.display().to_string())
    }
}

impl Prose {
    /// Escapes `text`.
    pub(crate) fn new(text: &str) -> Self {
        Self(escape(text, Policy::Prose).into_owned())
    }
}

impl Content {
    /// Escapes `line`.
    pub(crate) fn new(line: &str) -> Self {
        Self(escape(line, Policy::Content).into_owned())
    }
}

impl Output {
    /// Cleans `text`, a tool's whole output, line by line, keeping its line
    /// breaks and trimming the blank space around it.
    pub(crate) fn new(text: &str) -> Self {
        Self(
            text.trim()
                .lines()
                .map(|line| on_screen(RedactedText::new(line).as_ref()))
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }

    /// Cleans `line`, one line of a tool's output as it streams, without
    /// trimming it. A line break inside it shows as a space.
    pub(crate) fn line(line: &str) -> Self {
        Self(on_screen(RedactedText::new(line).as_ref()))
    }

    /// Cleans `text`, the output a sentence gives as the reason for a failure,
    /// into its lines, without the blank space around them. Each text a carriage
    /// return would redraw is kept, with ` | ` between two.
    // A redraw usually shows progress, and a terminal keeps only its last state.
    // In a reason, dropping the others could drop the error: `fatal: ...\rok`
    // would read `ok`.
    pub(crate) fn reason(text: &BoundedText) -> Vec<Self> {
        let mut lines = lines_of(text.ends(), every_state);
        let shows = |line: &Self| !line.0.trim().is_empty();
        lines.truncate(lines.iter().rposition(shows).map_or(0, |last| last + 1));
        lines.drain(..lines.iter().position(shows).unwrap_or(0));
        if let Some(first) = lines.first_mut() {
            first.0 = first.0.trim_start().to_string();
        }
        if let Some(last) = lines.last_mut() {
            last.0 = last.0.trim_end().to_string();
        }
        lines
    }

    /// Cleans `line`, a line that is still arriving, as [`Output::line`] does,
    /// less a last word that may hold a credential whose `@` has yet to arrive.
    pub(crate) fn unfinished(line: &str) -> Self {
        let mut text = on_screen(RedactedText::new(line).as_ref());
        text.truncate(open_word_start(&text).unwrap_or(text.len()));
        Self(text)
    }

    /// Returns the cleaned text.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// Each variant is one word of a command selfie composes.
pub(crate) enum Word<'a> {
    /// Holds selfie's own word, such as `mkdir` or `--`, which goes in as
    /// written.
    Literal(Literal),
    /// Holds a name from outside selfie passed as a command's operand, quoted
    /// whole as one shell word, a leading `~` included, after `--` when it
    /// starts with a dash.
    Operand(&'a str),
    /// Holds one of selfie's flags and a name from outside selfie as its value,
    /// quoted whole as one shell word and joined to the flag when it starts with
    /// a dash.
    Option(Literal, &'a str),
    /// Holds the global options a run was given, which are shell words already.
    Given(&'a GlobalOptions),
}

impl Word<'_> {
    // Renders the word as the shell reads it, or returns `None` for a word no
    // shell word can carry, one holding NUL.
    fn quoted(self) -> Option<String> {
        match self {
            Self::Literal(word) => Some(word.as_str().to_string()),
            Self::Operand(name) => selfie::fs::shell_operand(name),
            Self::Option(flag, name) => selfie::fs::shell_option(flag.as_str(), name),
            Self::Given(options) => Some(options.to_string()),
        }
    }
}

impl Command {
    // The one place a command is escaped, so each is known to be altered or not.
    fn escaped(text: &str, policy: Policy) -> Self {
        let shown = escape(text, policy);
        Self {
            altered: matches!(shown, Cow::Owned(_)),
            shown: shown.into_owned(),
            unwritable: Vec::new(),
        }
    }

    /// Builds a command selfie composes from `words`, joined by spaces on one
    /// line. Each argument from outside selfie is quoted as one shell word, and
    /// a line break or a tab in one shows as an escape. Returns `None` when an
    /// argument holds NUL, which no shell word can carry, so no command is the
    /// remedy.
    pub(crate) fn composed<'a>(words: impl IntoIterator<Item = Word<'a>>) -> Option<Self> {
        let mut unwritable = Vec::new();
        let mut words: Vec<String> = words
            .into_iter()
            .inspect(|word| {
                if let Word::Given(options) = word {
                    unwritable.extend(options.unwritable());
                }
            })
            .map(Word::quoted)
            .collect::<Option<_>>()?;
        // Global options that were not given are no word. An empty operand is
        // quoted by now, so it is kept.
        words.retain(|word| !word.is_empty());
        Some(Self {
            unwritable,
            ..Self::escaped(&words.join(" "), Policy::CommandLine)
        })
    }

    /// Builds a command from `program`, the options of `command`, selfie's own
    /// `words` and the operands of `command`, joined by spaces on one line. The
    /// library quoted the options and the operands when it built `command`. A line
    /// break or a tab in one shows as an escape.
    pub(crate) fn with_quoted(
        program: Literal,
        words: &[Literal],
        command: &SuggestedCommand,
    ) -> Self {
        let options = command.options().to_string();
        let mut line = vec![program.as_str(), &options];
        line.extend(words.iter().map(|literal| literal.as_str()));
        line.push(command.word());
        line.retain(|word| !word.is_empty());
        Self {
            unwritable: command.options().unwritable().to_vec(),
            ..Self::escaped(&line.join(" "), Policy::CommandLine)
        }
    }

    /// Shows a command a spec's author wrote as written, keeping its line
    /// breaks and tabs for the layout to place.
    pub(crate) fn written(text: &str) -> Self {
        Self::escaped(text, Policy::Guard(Sgr::Escape))
    }

    /// Shows a command a spec's author wrote on one line, where a line break
    /// or a tab in it shows as an escape.
    // A dotfile's command source sits in a slot one line high (an entry row's
    // source column, a list cell), so a kept line break would break the columns
    // after it. ADR 0014 §1 lists a dotfile source under DisplayPath and §5.4
    // names only install and check commands; this reads a command source as an
    // author's command shown on one line.
    pub(crate) fn one_line(text: &str) -> Self {
        Self::escaped(text, Policy::CommandLine)
    }

    /// Returns the whole command with every invisible character, every blank
    /// other than a space and every tab shown as an escape and its line breaks
    /// kept, when an escape stands in the command as shown, or it holds a tab, an
    /// invisible character or such a blank. A line break shown as one calls for no
    /// note.
    ///
    /// A command with no note can still differ from the real one in a table: a
    /// space at the end of a line does not show, and each line after the first
    /// is indented. A note does not say which of its escapes the command spells
    /// out itself.
    pub(crate) fn note(&self) -> Option<Shown> {
        if !self.needs_note() {
            return None;
        }
        // Escaping what is already escaped changes nothing, so the strict
        // escape of the shown text is the strict escape of the command. It
        // escapes line by line, so each line of the note matches a line of the
        // command.
        let lines = self
            .shown
            .split('\n')
            .map(|line| escape(line, Policy::Strict));
        Some(Shown(lines.collect::<Vec<_>>().join("\n")))
    }

    // Whether something in the command as shown keeps it from pasting and running
    // as the real one, or cannot be seen: an escape, a tab, or a character of the
    // strict set. A space at the end of a line and the layout's own indent are
    // not looked for.
    //
    // A tab counts, because every layout draws one as spaces: `<<-EOF` strips
    // leading tabs and not spaces, so a heredoc indented with tabs can end where
    // one drawn the same way does not.
    fn needs_note(&self) -> bool {
        self.altered || self.shown.contains(|c| c != '\n' && in_strict_set(c))
    }
}

/// Returns `count` spaces.
pub(crate) fn spaces(count: usize) -> Shown {
    Shown(" ".repeat(count))
}

/// Returns the terminal columns `text` takes as shown, styling excluded.
pub(crate) fn width(text: &(impl Trusted + ?Sized)) -> usize {
    console::measure_text_width(&text.to_string())
}

/// Returns `text` followed by the spaces that make it `columns` terminal
/// columns wide, or `text` alone when it is already that wide or wider.
pub(crate) fn padded(text: &(impl Trusted + ?Sized), columns: usize) -> Shown {
    let fill = columns.saturating_sub(width(text));
    shown!("{}{}", text, spaces(fill))
}

/// Labels the note under a command, which [`Command::note`] gives.
pub(crate) const ESCAPED: Literal = lit!("Escaped");

/// Returns `text`, followed by `command` on a line of its own and the
/// command's note under it, or `text` alone when there is no command.
// The command gets a line of its own because a quoted word may hold any
// delimiter a sentence could put around it, a backtick included.
pub(crate) fn then_command(text: Shown, command: Option<&Command>) -> Shown {
    match command {
        Some(command) => noted(shown!("{}\n{}", text, command), command),
        None => text,
    }
}

/// Returns `text`, followed by `command`'s note on a line of its own after
/// `Escaped: `, and by a line naming the options to repeat by hand when the
/// command left one out. Returns `text` alone when neither applies.
pub(crate) fn noted(text: Shown, command: &Command) -> Shown {
    all_noted(text, &[command])
}

/// Returns `text`, which names each of `commands`, followed by what [`noted`]
/// adds for each. The options to repeat by hand are named once.
pub(crate) fn all_noted(text: Shown, commands: &[&Command]) -> Shown {
    let text = commands
        .iter()
        .filter_map(|command| command.note())
        .fold(text, |text, note| shown!("{}\n{}: {}", text, ESCAPED, note));
    // The commands of one run left out the same options.
    let Some(flags) = commands
        .iter()
        .map(|command| &command.unwritable)
        .find(|flags| !flags.is_empty())
    else {
        return text;
    };
    let values = if flags.len() == 1 {
        lit!("its value")
    } else {
        lit!("their values")
    };
    shown!(
        "{}\nRepeat {} by hand: {} cannot be written as text.",
        text,
        Shown::join(flags.iter().map(|flag| Name::new(flag)), lit!(", ")),
        values
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use selfie::commands::LineCut;

    // Trusted requires the seal, which is private to this module, so no other
    // module can mark a type Trusted. This stops compiling once it does not.
    static_assertions::assert_trait_sub_all!(Trusted: sealed::TerminalTextSeal);

    // Blank is what shows as no name at all: whitespace and the characters a
    // name's escape writes out. One visible character makes it not blank.
    #[test]
    fn a_text_is_blank_when_nothing_in_it_shows() {
        for blank in [
            "",
            " ",
            "\t\n",
            "\u{a0}",
            "\u{3164}",
            "\u{115f}\u{200b}",
            " \u{ffa0} ",
        ] {
            assert!(Name::is_blank(blank), "{blank:?} is blank");
        }
        for shown in ["a", " a ", "\u{3164}a", "-"] {
            assert!(!Name::is_blank(shown), "{shown:?} is not blank");
        }
    }

    // Each kind against each class of character, as (text, name, prose,
    // content, output, guarded without colors, guarded with them). A path
    // escapes as a name does.
    #[test]
    fn each_kind_escapes_each_class() {
        let own = "\u{1b}[31mx\u{1b}[0m";
        let rows = [
            (
                "a\u{1b}[2Jb",
                "a\\u{1b}[2Jb",
                "a\\u{1b}[2Jb",
                "a\\u{1b}[2Jb",
                "ab",
                "a\\u{1b}[2Jb",
                "a\\u{1b}[2Jb",
            ),
            ("a\rb", "a\\rb", "a\\rb", "a\\rb", "b", "a\\rb", "a\\rb"),
            ("a\nb", "a\\nb", "a\nb", "a\\nb", "a b", "a\nb", "a\nb"),
            ("a\tb", "a\\tb", "a\\tb", "a\tb", "a b", "a\tb", "a\tb"),
            (
                "a\u{7f}b",
                "a\\u{7f}b",
                "a\\u{7f}b",
                "a\\u{7f}b",
                "ab",
                "a\\u{7f}b",
                "a\\u{7f}b",
            ),
            (
                "a\u{85}b",
                "a\\u{85}b",
                "a\\u{85}b",
                "a\\u{85}b",
                "ab",
                "a\\u{85}b",
                "a\\u{85}b",
            ),
            (
                "a\u{202E}b",
                "a\\u{202e}b",
                "a\\u{202e}b",
                "a\\u{202e}b",
                "a\\u{202e}b",
                "a\\u{202e}b",
                "a\\u{202e}b",
            ),
            (
                "a\u{2066}b",
                "a\\u{2066}b",
                "a\\u{2066}b",
                "a\\u{2066}b",
                "a\\u{2066}b",
                "a\\u{2066}b",
                "a\\u{2066}b",
            ),
            (
                "a\u{61C}b",
                "a\\u{61c}b",
                "a\\u{61c}b",
                "a\\u{61c}b",
                "a\\u{61c}b",
                "a\\u{61c}b",
                "a\\u{61c}b",
            ),
            (
                "a\u{E0041}b",
                "a\\u{e0041}b",
                "a\\u{e0041}b",
                "a\\u{e0041}b",
                "a\\u{e0041}b",
                "a\\u{e0041}b",
                "a\\u{e0041}b",
            ),
            (
                "a\u{2028}b",
                "a\\u{2028}b",
                "a\\u{2028}b",
                "a\\u{2028}b",
                "a\\u{2028}b",
                "a\\u{2028}b",
                "a\\u{2028}b",
            ),
            (
                "a\u{200B}b",
                "a\\u{200b}b",
                "a\u{200B}b",
                "a\\u{200b}b",
                "a\u{200B}b",
                "a\u{200B}b",
                "a\u{200B}b",
            ),
            (
                "a\u{200D}b",
                "a\\u{200d}b",
                "a\u{200D}b",
                "a\\u{200d}b",
                "a\u{200D}b",
                "a\u{200D}b",
                "a\u{200D}b",
            ),
            (
                "a\u{FE0F}b",
                "a\\u{fe0f}b",
                "a\u{FE0F}b",
                "a\\u{fe0f}b",
                "a\u{FE0F}b",
                "a\u{FE0F}b",
                "a\u{FE0F}b",
            ),
            (
                "a\u{FEFF}b",
                "a\\u{feff}b",
                "a\u{FEFF}b",
                "a\\u{feff}b",
                "a\u{FEFF}b",
                "a\u{FEFF}b",
                "a\u{FEFF}b",
            ),
            (
                "a\u{AD}b",
                "a\\u{ad}b",
                "a\u{AD}b",
                "a\\u{ad}b",
                "a\u{AD}b",
                "a\u{AD}b",
                "a\u{AD}b",
            ),
            (
                "a\u{A0}b",
                "a\\u{a0}b",
                "a\u{A0}b",
                "a\u{A0}b",
                "a\u{A0}b",
                "a\u{A0}b",
                "a\u{A0}b",
            ),
            (
                "a\u{2800}b",
                "a\\u{2800}b",
                "a\u{2800}b",
                "a\u{2800}b",
                "a\u{2800}b",
                "a\u{2800}b",
                "a\u{2800}b",
            ),
            (
                "a\u{3000}b",
                "a\\u{3000}b",
                "a\u{3000}b",
                "a\u{3000}b",
                "a\u{3000}b",
                "a\u{3000}b",
                "a\u{3000}b",
            ),
            (
                "cafe\u{301}",
                "cafe\u{301}",
                "cafe\u{301}",
                "cafe\u{301}",
                "cafe\u{301}",
                "cafe\u{301}",
                "cafe\u{301}",
            ),
            (
                own,
                "\\u{1b}[31mx\\u{1b}[0m",
                "\\u{1b}[31mx\\u{1b}[0m",
                "\\u{1b}[31mx\\u{1b}[0m",
                "x",
                "x",
                own,
            ),
        ];
        for (text, name, prose, content, output, plain, colored) in rows {
            let shown = (
                Name::new(text).to_string(),
                DisplayPath::new(text).as_str().to_owned(),
                Prose::new(text).to_string(),
                Content::new(text).to_string(),
                Output::line(text).to_string(),
                guard(text, false).into_owned(),
                guard(text, true).into_owned(),
            );
            let expected = (name, name, prose, content, output, plain, colored);
            assert_eq!(
                (
                    shown.0.as_str(),
                    shown.1.as_str(),
                    shown.2.as_str(),
                    shown.3.as_str(),
                    shown.4.as_str(),
                    shown.5.as_str(),
                    shown.6.as_str()
                ),
                expected,
                "{text:?}"
            );
        }
    }

    // Each row pairs a text with how `written` and `one_line` show it. A
    // command is not a name: a blank or an invisible character in it shows as
    // written, so it pastes as it runs. Only what acts on the terminal or
    // reorders the text is escaped, and on one line a line break and a tab are
    // escaped too.
    #[test]
    fn each_command_constructor_escapes_each_class() {
        let own = "\u{1b}[31mx\u{1b}[0m";
        let rows = [
            ("a\u{1b}[2Jb", "a\\u{1b}[2Jb", "a\\u{1b}[2Jb"),
            ("a\rb", "a\\rb", "a\\rb"),
            ("a\nb", "a\nb", "a\\nb"),
            ("a\tb", "a\tb", "a\\tb"),
            ("a\u{7f}b", "a\\u{7f}b", "a\\u{7f}b"),
            ("a\u{85}b", "a\\u{85}b", "a\\u{85}b"),
            ("a\u{202E}b", "a\\u{202e}b", "a\\u{202e}b"),
            ("a\u{E0041}b", "a\\u{e0041}b", "a\\u{e0041}b"),
            ("a\u{2028}b", "a\\u{2028}b", "a\\u{2028}b"),
            ("a\u{200B}b", "a\u{200B}b", "a\u{200B}b"),
            ("a\u{A0}b", "a\u{A0}b", "a\u{A0}b"),
            ("a\u{2800}b", "a\u{2800}b", "a\u{2800}b"),
            ("cafe\u{301}", "cafe\u{301}", "cafe\u{301}"),
            (
                "echo 'a\u{A0}b'\n\u{200B}x",
                "echo 'a\u{A0}b'\n\u{200B}x",
                "echo 'a\u{A0}b'\\n\u{200B}x",
            ),
            (own, "\\u{1b}[31mx\\u{1b}[0m", "\\u{1b}[31mx\\u{1b}[0m"),
        ];
        for (text, written, one_line) in rows {
            assert_eq!(
                (
                    Command::written(text).to_string().as_str(),
                    Command::one_line(text).to_string().as_str()
                ),
                (written, one_line),
                "{text:?}"
            );
        }
    }

    // A command has a note when an escape stands in it for a character, or when
    // it holds a tab, which is drawn as spaces, or a character that cannot be
    // seen. A line break shown as one gives none, and neither does a command
    // that spells out an escape itself. A written command's note keeps its line
    // breaks, so each of its lines sits under the line it explains.
    #[test]
    fn a_note_appears_when_the_command_would_not_run_as_shown_or_hides_a_character() {
        let note = |command: Command| command.note().map(Shown::into_string);

        for plain in [
            "brew install bat",
            "echo 日本 café\nnext",
            "cat <<EOF\n  one\nEOF",
            "printf '\\u{1b}[2J\\n\\t'",
        ] {
            assert_eq!(note(Command::written(plain)), None, "{plain:?}");
        }
        assert_eq!(note(Command::one_line("printf '\\u{1b}\\n\\t'")), None);
        for (command, expected) in [
            (
                Command::written("cat <<-EOF\n\tone\n\tEOF"),
                "cat <<-EOF\n\\tone\n\\tEOF",
            ),
            (Command::one_line("echo a\necho b"), "echo a\\necho b"),
            (Command::one_line("echo 'a\tb'"), "echo 'a\\tb'"),
            (Command::written("echo \u{1b}[2J"), "echo \\u{1b}[2J"),
            (Command::written("a\rb"), "a\\rb"),
            (Command::written("a\u{202E}b"), "a\\u{202e}b"),
            (Command::written("echo a\u{200B}b"), "echo a\\u{200b}b"),
            (Command::written("👩\u{200D}🚀"), "👩\\u{200d}🚀"),
            (Command::written("❤\u{FE0F}"), "❤\\u{fe0f}"),
            (
                Command::written("echo 'a\u{A0}b'\n\tdone"),
                "echo 'a\\u{a0}b'\n\\tdone",
            ),
            (
                Command::one_line("echo a\u{2800}\nb"),
                "echo a\\u{2800}\\nb",
            ),
            (Command::one_line("a\u{1b}b\n\tc"), "a\\u{1b}b\\n\\tc"),
            (Command::one_line("a\r\nb"), "a\\r\\nb"),
        ] {
            assert_eq!(note(command).as_deref(), Some(expected));
        }
    }

    // A command selfie composes shows a line break in an argument as an escape,
    // so it does not run as shown, and its note says so.
    #[test]
    fn a_composed_command_is_noted_when_an_argument_shows_escaped() {
        let note = |name: &str| {
            Command::composed([Word::Literal(lit!("selfie")), Word::Operand(name)])
                .expect("no NUL")
                .note()
                .map(Shown::into_string)
        };

        assert_eq!(note("tool"), None);
        assert_eq!(note("a b"), None);
        assert_eq!(note("a\nb").as_deref(), Some("selfie 'a\\nb'"));
        assert_eq!(note("a\u{1b}b").as_deref(), Some("selfie 'a\\u{1b}b'"));
        assert_eq!(note("a\u{A0}b").as_deref(), Some("selfie 'a\\u{a0}b'"));
    }

    // Each argument from outside selfie is one shell word, quoted only where
    // the shell would split or expand it. A path keeps a leading `~/` outside
    // the quotes so the shell expands it; a name is quoted whole. A line break
    // or a tab in an argument shows as an escape. An argument holding NUL,
    // which no shell word can carry, leaves no command at all.
    #[test]
    fn a_composed_command_quotes_each_argument() {
        let mkdir = |word: Word<'_>| {
            Command::composed([Word::Literal(lit!("mkdir")), word])
                .map(|command| command.to_string())
        };
        let some = |text: &str| Some(text.to_string());

        assert_eq!(mkdir(Word::Operand("tool")), some("mkdir tool"));
        assert_eq!(mkdir(Word::Operand("~/x")), some("mkdir '~/x'"));
        assert_eq!(mkdir(Word::Operand("~x")), some("mkdir '~x'"));
        assert_eq!(mkdir(Word::Operand("café")), some("mkdir 'café'"));
        assert_eq!(mkdir(Word::Operand("it's")), some("mkdir \"it's\""));
        assert_eq!(mkdir(Word::Operand("a\0b")), None);
    }

    // A note goes on a line of its own under the text naming the command, and
    // there is no line when there is no note.
    #[test]
    fn noted_puts_the_note_on_its_own_line() {
        let text = || Shown::from(lit!("Run it."));
        assert_eq!(noted(text(), &Command::written("true")), "Run it.");
        assert_eq!(
            noted(text(), &Command::written("a\u{200B}")),
            "Run it.\nEscaped: a\\u{200b}"
        );
    }

    // An option whose value is not text is named under the sentence, once however
    // many commands left it out, after the note of each command.
    #[cfg(unix)]
    #[test]
    fn an_option_left_out_is_named_once_for_repeating_by_hand() {
        use std::os::unix::ffi::OsStrExt as _;

        let not_text = || Some(std::ffi::OsStr::from_bytes(b"/s\xff").into());
        let given = |package_directory| {
            GlobalOptions::repeating(&selfie::config::Overrides {
                package_directory,
                state_directory: not_text(),
                ..Default::default()
            })
            .unwrap()
        };
        let one = given(Some("a\u{A0}b".into()));
        let built = Command::composed([Word::Literal(lit!("selfie")), Word::Given(&one)]).unwrap();
        let both = given(not_text());
        let quoted = SuggestedCommand::deploy_all(&both);
        let quoted = Command::with_quoted(lit!("selfie"), &[lit!("x")], &quoted);
        let text = || Shown::from(lit!("Run it."));

        let note = "Escaped: selfie --package-directory 'a\\u{a0}b'";
        assert_eq!(
            all_noted(text(), &[&built, &built]),
            format!(
                "Run it.\n{note}\n{note}\nRepeat --state-directory by hand: its value cannot be \
                 written as text."
            )
            .as_str()
        );
        assert_eq!(quoted.to_string(), "selfie x");
        assert_eq!(
            noted(text(), &quoted),
            "Run it.\nRepeat --package-directory, --state-directory by hand: their values cannot \
             be written as text."
        );
    }

    // A name shows as written exactly when escaping leaves it unchanged.
    #[test]
    fn a_plain_name_is_one_escaping_leaves_unchanged() {
        for text in ["plain-name", "café", "e\u{301}", "a b"] {
            assert!(Name::is_plain(text), "{text:?}");
        }
        for text in ["a\u{200B}b", "a\nb", "a\u{1b}b"] {
            assert!(!Name::is_plain(text), "{text:?}");
        }
    }

    // Two names that differ only by such a character never read as one name.
    #[test]
    fn names_differing_by_one_such_character_read_differently() {
        let names = [
            "evilgood",
            "evil\rgood",
            "evil\ngood",
            "evil\u{1b}good",
            "evil\u{202E}good",
            "evil\u{200B}good",
            "evil\u{FEFF}good",
            "evil\u{E0041}good",
            "evil\u{FE0F}good",
            "evil good",
            "evil\u{A0}good",
            "evil\u{2800}good",
            "evil\u{3000}good",
        ];

        let shown: std::collections::BTreeSet<Name> =
            names.iter().map(|name| Name::new(name)).collect();

        assert_eq!(shown.len(), names.len(), "{shown:?}");
    }

    // A tool's whole output loses the blank space around it and keeps the line
    // breaks and indentation inside it. One streamed line is not trimmed, and a
    // line break inside it shows as a space, since it ends a word.
    #[test]
    fn output_trims_a_whole_output_and_not_a_line() {
        assert_eq!(Output::new("\n  1.2.3\n").to_string(), "1.2.3");
        assert_eq!(Output::new("\n\none\n  two\n\n").to_string(), "one\n  two");
        assert_eq!(Output::line("  indented").to_string(), "  indented");
        assert_eq!(Output::line("a\nb").to_string(), "a b");
    }

    // One of each kind of sequence a terminal hides, some of them unknown to
    // `console`: a private control sequence, a title ended either way and one
    // opened by U+009D, and the strings that `ESC P`, `ESC _`, `ESC ^` and `ESC X`
    // open.
    const SEQUENCES: [&str; 8] = [
        "\u{1b}[>4;2m",
        "\u{1b}]0;a b\u{7}",
        "\u{1b}]0;a b\u{1b}\\",
        "\u{9d}0;x\u{7}",
        "\u{1b}Px\u{1b}\\",
        "\u{1b}_x\u{1b}\\",
        "\u{1b}^x\u{1b}\\",
        "\u{1b}Xx\u{1b}\\",
    ];

    // The text of a sequence shows nowhere, so it splits no credential.
    #[test]
    fn output_hides_a_credential_that_any_sequence_splits() {
        for sequence in SEQUENCES {
            let text = format!("https:{sequence}//user:{sequence}hunter2@host/r");
            assert_eq!(
                Output::line(&text).as_str(),
                "https://***@host/r",
                "{text:?}"
            );
            assert_eq!(
                Output::new(&text).as_str(),
                "https://***@host/r",
                "{text:?}"
            );
            let text = text + " ";
            assert_eq!(Output::unfinished(&text).as_str(), "https://***@host/r ");
        }
    }

    // Every tool's output is redacted here, whichever printer shows it, also when
    // a color splits the URL. A package's version is not a credential.
    #[test]
    fn output_hides_a_url_credential() {
        for text in [
            "get https://user:hunter2@host/r",
            "get \u{1b}[4mhttps:\u{1b}[0m//user:hunter2\u{1b}[1m@host/r",
        ] {
            assert_eq!(Output::line(text).as_str(), "get https://***@host/r");
            assert_eq!(Output::new(text).as_str(), "get https://***@host/r");
        }
        assert_eq!(
            Output::line("python@3.14 from git@github.com:o/r").as_str(),
            "python@3.14 from ***@github.com:o/r"
        );
    }

    // Every byte of a URL can be the last to have arrived, with an escape
    // sequence or a control character inside its scheme or not. A frame then
    // shows none of the credential, and a cut leaves none to show.
    #[test]
    fn an_arriving_url_shows_no_credential() {
        for gap in SEQUENCES
            .into_iter()
            .chain(["", "\u{1b}[0m", "\u{8}", "\u{b}"])
        {
            for text in [
                format!("get https:{gap}//user:hunter2@host/r"),
                format!("https:/{gap}/hunter2@host/r"),
                format!("https{gap}://user{gap}:hunter2{gap}@host/r"),
                format!("get x=hunter2hunter2hunter2{gap}@host:r"),
                format!("https://a.example/?next=hunter2hunter2hunter2{gap}@host:r"),
            ] {
                let whole = Output::line(&text);
                let hidden = format!("***{}", &text[text.len() - "@host/r".len()..]);
                assert!(whole.as_str().contains(&hidden), "{whole}");
                for at in (1..=text.len()).filter(|&at| text.is_char_boundary(at)) {
                    let frame = Output::unfinished(&text[..at]);
                    // A user this short is not taken for a token.
                    let shows_no_token = match frame.as_str().split_once('=') {
                        Some((_, user)) => user.len() < 20,
                        None => !frame.as_str().contains("hu"),
                    };
                    assert!(
                        shows_no_token || frame.as_str().contains("***@"),
                        "{at} bytes of {text:?}"
                    );
                    let shown = match LineCut::of(&text[..at]) {
                        LineCut::Drop(_) => panic!("{text:?} has no carriage return"),
                        LineCut::At(cut) => {
                            let (first, rest) = text.split_at(cut);
                            format!("{}{}", Output::line(first), Output::line(rest))
                        }
                        LineCut::Hold(held) => Output::line(&(held + &text[at..])).to_string(),
                    };
                    // A cut this early can hide the name of the scheme as well.
                    assert!(
                        shown.ends_with(&hidden) && !shown.contains("hu"),
                        "{at} bytes of {text:?}: {shown}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_frame_keeps_a_last_word_that_holds_no_credential() {
        for (text, shown) in [
            ("get https://ghcr.io/a", "get https://ghcr.io/a"),
            ("Resolving deltas:", "Resolving deltas:"),
            ("50% 00:12<00:34", "50% 00:12<00:34"),
            ("get 12345:67890", "get 12345:67890"),
            ("get tok@host", "get "),
            ("get https://ghcr.io", "get "),
        ] {
            assert_eq!(Output::unfinished(text).as_str(), shown);
        }
    }

    // A redrawn line whose last part is blank shows its last part with text, so
    // a progress meter ending in a bare carriage return shows its final state.
    #[test]
    fn a_redrawn_line_shows_its_last_state() {
        assert_eq!(Output::line("10%\r50%\r100%\r").to_string(), "100%");
        assert_eq!(Output::line("old\rnew").to_string(), "new");
        for invisible in ["\u{200B}", "\u{FEFF}", " \u{2060}\u{202E}"] {
            assert_eq!(Output::line(&format!("50%\r{invisible}")).as_str(), "50%");
        }
        // With nothing else on the line, what is there stays as written.
        assert_eq!(Output::line("\u{200B}\r").as_str(), "\u{200B}");
        assert_eq!(Output::line("\u{202E}").as_str(), "\\u{202e}");
    }

    // A reason keeps every text a carriage return would redraw, so what follows
    // the error on its line cannot replace it.
    #[test]
    fn a_reason_keeps_every_state_of_a_redrawn_line() {
        for (text, shown) in [
            ("fatal: mismatch\r\u{200B}", "fatal: mismatch"),
            ("long error text\rok", "long error text | ok"),
            ("  10%  \r \r\t50%\rdone\r\n", "10% | 50% | done"),
            ("a\n  b \rc\r\n\n d", "a\n  b | c\n\n d"),
            ("\n\n one\n \n", "one"),
            ("e\u{202E}\rf\tg", "e\\u{202e} | f g"),
            ("\u{202E}", "\\u{202e}"),
            ("", ""),
        ] {
            let lines = Output::reason(&BoundedText::bound(text.as_bytes()));
            let lines: Vec<&str> = lines.iter().map(Output::as_str).collect();
            assert_eq!(lines.join("\n"), shown, "{text:?}");
        }
    }

    // The marker for a cut stays between the two ends, as does the line it cuts.
    #[test]
    fn a_reasons_cut_shows_between_its_ends() {
        let head = format!("{}\nError: auth failed for vau", "a".repeat(973));
        let tail = format!("ownloading 99%\rdone\n{}", "z".repeat(980));
        assert_eq!((head.len(), tail.len()), (1000, 1000));
        let text = format!("{head}{}{tail}", "m".repeat(3000));

        let lines = Output::reason(&BoundedText::bound(text.as_bytes()));

        assert_eq!(
            lines[1].as_str(),
            "Error: auth failed for vau… (3000 bytes elided) …ownloading 99% | done"
        );
        assert_eq!(lines.len(), 3);
    }

    // The ends of a cut text were redacted as one text, so neither is redacted
    // again: a path cut after a slash is not a credential, and the marker stays
    // whole beside a word holding an `@`. A credential shows on neither side.
    #[test]
    fn a_cut_text_is_not_redacted_again() {
        let filler = |text: &str, len: usize| text.repeat(len);
        let head = format!("{} https://hunter2@host/r /srv/", filler("a", 974));
        let tail = format!("name@host:path from hunter2@host:r {}", filler("z", 969));
        let text = format!("{head}{}{tail}", filler("m", 2999) + "/");

        let bounded = BoundedText::bound(text.as_bytes());
        let Ends::Cut { tail, .. } = bounded.ends() else {
            panic!("the text is cut");
        };
        assert!(tail.starts_with("name@host"), "{tail}");

        for lines in [bound_lines(&bounded), Output::reason(&bounded)] {
            let [line] = lines.as_slice() else {
                panic!("one line, got {lines:?}");
            };
            let shown = line.as_str();
            assert!(shown.contains(" bytes elided) …"), "{shown}");
            assert!(shown.contains("name@host:path from ***@host:r"), "{shown}");
            assert!(shown.contains("https://***@host/r /srv/"), "{shown}");
            assert!(!shown.contains("hunter2"), "{shown}");
        }
    }

    // Blank lines beside the cut are lines of the text, on either side of it.
    #[test]
    fn a_blank_line_beside_a_cut_shows() {
        let text = format!(
            "{}\n\n{}\n\n{}",
            "a".repeat(998),
            "m".repeat(3000),
            "z".repeat(998)
        );
        let bounded = BoundedText::bound(text.as_bytes());

        for lines in [bound_lines(&bounded), Output::reason(&bounded)] {
            let lines: Vec<&str> = lines.iter().map(Output::as_str).collect();
            assert_eq!(
                lines[1..4],
                ["", "… (3000 bytes elided) …", ""],
                "{lines:?}"
            );
            assert_eq!(lines.len(), 5);
        }
    }

    // The printer's guard keeps selfie's own styling only when the stream has
    // colors, removes it otherwise, and escapes every other sequence either way:
    // conceal, a background, black, white, the bright colors, and a sequence
    // with two parameters.
    #[test]
    fn the_guard_keeps_or_removes_only_selfies_own_styling() {
        let own = console::style("x")
            .red()
            .bold()
            .force_styling(true)
            .to_string();
        let foreign = "\u{1b}[2J\u{1b}[8mhidden\u{1b}[48;5;0m\u{1b}]0;t\u{7}\u{1b}[30m\u{1b}[37m\u{1b}[90m\u{1b}[31;1m";
        let escaped = "\\u{1b}[2J\\u{1b}[8mhidden\\u{1b}[48;5;0m\\u{1b}]0;t\\u{7}\\u{1b}[30m\\u{1b}[37m\\u{1b}[90m\\u{1b}[31;1m";
        let block = format!("{own}\n{foreign}");

        assert_eq!(guard(&block, true), format!("{own}\n{escaped}"));
        assert_eq!(guard(&block, false), format!("x\n{escaped}"));
    }

    // Painting writes selfie's styling whatever console thinks of stdout; the
    // printer then keeps or removes it for the stream it writes to.
    #[test]
    fn painted_writes_styling_whatever_the_stream() {
        let painted = Shown::from(Name::new("x")).painted(|s| s.red());
        assert_eq!(painted.as_str(), "\u{1b}[31mx\u{1b}[0m");
    }

    // Prose the library laid out is escaped and gains no indentation.
    #[test]
    fn prose_keeps_its_own_layout() {
        assert_eq!(Prose::new("  a\n  b\u{1b}").to_string(), "  a\n  b\\u{1b}");
    }

    // Each tab reaches the next multiple of eight columns from its line's
    // start, and styling takes no columns.
    #[test]
    fn a_tab_reaches_the_next_tab_stop() {
        let expand = |text: &str| Shown(text.to_string()).tabs_expanded().into_string();
        assert_eq!(expand("a\tb"), format!("a{}b", " ".repeat(7)));
        assert_eq!(expand("abcdefgh\tb"), format!("abcdefgh{}b", " ".repeat(8)));
        assert_eq!(expand("x\n  \tb"), format!("x\n  {}b", " ".repeat(6)));
        assert_eq!(
            expand("\u{1b}[31mab\u{1b}[0m\tc"),
            format!("\u{1b}[31mab\u{1b}[0m{}c", " ".repeat(6))
        );
        assert_eq!(expand("plain"), "plain");
    }

    // A hang starts every line after the first at the column it is given, and
    // leaves the first where it is.
    #[test]
    fn hang_inserts_spaces_after_each_line_break() {
        assert_eq!(Shown::from(Prose::new("a\nb\nc")).hang(3), "a\n   b\n   c");
        assert_eq!(Shown::from(Prose::new("a")).hang(3), "a");
        assert_eq!(Shown::from(Prose::new("a\nb")).hang(0), "a\nb");
    }

    // An empty line in a hung text stays empty, so the hang writes no trailing
    // space.
    #[test]
    fn hang_leaves_an_empty_line_empty() {
        assert_eq!(Shown::from(Prose::new("a\n\nb")).hang(2), "a\n\n  b");
        assert_eq!(Shown::from(Prose::new("a\n")).hang(2), "a\n");
    }

    // `shown!` accepts only `{}`: any other placeholder can capture a value
    // that never passed the check that every argument is Trusted.
    #[test]
    fn only_empty_placeholders_are_accepted() {
        let cases = [
            ("", true),
            ("plain", true),
            ("{}", true),
            ("a {} b {}", true),
            ("{{}}", true),
            ("{{name}} {}", true),
            ("}}{{", true),
            ("{{{}}}", true),
            ("{name}", false),
            ("{_x}", false),
            ("{é}", false),
            ("{0}", false),
            ("{:>4}", false),
            ("{:w$}", false),
            ("{:.2}", false),
            ("{:?}", false),
            ("{ }", false),
            ("{{{x}}}", false),
            ("a {", false),
        ];
        for (format, accepted) in cases {
            assert_eq!(only_empty_placeholders(format), accepted, "{format:?}");
        }
    }

    // Escaped text has nothing left to escape, so text escaped as one kind and
    // again as another, or by a printer, reads the same.
    #[test]
    fn escaping_twice_is_escaping_once() {
        let once = Name::new("a\u{1b}[2J\u{202E}\u{FE0F}\tb\u{A0}\u{2800}").to_string();
        let once = once.as_str();
        assert_eq!(Name::new(once).to_string(), once);
        assert_eq!(DisplayPath::new(once).as_str(), once);
        assert_eq!(Prose::new(once).to_string(), once);
        assert_eq!(Content::new(once).to_string(), once);
        assert_eq!(Output::line(once).to_string(), once);
        assert_eq!(Command::written(once).to_string(), once);
        assert_eq!(Command::one_line(once).to_string(), once);
        assert_eq!(guard(once, false), once);
    }
}
