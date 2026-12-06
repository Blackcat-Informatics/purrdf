// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The threaded scheduler, for every target with threads.

#[allow(
    unsafe_code,
    reason = "the one lifetime erasure that lets already-running workers run a closure \
              borrowed from the caller's stack; its argument is stated in the module"
)]
mod region;

#[allow(
    unsafe_code,
    reason = "the type-erased stack job a worker runs while its owner waits; its argument is \
              stated in the module"
)]
mod job;

mod busy;
mod pool;

pub(crate) use pool::run_region;
pub use pool::{
    Pool, PoolBuilder, broadcast, current_num_threads, current_thread_index, init, join,
};
