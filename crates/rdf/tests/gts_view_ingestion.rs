// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! One-path GTS ingestion: the view surface and the flat carrier surface are the
//! SAME ingestion, so they must produce the same bytes.
//!
//! `SnapshotBuilder::add_dataset_scoped` is now a delegation through
//! `add_view_scoped` over the frozen carrier's own `DatasetView` impl. That
//! collapses two definitions of "ingest a dataset" into one, and this suite is
//! what holds the collapse honest:
//!
//! * **Golden parity.** One trap fixture — implicit `xsd:string`, `@en`, an
//!   `ar`/`rtl` directional literal, two sources spelling the same blank label
//!   under different ingest scopes, a reifier with annotations, a graph declared
//!   and left empty, a graph declaration-only in one source and quad-bearing in
//!   another, and default-graph relocation — ingested three ways (flat carrier,
//!   a composite view over the same content, a delta view over the same content)
//!   must mint one `snapshot_content_id` and one term table.
//! * **Refusals, each with its neighbouring valid twin.** The two operational
//!   checkpoints, the plain-slot guard, the blank wire-value injectivity guard
//!   and the terminal poison flag are all refusals, and a refusal that also
//!   rejects valid input is the mirror of a silent drop. What is NOT a refusal is
//!   also pinned: a capability claim is not runtime-checkable, so an
//!   enumerable-but-empty statement layer is admitted rather than rejected.
//! * **Atomicity.** A refusal rolls its own ingestion back, so the infallible
//!   `snapshot_payload`/`snapshot_content_id` accessors never describe a
//!   truncated interior — while publication still refuses.
//! * **Accounting.** The report names the declaration-only graphs that were
//!   deliberately NOT interned, and its scratch figure is non-zero and monotone.
//! * **The keystone.** All of it assembled at once: a `PipelineViewBundle` over a
//!   largish shared base, grown by a named-graph accumulation, joined by a delta
//!   carrier and pinned to a typed handle, is ingested and emitted THROUGH its
//!   composed view — freezing nothing, and shipping the bytes the materialized
//!   flat path ships.

use purrdf_testkit::error_capture::Capture;
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};
use thin_rust_error::{ErrorValue, StructuredError};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn inspect(error: &dyn StructuredError) -> Capture<'_> {
    let buffer = Vec::with_capacity(128);
    let window = CurrentThreadWindow::open();
    let fields = Capture::read_with_buffer(error, buffer);
    let measured = window.close();
    assert_eq!(measured.allocations, 0, "{measured:?}");
    fields
}

use purrdf_core::TermBox;
use purrdf_core::term_fixture::{ProbeFault, RowBudget};
use std::collections::BTreeMap;
use std::sync::Arc;

use purrdf_rdf::dataset_view::ViewOperationStatus;
use purrdf_rdf::gts_compose::{
    DEFAULT_RSYNCABLE_THRESHOLD, GtsEmitError, GtsIngestError, IngestCheckpoint, MediumPlan,
    OffendingTerm, RDF_REIFIES, SnapshotBuilder, emit_gts,
};
// The keystone shape itself lives in the library, so this suite and
// `benches/gts_ingest.rs` measure ONE fixture rather than two drifting copies.
use purrdf_rdf::gts_fixtures::{
    KEY_DECLARED, KEY_G1, KEY_G2, KEY_G3, KEYSTONE_GROUPS, SELECTED, emitted, keystone_base,
    keystone_contribution, keystone_delta, keystone_loadout,
};
use purrdf_rdf::{
    BlankScope, DatasetMut, DatasetView, DeltaDatasetView, FallibleDatasetView, GraphMatch,
    MutableDataset, PipelineViewBundle, QuadIds, QuadValues, RdfDataset, RdfDatasetBuilder,
    RdfLiteral, RdfStoreCapabilities, RdfTextDirection, RetentionLedger, SerializeGraph, TermId,
    TermRef, TermValue, ViewLimits, import_gts_events, parse_dataset, serialize_dataset,
};

#[path = "support/blank_identity.rs"]
mod blank_identity;
use blank_identity::composite_over;

/// Declared in source A and left empty; declared AND filled in source B.
const SHARED: &str = "https://example.org/shared";
/// Declared in source A and left empty everywhere.
const EMPTY_A: &str = "https://example.org/empty-a";

// ---------------------------------------------------------------------------
// The trap fixture
// ---------------------------------------------------------------------------

/// Re-freeze a parsed dataset with `declare` added as DECLARATION-ONLY named
/// graphs. TriG has no syntax for an empty graph, so the declaration is made on
/// the builder — which is also where a real declaration-tracking backend makes
/// it. Both fixtures go through this, so both carry their blanks at the same
/// merge scope and the ingest scope is the only thing keeping them apart.
fn with_declarations(parsed: &RdfDataset, declare: &[&str]) -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    builder.push_dataset(parsed).unwrap();
    for iri in declare {
        let graph = builder.intern_iri(iri).unwrap();
        builder.declare_named_graph(graph).unwrap();
    }
    builder.freeze().expect("the declared dataset freezes")
}

/// The snapshot wire value an ingest `scope` gives this dataset's blank node.
fn blank_wire(dataset: &RdfDataset, scope: &str) -> String {
    let label = dataset
        .quads()
        .flat_map(|q| [q.s, q.o])
        .find_map(|id| match dataset.resolve(id) {
            TermRef::Blank {
                label,
                scope: blank_scope,
            } => Some(blank_scope.qualify_label(label).into_owned()),
            _ => None,
        })
        .expect("the fixture holds a blank node");
    format!("{scope}-{label}")
}

/// Source A: every literal shape, a blank node, a reifier with two annotations
/// across two graphs, and two declaration-only graphs.
fn source_a() -> Arc<RdfDataset> {
    let parsed = parse_dataset(
        format!(
            r#"
            {{
                <https://example.org/s> <https://example.org/bare> "bare" ;
                    <https://example.org/typed>
                        "x"^^<http://www.w3.org/2001/XMLSchema#string> ;
                    <https://example.org/tagged> "cat"@en ;
                    <https://example.org/dir> "مرحبا"@ar--rtl .
                _:b0 <https://example.org/mentions> <https://example.org/s> .
                <https://example.org/claim> <{RDF_REIFIES}>
                        <<( <https://example.org/s> <https://example.org/bare> "bare" )>> ;
                    <https://example.org/accordingTo> <https://example.org/who> .
            }}
            GRAPH <https://example.org/named-a> {{
                _:b0 <https://example.org/in> <https://example.org/g> .
                <https://example.org/c2> <{RDF_REIFIES}>
                        <<( _:b0 <https://example.org/in> <https://example.org/g> )>> ;
                    <https://example.org/confidence>
                        "0.9"^^<http://www.w3.org/2001/XMLSchema#decimal> .
            }}
            "#
        )
        .as_bytes(),
        "application/trig",
        None,
    )
    .expect("source A parses");
    with_declarations(&parsed, &[EMPTY_A, SHARED])
}

