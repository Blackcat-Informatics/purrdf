// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The per-node charge ledger: where every unit of fuel went, which node committed which
//! rows, and — where the planner produced a number — what it predicted beside what
//! happened.
//!
//! # Why a ledger at all
//!
//! [`GovernorEvidence`](purrdf_core::GovernorEvidence) reports one number per dimension
//! for a whole execution. That is the right shape for *sizing* a budget and the wrong
//! shape for *understanding* one: "this query cost 4.2 million fuel" does not say which
//! operator spent it, and a caller whose budget is too small has no way to tell a
//! genuinely expensive query from a mis-planned one. The ledger is the per-node
//! decomposition of that single number, and [`QueryExplanation`] is how it is read.
//!
//! It is also the only place the cost planner's error becomes observable. `bgp`'s
//! cost-based join order minimises an *estimated* intermediate cardinality; nothing
//! previously compared that estimate to the cardinality that actually materialised. A
//! ledger row carries both, so an estimator that is wrong by three orders of magnitude
//! says so in the EXPLAIN output rather than only in a query's wall time.
//!
//! # Determinism
//!
//! Same query, same data, same budget ⇒ byte-identical ledger. Three properties buy that:
//!
//! 1. **Node identity is positional, not addressed.** A node's ordinal is its position in
//!    [`walk_spine`](super::soundness::walk_spine)'s pre-order over the plan, which is a
//!    pure function of the algebra. Addresses are used only to *find* that ordinal during
//!    evaluation and never appear in output.
//! 2. **The totals are sums, and addition commutes.** A forked worker charges the same
//!    node its parent was charging (the node cursor is copied into the fork, not reset),
//!    so the per-node total is independent of how the work was split across workers even
//!    though the interleaving is not.
//! 3. **Nothing here reads a clock.** The deadline governor is the one clock reader in the
//!    evaluator and it stays that way, which is also what keeps this
//!    `wasm32-unknown-unknown`-clean.
//!
//! # What is *not* in the ledger
//!
//! Charges an ungoverned execution never made. The ledger records what the schedule
//! charged, so it fills only when the corresponding dimension is engaged — which is why
//! [`NativeSparqlEngine::explain_query`](crate::NativeSparqlEngine::explain_query) runs
//! under [`QueryGovernors::METERED`](super::QueryGovernors::METERED): every counter
//! engaged, at a ceiling nothing can reach.
//!
//! # Attribution of work that is not a plan node
//!
//! An expression-embedded `EXISTS` re-enters whole-pattern evaluation, and a correlated
//! one does so over a *substituted temporary* tree that is allocated per outer row and
//! dropped at the end of it. Those nodes are not in the plan, so they have no ordinal. The
//! cursor therefore only moves when a node is a **known plan node**, and everything else
//! accrues to the nearest enclosing one — the `FILTER` or `BIND` that owns the expression.
//! That is what makes the ledger's fuel total equal the evidence's fuel total exactly,
//! rather than approximately — a decomposition that did not add up would be a
//! decomposition of some other number. The governed-query surface tests check it by
//! summing every ledger line's fuel column against
//! [`GovernorEvidence::consumed_in`](purrdf_core::GovernorEvidence::consumed_in) for
//! [`ResourceDimension::Fuel`](purrdf_core::ResourceDimension::Fuel).
//!
//! # What `rows`/`cells` measure, and why that is not the same rule as fuel's
//!
//! A `LATERAL` right operand is evaluated once per left row through a *per-row substituted
//! copy* of the real plan node (`crate::binop::eval_correlated`), and a `Bgp`/`Path` leaf
//! that copy touches is, by Values-Insertion's design, wrapped `Join(leaf, Values{…})`
//! rather than having its own triple patterns rewritten to ground terms (`crate::expr`'s
//! `substitute_pattern` doc) — so ONE substituted evaluation of a real `Bgp` node produces
//! THREE separate committed-output events under the same ledger line: the leaf's own
//! UNCONSTRAINED re-scan, the one-row `VALUES` table's own always-one-row output, and the
//! `Join`'s NARROWED result. All three did real work and all three charge fuel here — fuel
//! meters *work*, every unit charged during the substituted evaluation belongs to this
//! node and nowhere else, and the sum-to-total invariant above depends on that.
//!
//! `rows` (and, downstream of it, `cells` and the rendered `actual-rows`) is a different
//! question: not "how much work happened here" but "what did this node's evaluation
//! PRODUCE". For a `Bgp` under `LATERAL`, the answer a caller comparing `estimated-rows`
//! against `actual-rows` needs is the SAME quantity the planner sized — the node's
//! constrained, post-injection output — which is exactly the wrapping `Join`'s result, not
//! the leaf's unconstrained re-scan and not the `Values` table's bookkeeping. Committing
//! all three into `rows` (the pre-fix behaviour) makes it a composite of three different
//! nodes' outputs printed beside an estimate that predicts only one of them — a real `Bgp`
//! whose planner estimate was EXACT then renders as an apparent order-of-magnitude miss.
//! `crate::expr::SubstitutionSource::counts_rows` is the per-synthesized-node flag that
//! keeps `rows`/`cells` counting only ONE node's output as the real node's true output for
//! that row — while every synthesized node's fuel keeps landing here regardless.
//!
//! For a single (non-nested) `LATERAL` window that one counting node is simply the wrapper
//! when Values Insertion adds one, or a plain 1:1 copy when it does not. A `LATERAL` nested
//! inside another `LATERAL`'s per-row substituted copy raises the same question one level
//! deeper: the inner window's own substitution walk re-copies the OUTER window's
//! already-wrapped subtree — the leaf, the `VALUES` table, AND the outer `Join` wrapper —
//! and each re-copy, considered only against the inner window's OWN local rule, looks like
//! an independent node with its own claim to count. Rewarding every one of them (the
//! pre-fix behaviour) commits the same real ordinal's rows several times over — a `Bgp`
//! whose true constrained output is 2 rows can render `actual-rows` several multiples of
//! that beside an `estimated-rows` that was exact. The rule that avoids it, stated
//! precisely: **within one substitution window, for each real plan ordinal, exactly one
//! synthesized or copied node counts rows — the first node the window's bottom-up walk
//! mints for that ordinal that is not later demoted to scaffolding.** That survivor is the
//! lowest undemoted node of the synthesized chain (the wrapped leaf hands its claim to the
//! `Join` wrapper minted directly above it); the copies minted above the survivor re-apply
//! an identical `VALUES` binding — the scope rule forbids the right-hand side rebinding an
//! outer variable — so they cannot narrow the result further, and the survivor's committed
//! output already equals the fully-constrained result the planner's estimate refers to.
//! Letting any node above it also count would double-count that same result. See
//! `crate::expr::SubstitutionSource`'s doc for how the walk enforces this — resolving each
//! copy's source past its own enclosing window at construction time and letting only the
//! first-minted copy per real ordinal, per window, keep the claim — and
//! `crate::eval::EvalCtx::ledger_counts_rows` for the evaluator-side cursor that carries
//! the already-arbitrated answer through to the commit.
//!
//! `rows` sums every commit this node's ledger line receives (its total output, however
//! many times the node was invoked); `cells` keeps only the largest single commit (the
//! peak one materialized bag ever held — see [`ChargeLedger::record_cells`]). A node
//! invoked exactly once therefore always shows `cells == rows * columns`; a node invoked
//! several times can show `cells < rows * columns` whenever more than one invocation
//! committed a nonzero row (the peak of several nonnegative numbers is never more than
//! their sum) — never more, since a violation of `cells <= rows * columns` would mean
//! `rows` and `cells` on the same line describe two different row sets rather than the
//! same one.

