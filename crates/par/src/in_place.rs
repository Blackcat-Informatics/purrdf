// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `join` on one thread.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

/// Run `a`, then `b`, even when `a` panics, and return both results; an unwinding panic is
/// resumed afterwards, `a`'s first. Under `panic = "abort"` a panic ends the process at once,
/// so `b` does not run. This is what [`join`](crate::join) does when no other thread
/// takes `b`, so a caller sees the same effects and the same panic whichever thread runs it.
pub(crate) fn join<A, B, RA, RB>(a: A, b: B) -> (RA, RB)
where
    A: FnOnce() -> RA,
    B: FnOnce() -> RB,
{
    let left = catch_unwind(AssertUnwindSafe(a));
    // `b` runs marked busy, as it does when another thread runs it: whether a `broadcast`
    // inside it is refused must not depend on which thread took it.
    let right = catch_unwind(AssertUnwindSafe(|| crate::busy::run_busy(b)));
    settle_pair(left, right)
}

/// The pair of results of a `join`, or the panic it resumes: the first closure's when both
/// panicked.
///
/// The value a surviving closure returned, or the second closure's payload, is dropped under
/// `catch_unwind` before the panic resumes, so a destructor that panics cannot start a second
/// unwind on top of it; the payload of that destructor's panic is leaked.
pub(crate) fn settle_pair<RA, RB>(
    left: std::thread::Result<RA>,
    right: std::thread::Result<RB>,
) -> (RA, RB) {
    match (left, right) {
        (Ok(left), Ok(right)) => (left, right),
        (Err(first), Err(second)) => {
            dispose(second);
            resume_unwind(first)
        }
        (Err(payload), Ok(value)) => {
            dispose(value);
            resume_unwind(payload)
        }
        (Ok(value), Err(payload)) => {
            dispose(value);
            resume_unwind(payload)
        }
    }
}

/// Drop `value` under `catch_unwind`, so a destructor that panics cannot start a second
/// unwind on top of the panic about to be resumed; the payload of that destructor's panic is
/// leaked.
pub(crate) fn dispose<T>(value: T) {
    if let Err(again) = catch_unwind(AssertUnwindSafe(|| drop(value))) {
        core::mem::forget(again);
    }
}
