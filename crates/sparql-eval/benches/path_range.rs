// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

#![allow(missing_docs)]

//! Property-path regression benchmarks.
//!
//! `path_range/large_exact_coprime_cycles` powers a large exact range. The start node
//! fans into cycles of pairwise-coprime lengths. Their combined frontier period is the
//! product of those lengths, while the binary-power evaluator is bounded by graph nodes
//! and the 32 bits of the range exponent.
//!
//! `path_endpoints` reads part trees through `partOf+` with a constant start, alone and
//! beside a triple pattern, with a start or an end that another pattern binds to one node,
//! and with every start or end bound. The first four follow the answer and must not grow
//! with the dataset.

use std::sync::Arc;

use purrdf_core::{RdfDataset, RdfDatasetBuilder, SparqlEngine, SparqlRequest, SparqlResult};
use purrdf_sparql_eval::NativeSparqlEngine;
use purrdf_testkit::bench::{Bench, BenchmarkId, bench_group, bench_main};

#[path = "../tests/support/mod.rs"]
mod support;

const EX: &str = "https://example.org/";
const CYCLE_LENGTHS: &[usize] = &[5, 7, 11, 13, 17];
const QUERY: &str = "SELECT ?o WHERE { \
    <https://example.org/a> <https://example.org/p>{4000000000} ?o \
}";

fn coprime_cycle_dataset() -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    let start = builder.intern_iri(&format!("{EX}a")).unwrap();
    let predicate = builder.intern_iri(&format!("{EX}p")).unwrap();

    for (cycle, &length) in CYCLE_LENGTHS.iter().enumerate() {
        let nodes: Vec<_> = (0..length)
            .map(|index| {
                builder
                    .intern_iri(&format!("{EX}c{cycle}_{index}"))
                    .unwrap()
            })
            .collect();
        builder.push_quad(start, predicate, nodes[0], None).unwrap();
        for index in 0..length {
            builder
                .push_quad(nodes[index], predicate, nodes[(index + 1) % length], None)
                .unwrap();
        }
    }

    builder.freeze().expect("freeze coprime-cycle dataset")
}

fn run(engine: &NativeSparqlEngine, dataset: &Arc<RdfDataset>, query: &str) -> usize {
    let result = engine
        .query(
            dataset,
            SparqlRequest {
                query,
                base_iri: None,
                substitutions: &[],
            },
        )
        .expect("the path query evaluates");
    match result {
        SparqlResult::Solutions { rows, .. } => rows.len(),
        SparqlResult::Boolean(_) | SparqlResult::Graph(_) => 0,
    }
}

fn bench_path_range(c: &mut Bench) {
    let dataset = coprime_cycle_dataset();
    let engine = NativeSparqlEngine::new();
    assert_eq!(run(&engine, &dataset, QUERY), CYCLE_LENGTHS.len());

    c.bench_function("path_range/large_exact_coprime_cycles", |bencher| {
        bencher.iter(|| std::hint::black_box(run(&engine, &dataset, QUERY)));
    });
}

fn bench_path_endpoints(c: &mut Bench) {
    let engine = NativeSparqlEngine::new();
    let mut group = c.benchmark_group("path_endpoints");
    for count in [2_000, 20_000] {
        let dataset = support::part_trees(count);
        // Every tree has 999 parts below its root, at depths one, two and three.
        let whole = count / 1000 * (10 + 2 * 100 + 3 * 889);
        for (name, body, rows) in [
            ("constant_start", "ex:part1999 ex:partOf+ ?x", 3),
            (
                "constant_start_with_pattern",
                "ex:part1999 ex:partOf+ ?x . ?x ex:tag ?t",
                3,
            ),
            (
                "bound_start",
                "?s ex:tag \"TAG-1999\" . ?s ex:partOf+ ?x",
                3,
            ),
            ("bound_end", "?x ex:tag \"TAG-1019\" . ?s ex:partOf+ ?x", 10),
            (
                "every_start_bound",
                "?s ex:tag ?t . ?s ex:partOf+ ?x",
                whole,
            ),
            ("every_end_bound", "?x ex:tag ?t . ?s ex:partOf+ ?x", whole),
        ] {
            let query = format!("PREFIX ex: <{}>\nSELECT * WHERE {{ {body} }}", support::EX);
            assert_eq!(run(&engine, &dataset, &query), rows, "{name}");
            group.bench_with_input(BenchmarkId::new(name, count), &query, |bencher, query| {
                bencher.iter(|| std::hint::black_box(run(&engine, &dataset, query)));
            });
        }
    }
    // One below a power of two, repeated starts used to fill the buffer
    // after each compaction. All those starts also lead to one shared end.
    for count in [4_095, 16_383, 100_000] {
        let dataset = support::local_dataset(
            (0..count).map(|i| (format!("leaf{i}"), "next", "hub".to_owned())),
        );
        for (name, driver, rows) in [
            ("shared_end", "VALUES ?x { ex:hub }", count),
            (
                "repeated_starts",
                "{ ?s ex:next ex:hub } UNION { ?s ex:next ex:hub } \
                 UNION { ?s ex:next ex:hub } UNION { ?s ex:next ex:hub }",
                4 * count,
            ),
        ] {
            let query = format!(
                "PREFIX ex: <{}> SELECT * WHERE {{ {driver} ?s ex:next+ ?x }}",
                support::EX
            );
            assert_eq!(run(&engine, &dataset, &query), rows, "{name}");
            group.bench_with_input(BenchmarkId::new(name, count), &query, |bencher, query| {
                bencher.iter(|| std::hint::black_box(run(&engine, &dataset, query)));
            });
        }
    }
    group.finish();
}

bench_group!(benches, bench_path_range, bench_path_endpoints);
bench_main!(benches);
