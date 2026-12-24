// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native RDF text codecs.
//!
//! The codec-only backend that parses and serializes Turtle / TriG / N-Triples /
//! N-Quads / RDF/XML, emitting through the `purrdf-events` seam into the frozen
//! [`RdfDataset`] IR. The line/Turtle family and RDF/XML are now FIRST-PARTY (EPIC
//! `text_parse` for the line/Turtle family, `rdfxml` for RDF/XML); they no
//! longer route through the external `purrdf-gts` text/RDF-XML codecs. It implements
//! the narrow
//! [`RdfParserBackend`]/[`RdfSerializer`] traits and is **codec-only** — it never
//! touches a store, so it compiles under `--no-default-features --features gts`: the
//! text path needs no Store.
//!
//! [`GtsCodecBackend`] is the always-on native codec backend; every text
//! parse/serialize call site in the workspace routes through it.

mod media_type;
// The shared source/container routing identity that subsumes `media_type::classify`
// with pack-container awareness — the ONE place the pack extension/id literal is
// declared, consumed by the CLI so it never re-decides the pack literal itself.
mod source_format;
// First-party serialization model + the Turtle / TriG / N-Triples / N-Quads text
// serializers that walk it, replacing the external purrdf-gts text serializers.
// `pub(crate)` so the container bridge (`crate::gts::gts_to_ser`) can construct a
// `SerGraph` from a real purrdf-gts model graph read out of a bundle.
pub(crate) mod ser_model;
// `pub(crate)` so sibling ingest paths can reuse the SHARED
// `fold_statement_layer` (one fold, no drift).
pub(crate) mod parse;
mod serialize;
// First-party JSON-LD-star / YAML-LD-star codec: serializes the frozen IR to the PurRDF
// JSON-LD-star / YAML-LD-star surface and parses it back, walking the
// same first-party `SerGraph` the RDF text serializers use. The lowest crate the rdf /
// validate / pipeline consumers share, so all three call it here (the codec previously
// lived in `purrdf-pipeline::stages::yaml_ld`, above `rdf` and `validate`).
pub mod jsonld;
pub mod okf;
// First-party N-Triples / N-Quads / Turtle / TriG text parser: lowers
// directly to the in-memory GtsGraph the statement-layer fold consumes, replacing the
// purrdf-gts text codecs for the line/Turtle family.
mod acquisition;
mod retained;
mod text_parse;
// First-party RDF/XML codec: implements the W3C RDF/XML grammar in-repo on
// the workspace's one XML reader (`purrdf_lex::xml`), parsing straight into the frozen IR through the
// shared statement-layer fold and serializing from the first-party `SerGraph` —
// replacing the external purrdf-gts `rdf_codecs::{from_rdf_xml, to_rdf_xml}` codec
// entry points (the first-party mandate). It is fully purrdf-gts free.
mod rdfxml;
// First-party TriX codec ("Triples in XML"): a quads/named-graph XML serialization
// parsed on the same XML reader (`purrdf_lex::xml`) as `rdfxml` and serialized by
// hand-rolled deterministic XML emission from the first-party `SerGraph`.
mod trix;
// First-party HexTuples codec: a line-oriented NDJSON quads serialization, read and
// written through `purrdf_lex::json` into/from the first-party `SerGraph`.
mod hextuples;
// Opt-in triple → source-position side table (SARIF source tracing). A runtime option,
// NOT a Cargo feature; the default `NoSpans` collector monomorphizes the recording out
// so the pre-existing parse path is byte-identical.
mod profile;
mod source_occurrence;
mod span;
mod syntax;
pub use profile::{RdfProduction, SyntaxProfile, SyntaxRefusal};
// Per-format codec dispatch: the single `NativeRdfFormat` → behavior chokepoint. Holds
// the `RdfCodec` trait, the shared `LineCodec` for the line/Turtle family, and the
// `codec_for` resolver every parse/serialize call site routes through (replacing the
// scattered match-on-format arms). `pub(super)`, never part of the public API.
mod codec;
// Parsing from a `Read` without buffering the source: the line-oriented syntaxes
// (N-Triples / N-Quads / HexTuples) are consumed one line at a time through the SAME
// per-line grammar and the SAME lowering the buffered paths use, so the frozen dataset
// is identical while the source text and the intermediate statement list never become
// resident. Non-line-oriented grammars are read whole, as their syntax requires.
mod stream;

pub use acquisition::{NativeParseError, TextError as ParseControlError};
pub use media_type::{NativeRdfFormat, classify};
pub use parse::{
    ParseFailure, ParseOutcome, parse_dataset, parse_dataset_controlled,
    parse_dataset_controlled_with_syntax, parse_dataset_reporting_failure, parse_dataset_with,
    parse_dataset_with_language_tag_forms,
};
pub use retained::{BorrowedReadError, BorrowedSource, ParseRefusal, RetainedParse};
pub use source_format::{GTS_EXTENSIONS, PACK_EXTENSIONS, SourceFormat, classify_source};
pub use source_occurrence::{
    SourceAssociationError, SourceOccurrence, SourceOccurrences, SourceOriginId, SourceOriginKind,
    SourceRole, SourceRule, SourceSemanticReference, SourceStatementKind, SourceTermOrigin,
};
pub use span::{ParseOptions, SpanTable};
pub use stream::{
    EncodedReadError, EncodedReadOptions, EncodedReadOutcome, parse_dataset_from_encoded_reader,
    parse_dataset_from_reader, parse_dataset_from_reader_with_language_tag_forms,
    parse_dataset_from_reader_with_syntax,
};
// Bench/test-only sequential baseline for the chunk-parallel N-Triples/N-Quads path;
// hidden, unstable, not public API.
#[doc(hidden)]
pub use parse::parse_dataset_forced_sequential;
pub use serialize::{
    SerializeOptions, SerializeOutcome, SerializeReport, StatementLayer,
    empty_named_graphs_dropped, serialize_dataset, serialize_dataset_to_format,
    serialize_dataset_to_format_with_jsonld_options, serialize_dataset_to_writer,
    serialize_dataset_to_writer_with, serialize_dataset_with,
    serialize_dataset_with_jsonld_options,
};