use std::sync::atomic::{AtomicU64, Ordering};

use super::{CHARGE_SCHEDULE, ChargePoint};
use crate::agg_fn::AggDescriptor;
use crate::plan::{NodeId, PlanShape};
use crate::property_fn::PfDescriptor;
use crate::workspace::{AdmittedRecords, AdmittedVec, SharedWorkspace};

/// The cost planner's prediction for one basic graph pattern, recorded before evaluation
/// so the ledger can print it beside the row count that actually materialised.
/// These estimates are predictions, not guaranteed output bounds.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlanEstimate {
    /// The estimated size of the BGP's final output, in rows.
    pub rows: u64,
    /// The estimated size of the largest intermediate stage along the chosen join order,
    /// in rows. This is the quantity admission control refuses against.
    pub peak_rows: u64,
    /// The physical BGP working width, including local blank slots and incoming
    /// columns; a composite estimate uses its combined logical width. This is the
    /// multiplier that turns a row estimate into the cell-denominated
    /// [`ResourceDimension::IntermediateCells`](purrdf_core::ResourceDimension::IntermediateCells)
    /// ceiling.
    pub columns: u64,
}

impl PlanEstimate {
    /// Construct the planner's row, peak-row and working-width predictions.
    #[must_use]
    pub const fn new(rows: u64, peak_rows: u64, columns: u64) -> Self {
        Self {
            rows,
            peak_rows,
            columns,
        }
    }

