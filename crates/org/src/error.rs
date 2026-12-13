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

impl ProfileFault {
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::NamespaceLength => "namespace-length",
            Self::NamespaceSuffix => "namespace-suffix",
            Self::TaskCount => "task-count",
            Self::ZeroLimit(_) => "zero-limit",
            Self::TaskEmpty(_) => "task-empty",
            Self::TaskLength(_) => "task-length",
            Self::TaskWhitespace(_) => "task-whitespace",
            Self::TaskDuplicate(_) => "task-duplicate",
        }
    }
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

impl IdentityFault {
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Missing => "missing",
            Self::Unowned => "unowned",
            Self::Repeated => "repeated",
        }
    }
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
    /// The edit changes or removes the authored ID of a surviving heading.
    IdentityChanged,
    /// The edit makes an authored ID appear on more than one property.
    RepeatedId,
    /// An untouched line or detail reparses with a different kind, parent or
    /// spelling, or the line sequence differs from the expected one.
    Restructured,
    /// A replaced or inserted line or detail reparses with a different kind,
    /// parent or spelling than the edit states.
    Misparsed,
}

impl EditFault {
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::UnknownOccurrence => "unknown-occurrence",
            Self::WrongKind(..) => "wrong-kind",
            Self::LineMismatch => "line-mismatch",
            Self::Protected(_) => "protected",
            Self::LineBreak => "line-break",
            Self::Overlap => "overlap",
            Self::Unordered => "unordered",
            Self::IdentityChanged => "identity-changed",
            Self::RepeatedId => "repeated-id",
            Self::Restructured => "restructured",
            Self::Misparsed => "misparsed",
        }
    }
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

impl GraphFault {
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::NamedGraph => "named-graph",
            Self::Reifier => "reifier",
            Self::Annotation => "annotation",
            Self::MissingTerm => "missing-term",
            Self::MissingField(_) => "missing-field",
            Self::ConflictingField(_) => "conflicting-field",
            Self::FieldType(_) => "field-type",
            Self::NoncanonicalInteger(_) => "noncanonical-integer",
            Self::SourceNotIri => "source-not-iri",
            Self::ProfileMismatch => "profile-mismatch",
            Self::InvalidDigest => "invalid-digest",
            Self::ExcessCover => "excess-cover",
            Self::IncompleteCover => "incomplete-cover",
            Self::RevisionMismatch => "revision-mismatch",
            Self::StatementCount => "statement-count",
            Self::MissingReparsedTerm => "missing-reparsed-term",
            Self::InconsistentStatement => "inconsistent-statement",
            Self::LineTypeNotIri => "line-type-not-iri",
            Self::LineBreakInValue => "line-break-in-value",
            Self::DraftStatements => "draft-statements",
            Self::NoncontiguousOrdinals => "noncontiguous-ordinals",
            Self::RenderedTypeChanged => "rendered-type-changed",
        }
    }
}
