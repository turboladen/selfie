# Where the CLI and the MCP server differ

`selfie` and `selfie-mcp` run the same library over the same configuration file, so a package is
installed, a dotfile deployed and a commit pushed by the same rules from either one. This page lists
what differs. Anything not listed here is meant to behave the same in both.

## Questions and confirmations

The CLI can ask; the MCP server never does. Where the CLI asks, a tool call does this instead:

| Where the CLI asks                                                                                                   | What the MCP server does                                                                                                                               |
| -------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `spec remove` confirms the removal, unless `--yes`                                                                   | `selfie_spec_remove` removes the spec at once and lists the packages that depended on it in the result                                                 |
| `sync push` shows each commit message to edit, unless `--yes`                                                        | `selfie_sync_push` commits with the generated messages, or the ones given in `message` or `messages`                                                   |
| `dotfiles deploy` asks about each conflict; `--yes` accepts the ordinary ones                                        | `selfie_dotfiles_deploy` skips a conflict and reports it; `auto_accept` accepts the ordinary ones                                                      |
| `dotfiles deploy` asks about a secret-bearing conflict even with `--yes`                                             | It is always skipped and reported. Only the CLI on a terminal can accept one, or reveal its two values                                                 |
| `dotfiles deploy` asks, even with `--yes`, about the conflict of a [private entry](package-files.md#private-entries) | It is always skipped and reported, without its diff. Only the CLI on a terminal can accept one                                                         |
| `package install --deploy-dotfiles` asks about each conflict                                                         | The install tools with `deploy_dotfiles` skip a conflict and report it. They take no `auto_accept`; `selfie_dotfiles_deploy` does                      |
| `spec create` offers a menu when the name is taken                                                                   | `selfie_spec_create` refuses the name and lists the files claiming it                                                                                  |
| A command that asks a question of its own, such as `sudo`'s password                                                 | The command is ended and the call fails, naming the question. For an install or a check, `run_in_terminal` gives the command to run where you can type |

Both warn about a push that commits the file of a [private entry](package-files.md#private-entries).
The CLI warns before it asks about the commit messages, so you can stop. `selfie_sync_push` returns
the warning in its result, once the file is pushed; `private_files` in `selfie_sync_status` names
such files beforehand.

## Commands and tools only one of them has

Only the CLI has:

- `selfie spec edit`, which opens your editor
- `selfie spec search`
- `selfie dotfiles track <file>` with neither `--package` nor `--name`, which asks where the file
  belongs. The tool `selfie_dotfiles_track` needs exactly one of `package` and `name`.
- `selfie config validate`
- `selfie completion`

Only the MCP server has:

- `selfie_spec_update` and `selfie_spec_update_batch`, which change single fields of a spec
- `selfie_config_get`, which returns the configuration in effect, the keys the file holds that
  selfie ignored, and the shell selfie uses in place of an unsupported one

## Flags and parameters

These do the same thing under different names:

| CLI                                                    | MCP                                                                                    |
| ------------------------------------------------------ | -------------------------------------------------------------------------------------- |
| `package install --no-recommends`                      | `skip_recommends` on `selfie_package_install`                                          |
| `package install --deploy-dotfiles`, also with `--all` | `deploy_dotfiles` on `selfie_package_install` and `selfie_package_install_all`         |
| `dotfiles deploy --yes`                                | `auto_accept` on `selfie_dotfiles_deploy`                                              |
| `package list --all-environments`                      | `all_environments` on `selfie_package_list`                                            |
| `package list --not-installed`                         | `not_installed` on `selfie_package_list`                                               |
| `package list --conflicts`                             | `conflicts` on `selfie_package_list`                                                   |
| `spec validate --all`                                  | `selfie_spec_validate_all`                                                             |
| `package install --all`, with `--dry-run`              | `selfie_package_install_all`, with `dry_run`                                           |
| `dotfiles deploy`, `drift` and `list` with a name      | `name` on `selfie_dotfiles_deploy`, `selfie_dotfiles_drift` and `selfie_dotfiles_list` |
| `dotfiles track`: `--package`, `--name`                | `package`, `name` on `selfie_dotfiles_track`                                           |
| `dotfiles track`: `--mode`, `--no-mode`                | `mode`, `no_mode` on `selfie_dotfiles_track`                                           |
| `sync push --batch`, `--message`, `--push-waiting`     | `batch`, `message`, `push_waiting`                                                     |

These flags have no parameter:

- `--environment`, `--package-directory`, `--dotfiles-directory` and `--state-directory`. The MCP
  server takes all four from the configuration file. A command the CLI suggests repeats the ones you
  gave, and a command the MCP server returns holds none of them. The server reads its configuration
  when it starts, so a command it returns acts on the same settings only if the file has not changed
  since; restart the server after changing it.
- `dotfiles deploy --show-private-diffs`. No parameter returns the diff of a private entry.
- `--allow-sudo`. The MCP server always refuses to write under sudo.
- `--verbose` and `--no-color`, and the `cli:` section of the configuration file
- `spec list --all-environments`. `selfie_spec_list` lists only the current environment's specs.
- `spec create --interactive`. The CLI's plain `spec create` writes a template with placeholder
  commands to fill in, while `selfie_spec_create` requires an `install` command and an
  `environment`, and refuses a blank command.

Besides the spec fields that `selfie_spec_create` and the update tools take, one parameter has no
flag:

- `messages` on `selfie_sync_push`, which gives single packages their commit messages. The CLI takes
  those at its prompt. A name in `messages` with nothing to commit is refused while there is
  anything to push, or when what there is to push cannot be counted, and `push_waiting` does not
  change that.

## Results

The CLI answers with text and an [exit code](../README.md#exit-codes). A tool answers with JSON and
an error flag. An operation that ran carries an `outcome`:

| How it went                         | CLI exit code | MCP `outcome` | MCP error result |
| ----------------------------------- | ------------- | ------------- | ---------------- |
| Clean                               | `0`           | `clean`       | no               |
| Found something to report           | `3`           | `found`       | no               |
| Failed, or refused part of its work | `1`           | `failed`      | yes              |

- **Usage errors.** The CLI exits `2`. A tool call with an unknown or missing argument is refused
  before anything runs, with an error result that has no `outcome`.
- **A tool call that ends before its operation starts** has no `outcome` either. A push stopped by a
  message it cannot use, a spec that fails validation or an early git error is an error result with
  `status` `error`, where the CLI exits `1`, or `2` for a blank `--message` or one without
  `--batch`. A push with nothing to push succeeds with `status` `nothing_to_push`. A name that is
  already taken is an invalid-parameters error.
- **A spec file that cannot be loaded** is a `spec_skipped` row in the result of a tool that
  validates, deploys, compares or removes specs. `selfie_spec_list` and `selfie_package_list` list
  it in their summary's `invalid_packages` instead. In `spec validate --all`, the CLI lists a file
  that fails the run in its table, as `unparsable`, and prints a warning for a dotfiles spec that
  cannot be loaded and whose name a package spec claims, which does not fail it.
  `selfie_spec_validate_all` returns the same row for both, with `level` `error` for the first and
  `warning` for the second. `level` describes the file, not the call: `selfie_spec_remove` succeeds
  past an `error` row, as `spec remove` succeeds past its warning.
- **`selfie_spec_update_batch`** carries an `outcome` in each entry's `result`, not one for the
  call.
- **Commands.** The CLI shows a character of a command that would act on the terminal as an escape,
  such as `\u{1b}`, draws a tab as spaces, and shows a line break or a tab as `\n` or `\t` where the
  command has to fit one line. An `Escaped:` line under a command marks one changed this way, or one
  that holds an invisible character such as a zero-width space. It does not mark a space at the end
  of a line or the indent a table gives a command's later lines, and in a command that also spells
  out `\n` or `\t` itself, it does not say which is which.

  A tool adds no such line. A field in a row of `data` that holds a command, such as `command`,
  `install_command` or `check_command`, holds it as the package file has it, in a JSON string. Two
  places hold a bounded copy instead: the `command` in the `result` of an operation that a command
  failed, and a command named inside a sentence such as `error`, `message` or `reason`. A bounded
  copy leaves out the line breaks at the end, and keeps at most 2000 bytes, half from each end, with
  a marker between them that says how much was left out.
- **Cancellation.** Ctrl+C ends a CLI run with exit code `130`. A client that cancels a tool call
  gets no result for it, as MCP specifies.

## Drift types

`dotfiles drift` prints a row for each entry that is not in sync or not recorded, and
`selfie_dotfiles_drift` returns one `dotfile_drift_detected` row for each, with the same answer in
`drift_type`:

| CLI row                    | `drift_type`           | Meaning                                                                                                                                        |
| -------------------------- | ---------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| `new`                      | `new`                  | Never deployed, and nothing is at the target. `selfie dotfiles deploy` deploys it                                                              |
| `drifted … repo changed`   | `repo_changed`         | The repository file changed since the last deploy                                                                                              |
| `drifted … target changed` | `target_changed`       | The target was edited or removed since the last deploy                                                                                         |
| `drifted … both changed`   | `both_changed`         | Both changed since the last deploy, and they differ                                                                                            |
| `drifted … not tracked`    | `not_tracked`          | The target exists and does not match, and selfie has no record of deploying it                                                                 |
| `matches … not recorded`   | `matches_not_recorded` | The target already matches, and selfie has no record of deploying it. Not drift. `selfie dotfiles deploy` records it without changing the file |
| `drifted … mode is …`      | null                   | Only the mode differs. A row for changed content can also name a mode                                                                          |

`selfie dotfiles deploy` also redeploys a drifted entry, and asks before it overwrites a target that
changed. `selfie_dotfiles_deploy` cannot ask, so it leaves such a target and reports a conflict,
unless `auto_accept` is true and the entry is not private. Neither deploys anything while the deploy
state file cannot be read or written, and the CLI then does not suggest it.

The summary counts new entries apart from drifted ones, as in `3 new, 0 drifted out of 153`. Either
kind makes the CLI exit `3` and gives the tool the `status` `found`. Targets that match but are not
recorded are neither: the summary adds `2 matching but not recorded`, and with nothing else to
report the CLI exits `0` and the tool's `status` is `success`. A target whose mode is not the one
its entry names does not match, whatever its content.

While the deploy state file cannot be read or written, `selfie dotfiles deploy` cannot settle an
entry it has no record of, so each one is `not tracked`, whatever is at its target. A warning says
why.

## Sync status fields

When git sends a push to another branch than the upstream, `sync status` prints a line for each and
`selfie_sync_status` adds these fields to its `sync_repo_status` row. Without them, `ahead` and
`behind` are both about the upstream.

| Field                                | Meaning                                                                                                                                   |
| ------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------- |
| `push`                               | `counted`, `not_there`, `uncounted` or `unresolved`                                                                                       |
| `ahead`                              | Commits waiting to be pushed to `push_branch`, as of the last fetch from that remote or push to it. Present only when `push` is `counted` |
| `push_message`                       | Why they are not counted, for any other `push`                                                                                            |
| `push_remote`, `push_branch`         | Where a push goes. Absent when `push` is `unresolved`                                                                                     |
| `behind`                             | Commits to pull from the upstream, as in any row                                                                                          |
| `upstream_remote`, `upstream_branch` | The upstream, when it is on a named remote                                                                                                |

With a `remote.<name>.push` setting on the push remote, the row also has `push_refspecs_message`,
wherever a push goes. The setting is [not counted](sync.md#selfie-sync-status), and the CLI says the
same.

The dotfiles line and its rows are the tool's `sync_drift_summary` row:

| Field                        | Meaning                                                                |
| ---------------------------- | ---------------------------------------------------------------------- |
| `new_count`                  | How many entries were never deployed and have nothing at their targets |
| `new_targets`                | Their targets                                                          |
| `drifted_targets`            | The targets that drifted. New ones are not among them                  |
| `matches_not_recorded_count` | How many targets already match with no record of a deploy              |
| `total_deployed`             | How many entries were compared, those in the fields above included     |

The CLI prints what is left of `total_deployed` as `up to date`, a count of
`matching but not recorded` when there are any, and why each target drifted. The tool leaves the
reasons to `selfie_dotfiles_drift`.

## Files a push leaves out

When changed paths are not committed, `sync push` prints a warning for each reason, with the first
20 paths below it and how many more there are. `selfie_sync_push` gives the same warning in
`warnings`, without the paths, and adds `left_out` to its result, with one row for each reason:

| Field    | Meaning                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| -------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `reason` | `no_package`: no package owns them. `replaces_unowned`: a package owns them, but each takes the place of a deleted path that no package owns, and git commits the two together. `nested_repository`: each is a git repository of its own. `removed_from_index`: each was removed from git's index, as `git rm --cached` does, and is still on disk where git does not ignore it. `matches_last_commit`: on disk they are what the last commit has, and only what is staged differs |
| `count`  | How many paths there are                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `paths`  | The first 20 of them                                                                                                                                                                                                                                                                                                                                                                                                                                                               |

A file listed for a commit can still be stopped after that. When a new file is taken out of git's
index between the listing and the commit, the push fails and says so, and the MCP result has `kind`
`removed_since_listed`. The next push adds the file again unless you delete it or git ignores it.
Any other listed file that the commit would treat differently fails the push with `not_as_listed`.

## Output while a command runs

The CLI shows progress and an install's output as it runs. A tool call returns one result at the
end. A successful install's output is not in it, and a failed one's is cut to its first and last
parts, as [Command Output](package-files.md#command-output) describes.

## Startup and configuration

- The CLI reads the configuration file on every run. The MCP server reads it once, when it starts,
  so a change takes effect after a restart.
- The CLI runs without a configuration file when the flags supply the required settings. The MCP
  server does not start without one that sets them.
- The CLI logs only when it is verbose, by flag or configuration. The MCP server logs warnings and
  errors to stderr, and its level cannot be changed.
- When `HOME` is unset, the MCP server sets it to your home directory for the commands it runs, as a
  client started from a desktop may not pass it on. The CLI does not set it.
