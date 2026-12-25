// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{convert::Infallible, fmt, str::Utf8Error};

use capnp::ErrorKind;
use purrdf_core::RdfDiagnostic;
use purrdf_core::ir::NativeBuildError;
use purrdf_lex::allocation::StorageError;
use thin_rust_error::{ErrorValue, StructuredError};

const fn transport_code(kind: ErrorKind) -> &'static str {
    match kind {
        ErrorKind::Failed => "failed",
        ErrorKind::Overloaded => "overloaded",
        ErrorKind::Disconnected => "disconnected",
        ErrorKind::Unimplemented => "unimplemented",
        ErrorKind::BufferNotLargeEnough => "buffer-not-large-enough",
        ErrorKind::CannotCreateACanonicalMessageWithACapability => {
            "cannot-create-a-canonical-message-with-a-capability"
        }
        ErrorKind::CannotSetAnyPointerFieldToAPrimitiveValue => {
            "cannot-set-any-pointer-field-to-a-primitive-value"
        }
        ErrorKind::CantHandleNonStructInlineComposite => "cant-handle-non-struct-inline-composite",
        ErrorKind::EmptyBuffer => "empty-buffer",
        ErrorKind::EmptySlice => "empty-slice",
        ErrorKind::EnumValueOrUnionDiscriminantNotPresent(..) => {
            "enum-value-or-union-discriminant-not-present"
        }
        ErrorKind::ExistingListPointerIsNotByteSized => "existing-list-pointer-is-not-byte-sized",
        ErrorKind::ExistingListValueIsIncompatibleWithExpectedType => {
            "existing-list-value-is-incompatible-with-expected-type"
        }
        ErrorKind::ExistingPointerIsNotAList => "existing-pointer-is-not-a-list",
        ErrorKind::ExpectedAListOrBlob => "expected-a-list-or-blob",
        ErrorKind::ExpectedAPointerListButGotAListOfDataOnlyStructs => {
            "expected-a-pointer-list-but-got-a-list-of-data-only-structs"
        }
        ErrorKind::ExpectedAPrimitiveListButGotAListOfPointerOnlyStructs => {
            "expected-a-primitive-list-but-got-a-list-of-pointer-only-structs"
        }
        ErrorKind::FailedToFillTheWholeBuffer => "failed-to-fill-the-whole-buffer",
        ErrorKind::FieldAndDefaultMismatch => "field-and-default-mismatch",
        ErrorKind::FieldNotFound => "field-not-found",
        ErrorKind::FoundBitListWhereStructListWasExpected => {
            "found-bit-list-where-struct-list-was-expected"
        }
        ErrorKind::FoundStructListWhereBitListWasExpected => {
            "found-struct-list-where-bit-list-was-expected"
        }
        ErrorKind::FourByteLengthTooBigForUSize => "four-byte-length-too-big-for-usize",
        ErrorKind::FourByteSegmentLengthTooBigForUSize => {
            "four-byte-segment-length-too-big-for-usize"
        }
        ErrorKind::GroupFieldButTypeIsNotStruct => "group-field-but-type-is-not-struct",
        ErrorKind::InitIsOnlyValidForStructAndAnyPointerFields => {
            "init-is-only-valid-for-struct-and-any-pointer-fields"
        }
        ErrorKind::InitnIsOnlyValidForListTextOrDataFields => {
            "initn-is-only-valid-for-list-text-or-data-fields"
        }
        ErrorKind::InlineCompositeListWithNonStructElementsNotSupported => {
            "inline-composite-list-with-non-struct-elements-not-supported"
        }
        ErrorKind::InlineCompositeListsElementsOverrunItsWordCount => {
            "inline-composite-lists-elements-overrun-its-word-count"
        }
        ErrorKind::InlineCompositeListsOfNonStructTypeAreNotSupported => {
            "inline-composite-lists-of-non-struct-type-are-not-supported"
        }
        ErrorKind::InvalidNumberOfSegments(..) => "invalid-number-of-segments",
        ErrorKind::InvalidSegmentId(..) => "invalid-segment-id",
        ErrorKind::ListAnyPointerNotSupported => "list-any-pointer-not-supported",
        ErrorKind::ListCapabilityNotSupported => "list-capability-not-supported",
        ErrorKind::MalformedDoubleFarPointer => "malformed-double-far-pointer",
        ErrorKind::MessageContainsInvalidCapabilityPointer => {
            "message-contains-invalid-capability-pointer"
        }
        ErrorKind::MessageContainsListPointerOfNonBytesWhereDataWasExpected => {
            "message-contains-list-pointer-of-non-bytes-where-data-was-expected"
        }
        ErrorKind::MessageContainsListPointerOfNonBytesWhereTextWasExpected => {
            "message-contains-list-pointer-of-non-bytes-where-text-was-expected"
        }
        ErrorKind::MessageContainsListWithIncompatibleElementType => {
            "message-contains-list-with-incompatible-element-type"
        }
        ErrorKind::MessageContainsNonCapabilityPointerWhereCapabilityPointerWasExpected => {
            "message-contains-non-capability-pointer-where-capability-pointer-was-expected"
        }
        ErrorKind::MessageContainsNonStructPointerWhereStructPointerWasExpected => {
            "message-contains-non-struct-pointer-where-struct-pointer-was-expected"
        }
        ErrorKind::MessageContainsNonListPointerWhereDataWasExpected => {
            "message-contains-non-list-pointer-where-data-was-expected"
        }
        ErrorKind::MessageContainsNonListPointerWhereListPointerWasExpected => {
            "message-contains-non-list-pointer-where-list-pointer-was-expected"
        }
        ErrorKind::MessageContainsNonListPointerWhereTextWasExpected => {
            "message-contains-non-list-pointer-where-text-was-expected"
        }
        ErrorKind::MessageContainsNullCapabilityPointer => {
            "message-contains-null-capability-pointer"
        }
        ErrorKind::MessageContainsOutOfBoundsPointer => "message-contains-out-of-bounds-pointer",
        ErrorKind::MessageContainsTextThatIsNotNULTerminated => {
            "message-contains-text-that-is-not-nul-terminated"
        }
        ErrorKind::MessageEndsPrematurely(..) => "message-ends-prematurely",
        ErrorKind::MessageIsTooDeeplyNested => "message-is-too-deeply-nested",
        ErrorKind::MessageIsTooDeeplyNestedOrContainsCycles => {
            "message-is-too-deeply-nested-or-contains-cycles"
        }
        ErrorKind::MessageNotAlignedBy8BytesBoundary => "message-not-aligned-by-8-bytes-boundary",
        ErrorKind::MessageSizeOverflow => "message-size-overflow",
        ErrorKind::MessageTooLarge(..) => "message-too-large",
        ErrorKind::NestingLimitExceeded => "nesting-limit-exceeded",
        ErrorKind::NotAStruct => "not-a-struct",
        ErrorKind::OnlyOneOfTheSectionPointersIsPointingToOurself => {
            "only-one-of-the-section-pointers-is-pointing-to-ourself"
        }
        ErrorKind::PackedInputDidNotEndCleanlyOnASegmentBoundary => {
            "packed-input-did-not-end-cleanly-on-a-segment-boundary"
        }
        ErrorKind::PrematureEndOfFile => "premature-end-of-file",
        ErrorKind::PrematureEndOfPackedInput => "premature-end-of-packed-input",
        ErrorKind::ReadLimitExceeded => "read-limit-exceeded",
        ErrorKind::SettingDynamicCapabilitiesIsUnsupported => {
            "setting-dynamic-capabilities-is-unsupported"
        }
        ErrorKind::StructReaderHadBitwidthOtherThan1 => "struct-reader-had-bitwidth-other-than-1",
        ErrorKind::TextBlobMissingNULTerminator => "text-blob-missing-nul-terminator",
        ErrorKind::TextContainsNonUtf8Data(..) => "text-contains-non-utf8-data",
        ErrorKind::TriedToReadFromNullArena => "tried-to-read-from-null-arena",
        ErrorKind::TypeMismatch => "type-mismatch",
        ErrorKind::UnalignedSegment => "unaligned-segment",
        ErrorKind::UnexpectedFarPointer => "unexpected-far-pointer",
        ErrorKind::UnknownPointerType => "unknown-pointer-type",
        _ => "unknown-capnp-kind",
    }
}

