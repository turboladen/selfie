//! A line typed at a prompt, read key by key and either echoed as it shows or
//! kept hidden.
//!
//! The CLI reads the line itself because dialoguer's `Input` owns its key loop
//! and inserts every character that is not an ASCII control; this reader drops
//! the ones that would act on the terminal instead.

pub(crate) mod picker;

use std::{
    fs::File,
    io::{self, IsTerminal},
    os::fd::{AsFd, OwnedFd},
    sync::Mutex,
};

use console::strip_ansi_codes;
use nix::{
    errno::Errno,
    sys::termios::{LocalFlags, SetArg, Termios, cfmakeraw, tcgetattr, tcsetattr},
};
use unicode_width::UnicodeWidthChar;
use zeroize::{Zeroize as _, Zeroizing};

use crate::terminal_text::in_line_set;

/// A key a line or a menu acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Key {
    Enter,
    Backspace,
    /// Ctrl-U.
    EraseToStart,
    /// Ctrl-W.
    EraseWord,
    Left,
    Right,
    /// Alt-b.
    WordLeft,
    /// Alt-f.
    WordRight,
    /// Up or Shift-Tab, which move in a menu.
    Up,
    /// Down or Tab, which move in a menu.
    Down,
    /// Delete, which edits a menu's filter.
    Delete,
    /// Esc, which leaves a menu.
    Escape,
    /// A character typed with no modifier but Shift.
    Char(char),
}

/// What the terminal shows of a line as it is typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Echo<'a> {
    /// The line, which starts as `initial`. Backspace, Ctrl-U, Ctrl-W, Left,
    /// Right, Alt-b and Alt-f edit it.
    Shown { initial: &'a str },
    /// Nothing, not even the line's length. The line starts empty, and
    /// Backspace, Ctrl-U and Ctrl-W are the only keys that edit it.
    Hidden,
}

/// The terminal operations a typed line needs.
///
/// In this crate only [`Tty`] implements it. A test supplies its own so the
/// reader runs with no tty.
///
/// # Errors
///
/// Every method but [`size`](Terminal::size) fails when the terminal cannot be
/// written. [`read_key`](Terminal::read_key) also fails when the key cannot be
/// read, as [`io::ErrorKind::Interrupted`] when the user pressed Ctrl+C or a
/// signal interrupted the read.
pub(crate) trait Terminal {
    /// Write `text` where the cursor is.
    fn write_str(&mut self, text: &str) -> io::Result<()>;

    /// Wait for the next key a [`Key`] names, skipping any other. Ctrl+C
    /// and a signal are reported as [`io::ErrorKind::Interrupted`].
    fn read_key(&mut self) -> io::Result<Key>;

    /// The terminal's `(rows, columns)`.
    fn size(&self) -> (u16, u16);

    /// Move the cursor up `rows` rows.
    fn move_cursor_up(&mut self, rows: usize) -> io::Result<()>;

    /// Move the cursor left `cols` columns, stopping at the start of its row.
    fn move_cursor_left(&mut self, cols: usize) -> io::Result<()>;

    /// Move the cursor right `cols` columns, stopping at the end of its row.
    fn move_cursor_right(&mut self, cols: usize) -> io::Result<()>;

    /// Erase from column 0 of the cursor's row to the end of the screen,
    /// leaving the cursor at column 0 of that row.
    fn clear_to_end_of_screen(&mut self) -> io::Result<()>;

    /// Push what has been written to the terminal.
    fn flush(&mut self) -> io::Result<()>;
}

/// The terminal a line is typed at: drawn on stderr, with keys read one at a
/// time and not echoed until this is dropped.
pub(crate) struct Tty {
    term: console::Term,
    _raw: RawInput,
}

impl Tty {
    /// Draw on `term` and put the terminal's input in raw mode, for as long as
    /// the returned value lives.
    ///
    /// Input that has arrived and not been read when the value is dropped is
    /// left for the next reader when `echo` is [`Echo::Shown`], and discarded
    /// when it is [`Echo::Hidden`].
    ///
    /// # Errors
    ///
    /// When there is no terminal to read from, or its settings cannot be read
    /// or set.
    pub(crate) fn open(term: console::Term, echo: Echo<'_>) -> io::Result<Self> {
        // What follows the first line break of a paste at a hidden prompt may be
        // more of the secret. Left unread, it would be typed into the next
        // prompt, or at the shell once selfie exits. A part of the paste that
        // arrives after the restore is not caught.
        let restore = match echo {
            Echo::Shown { .. } => SetArg::TCSADRAIN,
            Echo::Hidden => SetArg::TCSAFLUSH,
        };
        Ok(Self {
            term,
            _raw: RawInput::enable(restore)?,
        })
    }
}

impl Terminal for Tty {
    fn write_str(&mut self, text: &str) -> io::Result<()> {
        self.term.write_str(text)
    }

    // console reads a key a byte or a few at a time, so keys typed past
    // Enter stay in the terminal until `RawInput` is dropped. It saves the
    // terminal's settings and restores them around each key, and the settings
    // it saves are `RawInput`'s, so raw mode holds between keys. A signal
    // interrupting its wait reads as Ctrl+C, and `read_key_raw` returns that
    // as a key rather than raising SIGINT.
    fn read_key(&mut self) -> io::Result<Key> {
        loop {
            if let Some(key) = key(self.term.read_key_raw()?)? {
                return Ok(key);
            }
        }
    }

    fn size(&self) -> (u16, u16) {
        self.term.size()
    }

    fn move_cursor_up(&mut self, rows: usize) -> io::Result<()> {
        self.term.move_cursor_up(rows)
    }

    fn move_cursor_left(&mut self, cols: usize) -> io::Result<()> {
        self.term.move_cursor_left(cols)
    }

    fn move_cursor_right(&mut self, cols: usize) -> io::Result<()> {
        self.term.move_cursor_right(cols)
    }

    // console writes a carriage return before clearing, which is where the
    // contract's return to column 0 comes from.
    fn clear_to_end_of_screen(&mut self) -> io::Result<()> {
        self.term.clear_to_end_of_screen()
    }

    fn flush(&mut self) -> io::Result<()> {
        self.term.flush()
    }
}

// The reader's key for `key`, if it acts on it. Ctrl+C is an error, as
// `Terminal::read_key` reports it.
fn key(key: console::Key) -> io::Result<Option<Key>> {
    use console::Key as Console;
    Ok(match key {
        Console::CtrlC => return Err(io::ErrorKind::Interrupted.into()),
        Console::Enter => Some(Key::Enter),
        Console::Backspace => Some(Key::Backspace),
        Console::ArrowLeft => Some(Key::Left),
        Console::ArrowRight => Some(Key::Right),
        Console::ArrowUp | Console::BackTab => Some(Key::Up),
        Console::ArrowDown | Console::Tab => Some(Key::Down),
        Console::Del => Some(Key::Delete),
        Console::Escape => Some(Key::Escape),
        // console names no key for these two and passes the control through.
        Console::Char('\u{15}') => Some(Key::EraseToStart),
        Console::Char('\u{17}') => Some(Key::EraseWord),
        Console::UnknownEscSeq(seq) if seq == ['b'] => Some(Key::WordLeft),
        Console::UnknownEscSeq(seq) if seq == ['f'] => Some(Key::WordRight),
        Console::Char(c) => Some(Key::Char(c)),
        _ => None,
    })
}

