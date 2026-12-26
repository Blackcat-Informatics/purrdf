// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{collections::TryReserveError, error::Error, fmt};

use purrdf_core::{
    GraphSelector, TermValue, collections::ListErrorKind, dataset_view::TermLookupError,
    ir::NativeBuildError,
};
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use purrdf_model::ModelError;
use thin_rust_error::{ErrorValue, ErrorVisitor, StructuredError};

use super::{Cardinality, Field, copy_graph, text};

/// Original graph, subject and predicate of a failing declared field.
#[derive(Debug)]
pub struct FieldLocation {
    /// Exact graph selected by the caller.
    pub graph: GraphSelector,
    /// Original resource subject.
    pub subject: TermValue,
    /// Declared predicate IRI.
    pub predicate: String,
    /// Model field name.
    pub field: &'static str,
}

impl StructuredError for FieldLocation {
    thin_rust_error::error_visit! {
        @record self { graph, subject, predicate, field } => "rdf-resource-field" {
            "graph" => Cause(&self.graph), "subject" => Record(&self.subject),
            "predicate" => Identifier(&self.predicate), "field" => Text(self.field),
        }
    }
}

/// An error while crossing between a native term and a typed field value.
#[derive(Debug)]
#[non_exhaustive]
pub enum ValueError {
    /// The Rust value or native term does not match the declared representation.
    Representation,
    /// The target is in another graph or declared for another class.
    ReferenceIdentity,
    /// The literal would lose its original RDF lexical identity.
    LexicalIdentity,
    /// The native XSD parser refused this literal.
    Xsd(Option<purrdf_xsd::ErrorCode>),
    /// A signed literal outside the exact scalar range.
    Integer(purrdf_xsd::exact::ExactError),
    /// The neutral model mapping refused the literal payload.
    Model(ModelError),
    /// Original native storage admission or allocator refusal.
    Storage(StorageError),
    /// Original native allocation failure when copying a term.
    Allocation(TryReserveError),
}

thin_rust_error::variant_from!(ValueError { Storage(StorageError), Allocation(TryReserveError), Model(ModelError) });

impl fmt::Display for ValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Representation | Self::Integer(_) => {
                f.write_str("value does not match the declared RDF representation")
            }
            Self::ReferenceIdentity => {
                f.write_str("reference graph or class does not match the field")
            }
            Self::LexicalIdentity => {
                f.write_str("a noncanonical lexical term requires a native field")
            }
            Self::Xsd(Some(code)) => write!(f, "invalid XSD literal ({code})"),
            Self::Xsd(None) => f.write_str("invalid XSD literal"),
            Self::Model(error) => error.fmt(f),
            Self::Storage(error) => error.fmt(f),
            Self::Allocation(error) => error.fmt(f),
        }
    }
}

thin_rust_error::error_sources!(ValueError, Integer, Model, Storage, Allocation);

impl StructuredError for ValueError {
    thin_rust_error::error_visit! {
        Representation => "rdf-resource-value-representation" {},
        ReferenceIdentity => "rdf-resource-reference-identity" {},
        LexicalIdentity => "rdf-resource-lexical-identity" {},
        Xsd(code) => "rdf-resource-xsd" {
            "code" => Value(code.map_or(ErrorValue::Absent, |code| {
                ErrorValue::Code(code.qname())
            })),
        },
        Integer(cause) => "rdf-resource-integer" { "cause" => Cause(cause) },
        Model(cause) => "rdf-resource-model" { "cause" => Cause(cause) },
        Storage(cause) => "rdf-resource-value-storage" { "cause" => Cause(cause) },
        Allocation(cause) => "rdf-resource-value-allocation" { "cause" => Cause(cause) },
    }
}

/// Why a declared RDF property failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum FieldFault {
    /// The selected graph contains the wrong number of objects for a field.
    Cardinality {
        /// Required cardinality.
        expected: Cardinality,
        /// Number of visible ordinary objects.
        actual: usize,
    },
    /// The model used a field accessor with a different cardinality.
    Accessor,
    /// This model attempted to write a field twice or omitted its write.
    Binding,
    /// The original strict RDF list error kind.
    List(ListErrorKind),
    /// The list-cell factory returned an existing or invalid resource identity.
    ListCell,
    /// Written values do not match the retained native list spine.
    ListIdentity,
    /// The ordinary field or list spine changed after it was opened for editing.
    Conflict,
    /// The selected value was not representable.
    Value(ValueError),
}

