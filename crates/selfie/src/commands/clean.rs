//! Removing escape sequences and control characters from a command's output.

use std::borrow::Cow;

use anstyle_parse::state::{Action, State, state_change};

const ESC: u8 = 0x1B;

/// Removes the escape sequences and control characters of text that arrives in
/// pieces cut anywhere, a sequence included. Line breaks, carriage returns and
/// tabs stay. So does a byte that is not UTF-8, unless it could continue a character
/// and what came before it was removed. No other control character is in what is
/// left, whatever the bytes are.
///
/// An escape sequence ends with its line at the latest, so one that is never
/// ended hides no more than that.
// `anstream`'s `StripBytes` drops invalid bytes, keeps the controls from U+0080 to
// U+009F, and lets an unended sequence take the rest of the output, so this uses
// the state table below it.
#[derive(Debug, Clone, Default)]
pub(super) struct Cleaner {
    state: State,
    // The last byte was `C1_LEAD`, which is not read yet.
    lead: bool,
    // The last byte read was removed.
    gap: bool,
    removed: bool,
}

// The first of the two bytes that UTF-8 writes U+0080 to U+00BF in. Up to U+009F
// each is a control character that means an `ESC` and the character 0x40 below it.
const C1_LEAD: u8 = 0xC2;

impl Cleaner {
    /// What is left of `bytes`, the next piece.
    pub(super) fn clean<'a>(&mut self, bytes: &'a [u8]) -> Cow<'a, [u8]> {
        let is_plain = |&byte: &u8| match byte {
            b'\n' | b'\r' | b'\t' => true,
            C1_LEAD | 0x7F => false,
            byte => byte >= b' ',
        };
        if self.state == State::Ground && !self.lead && !self.gap && bytes.iter().all(is_plain) {
            return Cow::Borrowed(bytes);
        }
        let mut kept = Vec::with_capacity(bytes.len() + 1);
        for &byte in bytes {
            if std::mem::take(&mut self.lead) {
                if (0x80..0xA0).contains(&byte) {
                    self.keeps(ESC);
                    self.keeps(byte - 0x40);
                    continue;
                }
                if self.keeps(C1_LEAD) {
                    kept.push(C1_LEAD);
                }
            }
            if byte == C1_LEAD {
                self.lead = true;
            } else if self.keeps(byte) {
                kept.push(byte);
            }
        }
        Cow::Owned(kept)
    }

    /// What is left of the input once it has ended, beyond what
    /// [`clean`](Self::clean) gave.
    pub(super) fn finish(&mut self) -> &'static [u8] {
        if std::mem::take(&mut self.lead) && self.keeps(C1_LEAD) {
            &[C1_LEAD]
        } else {
            &[]
        }
    }

    /// Whether anything was removed so far.
    pub(super) fn removed(&self) -> bool {
        self.removed
    }

    // Reads `byte` and says whether it stays.
    fn keeps(&mut self, byte: u8) -> bool {
        let keeps = if byte == b'\n' {
            self.state = State::Ground;
            true
        } else if byte.is_ascii() {
            let (next, action) = state_change(self.state, byte);
            if next != State::Anywhere {
                self.state = next;
            }
            match action {
                Action::Print => byte != 0x7F,
                Action::Execute => b"\r\t".contains(&byte),
                _ => false,
            }
        } else {
            // The table reads single bytes from 0x80 on as controls, and in UTF-8
            // they are part of a character.
            //
            // What is removed ends with a whole character, so a byte after it that
            // continues one is not UTF-8. Kept, it would join the bytes before the
            // removed part, and `C2 07 9B` would leave the control U+009B.
            let continues = (0x80..0xC0).contains(&byte);
            self.state == State::Ground && !(self.gap && continues)
        };
        self.gap = !keeps;
        self.removed |= !keeps;
        keeps
    }
}

/// What a [`Cleaner`] leaves of one line, and where it stood in the line.
pub(super) struct CleanLine {
    /// What is left.
    pub(super) text: String,
    /// Where in the line the character of each byte of `text` starts.
    pub(super) origins: Vec<usize>,
    /// Where the last escape sequence starts, when the line ends inside it.
    pub(super) unended: Option<usize>,
}

