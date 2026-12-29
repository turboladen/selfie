// How a prompt on a real terminal ends: answered, interrupted by a signal, or by
// Ctrl+C typed at it. Each run drives `selfie` on a pseudoterminal, waits for the
// question, acts, and then reads back what the terminal was left as.
//
// Every wait is bounded and a run still alive at its deadline is killed, so a
// prompt that never ends fails the test rather than hanging the suite.

pub mod common;

use std::{
    fs::{File, Permissions},
    io::{ErrorKind, Read, Write},
    os::{fd::OwnedFd, unix::fs::PermissionsExt as _},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

use common::{
    CANCELED, CLEAN, FAILED, SELFIE_ENV, USAGE, git, git_output, package_repo_with_remote,
    sandboxed_std_command, setup_default_test_config, setup_test_config_with_state_directory,
    valid_spec, write_package,
};
use nix::{
    fcntl::{FcntlArg, OFlag, fcntl},
    pty::{OpenptyResult, Winsize, openpty},
    sys::{
        signal::{Signal, kill},
        termios::{LocalFlags, tcgetattr},
    },
    unistd::Pid,
};
use tempfile::TempDir;

// Long enough for a debug binary on a loaded machine to reach its question.
const DEADLINE: Duration = Duration::from_secs(20);

const HIDE_CURSOR: &str = "\x1b[?25l";
const SHOW_CURSOR: &str = "\x1b[?25h";

// `selfie` running on a pseudoterminal, with everything it has written so far.
struct PtyRun {
    child: Child,
    master: File,
    // Held open so the terminal's settings can still be read after the child exits.
    slave: OwnedFd,
    output: Vec<u8>,
}

// How a run ended, and the terminal it left behind.
struct Finished {
    code: Option<i32>,
    output: String,
    // ICANON and ECHO are both on: the terminal is back in cooked mode.
    cooked: bool,
}

impl PtyRun {
    fn spawn(temp: &TempDir, args: &[&str]) -> Self {
        Self::spawn_on(openpty(None, None).unwrap(), temp, args)
    }

    fn spawn_on(pty: OpenptyResult, temp: &TempDir, args: &[&str]) -> Self {
        fcntl(&pty.master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).unwrap();
        let child = sandboxed_std_command(temp)
            .args(args)
            .env("TERM", "xterm")
            .stdin(Stdio::from(pty.slave.try_clone().unwrap()))
            .stdout(Stdio::from(pty.slave.try_clone().unwrap()))
            .stderr(Stdio::from(pty.slave.try_clone().unwrap()))
            .spawn()
            .unwrap();
        Self {
            child,
            master: File::from(pty.master),
            slave: pty.slave,
            output: Vec::new(),
        }
    }

    fn drain(&mut self) {
        let mut buf = [0_u8; 4096];
        loop {
            match self.master.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => self.output.extend_from_slice(&buf[..n]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                // Linux reports a closed slave side as EIO.
                Err(_) => return,
            }
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.output).into_owned()
    }

    fn wait_for_text(&mut self, needle: &str) {
        let start = Instant::now();
        while !self.text().contains(needle) {
            assert!(
                start.elapsed() < DEADLINE,
                "never saw {needle:?}; the run wrote:\n{}",
                self.text()
            );
            self.drain();
            sleep(Duration::from_millis(10));
        }
    }

    // The question is drawn before the terminal goes raw, and a 0x03 typed in
    // that window is taken by the line discipline as an interrupt and signals
    // nobody: the child has no controlling terminal.
    fn wait_for_raw_mode(&mut self) {
        let start = Instant::now();
        while self.terminal_flags().contains(LocalFlags::ICANON) {
            assert!(
                start.elapsed() < DEADLINE,
                "the terminal never went raw; the run wrote:\n{}",
                self.text()
            );
            self.drain();
            sleep(Duration::from_millis(10));
        }
    }

    fn terminal_flags(&self) -> LocalFlags {
        tcgetattr(&self.slave).unwrap().local_flags
    }

    fn type_keys(&mut self, keys: &[u8]) {
        self.wait_for_raw_mode();
        self.master.write_all(keys).unwrap();
    }

    // Type `keys` a character at a time, and count how often the terminal was seen
    // echoing. A reader that turns echo back on between keys does so for
    // microseconds, which few bytes land in, so the terminal's settings are
    // watched after each one. A character goes in one write, because console
    // misreads one whose bytes arrive apart.
    fn type_watching_echo(&mut self, keys: &str) -> usize {
        self.wait_for_raw_mode();
        let mut echoing = 0;
        for key in keys.chars() {
            self.master.write_all(key.to_string().as_bytes()).unwrap();
            let typed = Instant::now();
            while typed.elapsed() < Duration::from_micros(100) {
                if self.terminal_flags().contains(LocalFlags::ECHO) {
                    echoing += 1;
                }
            }
            self.drain();
        }
        echoing
    }

    fn signal(&self, signal: Signal) {
        kill(Pid::from_raw(self.child.id().try_into().unwrap()), signal).unwrap();
    }

    fn finish(mut self) -> Finished {
        let start = Instant::now();
        let status = loop {
            self.drain();
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(
                start.elapsed() < DEADLINE,
                "the run was still going {DEADLINE:?} later; it wrote:\n{}",
                self.text()
            );
            sleep(Duration::from_millis(10));
        };
        self.drain();
        let flags = self.terminal_flags();
        Finished {
            code: status.code(),
            output: self.text(),
            cooked: flags.contains(LocalFlags::ICANON) && flags.contains(LocalFlags::ECHO),
        }
    }
}

impl Drop for PtyRun {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Finished {
    // The rows of the screen the run left behind.
    fn rows(&self) -> Vec<String> {
        let mut screen = vt100::Parser::new(24.try_into().unwrap(), 80.try_into().unwrap(), 0);
        screen.process(self.output.as_bytes());
        screen.screen().rows(0, 80).collect()
    }

    // The terminal is usable again: cooked mode, and the cursor dialoguer hid
    // shown again.
    fn assert_terminal_restored(&self) {
        assert!(self.cooked, "the terminal was left raw:\n{}", self.output);
        let hidden = self
            .output
            .rfind(HIDE_CURSOR)
            .expect("the prompt hid the cursor");
        assert!(
            self.output[hidden..].contains(SHOW_CURSOR),
            "the cursor was left hidden:\n{:?}",
            self.output
        );
    }
}

// A sandbox holding one spec, `doomed`, that `spec remove` asks about.
fn one_spec() -> (TempDir, PathBuf) {
    let temp = setup_default_test_config();
    let spec = temp.path().join("packages/doomed.yaml");
    std::fs::write(
        &spec,
        format!("name: doomed\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\n"),
    )
    .unwrap();
    (temp, spec)
}

fn remove_doomed(temp: &TempDir) -> PtyRun {
    let mut run = PtyRun::spawn(temp, &["spec", "remove", "doomed"]);
    run.wait_for_text("Remove package 'doomed'?");
    run
}

// A sandbox whose one package deploys `fresh`, a target not there yet, and then
// meets `edited`, a target holding content of its own, which deploy asks about.
struct DeployFixture {
    temp: TempDir,
    fresh: PathBuf,
    edited: PathBuf,
}

fn deploy_then_conflict() -> DeployFixture {
    let temp = setup_test_config_with_state_directory();
    let root = temp.path();
    for dir in ["state", "packages/app", "home"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    std::fs::write(root.join("packages/app/fresh.conf"), "from-repo\n").unwrap();
    std::fs::write(root.join("packages/app/edited.conf"), "from-repo\n").unwrap();
    let fresh = root.join("home/fresh.conf");
    let edited = root.join("home/edited.conf");
    std::fs::write(&edited, "hand-edited\n").unwrap();
    std::fs::write(
        root.join("packages/app.yaml"),
        format!(
            "name: app\nenvironments:\n  {SELFIE_ENV}:\n    install: \"true\"\ndotfiles:\n  \
             - source: app/fresh.conf\n    target: \"{}\"\n  \
             - source: app/edited.conf\n    target: \"{}\"\n",
            fresh.display(),
            edited.display()
        ),
    )
    .unwrap();
    DeployFixture {
        temp,
        fresh,
        edited,
    }
}

fn deploy_to_the_conflict(fixture: &DeployFixture) -> PtyRun {
    let mut run = PtyRun::spawn(&fixture.temp, &["dotfiles", "deploy"]);
    run.wait_for_text("How should this conflict be resolved?");
    run
}

impl DeployFixture {
    // deploy ended as canceled: it said so, left the conflicted target as it was,
    // and kept the record of the entry it deployed before the prompt.
    fn assert_canceled_at_the_conflict(&self, finished: &Finished) {
        assert_eq!(finished.code, Some(CANCELED), "{}", finished.output);
        assert!(
            finished.output.contains("Deploy canceled"),
            "{}",
            finished.output
        );
        assert_eq!(
            std::fs::read_to_string(&self.edited).unwrap(),
            "hand-edited\n"
        );
        assert_eq!(std::fs::read_to_string(&self.fresh).unwrap(), "from-repo\n");
        let state =
            std::fs::read_to_string(self.temp.path().join("state/deploy-state.yml")).unwrap();
        assert!(
            state.contains(&self.fresh.display().to_string()),
            "the deploy before the prompt went unrecorded:\n{state}"
        );
        assert!(
            !state.contains(&self.edited.display().to_string()),
            "the conflict was recorded as deployed:\n{state}"
        );
    }
}

fn exists(path: &Path) -> bool {
    path.try_exists().unwrap()
}

#[test]
fn a_signal_at_a_main_thread_prompt_ends_the_command_as_canceled() {
    let (temp, spec) = one_spec();
    let run = remove_doomed(&temp);

    run.signal(Signal::SIGINT);
    let finished = run.finish();

    assert_eq!(finished.code, Some(CANCELED), "{}", finished.output);
    finished.assert_terminal_restored();
    assert!(exists(&spec), "a canceled remove removed the spec");
}

// The shell's prompt must not start on the question's line.
#[test]
fn ctrl_c_typed_at_a_question_ends_its_line() {
    let (temp, spec) = one_spec();
    let mut run = remove_doomed(&temp);

    run.type_keys(b"\x03");
    let finished = run.finish();

    assert_eq!(finished.code, Some(CANCELED), "{}", finished.output);
    finished.assert_terminal_restored();
    let (_, after) = finished
        .output
        .rsplit_once("Remove package 'doomed'?")
        .unwrap();
    assert!(after.contains('\n'), "{:?}", finished.output);
    assert!(exists(&spec), "a canceled remove removed the spec");
}

// The control: an answered prompt still does what it was told.
#[test]
fn an_answered_prompt_still_answers() {
    let (temp, spec) = one_spec();
    let mut run = remove_doomed(&temp);

    run.type_keys(b"y");
    let finished = run.finish();

    assert_eq!(finished.code, Some(CLEAN), "{}", finished.output);
    finished.assert_terminal_restored();
    assert!(!exists(&spec), "the answered remove left the spec");
}

// Enter alone answers a confirm with its default, which for removing a spec is
// no.
#[test]
fn enter_alone_takes_the_confirms_default() {
    let (temp, spec) = one_spec();
    let mut run = remove_doomed(&temp);

    run.type_keys(b"\r");
    let finished = run.finish();

    assert_eq!(finished.code, Some(FAILED), "{}", finished.output);
    assert!(
        finished.output.contains("Package removal canceled."),
        "{}",
        finished.output
    );
    assert!(exists(&spec), "Enter alone removed the spec");
}

// A prompt draws on stderr and follows its color decision: the colorful theme,
// whose question ends in `›`, on a terminal with colors on, and the plain
// theme's `[y/N]` with them off.
#[test]
fn a_prompt_follows_stderrs_colors() {
    let (temp, _spec) = one_spec();

    let mut colored = remove_doomed(&temp);
    colored.wait_for_text("›");
    colored.type_keys(b"n");
    let colored = colored.finish();

    let mut plain = PtyRun::spawn(&temp, &["--no-color", "spec", "remove", "doomed"]);
    plain.wait_for_text("Remove package 'doomed'? [y/N] ");
    plain.type_keys(b"n");
    let plain = plain.finish();

    assert!(!colored.output.contains("[y/N]"), "{}", colored.output);
    assert!(!plain.output.contains('›'), "{}", plain.output);
}

// An environment name the prompt can only show escaped is noted escaped above
// an empty prompt, never drawn raw, and Enter writes its raw bytes.
#[test]
fn an_escaped_environment_is_noted_and_enter_keeps_it() {
    let temp = setup_default_test_config();
    let mut run = PtyRun::spawn(
        &temp,
        &[
            "--environment",
            "dev\u{1b}",
            "spec",
            "create",
            "fresh",
            "--interactive",
        ],
    );
    for (question, keys) in [
        ("Package name", &b"\r"[..]),
        ("Homepage URL", b"\r"),
        ("Description", b"\r"),
        ("Environment name", b"\r"),
        ("Install command", b"true\r"),
        ("Check command", b"\r"),
        ("Add another environment?", b"\r"),
        ("open the package file", b"n"),
    ] {
        run.wait_for_text(question);
        run.type_keys(keys);
    }
    let finished = run.finish();

    assert_eq!(finished.code, Some(CLEAN), "{}", finished.output);
    assert!(
        finished
            .output
            .contains(r"Suggested: dev\u{1b} (Enter keeps it)"),
        "{}",
        finished.output
    );
    assert!(
        !finished.output.contains("dev\u{1b}"),
        "{:?}",
        finished.output
    );
    let spec = std::fs::read_to_string(temp.path().join("packages/fresh.yml")).unwrap();
    let spec: selfie::package::Package = selfie::yaml::parse(&spec).unwrap();
    assert!(
        spec.environments().contains_key("dev\u{1b}"),
        "{:?}",
        spec.environments().keys().collect::<Vec<_>>()
    );
}

// A package name the spec-name rule refuses is not pre-filled at the name
// prompt, where Enter would only send it back to be refused.
#[test]
fn a_refused_package_name_is_not_prefilled() {
    let temp = setup_default_test_config();
    let mut run = PtyRun::spawn(&temp, &["spec", "create", "my app", "--interactive"]);
    run.wait_for_text("Package name");

    // Raw mode starts after any pre-filled text is written.
    run.type_keys(b"\x03");
    let finished = run.finish();

    assert_eq!(finished.code, Some(CANCELED), "{}", finished.output);
    assert!(!finished.output.contains("my app"), "{:?}", finished.output);
}

// A signal ends a text prompt as it ends dialoguer's, leaving the terminal
// cooked.
#[test]
fn a_signal_at_a_text_prompt_ends_the_command_as_canceled() {
    let temp = setup_default_test_config();
    let mut run = PtyRun::spawn(&temp, &["spec", "create", "fresh", "--interactive"]);
    run.wait_for_text("Package name");
    run.wait_for_raw_mode();

    run.signal(Signal::SIGINT);
    let finished = run.finish();

    assert_eq!(finished.code, Some(CANCELED), "{}", finished.output);
    assert!(
        finished.cooked,
        "the terminal was left raw:\n{}",
        finished.output
    );
    assert!(!exists(&temp.path().join("packages/fresh.yml")));
}

// A signal still ends a text prompt after half an escape sequence, which
// leaves no whole key to read.
#[test]
fn a_signal_after_half_an_escape_sequence_ends_a_text_prompt() {
    let temp = setup_default_test_config();
    let mut run = PtyRun::spawn(&temp, &["spec", "create", "fresh", "--interactive"]);
    run.wait_for_text("Package name");
    run.type_keys(b"\x1b[");
    sleep(Duration::from_millis(200));

    run.signal(Signal::SIGINT);
    let finished = run.finish();

    assert_eq!(finished.code, Some(CANCELED), "{}", finished.output);
    assert!(
        finished.cooked,
        "the terminal was left raw:\n{}",
        finished.output
    );
}

// Keys typed past a text prompt's Enter are left for the prompts after it,
// a yes/no question included, rather than taken by the text prompt's reader.
#[test]
fn keys_typed_ahead_of_a_text_prompt_answer_the_prompts_after_it() {
    let temp = setup_default_test_config();
    let mut run = PtyRun::spawn(&temp, &["spec", "create", "fresh", "--interactive"]);
    for (question, keys) in [
        ("Package name", &b"\r"[..]),
        ("Homepage URL", b"\r"),
        ("Description", b"\r"),
        ("Environment name", b"\r"),
        // The Check command and "Add another environment?" answers ride along.
        ("Install command", b"true\r\r\r"),
        ("open the package file", b"n"),
    ] {
        run.wait_for_text(question);
        run.type_keys(keys);
    }
    let finished = run.finish();

    assert_eq!(finished.code, Some(CLEAN), "{}", finished.output);
    let spec = std::fs::read_to_string(temp.path().join("packages/fresh.yml")).unwrap();
    assert!(spec.contains("true"), "{spec}");
}

// A C1 control and a bidi control typed at a text prompt reach neither the
// terminal nor the answer, and the line left on screen is the answer as kept.
#[test]
fn a_control_typed_at_a_text_prompt_is_neither_shown_nor_kept() {
    let temp = setup_default_test_config();
    let mut run = PtyRun::spawn(&temp, &["spec", "create", "fresh", "--interactive"]);
    for (question, keys) in [
        ("Package name", "\r"),
        ("Homepage URL", "\r"),
        ("Description", "ok\u{9b}\u{202e}k\r"),
        ("Environment name", "\r"),
        ("Install command", "true\r"),
        ("Check command", "\r"),
        ("Add another environment?", "\r"),
        ("open the package file", "n"),
    ] {
        run.wait_for_text(question);
        run.type_keys(keys.as_bytes());
    }
    let finished = run.finish();

    assert_eq!(finished.code, Some(CLEAN), "{}", finished.output);
    for acting in ['\u{9b}', '\u{202e}'] {
        assert!(
            !finished.output.contains(acting),
            "{acting:?} reached the terminal: {:?}",
            finished.output
        );
    }
    let rows = finished.rows();
    let description = rows.iter().find(|row| row.contains("Description")).unwrap();
    assert!(description.ends_with("okk"), "{rows:?}");
    let spec = std::fs::read_to_string(temp.path().join("packages/fresh.yml")).unwrap();
    assert!(spec.contains("okk"), "{spec}");
}

// A sandbox whose one package installs with a command that asks for a password
// on its terminal, as `sudo` does, and writes the answer it reads to `got`.
fn password_package() -> (TempDir, PathBuf) {
    let temp = setup_default_test_config();
    write_package(
        &temp,
        "locked",
        r#"printf 'Password: ' > /dev/tty; IFS= read -r pw < /dev/tty; printf %s "$pw" > got"#,
        Some("test -f got"),
        &[],
    );
    let got = temp.path().join("packages/got");
    (temp, got)
}

fn install_locked(temp: &TempDir) -> PtyRun {
    let mut run = PtyRun::spawn(temp, &["--no-color", "package", "install", "locked"]);
    run.wait_for_text("Password: ");
    run
}

// The install ended as canceled with the terminal cooked, showed nothing of the
// `@#` typed at its question, and handed the command no answer in `got`.
fn assert_canceled_unanswered(finished: &Finished, got: &Path) {
    assert_eq!(finished.code, Some(CANCELED), "{}", finished.output);
    assert!(finished.cooked, "the terminal was left raw");
    assert!(
        !finished.output.contains(['@', '#']),
        "{:?}",
        finished.output
    );
    assert!(!exists(got), "the canceled install got an answer");
}

// A pasted password reaches the prompt over many reads, and the terminal echoes
// nothing between them. Its two characters appear in nothing else the run
// writes, so one echoed byte fails the test. The command receiving the whole
// paste is the control.
#[test]
fn a_paste_at_a_hidden_prompt_is_never_echoed() {
    let (temp, got) = password_package();
    let secret = "@#@@##".repeat(100);
    let mut run = install_locked(&temp);
    run.wait_for_raw_mode();

    let echoing = run.type_watching_echo(&secret);
    run.master.write_all(b"\r").unwrap();
    let finished = run.finish();

    assert_eq!(finished.code, Some(CLEAN), "{}", finished.output);
    assert_eq!(std::fs::read_to_string(&got).unwrap(), secret);
    assert_eq!(echoing, 0, "the terminal echoed between keys");
    let echoed = finished.output.matches(['@', '#']).count();
    assert_eq!(
        echoed, 0,
        "{echoed} characters of the password were echoed: {:?}",
        finished.output
    );
    assert!(finished.cooked, "the terminal was left raw");
}

// A hidden prompt keeps the characters a text prompt keeps, and the line it
// leaves on screen names the question and hides the answer.
#[test]
fn a_control_typed_at_a_hidden_prompt_is_neither_shown_nor_kept() {
    let (temp, got) = password_package();
    let mut run = install_locked(&temp);

    run.type_keys("@\u{9b}\u{202e}#\r".as_bytes());
    let finished = run.finish();

    assert_eq!(finished.code, Some(CLEAN), "{}", finished.output);
    assert_eq!(std::fs::read_to_string(&got).unwrap(), "@#");
    for typed in ['@', '#', '\u{9b}', '\u{202e}'] {
        assert!(
            !finished.output.contains(typed),
            "{typed:?} reached the terminal: {:?}",
            finished.output
        );
    }
    let asked: Vec<String> = finished
        .rows()
        .into_iter()
        .filter(|row| row.contains("Password"))
        .collect();
    assert_eq!(asked, ["Password: [hidden]"]);
}

// Ctrl+U takes back a mistyped password and Ctrl+W its last word, so the command
// receives only what was typed after them.
#[test]
fn erase_keys_correct_a_hidden_answer() {
    for (keys, expected) in [
        (&b"wrnog\x15right\r"[..], "right"),
        (b"two wrnog\x17right\r", "two right"),
    ] {
        let (temp, got) = password_package();
        let mut run = install_locked(&temp);

        run.type_keys(keys);
        let finished = run.finish();

        assert_eq!(finished.code, Some(CLEAN), "{}", finished.output);
        assert_eq!(std::fs::read_to_string(&got).unwrap(), expected);
    }
}

// A second line pasted at a hidden prompt is not typed into the shown prompt
// after it: it is neither on screen nor in that prompt's answer.
//
// The paste is one write, so all of it has arrived when Enter is read. A paste
// the terminal delivers in pieces can still leave a later piece for the next
// prompt, which this does not cover.
#[test]
fn a_second_pasted_line_does_not_reach_the_next_prompt() {
    let temp = setup_default_test_config();
    write_package(
        &temp,
        "locked",
        "printf 'Password: ' > /dev/tty; IFS= read -r pw < /dev/tty; \
         printf 'Go on? [y/N] ' > /dev/tty; IFS= read -r ok < /dev/tty; \
         printf '%s,%s' \"$pw\" \"$ok\" > got",
        Some("test -f got"),
        &[],
    );
    let mut run = install_locked(&temp);

    run.type_keys(b"first\r@#@#\r");
    run.wait_for_text("Go on?");
    run.type_keys(b"y\r");
    let finished = run.finish();

    assert_eq!(finished.code, Some(CLEAN), "{}", finished.output);
    let got = std::fs::read_to_string(temp.path().join("packages/got")).unwrap();
    assert_eq!(got, "first,y");
    assert!(
        !finished.output.contains(['@', '#']),
        "{:?}",
        finished.output
    );
}

// Ctrl+C at a hidden prompt cancels the run and hands the command no answer. It
// ends the question's line once, so what the run says next is on the next row.
#[test]
fn ctrl_c_typed_at_a_hidden_prompt_cancels_the_install() {
    let (temp, got) = password_package();
    let mut run = install_locked(&temp);

    run.type_keys(b"@#\x03");
    let finished = run.finish();

    assert_canceled_unanswered(&finished, &got);
    let rows = finished.rows();
    let asked = rows
        .iter()
        .position(|row| row.starts_with("Password:"))
        .unwrap();
    assert!(rows[asked + 1].contains("canceled"), "{rows:?}");
}

// A signal ends a hidden prompt too, with part of the answer typed.
#[test]
fn a_signal_at_a_hidden_prompt_cancels_the_install() {
    let (temp, got) = password_package();
    let mut run = install_locked(&temp);
    run.type_keys(b"@#");

    run.signal(Signal::SIGINT);
    let finished = run.finish();

    assert_canceled_unanswered(&finished, &got);
}

// deploy asks about a conflict on a thread of its own, which a signal never
// reaches, so the run's cancellation has to end the prompt.
#[test]
fn a_signal_at_a_conflict_prompt_ends_deploy_as_canceled() {
    let fixture = deploy_then_conflict();
    let run = deploy_to_the_conflict(&fixture);

    run.signal(Signal::SIGINT);
    let finished = run.finish();

    fixture.assert_canceled_at_the_conflict(&finished);
    finished.assert_terminal_restored();
}

#[test]
fn sigterm_at_a_conflict_prompt_ends_deploy_as_canceled() {
    let fixture = deploy_then_conflict();
    let run = deploy_to_the_conflict(&fixture);

    run.signal(Signal::SIGTERM);
    let finished = run.finish();

    fixture.assert_canceled_at_the_conflict(&finished);
    finished.assert_terminal_restored();
}

// Ctrl+C typed at the prompt is a key, not a signal: the run is canceled without
// the hint about signaling again.
#[test]
fn ctrl_c_typed_at_a_conflict_prompt_ends_deploy_as_canceled() {
    let fixture = deploy_then_conflict();
    let mut run = deploy_to_the_conflict(&fixture);

    run.type_keys(b"\x03");
    let finished = run.finish();

    fixture.assert_canceled_at_the_conflict(&finished);
    finished.assert_terminal_restored();
    assert!(
        !finished.output.contains("Canceling"),
        "{}",
        finished.output
    );
}

// `selfie spec create` waiting at its dependency menu.
fn create_to_the_dependencies() -> (TempDir, PtyRun) {
    let (temp, _) = one_spec();
    let mut run = PtyRun::spawn(&temp, &["spec", "create", "fresh", "--interactive"]);
    for (question, keys) in [
        ("Package name", "\r"),
        ("Homepage URL", "\r"),
        ("Description", "\r"),
        ("Environment name", "\r"),
        ("Install command", "true\r"),
        ("Check command", "\r"),
    ] {
        run.wait_for_text(question);
        run.type_keys(keys.as_bytes());
    }
    run.wait_for_text("Dependencies");
    (temp, run)
}

// C1 and bidi controls pasted at the prompt `run` waits at are not echoed by the
// terminal between two keys. Ctrl+C is still read after them, and gives the
// terminal back.
fn assert_a_hostile_paste_is_not_echoed(mut run: PtyRun) {
    let echoing = run.type_watching_echo(&"\u{9b}\u{202e}".repeat(100));
    run.type_keys(b"\x03");
    let finished = run.finish();

    assert_eq!(finished.code, Some(CANCELED), "{}", finished.output);
    assert_eq!(echoing, 0, "the terminal echoed between keys");
    for c in ['\u{9b}', '\u{202e}'] {
        assert!(
            !finished.output.contains(c),
            "{c:?} reached the terminal: {:?}",
            finished.output
        );
    }
    finished.assert_terminal_restored();
}

#[test]
fn a_hostile_paste_at_a_select_is_not_echoed() {
    let fixture = deploy_then_conflict();
    assert_a_hostile_paste_is_not_echoed(deploy_to_the_conflict(&fixture));
}

#[test]
fn a_hostile_paste_at_a_multi_select_is_not_echoed() {
    let (_temp, run) = create_to_the_dependencies();
    assert_a_hostile_paste_is_not_echoed(run);
}

#[test]
fn a_hostile_paste_at_a_confirm_is_not_echoed() {
    let (temp, _) = one_spec();
    assert_a_hostile_paste_is_not_echoed(remove_doomed(&temp));
}

// A pushed repository with two packages changed since, one of them by the file of a
// private entry, and `sync push` waiting at its first message prompt.
fn push_two_changes() -> (TempDir, PtyRun) {
    let temp = setup_default_test_config();
    let packages = temp.path().join("packages");
    let private = "dotfiles:\n  - source: bat/rc\n    target: ~/.batrc\n    mode: \"0600\"\n";
    std::fs::write(packages.join("bat.yml"), valid_spec("bat") + private).unwrap();
    std::fs::write(packages.join("fd.yml"), valid_spec("fd")).unwrap();
    for name in ["bat", "fd"] {
        std::fs::create_dir(packages.join(name)).unwrap();
        std::fs::write(packages.join(name).join("rc"), "old\n").unwrap();
    }
    package_repo_with_remote(&temp);
    for name in ["bat", "fd"] {
        std::fs::write(packages.join(name).join("rc"), "x\n").unwrap();
    }
    let mut run = PtyRun::spawn(&temp, &["sync", "push"]);
    run.wait_for_text("Commit message (1/2)");
    (temp, run)
}

// The subjects of the commits `dir` has on `main`, newest first.
fn subjects(dir: &Path) -> Vec<String> {
    git_output(dir, &["log", "--format=%s", "main"])
        .lines()
        .map(str::to_owned)
        .collect()
}

// Ctrl+C at a later prompt drops the commits already answered too, as the line
// printed under the warning says.
#[test]
fn ctrl_c_typed_at_a_push_prompt_commits_and_pushes_nothing() {
    let (temp, mut run) = push_two_changes();
    let before = subjects(&temp.path().join("packages"));

    run.type_keys(b"first\r");
    run.wait_for_text("Commit message (2/2)");
    run.type_keys(b"\x03");
    let finished = run.finish();

    assert_eq!(finished.code, Some(CANCELED), "{}", finished.output);
    assert!(finished.cooked, "{}", finished.output);
    let unwrapped = finished.output.replace("\r\n", " ");
    assert!(
        unwrapped.contains(
            "Press Ctrl+C at any message prompt to stop without committing or pushing anything."
        ),
        "{}",
        finished.output
    );
    assert_eq!(subjects(&temp.path().join("packages")), before);
    assert_eq!(subjects(&temp.path().join("remote.git")), before);
}

// A push prompt edits the suggested message and asks nothing else, so an `n` is
// added to it and declines nothing.
#[test]
fn an_n_typed_at_a_push_prompt_joins_the_commit_message() {
    let (temp, mut run) = push_two_changes();
    let before = subjects(&temp.path().join("packages")).len();

    run.type_keys(b"n\r");
    run.wait_for_text("Commit message (2/2)");
    run.type_keys(b"\r");
    let finished = run.finish();

    assert_eq!(finished.code, Some(CLEAN), "{}", finished.output);
    let pushed = subjects(&temp.path().join("remote.git"));
    assert_eq!(pushed.len(), before + 2, "{pushed:?}");
    assert_eq!(pushed[1], "chore(bat): update dotfilen", "{pushed:?}");
}

// A new file the user had staged and takes out of the index while the message prompt
// waits is one they changed their mind about, so the push stops. One that was never staged
// goes, as any new file does.
#[test]
fn a_new_file_removed_from_the_index_at_a_push_prompt_is_not_pushed() {
    for (staged, code) in [(true, FAILED), (false, CLEAN)] {
        let temp = setup_default_test_config();
        let packages = temp.path().join("packages");
        std::fs::write(packages.join("bat.yml"), valid_spec("bat")).unwrap();
        package_repo_with_remote(&temp);
        std::fs::create_dir(packages.join("bat")).unwrap();
        std::fs::write(packages.join("bat/token"), "x\n").unwrap();
        if staged {
            git(&packages, &["add", "bat/token"]);
        }
        let before = subjects(&packages);

        let mut run = PtyRun::spawn(&temp, &["sync", "push"]);
        run.wait_for_text("Commit message");
        if staged {
            git(&packages, &["rm", "-q", "--cached", "bat/token"]);
        }
        run.type_keys(b"\r");
        let finished = run.finish();

        assert_eq!(finished.code, Some(code), "{}", finished.output);
        let remote = temp.path().join("remote.git");
        let sent = git_output(&remote, &["ls-tree", "-r", "--name-only", "main"]);
        assert_eq!(sent.contains("bat/token"), !staged, "{sent}");
        if staged {
            let unwrapped = finished.output.replace("\r\n", " ");
            for says in [
                "'bat/token' was removed from git's index after the push listed it",
                "the next push adds it again, unless you delete it or add it to .gitignore",
            ] {
                assert!(unwrapped.contains(says), "{says}: {}", finished.output);
            }
            assert!(!unwrapped.contains("Push again"), "{}", finished.output);
            assert_eq!(subjects(&packages), before);
            assert_eq!(git_output(&packages, &["ls-files"]), "bat.yml");
            assert_eq!(
                std::fs::read_to_string(packages.join("bat/token")).unwrap(),
                "x\n"
            );
        }
    }
}

// `selfie dotfiles track` gives the entry the mode its flags ask for, in the package or the
// standalone spec picked at its question.
#[test]
fn a_track_that_asks_where_writes_the_mode_its_flags_name() {
    for (flags, written) in [
        (&["--mode", "0644"][..], Some("0644")),
        (&["--no-mode"], None),
        (&[], Some("0600")),
    ] {
        // Enter picks the package, which is first; the arrow moves to a new
        // standalone spec, whose suggested name a second Enter takes.
        for (keys, spec) in [("\r", "packages/app.yml"), ("\x1b[B\r", "dotfiles/rc.yml")] {
            let temp = setup_test_config_with_state_directory();
            std::fs::create_dir_all(temp.path().join("dotfiles")).unwrap();
            std::fs::write(temp.path().join("packages/app.yml"), valid_spec("app")).unwrap();
            let file = temp.path().join("rc");
            std::fs::write(&file, "content\n").unwrap();
            std::fs::set_permissions(&file, Permissions::from_mode(0o600)).unwrap();

            let mut run = PtyRun::spawn(&temp, &[&["dotfiles", "track", "~/rc"], flags].concat());
            run.wait_for_text("Where should this file be tracked?");
            run.type_keys(keys.as_bytes());
            if spec.starts_with("dotfiles") {
                run.wait_for_text("Name for the new dotfile");
                run.type_keys(b"\r");
            }
            let finished = run.finish();

            assert_eq!(finished.code, Some(CLEAN), "{flags:?}: {}", finished.output);
            let text = std::fs::read_to_string(temp.path().join(spec)).unwrap();
            let mode = text
                .lines()
                .find_map(|line| line.trim().strip_prefix("mode: "))
                .map(|mode| mode.trim_matches(['"', '\'']));
            assert_eq!(mode, written, "{flags:?}, {spec}:\n{text}");
        }
    }
}

// A sandbox whose one package is `app`, and `selfie dotfiles track` waiting at its menu
// for where to put the file `rc`.
fn track_rc() -> (TempDir, PtyRun) {
    let (temp, mut run) = track_rc_on(openpty(None, None).unwrap());
    run.wait_for_text("Where should this file be tracked?");
    (temp, run)
}

fn track_rc_on(pty: OpenptyResult) -> (TempDir, PtyRun) {
    let temp = setup_test_config_with_state_directory();
    std::fs::write(temp.path().join("packages/app.yml"), valid_spec("app")).unwrap();
    std::fs::write(temp.path().join("rc"), "content\n").unwrap();
    let run = PtyRun::spawn_on(pty, &temp, &["dotfiles", "track", "~/rc"]);
    (temp, run)
}

// `rc` was offered a place and given none.
fn assert_untracked(temp: &TempDir) {
    let spec = std::fs::read_to_string(temp.path().join("packages/app.yml")).unwrap();
    assert_eq!(spec, valid_spec("app"));
}

// A burst of C1 and bidi controls pasted into a menu's filter reaches the
// terminal neither from the menu nor as an echo between two keys. The letters in
// it are the control: they pick `app`.
#[test]
fn a_hostile_paste_at_a_menu_is_neither_echoed_nor_shown() {
    let (temp, mut run) = track_rc();
    let acting = "\u{9b}\u{202e}\u{85}\u{2028}".repeat(20);

    let echoing = run.type_watching_echo(&format!("a{acting}pp{acting}"));
    run.type_keys(b"\r");
    let finished = run.finish();

    assert_eq!(finished.code, Some(CLEAN), "{}", finished.output);
    assert_eq!(echoing, 0, "the terminal echoed between keys");
    for c in acting.chars() {
        assert!(
            !finished.output.contains(c),
            "{c:?} reached the terminal: {:?}",
            finished.output
        );
    }
    finished.assert_terminal_restored();
    let rows = finished.rows();
    let asked: Vec<_> = rows.iter().filter(|row| row.contains("Where")).collect();
    assert_eq!(asked.len(), 1, "{rows:?}");
    assert!(asked[0].ends_with("app"), "{rows:?}");
    let spec = std::fs::read_to_string(temp.path().join("packages/app.yml")).unwrap();
    assert!(spec.contains("~/rc"), "{spec}");
}

#[test]
fn esc_at_a_menu_tracks_nothing() {
    let (temp, mut run) = track_rc();

    run.type_keys(b"\x1b");
    let finished = run.finish();

    assert_eq!(finished.code, Some(FAILED), "{}", finished.output);
    finished.assert_terminal_restored();
    let rows = finished.rows();
    assert!(
        !rows.iter().any(|row| row.contains("Where")),
        "the menu is still drawn: {rows:?}"
    );
    assert_untracked(&temp);
}

// One row has no room for an entry under the question, so nothing is offered and
// an Enter typed ahead picks nothing.
#[test]
fn a_menu_on_a_one_row_terminal_is_refused() {
    let one_row = Winsize {
        ws_row: 1,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let (temp, mut run) = track_rc_on(openpty(&one_row, None).unwrap());

    // Not `type_keys`: the refusal can end before raw mode is seen.
    run.master.write_all(b"\r").unwrap();
    let finished = run.finish();

    assert_eq!(finished.code, Some(USAGE), "{}", finished.output);
    for text in ["needs a larger terminal to ask on.", "--package <package>"] {
        assert!(finished.output.contains(text), "{}", finished.output);
    }
    assert!(!finished.output.contains("Where"), "{}", finished.output);
    finished.assert_terminal_restored();
    assert_untracked(&temp);
}

// Ctrl+C typed at a menu and a signal both cancel the run and give the terminal
// back.
#[test]
fn an_interrupted_menu_ends_track_as_canceled() {
    let interrupts: [fn(&mut PtyRun); 2] = [
        |run| run.type_keys(b"\x03"),
        |run| {
            run.wait_for_raw_mode();
            run.signal(Signal::SIGINT);
        },
    ];
    for interrupt in interrupts {
        let (temp, mut run) = track_rc();
        run.wait_for_text("Let me type a name");

        interrupt(&mut run);
        let finished = run.finish();

        assert_eq!(finished.code, Some(CANCELED), "{}", finished.output);
        finished.assert_terminal_restored();
        assert_untracked(&temp);
    }
}
