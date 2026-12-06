// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `join` on one thread.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

/// Run `a`, then `b`, even when `a` panics, and return both results; a panic is resumed
/// afterwards, `a`'s first. This is what [`join`](crate::join) does when no other thread
/// takes `b`, so a caller sees the same effects and the same panic whichever thread runs it.
pub(crate) fn join<A, B, RA, RB>(a: A, b: B) -> (RA, RB)
where
    A: FnOnce() -> RA,
    B: FnOnce() -> RB,
{
    let left = catch_unwind(AssertUnwindSafe(a));
    let right = catch_unwind(AssertUnwindSafe(b));
    match (left, right) {
        (Ok(left), Ok(right)) => (left, right),
        (Err(payload), _) | (Ok(_), Err(payload)) => resume_unwind(payload),
    }
}
