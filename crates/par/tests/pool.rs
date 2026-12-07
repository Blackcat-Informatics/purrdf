// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The pool's contract: every operation returns the single-threaded reference at every
//! thread count, a panic reaches the caller, and each refusal has a valid neighbour.

#![cfg(not(target_arch = "wasm32"))]

use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Barrier, Mutex, OnceLock};

use purrdf_par::{Pool, PoolError};
use purrdf_testkit::prop::prelude::*;

/// Thread counts: one, two, a count the engines' determinism checks use, and a count larger
/// than any chunk count the properties produce.
const THREADS: [usize; 5] = [1, 2, 3, 8, 64];

/// One pool per thread count, built once: a pool owns its threads.
fn pools() -> &'static [Pool] {
    static POOLS: OnceLock<Vec<Pool>> = OnceLock::new();
    POOLS.get_or_init(|| {
        THREADS
            .iter()
            .map(|&threads| Pool::new(threads).expect("the pool starts"))
            .collect()
    })
}

fn on_each_pool<R: Send>(f: impl Fn() -> R + Sync) -> Vec<R> {
    pools()
        .iter()
        .map(|pool| {
            pool.install(&f)
                .expect("installed from a thread outside every pool")
        })
        .collect()
}

prop_test! {
    /// Every operation over a chunk plan returns, at every thread count, exactly what one
    /// thread computes in a loop: the same values, in the same order, for the same chunks.
    #[test]
    fn every_thread_count_yields_the_single_threaded_reference(
        items in prop::collection::vec(0u32..1000, 0..400),
        chunk_len in 0usize..50,
    ) {
        let step = chunk_len.max(1);
        let chunked: Vec<(usize, u64)> = items
            .chunks(step)
            .enumerate()
            .map(|(index, chunk)| (index, chunk.iter().map(|&x| u64::from(x)).sum()))
            .collect();
        let mapped: Vec<u64> = items.iter().map(|&x| u64::from(x) * 3 + 1).collect();
        let mut mutated = items.clone();
        let mutated_out: Vec<u32> = mutated.iter_mut().map(|x| { *x += 1; *x * 2 }).collect();
        let mut sorted = items.clone();
        sorted.sort_unstable_by(|a, b| b.cmp(a));

        for result in on_each_pool(|| {
            let by_chunk = purrdf_par::map_chunks(&items, chunk_len, |index, chunk| {
                (index, chunk.iter().map(|&x| u64::from(x)).sum::<u64>())
            });
            let by_chunk_init = purrdf_par::map_chunks_init(&items, chunk_len, Vec::<u8>::new, |scratch, index, chunk| {
                scratch.push(0);
                (index, chunk.iter().map(|&x| u64::from(x)).sum::<u64>())
            });
            let by_item = purrdf_par::map(&items, |&x| u64::from(x) * 3 + 1);
            let by_item_init = purrdf_par::map_init(&items, || 3u64, |three, &x| u64::from(x) * *three + 1);
            let mut in_place = items.clone();
            let in_place_out = purrdf_par::map_mut(&mut in_place, |x| { *x += 1; *x * 2 });
            let mut by_sort = items.clone();
            purrdf_par::sort_unstable_by(&mut by_sort, |a, b| b.cmp(a));
            (by_chunk, by_chunk_init, by_item, by_item_init, in_place, in_place_out, by_sort)
        }) {
            let (by_chunk, by_chunk_init, by_item, by_item_init, in_place, in_place_out, by_sort) = result;
            prop_assert_eq!(&by_chunk, &chunked);
            prop_assert_eq!(&by_chunk_init, &chunked);
            prop_assert_eq!(&by_item, &mapped);
            prop_assert_eq!(&by_item_init, &mapped);
            prop_assert_eq!(&in_place, &mutated);
            prop_assert_eq!(&in_place_out, &mutated_out);
            prop_assert_eq!(&by_sort, &sorted);
        }
    }

    /// The sort is one function of its input at every thread count, ties included: items
    /// that compare equal land in the same order whatever the thread count, and the keys
    /// are those the standard sort yields. Inputs are long enough to split across threads.
    #[test]
    fn the_sort_places_ties_identically_at_every_thread_count(
        keys in prop::collection::vec(0u8..16, 9_000..12_000),
    ) {
        let tagged: Vec<(u8, usize)> = keys.iter().copied().zip(0..).collect();
        let mut by_key = keys;
        by_key.sort_unstable();
        let results = on_each_pool(|| {
            let mut sorted = tagged.clone();
            purrdf_par::sort_unstable_by(&mut sorted, |a, b| a.0.cmp(&b.0));
            sorted
        });
        for sorted in &results {
            prop_assert_eq!(sorted.iter().map(|&(key, _)| key).collect::<Vec<_>>(), by_key.clone());
            prop_assert_eq!(sorted, &results[0]);
        }
    }
}

