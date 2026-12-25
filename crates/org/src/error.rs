// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::Kind;

/// Reason a [`Profile`](super::Profile) was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProfileFault {
    /// The namespace exceeds 2048 bytes.
    NamespaceLength,
    /// The namespace does not end in a slash or a hash.
    NamespaceSuffix,
    /// More than 256 task words.
    TaskCount,
    /// A limit of zero; the name of the limit.
    ZeroLimit(&'static str),
    /// The task word at this position is empty.
    TaskEmpty(usize),
    /// The task word at this position exceeds 128 bytes.
    TaskLength(usize),
    /// The task word at this position contains a space, tab or line ending.
    TaskWhitespace(usize),
    /// The task word at this position repeats an earlier word.
    TaskDuplicate(usize),
}

/// Reason an authored ID does not identify one heading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum IdentityFault {
    /// The requested ID is empty.
    Empty,
    /// No property carries the ID.
    Missing,
    /// The one property sits in the zeroth section, not under a heading.
    Unowned,
    /// More than one property carries the ID.
    Repeated,
}

/// Reason a typed edit was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EditFault {
    /// The occurrence ordinal is past the end of the revision.
    UnknownOccurrence,
    /// The occurrence is not of the stated kind; the stated and the found kind.
    WrongKind(Kind, Kind),
    /// The occurrence is a line where only a detail applies, or a detail where
    /// only a line applies.
    LineMismatch,
    /// The field is protected, or a heading replacement changes the level: an
    /// ID, a heading level or a property key.
    Protected(Kind),
    /// A replacement or line contains a carriage return or line feed.
    LineBreak,
    /// The edit starts inside the range of an earlier edit.
    Overlap,
    /// The edit starts before an earlier edit.
    Unordered,
    /// The edit changes or removes the authored ID of a surviving heading or
    /// of the zeroth-section drawer, which names the document.
    IdentityChanged,
    /// The edit makes an authored ID appear on more than one property.
    RepeatedId,
    /// The edit leaves a heading with more than one authored ID.
    MultipleIds,
    /// An untouched line or detail reparses with a different kind, parent or
    /// spelling, or the line sequence differs from the expected one.
    Restructured,
    /// A replaced or inserted line or detail reparses with a different kind,
    /// parent or spelling than the edit states.
    Misparsed,
}

/// Reason a carrier graph or authored draft was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum GraphFault {
    /// The dataset has a named graph or a statement outside the default graph.
    NamedGraph,
    /// The dataset has a reifier statement.
    Reifier,
    /// The dataset has an annotation statement.
    Annotation,
    /// A required IRI is absent from the dataset.
    MissingTerm,
    /// A required field is absent; the local name.
    MissingField(&'static str),
    /// A field has more than one value; the local name.
    ConflictingField(&'static str),
    /// A field is not a plain literal of its datatype; the local name.
    FieldType(&'static str),
    /// An integer is not in canonical spelling; the local name.
    NoncanonicalInteger(&'static str),
    /// The source is not an IRI.
    SourceNotIri,
    /// The recorded profile differs from the caller's.
    ProfileMismatch,
    /// The recorded digest is not hexadecimal of the right length.
    InvalidDigest,
    /// Line spellings total more than the recorded length.
    ExcessCover,
    /// Line spellings total less than the recorded length.
    IncompleteCover,
    /// The reconstructed text has a different revision.
    RevisionMismatch,
    /// The statement count differs from the regenerated projection.
    StatementCount,
    /// A regenerated term is absent from the graph.
    MissingReparsedTerm,
    /// A regenerated statement is absent from the graph.
    InconsistentStatement,
    /// A draft line type is not an IRI.
    LineTypeNotIri,
    /// A draft line value contains a carriage return or line feed.
    LineBreakInValue,
    /// The draft has statements beyond four per line.
    DraftStatements,
    /// The draft ordinals are not the integers from zero.
    NoncontiguousOrdinals,
    /// A rendered line parses as a different kind than its draft type.
    RenderedTypeChanged,
}

use std::fmt;
use thin_rust_error::StructuredError;

impl fmt::Display for ProfileFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NamespaceLength => f.write_str("namespace exceeds 2048 bytes"),
            Self::NamespaceSuffix => f.write_str("namespace does not end in a slash or a hash"),
            Self::TaskCount => f.write_str("more than 256 task words"),
            Self::ZeroLimit(name) => write!(f, "the {name} limit is zero"),
            Self::TaskEmpty(at) => write!(f, "task word {at} is empty"),
            Self::TaskLength(at) => write!(f, "task word {at} exceeds 128 bytes"),
            Self::TaskWhitespace(at) => write!(f, "task word {at} contains whitespace"),
            Self::TaskDuplicate(at) => write!(f, "task word {at} repeats an earlier word"),
        }
    }
}

impl StructuredError for ProfileFault {
    thin_rust_error::error_visit! {
        NamespaceLength => "namespace-length" {},
        NamespaceSuffix => "namespace-suffix" {},
        TaskCount => "task-count" {},
        ZeroLimit(name) => "zero-limit" { "limit" => Code(name) },
        TaskEmpty(at) => "task-empty" { "position" => Unsigned(*at as u128) },
        TaskLength(at) => "task-length" { "position" => Unsigned(*at as u128) },
        TaskWhitespace(at) => "task-whitespace" { "position" => Unsigned(*at as u128) },
        TaskDuplicate(at) => "task-duplicate" { "position" => Unsigned(*at as u128) },
    }
}

