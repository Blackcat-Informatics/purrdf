// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Row tables that return their memory as they are read.
//!
//! A frozen dataset stores each row table as one boxed slice, which the
//! allocator can only release whole. [`Draining`] cuts such a table into
//! fixed-size segments once, from the tail so each cut shrinks the original
//! allocation in place, and then yields the rows in their original order
//! while freeing every segment as soon as its last row is taken.

use std::vec;

/// Rows per segment. A segment is the unit of release, so the transient cost
/// of cutting is at most one segment beyond the table itself.
pub(super) const SEGMENT_ROWS: usize = 1 << 16;

/// An owning iterator over a row table that frees each segment once consumed.
pub(crate) struct Draining<T> {
    /// Segments not yet started; the next one to read is the last element.
    pending: Vec<Vec<T>>,
    /// The segment being read.
    current: vec::IntoIter<T>,
}

impl<T> Draining<T> {
    /// Take ownership of `rows`, preserving their order.
    pub(crate) fn new(rows: Box<[T]>) -> Self {
        let mut head = rows.into_vec();
        let mut pending = Vec::with_capacity(head.len() / SEGMENT_ROWS + 1);
        while head.len() > SEGMENT_ROWS {
            let tail = head.split_off(head.len() - SEGMENT_ROWS);
            // The cut leaves the original allocation sized for the whole
            // table; shrinking returns the cut rows' pages to the allocator.
            head.shrink_to_fit();
            pending.push(tail);
        }
        // The tail-first cuts are already reversed: the head is read first.
        let current = head.into_iter();
        Self { pending, current }
    }
}

impl<T> Iterator for Draining<T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        loop {
            if let Some(row) = self.current.next() {
                return Some(row);
            }
            // Replacing the exhausted segment drops its buffer.
            self.current = self.pending.pop()?.into_iter();
        }
    }
}