/// An empty input is an empty result, and a one-chunk input runs as one chunk, at every
/// thread count.
#[test]
fn empty_and_one_chunk_inputs_run_at_every_thread_count() {
    for outputs in on_each_pool(|| {
        let empty: [u8; 0] = [];
        (
            purrdf_par::map_chunks(&empty, 4, |_, chunk| chunk.len()),
            purrdf_par::map(&empty, |&x| x),
            purrdf_par::map_chunks(&[1u8, 2, 3], 3, |index, chunk| (index, chunk.to_vec())),
            purrdf_par::map_chunks(&[1u8, 2, 3], 1_000, |index, chunk| (index, chunk.to_vec())),
        )
    }) {
        assert_eq!(outputs.0, Vec::<usize>::new());
        assert_eq!(outputs.1, Vec::<u8>::new());
        assert_eq!(outputs.2, vec![(0, vec![1, 2, 3])]);
        assert_eq!(outputs.3, vec![(0, vec![1, 2, 3])]);
    }
}

/// A one-thread pool runs the plan in chunk order on its single worker.
#[test]
fn a_pool_of_one_thread_runs_chunks_in_order() {
    let pool = Pool::new(1).expect("one thread is a valid pool");
    let order = Mutex::new(Vec::new());
    pool.install(|| {
        purrdf_par::for_each_index(16, |index| order.lock().expect("lock").push(index));
        assert_eq!(purrdf_par::current_num_threads(), 1);
    })
    .expect("install");
    assert_eq!(
        order.into_inner().expect("lock"),
        (0..16).collect::<Vec<_>>()
    );
}

/// A zero thread count is refused; a pool of one thread, its neighbour, is built.
#[test]
fn a_zero_thread_count_is_refused() {
    assert!(matches!(Pool::new(0), Err(PoolError::ZeroThreads)));
    assert!(matches!(
        Pool::builder().threads(0).build(),
        Err(PoolError::ZeroThreads)
    ));
    assert_eq!(Pool::new(1).expect("the neighbour is valid").threads(), 1);
}

/// `install` from a worker of a different pool is refused; the same call from a worker of
/// the same pool, and from outside every pool, runs.
#[test]
fn a_nested_install_on_a_different_pool_is_refused() {
    let outer = Pool::new(2).expect("pool");
    let other = Pool::new(2).expect("pool");
    let refused = outer
        .install(|| {
            other
                .install(|| 7)
                .map_err(|error| matches!(error, PoolError::NestedInstall))
        })
        .expect("outside install");
    assert_eq!(refused, Err(true));
    let same = outer
        .install(|| outer.install(|| 7))
        .expect("outside install");
    assert_eq!(same.expect("the same pool runs in place"), 7);
    assert_eq!(other.install(|| 7).expect("outside every pool"), 7);
}

/// Inside `install` the pool's own thread count and a worker index are visible; outside
/// they are not.
#[test]
fn install_scopes_the_thread_count_and_index_to_the_pool() {
    assert_eq!(purrdf_par::current_thread_index(), None);
    for (pool, &threads) in pools().iter().zip(&THREADS) {
        let (count, index) = pool
            .install(|| {
                (
                    purrdf_par::current_num_threads(),
                    purrdf_par::current_thread_index(),
                )
            })
            .expect("install");
        assert_eq!(count, threads);
        assert!(index.is_some_and(|index| index < threads));
    }
}

