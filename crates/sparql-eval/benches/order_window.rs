// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Finite page workloads through the native query entry. The fixture emits
//! padded subject IRIs in order and a seeded permutation of integer objects.
//! Allocation sampling holds the answer live and precedes timed iterations.

use purrdf_alloc_probe::{CountingAllocator, WholeProcessWindow};
use purrdf_core::{RdfDatasetBuilder, RdfLiteral, SparqlEngine, SparqlRequest, SparqlResult};
use purrdf_sparql_eval::NativeSparqlEngine;
use purrdf_testkit::bench::{Bench, Throughput, bench_group, bench_main};
use purrdf_testkit::rng::permute;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

const PATTERN: &str = "?row <https://example.org/rank> ?key";
const WIDE: &str = "BIND(?key AS ?a) BIND(?row AS ?b) BIND(?key AS ?c)
    BIND(?row AS ?d) BIND(?key AS ?e) BIND(?row AS ?f)";

fn cases(rows: usize) -> Vec<(&'static str, &'static str, usize, usize)> {
    let mut cases = vec![
        ("random", "?key", 100, 0),
        ("ascending", "?row", 1, 0),
        ("descending", "DESC(?row)", 10, 0),
        ("duplicates", "STRLEN(STR(?key)) DESC(?row)", 10, 20),
        ("deep", "?key", 10, rows - 20),
    ];
    if rows <= 100_000 {
        cases.extend([
            ("wide", "DESC(?key) ?row ?a ?b ?c ?d ?e ?f", 100, 20),
            ("expensive", "SHA256(STR(?row))", 10, 0),
            (
                "skew",
                "IF(?key < {cutoff}, 0, ?key) ?row ?key DESC(?row)",
                100,
                rows / 2,
            ),
            ("near_full", "?key", rows - 1, 0),
        ]);
    }
    if rows >= 10_000 {
        cases.push(("random", "?key", 1000, 0));
    }
    if rows >= 100_000 {
        cases.push(("random", "?key", 10_000, 0));
    }
    cases
}

fn order_window(bench: &mut Bench) {
    let mut group = bench.benchmark_group("order_window");
    group.sample_size(10);
    for rows in [1000, 10_000, 100_000, 1_000_000] {
        let mut builder = RdfDatasetBuilder::new();
        let predicate = builder.intern_iri("https://example.org/rank").unwrap();
        let ranks = permute(&(0..rows).collect::<Vec<_>>(), 0x5757_1200);
        for (index, rank) in ranks.into_iter().enumerate() {
            let subject = builder
                .intern_iri(&format!("https://example.org/{index:07}"))
                .unwrap();
            let object = builder
                .intern_literal(RdfLiteral::typed(
                    rank.to_string(),
                    purrdf_xsd::datatype::XSD_INTEGER,
                ))
                .unwrap();
            builder.push_quad(subject, predicate, object, None).unwrap();
        }
        let dataset = builder.freeze().unwrap();
        let engine = NativeSparqlEngine::new();
        let run = |query: &str| {
            let result = engine
                .query(
                    &dataset,
                    SparqlRequest {
                        query,
                        base_iri: None,
                        substitutions: &[],
                    },
                )
                .unwrap();
            let SparqlResult::Solutions { rows, .. } = result else {
                panic!("expected SELECT rows")
            };
            rows
        };
        group.throughput(Throughput::Elements(rows as u64));
        for (shape, order, limit, offset) in cases(rows) {
            let extra = if shape == "wide" { WIDE } else { "" };
            let order = order.replace("{cutoff}", &(rows * 9 / 10).to_string());
            let query = format!(
                "SELECT * WHERE {{ {PATTERN} {extra} }} ORDER BY {order} LIMIT {limit} OFFSET {offset}"
            );
            let id = format!("{shape}_{rows}_{limit}_{offset}");
            let mut sampled = false;
            group.bench_function(&id, |b| {
                if !sampled {
                    assert_eq!(run(&query).len(), limit);
                    let window = WholeProcessWindow::open();
                    let answer = run(&query);
                    let stats = window.close();
                    assert_eq!(answer.len(), limit);
                    eprintln!("{id} {stats:?}");
                    sampled = true;
                }
                b.iter(|| run(&query));
            });
        }
    }
}

#[path = "order_window/selection.rs"]
mod selection;
bench_group!(benches, order_window, selection::compare);
bench_main!(benches);
