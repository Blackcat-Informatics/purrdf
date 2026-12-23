// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A reference, in-memory, demand-paged dataset — [`PagedDataset`] — that composes
//! many frozen [`RdfDataset`] pages into ONE logical dataset queried through the
//! id-agnostic [`DatasetView`] trait, with `type Id = GlobalTermId`.
//!
//! # What a page is, and how ids compose
//!
//! Each page is a frozen [`RdfDataset`] with its own dense, dataset-local
//! [`TermId`] space. The paged view addresses terms in the shared
//! [`GlobalTermId`] space of a single
//! [`GlobalDictionary`]: every page term is re-interned
//! BY VALUE into that dictionary (boundary G1, in
//! [`PageTranslation::build`](translation::PageTranslation::build)), so equal RDF
//! values across pages collapse onto one `GlobalTermId` and cross-page joins unify
//! automatically. A per-page [`PageTranslation`] maps local↔global.
//!
//! # Seal-then-lazy contract
//!
//! [`PagedDataset::from_provider`] runs an EAGER seal pass: it materializes every
//! page exactly once, folds its terms into the shared dictionary, ORs its
//! capabilities, and tracks the total quad count — the dictionary MUST be complete
//! before any query, so [`term_id_by_value`](DatasetView::term_id_by_value) is
//! correct for terms on pages that have not been re-queried. The seal pass then DROPS
//! the materialized page (it is not kept resident); query-time access re-materializes
//! it through the [`PageProvider`] and caches the result in the slot's
//! [`OnceLock`]. For an [`InMemoryPageProvider`] the
//! re-materialize is a cheap `Arc::clone`; for a
//! [`CountingDemandProvider`] it is a counted
//! rebuild — which is exactly what makes the lazy hook observable at query time.
//!
//! # Infallible and fallible query surfaces
//!
//! Direct use of `PagedDataset` as a [`DatasetView`] requires a provider that cannot
//! fail after sealing, such as [`InMemoryPageProvider`]. If provider materialization
//! can fail, drift generations, be cancelled, reach a deadline, or exceed a resource
//! budget, construct a fresh [`PagedQueryView`] with [`PagedDataset::query_view`] for
//! each execution and use an evaluator entry point that accepts
//! [`FallibleDatasetView`](crate::FallibleDatasetView). Only its final ready status is
//! a completeness certificate; iterator exhaustion alone is not.
//!
//! # Page admission (G10)
//!
//! A page is materialized only when it can PROVABLY contribute a row, and the
//! decision is made from sealed metadata before any provider call. Each page's
//! [`PageTranslation`] carries an exact summary — per-term occurrence counts for the
//! base-quad subject, predicate and object positions and for each side table's
//! reifier column, plus per-graph row counts for all three composed streams — keyed
//! in that page's own LOCAL [`TermId`] space. Local keying is what
//! makes the summary invariant under [`compact`](PagedDataset::compact), which renumbers only the
//! global side.
//!
//! `admission::admit_pattern` applies the law and reports a named reason when it
//! refuses, so a refusal can be asserted against the clause that produced it. Each
//! clause is EXACT — it refuses only when no base quad on that page can match that
//! axis — and their conjunction is a sound but not complete filter: an admitted page
//! may still yield nothing, which is correct. Graph-constrained reads additionally
//! walk a dataset-level graph-to-page index rather than every page; that index is
//! derived at every constructor and never persisted, so page and global renumbering
//! are both picked up automatically.
//!
//! The summary authorizes SKIPPING, so an under-reporting one would skip a page that
//! holds matching rows and return a short answer wrapped in a completeness
//! certificate. Every page that is materialized is therefore certified as it is
//! admitted, in EVERY build profile, by comparing the `O(1)` digest sealed into its
//! `PageSummary` against the digest re-derived from the materialized content; a
//! drift in either direction changes that digest and is refused as typed invalid
//! data. [`PagedDataset::verify_parts`] remains the explicitly paid pass: it reaches
//! the pages a pruning decision would have skipped, and it re-derives the whole
//! summary so it can name the field that disagrees.
//!
//! # Determinism
//!
//! Pages iterate in ascending [`PageId`] order and each page yields in its frozen
//! in-page order, so every egress (`quads`, `quads_for_pattern`, the reifier/
//! annotation views) is deterministic. Pages are quad-disjoint (G3, enforced at
//! freeze), so no cross-page dedup is needed. A [`PagedQueryView`] additionally
//! records first page requests in evaluation order and charges each admitted page
//! exactly once. On that view, planning and the recorded request sequence do
//! not depend on page residency. Both views estimate cardinality from the same
//! sealed counts. A direct `PagedDataset` query may borrow a warm ordered run
//! for an exact predicate and object in a graph carried by one asserted page
//! and no statement-layer pages. Its page-local identity order must match the
//! global order. Testing eligibility does not open a page or build an index.

pub(crate) mod admission;
pub(crate) mod graph_index;
pub(crate) mod persist;
pub mod provider;
pub mod query;
pub mod stack;
mod subject_order;
pub(crate) mod summary;
pub mod translation;

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use super::statistics::{LocalStatistics, StatisticsMergeError};
use crate::dataset_view::{DatasetView, GraphMatch};
use crate::ir::{GlobalDictionary, GlobalTermId, QuadIds, RdfDataset, TermId, TermValue};
use crate::{FastHasher, FastMap, RdfStoreCapabilities};
use admission::PageAdmission;
use graph_index::GraphPageIndex;
use purrdf_lex::allocation::{Memory, Resident};
use summary::{PageStream, PageSummary};

pub use persist::PartsCodecError;
pub use provider::{
    CountingDemandProvider, InMemoryPageProvider, PageFault, PageFaultKind, PageGeneration, PageId,
    PageMaterialization, PageProvider, SubsetPageProvider,
};
pub use query::{
    PageReadCause, PagedQueryError, PagedQueryEvidence, PagedQueryLimits, PagedQueryView,
};
pub use stack::{
    CanonicalPagedError, PagedStack, PagedStackError, PagedStackEvidence, PagedStackQueryView,
    PagedStackSnapshot, PagedStackSnapshotError, StackPageOrigin, StackSource,
    canonical_paged_seal,
};
pub use summary::PageSummaryError;
pub use translation::PageTranslation;

/// One page of a [`PagedDataset`]: its [`PageId`], the local↔global
/// [`PageTranslation`] built at seal time, and a lazily-cached resident
/// [`RdfDataset`] (empty after the seal pass; filled on first query-time access).
#[derive(Debug)]
pub(crate) struct PageSlot {
    /// The page's dense ordinal (equals its index in `PagedDataset::pages`).
    id: PageId,
    /// The seal-time local↔global term-id map for this page.
    translation: PageTranslation,
    /// The query-time re-materialization cache. Empty after the seal pass; filled by
    /// [`PagedDataset::page`] on first access (deterministic per the provider
    /// contract).
    resident: OnceLock<Arc<RdfDataset>>,
    /// This page's capabilities, captured at seal time so
    /// [`with_pages`](PagedDataset::with_pages) can recompute the honest composite of
    /// a page SUBSET without re-materializing.
    caps: RdfStoreCapabilities,
    /// This page's quad count, captured at seal time so a page-subset dataset can sum
    /// its own `total_quads` without re-materializing.
    quad_count: u64,
    /// The deterministic provider-reported byte charge captured at seal time.
    byte_len: u64,
}

impl PageSlot {
    fn shape_mismatch(&self, materialization: &PageMaterialization) -> Option<String> {
        let page = materialization.dataset.as_ref();
        if materialization.byte_len != self.byte_len {
            return Some(format!(
                "byte charge changed from sealed {} to materialized {}",
                self.byte_len, materialization.byte_len
            ));
        }
        if page.term_count() != self.translation.term_count() {
            return Some(format!(
                "term count changed from sealed {} to materialized {}",
                self.translation.term_count(),
                page.term_count()
            ));
        }
        if u64::try_from(page.quad_count()).expect("bounded page count fits u64") != self.quad_count
        {
            return Some(format!(
                "quad count changed from sealed {} to materialized {}",
                self.quad_count,
                page.quad_count()
            ));
        }
        if page.capabilities() != self.caps {
            return Some("page capabilities changed after sealing".to_owned());
        }
        None
    }

    fn metadata_mismatch(
        &self,
        materialization: &PageMaterialization,
        dictionary: &GlobalDictionary,
    ) -> Option<String> {
        if let Some(message) = self.shape_mismatch(materialization) {
            return Some(message);
        }
        let page = materialization.dataset.as_ref();
        // Equal counts do not certify the local-to-global map.
        for local_index in 0..self.translation.term_count() {
            let local =
                TermId::from_index(u32::try_from(local_index).expect("page term index fits u32"))
                    .expect("stored term index is representable");
            let global = self.translation.to_global(local);
            let translated = page
                .resolve(local)
                .map_ids(|id| self.translation.to_global(id));
            if translated != dictionary.resolve(global) {
                return Some(format!("term value changed at local index {local_index}"));
            }
        }
        None
    }
}