/// A panic in a chunk reaches the caller with its payload, the chunks not yet claimed are
/// dropped, and the pool runs the next plan.
#[test]
fn a_panic_in_a_chunk_reaches_the_caller_and_the_pool_survives() {
    for pool in pools() {
        let items: Vec<usize> = (0..200).collect();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            pool.install(|| {
                purrdf_par::map_chunks(&items, 7, |index, _| {
                    assert!(index != 11, "chunk eleven failed");
                    index
                })
            })
        }));
        let payload = outcome.expect_err("the panic propagates");
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied());
        assert_eq!(message, Some("chunk eleven failed"));
        let again = pool
            .install(|| purrdf_par::map_chunks(&items, 7, |index, _| index))
            .expect("install");
        assert_eq!(again, (0..items.len().div_ceil(7)).collect::<Vec<_>>());
    }
}

/// `join` returns both results, runs from a worker without deadlock, and resumes a panic
/// from either side after both finish.
#[test]
fn join_returns_both_results_and_propagates_a_panic() {
    for pool in pools() {
        let (left, right) = pool
            .install(|| {
                purrdf_par::join(
                    || purrdf_par::join(|| 1, || 2),
                    || purrdf_par::map(&[1u8, 2, 3], |&x| u32::from(x)),
                )
            })
            .expect("install");
        assert_eq!(left, (1, 2));
        assert_eq!(right, vec![1, 2, 3]);

        let finished = AtomicUsize::new(0);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            pool.install(|| {
                purrdf_par::join(
                    || panic!("left failed"),
                    || finished.fetch_add(1, Ordering::SeqCst),
                )
            })
        }));
        assert!(outcome.is_err(), "the left panic propagates");
        assert_eq!(
            finished.load(Ordering::SeqCst),
            1,
            "the right side still ran"
        );
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            pool.install(|| purrdf_par::join(|| 1, || -> u8 { panic!("right failed") }))
        }));
        assert!(outcome.is_err(), "the right panic propagates");
    }
}

/// Plans started from inside chunks of a plan finish even on a pool with fewer threads
/// than the outer plan has chunks.
#[test]
fn nested_plans_do_not_deadlock() {
    for pool in pools() {
        let total = pool
            .install(|| {
                let sums =
                    purrdf_par::map_chunks(&(0..32u64).collect::<Vec<_>>(), 1, |_, outer| {
                        let inner = purrdf_par::map(&(0..32u64).collect::<Vec<_>>(), |&x| x);
                        let (a, b) = purrdf_par::join(|| inner.iter().sum::<u64>(), || outer[0]);
                        a + b
                    });
                sums.iter().sum::<u64>()
            })
            .expect("install");
        assert_eq!(total, 32 * (31 * 32 / 2) + 31 * 32 / 2);
    }
}

/// A plan on a pool of four threads runs on all four at once.
#[test]
fn a_plan_runs_on_every_worker_of_the_pool() {
    const WORKERS: usize = 4;
    let pool = Pool::new(WORKERS).expect("pool");
    let rendezvous = Barrier::new(WORKERS);
    let seen = Mutex::new(BTreeSet::new());
    pool.install(|| {
        purrdf_par::for_each_index(256, |_| {
            let worker = purrdf_par::current_thread_index().expect("work runs on the pool");
            if seen.lock().expect("lock").insert(worker) {
                rendezvous.wait();
            }
        });
    })
    .expect("install");
    assert_eq!(seen.into_inner().expect("lock").len(), WORKERS);
}

