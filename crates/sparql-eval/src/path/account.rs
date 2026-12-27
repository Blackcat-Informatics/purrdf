// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! What a path may do beyond the walk over the whole relation.
//!
//! A path between two variables over the whole relation reads every quad of the active
//! scope to find its start nodes, and charges each one. Work that replaces that read is
//! charged as the read would be, and done only where it costs no more.
//!
//! The walk back from bound objects is speculative. It runs on a context of its own, with
//! its own storage and memo, and enters every probe, machine step, edge and frontier entry
//! in a [`Walk`] account instead of charging the query. It is given up once that account
//! passes its allowance, once its edges exceed the fuel that remains, or once the live
//! bytes it holds leave too little room under the live-byte limit; its storage is then
//! released before the forward walk begins. A walk that completes is kept only while its
//! edges are no more than the quads of the active scope, and the query is then charged
//! its edges in one charge.
//!
//! The work no charge covers is bounded for the whole execution by one
//! [`SpeculationCredit`]: an eighth of the dataset's quads, plus the fuel the execution has
//! been charged so far. A governed execution keeps it in its governor state, which costs no
//! live bytes; one without a governor, which has no live-byte limit, makes it with its
//! first path record. A walk back takes at most what remains of it, and none begins once
//! it is spent. Counting the active scope, to compare work with its size, is not charged,
//! because the scope is then read and charged; the count reads at most the number it is
//! compared with, is entered in the same credit, and polls the stop signal every
//! [`POLL_EVERY`] quads.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::{DatasetView, PathCtx};

/// How many quads the scope count reads between polls of the stop signal.
const POLL_EVERY: u64 = 1024;

/// How many units of work a walk does between checks of the live-byte room.
const ROOM_EVERY: u64 = 64;

/// Live bytes a walk keeps free beyond twice what it holds: room for the next growth of
/// the largest structure it holds, and for the fixed controls a new one admits.
const ROOM_MARGIN: u64 = 4096;

/// The fraction of the dataset's quads an execution's walks back may spend before the
/// fuel it has been charged adds to it.
pub(super) const CREDIT_DIVISOR: u64 = 8;

/// The uncharged work the walks back of one execution have spent. Every path evaluation
/// of the execution shares it: under `GRAPH ?g`, `LATERAL`, `OPTIONAL` and `MINUS`, in
/// forked workers and in the body of a function the query calls.
#[derive(Debug, Default)]
pub(crate) struct SpeculationCredit {
    spent: AtomicU64,
}

/// The credit of an execution without a governor state, shared by every path evaluation
/// in it.
pub(crate) type SharedCredit = crate::SharedWorkspace<SpeculationCredit>;

impl SpeculationCredit {
    /// Enter `units`. The total stays far below `u64::MAX`: a walk spends at most what
    /// remains of the credit, which is a fraction of the dataset's quads plus the fuel
    /// charged, and a scope count reads at most the lookups it is compared with.
    fn spend(&self, units: u64) {
        self.spent.fetch_add(units, Ordering::Relaxed);
    }

    fn spent(&self) -> u64 {
        self.spent.load(Ordering::Relaxed)
    }
}

/// The account of one walk back: its work, its edges and whether it is given up.
pub(super) struct Walk {
    /// The work at which the walk is given up.
    allowance: u64,
    /// The edges the query's fuel admitted when the walk began.
    fuel_room: u64,
    /// The live-byte room when the walk began; `None` without a live-byte limit.
    live_room: Option<u64>,
    work: AtomicU64,
    edges: AtomicU64,
    given_up: AtomicBool,
}

/// How a walk back ended.
pub(super) enum Speculation {
    /// Its result is kept, and the query has been charged for it.
    Kept,
    /// It passed its allowance, the fuel or the live-byte room that remains, or the
    /// scope's size. The query was charged nothing, and its storage is released.
    GivenUp,
    /// The query's budget refused the charge. Nothing it found may be used.
    Refused,
}

impl Walk {
    /// Whether the walk is given up.
    #[inline]
    pub(super) fn given_up(&self) -> bool {
        self.given_up.load(Ordering::Relaxed)
    }

    fn give_up(&self) {
        self.given_up.store(true, Ordering::Relaxed);
    }

    /// Enter `units` of work, and give the walk up once it passes its allowance or holds
    /// too much of the live-byte room.
    pub(super) fn note(&self, units: u64, growth: &crate::WorkspaceCapability) {
        let before = self.work.fetch_add(units, Ordering::Relaxed);
        let work = before.saturating_add(units);
        if work > self.allowance {
            self.give_up();
        } else if before / ROOM_EVERY != work / ROOM_EVERY {
            self.check_room(growth);
        }
    }

