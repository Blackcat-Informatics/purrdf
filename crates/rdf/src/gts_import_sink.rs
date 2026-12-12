// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The **authoritative** GTS ingestion path: an [`RdfDatasetBuilder`]-backed
//! [`ResolvedSink`] that preserves per-segment blank-node scope while folding
//! into the immutable IR (C2.a).
//!
//! `purrdf_gts::reader::read()` folds every segment into one append-order term
//! table, which destroys per-segment blank-node scope (the same `_:b1` label in
//! two different segments names two *different* nodes, but the folded table loses
//! that). The only place segment identity survives is the streaming sink
//! callbacks, each of which carries a `segment_index`. This importer therefore
//! drives [`purrdf_gts::reader::read_to_sink`] through a
//! [`SegmentResolver`](purrdf_gts::segment_decode::SegmentResolver) and interns
//! each segment's blank nodes under a per-segment [`BlankScope`] — making this the
//! correctness-bearing ingestion path for blank-node scope (see
//! `docs/design/819-rdf-ir-dataflow.md`, *Appendix C0.2* and the
//! `bnode-scope-flatten` loss code).
//!
//! # Subsumed decode core
//!
//! GTS-frame decode and per-segment two-phase resolution — the event-order
//! independence that lets a quoted-triple `Term` resolve regardless of whether
//! its `reifies` binding arrived before or after it — live EXACTLY ONCE in
//! [`purrdf_gts::segment_decode`]. [`SinkImporter`] is the immutable-IR emit
//! target: it implements [`ResolvedSink`], interning resolved terms into an
//! [`RdfDatasetBuilder`], pushing resolved quad / reifier / annotation rows, and
//! mapping the four structured decode failures onto rich [`RdfDiagnostic`]
//! locations. The [`SegmentResolver`](purrdf_gts::segment_decode::SegmentResolver)
//! owns the buffering, sorted-key resolution order, and per-segment flush.
//!
//! Per the no-optionality / hard-fail doctrine, a *genuinely* dangling term id or
//! reifier binding — one still unresolved after ALL of a segment's events are
//! seen — is an `Err`, never a silent skip. Only the merely out-of-order case
//! resolves.

use crate::gts_core::metadata_value_from_cbor;
use crate::gts_import_blobs::BlobCollector;
use purrdf_core::cdt_blank::BlankBinding;
use purrdf_gts::model::{Diagnostic, OpaqueNode, Signature, StreamableInfo, Suppression};
use purrdf_gts::reader::{BlobPayload, BlobRefusal, FrameContext};
use purrdf_gts::segment_decode::{NativeQuadReplay, ResolvedSink, SegmentResolver};
use purrdf_hash::hex;
use purrdf_lex::cbor::Value;

use crate::{
    BlankScope, GtsBundle, RdfDatasetBuilder, RdfDiagnostic, RdfEnvelope, RdfLocation,
    RdfLookaside, RdfMetadataValue, RdfOpaqueNodeRecord, RdfSegmentRecord, RdfSignatureRecord,
    RdfSuppressionRecord, TermId, TermRef,
};

mod export;
mod indexed;
mod reached_language;
pub use export::{
    GtsTextExport, export_gts_rdf_nquads_from_reader_with_dictionary,
    export_gts_rdf_nquads_with_dictionary, export_gts_rdf_nquads_with_dictionary_and_limits,
};
pub use indexed::import_gts_indexed_term;

/// The immutable-IR emit target for GTS ingestion: an [`RdfDatasetBuilder`] that
/// interns each segment's blank nodes under a per-segment [`BlankScope`]. The
/// GTS-frame decode and two-phase resolution that drive it live once in
/// [`purrdf_gts::segment_decode`]; this type only interns resolved terms, pushes
/// resolved rows, and maps decode failures onto [`RdfDiagnostic`] locations.
struct SinkImporter<'a> {
    blobs: Option<BlobCollector<'a>>,
    frames: Option<&'a mut crate::gts_import_blobs::OpenFrameScratch<'a>>,
    native_quads: Option<NativeQuadReplay>,
    /// The fallible IR builder we intern terms and push structure into.
    builder: RdfDatasetBuilder,
    /// Out-of-band material accumulated from blob / signature / suppression /
    /// segment-head / opaque events.
    lookaside: RdfLookaside,
    /// Losses of the read that the dataset cannot represent.
    losses: purrdf_core::LossLedger,
    language_census: Option<reached_language::ReachedLanguage<'a>>,
}

impl SinkImporter<'_> {
    fn intern_literal_parts(
        &mut self,
        segment_index: u64,
        gts_id: usize,
        lexical: &str,
        datatype: Option<TermId>,
        lang: Option<&str>,
        direction: Option<&str>,
    ) -> Result<TermId, RdfDiagnostic> {
        let datatype = match datatype {
            Some(id) => match self.builder.resolve(id) {
                TermRef::Iri(iri) => Some(iri.to_string()),
                other => {
                    return Err(sink_term_error(
                        RdfDiagnostic::error(
                            "rdf-ir-literal-datatype-not-iri",
                            format!("GTS literal datatype must resolve to an IRI, got {other:?}"),
                        ),
                        segment_index,
                        gts_id,
                    ));
                }
            },
            None => None,
        };
        let direction = crate::gts_resolve::parse_gts_direction(direction, lang)?;
        let mut resident = purrdf_lex::allocation::Resident;
        let bytes = self.builder.native_buffer_bytes()?;
        let mut memory = purrdf_lex::allocation::Memory::resume(&mut resident, bytes);
        if let Some(tag) = lang {
            if let Some(census) = &mut self.language_census {
                census.literal(segment_index, gts_id, lexical, tag, direction)?;
            }
            crate::gts_language_fold::record_language_fold_loss(
                &mut self.losses,
                lexical,
                (tag, direction),
                crate::gts_language_fold::FoldSite {
                    logical: "gts:sink",
                    segment: Some(segment_index),
                    term: gts_id as u64,
                },
                &mut memory,
            )?;
        }
        Ok(self.builder.intern_literal_parts_bound_with_memory(
            lexical,
            datatype.as_deref(),
            lang,
            direction,
            BlankBinding::Ambient(segment_scope(segment_index)?),
            &mut memory,
        )?)
    }

    fn new() -> Self {
        Self {
            blobs: None,
            frames: None,
            native_quads: None,
            builder: RdfDatasetBuilder::new(),
            lookaside: RdfLookaside::default(),
            losses: purrdf_core::LossLedger::new(),
            language_census: None,
        }
    }
}

fn segment_scope(segment_index: u64) -> Result<BlankScope, RdfDiagnostic> {
    use purrdf_lex::allocation::{CapacityError, CapacitySpace, StorageError};
    let index = CapacityError::slot(
        CapacitySpace::ImportBlankScopes,
        segment_index,
        // The scopes above are reserved for synthetic GTS projections and queries.
        u64::from(purrdf_core::blank_label::MAX_ALLOCATED_SCOPE),
    )
    .map_err(|error| {
        let mut diagnostic = RdfDiagnostic::from(StorageError::Capacity(error));
        "gts-scope-limit".clone_into(&mut diagnostic.code);
        diagnostic.with_location(RdfLocation::logical("gts:sink").with_gts_segment(segment_index))
    })?;
    let scope = u32::try_from(index + 1).map_err(|_| StorageError::SizeOverflow)?;
    Ok(BlankScope(scope))
}