// The terminal's input in raw mode until this is dropped: keys arrive one at
// a time and unechoed, and Ctrl+C is a key rather than a signal.
//
// It is held for the whole line. Switching per key, as console's key read
// does on its own, turns echo back on between keys, so a paste arriving during a redraw
// is echoed raw, a C1 or bidi control included, before the reader can drop
// it. Output processing is left as it was, as console leaves it, so a line
// feed any thread writes during the prompt still returns to column 0.
struct RawInput {
    fd: OwnedFd,
    saved: Termios,
    restore: SetArg,
    // Whether `HELD` names this terminal.
    registered: bool,
}

// The terminal a prompt holds raw, the settings to give it back, and when to
// apply them, as `RawInput` holds them. A panic aborts a release build without
// dropping `RawInput`, so the panic hook restores the terminal from here.
static HELD: Mutex<Option<(OwnedFd, Termios, SetArg)>> = Mutex::new(None);

/// Run `ask` with the terminal's input raw throughout, so that nothing typed is
/// echoed between the keys it reads. Input it leaves unread is kept for the next
/// reader.
///
/// # Errors
///
/// When there is no terminal to read from, or its settings cannot be read or
/// set, and whatever `ask` returns.
pub(crate) fn with_raw_input<T, E: From<io::Error>>(
    ask: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let _raw = RawInput::enable(SetArg::TCSADRAIN)?;
    ask()
}

/// Give back a terminal a prompt holds raw, for a process about to end without
/// unwinding. Input not read yet is kept or discarded as the prompt would have.
///
/// `first` runs only when a prompt holds one, and before the terminal echoes what
/// is typed. End the process right after this returns: a prompt still reading on
/// another thread can make the terminal raw again.
pub(crate) fn release_terminal(first: impl FnOnce()) {
    // Not waited for: the thread that panicked may be the one holding it.
    if let Ok(held) = HELD.try_lock()
        && let Some((fd, saved, restore)) = &*held
    {
        // Discarding input waits for written output as the guard's own restore
        // does. A restore that keeps it has no reason to wait.
        let when = match restore {
            SetArg::TCSAFLUSH => SetArg::TCSAFLUSH,
            _ => SetArg::TCSANOW,
        };
        // Twice, because a prompt reading a key meanwhile puts back the mode it
        // found, which after the first time is no longer raw. That one leaves
        // echo off, so a secret still arriving is not shown.
        let mut quiet = saved.clone();
        quiet.local_flags.remove(LocalFlags::ECHO);
        let _ = set(fd, &quiet, when);
        first();
        let _ = set(fd, saved, when);
    }
}

impl RawInput {
    // `restore` is as for `over`.
    fn enable(restore: SetArg) -> io::Result<Self> {
        // The terminal console reads keys from.
        let fd = if io::stdin().is_terminal() {
            io::stdin().as_fd().try_clone_to_owned()?
        } else {
            File::options()
                .read(true)
                .write(true)
                .open("/dev/tty")?
                .into()
        };
        Self::start(fd, restore)
    }

    // Registered before it goes raw, so that a process ending at any moment finds
    // the settings to give back.
    fn start(fd: OwnedFd, restore: SetArg) -> io::Result<Self> {
        Self::over(fd, restore)?.registered()?.raw()
    }

    // `fd`'s terminal in raw mode until the returned value is dropped, unknown to
    // `HELD`.
    #[cfg(test)]
    fn hold(fd: OwnedFd, restore: SetArg) -> io::Result<Self> {
        Self::over(fd, restore)?.raw()
    }

    // A guard over `fd`'s terminal, whose settings it leaves as they are. Dropping
    // it puts them back as `restore` says: `TCSAFLUSH` discards unread input and
    // `TCSADRAIN` keeps it.
    fn over(fd: OwnedFd, restore: SetArg) -> io::Result<Self> {
        Ok(Self {
            saved: tcgetattr(&fd)?,
            fd,
            restore,
            registered: false,
        })
    }

    // The same guard, with its terminal named in `HELD` until it is dropped.
    fn registered(mut self) -> io::Result<Self> {
        let held = (self.fd.try_clone()?, self.saved.clone(), self.restore);
        if let Ok(mut slot) = HELD.lock() {
            *slot = Some(held);
            self.registered = true;
        }
        Ok(self)
    }

    // The same guard, with its terminal in raw mode.
    fn raw(self) -> io::Result<Self> {
        let mut raw = self.saved.clone();
        cfmakeraw(&mut raw);
        raw.output_flags = self.saved.output_flags;
        set(&self.fd, &raw, SetArg::TCSADRAIN)?;
        Ok(self)
    }
}

impl Drop for RawInput {
    fn drop(&mut self) {
        let _ = set(&self.fd, &self.saved, self.restore);
        if self.registered
            && let Ok(mut slot) = HELD.lock()
        {
            *slot = None;
        }
    }
}

// Apply `termios` as `when` says, which is never before output already written
// has drained. Retried when a
// signal interrupts it: a canceled run signals the prompting thread until the
// prompt returns, and a restore abandoned there would leave the terminal raw.
fn set(fd: &OwnedFd, termios: &Termios, when: SetArg) -> io::Result<()> {
    loop {
        match tcsetattr(fd, when, termios) {
            Err(Errno::EINTR) => {}
            result => return Ok(result?),
        }
    }
}

/// Read one line: `prompt` first, then the keys, until Enter.
///
/// `prompt` is shown as given, so the caller escapes and styles it. `echo` says
/// whether the line is drawn and which keys edit it. A character that could act
/// on the terminal is dropped rather than returned, typed or in the initial
/// text. The prompt and the line are erased before this returns, leaving the
/// cursor where the prompt began. The answer and the buffer it was typed into are
/// wiped from memory when dropped.
///
/// # Errors
///
/// When the terminal cannot be written, or the key read fails as
/// [`io::ErrorKind::Interrupted`] on Ctrl+C.
pub(crate) fn read(
    terminal: &mut impl Terminal,
    prompt: &str,
    echo: Echo<'_>,
) -> io::Result<Zeroizing<String>> {
    let mut line = Line::new(echo);
    draw(terminal, prompt, &line)?;

    loop {
        match terminal.read_key()? {
            Key::Enter => {
                rewind(
                    terminal,
                    cursor_rows(prompt, &line.shown_before_cursor(), cols(terminal)),
                )?;
                terminal.flush()?;
                return Ok(line.text());
            }
            key => edit(terminal, prompt, &mut line, |line| line.press(key))?,
        }
    }
}

// The terminal's columns, never zero.
fn cols(terminal: &impl Terminal) -> usize {
    usize::from(terminal.size().1).max(1)
}

// The rows between the prompt's first row and a cursor placed after `before`.
//
// The cursor is placed rather than left where writing stopped, so a column
// exactly at the terminal's width is the next row's first.
fn cursor_rows(prompt: &str, before: &str, cols: usize) -> usize {
    placed(&format!("{prompt}{before}"), cols).0
}

