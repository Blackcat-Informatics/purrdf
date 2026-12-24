// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! GTS adapter surface for `purrdf`.
//!
//! The reader half (`read_graph`, `read_all_segments`,
//! `lookaside_from_graph`, …) lives in this adapter crate so `purrdf-core`
//! remains independent of transport. The
//! [`flattened_dataset_from_bytes`] ( Task 4) is the load path the native
//! SPARQL conformance gate replays against the frozen goldens.

pub use crate::gts_core::*;
pub use crate::gts_verify::{
    ContentChainVerification, verify_content_chain, verify_content_chain_with_limits,
};

mod authenticated;
pub use authenticated::{
    AuthenticatedGtsEvidenceV1, AuthenticatedGtsGenerationV1, AuthenticatedGtsImportV1,
    AuthenticatedGtsKeyAlgorithmV1, AuthenticatedGtsKeyV1, AuthenticatedGtsLossesV1,
    AuthenticatedGtsPolicyV1, AuthenticatedGtsSignaturePolicyV1, AuthenticatedGtsV2LossSummaryV1,
    authenticated_gts_read_limits_v1, authenticated_import_gts_v1,
};

mod generation_two;
pub(crate) use generation_two::validate_v2_composites;
pub use generation_two::{
    AttachmentAnswer, AttachmentCoverage, AttachmentEvidence, AttachmentRelations,
    AttachmentSearch, AttachmentView, GTS_OPENER_PROBE_BYTES, GtsDatasetReadError, GtsV2Dataset,
    GtsV2DatasetError, StatementCoverage, StatementRelations, StatementWitness,
    dataset_from_gts_v2_fold, dataset_from_gts_v2_fold_with_language_tag_forms,
    dataset_from_gts_v2_fold_with_losses, has_gts_v2_opener, query_gts_attachments,
    query_gts_attachments_governed, read_gts_dataset, read_gts_v2_dataset, read_gts_v2_rdf_dataset,
};

mod segment_set;
pub use segment_set::{
    PersistedSegmentSet, SegmentMismatch, SegmentSetError, SegmentSetIndex, SegmentSource,
};

mod shard_view;
mod snapshot;
mod substrings;
pub use shard_view::{
    ShardArchive, ShardDatasetView, ShardFile, ShardPageEvidence, ShardPageMode, ShardQueryError,
    ShardQueryEvidence, ShardQueryLimits, ShardScanEvidence, ShardScans, ShardTermGuard,
    ShardTermId, StrictShardProjection,
};
pub use snapshot::{SnapshotDataset, dataset_from_gts_v2_snapshot};
pub use substrings::{
    GtsJoinedSubstringRequest, GtsJoinedSubstringResult, GtsSubstringBatchLimits,
    GtsSubstringRequest, GtsSubstringResult, admit_gts_joined_substring_occurrences,
    admit_gts_substring_input, admit_gts_substring_probes, probe_gts_substring_plans,
    probe_gts_substrings, search_gts_joined_substrings,
};

use crate::RdfDiagnostic;
use crate::gts_resolve::ensure_terms_terminate;
use crate::native_codecs::ser_model::{SerGraph, SerReifierRow, SerTerm, SerTermKind};

