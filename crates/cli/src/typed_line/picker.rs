//! A menu picked from with the arrow keys, narrowed by what is typed.
//!
//! The CLI draws it itself because dialoguer's `FuzzySelect` puts every
//! character that is not an ASCII control in its filter, and lets the terminal
//! echo what arrives between two keys.

use std::{cmp::Reverse, fmt, io};

use console::truncate_str;
use dialoguer::theme::Theme;
use fuzzy_matcher::{FuzzyMatcher as _, skim::SkimMatcherV2};
use unicode_width::UnicodeWidthChar as _;

use super::{Echo, Key, Line, Terminal, cols, reach, rewind};

/// The terminal has no room to show the entry Enter would pick.
#[derive(Debug, thiserror::Error)]
#[error("the terminal is too small to show the menu")]
pub(crate) struct TooSmall;

/// What a picker shows. The caller escapes the question and the labels.
pub(crate) struct Menu<'a> {
    pub(crate) question: &'a str,
    pub(crate) labels: &'a [String],
    /// Whether the characters the filter matched are bold.
    pub(crate) highlight: bool,
    pub(crate) theme: &'a dyn Theme,
}

/// Ask for one of the menu's entries and return its index, or `None` when the
/// user pressed Esc.
///
/// The first entry starts highlighted. Typing keeps the entries that match, best
/// match first, and highlights the first of them. The menu is erased before this
/// returns an answer, leaving the cursor where it began.
///
/// # Errors
///
/// When the terminal cannot be written, or the key read fails as
/// [`io::ErrorKind::Interrupted`] on Ctrl+C. Holds a [`TooSmall`] when the
/// highlighted entry does not fit on the screen, with the menu erased.
pub(crate) fn pick(terminal: &mut impl Terminal, menu: &Menu<'_>) -> io::Result<Option<usize>> {
    let matcher = SkimMatcherV2::default();
    let mut filter = Line::new(Echo::Shown { initial: "" });
    let mut selected = 0;
    let mut top = 0;
    let mut frame = String::new();

    loop {
        let matches = menu.matches(&matcher, &filter.shown());
        // Drawn whole from its first row, so nothing of a longer menu is left.
        erase(terminal, &frame)?;
        frame = menu.frame(&matcher, &filter, &matches, selected, &mut top, terminal)?;
        terminal.write_str(&frame)?;
        terminal.flush()?;

        match terminal.read_key()? {
            Key::Enter => {
                if let Some(&picked) = matches.get(selected) {
                    erase(terminal, &frame)?;
                    terminal.flush()?;
                    // Refused as a redraw would be, when the terminal shrank after
                    // the last one and has no room for this entry.
                    menu.frame(&matcher, &filter, &matches, selected, &mut top, terminal)?;
                    return Ok(Some(picked));
                }
            }
            Key::Escape => {
                erase(terminal, &frame)?;
                terminal.flush()?;
                return Ok(None);
            }
            Key::Up => selected = selected.checked_sub(1).unwrap_or(matches.len().max(1) - 1),
            Key::Down => selected = (selected + 1) % matches.len().max(1),
            Key::Delete => {
                filter.delete();
            }
            key => {
                // Erasing leaves the highlight where it is: a shorter filter
                // matches at least as many entries, so it stays on one.
                if filter.press(key) && matches!(key, Key::Char(_)) {
                    selected = 0;
                }
            }
        }
    }
}

// Erase `frame`, whose end the cursor is at.
//
// Its line breaks are counted, not the rows its text measures. Each line fits a
// row, and a measure larger than what the terminal drew would erase the output
// above the menu.
fn erase(terminal: &mut impl Terminal, frame: &str) -> io::Result<()> {
    rewind(terminal, frame.matches('\n').count())
}

