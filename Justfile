# Selfie Development Tasks

# Show available commands
default:
    @just --list

# CI calls these same recipes (`.github/workflows/`), so a recipe
# changed here changes CI with it. The typos job is the one exception: it
# uses the crate-ci action, which pins the tool version.

# `hack` and `test-no-mocks` are left out because each builds selfie again in a
# configuration no other gate shares, and `deps-check` because it needs the
# network and can fail with no change to the tree.

# Run every gate CI runs except `hack`, `test-no-mocks` and `deps-check`, in order, stopping at the first failure
check: fmt typos clippy build test docs-check
    @echo "All checks passed."

# Format code
fmt:
    cargo fmt
    dprint fmt

# Check formatting without modifying
fmt-check:
    cargo fmt --check
    dprint check

# Spell-check the tree
typos:
    @command -v typos >/dev/null || { echo "typos is not installed; run: cargo install typos-cli" >&2; exit 1; }
    typos

# Lint with clippy (zero warnings)
clippy:
    cargo clippy --workspace --all-targets -- -D warnings

# Tests build into their own directory, nested under the target directory cargo
# reports. A test build compiles `selfie` with `with_mocks`, which `test-common`
# requests, and its binaries would otherwise overwrite the `selfie` and
# `selfie-mcp` in `target/debug` that a normal build leaves free of mocks. The
# intermediate artifacts stay in the main target directory, so the third-party
# crates both builds share are compiled once.
#
# The shell line that sets `target_directory` to the directory cargo builds into,
# which `CARGO_TARGET_DIR` and `build.target-dir` both move. It parses cargo's
# JSON, so no quoting in the path can break it.
find_target := '''target_directory="$(cargo metadata --format-version 1 --no-deps | python3 -c "import json, sys; print(json.load(sys.stdin)['target_directory'])")"'''
# The shell line that points a cargo command at the test directory.
use_test_dir := find_target + '''; export CARGO_BUILD_BUILD_DIR="$target_directory" CARGO_TARGET_DIR="$target_directory/test"'''

# Run all tests
[positional-arguments]
test *args:
    {{ use_test_dir }}; cargo test --workspace "$@"

# Test library only
[positional-arguments]
test-lib *args:
    {{ use_test_dir }}; cargo test -p selfie "$@"

# Test the CLI and the escaping it shares
[positional-arguments]
test-cli *args:
    {{ use_test_dir }}; cargo test -p selfie-cli -p selfie-escape "$@"

# Test MCP server only
[positional-arguments]
test-mcp *args:
    {{ use_test_dir }}; cargo test -p selfie-mcp "$@"

# `test-common` turns `selfie`'s `with_mocks` feature on in every test build, so
# a test run cannot show that `selfie` compiles without it. This checks each
# feature on its own with the dev-dependencies removed, which drops `test-common`.

# Check that the library compiles with each feature on its own
hack:
    @command -v cargo-hack >/dev/null || { echo "cargo-hack is not installed; run: cargo install cargo-hack" >&2; exit 1; }
    cargo hack --each-feature check -p selfie --no-dev-deps

# Fetches the RustSec database, so it needs the network, and a new advisory can
# fail it on an unchanged tree. `deny.toml` holds the rules.

# Check dependencies for advisories, duplicate versions, licenses and sources
deps-check:
    @command -v cargo-deny >/dev/null || { echo "cargo-deny is not installed; run: cargo install --locked cargo-deny" >&2; exit 1; }
    cargo deny --workspace --locked check

# cargo cannot turn `with_mocks` off in a test build: `test-common` requests it,
# and cargo gives every user of `selfie` in one build the same features. So this
# works on a copy of the workspace where `test-common` depends on a second copy of
# `selfie` under another name, which leaves the `selfie` under test without the
# feature. `--lib` alone, because the integration tests call functions that exist
# only with it. The copy comes from the working tree, and `tar -m` stamps it with
# the current time so that cargo rebuilds it. Its target directory is kept, so
# only the first run compiles the dependencies.

