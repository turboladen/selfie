# 0020. A dotfile is private when the `mode` key of its entry says so

Date: 2026-12-23

## Status

Accepted 2026-12-23. Revised 2026-12-25: an entry without the key is private too when its target or
its repository file is owner-only on disk.

Refines [0005](0005-directory-and-target-state.md), which decides which writer each kind of entry
takes: this record decides the mode those writers leave behind.
[0003](0003-no-deploy-state-for-provider-sourced-dotfiles.md) and
[0004](0004-named-value-substitution-for-dotfiles.md) still decide how a secret-bearing entry is
handled.

## Context

A dotfile entry copies a repository file, renders a template with `vars`, or takes a `command`'s
output. The last two are secret-bearing by construction. A repository file may hold a credential
too, such as an `~/.npmrc` with a token, and nothing in the entry says so.

The permission bits of the file on disk look like an answer: a file that gives group and others
nothing was probably locked down for a reason. As the only sign that a file is private, they fail in
three ways.

- **Under a umask of `077` every file is private.** Every conflict hides its diff, and every track
  and push warns, so the warnings mean nothing.
- **A file protected by its directory is shared.** `~/.ssh/config` at `0644` inside a `0700`
  directory is readable by nobody else, yet its content goes into an assistant's transcript.
- **Git does not carry the bits.** It records whether a file is executable and nothing else. A clone
  or a pull writes a `0600` file at the user's usual mode, so on a second machine the target is
  created readable by others, its diff is shown, and a push stops naming it.

The third is the worst, because the protection is missing exactly on the machine where nobody chose
the mode.

## Decision

### 1. The entry carries a `mode`

`mode` is an optional key on a dotfile entry: a quoted string of three or four octal digits.

```yaml
dotfiles:
  - source: npm/npmrc
    target: ~/.npmrc
    mode: "0600"
```

An unquoted number is refused, with a message saying to quote it, because YAML reads `0600` as six
hundred. The setuid, setgid and sticky bits are refused, since a dotfile has no use for them. Any
other value is refused. A refusal covers the entry and not the whole spec, as an unknown key's does.

### 2. Without the key, selfie sets no mode

The operating system and the umask decide the mode of a new target, plus the repository file's
execute bits, and an existing target keeps the mode it has. That holds for a repository file that is
owner-only on disk too: its target can end up open to others. `apply` and `spec validate` warn about
it and name the mode to give. When the target cannot come out open, because it is owner-only already
or the umask closes every new file, `apply` says nothing, and `spec validate`, which looks at the
umask and not at targets, gives a note.

### 3. The key decides privacy, and without it the file on disk does

A repository-file entry with the key is private exactly when its `mode` gives group and others
nothing: `0600`, `0700`, `0400`. Without the key it is private while its target or its repository
file gives them nothing on this machine. Either is enough: a conflict's diff holds lines of both
files, and Git keeps no more of a mode than the execute bit, so a pull or a checkout can leave the
repository file open to others while the target still shows that it was locked down. The target
counts for a push only when this environment deploys the entry. An entry that names a shared mode is
not private, whatever is on disk. A secret-bearing entry is always private. One function answers,
with the reason, and everything that treats a private file differently asks it:

- a conflict's diff is hidden, and returned to no MCP client;
- `--yes` and the MCP server's `auto_accept` leave a conflict alone;
- `sync push` and `sync status` name the repository file among the changes;
- the track commands warn that the copy will be committed.

The bits on disk only ever add protection. They hold on the machine where somebody chose the mode,
and the key carries the same protection to every other. The warning, the conflict and the MCP rows
say which of the two made the entry private, so a user can answer a wrong guess by naming a mode.

For `sync`, a repository file is private when a private entry copies it, in any spec and any
environment, because a push sends the file whichever machine uses it. A template is not named: it
holds placeholders, not the credential.

An entry selfie could not read may be private. So an entry apply refuses, for an unknown key such as
a misspelled `mode`, for an invalid `mode` or for any other fault in it, counts as private, and the
warning gives the reason. When a spec does not load, or has an unknown key outside its entries that
may hide some of them, `sync push` and `sync status` name the spec and say that they cannot tell
whether the changed files below its directory are private.

### 4. With the key, apply sets the mode on every run

The target gets exactly the entry's mode, whatever the umask is, also when the content already
matches. Apply says so whenever it had to change a mode, and a dry run says that it would.

Permissions are given only to the file whose content apply compared. When another program has put a
different file at the target since, apply reports a conflict and treats the mode as below.

A target whose content conflicts and is left in place is tightened and never loosened. Apply at once
gives it the permissions that its current mode and the entry's have in common, in the terminal,
under `--yes` and over MCP alike. When the entry's mode gives more than that, apply says which mode
the target stays at and which it gets once the conflict is resolved. Taking the repository's content
sets the mode with it. Keeping the target's content leaves the mode, and drift goes on reporting it.
The conflict prompt shows the mode change beside the question about the content, and asks nothing
more. The same rule holds for a secret-bearing entry whose commands failed or were not run after an
earlier failure, and a dry run, which runs no command, previews its mode by that rule.

`dotfiles drift` reports a mode that differs from the entry's, and counts the entry as drifted. That
includes a secret-bearing entry, whose mode can be read without running a command. An entry without
the key is compared by content alone.

### 5. Tracking writes the key when the mode carries information

The track commands write the key when the tracked file gives group and others nothing, whatever the
umask, or when its mode differs from the one the umask gives a new file: `0666`, or `0777` for an
executable, less the umask. They say when they wrote one. An explicit mode, or an explicit request
for no key, overrides this, with the same choices in the CLI and the MCP server.

This turns the file's own mode, which protects it on one machine, into a key that protects it on
every machine and that the user can see. A track asked for no key still treats an owner-only file as
private: the copy is owner-only, and the warning is given.