// The columns to allow for `text`, the one measure every row here is cut by. It
// is an estimate, which a terminal may exceed. The row then wraps and each
// redraw leaves a stale row behind, and nothing worse: `erase` counts line
// breaks, so no estimate makes it erase output above the menu.
//
// Terminals disagree about joined sequences, so each character counts alone and
// the parts add up: a skin tone takes its own two columns, and U+FE0F and
// U+20E3, which widen the character before them in many terminals, take one
// each. A one-column character outside ASCII counts two, because some CJK setups
// draw many of them, letters included, in two.
fn width(text: &str) -> usize {
    let wider = |c: char| match c {
        '\u{fe0f}' | '\u{20e3}' => true,
        _ => !c.is_ascii() && c.width() == Some(1),
    };
    reach(text, usize::MAX).1 + text.chars().filter(|c| wider(*c)).count()
}

fn char_width(c: char) -> usize {
    width(c.encode_utf8(&mut [0; 4]))
}

// `text` cut to `limit` columns, with an ellipsis where the rest was and its
// styles closed.
//
// console measures a joined sequence as one sign, so what it cuts to `limit` can
// measure more here, and is cut again.
fn cut(text: &str, limit: usize) -> String {
    (0..=limit)
        .rev()
        .map(|cols| truncate_str(text, cols, "…"))
        .find(|kept| width(kept) <= limit)
        .unwrap_or_default()
        .into_owned()
}

// The longest start of `text` that measures at most `limit` columns.
fn prefix(text: &str, limit: usize) -> &str {
    let mut used = 0;
    let end = text.char_indices().find(|(_, c)| {
        used += char_width(*c);
        used > limit
    });
    &text[..end.map_or(text.len(), |(at, _)| at)]
}

// The longest end of `text` that measures at most `limit` columns.
fn suffix(text: &str, limit: usize) -> &str {
    let mut used = 0;
    let start = text.char_indices().rev().find(|(_, c)| {
        used += char_width(*c);
        used > limit
    });
    &text[start.map_or(0, |(at, c)| at + c.len_utf8())..]
}

// `text` in lines of at most `room` columns, or `None` when a character does not
// fit in one.
fn wrap(text: &str, room: usize) -> Option<Vec<&str>> {
    let (first, mut rest) = text.split_at(prefix(text, room).len());
    let mut lines = vec![first];
    while !rest.is_empty() {
        let (line, after) = rest.split_at(prefix(rest, room).len());
        if line.is_empty() {
            return None;
        }
        lines.push(line);
        rest = after;
    }
    Some(lines)
}

impl Menu<'_> {
    // The indexes of the labels `filter` matches, best match first, and in the
    // menu's order where two match equally well.
    fn matches(&self, matcher: &SkimMatcherV2, filter: &str) -> Vec<usize> {
        let mut scored: Vec<_> = self
            .labels
            .iter()
            .enumerate()
            .filter_map(|(index, label)| Some((matcher.fuzzy_match(label, filter)?, index)))
            .collect();
        scored.sort_by_key(|&(score, _)| Reverse(score));
        scored.into_iter().map(|(_, index)| index).collect()
    }

    // The question with the filter, then the matches that fit under it, from
    // `top`, which is moved so that `selected` is among them.
    //
    // The whole frame has to fit on the screen, because a row scrolled off the
    // top cannot be erased. So the question and each entry are cut to a row, less
    // a column for a character the terminal draws wider than it measures. The
    // highlighted entry is wrapped instead, because a cut can make two names look
    // alike and Enter picks this one.
    fn frame(
        &self,
        matcher: &SkimMatcherV2,
        filter: &Line,
        matches: &[usize],
        selected: usize,
        top: &mut usize,
        terminal: &impl Terminal,
    ) -> io::Result<String> {
        let limit = cols(terminal).saturating_sub(1);
        let typed = filter.shown();
        let mut frame = self.question_row(&typed, filter.shown_before_cursor().len(), limit)?;
        let Some(&highlighted) = matches.get(selected) else {
            return Ok(frame);
        };

        let item = |label: &str, active: bool| {
            let mut item = String::new();
            self.theme
                .format_fuzzy_select_prompt_item(
                    &mut item,
                    label,
                    active,
                    self.highlight,
                    matcher,
                    &typed,
                )
                .map_err(|fmt::Error| io::Error::other("the theme could not draw it"))?;
            io::Result::Ok(item)
        };

        let rows = usize::from(terminal.size().0).saturating_sub(1);
        let indent = width(&item("", true)?);
        let whole = wrap(&self.labels[highlighted], limit.saturating_sub(indent))
            .filter(|lines| lines.len() <= rows)
            .ok_or_else(|| io::Error::other(TooSmall))?;

        // One row under the menu is left spare, unless the entry needs it.
        let entries = rows.saturating_sub(1).max(whole.len()) - (whole.len() - 1);
        *top = (*top).clamp((selected + 1).saturating_sub(entries), selected);

        for (row, &index) in matches.iter().enumerate().skip(*top).take(entries) {
            frame.push('\n');
            if row == selected {
                let label = whole.join(&format!("\n{}", " ".repeat(indent)));
                frame.push_str(&item(&label, true)?);
            } else {
                frame.push_str(&cut(&item(&self.labels[index], false)?, limit));
            }
        }
        Ok(frame)
    }

    // The question and the filter on one row of `limit` columns. A long filter
    // shows the part around its cursor, at byte `cursor`, and the question is cut
    // only to leave the filter a third of the row.
    fn question_row(&self, typed: &str, cursor: usize, limit: usize) -> io::Result<String> {
        let row = |question: &str, before: &str, after: &str| {
            let mut row = String::new();
            self.theme
                .format_fuzzy_select_prompt(
                    &mut row,
                    question,
                    &format!("{before}{after}"),
                    before.len(),
                )
                .map_err(|fmt::Error| io::Error::other("the theme could not draw it"))?;
            io::Result::Ok(row)
        };
        // What the theme draws around the two, the filter's cursor included.
        let around = width(&row(self.question, "", "")?) - width(self.question);
        let room = limit.saturating_sub(around);

        let question = cut(
            self.question,
            room.saturating_sub(width(typed).min(limit / 3)),
        );
        let room = room.saturating_sub(width(&question));
        let (before, after) = typed.split_at(cursor);
        let before = suffix(before, room - width(after).min(room / 2));
        row(&question, before, prefix(after, room - width(before)))
    }
}