use std::io::Write;

use purrdf_events::{RdfEventSink, RdfEventSource};

use crate::ir::FrozenDatasetSource;
use crate::{
    RdfDataset, RdfDiagnostic, RdfParseRequest, RdfParserBackend, RdfSerializeRequest,
    RdfSerializer,
};

/// Transcode a document from one native syntax to another, re-emitting it under the base
/// the SOURCE document itself declared.
///
/// This is the round trip the two base legs exist for, and the reason
/// [`ParseOutcome::document_base`] is reported rather than discarded. Ingress resolves the
/// document's relative references against whatever base ends up in force — the caller's,
/// or the one the document declares with Turtle's `@base`, a root `xml:base`, or a
/// JSON-LD `@context` `@base`. Egress then hands that SAME base to the serializer, so a
/// target syntax that can express a document base (the registry's `emits_base` column)
/// re-declares it and relativizes against it. The IRIs are absolute in the IR throughout;
/// only their SPELLING travels.
///
/// Without this the two legs did not meet: a caller could supply a base on the way in and
/// a base on the way out, but had no way to learn what the document's own base was, so
/// preserving it meant re-reading the source text by hand — a second, drifting base
/// parser in every consumer.
///
/// `base_iri` is the caller's base (RFC-3986 §5.1.2), used when the document declares
/// none. A document that declares one OVERRIDES it, exactly as it does on the parse leg.
/// A target that cannot express a base emits absolute IRIs and reports that in the
/// returned [`SerializeOutcome`]'s loss counters, unchanged.
///
/// # Errors
///
/// Propagates a parse failure of `bytes`, an unknown media type on either end, and a
/// serialize failure of the resulting dataset.
pub fn transcode_under_document_base(
    bytes: &[u8],
    from_media_type: &str,
    to: NativeRdfFormat,
    base_iri: Option<&str>,
) -> Result<SerializeOutcome, RdfDiagnostic> {
    let outcome = parse_dataset_with(bytes, from_media_type, base_iri, &ParseOptions::default())?;
    serialize_dataset_to_format(&*outcome.dataset, to, outcome.document_base_iri())
}

/// The native codec backend: a codec-only [`RdfParserBackend`] + [`RdfSerializer`] over
/// the `purrdf-gts` text codecs. Holds no state and references no store.
#[derive(Debug, Clone, Copy, Default)]
pub struct GtsCodecBackend;

impl RdfParserBackend for GtsCodecBackend {
    fn parse_into<S: RdfEventSink + ?Sized>(
        &self,
        request: RdfParseRequest<'_>,
        sink: &mut S,
    ) -> Result<(), RdfDiagnostic> {
        // Parse to a frozen dataset, then replay it into the caller's sink through the
        // in-repo frozen-IR source (which declares-before-reference and finishes the
        // sink). Driving the source IS the `finish` call, so the sink is left finished.
        //
        // This is a REPLAY, not a streaming emit, and the shape is forced rather than
        // chosen: the RDF 1.2 statement-layer fold is two-pass, so whether a row is a
        // base quad or an annotation depends on whether a possibly-LATER line binds its
        // subject with `rdf:reifies`. A row therefore cannot be emitted as an event when
        // it is read without risking the wrong classification. The request also arrives
        // as `&[u8]`, so the source is the caller's buffer either way.
        //
        // Streaming the SOURCE — reading a document without buffering it — is
        // [`parse_dataset_from_reader`], which is what the CLI's line-oriented lane
        // uses. It removes the source-side buffers; it does not and cannot remove the
        // dataset, for the reason above.
        let dataset = parse_dataset(request.bytes, request.media_type, request.base_iri)?;
        FrozenDatasetSource::new(&dataset)
            .drive(sink)
            .map_err(|e| RdfDiagnostic::from_native_cause("native-codec-replay", e))
    }
}