/// `for_each_until` stops claiming after a break; without one every index runs.
#[test]
fn for_each_until_stops_claiming_after_a_break() {
    let pool = Pool::new(1).expect("pool");
    let items: Vec<usize> = (0..100).collect();
    let ran = AtomicUsize::new(0);
    pool.install(|| {
        purrdf_par::for_each_until(&items, |index, _| {
            ran.fetch_add(1, Ordering::SeqCst);
            if index == 10 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
    })
    .expect("install");
    assert_eq!(
        ran.load(Ordering::SeqCst),
        11,
        "indexes after the break never ran"
    );
    ran.store(0, Ordering::SeqCst);
    pool.install(|| {
        purrdf_par::for_each_until(&items, |_, _| {
            ran.fetch_add(1, Ordering::SeqCst);
            ControlFlow::Continue(())
        });
    })
    .expect("install");
    assert_eq!(ran.load(Ordering::SeqCst), 100);
}

/// A start handler runs once on every worker before it takes work, and `broadcast` reaches
/// every worker once, in index order.
#[test]
fn a_start_handler_and_broadcast_reach_every_worker_once() {
    let started = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = std::sync::Arc::clone(&started);
    let pool = Pool::builder()
        .threads(3)
        .start_handler(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        })
        .build()
        .expect("pool");
    let indexes = pool
        .install(|| {
            purrdf_par::broadcast(|index| index).expect("broadcast runs from outside every plan")
        })
        .expect("install");
    assert_eq!(indexes, vec![0, 1, 2]);
    assert_eq!(started.load(Ordering::SeqCst), 3);
}

/// Work started on a thread outside every pool runs on the default pool and returns the
/// reference.
#[test]
fn work_outside_every_pool_runs_on_the_default_pool() {
    let items: Vec<u32> = (0..5_000).collect();
    let doubled = purrdf_par::map(&items, |&x| x * 2);
    assert_eq!(doubled, items.iter().map(|&x| x * 2).collect::<Vec<_>>());
    assert!(purrdf_par::current_num_threads() >= 1);
    assert_eq!(purrdf_par::join(|| 1, || 2), (1, 2));
}

/// No thread touches the caller's borrowed data after the plan returns, even when a chunk
/// panics: when the panic reaches the caller, every chunk another thread had started has
/// finished, and the chunks nobody claimed never start.
#[test]
fn a_panicking_plan_returns_only_after_every_started_chunk_finished() {
    for pool in pools() {
        let in_flight = AtomicUsize::new(0);
        let started = AtomicUsize::new(0);
        let items: Vec<usize> = (0..400).collect();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            pool.install(|| {
                purrdf_par::map_chunks(&items, 1, |index, _| {
                    started.fetch_add(1, Ordering::SeqCst);
                    in_flight.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_micros(200));
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    assert!(index != 3, "chunk three failed");
                    index
                })
            })
        }));
        assert!(outcome.is_err(), "the panic propagates");
        assert_eq!(
            in_flight.load(Ordering::SeqCst),
            0,
            "a chunk was still running when the plan returned"
        );
        let after = started.load(Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(
            started.load(Ordering::SeqCst),
            after,
            "a chunk started after the plan returned"
        );
    }
}

/// The second closure of `join` borrows the caller's stack and may run on a worker; a panic
/// in it reaches the caller only after it has finished, and a panic in `join` nested inside
/// a chunk running on a worker neither deadlocks nor leaves the pool unusable.
#[test]
fn a_panic_in_a_joined_closure_on_a_worker_is_contained() {
    for pool in pools() {
        let in_flight = AtomicUsize::new(0);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            pool.install(|| {
                purrdf_par::join(
                    || std::thread::sleep(std::time::Duration::from_millis(2)),
                    || {
                        in_flight.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                        panic!("second closure failed")
                    },
                )
            })
        }));
        assert!(outcome.is_err());
        assert_eq!(in_flight.load(Ordering::SeqCst), 0);

        let items: Vec<usize> = (0..64).collect();
        let nested = catch_unwind(AssertUnwindSafe(|| {
            pool.install(|| {
                purrdf_par::map_chunks(&items, 1, |index, _| {
                    purrdf_par::join(|| index, || assert!(index != 17, "nested second failed")).0
                })
            })
        }));
        assert!(nested.is_err(), "the nested panic reaches the caller");
        let again = pool
            .install(|| purrdf_par::join(|| 1, || 2))
            .expect("install");
        assert_eq!(again, (1, 2), "the pool runs the next plan");
    }
}

/// A one-chunk plan from a thread outside every pool returns the reference on the caller
/// when the default pool has no start handler: no handoff, same result.
#[test]
fn a_one_chunk_plan_outside_every_pool_matches_the_pool_result() {
    let items = [7_u32];
    let inline = purrdf_par::map_chunks(&items, 1, |index, chunk| (index, chunk[0] * 3));
    let pooled = pools()[2]
        .install(|| purrdf_par::map_chunks(&items, 1, |index, chunk| (index, chunk[0] * 3)))
        .expect("install");
    assert_eq!(inline, pooled);
}