/// Source B: the SAME local blank label `_:b0` (a different node), plus content
/// for the graph source A only declared.
fn source_b() -> Arc<RdfDataset> {
    let parsed = parse_dataset(
        format!(
            r"
            GRAPH <{SHARED}> {{ <https://example.org/t> <https://example.org/p>
                <https://example.org/q> . }}
            {{ _:b0 <https://example.org/from> <https://example.org/b> . }}
            "
        )
        .as_bytes(),
        "application/trig",
        None,
    )
    .expect("source B parses");
    with_declarations(&parsed, &[])
}

/// A delta view over `dataset` with an EMPTY delta: the same RDF surface,
/// reached through the mutable branch's snapshot publication instead.
fn delta_over(dataset: &Arc<RdfDataset>) -> DeltaDatasetView {
    MutableDataset::new(Arc::clone(dataset))
        .snapshot_view()
        .expect("an empty delta publishes")
}

/// The two-source trap fixture ingested through the FLAT carrier surface, each
/// source under its own ingest scope and with the default graph relocated.
fn flat_builder() -> SnapshotBuilder {
    let mut builder = SnapshotBuilder::new();
    builder
        .add_dataset_scoped(&source_a(), Some(SELECTED), Some("a"))
        .expect("flat source A ingests");
    builder
        .add_dataset_scoped(&source_b(), Some(SELECTED), Some("b"))
        .expect("flat source B ingests");
    builder
}

// ---------------------------------------------------------------------------
// Golden parity
// ---------------------------------------------------------------------------

#[test]
fn the_view_surface_and_the_flat_surface_mint_one_snapshot() {
    let flat = flat_builder();

    let (a, b) = (source_a(), source_b());
    let mut composite = SnapshotBuilder::new();
    let _ = composite
        .add_view_scoped(&composite_over(&a), Some(SELECTED), Some("a"))
        .expect("composite source A ingests");
    let _ = composite
        .add_view_scoped(&composite_over(&b), Some(SELECTED), Some("b"))
        .expect("composite source B ingests");

    let mut delta = SnapshotBuilder::new();
    let _ = delta
        .add_view_scoped(&delta_over(&a), Some(SELECTED), Some("a"))
        .expect("delta source A ingests");
    let _ = delta
        .add_view_scoped(&delta_over(&b), Some(SELECTED), Some("b"))
        .expect("delta source B ingests");

    // NON-VACUITY: the fixture really does carry every trap.
    let payload = flat.snapshot_payload();
    let rendered = format!("{payload:?}");
    let traps = [
        "cat".to_owned(),
        "مرحبا".to_owned(),
        "rtl".to_owned(),
        "bare".to_owned(),
        blank_wire(&a, "a"),
        blank_wire(&b, "b"),
    ];
    for trap in &traps {
        assert!(rendered.contains(trap), "fixture lost {trap:?}: {rendered}");
    }
    assert_ne!(
        blank_wire(&a, "a"),
        blank_wire(&b, "b"),
        "the two sources' equal local labels must stay two wire values"
    );
    assert!(
        !rendered.contains(EMPTY_A),
        "a declaration-only graph must never reach the term table: {rendered}"
    );

    assert_eq!(
        flat.snapshot_content_id(),
        composite.snapshot_content_id(),
        "the composite view path must mint the flat path's snapshot"
    );
    assert_eq!(
        flat.snapshot_content_id(),
        delta.snapshot_content_id(),
        "the delta view path must mint the flat path's snapshot"
    );
    // Not just the digest: the whole payload, term table included.
    assert_eq!(flat.snapshot_payload(), composite.snapshot_payload());
    assert_eq!(flat.snapshot_payload(), delta.snapshot_payload());

    // …and the emitted container bytes, which is what actually ships.
    let bytes = |builder: &SnapshotBuilder| {
        emit_gts(
            builder,
            "dist",
            Some(vec!["identity".to_owned()]),
            Vec::new(),
            Vec::new(),
            None,
            None,
            None,
            DEFAULT_RSYNCABLE_THRESHOLD,
            &MediumPlan::undicted(None),
        )
        .expect("the fixture emits")
    };
    assert_eq!(bytes(&flat), bytes(&composite));
    assert_eq!(bytes(&flat), bytes(&delta));
}

#[test]
fn the_dropped_datatype_iris_are_not_interned_by_either_surface() {
    // `TermRef::Literal` ALWAYS carries a datatype id, while the flat path stores
    // a language-tagged literal with NO datatype and folds `xsd:string` away. If
    // the view path interned the datatype IRIs it drops, the term table would
    // gain `xsd:string`, `rdf:langString` and `rdf:dirLangString` rows and every
    // emitted bundle's bytes would move.
    let source = parse_dataset(
        concat!(
            "<https://example.org/s> <https://example.org/a> \"bare\" .\n",
            "<https://example.org/s> <https://example.org/b> ",
            "\"x\"^^<http://www.w3.org/2001/XMLSchema#string> .\n",
            "<https://example.org/s> <https://example.org/c> \"cat\"@en .\n",
            "<https://example.org/s> <https://example.org/d> \"مرحبا\"@ar--rtl .\n",
        )
        .as_bytes(),
        "application/n-triples",
        None,
    )
    .expect("literal spread parses");

    let mut view = SnapshotBuilder::new();
    let report = view
        .add_view(&composite_over(&source))
        .expect("the literal spread ingests");
    let rendered = format!("{:?}", view.snapshot_payload());
    for dropped in [
        "http://www.w3.org/2001/XMLSchema#string",
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#langString",
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#dirLangString",
        "dirLangString",
    ] {
        assert!(
            !rendered.contains(dropped),
            "the view path interned the dropped datatype {dropped:?}: {rendered}"
        );
    }

    let mut flat = SnapshotBuilder::new();
    flat.add_dataset(&source).expect("flat ingests");
    assert_eq!(flat.snapshot_payload(), view.snapshot_payload());
    // Exact term-table equality, not merely a matching digest.
    assert_eq!(
        flat.ingest_totals().terms_interned,
        report.terms_interned,
        "the two surfaces must mint the same number of dictionary rows"
    );
}

#[test]
fn two_sources_sharing_a_local_blank_label_stay_two_terms() {
    let (a, b) = (source_a(), source_b());
    let mut builder = SnapshotBuilder::new();
    let _ = builder
        .add_view_scoped(&composite_over(&a), Some(SELECTED), Some("a"))
        .expect("source A ingests");
    let _ = builder
        .add_view_scoped(&composite_over(&b), Some(SELECTED), Some("b"))
        .expect("source B ingests");
    let rendered = format!("{:?}", builder.snapshot_payload());
    assert!(rendered.contains(&blank_wire(&a, "a")), "{rendered}");
    assert!(rendered.contains(&blank_wire(&b, "b")), "{rendered}");

    // THE NEIGHBOURING CASE: within ONE scope, one label is still ONE term. A
    // fix that made every blank unique would pass the assertion above and
    // silently stop co-referring.
    let mut single = SnapshotBuilder::new();
    let _ = single
        .add_view_scoped(&composite_over(&a), Some(SELECTED), Some("a"))
        .expect("source A ingests");
    let before = single.ingest_totals().terms_interned;
    let _ = single
        .add_view_scoped(&composite_over(&a), Some(SELECTED), Some("a"))
        .expect("source A ingests a second time");
    assert_eq!(
        single.ingest_totals().terms_interned,
        before,
        "re-ingesting one source at one scope must mint no new term"
    );
}

#[test]
fn the_statement_layer_rides_the_side_tables_and_is_not_double_ingested() {
    // The reifier binding's object is a quoted triple. It must not trip the
    // plain-slot guard (over-refusal), and the binding must not ALSO appear as an
    // ordinary quad (double ingestion). Both are checked against the flat path,
    // which is the frozen reference.
    let a = source_a();
    let mut flat = SnapshotBuilder::new();
    flat.add_dataset_scoped(&a, Some(SELECTED), Some("a"))
        .expect("flat ingests the statement layer");
    let mut view = SnapshotBuilder::new();
    let report = view
        .add_view_scoped(&composite_over(&a), Some(SELECTED), Some("a"))
        .expect("the view path ingests the statement layer");

    assert_eq!(flat.snapshot_payload(), view.snapshot_payload());
    // Non-vacuity: the fixture genuinely carries both side tables.
    assert_eq!(
        a.reifier_quads().count(),
        2,
        "two reifier bindings in the fixture"
    );
    assert_eq!(
        a.annotation_quads().count(),
        2,
        "two annotations in the fixture"
    );
    assert_eq!(
        report.rows_consumed,
        a.quads().count() + a.reifier_quads().count() + a.annotation_quads().count(),
        "every row of every table is consumed exactly once"
    );
}

// ---------------------------------------------------------------------------
// Declaration-only graphs
// ---------------------------------------------------------------------------

#[test]
fn declaration_only_graphs_are_reported_and_never_interned() {
    let a = source_a();
    assert!(
        a.named_graphs().count() >= 3,
        "the fixture declares more graphs than it fills"
    );

    let mut view = SnapshotBuilder::new();
    let report = view
        .add_view_scoped(&composite_over(&a), Some(SELECTED), Some("a"))
        .expect("source A ingests");
    assert_eq!(
        report.declarations_omitted,
        vec![EMPTY_A.to_owned(), SHARED.to_owned()],
        "the report must name exactly the graphs that own no row"
    );

    // The omission does not move one byte: the flat path, which never looks at
    // `named_graphs()` at all, mints the identical snapshot.
    let mut flat = SnapshotBuilder::new();
    flat.add_dataset_scoped(&a, Some(SELECTED), Some("a"))
        .expect("flat ingests");
    assert_eq!(flat.snapshot_content_id(), view.snapshot_content_id());

    // THE NEIGHBOURING CASE: a source whose every declared graph owns a row
    // reports an EMPTY omission list — the report is evidence, not decoration.
    let b = source_b();
    let mut filled = SnapshotBuilder::new();
    let filled_report = filled
        .add_view_scoped(&composite_over(&b), Some(SELECTED), Some("b"))
        .expect("source B ingests");
    assert!(
        filled_report.declarations_omitted.is_empty(),
        "source B declares no empty graph: {:?}",
        filled_report.declarations_omitted
    );
}

#[test]
fn a_graph_empty_in_one_source_and_filled_in_another_is_interned_once() {
    let (a, b) = (source_a(), source_b());
    let mut builder = SnapshotBuilder::new();
    let _ = builder
        .add_view_scoped(&composite_over(&a), Some(SELECTED), Some("a"))
        .expect("source A ingests");
    let _ = builder
        .add_view_scoped(&composite_over(&b), Some(SELECTED), Some("b"))
        .expect("source B ingests");
    let rendered = format!("{:?}", builder.snapshot_payload());
    assert!(
        rendered.contains(SHARED),
        "source B fills the graph source A only declared: {rendered}"
    );
    assert!(
        !rendered.contains(EMPTY_A),
        "the graph nobody filled stays out of the term table: {rendered}"
    );
    // The cumulative omission ledger still records A's view of it.
    assert!(
        builder
            .ingest_totals()
            .declarations_omitted
            .contains(&SHARED.to_owned())
    );
}

// ---------------------------------------------------------------------------
// Accounting
// ---------------------------------------------------------------------------

#[test]
fn the_report_accounts_scratch_and_the_cumulative_view_is_monotone() {
    let (a, b) = (source_a(), source_b());
    let mut builder = SnapshotBuilder::new();
    let first = builder
        .add_view_scoped(&composite_over(&a), Some(SELECTED), Some("a"))
        .expect("source A ingests");
    assert!(
        first.scratch_bytes > 0,
        "the trap fixture holds intern and staging scratch"
    );
    assert!(first.rows_consumed > 0 && first.terms_interned > 0);
    let after_first = builder.ingest_totals();
    assert_eq!(after_first.scratch_bytes, first.scratch_bytes);

    let second = builder
        .add_view_scoped(&composite_over(&b), Some(SELECTED), Some("b"))
        .expect("source B ingests");
    let after_second = builder.ingest_totals();
    assert!(
        after_second.scratch_bytes >= after_first.scratch_bytes,
        "the cumulative scratch peak must never fall: {} then {}",
        after_first.scratch_bytes,
        after_second.scratch_bytes
    );
    assert_eq!(
        after_second.rows_consumed,
        first.rows_consumed + second.rows_consumed
    );
    assert_eq!(
        after_second.terms_interned,
        first.terms_interned + second.terms_interned
    );
}

// ---------------------------------------------------------------------------
// The blank wire-value injectivity guard
// ---------------------------------------------------------------------------

/// One quad whose subject is the blank node `label`.
fn blank_subject(label: &str) -> Arc<RdfDataset> {
    parse_dataset(
        format!("_:{label} <https://example.org/p> <https://example.org/o> .\n").as_bytes(),
        "application/n-triples",
        None,
    )
    .expect("blank subject parses")
}

#[test]
fn colliding_blank_wire_values_are_refused_and_neighbouring_ones_are_not() {
    // `("a", "b-c")` and `("a-b", "c")` both encode onto the wire value `a-b-c`.
    let mut builder = SnapshotBuilder::new();
    let _ = builder
        .add_view_scoped(&blank_subject("b-c"), None, Some("a"))
        .expect("the first key mints its row");
    let err = builder
        .add_view_scoped(&blank_subject("c"), None, Some("a-b"))
        .expect_err("the second key encodes onto the same wire value");
    match &err {
        GtsIngestError::BlankWireCollision {
            wire_value,
            held_label,
            incoming_label,
            ..
        } => {
            assert_eq!(wire_value, "a-b-c");
            assert_eq!(held_label, "b-c");
            assert_eq!(incoming_label, "c");
        }
        other => panic!("expected a wire collision, got {other:?}"),
    }

    // THE NEIGHBOURING CASE: two scopes that do NOT collide still ingest, and
    // stay two distinct terms.
    let mut honest = SnapshotBuilder::new();
    let _ = honest
        .add_view_scoped(&blank_subject("b"), None, Some("a"))
        .expect("scope a ingests");
    let _ = honest
        .add_view_scoped(&blank_subject("c"), None, Some("a-b"))
        .expect("scope a-b ingests");
    let rendered = format!("{:?}", honest.snapshot_payload());
    assert!(rendered.contains("a-b"), "{rendered}");
    assert!(rendered.contains("a-b-c"), "{rendered}");

    // …and the same pair reaches the FLAT surface's error too, since both
    // surfaces run one ingestion core.
    let mut flat = SnapshotBuilder::new();
    flat.add_dataset_scoped(&blank_subject("b-c"), None, Some("a"))
        .expect("the first key mints its row");
    let flat_err = flat
        .add_dataset_scoped(&blank_subject("c"), None, Some("a-b"))
        .expect_err("the flat surface refuses the same collision");
    assert!(flat_err.to_string().contains("a-b-c"), "{flat_err}");
}

// ---------------------------------------------------------------------------
// Terminal poison
// ---------------------------------------------------------------------------

/// Quoted objects on every admitted surface, with shared scoped blank leaves.
fn quoted_object_source() -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    let s = builder.intern_iri("https://example.org/s").unwrap();
    let p = builder.intern_iri("https://example.org/p").unwrap();
    let blank = builder.intern_blank("b0", BlankScope(7)).unwrap();
    let claim = builder.intern_iri("https://example.org/claim").unwrap();
    let mut quoted = Vec::new();
    for direction in [RdfTextDirection::Ltr, RdfTextDirection::Rtl] {
        let literal = builder
            .intern_literal(RdfLiteral {
                direction: Some(direction),
                ..RdfLiteral::language_tagged("same", "en")
            })
            .unwrap();
        let inner = builder.intern_triple(blank, p, literal).unwrap();
        let outer = builder.intern_triple(s, p, inner).unwrap();
        builder.push_quad(s, p, outer, None).unwrap();
        quoted.push(outer);
    }
    let literal = builder
        .intern_literal(RdfLiteral::typed("007", "https://example.org/type"))
        .unwrap();
    let typed = builder.intern_triple(blank, p, literal).unwrap();
    builder.push_quad(s, p, typed, None).unwrap();
    let binding = builder.intern_triple(s, p, quoted[0]).unwrap();
    builder.push_reifier_in_graph(claim, binding, None).unwrap();
    builder.push_annotation(claim, p, quoted[1]).unwrap();
    builder.freeze().expect("the quoted-object dataset freezes")
}

#[test]
fn native_snapshot_quoted_objects_preserve_structure_identity_and_scopes() {
    let source = quoted_object_source();
    let mut forward = SnapshotBuilder::new();
    for scope in ["a", "b"] {
        forward
            .add_dataset_scoped(&source, None, Some(scope))
            .expect("native quoted objects ingest");
    }
    let mut reversed = SnapshotBuilder::new();
    for scope in ["b", "a", "a"] {
        let _ = reversed
            .add_view_scoped(&composite_over(&source), None, Some(scope))
            .expect("quoted objects ingest through the composed view");
    }
    assert_eq!(forward.snapshot_payload(), reversed.snapshot_payload());
    assert_eq!(
        forward.ingest_totals().terms_interned,
        reversed.ingest_totals().terms_interned,
        "equal quoted structures are interned once per scoped identity"
    );
    let restored = import_gts_events(&emitted(&forward)).expect("strict native snapshot import");
    assert_eq!(restored.dataset.quads().count(), 6);
    assert_eq!(restored.dataset.reifier_quads().count(), 2);
    assert_eq!(restored.dataset.annotation_quads().count(), 2);
    let text = String::from_utf8(
        serialize_dataset(
            &restored.dataset,
            "application/n-quads",
            SerializeGraph::Dataset,
        )
        .expect("render the restored native terms"),
    )
    .unwrap();
    for scope in ["a", "b"] {
        let wire = format!("{scope}-{}", BlankScope(7).qualify_label("b0"));
        // The single imported segment places the preserved wire label in scope one.
        let blank = format!("_:{}", BlankScope(1).qualify_label(&wire));
        assert!(
            text.contains(&format!(
                "<<( <https://example.org/s> <https://example.org/p> \
                 <<( {blank} <https://example.org/p> \"same\"@en--ltr )>> )>>"
            )),
            "nested quoted structure and its blank identity survive: {text}"
        );
        assert!(text.contains(&format!(
            "<<( {blank} <https://example.org/p> \"same\"@en--rtl )>>"
        )));
        assert!(text.contains(&format!(
            "<<( {blank} <https://example.org/p> \"007\"^^<https://example.org/type> )>>"
        )));
    }
}

/// An external view can expose malformed cycles that native freeze refuses,
/// as well as finite chains whose depth is limited only by real storage.
fn quoted_chain_view(levels: usize, cyclic: bool) -> ProbeView {
    let mut builder = RdfDatasetBuilder::new();
    let s = builder.intern_iri("https://example.org/s").unwrap();
    let p = builder.intern_iri("https://example.org/p").unwrap();
    let leaf = builder.intern_iri("https://example.org/leaf").unwrap();
    let ids: Vec<_> = (0..levels)
        .map(|index| {
            builder
                .intern_iri(&format!("https://example.org/quote/{index}"))
                .unwrap()
        })
        .collect();
    builder.push_quad(s, p, ids[0], None).unwrap();
    let mut view = ProbeView::honest(builder.freeze().unwrap());
    for (index, &id) in ids.iter().enumerate() {
        let o = ids
            .get(index + 1)
            .copied()
            .unwrap_or(if cyclic { ids[0] } else { leaf });
        view.term_overrides.insert(id, TermRef::Triple { s, p, o });
    }
    view
}

#[test]
fn quoted_term_cycles_refuse_while_deep_finite_terms_ingest() {
    purrdf_stack::on_stack(128 * 1024, || {
        for levels in [16, 17, 2048] {
            let mut valid = SnapshotBuilder::new();
            let _ = valid
                .add_view(&quoted_chain_view(levels, false))
                .expect("finite nesting is admitted");
            let imported = import_gts_events(&emitted(&valid)).expect("deep snapshot imports");
            let mut id = imported.dataset.quads().next().expect("ordinary row").o;
            for _ in 0..levels {
                let TermRef::Triple { o, .. } = imported.dataset.as_ref().resolve(id) else {
                    panic!("complete nested term survives")
                };
                id = o;
            }
            assert_eq!(
                imported.dataset.as_ref().resolve(id),
                TermRef::Iri("https://example.org/leaf")
            );
        }
        for levels in [2, 2048] {
            let mut refused = SnapshotBuilder::new();
            let accepted = refused.snapshot_payload();
            let error = refused
                .add_view(&quoted_chain_view(levels, true))
                .expect_err("malformed quoted structure must fail closed");
            let GtsIngestError::UnrepresentableTerm { term, .. } = &error else {
                panic!("expected native term evidence")
            };
            let mut leaf = term;
            let mut depth = 0;
            while let OffendingTerm::Triple { o, .. } = leaf {
                depth += 1;
                leaf = o;
            }
            assert!(depth <= 8);
            assert!(matches!(leaf, OffendingTerm::Cutoff));
            let message = error.to_string();
            assert!(message.contains("cyclic"), "{message}");
            assert_eq!(refused.snapshot_payload(), accepted);
            assert!(refused.poison().is_some());
        }
    })
    .expect("small-stack generic snapshot ingestion");
}

#[test]
fn quoted_terms_remain_forbidden_in_non_object_positions() {
    for position in [
        "quad subject",
        "quad graph name",
        "quoted triple subject",
        "quoted predicate",
        "literal datatype",
    ] {
        let mut view = quoted_chain_view(1, false);
        let quad = view.inner.quads().next().unwrap();
        match position {
            "quad subject" => view.quad_override = Some(QuadIds { s: quad.o, ..quad }),
            "quad graph name" => {
                view.quad_override = Some(QuadIds {
                    g: Some(quad.o),
                    ..quad
                });
            }
            "quoted triple subject" => {
                view.term_overrides.insert(
                    quad.o,
                    TermRef::Triple {
                        s: quad.o,
                        p: quad.p,
                        o: quad.s,
                    },
                );
            }
            "quoted predicate" => {
                view.term_overrides.insert(
                    quad.o,
                    TermRef::Triple {
                        s: quad.s,
                        p: quad.o,
                        o: quad.s,
                    },
                );
            }
            "literal datatype" => {
                view.term_overrides.insert(
                    quad.o,
                    TermRef::Literal {
                        lexical: "malformed",
                        datatype: quad.o,
                        language: None,
                        direction: Some(RdfTextDirection::Rtl),
                    },
                );
            }
            _ => unreachable!(),
        }
        let error = SnapshotBuilder::new()
            .add_view(&view)
            .expect_err("quoted terms and malformed datatypes must fail closed");
        drop(view);
        if position == "literal datatype" {
            let fields = inspect(&error);
            let term = fields.child("term");
            assert_eq!(term.code, "gts-term-literal");
            assert!(matches!(
                term.field("lexical"),
                ErrorValue::Text("malformed")
            ));
            assert!(matches!(term.field("direction"), ErrorValue::Code("rtl")));
            assert_eq!(term.child("datatype").code, "gts-term-literal");
        }
        let message = error.to_string();
        assert!(message.contains(position), "{message}");
    }
}

#[test]
fn emission_retains_native_writer_failure_and_dictionary_transform_operands() {
    let builder = SnapshotBuilder::new();
    let emit = |plan: &MediumPlan| {
        emit_gts(
            &builder,
            "dist",
            Some(vec!["not-a-codec".to_owned()]),
            Vec::new(),
            Vec::new(),
            None,
            None,
            None,
            DEFAULT_RSYNCABLE_THRESHOLD,
            plan,
        )
    };
    let error = emit(&MediumPlan::undicted(None)).unwrap_err();
    let GtsEmitError::Writer(purrdf_gts::writer::WriterError::MissingCatalogEntry(name)) = &error
    else {
        panic!("expected native writer cause: {error:?}")
    };
    assert_eq!(name, "not-a-codec");
    let fields = inspect(&error);
    assert_eq!(fields.code, "gts-emit-writer");
    assert!(
        std::error::Error::source(&error)
            .unwrap()
            .is::<purrdf_gts::writer::WriterError>()
    );
    let mut plan = MediumPlan::undicted(None);
    plan.dicts = vec![("dictionary".to_owned(), vec![1])];
    let error = emit(&plan).unwrap_err();
    let fields = inspect(&error);
    assert_eq!(fields.code, "gts-emit-dictionaries-transform");
    assert!(matches!(
        fields.field("dictionaries"),
        ErrorValue::Unsigned(1)
    ));
    assert!(
        matches!(error, GtsEmitError::DictionariesTransform { dictionaries: 1, transform } if transform == ["not-a-codec"])
    );
}

#[test]
fn a_failed_ingestion_poisons_both_surfaces_and_emit() {
    for flat_first in [false, true] {
        let mut builder = SnapshotBuilder::new();
        let _ = builder
            .add_view_scoped(&blank_subject("b-c"), None, Some("a"))
            .expect("a healthy ingestion precedes the failure");
        let poisoned = blank_subject("c");
        let first = if flat_first {
            builder
                .add_dataset_scoped(&poisoned, None, Some("a-b"))
                .expect_err("distinct blank identities must not share wire bytes")
        } else {
            builder
                .add_view_scoped(&poisoned, None, Some("a-b"))
                .expect_err("distinct blank identities must not share wire bytes")
        };
        assert!(
            first
                .to_string()
                .contains("two distinct blank-node intern keys"),
            "{first}"
        );
        assert!(builder.poison().is_some(), "the failure is terminal");

        // Every later ingestion refuses, on BOTH surfaces, naming the earlier failure.
        let again = builder
            .add_view(&source_b())
            .expect_err("a poisoned builder refuses the view surface");
        assert!(
            matches!(again, GtsIngestError::Poisoned { .. }),
            "{again:?}"
        );
        assert!(
            again
                .to_string()
                .contains("two distinct blank-node intern keys")
        );
        let copied = again.clone();
        drop(again);
        let fields = inspect(&copied);
        assert_eq!(
            fields.child("cause").code,
            "gts-ingest-blank-wire-collision"
        );
        assert!(matches!(
            fields.child("cause").field("incoming_label"),
            ErrorValue::Text("c")
        ));
        let flat_again = builder
            .add_dataset(&source_b())
            .expect_err("a poisoned builder refuses the flat surface");
        assert!(flat_again.to_string().contains("poisoned"), "{flat_again}");

        // …and publication refuses rather than shipping the partial ingestion.
        let err = emit_gts(
            &builder,
            "dist",
            Some(vec!["identity".to_owned()]),
            Vec::new(),
            Vec::new(),
            None,
            None,
            None,
            DEFAULT_RSYNCABLE_THRESHOLD,
            &MediumPlan::undicted(None),
        )
        .expect_err("a poisoned builder must not publish");
        assert!(err.to_string().contains("poisoned"), "{err}");
        assert!(
            err.to_string()
                .contains("two distinct blank-node intern keys"),
            "{err}"
        );
    }

    // THE NEIGHBOURING CASE: the same two sources with no failure between them
    // publish exactly as before.
    let mut healthy = SnapshotBuilder::new();
    let _ = healthy.add_view(&source_a()).expect("source A ingests");
    let _ = healthy.add_view(&source_b()).expect("source B ingests");
    assert!(healthy.poison().is_none());
    emit_gts(
        &healthy,
        "dist",
        Some(vec!["identity".to_owned()]),
        Vec::new(),
        Vec::new(),
        None,
        None,
        None,
        DEFAULT_RSYNCABLE_THRESHOLD,
        &MediumPlan::undicted(None),
    )
    .expect("an unpoisoned builder publishes");
}

/// A FAILED INGESTION IS TAKEN BACK OUT, so nothing can ever observe a
/// half-ingested interior.
///
/// `snapshot_content_id` and `snapshot_payload` are infallible by frozen
/// signature — they cannot report the poison flag, and a library may not answer a
/// question by panicking. The guarantee is therefore structural rather than
/// documentary: the refusal rolls its own ingestion back before returning, so
/// every state those accessors can be called in is a fully accepted one.
///
/// The failing source here is deliberately LARGE and mixed — its refusal fires
/// after many rows and terms of every kind have already been interned — so a
/// rollback that forgot a table would show up as a moved content id.
#[test]
fn a_refused_ingestion_leaves_the_snapshot_accessors_exactly_where_they_were() {
    let mut builder = SnapshotBuilder::new();
    let _ = builder
        .add_view_scoped(&composite_over(&source_a()), Some(SELECTED), Some("a"))
        .expect("a healthy ingestion precedes the failure");
    let accepted_id = builder.snapshot_content_id();
    let accepted_payload = builder.snapshot_payload();
    let accepted_totals = builder.ingest_totals();

    // A source that includes quoted terms and faults after many ordinary rows.
    let mut poisoning = RdfDatasetBuilder::new();
    let s = poisoning
        .intern_iri("https://example.org/poison/s")
        .unwrap();
    let p = poisoning
        .intern_iri("https://example.org/poison/p")
        .unwrap();
    // Its object id precedes the noise rows, so it is consumed before the fault.
    let quoted = poisoning.intern_triple(s, p, s).unwrap();
    poisoning.push_quad(s, p, quoted, None).unwrap();
    for index in 0..64 {
        let o = poisoning
            .intern_iri(&format!("https://example.org/poison/o{index}"))
            .unwrap();
        let blank = poisoning
            .intern_blank(&format!("p{index}"), BlankScope(9))
            .unwrap();
        poisoning.push_quad(s, p, o, None).unwrap();
        poisoning.push_quad(blank, p, o, None).unwrap();
    }
    let poisoning = poisoning.freeze().expect("the poisoning source freezes");

    let budget = poisoning.quads().count() - 1;
    let err = builder
        .add_view(&ProbeView::budgeted(poisoning, budget))
        .expect_err("a truncated source must fail closed");
    assert!(matches!(err, GtsIngestError::SourceRead { .. }));
    assert!(builder.poison().is_some(), "the failure is terminal");

    // THE ROLLBACK: not one row, term or index entry of the refused ingestion
    // survives, on any table.
    assert_eq!(
        builder.snapshot_content_id(),
        accepted_id,
        "a refused ingestion must not move the content id"
    );
    assert_eq!(builder.snapshot_payload(), accepted_payload);
    assert_eq!(
        builder.ingest_totals().rows_consumed,
        accepted_totals.rows_consumed,
        "…nor the receipt's row count"
    );
    assert_eq!(
        builder.ingest_totals().terms_interned,
        accepted_totals.terms_interned
    );

    // NON-VACUITY: the refused source really would have moved the content id had
    // any of it been kept. The same ordinary rows, without the source fault,
    // ingest into a fresh builder and mint something different.
    let mut without_the_trap = RdfDatasetBuilder::new();
    let s = without_the_trap
        .intern_iri("https://example.org/poison/s")
        .unwrap();
    let p = without_the_trap
        .intern_iri("https://example.org/poison/p")
        .unwrap();
    for index in 0..64 {
        let o = without_the_trap
            .intern_iri(&format!("https://example.org/poison/o{index}"))
            .unwrap();
        without_the_trap.push_quad(s, p, o, None).unwrap();
    }
    let without_the_trap = without_the_trap.freeze().expect("the control freezes");
    let mut control = SnapshotBuilder::new();
    let _ = control
        .add_view_scoped(&composite_over(&source_a()), Some(SELECTED), Some("a"))
        .expect("the same healthy ingestion");
    let _ = control
        .add_view(&without_the_trap)
        .expect("the representable rows ingest");
    assert_ne!(
        control.snapshot_content_id(),
        accepted_id,
        "the refused rows were not a no-op; the rollback is doing real work"
    );

    // …and publication still refuses, complete tables notwithstanding: a full
    // description of content the caller did not ask for is not the snapshot.
    let refused = emit_gts(
        &builder,
        "dist",
        Some(vec!["identity".to_owned()]),
        Vec::new(),
        Vec::new(),
        None,
        None,
        None,
        DEFAULT_RSYNCABLE_THRESHOLD,
        &MediumPlan::undicted(None),
    )
    .expect_err("a poisoned builder must not publish, rolled back or not");
    assert!(refused.to_string().contains("poisoned"), "{refused}");
}

/// An unrepresentable-term refusal names the term in RDF TEXT, never in the
/// view's own ids.
///
/// A quoted triple in a predicate slot remains invalid. Every constituent of
/// that offending term is resolved, including the directional literal leaf.
#[test]
fn an_unrepresentable_quoted_triple_is_named_in_its_own_text() {
    let mut b = RdfDatasetBuilder::new();
    let s = b.intern_iri("https://example.org/quoted-subject").unwrap();
    let p = b
        .intern_iri("https://example.org/quoted-predicate")
        .unwrap();
    let o = b
        .intern_literal(RdfLiteral {
            direction: Some(RdfTextDirection::Rtl),
            ..RdfLiteral::language_tagged("مرحبا", "ar")
        })
        .unwrap();
    let quoted = b.intern_triple(s, p, o).unwrap();
    let plain_s = b.intern_iri("https://example.org/s").unwrap();
    let plain_p = b.intern_iri("https://example.org/p").unwrap();
    b.push_quad(plain_s, plain_p, quoted, None).unwrap();
    let source = b.freeze().expect("the valid quoted object freezes");
    let mut invalid = ProbeView::honest(source);
    invalid.quad_override = Some(QuadIds {
        s: plain_s,
        p: quoted,
        o: quoted,
        g: None,
    });

    let mut builder = SnapshotBuilder::new();
    let error = builder
        .add_view(&invalid)
        .expect_err("a quoted triple predicate must fail closed");
    drop(invalid);
    let copy = error.clone();
    drop(error);
    let fields = inspect(&copy);
    let triple = fields.child("term");
    assert_eq!(triple.code, "gts-term-triple");
    assert!(matches!(
        triple.child("subject").field("iri"),
        ErrorValue::Identifier("https://example.org/quoted-subject")
    ));
    let literal = triple.child("object");
    assert!(matches!(
        literal.field("lexical"),
        ErrorValue::Text("مرحبا")
    ));
    assert!(matches!(literal.field("language"), ErrorValue::Text("ar")));
    assert!(matches!(
        literal.field("direction"),
        ErrorValue::Code("rtl")
    ));
    assert!(matches!(literal.field("datatype"), ErrorValue::Absent));
    let message = copy.to_string();

    for text in [
        "https://example.org/quoted-subject",
        "https://example.org/quoted-predicate",
        "مرحبا",
        "ar--rtl",
    ] {
        assert!(
            message.contains(text),
            "the refusal must name {text:?}: {message}"
        );
    }
    assert!(
        !message.contains("Id("),
        "and must name no internal id: {message}"
    );
}

// ---------------------------------------------------------------------------
// A purpose-built probe view: budgeted faulting + capability claims
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum ProbeFailureChannel {
    ReadsAndReadiness,
    Readiness,
    ReportReadiness,
    CheckedReadExit,
}

/// A view that delegates to a frozen dataset but can (a) fault after a fixed
/// number of ordinary rows, exactly as a lazy operational backend does, and (b)
/// claim a statement-layer capability its accessors do not answer for.
#[derive(Debug)]
struct ProbeView {
    inner: Arc<RdfDataset>,
    /// Ordinary rows still yieldable before the view faults.
    budget: RowBudget,
    /// Publish a readiness refusal without a simultaneous dictionary refusal.
    failure_channel: ProbeFailureChannel,
    saw_declarations: std::cell::Cell<bool>,
    inside_checked_read: std::cell::Cell<bool>,
    /// Capability claims asserted ON TOP of the inner dataset's own.
    claim_reifiers: bool,
    claim_annotations: bool,
    /// Whether the statement-layer accessors answer at all.
    enumerate_statements: bool,
    /// Malformed external terms/rows that cannot pass native freeze.
    term_overrides: BTreeMap<TermId, TermRef<'static, TermId>>,
    quad_override: Option<QuadIds>,
}

impl ProbeView {
    /// A faithful pass-through: unlimited budget, honest claims.
    fn honest(inner: Arc<RdfDataset>) -> Self {
        Self {
            inner,
            budget: RowBudget::new(usize::MAX),
            failure_channel: ProbeFailureChannel::ReadsAndReadiness,
            saw_declarations: std::cell::Cell::new(false),
            inside_checked_read: std::cell::Cell::new(false),
            claim_reifiers: false,
            claim_annotations: false,
            enumerate_statements: true,
            term_overrides: BTreeMap::new(),
            quad_override: None,
        }
    }

    /// Faults after `budget` ordinary rows.
    fn budgeted(inner: Arc<RdfDataset>, budget: usize) -> Self {
        Self {
            budget: RowBudget::new(budget),
            ..Self::honest(inner)
        }
    }

    /// Already failed before the first read.
    fn pre_faulted(inner: Arc<RdfDataset>) -> Self {
        Self {
            budget: RowBudget::faulted(),
            ..Self::honest(inner)
        }
    }

    /// Claims the RDF 1.2 statement layer while its accessors answer NOTHING for
    /// it — the trait obligation broken by construction. Not runtime-detectable
    /// (see `a_capability_claim_never_moves_a_byte_of_the_snapshot`); what it
    /// publishes is what it enumerated.
    fn unenumerated_claim(inner: Arc<RdfDataset>) -> Self {
        Self {
            claim_reifiers: true,
            claim_annotations: true,
            enumerate_statements: false,
            ..Self::honest(inner)
        }
    }

    /// Claims the statement layer AND enumerates it — the honest twin.
    fn honest_claim(inner: Arc<RdfDataset>) -> Self {
        Self {
            claim_reifiers: true,
            claim_annotations: true,
            enumerate_statements: true,
            ..Self::honest(inner)
        }
    }

    /// Claims the statement layer over an inner dataset that HAS none: the
    /// accessors answer, honestly, with nothing. Indistinguishable at runtime
    /// from [`Self::unenumerated_claim`], and perfectly valid.
    fn empty_claim(inner: Arc<RdfDataset>) -> Self {
        Self::honest_claim(inner)
    }
}

impl DatasetView for ProbeView {
    type Id = TermId;
    type ReadError = ProbeFault;
    type TermGuard<'a>
        = TermRef<'a, Self::Id>
    where
        Self: 'a;
    type ProbePlan = ();

    fn read_error(&self) -> Option<Self::ReadError> {
        if matches!(self.failure_channel, ProbeFailureChannel::Readiness) {
            None
        } else {
            self.budget.read_error()
        }
    }

    fn checked_read<T>(&self, read: impl FnOnce(&Self) -> T) -> Result<T, Self::ReadError> {
        if let Some(error) = self.read_error() {
            return Err(error);
        }
        let nested = self.inside_checked_read.replace(true);
        let result = read(self);
        self.inside_checked_read.set(nested);
        if !nested
            && self.saw_declarations.get()
            && matches!(self.failure_channel, ProbeFailureChannel::CheckedReadExit)
        {
            return Err(ProbeFault("checked read refused at scope exit"));
        }
        self.read_error().map_or(Ok(result), Err)
    }

    fn quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        self.budget
            .take(self.inner.quads())
            .map(|quad| self.quad_override.unwrap_or(quad))
    }

    fn resolve(&self, id: TermId) -> Result<Self::TermGuard<'_>, Self::ReadError> {
        self.checked_read(|_| match self.term_overrides.get(&id) {
            Some(term) => *term,
            None => self.inner.as_ref().resolve(id),
        })
    }

    fn term_id_by_value(&self, value: &TermValue) -> Result<Option<Self::Id>, Self::ReadError> {
        self.checked_read(|view| view.inner.as_ref().term_id_by_value(value))
    }

    fn capabilities(&self) -> RdfStoreCapabilities {
        let mut caps = self.inner.capabilities();
        caps.reifiers |= self.claim_reifiers;
        caps.annotations |= self.claim_annotations;
        caps
    }

    fn probe_plan(&self, _s: bool, _p: bool, _o: bool, _g: GraphMatch) {}

    fn quads_for_pattern_with_plan(
        &self,
        _plan: &(),
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        g: GraphMatch,
    ) -> impl Iterator<Item = QuadIds> + '_ {
        self.quads_for_pattern(s, p, o, g)
    }

    fn term_count(&self) -> u64 {
        self.inner.term_count()
    }

    fn reifier_quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        self.enumerate_statements
            .then_some(())
            .into_iter()
            .flat_map(|()| self.inner.reifier_quads())
    }

    fn annotation_quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        self.enumerate_statements
            .then_some(())
            .into_iter()
            .flat_map(|()| self.inner.annotation_quads())
    }

    fn named_graphs(&self) -> impl Iterator<Item = TermId> + '_ {
        self.saw_declarations.set(true);
        self.inner.named_graphs()
    }
}