impl RdfSerializer for GtsCodecBackend {
    /// `request.base_iri` is the EGRESS base and reaches the codecs, mirroring the way
    /// [`RdfParserBackend::parse_into`] hands `request.base_iri` to the parse leg. Which
    /// formats apply it is the format registry's `emits_base` decision, taken once in
    /// `build_ser_graph`, not a per-backend one.
    fn serialize<W: Write>(
        &self,
        dataset: &RdfDataset,
        request: RdfSerializeRequest<'_>,
        output: W,
    ) -> Result<(), RdfDiagnostic> {
        serialize::serialize_into(
            dataset,
            request.media_type,
            request.graph,
            request.base_iri,
            output,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::ir::compare::datasets_isomorphic;
    use crate::{
        BlankScope, DatasetSink, RdfDatasetBuilder, RdfLiteral, RdfTextDirection, SerializeGraph,
        TermValue,
    };

    /// Round-trip a dataset through serialize → parse and assert isomorphism.
    fn round_trip(dataset: &RdfDataset, media_type: &str) -> Arc<RdfDataset> {
        let bytes =
            serialize_dataset(dataset, media_type, SerializeGraph::Dataset).expect("serialize");
        parse_dataset(&bytes, media_type, None).expect("re-parse")
    }

    fn assert_round_trips(dataset: &RdfDataset, media_type: &str) {
        let reparsed = round_trip(dataset, media_type);
        assert!(
            datasets_isomorphic(
                dataset,
                &reparsed,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None
                )
            )
            .unwrap(),
            "round-trip via {media_type} must be isomorphic"
        );
    }

    #[test]
    fn basic_graph_round_trips() {
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("https://e/s").unwrap();
        let p = b.intern_iri("https://e/p").unwrap();
        let o = b.intern_iri("https://e/o").unwrap();
        b.push_quad(s, p, o, None).unwrap();
        let rdf_type = b.intern_iri(purrdf_iri::vocab::rdf::TYPE).unwrap();
        let class = b.intern_iri("https://example.org/Type").unwrap();
        b.push_quad(s, rdf_type, class, None).unwrap();
        let ds = b.freeze().expect("freeze");
        // Every bidirectional format round-trips a basic graph isomorphically — JSON-LD /
        // YAML-LD alongside the FULL declared peer set (including TriX / HexTuples).
        for media_type in [
            "text/turtle",
            "application/n-triples",
            "application/trig",
            "application/n-quads",
            "application/rdf+xml",
            "application/trix",
            "application/x-hextuples",
            "application/ld+json",
            "application/ld+yaml",
        ] {
            assert_round_trips(&ds, media_type);
        }
    }

    #[test]
    fn jsonld_and_yamlld_emit_empty_context_and_absolute_iris() {
        let mut builder = RdfDatasetBuilder::new();
        let subject = builder.intern_iri("https://example.org/alice").unwrap();
        let predicate = builder.intern_iri("https://schema.org/name").unwrap();
        let object = builder.intern_literal(RdfLiteral::simple("Alice")).unwrap();
        builder.push_quad(subject, predicate, object, None).unwrap();
        let dataset = builder.freeze().expect("freeze");

        let json = jsonld::serialize_dataset_to_jsonld(&dataset).expect("JSON-LD");
        assert_eq!(
            json,
            "{\n  \"@context\": {},\n  \"@graph\": [\n    {\n      \"@id\": \"https://example.org/alice\",\n      \"https://schema.org/name\": {\n        \"@value\": \"Alice\"\n      }\n    }\n  ]\n}"
        );
        assert_round_trips(&dataset, "application/ld+json");

        let yaml = jsonld::serialize_dataset_to_yamlld(&dataset, None).expect("YAML-LD");
        let yaml_as_json = jsonld::yamlld_to_jsonld(yaml.as_bytes()).expect("YAML to JSON");
        let mut expected = purrdf_lex::json::read(&json).expect("expected JSON");
        let mut actual = purrdf_lex::json::read(&yaml_as_json).expect("actual JSON");
        expected.sort_keys();
        actual.sort_keys();
        assert_eq!(actual, expected);
        assert!(!yaml.contains("schema:"));
        assert!(yaml.contains("https://schema.org/name"));
        assert_round_trips(&dataset, "application/ld+yaml");
    }

    #[test]
    fn reifier_and_annotation_round_trip() {
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("https://e/s").unwrap();
        let p = b.intern_iri("https://e/p").unwrap();
        let o = b.intern_iri("https://e/o").unwrap();
        let triple = b.intern_triple(s, p, o).unwrap();
        let r = b.intern_iri("https://e/r").unwrap();
        let conf = b.intern_iri("https://e/confidence").unwrap();
        let val = b
            .intern_literal(RdfLiteral::typed(
                "0.9",
                "http://www.w3.org/2001/XMLSchema#decimal",
            ))
            .unwrap();
        b.push_reifier(r, triple).unwrap();
        b.push_annotation(r, conf, val).unwrap();
        let rdf_type = b.intern_iri(purrdf_iri::vocab::rdf::TYPE).unwrap();
        let class = b.intern_iri("https://example.org/Review").unwrap();
        b.push_annotation(r, rdf_type, class).unwrap();
        let ds = b.freeze().expect("freeze");
        assert_round_trips(&ds, "application/n-triples");
        assert_round_trips(&ds, "text/turtle");
        // The reifier/@annotation form also round-trips through JSON-LD/YAML-LD.
        assert_round_trips(&ds, "application/ld+json");
        assert_round_trips(&ds, "application/ld+yaml");
    }

    #[test]
    fn object_position_triple_term_round_trips_jsonld() {
        // A quad whose object is an RDF-1.2 triple term — the exact construct N-Quads
        // round-trips (`quoted_triple_term_round_trips`). The distinguishable `@triple`
        // encoding makes it round-trip losslessly through JSON-LD and YAML-LD too, so
        // `carries_star == true` is honest for these formats.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("https://e/s").unwrap();
        let p = b.intern_iri("https://e/p").unwrap();
        let o = b.intern_iri("https://e/o").unwrap();
        let inner = b.intern_triple(s, p, o).unwrap();
        let asserts = b.intern_iri("https://e/asserts").unwrap();
        b.push_quad(s, asserts, inner, None).unwrap();
        let ds = b.freeze().expect("freeze");
        assert_round_trips(&ds, "application/ld+json");
        assert_round_trips(&ds, "application/ld+yaml");
    }

    #[test]
    fn nested_triple_term_with_inner_reifier_round_trips_jsonld() {
        // A depth-2 nested triple term: the OUTER triple term's object is itself a
        // triple term (the INNER one) — the one position RDF 1.2 nests a triple
        // term in — and the inner triple carries a reifier + annotation. Every
        // other star round-trip test in this module nests only one level deep (a
        // triple term appearing in a quad's object position); this is the first to
        // nest a triple term INSIDE another triple term's component, which is the
        // only path that exercises the `encode_triple_component` /
        // `parse_triple_term` recursion (jsonld.rs) — previously zero coverage.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("https://e/s").unwrap();
        let p = b.intern_iri("https://e/p").unwrap();
        let o = b.intern_iri("https://e/o").unwrap();
        let inner = b.intern_triple(s, p, o).unwrap(); // depth-1 triple term: <<( s p o )>>
        let p2 = b.intern_iri("https://e/p2").unwrap();
        let o2 = b.intern_iri("https://e/o2").unwrap();
        let outer = b.intern_triple(o2, p2, inner).unwrap(); // depth-2: object is itself a triple term
        let subj = b.intern_iri("https://e/subj").unwrap();
        let asserts = b.intern_iri("https://e/asserts").unwrap();
        b.push_quad(subj, asserts, outer, None).unwrap(); // assert the nested term in object position

        // Reifier + annotation live on the INNER triple, not the outer one.
        let r = b.intern_iri("https://e/r").unwrap();
        let conf = b.intern_iri("https://e/confidence").unwrap();
        let val = b
            .intern_literal(RdfLiteral::typed(
                "0.9",
                "http://www.w3.org/2001/XMLSchema#decimal",
            ))
            .unwrap();
        b.push_reifier(r, inner).unwrap();
        b.push_annotation(r, conf, val).unwrap();

        let ds = b.freeze().expect("freeze");
        assert_round_trips(&ds, "application/ld+json");
        assert_round_trips(&ds, "application/ld+yaml");
    }

    #[test]
    fn annotation_inside_triple_component_is_rejected() {
        // The RDF 1.2 abstract syntax gives a triple *term* no annotation of its own —
        // annotation/reification is always a SEPARATE statement about a reifier
        // (`?r rdf:reifies <<( s p o )>>` plus annotation triples on `?r`). purrdf's own
        // encoder never emits `@annotation` nested inside a `@triple` component (see
        // `nested_triple_term_with_inner_reifier_round_trips_jsonld` above, where the
        // inner triple's annotation rides a separate reifier quad instead). So a
        // hand-authored document with `@annotation` under a `@triple` component's
        // `@subject`/`@object` is not a well-formed RDF-1.2 term shape and must hard-fail
        // rather than silently drop the annotation.
        let json = r#"{
            "@id": "https://e/s",
            "https://e/asserts": {
                "@triple": {
                    "@subject": {
                        "@id": "https://e/s",
                        "@annotation": {
                            "@id": "https://e/r",
                            "https://e/confidence": { "@value": "0.9" }
                        }
                    },
                    "@predicate": "https://e/p",
                    "@object": { "@id": "https://e/o" }
                }
            }
        }"#;
        let err = parse_dataset(json.as_bytes(), "application/ld+json", None)
            .expect_err("@annotation inside a @triple component must be rejected");
        assert_eq!(err.code, "native-jsonld-decode");
        assert_eq!(err.message, "triple components cannot carry annotations");
    }