    /// The estimated peak intermediate bag, in cells — the estimate compared against the
    /// caller's intermediate-cardinality ceiling at admission.
    ///
    /// Saturating: an estimate that overflows `u64` is already past any ceiling a caller
    /// can express, and wrapping it would turn the largest predicted bag into the
    /// smallest.
    #[must_use]
    pub const fn peak_cells(&self) -> u64 {
        self.peak_rows.saturating_mul(self.columns)
    }
}

/// One algebra node's static identity in the ledger.
#[derive(Debug, Clone)]
struct LedgerNode {
    /// The node's algebra variant label, from the one label table.
    label: &'static str,
    /// Depth below the plan root, for rendering the tree shape.
    depth: usize,
    /// The planner's prediction for this node, when it produced one (BGP nodes only).
    estimate: Option<PlanEstimate>,
}

/// Live, execution-local per-node charge accounting.
///
/// Shared by `Arc` with every forked worker for the same reason
/// [`GovernorState`](super::GovernorState) is: a per-worker copy would split one node's
/// charges across copies and none of them would be the total.
pub(crate) struct ChargeLedger {
    /// One entry per plan node, indexed by [`NodeId`].
    nodes: AdmittedVec<LedgerNode>,
    /// The shape of the tree the ledger lines are the nodes of, which is where a node's
    /// address resolves to its line.
    shape: SharedWorkspace<PlanShape>,
    /// Fuel charged per node, per [`ChargePoint`], in [`CHARGE_SCHEDULE`] order.
    fuel: AdmittedVec<[AtomicU64; CHARGE_SCHEDULE.len()]>,
    /// Rows each node committed to its own output.
    rows: AdmittedVec<AtomicU64>,
    /// The largest materialized bag each node held, in cells.
    cells: AdmittedVec<AtomicU64>,
}

impl std::fmt::Debug for ChargeLedger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChargeLedger")
            .field("nodes", &self.nodes)
            .finish_non_exhaustive()
    }
}

impl ChargeLedger {
    /// A ledger over the tree `shape` numbers, with the planner's per-node predictions
    /// indexed by [`NodeId`] (a missing entry is no prediction).
    #[cfg(test)]
    pub(crate) fn for_plan(
        shape: &SharedWorkspace<PlanShape>,
        estimates: &[Option<PlanEstimate>],
    ) -> Self {
        Self::allocate_tables(shape, estimates, &crate::WorkspaceCapability::resident())
            .expect("resident ledger tables")
    }

    fn allocate_tables(
        shape: &SharedWorkspace<PlanShape>,
        estimates: &[Option<PlanEstimate>],
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, crate::EvalError> {
        let count = shape.len();
        let mut nodes = AdmittedVec::with_capacity(count, workspace)?;
        let mut fuel = AdmittedVec::with_capacity(count, workspace)?;
        let mut rows = AdmittedVec::with_capacity(count, workspace)?;
        let mut cells = AdmittedVec::with_capacity(count, workspace)?;
        for index in 0..count {
            let node = NodeId::from_index(index);
            nodes.push_reserved(LedgerNode {
                label: shape.kind(node).label(),
                depth: shape.depth(node) as usize,
                estimate: estimates.get(index).cloned().flatten(),
            });
            fuel.push_reserved(std::array::from_fn(|_| AtomicU64::new(0)));
            rows.push_reserved(AtomicU64::new(0));
            cells.push_reserved(AtomicU64::new(0));
        }
        Ok(Self {
            nodes,
            shape: shape.clone(),
            fuel,
            rows,
            cells,
        })
    }

    /// Tables, native shared control and terminal output are all admitted before
    /// measurement. The unique publication permit cannot allocate after refusal.
    pub(crate) fn for_plan_admitted(
        shape: &SharedWorkspace<PlanShape>,
        estimates: &[Option<PlanEstimate>],
        workspace: &crate::WorkspaceCapability,
    ) -> Result<(SharedWorkspace<Self>, LedgerPublication), crate::EvalError> {
        let ledger = SharedWorkspace::new_admitted(
            Self::allocate_tables(shape, estimates, workspace)?,
            workspace,
        )?;
        let rows = AdmittedVec::with_capacity(shape.len(), workspace)?;
        let publication = LedgerPublication {
            rows,
            ledger: ledger.clone(),
        };
        Ok((ledger, publication))
    }

    /// The node of the plan at `address`, or `None` when the address is not a plan node
    /// — an `EXISTS` substituted temporary, or a SHACL-AF function body.
    pub(crate) fn ordinal_of(&self, address: usize) -> Option<NodeId> {
        self.shape.node_at(address)
    }

    /// Charge `units` of fuel to `node` under `point`.
    ///
    /// `Relaxed` on both the load and the store: the counters carry no accompanying data
    /// a reader must see in order, and the value read at the end of the execution is
    /// read after every worker has been joined.
    pub(crate) fn record_fuel(&self, node: NodeId, point: ChargePoint, units: u64) {
        if let Some(slots) = self.fuel.get(node.index()) {
            slots[point.schedule_index()].fetch_add(units, Ordering::Relaxed);
        }
    }

    /// Record `rows` committed to `node`'s output.
    pub(crate) fn record_rows(&self, node: NodeId, rows: u64) {
        if let Some(slot) = self.rows.get(node.index()) {
            slot.fetch_add(rows, Ordering::Relaxed);
        }
    }

    /// Record `cells` as an observation of `node`'s materialized bag, keeping the largest.
    ///
    /// A maximum rather than a sum, for the same reason the
    /// [`ResourceDimension::IntermediateCells`](purrdf_core::ResourceDimension::IntermediateCells)
    /// ceiling is: the quantity is how large one bag got, not how many bags were built.
    pub(crate) fn record_cells(&self, node: NodeId, cells: u64) {
        if let Some(slot) = self.cells.get(node.index()) {
            slot.fetch_max(cells, Ordering::Relaxed);
        }
    }

    /// The ledger as an ordered, owned snapshot — the form that crosses the public
    /// boundary.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Vec<NodeCharges> {
        (0..self.nodes.len())
            .map(|ordinal| self.node_charges(ordinal))
            .collect()
    }