# Run the library's unit tests with the `with_mocks` feature off
[positional-arguments]
test-no-mocks *args:
    #!/usr/bin/env bash
    set -euo pipefail
    {{ find_target }}
    copy="$target_directory/no-mocks/src"
    rm -rf "$copy"
    mkdir -p "$copy"
    tar -cf - Cargo.toml Cargo.lock crates docs | tar -xmf - -C "$copy"
    cd "$copy"
    cp -R crates/selfie crates/selfie-shadow
    perl -pi -e 's/^name = "selfie"$/name = "selfie-shadow"/' crates/selfie-shadow/Cargo.toml
    perl -pi -e 's|^selfie = \{ path = "../selfie/"|selfie = { package = "selfie-shadow", path = "../selfie-shadow/"|' \
        crates/test-common/Cargo.toml

    export CARGO_TARGET_DIR="$target_directory/no-mocks/target" CARGO_BUILD_BUILD_DIR="$target_directory/no-mocks/target"
    artifacts="$target_directory/no-mocks/artifacts.json"
    cargo test -p selfie --lib --no-run --message-format=json-render-diagnostics > "$artifacts"
    # If either edit above stops matching, the feature comes back on and the
    # tests pass for the wrong reason, so read the features cargo built with.
    built="$(grep '"reason":"compiler-artifact".*/crates/selfie#' "$artifacts" || true)"
    if [ -z "$built" ]; then
        echo "the build reported no artifact for selfie, so its features could not be checked" >&2
        exit 1
    fi
    if grep -q '"features":\[[^]]*"with_mocks"' <<< "$built"; then
        echo "selfie was built with with_mocks, so this run would not test it without the feature" >&2
        exit 1
    fi
    cargo test -p selfie --lib "$@"

# `cargo build` selects `default-members`, which leave out `test-common` so that
# its `selfie[with_mocks]` dependency does not reach the binaries. The build's
# own artifact messages list the features each crate was compiled with, and the
# recipe fails if any artifact carries `with_mocks`, which happens when a crate
# that depends on `selfie[with_mocks]` joins `default-members`. The binaries
# are already built by then, so rebuild after fixing it.

# Build the crates that make the binaries, and check they carry no mocks
build:
    #!/usr/bin/env bash
    set -euo pipefail
    artifacts="$(mktemp)"
    trap 'rm -f "$artifacts"' EXIT
    cargo build --message-format=json-render-diagnostics > "$artifacts"
    # An empty or reshaped message stream would pass the check below for the wrong
    # reason, so require the one artifact it is about.
    if ! grep -q '"reason":"compiler-artifact".*crates/selfie#' "$artifacts"; then
        echo "the build reported no artifact for selfie, so its features could not be checked" >&2
        exit 1
    fi
    if grep -q '"reason":"compiler-artifact".*"features":\[[^]]*"with_mocks"' "$artifacts"; then
        echo "a build artifact has the with_mocks feature, so the binaries link mocks; check default-members in Cargo.toml" >&2
        exit 1
    fi

# Install the CLI and the MCP server, built with the tested Cargo.lock
install:
    cargo install --path crates/cli --locked
    cargo install --path crates/mcp-server --locked

# The release workflow (`.github/workflows/release.yml`) runs this once per
# target, each on a runner of that target's own architecture, because the recipe
# runs the `selfie` it built. One build makes both binaries. The archive names
# carry no version, so that `releases/latest/download/<name>` is a link that
# never changes. shasum writes the format that both `shasum -c` and
# `sha256sum -c` read. COPYFILE_DISABLE keeps macOS tar from adding a `._` file
# beside each entry.

# Build a target's CLI and MCP server archives, with checksums, into `dist` in the target directory
[positional-arguments]
dist target:
    #!/usr/bin/env bash
    set -euo pipefail
    target="$1"
    {{ find_target }}
    cargo build --release --locked --target "$target" -p selfie-cli -p selfie-mcp

    built="$target_directory/$target/release"
    dist="$target_directory/dist"
    "$built/selfie" --version

    package() {
        local binary="$1" readme="$2" name="$1-$target"
        rm -rf "${dist:?}/$name"*
        mkdir -p "$dist/$name"
        cp "$built/$binary" LICENSE "$readme" "$dist/$name/"
        COPYFILE_DISABLE=1 tar -czf "$dist/$name.tar.gz" -C "$dist" "$name"
        rm -rf "${dist:?}/$name"
        (cd "$dist" && shasum -a 256 "$name.tar.gz" | tee "$name.tar.gz.sha256")
    }
    package selfie README.md
    package selfie-mcp crates/mcp-server/README.md

