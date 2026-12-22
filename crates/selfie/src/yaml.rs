//! Reading YAML, and describing a file that would not parse.
//!
//! Every YAML file selfie deserializes into its own types comes through
//! [`parse`] or [`parse_reporting_ignored`], which suppress serde-saphyr's source
//! snippets and answer a [`ParseFailure`] rather than the parser's own error. No
//! parse failure here quotes the text it was reading.
//!
//! What still escapes is a failure class, a noun drawn from the deserializer's
//! own vocabulary, a line and column, and -- where the scanner's own sentence is
//! forwarded -- the bracket or single character it stopped on. See
//! [`ParseFailure`] for why that is accepted.

// One rule for both kinds of file, rather than two. A deploy state file is
// machine-written and its keys are dotfile source paths, so quoting it is egress.
// A package file is hand-authored, and quoting one would seem harmless -- except
// that it carries `command:` and `vars:` entries naming credential stores, and the
// snippet quotes a window of lines around the failure rather than the failing line.
//
// The exception `clippy.toml` exists to create. This module holds the workspace's
// only call of serde-saphyr in each direction, and the classifiers have to name
// its own error types to take one apart. Everywhere else, all of them are denied.
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the entry points and classifiers every other caller is funneled into"
)]

use serde::de::DeserializeOwned;

/// Write `value` as YAML.
///
/// # Errors
///
/// A [`SerializeFailure`] when `value` cannot be written as YAML. It names the
/// kind of failure and never quotes the value.
pub fn serialize<T: serde::Serialize>(value: &T) -> Result<String, SerializeFailure> {
    serde_saphyr::to_string(value).map_err(|e| SerializeFailure::of(&e))
}

/// Why a value could not be written as YAML, without quoting it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerializeFailure {
    /// A value refused to be written, or its own rendering failed.
    Value,
    /// The serializer failed in a way that is a bug in selfie, not in the value.
    Internal,
}

impl SerializeFailure {
    // This classifies from the variant alone and renders no text from it.
    // `Message` holds whatever a `Serialize` impl said, which can name a key or
    // quote a value, and `Unexpected` holds the serializer's own words.
    fn of(error: &serde_saphyr::SerializeError) -> Self {
        use serde_saphyr::SerializeError as E;
        match error {
            // The value is at fault. `Format` is a `Display` impl failing inside
            // `collect_str`, and the last four are what the `SingleQuoted` and
            // `Tagged` wrappers raise about what they were given.
            E::Message { .. }
            | E::Format { .. }
            | E::SingleQuotedRequiresEscaping { .. }
            | E::EmptyResolvedTag
            | E::InvalidGlobalTagUri { .. }
            | E::CoreTypeTagAsEnumVariant { .. } => Self::Value,
            // Selfie is at fault. `Unexpected` is serde-saphyr's own invariant
            // violation, and selfie passes no options that could be invalid. Only
            // the `io::Write` adapter builds `IO`, and `serialize` writes into a
            // `String` through `fmt::Write`.
            E::Unexpected { .. } | E::InvalidOptions(_) | E::IO { .. } => Self::Internal,
            // `SerializeError` is `#[non_exhaustive]`, so a variant added later
            // lands here. It is classed as selfie's until someone reads what it
            // means and lists it above.
            _ => Self::Internal,
        }
    }
}

impl std::fmt::Display for SerializeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Value => "a value in it has a shape YAML cannot hold",
            Self::Internal => "the YAML serializer failed, which is a bug in selfie",
        })
    }
}

impl std::error::Error for SerializeFailure {}

/// Read `content` as `T`.
///
/// Suppresses source snippets, so a failure describes the shape of the problem
/// and where it is without quoting what was there.
///
/// # Errors
///
/// [`ParseFailure`] when `content` is not valid YAML, or does not describe a `T`.
pub fn parse<T: DeserializeOwned>(content: &str) -> Result<T, ParseFailure> {
    // One route to the parser, so a file read either way is parsed alike.
    parse_reporting_ignored(content, |_| {})
}