    fn node_charges(&self, ordinal: usize) -> NodeCharges {
        let node = &self.nodes[ordinal];
        NodeCharges {
            ordinal,
            depth: node.depth,
            label: node.label,
            fuel: std::array::from_fn(|slot| self.fuel[ordinal][slot].load(Ordering::Relaxed)),
            rows: self.rows[ordinal].load(Ordering::Relaxed),
            cells: self.cells[ordinal].load(Ordering::Relaxed),
            estimate: node.estimate.clone(),
        }
    }
}

/// A unique, preallocated output permit owned by the EXPLAIN ingress.
pub(crate) struct LedgerPublication {
    rows: AdmittedVec<NodeCharges>,
    ledger: SharedWorkspace<ChargeLedger>,
}

impl LedgerPublication {
    /// Joined counters only fill existing slots; ownership moves unchanged.
    pub(crate) fn finish(mut self) -> AdmittedVec<NodeCharges> {
        for ordinal in 0..self.ledger.nodes.len() {
            self.rows.push_reserved(self.ledger.node_charges(ordinal));
        }
        self.rows
    }
}

/// One algebra node's line in the charge ledger.
///
/// Deliberately owned and free of evaluator types: a ledger outlives the execution that
/// produced it, and a caller reads it after the evaluation context — and the interned
/// scratch arena the rows lived in — is gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeCharges {
    /// The node's position in the plan's pre-order walk. Stable for a given query.
    pub ordinal: usize,
    /// Depth below the plan root.
    pub depth: usize,
    /// The algebra variant this node is.
    pub label: &'static str,
    /// Fuel charged at this node, per charge point, in
    /// [`CHARGE_SCHEDULE`](super::CHARGE_SCHEDULE) order.
    pub fuel: [u64; CHARGE_SCHEDULE.len()],
    /// Rows this node committed to its own output.
    pub rows: u64,
    /// The largest materialized bag this node held, in cells (`rows * columns`).
    pub cells: u64,
    /// The planner's prediction for this node, when it made one.
    pub estimate: Option<PlanEstimate>,
}

impl NodeCharges {
    /// Fuel charged at this node under `point`.
    #[must_use]
    pub const fn fuel_at(&self, point: ChargePoint) -> u64 {
        self.fuel[point.schedule_index()]
    }

    /// Total fuel charged at this node, across every charge point.
    ///
    /// Saturating, for the same reason every other total in the governor tier is: a
    /// ledger is a report, and a report that wraps a very large number into a very small
    /// one is worse than one that says "at least this much".
    #[must_use]
    pub fn fuel_total(&self) -> u64 {
        self.fuel
            .iter()
            .fold(0_u64, |sum, units| sum.saturating_add(*units))
    }
}