# The section is the text between the version's `## [X.Y.Z]` heading and the
# next `## ` heading or link definition. A missing section, or one still headed
# "Unreleased", is an error. Notes generated from commit subjects would hide the
# mistake until after the release is public.

# Print the CHANGELOG.md section for a tag, or for the current version when no tag is given
[positional-arguments]
release-notes tag="":
    #!/usr/bin/env python3
    import json, re, subprocess, sys

    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--no-deps", "--locked"]))
    versions = {p["name"]: p["version"] for p in metadata["packages"]
                if p["name"] in ("selfie-cli", "selfie-mcp")}
    if len(versions) != 2 or len(set(versions.values())) != 1:
        sys.exit(f"selfie-cli and selfie-mcp must have the same version, got {versions}")
    version = versions["selfie-cli"]

    tag = sys.argv[1] if len(sys.argv) > 1 else ""
    if tag and tag != f"v{version}":
        sys.exit(f"the tag '{tag}' does not match the crates' version; expected 'v{version}'")

    try:
        changelog = open("CHANGELOG.md", encoding="utf-8").read()
    except FileNotFoundError:
        sys.exit("CHANGELOG.md does not exist, so there are no release notes")
    section = re.search(
        rf"^## \[{re.escape(version)}\](?P<rest>.*)\n(?P<body>(?:(?!## |\[[^\]]+\]: ).*(?:\n|\Z))*)",
        changelog, re.MULTILINE)
    if not section or not section["body"].strip():
        sys.exit(f"CHANGELOG.md has no '## [{version}]' section with text in it")
    if "unreleased" in section["rest"].lower():
        sys.exit(f"the CHANGELOG.md section for {version} is still marked Unreleased; give it a date")
    # GitHub shows a newline inside a release's paragraph as a line break, and the
    # changelog is wrapped, so each paragraph and list item is joined onto one
    # line. Fenced code keeps its lines.
    parts = re.split(r"(^```.*?^```$)", section["body"].strip(), flags=re.MULTILINE | re.DOTALL)
    parts[::2] = [re.sub(r"(?<=\S)\n(?! *(?:[-*+] |[>|#]|\d+\. )|\n|\Z) *", " ", p) for p in parts[::2]]
    print("".join(parts))

# `--all-features` documents the `with_mocks` items too; without it their
# links go unchecked. The previous run's output is removed first: with a reused
# target directory, `cargo doc` exits 101 because `doc/selfie` is not empty,
# which is stale output and not a broken doc comment. The path is asked of
# cargo because `CARGO_TARGET_DIR` and `build.target-dir` both move it.
#
# Expect one cargo warning about an output filename collision on
# `selfie/index.html`: `selfie` is documented both as a workspace member and as
# test-common's dependency. It is a cargo warning, not a rustdoc one, so
# `-D warnings` does not turn it into an error. Do not chase it.

# Build the docs with a broken intra-doc link as an error
docs-check:
    {{ find_target }}; rm -rf "$target_directory/doc"
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --workspace --all-features

