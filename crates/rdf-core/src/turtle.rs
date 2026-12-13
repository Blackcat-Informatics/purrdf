// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native RDF 1.2 Turtle emitter for [`crate::store`] stores.
//!
//! This is a hand-written, full-IRI Turtle serializer over the purrdf model
//! ([`RdfQuad`] / [`RdfReifier`] / [`RdfAnnotation`] / [`RdfTerm`]). It exists
//! because a generic dump would rewrite the RDF 1.2 reifier shorthand
//! `<< s p o >>` into an extra `rdf:reifies` indirection node with opaque blank
//! labels — changing the *structure* of the document. The native reasoning lane
//! commits artifacts whose structure (`[] rdf:reifies <<( … )>>`, triple-term
//! objects via `purrdf:concludes <<( … )>>`, etc.) must be preserved, so this
//! emitter writes the clean full-IRI form the committed artifacts use.
//!
//! The emitter is intentionally *cosmetic-agnostic*: it emits FULL `<iri>` forms
//! everywhere (no prefix compaction). Banners / `@prefix` blocks are not the
//! emitter's concern — a caller may prepend a literal header. The drift gate
//! that guards the artifacts compares canonical quad sets (graph
//! isomorphism), so prefix compaction and comment banners are immaterial; the
//! triple/reifier/annotation *structure* is what must round-trip.
//!
//! ## Term forms
//!
//! - IRI: `<iri>`
//! - Blank node: `_:label` (or `[]` for an empty/anonymous reifier subject —
//!   see [`emit_reifier`] / [`emit_annotation`])
//! - Literal: `"lex"`, `"lex"@lang`, `"lex"@lang--ltr`/`"lex"@lang--rtl`, `"lex"^^<datatype>` (escaped)
//! - Triple term (RDF 1.2): `<<( <s> <p> <o> )>>` (non-asserting; distinct from
//!   the bare `<< s p o >>` reifier shorthand, which asserts the triple)
//!
//! ## Blank-node labels
//!
//! Every `_:` term this module writes goes through one encode helper, which
//! passes an unscoped label already legal under the exact W3C
//! `BLANK_NODE_LABEL` production straight through (byte-identical) and
//! otherwise rewrites it as the deterministic, injective envelope in
//! [`crate::blank_label`]. Emission is therefore **total** — every dataset
//! serializes — and the emitted document always re-lexes. Because a blank-node
//! label carries no meaning (RDF identifies blank nodes only up to renaming)
//! and the encoding is injective, the emitted document is isomorphic to the
//! input: co-reference is preserved and distinct blank nodes stay distinct.
//! Callers wanting labels of their own choosing rewrite the dataset first with
//! the explicit recourse operations (`canonical_relabel` / `skolemize` /
//! `deskolemize`).

use crate::sink::TextOut;
use crate::{
    QuadIds, RdfAnnotation, RdfDataset, RdfLiteral, RdfQuad, RdfReifier, RdfTerm, TermId, TermRef,
    blank_label::{LabelAlphabet, encode_blank_label, retarget_owned_label},
};
use purrdf_lex::term_syntax::{
    TRIPLE_TERM_CLOSE, TRIPLE_TERM_OPEN, write_blank, write_iri_for, write_literal_for,
};
use purrdf_xsd::datatype::XSD_STRING;
use std::borrow::Cow;

/// Append an `IRIREF` for the XML carrier: this emitter's artifacts are embedded
/// in XML text by the CL-dialect carrier, so DEL and the C1 controls are escaped
/// as well as what `IRIREF` forbids.
fn write_iri<W: TextOut + ?Sized>(iri: &str, out: &mut W) {
    write_iri_for(iri, purrdf_lex::iri_escape::Carrier::Xml, out);
}

/// The blank-node label this emitter writes after `_:` for an OWNED-model term:
/// the caller's label when it is already legal under the exact W3C
/// Turtle/SPARQL `BLANK_NODE_LABEL` production, otherwise the deterministic,
/// injective envelope ([`retarget_owned_label`]).
///
/// The input is an [`RdfTerm::BlankNode`](crate::RdfTerm::BlankNode) slot, which
/// already carries a `(label, scope)` pair encoded under the owned model's
/// unconstrained alphabet — so this RE-TARGETS that encoding into the Turtle
/// alphabet rather than escaping it a second time (which would envelope an
/// envelope and stop the round trip restoring label identity).
///
/// Encoding rather than refusing keeps serialization total: a blank-node label
/// carries no meaning (RDF identifies blank nodes only up to renaming), so a
/// rewritten label preserves the graph up to isomorphism, while an emitted
/// out-of-alphabet label would produce a document no conforming parser —
/// including PurRDF's own — could read back.
fn emit_blank_label(label: &str) -> Cow<'_, str> {
    retarget_owned_label(label, LabelAlphabet::BlankNodeLabel)
}

/// Percent-encode a string the way Python's `urllib.parse.quote(value, safe="")`
/// does: every byte that is not an *unreserved* URI character
/// (`A-Z a-z 0-9 - . _ ~`) is replaced by its uppercase `%XX` form.
///
/// Used to mint rule IRIs (`<base>rule/<encoded-name>`) byte-identically to the
/// retired Python `_rule_iri` so the inferred-closure / explanations artifacts
/// stay RDF-isomorphic to the committed files.
/// Mint the namespaced, percent-encoded rule IRI for a rule label.
///
/// `base` is the caller-supplied rule-IRI base (e.g. `https://example.org/vocab/rule/`)
/// and `rule_name` the firing rule's name. The result is `<base + encoded-name>`,
/// matching the retired Python `_rule_iri` byte-for-byte.
pub fn rule_iri(base: &str, rule_name: &str) -> String {
    format!(
        "{base}{}",
        purrdf_iri::percent::encode(rule_name, purrdf_iri::percent::UNRESERVED)
    )
}