// Where writing `text` from a row's first column leaves the cursor, as (row,
// column). A column of `cols` means the last character filled its row and the
// terminal is holding the wrap until the next one. A line break starts a row.
//
// A terminal does not split a wide character at the margin: it leaves the
// last cell blank and puts the whole character on the next row. So the rows
// cannot be found by dividing the text's width by the terminal's. Each
// character is measured alone; terminals disagree about emoji joined into one
// sequence, and this counts the parts. Escape sequences take no cells.
fn reach(text: &str, cols: usize) -> (usize, usize) {
    let (mut row, mut col) = (0, 0);
    for c in strip_ansi_codes(text).chars() {
        if c == '\n' {
            row += 1;
            col = 0;
            continue;
        }
        let width = c.width().unwrap_or(0);
        if width == 0 {
            continue;
        }
        if col + width > cols {
            row += 1;
            col = 0;
        }
        col += width;
    }
    (row, col)
}

// The cell a cursor placed after `text` sits on: the next row's first column
// when the text fills its last row.
fn placed(text: &str, cols: usize) -> (usize, usize) {
    match reach(text, cols) {
        (row, col) if col >= cols => (row + 1, 0),
        at => at,
    }
}

// Where writing `text` after the prompt leaves the cursor, and where it
// belongs, after `before`. Each is (row, column), counted from the prompt's
// first row.
//
// Writing leaves the cursor on the last cell it wrote, while a placed cursor
// sits after it, so a position exactly at the terminal's width is the next
// row's first column. That is why the end and the target are computed
// differently.
fn placement(
    prompt: &str,
    before: &str,
    text: &str,
    cols: usize,
) -> ((usize, usize), (usize, usize)) {
    let (row, col) = reach(&format!("{prompt}{text}"), cols);
    (
        (row, col.min(cols - 1)),
        placed(&format!("{prompt}{before}"), cols),
    )
}

// Move the cursor from `from` to `to`, both (row, column).
//
// A target below `from` is reached with line feeds. A cursor-down stops at the
// bottom row instead of scrolling, so on that row it would leave the cursor a
// row above where every later move assumes it is. The column move comes after
// the row move, so it stays within the target's row, because a cursor-left
// stops at the start of its row rather than wrapping.
fn place_cursor(
    terminal: &mut impl Terminal,
    from: (usize, usize),
    to: (usize, usize),
) -> io::Result<()> {
    let col = if to.0 > from.0 {
        terminal.write_str(&format!("\r{}", "\n".repeat(to.0 - from.0)))?;
        0
    } else {
        if from.0 > to.0 {
            terminal.move_cursor_up(from.0 - to.0)?;
        }
        from.1
    };
    if to.1 > col {
        terminal.move_cursor_right(to.1 - col)?;
    } else if to.1 < col {
        terminal.move_cursor_left(col - to.1)?;
    }
    Ok(())
}

// Change the line, then draw it again if what it shows changed.
//
// The prompt is redrawn from its first row rather than edited in place, so a
// keystroke that changes the line's width cannot leave a character behind. The
// caller suspends its spinners, but a verbose log line written on another
// thread lands below the prompt and the clear takes it with the prompt's own
// rows.
fn edit(
    terminal: &mut impl Terminal,
    prompt: &str,
    line: &mut Line,
    change: impl FnOnce(&mut Line) -> bool,
) -> io::Result<()> {
    // A redraw per key would tell a recording of the terminal how long a
    // hidden line is.
    if line.hidden {
        change(line);
        return Ok(());
    }
    // Counted before the change, while the cursor still sits where the last
    // draw put it.
    let rows = cursor_rows(prompt, &line.shown_before_cursor(), cols(terminal));
    if !change(line) {
        return Ok(());
    }
    rewind(terminal, rows)?;
    draw(terminal, prompt, line)
}

// Write the prompt and what the line shows, then put the cursor where
// `line.position` is.
fn draw(terminal: &mut impl Terminal, prompt: &str, line: &Line) -> io::Result<()> {
    let text = line.shown();
    terminal.write_str(prompt)?;
    terminal.write_str(&text)?;
    let (from, to) = placement(prompt, &line.shown_before_cursor(), &text, cols(terminal));
    place_cursor(terminal, from, to)?;
    terminal.flush()
}

// Move up `rows` to the prompt's first row and erase from there down, leaving
// the cursor where the prompt began.
fn rewind(terminal: &mut impl Terminal, rows: usize) -> io::Result<()> {
    terminal.move_cursor_up(rows)?;
    terminal.clear_to_end_of_screen()
}

/// The text typed so far, and where the cursor is in it.
struct Line {
    // Wiped when dropped, since it may hold a secret. A `Vec` that reallocates
    // frees its old block unwiped, so `insert` grows it through `widened`.
    chars: Zeroizing<Vec<char>>,
    position: usize,
    hidden: bool,
}

// The characters a line holds before it first grows, more than a password has.
const CAPACITY: usize = 256;

// A buffer with twice the room of `full`, holding its characters. `full` is left
// empty and wiped.
fn widened(full: &mut Vec<char>) -> Vec<char> {
    let mut wider = Vec::with_capacity(full.capacity() * 2);
    wider.extend_from_slice(full);
    full.zeroize();
    wider
}

impl Line {
    /// The line `echo` starts with, with the cursor after its initial text, and
    /// only a character that belongs on one line kept.
    fn new(echo: Echo<'_>) -> Self {
        let (initial, hidden) = match echo {
            Echo::Shown { initial } => (initial, false),
            Echo::Hidden => ("", true),
        };
        let mut line = Self {
            chars: Zeroizing::new(Vec::with_capacity(CAPACITY)),
            position: 0,
            hidden,
        };
        for c in initial.chars() {
            line.insert(c);
        }
        line
    }

    /// The line as typed.
    fn text(&self) -> Zeroizing<String> {
        // Sized up front, so that it never leaves an unwiped copy behind by
        // growing.
        let bytes = self.chars.iter().map(|c| c.len_utf8()).sum();
        let mut text = Zeroizing::new(String::with_capacity(bytes));
        text.extend(self.chars.iter());
        text
    }

    /// What the terminal shows of the line: nothing of a hidden one.
    fn shown(&self) -> String {
        self.shown_part(&self.chars)
    }

    /// What the terminal shows of the line before the cursor.
    fn shown_before_cursor(&self) -> String {
        self.shown_part(&self.chars[..self.position])
    }

    // Everything drawn passes through here, so a hidden line has one gate.
    fn shown_part(&self, chars: &[char]) -> String {
        if self.hidden {
            String::new()
        } else {
            chars.iter().collect()
        }
    }

    /// Edit the line as `key` says. Returns whether that changed the line or
    /// moved its cursor; a key that does not edit a line changes nothing.
    fn press(&mut self, key: Key) -> bool {
        match key {
            Key::Char(c) => self.insert(c),
            Key::Backspace => self.backspace(),
            Key::EraseToStart => self.erase_to_start(),
            Key::EraseWord => self.erase_word(),
            // Nothing shows where the cursor of a hidden line is, so a key that
            // moved it would misplace the characters typed after it.
            _ if self.hidden => false,
            Key::Left => self.left(),
            Key::Right => self.right(),
            Key::WordLeft => self.word_left(),
            Key::WordRight => self.word_right(),
            Key::Enter | Key::Up | Key::Down | Key::Delete | Key::Escape => false,
        }
    }

