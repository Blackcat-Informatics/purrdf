// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `purrdf-core` -- PyO3-free RDF 1.2 kernel for the PurRDF Rust workspace.
//!
//! This crate is the ring-fenced core extracted out of
//! `purrdf`: the immutable value-interned IR, the owned value model, structured
//! diagnostics, dataset capability flags, the loss ledger, and provenance. It
//! models RDF 1.2 terms directly, preserves
//! source/location context where adapters can provide it, and keeps reporting
//! structured but SARIF-free. The concrete adapters live in the sibling `purrdf`
//! crate and the PyO3 extension surface in `bindings/python`; **nothing here may
//! pull PyO3** — that is the acceptance gate.
//!
//! # `no_std` readiness
//!
//! The immutable IR ([`ir`]) is the kernel's purest layer and is **file-IO-free**
//! (no `std::fs`/`std::io`), the first prerequisite for an eventual `alloc`-only
//! `no_std` core for embedded / C-ABI consumers. Two blockers remain: the
//! interner's `std::collections::{HashMap, HashSet}` (not in `alloc`), which wants
//! `hashbrown`; and [`sink::WriterDrain`], which adapts `std::io::Write` as one
//! [`sink::ByteDrain`] implementor. The drain SEAM is `core`-only by construction,
//! so the flip needs that one adapter moved behind a `std` boundary, not the sink
//! redesigned. New IR code therefore prefers
//! `core::`/`alloc::` over `std::` where the item exists in both (e.g. `core::fmt`,
//! `alloc::sync::Arc`) so the eventual `#![no_std]` flip stays mechanical. Per the
//! purrdf plan, `no_std` is for embedded/C-ABI targets and is **not** a WASM
//! prerequisite. Common types are re-exported from [`prelude`].
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/rdf-core.html>
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg"
)]
#![doc(
    html_favicon_url = "https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg"
)]