# Run the CLI against a throwaway sandbox: `just sandbox-run package list`
[positional-arguments]
sandbox-run *ARGS:
    #!/usr/bin/env bash
    set -euo pipefail

    tmp="${TMPDIR:-/tmp}"
    # A guard, not a hope, and it runs before mktemp rather than on its result.
    # `HOME` is the whole sandbox: a `~` dotfile target and the deploy-state
    # fallback resolve against it, and a relative one resolves against the
    # current directory instead — which is the repository. A relative `TMPDIR` is
    # how that happens, and mktemp passes it straight through, so checking
    # afterwards would leave the stray directory already created here.
    case "$tmp" in
        /*) ;;
        *) echo "refusing to run: TMPDIR '$tmp' is not absolute" >&2; exit 1 ;;
    esac

    root="${tmp%/}/selfie-sandbox"
    home="$(mktemp -d "${root}.XXXXXX")"

    mkdir -p "$home/.config/selfie" "$home/packages"
    cat > "$home/.config/selfie/config.yaml" <<EOF
    environment: sandbox
    package_directory: $home/packages
    EOF
    # Quoted delimiter: nothing here is meant to be expanded, and an unquoted one
    # would silently substitute a `$` someone later adds to the fixture.
    cat > "$home/packages/sandbox-sentinel.yaml" <<'EOF'
    name: sandbox-sentinel
    environments:
      sandbox:
        install: "true"
    EOF

    # Asked of cargo rather than assembled from `target/debug`: `CARGO_TARGET_DIR`
    # and `build.target-dir` both move the output, and a hardcoded path then runs
    # whatever binary an earlier build happened to leave there. A stale binary is
    # worse than a missing one — it runs, and it lies about which code you tested.
    #
    # Captured inside the `if` for the same reason the gate below is: `set -e`
    # aborts on the assignment form, so a build that fails to compile would take
    # the script out before the diagnostic naming the sandbox could be printed.
    if ! bin="$(cargo build -p selfie-cli --message-format=json-render-diagnostics \
        | sed -n 's/.*"executable":"\([^"]*\/selfie\)".*/\1/p' | tail -1)"; then
        echo "refusing to run: cargo could not build selfie-cli" >&2
        exit 1
    fi
    if [ ! -x "$bin" ]; then
        echo "refusing to run: cargo did not report a selfie binary to run" >&2
        exit 1
    fi

    echo "sandbox HOME: $home"
    echo "NOTE: this sandboxes config and filesystem reads only. install, check and"
    echo "      installed-by commands, and any 'command:' dotfile source, still run for real"
    echo "      on this machine. Use inert commands such as 'true' in fixtures."

    run() {
        env -i PATH="$PATH" HOME="$home" XDG_CONFIG_HOME="$home/.config" \
            SELFIE_CONFIG_DIR="$home/.config/selfie" SHELL=/bin/sh \
            TERM="${TERM:-dumb}" "$bin" "$@"
    }

    # The gate. `package list` prints the package directory it read. The gate
    # passes only when that line names the sandbox's own directory, as
    # `~/packages` against the sandbox `HOME`, as `$home/packages`, or as its
    # canonical path, and the listing after it names `sandbox-sentinel`.
    #
    # Captured inside the `if` rather than by a plain assignment because `set -e`
    # aborts on the assignment form, and a missing or unreadable config is exactly
    # what makes `package list` exit non-zero — so the diagnostic below would never
    # reach the reader in the case it was written for.
    if ! gate="$(run --no-color package list 2>&1)"; then
        echo "gate failed: the sandbox run exited non-zero; refusing to run" >&2
        printf '%s\n' "$gate" >&2
        exit 1
    fi

    canonical="$(cd "$home" && pwd -P)"
    # `case` rather than a pipe into `grep -q`: under `set -o pipefail`, grep
    # exiting on its first match can SIGPIPE the writer and fail a gate that
    # passed. That already happened here once.
    case "$gate" in
        *"Packages: ~/packages"$'\n'*"sandbox-sentinel"*) ;;
        *"Packages: $home/packages"$'\n'*"sandbox-sentinel"*) ;;
        *"Packages: $canonical/packages"$'\n'*"sandbox-sentinel"*) ;;
        *)
            echo "gate failed: the binary did not read the sandbox config; refusing to run" >&2
            printf '%s\n' "$gate" >&2
            exit 1
            ;;
    esac

    # `"$@"`, never `{{ ARGS }}`. just interpolates the latter as unquoted text,
    # which splits `spec search "search tool"` into two patterns and hands a `;`
    # or a backtick inside an argument straight to this shell — where `HOME` is
    # still the developer's, so the sandbox is bypassed by the very thing it was
    # given to run. `[positional-arguments]` is what puts the arguments in `$@`.
    run "$@"

# The xtask binary builds into its own target directory, so a recipe below
# does not wait on the lock of the workspace's `target/`, which a watcher or
# another agent's build may hold.
xtask_target := justfile_directory() / "target" / "xtask"

# Run `just clippy` on every commit in BASE..HEAD below the tip: `just percommit main`
[positional-arguments]
percommit base *args:
    -@just --justfile '{{ justfile() }}' clean-scratch
    CARGO_TARGET_DIR='{{ xtask_target }}' cargo xtask percommit "$@"