impl fmt::Display for IdentityFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "the ID is empty",
            Self::Missing => "no property carries the ID",
            Self::Repeated => "several properties carry the ID",
            Self::Unowned => "the ID is in the zeroth section, not under a heading",
        })
    }
}

impl StructuredError for IdentityFault {
    thin_rust_error::error_visit! {
        Empty => "empty" {},
        Missing => "missing" {},
        Repeated => "repeated" {},
        Unowned => "unowned" {},
    }
}

impl fmt::Display for EditFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownOccurrence => f.write_str("the occurrence does not exist"),
            Self::WrongKind(stated, found) => {
                write!(
                    f,
                    "stated kind {} but the occurrence is {}",
                    stated.name(),
                    found.name()
                )
            }
            Self::LineMismatch => {
                f.write_str("a line was given where a detail applies, or the reverse")
            }
            Self::Protected(kind) => write!(f, "{} is protected", kind.name()),
            Self::LineBreak => f.write_str("the value contains a line break"),
            Self::Overlap => f.write_str("the edit overlaps an earlier edit"),
            Self::Unordered => f.write_str("the edit precedes an earlier edit"),
            Self::IdentityChanged => f.write_str("the edit changes or removes an authored ID"),
            Self::RepeatedId => f.write_str("the edit repeats an authored ID"),
            Self::MultipleIds => f.write_str("the edit gives a heading more than one ID"),
            Self::Restructured => f.write_str("the edit changes untouched syntax"),
            Self::Misparsed => f.write_str("the edited syntax parses differently than stated"),
        }
    }
}

impl StructuredError for EditFault {
    thin_rust_error::error_visit! {
        UnknownOccurrence => "unknown-occurrence" {},
        WrongKind(stated, found) => "wrong-kind" {
            "stated" => Code(stated.name()),
            "found" => Code(found.name()),
        },
        LineMismatch => "line-mismatch" {},
        Protected(kind) => "protected" { "kind" => Code(kind.name()) },
        LineBreak => "line-break" {},
        Overlap => "overlap" {},
        Unordered => "unordered" {},
        IdentityChanged => "identity-changed" {},
        RepeatedId => "repeated-id" {},
        MultipleIds => "multiple-ids" {},
        Restructured => "restructured" {},
        Misparsed => "misparsed" {},
    }
}

impl fmt::Display for GraphFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NamedGraph => f.write_str("a statement is outside the default graph"),
            Self::Reifier => f.write_str("the graph has a reifier"),
            Self::Annotation => f.write_str("the graph has an annotation"),
            Self::MissingTerm => f.write_str("a required IRI is absent"),
            Self::MissingField(name) => write!(f, "field {name} is absent"),
            Self::ConflictingField(name) => write!(f, "field {name} has several values"),
            Self::FieldType(name) => write!(f, "field {name} has the wrong literal type"),
            Self::NoncanonicalInteger(name) => write!(f, "field {name} is not a canonical integer"),
            Self::SourceNotIri => f.write_str("the source is not an IRI"),
            Self::ProfileMismatch => f.write_str("the recorded profile differs"),
            Self::InvalidDigest => f.write_str("the recorded digest is invalid"),
            Self::ExcessCover => f.write_str("the lines exceed the recorded length"),
            Self::IncompleteCover => f.write_str("the lines fall short of the recorded length"),
            Self::RevisionMismatch => f.write_str("the text has a different revision"),
            Self::StatementCount => f.write_str("the statement count differs"),
            Self::MissingReparsedTerm => f.write_str("a regenerated term is absent"),
            Self::InconsistentStatement => f.write_str("a regenerated statement is absent"),
            Self::LineTypeNotIri => f.write_str("a draft line type is not an IRI"),
            Self::LineBreakInValue => f.write_str("a draft value contains a line break"),
            Self::DraftStatements => f.write_str("the draft has extra statements"),
            Self::NoncontiguousOrdinals => f.write_str("the draft ordinals are not contiguous"),
            Self::RenderedTypeChanged => f.write_str("a rendered line parses as another kind"),
        }
    }
}

impl StructuredError for GraphFault {
    thin_rust_error::error_visit! {
        NamedGraph => "named-graph" {},
        Reifier => "reifier" {},
        Annotation => "annotation" {},
        MissingTerm => "missing-term" {},
        MissingField(name) => "missing-field" { "field" => Code(name) },
        ConflictingField(name) => "conflicting-field" { "field" => Code(name) },
        FieldType(name) => "field-type" { "field" => Code(name) },
        NoncanonicalInteger(name) => "noncanonical-integer" { "field" => Code(name) },
        SourceNotIri => "source-not-iri" {},
        ProfileMismatch => "profile-mismatch" {},
        InvalidDigest => "invalid-digest" {},
        ExcessCover => "excess-cover" {},
        IncompleteCover => "incomplete-cover" {},
        RevisionMismatch => "revision-mismatch" {},
        StatementCount => "statement-count" {},
        MissingReparsedTerm => "missing-reparsed-term" {},
        InconsistentStatement => "inconsistent-statement" {},
        LineTypeNotIri => "line-type-not-iri" {},
        LineBreakInValue => "line-break-in-value" {},
        DraftStatements => "draft-statements" {},
        NoncontiguousOrdinals => "noncontiguous-ordinals" {},
        RenderedTypeChanged => "rendered-type-changed" {},
    }
}