impl FallibleDatasetView for ProbeView {
    type Error = ProbeFault;
    type Evidence = usize;

    fn operation_status(&self) -> ViewOperationStatus<ProbeFault, usize> {
        let status = self.budget.status();
        if self.saw_declarations.get()
            && matches!(self.failure_channel, ProbeFailureChannel::ReportReadiness)
        {
            return ViewOperationStatus::Failed {
                error: ProbeFault("graph declarations made the view unready"),
                evidence: *status.evidence(),
            };
        }
        status
    }
}

#[test]
fn refusals_during_declaration_reporting_or_scope_exit_leave_ingestion_totals_unchanged() {
    let initial = source_b();
    let extra = source_a();
    let mut accepted = SnapshotBuilder::new();
    accepted.add_dataset(&initial).unwrap();
    let report = accepted
        .add_view(&ProbeView::honest(Arc::clone(&extra)))
        .unwrap();
    assert!(report.rows_consumed > 0);
    assert!(
        report
            .declarations_omitted
            .iter()
            .any(|name| name.contains(EMPTY_A))
    );

    for (failure_channel, expected_code, expected_message) in [
        (
            ProbeFailureChannel::ReportReadiness,
            "gts-ingest-view-not-ready",
            "graph declarations made the view unready",
        ),
        (
            ProbeFailureChannel::CheckedReadExit,
            "gts-ingest-source-read",
            "checked read refused at scope exit",
        ),
    ] {
        let mut builder = SnapshotBuilder::new();
        builder.add_dataset(&initial).unwrap();
        let totals_before = builder.ingest_totals();
        let content_before = builder.snapshot_content_id();
        let source = ProbeView {
            failure_channel,
            ..ProbeView::honest(Arc::clone(&extra))
        };
        let error = builder.add_view(&source).unwrap_err();
        let fields = inspect(&error);
        assert_eq!(fields.code, expected_code);
        assert!(
            matches!(fields.child("cause").field("message"), ErrorValue::Text(actual) if actual == expected_message)
        );
        assert!(source.saw_declarations.get());
        assert_eq!(builder.ingest_totals(), totals_before);
        assert_eq!(builder.snapshot_content_id(), content_before);
        assert!(builder.poison().is_some());
    }
}

