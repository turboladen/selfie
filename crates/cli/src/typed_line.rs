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

// Where writing the input leaves the cursor, and where it belongs `before`
// columns in, each as (row, column) counted from the prompt's last line.
//
// Writing leaves the cursor on the last cell it wrote, while a placed cursor
// sits after it, so a position exactly at the terminal's width is the next
// row's first column. That is why the end and the target are computed
// differently.
fn placement(
    start: usize,
    before: usize,
    whole: usize,
    cols: usize,
) -> ((usize, usize), (usize, usize)) {
    let end = start + whole;
    let written = if end == 0 {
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
    (written, (placed_row(target, cols), target % cols))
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
    let (from, to) = placement(
        measure_text_width(last_line(prompt)),
        measure_text_width(&before),
        measure_text_width(&text),
        cols,
    );
    place_cursor(terminal, from, to)?;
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

    // A terminal a test drives: a scripted key stream, every write kept, and
    // a vt100 screen that everything the reader sends is played on, so a test
    // can read back the rows and the cursor a real terminal would show.
    //
    // A cursor move is sent as the escape sequence console writes for it, and
    // a line feed as the carriage return and line feed a tty's output
    // processing turns it into.
    struct Fake {
        keys: VecDeque<io::Result<Key>>,
        writes: String,
        cols: u16,
        screen: vt100::Parser,
    }

    const ROWS: u16 = 24;

    impl Fake {
        fn new(keys: impl IntoIterator<Item = Key>) -> Self {
            Self {
                keys: keys.into_iter().map(Ok).collect(),
                writes: String::new(),
                cols: 80,
                screen: screen(80),
            }
        }

        // The same terminal, `cols` wide.
        fn wide(mut self, cols: u16) -> Self {
            self.cols = cols;
            self.screen = screen(cols);
            self
        }

        // The same terminal with `text` on the row above `row`, and the
        // cursor at the start of `row`.
        fn at_row_under(mut self, row: u16, text: &str) -> Self {
            self.play(&format!("\x1b[{row};1H{text}\x1b[{};1H", row + 1));
            self
        }

        fn play(&mut self, bytes: &str) {
            self.screen.process(bytes.as_bytes());
        }

        // Everything the reader wrote, joined: the prompt and the line, but
        // not the cursor moves or the erasures.
        fn shown(&self) -> &str {
            &self.writes
        }

        fn cursor(&self) -> (u16, u16) {
            self.screen.screen().cursor_position()
        }

        // The text on screen row `row`.
        fn row(&self, row: u16) -> String {
            self.screen
                .screen()
                .rows(0, self.cols)
                .nth(usize::from(row))
                .unwrap_or_default()
        }
    }

    fn screen(cols: u16) -> vt100::Parser {
        vt100::Parser::new(
            ROWS.try_into().unwrap(),
            cols.try_into().unwrap(),
            0,
        )
    }

    impl Terminal for Fake {
        fn write_str(&mut self, text: &str) -> io::Result<()> {
            self.writes.push_str(text);
            self.play(&text.replace('\n', "\r\n"));
            Ok(())
        }

        // An empty script ends the read with an error that is not an
        // interrupt, so a test can stop mid-line and read the screen.
        fn read_key(&mut self) -> io::Result<Key> {
            self.keys
                .pop_front()
                .unwrap_or_else(|| Err(io::Error::other("the script ran out")))
        }

        fn size(&self) -> (u16, u16) {
            (ROWS, self.cols)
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
    }

    // A line that reaches the margin puts the cursor at the start of the next
    // row, after the text, and a line that runs on wraps onto it.
    #[test]
    fn a_line_across_the_margin_wraps_with_the_cursor_after_it() {
        let mut terminal = Fake::new("abcdefg".chars().map(Key::Char)).wide(10);

        read(&mut terminal, "Q: ", None).unwrap_err();

        assert_eq!(terminal.row(0), "Q: abcdefg");
        assert_eq!(terminal.cursor(), (1, 0));

        let mut terminal = Fake::new("abcdefghijklmnopq".chars().map(Key::Char)).wide(10);

        read(&mut terminal, "Q: ", None).unwrap_err();

        assert_eq!(terminal.row(0), "Q: abcdefg");
        assert_eq!(terminal.row(1), "hijklmnopq");
        assert_eq!(terminal.cursor(), (2, 0));
    }

    // An edit on a later row of a wrapped line redraws from the prompt's first
    // row, and Enter erases every row the line took.
    #[test]
    fn a_wrapped_line_is_edited_and_erased_from_its_first_row() {
        let mut keys: Vec<Key> = "abcdefghijklmnopq".chars().map(Key::Char).collect();
        keys.extend([Key::ArrowLeft, Key::Backspace]);
        let mut terminal = Fake::new(keys.clone())
            .wide(10)
            .at_row_under(5, "above");

        read(&mut terminal, "Q: ", None).unwrap_err();

        assert_eq!(terminal.row(5), "Q: abcdefg");
        assert_eq!(terminal.row(6), "hijklmnoq");
        assert_eq!(terminal.cursor(), (6, 8));

        keys.push(Key::Enter);
        let mut terminal = Fake::new(keys).wide(10).at_row_under(5, "above");

        let answer = read(&mut terminal, "Q: ", None).unwrap();

        assert_eq!(answer, "abcdefghijklmnoq");
        assert_eq!(terminal.cursor(), (5, 0));
        assert_eq!(terminal.row(4), "above");
        assert_eq!((terminal.row(5), terminal.row(6)), (String::new(), String::new()));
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

    // Writing stops on the last cell written, while the target is placed after
    // the text before the cursor.
    #[test]
    fn placement_finds_the_written_end_and_the_target() {
        // The text ends exactly at the margin: writing holds the wrap on the
        // last column, and the target is the next row's first column.
        assert_eq!(placement(29, 51, 51, 80), ((0, 79), (1, 0)));
        // One column short of the margin: writing leaves the cursor one past
        // the line's end, which is the target.
        assert_eq!(placement(29, 50, 50, 80), ((0, 79), (0, 79)));
        // The target at the start of the input.
        assert_eq!(placement(29, 0, 51, 80), ((0, 79), (0, 29)));
        // An empty line.
        assert_eq!(placement(0, 0, 0, 80), ((0, 0), (0, 0)));
        // The target two rows above the end, at the same column.
        assert_eq!(placement(0, 10, 170, 80), ((2, 10), (0, 10)));
        // The target a row above and five columns right of the end.
        assert_eq!(placement(0, 95, 170, 80), ((2, 10), (1, 15)));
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

        let answer = read(&mut terminal, "Q: ", None).unwrap();

        assert_eq!(answer, "abcdefghijklmnopq");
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

        draw(&mut terminal, "Q: ", &Line::with_text("abcdefg"), 10).unwrap();

        assert_eq!(terminal.row(22), "Q: abcdefg");
        assert_eq!(terminal.cursor(), (23, 0));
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
