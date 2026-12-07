// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Whether the current thread is running a chunk of a plan or the second closure of a `join`.
//!
//! On a pool, that work has an owner blocked until it returns, and the owner takes no work
//! while it waits, so a call that needs every worker to take part (`broadcast`) cannot
//! complete from there. The mark is set on every route that runs such work, whichever thread
//! runs it and whether or not another thread waits, so a `broadcast` from it is refused the
//! same way on every run and on every target.

use core::cell::Cell;

std::thread_local! {
    static BUSY: Cell<usize> = const { Cell::new(0) };
}

/// Marks the current thread as running work somebody waits on, until dropped.
pub(crate) struct Busy(());

/// Mark the current thread busy until the returned guard drops.
pub(crate) fn enter() -> Busy {
    BUSY.with(|busy| busy.set(busy.get() + 1));
    Busy(())
}

impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.with(|busy| busy.set(busy.get() - 1));
    }
}

/// Whether the current thread is inside work somebody waits on.
pub(crate) fn is_busy() -> bool {
    BUSY.with(|busy| busy.get() > 0)
}

/// Run `f` marked busy.
pub(crate) fn run_busy<R>(f: impl FnOnce() -> R) -> R {
    let _busy = enter();
    f()
}