impl ResolvedSink for SinkImporter<'_> {
    fn frame_scratch(
        &mut self,
    ) -> Option<std::io::Result<Box<dyn purrdf_lex::cbor::ReplayStorage>>> {
        if let Some(frames) = self.frames.as_deref_mut() {
            return Some(frames());
        }
        self.blobs.as_mut().and_then(BlobCollector::frame_scratch)
    }
    type Id = TermId;
    type Error = RdfDiagnostic;

    fn intern_iri(
        &mut self,
        segment_index: u64,
        gts_id: usize,
        iri: &str,
    ) -> Result<TermId, RdfDiagnostic> {
        if iri.is_empty() {
            return Err(RdfDiagnostic::error(
                "rdf-ir-iri-missing-value",
                "GTS IRI term requires a non-empty value",
            )
            .with_location(
                RdfLocation::logical("gts:sink")
                    .with_gts_segment(segment_index)
                    .with_gts_term(gts_id as u64),
            ));
        }
        Ok(self.builder.intern_iri(iri)?)
    }

    // Per-segment scope isolation (C0.2): scope = segment_index + 1 so the SAME
    // blank label in different segments interns to DISTINCT ids, while scope 0
    // stays reserved for the default/global scope.
    fn intern_blank(
        &mut self,
        segment_index: u64,
        _gts_id: usize,
        label: &str,
    ) -> Result<TermId, RdfDiagnostic> {
        let scope = segment_scope(segment_index)?;
        Ok(self.builder.intern_blank(label, scope)?)
    }

    fn intern_anonymous_blank(
        &mut self,
        segment_index: u64,
        gts_id: usize,
        _wire_label: Option<&str>,
    ) -> Result<TermId, RdfDiagnostic> {
        use crate::gts_resolve::{SYNTHETIC_BLANK_SCOPE, anonymous_blank_label};

        segment_scope(segment_index)?;
        let label = anonymous_blank_label(Some(segment_index), gts_id).to_string();
        Ok(self.builder.intern_blank(&label, SYNTHETIC_BLANK_SCOPE)?)
    }

    /// A triple term that states no triple is a blank node of the one scope no
    /// segment owns (`segment_scope` stops short of it), so no document label
    /// denotes it.
    fn intern_unbound_triple(
        &mut self,
        segment_index: u64,
        gts_id: usize,
    ) -> Result<TermId, RdfDiagnostic> {
        segment_scope(segment_index)?;
        let label =
            crate::gts_resolve::unbound_triple_label(Some(segment_index), gts_id).to_string();
        Ok(self
            .builder
            .intern_blank(&label, crate::gts_resolve::SYNTHETIC_BLANK_SCOPE)?)
    }

    /// GTS *does* carry RDF 1.2 base direction (`purrdf-gts`'s `Term` has a
    /// `direction: Option<String>` slot), so it is parsed here via
    /// [`parse_gts_direction`](crate::gts_resolve::parse_gts_direction) and
    /// preserved onto the literal — direction is NOT a projection loss on this
    /// path. The datatype id is already resolved; it MUST resolve to an IRI.
    fn intern_literal(
        &mut self,
        segment_index: u64,
        gts_id: usize,
        lexical: String,
        datatype: Option<TermId>,
        lang: Option<String>,
        direction: Option<String>,
    ) -> Result<TermId, RdfDiagnostic> {
        self.intern_literal_parts(
            segment_index,
            gts_id,
            &lexical,
            datatype,
            lang.as_deref(),
            direction.as_deref(),
        )
    }

    fn intern_stored_literal(
        &mut self,
        segment_index: u64,
        gts_id: usize,
        term: purrdf_gts::dictionary::TermLease,
        datatype: Option<TermId>,
    ) -> Result<TermId, RdfDiagnostic> {
        self.intern_literal_parts(
            segment_index,
            gts_id,
            term.value.as_deref().unwrap_or_default(),
            datatype,
            term.lang.as_deref(),
            term.direction.as_deref(),
        )
    }

    fn intern_triple(
        &mut self,
        _segment_index: u64,
        _gts_id: usize,
        s: TermId,
        p: TermId,
        o: TermId,
    ) -> Result<TermId, RdfDiagnostic> {
        Ok(self.builder.intern_triple(s, p, o)?)
    }

    fn resolved_triple_source(
        &mut self,
        segment_index: u64,
        key: usize,
        components: purrdf_gts::model::Triple3,
    ) -> Result<(), RdfDiagnostic> {
        if let Some(census) = &mut self.language_census {
            census.triple(segment_index, key, components)?;
        }
        Ok(())
    }

    fn emitted_row_source(
        &mut self,
        segment_index: u64,
        terms: &[usize],
        graph: Option<usize>,
    ) -> Result<(), RdfDiagnostic> {
        if let Some(census) = &mut self.language_census {
            census.row(segment_index, terms, graph)?;
        }
        Ok(())
    }

    fn push_quad(
        &mut self,
        segment_index: u64,
        s: TermId,
        p: TermId,
        o: TermId,
        g: Option<TermId>,
    ) -> Result<(), RdfDiagnostic> {
        if let Some(rows) = self.native_quads.as_mut() {
            return rows
                .push(segment_index, purrdf_core::QuadIds { s, p, o, g })
                .map_err(replay_import_failure);
        }
        self.builder.push_quad(s, p, o, g)?;
        Ok(())
    }

    fn push_reifier(
        &mut self,
        _segment_index: u64,
        reifier: TermId,
        s: TermId,
        p: TermId,
        o: TermId,
        g: Option<TermId>,
    ) -> Result<(), RdfDiagnostic> {
        let triple_term = self.builder.intern_triple(s, p, o)?;
        self.builder
            .push_reifier_in_graph(reifier, triple_term, g)?;
        Ok(())
    }

    fn push_annotation(
        &mut self,
        _segment_index: u64,
        reifier: TermId,
        p: TermId,
        o: TermId,
        g: Option<TermId>,
    ) -> Result<(), RdfDiagnostic> {
        self.builder.push_annotation_in_graph(reifier, p, o, g)?;
        Ok(())
    }

    fn err_dangling_term(&self, segment_index: u64, gts_id: usize, role: &str) -> RdfDiagnostic {
        RdfDiagnostic::error(
            "rdf-ir-dangling-term-ref",
            format!(
                "GTS {role} references segment-{segment_index} term id {gts_id}, \
                 which no `term` event introduced"
            ),
        )
        .with_location(
            RdfLocation::logical("gts:sink")
                .with_gts_segment(segment_index)
                .with_gts_term(gts_id as u64),
        )
    }

    fn err_nesting_limit(&self, segment_index: u64, gts_id: usize) -> RdfDiagnostic {
        sink_term_error(
            RdfDiagnostic::error(
                "rdf-ir-term-nesting-limit",
                "GTS triple-term nesting depth limit exceeded",
            ),
            segment_index,
            gts_id,
        )
    }

    fn err_unbound_triple(&self, segment_index: u64, gts_id: usize) -> RdfDiagnostic {
        sink_term_error(
            RdfDiagnostic::error(
                "rdf-ir-unbound-triple-term",
                "GTS triple term names neither its own components nor a reifier",
            ),
            segment_index,
            gts_id,
        )
    }

    fn err_missing_reifier(&self, segment_index: u64, reifier: usize) -> RdfDiagnostic {
        RdfDiagnostic::error(
            "rdf-ir-missing-reifier-binding",
            format!(
                "GTS triple term references reifier {reifier} in segment \
                 {segment_index} with no recorded binding"
            ),
        )
        .with_location(
            RdfLocation::logical("gts:sink")
                .with_gts_segment(segment_index)
                .with_gts_reifier(reifier as u64),
        )
    }

    fn suppression(
        &mut self,
        _segment_index: u64,
        suppression: &Suppression,
    ) -> Result<(), RdfDiagnostic> {
        self.lookaside.suppressions.push(RdfSuppressionRecord {
            reason: suppression.reason.clone(),
            // `by` is a segment-local term id; we record it as a display hint
            // only, never as a cross-dataset id (C0.8).
            by: suppression.by.map(|term_id| format!("term#{term_id}")),
            targets: suppression
                .targets
                .iter()
                .map(metadata_value_from_cbor)
                .collect(),
        });
        Ok(())
    }

    fn blob(
        &mut self,
        _segment_index: u64,
        digest: &str,
        meta: Option<&Value>,
    ) -> Result<(), RdfDiagnostic> {
        if let Some(blobs) = &self.blobs {
            // Export consumes only the RDF dataset and admitted payloads. Avoid
            // copying unrestricted blob metadata into an unused lookaside.
            if blobs.is_inline_export() {
                return Ok(());
            }
            blobs.check_metadata_before_retention(digest, meta)?;
        }
        let metadata = match meta.map(metadata_value_from_cbor) {
            Some(RdfMetadataValue::Map(map)) => map,
            Some(value) => {
                let mut map = std::collections::BTreeMap::new();
                map.insert("value".to_owned(), value);
                map
            }
            None => std::collections::BTreeMap::new(),
        };
        let media_type = metadata
            .get("mt")
            .and_then(RdfMetadataValue::as_text)
            .map(str::to_owned);
        let representation = metadata
            .get("rep")
            .and_then(RdfMetadataValue::as_text)
            .map(str::to_owned);
        self.lookaside.blobs.push(crate::RdfBlobRecord {
            digest: digest.to_owned(),
            media_type,
            representation,
            decoded_len: None,
            metadata,
            // The streaming sink delivers a blob's digest + metadata, not its
            // payload. The content digest above is the blob_id reference; the
            // streaming path records no segment-head origin here, whereas the
            // folded read path (`gts::blob_records`) populates it.
            origin: None,
        });
        Ok(())
    }

    fn frame(&mut self, ctx: FrameContext<'_>) -> Result<(), RdfDiagnostic> {
        if let Some(blobs) = &mut self.blobs {
            blobs.frame(ctx)?;
        }
        Ok(())
    }

    fn blob_encoded_limit(&self) -> Option<usize> {
        self.blobs.as_ref().map(BlobCollector::encoded_limit)
    }

    fn blob_decode_limit(&self) -> Option<usize> {
        self.blobs.as_ref().map(BlobCollector::decode_limit)
    }

    fn frame_decode_limit(&self) -> Option<usize> {
        self.blobs.as_ref().map(BlobCollector::frame_decode_limit)
    }

    fn blob_payload(&mut self, payload: BlobPayload<'_>) -> Result<(), RdfDiagnostic> {
        if let Some(blobs) = &mut self.blobs {
            blobs.payload(payload)?;
        }
        Ok(())
    }

    fn blob_refused(&mut self, refusal: BlobRefusal<'_>) -> Result<(), RdfDiagnostic> {
        if let Some(blobs) = &mut self.blobs {
            blobs.refused(refusal)?;
        }
        Ok(())
    }

    fn opaque(&mut self, _segment_index: u64, opaque: &OpaqueNode) -> Result<(), RdfDiagnostic> {
        if self
            .blobs
            .as_ref()
            .is_some_and(BlobCollector::is_inline_export)
        {
            // The export does not return an envelope; diagnostics still decide
            // whether this frame loss is admissible immediately afterward.
            return Ok(());
        }
        self.lookaside.opaque_nodes.push(RdfOpaqueNodeRecord {
            id: hex::encode(&opaque.id),
            frame_type: opaque.frame_type.clone(),
            reason: opaque.reason.clone(),
            signature_status: opaque.sigstat.clone(),
            public_metadata: opaque.pub_meta.as_ref().map(metadata_value_from_cbor),
        });
        Ok(())
    }

    fn signature(
        &mut self,
        _segment_index: u64,
        signature: &Signature,
    ) -> Result<(), RdfDiagnostic> {
        self.lookaside.signatures.push(RdfSignatureRecord {
            frame_id: hex::encode(&signature.frame_id),
            key_id: signature.kid.clone(),
            status: signature.status.clone(),
            has_cose: signature.cose.is_some(),
        });
        Ok(())
    }

    fn segment_head(&mut self, segment_index: u64, head: &[u8]) -> Result<(), RdfDiagnostic> {
        if let Some(blobs) = &mut self.blobs {
            blobs.segment_head(segment_index, head)?;
        }
        // Grow/patch the per-segment record with its head id.
        self.ensure_segment_record(segment_index).head = Some(hex::encode(head));
        Ok(())
    }

    fn streamable_layout(
        &mut self,
        segment_index: u64,
        info: &StreamableInfo,
    ) -> Result<(), RdfDiagnostic> {
        let record = self.ensure_segment_record(segment_index);
        record.claimed_streamable = info.claimed;
        record.covered = info.covered;
        record.tail = info.tail;
        Ok(())
    }

    fn diagnostic(&mut self, diagnostic: &Diagnostic) -> Result<(), RdfDiagnostic> {
        if let Some(purrdf_gts::model::DiagnosticCause::Storage(error)) = &diagnostic.cause {
            return Err((*error).into());
        }
        // A selected import's byte budget names what *this import will retain*,
        // not what the container is allowed to contain. A payload refused by that
        // budget is therefore not a fold failure: the archive is intact and its
        // dataset is admissible, so refusing the whole import would reject valid
        // input over bytes the caller never asked for. The payload is simply not
        // emitted, so a caller who *did* name it still fails closed — the
        // selector resolves to no blob. Importers with no collector are
        // unaffected and keep the hard-fail below.
        //
        // This covers a refused *payload* only. A refused frame is a different
        // fact: its rows are gone, so the dataset no longer matches what the
        // authoritative importer would build, and returning Ok would hand back
        // a silently truncated graph. That falls through to the hard failure.
        if let Some(blobs) = &mut self.blobs
            && (is_blob_budget_refusal(diagnostic)
                || (blobs.expects_capability_refusal()
                    && purrdf_gts::reader::blob_refusal_kind(diagnostic)
                        == Some(purrdf_gts::reader::BlobRefusalKind::UnavailableCapability)))
        {
            return blobs.refusal_diagnostic(diagnostic);
        }
        // Any other reader diagnostic is a hard fold failure on the IR path (the
        // IR is the authority, no degraded fold). The `SegmentResolver` latches
        // the first one returned here.
        fold_diagnostic_failure(diagnostic)
    }
}