/// A query's plan, its cost, and the identity of the schedule that priced it.
///
/// Returned by
/// [`NativeSparqlEngine::explain_query`](crate::NativeSparqlEngine::explain_query). Every
/// field is owned and deterministic; [`Self::render`] turns it into the stable text form.
#[derive(Debug)]
pub struct QueryExplanation {
    /// The charge-schedule profile this build implements — the identifier, its version,
    /// and the content address of the schedule itself.
    profile: ProfileIdentity,
    /// The cost-based BGP join orders, one string per triple pattern, in the order the
    /// planner selected — exactly what this API returned before the ledger existed.
    join_orders: AdmittedRecords<String>,
    /// One line per algebra node, in the plan's pre-order.
    ledger: AdmittedVec<NodeCharges>,
    /// The full self-description of every property-function relation that was in
    /// scope, sorted by IRI.
    ///
    /// Part of the receipt because a relation is HOST code that produces rows no index
    /// sized and no dataset holds: two runs of the same query text over the same dataset
    /// can differ in nothing but which relations were injected, and an explanation that
    /// did not name them would present those two runs as the same run. The full
    /// descriptor rather than the bare IRI, because the IRI alone is not what a relation
    /// IS: two impls registered under the SAME IRI with different arity, declared modes,
    /// or volatility answer differently (and, for volatility, run under a different
    /// parallel-safety classification), and a receipt that recorded only the IRI would
    /// print the same bytes for both. Sorted so the list is a function of what was
    /// registered rather than of registration order — see
    /// [`PropertyFunctionRegistry::describe`](crate::property_fn::PropertyFunctionRegistry::describe),
    /// which this is taken from verbatim.
    relations: AdmittedRecords<PfDescriptor>,
    /// The full self-description of every custom-aggregate that was in scope, sorted by
    /// IRI. The exact twin of [`Self::relations`], for the exact same reason: a `Custom`
    /// aggregate is HOST code that folds a `GROUP BY` group into a value no built-in
    /// accumulator produces, and two runs of the same query text that differ only in
    /// which aggregates were injected are two different runs — an explanation that did
    /// not name them would print the same bytes for both. Sorted by
    /// [`AggregateRegistry::describe`](crate::agg_fn::AggregateRegistry::describe), which
    /// this is taken from verbatim, so the list is a function of what was registered
    /// rather than of registration order.
    aggregates: AdmittedRecords<AggDescriptor>,
    /// Exact selected strategies at original logical nodes, with actual work.
    shapes: AdmittedVec<crate::shapes::ShapeReport>,
    /// Available access in the exact view whose statement probes were executed.
    statement_indexes: purrdf_core::StatementIndexSupport,
    /// Snapshot statistics with source, revision and exact/upper-bound inputs.
    statistics: AdmittedRecords<String>,
    /// The whole execution's consumption and ceilings, so a reader can check the ledger's
    /// fuel column against the total it decomposes.
    evidence: purrdf_core::GovernorEvidence,
    _profile_allocation: Option<crate::WorkspaceAllocation>,
}

/// The pinned identity of the charge schedule an explanation was priced under.
///
/// Carried on every explanation because a cost is meaningless without it: two builds that
/// disagree about what a query costs must not produce two explanations that look
/// comparable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileIdentity {
    /// [`GOVERNOR_PROFILE_ID`](super::GOVERNOR_PROFILE_ID).
    pub id: &'static str,
    /// [`GOVERNOR_PROFILE_VERSION`](super::GOVERNOR_PROFILE_VERSION).
    pub version: u32,
    /// [`GOVERNOR_PROFILE_DIGEST`](super::GOVERNOR_PROFILE_DIGEST).
    pub digest: String,
    /// [`STOP_POLL_FUEL`](super::STOP_POLL_FUEL) — the fuel interval at which a host stop
    /// signal is polled, and therefore the granularity at which a deadline can be
    /// observed. Part of the identity because it bounds how far past a deadline an
    /// execution priced by this schedule can run.
    pub stop_poll_fuel: u64,
}