/// Why sealing a provider into a [`PagedDataset`] failed.
///
/// The seal pass is the checked construction path: besides a provider
/// [`PageFault`], it REFUSES (never silently dedups) when the pages are not
/// quad-disjoint in [`GlobalTermId`] space — i.e. the same global quad `(s, p, o, g)`
/// occurs on more than one page (G3). Naming both offending pages and the quad makes
/// the refusal actionable.
#[derive(Debug)]
#[non_exhaustive]
pub enum PagedFreezeError {
    /// Logical capacity or physical storage refusal while sealing metadata.
    Storage(purrdf_lex::allocation::StorageError),
    /// A page could not be materialized by the provider.
    Page(PageFault),
    /// A composed logical quad count exceeded the global address space.
    LogicalCountExhausted,
    /// The provider changed snapshots while sealing, or a warm-restart certificate
    /// names a different generation from the provider's current snapshot.
    GenerationMismatch {
        /// The generation captured by sealing or stored with the warm metadata.
        expected: PageGeneration,
        /// The provider's observed generation.
        actual: PageGeneration,
    },
    /// Warm metadata and the provider describe different numbers of pages.
    PageCountMismatch {
        /// The number of persisted page metadata records.
        metadata: u64,
        /// The number of pages exposed by the provider.
        provider: u64,
    },
    /// Two pages carry the SAME global quad — the pages are not quad-disjoint, so the
    /// seal refuses rather than collapse the duplicate. Boxed to keep the enum (and
    /// therefore the seal `Result`) small.
    QuadOverlap(Box<PagedQuadOverlap>),
    /// A page could not be summarized from its own tables.
    Summary {
        /// The page being frozen or verified.
        page: PageId,
        /// Original summary refusal.
        cause: PageSummaryError,
    },
    /// A page's freshly re-derived `PageSummary` disagrees with the one it was
    /// sealed with — its materialized content has drifted since certification.
    ///
    /// The pruning law (the `admit_pattern` law, over the dataset-level
    /// graph-to-page index) trusts the sealed summary to authorize SKIPPING a page
    /// without materializing it. A page that IS materialized has its sealed summary
    /// digest re-checked as it is admitted, in every build profile, and reports the
    /// drift on its own surface ([`PageFault::invalid_data`] or
    /// [`PagedQueryError::InvalidData`]); this variant is the freeze-time surface's
    /// counterpart, raised by [`PagedDataset::verify_parts`] — which materializes
    /// every page unconditionally and so also reaches the pages a pruning decision
    /// would have skipped. A page that cannot be summarized reports
    /// [`Self::Summary`].
    SummaryDrift {
        /// The page whose materialized content no longer matches its sealed summary.
        page: PageId,
        /// Diagnostic detail describing the disagreement.
        message: String,
    },
}

/// Which composed quad stream a [`PagedFreezeError::QuadOverlap`] refusal came from.
/// The paged view exposes three cross-page streams that each assume disjoint pages and
/// do NO cross-page dedup — the primary quads and the two RDF 1.2 side tables — so the
/// seal enforces disjointness on all three, not just the primary quads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PagedQuadTable {
    /// The base (asserted) quads, surfaced by [`DatasetView::quads`].
    Primary,
    /// The reifier bindings, surfaced by [`DatasetView::reifier_quads`] as
    /// `(reifier, rdf:reifies, triple-term)` virtual quads.
    Reifier,
    /// The annotation triples, surfaced by [`DatasetView::annotation_quads`].
    Annotation,
}

impl PagedQuadTable {
    /// A short human label for the refusal message.
    const fn label(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Reifier => "reifier side-table",
            Self::Annotation => "annotation side-table",
        }
    }
}

/// The offending quad of a [`PagedFreezeError::QuadOverlap`] refusal: the two pages
/// that share it, which composed stream it belongs to, and the quad resolved to
/// dataset-independent [`TermValue`]s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PagedQuadOverlap {
    /// The lower-numbered page that first carried the quad.
    pub first_page: PageId,
    /// The higher-numbered page that repeats it.
    pub second_page: PageId,
    /// Which cross-page quad stream (primary or a side table) the duplicate is in.
    pub table: PagedQuadTable,
    /// The shared quad's subject value.
    pub subject: TermValue,
    /// The shared quad's predicate value.
    pub predicate: TermValue,
    /// The shared quad's object value.
    pub object: TermValue,
    /// The shared quad's graph value (`None` = the default graph).
    pub graph: Option<TermValue>,
}

impl From<PageFault> for PagedFreezeError {
    fn from(fault: PageFault) -> Self {
        Self::Page(fault)
    }
}

impl From<StatisticsMergeError> for PagedFreezeError {
    fn from(error: StatisticsMergeError) -> Self {
        match error {
            StatisticsMergeError::Storage(error) => Self::Storage(error),
            StatisticsMergeError::Encoding(error) => {
                Self::Page(PageFault::invalid_data(PageId(0), error.to_string()))
            }
        }
    }
}

impl std::fmt::Display for PagedFreezeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(error) => error.fmt(f),
            Self::Page(fault) => write!(f, "{fault}"),
            Self::LogicalCountExhausted => f.write_str("paged logical quad count exhausted"),
            Self::GenerationMismatch { expected, actual } => write!(
                f,
                "paged snapshot generation mismatch: metadata/seal generation {expected}, \
                 provider generation {actual}"
            ),
            Self::PageCountMismatch { metadata, provider } => write!(
                f,
                "paged snapshot page-count mismatch: {metadata} metadata records, \
                 {provider} provider pages"
            ),
            Self::QuadOverlap(o) => write!(
                f,
                "pages {} and {} are not quad-disjoint in the {} stream: the global quad \
                 (s={:?}, p={:?}, o={:?}, g={:?}) occurs on both; PagedDataset refuses \
                 to silently dedup: every quad belongs to exactly one page",
                o.first_page.0,
                o.second_page.0,
                o.table.label(),
                o.subject,
                o.predicate,
                o.object,
                o.graph
            ),
            Self::Summary { page, cause } => write!(
                f,
                "page {}'s materialized content disagrees with its sealed summary: {cause}",
                page.0
            ),
            Self::SummaryDrift { page, message } => write!(
                f,
                "page {}'s materialized content disagrees with its sealed summary: {message}",
                page.0
            ),
        }
    }
}

impl std::error::Error for PagedFreezeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::Page(fault) => Some(fault),
            Self::Summary { cause, .. } => Some(cause),
            Self::LogicalCountExhausted
            | Self::GenerationMismatch { .. }
            | Self::PageCountMismatch { .. }
            | Self::QuadOverlap(_)
            | Self::SummaryDrift { .. } => None,
        }
    }
}

impl purrdf_hash::error::StructuredError for PagedFreezeError {
    purrdf_hash::error_visit! {
        Storage(cause) => "paged-freeze-storage" { "cause" => Cause(cause) },
        Page(cause) => "paged-freeze-page" { "cause" => Cause(cause) },
        LogicalCountExhausted => "paged-freeze-logical-count-exhausted" {},
        GenerationMismatch { expected, actual } => "paged-freeze-generation-mismatch" {
            "expected" => Unsigned(u128::from(expected.0)), "actual" => Unsigned(u128::from(actual.0)),
        },
        PageCountMismatch { metadata, provider } => "paged-freeze-page-count-mismatch" {
            "metadata" => Unsigned(u128::from(*metadata)), "provider" => Unsigned(u128::from(*provider)),
        },
        QuadOverlap(overlap) => "paged-freeze-quad-overlap" {
            "first_page" => Unsigned(u128::from(overlap.first_page.0)),
            "second_page" => Unsigned(u128::from(overlap.second_page.0)),
            "stream" => Text(overlap.table.label()),
            "subject" => Record(&overlap.subject), "predicate" => Record(&overlap.predicate),
            "object" => Record(&overlap.object),
            "graph" => Value(overlap.graph.as_ref().map_or(purrdf_hash::error::ErrorValue::Absent,
                |value| purrdf_hash::error::ErrorValue::Record(value))),
        },
        Summary{page,cause}=>"paged-freeze-summary"{
            "page"=>Unsigned(u128::from(page.0)),"cause"=>Cause(cause),
        },
        SummaryDrift { page, message } => "paged-freeze-summary-drift" {
            "page" => Unsigned(u128::from(page.0)), "message" => Text(message),
        },
    }
}

/// One page's pre-built seal metadata, the unit of
/// [`PagedDataset::from_parts`]/[`to_parts`](PagedDataset::to_parts).
///
/// A [`PageTranslation`] can only be produced by walking a page (its by-value
/// re-intern boundary), so this is NOT how a fresh corpus is ingested — it is how an
/// ALREADY-INDEXED store is reconstituted. A backend that persists its
/// [`GlobalDictionary`] and per-page translations reloads a [`PagedDataset`] from these
/// parts WITHOUT re-scanning every page (the warm-restart path), where
/// [`from_provider`](PagedDataset::from_provider) would eagerly re-materialize all of
/// them. `capabilities`, `quad_count`, and `byte_len` are the page's seal-time
/// metadata, kept so the reconstituted dataset answers
/// [`capabilities`](DatasetView::capabilities) and [`len_hint`](DatasetView::len_hint)
/// without a materialization.
#[derive(Debug, Clone)]
pub struct PagePart {
    /// The page's local↔global term-id map (as built at its original seal).
    pub translation: PageTranslation,
    /// The page's capabilities, captured at seal time.
    pub capabilities: RdfStoreCapabilities,
    /// The page's quad count, captured at seal time.
    pub quad_count: u64,
    /// The provider-reported byte charge, captured at seal time.
    pub byte_len: u64,
}

impl PagePart {
    /// Seal the metadata of one closed page: fold its terms into the shared
    /// `dictionary` by value and record its translation, summary, capabilities
    /// and quad count. `byte_len` is the charge a provider reports when it later
    /// materializes the page.
    ///
    /// This is the only way to produce a part for a page that has no dataset-level
    /// seal pass. The part belongs to `dictionary` and to every part sealed
    /// against it.
    ///
    /// # Errors
    /// [`PagedFreezeError::Summary`] if the page names a term or graph its own
    /// tables lack, [`PagedFreezeError::Storage`] if the dictionary or summary
    /// cannot be admitted, and [`PagedFreezeError::LogicalCountExhausted`] if the
    /// quad count does not fit.
    pub fn seal(
        page_id: PageId,
        page: &RdfDataset,
        dictionary: &mut GlobalDictionary,
        byte_len: u64,
    ) -> Result<Self, PagedFreezeError> {
        let translation =
            PageTranslation::try_build(page, dictionary).map_err(|error| match error {
                translation::TranslationError::Storage(error) => PagedFreezeError::Storage(error),
                translation::TranslationError::Summary(cause) => PagedFreezeError::Summary {
                    page: page_id,
                    cause,
                },
            })?;
        Ok(Self {
            translation,
            capabilities: page.capabilities(),
            quad_count: u64::try_from(page.quad_count())
                .map_err(|_| PagedFreezeError::LogicalCountExhausted)?,
            byte_len,
        })
    }