    /// Give the walk up when the live bytes it holds leave less room than it may need to
    /// grow once more.
    pub(super) fn check_room(&self, growth: &crate::WorkspaceCapability) {
        let (Some(start), Some(room)) = (self.live_room, growth.live_room()) else {
            return;
        };
        let held = start.saturating_sub(room);
        if room < held.saturating_mul(2).saturating_add(ROOM_MARGIN) {
            self.give_up();
        }
    }

    /// Enter one edge. Returns `false`, giving the walk up, once its edges exceed the fuel
    /// that remained when it began.
    fn edge(&self) -> bool {
        let edges = self.edges.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        if edges > self.fuel_room {
            self.give_up();
            return false;
        }
        true
    }
}

impl<D: DatasetView + Sync> PathCtx<'_, D> {
    /// Whether the active scope holds at least `quads` quads, and how many quads were
    /// read to tell. Reads at most `quads` quads, and answers `false` when the execution
    /// stops while it counts.
    pub(super) fn scope_holds(&self, quads: u64) -> (bool, u64) {
        let mut counted = 0_u64;
        'graphs: for graph in self.scope.graphs() {
            for _ in self.dataset.quads_for_pattern(None, None, None, graph) {
                counted += 1;
                if counted >= quads {
                    break 'graphs;
                }
                if counted.is_multiple_of(POLL_EVERY) && self.halted() {
                    return (false, counted);
                }
            }
        }
        (quads <= counted, counted)
    }

    /// How many more path charges the query's fuel admits; `u64::MAX` without a limit.
    pub(super) fn fuel_room(&self) -> u64 {
        let cost = crate::governor::ChargePoint::PathFrontierExpansion.cost();
        self.governors
            .as_ref()
            .and_then(|state| state.fuel_admits(cost))
            .unwrap_or(u64::MAX)
    }

    /// The execution's credit: the one in its governor state, or `credit` in an execution
    /// without one.
    fn credit<'c>(&'c self, credit: Option<&'c SharedCredit>) -> Option<&'c SpeculationCredit> {
        match self.governors.as_ref() {
            Some(state) => Some(state.speculation()),
            None => credit.map(|credit| &**credit),
        }
    }

    /// How much uncharged work the execution may still spend: none without a credit.
    pub(super) fn credit_left(&self, credit: Option<&SharedCredit>) -> u64 {
        let Some(credit) = self.credit(credit) else {
            return 0;
        };
        let dataset = self.dataset;
        let quads = dataset.len_hint().unwrap_or_else(|| dataset.term_count());
        let charged = self.governors.as_ref().map_or(0, |state| {
            state.consumed_in(purrdf_core::ResourceDimension::Fuel)
        });
        (quads / CREDIT_DIVISOR)
            .saturating_add(charged)
            .saturating_sub(credit.spent())
    }

    /// Enter `units` of uncharged work in the execution's credit.
    pub(super) fn spend_credit(&self, credit: Option<&SharedCredit>, units: u64) {
        if let Some(credit) = self.credit(credit) {
            credit.spend(units);
        }
    }

    /// The account of a walk back that may do `allowance` units of work.
    pub(super) fn begin_walk(&self, allowance: u64) -> Walk {
        Walk {
            allowance,
            fuel_room: self.fuel_room(),
            live_room: self.growth.live_room(),
            work: AtomicU64::new(0),
            edges: AtomicU64::new(0),
            given_up: AtomicBool::new(false),
        }
    }

    /// Enter one candidate edge of the walk back in its account. Returns `false` when
    /// the execution has stopped or the walk is given up.
    pub(super) fn defer_candidate(&self, walk: &Walk) -> bool {
        !self.halted() && walk.edge() && !walk.given_up()
    }

    /// Enter the lookups of one step, one in each graph of the scope, in the walk's
    /// account. Returns `false` when the walk is given up; outside a walk, `true`.
    pub(super) fn enter_probes(&self) -> bool {
        let Some(walk) = self.walk else {
            return true;
        };
        walk.note(self.scope.graphs().len() as u64, &self.growth);
        !walk.given_up()
    }

    /// End a walk back that has `walk` as its account and settle it: the query is charged
    /// for a walk it keeps, and the execution's credit takes the work no charge covers. A
    /// walk the execution stopped keeps what it found: that is a part of the answer.
    pub(super) fn end_walk(&self, walk: &Walk, credit: Option<&SharedCredit>) -> Speculation {
        let halted = self.halted();
        let work = walk.work.load(Ordering::Relaxed);
        let edges = walk.edges.load(Ordering::Relaxed);
        let fits = || {
            let (holds, read) = self.scope_holds(edges);
            self.spend_credit(credit, read);
            holds
        };
        if !halted && (walk.given_up() || !fits()) {
            self.spend_credit(credit, work);
            Speculation::GivenUp
        } else if self.settle(edges) || halted {
            self.spend_credit(credit, work.saturating_sub(edges));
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
