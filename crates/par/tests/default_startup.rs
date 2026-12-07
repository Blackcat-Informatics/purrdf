// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Configuring the default pool from several threads at once starts one pool: the losers
//! are refused before they start a thread or run a start handler. This is its own test
//! binary because the default pool is process-wide.

#![cfg(not(target_arch = "wasm32"))]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

use purrdf_par::{Pool, PoolError};

#[test]
fn racing_default_configurations_start_exactly_one_pool() {
    const RACERS: usize = 8;
    const WORKERS: usize = 2;
    let started = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(RACERS));
    let outcomes: Vec<Result<(), PoolError>> = std::thread::scope(|scope| {
        // Every racer must be spawned before any is joined: they all wait on one barrier.
        let mut handles = Vec::with_capacity(RACERS);
        for _ in 0..RACERS {
            let (started, barrier) = (Arc::clone(&started), Arc::clone(&barrier));
            handles.push(scope.spawn(move || {
                barrier.wait();
                Pool::builder()
                    .threads(WORKERS)
                    .start_handler(move |_| {
                        started.fetch_add(1, Ordering::SeqCst);
                    })
                    .build_default()
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("a racer does not panic"))
            .collect()
    });
    assert_eq!(outcomes.iter().filter(|outcome| outcome.is_ok()).count(), 1);
    assert!(
        outcomes
            .iter()
            .filter_map(|outcome| outcome.as_ref().err())
            .all(|error| matches!(error, PoolError::DefaultAlreadyStarted))
    );
    // Start handlers run on the workers as they start; wait for the winner's to finish.
    purrdf_par::broadcast(|_| ()).expect("the default pool runs a broadcast");
    assert_eq!(started.load(Ordering::SeqCst), WORKERS);
}