impl fmt::Display for FieldFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cardinality { expected, actual } => write!(
                f,
                "expected {expected:?} cardinality, found {actual} objects"
            ),
            Self::Accessor => f.write_str("field accessor does not match the declared cardinality"),
            Self::Binding => f.write_str("a declared field must be bound exactly once"),
            Self::List(kind) => write!(f, "malformed RDF list: {kind:?}"),
            Self::ListCell => f.write_str("RDF list cell must be a fresh resource identity"),
            Self::ListIdentity => f.write_str("RDF list values do not match the retained spine"),
            Self::Conflict => f.write_str("the RDF field changed after it was opened"),
            Self::Value(error) => error.fmt(f),
        }
    }
}

thin_rust_error::error_sources!(FieldFault, Value);

impl StructuredError for FieldFault {
    thin_rust_error::error_visit! {
        Cardinality { expected, actual } => "rdf-resource-cardinality" {
            "expected" => Code(expected.code()), "actual" => Unsigned(*actual as u128),
        },
        Accessor => "rdf-resource-accessor" {},
        Binding => "rdf-resource-binding" {},
        List(kind) => "rdf-resource-list" { "cause" => Cause(kind) },
        ListCell => "rdf-resource-list-cell" {},
        ListIdentity => "rdf-resource-list-identity" {},
        Conflict => "rdf-resource-edit-conflict" {},
        Value(error) => "rdf-resource-field-value" { "cause" => Cause(error) },
    }
}

impl Cardinality {
    const fn code(self) -> &'static str {
        match self {
            Self::Scalar => "scalar",
            Self::Optional => "optional",
            Self::Set => "set",
            Self::List => "list",
        }
    }
}

/// A field refusal and the precise RDF coordinates it describes.
#[derive(Debug)]
pub struct FieldFailure {
    /// Graph, subject, predicate and field.
    pub location: FieldLocation,
    /// Original refusal.
    pub kind: FieldFault,
}

impl fmt::Display for FieldFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let at = &self.location;
        write!(
            f,
            "field {} ({}) of {:?} in {:?}: {}",
            at.field, at.predicate, at.subject, at.graph, self.kind
        )
    }
}

impl Error for FieldFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.kind)
    }
}

impl StructuredError for FieldFailure {
    thin_rust_error::error_visit! {
        @record self { location, kind } => "rdf-resource-field-failure" {
            "location" => Cause(&self.location), "cause" => Cause(&self.kind),
        }
    }
}

/// Schema, field or native construction error.
#[derive(Debug)]
#[non_exhaustive]
pub enum Fault {
    /// Invalid caller-supplied vocabulary, graph or mapping.
    Mapping(&'static str),
    /// The model requested a field not present in its mapping.
    UnknownField(&'static str),
    /// A refusal for a declared property.
    Field(Box<FieldFailure>),
    /// A supplied reification observation does not match the written assertions.
    AssertionStatus {
        /// Zero-based position in the supplied reification vector.
        binding: usize,
        /// Assertion status supplied with the binding.
        supplied: bool,
        /// Assertion status in the constructed graph.
        actual: bool,
    },
    /// Original native builder validation or storage failure.
    Build(NativeBuildError),
    /// Original native storage admission or allocator refusal.
    Storage(StorageError),
    /// Original native allocation failure when copying a term.
    Allocation(TryReserveError),
}

thin_rust_error::variant_from!(Fault { Build(NativeBuildError), Storage(StorageError), Allocation(TryReserveError) });

impl Fault {
    pub(super) fn field(
        subject: &TermValue,
        graph: &GraphSelector,
        field: &Field<'_>,
        kind: FieldFault,
    ) -> Self {
        let build = || -> Result<_, Self> {
            let location = FieldLocation {
                graph: copy_graph(graph)?,
                subject: subject.try_clone()?,
                predicate: text(field.predicate)?,
                field: field.name,
            };
            Ok(Self::Field(
                Memory::new(&mut Resident).boxed(FieldFailure { location, kind })?,
            ))
        };
        build().unwrap_or_else(|refusal| refusal)
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mapping(reason) => f.write_str(reason),
            Self::UnknownField(name) => write!(f, "undeclared RDF field {name}"),
            Self::Field(error) => error.fmt(f),
            Self::AssertionStatus {
                binding,
                supplied,
                actual,
            } => write!(
                f,
                "reification at index {binding} has asserted status {actual}, not {supplied}",
            ),
            Self::Build(error) => error.fmt(f),
            Self::Storage(error) => error.fmt(f),
            Self::Allocation(error) => error.fmt(f),
        }
    }
}

impl Error for Fault {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Field(error) => Some(error.as_ref()),
            Self::Build(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::Allocation(error) => Some(error),
            _ => None,
        }
    }
}