#[test]
fn heterogeneous_union_emits_the_materialized_snapshot_bytes_without_freezing() {
    use purrdf_rdf::{ScopeBinding, UnionDatasetView};
    use std::fmt::Write as _;

    // Leave blank renaming out of byte equality: a borrowing union and a
    // materialized union assign independent scopes by different laws.
    // Many rows share a small vocabulary, so retained row copies dominate
    // the allocation comparison rather than per-source dictionary metadata.
    let source = |start| {
        let mut text = String::new();
        for s in start..start + 16 {
            for o in 0..16 {
                writeln!(
                    text,
                    "<https://example.org/s{s}> <https://example.org/p> <https://example.org/o{o}> ."
                )
                .unwrap();
            }
        }
        parse_dataset(text.as_bytes(), "application/n-triples", None).unwrap()
    };
    let a = source(0);
    let b = source(8);
    let external = ProbeView::honest(Arc::clone(&a));
    let window = CurrentThreadWindow::open();
    let union = UnionDatasetView::new(
        &external,
        b.as_ref(),
        (ScopeBinding::Independent, ScopeBinding::Independent),
        ViewLimits::default(),
    )
    .unwrap();
    let work = union.stats().work;
    let mut direct = SnapshotBuilder::new();
    let report = direct.add_view(&union).unwrap();
    let direct_bytes = emitted(&direct);
    let direct_allocations = window.close();
    assert_eq!(report.rows_consumed, 384);
    assert_eq!(work.freezes, 0);
    assert_eq!(work.materializations, 0);
    assert_eq!(union.stats().work.freezes, work.freezes);
    assert_eq!(union.stats().work.materializations, work.materializations);

    let window = CurrentThreadWindow::open();
    let merged = RdfDataset::union(&[a.as_ref(), b.as_ref()]).unwrap();
    let mut canonical = SnapshotBuilder::new();
    canonical.add_dataset(&merged).unwrap();
    let canonical_bytes = emitted(&canonical);
    let copied_allocations = window.close();
    assert_eq!(direct_bytes, canonical_bytes);
    assert!(
        direct_allocations.requested_bytes < copied_allocations.requested_bytes,
        "direct: {direct_allocations:?}; materialized: {copied_allocations:?}"
    );
}

