// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

// Bench targets are not public API, so the workspace `missing_docs` lint is
// not asked of their items.
#![allow(missing_docs)]

//! What a rule set costs over a base graph it reads little of: the rule store holds
//! only the rows a rule body reads, and the frozen base graph answers for the others.
//!
//! * `validate_plain/<n>` — `engine::validate_dataset` of one property shape over a
//!   chain of `n` triples, without a rules regime.
//! * `validate_rules/<n>` — the same validation under `sh:entailment
//!   sh:RulesEntailment` with one rule whose `WHERE` is empty. No rule body reads the
//!   base graph, so the difference from `validate_plain` is the cost of the regime.
//! * `derive_new/<n>` — `srl::infer` over a graph of about `n` triples of which one in
//!   ten is a `:key` row, the only rows the rule reads. Joining them on the key derives
//!   nine tenths of `n` triples, none of them in the base graph.
//! * `derive_known/<n>` — the same join, where the base graph holds every derived
//!   triple: each candidate is answered by the base graph and nothing is inferred.
//!
//! Each workload is first run once in a whole-process allocation window and reported as
//! `[rules_base_load] <case>/<n>: <counts>`, then timed. Inputs are parsed outside both.
//!
//! Report-only, `cargo bench -p purrdf-shapes --bench rules_base_load` (the `make bench`
//! lane) — excluded from `make check`. No figure is asserted; the answers are.

use std::fmt::Write as _;
use std::sync::Arc;

use purrdf_rdf::RdfDataset;
use purrdf_shapes::engine::{parse_shapes, validate_dataset};
use purrdf_shapes::srl::{self, InferOptions};
use purrdf_shapes::text_ingest::parse_ntriples_to_dataset;
use purrdf_testkit::bench::{Bench, BenchmarkId, Throughput, bench_group, bench_main, black_box};
use thin_rust_alloc_probe::{CountingAllocator, whole_process_report};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// Base graph sizes.
const TRIPLES: &[usize] = &[100_000, 300_000];

/// Subjects sharing one key, and so the triples derived per `:key` row.
const SHARING: usize = 9;

const SHAPE: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://example.org/ns#> .
ex:Shape a sh:NodeShape ; sh:targetNode ex:0 ; sh:property [ sh:path ex:p ; sh:minCount 1 ] .
";

const REGIME: &str = r#"ex:shapes sh:entailment sh:RulesEntailment .
ex:Rule a sh:SPARQLRule ;
  sh:construct "CONSTRUCT { <http://example.org/ns#a> <http://example.org/ns#b> true } WHERE { }" .
"#;

const DERIVE_NEW: &str = "PREFIX : <http://example.org/ns#>
RULE { ?s :peer ?t } WHERE { ?s :key ?k . ?t :key ?k }
";

const DERIVE_KNOWN: &str = "PREFIX : <http://example.org/ns#>
RULE { ?s :near ?t } WHERE { ?s :key ?k . ?t :key ?k }
";

/// The chain `0 p 1 . 1 p 2 . …` of `triples` links.
fn chain(triples: usize) -> Arc<RdfDataset> {
    let mut text = String::new();
    for index in 0..triples {
        writeln!(
            text,
            "<http://example.org/ns#{index}> <http://example.org/ns#p> <http://example.org/ns#{}> .",
            index + 1
        )
        .expect("write to String");
    }
    parse_ntriples_to_dataset(&text).expect("the chain parses")
}

/// Groups of [`SHARING`] subjects, each with its group's `:key` and a `:near` triple to
/// every subject of the group, and the number of `:near` triples.
fn groups(triples: usize) -> (Arc<RdfDataset>, usize) {
    let count = triples / (SHARING * (SHARING + 1));
    let mut text = String::new();
    for group in 0..count {
        for s in 0..SHARING {
            let subject = group * SHARING + s;
            writeln!(
                text,
                "<http://example.org/ns#n{subject}> <http://example.org/ns#key> <http://example.org/ns#k{group}> ."
            )
            .expect("write to String");
            for t in 0..SHARING {
                writeln!(
                    text,
                    "<http://example.org/ns#n{subject}> <http://example.org/ns#near> <http://example.org/ns#n{}> .",
                    group * SHARING + t
                )
                .expect("write to String");
            }
        }
    }
    let data = parse_ntriples_to_dataset(&text).expect("the groups parse");
    (data, count * SHARING * SHARING)
}

/// Report the allocations of one run of `run`, then time it.
fn measure(c: &mut Bench, case: &str, triples: usize, run: impl Fn()) {
    // The default pool's workers exist before the window opens.
    purrdf_par::broadcast(|_| ()).expect("broadcast runs from outside every plan");
    let ((), counts) = whole_process_report(&run);
    println!("[rules_base_load] {case}/{triples}: {counts}");
    let mut group = c.benchmark_group(format!("rules_base_load/{case}"));
    group.sample_size(10);
    group.throughput(Throughput::Elements(triples as u64));
    group.bench_function(BenchmarkId::from_parameter(triples), |b| b.iter(&run));
    group.finish();
}

fn bench_validate(c: &mut Bench) {
    let plain = parse_shapes(SHAPE, None).expect("the shape parses");
    let rules = parse_shapes(&format!("{SHAPE}{REGIME}"), None).expect("the shapes parse");
    for &triples in TRIPLES {
        let data = chain(triples);
        for (case, shapes) in [("validate_plain", &plain), ("validate_rules", &rules)] {
            measure(c, case, triples, || {
                let report = validate_dataset(black_box(&data), shapes).expect("validates");
                assert!(report.results.is_empty(), "the chain conforms");
            });
        }
    }
}

fn bench_derive(c: &mut Bench) {
    let new = srl::parse_and_check(DERIVE_NEW, None).expect("checks");
    let known = srl::parse_and_check(DERIVE_KNOWN, None).expect("checks");
    for &triples in TRIPLES {
        let (data, pairs) = groups(triples);
        for (case, document, inferred) in [("derive_new", &new, pairs), ("derive_known", &known, 0)]
        {
            measure(c, case, triples, || {
                let inference = srl::infer(document, black_box(&data), &InferOptions::default())
                    .expect("evaluates under the default limits");
                assert_eq!(inference.inferred().len(), inferred);
            });
        }
    }
}

bench_group!(benches, bench_validate, bench_derive);
bench_main!(benches);