// Blank-node label syntax shared by parser and serializer egress contracts.
pub mod blank_label;
pub mod cdt_blank;
// Which scalars an `IRIREF` writer must escape, and the emission: the lexical
// layer's one implementation, re-exported at its long-standing path.
pub use purrdf_lex::iri_escape;
pub use purrdf_lex::xml::escape as xml_escape;
// The arity-generic binding-pattern adornment lattice shared by the Datalog
// evaluator's demand keying and the SPARQL property-function access-pattern
// feasibility check.
pub mod binding_pattern;
// The generic authenticated artifact envelope: the ONE fixed-layout, fully
// self-verifying byte container every prepared-product codec instantiates, so
// the pack container's admission discipline is proven once rather than
// transcribed per codec.
pub mod artifact;
pub mod bundle;
// Narrow purrdf backend traits (P2d): term interning, parser ingress,
// SPARQL execution, and serializer egress. PyO3-free — pure
// contract only; concrete adapters live in `purrdf`.
pub mod backend;
// Fixed-width little-endian integers at an offset of a byte buffer, read and
// written bounds-checked: the one accessor set every binary container uses.
pub mod bytes;
// RDF Collection (rdf:first/rest/nil) and Container (rdf:Seq/Bag/Alt) traversal:
// the malformed-list taxonomy and standard-`rdf:` const set backing the
// `DatasetView` walker methods.
pub mod collections;
pub mod content_alias;
pub mod content_id;
pub mod content_prefix;
pub mod content_store;
pub use purrdf_lex::visual_fingerprint;
// The cover law: verbatim byte spans back into the document they cover,
// byte for byte -- the decode half of every ordered codec (the Markdown
// slicer first among them), kept in the kernel so two formats cannot
// drift apart on it.
pub mod cover;
// The static, allocation-free read view over an RDF dataset:
// `DatasetView` + `GraphMatch`. PyO3-free — pure kernel.
pub mod dataset_cursor;
pub mod dataset_view;
pub use dataset_cursor::{CursorDatasetView, CursorReads};
pub mod describe;
/// Structured diagnostics: severity, source/GTS locations, conversion losses,
/// and the [`RdfDiagnostic`] record callers translate to their reporting layer.
pub mod diagnostic;
pub mod evidence;
pub mod query_scope;
pub mod source;
pub mod statistics;
// The binary64 distance arithmetics every ranked-retrieval surface computes with: the
// sealed `Arithmetic` contract, the fixed-lane `Exact` law, the target-dependent
// reassociated law, their batch kernels and once-per-scan dispatch, and the
// float-environment precondition. Outside `ir` on purpose: dispatch needs `std`'s CPU
// detection and `unsafe` calls into `#[target_feature]` compilations, neither of which
// belongs in the `no_std`-ready IR.
pub mod distance;
// Native FnO (W3C Function Ontology) typed catalog model + serializer.
// PyO3-free; the `purrdf-slice` FnO emitter builds a `FnoCatalog` from the slice
// framework and serializes it here, replacing rdflib `emit_fno`/`_emit_fnom`.
pub mod fno;
// The one galloping search for the end of a run in sorted data.
pub mod gallop;
// The workspace's ONE strongly-connected-components implementation (iterative
// Tarjan over an index adjacency list). `pub` because its consumers are other
// crates — the `purrdf-slice` link-unit linker and the `purrdf-shex` structural
// cycle checks — not `purrdf-core` internals. Dependency-free and wasm-clean.
pub mod graph;
// The canonical labelling of the blank nodes of a set of typed lines,
// `(nested-refinement-labelling, 1)`: typed lines in, a typed canonical map,
// canonical line sequence with its digest, and structural record out.
pub mod canonical_labelling;
// The extended overlay and flat presentations reproduce identities recorded
// under the version 3 profile.
pub mod rdfc12;
pub use ir::canon::attestation::{
    AttestationAlgorithm, AttestationError, CanonicalAttestation, DocumentHash, Rdfc10Refusal,
    canonical_rdfc10,
};
// The one execution-governance vocabulary: stop causes, governed resource
// dimensions, tripped-governor reports, and evidence. Named by the demand-paging
// tier and the compute tier alike, so there is no parallel taxonomy. Clock-free,
// allocation-free, wasm-clean.
pub mod governor;
// The workspace's single fixed-key hashing policy (purrdf-hash's FixedHasher): FastHasher and the
// FastMap/FastSet/IdSet lookup-table aliases (determinism comes from id-sorting,
// never hash order).
pub mod hash;
// The one graph-role classifier: which nodes declare an OWL 2 ontology header, a SHACL
// shapes graph or a SHACL data graph. The import rule and SHACL-SPARQL's implicit prefixes
// both select from it.
pub mod graph_roles;
// `owl:imports`: the one rule for when a graph's imports closure is in hand, and the one
// merge that folds a resolved closure into a dataset. Shared by entailment and SHACL, which
// do not depend on each other; it reads nothing but the IR it sits beside.
pub mod imports;
// The immutable, value-interned RDF 1.2 dataset IR (C1).
pub mod ir;
/// Strict, caller-declared comparison of time and digest literals.
pub mod literal_comparison;
// Generic provenance sidecar for the immutable RDF 1.2 dataset:
// UnitId/ArtifactId/OriginSetId newtypes, interners, AssertionOccurrence,
// DatasetProvenance, and the provenance gate. No PurRDF-specific concepts here.
/// Structured non-triple material ([`RdfLookaside`]) that travels with an RDF
/// store: typed sidecar resources, metadata entries, segment/blob records,
/// suppressions, opaque nodes, and signature records.
pub mod lookaside;
pub mod provenance;
// The machine-readable RDF↔GTS loss ledger and its drift-gated matrix (C0).
pub mod loss;
/// The owned RDF 1.2 value model: terms, literals (including base-direction
/// literals), triples, quads, reifiers, and statement annotations.
pub mod model;
// The one named-graph refusal vocabulary the CLI, Python and wasm hosts share when a
// graph-carrying result meets a single-graph RDF syntax.
pub mod named_graph;
// CSV and TSV on the W3C CSVW dialect model.
pub mod csv;
/// Inline owning or immutable borrowed storage without a cloning contract.
pub mod ownership;
pub mod sink;
// Shared small-vector primitives (SmallVec / IdVec) for hot, short-lived id rows.
pub mod small;
// Native SSSOM (Simple Standard for Sharing Ontology Mappings) TSV codec +
// validator + RDF serializer. PyO3-free; replaces the `sssom` PyPI
// package's parse+validate behaviour for the PurRDF mapping artifacts.
pub mod sssom;
/// Dataset/import capability flags ([`RdfStoreCapabilities`]).
pub mod store;
pub mod term_writer;
pub mod turtle;
// The canonical, review-friendly Turtle RENDERER over the IR — the kernel half
// of the on-disk normalizer (the text parser stays in `purrdf`).
// The wasm-clean canonical-Turtle authority for the correspondence EDOAL lowering.
pub mod turtle_render;
// XSD/XPath regular-expression dialect translation shared by `sh:pattern`
// (SHACL), SPARQL `REGEX`/`REPLACE`, and ShEx `PATTERN`:
// `xsd_regex::compile` translates the `regExp` grammar of XML Schema Part 2
// Appendix G into the syntax of `purrdf-regex`. `pub` because its consumers
// (`purrdf-shapes`, `purrdf-sparql-eval`, `purrdf-shex`) are other crates,
// not `purrdf-core` internals.
pub mod xsd_regex;

