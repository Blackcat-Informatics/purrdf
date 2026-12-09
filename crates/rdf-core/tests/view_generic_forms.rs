// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The view-generic flat quads, canonical relabelling and union equal the forms
//! over a dataset of the same contents, for a plain dataset, a delta view and a
//! composite view, with no materialized copy on the generic path.

use std::collections::BTreeSet;
use std::sync::Arc;

use purrdf_core::term_fixture::{
    BudgetedView, ForeignDatatypeView, TermShape, intern_value, iri, term_value,
};
use purrdf_core::{
    BlankScope, CANON_CORPUS_POLICY, CanonError, CanonicalizationControl, CompositeDatasetView,
    ContentIdScheme, DatasetMut, DatasetView, MutableDataset, QuadIds, QuadValues, RdfDataset,
    RdfDatasetBuilder, RdfLiteral, ScopeBinding, SearchPolicy, TermId, TermLookupError, TermValue,
    UnionDatasetView, ViewLimits, canonical_relabel, canonical_relabel_view,
    flat_default_graph_quads_view, try_canonical_digest_view,
};
use purrdf_testkit::prop::prelude::*;

type Row = (TermValue, TermValue, TermValue, Option<TermValue>);

/// One generated source: base rows over a small node pool that holds IRIs,
/// blank nodes and a triple term, a reified statement with an annotation, and a
/// declaration-only blank graph.
#[derive(Clone, Debug)]
struct Spec {
    rows: Vec<(u8, u8, u8, Option<u8>)>,
    reified: Option<(u8, u8)>,
    declared_blank_graph: bool,
}

const NODES: u8 = 8;

fn spec() -> impl Strategy<Value = Spec> {
    (
        prop::collection::vec(
            (0..NODES, 0u8..3, 0..NODES, prop::option::of(0u8..4)),
            0..24,
        ),
        prop::option::of((0..NODES, 0..NODES)),
        any::<bool>(),
    )
        .prop_map(|(rows, reified, declared_blank_graph)| Spec {
            rows,
            reified,
            declared_blank_graph,
        })
}

/// The label prefix `source` keeps the blank nodes of different sources distinct.
fn build(spec: &Spec, source: &str) -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let predicates: Vec<TermId> = (0..3)
        .map(|n| b.intern_iri(&format!("http://example.org/p{n}")).unwrap())
        .collect();
    let mut nodes: Vec<TermId> = Vec::new();
    for n in 0..4 {
        nodes.push(b.intern_iri(&format!("http://example.org/n{n}")).unwrap());
    }
    for n in 0..3 {
        nodes.push(
            b.intern_blank(&format!("{source}b{n}"), BlankScope::DEFAULT)
                .unwrap(),
        );
    }
    let inner = b.intern_triple(nodes[0], predicates[0], nodes[4]).unwrap();
    nodes.push(inner);
    let graphs = [
        b.intern_iri("http://example.org/g0").unwrap(),
        b.intern_iri("http://example.org/g1").unwrap(),
        b.intern_blank(&format!("{source}gb"), BlankScope::DEFAULT)
            .unwrap(),
        b.intern_blank(&format!("{source}gc"), BlankScope::DEFAULT)
            .unwrap(),
    ];
    for &(s, p, o, g) in &spec.rows {
        // A triple term is object-only; a subject slot falls back to the pool head.
        let s = if s == 7 { 0 } else { s };
        b.push_quad(
            nodes[usize::from(s)],
            predicates[usize::from(p)],
            nodes[usize::from(o)],
            g.map(|g| graphs[usize::from(g)]),
        )
        .unwrap();
    }
    if let Some((r, a)) = spec.reified {
        let reifier = if r % 2 == 0 { nodes[5] } else { nodes[1] };
        b.push_reifier_in_graph(reifier, inner, None).unwrap();
        b.push_annotation_in_graph(
            reifier,
            predicates[1],
            nodes[usize::from(a)],
            Some(graphs[0]),
        )
        .unwrap();
    }
    if spec.declared_blank_graph {
        b.declare_named_graph(graphs[3]).unwrap();
    }
    b.freeze().unwrap()
}

