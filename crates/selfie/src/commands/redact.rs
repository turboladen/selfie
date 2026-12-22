//! Redacting URL credentials out of text selfie forwards.
//!
//! A command that fails while contacting a remote often names its URL, and a
//! URL can carry a credential in its userinfo:
//!
//! ```text
//! fatal: could not read Password for 'http://<token>@127.0.0.1:8731': terminal prompts disabled
//! ```
//!
//! [`BoundedText`](super::BoundedText) redacts everything it is built from
//! through this module.

use std::borrow::Cow;

/// What replaces a userinfo component.
pub(super) const REDACTION: &[u8] = b"***";

/// Where a [`Redactor`] writes: bytes appended in order.
pub(super) trait Sink {
    /// Append `bytes`.
    fn push(&mut self, bytes: &[u8]);

    /// Move everything in `held` to the end of this sink, leaving `held` empty.
    fn take_from(&mut self, held: &mut Self);

    /// Drop everything written so far.
    fn clear(&mut self);

    /// Whether nothing has been written since the start or the last `clear`.
    fn is_empty(&self) -> bool;
}

impl Sink for Vec<u8> {
    fn push(&mut self, bytes: &[u8]) {
        self.extend_from_slice(bytes);
    }

    fn take_from(&mut self, held: &mut Self) {
        self.append(held);
    }

    fn clear(&mut self) {
        Vec::clear(self);
    }

    fn is_empty(&self) -> bool {
        Vec::is_empty(self)
    }
}

/// Whether the text since the last `/` or whitespace can be a userinfo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Span {
    /// No authority can have begun in it.
    Closed,
    /// One may have begun, and an `@` would make what is held its userinfo.
    Open,
    /// An `@` ended a userinfo, whose replacement is already written.
    Redacted,
}

/// Replaces the userinfo component of every URL-like token in the bytes pushed
/// to it, both halves of it, wherever it appears.
///
/// | input                        | output                  |
/// |------------------------------|-------------------------|
/// | `scheme://user:pass@host/p`  | `scheme://***@host/p`   |
/// | `scheme://token@host/p`      | `scheme://***@host/p`   |
/// | `user@host:path` (scp-style) | `***@host:path`         |
/// | `user:pass@host`             | `***@host`              |
/// | `https://u:p@ss@host/r`      | `https://***@host/r`    |
/// | `https://user@host/a@b`      | `https://***@host/a@b`  |
///
/// The bytes can arrive in pieces cut anywhere, inside a credential included,
/// and the output is the same as for one piece. The input need not be UTF-8.
///
/// A token can hold more than one authority, and each is redacted. One may
/// begin at the start of a whitespace-delimited token, after `://`, and after
/// `=` or `,`.
///
/// # Not covered
///
/// A redaction that looks complete is worse than one whose edges are known, so
/// these are stated. Every gap but the first is pinned by a test of its own.
///
/// - A credential outside a userinfo: `Authorization: Bearer <token>`,
///   `?access_token=<token>`, a credential helper's echo. There is no `@` to
///   anchor on.
/// - Userinfo containing raw whitespace (`https://u:my pass@h/`). With the
///   whitespace immediately before the `@` the miss is total.
/// - Userinfo containing a raw `/` (`https://user:pa/ssTOKEN@host/r`), since
///   the authority ends at that `/`.
/// - An authority introduced by a path separator:
///   `https://host/a/b/<token>@evil:p`, and the protocol-relative
///   `//<token>@host/r.git`.
/// - A URL whose slashes are escaped, as JSON may write them
///   (`https:\/\/user:<token>@host`), since no `://` introduces its authority.
///
/// Over-redaction is accepted in the other direction. With no scheme everything
/// in the token before the `@` is taken for userinfo: `url.<token>@internal`
/// loses its `url.` prefix, `git@github.com` becomes `***@github.com`, and a
/// versioned package name such as `python@3.14` becomes `***@3.14`.
// Not a URL parser, and not `gix::Url`:
// - The input is free text, so the job is editing a span inside prose.
// - A parse-and-reserialize round trip rewrites the rest of the message, and
//   `gix-url` documents that round trip as lossy.
// - `gix::Url`'s redacting `Display` blanks `password` and leaves `user`
//   untouched. A token used as the username is a common shape, so it gives a
//   fix that passes a `user:pass` test and leaks every access token.
//
// Nothing decides which text before an `@` is harmless: that is an allowlist,
// and it fails open for every credential its author did not think of.
#[derive(Clone)]
pub(super) struct Redactor<S> {
    // Output no later byte can change.
    out: S,
    // Text an `@` would redact. It is everything since the authority's earliest
    // possible start, or since the last `@` once the span is `Redacted`.
    held: S,
    span: Span,
    // The last two bytes pushed, which can precede this piece.
    last: [u8; 2],
    replaced: bool,
}