A private file gets the key even under a umask of `077`, where the mode carries no information. A
key too many is visible and removable, while a key too few puts a credential on the next machine
readable by others.

### 6. A secret-bearing entry may only narrow its mode

An entry with `vars` or `command` accepts a `mode` that gives group and others nothing, such as
`"0400"`. A wider one is an error, and apply refuses the entry before any command runs.

### 7. The key wins over git's executable bit

Git carries an executable bit for the repository file. When it disagrees with the owner's execute
bit in the entry's `mode`, the target gets the entry's mode, and both `spec validate` and apply warn
with the file and both values. The bit is read from the working copy, which is where git puts it.
For an entry that only another environment has, `spec validate` gives a notice, which neither fails
the run nor stops a push.

### Cases

| entry                                                    | file on disk                          | private | the target's mode after apply                                                      | `dotfiles drift`         |
| -------------------------------------------------------- | ------------------------------------- | ------- | ---------------------------------------------------------------------------------- | ------------------------ |
| `source`, no `mode`                                      | no target                             | no      | the umask's, plus the source's execute bits                                        | content only             |
| `source`, no `mode`                                      | target at `0600`                      | yes     | `0600`, kept                                                                       | content only             |
| `source`, no `mode`                                      | both at `0644`                        | no      | `0644`, kept                                                                       | content only             |
| `source`, no `mode`                                      | repository file `0600`, target `0644` | yes     | `0644`, kept                                                                       | content only             |
| `source`, `mode: "0600"`                                 | no target                             | yes     | `0600`                                                                             | content                  |
| `source`, `mode: "0600"`                                 | target at `0644`, in sync             | yes     | `0600`, and apply says it changed it                                               | reports the mode         |
| `source`, `mode: "0600"`                                 | target at `0644`, conflict            | yes     | `0600`; the content is left, the diff hidden                                       | reports content and mode |
| `source`, `mode: "0644"`                                 | target at `0600`, conflict            | no      | `0600`, and apply says `0644` waits for the conflict                               | reports content and mode |
| `source`, `mode: "0700"`                                 | target at `0644`, conflict            | yes     | `0600`, and apply says `0700` waits for the conflict                               | reports content and mode |
| `source`, `mode: "0644"`                                 | target at `0600`, in sync             | no      | `0644`, and apply says it changed it                                               | reports the mode         |
| `source`, `mode: "0755"`, repository file not executable | any                                   | no      | `0755`, with a warning                                                             | content and mode         |
| `command` or `vars`, no `mode`                           | any                                   | yes     | `0600`, or `0700` from an executable template                                      | unverified               |
| `command` or `vars`, `mode: "0400"`                      | target at `0600`                      | yes     | `0400`                                                                             | reports the mode         |
| `command` or `vars`, `mode: "0600"`                      | target at `0644`, the command fails   | yes     | `0600`; the content is left and the entry fails                                    | reports the mode         |
| `command` or `vars`, `mode: "0640"`                      | any                                   | yes     | refused; no command runs                                                           | refused                  |
| any, `mode: "0200"`                                      | any                                   | yes     | `0200`; the next apply refuses the target as unreadable, and `spec validate` warns | refused                  |
| `source`, a misspelled key such as `mod`                 | any                                   | yes     | refused; the message names the key                                                 | refused                  |
| any, `mode: 0600`                                        | any                                   | yes     | refused; the message says to quote the value                                       | refused                  |

## Considered and rejected

- **A `private: true` key.** It states the consequence rather than the mode, so a second key would
  be needed for `0755` or `0400`, and the two could contradict each other. `mode` is a concept a
  user of dotfiles already knows.
- **The key alone, with no look at the disk.** A file the user locked down, and whose entry was
  written by hand without the key, would have its diff sent to an MCP client, be overwritten by
  `--yes` and be pushed without a word. The key would then be needed to keep a protection the file
  already shows it wants.
- **Permission bits on disk against a key that shares the file.** The key is the user's explicit
  word, and it has to be possible to say that a file is not private.
- **Setting the mode only when the target is created.** A target whose mode later changes would
  disagree with its spec in silence, and the user would go on believing the spec.
- **Setting the mode of a conflicting target whatever it is.** Loosening it would publish content
  that selfie has never compared with anything the user approved, and that the user may have locked
  down.
- **Leaving a conflicting target alone entirely.** Tightening exposes nothing, so holding it back
  until somebody resolves the conflict protects nobody.

## Consequences

- An entry with the key means the same on every machine. One without it can be private on one
  machine and not on the next, since git does not carry the mode.
- A repository file that holds a credential, whose entry has no `mode`, is treated as public when
  neither it nor its target is owner-only on disk: its diff is shown to an MCP client, `--yes`
  overwrites it, and nothing warns before a push. The user documentation says to give such an entry
  the key.
- Under a umask of `077` every entry without the key is private, and `spec validate` gives a note
  about each one. A shared `mode` on the entry answers that, and also opens its target to others.
- An entry written by a track command protects its file on the first machine and on every other.
- The key says nothing about the repository's own copy, whose content anyone who can read the remote
  can read. The push warning is all that stands there, and it names only private entries.
- A mode a user changes by hand on a target whose entry has the key is changed back by the next
  apply. Changing it for good means changing the spec.
- `sync push` and `sync status` read every spec to learn which files are private, where a stat of
  each changed file would have been cheaper, and look at the mode of each file an entry copies and
  of its target.
- A target its owner cannot read, which `mode: "0200"` would create, is refused by the next apply as
  unreadable, as any such target is. `spec validate` warns about such a mode.

Reopen when git or the sync transport carries a full mode, or when entries can name directories,
whose modes answer a different question.