fn value<D: DatasetView>(view: &D, id: D::Id) -> TermValue {
    view.term_value(id).expect("fixture term resolves")
}

fn row<D: DatasetView>(view: &D, q: QuadIds<D::Id>) -> Row {
    (
        value(view, q.s),
        value(view, q.p),
        value(view, q.o),
        q.g.map(|g| value(view, g)),
    )
}

/// Every record the view holds, in value form: the three tables and the graph
/// declarations.
fn surface<D: DatasetView>(
    view: &D,
) -> (
    BTreeSet<Row>,
    BTreeSet<Row>,
    BTreeSet<Row>,
    BTreeSet<TermValue>,
) {
    (
        view.quads().map(|q| row(view, q)).collect(),
        view.reifier_quads().map(|q| row(view, q)).collect(),
        view.annotation_quads().map(|q| row(view, q)).collect(),
        view.named_graphs().map(|g| value(view, g)).collect(),
    )
}

fn flat<D: DatasetView>(view: &D) -> Vec<QuadValues> {
    let mut rows: Vec<_> = flat_default_graph_quads_view(view)
        .collect::<Result<_, _>>()
        .expect("fixture view reads");
    rows.sort();
    rows
}

/// A delta over `base`: remove the first base row, add the value rows.
fn delta_of(base: &Arc<RdfDataset>, added: &Spec) -> MutableDataset {
    let mut delta = MutableDataset::new(base.clone());
    if let Some(first) = base.quads().next() {
        let quad = QuadValues {
            s: value(&**base, first.s),
            p: value(&**base, first.p),
            o: value(&**base, first.o),
            g: first.g.map(|g| value(&**base, g)),
        };
        delta.remove(&quad);
    }
    for &(s, p, o, g) in &added.rows {
        let node = |n: u8| match n {
            0..=3 => iri(&format!("n{n}")),
            _ => TermValue::Blank {
                label: format!("delta{n}"),
                scope: BlankScope::DEFAULT,
            },
        };
        delta
            .insert(QuadValues {
                s: node(s % 7),
                p: iri(&format!("p{p}")),
                o: node(o % 7),
                g: g.map(|g| iri(&format!("g{}", g % 2))),
            })
            .unwrap();
    }
    delta
}

/// The dataset a flat value-quad stream holds, every row an ordinary quad.
fn frozen_flat(rows: &[QuadValues]) -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    for row in rows {
        let s = intern_value(&mut b, &row.s).unwrap();
        let p = intern_value(&mut b, &row.p).unwrap();
        let o = intern_value(&mut b, &row.o).unwrap();
        b.push_quad(s, p, o, None).unwrap();
    }
    b.freeze().unwrap()
}

/// Assert that the generic forms over `view` equal the concrete forms over the
/// dataset `materialized` holding the same contents. A union re-scopes the blank
/// nodes of its sources when materialized, so for it (`same_names` false) the flat
/// rows agree up to blank renaming and the relabelled output, whose labels are canonical,
/// agrees exactly.
fn assert_generic_equals_concrete<D: DatasetView>(
    view: &D,
    materialized: &RdfDataset,
    same_names: bool,
) {
    let mut expected: Vec<_> = materialized.flat_default_graph_quads().collect();
    expected.sort();
    let actual = flat(view);
    if same_names {
        assert_eq!(actual, expected);
    } else {
        // Equal up to the renaming of blank nodes the re-scoping performs.
        assert_eq!(
            try_canonical_digest_view(
                &frozen_flat(&actual),
                &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None)
            )
            .unwrap(),
            try_canonical_digest_view(
                &frozen_flat(&expected),
                &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None)
            )
            .unwrap()
        );
    }
    let generic = canonical_relabel_view(
        view,
        &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
    )
    .expect("view relabels");
    let concrete = canonical_relabel(
        materialized,
        &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
    )
    .expect("dataset relabels");
    assert_eq!(surface(&generic), surface(&concrete));
    assert_eq!(generic.quad_count(), concrete.quad_count());
}

