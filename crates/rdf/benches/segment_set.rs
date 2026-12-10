// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

// Bench entry points are private measurement tooling, not API.
#![allow(missing_docs)]

//! Report-only cost of querying a set of GTS v2 segment files through
//! `SegmentSetIndex`, against materializing the whole set resident first.
//!
//! `cargo bench -p purrdf-rdf --bench segment_set`. The set is 64 segments of
//! 2,000 quads each. Every lazy row starts from the persisted index bytes and the
//! segment bytes, so it pays the index decode, the open and the decode of each
//! segment the query touches; every resident row pays the decode of all 64
//! segments before the same query. `open_index` isolates the open, which reads no
//! segment. The `*_opened_set` rows query a set opened once and already queried,
//! the steady state of a consumer that keeps the set; a materialized segment stays
//! resident after its first use. Asserts no magnitude; the two sides are checked to agree on the answer
//! before timing.

use std::sync::Arc;

use purrdf_core::{PagedQueryLimits, SparqlRequest, SparqlResult};
use purrdf_gts::v2::{Line, RdfFold, ReadCapacity, SegmentWriter, Term};
use purrdf_rdf::gts::{SegmentSetIndex, SegmentSource, read_gts_dataset};
use purrdf_sparql_eval::{NativeSparqlEngine, QueryOptions};
use purrdf_testkit::bench::{Bench, Throughput, bench_group, bench_main, black_box};

const SEGMENTS: usize = 64;
const QUADS: usize = 2_000;
const PREFIX: &str = "PREFIX ex: <https://example.org/>\n";
const BOUND: &str = "SELECT ?o WHERE { ex:s37_5 ex:p ?o }";
const SCAN: &str = "SELECT (COUNT(*) AS ?n) WHERE { ?s ex:p ?o }";

struct Shared(Arc<Vec<Vec<u8>>>);

impl SegmentSource for Shared {
    fn segment(
        &self,
        ordinal: u64,
    ) -> Result<std::borrow::Cow<'_, [u8]>, Box<dyn std::error::Error + Send + Sync>> {
        self.0.segment(ordinal)
    }
}

fn segment(index: usize) -> Vec<u8> {
    let mut fold = RdfFold::default();
    let p = fold
        .intern_term(Term::Iri("https://example.org/p".into()))
        .unwrap();
    for row in 0..QUADS {
        let s = fold
            .intern_term(Term::Iri(
                format!("https://example.org/s{index}_{row}").into(),
            ))
            .unwrap();
        let o = fold
            .intern_term(Term::Iri(
                format!("https://example.org/o{}", row % 97).into(),
            ))
            .unwrap();
        fold.add_line(Line::Quad([s, p, o], None)).unwrap();
    }
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_rdf(&fold).unwrap();
    writer.add_commit().unwrap();
    writer.into_inner()
}

fn rows(result: &SparqlResult) -> usize {
    match result {
        SparqlResult::Solutions { rows, .. } => rows.len(),
        _ => panic!("SELECT returns solutions"),
    }
}

fn benchmark(c: &mut Bench) {
    let segments: Arc<Vec<Vec<u8>>> = Arc::new((0..SEGMENTS).map(segment).collect());
    let whole: Vec<u8> = segments.concat();
    let mut index = SegmentSetIndex::new();
    for bytes in segments.iter() {
        index.push_segment(bytes, ReadCapacity::default()).unwrap();
    }
    let stored = index.encode().unwrap();
    println!(
        "[segment_set] segments={SEGMENTS} quads_per_segment={QUADS} segment_bytes={} index_bytes={}",
        segments[0].len(),
        stored.len(),
    );
    let engine = NativeSparqlEngine::new();
    let lazy = |query: &str| {
        let paged = SegmentSetIndex::decode(&stored)
            .unwrap()
            .open(Arc::new(Shared(segments.clone())), ReadCapacity::default())
            .unwrap();
        let view = paged.query_view(PagedQueryLimits::UNBOUNDED);
        let answer = engine
            .query_fallible_view(
                &view,
                SparqlRequest {
                    query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions::EMPTY,
            )
            .unwrap();
        (
            answer.result.solutions().unwrap().1.len(),
            answer.evidence.consumed_pages,
        )
    };
    let resident = |query: &str| {
        let dataset = read_gts_dataset(&whole).unwrap();
        let plan = engine.prepare_query(query, None).unwrap();
        rows(
            &engine
                .query_prepared(&dataset, &plan, &[], &QueryOptions::EMPTY)
                .unwrap(),
        )
    };
    for (name, body) in [("bound", BOUND), ("scan", SCAN)] {
        let query = format!("{PREFIX}{body}");
        let (lazy_rows, pages) = lazy(&query);
        assert_eq!(lazy_rows, resident(&query), "{name}: answers agree");
        println!("[segment_set] {name}: segments decoded by the lazy path = {pages}");
    }

    let mut group = c.benchmark_group("segment_set_64x2000");
    group.sample_size(10);
    group.throughput(Throughput::Elements((SEGMENTS * QUADS) as u64));
    group.bench_function("open_index", |bencher| {
        bencher.iter(|| {
            black_box(
                SegmentSetIndex::decode(black_box(&stored))
                    .unwrap()
                    .open(Arc::new(Shared(segments.clone())), ReadCapacity::default())
                    .unwrap(),
            )
        });
    });
    let opened = SegmentSetIndex::decode(&stored)
        .unwrap()
        .open(Arc::new(Shared(segments.clone())), ReadCapacity::default())
        .unwrap();
    for (name, body) in [("bound", BOUND), ("scan", SCAN)] {
        let query = format!("{PREFIX}{body}");
        let query_opened = || {
            let view = opened.query_view(PagedQueryLimits::UNBOUNDED);
            let answer = engine
                .query_fallible_view(
                    &view,
                    SparqlRequest {
                        query: &query,
                        base_iri: None,
                        substitutions: &[],
                    },
                    &QueryOptions::EMPTY,
                )
                .unwrap();
            answer.result.solutions().unwrap().1.len()
        };
        black_box(query_opened());
        group.bench_function(format!("{name}_opened_set"), |bencher| {
            bencher.iter(|| black_box(query_opened()));
        });
        group.bench_function(format!("{name}_lazy_set"), |bencher| {
            bencher.iter(|| black_box(lazy(black_box(&query))));
        });
        group.bench_function(format!("{name}_materialize_then_query"), |bencher| {
            bencher.iter(|| black_box(resident(black_box(&query))));
        });
    }
    group.finish();
}

bench_group!(benches, benchmark);
bench_main!(benches);
