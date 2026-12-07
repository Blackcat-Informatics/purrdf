// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Data-parallel operations over a fixed chunk plan.
//!
//! Every operation here splits its input into chunks by a plan that is a pure function of
//! the input length and a chunk length, lets the participating threads claim chunk indexes
//! from one counter, and writes each chunk's result into that chunk's own slot. The result
//! is read back in chunk order, so it is the value a single thread computes in a loop
//! whatever the order threads happen to finish in. It does not depend on the thread count
//! when each chunk's value depends only on the chunk, which holds for every operation here
//! except where [`map_chunks_init`] says otherwise.

use core::ops::ControlFlow;
use std::collections::TryReserveError;
use std::sync::Mutex;

use crate::claim::Claimer;
use crate::plan::chunk_len_for_threads;
use crate::slot::{Slots, lock};
use crate::{current_num_threads, run_region};

/// The number of chunks `len` items make at `chunk_len` per chunk (a length of zero is read
/// as one).
fn chunk_count(len: usize, chunk_len: usize) -> usize {
    len.div_ceil(chunk_len.max(1))
}

/// The `index`th chunk of `items`.
fn chunk_of<T>(items: &[T], chunk_len: usize, index: usize) -> &[T] {
    let start = index * chunk_len;
    // Clamped before the addition: a plan over a slice of zero-sized items can be long enough
    // for `start + chunk_len` to overflow.
    &items[start..start + chunk_len.min(items.len() - start)]
}

/// Run `f` on each index in `0..count`, each exactly once, on any of the pool's threads.
///
/// `f` runs concurrently with itself; it communicates through shared state of its own.
/// A panic in `f` stops the indexes not yet claimed and is resumed on the caller after the
/// running ones finish.
///
/// # Panics
///
/// Resumes a panic raised by a closure, after the running chunks finish. Called from a
/// thread outside every pool it starts the default pool on first use, and panics if the
/// operating system refuses a worker thread; call [`init`](crate::init) at startup to get
/// that failure as an error instead.
pub fn for_each_index(count: usize, f: impl Fn(usize) + Sync) {
    run_region(count, &|claimer: &Claimer<'_>| {
        while let Some(index) = claimer.claim() {
            f(index);
        }
    });
}

/// Run `f` on each item with its index until one returns [`ControlFlow::Break`]; indexes not
/// yet claimed then never run, and those already claimed finish.
///
/// Which indexes ran before a break is a scheduling matter, so a caller that must pick among
/// failures records each one's index and selects by index itself.
///
/// # Panics
///
/// Resumes a panic raised by a closure, after the running chunks finish. Called from a
/// thread outside every pool it starts the default pool on first use, and panics if the
/// operating system refuses a worker thread; call [`init`](crate::init) at startup to get
/// that failure as an error instead.
pub fn for_each_until<T: Sync>(items: &[T], f: impl Fn(usize, &T) -> ControlFlow<()> + Sync) {
    run_region(items.len(), &|claimer: &Claimer<'_>| {
        while let Some(index) = claimer.claim() {
            if f(index, &items[index]).is_break() {
                claimer.cancel();
                return;
            }
        }
    });
}

/// Map each chunk of `chunk_len` consecutive items to a value; the values come back in chunk
/// order. `f` receives the chunk's index and the chunk. A chunk length of zero is read as one.
///
/// # Panics
///
/// Resumes a panic raised by a closure, after the running chunks finish. Called from a
/// thread outside every pool it starts the default pool on first use, and panics if the
/// operating system refuses a worker thread; call [`init`](crate::init) at startup to get
/// that failure as an error instead.
pub fn map_chunks<T: Sync, R: Send>(
    items: &[T],
    chunk_len: usize,
    f: impl Fn(usize, &[T]) -> R + Sync,
) -> Vec<R> {
    let chunk_len = chunk_len.max(1);
    let slots = Slots::new(chunk_count(items.len(), chunk_len));
    for_each_index(chunk_count(items.len(), chunk_len), |index| {
        slots.put(index, f(index, chunk_of(items, chunk_len, index)));
    });
    slots.into_vec()
}

/// [`map_chunks`] that refuses with the allocator's error instead of aborting when the
/// per-chunk slots or the result cannot be allocated. The values and their order are those of
/// [`map_chunks`].
///
/// Both allocations are made before any chunk runs, and both are live together while the
/// chunks run; [`try_map_chunks_footprint`] is their combined size.
///
/// # Errors
///
/// [`TryReserveError`] when the slots or the result vector cannot be reserved; no chunk has
/// run then.
///
/// # Panics
///
/// As [`map_chunks`].
pub fn try_map_chunks<T: Sync, R: Send>(
    items: &[T],
    chunk_len: usize,
    f: impl Fn(usize, &[T]) -> R + Sync,
) -> Result<Vec<R>, TryReserveError> {
    let chunk_len = chunk_len.max(1);
    let count = chunk_count(items.len(), chunk_len);
    let mut out = Vec::new();
    out.try_reserve_exact(count)?;
    let slots = Slots::try_new(count)?;
    for_each_index(count, |index| {
        slots.put(index, f(index, chunk_of(items, chunk_len, index)));
    });
    out.extend(slots.finished());
    Ok(out)
}

