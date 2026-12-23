//! Redacting credentials out of text selfie forwards.
//!
//! A command that fails while contacting a remote often names its URL, and a
//! URL can carry a credential before its host:
//!
//! ```text
//! fatal: could not read Password for 'http://<token>@127.0.0.1:8731': terminal prompts disabled
//! ```
//!
//! [`BoundedText`](super::BoundedText) redacts everything it is built from
//! through this module, and [`redact_urls`] is for text that is not bounded.

use std::{borrow::Cow, net::Ipv6Addr, ops::Range};

use memchr::{memchr, memchr_iter, memmem, memrchr};
use selfie_escape::{Sgr, escape_with};

use super::clean::{CleanLine, Cleaner};

/// What replaces a credential.
const REDACTION: &[u8] = b"***";

/// The longest word redacted whole, in bytes. A longer one that may hold a
/// credential is replaced before it ends.
// Longer than any credential a server takes.
pub const LONGEST_WORD: usize = 8 * 1024;

/// Where a [`Redactor`] writes: bytes appended in order.
pub(super) trait Sink {
    /// Append `bytes`.
    fn push(&mut self, bytes: &[u8]);
}

impl Sink for Vec<u8> {
    fn push(&mut self, bytes: &[u8]) {
        self.extend_from_slice(bytes);
    }
}

/// Removes the escape sequences and control characters of what is pushed to it,
/// and then replaces two things in each whitespace-delimited word:
///
/// - what stands before the last `@` between a `://` and the next `/`, `?` or `#`,
///   or before the last `@` of the word when neither an `@` nor a plain host and
///   port stands there;
/// - the user of a `user@host:path`, unless it holds a `/` or a `:`.
///
/// Nothing else is replaced. `docs/package-files.md` has the table of what is
/// replaced and what is kept, and a test reads that table.
///
/// The bytes can arrive in pieces cut anywhere, inside a credential included,
/// and the output is the same as for one piece. The input need not be UTF-8.
// Neither rule needs a valid host or URL to hide something, so text no parser
// accepts is still hidden. `gix::url` refuses a URL with an invalid byte, a `%` with no
// digits after it or a quote after its port, and the last is how git prints one.
//
// The text is cleaned here so that no caller can redact first and clean second: a
// color inside `https://` hides the URL from the redaction and not from a reader.
#[derive(Clone)]
pub(super) struct Redactor<S> {
    cleaner: Cleaner,
    // Output no later byte can change.
    out: S,
    // The word being read, less than `LONGEST_WORD` bytes between pushes.
    held: Vec<u8>,
    // The last two bytes read, which can precede this piece.
    last: [u8; 2],
    replaced: bool,
}

impl<S: Sink> Redactor<S> {
    /// Redact into `out`, which must be empty.
    pub(super) fn new(out: S) -> Self {
        Self {
            cleaner: Cleaner::default(),
            out,
            held: Vec::new(),
            last: [0; 2],
            replaced: false,
        }
    }

    /// Redact the next piece of the input.
    pub(super) fn push(&mut self, bytes: &[u8]) {
        let cleaned = self.cleaner.clean(bytes);
        self.read(&cleaned);
    }

    // Redact the next piece of the cleaned input.
    fn read(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let room = bytes.len().min(LONGEST_WORD - self.held.len());
            let word_end = first_word_end(self.last, &bytes[..room]);
            let (taken, rest) = bytes.split_at(word_end.unwrap_or(room));
            bytes = rest;
            self.last = match *taken {
                [.., first, second] => [first, second],
                [byte] => [self.last[1], byte],
                [] => self.last,
            };
            if self.held.is_empty() && word_end.is_some() {
                self.replaced |= write_word(&mut self.out, taken);
                continue;
            }
            self.held.extend_from_slice(taken);
            if word_end.is_some() {
                self.settle(self.held.len());
            } else if self.held.len() == LONGEST_WORD {
                let Cut { release, hold } = cut_long(&self.held);
                self.settle(release);
                if let Some(hold) = hold {
                    self.held = hold;
                    self.replaced = true;
                }
            }
        }
    }

    /// Everything pushed so far, cleaned and redacted, taking the input to end
    /// there, and whether any of it was removed or replaced.
    pub(super) fn finish(mut self) -> (S, bool) {
        let rest = self.cleaner.finish();
        self.read(rest);
        self.settle(self.held.len());
        (self.out, self.replaced || self.cleaner.removed())
    }

    // Write out the first `len` bytes held, redacted as a word.
    fn settle(&mut self, len: usize) {
        self.replaced |= write_word(&mut self.out, &self.held[..len]);
        self.held.drain(..len);
    }

    /// What is settled, and how many bytes are held behind it.
    pub(super) fn settled(&self) -> (&S, usize) {
        (&self.out, self.held.len())
    }
}

// Write `word` with its credentials replaced, and say whether it holds any.
fn write_word(out: &mut impl Sink, word: &[u8]) -> bool {
    let (credentials, _) = read(&word[..word.len() - whitespace_at_end(word)]);
    let mut written = 0;
    for credential in &credentials {
        out.push(&word[written..credential.start]);
        out.push(REDACTION);
        written = credential.end;
    }
    out.push(&word[written..]);
    !credentials.is_empty()
}

const SCHEME_END: &[u8] = b"://";

// Whether `byte` separates a user from what a word holds before it.
fn is_delimiter(byte: u8) -> bool {
    b"=,;\"&?'(<[{|`#".contains(&byte)
}

// What of a word more text can still change.
#[derive(Debug, Clone, Copy)]
enum Open {
    // The URL whose `://` is here, up to the end, a password with a `/` included.
    Url(usize),
    // What may be a user, or a user and a host, from here to the end.
    User(usize),
    // At most a `:` or a `:/` here at the end, which can become a `://`.
    Rest(usize),
}

// The credentials in `word`, which holds no whitespace, in order and apart, and
// what of it is open if it has yet to end. An empty one (`https://@host`) has
// nothing to hide.
fn read(word: &[u8]) -> (Vec<Range<usize>>, Open) {
    let mut found = Vec::new();
    let mut start = 0;
    while let Some(len) = memmem::find(&word[start..], SCHEME_END) {
        let url = start + len;
        found.extend(users(word, start..url));
        let user = url + SCHEME_END.len();
        let authority = ends_authority(&word[user..]);
        let end = authority.map_or(word.len(), |len| user + len);
        // A `/`, `?` or `#` after anything but a host can be part of a password.
        let is_split = authority.is_some()
            && memchr(b'@', &word[user..end]).is_none()
            && !is_host(&word[user..end]);
        let last = memrchr(b'@', &word[user..if is_split { word.len() } else { end }]);
        if let Some(len) = last.filter(|&len| len > 0) {
            found.push(user..user + len);
        }
        if authority.is_none() || is_split {
            return (found, Open::Url(url));
        }
        // The `:` can be the one of another URL's `://`.
        start = end - usize::from(word[end - 1] == b':');
    }
    found.extend(users(word, start..word.len()));
    (found, open_text(word, start))
}

// Where the first `/`, `?` or `#` of `text` is, which ends a URL's authority.
fn ends_authority(text: &[u8]) -> Option<usize> {
    text.iter().position(|byte| b"/?#".contains(byte))
}

