// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Original native data at the strict FnO read boundary.

use super::{FnoRejectedCatalog, TermValue};
use crate::{ListError, QuadValues, TermLookupError};

/// The required shape of one FnO field.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FnoFieldKind {
    /// A required scalar has exactly one distinct object.
    ExactlyOne,
    /// An optional scalar has at most one distinct object.
    AtMostOne,
    /// An absolute IRI term.
    Iri,
    /// A native blank node, including its document scope.
    Blank,
    /// A literal with all its original facets.
    Literal,
    /// A plain `xsd:string` without language or direction.
    PlainString,
    /// The writer's canonical `xsd:boolean` spelling, `true` or `false`.
    Boolean,
    /// The subject has the structural type required by its referencing role.
    Role {
        /// Original required class IRI.
        class: String,
    },
}

impl thin_rust_error::StructuredError for FnoFieldKind {
    thin_rust_error::error_visit! {
        ExactlyOne => "fno-field-exactly-one" {},
        AtMostOne => "fno-field-at-most-one" {},
        Iri => "fno-field-iri" {},
        Blank => "fno-field-blank" {},
        Literal => "fno-field-literal" {},
        PlainString => "fno-field-plain-string" {},
        Boolean => "fno-field-boolean" {},
        Role { class } => "fno-field-role" { "class" => Identifier(class) },
    }
}

/// A statement cannot be reproduced by the FnO writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FnoStructureKind {
    /// Content in a named graph.
    NamedGraph,
    /// An RDF 1.2 reifier declaration.
    Reifier,
    /// An RDF 1.2 annotation row.
    Annotation,
    /// A predicate, type or disconnected record outside the admitted model.
    Unclaimed,
    /// A list cell is an IRI or another nonblank term.
    NonblankCell,
    /// Two lists share a cell, or a list cell is also a modeled record.
    SharedCell,
}

impl thin_rust_error::StructuredError for FnoStructureKind {
    thin_rust_error::error_visit! {
        NamedGraph => "fno-structure-named-graph" {},
        Reifier => "fno-structure-reifier" {},
        Annotation => "fno-structure-annotation" {},
        Unclaimed => "fno-structure-unclaimed" {},
        NonblankCell => "fno-structure-nonblank-cell" {},
        SharedCell => "fno-structure-shared-cell" {},
    }
}

/// An independently owned provider failure needs no new reporting allocation.
/// Native source and term-lookup context and the original provider value survive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FnoReadSourceError<E = core::convert::Infallible> {
    /// Original failure while acquiring source rows or observing readiness.
    Source(E),
    /// Original native term resolver failure and its unchanged provider cause.
    Term(TermLookupError<E>),
}
impl<E: thin_rust_error::StructuredError> thin_rust_error::StructuredError
    for FnoReadSourceError<E>
{
    thin_rust_error::error_visit! {
        Source(cause)=>"fno-read-source" {"cause"=>Cause(cause)},
        Term(cause)=>"fno-read-term" {"cause"=>Cause(cause)},
    }
}
impl<E: core::fmt::Display> core::fmt::Display for FnoReadSourceError<E> {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Source(cause) => write!(out, "FnO source read: {cause}"),
            Self::Term(cause) => write!(out, "FnO term read: {cause}"),
        }
    }
}
impl<E: std::error::Error + 'static> std::error::Error for FnoReadSourceError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(cause) => Some(cause),
            Self::Term(cause) => Some(cause),
        }
    }
}

/// Complete native reader outcome: owned semantic operands, physical refusal,
/// or an independently owned original provider failure requiring no allocation.
pub type FnoReadFailure<E = core::convert::Infallible> = super::FnoConstructionFailure<
    purrdf_lex::allocation::SharedOwned<FnoReadError>,
    FnoReadSourceError<E>,
>;

