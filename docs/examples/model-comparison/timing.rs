// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native latency comparison without counting allocator instrumentation.

use std::hint::black_box;

use purrdf_model::json::Json;
use purrdf_testkit::bench::{Bench, BenchmarkId, Throughput, bench_group, bench_main};

mod fixture;

fn benchmarks(bench: &mut Bench) {
    let mut group = bench.benchmark_group("model_json");
    let json = Json::default();
    for rows in fixture::SIZES {
        let input = fixture::document(rows);
        let bytes = input.as_bytes();
        let (derived, manual) = fixture::verify(bytes, rows, &json);
        group.throughput(Throughput::Bytes(bytes.len() as u64));
        group.bench_function(BenchmarkId::new("decode_derived", rows), |b| {
            b.iter(|| fixture::decode_derived(black_box(bytes), black_box(&json)));
        });
        group.bench_function(BenchmarkId::new("decode_manual", rows), |b| {
            b.iter(|| fixture::decode_manual(black_box(bytes), black_box(&json)));
        });
        group.bench_function(BenchmarkId::new("decode_serde", rows), |b| {
            b.iter(|| fixture::decode_serde(black_box(bytes)));
        });
        group.bench_function(BenchmarkId::new("encode_derived", rows), |b| {
            b.iter(|| fixture::encode_model(black_box(&json), black_box(&derived)));
        });
        group.bench_function(BenchmarkId::new("encode_manual", rows), |b| {
            b.iter(|| fixture::encode_model(black_box(&json), black_box(&manual)));
        });
        group.bench_function(BenchmarkId::new("encode_serde", rows), |b| {
            b.iter(|| fixture::encode_serde(black_box(&derived)));
        });
    }
    group.finish();
}

bench_group!(benches, benchmarks);
bench_main!(benches);