mod annotation_range;
pub use annotation_range::{
    AnnotationRangeSource, AnnotationRangeWorkspace, AnnotationValueBound, AnnotationValueRange,
};

pub use backend::{
    DatasetHandle, RdfParseRequest, RdfParserBackend, RdfSerializeRequest, RdfSerializer,
    SerializeGraph, SolutionRow, SparqlEngine, SparqlRequest, SparqlResult, TermFactory,
};
pub use bundle::{
    ArtifactIndex, ArtifactRecord, BundleError, RdfBundle, SegmentUnitMap, UnitCatalog,
    UnitMetadata,
};
pub use collections::{
    ListCellUse, ListError, ListErrorKind, ListFault, ListVocab, RdfListError, RdfListWalk,
    SoleObject, build_rdf_list, convertible_list_cells, walk_rdf_list,
};
pub use content_id::{Blake3ContentId, ContentIdScheme};
pub use content_store::{Bytes, ContentDigest, ContentHasher, ContentStore, ContentStoreError};
pub use dataset_view::{
    AccessCost, ContentIdentified, DatasetMut, DatasetView, DrainCheckpoint, DrainFailure,
    FallibleDatasetView, GraphMatch, GraphMatchValue, GraphSelector, NoopReservation,
    OwnedWorkspaceReservation, ProbePattern, ReadResidency, ResolvedQuad, StatementIndexSupport,
    SubjectOrderedScan, TermGuard, TermLookupError, ViewOperationStatus, ViewTermId,
    WorkspaceReservation, checkpointed_drain,
};
pub use describe::{Describer, describe};
pub use diagnostic::{
    DiagnosticParameter, DiagnosticPresentation, DiagnosticPresentationError, DiagnosticValue,
    RdfDiagnostic, RdfLocation, RdfSeverity,
};
pub use fno::{
    FnBlank, FnFunction, FnImpl, FnMapping, FnOutput, FnParam, FnParamMapping, FnReturnMapping,
    FnoAdmissionError, FnoAdmissionReason, FnoCatalog, FnoCatalogInput, FnoConstructionFailure,
    FnoConstructorRefusal, FnoFieldKind, FnoReadError, FnoReadFailure, FnoReadSourceError,
    FnoRejectedCatalog, FnoStructureKind, to_ntriples as fno_to_ntriples, to_quads as fno_to_quads,
};
pub use governor::{
    EvidenceLease, ExpressionErrorEvidence, GovernorEvidence, ResourceDimension, ResourceVector,
    SilencedEvidence, SilencedEvidenceBuilder, SilencedInvocation, SilencedKind, SilencedTarget,
    StopCause, StopSignal, TrippedGovernor,
};
pub use hash::{FastHasher, FastMap, FastSet, IdSet};
#[cfg(not(target_arch = "wasm32"))]
pub use ir::SegmentedFileProvider;
/// Deterministic embedding companions bound to exact PurRDF packs.
pub use ir::embedding;
pub use ir::embedding::*;
pub use ir::segmented::{
    SegmentedBuildLimits, SegmentedBuilder, SegmentedBytes, SegmentedError, SegmentedEvidence,
    SegmentedExportError, SegmentedHandle, SegmentedImage, SegmentedLayer, SegmentedLayerMetadata,
    SegmentedProvider, SegmentedReadLimits, SegmentedReceipt, SegmentedReceiptAuthority,
    SegmentedRequest, SegmentedReservation, SegmentedResidentHead, SegmentedSession,
    SegmentedSnapshot, SegmentedStack, SegmentedStackQuery, SegmentedStackSnapshot,
    SegmentedStackSource, SegmentedStackTerm, SegmentedStackTermGuard, SegmentedTermGuard,
};
pub use ir::{
    BlankScope, BudgetExceeded, BundleDigestWork, CANON_CORPUS_POLICY, CANON_LABELLING_NAME,
    CANON_LABELLING_VERSION, CANON_PRESENTATION_LINES_ID, CANON_PRESENTATION_LINES_VERSION,
    CanonError, CanonScopeName, CanonicalPagedError, CanonicalRelabeling, Canonicalized,
    CountingDemandProvider, DatasetDiff, DatasetSink, DatasetStateDigest, DatasetStateError,
    DeltaDatasetView, DeltaViewId, FrozenDatasetSource, GENID_WELL_KNOWN_PATH, GlobalDictionary,
    GlobalTermId, GraphExistenceMode, GraphLayer, GtsBundle, HandleEntry, HandleKey,
    InMemoryPageProvider, MutableDataset, NativeBuildError, Nested, NonIriPredicate,
    OwnedTermFoldError, PIPELINE_ROOT_DOMAIN, PageDataError, PageDrift, PageFault, PageFaultKind,
    PageGeneration, PageId, PageMaterialization, PagePart, PageProvider, PageReadCause,
    PageSummaryError, PageSummaryField, PageTranslation, PagedDataset, PagedFreezeError,
    PagedQuadOverlap, PagedQuadTable, PagedQueryError, PagedQueryEvidence, PagedQueryLimits,
    PagedQueryView, PagedStack, PagedStackError, PagedStackEvidence, PagedStackQueryView,
    PagedStackSnapshot, PagedStackSnapshotError, PartsCodecError, PipelineBundle,
    PipelineBundleError, PipelineViewBundle, QuadHandle, QuadIds, QuadPatternCursor, QuadProbePlan,
    QuadRef, QuadValues, QueryIndexAllocationError, RdfDataset, RdfDatasetBuilder,
    RdfDatasetVisitor, RdfEnvelope, RecordKind, RecordValues, ShallowTermKey, SkolemError,
    StackPageOrigin, StackSource, SubsetPageProvider, TermBox, TermId, TermPosition, TermRef,
    TermValue, TermVisit, TripleDataset, TripleDatasetBuilder, TripleIds, TripleOrder, TripleRead,
    TripleReadError, TripleReifierRow, TripleReservation, TripleRows, TripleStorageLayout,
    ValidatedRdfDatasetBuilder, ViewCanonError, blank_count_view, canonical_paged_seal,
    canonical_relabel, canonical_relabel_view, canonical_relabel_with_mapping, check_admissible,
    check_admissible_checked_view, check_admissible_view, dataset_diff, datasets_isomorphic,
    deskolemize, flat_default_graph_quads_view, fold_term, skolemize, try_blank_count_view,
    try_canonical_digest_checked_view, try_canonical_digest_view, try_canonicalize,
    try_canonicalize_checked_graph_view, try_canonicalize_checked_view,
    try_canonicalize_digest_view, try_canonicalize_graph_view, try_canonicalize_view,
    try_fold_nested, try_graph_digest_view, visit_nested,
};
pub use ir::{
    DatasetMaterializationError, PackBuilder, PackCheckpoint, PackDigest, PackError, PackId,
    PackView, VerifiedPack, dataset_from_view, pack_digest, restore_pack, verify_pack,
    verify_pack_bytes,
};
pub use lookaside::{
    RdfBlobOrigin, RdfBlobRecord, RdfLookaside, RdfLookasideKind, RdfLookasideResource,
    RdfMetadataEntry, RdfMetadataValue, RdfOpaqueNodeRecord, RdfSegmentRecord, RdfSignatureRecord,
    RdfSuppressionRecord,
};
pub use loss::{
    LossCompletenessError, LossDetail, LossEntry, LossGraphName, LossLedger, LossPathStep,
    LossPointerError, LossSite, LossSoundnessError, LossSubject, LossTerm, LossValue,
    PROJECTION_CODECS, RESEARCH_OBJECT_CODECS, SCHEMA_IMPORT_CODECS, assert_ledger_complete,
    assert_ledger_sound, check_ledger_complete, check_ledger_sound, gts_to_rdf_loss_ledger,
    loss_matrix_json, lpg_to_rdf_loss_ledger, okf_to_rdf_loss_ledger, pair_loss_ledger,
    profile_for, rdf_gts_loss_matrix_json, rdf_to_csvw_terms_loss_ledger, rdf_to_gts_loss_ledger,
    rdf_to_lpg_loss_ledger, rdf_to_obo_graphs_loss_ledger, rdf_to_okf_loss_ledger,
    rdf_to_research_object_loss_ledger, rdf_to_skos_loss_ledger, registered_pairs,
    research_object_to_rdf_loss_ledger, schema_to_shacl_loss_ledger,
};
pub use model::{
    LiteralComponentError, RdfAnnotation, RdfLiteral, RdfQuad, RdfReifier, RdfTerm, RdfTermKind,
    RdfTextDirection, RdfTriple,
};
pub use named_graph::{NAMED_GRAPH_SAMPLE_LIMIT, distinct_graph_names, named_graph_refusal};
pub use provenance::{
    ArtifactId, ArtifactInterner, AssertionOccurrence, Attribution, AttributionRole,
    DatasetProvenance, OriginKind, OriginSetId, OriginSetInterner, ProvenanceError, UnitId,
    UnitInterner, check_provenance,
};
/// The BCP 47 language-tag grammar and the RDF 1.2 identity fold of a tag
/// ([`langtag::identity_fold`]), re-exported so every crate above the kernel
/// folds and judges tags by the one law the kernel interns under.
pub use purrdf_iri::langtag;
/// The exact Turtle/SPARQL terminal character classes (`WS`, `PN_CHARS_BASE`,
/// `PN_CHARS_U`, `PN_CHARS`, `VARNAME`), re-exported from [`purrdf_iri`].
///
/// Same argument as the IRI law above, applied to syntax rather than identity:
/// a scanner's character classes decide token BOUNDARIES, so every scanner in
/// the workspace has to ask the same question of the same transcription or the
/// scanners disagree with each other about where a token ends. Reaching the
/// classes through this kernel keeps that one transcription reachable from the
/// crate every codec already depends on, without a second dependency edge.
/// [`blank_label`] deliberately keeps its own independent transcription of the
/// same productions as the EGRESS contract, and the two are checked against
/// each other.
pub use purrdf_iri::terminals;
/// The W3C vocabulary terms every crate above the kernel names, one module per
/// namespace, re-exported so a crate that reaches the kernel reaches the one
/// spelling of each term without a second dependency edge.
pub use purrdf_iri::vocab;
/// The IRI law this kernel interns under, and the typed failure its mutation
/// surfaces return.
///
/// [`IriError`] is re-exported because [`DatasetMut::insert`] is fallible with it: a
/// public trait whose error type callers cannot name without taking their own
/// dependency on `purrdf-iri` would be unusable. `IriError::diagnostic_code` is the
/// workspace's single owner of the stable IRI diagnostic strings.
///
/// [`parse_iri`], [`Iri`] and [`BaseIri`] ride along for the mirror reason: a
/// producer that mints IRIs for this kernel has to be able to refuse, up front,
/// exactly what the kernel would refuse at intern time, and it can only do that by
/// asking the same question of the same law. Reaching that law through the kernel
/// keeps it one law rather than one per producer — `parse_iri` is
/// [`purrdf_iri::parse`] under a name that stays unambiguous in this crate's flat
/// root.
pub use purrdf_iri::{
    BaseIri, Iri, IriError, IriReadError, parse as parse_iri,
    parse_with_memory as parse_iri_with_memory,
};
/// The XSD datatype and constraining-facet IRIs, re-exported for the same reason
/// as [`vocab`].
pub use purrdf_xsd::datatype;
pub use small::{IdVec, SmallVec};
pub use sssom::{
    SSSOM_DEFAULT_VALIDATION_TYPES, SssomColumnLayout, SssomColumnLayoutError, SssomCommentError,
    SssomCommentKind, SssomCommentPlacement, SssomDiagnostic, SssomMapping, SssomMappingSet,
    SssomMeta, SssomSetComment,
};
pub use statistics::{
    PredicateStatistics, SnapshotStatistics, StatisticCount, StatisticsAccuracy,
    StatisticsOwnerToken, StatisticsPosition, StatisticsStream,
};
pub use store::RdfStoreCapabilities;
pub use term_writer::{write_term_value, write_term_value_with_memory};
pub use turtle::{
    display_term, emit_annotation, emit_quad, emit_reifier, emit_resource, emit_term, rule_iri,
    write_dataset_annotation, write_dataset_annotation_nquad, write_dataset_nquad,
    write_dataset_quad, write_dataset_reifier, write_dataset_reifier_nquad, write_dataset_term,
};
pub use turtle_render::render as render_canonical_turtle;

