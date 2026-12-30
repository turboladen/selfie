---
name: run-selfie
description: Drive the selfie-mcp JSON-RPC/stdio server in a throwaway sandbox HOME — list its tools, call one, read the result — and run several selfie CLI commands against one sandbox. Use when asked to call or inspect an MCP tool, or to watch state change across CLI commands. For a single CLI command, `just sandbox-run` in CLAUDE.md is enough.
---

`selfie-mcp` reads `$HOME` for config and dotfile targets, so it is driven inside a throwaway
sandbox `HOME`. `.claude/skills/run-selfie/driver.mjs` is the harness: a Node script that mints the
sandbox, spawns the server, performs the `initialize` handshake, and lists or calls tools. All paths
below are relative to the repo root. It needs `cargo`, `just` and any modern Node.

## MCP server

The driver does **not** build `selfie-mcp`. Build it first, or set `SELFIE_MCP_BIN` to another
build; the default is `./target/release/selfie-mcp`, relative to the current directory.

```bash
cargo build --release -p selfie-mcp

home=$(node .claude/skills/run-selfie/driver.mjs sandbox)
# -> /var/folders/.../selfie-mcp-sandbox.XXXXXX

node .claude/skills/run-selfie/driver.mjs list-tools "$home"
# -> selfie_dotfiles_deploy - Deploy dotfiles to their target locations. ...

node .claude/skills/run-selfie/driver.mjs call "$home" selfie_package_list '{}'
# -> { "data": [ { "environments": ["sandbox"], "name": "sandbox-sentinel",
# ->     "status": "installed", "type": "package_list_item" } ],
# ->   "result": { "message": "Package listing completed with 1 valid package(s) in environment 'sandbox'",
# ->     "status": "success", "steps": { "completed": 2, "total": 2 } } }

node .claude/skills/run-selfie/driver.mjs call "$home" selfie_spec_info '{"package":"sandbox-sentinel"}'
```

| driver.mjs command               | what it does                                                                                |
| -------------------------------- | ------------------------------------------------------------------------------------------- |
| `sandbox`                        | mints a throwaway sandbox `HOME` (config + one `sandbox-sentinel` package), prints its path |
| `list-tools <home>`              | connects, initializes, lists every MCP tool with its first description line                 |
| `call <home> <tool> [json-args]` | connects, initializes, calls one tool, prints its `content` blocks                          |

Each `list-tools` or `call` spawns one fresh `selfie-mcp` and tears it down, so only what is on disk
in that `HOME` carries over between invocations.

The sandbox covers config and filesystem reads, not execution. `selfie-mcp` uses a real
`ShellCommandRunner`: `selfie_package_install`, `check`, `installed_by` and any package's `command:`
dotfile source run for real on this machine, and `selfie_dotfiles_deploy` can write to any absolute
target path a package spec names. Fixtures must use inert commands (`true`, `echo ...`).

`cargo run -p selfie-mcp` reads and writes your real `$HOME`, and blocks waiting for a JSON-RPC
client on stdin. It is meant to be launched by an MCP host, not run by hand.

## Several CLI commands against one sandbox

`just sandbox-run` mints a new `HOME` per invocation, so state does not carry between two calls. To
watch state change, take the sandbox it prints and drive the binary yourself:

```bash
home=$(just sandbox-run package list 2>&1 | grep '^sandbox HOME: ' | sed 's/^sandbox HOME: //')
bin="$(cargo build -p selfie-cli --message-format=json-render-diagnostics \
    | sed -n 's/.*"executable":"\([^"]*\/selfie\)".*/\1/p' | tail -1)"
env -i PATH="$PATH" HOME="$home" XDG_CONFIG_HOME="$home/.config" \
  SELFIE_CONFIG_DIR="$home/.config/selfie" SHELL=/bin/sh TERM=dumb \
  "$bin" spec info sandbox-sentinel
```

- Match only the `sandbox HOME:` line. A looser pattern also matches the later "Package directory:"
  line, and the two paths concatenate into one broken multi-line `HOME`.
- Resolve the binary through `cargo build`'s JSON output. A customized `CARGO_TARGET_DIR` moves the
  real output, and a hardcoded `target/debug/selfie` then runs a stale binary or nothing.
- Build in the ambient environment, not the sandboxed one: `rustup` needs the real `HOME` to resolve
  a toolchain.

## Gotchas

- **`selfie-mcp` takes no CLI flags at all**: no `--help`, no `--package-directory`. Its only config
  inputs are environment variables (`SELFIE_CONFIG_DIR` beats `XDG_CONFIG_HOME`, which beats
  `HOME`-derived defaults) and the YAML config file they resolve to.
- **Every MCP tool that names a package uses the JSON field `package`, not `name`.** A wrong field
  fails server-side deserialization
  (`` failed to deserialize parameters: unknown field `name`, expected `package` ``), not a
  client-side schema check. Read `inputSchema.properties` from `list-tools` output, or grep
  `crates/mcp-server/src/server.rs`.
- **The stdio framing is one bare JSON value per line**, with no LSP-style `Content-Length` header.
  A driver written for header framing hangs forever on the first `readline`.
- **`./target/release/selfie-mcp` run bare exits with
  `Error: connection closed: initialize request`.** That is a server with no client, not a failure.
  Drive it through `driver.mjs`.
- **`selfie config` has no `get` subcommand**, only `validate`, which prints the resolved settings.
- **`driver.mjs sandbox` uses Node's `os.tmpdir()` and does not refuse a relative `$TMPDIR`**, which
  `just sandbox-run` does. A relative `HOME` resolves against the repo.