#[test]
fn union_ingestion_retains_readiness_only_failure_with_its_source_ordinal() {
    use purrdf_rdf::{ScopeBinding, UnionDatasetView, UnionError, UnionSourceEvidence};

    let resident = source_a();
    let external = ProbeView {
        failure_channel: ProbeFailureChannel::Readiness,
        ..ProbeView::budgeted(source_b(), 128)
    };
    let union = UnionDatasetView::new(
        resident.as_ref(),
        &external,
        (ScopeBinding::Independent, ScopeBinding::Independent),
        ViewLimits::default(),
    )
    .unwrap();
    let initial = union.operation_status();
    let ViewOperationStatus::Ready { evidence } = initial else {
        panic!("both sources should be ready at construction");
    };
    let [
        UnionSourceEvidence::Left(()),
        UnionSourceEvidence::Right(remaining),
    ] = evidence.as_slice()
    else {
        panic!("checkpoint must preserve source order and both evidence types");
    };
    assert!(*remaining > 0);
    for _ in 0..*remaining {
        assert!(external.budget.spend());
    }
    let mut builder = SnapshotBuilder::new();
    let error = builder.add_view(&union).unwrap_err();
    let fields = inspect(&error);
    // The final checkpoint latches the lazy error. The enclosing checked
    // read then reports that same root as a source read refusal.
    assert_eq!(fields.code, "gts-ingest-source-read");
    assert_eq!(fields.child("cause").code, "union-right-source");
    assert!(matches!(
        fields.child("cause").field("source"),
        ErrorValue::Unsigned(1)
    ));
    assert!(matches!(
        union.operation_status(),
        ViewOperationStatus::Failed {
            error: UnionError::Right(1, ProbeFault(_)),
            ..
        }
    ));
    assert!(builder.poison().is_some());
}

