//! A line typed at a prompt, read key by key and echoed as it shows.
//!
//! The CLI reads the line itself because dialoguer's `Input` owns its key loop
//! and inserts every character that is not an ASCII control; this reader drops
//! the ones that would act on the terminal instead.

use std::io;

use console::{Key, measure_text_width};

use crate::terminal_text::{in_line_set, last_line};

/// The terminal operations a typed line needs.
///
/// In this crate only [`console::Term`] implements it. A test supplies its own
/// so the reader runs with no tty.
///
/// # Errors
///
/// Every method but [`size`](Terminal::size) fails when the terminal cannot be
/// written. [`read_key`](Terminal::read_key) also fails when the key cannot be
/// read, as [`io::ErrorKind::Interrupted`] when the user pressed Ctrl+C.
pub(crate) trait Terminal {
    /// Write `text` where the cursor is.
    fn write_str(&mut self, text: &str) -> io::Result<()>;

    /// Wait for the next key. Ctrl+C is reported as [`io::ErrorKind::Interrupted`].
    fn read_key(&mut self) -> io::Result<Key>;

    /// The terminal's `(rows, columns)`.
    fn size(&self) -> (u16, u16);

    /// Move the cursor up `rows` rows.
    fn move_cursor_up(&mut self, rows: usize) -> io::Result<()>;

    /// Move the cursor left `cols` columns, stopping at the start of its row.
    fn move_cursor_left(&mut self, cols: usize) -> io::Result<()>;

    /// Move the cursor right `cols` columns, stopping at the end of its row.
    fn move_cursor_right(&mut self, cols: usize) -> io::Result<()>;

    /// Move the cursor down `rows` rows.
    fn move_cursor_down(&mut self, rows: usize) -> io::Result<()>;

    /// Erase from column 0 of the cursor's row to the end of the screen,
    /// leaving the cursor at column 0 of that row.
    fn clear_to_end_of_screen(&mut self) -> io::Result<()>;

    /// Push what has been written to the terminal.
    fn flush(&mut self) -> io::Result<()>;
}

impl Terminal for console::Term {
    fn write_str(&mut self, text: &str) -> io::Result<()> {
        console::Term::write_str(self, text)
    }

    fn read_key(&mut self) -> io::Result<Key> {
        console::Term::read_key(self)
    }

    fn size(&self) -> (u16, u16) {
        console::Term::size(self)
    }

    fn move_cursor_up(&mut self, rows: usize) -> io::Result<()> {
        console::Term::move_cursor_up(self, rows)
    }

    fn move_cursor_left(&mut self, cols: usize) -> io::Result<()> {
        console::Term::move_cursor_left(self, cols)
    }

    fn move_cursor_right(&mut self, cols: usize) -> io::Result<()> {
        console::Term::move_cursor_right(self, cols)
    }

    fn move_cursor_down(&mut self, rows: usize) -> io::Result<()> {
        console::Term::move_cursor_down(self, rows)
    }

    // console writes a carriage return before clearing, which is where the
    // contract's return to column 0 comes from.
    fn clear_to_end_of_screen(&mut self) -> io::Result<()> {
        console::Term::clear_to_end_of_screen(self)
    }

    fn flush(&mut self) -> io::Result<()> {
        console::Term::flush(self)
    }
}