    /// Append this part's persisted form: translation, summary, capabilities,
    /// quad count and byte charge. [`Self::decode`] is the exact inverse.
    ///
    /// # Errors
    /// Returns a storage refusal. The destination can retain a partial part.
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), PartsCodecError> {
        self.translation.encode(out)?;
        let caps = self.capabilities;
        persist::put_byte(
            out,
            u8::from(caps.named_graphs)
                | u8::from(caps.quoted_triples) << 1
                | u8::from(caps.reifiers) << 2
                | u8::from(caps.annotations) << 3
                | u8::from(caps.source_locations) << 4
                | u8::from(caps.loss_records) << 5
                | u8::from(caps.lookaside) << 6,
        )?;
        persist::put_varint(out, self.quad_count)?;
        persist::put_varint(out, self.byte_len)
    }

    /// The sealed provider byte charge for reading this page.
    #[must_use]
    pub const fn byte_charge(&self) -> u64 {
        self.byte_len
    }

    /// Read one part written by [`Self::encode`] against a dictionary of
    /// `dictionary_len` terms, returning it with the number of bytes consumed.
    ///
    /// The decoded counts and statistics reproduce their sealed digest. This
    /// codec does not authenticate bytes, including the value intervals used
    /// for pruning. Verify the enclosing carrier's integrity before use.
    /// [`PagedDataset::verify_parts`] checks that the parts describe their pages,
    /// including parts for pages a query would otherwise skip.
    ///
    /// # Errors
    /// A typed refusal for truncated or inconsistent bytes.
    pub fn decode(bytes: &[u8], dictionary_len: u64) -> Result<(Self, usize), PartsCodecError> {
        let mut reader = persist::Reader::new(bytes);
        let translation = PageTranslation::decode(&mut reader, dictionary_len)?;
        let flags = reader.byte()?;
        if flags >> 7 != 0 {
            return Err(PartsCodecError::Malformed("unknown capability flag"));
        }
        let capabilities = RdfStoreCapabilities {
            named_graphs: flags & 1 != 0,
            quoted_triples: flags & 2 != 0,
            reifiers: flags & 4 != 0,
            annotations: flags & 8 != 0,
            source_locations: flags & 16 != 0,
            loss_records: flags & 32 != 0,
            lookaside: flags & 64 != 0,
        };
        let quad_count = reader.varint()?;
        let byte_len = reader.varint()?;
        let summary = translation.summary();
        let summarized = summary
            .declared_graphs()
            .try_fold(summary.default_rows(PageStream::Base), |total, graph| {
                total.checked_add(summary.graph_rows(graph, PageStream::Base))
            });
        if summarized != Some(quad_count) {
            return Err(PartsCodecError::Malformed(
                "quad count differs from the summary",
            ));
        }
        Ok((
            Self {
                translation,
                capabilities,
                quad_count,
                byte_len,
            },
            bytes.len() - reader.remaining(),
        ))
    }
}

/// A reference demand-paged dataset composing many frozen [`RdfDataset`] pages into
/// one logical [`DatasetView`] keyed on [`GlobalTermId`].
///
/// Direct `DatasetView` reads carry the infallible-provider contract. For a provider
/// that can fail after sealing, start each operation with [`Self::query_view`] and
/// execute it through a [`FallibleDatasetView`](crate::FallibleDatasetView)-aware
/// boundary. See the [module docs](self) for the id-composition, seal-then-lazy, and
/// completeness contracts.
pub struct PagedDataset {
    /// Exact translated statistics, shared with the certified parts for a warm
    /// metadata-only reopen. Its ownership never includes materialized pages.
    statistics: Arc<PagedStatistics>,
    /// The shared value-interner: the single global id space over all pages. Its own
    /// reverse value index answers [`term_id_by_value`](DatasetView::term_id_by_value)
    /// and [`resolve`](DatasetView::resolve) WITHOUT materializing any page.
    dictionary: GlobalDictionary,
    /// The pages in ascending [`PageId`] order (`pages[i].id == PageId(i)`).
    pages: Box<[PageSlot]>,
    /// The demand-paging hook. Shared (`Arc`) so the dataset stays `Send + Sync`.
    provider: Arc<dyn PageProvider>,
    /// The immutable provider snapshot to which the dictionary, translations, and
    /// per-page metadata belong.
    generation: PageGeneration,
    /// The OR of every page's capabilities (an honest composite: a flag is on iff
    /// some page surfaces it).
    caps: RdfStoreCapabilities,
    /// The total quad count, summed at seal time so [`len_hint`](DatasetView::len_hint)
    /// never materializes a page.
    total_quads: u64,
    /// The dataset-level "which pages carry graph G" index, DERIVED (never
    /// persisted) from the completed `pages` in every constructor — see
    /// [`GraphPageIndex::derive`]. Read via [`graph_index`](Self::graph_index) by
    /// the page-admission candidate selection (`admission::candidate_pages`) in
    /// both `quads_for_pattern` and `cardinality_estimate` below.
    graph_index: GraphPageIndex,
}

#[derive(Debug)]
pub(super) struct PagedStatistics {
    snapshot_identity: purrdf_hash::hex::Digest32,
    identities: Box<[Arc<()>]>,
    values: LocalStatistics<GlobalTermId>,
}

/// One metadata merge home for every constructor. Certified unchanged parts
/// reuse their immutable bundle in O(page count), without rewalking domains.
fn seal_statistics(pages: &mut [PageSlot]) -> Result<Arc<PagedStatistics>, StatisticsMergeError> {
    if let Some(cached) = pages
        .first()
        .and_then(|slot| slot.translation.statistics_bundle.as_ref())
        && cached.identities.len() == pages.len()
        && cached
            .identities
            .iter()
            .zip(pages.iter())
            .all(|(identity, slot)| Arc::ptr_eq(identity, &slot.translation.identity))
    {
        return Ok(cached.clone());
    }
    let mut admission = Resident;
    let mut memory = Memory::new(&mut admission);
    let values = LocalStatistics::merge_translated(
        pages.iter(),
        |slot| &slot.translation.summary().statistics,
        |slot, id| slot.translation.to_global(id),
        &mut memory,
    )?;
    let identities = memory.collect(pages.iter().map(|slot| slot.translation.identity.clone()))?;
    const SNAPSHOT: purrdf_hash::Domain =
        purrdf_hash::Domain::new(b"purrdf-core/paged-snapshot/v1");
    let mut hash = purrdf_hash::blake3::Hasher::new();
    hash.update(SNAPSHOT.as_bytes());
    hash.update(&(pages.len() as u64).to_le_bytes());
    for page in pages.iter() {
        hash.update(page.translation.summary().snapshot_identity.as_bytes());
    }
    let statistics = Arc::new(PagedStatistics {
        snapshot_identity: purrdf_hash::hex::Digest32::new(*hash.finalize().as_bytes()),
        identities: memory.boxed_slice(identities)?,
        values,
    });
    for slot in pages {
        slot.translation.statistics_bundle = Some(statistics.clone());
    }
    Ok(statistics)
}

impl PagedDataset {
    fn range_may_match(
        &self,
        slot: &PageSlot,
        stream: PageStream,
        predicate: Option<GlobalTermId>,
        range: crate::AnnotationValueRange<'_>,
    ) -> Result<bool, purrdf_lex::allocation::StorageError> {
        let Some(workspace) = range.workspace else {
            return Ok(true);
        };
        if workspace.stopped() {
            return Ok(false);
        }
        let index = match stream {
            PageStream::Base => 0,
            PageStream::Annotation => 1,
            PageStream::Reifier => return Ok(true),
        };
        for interval in &slot.translation.summary().intervals[index] {
            if predicate.is_some_and(|predicate| {
                slot.translation.to_global(interval.predicate) != predicate
            }) {
                continue;
            }
            let mut storage = crate::annotation_range::RangeMemory(workspace);
            let endpoints = interval.endpoints.map(|(low, high)| {
                (
                    slot.translation.to_global(low),
                    slot.translation.to_global(high),
                )
            });
            match crate::annotation_range::interval_may_match(
                self,
                endpoints,
                range,
                &mut Memory::new(&mut storage),
            ) {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(crate::annotation_range::RangeReadError::Storage(error)) => {
                    if workspace.stopped() {
                        return Ok(false);
                    }
                    workspace.record_failure(error);
                    return Err(error);
                }
                Err(crate::annotation_range::RangeReadError::Read(error)) => match error {},
            }
        }
        Ok(false)
    }
}

impl std::fmt::Debug for PagedDataset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `dyn PageProvider` is not `Debug`; summarize by page count instead.
        f.debug_struct("PagedDataset")
            .field("page_count", &self.pages.len())
            .field("term_count", &self.dictionary.len())
            .field("total_quads", &self.total_quads)
            .field("generation", &self.generation)
            .field("caps", &self.caps)
            // `dictionary`, `pages`, and the `dyn` `provider` are intentionally
            // summarized above rather than dumped.
            .finish_non_exhaustive()
    }
}

