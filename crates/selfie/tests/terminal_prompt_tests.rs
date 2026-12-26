//! A command that asks a question on `/dev/tty` reaches the runner's handler,
//! and one nothing can answer fails instead of waiting behind the caller's
//! spinner.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use selfie::commands::{
    CommandError, CommandRunner, PromptHandler, ShellCommandRunner, TerminalAnswer,
};
use test_common::FIXTURE_TOKEN;
use tokio_util::sync::CancellationToken;

const TIMEOUT: Duration = Duration::from_secs(30);

// A command asks the way `sudo` does: the question goes to the terminal and the
// answer is read from it, never from stdin.
const ASKS: &str =
    r#"printf 'Password: ' > /dev/tty; IFS= read -r answer < /dev/tty; printf 'got:%s' "$answer""#;

fn runner() -> ShellCommandRunner {
    ShellCommandRunner::new(ShellCommandRunner::default_shell(), TIMEOUT)
}

fn dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

// A handler that records each question it is asked and answers `answer`.
fn answering(answer: &'static str) -> (PromptHandler, Arc<Mutex<Vec<String>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&asked);
    let handler = PromptHandler::new(move |prompt| {
        seen.lock().unwrap().push(prompt.question().to_string());
        async move { Some(TerminalAnswer::new(answer.to_string())) }
    });
    (handler, asked)
}

#[tokio::test]
async fn a_question_on_the_terminal_is_answered_through_the_handler() {
    let (handler, asked) = answering("hunter2-correct");
    let dir = dir();

    let output = runner()
        .with_prompt_handler(handler)
        .execute(ASKS, dir.path(), &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(output.stdout_str(), "got:hunter2-correct");
    assert_eq!(*asked.lock().unwrap(), vec!["Password:".to_string()]);
}

// Neither whoever answers nor the failure that reports a question nobody answered
// sees a credential, in the question or in the lines above it. A token is often
// the user name.
#[tokio::test]
async fn no_prompt_shows_a_credential() {
    for (question, shown) in [
        ("Continue? [y/N] ".to_string(), "Continue? [y/N] "),
        (
            format!("Password for https://{FIXTURE_TOKEN}@github.com: "),
            "Password for https://***@github.com: ",
        ),
    ] {
        let said = format!("fetching https://{FIXTURE_TOKEN}@github.com/o/r");
        let asks = ASKS.replace("Password: ", &format!("{said}\\n{question}"));
        let shown = format!("fetching https://***@github.com/o/r\n{shown}");
        let texts = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&texts);
        let handler = PromptHandler::new(move |prompt| {
            seen.lock().unwrap().push(prompt.text().to_string());
            async { Some(TerminalAnswer::new("hunter2-correct".to_string())) }
        });
        let dir = dir();

        runner()
            .with_prompt_handler(handler)
            .execute(&asks, dir.path(), &CancellationToken::new())
            .await
            .unwrap();
        let error = runner()
            .execute(&asks, dir.path(), &CancellationToken::new())
            .await
            .unwrap_err();

        assert_eq!(*texts.lock().unwrap(), [shown.as_str()]);
        let CommandError::InputRequired { prompt, .. } = &error else {
            panic!("expected InputRequired, got {error:?}");
        };
        assert_eq!(prompt.as_str(), shown);
    }
}