// Whether `authority`, which holds no `@`, is a host or a host and a port, or is
// empty as in `file:///`. In brackets only an IPv6 address is a host.
fn is_host(authority: &[u8]) -> bool {
    let (host, rest) = authority.split_at(host_len(authority));
    let is_name =
        |&byte: &u8| byte.is_ascii_alphanumeric() || !byte.is_ascii() || b".-_".contains(&byte);
    let is_port = |port: &[u8]| !port.is_empty() && port.iter().all(u8::is_ascii_digit);
    let is_known = match host.strip_prefix(b"[") {
        Some(address) => address
            .strip_suffix(b"]")
            .and_then(|address| std::str::from_utf8(address).ok())
            .is_some_and(|address| address.parse::<Ipv6Addr>().is_ok()),
        None => !host.is_empty() && host.iter().all(is_name),
    };
    authority.is_empty()
        || is_known && (rest.is_empty() || rest.strip_prefix(b":").is_some_and(is_port))
}

// The user of each `user@host:path` in the `text` of `word`, which holds no `://`.
fn users(word: &[u8], text: Range<usize>) -> impl Iterator<Item = Range<usize>> {
    let start = text.start;
    let text = &word[text];
    memchr_iter(b'@', text).filter_map(move |at| {
        let after = &text[at + 1..];
        let host = host_len(after);
        let has_path = host > 0 && after[host..].starts_with(b":") && after.len() > host + 1;
        let user = has_path.then(|| user_before(&text[..at]))??;
        Some(start + user..start + at)
    })
}

// What is open of the text of `word` from `start` on, which holds no `://`.
fn open_text(word: &[u8], start: usize) -> Open {
    let text = &word[start..];
    let before_host = memrchr(b'@', text).filter(|&at| {
        let after = &text[at + 1..];
        matches!(&after[host_len(after)..], b"" | b":" | b":/")
    });
    if let Some(user) = before_host
        .and_then(|at| user_before(&text[..at]))
        .or_else(|| user_before(text))
    {
        return Open::User(start + user);
    }
    Open::Rest(word.len() - scheme_end(text).len())
}

// The end of `text` that can become a `://`.
fn scheme_end(text: &[u8]) -> &[u8] {
    [b":/".as_slice(), b":"]
        .into_iter()
        .find(|end| text.ends_with(end))
        .unwrap_or_default()
}

// Where the user starts that an `@` right after `text` ends, which goes back to
// the delimiter before it. With a `/` in it the word is a file path, to `git` and
// `ssh` too. With a `:` in it `image:tag@sha256:<digest>` has the same shape.
fn user_before(text: &[u8]) -> Option<usize> {
    // A token can end in the `=` that pads Base64.
    let end = text.iter().rposition(|&byte| byte != b'=')? + 1;
    let before = text[..end]
        .iter()
        .rposition(|&byte| is_delimiter(byte) || b"/:".contains(&byte));
    match before {
        Some(before) if b"/:".contains(&text[before]) => None,
        before => {
            let start = before.map_or(0, |before| before + 1);
            (start < end).then_some(start)
        }
    }
}

// How long the host is that `text` starts with, an IPv6 address in its brackets
// included.
fn host_len(text: &[u8]) -> usize {
    if text.starts_with(b"[") {
        return memchr(b']', text).map_or(text.len(), |end| end + 1);
    }
    text.iter()
        .position(|&byte| is_delimiter(byte) || b":/@".contains(&byte))
        .unwrap_or(text.len())
}

// What to do with a word that is too long to keep and has yet to end.
struct Cut {
    // How much of it can be redacted without what follows.
    release: usize,
    // What to hold in place of the rest, when the rest may be a credential.
    // Without it, the rest is held as it is.
    hold: Option<Vec<u8>>,
}

// Where to cut `word`, the start of a word.
//
// What is held is what `read` finds open, with `***` for the credential, so an `@`
// still to come ends it as if nothing had been cut. An open part that starts late
// is held as it is, and the next cut releases it or replaces it, so a word that
// never ends is not read again and again.
fn cut_long(word: &[u8]) -> Cut {
    let (release, scheme) = match read(word).1 {
        Open::Url(at) => (at, SCHEME_END),
        Open::User(at) if memchr(b'@', &word[at..]).is_some() => (at, b"".as_slice()),
        // A user with no `@` after it yet is released when it is all of a long word,
        // or a line of dots would not show as it is drawn. That shows the start of
        // a user only when it is longer than any token.
        Open::User(at) => {
            let is_long = at == 0 && word.len() >= LONGEST_WORD / 2;
            return Cut {
                release: if is_long { word.len() } else { at },
                hold: None,
            };
        }
        Open::Rest(release) => {
            return Cut {
                release,
                hold: None,
            };
        }
    };
    let open = &word[release..];
    // The last `@` stays, since it can be the one before the host. When what is
    // after it is too long to keep, a `:` that ends the word stays with it.
    let end: [&[u8]; 2] = match memrchr(b'@', open).map(|at| &open[at..]) {
        Some(host) if host.len() < LONGEST_WORD / 2 => [host, b""],
        Some(_) => [b"@", scheme_end(open)],
        None => [b"", b""],
    };
    // What is past a `/` in a password stays past one.
    let slash: &[u8] = match scheme {
        SCHEME_END if ends_authority(&open[scheme.len()..]).is_some() => b"/",
        _ => b"",
    };
    Cut {
        release,
        hold: (release < LONGEST_WORD / 4)
            .then(|| [scheme, REDACTION, slash, end[0], end[1]].concat()),
    }
}

// How many bytes the whitespace character is long that `text` ends in, 0 when it
// ends in none. Unicode whitespace is up to three bytes long, and all of it ends
// a word.
fn whitespace_at_end(text: &[u8]) -> usize {
    match text.last() {
        Some(byte) if byte.is_ascii() => usize::from(char::from(*byte).is_whitespace()),
        _ => (2..=text.len().min(3))
            .find(|len| {
                std::str::from_utf8(&text[text.len() - len..])
                    .is_ok_and(|end| end.chars().all(char::is_whitespace))
            })
            .unwrap_or(0),
    }
}

// Where the first word of `text` ends, its whitespace included, when it does.
// `last` is what comes before `text`, which can hold the start of that
// whitespace.
fn first_word_end(mut last: [u8; 2], text: &[u8]) -> Option<usize> {
    let end = text.iter().position(|&byte| {
        let ends = whitespace_at_end(&[last[0], last[1], byte]) > 0;
        last = [last[1], byte];
        ends
    })?;
    Some(end + 1)
}

/// `text` as a [`Redactor`] writes it, borrowed when that changes nothing.
pub(super) fn redact(text: &[u8]) -> Cow<'_, [u8]> {
    let mut redactor = Redactor::new(Vec::with_capacity(text.len()));
    redactor.push(text);
    match redactor.finish() {
        (redacted, true) => Cow::Owned(redacted),
        (_, false) => Cow::Borrowed(text),
    }
}

// What a `Redactor` wrote for UTF-8 input. It removes whole characters and
// replaces whole ranges between ASCII bytes, so the result is UTF-8 and this
// loses nothing.
fn into_text(redacted: Vec<u8>) -> String {
    String::from_utf8_lossy(&redacted).into_owned()
}