/// Read `content` as `T`, as [`parse`] does, and hand `ignored` the path of
/// every key `T` did not consume.
///
/// An ignored mapping is reported once, at its own key, and not key by key
/// inside it.
///
/// # Errors
///
/// [`ParseFailure`] when `content` is not valid YAML, or does not describe a `T`.
pub fn parse_reporting_ignored<T: DeserializeOwned>(
    content: &str,
    mut ignored: impl FnMut(&serde_ignored::Path<'_>),
) -> Result<T, ParseFailure> {
    // `ParseFailure` is what keeps the file's text out of the answer; suppressing
    // the snippet means the parser never builds the quoted window in the first
    // place. Set here rather than at each call site so a new caller cannot omit it.
    //
    // `PassThrough` hands `.inf`, `.nan` or `1e999` to a reader that takes any
    // value, as the package's top-level key check does. The default refuses the
    // whole file for one, though a text field reads the same value as text.
    // `AsString` would rewrite `1e999` as `.inf` for a reader that keeps it.
    let parsed = serde_saphyr::with_deserializer_from_str_with_options(
        content,
        serde_saphyr::options! {
            with_snippet: false,
            non_finite_float_policy: serde_saphyr::options::NonFiniteFloatPolicy::PassThrough
        },
        |deserializer| serde_ignored::deserialize(deserializer, |path| ignored(&path)),
    );
    parsed.map_err(|e| ParseFailure::of(&e))
}

/// Where a parser stopped, as a line and a column.
///
/// Both are 1-indexed and count **characters**, which is what serde-saphyr
/// reports: a tab is one column and a multi-byte character is one column.
// A named pair rather than `(u64, u64)` because it is serialized as two JSON
// fields and destructured by three adapters; a tuple makes `line` and `column`
// swappable without a compile error at every one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceLocation {
    line: u64,
    column: u64,
}

impl SourceLocation {
    /// The location at `line` and `column`, both 1-indexed, or `None` for line
    /// 0, which serde-saphyr reports for a location it does not know.
    #[must_use]
    pub fn new(line: u64, column: u64) -> Option<Self> {
        (line != 0).then_some(Self { line, column })
    }

    /// Where `location` is, or `None` when serde-saphyr does not know.
    // Line 0 is the library's "unknown" sentinel. Comparing against
    // `Location::UNKNOWN` instead would miss it: that constant carries a span and a
    // source id, which the derived `PartialEq` compares as well, so a
    // located-but-line-0 value would render as "line 0, column 0".
    pub(crate) fn from_location(location: &serde_saphyr::Location) -> Option<Self> {
        Self::new(location.line(), location.column())
    }

    /// The 1-indexed line.
    #[must_use]
    pub fn line(&self) -> u64 {
        self.line
    }

    /// The 1-indexed column, counted in characters.
    #[must_use]
    pub fn column(&self) -> u64 {
        self.column
    }
}

/// "line N, column M": the one way selfie words a location.
impl std::fmt::Display for SourceLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {}, column {}", self.line, self.column)
    }
}

/// Reports why a YAML file could not be parsed, without quoting the file.
///
/// Renders the failure class and the line and column. The class is a fixed
/// string, save for the bracket or single character a scanner failure stopped on;
/// the location is a pair of numbers.
///
/// **This is not a guarantee that nothing about the file escapes**: a column is an
/// offset into the offending line, so it discloses that line's layout.
// Why the doc above stops short of an absolute.
//
// Both numbers are derived from the file. The column is an offset into the
// offending line, so it encodes that line's layout: for `  <key>: <value>` a type
// mismatch reports `len(key) + 5`, giving away the key's length. A scanner failure
// adds the bracket or character it stopped on -- one character, escaped.
//
// Accepted, because a location is what makes the message actionable and the file
// is owner-only. Do not restate this as "nothing the file contained".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseFailure {
    wording: Wording,
    location: Option<SourceLocation>,
}

