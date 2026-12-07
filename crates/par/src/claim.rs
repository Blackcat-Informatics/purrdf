// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The one counter chunk indexes are claimed from.

use core::sync::atomic::{AtomicUsize, Ordering};

/// Hands each chunk index of a fixed plan to exactly one claimant, in increasing order.
///
/// Every thread working on one plan holds a claimer over the same counter. A claimer never
/// hands an index twice, so each chunk runs once; which thread runs which chunk is the
/// only thing that varies from run to run, and nothing is written anywhere but the chunk's
/// own slot.
pub(crate) struct Claimer<'r> {
    next: &'r AtomicUsize,
    total: usize,
}

impl<'r> Claimer<'r> {
    pub(crate) const fn new(next: &'r AtomicUsize, total: usize) -> Self {
        Self { next, total }
    }

    /// The next unclaimed chunk index, or `None` once every chunk is claimed or the plan is
    /// cancelled.
    ///
    /// The counter never moves past `total`: a failed claim leaves it where it is. A plain
    /// increment would carry it past `usize::MAX` to zero for a plan of that many chunks,
    /// and the next claimant would be handed an index that already ran.
    pub(crate) fn claim(&self) -> Option<usize> {
        self.next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |index| {
                (index < self.total).then(|| index + 1)
            })
            .ok()
    }

    /// Stop handing out indexes: every chunk not yet claimed is dropped from the plan.
    /// Chunks already claimed run to completion.
    pub(crate) fn cancel(&self) {
        self.next.fetch_max(self.total, Ordering::AcqRel);
    }
}

/// A plan body: run once on each thread that takes part, claiming chunk indexes until none
/// is left.
pub(crate) type Body<'a> = dyn Fn(&Claimer<'_>) + Sync + 'a;

#[cfg(test)]
mod tests {
    use super::Claimer;
    use core::sync::atomic::{AtomicUsize, Ordering};

    /// A plan of `usize::MAX` chunks, cancelled or exhausted, hands out nothing more however
    /// many claimants come after: the counter stops at the total instead of wrapping to an
    /// index that already ran. A plan one chunk shorter, still open, hands out its indexes.
    #[test]
    fn a_plan_at_the_top_of_the_index_range_never_hands_an_index_twice() {
        let next = AtomicUsize::new(0);
        let claimer = Claimer::new(&next, usize::MAX);
        assert_eq!(claimer.claim(), Some(0));
        claimer.cancel();
        for _ in 0..8 {
            assert_eq!(claimer.claim(), None);
        }
        assert_eq!(next.load(Ordering::Relaxed), usize::MAX);

        let next = AtomicUsize::new(usize::MAX - 2);
        let claimer = Claimer::new(&next, usize::MAX);
        assert_eq!(claimer.claim(), Some(usize::MAX - 2));
        assert_eq!(claimer.claim(), Some(usize::MAX - 1));
        assert_eq!(claimer.claim(), None);
        assert_eq!(claimer.claim(), None);
    }
}
