// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The single-threaded scheduler, for targets without threads.
//!
//! Every plan runs in chunk order on the calling thread, so the results are the ones the
//! threaded scheduler produces at any thread count.

use core::sync::atomic::AtomicUsize;
use std::sync::OnceLock;

use crate::claim::{Body, Claimer};
use crate::error::PoolError;

/// A pool on a target without threads: it runs everything on the calling thread.
#[derive(Debug)]
pub struct Pool(());

/// Builds a [`Pool`].
#[derive(Clone, Debug, Default)]
pub struct PoolBuilder {
    threads: Option<usize>,
}

impl PoolBuilder {
    /// The requested thread count, validated when the pool is built. This target has one
    /// thread whatever is requested.
    #[must_use]
    pub const fn threads(mut self, threads: usize) -> Self {
        self.threads = Some(threads);
        self
    }

    /// A closure each worker would run first. This target has no workers, so it never runs.
    #[must_use]
    pub fn start_handler(self, _handler: impl Fn(usize) + Send + Sync + 'static) -> Self {
        self
    }

    /// Build the pool.
    ///
    /// # Errors
    ///
    /// [`PoolError::ZeroThreads`] for a count of zero.
    pub fn build(self) -> Result<Pool, PoolError> {
        if self.threads == Some(0) {
            return Err(PoolError::ZeroThreads);
        }
        Ok(Pool(()))
    }

    /// Make the pool the default.
    ///
    /// # Errors
    ///
    /// As [`build`](Self::build), and [`PoolError::DefaultAlreadyStarted`] on a second call.
    pub fn build_default(self) -> Result<(), PoolError> {
        let pool = self.build()?;
        DEFAULT
            .set(pool)
            .map_err(|_| PoolError::DefaultAlreadyStarted)
    }
}

static DEFAULT: OnceLock<Pool> = OnceLock::new();

impl Pool {
    /// A pool of `threads` workers; this target runs on one thread whatever is requested.
    ///
    /// # Errors
    ///
    /// [`PoolError::ZeroThreads`] for a count of zero.
    pub fn new(threads: usize) -> Result<Self, PoolError> {
        Self::builder().threads(threads).build()
    }

    /// A builder.
    #[must_use]
    pub const fn builder() -> PoolBuilder {
        PoolBuilder { threads: None }
    }

    /// The number of threads: one.
    #[must_use]
    pub const fn threads(&self) -> usize {
        1
    }

    /// Run `f` in place.
    ///
    /// # Errors
    ///
    /// Never on this target; the signature is the threaded one's.
    pub fn install<R: Send>(&self, f: impl FnOnce() -> R + Send) -> Result<R, PoolError> {
        Ok(f())
    }

    /// Run `f` once, with index zero.
    ///
    /// # Errors
    ///
    /// [`PoolError::BroadcastInsidePlan`] as for the free function [`broadcast`].
    pub fn broadcast<R: Send>(&self, f: impl Fn(usize) -> R + Sync) -> Result<Vec<R>, PoolError> {
        broadcast(f)
    }
}

/// Nothing to start on this target.
///
/// # Errors
///
/// Never on this target; the signature is the threaded one's.
pub fn init() -> Result<(), PoolError> {
    Ok(())
}

/// The number of threads parallel work runs on: one.
#[must_use]
pub const fn current_num_threads() -> usize {
    1
}

/// No thread belongs to a pool on this target.
#[must_use]
pub const fn current_thread_index() -> Option<usize> {
    None
}

/// Run a chunk plan in place, in chunk order.
pub(crate) fn run_region(total: usize, body: &Body<'_>) {
    let next = AtomicUsize::new(0);
    // Marked busy, as on the threaded scheduler, so a `broadcast` inside a chunk is refused
    // on every target.
    crate::busy::run_busy(|| body(&Claimer::new(&next, total)));
}

/// Run `a`, then `b`, and return both results.
///
/// # Panics
///
/// Resumes a panic raised by a closure.
pub fn join<A, B, RA, RB>(a: A, b: B) -> (RA, RB)
where
    A: FnOnce() -> RA + Send,
    B: FnOnce() -> RB + Send,
    RA: Send,
    RB: Send,
{
    crate::in_place::join(a, b)
}

/// Run `f` once, with index zero, and return its result.
///
/// # Errors
///
/// [`PoolError::BroadcastInsidePlan`] from inside a chunk of a plan or the second closure of
/// a `join`, as on the threaded scheduler.
pub fn broadcast<R: Send>(f: impl Fn(usize) -> R + Sync) -> Result<Vec<R>, PoolError> {
    if crate::busy::is_busy() {
        return Err(PoolError::BroadcastInsidePlan);
    }
    Ok(vec![crate::busy::run_busy(|| f(0))])
}
