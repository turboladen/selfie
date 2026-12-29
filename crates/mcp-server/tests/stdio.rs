// Drives the built selfie-mcp binary over stdio, the way an MCP client does:
// one JSON-RPC value per line, in a sandbox HOME with a cleared environment.

use std::ffi::OsStr;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use test_common::{
    FIXTURE_TOKEN, LEAKY_TEXT_REDACTED, assert_secret_free, leaky_text, package_repo_with_remote,
    push_from_another_machine,
};

// The protocol version the test asks for. rmcp shapes `tools/list` by the
// version the client asks for, so the test pins one.
const PROTOCOL_VERSION: &str = "2025-06-18";

const RESPONSE_DEADLINE: Duration = Duration::from_secs(30);
const EXIT_DEADLINE: Duration = Duration::from_secs(10);

// Every tool the server registers, sorted.
const TOOLS: [&str; 23] = [
    "selfie_config_get",
    "selfie_dotfiles_deploy",
    "selfie_dotfiles_drift",
    "selfie_dotfiles_list",
    "selfie_dotfiles_track",
    "selfie_package_check",
    "selfie_package_install",
    "selfie_package_install_all",
    "selfie_package_installed_by",
    "selfie_package_installed_by_all",
    "selfie_package_list",
    "selfie_package_status",
    "selfie_spec_create",
    "selfie_spec_info",
    "selfie_spec_list",
    "selfie_spec_remove",
    "selfie_spec_update",
    "selfie_spec_update_batch",
    "selfie_spec_validate",
    "selfie_spec_validate_all",
    "selfie_sync_pull",
    "selfie_sync_push",
    "selfie_sync_status",
];

// A running selfie-mcp. Dropping it kills the process group and reaps the
// child, so a failing or hung test leaves nothing running.
struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    stderr: Option<JoinHandle<String>>,
    next_id: u64,
}

impl Server {
    fn spawn(home: &Path) -> Self {
        Self::spawn_with(home, |_| {})
    }

    // `spawn`, with `adjust` changing the command before it starts.
    fn spawn_with(home: &Path, adjust: impl FnOnce(&mut Command)) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_selfie-mcp"));
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("SELFIE_CONFIG_DIR", home.join(".config/selfie"))
            .env("SHELL", "/bin/sh")
            .env("TERM", "dumb")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        adjust(&mut command);
        let mut child = command.spawn().expect("selfie-mcp starts");
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        // Drained on its own thread, so a full pipe can never stall the server.
        let mut stderr = child.stderr.take().unwrap();
        let stderr = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        Self {
            stdin: child.stdin.take(),
            child,
            lines,
            stderr: Some(stderr),
            next_id: 1,
        }
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn notify(&mut self, method: &str) {
        self.send(&json!({ "jsonrpc": "2.0", "method": method }));
    }

    // Sends a request and returns its `result`, failing on an error response
    // or on no response within the deadline.
    fn request(&mut self, method: &str, params: Value) -> Value {
        let response = self.respond(method, params);
        assert!(
            response.get("error").is_none(),
            "{method} failed: {response}"
        );
        response["result"].clone()
    }

    // Sends a request and returns the whole response to it, failing on no
    // response within the deadline.
    fn respond(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let deadline = Instant::now() + RESPONSE_DEADLINE;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self.lines.recv_timeout(left).unwrap_or_else(|e| {
                panic!("no response to {method} ({e}); stderr:\n{}", self.stop())
            });
            let response: Value = serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("{method}: stdout line is not JSON ({e}): {line}"));
            // A notification from the server carries no id, and a request from
            // it carries a `method` and an id of its own numbering; skip both.
            if response["id"] != id || response.get("method").is_some() {
                continue;
            }
            return response;
        }
    }

    // Opens the session and returns the server's answer to `initialize`.
    fn initialize(&mut self) -> Value {
        let init = self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "stdio-test", "version": "0.1" },
            }),
        );
        self.notify("notifications/initialized");
        init
    }

    // Calls a tool and returns the JSON its one text block holds, with its
    // `isError` flag.
    fn call(&mut self, tool: &str) -> (Value, bool) {
        self.call_with(tool, &json!({}))
    }

    // `call`, with the tool's `arguments`.
    fn call_with(&mut self, tool: &str, arguments: &Value) -> (Value, bool) {
        let result = self.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        );
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{tool}: no text block in {result}"));
        let body = serde_json::from_str(text).unwrap_or_else(|e| panic!("{tool}: {e}: {text}"));
        (body, result["isError"] == true)
    }

    // Kills the server if it is still running and returns what it wrote to
    // stderr.
    fn stop(&mut self) -> String {
        let group = nix::unistd::Pid::from_raw(self.child.id().try_into().unwrap());
        let _ = nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL);
        let _ = self.child.wait();
        self.stderr
            .take()
            .map(|handle| handle.join().unwrap_or_default())
            .unwrap_or_default()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