fn fold_diagnostic_failure(diagnostic: &Diagnostic) -> Result<(), RdfDiagnostic> {
    let failure = RdfDiagnostic::error(
        "rdf-ir-gts-fold-diagnostic",
        format!(
            "GTS fold diagnostic {}: {}",
            diagnostic.code, diagnostic.detail
        ),
    )
    .with_location({
        let location = RdfLocation::logical("gts:sink");
        match diagnostic.frame_index {
            Some(frame_index) => location.with_gts_frame(frame_index),
            None => location,
        }
    });
    match &diagnostic.cause {
        Some(purrdf_gts::model::DiagnosticCause::Native(cause)) => {
            let mut resident = purrdf_lex::allocation::Resident;
            let mut memory = purrdf_lex::allocation::Memory::new(&mut resident);
            Err(failure.with_native_cause(cause.clone(), &mut memory)?)
        }
        Some(purrdf_gts::model::DiagnosticCause::Storage(error)) => Err((*error).into()),
        None => Err(failure),
    }
}

impl SinkImporter<'_> {
    /// Ensure a [`RdfSegmentRecord`] exists for `segment_index`, returning it.
    fn ensure_segment_record(&mut self, segment_index: u64) -> &mut RdfSegmentRecord {
        if let Some(position) = self
            .lookaside
            .segments
            .iter()
            .position(|record| record.index == segment_index)
        {
            return &mut self.lookaside.segments[position];
        }
        self.lookaside.segments.push(RdfSegmentRecord {
            index: segment_index,
            head: None,
            profile: None,
            claimed_streamable: false,
            covered: 0,
            tail: 0,
        });
        self.lookaside
            .segments
            .last_mut()
            .expect("segment record just pushed")
    }
}

/// The authoritative GTS ingestion path: folds GTS bytes into a [`GtsBundle`],
/// preserving per-segment blank-node scope (C2.a).
///
/// Drives [`purrdf_gts::reader::read_to_sink`] with `allow_segments = true` so a
/// multi-segment file is delivered as per-segment events (the only place segment
/// identity survives) through a
/// [`SegmentResolver`](purrdf_gts::segment_decode::SegmentResolver) that owns the
/// two-phase resolution: a quoted-triple term resolves regardless of whether its
/// `reifies` binding arrived before or after the term itself. Any reader
/// diagnostic or genuinely dangling term reference is a HARD failure (`Err`) — a
/// latched streaming error takes precedence over phase-2 resolution; on success
/// the interned terms are frozen via [`RdfDatasetBuilder::freeze`] and paired with
/// the envelope.
pub fn import_gts_events(bytes: &[u8]) -> Result<GtsBundle, RdfDiagnostic> {
    import_with_collector(bytes, None).map(|(bundle, _)| bundle)
}

/// Authoritative GTS ingestion under one explicit whole-read resource contract.
///
/// # Errors
/// Returns the first reader resource refusal, fold diagnostic, dangling
/// reference or native RDF storage failure. A refusal returns no partial
/// dataset.
pub fn import_gts_events_with_limits(
    bytes: &[u8],
    limits: purrdf_gts::reader::GtsReadLimits,
) -> Result<GtsBundle, RdfDiagnostic> {
    import_with_collector_limits(bytes, None, limits).map(|(bundle, _)| bundle)
}

/// Stream GTS v1 with the distinct written spellings of reached language literals.
///
/// # Errors
/// Returns the original import, resource or census storage diagnostic.
pub fn import_gts_events_from_reader_with_language_tag_forms(
    reader: impl std::io::Read,
    limits: purrdf_gts::reader::GtsReadLimits,
) -> Result<(GtsBundle, crate::LanguageTagForms), RdfDiagnostic> {
    let mut census = crate::language_tag_forms::LanguageTagCensus::default();
    let mut importer = SinkImporter::new();
    importer.language_census = Some(reached_language::ReachedLanguage::new(&mut census));
    let mut resolver = SegmentResolver::new(importer);
    purrdf_gts::reader::read_to_sink_from_reader_with_limits(
        reader,
        purrdf_gts::reader::ReadOptions::new(true, None),
        limits,
        &mut resolver,
    )
    .map_err(crate::gts_core::read_limit_failure)?;
    let (bundle, _) = finish_collected_import(resolver)?;
    Ok((bundle, census.forms()))
}

/// Import through the authoritative scoped builder with external dictionary state.
///
/// The host owns raw term storage, pending/completed resolution records and the
/// three numeric replay streams (quads, reifiers, annotations, in that order).
/// Returned term leases retain their original admission accounts. The final
/// native dataset and envelope are still the caller's resident output; their
/// size is separate from dictionary workspace.
///
/// # Errors
/// Preserves original reader, host storage, allocation, cancellation and native
/// RDF failures. No failed dictionary operation selects the resident reader.
pub fn import_gts_events_with_dictionary<D>(
    bytes: &[u8],
    dictionary: &mut dyn purrdf_gts::dictionary::TermStorage,
    resolution: &mut D,
    replay: [Box<dyn purrdf_lex::cbor::ReplayStorage>; 3],
) -> Result<GtsBundle, RdfDiagnostic>
where
    D: purrdf_gts::segment_decode::ResolutionStorage<TermId>,
    D::Error: purrdf_hash::error::NativeError + 'static,
{
    let [quads, reifiers, annotations] = replay;
    let mut resolver = SegmentResolver::with_storage(
        SinkImporter::new(),
        resolution,
        dictionary_import_failure::<D::Error>,
    )
    .with_row_storage(
        quads,
        reifiers,
        annotations,
        dictionary_import_failure::<std::io::Error>,
    )?;
    let read = purrdf_gts::reader::read_to_sink_with_dictionary(
        bytes,
        purrdf_gts::reader::ReadOptions::new(true, None),
        dictionary,
        &mut resolver,
    );
    if let Some(error) = resolver.take_error() {
        return Err(error);
    }
    read.map_err(dictionary_import_failure::<purrdf_gts::dictionary::DictionaryError>)?;
    resolver.finish()?;
    finish_importer(resolver.into_sink()).map(|(bundle, _)| bundle)
}

/// Import with caller-owned dictionary state after whole-read admission.
///
/// # Errors
/// Returns the first whole-read resource refusal before mutating caller-owned
/// storage, then preserves the ordinary dictionary import failures.
pub fn import_gts_events_with_dictionary_and_limits<D>(
    bytes: &[u8],
    limits: purrdf_gts::reader::GtsReadLimits,
    dictionary: &mut dyn purrdf_gts::dictionary::TermStorage,
    resolution: &mut D,
    replay: [Box<dyn purrdf_lex::cbor::ReplayStorage>; 3],
) -> Result<GtsBundle, RdfDiagnostic>
where
    D: purrdf_gts::segment_decode::ResolutionStorage<TermId>,
    D::Error: purrdf_hash::error::NativeError + 'static,
{
    purrdf_gts::reader::check_read_limits(
        bytes,
        purrdf_gts::reader::ReadOptions::new(true, None),
        limits,
    )
    .map_err(crate::gts_core::read_limit_failure)?;
    import_gts_events_with_dictionary(bytes, dictionary, resolution, replay)
}

