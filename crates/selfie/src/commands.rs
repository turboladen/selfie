//! Command execution abstractions and implementations

mod clean;
mod programs;
mod redact;
pub mod runner;
pub mod shell;
mod terminal;

pub use programs::ProgramCopy;
pub use redact::{LONGEST_WORD, LineCut, RedactedText, open_word_start, redact_urls};
pub use runner::{
    BoundedOutput, BoundedText, CommandError, CommandOutput, CommandRunner, ContentOutput, Elision,
    Ends, OutputChunk, OutputStream, StreamedExit, StreamedOutput, StreamedTail,
};
pub use shell::{FallbackNotice, ShellCommandRunner, ShellFallback};
pub use terminal::{PromptHandler, TerminalAnswer, TerminalPrompt};

#[cfg(any(test, feature = "with_mocks"))]
pub use runner::MockCommandRunner;

#[cfg(any(test, feature = "with_mocks"))]
mod fake;
// A unit test inside selfie uses this path, never `test_common::FakeCommandRunner`.
// test-common links a second copy of selfie, so its re-export implements that
// copy's `CommandRunner` and no service in this crate accepts it.
#[cfg(any(test, feature = "with_mocks"))]
pub use fake::FakeCommandRunner;

#[cfg(test)]
mod tests {
    // Error context tests temporarily disabled due to compilation issues
    // mod error_context_tests;

    // Simple tests demonstrating enhanced CommandError context functionality

    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use crate::commands::runner::{CommandError, TimeLimit, TimedOut};

    #[test]
    fn a_timeout_says_which_limit_stopped_the_command() {
        let cases = [
            (
                TimeLimit::Silence,
                "produced no output for 120 seconds",
                "timed out after",
            ),
            (TimeLimit::Total, "timed out after 120 seconds", "no output"),
        ];

        for (limit, says, must_not_say) in cases {
            let error = CommandError::Timeout {
                command: "brew install gdal".to_string(),
                timeout: Duration::from_secs(120),
                limit,
                working_directory: PathBuf::from("/"),
            };
            let recorded = TimedOut::new("brew install gdal", Duration::from_secs(120), limit);

            for message in [error.to_string(), recorded.to_string()] {
                assert!(message.contains(says), "{message}");
                assert!(message.contains("`command_timeout`"), "{message}");
                assert!(!message.contains(must_not_say), "{message}");
            }
        }
    }

    #[test]
    fn test_timeout_error_contains_rich_context() {
        let error = CommandError::Timeout {
            command: "sleep 10".to_string(),
            timeout: Duration::from_secs(5),
            limit: TimeLimit::Total,
            working_directory: PathBuf::from("/home/user/project"),
        };

        // Test error message content
        let error_message = error.to_string();
        assert!(error_message.contains("sleep 10"));
        assert!(error_message.contains("after 5 seconds"));

        // Test that context fields are accessible
        match error {
            CommandError::Timeout {
                command,
                timeout,
                working_directory,
                ..
            } => {
                assert_eq!(command, "sleep 10");
                assert_eq!(timeout, Duration::from_secs(5));
                assert_eq!(working_directory, PathBuf::from("/home/user/project"));
            }
            _ => panic!("Expected Timeout error"),
        }
    }

    #[test]
    fn test_io_error_contains_command_context() {
        let io_error = std::io::Error::new(std::io::ErrorKind::NotFound, "command not found");
        let error = CommandError::IoError {
            command: "nonexistent-command".to_string(),
            working_directory: PathBuf::from("/tmp"),
            cause: Arc::new(io_error),
        };

        // Test error message content
        let error_message = error.to_string();
        assert!(error_message.contains("nonexistent-command"));

        // Test that context fields are accessible
        match error {
            CommandError::IoError {
                command,
                working_directory,
                cause: source,
            } => {
                assert_eq!(command, "nonexistent-command");
                assert_eq!(working_directory, PathBuf::from("/tmp"));
                assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
            }
            _ => panic!("Expected IoError"),
        }
    }

    #[test]
    fn test_command_error_debug_output_includes_context() {
        let error = CommandError::Timeout {
            command: "debug-test-command".to_string(),
            timeout: Duration::from_secs(30),
            limit: TimeLimit::Total,
            working_directory: PathBuf::from("/debug/test"),
        };

        let debug_output = format!("{error:?}");
        assert!(debug_output.contains("debug-test-command"));
        assert!(debug_output.contains("30s"));
        assert!(debug_output.contains("/debug/test"));
    }

    // An error that names its cause in its message does not also chain it: a
    // consumer walking the chain would print the cause twice.
    #[test]
    fn a_command_error_names_its_cause_once() {
        let cause = || {
            Arc::new(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Permission denied",
            ))
        };
        let dir = || PathBuf::from("/restricted");
        let command = || "restricted-command".to_string();
        let errors = [
            CommandError::IoError {
                command: command(),
                working_directory: dir(),
                cause: cause(),
            },
            CommandError::SpawnFailed {
                command: command(),
                program: "/bin/sh".to_string(),
                working_directory: dir(),
                cause: cause(),
            },
            CommandError::WorkingDirectoryUnusable(
                crate::commands::runner::UnusableDirectory::new(command(), dir(), cause()),
            ),
            CommandError::OutputReadFailed {
                command: command(),
                working_directory: dir(),
                stream: crate::commands::runner::OutputStream::Stdout,
                cause: cause(),
            },
        ];
        for error in errors {
            let message = error.to_string();
            assert_eq!(message.matches("Permission denied").count(), 1, "{message}");
            assert!(
                std::error::Error::source(&error).is_none(),
                "{message} also chains its cause"
            );
        }
    }

    #[test]
    fn test_command_errors_are_cloneable() {
        let timeout_error = CommandError::Timeout {
            command: "test".to_string(),
            timeout: Duration::from_secs(1),
            limit: TimeLimit::Total,
            working_directory: PathBuf::from("/test"),
        };

        let cloned_error = timeout_error.clone();
        assert_eq!(format!("{timeout_error}"), format!("{cloned_error}"));
    }

    #[test]
    fn test_command_error_context_extraction_for_debugging() {
        let working_dir = PathBuf::from("/my/working/directory");
        let command = "my-test-command --verbose";
        let timeout = Duration::from_secs(30);

        let error = CommandError::Timeout {
            command: command.to_string(),
            timeout,
            limit: TimeLimit::Total,
            working_directory: working_dir.clone(),
        };

        // Demonstrate extracting context for logging/debugging
        let debug_info = match &error {
            CommandError::Timeout {
                command: cmd,
                timeout: t,
                working_directory: wd,
                ..
            } => {
                format!(
                    "Command '{}' timed out after {:?} in directory '{}'",
                    cmd,
                    t,
                    wd.display()
                )
            }
            _ => panic!("Expected Timeout error"),
        };

        assert!(debug_info.contains(command));
        assert!(debug_info.contains("30s"));
        assert!(debug_info.contains("/my/working/directory"));
    }

    #[test]
    fn test_io_error_preserves_original_error_information() {
        let original_error =
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "The pipe has been broken");
        let original_kind = original_error.kind();
        let original_message = original_error.to_string();

        let command_error = CommandError::IoError {
            command: "pipe-command".to_string(),
            working_directory: PathBuf::from("/pipes"),
            cause: Arc::new(original_error),
        };

        // Verify the original error information is preserved
        match command_error {
            CommandError::IoError { cause: source, .. } => {
                assert_eq!(source.kind(), original_kind);
                assert_eq!(source.to_string(), original_message);
            }
            _ => panic!("Expected IoError"),
        }
    }
}