/// Where a [`ParseFailure`]'s sentence comes from.
// Two shapes rather than one `String`, so the audited surface is one variant wide.
// `Classified` cannot carry file content at all: both halves are `&'static str`.
// `Parser` can, which is why every value it holds has to come from the gate in
// `parser_wording` rather than from anywhere a message happens to be available.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Wording {
    /// Selfie's own vocabulary, optionally followed by a noun the deserializer
    /// supplied -- a field name or a type name, never a value from the file.
    Classified {
        kind: &'static str,
        detail: Option<&'static str>,
    },
    /// The YAML parser's own sentence.
    Parser(String),
}

impl ParseFailure {
    /// Classify `error` without reading any of the parsed content out of it.
    fn of(error: &serde_saphyr::Error) -> Self {
        use serde_saphyr::Error as E;

        // Unwrap the snippet wrapper before matching. `parse` suppresses snippets,
        // so nothing wraps today -- but if that option is ever dropped, every
        // *located* error arrives as `WithSnippet` and every arm below falls to the
        // catch-all, collapsing the classification to one kind with nothing to
        // notice it by. Located, not every: the library wraps only when the error
        // carries a location, so the ones that do not -- an IO failure, invalid
        // UTF-8 -- would still classify correctly, which is the half that would
        // make the collapse look intermittent.
        let error = error.without_snippet();

        // The parser's own wording says far more than "not valid YAML" for what a
        // hand-edited file actually hits -- a stray colon, an unclosed bracket, a
        // tab in indentation. Those arrive as a scanner error, which the
        // classification below sees only as one undifferentiated variant.
        if let E::ExternalMessage { source, .. } = error
            && let serde_saphyr::ExternalMessageSource::Parser(scan) = source.as_ref()
            && let Some(wording) = parser_wording(scan)
        {
            return Self {
                wording: Wording::Parser(wording),
                location: located(error),
            };
        }

        // Every arm yields `&'static str`, so no arm can carry a key, a value or a
        // tag out of the error. `Box::leak` of a formatted string would also
        // compile, so this stops an accidental leak, not a deliberate one.
        //
        // The three `Some` arms forward the deserializer's own vocabulary rather
        // than the file's; `no_passed_through_text_carries_input` holds them to it.
        //
        // `serde_saphyr::Error` is `#[non_exhaustive]`, so the catch-all is
        // required and a future variant lands there rather than rendering whatever
        // it interpolates.
        let (kind, detail) = match error {
            E::DuplicateMappingKey { .. } => ("a key is listed twice", None),
            // Each kind below is worded so the library's own noun can follow it
            // directly: "the file has the wrong shape, expected" and "mapping
            // start" read as a single sentence.
            E::Unexpected { expected, .. } => {
                ("the file has the wrong shape, expected", Some(*expected))
            }
            E::SerdeMissingField { field, .. } => ("an entry is missing the field", Some(*field)),
            // Unreachable while every field of a state file is a `String`. It is
            // kept so that if that stops being true, the error is classified here
            // rather than falling silently to the catch-all.
            E::InvalidScalar { ty, .. } => ("a value is not a valid", Some(*ty)),
            E::NullIntoString { .. } => ("a value is empty where text is required", None),
            // The hint this variant carries is content-free but names
            // `from_multiple`, a serde-saphyr entry point the reader cannot call.
            E::MultipleDocuments { .. } => ("the file holds more than one YAML document", None),
            E::Eof { .. } => ("the file ends sooner than expected", None),

            // These carry a `Location` and nothing else, so naming them cannot
            // leak: there is no field to leak from. Collapsing them into the
            // catch-all cost a diagnosis for no safety.
            //
            // Check that field list before adding to this group. It is the
            // safety argument, so a variant that does not fit it does not just
            // sit here harmlessly -- it invites the next person to forward a
            // field on the strength of a sentence that was never true of it.
            E::UnknownAnchor { .. } => ("the file refers to an anchor it never defines", None),
            E::MergeValueNotMapOrSeqOfMaps { .. } => (
                "a merge key does not refer to a mapping or a list of mappings",
                None,
            ),
            E::MergeKeyNotAllowed { .. } => ("a merge key is not allowed here", None),
            E::UnexpectedMappingEnd { .. }
            | E::UnexpectedSequenceEnd { .. }
            | E::ContainerEndMismatch { .. } => {
                ("the file has an unbalanced list or mapping", None)
            }
            E::InvalidBinaryBase64 { .. } => ("a !!binary value is not valid base64", None),
            E::BinaryNotUtf8 { .. } => ("a !!binary value is not text", None),
            E::TaggedScalarCannotDeserializeIntoString { .. } => {
                ("a tagged value cannot be read as text", None)
            }

            // Unlike the group above, this one carries `required` and `actual`,
            // the indentation width found in the file -- content-derived, the
            // same residual class as the location. Nothing forwards it, because
            // the arm binds `..`; it sits apart rather than inside a group whose
            // stated property is "no field to leak from".
            //
            // Unreachable as well: `require_indent` defaults to `Unchecked` and
            // selfie sets only `with_snippet`, so bad indentation arrives as a
            // scanner error. Kept for the same reason as `InvalidScalar`.
            E::IndentationError { .. } => ("the file's indentation is wrong", None),

            // Named apart because they describe different conditions, not
            // because a bomb reaches them -- it does not. A 745-byte
            // billion-laughs surfaces as `AliasError` wrapping a budget breach
            // and lands in the catch-all; heavy alias reuse surfaces as
            // `Budget`. These three are kept distinct so that if they ever do
            // fire they do not inherit a size wording that is wrong for them.
            E::AliasReplayLimitExceeded { .. }
            | E::AliasExpansionLimitExceeded { .. }
            | E::AliasReplayStackDepthExceeded { .. } => (
                "the file's aliases expand to far more than it contains",
                None,
            ),
            // Not a size condition at all: an internal counter wrapped.
            E::AliasReplayCounterOverflow { .. } => (
                "the file could not be expanded; an internal limit was reached",
                None,
            ),
            E::Budget { .. } => ("the file is too large or too complex", None),
            _ => ("the file is not valid YAML", None),
        };

        Self {
            wording: Wording::Classified { kind, detail },
            location: located(error),
        }
    }

