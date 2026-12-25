// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! First-party RDF text → in-memory [`SerGraph`] front-end for the line / Turtle
//! family (N-Triples, N-Quads, Turtle, TriG).
//!
//! This module REPLACES the `purrdf-gts` `from_ntriples` / `from_nquads` /
//! `from_turtle` / `from_trig` text codecs (which delegated all RDF text parsing
//! to the EXTERNAL crate, FORBIDDEN here) with an in-repo parser that lowers
//! directly to the first-party in-memory [`SerGraph`] the purrdf-gts roundtrip used to
//! produce — WITHOUT the text→GTS-bytes→reader indirection.
//!
//! ## Byte-identity discipline
//!
//! The downstream fold ([`super::parse::dataset_from_ser_graph`]) re-interns its
//! [`RdfDatasetBuilder`] from `graph.reifiers` THEN `graph.quads`, in order, so the
//! frozen IR's term table is the first-seen interning order over those rows. To stay
//! BYTE-IDENTICAL to the prior purrdf-gts path this parser reproduces, exactly, the
//! `from_nquads` `build_gts` structure: terms in first-seen order, quads in statement
//! order, reifiers in encounter order, the `rdf:reifies` statement-layer shorthand, and
//! the self-reifier sentinel for inline quoted-triple TERMS. The prior purrdf-gts
//! `Writer` / `read` roundtrip was append-order-preserving (it did NOT sort
//! terms/quads/reifiers), so the in-memory graph the reader produced was already exactly
//! this structure — only the serialize / deserialize hop, and the `\uXXXX` UCHAR-in-IRI
//! gap, are removed.
//!
//! ## The UCHAR fix (W3C `test060`)
//!
//! The purrdf-gts N-Quads/Turtle IRIREF readers took the raw bytes between `<` and
//! `>` and REJECTED a backslash as a forbidden IRI character, so `\uXXXX` UCHAR
//! escapes inside an IRIREF (`<urn:ex:s:000:s⁰1>`) failed to parse. This
//! front-end decodes `\u`/`\U` UCHAR escapes inside IRIREFs (via the proven
//! sparql-algebra lexer, which decodes them in `IRIREF` position), so `test060`
//! now parses.

use std::borrow::Cow;

use super::acquisition::{NativeParseError, ParserContext, RunContext, TextError, resident_error};
use super::source_occurrence::{
    NativeSourceRow, SourceAssociationError, SourceOccurrence, SourceOccurrences, SourceOriginId,
    SourceOriginKind, SourceRole, SourceRule, SourceSemanticReference, SourceStatementOrigins,
    SourceTermOrigin,
};
use super::syntax::check_language_tag;
use purrdf_lex::allocation::OrderedTable;
use purrdf_lex::allocation::{Admission, Memory, Resident, StorageError};
use purrdf_lex::control::{ControlledError, Progress, Unmetered};
use purrdf_lex::walk::{Dismantle, DismantleTree, Nested, WorkList};

use purrdf_core::collections::{ListVocab, try_build_rdf_list_with_copy};
use purrdf_core::{DiagnosticParameter, DiagnosticPresentation, DiagnosticValue};
use purrdf_iri::scan::find_byte2;
use purrdf_iri::terminals;
use purrdf_iri::{BaseOrigin, BaseScope, Iri, IriError, Position};
use purrdf_sparql_algebra::lexer::{Spanned, Token, tokenize};

use super::media_type::NativeRdfFormat;
use super::ser_model::{SerGraph, SerQuad, SerReifierRow, SerTerm, SerTermKind, SerTriple3};
use super::span::{NoSpans, SpanCollector};
use super::{RdfProduction, SyntaxProfile};
use crate::nesting::MAX_PARSE_NESTING_DEPTH;
use crate::{RdfDiagnostic, RdfLocation};

use purrdf_iri::vocab::rdf::DIR_LANG_STRING as RDF_DIR_LANG_STRING;
use purrdf_iri::vocab::rdf::FIRST as RDF_FIRST;
use purrdf_iri::vocab::rdf::LANG_STRING as RDF_LANG_STRING;
use purrdf_iri::vocab::rdf::NIL as RDF_NIL;
use purrdf_iri::vocab::rdf::NS as RDF_NS;
use purrdf_iri::vocab::rdf::REIFIES as RDF_REIFIES;
use purrdf_iri::vocab::rdf::REST as RDF_REST;
use purrdf_iri::vocab::rdf::TYPE as RDF_TYPE;

use purrdf_xsd::datatype::XSD_BOOLEAN;
use purrdf_xsd::datatype::XSD_DECIMAL;
use purrdf_xsd::datatype::XSD_DOUBLE;
use purrdf_xsd::datatype::XSD_INTEGER;

#[expect(
    clippy::literal_string_with_formatting_args,
    reason = "the named template is interpreted and contract-checked by DiagnosticPresentation"
)]
fn err(detail: impl Into<String>) -> RdfDiagnostic {
    RdfDiagnostic::error("native-codec-parse", "").with_presentation(
        DiagnosticPresentation::new(
            "native-codec-parse.detail",
            "{detail}",
            vec![DiagnosticParameter::new(
                "detail",
                DiagnosticValue::Text(detail.into()),
            )],
        )
        .expect("codec detail template agrees with its argument"),
    )
}

/// Build a located parse diagnostic (1-based line/column).
pub(super) fn err_at(detail: impl Into<String>, line: u64, column: u32) -> RdfDiagnostic {
    err(detail).with_location(RdfLocation {
        line: Some(line),
        column: Some(column),
        ..RdfLocation::default()
    })
}

/// The admitted native reporting boundary, sharing the existing presentation
/// identity/template and exact compatibility location/message fields.
fn parser_error<A: Admission, C: Progress>(
    context: &mut RunContext<A, C>,
    detail: impl std::fmt::Display,
    line: u64,
    column: u32,
) -> TextError<C::Error> {
    context.diagnostic(|memory| parser_diagnostic_with_memory(&detail, line, column, memory))
}

#[expect(
    clippy::literal_string_with_formatting_args,
    reason = "the fixed template is checked by the native presentation constructor"
)]
fn parser_diagnostic_with_memory<A: Admission + ?Sized>(
    detail: &(impl std::fmt::Display + ?Sized),
    line: u64,
    column: u32,
    memory: &mut Memory<'_, A>,
) -> Result<RdfDiagnostic, StorageError> {
    let text = memory.format_with_progress(detail)?;
    let parameter =
        DiagnosticParameter::try_new_with_memory("detail", DiagnosticValue::Text(text), memory)?;
    let mut parameters = Vec::new();
    memory.push(&mut parameters, parameter)?;
    let presentation = DiagnosticPresentation::try_new_with_memory(
        "native-codec-parse.detail",
        "{detail}",
        parameters,
        memory,
    )
    .map_err(|cause| cause.fixed_template_storage())?;
    let mut diagnostic = RdfDiagnostic::try_error_with_memory("native-codec-parse", &"", memory)?
        .with_presentation_with_memory(presentation, memory)?;
    diagnostic.location = Some(memory.boxed(RdfLocation {
        line: Some(line),
        column: Some(column),
        ..RdfLocation::default()
    })?);
    Ok(diagnostic)
}

/// Surface a `purrdf-iri` failure as a located codec diagnostic.
///
/// The code comes from [`IriError::diagnostic_code`] — the single owner of those
/// strings — rather than being re-spelled here, so `iri-relative-no-base` and
/// `iri-not-absolute-by-grammar` cannot drift between this codec and any other. The
/// message is the error's own `Display`, which already names the offending reference
/// verbatim and tells the user to add `@base`/`BASE` or pass a base.
pub(super) fn iri_err_at(error: IriError, line: u64, column: u32) -> RdfDiagnostic {
    let mut diagnostic = RdfDiagnostic::from_iri_cause(error);
    if diagnostic.storage_error().is_some() {
        return diagnostic;
    }
    let location = Memory::new(&mut Resident).boxed(RdfLocation {
        line: Some(line),
        column: Some(column),
        ..RdfLocation::default()
    });
    match location {
        Ok(location) => {
            diagnostic.location = Some(location);
            diagnostic
        }
        Err(cause) => cause.into(),
    }
}

/// U+FEFF ZERO WIDTH NO-BREAK SPACE, the scalar a UTF-8 byte order mark spells
/// (`EF BB BF`). Named here so the one place that refuses it and the one place that
/// documents the refusal cannot spell it differently.
const BYTE_ORDER_MARK: char = '\u{feff}';

/// `raw` with its leading run of `WS` removed.
///
/// > `WS ::= #x20 | #x9 | #xD | #xA`
///
/// — Turtle 1.2 §6.5 / SPARQL 1.2 §19.8, transcribed once in
/// [`purrdf_iri::terminals::is_ws`] and scanned through it here.
///
/// Deliberately NOT [`str::trim_start`], which is defined over
/// [`char::is_whitespace`] — the Unicode `White_Space` property, twenty-six scalars —
/// where the line grammar names four. The difference is not cosmetic: `str::trim_start`
/// eats U+00A0 NO-BREAK SPACE, U+000B, U+000C, U+2028 and the rest, so a line the
/// grammar has no reading for is silently re-shaped into one that parses.
///
/// The scan is byte-wise, which is EXACT over UTF-8 rather than an approximation of it:
/// every `WS` member is ASCII and no byte of a multi-byte UTF-8 sequence is below
/// `0x80`, so a raw-byte test can neither miss a member nor alias one — and the byte
/// index it stops at is therefore always a scalar boundary.
fn trim_ws_start(raw: &str) -> &str {
    &raw[terminals::skip_ws(raw.as_bytes(), 0)..]
}

/// 1-based column (counted in Unicode scalar values) of a byte offset that lies
/// within the TRIMMED content of `raw`. `trimmed_off` is a byte offset into
/// the trimmed line [`terminals::trim_ws`] makes of it (i.e. token spans from tokenizing the trimmed line); it is
/// rebased onto `raw` by adding the leading-`WS` width.
///
/// > `WS ::= #x20 | #x9 | #xD | #xA`
///
/// — Turtle 1.2 §6.5 / SPARQL 1.2 §19.8.
///
/// The leading run measured here MUST be the run [`parse_one_line`] actually removed,
/// scalar for scalar, because this function's whole job is to undo that removal. The two
/// therefore scan the SAME predicate through the SAME [`trim_ws_start`], and neither
/// spells a whitespace test of its own. Letting them drift is a pure diagnostic
/// regression and an invisible one: the parse still succeeds or fails exactly as it did,
/// and only the column moves — so every error on a line with leading whitespace would
/// quietly point at the wrong scalar with no test failing. Concretely, if this measured
/// [`str::trim_start`]'s wider run while the parser removed `WS`, then on
/// `"␣␣<NBSP><urn:ex:s> …"` the parser would fail AT the NO-BREAK SPACE while this
/// reported the column of the `<` after it.
fn column_in_raw(raw: &str, trimmed_off: usize) -> u32 {
    let lead = raw.len() - trim_ws_start(raw).len();
    let byte = raw.floor_char_boundary(lead + trimmed_off);
    Position::column_after(&raw[..byte]).expect("source line admitted to bounded column space")
}

/// A parsed RDF term node, mirroring the `from_nquads` `Node` so the
/// `build_gts` lowering is structurally identical.
enum Node {
    /// A RESOLVED, validated IRI.
    ///
    /// The payload is a [`purrdf_iri::Iri`] rather than a `String` on purpose: an
    /// unresolved relative reference cannot be spelled in this position, so no parse
    /// path can silently intern one. Every value here has come through
    /// [`BaseScope::resolve`] or [`BaseScope::resolve_absolute_only`].
    Iri(Iri),
    Bnode(String),
    Literal {
        value: String,
        lang: Option<String>,
        direction: Option<String>,
        datatype: Option<String>,
    },
    // The cache excludes this inline node and includes every child box/payload.
    // It lets refusal cleanup release its grant without allocating a census walk.
    Triple(Nested<Self>, Nested<Self>, Nested<Self>, usize),
}

impl Dismantle for Node {
    fn dismantle(node: Box<Self>) {
        purrdf_lex::walk::dismantle_tree(node);
    }
}

impl DismantleTree for Node {
    fn next_child(&mut self) -> Option<&mut Nested<Self>> {
        match self {
            Self::Triple(s, p, o, _) => [s, p, o].into_iter().find(|child| !child.is_taken()),
            _ => None,
        }
    }

    fn last_child(&mut self) -> Option<&mut Nested<Self>> {
        match self {
            Self::Triple(s, p, o, _) => [s, p, o].into_iter().rev().find(|child| child.is_taken()),
            _ => None,
        }
    }
}

impl core::fmt::Debug for Node {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        use purrdf_lex::walk::{Tok, write_debug};
        write_debug::<_, &dyn core::fmt::Debug, 16>(f, self, |node, pending| match node {
            Self::Iri(iri) => pending.extend([
                Tok::Tuple("Iri"),
                Tok::Leaf(iri as &dyn core::fmt::Debug),
                Tok::EndTuple,
            ]),
            Self::Bnode(label) => {
                pending.extend([
                    Tok::Tuple("Bnode"),
                    Tok::Leaf(label as &dyn core::fmt::Debug),
                    Tok::EndTuple,
                ]);
            }
            Self::Literal {
                value,
                lang,
                direction,
                datatype,
            } => pending.extend([
                Tok::Struct("Literal"),
                Tok::Field("value"),
                Tok::Leaf(value as &dyn core::fmt::Debug),
                Tok::Field("lang"),
                Tok::Leaf(lang as &dyn core::fmt::Debug),
                Tok::Field("direction"),
                Tok::Leaf(direction as &dyn core::fmt::Debug),
                Tok::Field("datatype"),
                Tok::Leaf(datatype as &dyn core::fmt::Debug),
                Tok::EndStruct,
            ]),
            Self::Triple(s, p, o, _) => pending.extend([
                Tok::Tuple("Triple"),
                Tok::Node(&**s),
                Tok::Node(&**p),
                Tok::Node(&**o),
                Tok::EndTuple,
            ]),
        })
    }
}

#[cfg(test)]
impl PartialEq for Node {
    fn eq(&self, other: &Self) -> bool {
        use core::ops::ControlFlow;
        purrdf_core::ir::visit_nested((self, other), |(left, right)| {
            let equal = match (left, right) {
                (Self::Triple(ls, lp, lo, _), Self::Triple(rs, rp, ro, _)) => {
                    return ControlFlow::Continue(Some([
                        (&**ls, &**rs),
                        (&**lp, &**rp),
                        (&**lo, &**ro),
                    ]));
                }
                (Self::Iri(left), Self::Iri(right)) => left == right,
                (Self::Bnode(left), Self::Bnode(right)) => left == right,
                (
                    Self::Literal {
                        value: lv,
                        lang: ll,
                        direction: ld,
                        datatype: lt,
                    },
                    Self::Literal {
                        value: rv,
                        lang: rl,
                        direction: rd,
                        datatype: rt,
                    },
                ) => (lv, ll, ld, lt) == (rv, rl, rd, rt),
                _ => false,
            };
            if equal {
                ControlFlow::Continue(None)
            } else {
                ControlFlow::Break(())
            }
        })
        .is_continue()
    }
}

fn triple_node_with_memory<A: Admission + ?Sized>(
    s: Node,
    p: Node,
    o: Node,
    memory: &mut Memory<'_, A>,
) -> Result<Node, StorageError> {
    let boxes = size_of::<Node>()
        .checked_mul(3)
        .ok_or(StorageError::SizeOverflow)?;
    let payload = [&s, &p, &o].into_iter().try_fold(0usize, |bytes, node| {
        bytes
            .checked_add(node_owned_bytes(node)?)
            .ok_or(StorageError::SizeOverflow)
    })?;
    let bytes = boxes
        .checked_add(payload)
        .ok_or(StorageError::SizeOverflow)?;
    memory.consuming_scope(payload, |memory| {
        Ok(Node::Triple(
            memory.boxed(s)?.into(),
            memory.boxed(p)?.into(),
            memory.boxed(o)?.into(),
            bytes,
        ))
    })
}

fn push_source_origin_with_memory<A: Admission + ?Sized>(
    source: &mut SourceOccurrences,
    kind: SourceOriginKind,
    components: Option<[SourceOriginId; 3]>,
    memory: &mut Memory<'_, A>,
) -> Result<SourceOriginId, StorageError> {
    let id = SourceOriginId(source.origins.len());
    memory.push(
        &mut source.origins,
        SourceTermOrigin {
            kind,
            components,
            semantic: None,
            native_term: None,
        },
    )?;
    Ok(id)
}

struct DocNode {
    value: Node,
    origin: Option<SourceOriginId>,
}

#[derive(Clone, Copy)]
struct DocNodeRef<'a> {
    value: &'a Node,
    origin: Option<SourceOriginId>,
    inherited: bool,
}
#[derive(Clone, Copy)]
enum TermMode {
    Any,
    QuotedComponent,
    Predicate,
    ReifiesObject,
}

#[derive(Clone, Copy)]
enum TermStep<'a> {
    Read(TermMode, Option<DocNodeRef<'a>>),
    Quoted {
        start: usize,
        parenthesized: bool,
    },
    Reifying {
        start: usize,
        opening: (usize, usize),
        graph: Option<DocNodeRef<'a>>,
    },
    Reified {
        start: usize,
        graph: Option<DocNodeRef<'a>>,
    },
}

impl DocNode {
    fn as_ref(&self) -> DocNodeRef<'_> {
        DocNodeRef {
            value: &self.value,
            origin: self.origin,
            inherited: false,
        }
    }
}
impl DocNodeRef<'_> {
    fn inherited(self) -> Self {
        Self {
            inherited: true,
            ..self
        }
    }
}
fn clone_doc_node_with_memory<A: Admission + ?Sized>(
    node: &DocNode,
    memory: &mut Memory<'_, A>,
) -> Result<DocNode, StorageError> {
    Ok(DocNode {
        value: clone_node_with_memory(&node.value, memory)?,
        origin: node.origin,
    })
}

/// Exact native syntax payload census for destruction, never late admission.
fn node_owned_bytes(node: &Node) -> Result<usize, StorageError> {
    match node {
        Node::Iri(iri) => Ok(iri.owned_text_bytes()),
        Node::Bnode(label) => Ok(label.capacity()),
        Node::Literal {
            value,
            lang,
            direction,
            datatype,
        } => [
            Some(value),
            lang.as_ref(),
            direction.as_ref(),
            datatype.as_ref(),
        ]
        .into_iter()
        .flatten()
        .try_fold(0usize, |bytes, text| {
            bytes
                .checked_add(text.capacity())
                .ok_or(StorageError::SizeOverflow)
        }),
        Node::Triple(_, _, _, bytes) => Ok(*bytes),
    }
}

fn release_node_with_memory<A: Admission + ?Sized>(
    node: Node,
    memory: &mut Memory<'_, A>,
) -> Result<(), StorageError> {
    let bytes = node_owned_bytes(&node)?;
    drop(node);
    memory.release_bytes(bytes)
}

fn release_doc_nodes_with_memory<A: Admission + ?Sized>(
    nodes: Vec<DocNode>,
    memory: &mut Memory<'_, A>,
) -> Result<(), StorageError> {
    let bytes = std::alloc::Layout::array::<DocNode>(nodes.capacity())
        .map_err(|_| StorageError::SizeOverflow)?
        .size();
    let bytes = nodes.iter().try_fold(bytes, |bytes, node| {
        bytes
            .checked_add(node_owned_bytes(&node.value)?)
            .ok_or(StorageError::SizeOverflow)
    })?;
    drop(nodes);
    memory.release_bytes(bytes)
}

fn insert_prefix_with_memory<A: Admission + ?Sized>(
    table: &mut OrderedTable<String, String>,
    key: String,
    value: String,
    memory: &mut Memory<'_, A>,
) -> Result<(), StorageError> {
    let key_bytes = key.capacity();
    let entry = table.prepare_insert_with_memory(key, memory, |left, right, memory| {
        purrdf_lex::control::compare_bytes(left.as_bytes(), right.as_bytes(), &mut |units| {
            memory.admission_mut().checkpoint(units)
        })
    })?;
    let occupied = entry.is_occupied();
    let (_, old) = entry.publish(value);
    if occupied {
        memory.release_bytes(key_bytes)?;
    }
    if let Some(old) = old {
        memory.release_string(old)?;
    }
    Ok(())
}

fn take_text_with_memory<A: Admission + ?Sized>(
    text: Cow<'_, str>,
    memory: &mut Memory<'_, A>,
) -> Result<String, StorageError> {
    match text {
        Cow::Borrowed(text) => memory.string_with_progress(text),
        Cow::Owned(text) => Ok(text),
    }
}

/// Clone a native syntax value bottom-up under its original physical account.
fn clone_node_with_memory<A: Admission + ?Sized>(
    node: &Node,
    memory: &mut Memory<'_, A>,
) -> Result<Node, StorageError> {
    purrdf_core::ir::try_fold_nested_with_memory(
        node,
        &mut (),
        |(), node, memory| {
            memory.admission_mut().checkpoint(1)?;
            if let Node::Triple(s, p, o, _) = node {
                return Ok(purrdf_core::ir::Nested::Triple(&**s, &**p, &**o));
            }
            let cloned = memory.scope(|memory| {
                Ok(match node {
                    Node::Iri(iri) => Node::Iri(iri.clone_with_memory(memory)?),
                    Node::Bnode(label) => Node::Bnode(memory.string_with_progress(label)?),
                    Node::Literal {
                        value,
                        lang,
                        direction,
                        datatype,
                    } => Node::Literal {
                        value: memory.string_with_progress(value)?,
                        lang: lang
                            .as_deref()
                            .map(|text| memory.string_with_progress(text))
                            .transpose()?,
                        direction: direction
                            .as_deref()
                            .map(|text| memory.string_with_progress(text))
                            .transpose()?,
                        datatype: datatype
                            .as_deref()
                            .map(|text| memory.string_with_progress(text))
                            .transpose()?,
                    },
                    Node::Triple(..) => unreachable!("triple components are folded"),
                })
            })?;
            Ok(purrdf_core::ir::Nested::Leaf(cloned))
        },
        |(), _, s, p, o, memory| triple_node_with_memory(s, p, o, memory),
        |(), node, memory| {
            let _ = release_node_with_memory(node, memory);
        },
        |cause, _| cause,
        memory,
    )
}