// A HOME holding a config and a package directory with one spec.
fn sandbox() -> (tempfile::TempDir, std::path::PathBuf) {
    let temp = tempfile::TempDir::new().unwrap();
    // macOS gives a temp dir under `/var`, a symlink to `/private/var`.
    let home = temp.path().canonicalize().unwrap();
    let packages = home.join("packages");
    let config = home.join(".config/selfie");
    std::fs::create_dir_all(&packages).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config.yaml"),
        format!(
            "environment: sandbox\npackage_directory: {}\n",
            packages.display()
        ),
    )
    .unwrap();
    std::fs::write(
        packages.join("sandbox-sentinel.yaml"),
        "name: sandbox-sentinel\nenvironments:\n  sandbox:\n    install: \"true\"\n",
    )
    .unwrap();
    (temp, home)
}

#[test]
fn a_client_lists_the_tools_and_calls_them_over_stdio() {
    let (_temp, home) = sandbox();
    let mut server = Server::spawn(&home);

    let init = server.initialize();
    assert_eq!(
        init["serverInfo"]["name"], "selfie-mcp",
        "initialize: {init}"
    );
    assert!(
        init["capabilities"]["tools"].is_object(),
        "initialize: {init}"
    );

    let listed = server.request("tools/list", json!({}));
    let mut names: Vec<&str> = listed["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools/list: {listed}"))
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, TOOLS, "tools/list");

    let (config, failed) = server.call("selfie_config_get");
    assert!(!failed, "selfie_config_get: {config}");
    let mut keys: Vec<&str> = config
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "command_timeout_secs",
            "dotfiles_directory",
            "environment",
            "ignored_config_keys",
            "package_directory",
            "shell_fallback",
            "state_directory",
        ],
        "selfie_config_get: {config}"
    );
    assert_eq!(config["environment"], "sandbox", "{config}");
    assert_eq!(
        config["package_directory"],
        home.join("packages").display().to_string(),
        "{config}"
    );
    assert_eq!(config["ignored_config_keys"], json!([]), "{config}");
    assert_eq!(config["shell_fallback"], Value::Null, "{config}");
    assert!(config["command_timeout_secs"].is_u64(), "{config}");

    let (listing, failed) = server.call("selfie_spec_list");
    assert!(!failed, "selfie_spec_list: {listing}");
    let specs: Vec<&Value> = listing["data"]
        .as_array()
        .unwrap_or_else(|| panic!("selfie_spec_list: {listing}"))
        .iter()
        .filter(|row| row["type"] == "spec_list_item")
        .map(|row| &row["name"])
        .collect();
    assert_eq!(
        specs,
        [&json!("sandbox-sentinel")],
        "selfie_spec_list: {listing}"
    );

    // Closing stdin ends the session, and the server exits cleanly.
    drop(server.stdin.take());
    let deadline = Instant::now() + EXIT_DEADLINE;
    let status = loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "selfie-mcp did not exit after stdin closed; stderr:\n{}",
            server.stop()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}; stderr:\n{}", server.stop());
}

