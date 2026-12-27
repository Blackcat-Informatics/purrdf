// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! What a row loop allocates as the evaluation around it grows. This binary has one test
//! and its own allocator, so no other test runs inside its whole-process windows.

#![cfg(not(target_arch = "wasm32"))]

use std::sync::Arc;

use purrdf_core::{
    BlankScope, RdfDataset, RdfDatasetBuilder, RdfLiteral, SparqlRequest, SparqlResult,
};
use purrdf_sparql_eval::{GovernedOutcome, NativeSparqlEngine, QueryGovernors, QueryOptions};
use thin_rust_alloc_probe::{CountingAllocator, WholeProcessWindow};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// `graphs` named graphs, each with `rows` labelled blank subjects that share one kind.
fn dataset(graphs: usize, rows: usize) -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    let label = builder.intern_iri("http://example.org/label").unwrap();
    let kind = builder.intern_iri("http://example.org/kind").unwrap();
    let thing = builder.intern_iri("http://example.org/Thing").unwrap();
    for graph in 0..graphs {
        let name = builder
            .intern_iri(&format!("http://example.org/g{graph}"))
            .unwrap();
        for row in 0..rows {
            let subject = builder
                .intern_blank(&format!("s{graph}x{row}"), BlankScope::DEFAULT)
                .unwrap();
            let text = builder
                .intern_literal(RdfLiteral {
                    lexical_form: format!("text {graph}-{row}"),
                    datatype: None,
                    language: Some("en".into()),
                    direction: None,
                })
                .unwrap();
            builder.push_quad(subject, label, text, Some(name)).unwrap();
            builder.push_quad(subject, kind, thing, Some(name)).unwrap();
        }
    }
    builder.freeze().expect("a dataset")
}

/// The allocations and the bytes they request in one evaluation of `body` inside
/// `GRAPH ?g`, which answers `expected` rows.
fn requested(dataset: &Arc<RdfDataset>, body: &str, governed: bool, expected: usize) -> [u64; 2] {
    let query = format!(
        "PREFIX ex: <http://example.org/> SELECT * WHERE {{ GRAPH ?g {{ SELECT (STR(?o) AS ?text) WHERE {{ {body} }} }} }}"
    );
    let request = SparqlRequest {
        query: &query,
        base_iri: None,
        substitutions: &[],
    };
    let engine = NativeSparqlEngine::new();
    let window = WholeProcessWindow::open();
    let result = if governed {
        let outcome = engine
            .query_governed(
                dataset,
                request,
                &QueryOptions::EMPTY,
                &QueryGovernors::METERED,
            )
            .expect("answers");
        let GovernedOutcome::Complete { result, .. } = outcome else {
            panic!("a metered query completes: {body}");
        };
        result
    } else {
        engine
            .query_with_options_view(dataset.as_ref(), request, &QueryOptions::EMPTY)
            .expect("answers")
    };
    let measured = window.close();
    let SparqlResult::Solutions { rows, .. } = result else {
        panic!("a SELECT answers solutions");
    };
    assert_eq!(rows.len(), expected, "{body}");
    [measured.allocations, measured.requested_bytes]
}

/// A row loop costs what its own rows cost, however many loops ran before it and however
/// many values the evaluation computed for them. `GRAPH ?g` runs its body's loops once for
/// each graph, and every graph here leaves computed values, `EXISTS` answers or blank
/// labels behind. A loop that copies any of them per run makes the allocations or bytes for
/// each graph grow with the number of graphs. A worker records a new blank label when it
/// builds a triple term over a data blank node after `BNODE` ran.
///
/// One row in each graph covers the loops one worker runs; the larger bodies cover loops
/// the pool splits.
#[test]
fn row_loop_allocations_per_graph_do_not_grow_with_the_number_of_graphs() {
    const BLANK_LABELS: &str =
        "?s ex:label ?o BIND(BNODE() AS ?b) FILTER(ISTRIPLE(TRIPLE(?s, ex:p, ?o)))";
    const ONE_WORKER: &[&str] = &[
        "?s ex:label ?o",
        "?s ex:label ?o FILTER(LANG(?o) != '')",
        "?s ex:label ?o FILTER(SAMETERM(?o, ?o))",
        "?s ex:label ?o BIND(STRLEN(?o) AS ?n)",
        "?s ex:label ?o OPTIONAL { ?s ex:kind ?k FILTER(LANG(?o) != '') }",
        "SELECT (MAX(?l) AS ?o) WHERE { ?s ex:label ?l } GROUP BY ?s",
        "{ ?s ex:label ?o } UNION { ?s ex:missing ?o }",
        "{ ?s ex:label ?o } UNION { ?s ex:missing ?o } ?s ex:kind ?k",
        "{ ?s ex:label ?o FILTER EXISTS { ?s ex:kind ?k FILTER(?k != ?o) } } OPTIONAL { ?s ex:kind ?k FILTER(LANG(?o) != '') }",
        BLANK_LABELS,
    ];
    const SPLIT: &[&str] = &[
        BLANK_LABELS,
        "?s ex:label ?o FILTER(LANG(?o) != '')",
        "?s ex:label ?o BIND(CONCAT(?o, '!') AS ?n)",
        "?s ex:label ?o OPTIONAL { ?s ex:kind ?k FILTER(LANG(?o) != '') }",
        "?s ex:label ?o OPTIONAL { ?s ex:kind ?k }",
        "SELECT (MAX(?l) AS ?o) WHERE { ?s ex:label ?l } GROUP BY ?s",
    ];
    // One more row than a loop keeps on one worker.
    const SPLIT_ROWS: usize = 1_025;

    // A fixed pool fixes the chunk plan, and with it the count.
    let pool = purrdf_par::Pool::builder()
        .threads(2)
        .build()
        .expect("a pool");
    let mut grown = Vec::new();
    for (bodies, rows, few, many) in [(ONE_WORKER, 1, 250, 1_000), (SPLIT, SPLIT_ROWS, 3, 12)] {
        let small = dataset(few, rows);
        let large = dataset(many, rows);
        for body in bodies {
            for governed in [false, true] {
                let per_graph = |dataset: &Arc<RdfDataset>, graphs: usize| {
                    pool.install(|| requested(dataset, body, governed, graphs * rows))
                        .expect("the pool is installed from outside every pool")
                        .map(|total| total / graphs as u64)
                };
                let before = per_graph(&small, few);
                let after = per_graph(&large, many);
                if after
                    .iter()
                    .zip(before)
                    .any(|(after, before)| after * 2 > before * 3)
                {
                    grown.push(format!(
                        "{before:?} at {few} graphs, {after:?} at {many}, {rows} rows each, governed {governed}: {body}"
                    ));
                }
            }
        }
    }
    assert!(
        grown.is_empty(),
        "allocations and bytes for each graph grow:\n{}",
        grown.join("\n")
    );
}
