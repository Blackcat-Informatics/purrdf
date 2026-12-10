// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

// Bench entry points are private measurement tooling, not API.
#![allow(missing_docs)]

//! Report-only cost of one archive segment: a scope of 128 records, each its own
//! named graph, carried from a read dataset into a builder (`DatasetImporter`),
//! written as generation 1 (`to_gts`, the `Writer::deterministic_owned` path) and
//! as generation 2 (`to_gts_v2`, the `SegmentWriter` path), and read back.
//!
//! `cargo bench -p purrdf-rdf --bench archive_scope`. Two sizes bracket the
//! archive range: the small one is a few megabytes of segment, the large one
//! tens of megabytes. Throughput is quads per second; the encoded size of each
//! generation is printed once per size. Asserts no magnitude.

use purrdf_rdf::RdfLookaside;
use purrdf_rdf::gts::read_gts_dataset;
use purrdf_rdf::gts_write::{to_gts, to_gts_v2};
use purrdf_testkit::bench::{Bench, Throughput, bench_group, bench_main, black_box};

#[path = "../tests/support/archive_scope.rs"]
mod fixture;

/// Quads per record at the small and the large size.
const PER_RECORD: [usize; 2] = [500, 4_000];

fn benchmark(c: &mut Bench) {
    for per_record in PER_RECORD {
        let quads = fixture::RECORDS * per_record;
        let source = fixture::scope(fixture::RECORDS, per_record);
        let lookaside = RdfLookaside::default();
        let one = to_gts(&source, &lookaside, "purrdf").expect("generation 1 writes");
        let two = to_gts_v2(&source).expect("generation 2 writes");
        println!(
            "[archive_scope] quads={quads} terms={} generation1_bytes={} generation2_bytes={}",
            source.term_count(),
            one.len(),
            two.len(),
        );
        let mut group = c.benchmark_group(format!("archive_scope_{quads}_quads"));
        group.sample_size(10);
        group.throughput(Throughput::Elements(quads as u64));
        group.bench_function("import_and_freeze", |bencher| {
            bencher.iter(|| black_box(fixture::import(black_box(&source))));
        });
        group.bench_function("write_generation1", |bencher| {
            bencher.iter(|| {
                black_box(
                    to_gts(black_box(&source), &lookaside, "purrdf").expect("generation 1 writes"),
                )
            });
        });
        group.bench_function("write_generation2", |bencher| {
            bencher.iter(|| black_box(to_gts_v2(black_box(&source)).expect("generation 2 writes")));
        });
        group.bench_function("read_generation1", |bencher| {
            bencher.iter(|| black_box(read_gts_dataset(black_box(&one)).expect("reads")));
        });
        group.bench_function("read_generation2", |bencher| {
            bencher.iter(|| black_box(read_gts_dataset(black_box(&two)).expect("reads")));
        });
        group.finish();
    }
}

bench_group!(benches, benchmark);
bench_main!(benches);