/// `line`, one line of a file in a diff, with everything before an `@` that may be
/// a credential replaced with `***`, and its control characters but tabs shown as
/// escapes such as `\u{1b}`. None is removed, except inside what is replaced.
///
/// It hides what a [`Redactor`] hides and more: `user:secret@host`, and with it an
/// email address or a `package@version`.
// A credential is looked for in the cleaned text, where no sequence splits it, and
// replaced in `line` itself. One inside a sequence, such as the URL of a link, is
// not in the cleaned text, so `line` is searched as well. The escaped text is not:
// the `[` and the `{` of an escape would end a user there.
pub(super) fn redact_diff_line(line: &str) -> Cow<'_, str> {
    let is_escaped = |c: char| c.is_control() && c != '\t';
    if !line.contains(|c| c == '@' || is_escaped(c)) {
        return Cow::Borrowed(line);
    }
    let CleanLine { text, origins, .. } = CleanLine::of(line);
    // An `@` follows each credential, so its end has an origin.
    let mut hidden: Vec<_> = hidden_in_a_diff(text.as_bytes())
        .into_iter()
        .map(|found| origins[found.start]..origins[found.end])
        .collect();
    // One found both ways starts where the cleaned text says.
    let mut in_line = hidden_in_a_diff(line.as_bytes());
    in_line.retain(|found| {
        hidden
            .binary_search_by_key(&found.end, |known| known.end)
            .is_err()
    });
    hidden.extend(in_line);
    hidden.sort_by_key(|found| found.start);

    if hidden.is_empty() && !line.contains(is_escaped) {
        return Cow::Borrowed(line);
    }
    let mut shown = String::with_capacity(line.len());
    let mut read = 0;
    for found in hidden {
        if found.start >= read {
            shown += &escape_with(&line[read..found.start], is_escaped, Sgr::Escape);
            shown += "***";
        }
        read = read.max(found.end);
    }
    shown += &escape_with(&line[read..], is_escaped, Sgr::Escape);
    Cow::Owned(shown)
}

// What a diff hides in every word of `text`, in order and apart.
fn hidden_in_a_diff(text: &[u8]) -> Vec<Range<usize>> {
    let mut hidden: Vec<Range<usize>> = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let rest = &text[start..];
        let end = first_word_end([0; 2], rest).unwrap_or(rest.len());
        let word = &rest[..end - whitespace_at_end(&rest[..end])];
        // The two shapes reach past a `/` in a password, where the wider rule stops.
        let mut in_word = before_at_signs(word);
        in_word.extend(read(word).0);
        in_word.sort_by_key(|part| part.start);
        for part in in_word {
            let part = start + part.start..start + part.end;
            match hidden.last_mut() {
                Some(last) if part.start < last.end => last.end = last.end.max(part.end),
                _ => hidden.push(part),
            }
        }
        start += end;
    }
    hidden
}

// Everything in `word` that stands before an `@` and may be the user of an address,
// in order and apart. One starts with the word, after a `://`, and after a `=` or a
// `,` in a path. A `/` ends it.
//
// It asks nothing about what it hides. A rule that told `python@3.14` from a token
// would be a list of harmless texts, and show each credential nobody thought of.
fn before_at_signs(word: &[u8]) -> Vec<Range<usize>> {
    let mut found: Vec<Range<usize>> = Vec::new();
    let mut start = Some(0);
    for (at, &byte) in word.iter().enumerate() {
        match (byte, start) {
            (b'@', Some(start)) if start < at => match found.last_mut() {
                // A password can hold an `@`.
                Some(last) if last.start == start => last.end = at,
                _ => found.push(start..at),
            },
            (b'/', _) => start = word[..at].ends_with(b":/").then_some(at + 1),
            (b'=' | b',', None) => start = Some(at + 1),
            _ => {}
        }
    }
    found
}

/// `text` with every credential in a URL or a `user@host:path` replaced with
/// `***`, the user name included, and its escape sequences and control characters
/// removed. Line breaks, carriage returns and tabs stay.
///
/// Use it to show a command's output as it runs. For a report of a failure, use
/// [`BoundedText`](super::BoundedText), which redacts the same way and limits
/// the length. Never build content from the result.
///
/// Pass a whole line. The rest of a URL cut in two may not be recognized, so for
/// text that is still arriving, ask [`LineCut::of`] where to cut it and
/// [`open_word_start`] how much of it to show.
#[must_use]
pub fn redact_urls(text: &str) -> Cow<'_, str> {
    match redact(text.as_bytes()) {
        Cow::Borrowed(_) => Cow::Borrowed(text),
        Cow::Owned(redacted) => Cow::Owned(into_text(redacted)),
    }
}

// The shortest word taken for a token before its `@` arrives. A shorter one is
// almost always just a word, and no service issues tokens this short.
const SHORTEST_TOKEN: usize = 20;

/// Where the last word of `text` starts, when text that has yet to arrive could
/// make part of that word a credential.
///
/// It is for text that is shown until the rest arrives, so it answers `None` for
/// a short word with no `@` and no `://` in it, which almost always turns out
/// harmless.
#[must_use]
pub fn open_word_start(text: &str) -> Option<usize> {
    let start = last_word_start(text);
    let word = &text.as_bytes()[start..];
    let is_open = match read(word).1 {
        Open::Url(_) => true,
        Open::User(user) => {
            word.len() - user >= SHORTEST_TOKEN || memchr(b'@', &word[user..]).is_some()
        }
        Open::Rest(_) => false,
    };
    is_open.then_some(start)
}

// Where the last word of `text` starts, which is its end after whitespace.
fn last_word_start(text: &str) -> usize {
    text.trim_end_matches(|c: char| !c.is_whitespace()).len()
}

/// What to do with a line that is still arriving and is too long to keep.
#[derive(Debug, PartialEq, Eq)]
pub enum LineCut {
    /// Forget this many bytes of it, which a carriage return has since redrawn.
    Drop(usize),
    /// Give this many bytes of it to [`RedactedText::new`], and keep the rest. No
    /// credential and no escape sequence is split there. The rest can be too long
    /// as well.
    At(usize),
    /// Show none of it, since it may hold a credential that has yet to end, and
    /// keep this shorter text in its place. What arrives next is added to it.
    Hold(String),
}

impl LineCut {
    /// Decides for `line`, the start of a line as the command wrote it. The cut is
    /// before the last word, or in it when it is the only one.
    // The decision is made on the text the redaction will read. What is held is that
    // text too, so escape sequences never add up.
    #[must_use]
    pub fn of(line: &str) -> Self {
        let CleanLine {
            text,
            origins,
            unended,
        } = CleanLine::of(line);
        if let Some(last) = text.trim_end_matches('\r').rfind('\r') {
            return Self::Drop(origins[last + 1]);
        }
        let word_start = last_word_start(&text);
        let (release, held) = if word_start > 0 {
            (word_start, String::new())
        } else {
            let Cut { release, hold } = cut_long(text.as_bytes());
            match hold {
                // What comes before the credential, such as the `https` of its URL,
                // stays with it, so that they show on one line. It is cut beside an
                // ASCII byte, so it is still text.
                Some(hold) => (0, text[..release].to_string() + &into_text(hold)),
                None if release == 0 => (0, text.clone()),
                None => (release, String::new()),
            }
        };
        let unended = unended.unwrap_or(line.len());
        // A line that shows nothing is not worth printing.
        if held.is_empty() && !text.is_empty() {
            let cut = origins.get(release).map_or(unended, |&at| at);
            // Nothing comes before a sequence at the start, and a cut of nothing
            // would be asked for again.
            if cut > 0 {
                return Self::At(cut);
            }
        }
        // The first two characters of a sequence say how it ends, so the rest, which
        // shows nowhere, is dropped and a title that never ends takes no room.
        let sequence: String = line[unended..].chars().take(2).collect();
        Self::Hold(held + &sequence)
    }
}

/// One line of a command's output with the credentials in it replaced and its
/// escape sequences removed, as [`redact_urls`] does.
// Holding one proves the text was cleaned and redacted, so a field of this type
// cannot be filled with raw output.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RedactedText(String);

impl RedactedText {
    /// Redacts `text`, which must be whole.
    #[must_use]
    pub fn new(text: &str) -> Self {
        Self(redact_urls(text).into_owned())
    }

