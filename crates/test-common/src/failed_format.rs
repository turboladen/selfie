//! What a log subscriber writes to stderr for a value that fails to format.

use std::fmt;
use std::process::Command;

// Set in the child process that `stderr_of_this_test` starts.
const CHILD: &str = "SELFIE_TEST_STDERR_CHILD";

/// A value whose `Display` writes an ESC sequence and a C1 control, and then
/// returns an error.
pub struct FailsToFormat;

impl fmt::Display for FailsToFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a\u{1b}[2Jb\u{9b}2Jc")?;
        Err(fmt::Error)
    }
}

/// Runs `log` in a child process and returns what the child wrote to stderr.
/// Returns `None` in the child, where the calling test has nothing to assert.
///
/// `test` is the calling test's path, as libtest prints it. The child is this
/// test binary, running that test alone.
///
/// # Panics
///
/// Panics if the child cannot be started or ran no test.
// The child's exit status is not checked: a panic while it logs is one of the
// ways a failed format shows, and the caller asserts on the text.
pub fn stderr_of_this_test(test: &str, log: impl FnOnce()) -> Option<String> {
    if std::env::var_os(CHILD).is_some() {
        log();
        return None;
    }
    let child = Command::new(std::env::current_exe().expect("the test binary has a path"))
        .args([test, "--exact", "--nocapture"])
        .env(CHILD, "1")
        .output()
        .expect("the test binary runs");
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(stdout.contains("running 1 test"), "{test}: {stdout}");
    Some(String::from_utf8_lossy(&child.stderr).into_owned())
}

/// Asserts that `stderr` is one log record holding two [`FailsToFormat`]
/// values, one from a span and one from an event, each escaped and followed by
/// the note that it could not be formatted.
///
/// # Panics
///
/// Panics if it is not.
pub fn assert_failed_formats_escaped(stderr: &str) {
    for raw in ['\u{1b}', '\u{9b}'] {
        assert!(!stderr.contains(raw), "{raw:?} is raw in {stderr:?}");
    }
    assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
    let shown = r"a\u{1b}[2Jb\u{9b}2Jc [a value could not be formatted]";
    assert_eq!(stderr.matches(shown).count(), 2, "{stderr:?}");
    assert!(stderr.contains("in it"), "{stderr:?}");
}
