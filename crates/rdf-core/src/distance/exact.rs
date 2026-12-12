// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The one body of the [`Exact`](super::Exact) law.
//!
//! Every function here is `#[inline(always)]` and generic, and none is called directly
//! by a consumer: `dispatch` compiles each of them once per path (portable, and AVX2 and
//! AVX-512F on `x86_64`) by inlining the same source into differently-featured wrappers.
//! So there is one source order, and every path is a compilation of it.
//!
//! The formulation is load-bearing. A fold written `acc[l] += a[16 * c + l] * b[..]`
//! hides the lanes' independence behind index arithmetic and compiles to scalar code;
//! the fold below walks whole sixteen-element arrays (`as_chunks`, the array form of
//! `chunks_exact`). Updating the dot lanes in place keeps the widening multiply
//! and add in the vector loop even for two `f32` inputs.
//!
//! Every operation is a [`Binary64`] method, which is the language operator on every
//! target but the x87, where it is the correctly rounded sequence `binary64` describes;
//! the token proves a [`Precision`](super::binary64::Precision) guard is alive.

use core::array;

use super::binary64::Binary64;
use super::{Bound, Bounded, Measure, NonFinite, RowsRef, Scalar};

/// The number of independent accumulators.
pub(crate) const LANES: usize = 16;

/// How many whole chunks are folded between bound tests: 64 elements.
pub(crate) const CHECKPOINT_CHUNKS: usize = 4;

/// The fixed pairwise tree over the sixteen lanes: `(l, l+8)`, `(l, l+4)`,
/// `(l, l+2)`, then `(0, 1)`.
#[allow(
    clippy::inline_always,
    reason = "the law's single body must be inlined into every dispatch wrapper so each \
              wrapper compiles it under its own target features"
)]
#[inline(always)]
pub(crate) fn tree(ops: Binary64<'_>, lanes: &[f64; LANES]) -> f64 {
    let s8: [f64; 8] = array::from_fn(|l| ops.add(lanes[l], lanes[l + 8]));
    let s4: [f64; 4] = array::from_fn(|l| ops.add(s8[l], s8[l + 4]));
    let s2: [f64; 2] = array::from_fn(|l| ops.add(s4[l], s4[l + 2]));
    ops.add(s2[0], s2[1])
}

/// `sum(a[i] · b[i])` under the exact law, over the operands' common prefix.
#[allow(
    clippy::inline_always,
    reason = "the law's single body must be inlined into every dispatch wrapper so each \
              wrapper compiles it under its own target features"
)]
#[allow(
    clippy::suboptimal_flops,
    reason = "the multiply and the add are deliberately separate roundings: a fused \
              multiply-add would make the bits depend on the target's FMA support"
)]
#[inline(always)]
pub(crate) fn dot<A: Scalar, B: Scalar>(ops: Binary64<'_>, a: &[A], b: &[B]) -> f64 {
    let len = a.len().min(b.len());
    let (chunks_a, tail_a) = a[..len].as_chunks::<LANES>();
    let (chunks_b, tail_b) = b[..len].as_chunks::<LANES>();
    let mut lanes = [0.0_f64; LANES];
    for (x, y) in chunks_a.iter().zip(chunks_b) {
        for (l, lane) in lanes.iter_mut().enumerate() {
            let product = ops.mul(x[l].widen(), y[l].widen());
            *lane = ops.add(*lane, product);
        }
    }
    let mut sum = tree(ops, &lanes);
    for (x, y) in tail_a.iter().zip(tail_b) {
        let product = ops.mul(x.widen(), y.widen());
        sum = ops.add(sum, product);
    }
    sum
}