/// Append an [`RdfLiteral`] in its canonical term form through
/// [`write_literal_for`]: `"lex"`, `"lex"@lang`, `"lex"@lang--dir` or
/// `"lex"^^<datatype>`, with an `xsd:string` datatype left unwritten.
///
/// A base direction exists only beside a language tag (RDF 1.2 Concepts §3.3);
/// the owned model can hold one without a tag, and that direction is not part
/// of any RDF 1.2 literal, so it is not written.
fn write_owned_literal<W: TextOut + ?Sized>(literal: &RdfLiteral, out: &mut W) {
    let language = literal.language.as_deref();
    write_literal_for(
        &literal.lexical_form,
        literal.datatype.as_deref().unwrap_or(XSD_STRING),
        purrdf_lex::iri_escape::Carrier::Xml,
        language,
        literal
            .direction
            .filter(|_| language.is_some())
            .map(crate::RdfTextDirection::as_str),
        out,
    );
}

/// Append one interned term to an existing Turtle/N-Triples output buffer.
///
/// This is the borrowed counterpart of [`emit_term`]: it resolves directly from
/// the frozen dataset and allocates neither an owned term tree nor an intermediate
/// rendered string. Every spelling is [`purrdf_lex::term_syntax`]'s (an escaped
/// `IRIREF`, the canonical literal with `xsd:string` elided, the `<<( … )>>`
/// delimiters). The blank node's `(label, scope)` pair is encoded into the
/// Turtle `BLANK_NODE_LABEL` alphabet in ONE step (via [`encode_blank_label`]),
/// so the buffer always holds a re-parsable term.
///
/// A triple term is written over a work list: its opening `<<( ` at once, then its
/// subject next, with the separators, the predicate, the object and the closing
/// ` )>>` held back in that order until the subject's whole nesting is written.
pub fn write_dataset_term<W: TextOut + ?Sized>(dataset: &RdfDataset, id: TermId, out: &mut W) {
    try_write_view_term(dataset, id, out).expect("a validated resident term is readable");
}