/// Read one line: `prompt` first, then the keys, until Enter.
///
/// `prompt` is shown as given, so the caller escapes and styles it. `initial`
/// starts the line; Backspace, Left, Right, Alt-b and Alt-f edit it, and a
/// character that could act on the terminal is dropped rather than returned,
/// typed or in `initial`. The answer is erased before this returns, leaving the
/// cursor where the prompt began.
///
/// # Errors
///
/// When the terminal cannot be written, or the key read fails as
/// [`io::ErrorKind::Interrupted`] on Ctrl+C.
pub(crate) fn read(
    terminal: &mut impl Terminal,
    prompt: &str,
    initial: Option<&str>,
) -> io::Result<String> {
    let mut line = Line::with_text(initial.unwrap_or_default());
    draw(terminal, prompt, &line, cols(terminal))?;

    loop {
        match terminal.read_key()? {
            Key::Enter => {
                erase(terminal, prompt, &line)?;
                terminal.flush()?;
                return Ok(line.text());
            }
            Key::Char(c) if in_line_set(c) => {
                edit(terminal, prompt, &mut line, |line| line.insert(c))?;
            }
            Key::Backspace => edit(terminal, prompt, &mut line, Line::backspace)?,
            Key::ArrowLeft => edit(terminal, prompt, &mut line, Line::left)?,
            Key::ArrowRight => edit(terminal, prompt, &mut line, Line::right)?,
            Key::UnknownEscSeq(seq) if seq == ['b'] => {
                edit(terminal, prompt, &mut line, Line::word_left)?;
            }
            Key::UnknownEscSeq(seq) if seq == ['f'] => {
                edit(terminal, prompt, &mut line, Line::word_right)?;
            }
            // Anything else, a character that acts on the terminal included, is
            // dropped without a redraw. That is what dialoguer already does
            // with an ASCII control, and keeping the answer's bytes equal to
            // what was shown is what makes the report line and the spec files
            // it lands in safe to write.
            _ => {}
        }
    }
}

// The terminal's columns, never zero.
fn cols(terminal: &impl Terminal) -> usize {
    usize::from(terminal.size().1).max(1)
}

// The rows between the prompt's first row and the cursor, whose text reaches
// `before` columns in from the input's start.
//
// The cursor is placed rather than left where writing stopped, so a column
// exactly at the terminal's width is the next row's first. A prompt line wider
// than the terminal takes the rows it wraps onto, not one row.
fn cursor_rows(prompt: &str, before: usize, cols: usize) -> usize {
    let (above, last) = match prompt.rsplit_once('\n') {
        Some((head, last)) => (
            head.split('\n')
                .map(|line| occupied(measure_text_width(line), cols))
                .sum::<usize>(),
            last,
        ),
        None => (0, prompt),
    };
    above + placed_row(measure_text_width(last) + before, cols)
}

// The rows a line `width` columns wide takes on its own.
fn occupied(width: usize, cols: usize) -> usize {
    if width == 0 {
        1
    } else {
        (width - 1) / cols + 1
    }
}

// The row a cursor `columns` columns in from the start of the input sits on.
fn placed_row(columns: usize, cols: usize) -> usize {
    columns / cols
}

// The moves that take the cursor from the end of the written input to `before`
// columns in: rows down (negative up) and then columns right (negative left).
//
// Writing leaves the cursor on the last cell it wrote, while a placed cursor
// sits after it, so a position exactly at the terminal's width is the next
// row's first column. That is why the end and the target are computed
// differently; the column move then stays within the target's row, because a
// cursor-left stops at the start of its row rather than wrapping.
fn placement(start: usize, before: usize, whole: usize, cols: usize) -> (isize, isize) {
    let end = start + whole;
    let (end_row, end_col) = if end == 0 {
        (0, 0)
    } else {
        // Writing leaves the cursor just past the last cell, or on the last
        // column when the next character would wrap.
        (
            (end - 1) / cols,
            if end.is_multiple_of(cols) {
                cols - 1
            } else {
                end % cols
            },
        )
    };
    let target = start + before;
    (
        placed_row(target, cols) as isize - end_row as isize,
        (target % cols) as isize - end_col as isize,
    )
}

// Put the cursor where `line.position` is after drawing the line.
fn place_cursor(
    terminal: &mut impl Terminal,
    start: usize,
    before: usize,
    whole: usize,
    cols: usize,
) -> io::Result<()> {
    let (rows, columns) = placement(start, before, whole, cols);
    if rows > 0 {
        terminal.move_cursor_down(rows.unsigned_abs())?;
    } else if rows < 0 {
        terminal.move_cursor_up(rows.unsigned_abs())?;
    }
    if columns > 0 {
        terminal.move_cursor_right(columns.unsigned_abs())?;
    } else if columns < 0 {
        terminal.move_cursor_left(columns.unsigned_abs())?;
    }
    Ok(())
}