fn dictionary_import_failure<E: purrdf_hash::error::NativeError + 'static>(
    cause: E,
) -> RdfDiagnostic {
    import_storage_failure(
        "rdf-ir-gts-dictionary",
        "GTS dictionary operation failed",
        cause,
    )
}

fn replay_import_failure(cause: std::io::Error) -> RdfDiagnostic {
    import_storage_failure(
        "rdf-ir-gts-replay",
        "GTS import scratch operation failed",
        cause,
    )
}

fn import_storage_failure<E: purrdf_hash::error::NativeError + 'static>(
    code: &str,
    message: &str,
    cause: E,
) -> RdfDiagnostic {
    let result = (|| {
        let cause = purrdf_gts::model::retain_native_cause(cause)?;
        let mut resident = purrdf_lex::allocation::Resident;
        let mut memory = purrdf_lex::allocation::Memory::new(&mut resident);
        RdfDiagnostic::try_error_with_memory(code, &message, &mut memory)?
            .with_native_cause(cause, &mut memory)
    })();
    match result {
        Ok(error) => error,
        Err(error) => error.into(),
    }
}

/// Whether a reader diagnostic reports a blob refused by the sink's byte budget.
///
/// Matches the reader's dedicated code, never its prose. A diagnostic detail can
/// embed container-supplied text — a header's `gts` field, a codec name — so
/// deciding a payload's fate by searching that string lets the input choose
/// whether it is admitted. [`purrdf_gts::reader::BLOB_BUDGET_DIAGNOSTIC`] is
/// emitted only by the reader's own byte ceilings, which no input can spoof.
fn is_blob_budget_refusal(diagnostic: &Diagnostic) -> bool {
    diagnostic.code == purrdf_gts::reader::BLOB_BUDGET_DIAGNOSTIC
        && purrdf_gts::reader::blob_refusal_kind(diagnostic)
            == Some(purrdf_gts::reader::BlobRefusalKind::ByteBudget)
}

pub(crate) fn import_with_collector<'a>(
    bytes: &[u8],
    blobs: Option<BlobCollector<'a>>,
) -> Result<(GtsBundle, Option<BlobCollector<'a>>), RdfDiagnostic> {
    let mut importer = SinkImporter::new();
    importer.blobs = blobs;
    let mut resolver = SegmentResolver::new(importer);
    let _ = purrdf_gts::reader::read_to_sink(bytes, true, None, &mut resolver);
    finish_collected_import(resolver)
}

pub(crate) fn import_with_collector_limits<'a>(
    bytes: &[u8],
    blobs: Option<BlobCollector<'a>>,
    limits: purrdf_gts::reader::GtsReadLimits,
) -> Result<(GtsBundle, Option<BlobCollector<'a>>), RdfDiagnostic> {
    let mut importer = SinkImporter::new();
    importer.blobs = blobs;
    let mut resolver = SegmentResolver::new(importer);
    purrdf_gts::reader::read_to_sink_with_limits(
        bytes,
        purrdf_gts::reader::ReadOptions::new(true, None),
        limits,
        &mut resolver,
    )
    .map_err(crate::gts_core::read_limit_failure)?;

    finish_collected_import(resolver)
}

pub(crate) fn import_with_collector_replay<'a>(
    bytes: &[u8],
    blobs: BlobCollector<'a>,
    limits: purrdf_gts::reader::GtsReadLimits,
    replay: crate::gts_import_blobs::GtsSelectedImportReplay<'a>,
) -> Result<(GtsBundle, Option<BlobCollector<'a>>), RdfDiagnostic> {
    let mut importer = SinkImporter::new();
    importer.blobs = Some(blobs);
    importer.frames = Some(replay.frames);
    importer.native_quads =
        Some(NativeQuadReplay::new(replay.native_quads).map_err(replay_import_failure)?);
    let [quads, reifiers, annotations] = replay.accepted;
    let mut resolver = SegmentResolver::new(importer).with_row_storage(
        quads,
        reifiers,
        annotations,
        replay_import_failure,
    )?;
    purrdf_gts::reader::read_to_sink_with_limits(
        bytes,
        purrdf_gts::reader::ReadOptions::new(true, None),
        limits,
        &mut resolver,
    )
    .map_err(crate::gts_core::read_limit_failure)?;
    finish_collected_import(resolver)
}

fn finish_collected_import(
    mut resolver: SegmentResolver<SinkImporter<'_>>,
) -> Result<(GtsBundle, Option<BlobCollector<'_>>), RdfDiagnostic> {
    // A latched streaming error (e.g. a reader diagnostic) precedes phase-2.
    if let Some(error) = resolver.take_error() {
        return Err(error);
    }

    // Flush the final segment: resolve its terms and push its rows.
    resolver.finish()?;

    finish_importer(resolver.into_sink())
}

fn finish_importer(
    mut importer: SinkImporter<'_>,
) -> Result<(GtsBundle, Option<BlobCollector<'_>>), RdfDiagnostic> {
    if let Some(rows) = importer.native_quads.take() {
        rows.replay_into(&mut importer.builder, replay_import_failure)?;
    }
    let lookaside = importer.lookaside;
    let losses = importer.losses;
    let dataset = importer.builder.freeze()?;
    Ok((
        GtsBundle::new(dataset, RdfEnvelope::new(lookaside).with_losses(losses)),
        importer.blobs,
    ))
}

