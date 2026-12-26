//! The YAML parser's own sentences, where they cannot quote the file.

/// A sentence of the YAML parser's that cannot quote the file.
// The field is private to this file, so `parser_wording` is the one way to
// build it, and other text cannot reach a sentence as the parser's words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParserWording(String);

impl ParserWording {
    pub(super) fn as_str(&self) -> &str {
        &self.0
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
pub(super) fn parser_wording(
    scan: &serde_saphyr::granit_parser::ScanError,
) -> Option<ParserWording> {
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
        | ErrorKind::MappingValueNotAllowed => Some(ParserWording(kind.to_string())),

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