/// The bytes [`try_map_chunks`] allocates, at its peak, to map `len` items in chunks of
/// `chunk_len` into values of type `R`: the per-chunk slots plus the result vector, which are
/// live together while the chunks run. A caller that admits memory charges this before the
/// call. A chunk length of zero is read as one.
///
/// `None` when the total does not fit in `usize`, which is a plan [`try_map_chunks`] refuses.
#[must_use]
pub fn try_map_chunks_footprint<R>(len: usize, chunk_len: usize) -> Option<usize> {
    let count = chunk_count(len, chunk_len);
    let slots = count.checked_mul(Slots::<R>::SLOT_BYTES)?;
    let result = count.checked_mul(size_of::<R>())?;
    slots.checked_add(result)
}

/// [`map_chunks`] with a state built by `init` on each participating thread, the first time
/// it takes a chunk, and handed to every chunk that thread runs.
///
/// A thread that takes no chunk builds no state. Which chunks share a state is a scheduling
/// matter, so the result is independent of it only if `f` leaves no trace of the state in
/// its value.
///
/// # Panics
///
/// Resumes a panic raised by a closure, after the running chunks finish. Called from a
/// thread outside every pool it starts the default pool on first use, and panics if the
/// operating system refuses a worker thread; call [`init`](crate::init) at startup to get
/// that failure as an error instead.
pub fn map_chunks_init<T: Sync, S, R: Send>(
    items: &[T],
    chunk_len: usize,
    init: impl Fn() -> S + Sync,
    f: impl Fn(&mut S, usize, &[T]) -> R + Sync,
) -> Vec<R> {
    let chunk_len = chunk_len.max(1);
    let count = chunk_count(items.len(), chunk_len);
    let slots = Slots::new(count);
    run_region(count, &|claimer: &Claimer<'_>| {
        let mut state = None;
        while let Some(index) = claimer.claim() {
            let state = state.get_or_insert_with(&init);
            slots.put(index, f(state, index, chunk_of(items, chunk_len, index)));
        }
    });
    slots.into_vec()
}

/// Map every item, in order. The chunk plan follows [`current_num_threads`]; the result does
/// not depend on it.
///
/// # Panics
///
/// Resumes a panic raised by a closure, after the running chunks finish. Called from a
/// thread outside every pool it starts the default pool on first use, and panics if the
/// operating system refuses a worker thread; call [`init`](crate::init) at startup to get
/// that failure as an error instead.
pub fn map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    flatten(map_chunks(
        items,
        auto_chunk_len(items.len()),
        |_, chunk| chunk.iter().map(&f).collect::<Vec<R>>(),
    ))
}

/// [`map`] with a per-thread state, as in [`map_chunks_init`].
///
/// # Panics
///
/// Resumes a panic raised by a closure, after the running chunks finish. Called from a
/// thread outside every pool it starts the default pool on first use, and panics if the
/// operating system refuses a worker thread; call [`init`](crate::init) at startup to get
/// that failure as an error instead.
pub fn map_init<T: Sync, S, R: Send>(
    items: &[T],
    init: impl Fn() -> S + Sync,
    f: impl Fn(&mut S, &T) -> R + Sync,
) -> Vec<R> {
    flatten(map_chunks_init(
        items,
        auto_chunk_len(items.len()),
        init,
        |state, _, chunk| chunk.iter().map(|item| f(state, item)).collect::<Vec<R>>(),
    ))
}

/// Map every item by mutable reference, in order.
///
/// # Panics
///
/// Resumes a panic raised by a closure, after the running chunks finish. Called from a
/// thread outside every pool it starts the default pool on first use, and panics if the
/// operating system refuses a worker thread; call [`init`](crate::init) at startup to get
/// that failure as an error instead.
pub fn map_mut<T: Send, R: Send>(items: &mut [T], f: impl Fn(&mut T) -> R + Sync) -> Vec<R> {
    let chunk_len = auto_chunk_len(items.len());
    let chunks: Vec<Mutex<Option<&mut [T]>>> = items
        .chunks_mut(chunk_len)
        .map(|chunk| Mutex::new(Some(chunk)))
        .collect();
    let slots = Slots::new(chunks.len());
    for_each_index(chunks.len(), |index| {
        let taken = lock(&chunks[index]).take();
        if let Some(chunk) = taken {
            slots.put(index, chunk.iter_mut().map(&f).collect::<Vec<R>>());
        }
    });
    flatten(slots.into_vec())
}

/// Run `f` on every item.
///
/// # Panics
///
/// Resumes a panic raised by a closure, after the running chunks finish. Called from a
/// thread outside every pool it starts the default pool on first use, and panics if the
/// operating system refuses a worker thread; call [`init`](crate::init) at startup to get
/// that failure as an error instead.
pub fn for_each<T: Sync>(items: &[T], f: impl Fn(&T) + Sync) {
    let chunk_len = auto_chunk_len(items.len()).max(1);
    for_each_index(chunk_count(items.len(), chunk_len), |index| {
        chunk_of(items, chunk_len, index).iter().for_each(&f);
    });
}

/// The chunk length [`map`] and its relatives use: about four chunks per thread.
fn auto_chunk_len(len: usize) -> usize {
    chunk_len_for_threads(len, current_num_threads(), 1)
}

fn flatten<R>(chunks: Vec<Vec<R>>) -> Vec<R> {
    let mut out = Vec::with_capacity(chunks.iter().map(Vec::len).sum());
    for chunk in chunks {
        out.extend(chunk);
    }
    out
}
