# 0019. Two shapes hide what stands before an `@` in a command's output

## Status

Accepted.

## Context

selfie shows and forwards what other programs print: an install's output, a failed command's stderr,
git's errors, a prompt, a diff. That text goes to a terminal and, through the MCP server, to an AI
assistant. It can name a remote, and the user name or the password in one can be a token.

The text is free-form, so any rule reads some of it wrongly in one direction or the other. A
credential shown is worse than a harmless name hidden, but a report whose package names and paths
are hidden does not say what to fix.

Considered:

- **Hide everything before an `@` everywhere.** It mangles `python@3.14` and email addresses.
- **Let a URL parser decide.** `gix::url` takes a URL for none, or for one with no user, when it
  holds an invalid byte, a `%` with no digits after it, a long user name, or a quote after its port,
  which is how git itself prints one. Each of those would show the credential.
- **Hide a `name:secret@host` that has no `://` before it.** `npm:python@3.14`, a file and line
  before an email address, and an image digest have the same shape, and every rule that told them
  apart hid some and showed part of a secret elsewhere.

## Decision

**A credential is recognized by two shapes, and neither needs a valid host or URL to hide
something.** A word is what stands between whitespace.

1. **URL.** After each `://`, the authority runs to the first `/`, `?` or `#`, or to the word's end.
   If it holds an `@`, everything before its last `@` becomes `***`. If it holds none and is not a
   plain host or `host:digits`, everything up to the word's last `@` does.
2. **`user@host:path`.** The user, back to the previous delimiter, becomes `***` when a host, a `:`
   and more text follow the `@`. If it holds a `/` or a `:`, it is a file path or a name with a tag,
   and stays. The `:` of a `://` does not count as the one after the host.

The user name is always hidden with the password, `git` included.

**A diff of a dotfile hides more.** Whatever stands before an `@` in a word becomes `***`, back to
the start of the word, a `://`, or a `=` or `,` in a path. What the two shapes hide is hidden too. A
diff shows a file's content, where `proxy = alice:<password>@proxy.corp:8080` is an ordinary line,
and selfie sends it to an assistant and so into a transcript. No line of it has to name a package
for the reader to act, so the cost is acceptable: an email address and a `package@version` lose
their start. This is the diff the MCP server returns. The terminal shows the user's own files as
they are.

**Text is cleaned before it is redacted.** Escape sequences and control characters are removed
first, because one inside `https://` or before an `@` hides the credential from the rules and not
from the reader. One type does both, in that order, and every way to build redacted text goes
through it, so no caller can do them the other way around. A diff keeps the characters its files
hold, so that no content goes unseen: a credential is looked for in the cleaned text and in the line
itself, and is replaced in the line, whose other control characters show as escapes.

**Shown in a command's output, although it can be a credential:** `name:secret@host` and
`token@host` with no `://` before them, `insteadOf=<token>@github.com:` with nothing after its `:`,
a secret in a URL's path, a URL whose slashes are escaped as `:\/\/`, and what follows a raw `/`,
`?` or `#` in a password when an `@` or what reads as a host and port stands before it, as in
`https://user:p@ss/<rest>@host` and `https://user:12/<rest>@host`. A diff hides the first three of
these and shows the rest. It also shows a credential in a URL inside a title or a link sequence that
another control character splits, since cleaning removes that sequence whole.

**Hidden in a command's output, although it is harmless:** `note@example.com:12`, `pkg@latest:x` and
`image@sha256:<digest>`. In one word that holds more than one value, such as a line of JSON, a URL
with no `/` after its host hides what stands between it and a later `@`.

The table in [Credentials in command output](../package-files.md#credentials-in-command-output) is
the rule by example, and a test reads its rows.

## Consequences

- Whatever `gix::url` finds as a user or a password is hidden, unless a raw `?` or `#` in it follows
  an `@`, a plain host, a `host:digits` or the `://` itself. A test holds the rules to that over a
  generated set of URLs.
- A credential in any other shape shows. The documentation says so, and says to treat the output as
  safer than the command's own and not as safe.
- An image named by its digest alone loses its name in a report.
- Output is redacted as it arrives, one word at a time and in bounded memory. A word over 8 KiB can
  show `***` for text that turns out to hold no credential, and a user name longer than that shows
  its start.
- Redacted text is not what the command printed, so it is never used as content. What a provider
  prints for a dotfile goes through none of this.