impl ProfileIdentity {
    /// This build's exact profile text is admitted before its only allocation.
    pub(crate) fn current_admitted(
        workspace: &crate::WorkspaceCapability,
    ) -> Result<(Self, crate::WorkspaceAllocation), crate::EvalError> {
        let digest = super::schedule_hash(
            super::GOVERNOR_PROFILE_ID,
            super::GOVERNOR_PROFILE_VERSION,
            &CHARGE_SCHEDULE,
        );
        let mut bytes = [0_u8; 2 * size_of::<[u8; 32]>()];
        let spelling = purrdf_hash::hex::encode_to_slice(&digest, &mut bytes)
            .map_err(|_| crate::EvalError::WorkspaceBoundOverflow)?;
        let allocation = workspace.charge(
            u64::try_from(spelling.len()).map_err(|_| crate::EvalError::WorkspaceBoundOverflow)?,
        )?;
        let digest = crate::workspace::string(spelling, "EXPLAIN profile digest")?;
        Ok((
            Self {
                id: super::GOVERNOR_PROFILE_ID,
                version: super::GOVERNOR_PROFILE_VERSION,
                digest,
                stop_poll_fuel: super::STOP_POLL_FUEL,
            },
            allocation,
        ))
    }

    /// This build's profile identity.
    #[must_use]
    pub fn current() -> Self {
        Self {
            id: super::GOVERNOR_PROFILE_ID,
            version: super::GOVERNOR_PROFILE_VERSION,
            digest: super::GOVERNOR_PROFILE_DIGEST.clone(),
            stop_poll_fuel: super::STOP_POLL_FUEL,
        }
    }
}

impl Clone for QueryExplanation {
    fn clone(&self) -> Self {
        // An explicit copy of a borrowed resident object belongs to its caller.
        // Operational carriers clone their immutable Shared owner instead.
        Self::resident_parts(
            self.join_orders.to_vec(),
            self.ledger.to_vec(),
            self.relations.to_vec(),
            self.aggregates.to_vec(),
            self.evidence.clone(),
            (
                self.shapes.to_vec(),
                self.statement_indexes,
                self.statistics.to_vec(),
            ),
        )
    }
}

impl QueryExplanation {
    fn resident_parts(
        join_orders: Vec<String>,
        ledger: Vec<NodeCharges>,
        relations: Vec<PfDescriptor>,
        aggregates: Vec<AggDescriptor>,
        evidence: purrdf_core::GovernorEvidence,
        (shapes, statement_indexes, statistics): (
            Vec<crate::shapes::ShapeReport>,
            purrdf_core::StatementIndexSupport,
            Vec<String>,
        ),
    ) -> Self {
        Self {
            profile: ProfileIdentity::current(),
            join_orders: AdmittedRecords::resident(join_orders),
            ledger: AdmittedVec::from_parts(ledger, None, &crate::WorkspaceCapability::resident()),
            relations: AdmittedRecords::resident(relations),
            aggregates: AdmittedRecords::resident(aggregates),
            shapes: AdmittedVec::from_parts(shapes, None, &crate::WorkspaceCapability::resident()),
            statement_indexes,
            statistics: AdmittedRecords::resident(statistics),
            evidence,
            _profile_allocation: None,
        }
    }

    /// Assemble already admitted, immutable metadata without any allocation.
    pub(crate) fn from_admitted(
        profile: (ProfileIdentity, crate::WorkspaceAllocation),
        join_orders: AdmittedRecords<String>,
        ledger: AdmittedVec<NodeCharges>,
        relations: AdmittedRecords<PfDescriptor>,
        aggregates: AdmittedRecords<AggDescriptor>,
        evidence: purrdf_core::GovernorEvidence,
        (shapes, statement_indexes, statistics): (
            AdmittedVec<crate::shapes::ShapeReport>,
            purrdf_core::StatementIndexSupport,
            AdmittedRecords<String>,
        ),
    ) -> Self {
        Self {
            profile: profile.0,
            join_orders,
            ledger,
            relations,
            aggregates,
            shapes,
            statement_indexes,
            statistics,
            evidence,
            _profile_allocation: Some(profile.1),
        }
    }

    /// The charge schedule this explanation was priced under.
    #[must_use]
    pub const fn profile(&self) -> &ProfileIdentity {
        &self.profile
    }

    /// The cost-based BGP join orders: for every BGP with at least two triple patterns,
    /// its patterns in the order the planner selected.
    ///
    /// This is exactly the value this API returned before the ledger existed, kept as a
    /// borrowed slice so a caller that only wanted the join order is unaffected.
    #[must_use]
    pub fn join_orders(&self) -> &[String] {
        &self.join_orders
    }

    /// Available statement indexes of the actual evaluated view. A scan-only
    /// wrapper stays visible even when its underlying payload has native indexes.
    #[must_use]
    pub const fn statement_indexes(&self) -> purrdf_core::StatementIndexSupport {
        self.statement_indexes
    }

    /// One line per algebra node, in the plan's pre-order.
    #[must_use]
    pub fn ledger(&self) -> &[NodeCharges] {
        &self.ledger
    }

