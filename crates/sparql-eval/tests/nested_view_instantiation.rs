// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Deeply nested view types compile through every parallel row path.
//!
//! A downstream store nests its view type many layers deep (an index over a
//! claim view over a store handle behind shared pointers). Each closure the
//! evaluator hands to the ordered chunk workers names that view, so the trait
//! solver evaluates the whole chain `par_chunk_try_map_*` -> the pool bridge ->
//! `StackJob: Job` once per distinct closure type. If the evaluator adds
//! closure layers around a worker, this target stops compiling under the
//! default recursion limit (this file deliberately sets none) before any
//! assertion runs.
//!
//! The three evaluator paths are the Cartesian drain (`par_chunk_try_map_init`),
//! the grouped aggregate kernel (`par_loop_try_map_owned` into
//! `par_chunk_try_map_owned`) and the same-term FILTER selection
//! (`par_chunk_try_map_slice`).

use std::sync::Arc;

use purrdf_core::{
    DatasetView, GraphMatch, QuadIds, RdfDataset, RdfDatasetBuilder, RdfStoreCapabilities,
    SparqlResult, TermValue,
};
use purrdf_sparql_eval::{NativeSparqlEngine, QueryOptions};

/// One layer of a composed view: it answers every read through the view it wraps.
struct Layer<D>(D);

impl<D: DatasetView> DatasetView for Layer<D> {
    type Id = D::Id;
    type ReadError = D::ReadError;
    type TermGuard<'a>
        = D::TermGuard<'a>
    where
        Self: 'a;
    type ProbePlan = ();

    fn quads(&self) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        let boxed: Box<dyn Iterator<Item = QuadIds<Self::Id>> + '_> = Box::new(self.0.quads());
        boxed
    }
    fn resolve(&self, id: Self::Id) -> Result<Self::TermGuard<'_>, Self::ReadError> {
        self.0.resolve(id)
    }
    fn term_id_by_value(&self, value: &TermValue) -> Result<Option<Self::Id>, Self::ReadError> {
        self.0.term_id_by_value(value)
    }
    fn capabilities(&self) -> RdfStoreCapabilities {
        self.0.capabilities()
    }
    fn term_count(&self) -> u64 {
        self.0.term_count()
    }
    fn probe_plan(&self, _s: bool, _p: bool, _o: bool, _g: GraphMatch<Self::Id>) {}
    fn quads_for_pattern_with_plan(
        &self,
        _plan: &(),
        s: Option<Self::Id>,
        p: Option<Self::Id>,
        o: Option<Self::Id>,
        g: GraphMatch<Self::Id>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        let boxed: Box<dyn Iterator<Item = QuadIds<Self::Id>> + '_> =
            Box::new(self.0.quads_for_pattern(s, p, o, g));
        boxed
    }
}

macro_rules! nest {
    ($inner:ty;) => { $inner };
    ($inner:ty; _ $($rest:tt)*) => { Layer<nest!($inner; $($rest)*)> };
}

macro_rules! wrap {
    ($inner:expr;) => { $inner };
    ($inner:expr; _ $($rest:tt)*) => { Layer(wrap!($inner; $($rest)*)) };
}

/// Layers over the resident dataset; each layer nests the view type once more
/// inside every worker closure.
type DeepView = nest!(Arc<RdfDataset>; _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _);

fn deep_view() -> DeepView {
    let mut b = RdfDatasetBuilder::new();
    let p = b.intern_iri("https://example.org/p").unwrap();
    for i in 0..4 {
        let s = b.intern_iri(&format!("https://example.org/s{i}")).unwrap();
        let o = b.intern_iri(&format!("https://example.org/o{i}")).unwrap();
        b.push_quad(s, p, o, None).unwrap();
    }
    wrap!(b.freeze().unwrap(); _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _ _)
}

fn rows(result: SparqlResult) -> usize {
    let SparqlResult::Solutions { rows, .. } = result else {
        panic!("SELECT queries return solution sequences")
    };
    rows.len()
}

/// Nested views answer the Cartesian, grouped and same-term FILTER paths exactly
/// as the resident dataset does.
#[test]
fn deeply_nested_view_types_instantiate_every_parallel_row_path() {
    let view = deep_view();
    let engine = NativeSparqlEngine::new();
    let cases = [
        ("SELECT ?a ?b WHERE { ?a ex:p ?x . ?b ex:p ?y }", 16),
        (
            "SELECT ?s (COUNT(?o) AS ?n) WHERE { ?s ex:p ?o } GROUP BY ?s",
            4,
        ),
        (
            "SELECT ?s WHERE { ?s ex:p ?o FILTER(sameTerm(?s, ex:s1)) }",
            1,
        ),
    ];
    for (query, expected) in cases {
        let plan = engine
            .prepare_query(&format!("PREFIX ex: <https://example.org/> {query}"), None)
            .unwrap();
        let actual = engine
            .query_prepared_view(&view, &plan, &[], &QueryOptions::EMPTY)
            .unwrap();
        assert_eq!(rows(actual), expected, "{query}");
    }
}