prop_test! {
    #![prop_config(Config::with_cases(96))]

    /// A plain dataset relabels and flattens identically through the generic and the
    /// concrete entries (which delegate): the same flat rows in the same order and the same relabelled records.
    #[test]
    fn a_dataset_equals_itself_through_both_entries(spec in spec()) {
        let dataset = build(&spec, "x");
        let generic = canonical_relabel_view(&*dataset, &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None)).unwrap();
        let concrete = canonical_relabel(&dataset, &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None)).unwrap();
        prop_assert_eq!(surface(&generic), surface(&concrete));
        prop_assert_eq!(
            flat_default_graph_quads_view(&*dataset).collect::<Result<Vec<_>, _>>().unwrap(),
            dataset.flat_default_graph_quads().collect::<Vec<_>>()
        );
    }

    /// A delta view, relabelled and flattened in place, equals the frozen dataset
    /// of the same contents.
    #[test]
    fn a_delta_view_equals_its_materialization(base in spec(), added in spec()) {
        let base = build(&base, "x");
        let mutable = delta_of(&base, &added);
        let view = mutable.snapshot_view().unwrap();
        let frozen = mutable.freeze().unwrap();
        assert_generic_equals_concrete(&view, &frozen, true);
    }

    /// A composite view, relabelled and flattened in place, equals its materialization.
    #[test]
    fn a_composite_view_equals_its_materialization(left in spec(), right in spec()) {
        let view = CompositeDatasetView::new(
            vec![build(&left, "l"), build(&right, "r")],
            ViewLimits::default(),
        )
        .unwrap();
        let frozen = view.materialize().unwrap();
        assert_generic_equals_concrete(&view, &frozen, true);
    }

    /// A union of a delta view and a composite view, read in place, has the canonical
    /// identity of the materialized union of the two.
    #[test]
    fn a_view_union_equals_the_materialized_union(base in spec(), added in spec(), other in spec()) {
        let base = build(&base, "x");
        let mutable = delta_of(&base, &added);
        let delta = mutable.snapshot_view().unwrap();
        let composite = CompositeDatasetView::new(
            vec![build(&other, "l"), build(&other, "r")],
            ViewLimits::default(),
        )
        .unwrap();
        let union = UnionDatasetView::new(
            &delta,
            &composite,
            (ScopeBinding::Independent, ScopeBinding::Independent),
            ViewLimits::default(),
        )
        .unwrap();
        let materialized = RdfDataset::union(&[
            &*mutable.freeze().unwrap(),
            &*composite.materialize().unwrap(),
        ])
        .unwrap();
        prop_assert_eq!(
            try_canonical_digest_view(&union, &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None)).unwrap(),
            try_canonical_digest_view(&materialized, &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None)).unwrap()
        );
    }
}

/// The quadratic-residue tournament on thirteen blank nodes (an edge from `i` to
/// `i + r` for each quadratic residue `r` modulo 13): every node looks alike, so
/// labelling it needs a search a zero-unit policy refuses.
fn residues() -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let p = b.intern_iri("http://example.org/p").unwrap();
    let nodes: Vec<TermId> = (0..13)
        .map(|i| {
            b.intern_blank(&format!("q{i}"), BlankScope::DEFAULT)
                .unwrap()
        })
        .collect();
    for i in 0..13 {
        for r in [1, 3, 4, 9, 10, 12] {
            b.push_quad(nodes[i], p, nodes[(i + r) % 13], None).unwrap();
        }
    }
    b.freeze().unwrap()
}

/// The generic form refuses exactly what the concrete form refuses, and relabels
/// the neighbouring input both accept.
#[test]
fn the_generic_form_refuses_what_the_concrete_form_refuses() {
    let base = residues();
    let mutable = MutableDataset::new(base);
    let view = mutable.snapshot_view().unwrap();
    let frozen = mutable.freeze().unwrap();
    let mut tight = CanonicalizationControl::new(SearchPolicy::Finite(0), None);
    let generic = canonical_relabel_view(&view, &mut tight).expect_err("no unit of work labels it");
    let mut tight = CanonicalizationControl::new(SearchPolicy::Finite(0), None);
    let concrete = canonical_relabel(&frozen, &mut tight).expect_err("no unit of work labels it");
    assert_eq!(generic, concrete);
    assert!(matches!(generic, CanonError::Refused(_)));
    // The neighbouring valid input: the same tournament under the corpus policy.
    let generic = canonical_relabel_view(
        &view,
        &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
    )
    .unwrap();
    let concrete = canonical_relabel(
        &frozen,
        &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
    )
    .unwrap();
    assert_eq!(surface(&generic), surface(&concrete));
}