    /// The full self-description of every property-function relation that was in
    /// scope, sorted by IRI.
    ///
    /// Empty when the explanation was taken with no registry injected, which is the same
    /// thing an empty registry means: no predicate in the query could resolve to a
    /// relation.
    #[must_use]
    pub fn relations(&self) -> &[PfDescriptor] {
        &self.relations
    }

    /// The full self-description of every custom-aggregate that was in scope, sorted by
    /// IRI.
    ///
    /// Empty when the explanation was taken with no aggregate registry injected, which is
    /// the same thing an empty registry means: no `AGG(<iri>, …)` call in the query could
    /// resolve to a registered aggregate. Populated by
    /// [`NativeSparqlEngine::explain_query_with_options`](crate::NativeSparqlEngine::explain_query_with_options)/
    /// [`NativeSparqlEngine::explain_query_with_options_view`](crate::NativeSparqlEngine::explain_query_with_options_view)
    /// when `QueryOptions::aggregates` is populated — the exact counterpart [`Self::relations`]
    /// has for the property-function seam.
    #[must_use]
    pub fn aggregates(&self) -> &[AggDescriptor] {
        &self.aggregates
    }

    /// The whole execution's consumption and ceilings.
    #[must_use]
    pub const fn evidence(&self) -> &purrdf_core::GovernorEvidence {
        &self.evidence
    }

    /// Physical strategies and measured work; estimates remain distinct.
    #[must_use]
    pub fn shapes(&self) -> &[crate::shapes::ShapeReport] {
        &self.shapes
    }

    /// Statistical inputs behind the BGP forecasts, with their provider source,
    /// immutable revision and exactness. `None` fields are unknown, not zero.
    /// These describe input counts; joined output estimates remain heuristic.
    #[must_use]
    pub fn statistics(&self) -> &[String] {
        &self.statistics
    }

    /// The stable text rendering: a profile header, the charge schedule, the per-node
    /// ledger, the injected relations, the injected custom aggregates, and the join
    /// orders.
    ///
    /// Byte-deterministic for a given query, dataset, and build — every number in it is a
    /// counter or a snapshot statistic; labels come from the pinned schedule,
    /// algebra, or caller's immutable provider. There is no clock, no address,
    /// and no iteration over a hash map.
    #[must_use]
    pub fn render(&self) -> String {
        self.render_with_bounds(None)
    }