#[test]
fn union_read_error_keeps_first_observed_source_when_another_later_fails() {
    use purrdf_rdf::{ScopeBinding, UnionDatasetView, UnionError};

    let left = ProbeView::budgeted(source_a(), 128);
    let right = ProbeView::budgeted(source_b(), 128);
    let union = UnionDatasetView::new(
        &left,
        &right,
        (ScopeBinding::Independent, ScopeBinding::Independent),
        ViewLimits::default(),
    )
    .unwrap();
    assert!(union.read_error().is_none());
    while right.budget.spend() {}
    assert!(matches!(union.read_error(), Some(UnionError::Right(1, _))));
    while left.budget.spend() {}
    assert!(matches!(
        union.operation_status(),
        ViewOperationStatus::Failed {
            error: UnionError::Right(1, _),
            ..
        }
    ));
}

#[test]
fn a_view_that_faults_mid_ingestion_never_mints_a_snapshot() {
    let a = source_a();
    let total = a.quads().count();
    assert!(total > 2, "the fixture has rows to truncate");

    // (i) Ready at entry, then row exhaustion faults the same typed read session.
    // The first term read after truncation must preserve that root failure.
    let mut builder = SnapshotBuilder::new();
    let truncating = ProbeView::budgeted(Arc::clone(&a), total - 2);
    assert!(matches!(
        truncating.operation_status(),
        ViewOperationStatus::Ready { .. }
    ));
    let err = builder
        .add_view(&truncating)
        .expect_err("a truncated read must never publish as a snapshot");
    assert_eq!(
        std::error::Error::source(&err)
            .unwrap()
            .downcast_ref::<ProbeFault>(),
        Some(&ProbeFault("the probe view exhausted its row budget")),
    );
    drop(truncating);
    let source_copy = err.clone();
    drop(err);
    let source_fields = inspect(&source_copy);
    assert_eq!(source_fields.code, "gts-ingest-source-read");
    assert_eq!(source_fields.child("cause").code, "probe-fault");
    assert!(builder.poison().is_some(), "and the builder is poisoned");

    // (ii) The BEFORE checkpoint: a view that has already failed is refused
    // before a single row is read.
    let mut early = SnapshotBuilder::new();
    let pre_faulted = ProbeView::pre_faulted(Arc::clone(&a));
    let before_status = pre_faulted.operation_status();
    let err = early
        .add_view(&pre_faulted)
        .expect_err("an already-failed view is refused at entry");
    assert_eq!(
        std::error::Error::source(&err)
            .unwrap()
            .downcast_ref::<ProbeFault>(),
        Some(&ProbeFault("the probe view exhausted its row budget")),
    );
    assert_eq!(pre_faulted.operation_status(), before_status);

    // Readiness-only sources exercise the two original drain checkpoints.
    for (budget, checkpoint) in [
        (RowBudget::faulted(), IngestCheckpoint::BeforeRows),
        (RowBudget::new(0), IngestCheckpoint::AfterRows),
    ] {
        let view = ProbeView {
            budget,
            failure_channel: ProbeFailureChannel::Readiness,
            ..ProbeView::honest(Arc::clone(&a))
        };
        let mut refused = SnapshotBuilder::new();
        let error = refused.add_view(&view).unwrap_err();
        drop(view);
        let copy = error.clone();
        drop(error);
        let GtsIngestError::ViewNotReady {
            checkpoint: actual, ..
        } = &copy
        else {
            panic!("expected readiness refusal: {copy:?}")
        };
        assert_eq!(*actual, checkpoint);
        let fields = inspect(&copy);
        assert_eq!(fields.code, "gts-ingest-view-not-ready");
        assert_eq!(fields.child("cause").code, "probe-fault");
        assert!(matches!(
            fields.child("cause").field("message"),
            ErrorValue::Text("the probe view exhausted its row budget")
        ));
        assert!(std::error::Error::source(&copy).unwrap().is::<ProbeFault>());
    }

    // THE NEIGHBOURING CASE: the same probe view with budget for every row
    // ingests, and mints exactly the flat carrier's snapshot.
    let mut healthy = SnapshotBuilder::new();
    let _ = healthy
        .add_view(&ProbeView::honest(Arc::clone(&a)))
        .expect("an unbudgeted probe view ingests");
    let mut flat = SnapshotBuilder::new();
    flat.add_dataset(&a).expect("flat ingests");
    assert_eq!(flat.snapshot_content_id(), healthy.snapshot_content_id());
}