/// Input that is already ordered, strictly reversed, or one swap away from either sorts to
/// the standard library's order at every thread count.
#[test]
fn ordered_and_reversed_inputs_sort_to_the_reference() {
    let ordered: Vec<u32> = (0..40_000).collect();
    let mut nearly = ordered.clone();
    nearly.swap(5, 39_000);
    let reversed: Vec<u32> = ordered.iter().rev().copied().collect();
    let mut nearly_reversed = reversed.clone();
    nearly_reversed.swap(7, 20_000);
    for input in [&ordered, &nearly, &reversed, &nearly_reversed] {
        let mut expected = input.clone();
        expected.sort_unstable();
        for pool in pools() {
            let mut got = input.clone();
            pool.install(|| purrdf_par::sort_unstable_by(&mut got, Ord::cmp))
                .expect("install");
            assert_eq!(got, expected);
        }
    }
}

/// `broadcast` needs every worker to take part, so from inside a chunk of a plan, where the
/// thread that started the plan waits, it is refused rather than left to deadlock; from a
/// thread that is not inside a plan it runs.
#[test]
fn broadcast_inside_a_plan_is_refused_and_outside_one_runs() {
    let pool = Pool::new(4).expect("the pool starts");
    let items: Vec<usize> = (0..64).collect();
    let refused = pool
        .install(|| {
            purrdf_par::map_chunks(&items, 1, |_, _| {
                matches!(
                    purrdf_par::broadcast(|index| index),
                    Err(PoolError::BroadcastInsidePlan)
                )
            })
        })
        .expect("install");
    assert!(refused.iter().all(|&was_refused| was_refused));

    let seen = pool.broadcast(|index| index).expect("outside every plan");
    assert_eq!(seen, vec![0, 1, 2, 3]);
}

/// The completion signal of `join` never touches a frame its owner has left: thousands of
/// joins whose second closure runs on a worker, each returning at once, complete and agree
/// with the single-threaded value.
#[test]
fn many_joins_on_workers_return_the_sequential_values() {
    const JOINS: u64 = if cfg!(miri) { 40 } else { 20_000 };
    const NESTED: u64 = if cfg!(miri) { 20 } else { 2_000 };
    let pool = Pool::new(8).expect("the pool starts");
    let total = pool
        .install(|| {
            (0..JOINS)
                .map(|i| {
                    let (a, b) = purrdf_par::join(|| i + 1, || i * 2);
                    a + b
                })
                .sum::<u64>()
        })
        .expect("install");
    assert_eq!(total, (0..JOINS).map(|i| 3 * i + 1).sum::<u64>());

    let nested = pool
        .install(|| {
            purrdf_par::map_chunks(&(0..NESTED).collect::<Vec<_>>(), 1, |_, chunk| {
                let (a, b) = purrdf_par::join(|| chunk[0], || chunk[0] + 1);
                a + b
            })
            .iter()
            .sum::<u64>()
        })
        .expect("install");
    assert_eq!(nested, (0..NESTED).map(|i| 2 * i + 1).sum::<u64>());
}

/// Concurrent broadcasts on one pool all complete with every worker's result in order: each
/// owner of a broadcast needs every other worker, so two owners waiting on each other would
/// hang. Callers outside the pool and closures `install` runs on it race, released together,
/// with an `f` slow enough that every owner is still running its own share when the others
/// post theirs.
fn concurrent_broadcasts(workers: usize, callers: usize, rounds: usize) {
    let pool = Pool::new(workers).expect("the pool starts");
    let start = Barrier::new(callers);
    let expected: Vec<usize> = (0..workers).collect();
    let slow = |index: usize| {
        std::thread::sleep(std::time::Duration::from_micros(300));
        index
    };
    // A caller that sees a wrong result still takes part in every round's barrier and
    // reports its first failure after the scope joins, so a failure is reported, not a hang.
    let failures: Vec<Option<String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..callers)
            .map(|caller| {
                let (pool, start, expected) = (&pool, &start, &expected);
                scope.spawn(move || {
                    let mut first_failure = None;
                    for round in 0..rounds {
                        start.wait();
                        let seen = if caller % 2 == 0 {
                            pool.broadcast(slow).map_err(|error| error.to_string())
                        } else {
                            pool.install(|| purrdf_par::broadcast(slow))
                                .map_err(|error| error.to_string())
                                .and_then(|inner| inner.map_err(|error| error.to_string()))
                        };
                        let outcome = match seen {
                            Ok(seen) if &seen == expected => None,
                            Ok(seen) => Some(format!("round {round}: got {seen:?}")),
                            Err(error) => Some(format!("round {round}: {error}")),
                        };
                        first_failure = first_failure.or(outcome);
                    }
                    first_failure
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("a caller does not panic"))
            .collect()
    });
    assert!(
        failures.iter().all(Option::is_none),
        "broadcast failures: {failures:?}"
    );
}