#[tokio::test]
async fn a_streaming_command_is_answered_the_same_way() {
    let (handler, _) = answering("hunter2-correct");
    let dir = dir();
    let (sender, _receiver) = tokio::sync::mpsc::channel(16);

    let output = runner()
        .with_prompt_handler(handler)
        .execute_streaming(ASKS, dir.path(), TIMEOUT, sender, &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(output.bounded_stdout().as_str(), "got:hunter2-correct");
}

// Asks its question while a job of its own writes to stdout without pause.
// It waits for the job to end, or the job's last lines could follow the answer.
const ASKS_WHILE_WRITING: &str = r#"yes & printf 'Password: ' > /dev/tty; IFS= read -r answer < /dev/tty; kill $!; wait $!; printf 'got:%s' "$answer""#;

// The deadline is for a question nobody is asked: the job never goes quiet, so
// the command's own timeout does not end it.
#[test]
fn a_streaming_command_that_never_stops_writing_is_answered() {
    let stdout = test_common::within_deadline(Duration::from_secs(20), || async {
        let (sender, mut chunks) = tokio::sync::mpsc::channel(16);
        tokio::spawn(async move { while chunks.recv().await.is_some() {} });
        let token = CancellationToken::new();
        let runner = runner().with_prompt_handler(answering("hunter2-correct").0);
        let run = runner.execute_streaming(
            ASKS_WHILE_WRITING,
            std::path::Path::new("/"),
            TIMEOUT,
            sender,
            &token,
        );
        run.await.unwrap().bounded_stdout()
    });

    let stdout = stdout.expect("the question was never answered");
    assert!(stdout.as_str().ends_with("got:hunter2-correct"), "{stdout}");
}

#[tokio::test]
async fn a_bounded_command_is_answered_the_same_way() {
    let (handler, _) = answering("hunter2-correct");
    let dir = dir();

    let output = runner()
        .with_prompt_handler(handler)
        .execute_bounded(ASKS, dir.path(), &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(output.into_pipes().0.as_str(), "got:hunter2-correct");
}

#[test]
fn a_bounded_command_that_never_stops_writing_is_answered() {
    let stdout = test_common::within_deadline(Duration::from_secs(20), || async {
        let token = CancellationToken::new();
        let runner = runner().with_prompt_handler(answering("hunter2-correct").0);
        let run = runner.execute_bounded(ASKS_WHILE_WRITING, std::path::Path::new("/"), &token);
        run.await.unwrap().into_pipes().0
    });

    let stdout = stdout.expect("the question was never answered");
    assert!(stdout.as_str().ends_with("got:hunter2-correct"), "{stdout}");
}

#[tokio::test]
async fn two_questions_in_one_command_are_both_answered() {
    let (handler, asked) = answering("same");
    let dir = dir();
    let command = format!("{ASKS}; printf ' '; {ASKS}");

    let output = runner()
        .with_prompt_handler(handler)
        .execute(&command, dir.path(), &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(output.stdout_str(), "got:same got:same");
    assert_eq!(asked.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_question_nothing_can_answer_fails_the_command_at_once() {
    let dir = dir();
    let started = Instant::now();

    let error = runner()
        .execute(ASKS, dir.path(), &CancellationToken::new())
        .await
        .unwrap_err();

    // The timeout is 30 seconds, so a command left waiting would fail on that
    // instead, with a different error.
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "waited {:?}",
        started.elapsed()
    );
    let CommandError::InputRequired { prompt, .. } = &error else {
        panic!("expected InputRequired, got {error:?}");
    };
    assert_eq!(prompt.as_str().trim(), "Password:");
}

#[tokio::test]
async fn a_declined_question_fails_the_command_too() {
    let handler = PromptHandler::new(|_| async { None });
    let dir = dir();

    let error = runner()
        .with_prompt_handler(handler)
        .execute(ASKS, dir.path(), &CancellationToken::new())
        .await
        .unwrap_err();

    assert!(
        matches!(error, CommandError::InputRequired { .. }),
        "got {error:?}"
    );
}

#[tokio::test]
async fn a_failure_names_the_question_and_never_the_answer() {
    let dir = dir();

    let error = runner()
        .execute(ASKS, dir.path(), &CancellationToken::new())
        .await
        .unwrap_err();

    let sentence = error.to_string();
    assert!(sentence.contains("Password:"), "{sentence}");
    assert!(sentence.contains("nothing answered it"), "{sentence}");
}

#[tokio::test]
async fn stdout_and_stderr_are_still_pipes_and_stdin_is_still_closed() {
    let dir = dir();

    let output = runner()
        .execute(
            "[ -t 0 ] && printf 'stdin-tty ' ; [ -t 1 ] && printf 'stdout-tty ' ; [ -t 2 ] && printf 'stderr-tty ' ; printf done",
            dir.path(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(output.stdout_str(), "done");
}

#[tokio::test]
async fn a_command_that_asks_nothing_is_not_held_up() {
    let dir = dir();
    let started = Instant::now();

    let output = runner()
        .execute("printf plain", dir.path(), &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(output.stdout_str(), "plain");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn a_question_ended_by_a_newline_is_not_taken_for_a_prompt() {
    let dir = dir();

    let output = runner()
        .execute(
            "printf 'a note for the user\\n' > /dev/tty; sleep 1; printf finished",
            dir.path(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(output.stdout_str(), "finished");
}

#[tokio::test]
async fn ending_a_command_ends_what_it_started() {
    // The sleep ignores SIGHUP, which is what closing the terminal sends. Without
    // that it would end on the hangup alone and the kill would go untested.
    let dir = dir();
    let pid_file = dir.path().join("pid");
    let command = format!(
        "trap '' HUP; sleep 60 & echo $! > '{}'; printf 'Password: ' > /dev/tty; wait",
        pid_file.display()
    );

    let _ = runner()
        .execute(&command, dir.path(), &CancellationToken::new())
        .await
        .unwrap_err();

    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let pid = nix::unistd::Pid::from_raw(pid);
    // The kill is a signal, so the process is gone a moment later.
    let mut alive = true;
    for _ in 0..50 {
        alive = nix::sys::signal::kill(pid, None).is_ok();
        if !alive {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!alive, "the background sleep outlived its command");
}

#[test]
fn an_answer_does_not_print_itself() {
    let answer = TerminalAnswer::new("correct-horse-battery".to_string());

    let shown = format!("{answer:?}");

    assert!(!shown.contains("correct"), "{shown}");
    assert!(shown.contains("21 bytes"), "{shown}");
}

#[tokio::test]
async fn an_answer_is_not_echoed_into_the_next_question() {
    let texts = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&texts);
    let handler = PromptHandler::new(move |prompt| {
        seen.lock().unwrap().push(prompt.text().to_string());
        async { Some(TerminalAnswer::new("first-secret-value".to_string())) }
    });
    let dir = dir();
    // Neither question turns echo off, as `sudo` does for itself.
    let command = format!("{ASKS}; printf ' '; {ASKS}");

    runner()
        .with_prompt_handler(handler)
        .execute(&command, dir.path(), &CancellationToken::new())
        .await
        .unwrap();

    let texts = texts.lock().unwrap();
    assert_eq!(texts.len(), 2);
    assert!(
        !texts[1].contains("first-secret-value"),
        "the first answer came back as {:?}",
        texts[1]
    );
}

#[tokio::test]
async fn time_spent_answering_does_not_count_against_the_timeout() {
    // The handler takes longer than the whole budget to answer.
    let handler = PromptHandler::new(|_| async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        Some(TerminalAnswer::new("slow-typist".to_string()))
    });
    let dir = dir();

    let output =
        ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(2))
            .with_prompt_handler(handler)
            .execute(ASKS, dir.path(), &CancellationToken::new())
            .await
            .unwrap();

    assert_eq!(output.stdout_str(), "got:slow-typist");
}

#[tokio::test]
async fn the_time_left_after_an_answer_still_ends_the_command() {
    let (handler, _) = answering("quick");
    let dir = dir();
    let started = Instant::now();

    let error =
        ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(2))
            .with_prompt_handler(handler)
            .execute(
                &format!("{ASKS}; sleep 30"),
                dir.path(),
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();

    assert!(matches!(error, CommandError::Timeout { .. }), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn time_spent_answering_does_not_count_as_silence_on_a_streaming_command() {
    // The handler takes longer than the whole silence limit to answer, and the
    // command writes nothing to its pipes while it waits.
    let handler = PromptHandler::new(|_| async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        Some(TerminalAnswer::new("slow-typist".to_string()))
    });
    let dir = dir();
    let (sender, _receiver) = tokio::sync::mpsc::channel(10);

    let output =
        ShellCommandRunner::new(ShellCommandRunner::default_shell(), Duration::from_secs(30))
            .with_prompt_handler(handler)
            .execute_streaming(
                ASKS,
                dir.path(),
                Duration::from_secs(2),
                sender,
                &CancellationToken::new(),
            )
            .await
            .unwrap();

    assert_eq!(output.bounded_stdout().as_str(), "got:slow-typist");
}

// Opening a pseudo-terminal can fail for an instant while another one closes,
// and a command whose terminal could not be opened runs without one, so its
// question never reaches the handler. Many commands starting and ending at once
// on many threads are what make two opens meet a close.
#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
async fn commands_started_and_ended_together_are_each_given_a_terminal() {
    let (handler, _) = answering("same");
    let runner = runner().with_prompt_handler(handler);
    let dir = dir();

    let mut runs = tokio::task::JoinSet::new();
    for _ in 0..64 {
        let runner = runner.clone();
        let path = dir.path().to_path_buf();
        runs.spawn(async move { runner.execute(ASKS, &path, &CancellationToken::new()).await });
    }

    while let Some(finished) = runs.join_next().await {
        let output = finished
            .unwrap()
            .unwrap_or_else(|error| panic!("a command was not run: {error:?}"));
        assert_eq!(output.stdout_str(), "got:same");
    }
}
