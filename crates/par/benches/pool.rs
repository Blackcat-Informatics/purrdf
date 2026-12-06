// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The cost of starting parallel work, by input size.
//!
//! * `map` — a cheap per-item function over 64 to 1,048,576 items: the small sizes measure
//!   what one plan costs to start, the large ones what it recovers.
//! * `join` — two cheap closures, the cost one fork adds.
//! * `sort` — the ordered in-place sort over 16,384 to 1,048,576 items.
//!
//! Report-only: benches exist so a later change has a number to move. Everything runs on
//! the default pool.

use purrdf_testkit::bench::{Bench, BenchmarkId, bench_group, bench_main, black_box};

fn work(x: u64) -> u64 {
    let mut value = x;
    for _ in 0..16 {
        value = value.wrapping_mul(0xd6e8_feb8_6659_fd93).rotate_left(23) ^ x;
    }
    value
}

fn map(c: &mut Bench) {
    let mut group = c.benchmark_group("par_map");
    for len in [64_usize, 1_024, 16_384, 1_048_576] {
        let items: Vec<u64> = (0..len as u64).collect();
        group.bench_with_input(BenchmarkId::from_parameter(len), &len, |bch, _| {
            bch.iter(|| black_box(purrdf_par::map(black_box(&items), |&x| work(x))));
        });
    }
    group.finish();
}

fn join(c: &mut Bench) {
    let mut group = c.benchmark_group("par_join");
    group.bench_function("two_cheap_closures", |bch| {
        bch.iter(|| {
            black_box(purrdf_par::join(
                || work(black_box(1)),
                || work(black_box(2)),
            ))
        });
    });
    group.finish();
}

fn sort(c: &mut Bench) {
    let mut group = c.benchmark_group("par_sort");
    for len in [16_384_usize, 131_072, 1_048_576] {
        let items: Vec<u64> = (0..len as u64).map(work).collect();
        group.bench_with_input(BenchmarkId::from_parameter(len), &len, |bch, _| {
            bch.iter(|| {
                let mut sorted = items.clone();
                purrdf_par::sort_unstable_by(&mut sorted, Ord::cmp);
                black_box(sorted)
            });
        });
    }
    group.finish();
}

bench_group!(benches, map, join, sort);
bench_main!(benches);