const LIST: &str = "http://w3id.org/awslabs/neptune/SPARQL-CDTs/List";

/// A dataset whose objects are generated terms of any shape and depth (literals of
/// every kind, blank nodes over three scopes, nested triple terms) and whose
/// subjects are drawn from a pool of IRIs and blank nodes.
fn generated(seed: u64) -> Arc<RdfDataset> {
    let mut state = seed;
    let mut b = RdfDatasetBuilder::new();
    let p = b.intern_iri("http://example.org/p").unwrap();
    for row in 0..12 {
        let subject = if row % 3 == 0 {
            b.intern_blank(&format!("b{}", row % 2), BlankScope::DEFAULT)
                .unwrap()
        } else {
            b.intern_iri(&format!("http://example.org/i{}", row % 3))
                .unwrap()
        };
        let mut budget = 3;
        let object = term_value(
            &mut state,
            purrdf_hash::mix::splitmix64_next,
            &mut budget,
            TermShape::WellFormed,
        );
        let object = intern_value(&mut b, &object).unwrap();
        b.push_quad(subject, p, object, None).unwrap();
    }
    b.freeze().unwrap()
}

/// The three views of the same contents the properties compare: a delta over an
/// empty base holding every row, a composite of the dataset with a second dataset
/// sharing its blank labels, and the union of the two.
fn views_of(left: &Arc<RdfDataset>, right: &Arc<RdfDataset>) {
    let mut delta = MutableDataset::new(purrdf_core::term_fixture::empty_dataset());
    for quad in QuadValues::surface_of(left) {
        delta.insert(quad).unwrap();
    }
    let delta_view = delta.snapshot_view().unwrap();
    let delta_frozen = delta.freeze().unwrap();
    assert_generic_equals_concrete(&delta_view, &delta_frozen, true);

    let composite =
        CompositeDatasetView::new(vec![left.clone(), right.clone()], ViewLimits::default())
            .unwrap();
    let composite_frozen = composite.materialize().unwrap();
    assert_generic_equals_concrete(&composite, &composite_frozen, true);

    let union = UnionDatasetView::new(
        &delta_view,
        &composite,
        (ScopeBinding::Independent, ScopeBinding::Independent),
        ViewLimits::default(),
    )
    .unwrap();
    let union_frozen = RdfDataset::union(&[&delta_frozen, &composite_frozen]).unwrap();
    assert_eq!(
        try_canonical_digest_view(
            &union,
            &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None)
        )
        .unwrap(),
        try_canonical_digest_view(
            &union_frozen,
            &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None)
        )
        .unwrap()
    );
    assert_generic_equals_concrete(&union, &union_frozen, false);
}

prop_test! {
    #![prop_config(Config::with_cases(48))]

    /// Terms of any shape and depth, with blank labels that collide across the
    /// composite and union sources, relabel and flatten identically in place.
    #[test]
    fn generated_terms_agree_over_every_view(left in any::<u64>(), right in any::<u64>()) {
        views_of(&generated(left), &generated(right));
    }
}

/// One source whose blank node and the blank node embedded in its composite
/// literal share `label`.
fn embedded(label: &str) -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let s = b.intern_iri("http://example.org/s").unwrap();
    let p = b.intern_iri("http://example.org/p").unwrap();
    let q = b.intern_iri("http://example.org/q").unwrap();
    let o = b.intern_iri("http://example.org/o").unwrap();
    let blank = b.intern_blank(label, BlankScope::DEFAULT).unwrap();
    let lit = b
        .intern_literal(RdfLiteral::typed(format!("[_:{label}, 42]"), LIST))
        .unwrap();
    b.push_quad(s, p, lit, None).unwrap();
    b.push_quad(blank, q, o, None).unwrap();
    b.freeze().unwrap()
}

