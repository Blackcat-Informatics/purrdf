// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Chunk geometry.

/// The fork-join chunk geometry every parallel engine shares: about four chunks per worker
/// of `threads`, so threads that finish early claim more and ragged per-item costs balance,
/// and never fewer than `min_chunk` items per chunk, so a worker is not handed a sliver
/// dominated by per-chunk overhead. `threads == 0` is read as one.
///
/// A pure function of its arguments: a caller that needs a host-independent plan passes a
/// fixed `threads`, one that should track the pool passes [`current_num_threads`].
///
/// [`current_num_threads`]: crate::current_num_threads
#[must_use]
pub fn chunk_len_for_threads(len: usize, threads: usize, min_chunk: usize) -> usize {
    (len / (threads.max(1) * 4)).max(min_chunk)
}