// Change the line, then draw it again if it changed. The rows to move up are
// read before the change, while the terminal's cursor still sits where the last
// draw put it.
fn edit(
    terminal: &mut impl Terminal,
    prompt: &str,
    line: &mut Line,
    change: impl FnOnce(&mut Line) -> bool,
) -> io::Result<()> {
    let cols = cols(terminal);
    let before = line.text_before_cursor();
    let rows = cursor_rows(prompt, measure_text_width(&before), cols);
    if change(line) {
        redraw(terminal, prompt, line, rows, cols)
    } else {
        Ok(())
    }
}

// Draw the whole line again, ending with the cursor where `line.position` is.
//
// `rows` is where it was before the edit. The prompt is redrawn from its first
// row rather than edited in place, so a keystroke that changes the line's width
// cannot leave a character behind. The caller suspends its spinners, but a
// verbose log line written on another thread lands below the prompt and this
// clear takes it with the prompt's own rows.
fn redraw(
    terminal: &mut impl Terminal,
    prompt: &str,
    line: &Line,
    rows: usize,
    cols: usize,
) -> io::Result<()> {
    terminal.move_cursor_up(rows)?;
    terminal.clear_to_end_of_screen()?;
    draw(terminal, prompt, line, cols)
}

// Write the prompt and the line, then put the cursor where `line.position` is.
fn draw(terminal: &mut impl Terminal, prompt: &str, line: &Line, cols: usize) -> io::Result<()> {
    let text = line.text();
    let before = line.text_before_cursor();
    terminal.write_str(prompt)?;
    terminal.write_str(&text)?;
    place_cursor(
        terminal,
        measure_text_width(last_line(prompt)),
        measure_text_width(&before),
        measure_text_width(&text),
        cols,
    )?;
    terminal.flush()
}

// Remove the prompt from the terminal, leaving the cursor where it began.
fn erase(terminal: &mut impl Terminal, prompt: &str, line: &Line) -> io::Result<()> {
    let before = line.text_before_cursor();
    let rows = cursor_rows(prompt, measure_text_width(&before), cols(terminal));
    terminal.move_cursor_up(rows)?;
    terminal.clear_to_end_of_screen()
}

/// The text typed so far, and where the cursor is in it.
struct Line {
    chars: Vec<char>,
    position: usize,
}

impl Line {
    /// A line holding `text`, with the cursor after it, and only a character
    /// that belongs on one line kept.
    fn with_text(text: &str) -> Self {
        let chars: Vec<char> = text.chars().filter(|c| in_line_set(*c)).collect();
        Self {
            position: chars.len(),
            chars,
        }
    }

    /// The line as typed.
    fn text(&self) -> String {
        self.chars.iter().collect()
    }

    /// The text before the cursor.
    fn text_before_cursor(&self) -> String {
        self.chars[..self.position].iter().collect()
    }