#[cfg(test)]
mod tests {
    use dialoguer::theme::SimpleTheme;

    use super::super::tests::Fake;
    use super::*;

    const ABOVE: &str = "above";

    fn labels(names: &[&str]) -> Vec<String> {
        names.iter().map(ToString::to_string).collect()
    }

    // `package-00` to `package-29`, more than fit on the screen's 24 rows.
    fn thirty() -> Vec<String> {
        (0..30).map(|n| format!("package-{n:02}")).collect()
    }

    fn typed(text: &str) -> Vec<Key> {
        text.chars().map(Key::Char).collect()
    }

    fn pick_from(terminal: &mut Fake, labels: &[String]) -> io::Result<Option<usize>> {
        pick(
            terminal,
            &Menu {
                question: "Which?",
                labels,
                highlight: false,
                theme: &SimpleTheme,
            },
        )
    }

    // The menu as it stands after `keys`, drawn under a row reading "above".
    fn after(keys: impl IntoIterator<Item = Key>, labels: &[String]) -> Fake {
        let mut terminal = Fake::new(keys).at_row_under(1, ABOVE);
        let error = pick_from(&mut terminal, labels).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other, "{error}");
        assert_eq!(terminal.row(0), ABOVE);
        terminal
    }

    // The rows under "above", down to the last that is not blank.
    fn menu(terminal: &Fake) -> Vec<String> {
        let mut rows: Vec<String> = (1..24).map(|row| terminal.row(row)).collect();
        while rows.last().is_some_and(String::is_empty) {
            rows.pop();
        }
        rows
    }

    // The menu is gone, and the cursor is back where it began.
    fn assert_erased(terminal: &Fake) {
        assert_eq!(terminal.row(0), ABOVE);
        assert_eq!(menu(terminal), [""; 0]);
        assert_eq!(terminal.cursor(), (1, 0));
    }

    #[test]
    fn the_menu_shows_every_entry_with_the_first_highlighted() {
        let terminal = after([], &labels(&["app", "vim"]));

        assert_eq!(menu(&terminal), ["Which? |", "> app", "  vim"]);
        assert_eq!(terminal.cursor(), (3, 5));
    }

    // Typing keeps the entries that match and puts the best match first. Each
    // redraw starts on the menu's own first row and leaves nothing of the longer
    // menu.
    #[test]
    fn typing_filters_and_ranks() {
        let entries = labels(&["v-i-m", "app", "vim"]);

        let terminal = after(typed("vim"), &entries);

        assert_eq!(menu(&terminal), ["Which? vim|", "> vim", "  v-i-m"]);
        assert_eq!(terminal.cursor(), (3, 7));

        let keys = typed("vim").into_iter().chain([Key::Enter]);
        let mut terminal = Fake::new(keys).at_row_under(1, ABOVE);
        assert_eq!(pick_from(&mut terminal, &entries).unwrap(), Some(2));
        assert_erased(&terminal);
    }

    // A burst holding every kind of character that acts on a terminal filters as
    // the letters in it do, and none of the others is written.
    #[test]
    fn a_hostile_filter_is_neither_shown_nor_matched() {
        let acting = [
            '\u{1b}',
            '\u{85}',
            '\u{9b}',
            '\u{9d}',
            '\u{202e}',
            '\u{2066}',
            '\u{200f}',
            '\u{2028}',
            '\u{2029}',
            '\u{e0041}',
        ];
        let burst: String = "vim"
            .chars()
            .flat_map(|letter| acting.into_iter().chain([letter]))
            .chain(acting)
            .collect();
        let entries = labels(&["app", "vim"]);

        let terminal = after(typed(&burst), &entries);

        assert_eq!(menu(&terminal), ["Which? vim|", "> vim"]);
        assert_eq!(terminal.cursor(), (2, 5));
        for c in acting {
            assert!(!terminal.shown().contains(c), "{c:?} reached the terminal");
        }
    }

    // A dropped character leaves the highlight where the user moved it.
    #[test]
    fn a_dropped_character_does_not_move_the_highlight() {
        let terminal = after([Key::Down, Key::Char('\u{202e}')], &labels(&["app", "vim"]));

        assert_eq!(menu(&terminal), ["Which? |", "  app", "> vim"]);
    }

    // The keys that edit the filter act at its cursor, which is drawn as `|`.
    #[test]
    fn the_filter_is_edited_at_its_cursor() {
        let entries = labels(&["app", "vim"]);
        let mut keys = typed("vxm");
        keys.extend([Key::Left, Key::Backspace, Key::Char('i')]);

        let terminal = after(keys.clone(), &entries);
        assert_eq!(menu(&terminal), ["Which? vi|m", "> vim"]);

        keys.push(Key::Delete);
        let terminal = after(keys.clone(), &entries);
        assert_eq!(menu(&terminal), ["Which? vi|", "> vim"]);

        keys.extend([Key::Delete, Key::EraseToStart]);
        let terminal = after(keys, &entries);
        assert_eq!(menu(&terminal), ["Which? |", "> app", "  vim"]);
    }

    // With nothing matching, Enter and the arrows do nothing, and erasing the
    // filter brings the entries back.
    #[test]
    fn enter_picks_nothing_when_nothing_matches() {
        let entries = labels(&["app", "vim"]);
        let mut keys = typed("zz");
        keys.extend([Key::Down, Key::Up, Key::Enter]);

        let terminal = after(keys.clone(), &entries);

        assert_eq!(menu(&terminal), ["Which? zz|"]);
        assert_eq!(terminal.cursor(), (1, 10));

        keys.extend([Key::Backspace, Key::Backspace, Key::Enter]);
        let mut terminal = Fake::new(keys);
        assert_eq!(pick_from(&mut terminal, &entries).unwrap(), Some(0));
    }

    // Twenty-two entries fit under the question on 24 rows. The window follows
    // the highlight down, holds still while the highlight moves back inside it,
    // and jumps to the other end when the highlight wraps.
    #[test]
    fn a_long_menu_scrolls_with_the_highlight() {
        let shown = |keys: Vec<Key>| {
            let mut terminal = Fake::new(keys);
            pick_from(&mut terminal, &thirty()).unwrap_err();
            assert_eq!(terminal.row(0), "Which? |");
            assert_eq!(terminal.row(23), "");
            assert_eq!(terminal.cursor(), (22, 12));
            let highlighted = (1..23)
                .map(|row| terminal.row(row))
                .find(|row| row.starts_with('>'));
            (terminal.row(1), highlighted.unwrap(), terminal.row(22))
        };
        let expect = |first: &str, highlighted: &str, last: &str| {
            (first.to_string(), highlighted.to_string(), last.to_string())
        };

        assert_eq!(
            shown(vec![Key::Down; 21]),
            expect("  package-00", "> package-21", "> package-21")
        );
        assert_eq!(
            shown(vec![Key::Down; 22]),
            expect("  package-01", "> package-22", "> package-22")
        );
        let back = [vec![Key::Down; 22], vec![Key::Up; 21]].concat();
        assert_eq!(
            shown(back),
            expect("> package-01", "> package-01", "  package-22")
        );
        assert_eq!(
            shown(vec![Key::Up]),
            expect("  package-08", "> package-29", "> package-29")
        );
        assert_eq!(
            shown(vec![Key::Down; 30]),
            expect("> package-00", "> package-00", "  package-21")
        );
    }

    // Typing in a scrolled menu goes back to the best match, at the top.
    #[test]
    fn typing_highlights_the_first_match() {
        let mut keys = vec![Key::Up];
        keys.extend(typed("2"));

        let terminal = after(keys, &thirty());

        assert_eq!(terminal.row(1), "Which? 2|");
        assert!(terminal.row(2).starts_with("> "), "{}", terminal.row(2));
    }

    // Two entries that read alike are two entries, and Enter picks the
    // highlighted one.
    #[test]
    fn enter_picks_the_highlighted_one_of_two_equal_labels() {
        let entries = labels(&["app", "vim", "vim"]);
        for (keys, picked) in [
            (vec![Key::Down, Key::Enter], 1),
            (vec![Key::Down, Key::Down, Key::Enter], 2),
        ] {
            let mut terminal = Fake::new(keys);
            assert_eq!(pick_from(&mut terminal, &entries).unwrap(), Some(picked));
        }
    }

    #[test]
    fn esc_picks_nothing_and_erases_the_menu() {
        let keys = typed("vi").into_iter().chain([Key::Escape]);
        let mut terminal = Fake::new(keys).at_row_under(1, ABOVE);

        let picked = pick_from(&mut terminal, &labels(&["app", "vim"])).unwrap();

        assert_eq!(picked, None);
        assert_erased(&terminal);
    }

    // Ctrl+C and a signal both end the key read as interrupted.
    #[test]
    fn an_interrupt_ends_the_pick() {
        let mut terminal = Fake::new([]).interrupted();

        let error = pick_from(&mut terminal, &labels(&["app"])).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }

    // A menu begun on the bottom row scrolls the screen, and is still erased from
    // its own first row.
    #[test]
    fn a_menu_at_the_bottom_of_the_screen_scrolls_it() {
        let entries = labels(&["app", "vim"]);
        let mut terminal = Fake::new([Key::Down, Key::Up]).at_row_under(23, ABOVE);

        pick_from(&mut terminal, &entries).unwrap_err();

        let rows: Vec<String> = (20..24).map(|row| terminal.row(row)).collect();
        assert_eq!(rows, [ABOVE, "Which? |", "> app", "  vim"]);

        let mut terminal = Fake::new([Key::Down, Key::Enter]).at_row_under(23, ABOVE);
        assert_eq!(pick_from(&mut terminal, &entries).unwrap(), Some(1));
        assert_eq!(terminal.row(20), ABOVE);
        assert_eq!(terminal.row(21), "");
        assert_eq!(terminal.cursor(), (21, 0));
    }

    // On a narrow terminal an entry is cut to its row, wide characters included,
    // the highlighted one is wrapped, and the question gives way to the filter.
    #[test]
    fn a_narrow_terminal_cuts_each_line_to_its_row() {
        let entries = labels(&["abcdefghijkl", "漢漢漢漢漢漢"]);
        let mut terminal = Fake::new([]).wide(10).at_row_under(1, ABOVE);
        pick_from(&mut terminal, &entries).unwrap_err();
        assert_eq!(
            menu(&terminal),
            ["Which? |", "> abcdefg", "  hijkl", "  漢漢…"]
        );

        let mut terminal = Fake::new(typed("abcdef")).wide(10).at_row_under(1, ABOVE);
        pick_from(&mut terminal, &entries).unwrap_err();
        assert_eq!(menu(&terminal), ["Wh… def|", "> abcdefg", "  hijkl"]);

        let keys = typed("abcdef").into_iter().chain([Key::Enter]);
        let mut terminal = Fake::new(keys).wide(10).at_row_under(1, ABOVE);
        assert_eq!(pick_from(&mut terminal, &entries).unwrap(), Some(0));
        assert_erased(&terminal);
    }

    // A filter pasted longer than the screen, and a question wider than it, take
    // one row, so a menu is never taller than the screen and each redraw erases
    // the whole of the last.
    #[test]
    fn a_long_filter_or_question_never_outgrows_the_screen() {
        let mut keys = typed(&"z".repeat(1800));
        keys.extend([Key::Left, Key::Right]);
        let terminal = after(keys.clone(), &labels(&["app"]));
        assert_eq!(menu(&terminal), [format!("Which? {}|", "z".repeat(71))]);

        keys.push(Key::Escape);
        let mut terminal = Fake::new(keys).at_row_under(1, ABOVE);
        assert_eq!(pick_from(&mut terminal, &labels(&["app"])).unwrap(), None);
        assert_erased(&terminal);

        let mut terminal = Fake::new([Key::Down, Key::Down, Key::Down])
            .wide(12)
            .tall(4)
            .at_row_under(1, ABOVE);
        let error = pick(
            &mut terminal,
            &Menu {
                question: "Where should this file go?",
                labels: &labels(&["app", "vim"]),
                highlight: false,
                theme: &SimpleTheme,
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other, "{error}");
        let rows: Vec<String> = (0..4).map(|row| terminal.row(row)).collect();
        assert_eq!(rows, [ABOVE, "Where s… |", "  app", "> vim"]);
    }

    // Terminals draw some text narrower or wider than its characters measure one
    // by one. The menu stays where it began, and the row above it is kept.
    #[test]
    fn a_menu_stays_in_place_whatever_width_the_terminal_draws() {
        let name = "x".repeat(76);
        for (entry, text, cells) in [
            // A skin tone joins the emoji before it in one two-cell sign.
            (
                format!("{name}\u{1f44d}\u{1f3fd}"),
                "\u{1f44d}\u{1f3fd}",
                "\u{1f44d}",
            ),
            // An older terminal draws the emoji and its skin tone side by side.
            (
                format!("{}{}", "x".repeat(69), "\u{1f44d}\u{1f3fd}".repeat(4)),
                "\u{1f44d}\u{1f3fd}",
                "\u{1f44d}\u{1f3fd}",
            ),
            // A lam and an alef join in one cell.
            (
                format!("{name}x\u{644}\u{627}"),
                "\u{644}\u{627}",
                "\u{644}",
            ),
            // An ellipsis is two cells wide in some CJK setups.
            ("x".repeat(100), "\u{2026}", "漢"),
        ] {
            let mut terminal = Fake::new([Key::Down, Key::Down, Key::Down, Key::Down])
                .drawing(text, cells)
                .at_row_under(5, ABOVE);

            pick_from(&mut terminal, &labels(&["app", &entry])).unwrap_err();

            let rows: Vec<String> = (4..8).map(|row| terminal.row(row)).collect();
            assert_eq!(rows[..3], [ABOVE, "Which? |", "> app"], "{entry}");
            assert!(rows[3].starts_with("  xxx"), "{rows:?}");
            assert_eq!(terminal.row(8), "", "{entry}");
        }
    }

    // U+FE0F asks for a character's emoji form, and U+20E3 draws a keycap around
    // it. Many terminals draw either a cell wider than the character. A filter full of them still takes one row, so
    // later keys leave no copy of it behind.
    #[test]
    fn a_filter_of_emoji_forms_stays_on_its_row() {
        for form in [
            "\u{2600}\u{fe0f}",
            "1\u{fe0f}",
            "1\u{fe0f}\u{20e3}",
            "1\u{20e3}",
        ] {
            // A skin tone, which other terminals draw beside its emoji.
            let mixed = format!("{form}\u{1f44d}\u{1f3fd}");
            for pasted in [form.repeat(60), mixed.repeat(30)] {
                let mut keys = typed(&pasted);
                keys.extend([Key::Backspace, Key::Up, Key::Down]);
                let mut terminal = Fake::new(keys).drawing(form, "漢").at_row_under(5, ABOVE);

                pick_from(&mut terminal, &labels(&["app"])).unwrap_err();

                assert_eq!(terminal.row(4), ABOVE, "{pasted}");
                assert!(terminal.row(5).starts_with("Which? "), "{pasted}");
                assert!(terminal.row(5).contains('漢'), "{pasted}");
                assert_eq!(terminal.row(6), "", "{pasted}");
            }
        }
    }

    // The filter's cursor stays in view as it moves through a filter longer than
    // its row, with what follows it.
    #[test]
    fn a_long_filter_shows_the_part_around_its_cursor() {
        let long = "abcdefghijklmnopqrstuvwxyz";
        let filter = |lefts: usize| {
            let keys = typed(long).into_iter().chain(vec![Key::Left; lefts]);
            let mut terminal = Fake::new(keys).wide(20);
            pick_from(&mut terminal, &labels(&["app"])).unwrap_err();
            assert_eq!(terminal.row(1), "");
            terminal.row(0)
        };

        assert_eq!(filter(0), "Which? pqrstuvwxyz|");
        assert_eq!(filter(3), "Which? pqrstuvw|xyz");
        assert_eq!(filter(13), "Which? hijklm|nopqr");
        assert_eq!(filter(26), "Which? |abcdefghijk");
    }

    // A cut keeps the escape sequences on both sides of it.
    #[test]
    fn a_cut_entry_keeps_its_style_closed() {
        assert_eq!(cut("\u{1b}[1mabcdef\u{1b}[0m", 4), "\u{1b}[1mab…\u{1b}[0m");
        assert_eq!(cut("\u{1b}[1mabcd\u{1b}[0m", 4), "\u{1b}[1mabcd\u{1b}[0m");
        assert_eq!(cut("ab\u{1b}[1mcd\u{1b}[0mef", 4), "ab\u{1b}[1m…\u{1b}[0m");
    }

    // Two names that a cut would make look alike are told apart where it matters:
    // the highlighted one is always shown whole.
    #[test]
    fn the_highlighted_entry_is_shown_whole() {
        let entries = labels(&["long-package-production", "long-package-development"]);
        let shown = |keys: Vec<Key>| {
            let mut terminal = Fake::new(keys).wide(20).at_row_under(1, ABOVE);
            pick_from(&mut terminal, &entries).unwrap_err();
            assert_eq!(terminal.row(0), ABOVE);
            menu(&terminal)
        };

        assert_eq!(
            shown(vec![]),
            [
                "Which? |",
                "> long-package-prod",
                "  uction",
                "  long-package-de…"
            ]
        );
        assert_eq!(
            shown(vec![Key::Down]),
            [
                "Which? |",
                "  long-package-pr…",
                "> long-package-deve",
                "  lopment"
            ]
        );
    }

    // The rows a wrapped entry takes come out of the entries shown with it, so the
    // menu still fits, on the last row of the screen too.
    #[test]
    fn a_wrapped_entry_leaves_the_menu_on_the_screen() {
        let entries = labels(&["a", "b", "c", &"x".repeat(40), "d"]);
        for (downs, shown) in [
            (2, ["Which? |", "  a", "  b", "> c", "  xxxxxxxxxxxxxxx…"]),
            (
                3,
                [
                    "Which? |",
                    "  c",
                    "> xxxxxxxxxxxxxxxxx",
                    "  xxxxxxxxxxxxxxxxx",
                    "  xxxxxx",
                ],
            ),
            (4, ["Which? |", "  c", "  xxxxxxxxxxxxxxx…", "> d", ""]),
        ] {
            let mut terminal = Fake::new(vec![Key::Down; downs]).wide(20).tall(6);
            terminal = terminal.at_row_under(1, ABOVE);

            pick_from(&mut terminal, &entries).unwrap_err();

            let rows: Vec<String> = (0..6).map(|row| terminal.row(row)).collect();
            assert_eq!(rows[0], ABOVE, "{rows:?}");
            assert_eq!(rows[1..], shown, "{rows:?}");
        }
    }

    // A menu that cannot show what Enter would pick is refused and erased, both
    // when it opens and when the highlight reaches an entry that does not fit.
    #[test]
    fn a_terminal_too_small_for_the_highlighted_entry_is_refused() {
        let long = "x".repeat(60);
        for (rows, cols, entries, keys) in [
            (1, 80, ["app", "vim"], vec![Key::Down, Key::Enter]),
            (3, 20, [&long, "vim"], vec![Key::Enter]),
            (3, 20, ["vim", &long], vec![Key::Down, Key::Enter]),
            // No column is left for a name, or one too few for a wide character.
            (24, 3, ["app", "vim"], vec![Key::Enter]),
            (24, 4, ["漢", "vim"], vec![Key::Enter]),
        ] {
            let mut terminal = Fake::new(keys).wide(cols).tall(rows);

            let error = pick_from(&mut terminal, &labels(&entries)).unwrap_err();

            assert!(
                error.get_ref().is_some_and(|e| e.is::<TooSmall>()),
                "{error}"
            );
            for row in 0..rows {
                assert_eq!(terminal.row(row), "", "{rows} by {cols}");
            }
        }
    }

    // The terminal can shrink between the last redraw and Enter. What no longer
    // fits is not picked, and what still does is.
    #[test]
    fn enter_after_a_resize_picks_only_what_still_fits() {
        let entries = labels(&["app", &"x".repeat(40)]);
        for (rows, cols, picked) in [
            (1, 80, None),
            (3, 20, None),
            (4, 20, Some(1)),
            (2, 80, Some(1)),
        ] {
            let mut terminal =
                Fake::new([Key::Down, Key::Enter]).resized_before_the_last_key(rows, cols);

            let answer = pick_from(&mut terminal, &entries);

            match picked {
                Some(_) => assert_eq!(answer.unwrap(), picked, "{rows} by {cols}"),
                None => {
                    let error = answer.expect_err("an entry that does not fit was picked");
                    assert!(
                        error.get_ref().is_some_and(|e| e.is::<TooSmall>()),
                        "{error}"
                    );
                }
            }
            for row in 0..rows {
                assert_eq!(terminal.row(row), "", "{rows} by {cols}");
            }
        }
    }

    // Some CJK setups draw a character of ambiguous width in two cells. Each row
    // still fits, so no key leaves a stale row that would scroll away the output
    // above the menu.
    #[test]
    fn a_character_drawn_in_two_cells_leaves_no_stale_row() {
        let mut keys = typed(&"α".repeat(60));
        keys.extend([Key::Left, Key::Right, Key::EraseToStart]);
        keys.extend([Key::Down, Key::Down, Key::Down]);
        let mut terminal = Fake::new(keys).drawing("α", "漢").at_row_under(5, ABOVE);

        pick_from(&mut terminal, &labels(&["app", &"α".repeat(70)])).unwrap_err();

        assert_eq!(terminal.row(4), ABOVE);
        assert_eq!(terminal.row(5), "Which? |");
        assert_eq!(terminal.row(6), "  app");
        assert_eq!(terminal.row(7), format!("> {}", "漢".repeat(38)));
        assert_eq!(terminal.row(8), format!("  {}", "漢".repeat(32)));
        assert_eq!(terminal.row(9), "");
    }

    // A pane too short for a spare row still shows the highlighted entry.
    #[test]
    fn a_two_row_screen_shows_the_highlighted_entry() {
        let mut terminal = Fake::new([Key::Down]).tall(2);

        pick_from(&mut terminal, &labels(&["app", "vim"])).unwrap_err();

        assert_eq!([terminal.row(0), terminal.row(1)], ["Which? |", "> vim"]);
    }
}
