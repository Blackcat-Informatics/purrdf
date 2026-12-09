// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The view-generic flat quads, canonical relabelling and union equal the forms
//! over a dataset of the same contents, for a plain dataset, a delta view and a
//! composite view, with no materialized copy on the generic path.

use std::collections::BTreeSet;
use std::sync::Arc;

use purrdf_core::term_fixture::iri;
use purrdf_core::{
    BlankScope, CANON_CORPUS_POLICY, CanonError, CanonicalizationControl, CompositeDatasetView,
    DatasetMut, DatasetView, MutableDataset, QuadIds, QuadValues, RdfDataset, RdfDatasetBuilder,
    ScopeBinding, SearchPolicy, TermId, TermValue, UnionDatasetView, ViewLimits, canonical_relabel,
    canonical_relabel_view, flat_default_graph_quads_view, try_canonical_digest_view,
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

fn build(spec: &Spec, salt: &str) -> Arc<RdfDataset> {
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
            b.intern_blank(&format!("{salt}b{n}"), BlankScope::DEFAULT)
                .unwrap(),
        );
    }
    let inner = b.intern_triple(nodes[0], predicates[0], nodes[4]).unwrap();
    nodes.push(inner);
    let graphs = [
        b.intern_iri("http://example.org/g0").unwrap(),
        b.intern_iri("http://example.org/g1").unwrap(),
        b.intern_blank(&format!("{salt}gb"), BlankScope::DEFAULT)
            .unwrap(),
        b.intern_blank(&format!("{salt}gc"), BlankScope::DEFAULT)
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

/// Assert that the generic forms over `view` equal the concrete forms over the
/// dataset `materialized` holding the same contents.
fn assert_generic_equals_concrete<D: DatasetView<ReadError = std::convert::Infallible>>(
    view: &D,
    materialized: &RdfDataset,
) {
    assert_eq!(flat(view), {
        let mut rows: Vec<_> = materialized.flat_default_graph_quads().collect();
        rows.sort();
        rows
    });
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
    /// concrete entries (the concrete entries delegate), in order and in term ids.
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
        assert_generic_equals_concrete(&view, &frozen);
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
        assert_generic_equals_concrete(&view, &frozen);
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