// Both validation tools report a dependency install would refuse as an error in
// the server's own environment, and as a notice in another.
#[test]
fn a_dependency_fault_fails_validation_only_in_the_current_environment() {
    for (environment, level, status) in [
        ("sandbox", "error", "failed"),
        ("elsewhere", "info", "success"),
    ] {
        let (_temp, home) = sandbox();
        std::fs::write(
            home.join("packages/app.yaml"),
            format!(
                "name: app\nenvironments:\n  {environment}:\n    install: \"true\"\n    \
                 dependencies: [absent]\n"
            ),
        )
        .unwrap();
        let mut server = Server::spawn(&home);
        server.initialize();

        for (tool, arguments) in [
            ("selfie_spec_validate", json!({"package": "app"})),
            ("selfie_spec_validate_all", json!({})),
        ] {
            let (result, failed) = server.call_with(tool, &arguments);

            assert_eq!(failed, status == "failed", "{tool}: {result}");
            assert_eq!(result["result"]["status"], status, "{tool}: {result}");
            let levels: Vec<&Value> = result["data"]
                .as_array()
                .unwrap_or_else(|| panic!("{tool}: {result}"))
                .iter()
                .filter(|row| row["type"] == "validation_result")
                .flat_map(|row| row["issues"].as_array().unwrap())
                .filter(|issue| issue["category"] == "dependency")
                .map(|issue| &issue["level"])
                .collect();
            assert_eq!(levels, [&json!(level)], "{tool}: {result}");
        }
        server.stop();
    }
}

// A client such as Claude Desktop can start the server without HOME, and the
// commands it runs read that variable. Only an unset one is filled in: an empty
// or non-UTF-8 one reaches them as it is, as it does from the CLI.
#[test]
fn a_command_sees_the_users_home_when_the_client_set_none() {
    let account = nix::unistd::User::from_uid(nix::unistd::getuid())
        .unwrap()
        .expect("the user running the tests has an account");
    let not_utf8 = OsStr::from_bytes(b"/nowhere/\xff");
    for (given, seen) in [
        (None, account.dir.as_os_str()),
        (Some(OsStr::new("")), OsStr::new("")),
        (Some(not_utf8), not_utf8),
    ] {
        let (_temp, home) = sandbox();
        std::fs::write(
            home.join("packages/home.yaml"),
            format!(
                "name: home\nenvironments:\n  sandbox:\n    install: \"true\"\n    \
                 check: printf %s \"$HOME\" > '{}/seen'\n",
                home.display()
            ),
        )
        .unwrap();
        // It runs the command without a login shell, which would read the real
        // user's profile once HOME names their directory.
        let shell = home.join("shell");
        std::fs::write(&shell, "#!/bin/sh\nexec /bin/sh -c \"$3\"\n").unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut server = Server::spawn_with(&home, |command| {
            command.env("SHELL", &shell);
            match given {
                Some(value) => command.env("HOME", value),
                None => command.env_remove("HOME"),
            };
        });
        server.initialize();

        let (body, failed) =
            server.call_with("selfie_package_check", &json!({ "package": "home" }));

        assert!(!failed, "{given:?}: {body}");
        let read = std::fs::read(home.join("seen")).unwrap();
        assert_eq!(OsStr::from_bytes(&read), seen, "{given:?}");
    }
}

// A command that fails while contacting a remote names its URL, and the URL can
// carry a credential. No tool may hand that to the client.
#[test]
fn a_failing_command_sends_the_client_no_url_credential() {
    // The text is in a file, so no command names the token.
    let command = "cat leaky.txt; cat leaky.txt >&2; exit 3";
    let (_temp, home) = sandbox();
    let packages = home.join("packages");
    std::fs::write(packages.join("leaky.txt"), leaky_text()).unwrap();
    std::fs::write(
        packages.join("leaky.yaml"),
        format!(
            "name: leaky\nenvironments:\n  sandbox:\n    install: \"{command}\"\n    \
             installed_by: \"{command}\"\ndotfiles:\n  - command: \"{command}\"\n    \
             target: \"~/deployed\"\n"
        ),
    )
    .unwrap();
    let mut server = Server::spawn(&home);
    server.initialize();

    let named = json!({ "package": "leaky" });
    for (tool, arguments, copies) in [
        // Both pipes of an install are forwarded.
        ("selfie_package_install", &named, 2),
        ("selfie_package_installed_by", &named, 1),
        ("selfie_dotfiles_deploy", &json!({}), 1),
    ] {
        let (body, failed) = server.call_with(tool, arguments);
        let body = body.to_string();

        assert!(failed, "{tool}: {body}");
        assert_secret_free(&body, FIXTURE_TOKEN, tool);
        // Positive control: the command ran and its output was forwarded.
        for line in LEAKY_TEXT_REDACTED {
            assert!(
                body.matches(line).count() >= copies,
                "{tool} does not carry {line:?}: {body}"
            );
        }
    }
    let logged = server.stop();
    assert_secret_free(&logged, FIXTURE_TOKEN, "the server's log");
}

