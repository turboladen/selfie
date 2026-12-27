# 0022. Specs stay YAML, and a rewrite edits the file's text

Date: 2026-12-26

## Status

Accepted 2026-12-26. The format is decided and in use. The editing approach is decided here and not
implemented: the rewriting commands still write a spec back from selfie's model of it, as
`docs/package-files.md` describes.

## Context

`selfie package track-dotfile`, `selfie track` when it adds a file to an existing package, and the
MCP tools `selfie_spec_update`, `selfie_spec_update_batch` and `selfie_package_track_dotfile`
rewrite a spec the user wrote by hand. They serialize selfie's model of the file, which holds no
comments and no anchors, so a successful rewrite drops every comment, expands every anchor
reference, and reorders keys.

Keeping comments through an edit is the main thing TOML (`toml_edit`) and KDL (the `kdl` crate)
offer that YAML was assumed to lack. The format is cheap to change only while selfie has no users,
so the question had to be answered before 0.1.0.

TOML was not a candidate. The maintainer tried it on real specs and found nesting, ordering and the
lack of anchors hard to work with. KDL also has no anchors, so shared defaults across environments
would need a feature of selfie's own in either format.

### The trial

Three crates that claim to keep comments and layout were run over the same edits:

- **Fixtures.** Four real specs: a short one, one with long lists and comments between the items,
  one whose environments differ and whose commands are block scalars, and the one that uses a merge
  key. A fifth, written for the trial, has an indentless list, four-space indentation, a flow list,
  trailing comments and a quoted key.
- **Edits.** 42 in all: change a plain, quoted, literal and folded scalar; add and remove a list
  item; add a dotfile entry, with and without an existing list; add and remove an environment. Each
  result was parsed with serde-saphyr and compared with the same edit made to the parsed value.
- **Strings.** 48 values a command or note can hold, among them `echo a # b`, `yes`, `- dash`,
  multi-line text and control characters, each set into a scalar that has a trailing comment.
- **Round trip.** All 166 specs in the maintainer's package repository, parsed and written back with
  no edit.

| Crate              | Parsed to the expected spec | Only the intended lines changed | Strings | Specs read |
| ------------------ | --------------------------- | ------------------------------- | ------- | ---------- |
| `yaml-edit` 0.3.6  | 42 of 42                    | 37                              | 48      | 166        |
| `yamlpatch` 1.33.1 | 39 of 42                    | 36                              | 40      | 158        |
| `noyalib` 0.0.65   | 41 of 42                    | 37                              | 48      | 158        |

`yaml-edit` lost no comment and wrote back all 166 specs byte for byte. Its diffs held lines other
than the intended ones in five cases, which show the four effects listed under Consequences.

`yamlpatch` was rejected because it writes a wrong value without an error: a multi-line value set on
a scalar that has a trailing comment takes the comment into the value. It also moves a comment that
ends a list onto the appended item, and refuses to append to a flow list.

`noyalib` was rejected because removing a list item also removes the comment above it, which in a
list grouped by comments deletes a heading the remaining items still need. It refuses every edit
inside an anchored mapping.

Neither of those two could read eight of the 166 specs. Each holds a multi-line double-quoted scalar
whose closing quote is at column 0, which serde-saphyr and `yaml-edit` accept.

A fourth option, text edits made by selfie at the source spans serde-saphyr reports, was not
trialed. It is hand-written code for a job a maintained library does.

## Decision

1. **Specs stay YAML.** No other format is read or written.
2. **A command that changes an existing spec edits the file's text with `yaml-edit`.** It changes
   the nodes the command names and leaves the rest of the file as the user wrote it, apart from the
   cosmetic effects listed under Consequences. It does not serialize selfie's model over the file.
3. **serde-saphyr stays the only parser that decides what a spec means.** A spec is parsed and
   validated with it before an edit, and the edited text is parsed with it again before anything is
   written. If the edited text does not parse to the spec the command intended, nothing is written
   and the command fails.
4. **A file that does not exist yet is still serialized from the model**, as `spec create` does.
   There is nothing in it to keep.

## Consequences

- Comments, anchors, merge keys, key order, quoting style and indentation survive those commands.
  The caveat in `docs/package-files.md` goes when the editing is implemented.
- Rule 3 is needed because `yaml-edit` parses leniently: it accepts duplicate keys and inconsistent
  indentation, and writes them back unchanged. It never decides whether a spec is valid.
- An edit made inside an anchored mapping changes every environment that merges it. Rule 3 refuses
  such an edit when the command named one environment, because the result is not the spec the
  command intended. Changing only that environment means writing the key into its own mapping, where
  it overrides the merged one.
- Four cosmetic effects are accepted. None changes what a spec means or removes a comment:
  - The blank line after a replaced block scalar is dropped.
  - A list created by an edit puts its `-` at the key's column. An item appended to an existing list
    follows that list.
  - Removing an environment leaves behind a comment that followed its last list item.
  - Removing a list's only item leaves `key: []`.
- New text follows `yaml-edit`'s choices for quoting and block style, not the style of the
  neighboring lines: a multi-line value becomes a literal block, whatever block style it replaces.
- selfie depends on a second YAML implementation, and on `rowan` through it. The two can disagree
  about a file; rule 3 turns a disagreement into a refused write.
- Shared defaults across environments remain anchors and merge keys, with no selfie feature for
  them.