prop_test! {
    #![prop_config(Config::with_cases(16))]

    /// A blank node embedded in a composite literal is rewritten with the node of
    /// the same label: across colliding composite and union sources, and when a
    /// delta reuses the embedded base blank.
    #[test]
    fn embedded_blanks_agree_over_every_view(label in 0u8..3, other in 0u8..3) {
        let (label, other) = (format!("b{label}"), format!("b{other}"));
        let base = embedded(&label);
        views_of(&base, &embedded(&other));

        let mut mutable = MutableDataset::new(base);
        mutable
            .insert(QuadValues {
                s: TermValue::Blank { label, scope: BlankScope::DEFAULT },
                p: iri("r"),
                o: iri("o2"),
                g: None,
            })
            .unwrap();
        let view = mutable.snapshot_view().unwrap();
        assert_generic_equals_concrete(&view, &mutable.freeze().unwrap(), true);
    }
}

/// A base configured with content addressing: a recognized content identifier, a
/// derivation link to its predecessor and a blank node.
fn content_addressed(hex: char) -> Arc<RdfDataset> {
    let scheme = ContentIdScheme::new("blake3:").unwrap();
    let mut b = RdfDatasetBuilder::with_content_addressing(
        scheme,
        Some("http://example.org/derivedFrom".into()),
    );
    let id = |c: char| format!("blake3:{}", c.to_string().repeat(64));
    let successor = b.intern_iri(&id(hex)).unwrap();
    let predecessor = b.intern_iri(&id('b')).unwrap();
    let p = b.intern_iri("http://example.org/p").unwrap();
    let derived = b.intern_iri("http://example.org/derivedFrom").unwrap();
    let blank = b.intern_blank("x", BlankScope::DEFAULT).unwrap();
    b.push_quad(successor, p, blank, None).unwrap();
    b.push_annotation(successor, derived, predecessor).unwrap();
    b.freeze().unwrap()
}

/// What content addressing the relabelled dataset resolves: every recognized
/// content identifier with the identifiers of its derivation predecessors.
fn addressing(ds: &RdfDataset) -> BTreeSet<(TermValue, Vec<u8>, Vec<TermValue>)> {
    ds.content_ids()
        .map(|(id, content)| {
            (
                ds.term_value(id),
                content.as_bytes().to_vec(),
                ds.predecessors(id)
                    .iter()
                    .map(|&p| ds.term_value(p))
                    .collect(),
            )
        })
        .collect()
}

/// The generic relabelling of a delta, composite or union over content-addressed
/// sources carries the configuration the materialized form carries.
#[test]
fn content_addressing_survives_relabelling_a_view() {
    let base = content_addressed('a');
    let other = content_addressed('c');
    let mut mutable = MutableDataset::new(base.clone());
    mutable
        .insert(QuadValues::triple(iri("x"), iri("p"), iri("y")))
        .unwrap();
    let delta = mutable.snapshot_view().unwrap();
    let delta_frozen = mutable.freeze().unwrap();
    let composite = CompositeDatasetView::new(vec![base, other], ViewLimits::default()).unwrap();
    let composite_frozen = composite.materialize().unwrap();
    let union = UnionDatasetView::new(
        &delta,
        &composite,
        (ScopeBinding::Independent, ScopeBinding::Independent),
        ViewLimits::default(),
    )
    .unwrap();
    let union_frozen = RdfDataset::union(&[&delta_frozen, &composite_frozen]).unwrap();

    fn same<D: DatasetView>(view: &D, frozen: &RdfDataset) {
        let generic = canonical_relabel_view(
            view,
            &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
        )
        .unwrap();
        let concrete = canonical_relabel(
            frozen,
            &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
        )
        .unwrap();
        assert!(
            concrete.content_ids().count() > 0,
            "the fixture must be content addressed for the comparison to mean anything"
        );
        assert_eq!(generic.content_id_scheme(), concrete.content_id_scheme());
        assert_eq!(addressing(&generic), addressing(&concrete));
        assert_eq!(surface(&generic), surface(&concrete));
    }
    same(&delta, &delta_frozen);
    same(&composite, &composite_frozen);
    same(&union, &union_frozen);
}