#[test]
fn concurrent_broadcasts_on_one_pool_all_complete() {
    concurrent_broadcasts(4, 6, 20);
}

/// Two workers and two callers, the smallest pool where each broadcast's owner is the other's
/// only helper: both owners wait for each other's worker unless a waiting owner takes the
/// copy directed at it.
#[test]
fn two_broadcasts_on_a_two_worker_pool_complete() {
    concurrent_broadcasts(2, 2, 200);
}

/// When both closures of a `join` panic, the first closure's panic reaches the caller even
/// if dropping the second's payload panics: that drop runs under `catch_unwind`, not during
/// the first panic's unwind, where a second panic aborts the process.
#[test]
fn join_resumes_the_first_panic_when_the_second_payload_panics_on_drop() {
    struct PanicsOnDrop;
    impl Drop for PanicsOnDrop {
        fn drop(&mut self) {
            std::panic::resume_unwind(Box::new("drop"));
        }
    }
    let outcome = catch_unwind(|| {
        purrdf_par::join(
            || std::panic::resume_unwind(Box::new("first")),
            || std::panic::resume_unwind(Box::new(PanicsOnDrop)),
        )
        .0
    });
    let payload: Box<dyn std::any::Any + Send> = outcome.expect_err("both closures panicked");
    assert_eq!(payload.downcast_ref::<&str>(), Some(&"first"));
    let pool = Pool::new(3).expect("the pool starts");
    let on_worker = pool
        .install(|| {
            catch_unwind(|| {
                purrdf_par::join(
                    || std::panic::resume_unwind(Box::new("first")),
                    || std::panic::resume_unwind(Box::new(PanicsOnDrop)),
                )
                .0
            })
        })
        .expect("install");
    let payload = on_worker.expect_err("both closures panicked");
    assert_eq!(payload.downcast_ref::<&str>(), Some(&"first"));
}

/// `try_map_chunks` returns what `map_chunks` does when it can allocate and refuses with the
/// allocator's error, before any chunk runs, when the slots cannot be reserved: a slice of
/// `usize::MAX` zero-sized items at one item per chunk plans more chunks than any allocator
/// can hold slots for.
#[test]
fn try_map_chunks_matches_map_chunks_and_refuses_an_unallocatable_plan() {
    let items: Vec<u32> = (0..1000).collect();
    for pool in pools() {
        let (tried, mapped) = pool
            .install(|| {
                let f = |index: usize, chunk: &[u32]| (index, chunk.iter().sum::<u32>());
                (
                    purrdf_par::try_map_chunks(&items, 7, f).expect("a small plan allocates"),
                    purrdf_par::map_chunks(&items, 7, f),
                )
            })
            .expect("install");
        assert_eq!(tried, mapped);
    }
    let ran = AtomicUsize::new(0);
    // SAFETY: a slice of zero-sized items occupies no memory, so a dangling, aligned
    // pointer is valid for any length up to `usize::MAX`.
    let huge: &[()] = unsafe {
        std::slice::from_raw_parts(std::ptr::NonNull::<()>::dangling().as_ptr(), usize::MAX)
    };
    let refused = purrdf_par::try_map_chunks(huge, 1, |_, _| {
        ran.fetch_add(1, Ordering::Relaxed);
    });
    assert!(refused.is_err());
    assert_eq!(ran.load(Ordering::Relaxed), 0);
}

/// A value whose destructor panics: dropping it during an unwind would abort the process
/// unless the crate disposes of it under `catch_unwind`.
struct PanicsOnDrop;

impl Drop for PanicsOnDrop {
    fn drop(&mut self) {
        std::panic::resume_unwind(Box::new("drop"));
    }
}