    /// The text without the whitespace around it.
    #[must_use]
    pub fn trimmed(&self) -> Self {
        Self(self.0.trim().to_owned())
    }
}

impl AsRef<str> for RedactedText {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_common::{FIXTURE_TOKEN, assert_secret_free};

    // Redacts `text` whole, and holds every way of cutting it in two, and one
    // byte at a time, to the same answer.
    fn redact_credentials(text: &str) -> String {
        let whole = redact(text.as_bytes()).into_owned();
        let in_pieces = |pieces: &[&[u8]]| {
            let mut redactor = Redactor::new(Vec::new());
            for piece in pieces {
                redactor.push(piece);
            }
            redactor.finish().0
        };
        for at in 0..=text.len() {
            let (before, after) = text.as_bytes().split_at(at);
            assert_eq!(in_pieces(&[before, after]), whole, "cut at {at}: {text}");
        }
        let bytes: Vec<&[u8]> = text.as_bytes().chunks(1).collect();
        assert_eq!(in_pieces(&bytes), whole, "byte by byte: {text}");
        String::from_utf8(whole).expect("redacting text gives text")
    }

    // What a failed pin of an uncovered shape asks for.
    const UPDATE: &str = "if this now redacts, update docs/package-files.md";

    // git 2.50.1's own output, verbatim, for remotes whose URL carries a token as
    // its user name, which is what `gh auth setup-git` writes, and the lines it
    // prints without one. The quote after the port is git's.
    const GIT_MESSAGES: [(&str, &str); 8] = [
        (
            "fatal: could not read Password for 'http://TOKEN@127.0.0.1:8731': \
             terminal prompts disabled",
            "fatal: could not read Password for 'http://***@127.0.0.1:8731': \
             terminal prompts disabled",
        ),
        (
            "fatal: could not read Password for 'http://TOKEN@[::1]:55036': \
             terminal prompts disabled",
            "fatal: could not read Password for 'http://***@[::1]:55036': \
             terminal prompts disabled",
        ),
        (
            "warning: URL 'https://one:TOKEN@host/r' uses plaintext credentials\n\
             fatal: could not read Password for 'https://TOKEN@other/r'\n",
            "warning: URL 'https://***@host/r' uses plaintext credentials\n\
             fatal: could not read Password for 'https://***@other/r'\n",
        ),
        (
            "fatal: Authentication failed for 'http://127.0.0.1:8731/o/r.git/'",
            "unchanged",
        ),
        (
            "fatal: unable to access 'https://127.0.0.1:1/o/r.git/': Failed to connect",
            "unchanged",
        ),
        ("error: failed to push some refs to 'origin'", "unchanged"),
        (
            "! [rejected]        main -> main (non-fast-forward)",
            "unchanged",
        ),
        (
            "git@github.com: Permission denied (publickey).",
            "unchanged",
        ),
    ];

    #[test]
    fn gits_own_messages_show_no_credential() {
        for (message, shown) in GIT_MESSAGES {
            let text = message.replace("TOKEN", FIXTURE_TOKEN);
            let shown = if shown == "unchanged" { message } else { shown };
            assert_eq!(redact_credentials(&text), shown);
        }
    }

