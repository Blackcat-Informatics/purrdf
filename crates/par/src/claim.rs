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
    pub(crate) fn claim(&self) -> Option<usize> {
        let index = self.next.fetch_add(1, Ordering::Relaxed);
        (index < self.total).then_some(index)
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