/// Owned semantic operands of a strict read that published no partial catalog.
/// Provider failures are carried separately by [`FnoReadSourceError`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FnoReadError {
    /// The explicit ontology selector has no unique document.
    Document {
        /// Original caller selector.
        ontology_iri: String,
        /// Every candidate document in canonical native term order.
        candidates: Vec<TermValue>,
    },
    /// A field has the wrong cardinality, value kind or structural role.
    Field {
        /// Original subject.
        subject: TermValue,
        /// Original field predicate.
        predicate: String,
        /// Original distinct objects in canonical native term order.
        objects: Vec<TermValue>,
        /// The violated field obligation.
        expected: FnoFieldKind,
    },
    /// The shared strict list walker refused a chain.
    List {
        /// Original subject of the list-valued property.
        subject: TermValue,
        /// Original list-valued predicate.
        predicate: String,
        /// Original strict fault, node and ordered member prefix.
        cause: ListError<TermValue>,
    },
    /// A well-formed `fno:returns` list does not contain exactly one output.
    Returns {
        /// Original function subject.
        subject: TermValue,
        /// Original list-valued predicate.
        predicate: String,
        /// Original object of the list-valued property.
        head: TermValue,
        /// Original members in list order.
        members: Vec<TermValue>,
    },
    /// A complete original row cannot be represented by the writer.
    Statement {
        /// Original subject, predicate, object and graph.
        row: QuadValues,
        /// The structural boundary that refused it.
        reason: FnoStructureKind,
    },
    /// Even an empty named graph would be lost on emission.
    Graph {
        /// Original graph identity.
        graph: TermValue,
    },
    /// The shared catalog admission path refused reconstructed fields.
    Admission(FnoRejectedCatalog),
}

impl thin_rust_error::StructuredError for FnoReadError {
    thin_rust_error::error_visit! {
        Document { ontology_iri, candidates } => "fno-read-document" {
            "ontology_iri" => Identifier(ontology_iri),
            "candidates" => List(candidates.iter().map(|value| thin_rust_error::ErrorValue::Record(value))),
        },
        Field { subject, predicate, objects, expected } => "fno-read-field" {
            "subject" => Record(subject), "predicate" => Identifier(predicate),
            "objects" => List(objects.iter().map(|value| thin_rust_error::ErrorValue::Record(value))),
            "expected" => Record(expected),
        },
        List { subject, predicate, cause } => "fno-read-list" {
            "subject" => Record(subject), "predicate" => Identifier(predicate), "cause" => Cause(cause),
        },
        Returns { subject, predicate, head, members } => "fno-read-returns" {
            "subject" => Record(subject), "predicate" => Identifier(predicate), "head" => Record(head),
            "members" => List(members.iter().map(|value| thin_rust_error::ErrorValue::Record(value))),
        },
        Statement { row, reason } => "fno-read-statement" {
            "row" => Record(row), "reason" => Record(reason),
        },
        Graph { graph } => "fno-read-graph" { "graph" => Record(graph) },
        Admission(cause) => "fno-read-admission" { "cause" => Cause(cause) },
    }
}

impl std::fmt::Display for FnoReadError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Document {
                ontology_iri,
                candidates,
            } => write!(
                out,
                "FnO ontology {ontology_iri:?} requires one document, found {}",
                candidates.len()
            ),
            Self::Field {
                subject,
                predicate,
                expected,
                ..
            } => write!(out, "FnO {subject:?} {predicate} requires {expected:?}"),
            Self::List {
                subject,
                predicate,
                cause,
            } => write!(out, "FnO {subject:?} {predicate}: {cause}"),
            Self::Returns {
                subject,
                predicate,
                members,
                ..
            } => write!(
                out,
                "FnO {subject:?} {predicate} requires one output, found {}",
                members.len()
            ),
            Self::Statement { row, reason } => write!(out, "FnO unsupported {reason:?}: {row:?}"),
            Self::Graph { graph } => write!(out, "FnO cannot preserve named graph {graph:?}"),
            Self::Admission(cause) => std::fmt::Display::fmt(cause, out),
        }
    }
}

impl std::error::Error for FnoReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::List { cause, .. } => Some(cause),
            Self::Admission(cause) => Some(cause),
            _ => None,
        }
    }
}
