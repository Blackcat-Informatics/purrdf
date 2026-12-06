// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Whether the current thread is running work another thread is waiting on.
//!
//! A worker that runs a chunk of a plan, or the second closure of a `join`, has an owner
//! blocked until it returns. That owner takes no work while it waits, so a call that needs
//! every worker to take part (`broadcast`) cannot complete from there.

use core::cell::Cell;

std::thread_local! {
    static BUSY: Cell<usize> = const { Cell::new(0) };
}

/// Marks the current thread as running work somebody waits on, until dropped.
pub(super) struct Busy(());

/// Mark the current thread busy until the returned guard drops.
pub(super) fn enter() -> Busy {
    BUSY.with(|busy| busy.set(busy.get() + 1));
    Busy(())
}

impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.with(|busy| busy.set(busy.get() - 1));
    }
}

/// Whether the current thread is inside work somebody waits on.
pub(super) fn is_busy() -> bool {
    BUSY.with(|busy| busy.get() > 0)
}
