// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Per-format codec dispatch for the native RDF text codecs.
//!
//! [`RdfCodec`] is the single object-safe seam the [`NativeRdfFormat`] router resolves
//! to: [`codec_for`] maps each format to one `&'static dyn RdfCodec`, so the parse /
//! serialize / star-capability / span-capability decisions live in ONE place instead of
//! the parallel `match` arms that were scattered across [`parse`](super::parse) and
//! [`serialize`](super::serialize).
//!
//! The four line/Turtle-family formats (N-Triples / N-Quads / Turtle / TriG) share ONE
//! implementor ([`LineCodec`]) BY DESIGN — they share the [`text_parse`](super::text_parse)
//! front-end and the [`ser_model`](super::ser_model) serializers, so splitting them into
//! four codecs would shatter that fusion. RDF/XML, TriX and HexTuples are standalone
//! codecs whose implementors live beside their own codec functions
//! ([`super::rdfxml`], [`super::trix`], [`super::hextuples`]).
//!
//! This is a `pub(super)` INTERNAL organizing device, NOT a public seam — it never
//! leaves the `native_codecs` module. The crate's public contract stays the
//! `RdfParserBackend` / `RdfSerializer` traits in `purrdf-rdf-core`.

use std::sync::Arc;

use purrdf_core::sink::TextSink;
use purrdf_iri::BaseScope;

use super::media_type::NativeRdfFormat;
use super::ser_model::{self, SerGraph};
use super::span::NoSpans;
use super::text_parse::LineParseMode;
use crate::{RdfDataset, RdfDiagnostic};

/// One RDF text format's parse + serialize behavior. Object-safe so [`codec_for`] can
/// hand back a `&'static dyn RdfCodec` — a COLD dispatch boundary (the media-type
/// router), never the tokenizer hot loop, so the one indirect call it adds is not on any
/// measured path. The DATA capability predicates (`carries_star` /
/// `tokenizer_carries_spans` / `supports_datasets`) live on [`NativeRdfFormat`] itself,
/// backed by the [`FORMATS`](super::media_type::FORMATS) table, not on this behavior seam.
pub(super) trait RdfCodec {
    /// Parse `text` into the frozen IR on the hot (span-free) path. `mode` is honored
    /// only by [`LineCodec`] (the N-Triples/N-Quads chunk-parallel toggle); the
    /// standalone codecs ignore it. Every implementor is panic-guarded, matching the
    /// per-format guards the call sites applied before.
    /// The in-scope base stack is handed to EVERY codec, but what a codec may do with
    /// it is decided once, by the
    /// [`admits_relative_iri`](NativeRdfFormat::admits_relative_iri) column of the
    /// format registry — not per codec. A format whose grammar admits relative
    /// references resolves through [`BaseScope::resolve`]; one that does not routes
    /// through [`BaseScope::resolve_absolute_only`] and NEVER applies the base, so a
    /// relative reference fails identically whether or not a base was supplied.
    ///
    /// The scope is `&mut` because a document can MOVE it: Turtle's `@base`, RDF/XML's
    /// root `xml:base`, and JSON-LD's `@context` `@base` each rebind the base for the
    /// rest of the document. On return the scope holds the base actually in force at the
    /// END of the document, which is what [`ParseOutcome::document_base`] reports. A
    /// codec whose grammar has no base directive simply leaves it alone, so the answer is
    /// the caller's base — correctly, and without that codec having to say anything.
    ///
    /// [`ParseOutcome::document_base`]: super::parse::ParseOutcome::document_base
    fn parse(
        &self,
        text: &str,
        base: &mut BaseScope,
        mode: LineParseMode,
        census: Option<&mut crate::language_tag_forms::LanguageTagCensus>,
    ) -> Result<Arc<RdfDataset>, RdfDiagnostic>;

