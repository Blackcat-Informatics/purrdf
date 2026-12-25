// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! Compare candidate storage and comparison work on the same stable ranks.
//! Counting runs separately so the timed loop contains no instrumentation.

use purrdf_testkit::bench::{Bench, Throughput};
use purrdf_testkit::rng::permute;
use std::{cell::Cell, cmp::Ordering, collections::BinaryHeap, time::Duration};
use thin_rust_alloc_probe::CurrentThreadWindow;

thread_local! {
    static COMPARISONS: Cell<usize> = const { Cell::new(0) };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rank<const COUNT: bool>(i64, usize);

impl<const COUNT: bool> Ord for Rank<COUNT> {
    fn cmp(&self, other: &Self) -> Ordering {
        if COUNT {
            COMPARISONS.with(|counter| counter.set(counter.get() + 1));
        }
        (self.0, self.1).cmp(&(other.0, other.1))
    }
}

impl<const COUNT: bool> PartialOrd for Rank<COUNT> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn select<const COUNT: bool>(
    input: &[i64],
    keep: usize,
    algorithm: &str,
) -> (Vec<Rank<COUNT>>, usize) {
    let mut ranks = input
        .iter()
        .enumerate()
        .map(|(i, &key)| Rank::<COUNT>(key, i));
    let mut admitted = keep;
    let mut out = match algorithm {
        "heap" => {
            let mut heap: BinaryHeap<_> = ranks.by_ref().take(keep).collect();
            for key in ranks {
                if key < heap.peek().copied().unwrap() {
                    *heap.peek_mut().unwrap() = key;
                    admitted += 1;
                }
            }
            heap.into_vec()
        }
        "buffer" => {
            let mut buffer = Vec::with_capacity(2 * keep);
            buffer.extend(ranks.by_ref().take(keep));
            let mut worst = *buffer.iter().max().unwrap();
            for key in ranks {
                if key < worst {
                    admitted += 1;
                    buffer.push(key);
                    if buffer.len() == 2 * keep {
                        worst = *buffer.select_nth_unstable_by(keep - 1, Ord::cmp).1;
                        buffer.truncate(keep);
                    }
                }
            }
            if buffer.len() > keep {
                buffer.select_nth_unstable_by(keep - 1, Ord::cmp);
                buffer.truncate(keep);
            }
            buffer
        }
        "chunk" => {
            // Independent local partitions followed by a deterministic
            // merge. Include all local work and scratch in the comparison.
            let mut winners = Vec::with_capacity(keep);
            let mut local = Vec::with_capacity(8192);
            admitted = 0;
            loop {
                local.clear();
                local.extend(ranks.by_ref().take(8192));
                if local.is_empty() {
                    break;
                }
                if local.len() > keep {
                    local.select_nth_unstable(keep - 1);
                    local.truncate(keep);
                }
                admitted += local.len();
                winners.extend_from_slice(&local);
                if winners.len() > keep {
                    winners.select_nth_unstable(keep - 1);
                    winners.truncate(keep);
                }
            }
            winners
        }
        "nth" => {
            let mut all: Vec<_> = ranks.collect();
            admitted = input.len();
            all.select_nth_unstable_by(keep - 1, Ord::cmp);
            all.truncate(keep);
            all
        }
        "full" => {
            admitted = input.len();
            ranks.collect()
        }
        _ => unreachable!(),
    };
    out.sort_unstable();
    out.truncate(keep);
    (out, admitted)
}

pub(super) fn compare(bench: &mut Bench) {
    let mut group = bench.benchmark_group("selection");
    group
        .sample_size(10)
        .warm_up_time(Duration::from_millis(80))
        .measurement_time(Duration::from_millis(250));
    for size in [1000, 10_000, 100_000, 1_000_000] {
        let length = i64::try_from(size).unwrap();
        let ordered: Vec<i64> = (0..length).collect();
        let random = permute(&ordered, 0x5757_1200);
        for (shape, input) in [
            ("random", random.clone()),
            ("ascending", ordered.clone()),
            ("descending", ordered.iter().rev().copied().collect()),
            ("ties", random.iter().map(|k| k % 7).collect()),
            (
                "skew",
                random
                    .iter()
                    .map(|&k| if k < length * 9 / 10 { 0 } else { k })
                    .collect(),
            ),
        ] {
            let mut expected: Vec<_> = input
                .iter()
                .enumerate()
                .map(|(i, &key)| Rank::<true>(key, i))
                .collect();
            expected.sort_unstable();
            group.throughput(Throughput::Elements(size as u64));
            for keep in [1, 10, 100, 1000, 10_000, size - 1]
                .into_iter()
                .filter(|&k| k < size)
            {
                for mode in ["heap", "buffer", "chunk", "nth", "full"] {
                    let id = format!("{shape}_{size}_{keep}_{mode}");
                    let mut sampled = false;
                    group.bench_function(&id, |b| {
                        if !sampled {
                            COMPARISONS.with(|counter| counter.set(0));
                            let window = CurrentThreadWindow::open();
                            let (out, admitted) = select::<true>(&input, keep, mode);
                            let stats = window.close();
                            let comparisons = COMPARISONS.with(Cell::get);
                            assert_eq!(out, expected[..keep]);
                            let evictions = admitted - keep;
                            eprintln!("{id} comparisons={comparisons} admissions={admitted} evictions={evictions} {stats:?}");
                            sampled = true;
                        }
                        b.iter(|| select::<false>(&input, keep, mode));
                    });
                }
            }
        }
    }
}