/// Line-family execution mode: `Auto` routes N-Triples/N-Quads inputs at or above
/// [`PARALLEL_MIN_BYTES`] through the chunk-parallel phase-1 tokenizer;
/// `ForceSequential` pins the single-pass pipeline (the bench baseline and the
/// determinism-proof tests compare the two — the outputs are byte-identical).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LineParseMode {
    /// Pick parallel above the size threshold, sequential below it.
    Auto,
    /// Always take the single-threaded pipeline, whatever the input size.
    ForceSequential,
}

/// Parse RDF text of one of the four line/Turtle-family `format`s into the first-party
/// in-memory [`SerGraph`] that the downstream statement-layer fold consumes. Mirrors the
/// `from_*` structure exactly (see the module note) so the resulting IR is byte-identical
/// to the prior purrdf-gts path, with the UCHAR-in-IRI gap fixed.
///
/// The mode applies ONLY to N-Triples / N-Quads: those grammars are newline-delimited
/// with no cross-line state, so line-aligned chunks can be tokenized+parsed in
/// parallel and re-joined in document order. Turtle / TriG stay sequential BY DESIGN —
/// `@prefix` / `@base` directives rebind mid-document (a later line's meaning depends
/// on every earlier directive) and anonymous blank nodes / reifiers mint labels from a
/// document-ordered counter, so a chunk cannot be parsed without the full prefix and
/// counter state of everything before it.
/// `base` is `&mut` because Turtle and TriG can MOVE it: `@base` / `BASE` rebinds the
/// base for the rest of the document, so on return the scope holds the base actually in
/// force at the END of the document — which is what the parse leg reports to its caller.
/// N-Triples / N-Quads have no base directive and leave it untouched, so the answer there
/// is the caller's base without those grammars having to say anything.
///
/// `prefixes` receives, for Turtle and TriG, the prefix bindings the document declared
/// and left in force at its END (see [`document_graph_in_context`]); N-Triples / N-Quads have
/// no prefix directive and leave it untouched.
pub(super) fn parse_to_gts_graph_mode<S: SpanCollector>(
    format: NativeRdfFormat,
    text: &str,
    base: &mut BaseScope,
    mode: LineParseMode,
    collector: &mut S,
    prefixes: &mut Vec<(String, String)>,
    context: &mut RunContext<Resident, Unmetered>,
) -> Result<SerGraph, RdfDiagnostic> {
    if text.len() >= u32::MAX as usize {
        for (line, raw) in physical_lines(text).enumerate() {
            check_line_columns(raw.text, line as u64 + 1)?;
        }
    }
    if matches!(format, NativeRdfFormat::Turtle | NativeRdfFormat::TriG) {
        let mut declared = OrderedTable::default();
        let parsed = document_graph_in_context(
            text,
            base,
            format == NativeRdfFormat::TriG,
            collector,
            &mut declared,
            context,
        )
        .map_err(resident_error);
        let mut reported = Vec::new();
        let export = context
            .release(|memory| {
                memory.reserve(&mut reported, declared.len())?;
                while let Some(pair) = declared.pop_first() {
                    reported.push(pair);
                }
                declared.release(memory)
            })
            .map_err(resident_error);
        *prefixes = reported;
        return parsed.and_then(|graph| export.map(|()| graph));
    }
    let named_graphs = Vec::new();
    let statements = match format {
        // N-Triples / N-Quads admit no relative reference by grammar, so they never
        // consult `base` — they route every IRI through `resolve_absolute_only`. This
        // arm matches the `admits_relative_iri = false` column for those two rows.
        NativeRdfFormat::NTriples => {
            parse_lines(context.syntax, text, false, mode, base, collector)?
        }
        NativeRdfFormat::NQuads => parse_lines(context.syntax, text, true, mode, base, collector)?,
        // Both document grammars returned through the original context above.
        NativeRdfFormat::Turtle | NativeRdfFormat::TriG => {
            unreachable!("document grammar already handled")
        }
        NativeRdfFormat::RdfXml => {
            return Err(err("RDF/XML is not a line/Turtle-family format"));
        }
        NativeRdfFormat::TriX
        | NativeRdfFormat::HexTuples
        | NativeRdfFormat::JsonLd
        | NativeRdfFormat::YamlLd => {
            return Err(err(
                "TriX / HexTuples / JSON-LD / YAML-LD are not line/Turtle-family formats",
            ));
        }
    };
    lower_statements_in_context(&statements, &named_graphs, collector.sources_mut(), context)
        .map_err(resident_error)
}

/// Run the Turtle/TriG document parser over `text`, leaving `base` holding the base in
/// force at the end of the document.
///
/// The write-back is the whole point: `@base` rebinding is document state, and a parser
/// that swallowed it would leave the caller unable to re-serialize under the base the
/// document itself declared without re-reading the text by hand.
///
/// `prefixes` is written back the same way and for the same reason: the prefix map is
/// document state the grammar alone can read. A consumer that needs it (a SHACL shapes
/// graph whose SPARQL queries fall back to the document's prefixes) must get it from the
/// parse that decided what every prefixed name meant, not from a second reader of the
/// text — a line scan cannot tell a directive from the same characters quoted inside a
/// long string literal. The report is the binding each declared label had at the END of
/// the document (a redeclaration replaces the earlier namespace), sorted by label, each
/// namespace resolved against the base in force when it was declared. The parser's
/// built-in `rdf:` convenience binding is not a declaration and is not reported.
///
/// On an ERROR both are written back as they stood where the parse stopped: every
/// directive read before the failing token is in them, nothing after it. That is what a
/// statement-by-statement recovery needs to carry on past a malformed statement with
/// the directives the document really made
/// ([`ParseFailure`](super::parse::ParseFailure)); a caller that only wants the
/// dataset discards them with the error.
/// Run the same native document parser while retaining original directives and
/// disposing lexical/parser scratch before lowering and dataset publication.
pub(super) fn document_graph_in_context<S: SpanCollector, A: Admission, C: Progress>(
    text: &str,
    base: &mut BaseScope,
    allow_named_graphs: bool,
    collector: &mut S,
    document_prefixes: &mut OrderedTable<String, String>,
    context: &mut RunContext<A, C>,
) -> Result<SerGraph, TextError<C::Error>> {
    let mut parser = match DocParser::new_in_context(
        text,
        std::mem::take(base),
        allow_named_graphs,
        collector,
        context,
    ) {
        Ok(parser) => parser,
        Err((cause, _context, original_base)) => {
            *base = original_base;
            return Err(cause);
        }
    };
    let parsed = parser.parse_controlled();
    let DocParser {
        tokens,
        prefixes,
        declared_prefixes,
        base: original_base,
        rdf_type,
        rdf_first,
        rdf_rest,
        rdf_nil,
        rdf_reifies,
        statements: pending,
        named_graphs,
        collector,
        source,
        context: mut account,
        ..
    } = parser;
    *base = original_base;
    *document_prefixes = declared_prefixes;
    collector.finish_sources(source);

    let cleanup = account.release(|memory| {
        let token_bytes = std::alloc::Layout::array::<Spanned<'_>>(tokens.capacity())
            .map_err(|_| StorageError::SizeOverflow)?
            .size();
        for token in tokens {
            match token.token {
                Token::Iri(Cow::Owned(text))
                | Token::PrefixedName(_, Cow::Owned(text))
                | Token::StringLit(Cow::Owned(text))
                | Token::LongStringLit(Cow::Owned(text)) => memory.release_string(text)?,
                _ => {}
            }
        }
        memory.release_bytes(token_bytes)?;
        let prefix_text = prefixes.iter().try_fold(0usize, |total, (key, value)| {
            total
                .checked_add(key.capacity())
                .and_then(|total| total.checked_add(value.capacity()))
                .ok_or(StorageError::SizeOverflow)
        })?;
        prefixes.release(memory)?;
        memory.release_bytes(prefix_text)?;
        for iri in [rdf_type, rdf_first, rdf_rest, rdf_nil, rdf_reifies] {
            memory.release_string(iri.into_text())?;
        }
        release_statements_with_memory(pending, memory)
    });
    let statements = match parsed {
        Ok(statements) => {
            cleanup?;
            statements
        }
        Err(cause) => {
            let _ = cleanup;
            let _ = account.release(|memory| release_nodes_with_memory(named_graphs, memory));
            return Err(cause);
        }
    };
    let lowered = lower_statements_in_context(
        &statements,
        &named_graphs,
        collector.sources_mut(),
        &mut account,
    );
    let cleanup = account.release(|memory| {
        release_statements_with_memory(statements, memory)?;
        release_nodes_with_memory(named_graphs, memory)
    });
    match lowered {
        Err(cause) => {
            let _ = cleanup;
            Err(cause)
        }
        Ok(graph) => match cleanup {
            Ok(()) => Ok(graph),
            Err(cause) => {
                let _ = account.release(|memory| release_lowered_graph_rows(graph, memory));
                Err(cause)
            }
        },
    }
}

#[expect(
    clippy::iter_with_drain,
    reason = "Drain retains the original admitted vector backing until release_vec destroys and refunds it."
)]
fn release_nodes_with_memory<A: Admission + ?Sized>(
    mut nodes: Vec<Node>,
    memory: &mut Memory<'_, A>,
) -> Result<(), StorageError> {
    for node in nodes.drain(..) {
        release_node_with_memory(node, memory)?;
    }
    memory.release_vec(nodes)
}

#[expect(
    clippy::iter_with_drain,
    reason = "Drain retains the original admitted vector backing until release_vec destroys and refunds it."
)]
fn release_statements_with_memory<A: Admission + ?Sized>(
    mut statements: Vec<Statement>,
    memory: &mut Memory<'_, A>,
) -> Result<(), StorageError> {
    for nodes in statements.drain(..) {
        release_nodes_with_memory(nodes, memory)?;
    }
    memory.release_vec(statements)
}

// ───────────────────────────────────────────────────────────────────────────────
// N-Triples / N-Quads (line-oriented; absolute IRIs only)
// ───────────────────────────────────────────────────────────────────────────────

/// One statement: subject, predicate, object, and (N-Quads) an optional graph name.
type Statement = Vec<Node>;

/// The lexical span-table key for a statement subject, or `None` for a subject with no
/// single lexical key (a quoted-triple subject). A named node keys by its BARE IRI
/// string (no angle brackets, so a SHACL focus node joins directly); a blank node keys
/// as `_:label`. See [`SpanTable`](super::span::SpanTable) for the convention.
fn subject_key<A: Admission + ?Sized>(
    node: &Node,
    memory: &mut Memory<'_, A>,
) -> Result<Option<String>, StorageError> {
    Ok(match node {
        Node::Iri(iri) => Some(memory.string_with_progress(iri.as_str())?),
        Node::Bnode(label) => Some(memory.format_with_progress(&format_args!("_:{label}"))?),
        // A literal is never a legal subject (validation rejects it) and a quoted-triple
        // subject has no single lexical key — neither is recorded.
        Node::Literal { .. } | Node::Triple(..) => None,
    })
}

/// Inputs at or above this many bytes take the chunk-parallel phase-1 pipeline.
///
/// Rationale: below ~1 MiB the whole parse completes in single-digit milliseconds,
/// so the pool's fork/join dispatch plus the per-chunk `Vec` staging would cost a
/// larger fraction of the runtime than the parallelism recovers — and 1 MiB also
/// guarantees at least four [`PARALLEL_MIN_CHUNK_BYTES`] chunks, so the parallel
/// path never degenerates into "one chunk plus overhead". Small documents (the
/// overwhelmingly common conformance / fixture case) keep the sequential path with
/// ZERO added overhead.
const PARALLEL_MIN_BYTES: usize = 1 << 20;

/// Smallest line-aligned chunk phase 1 hands a pool worker (256 KiB). Chunks are
/// sized `len / (threads * 4)` — enough splits for threads that finish early to claim more and balance ragged
/// lines — clamped to [256 KiB, 4 MiB] so tiny chunks never drown in dispatch
/// overhead and huge ones never serialize the tail. Chunk geometry affects ONLY
/// scheduling, never output: phase 2 re-joins chunks in document order.
const PARALLEL_MIN_CHUNK_BYTES: usize = 256 << 10;

/// Largest phase-1 chunk (see [`PARALLEL_MIN_CHUNK_BYTES`]).
const PARALLEL_MAX_CHUNK_BYTES: usize = 4 << 20;

/// Parse N-Triples (`allow_graph == false`) / N-Quads (`allow_graph == true`),
/// dispatching on size (see [`PARALLEL_MIN_BYTES`]) unless `mode` pins sequential.
///
/// Both paths produce the IDENTICAL statement list: each line is parsed with no
/// cross-line state, and the parallel path re-joins its chunks in document order, so
/// the downstream [`build_gts_graph_observed`] interner sees the same statements in the same
/// order and assigns the same term ids (interning stays the sequential serialization
/// point). The determinism-proof tests below assert this end to end.
fn parse_lines<S: SpanCollector>(
    syntax: SyntaxProfile,
    text: &str,
    allow_graph: bool,
    mode: LineParseMode,
    base: &BaseScope,
    collector: &mut S,
) -> Result<Vec<Statement>, RdfDiagnostic> {
    if mode == LineParseMode::Auto && text.len() >= PARALLEL_MIN_BYTES {
        // The parallel path is `NoSpans`-only (each chunk gets its own ZST collector);
        // span tracking forces sequential (see `parse_dataset_with`), so `S::ENABLED`
        // is always false here. The parallel branch stays non-generic in the collector.
        return parse_lines_parallel(syntax, text, allow_graph, base);
    }
    parse_lines_sequential(syntax, text, allow_graph, 1, base, collector)
}

/// One physical line, plus the width in BYTES of the `EOL` terminator that ended it
/// (`0` for a final line that ends at end-of-input instead).
///
/// The width is CARRIED rather than recomputed by the consumer because the sequential
/// path maintains a document-global byte offset for span recording. An offset that
/// stepped `#xD#xA` as one byte — or a lone `#xD` as two, which is what the code here
/// used to do — moves every recorded [`Position`] onto the wrong scalar, and nothing
/// fails: the parse succeeds exactly as before and only the reported location lies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PhysicalLine<'a> {
    /// The line's text, WITHOUT its terminator.
    text: &'a str,
    /// The terminator's width in bytes: 2 for `#xD#xA`, 1 for a lone `#xD` or `#xA`,
    /// 0 at end of input.
    terminator: usize,
}

/// The byte width of the `EOL` terminator starting at `at`, where `bytes[at]` is already
/// known to be `#xD` or `#xA`: 2 for the `#xD#xA` PAIR, 1 for anything else.
///
/// The pair rule is spelled ONCE, here, and every line path reaches it: the splitter, the
/// chunker and the per-chunk line counter. Spelling it twice is how a CRLF document comes
/// to parse as a different document depending on which path read it — the splitter
/// yielding one line where the counter counted two shifts every subsequent diagnostic's
/// line number by one, silently.
fn eol_width(bytes: &[u8], at: usize) -> usize {
    if bytes[at] == b'\r' && bytes.get(at + 1) == Some(&b'\n') {
        2
    } else {
        1
    }
}

/// Split `text` into physical lines at the line grammar's OWN terminator.
///
/// > `EOL ::= [#xD#xA]+`
///
/// — RDF 1.2 N-Triples and N-Quads (`ntriplesDoc ::= statement? (EOL statement)* EOL?`),
/// the production this family's whole line structure rests on.
///
/// This is deliberately NOT [`str::lines`], and the difference is a SILENT DROP rather
/// than a misparse. `str::lines` splits at `#xA` and strips a `#xD` that immediately
/// precedes one; a LONE `#xD` is ordinary text to it. So `<s> <p> <o> .#xD<s2> <p2> <o2>
/// .#xD` arrived as ONE line, was tokenized as one, and — because [`parse_one_line`] took
/// the tokens up to the first `.` and threw the rest away (see its own note on leftover
/// tokens) — the second statement vanished with exit zero and no diagnostic.
///
/// Each cut is ONE terminator: `#xD#xA` is a single terminator and not two, so a CRLF
/// document yields no spurious empty line between consecutive statements. A LONGER run of
/// `[#xD#xA]` yields empty lines between the cuts, and `EOL`'s `+` is honoured one layer
/// up rather than here: an empty line opens no production, [`parse_one_line`] returns
/// `None` for it, and a run of terminators therefore separates two statements exactly as a
/// single terminator does. Collapsing the run inside the splitter would be observably
/// WORSE, because the 1-based line number every diagnostic carries counts PHYSICAL lines:
/// `"a .\n\n\nb ."` would report `b .`'s errors at line 2 of a file in which every editor
/// shows it at line 4.
///
/// Every terminator byte is ASCII and no byte of a multi-byte UTF-8 sequence is below
/// `0x80`, so the byte-wise scan can neither miss a terminator nor cut inside a scalar.
/// Nothing here reaches INSIDE a token: N-Triples/N-Quads exclude a RAW `#xD` from both
/// token bodies that could otherwise hold one —
/// `STRING_LITERAL_QUOTE ::= '"' ([^#x22#x5C#xA#xD] | ECHAR | UCHAR)* '"'` names `#xD` in
/// its exclusion set, and ``IRIREF ::= '<' ([^#x00-#x20<>"{}|^`\] | UCHAR)* '>'`` excludes
/// all of `#x00-#x20` — so a carriage return between `<`…`>` or between two `"` is not
/// content this splitter is stealing; it is a document the grammar already has no reading
/// for (and which the shared lexer already refused, as
/// `a_carriage_return_inside_a_token_is_not_content_of_that_token` executes). The escaped
/// spellings — `ECHAR`'s `\r`, and the `UCHAR` form of the same scalar, which ARE how a
/// carriage return is written into a literal — carry no `#xD` BYTE in the source at all
/// and are untouched.
fn physical_lines(text: &str) -> PhysicalLines<'_> {
    PhysicalLines { rest: text }
}

/// The iterator [`physical_lines`] returns.
struct PhysicalLines<'a> {
    /// The not-yet-yielded remainder of the document.
    rest: &'a str,
}

impl<'a> Iterator for PhysicalLines<'a> {
    type Item = PhysicalLine<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let bytes = self.rest.as_bytes();
        let Some(offset) = find_byte2(bytes, b'\r', b'\n') else {
            // A final line that ends at end-of-input: `EOL?` is optional, so this is a
            // line, and (like `str::lines`) a document that DOES end in a terminator
            // yields no extra empty line after it — `rest` is empty and the iterator ends.
            let text = self.rest;
            self.rest = "";
            return Some(PhysicalLine {
                text,
                terminator: 0,
            });
        };
        let terminator = eol_width(bytes, offset);
        let text = &self.rest[..offset];
        self.rest = &self.rest[offset + terminator..];
        Some(PhysicalLine { text, terminator })
    }
}

/// How many `EOL` terminators `text` holds — i.e. how many physical lines it ENDS.
///
/// This is the chunk-parallel path's line-number arithmetic, and it must agree with
/// [`physical_lines`] exactly: it counts through the same [`eol_width`], so a `#xD#xA`
/// pair counts ONCE on both sides and neither can drift into counting it twice.
fn count_line_terminators(text: &str) -> u64 {
    let bytes = text.as_bytes();
    let mut count = 0u64;
    let mut at = 0usize;
    while let Some(offset) = find_byte2(&bytes[at..], b'\r', b'\n') {
        let start = at + offset;
        at = start + eol_width(bytes, start);
        count = count.checked_add(1).expect("buffer line count fits u64");
    }
    count
}

/// Split `text` into line-aligned chunks of roughly `target_bytes` each: every chunk
/// (except possibly the last) ends immediately after a COMPLETE `EOL` terminator, so
/// concatenating the chunks' [`physical_lines`] streams reproduces `physical_lines(text)`
/// exactly.
///
/// "Complete" is the load-bearing word and it is the third trap of the `EOL` production.
/// A boundary that fell BETWEEN `#xD` and `#xA` would hand one chunk a line ending in a
/// lone `#xD` and the next a leading lone `#xA`, i.e. two terminators where the document
/// has one — so a CRLF file would parse into a different number of lines depending on the
/// chunk size, which is the machine's memory geometry deciding what a document means. The
/// cut is therefore taken at `offset + eol_width(..)`, past the whole terminator, through
/// the same [`eol_width`] the splitter and the counter use.
///
/// Every terminator byte is ASCII, so every boundary is a valid UTF-8 char boundary.
fn split_line_chunks(text: &str, target_bytes: usize) -> Vec<&str> {
    let bytes = text.as_bytes();
    let target = target_bytes.max(1);
    let mut chunks = Vec::with_capacity(text.len() / target + 1);
    let mut start = 0;
    while start < text.len() {
        let mut end = start.saturating_add(target).min(text.len());
        if end < text.len() {
            end = match find_byte2(&bytes[end..], b'\r', b'\n') {
                Some(offset) => {
                    let at = end + offset;
                    at + eol_width(bytes, at)
                }
                None => text.len(),
            };
        }
        chunks.push(&text[start..end]);
        start = end;
    }
    chunks
}

