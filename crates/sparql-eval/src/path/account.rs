// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! What a traversal may charge beyond the walk over the whole relation.
//!
//! A path between two variables over the whole relation first reads every quad of the
//! active scope to find its start nodes, and charges each one. That scan is the measure
//! here: work that replaces it is charged only while it costs no more.
//!
//! A speculative traversal, the walk back from bound objects, enters its candidate edges
//! in an account of its own. It is given up, and the query is charged nothing for it, once
//! the account holds more edges than the query's remaining fuel admits, or once its work
//! passes its allowance. A walk that completes is kept only while its edges are no more
//! than the quads of the active scope, and is then charged to the query in one charge.
//! A fuel limit therefore bounds the work of the walk as it bounds a charged one, and the
//! walk polls the stop signal at every edge.
//!
//! Comparing work with the scope's size counts the scope's quads. That count is not
//! charged: it would be charged twice where the scope is then read. It reads no more quads
//! than the number it is compared with, which is no more than the charges it decides
//! between, and it polls the stop signal every [`POLL_EVERY`] quads.

use super::{DatasetView, PathCtx};

/// How many quads of the active scope have been counted, and whether that is all of them.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ScopeCount {
    counted: u64,
    complete: bool,
}

/// How many quads the scope count reads between polls of the stop signal.
const POLL_EVERY: u64 = 1024;

/// How a speculative traversal ended.
pub(super) enum Speculation {
    /// Its result is kept, and the query has been charged for it.
    Kept,
    /// It passed its allowance, the fuel that remains, or the scope's size. The query was
    /// charged nothing.
    GivenUp,
    /// The query's budget refused the charge. Nothing it found may be used.
    Refused,
}

impl<D: DatasetView + Sync> PathCtx<'_, D> {
    /// Whether the active scope holds at least `quads` quads. Reads at most `quads` quads,
    /// and `false` when the execution stops while it counts.
    pub(super) fn scope_holds(&self, quads: u64) -> bool {
        let known = self.scope_quads.get();
        if quads <= known.counted || known.complete {
            return quads <= known.counted;
        }
        let mut counted = 0_u64;
        'graphs: for graph in self.scope.graphs() {
            for _ in self.dataset.quads_for_pattern(None, None, None, graph) {
                counted += 1;
                if counted >= quads {
                    break 'graphs;
                }
                if counted.is_multiple_of(POLL_EVERY) && self.halted() {
                    return false;
                }
            }
        }
        self.scope_quads.set(ScopeCount {
            counted,
            complete: counted < quads,
        });
        quads <= counted
    }

    /// How many more path charges the query's fuel admits; `u64::MAX` without a limit.
    pub(super) fn fuel_room(&self) -> u64 {
        let cost = crate::governor::ChargePoint::PathFrontierExpansion.cost();
        self.governors
            .as_ref()
            .and_then(|state| state.fuel_admits(cost))
            .unwrap_or(u64::MAX)
    }

    /// Whether a speculative traversal is running.
    #[inline]
    pub(super) fn speculating(&self) -> bool {
        self.allowance.get() != u64::MAX
    }

    /// Enter one candidate edge of a speculative traversal into its own account. Returns
    /// `false` when the execution has stopped or the account holds more edges than the
    /// fuel admits, which gives the traversal up.
    pub(super) fn defer_candidate(&self) -> bool {
        if self.halted() {
            return false;
        }
        let deferred = self.deferred.get().saturating_add(1);
        self.deferred.set(deferred);
        if deferred > self.speculation_room.get() {
            self.allowance.set(0);
            return false;
        }
        true
    }

    /// Begin a speculative traversal that is given up once its work passes `allowance`
    /// or its edges pass the fuel that remains now.
    pub(super) fn begin_speculation(&self, allowance: u64) {
        self.speculation_room.set(self.fuel_room());
        self.allowance.set(allowance);
        self.deferred.set(0);
    }

    /// End the speculative traversal and settle its account. A traversal the execution
    /// stopped keeps what it found: that is a part of the answer.
    pub(super) fn end_speculation(&self) -> Speculation {
        let halted = self.halted();
        let overspent = self.overspent();
        self.allowance.set(u64::MAX);
        let deferred = self.deferred.replace(0);
        if !halted && (overspent || !self.scope_holds(deferred)) {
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
