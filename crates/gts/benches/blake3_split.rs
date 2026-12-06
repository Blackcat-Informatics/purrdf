// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

// Bench targets are not public API, so the workspace `missing_docs` lint is
// not asked of their items.
#![allow(missing_docs)]

//! The parallel BLAKE3 split of `purrdf_gts::wire::blake3_256`.
//!
//! Report-only. Inputs straddle the split threshold: below it the digest is one sequential
//! pass, above it the tree is split across the pool through `join`.

use purrdf_gts::wire::blake3_256;
use purrdf_testkit::bench::{Bench, BenchmarkId, Throughput, bench_group, bench_main, black_box};

fn split(c: &mut Bench) {
    let mut group = c.benchmark_group("gts_blake3_split");
    for bytes in [64_usize << 10, 256 << 10, 1 << 20, 4 << 20] {
        let data: Vec<u8> = (0..bytes).map(|i| (i % 251) as u8).collect();
        group.throughput(Throughput::Bytes(bytes as u64));
        group.bench_with_input(BenchmarkId::from_parameter(bytes), &data, |b, data| {
            b.iter(|| black_box(blake3_256(black_box(data))));
        });
    }
    group.finish();
}

bench_group!(benches, split);
bench_main!(benches);