/// Phase 1 + 2 of the chunk-parallel line parse.
///
/// Phase 1 (parallel): the pool maps [`parse_lines_sequential`] over line-aligned chunks
/// — each chunk's lines are tokenized/parsed independently (the grammar has no
/// cross-line state) into a per-chunk statement buffer.
///
/// Phase 2 (sequential, document order): chunk results are visited IN DOCUMENT ORDER.
/// The FIRST error in document order wins — chunk results are fully collected before
/// any is inspected, so a fast-failing late chunk can never race ahead of an earlier
/// chunk's diagnostic, and each per-line diagnostic is built from the line text alone,
/// so the message is byte-identical to the sequential path's. Successful chunks
/// concatenate in order into the exact statement list the sequential pass yields.
fn parse_lines_parallel(
    syntax: SyntaxProfile,
    text: &str,
    allow_graph: bool,
    base: &BaseScope,
) -> Result<Vec<Statement>, RdfDiagnostic> {
    let threads = purrdf_par::current_num_threads().max(1);
    let target = (text.len() / (threads * 4).max(1))
        .clamp(PARALLEL_MIN_CHUNK_BYTES, PARALLEL_MAX_CHUNK_BYTES);
    parse_lines_parallel_with_chunk_size(syntax, text, allow_graph, target, base)
}

/// [`parse_lines_parallel`] with an explicit chunk size (tests use a tiny size to
/// force many chunks over small fixtures; chunk geometry never changes the output).
fn parse_lines_parallel_with_chunk_size(
    syntax: SyntaxProfile,
    text: &str,
    allow_graph: bool,
    target_bytes: usize,
    base: &BaseScope,
) -> Result<Vec<Statement>, RdfDiagnostic> {
    let chunks = split_line_chunks(text, target_bytes);
    // Each chunk is a contiguous line-aligned slice; chunk 0 begins at document
    // line 1 and chunk k begins at `1 + (total EOL terminators in chunks[0..k])`.
    // Precompute those 1-based base lines (a sequential prefix sum) so every per-chunk
    // diagnostic reports the SAME document-global line the sequential path would,
    // keeping the parallel path byte-identical (line numbers included). The count runs
    // through `count_line_terminators`, i.e. through the same `eol_width` the splitter
    // uses, so a `#xD#xA` pair advances the line number by ONE here exactly as it ends
    // one line there.
    let mut base_lines = Vec::with_capacity(chunks.len());
    let mut next_line = 1u64;
    for chunk in &chunks {
        base_lines.push(next_line);
        next_line = next_line
            .checked_add(count_line_terminators(chunk))
            .expect("buffer line count fits u64");
    }
    // Phase 1: parallel per-chunk tokenize+parse (on `wasm32` the pool runs this inline).
    let per_chunk: Vec<Result<Vec<Statement>, RdfDiagnostic>> =
        purrdf_par::map_chunks(&chunks, 1, |i, chunk| {
            parse_lines_sequential(
                syntax,
                chunk[0],
                allow_graph,
                base_lines[i],
                base,
                &mut NoSpans,
            )
        });
    // Phase 2: document order — first error wins, then in-order concatenation.
    let mut statements = Vec::with_capacity(
        per_chunk
            .iter()
            .map(|r| r.as_ref().map_or(0, Vec::len))
            .sum(),
    );
    for chunk_result in per_chunk {
        statements.extend(chunk_result?);
    }
    Ok(statements)
}

/// The single-threaded line pipeline (also phase 1's per-chunk worker).
///
/// Line-oriented like the purrdf-gts parser: blank lines and `#`-comment lines are
/// skipped, every other line is one statement of 3 (NT) or 3-or-4 (NQ) terms. The
/// `<<( s p o )>>` quoted-triple TERM is admitted in subject (NQ only) and object
/// position; IRIREFs are UCHAR-decoded (the `test060` fix).
fn parse_lines_sequential<S: SpanCollector>(
    syntax: SyntaxProfile,
    text: &str,
    allow_graph: bool,
    base_line: u64,
    base: &BaseScope,
    collector: &mut S,
) -> Result<Vec<Statement>, RdfDiagnostic> {
    let mut statements = Vec::new();
    let mut lineno = base_line;
    // Running document-global byte offset of the current line's first byte. Only
    // maintained when span tracking is on (`S::ENABLED`); span tracking forces the
    // sequential path (see `parse_dataset_with`), so `text` here is the whole
    // document and this offset is document-global. For `NoSpans` the compiler proves
    // `S::ENABLED == false` and deletes every touch of `line_offset`, leaving the hot
    // path byte-identical. The step is the line's own bytes plus the width of the `EOL`
    // terminator that ended it, which `physical_lines` measured while it was cutting —
    // so a lone `#xD` advances by one and a `#xD#xA` pair by two, and neither is guessed
    // at from the byte that happens to follow.
    let mut line_offset = 0usize;
    // The entry point supplies a fresh position collector for this document.
    // Keep its one resident recording account across all sequential lines.
    let mut position_admission = Resident;
    let mut position_memory = Memory::new(&mut position_admission);
    for line in physical_lines(text) {
        let raw = line.text;
        let Some(nodes) = parse_one_line(raw, allow_graph, lineno, base, syntax)? else {
            if S::ENABLED {
                line_offset += raw.len() + line.terminator;
            }
            lineno = lineno.checked_add(1).ok_or_else(|| {
                RdfDiagnostic::error("native-codec-limit", "source line number exceeds u64::MAX")
            })?;
            continue;
        };
        // Record the subject's source position when tracking is on. `S::ENABLED` is a
        // const, so for `NoSpans` this whole block is dead code (no key is built).
        if S::ENABLED {
            if let Some(key) = subject_key(&nodes[0], &mut position_memory)? {
                let recorded = collector.record_with_memory(
                    &key,
                    Position {
                        line: lineno,
                        column: column_in_raw(raw, 0),
                        byte_offset: line_offset,
                    },
                    &mut position_memory,
                );
                let cleanup = position_memory.release_string(key);
                recorded.and(cleanup)?;
            }
            line_offset += raw.len() + line.terminator;
        }
        statements.push(nodes);
        lineno = lineno.checked_add(1).ok_or_else(|| {
            RdfDiagnostic::error("native-codec-limit", "source line number exceeds u64::MAX")
        })?;
    }
    Ok(statements)
}

/// Parse a physical line into its data statement. Blank lines, comments
/// and accepted version announcements return `None`.
///
/// This is the WHOLE of the grammar's per-line work, and it is deliberately the only
/// copy of it: [`parse_lines_sequential`] (and therefore the chunk-parallel phase-1
/// workers, which are that same function over line-aligned slices) and the streaming
/// [`LineStreamParser`] both call THIS function on the same line text with the same
/// document-global `lineno`. The three paths cannot drift in what a line means or in
/// what diagnostic a malformed one produces, because there is nothing to drift: they
/// differ only in where the line came from and where the statement goes.
///
/// `raw` is the UNTRIMMED line as [`physical_lines`] yields it (no `#xD`, `#xA` or
/// `#xD#xA` terminator); columns in diagnostics are rebased onto it.
///
/// # One line is at most one statement, and nothing may follow it
///
/// > `ntriplesDoc ::= statement? (EOL statement)* EOL?`
///
/// A statement is a triple or a version announcement.
///
/// — RDF 1.2 N-Triples §2.2 (N-Quads §2.3 differs only in admitting the graph label). A
/// line holds AT MOST ONE `triple`, and the only thing the production allows after that
/// `'.'` is the `EOL` that ends the line — or a comment, which is not a token and never
/// reaches here. So anything still in the token stream once the terminator has been
/// consumed belongs to no production, and is refused by [`expect_exhausted`](
/// TokenCursor::expect_exhausted) naming what was found and the column it sits at.
///
/// Before that check this function took the tokens up to the first `.`, consumed the `.`,
/// and returned — DISCARDING everything after it, with exit zero and no diagnostic. That
/// is the silent-drop half of this file's `EOL` defect and it needed no exotic input at
/// all: `<s> <p> <o> . <s2> <p2> <o2> .` is a line a user can type, and one of its two
/// statements never reached the graph.
///
/// # What separates the tokens, and what does not
///
/// The run stripped off each end is `WS` and only `WS`:
///
/// > `WS ::= #x20 | #x9 | #xD | #xA`
///
/// — Turtle 1.2 §6.5 / SPARQL 1.2 §19.8, four code points, scanned through the single
/// [`purrdf_iri::terminals::is_ws`] transcription. [`str::trim`] is NOT that: it is
/// defined over [`char::is_whitespace`], the Unicode `White_Space` property, and admits
/// twenty-six scalars including U+00A0 NO-BREAK SPACE, U+000B, U+000C, U+2028 and
/// U+3000.
///
/// Using the wider test here did not merely widen the accepted language, it CHANGED WHAT
/// TWO KINDS OF LINE MEAN — and both changes were silent, because the affected lines
/// still parsed:
///
/// * **A line holding nothing but U+00A0** trimmed to the empty string and was dropped
///   as BLANK. It is not blank: U+00A0 is not `WS`, so nothing about it is skippable, and
///   it is not a comment either. It is now what the grammar says it is — a line whose
///   first scalar opens no terminal — and it is refused, with the column pointing at the
///   NO-BREAK SPACE itself.
/// * **A NO-BREAK SPACE before `#`** trimmed away, leaving the line starting with `#`, so
///   the line was read as a COMMENT and everything on it was discarded. `#` opens a
///   comment only where a comment may begin, and a comment may begin only after `WS` or
///   at the line's start; a U+00A0 before it is neither. Such a line is now refused
///   rather than silently thrown away. (Turtle 1.2 / N-Triples 1.2, *Comments*:
///   "Comments in N-Triples take the form of `#`, outside an `IRIREF` or
///   `STRING_LITERAL_QUOTE`, and continue to the end of line (marked by characters #xD or
///   #xA) or end of file.")
///
/// None of this reaches INSIDE a token. A U+00A0 in a quoted literal or in an `IRIREF`
/// body is content, is lawful, and is untouched — `IRIREF` excludes only `#x00-#x20` and
/// nine reserved delimiters, and U+00A0 is `ucschar` (see
/// [`absolute_iri_by_grammar`]). This is a rule about the LINE grammar, not about string
/// content.
///
/// # U+FEFF: a lawful NAME character, refused in the ONE position no name may occupy
///
/// U+FEFF ZERO WIDTH NO-BREAK SPACE — the scalar a UTF-8 byte order mark spells — is
/// **not** whitespace of any kind, and it is **not** a character this grammar excludes.
/// It sits inside `PN_CHARS_BASE`:
///
/// > `PN_CHARS_BASE ::= … | [#xF900-#xFDCF] | [#xFDF0-#xFFFD] | [#x10000-#xEFFFF]`
///
/// `#xFEFF` falls in `[#xFDF0-#xFFFD]`, so it is a lawful name-start and name-continue
/// scalar, a lawful `ucschar` inside an `IRIREF` body, and lawful content inside a
/// literal. Every one of `_:a<FEFF>b`, `ex:a<FEFF>b`, `<urn:ex:a<FEFF>b>` and
/// `"x<FEFF>y"` parses, and MUST keep parsing: refusing a scalar the name production
/// explicitly admits would be over-refusal, which this repository treats as exactly as
/// severe as a silent drop. Nothing below touches any of them.
///
/// What IS refused is one position: the first non-`WS` scalar of a line. That refusal is
/// exact rather than cautious, and it is exact by exhaustion over the grammar's own
/// alternatives. A line is a statement, a `VERSION` directive, a comment or empty, with
///
/// > `WS ::= #x20 | #x9 | #xD | #xA`
///
/// > `EOL ::= [#xD#xA]+`
///
/// and a `triple` opens at
///
/// > `subject ::= IRIREF | BLANK_NODE_LABEL`
///
/// The first scalar of a statement is `<` or `_`, a comment begins with `#`,
/// and a directive begins with the exact word `VERSION`. None begins with U+FEFF.
///
/// This is therefore not a new refusal, only a new *diagnostic*. Such a line was already
/// refused, and refused unhelpfully: U+FEFF being `PN_CHARS_BASE`, the scanner had
/// already dispatched it as a name before any arm could look at it, so the line came back
/// as "unexpected token `Word("\u{feff}")`" — a message naming nothing the user could act
/// on. The verdict is unchanged; only the explanation is.
///
/// The rejected alternative was to STRIP exactly one leading U+FEFF at document start. It
/// loses on the grammar: no production of this family names a byte order mark, so
/// stripping would be this parser inventing a production the specification does not have
/// — the same class of act as widening `WS` to the Unicode property, and the very class
/// of act the rest of this module exists to undo. It is also the weaker reading of what a
/// mark IS: a byte order mark is a claim about the ENCODING of a byte stream, and by the
/// time a line reaches here the bytes have been decoded as UTF-8 and the claim has been
/// honoured, so what remains is only a scalar the line grammar does not place. And it is
/// unspellable without inventing state: this function is the single copy of the line
/// grammar shared by all three line paths and it is handed a LINE, never a document
/// offset, while a per-line strip would accept a mark at the head of EVERY line, which no
/// reading of any specification supports.
///
/// The two neighbours of the decision, both refused, neither by this arm:
///
/// * A **second consecutive** U+FEFF is a leading U+FEFF in its own right and meets the
///   same refusal — which it also would under the strip-exactly-one alternative.
/// * A **mid-line** U+FEFF standing alone between two tokens is refused one layer down,
///   as the `Word` it lawfully lexes into, because no position of an N-Triples/N-Quads
///   statement admits a bare word. That has nothing to do with byte order marks and the
///   diagnostic does not pretend otherwise. A mid-line U+FEFF *adjacent to or inside* a
///   token is a different thing entirely — it is part of that name, IRI or literal, and
///   it parses.
fn check_line_columns(raw: &str, line: u64) -> Result<(), RdfDiagnostic> {
    if raw.len() >= u32::MAX as usize {
        Position::column_after(raw).map_err(|error| {
            RdfDiagnostic::from_native_cause("native-codec-limit", error)
                .with_location(RdfLocation::default().with_line(line))
        })?;
    }
    Ok(())
}

fn parse_one_line(
    raw: &str,
    allow_graph: bool,
    lineno: u64,
    base: &BaseScope,
    syntax: SyntaxProfile,
) -> Result<Option<Statement>, RdfDiagnostic> {
    check_line_columns(raw, lineno)?;
    let line = terminals::trim_ws(raw);
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }
    if line.starts_with(BYTE_ORDER_MARK) {
        return Err(err_at(
            "line begins with U+FEFF ZERO WIDTH NO-BREAK SPACE (the UTF-8 byte order \
             mark, bytes EF BB BF). It is a lawful PN_CHARS_BASE scalar INSIDE a token, \
             but no production of the N-Triples / N-Quads line grammar names a byte order \
             mark: a statement begins at an IRIREF `<` or a blank node label `_:`, a \
             comment at `#`, and WS is #x20 | #x9 | #xD | #xA. Remove the mark",
            lineno,
            column_in_raw(raw, 0),
        ));
    }
    let tokens = tokenize(line).map_err(|e| {
        let col = e.byte_offset().map_or(1, |at| column_in_raw(raw, at));
        super::syntax::with_parse_cause(err_at(e.to_string(), lineno, col), e)
    })?;
    // N-Triples and N-Quads [4] and [5] require case-sensitive VERSION
    // followed by exactly one short double-quoted string and no dot.
    if matches!(token_at(&tokens, 0), Some(Token::Word("VERSION"))) {
        if syntax == SyntaxProfile::Rdf11 {
            return Err(RdfProduction::VersionDirective
                .at(lineno, column_in_raw(raw, 0))
                .into());
        }
        if tokens.len() == 2
            && matches!(token_at(&tokens, 1), Some(Token::StringLit(_)))
            && line[tokens[1].start..].starts_with('"')
            && !line[tokens[1].start..].starts_with("\"\"\"")
        {
            return Ok(None);
        }
        return Err(err_at(
            "VERSION requires one short double-quoted string",
            lineno,
            column_in_raw(raw, 0),
        ));
    }
    if syntax == SyntaxProfile::Rdf11 {
        for (index, span) in tokens.iter().enumerate() {
            let production = match token_at(&tokens, index) {
                Some(Token::TripleOpen) => RdfProduction::TripleTerm,
                Some(Token::LongStringLit(_)) => RdfProduction::LineLiteral,
                Some(Token::StringLit(_)) if !line[span.start..].starts_with('"') => {
                    RdfProduction::LineLiteral
                }
                Some(Token::LangTag(tag)) if tag.contains("--") => RdfProduction::BaseDirection,
                _ => continue,
            };
            return Err(production.at(lineno, column_in_raw(raw, span.start)).into());
        }
    }
    let mut cursor = TokenCursor::new(tokens, raw, lineno, base);
    // A well-formed line holds three or four terms: reserve once, no regrowth.
    let mut nodes = Vec::with_capacity(4);
    while !cursor.at_statement_end() {
        nodes.push(cursor.term()?);
    }
    cursor.expect_dot()?;
    cursor.expect_exhausted()?;
    let valid_len = if allow_graph {
        nodes.len() == 3 || nodes.len() == 4
    } else {
        nodes.len() == 3
    };
    if !valid_len {
        return Err(err_at(
            format!(
                "expected {} terms, got {}",
                if allow_graph { "3 or 4" } else { "3" },
                nodes.len(),
            ),
            lineno,
            column_in_raw(raw, 0),
        ));
    }
    validate_statement(&nodes, lineno, column_in_raw(raw, 0))?;
    Ok(Some(nodes))
}

/// Consume the token at `*pos`, MOVING it out of the owned buffer (a cheap
/// `Token::Dot` placeholder is left behind) and advancing `*pos`. Every token
/// reader here advances monotonically and looks only at `*pos` and beyond, so
/// a consumed position is never read again.
fn take_token<'a>(tokens: &mut [Spanned<'a>], pos: &mut usize) -> Option<Token<'a>> {
    let token = tokens
        .get_mut(*pos)
        .map(|spanned| std::mem::replace(&mut spanned.token, Token::Dot));
    if token.is_some() {
        *pos += 1;
    }
    token
}

/// The token at `pos` of a lexed statement or document, if the cursor has not run
/// past its end: the one lookahead the line cursor and the document parser share.
fn token_at<'t, 'a>(tokens: &'t [Spanned<'a>], pos: usize) -> Option<&'t Token<'a>> {
    tokens.get(pos).map(|spanned| &spanned.token)
}

/// A cursor over one line's lexer tokens, parsing N-Triples/N-Quads terms.
///
/// The cursor OWNS its token buffer (discarded after the line is parsed), so
/// [`bump`](Self::bump) can MOVE each consumed token out instead of deep-cloning
/// its `String` payload.
struct TokenCursor<'a> {
    tokens: Vec<Spanned<'a>>,
    pos: usize,
    raw: &'a str,
    lineno: u64,
    /// The base in scope, carried for the DIAGNOSTIC only. This grammar admits no
    /// relative reference, so the base is never applied — but a refusal that cannot see
    /// it can only say "no base IRI is in scope", which is false whenever the caller
    /// supplied one.
    base: &'a BaseScope,
}

impl<'a> TokenCursor<'a> {
    fn new(tokens: Vec<Spanned<'a>>, raw: &'a str, lineno: u64, base: &'a BaseScope) -> Self {
        Self {
            tokens,
            pos: 0,
            raw,
            lineno,
            base,
        }
    }

    /// 1-based column of the current token (or, past the end, just after the last
    /// token), rebased onto the untrimmed source line.
    fn col(&self) -> u32 {
        let off = self
            .tokens
            .get(self.pos)
            .map(|s| s.start)
            .or_else(|| self.tokens.last().map(|s| s.end))
            .unwrap_or(0);
        column_in_raw(self.raw, off)
    }