impl<S: Sink> Redactor<S> {
    /// Redact into `out`. `held` is working space, and both must be empty.
    pub(super) fn new(out: S, held: S) -> Self {
        Self {
            out,
            held,
            span: Span::Open,
            last: [0; 2],
            replaced: false,
        }
    }

    /// Redact the next piece of the input.
    pub(super) fn push(&mut self, bytes: &[u8]) {
        // How much of `bytes` has been written.
        let mut written = 0;
        for (at, &byte) in bytes.iter().enumerate() {
            let last = self.last;
            self.last = [last[1], byte];
            match byte {
                b'@' if self.span != Span::Closed => {
                    self.write(&bytes[written..at]);
                    written = at;
                    self.end_userinfo();
                }
                // A `/` ends the authority and begins the path, unless it is the
                // last byte of a `://`, which introduces one. It is not among the
                // delimiters below: that would make every path segment a fresh
                // authority and rewrite `https://host/a@b` into `https://***b`,
                // destroying the host. The price is that an authority introduced
                // by a path separator is never seen.
                b'/' => {
                    let span = if last == *b":/" {
                        Span::Open
                    } else {
                        Span::Closed
                    };
                    self.release(span, &bytes[written..=at]);
                    written = at + 1;
                }
                // A URL gets embedded in a larger token after these, as in
                // `url.<base>.insteadOf=<url>`. Both are also legal unencoded
                // inside a userinfo, `=` being base64 padding, so one in an open
                // span never moves its start: that would emit the text before it
                // verbatim. The price is context, which is a diagnostic cost.
                b'=' | b',' if self.span == Span::Closed => {
                    self.write(&bytes[written..=at]);
                    written = at + 1;
                    self.span = Span::Open;
                }
                _ if ends_whitespace(last, byte) => {
                    self.release(Span::Open, &bytes[written..=at]);
                    written = at + 1;
                }
                _ => {}
            }
        }
        self.write(&bytes[written..]);
    }

    /// Everything pushed so far, redacted, taking the input to end there.
    pub(super) fn finish(mut self) -> S {
        self.release(Span::Closed, &[]);
        self.out
    }

    // Append bytes that change no state.
    fn write(&mut self, bytes: &[u8]) {
        if self.span == Span::Closed {
            self.out.push(bytes);
        } else {
            self.held.push(bytes);
        }
    }

    // Take what is held for a userinfo, which the `@` about to be written ends.
    // A second `@` before the authority ends takes the first with it, so a
    // password containing an `@` goes whole.
    fn end_userinfo(&mut self) {
        // An empty userinfo (`https://@host`) has nothing to hide, and rewriting
        // it to `***@host` would invent a credential that was never there.
        if self.held.is_empty() {
            return;
        }
        self.held.clear();
        if self.span == Span::Open {
            self.out.push(REDACTION);
            self.span = Span::Redacted;
            self.replaced = true;
        }
    }

    // Write out what is held and then `rest`, since no `@` can redact them any
    // more, and begin the next span as `span`.
    fn release(&mut self, span: Span, rest: &[u8]) {
        self.out.take_from(&mut self.held);
        self.out.push(rest);
        self.span = span;
    }

    /// Whether anything pushed so far has been replaced.
    pub(super) fn replaced(&self) -> bool {
        self.replaced
    }

    /// What is settled and what is held, in the order they were pushed.
    pub(super) fn sinks(&self) -> [&S; 2] {
        [&self.out, &self.held]
    }
}