/// Copy a real `purrdf_gts::model::Graph` (read from a GTS bundle) into the first-party
/// [`SerGraph`] the native statement-layer fold consumes. The two shapes mirror each
/// other field-for-field; this is a faithful, lossless copy of the terms, base quads,
/// reifier rows, and annotation rows (the only members the fold reads).
///
/// This is the GtsGraph→SerGraph bridge for the CONTAINER read path. purrdf_gts use is
/// allow-listed in this container file (the purrdf.gts bundle reader legitimately yields
/// a real `purrdf_gts::model::Graph`); the codec seam never sees the purrdf-gts model.
///
/// # Quoted triples
///
/// The two models spell a quoted triple's components differently and the difference is
/// load-bearing. `purrdf_gts::model::Term` states them in its own `triple` slot (wire
/// `"tt"`) — that is what [`crate::gts_write`] writes and what
/// `Graph::triple_of` prefers. A [`SerGraph`] has no such slot: EVERY producer of one
/// (the text parsers, the IR lowering in `serialize.rs`) spells a triple TERM as the
/// self-reifier sentinel — the term's `reifier` is its OWN id, and `reifiers` carries
/// `(id, (s, p, o), None)` — which the serializers render inline as `<<( s p o )>>` and
/// skip as an `rdf:reifies` output row. So `tt` is TRANSLATED into that spelling here.
/// Copying the term without it dropped the components on the floor: a modern `tt`-only
/// triple term rendered as `_:unbound_triple_N` on the text path and hard-failed the IR
/// fold with `native-codec-unbound-triple-term`.
///
/// The translated rows are placed AHEAD of the statement layer because
/// `SerGraph::reifier` returns the first row for an id and `tt` takes precedence over
/// the reifier indirection, exactly as `Graph::triple_of` orders them.
///
/// # Self-reaching terms
///
/// Everything downstream of this bridge — the IR fold's `SerInterner`, the
/// N-Triples/TriG writers, the RDF/XML and JSON-LD serializers — walks a quoted
/// triple's components recursively with no depth bound. A triple term that reaches
/// itself (GTS-SPEC §7.3) therefore states no triple here, as does a triple term with
/// neither `tt` nor `rf` and one whose `rf` no `reifies` row binds: the fold interns each
/// as the fresh blank node of an unbound triple term, in a scope no document blank node
/// has, and every `reifies` row naming it still projects.
///
/// # Errors
///
/// Returns `gts-self-reaching-term` when a literal datatype chain resolves through
/// itself, which no walk of the term table could finish.
pub(crate) fn gts_to_ser(g: &purrdf_gts::model::Graph) -> Result<SerGraph, RdfDiagnostic> {
    let reaching = ensure_terms_terminate(g)?;

    let mut described: Vec<SerReifierRow> = Vec::new();
    let mut terms = Vec::with_capacity(g.terms.len());
    for (id, t) in g.terms.iter().enumerate() {
        if reaching.contains(id) {
            // A triple term that reaches itself states no triple (§7.3): it is a
            // triple term with no reifier binding, which the fold interns as the
            // fresh blank node an unbound triple term projects as.
            terms.push(SerTerm {
                kind: SerTermKind::Triple,
                value: None,
                datatype: None,
                lang: None,
                direction: None,
                reifier: None,
            });
            continue;
        }
        let reifier = if t.kind != purrdf_gts::model::TermKind::Triple {
            t.reifier
        } else if let Some(triple) = t.triple {
            // Self-describing (`tt`): re-spell it under the term's own id.
            described.push((id, triple, None));
            Some(id)
        } else if t.reifier.is_some_and(|rid| g.reifier(rid).is_some()) {
            // The legacy indirection already resolves through the statement layer;
            // leave the spelling alone so a genuine `rdf:reifies` row still emits.
            t.reifier
        } else {
            // States no triple (§7.3, third resolution rule): an `rf` with no row,
            // or neither `tt` nor `rf`. The fold interns it as the fresh blank node
            // an unbound triple term projects as. The `rf` is dropped: a `tt` term
            // is re-spelled as a synthetic row under its own id, which an `rf`
            // naming that id would otherwise find, and no real row binds it.
            None
        };
        terms.push(SerTerm {
            kind: match t.kind {
                purrdf_gts::model::TermKind::Iri => SerTermKind::Iri,
                purrdf_gts::model::TermKind::Bnode => SerTermKind::Bnode,
                purrdf_gts::model::TermKind::Literal => SerTermKind::Literal,
                purrdf_gts::model::TermKind::Triple => SerTermKind::Triple,
            },
            value: t.value.clone(),
            datatype: t.datatype,
            lang: t.lang.clone(),
            direction: t.direction.clone(),
            reifier,
        });
    }

    let mut reifiers = described;
    reifiers.extend(g.reifiers.iter().copied());
    Ok(SerGraph {
        terms,
        quads: g.quads.clone(),
        reifiers,
        annotations: g.annotations.clone(),
        named_graphs: Vec::new(),
        // A GTS container stores fully-resolved absolute terms and carries no document
        // base, so the graph it bridges into has none either. This is an INGRESS bridge
        // in any case: the graph is folded into the IR, never written out from here.
        base: None,
    })
}

/// Load a real `purrdf_gts::model::Graph` (read from a GTS bundle) into a frozen
/// [`RdfDataset`](crate::RdfDataset), **preserving** every named graph on its base
/// quads. This is the container→dataset bridge for the release fold, which holds a language
/// tag folded to lower case and returns no loss report (use [`crate::import_gts_events`] for one). The fold runs
/// `purrdf_gts::model::Graph` → `gts_to_ser` → the native statement-layer fold
/// (`dataset_from_ser_graph`),
/// which re-binds the `rdf:reifies` reifier/annotation side-tables and keeps each base
/// quad's graph component. It is the native inverse of the old `to_nquads(&graph)` +
/// `parse_dataset(nquads, …)` round-trip — the SAME dataset content, with no codec text
/// in the middle — so a snapshot rebuilt from it is byte-identical to the round-trip's.
pub fn dataset_from_gts_graph(
    g: &purrdf_gts::model::Graph,
) -> Result<std::sync::Arc<crate::RdfDataset>, RdfDiagnostic> {
    let ser = gts_to_ser(g)?;
    crate::native_codecs::parse::dataset_from_ser_graph(&ser)
}