    fn peek(&self) -> Option<&Token<'a>> {
        token_at(&self.tokens, self.pos)
    }

    /// Consume the current token, MOVING it out of the owned buffer (a cheap
    /// `Token::Dot` placeholder is left behind; the cursor never re-reads a
    /// consumed position — `peek` looks only at `pos`, which has advanced).
    fn bump(&mut self) -> Option<Token<'a>> {
        take_token(&mut self.tokens, &mut self.pos)
    }

    /// True at the statement terminator `.` or the end of the token stream.
    fn at_statement_end(&self) -> bool {
        matches!(self.peek(), None | Some(Token::Dot))
    }

    /// Refuse anything left in the token stream after the statement terminator.
    ///
    /// > `ntriplesDoc ::= triple? (EOL triple?)* EOL?`
    ///
    /// — RDF 1.2 N-Triples §2.2: a `triple` is followed by `EOL`, never by another
    /// `triple` on the same line. The tokenizer has already eaten any trailing comment
    /// (a `#` outside a token runs to end of line and produces no token) and all `WS`, so
    /// a leftover token here is real content the grammar cannot place.
    ///
    /// The diagnostic names the token and its column because the two ways to arrive here
    /// are both typos a user must SEE to fix: a second statement crammed onto the line,
    /// and a stray `.` that ended the statement early (`<s> <p> <o>. <g> .`). Returning
    /// `Ok` instead — which is what this function replaced — threw the remainder away.
    fn expect_exhausted(&self) -> Result<(), RdfDiagnostic> {
        match self.peek() {
            None => Ok(()),
            Some(token) => Err(err_at(
                format!(
                    "unexpected token {token:?} after the statement terminator '.'; a \
                     line of this grammar holds at most one statement (`ntriplesDoc ::= \
                     triple? (EOL triple?)* EOL?`), so a second statement must begin on \
                     its own line"
                ),
                self.lineno,
                self.col(),
            )),
        }
    }

    /// Consume the statement terminator, which is not optional.
    ///
    /// > `ntriplesDoc ::= triple? (EOL triple?)* EOL?`
    /// >
    /// > `triple ::= subject predicate object '.'`
    ///
    /// — RDF 1.2 N-Triples §2.2 (N-Quads §2.2 spells `quad ::= subject predicate object`
    /// `graphLabel? '.'`). The `'.'` is a literal inside `triple`, not an optional
    /// trailing element of `ntriplesDoc`: what `ntriplesDoc` makes optional is the
    /// `triple` itself and the final `EOL`, so a line that HAS a subject, predicate and
    /// object has a `'.'` too. There is no production in this family under which
    /// `<s> <p> <o>` alone is a statement.
    ///
    /// # This used to accept the terminator's ABSENCE
    ///
    /// The match arm read `Some(Token::Dot) | None => Ok(())`, so running off the end of
    /// the token stream was as good as finding the dot. Nothing was dropped and nothing
    /// was misparsed — the three terms still became the triple the author meant — which
    /// is exactly why it survived: the defect is pure over-acceptance, a document this
    /// grammar does not define being read as though it did, and it only ever shows up
    /// when the file moves to a conforming parser that refuses it.
    ///
    /// # What is NOT refused
    ///
    /// [`parse_one_line`] returns before a cursor is built for a line that is empty or
    /// comment-only after `WS` trimming, and `trim_ws` removes a trailing `#xD`, so none
    /// of a blank final line, a comment-only final line, a file with no final newline, or
    /// a file whose last line ends in a bare `\r` reaches this function at all. A quad's
    /// `graphLabel` is consumed by the term loop before it, so `<s> <p> <o> <g> .`
    /// arrives here at the dot like any triple.
    fn expect_dot(&mut self) -> Result<(), RdfDiagnostic> {
        let col = self.col();
        match self.bump() {
            Some(Token::Dot) => Ok(()),
            None => Err(err_at(
                "the statement terminator '.' is missing: `triple ::= subject predicate \
                 object '.'` (RDF 1.2 N-Triples §2.2) ends every statement with a '.', \
                 and the line ended without one"
                    .to_owned(),
                self.lineno,
                col,
            )),
            other => Err(err_at(
                format!("expected '.' terminator, found {other:?}"),
                self.lineno,
                col,
            )),
        }
    }

    /// Parse nested quoted terms with admitted continuation storage.
    fn term(&mut self) -> Result<Node, RdfDiagnostic> {
        #[derive(Clone, Copy)]
        enum Step {
            Enter,
            Close,
        }
        let mut steps: WorkList<Step, 16> = WorkList::new();
        let mut answers = Vec::new();
        let mut admission = Resident;
        let mut memory = Memory::new(&mut admission);
        let result = (|| {
            steps.try_push_admitted(Step::Enter, &mut memory)?;
            while let Some(step) = steps.pop() {
                let node = match step {
                    Step::Enter if self.peek() == Some(&Token::TripleOpen) => {
                        self.expect(&Token::TripleOpen)?;
                        self.expect(&Token::LParen)?;
                        steps.try_push_admitted(Step::Close, &mut memory)?;
                        for _ in 0..3 {
                            steps.try_push_admitted(Step::Enter, &mut memory)?;
                        }
                        continue;
                    }
                    Step::Enter => {
                        let node = self.atomic_term()?;
                        // This cursor is the resident convenience lane. Register
                        // its resident scalar ownership before consuming it below.
                        memory.add_bytes(node_owned_bytes(&node)?)?;
                        node
                    }
                    Step::Close => {
                        self.expect(&Token::RParen)?;
                        self.expect(&Token::TripleClose)?;
                        let o = answers.pop().expect("quoted object was parsed");
                        let p = answers.pop().expect("quoted predicate was parsed");
                        let s = answers.pop().expect("quoted subject was parsed");
                        triple_node_with_memory(s, p, o, &mut memory)?
                    }
                };
                memory.push(&mut answers, node)?;
            }
            Ok(answers.pop().expect("the complete term was parsed"))
        })();
        let frames = steps.release_admitted(&mut memory);
        let nodes = release_nodes_with_memory(answers, &mut memory);
        let cleanup = frames.and(nodes);
        match (result, cleanup) {
            (Err(original), _) => Err(original),
            (Ok(node), Ok(())) => Ok(node),
            (Ok(_), Err(cause)) => Err(cause.into()),
        }
    }

    fn atomic_term(&mut self) -> Result<Node, RdfDiagnostic> {
        match self.peek() {
            Some(Token::Iri(_)) => {
                let col = self.col();
                let Some(Token::Iri(value)) = self.bump() else {
                    unreachable!()
                };
                Ok(Node::Iri(absolute_iri_by_grammar(
                    &value,
                    self.base,
                    self.lineno,
                    col,
                )?))
            }
            Some(Token::BlankNodeLabel(_)) => {
                let Some(Token::BlankNodeLabel(label)) = self.bump() else {
                    unreachable!()
                };
                Ok(Node::Bnode(label.to_owned()))
            }
            Some(Token::StringLit(_) | Token::LongStringLit(_)) => self.literal(),
            other => Err(err_at(
                format!("unexpected token {other:?}"),
                self.lineno,
                self.col(),
            )),
        }
    }

    /// A string literal with an optional `@lang[--dir]` tag or `^^<datatype>`.
    fn literal(&mut self) -> Result<Node, RdfDiagnostic> {
        let Some(Token::StringLit(value) | Token::LongStringLit(value)) = self.bump() else {
            unreachable!()
        };
        let mut lang = None;
        let mut direction = None;
        let mut datatype = None;
        match self.peek() {
            Some(Token::LangTag(_)) => {
                let col = self.col();
                let Some(Token::LangTag(raw)) = self.bump() else {
                    unreachable!()
                };
                let (base, dir) = split_lang_direction(raw, self.lineno, col)?;
                // N-Triples / N-Quads: the one codec profile, which is also what
                // the Turtle / TriG parser below applies. Its §2.1 length
                // ceiling is what refuses `ntriples-langdir-bad-4`
                // (`@cantbethislong`); see `validate_language_tag` for why the
                // two parsers must not draw different acceptance languages.
                validate_language_tag(&base, self.lineno, col)?;
                lang = Some(base);
                direction = dir;
            }
            Some(Token::HatHat) => {
                self.bump();
                let col = self.col();
                let Some(Token::Iri(iri)) = self.bump() else {
                    return Err(err_at("datatype must be an IRI", self.lineno, col));
                };
                absolute_iri_by_grammar(&iri, self.base, self.lineno, col)?;
                if matches!(iri.as_ref(), RDF_LANG_STRING | RDF_DIR_LANG_STRING) {
                    return Err(err_at(
                        "literal cannot explicitly use the RDF language-string datatype",
                        self.lineno,
                        col,
                    ));
                }
                datatype = Some(iri.into_owned());
            }
            _ => {}
        }
        Ok(Node::Literal {
            value: value.into_owned(),
            lang,
            direction,
            datatype,
        })
    }

    fn expect(&mut self, token: &Token<'a>) -> Result<(), RdfDiagnostic> {
        if self.peek() == Some(token) {
            self.pos += 1;
            Ok(())
        } else {
            Err(err_at(
                format!("expected {token:?}, found {:?}", self.peek()),
                self.lineno,
                self.col(),
            ))
        }
    }
}

/// Split an N-Quads language tag into `(language, direction)`: `ar--rtl` →
/// `("ar", Some("rtl"))`; a plain `en` → `("en", None)`. A `--ltr`/`--rtl` suffix is
/// the RDF 1.2 base-direction marker; any other `--`-suffix is rejected, mirroring
/// purrdf-gts.
fn split_lang_direction(
    raw: &str,
    line_no: u64,
    column: u32,
) -> Result<(String, Option<String>), RdfDiagnostic> {
    split_lang_direction_with_memory(raw, line_no, column, &mut Memory::new(&mut Resident))
        .map_err(|cause| resident_error(ControlledError::Native(cause)))
}

fn split_lang_direction_with_memory<A: Admission + ?Sized>(
    raw: &str,
    line: u64,
    column: u32,
    memory: &mut Memory<'_, A>,
) -> Result<(String, Option<String>), NativeParseError> {
    memory.admission_mut().checkpoint(0)?;
    let split = if !memory.admission().progress_enabled() {
        raw.rsplit_once("--").map(|(base, _)| base.len())
    } else {
        let mut end = raw.len();
        let mut found = None;
        while end > 1 {
            let mut start = end.saturating_sub(256);
            while !raw.is_char_boundary(start) {
                start += 1;
            }
            memory.admission_mut().checkpoint(1)?;
            if let Some((base, _)) = raw[start..end].rsplit_once("--") {
                found = Some(start + base.len());
                break;
            }
            if start == 0 {
                break;
            }
            // Preserve a possible delimiter across the extent boundary. The
            // single overlapped hyphen is ASCII, so both slices remain UTF-8.
            end = start + usize::from(raw.as_bytes()[start] == b'-');
        }
        found
    };
    if let Some(split) = split {
        let (base, dir) = (&raw[..split], &raw[split + 2..]);
        if crate::RdfTextDirection::from_str_token(dir).is_none() || base.is_empty() {
            return Err(NativeParseError::Diagnostic(parser_diagnostic_with_memory(
                &"invalid literal base direction",
                line,
                column,
                memory,
            )?));
        }
        Ok((
            memory.string_with_progress(base)?,
            Some(memory.string_with_progress(dir)?),
        ))
    } else {
        Ok((memory.string_with_progress(raw)?, None))
    }
}

// ───────────────────────────────────────────────────────────────────────────────
// Term validation (positional + IRI/lang shape), mirroring the prior purrdf-gts parser
// ───────────────────────────────────────────────────────────────────────────────

/// Resolve an IRI for a grammar that admits NO relative reference, after
/// UCHAR-decoding.
///
/// The N-Triples/N-Quads IRIREF grammar is `'<' ([^#x00-#x20<>"{}|^`\] | UCHAR)* '>'`:
/// a character is forbidden as a RAW byte but PERMITTED by the production when spelled
/// as a `UCHAR` escape. The lexer ([`tokenize`]) enforces the raw-byte half — its IRIREF
/// scan STOPS at a raw `#x00-#x20` (every C0 control and the SPACE) or one of the nine
/// reserved delimiters ``< > " { } | ^ ` \`` — and decodes every `\u`/`\U` escape, so by
/// the time a value reaches here every otherwise-forbidden character it carries came from
/// a UCHAR. That exclusion set is exactly the production's and no larger: a raw U+00A0 or
/// U+3000 is `ucschar`, is lawful in an `IRIREF` body, and passes through to this check.
///
/// A UCHAR lifts the LEXER's restriction, not the IRI's. RDF Concepts §3.2 requires the
/// term to be an RFC-3987 IRI, and an escape is a SPELLING of a code point rather than a
/// licence for one, so validation runs the RFC-3987 grammar over the DECODED value. That
/// splits the escapes in two, and the split is the whole point of doing it here:
///
/// * A `ucschar` code point is legal in an IRI and must SURVIVE, however it was spelled.
///   W3C RDFC-1.0 `test060` (`tests/fixtures/rdfc/test060-in.nq`) carries `<urn:ex:\u00a0>`
///   (NO-BREAK SPACE) and `<urn:ex:\u221e>` (INFINITY), and its canonical form keeps the
///   decoded character — so this check must NOT reject them. Note `\u00a0` is NOT U+0020;
///   reading it as one is what makes this pair look like a contradiction.
/// * A code point OUTSIDE that grammar stays illegal however it was spelled. `\u0020`
///   (SPACE) and `\u003c` (`<`) decode to characters the IRI grammar does not admit, and
///   are refused with `iri-disallowed-char` exactly as their raw forms are — the prior
///   scheme-only check let both through and interned an un-serializable term.
///
/// Both directions are pinned by `uchar_escapes_are_validated_against_the_decoded_iri`
/// in `crates/rdf/tests/relative_iri_base.rs`; neither may drift without reddening it.
///
/// This routes through [`BaseScope::resolve_absolute_only`], so a relative reference
/// reports `iri-not-absolute-by-grammar` — the code that says "supplying a base will
/// not help" — instead of the generic parse error the hand-rolled scheme check gave.
/// The base is never APPLIED, because none may be applied to these grammars.
///
/// It is nonetheless the caller's REAL scope, not a locally minted empty one. The two
/// resolve identically — `resolve_absolute_only` returns `Err` for a relative reference
/// whatever is in scope — but they DIAGNOSE differently, and the empty stand-in
/// diagnosed a lie: a user who ran `purrdf convert --from ntriples --base http://…/`
/// was told "no base IRI is in scope" about a base they had just supplied and which was
/// threaded all the way down to this frame. The message now names the base and says it
/// is deliberately not applied here, which is the fact the user needs.
fn absolute_iri_by_grammar(
    value: &str,
    base: &BaseScope,
    line_no: u64,
    column: u32,
) -> Result<Iri, RdfDiagnostic> {
    base.resolve_absolute_only(value)
        .map_err(|e| iri_err_at(e, line_no, column))
}

/// Validate the language part of an `@lang[--dir]` tag.
///
/// The judgement is [`purrdf_iri::langtag`]'s — NOT a transcription of it. The
/// hand-rolled predicate this replaced had drifted into its own dialect
/// (1-character primary subtags, unbounded subtag counts, no grammar beyond
/// "alphanumeric"), which accepted `e` and `en-US-abc`; the module accepts
/// exactly the grammar the named profile draws and nothing else.
///
/// The failure keeps the language tag's own line/column and, following
/// [`iri_err_at`], reports the module's
/// [`langtag::LanguageTagError::diagnostic_code`] rather than the generic parse
/// code, so the user is told *which* production refused instead of only that
/// something did.
///
/// # Why the profile is not a parameter
///
/// Both parsers in this file reach here, and they are held to the SAME grammar
/// — [`langtag::Profile::ConcreteSyntaxLangtagBounded`], the one profile every
/// codec in this crate names. That is not tidiness, it is correctness: every
/// serializer writes a
/// dataset's language tag out verbatim, so a tag one codec accepts is a tag
/// another codec is handed. Two acceptance languages across four codecs means
/// the workspace writes files it cannot read back, which is exactly what
/// happened when the line parser was held to RFC 5646 §2.1 and the document
/// parser to the bare `LANGTAG` terminal: `"a"@fr-be-fbcl` parsed from Turtle,
/// serialized to N-Quads, and then failed to re-parse.
///
/// The one profile has to carry both codecs' obligations at once, and it does:
///
/// * the N-Triples / N-Quads conformance corpus requires
///   `ntriples-langdir-bad-4` (`"Hello"@cantbethislong`, a bare
///   fourteen-character subtag) to be REFUSED, which the §2.1 eight-character
///   ceiling does;
/// * the vendored shexTest vectors carry `"ab"@en-fr-jura` and
///   `"septante"@fr-be-fbcl`, read as `text/turtle` by the ShEx
///   validation-conformance harness and neither well-formed under §2.1
///   (`jura` and `fbcl` are four alphabetic characters, and `variant` admits
///   four characters only when the first is a DIGIT), which the `LANGTAG`
///   terminal takes;
/// * this workspace's own fixtures and a downstream project's literals carry
///   `@x-purrdf-afrikaans` and an `x-<project>-<language name>` family that
///   routinely runs past the eight-character private-use cap, which the
///   private-use relaxation takes.
///
/// The ceiling is a LENGTH bound and the terminal is a SHAPE bound, so the two
/// compose rather than conflict. Genuine garbage is still refused on every
/// path: `@1`, `@-`, `@9-9` and `@en-` are refused from Turtle, TriG,
/// N-Triples and N-Quads alike.
struct LanguageTagMessage<'a> {
    tag: &'a str,
    error: purrdf_iri::langtag::LanguageTagError,
}
impl std::fmt::Display for LanguageTagMessage<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "invalid language tag {:?}: {}",
            purrdf_lex::text_out::Quoted(self.tag),
            self.error
        )
    }
}

fn validate_language_tag(tag: &str, line_no: u64, column: u32) -> Result<(), RdfDiagnostic> {
    check_language_tag(tag, |error| {
        LanguageTagMessage { tag, error: *error }.to_string()
    })
    .map_err(|diagnostic| {
        diagnostic.with_location(RdfLocation {
            line: Some(line_no),
            column: Some(column),
            ..RdfLocation::default()
        })
    })
}

fn node_is(node: &Node, kinds: &[fn(&Node) -> bool]) -> bool {
    kinds.iter().any(|p| p(node))
}

fn is_iri(node: &Node) -> bool {
    matches!(node, Node::Iri(_))
}
fn is_bnode(node: &Node) -> bool {
    matches!(node, Node::Bnode(_))
}
fn is_literal(node: &Node) -> bool {
    matches!(node, Node::Literal { .. })
}

/// A subject position — asserted, or nested inside a triple term — is an IRI or a
/// blank node in the RDF 1.2 term model, with no per-syntax variation: N-Triples and
/// N-Quads read the same terms, one of them merely carries a fourth (graph) slot.
fn validate_subject(node: &Node, line_no: u64, column: u32) -> Result<(), RdfDiagnostic> {
    if node_is(node, &[is_iri, is_bnode]) {
        return Ok(());
    }
    Err(err_at("invalid subject term", line_no, column))
}

fn validate_predicate(node: &Node, line_no: u64, column: u32) -> Result<(), RdfDiagnostic> {
    if is_iri(node) {
        Ok(())
    } else {
        Err(err_at("predicate must be IRI", line_no, column))
    }
}

/// An object position — asserted, or nested inside a triple term — admits every term
/// kind, and a triple term there carries the term model down into its own components.
/// This is the ONLY position RDF 1.2 nests a triple term in.
fn validate_object(mut node: &Node, line_no: u64, column: u32) -> Result<(), RdfDiagnostic> {
    while let Node::Triple(s, p, o, _) = node {
        validate_subject(s, line_no, column)?;
        validate_predicate(p, line_no, column)?;
        node = o;
    }
    if node_is(node, &[is_iri, is_bnode, is_literal]) {
        Ok(())
    } else {
        Err(err_at("invalid object term", line_no, column))
    }
}

fn validate_statement(nodes: &[Node], line_no: u64, column: u32) -> Result<(), RdfDiagnostic> {
    validate_subject(&nodes[0], line_no, column)?;
    validate_predicate(&nodes[1], line_no, column)?;
    validate_object(&nodes[2], line_no, column)?;
    if let Some(graph_name) = nodes.get(3)
        && !node_is(graph_name, &[is_iri, is_bnode])
    {
        return Err(err_at("invalid graph name term", line_no, column));
    }
    Ok(())
}

// ───────────────────────────────────────────────────────────────────────────────
// Turtle / TriG (prefixes, base, collections, BNPL, quoted/reifying triples)
// ───────────────────────────────────────────────────────────────────────────────

type ParserInitializationRefusal<'ctx, A, C> = (
    TextError<<C as Progress>::Error>,
    ParserContext<'ctx, A, C>,
    BaseScope,
);

/// A recursive-descent Turtle/TriG parser over the sparql-algebra token stream. It
/// emits the SAME flat statement list (subject/predicate/object[/graph] `Node`s) the
/// purrdf-gts Turtle/TriG parser produced before lowering through `from_nquads`'s
/// `build_gts`, so the resulting [`SerGraph`] is byte-identical.
struct DocParser<'a, 'c, 'ctx, S: SpanCollector, A: Admission = Resident, C: Progress = Unmetered> {
    tokens: Vec<Spanned<'a>>,
    pos: usize,
    /// Declared prefix → its namespace, ALREADY RESOLVED against the base that was in
    /// force when the `@prefix` was read (Turtle §4.4). Resolving at declaration time
    /// rather than at use time is what makes `p:x` denote one IRI for the whole
    /// document even if a later `@base` rebinds.
    prefixes: OrderedTable<String, String>,
    /// Every prefix a `@prefix` / `PREFIX` directive of THIS document declared, bound
    /// to the resolved namespace its LAST declaration gave it.
    ///
    /// Kept apart from [`Self::prefixes`] because that table is seeded with the
    /// parser's own `rdf:` convenience binding, which the document never declared:
    /// reporting it would hand a consumer a prefix the source text does not contain.
    /// Native ordered storage keeps the report sorted by label, with a
    /// redeclaration replacing the earlier binding rather than appearing twice.
    declared_prefixes: OrderedTable<String, String>,
    /// The stack of base IRIs in scope. Empty means no base at all, which is a
    /// first-class state: it is not an error until a relative reference needs one.
    base: BaseScope,
    /// The vocabulary IRIs the Turtle grammar itself mints (`a`, collection cells,
    /// the reification predicate). Parsed ONCE here rather than at each use, so the
    /// per-collection-item and per-annotation emit paths pay a clone, exactly as they
    /// paid a `to_owned()` before.
    rdf_type: Iri,
    rdf_first: Iri,
    rdf_rest: Iri,
    rdf_nil: Iri,
    rdf_reifies: Iri,
    bnode_counter: usize,
    allow_named_graphs: bool,
    statements: Vec<Statement>,
    named_graphs: Vec<Node>,
    src: &'a str,
    /// Opt-in subject-position sink. For `NoSpans` this is a ZST and every use is
    /// dead code under monomorphization.
    collector: &'c mut S,
    /// Legacy subject positions are saved before a production advances, so
    /// generated statements can inherit that same position without rewinding.
    subject_position: Position,
    /// The native forward location cursor scans each traversed source extent
    /// once, including repeated term lookups on one long line.
    position_cursor: purrdf_iri::PositionCursor<'a>,
    source: SourceOccurrences,
    context: ParserContext<'ctx, A, C>,
}

#[cfg(test)]
impl<'a, 'c, S: SpanCollector> DocParser<'a, 'c, '_, S> {
    fn new(
        text: &'a str,
        base: BaseScope,
        allow_named_graphs: bool,
        collector: &'c mut S,
    ) -> Result<Self, RdfDiagnostic> {
        Self::new_in_context(
            text,
            base,
            allow_named_graphs,
            collector,
            RunContext::new(Resident, Unmetered),
        )
        .map_err(|(cause, _context, _base)| resident_error(cause))
    }

    #[cfg(test)]
    fn parse(&mut self) -> Result<Vec<Statement>, RdfDiagnostic> {
        let result = self.parse_controlled().map_err(resident_error);
        self.collector
            .finish_sources(std::mem::take(&mut self.source));
        result
    }
}