    /// Append this format's text for `graph` to `out`.
    ///
    /// The sink is the required half of the pair, and [`serialize`](Self::serialize) is
    /// derived from it rather than the other way round. A codec that only knew how to
    /// hand back a finished `String` forced every caller to accept one — including the
    /// callers that were about to copy it somewhere else — so the copy was structural
    /// rather than incidental.
    ///
    /// Implementors MUST append. `out` may already hold a document's worth of text, and
    /// a codec that cleared it or assumed it began empty would corrupt a caller writing
    /// more than one graph into one buffer.
    fn serialize_into(&self, graph: &SerGraph, out: &mut TextSink<'_>)
    -> Result<(), RdfDiagnostic>;
}

/// The shared implementor for the four line/Turtle-family formats, keyed by the wrapped
/// variant. They parse through one `text_parse` front-end and serialize through the
/// matching `ser_model` writer, so a SINGLE codec — not four — preserves that fusion.
pub(super) struct LineCodec(pub(super) NativeRdfFormat);

impl RdfCodec for LineCodec {
    fn parse(
        &self,
        text: &str,
        base: &mut BaseScope,
        mode: LineParseMode,
        census: Option<&mut crate::language_tag_forms::LanguageTagCensus>,
    ) -> Result<Arc<RdfDataset>, RdfDiagnostic> {
        // The hot path never records spans; the span-tracking path in
        // `parse_dataset_with` calls `text_parse_without_panicking` with a `SpanTable`
        // directly (a distinct monomorphization), so `NoSpans` stays zero-cost here.
        // The hot path does not report the document's prefix map; `parse_dataset_with`
        // reads it back through its own call of the same front-end.
        let mut context = super::acquisition::RunContext::new(
            purrdf_lex::allocation::Resident,
            purrdf_lex::control::Unmetered,
        );
        let graph = super::parse::text_parse_without_panicking(
            self.0,
            text,
            base,
            mode,
            &mut NoSpans,
            &mut Vec::new(),
            &mut context,
        )?;
        let dataset =
            super::parse::dataset_from_text_ser_graph_in_context(&graph, None, &mut context);
        let census = match (dataset.is_ok(), census) {
            (true, Some(census)) => census.record_text_graph(&graph),
            _ => Ok(()),
        };
        let cleanup =
            context.release(|memory| super::text_parse::release_lowered_graph_rows(graph, memory));
        let dataset = super::parse::finish_dataset_in_context(dataset, cleanup, &mut context)
            .map(Arc::new)
            .map_err(super::acquisition::resident_error)?;
        census?;
        Ok(dataset)
    }

    fn serialize_into(
        &self,
        graph: &SerGraph,
        out: &mut TextSink<'_>,
    ) -> Result<(), RdfDiagnostic> {
        // The four text formats append directly, so `out` is the only buffer their
        // bytes ever occupy — no per-line `String`, no join, no trailing-newline copy.
        match self.0 {
            NativeRdfFormat::Turtle => ser_model::write_turtle(graph, out)?,
            NativeRdfFormat::TriG => ser_model::write_trig(graph, out),
            NativeRdfFormat::NTriples => ser_model::write_ntriples(graph, out)?,
            NativeRdfFormat::NQuads => ser_model::write_nquads(graph, out),
            NativeRdfFormat::RdfXml
            | NativeRdfFormat::TriX
            | NativeRdfFormat::HexTuples
            | NativeRdfFormat::JsonLd
            | NativeRdfFormat::YamlLd => {
                unreachable!("LineCodec only wraps line/Turtle-family formats")
            }
        }
        Ok(())
    }
}

/// Resolve a [`NativeRdfFormat`] to its codec — the SINGLE format→behavior chokepoint.
///
/// The returned reference is `'static` via rvalue static promotion: every implementor is
/// a zero-sized (or `Copy`-enum-wrapping) value with no interior mutability and no
/// destructor, so `&Codec` promotes to a `&'static` borrow of a constant.
pub(super) fn codec_for(format: NativeRdfFormat) -> &'static dyn RdfCodec {
    match format {
        NativeRdfFormat::NTriples => &LineCodec(NativeRdfFormat::NTriples),
        NativeRdfFormat::NQuads => &LineCodec(NativeRdfFormat::NQuads),
        NativeRdfFormat::Turtle => &LineCodec(NativeRdfFormat::Turtle),
        NativeRdfFormat::TriG => &LineCodec(NativeRdfFormat::TriG),
        NativeRdfFormat::RdfXml => &super::rdfxml::RdfXmlCodec,
        NativeRdfFormat::TriX => &super::trix::TriXCodec,
        NativeRdfFormat::HexTuples => &super::hextuples::HexTuplesCodec,
        NativeRdfFormat::JsonLd => &super::jsonld::JsonLdCodec,
        NativeRdfFormat::YamlLd => &super::jsonld::YamlLdCodec,
    }
}