impl PagedDataset {
    /// Seal a provider's pages into a queryable paged dataset (the eager
    /// correctness-required pass; see the [module docs](self)). This is the CHECKED
    /// construction path — the only public constructor — so the quad-disjointness
    /// refusal below is always on the production path, never a test-only helper.
    ///
    /// For each `PageId` in `0..page_count` this materializes the page ONCE, folds
    /// its terms into the shared [`GlobalDictionary`] by value, ORs its capabilities,
    /// and adds its quad count to the running total — then drops the materialized
    /// page (query-time access re-materializes it, cached).
    ///
    /// # Quad-disjointness (G3)
    ///
    /// Pages MUST be quad-disjoint in [`GlobalTermId`] space. After mapping each
    /// page's quads to the shared id space, if the SAME global quad `(s, p, o, g)`
    /// appears on more than one page the seal REFUSES with
    /// [`PagedFreezeError::QuadOverlap`] — it never silently dedups (the paged read
    /// path assumes disjoint pages and does no cross-page dedup). The disjoint success
    /// path is behavior-identical to before.
    ///
    /// # Errors
    ///
    /// [`PagedFreezeError::Page`] if a page cannot be materialized or reports the
    /// wrong generation; [`PagedFreezeError::GenerationMismatch`] if the provider
    /// changes snapshots during the seal; [`PagedFreezeError::PageCountMismatch`] if
    /// its page count changes; or [`PagedFreezeError::QuadOverlap`] if two pages share
    /// a global quad.
    pub fn from_provider(provider: Arc<dyn PageProvider>) -> Result<Self, PagedFreezeError> {
        let generation = provider.generation();
        let page_count = provider.page_count();
        let mut dictionary = GlobalDictionary::new();
        let mut caps = RdfStoreCapabilities::plain_rdf();
        let mut total_quads = 0_u64;
        let mut pages: Vec<PageSlot> =
            Vec::with_capacity(usize::try_from(page_count).map_err(|_| {
                PagedFreezeError::Page(PageFault::invalid_data(
                    PageId(0),
                    "page metadata does not fit a local allocation",
                ))
            })?);
        // G3 refusal ledgers: the first page on which each global quad was seen, kept
        // PER composed stream. A second sighting on a LATER page is a non-disjoint
        // overlap in that stream. The paged read path concatenates each stream across
        // pages and does NO cross-page dedup, so the seal enforces disjointness on all
        // three — the primary quads AND both RDF 1.2 side tables (reifier bindings,
        // annotation triples). Insertion order is deterministic (pages ascending, each
        // page's quads in frozen order), so the refusal is reproducible. The ledgers
        // are SEPARATE: a base quad and a reifier virtual quad may legitimately share
        // the same `(s, p, o, g)` values without being a duplicate emission, because
        // they surface through different trait methods.
        type GlobalQuad = (
            GlobalTermId,
            GlobalTermId,
            GlobalTermId,
            Option<GlobalTermId>,
        );
        let mut seen_primary: FastMap<GlobalQuad, PageId> = FastMap::default();
        let mut seen_reifier: FastMap<GlobalQuad, PageId> = FastMap::default();
        let mut seen_annotation: FastMap<GlobalQuad, PageId> = FastMap::default();
        for i in 0..page_count {
            let id = PageId(i);
            let materialization = provider.materialize(id)?;
            if materialization.generation != generation {
                return Err(PageFault::stale_generation(
                    id,
                    generation,
                    materialization.generation,
                )
                .into());
            }
            let page = materialization.dataset;
            // Boundary G1: fold this page's terms into the shared dictionary BY VALUE.
            // This must happen for every page before any query so the dictionary is
            // complete (value lookups are correct for terms on not-yet-requeried
            // pages).
            let translation = PageTranslation::try_build(&page, &mut dictionary).map_err(
                |error| match error {
                    translation::TranslationError::Storage(error) => {
                        PagedFreezeError::Storage(error)
                    }
                    translation::TranslationError::Summary(cause) => {
                        PagedFreezeError::Summary { page: id, cause }
                    }
                },
            )?;
            let page_caps = page.capabilities();
            let page_quads = u64::try_from(page.quad_count()).expect("bounded page count fits u64");
            // G3: map each of this page's quads (primary + side tables) to the shared id
            // space and refuse on a cross-page collision. A page's own quads within a
            // stream are distinct and its terms map injectively to global ids, so any
            // collision here is with an EARLIER page. `key` is `Copy`, so it survives
            // the move into the ledger for the error report.
            let overlap = |key: GlobalQuad, first_page: PageId, table: PagedQuadTable| {
                PagedFreezeError::QuadOverlap(Box::new(PagedQuadOverlap {
                    first_page,
                    second_page: id,
                    table,
                    subject: dictionary.term_value(key.0),
                    predicate: dictionary.term_value(key.1),
                    object: dictionary.term_value(key.2),
                    graph: key.3.map(|g| dictionary.term_value(g)),
                }))
            };
            for q in page.quads() {
                let g = q.map_ids(|id| translation.to_global(id));
                let key: GlobalQuad = (g.s, g.p, g.o, g.g);
                if let Some(first_page) = seen_primary.insert(key, id) {
                    return Err(overlap(key, first_page, PagedQuadTable::Primary));
                }
            }
            for q in page.reifier_quads() {
                let g = q.map_ids(|id| translation.to_global(id));
                let key: GlobalQuad = (g.s, g.p, g.o, g.g);
                if let Some(first_page) = seen_reifier.insert(key, id) {
                    return Err(overlap(key, first_page, PagedQuadTable::Reifier));
                }
            }
            for q in page.annotation_quads() {
                let g = q.map_ids(|id| translation.to_global(id));
                let key: GlobalQuad = (g.s, g.p, g.o, g.g);
                if let Some(first_page) = seen_annotation.insert(key, id) {
                    return Err(overlap(key, first_page, PagedQuadTable::Annotation));
                }
            }
            caps = caps.union(page_caps);
            total_quads = total_quads
                .checked_add(page_quads)
                .ok_or(PagedFreezeError::LogicalCountExhausted)?;
            pages.push(PageSlot {
                id,
                translation,
                // Sealed page is intentionally NOT kept resident: query-time access
                // re-materializes via the provider (cheap Arc::clone for the in-memory
                // provider; a counted rebuild for the demand provider — the observable
                // lazy hook).
                resident: OnceLock::new(),
                caps: page_caps,
                quad_count: page_quads,
                byte_len: materialization.byte_len,
            });
        }
        let current_generation = provider.generation();
        if current_generation != generation {
            return Err(PagedFreezeError::GenerationMismatch {
                expected: generation,
                actual: current_generation,
            });
        }
        let current_page_count = provider.page_count();
        if current_page_count != page_count {
            return Err(PagedFreezeError::PageCountMismatch {
                metadata: page_count,
                provider: current_page_count,
            });
        }
        let mut pages = pages.into_boxed_slice();
        // Derived from the FINAL, densely-numbered `pages` slice, after every page id
        // is assigned — the sole producer, per page-set, of the dataset-level graph
        // index.
        let graph_index = GraphPageIndex::derive(&pages);
        let statistics = seal_statistics(&mut pages)?;
        Ok(Self {
            statistics,
            dictionary,
            pages,
            provider,
            generation,
            caps,
            total_quads,
            graph_index,
        })
    }

    /// Reconstitute a paged dataset from PRE-BUILT parts WITHOUT materializing any page
    /// — the warm-restart / already-indexed constructor.
    ///
    /// [`from_provider`](Self::from_provider) is the eager path: it materializes every
    /// page once to fold its terms into the shared dictionary and to check G3
    /// quad-disjointness. A store that has ALREADY done that and persisted the resulting
    /// [`GlobalDictionary`] and per-page [`PagePart`]s does not need to re-scan — this
    /// constructor rebuilds the dataset from those parts and defers every page load to
    /// query time (each page's [`OnceLock`] starts empty). For a large store that is the
    /// difference between an O(all pages) reload and an O(1) one.
    ///
    /// `caps` and `total_quads` are DERIVED from the parts (the OR of the per-page
    /// capabilities and the sum of the per-page quad counts), so the reconstituted
    /// dataset answers [`capabilities`](DatasetView::capabilities) and
    /// [`len_hint`](DatasetView::len_hint) without a materialization.
    ///
    /// # Disjointness
    ///
    /// Unlike [`from_provider`](Self::from_provider), this path does NOT re-verify G3
    /// quad-disjointness — it cannot without reading the pages, which is the cost it
    /// exists to avoid. The caller warrants that `parts` came from a previously-sealed
    /// dataset (e.g. [`to_parts`](Self::to_parts)) whose pages were disjoint; the read
    /// path relies on that invariant exactly as `from_provider`'s output does.
    ///
    /// # Summary drift on a warm restart
    ///
    /// The same applies to the sealed per-page summaries, and it is the reason this
    /// constructor is where the caveat belongs. Every page this dataset actually READS
    /// is certified as it is admitted: its content is re-digested and a disagreement is
    /// refused as invalid data. But the summaries also authorize SKIPPING a page, and a
    /// skipped page is never materialized, so nothing on the read path can observe that
    /// it drifted. An under-reporting summary on a page no query touches therefore still
    /// produces a short answer under a Ready status — a completeness certificate over
    /// missing rows.
    ///
    /// A caller reconstituting parts it produced itself carries no new risk. A caller
    /// reconstituting parts it does NOT control, and that wants the guarantee to cover
    /// the pages it never reads, must call [`verify_parts`](Self::verify_parts) once:
    /// it materializes every page regardless of what a pruning decision would have done,
    /// which is the only way to reach a skipped page. Clause G10 states this split.
    ///
    /// # Errors
    ///
    /// Returns [`PagedFreezeError::PageCountMismatch`] if the metadata and provider
    /// page counts differ, or [`PagedFreezeError::GenerationMismatch`] if the
    /// provider no longer exposes the certified snapshot. No page is materialized.
    pub fn from_parts(
        dictionary: GlobalDictionary,
        provider: Arc<dyn PageProvider>,
        generation: PageGeneration,
        parts: Vec<PagePart>,
    ) -> Result<Self, PagedFreezeError> {
        let provider_page_count = provider.page_count();
        if u64::try_from(parts.len()).expect("local metadata count fits u64") != provider_page_count
        {
            return Err(PagedFreezeError::PageCountMismatch {
                metadata: u64::try_from(parts.len()).expect("local metadata count fits u64"),
                provider: provider_page_count,
            });
        }
        let provider_generation = provider.generation();
        if generation != provider_generation {
            return Err(PagedFreezeError::GenerationMismatch {
                expected: generation,
                actual: provider_generation,
            });
        }
        let mut caps = RdfStoreCapabilities::plain_rdf();
        let mut total_quads = 0_u64;
        let mut pages: Vec<PageSlot> = Vec::with_capacity(parts.len());
        for (i, part) in parts.into_iter().enumerate() {
            caps = caps.union(part.capabilities);
            total_quads = total_quads
                .checked_add(part.quad_count)
                .ok_or(PagedFreezeError::LogicalCountExhausted)?;
            pages.push(PageSlot {
                id: PageId(u64::try_from(i).expect("resident page count fits u64")),
                translation: part.translation,
                // Lazy: query-time access materializes through the provider (the whole
                // point — construction touches no page).
                resident: OnceLock::new(),
                caps: part.capabilities,
                quad_count: part.quad_count,
                byte_len: part.byte_len,
            });
        }
        let mut pages = pages.into_boxed_slice();
        // Derived from `slot.translation.summary()` alone (already carried by each
        // `PagePart`), so this reads no page — the warm-restart cost stays
        // O(page count), never O(page count × page size).
        let graph_index = GraphPageIndex::derive(&pages);
        let statistics = seal_statistics(&mut pages)?;
        Ok(Self {
            statistics,
            dictionary,
            pages,
            provider,
            generation,
            caps,
            total_quads,
            graph_index,
        })
    }

