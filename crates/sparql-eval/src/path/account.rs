// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! What a traversal may charge beyond the walk over the whole relation.
//!
//! A path between two variables over the whole relation first reads every quad of the
//! active scope to find its start nodes, and charges each one. That scan is the measure
//! here: work that replaces it is charged only while it costs no more.
//!
//! A speculative traversal, the walk back from bound objects, charges its candidate edges
//! to an account of its own. If it is given up, the query is charged nothing for it. If its
//! result is kept, the account is charged to the query in one charge, and only while it is
//! no larger than the scope's quads. The traversal stays bounded by its allowance and
//! still stops when the execution is stopped.

use super::{DatasetView, PathCtx};

/// How many quads of the active scope have been counted, and whether that is all of them.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ScopeCount {
    counted: u64,
    complete: bool,
}

/// How a speculative traversal ended.
pub(super) enum Speculation {
    /// Its result is kept, and the query has been charged for it.
    Kept,
    /// It passed its allowance or the scope's size. The query was charged nothing.
    GivenUp,
    /// The query's budget refused the charge. Nothing it found may be used.
    Refused,
}

impl<D: DatasetView + Sync> PathCtx<'_, D> {
    /// Whether the active scope holds at least `quads` quads. Each call reads at most
    /// twice the largest count asked for so far, so the reading follows the work it is
    /// compared with.
    pub(super) fn scope_holds(&self, quads: u64) -> bool {
        let known = self.scope_quads.get();
        if quads <= known.counted || known.complete {
            return quads <= known.counted;
        }
        let target = quads.max(known.counted.saturating_mul(2));
        let mut counted = 0_u64;
        for graph in self.scope.graphs() {
            let remaining = usize::try_from(target - counted).unwrap_or(usize::MAX);
            let read = self
                .dataset
                .quads_for_pattern(None, None, None, graph)
                .take(remaining)
                .count();
            counted = counted.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
            if counted >= target {
                break;
            }
        }
        self.scope_quads.set(ScopeCount {
            counted,
            complete: counted < target,
        });
        quads <= counted
    }

    /// Whether a speculative traversal is running.
    #[inline]
    pub(super) fn speculating(&self) -> bool {
        self.allowance.get() != u64::MAX
    }

    /// Enter one candidate edge of a speculative traversal into its own account. Returns
    /// `false` when the execution has stopped or the account has passed the scope's quads,
    /// which gives the traversal up.
    pub(super) fn defer_candidate(&self) -> bool {
        if self.halted() {
            return false;
        }
        let deferred = self.deferred.get().saturating_add(1);
        self.deferred.set(deferred);
        if !self.scope_holds(deferred) {
            self.allowance.set(0);
            return false;
        }
        true
    }

    /// Begin a speculative traversal that is given up once its work passes `allowance`.
    pub(super) fn begin_speculation(&self, allowance: u64) {
        self.allowance.set(allowance);
        self.deferred.set(0);
    }

    /// End the speculative traversal and settle its account. A traversal the execution
    /// stopped keeps what it found: that is a part of the answer.
    pub(super) fn end_speculation(&self) -> Speculation {
        let halted = self.halted();
        let given_up = self.overspent() && !halted;
        self.allowance.set(u64::MAX);
        let deferred = self.deferred.replace(0);
        if given_up {
            Speculation::GivenUp
        } else if self.settle(deferred) || halted {
            Speculation::Kept
        } else {
            Speculation::Refused
        }
    }

    /// Charge `candidates` edges to the query in one charge, as many single charges of
    /// the same point would. Returns whether the budget admitted it.
    fn settle(&self, candidates: u64) -> bool {
        let Some(state) = self.governors.as_ref() else {
            return true;
        };
        if candidates == 0 {
            return true;
        }
        let point = crate::governor::ChargePoint::PathFrontierExpansion;
        let amount = candidates.saturating_mul(point.cost());
        if let Some((ledger, node)) = self.ledger.as_ref() {
            state
                .charge_fuel_observed(amount, false, |units| {
                    ledger.record_fuel(*node, point, units);
                })
                .is_ok()
        } else {
            state
                .charge_if_engaged(purrdf_core::ResourceDimension::Fuel, amount)
                .is_ok()
        }
    }
}