impl<'a, 'c, 'ctx, S: SpanCollector, A: Admission, C: Progress> DocParser<'a, 'c, 'ctx, S, A, C> {
    /// The supplied base already belongs to `context` for controlled execution.
    /// Initialization failures return that same account alongside the original
    /// failure, after all unpublished constructor locals have been destroyed.
    #[expect(
        clippy::result_large_err,
        reason = "Initialization refusal returns the original context, base and cause without allocating an error carrier."
    )]
    fn new_in_context(
        text: &'a str,
        base: BaseScope,
        allow_named_graphs: bool,
        collector: &'c mut S,
        context: impl Into<ParserContext<'ctx, A, C>>,
    ) -> Result<Self, ParserInitializationRefusal<'ctx, A, C>> {
        let mut context = context.into();
        let prepared = (|| {
            context.charge(0)?;
            let mut prefixes = OrderedTable::default();
            context.memory(|memory| {
                let prefix = memory.string_with_progress("rdf")?;
                let namespace = memory.string_with_progress(RDF_NS)?;
                insert_prefix_with_memory(&mut prefixes, prefix, namespace, memory)
            })?;
            let rdf_type = context.iri(0, 0, |memory| {
                purrdf_iri::parse_with_memory(RDF_TYPE, memory)
            })?;
            let rdf_first = context.iri(0, 0, |memory| {
                purrdf_iri::parse_with_memory(RDF_FIRST, memory)
            })?;
            let rdf_rest = context.iri(0, 0, |memory| {
                purrdf_iri::parse_with_memory(RDF_REST, memory)
            })?;
            let rdf_nil = context.iri(0, 0, |memory| {
                purrdf_iri::parse_with_memory(RDF_NIL, memory)
            })?;
            let rdf_reifies = context.iri(0, 0, |memory| {
                purrdf_iri::parse_with_memory(RDF_REIFIES, memory)
            })?;
            Ok((
                prefixes,
                rdf_type,
                rdf_first,
                rdf_rest,
                rdf_nil,
                rdf_reifies,
            ))
        })();
        match prepared {
            Err(cause) => Err((cause, context, base)),
            Ok((prefixes, rdf_type, rdf_first, rdf_rest, rdf_nil, rdf_reifies)) => Ok(Self {
                tokens: Vec::new(),
                pos: 0,
                prefixes,
                declared_prefixes: OrderedTable::default(),
                base,
                rdf_type,
                rdf_first,
                rdf_rest,
                rdf_nil,
                rdf_reifies,
                bnode_counter: 0,
                allow_named_graphs,
                statements: Vec::new(),
                named_graphs: Vec::new(),
                src: text,
                collector,
                subject_position: Position {
                    line: 1,
                    column: 1,
                    byte_offset: 0,
                },
                position_cursor: purrdf_iri::PositionCursor::new(text),
                source: SourceOccurrences::default(),
                context,
            }),
        }
    }

    fn release_token_text(&mut self, text: Cow<'_, str>) -> Result<(), TextError<C::Error>> {
        if let Cow::Owned(text) = text {
            self.context.release(|memory| memory.release_string(text))?;
        }
        Ok(())
    }

    fn release_node(&mut self, node: DocNode) -> Result<(), TextError<C::Error>> {
        self.context
            .release(|memory| release_node_with_memory(node.value, memory))
    }

    fn previous_end(&self) -> usize {
        self.pos
            .checked_sub(1)
            .and_then(|index| self.tokens.get(index))
            .map_or_else(|| self.cur_off(), |token| token.end)
    }

    fn source_origin(
        &mut self,
        kind: SourceOriginKind,
        components: Option<[SourceOriginId; 3]>,
    ) -> Result<Option<SourceOriginId>, TextError<C::Error>> {
        if !S::ENABLED {
            return Ok(None);
        }
        self.context
            .memory(|memory| {
                push_source_origin_with_memory(&mut self.source, kind, components, memory)
            })
            .map(Some)
    }

    fn source_reference(
        &mut self,
        node: DocNodeRef<'_>,
    ) -> Result<Option<SourceOriginId>, TextError<C::Error>> {
        let Some(origin) = node.origin else {
            return Ok(None);
        };
        if !node.inherited {
            return Ok(Some(origin));
        }
        self.inherited_origin(origin).map(Some)
    }

    fn inherited_origin(
        &mut self,
        origin: SourceOriginId,
    ) -> Result<SourceOriginId, TextError<C::Error>> {
        self.context.memory(|memory| {
            purrdf_core::ir::try_fold_nested_with_memory(
                origin,
                &mut self.source,
                |source, origin, memory| {
                    let components = source
                        .origins
                        .get(origin.0)
                        .ok_or(StorageError::SizeOverflow)?
                        .components;
                    Ok(match components {
                        Some([s, p, o]) => purrdf_core::ir::Nested::Triple(s, p, o),
                        None => purrdf_core::ir::Nested::Leaf(push_source_origin_with_memory(
                            source,
                            SourceOriginKind::Inherited { from: origin },
                            None,
                            memory,
                        )?),
                    })
                },
                |source, origin, s, p, o, memory| {
                    push_source_origin_with_memory(
                        source,
                        SourceOriginKind::Inherited { from: origin },
                        Some([s, p, o]),
                        memory,
                    )
                },
                |_, _, _| {},
                |cause, _| cause,
                memory,
            )
        })
    }

    fn written_node(&mut self, value: Node, start: usize) -> Result<DocNode, TextError<C::Error>> {
        let origin =
            self.source_origin(SourceOriginKind::Written(start..self.previous_end()), None)?;
        Ok(DocNode { value, origin })
    }

    fn generated_node(
        &mut self,
        value: Node,
        rule: SourceRule,
        anchor: std::ops::Range<usize>,
        inputs: [Option<SourceOriginId>; 4],
    ) -> Result<DocNode, TextError<C::Error>> {
        let origin = self.source_origin(
            SourceOriginKind::Generated {
                rule,
                anchor,
                inputs,
            },
            None,
        )?;
        Ok(DocNode { value, origin })
    }

    fn source_occurrence(
        &mut self,
        statement: Option<usize>,
        role: SourceRole,
        node: DocNodeRef<'_>,
    ) -> Result<Option<SourceOriginId>, TextError<C::Error>> {
        if let Some(origin) = self.source_reference(node)? {
            self.context.memory(|memory| {
                memory.push(
                    &mut self.source.occurrences,
                    SourceOccurrence {
                        statement,
                        role,
                        origin,
                    },
                )
            })?;
            return Ok(Some(origin));
        }
        Ok(None)
    }

    fn triple_node(
        &mut self,
        s: DocNode,
        p: DocNode,
        o: DocNode,
        kind: SourceOriginKind,
    ) -> Result<DocNode, TextError<C::Error>> {
        let components = match (s.origin, p.origin, o.origin) {
            (Some(s), Some(p), Some(o)) => Some([s, p, o]),
            _ => None,
        };
        let value = self
            .context
            .memory(|memory| triple_node_with_memory(s.value, p.value, o.value, memory))?;
        let origin = self.source_origin(kind, components)?;
        Ok(DocNode { value, origin })
    }

    /// Document byte offset of the current token (or the end of the last token past
    /// end-of-stream). Only called on the span-tracking path.
    fn cur_off(&self) -> usize {
        self.tokens
            .get(self.pos)
            .map(|s| s.start)
            .or_else(|| self.tokens.last().map(|s| s.end))
            .unwrap_or(0)
    }

    /// Takes `&mut self` rather than `self` so the caller keeps the parser afterwards and
    /// can read the [`base`](Self::base) the document's `@base` directives left in force.
    ///
    /// # A leading U+FEFF is refused BY NAME — the same verdict, a better diagnostic
    ///
    /// U+FEFF ZERO WIDTH NO-BREAK SPACE is a lawful `PN_CHARS_BASE` scalar (it sits in
    /// `[#xFDF0-#xFFFD]`), so `ex:a<FEFF>b`, `_:a<FEFF>b`, `<urn:ex:a<FEFF>b>` and
    /// `"x<FEFF>y"` all parse and MUST keep parsing. Being a name character is exactly
    /// why the mark used to produce an unusable refusal at the head of a document: the
    /// scanner dispatched it as a name before any arm could look at it, and the document
    /// came back as `unexpected token Some(Word("\u{feff}"))` — a message naming a token
    /// the author never typed.
    ///
    /// This arm changes no verdict. Such a document was already refused, because U+FEFF
    /// is not one of the bare words the Turtle/TriG grammar has (`PREFIX`, `BASE`,
    /// `VERSION`, `GRAPH`, `a`, `true`, `false`) and no other production opens there. It
    /// is refused the same way here, with the mark named and the remedy stated — the same
    /// treatment [`parse_one_line`] gives the N-Triples/N-Quads line paths, so all five
    /// text codecs now answer a byte order mark alike.
    ///
    /// **Stripping the mark was rejected**, for the reason spelled out at
    /// [`parse_one_line`]: no production of this family names a byte order mark, so
    /// stripping would be this parser inventing a production the specification does not
    /// have — and a mark is a claim about the ENCODING of a byte stream, already honoured
    /// by the time these scalars were decoded.
    ///
    /// The position is byte 0 of the document and nothing else. A byte order mark is only
    /// a byte order mark at the start of the stream; a U+FEFF anywhere else is either part
    /// of the name, IRI or literal it sits in (lawful, untouched) or a stray `Word`
    /// refused one layer down as the token it lawfully lexes into, which is not a byte
    /// order mark and is not called one.
    fn parse_controlled(&mut self) -> Result<Vec<Statement>, TextError<C::Error>> {
        self.context.charge(0)?;
        if self.src.starts_with(BYTE_ORDER_MARK) {
            return Err(parser_error(
                &mut self.context,
                "document begins with U+FEFF ZERO WIDTH NO-BREAK SPACE (the UTF-8 byte \
                 order mark, bytes EF BB BF). It is a lawful PN_CHARS_BASE scalar INSIDE \
                 a token, but no production of the Turtle/TriG grammar names a byte order \
                 mark: a statement begins at a directive (`@prefix`, `@base`, `PREFIX`, \
                 `BASE`), at a subject term (`<`, a prefixed name, `_:`, `[`, `(`) or — in \
                 TriG — at `GRAPH` or `{`, and WS is #x20 | #x9 | #xD | #xA. Remove the \
                 mark",
                1,
                1,
            ));
        }
        // Turtle/TriG admit a bare `/` in a prefixed-name local part (e.g.
        // `purrdf:report/shacl/sarif`), matching purrdf-gts leniency.
        // Turtle has no `/` operator, so this is unambiguous in term position;
        // the SPARQL `tokenize` keeps `/` as the property-path operator.
        self.context.charge(0)?;
        self.tokens = match self.context.tokenize(self.src) {
            Ok(tokens) => tokens,
            Err(ControlledError::Native(NativeParseError::Lexical { cause, .. })) => {
                let off = cause.byte_offset().unwrap_or(0);
                let position = self.position_at(off)?;
                return Err(ControlledError::Native(NativeParseError::Lexical {
                    cause,
                    line: position.line,
                    column: position.column,
                }));
            }
            Err(other) => return Err(other),
        };
        while self.peek().is_some() {
            self.context.charge(1)?;
            if self.try_directive()? {
                continue;
            }
            if self.eat_kw("GRAPH") {
                if !self.allow_named_graphs {
                    let (l, c) = self.loc()?;
                    return Err(parser_error(
                        &mut self.context,
                        "Turtle input cannot contain GRAPH blocks",
                        l,
                        c,
                    ));
                }
                let graph = self.term(None, 0)?;
                self.expect(&Token::LBrace)?;
                self.graph_block(Some(graph.as_ref()))?;
                self.release_node(graph)?;
                continue;
            }
            // TriG rule [3] admits a bare `wrappedGraph` — `{ … }` with no label — as a
            // block naming the default graph. It is not a term, so it must be taken
            // before the subject position below.
            if self.at(&Token::LBrace) {
                if !self.allow_named_graphs {
                    let (l, c) = self.loc()?;
                    return Err(parser_error(
                        &mut self.context,
                        "Turtle input cannot contain graph blocks",
                        l,
                        c,
                    ));
                }
                self.pos += 1;
                self.graph_block(None)?;
                continue;
            }
            if S::ENABLED {
                let offset = self.cur_off();
                self.subject_position = self.position_at(offset)?;
            }
            let first = self.term(None, 0)?;
            if self.eat(&Token::LBrace) {
                if !self.allow_named_graphs {
                    let (l, c) = self.loc()?;
                    return Err(parser_error(
                        &mut self.context,
                        "Turtle input cannot contain graph blocks",
                        l,
                        c,
                    ));
                }
                self.graph_block(Some(first.as_ref()))?;
            } else {
                self.statement_after_subject(first.as_ref(), None)?;
            }
            self.release_node(first)?;
        }
        Ok(std::mem::take(&mut self.statements))
    }

    fn require_rdf12(&mut self, production: RdfProduction) -> Result<(), TextError<C::Error>> {
        if self.context.syntax == SyntaxProfile::Rdf11 {
            let (line, column) = self.loc()?;
            return Err(NativeParseError::Syntax(production.at(line, column)).into());
        }
        Ok(())
    }

    /// Consume a `@prefix`/`@base`/`@version` or `PREFIX`/`BASE`/`VERSION` directive
    /// when present. Returns whether one was consumed.
    fn try_directive(&mut self) -> Result<bool, TextError<C::Error>> {
        // `@prefix` / `@base` / `@version` lex as a `LangTag` (the `@` form).
        if let Some(Token::LangTag(tag)) = self.peek() {
            match *tag {
                "prefix" => {
                    self.pos += 1;
                    self.prefix_directive(true)?;
                    return Ok(true);
                }
                "base" => {
                    self.pos += 1;
                    self.base_directive(true)?;
                    return Ok(true);
                }
                "version" => {
                    self.require_rdf12(RdfProduction::VersionDirective)?;
                    self.pos += 1;
                    self.version_string()?;
                    self.expect(&Token::Dot)?;
                    return Ok(true);
                }
                _ => {}
            }
        }
        if self.eat_kw("PREFIX") {
            self.prefix_directive(false)?;
            return Ok(true);
        }
        if self.eat_kw("BASE") {
            self.base_directive(false)?;
            return Ok(true);
        }
        if matches!(self.peek(), Some(Token::Word(word)) if word.eq_ignore_ascii_case("VERSION")) {
            self.require_rdf12(RdfProduction::VersionDirective)?;
            self.pos += 1;
            self.version_string()?;
            return Ok(true);
        }
        Ok(false)
    }

    /// `@prefix p: <ns> .` / `PREFIX p: <ns>`.
    ///
    /// Turtle §4.4 resolves the namespace against the base in force **when the
    /// directive is read**, and the binding is that resolved IRI from then on. Storing
    /// the raw text and resolving at use time instead — which this parser used to do —
    /// makes `p:x` denote two different IRIs on either side of a later `@base`, so the
    /// resolution happens here, once.
    fn prefix_directive(&mut self, require_dot: bool) -> Result<(), TextError<C::Error>> {
        let (prefix, _) = self.expect_prefix_ns()?;
        let (l, c) = self.loc()?;
        let raw = self.expect_iri_raw()?;
        let namespace = self.resolve_iri(&raw, l, c)?.into_text();
        self.context.release(|memory| memory.release_string(raw))?;
        self.context.memory(|memory| {
            let declared_prefix = memory.string_with_progress(&prefix)?;
            let declared_namespace = memory.string_with_progress(&namespace)?;
            insert_prefix_with_memory(
                &mut self.declared_prefixes,
                declared_prefix,
                declared_namespace,
                memory,
            )?;
            insert_prefix_with_memory(&mut self.prefixes, prefix, namespace, memory)
        })?;
        if require_dot {
            self.expect(&Token::Dot)?;
        } else {
            self.eat(&Token::Dot);
        }
        Ok(())
    }

    /// `@base <iri> .` / `BASE <iri>`.
    ///
    /// The directive itself MAY be relative, in which case Turtle §6.1 (chaining to
    /// RFC-3986 §5.1.1) resolves it against the base already in force, so a chain of
    /// directives composes. It is an error only when no base is in scope AND the
    /// directive is relative — there is then nothing to resolve against.
    fn base_directive(&mut self, require_dot: bool) -> Result<(), TextError<C::Error>> {
        let (l, c) = self.loc()?;
        let raw = self.expect_iri_raw()?;
        self.context.iri(l, c, |memory| {
            self.base
                .rebind_with_memory(&raw, BaseOrigin::Directive { line: l, column: c }, memory)
        })?;
        self.context.memory(|memory| memory.release_string(raw))?;
        if require_dot {
            self.expect(&Token::Dot)?;
        } else {
            self.eat(&Token::Dot);
        }
        Ok(())
    }

    /// A `VERSION`/`@version` argument: a **single-line** string literal, recorded only
    /// to be accepted and skipped. RDF 1.2 forbids a triple-quoted (`'''`/`"""`) long
    /// string here, so the raw span is checked and a long form is rejected (the lexer
    /// collapses both quote styles into one `StringLit`, so the source span is the only
    /// place the distinction survives).
    fn version_string(&mut self) -> Result<(), TextError<C::Error>> {
        let span = self.tokens.get(self.pos).map(|s| (s.start, s.end));
        let (l, c) = self.loc()?;
        match self.bump() {
            Some(Token::StringLit(value)) => {
                if let Some((start, _)) = span {
                    let raw = &self.src[start..];
                    if raw.starts_with("\"\"\"") || raw.starts_with("'''") {
                        return Err(parser_error(
                            &mut self.context,
                            "version directive needs a single-line string, found a triple-quoted string",
                            l,
                            c,
                        ));
                    }
                }
                self.release_token_text(value)?;
                Ok(())
            }
            other => Err(parser_error(
                &mut self.context,
                format_args!("version directive needs a string, found {other:?}"),
                l,
                c,
            )),
        }
    }

    /// A bare `prefix:` namespace (PNAME_NS); the local part must be empty.
    fn expect_prefix_ns(&mut self) -> Result<(String, String), TextError<C::Error>> {
        let (line, col) = self.loc()?;
        match self.bump() {
            Some(Token::PrefixedName(p, l)) if l.is_empty() => self.context.memory(|memory| {
                Ok((
                    memory.string_with_progress(p)?,
                    take_text_with_memory(l, memory)?,
                ))
            }),
            other => Err(parser_error(
                &mut self.context,
                format_args!("expected a prefix namespace, found {other:?}"),
                line,
                col,
            )),
        }
    }

    /// An IRIREF, returned UNRESOLVED (for `@prefix`/`@base` targets). The lexer has
    /// already UCHAR-decoded it.
    fn expect_iri_raw(&mut self) -> Result<String, TextError<C::Error>> {
        let (l, c) = self.loc()?;
        match self.bump() {
            Some(Token::Iri(s)) => self
                .context
                .memory(|memory| take_text_with_memory(s, memory)),
            other => Err(parser_error(
                &mut self.context,
                format_args!("expected an IRIREF, found {other:?}"),
                l,
                c,
            )),
        }
    }

    /// Bound the remaining recursive document productions. Iterative quoted and
    /// reifying term frames carry the enclosing document depth unchanged.
    fn descend(&mut self, depth: usize) -> Result<usize, TextError<C::Error>> {
        if depth >= MAX_PARSE_NESTING_DEPTH {
            let (line, column) = self.loc()?;
            return Err(self.context.diagnostic(|memory| {
                crate::nesting::nesting_too_deep_with_memory(line, column, memory)
            }));
        }
        Ok(depth + 1)
    }

    fn term(
        &mut self,
        graph: Option<DocNodeRef<'_>>,
        depth: usize,
    ) -> Result<DocNode, TextError<C::Error>> {
        self.term_with_mode(graph, depth, TermMode::Any)
    }

    /// Quoted and reifying term continuations spend admitted heap storage. Only
    /// the scalar/non-term grammar below consumes the independent document guard.
    fn term_with_mode(
        &mut self,
        graph: Option<DocNodeRef<'_>>,
        depth: usize,
        mode: TermMode,
    ) -> Result<DocNode, TextError<C::Error>> {
        let mut pending: WorkList<TermStep<'_>, 16> = WorkList::new();
        let mut answers: Vec<DocNode> = Vec::new();
        let result = (|| {
            self.context
                .memory(|memory| pending.try_push_admitted(TermStep::Read(mode, graph), memory))?;
            while let Some(step) = pending.pop() {
                match step {
                    TermStep::Read(mode, mut graph) => {
                        if matches!(mode, TermMode::Predicate) {
                            graph = None;
                        }
                        if matches!(mode, TermMode::QuotedComponent) {
                            self.check_quoted_component()?;
                        }
                        if self.peek() == Some(&Token::TripleOpen) {
                            self.require_rdf12(
                                if self.peek2() == Some(&Token::LParen)
                                    || matches!(mode, TermMode::ReifiesObject)
                                {
                                    RdfProduction::TripleTerm
                                } else {
                                    RdfProduction::ReifiedTriple
                                },
                            )?;
                            let start = self.cur_off();
                            let opening = self
                                .tokens
                                .get(self.pos)
                                .map_or((start, start), |token| (token.start, token.end));
                            self.expect(&Token::TripleOpen)?;
                            let parenthesized = self.eat(&Token::LParen);
                            let finish = if parenthesized || matches!(mode, TermMode::ReifiesObject)
                            {
                                TermStep::Quoted {
                                    start,
                                    parenthesized,
                                }
                            } else {
                                TermStep::Reifying {
                                    start,
                                    opening,
                                    graph,
                                }
                            };
                            self.context.memory(|memory| {
                                pending.try_push_admitted(finish, memory)?;
                                pending.try_push_admitted(
                                    TermStep::Read(TermMode::QuotedComponent, graph),
                                    memory,
                                )?;
                                pending.try_push_admitted(
                                    TermStep::Read(TermMode::Predicate, None),
                                    memory,
                                )?;
                                pending.try_push_admitted(
                                    TermStep::Read(TermMode::QuotedComponent, graph),
                                    memory,
                                )
                            })?;
                            continue;
                        }
                        self.context
                            .memory(|memory| memory.reserve_for_push(&mut answers))?;
                        let node = if matches!(mode, TermMode::Predicate)
                            && matches!(self.peek(), Some(Token::Word(word)) if *word == "a")
                        {
                            let start = self.cur_off();
                            self.pos += 1;
                            let iri = self
                                .context
                                .memory(|memory| self.rdf_type.clone_with_memory(memory))?;
                            self.written_node(Node::Iri(iri), start)?
                        } else {
                            self.atomic_term(graph, depth)?
                        };
                        answers.push(node);
                    }
                    TermStep::Quoted {
                        start,
                        parenthesized,
                    } => {
                        if parenthesized {
                            self.expect(&Token::RParen)?;
                        }
                        self.expect(&Token::TripleClose)?;
                        let o = answers.pop().expect("quoted object was parsed");
                        let p = answers.pop().expect("quoted predicate was parsed");
                        let s = answers.pop().expect("quoted subject was parsed");
                        let node = self.triple_node(
                            s,
                            p,
                            o,
                            SourceOriginKind::Written(start..self.previous_end()),
                        )?;
                        answers.push(node);
                    }
                    TermStep::Reifying {
                        start,
                        opening,
                        graph,
                    } => {
                        let explicit = self.eat(&Token::Tilde) && self.at_reifier_id();
                        self.context.memory(|memory| {
                            pending.try_push_admitted(TermStep::Reified { start, graph }, memory)
                        })?;
                        if explicit {
                            self.context.memory(|memory| {
                                pending
                                    .try_push_admitted(TermStep::Read(TermMode::Any, graph), memory)
                            })?;
                        } else {
                            self.context
                                .memory(|memory| memory.reserve_for_push(&mut answers))?;
                            let n = answers.len();
                            let inputs = [
                                answers[n - 3].origin,
                                answers[n - 2].origin,
                                answers[n - 1].origin,
                                None,
                            ];
                            let reifier =
                                self.next_bnode(SourceRule::Reifier, opening.0..opening.1, inputs)?;
                            answers.push(reifier);
                        }
                    }
                    TermStep::Reified { start, graph } => {
                        self.expect(&Token::TripleClose)?;
                        let reifier = answers.pop().expect("reifier was parsed or generated");
                        let o = answers.pop().expect("reified object was parsed");
                        let p = answers.pop().expect("reified predicate was parsed");
                        let s = answers.pop().expect("reified subject was parsed");
                        let anchor = start..self.previous_end();
                        self.emit_reifies(
                            reifier.as_ref(),
                            s.as_ref(),
                            p.as_ref(),
                            o.as_ref(),
                            graph,
                            anchor.clone(),
                        )?;
                        let inputs = [s.origin, p.origin, o.origin, reifier.origin];
                        self.release_node(s)?;
                        self.release_node(p)?;
                        self.release_node(o)?;
                        let node = self.generated_node(
                            reifier.value,
                            SourceRule::ReifierReference,
                            anchor,
                            inputs,
                        )?;
                        answers.push(node);
                    }
                }
            }
            Ok(answers.pop().expect("the complete term was parsed"))
        })();
        let frames = self
            .context
            .release(|memory| pending.release_admitted(memory));
        let nodes = self
            .context
            .release(|memory| release_doc_nodes_with_memory(answers, memory));
        match (result, frames.and(nodes)) {
            (Err(original), _) => Err(original),
            (Ok(node), Ok(())) => Ok(node),
            (Ok(node), Err(original)) => {
                let _ = self.release_node(node);
                Err(original)
            }
        }
    }

    fn atomic_term(
        &mut self,
        graph: Option<DocNodeRef<'_>>,
        depth: usize,
    ) -> Result<DocNode, TextError<C::Error>> {
        let start = self.cur_off();
        let depth = self.descend(depth)?;
        let value = match self.peek() {
            Some(Token::Iri(_)) => {
                let (l, c) = self.loc()?;
                let Some(Token::Iri(raw)) = self.bump() else {
                    unreachable!()
                };
                let iri = self.resolve_iri(&raw, l, c)?;
                self.release_token_text(raw)?;
                Node::Iri(iri)
            }
            Some(Token::PrefixedName(_, _)) => {
                let (l, c) = self.loc()?;
                let Some(Token::PrefixedName(prefix, local)) = self.bump() else {
                    unreachable!()
                };
                let iri = self.resolve_prefixed(prefix, &local, l, c)?;
                self.release_token_text(local)?;
                iri
            }
            Some(Token::BlankNodeLabel(_)) => {
                let Some(Token::BlankNodeLabel(label)) = self.bump() else {
                    unreachable!()
                };
                self.context
                    .memory(|memory| Ok(Node::Bnode(memory.string_with_progress(label)?)))?
            }
            Some(Token::Anon) => {
                self.pos += 1;
                return self.next_bnode(
                    SourceRule::AnonymousBlank,
                    start..self.previous_end(),
                    [None; 4],
                );
            }
            Some(Token::LBracket) => return self.blank_node_property_list(graph, depth),
            Some(Token::LParen) => return self.collection(graph, depth),
            Some(Token::StringLit(_) | Token::LongStringLit(_)) => self.literal()?,
            Some(Token::Integer(_) | Token::Decimal(_) | Token::Double(_)) => {
                self.numeric_literal("")?
            }
            Some(Token::Plus | Token::Minus)
                if matches!(
                    self.peek2(),
                    Some(Token::Integer(_) | Token::Decimal(_) | Token::Double(_))
                ) =>
            {
                let sign = if self.eat(&Token::Minus) {
                    "-"
                } else {
                    self.expect(&Token::Plus)?;
                    "+"
                };
                self.numeric_literal(sign)?
            }
            Some(Token::Word(w)) if *w == "true" || *w == "false" => {
                let Some(Token::Word(value)) = self.bump() else {
                    unreachable!()
                };
                self.context.memory(|memory| {
                    Ok(Node::Literal {
                        value: memory.string_with_progress(value)?,
                        lang: None,
                        direction: None,
                        datatype: Some(memory.string_with_progress(XSD_BOOLEAN)?),
                    })
                })?
            }
            _ => {
                let (l, c) = self.loc()?;
                return Err(parser_error(
                    &mut self.context,
                    format_args!(
                        "unexpected token {:?} in Turtle/TriG term",
                        token_at(&self.tokens, self.pos)
                    ),
                    l,
                    c,
                ));
            }
        };
        self.written_node(value, start)
    }

    /// A subject/object inside a triple term. Non-empty `[ … ]` / `( … )` would emit
    /// extra triples that cannot live inside a triple term, so they are rejected
    /// (W3C-conformant); an empty `[]` / `()` is a plain term and is allowed.
    fn check_quoted_component(&mut self) -> Result<(), TextError<C::Error>> {
        let message = match self.peek() {
            Some(Token::LBracket) => {
                Some("blank-node property list is not allowed inside a quoted triple")
            }
            Some(Token::LParen) if self.peek2() != Some(&Token::RParen) => {
                Some("RDF collection is not allowed inside a quoted triple")
            }
            _ => None,
        };
        if let Some(message) = message {
            let (line, column) = self.loc()?;
            return Err(parser_error(&mut self.context, message, line, column));
        }
        Ok(())
    }

    fn predicate(&mut self, depth: usize) -> Result<DocNode, TextError<C::Error>> {
        self.term_with_mode(None, depth, TermMode::Predicate)
    }

    /// Legacy unparenthesized rdf:reifies objects denote triple terms directly.
    fn reifies_object_triple_term(
        &mut self,
        graph: Option<DocNodeRef<'_>>,
        depth: usize,
    ) -> Result<DocNode, TextError<C::Error>> {
        self.term_with_mode(graph, depth, TermMode::ReifiesObject)
    }

    /// `blankNodePropertyList ::= '[' predicateObjectList ']'` (Turtle 1.2 §6.5),
    /// or the anonymous blank node `ANON ::= '[' WS* ']'`.
    ///
    /// The two are distinguished lexically: `[]`, `[ ]` and `[` tab/CR/LF `]` all
    /// lex to a single [`Token::Anon`], so an `LBracket` here always opens a
    /// property list, whose `predicateObjectList` is **not** optional.
    ///
    /// An `LBracket` immediately followed by an `RBracket` is therefore not a
    /// production at all. It has exactly one source: a comment between the
    /// brackets, `[ #` … newline … `]`. The tokenizer's `ANON` scan cannot refuse
    /// that, because it is comment-blind by construction — `[ #` … newline …
    /// `:p :o ]` is a lawful *populated* list and nothing lexical separates the
    /// two cases — so the refusal belongs here, where the following tokens are
    /// known.
    fn blank_node_property_list(
        &mut self,
        graph: Option<DocNodeRef<'_>>,
        depth: usize,
    ) -> Result<DocNode, TextError<C::Error>> {
        let start = self.cur_off();
        let opening = self
            .tokens
            .get(self.pos)
            .map_or(start..start, |token| token.start..token.end);
        // `[]` lexes as a single `Anon`; `[ … ]` opens with `LBracket`.
        if self.eat(&Token::Anon) {
            return self.next_bnode(SourceRule::AnonymousBlank, opening, [None; 4]);
        }
        self.expect(&Token::LBracket)?;
        if self.at(&Token::RBracket) {
            let (line, column) = self.loc()?;
            return Err(parser_error(
                &mut self.context,
                "`[` `]` with nothing between them is not a blank-node property \
                 list (which requires at least one predicate-object pair) and not \
                 an anonymous blank node (`ANON` admits only whitespace between \
                 its brackets, and a comment is not whitespace)",
                line,
                column,
            ));
        }
        let subject = self.next_bnode(SourceRule::PropertyListSubject, opening, [None; 4])?;
        self.predicate_object_list(subject.as_ref(), graph, depth)?;
        self.expect(&Token::RBracket)?;
        Ok(subject)
    }

    fn collection(
        &mut self,
        graph: Option<DocNodeRef<'_>>,
        depth: usize,
    ) -> Result<DocNode, TextError<C::Error>> {
        let start = self.cur_off();
        self.expect(&Token::LParen)?;
        let mut items = Vec::new();
        while !self.eat(&Token::RParen) {
            if self.peek().is_none() {
                let (l, c) = self.loc()?;
                return Err(parser_error(
                    &mut self.context,
                    "unterminated RDF collection",
                    l,
                    c,
                ));
            }
            let item = self.term(graph, depth)?;
            self.context
                .memory(|memory| memory.push(&mut items, item))?;
        }
        // Every cell is minted before any statement is written, so the labels are
        // those of the collection's cells in order whatever the items hold.
        let anchor = start..self.previous_end();
        let mut cells = Vec::new();
        for (index, item) in items.iter().enumerate() {
            let cell = self.next_bnode(
                SourceRule::CollectionCell { index },
                anchor.clone(),
                [item.origin, None, None, None],
            )?;
            self.context
                .memory(|memory| memory.push(&mut cells, cell))?;
        }
        // The three vocabulary nodes are built once per collection, not once per item.
        let first = self
            .context
            .memory(|memory| self.rdf_first.clone_with_memory(memory))?;
        let rest = self
            .context
            .memory(|memory| self.rdf_rest.clone_with_memory(memory))?;
        let nil = self
            .context
            .memory(|memory| self.rdf_nil.clone_with_memory(memory))?;
        let vocab = ListVocab {
            first: self.generated_node(
                Node::Iri(first),
                SourceRule::CollectionFirst,
                anchor.clone(),
                [None; 4],
            )?,
            rest: self.generated_node(
                Node::Iri(rest),
                SourceRule::CollectionRest,
                anchor.clone(),
                [None; 4],
            )?,
            nil: self.generated_node(
                Node::Iri(nil),
                SourceRule::CollectionNil,
                anchor,
                [None; 4],
            )?,
        };
        let item_bytes = std::alloc::Layout::array::<DocNode>(items.capacity())
            .map_err(|_| {
                ControlledError::Native(NativeParseError::Storage(StorageError::SizeOverflow))
            })?
            .size();
        let parser = std::cell::RefCell::new(self);
        let result = try_build_rdf_list_with_copy(
            items,
            &vocab,
            |index| {
                parser
                    .borrow_mut()
                    .context
                    .memory(|memory| clone_doc_node_with_memory(&cells[index], memory))
            },
            |node| {
                parser
                    .borrow_mut()
                    .context
                    .memory(|memory| clone_doc_node_with_memory(node, memory))
            },
            |subject, predicate, object| {
                let mut parser = parser.borrow_mut();
                parser.emit(subject.as_ref(), predicate.as_ref(), object.as_ref(), graph)?;
                parser.release_node(subject)?;
                parser.release_node(predicate)?;
                parser.release_node(object)
            },
        );
        let parser = parser.into_inner();
        let cleanup = parser.context.release(|memory| {
            // The native iterator destroyed the original item-array buffer;
            // its member payloads were moved into the original emitted rows.
            memory.release_bytes(item_bytes)?;
            release_doc_nodes_with_memory(cells, memory)?;
            release_node_with_memory(vocab.first.value, memory)?;
            release_node_with_memory(vocab.rest.value, memory)?;
            release_node_with_memory(vocab.nil.value, memory)
        });
        match result {
            Err(cause) => {
                let _ = cleanup;
                Err(cause)
            }
            Ok(head) => {
                cleanup?;
                Ok(head)
            }
        }
    }

    fn literal(&mut self) -> Result<Node, TextError<C::Error>> {
        let Some(Token::StringLit(value) | Token::LongStringLit(value)) = self.bump() else {
            unreachable!()
        };
        let mut lang = None;
        let mut direction = None;
        let mut datatype = None;
        match self.peek() {
            Some(Token::LangTag(tag)) => {
                if tag.contains("--") {
                    self.require_rdf12(RdfProduction::BaseDirection)?;
                }
                let (l, c) = self.loc()?;
                let Some(Token::LangTag(raw)) = self.bump() else {
                    unreachable!()
                };
                // purrdf-gts's Turtle parser keeps the raw `@lang` text (including any
                // `--dir`) on the literal `lang` field and lowers it to an N-Quads
                // `@lang` token, so the direction is re-parsed at the `from_nquads`
                // stage. To match that exactly, split here into lang + direction.
                let (base, dir) = self
                    .context
                    .native(|memory| split_lang_direction_with_memory(raw, l, c, memory))?;
                // Turtle / TriG: the one codec profile, which is also what the
                // N-Triples / N-Quads parser above applies. Its `LANGTAG`
                // terminal is what accepts the `@en-fr-jura` and `@fr-be-fbcl`
                // of the approved shexTest vectors, and validating at all is
                // what stops the lexer's `[A-Za-z0-9-]+` token shape from being
                // the entire contract — `@1`, `@-` and `@9-9` used to parse
                // here. See `validate_language_tag`.
                self.context.native(
                    |memory| match super::syntax::check_language_tag_with_memory(
                        &base,
                        |error| LanguageTagMessage {
                            tag: &base,
                            error: *error,
                        },
                        memory,
                    ) {
                        Ok(()) => Ok(()),
                        Err(purrdf_core::ir::builder::NativeBuildError::Storage(cause)) => {
                            Err(NativeParseError::Storage(cause))
                        }
                        Err(purrdf_core::ir::builder::NativeBuildError::Diagnostic(mut cause)) => {
                            cause.location = Some(memory.boxed(RdfLocation {
                                line: Some(l),
                                column: Some(c),
                                ..RdfLocation::default()
                            })?);
                            Err(NativeParseError::Diagnostic(cause))
                        }
                    },
                )?;
                lang = Some(base);
                direction = dir;
            }
            Some(Token::HatHat) => {
                self.bump();
                datatype = Some(self.datatype_iri()?);
            }
            _ => {}
        }
        Ok(Node::Literal {
            value: self
                .context
                .memory(|memory| take_text_with_memory(value, memory))?,
            lang,
            direction,
            datatype,
        })
    }

    fn datatype_iri(&mut self) -> Result<String, TextError<C::Error>> {
        let (l, c) = self.loc()?;
        match self.bump() {
            Some(Token::Iri(raw)) => {
                let iri = self.resolve_iri(&raw, l, c)?.into_text();
                self.release_token_text(raw)?;
                Ok(iri)
            }
            Some(Token::PrefixedName(prefix, local)) => {
                let iri = self.resolve_prefixed(prefix, &local, l, c)?;
                self.release_token_text(local)?;
                match iri {
                    Node::Iri(iri) => Ok(iri.into_text()),
                    _ => unreachable!("resolve_prefixed yields an IRI node"),
                }
            }
            other => Err(parser_error(
                &mut self.context,
                format_args!("expected a datatype IRI, found {other:?}"),
                l,
                c,
            )),
        }
    }

    fn numeric_literal(&mut self, sign: &str) -> Result<Node, TextError<C::Error>> {
        let (l, c) = self.loc()?;
        match self.bump() {
            Some(Token::Integer(lexical)) => self.numeric_node(sign, lexical, XSD_INTEGER),
            Some(Token::Decimal(lexical)) => self.numeric_node(sign, lexical, XSD_DECIMAL),
            Some(Token::Double(lexical)) => self.numeric_node(sign, lexical, XSD_DOUBLE),
            other => Err(parser_error(
                &mut self.context,
                format_args!("expected a numeric literal, found {other:?}"),
                l,
                c,
            )),
        }
    }

    fn numeric_node(
        &mut self,
        sign: &str,
        lexical: &str,
        datatype: &str,
    ) -> Result<Node, TextError<C::Error>> {
        self.context.memory(|memory| {
            Ok(Node::Literal {
                value: memory.format_with_progress(&format_args!("{sign}{lexical}"))?,
                lang: None,
                direction: None,
                datatype: Some(memory.string_with_progress(datatype)?),
            })
        })
    }

    /// A TriG `wrappedGraph` body, the opening `{` already consumed. `graph` is the
    /// block's label, or `None` for the **unlabelled** `{ … }` block, which TriG rule
    /// \[3\] `block ::= triplesOrGraph | wrappedGraph | triples2 | 'GRAPH' …` admits and
    /// which names the *default* graph.
    fn graph_block(&mut self, graph: Option<DocNodeRef<'_>>) -> Result<(), TextError<C::Error>> {
        if let Some(name) = graph
            && !matches!(name.value, Node::Iri(_) | Node::Bnode(_))
        {
            let (l, c) = self.loc()?;
            return Err(parser_error(
                &mut self.context,
                "graph block name must be an IRI or blank node",
                l,
                c,
            ));
        }
        if let Some(name) = graph {
            let name = self
                .context
                .memory(|memory| clone_node_with_memory(name.value, memory))?;
            self.context
                .memory(|memory| memory.push(&mut self.named_graphs, name))?;
        }
        if let Some(name) = graph
            && let Some(origin) =
                self.source_occurrence(None, SourceRole::GraphDeclaration, name)?
        {
            self.context
                .memory(|memory| memory.push(&mut self.source.declarations, origin))?;
        }
        let graph = graph.map(DocNodeRef::inherited);
        while !self.eat(&Token::RBrace) {
            if self.peek().is_none() {
                let (l, c) = self.loc()?;
                return Err(parser_error(
                    &mut self.context,
                    "unterminated graph block",
                    l,
                    c,
                ));
            }
            if S::ENABLED {
                let offset = self.cur_off();
                self.subject_position = self.position_at(offset)?;
            }
            let subject = self.term(graph, 0)?;
            self.statement_after_subject_in_graph(subject.as_ref(), graph)?;
            self.release_node(subject)?;
        }
        Ok(())
    }

    fn statement_after_subject(
        &mut self,
        subject: DocNodeRef<'_>,
        graph: Option<DocNodeRef<'_>>,
    ) -> Result<(), TextError<C::Error>> {
        // A self-asserting subject (reifying triple or blank-node property list) may
        // end immediately at `.`; a plain subject still needs a predicate-object list.
        if !self.at(&Token::Dot) {
            self.predicate_object_list(subject, graph, 0)?;
        }
        self.expect(&Token::Dot)
    }

    fn statement_after_subject_in_graph(
        &mut self,
        subject: DocNodeRef<'_>,
        graph: Option<DocNodeRef<'_>>,
    ) -> Result<(), TextError<C::Error>> {
        if !(self.at(&Token::Dot) || self.at(&Token::RBrace)) {
            self.predicate_object_list(subject, graph, 0)?;
        }
        // The trailing `.` is optional for the final statement before `}`.
        if self.eat(&Token::Dot) || self.at(&Token::RBrace) {
            Ok(())
        } else {
            let (l, c) = self.loc()?;
            Err(parser_error(
                &mut self.context,
                "expected '.' to terminate statement in graph block",
                l,
                c,
            ))
        }
    }

    /// `depth` is the syntactic nesting this list is already inside. It descends a level of
    /// its own — the `{| … |}` annotation cycle
    /// (`predicate_object_list` → [`maybe_reify_and_annotate`](Self::maybe_reify_and_annotate)
    /// → `predicate_object_list`) is the one recursion in this parser that need not pass
    /// through a nested [`term`](Self::term), so counting only terms would leave it
    /// unbounded.
    fn predicate_object_list(
        &mut self,
        subject: DocNodeRef<'_>,
        graph: Option<DocNodeRef<'_>>,
        depth: usize,
    ) -> Result<(), TextError<C::Error>> {
        let depth = self.descend(depth)?;
        let mut subject = subject;
        loop {
            let predicate = self.predicate(depth)?;
            let mut predicate_ref = predicate.as_ref();
            loop {
                // The object of `rdf:reifies` is a triple TERM. Parse `<<` here as a
                // triple term whether or not it carries parens, tolerating PurRDF's
                // legacy non-parenthesized `<< s p o >>` triple-term serialization in
                // addition to the canonical `<<( s p o )>>` — in EVERY other position a
                // bare `<< … >>` keeps its W3C reifying-triple meaning (`reifying_triple`).
                let object = if matches!(&predicate.value, Node::Iri(p) if p.as_str() == RDF_REIFIES)
                    && self.at(&Token::TripleOpen)
                {
                    self.reifies_object_triple_term(graph, depth)?
                } else {
                    self.term(graph, depth)?
                };
                self.emit(subject, predicate_ref, object.as_ref(), graph)?;
                self.maybe_reify_and_annotate(
                    subject,
                    predicate_ref,
                    object.as_ref(),
                    graph,
                    depth,
                )?;
                subject = subject.inherited();
                self.release_node(object)?;
                if self.eat(&Token::Comma) {
                    predicate_ref = predicate.as_ref().inherited();
                    continue;
                }
                break;
            }
            self.release_node(predicate)?;
            if self.eat(&Token::Semicolon) {
                // A predicateObjectList item after `;` is optional, so a run of `;`
                // (the doubled/trailing form `; ;`) denotes empty items and emits no
                // triples. Consume the run, then decide on the first non-`;` token.
                while self.at(&Token::Semicolon) {
                    self.context.charge(1)?;
                    self.pos += 1;
                }
                // `AnnotationClose` (`|}`) terminates a trailing `;` inside a
                // `{| … |}` annotation block.
                if self.at(&Token::Dot)
                    || self.at(&Token::RBracket)
                    || self.at(&Token::RBrace)
                    || self.at(&Token::AnnotationClose)
                {
                    break;
                }
                continue;
            }
            break;
        }
        Ok(())
    }

    /// The RDF 1.2 reifier (`~ id`) / annotation (`{| pol |}`) suffix on a just-emitted
    /// `s p o` triple, matching the W3C RDF 1.2 Turtle/TriG reification expansion:
    ///
    /// - `~ id?` mints (or names) a reifier `r` and emits `r rdf:reifies <<( s p o )>>`.
    /// - `{| pol |}` reuses the immediately-preceding `~`-reifier if one is pending,
    ///   else mints a fresh reifier (with its own `rdf:reifies` triple), then evaluates
    ///   `pol` with that reifier as subject.
    ///
    /// Multiple suffixes chain (`~r1 ~r2`, `{| a |} {| b |}`); each annotation block
    /// consumes at most the one pending reifier, so a second block mints fresh.
    /// `~` is `Token::Tilde`; `{|`/`|}` are the `LBrace Pipe` / `Pipe RBrace` pairs.
    fn maybe_reify_and_annotate(
        &mut self,
        s: DocNodeRef<'_>,
        p: DocNodeRef<'_>,
        o: DocNodeRef<'_>,
        graph: Option<DocNodeRef<'_>>,
        depth: usize,
    ) -> Result<(), TextError<C::Error>> {
        let mut pending: Option<DocNode> = None;
        loop {
            let start = self.cur_off();
            let anchor = self
                .tokens
                .get(self.pos)
                .map_or(start..start, |token| token.start..token.end);
            if self.at(&Token::Tilde) {
                self.require_rdf12(RdfProduction::Reifier)?;
                self.pos += 1;
                let reifier = if self.at_reifier_id() {
                    self.term(graph, depth)?
                } else {
                    self.next_bnode(
                        SourceRule::Reifier,
                        anchor.clone(),
                        [s.origin, p.origin, o.origin, None],
                    )?
                };
                self.emit_reifies(
                    reifier.as_ref(),
                    s.inherited(),
                    p.inherited(),
                    o.inherited(),
                    graph,
                    anchor,
                )?;
                if let Some(previous) = pending.replace(reifier) {
                    self.release_node(previous)?;
                }
            } else if self.at(&Token::AnnotationOpen) {
                self.require_rdf12(RdfProduction::Annotation)?;
                self.bump(); // `{|`
                let reifier = match pending.take() {
                    Some(reifier) => reifier,
                    None => {
                        let reifier = self.next_bnode(
                            SourceRule::Reifier,
                            anchor.clone(),
                            [s.origin, p.origin, o.origin, None],
                        )?;
                        self.emit_reifies(
                            reifier.as_ref(),
                            s.inherited(),
                            p.inherited(),
                            o.inherited(),
                            graph,
                            anchor,
                        )?;
                        reifier
                    }
                };
                self.predicate_object_list(reifier.as_ref().inherited(), graph, depth)?;
                self.expect(&Token::AnnotationClose)?; // `|}`
                self.release_node(reifier)?;
            } else {
                break;
            }
        }
        if let Some(reifier) = pending {
            self.release_node(reifier)?;
        }
        Ok(())
    }

    /// Emit `reifier rdf:reifies <<( s p o )>>` (the triple term is self-reifying via
    /// [`Node::Triple`]), the canonical RDF 1.2 reification triple.
    fn emit_reifies(
        &mut self,
        reifier: DocNodeRef<'_>,
        s: DocNodeRef<'_>,
        p: DocNodeRef<'_>,
        o: DocNodeRef<'_>,
        graph: Option<DocNodeRef<'_>>,
        anchor: std::ops::Range<usize>,
    ) -> Result<(), TextError<C::Error>> {
        let triple_term = self.context.memory(|memory| {
            memory.scope(|memory| {
                let s = clone_node_with_memory(s.value, memory)?;
                let p = clone_node_with_memory(p.value, memory)?;
                let o = clone_node_with_memory(o.value, memory)?;
                triple_node_with_memory(s, p, o, memory)
            })
        })?;
        let components = match (
            self.source_reference(s)?,
            self.source_reference(p)?,
            self.source_reference(o)?,
        ) {
            (Some(s), Some(p), Some(o)) => Some([s, p, o]),
            _ => None,
        };
        let origin = self.source_origin(
            SourceOriginKind::Generated {
                rule: SourceRule::ReifiedTriple,
                anchor: anchor.clone(),
                inputs: [s.origin, p.origin, o.origin, None],
            },
            components,
        )?;
        let triple_term = DocNode {
            value: triple_term,
            origin,
        };
        let predicate = self
            .context
            .memory(|memory| self.rdf_reifies.clone_with_memory(memory))?;
        let predicate = self.generated_node(
            Node::Iri(predicate),
            SourceRule::ReifiesPredicate,
            anchor,
            [s.origin, p.origin, o.origin, reifier.origin],
        )?;
        self.emit(reifier, predicate.as_ref(), triple_term.as_ref(), graph)?;
        self.release_node(predicate)?;
        self.release_node(triple_term)
    }

    /// Whether the next token can begin a reifier identifier (`iri | BlankNode`).
    fn at_reifier_id(&self) -> bool {
        matches!(
            self.peek(),
            Some(
                Token::Iri(_) | Token::PrefixedName(_, _) | Token::BlankNodeLabel(_) | Token::Anon
            )
        )
    }

    fn emit(
        &mut self,
        subject: DocNodeRef<'_>,
        predicate: DocNodeRef<'_>,
        object: DocNodeRef<'_>,
        graph: Option<DocNodeRef<'_>>,
    ) -> Result<(), TextError<C::Error>> {
        let nodes = self.context.memory(|memory| {
            let mut nodes = Vec::new();
            memory.reserve(&mut nodes, 3 + usize::from(graph.is_some()))?;
            nodes.push(clone_node_with_memory(subject.value, memory)?);
            nodes.push(clone_node_with_memory(predicate.value, memory)?);
            nodes.push(clone_node_with_memory(object.value, memory)?);
            if let Some(graph) = graph {
                nodes.push(clone_node_with_memory(graph.value, memory)?);
            }
            Ok(nodes)
        })?;
        if S::ENABLED {
            let ordinal = Some(self.statements.len());
            let roots = [
                self.source_occurrence(ordinal, SourceRole::Subject, subject)?,
                self.source_occurrence(ordinal, SourceRole::Predicate, predicate)?,
                self.source_occurrence(ordinal, SourceRole::Object, object)?,
                graph
                    .map(|graph| self.source_occurrence(ordinal, SourceRole::Graph, graph))
                    .transpose()?
                    .flatten(),
            ];
            self.context.memory(|memory| {
                memory.push(
                    &mut self.source.statements,
                    SourceStatementOrigins { roots, kind: None },
                )
            })?;
        }
        // Legacy subject positions were saved before the native production
        // advanced; recording generated statements never rewinds the cursor.
        if S::ENABLED {
            let key = self
                .context
                .memory(|memory| subject_key(&nodes[0], memory))?;
            if let Some(key) = key {
                let position = self.subject_position;
                let recorded = self
                    .context
                    .memory(|memory| self.collector.record_with_memory(&key, position, memory));
                let cleanup = self.context.release(|memory| memory.release_string(key));
                recorded.and(cleanup)?;
            }
        }
        self.context
            .memory(|memory| memory.push(&mut self.statements, nodes))?;
        Ok(())
    }

    fn next_bnode(
        &mut self,
        rule: SourceRule,
        anchor: std::ops::Range<usize>,
        inputs: [Option<SourceOriginId>; 4],
    ) -> Result<DocNode, TextError<C::Error>> {
        let id = self.bnode_counter;
        self.bnode_counter = id.checked_add(1).ok_or_else(|| {
            ControlledError::Native(NativeParseError::Storage(StorageError::SizeOverflow))
        })?;
        let label = self.context.memory(|memory| {
            super::ser_model::deterministic_blank_label_with_memory("gts_", id, memory)
        })?;
        self.generated_node(Node::Bnode(label), rule, anchor, inputs)
    }

    /// Resolve an IRIREF against the base in force — the ONLY constructor of
    /// [`Node::Iri`] on the Turtle/TriG path.
    ///
    /// Turtle admits relative references, so this is [`BaseScope::resolve`]. There is
    /// deliberately no "no base in scope, keep the raw text" fallthrough: that is what
    /// let an unresolved relative IRI reach the frozen IR and be emitted as invalid
    /// N-Triples. With no base and a relative reference this is a hard
    /// `iri-relative-no-base`, located at the offending token.
    fn resolve_iri(
        &mut self,
        raw: &str,
        line: u64,
        column: u32,
    ) -> Result<Iri, TextError<C::Error>> {
        self.context.iri(line, column, |memory| {
            self.base.resolve_with_memory(raw, memory)
        })
    }

    /// Resolve a `PrefixedName` against the declared prefixes. The `(line, col)`
    /// is the position of the prefixed-name token itself, captured by the caller
    /// BEFORE it consumed the token (the token cursor has already advanced by the
    /// time we get here, so `self.loc()` would report the following token).
    fn resolve_prefixed(
        &mut self,
        prefix: &str,
        local: &str,
        line: u64,
        col: u32,
    ) -> Result<Node, TextError<C::Error>> {
        let namespace = self.context.memory(|memory| {
            self.prefixes.try_get_by(|stored| {
                purrdf_lex::control::compare_bytes(
                    prefix.as_bytes(),
                    stored.as_bytes(),
                    &mut |units| memory.admission_mut().checkpoint(units),
                )
            })
        })?;
        match namespace {
            Some(namespace) => {
                // The namespace was resolved to an absolute IRI when its `@prefix` was
                // read, so expansion is concatenation — NOT another base resolution,
                // which would re-resolve against whatever base is in force HERE and make
                // the same prefixed name mean different things in one document. The
                // concatenation is still validated: a local part can make it malformed.
                self.context.iri(line, col, |memory| {
                    let expanded =
                        memory.format_with_progress(&format_args!("{namespace}{local}"))?;
                    let result = purrdf_iri::parse_with_memory(&expanded, memory);
                    let cleanup = memory.release_string(expanded);
                    if result.is_ok() {
                        cleanup?;
                    }
                    result.map(Node::Iri)
                })
            }
            None => Err(parser_error(
                &mut self.context,
                format_args!("unknown prefix {:?}", purrdf_lex::text_out::Quoted(prefix)),
                line,
                col,
            )),
        }
    }

    // token cursor helpers

    fn position_at(&mut self, off: usize) -> Result<Position, TextError<C::Error>> {
        self.position_cursor
            .advance(off, &mut |units| self.context.progress.charge(units))
            .map_err(|cause| match cause {
                ControlledError::Control(cause) => ControlledError::Control(cause),
                ControlledError::Native(cause) => {
                    ControlledError::Native(NativeParseError::Position {
                        cause,
                        line: self.position_cursor.line(),
                    })
                }
            })
    }

    /// Resolve the current token with the native forward cursor. Saved subject
    /// positions service generated statements without rescanning or rewinding.
    fn loc(&mut self) -> Result<(u64, u32), TextError<C::Error>> {
        let off = self.cur_off();
        let position = self.position_at(off)?;
        Ok((position.line, position.column))
    }

    fn peek(&self) -> Option<&Token<'a>> {
        token_at(&self.tokens, self.pos)
    }

    fn peek2(&self) -> Option<&Token<'a>> {
        token_at(&self.tokens, self.pos + 1)
    }

    /// Consume the current token, MOVING it out of the owned buffer (a cheap
    /// `Token::Dot` placeholder is left behind; nothing re-reads a consumed
    /// position — `peek`/`peek2` look only at `pos` and beyond, which advance
    /// monotonically).
    fn bump(&mut self) -> Option<Token<'a>> {
        take_token(&mut self.tokens, &mut self.pos)
    }

    fn at(&self, token: &Token<'a>) -> bool {
        self.peek() == Some(token)
    }

    fn eat(&mut self, token: &Token<'a>) -> bool {
        if self.at(token) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if matches!(self.peek(), Some(Token::Word(w)) if w.eq_ignore_ascii_case(kw)) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, token: &Token<'a>) -> Result<(), TextError<C::Error>> {
        if self.eat(token) {
            Ok(())
        } else {
            let (l, c) = self.loc()?;
            Err(parser_error(
                &mut self.context,
                format_args!(
                    "expected {token:?}, found {:?}",
                    token_at(&self.tokens, self.pos)
                ),
                l,
                c,
            ))
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────────
// build_gts: lower the flat statement list to an in-memory SerGraph
// ───────────────────────────────────────────────────────────────────────────────

/// Fixed-key hash of an atom's identity components. Any hash would do for
/// byte-determinism — term ids come from `terms` push order, never from
/// hash-iteration order — so the fixed-key `FixedHasher` just keeps SipHash off the hot
/// interning path (same pattern as `purrdf-core`'s `ir::builder::hash_of`).
fn hash_atom<A: Admission + ?Sized>(
    kind: SerTermKind,
    value: &str,
    lang: Option<&str>,
    direction: Option<&str>,
    datatype: Option<usize>,
    memory: &mut Memory<'_, A>,
) -> Result<u64, StorageError> {
    use std::hash::Hasher;
    let mut hasher = purrdf_hash::fixed::FixedHasher::default();
    let tag: u8 = match kind {
        SerTermKind::Iri => 0,
        SerTermKind::Bnode => 1,
        SerTermKind::Literal => 2,
        SerTermKind::Triple => unreachable!("triple terms are keyed structurally, not as atoms"),
    };
    memory.admission_mut().checkpoint(1)?;
    hasher.write_u8(tag);
    for text in [Some(value), lang, direction] {
        memory.admission_mut().checkpoint(1)?;
        hasher.write_u8(u8::from(text.is_some()));
        if let Some(text) = text {
            hasher.try_write(text.as_bytes(), &mut |units| {
                memory.admission_mut().checkpoint(units)
            })?;
            memory.admission_mut().checkpoint(1)?;
            hasher.write_u8(0xff);
        }
    }
    memory.admission_mut().checkpoint(1)?;
    hasher.write_u8(u8::from(datatype.is_some()));
    if let Some(datatype) = datatype {
        memory.admission_mut().checkpoint(1)?;
        hasher.write_usize(datatype);
    }
    Ok(hasher.finish())
}

/// Re-hash a STORED atom row byte-identically to [`hash_atom`] over the same
/// components (needed when the hash table resizes). Only atom rows (never
/// `SerTermKind::Triple`) live in the atoms table, so `value` is always present.
fn hash_stored_atom<A: Admission + ?Sized>(
    term: &SerTerm,
    memory: &mut Memory<'_, A>,
) -> Result<u64, StorageError> {
    hash_atom(
        term.kind,
        term.value
            .as_deref()
            .expect("atom rows always carry a value"),
        term.lang.as_deref(),
        term.direction.as_deref(),
        term.datatype,
        memory,
    )
}

/// Whether a stored atom row equals the borrowed lookup components. Keyed on the
/// datatype's interned ID rather than its string: equal datatype strings always
/// intern to the same id (and vice versa), so equality is unchanged.
fn atom_matches<A: Admission + ?Sized>(
    term: &SerTerm,
    kind: SerTermKind,
    value: &str,
    lang: Option<&str>,
    direction: Option<&str>,
    datatype: Option<usize>,
    memory: &mut Memory<'_, A>,
) -> Result<bool, StorageError> {
    memory.admission_mut().checkpoint(1)?;
    if term.kind != kind || term.datatype != datatype {
        return Ok(false);
    }
    for (stored, incoming) in [
        term.value.as_deref(),
        term.lang.as_deref(),
        term.direction.as_deref(),
    ]
    .into_iter()
    .zip([Some(value), lang, direction])
    {
        match (stored, incoming) {
            (None, None) => {}
            (Some(stored), Some(incoming)) => {
                if !purrdf_lex::control::compare_bytes(
                    stored.as_bytes(),
                    incoming.as_bytes(),
                    &mut |units| memory.admission_mut().checkpoint(units),
                )?
                .is_eq()
                {
                    return Ok(false);
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// The first-seen-order term interner, reproducing `from_nquads`'s `Interner`
/// so `dataset_from_ser_graph` re-interns its builder in the identical order.
///
/// **Store-once** (the `ir::builder::store_once` pattern): `terms` is the sole
/// owner of every atom's strings; `atoms` holds only `u32` indices into it, with
/// hash/eq that look INTO `terms`. First-seen order is untouched — ids still come
/// exclusively from `terms` push order.
struct Interner {
    /// Index table over the atom rows of `terms` (store-once dedup).
    atoms: purrdf_core::hash::table::HashTable<u32>,
    /// Structural dedup for triple terms; the key is three term ids (no strings).
    triples: purrdf_core::hash::table::HashTable<(SerTriple3, usize)>,
    terms: Vec<SerTerm>,
}

impl Interner {
    fn new() -> Self {
        Self {
            atoms: purrdf_core::hash::table::HashTable::new(),
            triples: purrdf_core::hash::table::HashTable::new(),
            terms: Vec::new(),
        }
    }

    /// Insert-or-find an atom row by its borrowed components, storing the strings
    /// exactly once (on first sight) in `terms`.
    fn intern_atom<A: Admission + ?Sized>(
        &mut self,
        kind: SerTermKind,
        value: &str,
        lang: Option<&str>,
        direction: Option<&str>,
        datatype: Option<usize>,
        memory: &mut Memory<'_, A>,
    ) -> Result<usize, StorageError> {
        let Self { atoms, terms, .. } = self;
        let hash = hash_atom(kind, value, lang, direction, datatype, memory)?;
        if let Some(&id) = atoms.find_with_control(
            hash,
            |&i, memory| {
                atom_matches(
                    &terms[i as usize],
                    kind,
                    value,
                    lang,
                    direction,
                    datatype,
                    memory,
                )
            },
            memory,
        )? {
            return Ok(id as usize);
        }
        let id = terms.len();
        let id32 = u32::try_from(id).map_err(|_| StorageError::SizeOverflow)?;
        purrdf_core::hash::try_reserve_table_with_memory(
            atoms,
            atoms
                .len()
                .checked_add(1)
                .ok_or(StorageError::SizeOverflow)?,
            |&i, memory| hash_stored_atom(&terms[i as usize], memory),
            memory,
        )?;
        memory.reserve_for_push(terms)?;
        let term = memory.scope(|memory| {
            Ok(SerTerm {
                kind,
                value: Some(memory.string_with_progress(value)?),
                datatype,
                lang: lang
                    .map(|text| memory.string_with_progress(text))
                    .transpose()?,
                direction: direction
                    .map(|text| memory.string_with_progress(text))
                    .transpose()?,
                reifier: None,
            })
        })?;
        terms.push(term);
        if let Err(refusal) = atoms.try_insert_unique_with_control(
            hash,
            id32,
            |&i, memory| hash_stored_atom(&terms[i as usize], memory),
            memory,
        ) {
            // No intervening operation removes the atom appended above.
            let term = terms.pop().expect("the unpublished atom was just appended");
            let bytes = [term.value, term.lang, term.direction]
                .into_iter()
                .flatten()
                .map(|text| {
                    let bytes = text.capacity();
                    drop(text);
                    bytes
                })
                .sum();
            let _ = memory.release_bytes(bytes);
            return Err(purrdf_core::hash::table_storage_error(&refusal.cause));
        }
        Ok(id)
    }

    fn atom<A: Admission + ?Sized>(
        &mut self,
        node: &Node,
        memory: &mut Memory<'_, A>,
    ) -> Result<usize, StorageError> {
        match node {
            Node::Iri(value) => {
                self.intern_atom(SerTermKind::Iri, value.as_str(), None, None, None, memory)
            }
            Node::Bnode(value) => {
                self.intern_atom(SerTermKind::Bnode, value, None, None, None, memory)
            }
            Node::Literal {
                value,
                lang,
                direction,
                datatype,
            } => {
                // A literal's datatype IRI is interned as its own IRI term (first-seen),
                // just as purrdf-gts does, so the term table matches. Interning it BEFORE
                // the literal lookup preserves first-seen order exactly: on a literal
                // cache hit the datatype was already interned at the literal's first
                // sighting, so this is a pure lookup; on a miss the prior code interned
                // it before pushing the literal too.
                let datatype_id = datatype
                    .as_deref()
                    .map(|iri| self.intern_atom(SerTermKind::Iri, iri, None, None, None, memory))
                    .transpose()?;
                self.intern_atom(
                    SerTermKind::Literal,
                    value,
                    lang.as_deref(),
                    direction.as_deref(),
                    datatype_id,
                    memory,
                )
            }
            Node::Triple(..) => unreachable!("atom() is never called on a triple node"),
        }
    }

    fn node<A: Admission + ?Sized>(
        &mut self,
        node: &Node,
        reifiers: &mut Vec<SerReifierRow>,
        origin: Option<SourceOriginId>,
        source: &mut Option<&mut SourceOccurrences>,
        memory: &mut Memory<'_, A>,
    ) -> Result<usize, NativeParseError> {
        purrdf_core::ir::try_fold_nested_with_memory(
            (node, origin),
            &mut (self, reifiers, source),
            |(interner, _, source), (node, origin), memory| {
                if let Node::Triple(s, p, o, _) = node {
                    let components = source
                        .as_deref()
                        .and_then(|source| source.components(origin));
                    return Ok(purrdf_core::ir::Nested::Triple(
                        (&**s, components.map(|origins| origins[0])),
                        (&**p, components.map(|origins| origins[1])),
                        (&**o, components.map(|origins| origins[2])),
                    ));
                }
                let id = interner.atom(node, memory)?;
                if let Some(source) = source.as_deref_mut() {
                    source.bind_native(origin, id, memory)?;
                }
                Ok(purrdf_core::ir::Nested::Leaf(id))
            },
            |(interner, reifiers, source), (_, origin), s, p, o, memory| {
                let id = interner.triple(s, p, o, reifiers, memory)?;
                if let Some(source) = source.as_deref_mut() {
                    source.bind_native(origin, id, memory)?;
                }
                Ok(id)
            },
            |_, _, _| {},
            |cause, _| NativeParseError::Storage(cause),
            memory,
        )
    }

    fn triple<A: Admission + ?Sized>(
        &mut self,
        s: usize,
        p: usize,
        o: usize,
        reifiers: &mut Vec<SerReifierRow>,
        memory: &mut Memory<'_, A>,
    ) -> Result<usize, NativeParseError> {
        let key = (s, p, o);
        memory.admission_mut().checkpoint(1)?;
        let hash = purrdf_hash::fixed::hash_one(&key);
        if let Some(&(_, id)) = self.triples.find_with_control(
            hash,
            |(stored, _), memory| {
                memory.admission_mut().checkpoint(1)?;
                Ok(*stored == key)
            },
            memory,
        )? {
            return Ok(id);
        }
        let id = self.terms.len();
        // A triple TERM is self-reifying: its reifier is its own id, matching
        // the purrdf-gts shape so `dataset_from_ser_graph` recognizes the
        // self-reifier sentinel (an inline quoted-triple object, NOT a statement
        // reifier).
        let required = self
            .triples
            .len()
            .checked_add(1)
            .ok_or(StorageError::SizeOverflow)?;
        purrdf_core::hash::try_reserve_table_with_memory(
            &mut self.triples,
            required,
            |(key, _), memory| {
                memory.admission_mut().checkpoint(1)?;
                Ok(purrdf_hash::fixed::hash_one(key))
            },
            memory,
        )?;
        memory.push(
            &mut self.terms,
            SerTerm {
                kind: SerTermKind::Triple,
                value: None,
                datatype: None,
                lang: None,
                direction: None,
                reifier: Some(id),
            },
        )?;
        self.triples
            .try_insert_unique_with_control(
                hash,
                (key, id),
                |(key, _), memory| {
                    memory.admission_mut().checkpoint(1)?;
                    Ok(purrdf_hash::fixed::hash_one(key))
                },
                memory,
            )
            .map_err(|refusal| purrdf_core::hash::table_storage_error(&refusal.cause))?;
        push_lowering_row(reifiers, (id, (s, p, o), None), memory)?;
        Ok(id)
    }
}

/// The in-progress [`SerGraph`] lowering, fed ONE statement at a time.
///
/// This is `from_nquads`'s `build_gts` turned inside out: the loop body became
/// [`push`](Self::push) and the tail became [`finish`](Self::finish), with the state it
/// carried between iterations (the interner, the reifier table, the quad table) becoming
/// the struct's fields. Nothing about the lowering changed — the same first-seen
/// interning, the same statement-order quads, the same encounter-order reifiers, the same
/// `rdf:reifies` statement-layer shorthand — so [`build_gts_graph_observed`] over a statement
/// slice and [`LineStreamParser`] over a stream of lines produce the IDENTICAL graph for
/// the identical statement sequence, by construction rather than by parallel maintenance.
struct GraphAccumulator {
    /// The first-seen-order term interner (the sequential serialization point that
    /// fixes every term id).
    interner: Interner,
    /// Reifier bindings in encounter order.
    reifiers: Vec<SerReifierRow>,
    /// Stable encounter ordinals for explicit reifier bindings. Triple-term
    /// self-bindings never enter this index. Keys borrow the original row.
    bound: purrdf_core::hash::table::HashTable<usize>,
    /// Base quads in statement order.
    quads: Vec<SerQuad>,
}

impl GraphAccumulator {
    fn new() -> Self {
        Self {
            interner: Interner::new(),
            reifiers: Vec::new(),
            bound: purrdf_core::hash::table::HashTable::new(),
            quads: Vec::new(),
        }
    }

    /// Lower ONE statement, in document order.
    fn push(&mut self, nodes: &Statement) -> Result<(), RdfDiagnostic> {
        // The legacy streaming adapter is resident, but still resumes the
        // concrete row arrays it already owns before using the same producer.
        let quads = std::alloc::Layout::array::<SerQuad>(self.quads.capacity())
            .map_err(|_| StorageError::SizeOverflow)?
            .size();
        let reifiers = std::alloc::Layout::array::<SerReifierRow>(self.reifiers.capacity())
            .map_err(|_| StorageError::SizeOverflow)?
            .size();
        let bound = purrdf_core::hash::hash_table_retained_bound(&self.bound)
            .ok_or(StorageError::SizeOverflow)?;
        let live = quads
            .checked_add(reifiers)
            .and_then(|bytes| bytes.checked_add(bound))
            .ok_or(StorageError::SizeOverflow)?;
        let mut resident = Resident;
        self.push_observed(
            nodes,
            [None; 4],
            None,
            &mut None,
            &mut Memory::resume(&mut resident, live),
        )
        .map_err(|cause| resident_error(ControlledError::Native(cause)))
    }

    fn push_observed<A: Admission + ?Sized>(
        &mut self,
        nodes: &Statement,
        origins: [Option<SourceOriginId>; 4],
        statement: Option<usize>,
        source: &mut Option<&mut SourceOccurrences>,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), NativeParseError> {
        let (s, p, o, gname) = (&nodes[0], &nodes[1], &nodes[2], nodes.get(3));
        if let (
            Node::Iri(_) | Node::Bnode(_),
            Node::Iri(predicate),
            Node::Triple(ts, tp, to, _),
            None,
        ) = (s, p, o, gname)
            && predicate.as_str() == RDF_REIFIES
        {
            let rid = self.interner.atom(s, memory)?;
            let components = source
                .as_deref()
                .and_then(|source| source.components(origins[2]));
            if let Some(source) = source.as_deref_mut() {
                source.bind_native(origins[0], rid, memory)?;
            }
            let ss = self.interner.node(
                ts,
                &mut self.reifiers,
                components.map(|origins| origins[0]),
                source,
                memory,
            )?;
            let pp = self.interner.node(
                tp,
                &mut self.reifiers,
                components.map(|origins| origins[1]),
                source,
                memory,
            )?;
            let oo = self.interner.node(
                to,
                &mut self.reifiers,
                components.map(|origins| origins[2]),
                source,
                memory,
            )?;
            let row = set_reifier(
                &mut self.reifiers,
                &mut self.bound,
                rid,
                (ss, pp, oo),
                memory,
            )?;
            if let Some(source) = source.as_deref_mut() {
                source.bind_reference(
                    origins[1],
                    SourceSemanticReference::ConstantIri(RDF_REIFIES),
                    memory,
                )?;
                if let Some(components) = components {
                    source.bind_reference(
                        origins[2],
                        SourceSemanticReference::ConstructedTriple(components),
                        memory,
                    )?;
                }
                if let Some(statement) = statement {
                    source.associate_row(NativeSourceRow::Reifier(row), statement, memory)?;
                }
            }
            return Ok(());
        }
        let sid = self
            .interner
            .node(s, &mut self.reifiers, origins[0], source, memory)?;
        let pid = self
            .interner
            .node(p, &mut self.reifiers, origins[1], source, memory)?;
        let oid = self
            .interner
            .node(o, &mut self.reifiers, origins[2], source, memory)?;
        let gid = gname
            .map(|node| {
                self.interner
                    .node(node, &mut self.reifiers, origins[3], source, memory)
            })
            .transpose()?;
        let row = self.quads.len();
        push_lowering_row(&mut self.quads, (sid, pid, oid, gid), memory)?;
        if let (Some(source), Some(statement)) = (source.as_deref_mut(), statement) {
            source.associate_row(NativeSourceRow::Quad(row), statement, memory)?;
        }
        Ok(())
    }

    /// Freeze the accumulated tables into the in-memory [`SerGraph`].
    fn finish(self) -> SerGraph {
        SerGraph {
            terms: self.interner.terms,
            quads: self.quads,
            // The reifier row carries an optional graph slot; this first-party text
            // parser binds reifiers only in the DEFAULT graph (the `rdf:reifies`
            // shorthand is gated on `None` graph in `push`), so the slot is always
            // `None`. Annotations are left in `quads` here and reclassified by
            // `fold_statement_layer`'s pass 2 (the `annotations` table stays empty).
            reifiers: self.reifiers,
            ..Default::default()
        }
    }

    /// Dispose the temporary binding index before publishing or abandoning rows.
    fn release_bound<A: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        let bound = core::mem::take(&mut self.bound);
        let bytes =
            purrdf_core::hash::hash_table_retained_bound(&bound).ok_or(StorageError::SizeOverflow);
        drop(bound);
        let atoms = core::mem::take(&mut self.interner.atoms);
        let atom_bytes =
            purrdf_core::hash::hash_table_retained_bound(&atoms).ok_or(StorageError::SizeOverflow);
        drop(atoms);
        let triples = core::mem::take(&mut self.interner.triples);
        let triple_bytes = purrdf_core::hash::hash_table_retained_bound(&triples)
            .ok_or(StorageError::SizeOverflow);
        drop(triples);
        let bound = memory.release_bytes(bytes?);
        let atoms = memory.release_bytes(atom_bytes?);
        let triples = memory.release_bytes(triple_bytes?);
        bound.and(atoms).and(triples)
    }
}

/// Move a fixed-width native row through the original account. Governed
/// growth copies each row before committing the replacement; refusal leaves
/// the previous buffer intact and destroys/refunds only the unpublished copy.
/// Atom/triple indexes and term strings are not governed by this helper.
fn push_lowering_row<T: Copy, A: Admission + ?Sized>(
    rows: &mut Vec<T>,
    value: T,
    memory: &mut Memory<'_, A>,
) -> Result<(), StorageError> {
    memory.admission_mut().checkpoint(0)?;
    if !memory.admission().progress_enabled() {
        return memory.push(rows, value);
    }
    let required = rows
        .len()
        .checked_add(1)
        .ok_or(StorageError::SizeOverflow)?;
    if required > rows.capacity() {
        let capacity = purrdf_lex::allocation::growth_capacity::<T>(rows.capacity(), required)?;
        let replacement = memory.scope(|memory| {
            let mut replacement = Vec::new();
            memory.reserve(&mut replacement, capacity)?;
            for row in &*rows {
                memory.admission_mut().checkpoint(1)?;
                replacement.push(*row);
            }
            Ok(replacement)
        })?;
        let previous = std::mem::replace(rows, replacement);
        memory.release_vec(previous)?;
    }
    memory.admission_mut().checkpoint(1)?;
    rows.push(value);
    Ok(())
}

/// Destroy all temporary lowering arrays and lexical payloads after their
/// original consumer has finished reading them.
pub(super) fn release_lowered_graph_rows<A: Admission + ?Sized>(
    graph: SerGraph,
    memory: &mut Memory<'_, A>,
) -> Result<(), StorageError> {
    let SerGraph {
        terms,
        quads,
        reifiers,
        annotations,
        named_graphs,
        base,
    } = graph;
    let term_bytes = std::alloc::Layout::array::<SerTerm>(terms.capacity())
        .map_err(|_| StorageError::SizeOverflow)?
        .size();
    let term_strings = terms.into_iter().try_fold(term_bytes, |total, term| {
        [term.value, term.lang, term.direction]
            .into_iter()
            .flatten()
            .try_fold(total, |total, text| {
                let bytes = text.capacity();
                drop(text);
                total.checked_add(bytes).ok_or(StorageError::SizeOverflow)
            })
    });
    drop(base);
    let quads = memory.release_vec(quads);
    let reifiers = memory.release_vec(reifiers);
    let annotations = memory.release_vec(annotations);
    let named_graphs = memory.release_vec(named_graphs);
    let term_strings = memory.release_bytes(term_strings?);
    quads
        .and(reifiers)
        .and(annotations)
        .and(named_graphs)
        .and(term_strings)
}

/// Stage one native lowering under the same original parser context. Keeping
/// its result outside the child callback lets a final publication refusal
/// destroy/refund the unpublished row buffers before returning the first cause.
fn lower_statements_in_context<A: Admission, C: Progress>(
    statements: &[Statement],
    named_graphs: &[Node],
    source: Option<&mut SourceOccurrences>,
    context: &mut RunContext<A, C>,
) -> Result<SerGraph, TextError<C::Error>> {
    let mut staged = None;
    let result = context.native(|memory| {
        staged = Some(build_gts_graph_observed(
            statements,
            named_graphs,
            source,
            memory,
        )?);
        Ok(())
    });
    match result {
        Ok(()) => Ok(staged.expect("successful lowering staged its original graph")),
        Err(cause) => {
            if let Some(graph) = staged {
                let _ = context.release(|memory| release_lowered_graph_rows(graph, memory));
            }
            Err(cause)
        }
    }
}

/// Lower the flat statement list into the in-memory [`SerGraph`], reproducing
/// `from_nquads`'s `build_gts` (the `rdf:reifies` statement-layer shorthand,
/// first-seen interning, statement-order quads, encounter-order reifiers).
/// Term text, atom/triple indexes, row buffers, explicit reifier lookup and source
/// associations use this account. Temporary indexes die before publication.
fn build_gts_graph_observed<A: Admission + ?Sized>(
    statements: &[Statement],
    named_graphs: &[Node],
    source: Option<&mut SourceOccurrences>,
    memory: &mut Memory<'_, A>,
) -> Result<SerGraph, NativeParseError> {
    let mut source = source.filter(|source| source.is_active());
    let mut accumulator = GraphAccumulator::new();
    let mut declared = Vec::new();
    let result: Result<(), NativeParseError> = (|| {
        for (ordinal, nodes) in statements.iter().enumerate() {
            memory.admission_mut().checkpoint(1)?;
            let origins = source
                .as_deref()
                .map(|source| source.roots(ordinal))
                .transpose()?
                .unwrap_or([None; 4]);
            accumulator.push_observed(
                nodes,
                origins,
                source.as_ref().map(|_| ordinal),
                &mut source,
                memory,
            )?;
        }
        for (ordinal, name) in named_graphs.iter().enumerate() {
            memory.admission_mut().checkpoint(1)?;
            let id = accumulator.interner.atom(name, memory)?;
            if let Some(source) = source.as_deref_mut() {
                let origin = source.declarations.get(ordinal).copied().ok_or(
                    SourceAssociationError::MissingDeclaration {
                        declaration: ordinal,
                    },
                )?;
                source.bind_native(Some(origin), id, memory)?;
            }
            push_lowering_row(&mut declared, id, memory)?;
        }
        Ok(())
    })();
    let index_refund = accumulator
        .release_bound(memory)
        .map_err(NativeParseError::Storage);
    let result = result.and(index_refund);
    let mut graph = accumulator.finish();
    graph.named_graphs = declared;
    match result {
        Ok(()) => Ok(graph),
        Err(cause) => {
            let _ = release_lowered_graph_rows(graph, memory);
            Err(cause)
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────────
// Streaming line front-end
// ───────────────────────────────────────────────────────────────────────────────

/// The N-Triples / N-Quads parser driven ONE LINE AT A TIME, for a caller reading from
/// a `Read` rather than holding the document.
///
/// It is the SAME parser: [`push_line`](Self::push_line) calls [`parse_one_line`] —
/// the one copy of the grammar, which the buffered sequential path and the
/// chunk-parallel workers also call — and hands the statement straight to a
/// [`GraphAccumulator`], which is `build_gts` with its loop turned inside out. Because
/// the statement sequence and the lowering are identical, the frozen graph is identical:
/// the equivalence is structural, not a property re-established by testing (though
/// [`stream`](super::stream) tests it over a non-trivial corpus anyway).
///
/// What is genuinely different is RESIDENCY. The buffered path holds the whole source
/// text AND the whole `Vec<Statement>` alive while it lowers; this holds exactly one
/// line's text and one statement, dropping each before reading the next. The
/// accumulated graph is unavoidable — it is the output — but the two source-sized
/// buffers are gone.
///
/// Only line-oriented formats reach here. Turtle / TriG cannot: their `@prefix` /
/// `@base` directives rebind mid-document and their anonymous blank nodes mint labels
/// from a document-ordered counter, so a line has no meaning independent of the lines
/// before it. [`new`](Self::new) rejects them by name rather than silently mis-parsing.
pub(super) struct LineStreamParser {
    syntax: SyntaxProfile,
    accumulator: GraphAccumulator,
    /// N-Quads admits a fourth graph term; N-Triples does not.
    allow_graph: bool,
    /// The 1-based document line number of the NEXT line to be pushed.
    lineno: u64,
    /// The base in scope, for the diagnostic only — see [`TokenCursor::base`]. The
    /// streaming lane received the caller's base and dropped it on the floor, so it
    /// reported "no base IRI is in scope" to a caller who had supplied one, exactly as
    /// the buffered lane did.
    base: BaseScope,
}

impl LineStreamParser {
    /// Start a streaming parse of `format`, which MUST be N-Triples or N-Quads.
    pub(super) fn new(format: NativeRdfFormat, base: BaseScope) -> Result<Self, RdfDiagnostic> {
        let allow_graph = match format {
            NativeRdfFormat::NTriples => false,
            NativeRdfFormat::NQuads => true,
            other => {
                return Err(err(format!(
                    "{} is not a line-oriented format and cannot be parsed from a stream",
                    other.media_type()
                )));
            }
        };
        Ok(Self {
            syntax: SyntaxProfile::Rdf12,
            accumulator: GraphAccumulator::new(),
            allow_graph,
            lineno: 1,
            base,
        })
    }

    pub(super) const fn with_syntax(mut self, syntax: SyntaxProfile) -> Self {
        self.syntax = syntax;
        self
    }

    /// Feed the next physical line, in document order.
    ///
    /// `raw` is the line WITHOUT its `EOL` terminator — exactly what [`physical_lines`]
    /// yields for the buffered path, so the diagnostics (line, column, message) are the
    /// buffered path's diagnostics. The reader that feeds this (the `LineReader` in
    /// [`super::stream`]) cuts at the same `EOL ::= [#xD#xA]+`, including
    /// a lone `#xD`, which is the whole point: a line path that split differently would
    /// make a document's meaning depend on how it arrived.
    pub(super) fn push_line(&mut self, raw: &str) -> Result<(), RdfDiagnostic> {
        if let Some(nodes) =
            parse_one_line(raw, self.allow_graph, self.lineno, &self.base, self.syntax)?
        {
            self.accumulator.push(&nodes)?;
        }
        self.lineno = self.lineno.checked_add(1).ok_or_else(|| {
            RdfDiagnostic::error("native-codec-limit", "source line number exceeds u64::MAX")
        })?;
        Ok(())
    }

    /// Freeze the accumulated graph once the stream is exhausted.
    pub(super) fn finish(self) -> SerGraph {
        self.accumulator.finish()
    }
}

/// Record a reifier binding, idempotent on an identical rebind.
///
/// `rdf:reifies` is NOT a functional property: `<r> rdf:reifies <<( s p o1 )>>`
/// and `<r> rdf:reifies <<( s p o2 )>>` are both assertable, so a second,
/// different binding for one reifier is ordinary RDF 1.2 and every one of them
/// is kept. This does not make a quoted-triple TERM ambiguous: a triple term in
/// this model is SELF-reifying (its binding is keyed by its own term id), so it
/// never shares a key with a statement reifier.
fn set_reifier<A: Admission + ?Sized>(
    reifiers: &mut Vec<SerReifierRow>,
    bound: &mut purrdf_core::hash::table::HashTable<usize>,
    rid: usize,
    spo: SerTriple3,
    memory: &mut Memory<'_, A>,
) -> Result<usize, StorageError> {
    memory.admission_mut().checkpoint(1)?;
    let hash = purrdf_hash::fixed::hash_one(&(rid, spo));
    if let Some(&index) = bound.find_with_control(
        hash,
        |&index, _| Ok(reifiers[index].0 == rid && reifiers[index].1 == spo),
        &mut |units| memory.admission_mut().checkpoint(units),
    )? {
        return Ok(index);
    }
    let required = bound
        .len()
        .checked_add(1)
        .ok_or(StorageError::SizeOverflow)?;
    purrdf_core::hash::reserve_table_with_memory(
        bound,
        required,
        |&index| purrdf_hash::fixed::hash_one(&(reifiers[index].0, reifiers[index].1)),
        memory,
    )?;
    let index = reifiers.len();
    push_lowering_row(reifiers, (rid, spo, None), memory)?;
    if let Err(refusal) = bound.try_insert_unique_with_control(
        hash,
        index,
        |&index, _| {
            Ok(purrdf_hash::fixed::hash_one(&(
                reifiers[index].0,
                reifiers[index].1,
            )))
        },
        &mut |units| memory.admission_mut().checkpoint(units),
    ) {
        // This trailing Copy row has not been indexed or associated with any
        // source occurrence. Its backing allocation stays with the row owner.
        reifiers.truncate(index);
        return Err(match refusal.cause {
            ControlledError::Control(cause) => cause,
            ControlledError::Native(
                purrdf_core::hash::table::TryReserveError::CapacityOverflow,
            ) => StorageError::SizeOverflow,
            ControlledError::Native(purrdf_core::hash::table::TryReserveError::AllocError {
                ..
            }) => StorageError::AllocationFailed,
        });
    }
    Ok(index)
}

#[cfg(test)]
mod tests;