/// Append one term through the shared pinned, fallible read seam.
/// Text borrows stay inside each guard; traversal retains only compact IDs.
///
/// # Errors
/// Returns a typed source failure or invalid datatype reference. The caller must
/// discard or abort partial output when this function fails.
pub fn try_write_view_term<D: crate::DatasetView, W: TextOut + ?Sized>(
    dataset: &D,
    id: D::Id,
    out: &mut W,
) -> Result<(), crate::TermLookupError<D::ReadError>> {
    use crate::TermGuard as _;
    enum Step<Id> {
        Term(Id),
        Text(&'static str),
    }
    let mut held: Vec<Step<D::Id>> = Vec::new();
    let mut next = Some(Step::Term(id));
    while let Some(step) = next.take().or_else(|| held.pop()) {
        let id = match step {
            Step::Text(text) => {
                out.push_str(text);
                continue;
            }
            Step::Term(id) => id,
        };
        let guard = dataset.resolve(id).map_err(crate::TermLookupError::Read)?;
        match guard.term() {
            TermRef::Iri(iri) => write_iri(iri, out),
            TermRef::Blank { label, scope } => write_blank(
                &encode_blank_label(label, scope, LabelAlphabet::BlankNodeLabel),
                out,
            ),
            TermRef::Literal {
                lexical,
                datatype,
                language,
                direction,
            } => {
                let datatype_guard = dataset
                    .resolve(datatype)
                    .map_err(crate::TermLookupError::Read)?;
                let TermRef::Iri(datatype) = datatype_guard.term() else {
                    return Err(crate::TermLookupError::ForeignId);
                };
                write_literal_for(
                    lexical,
                    datatype,
                    purrdf_lex::iri_escape::Carrier::Xml,
                    language,
                    direction.map(crate::RdfTextDirection::as_str),
                    out,
                );
            }
            TermRef::Triple { s, p, o } => {
                out.push_str(TRIPLE_TERM_OPEN);
                out.push(' ');
                held.extend([
                    Step::Text(TRIPLE_TERM_CLOSE),
                    Step::Text(" "),
                    Step::Term(o),
                    Step::Text(" "),
                    Step::Term(p),
                    Step::Text(" "),
                ]);
                next = Some(Step::Term(s));
            }
        }
    }
    Ok(())
}

/// The `rdf:reifies` IRI every reifier binding is written under.
use purrdf_iri::vocab::rdf::REIFIES as RDF_REIFIES;

/// Append `s p o [g] .\n` — the one statement writer behind every `write_dataset_*`
/// entry point below, so the N-Triples and N-Quads spellings of a row cannot drift
/// apart in anything but the graph slot.
///
/// `graph` is `None` for the default graph AND for every triple-only projection;
/// `Some(id)` appends the fourth N-Quads term. A graph name is an IRI or a blank
/// node in the RDF 1.2 abstract syntax, but it is rendered through the same total
/// [`write_dataset_term`] as every other position rather than a partial match, for
/// the same reason that function is total.
fn write_dataset_statement<W: TextOut + ?Sized>(
    dataset: &RdfDataset,
    subject: TermId,
    predicate: TermId,
    object: TermId,
    graph: Option<TermId>,
    out: &mut W,
) {
    write_dataset_term(dataset, subject, out);
    out.push(' ');
    write_dataset_term(dataset, predicate, out);
    out.push(' ');
    write_dataset_term(dataset, object, out);
    if let Some(graph) = graph {
        out.push(' ');
        write_dataset_term(dataset, graph, out);
    }
    out.push_str(" .\n");
}

/// Append `<reifier> rdf:reifies <statement> [g] .\n`.
fn write_dataset_reifier_statement<W: TextOut + ?Sized>(
    dataset: &RdfDataset,
    reifier: TermId,
    statement: TermId,
    graph: Option<TermId>,
    out: &mut W,
) {
    write_dataset_term(dataset, reifier, out);
    out.push(' ');
    write_iri(RDF_REIFIES, out);
    out.push(' ');
    write_dataset_term(dataset, statement, out);
    if let Some(graph) = graph {
        out.push(' ');
        write_dataset_term(dataset, graph, out);
    }
    out.push_str(" .\n");
}

/// Append one ID-native quad as the same default-graph statement emitted by
/// [`emit_quad`]. The graph-name slot is intentionally ignored by this Turtle
/// projection, matching the owned emitter.
///
/// Ignoring the graph is only honest for a caller that has already established it
/// has nowhere to put one. A caller rendering a graph-CARRYING dataset wants
/// [`write_dataset_nquad`], which spells the slot out instead of dropping it.
pub fn write_dataset_quad<W: TextOut + ?Sized>(dataset: &RdfDataset, quad: QuadIds, out: &mut W) {
    write_dataset_statement(dataset, quad.s, quad.p, quad.o, None, out);
}

/// Append one ID-native quad as an N-Quads statement, CARRYING its graph slot:
/// `s p o .` in the default graph and `s p o g .` in a named one.
///
/// The graph-preserving twin of [`write_dataset_quad`]. A default-graph-only
/// dataset renders byte-identically through either, because an N-Quads line with
/// no graph term IS the N-Triples line — which is why widening a triple-only
/// egress to this writer never changes an existing document, and only ever adds
/// the term that was being dropped.
pub fn write_dataset_nquad<W: TextOut + ?Sized>(dataset: &RdfDataset, quad: QuadIds, out: &mut W) {
    write_dataset_statement(dataset, quad.s, quad.p, quad.o, quad.g, out);
}

/// Append one ID-native annotation row without materializing owned terms.
///
/// The annotation's own graph slot is dropped, exactly as [`write_dataset_quad`]
/// drops a base quad's; [`write_dataset_annotation_nquad`] keeps it.
pub fn write_dataset_annotation<W: TextOut + ?Sized>(
    dataset: &RdfDataset,
    reifier: TermId,
    predicate: TermId,
    object: TermId,
    out: &mut W,
) {
    write_dataset_statement(dataset, reifier, predicate, object, None, out);
}

/// Append one ID-native annotation row as an N-Quads statement, carrying the graph
/// slot the annotation was asserted in.
///
/// The RDF 1.2 statement layer is keyed PER GRAPH — one reifier id may be
/// annotated independently in two graphs — so an annotation's graph is content,
/// not decoration, and a graph-carrying egress that dropped it would silently
/// merge two graphs' annotations of the same reifier.
pub fn write_dataset_annotation_nquad<W: TextOut + ?Sized>(
    dataset: &RdfDataset,
    reifier: TermId,
    predicate: TermId,
    object: TermId,
    graph: Option<TermId>,
    out: &mut W,
) {
    write_dataset_statement(dataset, reifier, predicate, object, graph, out);
}

/// Append one ID-native reifier binding without materializing its statement tree.
///
/// The declaration's own graph slot is dropped;
/// [`write_dataset_reifier_nquad`] keeps it.
pub fn write_dataset_reifier<W: TextOut + ?Sized>(
    dataset: &RdfDataset,
    reifier: TermId,
    statement: TermId,
    out: &mut W,
) {
    write_dataset_reifier_statement(dataset, reifier, statement, None, out);
}

/// Append one ID-native reifier binding as an N-Quads statement, carrying the graph
/// slot the declaration was made in (see [`write_dataset_annotation_nquad`] for why
/// that slot is content).
pub fn write_dataset_reifier_nquad<W: TextOut + ?Sized>(
    dataset: &RdfDataset,
    reifier: TermId,
    statement: TermId,
    graph: Option<TermId>,
    out: &mut W,
) {
    write_dataset_reifier_statement(dataset, reifier, statement, graph, out);
}

/// Render an [`RdfTerm`] in Turtle term syntax WITHOUT applying the blank-node
/// label escape (full `<iri>`, `_:bnode`, literal, or the RDF 1.2 non-asserting
/// triple term `<<( <s> <p> <o> )>>`).
///
/// This is a DISPLAY surface for diagnostics, report identity strings and
/// `Display` impls — never document egress. A label outside the Turtle
/// `BLANK_NODE_LABEL` alphabet renders verbatim here, so a message can name the
/// caller's own label; [`emit_term`] is the egress form, which escapes it.
#[must_use]
pub fn display_term(term: &RdfTerm) -> String {
    let mut out = String::new();
    write_owned_term(term, &mut out, write_blank);
    out
}

/// Serialize an [`RdfTerm`] to its Turtle form (full `<iri>`, `_:bnode`, literal,
/// or the RDF 1.2 non-asserting triple term `<<( <s> <p> <o> )>>`).
///
/// A blank-node label outside the Turtle `BLANK_NODE_LABEL` alphabet is encoded
/// (via [`retarget_owned_label`]) rather than refused, so the rendered term
/// always re-lexes; the encoding is deterministic and injective, so blank-node
/// co-reference is preserved exactly.
#[must_use]
pub fn emit_term(term: &RdfTerm) -> String {
    let mut out = String::new();
    write_emitted_term(term, &mut out);
    out
}

/// Append [`emit_term`]'s form of `term` to `out`.
fn write_emitted_term(term: &RdfTerm, out: &mut String) {
    write_owned_term(term, out, |label, out| {
        write_blank(&emit_blank_label(label), out);
    });
}

/// Write an owned term in the [`purrdf_lex::term_syntax`] spelling, with `blank`
/// writing every blank node from its label.
///
/// A triple term is written as an RDF 1.2 triple term, `<<( s <p> o )>>`. The parens
/// matter — the bare `<< s p o >>` form is a *reifying triple* that ALSO asserts
/// `s p o` (and mints a reifier), so re-parsing it would grow the graph. A triple term
/// denotes the triple without asserting it, which is what every embedded position (a
/// triple-term object, or the `rdf:reifies` object via [`emit_reifier`]) requires.
///
/// The walk runs over a work list: a triple term's opening `<<( ` is written at once,
/// then its subject next, with the predicate, the object and the closing ` )>>` held
/// back in that order until the subject's whole nesting is written.
fn write_owned_term(term: &RdfTerm, out: &mut String, mut blank: impl FnMut(&str, &mut String)) {
    enum Step<'t> {
        Term(&'t RdfTerm),
        Iri(&'t str),
        Text(&'static str),
    }
    let mut held: Vec<Step<'_>> = Vec::new();
    let mut next = Some(Step::Term(term));
    while let Some(step) = next.take().or_else(|| held.pop()) {
        match step {
            Step::Text(text) => out.push_str(text),
            Step::Iri(iri) => write_iri(iri, out),
            Step::Term(RdfTerm::Triple(triple)) => {
                out.push_str(TRIPLE_TERM_OPEN);
                out.push(' ');
                held.extend([
                    Step::Text(TRIPLE_TERM_CLOSE),
                    Step::Text(" "),
                    Step::Term(&triple.object),
                    Step::Text(" "),
                    Step::Iri(&triple.predicate),
                    Step::Text(" "),
                ]);
                next = Some(Step::Term(&triple.subject));
            }
            Step::Term(RdfTerm::Iri(iri)) => write_iri(iri, out),
            Step::Term(RdfTerm::BlankNode(label)) => blank(label, out),
            Step::Term(RdfTerm::Literal(literal)) => write_owned_literal(literal, out),
        }
    }
}

/// Append `s <p> o` — the subject, predicate IRI and object of one statement,
/// every term through [`emit_term`]'s spelling.
fn write_emitted_statement(subject: &RdfTerm, predicate: &str, object: &RdfTerm, out: &mut String) {
    write_emitted_term(subject, out);
    out.push(' ');
    write_iri(predicate, out);
    out.push(' ');
    write_emitted_term(object, out);
}

/// Append ` <p> o`, one predicate-object pair of a property list.
fn write_emitted_property(predicate: &str, object: &RdfTerm, out: &mut String) {
    out.push(' ');
    write_iri(predicate, out);
    out.push(' ');
    write_emitted_term(object, out);
}

/// Emit a single quad as a Turtle statement line (`<s> <p> <o> .`).
///
/// The graph component (if any) is dropped — the emitter writes a single default
/// graph Turtle document, matching the native-lane artifacts (worlds are carried
/// as `purrdf:inWorld` annotations, not Turtle named graphs).
#[must_use]
pub fn emit_quad(quad: &RdfQuad) -> String {
    let mut out = String::new();
    emit_quad_into(quad, &mut out);
    out
}

pub(crate) fn emit_quad_into(quad: &RdfQuad, out: &mut String) {
    write_emitted_statement(&quad.subject, &quad.predicate, &quad.object, out);
    out.push_str(" .\n");
}

/// Emit a reifier binding as `<reifier> rdf:reifies <<( s p o )>> ; <pred> <obj> ; … .`
///
/// A blank-node reifier is emitted as the anonymous `[]` form **only when
/// annotations are folded onto it** — then the whole binding is one
/// self-contained Turtle statement, and `[]` correctly mints a fresh, distinct
/// node per call (the derived-axiom builder reuses the same blank-node *label*
/// for every reifier, so anonymising is what keeps them apart).
///
/// When `annotations` is empty the reifier's annotations are emitted as
/// *standalone* triples elsewhere (e.g. `asserted_turtle`), which reference
/// the reifier by its blank-node label. Emitting `[]` here would mint a new
/// anonymous node disconnected from those triples, silently severing the
/// reifier↔annotation link — so the blank node is emitted by its label instead.
/// A named reifier is always emitted as its term.
///
/// Each `(predicate, object)` pair takes a bare-IRI predicate (matching the
/// sibling [`RdfTriple`](crate::model::RdfTriple) / [`RdfAnnotation`] field convention) and a
/// structured [`RdfTerm`] object, rendered through [`emit_term`] — so a
/// blank-node object gets its label escaped and a literal object gets proper
/// quoting, the same guarantee every other position in this module carries.
/// A caller can no longer hand this function an already-rendered token that
/// bypasses that escaping.
#[must_use]
pub fn emit_reifier(reifier: &RdfReifier, annotations: &[(String, RdfTerm)]) -> String {
    let subject = match &reifier.reifier {
        RdfTerm::BlankNode(_) if !annotations.is_empty() => "[]".to_owned(),
        other => emit_term(other),
    };
    let mut out = subject;
    out.push(' ');
    write_iri(RDF_REIFIES, &mut out);
    out.push(' ');
    let statement = &reifier.statement;
    out.push_str(TRIPLE_TERM_OPEN);
    out.push(' ');
    write_emitted_statement(
        &statement.subject,
        &statement.predicate,
        &statement.object,
        &mut out,
    );
    out.push(' ');
    out.push_str(TRIPLE_TERM_CLOSE);
    for (predicate, object) in annotations {
        out.push_str(" ;\n  ");
        write_emitted_property(predicate, object, &mut out);
    }
    out.push_str(" .\n");
    out
}

/// Emit a free-standing resource: `<subject> a <type> ; <pred> <obj> ; … .`
///
/// Each `(predicate, object)` pair takes a bare-IRI predicate (matching the
/// sibling [`RdfTriple`](crate::model::RdfTriple) / [`RdfAnnotation`] field convention) and a
/// structured [`RdfTerm`] object, rendered through [`emit_term`] — the
/// generic "subject with a property list" writer the ledger / explanation
/// builders use. Routing the object through [`emit_term`] means a blank-node
/// object is label-escaped and a literal object is properly quoted, rather
/// than trusting the caller to have pre-rendered a safe token.
pub fn emit_resource(subject: &str, properties: &[(String, RdfTerm)]) -> String {
    let mut out = String::new();
    write_iri(subject, &mut out);
    for (index, (predicate, object)) in properties.iter().enumerate() {
        if index > 0 {
            out.push_str(" ;\n  ");
        }
        write_emitted_property(predicate, object, &mut out);
    }
    out.push_str(" .\n");
    out
}

/// Emit a standalone annotation triple `<reifier> <predicate> <object> .`.
///
/// Mostly used in tests; the production builders fold annotations onto a reifier
/// head via [`emit_reifier`].
#[must_use]
pub fn emit_annotation(annotation: &RdfAnnotation) -> String {
    let mut out = String::new();
    write_emitted_statement(
        &annotation.reifier,
        &annotation.predicate,
        &annotation.object,
        &mut out,
    );
    out.push_str(" .\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RdfTriple;

    fn iri(value: &str) -> RdfTerm {
        RdfTerm::iri(value)
    }

    #[test]
    fn a_rule_name_is_encoded_like_urllib_quote_with_nothing_safe() {
        // colon → %3A, hyphen kept, alnum kept (matches the committed rule IRIs).
        assert_eq!(
            rule_iri("", "el:subPropertyOf-transitive"),
            "el%3AsubPropertyOf-transitive"
        );
        // space → %20, slash → %2F, unreserved kept.
        assert_eq!(rule_iri("", "a b/c.d_e~f"), "a%20b%2Fc.d_e~f");
    }

    #[test]
    fn rule_iri_is_base_plus_encoded_name() {
        assert_eq!(
            rule_iri(
                "https://example.org/vocab/rule/",
                "el:subClassOf-transitive"
            ),
            "https://example.org/vocab/rule/el%3AsubClassOf-transitive"
        );
    }

    #[test]
    fn emit_term_iri_is_angle_bracketed() {
        assert_eq!(
            emit_term(&iri("http://example.org/a")),
            "<http://example.org/a>"
        );
    }

    #[test]
    fn emit_term_triple_term_uses_non_asserting_parens() {
        let triple = RdfTriple::new(
            iri("http://example.org/s"),
            "http://example.org/p",
            iri("http://example.org/o"),
        );
        assert_eq!(
            emit_term(&RdfTerm::triple(triple)),
            "<<( <http://example.org/s> <http://example.org/p> <http://example.org/o> )>>"
        );
    }

    #[test]
    fn write_dataset_term_triple_arm_uses_non_asserting_parens() {
        // Coverage for the ID-native (borrowed) writer's `TermRef::Triple` arm
        // directly: a triple-term OBJECT of an ordinary quad (not an
        // `rdf:reifies` statement) must serialize with the `<<( … )>>`
        // delimiter. Spelling it bare `<< … >>` would re-parse as a *reifying,
        // asserting* triple — a different, larger graph — so this asserts the
        // exact delimiter rather than only the component IRIs.
        let mut builder = crate::RdfDatasetBuilder::new();
        let s = builder.intern_iri("http://example.org/s").unwrap();
        let p = builder.intern_iri("http://example.org/p").unwrap();
        let o = builder.intern_iri("http://example.org/o").unwrap();
        let statement = builder.intern_triple(s, p, o).unwrap();
        let outer_s = builder.intern_iri("http://example.org/outer").unwrap();
        let outer_p = builder.intern_iri("http://example.org/concludes").unwrap();
        builder
            .push_quad(outer_s, outer_p, statement, None)
            .unwrap();
        let dataset = builder.freeze().expect("dataset freezes");

        let mut out = String::new();
        for quad in dataset.quads() {
            write_dataset_quad(&dataset, quad, &mut out);
        }
        assert_eq!(
            out,
            "<http://example.org/outer> <http://example.org/concludes> \
<<( <http://example.org/s> <http://example.org/p> <http://example.org/o> )>> .\n"
        );
    }

    fn owned_literal(literal: &RdfLiteral) -> String {
        let mut out = String::new();
        write_owned_literal(literal, &mut out);
        out
    }

    #[test]
    fn emit_literal_lang_and_datatype() {
        assert_eq!(
            owned_literal(&RdfLiteral::language_tagged("hello \"x\"", "en")),
            "\"hello \\\"x\\\"\"@en"
        );
        assert_eq!(
            owned_literal(&RdfLiteral::typed(
                "42",
                "http://www.w3.org/2001/XMLSchema#integer"
            )),
            "\"42\"^^<http://www.w3.org/2001/XMLSchema#integer>"
        );
    }

    #[test]
    fn an_xsd_string_literal_is_written_bare_and_every_other_datatype_kept() {
        assert_eq!(owned_literal(&RdfLiteral::typed("a", XSD_STRING)), "\"a\"");
        assert_eq!(owned_literal(&RdfLiteral::simple("a")), "\"a\"");
        let mut builder = crate::RdfDatasetBuilder::new();
        let s = builder.intern_iri("http://example.org/s").unwrap();
        let p = builder.intern_iri("http://example.org/p").unwrap();
        let string = builder
            .intern_literal(RdfLiteral::typed("a", XSD_STRING))
            .unwrap();
        let integer = builder
            .intern_literal(RdfLiteral::typed(
                "1",
                "http://www.w3.org/2001/XMLSchema#integer",
            ))
            .unwrap();
        builder.push_quad(s, p, string, None).unwrap();
        builder.push_quad(s, p, integer, None).unwrap();
        let dataset = builder.freeze().expect("dataset freezes");
        let mut out = String::new();
        write_dataset_term(&dataset, string, &mut out);
        out.push('|');
        write_dataset_term(&dataset, integer, &mut out);
        assert_eq!(
            out,
            "\"a\"|\"1\"^^<http://www.w3.org/2001/XMLSchema#integer>"
        );
    }

    #[test]
    fn the_literal_body_gains_the_backspace_and_form_feed_echars() {
        assert_eq!(
            owned_literal(&RdfLiteral::simple("a\u{8}b\u{c}c\u{1}\u{85}")),
            "\"a\\bb\\fc\\u0001\u{85}\""
        );
        assert_eq!(owned_literal(&RdfLiteral::simple("plain")), "\"plain\"");
    }

    #[test]
    fn predicate_and_datatype_iris_are_uchar_escaped_and_plain_ones_untouched() {
        // The owned writers hold any string: `>` and SPACE ride as UCHAR.
        let quad = RdfQuad {
            subject: iri("http://example.org/s"),
            predicate: "http://example.org/p>q r".to_owned(),
            object: RdfTerm::Literal(RdfLiteral::typed("v", "http://example.org/d t>")),
            graph_name: None,
            location: None,
        };
        assert_eq!(
            emit_quad(&quad),
            "<http://example.org/s> <http://example.org/p\\u003Eq\\u0020r> \
             \"v\"^^<http://example.org/d\\u0020t\\u003E> .\n"
        );
        let plain = RdfQuad {
            predicate: "http://example.org/p".to_owned(),
            object: iri("http://example.org/o"),
            ..quad
        };
        assert_eq!(
            emit_quad(&plain),
            "<http://example.org/s> <http://example.org/p> <http://example.org/o> .\n"
        );

        // A frozen dataset's IRIs are validated at intern time, so its
        // predicate slot goes through the same IRIREF writer as every term.
        let mut builder = crate::RdfDatasetBuilder::new();
        let s = builder.intern_iri("http://example.org/s").unwrap();
        let p = builder.intern_iri("http://example.org/p").unwrap();
        builder.push_quad(s, p, s, None).unwrap();
        let dataset = builder.freeze().expect("dataset freezes");
        let mut line = String::new();
        for quad in dataset.quads() {
            write_dataset_nquad(&dataset, quad, &mut line);
        }
        assert_eq!(
            line,
            "<http://example.org/s> <http://example.org/p> <http://example.org/s> .\n"
        );
    }

    #[test]
    fn emit_directional_literal_rtl() {
        use crate::model::RdfTextDirection;
        let lit = RdfLiteral {
            lexical_form: "hello".to_string(),
            datatype: None,
            language: Some("ar".to_string()),
            direction: Some(RdfTextDirection::Rtl),
        };
        let term = RdfTerm::Literal(lit);
        assert_eq!(emit_term(&term), "\"hello\"@ar--rtl");
    }

    #[test]
    fn emit_lang_literal_no_direction() {
        let lit = RdfLiteral {
            lexical_form: "x".to_string(),
            datatype: None,
            language: Some("en".to_string()),
            direction: None,
        };
        let term = RdfTerm::Literal(lit);
        assert_eq!(emit_term(&term), "\"x\"@en");
    }

    #[test]
    fn emit_reifier_blank_subject_is_anonymous_with_annotations() {
        let triple = RdfTriple::new(
            iri("http://example.org/s"),
            "http://example.org/p",
            iri("http://example.org/o"),
        );
        let reifier = RdfReifier::new(RdfTerm::blank_node("r0"), triple);
        let out = emit_reifier(
            &reifier,
            &[(
                "https://example.org/ontology#viaRule".to_owned(),
                iri("https://example.org/rule/x"),
            )],
        );
        // Anonymous reifier subject, rdf:reifies head, non-asserting triple term,
        // and the folded annotation — all in one statement.
        assert!(out.starts_with("[] <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> <<( "));
        assert!(out.contains("example.org/ontology#viaRule> <https://example.org/rule/x>"));
        assert!(out.trim_end().ends_with(" ."));
    }

    #[test]
    fn emit_reifier_blank_subject_keeps_label_without_annotations() {
        // With no folded annotations the reifier's annotations are emitted as
        // standalone triples that reference it by blank-node label, so the
        // reifier must keep that label (not collapse to an anonymous `[]`),
        // else the rdf:reifies binding is severed from its annotations.
        let triple = RdfTriple::new(
            iri("http://example.org/s"),
            "http://example.org/p",
            iri("http://example.org/o"),
        );
        let reifier = RdfReifier::new(RdfTerm::blank_node("r0"), triple);

        let out = emit_reifier(&reifier, &[]);
        assert!(
            out.starts_with("_:r0 <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> <<( "),
            "blank reifier must keep its label when annotations ride standalone: {out}"
        );

        // A standalone annotation triple on the same reifier resolves to the
        // very same blank node, so the link survives serialization.
        let annotation = RdfAnnotation::new(
            RdfTerm::blank_node("r0"),
            "https://example.org/ontology#viaRule",
            RdfTerm::iri("https://example.org/rule/x"),
        );
        assert!(emit_annotation(&annotation).starts_with("_:r0 "));
    }

    #[test]
    fn emit_term_escapes_an_illegal_blank_label_in_every_position() {
        use crate::blank_label::is_valid_blank_node_label;

        // A label outside the Turtle BLANK_NODE_LABEL alphabet is escaped, never
        // refused — in every emitting position, including nested inside a triple
        // term — so emission stays total and the output re-lexes.
        for label in ["a b", "<urn:x>", "trailing.", "-lead", "\u{D7}y"] {
            let token = emit_term(&RdfTerm::blank_node(label));
            let emitted = token
                .strip_prefix("_:")
                .expect("a blank term emits the `_:` prefix");
            assert!(
                is_valid_blank_node_label(emitted),
                "{label:?} emitted as {emitted:?}, which is not a legal label"
            );
            assert_ne!(emitted, label, "an illegal label must be rewritten");

            let triple = RdfTriple::new(
                RdfTerm::blank_node(label),
                "http://example.org/p",
                iri("http://example.org/o"),
            );
            for rendered in [
                emit_term(&RdfTerm::triple(triple.clone())),
                emit_quad(&RdfQuad {
                    subject: RdfTerm::blank_node(label),
                    predicate: "http://example.org/p".to_string(),
                    object: iri("http://example.org/o"),
                    graph_name: None,
                    location: None,
                }),
                emit_reifier(&RdfReifier::new(iri("http://example.org/r"), triple), &[]),
            ] {
                assert!(
                    rendered.contains(emitted),
                    "every emitting position writes the escaped label: {rendered}"
                );
                assert!(
                    !rendered.contains(&format!("_:{label}")),
                    "the raw label must never reach the document: {rendered}"
                );
            }
        }
        // display_term stays verbatim over the same labels: it is the diagnostic
        // surface an error message renders through, not document egress.
        assert_eq!(display_term(&RdfTerm::blank_node("a b")), "_:a b");
    }

    #[test]
    fn emit_term_escape_preserves_distinctness_of_blank_nodes() {
        // Two distinct labels — one legal, one whose escape could collide with
        // it if the escape image were unreserved — stay distinct on egress.
        let illegal = "a b";
        let twin = "purrdfesc_a_000020b";
        assert!(crate::blank_label::is_valid_blank_node_label(twin));
        assert_ne!(
            emit_term(&RdfTerm::blank_node(illegal)),
            emit_term(&RdfTerm::blank_node(twin))
        );
    }

    #[test]
    fn write_dataset_term_encodes_the_label_and_scope_together() {
        // The borrowed writer encodes the `(label, scope)` pair in ONE step: a
        // legal raw label at the default scope is written verbatim, while a
        // scoped pair or an illegal raw label becomes the envelope.
        let mut builder = crate::RdfDatasetBuilder::new();
        let good = builder.intern_blank("a.b", crate::BlankScope(4)).unwrap();
        let bad = builder
            .intern_blank("a b", crate::BlankScope::DEFAULT)
            .unwrap();
        let p = builder.intern_iri("http://example.org/p").unwrap();
        builder.push_quad(good, p, bad, None).unwrap();
        let dataset = builder.freeze().expect("dataset freezes");

        let mut out = String::new();
        write_dataset_term(&dataset, good, &mut out);
        assert_eq!(
            out, "_:purrdfesc4_a_00002Eb",
            "a scoped pair is written as its envelope"
        );

        let mut out = String::new();
        write_dataset_term(&dataset, bad, &mut out);
        assert_eq!(out, "_:purrdfesc_a_000020b");

        let mut lines = String::new();
        for quad in dataset.quads() {
            write_dataset_quad(&dataset, quad, &mut lines);
        }
        assert_eq!(
            lines,
            "_:purrdfesc4_a_00002Eb <http://example.org/p> _:purrdfesc_a_000020b .\n"
        );
    }

    #[test]
    fn emit_resource_property_list() {
        let out = emit_resource(
            "https://example.org/ontology#dl-el-crosscheck",
            &[
                (
                    "http://www.w3.org/1999/02/22-rdf-syntax-ns#type".to_owned(),
                    iri("https://example.org/ontology#CrosscheckLedger"),
                ),
                (
                    "https://example.org/ontology#consistent".to_owned(),
                    RdfTerm::Literal(RdfLiteral::typed(
                        "true",
                        "http://www.w3.org/2001/XMLSchema#boolean",
                    )),
                ),
            ],
        );
        assert!(out.contains("<https://example.org/ontology#dl-el-crosscheck>"));
        assert!(out.contains("#type> <https://example.org/ontology#CrosscheckLedger> ;"));
        assert!(
            out.contains("#consistent> \"true\"^^<http://www.w3.org/2001/XMLSchema#boolean> .")
        );
    }

    #[test]
    fn emit_reifier_annotation_object_escapes_hostile_blank_label() {
        // A structured annotation object whose blank label is illegal under
        // BLANK_NODE_LABEL must be escaped, exactly like every other emitting
        // position in this module — the caller can no longer hand this
        // function an already-rendered token that bypasses that guarantee.
        // (`crates/rdf/tests` carries the companion full-document round-trip
        // through the native Turtle parser.)
        use crate::blank_label::is_valid_blank_node_label;

        let triple = RdfTriple::new(
            iri("http://example.org/s"),
            "http://example.org/p",
            iri("http://example.org/o"),
        );
        let reifier = RdfReifier::new(iri("http://example.org/r"), triple);
        for label in ["bad label", "a\u{d7}b"] {
            let out = emit_reifier(
                &reifier,
                &[(
                    "http://example.org/annotates".to_owned(),
                    RdfTerm::blank_node(label),
                )],
            );
            assert!(
                !out.contains(&format!("_:{label}")),
                "the raw hostile label must never reach the document: {out}"
            );
            let token = out
                .rsplit("_:")
                .next()
                .expect("emitted annotation carries a blank-node token")
                .trim_end_matches(" .\n");
            assert!(
                is_valid_blank_node_label(token),
                "{label:?} emitted as {token:?}, which is not a legal label: {out}"
            );
            assert_ne!(token, label, "an illegal label must be rewritten");
        }
    }

    #[test]
    fn emit_resource_property_escapes_hostile_blank_label() {
        // Same guarantee as emit_reifier, for the sibling property-list writer:
        // a hostile blank-node object label must be escaped, not written
        // verbatim.
        use crate::blank_label::is_valid_blank_node_label;

        for label in ["bad label", "a\u{d7}b"] {
            let out = emit_resource(
                "http://example.org/subject",
                &[(
                    "http://example.org/annotates".to_owned(),
                    RdfTerm::blank_node(label),
                )],
            );
            assert!(
                !out.contains(&format!("_:{label}")),
                "the raw hostile label must never reach the document: {out}"
            );
            let token = out
                .rsplit("_:")
                .next()
                .expect("emitted resource carries a blank-node token")
                .trim_end_matches(" .\n");
            assert!(
                is_valid_blank_node_label(token),
                "hostile label emitted as {token:?}, which is not a legal label: {out}"
            );
            assert_ne!(token, label, "an illegal label must be rewritten");
        }
    }

    // ── The walks over nested triple terms ─────────────────────────────────────────

    /// A test-only owned-model twin of a generated term value whose triple-term
    /// predicates are IRIs.
    fn owned(value: &crate::TermValue) -> RdfTerm {
        use crate::TermValue;
        match value {
            TermValue::Triple { s, p, o } => {
                let TermValue::Iri(predicate) = &**p else {
                    unreachable!("the generator was asked for IRI predicates")
                };
                RdfTerm::triple(RdfTriple::new(owned(s), predicate.clone(), owned(o)))
            }
            TermValue::Iri(iri) => RdfTerm::iri(iri.clone()),
            TermValue::Blank { label, .. } => RdfTerm::blank_node(label.clone()),
            TermValue::Literal {
                lexical_form,
                datatype,
                language,
                direction,
            } => RdfTerm::literal(RdfLiteral {
                lexical_form: lexical_form.clone(),
                datatype: Some(datatype.clone()),
                language: language.clone(),
                direction: *direction,
            }),
        }
    }

    /// The recursive reference of [`display_term`] (`display`) and [`emit_term`].
    fn reference_render(term: &RdfTerm, display: bool) -> String {
        match term {
            RdfTerm::Triple(triple) => format!(
                "<<( {} <{}> {} )>>",
                reference_render(&triple.subject, display),
                purrdf_lex::iri_escape::escape_for(
                    &triple.predicate,
                    purrdf_lex::iri_escape::Carrier::Xml
                ),
                reference_render(&triple.object, display)
            ),
            leaf if display => display_term(leaf),
            leaf => emit_term(leaf),
        }
    }

    /// The recursive reference of [`write_dataset_term`].
    fn reference_dataset_term(dataset: &RdfDataset, id: TermId) -> String {
        match dataset.resolve(id) {
            TermRef::Triple { s, p, o } => {
                let TermRef::Iri(predicate) = dataset.resolve(p) else {
                    unreachable!("a stored triple term's predicate is an IRI")
                };
                format!(
                    "<<( {} <{}> {} )>>",
                    reference_dataset_term(dataset, s),
                    purrdf_lex::iri_escape::escape_for(
                        predicate,
                        purrdf_lex::iri_escape::Carrier::Xml
                    ),
                    reference_dataset_term(dataset, o)
                )
            }
            _ => {
                let mut out = String::new();
                write_dataset_term(dataset, id, &mut out);
                out
            }
        }
    }

    /// The work-list writers spell every generated term exactly as their recursive
    /// references do, nested triple terms included.
    #[test]
    fn the_term_writers_agree_with_their_recursive_references_on_generated_terms() {
        let mut nested = 0;
        for seed in 0..400_u64 {
            let mut state = seed;
            let mut budget = 8;
            let value = crate::term_fixture::term_value(
                &mut state,
                purrdf_testkit::rng::splitmix64_next,
                &mut budget,
                crate::term_fixture::TermShape::WellFormed,
            );
            nested += usize::from(budget < 7);
            let term = owned(&value);
            assert_eq!(
                display_term(&term),
                reference_render(&term, true),
                "seed {seed}"
            );
            assert_eq!(
                emit_term(&term),
                reference_render(&term, false),
                "seed {seed}"
            );

            let mut builder = crate::RdfDatasetBuilder::new();
            let id = builder.intern_owned_term(&term).unwrap();
            let holder = builder.intern_iri("http://example.org/holder").unwrap();
            builder.push_quad(holder, holder, id, None).unwrap();
            let dataset = builder.freeze().expect("a generated term freezes");
            let id = dataset
                .quads()
                .next()
                .expect("the dataset holds the one quad")
                .o;
            let mut written = String::new();
            write_dataset_term(&dataset, id, &mut written);
            assert_eq!(written, reference_dataset_term(&dataset, id), "seed {seed}");
        }
        assert!(nested > 0, "some generated term nests a triple term in one");
    }

    /// An owned triple term a hundred thousand levels deep is displayed and emitted on
    /// a thread whose whole stack is 128 KiB.
    #[test]
    fn a_hundred_thousand_level_owned_term_is_written_on_a_128_kib_thread() {
        const LEVELS: usize = 100_000;
        purrdf_stack::on_stack(128 * 1024, || {
            let mut term = iri("http://example.org/o");
            for _ in 0..LEVELS {
                term = RdfTerm::triple(RdfTriple::new(
                    term,
                    "http://example.org/p",
                    iri("http://example.org/o"),
                ));
            }
            let level = "<<( ".len() + " <http://example.org/p> <http://example.org/o> )>>".len();
            let innermost = "<http://example.org/o>".len();
            for written in [display_term(&term), emit_term(&term)] {
                assert_eq!(written.len(), LEVELS * level + innermost);
                assert!(written.starts_with("<<( <<( "));
            }
            // The owned model's drop is iterative too.
            drop(term);
        })
        .expect("the thread starts");
    }
}