/// When one closure of a `join` panics and the other returns a value whose destructor
/// panics, the closure's panic still reaches the caller: the returned value is dropped under
/// `catch_unwind`, not during the unwind. Both orders, in place and on a worker.
#[test]
fn join_resumes_the_panic_when_the_other_result_panics_on_drop() {
    let first_panics = || {
        purrdf_par::join(
            || -> PanicsOnDrop { std::panic::resume_unwind(Box::new("first")) },
            || PanicsOnDrop,
        )
        .0
    };
    let second_panics = || {
        purrdf_par::join(
            || PanicsOnDrop,
            || -> PanicsOnDrop { std::panic::resume_unwind(Box::new("second")) },
        )
        .0
    };
    let pool = Pool::new(3).expect("the pool starts");
    for (run, expected) in [
        (&first_panics as &(dyn Fn() -> PanicsOnDrop + Sync), "first"),
        (&second_panics, "second"),
    ] {
        let payload = catch_unwind(AssertUnwindSafe(run))
            .err()
            .expect("a closure panicked");
        assert_eq!(payload.downcast_ref::<&str>(), Some(&expected));
        let payload = pool
            .install(|| catch_unwind(AssertUnwindSafe(run)).err())
            .expect("install")
            .expect("a closure panicked");
        assert_eq!(payload.downcast_ref::<&str>(), Some(&expected));
    }
}

/// Results already produced when a chunk panics are dropped without aborting even if their
/// destructor panics, and the chunk's panic is the one the caller sees; a plan whose chunks
/// all succeed returns its results untouched. The same holds for the per-worker results of a
/// broadcast.
#[test]
fn a_panic_in_a_chunk_or_broadcast_disposes_finished_results_safely() {
    let items: Vec<usize> = (0..64).collect();
    let pool = Pool::new(4).expect("the pool starts");
    let outcome = pool
        .install(|| {
            catch_unwind(AssertUnwindSafe(|| {
                purrdf_par::map_chunks(&items, 1, |index, _| {
                    assert!(index != 63, "last chunk failed");
                    std::thread::sleep(std::time::Duration::from_micros(50));
                    PanicsOnDrop
                })
                .len()
            }))
        })
        .expect("install");
    let payload = outcome.expect_err("a chunk panicked");
    assert!(
        payload
            .downcast_ref::<&str>()
            .is_some_and(|message| message.contains("last chunk failed")),
        "the chunk's own panic reaches the caller"
    );

    let outcome = catch_unwind(AssertUnwindSafe(|| {
        pool.broadcast(|index| {
            assert!(index != 2, "worker two failed");
            std::thread::sleep(std::time::Duration::from_millis(2));
            PanicsOnDrop
        })
    }));
    let payload = outcome.err().expect("a broadcast closure panicked");
    assert!(
        payload
            .downcast_ref::<&str>()
            .is_some_and(|message| message.contains("worker two failed")),
        "the broadcast closure's own panic reaches the caller"
    );

    let fine = pool.broadcast(|index| index * 2).expect("outside a plan");
    assert_eq!(fine, vec![0, 2, 4, 6]);
}

/// A broadcast from inside a chunk or the second closure of a `join` is refused on every
/// route: a pool of one worker (where the broadcast would wait for a gate its own thread
/// holds), a `join` whose second closure runs in place or on another worker, and a plan
/// that runs on the caller outside every pool. The neighbouring valid calls, a broadcast
/// from outside a plan and from the first closure of a `join`, run.
#[test]
fn a_broadcast_inside_a_plan_is_refused_on_every_route() {
    let refused = |result: Result<Vec<usize>, PoolError>| {
        matches!(result, Err(PoolError::BroadcastInsidePlan))
    };

    let single = Pool::new(1).expect("the pool starts");
    let nested = single
        .broadcast(|_| purrdf_par::broadcast(|index| index))
        .expect("the outer broadcast runs");
    assert!(nested.into_iter().all(refused), "refused, not deadlocked");
    assert_eq!(
        single.broadcast(|index| index).expect("outside a plan"),
        vec![0]
    );

    let pool = Pool::new(4).expect("the pool starts");
    for _ in 0..200 {
        let (first, second) = pool
            .install(|| {
                purrdf_par::join(
                    || purrdf_par::broadcast(|index| index),
                    || purrdf_par::broadcast(|index| index),
                )
            })
            .expect("install");
        assert_eq!(
            first.expect("the first closure may broadcast"),
            vec![0, 1, 2, 3]
        );
        assert!(refused(second), "the second closure never may");
    }

    let (first, second) = purrdf_par::join(
        || purrdf_par::broadcast(|index| index),
        || purrdf_par::broadcast(|index| index),
    );
    assert!(first.is_ok(), "the first closure may broadcast");
    assert!(refused(second), "the second closure never may");

    let chunk_refused = AtomicUsize::new(0);
    purrdf_par::for_each_index(1, |_| {
        if refused(purrdf_par::broadcast(|index| index)) {
            chunk_refused.fetch_add(1, Ordering::Relaxed);
        }
    });
    assert_eq!(chunk_refused.load(Ordering::Relaxed), 1);
    assert!(purrdf_par::broadcast(|index| index).is_ok());
}

