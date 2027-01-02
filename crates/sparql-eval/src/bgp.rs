// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Basic-graph-pattern (BGP) evaluation — the TermId hot path.
//!
//! A BGP is a conjunction of triple patterns. Evaluation stays entirely in
//! interned [`TermId`](purrdf_core::TermId) space:
//!
//! 1. **Compile** each triple pattern's three positions to either a [`Pos::Slot`]
//!    (a variable column) or a [`Pos::Bound`] (a ground constant resolved once via
//!    `term_id_by_value`, the reverse index). If a ground constant is absent from
//!    the dataset the whole BGP is empty — that constant cannot match.
//! 2. **Order** the patterns cheapest-first with the native cost-based planner:
//!    read host access work beside cardinality and search join orders (exhaustive
//!    left-deep DP for a small BGP, greedy beyond) to minimize estimated work,
//!    keeping the join connected. The default surrogate is unchanged cardinality.
//! 3. **Index-nested-loop join** in that order; for each partial solution, substitute
//!    its already-bound variables into the next pattern's positions and call the
//!    indexed `quads_for_pattern`, then extend. Repeated variables (`?x p ?x`) and
//!    previously-bound variables are enforced at bind time.
//!
//! ## Blank nodes are non-distinguished variables
//!
//! A blank node in a query BGP (`_:b`) is *not* a request to match a specific
//! dataset blank by label — it is an anonymous variable that matches any term and
//! co-refers (by label) **only within this BGP** (SPARQL §4.1.4 / §18.2.1). So a
//! blank position compiles to a synthetic slot variable whose name carries a `NUL`
//! prefix (which the SPARQL grammar can never produce, so it cannot collide with a
//! real `?var`). After the BGP is evaluated these synthetic columns are
//! **projected away**, so two independent BGPs that happen to reuse the label `_:b`
//! never accidentally share a join variable.

use purrdf_core::{DatasetView, GraphMatch, QuadIds, TermId, TermRef, ViewTermId};
use purrdf_lex::term_syntax::{
    TRIPLE_TERM_CLOSE, TRIPLE_TERM_OPEN, write_blank, write_iri, write_literal,
};
use purrdf_lex::text_out::TextOut;
use purrdf_sparql_algebra::{
    GraphPattern, NamedNodePattern, PropertyFunctionCall, TermPattern, TriplePattern, Variable,
};
use purrdf_xsd::ieee::{Binary64, Binary64Scope};

use crate::dataset_spec::{ActiveDataset, GraphScope};
use crate::error::EvalError;
use crate::eval::EvalCtx;
use crate::governor::ledger::{BoundSlot, CertifiedBounds, PlanEstimate};
use crate::plan::PlanShape;
use crate::scratch::SolutionTerm;
use crate::solution::{RetainedRow, RowsBuilder, Solution, SolutionSeq, VarSchema};
use crate::statement_layer::{self, StatementProbe};
use crate::workspace::{AdmittedRecords, AdmittedVec, SharedWorkspace};
use std::ops::ControlFlow;
use std::sync::Arc;

mod expansion;
mod page;
#[cfg(test)]
pub(crate) use expansion::VIRTUAL_SOURCES;
pub(crate) use page::select_page;
pub(crate) mod forecast;
mod positive;
mod subject_merge;
mod window;
use expansion::{Expansion, ExpansionInput, ExpansionSource, ExpansionStep};
pub(crate) use positive::PositivePlan;

/// A selected BGP order carrying its original native array/control admission.
/// The resident variant borrows the caller-owned cache's immutable Arc.
#[derive(Clone, Debug)]
pub(crate) enum BgpOrder {
    Static(&'static [usize]),
    Caller(Arc<[usize]>),
    Native(SharedWorkspace<AdmittedVec<usize>>),
}

impl BgpOrder {
    pub(crate) fn from_admitted(
        order: AdmittedVec<usize>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        Ok(Self::Native(SharedWorkspace::new_admitted(
            order, workspace,
        )?))
    }
}

impl std::ops::Deref for BgpOrder {
    type Target = [usize];
    fn deref(&self) -> &[usize] {
        match self {
            Self::Static(order) => order,
            Self::Caller(order) => order,
            Self::Native(order) => order,
        }
    }
}

impl AsRef<[usize]> for BgpOrder {
    fn as_ref(&self) -> &[usize] {
        self
    }
}

/// The guaranteed incoming bindings and row forecast of a positive driver.
#[derive(Clone)]
pub(crate) struct SeedEstimate {
    pub(crate) schema: VarSchema,
    pub(crate) bound: VarSchema,
    pub(crate) rows: u64,
}

impl SeedEstimate {
    /// Price exactly the binding mask the indexed kernel can rely on for a bag.
    pub(crate) fn from_rows_admitted<I: ViewTermId>(
        input: &SolutionSeq<I>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        Ok(Self {
            schema: (*input.schema).clone(),
            bound: VarSchema::from_vars_admitted(
                input
                    .schema
                    .vars()
                    .iter()
                    .enumerate()
                    .filter(|(column, _)| {
                        !input.rows.is_empty()
                            && input.rows.iter().all(|row| row[*column].is_some())
                    })
                    .map(|(_, variable)| variable.clone()),
                workspace,
            )?,
            rows: u64::try_from(input.rows.len()).map_err(|_| EvalError::WorkspaceBoundOverflow)?,
        })
    }
}

impl Default for SeedEstimate {
    fn default() -> Self {
        Self {
            schema: VarSchema::default(),
            bound: VarSchema::default(),
            rows: 1,
        }
    }
}

/// The `rdf:reifies` predicate IRI — the indirection edge of the RDF 1.2 reification
/// layer. A triple pattern whose predicate is bound to this IRI (and whose object is a
/// quoted-triple pattern) draws candidates from the dataset's reifier side-table via
/// [`RdfDataset::reifier_quads`], which is invisible to the `quads` table.
use purrdf_iri::vocab::rdf::REIFIES as RDF_REIFIES;

/// The `NUL`-prefixed marker that distinguishes a synthetic blank-node slot
/// variable from a real, projectable SPARQL variable.
///
/// Spelled out in full rather than as the bare `NUL`: a blank label SHARED between
/// the pieces of one basic graph pattern is renamed to a different `NUL`-prefixed
/// variable (see `crate::blank_scope`), and that one must keep its column here so
/// the pieces can join on it.
const BLANK_VAR_PREFIX: &str = "\u{0}bnode:";

/// A compiled triple-pattern position.
enum Pos<I: ViewTermId = TermId> {
    /// A variable (or blank-node) column index into the working schema.
    Slot(usize),
    /// A ground constant resolved to its dataset id.
    Bound(I),
    /// A nested RDF 1.2 quoted-triple pattern `<<( s p o )>>` that contains at least
    /// one variable (a fully-ground quoted triple resolves to a single [`Pos::Bound`]
    /// id instead). Binding descends into the candidate row's triple-term value,
    /// unifying the inner positions and enforcing repeated-variable consistency.
    Triple(OwnedTriplePos<I>),
}

/// One compiled box and its original admission. The grant follows the box,
/// so it covers physical deallocation as well as the node's child payloads.
struct OwnedTriplePos<I: ViewTermId> {
    node: Option<Box<TriplePos<I>>>,
    allocation: Option<crate::workspace::WorkspaceAllocation>,
    parent: Option<Box<TriplePos<I>>>,
    parent_allocation: Option<crate::workspace::WorkspaceAllocation>,
}

struct DetachedTriplePos<I: ViewTermId> {
    node: Box<TriplePos<I>>,
    allocation: Option<crate::workspace::WorkspaceAllocation>,
}

impl<I: ViewTermId> OwnedTriplePos<I> {
    fn new_admitted(
        value: TriplePos<I>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        let allocation = workspace.charge(
            u64::try_from(size_of::<TriplePos<I>>())
                .map_err(|_| EvalError::WorkspaceBoundOverflow)?,
        )?;
        let node =
            purrdf_core::small::try_boxed(value).map_err(|_| EvalError::AllocationFailed {
                construct: "compiled triple position",
            })?;
        Ok(Self {
            node: Some(node),
            allocation: Some(allocation),
            parent: None,
            parent_allocation: None,
        })
    }

    fn take(&mut self) -> Option<DetachedTriplePos<I>> {
        self.node.take().map(|node| DetachedTriplePos {
            node,
            allocation: self.allocation.take(),
        })
    }
}

impl<I: ViewTermId> From<Box<TriplePos<I>>> for OwnedTriplePos<I> {
    fn from(node: Box<TriplePos<I>>) -> Self {
        Self {
            node: Some(node),
            allocation: None,
            parent: None,
            parent_allocation: None,
        }
    }
}

impl<I: ViewTermId> std::ops::Deref for OwnedTriplePos<I> {
    type Target = TriplePos<I>;
    fn deref(&self) -> &Self::Target {
        self.node.as_deref().expect("live compiled position")
    }
}

impl<I: ViewTermId> purrdf_lex::walk::DismantleOwned for DetachedTriplePos<I> {
    fn take_child(&mut self) -> Option<Self> {
        for position in [&mut self.node.s, &mut self.node.p, &mut self.node.o] {
            if let Pos::Triple(child) = position
                && let Some(node) = child.take()
            {
                return Some(node);
            }
        }
        None
    }

    fn store_parent(&mut self, parent: Option<Self>) {
        let child = self
            .node
            .last_taken_child()
            .expect("the selected child slot is vacant");
        if let Some(parent) = parent {
            child.parent = Some(parent.node);
            child.parent_allocation = parent.allocation;
        }
    }

    fn take_parent(&mut self) -> Option<Self> {
        let child = self
            .node
            .last_taken_child()
            .expect("the resumed parent has a vacant child");
        child.parent.take().map(|node| Self {
            node,
            allocation: child.parent_allocation.take(),
        })
    }
}

impl<I: ViewTermId> TriplePos<I> {
    fn last_taken_child(&mut self) -> Option<&mut OwnedTriplePos<I>> {
        for position in [&mut self.o, &mut self.p, &mut self.s] {
            if let Pos::Triple(child) = position
                && child.node.is_none()
            {
                return Some(child);
            }
        }
        None
    }
}

impl<I: ViewTermId> Drop for OwnedTriplePos<I> {
    fn drop(&mut self) {
        assert!(
            self.parent.is_none() && self.parent_allocation.is_none(),
            "a compiled dismantling continuation is removed before ordinary drop"
        );
        if let Some(node) = self.take() {
            purrdf_lex::walk::dismantle_owned(node);
        }
    }
}

/// A compiled nested quoted-triple position: its three component positions, each
/// itself a [`Pos`] (so quoted triples may nest, and any component may be a variable,
/// a ground constant, or a further nested triple).
struct TriplePos<I: ViewTermId = TermId> {
    s: Pos<I>,
    p: Pos<I>,
    o: Pos<I>,
}

/// One compiled triple pattern: its three positions in `(s, p, o)` order.
struct CompiledPattern<I: ViewTermId = TermId> {
    s: Pos<I>,
    p: Pos<I>,
    o: Pos<I>,
}

impl<I: ViewTermId> CompiledPattern<I> {
    /// Whether no position is a nested quoted-triple pattern, so binding a candidate
    /// never has to resolve a term.
    #[inline]
    const fn is_flat(&self) -> bool {
        !matches!(self.s, Pos::Triple(_))
            && !matches!(self.p, Pos::Triple(_))
            && !matches!(self.o, Pos::Triple(_))
    }
}

/// Immutable positions and column layout for repeated occurrences of one BGP.
/// The input schema stays fixed; binding masks and candidate scans remain local
/// to each occurrence. A missing ground term retains the full empty header.
pub(crate) struct CompiledBgp<I: ViewTermId> {
    working: VarSchema,
    compiled: Option<AdmittedVec<CompiledPattern<I>>>,
    projection: Option<BgpProjection>,
}

impl<I: ViewTermId> CompiledBgp<I> {
    /// Compile a root BGP component without a seed or window.
    pub(crate) fn compile_factor<D: DatasetView<Id = I> + Sync>(
        patterns: &[TriplePattern],
        ctx: &EvalCtx<'_, D>,
    ) -> Result<Self, EvalError> {
        compile_bgp(patterns, None, false, ctx)
    }

    /// Run the original indexed kernel for this unseeded component.
    pub(crate) fn eval_factor<D: DatasetView<Id = I> + Sync>(
        &self,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<SolutionSeq<I>, EvalError> {
        eval_compiled_bgp(self, None, None, None, ctx)
    }

    /// A missing ground term makes the whole BGP empty before any scan.
    pub(crate) const fn is_impossible(&self) -> bool {
        self.compiled.is_none()
    }

    /// Keep every real output column even when compilation or a scan yields no row.
    fn empty(&self, workspace: &crate::WorkspaceCapability) -> Result<SolutionSeq<I>, EvalError> {
        self.projection.as_ref().map_or_else(
            || {
                Ok(SolutionSeq::empty(
                    VarSchema::from_vars_admitted(
                        self.working
                            .vars()
                            .iter()
                            .filter(|variable| !is_blank_var(variable))
                            .cloned(),
                        workspace,
                    )?
                    .shared_admitted(workspace)?,
                ))
            },
            |projection| Ok(SolutionSeq::empty(projection.schema.clone())),
        )
    }

    /// Remove only BGP-local blank slots; retain row order and multiplicity.
    fn project(
        &self,
        rows: AdmittedVec<RetainedRow<I>>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<SolutionSeq<I>, EvalError> {
        match &self.projection {
            Some(projection) => projection.apply(rows, workspace),
            None => BgpProjection::new_admitted(&self.working, workspace)?.apply(rows, workspace),
        }
    }
}

/// Evaluate a basic graph pattern to a multiset of solutions over its real
/// (non-blank) variables.
/// # A leaf of the partial-lift channel
///
/// A basic graph pattern has no sub-pattern, so there is no child truncation to compose:
/// it is where a truncation ORIGINATES rather than somewhere one passes through. The
/// dispatch in [`crate::eval::eval`] therefore wraps this result directly, and this
/// function keeps its `&EvalCtx` (shared, not exclusive) borrow — the property that lets
/// a parallel worker call it from a shared context.
// Out of line by design: see the thin-dispatcher invariant on `eval::eval_node`.
#[inline(never)]
pub(crate) fn eval_bgp<D: DatasetView + Sync>(
    patterns: &[TriplePattern],
    ctx: &EvalCtx<'_, D>,
) -> Result<SolutionSeq<D::Id>, EvalError> {
    eval_bgp_seeded(patterns, None, None, ctx)
}

/// The same indexed kernel, driven by a compatible binding bag. Computed terms
/// remain in their source columns; a computed term in a pattern slot cannot match
/// a dataset identity and is rejected before scanning. Duplicate and partially-bound
/// input rows remain independent.
/// A retained unit order applies only without a seed; the differential structural
/// override and an actual seed's mask keep their existing ordering paths.
pub(crate) fn eval_bgp_seeded<D: DatasetView + Sync>(
    patterns: &[TriplePattern],
    input: Option<crate::eval::PositiveInput<'_, D::Id>>,
    selected_order: Option<BgpOrder>,
    ctx: &EvalCtx<'_, D>,
) -> Result<SolutionSeq<D::Id>, EvalError> {
    if patterns.is_empty() {
        return input.map_or_else(
            || SolutionSeq::unit_admitted(&ctx.growth),
            |input| Ok(input.into_sequence()),
        );
    }
    let schema = input.as_ref().map(|input| input.rows().schema.as_ref());
    let compiled = compile_bgp(patterns, schema, false, ctx)?;
    let window = input
        .is_none()
        .then_some(ctx.window_bgp.as_ref())
        .flatten()
        .filter(|(address, _)| *address == patterns.as_ptr() as usize)
        .map(|(_, spec)| spec);
    eval_compiled_bgp(&compiled, input, selected_order, window, ctx)
}

/// Prepare a seeded OPTIONAL leaf lazily inside its normal node checkpoint, then
/// reuse its immutable layout and positions for later driver occurrences.
pub(crate) fn eval_bgp_seeded_cached<D: DatasetView + Sync>(
    patterns: &[TriplePattern],
    input: crate::eval::PositiveInput<'_, D::Id>,
    cache: &mut Option<CompiledBgp<D::Id>>,
    ctx: &EvalCtx<'_, D>,
) -> Result<SolutionSeq<D::Id>, EvalError> {
    if patterns.is_empty() {
        return Ok(input.into_sequence());
    }
    if cache.is_none() {
        *cache = Some(compile_bgp(
            patterns,
            Some(&input.rows().schema),
            true,
            ctx,
        )?);
    }
    let compiled = cache.as_ref().expect("the BGP was prepared above");
    debug_assert_eq!(
        &compiled.working.vars()[..input.rows().schema.len()],
        input.rows().schema.vars(),
        "repeated BGP occurrences retain the same input column layout"
    );
    eval_compiled_bgp(compiled, Some(input), None, None, ctx)
}

fn compile_bgp<D: DatasetView + Sync>(
    patterns: &[TriplePattern],
    input: Option<&VarSchema>,
    retain_projection: bool,
    ctx: &EvalCtx<'_, D>,
) -> Result<CompiledBgp<D::Id>, EvalError> {
    // Pass 1: collect every slot variable (real + synthetic blank) in first-seen
    // (subject, predicate, object) order — the working column layout.
    let working = collect_slots_admitted(patterns, input, &ctx.growth)?;

    let projection = retain_projection
        .then(|| BgpProjection::new_admitted(&working, &ctx.growth))
        .transpose()?;

    // Pass 2: compile each pattern; a ground constant absent from the dataset makes
    // the whole BGP empty.
    let mut compiled = AdmittedVec::new(&ctx.growth);
    for pattern in patterns {
        match compile_pattern_admitted(pattern, &working, ctx.dataset, &ctx.growth, &|value| {
            ctx.term_id_by_value(value)
        })? {
            Some(cp) => compiled.push(cp)?,
            None => {
                return Ok(CompiledBgp {
                    working,
                    compiled: None,
                    projection,
                });
            }
        }
    }
    Ok(CompiledBgp {
        working,
        compiled: Some(compiled),
        projection,
    })
}

/// Whether any of `patterns` has `variable` as its subject, predicate or object.
pub(crate) fn holds_variable(patterns: &[TriplePattern], variable: &Variable) -> bool {
    use purrdf_sparql_algebra::NamedNodePattern;
    patterns.iter().any(|pattern| {
        matches!(&pattern.predicate, NamedNodePattern::Variable(held) if held == variable)
            || [&pattern.subject, &pattern.object]
                .into_iter()
                .any(|term| matches!(term, TermPattern::Variable(held) if held == variable))
    })
}

/// The rows of `pattern` as the dataset's own estimate gives them. [`base_cardinality`]
/// prefers structural statistics, which a dataset may count anew over all its quads for
/// every question. That is too much for a decision made once per evaluation of a join.
fn indexed_rows<D: DatasetView>(
    estimates: Estimates,
    dataset: &D,
    pattern: &CompiledPattern<D::Id>,
    scope: &GraphScope<D::Id>,
) -> u64 {
    let (s, p, o) = (
        constant_of(&pattern.s),
        constant_of(&pattern.p),
        constant_of(&pattern.o),
    );
    let rows = |g| {
        let probe = purrdf_core::ProbePattern { s, p, o, g };
        let components = components_of(&pattern.o, constant_of);
        estimates.rows(dataset, s, p, o, g).saturating_add(
            dataset
                .statement_cardinality_estimate(probe, components)
                .unwrap_or(0),
        )
    };
    match scope {
        GraphScope::One(graph) => rows(*graph),
        GraphScope::Merge(graphs) => graphs
            .iter()
            .map(|&graph| rows(GraphMatch::Named(graph)))
            .fold(0, u64::saturating_add),
    }
}

/// The estimated rows of the most selective pattern that `variable` reaches through shared
/// slots: the least that evaluating those patterns on their own reads. Patterns apart from
/// them form a product with the rest in every order and are left out.
pub(crate) fn least_connected_read<D: DatasetView + Sync>(
    patterns: &[TriplePattern],
    variable: &Variable,
    ctx: &EvalCtx<'_, D>,
) -> Result<u64, EvalError> {
    let program = compile_bgp(patterns, None, false, ctx)?;
    // A ground term the dataset does not hold: nothing is read.
    let Some(compiled) = &program.compiled else {
        return Ok(0);
    };
    let Some(start) = program.working.index_of(variable) else {
        return Ok(0);
    };
    let scope = ctx.active_dataset.scope_for(ctx.active_graph);
    let mut reached = AdmittedVec::with_capacity(program.working.len(), &ctx.growth)?;
    for column in 0..program.working.len() {
        reached.push_reserved(column == start);
    }
    let mut taken = AdmittedVec::with_capacity(compiled.len(), &ctx.growth)?;
    for _ in 0..compiled.len() {
        taken.push_reserved(false);
    }
    let mut least = u64::MAX;
    let mut grew = true;
    while std::mem::take(&mut grew) {
        for (index, pattern) in compiled.iter().enumerate() {
            if taken[index] {
                continue;
            }
            let positions = [&pattern.s, &pattern.p, &pattern.o];
            let mut connected = false;
            for position in positions {
                for_each_slot_admitted(position, &ctx.growth, &mut |column| {
                    connected |= reached[column];
                    Ok(())
                })?;
            }
            if !connected {
                continue;
            }
            for position in positions {
                for_each_slot_admitted(position, &ctx.growth, &mut |column| {
                    reached.as_mut_slice()[column] = true;
                    Ok(())
                })?;
            }
            taken.as_mut_slice()[index] = true;
            grew = true;
            least = least.min(indexed_rows(ctx.estimates(), ctx.dataset, pattern, &scope));
        }
    }
    Ok(least)
}

/// The single indexed BGP execution kernel, shared by ordinary and retained
/// preparation. Every occurrence chooses its own binding mask and order.
fn eval_compiled_bgp<D: DatasetView + Sync>(
    program: &CompiledBgp<D::Id>,
    input: Option<crate::eval::PositiveInput<'_, D::Id>>,
    mut selected_order: Option<BgpOrder>,
    window: Option<&crate::shapes::window::WindowSpec>,
    ctx: &EvalCtx<'_, D>,
) -> Result<SolutionSeq<D::Id>, EvalError> {
    if input.is_none()
        && window.is_none()
        && let Some(rows) = subject_merge::evaluate(program, ctx, &mut selected_order)?
    {
        return Ok(rows);
    }
    match prepare_compiled_bgp(program, input, selected_order, window, false, ctx)? {
        BgpPreparation::Complete(rows) => Ok(rows),
        BgpPreparation::Final(_) => Err(EvalError::internal(
            "a draining BGP returned a retained final stage",
        )),
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "one inline preparation handoff preserves admitted ownership without another allocation"
)]
enum BgpPreparation<I: ViewTermId, P> {
    Complete(SolutionSeq<I>),
    Final(PreparedFinalBgp<I, P>),
}

/// Interior stages keep their original breadth-first bags and ordered commits.
/// The final stage retains only its driving relation and source continuation.
struct PreparedFinalBgp<I: ViewTermId, P> {
    rows: AdmittedVec<RetainedRow<I>>,
    pattern: usize,
    scope: GraphScope<I>,
    window: Option<window::PreparedWindow<I>>,
    plan: Option<P>,
    range: Option<crate::expr::RetainedAnnotationRange>,
    reifies_id: Option<I>,
    unit_driven: bool,
    ceiling: Option<usize>,
    metered: bool,
}

pub(crate) type CandidateRows<'a, I> =
    crate::WorkspaceBox<dyn Iterator<Item = Result<QuadIds<I>, EvalError>> + Send + 'a>;

/// The additive transferable capability is selected at cursor entry. Existing
/// DatasetView callers keep their original generic contract and scan bodies.
type OpenCandidateSource<D> =
    for<'d> fn(
        &EvalCtx<'d, D>,
        ExpansionSource<<D as DatasetView>::Id, <D as DatasetView>::ProbePlan>,
        Option<crate::expr::RetainedAnnotationRange>,
    ) -> Result<CandidateRows<'d, <D as DatasetView>::Id>, EvalError>;

pub(crate) struct BgpSourceFactory<D: DatasetView + Sync> {
    open: OpenCandidateSource<D>,
}

impl<D: DatasetView + Sync> Copy for BgpSourceFactory<D> {}
impl<D: DatasetView + Sync> Clone for BgpSourceFactory<D> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<D: purrdf_core::CursorDatasetView> BgpSourceFactory<D> {
    pub(crate) fn for_view() -> Self {
        Self {
            open: open_retained_candidates::<D>,
        }
    }
}

impl<D: DatasetView + Sync> BgpSourceFactory<D> {
    /// The sources of a view known only as a [`DatasetView`], if it has cursor reads.
    pub(crate) fn of_view() -> Option<Self> {
        D::with_cursor_reads(ViewSources)
    }
}

/// Selects the sources of a view that has cursor reads.
struct ViewSources;

impl<D: DatasetView + Sync> purrdf_core::CursorReads<D> for ViewSources {
    type Output = BgpSourceFactory<D>;

    fn with_cursor(self) -> Self::Output
    where
        D: purrdf_core::CursorDatasetView + Send,
    {
        BgpSourceFactory::for_view()
    }
}

fn open_retained_candidates<'d, D: purrdf_core::CursorDatasetView>(
    ctx: &EvalCtx<'d, D>,
    source: ExpansionSource<D::Id, D::ProbePlan>,
    range: Option<crate::expr::RetainedAnnotationRange>,
) -> Result<CandidateRows<'d, D::Id>, EvalError> {
    match source {
        ExpansionSource::Ordinary {
            plan,
            bounds: [s, p, o],
            graph,
        } => {
            let plan = plan.unwrap_or_else(|| {
                ctx.dataset
                    .probe_plan(s.is_some(), p.is_some(), o.is_some(), graph)
            });
            retain_candidate_source(
                ctx,
                ctx.dataset
                    .cursor_quads_for_pattern_with_plan(plan, s, p, o, graph)
                    .map(Ok),
            )
        }
        ExpansionSource::Virtual(probe) => retain_candidate_source(
            ctx,
            statement_layer::StatementCursor::new(ctx.dataset, probe, range, ctx),
        ),
        ExpansionSource::Window => Err(EvalError::internal(
            "a window source requires its original prepared candidate owner",
        )),
    }
}

fn retain_candidate_source<'d, D: DatasetView + Sync, T>(
    ctx: &EvalCtx<'d, D>,
    mut rows: T,
) -> Result<CandidateRows<'d, D::Id>, EvalError>
where
    T: Iterator<Item = Result<QuadIds<D::Id>, EvalError>> + Send + 'd,
{
    let dataset = ctx.dataset;
    let workspace = ctx.workspace.clone();
    let mut ended = false;
    let rows = std::iter::from_fn(move || {
        if ended {
            return None;
        }
        if let Some(error) = dataset.read_error() {
            ended = true;
            return Some(Err(workspace.source_error(error)));
        }
        let row = rows.next();
        if let Some(error) = dataset.read_error() {
            ended = true;
            return Some(Err(workspace.source_error(error)));
        }
        if !matches!(row, Some(Ok(_))) {
            ended = true;
        }
        row
    });
    Ok(
        crate::WorkspaceBox::new_admitted(rows, &ctx.growth)?.coerce(
            |rows| -> Box<dyn Iterator<Item = Result<QuadIds<D::Id>, EvalError>> + Send + 'd> {
                rows
            },
        ),
    )
}

pub(crate) enum BgpCursorPoll<I: ViewTermId> {
    Row(SolutionSeq<I>),
    Complete {
        header: SolutionSeq<I>,
        produced: usize,
    },
}

#[expect(
    clippy::large_enum_variant,
    reason = "the cursor moves into its admitted producer owner without another allocation"
)]
pub(crate) enum BgpStart<'a, I: ViewTermId, P> {
    Complete(SolutionSeq<I>),
    Cursor(BgpCursor<'a, I, P>),
}

pub(crate) fn start_bgp_cursor<'a, D: DatasetView + Sync>(
    patterns: &[TriplePattern],
    input: Option<crate::eval::PositiveInput<'_, D::Id>>,
    mut selected_order: Option<BgpOrder>,
    ctx: &EvalCtx<'a, D>,
) -> Result<BgpStart<'a, D::Id, D::ProbePlan>, EvalError> {
    if patterns.is_empty() {
        return input
            .map_or_else(
                || SolutionSeq::unit_admitted(&ctx.growth),
                |input| Ok(input.into_sequence()),
            )
            .map(BgpStart::Complete);
    }
    let schema = input.as_ref().map(|input| input.rows().schema.as_ref());
    let mut program = compile_bgp(patterns, schema, false, ctx)?;
    let window = input
        .is_none()
        .then_some(ctx.window_bgp.as_ref())
        .flatten()
        .filter(|(address, _)| *address == patterns.as_ptr() as usize)
        .map(|(_, spec)| spec);
    if input.is_none()
        && window.is_none()
        && let Some((cursor, projection)) =
            subject_merge::start_with(&program, ctx, &mut selected_order, || {
                BgpProjection::new_admitted(&program.working, &ctx.growth)
            })?
    {
        program.projection = Some(projection);
        return Ok(BgpStart::Cursor(BgpCursor {
            kind: BgpCursorKind::Subject {
                program,
                cursor: Some(cursor),
                produced: 0,
            },
        }));
    }
    let fuel_ceiling = ctx.governor_state().is_some_and(|state| {
        state
            .caller_ceiling(purrdf_core::ResourceDimension::Fuel)
            .is_some()
    });
    let cell_ceiling = ctx.cell_row_ceiling(program.working.len());
    // A cursor whose blocks grow settles each candidate itself, so a limit can end it.
    let retain_final = window.is_none()
        && (ctx.cursor_blocks_grow()
            || (ctx.stop_signal().is_none() && cell_ceiling.is_none() && !fuel_ceiling));
    if !retain_final && window.is_none() {
        // Finite fuel settles ordered driver charges before its rows are licensed;
        // this is the original BGP unit, rather than a staged final query answer.
        ctx.note_cursor_buffer(crate::eval::CursorBufferReason::GovernorSettlement);
    }
    match prepare_compiled_bgp(&program, input, selected_order, window, retain_final, ctx)? {
        BgpPreparation::Complete(rows) => Ok(BgpStart::Complete(rows)),
        BgpPreparation::Final(mut stage) => {
            program.projection = Some(BgpProjection::new_admitted(&program.working, &ctx.growth)?);
            let rows = std::mem::replace(&mut stage.rows, AdmittedVec::new(&ctx.growth));
            Ok(BgpStart::Cursor(BgpCursor {
                kind: BgpCursorKind::Indexed(IndexedBgpCursor {
                    program: crate::workspace::NativeSharedWorkspace::new_admitted(
                        program,
                        &ctx.growth,
                    )?,
                    stage,
                    remaining: rows.into_iter(),
                    current: None,
                    source: None,
                    expansion: None,
                    ledger: AdmittedVec::new(&ctx.growth),
                    produced: 0,
                    drivers: 0,
                    resumed: None,
                    charged_each: fuel_ceiling,
                    cell_ceiling,
                    ended: false,
                }),
            }))
        }
    }
}

pub(crate) struct BgpCursor<'a, I: ViewTermId, P> {
    kind: BgpCursorKind<'a, I, P>,
}

#[allow(
    clippy::large_enum_variant,
    reason = "both cursor kinds go into the same admitted producer owner"
)]
enum BgpCursorKind<'a, I: ViewTermId, P> {
    Indexed(IndexedBgpCursor<'a, I, P>),
    Subject {
        program: CompiledBgp<I>,
        cursor: Option<subject_merge::Cursor<'a, I>>,
        produced: usize,
    },
}

impl<'a, I: ViewTermId, P: Copy + Send + Sync> BgpCursor<'a, I, P> {
    pub(crate) fn stop<D: DatasetView<Id = I, ProbePlan = P> + Sync>(
        &mut self,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<(), EvalError> {
        match &mut self.kind {
            BgpCursorKind::Indexed(cursor) => cursor.stop(ctx),
            BgpCursorKind::Subject { cursor, .. } => {
                *cursor = None;
                Ok(())
            }
        }
    }

    pub(crate) fn next<'d: 'a, D: DatasetView<Id = I, ProbePlan = P> + Sync>(
        &mut self,
        ctx: &mut EvalCtx<'d, D>,
        factory: BgpSourceFactory<D>,
    ) -> Result<BgpCursorPoll<I>, EvalError> {
        match &mut self.kind {
            BgpCursorKind::Indexed(cursor) => cursor.next(ctx, factory),
            BgpCursorKind::Subject {
                program,
                cursor,
                produced,
            } => {
                let wanted = ctx.cursor_block_rows(*produced);
                let mut rows = AdmittedVec::new(&ctx.growth);
                while rows.len() < wanted
                    && let Some(scan) = cursor
                {
                    match scan.next(program, ctx)? {
                        Some(row) => rows.push(row)?,
                        None => *cursor = None,
                    }
                }
                if !rows.is_empty() {
                    *produced = produced
                        .checked_add(rows.len())
                        .ok_or(EvalError::WorkspaceBoundOverflow)?;
                    return program.project(rows, &ctx.growth).map(BgpCursorPoll::Row);
                }
                Ok(BgpCursorPoll::Complete {
                    header: program.empty(&ctx.growth)?,
                    produced: *produced,
                })
            }
        }
    }
}

struct IndexedBgpCursor<'a, I: ViewTermId, P> {
    program: crate::workspace::NativeSharedWorkspace<CompiledBgp<I>>,
    stage: PreparedFinalBgp<I, P>,
    remaining: crate::AdmittedVecIntoIter<RetainedRow<I>>,
    current: Option<RetainedRow<I>>,
    source: Option<CandidateRows<'a, I>>,
    /// The lookup of the current driving row where a full block left it, with the number of
    /// candidates read from it.
    resumed: Option<(ExpansionSource<I, P>, usize)>,
    expansion: Option<Expansion<I>>,
    ledger: AdmittedVec<crate::governor::ItemCharge>,
    produced: usize,
    /// How many driving rows were taken from `remaining`.
    drivers: usize,
    /// Whether a fuel ceiling can end the scan, so that each candidate is charged as it is
    /// read and not with its driving row.
    charged_each: bool,
    /// The number of rows that a ceiling on cells admits.
    cell_ceiling: Option<usize>,
    ended: bool,
}

/// Settle one candidate against the ceilings that can end the scan: its fuel where
/// `charged_each`, and the cells of its row after `produced` rows. A candidate that crosses a
/// ceiling gives no row.
fn admit_step<D: DatasetView + Sync>(
    step: ExpansionStep<D::Id>,
    charged_each: bool,
    cell_ceiling: Option<usize>,
    produced: usize,
    columns: usize,
    ctx: &EvalCtx<'_, D>,
) -> ExpansionStep<D::Id> {
    if matches!(step, ExpansionStep::Stop) {
        return step;
    }
    if charged_each
        && ctx
            .charge_occurrences(crate::governor::ChargePoint::BgpCandidateQuad, 1)
            .is_err()
    {
        return ExpansionStep::Stop;
    }
    if matches!(step, ExpansionStep::Row(_))
        && cell_ceiling.is_some_and(|ceiling| produced >= ceiling)
        && ctx
            .observe_cells(produced.saturating_add(1), columns)
            .is_err()
    {
        return ExpansionStep::Stop;
    }
    step
}

/// How many driving rows a cursor with growing blocks reads candidate by candidate.
const STREAMED_DRIVERS: usize = 64;

impl<'a, I: ViewTermId, P: Copy + Send + Sync> IndexedBgpCursor<'a, I, P> {
    pub(crate) fn stop<D: DatasetView<Id = I, ProbePlan = P> + Sync>(
        &mut self,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<(), EvalError> {
        // A ceiling has settled the charges already when a consumer stops at the same row.
        if self.ended {
            return Ok(());
        }
        self.source = None;
        if self.current.is_some() {
            self.end_driver()?;
        }
        self.finish(ctx)
    }

    pub(crate) fn next<'d: 'a, D: DatasetView<Id = I, ProbePlan = P> + Sync>(
        &mut self,
        ctx: &mut EvalCtx<'d, D>,
        factory: BgpSourceFactory<D>,
    ) -> Result<BgpCursorPoll<I>, EvalError> {
        let wanted = ctx.cursor_block_rows(self.produced);
        let mut rows = AdmittedVec::new(&ctx.growth);
        while rows.len() < wanted && self.advance(&mut rows, wanted, ctx, factory)? {}
        if rows.is_empty() {
            return Ok(BgpCursorPoll::Complete {
                header: self.program.empty(&ctx.growth)?,
                produced: self.produced,
            });
        }
        self.program
            .project(rows, &ctx.growth)
            .map(BgpCursorPoll::Row)
    }

    /// Add the next rows to `rows`, up to `wanted` in all, or return `false` after the last
    /// one.
    fn advance<'d: 'a, D: DatasetView<Id = I, ProbePlan = P> + Sync>(
        &mut self,
        rows: &mut AdmittedVec<RetainedRow<I>>,
        wanted: usize,
        ctx: &mut EvalCtx<'d, D>,
        factory: BgpSourceFactory<D>,
    ) -> Result<bool, EvalError> {
        loop {
            if self.ended {
                return Ok(false);
            }
            if self
                .stage
                .ceiling
                .is_some_and(|ceiling| self.produced >= ceiling)
            {
                self.stop(ctx)?;
                continue;
            }
            if self.current.is_none() {
                if ctx
                    .governor_state()
                    .is_some_and(|state| state.tripped().is_some())
                {
                    self.finish(ctx)?;
                    continue;
                }
                self.current = self.remaining.next();
                self.drivers += 1;
                if self.current.is_none() {
                    self.finish(ctx)?;
                    continue;
                }
            }
            let cp = &self
                .program
                .compiled
                .as_ref()
                .expect("compiled final pattern")[self.stage.pattern];
            let row = self.current.as_ref().expect("one current driving row");
            let input = ExpansionInput {
                pattern: cp,
                row,
                scope: &self.stage.scope,
                plan: self.stage.plan,
                reifies: self.stage.reifies_id,
                unit_driven: self.stage.unit_driven,
                windowed: self.stage.window.is_some(),
            };
            if self.expansion.is_none() {
                self.expansion = Some(Expansion::new(&input, ctx)?);
            }
            if self.source.is_none() {
                let resumed = self.resumed.take().or_else(|| {
                    self.expansion
                        .as_mut()
                        .expect("one driving expansion")
                        .source(&input, ctx)
                        .map(|source| (source, 0))
                });
                let Some((source, already_read)) = resumed else {
                    self.end_driver()?;
                    continue;
                };
                // After the first driving rows, a block that grows takes what one driving row
                // has until the block is full, which needs no source that outlives this call.
                // A driving row that fills the block is read from a retained source after it.
                if already_read == 0
                    && self.drivers > STREAMED_DRIVERS
                    && ctx.cursor_blocks_grow()
                    && let &ExpansionSource::Ordinary {
                        plan,
                        bounds: [s, p, o],
                        graph,
                    } = &source
                {
                    let before = rows.len();
                    let expansion = self.expansion.as_mut().expect("one driving expansion");
                    let ceiling = self.stage.ceiling.unwrap_or(usize::MAX);
                    let plan = plan.unwrap_or_else(|| {
                        ctx.dataset
                            .probe_plan(s.is_some(), p.is_some(), o.is_some(), graph)
                    });
                    let mut stopped = false;
                    let mut read = 0_usize;
                    for quad in ctx
                        .dataset
                        .quads_for_pattern_with_plan(&plan, s, p, o, graph)
                    {
                        read += 1;
                        let step = expansion.candidate(&input, quad, ctx)?;
                        match admit_step(
                            step,
                            self.charged_each,
                            self.cell_ceiling,
                            self.produced,
                            self.program.working.len(),
                            ctx,
                        ) {
                            ExpansionStep::Row(row) => {
                                expansion.committed();
                                self.produced = self
                                    .produced
                                    .checked_add(1)
                                    .ok_or(EvalError::WorkspaceBoundOverflow)?;
                                rows.push(row)?;
                                if self.produced >= ceiling {
                                    break;
                                }
                                if rows.len() >= wanted {
                                    self.resumed = Some((source, read));
                                    break;
                                }
                            }
                            ExpansionStep::Skip => {}
                            ExpansionStep::Stop => {
                                stopped = true;
                                break;
                            }
                        }
                    }
                    if let Some(error) = ctx.dataset.read_error() {
                        return Err(ctx.workspace.source_error(error));
                    }
                    if stopped {
                        self.end_driver()?;
                    }
                    if rows.len() > before {
                        return Ok(true);
                    }
                    continue;
                }
                let range = if matches!(&source, ExpansionSource::Virtual(_)) {
                    if let Some(range) = self.stage.range.as_mut() {
                        range.restart_driver()?;
                    }
                    self.stage.range.clone()
                } else {
                    None
                };
                let mut opened = (factory.open)(ctx, source, range)?;
                for _ in 0..already_read {
                    opened.next().transpose()?;
                }
                self.source = Some(opened);
            }
            let range = self.stage.range.clone();
            let read = range.as_ref().map(|range| range.begin_read(ctx));
            let quad = self
                .source
                .as_mut()
                .expect("one retained source")
                .next()
                .transpose();
            drop(read);
            let Some(quad) = quad? else {
                self.source = None;
                continue;
            };
            let step = self
                .expansion
                .as_mut()
                .expect("one driving expansion")
                .candidate(&input, quad, ctx)?;
            let extended = match admit_step(
                step,
                self.charged_each,
                self.cell_ceiling,
                self.produced,
                self.program.working.len(),
                ctx,
            ) {
                ExpansionStep::Row(row) => row,
                ExpansionStep::Skip => continue,
                ExpansionStep::Stop => {
                    self.end_driver()?;
                    continue;
                }
            };
            self.expansion
                .as_mut()
                .expect("one driving expansion")
                .committed();
            self.produced = self
                .produced
                .checked_add(1)
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            rows.push(extended)?;
            return Ok(true);
        }
    }

    fn end_driver(&mut self) -> Result<(), EvalError> {
        self.source = None;
        self.resumed = None;
        if let Some(error) = self
            .stage
            .range
            .as_ref()
            .and_then(crate::expr::RetainedAnnotationRange::take_failure)
        {
            return Err(error);
        }
        let expansion = self
            .expansion
            .take()
            .expect("one finishing driving expansion");
        if self.stage.metered && !self.charged_each {
            self.ledger.push(expansion.charge())?;
        }
        self.current = None;
        Ok(())
    }

    fn finish<D: DatasetView<Id = I, ProbePlan = P> + Sync>(
        &mut self,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<(), EvalError> {
        if let Some(window) = &self.stage.window {
            ctx.shape_state.work.add(0, window.comparisons())?;
        }
        if let Some(state) = ctx.governor_state()
            && state.tripped().is_none()
            && self.stage.metered
        {
            let crossing = if ctx.charge_ledger().is_some() {
                state.commit_ordered_items_observed(&self.ledger, |units| {
                    ctx.note_fuel(crate::governor::ChargePoint::BgpCandidateQuad, units);
                })
            } else {
                state.commit_ordered_items(&self.ledger)
            };
            if crossing.is_some() {
                return Err(EvalError::internal(
                    "a streamed BGP used a finite fuel settlement",
                ));
            }
        }
        self.ended = true;
        Ok(())
    }
}

fn prepare_compiled_bgp<D: DatasetView + Sync>(
    program: &CompiledBgp<D::Id>,
    input: Option<crate::eval::PositiveInput<'_, D::Id>>,
    selected_order: Option<BgpOrder>,
    window: Option<&crate::shapes::window::WindowSpec>,
    retain_final: bool,
    ctx: &EvalCtx<'_, D>,
) -> Result<BgpPreparation<D::Id, D::ProbePlan>, EvalError> {
    let working = &program.working;
    let borrowed = input.as_ref().map(crate::eval::PositiveInput::rows);
    let Some(compiled) = &program.compiled else {
        return program.empty(&ctx.growth).map(BgpPreparation::Complete);
    };
    // A singleton has only one order, regardless of nullable bindings. Retained
    // preparation needs no per-occurrence mask allocation for that fixed order.
    let mut initial = AdmittedVec::new(&ctx.growth);
    if !(program.projection.is_some() && compiled.len() == 1)
        && let Some(input) = borrowed
    {
        initial = AdmittedVec::with_capacity(working.len(), &ctx.growth)?;
        for variable in working.vars() {
            initial.push_reserved(input.schema.index_of(variable).is_some_and(|column| {
                !input.rows.is_empty() && input.rows.iter().all(|row| row[column].is_some())
            }));
        }
    }
    // An empty producer cannot extend this relation. Keep the full logical
    // header, but do not charge or allocate the ordinary unit seed: there is no
    // intermediate row. Ground-term compilation above retains read failures.
    if borrowed.is_some_and(|input| input.rows.is_empty()) {
        return program.empty(&ctx.growth).map(BgpPreparation::Complete);
    }

    // The graph scope for this BGP (resolved once — `active_graph` is fixed across a
    // single BGP; `GRAPH` wrapping is applied by `eval_graph` before recursing in).
    // Needed before planning: a pattern's cardinality is scope-dependent.
    let scope = ctx.active_dataset.scope_for(ctx.active_graph);

    // Reorder the patterns cheapest-first with the cost-based planner (memoised by the
    // engine's dataset-aware order cache when present). This is a pure permutation of a
    // commutative join: `Pos::Slot` is an absolute column index into `working`, so
    // reordering cannot change which columns bind — the multiset result is identical,
    // only the join shape (and so the cost) changes.
    //
    // The differential planner-correctness test can force the retired structural
    // heuristic instead; because the reorder is still just a permutation, the result
    // multiset must stay identical.
    let order = if ctx.options.force_structural_bgp_order {
        BgpOrder::from_admitted(
            structural_order_admitted(compiled, &ctx.growth)?,
            &ctx.growth,
        )?
    } else if let Some(order) = selected_order.filter(|_| input.is_none()) {
        order
    } else {
        plan_or_cached_order(
            ctx.estimates(),
            compiled,
            ctx.dataset,
            &scope,
            &initial,
            ctx.bgp_order_cache,
            &ctx.growth,
        )?
    };

    // The interned id of `rdf:reifies`, resolved once. `None` ⇒ the dataset has no
    // reifier layer at all (the predicate was never interned), so no virtual reifier
    // candidates exist for any pattern.
    //
    // Resident callers keep their existing process-wide borrowed lookup value.
    // A bounded query admits its lexical input before first construction and
    // retains the same native reverse identity through its query-owned memo.
    static REIFIES: std::sync::OnceLock<purrdf_core::TermValue> = std::sync::OnceLock::new();
    let reifies_id = if ctx.growth.is_bounded() {
        let reifies_value = ctx.growth.iri(RDF_REIFIES)?;
        ctx.term_id_by_value(&reifies_value)?
    } else {
        let reifies_value =
            REIFIES.get_or_init(|| purrdf_core::TermValue::Iri(RDF_REIFIES.to_owned()));
        ctx.term_id_by_value(reifies_value)?
    };

    let window = window
        .map(|spec| {
            window::PreparedWindow::new(compiled, working, &order, &scope, spec, reifies_id, ctx)
        })
        .transpose()?;
    if let Some(window) = &window {
        ctx.shape_state.work.add(window.visits, 0)?;
        if ctx
            .charge_occurrences(
                crate::governor::ChargePoint::BgpCandidateQuad,
                window.visits,
            )
            .is_err()
        {
            return program.empty(&ctx.growth).map(BgpPreparation::Complete);
        }
    }

    // Whether this execution charges fuel at all. Read once, outside the pattern loop:
    // an ungoverned run (and a run whose caller set only a deadline or only an answer
    // cap) answers `false` here and allocates no charge ledger, so the index-nested-loop
    // below is byte-for-byte the loop it was before governors existed.
    let metered = ctx
        .governor_state()
        .is_some_and(|state| state.is_engaged_in(purrdf_core::ResourceDimension::Fuel));
    // A latching stop signal is inherently a sequential observation boundary. Keeping
    // this scan on one worker makes the rows accepted before the firing poll a genuine
    // source-order prefix instead of a scheduling-dependent mixture of later chunks.
    let stop_observable = ctx.stop_signal().is_some();

    // The answer-cap / `LIMIT` pushdown's verdict for this BGP: the number of output rows
    // past which nothing this node produces can reach the query's answer. `None` is every
    // BGP the plan did not license a ceiling for, and costs one hash probe.
    //
    // It is applied to the **last** pattern of the join order and to no other, because
    // only there are the loop's accumulated rows this node's OUTPUT rows. Cutting an
    // earlier stage would cut *intermediate* rows, and an intermediate row that a later
    // pattern fails to extend contributes no output row at all — so `k` intermediates can
    // yield fewer than `k` answers, and the query would report a short answer as a
    // complete one. The last stage has no such gap: its rows are the answer rows, in
    // order, so stopping at `k` of them yields exactly the first `k`.
    let ceiling = ctx.row_ceiling();
    let last_stage = order.len().saturating_sub(1);

    // Index-nested-loop evaluation. Rows start as a single all-unbound solution. That
    // seed is itself a working-width intermediate row, so a ceiling narrower than one row
    // refuses it before the `SmallVec` is allocated.
    let cell_ceiling = ctx.cell_row_ceiling(working.len());
    if cell_ceiling == Some(0) {
        let _ = ctx.observe_cells(1, working.len());
        return program.empty(&ctx.growth).map(BgpPreparation::Complete);
    }
    let input_rows = borrowed.map_or(1, |input| input.rows.len());
    if cell_ceiling.is_some_and(|ceiling| input_rows > ceiling) {
        let _ = ctx.observe_cells(
            cell_ceiling.expect("a ceiling exists").saturating_add(1),
            working.len(),
        );
        return program.empty(&ctx.growth).map(BgpPreparation::Complete);
    }
    let unit_driven = input.is_none();
    let mut seed = AdmittedVec::new(&ctx.growth);
    match input {
        Some(input) => {
            for row in input.into_rows() {
                seed.push(
                    RetainedRow::from_cells(
                        working.len(),
                        (0..working.len()).map(|column| row.get(column).copied().flatten()),
                        &ctx.growth,
                    )?
                    .with_evidence_from(&row, &ctx.growth)?,
                )?;
            }
        }
        None => seed.push(RetainedRow::from_cells(
            working.len(),
            std::iter::repeat_n(None, working.len()),
            &ctx.growth,
        )?)?,
    }
    let mut rows = seed;
    if rows.is_empty() {
        return program.empty(&ctx.growth).map(BgpPreparation::Complete);
    }
    if order.len() > 1 {
        ctx.note_cursor_buffer(crate::eval::CursorBufferReason::IntermediateRelation);
    }
    for (stage, &i) in order.iter().enumerate() {
        let cp = &compiled[i];
        let annotation_range = ctx.annotation_range.as_ref().and_then(|ranges| {
            ranges.iter().find(|range| {
                matches!(&cp.o, Pos::Slot(slot)
                if working.vars().get(*slot).is_some_and(|variable| range.matches(variable)))
            })
        });
        // All driving ordinals are ordered once, then swept against the native
        // partition. Publication still follows the original input-row order.
        let sweep = window
            .as_ref()
            .map(|window| window.prepare_stage(i, cp, &rows, ctx))
            .transpose()?;
        // Ordinary unit-driven BGPs have a uniform binding mask. A UNION seed
        // can omit different variables in each row, so choose its probe per row.
        let plan: Option<D::ProbePlan> = if unit_driven {
            match &scope {
                GraphScope::One(gm) => Some(ctx.dataset.probe_plan(
                    query_id(&cp.s, &rows[0]).is_some(),
                    query_id(&cp.p, &rows[0]).is_some(),
                    query_id(&cp.o, &rows[0]).is_some(),
                    *gm,
                )),
                GraphScope::Merge(_) => None,
            }
        } else {
            None
        };
        if retain_final && stage == last_stage {
            let range = ctx
                .annotation_range
                .as_ref()
                .and_then(|ranges| {
                    ranges
                        .iter()
                        .position(|range| {
                            matches!(&cp.o, Pos::Slot(slot)
                    if working.vars().get(*slot).is_some_and(|variable| range.matches(variable)))
                        })
                        .map(|selected| (ranges, selected))
                })
                .map(|(ranges, selected)| {
                    crate::expr::RetainedAnnotationRange::new(ranges, selected, ctx)
                })
                .transpose()?;
            return Ok(BgpPreparation::Final(PreparedFinalBgp {
                rows,
                pattern: i,
                scope,
                window,
                plan,
                range,
                reifies_id,
                unit_driven,
                ceiling,
                metered,
            }));
        }
        let expand = |acc: &mut crate::parallel::RowSink<'_, RetainedRow<D::Id>>,
                      fuel: &mut u64,
                      row: &RetainedRow<D::Id>| {
            let input = ExpansionInput {
                pattern: cp,
                row,
                scope: &scope,
                plan,
                reifies: reifies_id,
                unit_driven,
                windowed: window.is_some(),
            };
            let mut expansion = match Expansion::new(&input, ctx) {
                Ok(expansion) => expansion,
                Err(error) => {
                    acc.fail(error);
                    return;
                }
            };
            'sources: while let Some(source) = expansion.source(&input, ctx) {
                match source {
                    ExpansionSource::Window => {
                        let candidates =
                            match window.as_ref().expect("selected window source").candidates(
                                sweep.as_ref().expect("prepared window sweep"),
                                i,
                                cp,
                                row,
                                ctx,
                            ) {
                                Ok(candidates) => candidates,
                                Err(error) => {
                                    acc.fail(error);
                                    break;
                                }
                            };
                        for quad in candidates {
                            if expansion.emit(&input, quad, ctx, acc).is_break() {
                                break 'sources;
                            }
                        }
                    }
                    ExpansionSource::Ordinary {
                        plan: Some(plan),
                        bounds: [s, p, o],
                        graph,
                    } => {
                        if let Some(range) = annotation_range {
                            let memory = crate::expr::AnnotationRangeMemory::new(ctx);
                            let mut stop = false;
                            for quad in ctx.dataset.quads_for_value_range(
                                &plan,
                                [s, p, o],
                                graph,
                                range.range(&ctx.now, &memory),
                            ) {
                                if expansion.emit(&input, quad, ctx, acc).is_break() {
                                    stop = true;
                                    break;
                                }
                            }
                            if let Some(error) = memory.take_failure() {
                                acc.fail(error);
                                break 'sources;
                            }
                            if stop {
                                break 'sources;
                            }
                            continue;
                        }
                        for quad in ctx
                            .dataset
                            .quads_for_pattern_with_plan(&plan, s, p, o, graph)
                        {
                            if expansion.emit(&input, quad, ctx, acc).is_break() {
                                break 'sources;
                            }
                        }
                    }
                    ExpansionSource::Ordinary {
                        plan: None,
                        bounds: [s, p, o],
                        graph,
                    } => {
                        for quad in ctx.dataset.quads_for_pattern(s, p, o, graph) {
                            if expansion.emit(&input, quad, ctx, acc).is_break() {
                                break 'sources;
                            }
                        }
                    }
                    ExpansionSource::Virtual(probe) => {
                        let memory = crate::expr::AnnotationRangeMemory::new(ctx);
                        statement_layer::visit_quads_range(
                            ctx.dataset,
                            probe,
                            annotation_range.map(|range| range.range(&ctx.now, &memory)),
                            |quad| expansion.emit(&input, quad, ctx, acc),
                        );
                        if let Some(error) = memory.take_failure() {
                            acc.fail(error);
                            break;
                        }
                        if acc.is_full() {
                            break;
                        }
                    }
                }
            }
            *fuel = expansion.charge().fuel;
        };
        // The bounded driver is sequential; see `parallel::bounded_chunk_map_metered` for
        // why a per-chunk ceiling would stop nothing. Every other stage — and every BGP
        // with no ceiling at all — takes the parallel driver unchanged.
        let semantic_ceiling = ceiling.filter(|_| stage == last_stage);
        // A semantic ceiling (LIMIT or the answer-cap + 1 pushdown) may stop exactly at its
        // bound: rows beyond it provably cannot affect the query. The allocation ceiling is
        // different and inclusive, so it must probe for one more *qualifying* row before it
        // can call an exactly-full bag truncated. When the semantic ceiling is tighter, it
        // wins and no cell overflow exists to discover.
        let cell_governs =
            cell_ceiling.filter(|cell| semantic_ceiling.is_none_or(|semantic| *cell < semantic));
        let (next, ledger, cell_overflowed) = if let Some(cell) = cell_governs {
            crate::parallel::cell_bounded_chunk_map_metered(
                &rows,
                metered,
                cell,
                &ctx.growth,
                expand,
            )?
        } else {
            let effective_ceiling =
                semantic_ceiling.or_else(|| stop_observable.then_some(usize::MAX));
            let (next, ledger) = match effective_ceiling {
                Some(ceiling) => crate::parallel::bounded_chunk_map_metered(
                    &rows,
                    metered,
                    ceiling,
                    &ctx.growth,
                    expand,
                )?,
                None => crate::parallel::par_chunk_map_metered(
                    ctx.sequential_operation_required(),
                    &rows,
                    metered,
                    &ctx.growth,
                    expand,
                )?,
            };
            (next, ledger, false)
        };
        rows = next;
        if cell_overflowed {
            // The sink refused (and did not store) row `cell + 1`; record precisely that
            // attempted peak. `commit_node_output` will wrap the retained prefix in the
            // ordinary leaf-origin certificate.
            let _ = ctx.observe_cells(rows.len().saturating_add(1), working.len());
            if stage != last_stage {
                // These are working rows waiting for a later triple pattern, not answers.
                // Publishing them would leave that later pattern's variables unbound and
                // certify rows the complete BGP never contains. The empty bag is the only
                // sound lower bound when an internal stage is what crossed the ceiling;
                // a final-stage cut, by contrast, is already a genuine answer prefix.
                rows.clear();
            }
        }
        // The ordered fold. Chunk workers accumulated their per-item charges with no
        // atomics and nothing shared; this walks the concatenated ledger in source-item
        // order on one thread, so the item at which the budget runs out is the same one
        // whatever the worker count, chunk geometry, or scheduling was. The certified
        // partial is the extension of the input rows strictly before that item — a
        // positional prefix of what this pattern would have produced, which is what
        // `eval` then wraps as the truncation's certificate.
        //
        // `GovernorState::should_abandon` is deliberately NOT consulted here, and not by
        // the workers either. It is a `Relaxed` read, so what it reports depends on which
        // thread asked and when — and a worker that stopped early on it would hand this
        // fold a ledger missing the very entries the crossing sits among, making the
        // reported trip point a function of scheduling. The honest consequence is stated
        // rather than papered over: the actual work of one pattern expansion can overshoot
        // the reported trip point by the remainder of that expansion. Reported work is
        // exact; the overshoot is bounded by one pattern, and the next pattern never
        // starts.
        if let Some(state) = ctx.governor_state() {
            if state.tripped().is_some() {
                if stage != last_stage {
                    rows.clear();
                }
                break;
            } else if metered {
                let crossing = if ctx.charge_ledger().is_some() {
                    state.commit_ordered_items_observed(&ledger, |units| {
                        ctx.note_fuel(crate::governor::ChargePoint::BgpCandidateQuad, units);
                    })
                } else {
                    state.commit_ordered_items(&ledger)
                };
                if let Some((_, committed, _)) = crossing {
                    rows.truncate(usize::try_from(committed).unwrap_or(usize::MAX));
                    if stage != last_stage {
                        rows.clear();
                    }
                    break;
                }
            }
        }
        if rows.is_empty() {
            break;
        }
    }

    if let Some(window) = &window {
        ctx.shape_state.work.add(0, window.comparisons())?;
    }
    program
        .project(rows, &ctx.growth)
        .map(BgpPreparation::Complete)
}

/// The retired most-constrained-first STRUCTURAL heuristic, reproduced here as
/// the baseline the cost planner must beat and as the forced order used by the
/// differential planner-correctness corpus test. Schedule greedily by the count
/// of bound positions, keep the join connected, break ties on lowest index.
///
/// This is the structural order `cost_based_order` replaced; it is intentionally
/// deterministic and never materialises a plan as triples.
#[cfg(test)]
fn structural_order<I: ViewTermId>(compiled: &[CompiledPattern<I>]) -> Vec<usize> {
    structural_order_admitted(compiled, &crate::WorkspaceCapability::resident())
        .expect("resident structural order")
        .try_into_resident()
        .expect("resident structural order ownership")
}

fn structural_order_admitted<I: ViewTermId>(
    compiled: &[CompiledPattern<I>],
    workspace: &crate::WorkspaceCapability,
) -> Result<AdmittedVec<usize>, EvalError> {
    let n = compiled.len();
    let columns = cost_columns(compiled, workspace)?;
    let mut bound = cost_bound_mask(&[], columns, workspace)?;
    let mut scheduled = AdmittedVec::with_capacity(n, workspace)?;
    for _ in 0..n {
        scheduled.push_reserved(false);
    }
    let mut order = AdmittedVec::with_capacity(n, workspace)?;
    for _ in 0..n {
        let mut any_connected = false;
        for index in 0..n {
            if !scheduled[index] && pattern_connected_admitted(&compiled[index], &bound, workspace)?
            {
                any_connected = true;
                break;
            }
        }
        let mut best = None;
        let mut best_score = 0;
        for index in 0..n {
            if scheduled[index]
                || (any_connected
                    && !pattern_connected_admitted(&compiled[index], &bound, workspace)?)
            {
                continue;
            }
            let pattern = &compiled[index];
            let mut score = 0;
            for position in [&pattern.s, &pattern.p, &pattern.o] {
                if !visit_slots_admitted(position, workspace, &mut |column| Ok(!bound[column]))? {
                    score += 1;
                }
            }
            if best.is_none() || score > best_score {
                best = Some(index);
                best_score = score;
            }
        }
        let chosen = best.expect("an unscheduled pattern always remains");
        scheduled.as_mut_slice()[chosen] = true;
        mark_bound_admitted(&compiled[chosen], bound.as_mut_slice(), workspace)?;
        order.push_reserved(chosen);
    }
    Ok(order)
}

/// The BGP-size ceiling for exhaustive join-order search. At or below this many
/// patterns the planner runs a left-deep Selinger DP over all `2^n` subsets
/// (`n ≤ 8 ⇒ ≤ 256` states — trivial); above it, a greedy minimum-cardinality walk.
/// Both minimize estimated access work; default work is unchanged cardinality.
const COST_DP_MAX_PATTERNS: usize = 8;

/// Return the join order for `compiled`, served from the engine's dataset-aware cache
/// when one is present, planning + inserting on a miss. Without a cache (a directly
/// built [`EvalCtx`], e.g. a unit test) every BGP is planned afresh — identical result,
/// just not memoised. The cache key is `(dataset stats fingerprint, BGP shape key)`; on
/// a hit the cached order's length is asserted against `compiled` so a (vanishingly
/// unlikely) shape-key collision re-plans rather than indexing out of bounds.
fn plan_or_cached_order<D: DatasetView>(
    estimates: Estimates,
    compiled: &[CompiledPattern<D::Id>],
    dataset: &D,
    scope: &GraphScope<D::Id>,
    initial: &[bool],
    cache: Option<crate::plan_cache::OrderCacheRef<'_>>,
    workspace: &crate::WorkspaceCapability,
) -> Result<BgpOrder, EvalError> {
    if compiled.len() <= 1 {
        return Ok(BgpOrder::Static(if compiled.is_empty() {
            &[]
        } else {
            &[0]
        }));
    }
    let Some(cache) = cache else {
        return BgpOrder::from_admitted(
            cost_based_order_from_admitted(
                estimates, compiled, dataset, scope, initial, workspace,
            )?,
            workspace,
        );
    };
    let snapshot = dataset.stats_fingerprint();
    let snapshot = dataset.statistics().map_or(snapshot, |statistics| {
        purrdf_hash::fixed::hash_one(&(snapshot, statistics.source(), statistics.fingerprint()))
    });
    let key = (
        match estimates {
            Estimates::Exact => snapshot,
            // A ranked order is never replayed under a ceiling.
            Estimates::Ranking => purrdf_hash::fixed::hash_one(&(snapshot, true)),
        },
        bgp_shape_key_seeded_admitted(compiled, scope, initial, workspace)?,
    );
    use crate::plan_cache::OrderCacheRef;
    let cached = match cache {
        OrderCacheRef::Legacy(cache) => cache
            .read()
            .expect("order cache lock poisoned")
            .get(&key)
            .cloned()
            .map(BgpOrder::Caller),
        OrderCacheRef::Bounded(cache) => cache
            .lock()
            .expect("order cache lock poisoned")
            .get(&crate::plan_cache::OrderKey::Order(key))
            .map(|cached| cached.order),
    };
    if let Some(order) = cached
        && order.len() == compiled.len()
    {
        return Ok(order);
    }
    let order = BgpOrder::from_admitted(
        cost_based_order_from_admitted(estimates, compiled, dataset, scope, initial, workspace)?,
        workspace,
    )?;
    match cache {
        OrderCacheRef::Legacy(cache) if !workspace.is_bounded() => {
            // The caller's legacy cache owns resident Arc arrays. Native admitted
            // orders are retained only by the ownership-carrying engine cache.
            cache
                .write()
                .expect("order cache lock poisoned")
                .insert(key, Arc::from(order.as_ref()));
        }
        OrderCacheRef::Legacy(_) => {}
        OrderCacheRef::Bounded(cache) => {
            let bytes = std::alloc::Layout::array::<usize>(order.len())
                .map_err(|_| EvalError::WorkspaceBoundOverflow)?
                .size()
                .checked_add(size_of::<crate::plan_cache::CachedBgp>())
                .and_then(|bytes| bytes.checked_add(3 * size_of::<crate::plan_cache::OrderKey>()))
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            cache
                .lock()
                .expect("order cache lock poisoned")
                .insert_admitted(
                    crate::plan_cache::OrderKey::Order(key),
                    crate::plan_cache::CachedBgp {
                        order: order.clone(),
                        forecast: None,
                    },
                    bytes,
                    workspace,
                )?;
        }
    }
    Ok(order)
}

/// A deterministic hash of a BGP's *shape* — its pattern count, every position's
/// structure (slot column / bound id / nested quoted-triple), and the graph scope — for
/// the order cache key. Encodes `compiled.len()` and the full positional structure so two
/// structurally distinct BGPs cannot collide to one cached order, and folds in the scope
/// because a pattern's cardinality (hence its best order) is scope-dependent.
fn bgp_shape_key_seeded_admitted<I: ViewTermId>(
    compiled: &[CompiledPattern<I>],
    scope: &GraphScope<I>,
    initial: &[bool],
    workspace: &crate::WorkspaceCapability,
) -> Result<u64, EvalError> {
    use std::hash::{Hash, Hasher};
    let mut hash = purrdf_hash::fixed::FixedHasher::default();
    bgp_shape_key_admitted(compiled, scope, workspace)?.hash(&mut hash);
    initial.hash(&mut hash);
    Ok(hash.finish())
}

fn bgp_shape_key_admitted<I: ViewTermId>(
    compiled: &[CompiledPattern<I>],
    scope: &GraphScope<I>,
    workspace: &crate::WorkspaceCapability,
) -> Result<u64, EvalError> {
    use std::hash::{Hash, Hasher};
    let mut h = purrdf_hash::fixed::FixedHasher::default();
    compiled.len().hash(&mut h);
    for cp in compiled {
        hash_pos_admitted(&cp.s, &mut h, workspace)?;
        hash_pos_admitted(&cp.p, &mut h, workspace)?;
        hash_pos_admitted(&cp.o, &mut h, workspace)?;
    }
    match scope {
        GraphScope::One(gm) => {
            0u8.hash(&mut h);
            match gm {
                GraphMatch::Any => 0u8.hash(&mut h),
                GraphMatch::Default => 1u8.hash(&mut h),
                GraphMatch::Named(id) => {
                    2u8.hash(&mut h);
                    id.encode().hash(&mut h);
                }
            }
        }
        GraphScope::Merge(gs) => {
            1u8.hash(&mut h);
            gs.len().hash(&mut h);
            for g in gs {
                g.encode().hash(&mut h);
            }
        }
    }
    Ok(h.finish())
}

/// Hash one compiled position structurally (tag + payload), descending into nested
/// quoted triples — a helper for [`bgp_shape_key`].
///
/// The hasher is fed in pre-order over a work list: a nested triple's tag, then the
/// whole of its subject, then its predicate, then its object — the sequence a
/// recursive descent writes — so a position nested to any depth hashes on constant
/// machine stack to the same value.
#[cfg(test)]
fn hash_pos<I: ViewTermId, H: std::hash::Hasher>(pos: &Pos<I>, h: &mut H) {
    hash_pos_admitted(pos, h, &crate::WorkspaceCapability::resident())
        .expect("resident shape hash");
}

fn hash_pos_admitted<I: ViewTermId, H: std::hash::Hasher>(
    pos: &Pos<I>,
    h: &mut H,
    workspace: &crate::WorkspaceCapability,
) -> Result<(), EvalError> {
    use std::hash::Hash;
    let mut storage = crate::workspace::LexicalFrame::new(workspace);
    let mut pending = purrdf_lex::walk::WorkList::<&Pos<I>, 8>::new();
    let mut memory = purrdf_lex::allocation::Memory::new(&mut storage);
    pending
        .try_push_admitted(pos, &mut memory)
        .map_err(|error| {
            memory
                .admission_mut()
                .storage_error(error, "BGP shape hash")
        })?;
    while let Some(pos) = pending.pop() {
        match pos {
            Pos::Slot(c) => {
                0u8.hash(h);
                c.hash(h);
            }
            Pos::Bound(id) => {
                1u8.hash(h);
                // Hash the id via its join-key encoding: for `TermId` this is the 0-based
                // index as `u64` (byte-identical to the historical `id.index().hash(h)` on
                // a 64-bit target), and it is available for any `ViewTermId` id width.
                // Only a join-order-cache discriminator (a collision is at worst a
                // suboptimal order, never a wrong result), so the exact bytes need only be
                // deterministic.
                id.encode().hash(h);
            }
            Pos::Triple(t) => {
                2u8.hash(h);
                for child in [&t.o, &t.p, &t.s] {
                    pending
                        .try_push_admitted(child, &mut memory)
                        .map_err(|error| {
                            memory
                                .admission_mut()
                                .storage_error(error, "BGP shape hash")
                        })?;
                }
            }
        }
    }
    pending.release_admitted(&mut memory).map_err(|error| {
        memory
            .admission_mut()
            .storage_error(error, "BGP shape hash")
    })?;
    Ok(())
}

/// Order compiled BGP patterns cheapest-first through the existing native planner.
/// Host-measured access work ranks reads beside their output cardinalities; the
/// default work surrogate preserves the original intermediate-cardinality objective.
///
/// Cardinality advances the prefix through the original uniform-independence
/// model. The next read's host work scales by the same running cardinality and
/// join-domain divisor; accumulated read work ranks the order. When host work is
/// the default cardinality, the estimate uses the same `Binary64` operations.
/// The connectivity rule is preserved — a pattern is only scheduled once it shares a
/// bound variable with the prefix (no accidental Cartesian product) unless no
/// connected pattern remains.
///
/// Evaluation order is COMPUTED here, never asserted or materialised as triples
/// (Principle 12). The reorder is a permutation of a commutative join (`Pos::Slot` is
/// an absolute column index), so it preserves the result *multiset* exactly — a worse
/// order is only slower, never wrong. It does not preserve the observable row
/// *sequence* of a `SELECT` without `ORDER BY`, which is spec-permitted (SPARQL §11
/// leaves solution order unspecified absent `ORDER BY`), so any golden over an
/// un-`ORDER BY`-ed query must be order-tolerant. Determinism: statistics callbacks are
/// pure, the cost arithmetic is order-stable `f64`, each operation correctly rounded on
/// every target (`purrdf_xsd::ieee`), compared via `total_cmp`, and
/// ties break on the lexicographically smallest order (lowest original index first) —
/// identical run to run, no hash-iteration leak.
///
/// Returns a permutation of `0..compiled.len()`.
#[cfg(test)]
fn cost_based_order<D: DatasetView>(
    compiled: &[CompiledPattern<D::Id>],
    dataset: &D,
    scope: &GraphScope<D::Id>,
) -> Vec<usize> {
    cost_based_order_from(compiled, dataset, scope, &[])
}

#[cfg(test)]
fn cost_based_order_from<D: DatasetView>(
    compiled: &[CompiledPattern<D::Id>],
    dataset: &D,
    scope: &GraphScope<D::Id>,
    initial: &[bool],
) -> Vec<usize> {
    cost_based_order_from_admitted(
        Estimates::Exact,
        compiled,
        dataset,
        scope,
        initial,
        &crate::WorkspaceCapability::resident(),
    )
    .expect("resident cost order")
    .try_into_resident()
    .expect("resident cost order ownership")
}

fn cost_based_order_from_admitted<D: DatasetView>(
    estimates: Estimates,
    compiled: &[CompiledPattern<D::Id>],
    dataset: &D,
    scope: &GraphScope<D::Id>,
    initial: &[bool],
    workspace: &crate::WorkspaceCapability,
) -> Result<AdmittedVec<usize>, EvalError> {
    cost_based_order_captured(
        estimates, compiled, dataset, scope, initial, None, workspace,
    )
}

fn cost_based_order_captured<D: DatasetView>(
    estimates: Estimates,
    compiled: &[CompiledPattern<D::Id>],
    dataset: &D,
    scope: &GraphScope<D::Id>,
    initial: &[bool],
    inputs: Option<&forecast::PhysicalInputs<D::Id>>,
    workspace: &crate::WorkspaceCapability,
) -> Result<AdmittedVec<usize>, EvalError> {
    let n = compiled.len();
    if n <= 1 {
        let mut order = AdmittedVec::with_capacity(n, workspace)?;
        for index in 0..n {
            order.push_reserved(index);
        }
        return Ok(order);
    }
    let base = cost_base_captured(estimates, compiled, dataset, scope, inputs, workspace)?;
    let domains = pattern_domains(
        compiled,
        dataset,
        scope,
        base.iter().map(|cost| cost.rows),
        workspace,
    )?;
    let terms = dataset.join_domain_size().max(1) as f64;
    let columns = cost_columns(compiled, workspace)?;
    if n <= COST_DP_MAX_PATTERNS {
        cost_order_dp_costs_from(
            compiled,
            &base,
            domains.as_deref(),
            terms,
            columns,
            initial,
            workspace,
        )
    } else {
        cost_order_greedy_costs_from(
            compiled,
            &base,
            domains.as_deref(),
            terms,
            columns,
            initial,
            workspace,
        )
    }
}

fn cardinality_base<D: DatasetView>(
    estimates: Estimates,
    compiled: &[CompiledPattern<D::Id>],
    dataset: &D,
    scope: &GraphScope<D::Id>,
    workspace: &crate::WorkspaceCapability,
) -> Result<AdmittedVec<f64>, EvalError> {
    let mut base = AdmittedVec::with_capacity(compiled.len(), workspace)?;
    for pattern in compiled {
        base.push_reserved(base_cardinality(estimates, dataset, pattern, scope) as f64);
    }
    Ok(base)
}

fn cost_columns<I: ViewTermId>(
    compiled: &[CompiledPattern<I>],
    workspace: &crate::WorkspaceCapability,
) -> Result<usize, EvalError> {
    let mut columns = 0_usize;
    for pattern in compiled {
        for position in [&pattern.s, &pattern.p, &pattern.o] {
            for_each_slot_admitted(position, workspace, &mut |column| {
                columns = columns.max(
                    column
                        .checked_add(1)
                        .ok_or(EvalError::WorkspaceBoundOverflow)?,
                );
                Ok(())
            })?;
        }
    }
    Ok(columns)
}

fn cost_bound_mask(
    initial: &[bool],
    columns: usize,
    workspace: &crate::WorkspaceCapability,
) -> Result<AdmittedVec<bool>, EvalError> {
    let mut bound = AdmittedVec::with_capacity(columns, workspace)?;
    for _ in 0..columns {
        bound.push_reserved(false);
    }
    reset_cost_bound_mask(bound.as_mut_slice(), initial);
    Ok(bound)
}

fn reset_cost_bound_mask(bound: &mut [bool], initial: &[bool]) {
    for (column, value) in bound.iter_mut().enumerate() {
        *value = initial.get(column).copied().unwrap_or(false);
    }
}

type PatternDomains = [Option<purrdf_core::StatisticCount>; 3];

fn predicate_domains<D: DatasetView>(
    dataset: &D,
    pattern: &CompiledPattern<D::Id>,
    scope: &GraphScope<D::Id>,
) -> PatternDomains {
    use purrdf_core::{StatisticCount, StatisticsAccuracy, StatisticsStream};
    let (Some(predicate), GraphScope::One(graph), Some(statistics)) =
        (constant_of(&pattern.p), scope, dataset.statistics())
    else {
        return [None; 3];
    };
    let zero = Some(StatisticCount {
        value: 0,
        accuracy: StatisticsAccuracy::Exact,
    });
    let mut domains = [zero, None, zero];
    let mut contributing = 0;
    for stream in [
        StatisticsStream::Asserted,
        StatisticsStream::Reifiers,
        StatisticsStream::Annotations,
    ] {
        let Some(counts) = statistics.predicate(predicate, *graph, stream) else {
            return [None; 3];
        };
        if counts.rows.value == 0 {
            continue;
        }
        contributing += 1;
        for (position, count) in [(0, counts.subjects), (2, counts.objects)] {
            domains[position] = domains[position].zip(count).and_then(|(previous, next)| {
                Some(StatisticCount {
                    value: previous.value.checked_add(next.value)?,
                    accuracy: if previous.accuracy == StatisticsAccuracy::UpperBound
                        || next.accuracy == StatisticsAccuracy::UpperBound
                    {
                        StatisticsAccuracy::UpperBound
                    } else {
                        StatisticsAccuracy::Exact
                    },
                })
            });
        }
    }
    for (position, term) in [(0, &pattern.s), (2, &pattern.o)] {
        if !matches!(term, Pos::Slot(_)) {
            domains[position] = None;
        }
        if contributing > 1
            && let Some(count) = &mut domains[position]
        {
            // Stream identity domains can overlap. The sum is an upper bound,
            // never an exact union or an output/allocation certificate.
            count.accuracy = StatisticsAccuracy::UpperBound;
        }
    }
    domains
}

fn pattern_domains<D: DatasetView>(
    compiled: &[CompiledPattern<D::Id>],
    dataset: &D,
    scope: &GraphScope<D::Id>,
    rows: impl Iterator<Item = f64>,
    workspace: &crate::WorkspaceCapability,
) -> Result<Option<AdmittedVec<PatternDomains>>, EvalError> {
    if dataset.statistics().is_none() {
        return Ok(None);
    }
    let mut output: Option<AdmittedVec<PatternDomains>> = None;
    for (index, (pattern, rows)) in compiled.iter().zip(rows).enumerate() {
        let domains = if rows == 0.0 {
            [None; 3]
        } else {
            predicate_domains(dataset, pattern, scope)
        };
        if output.is_none() && domains.iter().any(Option::is_some) {
            let mut values = AdmittedVec::with_capacity(compiled.len(), workspace)?;
            for _ in 0..index {
                values.push_reserved([None; 3]);
            }
            output = Some(values);
        }
        if let Some(values) = &mut output {
            values.push_reserved(domains);
        }
    }
    Ok(output)
}

fn cost_domain_mask(
    bound: &[bool],
    t: f64,
    workspace: &crate::WorkspaceCapability,
) -> Result<AdmittedVec<f64>, EvalError> {
    let mut domains = AdmittedVec::with_capacity(bound.len(), workspace)?;
    for _ in bound {
        domains.push_reserved(f64::INFINITY);
    }
    reset_cost_domains(domains.as_mut_slice(), bound, t);
    Ok(domains)
}

fn reset_cost_domains(domains: &mut [f64], bound: &[bool], t: f64) {
    for (domain, &bound) in domains.iter_mut().zip(bound) {
        *domain = if bound { t } else { f64::INFINITY };
    }
}

fn axis_domains(known: Option<&PatternDomains>, rows: f64, fallback: f64) -> [f64; 3] {
    std::array::from_fn(|axis| {
        known
            .and_then(|values| values[axis])
            .map_or(fallback, |value| (value.value as f64).min(rows).max(1.0))
    })
}

fn join_divisor<I: ViewTermId>(
    ops: Binary64<'_>,
    pattern: &CompiledPattern<I>,
    bound: &[bool],
    previous: Option<&[f64]>,
    current: [f64; 3],
    t: f64,
    workspace: &crate::WorkspaceCapability,
) -> Result<f64, EvalError> {
    let Some(previous) = previous else {
        return Ok(power(
            ops,
            t,
            join_positions_admitted(pattern, bound, workspace)?,
        ));
    };
    let mut divisor = 1.0;
    for (axis, position) in [&pattern.s, &pattern.p, &pattern.o].into_iter().enumerate() {
        let mut domain = 0.0_f64;
        for_each_slot_admitted(position, workspace, &mut |column| {
            if bound[column] {
                domain = domain.max(previous[column]);
            }
            Ok(())
        })?;
        if domain > 0.0 {
            divisor = ops.mul(divisor, domain.max(current[axis]));
        }
    }
    Ok(divisor)
}

fn extend_cost_domains<I: ViewTermId>(
    pattern: &CompiledPattern<I>,
    domains: &mut [f64],
    current: [f64; 3],
    workspace: &crate::WorkspaceCapability,
) -> Result<(), EvalError> {
    for (axis, position) in [&pattern.s, &pattern.p, &pattern.o].into_iter().enumerate() {
        for_each_slot_admitted(position, workspace, &mut |column| {
            domains[column] = domains[column].min(current[axis]);
            Ok(())
        })?;
    }
    Ok(())
}

/// Output cardinality advances the prefix; host access work ranks the read.
#[derive(Clone, Copy)]
struct PatternCost {
    rows: f64,
    work: f64,
    cardinality_only: bool,
}

#[cfg(test)]
fn cost_base<D: DatasetView>(
    compiled: &[CompiledPattern<D::Id>],
    dataset: &D,
    scope: &GraphScope<D::Id>,
    workspace: &crate::WorkspaceCapability,
) -> Result<AdmittedVec<PatternCost>, EvalError> {
    cost_base_captured(Estimates::Exact, compiled, dataset, scope, None, workspace)
}

fn cost_base_captured<D: DatasetView>(
    estimates: Estimates,
    compiled: &[CompiledPattern<D::Id>],
    dataset: &D,
    scope: &GraphScope<D::Id>,
    inputs: Option<&forecast::PhysicalInputs<D::Id>>,
    workspace: &crate::WorkspaceCapability,
) -> Result<AdmittedVec<PatternCost>, EvalError> {
    let mut base = AdmittedVec::with_capacity(compiled.len(), workspace)?;
    for (index, pattern) in compiled.iter().enumerate() {
        let s = constant_of(&pattern.s);
        let p = constant_of(&pattern.p);
        let o = constant_of(&pattern.o);
        let mut rows = 0_u64;
        let mut work = 0_u128;
        let mut cardinality_only = true;
        let inputs = inputs.map(|inputs| inputs[index].as_slice());
        let mut graph_index = 0;
        visit_access_costs_captured(
            estimates,
            pattern,
            dataset,
            scope,
            inputs,
            &mut |probe, cost, statistic| {
                let input = inputs.map(|inputs| inputs[graph_index]);
                graph_index += 1;
                cardinality_only &= cost.cardinality_fallback().is_some();
                let cardinality = statistic.map_or_else(
                    || {
                        cost.cardinality_fallback().unwrap_or_else(|| {
                            input.map_or_else(
                                || estimates.rows(dataset, s, p, o, probe.g),
                                |input| input.cardinality,
                            )
                        })
                    },
                    |count| count.value,
                );
                // Match the conservative saturation used by base_cardinality over
                // merged graph scopes. Host work is a separate statistic: every
                // physically representable graph slice on 32/64-bit targets has
                // a sum of u64 work estimates below u128::MAX.
                rows = rows.saturating_add(cardinality);
                work = work
                    .checked_add(u128::from(cost.work()))
                    .expect("physically representable graph work sum fits u128");
            },
        );
        // Star estimates affect join order alone. Keep the independent
        // bounds for workspace admission and all physical scan decisions.
        if cardinality_only
            && let (GraphScope::One(graph), Pos::Slot(subject), Some(predicate)) =
                (scope, &pattern.s, p)
        {
            let peers = compiled.iter().filter_map(|peer| match &peer.s {
                Pos::Slot(column) if column == subject => constant_of(&peer.p),
                _ => None,
            });
            if let Some(estimate) = dataset.star_estimate(*graph, predicate, o, peers) {
                rows = estimate;
            }
        }
        base.push_reserved(PatternCost {
            rows: rows as f64,
            cardinality_only,
            work: if cardinality_only {
                rows as f64
            } else {
                statistic_f64(work)
            },
        });
    }
    Ok(base)
}

fn visit_access_costs<D: DatasetView>(
    estimates: Estimates,
    pattern: &CompiledPattern<D::Id>,
    dataset: &D,
    scope: &GraphScope<D::Id>,
    visit: &mut dyn FnMut(
        purrdf_core::ProbePattern<D::Id>,
        purrdf_core::AccessCost,
        Option<purrdf_core::StatisticCount>,
    ),
) {
    visit_access_costs_captured(estimates, pattern, dataset, scope, None, visit);
}

fn visit_access_costs_captured<D: DatasetView>(
    estimates: Estimates,
    pattern: &CompiledPattern<D::Id>,
    dataset: &D,
    scope: &GraphScope<D::Id>,
    inputs: Option<&[forecast::PhysicalInput<D::Id>]>,
    visit: &mut dyn FnMut(
        purrdf_core::ProbePattern<D::Id>,
        purrdf_core::AccessCost,
        Option<purrdf_core::StatisticCount>,
    ),
) {
    let s = constant_of(&pattern.s);
    let p = constant_of(&pattern.p);
    let o = constant_of(&pattern.o);
    let mut graph_index = 0;
    let mut graph = |g| {
        let probe = purrdf_core::ProbePattern { s, p, o, g };
        let input = inputs.map(|inputs| inputs[graph_index]);
        graph_index += 1;
        debug_assert!(input.is_none_or(|input| input.graph == g));
        let cost = input.map_or_else(
            || {
                let plan = dataset.probe_plan(s.is_some(), p.is_some(), o.is_some(), g);
                estimates.cost(dataset, probe, &plan)
            },
            |input| input.cost,
        );
        let statistic =
            provider_cardinality_captured(estimates, dataset, pattern, probe, input.as_ref());
        if cost.cardinality_fallback().is_some()
            && let Some(count) = statistic
        {
            visit(
                probe,
                purrdf_core::AccessCost::from_cardinality(count.value),
                statistic,
            );
            return;
        }
        let statements = input
            .map_or_else(
                || {
                    dataset.statement_cardinality_estimate(
                        probe,
                        components_of(&pattern.o, constant_of),
                    )
                },
                |input| input.statements,
            )
            .unwrap_or(0);
        if statements == 0 {
            visit(probe, cost, statistic);
        } else {
            let ordinary = cost.cardinality_fallback().unwrap_or_else(|| {
                input.map_or_else(
                    || estimates.rows(dataset, s, p, o, g),
                    |input| input.cardinality,
                )
            });
            // Statement summaries provide row counts, not a conversion into a
            // host's physical work unit. Use the explicit cardinality fallback
            // for this complete probe instead of inventing a statement page fee.
            visit(
                probe,
                purrdf_core::AccessCost::from_cardinality(ordinary.saturating_add(statements)),
                statistic,
            );
        }
    };
    match scope {
        GraphScope::One(g) => graph(*g),
        GraphScope::Merge(graphs) => {
            for &g in graphs {
                graph(GraphMatch::Named(g));
            }
        }
    }
}

pub(crate) fn visit_shape_cost<D: DatasetView + Sync>(
    pattern: &TriplePattern,
    ctx: &EvalCtx<'_, D>,
    visit: &mut dyn FnMut(purrdf_core::AccessCost),
) -> Result<(), EvalError> {
    let working = collect_slots_admitted(std::slice::from_ref(pattern), None, &ctx.growth)?;
    let pattern =
        compile_pattern_admitted(pattern, &working, ctx.dataset, &ctx.growth, &|value| {
            ctx.term_id_by_value(value)
        })?;
    match pattern {
        Some(pattern) => visit_access_costs(
            ctx.estimates(),
            &pattern,
            ctx.dataset,
            &ctx.active_dataset.scope_for(ctx.active_graph),
            &mut |_, cost, _| visit(cost),
        ),
        None => visit(purrdf_core::AccessCost::from_cardinality(0)),
    }
    Ok(())
}

fn statistic_f64(value: u128) -> f64 {
    u64::try_from(value).map_or(value as f64, |value| value as f64)
}

fn step_cost(ops: Binary64<'_>, running: f64, base: PatternCost, divisor: f64) -> (f64, f64) {
    let rows = step_size_by_divisor(ops, running, base.rows, divisor);
    let work = if base.cardinality_only {
        rows
    } else {
        step_size_by_divisor(ops, running, base.work, divisor)
    };
    (rows, work)
}

#[cfg(test)]
fn cardinality_cost_base(base: &[f64]) -> Vec<PatternCost> {
    base.iter()
        .map(|&rows| PatternCost {
            rows,
            work: rows,
            cardinality_only: true,
        })
        .collect()
}

/// The constants-only cardinality of a compiled pattern under `scope`: pass each
/// ground position through, leave slots and quoted-triple positions free. A
/// quoted-triple position is treated as unconstrained — a conservative over-estimate,
/// safe by the multiset invariant. For a FROM/USING merge, sum the per-graph estimates.
fn base_cardinality<D: DatasetView>(
    estimates: Estimates,
    dataset: &D,
    cp: &CompiledPattern<D::Id>,
    scope: &GraphScope<D::Id>,
) -> u64 {
    base_cardinality_captured(estimates, dataset, cp, scope, None)
}

fn base_cardinality_captured<D: DatasetView>(
    estimates: Estimates,
    dataset: &D,
    cp: &CompiledPattern<D::Id>,
    scope: &GraphScope<D::Id>,
    inputs: Option<&[forecast::PhysicalInput<D::Id>]>,
) -> u64 {
    let s = constant_of(&cp.s);
    let p = constant_of(&cp.p);
    let o = constant_of(&cp.o);
    let mut graph_index = 0;
    let mut cardinality = |g| {
        let probe = purrdf_core::ProbePattern { s, p, o, g };
        let input = inputs.map(|inputs| &inputs[graph_index]);
        graph_index += 1;
        debug_assert!(input.is_none_or(|input| input.graph == g));
        if let Some(count) = provider_cardinality_captured(estimates, dataset, cp, probe, input) {
            return count.value;
        }
        input
            .map_or_else(
                || estimates.rows(dataset, s, p, o, g),
                |input| input.cardinality,
            )
            .saturating_add(
                input
                    .map_or_else(
                        || {
                            dataset.statement_cardinality_estimate(
                                probe,
                                components_of(&cp.o, constant_of),
                            )
                        },
                        |input| input.statements,
                    )
                    .unwrap_or(0),
            )
    };
    match scope {
        GraphScope::One(gm) => cardinality(*gm),
        GraphScope::Merge(gs) => gs
            .iter()
            .map(|&g| cardinality(GraphMatch::Named(g)))
            .fold(0, u64::saturating_add),
    }
}

/// Structural statistics preserve native component-range estimates and include
/// all three RDF streams on backends without those physical ranges.
fn provider_cardinality<D: DatasetView>(
    estimates: Estimates,
    dataset: &D,
    pattern: &CompiledPattern<D::Id>,
    probe: purrdf_core::ProbePattern<D::Id>,
) -> Option<purrdf_core::StatisticCount> {
    provider_cardinality_captured(estimates, dataset, pattern, probe, None)
}

fn provider_cardinality_captured<D: DatasetView>(
    estimates: Estimates,
    dataset: &D,
    pattern: &CompiledPattern<D::Id>,
    probe: purrdf_core::ProbePattern<D::Id>,
    input: Option<&forecast::PhysicalInput<D::Id>>,
) -> Option<purrdf_core::StatisticCount> {
    let statistics = dataset.statistics()?;
    if matches!(pattern.o, Pos::Triple(_)) {
        let components = components_of(&pattern.o, constant_of);
        let mut count = statistics.structural_pattern(probe, components)?;
        if dataset.statement_indexes().reifier_components {
            let ordinary = input.map_or_else(
                || estimates.rows(dataset, probe.s, probe.p, probe.o, probe.g),
                |input| input.cardinality,
            );
            // A source can index reifiers without a combined statement estimate.
            if let Some(statements) = input.map_or_else(
                || dataset.statement_cardinality_estimate(probe, components),
                |input| input.statements,
            ) {
                count.value = count.value.min(ordinary.saturating_add(statements));
            }
        }
        return Some(count);
    }
    let mut count = statistics.pattern(probe)?;
    if count.accuracy == purrdf_core::StatisticsAccuracy::UpperBound
        && dataset.statement_indexes() == purrdf_core::StatementIndexSupport::INDEXED
    {
        let ordinary = input.map_or_else(
            || estimates.rows(dataset, probe.s, probe.p, probe.o, probe.g),
            |input| input.cardinality,
        );
        if let Some(statements) = input.map_or_else(
            || dataset.statement_cardinality_estimate(probe, [None; 3]),
            |input| input.statements,
        ) {
            count.value = count.value.min(ordinary.saturating_add(statements));
        }
    }
    Some(count)
}

/// The ground id of a position, or `None` for a slot or (conservatively) a nested
/// quoted-triple position.
fn constant_of<I: ViewTermId>(pos: &Pos<I>) -> Option<I> {
    match pos {
        Pos::Bound(id) => Some(*id),
        Pos::Slot(_) | Pos::Triple(_) => None,
    }
}

fn components_of<I: ViewTermId>(
    position: &Pos<I>,
    resolve: impl Fn(&Pos<I>) -> Option<I>,
) -> [Option<I>; 3] {
    match position {
        Pos::Triple(triple) => [resolve(&triple.s), resolve(&triple.p), resolve(&triple.o)],
        Pos::Bound(_) | Pos::Slot(_) => [None; 3],
    }
}

/// How many of a pattern's three top-level positions are already bound by an
/// earlier-scheduled pattern — each is an equality-join axis (selectivity ~`1/T`).
/// Ground constants are excluded: their selectivity is already folded into the
/// pattern's base cardinality.
#[cfg(test)]
fn join_positions<I: ViewTermId>(cp: &CompiledPattern<I>, bound: &[bool]) -> usize {
    join_positions_admitted(cp, bound, &crate::WorkspaceCapability::resident())
        .expect("resident join positions")
}

fn join_positions_admitted<I: ViewTermId>(
    pattern: &CompiledPattern<I>,
    bound: &[bool],
    workspace: &crate::WorkspaceCapability,
) -> Result<usize, EvalError> {
    let mut count = 0;
    for position in [&pattern.s, &pattern.p, &pattern.o] {
        count += usize::from(pos_has_bound_slot_admitted(position, bound, workspace)?);
    }
    Ok(count)
}

/// The running intermediate-size estimate after appending a pattern: scale by its
/// base size, divide by `T` for each already-bound join axis.
///
/// The `ops` implementation rounds each operation to IEEE 754 double precision.
/// This keeps the estimate, join order and refusal threshold identical across
/// targets, including the x87.
fn step_size(ops: Binary64<'_>, running: f64, base_p: f64, joins: usize, t: f64) -> f64 {
    step_size_by_divisor(ops, running, base_p, power(ops, t, joins))
}

fn step_size_by_divisor(ops: Binary64<'_>, running: f64, base: f64, divisor: f64) -> f64 {
    ops.div(ops.mul(running, base), divisor)
}

/// `base^exponent` by square-and-multiply, low bit first -- the order `f64::powi`'s
/// runtime (`__powidf2`) multiplies in -- each product correctly rounded, so the power
/// is one defined value on every target rather than whatever a target's `powi` computes.
fn power(ops: Binary64<'_>, base: f64, exponent: usize) -> f64 {
    let mut result = 1.0_f64;
    let mut base = base;
    let mut exponent = exponent;
    loop {
        if exponent & 1 != 0 {
            result = ops.mul(result, base);
        }
        exponent >>= 1;
        if exponent == 0 {
            return result;
        }
        base = ops.mul(base, base);
    }
}

/// Greedy minimum-work join order for a large BGP (`n > COST_DP_MAX_PATTERNS`):
/// repeatedly schedule the connected pattern with the smallest next-read work,
/// lowest-index on ties. Cardinality advances the prefix; connectivity is unchanged.
#[cfg(test)]
fn cost_order_greedy<I: ViewTermId>(
    compiled: &[CompiledPattern<I>],
    base: &[f64],
    t: f64,
    n_cols: usize,
) -> Vec<usize> {
    cost_order_greedy_from(compiled, base, t, n_cols, &[])
}

#[cfg(test)]
fn cost_order_greedy_from<I: ViewTermId>(
    compiled: &[CompiledPattern<I>],
    base: &[f64],
    t: f64,
    n_cols: usize,
    initial: &[bool],
) -> Vec<usize> {
    cost_order_greedy_costs_from(
        compiled,
        &cardinality_cost_base(base),
        None,
        t,
        n_cols,
        initial,
        &crate::WorkspaceCapability::resident(),
    )
    .expect("resident greedy order")
    .try_into_resident()
    .expect("resident greedy order ownership")
}

fn cost_order_greedy_costs_from<I: ViewTermId>(
    compiled: &[CompiledPattern<I>],
    base: &[PatternCost],
    known: Option<&[PatternDomains]>,
    t: f64,
    n_cols: usize,
    initial: &[bool],
    workspace: &crate::WorkspaceCapability,
) -> Result<AdmittedVec<usize>, EvalError> {
    let n = compiled.len();
    let precision = Binary64Scope::enter();
    let ops = precision.ops();
    let mut bound = cost_bound_mask(initial, n_cols, workspace)?;
    let mut domains = known
        .map(|_| cost_domain_mask(&bound, t, workspace))
        .transpose()?;
    let mut scheduled = AdmittedVec::with_capacity(n, workspace)?;
    for _ in 0..n {
        scheduled.push_reserved(false);
    }
    let mut order = AdmittedVec::with_capacity(n, workspace)?;
    let mut running = 1.0_f64;
    for _ in 0..n {
        let mut any_connected = false;
        for index in 0..n {
            if !scheduled[index] && pattern_connected_admitted(&compiled[index], &bound, workspace)?
            {
                any_connected = true;
                break;
            }
        }
        let mut best = None;
        let mut best_size = f64::INFINITY;
        let mut best_work = f64::INFINITY;
        for index in 0..n {
            if scheduled[index] {
                continue;
            }
            if any_connected && !pattern_connected_admitted(&compiled[index], &bound, workspace)? {
                continue;
            }
            let current = axis_domains(known.map(|values| &values[index]), base[index].rows, t);
            let divisor = join_divisor(
                ops,
                &compiled[index],
                &bound,
                domains.as_deref(),
                current,
                t,
                workspace,
            )?;
            let (size, work) = step_cost(ops, running, base[index], divisor);
            if best.is_none() || work < best_work {
                best = Some(index);
                best_size = size;
                best_work = work;
            }
        }
        let chosen = best.expect("an unscheduled pattern remains");
        scheduled.as_mut_slice()[chosen] = true;
        if let Some(domains) = &mut domains {
            let current = axis_domains(known.map(|values| &values[chosen]), base[chosen].rows, t);
            extend_cost_domains(
                &compiled[chosen],
                domains.as_mut_slice(),
                current,
                workspace,
            )?;
        }
        mark_bound_admitted(&compiled[chosen], bound.as_mut_slice(), workspace)?;
        running = best_size;
        order.push_reserved(chosen);
    }
    Ok(order)
}

/// One left-deep plan in the subset DP: its accumulated access work, the running
/// cardinality of its last stage, and the pattern order encoded as a
/// nibble-packed `u64`.
///
/// The order is stored as a sequence of 4-bit nibbles packed into `order_bits`, with
/// the first-scheduled pattern index occupying the most-significant occupied nibble.
/// Each nibble stores `index + 1` (1-based) so that index 0 is distinguishable from
/// the empty zero-padding in less-significant positions. Appending pattern index `i`
/// shifts left by 4 and OR-s in `i + 1`:
///
/// ```text
/// order_bits = (order_bits << 4) | (i as u64 + 1)
/// len += 1
/// ```
///
/// This struct is `Copy` — no heap allocation per DP transition. The maximum supported
/// pattern count is [`COST_DP_MAX_PATTERNS`] = 8, so indices 0–7 fit in a single nibble
/// (values 1–8), and 8 nibbles occupy exactly 32 bits of the 64-bit word — well within
/// capacity. An index ≥ 16 would overflow a nibble; this is statically prevented by the
/// `COST_DP_MAX_PATTERNS ≤ 15` invariant documented on that constant.
///
/// Tie-breaking: when two candidate plans for the same `next` mask have equal `cost`,
/// the winner is the one with the smaller `order_bits`. Because both candidates have
/// identical `len` (same number of bits set in `next`), their packed words are the same
/// width, so a simple `u64` comparison reads them left-to-right — exactly equivalent to
/// the lexicographic `Vec<usize>` comparison it replaces.
#[derive(Clone, Copy)]
struct DpPlan {
    cost: f64,
    size: f64,
    /// Nibble-packed join order: MSB nibble = first scheduled pattern (1-based index).
    order_bits: u64,
    /// Number of patterns scheduled so far (= number of occupied nibbles).
    len: u8,
}

/// Exhaustive left-deep Selinger DP for a small BGP (`n ≤ COST_DP_MAX_PATTERNS`):
/// `dp[mask]` is the minimum-cost connected plan covering exactly the patterns in
/// `mask`. Transitions append one connected pattern (or, when none is connected, any —
/// a forced cross product for a genuinely disconnected BGP). Ties break on the
/// lexicographically smallest order (lowest original index first), so the result is
/// deterministic. The `2^n` state table is a dense `Vec` indexed by the subset
/// bitmask — never a hash map, so no iteration-order nondeterminism can leak in.
///
/// The order is carried as a nibble-packed `u64` (see [`DpPlan`]): each DP transition
/// copies the `Copy` struct and shifts in one nibble — no heap allocation per step.
/// The final order is decoded MSB→LSB into a `Vec<usize>` for the caller.
#[cfg(test)]
fn cost_order_dp<I: ViewTermId>(
    compiled: &[CompiledPattern<I>],
    base: &[f64],
    t: f64,
    n_cols: usize,
) -> Vec<usize> {
    cost_order_dp_from(compiled, base, t, n_cols, &[])
}

#[cfg(test)]
fn cost_order_dp_from<I: ViewTermId>(
    compiled: &[CompiledPattern<I>],
    base: &[f64],
    t: f64,
    n_cols: usize,
    initial: &[bool],
) -> Vec<usize> {
    cost_order_dp_costs_from(
        compiled,
        &cardinality_cost_base(base),
        None,
        t,
        n_cols,
        initial,
        &crate::WorkspaceCapability::resident(),
    )
    .expect("resident subset order")
    .try_into_resident()
    .expect("resident subset order ownership")
}

fn cost_order_dp_costs_from<I: ViewTermId>(
    compiled: &[CompiledPattern<I>],
    base: &[PatternCost],
    known: Option<&[PatternDomains]>,
    t: f64,
    n_cols: usize,
    initial: &[bool],
    workspace: &crate::WorkspaceCapability,
) -> Result<AdmittedVec<usize>, EvalError> {
    let n = compiled.len();
    debug_assert!(n <= COST_DP_MAX_PATTERNS);
    const {
        assert!(COST_DP_MAX_PATTERNS <= 15);
    }
    let states = 1_usize
        .checked_shl(u32::try_from(n).map_err(|_| EvalError::WorkspaceBoundOverflow)?)
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    let full = states - 1;
    let precision = Binary64Scope::enter();
    let ops = precision.ops();
    let mut dp = AdmittedVec::<Option<DpPlan>>::with_capacity(states, workspace)?;
    for _ in 0..states {
        dp.push_reserved(None);
    }
    dp.as_mut_slice()[0] = Some(DpPlan {
        cost: 0.0,
        size: 1.0,
        order_bits: 0,
        len: 0,
    });
    let mut bound = cost_bound_mask(initial, n_cols, workspace)?;
    let mut domains = known
        .map(|_| cost_domain_mask(&bound, t, workspace))
        .transpose()?;
    for mask in 0..=full {
        let Some(plan) = dp[mask] else {
            continue;
        };
        reset_cost_bound_mask(bound.as_mut_slice(), initial);
        if let Some(domains) = &mut domains {
            reset_cost_domains(domains.as_mut_slice(), &bound, t);
        }
        for position in 0..plan.len {
            let nibble = plan.len - 1 - position;
            let index = ((plan.order_bits >> (4 * nibble)) & 0xF) as usize - 1;
            if let Some(domains) = &mut domains {
                let current = axis_domains(known.map(|values| &values[index]), base[index].rows, t);
                extend_cost_domains(&compiled[index], domains.as_mut_slice(), current, workspace)?;
            }
            mark_bound_admitted(&compiled[index], bound.as_mut_slice(), workspace)?;
        }
        let mut any_connected = false;
        for (index, pattern) in compiled.iter().enumerate() {
            if mask & (1_usize << index) == 0
                && pattern_connected_admitted(pattern, &bound, workspace)?
            {
                any_connected = true;
                break;
            }
        }
        for index in 0..n {
            if mask & (1_usize << index) != 0 {
                continue;
            }
            if any_connected && !pattern_connected_admitted(&compiled[index], &bound, workspace)? {
                continue;
            }
            let current = axis_domains(known.map(|values| &values[index]), base[index].rows, t);
            let divisor = join_divisor(
                ops,
                &compiled[index],
                &bound,
                domains.as_deref(),
                current,
                t,
                workspace,
            )?;
            let (size, work) = step_cost(ops, plan.size, base[index], divisor);
            let cost = ops.add(plan.cost, work);
            let order_bits = (plan.order_bits << 4) | (index as u64 + 1);
            let len = plan.len + 1;
            let next = mask | (1_usize << index);
            let better = match dp[next] {
                None => true,
                Some(current) => match cost.total_cmp(&current.cost) {
                    std::cmp::Ordering::Less => true,
                    std::cmp::Ordering::Greater => false,
                    std::cmp::Ordering::Equal => order_bits < current.order_bits,
                },
            };
            if better {
                dp.as_mut_slice()[next] = Some(DpPlan {
                    cost,
                    size,
                    order_bits,
                    len,
                });
            }
        }
    }
    let best = dp[full].expect("the subset DP reaches the full set");
    let mut order = AdmittedVec::with_capacity(usize::from(best.len), workspace)?;
    for position in 0..best.len {
        let nibble = best.len - 1 - position;
        order.push_reserved(((best.order_bits >> (4 * nibble)) & 0xF) as usize - 1);
    }
    Ok(order)
}

/// Whether a pattern shares at least one already-bound variable with the bindings
/// produced so far (so joining it cannot be a Cartesian product). Descends into nested
/// quoted triples: a triple position is connected if any of its inner slots is bound.
fn pattern_connected_admitted<I: ViewTermId>(
    pattern: &CompiledPattern<I>,
    bound: &[bool],
    workspace: &crate::WorkspaceCapability,
) -> Result<bool, EvalError> {
    for position in [&pattern.s, &pattern.p, &pattern.o] {
        if pos_has_bound_slot_admitted(position, bound, workspace)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a position contains an already-bound slot anywhere, over a work list of
/// the nested positions in `(s, p, o)` order, stopping at the first bound slot.
#[cfg(test)]
fn pos_has_bound_slot<I: ViewTermId>(pos: &Pos<I>, bound: &[bool]) -> bool {
    pos_has_bound_slot_admitted(pos, bound, &crate::WorkspaceCapability::resident())
        .expect("resident bound slot")
}

fn pos_has_bound_slot_admitted<I: ViewTermId>(
    position: &Pos<I>,
    bound: &[bool],
    workspace: &crate::WorkspaceCapability,
) -> Result<bool, EvalError> {
    visit_slots_admitted(position, workspace, &mut |column| Ok(bound[column]))
}

/// Record a scheduled pattern's slot columns as now-bound (descending into nested
/// quoted triples).
#[cfg(test)]
fn mark_bound<I: ViewTermId>(cp: &CompiledPattern<I>, bound: &mut [bool]) {
    mark_bound_admitted(cp, bound, &crate::WorkspaceCapability::resident())
        .expect("resident bound mask");
}

fn mark_bound_admitted<I: ViewTermId>(
    pattern: &CompiledPattern<I>,
    bound: &mut [bool],
    workspace: &crate::WorkspaceCapability,
) -> Result<(), EvalError> {
    for position in [&pattern.s, &pattern.p, &pattern.o] {
        for_each_slot_admitted(position, workspace, &mut |column| {
            bound[column] = true;
            Ok(())
        })?;
    }
    Ok(())
}

/// Visit every slot column reachable from a position (itself, or the inner positions
/// of a nested quoted triple), in `(s, p, o)` pre-order over a work list.
#[cfg(test)]
fn for_each_slot<I: ViewTermId>(pos: &Pos<I>, f: &mut impl FnMut(usize)) {
    for_each_slot_admitted(
        pos,
        &crate::WorkspaceCapability::resident(),
        &mut |column| {
            f(column);
            Ok(())
        },
    )
    .expect("resident slot walk");
}

fn for_each_slot_admitted<I: ViewTermId>(
    position: &Pos<I>,
    workspace: &crate::WorkspaceCapability,
    visit: &mut impl FnMut(usize) -> Result<(), EvalError>,
) -> Result<(), EvalError> {
    visit_slots_admitted(position, workspace, &mut |column| {
        visit(column)?;
        Ok(false)
    })?;
    Ok(())
}

fn visit_slots_admitted<I: ViewTermId>(
    position: &Pos<I>,
    workspace: &crate::WorkspaceCapability,
    visit: &mut impl FnMut(usize) -> Result<bool, EvalError>,
) -> Result<bool, EvalError> {
    // The driving row probes each position of a flat pattern. Only a quoted
    // triple needs a traversal stack and its associated allocation frame.
    match position {
        Pos::Bound(_) => return Ok(false),
        Pos::Slot(column) => return visit(*column),
        Pos::Triple(_) => {}
    }
    let mut storage = crate::workspace::LexicalFrame::new(workspace);
    let mut pending = purrdf_lex::walk::WorkList::<&Pos<I>, 8>::new();
    let mut memory = purrdf_lex::allocation::Memory::new(&mut storage);
    pending
        .try_push_admitted(position, &mut memory)
        .map_err(|error| memory.admission_mut().storage_error(error, "BGP slot walk"))?;
    let mut stopped = false;
    while let Some(position) = pending.pop() {
        match position {
            Pos::Bound(_) => {}
            Pos::Slot(column) => {
                if visit(*column)? {
                    stopped = true;
                    break;
                }
            }
            Pos::Triple(triple) => {
                for child in [&triple.o, &triple.p, &triple.s] {
                    pending
                        .try_push_admitted(child, &mut memory)
                        .map_err(|error| {
                            memory.admission_mut().storage_error(error, "BGP slot walk")
                        })?;
                }
            }
        }
    }
    pending
        .release_admitted(&mut memory)
        .map_err(|error| memory.admission_mut().storage_error(error, "BGP slot walk"))?;
    Ok(stopped)
}

/// The slot variables a triple pattern introduces, in `(s, p, o)` order — descending
/// into any nested quoted-triple position so its inner variables become columns too. A
/// ground position yields nothing; a blank node yields a synthetic slot variable.
///
/// Inline for a pattern of up to four slots, which every pattern without a quoted
/// triple is.
#[cfg(test)]
pub(crate) fn slot_keys(pattern: &TriplePattern) -> purrdf_core::SmallVec<[Variable; 4]> {
    let mut keys = purrdf_core::SmallVec::new();
    collect_triple_slot_keys(pattern, &mut keys);
    keys
}

/// Append a triple pattern's slot variables, through nested quoted triples, in
/// `(s, p, o)` order.
#[cfg(test)]
fn collect_triple_slot_keys(pattern: &TriplePattern, keys: &mut impl Extend<Variable>) {
    visit_triple_slots(pattern, |key| {
        keys.extend([match key {
            SlotKey::Variable(variable) => variable.clone(),
            SlotKey::Blank(label) => blank_var(label),
        }]);
    });
}

/// One borrowed slot identity. Only an owning consumer spells a blank label as
/// its synthetic variable; an eligibility check never needs that allocation.
pub(crate) enum SlotKey<'a> {
    Variable(&'a Variable),
    Blank(&'a str),
}

/// Read every slot without cloning variables or constructing blank identities.
/// The same iterative walk supplies the indexed kernel's owning slot census.
#[cfg(test)]
pub(crate) fn visit_triple_slots<'a>(
    pattern: &'a TriplePattern,
    mut visit: impl FnMut(SlotKey<'a>),
) {
    visit_triple_slots_admitted(pattern, &crate::WorkspaceCapability::resident(), |slot| {
        visit(slot);
        Ok(())
    })
    .expect("resident triple slot walk");
}

pub(crate) fn visit_triple_slots_admitted<'a>(
    pattern: &'a TriplePattern,
    workspace: &crate::WorkspaceCapability,
    mut visit: impl FnMut(SlotKey<'a>) -> Result<(), EvalError>,
) -> Result<(), EvalError> {
    let mut storage = crate::workspace::LexicalFrame::new(workspace);
    let mut pending = purrdf_lex::walk::WorkList::<SlotPosition<'a>, 8>::new();
    let mut memory = purrdf_lex::allocation::Memory::new(&mut storage);
    for position in [
        SlotPosition::Term(&pattern.object),
        SlotPosition::Predicate(&pattern.predicate),
        SlotPosition::Term(&pattern.subject),
    ] {
        pending
            .try_push_admitted(position, &mut memory)
            .map_err(|error| {
                memory
                    .admission_mut()
                    .storage_error(error, "triple slot walk")
            })?;
    }
    while let Some(position) = pending.pop() {
        match position {
            SlotPosition::Predicate(NamedNodePattern::Variable(variable))
            | SlotPosition::Term(TermPattern::Variable(variable)) => {
                visit(SlotKey::Variable(variable))?;
            }
            SlotPosition::Term(TermPattern::BlankNode(blank)) => {
                visit(SlotKey::Blank(blank.as_str()))?;
            }
            SlotPosition::Term(TermPattern::Triple(triple)) => {
                for position in [
                    SlotPosition::Term(&triple.object),
                    SlotPosition::Predicate(&triple.predicate),
                    SlotPosition::Term(&triple.subject),
                ] {
                    pending
                        .try_push_admitted(position, &mut memory)
                        .map_err(|error| {
                            memory
                                .admission_mut()
                                .storage_error(error, "triple slot walk")
                        })?;
                }
            }
            SlotPosition::Predicate(NamedNodePattern::NamedNode(_))
            | SlotPosition::Term(TermPattern::NamedNode(_) | TermPattern::Literal(_)) => {}
        }
    }
    pending.release_admitted(&mut memory).map_err(|error| {
        memory
            .admission_mut()
            .storage_error(error, "triple slot walk")
    })?;
    Ok(())
}

/// One position of a triple pattern still to be read for its slot variables.
enum SlotPosition<'a> {
    Term(&'a TermPattern),
    Predicate(&'a NamedNodePattern),
}

/// Collect slots in the original subject/predicate/object first-seen order.
/// The input keeps its original owner when no columns are added. New columns
/// use one admitted builder, so immutable prefixes are not republished per slot.
fn collect_slots_admitted(
    patterns: &[TriplePattern],
    input: Option<&VarSchema>,
    workspace: &crate::WorkspaceCapability,
) -> Result<VarSchema, EvalError> {
    let empty = VarSchema::default();
    let input = input.unwrap_or(&empty);
    let mut builder: Option<crate::solution::SchemaBuilder> = None;
    for pattern in patterns {
        visit_triple_slots_admitted(pattern, workspace, |slot| {
            let variable = match slot {
                SlotKey::Variable(variable) => {
                    if builder.is_none() && input.index_of(variable).is_some() {
                        return Ok(());
                    }
                    variable.clone()
                }
                SlotKey::Blank(label) => {
                    let columns = builder
                        .as_ref()
                        .map_or_else(|| input.vars(), crate::solution::SchemaBuilder::vars);
                    if columns.iter().any(|variable| {
                        variable.as_str().strip_prefix(BLANK_VAR_PREFIX) == Some(label)
                    }) {
                        return Ok(());
                    }
                    blank_var_admitted(label, workspace)?
                }
            };
            if builder.is_none() {
                let mut value = crate::solution::SchemaBuilder::new(workspace);
                value.try_extend(input.vars().iter().cloned())?;
                builder = Some(value);
            }
            builder
                .as_mut()
                .expect("slot builder initialized")
                .push(variable)
                .map(|_| ())
        })?;
    }
    builder.map_or_else(|| Ok(input.clone()), crate::solution::SchemaBuilder::finish)
}

fn blank_slot_col(schema: &VarSchema, label: &str) -> Option<usize> {
    schema
        .vars()
        .iter()
        .position(|variable| variable.as_str().strip_prefix(BLANK_VAR_PREFIX) == Some(label))
}

/// The synthetic slot variable for a blank-node label (NUL-prefixed; cannot collide
/// with a parser-produced `?var`).
///
/// Shared with the property-function dispatch, which gives a blank-node ARGUMENT the
/// same non-distinguished-variable treatment: one slot per label, consistency enforced
/// across its occurrences, and the column projected away before the node's rows leave.
/// One spelling of the synthetic name, so the two cannot disagree about what a blank
/// slot is called.
#[cfg(test)]
pub(crate) fn blank_var(label: &str) -> Variable {
    blank_var_admitted(label, &crate::WorkspaceCapability::resident())
        .expect("resident blank variable allocation")
}

pub(crate) fn blank_var_admitted(
    label: &str,
    workspace: &crate::WorkspaceCapability,
) -> Result<Variable, EvalError> {
    Ok(Variable::from_admitted(workspace.authored_text(
        &format_args!("{BLANK_VAR_PREFIX}{label}"),
    )?))
}

/// Whether a schema variable is a synthetic blank-node slot (vs. a real variable).
fn is_blank_var(var: &Variable) -> bool {
    var.as_str().starts_with(BLANK_VAR_PREFIX)
}

/// Compile a triple pattern's positions. Returns `Ok(None)` if a ground constant is
/// absent from the dataset (the pattern — and hence the BGP — cannot match).
///
/// So does a pattern whose subject or object holds triple terms nested deeper than any
/// the dataset holds ([`DatasetView::triple_term_nesting_bound`]): no term it could
/// match exists, and it is answered as matching nothing before any of it is converted,
/// looked up or matched level by level. The nesting is counted without recursion. A
/// dataset that vouches for no bound is matched the long way: its positions are
/// compiled and bound over work lists, so a term of any depth costs no more machine
/// stack.
#[cfg(test)]
fn compile_pattern<D: DatasetView>(
    pattern: &TriplePattern,
    schema: &VarSchema,
    dataset: &D,
) -> Result<Option<CompiledPattern<D::Id>>, EvalError> {
    compile_pattern_admitted(
        pattern,
        schema,
        dataset,
        &crate::WorkspaceCapability::resident(),
        &|value| {
            dataset
                .term_id_by_value(value)
                .map_err(EvalError::source_read)
        },
    )
}

fn term_nesting_admitted(
    term: &TermPattern,
    workspace: &crate::WorkspaceCapability,
) -> Result<usize, EvalError> {
    let mut storage = crate::workspace::LexicalFrame::new(workspace);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut storage);
    term.triple_term_nesting_with_memory(&mut memory)
        .map_err(|error| {
            memory
                .admission_mut()
                .storage_error(error, "triple nesting census")
        })
}

fn compile_pattern_admitted<D: DatasetView>(
    pattern: &TriplePattern,
    schema: &VarSchema,
    dataset: &D,
    workspace: &crate::WorkspaceCapability,
    lookup: &impl Fn(&purrdf_core::TermValue) -> Result<Option<D::Id>, EvalError>,
) -> Result<Option<CompiledPattern<D::Id>>, EvalError> {
    if let Some(bound) = dataset.triple_term_nesting_bound()
        && (term_nesting_admitted(&pattern.subject, workspace)? > bound
            || term_nesting_admitted(&pattern.object, workspace)? > bound)
    {
        return Ok(None);
    }
    let Some(s) = compile_term_admitted(&pattern.subject, schema, dataset, workspace, lookup)?
    else {
        return Ok(None);
    };
    let Some(p) =
        compile_predicate_admitted(&pattern.predicate, schema, dataset, workspace, lookup)?
    else {
        return Ok(None);
    };
    let Some(o) = compile_term_admitted(&pattern.object, schema, dataset, workspace, lookup)?
    else {
        return Ok(None);
    };
    Ok(Some(CompiledPattern { s, p, o }))
}

/// Compile a subject/object term position. `Ok(None)` = an absent ground constant
/// (the pattern — and hence the BGP — cannot match).
#[cfg(test)]
fn compile_term<D: DatasetView>(
    term: &TermPattern,
    schema: &VarSchema,
    dataset: &D,
) -> Result<Option<Pos<D::Id>>, EvalError> {
    compile_term_admitted(
        term,
        schema,
        dataset,
        &crate::WorkspaceCapability::resident(),
        &|value| {
            dataset
                .term_id_by_value(value)
                .map_err(EvalError::source_read)
        },
    )
}

fn compile_term_admitted<D: DatasetView>(
    term: &TermPattern,
    schema: &VarSchema,
    dataset: &D,
    workspace: &crate::WorkspaceCapability,
    lookup: &impl Fn(&purrdf_core::TermValue) -> Result<Option<D::Id>, EvalError>,
) -> Result<Option<Pos<D::Id>>, EvalError> {
    match term {
        TermPattern::Variable(variable) => Ok(Some(Pos::Slot(slot_col(schema, variable)))),
        TermPattern::BlankNode(blank) => Ok(Some(Pos::Slot(
            blank_slot_col(schema, blank.as_str()).expect("every blank slot is registered"),
        ))),
        TermPattern::Triple(triple) => {
            let nested = index_nested_triples_admitted(triple, workspace)?;
            if nested[0].has_variable {
                match compile_triple_pos_admitted(&nested, schema, dataset, workspace, lookup)? {
                    Some(triple) => Ok(Some(Pos::Triple(OwnedTriplePos::new_admitted(
                        triple, workspace,
                    )?))),
                    None => Ok(None),
                }
            } else {
                let value = crate::convert::ground_term_pattern_to_workspace_value(
                    term, "a BGP", workspace,
                )?;
                Ok(lookup(&value)?.map(Pos::Bound))
            }
        }
        TermPattern::NamedNode(_) | TermPattern::Literal(_) => {
            let value =
                crate::convert::ground_term_pattern_to_workspace_value(term, "a BGP", workspace)?;
            Ok(lookup(&value)?.map(Pos::Bound))
        }
    }
}

/// One quoted-triple pattern of a nested position, indexed by [`index_nested_triples_admitted`]:
/// where its subject and object quoted triples sit in the same index, and whether a
/// variable (or blank node) occurs anywhere inside it.
struct NestedTriple<'a> {
    triple: &'a TriplePattern,
    subject: Option<usize>,
    object: Option<usize>,
    has_variable: bool,
}

/// Index every quoted-triple pattern reachable from `root` — `root` itself at index 0,
/// each triple before the triples nested inside it — and mark which of them contain a
/// variable, in two passes over the index rather than a descent per triple.
fn index_nested_triples_admitted<'a>(
    root: &'a TriplePattern,
    workspace: &crate::WorkspaceCapability,
) -> Result<AdmittedVec<NestedTriple<'a>>, EvalError> {
    // The position a pending triple fills in its parent, so the parent's index entry
    // can name it once the pending triple's own index is known.
    enum Under {
        Root,
        Subject(usize),
        Object(usize),
    }
    let mut nested = AdmittedVec::<NestedTriple<'a>>::new(workspace);
    let mut pending = AdmittedVec::new(workspace);
    pending.push((root, Under::Root))?;
    while let Some((triple, under)) = pending.pop() {
        let index = nested.len();
        match under {
            Under::Root => {}
            Under::Subject(parent) => nested.as_mut_slice()[parent].subject = Some(index),
            Under::Object(parent) => nested.as_mut_slice()[parent].object = Some(index),
        }
        nested.push(NestedTriple {
            triple,
            subject: None,
            object: None,
            has_variable: false,
        })?;
        if let TermPattern::Triple(object) = &triple.object {
            pending.push((object, Under::Object(index)))?;
        }
        if let TermPattern::Triple(subject) = &triple.subject {
            pending.push((subject, Under::Subject(index)))?;
        }
    }
    // Every nested triple is indexed after the triple holding it, so reading the index
    // backwards meets each triple's own nested triples before the triple itself.
    for index in (0..nested.len()).rev() {
        let entry = &nested[index];
        let position_has_variable = |term: &TermPattern, nested_at: Option<usize>| match term {
            TermPattern::Variable(_) | TermPattern::BlankNode(_) => true,
            TermPattern::Triple(_) => {
                nested[nested_at.expect("a nested triple is indexed")].has_variable
            }
            TermPattern::NamedNode(_) | TermPattern::Literal(_) => false,
        };
        let has_variable = position_has_variable(&entry.triple.subject, entry.subject)
            || matches!(entry.triple.predicate, NamedNodePattern::Variable(_))
            || position_has_variable(&entry.triple.object, entry.object);
        nested.as_mut_slice()[index].has_variable = has_variable;
    }
    Ok(nested)
}

/// Compile the variable-carrying quoted-triple pattern at index 0 of `nested` — the
/// three positions of it and of every variable-carrying triple nested inside it,
/// subject, predicate then object, each ground position looked up in the dataset as it
/// is reached and each ground quoted triple looked up whole. `Ok(None)` if any ground
/// position is absent from the dataset (so the whole pattern cannot match).
///
/// One frame per quoted triple still being compiled lives on an explicit stack, so a
/// position nested to any depth compiles on constant machine stack; the dataset is
/// consulted in exactly the order a descent would consult it.
fn compile_triple_pos_admitted<D: DatasetView>(
    nested: &[NestedTriple<'_>],
    schema: &VarSchema,
    dataset: &D,
    workspace: &crate::WorkspaceCapability,
    lookup: &impl Fn(&purrdf_core::TermValue) -> Result<Option<D::Id>, EvalError>,
) -> Result<Option<TriplePos<D::Id>>, EvalError> {
    /// A quoted triple being compiled: the positions compiled so far.
    struct Frame<I: ViewTermId> {
        at: usize,
        s: Option<Pos<I>>,
        p: Option<Pos<I>>,
    }
    let mut frames = AdmittedVec::new(workspace);
    frames.push(Frame {
        at: 0,
        s: None,
        p: None,
    })?;
    // A quoted triple compiled in full, on its way to the position that holds it.
    let mut completed: Option<TriplePos<D::Id>> = None;
    loop {
        let frame = frames
            .as_mut_slice()
            .last_mut()
            .expect("a frame is open until the root completes");
        let entry = &nested[frame.at];
        let position = if let Some(completed) = completed.take() {
            Pos::Triple(OwnedTriplePos::new_admitted(completed, workspace)?)
        } else if frame.s.is_none() || frame.p.is_some() {
            // The next term position: the subject first, the object once the predicate
            // is compiled.
            let (term, nested_at) = if frame.s.is_none() {
                (&entry.triple.subject, entry.subject)
            } else {
                (&entry.triple.object, entry.object)
            };
            match term {
                TermPattern::Variable(v) => Pos::Slot(slot_col(schema, v)),
                TermPattern::BlankNode(b) => {
                    Pos::Slot(blank_slot_col(schema, b.as_str()).expect("registered blank slot"))
                }
                TermPattern::Triple(_) => {
                    let at = nested_at.expect("a nested triple is indexed");
                    if nested[at].has_variable {
                        frames.push(Frame {
                            at,
                            s: None,
                            p: None,
                        })?;
                        continue;
                    }
                    let value = crate::convert::ground_term_pattern_to_workspace_value(
                        term, "a BGP", workspace,
                    )?;
                    match lookup(&value)? {
                        Some(id) => Pos::Bound(id),
                        None => return Ok(None),
                    }
                }
                TermPattern::NamedNode(_) | TermPattern::Literal(_) => {
                    let value = crate::convert::ground_term_pattern_to_workspace_value(
                        term, "a BGP", workspace,
                    )?;
                    match lookup(&value)? {
                        Some(id) => Pos::Bound(id),
                        None => return Ok(None),
                    }
                }
            }
        } else {
            let Some(p) = compile_predicate_admitted(
                &entry.triple.predicate,
                schema,
                dataset,
                workspace,
                lookup,
            )?
            else {
                return Ok(None);
            };
            frame.p = Some(p);
            continue;
        };
        if frame.s.is_none() {
            frame.s = Some(position);
            continue;
        }
        let Frame { s, p, .. } = frames.pop().expect("the frame is open");
        let triple = TriplePos {
            s: s.expect("the subject is compiled before the object"),
            p: p.expect("the predicate is compiled before the object"),
            o: position,
        };
        if frames.is_empty() {
            return Ok(Some(triple));
        }
        completed = Some(triple);
    }
}

/// The working-schema column of a slot variable (registered in pass 1).
fn slot_col(schema: &VarSchema, var: &Variable) -> usize {
    schema
        .index_of(var)
        .expect("every slot key was registered in pass 1")
}

/// Compile a predicate position (IRI or variable). `None` = an absent ground IRI.
#[cfg(test)]
fn compile_predicate<D: DatasetView>(
    predicate: &NamedNodePattern,
    schema: &VarSchema,
    dataset: &D,
) -> Option<Pos<D::Id>> {
    compile_predicate_admitted(
        predicate,
        schema,
        dataset,
        &crate::WorkspaceCapability::resident(),
        &|value| {
            dataset
                .term_id_by_value(value)
                .map_err(EvalError::source_read)
        },
    )
    .expect("resident predicate compilation")
}

fn compile_predicate_admitted<D: DatasetView>(
    predicate: &NamedNodePattern,
    schema: &VarSchema,
    _dataset: &D,
    workspace: &crate::WorkspaceCapability,
    lookup: &impl Fn(&purrdf_core::TermValue) -> Result<Option<D::Id>, EvalError>,
) -> Result<Option<Pos<D::Id>>, EvalError> {
    match predicate {
        NamedNodePattern::Variable(variable) => Ok(Some(Pos::Slot(slot_col(schema, variable)))),
        NamedNodePattern::NamedNode(node) => {
            let value = crate::convert::named_node_to_workspace_value(node, workspace)?;
            Ok(lookup(&value)?.map(Pos::Bound))
        }
    }
}

/// The id to query a position with, given the current partial solution: a bound
/// constant, an already-bound variable's id, or `None` (a wildcard / a variable not
/// yet bound). A `Computed` binding (never produced inside a BGP) degrades to a
/// wildcard and is rejected by [`bind_row`].
fn query_id<I: ViewTermId>(pos: &Pos<I>, row: &Solution<I>) -> Option<I> {
    match pos {
        Pos::Bound(id) => Some(*id),
        Pos::Slot(col) => match row[*col] {
            Some(SolutionTerm::Existing(id)) => Some(id),
            _ => None,
        },
        // A structural quoted-triple position is not addressable as a single id probe
        // key for the candidate scan; it degrades to a wildcard and is unified
        // structurally in `bind_row` (which descends into the candidate's triple term).
        Pos::Triple(_) => None,
    }
}

/// Try to extend `row` by binding `cp`'s positions from `quad`. Returns `None` if a
/// repeated or previously-bound variable disagrees with the quad, if a nested
/// quoted-triple position fails to unify, or if a ground constant disagrees (the
/// virtual reification candidates are NOT pre-filtered by `quads_for_pattern`, so a
/// `Pos::Bound` mismatch must be rejected here).
fn bind_row<D: DatasetView + Sync>(
    row: &RetainedRow<D::Id>,
    cp: &CompiledPattern<D::Id>,
    quad: &QuadIds<D::Id>,
    ctx: &EvalCtx<'_, D>,
) -> Result<Option<RetainedRow<D::Id>>, EvalError> {
    let dataset = ctx.dataset;
    let workspace = &ctx.growth;
    let cells = row.as_slice();
    // Reject what can be rejected WITHOUT the row copy first. A row wider than the
    // inline capacity spills to the heap, so a copy made before the test is an
    // allocation spent on a candidate that was never going to survive.
    //
    // This filter is deliberately a SUBSET of what the binding loop below rejects,
    // never a second opinion about it: both arms read only state the loop cannot have
    // changed yet, so a candidate this rejects the loop would reject too. Everything
    // else — a repeated variable within one pattern, a nested quoted-triple
    // unification, a `Computed` binding — still falls to the loop, which remains the
    // single authority on whether a row binds.
    //
    // It earns its place on the VIRTUAL REIFICATION path. On the ordinary path
    // `query_id` has already handed both of these to `quads_for_pattern`, so the index
    // filtered them and almost nothing arrives here to reject; the reification
    // candidates are not pre-filtered at all, which is why the doc above says a
    // `Pos::Bound` mismatch must be caught in this function.
    for (pos, id) in [(&cp.s, quad.s), (&cp.p, quad.p), (&cp.o, quad.o)] {
        match pos {
            Pos::Bound(want) if *want != id => return Ok(None),
            Pos::Slot(col) => match cells[*col] {
                Some(existing) if existing != SolutionTerm::Existing(id) => return Ok(None),
                _ => {}
            },
            _ => {}
        }
    }

    // A workspace that admits nothing and a row with no evidence to carry: bind a
    // plain copy of the cells in place. The accounted build below is the same row.
    if !workspace.is_bounded() && ctx.evidence_input.is_none() && !row.has_evidence_attachment() {
        let mut out = RetainedRow::resident_copy(cells)?;
        if cp.is_flat() {
            return Ok(page::bind_flat(cp, quad, &mut out).then(|| RetainedRow::from_resident(out)));
        }
        for (pos, id) in [(&cp.s, quad.s), (&cp.p, quad.p), (&cp.o, quad.o)] {
            if !bind_pos_admitted(&mut out, pos, id, dataset, workspace)? {
                return Ok(None);
            }
        }
        return Ok(Some(RetainedRow::from_resident(out)));
    }
    let mut matched = true;
    let out = RetainedRow::try_build(cells.len(), workspace, |out| {
        out.copy_from_slice(cells);
        for (pos, id) in [(&cp.s, quad.s), (&cp.p, quad.p), (&cp.o, quad.o)] {
            if !bind_pos_admitted(out, pos, id, dataset, workspace)? {
                matched = false;
                break;
            }
        }
        Ok(())
    })?;
    if !matched {
        return Ok(None);
    }
    // The physical ordinary row has neither metadata nor a dictionary whose
    // fallible combination must be observed. Keep tracked ranks/owners on the
    // complete original combination path below, including default records.
    if ctx.evidence_input.is_none() && !row.has_evidence_attachment() {
        return Ok(Some(out));
    }
    let claim = match &ctx.evidence_input {
        // Linear property paths are lowered to this same claim matcher. A found
        // edge is complete; the driving row still contributes its own gaps below.
        Some(source) => source.found_witness(&source.claim(quad, workspace)?, workspace)?,
        None => crate::evidence_exec::RowEvidence::default(),
    };
    let evidence = row.evidence().combine(
        &claim,
        purrdf_core::evidence::EvidenceCombination::Conjunction,
    )?;
    Ok(Some(out.with_evidence(evidence, &ctx.growth)?))
}

/// [`bind_pos`]'s work list: positions still to unify, each with its candidate id.
type PosWork<'p, I> = purrdf_core::SmallVec<[(&'p Pos<I>, I); 4]>;

/// Unify one compiled position against a candidate term id, mutating `out` with any
/// newly bound slots. Returns `false` (caller rejects the row) on any disagreement:
/// - a `Pos::Bound` constant that does not equal the candidate id;
/// - a `Pos::Slot` repeated/previously-bound variable that disagrees;
/// - a `Pos::Triple` whose candidate id is not a triple term, or whose components fail
///   to unify.
///
/// A nested position's components are unified subject, predicate then object, each
/// resolved against the dataset as it is reached, over a work list rather than the
/// call stack: the first disagreement ends the unification with `out` as written so
/// far, which the caller discards.
#[cfg(test)]
fn bind_pos<D: DatasetView>(
    out: &mut Solution<D::Id>,
    pos: &Pos<D::Id>,
    id: D::Id,
    dataset: &D,
) -> bool {
    bind_pos_admitted(
        out,
        pos,
        id,
        dataset,
        &crate::WorkspaceCapability::default(),
    )
    .expect("resident position matching")
}

fn bind_pos_admitted<D: DatasetView>(
    out: &mut Solution<D::Id>,
    pos: &Pos<D::Id>,
    id: D::Id,
    dataset: &D,
    workspace: &crate::WorkspaceCapability,
) -> Result<bool, EvalError> {
    #[cfg(test)]
    crate::expr::exists_work::note_pattern_binding();
    // Inline for a plain position and for a quoted triple of plain positions, so
    // binding a row allocates nothing beyond the row it writes.
    let mut allocation = None;
    let mut pending: PosWork<'_, D::Id> = purrdf_core::smallvec![(pos, id)];
    while let Some((pos, id)) = pending.pop() {
        match pos {
            Pos::Bound(want) => {
                if *want != id {
                    return Ok(false);
                }
            }
            Pos::Slot(col) => {
                let value = SolutionTerm::Existing(id);
                match out[*col] {
                    Some(existing) => {
                        if existing != value {
                            return Ok(false);
                        }
                    }
                    None => out[*col] = Some(value),
                }
            }
            Pos::Triple(t) => match dataset
                .with_term(id, |term| match term {
                    TermRef::Triple { s, p, o } => Some((s, p, o)),
                    _ => None,
                })
                .map_err(|error| {
                    if workspace.is_bounded() {
                        EvalError::WorkspaceStopped
                    } else {
                        EvalError::source_read(error)
                    }
                })? {
                Some((s, p, o)) => {
                    let needed = pending
                        .len()
                        .checked_add(3)
                        .ok_or(EvalError::WorkspaceBoundOverflow)?;
                    if needed > pending.capacity() {
                        let capacity = pending
                            .capacity()
                            .checked_mul(2)
                            .ok_or(EvalError::WorkspaceBoundOverflow)?
                            .max(needed);
                        let bytes = std::alloc::Layout::array::<(&Pos<D::Id>, D::Id)>(capacity)
                            .map_err(|_| EvalError::WorkspaceBoundOverflow)?
                            .size();
                        let next = workspace.charge(
                            u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?,
                        )?;
                        pending
                            .try_reserve_exact(capacity - pending.len())
                            .map_err(|_| EvalError::AllocationFailed {
                                construct: "nested position work list",
                            })?;
                        allocation = Some(next);
                    }
                    pending.extend([(&t.o, o), (&t.p, p), (&t.s, s)]);
                }
                // The candidate term is not a quoted triple, so a structural triple
                // pattern cannot match it.
                _ => return Ok(false),
            },
        }
    }
    // Destroy the spilled work list before releasing its original admission.
    drop(pending);
    drop(allocation);
    Ok(true)
}

/// Emit the virtual triple candidates from the RDF 1.2 reification layer that match
/// a pattern's bound `(s, p, o)` probe (reifier rows first, then annotation rows —
/// each in the side-tables' frozen sorted order). The layer is NOT in `quads`, so
/// these are strictly additive (no double counting).
///
/// Two layers contribute:
/// - **Reifier rows** `(reifier, rdf:reifies, triple-term)` — included only when the
///   pattern's predicate *can* be `rdf:reifies` (unbound, or bound exactly to it).
///   When the predicate is bound to some other IRI, no reifier row can match, so the
///   layer is skipped entirely. When the pattern's subject is bound,
///   [`DatasetView::reifier_quads_of`] indexes straight to that reifier's run;
///   otherwise the whole reifier table is scanned.
/// - **Annotation rows** `(reifier, annPred, annObj)` — a reifier's statement
///   annotations look like ordinary triples whose subject is a reifier. When the
///   pattern's subject is bound, [`RdfDataset::annotations_of`] indexes straight to
///   that reifier's run; otherwise the whole annotation table is scanned.
///
/// Every candidate is residually filtered by the same id-equality the default scan
/// applies (`quads_for_pattern`), because — unlike `quads_for_pattern` — the virtual
/// side-table walks are not pre-narrowed by the probe. A callback keeps this hot path
/// lazy without boxing or allocating an intermediate candidate buffer.
///
/// The walk itself lives in [`crate::statement_layer`], shared with the path-witness
/// snapshot; all this adds is the pattern-shaped decision about whether the reifier table
/// can contribute at all.
#[allow(clippy::too_many_arguments)]
fn emit_virtual_candidates<D: DatasetView>(
    dataset: &D,
    cp: &CompiledPattern<D::Id>,
    s: Option<D::Id>,
    p: Option<D::Id>,
    o: Option<D::Id>,
    components: [Option<D::Id>; 3],
    reifies_id: Option<D::Id>,
    gm: GraphMatch<D::Id>,
    range: Option<purrdf_core::AnnotationValueRange<'_>>,
    emit: impl FnMut(QuadIds<D::Id>) -> ControlFlow<()>,
) {
    statement_layer::visit_quads_range(
        dataset,
        virtual_probe(dataset, cp, [s, p, o], components, reifies_id, gm),
        range,
        emit,
    );
}

fn virtual_probe<D: DatasetView>(
    dataset: &D,
    cp: &CompiledPattern<D::Id>,
    [s, p, o]: [Option<D::Id>; 3],
    components: [Option<D::Id>; 3],
    reifies_id: Option<D::Id>,
    graph: GraphMatch<D::Id>,
) -> StatementProbe<D::Id> {
    // Reifier layer: only when the predicate can be `rdf:reifies`. The object must also
    // be triple-term-shaped to be worth scanning — a quoted-triple pattern position
    // (`Pos::Triple`), a quoted-triple constant (`Pos::Bound` of a triple id), or a
    // free variable (`Pos::Slot`). A literal/IRI object constant can never be a triple
    // term, so the reifier scan is skipped. The residual `bind_row` enforces the exact
    // object match.
    let predicate_can_reify =
        reifies_id.is_some_and(|reifies| p.is_none_or(|bound| bound == reifies));
    StatementProbe {
        s,
        p,
        o,
        components,
        graph,
        scan_reifier_rows: predicate_can_reify && object_can_be_triple_term(&cp.o, dataset),
    }
}

/// Whether an object position could resolve to a quoted-triple term (so the reifier
/// layer — whose object is always a triple term — is worth scanning for it). An IRI or
/// literal constant never is.
fn object_can_be_triple_term<D: DatasetView>(pos: &Pos<D::Id>, dataset: &D) -> bool {
    match pos {
        // A free variable or a structural quoted-triple pattern can match a triple term.
        Pos::Slot(_) | Pos::Triple(_) => true,
        // A bound constant is worth scanning only if the constant is itself a triple
        // term; an IRI/literal/blank object can never match a reifier row.
        Pos::Bound(id) => dataset
            .with_term(*id, |term| matches!(term, TermRef::Triple { .. }))
            .unwrap_or(false),
    }
}

// ---------------------------------------------------------------------------
// EXPLAIN / plan introspection helpers
// ---------------------------------------------------------------------------

/// Format a triple pattern as a compact SPARQL-like string for plan-introspection
/// output. The format is human-readable and stable; it is not a round-trippable
/// serializer.
#[cfg(test)]
fn triple_pattern_to_string(tp: &TriplePattern) -> String {
    let mut out = String::new();
    write_triple_pattern(tp, &mut out, &crate::WorkspaceCapability::resident())
        .expect("resident triple spelling");
    out
}

fn write_triple_pattern(
    triple: &TriplePattern,
    out: &mut impl TextOut,
    workspace: &crate::WorkspaceCapability,
) -> Result<(), EvalError> {
    write_term_pattern(&triple.subject, out, workspace)?;
    out.push(' ');
    write_named_node_pattern(&triple.predicate, out);
    out.push(' ');
    write_term_pattern(&triple.object, out, workspace)?;
    out.push_str(" .");
    if out.failed() {
        return Err(EvalError::WorkspaceBoundOverflow);
    }
    Ok(())
}

/// The same RDF spelling is first measured and then written into its exact
/// admitted destination. The sink cannot silently grow a bounded destination.
fn triple_pattern_text_admitted(
    triple: &TriplePattern,
    workspace: &crate::WorkspaceCapability,
) -> Result<(String, crate::WorkspaceAllocation), EvalError> {
    struct Text<'a> {
        output: Option<&'a mut String>,
        bytes: usize,
        failed: bool,
    }
    impl std::fmt::Write for Text<'_> {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            if self.failed {
                return Err(std::fmt::Error);
            }
            let Some(bytes) = self.bytes.checked_add(text.len()) else {
                self.failed = true;
                return Err(std::fmt::Error);
            };
            if let Some(output) = self.output.as_mut() {
                if bytes > output.capacity() {
                    self.failed = true;
                    return Err(std::fmt::Error);
                }
                output.push_str(text);
            }
            self.bytes = bytes;
            Ok(())
        }
    }
    impl TextOut for Text<'_> {
        fn push_str(&mut self, text: &str) {
            let _ = std::fmt::Write::write_str(self, text);
        }
        fn push(&mut self, character: char) {
            let _ = std::fmt::Write::write_char(self, character);
        }
        fn failed(&self) -> bool {
            self.failed
        }
    }
    let mut measured = Text {
        output: None,
        bytes: 0,
        failed: false,
    };
    write_triple_pattern(triple, &mut measured, workspace)?;
    let bytes = measured.bytes;
    let allocation =
        workspace.charge(u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
    let mut output = String::new();
    output
        .try_reserve_exact(bytes)
        .map_err(|_| EvalError::AllocationFailed {
            construct: "EXPLAIN triple text",
        })?;
    {
        let mut destination = Text {
            output: Some(&mut output),
            bytes: 0,
            failed: false,
        };
        write_triple_pattern(triple, &mut destination, workspace)?;
        if destination.failed || destination.bytes != bytes {
            return Err(EvalError::WorkspaceBoundOverflow);
        }
    }
    Ok((output, allocation))
}

/// Format a term pattern as a compact SPARQL-like string: every constant in the
/// RDF 1.2 term syntax ([`purrdf_lex::term_syntax`]), a quoted triple as
/// `<<( s p o )>>`, written left to right over a work list of the pieces still to
/// emit, so a term nested to any depth is formatted on constant machine stack.
#[cfg(test)]
fn term_pattern_to_string(term: &TermPattern) -> String {
    let mut out = String::new();
    write_term_pattern(term, &mut out, &crate::WorkspaceCapability::resident())
        .expect("resident term spelling");
    out
}

fn write_term_pattern(
    term: &TermPattern,
    out: &mut impl TextOut,
    workspace: &crate::WorkspaceCapability,
) -> Result<(), EvalError> {
    enum Piece<'a> {
        Term(&'a TermPattern),
        Predicate(&'a NamedNodePattern),
        Text(&'static str),
    }
    let mut storage = crate::workspace::LexicalFrame::new(workspace);
    let mut pending = purrdf_lex::walk::WorkList::<Piece<'_>, 16>::new();
    let mut memory = purrdf_lex::allocation::Memory::new(&mut storage);
    pending
        .try_push_admitted(Piece::Term(term), &mut memory)
        .map_err(|error| {
            memory
                .admission_mut()
                .storage_error(error, "EXPLAIN term walk")
        })?;
    while let Some(piece) = pending.pop() {
        match piece {
            Piece::Text(text) => out.push_str(text),
            Piece::Predicate(named) => write_named_node_pattern(named, out),
            Piece::Term(TermPattern::Variable(variable)) => {
                out.push('?');
                out.push_str(variable.as_str());
            }
            Piece::Term(TermPattern::BlankNode(blank)) => write_blank(blank.as_str(), out),
            Piece::Term(TermPattern::NamedNode(named)) => write_iri(named.as_str(), out),
            Piece::Term(TermPattern::Literal(literal)) => write_literal(
                literal.value(),
                literal.datatype().as_str(),
                literal.language(),
                literal
                    .direction()
                    .map(purrdf_sparql_algebra::BaseDirection::as_str),
                out,
            ),
            Piece::Term(TermPattern::Triple(triple)) => {
                out.push_str(TRIPLE_TERM_OPEN);
                out.push(' ');
                for child in [
                    Piece::Text(TRIPLE_TERM_CLOSE),
                    Piece::Text(" "),
                    Piece::Term(&triple.object),
                    Piece::Text(" "),
                    Piece::Predicate(&triple.predicate),
                    Piece::Text(" "),
                    Piece::Term(&triple.subject),
                ] {
                    pending
                        .try_push_admitted(child, &mut memory)
                        .map_err(|error| {
                            memory
                                .admission_mut()
                                .storage_error(error, "EXPLAIN term walk")
                        })?;
                }
            }
        }
        if out.failed() {
            return Err(EvalError::WorkspaceBoundOverflow);
        }
    }
    pending.release_admitted(&mut memory).map_err(|error| {
        memory
            .admission_mut()
            .storage_error(error, "EXPLAIN term walk")
    })?;
    Ok(())
}

/// Append a named-node pattern (IRI or variable).
fn write_named_node_pattern(nn: &NamedNodePattern, out: &mut impl TextOut) {
    match nn {
        NamedNodePattern::Variable(v) => {
            out.push('?');
            out.push_str(v.as_str());
        }
        NamedNodePattern::NamedNode(n) => write_iri(n.as_str(), out),
    }
}

/// Format a named-node pattern (IRI or variable) as a compact string.
#[cfg(test)]
fn named_node_pattern_to_string(nn: &NamedNodePattern) -> String {
    let mut out = String::new();
    write_named_node_pattern(nn, &mut out);
    out
}

/// Which of a view's statement estimates a plan is built from.
///
/// Both give the same solutions as a multiset, over possibly different join orders:
/// the sequence of rows, `LIMIT` and `OFFSET` without `ORDER BY`, `SAMPLE`,
/// `GROUP_CONCAT` and the last digits of a `SUM` or `AVG` over floating-point
/// values may differ between them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Estimates {
    /// [`DatasetView::cardinality_estimate`], which an admission decision may
    /// compare against a ceiling.
    Exact,
    /// [`DatasetView::ranking_estimate`], for an execution with no ceiling for
    /// a forecast to be compared against.
    Ranking,
}

impl Estimates {
    /// The estimates an execution under `state` plans from: [`Self::Exact`] when
    /// the caller set a ceiling on anything a join order can change, because a
    /// different order then changes what is refused or where execution stops.
    /// UDF depth is left out: it always carries a default and follows the
    /// query, not the order.
    pub(crate) fn for_state(state: Option<&crate::governor::GovernorState>) -> Self {
        let ceiling = state.is_some_and(|state| {
            purrdf_core::ResourceDimension::ALL
                .iter()
                .any(|&dimension| {
                    dimension != purrdf_core::ResourceDimension::UdfDepth
                        && state.caller_ceiling(dimension).is_some()
                })
        });
        if ceiling { Self::Exact } else { Self::Ranking }
    }

    fn rows<D: DatasetView>(
        self,
        dataset: &D,
        s: Option<D::Id>,
        p: Option<D::Id>,
        o: Option<D::Id>,
        g: GraphMatch<D::Id>,
    ) -> u64 {
        match self {
            Self::Exact => dataset.cardinality_estimate(s, p, o, g),
            Self::Ranking => dataset.ranking_estimate(s, p, o, g),
        }
    }

    fn cost<D: DatasetView>(
        self,
        dataset: &D,
        pattern: purrdf_core::ProbePattern<D::Id>,
        plan: &D::ProbePlan,
    ) -> purrdf_core::AccessCost {
        match self {
            Self::Exact => dataset.cost(pattern, plan),
            Self::Ranking => dataset.ranking_cost(pattern, plan),
        }
    }
}

/// What one planner-side walk of a query learns about it, without evaluating it: the
/// join order the cost model chose for every BGP, and the cardinality that model
/// predicted.
///
/// Both halves come from one walk because both are read from the same probe of the
/// dataset's statistics, and doing it twice would let the explained order and the refused
/// estimate describe two different plans.
pub(crate) struct PlanSurvey {
    /// Human-readable triple-pattern strings, in the order the planner chose, for every
    /// BGP with at least two patterns. The historical `explain_query` output.
    pub(crate) orders: AdmittedRecords<String>,
    /// Immutable statistical inputs behind the surveyed BGP forecasts. These
    /// retain exactness separately from the heuristic join/output estimates.
    pub(crate) statistics: AdmittedRecords<String>,
    pub(crate) record_statistics: bool,
    pub(crate) factorized_count: bool,
    pub(crate) factorized_distinct: bool,
    /// The estimates the surveyed orders and forecasts are built from.
    pub(crate) input: Estimates,
    pub(crate) certificates: Option<CertifiedBounds>,
    /// The planner's prediction per node, indexed by [`NodeId`] in the tree the survey
    /// walks; `None` where it predicts nothing.
    pub(crate) estimates: AdmittedVec<Option<PlanEstimate>>,
    /// The shape of that tree, which is where a surveyed node finds its id.
    shape: SharedWorkspace<PlanShape>,
    workspace: crate::WorkspaceCapability,
}

purrdf_hash::debug_non_exhaustive!(PlanSurvey { orders, estimates });

impl PlanSurvey {
    /// An empty survey of the tree `shape` numbers.
    pub(crate) fn for_shape(shape: &SharedWorkspace<PlanShape>) -> Self {
        Self::for_shape_admitted(shape, &crate::WorkspaceCapability::resident())
            .expect("resident plan survey")
    }

    pub(crate) fn for_shape_admitted(
        shape: &SharedWorkspace<PlanShape>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        let mut estimates = AdmittedVec::with_capacity(shape.len(), workspace)?;
        for _ in 0..shape.len() {
            estimates.push_reserved(None);
        }
        Ok(Self {
            orders: AdmittedRecords::new(workspace),
            statistics: AdmittedRecords::new(workspace),
            record_statistics: false,
            factorized_count: false,
            factorized_distinct: false,
            input: Estimates::Exact,
            certificates: None,
            estimates,
            shape: shape.clone(),
            workspace: workspace.clone(),
        })
    }

    /// The shape of the surveyed tree.
    pub(crate) const fn shape(&self) -> &SharedWorkspace<PlanShape> {
        &self.shape
    }

    /// Record `estimate` as the prediction for `node`, a node of the surveyed tree.
    fn record(&mut self, node: &GraphPattern, estimate: PlanEstimate) {
        let id = self
            .shape
            .node_of(node)
            .expect("the survey walks only nodes of the tree it was sized for");
        self.estimates.as_mut_slice()[id.index()] = Some(estimate);
    }

    /// The prediction for `node`, when it is a node of the surveyed tree and the survey
    /// made one.
    fn estimate_of(&self, node: &GraphPattern) -> Option<&PlanEstimate> {
        self.shape
            .node_of(node)
            .and_then(|id| self.estimates[id.index()].as_ref())
    }

    pub(crate) fn certify_admitted(&mut self) -> Result<(), EvalError> {
        let mut bounds = AdmittedVec::with_capacity(self.shape.len(), &self.workspace)?;
        for _ in 0..self.shape.len() {
            bounds.push_reserved(BoundSlot {
                input: Some(1),
                output: None,
                suppressed: false,
            });
        }
        self.certificates = Some(CertifiedBounds(bounds));
        Ok(())
    }

    fn input_bound(&self, pattern: &GraphPattern) -> Option<u64> {
        let node = self.shape.node_of(pattern)?;
        self.certificates.as_ref()?.0[node.index()].input
    }

    fn output_bound(&self, pattern: &GraphPattern) -> Option<u64> {
        self.certificates
            .as_ref()?
            .output(self.shape.node_of(pattern)?.index())
    }

    fn record_input_bound(&mut self, pattern: &GraphPattern, bound: Option<u64>) {
        if let Some(bounds) = &mut self.certificates {
            let node = self.shape.node_of(pattern).expect("surveyed node");
            bounds.0.as_mut_slice()[node.index()].input = bound;
        }
    }

    fn record_output_bound(&mut self, pattern: &GraphPattern, bound: Option<u64>) {
        if let Some(bounds) = &mut self.certificates {
            let node = self.shape.node_of(pattern).expect("surveyed node");
            let slot = &mut bounds.0.as_mut_slice()[node.index()];
            if !slot.suppressed {
                slot.output = bound;
            }
        }
    }

    fn certifies(&self, pattern: &GraphPattern) -> bool {
        self.certificates.as_ref().is_some_and(|bounds| {
            let node = self.shape.node_of(pattern).expect("surveyed node");
            !bounds.0[node.index()].suppressed
        })
    }

    /// A survey under a symbolic scope or seed can use a different physical
    /// schedule from the one an invocation builds. Keep its cost estimates,
    /// but do not certify those intermediate input bags.
    fn withhold_subtree_bounds(&mut self, root: &GraphPattern) {
        let Some(bounds) = &mut self.certificates else {
            return;
        };
        let node = self.shape.node_of(root).expect("surveyed subtree");
        if bounds.0[node.index()].suppressed {
            // The first mark covered the complete contiguous subtree.
            return;
        }
        let range = node.index()..self.shape.subtree_end(node).index();
        for slot in &mut bounds.0.as_mut_slice()[range] {
            slot.output = None;
            slot.suppressed = true;
        }
    }

    /// The largest predicted intermediate bag anywhere in the plan, in cells, together
    /// with nothing else — this is the single number admission control compares against
    /// the caller's intermediate-cardinality ceiling.
    ///
    /// A maximum rather than a sum, because that is what the ceiling itself is: it bounds
    /// how large one operator's materialized bag may get, never how many bags a query may
    /// build. Comparing a sum against a peak ceiling would refuse long, cheap queries and
    /// admit the single catastrophic one.
    pub(crate) fn peak_cells(&self) -> u64 {
        self.estimates
            .iter()
            .flatten()
            .map(PlanEstimate::peak_cells)
            .max()
            .unwrap_or(0)
    }
}

/// Walk `pattern`, compute the cost-based order and cardinality estimate for every BGP,
/// and record both into `survey`. Scope changes from `GRAPH` blocks are tracked so
/// cardinality estimates use the right graph filter.
///
/// This is a pure-introspection path: it does not evaluate the query, and it falls back to
/// source order for BGPs whose constants are absent from the dataset (those BGPs are empty
/// regardless of order — and their estimate is zero, which is the truth).
///
/// The join-order **strings** are still only emitted for BGPs with at least two patterns,
/// because a one-pattern BGP has no order to choose. The **estimate** is recorded for every
/// BGP, one-pattern ones included: a single unconstrained triple pattern over a large store
/// is exactly the shape a cardinality ceiling exists to refuse.
///
/// The walk runs over an explicit work list in pre-order, each node's children left to
/// right, so a plan of any height costs no machine stack; the join-order strings are
/// appended, the estimates recorded and the first error raised in exactly that order.
///
/// # How a property-function call is priced, and what that composition rule is
///
/// A call's output bag is not predicted from the dataset — no index sized it — so its
/// prediction is the relation's own declaration,
/// [`PropertyFunction::rows_per_invocation`](crate::property_fn::PropertyFunction::rows_per_invocation),
/// read for the access pattern the call is *actually* invoked in (the plan has already been
/// feasibility-ordered, so that pattern is fixed by the time this walk runs).
///
/// The survey prices the selected physical plan. A pure right relation sharing
/// columns with an ordinary join's left bag receives that bag's forecast and
/// certain binding mask. Its output already includes driver multiplicities, so
/// the join records that seeded output without multiplying it again. OPTIONAL
/// surveys one driver occurrence at a time, then prices the accumulated output
/// as the driver count times the per-occurrence match count (at least one for
/// padding). Disjoint operands retain their factor-once plan. In all cases
/// [`PlanSurvey::peak_cells`] is the maximum over the recorded operator peaks.
/// For property-function calls:
///
/// - A call contributes `rows_per_invocation(mode) × driving_rows` as its own peak, where
///   `driving_rows` is the row count predicted for its **immediate left arm** — the bag it
///   is invoked once per row of — when that arm is a node this walk predicts at all (a
///   basic graph pattern, or the chain spine ending in another call). It is `1` otherwise,
///   which is the truth for a call with nothing written before it and an honest
///   under-count for a driving arm nothing predicts. An under-estimate costs a caller
///   nothing: the live cell ceiling is still in force and still trips.
/// - Its `columns` is the relation's flattened arity — the number of positions it fills on
///   every row it emits. That is a declared quantity rather than a schema this walk would
///   have to derive, and it is never zero, so a call can never be denominated out of a
///   cell-denominated ceiling entirely.
///
/// A call whose IRI resolves against no supplied registry contributes nothing, exactly as
/// every other unpredictable leaf does; evaluation refuses that query on its own terms.
#[cfg(test)]
pub(crate) fn survey_pattern_plans<D: DatasetView>(
    dataset: &D,
    active_dataset: &ActiveDataset<D::Id>,
    active_graph: GraphMatch<D::Id>,
    pattern: &GraphPattern,
    relations: &crate::property_fn::PropertyFunctionRegistry<'_>,
    survey: &mut PlanSurvey,
) -> Result<(), EvalError> {
    survey_pattern_plans_admitted(
        dataset,
        active_dataset,
        active_graph,
        pattern,
        relations,
        survey,
        &crate::workspace::QueryWorkspace::resident(),
    )
}

pub(crate) fn survey_pattern_plans_admitted<D: DatasetView>(
    dataset: &D,
    active_dataset: &ActiveDataset<D::Id>,
    active_graph: GraphMatch<D::Id>,
    pattern: &GraphPattern,
    relations: &crate::property_fn::PropertyFunctionRegistry<'_>,
    survey: &mut PlanSurvey,
    account: &crate::workspace::QueryWorkspace<D::ReadError>,
) -> Result<(), EvalError> {
    let workspace = account.capability();
    let root = pattern;
    let estimates = survey.input;
    /// One pending step of the walk.
    enum Step<'a, I> {
        /// Survey the subtree rooted at the node, evaluated against the graph.
        Visit(&'a GraphPattern, GraphMatch<I>),
        /// Price the call `node` is, driven once per row of `left`'s bag: taken once
        /// `left`'s whole subtree has been surveyed, so its prediction is on record.
        Call {
            node: &'a GraphPattern,
            call: &'a PropertyFunctionCall,
            left: &'a GraphPattern,
        },
        BoundRight {
            node: &'a GraphPattern,
            left: &'a GraphPattern,
            right: &'a GraphPattern,
            graph: GraphMatch<I>,
            optional: bool,
        },
    }

    let mut steps = AdmittedVec::new(&workspace);
    steps.push(Step::Visit(pattern, active_graph))?;
    // Retain only completed drivers needed by a parent join. This avoids
    // re-censusing every prefix of a deep ordinary join chain.
    let mut seeds = crate::workspace::AdmittedMap::<usize, SeedEstimate>::default();
    while let Some(step) = steps.pop() {
        let (pattern, active_graph) = match step {
            Step::BoundRight {
                node,
                left,
                right,
                graph,
                optional,
            } => {
                if !PositivePlan::pure_eligible_admitted(right, &workspace)? {
                    drop(seeds.remove(&(std::ptr::from_ref::<GraphPattern>(left) as usize)));
                    if optional {
                        survey.withhold_subtree_bounds(right);
                    }
                    steps.push(Step::Visit(right, graph))?;
                    continue;
                }
                let driving_rows = predicted_rows(left, survey).unwrap_or(1);
                let driving_bound = survey.output_bound(left);
                let mut seed =
                    match seeds.remove(&(std::ptr::from_ref::<GraphPattern>(left) as usize)) {
                        Some(seed) => seed,
                        None => SeedEstimate {
                            schema: crate::eval::syntactic_schema_admitted(left, &workspace)?
                                .as_ref()
                                .clone(),
                            bound: crate::property_fn_plan::collect_certainly_bound_admitted(
                                left, &workspace,
                            )?,
                            rows: driving_rows,
                        },
                    };
                seed.rows = if optional { 1 } else { driving_rows };
                if let Some(positive) = PositivePlan::build_seeded_admitted(
                    estimates,
                    dataset,
                    active_dataset,
                    graph,
                    right,
                    &seed,
                    None,
                    account,
                )? {
                    survey
                        .record_input_bound(right, if optional { Some(1) } else { driving_bound });
                    positive.survey_seeded_admitted(
                        dataset,
                        active_dataset,
                        graph,
                        (right, Some(&seed)),
                        survey,
                        account,
                    )?;
                    let mut estimate = survey
                        .estimate_of(right)
                        .expect("the seeded root was surveyed")
                        .clone();
                    let mut upper_bound = survey.output_bound(right);
                    // Real seeds may bind more columns than their forecast.
                    // The right's logical output still bounds the enclosing
                    // join, but no surveyed intermediate bag is authoritative.
                    survey.withhold_subtree_bounds(right);
                    let schema = seed
                        .schema
                        .union_admitted(positive.root_schema(), &workspace)?;
                    estimate.columns = schema.len() as u64;
                    if optional {
                        estimate.rows = driving_rows.saturating_mul(estimate.rows.max(1));
                        estimate.peak_rows = estimate.peak_rows.max(estimate.rows);
                        upper_bound = CertifiedBounds::product(
                            driving_bound,
                            upper_bound.map(|bound| bound.max(1)),
                        );
                    }
                    let rows = estimate.rows;
                    survey.record(node, estimate);
                    survey.record_output_bound(node, upper_bound);
                    if !optional {
                        seed.bound = seed.bound.union_admitted(
                            &crate::property_fn_plan::collect_certainly_bound_admitted(
                                right, &workspace,
                            )?,
                            &workspace,
                        )?;
                    }
                    seeds.insert_admitted(
                        std::ptr::from_ref(node) as usize,
                        SeedEstimate {
                            schema,
                            bound: seed.bound,
                            rows,
                        },
                        &workspace,
                    )?;
                } else {
                    if optional {
                        survey.withhold_subtree_bounds(right);
                    }
                    steps.push(Step::Visit(right, graph))?;
                }
                continue;
            }
            Step::Call { node, call, left } => {
                let bound =
                    crate::property_fn_plan::collect_certainly_bound_admitted(left, &workspace)?;
                record_call_estimate(
                    node,
                    call,
                    &bound,
                    predicted_rows(left, survey).unwrap_or(1),
                    relations,
                    survey,
                )?;
                continue;
            }
            Step::Visit(pattern, active_graph) => (pattern, active_graph),
        };
        if survey
            .shape
            .node_of(pattern)
            .is_some_and(|node| survey.shape.positive_region(node))
            && let Some(positive) = PositivePlan::build_admitted(
                estimates,
                dataset,
                active_dataset,
                active_graph,
                pattern,
                None,
                account,
            )?
        {
            positive.survey_admitted(
                dataset,
                active_dataset,
                active_graph,
                pattern,
                survey,
                account,
            )?;
            continue;
        }
        let root_count_group = survey.factorized_count && survey.shape.is_root_count_group(pattern);
        let selected_factor = if survey.factorized_distinct
            && std::ptr::eq(root, pattern)
            && matches!(pattern, GraphPattern::Distinct { .. })
        {
            crate::join_plan::FactorizedDistinct::build(pattern, &workspace)?
                .map(|distinct| (distinct.factors, distinct.selected))
        } else if root_count_group {
            crate::join_plan::DisjointBgp::for_distinct_count::<D>(pattern, &workspace)?
        } else {
            None
        };
        if let Some((factors, selected)) = selected_factor {
            let mut selected_rows = 0;
            let mut peak = PlanEstimate::new(0, 0, 0);
            let mut inputs = AdmittedVec::new(&workspace);
            let mut impossible = false;
            factors.visit(&workspace, |triples, members| {
                let input =
                    compile_forecast_bgp(dataset, triples, &SeedEstimate::default(), account)?;
                if input.compiled.is_none() {
                    impossible = true;
                    return Ok(false);
                }
                inputs.push((members[0].0, input))?;
                Ok(true)
            })?;
            let GraphPattern::Bgp { patterns } = factors.input else {
                unreachable!("the factor plan retains its original BGP");
            };
            let mut order = if survey.record_statistics {
                Some(AdmittedVec::with_capacity(patterns.len(), &workspace)?)
            } else {
                None
            };
            // A custom view may read quads to estimate a cardinality. Resolve
            // every fixed term before requesting statistics for any factor.
            if impossible {
                if let Some(order) = &mut order {
                    for index in 0..patterns.len() {
                        order.push_reserved(index);
                    }
                }
                survey.record_output_bound(factors.input, Some(0));
            } else {
                let mut member_groups = factors.factor_members();
                for (component, input) in &inputs {
                    let BgpForecast {
                        estimate,
                        order: factor_order,
                        ..
                    } = forecast_compiled_bgp(
                        estimates,
                        dataset,
                        active_dataset,
                        active_graph,
                        input,
                        &SeedEstimate::default(),
                        None,
                        account,
                    )?;
                    if *component == selected {
                        selected_rows = estimate.rows;
                    }
                    if estimate.peak_cells() >= peak.peak_cells() {
                        peak = estimate;
                    }
                    if let Some(order) = &mut order {
                        // The prepass recorded exactly one input per group,
                        // and each order visits its factor's original triples
                        // once, including the existence-only arms.
                        let members = member_groups.next().expect("precompiled factor");
                        for &index in &factor_order {
                            order.push_reserved(members[index].1);
                        }
                    }
                }
            }
            drop(inputs);
            let estimate = PlanEstimate::new(selected_rows, peak.peak_rows, peak.columns);
            if let Some(order) = order {
                record_bgp_forecast(factors.input, patterns, estimate, &order, survey)?;
                if !impossible {
                    record_bgp_statistics(
                        dataset,
                        active_dataset,
                        active_graph,
                        factors.input,
                        survey,
                        account,
                    )?;
                }
            } else {
                survey.record(factors.input, estimate);
            }
            if root_count_group {
                survey.record_output_bound(pattern, Some(1));
            }
            continue;
        }
        if root_count_group
            && let Some(count) = crate::join_plan::DisjointBgp::for_count(pattern, &workspace)?
        {
            let mut rows = 1_u64;
            let mut peak = PlanEstimate::new(0, 0, 0);
            let mut order = AdmittedVec::new(&workspace);
            count.visit(&workspace, |triples, members| {
                let BgpForecast {
                    estimate,
                    order: factor_order,
                    ..
                } = forecast_bgp(
                    estimates,
                    dataset,
                    active_dataset,
                    active_graph,
                    triples,
                    &SeedEstimate::default(),
                    None,
                    account,
                )?;
                rows = rows.saturating_mul(estimate.rows);
                if estimate.peak_cells() >= peak.peak_cells() {
                    peak = estimate;
                }
                for &index in &factor_order {
                    order.push(members[index].1)?;
                }
                Ok(true)
            })?;
            let GraphPattern::Bgp { patterns } = count.input else {
                unreachable!("the factor plan retains its original BGP");
            };
            record_bgp_forecast(
                count.input,
                patterns,
                PlanEstimate::new(rows, peak.peak_rows, peak.columns),
                &order,
                survey,
            )?;
            record_bgp_statistics(
                dataset,
                active_dataset,
                active_graph,
                count.input,
                survey,
                account,
            )?;
            survey.record_output_bound(pattern, Some(1));
            continue;
        }
        match pattern {
            GraphPattern::Bgp { patterns } => {
                survey_bgp(dataset, active_dataset, active_graph, pattern, patterns, survey, account)?;
            }
            // The two shapes a property-function call is attached through, and therefore the
            // only place a call's driving side is in scope. The right side is pushed first so
            // the left's whole subtree is surveyed before it.
            GraphPattern::Join { left, right } => {
                if let GraphPattern::PropertyFunction(call) = &**right {
                    steps.push(Step::Call { node: right, call, left })?;
                } else {
                    steps.push(Step::BoundRight { node: pattern, left, right, graph: active_graph, optional: false })?;
                }
                steps.push(Step::Visit(left, active_graph))?;
            }
            GraphPattern::Lateral { left, right } => {
                if let GraphPattern::PropertyFunction(call) = &**right {
                    steps.push(Step::Call {
                        node: right,
                        call,
                        left,
                    })?;
                } else {
                    survey.withhold_subtree_bounds(right);
                    steps.push(Step::Visit(right, active_graph))?;
                }
                steps.push(Step::Visit(left, active_graph))?;
            }
            GraphPattern::Apply { left, right, .. } => {
                survey.withhold_subtree_bounds(right);
                steps.push(Step::Visit(right, active_graph))?;
                steps.push(Step::Visit(left, active_graph))?;
            }
            GraphPattern::Union { arms } => {
                for arm in arms.iter().rev() { steps.push(Step::Visit(arm, active_graph))?; }
            }
            GraphPattern::LeftJoin { left, right, .. } => {
                steps.push(Step::BoundRight { node: pattern, left, right, graph: active_graph, optional: true })?;
                steps.push(Step::Visit(left, active_graph))?;
            }
            GraphPattern::Minus { left, right } => {
                steps.push(Step::Visit(right, active_graph))?;
                steps.push(Step::Visit(left, active_graph))?;
            }
            GraphPattern::Filter { inner, .. }
            | GraphPattern::Extend { inner, .. }
            // `UNFOLD` predicts nothing of its own: how many rows one input row
            // expands to is a property of a composite value this walk never sees, so
            // the survey reports its inner pattern and stops — an honest under-count,
            // which is the direction this survey is documented to fail in.
            | GraphPattern::Unfold { inner, .. }
            | GraphPattern::Project { inner, .. }
            | GraphPattern::ProjectStar { inner, .. }
            | GraphPattern::Distinct { inner }
            | GraphPattern::Reduced { inner }
            | GraphPattern::Slice { inner, .. }
            | GraphPattern::OrderBy { inner, .. }
            | GraphPattern::Group { inner, .. } => {
                steps.push(Step::Visit(inner, active_graph))?;
            }
            GraphPattern::Graph { name, inner } => match name {
                NamedNodePattern::NamedNode(n) => {
                    let name = crate::convert::named_node_to_workspace_value(n, &workspace)?;
                    match addressed_graph(dataset, active_dataset, &name, &|error| account.source_error(error))? {
                        Some(graph) => steps.push(Step::Visit(inner, GraphMatch::Named(graph)))?,
                        // An empty scope: the block yields no row and its inner pattern
                        // is never evaluated, so the block's estimate is zero.
                        None => {
                            survey.record(pattern, EMPTY_SCOPE);
                            survey.record_output_bound(pattern, Some(0));
                        }
                    }
                }
                NamedNodePattern::Variable(_) => {
                    // One Any forecast is not a physical schedule for each
                    // named graph. Per-graph selectivity can flip join order.
                    survey.withhold_subtree_bounds(inner);
                    steps.push(Step::Visit(inner, GraphMatch::Any))?;
                }
            },
            // A call with nothing written before it: its driving bag is the identity table,
            // which is one row, so its whole prediction is the relation's declared bound.
            GraphPattern::PropertyFunction(call) => {
                record_call_estimate(pattern, call, &VarSchema::default(), 1, relations, survey)?;
            }
            // Leaves that hold no BGP: there is no triple-pattern join order to choose and
            // no base cardinality to probe.
            GraphPattern::Values { variables, bindings } => {
                survey.record(
                    pattern,
                    PlanEstimate::new(
                        bindings.len() as u64,
                        bindings.len() as u64,
                        variables.len() as u64,
                    ),
                );
                survey.record_output_bound(pattern, u64::try_from(bindings.len()).ok());
            }
            GraphPattern::Path { .. } | GraphPattern::Service { .. } => {}
        }
    }
    Ok(())
}

/// The estimate of a `GRAPH <name> { ... }` block whose name addresses no graph: no
/// row, and an inner pattern that is never evaluated.
const EMPTY_SCOPE: PlanEstimate = PlanEstimate::new(0, 0, 0);

/// The graph `GRAPH <name> { ... }` scopes its block to, as evaluation decides it
/// (`modifier::eval_graph`): the name's term, when it names a graph of `dataset` that
/// `active_dataset`'s named set admits. `None` is an empty scope — never the default
/// graph — whether the name is absent from the dictionary, a term that names no graph,
/// or excluded by `FROM NAMED`. Operational lookup failures preserve their original
/// source cause instead of certifying an empty scope.
///
/// # Errors
///
/// The source's typed reverse-lookup refusal.
pub(crate) fn addressed_graph<D: DatasetView>(
    dataset: &D,
    active_dataset: &ActiveDataset<D::Id>,
    name: &purrdf_core::TermValue,
    source_error: &impl Fn(D::ReadError) -> EvalError,
) -> Result<Option<D::Id>, EvalError> {
    Ok(dataset
        .term_id_by_value(name)
        .map_err(source_error)?
        .filter(|&id| dataset.has_named_graph(id) && active_dataset.named_allows(id)))
}

/// Survey one basic graph pattern — `node`, holding `patterns` — for
/// [`survey_pattern_plans`]: its join order, when it has one to choose, and its estimate.
///
/// # Errors
///
/// [`EvalError`] from compiling a pattern against the dataset.
fn survey_bgp<D: DatasetView>(
    dataset: &D,
    active_dataset: &ActiveDataset<D::Id>,
    active_graph: GraphMatch<D::Id>,
    node: &GraphPattern,
    patterns: &[TriplePattern],
    survey: &mut PlanSurvey,
    account: &crate::workspace::QueryWorkspace<D::ReadError>,
) -> Result<(), EvalError> {
    if patterns.is_empty() {
        survey.record_output_bound(node, Some(1));
        return Ok(());
    }
    survey_bgp_seeded(
        dataset,
        active_dataset,
        active_graph,
        node,
        &SeedEstimate::default(),
        survey,
        account,
    )
}

struct BgpForecast {
    schema: VarSchema,
    estimate: PlanEstimate,
    order: AdmittedVec<usize>,
}

struct BgpForecastInput<I: ViewTermId> {
    working: VarSchema,
    initial: AdmittedVec<bool>,
    compiled: Option<AdmittedVec<CompiledPattern<I>>>,
    patterns: usize,
}

fn compile_forecast_bgp<D: DatasetView>(
    dataset: &D,
    patterns: &[TriplePattern],
    seed: &SeedEstimate,
    account: &crate::workspace::QueryWorkspace<D::ReadError>,
) -> Result<BgpForecastInput<D::Id>, EvalError> {
    let workspace = account.capability();
    let working = collect_slots_admitted(patterns, Some(&seed.schema), &workspace)?;
    let seeded = !seed.schema.is_empty() || !seed.bound.is_empty() || seed.rows != 1;
    let mut initial =
        AdmittedVec::with_capacity(if seeded { working.len() } else { 0 }, &workspace)?;
    if seeded {
        for variable in working.vars() {
            initial.push_reserved(seed.bound.contains(variable));
        }
    }
    let compiled = compile_bgp_admitted(dataset, patterns, &working, account)?;
    Ok(BgpForecastInput {
        working,
        initial,
        compiled,
        patterns: patterns.len(),
    })
}

/// Price the same compiled BGP and initial bound mask that the indexed evaluator
/// orders. Only certainly-bound input columns contribute selectivity.
#[allow(
    clippy::too_many_arguments,
    reason = "the estimate mode is explicit so that no caller plans without choosing it"
)]
fn forecast_bgp<D: DatasetView>(
    estimates: Estimates,
    dataset: &D,
    active_dataset: &ActiveDataset<D::Id>,
    active_graph: GraphMatch<D::Id>,
    patterns: &[TriplePattern],
    seed: &SeedEstimate,
    cache: Option<crate::plan_cache::OrderCacheRef<'_>>,
    account: &crate::workspace::QueryWorkspace<D::ReadError>,
) -> Result<BgpForecast, EvalError> {
    let input = compile_forecast_bgp(dataset, patterns, seed, account)?;
    forecast_compiled_bgp(
        estimates,
        dataset,
        active_dataset,
        active_graph,
        &input,
        seed,
        cache,
        account,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "the estimate mode is explicit so that no caller plans without choosing it"
)]
fn forecast_compiled_bgp<D: DatasetView>(
    estimates: Estimates,
    dataset: &D,
    active_dataset: &ActiveDataset<D::Id>,
    active_graph: GraphMatch<D::Id>,
    input: &BgpForecastInput<D::Id>,
    seed: &SeedEstimate,
    cache: Option<crate::plan_cache::OrderCacheRef<'_>>,
    account: &crate::workspace::QueryWorkspace<D::ReadError>,
) -> Result<BgpForecast, EvalError> {
    let workspace = account.capability();
    let scope = active_dataset.scope_for(active_graph);
    let working = &input.working;
    let initial = input.initial.as_slice();
    let any_absent = input.compiled.is_none();
    let compiled = input.compiled.as_deref().unwrap_or(&[]);
    let preparation = if any_absent {
        None
    } else {
        forecast::prepare(
            estimates, dataset, compiled, &scope, initial, seed.rows, cache, &workspace,
        )?
    };
    if preparation.is_some() {
        dataset
            .checked_read(|_| ())
            .map_err(|error| account.source_error(error))?;
    }
    let cached = preparation.as_ref().and_then(forecast::Preparation::get);
    let order = if any_absent {
        let mut order = AdmittedVec::with_capacity(input.patterns, &workspace)?;
        for index in 0..input.patterns {
            order.push_reserved(index);
        }
        order
    } else if let Some(cached) = &cached {
        AdmittedVec::from_iter_admitted(cached.order.iter().copied(), &workspace)?
    } else {
        cost_based_order_captured(
            estimates,
            compiled,
            dataset,
            &scope,
            initial,
            preparation.as_ref().map(|preparation| &preparation.inputs),
            &workspace,
        )?
    };
    let schema = VarSchema::from_vars_admitted(
        working
            .vars()
            .iter()
            .filter(|variable| !is_blank_var(variable))
            .cloned(),
        &workspace,
    )?;
    let (rows, peak_rows) = if any_absent {
        (0, 0)
    } else if input.patterns == 0 {
        (seed.rows, seed.rows)
    } else if let Some((rows, peak)) = cached.as_ref().and_then(|cached| cached.forecast) {
        (rows, peak)
    } else {
        replay_cost_estimate_captured(
            estimates,
            compiled,
            dataset,
            &scope,
            &order,
            (initial, seed.rows),
            preparation.as_ref().map(|preparation| &preparation.inputs),
            &workspace,
        )?
    };
    if cached.is_none()
        && let Some(preparation) = &preparation
    {
        dataset
            .checked_read(|_| ())
            .map_err(|error| account.source_error(error))?;
        let retained = BgpOrder::from_admitted(
            AdmittedVec::from_iter_admitted(order.iter().copied(), &workspace)?,
            &workspace,
        )?;
        preparation.insert(retained, rows, peak_rows, &workspace)?;
    }
    let estimate = PlanEstimate::new(
        rows,
        peak_rows,
        u64::try_from(working.len()).map_err(|_| EvalError::WorkspaceBoundOverflow)?,
    );
    Ok(BgpForecast {
        schema,
        estimate,
        order,
    })
}

/// Compile through the same term/error home for forecasting and its immutable
/// evidence. An absent constant makes the complete BGP empty before statistics
/// are consulted, so no partial evidence may survive that case.
fn compile_bgp_admitted<D: DatasetView>(
    dataset: &D,
    patterns: &[TriplePattern],
    schema: &VarSchema,
    account: &crate::workspace::QueryWorkspace<D::ReadError>,
) -> Result<Option<AdmittedVec<CompiledPattern<D::Id>>>, EvalError> {
    let workspace = account.capability();
    let mut compiled = AdmittedVec::with_capacity(patterns.len(), &workspace)?;
    for pattern in patterns {
        let Some(pattern) =
            compile_pattern_admitted(pattern, schema, dataset, &workspace, &|value| {
                dataset
                    .term_id_by_value(value)
                    .map_err(|error| account.source_error(error))
            })?
        else {
            return Ok(None);
        };
        compiled.push_reserved(pattern);
    }
    Ok(Some(compiled))
}

/// Record the immutable provider inputs read by the forecast, including retained
/// unit forecasts. Re-reading metadata is valid under SnapshotStatistics' frozen
/// revision contract; it never samples execution counters. Term resolution keeps
/// the original view's admission and first-cause path, as in the forecast.
fn record_bgp_statistics<D: DatasetView>(
    dataset: &D,
    active_dataset: &ActiveDataset<D::Id>,
    active_graph: GraphMatch<D::Id>,
    node: &GraphPattern,
    survey: &mut PlanSurvey,
    account: &crate::workspace::QueryWorkspace<D::ReadError>,
) -> Result<(), EvalError> {
    let estimates = survey.input;
    if !survey.record_statistics {
        return Ok(());
    }
    let statistics = dataset.statistics();
    let certify = survey.certifies(node);
    if statistics.is_none() && !certify {
        return Ok(());
    }
    let GraphPattern::Bgp { patterns } = node else {
        unreachable!("statistics evidence receives a BGP node");
    };
    let workspace = account.capability();
    let schema = collect_slots_admitted(patterns, None, &workspace)?;
    let node_id = survey.shape.node_of(node).expect("surveyed BGP").index();
    let scope = active_dataset.scope_for(active_graph);
    let compiled = compile_bgp_admitted(dataset, patterns, &schema, account)?;
    if certify {
        let upper_bound = match &compiled {
            None => Some(0),
            Some(compiled) => dataset
                .checked_read(|view| {
                    certified_bgp_bound(view, compiled, &scope, survey.input_bound(node))
                })
                .map_err(|error| account.source_error(error))?,
        };
        survey.record_output_bound(node, upper_bound);
    }
    let (Some(compiled), Some(statistics)) = (compiled, statistics) else {
        return Ok(());
    };
    for (pattern_index, pattern) in compiled.iter().enumerate() {
        let domains = if base_cardinality(estimates, dataset, pattern, &scope) == 0 {
            [None; 3]
        } else {
            predicate_domains(dataset, pattern, &scope)
        };
        let mut record = |graph_index, graph| -> Result<(), EvalError> {
            // A ranking figure bounds the rows in neither direction, so the
            // recorded count is narrowed by counted rows and keeps its label.
            let rows = provider_cardinality(
                Estimates::Exact,
                dataset,
                pattern,
                purrdf_core::ProbePattern {
                    s: constant_of(&pattern.s),
                    p: constant_of(&pattern.p),
                    o: constant_of(&pattern.o),
                    g: graph,
                },
            );
            let arguments = format_args!(
                "#{node_id} pattern={pattern_index} graph={graph_index} source={:?} revision={} row-input={rows:?} subject-domain={:?} object-domain={:?}",
                statistics.source(),
                statistics.fingerprint(),
                domains[0],
                domains[2]
            );
            let bytes = crate::workspace::display_len(&arguments)?;
            let allocation = workspace
                .charge(u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
            let text = crate::workspace::format_exact(&arguments, bytes, "planner statistics")?;
            survey.statistics.push(text, allocation)
        };
        match &scope {
            GraphScope::One(graph) => record(0, *graph)?,
            GraphScope::Merge(graphs) => {
                for (index, &graph) in graphs.iter().enumerate() {
                    record(index, GraphMatch::Named(graph))?;
                }
            }
        }
    }
    Ok(())
}

/// For each input row, a BGP can emit at most one row per matching
/// candidate combination. Constants constrain that combination, while slots
/// (including repeated or initially bound ones) can only reject candidates.
/// Summing constituent graph counts also bounds a deduplicated FROM merge.
/// Ask the statistics provider only. Do not fall back to draining candidate
/// streams on views without statistics.
fn certified_bgp_bound<D: DatasetView>(
    dataset: &D,
    compiled: &[CompiledPattern<D::Id>],
    scope: &GraphScope<D::Id>,
    seed: Option<u64>,
) -> Option<u64> {
    if compiled.is_empty() {
        return seed;
    }
    if seed == Some(0) || matches!(scope, GraphScope::Merge(graphs) if graphs.is_empty()) {
        return Some(0);
    }
    let statistics = dataset.statistics()?;
    compiled.iter().fold(seed, |bound, pattern| {
        if bound == Some(0) {
            return bound;
        }
        let count = |graph| {
            let mut probe = purrdf_core::ProbePattern {
                s: constant_of(&pattern.s),
                p: constant_of(&pattern.p),
                o: constant_of(&pattern.o),
                g: graph,
            };
            if let Some(count) = statistics.pattern(probe) {
                return Some(count.value);
            }
            // A provider may not track the predicate/object pair. Loosening
            // the restriction preserves the guarantee of any returned count.
            if probe.o.take().is_some()
                && let Some(count) = statistics.pattern(probe)
            {
                return Some(count.value);
            }
            probe.p.take()?;
            statistics.pattern(probe).map(|count| count.value)
        };
        let candidates = match scope {
            GraphScope::One(graph) => count(*graph),
            GraphScope::Merge(graphs) => graphs.iter().try_fold(0_u64, |total, &graph| {
                total.checked_add(count(GraphMatch::Named(graph))?)
            }),
        };
        CertifiedBounds::product(bound, candidates)
    })
}

/// Record a BGP's forecast under its selected positive driver's bindings.
fn survey_bgp_seeded<D: DatasetView>(
    dataset: &D,
    active_dataset: &ActiveDataset<D::Id>,
    active_graph: GraphMatch<D::Id>,
    node: &GraphPattern,
    seed: &SeedEstimate,
    survey: &mut PlanSurvey,
    account: &crate::workspace::QueryWorkspace<D::ReadError>,
) -> Result<(), EvalError> {
    let GraphPattern::Bgp { patterns } = node else {
        unreachable!("BGP survey receives a BGP node");
    };
    let BgpForecast {
        estimate, order, ..
    } = forecast_bgp(
        survey.input,
        dataset,
        active_dataset,
        active_graph,
        patterns,
        seed,
        None,
        account,
    )?;
    record_bgp_forecast(node, patterns, estimate, &order, survey)?;
    record_bgp_statistics(dataset, active_dataset, active_graph, node, survey, account)?;
    Ok(())
}

/// Record a forecast and its selected order through the same provenance home,
/// whether just computed from a seed or retained from the unit forecast.
fn record_bgp_forecast(
    node: &GraphPattern,
    patterns: &[TriplePattern],
    estimate: PlanEstimate,
    order: &[usize],
    survey: &mut PlanSurvey,
) -> Result<(), EvalError> {
    if patterns.len() >= 2 {
        for &i in order {
            let (text, allocation) = triple_pattern_text_admitted(&patterns[i], &survey.workspace)?;
            survey.orders.push(text, allocation)?;
        }
    }
    survey.record(node, estimate);
    Ok(())
}

/// Record the survey's prediction for one property-function node, keyed by that node's
/// address exactly as a basic graph pattern's is.
///
/// See [`survey_pattern_plans`] for the composition rule this implements.
///
/// # Errors
///
/// [`EvalError::Function`] if the resolved relation's declaration methods (`arity`,
/// `rows_per_invocation`) panic — read through
/// [`crate::property_fn::declaration_contained`] exactly as every other reader of a
/// `dyn PropertyFunction` declaration is, since this walk runs at prepare/explain time
/// over caller-injected host code just as the feasibility pass does.
fn record_call_estimate(
    node: &GraphPattern,
    call: &PropertyFunctionCall,
    bound: &VarSchema,
    driving_rows: u64,
    relations: &crate::property_fn::PropertyFunctionRegistry<'_>,
    survey: &mut PlanSurvey,
) -> Result<(), EvalError> {
    let Some(relation) = relations.resolve(&call.iri) else {
        return Ok(());
    };
    let mut storage = crate::workspace::LexicalFrame::new(&survey.workspace);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut storage);
    let mode = crate::property_fn_plan::invocation_mode_with_memory(
        call,
        &|variable| bound.contains(variable),
        &mut memory,
    )
    .map_err(|error| {
        memory
            .admission_mut()
            .storage_error(error, "property invocation forecast")
    })?;
    let rows_per_invocation =
        crate::property_fn::declaration_contained(&call.iri, "row bound", || {
            relation.rows_per_invocation(mode)
        })?;
    let rows = rows_per_invocation.saturating_mul(driving_rows);
    let arity = crate::property_fn::declaration_contained(&call.iri, "arity", || relation.arity())?;
    // The positions the relation fills on every row it emits. Never zero, so a declared
    // bound cannot be denominated out of a cell ceiling; saturating, because a `usize`
    // arity beyond `u64` is already past any ceiling a caller can express.
    let columns = u64::try_from(arity.total()).unwrap_or(u64::MAX).max(1);
    survey.record(node, PlanEstimate::new(rows, rows, columns));
    Ok(())
}

/// The row count this walk predicts for `pattern`, when it predicts one at all.
///
/// A direct estimate is the answer. Otherwise follow cardinality-preserving
/// wrappers and a LATERAL chain's driven side. Modifiers that can alter the bag
/// keep this a heuristic; the live ceiling remains authoritative. The walk is
/// iterative so a chain of any length costs no machine stack.
fn predicted_rows(pattern: &GraphPattern, survey: &PlanSurvey) -> Option<u64> {
    let mut pattern = pattern;
    loop {
        if let Some(estimate) = survey.estimate_of(pattern) {
            return Some(estimate.rows);
        }
        match pattern {
            GraphPattern::Lateral { right, .. } => pattern = right,
            GraphPattern::Filter { inner, .. }
            | GraphPattern::Extend { inner, .. }
            | GraphPattern::Unfold { inner, .. }
            | GraphPattern::Project { inner, .. }
            | GraphPattern::ProjectStar { inner, .. }
            | GraphPattern::Distinct { inner }
            | GraphPattern::Reduced { inner }
            | GraphPattern::Slice { inner, .. }
            | GraphPattern::OrderBy { inner, .. } => pattern = inner,
            _ => return None,
        }
    }
}

/// Replay the selected `order` with relation-local join domains, returning the
/// predicted output size and peak. Order selection uses a cheap global-domain
/// heuristic; admission calibrates each slot against the relations that actually
/// introduce it. Unrelated interned terms must not make a disconnected product
/// appear arbitrarily cheap.
///
/// The subset DP and greedy search share this one admission replay, so their
/// selected orders are priced by the same law without adding index scans to
/// every search transition.
///
/// Saturating `f64`-to-`u64` conversion: Rust's `as` cast saturates rather than wrapping,
/// so an estimate beyond `u64::MAX` becomes `u64::MAX` and a negative one — which the
/// model cannot produce, every factor being non-negative — would become zero.
#[cfg(test)]
fn replay_cost_estimate_from_admitted<D: DatasetView>(
    compiled: &[CompiledPattern<D::Id>],
    dataset: &D,
    scope: &GraphScope<D::Id>,
    order: &[usize],
    initial: &[bool],
    driving_rows: u64,
    workspace: &crate::WorkspaceCapability,
) -> Result<(u64, u64), EvalError> {
    replay_cost_estimate_captured(
        Estimates::Exact,
        compiled,
        dataset,
        scope,
        order,
        (initial, driving_rows),
        None,
        workspace,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "the estimate mode is explicit so that no caller plans without choosing it"
)]
fn replay_cost_estimate_captured<D: DatasetView>(
    estimates: Estimates,
    compiled: &[CompiledPattern<D::Id>],
    dataset: &D,
    scope: &GraphScope<D::Id>,
    order: &[usize],
    (initial, driving_rows): (&[bool], u64),
    inputs: Option<&forecast::PhysicalInputs<D::Id>>,
    workspace: &crate::WorkspaceCapability,
) -> Result<(u64, u64), EvalError> {
    let base = match inputs {
        None => cardinality_base(estimates, compiled, dataset, scope, workspace)?,
        Some(inputs) => AdmittedVec::from_iter_admitted(
            compiled.iter().enumerate().map(|(index, pattern)| {
                base_cardinality_captured(estimates, dataset, pattern, scope, Some(&inputs[index]))
                    as f64
            }),
            workspace,
        )?,
    };
    let known = pattern_domains(compiled, dataset, scope, base.iter().copied(), workspace)?;
    let t = dataset.join_domain_size().max(1) as f64;
    let columns = cost_columns(compiled, workspace)?;
    let precision = Binary64Scope::enter();
    let ops = precision.ops();
    let mut bound = cost_bound_mask(initial, columns, workspace)?;
    let mut domains = cost_domain_mask(&bound, t, workspace)?;
    let mut running = driving_rows as f64;
    let mut peak = if compiled.is_empty() {
        running
    } else {
        0.0_f64
    };
    for &index in order {
        let current = axis_domains(
            known.as_deref().map(|values| &values[index]),
            base[index],
            base[index].min(t).max(1.0),
        );
        let divisor = join_divisor(
            ops,
            &compiled[index],
            &bound,
            Some(&domains),
            current,
            t,
            workspace,
        )?;
        running = step_size_by_divisor(ops, running, base[index], divisor);
        peak = peak.max(running);
        extend_cost_domains(&compiled[index], domains.as_mut_slice(), current, workspace)?;
        mark_bound_admitted(&compiled[index], bound.as_mut_slice(), workspace)?;
    }
    Ok((running as u64, peak as u64))
}

/// One BGP's real columns, retained when many occurrences share its layout.
struct BgpProjection {
    schema: crate::solution::SharedSchema,
    keep: AdmittedVec<usize>,
    has_blanks: bool,
}

impl BgpProjection {
    /// Record real columns in working order for every occurrence of this layout.
    fn new_admitted(
        working: &VarSchema,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        let mut keep = AdmittedVec::new(workspace);
        for (column, variable) in working.vars().iter().enumerate() {
            if !is_blank_var(variable) {
                keep.push(column)?;
            }
        }
        let has_blanks = keep.len() != working.len();
        let schema = if has_blanks {
            VarSchema::from_vars_admitted(
                keep.iter().map(|&column| working.vars()[column].clone()),
                workspace,
            )?
            .shared_admitted(workspace)?
        } else {
            working.clone().shared_admitted(workspace)?
        };
        Ok(Self {
            schema,
            keep,
            has_blanks,
        })
    }

    /// Rows cover the full working layout. Reuse them when no blank slot is hidden,
    /// otherwise select exactly the retained columns without changing the bag.
    fn apply<I: ViewTermId>(
        &self,
        rows: AdmittedVec<RetainedRow<I>>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<SolutionSeq<I>, EvalError> {
        let rows = if self.has_blanks {
            let mut projected = RowsBuilder::new(workspace);
            for row in rows {
                let visible = RetainedRow::from_cells(
                    self.keep.len(),
                    self.keep.iter().map(|&column| row[column]),
                    workspace,
                )?;
                projected.push_row(visible.with_evidence_from(&row, workspace)?)?;
            }
            projected.finish()?
        } else {
            RowsBuilder::from_storage(rows, workspace).finish()?
        };
        Ok(SolutionSeq {
            schema: self.schema.clone(),
            rows,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::ScratchInterner;
    use purrdf_core::TermBox;
    use purrdf_core::{RdfDataset, RdfDatasetBuilder, RdfLiteral, TermValue};
    use purrdf_sparql_algebra::Child;
    use purrdf_sparql_algebra::{Literal, NamedNode};

    /// A small graph:
    ///   :alice :knows :bob ; :name "Alice" .
    ///   :bob   :knows :carol .
    ///   :carol :knows :alice .
    fn social_graph() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let knows = b.intern_iri("http://ex/knows").unwrap();
        let name = b.intern_iri("http://ex/name").unwrap();
        let alice = b.intern_iri("http://ex/alice").unwrap();
        let bob = b.intern_iri("http://ex/bob").unwrap();
        let carol = b.intern_iri("http://ex/carol").unwrap();
        let alice_name = b.intern_literal(RdfLiteral::simple("Alice")).unwrap();
        b.push_quad(alice, knows, bob, None).unwrap();
        b.push_quad(bob, knows, carol, None).unwrap();
        b.push_quad(carol, knows, alice, None).unwrap();
        b.push_quad(alice, name, alice_name, None).unwrap();
        b.freeze().expect("freeze")
    }

    fn var_pos(name: &str) -> TermPattern {
        TermPattern::Variable(Variable::new(name))
    }

    fn iri_pos(iri: &str) -> TermPattern {
        TermPattern::NamedNode(NamedNode::new_unchecked(iri))
    }

    fn pred(iri: &str) -> NamedNodePattern {
        NamedNodePattern::NamedNode(NamedNode::new_unchecked(iri))
    }

    fn triple(s: TermPattern, p: NamedNodePattern, o: TermPattern) -> TriplePattern {
        TriplePattern {
            subject: s,
            predicate: p,
            object: o,
        }
    }

    /// Run a BGP over `ds` and materialize each row's bindings for the given
    /// variables as `TermValue`s, sorted for order-insensitive comparison.
    fn run<D: DatasetView<Id = TermId, ReadError = core::convert::Infallible> + Sync>(
        ds: &D,
        patterns: &[TriplePattern],
        vars: &[&str],
    ) -> Vec<Vec<Option<TermValue>>> {
        let ctx = EvalCtx::new(ds);
        let seq = eval_bgp(patterns, &ctx).expect("bgp");
        let cols: Vec<usize> = vars
            .iter()
            .map(|v| {
                seq.schema
                    .index_of(&Variable::new(*v))
                    .expect("var present")
            })
            .collect();
        let scratch = ScratchInterner::default();
        let mut out: Vec<Vec<Option<TermValue>>> = seq
            .rows
            .iter()
            .map(|row| {
                cols.iter()
                    .map(|&c| row[c].map(|t| scratch.value_of(ds, t)))
                    .collect()
            })
            .collect();
        // TermValue is not Ord; sort by a stable Debug key for order-insensitive
        // comparison of the (unordered) solution multiset.
        out.sort_by_key(|row| format!("{row:?}"));
        out
    }

    fn iri_val(iri: &str) -> Option<TermValue> {
        Some(TermValue::Iri(iri.to_owned()))
    }

    #[test]
    fn single_pattern_one_variable() {
        let ds = social_graph();
        // SELECT ?o WHERE { :alice :knows ?o }
        let patterns = [triple(
            iri_pos("http://ex/alice"),
            pred("http://ex/knows"),
            var_pos("o"),
        )];
        let rows = run(&ds, &patterns, &["o"]);
        assert_eq!(rows, vec![vec![iri_val("http://ex/bob")]]);
    }

    #[test]
    fn single_pattern_two_variables_enumerates_all_quads() {
        let ds = social_graph();
        // { ?s :knows ?o }  → all three knows-edges.
        let patterns = [triple(var_pos("s"), pred("http://ex/knows"), var_pos("o"))];
        let rows = run(&ds, &patterns, &["s", "o"]);
        assert_eq!(
            rows,
            vec![
                vec![iri_val("http://ex/alice"), iri_val("http://ex/bob")],
                vec![iri_val("http://ex/bob"), iri_val("http://ex/carol")],
                vec![iri_val("http://ex/carol"), iri_val("http://ex/alice")],
            ]
        );
    }

    #[test]
    fn two_pattern_join_on_shared_variable() {
        let ds = social_graph();
        // { ?a :knows ?b . ?b :knows ?c }  — friends-of-friends.
        let patterns = [
            triple(var_pos("a"), pred("http://ex/knows"), var_pos("b")),
            triple(var_pos("b"), pred("http://ex/knows"), var_pos("c")),
        ];
        let rows = run(&ds, &patterns, &["a", "b", "c"]);
        assert_eq!(
            rows,
            vec![
                vec![
                    iri_val("http://ex/alice"),
                    iri_val("http://ex/bob"),
                    iri_val("http://ex/carol")
                ],
                vec![
                    iri_val("http://ex/bob"),
                    iri_val("http://ex/carol"),
                    iri_val("http://ex/alice")
                ],
                vec![
                    iri_val("http://ex/carol"),
                    iri_val("http://ex/alice"),
                    iri_val("http://ex/bob")
                ],
            ]
        );
    }

    #[test]
    fn absent_constant_yields_empty() {
        let ds = social_graph();
        // :nobody is not in the graph → the constant resolves to absent → empty.
        let patterns = [triple(
            iri_pos("http://ex/nobody"),
            pred("http://ex/knows"),
            var_pos("o"),
        )];
        let rows = run(&ds, &patterns, &["o"]);
        assert_eq!(rows, [] as [Vec<Option<TermValue>>; 0]);
    }

    #[test]
    fn repeated_variable_requires_self_loop() {
        // A graph with one genuine self-loop and one non-loop edge.
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://ex/p").unwrap();
        let x = b.intern_iri("http://ex/x").unwrap();
        let y = b.intern_iri("http://ex/y").unwrap();
        b.push_quad(x, p, x, None).unwrap(); // self-loop
        b.push_quad(x, p, y, None).unwrap(); // not a loop
        let ds = b.freeze().expect("freeze");

        // { ?v :p ?v } matches only the self-loop.
        let patterns = [triple(var_pos("v"), pred("http://ex/p"), var_pos("v"))];
        let rows = run(&ds, &patterns, &["v"]);
        assert_eq!(rows, vec![vec![iri_val("http://ex/x")]]);
    }

    #[test]
    fn literal_object_constant_matches() {
        let ds = social_graph();
        // { ?s :name "Alice" } → alice.
        let lit = TermPattern::Literal(Literal::new_simple("Alice"));
        let patterns = [triple(var_pos("s"), pred("http://ex/name"), lit)];
        let rows = run(&ds, &patterns, &["s"]);
        assert_eq!(rows, vec![vec![iri_val("http://ex/alice")]]);
    }

    #[test]
    fn blank_node_acts_as_a_variable_and_is_projected_out() {
        let ds = social_graph();
        // { _:b :knows ?o } — the blank is an anonymous variable; it matches every
        // knows-subject, and is NOT exposed as a column.
        let patterns = [triple(
            TermPattern::BlankNode(purrdf_sparql_algebra::BlankNode::new("b")),
            pred("http://ex/knows"),
            var_pos("o"),
        )];
        let ctx = EvalCtx::new(&ds);
        let seq = eval_bgp(&patterns, &ctx).expect("bgp");
        // Only ?o is a real column; the blank slot was projected away.
        assert_eq!(seq.schema.vars(), &[Variable::new("o")]);
        assert_eq!(seq.len(), 3); // three knows-edges, one row each.
    }

    // ---- RDF 1.2 reification layer -----------------------------------------

    /// A dataset with one quoted statement `:alice :age 42` reified by `:r1`, which
    /// carries two annotations:
    ///   :r1 rdf:reifies <<( :alice :age 42 )>> .
    ///   :r1 :confidence "high" .
    ///   :r1 :source     :census .
    /// The reified statement itself is NOT asserted as a plain quad (the only quads
    /// table content is one unrelated `:bob :age 7` triple), proving the layer is read
    /// from the side-tables, not from `quads`.
    fn reified_graph() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let age = b.intern_iri("http://ex/age").unwrap();
        let alice = b.intern_iri("http://ex/alice").unwrap();
        let bob = b.intern_iri("http://ex/bob").unwrap();
        let forty_two = b
            .intern_literal(RdfLiteral::typed(
                "42",
                "http://www.w3.org/2001/XMLSchema#integer",
            ))
            .unwrap();
        let seven = b
            .intern_literal(RdfLiteral::typed(
                "7",
                "http://www.w3.org/2001/XMLSchema#integer",
            ))
            .unwrap();
        let statement = b.intern_triple(alice, age, forty_two).unwrap();
        let r1 = b.intern_iri("http://ex/r1").unwrap();
        let reifies = b
            .intern_iri("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies")
            .unwrap();
        let confidence = b.intern_iri("http://ex/confidence").unwrap();
        let source = b.intern_iri("http://ex/source").unwrap();
        let high = b.intern_literal(RdfLiteral::simple("high")).unwrap();
        let census = b.intern_iri("http://ex/census").unwrap();

        // The interned `reifies` id is the virtual predicate; keep it referenced.
        let _ = reifies;
        // One unrelated asserted quad to prove the reified statement is NOT in `quads`.
        b.push_quad(bob, age, seven, None).unwrap();
        b.push_reifier(r1, statement).unwrap();
        b.push_annotation(r1, confidence, high).unwrap();
        b.push_annotation(r1, source, census).unwrap();
        b.freeze().expect("freeze")
    }

    fn int_val(lex: &str) -> Option<TermValue> {
        Some(TermValue::Literal {
            lexical_form: lex.to_owned(),
            datatype: "http://www.w3.org/2001/XMLSchema#integer".to_owned(),
            language: None,
            direction: None,
        })
    }

    fn str_val(lex: &str) -> Option<TermValue> {
        Some(TermValue::Literal {
            lexical_form: lex.to_owned(),
            datatype: "http://www.w3.org/2001/XMLSchema#string".to_owned(),
            language: None,
            direction: None,
        })
    }

    /// A predicate-position variable.
    fn pred_var(name: &str) -> NamedNodePattern {
        NamedNodePattern::Variable(Variable::new(name))
    }

    /// A nested quoted-triple object pattern `<<( s p o )>>`.
    fn triple_obj(s: TermPattern, p: NamedNodePattern, o: TermPattern) -> TermPattern {
        TermPattern::Triple(Child::new(TriplePattern {
            subject: s,
            predicate: p,
            object: o,
        }))
    }

    /// `?r rdf:reifies <<( ?s ?p ?o )>>` binds the reifier and the inner s/p/o from the
    /// reifier side-table — the reified statement is not in `quads`.
    #[test]
    fn reifies_pattern_binds_reifier_and_inner_variables() {
        let ds = reified_graph();
        let patterns = [triple(
            var_pos("r"),
            pred("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
            triple_obj(var_pos("s"), pred_var("p"), var_pos("o")),
        )];
        let rows = run(&ds, &patterns, &["r", "s", "p", "o"]);
        assert_eq!(
            rows,
            vec![vec![
                iri_val("http://ex/r1"),
                iri_val("http://ex/alice"),
                iri_val("http://ex/age"),
                int_val("42"),
            ]]
        );
    }

    /// `?r rdf:reifies <<( :alice :age ?o )>>` — partially-ground inner pattern still
    /// binds `?r` and the free inner `?o`, and the ground inner positions filter.
    #[test]
    fn reifies_pattern_with_partly_ground_inner() {
        let ds = reified_graph();
        let patterns = [triple(
            var_pos("r"),
            pred("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
            triple_obj(
                iri_pos("http://ex/alice"),
                pred("http://ex/age"),
                var_pos("o"),
            ),
        )];
        let rows = run(&ds, &patterns, &["r", "o"]);
        assert_eq!(rows, vec![vec![iri_val("http://ex/r1"), int_val("42")]]);
    }

    /// A non-matching ground inner position yields no rows (the statement is
    /// `:alice :age 42`, not `:alice :age 99`).
    #[test]
    fn reifies_pattern_inner_mismatch_is_empty() {
        let ds = reified_graph();
        let patterns = [triple(
            var_pos("r"),
            pred("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
            triple_obj(
                iri_pos("http://ex/alice"),
                pred("http://ex/age"),
                TermPattern::Literal(Literal::new_typed(
                    "99",
                    NamedNode::new_unchecked("http://www.w3.org/2001/XMLSchema#integer"),
                )),
            ),
        )];
        let rows = run(&ds, &patterns, &["r"]);
        assert_eq!(rows, [] as [Vec<Option<TermValue>>; 0]);
    }

    /// A fully-open pattern `?r ?ap ?av` enumerates EVERY triple visible to the BGP:
    /// the one asserted quad, the virtual `rdf:reifies` edge, and both annotation rows.
    /// The reification layer is fully folded into ordinary BGP matching.
    #[test]
    fn open_pattern_enumerates_assertions_reifies_edge_and_annotations() {
        let ds = reified_graph();
        let patterns = [triple(var_pos("r"), pred_var("ap"), var_pos("av"))];
        let rows = run(&ds, &patterns, &["r", "ap", "av"]);
        let reifies = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";
        // Rows are sorted by their Debug string for order-insensitive comparison, so
        // the expected order follows that key: bob < r1/confidence < r1/reifies <
        // r1/source.
        assert_eq!(
            rows,
            vec![
                // The asserted plain quad.
                vec![
                    iri_val("http://ex/bob"),
                    iri_val("http://ex/age"),
                    int_val("7"),
                ],
                // Annotation rows of :r1 (confidence, source sort before reifies under
                // the Debug-string key: "http://ex/…" < "http://www.…").
                vec![
                    iri_val("http://ex/r1"),
                    iri_val("http://ex/confidence"),
                    str_val("high"),
                ],
                vec![
                    iri_val("http://ex/r1"),
                    iri_val("http://ex/source"),
                    iri_val("http://ex/census"),
                ],
                // The virtual rdf:reifies edge (object is the quoted statement).
                vec![
                    iri_val("http://ex/r1"),
                    iri_val(reifies),
                    Some(TermValue::Triple {
                        s: TermBox::new(TermValue::Iri("http://ex/alice".to_owned())),
                        p: TermBox::new(TermValue::Iri("http://ex/age".to_owned())),
                        o: TermBox::new(TermValue::Literal {
                            lexical_form: "42".to_owned(),
                            datatype: "http://www.w3.org/2001/XMLSchema#integer".to_owned(),
                            language: None,
                            direction: None,
                        }),
                    }),
                ],
            ]
        );
    }

    /// An annotation pattern with a bound annotation predicate `?r :confidence ?v`
    /// binds only the annotation rows of that predicate (here, one).
    #[test]
    fn annotation_pattern_bound_predicate() {
        let ds = reified_graph();
        let patterns = [triple(
            var_pos("r"),
            pred("http://ex/confidence"),
            var_pos("v"),
        )];
        let rows = run(&ds, &patterns, &["r", "v"]);
        assert_eq!(rows, vec![vec![iri_val("http://ex/r1"), str_val("high")]]);
    }

    /// A bound-subject annotation pattern `:r1 :confidence ?v` indexes straight to the
    /// reifier's annotation run via `annotations_of`.
    #[test]
    fn annotation_pattern_bound_subject_indexes() {
        let ds = reified_graph();
        let patterns = [triple(
            iri_pos("http://ex/r1"),
            pred("http://ex/confidence"),
            var_pos("v"),
        )];
        let rows = run(&ds, &patterns, &["v"]);
        assert_eq!(rows, vec![vec![str_val("high")]]);
    }

    /// Joining the two layers: find the confidence of every age-statement reifier.
    /// `?r rdf:reifies <<( ?s :age ?age )>> . ?r :confidence ?c`
    #[test]
    fn join_reifier_to_its_annotation() {
        let ds = reified_graph();
        let patterns = [
            triple(
                var_pos("r"),
                pred("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
                triple_obj(var_pos("s"), pred("http://ex/age"), var_pos("age")),
            ),
            triple(var_pos("r"), pred("http://ex/confidence"), var_pos("c")),
        ];
        let rows = run(&ds, &patterns, &["s", "age", "c"]);
        assert_eq!(
            rows,
            vec![vec![
                iri_val("http://ex/alice"),
                int_val("42"),
                str_val("high"),
            ]]
        );
    }

    /// A repeated inner variable `<<( ?x :age ?x )>>` enforces consistency: the only
    /// reified statement is `:alice :age 42`, where subject ≠ object, so it is rejected.
    #[test]
    fn reifies_pattern_repeated_inner_variable_enforced() {
        let ds = reified_graph();
        let patterns = [triple(
            var_pos("r"),
            pred("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
            triple_obj(var_pos("x"), pred("http://ex/age"), var_pos("x")),
        )];
        let rows = run(&ds, &patterns, &["r", "x"]);
        assert_eq!(rows, [] as [Vec<Option<TermValue>>; 0]);
    }

    /// A dataset with no reifiers never interns `rdf:reifies`, so a reifies-pattern
    /// query returns empty without panicking (the `None` reifies-id branch).
    #[test]
    fn reifies_pattern_on_plain_graph_is_empty() {
        let ds = social_graph();
        let patterns = [triple(
            var_pos("r"),
            pred("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
            triple_obj(var_pos("s"), pred_var("p"), var_pos("o")),
        )];
        let rows = run(&ds, &patterns, &["r"]);
        assert_eq!(rows, [] as [Vec<Option<TermValue>>; 0]);
    }

    // ---- cost_based_order --------------------------------------------------

    fn cp(s: Pos, p: Pos, o: Pos) -> CompiledPattern {
        CompiledPattern { s, p, o }
    }

    #[test]
    fn structural_statistics_survive_missing_statement_refinement() {
        let dataset = reified_graph();
        let predicate = dataset
            .term_id_by_value(&TermValue::iri(purrdf_iri::vocab::rdf::REIFIES))
            .unwrap()
            .unwrap();
        let pattern = cp(
            Pos::Slot(0),
            Pos::Bound(predicate),
            Pos::Triple(
                Box::new(TriplePos {
                    s: Pos::Slot(1),
                    p: Pos::Slot(2),
                    o: Pos::Slot(3),
                })
                .into(),
            ),
        );
        let probe = purrdf_core::ProbePattern {
            s: None,
            p: Some(predicate),
            o: None,
            g: GraphMatch::Default,
        };
        let mut input = forecast::physical_input(Estimates::Exact, &*dataset, &pattern, probe.g);
        assert!(input.statements.is_some());
        for statements in [input.statements, None] {
            input.statements = statements;
            let count = provider_cardinality_captured(
                Estimates::Exact,
                &*dataset,
                &pattern,
                probe,
                Some(&input),
            )
            .expect("the source supplied a structural count");
            assert_eq!(count.value, 1);
            assert_eq!(count.accuracy, purrdf_core::StatisticsAccuracy::UpperBound);
        }
    }

    /// Plan a hand-built BGP over `ds` (default-graph scope `Any`, so estimates equal
    /// the full per-pattern counts of these single-graph fixtures).
    fn plan(ds: &RdfDataset, compiled: &[CompiledPattern]) -> Vec<usize> {
        cost_based_order(compiled, ds, &GraphScope::One(GraphMatch::Any))
    }

    /// Replay an order through the cost model and return its total estimated cost (the
    /// sum of intermediate sizes) — the objective the planner minimises.
    fn order_cost(
        compiled: &[CompiledPattern],
        order: &[usize],
        base: &[f64],
        t: f64,
        n_cols: usize,
    ) -> f64 {
        let precision = Binary64Scope::enter();
        let ops = precision.ops();
        let mut bound = vec![false; n_cols];
        let mut running = 1.0f64;
        let mut total = 0.0f64;
        for (k, &i) in order.iter().enumerate() {
            let joins = if k == 0 {
                0
            } else {
                join_positions(&compiled[i], &bound)
            };
            running = step_size(ops, running, base[i], joins, t);
            total = ops.add(total, running);
            mark_bound(&compiled[i], &mut bound);
        }
        total
    }

    /// Interned ids of a deliberately skewed graph: `:hot` links the hub to 20 leaves,
    /// `:mid` to 5, `:rare` to 1 — so the per-predicate cardinalities are 20 / 5 / 1.
    struct Skewed {
        ds: Arc<RdfDataset>,
        hot: TermId,
        mid: TermId,
        rare: TermId,
        hub: TermId,
    }

    fn skewed_graph(shared_object: bool) -> Skewed {
        let mut b = RdfDatasetBuilder::new();
        let hot = b.intern_iri("http://ex/hot").unwrap();
        let mid = b.intern_iri("http://ex/mid").unwrap();
        let rare = b.intern_iri("http://ex/rare").unwrap();
        let hub = b.intern_iri("http://ex/hub").unwrap();
        for i in 0..20 {
            let leaf = b.intern_iri(&format!("http://ex/hot{i}")).unwrap();
            b.push_quad(hub, hot, leaf, None).unwrap();
        }
        for i in 0..5 {
            let leaf = b.intern_iri(&format!("http://ex/mid{i}")).unwrap();
            b.push_quad(hub, mid, leaf, None).unwrap();
        }
        let only = b
            .intern_iri(if shared_object {
                "http://ex/hot0"
            } else {
                "http://ex/rare0"
            })
            .unwrap();
        b.push_quad(hub, rare, only, None).unwrap();
        Skewed {
            ds: b.freeze().expect("freeze"),
            hot,
            mid,
            rare,
            hub,
        }
    }

    /// Reordering the *source* order of a BGP never changes its result multiset:
    /// `Pos::Slot` is an absolute column index, so the join is commutative.
    #[test]
    fn reordering_source_patterns_preserves_results() {
        let ds = social_graph();
        // A 3-cycle: { ?a :knows ?b . ?b :knows ?c . ?c :knows ?a } → the 3 rotations.
        let p0 = triple(var_pos("a"), pred("http://ex/knows"), var_pos("b"));
        let p1 = triple(var_pos("b"), pred("http://ex/knows"), var_pos("c"));
        let p2 = triple(var_pos("c"), pred("http://ex/knows"), var_pos("a"));

        let forward = run(&ds, &[p0.clone(), p1.clone(), p2.clone()], &["a", "b", "c"]);
        let reversed = run(&ds, &[p2, p1, p0], &["a", "b", "c"]);

        assert_eq!(forward.len(), 3);
        assert_eq!(forward, reversed);
    }

    /// The core cost-based win: with all three patterns equally constrained
    /// *structurally* (one bound predicate each — the old heuristic would tie them and
    /// keep source order `[0, 1, 2]`), the planner orders by REAL cardinality, seeding
    /// with the lowest-cardinality predicate and ascending from there.
    #[test]
    fn cost_order_seeds_with_lowest_cardinality_pattern() {
        let g = skewed_graph(false);
        // All three share ?s (col 0). Cardinalities: hot 20, mid 5, rare 1.
        let p0 = cp(Pos::Slot(0), Pos::Bound(g.hot), Pos::Slot(1)); // 20
        let p1 = cp(Pos::Slot(0), Pos::Bound(g.mid), Pos::Slot(2)); // 5
        let p2 = cp(Pos::Slot(0), Pos::Bound(g.rare), Pos::Slot(3)); // 1
        assert_eq!(plan(&g.ds, &[p0, p1, p2]), vec![2, 1, 0]);
    }

    /// The no-cross-product invariant: once the seed binds a variable, a *connected*
    /// pattern is scheduled before a *disconnected* one even when the disconnected one
    /// has the lower base cardinality.
    #[test]
    fn connectivity_keeps_connected_before_disconnected() {
        let g = skewed_graph(false);
        // P0 seeds (rare, card 1) and binds ?b = col 0.
        let p0 = cp(Pos::Bound(g.hub), Pos::Bound(g.rare), Pos::Slot(0));
        // P1 (hot, card 20) is connected via ?b.
        let p1 = cp(Pos::Slot(0), Pos::Bound(g.hot), Pos::Slot(1));
        // P2 (mid, card 5) is disconnected — lower base than P1, but cut off.
        let p2 = cp(Pos::Slot(2), Pos::Bound(g.mid), Pos::Slot(3));

        let compiled = [p0, p1, p2];
        let fallback = HostCost::over(&g, false);
        let legacy = cost_based_order(&compiled, &fallback, &GraphScope::One(GraphMatch::Any));
        assert_eq!(legacy, [0, 1, 2]);
        // Richer statistics may select another component's seed. The invariant
        // applies at every prefix, independently of which component seeds first.
        let variables: [&[usize]; 3] = [&[0], &[0, 1], &[2, 3]];
        for order in [plan(&g.ds, &compiled), legacy] {
            let mut bound = [false; 4];
            let mut scheduled = [false; 3];
            for chosen in order {
                let connected = |index: usize| variables[index].iter().any(|&column| bound[column]);
                if (0..3).any(|index| !scheduled[index] && connected(index)) {
                    assert!(
                        connected(chosen),
                        "a connected pattern must precede a disconnected one"
                    );
                }
                for &column in variables[chosen] {
                    bound[column] = true;
                }
                scheduled[chosen] = true;
            }
            assert!(scheduled.into_iter().all(|scheduled| scheduled));
        }
    }

    /// A fully disconnected BGP still yields a complete, valid permutation
    /// (lowest-cardinality first), without panicking.
    #[test]
    fn disconnected_bgp_yields_a_valid_permutation() {
        let g = skewed_graph(false);
        let p0 = cp(Pos::Slot(0), Pos::Bound(g.hot), Pos::Slot(1)); // 20
        let p1 = cp(Pos::Slot(2), Pos::Bound(g.rare), Pos::Slot(3)); // 1, disconnected
        let order = plan(&g.ds, &[p0, p1]);
        assert_eq!(order, vec![1, 0]); // cheaper disconnected pattern first.
        let mut sorted = order;
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1]); // a genuine permutation of 0..n.
    }

    /// The order is identical run to run (no hash-iteration nondeterminism): the cost
    /// arithmetic is order-stable and ties break on lowest index.
    #[test]
    fn order_is_deterministic() {
        let g = skewed_graph(false);
        let make = || {
            vec![
                cp(Pos::Slot(0), Pos::Bound(g.hot), Pos::Slot(1)),
                cp(Pos::Slot(0), Pos::Bound(g.mid), Pos::Slot(2)),
                cp(Pos::Slot(0), Pos::Bound(g.rare), Pos::Slot(3)),
            ]
        };
        assert_eq!(plan(&g.ds, &make()), plan(&g.ds, &make()));
    }

    /// Equal-cardinality patterns are broken by lowest original index (stable).
    #[test]
    fn ties_break_on_lowest_original_index() {
        let g = skewed_graph(false);
        // Two disconnected patterns, both `:mid` (card 5) → index 0 must lead.
        let p0 = cp(Pos::Slot(0), Pos::Bound(g.mid), Pos::Slot(1));
        let p1 = cp(Pos::Slot(2), Pos::Bound(g.mid), Pos::Slot(3));
        assert_eq!(plan(&g.ds, &[p0, p1]), vec![0, 1]);
    }

    /// An empty BGP plans to an empty order (the `n <= 1` fast path), and a single
    /// pattern plans to `[0]` — neither probes the dataset.
    #[test]
    fn trivial_bgps_plan_without_probing() {
        let g = skewed_graph(false);
        assert_eq!(plan(&g.ds, &[]), Vec::<usize>::new());
        let one = cp(Pos::Slot(0), Pos::Bound(g.hot), Pos::Slot(1));
        assert_eq!(plan(&g.ds, &[one]), vec![0]);
    }

    /// All-ground patterns contain no `Pos::Slot`, so `n_cols == 0` and the bound-mask
    /// is zero-length. `join_positions` and `mark_bound` must not index the empty mask.
    /// Both existing ground triples have cardinality 1, so the tie breaks on index.
    #[test]
    fn all_ground_bgp_orders_without_panicking() {
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://ex/p").unwrap();
        let a = b.intern_iri("http://ex/a").unwrap();
        let c = b.intern_iri("http://ex/c").unwrap();
        b.push_quad(a, p, c, None).unwrap();
        b.push_quad(c, p, a, None).unwrap();
        let ds = b.freeze().expect("freeze");

        let p0 = cp(Pos::Bound(a), Pos::Bound(p), Pos::Bound(c)); // card 1
        let p1 = cp(Pos::Bound(c), Pos::Bound(p), Pos::Bound(a)); // card 1
        let order = plan(&ds, &[p0, p1]);
        assert_eq!(order, vec![0, 1]);
        let mut sorted = order;
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1]);
    }

    /// A STAR shape: one shared hub variable (col 0) in every spoke. After the
    /// lowest-cardinality spoke seeds and binds the hub, every remaining spoke is
    /// connected (no Cartesian product) and they schedule in ascending cardinality.
    #[test]
    fn star_spokes_follow_hub_ordered_by_cardinality() {
        let g = skewed_graph(false);
        // P0 hot (20), P1 mid (5), P2 rare (1) — all share ?hub (col 0).
        let p0 = cp(Pos::Slot(0), Pos::Bound(g.hot), Pos::Slot(1));
        let p1 = cp(Pos::Slot(0), Pos::Bound(g.mid), Pos::Slot(2));
        let p2 = cp(Pos::Slot(0), Pos::Bound(g.rare), Pos::Slot(3));

        let order = plan(&g.ds, &[p0, p1, p2]);
        // Ascending cardinality: rare (idx 2), mid (idx 1), hot (idx 0).
        assert_eq!(order, vec![2, 1, 0]);
        let mut sorted = order;
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2]); // valid permutation, every spoke present.
    }

    /// The left-deep DP is never worse than the greedy walk on the same BGP: greedy is
    /// itself a connected left-deep plan the DP also enumerates, so `dp_cost <=
    /// greedy_cost`. Exercised on a 4-pattern cyclic BGP (a–b–c–d–a) with skewed
    /// per-predicate cardinalities.
    #[test]
    fn dp_is_never_worse_than_greedy() {
        let g = skewed_graph(false);
        // cols: a=0, b=1, c=2, d=3.
        let compiled = [
            cp(Pos::Slot(0), Pos::Bound(g.hot), Pos::Slot(1)), // ?a :hot ?b  (20)
            cp(Pos::Slot(1), Pos::Bound(g.mid), Pos::Slot(2)), // ?b :mid ?c  (5)
            cp(Pos::Slot(2), Pos::Bound(g.rare), Pos::Slot(3)), // ?c :rare ?d (1)
            cp(Pos::Slot(0), Pos::Bound(g.mid), Pos::Slot(3)), // ?a :mid ?d  (5)
        ];
        let scope = GraphScope::One(GraphMatch::Any);
        let base: Vec<f64> = compiled
            .iter()
            .map(|c| base_cardinality(Estimates::Exact, &g.ds, c, &scope) as f64)
            .collect();
        let t = g.ds.term_count().max(1) as f64;
        let mut n_cols = 0usize;
        for c in &compiled {
            for pos in [&c.s, &c.p, &c.o] {
                for_each_slot(pos, &mut |col| n_cols = n_cols.max(col + 1));
            }
        }

        let dp = cost_order_dp(&compiled, &base, t, n_cols);
        let greedy = cost_order_greedy(&compiled, &base, t, n_cols);

        // Both are valid permutations of 0..4.
        let mut dp_sorted = dp.clone();
        dp_sorted.sort_unstable();
        assert_eq!(dp_sorted, vec![0, 1, 2, 3]);

        let dp_cost = order_cost(&compiled, &dp, &base, t, n_cols);
        let greedy_cost = order_cost(&compiled, &greedy, &base, t, n_cols);
        assert!(
            dp_cost <= greedy_cost + 1e-9,
            "DP cost {dp_cost} must not exceed greedy cost {greedy_cost}"
        );
    }

    /// Above the DP ceiling the planner switches to the greedy walk and still returns a
    /// valid permutation. A connected chain one pattern longer than the DP ceiling
    /// (?v0 :hot ?v1 … so the greedy branch is taken).
    #[test]
    fn large_bgp_uses_greedy_and_returns_valid_permutation() {
        let g = skewed_graph(false);
        let n = COST_DP_MAX_PATTERNS + 1; // strictly above the ceiling ⇒ greedy branch.
        let compiled: Vec<CompiledPattern> = (0..n)
            .map(|i| cp(Pos::Slot(i), Pos::Bound(g.hot), Pos::Slot(i + 1)))
            .collect();
        let order = plan(&g.ds, &compiled);
        let mut sorted = order;
        sorted.sort_unstable();
        assert_eq!(sorted, (0..n).collect::<Vec<_>>());
    }

    // ---- measurable win vs the retired structural heuristic -------------------

    /// GROUND TRUTH: the total number of intermediate solution rows a left-deep
    /// execution in `order` materialises — the sum over each prefix of the REAL result
    /// count of that prefix BGP (evaluated through `eval_bgp`). Not the model's estimate:
    /// if the cost model were wrong, the cost order could lose here and the gate would
    /// fail.
    fn materialized_rows(ds: &RdfDataset, patterns: &[TriplePattern], order: &[usize]) -> usize {
        let mut total = 0usize;
        for k in 1..=order.len() {
            let prefix: Vec<TriplePattern> =
                order[..k].iter().map(|&i| patterns[i].clone()).collect();
            let ctx = EvalCtx::new(ds);
            total += eval_bgp(&prefix, &ctx).expect("bgp").rows.len();
        }
        total
    }

    /// On a skewed multi-join star (predicates of cardinality 20 / 10 / 5 / 1, all
    /// sharing the hub variable), the cost planner's order materialises STRICTLY fewer
    /// intermediate rows than the structural heuristic — measured by real result counts,
    /// not the model — and both orders yield the identical final result multiset.
    #[test]
    fn cost_order_materialises_fewer_rows_than_structural() {
        // Skewed fixture: hub --pred--> N leaves, for N ∈ {20, 10, 5, 1}.
        let mut b = RdfDatasetBuilder::new();
        let hub = b.intern_iri("http://ex/hub").unwrap();
        for (name, count) in [("hot", 20), ("warm", 10), ("mid", 5), ("rare", 1)] {
            let pred_id = b.intern_iri(&format!("http://ex/{name}")).unwrap();
            for i in 0..count {
                let leaf = b.intern_iri(&format!("http://ex/{name}{i}")).unwrap();
                b.push_quad(hub, pred_id, leaf, None).unwrap();
            }
        }
        let ds = b.freeze().expect("freeze");

        // Source order hot, warm, mid, rare — all share ?s, all bound on the predicate.
        let patterns = [
            triple(var_pos("s"), pred("http://ex/hot"), var_pos("a")),
            triple(var_pos("s"), pred("http://ex/warm"), var_pos("b")),
            triple(var_pos("s"), pred("http://ex/mid"), var_pos("c")),
            triple(var_pos("s"), pred("http://ex/rare"), var_pos("d")),
        ];

        // Compile the patterns and derive both orders.
        let mut working = VarSchema::default();
        for p in &patterns {
            for key in slot_keys(p) {
                working.push(key);
            }
        }
        let compiled: Vec<CompiledPattern> = patterns
            .iter()
            .map(|p| {
                compile_pattern(p, &working, &ds)
                    .expect("compile")
                    .expect("constant present")
            })
            .collect();
        let cost = cost_based_order(&compiled, &ds, &GraphScope::One(GraphMatch::Any));
        let structural = structural_order(&compiled);

        // The structural heuristic seeds with the (tied) lowest-index pattern → the hot
        // predicate; the cost planner seeds with the rare one and ascends.
        assert_eq!(structural, vec![0, 1, 2, 3]);
        assert_eq!(cost, vec![3, 2, 1, 0]);

        // GROUND-TRUTH WIN: strictly fewer materialised intermediate rows.
        let cost_rows = materialized_rows(&ds, &patterns, &cost);
        let structural_rows = materialized_rows(&ds, &patterns, &structural);
        assert!(
            cost_rows < structural_rows,
            "cost order must materialise strictly fewer rows: cost={cost_rows} structural={structural_rows}"
        );

        // SAFETY: the final result multiset is identical under both orders.
        let cost_arranged: Vec<TriplePattern> = cost.iter().map(|&i| patterns[i].clone()).collect();
        let structural_arranged: Vec<TriplePattern> =
            structural.iter().map(|&i| patterns[i].clone()).collect();
        let vars = ["s", "a", "b", "c", "d"];
        let r_cost = run(&ds, &cost_arranged, &vars);
        let r_structural = run(&ds, &structural_arranged, &vars);
        assert_eq!(r_cost, r_structural);
        // Full cross-on-hub join: 20 (hot) × 10 (warm) × 5 (mid) × 1 (rare).
        assert_eq!(r_cost.len(), 20 * 10 * 5, "full cross-on-hub join");
    }

    /// The cost model rounds each operation to IEEE 754 double precision.
    /// Its power and step match the software reference's square-and-multiply
    /// order bit for bit on every target.
    #[test]
    fn the_cost_model_is_correctly_rounded_binary64_in_a_defined_order() {
        use purrdf_xsd::ieee::reference as soft;

        let precision = Binary64Scope::enter();
        let ops = precision.ops();
        let mut state = 0xc057_u64;
        for _ in 0..20_000 {
            state = purrdf_testkit::rng::splitmix64_step(state);
            // A term count and cardinalities anywhere a dataset can have them.
            let t = (state >> 11) as f64 / 4096.0 + 1.0;
            let running = (state & 0xffff_ffff) as f64 * 1.0e-3;
            let base_p = ((state >> 20) & 0xf_ffff) as f64;
            for joins in 0..=3_usize {
                let mut reference_power = 1.0_f64;
                for _ in 0..joins {
                    reference_power = soft::mul(reference_power, t);
                }
                // `t·t` then `t·t²`: the same products as the multiply-first chain.
                if joins == 3 {
                    reference_power = soft::mul(t, soft::mul(t, t));
                }
                assert_eq!(power(ops, t, joins).to_bits(), reference_power.to_bits());
                let step = soft::div(soft::mul(running, base_p), reference_power);
                assert_eq!(
                    step_size(ops, running, base_p, joins, t).to_bits(),
                    step.to_bits()
                );
                if !purrdf_xsd::ieee::X87 {
                    assert_eq!(
                        power(ops, t, joins).to_bits(),
                        t.powi(joins as i32).to_bits()
                    );
                }
            }
        }
    }
    /// Caller-provided statistics in this fixture's comparable work unit. They
    /// describe a resident hot access path and a cold rare access path; no
    /// library conversion from pages or residency participates in the ranking.
    struct HostCost<'a, E = std::convert::Infallible> {
        inner: &'a RdfDataset,
        predicates: [TermId; 3],
        measured: Option<[purrdf_core::AccessCost; 3]>,
        cardinalities: Option<[u64; 3]>,
        /// Per-predicate ranking figures that differ from the counted rows.
        ranking: Option<[u64; 3]>,
        supplied_statistics: bool,
        statistics_accuracy: purrdf_core::StatisticsAccuracy,
        cacheable_statistics: bool,
        statistics_owner: Option<purrdf_core::StatisticsOwnerToken>,
        statistics_reads: std::sync::atomic::AtomicUsize,
        failure: Option<E>,
        failed: std::sync::atomic::AtomicBool,
        fail_statistics: bool,
        first_probe: std::sync::Mutex<Option<TermId>>,
    }

    impl<'a> HostCost<'a> {
        fn over(graph: &'a Skewed, measured: bool) -> Self {
            use purrdf_core::{AccessCost, ReadResidency};
            Self {
                inner: &graph.ds,
                predicates: [graph.hot, graph.mid, graph.rare],
                measured: measured.then_some([
                    AccessCost::new(1, 20, 1, ReadResidency::Resident),
                    AccessCost::new(100, 5, 4, ReadResidency::Mixed),
                    AccessCost::new(1_000, 1, 64, ReadResidency::NonResident),
                ]),
                cardinalities: None,
                ranking: None,
                supplied_statistics: false,
                statistics_accuracy: purrdf_core::StatisticsAccuracy::Exact,
                cacheable_statistics: false,
                statistics_owner: purrdf_core::StatisticsOwnerToken::try_new(),
                statistics_reads: std::sync::atomic::AtomicUsize::new(0),
                failure: None,
                failed: std::sync::atomic::AtomicBool::new(false),
                fail_statistics: false,
                first_probe: std::sync::Mutex::new(None),
            }
        }

        fn with_failure<E>(self, error: E, fail_statistics: bool) -> HostCost<'a, E> {
            HostCost {
                inner: self.inner,
                predicates: self.predicates,
                measured: self.measured,
                cardinalities: self.cardinalities,
                ranking: self.ranking,
                supplied_statistics: self.supplied_statistics,
                statistics_accuracy: self.statistics_accuracy,
                cacheable_statistics: self.cacheable_statistics,
                statistics_owner: self.statistics_owner,
                statistics_reads: self.statistics_reads,
                first_probe: self.first_probe,
                failure: Some(error),
                failed: self.failed,
                fail_statistics,
            }
        }

        fn take_first_probe(&self) -> Option<TermId> {
            self.first_probe
                .lock()
                .expect("probe observation lock")
                .take()
        }
    }

    impl<E: std::error::Error + Clone + Send + Sync + 'static> DatasetView for HostCost<'_, E> {
        type Id = TermId;
        type ReadError = E;
        type TermGuard<'a>
            = TermRef<'a, Self::Id>
        where
            Self: 'a;
        type ProbePlan = purrdf_core::QuadProbePlan;

        fn read_error(&self) -> Option<E> {
            self.failed
                .load(std::sync::atomic::Ordering::Relaxed)
                .then(|| self.failure.clone())
                .flatten()
        }

        fn quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
            self.inner.quads()
        }

        fn resolve(&self, id: TermId) -> Result<Self::TermGuard<'_>, Self::ReadError> {
            Ok(self.inner.resolve(id))
        }

        fn term_id_by_value(&self, value: &TermValue) -> Result<Option<TermId>, Self::ReadError> {
            Ok(self.inner.term_id_by_value(value))
        }

        fn capabilities(&self) -> purrdf_core::RdfStoreCapabilities {
            self.inner.capabilities()
        }

        fn probe_plan(&self, s: bool, p: bool, o: bool, g: GraphMatch) -> Self::ProbePlan {
            RdfDataset::probe_plan(s, p, o, g)
        }

        fn quads_for_pattern_with_plan(
            &self,
            plan: &Self::ProbePlan,
            s: Option<TermId>,
            p: Option<TermId>,
            o: Option<TermId>,
            g: GraphMatch,
        ) -> impl Iterator<Item = QuadIds> + '_ {
            let mut first = self.first_probe.lock().expect("probe observation lock");
            if first.is_none() {
                *first = p;
            }
            drop(first);
            self.inner.quads_for_pattern_with_plan(plan, s, p, o, g)
        }

        fn cardinality_estimate(
            &self,
            s: Option<TermId>,
            p: Option<TermId>,
            o: Option<TermId>,
            g: GraphMatch,
        ) -> u64 {
            if self.failure.is_some() && !self.fail_statistics {
                self.failed
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if let Some(cardinalities) = self.cardinalities
                && let Some(index) = self.predicates.iter().position(|id| Some(*id) == p)
            {
                return cardinalities[index];
            }
            u64::try_from(self.inner.cardinality_estimate(s, p, o, g))
                .expect("fixture cardinality fits")
        }

        fn ranking_estimate(
            &self,
            s: Option<TermId>,
            p: Option<TermId>,
            o: Option<TermId>,
            g: GraphMatch,
        ) -> u64 {
            self.ranking
                .and_then(|rows| {
                    let index = self.predicates.iter().position(|&id| Some(id) == p)?;
                    Some(rows[index])
                })
                .unwrap_or_else(|| self.cardinality_estimate(s, p, o, g))
        }
        fn ranking_cost(
            &self,
            pattern: purrdf_core::ProbePattern,
            plan: &Self::ProbePlan,
        ) -> purrdf_core::AccessCost {
            if self.ranking.is_none() {
                return self.cost(pattern, plan);
            }
            purrdf_core::AccessCost::from_cardinality(
                self.ranking_estimate(pattern.s, pattern.p, pattern.o, pattern.g),
            )
        }
        fn cost(
            &self,
            pattern: purrdf_core::ProbePattern,
            _plan: &Self::ProbePlan,
        ) -> purrdf_core::AccessCost {
            self.measured
                .and_then(|costs| {
                    self.predicates
                        .iter()
                        .position(|id| Some(*id) == pattern.p)
                        .map(|index| costs[index])
                })
                .unwrap_or_else(|| {
                    purrdf_core::AccessCost::from_cardinality(
                        self.cardinality_estimate(pattern.s, pattern.p, pattern.o, pattern.g),
                    )
                })
        }

        fn term_count(&self) -> u64 {
            u64::try_from(self.inner.term_count()).expect("fixture term count fits")
        }

        fn stats_fingerprint(&self) -> u64 {
            purrdf_hash::fixed::hash_one(&(self.inner.stats_fingerprint(), self.measured))
        }

        fn statistics(&self) -> Option<&dyn purrdf_core::SnapshotStatistics<TermId>> {
            self.supplied_statistics.then_some(self)
        }
    }

    impl<E: std::error::Error + Clone + Send + Sync + 'static>
        purrdf_core::SnapshotStatistics<TermId> for HostCost<'_, E>
    {
        fn source(&self) -> &'static str {
            "fixture-exact"
        }

        fn fingerprint(&self) -> u64 {
            purrdf_hash::fixed::hash_one(&(
                self.inner.stats_fingerprint(),
                self.statistics_accuracy,
            ))
        }

        fn cache_identity(&self) -> Option<purrdf_core::StatisticsOwnerToken> {
            self.cacheable_statistics
                .then_some(self.statistics_owner)
                .flatten()
        }

        fn predicate(
            &self,
            predicate: TermId,
            graph: GraphMatch,
            stream: purrdf_core::StatisticsStream,
        ) -> Option<purrdf_core::PredicateStatistics> {
            Some(purrdf_core::PredicateStatistics {
                rows: self.predicate_object_count(predicate, None, graph, stream),
                subjects: None,
                objects: None,
            })
        }

        fn predicate_object(
            &self,
            predicate: TermId,
            object: TermId,
            graph: GraphMatch,
            stream: purrdf_core::StatisticsStream,
        ) -> Option<purrdf_core::StatisticCount> {
            Some(self.predicate_object_count(predicate, Some(object), graph, stream))
        }

        fn predicate_object_kind(
            &self,
            _predicate: TermId,
            _kind: purrdf_core::RdfTermKind,
            _datatype: Option<TermId>,
            _graph: GraphMatch,
            _stream: purrdf_core::StatisticsStream,
        ) -> Option<purrdf_core::StatisticCount> {
            None
        }

        fn reifier_target_predicate(
            &self,
            _predicate: TermId,
            _graph: GraphMatch,
        ) -> Option<purrdf_core::PredicateStatistics> {
            None
        }
    }

    impl<E> HostCost<'_, E> {
        fn predicate_object_count(
            &self,
            predicate: TermId,
            object: Option<TermId>,
            graph: GraphMatch,
            stream: purrdf_core::StatisticsStream,
        ) -> purrdf_core::StatisticCount {
            if self.failure.is_some() && self.fail_statistics {
                self.failed
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            self.statistics_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // This original fixture has only asserted rows. Count the native
            // exact p/o prefix; no replacement triple store or wrapper is built.
            let value = match stream {
                purrdf_core::StatisticsStream::Asserted => u64::try_from(
                    self.inner
                        .cardinality_estimate(None, Some(predicate), object, graph),
                )
                .expect("fixture count fits"),
                purrdf_core::StatisticsStream::Reifiers
                | purrdf_core::StatisticsStream::Annotations => 0,
            };
            purrdf_core::StatisticCount {
                value,
                accuracy: self.statistics_accuracy,
            }
        }
    }

    /// Warm positive UNION forecasts reuse provider reads, while changing the
    /// provider revision or physical model requires a fresh forecast.
    #[test]
    fn numeric_forecast_reuses_statistics_and_rechecks_source_and_access_inputs() {
        use std::sync::atomic::Ordering;
        let graph = skewed_graph(false);
        let mut view = HostCost::over(&graph, false);
        view.supplied_statistics = true;
        view.cacheable_statistics = true;
        let engine = crate::NativeSparqlEngine::new();
        let query = engine.prepare_query(
            "SELECT ?s WHERE { { ?s <http://ex/hot> ?a } UNION { ?s <http://ex/mid> ?a } ?s <http://ex/rare> ?b }", None,
        ).unwrap();
        let execute = |view: &HostCost<'_>| {
            let result = engine
                .query_prepared_view(view, &query, &[], &crate::QueryOptions::EMPTY)
                .unwrap();
            let purrdf_core::SparqlResult::Solutions {
                variables, rows, ..
            } = result
            else {
                panic!("solutions")
            };
            assert_eq!(variables, ["s"]);
            assert_eq!(rows, vec![vec![Some(TermValue::iri("http://ex/hub"))]; 25]);
            view.statistics_reads.load(Ordering::Relaxed)
        };
        let first = execute(&view);
        assert!(first > 0);
        assert_eq!(
            execute(&view),
            first,
            "warm UNION planning must not rescan provider statistics"
        );
        let mut other_owner = HostCost::over(&graph, false);
        other_owner.supplied_statistics = true;
        other_owner.cacheable_statistics = true;
        let other_first = execute(&other_owner);
        assert!(
            other_first > 0,
            "equal statistics from another owner must not reuse retained forecasts"
        );
        assert_eq!(execute(&other_owner), other_first);
        view.measured = HostCost::over(&graph, true).measured;
        let changed_work = execute(&view);
        assert!(
            changed_work > first,
            "new physical costs must invalidate numeric forecasts"
        );
        assert_eq!(execute(&view), changed_work);
        view.cardinalities = Some([1000; 3]);
        let changed_cardinality = execute(&view);
        assert!(changed_cardinality > changed_work);
        view.statistics_accuracy = purrdf_core::StatisticsAccuracy::UpperBound;
        view.statistics_owner = purrdf_core::StatisticsOwnerToken::try_new();
        let changed_source = execute(&view);
        assert!(
            changed_source > changed_cardinality,
            "provider exactness is part of its identity"
        );
        assert_eq!(execute(&view), changed_source);
        view.cacheable_statistics = false;
        let uncached = execute(&view);
        assert!(
            execute(&view) > uncached,
            "unknown identities keep the existing planning law"
        );
    }

    /// A latched physical or provider failure must not publish numeric forecasts.
    #[test]
    fn numeric_forecast_does_not_retain_failed_source_observations() {
        let graph = skewed_graph(false);
        let patterns = host_cost_patterns(&graph);
        let cache = crate::plan_cache::BoundedOrderCache::default();
        for fail_statistics in [false, true] {
            let mut view = HostCost::over(&graph, false);
            view.supplied_statistics = true;
            view.cacheable_statistics = true;
            let original = "metadata refusal".parse::<u8>().unwrap_err();
            let view = view.with_failure(original.clone(), fail_statistics);
            let account = crate::workspace::QueryWorkspace::resident()
                .capture_direct_errors()
                .unwrap();
            let result = forecast_bgp(
                Estimates::Exact,
                &view,
                &ActiveDataset::store_default(),
                GraphMatch::Default,
                &patterns,
                &SeedEstimate::default(),
                Some(crate::plan_cache::OrderCacheRef::Bounded(&cache)),
                &account,
            );
            assert!(matches!(result, Err(EvalError::WorkspaceStopped)));
            assert_eq!(
                account.take_failure(),
                Some(original),
                "original typed source cause"
            );
            assert_eq!(
                cache.lock().unwrap().stats().entries,
                0,
                "failed metadata cannot become a future cache hit"
            );
        }
        let mut ready = HostCost::over(&graph, false);
        ready.supplied_statistics = true;
        ready.cacheable_statistics = true;
        let BgpForecast {
            estimate: expected, ..
        } = forecast_bgp(
            Estimates::Exact,
            &ready,
            &ActiveDataset::store_default(),
            GraphMatch::Default,
            &patterns,
            &SeedEstimate::default(),
            None,
            &crate::workspace::QueryWorkspace::resident(),
        )
        .unwrap();
        let BgpForecast { estimate, .. } = forecast_bgp(
            Estimates::Exact,
            &ready,
            &ActiveDataset::store_default(),
            GraphMatch::Default,
            &patterns,
            &SeedEstimate::default(),
            Some(crate::plan_cache::OrderCacheRef::Bounded(&cache)),
            &crate::workspace::QueryWorkspace::resident(),
        )
        .unwrap();
        assert_eq!(
            estimate, expected,
            "the neighboring ready source retains the uncached forecast"
        );
        assert_eq!(cache.lock().unwrap().stats().entries, 1);
    }

    #[test]
    fn supplied_statistics_changes_actual_join_order_without_changing_answers() {
        let graph = skewed_graph(false);
        let mut fallback = HostCost::over(&graph, false);
        fallback.cardinalities = Some([1_000; 3]);
        let mut supplied = HostCost::over(&graph, false);
        supplied.cardinalities = fallback.cardinalities;
        supplied.supplied_statistics = true;
        let patterns = host_cost_patterns(&graph);
        let columns = ["hub", "hot", "mid", "rare"];
        let expected = run(&fallback, &patterns, &columns);
        assert_eq!(fallback.take_first_probe(), Some(graph.hot));
        let actual = run(&supplied, &patterns, &columns);
        assert_eq!(supplied.take_first_probe(), Some(graph.rare));
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 100);

        // A physical-work declaration must not hide the independent statistical
        // row counts. The native replay and the host-ranked order share them.
        let mut measured = HostCost::over(&graph, true);
        measured.cardinalities = supplied.cardinalities;
        measured.supplied_statistics = true;
        let compiled = [
            cp(Pos::Slot(0), Pos::Bound(graph.hot), Pos::Slot(1)),
            cp(Pos::Slot(0), Pos::Bound(graph.mid), Pos::Slot(2)),
            cp(Pos::Slot(0), Pos::Bound(graph.rare), Pos::Slot(3)),
        ];
        let inputs = cost_base(
            &compiled,
            &measured,
            &GraphScope::One(GraphMatch::Default),
            &crate::WorkspaceCapability::resident(),
        )
        .unwrap();
        assert_eq!(
            inputs.iter().map(|input| input.rows).collect::<Vec<_>>(),
            [20.0, 5.0, 1.0]
        );
        assert_eq!(
            inputs.iter().map(|input| input.work).collect::<Vec<_>>(),
            [1.0, 100.0, 1000.0]
        );
        assert_eq!(run(&measured, &patterns, &columns), expected);

        let engine = crate::NativeSparqlEngine::new();
        let query = "SELECT * WHERE { ?hub <http://ex/hot> ?hot . ?hub <http://ex/mid> ?mid . ?hub <http://ex/rare> ?rare }";
        let without = engine.explain_query_view(&fallback, query, None).unwrap();
        assert_eq!(without.statistics(), [] as [String; 0]);
        let exact = engine.explain_query_view(&supplied, query, None).unwrap();
        assert_ne!(exact.join_orders(), without.join_orders());
        assert_eq!(exact.statistics().len(), 3);
        assert!(exact.statistics().iter().all(|input| {
            input.contains("source=\"fixture-exact\"")
                && input.contains("accuracy: Exact")
                && input.contains("subject-domain=None object-domain=None")
        }));
        assert_eq!(exact.clone().render(), exact.render());
        supplied.statistics_accuracy = purrdf_core::StatisticsAccuracy::UpperBound;
        let bounded = engine.explain_query_view(&supplied, query, None).unwrap();
        assert_eq!(bounded.join_orders(), exact.join_orders());
        assert!(bounded.statistics().iter().all(|input| {
            input.contains("accuracy: UpperBound") && !input.contains("accuracy: Exact")
        }));
        assert_ne!(bounded.statistics(), exact.statistics());

        // A retained unit forecast and a seeded forecast both carry evidence.
        for query in [
            "SELECT * WHERE { { ?hub <http://ex/hot> ?hot } UNION { ?hub <http://ex/rare> ?rare } }",
            "SELECT * WHERE { VALUES ?hub { <http://ex/hub> } ?hub <http://ex/hot> ?hot . ?hub <http://ex/rare> ?rare }",
        ] {
            let receipt = engine.explain_query_view(&supplied, query, None).unwrap();
            assert_eq!(receipt.statistics().len(), 2);
            assert!(receipt.render().contains("accuracy: UpperBound"));
        }
        // No statistical input was consulted when a constant made the BGP empty.
        let empty = engine
            .explain_query_view(
                &supplied,
                "SELECT * WHERE { ?s <http://ex/hot> ?o . ?s <http://ex/absent> ?other }",
                None,
            )
            .unwrap();
        assert_eq!(empty.statistics(), [] as [String; 0]);
    }

    fn host_cost_patterns(graph: &Skewed) -> Vec<TriplePattern> {
        [graph.hot, graph.mid, graph.rare]
            .into_iter()
            .zip(["hot", "mid", "rare"])
            .map(|(id, variable)| host_cost_pattern(graph, "hub", id, variable))
            .collect()
    }

    fn host_cost_pattern(
        graph: &Skewed,
        subject: &str,
        predicate: TermId,
        object: &str,
    ) -> TriplePattern {
        let Ok(TermRef::Iri(iri)) = graph.ds.resolve(predicate) else {
            panic!("fixture predicate is an IRI");
        };
        triple(var_pos(subject), pred(iri), var_pos(object))
    }

    #[test]
    fn distinct_domains_change_dp_and_greedy_plans_and_match_actual_answers() {
        let graph = skewed_graph(true);
        let fallback = HostCost::over(&graph, false);
        let workspace = crate::WorkspaceCapability::resident();
        let scope = GraphScope::One(GraphMatch::Default);
        for count in [3, COST_DP_MAX_PATTERNS + 1] {
            let mut patterns = vec![
                host_cost_pattern(&graph, "a", graph.rare, "b"),
                host_cost_pattern(&graph, "x", graph.hot, "b"),
                host_cost_pattern(&graph, "a", graph.mid, "y"),
            ];
            let mut compiled = vec![
                cp(Pos::Slot(0), Pos::Bound(graph.rare), Pos::Slot(1)),
                cp(Pos::Slot(2), Pos::Bound(graph.hot), Pos::Slot(1)),
                cp(Pos::Slot(0), Pos::Bound(graph.mid), Pos::Slot(3)),
            ];
            while patterns.len() < count {
                patterns.push(patterns[0].clone());
                compiled.push(cp(Pos::Slot(0), Pos::Bound(graph.rare), Pos::Slot(1)));
            }
            let native_order = cost_based_order(&compiled, &*graph.ds, &scope);
            let fallback_order = cost_based_order(&compiled, &fallback, &scope);
            let position =
                |order: &[usize], item| order.iter().position(|&index| index == item).unwrap();
            assert!(position(&native_order, 1) < position(&native_order, 2));
            assert!(position(&fallback_order, 2) < position(&fallback_order, 1));
            let actual = run(&graph.ds, &patterns, &["a", "b", "x", "y"]);
            assert_eq!(actual.len(), 5);
            assert_eq!(actual, run(&fallback, &patterns, &["a", "b", "x", "y"]));
            let estimate = replay_cost_estimate_from_admitted(
                &compiled,
                &*graph.ds,
                &scope,
                &native_order,
                &[],
                1,
                &workspace,
            )
            .unwrap();
            assert_eq!(estimate, (5, 5));
        }
    }

    fn cost_spokes(graph: &Skewed, count: usize) -> Vec<CompiledPattern> {
        let predicates = [graph.hot, graph.mid, graph.rare];
        (0..count)
            .map(|index| {
                cp(
                    Pos::Slot(0),
                    Pos::Bound(predicates[index % 3]),
                    Pos::Slot(index + 1),
                )
            })
            .collect()
    }

    #[test]
    fn measured_host_work_inverts_native_subset_and_greedy_orders() {
        let graph = skewed_graph(false);
        let host = Arc::new(HostCost::over(&graph, true));
        let scope = GraphScope::One(GraphMatch::Default);
        let small = cost_spokes(&graph, 3);
        assert_eq!(cost_based_order(&small, &*graph.ds, &scope), [2, 1, 0]);
        assert_eq!(cost_based_order(&small, &host, &scope), [0, 1, 2]);

        let large = cost_spokes(&graph, COST_DP_MAX_PATTERNS + 1);
        assert_eq!(cost_based_order(&large, &*graph.ds, &scope)[0], 2);
        let selected = cost_based_order(&large, &host, &scope);
        assert_eq!(selected[0], 0);
        for _ in 0..8 {
            assert_eq!(cost_based_order(&large, &host, &scope), selected);
        }
        let mut permutation = selected;
        permutation.sort_unstable();
        assert_eq!(permutation, (0..large.len()).collect::<Vec<_>>());

        let probe = purrdf_core::ProbePattern {
            s: None,
            p: Some(graph.hot),
            o: None,
            g: GraphMatch::Default,
        };
        let physical = host.cost(probe, &host.probe_plan(false, true, false, probe.g));
        assert_eq!(physical.work(), 1);
        assert_eq!(physical.rows(), 20);
        assert_eq!(physical.pages(), Some(1));
        assert_eq!(
            physical.residency(),
            Some(purrdf_core::ReadResidency::Resident)
        );
    }

    #[test]
    fn cardinality_default_preserves_merge_graph_statistic_boundaries() {
        let graph = skewed_graph(false);
        let compiled = cost_spokes(&graph, 3);
        let scope = GraphScope::Merge(crate::dataset_spec::GraphIds::resident(vec![
            graph.hub, graph.hot,
        ]));
        for statistic in [
            0_u64,
            (1 << 52) - 1,
            (1 << 52) + 1,
            u64::MAX / 2,
            u64::MAX / 2 + 1,
            u64::MAX,
        ] {
            let mut host = HostCost::over(&graph, false);
            host.cardinalities = Some([statistic; 3]);
            let original = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                compiled
                    .iter()
                    .map(|pattern| {
                        base_cardinality(Estimates::Exact, &host, pattern, &scope) as f64
                    })
                    .collect::<Vec<_>>()
            }));
            let actual = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                cost_base(
                    &compiled,
                    &host,
                    &scope,
                    &crate::WorkspaceCapability::resident(),
                )
                .expect("resident pattern costs")
            }));
            match (original, actual) {
                (Ok(original), Ok(actual)) => {
                    for (original, actual) in original.iter().zip(actual.iter()) {
                        assert_eq!(actual.rows.to_bits(), original.to_bits());
                        assert_eq!(actual.work.to_bits(), original.to_bits());
                    }
                }
                (Err(_), Err(_)) => {}
                _ => panic!("default host cost changed merge-graph overflow behavior"),
            }
        }
    }

    #[test]
    fn cardinality_default_preserves_existing_plans_and_prefix_ties() {
        let graph = skewed_graph(false);
        for count in [0, 1, 3, COST_DP_MAX_PATTERNS, COST_DP_MAX_PATTERNS + 1] {
            let compiled = cost_spokes(&graph, count);
            let columns = if count == 0 { 0 } else { count + 1 };
            for scope in [
                GraphScope::One(GraphMatch::Any),
                GraphScope::One(GraphMatch::Default),
                GraphScope::One(GraphMatch::Named(graph.hub)),
            ] {
                let base: Vec<f64> = compiled
                    .iter()
                    .map(|pattern| {
                        base_cardinality(Estimates::Exact, &*graph.ds, pattern, &scope) as f64
                    })
                    .collect();
                let native = cost_base(
                    &compiled,
                    &*graph.ds,
                    &scope,
                    &crate::WorkspaceCapability::resident(),
                )
                .expect("resident pattern costs");
                for (native, original) in native.iter().zip(&base) {
                    assert_eq!(native.rows.to_bits(), original.to_bits());
                    assert_eq!(native.work.to_bits(), original.to_bits());
                }
                for initial in [vec![], vec![true; columns]] {
                    let expected = if count <= COST_DP_MAX_PATTERNS {
                        cost_order_dp_from(
                            &compiled,
                            &base,
                            graph.ds.term_count().max(1) as f64,
                            columns,
                            &initial,
                        )
                    } else {
                        cost_order_greedy_from(
                            &compiled,
                            &base,
                            graph.ds.term_count().max(1) as f64,
                            columns,
                            &initial,
                        )
                    };
                    assert_eq!(
                        cost_based_order_from(&compiled, &*graph.ds, &scope, &initial),
                        expected,
                    );
                }
            }
        }
        for statistic in [0_u64, 1, (1 << 53) - 1, 1 << 53, (1 << 53) + 1, u64::MAX] {
            assert_eq!(
                statistic_f64(u128::from(statistic)).to_bits(),
                (statistic as f64).to_bits()
            );
        }
        let fallback = purrdf_core::AccessCost::from_cardinality(20);
        assert_eq!(fallback.work(), 20);
        assert_eq!(fallback.rows(), 20);
        assert_eq!(fallback.pages(), None);
        assert_eq!(fallback.residency(), None);
        assert_eq!(fallback.cardinality_fallback(), Some(20));
    }

    #[test]
    fn actual_bgp_reads_host_cheaper_path_and_preserves_solution_bag() {
        let graph = skewed_graph(false);
        let ordinary = HostCost::over(&graph, false);
        let host = HostCost::over(&graph, true);
        let patterns = host_cost_patterns(&graph);
        let columns = ["hub", "hot", "mid", "rare"];
        let expected = run(&ordinary, &patterns, &columns);
        assert_eq!(ordinary.take_first_probe(), Some(graph.rare));
        let actual = run(&host, &patterns, &columns);
        assert_eq!(host.take_first_probe(), Some(graph.hot));
        assert_eq!(expected.len(), 100);
        assert_eq!(actual, expected);
    }

    #[test]
    fn work_ranking_does_not_become_cardinality_or_physical_admission() {
        let graph = skewed_graph(false);
        let ordinary = HostCost::over(&graph, false);
        let host = HostCost::over(&graph, true);
        let compiled = cost_spokes(&graph, 3);
        let scope = GraphScope::One(GraphMatch::Default);
        let order = [0, 1, 2];
        let workspace = crate::WorkspaceCapability::resident();
        let expected = replay_cost_estimate_from_admitted(
            &compiled,
            &ordinary,
            &scope,
            &order,
            &[],
            7,
            &workspace,
        )
        .expect("resident cardinality replay");
        // Without provider domains, admission retains the original relation-
        // local calibration: 7 * 20, then /20 * 5, then /5 * 1. Order search's
        // global-term heuristic is intentionally a different approximation.
        assert_eq!(expected, (7, 140));
        let actual = replay_cost_estimate_from_admitted(
            &compiled,
            &host,
            &scope,
            &order,
            &[],
            7,
            &workspace,
        )
        .expect("resident measured-work replay");
        assert_eq!(actual, expected);
        // Both host controls omit distinct metadata, so only measured work
        // differs. Native subject domains additionally reveal that every spoke
        // has the same hub: seven drivers produce seven times 20 * 5 * 1 rows.
        let native = replay_cost_estimate_from_admitted(
            &compiled,
            &*graph.ds,
            &scope,
            &order,
            &[],
            7,
            &workspace,
        )
        .expect("native distinct-domain replay");
        assert_eq!(native, (700, 700));
    }

    /// A view whose ranking figures order its patterns against their rows keeps
    /// a separate cached order for each planning mode.
    #[test]
    fn cached_orders_are_kept_per_planning_mode() {
        let graph = skewed_graph(false);
        let mut view = HostCost::over(&graph, false);
        view.ranking = Some([1, 500, 2_000]);
        let compiled = cost_spokes(&graph, 3);
        let scope = GraphScope::One(GraphMatch::Default);
        let cache = crate::plan_cache::BoundedOrderCache::default();
        for (estimates, expected) in [
            (Estimates::Ranking, [0, 1, 2]),
            (Estimates::Exact, [2, 1, 0]),
            (Estimates::Ranking, [0, 1, 2]),
        ] {
            let order = plan_or_cached_order(
                estimates,
                &compiled,
                &view,
                &scope,
                &[],
                Some(crate::plan_cache::OrderCacheRef::Bounded(&cache)),
                &crate::WorkspaceCapability::resident(),
            )
            .expect("cached order");
            assert_eq!(&*order, &expected, "{estimates:?}");
        }
    }

    #[test]
    fn host_statistic_snapshot_keeps_order_cache_deterministic_and_current() {
        let graph = skewed_graph(false);
        let cheap_hot = HostCost::over(&graph, true);
        let mut cheap_rare = HostCost::over(&graph, true);
        cheap_rare
            .measured
            .as_mut()
            .expect("measured statistics")
            .swap(0, 2);
        assert_ne!(
            cheap_hot.stats_fingerprint(),
            cheap_rare.stats_fingerprint()
        );
        let compiled = cost_spokes(&graph, 3);
        let scope = GraphScope::One(GraphMatch::Default);
        let cache = crate::eval::BgpOrderCache::default();
        for (view, expected) in [(&cheap_hot, [0, 1, 2]), (&cheap_rare, [2, 1, 0])] {
            for _ in 0..2 {
                let order = plan_or_cached_order(
                    Estimates::Exact,
                    &compiled,
                    view,
                    &scope,
                    &[],
                    Some(crate::plan_cache::OrderCacheRef::Legacy(&cache)),
                    &crate::WorkspaceCapability::resident(),
                )
                .expect("resident cached order");
                assert_eq!(&*order, &expected);
            }
        }
        assert_eq!(cache.read().expect("order cache lock").len(), 2);
    }
}

/// The work-list walks over compiled positions and term patterns — the bound-slot and
/// constrained checks, slot visiting, the shape hash, slot-key collection,
/// compilation, binding and the plan-introspection rendering — checked against
/// recursive references over generated shapes (the same answers, and the same dataset
/// lookups in the same order), and at a hundred thousand levels on a thread with a
/// 128 KiB stack.
#[cfg(test)]
mod term_walk_tests {
    use purrdf_core::dataset_view::TermGuard as _;
    use std::cell::RefCell;
    use std::hash::{Hash, Hasher};
    use std::sync::Arc;

    use purrdf_core::{
        DatasetView, GraphMatch, QuadIds, RdfDataset, RdfDatasetBuilder, RdfLiteral,
        RdfStoreCapabilities, TermId, TermRef, TermValue, ViewTermId,
    };
    use purrdf_sparql_algebra::{
        BaseDirection, BlankNode, Child, Literal, NamedNode, NamedNodePattern, TermPattern,
        TriplePattern, Variable,
    };

    use super::{
        CompiledPattern, Pos, TriplePos, bind_pos, blank_var, collect_triple_slot_keys,
        compile_predicate, compile_term, for_each_slot, hash_pos, named_node_pattern_to_string,
        pos_has_bound_slot, slot_col, slot_keys, structural_order, term_pattern_to_string,
        triple_pattern_to_string,
    };
    use crate::convert::ground_term_pattern_to_value;
    use crate::error::EvalError;
    use crate::scratch::SolutionTerm;
    use crate::solution::{Solution, VarSchema};

    const EX: &str = "http://example.org/";
    const DEPTH: usize = 100_000;
    const SMALL_STACK: usize = 128 * 1024;
    const COLUMNS: usize = 4;

    /// A deterministic choice sequence.
    struct Choices {
        state: purrdf_testkit::rng::SplitMix64,
        budget: usize,
    }

    impl Choices {
        const fn new(seed: u64) -> Self {
            Self {
                state: purrdf_testkit::rng::SplitMix64::new(seed),
                budget: 24,
            }
        }

        /// One choice below `n`.
        fn choose(&mut self, n: usize) -> usize {
            self.state.below_usize(n)
        }

        /// Whether another nesting level may be spent.
        fn spend(&mut self) -> bool {
            if self.budget == 0 {
                return false;
            }
            self.budget -= 1;
            true
        }
    }

    fn iri(local: &str) -> NamedNode {
        NamedNode::new_unchecked(format!("{EX}{local}"))
    }

    // ── The recursive references ───────────────────────────────────────────────────

    fn reference_constrained(pos: &Pos, bound: &[bool]) -> bool {
        match pos {
            Pos::Bound(_) => true,
            Pos::Slot(c) => bound[*c],
            Pos::Triple(t) => {
                reference_constrained(&t.s, bound)
                    && reference_constrained(&t.p, bound)
                    && reference_constrained(&t.o, bound)
            }
        }
    }

    fn reference_hash_pos<H: Hasher>(pos: &Pos, h: &mut H) {
        match pos {
            Pos::Slot(c) => {
                0u8.hash(h);
                c.hash(h);
            }
            Pos::Bound(id) => {
                1u8.hash(h);
                id.encode().hash(h);
            }
            Pos::Triple(t) => {
                2u8.hash(h);
                reference_hash_pos(&t.s, h);
                reference_hash_pos(&t.p, h);
                reference_hash_pos(&t.o, h);
            }
        }
    }

    fn reference_pos_has_bound_slot(pos: &Pos, bound: &[bool]) -> bool {
        match pos {
            Pos::Bound(_) => false,
            Pos::Slot(c) => bound[*c],
            Pos::Triple(t) => [&t.s, &t.p, &t.o]
                .into_iter()
                .any(|p| reference_pos_has_bound_slot(p, bound)),
        }
    }

    fn reference_for_each_slot(pos: &Pos, f: &mut impl FnMut(usize)) {
        match pos {
            Pos::Bound(_) => {}
            Pos::Slot(c) => f(*c),
            Pos::Triple(t) => {
                for inner in [&t.s, &t.p, &t.o] {
                    reference_for_each_slot(inner, f);
                }
            }
        }
    }

    fn reference_collect_triple_slot_keys(pattern: &TriplePattern, keys: &mut Vec<Variable>) {
        reference_collect_term_slot_keys(&pattern.subject, keys);
        if let NamedNodePattern::Variable(v) = &pattern.predicate {
            keys.push(v.clone());
        }
        reference_collect_term_slot_keys(&pattern.object, keys);
    }

    fn reference_collect_term_slot_keys(term: &TermPattern, keys: &mut Vec<Variable>) {
        match term {
            TermPattern::Variable(v) => keys.push(v.clone()),
            TermPattern::BlankNode(b) => keys.push(blank_var(b.as_str())),
            TermPattern::Triple(t) => reference_collect_triple_slot_keys(t, keys),
            TermPattern::NamedNode(_) | TermPattern::Literal(_) => {}
        }
    }

    fn reference_triple_has_variable(triple: &TriplePattern) -> bool {
        reference_term_has_variable(&triple.subject)
            || matches!(triple.predicate, NamedNodePattern::Variable(_))
            || reference_term_has_variable(&triple.object)
    }

    fn reference_term_has_variable(term: &TermPattern) -> bool {
        match term {
            TermPattern::Variable(_) | TermPattern::BlankNode(_) => true,
            TermPattern::Triple(t) => reference_triple_has_variable(t),
            TermPattern::NamedNode(_) | TermPattern::Literal(_) => false,
        }
    }

    fn reference_compile_term<D: DatasetView>(
        term: &TermPattern,
        schema: &VarSchema,
        dataset: &D,
    ) -> Result<Option<Pos<D::Id>>, EvalError> {
        match term {
            TermPattern::Variable(v) => Ok(Some(Pos::Slot(slot_col(schema, v)))),
            TermPattern::BlankNode(b) => {
                Ok(Some(Pos::Slot(slot_col(schema, &blank_var(b.as_str())))))
            }
            TermPattern::Triple(t) => {
                if reference_triple_has_variable(t) {
                    match reference_compile_triple_pos(t, schema, dataset)? {
                        Some(tp) => Ok(Some(Pos::Triple(Box::new(tp).into()))),
                        None => Ok(None),
                    }
                } else {
                    let value = ground_term_pattern_to_value(term, "a BGP")?;
                    Ok(dataset
                        .term_id_by_value(&value)
                        .map_err(EvalError::source_read)?
                        .map(Pos::Bound))
                }
            }
            TermPattern::NamedNode(_) | TermPattern::Literal(_) => {
                let value = ground_term_pattern_to_value(term, "a BGP")?;
                Ok(dataset
                    .term_id_by_value(&value)
                    .map_err(EvalError::source_read)?
                    .map(Pos::Bound))
            }
        }
    }

    fn reference_compile_triple_pos<D: DatasetView>(
        triple: &TriplePattern,
        schema: &VarSchema,
        dataset: &D,
    ) -> Result<Option<TriplePos<D::Id>>, EvalError> {
        let Some(s) = reference_compile_term(&triple.subject, schema, dataset)? else {
            return Ok(None);
        };
        let Some(p) = compile_predicate(&triple.predicate, schema, dataset) else {
            return Ok(None);
        };
        let Some(o) = reference_compile_term(&triple.object, schema, dataset)? else {
            return Ok(None);
        };
        Ok(Some(TriplePos { s, p, o }))
    }

    fn reference_bind_pos<D: DatasetView>(
        out: &mut Solution<D::Id>,
        pos: &Pos<D::Id>,
        id: D::Id,
        dataset: &D,
    ) -> bool {
        match pos {
            Pos::Bound(want) => *want == id,
            Pos::Slot(col) => {
                let value = SolutionTerm::Existing(id);
                match out[*col] {
                    Some(existing) => existing == value,
                    None => {
                        out[*col] = Some(value);
                        true
                    }
                }
            }
            Pos::Triple(t) => {
                let guard = dataset.resolve(id).unwrap();
                match guard.term() {
                    TermRef::Triple { s, p, o } => {
                        reference_bind_pos(out, &t.s, s, dataset)
                            && reference_bind_pos(out, &t.p, p, dataset)
                            && reference_bind_pos(out, &t.o, o, dataset)
                    }
                    _ => false,
                }
            }
        }
    }

    fn reference_term_pattern_to_string(term: &TermPattern) -> String {
        let mut out = String::new();
        match term {
            TermPattern::Variable(v) => format!("?{}", v.as_str()),
            TermPattern::BlankNode(b) => format!("_:{}", b.as_str()),
            TermPattern::NamedNode(n) => {
                purrdf_lex::term_syntax::write_iri(n.as_str(), &mut out);
                out
            }
            TermPattern::Literal(l) => {
                purrdf_lex::term_syntax::write_literal(
                    l.value(),
                    l.datatype().as_str(),
                    l.language(),
                    l.direction().map(BaseDirection::as_str),
                    &mut out,
                );
                out
            }
            TermPattern::Triple(t) => format!(
                "<<( {} {} {} )>>",
                reference_term_pattern_to_string(&t.subject),
                named_node_pattern_to_string(&t.predicate),
                reference_term_pattern_to_string(&t.object)
            ),
        }
    }

    // ── A recording view ───────────────────────────────────────────────────────────

    /// A view over a dataset that records every lookup made through it, so two walks
    /// can be compared on WHICH terms they resolved and in WHAT order, not only on
    /// their answers.
    struct Recording<'a> {
        inner: &'a RdfDataset,
        log: RefCell<Vec<String>>,
    }

    impl<'a> Recording<'a> {
        fn over(inner: &'a RdfDataset) -> Self {
            Self {
                inner,
                log: RefCell::new(Vec::new()),
            }
        }

        fn take_log(&self) -> Vec<String> {
            std::mem::take(&mut *self.log.borrow_mut())
        }
    }

    impl DatasetView for Recording<'_> {
        type Id = TermId;
        type ReadError = std::convert::Infallible;
        type TermGuard<'a>
            = TermRef<'a, Self::Id>
        where
            Self: 'a;
        type ProbePlan = ();

        fn quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
            self.inner.quads()
        }

        fn resolve(&self, id: TermId) -> Result<Self::TermGuard<'_>, Self::ReadError> {
            Ok({
                self.log
                    .borrow_mut()
                    .push(format!("resolve {}", id.index()));
                self.inner.resolve(id)
            })
        }

        fn term_id_by_value(&self, value: &TermValue) -> Result<Option<Self::Id>, Self::ReadError> {
            Ok({
                self.log.borrow_mut().push(format!("lookup {value:?}"));
                self.inner.term_id_by_value(value)
            })
        }

        fn capabilities(&self) -> RdfStoreCapabilities {
            self.inner.capabilities()
        }

        fn probe_plan(&self, _s: bool, _p: bool, _o: bool, _g: GraphMatch) {}

        fn quads_for_pattern_with_plan(
            &self,
            _plan: &(),
            s: Option<TermId>,
            p: Option<TermId>,
            o: Option<TermId>,
            g: GraphMatch,
        ) -> impl Iterator<Item = QuadIds> + '_ {
            self.inner.quads_for_pattern(s, p, o, g)
        }

        fn term_count(&self) -> u64 {
            u64::try_from({ self.inner.term_count() }).expect("bounded local count fits u64")
        }
    }

    /// A view whose terms are one chain of quoted triples `depth` levels deep: index 0
    /// is the IRI every subject holds, index 1 the predicate, and index `k ≥ 2` the
    /// triple whose object is index `k + 1` — the last one's object is index 0. No
    /// frozen dataset holds a term this deep, so the chain is served by the view.
    struct Chain {
        depth: u32,
        leaf: String,
        predicate: String,
    }

    impl Chain {
        fn new(depth: usize) -> Self {
            Self {
                depth: u32::try_from(depth).expect("the depth fits"),
                leaf: format!("{EX}leaf"),
                predicate: format!("{EX}p"),
            }
        }

        /// The id of the outermost triple.
        fn top(&self) -> TermId {
            TermId::from_index(2).expect("stored term index is representable")
        }
    }

    impl DatasetView for Chain {
        type Id = TermId;
        type ReadError = std::convert::Infallible;
        type TermGuard<'a>
            = TermRef<'a, Self::Id>
        where
            Self: 'a;
        type ProbePlan = ();

        fn quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
            std::iter::empty()
        }

        fn resolve(&self, id: TermId) -> Result<Self::TermGuard<'_>, Self::ReadError> {
            Ok({
                let index = u32::try_from(id.index()).expect("the index fits");
                match index {
                    0 => TermRef::Iri(&self.leaf),
                    1 => TermRef::Iri(&self.predicate),
                    _ => TermRef::Triple {
                        s: TermId::from_index(0).expect("stored term index is representable"),
                        p: TermId::from_index(1).expect("stored term index is representable"),
                        o: if index == self.depth + 1 {
                            TermId::from_index(0).expect("stored term index is representable")
                        } else {
                            TermId::from_index(index + 1)
                                .expect("stored term index is representable")
                        },
                    },
                }
            })
        }

        fn term_id_by_value(
            &self,
            _value: &TermValue,
        ) -> Result<Option<Self::Id>, Self::ReadError> {
            Ok(None)
        }

        fn capabilities(&self) -> RdfStoreCapabilities {
            RdfStoreCapabilities::default()
        }

        fn probe_plan(&self, _s: bool, _p: bool, _o: bool, _g: GraphMatch) {}

        fn quads_for_pattern_with_plan(
            &self,
            _plan: &(),
            _s: Option<TermId>,
            _p: Option<TermId>,
            _o: Option<TermId>,
            _g: GraphMatch,
        ) -> impl Iterator<Item = QuadIds> + '_ {
            std::iter::empty()
        }

        fn term_count(&self) -> u64 {
            u64::try_from({ usize::try_from(self.depth).expect("the depth fits") + 2 })
                .expect("bounded local count fits u64")
        }
    }

    // ── Fixtures and generators ────────────────────────────────────────────────────

    /// A dataset holding IRIs `a`..`d`, predicates `p`/`q`, a literal of each shape and
    /// quoted triples nested three deep, so a generated pattern's ground positions
    /// sometimes name a term the dataset holds and sometimes one it does not. Every
    /// triple term nests only in the OBJECT of another triple term and every asserted
    /// subject is an IRI, the RDF 1.2 term model the freeze gate enforces.
    fn dataset() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let a = b.intern_iri(&format!("{EX}a")).unwrap();
        let bb = b.intern_iri(&format!("{EX}b")).unwrap();
        let c = b.intern_iri(&format!("{EX}c")).unwrap();
        let p = b.intern_iri(&format!("{EX}p")).unwrap();
        let q = b.intern_iri(&format!("{EX}q")).unwrap();
        let plain = b.intern_literal(RdfLiteral::simple("plain")).unwrap();
        let one = b
            .intern_literal(RdfLiteral::typed(
                "1",
                "http://www.w3.org/2001/XMLSchema#integer",
            ))
            .unwrap();
        let t1 = b.intern_triple(a, p, bb).unwrap();
        let t2 = b.intern_triple(c, q, t1).unwrap();
        let t3 = b.intern_triple(a, p, t2).unwrap();
        let t4 = b.intern_triple(bb, p, t1).unwrap();
        b.push_quad(a, p, bb, None).unwrap();
        b.push_quad(bb, q, plain, None).unwrap();
        b.push_quad(c, p, one, None).unwrap();
        b.push_quad(a, q, t1, None).unwrap();
        b.push_quad(c, p, t2, None).unwrap();
        b.push_quad(a, q, t3, None).unwrap();
        b.push_quad(bb, q, t4, None).unwrap();
        b.freeze().expect("freeze")
    }

    /// Every term id `dataset` holds.
    fn ids(dataset: &RdfDataset) -> Vec<TermId> {
        (0..dataset.term_count())
            .map(|index| {
                TermId::from_index(u32::try_from(index).expect("the index fits"))
                    .expect("stored term index is representable")
            })
            .collect()
    }

    /// A compiled position over `COLUMNS` slot columns and the ids of `ids`.
    fn position(choices: &mut Choices, ids: &[TermId]) -> Pos {
        if !choices.spend() {
            return Pos::Slot(choices.choose(COLUMNS));
        }
        match choices.choose(5) {
            0 | 1 => Pos::Slot(choices.choose(COLUMNS)),
            2 => Pos::Bound(ids[choices.choose(ids.len())]),
            _ => Pos::Triple(
                Box::new(TriplePos {
                    s: position(choices, ids),
                    p: if choices.choose(2) == 0 {
                        Pos::Slot(choices.choose(COLUMNS))
                    } else {
                        Pos::Bound(ids[choices.choose(ids.len())])
                    },
                    o: position(choices, ids),
                })
                .into(),
            ),
        }
    }

    /// A compiled position that follows the structure of the term `id` names in
    /// `dataset`, with a slot or a ground constant in place of some components, so a
    /// binding against `id` sometimes succeeds and sometimes fails partway.
    fn mirroring(choices: &mut Choices, dataset: &RdfDataset, id: TermId) -> Pos {
        match choices.choose(6) {
            0 => Pos::Slot(choices.choose(COLUMNS)),
            1 => Pos::Bound(ids(dataset)[choices.choose(dataset.term_count())]),
            _ => match dataset.resolve(id) {
                TermRef::Triple { s, p, o } => Pos::Triple(
                    Box::new(TriplePos {
                        s: mirroring(choices, dataset, s),
                        p: if choices.choose(3) == 0 {
                            Pos::Slot(choices.choose(COLUMNS))
                        } else {
                            Pos::Bound(p)
                        },
                        o: mirroring(choices, dataset, o),
                    })
                    .into(),
                ),
                _ => Pos::Bound(id),
            },
        }
    }

    /// A ground quoted triple spelling one of the four triple terms `dataset` interns,
    /// so a generated ground quoted triple is sometimes one the dataset holds whole —
    /// an arbitrary ground triple over the vocabulary almost never is.
    fn held_triple(which: usize) -> TermPattern {
        let triple = |s: TermPattern, p: &str, o: TermPattern| {
            TermPattern::Triple(Child::new(TriplePattern {
                subject: s,
                predicate: NamedNodePattern::NamedNode(iri(p)),
                object: o,
            }))
        };
        let node = |local: &str| TermPattern::NamedNode(iri(local));
        let t1 = || triple(node("a"), "p", node("b"));
        let t2 = || triple(node("c"), "q", t1());
        match which {
            0 => t1(),
            1 => t2(),
            2 => triple(node("a"), "p", t2()),
            _ => triple(node("b"), "p", t1()),
        }
    }

    /// A term pattern over the fixture's vocabulary: variables, blank nodes, IRIs the
    /// dataset holds or lacks, literals of every shape, nested quoted triples, and the
    /// quoted triples the dataset holds.
    fn term_pattern(choices: &mut Choices) -> TermPattern {
        if !choices.spend() {
            return TermPattern::Variable(Variable::new(format!("v{}", choices.choose(3))));
        }
        match choices.choose(10) {
            9 => held_triple(choices.choose(4)),
            0 => TermPattern::Variable(Variable::new(format!("v{}", choices.choose(3)))),
            1 => TermPattern::BlankNode(BlankNode::new(format!("b{}", choices.choose(2)))),
            2 | 3 => TermPattern::NamedNode(iri(["a", "b", "c", "d"][choices.choose(4)])),
            4 => TermPattern::Literal(match choices.choose(4) {
                0 => Literal::new_simple("plain"),
                1 => Literal::new_typed(
                    "1",
                    NamedNode::new_unchecked("http://www.w3.org/2001/XMLSchema#integer"),
                ),
                2 => Literal::new_lang("say \"hi\"", "en", None),
                _ => Literal::new_lang("שלום", "he", Some(BaseDirection::Rtl)),
            }),
            _ => TermPattern::Triple(Child::new(triple_pattern(choices))),
        }
    }

    fn predicate(choices: &mut Choices) -> NamedNodePattern {
        match choices.choose(4) {
            0 => NamedNodePattern::Variable(Variable::new(format!("v{}", choices.choose(3)))),
            1 => NamedNodePattern::NamedNode(iri("q")),
            2 => NamedNodePattern::NamedNode(iri("missing")),
            _ => NamedNodePattern::NamedNode(iri("p")),
        }
    }

    fn triple_pattern(choices: &mut Choices) -> TriplePattern {
        TriplePattern {
            subject: term_pattern(choices),
            predicate: predicate(choices),
            object: term_pattern(choices),
        }
    }

    /// A position `depth` quoted triples deep: each level's subject is `leaf`, its
    /// predicate slot 0 and its object the next level, the deepest object slot 1.
    fn deep_position(depth: usize, leaf: TermId) -> Pos {
        let mut pos = Pos::Slot(1);
        for _ in 0..depth {
            pos = Pos::Triple(
                Box::new(TriplePos {
                    s: Pos::Bound(leaf),
                    p: Pos::Slot(0),
                    o: pos,
                })
                .into(),
            );
        }
        pos
    }

    /// A term pattern `depth` quoted triples deep: `<<(<a> <p> <<(… ?v …)>>)>>`.
    fn deep_term_pattern(depth: usize) -> TermPattern {
        let mut term = TermPattern::Variable(Variable::new("v"));
        for _ in 0..depth {
            term = TermPattern::Triple(Child::new(TriplePattern {
                subject: TermPattern::NamedNode(iri("a")),
                predicate: NamedNodePattern::NamedNode(iri("p")),
                object: term,
            }));
        }
        term
    }

    /// A rendering of a compiled position over a work list — `Pos` has no `Debug` —
    /// so two compilations can be compared structurally.
    fn render(pos: &Pos) -> String {
        use std::fmt::Write as _;
        enum Piece<'a> {
            Pos(&'a Pos),
            Text(&'static str),
        }
        let mut out = String::new();
        let mut pending = vec![Piece::Pos(pos)];
        while let Some(piece) = pending.pop() {
            match piece {
                Piece::Text(text) => out.push_str(text),
                Piece::Pos(Pos::Slot(c)) => write!(out, "?{c}").expect("a String write"),
                Piece::Pos(Pos::Bound(id)) => {
                    write!(out, "#{}", id.index()).expect("a String write");
                }
                Piece::Pos(Pos::Triple(t)) => {
                    out.push('(');
                    pending.extend([
                        Piece::Text(")"),
                        Piece::Pos(&t.o),
                        Piece::Text(" "),
                        Piece::Pos(&t.p),
                        Piece::Text(" "),
                        Piece::Pos(&t.s),
                    ]);
                }
            }
        }
        out
    }

    fn render_compiled(compiled: &Result<Option<Pos>, EvalError>) -> String {
        match compiled {
            Ok(Some(pos)) => render(pos),
            Ok(None) => "none".to_owned(),
            Err(error) => format!("error: {error}"),
        }
    }

    /// How many quoted-triple levels `pos` nests, counted over a work list.
    fn nesting(pos: &Pos) -> usize {
        let mut deepest = 0;
        let mut pending = vec![(pos, 0)];
        while let Some((pos, depth)) = pending.pop() {
            if let Pos::Triple(t) = pos {
                deepest = deepest.max(depth + 1);
                pending.extend([(&t.s, depth + 1), (&t.p, depth + 1), (&t.o, depth + 1)]);
            }
        }
        deepest
    }

    // ── The tests ──────────────────────────────────────────────────────────────────

    #[test]
    fn disconnected_and_folded_path_products_keep_their_relation_domains() {
        use super::{PlanSurvey, survey_pattern_plans};
        use crate::dataset_spec::ActiveDataset;
        use crate::property_fn::PropertyFunctionRegistry;

        let mut builder = RdfDatasetBuilder::new();
        let p = builder.intern_iri(&format!("{EX}p")).unwrap();
        let q = builder.intern_iri(&format!("{EX}q")).unwrap();
        for index in 0..100 {
            let [s, t, v, o] = ["s", "t", "v", "o"]
                .map(|local| builder.intern_iri(&format!("{EX}{local}{index}")).unwrap());
            builder.push_quad(s, p, t, None).unwrap();
            builder.push_quad(s, q, v, None).unwrap();
            builder.push_quad(t, q, o, None).unwrap();
        }
        for index in 0..10_000 {
            builder
                .intern_iri(&format!("{EX}unrelated{index}"))
                .unwrap();
        }
        let dataset = builder.freeze().expect("relation-domain dataset");
        for body in [
            "?a ex:p ?b . ?a ex:q ?c . ?d ex:p ?e . ?d ex:q ?f",
            "?a ex:p/ex:q ?b . ?c ex:p/ex:q ?d",
        ] {
            let text = format!("PREFIX ex: <{EX}> SELECT * WHERE {{ {body} }}");
            let purrdf_sparql_algebra::Query::Select { pattern, .. } =
                purrdf_sparql_algebra::SparqlParser::new()
                    .parse_query(&text)
                    .expect("query")
            else {
                panic!("SELECT")
            };
            let tree = crate::plan::Tree::build(&pattern);
            let mut survey = PlanSurvey::for_shape(tree.shape());
            survey_pattern_plans(
                dataset.as_ref(),
                &ActiveDataset::store_default(),
                GraphMatch::Default,
                &pattern,
                &PropertyFunctionRegistry::default(),
                &mut survey,
            )
            .expect("relation-domain forecast");
            let estimates = survey.estimates.iter().flatten().collect::<Vec<_>>();
            assert_eq!(
                estimates.len(),
                1,
                "the parser lowers the paths into one BGP"
            );
            assert_eq!(estimates[0].rows, 10_000, "{body}");
            assert_eq!(estimates[0].peak_rows, 10_000, "{body}");
            let mut context = crate::eval::EvalCtx::new(dataset.as_ref());
            let actual = crate::eval::eval(&pattern, &mut context).expect("product bag");
            assert_eq!(actual.len() as u64, estimates[0].rows, "{body}");
        }
    }

    /// The bound-slot test, the slot visit, the shape hash and — through the
    /// structural order it decides — the constrained test answer as their recursive
    /// references do, for every generated position.
    #[test]
    fn position_walks_agree_with_their_references_on_generated_positions() {
        let dataset = dataset();
        let ids = ids(&dataset);
        let mut nested = 0;
        for seed in 0..400_u64 {
            let mut choices = Choices::new(seed);
            let pos = position(&mut choices, &ids);
            nested += usize::from(matches!(pos, Pos::Triple(_)));
            let bound: Vec<bool> = (0..COLUMNS).map(|_| choices.choose(2) == 0).collect();
            let context = format!("seed {seed}: {}", render(&pos));
            assert_eq!(
                pos_has_bound_slot(&pos, &bound),
                reference_pos_has_bound_slot(&pos, &bound),
                "{context}"
            );
            let mut visited = Vec::new();
            for_each_slot(&pos, &mut |c| visited.push(c));
            let mut expected = Vec::new();
            reference_for_each_slot(&pos, &mut |c| expected.push(c));
            assert_eq!(visited, expected, "{context}");
            let mut ours = purrdf_hash::fixed::FixedHasher::default();
            hash_pos(&pos, &mut ours);
            let mut theirs = purrdf_hash::fixed::FixedHasher::default();
            reference_hash_pos(&pos, &mut theirs);
            assert_eq!(ours.finish(), theirs.finish(), "{context}");
            // `constrained` is private to `structural_order`: with nothing bound yet
            // and neither pattern connected, the order puts first whichever of the two
            // patterns has more constrained positions, the lower index on a tie — so
            // the generated position's constrained count decides it.
            let all_free = vec![false; COLUMNS];
            let generated_constrained = usize::from(reference_constrained(&pos, &all_free));
            let compiled = [
                CompiledPattern {
                    s: Pos::Slot(0),
                    p: Pos::Slot(1),
                    o: Pos::Slot(2),
                },
                CompiledPattern {
                    s: Pos::Slot(3),
                    p: Pos::Slot(3),
                    o: pos,
                },
            ];
            let expected_order = if generated_constrained > 0 {
                vec![1, 0]
            } else {
                vec![0, 1]
            };
            assert_eq!(structural_order(&compiled), expected_order, "{context}");
        }
        assert!(
            nested > 100,
            "the generator nests positions ({nested} of 400 are quoted triples)"
        );
    }

    /// Slot-key collection and the plan-introspection rendering answer as their
    /// recursive references do, for every generated triple pattern.
    #[test]
    fn explain_writes_literals_in_term_syntax_with_the_direction_token() {
        let rtl =
            TermPattern::Literal(Literal::new_lang("a\"b\\c", "ar", Some(BaseDirection::Rtl)));
        assert_eq!(term_pattern_to_string(&rtl), "\"a\\\"b\\\\c\"@ar--rtl");
        let ltr = TermPattern::Literal(Literal::new_lang("x", "en", Some(BaseDirection::Ltr)));
        assert_eq!(term_pattern_to_string(&ltr), "\"x\"@en--ltr");
        // A non-directional literal keeps its tag or datatype.
        let tagged = TermPattern::Literal(Literal::new_lang("x", "en", None));
        assert_eq!(term_pattern_to_string(&tagged), "\"x\"@en");
        let typed = TermPattern::Literal(Literal::new_typed(
            "1",
            NamedNode::new_unchecked("http://www.w3.org/2001/XMLSchema#integer"),
        ));
        assert_eq!(
            term_pattern_to_string(&typed),
            "\"1\"^^<http://www.w3.org/2001/XMLSchema#integer>"
        );
        // A backslash in the lexical form is escaped, not left to swallow the quote.
        let slash = TermPattern::Literal(Literal::new_simple("a\\"));
        assert_eq!(term_pattern_to_string(&slash), "\"a\\\\\"");
        let triple = TermPattern::Triple(Child::new(TriplePattern {
            subject: TermPattern::NamedNode(NamedNode::new_unchecked("http://example.org/s")),
            predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(
                "http://example.org/p",
            )),
            object: TermPattern::Variable(Variable::new("o")),
        }));
        assert_eq!(
            term_pattern_to_string(&triple),
            "<<( <http://example.org/s> <http://example.org/p> ?o )>>"
        );
    }

    #[test]
    fn slot_keys_and_rendering_agree_with_their_references_on_generated_patterns() {
        let mut nested = 0;
        for seed in 0..400_u64 {
            let mut choices = Choices::new(seed);
            let pattern = triple_pattern(&mut choices);
            nested += usize::from(
                matches!(pattern.subject, TermPattern::Triple(_))
                    || matches!(pattern.object, TermPattern::Triple(_)),
            );
            let mut keys = Vec::new();
            collect_triple_slot_keys(&pattern, &mut keys);
            let mut expected = Vec::new();
            reference_collect_triple_slot_keys(&pattern, &mut expected);
            assert_eq!(keys, expected, "seed {seed}: {pattern:?}");
            assert_eq!(slot_keys(&pattern).to_vec(), expected, "seed {seed}");
            for term in [&pattern.subject, &pattern.object] {
                assert_eq!(
                    term_pattern_to_string(term),
                    reference_term_pattern_to_string(term),
                    "seed {seed}: {term:?}"
                );
            }
            assert_eq!(
                triple_pattern_to_string(&pattern),
                format!(
                    "{} {} {} .",
                    reference_term_pattern_to_string(&pattern.subject),
                    named_node_pattern_to_string(&pattern.predicate),
                    reference_term_pattern_to_string(&pattern.object)
                ),
                "seed {seed}"
            );
        }
        assert!(
            nested > 100,
            "the generator nests patterns ({nested} of 400)"
        );
    }

    /// Compiling a term position gives the reference's answer AND makes the
    /// reference's dataset lookups, in the reference's order, for every generated
    /// pattern — nested structural triples, ground quoted triples looked up whole,
    /// and constants the dataset lacks alike.
    #[test]
    fn compilation_agrees_with_its_reference_on_generated_patterns() {
        let dataset = dataset();
        let recording = Recording::over(&dataset);
        let (mut structural, mut ground, mut absent) = (0, 0, 0);
        for seed in 0..600_u64 {
            let mut choices = Choices::new(seed);
            let pattern = triple_pattern(&mut choices);
            let schema = VarSchema::shared_resident(VarSchema::from_vars(slot_keys(&pattern)));
            for term in [&pattern.subject, &pattern.object] {
                let ours = compile_term(term, &schema, &recording);
                let our_log = recording.take_log();
                let theirs = reference_compile_term(term, &schema, &recording);
                let their_log = recording.take_log();
                assert_eq!(
                    render_compiled(&ours),
                    render_compiled(&theirs),
                    "seed {seed}: {term:?}"
                );
                assert_eq!(our_log, their_log, "seed {seed}: {term:?}");
                match &ours {
                    Ok(Some(Pos::Triple(_))) => structural += 1,
                    Ok(Some(Pos::Bound(_))) if matches!(term, TermPattern::Triple(_)) => {
                        ground += 1;
                    }
                    Ok(None) => absent += 1,
                    _ => {}
                }
            }
        }
        assert!(
            structural > 50 && ground > 10 && absent > 50,
            "the generator reaches every compilation outcome ({structural} structural, \
             {ground} ground quoted triples, {absent} absent)"
        );
    }

    /// Binding a position against a candidate gives the reference's verdict, leaves the
    /// row as the reference leaves it, and resolves the same terms in the same order,
    /// for every generated position and candidate.
    #[test]
    fn binding_agrees_with_its_reference_on_generated_positions() {
        let dataset = dataset();
        let all = ids(&dataset);
        let recording = Recording::over(&dataset);
        let (mut bound, mut refused) = (0, 0);
        for seed in 0..600_u64 {
            let mut choices = Choices::new(seed);
            let candidate = all[choices.choose(all.len())];
            let pos = if choices.choose(2) == 0 {
                mirroring(&mut choices, &dataset, candidate)
            } else {
                position(&mut choices, &all)
            };
            let row: Solution = (0..COLUMNS)
                .map(|_| {
                    (choices.choose(3) == 0)
                        .then(|| SolutionTerm::Existing(all[choices.choose(all.len())]))
                })
                .collect();
            let mut ours = row.clone();
            let our_verdict = bind_pos(&mut ours, &pos, candidate, &recording);
            let our_log = recording.take_log();
            let mut theirs = row;
            let their_verdict = reference_bind_pos(&mut theirs, &pos, candidate, &recording);
            let their_log = recording.take_log();
            let context = format!(
                "seed {seed}: {} against {}",
                render(&pos),
                candidate.index()
            );
            assert_eq!(our_verdict, their_verdict, "{context}");
            assert_eq!(ours, theirs, "{context}");
            assert_eq!(our_log, their_log, "{context}");
            if our_verdict {
                bound += 1;
            } else {
                refused += 1;
            }
        }
        assert!(
            bound > 50 && refused > 50,
            "the generator binds and refuses ({bound} bound, {refused} refused)"
        );
    }

    /// A position a hundred thousand quoted triples deep is tested for bound slots,
    /// visited, hashed and released; a term pattern as deep has its slot keys
    /// collected, is rendered and is compiled; and the compiled position is bound
    /// against a term chain as deep — all on a thread with a 128 KiB stack.
    #[test]
    fn a_hundred_thousand_level_position_is_walked_on_a_128_kib_stack() {
        purrdf_stack::on_stack(SMALL_STACK, || {
            let chain = Chain::new(DEPTH);
            let leaf = TermId::from_index(0).expect("stored term index is representable");
            let deep = deep_position(DEPTH, leaf);
            let bound = [false, true];
            assert!(pos_has_bound_slot(&deep, &bound));
            assert!(!pos_has_bound_slot(&deep, &[false, false]));
            let mut slots = 0;
            for_each_slot(&deep, &mut |_| slots += 1);
            assert_eq!(slots, DEPTH + 1);
            let mut hasher = purrdf_hash::fixed::FixedHasher::default();
            hash_pos(&deep, &mut hasher);
            let hash = hasher.finish();
            let mut again = purrdf_hash::fixed::FixedHasher::default();
            hash_pos(&deep_position(DEPTH, leaf), &mut again);
            assert_eq!(hash, again.finish());
            assert_eq!(
                structural_order(&[CompiledPattern {
                    s: Pos::Slot(0),
                    p: Pos::Slot(1),
                    o: deep_position(DEPTH, leaf),
                }]),
                vec![0]
            );

            // Binding: every level's subject is the leaf, every predicate binds slot 0
            // to the chain's predicate, and the deepest object binds slot 1.
            let mut row: Solution = [None, None].into_iter().collect();
            assert!(bind_pos(&mut row, &deep, chain.top(), &chain));
            assert_eq!(
                row.as_slice(),
                &[
                    Some(SolutionTerm::Existing(
                        TermId::from_index(1).expect("stored term index is representable")
                    )),
                    Some(SolutionTerm::Existing(leaf)),
                ]
            );
            // A row whose slot 0 already disagrees is refused at the first level.
            let mut disagreeing: Solution = [Some(SolutionTerm::Existing(leaf)), None]
                .into_iter()
                .collect();
            assert!(!bind_pos(&mut disagreeing, &deep, chain.top(), &chain));
            drop(deep);

            let term = deep_term_pattern(DEPTH);
            let mut keys = Vec::new();
            collect_triple_slot_keys(
                &TriplePattern {
                    subject: TermPattern::Variable(Variable::new("s")),
                    predicate: NamedNodePattern::NamedNode(iri("p")),
                    object: term.clone(),
                },
                &mut keys,
            );
            assert_eq!(keys, vec![Variable::new("s"), Variable::new("v")]);
            let rendered = term_pattern_to_string(&term);
            assert!(rendered.starts_with(&format!("<<( <{EX}a> <{EX}p> <<( <{EX}a> <{EX}p> ")));
            assert!(rendered.ends_with(&format!("?v{}", " )>>".repeat(DEPTH))));
            assert_eq!(
                rendered.len(),
                DEPTH * (format!("<<( <{EX}a> <{EX}p>  )>>").len()) + 2
            );

            let dataset = dataset();
            let schema = VarSchema::shared_resident(VarSchema::from_vars([Variable::new("v")]));
            let compiled = compile_term(&term, &schema, dataset.as_ref())
                .expect("compiles")
                .expect("every constant is held");
            assert_eq!(nesting(&compiled), DEPTH);
            drop(compiled);
        })
        .expect("spawn");
    }
}

#[cfg(test)]
mod survey_tests {
    //! The plan survey against its recursive reference over generated plans, and at a
    //! hundred thousand levels on a 128 KiB thread.

    use std::sync::Arc;

    use purrdf_core::{DatasetView, GraphMatch, RdfDataset, RdfDatasetBuilder, RdfLiteral};
    use purrdf_sparql_algebra::{
        Chain, Child, Expression, GraphPattern, GroundTerm, Literal, NamedNode, NamedNodePattern,
        NodeRef, OrderExpression, PropertyFunctionCall, PropertyPathExpression, TermPattern,
        TriplePattern, Variable,
    };

    use super::{EMPTY_SCOPE, PlanSurvey, record_call_estimate, survey_bgp, survey_pattern_plans};
    use crate::DetHashSet;
    use crate::VarSchema;
    use crate::dataset_spec::ActiveDataset;
    use crate::error::EvalError;
    use crate::governor::ledger::PlanEstimate;
    use crate::property_fn::{
        PfArgs, PfArity, PfCursor, PfRow, PropertyFunction, PropertyFunctionRegistry,
    };
    use crate::user_fn::Volatility;
    use purrdf_core::binding_pattern::BindingPattern;

    const EX: &str = "http://example.org/";
    const DEPTH: usize = 100_000;
    const SMALL_STACK: usize = 128 * 1024;
    /// The IRI of the one relation the registry holds.
    const RELATION: &str = "http://example.org/rel";
    /// An IRI no registry resolves.
    const UNKNOWN: &str = "http://example.org/unknown";
    /// What [`Declared`] declares it emits per invocation.
    const ROWS_PER_INVOCATION: u64 = 7;

    // ── The recursive reference ────────────────────────────────────────────────────

    /// The survey as a recursion over the algebra: each node's children in written order,
    /// a call priced after the whole subtree to its left. Pure positive islands use
    /// their shared physical schedule; the independent reference here checks the
    /// surrounding traversal and property-function pricing, not that cost heuristic.
    fn reference_survey<D: DatasetView>(
        dataset: &D,
        active_dataset: &ActiveDataset<D::Id>,
        active_graph: GraphMatch<D::Id>,
        pattern: &GraphPattern,
        relations: &PropertyFunctionRegistry<'_>,
        survey: &mut PlanSurvey,
    ) -> Result<(), EvalError> {
        if survey
            .shape
            .node_of(pattern)
            .is_some_and(|node| survey.shape.positive_region(node))
            && let Some(positive) = super::PositivePlan::build(
                super::Estimates::Exact,
                dataset,
                active_dataset,
                active_graph,
                pattern,
            )?
        {
            return positive.survey(dataset, active_dataset, active_graph, pattern, survey);
        }
        match pattern {
            GraphPattern::Bgp { patterns } => survey_bgp(
                dataset,
                active_dataset,
                active_graph,
                pattern,
                patterns,
                survey,
                &crate::workspace::QueryWorkspace::resident(),
            ),
            GraphPattern::Join { left, right }
            | GraphPattern::Lateral { left, right }
            | GraphPattern::Apply { left, right, .. } => {
                reference_survey(
                    dataset,
                    active_dataset,
                    active_graph,
                    left,
                    relations,
                    survey,
                )?;
                if let GraphPattern::PropertyFunction(call) = &**right {
                    let mut bound = DetHashSet::default();
                    crate::property_fn_plan::collect_certainly_bound(left, &mut bound);
                    record_call_estimate(
                        right,
                        call,
                        &VarSchema::from_vars(bound.iter().cloned()),
                        reference_predicted_rows(left, survey).unwrap_or(1),
                        relations,
                        survey,
                    )
                } else {
                    if matches!(pattern, GraphPattern::Join { .. })
                        && reference_seeded_right(
                            dataset,
                            active_dataset,
                            active_graph,
                            pattern,
                            left,
                            right,
                            false,
                            survey,
                        )?
                    {
                        return Ok(());
                    }
                    reference_survey(
                        dataset,
                        active_dataset,
                        active_graph,
                        right,
                        relations,
                        survey,
                    )
                }
            }
            GraphPattern::Union { arms } => {
                for arm in arms {
                    reference_survey(
                        dataset,
                        active_dataset,
                        active_graph,
                        arm,
                        relations,
                        survey,
                    )?;
                }
                Ok(())
            }
            GraphPattern::LeftJoin { left, right, .. } | GraphPattern::Minus { left, right } => {
                reference_survey(
                    dataset,
                    active_dataset,
                    active_graph,
                    left,
                    relations,
                    survey,
                )?;
                if matches!(pattern, GraphPattern::LeftJoin { .. })
                    && reference_seeded_right(
                        dataset,
                        active_dataset,
                        active_graph,
                        pattern,
                        left,
                        right,
                        true,
                        survey,
                    )?
                {
                    return Ok(());
                }
                reference_survey(
                    dataset,
                    active_dataset,
                    active_graph,
                    right,
                    relations,
                    survey,
                )
            }
            GraphPattern::Filter { inner, .. }
            | GraphPattern::Extend { inner, .. }
            | GraphPattern::Unfold { inner, .. }
            | GraphPattern::Project { inner, .. }
            | GraphPattern::ProjectStar { inner, .. }
            | GraphPattern::Distinct { inner }
            | GraphPattern::Reduced { inner }
            | GraphPattern::Slice { inner, .. }
            | GraphPattern::OrderBy { inner, .. }
            | GraphPattern::Group { inner, .. } => reference_survey(
                dataset,
                active_dataset,
                active_graph,
                inner,
                relations,
                survey,
            ),
            GraphPattern::Graph { name, inner } => {
                let inner_graph = match name {
                    NamedNodePattern::NamedNode(n) => {
                        let id = dataset
                            .term_id_by_value(&crate::convert::named_node_to_value(n))
                            .unwrap();
                        match id.filter(|&id| {
                            dataset.has_named_graph(id) && active_dataset.named_allows(id)
                        }) {
                            Some(id) => GraphMatch::Named(id),
                            None => {
                                survey.record(pattern, EMPTY_SCOPE);
                                return Ok(());
                            }
                        }
                    }
                    NamedNodePattern::Variable(_) => GraphMatch::Any,
                };
                reference_survey(
                    dataset,
                    active_dataset,
                    inner_graph,
                    inner,
                    relations,
                    survey,
                )
            }
            GraphPattern::PropertyFunction(call) => {
                record_call_estimate(pattern, call, &VarSchema::default(), 1, relations, survey)
            }
            GraphPattern::Values {
                variables,
                bindings,
            } => {
                survey.record(
                    pattern,
                    PlanEstimate::new(
                        bindings.len() as u64,
                        bindings.len() as u64,
                        variables.len() as u64,
                    ),
                );
                Ok(())
            }
            GraphPattern::Path { .. } | GraphPattern::Service { .. } => Ok(()),
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the recursive reference keeps the two operand scopes explicit"
    )]
    fn reference_seeded_right<D: DatasetView>(
        dataset: &D,
        active_dataset: &ActiveDataset<D::Id>,
        graph: GraphMatch<D::Id>,
        node: &GraphPattern,
        left: &GraphPattern,
        right: &GraphPattern,
        optional: bool,
        survey: &mut PlanSurvey,
    ) -> Result<bool, EvalError> {
        let driving_rows = reference_predicted_rows(left, survey).unwrap_or(1);
        let mut bound = DetHashSet::default();
        crate::property_fn_plan::collect_certainly_bound(left, &mut bound);
        let seed = super::SeedEstimate {
            schema: crate::eval::syntactic_schema(left).as_ref().clone(),
            bound: VarSchema::from_vars(bound),
            rows: if optional { 1 } else { driving_rows },
        };
        let Some(plan) = super::PositivePlan::build_seeded(
            super::Estimates::Exact,
            dataset,
            active_dataset,
            graph,
            right,
            &seed,
        )?
        else {
            return Ok(false);
        };
        plan.survey_seeded_admitted(
            dataset,
            active_dataset,
            graph,
            (right, Some(&seed)),
            survey,
            &crate::workspace::QueryWorkspace::resident(),
        )?;
        let mut estimate = survey
            .estimate_of(right)
            .expect("the driven relation was surveyed")
            .clone();
        estimate.columns = crate::eval::syntactic_schema(node).len() as u64;
        if optional {
            estimate.rows = driving_rows.saturating_mul(estimate.rows.max(1));
            estimate.peak_rows = estimate.peak_rows.max(estimate.rows);
        }
        survey.record(node, estimate);
        Ok(true)
    }

    /// [`super::predicted_rows`] as a recursion down a `LATERAL` chain's right spine.
    fn reference_predicted_rows(pattern: &GraphPattern, survey: &PlanSurvey) -> Option<u64> {
        if let Some(estimate) = survey.estimate_of(pattern) {
            return Some(estimate.rows);
        }
        match pattern {
            GraphPattern::Lateral { right, .. } => reference_predicted_rows(right, survey),
            GraphPattern::Filter { inner, .. }
            | GraphPattern::Extend { inner, .. }
            | GraphPattern::Unfold { inner, .. }
            | GraphPattern::Project { inner, .. }
            | GraphPattern::ProjectStar { inner, .. }
            | GraphPattern::Distinct { inner }
            | GraphPattern::Reduced { inner }
            | GraphPattern::Slice { inner, .. }
            | GraphPattern::OrderBy { inner, .. } => reference_predicted_rows(inner, survey),
            _ => None,
        }
    }

    // ── Fixtures ───────────────────────────────────────────────────────────────────

    /// A relation declaring one subject and one object argument, every mode free, and
    /// [`ROWS_PER_INVOCATION`] rows per call; never dispatched.
    #[derive(Debug)]
    struct Declared {
        modes: [BindingPattern; 1],
    }

    impl Declared {
        fn new() -> Self {
            Self {
                modes: [PfArity::new(1, 1).all_free_mode()],
            }
        }
    }

    /// The empty cursor [`Declared::open`] hands out.
    struct EmptyCursor;

    impl PfCursor for EmptyCursor {
        fn next(&mut self) -> Result<Option<PfRow>, EvalError> {
            Ok(None)
        }
    }

    impl PropertyFunction for Declared {
        fn volatility(&self) -> Volatility {
            Volatility::Stable
        }

        fn arity(&self) -> PfArity {
            PfArity::new(1, 1)
        }

        fn modes(&self) -> &[BindingPattern] {
            &self.modes
        }

        fn rows_per_invocation(&self, _mode: BindingPattern) -> u64 {
            ROWS_PER_INVOCATION
        }

        fn open<'cursor>(
            &self,
            _args: &PfArgs<'_>,
            _ceiling: Option<u64>,
        ) -> Result<Box<dyn PfCursor + 'cursor>, EvalError>
        where
            Self: 'cursor,
        {
            Ok(Box::new(EmptyCursor))
        }
    }

    fn relations() -> PropertyFunctionRegistry<'static> {
        let mut registry = PropertyFunctionRegistry::new();
        registry.register(RELATION, Arc::new(Declared::new()));
        registry
    }

    /// `<a> <p> <b>` and `<a> <q> "1"` in the default graph, `<b> <p> <c>` in `<g>`.
    fn dataset() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let a = b.intern_iri(&format!("{EX}a")).unwrap();
        let bb = b.intern_iri(&format!("{EX}b")).unwrap();
        let c = b.intern_iri(&format!("{EX}c")).unwrap();
        let p = b.intern_iri(&format!("{EX}p")).unwrap();
        let q = b.intern_iri(&format!("{EX}q")).unwrap();
        let g = b.intern_iri(&format!("{EX}g")).unwrap();
        let one = b
            .intern_literal(RdfLiteral::typed(
                "1",
                "http://www.w3.org/2001/XMLSchema#integer",
            ))
            .unwrap();
        b.push_quad(a, p, bb, None).unwrap();
        b.push_quad(a, q, one, None).unwrap();
        b.push_quad(bb, p, c, Some(g)).unwrap();
        b.freeze().expect("the fixture dataset")
    }

    /// A deterministic choice sequence.
    struct Choices {
        state: purrdf_testkit::rng::SplitMix64,
        budget: usize,
    }

    impl Choices {
        const fn new(seed: u64) -> Self {
            Self {
                state: purrdf_testkit::rng::SplitMix64::new(seed),
                budget: 24,
            }
        }

        /// One choice below `n`.
        fn choose(&mut self, n: usize) -> usize {
            self.state.below_usize(n)
        }

        /// Whether another nesting level may be spent.
        fn spend(&mut self) -> bool {
            if self.budget == 0 {
                return false;
            }
            self.budget -= 1;
            true
        }
    }

    fn iri(local: &str) -> NamedNode {
        NamedNode::new_unchecked(format!("{EX}{local}"))
    }

    fn var(name: &str) -> Variable {
        Variable::new(name)
    }

    fn call(iri_text: &str) -> GraphPattern {
        GraphPattern::PropertyFunction(PropertyFunctionCall {
            iri: iri_text.to_owned(),
            subject_args: vec![TermPattern::Variable(var("s"))],
            object_args: vec![TermPattern::Variable(var("o"))],
        })
    }

    /// The one-pattern `?s <p> ?o`.
    fn bgp() -> GraphPattern {
        GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(var("s")),
                predicate: NamedNodePattern::NamedNode(iri("p")),
                object: TermPattern::Variable(var("o")),
            }],
        }
    }

    /// One to three triple patterns: subjects and objects variable or ground, one
    /// predicate in five absent from the dataset, so both the ordered and the empty
    /// estimate arise.
    fn generated_bgp(choices: &mut Choices) -> GraphPattern {
        let count = 1 + choices.choose(3);
        let patterns = (0..count)
            .map(|k| TriplePattern {
                subject: if choices.choose(3) == 0 {
                    TermPattern::NamedNode(iri("a"))
                } else {
                    TermPattern::Variable(var(&format!("s{}", k % 2)))
                },
                predicate: NamedNodePattern::NamedNode(match choices.choose(5) {
                    0 => iri("missing"),
                    1 => iri("q"),
                    _ => iri("p"),
                }),
                object: match choices.choose(4) {
                    0 => TermPattern::NamedNode(iri("b")),
                    1 => TermPattern::Literal(Literal::new_simple("1")),
                    _ => TermPattern::Variable(var(&format!("o{k}"))),
                },
            })
            .collect();
        GraphPattern::Bgp { patterns }
    }

    fn leaf(choices: &mut Choices) -> GraphPattern {
        match choices.choose(8) {
            0..=3 => generated_bgp(choices),
            4 => call(RELATION),
            5 => call(UNKNOWN),
            6 => GraphPattern::Path {
                subject: TermPattern::Variable(var("s")),
                path: PropertyPathExpression::NamedNode(iri("p")),
                object: TermPattern::Variable(var("o")),
            },
            _ => GraphPattern::Values {
                variables: vec![var("s")],
                bindings: vec![vec![Some(GroundTerm::NamedNode(iri("a")))]],
            },
        }
    }

    fn pattern(choices: &mut Choices) -> GraphPattern {
        if !choices.spend() {
            return leaf(choices);
        }
        match choices.choose(18) {
            0 | 1 => leaf(choices),
            2 => GraphPattern::Join {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            3 => GraphPattern::Join {
                left: Child::new(pattern(choices)),
                right: Child::new(call(if choices.choose(3) == 0 {
                    UNKNOWN
                } else {
                    RELATION
                })),
            },
            4 => GraphPattern::Lateral {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            5 => GraphPattern::Lateral {
                left: Child::new(pattern(choices)),
                right: Child::new(call(RELATION)),
            },
            6 => {
                let first = pattern(choices);
                let second = pattern(choices);
                let rest: Vec<GraphPattern> =
                    (0..choices.choose(2)).map(|_| pattern(choices)).collect();
                GraphPattern::Union {
                    arms: Chain::new(first, second, rest),
                }
            }
            7 => GraphPattern::LeftJoin {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
                expression: None,
            },
            8 => GraphPattern::Minus {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            kind => {
                let inner = pattern(choices);
                wrapped(choices, kind, inner)
            }
        }
    }

    /// `inner` under the unary wrapper `kind` (9 to 17) names.
    fn wrapped(choices: &mut Choices, kind: usize, inner: GraphPattern) -> GraphPattern {
        let inner = Child::new(inner);
        let variable = |name: &str| Expression::Variable(var(name));
        match kind {
            9 => GraphPattern::Filter {
                expr: variable("s"),
                inner,
            },
            10 => GraphPattern::Extend {
                inner,
                variable: var("x"),
                expression: variable("s"),
            },
            11 => GraphPattern::Unfold {
                inner,
                expression: variable("s"),
                element: var("e"),
                companion: None,
            },
            12 => GraphPattern::Project {
                inner,
                variables: vec![var("s")],
            },
            13 => GraphPattern::Distinct { inner },
            14 => GraphPattern::Slice {
                inner,
                start: 0,
                length: Some(1),
            },
            15 => GraphPattern::OrderBy {
                inner,
                expression: vec![OrderExpression::Asc(variable("s"))],
            },
            16 => GraphPattern::Group {
                inner,
                variables: vec![var("s")],
                aggregates: Vec::new(),
            },
            _ => GraphPattern::Graph {
                name: match choices.choose(3) {
                    0 => NamedNodePattern::Variable(var("g")),
                    1 => NamedNodePattern::NamedNode(iri("g")),
                    _ => NamedNodePattern::NamedNode(iri("nowhere")),
                },
                inner,
            },
        }
    }

    /// How many calls of the registered relation `plan` attaches to the right of a
    /// `JOIN` or `LATERAL` whose left arm `survey` predicted: the calls priced against a
    /// driving bag rather than the identity table.
    fn driven_calls(plan: &GraphPattern, survey: &PlanSurvey) -> usize {
        let mut driven = 0;
        let mut pending = vec![NodeRef::Pattern(plan)];
        while let Some(node) = pending.pop() {
            if let NodeRef::Pattern(
                GraphPattern::Join { left, right } | GraphPattern::Lateral { left, right },
            ) = node
                && let GraphPattern::PropertyFunction(call) = &**right
                && call.iri == RELATION
                && survey.estimate_of(left).is_some()
            {
                driven += 1;
            }
            node.for_each_child(|child| pending.push(child));
        }
        driven
    }

    /// A survey's content in a comparable form: its join-order strings in order, and its
    /// estimates by node id.
    fn content(survey: &PlanSurvey) -> (Vec<String>, Vec<(usize, PlanEstimate)>) {
        let estimates: Vec<(usize, PlanEstimate)> = survey
            .estimates
            .iter()
            .enumerate()
            .filter_map(|(id, estimate)| estimate.clone().map(|estimate| (id, estimate)))
            .collect();
        (survey.orders.to_vec(), estimates)
    }

    // ── The tests ──────────────────────────────────────────────────────────────────

    /// The work-list survey records the same join orders in the same order, the same
    /// estimate at every node and the same outcome as the recursive reference, for
    /// every generated plan — and the generator reaches priced calls, calls driven by a
    /// surveyed left arm, `GRAPH`-scoped estimates and empty estimates.
    #[test]
    fn the_survey_agrees_with_its_recursive_reference_on_generated_plans() {
        let dataset = dataset();
        let active = ActiveDataset::store_default();
        let relations = relations();
        let mut priced_calls = 0;
        let mut driven = 0;
        let mut empty = 0;
        let mut ordered = 0;
        for seed in 0..400_u64 {
            let mut choices = Choices::new(seed);
            let plan = pattern(&mut choices);
            let tree = crate::plan::Tree::build(&plan);
            let mut ours = PlanSurvey::for_shape(tree.shape());
            let answered = survey_pattern_plans(
                &*dataset,
                &active,
                GraphMatch::Default,
                &plan,
                &relations,
                &mut ours,
            );
            let mut theirs = PlanSurvey::for_shape(tree.shape());
            let expected = reference_survey(
                &*dataset,
                &active,
                GraphMatch::Default,
                &plan,
                &relations,
                &mut theirs,
            );
            let context = format!("seed {seed}: {plan:?}");
            assert_eq!(
                answered.as_ref().map_err(ToString::to_string),
                expected.as_ref().map_err(ToString::to_string),
                "{context}"
            );
            assert_eq!(content(&ours), content(&theirs), "{context}");
            assert_eq!(ours.peak_cells(), theirs.peak_cells(), "{context}");
            empty += ours
                .estimates
                .iter()
                .flatten()
                .filter(|estimate| estimate.rows == 0)
                .count();
            priced_calls += ours
                .estimates
                .iter()
                .flatten()
                .filter(|estimate| estimate.rows == ROWS_PER_INVOCATION)
                .count();
            driven += driven_calls(&plan, &ours);
            ordered += usize::from(!ours.orders.is_empty());
        }
        assert!(priced_calls > 0, "some generated call is priced");
        assert!(
            driven > 0,
            "some priced call is driven by a surveyed left arm"
        );
        assert!(empty > 0, "some generated BGP is predicted empty");
        assert!(ordered > 0, "some generated BGP has an order to choose");
    }

    /// A plan a hundred thousand levels tall — wrappers around one BGP, a `LATERAL`
    /// chain ending in a call, and a `JOIN` spine of BGPs — is surveyed whole on a
    /// 128 KiB thread, with the estimate count each shape has by construction.
    #[test]
    fn a_hundred_thousand_levels_are_surveyed_on_a_128_kib_thread() {
        purrdf_stack::on_stack(SMALL_STACK, || {
            let dataset = dataset();
            let active = ActiveDataset::store_default();
            let relations = relations();
            let survey = |plan: &GraphPattern| {
                let tree = crate::plan::Tree::build(plan);
                let mut survey = PlanSurvey::for_shape(tree.shape());
                survey_pattern_plans(
                    &*dataset,
                    &active,
                    GraphMatch::Default,
                    plan,
                    &relations,
                    &mut survey,
                )
                .expect("the deep plan is surveyed");
                survey
            };

            let mut wrapped = bgp();
            for level in 0..DEPTH {
                wrapped = if level.is_multiple_of(2) {
                    GraphPattern::Project {
                        inner: Child::new(wrapped),
                        variables: vec![var("s")],
                    }
                } else {
                    GraphPattern::Filter {
                        expr: Expression::Variable(var("s")),
                        inner: Child::new(wrapped),
                    }
                };
            }
            assert_eq!(
                survey(&wrapped).estimates.iter().flatten().count(),
                1,
                "one BGP under the wrappers"
            );
            drop(wrapped);

            // Every level's right side is the level below; the innermost is the call,
            // driven by the BGP beside it.
            let mut chain = GraphPattern::Lateral {
                left: Child::new(bgp()),
                right: Child::new(call(RELATION)),
            };
            for _ in 1..DEPTH {
                chain = GraphPattern::Lateral {
                    left: Child::new(bgp()),
                    right: Child::new(chain),
                };
            }
            let surveyed = survey(&chain);
            assert_eq!(
                surveyed.estimates.iter().flatten().count(),
                DEPTH + 1,
                "a BGP per level and the call"
            );
            let mut innermost = &chain;
            while let GraphPattern::Lateral { right, .. } = innermost
                && matches!(**right, GraphPattern::Lateral { .. })
            {
                innermost = right;
            }
            let GraphPattern::Lateral { left, right } = innermost else {
                unreachable!("the chain's innermost node is a LATERAL");
            };
            let driving = surveyed
                .estimate_of(left)
                .expect("the left arm is predicted")
                .rows;
            assert_eq!(
                surveyed
                    .estimate_of(right)
                    .expect("the call is priced")
                    .rows,
                ROWS_PER_INVOCATION * driving,
                "the innermost call is priced against the BGP driving it"
            );
            drop(chain);

            let mut spine = bgp();
            for _ in 0..DEPTH {
                spine = GraphPattern::Join {
                    left: Child::new(spine),
                    right: Child::new(bgp()),
                };
            }
            assert_eq!(
                survey(&spine).estimates.iter().flatten().count(),
                2 * DEPTH + 1,
                "a BGP per level and every binding-driven join"
            );
            drop(spine);
        })
        .expect("spawn");
    }
}