    /// Decompose this dataset into its shared [`GlobalDictionary`] and per-page
    /// [`PagePart`]s — the inverse of [`from_parts`](Self::from_parts).
    ///
    /// A pure clone of the seal-time metadata (no page is materialized): a store can
    /// persist these parts and later reload via [`from_parts`](Self::from_parts) without
    /// the eager re-scan. Pages are returned in ascending [`PageId`] order.
    #[must_use]
    pub fn to_parts(&self) -> (GlobalDictionary, PageGeneration, Vec<PagePart>) {
        let parts = self
            .pages
            .iter()
            .map(|slot| PagePart {
                translation: slot.translation.clone(),
                capabilities: slot.caps,
                quad_count: slot.quad_count,
                byte_len: slot.byte_len,
            })
            .collect();
        (self.dictionary.clone(), self.generation, parts)
    }

    /// Produce a variant retaining `keep` (each an existing [`PageId`]) as fresh dense
    /// pages `0..keep.len()`, in the given order — the page-eviction primitive.
    ///
    /// The returned dataset keeps the ORIGINAL (now possibly oversized) dictionary: a
    /// dropped page's ids are NOT reclaimed here — that is exactly what
    /// [`compact`](Self::compact) later does. This models the expected consumer's real use case:
    /// pages are evicted over time, the shared dictionary accumulates dead ids, and a
    /// periodic compaction reclaims them. The retained per-page translations are
    /// carried over verbatim (their local id spaces and the global ids they point at
    /// are untouched by dropping OTHER pages), and `caps` / `total_quads` are the
    /// honest recomputation over ONLY the retained pages.
    ///
    /// # Panics
    ///
    /// Panics if any id in `keep` is out of range (`>= page_count`).
    #[must_use]
    pub fn with_pages(&self, keep: &[PageId]) -> Self {
        // The retained pages keep the oversized dictionary; its dead ids survive until
        // `compact`. The clone is a deep copy over an identical term table, so its lazy
        // value index stays valid.
        let dictionary = self.dictionary.clone();
        let mut caps = RdfStoreCapabilities::plain_rdf();
        let mut total_quads = 0_u64;
        let mut pages: Vec<PageSlot> = Vec::with_capacity(keep.len());
        for (new_index, &original) in keep.iter().enumerate() {
            let src = usize::try_from(original.0).expect("page id fits usize");
            let slot = &self.pages[src];
            caps = caps.union(slot.caps);
            total_quads = total_quads
                .checked_add(slot.quad_count)
                .expect("a subset cannot exceed the validated logical total");
            pages.push(PageSlot {
                id: PageId(u64::try_from(new_index).expect("resident page count fits u64")),
                translation: slot.translation.clone(),
                resident: OnceLock::new(),
                caps: slot.caps,
                quad_count: slot.quad_count,
                byte_len: slot.byte_len,
            });
        }
        let indices: Vec<PageId> = keep.to_vec();
        let mut pages = pages.into_boxed_slice();
        // Each retained page's PageSummary is keyed in that page's own LOCAL TermId
        // space, which subsetting never touches, so it carries over unchanged inside
        // `slot.translation` above. The graph INDEX, however, is keyed by GLOBAL id
        // and by PageId — and page ids are renumbered densely here — so it must be
        // rebuilt from the final `pages` slice rather than carried over.
        let graph_index = GraphPageIndex::derive(&pages);
        // This existing resident factory is infallible, including its cloned
        // dictionary/maps. Sealed subset metadata cannot add a logical ID; an
        // allocation failure remains an actionable hard failure, as before.
        let statistics =
            seal_statistics(&mut pages).expect("resident subset statistics allocation");
        Self {
            statistics,
            dictionary,
            pages,
            provider: Arc::new(SubsetPageProvider::new(self.provider.clone(), indices)),
            generation: self.generation,
            caps,
            total_quads,
            graph_index,
        }
    }

    /// Drop one page, returning a variant over the remaining pages (a thin wrapper
    /// over [`with_pages`](Self::with_pages)). The surviving pages keep the oversized
    /// dictionary until [`compact`](Self::compact) reclaims the dropped page's dead
    /// ids.
    ///
    /// # Panics
    ///
    /// Panics if `drop` is out of range (`>= page_count`).
    #[must_use]
    pub fn drop_page(&self, drop: PageId) -> Self {
        assert!(
            (usize::try_from(drop.0).expect("page id fits usize")) < self.pages.len(),
            "drop_page: page {} out of range 0..{}",
            drop.0,
            self.pages.len()
        );
        let keep: Vec<PageId> = self
            .pages
            .iter()
            .map(|s| s.id)
            .filter(|&p| p != drop)
            .collect();
        self.with_pages(&keep)
    }

    /// Reclaim dead global ids and renumber the survivors DETERMINISTICALLY.
    ///
    /// Compaction is a pure function of the LIVE term-VALUE set:
    ///
    /// 1. **Mark-live** — union the retained pages' term tables into a
    ///    `BTreeSet<GlobalTermId>` (sorted, deterministic). A frozen page's term table
    ///    is closed over triple components and literal datatypes, so this union IS the
    ///    transitive set of ids the pages' quads and side tables reference.
    /// 2. **Renumber canonically** — resolve each live id to its dataset-independent
    ///    [`TermValue`], sort those VALUES in canonical order (see
    ///    [`TermValue`]'s `Ord`, which mirrors the serializer), and re-intern them in
    ///    that order into a fresh [`GlobalDictionary`]. The new id assignment therefore
    ///    depends only on the live value set — not the old numbering, ingest order, or
    ///    page order — so compacting the same live set twice yields identical ids.
    /// 3. **Rebuild translations** — pass each retained page's global side through the
    ///    old→new remap (a private [`PageTranslation`] pass); local id spaces and quad tables
    ///    are unchanged. The lazy `value_index` resets with the fresh dictionary.
    ///
    /// The result has no dead ids and a canonical global numbering, and preserves
    /// every quad's meaning (each survivor resolves to the identical `TermValue`).
    pub fn compact(&self) -> Result<Self, purrdf_lex::allocation::StorageError> {
        // 1. Mark-live: the sorted union of every retained page's global ids.
        let mut live: BTreeSet<GlobalTermId> = BTreeSet::new();
        for slot in &self.pages {
            live.extend(slot.translation.global_ids().iter().copied());
        }
        // 2. Resolve to dataset-independent values and sort them CANONICALLY, so the
        // fresh id assignment is a pure function of the live value set.
        let mut live_values: Vec<(GlobalTermId, TermValue)> = live
            .iter()
            .map(|&old| (old, self.dictionary.term_value(old)))
            .collect();
        live_values.sort_by(|(_, a), (_, b)| a.cmp(b));
        // Re-intern in canonical order into a fresh dictionary; record old→new.
        let mut dictionary = GlobalDictionary::new();
        let mut remap: FastMap<GlobalTermId, GlobalTermId> =
            FastMap::with_capacity_and_hasher(live_values.len(), FastHasher::default());
        for (old, value) in &live_values {
            // Every value here was read out of `self.dictionary`, where it passed
            // `GlobalDictionary::intern_iri` on the way in, so compaction re-interns
            // without re-parsing. See `GlobalDictionary::try_reintern_validated`.
            remap.insert(*old, dictionary.try_reintern_validated(value)?);
        }
        // 3. Rebuild each page's translation through the remap; local spaces unchanged.
        let pages: Vec<PageSlot> = self
            .pages
            .iter()
            .map(|slot| PageSlot {
                id: slot.id,
                translation: slot.translation.remap(|g| {
                    *remap
                        .get(&g)
                        .expect("every retained page global id is live and remapped")
                }),
                resident: OnceLock::new(),
                caps: slot.caps,
                quad_count: slot.quad_count,
                byte_len: slot.byte_len,
            })
            .collect();
        let mut pages = pages.into_boxed_slice();
        // Each page's PageSummary is keyed in that page's own LOCAL TermId space,
        // which compaction never touches (only the global side moves — see
        // `PageTranslation::remap`), so it carries over unchanged. The graph INDEX is
        // keyed by GLOBAL id, which compaction DOES renumber, so it must be rebuilt
        // from the completed `pages` slice rather than remapped in place.
        let graph_index = GraphPageIndex::derive(&pages);
        let statistics = seal_statistics(&mut pages).map_err(|error| match error {
            StatisticsMergeError::Storage(error) => error,
            StatisticsMergeError::Encoding(error) => panic!("sealed compacted statistics: {error}"),
        })?;
        Ok(Self {
            statistics,
            dictionary,
            pages,
            provider: self.provider.clone(),
            generation: self.generation,
            caps: self.caps,
            total_quads: self.total_quads,
            graph_index,
        })
    }

    /// The number of pages composing this dataset.
    #[must_use]
    pub fn page_count(&self) -> u64 {
        u64::try_from(self.pages.len()).expect("resident page count fits u64")
    }

    /// The shared global dictionary over all pages (read-only).
    #[must_use]
    pub fn dictionary(&self) -> &GlobalDictionary {
        &self.dictionary
    }

    /// The immutable provider snapshot certified by this paged dataset.
    #[must_use]
    pub const fn generation(&self) -> PageGeneration {
        self.generation
    }

    /// The [`PageTranslation`] of a page, by ordinal. `None` if `id` is out of range.
    /// Exposed so a test can prove one [`GlobalTermId`] maps to DISTINCT local
    /// [`TermId`]s on different pages.
    #[must_use]
    pub fn translation(&self, id: PageId) -> Option<&PageTranslation> {
        let index = usize::try_from(id.0).ok()?;
        self.pages.get(index).map(|slot| &slot.translation)
    }

    /// The dataset-level "which pages carry graph G" index (read-only). See
    /// [`GraphPageIndex`] — derived at every constructor, never persisted.
    #[must_use]
    pub(crate) fn graph_index(&self) -> &GraphPageIndex {
        &self.graph_index
    }