impl StructuredError for Fault {
    thin_rust_error::error_visit! {
        Mapping(reason) => "rdf-resource-mapping" { "reason" => Text(reason) },
        UnknownField(name) => "rdf-resource-unknown-field" { "field" => Text(name) },
        Field(cause) => "rdf-resource-field-refusal" { "cause" => Cause(cause.as_ref()) },
        AssertionStatus { binding, supplied, actual } => "rdf-resource-assertion-status" {
            "binding" => Unsigned(*binding as u128),
            "supplied" => Boolean(*supplied),
            "actual" => Boolean(*actual),
        },
        Build(cause) => "rdf-resource-build" { "cause" => Cause(cause) },
        Storage(cause) => "rdf-resource-storage" { "cause" => Cause(cause) },
        Allocation(cause) => "rdf-resource-allocation" { "cause" => Cause(cause) },
    }
}

/// Failure of a typed resource read, preserving the operational error type.
#[derive(Debug)]
#[non_exhaustive]
pub enum ReadError<E> {
    /// The backing dataset stopped an operation.
    Dataset(E),
    /// A term ID does not resolve to a well-formed native term in this view.
    ForeignTerm,
    /// A mapping or resource field refused the input.
    Resource(Fault),
}

impl<E> From<Fault> for ReadError<E> {
    fn from(error: Fault) -> Self {
        Self::Resource(error)
    }
}

impl<E> From<StorageError> for ReadError<E> {
    fn from(error: StorageError) -> Self {
        Fault::from(error).into()
    }
}

impl<E> From<TermLookupError<E>> for ReadError<E> {
    fn from(error: TermLookupError<E>) -> Self {
        match error {
            TermLookupError::Read(error) => Self::Dataset(error),
            TermLookupError::ForeignId => Self::ForeignTerm,
        }
    }
}

impl<E: fmt::Display> fmt::Display for ReadError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dataset(error) => error.fmt(f),
            Self::ForeignTerm => f.write_str("foreign term in an RDF resource read"),
            Self::Resource(error) => error.fmt(f),
        }
    }
}

impl<E: Error + 'static> Error for ReadError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Dataset(error) => Some(error),
            Self::Resource(error) => Some(error),
            Self::ForeignTerm => None,
        }
    }
}

impl<E> ReadError<E> {
    /// Inspect the resource error without requiring a structured backend.
    ///
    /// A backend cause is reported as opaque, not formatted. For structured
    /// backend errors, use [`StructuredError::visit`] to inspect the cause as
    /// well. The standard error source still gives access to the original cause.
    pub fn visit_outer<'error>(&'error self, visitor: &mut dyn ErrorVisitor<'error>) {
        self.visit_with_cause(visitor, |_| ErrorValue::Code("opaque"));
    }

    fn visit_with_cause<'error>(
        &'error self,
        visitor: &mut dyn ErrorVisitor<'error>,
        dataset_cause: impl FnOnce(&'error E) -> ErrorValue<'error>,
    ) {
        match self {
            Self::Dataset(cause) => {
                visitor.variant("rdf-resource-dataset");
                visitor.value(Some("cause"), dataset_cause(cause));
            }
            Self::ForeignTerm => visitor.variant("rdf-resource-foreign-term"),
            Self::Resource(cause) => {
                visitor.variant("rdf-resource-read");
                visitor.value(Some("cause"), ErrorValue::Cause(cause));
            }
        }
    }
}

impl<E: StructuredError> StructuredError for ReadError<E> {
    fn visit<'error>(&'error self, visitor: &mut dyn ErrorVisitor<'error>) {
        self.visit_with_cause(visitor, |cause| ErrorValue::Cause(cause));
    }
}