    /// Put `c` at the cursor, if it belongs on one line. Returns whether it did.
    fn insert(&mut self, c: char) -> bool {
        // A character that acts on the terminal is dropped without a redraw.
        // That is what dialoguer already does with an ASCII control, and
        // keeping the answer's bytes equal to what was shown is what makes the
        // report line and the spec files it lands in safe to write.
        if !in_line_set(c) {
            return false;
        }
        if self.chars.len() == self.chars.capacity() {
            *self.chars = widened(&mut self.chars);
        }
        let capacity = self.chars.capacity();
        self.chars.insert(self.position, c);
        debug_assert_eq!(
            capacity,
            self.chars.capacity(),
            "the line's buffer moved without being wiped"
        );
        self.position += 1;
        true
    }

    /// Remove the character before the cursor. Returns whether it did.
    fn backspace(&mut self) -> bool {
        if self.position == 0 {
            return false;
        }
        self.position -= 1;
        self.chars.remove(self.position);
        true
    }

    /// Remove the character after the cursor. Returns whether it did.
    fn delete(&mut self) -> bool {
        let changed = self.position < self.chars.len();
        if changed {
            self.chars.remove(self.position);
        }
        changed
    }

    // Ctrl-U: remove what is before the cursor, which is all of a hidden line.
    fn erase_to_start(&mut self) -> bool {
        let changed = self.position != 0;
        self.chars.drain(..self.position);
        self.position = 0;
        changed
    }

    // Ctrl-W: remove what Alt-b would move over.
    fn erase_word(&mut self) -> bool {
        let end = self.position;
        let changed = self.word_left();
        self.chars.drain(self.position..end);
        changed
    }

    /// Move the cursor one character left. Returns whether it did.
    fn left(&mut self) -> bool {
        if self.position == 0 {
            return false;
        }
        self.position -= 1;
        true
    }

    /// Move the cursor one character right. Returns whether it did.
    fn right(&mut self) -> bool {
        if self.position == self.chars.len() {
            return false;
        }
        self.position += 1;
        true
    }

    // Alt-b, as dialoguer's text prompt reads it: skip any whitespace before
    // the cursor, then go to the character after the whitespace before that,
    // or to the start of the line.
    fn word_left(&mut self) -> bool {
        let before = &self.chars[..self.position];
        let spaces = before
            .iter()
            .rev()
            .take_while(|c| c.is_whitespace())
            .count();
        let position = before[..before.len() - spaces]
            .iter()
            .rposition(|c| c.is_whitespace())
            .map_or(0, |space| space + 1);
        self.position = position;
        position != before.len()
    }

    // Alt-f, as dialoguer's text prompt reads it: go to the character after the
    // next run of whitespace, or to the end of the line.
    fn word_right(&mut self) -> bool {
        let after = &self.chars[self.position..];
        let position = match after.iter().position(|c| c.is_whitespace()) {
            Some(space) => {
                let spaces = after[space..]
                    .iter()
                    .take_while(|c| c.is_whitespace())
                    .count();
                self.position + space + spaces
            }
            None => self.chars.len(),
        };
        let changed = position != self.position;
        self.position = position;
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::VecDeque,
        sync::{MutexGuard, PoisonError},
    };

    const SHOWN: Echo<'static> = Echo::Shown { initial: "" };

    // Held by a test that registers a terminal, since `HELD` names only one.
    fn holding() -> MutexGuard<'static, ()> {
        static HOLDING: Mutex<()> = Mutex::new(());
        HOLDING.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // `n` columns of ASCII text.
    fn x(n: usize) -> String {
        "x".repeat(n)
    }

    // A terminal a test drives: a scripted key stream, every write kept, and
    // a vt100 screen that everything the reader sends is played on, so a test
    // can read back the rows and the cursor a real terminal would show.
    //
    // A cursor move is sent as the escape sequence console writes for it, and
    // a line feed as the carriage return and line feed a tty's output
    // processing turns it into.
    pub(super) struct Fake {
        keys: VecDeque<io::Result<Key>>,
        writes: String,
        size: (u16, u16),
        screen: vt100::Parser,
        drawn_as: Option<(&'static str, &'static str)>,
        last_size: Option<(u16, u16)>,
    }

    const ROWS: u16 = 24;

    impl Fake {
        pub(super) fn new(keys: impl IntoIterator<Item = Key>) -> Self {
            Self {
                keys: keys.into_iter().map(Ok).collect(),
                writes: String::new(),
                size: (ROWS, 80),
                screen: screen(ROWS, 80),
                drawn_as: None,
                last_size: None,
            }
        }

        // The same terminal, `cols` wide.
        pub(super) fn wide(mut self, cols: u16) -> Self {
            self.size.1 = cols;
            self.screen = screen(self.size.0, cols);
            self
        }

        // The same terminal, `rows` tall.
        pub(super) fn tall(mut self, rows: u16) -> Self {
            self.size.0 = rows;
            self.screen = screen(rows, self.size.1);
            self
        }

        // The same terminal, which draws `text` as wide as it draws `cells`.
        // vt100 measures each character alone, and terminals disagree with it
        // about some sequences and characters.
        pub(super) fn drawing(mut self, text: &'static str, cells: &'static str) -> Self {
            self.drawn_as = Some((text, cells));
            self
        }

        // The same terminal, resized to `rows` by `cols` just before the last key
        // of its script is typed.
        pub(super) fn resized_before_the_last_key(mut self, rows: u16, cols: u16) -> Self {
            self.last_size = Some((rows, cols));
            self
        }

        // The same terminal, whose key read is interrupted after its script.
        pub(super) fn interrupted(mut self) -> Self {
            self.keys.push_back(Err(io::ErrorKind::Interrupted.into()));
            self
        }

        // The same terminal with `text` on the row above `row`, and the
        // cursor at the start of `row`.
        pub(super) fn at_row_under(mut self, row: u16, text: &str) -> Self {
            self.play(&format!("\x1b[{row};1H{text}\x1b[{};1H", row + 1));
            self
        }

        fn play(&mut self, bytes: &str) {
            self.screen.process(bytes.as_bytes());
        }

        // Everything the reader wrote, joined: the prompt and the line, but
        // not the cursor moves or the erasures.
        pub(super) fn shown(&self) -> &str {
            &self.writes
        }

        pub(super) fn cursor(&self) -> (u16, u16) {
            self.screen.screen().cursor_position()
        }

        // The text on screen row `row`.
        pub(super) fn row(&self, row: u16) -> String {
            self.screen
                .screen()
                .rows(0, self.size.1)
                .nth(usize::from(row))
                .unwrap_or_default()
        }
    }

    fn screen(rows: u16, cols: u16) -> vt100::Parser {
        vt100::Parser::new(rows.try_into().unwrap(), cols.try_into().unwrap(), 0)
    }

    impl Terminal for Fake {
        fn write_str(&mut self, text: &str) -> io::Result<()> {
            self.writes.push_str(text);
            let text = text.replace('\n', "\r\n");
            self.play(&match self.drawn_as {
                Some((from, to)) => text.replace(from, to),
                None => text,
            });
            Ok(())
        }