/// A view whose reads stop early reports the failure as the final item, and the
/// neighbouring view that reads fully reports none.
#[test]
fn flat_quads_report_a_failed_view_as_the_final_error() {
    let dataset = generated(7);
    let total = dataset.quad_count();
    assert!(total > 2);
    let failing = BudgetedView::new(dataset.clone(), 1);
    let rows: Vec<_> = flat_default_graph_quads_view(&failing).collect();
    assert!(matches!(rows.last(), Some(Err(TermLookupError::Read(_)))));
    assert_eq!(rows.iter().filter(|row| row.is_ok()).count(), 1);
    let whole = BudgetedView::new(dataset, total * 4);
    assert!(flat_default_graph_quads_view(&whole).all(|row| row.is_ok()));
}

/// An id that names a literal's datatype but is no IRI is refused as foreign by
/// both forms; the same view with its own datatypes succeeds.
#[test]
fn a_foreign_datatype_is_refused_and_a_neighbour_is_not() {
    let mut b = RdfDatasetBuilder::new();
    let s = b.intern_iri("http://example.org/s").unwrap();
    let p = b.intern_iri("http://example.org/p").unwrap();
    let o = b.intern_literal(RdfLiteral::simple("v")).unwrap();
    let blank = b.intern_blank("x", BlankScope::DEFAULT).unwrap();
    b.push_quad(s, p, o, None).unwrap();
    let inner = b.freeze().unwrap();
    let view = ForeignDatatypeView {
        inner,
        datatype: blank,
        foreign: true,
    };
    assert!(
        flat_default_graph_quads_view(&view)
            .any(|row| matches!(row, Err(TermLookupError::ForeignId)))
    );
    assert!(matches!(
        canonical_relabel_view(
            &view,
            &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None)
        ),
        Err(CanonError::SourceInconsistent)
    ));
    let own = ForeignDatatypeView {
        foreign: false,
        ..view
    };
    assert!(flat_default_graph_quads_view(&own).all(|row| row.is_ok()));
    canonical_relabel_view(
        &own,
        &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
    )
    .unwrap();
}

/// A view that holds no named graphs and cannot be asked about them relabels, and
/// the same contents in a dataset that does support named graphs relabel to the
/// same records.
#[test]
fn a_graph_free_view_relabels_like_its_neighbour() {
    let mut triples = purrdf_core::TripleDatasetBuilder::default();
    let p = triples.intern_iri("http://example.org/p").unwrap();
    let mut quads = RdfDatasetBuilder::new();
    let q = quads.intern_iri("http://example.org/p").unwrap();
    for label in ["a", "b", "c"] {
        let s = triples.intern_blank(label, BlankScope::DEFAULT).unwrap();
        let o = triples.intern_iri("http://example.org/o").unwrap();
        triples.push_triple(s, p, o).unwrap();
        let s = quads.intern_blank(label, BlankScope::DEFAULT).unwrap();
        let o = quads.intern_iri("http://example.org/o").unwrap();
        quads.push_quad(s, q, o, None).unwrap();
    }
    let triples = triples.freeze().unwrap();
    let read = triples.read().unwrap();
    assert!(!read.supports_named_graphs());
    let neighbour = quads.freeze().unwrap();
    assert!(neighbour.supports_named_graphs());
    let graph_free = canonical_relabel_view(
        &read,
        &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
    )
    .expect("a graph-free view relabels");
    let with_graphs = canonical_relabel(
        &neighbour,
        &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
    )
    .unwrap();
    assert_eq!(surface(&graph_free), surface(&with_graphs));

    // The whole-dataset canonical identity of the graph-free view is the identity
    // of the same contents materialized.
    let materialized = purrdf_core::dataset_from_view(&read).unwrap();
    assert_eq!(
        try_canonical_digest_view(
            &read,
            &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None)
        )
        .unwrap(),
        try_canonical_digest_view(
            &*materialized,
            &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None)
        )
        .unwrap()
    );
    // A graph-scoped request names a graph, which the graph-free view refuses.
    assert!(matches!(
        purrdf_core::try_graph_digest_view(
            &read,
            "http://example.org/g",
            &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None)
        ),
        Err(CanonError::Read(
            purrdf_core::TripleReadError::NamedGraphsUnsupported
        ))
    ));
}