    /// The ascending [`PageId`]s the `admit_pattern` page-admission law admits for
    /// the global `(s, p, o, g)` pattern — the pre-execution footprint of that
    /// pattern, computed entirely from sealed `PageSummary` metadata. Materializes
    /// NOTHING.
    ///
    /// This is the prediction that pairs with [`PagedQueryEvidence::requested_pages`]:
    /// a query run over [`PagedQueryLimits::UNBOUNDED`] against the same pattern on
    /// the same snapshot requests exactly this page set (in this ascending order),
    /// because both this method and `quads_for_pattern`/`PagedQueryView::quads_for_pattern`
    /// apply the identical `admit_pattern` law to the identical candidate page set
    /// before any materialization. The admission law is SOUND but not COMPLETE: an
    /// admitted page may still yield zero matching rows once actually scanned, so
    /// this is an upper bound on rows touched, not a promise every listed page
    /// contributes a row.
    #[must_use]
    pub fn pages_for_pattern(
        &self,
        s: Option<GlobalTermId>,
        p: Option<GlobalTermId>,
        o: Option<GlobalTermId>,
        g: GraphMatch<GlobalTermId>,
    ) -> Vec<PageId> {
        let page_count = u64::try_from(self.pages.len()).expect("resident page count fits u64");
        admission::candidate_pages(self.graph_index(), page_count, g)
            .filter(|&page_id| {
                let index = usize::try_from(page_id.0).expect("page id fits usize");
                let slot = &self.pages[index];
                matches!(
                    admission::admit_pattern(&slot.translation, s, p, o, g),
                    PageAdmission::Admit(_)
                )
            })
            .collect()
    }

    /// The ascending [`PageId`]s owning at least one base-quad row in named graph
    /// `g`, computed from the dataset-level graph-to-page index alone (itself
    /// derived from sealed per-page `PageSummary` metadata). Materializes NOTHING.
    /// Equivalent to (and implemented via)
    /// `pages_for_pattern(None, None, None, GraphMatch::Named(g))`.
    #[must_use]
    pub fn pages_for_graph(&self, g: GlobalTermId) -> Vec<PageId> {
        self.pages_for_pattern(None, None, None, GraphMatch::Named(g))
    }

    /// Produce a variant retaining only the pages that KNOW named graph `g`, evicting
    /// the rest — the graph-scoped page-eviction primitive, built on
    /// [`pages_for_graph`](Self::pages_for_graph) and
    /// [`with_pages`](Self::with_pages).
    ///
    /// "Knows `g`" is deliberately wider than "holds a row in `g`", and the gap is the
    /// whole correctness argument:
    ///
    /// * *Rows in any stream.* The base quads [`pages_for_graph`](Self::pages_for_graph)
    ///   names, PLUS the RDF 1.2 reifier and annotation side tables, whose rows carry
    ///   their own graph slot and are data in their own right. A page whose only content
    ///   in `g` is a reifier or annotation row — with no base quad there at all — is
    ///   RETAINED; evicting it on the base-quad answer alone would silently drop rows.
    /// * *Declaration without rows.* A graph declared empty is a key with NO stream
    ///   postings, so the three answers above are all empty for it and retaining on
    ///   them alone would evict every page and delete the graph outright — the call
    ///   would erase exactly what it was asked to keep. When no page holds a row in
    ///   `g`, the pages that DECLARE it are retained instead. A declaring page is still
    ///   evicted when some other page holds rows in `g`, because those pages keep `g` a
    ///   key on their own and the declaration is then redundant — eviction stays as
    ///   aggressive as it can soundly be.
    ///
    /// Retention is a SUPERSET of `g`, not a projection onto it: a retained page keeps
    /// every row it holds, including its rows in OTHER graphs. What this method
    /// guarantees is the eviction direction — `retain_graph(g)` answers every read
    /// scoped to `g` exactly as the original did, **including enumeration**:
    /// `retain_graph(g).named_graphs()` contains `g` whenever the original's did, so
    /// `GRAPH ?g` still binds a graph that was declared empty, as SPARQL requires.
    /// There is deliberately no drop-shaped twin: a page carrying `g` usually carries
    /// other graphs too, so "drop the pages of `g`" would destroy unrelated rows.
    ///
    /// Materializes NOTHING: page selection reads sealed metadata only, and
    /// [`with_pages`](Self::with_pages) copies seal-time state. The result keeps the
    /// original (now possibly oversized) dictionary, exactly as
    /// [`with_pages`](Self::with_pages) does; [`compact`](Self::compact) reclaims the
    /// evicted pages' dead ids. A `g` that names no graph this dataset knows carries
    /// nothing anywhere, so the result has no pages.
    #[must_use]
    pub fn retain_graph(&self, g: GlobalTermId) -> Self {
        // `BTreeSet<PageId>`: ascending and deduplicated by construction, so the
        // retained order is the ascending `PageId` order every other page-set surface
        // egresses — no hash iteration reaches the result.
        let mut keep: BTreeSet<PageId> = self.pages_for_graph(g).into_iter().collect();
        let page_count = u64::try_from(self.pages.len()).expect("resident page count fits u64");
        for stream in [PageStream::Reifier, PageStream::Annotation] {
            keep.extend(admission::candidate_pages_for_stream(
                self.graph_index(),
                page_count,
                GraphMatch::Named(g),
                stream,
            ));
        }
        // The stream postings above answer "which pages hold rows in `g`". For a graph
        // declared EMPTY they are all empty — a declared-empty graph is a key with no
        // postings — so stopping here would evict every page and delete the graph this
        // call was asked to retain.
        //
        // Falling back only when nothing holds a row keeps both properties at once. A
        // page that merely declares `g` while some other page holds rows in it is still
        // evicted, because those row-holding pages keep `g` a key on their own: the
        // retained dataset enumerates `g` either way, so the declaration is redundant
        // and eviction stays as aggressive as it can soundly be. When NO page holds a
        // row, the declaration is the only thing `g` has, and dropping it is the
        // difference between an empty graph and no graph.
        if keep.is_empty() {
            keep.extend(self.graph_index().pages_declaring_named(g).iter().copied());
        }
        let keep: Vec<PageId> = keep.into_iter().collect();
        // Every id came from this dataset's own page list, so `with_pages`'s
        // out-of-range assertion cannot fire here.
        self.with_pages(&keep)
    }

    /// The cached, fallible per-page getter: fast-path the resident [`OnceLock`],
    /// otherwise re-materialize through the provider and cache it. Deterministic per
    /// the [`PageProvider`] contract.
    fn page(&self, id: PageId) -> Result<&Arc<RdfDataset>, PageFault> {
        let index = usize::try_from(id.0).expect("page id fits usize");
        let slot = &self.pages[index];
        if let Some(ds) = slot.resident.get() {
            return Ok(ds);
        }
        let materialization = self.provider.materialize(id)?;
        if materialization.generation != self.generation {
            return Err(PageFault::stale_generation(
                id,
                self.generation,
                materialization.generation,
            ));
        }
        if let Some(message) = slot.shape_mismatch(&materialization) {
            return Err(PageFault::invalid_data(id, message));
        }
        // UNCONDITIONAL certification, in every build profile: recompute the page's
        // O(1) summary digest from the freshly materialized content and compare it to
        // the digest sealed for this slot. The checks above compare only totals, so
        // they see just the harmless OVER-reporting direction; the digest is mixed
        // over every per-term and per-graph count the summary holds, so a page that
        // now carries MORE rows for a term or a graph than its summary claims — the
        // under-reporting drift that authorizes skipping real rows — changes it too.
        // What this reaches is exactly the pages that are READ: every page admitted is
        // certified as it is admitted. It cannot speak for a page the pruning law
        // SKIPPED, because a skipped page is never materialized and nothing here ever
        // observes it — so an under-reporting summary on a skipped page still yields a
        // short answer under a Ready status. Closing that needs the cold pass, which
        // materializes every page regardless of what a pruning decision would have
        // done; see `verify_parts` and clause G10. This is a typed fault, never an
        // assertion — the content is provider-supplied, exactly like the four checks
        // above.
        let digest = PageSummary::digest_of(&materialization.dataset)
            .map_err(|defect| PageFault::summary(id, defect))?;
        if digest != slot.translation.summary().digest() {
            return Err(PageFault::invalid_data(
                id,
                summary_drift_message(slot.translation.summary(), digest, &materialization.dataset),
            ));
        }
        // Match query admission: diagnose structural drift first, then refuse
        // remaining content changes even when every summary count is unchanged.
        // The recomputed identity commits to the sorted row digests, so this
        // refusal holds against a provider that chooses the rows it returns.
        if materialization
            .dataset
            .frozen_snapshot_identity()
            .map_err(|defect| PageFault::invalid_data(id, defect.to_string()))?
            != slot.translation.summary().snapshot_identity
        {
            return Err(PageFault::invalid_data(
                id,
                "page content identity changed after sealing",
            ));
        }
        let _ = slot.resident.set(materialization.dataset);
        Ok(slot
            .resident
            .get()
            .expect("resident cell set immediately above"))
    }

    /// Materialize EVERY page through the provider and certify each one's freshly
    /// re-derived page metadata, dictionary translation and summary against the
    /// seal. This is the cold certification pass.
    ///
    /// The pruning law never materializes a page it decides to skip, so an
    /// UNDER-reporting sealed summary (one that claims fewer rows, or rows in fewer
    /// graphs, than the page actually holds) can silently authorize skipping a page
    /// that in fact holds matching rows — the worst failure mode in this codebase,
    /// because the short answer still comes wrapped in a completeness certificate.
    /// Every page a read actually TOUCHES is already certified as it is admitted, in
    /// every build profile, by the `O(1)` sealed-digest comparison the cached per-page
    /// getter runs; what `verify_parts` adds is reach and detail. Reach,
    /// because it reads every page regardless of what any pruning decision would have
    /// done, so it also certifies the pages a query would have skipped. Detail,
    /// because it re-derives the whole summary and can therefore NAME the field that
    /// disagrees rather than only reporting that the digests do.
    ///
    /// Call this once, out of band, when a consumer reloads a persisted warm-restart
    /// index via [`from_parts`](Self::from_parts) and wants the whole reloaded index
    /// proven honest up front — rather than paying an `O(all pages)` scan on every
    /// ordinary restart. Contrast with
    /// [`from_provider`](Self::from_provider), which already certifies every page's
    /// summary AS it seals (each page is materialized once there specifically to
    /// build its summary), so a dataset built that way never needs this pass.
    ///
    /// # Errors
    ///
    /// [`PagedFreezeError::Page`] if the provider cannot materialize a page;
    /// [`PagedFreezeError::GenerationMismatch`] if a materialization reports a
    /// different generation than this dataset's certified one; or
    /// [`PagedFreezeError::SummaryDrift`], naming the first page whose metadata
    /// disagrees with its seal.
    pub fn verify_parts(&self) -> Result<(), PagedFreezeError> {
        for slot in &self.pages {
            let materialization = self.provider.materialize(slot.id)?;
            if materialization.generation != self.generation {
                return Err(PagedFreezeError::GenerationMismatch {
                    expected: self.generation,
                    actual: materialization.generation,
                });
            }
            if let Some(message) = slot.metadata_mismatch(&materialization, &self.dictionary) {
                return Err(PagedFreezeError::SummaryDrift {
                    page: slot.id,
                    message,
                });
            }
            let fresh =
                PageSummary::seal(&materialization.dataset).map_err(|error| match error {
                    PageSummaryError::Storage(error) => PagedFreezeError::Storage(error),
                    cause => PagedFreezeError::Summary {
                        page: slot.id,
                        cause,
                    },
                })?;
            let sealed = slot.translation.summary();
            if let Some(field) = sealed.first_disagreeing_field(&fresh) {
                return Err(PagedFreezeError::SummaryDrift {
                    page: slot.id,
                    message: format!(
                        "page {}: the summary sealed at construction time does not match the \
                         summary re-derived from the page's current materialized content — the \
                         fields disagree first at `{field}`, and a pruning decision trusting the \
                         sealed summary could skip or misroute rows this page actually holds",
                        slot.id.0
                    ),
                });
            }
        }
        Ok(())
    }
}