// Both installed-by tools give a failing command's error as one string: selfie's
// words, then what the command wrote, its escape sequences removed.
#[test]
fn a_failing_installed_by_commands_error_keeps_selfies_words() {
    let (_temp, home) = sandbox();
    let packages = home.join("packages");
    std::fs::write(
        packages.join("tool.yaml"),
        "name: tool\nenvironments:\n  sandbox:\n    install: \"true\"\n    \
         installed_by: \"cat words >&2; exit 3\"\n",
    )
    .unwrap();
    let mut server = Server::spawn(&home);
    server.initialize();

    let end = "\n".repeat(1000);
    let blank = "\n".repeat(3000);
    let buried = format!("{0}error: x{0}", "\n".repeat(1500));
    let cut = |elided| format!(": {end}… ({elided} bytes elided) …{end}");
    for (stderr, wrote) in [
        ("10%\r50%\rdone", ": 10%\r50%\rdone"),
        ("one\r\ntwo\r\n", ": one\r\ntwo\r\n"),
        ("a\u{1b}[2Jb", ": ab"),
        ("", ""),
        ("\n", ""),
        // What was cut from between two blank ends may show, so its marker stays.
        (&blank, &cut(1000)),
        (&buried, &cut(1008)),
    ] {
        std::fs::write(packages.join("words"), stderr).unwrap();
        let expected = json!(format!("Installed-by command failed (exit code 3){wrote}"));
        for (tool, arguments) in [
            ("selfie_package_installed_by", json!({ "package": "tool" })),
            ("selfie_package_installed_by_all", json!({})),
        ] {
            let (body, failed) = server.call_with(tool, &arguments);
            assert!(failed, "{tool}: {body}");
            assert!(holds(&body, &expected), "{tool}, {stderr:?}: {body}");
        }
    }
}

// Whether `value` is, or holds at any depth, `wanted`.
fn holds(value: &serde_json::Value, wanted: &serde_json::Value) -> bool {
    value == wanted
        || match value {
            serde_json::Value::Array(items) => items.iter().any(|item| holds(item, wanted)),
            serde_json::Value::Object(fields) => fields.values().any(|item| holds(item, wanted)),
            _ => false,
        }
}