// Whether `byte`, after the two bytes `last`, ends a whitespace character.
// Unicode whitespace is up to three bytes long, and all of it separates tokens.
fn ends_whitespace(last: [u8; 2], byte: u8) -> bool {
    if byte.is_ascii() {
        return char::from(byte).is_whitespace();
    }
    let is_whitespace = |bytes: &[u8]| {
        std::str::from_utf8(bytes).is_ok_and(|text| text.chars().all(char::is_whitespace))
    };
    is_whitespace(&[last[1], byte]) || is_whitespace(&[last[0], last[1], byte])
}

/// `text` with every userinfo a [`Redactor`] finds in it replaced, borrowed when
/// there is none.
pub(super) fn redact(text: &[u8]) -> Cow<'_, [u8]> {
    // Without an `@` there is no userinfo to find.
    if !text.contains(&b'@') {
        return Cow::Borrowed(text);
    }
    let mut redactor = Redactor::new(Vec::with_capacity(text.len()), Vec::new());
    redactor.push(text);
    if redactor.replaced() {
        Cow::Owned(redactor.finish())
    } else {
        Cow::Borrowed(text)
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
            let mut redactor = Redactor::new(Vec::new(), Vec::new());
            for piece in pieces {
                redactor.push(piece);
            }
            redactor.finish()
        };
        for at in 0..=text.len() {
            let (before, after) = text.as_bytes().split_at(at);
            assert_eq!(in_pieces(&[before, after]), whole, "cut at {at}: {text}");
        }
        let bytes: Vec<&[u8]> = text.as_bytes().chunks(1).collect();
        assert_eq!(in_pieces(&bytes), whole, "byte by byte: {text}");
        String::from_utf8(whole).expect("redacting text gives text")
    }

    // A credential that **contains the candidate delimiters**, which `FIXTURE_TOKEN`
    // does not. Base64 pads with `=`, so a very large class of real tokens
    // carries one by construction — and a rule preferring the tightest span
    // emits everything before that `=` verbatim. No test using `FIXTURE_TOKEN` alone
    // can see that class.
    const TOKEN_WITH_DELIMITERS: &str = "c2VjcmV0S2V5,MQ==dEs9Zx";

    // ─── Redaction: the shapes that must be covered ─────────────────────────

    #[test]
    fn redacts_a_user_and_password_userinfo() {
        let out = redact_credentials(&format!("https://someone:{FIXTURE_TOKEN}@host/repo.git"));

        assert_secret_free(&out, FIXTURE_TOKEN, "redacted text");
        assert_eq!(out, "https://***@host/repo.git");
    }

    // The shape that actually leaks. This is git 2.50.1's own output, verbatim,
    // from a non-interactive fetch against a remote whose URL carries a token
    // as its username — which is what `gh auth setup-git` writes.
    #[test]
    fn redacts_a_token_used_as_the_username() {
        let out = redact_credentials(&format!(
            "fatal: could not read Password for 'http://{FIXTURE_TOKEN}@127.0.0.1:8731': \
             terminal prompts disabled"
        ));

        assert_secret_free(&out, FIXTURE_TOKEN, "redacted text");
        assert_eq!(
            out,
            "fatal: could not read Password for 'http://***@127.0.0.1:8731': \
             terminal prompts disabled"
        );
    }

    // The same message over IPv6. Pinned because the bracketed host is what a
    // "simplification" that splits the authority on `:` to find the host would
    // break, and it would break silently.
    #[test]
    fn redacts_a_token_from_a_bracketed_ipv6_authority() {
        let out = redact_credentials(&format!(
            "fatal: could not read Password for 'http://{FIXTURE_TOKEN}@[::1]:55036': \
             terminal prompts disabled"
        ));

        assert_secret_free(&out, FIXTURE_TOKEN, "redacted text");
        assert_eq!(
            out,
            "fatal: could not read Password for 'http://***@[::1]:55036': \
             terminal prompts disabled"
        );
    }

    #[test]
    fn redacts_scp_style_userinfo() {
        assert_eq!(
            redact_credentials(&format!("{FIXTURE_TOKEN}@host:org/repo.git")),
            "***@host:org/repo.git"
        );
    }

    // Last `@` in the authority, not the first: a first-match rule leaves the
    // tail of the password (`ss`) behind.
    #[test]
    fn redacts_a_password_containing_an_at_sign() {
        let out = redact_credentials(&format!("https://user:p@{FIXTURE_TOKEN}@host/repo.git"));

        assert_secret_free(&out, FIXTURE_TOKEN, "redacted text");
        assert_eq!(out, "https://***@host/repo.git");
    }

    // …and scoped to the authority, not the whole token. `rfind` over the token
    // would yield `https://***b` and take the host with it.
    #[test]
    fn leaves_an_at_sign_in_the_path_alone_and_keeps_the_host() {
        assert_eq!(
            redact_credentials("https://someone@host/a@b"),
            "https://***@host/a@b"
        );
    }

    // Two URLs in one whitespace-delimited token, the first *without* a
    // credential. A scan that stops at the first authority returns this token
    // untouched and leaks the second credential in full.
    #[test]
    fn redacts_a_credential_url_embedded_after_a_path() {
        let out = redact_credentials(&format!(
            "https://host/redirect?to=https://user:{FIXTURE_TOKEN}@other/repo"
        ));

        assert_secret_free(&out, FIXTURE_TOKEN, "redacted text");
        assert_eq!(out, "https://host/redirect?to=https://***@other/repo");
    }

    // The same gap with a credential in *both* authorities. A scan that stops
    // after the first one redacts it and forwards the other.
    #[test]
    fn redacts_every_authority_in_a_single_token() {
        let out = redact_credentials(&format!(
            "https://proxy@host/https://user:{FIXTURE_TOKEN}@real/r.git"
        ));

        assert_secret_free(&out, FIXTURE_TOKEN, "redacted text");
        assert_eq!(out, "https://***@host/https://***@real/r.git");
    }

    // `url.<base>.insteadOf` is the standard way to inject a credential-bearing
    // remote, and its value is one token holding two URLs. A gix config error
    // echoing it is redacted here too.
    #[test]
    fn redacts_an_insteadof_style_configuration_value() {
        let out = redact_credentials(&format!(
            "url.https://x:{FIXTURE_TOKEN}@host/.insteadOf=https://host/"
        ));

        assert_secret_free(&out, FIXTURE_TOKEN, "redacted text");
        assert_eq!(out, "url.https://***@host/.insteadOf=https://host/");
    }

    // A credential in a *bare* authority that is followed, in the same token,
    // by an unrelated `scheme://`. Looking for a bare authority only in a token
    // that holds no `://` never examines this one.
    #[test]
    fn redacts_a_bare_authority_followed_by_a_later_scheme() {
        let out = redact_credentials(&format!(
            "{FIXTURE_TOKEN}@evil.example:https://good.example/"
        ));

        assert_secret_free(&out, FIXTURE_TOKEN, "redacted text");
        assert_eq!(out, "***@evil.example:https://good.example/");
    }

    // The same gap in its realistic dress: an scp-style `insteadOf` base, whose
    // value is a plain URL.
    //
    // Note the `url.` config-key prefix goes with the userinfo. A bare
    // authority has no scheme to anchor on, so the redaction can only start at
    // the token, and everything before the `@` is treated as userinfo. That is
    // the documented over-redaction tradeoff, and the safe direction: telling a
    // config-key prefix apart from a username means deciding which text before
    // an `@` is harmless, which is the fails-open guess this module refuses to
    // make.
    #[test]
    fn redacts_an_scp_style_insteadof_base() {
        let out = redact_credentials(&format!(
            "url.{FIXTURE_TOKEN}@internal:.insteadOf=https://host/"
        ));

        assert_secret_free(&out, FIXTURE_TOKEN, "redacted text");
        assert_eq!(out, "***@internal:.insteadOf=https://host/");
    }

    // The `insteadOf` value, after the `=`. Considering only `://`-introduced
    // authorities leaves this one unexamined.
    #[test]
    fn redacts_a_credential_in_an_insteadof_value() {
        let out = redact_credentials(&format!(
            "url.https://github.com/.insteadOf={FIXTURE_TOKEN}@github.com:"
        ));

        assert_secret_free(&out, FIXTURE_TOKEN, "redacted text");
        assert_eq!(out, "url.https://github.com/.insteadOf=***@github.com:");
    }

    // A second authority joined by a comma, the delimiter config dumps use. The
    // scan has to continue past the first authority to redact it.
    #[test]
    fn redacts_a_comma_joined_second_authority() {
        let out = redact_credentials(&format!("git+ssh://ok@host/x,{FIXTURE_TOKEN}@evil:p"));

        assert_secret_free(&out, FIXTURE_TOKEN, "redacted text");
        assert_eq!(out, "git+ssh://***@host/x,***@evil:p");
    }

    // A query parameter, covered by the same `=` delimiter.
    #[test]
    fn redacts_a_credential_in_a_query_parameter() {
        let out = redact_credentials(&format!("https://h/?u=x&next={FIXTURE_TOKEN}@evil:1"));

        assert_secret_free(&out, FIXTURE_TOKEN, "redacted text");
        // `x&next=` goes with the credential. Every byte of it is legal
        // userinfo under RFC 3986, so nothing distinguishes query context from
        // credential material; keeping it is a guess that leaks when wrong.
        assert_eq!(out, "https://h/?u=***@evil:1");
    }

    // An `=` inside the userinfo must not move the redaction's start past it,
    // which would emit most of the credential verbatim.
    #[test]
    fn a_delimiter_inside_the_userinfo_does_not_shorten_the_redaction() {
        let out = redact_credentials(&format!("https://user:{TOKEN_WITH_DELIMITERS}@host/r"));

        assert_secret_free(&out, TOKEN_WITH_DELIMITERS, "redacted text");
        assert_eq!(out, "https://***@host/r");
    }

    // The same, with the delimiter in a username rather than a password, and
    // reached through the scp-style candidate rather than the `://` one.
    #[test]
    fn a_delimiter_inside_an_scp_style_userinfo_does_not_shorten_the_redaction() {
        let out = redact_credentials(&format!("{TOKEN_WITH_DELIMITERS}@host:org/repo.git"));

        assert_secret_free(&out, TOKEN_WITH_DELIMITERS, "redacted text");
        assert_eq!(out, "***@host:org/repo.git");
    }

    // ─── The residual hole, pinned so it stays stated ───────────────────────

    // `/` is deliberately not a candidate delimiter, so an authority introduced
    // by a path separator is never examined. This is the direct price of
    // `leaves_an_at_sign_in_the_path_alone_and_keeps_the_host`: any rule that
    // catches this one also destroys that one's host. Asserting the miss keeps
    // the uncovered list honest — widen the rule and this fails, forcing the
    // prose to be updated rather than left overclaiming.
    #[test]
    fn an_authority_after_a_path_separator_is_not_covered() {
        for leaky in [
            format!("https://host/a/b/{FIXTURE_TOKEN}@evil:p"),
            format!("//{FIXTURE_TOKEN}@host/r.git"),
            format!("/{FIXTURE_TOKEN}@host:p"),
        ] {
            assert_eq!(
                redact_credentials(&leaky),
                leaky,
                "if this now redacts, update the `not covered` list in `Redactor`'s doc comment"
            );
        }
    }

    // Some JSON encoders write `/` as `\/`, and a tool that prints such JSON on
    // stderr prints the URL that way.
    #[test]
    fn a_url_with_json_escaped_slashes_is_not_covered() {
        let leaky = format!(r#"{{"url":"https:\/\/user:{FIXTURE_TOKEN}@host\/r"}}"#);

        assert_eq!(
            redact_credentials(&leaky),
            leaky,
            "if this now redacts, update the `not covered` list in `Redactor`'s doc comment"
        );
    }

    // The whitespace hole at its worst. With the whitespace immediately before
    // the `@`, the token holding the credential contains no `@` at all and
    // passes through byte for byte.
    #[test]
    fn whitespace_immediately_before_the_at_sign_misses_totally() {
        let leaky = format!("https://user:{FIXTURE_TOKEN}\n@host/r");

        assert_eq!(
            redact_credentials(&leaky),
            leaky,
            "if this now redacts, update the `not covered` list in `Redactor`'s doc comment"
        );
    }

    #[test]
    fn redacts_every_url_across_multiple_lines() {
        let out = redact_credentials(&format!(
            "warning: URL 'https://one:{FIXTURE_TOKEN}@host/r' uses plaintext credentials\n\
             fatal: could not read Password for 'https://{FIXTURE_TOKEN}@other/r'\n"
        ));

        assert_secret_free(&out, FIXTURE_TOKEN, "redacted text");
        assert_eq!(
            out,
            "warning: URL 'https://***@host/r' uses plaintext credentials\n\
             fatal: could not read Password for 'https://***@other/r'\n"
        );
    }

    // ─── Pieces, whitespace and bytes that are not text ─────────────────────

    // Unicode whitespace separates tokens as a space does, so what follows it
    // is a fresh authority, even in the path of a URL.
    #[test]
    fn unicode_whitespace_starts_a_token() {
        for space in ['\u{85}', '\u{A0}', '\u{2003}', '\u{3000}', '\t', '\u{B}'] {
            let out = redact_credentials(&format!("https://host/a{space}{FIXTURE_TOKEN}@evil:p"));

            assert_eq!(out, format!("https://host/a{space}***@evil:p"));
        }
        // The controls end in the same last byte as one of the spaces above.
        for letter in ['\u{E0}', '\u{2083}'] {
            let text = format!("https://host/a{letter}b@evil:p");
            assert_eq!(redact_credentials(&text), text);
        }
    }

    // A command's output need not be UTF-8, and the credential in it still goes.
    #[test]
    fn invalid_bytes_around_a_credential_do_not_hide_it() {
        let text = [
            b"\xFF\xC3 https://u:\xFE",
            FIXTURE_TOKEN.as_bytes(),
            b"\xE2@host/r\xE2",
        ]
        .concat();

        assert_eq!(redact(&text), b"\xFF\xC3 https://***@host/r\xE2".as_slice());
    }

    // ─── Redaction: the control against over-redaction ──────────────────────

    // git 2.50.1 already strips the userinfo from *this* message. It has to
    // come back byte-identical, or the tests above would still pass with a
    // redactor that simply blanked everything — and the error would stop being
    // diagnosable, which is the failure mode nobody notices until an incident.
    #[test]
    fn leaves_credential_free_git_output_byte_identical() {
        for line in [
            "fatal: Authentication failed for 'http://127.0.0.1:8731/o/r.git/'",
            "fatal: unable to access 'https://127.0.0.1:1/o/r.git/': Failed to connect",
            "error: failed to push some refs to 'origin'",
            "! [rejected]        main -> main (non-fast-forward)",
            "hint: Updates were rejected because the tip of your current branch is behind",
        ] {
            assert_eq!(redact_credentials(line), line, "rewrote a clean line");
        }
    }

    // An empty userinfo is not a credential, and rewriting it to `***@host`
    // would invent one.
    #[test]
    fn leaves_an_empty_userinfo_alone() {
        assert_eq!(redact_credentials("https://@host/r"), "https://@host/r");
    }

    // ─── Redaction: the stated holes, pinned so they stay stated ────────────

    // Documented on [`Redactor`] as uncovered. Asserting it keeps the
    // doc comment honest: if someone widens the rule, this fails and they have
    // to update the prose rather than leave it overclaiming.
    #[test]
    fn a_slash_inside_the_userinfo_is_not_covered() {
        let leaky = format!("https://user:pa/ss{FIXTURE_TOKEN}@host/repo.git");

        assert_eq!(
            redact_credentials(&leaky),
            leaky,
            "if this now redacts, update the `not covered` list in `Redactor`'s doc comment"
        );
    }

    // Likewise. Both halves of the split are shown, so the partial nature of
    // the miss is on the record rather than merely asserted.
    #[test]
    fn whitespace_inside_the_userinfo_is_not_covered() {
        assert_eq!(
            redact_credentials("https://user:my pass@host/r"),
            "https://user:my ***@host/r"
        );
    }
}
