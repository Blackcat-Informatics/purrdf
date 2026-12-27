// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Finite page workloads through the native query entry. The fixture emits
//! padded subject IRIs in order and a seeded permutation of integer objects.
//! Allocation sampling holds the answer live and precedes timed iterations.

use purrdf_core::{RdfDatasetBuilder, RdfLiteral, SparqlEngine, SparqlRequest, SparqlResult};
use purrdf_sparql_eval::NativeSparqlEngine;
use purrdf_testkit::bench::{Bench, Throughput, bench_group, bench_main};
use purrdf_testkit::rng::permute;
use thin_rust_alloc_probe::{CountingAllocator, WholeProcessWindow};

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

fn operator_costs(bench: &mut Bench) {
    let mut group = bench.benchmark_group("operators");
    group.sample_size(10);
    let mut builder = RdfDatasetBuilder::new();
    let score = builder.intern_iri("https://example.org/score").unwrap();
    let item = builder.intern_iri("https://example.org/item").unwrap();
    let ranks = permute(&(0..1024).collect::<Vec<_>>(), 0x5757_1200);
    for (i, rank) in ranks.into_iter().enumerate() {
        let subject = builder
            .intern_iri(&format!("https://example.org/{i:07}"))
            .unwrap();
        let key = builder
            .intern_literal(RdfLiteral::typed(
                rank.to_string(),
                purrdf_xsd::datatype::XSD_INTEGER,
            ))
            .unwrap();
        builder.push_quad(subject, score, key, None).unwrap();
        for j in 0..64 {
            let object = builder
                .intern_iri(&format!("https://example.org/item/{j:02}"))
                .unwrap();
            builder.push_quad(subject, item, object, None).unwrap();
        }
    }
    let dataset = builder.freeze().unwrap();
    let engine = NativeSparqlEngine::new();
    let body = "?row <https://example.org/score> ?key . ?row <https://example.org/item> ?item";
    let wide = "BIND(?item AS ?i) BIND(?item AS ?j) BIND(?item AS ?k) BIND(?item AS ?l)";
    for (name, select, extra, tail, count) in [
        ("driver_rank", "*", "", "ORDER BY ?key LIMIT 10", 10),
        (
            "joined_rank",
            "*",
            "",
            "ORDER BY ?item DESC(?key) LIMIT 100",
            100,
        ),
        (
            "duplicate",
            "?row",
            "",
            "ORDER BY STRLEN(STR(?key)) DESC(?row) LIMIT 10 OFFSET 20",
            10,
        ),
        (
            "project",
            "?item",
            "",
            "ORDER BY ?key ?item LIMIT 10 OFFSET 64000",
            10,
        ),
        (
            "group",
            "?item ?i ?j ?k ?l (COUNT(*) AS ?count)",
            wide,
            "GROUP BY ?item ?i ?j ?k ?l",
            64,
        ),
        (
            "distinct",
            "DISTINCT ?row ?item ?i ?j ?k ?l",
            wide,
            "LIMIT 100",
            100,
        ),
        (
            "distinct_repeated",
            "DISTINCT ?item ?i ?j ?k ?l",
            wide,
            "",
            64,
        ),
        ("filter", "?item", "FILTER(?key > 1000)", "", 23 * 64),
    ] {
        let query = format!("SELECT {select} WHERE {{ {body} {extra} }} {tail}");
        let run = || {
            let SparqlResult::Solutions { rows, .. } = engine
                .query(
                    &dataset,
                    SparqlRequest {
                        query: &query,
                        base_iri: None,
                        substitutions: &[],
                    },
                )
                .unwrap()
            else {
                panic!("SELECT results")
            };
            rows
        };
        let mut sampled = false;
        group.bench_function(name, |b| {
            if !sampled {
                let expected = run();
                assert_eq!(expected.len(), count);
                let window = WholeProcessWindow::open();
                let answer = run();
                let stats = window.close();
                assert_eq!(answer, expected);
                eprintln!("{name} {stats:?}");
                sampled = true;
            }
            b.iter(run);
        });
    }
}

#[path = "order_window/selection.rs"]
mod selection;
bench_group!(benches, order_window, selection::compare, operator_costs);
bench_main!(benches);
