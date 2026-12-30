// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! What a path may do beyond the walk over the whole relation.
//!
//! A path between two variables over the whole relation reads every quad of the active
//! scope to find its start nodes, and charges each one. Work that replaces that read is
//! charged as the read would be, and done only where it costs no more.
//!
//! The walk back from bound objects runs on a context of its own, with its own storage and
//! memo, and enters every probe, machine step, edge and frontier entry in a [`Walk`]
//! account instead of charging the query. It is given up once its edges exceed the fuel
//! that remains; its storage is then released before the forward walk begins. A walk that
//! completes is kept, and the query is then charged its edges in one charge. Under a
//! live-byte limit no walk back is begun.
//!
//! A certain walk has no work allowance: it does no more than the walk over the whole
//! relation would, but for two lookups at most in each graph of the scope where the step
//! can be of length zero. A speculative walk is given up as well once its work passes an eighth
//! of the active scope's quads, up to the fuel that remains, because the whole-relation
//! read stops when the fuel is spent; and when it completes it is kept only while its
//! edges are no more than the scope's quads. Quads outside the active scope never raise
//! the allowance. Speculation requires exact indexed counts for the active graphs.
//!
//! The lookups of a walk back use an order of the dataset that its forward walk may not:
//! `RdfDataset` builds each order once, over all of its quads, on the first lookup that
//! needs it, and holds it for the life of the dataset.

use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::{DatasetView, PathCtx};

/// How many quads the scope count reads between polls of the stop signal.
const POLL_EVERY: u64 = 1024;

/// The account of one walk back: its work, its edges and whether it is given up.
pub(super) struct Walk {
    /// The work at which the walk is given up.
    allowance: u64,
    /// The edges the query's fuel admitted when the walk began.
    fuel_room: u64,
    work: AtomicU64,
    edges: AtomicU64,
    given_up: AtomicBool,
}

/// How a walk back ended.
pub(super) enum Speculation {
    /// Its result is kept, and the query has been charged for it.
    Kept,
    /// It passed its allowance, the fuel that remains or the scope's size. The query was
    /// charged nothing, and its storage is released.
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

    /// Enter `units` of work, and give the walk up once it passes its allowance.
    pub(super) fn note(&self, units: u64) {
        let before = self.work.fetch_add(units, Ordering::Relaxed);
        if before.saturating_add(units) > self.allowance {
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
    /// Whether the active scope holds at least `quads` quads. Reads at most `quads`
    /// quads, stopping at the quad that makes the count, with no lookup for a count of
    /// zero, and answers `false` when the execution stops while it counts.
    pub(super) fn scope_holds(&self, quads: u64) -> bool {
        if quads == 0 {
            return !self.halted();
        }
        if let Some(size) = self.indexed_scope_size() {
            return size >= quads;
        }
        let mut counted = 0_u64;
        if self.dataset.lookup_reads_every_quad() {
            self.scope.scan(
                self.dataset,
                || self.halted(),
                |_| {
                    counted += 1;
                    if counted == quads || self.halted() {
                        return ControlFlow::Break(());
                    }
                    ControlFlow::Continue(())
                },
            );
            return counted == quads && !self.halted();
        }
        for graph in self.scope.graphs() {
            if self.halted() {
                return false;
            }
            for _ in self.dataset.quads_for_pattern(None, None, None, graph) {
                counted += 1;
                if counted == quads {
                    return !self.halted();
                }
                if counted.is_multiple_of(POLL_EVERY) && self.halted() {
                    return false;
                }
            }
        }
        false
    }

    /// How many quads the universe scan would charge. The ordinary cardinality
    /// estimate can drain the whole stream or overestimate a layered view.
    pub(super) fn indexed_scope_size(&self) -> Option<u64> {
        self.scope.graphs().try_fold(0_u64, |quads, graph| {
            if self.halted() {
                return None;
            }
            quads.checked_add(self.dataset.indexed_quad_count(graph)?)
        })
    }

    /// How many more path charges the query's fuel admits; `u64::MAX` without a limit.
    pub(super) fn fuel_room(&self) -> u64 {
        let cost = crate::governor::ChargePoint::PathFrontierExpansion.cost();
        self.governors
            .as_ref()
            .and_then(|state| state.fuel_admits(cost))
            .unwrap_or(u64::MAX)
    }

    /// The account of a walk back that may do `allowance` units of work.
    pub(super) fn begin_walk(&self, allowance: u64) -> Walk {
        Walk {
            allowance,
            fuel_room: self.fuel_room(),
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
        walk.note(self.scope.graphs().len() as u64);
        !walk.given_up()
    }

    /// End a walk back that has `walk` as its account and settle it: the query is charged
    /// for a walk it keeps, which is one that was not given up and, for a speculative walk,
    /// whose edges are no more than `quads`, the active scope's quads its allowance was
    /// taken from. A stop can keep a partial answer, but never revives a walk
    /// that already passed its allowance.
    pub(super) fn end_walk(&self, walk: &Walk, quads: Option<u64>) -> Speculation {
        let halted = self.halted();
        let edges = walk.edges.load(Ordering::Relaxed);
        if walk.given_up() || quads.is_some_and(|quads| edges > quads) {
            Speculation::GivenUp
        } else if self.settle(edges, halted) || halted {
            Speculation::Kept
        } else {
            Speculation::Refused
        }
    }

    /// Charge `candidates` edges to the query in one charge, as many single charges of
    /// the same point would. Returns whether the budget admitted it. Where the execution
    /// `stopped` after the edges were read, the charge is entered though a governor has
    /// tripped, as the forward walk charged each edge before the stop; the first trip stays
    /// the recorded cause.
    fn settle(&self, candidates: u64, stopped: bool) -> bool {
        let Some(state) = self.governors.as_ref() else {
            return true;
        };
        if candidates == 0 {
            return true;
        }
        let point = crate::governor::ChargePoint::PathFrontierExpansion;
        let amount = candidates.saturating_mul(point.cost());
        state
            .charge_fuel_observed(amount, stopped, |units| {
                if let Some((ledger, node)) = self.ledger.as_ref() {
                    ledger.record_fuel(*node, point, units);
                }
            })
            .is_ok()
    }
}