        // An empty script ends the read with an error that is not an
        // interrupt, so a test can stop mid-line and read the screen.
        fn read_key(&mut self) -> io::Result<Key> {
            if self.keys.len() == 1
                && let Some((rows, cols)) = self.last_size.take()
            {
                self.size = (rows, cols);
                self.screen
                    .screen_mut()
                    .set_size(rows.try_into().unwrap(), cols.try_into().unwrap());
            }
            self.keys
                .pop_front()
                .unwrap_or_else(|| Err(io::Error::other("the script ran out")))
        }

        fn size(&self) -> (u16, u16) {
            self.size
        }

        fn move_cursor_up(&mut self, rows: usize) -> io::Result<()> {
            if rows > 0 {
                self.play(&format!("\x1b[{rows}A"));
            }
            Ok(())
        }

        fn move_cursor_left(&mut self, cols: usize) -> io::Result<()> {
            if cols > 0 {
                self.play(&format!("\x1b[{cols}D"));
            }
            Ok(())
        }

        fn move_cursor_right(&mut self, cols: usize) -> io::Result<()> {
            if cols > 0 {
                self.play(&format!("\x1b[{cols}C"));
            }
            Ok(())
        }

        fn clear_to_end_of_screen(&mut self) -> io::Result<()> {
            self.play("\r\x1b[0J");
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    // A character that acts on the terminal is neither kept in the answer nor
    // written to it. The positive control in the same run is what a reader that
    // drops every character fails.
    #[test]
    fn a_guard_set_character_is_neither_kept_nor_shown() {
        let mut terminal = Fake::new([
            Key::Char('o'),
            Key::Char('\u{9b}'),
            Key::Char('\u{202e}'),
            Key::Char('\u{85}'),
            Key::Char('\u{2028}'),
            Key::Char('k'),
            Key::Enter,
        ]);

        let answer = read(&mut terminal, "Name: ", SHOWN).unwrap();

        assert_eq!(*answer, "ok");
        let shown = terminal.shown();
        assert!(shown.contains("ok"), "the typed text is shown: {shown:?}");
        for acting in ['\u{9b}', '\u{202e}', '\u{85}', '\u{2028}'] {
            assert!(
                !shown.contains(acting),
                "{acting:?} reached the terminal: {shown:?}"
            );
        }
    }

    // A hidden line writes the prompt once and nothing for a key, so neither the
    // answer nor its length reaches the terminal. The answer is the control: the
    // keys were read.
    #[test]
    fn a_hidden_line_writes_only_its_prompt() {
        let keys = [
            Key::Char('p'),
            Key::Char('w'),
            Key::Char('x'),
            Key::Backspace,
            Key::Char('漢'),
        ];
        let mut terminal = Fake::new(keys).at_row_under(5, "above");

        read(&mut terminal, "Password: ", Echo::Hidden).unwrap_err();

        assert_eq!(terminal.shown(), "Password: ");
        assert_eq!(terminal.row(5), "Password: ");
        assert_eq!(terminal.cursor(), (5, 10));

        let keys = keys.into_iter().chain([Key::Enter]);
        let mut terminal = Fake::new(keys).at_row_under(5, "above");

        let answer = read(&mut terminal, "Password: ", Echo::Hidden).unwrap();

        assert_eq!(*answer, "pw漢");
        assert_eq!(terminal.shown(), "Password: ");
        assert_eq!(terminal.row(4), "above");
        assert_eq!(terminal.row(5), "");
        assert_eq!(terminal.cursor(), (5, 0));
    }

    // On a narrow terminal a long hidden line takes no rows, so Enter erases the
    // prompt's own rows and leaves the row above them.
    #[test]
    fn a_long_hidden_line_takes_no_rows() {
        let mut keys: Vec<Key> = x(35).chars().map(Key::Char).collect();
        keys.push(Key::Enter);
        let mut terminal = Fake::new(keys).wide(10).at_row_under(5, "above");

        let answer = read(&mut terminal, "Your password: ", Echo::Hidden).unwrap();

        assert_eq!(*answer, x(35));
        assert_eq!(terminal.row(4), "above");
        assert_eq!(terminal.cursor(), (5, 0));
        assert_eq!(terminal.row(5), "");
        assert_eq!(terminal.row(6), "");
    }

    // A hidden line keeps the characters a shown one keeps.
    #[test]
    fn a_hidden_line_drops_what_a_shown_one_drops() {
        let typed = "o\u{9b}\u{202e}\u{85}\u{2028}\u{16}\u{200b}k";
        let keys = || typed.chars().map(Key::Char).chain([Key::Enter]);

        let hidden = read(&mut Fake::new(keys()), "Password: ", Echo::Hidden).unwrap();
        let shown = read(&mut Fake::new(keys()), "Name: ", SHOWN).unwrap();

        assert_eq!(*hidden, "o\u{200b}k");
        assert_eq!(hidden, shown);
    }

    // Ctrl-U removes all of a hidden line and Ctrl-W its last word, with the
    // whitespace after it.
    #[test]
    fn erase_keys_edit_a_hidden_line() {
        let typed = |text: &str| -> Vec<Key> { text.chars().map(Key::Char).collect() };
        let mut keys = typed("wrnog");
        keys.push(Key::EraseToStart);
        keys.extend(typed("one two three "));
        keys.push(Key::EraseWord);
        keys.extend(typed("four"));
        keys.push(Key::Enter);
        let mut terminal = Fake::new(keys);

        let answer = read(&mut terminal, "Password: ", Echo::Hidden).unwrap();

        assert_eq!(*answer, "one two four");
        assert_eq!(terminal.shown(), "Password: ");
    }

    // On a shown line the erase keys act before the cursor, keep what is after
    // it, and the line is drawn again. At the start they change nothing.
    #[test]
    fn erase_keys_act_before_a_shown_lines_cursor() {
        let start = Echo::Shown {
            initial: "one two three",
        };
        let mut terminal = Fake::new([Key::WordLeft, Key::EraseWord]);

        read(&mut terminal, "Q: ", start).unwrap_err();

        assert_eq!(terminal.row(0), "Q: one three");
        assert_eq!(terminal.cursor(), (0, 7));

        let mut terminal = Fake::new([
            Key::WordLeft,
            Key::EraseToStart,
            Key::EraseToStart,
            Key::EraseWord,
        ]);

        read(&mut terminal, "Q: ", start).unwrap_err();

        assert_eq!(terminal.row(0), "Q: three");
        assert_eq!(terminal.cursor(), (0, 3));
    }

    // Growing a line leaves its old buffer wiped, and an insert never lets the
    // buffer grow by itself, which `insert` asserts. The answer is allocated once
    // at its own size, so it leaves no smaller copy behind either.
    //
    // This does not read freed memory, so it pins the steps that wipe and not
    // that no copy is left anywhere.
    #[test]
    fn a_line_outgrows_its_buffer_without_leaving_a_copy() {
        let mut full = vec!['s'; 4];
        let wider = widened(&mut full);
        assert_eq!(wider, ['s'; 4]);
        assert!(wider.capacity() > 4);
        assert!(full.is_empty(), "the old buffer still holds {full:?}");

        let mut line = Line::new(Echo::Hidden);
        for _ in 0..CAPACITY * 2 + 1 {
            assert!(line.insert('漢'));
        }

        let answer = line.text();
        assert_eq!(*answer, "漢".repeat(CAPACITY * 2 + 1));
        assert_eq!(answer.capacity(), answer.len());
    }

    // The cursor keys leave a hidden line's cursor at its end, where Backspace
    // and the next character act.
    #[test]
    fn cursor_keys_do_not_move_in_a_hidden_line() {
        let mut terminal = Fake::new([
            Key::Char('a'),
            Key::Char(' '),
            Key::Char('b'),
            Key::Left,
            Key::Char('c'),
            Key::WordLeft,
            Key::Char('d'),
            Key::Right,
            Key::WordRight,
            Key::Backspace,
            Key::Char('e'),
            Key::Enter,
        ]);

        let answer = read(&mut terminal, "Password: ", Echo::Hidden).unwrap();

        assert_eq!(*answer, "a bce");
    }

    // The editing keys move the cursor and change the line, and the answer is
    // the text as edited.
    #[test]
    fn a_typed_line_is_edited_as_it_shows() {
        let mut terminal = Fake::new([
            Key::Char('a'),
            Key::Char('b'),
            Key::Left,
            Key::Char('X'),
            Key::Backspace,
            Key::Char('c'),
            Key::Enter,
        ]);

        let answer = read(&mut terminal, "Name: ", SHOWN).unwrap();

        assert_eq!(*answer, "acb");
        assert!(
            terminal.shown().contains("acb"),
            "the edited line is shown: {:?}",
            terminal.shown()
        );
    }

    // A line that reaches the margin puts the cursor at the start of the next
    // row, after the text, and a line that runs on wraps onto it.
    #[test]
    fn a_line_across_the_margin_wraps_with_the_cursor_after_it() {
        let mut terminal = Fake::new("abcdefg".chars().map(Key::Char)).wide(10);

        read(&mut terminal, "Q: ", SHOWN).unwrap_err();

        assert_eq!(terminal.row(0), "Q: abcdefg");
        assert_eq!(terminal.cursor(), (1, 0));

        let mut terminal = Fake::new("abcdefghijklmnopq".chars().map(Key::Char)).wide(10);

        read(&mut terminal, "Q: ", SHOWN).unwrap_err();

        assert_eq!(terminal.row(0), "Q: abcdefg");
        assert_eq!(terminal.row(1), "hijklmnopq");
        assert_eq!(terminal.cursor(), (2, 0));
    }

    // An edit on a later row of a wrapped line redraws from the prompt's first
    // row, and Enter erases every row the line took.
    #[test]
    fn a_wrapped_line_is_edited_and_erased_from_its_first_row() {
        let mut keys: Vec<Key> = "abcdefghijklmnopq".chars().map(Key::Char).collect();
        keys.extend([Key::Left, Key::Backspace]);
        let mut terminal = Fake::new(keys.clone()).wide(10).at_row_under(5, "above");

        read(&mut terminal, "Q: ", SHOWN).unwrap_err();

        assert_eq!(terminal.row(5), "Q: abcdefg");
        assert_eq!(terminal.row(6), "hijklmnoq");
        assert_eq!(terminal.cursor(), (6, 8));

        keys.push(Key::Enter);
        let mut terminal = Fake::new(keys).wide(10).at_row_under(5, "above");

        let answer = read(&mut terminal, "Q: ", SHOWN).unwrap();

        assert_eq!(*answer, "abcdefghijklmnoq");
        assert_eq!(terminal.cursor(), (5, 0));
        assert_eq!(terminal.row(4), "above");
        assert_eq!(
            (terminal.row(5), terminal.row(6)),
            (String::new(), String::new())
        );
    }

    // Initial text is placed after the prompt and can be edited, and a
    // character in it that acts on the terminal, a line break and a tab
    // included, is dropped as a typed one is.
    #[test]
    fn initial_text_is_placed_and_editable() {
        let mut terminal = Fake::new([Key::Char('!'), Key::Enter]);

        let answer = read(
            &mut terminal,
            "Name: ",
            Echo::Shown {
                initial: "de\u{202e}v\n\t",
            },
        )
        .unwrap();

        assert_eq!(*answer, "dev!");
        assert!(terminal.shown().contains("dev!"));
        for dropped in ['\u{202e}', '\n', '\t'] {
            assert!(
                !terminal.shown().contains(dropped),
                "{dropped:?} reached the terminal: {:?}",
                terminal.shown()
            );
        }
    }

    // Ctrl+C ends the read as interrupted, which is what the caller turns into
    // a canceled run.
    #[test]
    fn an_interrupt_ends_the_read() {
        let mut terminal = Fake::new([]).interrupted();

        let error = read(&mut terminal, "Name: ", SHOWN).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }

    // A cursor placed exactly at the terminal's width is the next row's first
    // column, because writing leaves it on the last cell written.
    #[test]
    fn a_cursor_at_the_margin_is_on_the_next_row() {
        assert_eq!(cursor_rows("Name: ", "", 80), 0);
        assert_eq!(cursor_rows("Name: ", &x(73), 80), 0);
        assert_eq!(cursor_rows("Name: ", &x(74), 80), 1);
        assert_eq!(cursor_rows("Name: ", &x(153), 80), 1);
        assert_eq!(cursor_rows("Name: ", &x(154), 80), 2);
        assert_eq!(cursor_rows("Name: ", &x(234), 80), 3);
    }

    // A prompt's line breaks each start a row, and an earlier line wider than
    // the terminal takes the rows it wraps onto.
    #[test]
    fn a_multiline_prompt_counts_the_rows_its_lines_take() {
        assert_eq!(cursor_rows("Name:\nmore? ", "", 80), 1);
        assert_eq!(cursor_rows("Name:\n", "", 80), 1);
        let full = format!("{}\nPassword: ", x(80));
        assert_eq!(cursor_rows(&full, "", 80), 1);
        let wide = format!("{}\nPassword: ", x(100));
        assert_eq!(cursor_rows(&wide, "", 80), 2);
    }

    // Writing stops on the last cell written, while the target is placed after
    // the text before the cursor.
    #[test]
    fn placement_finds_the_written_end_and_the_target() {
        // The text ends exactly at the margin: writing holds the wrap on the
        // last column, and the target is the next row's first column.
        assert_eq!(placement(&x(29), &x(51), &x(51), 80), ((0, 79), (1, 0)));
        // One column short of the margin: writing leaves the cursor one past
        // the line's end, which is the target.
        assert_eq!(placement(&x(29), &x(50), &x(50), 80), ((0, 79), (0, 79)));
        // The target at the start of the input.
        assert_eq!(placement(&x(29), "", &x(51), 80), ((0, 79), (0, 29)));
        // An empty line.
        assert_eq!(placement("", "", "", 80), ((0, 0), (0, 0)));
        // The target two rows above the end, at the same column.
        assert_eq!(placement("", &x(10), &x(170), 80), ((2, 10), (0, 10)));
        // The target a row above and five columns right of the end.
        assert_eq!(placement("", &x(95), &x(170), 80), ((2, 10), (1, 15)));
    }

    // A wide character that would cross the margin starts the next row, and
    // the cell it skipped counts toward no row. Escape sequences take no cells.
    #[test]
    fn reach_wraps_a_wide_character_whole() {
        assert_eq!(reach(&format!("{}漢", x(9)), 10), (1, 2));
        assert_eq!(reach(&format!("{}漢", x(8)), 10), (0, 10));
        assert_eq!(placed(&format!("{}漢", x(8)), 10), (1, 0));
        assert_eq!(cursor_rows(&format!("{}漢\nQ: ", x(9)), "", 10), 2);
        assert_eq!(reach("\x1b[1mab\x1b[0m", 10), (0, 2));
    }

    // A placement whose column correction is positive moves right; a reader
    // that only moves left lands short of the cursor.
    #[test]
    fn a_placement_right_of_the_written_end_moves_right() {
        let mut terminal = Fake::new([] as [Key; 0]);
        terminal.play("\x1b[3;11H");

        place_cursor(&mut terminal, (2, 10), (1, 15)).unwrap();

        assert_eq!(terminal.cursor(), (1, 15));
    }

    // On the bottom row, a line that reaches the margin scrolls the screen to
    // give the cursor its next row, and every redraw and the final erase still
    // start from the row the prompt began on, now higher. A cursor-down there
    // moves nothing, and the next redraw erases the output above the prompt.
    #[test]
    fn a_line_reaching_the_margin_on_the_bottom_row_scrolls() {
        let mut keys: Vec<Key> = "abcdefghijklmnopq".chars().map(Key::Char).collect();
        keys.push(Key::Enter);
        let mut terminal = Fake::new(keys).wide(10).at_row_under(23, "above");

        let answer = read(&mut terminal, "Q: ", SHOWN).unwrap();

        assert_eq!(*answer, "abcdefghijklmnopq");
        // The line took three rows, so the screen scrolled by two.
        assert_eq!(terminal.row(20), "above");
        assert_eq!(terminal.cursor(), (21, 0));
        assert_eq!(terminal.row(21), "");
    }

    // Drawn on the bottom row, a line that ends at the margin leaves the cursor
    // at the first column of a new row, so the cursor sits after the text.
    #[test]
    fn a_line_drawn_to_the_margin_leaves_the_cursor_on_a_new_row() {
        let mut terminal = Fake::new([] as [Key; 0]).wide(10).at_row_under(23, "");

        draw(
            &mut terminal,
            "Q: ",
            &Line::new(Echo::Shown { initial: "abcdefg" }),
        )
        .unwrap();

        assert_eq!(terminal.row(22), "Q: abcdefg");
        assert_eq!(terminal.cursor(), (23, 0));
    }

    // A wide character that does not fit before the margin moves whole to the
    // next row, leaving a blank cell, so the line takes more rows than its
    // width divided by the terminal's. The erase still starts from the right
    // row and ends where the prompt began.
    #[test]
    fn wide_characters_wrapped_at_the_margin_are_counted_by_row() {
        let mut keys: Vec<Key> = "a漢漢漢漢漢".chars().map(Key::Char).collect();
        keys.extend([Key::Left, Key::Left, Key::Char('b'), Key::Enter]);
        let mut terminal = Fake::new(keys.clone()).wide(5).at_row_under(5, "above");
        keys.pop();

        let answer = read(&mut terminal, "Q: ", SHOWN).unwrap();

        assert_eq!(*answer, "a漢漢漢b漢漢");
        assert_eq!(terminal.row(4), "above");
        assert_eq!(terminal.cursor(), (5, 0));

        // Stopped before Enter: each wide character that did not fit starts a
        // row, and the cursor sits after the `b`.
        let mut terminal = Fake::new(keys).wide(5).at_row_under(5, "above");

        read(&mut terminal, "Q: ", SHOWN).unwrap_err();

        let rows: Vec<String> = (5..9).map(|row| terminal.row(row)).collect();
        assert_eq!(rows, ["Q: a", "漢漢", "漢b漢", "漢"]);
        assert_eq!(terminal.cursor(), (7, 3));
    }

    // The guard turns off echo and line editing and leaves output processing
    // as it was, so a line feed still returns to column 0, and dropping it puts
    // the terminal back as it found it.
    #[test]
    fn raw_input_holds_raw_mode_until_dropped() {
        use nix::{pty::openpty, sys::termios::OutputFlags};
        let pty = openpty(None, None).unwrap();
        let before = tcgetattr(&pty.slave).unwrap();
        assert!(
            before
                .local_flags
                .contains(LocalFlags::ICANON | LocalFlags::ECHO)
        );

        let raw = RawInput::hold(pty.slave.try_clone().unwrap(), SetArg::TCSADRAIN).unwrap();
        let held = tcgetattr(&pty.slave).unwrap();
        assert!(
            !held
                .local_flags
                .intersects(LocalFlags::ICANON | LocalFlags::ECHO)
        );
        assert!(!held.local_flags.contains(LocalFlags::ISIG));
        assert_eq!(held.output_flags, before.output_flags);
        assert!(held.output_flags.contains(OutputFlags::OPOST));

        drop(raw);
        let after = tcgetattr(&pty.slave).unwrap();
        // The kernel sets PENDIN itself when line editing comes back on.
        assert_eq!(after.local_flags - LocalFlags::PENDIN, before.local_flags);
        assert_eq!(after.input_flags, before.input_flags);
    }

    // A panic in a release build aborts without dropping the guard, so what the
    // panic hook calls gives the terminal back by itself. It leaves the terminal
    // alone once the guard is gone.
    #[test]
    fn a_held_terminal_is_released_without_dropping_its_guard() {
        use nix::pty::openpty;
        let pty = openpty(None, None).unwrap();
        let modes =
            || tcgetattr(&pty.slave).unwrap().local_flags & (LocalFlags::ICANON | LocalFlags::ECHO);
        let cooked = || modes() == LocalFlags::ICANON | LocalFlags::ECHO;
        let hold = || RawInput::hold(pty.slave.try_clone().unwrap(), SetArg::TCSADRAIN).unwrap();
        let _one_at_a_time = holding();
        let raw = RawInput::start(pty.slave.try_clone().unwrap(), SetArg::TCSADRAIN).unwrap();
        assert!(!cooked());

        release_terminal(|| assert_eq!(modes(), LocalFlags::ICANON, "echoes too early"));
        assert!(cooked());

        drop(raw);
        let _raw = hold();
        release_terminal(|| panic!("no prompt holds a terminal"));
        assert!(!cooked(), "a dropped guard's terminal was set again");
    }

    // The settings to give a terminal back are named before it goes raw and until
    // it is cooked again, so a process ending at any moment finds them. Holding
    // `HELD` stops the prompt's thread where it names them, and again where it
    // takes them back, and the terminal is cooked at both.
    #[test]
    fn a_raw_terminal_is_always_registered() {
        use std::{sync::mpsc::channel, thread, time::Duration};

        use nix::pty::openpty;
        let _one_at_a_time = holding();
        let pty = openpty(None, None).unwrap();
        let cooked = || {
            let flags = tcgetattr(&pty.slave).unwrap().local_flags;
            flags.contains(LocalFlags::ICANON)
        };
        // Whether the terminal turns out `wanted` within `limit`.
        let becomes = |wanted: bool, limit: Duration| {
            let started = std::time::Instant::now();
            while cooked() != wanted && started.elapsed() < limit {
                thread::sleep(Duration::from_millis(1));
            }
            cooked() == wanted
        };

        thread::scope(|scope| {
            let (starting, started) = channel();
            let (go, wait) = channel::<()>();
            let fd = pty.slave.try_clone().unwrap();

            let slot = HELD.lock().unwrap();
            scope.spawn(move || {
                starting.send(()).unwrap();
                let raw = RawInput::start(fd, SetArg::TCSANOW).unwrap();
                starting.send(()).unwrap();
                let _ = wait.recv();
                drop(raw);
            });
            started.recv().unwrap();
            assert!(
                !becomes(false, Duration::from_millis(200)),
                "raw before it was registered"
            );
            drop(slot);

            started.recv().unwrap();
            assert!(!cooked());
            let slot = HELD.lock().unwrap();
            assert!(slot.is_some());
            go.send(()).unwrap();
            assert!(
                becomes(true, Duration::from_secs(20)),
                "still raw when its settings were taken back"
            );
            assert!(slot.is_some());
        });
        assert!(HELD.lock().unwrap().is_none());
    }

    // Giving a terminal back without dropping its guard discards what is unread
    // where the guard would, so the rest of a pasted secret does not reach the
    // shell, and keeps it where the guard would.
    #[test]
    fn a_released_terminal_keeps_or_discards_what_is_unread() {
        use nix::{
            fcntl::{FcntlArg, OFlag, fcntl},
            pty::openpty,
            unistd::{read, write},
        };
        let _one_at_a_time = holding();
        for (restore, left) in [
            (SetArg::TCSADRAIN, Ok(12)),
            (SetArg::TCSAFLUSH, Err(Errno::EAGAIN)),
        ] {
            let pty = openpty(None, None).unwrap();
            let raw = RawInput::start(pty.slave.try_clone().unwrap(), restore).unwrap();
            assert_eq!(write(&pty.master, b"first\rsecond line\r"), Ok(18));
            assert_eq!(read(&pty.slave, &mut [0; 6]), Ok(6));

            release_terminal(|| {});

            // Raw again, because a cooked terminal hands over only whole lines.
            // Nothing has dropped the guard, as in a process that aborts.
            let _reader =
                RawInput::hold(pty.slave.try_clone().unwrap(), SetArg::TCSADRAIN).unwrap();
            fcntl(&pty.slave, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).unwrap();
            assert_eq!(read(&pty.slave, &mut [0; 32]), left, "{restore:?}");
            drop(raw);
        }
    }

    // Input unread when the guard is dropped stays for the next reader or is
    // discarded, as the guard was told. Reading the first byte of the one write
    // shows that the rest has arrived too, so both cases drop the guard with the
    // same three waiting.
    #[test]
    fn raw_input_keeps_or_discards_what_is_unread() {
        use nix::{
            fcntl::{FcntlArg, OFlag, fcntl},
            pty::openpty,
            unistd::{read, write},
        };
        for (restore, left) in [
            (SetArg::TCSADRAIN, Ok(3)),
            (SetArg::TCSAFLUSH, Err(Errno::EAGAIN)),
        ] {
            let pty = openpty(None, None).unwrap();
            let raw = RawInput::hold(pty.slave.try_clone().unwrap(), restore).unwrap();
            assert_eq!(write(&pty.master, b"\rabc"), Ok(4));
            assert_eq!(read(&pty.slave, &mut [0; 1]), Ok(1));

            drop(raw);

            // Raw again, because a cooked terminal hands over only whole lines.
            let _raw = RawInput::hold(pty.slave.try_clone().unwrap(), SetArg::TCSADRAIN).unwrap();
            fcntl(&pty.slave, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).unwrap();
            assert_eq!(read(&pty.slave, &mut [0; 8]), left, "{restore:?}");
        }
    }

    // console's keys map to the keys the reader acts on: Ctrl+C is an
    // interrupt, Alt-b and Alt-f move by word, a character passes through for
    // `Line::insert` to keep or drop, and every other key is skipped.
    #[test]
    fn console_keys_map_to_the_readers_keys() {
        use console::Key as Console;
        let mapped = |key: Console| super::key(key).unwrap();
        assert_eq!(
            super::key(Console::CtrlC).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(mapped(Console::Enter), Some(Key::Enter));
        assert_eq!(mapped(Console::Backspace), Some(Key::Backspace));
        assert_eq!(mapped(Console::Char('\u{15}')), Some(Key::EraseToStart));
        assert_eq!(mapped(Console::Char('\u{17}')), Some(Key::EraseWord));
        assert_eq!(mapped(Console::ArrowLeft), Some(Key::Left));
        assert_eq!(mapped(Console::ArrowRight), Some(Key::Right));
        assert_eq!(
            mapped(Console::UnknownEscSeq(vec!['b'])),
            Some(Key::WordLeft)
        );
        assert_eq!(
            mapped(Console::UnknownEscSeq(vec!['f'])),
            Some(Key::WordRight)
        );
        assert_eq!(mapped(Console::Char('A')), Some(Key::Char('A')));
        assert_eq!(mapped(Console::Char('\u{9b}')), Some(Key::Char('\u{9b}')));
        assert_eq!(mapped(Console::UnknownEscSeq(vec!['['])), None);
        assert_eq!(mapped(Console::Home), None);
        for (key, moves) in [
            (Console::ArrowUp, Key::Up),
            (Console::BackTab, Key::Up),
            (Console::ArrowDown, Key::Down),
            (Console::Tab, Key::Down),
            (Console::Del, Key::Delete),
            (Console::Escape, Key::Escape),
        ] {
            assert_eq!(mapped(key), Some(moves));
        }
    }

    // The keys only a menu acts on leave a typed line and its cursor alone.
    #[test]
    fn a_menus_keys_do_not_edit_a_line() {
        let menu_keys = [Key::Up, Key::Down, Key::Delete, Key::Escape];
        let keys = [Key::Left].into_iter().chain(menu_keys);
        let mut terminal = Fake::new(keys);

        read(&mut terminal, "Q: ", Echo::Shown { initial: "ab" }).unwrap_err();

        assert_eq!(terminal.row(0), "Q: ab");
        assert_eq!(terminal.cursor(), (0, 4));
    }

    // Word moves follow dialoguer's: past a run of whitespace, to the start of
    // the word on the other side of it. A move with nowhere to go reports no
    // change, so the reader does not redraw for it.
    #[test]
    fn word_moves_cross_whitespace_as_dialoguer_does() {
        let mut line = Line::new(Echo::Shown {
            initial: "one two three",
        });

        assert!(line.word_left());
        assert_eq!(line.position, 8);
        assert!(line.word_left());
        assert_eq!(line.position, 4);
        assert!(line.word_left());
        assert_eq!(line.position, 0);
        assert!(!line.word_left(), "a move at the start changes nothing");

        assert!(line.word_right());
        assert_eq!(line.position, 4);
        assert!(line.word_right());
        assert_eq!(line.position, 8);
        assert!(line.word_right());
        assert_eq!(line.position, 13);
        assert!(!line.word_right(), "a move at the end changes nothing");
    }
}
