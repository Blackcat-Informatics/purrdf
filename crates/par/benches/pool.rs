// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The cost of starting parallel work, by input size.
//!
//! * `map` — a cheap per-item function over 64 to 1,048,576 items: the small sizes measure
//!   what one plan costs to start, the large ones what it recovers.
//! * `join` — two cheap closures, the cost one fork adds.
//! * `sort` — the ordered in-place sort over 16,384 to 1,048,576 items.
//! * `idle_wake` — a fork and a 1,024-item map started after the pool has been idle for one
//!   millisecond; the idle time is in the figure, so the wake is the difference between two
//!   builds that sleep alike.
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

/// Idle time before each call: long enough for every worker to park. It sits inside the
/// timed region, so the figure is the idle time plus the wake; the same sleep runs in the
/// comparison build and the difference between the two is the wake.
const IDLE: std::time::Duration = std::time::Duration::from_millis(1);

fn idle_wake(c: &mut Bench) {
    let mut group = c.benchmark_group("par_idle_wake");
    group.bench_function("join_after_idle", |bch| {
        bch.iter(|| {
            std::thread::sleep(IDLE);
            black_box(purrdf_par::join(
                || work(black_box(1)),
                || work(black_box(2)),
            ))
        });
    });
    let items: Vec<u64> = (0..1_024).collect();
    group.bench_function("map_1024_after_idle", |bch| {
        bch.iter(|| {
            std::thread::sleep(IDLE);
            black_box(purrdf_par::map(black_box(&items), |&x| work(x)))
        });
    });
    group.finish();
}

bench_group!(benches, map, join, sort, idle_wake);
bench_main!(benches);