    /// Where the parser stopped, when it reported a location.
    #[must_use]
    pub fn location(&self) -> Option<SourceLocation> {
        self.location
    }

    /// What went wrong, without the line and column.
    ///
    /// Use this where the location has a field of its own and the prose would
    /// otherwise state it twice. Where it does not, render the failure itself.
    #[must_use]
    pub fn reason(&self) -> String {
        match &self.wording {
            Wording::Classified { kind, detail } => match detail {
                Some(detail) => format!("{kind} {detail}"),
                None => (*kind).to_string(),
            },
            Wording::Parser(sentence) => sentence.clone(),
        }
    }
}

// The scanner's own sentence for `scan`, or `None` where that sentence could quote
// the file. Every kind named writes a fixed string apart from a bracket or the
// offending character -- the disclosure the column number already makes.
//
// Named one by one rather than deducted from a catch-all: `ErrorKind` is
// `#[non_exhaustive]`, so a catch-all forwards whatever a dependency bump adds.
// An unnamed kind falls to the classification instead, which quotes nothing.
//
// Read from `kind()`, not the `msg` beside it, which appends the include chain
// when a parser stack has one.
fn parser_wording(scan: &serde_saphyr::granit_parser::ScanError) -> Option<String> {
    use serde_saphyr::granit_parser::ErrorKind;

    let kind = scan.kind();
    match kind {
        ErrorKind::TooManyComments
        | ErrorKind::UnexpectedEofFlowSequence
        | ErrorKind::UnexpectedEofFlowMapping
        | ErrorKind::UnexpectedEofImplicitFlowMapping
        | ErrorKind::UnexpectedEofBlockSequence
        | ErrorKind::UnexpectedEofBlockMapping
        | ErrorKind::UnexpectedEof
        | ErrorKind::ExpectedStreamStart
        | ErrorKind::DuplicateVersionDirective
        | ErrorKind::UnsupportedYamlMajorVersion
        | ErrorKind::DuplicateTagDirective
        | ErrorKind::ExpectedDocumentStart
        | ErrorKind::MissingDocumentEndBeforeDirective
        | ErrorKind::AnchorCountOverflow
        | ErrorKind::UnknownAnchor
        | ErrorKind::ExpectedNodeContent
        | ErrorKind::ExpectedBlockMappingKey
        | ErrorKind::ExpectedFlowMappingSeparator
        | ErrorKind::ExpectedFlowSequenceSeparator
        | ErrorKind::ExpectedBlockSequenceEntry
        | ErrorKind::UndeclaredTagHandle
        | ErrorKind::MissingIncludeResolver
        | ErrorKind::MultipleDocumentsUnsupported
        | ErrorKind::InputOffsetsWithoutSlice
        | ErrorKind::InputSlicingUnavailable
        | ErrorKind::ExpectedTagBang
        | ErrorKind::ExpectedTagDirectiveBang
        | ErrorKind::InvalidGlobalTagCharacter
        | ErrorKind::SimpleKeyExpected
        | ErrorKind::InvalidSimpleKey
        | ErrorKind::InvalidDocumentEnd
        | ErrorKind::InvalidIndentation
        | ErrorKind::BomInsideDocument
        | ErrorKind::UnexpectedCharacter { .. }
        | ErrorKind::TabNotAllowed
        | ErrorKind::TabInBlockIndentation
        | ErrorKind::CommentInterceptedScalar
        | ErrorKind::ExpectedWhitespace
        | ErrorKind::CommentNotSeparated
        | ErrorKind::InvalidDirectiveTerminator
        | ErrorKind::MissingYamlVersionSeparator
        | ErrorKind::MissingDirectiveName
        | ErrorKind::InvalidDirectiveName
        | ErrorKind::YamlVersionTooLong
        | ErrorKind::MissingYamlVersion
        | ErrorKind::InvalidTagDirectiveTerminator
        | ErrorKind::InvalidTagTerminator
        | ErrorKind::MissingTagUri
        | ErrorKind::UnclosedVerbatimTag
        | ErrorKind::InvalidTagEscape
        | ErrorKind::InvalidTagUtf8LeadingByte
        | ErrorKind::InvalidTagUtf8TrailingByte
        | ErrorKind::InvalidTagUtf8
        | ErrorKind::MissingAnchorOrAliasName
        | ErrorKind::MisplacedFlowCollectionEnd
        | ErrorKind::MismatchedFlowCollectionEnd { .. }
        | ErrorKind::UnclosedFlowCollection { .. }
        | ErrorKind::RecursionLimitExceeded
        | ErrorKind::BlockEntryInFlowCollection
        | ErrorKind::BlockSequenceEntryNotAllowed
        | ErrorKind::InvalidBlockEntryWhitespace
        | ErrorKind::ZeroBlockScalarIndent
        | ErrorKind::InvalidBlockScalarHeader
        | ErrorKind::TabAtBlockScalarStart
        | ErrorKind::InvalidBlockScalarIndent
        | ErrorKind::DocumentIndicatorInQuotedScalar
        | ErrorKind::UnclosedQuotedScalar
        | ErrorKind::TabInIndentation
        | ErrorKind::InvalidQuotedScalarIndent
        | ErrorKind::InvalidTrailingSingleQuotedScalar
        | ErrorKind::InvalidTrailingDoubleQuotedScalar
        | ErrorKind::UnknownQuotedScalarEscape
        | ErrorKind::InvalidQuotedScalarHexEscape
        | ErrorKind::InvalidLowSurrogateHexEscape
        | ErrorKind::InvalidLowSurrogate
        | ErrorKind::MissingLowSurrogate
        | ErrorKind::UnpairedLowSurrogate
        | ErrorKind::InvalidUnicodeEscape
        | ErrorKind::InvalidFlowScalarIndent
        | ErrorKind::PlainScalarStartsWithDashFlowIndicator
        | ErrorKind::TabInPlainScalar
        | ErrorKind::UnexpectedEndOfPlainScalar
        | ErrorKind::MappingKeyNotAllowed
        | ErrorKind::FlowMappingValueAdjacentCollection
        | ErrorKind::InvalidMappingValueWhitespace
        | ErrorKind::InvalidColonPlacement
        | ErrorKind::MappingValueNotAllowed => Some(kind.to_string()),

        // `InputIo`, `InputDecoding` and `InputByteLimitExceeded` interpolate what
        // an input adapter supplied and `Custom` what an include resolver
        // supplied. Anything else is a kind this list has never seen.
        //
        // The allowed struct variants are matched as `{ .. }`, so a field added to
        // one of them compiles here and is forwarded; a field added to a unit
        // variant is a compile error, which covers all but three of them.
        _ => None,
    }
}