    fn render_with_bounds(&self, bounds: Option<&CertifiedBounds>) -> String {
        use std::fmt::Write as _;

        let mut out = String::new();
        let _ = writeln!(
            out,
            "profile {} v{} digest {} stop-poll-fuel {}",
            self.profile.id, self.profile.version, self.profile.digest, self.profile.stop_poll_fuel
        );
        let _ = writeln!(out, "schedule");
        for (label, cost) in CHARGE_SCHEDULE {
            let _ = writeln!(out, "  {label}\t{cost}");
        }
        let _ = writeln!(out, "ledger");
        for node in &self.ledger {
            let indent = "  ".repeat(node.depth + 1);
            let _ = write!(
                out,
                "{indent}#{ordinal} {label} fuel={fuel} rows={rows} cells={cells}",
                ordinal = node.ordinal,
                label = node.label,
                fuel = node.fuel_total(),
                rows = node.rows,
                cells = node.cells,
            );
            if let Some(estimate) = &node.estimate {
                let _ = write!(
                    out,
                    " estimated-rows={} actual-rows={} estimated-peak-cells={}",
                    estimate.rows,
                    node.rows,
                    estimate.peak_cells(),
                );
            }
            if let Some(bounds) = bounds {
                if let Some(bound) = bounds.output(node.ordinal) {
                    let _ = write!(out, " output-upper-bound={bound}");
                } else if node.estimate.is_some() {
                    out.push_str(" output-upper-bound=unknown");
                }
            }
            out.push('\n');
            for point in ChargePoint::ALL {
                let units = node.fuel_at(point);
                if units != 0 {
                    let _ = writeln!(out, "{indent}  {}\t{units}", point.label());
                }
            }
        }
        // Always emitted, empty or not: a block that appears only when something was
        // registered would make "no relations were in scope" and "this build does not
        // report relations" the same bytes.
        let _ = writeln!(out, "relations");
        for descriptor in self.relations.iter() {
            let _ = write!(
                out,
                "  {} arity={},{} volatility={}",
                descriptor.iri,
                descriptor.subject_arity,
                descriptor.object_arity,
                descriptor.volatility.label(),
            );
            for mode in &descriptor.modes {
                let _ = write!(out, " {}={}", mode.code, mode.rows_per_invocation);
            }
            out.push('\n');
        }
        // Always emitted, empty or not, for the exact reason the `relations` block is: see
        // above.
        let _ = writeln!(out, "aggregates");
        for descriptor in self.aggregates.iter() {
            let _ = write!(
                out,
                "  {} arity={} volatility={} algebraic-class={} state-bound={}",
                descriptor.iri,
                descriptor.arity,
                descriptor.volatility.label(),
                descriptor.algebraic_class.label(),
                descriptor.state_bound,
            );
            for spec in &descriptor.scalarvals {
                let _ = write!(out, " {}={}", spec.name, spec.kind.label());
            }
            out.push('\n');
        }
        let _ = writeln!(out, "join-orders");
        for pattern in self.join_orders.iter() {
            let _ = writeln!(out, "  {pattern}");
        }
        if !self.statistics.is_empty() {
            let _ = writeln!(out, "statistics");
            for statistic in self.statistics.iter() {
                let _ = writeln!(out, "  {statistic}");
            }
        }
        let _ = writeln!(out, "statement-indexes {}", self.statement_indexes);
        if !self.shapes.is_empty() {
            let _ = writeln!(out, "physical-shapes");
            for shape in &self.shapes {
                let _ = writeln!(
                    out,
                    "  #{} {}:{} estimate={:?} visits={} transitions={} rows={}",
                    shape.node.unwrap_or(0),
                    shape.provider.unwrap_or("host"),
                    shape.operator.unwrap_or("declined"),
                    shape.estimate.access,
                    shape.work.source_visits,
                    shape.work.transitions,
                    shape.work.output_rows
                );
                if let Some(cost) = shape.estimate.access {
                    let _ = writeln!(
                        out,
                        "    estimated-work={} estimated-rows={}",
                        cost.work(),
                        cost.rows()
                    );
                }
            }
        }
        let _ = writeln!(out, "consumed");
        for &dimension in purrdf_core::ResourceDimension::ALL {
            if dimension == purrdf_core::ResourceDimension::LiveBytes
                && !self.evidence.limits().is_bounded(dimension)
            {
                continue;
            }
            let _ = writeln!(
                out,
                "  {}\t{}",
                dimension.label(),
                self.evidence.consumed_in(dimension)
            );
        }
        out
    }
}

/// Plan explanation with independently certified output bounds where available.
///
/// The ordinary explanation's ledger and planner estimates remain unchanged.
/// These bounds are opt-in and are not used for intermediate-cell admission.
#[derive(Debug)]
pub struct CertifiedQueryExplanation {
    explanation: QueryExplanation,
    bounds: CertifiedBounds,
}

impl CertifiedQueryExplanation {
    pub(crate) const fn new(explanation: QueryExplanation, bounds: CertifiedBounds) -> Self {
        Self {
            explanation,
            bounds,
        }
    }

    /// The ordinary measured explanation.
    #[must_use]
    pub const fn explanation(&self) -> &QueryExplanation {
        &self.explanation
    }

    /// Certified maximum output rows for the surveyed input bag at this ordinal.
    ///
    /// This is not a total across repeated invocations. An unavailable certificate,
    /// an overflow, or an out-of-range ordinal returns None.
    #[must_use]
    pub fn output_upper_bound(&self, ordinal: usize) -> Option<u64> {
        self.bounds.output(ordinal)
    }

    /// Render the explanation with bounds alongside the predicted rows.
    #[must_use]
    pub fn render(&self) -> String {
        self.explanation.render_with_bounds(Some(&self.bounds))
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct BoundSlot {
    pub(crate) input: Option<u64>,
    pub(crate) output: Option<u64>,
    pub(crate) suppressed: bool,
}

#[derive(Debug)]
pub(crate) struct CertifiedBounds(pub(crate) AdmittedVec<BoundSlot>);

impl CertifiedBounds {
    pub(crate) fn output(&self, ordinal: usize) -> Option<u64> {
        self.0.get(ordinal).and_then(|slot| slot.output)
    }

    /// A proved empty side is absorbing even if the other side is unknown.
    pub(crate) const fn product(left: Option<u64>, right: Option<u64>) -> Option<u64> {
        match (left, right) {
            (Some(0), _) | (_, Some(0)) => Some(0),
            (Some(left), Some(right)) => left.checked_mul(right),
            _ => None,
        }
    }
}

impl std::fmt::Display for QueryExplanation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.render())
    }
}