/// The snapshot is a function of the rows a view ENUMERATES, never of the flags
/// it sets — and the ingestion no longer pretends the two can be cross-checked.
///
/// A runtime gate used to stand at the head of the ingestion refusing any view
/// whose claimed statement layer enumerated no row, on the theory that an empty
/// answer to a claimed capability was a detectable lie. It is not: "this view
/// cannot enumerate its reifiers" and "this view has no reifiers" are the same
/// observation at runtime, and the second is an ordinary valid state that the
/// gate therefore refused (see
/// `a_delta_that_removes_the_bases_only_reifier_still_ingests`, which is exactly
/// the input it rejected).
///
/// So the `DatasetView` obligation — a claimed capability must be answerable
/// through its accessor — stays a PROSE contract on the trait, and this test
/// pins what the ingestion can honestly say instead: an enumerable-but-empty
/// layer is admitted, a claim moves no byte, and a view that does not answer for
/// its own layer publishes what it enumerated.
#[test]
fn a_capability_claim_never_moves_a_byte_of_the_snapshot() {
    let a = source_a();
    assert!(
        a.capabilities().reifiers && a.capabilities().annotations,
        "the fixture's own claims are honest"
    );

    // (i) ENUMERABLE BUT EMPTY IS ADMITTED. A view over a dataset with no
    // statement layer at all, claiming one, ingests — and mints exactly the flat
    // carrier's snapshot, because the claim contributed nothing to it.
    let plain = blank_subject("b0");
    assert!(!plain.capabilities().reifiers && !plain.capabilities().annotations);
    let mut claimed = SnapshotBuilder::new();
    let _ = claimed
        .add_view(&ProbeView::empty_claim(Arc::clone(&plain)))
        .expect("a claimed but empty statement layer is valid input");
    let mut flat_plain = SnapshotBuilder::new();
    flat_plain.add_dataset(&plain).expect("flat ingests");
    assert_eq!(
        flat_plain.snapshot_content_id(),
        claimed.snapshot_content_id(),
        "an empty claimed layer must mint the flat path's snapshot"
    );

    // (ii) THE CLAIM IS INERT. The same view with the claims dropped mints the
    // same bytes: nothing reads the flags on the way to the payload.
    let mut unclaimed = SnapshotBuilder::new();
    let _ = unclaimed
        .add_view(&ProbeView::honest(Arc::clone(&plain)))
        .expect("the unclaiming view ingests");
    assert_eq!(claimed.snapshot_payload(), unclaimed.snapshot_payload());

    // (iii) A CLAIM THAT IS ANSWERED still rides through untouched.
    let mut answered = SnapshotBuilder::new();
    let _ = answered
        .add_view(&ProbeView::honest_claim(Arc::clone(&a)))
        .expect("an enumerable claim ingests");
    let mut flat = SnapshotBuilder::new();
    flat.add_dataset(&a).expect("flat ingests");
    assert_eq!(flat.snapshot_content_id(), answered.snapshot_content_id());

    // (iv) AND A VIEW THAT DOES NOT ANSWER FOR ITS OWN LAYER publishes what it
    // enumerated — which is the prose obligation stated as a consequence rather
    // than as a check. `source_a` really does hold a statement layer, the
    // suppressing view really does hide it, and the snapshot really does differ:
    // nothing here is detectable from inside the ingestion, so nothing here is
    // refused by it.
    let mut suppressing = SnapshotBuilder::new();
    let _ = suppressing
        .add_view(&ProbeView::unenumerated_claim(Arc::clone(&a)))
        .expect("an unanswered claim is not runtime-detectable, so it is not refused");
    assert!(suppressing.poison().is_none());
    assert_ne!(
        flat.snapshot_content_id(),
        suppressing.snapshot_content_id(),
        "the suppressed statement layer is genuinely absent from what it published"
    );
}

/// THE INPUT THE OLD GATE REFUSED, driven through a real delta carrier.
///
/// `DeltaDatasetView::capabilities()` is the union of its base's and its
/// delta's, so a delta that removes the base's ONLY reifier binding still claims
/// the statement layer while its accessor — correctly — enumerates nothing. That
/// is valid RDF and a valid view; refusing it was an over-refusal, the mirror of
/// the silent drop the gate was reaching for.
#[test]
fn a_delta_that_removes_the_bases_only_reifier_still_ingests() {
    let mut b = RdfDatasetBuilder::new();
    let s = b.intern_iri("https://example.org/s").unwrap();
    let p = b.intern_iri("https://example.org/p").unwrap();
    let o = b.intern_iri("https://example.org/o").unwrap();
    let claim = b.intern_iri("https://example.org/claim").unwrap();
    let quoted = b.intern_triple(s, p, o).unwrap();
    b.push_quad(s, p, o, None).unwrap();
    b.push_reifier_in_graph(claim, quoted, None).unwrap();
    let base = b.freeze().expect("the base freezes");
    assert!(
        base.capabilities().reifiers,
        "the base claims the layer it actually holds"
    );

    // The delta takes that one binding back out again.
    let mut mutable = MutableDataset::new(Arc::clone(&base));
    assert!(
        mutable.remove(&QuadValues {
            s: TermValue::iri("https://example.org/claim"),
            p: TermValue::iri(RDF_REIFIES),
            o: TermValue::Triple {
                s: TermBox::new(TermValue::iri("https://example.org/s")),
                p: TermBox::new(TermValue::iri("https://example.org/p")),
                o: TermBox::new(TermValue::iri("https://example.org/o")),
            },
            g: None,
        }),
        "the base's only reifier binding is suppressed by the delta"
    );
    let view = mutable.snapshot_view().expect("the delta publishes");

    // NON-VACUITY: this really is the exact pair the gate keyed on.
    assert!(
        view.capabilities().reifiers,
        "capabilities() is base ∪ delta, so the claim survives the removal"
    );
    assert!(
        view.reifier_quads().next().is_none(),
        "…while the accessor correctly enumerates nothing"
    );

    let mut through_view = SnapshotBuilder::new();
    let _ = through_view
        .add_view(&view)
        .expect("a reifier-suppressing delta is valid input, not a refusal");

    // …and it mints the snapshot of its own flat-materialized equivalent.
    let materialized = mutable.freeze().expect("the same delta materializes");
    assert_eq!(materialized.reifier_quads().count(), 0);
    let mut flat = SnapshotBuilder::new();
    flat.add_dataset(&materialized).expect("flat ingests");
    assert_eq!(
        through_view.snapshot_content_id(),
        flat.snapshot_content_id(),
        "the view path must mint the flat path's snapshot"
    );
    assert_eq!(through_view.snapshot_payload(), flat.snapshot_payload());

    // THE NEIGHBOURING CASE: a delta that leaves the binding alone still carries
    // it through, so the admission above is not "the statement layer is ignored".
    let untouched = MutableDataset::new(Arc::clone(&base))
        .snapshot_view()
        .expect("an empty delta publishes");
    assert_eq!(untouched.reifier_quads().count(), 1);
    let mut kept = SnapshotBuilder::new();
    let _ = kept
        .add_view(&untouched)
        .expect("the untouched delta ingests");
    let mut flat_base = SnapshotBuilder::new();
    flat_base.add_dataset(&base).expect("flat ingests the base");
    assert_eq!(kept.snapshot_content_id(), flat_base.snapshot_content_id());
    assert_ne!(
        kept.snapshot_content_id(),
        through_view.snapshot_content_id(),
        "removing the binding really did change what is published"
    );
}

// ---------------------------------------------------------------------------
// The keystone: a view carrier travels the whole pipeline and publishes bytes
// ---------------------------------------------------------------------------
//
// Everything above proves one seam at a time. This is the seam ASSEMBLED: a
// `PipelineViewBundle` is built over a shared base, grown by one named-graph
// accumulation, joined by a delta carrier over the same base, pinned to a typed
// handle — and then ingested and emitted as GTS *through its composed view*, with
// no dataset ever frozen on the way.
//
// What the assembly has to prove, and each is a way the seam could be a lie:
//
// * **Nothing is copied to publish.** The view's own `freezes` and
//   `materializations` counters must not move across ingest-and-emit. A carrier
//   that quietly materialized would still emit the right bytes — and would have
//   paid for the whole dataset to do it.
// * **The bytes are the flat bytes.** A second, identically-constructed carrier is
//   materialized and ingested through the FLAT surface. Equality is BYTE equality
//   on the emitted container, not isomorphism: GTS blank wire values are the
//   view's qualified labels, so anything that renamed a scope shows up here.
// * **The receipt is bound and sane.** Rows are consumed, and the declaration-only
//   graph is NAMED as omitted rather than silently skipped.
// * **Accumulation invalidates exactly one leaf**, and a second reader of the same
//   base is answered from the shared ledger memo rather than re-canonicalizing.

/// The keystone's pipeline-side handle payload. Concrete pipeline types plug into
/// the same lane; the kernel never learns what they are.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Note(&'static str);

/// The keystone base at this suite's size. The shape itself — and everything it
/// is a trap for — is documented once, in `purrdf_rdf::gts_fixtures`.
fn base_dataset() -> Arc<RdfDataset> {
    keystone_base(KEYSTONE_GROUPS)
}

/// The contribution folded into `KEY_G3` by `accumulate_named_graph`.
fn contribution_dataset() -> Arc<RdfDataset> {
    keystone_contribution(KEY_G3, 0, 6)
}