/// The common purrdf-core surface, for `use purrdf_core::prelude::*;`.
///
/// Pulls in the owned value model, the immutable IR + builder, term identity,
/// capability flags, and the diagnostic type — the set a typical consumer reaches
/// for first.
pub mod prelude {
    pub use crate::backend::{
        DatasetHandle, RdfParseRequest, RdfParserBackend, RdfSerializeRequest, RdfSerializer,
        SerializeGraph, SolutionRow, SparqlEngine, SparqlRequest, SparqlResult, TermFactory,
    };
    pub use crate::dataset_view::{ContentIdentified, DatasetView, GraphMatch, TermLookupError};
    pub use crate::diagnostic::{RdfDiagnostic, RdfLocation, RdfSeverity};
    pub use crate::ir::{
        QuadIds, QuadPatternCursor, QuadRef, RdfDataset, RdfDatasetBuilder, TermId, TermRef,
        TermValue,
    };
    pub use crate::model::{
        RdfAnnotation, RdfLiteral, RdfQuad, RdfReifier, RdfTerm, RdfTermKind, RdfTextDirection,
        RdfTriple,
    };
    pub use crate::store::RdfStoreCapabilities;
}

pub use ir::{
    CompositeDatasetView, CompositeSource, CompositeViewId, GraphPlacement, OwnerKey,
    OwnerMutability, RetainedCharge, RetentionGuard, RetentionLedger, RetentionSnapshot,
    ScopeBinding, UnionDatasetView, UnionError, UnionSource, UnionSourceEvidence, UnionTermGuard,
    UnionTermId, ViewAccountingReport, ViewLimits, ViewStats, ViewWork,
};

#[doc(hidden)]
pub mod purremb_fixture;
#[doc(hidden)]
pub mod term_fixture;
#[doc(hidden)]
pub mod view_fixture;

pub use ir::canon::{
    CanonFamily, CanonOutput, CanonPhase, CanonRequest, CanonSelection, CanonicalizationControl,
    PreparedCanon, PreparedCanonError, PreparedRefusal, SearchConfiguration, SearchEvent,
    SearchPolicy, SearchPosition, SearchReceipt, SearchRefusal, SearchWork, prepare_canon_view,
    try_blake3_prepared_view, try_canonicalize_prepared_view, try_digest_prepared_view,
    try_lines_digest_prepared_view,
};