/// `sum((a[i] - b[i])²)` under the exact law, abandoned once a checkpoint meets `bound`.
///
/// Every term is a square, so under round-to-nearest every lane is non-decreasing, and
/// the tree is monotone in each lane: a checkpoint's `tree(lanes)` is never above the
/// final value. So once one meets the bound the total does too, and stopping is
/// exact rather than approximate. Non-finiteness is tested **before** the bound at every
/// checkpoint, so an overflow is reported as an overflow even under a bound an infinity
/// would meet. A distance that is not abandoned is bit-identical to the full fold, because
/// the checkpoints only read the lanes.
#[allow(
    clippy::inline_always,
    reason = "the law's single body must be inlined into every dispatch wrapper so each \
              wrapper compiles it under its own target features"
)]
#[allow(
    clippy::suboptimal_flops,
    reason = "the multiply and the add are deliberately separate roundings: a fused \
              multiply-add would make the bits depend on the target's FMA support"
)]
#[inline(always)]
pub(crate) fn squared_euclidean_bounded<A: Scalar, B: Scalar>(
    ops: Binary64<'_>,
    a: &[A],
    b: &[B],
    bound: Bound,
) -> Bounded {
    let len = a.len().min(b.len());
    let (chunks_a, tail_a) = a[..len].as_chunks::<LANES>();
    let (chunks_b, tail_b) = b[..len].as_chunks::<LANES>();
    let mut lanes = [0.0_f64; LANES];
    for (block_a, block_b) in chunks_a
        .chunks(CHECKPOINT_CHUNKS)
        .zip(chunks_b.chunks(CHECKPOINT_CHUNKS))
    {
        for (x, y) in block_a.iter().zip(block_b) {
            lanes = array::from_fn(|l| {
                let delta = ops.sub(x[l].widen(), y[l].widen());
                let square = ops.mul(delta, delta);
                ops.add(lanes[l], square)
            });
        }
        if block_a.len() == CHECKPOINT_CHUNKS {
            let partial = tree(ops, &lanes);
            if let Err(cause) = finite(partial) {
                return Bounded::NonFinite(cause);
            }
            if bound.is_met_by(partial) {
                return Bounded::Beyond;
            }
        }
    }
    let mut sum = tree(ops, &lanes);
    for (x, y) in tail_a.iter().zip(tail_b) {
        let delta = ops.sub(x.widen(), y.widen());
        let square = ops.mul(delta, delta);
        sum = ops.add(sum, square);
    }
    if let Err(cause) = finite(sum) {
        return Bounded::NonFinite(cause);
    }
    if bound.is_met_by(sum) {
        return Bounded::Beyond;
    }
    Bounded::Below(sum)
}

/// `sum((a[i] - b[i])²)` under the exact law.
///
/// Literally the bounded fold with a bound no finite sum can meet, so there is one
/// squared-Euclidean body and the bounded form cannot drift from the full one. An
/// overflow retains the original value at the refusal checkpoint.
#[allow(
    clippy::inline_always,
    reason = "the law's single body must be inlined into every dispatch wrapper so each \
              wrapper compiles it under its own target features"
)]
#[inline(always)]
pub(crate) fn squared_euclidean<A: Scalar, B: Scalar>(
    ops: Binary64<'_>,
    a: &[A],
    b: &[B],
) -> Result<f64, NonFinite> {
    match squared_euclidean_bounded(ops, a, b, Bound::Above(f64::INFINITY)) {
        Bounded::Below(sum) => Ok(sum),
        Bounded::NonFinite(cause) => Err(cause),
        Bounded::Beyond => unreachable!("a finite distance cannot exceed infinity"),
    }
}

/// The finished distance under `measure`, retaining a non-finite refusal.
#[allow(
    clippy::inline_always,
    reason = "the law's single body must be inlined into every dispatch wrapper so each \
              wrapper compiles it under its own target features"
)]
#[inline(always)]
pub(crate) fn distance<A: Scalar, B: Scalar>(
    ops: Binary64<'_>,
    measure: Measure,
    a: &[A],
    a_norm: f64,
    b: &[B],
    b_norm: f64,
) -> Result<f64, NonFinite> {
    let value = match measure {
        Measure::SquaredEuclidean => return squared_euclidean(ops, a, b),
        Measure::NegativeDot => -dot(ops, a, b),
        Measure::Cosine => cosine(ops, dot(ops, a, b), a_norm, b_norm),
    };
    finite(value)
}

/// PURREMB's cosine distance from a finished dot product: one product, one quotient,
/// one subtraction, each rounded on its own.
#[allow(
    clippy::inline_always,
    reason = "the law's single body must be inlined into every dispatch wrapper so each \
              wrapper compiles it under its own target features"
)]
#[inline(always)]
pub(crate) fn cosine(ops: Binary64<'_>, dot: f64, a_norm: f64, b_norm: f64) -> f64 {
    let denominator = ops.mul(a_norm, b_norm);
    let quotient = ops.div(dot, denominator);
    ops.sub(1.0, quotient)
}