    /// Put `c` at the cursor. Returns whether the line changed, which it does.
    fn insert(&mut self, c: char) -> bool {
        self.chars.insert(self.position, c);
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
    use std::collections::VecDeque;

    // One cursor move, as the reader asked for it.
    #[derive(Debug, PartialEq, Eq)]
    enum Moved {
        Up(usize),
        Down(usize),
        Left(usize),
        Right(usize),
    }

    // A terminal a test drives: a scripted key stream, every write kept, and
    // every cursor move recorded.
    struct Fake {
        keys: VecDeque<io::Result<Key>>,
        writes: Vec<String>,
        moves: Vec<Moved>,
        cleared: usize,
        cols: u16,
    }

    impl Fake {
        fn new(keys: impl IntoIterator<Item = Key>) -> Self {
            Self {
                keys: keys.into_iter().map(Ok).collect(),
                writes: Vec::new(),
                moves: Vec::new(),
                cleared: 0,
                cols: 80,
            }
        }

        // Everything the reader wrote, joined: the prompt and the line, but
        // not the cursor moves or the erasures.
        fn shown(&self) -> String {
            self.writes.concat()
        }
    }

    impl Terminal for Fake {
        fn write_str(&mut self, text: &str) -> io::Result<()> {
            self.writes.push(text.to_string());
            Ok(())
        }

        fn read_key(&mut self) -> io::Result<Key> {
            self.keys
                .pop_front()
                .expect("the script has a key for every read")
        }

        fn size(&self) -> (u16, u16) {
            (24, self.cols)
        }

        fn move_cursor_up(&mut self, rows: usize) -> io::Result<()> {
            self.moves.push(Moved::Up(rows));
            Ok(())
        }

        fn move_cursor_left(&mut self, cols: usize) -> io::Result<()> {
            self.moves.push(Moved::Left(cols));
            Ok(())
        }

        fn move_cursor_right(&mut self, cols: usize) -> io::Result<()> {
            self.moves.push(Moved::Right(cols));
            Ok(())
        }

        fn move_cursor_down(&mut self, rows: usize) -> io::Result<()> {
            self.moves.push(Moved::Down(rows));
            Ok(())
        }

        fn clear_to_end_of_screen(&mut self) -> io::Result<()> {
            self.cleared += 1;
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

        let answer = read(&mut terminal, "Name: ", None).unwrap();

        assert_eq!(answer, "ok");
        let shown = terminal.shown();
        assert!(shown.contains("ok"), "the typed text is shown: {shown:?}");
        for acting in ['\u{9b}', '\u{202e}', '\u{85}', '\u{2028}'] {
            assert!(
                !shown.contains(acting),
                "{acting:?} reached the terminal: {shown:?}"
            );
        }
    }

    // The editing keys move the cursor and change the line, and the answer is
    // the text as edited.
    #[test]
    fn a_typed_line_is_edited_as_it_shows() {
        let mut terminal = Fake::new([
            Key::Char('a'),
            Key::Char('b'),
            Key::ArrowLeft,
            Key::Char('X'),
            Key::Backspace,
            Key::Char('c'),
            Key::Enter,
        ]);

        let answer = read(&mut terminal, "Name: ", None).unwrap();

        assert_eq!(answer, "acb");
        assert!(
            terminal.shown().contains("acb"),
            "the edited line is shown: {:?}",
            terminal.shown()
        );
        assert_eq!(terminal.cleared, 7, "every edit and Enter erase the prompt");
    }

    // A keystroke that carries the line across the margin moves up from the row
    // the cursor was on, then down to the placed position, so neither the move
    // up nor a cursor-left crosses a row.
    #[test]
    fn an_edit_across_the_margin_places_the_cursor_within_a_row() {
        let mut terminal = Fake::new([
            Key::Char('a'),
            Key::Char('b'),
            Key::Char('c'),
            Key::Char('d'),
            Key::Char('e'),
            Key::Char('f'),
            Key::Char('g'),
            Key::Enter,
        ]);
        terminal.cols = 10;

        let answer = read(&mut terminal, "Q: ", None).unwrap();

        assert_eq!(answer, "abcdefg");
        // The crossing keystroke, then Enter's erase.
        assert_eq!(
            terminal.moves[terminal.moves.len() - 4..],
            [Moved::Up(0), Moved::Down(1), Moved::Left(9), Moved::Up(1)]
        );
    }

    // A crossing from a row below the first counts the row the cursor was on,
    // not the row the longer line reaches.
    #[test]
    fn an_edit_across_the_margin_from_a_later_row_moves_up_from_that_row() {
        let mut keys: Vec<Key> = "abcdefghijklmnopq".chars().map(Key::Char).collect();
        keys.push(Key::Enter);
        let mut terminal = Fake::new(keys);
        terminal.cols = 10;

        let answer = read(&mut terminal, "Q: ", None).unwrap();

        assert_eq!(answer, "abcdefghijklmnopq");
        assert_eq!(
            terminal.moves[terminal.moves.len() - 4..],
            [Moved::Up(1), Moved::Down(1), Moved::Left(9), Moved::Up(2)]
        );
    }

    // Initial text is placed after the prompt and can be edited, and a
    // character in it that acts on the terminal, a line break and a tab
    // included, is dropped as a typed one is.
    #[test]
    fn initial_text_is_placed_and_editable() {
        let mut terminal = Fake::new([Key::Char('!'), Key::Enter]);

        let answer = read(&mut terminal, "Name: ", Some("de\u{202e}v\n\t")).unwrap();

        assert_eq!(answer, "dev!");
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
        let mut terminal = Fake::new([] as [Key; 0]);
        terminal
            .keys
            .push_back(Err(io::Error::from(io::ErrorKind::Interrupted)));

        let error = read(&mut terminal, "Name: ", None).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }

    // A cursor placed exactly at the terminal's width is the next row's first
    // column, because writing leaves it on the last cell written.
    #[test]
    fn a_cursor_at_the_margin_is_on_the_next_row() {
        assert_eq!(cursor_rows("Name: ", 0, 80), 0);
        assert_eq!(cursor_rows("Name: ", 73, 80), 0);
        assert_eq!(cursor_rows("Name: ", 74, 80), 1);
        assert_eq!(cursor_rows("Name: ", 153, 80), 1);
        assert_eq!(cursor_rows("Name: ", 154, 80), 2);
        assert_eq!(cursor_rows("Name: ", 234, 80), 3);
    }

    // A prompt's line breaks each start a row, and an earlier line wider than
    // the terminal takes the rows it wraps onto.
    #[test]
    fn a_multiline_prompt_counts_the_rows_its_lines_take() {
        assert_eq!(cursor_rows("Name:\nmore? ", 0, 80), 1);
        assert_eq!(cursor_rows("Name:\n", 0, 80), 1);
        let full = format!("{}\nPassword: ", "x".repeat(80));
        assert_eq!(cursor_rows(&full, 0, 80), 1);
        let wide = format!("{}\nPassword: ", "x".repeat(100));
        assert_eq!(cursor_rows(&wide, 0, 80), 2);
    }

    // The moves from the written end to the target stay within one row after
    // the vertical move, so neither cursor-left has to wrap.
    #[test]
    fn placement_takes_the_cursor_from_the_written_end_to_the_target() {
        // The text ends exactly at the margin: the target is the next row's
        // first column.
        assert_eq!(placement(29, 51, 51, 80), (1, -79));
        // One column short of the margin: writing leaves the cursor one past
        // the line's end, so it is already there.
        assert_eq!(placement(29, 50, 50, 80), (0, 0));
        // The target at the start of a wrapped line.
        assert_eq!(placement(29, 0, 51, 80), (0, -50));
        // An empty line.
        assert_eq!(placement(0, 0, 0, 80), (0, 0));
        // The target two rows above the end, at the same column.
        assert_eq!(placement(0, 10, 170, 80), (-2, 0));
        // The target a row above and five columns right of the end.
        assert_eq!(placement(0, 95, 170, 80), (-1, 5));
    }

    // A placement whose column correction is positive moves right; a reader
    // that only moves left lands short of the cursor.
    #[test]
    fn a_placement_right_of_the_written_end_moves_right() {
        let mut terminal = Fake::new([] as [Key; 0]);

        place_cursor(&mut terminal, 0, 95, 170, 80).unwrap();

        assert_eq!(terminal.moves, [Moved::Up(1), Moved::Right(5)]);
    }

    // Word moves follow dialoguer's: past a run of whitespace, to the start of
    // the word on the other side of it. A move with nowhere to go reports no
    // change, so the reader does not redraw for it.
    #[test]
    fn word_moves_cross_whitespace_as_dialoguer_does() {
        let mut line = Line::with_text("one two three");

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