    // The table in the user documentation is the rule, and its rows are these
    // cases.
    #[test]
    fn the_documented_table_is_the_rule() {
        let docs = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/package-files.md"
        ));
        let digest = "0123456789abcdef".repeat(4);
        let cell = |text: &str| text.trim().trim_matches('`').replace("<digest>", &digest);
        let rows: Vec<Vec<String>> = docs
            .lines()
            .skip_while(|line| !line.starts_with("| Text "))
            .skip(2)
            .take_while(|line| line.starts_with('|'))
            .map(|line| line.trim_matches('|').split('|').map(cell).collect())
            .collect();

        for row in &rows {
            let [text, output, in_diff] = row.as_slice() else {
                panic!("not a row: {row:?}");
            };
            let shown = |cell: &String| match cell.as_str() {
                "unchanged" => text.clone(),
                cell => cell.to_string(),
            };
            assert_eq!(redact_credentials(text), shown(output), "{text}");
            assert_eq!(redact_diff_line(text), shown(in_diff), "{text} in a diff");
            for around in ["(see ", "\u{A0}", "a@b "] {
                let text = format!("{around}{text} and more");
                assert_eq!(
                    redact_credentials(&text),
                    format!("{around}{} and more", shown(output))
                );
            }
        }
        let limit = format!("longer than {} KiB", LONGEST_WORD / 1024);
        assert!(docs.contains(&limit), "{limit}");
        // Both kinds of row were read.
        let unchanged = rows.iter().filter(|row| row[1] == "unchanged").count();
        assert!(unchanged >= 8 && rows.len() - unchanged >= 10, "{rows:?}");
    }

    // ─── Diffs ──────────────────────────────────────────────────────────────

    // A diff hides what stands before an `@` whatever it is, and a command's output
    // does not.
    #[test]
    fn a_diff_hides_more_than_a_commands_output() {
        for (text, in_diff) in [
            (
                "proxy = alice:s3cret@proxy.corp:8080",
                "proxy = ***@proxy.corp:8080",
            ),
            ("brew \"python@3.14\"", "brew ***@3.14\""),
            ("npm:python@3.14", "***@3.14"),
            ("me <me@example.com>", "me ***@example.com>"),
            ("a@b@c", "***@c"),
            ("a/b@c", "a/b@c"),
            ("a/b,c@d", "a/b,***@d"),
            ("a@b/x=c@d", "***@b/x=***@d"),
            ("a/b=c@d,e@f", "a/b=***@f"),
            ("a/x,https://u@h/p=q@r", "a/x,https://***@h/p=***@r"),
            ("@scope/pkg @host", "@scope/pkg @host"),
        ] {
            assert_eq!(redact_diff_line(text), in_diff);
            assert_eq!(redact_credentials(text), {
                text.replace("https://u@", "https://***@")
            });
        }
        // What the two shapes hide is hidden here too.
        for text in ["https://user:pa/ss@host", "https://u:p@s/x=t,https://a/s@h"] {
            assert_eq!(redact_diff_line(text), redact_credentials(text));
        }
        assert_eq!(
            redact_diff_line("https://user:pa/ss@host"),
            "https://***@host"
        );
    }

    // The two shapes hide some of these as well, so the wider rule is read alone.
    #[test]
    fn everything_before_an_at_sign_starts_after_a_scheme_or_a_word() {
        for (word, hidden) in [
            ("u:p@h", vec!["u:p"]),
            ("u@p@h", vec!["u@p"]),
            ("@h", vec![]),
            ("@h@i", vec!["@h"]),
            ("https://u@h", vec!["u"]),
            ("https:/u@h", vec![]),
            ("https://h/u@p", vec![]),
            ("a/b=c=d,e@f", vec!["c=d,e"]),
            ("a/b,c@d", vec!["c"]),
            ("a@b/c=d@e", vec!["a", "d"]),
        ] {
            let parts: Vec<&str> = before_at_signs(word.as_bytes())
                .into_iter()
                .map(|part| &word[part])
                .collect();
            assert_eq!(parts, hidden, "{word}");
        }
    }

    // Both rules find a part of the second word, one inside the other.
    #[test]
    fn what_a_diff_hides_is_in_order_and_apart() {
        assert_eq!(
            hidden_in_a_diff(b"a@b https://u:/x=a@b/c@d e@f"),
            [0..1, 12..22, 25..26]
        );
    }

    // ─── URLs ───────────────────────────────────────────────────────────────

    // No character but the three that end it cuts the authority short, valid in a
    // URL or not.
    #[test]
    fn no_character_of_a_password_hides_the_rest() {
        for odd in [
            "%40", "%zz", "^", "\"", "'", "<", "\\", "|", "é", "{", "]", ":", "@", "=", ",",
            "99999:",
        ] {
            let out = redact_credentials(&format!("https://user:a{odd}{FIXTURE_TOKEN}@host/r"));

            assert_eq!(out, "https://***@host/r", "{odd}");
        }
        let long = "k".repeat(LONGEST_WORD / 2);
        let out = redact(format!("https://{long}:{FIXTURE_TOKEN}@host/r").as_bytes()).into_owned();
        assert_eq!(out, b"https://***@host/r");
        // An empty one has nothing to hide.
        assert_eq!(redact_credentials("https://@host/r"), "https://@host/r");
    }

    // A URL can follow another in one word, whatever joins them.
    #[test]
    fn redacts_every_url_of_a_word() {
        for joiner in [
            ",", "=", ";", "|", "/", "(", "\"", "url.a=", "?next=", "#", ":", "",
        ] {
            for first in [
                "git+ssh://a.example/x",
                "https://a.example/https:",
                "https://b@a/",
            ] {
                let text = format!("{first}{joiner}ssh://{FIXTURE_TOKEN}@evil:p");
                let shown = first.replace("b@", "***@");
                assert_eq!(
                    redact_credentials(&text),
                    format!("{shown}{joiner}ssh://***@evil:p")
                );
            }
        }
        for (text, shown) in [
            // The `:` that ends an authority is the one of the next `://`.
            ("https://u@a,https://tok@b", "https://***@a,https://***@b"),
            // The first `/`, `?` or `#` ends one.
            ("https://a.example?u=me@b", "https://a.example?u=me@b"),
            ("https://a.example#me@b", "https://a.example#me@b"),
        ] {
            assert_eq!(redact_credentials(text), shown);
        }
    }

    // A `/`, a `?` or a `#` in a password hides no more of the word than a host
    // before it does.
    #[test]
    fn an_authority_that_is_no_host_is_hidden_to_the_last_at_sign() {
        for (text, shown) in [
            ("https://user:pa/ss@host", "https://***@host"),
            ("https://user:pa?ss@host", "https://***@host"),
            ("https://user:pa#ss@host", "https://***@host"),
            ("https://user:/ss@host/x", "https://***@host/x"),
            ("https://user:pa/s@s/s@host/x", "https://***@host/x"),
            ("https://$U:12/ss@host", "https://***@host"),
            ("https://user:12a/ss@host", "https://***@host"),
            ("https://:12/ss@host", "https://***@host"),
            ("https://[::1]x/ss@host", "https://***@host"),
            // Only a closed address in brackets is a host.
            ("https://[broken/ss@host", "https://***@host"),
            ("https://[/ss@host", "https://***@host"),
            ("https://[]/ss@host", "https://***@host"),
            ("https://[tok]/ss@host", "https://***@host"),
            ("https://[a]b]/ss@host", "https://***@host"),
            ("https://[[::1]/ss@host", "https://***@host"),
            ("https://[::1]:/ss@host", "https://***@host"),
            ("https://[::1]:80x/ss@host", "https://***@host"),
            // Fail closed: what follows a host is hidden with it.
            ("https://a.example,https://tok@b", "https://***@b"),
            // These are hosts, and one with no `@` after it has nothing to hide.
            ("https://host/pkg@latest/x", "https://host/pkg@latest/x"),
            ("https://host:8080/a@b", "https://host:8080/a@b"),
            ("https://[::1]:80/a@b", "https://[::1]:80/a@b"),
            (
                "https://h\u{E9}_a-b.example/a@b",
                "https://h\u{E9}_a-b.example/a@b",
            ),
            ("file:///a@b", "file:///a@b"),
            ("https://$HOST:$PORT/a", "https://$HOST:$PORT/a"),
        ] {
            assert_eq!(redact_credentials(text), shown);
        }
    }

    // Bytes that are not UTF-8 never join around a removed one, into a control that
    // a terminal reads as part of a sequence or into a space that ends a word.
    #[test]
    fn invalid_bytes_around_a_removed_one_do_not_join() {
        for (bytes, shown) in [
            (
                &b"https://user:TOKEN\xC2\x07\x85@host/x"[..],
                "https://***@host/x",
            ),
            (
                b"https://user:TOKEN\xE2\x07\x80\x83@host/x",
                "https://***@host/x",
            ),
            // With a character that shows between the `:` and the `//` it is no URL.
            (
                b"https:\xC2\x07\x9Bm//user@host/x",
                "https:\u{FFFD}m//user@host/x",
            ),
        ] {
            assert_eq!(String::from_utf8_lossy(&redact(bytes)), shown);
        }
    }

    // ─── user@host:path ─────────────────────────────────────────────────────

    #[test]
    fn a_user_needs_a_host_and_a_path_after_it() {
        for (text, shown) in [
            ("tok@[::1]:x", "***@[::1]:x"),
            ("a@b@h:x", "***@h:x"),
            ("tok@h\u{E9}.example:x", "***@h\u{E9}.example:x"),
            ("tok@$HOST:x", "***@$HOST:x"),
            ("'tok@host:x'", "'***@host:x'"),
            (r#"{"a":"tok@host:x"}"#, r#"{"a":"***@host:x"}"#),
            ("tok@a:x,tok@b:y", "***@a:x,***@b:y"),
            (
                "https://a.example/?u=x&next=tok@b:1",
                "https://a.example/?u=x&next=***@b:1",
            ),
            (
                "url.https://a.example/.insteadOf=tok@b:x",
                "url.https://a.example/.insteadOf=***@b:x",
            ),
            ("tok@b:x,https://a.example", "***@b:x,https://a.example"),
            ("tok@host:/srv/me@b/x", "***@host:/srv/me@b/x"),
            // Base64 ends in the `=` that pads it.
            ("a=dG9r==@host:x", "a=***@host:x"),
            ("tok@host:x,python@3.14", "***@host:x,python@3.14"),
            ("git@host:o/r.git@v1.2", "***@host:o/r.git@v1.2"),
            // An email address, also in a sentence and in a list.
            ("tok@host: denied", "tok@host: denied"),
            (
                "<me@a.example>,you@b.example",
                "<me@a.example>,you@b.example",
            ),
            // The `://` right after a host is a URL's.
            ("pkg@https://a.example/x.whl", "pkg@https://a.example/x.whl"),
            ("pkg@git+ssh://git@a/x", "pkg@git+ssh://***@a/x"),
            // Nothing stands before the `@`, or no host after it.
            ("npm:@scope:x", "npm:@scope:x"),
            ("@scope:x", "@scope:x"),
            ("==@host:x", "==@host:x"),
            ("a,@host:x", "a,@host:x"),
            ("me@a.example,b:x", "me@a.example,b:x"),
            ("tok@:x", "tok@:x"),
            // A package with a scope, a version or both.
            ("@scope/pkg@latest:x", "@scope/pkg@latest:x"),
            ("npm:@scope/pkg@1.2.3", "npm:@scope/pkg@1.2.3"),
            ("npm:a@^1.2,npm:b@1.2.3-rc.1", "npm:a@^1.2,npm:b@1.2.3-rc.1"),
        ] {
            assert_eq!(redact_credentials(text), shown);
        }
    }

    // A file path stays wherever it is in a word, and hides nothing before it.
    #[test]
    fn a_file_path_is_never_altered() {
        for path in [
            "/h/u@x/.a",
            "~/u@x/y",
            "/h/u@x:12:3",
            "./me@example.com:3",
            "a/h/u@x/.a",
            "file:///h/u@x:1",
            "http://localhost:8080/h/u@x:1",
            "/Users/me/GoogleDrive-me@example.com/notes",
            "/app/node_modules/@babel/core/lib/index.js:12:3",
            "/go/pkg/mod/golang.org/x/sys@v0.0.0-20220715151400-c0bba94af5f8/unix/x.go:83:16:",
        ] {
            for before in [
                "",
                "'",
                "dir=",
                "dir:",
                "a.txt:12:",
                r#"{"path":""#,
                r#"{"url":"https://a.example/","path":""#,
                "PATH=/a:",
            ] {
                let text = format!("{before}{path}");
                assert_eq!(redact_credentials(&text), text);
            }
            let text = format!("{FIXTURE_TOKEN}@host:x,{path}");
            assert_eq!(redact_credentials(&text), format!("***@host:x,{path}"));
        }
    }

    // ─── What a URL parser says ─────────────────────────────────────────────

    // The words of a generated corpus: every way to join a scheme, a user, a
    // host and what follows, some of them no parser accepts.
    fn corpus() -> Vec<String> {
        let long = "k".repeat(1100);
        let users = [
            "TOKEN",
            "u:TOKEN",
            "TOKEN:p",
            "u%40:TOKEN",
            "u:%zz TOKEN",
            "u:a@TOKEN",
            "u:\\TOKEN",
            "u:/TOKEN",
            "u:?TOKEN",
            "u:#TOKEN",
            "TOKEN==",
            &format!("{long}:TOKEN"),
            "",
            "u",
        ];
        let hosts = [
            "host",
            "a.example",
            "[::1]",
            "127.0.0.1",
            "h\u{E9}.example",
            "$HOST",
            "",
        ];
        let ends = [
            "", "/", "/o/r.git", ":22/x", ":99999/x", ":o/r", ":", "':", "?a=b@c", ":~/x",
        ];
        let mut words = Vec::new();
        for scheme in [
            "",
            "https://",
            "ssh://",
            "git+https://",
            "file://",
            "x-y://",
        ] {
            for user in users {
                for host in hosts {
                    for end in ends {
                        let at = if user.is_empty() { "" } else { "@" };
                        let word = format!("{scheme}{user}{at}{host}{end}");
                        words.push(word.replace("TOKEN", FIXTURE_TOKEN));
                    }
                }
            }
        }
        words
    }

    // Whether `gix` finds the token in the user or the password of `url`. It finds
    // nothing in what it takes for no URL.
    fn gix_finds_the_token(url: &str) -> bool {
        let holds = |part: Option<&str>| part.is_some_and(|part| part.contains(FIXTURE_TOKEN));
        gix::url::parse(url).is_ok_and(|url| holds(url.user()) || holds(url.password()))
    }

    // Whatever `gix` takes for a user or a password is hidden.
    #[test]
    fn a_credential_that_a_url_parser_finds_is_hidden() {
        let messages = GIT_MESSAGES.map(|(message, _)| message.replace("TOKEN", FIXTURE_TOKEN));
        let quoted = messages
            .iter()
            .flat_map(|message| message.split_whitespace())
            .map(|word| word.trim_matches('\'').to_string());
        let mut found = 0;
        for word in corpus().into_iter().chain(quoted) {
            if gix_finds_the_token(&word) {
                found += 1;
                let shown = redact_credentials(&word);
                assert_secret_free(&shown, FIXTURE_TOKEN, &word);
            }
        }
        assert!(found > 500, "{found} words");
    }

    // The words `gix` refuses, or finds no user in, and this hides all the same. A
    // rule that asked a parser first would show each of them.
    #[test]
    fn a_credential_that_a_url_parser_misses_is_hidden() {
        let long = "k".repeat(1100);
        for url in [
            // As git quotes one.
            "http://TOKEN@127.0.0.1:8731':",
            "https://u:%zzTOKEN@host/x",
            "https://u:\\TOKEN@host/x",
            "https://TOKEN@host:99999/x",
            "https://TOKEN@host:o/r",
            &format!("https://{long}:TOKEN@host/x"),
        ] {
            let url = url.replace("TOKEN", FIXTURE_TOKEN);
            assert!(!gix_finds_the_token(&url), "{url}");
            assert_secret_free(&redact_credentials(&url), FIXTURE_TOKEN, &url);
        }
    }

    // ─── Escape sequences ───────────────────────────────────────────────────

    // Text is read as a terminal would show it, wherever an escape sequence or a
    // control character is in a credential and wherever a read ends.
    #[test]
    fn an_escape_sequence_hides_no_credential() {
        for gap in [
            "\u{1b}[0m",
            "\u{1b}[1;31m",
            "\u{1b}[?25l",
            "\u{1b}]0;a b\u{7}",
            "\u{1b}]8;;https://x/\u{1b}\\",
            "\u{9b}0m",
            "\u{8}",
            "\u{b}",
            "\u{7f}",
            "\0",
        ] {
            for (text, shown) in [
                ("https://user:hunter2hunter2@host/p", "https://***@host/p"),
                ("get hunter2hunter2@host:path", "get ***@host:path"),
            ] {
                for at in 0..=text.len() {
                    let (before, after) = text.split_at(at);
                    let text = format!("{before}{gap}{after}");
                    assert_eq!(redact_credentials(&text), shown, "{text:?}");
                    assert_eq!(RedactedText::new(&text).as_ref(), shown, "{text:?}");
                }
            }
        }
    }

    // A sequence in a credential, or right before its `@`, is hidden with it, and
    // one anywhere else shows. Without it the line reads as if it had held none.
    #[test]
    fn an_escaped_line_hides_a_credential_and_no_other_sequence() {
        for gap in [
            "\u{1b}[0m",
            "\u{1b}[1;31m",
            "\u{1b}]0;a b\u{7}",
            "\u{1b}]8;;https://x/\u{1b}\\",
            "\u{9b}0m",
            "\u{b}",
            "\u{85}",
            "\0",
        ] {
            let escaped = escape_with(gap, char::is_control, Sgr::Escape);
            for (text, user, shown) in [
                ("https://user:hunter2@host/p", 8..20, "https://***@host/p"),
                ("get hunter2@host:p", 4..11, "get ***@host:p"),
                ("\u{E9} \u{E9}t\u{E9}@[::1]:p", 3..8, "\u{E9} ***@[::1]:p"),
            ] {
                for at in (0..=text.len()).filter(|&at| text.is_char_boundary(at)) {
                    let (before, after) = text.split_at(at);
                    let line = format!("{before}{gap}{after}");
                    let redacted = redact_diff_line(&line);
                    let is_inside = user.start < at && at <= user.end;
                    assert_eq!(redacted.contains(&*escaped), !is_inside, "{line:?}");
                    assert_eq!(redacted.replacen(&*escaped, "", 1), shown, "{line:?}");
                }
            }
        }
        for (line, shown) in [
            (
                "https:\u{1b}[0m//u:secret@host/p",
                "https:\\u{1b}[0m//***@host/p",
            ),
            ("se\u{1b}[1;31mcret@host:p", "***@host:p"),
            (
                "\u{1b}[1msecret\u{1b}[0m@host:path",
                "\\u{1b}[1m***@host:path",
            ),
            ("tok@\u{1b}[1mhost:p", "***@\\u{1b}[1mhost:p"),
            // One in a link, whose text has another.
            (
                "\u{1b}]8;;https://u:secret@h/\u{7}https://tok@h/\u{7}",
                "\\u{1b}]8;;https://***@h/\\u{7}https://***@h/\\u{7}",
            ),
            // Both searches find a part: the space in the sequence ends a word of the line.
            ("https://a\u{1b}]0;b@c d\u{7}e@host", "https://***@host"),
            ("a\tb\u{7}", "a\tb\\u{7}"),
        ] {
            assert_eq!(redact_diff_line(line), shown);
        }
    }

    // The first byte of a control character from U+0080 on is held until the next
    // one, and the last byte of the input has none.
    #[test]
    fn a_character_cut_short_at_the_end_stays() {
        let mut redactor = Redactor::new(Vec::new());
        redactor.push(b"a\xC2");

        assert_eq!(redactor.finish(), (b"a\xC2".to_vec(), false));
    }

    // ─── Long words and cuts ────────────────────────────────────────────────

    // Slides each kind of credential across every place a long word is read in
    // parts, whole and one byte at a time. The token after the bound is what an
    // `@` not yet read would have hidden.
    #[test]
    fn no_bound_shows_a_credential_that_crosses_it() {
        let credentials = [
            (format!("https://{FIXTURE_TOKEN}@host"), "***@host"),
            (format!("https://us@er:{FIXTURE_TOKEN}@host"), "***@host"),
            (format!("https://u:pa,{FIXTURE_TOKEN}@host"), "***@host"),
            (format!("https://u:pa/{FIXTURE_TOKEN}@host"), "***@host"),
            (format!("https://u:/er@x/{FIXTURE_TOKEN}@host"), "***@host"),
            (format!("{FIXTURE_TOKEN}@host:x"), "***@host:x"),
            (format!("us@er{FIXTURE_TOKEN}==@[::1]:x"), "***@[::1]:x"),
        ];
        for start in [
            "",
            "https://a",
            "https://u@",
            "https://a.example/",
            "a@b",
            "a/",
        ] {
            for (credential, hidden) in &credentials {
                for pad in LONGEST_WORD - 70..LONGEST_WORD + 5 {
                    let filler = "k".repeat(pad - start.len());
                    let text = format!("{start}{filler},{credential} end");
                    let whole = redact(text.as_bytes());

                    let shown = String::from_utf8_lossy(&whole);
                    let shown = &shown[shown.len().saturating_sub(200)..];
                    assert_secret_free(shown, FIXTURE_TOKEN, shown);
                    assert!(!shown.contains("er") && !shown.contains("pa,"), "{shown}");
                    assert!(shown.contains(hidden), "{start}, {pad}: {shown}");

                    let mut redactor = Redactor::new(Vec::new());
                    for byte in text.as_bytes().chunks(1) {
                        redactor.push(byte);
                        assert!(redactor.settled().1 < LONGEST_WORD);
                    }
                    assert!(redactor.finish().0 == *whole, "{start}, {pad}");
                }
            }
        }
    }

    // A possible credential too long to hold is replaced before it is known to be
    // one.
    #[test]
    fn a_possible_credential_past_the_limit_is_replaced() {
        let long = "k".repeat(3 * LONGEST_WORD);
        for (text, shown) in [
            (format!("https://{long}@host/r x"), "https://***@host/r x"),
            (
                format!("https://u:{long}@{long}@host x"),
                "https://***@host x",
            ),
            (format!("https://u:/{long}@host x"), "https://***@host x"),
            (
                format!("https://u:/{long}@a/{long}@host x"),
                "https://***@host x",
            ),
            (format!("a@{long}@host:r x"), "***@host:r x"),
            (format!("x=a@{long}@host:r x"), "x=***@host:r x"),
            // It turns out to be none.
            (format!("a@{long}/a x"), "***@k"),
            (format!("https://{long}/a x"), "https://***k"),
        ] {
            let redacted = redact(text.as_bytes()).into_owned();
            let redacted = String::from_utf8(redacted).unwrap();
            assert!(redacted.starts_with(shown), "{}", &redacted[..40]);
            assert!(redacted.len() < LONGEST_WORD + 20, "{}", redacted.len());
        }
        // So is one whose `@` is among what was read, and its host not.
        for len in LONGEST_WORD - 6..LONGEST_WORD {
            let text = format!("{}@host:x", "k".repeat(len));
            assert_eq!(redact(text.as_bytes()), &b"***@host:x"[..], "{len}");
        }
        // A word with no `@` and no `://` in it shows.
        for clean in [&long, &format!("/{long}")] {
            assert_eq!(redact(clean.as_bytes()), clean.as_bytes());
        }
    }

    // Cutting a line where `LineCut` says, wherever it stopped arriving, hides
    // what redacting it whole hides, and what is held stays short however much
    // arrives.
    #[test]
    fn a_cut_line_hides_every_credential() {
        let long = "k".repeat(LONGEST_WORD);
        // The cut is before the last word, which may be the start of a token.
        assert_eq!(
            LineCut::of(&format!("{long} {FIXTURE_TOKEN}")),
            LineCut::At(long.len() + 1)
        );
        for filler in ["", "k", &long] {
            for text in [
                format!("é get git+https://a@b:{filler}{FIXTURE_TOKEN}@host/a, then"),
                format!("https://{filler}{FIXTURE_TOKEN}@h"),
                format!("https://a.example/x,https://u:p,{filler}{FIXTURE_TOKEN}@h"),
                format!("https://a.example/{filler},https://u:{FIXTURE_TOKEN}@h"),
                format!("{FIXTURE_TOKEN}@h:x"),
                format!("get x={FIXTURE_TOKEN}@h:x"),
                format!("x=a@{filler}{FIXTURE_TOKEN}@h:x"),
            ] {
                let is_near_an_end = |at: usize| at < 80 || text.len() - at < 80;
                for at in (1..=text.len()).filter(|&at| text.is_char_boundary(at)) {
                    if !is_near_an_end(at) {
                        continue;
                    }
                    let mut shown = String::new();
                    let mut line = text[..at].to_string();
                    // What was held is cut again, as when more has arrived.
                    for _ in 0..2 {
                        match LineCut::of(&line) {
                            LineCut::Drop(_) => unreachable!("no carriage return"),
                            LineCut::At(cut) => {
                                shown.push_str(&redact_urls(&line[..cut]));
                                line.drain(..cut);
                                break;
                            }
                            LineCut::Hold(held) => {
                                assert!(held.len() < LONGEST_WORD / 2 + 20, "{held}");
                                line = held;
                            }
                        }
                    }
                    line.push_str(&text[at..]);
                    shown.push_str(&redact_urls(&line));

                    assert_secret_free(&shown, FIXTURE_TOKEN, &format!("cut at {at}: {text}"));
                    assert!(shown.contains("***@h"), "cut at {at}: {shown}");
                }
            }
        }
    }

    // One word that never ends, such as a line of compact JSON, is read a bounded
    // number of times and held in bounded memory, and each cut releases all of it
    // that is no credential, not a piece at a time.
    #[test]
    fn a_word_that_never_ends_is_cut_into_few_pieces() {
        for unit in [
            r#""key","#,
            r#""key":"value","#,
            r#"{"n":1},"#,
            r#""me@b.example","#,
            r#""tok@b:x","#,
            r#""https://a.example","#,
            ",/h/u@x",
            "/@scope/pkg,",
            "a@b",
            "k",
        ] {
            let text = unit.repeat(1024 * 1024 / unit.len());
            // Counts the pieces given out.
            struct Count(usize);
            impl Sink for Count {
                fn push(&mut self, _: &[u8]) {
                    self.0 += 1;
                }
            }
            let mut redactor = Redactor::new(Count(0));
            for piece in text.as_bytes().chunks(100) {
                redactor.push(piece);
                assert!(redactor.settled().1 < LONGEST_WORD);
            }
            let ats = text.matches('@').count();
            let written = redactor.finish().0.0;
            assert!(written <= 2 * ats + 300, "{unit}: {written} pieces");

            let mut line = String::new();
            let mut cuts = 0;
            for piece in text.as_bytes().chunks(100) {
                line.push_str(std::str::from_utf8(piece).unwrap());
                while line.len() >= LONGEST_WORD {
                    match LineCut::of(&line) {
                        LineCut::Drop(_) => unreachable!("no carriage return"),
                        LineCut::At(cut) => {
                            line.drain(..cut);
                            cuts += 1;
                        }
                        LineCut::Hold(held) => line = held,
                    }
                }
            }
            assert!(cuts <= 300, "{unit}: {cuts} cuts");
        }
    }

    // The cut is a place in the raw line, before a sequence that has yet to end, of
    // which only the start is held. A carriage return inside one redraws nothing.
    #[test]
    fn a_cut_is_made_around_the_sequences_of_the_raw_line() {
        let title = "k".repeat(LONGEST_WORD);
        for (line, cut) in [
            ("a\u{1b}[1mb \u{1b}[0mtok".to_string(), LineCut::At(11)),
            ("a b\u{1b}]0;x".to_string(), LineCut::At(2)),
            ("a \u{1b}]0;x".to_string(), LineCut::At(2)),
            ("\u{1b}[1m".to_string(), LineCut::Hold(String::new())),
            (format!("\u{1b}]0;{title}"), LineCut::Hold("\u{1b}]".into())),
            (format!("\u{9d}0;{title}"), LineCut::Hold("\u{9d}0".into())),
            (
                format!("\u{1b}]0;{title}\u{1b}"),
                LineCut::Hold("\u{1b}".into()),
            ),
            ("\u{1b}[1\t".to_string(), LineCut::Hold("\u{1b}[".into())),
            // The rest is `:` and the sequence, which a `//` can still follow.
            (format!("https:\u{1b}_{title}"), LineCut::At(5)),
            (
                format!("https://us\u{1b}[1mer:\u{1b}X{title}"),
                LineCut::Hold("https://***\u{1b}X".into()),
            ),
            ("1%\r\u{1b}[1m2%\r\u{1b}[0m".to_string(), LineCut::Drop(7)),
            ("https:\u{1b}]0;a\rb\u{7}//u".to_string(), {
                LineCut::Hold("https://***".into())
            }),
        ] {
            assert_eq!(LineCut::of(&line), cut, "{:?}", &line[..line.len().min(40)]);
        }
    }

    // The `:` after a host is what makes the text before its `@` a user, and it
    // can be the start of a `://` too, so a cut near it loses neither.
    #[test]
    fn a_cut_after_a_colon_loses_nothing() {
        let long = "k".repeat(LONGEST_WORD);
        for before in ["", "x=", "/", "a:", "https://a.example/"] {
            for text in [
                format!("{FIXTURE_TOKEN}@host:x"),
                format!("{FIXTURE_TOKEN}@[::1]:x"),
                format!("a/https://{FIXTURE_TOKEN}@host"),
                format!("https://a/https://{FIXTURE_TOKEN}@host"),
            ] {
                for at in 1..text.len() {
                    // The first read ends `at` bytes into `text`.
                    let filler = &long[..LONGEST_WORD - before.len() - at - 1];
                    let text = format!("{before}{filler},{text}");
                    let shown = String::from_utf8(redact(text.as_bytes()).into_owned()).unwrap();
                    let end = &shown[shown.len() - 30..];
                    assert_secret_free(end, FIXTURE_TOKEN, &format!("{before}, {at}"));
                    assert!(end.contains("***@"), "{before}, {at}: {end}");
                }
            }
        }
    }

    #[test]
    fn a_word_that_may_still_become_a_credential_is_open() {
        for (text, start) in [
            ("get https://ghcr.io", Some(4)),
            ("get https://", Some(4)),
            ("get https://u:p@ho", Some(4)),
            ("get https://ghcr.io/x,https://u", Some(4)),
            ("get https://user:pa/x", Some(4)),
            ("get tok@ho", Some(4)),
            ("get tok@host:", Some(4)),
            ("get tok@[::1", Some(4)),
            ("get tok@host:x", None),
            ("get abcdefghijklmnopqrst", Some(4)),
            ("get x=abcdefghijklmnopqrst", Some(4)),
            ("get x=abcdefghijklmnopqrs", None),
            ("get /abcdefghijklmnopqrst", None),
            ("50% [00:12<1:02:34,", None),
            ("get https://ghcr.io/", None),
            ("get https://ghcr.io/abcdefghijklmnop", None),
            ("get https://ghcr.io ", None),
            ("Password:", None),
            ("", None),
        ] {
            assert_eq!(open_word_start(text), start, "{text}");
        }
    }

    // ─── What is shown, pinned so it stays stated ───────────────────────────

    // Asserting each miss keeps the documented list honest: widen the rule and
    // this fails.
    #[test]
    fn a_token_in_no_such_shape_is_not_covered() {
        for leaky in [
            format!("user:{FIXTURE_TOKEN}@host"),
            format!("user:{FIXTURE_TOKEN}@host:x"),
            format!("{FIXTURE_TOKEN}@host"),
            format!("{FIXTURE_TOKEN}@host/path"),
            format!("{FIXTURE_TOKEN}@github.com:"),
            format!("https://a.example/{FIXTURE_TOKEN}@b/c"),
            format!("https://user:12/{FIXTURE_TOKEN}@host"),
            format!("part/{FIXTURE_TOKEN}@host:x"),
            format!("'{FIXTURE_TOKEN}'@host:x"),
            format!(r"https:\/\/{FIXTURE_TOKEN}@host\/r"),
        ] {
            assert_eq!(redact_credentials(&leaky), leaky, "{UPDATE}");
        }
        for (leaky, shown) in [
            ("https://user:p@ss/tok@host", "https://***@ss/tok@host"),
            ("part,part@host:x", "part,***@host:x"),
        ] {
            assert_eq!(redact_credentials(leaky), shown, "{UPDATE}");
        }
        let long = "k".repeat(LONGEST_WORD);
        let shown = redact(format!("{long}kk@host:x").as_bytes()).into_owned();
        assert_eq!(shown, format!("{long}***@host:x").into_bytes(), "{UPDATE}");
    }

    #[test]
    fn whitespace_inside_a_credential_is_not_covered() {
        for space in [' ', '\u{A0}', '\u{2003}', '\u{3000}', '\t', '\r', '\n'] {
            for leaky in [
                format!("https://user:my{space}{FIXTURE_TOKEN}@host"),
                format!("https://user:{FIXTURE_TOKEN}{space}@host/r"),
            ] {
                assert_eq!(redact_credentials(&leaky), leaky, "{UPDATE}");
            }
        }
        // These end in the same last byte as one of the spaces above.
        for letter in ['\u{E0}', '\u{2083}'] {
            let out = redact_credentials(&format!("https://user:my{letter}{FIXTURE_TOKEN}@host/r"));
            assert_eq!(out, "https://***@host/r");
        }
    }

    // A command's output need not be UTF-8, and the credential in it still goes.
    #[test]
    fn invalid_bytes_around_a_credential_do_not_hide_it() {
        let text = [
            b"\xFF\xC3 https://u:\xFE",
            FIXTURE_TOKEN.as_bytes(),
            b"\xE2@ho\xFFst/r\xE2",
        ]
        .concat();

        assert_eq!(
            redact(&text),
            b"\xFF\xC3 https://***@ho\xFFst/r\xE2".as_slice()
        );
    }
}