/// [`distance`], permitted to stop once the answer cannot clear `bound`.
#[allow(
    clippy::inline_always,
    reason = "the law's single body must be inlined into every dispatch wrapper so each \
              wrapper compiles it under its own target features"
)]
#[inline(always)]
pub(crate) fn distance_bounded<A: Scalar, B: Scalar>(
    ops: Binary64<'_>,
    measure: Measure,
    a: &[A],
    a_norm: f64,
    b: &[B],
    b_norm: f64,
    bound: Bound,
) -> Bounded {
    if measure == Measure::SquaredEuclidean {
        return squared_euclidean_bounded(ops, a, b, bound);
    }
    match distance(ops, measure, a, a_norm, b, b_norm) {
        Err(cause) => Bounded::NonFinite(cause),
        Ok(value) if bound.is_met_by(value) => Bounded::Beyond,
        Ok(value) => Bounded::Below(value),
    }
}

/// A finished value, retaining the original bits when it is not finite.
#[allow(
    clippy::inline_always,
    reason = "the law's single body must be inlined into every dispatch wrapper so each \
              wrapper compiles it under its own target features"
)]
#[inline(always)]
pub(crate) fn finite(value: f64) -> Result<f64, NonFinite> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(NonFinite {
            bits: value.to_bits(),
        })
    }
}

/// Every row of `rows` against `query`, in row order.
///
/// The measure is matched once, outside the row loop, so the loop over rows is one
/// monomorphic kernel per measure with no dispatch inside it.
#[allow(
    clippy::inline_always,
    reason = "the law's single body must be inlined into every dispatch wrapper so each \
              wrapper compiles it under its own target features"
)]
#[inline(always)]
pub(crate) fn distances<Q: Scalar, T: Scalar>(
    ops: Binary64<'_>,
    measure: Measure,
    query: &[Q],
    query_norm: f64,
    rows: RowsRef<'_, T>,
    out: &mut [Result<f64, NonFinite>],
) {
    assert_eq!(
        query.len(),
        rows.dims(),
        "the query has {} components but the rows have {}",
        query.len(),
        rows.dims()
    );
    assert_eq!(
        out.len(),
        rows.rows(),
        "{} output slots for {} rows",
        out.len(),
        rows.rows()
    );
    match measure {
        Measure::SquaredEuclidean => {
            for (row, slot) in out.iter_mut().enumerate() {
                *slot = squared_euclidean(ops, query, rows.row(row));
            }
        }
        Measure::NegativeDot => {
            for (row, slot) in out.iter_mut().enumerate() {
                *slot = finite(-dot(ops, query, rows.row(row)));
            }
        }
        Measure::Cosine => {
            for (row, slot) in out.iter_mut().enumerate() {
                let value = cosine(
                    ops,
                    dot(ops, query, rows.row(row)),
                    query_norm,
                    rows.norm(row),
                );
                *slot = finite(value);
            }
        }
    }
}

/// The rows named by `ids` against `query`, in `ids` order.
#[allow(
    clippy::inline_always,
    reason = "the law's single body must be inlined into every dispatch wrapper so each \
              wrapper compiles it under its own target features"
)]
#[inline(always)]
pub(crate) fn distances_indexed<Q: Scalar, T: Scalar>(
    ops: Binary64<'_>,
    measure: Measure,
    query: &[Q],
    query_norm: f64,
    rows: RowsRef<'_, T>,
    ids: &[usize],
    out: &mut [Result<f64, NonFinite>],
) {
    assert_eq!(
        query.len(),
        rows.dims(),
        "the query has {} components but the rows have {}",
        query.len(),
        rows.dims()
    );
    assert_eq!(
        out.len(),
        ids.len(),
        "{} output slots for {} ids",
        out.len(),
        ids.len()
    );
    match measure {
        Measure::SquaredEuclidean => {
            for (&row, slot) in ids.iter().zip(out.iter_mut()) {
                *slot = squared_euclidean(ops, query, rows.row(row));
            }
        }
        Measure::NegativeDot => {
            for (&row, slot) in ids.iter().zip(out.iter_mut()) {
                *slot = finite(-dot(ops, query, rows.row(row)));
            }
        }
        Measure::Cosine => {
            for (&row, slot) in ids.iter().zip(out.iter_mut()) {
                let value = cosine(
                    ops,
                    dot(ops, query, rows.row(row)),
                    query_norm,
                    rows.norm(row),
                );
                *slot = finite(value);
            }
        }
    }
}
