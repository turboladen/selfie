//! Text from a git operation, redacted and bounded before it enters an error.
//!
//! Git's stderr reaches an AI assistant's transcript through the
//! `selfie_sync_push` / `selfie_sync_pull` MCP tools. A remote URL can carry a
//! credential in its userinfo component, and a non-interactive git echoes that
//! URL when it wants a password it cannot prompt for:
//!
//! ```text
//! fatal: could not read Password for 'http://<token>@127.0.0.1:8731': terminal prompts disabled
//! ```
//!
//! That shape is produced by `gh auth setup-git` and most CI documentation, and
//! reached by any git with no tty and no askpass — which is how the MCP server
//! runs it. [`GitMessage`] is the one place that text is cleaned.

use crate::commands::BoundedText;

/// Text from a git operation, with URL userinfo redacted and length bounded.
///
/// The field is private and both constructors clean their input, so nothing can
/// put raw git output into [`GitSyncError`](super::GitSyncError) or
/// [`GitStatusError`](super::GitStatusError).
///
/// What the redaction covers, and what it does not, is on [`BoundedText`].
// `Debug` is derived on purpose, for the same reason as `BoundedText`: this is
// text selfie forwards rather than content it holds back, and it has already
// been redacted. Leak tests scan an event's `Debug` output for a secret, so a
// hand-written `Debug` printing `<N bytes>` would hide forwarded git output
// from that scan — a credential arriving in a shape the redactor misses would
// go unseen instead of caught.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitMessage(String);

impl GitMessage {
    /// Clean a rendered error or a literal — a gix error, an `io::Error`, a
    /// panic payload, a fixed string.
    ///
    /// Cleaning a literal is a no-op, so every construction site can go through
    /// here rather than deciding per site whether its input is trusted.
    #[must_use]
    pub fn new(message: impl std::fmt::Display) -> Self {
        Self(BoundedText::of(&message).into_string())
    }

    /// Clean a process's raw stderr bytes.
    ///
    /// Decodes lossily; git's stderr is not guaranteed UTF-8, and a failure has
    /// to stay reportable either way.
    #[must_use]
    pub fn from_stderr(stderr: &[u8]) -> Self {
        Self(BoundedText::bound(stderr).into_string())
    }

    /// Borrow the cleaned text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for GitMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_common::assert_secret_free;

    // A type that prints its cause only in the alternate form, as a gix error
    // does.
    struct ChainedOnlyWhenAlternate;

    impl std::fmt::Display for ChainedOnlyWhenAlternate {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            if f.alternate() {
                f.write_str("Failed to open repository: permission denied")
            } else {
                f.write_str("Failed to open repository")
            }
        }
    }

    #[test]
    fn a_message_keeps_the_cause_an_error_prints_only_when_asked() {
        let message = GitMessage::new(ChainedOnlyWhenAlternate).to_string();
        assert!(message.contains("permission denied"), "{message}");
    }

    // High-entropy, 24 characters, and shaped like nothing else in a fixture.
    const TOKEN: &str = "Zk9qP2mW7xR4tL6vB1nH3jD5";

    #[test]
    fn new_redacts_a_rendered_error() {
        let message = GitMessage::new(format!("open: https://user:{TOKEN}@host/r is unreadable"));

        assert_secret_free(message.as_str(), TOKEN, "a GitMessage built from a Display");
        assert_eq!(message.as_str(), "open: https://***@host/r is unreadable");
    }

    #[test]
    fn from_stderr_redacts_invalid_utf8_output() {
        let mut stderr = format!("fatal: 'https://{TOKEN}@host/r' ").into_bytes();
        stderr.extend_from_slice(&[0xff, 0xfe]);

        let message = GitMessage::from_stderr(&stderr);

        assert_secret_free(message.as_str(), TOKEN, "a GitMessage built from raw bytes");
        assert!(message.as_str().starts_with("fatal: 'https://***@host/r'"));
    }

    #[test]
    fn display_and_as_str_agree() {
        let message = GitMessage::new("discover repository");

        assert_eq!(message.to_string(), message.as_str());
    }
}