/// A carrier over `base` with one named graph accumulated into it — the exact
/// construction the measured carrier and its byte-parity reference both use, so
/// the two composites agree on source order, placement and standardized scopes.
fn keystone_carrier(
    base: &Arc<RdfDataset>,
    contribution: &Arc<RdfDataset>,
    ledger: &Arc<RetentionLedger>,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> PipelineViewBundle<Note> {
    let (lookaside, blobs, provenance) = keystone_loadout();
    let mut carrier = PipelineViewBundle::from_dataset(
        base,
        lookaside,
        blobs,
        provenance,
        ledger,
        ViewLimits::default(),
    )
    .expect("the base is within the default ceilings");
    carrier
        .accumulate_named_graph(KEY_G3, contribution, Note("g3"), control)
        .expect("a contained contribution folds in");
    carrier
}

/// A carrier over `delta`, composing the delta snapshot without compacting it.
fn keystone_delta_carrier(
    delta: &Arc<DeltaDatasetView>,
    ledger: &Arc<RetentionLedger>,
) -> PipelineViewBundle<Note> {
    let (lookaside, blobs, provenance) = keystone_loadout();
    PipelineViewBundle::from_delta(
        delta,
        lookaside,
        blobs,
        provenance,
        ledger,
        ViewLimits::default(),
    )
    .expect("the delta is within the default ceilings")
}

#[test]
fn a_view_carrier_publishes_gts_bytes_without_ever_freezing_its_surface() {
    let mut canonical =
        purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);
    let base = base_dataset();
    let contribution = contribution_dataset();
    let delta = keystone_delta(&base);
    let ledger = RetentionLedger::new();

    // NON-VACUITY: the fixture really is the largish, trap-bearing base claimed.
    assert!(
        base.quads().count() > 300,
        "the keystone base must be largish: {}",
        base.quads().count()
    );
    assert!(base.reifier_quads().count() >= 8 && base.annotation_quads().count() >= 8);
    assert!(
        base.named_graphs().count() >= 3,
        "the base declares more graphs than it fills"
    );

    // ---- The measured carrier: composed, grown, pinned. Nothing frozen. -------
    let (lookaside, blobs, provenance) = keystone_loadout();
    let mut carrier = PipelineViewBundle::<Note>::from_dataset(
        &base,
        lookaside,
        blobs,
        provenance,
        &ledger,
        ViewLimits::default(),
    )
    .expect("the base composes within the default ceilings");

    let g1 = carrier
        .graph_digest(KEY_G1, &mut canonical)
        .expect("<g1> canonicalizes");
    let g2 = carrier
        .graph_digest(KEY_G2, &mut canonical)
        .expect("<g2> canonicalizes");
    assert_ne!(g1, g2, "the two graphs differ, or the leaves prove nothing");
    carrier
        .pin_handle(KEY_G1, Note("g1"), g1, &mut canonical)
        .expect("a handle pinned to its own graph's digest attaches");

    let before_accumulate = carrier.digest_work();
    assert_eq!(
        before_accumulate.graph_canonicalizations, 2,
        "two graphs read, two canonicalizations"
    );

    carrier
        .accumulate_named_graph(KEY_G3, &contribution, Note("g3"), &mut canonical)
        .expect("a contained contribution appends");

    // EXACT INVALIDATION: the accumulation canonicalized the graph it touched and
    // nothing else, and the untouched leaves are afterwards SERVED from the memo.
    let after_accumulate = carrier.digest_work();
    assert_eq!(
        after_accumulate.graph_canonicalizations,
        before_accumulate.graph_canonicalizations + 1,
        "exactly the accumulated graph is canonicalized again"
    );
    assert_eq!(
        carrier.graph_digest(KEY_G1, &mut canonical).expect("<g1>"),
        g1
    );
    assert_eq!(
        carrier.graph_digest(KEY_G2, &mut canonical).expect("<g2>"),
        g2
    );
    let served = carrier.digest_work();
    assert_eq!(
        served.graph_canonicalizations, after_accumulate.graph_canonicalizations,
        "an untouched leaf is never re-canonicalized after an accumulation"
    );
    assert_eq!(
        served.graph_cache_hits,
        after_accumulate.graph_cache_hits + 2,
        "both untouched leaves came from the memo"
    );

    // THE PIN STILL VALIDATES across the accumulation — the growth was additive.
    assert_eq!(
        carrier.handle(KEY_G1).expect("the pin survives").payload,
        Note("g1")
    );
    assert_eq!(
        carrier
            .handle(KEY_G1)
            .expect("the pin survives")
            .content_digest,
        g1
    );
    assert_eq!(
        carrier.graph_digest(KEY_G1, &mut canonical).expect("<g1>"),
        carrier
            .handle(KEY_G1)
            .expect("the pin survives")
            .content_digest,
        "the handle still agrees with the graph it claims to project"
    );
    assert!(
        carrier.handle(KEY_G3).is_some(),
        "and the fold pinned its own"
    );

    // A SECOND READER of the same base is answered from the SHARED ledger memo
    // rather than paying for the analysis twice. Its own memo is empty, so nothing
    // but the ledger can be answering.
    let second_reader = keystone_carrier(&base, &contribution, &ledger, &mut canonical);
    assert_eq!(second_reader.digest_work().graph_cache_hits, 0);
    let hits_before = ledger.snapshot().memo_hits;
    assert_eq!(
        second_reader
            .graph_digest(KEY_G1, &mut canonical)
            .expect("<g1> on the second reader"),
        g1
    );
    assert_eq!(
        ledger.snapshot().memo_hits,
        hits_before + 1,
        "the shared ledger memo answered the second reader"
    );
    assert_eq!(
        second_reader.digest_work().graph_canonicalizations,
        0,
        "and nothing was canonicalized to do it"
    );

    let delta_carrier = keystone_delta_carrier(&delta, &ledger);

    // ---- The measured path: ingest both carriers' VIEWS, then emit. ----------
    let composite_work = carrier.view_stats().work;
    let delta_work = delta_carrier.view_stats().work;
    // Non-vacuity for the zero-delta claim below: the freeze counter IS live. The
    // accumulation's `GraphPlacement::Named` derived one graph dictionary, and that
    // dictionary cost exactly one freeze.
    assert_eq!(
        composite_work.freezes, 1,
        "composing the accumulated graph's dictionary is the one freeze charged"
    );
    assert_eq!(delta_work.freezes, 0, "a preserved delta charges none");
    assert_eq!(composite_work.materializations, 0);
    assert_eq!(delta_work.materializations, 0);

    let mut measured = SnapshotBuilder::new();
    let base_report = measured
        .add_view_scoped(carrier.view(), Some(SELECTED), Some("base"))
        .expect("the composed carrier ingests");
    let delta_report = measured
        .add_view_scoped(delta_carrier.view(), Some(SELECTED), Some("delta"))
        .expect("the delta carrier ingests");
    let measured_bytes = emitted(&measured);

    // NOTHING WAS COPIED TO PUBLISH IT.
    assert_eq!(
        carrier.view_stats().work.freezes,
        composite_work.freezes,
        "ingesting and emitting a composite view must freeze nothing"
    );
    assert_eq!(
        carrier.view_stats().work.materializations,
        composite_work.materializations,
        "ingesting and emitting a composite view must materialize nothing"
    );
    assert_eq!(
        carrier.view_stats().work.copied_rows,
        composite_work.copied_rows,
        "and must replay no row at an ownership boundary"
    );
    assert_eq!(delta_carrier.view_stats().work.freezes, delta_work.freezes);
    assert_eq!(
        delta_carrier.view_stats().work.materializations,
        delta_work.materializations
    );

    // ---- The receipt ---------------------------------------------------------
    assert!(
        base_report.rows_consumed > base.quads().count(),
        "every table of the base plus the contribution is consumed: {}",
        base_report.rows_consumed
    );
    assert!(base_report.terms_interned > 0 && base_report.scratch_bytes > 0);
    assert_eq!(
        base_report.declarations_omitted,
        vec![KEY_DECLARED.to_owned()],
        "the report names exactly the graph that owns no row"
    );
    assert_eq!(
        delta_report.declarations_omitted,
        vec![KEY_DECLARED.to_owned()],
        "the delta carries the same declaration, and states the same omission"
    );
    let totals = measured.ingest_totals();
    assert_eq!(
        totals.rows_consumed,
        base_report.rows_consumed + delta_report.rows_consumed
    );
    assert_eq!(
        totals.terms_interned,
        base_report.terms_interned + delta_report.terms_interned
    );
    // The omission is an omission: the empty graph's IRI never reached the table.
    let rendered = format!("{:?}", measured.snapshot_payload());
    assert!(
        !rendered.contains(KEY_DECLARED),
        "a declaration-only graph must never be interned"
    );
    for present in [KEY_G1, KEY_G2, KEY_G3, SELECTED, "مرحبا", "cat"] {
        assert!(rendered.contains(present), "the ingestion lost {present:?}");
    }

    // ---- The reference: the SAME carriers, materialized, ingested flat -------
    // A second, identically-constructed pair — so the measured carriers' own work
    // counters stay untouched by the freeze this reference path deliberately pays.
    let reference_main = keystone_carrier(&base, &contribution, &ledger, &mut canonical);
    let reference_delta = keystone_delta_carrier(&delta, &ledger);
    let flat_main = reference_main.materialize().expect("the reference freezes");
    let flat_delta = reference_delta
        .materialize()
        .expect("the reference delta freezes");
    assert_eq!(
        reference_main.view_stats().work.materializations,
        1,
        "the reference path is the one that pays for a materialization"
    );

    let mut reference = SnapshotBuilder::new();
    reference
        .add_dataset_scoped(&flat_main, Some(SELECTED), Some("base"))
        .expect("the materialized carrier ingests flat");
    reference
        .add_dataset_scoped(&flat_delta, Some(SELECTED), Some("delta"))
        .expect("the materialized delta ingests flat");

    assert_eq!(
        measured.snapshot_content_id(),
        reference.snapshot_content_id(),
        "the view path must mint the flat path's snapshot"
    );
    assert_eq!(
        measured.snapshot_payload(),
        reference.snapshot_payload(),
        "term table included"
    );
    assert_eq!(
        measured_bytes,
        emitted(&reference),
        "and the emitted container bytes — blank wire values included — must be equal"
    );
}