# Run each mutation in a spec in its own archive: `just mutate spec.toml`
[no-cd]
[positional-arguments]
mutate spec *args:
    -@just --justfile '{{ justfile() }}' clean-scratch
    CARGO_TARGET_DIR='{{ xtask_target }}' cargo xtask mutate "$@"

# Prove the mutation runner scores caught, survived and never-ran correctly
[no-cd]
[positional-arguments]
mutate-self-test *args:
    CARGO_TARGET_DIR='{{ xtask_target }}' cargo xtask mutate --self-test "$@"

# Delete scratch idle for DAYS days: `just clean-scratch 3 --dry-run` lists without deleting
[positional-arguments]
clean-scratch days="3" *args:
    #!/usr/bin/env bash
    set -euo pipefail

    days="$1"
    dry=""
    if [ "${2:-}" = "--dry-run" ]; then dry=1; elif [ -n "${2:-}" ]; then
        echo "unknown argument '$2'; the only flag is --dry-run" >&2; exit 2
    fi
    # Zero days would count a build running right now as idle.
    case "$days" in
        '' | *[!0-9]* | 0) echo "DAYS must be a whole number of at least 1, got '$days'" >&2; exit 2 ;;
    esac
    cache="${XDG_CACHE_HOME:-$HOME/.cache}"
    # TMPDIR can be unset, and getconf names the same directory.
    tmp="${TMPDIR:-$(getconf DARWIN_USER_TEMP_DIR 2>/dev/null || echo /tmp)}"
    for base in "$cache" "$tmp"; do
        case "$base" in
            /*) ;;
            *) echo "refusing to run: '$base' is not absolute" >&2; exit 1 ;;
        esac
    done
    root="$cache/selfie-scratch"

    # The `selfie-*` siblings of the root are where scratch went before the root
    # existed, and where an agent that ignores it still puts scratch.
    shopt -s nullglob
    freed=0
    failed=0
    for dir in "$root"/* "$cache"/selfie-* "${tmp%/}"/xtask-* "${tmp%/}"/selfie-sandbox.*; do
        [ "$dir" = "$root" ] && continue
        [ -d "$dir" ] && [ ! -L "$dir" ] || continue
        # A cargo target directory reused across runs touches `debug/deps` on
        # every build, so three levels are enough to see that it is in use.
        if [ -n "$(find "$dir" -maxdepth 3 -mtime -"$days" -print -quit 2>/dev/null)" ]; then
            continue
        fi
        # du exits non-zero on an unreadable subdirectory but still prints a total.
        kb="$({ du -sk "$dir" 2>/dev/null || true; } | cut -f1)"
        kb="${kb:-0}"
        if [ -n "$dry" ]; then
            echo "would remove $dir ($((kb / 1024)) MB)"
        else
            # Tests leave directories without read or execute permission, which
            # rm cannot descend into. chmod does not follow symlinks under -R.
            chmod -R u+rwx "$dir" 2>/dev/null || true
            if rm -rf "$dir"; then
                echo "removed $dir ($((kb / 1024)) MB)"
            else
                echo "could not remove $dir" >&2
                failed=1
                continue
            fi
        fi
        freed=$((freed + kb))
    done
    verb="freed"; [ -n "$dry" ] && verb="would free"
    awk -v kb="$freed" -v verb="$verb" -v days="$days" \
        'BEGIN { printf "%s %.1f GB of scratch idle for %d days or more\n", verb, kb / 1048576, days }'
    exit "$failed"

# Generate and open documentation
docs:
    cargo doc --workspace --open

# Check for outdated dependencies
outdated:
    cargo outdated

# Every gate CI runs, without writing (`just check` runs `fmt`, which rewrites files)
ci: fmt-check typos clippy docs-check build test hack
    @echo "All CI gates passed."

# Line coverage of the workspace tests, as a summary table (`cargo install cargo-llvm-cov`).
# Builds into the test directory like `just test`. Run it locally about weekly; not in CI.
[positional-arguments]
coverage *args:
    {{ use_test_dir }}; cargo llvm-cov --workspace --summary-only "$@"

# The same coverage as an HTML report under the test target directory
coverage-html:
    {{ use_test_dir }}; cargo llvm-cov --workspace --html