impl CleanLine {
    /// Cleans `line`.
    pub(super) fn of(line: &str) -> Self {
        let mut cleaner = Cleaner::default();
        let mut text = String::with_capacity(line.len());
        let mut origins = Vec::with_capacity(line.len());
        let mut sequence = None;
        for (start, c) in line.char_indices() {
            // Any of these starts a sequence, also inside another one.
            if c == '\u{1b}' || ('\u{80}'..'\u{a0}').contains(&c) {
                sequence = Some(start);
            }
            let bytes = &line.as_bytes()[start..start + c.len_utf8()];
            // A character is kept or removed whole.
            if !cleaner.clean(bytes).is_empty() {
                text.push(c);
                origins.resize(text.len(), start);
            }
        }
        Self {
            text,
            origins,
            unended: sequence.filter(|_| cleaner.state != State::Ground),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Cleans `text` in pieces of `step` bytes, and says whether anything went.
    fn cleaned(text: &[u8], step: usize) -> (Vec<u8>, bool) {
        let mut cleaner = Cleaner::default();
        let mut kept = Vec::new();
        for piece in text.chunks(step) {
            kept.extend_from_slice(&cleaner.clean(piece));
        }
        kept.extend_from_slice(cleaner.finish());
        (kept, cleaner.removed())
    }

    #[test]
    fn only_what_shows_is_left_however_the_text_arrives() {
        let cases: [(&[u8], &[u8]); 19] = [
            (b"a\nb\r\nc\td", b"a\nb\r\nc\td"),
            (
                "\u{E9}t\u{E9} \u{B0}\u{A0}\u{65E5}\u{1F600}".as_bytes(),
                "\u{E9}t\u{E9} \u{B0}\u{A0}\u{65E5}\u{1F600}".as_bytes(),
            ),
            // Bytes that are not UTF-8 stay, a last one that starts a character too.
            (b"a\xFFb\x9Bc\xC2d\xE6\x97", b"a\xFFb\x9Bc\xC2d\xE6\x97"),
            (b"a\xC2", b"a\xC2"),
            (b"a\xC2\xC2\xA9", b"a\xC2\xC2\xA9"),
            (b"a\0\x07\x08\x0B\x0C\x7Fb", b"ab"),
            (b"a\x1B[1;31mb\x1B[0mc", b"abc"),
            // A character right after a removed part is whole.
            (
                "a\x1B[1m\u{E9}\x07\u{65E5}b".as_bytes(),
                "a\u{E9}\u{65E5}b".as_bytes(),
            ),
            (b"a\x1B[?25lb\x1B(Bc\x1B7d", b"abcd"),
            (b"a\x1B]0;title\x07b", b"ab"),
            (b"a\x1B]8;;https://x/\x1B\\b", b"ab"),
            (b"a\x1BPq data\x1B\\b", b"ab"),
            ("a\x1B]0;titl\u{E9}\x07b".as_bytes(), b"ab"),
            // The controls from U+0080 on.
            ("a\u{9B}31mb\u{85}c".as_bytes(), b"abc"),
            ("a\u{9D}0;title\u{9C}b".as_bytes(), b"ab"),
            // One that never ends takes the rest of its line.
            (b"a\x1B]0;title\nb", b"a\nb"),
            (b"a\x1B[31\nb", b"a\nb"),
            (b"a\x1B", b"a"),
            (b"a\x1B]0;\xC2", b"a"),
        ];
        for (text, left) in cases {
            for step in [1, 2, 3, 100] {
                let (kept, removed) = cleaned(text, step);
                let case = text.escape_ascii();
                assert_eq!(
                    kept.escape_ascii().to_string(),
                    left.escape_ascii().to_string(),
                    "{case}"
                );
                assert_eq!(removed, text != left, "{case}");
            }
        }
    }

    // Removing what stands between two bytes never joins them into a character, so
    // whatever the bytes are, the text they decode to is what cleaning the decoded
    // input leaves, and no control character but a line break, a carriage return
    // or a tab is in it. A byte that is not UTF-8 decodes to U+FFFD or is gone.
    #[test]
    fn what_is_left_of_any_bytes_holds_no_control_character() {
        const BYTES: &[u8] = b"\xC2\x9B\x80\xE2\xAE\x07\x1B[]m\\\n";
        let text_of = |bytes: &[u8]| {
            let mut text = String::from_utf8_lossy(bytes).into_owned();
            text.retain(|c| c != char::REPLACEMENT_CHARACTER);
            text
        };
        for len in 1..=5 {
            for mut n in 0..BYTES.len().pow(len) {
                let bytes: Vec<u8> = (0..len)
                    .map(|_| {
                        let byte = BYTES[n % BYTES.len()];
                        n /= BYTES.len();
                        byte
                    })
                    .collect();
                let decoded = String::from_utf8_lossy(&bytes);
                let expected = text_of(&cleaned(decoded.as_bytes(), 100).0);
                assert!(!expected.contains(|c: char| c.is_control() && c != '\n'));
                for step in [1, 100] {
                    let kept = text_of(&cleaned(&bytes, step).0);
                    assert_eq!(kept, expected, "{} by {step}", bytes.escape_ascii());
                }
            }
        }
    }
}