    #[test]
    fn annotation_directly_inside_triple_object_is_rejected() {
        // An `@annotation` placed DIRECTLY inside the `@triple` object itself (a
        // SIBLING of `@subject`/`@predicate`/`@object`, not nested under a component)
        // is equally not well-formed RDF-1.2: a triple *term* carries no annotation of
        // its own. Previously this key was read past and silently ignored rather than
        // rejected.
        let json = r#"{
            "@id": "https://e/s",
            "https://e/asserts": {
                "@triple": {
                    "@subject": { "@id": "https://e/s" },
                    "@predicate": "https://e/p",
                    "@object": { "@id": "https://e/o" },
                    "@annotation": {
                        "@id": "https://e/r",
                        "https://e/confidence": { "@value": "0.9" }
                    }
                }
            }
        }"#;
        let err = parse_dataset(json.as_bytes(), "application/ld+json", None)
            .expect_err("@annotation directly inside a @triple object must be rejected");
        assert_eq!(err.code, "native-jsonld-decode");
        assert_eq!(
            err.message,
            "@triple requires exactly @subject, @predicate and @object"
        );
    }

    #[test]
    fn inline_triple_term_and_real_reifier_share_base_triple_round_trips_jsonld() {
        // The SAME base triple (s,p,o) is BOTH asserted as an object-position triple
        // term (which pushes a self-reifier sentinel keyed by the Triple-kind term
        // itself into `graph.reifiers`) AND carries a genuine IRI reifier with an
        // annotation. Building the JSON-LD `reifier_of` index used to sort ALL
        // `graph.reifiers` rows for a given (s,p,o) by their `@id`, including the
        // sentinel — but a `Triple`-kind term has no `@id`, so `term_id` returned
        // `Err` and the comparator's `.expect(...)` panicked. `reifier_of` must skip
        // Triple-kind sentinel rows so this collision no longer panics.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("https://e/s").unwrap();
        let p = b.intern_iri("https://e/p").unwrap();
        let o = b.intern_iri("https://e/o").unwrap();
        let inner = b.intern_triple(s, p, o).unwrap();
        let asserts = b.intern_iri("https://e/asserts").unwrap();
        let subj = b.intern_iri("https://e/subj").unwrap();
        b.push_quad(subj, asserts, inner, None).unwrap(); // object-position triple term for (s,p,o)
        let r = b.intern_iri("https://e/r").unwrap();
        let conf = b.intern_iri("https://e/confidence").unwrap();
        let val = b
            .intern_literal(RdfLiteral::typed(
                "0.9",
                "http://www.w3.org/2001/XMLSchema#decimal",
            ))
            .unwrap();
        b.push_reifier(r, inner).unwrap(); // real reifier on the SAME (s,p,o)
        b.push_annotation(r, conf, val).unwrap();
        let ds = b.freeze().expect("freeze");
        assert_round_trips(&ds, "application/ld+json");
        assert_round_trips(&ds, "application/ld+yaml");
    }

    #[test]
    fn triple_valued_annotation_round_trips_jsonld() {
        // An annotation whose VALUE is itself a triple term exercises the
        // annotation-value `@triple` path (`simple_term_value`'s `Triple` arm).
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("https://e/s").unwrap();
        let p = b.intern_iri("https://e/p").unwrap();
        let o = b.intern_iri("https://e/o").unwrap();
        let base = b.intern_triple(s, p, o).unwrap();
        let r = b.intern_iri("https://e/r").unwrap();
        b.push_reifier(r, base).unwrap();
        let derived = b.intern_iri("https://e/derivedFrom").unwrap();
        let x = b.intern_iri("https://e/x").unwrap();
        let y = b.intern_iri("https://e/y").unwrap();
        let z = b.intern_iri("https://e/z").unwrap();
        let ann_triple = b.intern_triple(x, y, z).unwrap();
        b.push_annotation(r, derived, ann_triple).unwrap();
        let ds = b.freeze().expect("freeze");
        assert_round_trips(&ds, "application/ld+json");
        assert_round_trips(&ds, "application/ld+yaml");
    }

    #[test]
    fn reifier_on_named_graph_triple_round_trips_jsonld() {
        // A reifier binding AND its annotation live on a triple INSIDE a named graph.
        // JSON-LD must thread the reifier/annotation graph slot, not force it to the
        // default graph — otherwise the round-trip is not isomorphic.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("https://e/s").unwrap();
        let p = b.intern_iri("https://e/p").unwrap();
        let o = b.intern_iri("https://e/o").unwrap();
        let g = b.intern_iri("https://e/g").unwrap();
        let triple = b.intern_triple(s, p, o).unwrap();
        let r = b.intern_iri("https://e/r").unwrap();
        let conf = b.intern_iri("https://e/confidence").unwrap();
        let val = b
            .intern_literal(RdfLiteral::typed(
                "0.9",
                "http://www.w3.org/2001/XMLSchema#decimal",
            ))
            .unwrap();
        b.push_quad(s, p, o, Some(g)).unwrap();
        b.push_reifier_in_graph(r, triple, Some(g)).unwrap();
        b.push_annotation_in_graph(r, conf, val, Some(g)).unwrap();
        let ds = b.freeze().expect("freeze");
        assert_round_trips(&ds, "application/ld+json");
        assert_round_trips(&ds, "application/ld+yaml");
    }

    #[test]
    fn same_base_triple_reified_differently_in_two_named_graphs_round_trips_jsonld() {
        // The SAME base triple (s,p,o) is asserted in TWO distinct named graphs, each
        // reified by a DIFFERENT reifier with a DIFFERENT annotation value. The
        // reifier/annotation lookup keys previously discarded the graph slot, so every
        // reifier for (s,p,o) got attached to the value object in EVERY graph carrying
        // that triple — fabricating reifier bindings the author never placed. Six quads
        // go in (2 asserted triples + 2 reifier bindings + 2 annotations); the round-trip
        // must come back isomorphic, not cross-contaminated to ~10 quads.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("https://e/s").unwrap();
        let p = b.intern_iri("https://e/p").unwrap();
        let o = b.intern_iri("https://e/o").unwrap();
        let g1 = b.intern_iri("https://e/g1").unwrap();
        let g2 = b.intern_iri("https://e/g2").unwrap();
        let triple = b.intern_triple(s, p, o).unwrap();
        let conf = b.intern_iri("https://e/confidence").unwrap();

        let r1 = b.intern_iri("https://e/r1").unwrap();
        let val1 = b
            .intern_literal(RdfLiteral::typed(
                "0.1",
                "http://www.w3.org/2001/XMLSchema#decimal",
            ))
            .unwrap();
        b.push_quad(s, p, o, Some(g1)).unwrap();
        b.push_reifier_in_graph(r1, triple, Some(g1)).unwrap();
        b.push_annotation_in_graph(r1, conf, val1, Some(g1))
            .unwrap();

        let r2 = b.intern_iri("https://e/r2").unwrap();
        let val2 = b
            .intern_literal(RdfLiteral::typed(
                "0.9",
                "http://www.w3.org/2001/XMLSchema#decimal",
            ))
            .unwrap();
        b.push_quad(s, p, o, Some(g2)).unwrap();
        b.push_reifier_in_graph(r2, triple, Some(g2)).unwrap();
        b.push_annotation_in_graph(r2, conf, val2, Some(g2))
            .unwrap();

        let ds = b.freeze().expect("freeze");
        assert_round_trips(&ds, "application/ld+json");
        assert_round_trips(&ds, "application/ld+yaml");
    }

    #[test]
    fn gts_codec_backend_reaches_jsonld_and_yamlld_no_side_door() {
        // The GENERIC backend (RdfParserBackend + RdfSerializer) reaches JSON-LD/YAML-LD
        // through classify + codec_for — proving no `native_codecs::jsonld::` side-door is
        // needed. A named-graph + reifier dataset exercises the star + dataset paths.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("https://e/s").unwrap();
        let p = b.intern_iri("https://e/p").unwrap();
        let o = b.intern_iri("https://e/o").unwrap();
        let g = b.intern_iri("https://e/g").unwrap();
        let triple = b.intern_triple(s, p, o).unwrap();
        let r = b.intern_iri("https://e/r").unwrap();
        let conf = b.intern_iri("https://e/confidence").unwrap();
        let val = b.intern_literal(RdfLiteral::simple("high")).unwrap();
        b.push_quad(s, p, o, Some(g)).unwrap();
        b.push_reifier_in_graph(r, triple, Some(g)).unwrap();
        b.push_annotation_in_graph(r, conf, val, Some(g)).unwrap();
        let ds = b.freeze().expect("freeze");

        let backend = GtsCodecBackend;
        for media_type in ["application/ld+json", "application/ld+yaml"] {
            // Serialize through the generic RdfSerializer.
            let mut bytes = Vec::new();
            backend
                .serialize(
                    &ds,
                    RdfSerializeRequest {
                        media_type,
                        graph: SerializeGraph::Dataset,
                        base_iri: None,
                    },
                    &mut bytes,
                )
                .expect("generic serialize");
            // Parse back through the generic RdfParserBackend into a frozen dataset.
            let mut sink = DatasetSink::new();
            backend
                .parse_into(
                    RdfParseRequest {
                        bytes: &bytes,
                        media_type,
                        base_iri: None,
                        source_name: None,
                    },
                    &mut sink,
                )
                .expect("generic parse");
            let reparsed = sink.into_dataset().expect("sink finished");
            assert!(
                datasets_isomorphic(
                    &ds,
                    &reparsed,
                    &mut purrdf_core::CanonicalizationControl::new(
                        purrdf_core::CANON_CORPUS_POLICY,
                        None
                    )
                )
                .unwrap(),
                "GtsCodecBackend round-trip via {media_type} must be isomorphic"
            );
        }
    }

    #[test]
    fn jsonld_yamlld_are_star_capable_no_rows_dropped() {
        // JSON-LD / YAML-LD are star-capable, so `serialize_dataset_to_format` reports
        // ZERO dropped statement rows even when the dataset carries reifiers/annotations.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("https://e/s").unwrap();
        let p = b.intern_iri("https://e/p").unwrap();
        let o = b.intern_iri("https://e/o").unwrap();
        let triple = b.intern_triple(s, p, o).unwrap();
        let r = b.intern_iri("https://e/r").unwrap();
        let conf = b.intern_iri("https://e/confidence").unwrap();
        let val = b.intern_literal(RdfLiteral::simple("high")).unwrap();
        b.push_quad(s, p, o, None).unwrap();
        b.push_reifier(r, triple).unwrap();
        b.push_annotation(r, conf, val).unwrap();
        let ds = b.freeze().expect("freeze");
        for format in [NativeRdfFormat::JsonLd, NativeRdfFormat::YamlLd] {
            let outcome = serialize_dataset_to_format(&ds, format, None).expect("serialize");
            assert_eq!(
                outcome.statement_rows_dropped, 0,
                "{format:?} is star-capable, so no statement rows drop"
            );
        }
    }

    #[test]
    fn registry_capabilities_stay_consistent_with_the_loss_ledger() {
        use crate::loss::{supports_quads, supports_stars};

        // The registry (FORMATS) and rdf-core::loss are two hand-maintained capability
        // tables that MUST agree. For every loss-named format, the descriptor bool equals
        // the independent loss.rs predicate — so neither can silently drift.
        let mut unnamed: Vec<NativeRdfFormat> = Vec::new();
        for descriptor in media_type::FORMATS {
            let format = descriptor.format;
            match format.loss_codec_name() {
                Some(name) => {
                    assert_eq!(
                        format.carries_star(),
                        supports_stars(name),
                        "{format:?} carries_star vs loss::supports_stars({name})"
                    );
                    assert_eq!(
                        format.supports_datasets(),
                        supports_quads(name),
                        "{format:?} supports_datasets vs loss::supports_quads({name})"
                    );
                }
                None => unnamed.push(format),
            }
        }
        // Every format carries a loss codec name, so no format silently escapes the
        // consistency check.
        assert_eq!(
            unnamed,
            Vec::new(),
            "every format must carry a loss codec name"
        );
    }

    #[test]
    fn rtl_literal_round_trips() {
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("https://e/s").unwrap();
        let p = b.intern_iri("https://e/p").unwrap();
        let lit = b
            .intern_literal(RdfLiteral {
                lexical_form: "\u{0645}\u{0631}\u{062d}\u{0628}\u{0627}".to_owned(),
                datatype: None,
                language: Some("ar".to_owned()),
                direction: Some(RdfTextDirection::Rtl),
            })
            .unwrap();
        b.push_quad(s, p, lit, None).unwrap();
        let ds = b.freeze().expect("freeze");
        assert_round_trips(&ds, "application/n-triples");
    }

    #[test]
    fn quoted_triple_term_round_trips() {
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("https://e/s").unwrap();
        let p = b.intern_iri("https://e/p").unwrap();
        let o = b.intern_iri("https://e/o").unwrap();
        let inner = b.intern_triple(s, p, o).unwrap();
        let asserts = b.intern_iri("https://e/asserts").unwrap();
        b.push_quad(s, asserts, inner, None).unwrap();
        let ds = b.freeze().expect("freeze");
        // FINDING: purrdf-gts 0.9.5's `to_turtle`/`to_ntriples`/`to_trig`/
        // `to_rdf_xml` event-source serializers CANNOT emit a quoted-triple term that
        // appears as a quad object — they hit a self-reifier "cycle while declaring
        // term N" (reproducible directly against purrdf-gts's own `from_nquads` output).
        // Only the `to_nquads` path handles the self-reifier sentinel. So a
        // quad-object triple term round-trips ONLY through N-Quads here. The IR + parse
        // path are correct (the GTS graph is byte-identical to purrdf-gts's native
        // `from_nquads` representation); this is a purrdf-gts serializer gap.
        assert_round_trips(&ds, "application/n-quads");
    }

    #[test]
    fn two_scope_blank_nodes_round_trip() {
        // Two same-label blanks in different scopes are distinct; the encoded
        // token (`x` vs `purrdfesc1_x`) survives the round trip as two distinct
        // blank nodes.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("https://e/s").unwrap();
        let p = b.intern_iri("https://e/p").unwrap();
        let b0 = b.intern_blank("x", BlankScope(0)).unwrap();
        let b1 = b.intern_blank("x", BlankScope(1)).unwrap();
        b.push_quad(s, p, b0, None).unwrap();
        b.push_quad(s, p, b1, None).unwrap();
        let ds = b.freeze().expect("freeze");
        // Two distinct blanks → two quads survive (a collapse would drop one).
        let reparsed = round_trip(&ds, "application/n-triples");
        assert_eq!(
            reparsed.quad_count(),
            2,
            "two distinct blanks stay distinct"
        );
    }

    #[test]
    fn distinct_legal_labels_never_conflate_on_a_text_round_trip() {
        // The class the encoding must never fold: five labels that are all legal
        // `BLANK_NODE_LABEL`s and all distinct. The dotted family (`a.b`, `a..b`,
        // `a...b`) was merged by the old dot-doubling egress, and `purrdfesc_abc`
        // was merged into `abc` by an un-image-checked marker decode. Each must
        // stay its own node, and the document must be a byte fixpoint from the
        // first write.
        let nt = "_:a.b <https://e/p1> \"a\" .\n\
                  _:a..b <https://e/p2> \"b\" .\n\
                  _:a...b <https://e/p3> \"c\" .\n\
                  _:purrdfesc_abc <https://e/p4> \"d\" .\n\
                  _:abc <https://e/p5> \"e\" .\n";
        let ds = parse_dataset(nt.as_bytes(), "application/n-triples", None).expect("parse");
        assert_eq!(ds.quad_count(), 5, "five distinct blank-node subjects");
        for label in ["a.b", "a..b", "a...b", "purrdfesc_abc", "abc"] {
            assert!(
                ds.term_id_by_blank(label, BlankScope::DEFAULT).is_some(),
                "`_:{label}` must intern verbatim at the default scope"
            );
        }

        // The parse -> serialize -> parse cycle is a byte fixpoint: re-serializing
        // the round-tripped dataset produces identical bytes a second time.
        let once = serialize_dataset(&ds, "application/n-triples", SerializeGraph::Dataset)
            .expect("serialize");
        let reparsed = parse_dataset(&once, "application/n-triples", None).expect("re-parse");
        let twice = serialize_dataset(&reparsed, "application/n-triples", SerializeGraph::Dataset)
            .expect("serialize again");
        assert_eq!(
            once, twice,
            "parse -> serialize round trip is a byte fixpoint"
        );
        assert_eq!(reparsed.quad_count(), 5, "all five nodes survive the cycle");
        assert!(
            datasets_isomorphic(
                &ds,
                &reparsed,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None
                )
            )
            .unwrap(),
            "round trip via N-Triples must be isomorphic"
        );
    }

    #[test]
    fn a_scope_envelope_and_its_literal_twins_stay_three_nodes() {
        // The scoped identity round trip: `("x", scope 2)` reaches the wire as its
        // envelope, and a document that ALSO spells the literal labels `x` and
        // `x.s2` keeps three distinct nodes.
        let nt = "_:purrdfesc2_x <https://e/p1> \"a\" .\n\
                  _:x <https://e/p2> \"b\" .\n\
                  _:x.s2 <https://e/p3> \"c\" .\n";
        let ds = parse_dataset(nt.as_bytes(), "application/n-triples", None).expect("parse");
        assert_eq!(ds.quad_count(), 3, "three distinct blank-node subjects");
        assert!(
            ds.term_id_by_blank("x", BlankScope(2)).is_some(),
            "the envelope decodes to (\"x\", scope 2)"
        );
        assert!(ds.term_id_by_blank("x", BlankScope::DEFAULT).is_some());
        assert!(ds.term_id_by_blank("x.s2", BlankScope::DEFAULT).is_some());

        let once = serialize_dataset(&ds, "application/n-triples", SerializeGraph::Dataset)
            .expect("serialize");
        assert_eq!(
            String::from_utf8(once.clone()).expect("utf-8"),
            nt,
            "every one of the three spellings is written back verbatim"
        );
        let reparsed = parse_dataset(&once, "application/n-triples", None).expect("re-parse");
        assert_eq!(reparsed.quad_count(), 3);
    }

    #[test]
    fn lexical_form_is_preserved_verbatim() {
        // B2 fidelity: the native path must NOT value-space-canonicalize typed literals.
        // "0.70", a "+00:00" dateTime, and "1.0E0" survive
        // parse → serialize → re-parse with their lexical form UNCHANGED.
        let cases = [
            ("0.70", "http://www.w3.org/2001/XMLSchema#decimal"),
            (
                "2024-01-01T00:00:00+00:00",
                "http://www.w3.org/2001/XMLSchema#dateTime",
            ),
            ("1.0E0", "http://www.w3.org/2001/XMLSchema#double"),
        ];
        for (lexical, datatype) in cases {
            let mut b = RdfDatasetBuilder::new();
            let s = b.intern_iri("https://e/s").unwrap();
            let p = b.intern_iri("https://e/p").unwrap();
            let lit = b
                .intern_literal(RdfLiteral::typed(lexical, datatype))
                .unwrap();
            b.push_quad(s, p, lit, None).unwrap();
            let ds = b.freeze().expect("freeze");
            let reparsed = round_trip(&ds, "application/n-triples");
            assert!(
                reparsed
                    .term_id_by_value(&TermValue::Literal {
                        lexical_form: lexical.to_owned(),
                        datatype: datatype.to_owned(),
                        language: None,
                        direction: None,
                    })
                    .is_some(),
                "lexical form `{lexical}^^{datatype}` must survive verbatim"
            );
        }
    }

    #[test]
    fn yamlld_adversarial_scalar_round_trips() {
        // The "Norway problem": YAML's implicit-typing resolver reinterprets bare
        // scalars like `true`, `no`, `~`, `1.0`, `0755`, or `2020-01-01` as
        // bool/null/number/timestamp on re-parse unless the emitter quotes them.
        // Every lexical form below is exactly one of those adversarial tokens; the
        // round-trip bar is LOSSLESS (`assert_round_trips` requires isomorphism), so
        // the YAML emitter must force-quote them rather than let a YAML reader's
        // default resolver re-coerce the type.
        let adversarial = [
            "true",
            "false",
            "null",
            "~",
            "no",
            "yes",
            "on",
            "off",
            "1.0",
            "0755",
            "0x1A",
            "1_000",
            "",
            "2020-01-01",
        ];
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("https://e/s").unwrap();
        for (i, scalar) in adversarial.iter().enumerate() {
            // The scalar as a plain literal — implied xsd:string (no datatype IRI).
            let p_plain = b.intern_iri(&format!("https://e/plain{i}")).unwrap();
            let plain = b.intern_literal(RdfLiteral::simple(*scalar)).unwrap();
            b.push_quad(s, p_plain, plain, None).unwrap();

            // The same scalar as an EXPLICIT (non-numeric, non-boolean) xsd:string
            // typed literal — the lexical form must survive verbatim either way.
            let p_typed = b.intern_iri(&format!("https://e/typed{i}")).unwrap();
            let typed = b
                .intern_literal(RdfLiteral::typed(
                    *scalar,
                    "http://www.w3.org/2001/XMLSchema#string",
                ))
                .unwrap();
            b.push_quad(s, p_typed, typed, None).unwrap();
        }
        let ds = b.freeze().expect("freeze");
        // JSON-LD as a control: JSON has no ambiguous bare-scalar resolver, so this
        // must always pass and isolates any failure to the YAML bridge.
        assert_round_trips(&ds, "application/ld+json");
        assert_round_trips(&ds, "application/ld+yaml");
    }

    #[test]
    fn backend_parses_into_event_sink() {
        let mut sink = DatasetSink::new();
        GtsCodecBackend
            .parse_into(
                RdfParseRequest {
                    bytes: b"<rel> <https://e/p> <https://e/o> .",
                    media_type: "text/turtle",
                    base_iri: Some("https://example.org/"),
                    source_name: Some("inline.ttl"),
                },
                &mut sink,
            )
            .expect("parse into sink");
        let dataset = sink.into_dataset().expect("sink finished");
        assert_eq!(dataset.quad_count(), 1);
        assert!(
            dataset
                .term_id_by_value(&TermValue::Iri("https://example.org/rel".to_owned()))
                .is_some()
        );
    }

    #[test]
    fn backend_serializes_default_graph_without_named_rows() {
        let mut b = RdfDatasetBuilder::new();
        let default_s = b.intern_iri("https://e/default-s").unwrap();
        let named_s = b.intern_iri("https://e/named-s").unwrap();
        let p = b.intern_iri("https://e/p").unwrap();
        let o = b.intern_iri("https://e/o").unwrap();
        let g = b.intern_iri("https://e/g").unwrap();
        b.push_quad(default_s, p, o, None).unwrap();
        b.push_quad(named_s, p, o, Some(g)).unwrap();
        let ds = b.freeze().expect("freeze");

        let bytes = serialize_dataset(&ds, "application/n-triples", SerializeGraph::DefaultGraph)
            .expect("serialize");
        let text = String::from_utf8(bytes).expect("utf8");
        assert!(text.contains("https://e/default-s"));
        assert!(!text.contains("https://e/named-s"));
        assert!(!text.contains("https://e/g"));
    }
}