/// `diagnostic`, located at segment `segment_index`'s term `gts_id` on the
/// sink path.
fn sink_term_error(diagnostic: RdfDiagnostic, segment_index: u64, gts_id: usize) -> RdfDiagnostic {
    diagnostic.with_location(
        RdfLocation::logical("gts:sink")
            .with_gts_segment(segment_index)
            .with_gts_term(gts_id as u64),
    )
}
#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn taking_a_streaming_failure_cannot_make_resolution_complete() {
        use purrdf_gts::reader::StreamingSink;
        let mut resolver = SegmentResolver::new(SinkImporter::new());
        resolver.diagnostic(&Diagnostic {
            cause: None,
            code: "DamagedFrame".to_owned(),
            detail: "a late native reader failure".to_owned(),
            frame_index: Some(7),
        });
        assert!(resolver.take_error().is_some());
        resolver.term(0, 0, Arc::new(Term::iri("https://example.org/ignored")));
        assert!(resolver.finish().is_err());
        assert!(resolver.finish().is_err());
        assert_eq!(
            resolver
                .into_sink()
                .builder
                .freeze()
                .expect("unchanged empty output")
                .term_count(),
            0
        );
    }

    #[test]
    fn segment_scope_stops_short_of_the_scope_reserved_for_unbound_triples() {
        use purrdf_lex::allocation::{CapacityError, CapacitySpace, StorageError};
        let mut sink = SinkImporter::new();
        let last = sink
            .intern_blank(u64::from(u32::MAX) - 3, 0, "last")
            .unwrap();
        assert_eq!(
            segment_scope(u64::from(u32::MAX) - 3).unwrap(),
            BlankScope(u32::MAX - 2)
        );
        for index in [
            u64::from(u32::MAX) - 2,
            u64::from(u32::MAX) - 1,
            u64::from(u32::MAX),
            u64::MAX,
        ] {
            let error = sink.intern_blank(index, 1, "refused").unwrap_err();
            assert_eq!(error.code, "gts-scope-limit");
            assert_eq!(
                error.storage_error(),
                Some(StorageError::Capacity(CapacityError::new(
                    CapacitySpace::ImportBlankScopes,
                    u128::from(index) + 1,
                    u128::from(u32::MAX - 2)
                )))
            );
            assert_eq!(error.location.unwrap().gts_segment_index, Some(index));
            assert_eq!(
                sink.intern_blank(u64::from(u32::MAX) - 3, 0, "last")
                    .unwrap(),
                last
            );
        }
        assert_eq!(sink.builder.freeze().unwrap().term_count(), 1);
    }
    use purrdf_gts::model::{Graph, Term, Term as GtsTerm, TermKind, TermKind as GtsKind};
    use purrdf_gts::reader::StreamingSink;
    use purrdf_gts::writer::Writer;

    use crate::RdfTextDirection;

    fn iri_term(value: &str) -> Term {
        Term {
            kind: TermKind::Iri,
            value: Some(value.to_owned()),
            datatype: None,
            lang: None,
            direction: None,
            reifier: None,
            triple: None,
        }
    }

    fn blank_term(label: &str) -> Term {
        Term {
            kind: TermKind::Bnode,
            value: Some(label.to_owned()),
            datatype: None,
            lang: None,
            direction: None,
            reifier: None,
            triple: None,
        }
    }

    /// Drive the streaming events then run phase 2, returning the resolver plus any
    /// error for post-resolution assertions (the public `import_gts_events` does
    /// both phases from bytes; this exercises the hand-ordered direct-sink path). A
    /// latched streaming error takes precedence over the phase-2 flush. Generic
    /// over the emit target so it also drives [`RecordingSink`]-wrapped resolvers.
    fn finish_direct<S: ResolvedSink>(
        mut resolver: SegmentResolver<S>,
    ) -> (SegmentResolver<S>, Option<S::Error>) {
        if let Some(error) = resolver.take_error() {
            return (resolver, Some(error));
        }
        let error = resolver.finish().err();
        (resolver, error)
    }

    /// Resolve `our_id` back to its interned blank `(label, scope)` for assertions.
    fn blank_scope(builder: &RdfDatasetBuilder, id: TermId) -> (String, BlankScope) {
        match builder.resolve(id) {
            TermRef::Blank { label, scope } => (label.to_string(), scope),
            other => panic!("expected blank node, got {other:?}"),
        }
    }

    /// TEST-ONLY [`ResolvedSink`] wrapping [`SinkImporter`] that additionally
    /// records `(segment_index, gts_id) → TermId` for every resolved TERM as it
    /// is interned.
    ///
    /// This replaces the removed `SegmentResolver::remap` white-box inspector:
    /// R8 (bounded-memory streaming fold) forbids the *production* resolver from
    /// retaining a whole-file `(segment, gts_id) → id` map (it must drop at each
    /// segment close), but a handful of tests need to observe cross-segment term
    /// identity (e.g. "the same IRI in two segments resolves to the same id, but
    /// the same blank label resolves to different ids"). Holding that map here,
    /// in the test harness, is fine — it is not the hot streaming path.
    struct RecordingSink {
        inner: SinkImporter<'static>,
        ids: crate::FastMap<(u64, usize), TermId>,
    }

    impl RecordingSink {
        fn new() -> Self {
            Self {
                inner: SinkImporter::new(),
                ids: crate::FastMap::default(),
            }
        }

        /// Look up the target id a segment-local gts id resolved to.
        fn id(&self, segment_index: u64, gts_id: usize) -> Option<TermId> {
            self.ids.get(&(segment_index, gts_id)).copied()
        }
    }

    impl ResolvedSink for RecordingSink {
        type Id = TermId;
        type Error = RdfDiagnostic;

        fn intern_iri(
            &mut self,
            segment_index: u64,
            gts_id: usize,
            iri: &str,
        ) -> Result<TermId, RdfDiagnostic> {
            let id = self.inner.intern_iri(segment_index, gts_id, iri)?;
            self.ids.insert((segment_index, gts_id), id);
            Ok(id)
        }

        fn intern_blank(
            &mut self,
            segment_index: u64,
            gts_id: usize,
            label: &str,
        ) -> Result<TermId, RdfDiagnostic> {
            let id = self.inner.intern_blank(segment_index, gts_id, label)?;
            self.ids.insert((segment_index, gts_id), id);
            Ok(id)
        }

        fn intern_literal(
            &mut self,
            segment_index: u64,
            gts_id: usize,
            lexical: String,
            datatype: Option<TermId>,
            lang: Option<String>,
            direction: Option<String>,
        ) -> Result<TermId, RdfDiagnostic> {
            let id = self.inner.intern_literal(
                segment_index,
                gts_id,
                lexical,
                datatype,
                lang,
                direction,
            )?;
            self.ids.insert((segment_index, gts_id), id);
            Ok(id)
        }

        fn intern_triple(
            &mut self,
            segment_index: u64,
            gts_id: usize,
            s: TermId,
            p: TermId,
            o: TermId,
        ) -> Result<TermId, RdfDiagnostic> {
            let id = self.inner.intern_triple(segment_index, gts_id, s, p, o)?;
            self.ids.insert((segment_index, gts_id), id);
            Ok(id)
        }

        fn push_quad(
            &mut self,
            segment_index: u64,
            s: TermId,
            p: TermId,
            o: TermId,
            g: Option<TermId>,
        ) -> Result<(), RdfDiagnostic> {
            self.inner.push_quad(segment_index, s, p, o, g)
        }

        fn push_reifier(
            &mut self,
            segment_index: u64,
            reifier: TermId,
            s: TermId,
            p: TermId,
            o: TermId,
            g: Option<TermId>,
        ) -> Result<(), RdfDiagnostic> {
            self.inner.push_reifier(segment_index, reifier, s, p, o, g)
        }

        fn push_annotation(
            &mut self,
            segment_index: u64,
            reifier: TermId,
            p: TermId,
            o: TermId,
            g: Option<TermId>,
        ) -> Result<(), RdfDiagnostic> {
            self.inner.push_annotation(segment_index, reifier, p, o, g)
        }

        fn err_dangling_term(
            &self,
            segment_index: u64,
            gts_id: usize,
            role: &str,
        ) -> RdfDiagnostic {
            self.inner.err_dangling_term(segment_index, gts_id, role)
        }

        fn err_nesting_limit(&self, segment_index: u64, gts_id: usize) -> RdfDiagnostic {
            self.inner.err_nesting_limit(segment_index, gts_id)
        }

        fn err_unbound_triple(&self, segment_index: u64, gts_id: usize) -> RdfDiagnostic {
            self.inner.err_unbound_triple(segment_index, gts_id)
        }

        fn err_missing_reifier(&self, segment_index: u64, reifier: usize) -> RdfDiagnostic {
            self.inner.err_missing_reifier(segment_index, reifier)
        }

        fn suppression(
            &mut self,
            segment_index: u64,
            suppression: &Suppression,
        ) -> Result<(), RdfDiagnostic> {
            self.inner.suppression(segment_index, suppression)
        }

        fn blob(
            &mut self,
            segment_index: u64,
            digest: &str,
            meta: Option<&Value>,
        ) -> Result<(), RdfDiagnostic> {
            self.inner.blob(segment_index, digest, meta)
        }

        fn opaque(&mut self, segment_index: u64, opaque: &OpaqueNode) -> Result<(), RdfDiagnostic> {
            self.inner.opaque(segment_index, opaque)
        }

        fn signature(
            &mut self,
            segment_index: u64,
            signature: &Signature,
        ) -> Result<(), RdfDiagnostic> {
            self.inner.signature(segment_index, signature)
        }

        fn segment_head(&mut self, segment_index: u64, head: &[u8]) -> Result<(), RdfDiagnostic> {
            self.inner.segment_head(segment_index, head)
        }

        fn streamable_layout(
            &mut self,
            segment_index: u64,
            info: &StreamableInfo,
        ) -> Result<(), RdfDiagnostic> {
            self.inner.streamable_layout(segment_index, info)
        }

        fn diagnostic(&mut self, diagnostic: &Diagnostic) -> Result<(), RdfDiagnostic> {
            self.inner.diagnostic(diagnostic)
        }
    }

    #[test]
    fn deep_resolution_preserves_explicit_indirect_shared_ids_and_owners() {
        purrdf_stack::on_stack(128 * 1024, || {
            for depth in [16_usize, 17, 2048] {
                let mut expected = None;
                for indirect in [false, true] {
                    let mut resolver = SegmentResolver::new(RecordingSink::new());
                    resolver.term(0, 0, Arc::new(iri_term("http://example.org/s")));
                    resolver.term(0, 1, Arc::new(iri_term("http://example.org/p")));
                    let leaf = Arc::new(iri_term("http://example.org/leaf"));
                    resolver.term(0, 2, Arc::clone(&leaf));
                    let mut retained = Vec::new();
                    for k in 0..depth {
                        let components = (0, 1, if k + 1 < depth { 4 + k } else { 2 });
                        let mut term = iri_term("");
                        term.kind = TermKind::Triple;
                        term.value = None;
                        term.triple = (!indirect).then_some(components);
                        // Explicit components override even an unbound legacy id.
                        term.reifier = Some(if indirect { depth + 4 + k } else { usize::MAX });
                        let term = Arc::new(term);
                        retained.push(Arc::clone(&term));
                        resolver.term(0, 3 + k, term);
                        resolver.term(0, depth + 4 + k, Arc::new(blank_term(&format!("r{k}"))));
                        resolver.reifier(0, (depth + 4 + k, components, None));
                    }
                    let mut shared = iri_term("");
                    shared.kind = TermKind::Triple;
                    shared.value = None;
                    shared.triple = Some((0, 1, 3));
                    resolver.term(0, depth + 3, Arc::new(shared));
                    resolver.quad(0, (0, 1, depth + 3, None));
                    resolver.finish().expect("finite nested GTS terms resolve");
                    assert_eq!(resolver.buffered_remap_count(), 0);
                    assert_eq!(resolver.buffered_reifier_binding_count(), 0);
                    let recording = resolver.into_sink();
                    let ids: Vec<_> = (0..2 * depth + 4)
                        .map(|id| recording.id(0, id).expect("all original ids retained"))
                        .collect();
                    if let Some(expected) = &expected {
                        assert_eq!(
                            &ids, expected,
                            "indirect binding preserves allocation order"
                        );
                    } else {
                        expected = Some(ids);
                    }
                    assert_eq!(leaf.value.as_deref(), Some("http://example.org/leaf"));
                    assert_eq!(retained.len(), depth);
                    assert!(retained.iter().all(|term| Arc::strong_count(term) == 1));
                    let head = recording.id(0, depth + 3).expect("shared root id");
                    let mut current = head;
                    for _ in 0..=depth {
                        let TermRef::Triple { o, .. } = recording.inner.builder.resolve(current)
                        else {
                            panic!("full object chain retained")
                        };
                        current = o;
                    }
                    assert_eq!(current, recording.id(0, 2).expect("leaf id"));
                    recording
                        .inner
                        .builder
                        .freeze()
                        .expect("native positional validation");
                }
            }
        })
        .expect("small-stack GTS resolver");
    }

    #[test]
    fn resolution_cycles_and_failed_callbacks_cannot_be_silently_retried() {
        // A triple term that names itself states no triple and resolves; a
        // literal whose datatype leads back to itself has no resolution.
        let mut resolver = SegmentResolver::new(RecordingSink::new());
        resolver.term(0, 0, Arc::new(iri_term("http://example.org/s")));
        resolver.term(0, 1, Arc::new(iri_term("http://example.org/p")));
        let mut triple = iri_term("triple");
        triple.kind = TermKind::Triple;
        triple.triple = Some((0, 1, 2));
        resolver.term(0, 2, Arc::new(triple));
        resolver
            .finish()
            .expect("a self-reaching triple term degrades");

        let mut resolver = SegmentResolver::new(RecordingSink::new());
        resolver.term(0, 0, Arc::new(iri_term("http://example.org/s")));
        resolver.term(0, 1, Arc::new(iri_term("http://example.org/p")));
        let mut term = iri_term("literal");
        term.kind = TermKind::Literal;
        term.datatype = Some(2);
        resolver.term(0, 2, Arc::new(term));
        let error = resolver.finish().expect_err("cycle hard-fails");
        assert_eq!(error.code, "rdf-ir-dangling-term-ref");
        assert!(error.message.contains("literal datatype"));
        assert_eq!(
            error
                .location
                .as_ref()
                .expect("original location")
                .gts_term_id,
            Some(2)
        );
        assert!(
            resolver.finish().is_err(),
            "an active failed path remains a hard failure"
        );
        let mut resolver = SegmentResolver::new(RecordingSink::new());
        let mut term = iri_term("literal");
        term.kind = TermKind::Literal;
        term.direction = Some("sideways".to_owned());
        term.lang = Some("en".to_owned());
        resolver.term(0, 0, Arc::new(term));
        let error = resolver.finish().expect_err("original sink refusal");
        assert_eq!(error.code, "gts-invalid-direction");
        assert!(
            resolver.finish().is_err(),
            "a consumed failed term cannot disappear from finish"
        );
    }

    #[test]
    fn default_blank_sink_preserves_explicit_empty_label() {
        let mut resolver = SegmentResolver::new(RecordingSink::new());
        let mut absent = blank_term("");
        absent.value = None;
        resolver.term(0, 0, Arc::new(blank_term("")));
        resolver.term(0, 1, Arc::new(absent));
        resolver.term(0, 2, Arc::new(blank_term("gts_bnode_0_0")));
        resolver.term(0, 3, Arc::new(blank_term("gts_bnode_0_1")));
        resolver.finish().expect("resolve legacy blank labels");

        let sink = resolver.sink();
        let empty = sink.id(0, 0).expect("empty blank label");
        let absent = sink.id(0, 1).expect("absent blank label");
        let authored = sink
            .id(0, 2)
            .expect("authored label resembling a generated one");
        let legacy_alias = sink
            .id(0, 3)
            .expect("authored label equal to the absent fallback");
        assert_ne!(empty, authored);
        assert_eq!(
            blank_scope(&sink.inner.builder, empty),
            (String::new(), BlankScope(1))
        );
        assert_eq!(
            blank_scope(&sink.inner.builder, absent),
            ("gts_bnode_0_1".to_owned(), BlankScope(1))
        );
        assert_eq!(absent, legacy_alias);
    }

    /// GATE 2 (a) — multi-segment blank-node scope isolation, driven DIRECTLY
    /// through the `StreamingSink` callbacks (no GTS bytes needed).
    ///
    /// Segment 0 and segment 1 both carry a blank labelled `b1` (DIFFERENT nodes)
    /// and an IRI `ex:s` (the SAME node). After freeze the two `b1` blanks MUST be
    /// distinct ids (per-segment scope) while `ex:s` MUST be one shared id.
    #[test]
    fn gate2_multi_segment_blank_scope_isolation_direct() {
        let mut resolver = SegmentResolver::new(RecordingSink::new());

        // Segment 0: term 0 = ex:s, term 1 = ex:p, term 2 = _:b1, quad (s p b1).
        resolver.term(0, 0, Arc::new(iri_term("http://example.org/s")));
        resolver.term(0, 1, Arc::new(iri_term("http://example.org/p")));
        resolver.term(0, 2, Arc::new(blank_term("b1")));
        resolver.quad(0, (0, 1, 2, None));

        // Segment 1: term 0 = ex:s (same IRI value), term 1 = ex:p2, term 2 = _:b1
        // (SAME label, DIFFERENT node), quad (s p2 b1).
        resolver.term(1, 0, Arc::new(iri_term("http://example.org/s")));
        resolver.term(1, 1, Arc::new(iri_term("http://example.org/p2")));
        resolver.term(1, 2, Arc::new(blank_term("b1")));
        resolver.quad(1, (0, 1, 2, None));

        let (mut resolver, error) = finish_direct(resolver);
        assert!(error.is_none(), "no error expected: {error:?}");

        let seg0_s = resolver
            .sink()
            .id(0, 0)
            .expect("segment 0 subject resolved");
        let seg1_s = resolver
            .sink()
            .id(1, 0)
            .expect("segment 1 subject resolved");
        let seg0_b1 = resolver.sink().id(0, 2).expect("segment 0 blank resolved");
        let seg1_b1 = resolver.sink().id(1, 2).expect("segment 1 blank resolved");

        // The shared IRI interns to ONE id across both segments (value identity).
        assert_eq!(seg0_s, seg1_s, "ex:s is the same node across segments");

        // The same blank label in different segments interns to DISTINCT ids.
        assert_ne!(
            seg0_b1, seg1_b1,
            "_:b1 in segment 0 and segment 1 are DIFFERENT nodes (scope isolation)"
        );
        let (label0, scope0) = blank_scope(&resolver.sink().inner.builder, seg0_b1);
        let (label1, scope1) = blank_scope(&resolver.sink().inner.builder, seg1_b1);
        assert_eq!(label0, "b1");
        assert_eq!(label1, "b1");
        assert_eq!(scope0, BlankScope(1), "segment 0 → scope 1");
        assert_eq!(scope1, BlankScope(2), "segment 1 → scope 2");

        let dataset = std::mem::take(&mut resolver.sink_mut().inner.builder)
            .freeze()
            .expect("freeze");
        // 2 quads, distinct blanks: ex:s, ex:p, b1@s0, ex:p2, b1@s1 = 5 terms.
        assert_eq!(dataset.quad_count(), 2);
        assert_eq!(dataset.term_count(), 5);
    }

    /// A quad that references a GTS term id no `term` event introduced MUST surface
    /// as a hard `Err` (no silent skip), even though resolution is now deferred to
    /// phase 2. Hand-fed defense-in-depth for the resolver's own no-optionality
    /// contract; see `dangling_term_ref_real_bytes_is_err` below for the same
    /// contract proven through the PUBLIC `import_gts_events` byte path.
    #[test]
    fn gate2_unknown_term_reference_is_err_direct() {
        let mut resolver = SegmentResolver::new(SinkImporter::new());
        resolver.term(0, 0, Arc::new(iri_term("http://example.org/s")));
        resolver.term(0, 1, Arc::new(iri_term("http://example.org/p")));
        // Object id 9 was never introduced.
        resolver.quad(0, (0, 1, 9, None));
        let (_resolver, error) = finish_direct(resolver);
        let err = error.expect("dangling reference must defer an error");
        assert_eq!(err.code, "rdf-ir-dangling-term-ref");
    }

    /// R6-exec2 (real bytes): a quad naming an undeclared segment-local term id,
    /// authored through the PUBLIC `purrdf_gts::writer::Writer`, is a hard `Err`
    /// when driven through the PUBLIC `import_gts_events` byte path — no silent
    /// skip, no partial `GtsBundle`.
    ///
    /// `Writer::add_quads` takes raw `usize` ids and performs NO client-side
    /// validation, so a quad naming an id no `term` event ever introduced
    /// round-trips into a fully well-formed, correctly content-hashed, correctly
    /// chained GTS frame. The raw GTS reader is a deliberately permissive
    /// Baseline Reader (GTS-SPEC §7.4/§7.5): it diagnoses the row as
    /// `PositionConstraint` and DROPS it rather than erroring (the same
    /// degrade-and-continue behavior the frozen conformance vector
    /// `vectors/13-position-constraint.expected.json` pins). `SinkImporter`'s
    /// `ResolvedSink::diagnostic` — "the IR is the authority, no degraded fold"
    /// (module docs above) — promotes ANY reader diagnostic to a hard `Err`
    /// before phase 2 ever runs, so no partial dataset is ever frozen.
    #[test]
    fn dangling_term_ref_real_bytes_is_err() {
        let mut w = Writer::new("generic");
        w.add_terms(&[
            iri_term("http://example.org/s"),
            iri_term("http://example.org/p"),
            iri_term("http://example.org/o"),
        ]);
        // Object id 99 was never introduced by any `term` event in this segment.
        w.add_quads(&[(0, 1, 99, None)]);
        let data = w.into_bytes();

        let err = import_gts_events(&data)
            .expect_err("a dangling quad reference must hard-fail import_gts_events on real bytes");
        assert_eq!(
            err.code, "rdf-ir-gts-fold-diagnostic",
            "the reader's PositionConstraint diagnostic is promoted to a hard Err: {err:?}"
        );
        assert!(
            err.message.contains("PositionConstraint"),
            "error names the underlying diagnostic: {err:?}"
        );
    }

    /// Directional literals: this test's INPUT term carries no base direction
    /// (`direction: None` below), so the resolved literal's direction is `None`.
    /// GTS `Term` itself DOES carry base direction (see module docs above and
    /// [`SinkImporter::intern_literal`], which parses it via
    /// `crate::gts_resolve::parse_gts_direction`); the absent-direction case is
    /// exercised here, lexical form, datatype, and language survive regardless. See
    /// `directional_literal_rtl_survives_sink_path` below for the
    /// direction-PRESENT case.
    #[test]
    fn directional_literal_lexical_lang_survive_sink_path() {
        let mut resolver = SegmentResolver::new(RecordingSink::new());
        resolver.term(0, 0, Arc::new(iri_term("http://example.org/s")));
        resolver.term(0, 1, Arc::new(iri_term("http://example.org/p")));
        resolver.term(
            0,
            2,
            Arc::new(Term {
                kind: TermKind::Literal,
                value: Some("Bonjour".to_owned()),
                datatype: None,
                lang: Some("FR".to_owned()),
                direction: None,
                reifier: None,
                triple: None,
            }),
        );
        resolver.quad(0, (0, 1, 2, None));
        let (mut resolver, error) = finish_direct(resolver);
        assert!(error.is_none(), "{error:?}");

        let lit_id = resolver.sink().id(0, 2).expect("literal resolved");
        let dataset = std::mem::take(&mut resolver.sink_mut().inner.builder)
            .freeze()
            .expect("freeze");
        match dataset.resolve(lit_id) {
            TermRef::Literal {
                lexical,
                language,
                direction,
                ..
            } => {
                assert_eq!(lexical, "Bonjour", "lexical preserved verbatim");
                assert_eq!(language, Some("fr"), "language lowercased per C0.1");
                assert_eq!(
                    direction, None,
                    "this term's input direction was None, not a GTS limitation"
                );
            }
            other => panic!("expected literal, got {other:?}"),
        }
    }

    /// Directional literals, direction-PRESENT case: a GTS `Term` whose
    /// `direction` is `Some("rtl")` (with the RDF 1.2-required language tag)
    /// survives the sink path intact. `parse_gts_direction`
    /// (`crate::gts_resolve`) accepts only the literal tokens `"ltr"`/`"rtl"`
    /// and requires a non-empty `language` whenever `direction` is set;
    /// `SinkImporter::intern_literal` calls it and stores the resolved
    /// [`crate::RdfTextDirection`] onto the literal, so the frozen dataset must
    /// resolve it back as `Some(RdfTextDirection::Rtl)` — proving GTS DOES carry
    /// base direction end to end through the sink path.
    #[test]
    fn directional_literal_rtl_survives_sink_path() {
        let mut resolver = SegmentResolver::new(RecordingSink::new());
        resolver.term(0, 0, Arc::new(iri_term("http://example.org/s")));
        resolver.term(0, 1, Arc::new(iri_term("http://example.org/p")));
        resolver.term(
            0,
            2,
            Arc::new(Term {
                kind: TermKind::Literal,
                value: Some("مرحبا".to_owned()),
                datatype: None,
                lang: Some("AR".to_owned()),
                direction: Some("rtl".to_owned()),
                reifier: None,
                triple: None,
            }),
        );
        resolver.quad(0, (0, 1, 2, None));
        let (mut resolver, error) = finish_direct(resolver);
        assert!(error.is_none(), "{error:?}");

        let lit_id = resolver.sink().id(0, 2).expect("literal resolved");
        let dataset = std::mem::take(&mut resolver.sink_mut().inner.builder)
            .freeze()
            .expect("freeze");
        match dataset.resolve(lit_id) {
            TermRef::Literal {
                lexical,
                language,
                direction,
                ..
            } => {
                assert_eq!(lexical, "مرحبا", "lexical preserved verbatim");
                assert_eq!(language, Some("ar"), "language lowercased per C0.1");
                assert_eq!(
                    direction,
                    Some(RdfTextDirection::Rtl),
                    "GTS base direction survives the sink path"
                );
            }
            other => panic!("expected literal, got {other:?}"),
        }
    }

    /// A nested quoted-triple term survives the sink path: the inner triple is an
    /// object position of the outer triple. (Hand-ordered direct-sink events.)
    #[test]
    fn nested_triple_term_survives_sink_path() {
        let mut resolver = SegmentResolver::new(RecordingSink::new());
        // Inner triple (ex:a ex:p ex:b) reified by reifier r0; outer triple
        // (ex:a ex:asserts <<inner>>) reified by reifier r1.
        resolver.term(0, 0, Arc::new(iri_term("http://example.org/a")));
        resolver.term(0, 1, Arc::new(iri_term("http://example.org/p")));
        resolver.term(0, 2, Arc::new(iri_term("http://example.org/b")));
        resolver.term(0, 3, Arc::new(iri_term("http://example.org/r0")));
        resolver.reifier(0, (3, (0, 1, 2), None));
        // Inner triple TERM bound to reifier r0 (gts id 3).
        resolver.term(
            0,
            4,
            Arc::new(Term {
                kind: TermKind::Triple,
                value: None,
                datatype: None,
                lang: None,
                direction: None,
                reifier: Some(3),
                triple: None,
            }),
        );
        resolver.term(0, 5, Arc::new(iri_term("http://example.org/asserts")));
        resolver.term(0, 6, Arc::new(iri_term("http://example.org/r1")));
        resolver.reifier(0, (6, (0, 5, 4), None));
        resolver.term(
            0,
            7,
            Arc::new(Term {
                kind: TermKind::Triple,
                value: None,
                datatype: None,
                lang: None,
                direction: None,
                reifier: Some(6),
                triple: None,
            }),
        );
        resolver.quad(0, (0, 5, 7, None));
        let (mut resolver, error) = finish_direct(resolver);
        assert!(error.is_none(), "{error:?}");

        let inner = resolver.sink().id(0, 4).expect("inner triple resolved");
        let outer = resolver.sink().id(0, 7).expect("outer triple resolved");
        let dataset = std::mem::take(&mut resolver.sink_mut().inner.builder)
            .freeze()
            .expect("freeze");
        match dataset.resolve(outer) {
            TermRef::Triple { o, .. } => {
                assert_eq!(o, inner, "outer triple's object IS the inner triple term");
            }
            other => panic!("expected triple term, got {other:?}"),
        }
    }

    /// Multiple distinct reifiers binding ONE triple all survive.
    #[test]
    fn multiple_reifiers_for_one_triple_survive_sink_path() {
        let mut resolver = SegmentResolver::new(SinkImporter::new());
        resolver.term(0, 0, Arc::new(iri_term("http://example.org/s")));
        resolver.term(0, 1, Arc::new(iri_term("http://example.org/p")));
        resolver.term(0, 2, Arc::new(iri_term("http://example.org/o")));
        resolver.term(0, 3, Arc::new(iri_term("http://example.org/r1")));
        resolver.term(0, 4, Arc::new(iri_term("http://example.org/r2")));
        resolver.reifier(0, (3, (0, 1, 2), None));
        resolver.reifier(0, (4, (0, 1, 2), None));
        let (mut resolver, error) = finish_direct(resolver);
        assert!(error.is_none(), "{error:?}");

        let dataset = std::mem::take(&mut resolver.sink_mut().builder)
            .freeze()
            .expect("freeze");
        let reifiers: Vec<_> = dataset.reifiers().collect();
        assert_eq!(reifiers.len(), 2, "two distinct reifiers survive");
        // Both bind the same interned triple term.
        assert_eq!(reifiers[0].1, reifiers[1].1, "same triple term bound twice");
    }

    /// REAL Writer-serialized quoted triple `<<ex:s ex:p ex:o>>`, used as the
    /// OBJECT of an outer quad AND as a reifier target, round-trips through bytes.
    ///
    /// This is the regression the two-phase importer fixes: `Writer::deterministic`
    /// emits the `terms` frame (carrying the triple term) BEFORE the `reifies`
    /// frame that binds its components, so the single-pass importer failed with
    /// `rdf-ir-missing-reifier-binding`. The two-phase importer resolves it.
    #[test]
    fn writer_quoted_triple_roundtrips_through_bytes() {
        let mut graph = Graph::default();
        graph.terms.push(iri("http://example.org/s")); // 0
        graph.terms.push(iri("http://example.org/p")); // 1
        graph.terms.push(iri("http://example.org/o")); // 2
        graph.terms.push(iri("http://example.org/stmt")); // 3 reifier resource
        graph.reifiers.push((3, (0, 1, 2), None));
        graph.terms.push(GtsTerm {
            kind: GtsKind::Triple,
            value: None,
            datatype: None,
            lang: None,
            direction: None,
            reifier: Some(3),
            triple: None,
        }); // 4 quoted triple <<ex:s ex:p ex:o>>
        graph.terms.push(iri("http://example.org/asserts")); // 5
        // Outer quad: (ex:s ex:asserts <<ex:s ex:p ex:o>>) — the quoted triple
        // sits in OBJECT position.
        graph.quads.push((0, 5, 4, None));

        let bytes = Writer::deterministic(&graph, "purrdf-test")
            .expect("deterministic writer")
            .to_bytes();

        let bundle = import_gts_events(&bytes).expect("quoted-triple round-trip");
        let dataset = &bundle.dataset;

        // The outer quad's object must be the quoted triple, with the right (s,p,o).
        let quad = dataset
            .quad_refs()
            .find(|q| matches!(q.o, TermRef::Triple { .. }))
            .expect("a quad whose object is the quoted triple");
        let TermRef::Triple { s, p, o } = quad.o else {
            unreachable!("filtered for Triple above");
        };
        let iri_of = |id: TermId| match dataset.resolve(id) {
            TermRef::Iri(iri) => iri.to_owned(),
            other => panic!("expected IRI, got {other:?}"),
        };
        assert_eq!(iri_of(s), "http://example.org/s");
        assert_eq!(iri_of(p), "http://example.org/p");
        assert_eq!(iri_of(o), "http://example.org/o");

        // The reifier resource ex:stmt binds the SAME interned triple term.
        let reifiers: Vec<_> = dataset.reifiers().collect();
        assert_eq!(reifiers.len(), 1, "one reifier binding survives the bytes");
        let TermRef::Triple {
            s: rs,
            p: rp,
            o: ro,
        } = dataset.resolve(reifiers[0].1)
        else {
            panic!("reifier must bind a triple term");
        };
        assert_eq!(
            (rs, rp, ro),
            (s, p, o),
            "reifier binds the SAME quoted triple"
        );
    }

    /// REAL Writer-serialized NESTED quoted triple `<< ex:o ex:p <<ex:a ex:b ex:c>> >>`
    /// — the object is the one position RDF 1.2 nests a triple term in.
    /// The 0.9.2 `Writer::deterministic` DOES support nested triple terms (it emits
    /// all terms in one `terms` frame and all reifier bindings in one `reifies`
    /// frame, regardless of nesting), so this exercises inner-first resolution from
    /// real bytes.
    #[test]
    fn writer_nested_quoted_triple_roundtrips_through_bytes() {
        let mut graph = Graph::default();
        graph.terms.push(iri("http://example.org/a")); // 0
        graph.terms.push(iri("http://example.org/b")); // 1
        graph.terms.push(iri("http://example.org/c")); // 2
        graph.terms.push(iri("http://example.org/r0")); // 3 inner reifier resource
        graph.reifiers.push((3, (0, 1, 2), None));
        graph.terms.push(GtsTerm {
            kind: GtsKind::Triple,
            value: None,
            datatype: None,
            lang: None,
            direction: None,
            reifier: Some(3),
            triple: None,
        }); // 4 inner <<ex:a ex:b ex:c>>
        graph.terms.push(iri("http://example.org/p")); // 5
        graph.terms.push(iri("http://example.org/o")); // 6
        graph.terms.push(iri("http://example.org/r1")); // 7 outer reifier resource
        // Outer triple: << ex:o ex:p <<ex:a ex:b ex:c>> >> — inner triple (id 4) is
        // the OBJECT of the outer triple, the only position RDF 1.2 nests one in.
        graph.reifiers.push((7, (6, 5, 4), None));
        graph.terms.push(GtsTerm {
            kind: GtsKind::Triple,
            value: None,
            datatype: None,
            lang: None,
            direction: None,
            reifier: Some(7),
            triple: None,
        }); // 8 outer << ex:o ex:p <<...>> >>
        graph.terms.push(iri("http://example.org/says")); // 9
        graph.quads.push((0, 9, 8, None));

        let bytes = Writer::deterministic(&graph, "purrdf-test")
            .expect("deterministic writer")
            .to_bytes();

        let bundle = import_gts_events(&bytes).expect("nested quoted-triple round-trip");
        let dataset = &bundle.dataset;

        let quad = dataset
            .quad_refs()
            .find(|q| matches!(q.o, TermRef::Triple { .. }))
            .expect("a quad whose object is the outer quoted triple");
        let TermRef::Triple { o: outer_o, .. } = quad.o else {
            unreachable!("filtered for Triple above");
        };
        // The outer triple's OBJECT is itself a quoted triple <<ex:a ex:b ex:c>>.
        let iri_of = |id: TermId| match dataset.resolve(id) {
            TermRef::Iri(iri) => iri.to_owned(),
            other => panic!("expected IRI, got {other:?}"),
        };
        match dataset.resolve(outer_o) {
            TermRef::Triple { s, p, o } => {
                assert_eq!(iri_of(s), "http://example.org/a");
                assert_eq!(iri_of(p), "http://example.org/b");
                assert_eq!(iri_of(o), "http://example.org/c");
            }
            other => {
                panic!("outer triple object must be the inner triple, got {other:?}")
            }
        }
    }

    /// A triple term whose reifier no `reifies` event ever bound states no
    /// triple (GTS-SPEC §7.3, third resolution rule) and interns as a blank node
    /// of the reserved scope after ALL events are seen. This distinguishes a
    /// truly missing binding from a merely out-of-order one (which resolves
    /// through its row).
    #[test]
    fn dangling_reifier_binding_is_a_blank_node_after_all_events() {
        let mut resolver = SegmentResolver::new(SinkImporter::new());
        resolver.term(0, 0, Arc::new(iri_term("http://example.org/s")));
        resolver.term(0, 1, Arc::new(iri_term("http://example.org/asserts")));
        // Triple term bound to reifier id 99, which NO `reifies` event ever supplies.
        resolver.term(
            0,
            2,
            Arc::new(Term {
                kind: TermKind::Triple,
                value: None,
                datatype: None,
                lang: None,
                direction: None,
                reifier: Some(99),
                triple: None,
            }),
        );
        resolver.quad(0, (0, 1, 2, None));
        let (mut resolver, error) = finish_direct(resolver);
        assert!(error.is_none(), "{error:?}");
        let dataset = std::mem::take(&mut resolver.sink_mut().builder)
            .freeze()
            .expect("freeze");
        let quad = dataset.quad_refs().next().expect("the quad is kept");
        match quad.o {
            TermRef::Blank { label, scope } => {
                assert_eq!(label, "unbound_triple_0_2");
                assert_eq!(scope, crate::gts_resolve::SYNTHETIC_BLANK_SCOPE);
            }
            other => panic!("expected the unbound triple blank node, got {other:?}"),
        }
    }

    /// GATE 2 (b) — REAL multi-segment GTS bytes. Two `Writer::deterministic`
    /// segments are concatenated (the reader splits at header-shaped items), each
    /// reusing the blank label `b1` for a DIFFERENT node and sharing `ex:s`.
    /// `import_gts_events` MUST preserve scope: distinct `b1`, shared `ex:s`.
    #[test]
    fn gate2_multi_segment_blank_scope_isolation_roundtrip() {
        fn segment(predicate: &str) -> Graph {
            let mut graph = Graph::default();
            graph.terms.push(GtsTerm {
                kind: GtsKind::Iri,
                value: Some("http://example.org/s".to_owned()),
                datatype: None,
                lang: None,
                direction: None,
                reifier: None,
                triple: None,
            });
            graph.terms.push(GtsTerm {
                kind: GtsKind::Iri,
                value: Some(predicate.to_owned()),
                datatype: None,
                lang: None,
                direction: None,
                reifier: None,
                triple: None,
            });
            graph.terms.push(GtsTerm {
                kind: GtsKind::Bnode,
                value: Some("b1".to_owned()),
                datatype: None,
                lang: None,
                direction: None,
                reifier: None,
                triple: None,
            });
            graph.quads.push((0, 1, 2, None));
            graph
        }

        let seg0 = Writer::deterministic(&segment("http://example.org/p"), "purrdf-test")
            .expect("segment 0 writer");
        let seg1 = Writer::deterministic(&segment("http://example.org/p2"), "purrdf-test")
            .expect("segment 1 writer");
        let mut bytes = seg0.to_bytes();
        bytes.extend_from_slice(&seg1.to_bytes());

        let bundle = import_gts_events(&bytes).expect("two-segment import");
        let dataset = &bundle.dataset;

        // Collect the blank-node (label, scope) pairs and the IRI subjects.
        let mut blank_scopes: Vec<(String, BlankScope)> = Vec::new();
        let mut subjects: Vec<&str> = Vec::new();
        for quad in dataset.quad_refs() {
            if let TermRef::Iri(iri) = quad.s {
                subjects.push(iri);
            }
            if let TermRef::Blank { label, scope } = quad.o {
                blank_scopes.push((label.to_owned(), scope));
            }
        }

        assert_eq!(dataset.quad_count(), 2, "two quads, one per segment");
        // ex:s appears as subject in BOTH quads but is one interned term.
        assert_eq!(subjects.len(), 2);
        assert!(subjects.iter().all(|s| *s == "http://example.org/s"));
        // Both quad objects are blank `b1`, but in DISTINCT scopes.
        assert_eq!(blank_scopes.len(), 2);
        assert!(blank_scopes.iter().all(|(label, _)| label == "b1"));
        let scope_a = blank_scopes[0].1;
        let scope_b = blank_scopes[1].1;
        assert_ne!(
            scope_a, scope_b,
            "the two _:b1 blanks are in distinct scopes"
        );

        // term_count: ex:s, ex:p, b1@seg0, ex:p2, b1@seg1 = 5 distinct terms.
        assert_eq!(dataset.term_count(), 5);
    }

    /// `import_gts_events` surfaces a malformed-bytes fold diagnostic as `Err`.
    #[test]
    fn import_rejects_malformed_bytes() {
        let err = import_gts_events(b"not a valid gts file").expect_err("must fail");
        assert_eq!(err.code, "rdf-ir-gts-fold-diagnostic");
    }

    /// Small helper: an IRI `purrdf_gts` `Term`.
    fn iri(value: &str) -> GtsTerm {
        GtsTerm {
            kind: GtsKind::Iri,
            value: Some(value.to_owned()),
            datatype: None,
            lang: None,
            direction: None,
            reifier: None,
            triple: None,
        }
    }
}
