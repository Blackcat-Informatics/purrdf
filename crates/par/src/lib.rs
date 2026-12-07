// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Structured parallelism for PurRDF.
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/par.html>
//!
//! This crate is the one place the workspace runs work on more than one thread. It offers a
//! small, fixed set of operations. Each plan operation, [`join`] and the sort returns the
//! value a single thread computes in a loop, in chunk order, whatever order the threads
//! finish in, and whatever the thread count when the callbacks do not observe the worker, the
//! pool size or per-thread state. [`broadcast`] returns one value per worker, so its result
//! follows the pool size.
//!
//! # The model
//!
//! * A [`Pool`] is a fixed set of worker threads that live as long as the pool. Parallel work
//!   started from a thread that belongs to no pool runs on the *default pool*, which starts
//!   on first use with the host's thread count unless [`PoolBuilder::build_default`]
//!   configured it first. [`Pool::install`] runs a closure on a worker of a chosen pool, and
//!   everything the closure starts runs on that pool.
//! * A *chunk plan* splits an input into chunks by a pure function of its length and a chunk
//!   length ([`chunk_len_for_threads`] is the plan most callers use). The threads working on
//!   a plan claim chunk indexes from one atomic counter, in increasing order, and write each
//!   chunk's result into that chunk's own slot. The caller reads the slots in chunk order, so
//!   the output never depends on which thread ran which chunk.
//! * A thread that starts a plan from inside a worker takes part in it itself and invites
//!   idle workers to help, and it waits only for chunks that another thread is already
//!   running. A plan therefore finishes even when every other worker is busy, and nested
//!   parallelism cannot deadlock.
//! * A panic in a chunk cancels the chunks not yet claimed and is resumed, with its original
//!   payload, on the thread that started the plan once the running chunks have finished.
//!   Only unwinding panics are resumed: under `panic = "abort"` a panic ends the process.
//!
//! # Operations
//!
//! [`map`], [`map_init`], [`map_mut`], [`map_chunks`], [`try_map_chunks`] (with [`try_map_chunks_footprint`]),
//! [`map_chunks_init`], [`for_each`], [`for_each_index`], [`for_each_until`], [`join`],
//! [`sort_unstable_by`] and [`broadcast`], with [`current_num_threads`] and
//! [`current_thread_index`] to read the pool the caller is on.
//!
//! # Targets
//!
//! On `wasm32-unknown-unknown` there are no threads. Every plan runs in chunk order on the
//! calling thread, [`current_num_threads`] is one, and the results are those of the threaded
//! build for callbacks that do not observe the pool. The crate has no Cargo features and no optional dependency.
//!
//! # Per-thread state
//!
//! Workers are long-lived threads, so state a worker keeps in a thread-local (a plan cache, a
//! floating-point environment installed by a [`PoolBuilder::start_handler`]) survives from
//! one plan to the next, and [`broadcast`] reaches every worker to set it.

#![deny(unsafe_code)]

mod busy;
mod claim;
mod error;
mod in_place;
mod ops;
mod plan;
mod slot;
mod sort;

#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(not(target_arch = "wasm32"))]
use native as scheduler;

#[cfg(target_arch = "wasm32")]
mod inline;
#[cfg(target_arch = "wasm32")]
use inline as scheduler;

pub use error::PoolError;
pub use ops::{
    for_each, for_each_index, for_each_until, map, map_chunks, map_chunks_init, map_init, map_mut,
    try_map_chunks, try_map_chunks_footprint,
};
pub use plan::chunk_len_for_threads;
pub use scheduler::{
    Pool, PoolBuilder, broadcast, current_num_threads, current_thread_index, init, join,
};
pub use sort::sort_unstable_by;

use scheduler::run_region;
