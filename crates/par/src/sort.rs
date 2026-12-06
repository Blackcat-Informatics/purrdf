// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! An in-place ordered sort that splits across the pool.

use core::cmp::Ordering;

use crate::join;

/// A slice of at most this many items is sorted by the standard library's unstable sort.
const LEAF: usize = 2 * 1024;

/// A partition of at least this many items is sorted as two parallel halves; below it the
/// halves run one after the other on the same thread.
const SPLIT_FLOOR: usize = 8 * 1024;

/// Sort `items` by `compare`, in place, with the same order at every thread count.
///
/// The sort is unstable: items that compare equal may end up in either order, but in the
/// same order whatever the thread count, because the pivots, the partitions and the points
/// where the slice splits depend only on the items. It allocates nothing. Where `compare` is
/// a strict total order over the items, the result is the unique sorted order and equals the
/// standard library's `sort_unstable_by`.
pub fn sort_unstable_by<T: Send>(items: &mut [T], compare: impl Fn(&T, &T) -> Ordering + Sync) {
    let depth = 2 * (items.len().max(1).ilog2() as usize + 1);
    quicksort(items, &compare, depth);
}

fn quicksort<T: Send, C: Fn(&T, &T) -> Ordering + Sync>(
    items: &mut [T],
    compare: &C,
    depth: usize,
) {
    if items.len() <= LEAF || depth == 0 {
        // Past the depth limit the standard sort bounds the worst case at n log n.
        items.sort_unstable_by(compare);
        return;
    }
    let (less, equal_end) = partition(items, compare);
    let (left, rest) = items.split_at_mut(less);
    let (_, right) = rest.split_at_mut(equal_end - less);
    if left.len() + right.len() >= SPLIT_FLOOR {
        join(
            || quicksort(left, compare, depth - 1),
            || quicksort(right, compare, depth - 1),
        );
    } else {
        quicksort(left, compare, depth - 1);
        quicksort(right, compare, depth - 1);
    }
}

/// Partition `items` around a median-of-three pivot into three runs: those that compare
/// less than the pivot, those equal to it and those greater, and return where the first run
/// ends and where the second does.
fn partition<T, C: Fn(&T, &T) -> Ordering>(items: &mut [T], compare: &C) -> (usize, usize) {
    let last = items.len() - 1;
    let middle = last / 2;
    // Median of the first, middle and last items, moved to the front to act as the pivot.
    let median = if compare(&items[0], &items[middle]).is_lt() {
        if compare(&items[middle], &items[last]).is_lt() {
            middle
        } else if compare(&items[0], &items[last]).is_lt() {
            last
        } else {
            0
        }
    } else if compare(&items[0], &items[last]).is_lt() {
        0
    } else if compare(&items[middle], &items[last]).is_lt() {
        last
    } else {
        middle
    };
    items.swap(0, median);
    let Some((pivot, rest)) = items.split_first_mut() else {
        // Not reached: the caller passes more than `LEAF` items.
        return (0, 0);
    };
    let pivot = &*pivot;
    // Dijkstra's three-way partition of `rest` around `pivot`: `rest[..less]` is less,
    // `rest[less..greater]` is equal and `rest[greater..]` is greater.
    let mut less = 0;
    let mut scan = 0;
    let mut greater = rest.len();
    while scan < greater {
        match compare(&rest[scan], pivot) {
            Ordering::Less => {
                rest.swap(less, scan);
                less += 1;
                scan += 1;
            }
            Ordering::Equal => scan += 1,
            Ordering::Greater => {
                greater -= 1;
                rest.swap(scan, greater);
            }
        }
    }
    // The pivot sits in front of the less run; swapping it with the run's last item puts the
    // less run first and the pivot at the head of the equal run.
    items.swap(0, less);
    (less, greater + 1)
}