/// The diagnostic for an admission-time summary-drift refusal: always the two
/// digests, plus — when the build can afford the full re-derive — the name of the
/// first field that moved.
///
/// Both halves are shared verbatim by the two admission surfaces
/// ([`PagedDataset::page`] and [`PagedQueryView`]'s materialization validator) so the
/// same drift reads the same way whichever one catches it.
pub(crate) fn summary_drift_message(
    sealed: &PageSummary,
    observed: u64,
    page: &RdfDataset,
) -> String {
    let mut message = format!(
        "materialized content no longer matches the summary it was sealed with: the sealed \
         summary digests to {:#018x}, the materialized page to {observed:#018x}",
        sealed.digest()
    );
    if let Some(field) = disagreeing_field(sealed, page) {
        message.push_str(" (the summaries disagree first at `");
        message.push_str(field);
        message.push_str("`)");
    }
    message
}

/// Name the first summary field the materialized `page` disagrees with `sealed` on.
///
/// The gate compiles with `debug-assertions = on` at opt-level 3 (see `AGENTS.md`
/// section 4), so this richer `O(page size)` re-derive runs across the whole test and
/// conformance surface; a release build skips it and keeps the digests alone. It is a
/// DIAGNOSTIC refinement only — the refusal itself is already decided by the digest
/// comparison, which runs in every build profile, so a release build loses the field
/// name and never the check.
///
/// Gated with `cfg!`, not `#[cfg]`: the body is then type-checked in every profile,
/// so a release build cannot break on code a debug build never compiled, and the
/// constant-false branch folds away at opt-level 3 exactly as an attribute would.
fn disagreeing_field(sealed: &PageSummary, page: &RdfDataset) -> Option<&'static str> {
    if !cfg!(debug_assertions) {
        return None;
    }
    PageSummary::seal(page)
        .ok()
        .and_then(|fresh| sealed.first_disagreeing_field(&fresh))
}

impl PagedDataset {
    pub(crate) fn annotation_quads_for_range_owned<'a, R: crate::AnnotationRangeSource + 'a>(
        &'a self,
        predicate: Option<GlobalTermId>,
        object: Option<GlobalTermId>,
        graph: GraphMatch<GlobalTermId>,
        range: R,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + Send + 'a {
        let stopping = range.clone();
        admission::candidate_pages_for_stream(
            self.graph_index(),
            self.page_count(),
            graph,
            PageStream::Annotation,
        )
        .map(move |id| &self.pages[id.0 as usize])
        .take_while(move |_| {
            stopping
                .value_range()
                .workspace
                .is_none_or(|workspace| !workspace.stopped())
        })
        .filter(move |slot| {
            // The original caller retains pruning failures before publication.
            self.range_may_match(slot, PageStream::Annotation, predicate, range.value_range())
                .unwrap_or_default()
        })
        .flat_map(move |slot| {
            let page = self
                .page(slot.id)
                .expect("sealed page must re-materialize deterministically");
            page.annotation_quads()
                .map(move |row| row.map_ids(|id| slot.translation.to_global(id)))
                .filter(move |row| {
                    graph.matches(row.g)
                        && predicate.is_none_or(|id| id == row.p)
                        && object.is_none_or(|id| id == row.o)
                })
        })
    }
}

/// The identity combined from the page identities sealed with each page summary.
impl crate::ContentIdentified for PagedDataset {
    type IdentityError = std::convert::Infallible;

    fn content_identity(&self) -> Result<purrdf_hash::hex::Digest32, Self::IdentityError> {
        Ok(self.statistics.snapshot_identity)
    }
}

impl DatasetView for PagedDataset {
    type Id = GlobalTermId;
    type ReadError = std::convert::Infallible;
    type TermGuard<'a>
        = crate::TermRef<'a, Self::Id>
    where
        Self: 'a;
    type ProbePlan = ();

    fn may_scan_in_subject_order(
        &self,
        predicate: Option<GlobalTermId>,
        object: Option<GlobalTermId>,
        graph: GraphMatch<GlobalTermId>,
    ) -> bool {
        self.resident_subject_scope(predicate, object, graph)
            .is_some()
    }