// The installers a successful command prints reach the client. A name holding an `@`
// is no credential, so it still matches the package it names.
#[test]
fn a_successful_installed_by_check_sends_the_client_no_url_credential() {
    let (_temp, home) = sandbox();
    let packages = home.join("packages");
    std::fs::write(packages.join("leaky.txt"), leaky_text()).unwrap();
    for (name, command) in [
        ("leaky", "cat leaky.txt"),
        ("python@3.14", "echo python@3.14"),
    ] {
        std::fs::write(
            packages.join(format!("{name}.yaml")),
            format!(
                "name: \"{name}\"\nenvironments:\n  sandbox:\n    install: \"true\"\n    \
                 installed_by: \"{command}\"\n"
            ),
        )
        .unwrap();
    }
    let mut server = Server::spawn(&home);
    server.initialize();

    let (body, failed) = server.call_with(
        "selfie_package_installed_by",
        &json!({ "package": "leaky" }),
    );
    let text = body.to_string();
    assert!(!failed, "{text}");
    assert_eq!(body["result"]["outcome"], "found", "{text}");
    assert_secret_free(&text, FIXTURE_TOKEN, "the installers");
    for line in LEAKY_TEXT_REDACTED {
        assert!(text.contains(line), "no {line:?}: {text}");
    }

    let (body, failed) = server.call_with(
        "selfie_package_installed_by",
        &json!({ "package": "python@3.14" }),
    );
    let text = body.to_string();
    assert!(!failed, "{text}");
    assert_eq!(body["result"]["outcome"], "clean", "{text}");
    assert!(text.contains(r#""installed_by":["python@3.14"]"#), "{text}");
}

// A file's lines reach the client as a diff, which hides whatever stands before an
// `@`. A command's output keeps the same `python@3.14`, as the test above shows.
#[test]
fn a_conflicts_diff_sends_the_client_nothing_before_an_at_sign() {
    let (_temp, home) = sandbox();
    let packages = home.join("packages");
    let ours = format!("proxy = alice:{FIXTURE_TOKEN}@proxy.corp:8080\n");
    std::fs::write(packages.join("proxyrc"), ours).unwrap();
    std::fs::write(home.join(".proxyrc"), "brew python@3.14\n").unwrap();
    std::fs::write(
        packages.join("proxied.yaml"),
        "name: proxied\nenvironments:\n  sandbox:\n    install: \"true\"\n\
         dotfiles:\n  - source: proxyrc\n    target: ~/.proxyrc\n",
    )
    .unwrap();
    let mut server = Server::spawn(&home);
    server.initialize();

    let (body, _) = server.call_with("selfie_dotfiles_deploy", &json!({ "name": "proxied" }));

    let text = body.to_string();
    assert_secret_free(&text, FIXTURE_TOKEN, "the conflict");
    let diff = body["data"][0]["diff"].as_str().expect(&text);
    let lines: Vec<&str> = diff.lines().skip(3).collect();
    assert_eq!(
        lines,
        ["-brew ***@3.14", "+proxy = ***@proxy.corp:8080"],
        "{text}"
    );
}

// An unknown argument comes back as a tool error an assistant can read and
// correct, not as a JSON-RPC error, which `request` fails on. Its text names the
// argument and the ones the tool has.
#[test]
fn an_unknown_argument_is_a_tool_error_naming_it() {
    let (_temp, home) = sandbox();
    let mut server = Server::spawn(&home);
    server.initialize();

    for (tool, arguments, refusal) in [
        (
            "selfie_dotfiles_deploy",
            json!({ "dryRun": true }),
            "unknown field `dryRun`, expected one of `name`, `dry_run`, `auto_accept`",
        ),
        (
            "selfie_sync_pull",
            json!({ "dry_run": true }),
            "unknown field `dry_run`, there are no fields",
        ),
    ] {
        let result = server.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        );

        assert_eq!(result["isError"], true, "{tool}: {result}");
        assert_eq!(
            result["content"],
            json!([{
                "type": "text",
                "text": format!("failed to deserialize parameters: {refusal}"),
            }]),
            "{tool}"
        );
    }
}

// A pull that would replace an ignored local file is an error result naming the
// file, and the file keeps its bytes.
#[test]
fn a_pull_over_an_ignored_local_file_is_an_error_naming_it() {
    let (_temp, home) = sandbox();
    let packages = home.join("packages");
    std::fs::write(packages.join(".gitignore"), ".env\n").unwrap();
    package_repo_with_remote(&home);
    push_from_another_machine(&home, ".env", "remote\n");
    std::fs::write(packages.join(".env"), "local only\n").unwrap();

    let mut server = Server::spawn(&home);
    server.initialize();
    let (body, is_error) = server.call("selfie_sync_pull");

    assert_eq!(
        std::fs::read_to_string(packages.join(".env")).unwrap(),
        "local only\n"
    );
    assert!(is_error, "{body}");
    assert_eq!(body["result"]["step"], "fast_forward", "{body}");
    assert_eq!(body["result"]["status"], "failure", "{body}");
    let error = body["result"]["error"].as_str().unwrap_or_default();
    assert!(
        error.lines().any(|line| line.trim() == ".env"),
        "the file is not named: {body}"
    );
}

// A package directory that is not an absolute path would be read from the
// directory the client started the server in, so the server refuses to start
// and says which setting to fix. Stdin is closed, so a server that started
// anyway reads EOF and exits rather than waiting.
#[test]
fn a_relative_package_directory_stops_the_server_starting() {
    let (_temp, home) = sandbox();
    let start = home.join("start");
    std::fs::create_dir_all(start.join("pkgs")).unwrap();
    std::fs::write(
        home.join(".config/selfie/config.yaml"),
        "environment: sandbox\npackage_directory: pkgs\n",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_selfie-mcp"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("SELFIE_CONFIG_DIR", home.join(".config/selfie"))
        .env("SHELL", "/bin/sh")
        .current_dir(&start)
        .stdin(Stdio::null())
        .output()
        .expect("selfie-mcp runs");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("package_directory 'pkgs' is not an absolute path"),
        "{stderr}"
    );
}

// Runs `git` in `dir`, reading no configuration but the repository's own, and returns
// its stdout.
fn git(dir: &Path, args: &[&str]) -> String {
    let output = test_common::isolated_git()
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

// The home directory is the repository that holds the packages. A secret target there
// is refused until git ignores it, and then deploys and is left out of a push.
#[test]
fn a_secret_in_a_home_repository_deploys_only_once_git_ignores_it() {
    let (_temp, home) = sandbox();
    let spec = home.join("packages/foo.yaml");
    std::fs::write(
        &spec,
        "name: foo\nenvironments:\n  sandbox:\n    install: \"true\"\ndotfiles:\n  - \
         command: \"echo inert-credential\"\n    target: ~/etc/token\n",
    )
    .unwrap();
    let remote = home.join("remote.git");
    git(&home, &["init", "-q", "-b", "main"]);
    git(&home, &["init", "-q", "--bare", "remote.git"]);
    std::fs::write(home.join(".gitignore"), "/remote.git/\n").unwrap();
    for (key, value) in [
        ("user.email", "t@t.example"),
        ("user.name", "t"),
        ("commit.gpgsign", "false"),
    ] {
        git(&home, &["config", key, value]);
    }
    git(&home, &["add", "-A"]);
    git(&home, &["commit", "-q", "-m", "init"]);
    git(
        &home,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&home, &["push", "-q", "-u", "origin", "main"]);

    let mut server = Server::spawn(&home);
    server.initialize();
    let (refused, failed) = server.call("selfie_dotfiles_deploy");
    assert!(failed, "{refused}");
    let row = refused["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["type"] == "dotfile_refused")
        .unwrap_or_else(|| panic!("no refusal in {refused}"));
    assert_eq!(row["condition"], "in_repository", "{refused}");
    assert!(!home.join("etc/token").exists());

    std::fs::write(
        home.join(".gitignore"),
        "/remote.git/\n/etc/token\n.selfie-*\n",
    )
    .unwrap();
    let (deployed, failed) = server.call("selfie_dotfiles_deploy");
    assert!(!failed, "{deployed}");
    assert_eq!(
        std::fs::read_to_string(home.join("etc/token")).unwrap(),
        "inert-credential\n"
    );

    // Files outside the packages are pushed only when asked for, so without this the
    // push would leave the token out whatever git ignores.
    let (pushed, failed) =
        server.call_with("selfie_sync_push", &json!({ "include_ungrouped": true }));
    assert!(!failed, "{pushed}");
    let ignore = git(&remote, &["show", "main:.gitignore"]);
    assert!(ignore.contains("/etc/token"), "the push must have run");
    // The result names each committed path and what the commit does to it.
    let rows: Vec<_> = pushed["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["type"] == "sync_commit_created")
        .flat_map(|row| row["files"].as_array().unwrap())
        .collect();
    let committed = git(&remote, &["ls-tree", "-r", "--name-only", "main"]);
    assert!(!rows.is_empty(), "{pushed}");
    for row in rows {
        let path = row["path"].as_str().unwrap();
        assert!(committed.lines().any(|line| line == path), "{pushed}");
    }
    let published = git(&remote, &["ls-tree", "-r", "--name-only", "main"]);
    assert!(!published.contains("etc/token"), "{published}");
}

// A refusal that lists several files quotes each path. A quote or a backslash in
// the directory is escaped, so it cannot read as the end of a path, and
// `conflicting_paths` gives each path as it is.
#[test]
fn a_quote_in_a_directory_does_not_end_a_listed_path() {
    let (_temp, home) = sandbox();
    for (directory, shown) in [
        ("plain dir", "plain dir"),
        ("re\"po", r#"re\"po"#),
        (r"re\po", r"re\\po"),
    ] {
        let packages = home.join(directory);
        std::fs::create_dir_all(&packages).unwrap();
        std::fs::write(
            home.join(".config/selfie/config.yaml"),
            format!(
                "environment: sandbox\npackage_directory: '{}'\n",
                packages.display()
            ),
        )
        .unwrap();
        for file in ["two.yml", "two.yaml"] {
            std::fs::write(
                packages.join(file),
                "name: two\nenvironments:\n  sandbox:\n    install: \"true\"\n",
            )
            .unwrap();
        }
        let mut server = Server::spawn(&home);
        server.initialize();

        let response = server.respond(
            "tools/call",
            json!({
                "name": "selfie_spec_create",
                "arguments": { "package": "two", "environment": "sandbox", "install": "true" },
            }),
        );

        let message = response["error"]["message"].as_str().unwrap_or_default();
        let shown = format!("{}/{shown}", home.display());
        let sentence = format!(
            "2 package specs claim the name 'two', \"{shown}/two.yaml\" and \"{shown}/two.yml\"; \
             all but one must be removed."
        );
        assert!(message.contains(&sentence), "{sentence}\nin: {response}");
        assert_eq!(
            response["error"]["data"]["conflicting_paths"],
            json!([packages.join("two.yaml"), packages.join("two.yml")])
        );
    }
}

// A status and a listing say which program came from where, and what the install
// command names. `conflicts` leaves out the package whose folder names no
// installer, and still counts it.
#[test]
fn a_package_from_another_installer_is_a_conflict() {
    let (_temp, home) = sandbox();
    for (name, folder) in [
        ("sandbox-stray", ".cargo/bin"),
        ("sandbox-placed", ".local/bin"),
    ] {
        std::fs::write(
            home.join(format!("packages/{name}.yaml")),
            format!(
                "name: {name}\nexecutables: [{name}, sandbox-missing]\nenvironments:\n  sandbox:\n    install: \"brew install {name}\"\n"
            ),
        )
        .unwrap();
        std::fs::create_dir_all(home.join(folder)).unwrap();
        test_common::write_executable(&home.join(folder).join(name), "");
    }
    let stray = json!({
        "state": "conflict",
        "programs": [
            { "name": "sandbox-stray", "from": [{ "installer": "cargo" }] },
            { "name": "sandbox-missing", "from": [] },
        ],
        "expected": ["homebrew"],
    });
    let mut server = Server::spawn(&home);
    server.initialize();

    let (status, _) = server.call_with(
        "selfie_package_status",
        &json!({ "package": "sandbox-stray" }),
    );
    assert_eq!(status["data"][0]["installed_by"], stray, "{status}");

    let rows = |body: &Value| -> Vec<(Value, Value)> {
        body["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["type"] == "package_list_item")
            .map(|row| (row["name"].clone(), row["installed_by"].clone()))
            .collect()
    };
    let (conflicts, _) = server.call_with("selfie_package_list", &json!({ "conflicts": true }));
    assert_eq!(rows(&conflicts), [(json!("sandbox-stray"), stray)]);
    let summary = conflicts["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["type"] == "package_list_summary")
        .unwrap();
    assert_eq!(summary["conflicts_count"], 1, "{conflicts}");
    assert_eq!(summary["total_packages"], 3, "{conflicts}");

    let (all, _) = server.call_with("selfie_package_list", &json!({}));
    let named = |name: &str| {
        let rows = rows(&all);
        rows.into_iter().find(|(row, _)| row == name).unwrap().1
    };
    assert_eq!(named("sandbox-sentinel"), Value::Null);
    let placed = named("sandbox-placed");
    assert_eq!(placed["state"], "clean", "{placed}");
    assert_eq!(
        placed["programs"][0]["from"],
        json!([{ "installer": null, "folder": home.join(".local/bin") }])
    );
}