/// A pool size no allocator can hold is a typed refusal before any thread starts, and a
/// neighbouring small pool still builds.
#[test]
fn an_unrepresentable_pool_size_is_a_typed_refusal() {
    assert!(matches!(
        Pool::new(usize::MAX),
        Err(PoolError::Allocation(_))
    ));
    assert_eq!(Pool::new(2).expect("a small pool builds").threads(), 2);
}

/// The footprint of `try_map_chunks` covers the slots and the result and is `None` exactly
/// when the plan is one `try_map_chunks` refuses.
#[test]
fn the_try_map_chunks_footprint_covers_slots_and_result() {
    let small = purrdf_par::try_map_chunks_footprint::<u64>(1000, 7).expect("a small plan fits");
    let chunks = 1000_usize.div_ceil(7);
    assert!(small >= chunks * 2 * size_of::<u64>());
    assert_eq!(
        purrdf_par::try_map_chunks_footprint::<u64>(1000, 0),
        purrdf_par::try_map_chunks_footprint::<u64>(1000, 1),
        "a zero chunk length is read as one"
    );
    assert_eq!(purrdf_par::try_map_chunks_footprint::<()>(0, 1), Some(0));
    assert_eq!(
        purrdf_par::try_map_chunks_footprint::<()>(usize::MAX, 1),
        None
    );
}

/// Chunk geometry stays exact at the top of the index range: a thread count no host has does
/// not overflow the plan, and a chunk that ends past the end of a slice of `usize::MAX`
/// zero-sized items is clamped instead of overflowing; ordinary sizes are unchanged.
#[test]
fn chunk_geometry_does_not_overflow_at_the_top_of_the_range() {
    assert_eq!(purrdf_par::chunk_len_for_threads(1000, usize::MAX, 1), 1);
    assert_eq!(purrdf_par::chunk_len_for_threads(1000, 4, 1), 62);
    assert_eq!(purrdf_par::chunk_len_for_threads(1000, 0, 1), 250);
    // SAFETY: a slice of zero-sized items occupies no memory, so a dangling, aligned
    // pointer is valid for any length up to `usize::MAX`.
    let huge: &[()] = unsafe {
        std::slice::from_raw_parts(std::ptr::NonNull::<()>::dangling().as_ptr(), usize::MAX)
    };
    let half = 1_usize << (usize::BITS - 1);
    let lengths = purrdf_par::map_chunks(huge, half, |index, chunk| (index, chunk.len()));
    assert_eq!(lengths, vec![(0, half), (1, usize::MAX - half)]);
}

/// A plan of `usize::MAX` chunks whose first chunk stops it hands each index out at most
/// once: with several helpers claiming after the stop, a wrapped counter would run index
/// zero again.
#[test]
fn a_plan_of_usize_max_chunks_runs_each_index_at_most_once() {
    // SAFETY: as above, a slice of zero-sized items needs no memory.
    let huge: &[()] = unsafe {
        std::slice::from_raw_parts(std::ptr::NonNull::<()>::dangling().as_ptr(), usize::MAX)
    };
    let runs_of_zero = AtomicUsize::new(0);
    for pool in pools() {
        pool.install(|| {
            purrdf_par::for_each_until(huge, |index, ()| {
                if index == 0 {
                    runs_of_zero.fetch_add(1, Ordering::SeqCst);
                }
                ControlFlow::Break(())
            });
        })
        .expect("install");
        assert_eq!(runs_of_zero.swap(0, Ordering::SeqCst), 1);
    }
}
