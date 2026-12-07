// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The per-chunk result slots a plan writes and its caller reads in chunk order.

use std::collections::TryReserveError;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Lock without treating a poisoned lock as failure: every critical section is a store or a
/// take that cannot panic, and a panicking chunk is caught outside any lock.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The value a slot's writer stored.
///
/// A slot is read only after its plan returned without a panic, and a plan returns only
/// after every chunk ran, so the writer has stored its value.
pub(crate) fn finished<T>(slot: Mutex<Option<T>>) -> T {
    slot.into_inner()
        .unwrap_or_else(PoisonError::into_inner)
        .expect("INVARIANT: a plan that returned without a panic ran every chunk, and each chunk stores its slot")
}

/// One slot per chunk, each written by exactly the thread that ran that chunk.
pub(crate) struct Slots<R>(Vec<Mutex<Option<R>>>);

impl<R> Slots<R> {
    pub(crate) fn new(chunks: usize) -> Self {
        Self((0..chunks).map(|_| Mutex::new(None)).collect())
    }

    /// As [`new`](Self::new), refusing with the allocator's error instead of aborting.
    pub(crate) fn try_new(chunks: usize) -> Result<Self, TryReserveError> {
        let mut slots = Vec::new();
        slots.try_reserve_exact(chunks)?;
        slots.extend((0..chunks).map(|_| Mutex::new(None)));
        Ok(Self(slots))
    }

    /// Store chunk `index`'s result.
    pub(crate) fn put(&self, index: usize, value: R) {
        *lock(&self.0[index]) = Some(value);
    }

    /// The results in chunk order.
    pub(crate) fn into_vec(self) -> Vec<R> {
        self.0.into_iter().map(finished).collect()
    }

    /// As [`into_vec`](Self::into_vec), refusing with the allocator's error instead of
    /// aborting.
    pub(crate) fn try_into_vec(self) -> Result<Vec<R>, TryReserveError> {
        let mut out = Vec::new();
        out.try_reserve_exact(self.0.len())?;
        out.extend(self.0.into_iter().map(finished));
        Ok(out)
    }
}