/// Load a GTS bundle into a frozen [`RdfDataset`](crate::RdfDataset) with **every**
/// named graph folded into the default graph. This is the load path the native SPARQL
/// conformance gate (`crates/sparql-conformance`) replays against the frozen goldens,
/// which were captured over the same flatten-to-default-graph view. Implemented
/// entirely on the `gts` reader path: `read_all_segments` (re-exported
/// from the `purrdf-core` kernel) → `gts_to_ser` → the native statement-layer
/// fold (`flattened_dataset_from_ser_graph`), which re-homes each base quad's graph
/// component to the default graph (`None`) before `freeze()`.
pub fn flattened_dataset_from_gts_graph(
    g: &purrdf_gts::model::Graph,
) -> Result<std::sync::Arc<crate::RdfDataset>, RdfDiagnostic> {
    let ser = gts_to_ser(g)?;
    crate::native_codecs::parse::flattened_dataset_from_ser_graph(&ser)
}

/// Load a GTS bundle's bytes into a flattened frozen [`RdfDataset`](crate::RdfDataset).
/// See [`flattened_dataset_from_gts_graph`].
pub fn flattened_dataset_from_bytes(
    bytes: &[u8],
) -> Result<std::sync::Arc<crate::RdfDataset>, RdfDiagnostic> {
    let graph = read_all_segments(bytes)?;
    flattened_dataset_from_gts_graph(&graph)
}

/// Load and flatten GTS bytes under a whole-read resource contract.
///
/// # Errors
/// Returns the first resource refusal or ordinary fold failure without a
/// partial dataset.
pub fn flattened_dataset_from_bytes_with_limits(
    bytes: &[u8],
    limits: purrdf_gts::reader::GtsReadLimits,
) -> Result<std::sync::Arc<crate::RdfDataset>, RdfDiagnostic> {
    let graph = read_graph_with_limits(bytes, true, limits)?;
    flattened_dataset_from_gts_graph(&graph)
}

#[cfg(test)]
mod tests {
    use super::*;
    use purrdf_gts::model::{Graph, Term, TermKind};
    use purrdf_gts::writer::Writer;
    use purrdf_lex::cbor::Value;

    fn private_lang_named_graph() -> Graph {
        let mut graph = Graph::default();
        graph.terms.push(Term {
            kind: TermKind::Iri,
            value: Some("https://example.org/s".to_owned()),
            datatype: None,
            lang: None,
            direction: None,
            reifier: None,
            triple: None,
        });
        graph.terms.push(Term {
            kind: TermKind::Iri,
            value: Some("https://example.org/p".to_owned()),
            datatype: None,
            lang: None,
            direction: None,
            reifier: None,
            triple: None,
        });
        graph.terms.push(Term {
            kind: TermKind::Literal,
            value: Some("hallo".to_owned()),
            datatype: None,
            lang: Some("x-purrdf-afrikaans".to_owned()),
            direction: None,
            reifier: None,
            triple: None,
        });
        graph.terms.push(Term {
            kind: TermKind::Iri,
            value: Some("https://example.org/graph".to_owned()),
            datatype: None,
            lang: None,
            direction: None,
            reifier: None,
            triple: None,
        });
        graph
            .meta
            .push(("producer".to_owned(), Value::Text("purrdf-test".to_owned())));
        graph.segment_profiles.push("rdf12".to_owned());
        graph.quads.push((0, 1, 2, Some(3)));
        graph
    }

    /// The [`flattened_dataset_from_bytes`] folds the one named-graph
    /// quad into the DEFAULT graph (graph component `None`). This is the load contract
    /// the  Task-4 native conformance gate relies on, and it accepts a
    /// private (`x-purrdf-…`) language tag.
    #[test]
    fn flattened_dataset_from_bytes_folds_named_graph_into_default() {
        let graph = private_lang_named_graph();
        let writer =
            Writer::deterministic(&graph, "purrdf-test").expect("deterministic GTS writer");
        let bytes = writer.to_bytes();

        let dataset = flattened_dataset_from_bytes(&bytes).expect("native flattened dataset");
        let quads: Vec<_> = dataset.quads().collect();
        assert_eq!(quads.len(), 1, "the single source quad survives the fold");
        assert!(
            quads[0].g.is_none(),
            "the named graph was re-homed to the default graph (None)"
        );
    }
}