fn located(error: &serde_saphyr::Error) -> Option<SourceLocation> {
    error
        .location()
        .as_ref()
        .and_then(SourceLocation::from_location)
}

impl std::fmt::Display for ParseFailure {
    // Written into the formatter rather than through `reason`, which would build a
    // `String` every time a failure is rendered.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.wording {
            Wording::Classified { kind, detail } => {
                f.write_str(kind)?;
                if let Some(detail) = detail {
                    write!(f, " {detail}")?;
                }
            }
            Wording::Parser(sentence) => f.write_str(sentence)?,
        }
        if let Some(at) = self.location {
            write!(f, " at {at}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ParseFailure {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use std::collections::HashMap;

    // A value whose `Serialize` impl fails with its own words, as one naming a
    // key or a value would.
    struct Refuses;

    impl serde::Serialize for Refuses {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("hunter2-is-the-value"))
        }
    }

    // A write failure never quotes what the value said; the control shows the
    // raw error does.
    #[test]
    fn a_write_failure_does_not_quote_the_value() {
        let raw = serde_saphyr::to_string(&Refuses).unwrap_err().to_string();
        assert!(raw.contains("hunter2-is-the-value"), "control: {raw}");

        let failure = serialize(&Refuses).unwrap_err();

        assert_eq!(failure, SerializeFailure::Value);
        assert!(!failure.to_string().contains("hunter2"), "{failure}");
    }

    // A failure the value causes, wrappers included, is the value's; one only
    // selfie or serde-saphyr can cause is selfie's.
    #[test]
    fn a_write_failure_is_classed_by_whose_it_is() {
        use serde_saphyr::SerializeError as E;

        let tag = || "!x".to_string();
        let cases = [
            (
                E::Message {
                    msg: "m".to_string(),
                },
                SerializeFailure::Value,
            ),
            (
                E::Format {
                    error: std::fmt::Error,
                },
                SerializeFailure::Value,
            ),
            (
                E::SingleQuotedRequiresEscaping { ch: '\n' },
                SerializeFailure::Value,
            ),
            (E::EmptyResolvedTag, SerializeFailure::Value),
            (
                E::InvalidGlobalTagUri { tag: tag() },
                SerializeFailure::Value,
            ),
            (
                E::CoreTypeTagAsEnumVariant {
                    tag: tag(),
                    variant: "v".to_string(),
                },
                SerializeFailure::Value,
            ),
            (
                E::Unexpected {
                    msg: "m".to_string(),
                },
                SerializeFailure::Internal,
            ),
            (
                E::InvalidOptions("o".to_string()),
                SerializeFailure::Internal,
            ),
            (
                E::IO {
                    error: std::io::Error::other("e"),
                },
                SerializeFailure::Internal,
            ),
        ];
        for (error, class) in cases {
            assert_eq!(SerializeFailure::of(&error), class, "{error:?}");
        }
    }

    // Line 0 is the parser's unknown location, so it cannot be built. Column 0
    // on a real line is a location like any other.
    #[test]
    fn a_location_at_line_zero_is_none() {
        assert_eq!(SourceLocation::new(0, 5), None);
        assert!(SourceLocation::new(5, 0).is_some());
        assert_eq!(
            SourceLocation::new(5, 15)
                .map(|at| at.to_string())
                .as_deref(),
            Some("line 5, column 15")
        );
    }

    // Shaped like a package spec, because the failures worth covering are the ones a
    // hand-edited spec produces.
    #[derive(Debug, Deserialize)]
    #[expect(
        dead_code,
        reason = "the fields shape what serde asks the parser for; nothing reads them back"
    )]
    struct Spec {
        name: String,
        #[serde(default)]
        dotfiles: Vec<HashMap<String, String>>,
        environments: HashMap<String, Environment>,
    }

    // `deny_unknown_fields` is what reaches the serde variants that quote a key
    // from the file rather than a name from this struct. Without it no fixture
    // below reaches them, and the scan for planted text has nothing to catch.
    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    #[expect(
        dead_code,
        reason = "the field shape is the point; nothing reads the parsed value back"
    )]
    struct Environment {
        install: String,
    }

    // A secret-shaped string, planted three lines above every failure below. It is
    // not a secret itself; it is the kind of thing a `command:` entry holds, and it
    // is what a source snippet would quote if one ever came back.
    const PLANTED: &str = "op://vault/private/DEPLOY_TOKEN";

    const CATCH_ALL: &str = "the file is not valid YAML";

    fn spec_with(tail: &str) -> String {
        format!(
            "name: pkg\ndotfiles:\n  - command: op read {PLANTED}\n    target: ~/.npmrc\n{tail}"
        )
    }

    // Every shape a malformed spec takes, and the sentence each one earns.
    //
    // Two assertions pulling opposite ways: no row may quote the planted string,
    // and every row must earn its exact sentence. A row that regresses to the
    // catch-all loses the diagnosis without losing anything a reader would notice.
    //
    // The last row earns the catch-all and is pinned to it. `SerdeUnknownField`
    // names the key it found, and that key is the file's.
    #[test]
    fn every_malformed_spec_is_diagnosed_without_quoting_the_file() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "misplaced colon",
                "environments: {a: b: c}\n",
                "the file has the wrong shape, expected mapping start",
            ),
            (
                "unclosed flow sequence",
                "environments: [oops\n",
                "the file has the wrong shape, expected mapping start",
            ),
            (
                "unclosed flow mapping",
                "environments: {oops\n",
                "unclosed bracket '{'",
            ),
            (
                "mismatched bracket",
                "environments: [oops}\n",
                "the file has the wrong shape, expected mapping start",
            ),
            (
                "unexpected character",
                "environments: @nope\n",
                "unexpected character: `@'",
            ),
            (
                "unclosed quoted scalar",
                "environments: \"oops\n",
                "unclosed quote",
            ),
            (
                "tab in indentation",
                "environments:\n\tmacos: {}\n",
                "tabs disallowed within this context (block indentation)",
            ),
            (
                "block scalar indent",
                "environments: |\n  a\n b\n",
                "the file has the wrong shape, expected mapping start",
            ),
            (
                "unknown escape",
                "environments: \"a\\qb\"\n",
                "while parsing a quoted scalar, found unknown escape character",
            ),
            (
                "unknown anchor",
                "environments: *ghost\n",
                "the file refers to an anchor it never defines",
            ),
            (
                "bad directive",
                "%YAML x.y\n---\nenvironments: {}\n",
                "while scanning a YAML directive, did not find expected version number",
            ),
            (
                "undeclared tag handle",
                "environments: !e!thing {}\n",
                "the handle wasn't declared",
            ),
            (
                "block entry in flow",
                "environments: [- a]\n",
                "the file has the wrong shape, expected mapping start",
            ),
            (
                "byte order mark inside",
                "environments: {}\n\u{feff}extra: 1\n",
                "a BOM must not appear inside a document",
            ),
            (
                "tab after a key",
                "environments:\n  macos:\n\tinstall: x\n",
                "tabs disallowed within this context (block indentation)",
            ),
            (
                "missing field",
                "",
                "an entry is missing the field environments",
            ),
            (
                "duplicate key",
                "environments: {}\nenvironments: {}\n",
                "a key is listed twice",
            ),
            (
                "wrong shape",
                "environments: 3\n",
                "the file has the wrong shape, expected mapping start",
            ),
            (
                "multiple documents",
                "environments: {}\n---\nname: two\n",
                "the file holds more than one YAML document",
            ),
            (
                "value where a mapping belongs",
                "environments:\n  macos: op://vault/private/other\n",
                "the file has the wrong shape, expected mapping start",
            ),
            (
                "unknown field named for a vault",
                "environments:\n  macos:\n    install: x\n    op_vault_field: y\n",
                CATCH_ALL,
            ),
        ];

        for (label, tail, expected) in cases {
            let failure = parse::<Spec>(&spec_with(tail)).expect_err("fixture must fail to parse");
            let rendered = failure.to_string();

            for fragment in ["vault", "private", "DEPLOY_TOKEN", "npmrc", "op read"] {
                assert!(
                    !rendered.contains(fragment),
                    "{label}: quoted `{fragment}` from the file: {rendered}"
                );
            }

            // From the right, because `Display` appends the location last. A
            // sentence holding those words itself would otherwise be cut in half
            // and compared against the wrong half of the expectation.
            let sentence = rendered
                .rsplit_once(" at line ")
                .map_or(rendered.as_str(), |(sentence, _)| sentence);
            assert_eq!(&sentence, expected, "{label}");
        }
    }

    // The location suffix, pinned at its source rather than at a render site.
    //
    // Several surfaces carry a parse failure as prose and nothing else, so this
    // suffix is the only thing telling a reader where to look. It is redundant
    // beside the CLI's source window and someone will reasonably propose dropping
    // it; this is what makes that a visible change rather than a silent one.
    #[test]
    fn a_located_failure_ends_with_its_line_and_column() {
        let failure = parse::<Spec>(&spec_with("environments: {oops\n")).expect_err("must fail");

        let rendered = failure.to_string();
        assert!(
            rendered.ends_with(" at line 5, column 15"),
            "the rendering must end with the location, got: {rendered}"
        );
    }

    // The gate in `parser_wording`, from the other side: a message that would carry
    // a value is refused rather than trimmed.
    #[test]
    fn a_parser_message_carrying_adapter_text_is_refused() {
        let scan = serde_saphyr::granit_parser::ScanError::new(
            serde_saphyr::granit_parser::Marker::new(0, 1, 0),
            format!("resolver said {PLANTED}"),
        );

        assert!(
            parser_wording(&scan).is_none(),
            "an adapter-supplied message must not become the failure's wording"
        );
    }

    // A location is reported as numbers, for a caller that has its own field for it.
    #[test]
    fn a_located_failure_answers_with_the_line_and_column() {
        let failure = parse::<Spec>("name: pkg\nenvironments: 3\n").expect_err("must fail");

        let at = failure.location().expect("the fixture reports a location");
        assert_eq!((at.line(), at.column()), (2, 15));
    }
}
