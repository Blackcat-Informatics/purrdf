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
    settle_pair(left, right)
}

/// The pair of results of a `join`, or the panic it resumes: the first closure's when both
/// panicked.
///
/// The second closure's payload is dropped under `catch_unwind` before the first resumes, so
/// a payload whose destructor panics cannot start a second unwind on top of the first; the
/// payload of that destructor's panic is leaked.
pub(crate) fn settle_pair<RA, RB>(
    left: std::thread::Result<RA>,
    right: std::thread::Result<RB>,
) -> (RA, RB) {
    match (left, right) {
        (Ok(left), Ok(right)) => (left, right),
        (Err(first), Err(second)) => {
            if let Err(again) = catch_unwind(AssertUnwindSafe(|| drop(second))) {
                core::mem::forget(again);
            }
            resume_unwind(first)
        }
        (Err(payload), Ok(_)) | (Ok(_), Err(payload)) => resume_unwind(payload),
    }
}