/// An independently bounded operation cost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Dimension {
    /// Number of wire records processed.
    Nodes,
    /// RDF term nesting depth.
    Depth,
    /// Framing or lexical payload bytes.
    Bytes,
    /// Term occurrences after reference expansion.
    ExpandedNodes,
}

impl Dimension {
    const fn code(self) -> &'static str {
        match self {
            Self::Nodes => "nodes",
            Self::Depth => "depth",
            Self::Bytes => "bytes",
            Self::ExpandedNodes => "expanded-nodes",
        }
    }
}

/// A structural position holding a transported RDF term.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Position {
    /// A standalone document root or a bound result cell.
    Root,
    /// One of a statement or triple term's coordinates.
    Subject,
    /// Statement or triple term predicate.
    Predicate,
    /// Statement or triple term object.
    Object,
    /// Graph name.
    Graph,
    /// Literal datatype IRI.
    Datatype,
    /// Reifying resource.
    Reifier,
    /// Reified triple term.
    Target,
}

impl Position {
    const fn code(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::Subject => "subject",
            Self::Predicate => "predicate",
            Self::Object => "object",
            Self::Graph => "graph",
            Self::Datatype => "datatype",
            Self::Reifier => "reifier",
            Self::Target => "target",
        }
    }
}

/// An RDF or Cap’n Proto boundary refusal, retaining its original typed cause.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error<View = Infallible> {
    /// A Cap’n Proto transport or pointer failure.
    Transport(capnp::Error),
    /// A union or enum discriminant not defined by this schema.
    UnknownArm(capnp::NotInSchema),
    /// A text value that is not UTF-8.
    Utf8(Utf8Error),
    /// The native RDF validator refused the reconstructed term or dataset.
    Validation(RdfDiagnostic),
    /// A physical allocation or native admission failure.
    Storage(StorageError),
    /// The source view's original read failure.
    View(View),
    /// An unsupported or omitted format version.
    Version(u16),
    /// A required schema field is absent or a reserved arm is selected.
    Missing(&'static str),
    /// A wire reference is zero, out of bounds, or not child-before-parent.
    Reference {
        /// The checked RDF position.
        position: Position,
        /// The rejected reference as encoded.
        reference: u32,
        /// The greatest allowed one-based reference.
        maximum: u32,
    },
    /// A term value is prohibited at this RDF position.
    Kind(Position),
    /// A caller's admission ceiling was exceeded.
    Limit {
        /// Resource whose ceiling was exceeded.
        dimension: Dimension,
        /// The demand including the rejected operation.
        used: usize,
        /// Caller-provided maximum.
        limit: usize,
    },
    /// A demand could not be represented by the transport or host.
    Overflow {
        /// The target or operation that cannot represent this demand.
        resource: &'static str,
        /// Exact demand before narrowing or arithmetic overflow.
        used: u128,
        /// Maximum representable value.
        limit: u128,
    },
    /// A SELECT wire row does not match the projected column count.
    RowWidth {
        /// The number of projected columns.
        expected: usize,
        /// The number of encoded cells.
        actual: usize,
    },
    /// A source completion variant does not have a representation in this version.
    UnsupportedCompletion(&'static str),
    /// The payload violates the selected result form's contract.
    ResultShape(&'static str),
    /// Extra bytes after a document's framed message.
    TrailingData,
}

impl<View> Error<View> {
    pub(crate) const fn overflow(resource: &'static str, used: u128, limit: u128) -> Self {
        Self::Overflow {
            resource,
            used,
            limit,
        }
    }
}

pub(crate) fn product<E>(lhs: usize, rhs: usize) -> Result<usize, Error<E>> {
    lhs.checked_mul(rhs).ok_or_else(|| {
        Error::overflow(
            "count-product",
            lhs as u128 * rhs as u128,
            usize::MAX as u128,
        )
    })
}

impl<View: StructuredError> StructuredError for Error<View> {
    thin_rust_error::error_visit! {
        Transport(cause) => "rdf-capnp-transport" {
            "kind" => Code(transport_code(cause.kind)),
            "extra" => Message(cause.extra()),
            "detail_ids" => List(cause.get_details().iter().map(|d| {
                ErrorValue::Unsigned(u128::from(d.id))
            })),
            "detail_data" => List(cause.get_details().iter().map(|d| ErrorValue::Bytes(&d.data))),
            "discriminant" => Value(match cause.kind {
                ErrorKind::EnumValueOrUnionDiscriminantNotPresent(n) => {
                    ErrorValue::Unsigned(u128::from(n.0))
                }
                _ => ErrorValue::Absent,
            }),
            "segment_count" => Value(match cause.kind {
                ErrorKind::InvalidNumberOfSegments(n) => ErrorValue::Unsigned(n as u128),
                _ => ErrorValue::Absent,
            }),
            "segment_id" => Value(match cause.kind {
                ErrorKind::InvalidSegmentId(n) => ErrorValue::Unsigned(u128::from(n)),
                _ => ErrorValue::Absent,
            }),
            "claimed_words" => Value(match cause.kind {
                ErrorKind::MessageEndsPrematurely(n, _) | ErrorKind::MessageTooLarge(n) => {
                    ErrorValue::Unsigned(n as u128)
                }
                _ => ErrorValue::Absent,
            }),
            "available_words" => Value(match cause.kind {
                ErrorKind::MessageEndsPrematurely(_, n) => ErrorValue::Unsigned(n as u128),
                _ => ErrorValue::Absent,
            }),
            "valid_up_to" => Value(match cause.kind {
                ErrorKind::TextContainsNonUtf8Data(e) => ErrorValue::ByteCount(e.valid_up_to() as u128),
                _ => ErrorValue::Absent,
            }),
            "error_length" => Value(match cause.kind {
                ErrorKind::TextContainsNonUtf8Data(e) => e.error_len().map_or(
                    ErrorValue::Absent,
                    |length| ErrorValue::ByteCount(length as u128),
                ),
                _ => ErrorValue::Absent,
            }),
        },
        UnknownArm(cause) => "rdf-capnp-unknown-arm" {
            "discriminant" => Unsigned(u128::from(cause.0)),
        },
        Utf8(cause) => "rdf-capnp-utf8" {
            "valid_up_to" => ByteCount(cause.valid_up_to() as u128),
            "error_length" => Value(cause.error_len().map_or(
                ErrorValue::Absent,
                |length| ErrorValue::ByteCount(length as u128),
            )),
        },
        Validation(cause) => "rdf-capnp-validation" { "cause" => Cause(cause) },
        Storage(cause) => "rdf-capnp-storage" { "cause" => Cause(cause) },
        View(cause) => "rdf-capnp-view" { "cause" => Cause(cause) },
        Version(version) => "rdf-capnp-version" { "version" => Unsigned(u128::from(*version)) },
        Missing(field) => "rdf-capnp-missing" { "field" => Text(field) },
        Reference { position, reference, maximum } => "rdf-capnp-reference" {
            "position" => Code(position.code()),
            "reference" => Unsigned(u128::from(*reference)),
            "maximum" => Unsigned(u128::from(*maximum)),
        },
        Kind(position) => "rdf-capnp-kind" { "position" => Code(position.code()) },
        Limit { dimension, used, limit } => "rdf-capnp-limit" {
            "dimension" => Code(dimension.code()),
            "used" => Unsigned(*used as u128),
            "limit" => Unsigned(*limit as u128),
        },
        Overflow { resource, used, limit } => "rdf-capnp-overflow" {
            "resource" => Code(resource),
            "used" => Unsigned(*used),
            "limit" => Unsigned(*limit),
        },
        RowWidth { expected, actual } => "rdf-capnp-row-width" {
            "expected" => Unsigned(*expected as u128),
            "actual" => Unsigned(*actual as u128),
        },
        UnsupportedCompletion(kind) => "rdf-capnp-unsupported-completion" { "kind" => Code(kind) },
        ResultShape(reason) => "rdf-capnp-result-shape" { "reason" => Code(reason) },
        TrailingData => "rdf-capnp-trailing-data" {},
    }
}

impl<View: fmt::Display> fmt::Display for Error<View> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => write!(out, "Cap’n Proto transport failed: {error}"),
            Self::UnknownArm(error) => write!(
                out,
                "Cap’n Proto discriminant {} is not in the schema",
                error.0
            ),
            Self::Utf8(error) => write!(out, "invalid UTF-8 in Cap’n Proto text: {error}"),
            Self::Validation(error) => write!(out, "RDF validation failed: {error}"),
            Self::Storage(error) => write!(out, "RDF transport storage failed: {error}"),
            Self::View(error) => write!(out, "RDF view read failed: {error}"),
            Self::Version(version) => write!(out, "unsupported RDF message version {version}"),
            Self::Missing(field) => write!(out, "missing RDF message field {field}"),
            Self::Reference {
                position,
                reference,
                maximum,
            } => {
                write!(
                    out,
                    "RDF {position:?} reference {reference} is outside 1 through {maximum}"
                )
            }
            Self::Kind(position) => write!(out, "invalid RDF term kind in {position:?}"),
            Self::Limit {
                dimension,
                used,
                limit,
            } => {
                write!(
                    out,
                    "RDF transport {dimension:?} demand {used} exceeds {limit}"
                )
            }
            Self::Overflow {
                resource,
                used,
                limit,
            } => write!(
                out,
                "RDF transport {resource} demand {used} exceeds {limit}"
            ),
            Self::RowWidth { expected, actual } => {
                write!(out, "result row has {actual} cells for {expected} columns")
            }
            Self::UnsupportedCompletion(kind) => {
                write!(out, "result completion cannot represent this {kind}")
            }
            Self::ResultShape(reason) => write!(out, "invalid result page: {reason}"),
            Self::TrailingData => out.write_str("bytes remain after the RDF message"),
        }
    }
}

impl<View: std::error::Error + 'static> std::error::Error for Error<View> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error),
            Self::UnknownArm(error) => Some(error),
            Self::Utf8(error) => Some(error),
            Self::Validation(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::View(error) => Some(error),
            _ => None,
        }
    }
}

thin_rust_error::variant_from!(impl<View> Error<View> {
    Transport(capnp::Error),
    UnknownArm(capnp::NotInSchema),
    Utf8(Utf8Error),
    Storage(StorageError),
    Validation(RdfDiagnostic),
});

impl<View> From<NativeBuildError> for Error<View> {
    fn from(error: NativeBuildError) -> Self {
        match error {
            NativeBuildError::Storage(cause) => Self::Storage(cause),
            NativeBuildError::Diagnostic(cause) => Self::Validation(cause),
        }
    }
}
