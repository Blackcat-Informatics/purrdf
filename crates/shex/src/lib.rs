// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `purrdf-shex` — the native **ShEx 2.1** engine for PurRDF: the schema
//! layer and the shape-map validator.
//!
//! A pure-Rust, wasm-clean leaf crate implementing the Shape Expressions
//! language, 2.1 (<https://shex.io/shex-semantics/>):
//!
//! * [`parse_shexc`] — a hand-rolled lexer + recursive-descent parser for the
//!   compact syntax (spec §6): directives, `start`, shape declarations, the
//!   `AND`/`OR`/`NOT` algebra, node constraints and facets, value sets with
//!   stems/ranges/exclusions, triple expressions with every cardinality form,
//!   `$`/`&` labels and inclusions, `^` inverse, annotations and semantic
//!   actions, with relative-IRI resolution against `BASE` via `purrdf-iri`.
//! * [`parse_shexj`] / [`to_shexj`] — the ShExJ JSON wire format (spec
//!   Appendix A), byte-compatible with the `shexTest` ground-truth corpus.
//! * [`check_structure`] — the spec §5.7 structural requirements (dangling
//!   references, label collisions, reference-only cycles, the negation
//!   requirement), what the `negativeStructure` suite exercises.
//! * [`validate()`] — the shape-map validator (spec §5.2–§5.5): fixed
//!   `(node, shape)` associations checked over a frozen
//!   `purrdf_core::RdfDataset` in interned `TermId` space, with node
//!   constraints, `EXTRA`/`CLOSED` triple-expression matching, and
//!   typing-based recursion; gated against the shexTest `validation/`
//!   manifest by `tests/validation_conformance.rs`.
//!
//! # RDF 1.2 beyond ShEx 2.1
//!
//! ShEx 2.1 predates RDF 1.2, but PurRDF treats RDF 1.2 as first class, so the
//! validator and the shape-map resolver both read the **statement layer** —
//! reifier bindings and statement annotations — which the frozen IR keeps in
//! side-tables outside the quad table. A focus node that is a reifier has a
//! real neighbourhood (`rdf:reifies` to the triple term, plus one arc per
//! statement annotation), inverse arcs reach it, and shape-map selectors over
//! an annotation predicate or over `rdf:reifies` select through it. Ordinary
//! subjects are unaffected: both side-tables key on the reifier.
//!
//! Note the word collision: those are RDF 1.2 *statement* annotations. A ShEx
//! *schema* annotation ([`Annotation`], the `// predicate object` syntax) is
//! schema metadata and has nothing to do with them.
//!
//! # Hard-fail
//!
//! Per the repo `no-optionality` doctrine, every malformed schema is a typed
//! [`ShexError`] / [`StructureError`]; there is no lenient mode and no panic
//! on any input (parsers are fuzz-safe and depth-bounded). Parsing also admits
//! the caller's physical stack margin at document and recursive-expression
//! boundaries; exhaustion returns [`ShexError::StackMargin`] rather than a
//! partial schema or a syntax verdict.
//!
//! # Conformance
//!
//! `tests/syntax_conformance.rs` runs the vendored shexTest v2.1.0 corpus
//! (`vectors/shexTest`): every `negativeSyntax/` document must fail
//! [`parse_shexc`], every `negativeStructure/` document must parse and fail
//! [`check_structure`], and every `schemas/` pair must parse in both
//! syntaxes; `tests/shexj_roundtrip.rs` proves `parse_shexj → to_shexj →
//! parse_shexj` is the identity on the corpus;
//! `tests/validation_conformance.rs` runs the full `validation/` manifest
//! (with an exact-count trait skip list and xfail ledger).
//!
//! # Examples
//!
//! Parse a ShExC schema and validate a node against a small Turtle graph
//! (Turtle parsing via `purrdf-rdf`; any source of a frozen
//! `purrdf_core::RdfDataset` works):
//!
//! ```
//! use purrdf_rdf::parse_dataset;
//! use purrdf_shex::{ValidationOptions, parse_shexc, validate_shape_map};
//!
//! let schema = parse_shexc(
//!     "<http://example.org/UserShape> { <http://example.org/name> LITERAL }",
//!     None,
//! )
//! .expect("a well-formed schema parses");
//!
//! let data = parse_dataset(
//!     b"<http://example.org/alice> <http://example.org/name> \"Alice\" .",
//!     "text/turtle",
//!     None,
//! )
//! .expect("a well-formed graph parses");
//!
//! let result = validate_shape_map(
//!     &schema,
//!     &data,
//!     "<http://example.org/alice>@<http://example.org/UserShape>",
//!     None,
//!     &ValidationOptions::default(),
//! )
//! .expect("a well-formed shape map parses");
//! assert!(result.all_conformant());
//! ```
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/shex.html>
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg"
)]
#![doc(
    html_favicon_url = "https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg"
)]
#![forbid(unsafe_code)]

pub mod ast;
pub mod error;
mod exact;
pub mod imports;
pub mod lexer;
pub mod parser;
pub mod semact;
pub mod shapemap;
pub mod shexc;
pub mod shexj;
pub mod structure;
pub mod validate;

/// The RDF 1.2 statement-layer arc source shared by the validator and the
/// shape-map resolver (private: a consumer-local seam, not public API).
mod statement;

pub use ast::{
    Annotation, IriExclusion, LanguageExclusion, LiteralExclusion, NodeConstraint, NodeKind,
    NumericLiteral, ObjectLiteral, ObjectValue, Schema, SemAct, Shape, ShapeDecl, ShapeExpr,
    ShapeLabel, StemValue, TripleConstraint, TripleExpr, TripleExprGroup, ValueSetValue,
};
pub use error::{
    AdmittedNumericFacet, FacetKind, FacetReason, GrammarExpectation, GrammarReason, JsonContext,
    JsonExpectation, JsonMember, JsonMemberReason, JsonOffered, JsonType, LanguageMember,
    LexicalContext, LexicalReason, MapExpectation, NumericFacetOperand, RepeatOperation, Result,
    SHEXJ_LANGUAGE_POLICY, SHEXJ_LANGUAGE_PROFILE, ShapeMapContext, ShapeMapLanguageRefusal,
    ShapeMapPosition, ShapeMapReason, ShexError, UnsignedFacetOperand, ValidationError,
};
pub use exact::{
    ExactSchema, validate_exact, validate_exact_with_xpath, validate_shape_map_exact,
    validate_shape_map_exact_with_xpath,
};
pub use imports::{ImportResolver, resolve_imports};
pub use parser::parse_shexc;
pub use semact::{SemActContext, SemActExtension, SemActRegistry, TEST_EXTENSION};
pub use shapemap::{
    NodeSelector, ShapeAssociation, ShapeMap, parse_shape_map, resolve_shape_map,
    validate_shape_map, validate_shape_map_with_xpath,
};
pub use shexc::to_shexc;
pub use shexj::{parse_shexj, to_shexj};
pub use structure::{StructureError, check_structure};
pub use validate::{
    ConformanceStatus, ExternalResolver, MatcherLimits, ResultEntry, ResultShapeMap, ShapeSelector,
    ValidationOptions, XPathValidator, validate, validate_with, validate_with_xpath,
};