    fn ordered_subject_quads(
        &self,
        stream: crate::StatisticsStream,
        first_subject: Option<GlobalTermId>,
        last_subject: Option<GlobalTermId>,
        predicate: Option<GlobalTermId>,
        object: Option<GlobalTermId>,
        graph: GraphMatch<GlobalTermId>,
    ) -> Option<impl crate::SubjectOrderedScan<GlobalTermId> + '_> {
        self.resident_subject_scope(predicate, object, graph)?.rows(
            stream,
            first_subject,
            last_subject,
        )
    }

    fn ordered_subject_upper_bound(
        &self,
        predicate: Option<GlobalTermId>,
        object: Option<GlobalTermId>,
        graph: GraphMatch<GlobalTermId>,
    ) -> Result<Option<GlobalTermId>, Self::ReadError> {
        Ok(self
            .resident_subject_scope(predicate, object, graph)
            .and_then(subject_order::Scope::upper_bound))
    }

    fn reserve_owned_workspace(
        &self,
        _: u64,
    ) -> Option<Result<crate::OwnedWorkspaceReservation<Self::ReadError>, Self::ReadError>> {
        Some(Ok(crate::NoopReservation::owned()))
    }

    fn quads(&self) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        // Stream page-by-page: each page is materialized lazily on first touch (cached
        // in its `OnceLock`) and its quads are translated to the shared id space on the
        // fly. Peak extra memory is one page's translated rows, never the whole dataset.
        self.pages.iter().flat_map(move |slot| {
            let page = self
                .page(slot.id)
                .expect("sealed page must re-materialize deterministically");
            page.quads()
                .map(move |q| q.map_ids(|id| slot.translation.to_global(id)))
        })
    }

    fn resolve(&self, id: GlobalTermId) -> Result<Self::TermGuard<'_>, Self::ReadError> {
        Ok({
            // O(1); never materializes a page.
            self.dictionary.resolve(id)
        })
    }

    fn quads_for_pattern(
        &self,
        s: Option<GlobalTermId>,
        p: Option<GlobalTermId>,
        o: Option<GlobalTermId>,
        g: GraphMatch<GlobalTermId>,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        // Narrow the candidate page set from the graph axis first (zero allocation:
        // either every page, or a graph-index posting list — both ascending), then
        // apply the full per-axis admission law to each candidate BEFORE it is
        // materialized: a `Skip` verdict yields an empty inner iterator, so `self.page`
        // — the only materialization — never runs for a skipped page (the lazy hook is
        // preserved by construction).
        let page_count = u64::try_from(self.pages.len()).expect("resident page count fits u64");
        admission::candidate_pages(self.graph_index(), page_count, g).flat_map(move |page_id| {
            let index = usize::try_from(page_id.0).expect("page id fits usize");
            let slot = &self.pages[index];
            let admitted = match admission::admit_pattern(&slot.translation, s, p, o, g) {
                PageAdmission::Skip(_) => None,
                PageAdmission::Admit(local) => Some(local),
            };
            admitted.into_iter().flat_map(move |local| {
                let page = self
                    .page(slot.id)
                    .expect("sealed page must re-materialize deterministically");
                page.quads_for_pattern_indexed(local.s, local.p, local.o, local.g)
                    .map(move |q| q.map_ids(|id| slot.translation.to_global(id)))
            })
        })
    }

    fn term_id_by_value(&self, value: &TermValue) -> Result<Option<Self::Id>, Self::ReadError> {
        Ok({
            // The dictionary is complete after the seal pass; never materializes a page.
            self.dictionary.term_id_by_value(value)
        })
    }

    fn capabilities(&self) -> RdfStoreCapabilities {
        self.caps
    }

    fn len_hint(&self) -> Option<u64> {
        Some(self.total_quads)
    }

    fn probe_plan(
        &self,
        _s_bound: bool,
        _p_bound: bool,
        _o_bound: bool,
        _g: GraphMatch<GlobalTermId>,
    ) {
    }

    fn quads_for_pattern_with_plan(
        &self,
        _plan: &(),
        s: Option<GlobalTermId>,
        p: Option<GlobalTermId>,
        o: Option<GlobalTermId>,
        g: GraphMatch<GlobalTermId>,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        // The unit plan carries nothing; forward to the pattern query.
        self.quads_for_pattern(s, p, o, g)
    }

    fn cardinality_estimate(
        &self,
        s: Option<GlobalTermId>,
        p: Option<GlobalTermId>,
        o: Option<GlobalTermId>,
        g: GraphMatch<GlobalTermId>,
    ) -> u64 {
        // The Merge-scope summation: Σ over admitted pages of
        // `admission::estimate_admitted_page`'s minimum-axis count, read from that
        // page's sealed `PageSummary` alone — NO page is materialized, here or
        // transitively. The candidate page set narrows on the graph axis exactly as
        // in `quads_for_pattern`.
        //
        // This is a pure function of `(snapshot, pattern)`: it never depends on
        // whether a page happens to be resident. A residency-dependent estimate
        // would make plan choice — and therefore the `requested_pages` evidence
        // sequence a G-clause treats as proof of what a query actually touched —
        // depend on incidental cache state rather than on the snapshot and the
        // pattern alone, so two runs of the identical query against the identical
        // snapshot could pick different plans. For a pattern with exactly one bound
        // axis the per-page contribution is EXACT (see `estimate_admitted_page`),
        // not merely an upper bound.
        let page_count = u64::try_from(self.pages.len()).expect("resident page count fits u64");
        let mut total = 0_u64;
        for page_id in admission::candidate_pages(self.graph_index(), page_count, g) {
            let index = usize::try_from(page_id.0).expect("page id fits usize");
            let slot = &self.pages[index];
            let PageAdmission::Admit(local) =
                admission::admit_pattern(&slot.translation, s, p, o, g)
            else {
                continue;
            };
            let estimate = admission::estimate_admitted_page(
                slot.translation.summary(),
                local,
                slot.quad_count,
            );
            total = total.saturating_add(estimate);
        }
        total
    }

    fn term_count(&self) -> u64 {
        u64::try_from(self.dictionary.len()).expect("bounded local count fits u64")
    }

    fn stats_fingerprint(&self) -> u64 {
        crate::hash::stats_fingerprint(
            self.total_quads,
            u64::try_from(self.dictionary.len()).expect("resident dictionary count fits u64"),
        )
    }

    fn statistics(&self) -> Option<&dyn crate::SnapshotStatistics<GlobalTermId>> {
        Some(&self.statistics.values)
    }

    fn source_summary(
        &self,
        predicate: Self::Id,
        graph: GraphMatch<Self::Id>,
        stream: crate::StatisticsStream,
    ) -> Result<Option<crate::source::SourceSummary>, Self::ReadError> {
        Ok(Some(
            self.statistics
                .values
                .source_summary(predicate, graph, stream),
        ))
    }

    fn source_statement_count(&self) -> Result<Option<u128>, Self::ReadError> {
        Ok(Some(self.statistics.values.statement_count()))
    }

    fn reifier_quads(&self) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        // Stream the reifier side table page-by-page (same lazy composition as `quads`).
        self.pages.iter().flat_map(move |slot| {
            let page = self
                .page(slot.id)
                .expect("sealed page must re-materialize deterministically");
            page.reifier_quads()
                .map(move |q| q.map_ids(|id| slot.translation.to_global(id)))
        })
    }

    fn reifier_quads_of(
        &self,
        reifier: GlobalTermId,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        // Per-page narrowing, exactly like `annotations_of_with_graph`: a page is
        // skipped BEFORE materialization unless its sealed `PageSummary` proves it
        // owns at least one REIFIER row for this term (`reifier_rows(local) > 0`) —
        // role-agnostic term-table presence (`to_local` alone) is not enough, because
        // a page can mention a term only in its base-quad table and never as a
        // reifier. A page that clears the check addresses its contiguous run in
        // `O(log n)` (`RdfDataset::reifier_quads_of`). Page order and within-page
        // frozen order are both unchanged, so this is row-for-row identical to the
        // trait default's filter over `reifier_quads`.
        self.pages.iter().flat_map(move |slot| {
            slot.translation
                .to_local(reifier)
                .filter(|&local| slot.translation.summary().reifier_rows(local) > 0)
                .into_iter()
                .flat_map(move |local_reifier| {
                    let page = self
                        .page(slot.id)
                        .expect("sealed page must re-materialize deterministically");
                    page.reifier_quads_of(local_reifier)
                        .map(move |q| q.map_ids(|id| slot.translation.to_global(id)))
                })
        })
    }

    fn annotation_quads(&self) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        // Stream the annotation side table page-by-page.
        self.pages.iter().flat_map(move |slot| {
            let page = self
                .page(slot.id)
                .expect("sealed page must re-materialize deterministically");
            page.annotation_quads()
                .map(move |q| q.map_ids(|id| slot.translation.to_global(id)))
        })
    }

    fn annotations_of_with_graph(
        &self,
        reifier: GlobalTermId,
    ) -> impl Iterator<Item = (GlobalTermId, GlobalTermId, Option<GlobalTermId>)> + '_ {
        // A page is skipped BEFORE materialization (empty inner iterator) unless its
        // sealed `PageSummary` proves it owns at least one ANNOTATION row for this
        // term (`annotation_rows(local) > 0`) — see `reifier_quads_of` above for why
        // mere `to_local` presence is not enough.
        self.pages.iter().flat_map(move |slot| {
            slot.translation
                .to_local(reifier)
                .filter(|&local| slot.translation.summary().annotation_rows(local) > 0)
                .into_iter()
                .flat_map(move |local_reifier| {
                    let page = self
                        .page(slot.id)
                        .expect("sealed page must re-materialize deterministically");
                    page.annotations_of_with_graph(local_reifier)
                        .map(move |(p, o, g)| {
                            (
                                slot.translation.to_global(p),
                                slot.translation.to_global(o),
                                g.map(|g| slot.translation.to_global(g)),
                            )
                        })
                })
        })
    }

    /// Narrows the candidate page set to the REIFIER stream's graph postings BEFORE
    /// any page is materialized — see [`DatasetView::reifier_quads_in_graph`] for the
    /// contract this satisfies (an optimization seam, not a new obligation). A page
    /// absent from `g`'s reifier posting list is proven empty for that graph and is
    /// never touched; a page that IS admitted may still hold rows in other graphs, so
    /// the per-row filter still runs after materialization.
    fn reifier_quads_in_graph(
        &self,
        g: GraphMatch<GlobalTermId>,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        // An override, not a new obligation (see the trait's doc comment): narrows the
        // candidate page set to the REIFIER stream's graph postings BEFORE any page is
        // materialized, exactly as `quads_for_pattern` narrows on the base-quad
        // postings. Soundness: a page absent from `g`'s reifier posting list has zero
        // reifier rows in that graph (per `GraphPageIndex::derive`), so it can
        // contribute nothing. A listed page may also hold reifier rows in OTHER
        // graphs, so the per-row `g.matches` filter still runs after materialization —
        // narrowing chooses pages, it does not replace the row predicate.
        let page_count = u64::try_from(self.pages.len()).expect("resident page count fits u64");
        admission::candidate_pages_for_stream(
            self.graph_index(),
            page_count,
            g,
            PageStream::Reifier,
        )
        .flat_map(move |page_id| {
            let index = usize::try_from(page_id.0).expect("page id fits usize");
            let slot = &self.pages[index];
            let page = self
                .page(slot.id)
                .expect("sealed page must re-materialize deterministically");
            page.reifier_quads()
                .map(move |q| q.map_ids(|id| slot.translation.to_global(id)))
                .filter(move |q| g.matches(q.g))
        })
    }

    /// See [`reifier_quads_in_graph`](DatasetView::reifier_quads_in_graph) above: the
    /// same page-postings narrowing, over the ANNOTATION stream instead.
    fn annotation_quads_in_graph(
        &self,
        g: GraphMatch<GlobalTermId>,
    ) -> impl Iterator<Item = QuadIds<GlobalTermId>> + '_ {
        // See `reifier_quads_in_graph` above: same narrowing, over the ANNOTATION
        // stream's graph postings instead.
        let page_count = u64::try_from(self.pages.len()).expect("resident page count fits u64");
        admission::candidate_pages_for_stream(
            self.graph_index(),
            page_count,
            g,
            PageStream::Annotation,
        )
        .flat_map(move |page_id| {
            let index = usize::try_from(page_id.0).expect("page id fits usize");
            let slot = &self.pages[index];
            let page = self
                .page(slot.id)
                .expect("sealed page must re-materialize deterministically");
            page.annotation_quads()
                .map(move |q| q.map_ids(|id| slot.translation.to_global(id)))
                .filter(move |q| g.matches(q.g))
        })
    }

    fn annotation_quads_for_range<'a>(
        &'a self,
        predicate: Option<Self::Id>,
        object: Option<Self::Id>,
        graph: GraphMatch<Self::Id>,
        range: &'a crate::AnnotationValueRange<'a>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + 'a {
        self.annotation_quads_for_range_owned(predicate, object, graph, range)
    }

    /// Every named graph any page declares, including ones a page leaves empty or
    /// names only from a reifier/annotation row — see [`DatasetView::named_graphs`]
    /// for why this membership widening over the trait default matters for `GRAPH
    /// ?g`. Materializes no page: the answer is folded from each page's sealed
    /// `PageSummary` alone, ascending by [`GlobalTermId`] intern order.
    fn named_graphs(&self) -> impl Iterator<Item = GlobalTermId> + '_ {
        // O(1) charge, no page materialized: `GraphPageIndex::keys` is already every
        // named graph any page knows about (declared-empty graphs included), ascending
        // by `GlobalTermId` and deduplicated, folded from each page's sealed
        // `PageSummary` alone.
        //
        // Order: ascending `GlobalTermId`, which is INTERN order — page-arrival order,
        // then within-page local order — not canonical `TermValue` order. The two
        // coincide only after `compact()` (clause G2). This matches what the trait
        // default already produced here (it collected the same ids into a
        // `BTreeSet<Self::Id>`), so this override changes MEMBERSHIP, not order.
        //
        // Membership is a deliberate fix, not a side effect: SPARQL 1.1 §8.3 and §18.6
        // range `GRAPH ?g` over every named graph in the active dataset, including ones
        // with no matching triples. The default derives graphs only from `quads()`, so
        // it misses a graph a page declares but leaves empty, or one named only by a
        // reifier or annotation side-table row. Each page's own
        // `RdfDataset::named_graphs()` already unions declared graphs with the graph
        // slots of quads, reifiers, and annotations; this override brings the composed
        // paged surface into line with that per-page answer, and with
        // `RdfDataset`/`CompositeDatasetView`.
        self.graph_index().keys().iter().copied()
    }

    /// Membership in [`named_graphs`](DatasetView::named_graphs): a binary search of
    /// the same ascending, deduplicated graph-index keys. Materializes no page.
    fn has_named_graph(&self, graph: GlobalTermId) -> bool {
        self.graph_index().keys().binary_search(&graph).is_ok()
    }
}
