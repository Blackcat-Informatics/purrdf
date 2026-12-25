// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Registered losses of the semantic exports of a logical unit.
//!
//! A logical unit is a set of source documents held with their RDF 1.2 reading. Its
//! exports to a record format (`csv`, `json`) and to an RDF 1.2 syntax leave out what
//! the target cannot hold. Each constant is the `(code, note)` pair of one such loss, as
//! the registry lists it for the source `unit`: the record targets register all of them,
//! the RDF targets register [`ASSET`] alone.

/// The source bytes and the asset membership of the unit are absent.
pub const ASSET: (&str, &str) = (
    "source-cover-omitted",
    "Source bytes and asset membership are absent from the projection.",
);
/// A cell does not tell an IRI, a blank node and a literal apart.
pub const TERM: (&str, &str) = (
    "rdf-term-spelling",
    "Readable cells cannot distinguish all RDF term kinds.",
);
/// A literal is written without its datatype.
pub const DATATYPE: (&str, &str) = ("rdf-datatype-omitted", "A literal loses its datatype.");
/// A literal is written without its language tag.
pub const LANGUAGE: (&str, &str) = ("rdf-language-omitted", "A literal loses its language tag.");
/// A literal is written without its base direction.
pub const DIRECTION: (&str, &str) = (
    "rdf-direction-omitted",
    "A literal loses its base direction.",
);
/// A named graph without an assertion has no record.
pub const EMPTY: (&str, &str) = (
    "rdf-empty-graph-omitted",
    "No assertion represents this named graph.",
);
/// A triple term is written as text.
pub const TRIPLE: (&str, &str) = ("rdf-triple-display", "A triple term becomes display text.");
/// An assertion no selected field carries is left out.
pub const UNMAPPED: (&str, &str) = (
    "unmapped-assertion",
    "No selected field carries this assertion.",
);
/// A record does not name its subject or its graph.
pub const IDENTITY: (&str, &str) = (
    "record-identity-omitted",
    "The record omits its subject and graph identity.",
);
/// An absent value and an empty string are written alike.
pub const MISSING: (&str, &str) = (
    "missing-field-empty",
    "An absent value becomes an empty string.",
);
/// The types and the nullability of the fields are absent.
pub const SCHEMA: (&str, &str) = (
    "record-schema-omitted",
    "Field types and nullability are absent from the record projection.",
);
/// A null cell and an empty string are written alike.
pub const NULL: (&str, &str) = ("null-cell-empty", "A null cell becomes an empty string.");
/// A list is written as one cell, without its item boundaries.
pub const LIST: (&str, &str) = (
    "list-cell-joined",
    "A list becomes comma-separated display text.",
);

/// Every loss of a record export, in registry order.
pub(super) const EXPORT: &[(&str, &str)] = &[
    ASSET, TERM, DATATYPE, LANGUAGE, DIRECTION, EMPTY, TRIPLE, UNMAPPED, IDENTITY, MISSING, SCHEMA,
    NULL, LIST,
];
