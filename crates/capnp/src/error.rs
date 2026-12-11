// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{convert::Infallible, fmt, str::Utf8Error};

use purrdf_core::RdfDiagnostic;
use purrdf_core::ir::NativeBuildError;
use purrdf_hash::error::StructuredError;
use purrdf_lex::allocation::StorageError;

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
    Overflow,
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

impl<View: StructuredError> StructuredError for Error<View> {
    purrdf_hash::error_visit! {
        Transport(_cause) => "rdf-capnp-transport" {},
        UnknownArm(cause) => "rdf-capnp-unknown-arm" {
            "discriminant" => Unsigned(u128::from(cause.0)),
        },
        Utf8(cause) => "rdf-capnp-utf8" {
            "valid_up_to" => ByteCount(cause.valid_up_to() as u128),
            "error_length" => Value(cause.error_len().map_or(
                purrdf_hash::error::ErrorValue::Absent,
                |length| purrdf_hash::error::ErrorValue::ByteCount(length as u128),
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
        Overflow => "rdf-capnp-overflow" {},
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
            Self::Overflow => out.write_str("RDF transport demand exceeds a representable size"),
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

purrdf_lex::variant_from!(impl<View> Error<View> {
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
