// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Solution modifiers and the `VALUES` / `GRAPH` graph-pattern nodes:
//! `Project`, `Distinct`, `Reduced`, `OrderBy`, `Slice`, plus inline `VALUES` data
//! and named-graph scoping.
//!
//! # Aggregate semantics: the deterministic reading this crate ships
//!
//! SPARQL 1.1/1.2 leave several corners of aggregate evaluation intentionally
//! underspecified — a conforming engine may pick any answer within the spec's
//! envelope. This crate picks ONE deterministic answer for each and documents
//! it here, so "what does GROUP_CONCAT return" has a single, testable meaning
//! rather than "any order the engine happened to produce."
//!
//! ## Row and group order (§18.6.1 "Aggregate Algebra")
//!
//! `Group` partitions the inner solution sequence into groups; this crate keeps
//! groups in **first-seen order** (the order their key first appears in the
//! inner sequence — see `eval_group`'s `groups` map, ordinal-assigned on first
//! insert) and keeps each group's own rows in **inner-operator order** (the
//! order `eval_group`'s row scan visits them, i.e. the order the ungrouped
//! input produced them). Every order-sensitive fold — `GROUP_CONCAT`'s
//! concatenation, `SAMPLE`'s "first value wins", a custom `OrderDependent`
//! aggregate — folds over rows in exactly that order, and `DISTINCT` (see
//! below) keeps the FIRST occurrence in that same order, never an arbitrary
//! one.
//!
//! ## `DISTINCT`
//!
//! Per §18.6.1's `Aggregation` definition, `DISTINCT` folds `Dedup(M(Ψ))`
//! rather than `M(Ψ)` — an order-preserving, duplicate-free view whose relative
//! order of first occurrences is preserved. This crate's dedup is exactly that:
//! the first occurrence (in row order, per the paragraph above) of an
//! equal-by-value tuple is kept, every later occurrence is discarded before it
//! ever reaches `step` — see `eval_aggregate`'s and `eval_custom_aggregate`'s
//! `seen` sets.
//!
//! ## `GROUP_CONCAT`'s result
//!
//! §18.6.1.7 defines `GroupConcat` as concatenating the sequence's elements
//! with `sep` between them — but leaves the sequence's own order unspecified
//! ("The order of the strings is not specified"), which is exactly the freedom
//! the paragraph above pins down: THIS crate concatenates in the row order
//! stated above (groups first-seen, rows inner-operator order, `DISTINCT`
//! keeping the first occurrence), producing a plain `xsd:string` of the
//! **lexical forms** joined by `sep` (default `" "` per §18.6.1.7, absent an
//! explicit `SEPARATOR`). See [`GroupConcatAccumulator`] and [`lexical_of`]
//! for which terms contribute a lexical form and which poison the fold.
//!
//! ## Aggregate error handling (§18.6.1's `ListEval`, and where this crate's
//! reading diverges)
//!
//! The spec's `ListEval` unifies two causes into one value: an expression that
//! raises a type error, and an expression that evaluates over an unbound
//! variable, BOTH become the single value `error` in the flattened list — and
//! `error` elements are then dropped before any set function runs (`Count`
//! counts "a bound, non-error value"; every other set function's `Flatten`
//! implicitly works over the error-free list the note under `ListEval` states:
//! "solutions containing error values are removed at the end of evaluating the
//! group and any aggregation functions").
//!
//! This crate's expression evaluation (`crate::vm`) cannot express that: its result is
//! `Result<Option<SolutionTerm>, EvalError>`, which has only three states — a
//! bound value, an honestly UNBOUND variable (`Ok(None)`), or a HARD evaluation
//! failure (`Err`, e.g. an XPath-function type error) — not the spec's single
//! unified `error`. `eval_aggregate`/`eval_custom_aggregate` map the spec's
//! "error → remove from the list" reading onto exactly ONE of those three: an
//! honestly unbound argument (`Ok(None)`) skips the row, matching the spec's
//! removal for THAT cause. A hard evaluation failure (`Err`) is propagated via
//! `?` and aborts the whole query, NOT removed-and-continued — diverging from
//! the spec's literal reading for that cause, but consistent with this crate's
//! hard-fail doctrine every other expression-evaluation seam already follows
//! (a raised type error is a defect to surface, never a solution to silently
//! vanish). `SUM`/`AVG` layer a THIRD, aggregate-specific error on top: a
//! non-numeric value (or a duration total no duration can hold) *poisons the
//! fold* — represented
//! as [`NumericFold`]'s chain going to `None` inside [`fold_numeric`] (see its
//! docs) — rather than raising `Err` — the SPARQL 1.1/1.2
//! aggregate algebra has no notion of a "poisoned" set-function result, but an
//! unbound aggregate OUTPUT is exactly the shape the spec already uses for
//! `MinList`/`MaxList`/`Sample`'s empty-group `error` (see below), so this
//! crate reuses that shape for a mid-fold numeric failure instead of aborting
//! the query over one bad group.
//!
//! ## `MIN`/`MAX` comparison order (§18.6.1.5 Min, §18.6.1.6 Max)
//!
//! Both are defined via the SPARQL `ORDER BY` total order (§15.1): `Min(S)` is
//! the first element of `Flatten(S)` ordered `ASC`; `Max(S)` is the first
//! element ordered `DESC`. This crate's [`fold_extreme`] runs the SAME
//! [`project`]/[`total_order`] relation `ORDER BY` itself runs (unbound < blank
//! < IRI < literal < triple; literals by comparability class, then value space,
//! then a deterministic syntactic fallback) — so a tie (neither strictly
//! less-than the other under
//! that order) keeps the EARLIER occurrence, exactly as `MinList`/`MaxList`'s
//! "first element of the ordered list" reading demands when the ordering does
//! not distinguish them. An empty group's spec answer is `error`
//! (`Card(L) = 0 ⇒ MinList(L) = error`); this crate reports that as unbound
//! (`None`), the same unbound-for-error reading `AVG`/`SAMPLE` already use for
//! their own empty-group `error` case.

mod compact_order;
pub(crate) mod owners;
pub(crate) mod top_k;
use crate::workspace::AdmittedVec;
pub(crate) use owners::order_permutation;
use owners::{DedupKey, DedupState};

use std::cmp::Ordering;
use std::sync::Arc;

use purrdf_core::{DatasetView, GraphMatch, TermValue, ViewTermId};
use purrdf_sparql_algebra::{
    AggregateExpression, AggregateFunction, Expression, GraphPattern, NamedNodePattern,
    OrderExpression, PropertyPathExpression, Variable,
};
use purrdf_xsd::exact::DivisionPolicy;
#[cfg(test)]
use purrdf_xsd::numeric_div;
use purrdf_xsd::{XsdDatatype, XsdValue, parse_by_iri, value_total_cmp};

use purrdf_xsd::datatype::XSD_STRING;

use crate::agg_fn::AggregateAccumulator as _;
use crate::convert::ground_term_to_workspace_value;
use crate::error::EvalError;
use crate::eval::EvalCtx;
#[cfg(test)]
use crate::expr::xsd_of;
use crate::governor::ChargePoint;
use crate::governor::lift::{Evaluated, Lift, Truncation};
use crate::parallel::{OrderedRows, par_loop_try_map_owned};
use crate::parsed_value::ParsedValue;
use crate::scratch::SolutionTerm;
use crate::solution::{RetainedRow, RowsBuilder, SolutionSeq, VarSchema};
use crate::user_fn::Volatility;

/// Inline `VALUES`: one solution per binding row, each cell an interned ground term
/// (or unbound for `UNDEF`).
// Out of line by design: see the thin-dispatcher invariant on `eval::eval_node`.
#[inline(never)]
pub(crate) fn eval_values<D: DatasetView + Sync>(
    variables: &[Variable],
    bindings: &[Vec<Option<purrdf_sparql_algebra::GroundTerm>>],
    ctx: &mut EvalCtx<'_, D>,
) -> Result<SolutionSeq<D::Id>, EvalError> {
    let mut source = ValuesRows::new(variables, ctx)?;
    let mut rows = RowsBuilder::new(&ctx.growth);
    while let Some(row) = source.next(bindings, ctx)? {
        rows.push_row(row)?;
    }
    Ok(SolutionSeq {
        schema: source.schema,
        rows: rows.finish()?,
    })
}

/// Inline bindings retain their algebra position, never another answer bag.
pub(crate) struct ValuesRows {
    pub(crate) schema: crate::solution::SharedSchema,
    produced: usize,
    semantic_ceiling: Option<usize>,
    cell_ceiling: Option<usize>,
    stopped: bool,
}

impl ValuesRows {
    pub(crate) fn new<D: DatasetView + Sync>(
        variables: &[Variable],
        ctx: &EvalCtx<'_, D>,
    ) -> Result<Self, EvalError> {
        let schema = if ctx.growth.is_bounded() {
            VarSchema::from_vars_admitted(variables.iter().cloned(), &ctx.growth)?
                .shared_admitted(&ctx.growth)?
        } else {
            VarSchema::interned(variables)
        };
        let cell_ceiling = ctx.cell_row_ceiling(schema.len());
        Ok(Self {
            schema,
            produced: 0,
            semantic_ceiling: ctx.row_ceiling(),
            cell_ceiling,
            stopped: false,
        })
    }

    pub(crate) fn stop(&mut self) {
        self.stopped = true;
    }

    pub(crate) const fn produced(&self) -> usize {
        self.produced
    }

    pub(crate) fn next<D: DatasetView + Sync>(
        &mut self,
        bindings: &[Vec<Option<purrdf_sparql_algebra::GroundTerm>>],
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<Option<RetainedRow<D::Id>>, EvalError> {
        if self.stopped {
            return Ok(None);
        }
        let Some(binding) = bindings.get(self.produced) else {
            return Ok(None);
        };
        let width = self.schema.len();
        // `VALUES` is 1:1 with its inline bindings, in order, so the pushed row ceiling is
        // simply how many of them are worth interning. Interning is not free — every ground
        // term goes through the scratch arena's value hash — so a `VALUES` block of ten
        // thousand rows under a `LIMIT 5` stops after five.
        if self
            .semantic_ceiling
            .is_some_and(|cap| self.produced >= cap)
        {
            self.stop();
            return Ok(None);
        }
        if self.cell_ceiling.is_some_and(|cap| self.produced >= cap) {
            let _ = ctx.observe_cells(self.produced.saturating_add(1), width);
            self.stop();
            return Ok(None);
        }
        let workspace = ctx.growth.clone();
        let row = RetainedRow::try_from_cells(
            width,
            binding.iter().map(|cell| {
                if let Some(ground) = cell {
                    // The PLAIN door, deliberately: an unbound cell here is not the
                    // §17.2 unbound RESULT, it is `UNDEF`, which is compatible with
                    // every solution — so degrading a term to `None` would delete a
                    // constraint and answer with MORE rows, silently. A `VALUES`
                    // cell is an algebra ground term, never an extension-computed
                    // value, and every way one arrives is gated upstream: query text
                    // by the SPARQL parser, a hand-built `Query` by
                    // `purrdf_sparql_algebra`'s algebra validator (which
                    // `PreparedQuery::rewritten` runs, and which refuses an
                    // "invalid language tag in query algebra" on this same profile),
                    // a `SparqlRequest` pre-binding by `crate::substitute`'s ingress
                    // — the one door the validator cannot see, because substitution
                    // happens after admission — and a SEP-0007 Values-Insertion row
                    // by the fact that its cells are already-admitted solution terms
                    // being put back. See `ScratchInterner::intern`.
                    let value = ground_term_to_workspace_value(ground, &ctx.growth)?;
                    ctx.intern_workspace_term(value)
                } else {
                    Ok(None)
                }
            }),
            &workspace,
        )?;
        self.produced = self
            .produced
            .checked_add(1)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        Ok(Some(row))
    }
}

// Specialize the one projection row loop after the whole-bag physical proof.
// Ordinary rows use the original cell builder; tracked rows retain each exact
// owner and column projection before publication.
macro_rules! eval_project_rows {
    ($seq:expr, $src:expr, $rows:expr, $workspace:expr, $columns:expr, $tracking:literal) => {{
        for row in $seq.rows.iter() {
            let cells = row.as_slice();
            if $tracking {
                let evidence = row.evidence().project_columns($columns)?;
                let projected = RetainedRow::from_cells(
                    $src.len(),
                    $src.iter()
                        .map(|source| source.and_then(|column| cells[column])),
                    $workspace,
                )?;
                $rows.push_row(projected.with_evidence(evidence, $workspace)?)?;
            } else {
                $rows.push_cells(
                    $src.len(),
                    $src.iter()
                        .map(|source| source.and_then(|column| cells[column])),
                )?;
            }
        }
    }};
}

// One authored projection kernel with caller-local iterator identities: sharing
// one generic closure made its outer bulk specialization a two-use outlined call.
// Bind each input once, in argument order, while retaining the safe container homes.
macro_rules! eval_project_sequence {
    ($seq:expr, $out:expr, $workspace:expr, $tracking:expr) => {{
        let seq = $seq;
        let out = $out;
        let workspace = $workspace;
        let tracking = $tracking || seq.rows.may_have_evidence_attachment();
        let mut evidence_columns = AdmittedVec::new(workspace);
        if tracking {
            for variable in out.vars() {
                evidence_columns.push(purrdf_core::evidence::aggregate_column_identity(
                    variable.as_str(),
                ))?;
            }
            evidence_columns.as_mut_slice().sort_unstable();
        }
        // For each projected column, the source column in the inner schema (if any).
        let mut src = crate::workspace::AdmittedVec::new(workspace);
        for variable in out.vars() {
            src.push(seq.schema.index_of(variable))?;
        }
        let mut rows = RowsBuilder::for_exact_len(seq.rows.len(), workspace)?;
        if tracking {
            eval_project_rows!(seq, src, rows, workspace, &evidence_columns, true);
        } else {
            eval_project_rows!(seq, src, rows, workspace, &evidence_columns, false);
        }
        SolutionSeq {
            schema: out,
            rows: rows.finish()?,
        }
    }};
}

pub(crate) fn finish_project<D: DatasetView + Sync>(
    node: &GraphPattern,
    variables: purrdf_sparql_algebra::ProjectionNames<'_>,
    lift: crate::governor::lift::DetachedLift,
    evaluated: Evaluated<D::Id>,
    ctx: &EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    let workspace = ctx.growth.clone();
    let layout = || {
        if workspace.is_bounded() {
            VarSchema::from_vars_admitted(variables.iter().cloned(), &workspace)?
                .shared_admitted(&workspace)
        } else {
            Ok(match variables {
                purrdf_sparql_algebra::ProjectionNames::Explicit(names) => {
                    VarSchema::interned(names)
                }
                purrdf_sparql_algebra::ProjectionNames::Star(names) => {
                    VarSchema::from_vars(names.iter().cloned()).shared_resident()
                }
            })
        }
    };
    let mut lift = lift.attach(node);
    let Some(seq) = lift.absorb(0, evaluated) else {
        let schema = layout()?;
        return Ok(lift.finish(SolutionSeq::empty(schema)));
    };
    let out = layout()?;
    if seq.schema.vars() == out.vars()
        && seq.rows.is_plain_resident(&workspace)
        && seq.rows.search_evidence().is_virtual()
        && !ctx.may_have_evidence()
    {
        return Ok(lift.finish(SolutionSeq {
            schema: out,
            rows: seq.rows,
        }));
    }
    let projected = eval_project_sequence!(&seq, out, &workspace, ctx.evidence_input.is_some());
    Ok(lift.finish(projected))
}

pub(crate) fn finish_dedup<D: DatasetView + Sync, const ADJACENT: bool>(
    node: &GraphPattern,
    lift: crate::governor::lift::DetachedLift,
    evaluated: Evaluated<D::Id>,
    ctx: &EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    let mut lift = lift.attach(node);
    let Some(seq) = lift.absorb(0, evaluated) else {
        return Ok(lift.withheld());
    };
    // A shared blank's column is not part of a solution: two rows that differ only
    // there are the same solution (see `crate::blank_scope`).
    let seq = crate::blank_scope::without_joined_blanks_admitted(seq, &ctx.growth)?;
    ctx.note_cursor_buffer(crate::eval::CursorBufferReason::DistinctKeys);
    if ctx.evidence_input.is_some() || seq.rows.may_have_evidence_attachment() {
        ctx.note_cursor_buffer(crate::eval::CursorBufferReason::EvidenceCoalescing);
    }
    Ok(lift.finish(dedup::<_, ADJACENT>(
        seq,
        &ctx.growth,
        ctx.evidence_input.is_some(),
    )?))
}

pub(crate) fn dedup_streaming_safe<D: DatasetView + Sync>(
    inner: &GraphPattern,
    ctx: &EvalCtx<'_, D>,
) -> bool {
    let native_evidence = !ctx.property_functions.is_empty()
        && (!ctx.user_functions.is_empty()
            || ctx.plan.as_ref().is_none_or(|plan| {
                let Some(node) = plan.node_of(inner) else {
                    return true;
                };
                let shape = plan.shape();
                (node.index()..shape.subtree_end(node).index()).any(|index| {
                    shape.kind(crate::plan::NodeId::from_index(index)).label() == "PropertyFunction"
                })
            }));
    ctx.evidence_input.is_none() && ctx.shapes.providers.is_empty() && !native_evidence
}

pub(crate) struct DeliveryDedup<I: ViewTermId> {
    state: DeliveryDedupState<I>,
}

enum DeliveryDedupState<I: ViewTermId> {
    Ordinary(DedupState<RetainedRow<I>, false>),
    Adjacent(DedupState<RetainedRow<I>, true>),
}

impl<I: ViewTermId> DeliveryDedup<I> {
    pub(crate) fn new(adjacent: bool, workspace: &crate::WorkspaceCapability) -> Self {
        Self {
            state: if adjacent {
                DeliveryDedupState::Adjacent(DedupState::new(workspace))
            } else {
                DeliveryDedupState::Ordinary(DedupState::new(workspace))
            },
        }
    }
    pub(crate) fn apply(
        &mut self,
        seq: SolutionSeq<I>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<SolutionSeq<I>, EvalError> {
        let seq = crate::blank_scope::without_joined_blanks_admitted(seq, workspace)?;
        match &mut self.state {
            DeliveryDedupState::Ordinary(state) => dedup_with_state(seq, state, workspace),
            DeliveryDedupState::Adjacent(state) => dedup_with_state(seq, state, workspace),
        }
    }
}

/// Drop duplicate rows, preserving first-seen order (SolutionTerm equality is exact
/// RDF-term identity — see the scratch-interner promotion rule).
fn dedup<I: ViewTermId, const ADJACENT: bool>(
    seq: SolutionSeq<I>,
    workspace: &crate::WorkspaceCapability,
    coalesce: bool,
) -> Result<SolutionSeq<I>, EvalError> {
    if coalesce || seq.rows.may_have_evidence_attachment() {
        let mut state = DedupState::<(RetainedRow<I>, usize), ADJACENT>::new(workspace);
        dedup_with_state(seq, &mut state, workspace)
    } else if seq.rows.is_plain_resident(workspace) {
        // In a complete bag the output owns every survivor for the entire
        // probe sequence. Only a delivery stream needs independent keys.
        let mut rows = RowsBuilder::new(workspace);
        let mut index = ResidentIndex::default();
        for row in seq.rows {
            let duplicate = if ADJACENT {
                rows.last() == Some(&row)
            } else {
                index
                    .probe(purrdf_hash::fixed::hash_one(&row), rows.len(), |i| {
                        rows[i] == row
                    })?
                    .is_some()
            };
            if !duplicate {
                rows.push_row(row)?;
            }
        }
        Ok(SolutionSeq {
            schema: seq.schema,
            rows: rows.finish()?,
        })
    } else {
        let mut state = DedupState::<RetainedRow<I>, ADJACENT>::new(workspace);
        dedup_with_state(seq, &mut state, workspace)
    }
}

fn dedup_with_state<K: DedupKey, const ADJACENT: bool>(
    seq: SolutionSeq<K::Id>,
    state: &mut DedupState<K, ADJACENT>,
    workspace: &crate::WorkspaceCapability,
) -> Result<SolutionSeq<K::Id>, EvalError> {
    let mut rows = RowsBuilder::new(workspace);
    for row in seq.rows {
        match state.survivor(&row, rows.len())? {
            Some(ordinal) if K::COALESCE => rows.combine_evidence(ordinal, row.evidence())?,
            Some(_) => {}
            None => rows.push_row(row)?,
        }
    }
    Ok(SolutionSeq {
        schema: seq.schema,
        rows: rows.finish()?,
    })
}

/// Complete the original slice after its child returns. The ordinary node
/// worklist retains `lift` and the local cap while that child is suspended.
pub(crate) fn finish_slice<D: DatasetView + Sync>(
    node: &GraphPattern,
    start: usize,
    length: Option<usize>,
    lift: crate::governor::lift::DetachedLift,
    child: Evaluated<D::Id>,
    ctx: &EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    let mut lift = lift.attach(node);
    let Some(seq) = lift.absorb(0, child) else {
        return Ok(lift.withheld());
    };
    let mut rows;
    if ctx.candidate_scope.is_some() {
        rows = RowsBuilder::new(&ctx.growth);
        // Unknown membership belongs to the separate evidence partition. It
        // neither consumes an established offset/depth nor disappears because
        // an established prefix is full. Keep the original interleaving.
        let mut position = 0usize;
        let mut selected = 0usize;
        for row in seq.rows {
            if row.evidence().is_undecided() {
                rows.push_row(row)?;
            } else {
                if position >= start && length.is_none_or(|limit| selected < limit) {
                    rows.push_row(row)?;
                    selected = selected
                        .checked_add(1)
                        .ok_or(EvalError::WorkspaceBoundOverflow)?;
                }
                position = position
                    .checked_add(1)
                    .ok_or(EvalError::WorkspaceBoundOverflow)?;
            }
        }
    } else {
        let limit = length.unwrap_or(usize::MAX);
        if start == 0 && limit >= seq.rows.len() && unobserved_rows(ctx, &seq.rows) {
            return Ok(lift.finish(seq));
        }
        let count = seq.rows.len().saturating_sub(start).min(limit);
        rows = RowsBuilder::for_exact_len(count, &ctx.growth)?;
        for row in seq.rows.into_iter().skip(start).take(limit) {
            rows.push_row(row)?;
        }
    }
    Ok(lift.finish(SolutionSeq {
        schema: seq.schema,
        rows: rows.finish()?,
    }))
}

#[cfg(test)]
std::thread_local! {
    /// Successful ORDER windows, key comparisons and root projections on the
    /// driving thread. This is observation only, with no shipping storage.
    static ORDER_WINDOW_WORK: std::cell::Cell<(usize, usize, usize)> =
        const { std::cell::Cell::new((0, 0, 0)) };
}

pub(crate) enum OrderLink<'e> {
    Borrowed(&'e [OrderExpression]),
    Copied(crate::expr::PreparedPattern),
}

/// Row-major ORDER key execution. Each original row moves through its keys
/// and into the retained input-order bag without copying its cells.
pub(crate) struct OrderSequence<'e, I: ViewTermId> {
    schema: crate::solution::SharedSchema,
    rows: crate::solution::OrderRows<I>,
    row: Option<RetainedRow<I>>,
    linked: AdmittedVec<Option<crate::vm::Linked<'e, I>>>,
    active: Option<crate::vm::RowExpressionFrame<'e, I>>,
    values: OrderValues,
    lift: crate::governor::lift::DetachedLift,
    key: usize,
    window: Option<std::ops::Range<usize>>,
}

enum ResidentOrderValue {
    Computed(crate::scratch::ScratchId),
    Owned(TermValue),
}

impl ResidentOrderValue {
    fn term<'a>(&'a self, scratch: &'a crate::scratch::ScratchInterner) -> &'a TermValue {
        match self {
            Self::Computed(id) => scratch.computed_value(*id),
            Self::Owned(term) => term,
        }
    }
}

enum OrderValues {
    Owned(AdmittedVec<Option<crate::WorkspaceTerm>>),
    Resident(AdmittedVec<Option<ResidentOrderValue>>),
}

impl OrderValues {
    fn push<D: DatasetView + Sync>(
        &mut self,
        term: Option<SolutionTerm<D::Id>>,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<(), EvalError> {
        let own = |term| {
            ctx.scratch
                .try_owned_value_of(ctx.dataset, term, &ctx.growth, |error| {
                    ctx.workspace.source_error(error)
                })
        };
        match self {
            Self::Owned(values) => values.push(term.map(own).transpose()?),
            Self::Resident(values) => values.push(
                term.map(|term| match term {
                    SolutionTerm::Computed(id) => Ok(ResidentOrderValue::Computed(id)),
                    SolutionTerm::Existing(_) => own(term)?
                        .into_resident()
                        .map(ResidentOrderValue::Owned)
                        .map_err(|_| EvalError::internal("resident ORDER received a bounded term")),
                })
                .transpose()?,
            ),
        }
    }

    fn project<'a>(
        &'a self,
        scratch: &'a crate::scratch::ScratchInterner,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<AdmittedVec<OwnedSortKey<'a>>, EvalError> {
        match self {
            Self::Owned(values) => AdmittedVec::try_from_iter_admitted(
                values
                    .iter()
                    .map(|value| project_admitted(value.as_deref(), workspace)),
                workspace,
            ),
            Self::Resident(values) => AdmittedVec::try_from_iter_admitted(
                values.iter().map(|value| {
                    let term = value.as_ref().map(|value| value.term(scratch));
                    project_admitted(term, workspace)
                }),
                workspace,
            ),
        }
    }
}

/// Select a single winner with two projected rows of scratch. The key
/// expressions have already run in input order.
fn first_order_ordinal<'a>(
    values: &'a [Option<ResidentOrderValue>],
    projection: &ResidentOrderProjection<'a>,
) -> Result<usize, EvalError> {
    let width = projection.expressions.len();
    let mut best = AdmittedVec::with_capacity(width, projection.workspace)?;
    let mut candidate = AdmittedVec::with_capacity(width, projection.workspace)?;
    let mut ordinal = 0;
    for (index, row) in values.chunks_exact(width).enumerate() {
        if best.is_empty() {
            projection.project_row(row, &mut best)?;
        } else if projection.project_better(row, &best, &mut candidate, false)? {
            std::mem::swap(&mut best, &mut candidate);
            ordinal = index;
        }
        candidate.clear();
    }
    Ok(ordinal)
}

struct ResidentOrderProjection<'a> {
    expressions: &'a [OrderExpression],
    scratch: &'a crate::scratch::ScratchInterner,
    workspace: &'a crate::WorkspaceCapability,
    #[cfg(test)]
    comparisons: std::cell::Cell<usize>,
    #[cfg(test)]
    projections: std::cell::Cell<usize>,
}

impl<'a> ResidentOrderProjection<'a> {
    fn project_cell(
        &self,
        cell: Option<&'a ResidentOrderValue>,
    ) -> Result<OwnedSortKey<'a>, EvalError> {
        #[cfg(test)]
        self.projections.set(self.projections.get() + 1);
        let term = cell.map(|value| value.term(self.scratch));
        project_admitted(term, self.workspace)
    }

    fn project_row(
        &self,
        row: &'a [Option<ResidentOrderValue>],
        keys: &mut AdmittedVec<OwnedSortKey<'a>>,
    ) -> Result<(), EvalError> {
        for cell in row {
            keys.push_reserved(self.project_cell(cell.as_ref())?);
        }
        Ok(())
    }

    /// Test the candidate against the current boundary. A losing prefix
    /// settles the row before any remaining keys need projection.
    fn project_better(
        &self,
        row: &'a [Option<ResidentOrderValue>],
        boundary: &[OwnedSortKey<'a>],
        candidate: &mut AdmittedVec<OwnedSortKey<'a>>,
        reversed: bool,
    ) -> Result<bool, EvalError> {
        #[cfg(test)]
        self.comparisons.set(self.comparisons.get() + 1);
        let winner = if reversed {
            Ordering::Greater
        } else {
            Ordering::Less
        };
        for (column, ((cell, incumbent), expression)) in
            row.iter().zip(boundary).zip(self.expressions).enumerate()
        {
            let key = self.project_cell(cell.as_ref())?;
            let order = compare_key_admitted(&key, incumbent, expression, self.workspace)?;
            if order != Ordering::Equal && order != winner {
                return Ok(false);
            }
            candidate.push_reserved(key);
            if order == winner {
                self.project_row(&row[column + 1..], candidate)?;
                return Ok(true);
            }
        }
        // The candidate has a later original ordinal, so wins a suffix tie.
        Ok(reversed)
    }
}

/// Retain projected keys for the heap slots and one candidate row.
/// The original ordinal breaks ties independently of the slot assigned.
fn projected_order_heap<'a>(
    values: &'a [Option<ResidentOrderValue>],
    projection: &ResidentOrderProjection<'a>,
    page: std::ops::Range<usize>,
    reversed: bool,
) -> Result<AdmittedVec<usize>, EvalError> {
    let width = projection.expressions.len();
    let workspace = projection.workspace;
    let keep = page.end;
    let cells = keep
        .checked_mul(width)
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    let mut heap = AdmittedVec::with_capacity(keep, workspace)?;
    let mut ordinals = AdmittedVec::with_capacity(keep, workspace)?;
    let mut retained = AdmittedVec::with_capacity(cells, workspace)?;
    let mut candidate = AdmittedVec::with_capacity(width, workspace)?;
    let slot_keys = |slot: usize| slot * width..(slot + 1) * width;
    let orient = |order: Ordering| if reversed { order.reverse() } else { order };
    let compare_slots = |keys: &[OwnedSortKey<'a>], ordinals: &[usize], left, right| {
        #[cfg(test)]
        projection.comparisons.set(projection.comparisons.get() + 1);
        compare_keys_admitted(
            &keys[slot_keys(left)],
            &keys[slot_keys(right)],
            projection.expressions,
            workspace,
        )
        .map(|order| orient(order.then_with(|| ordinals[left].cmp(&ordinals[right]))))
    };
    for (ordinal, row) in values.chunks_exact(width).enumerate() {
        if heap.len() < keep {
            projection.project_row(row, &mut retained)?;
            heap.push_reserved(ordinals.len());
            ordinals.push_reserved(ordinal);
            owners::window_sift_up(heap.as_mut_slice(), &mut |left, right| {
                compare_slots(&retained, &ordinals, left, right)
            })?;
            continue;
        }
        let worst = heap[0];
        let range = slot_keys(worst);
        if projection.project_better(row, &retained[range.clone()], &mut candidate, reversed)? {
            for (old, new) in retained.as_mut_slice()[range]
                .iter_mut()
                .zip(candidate.as_mut_slice())
            {
                std::mem::swap(old, new);
            }
            ordinals.as_mut_slice()[worst] = ordinal;
            owners::window_sift_down(heap.as_mut_slice(), &mut |left, right| {
                compare_slots(&retained, &ordinals, left, right)
            })?;
        }
        candidate.clear();
    }
    owners::sort_heap_page(heap.as_mut_slice(), page.start, &mut |left, right| {
        compare_slots(&retained, &ordinals, left, right)
    })?;
    for slot in heap.as_mut_slice() {
        *slot = ordinals[*slot];
    }
    Ok(heap)
}

#[expect(
    clippy::large_enum_variant,
    reason = "the ORDER sequence moves into the driver's admitted frame"
)]
pub(crate) enum OrderStart<'e, I: ViewTermId> {
    Page(Evaluated<I>),
    Complete(Evaluated<I>),
    Sequence(OrderSequence<'e, I>),
}

#[expect(
    clippy::large_enum_variant,
    reason = "the suspended ORDER sequence already has an admitted owner"
)]
pub(crate) enum OrderStep<'e, 'd, I: ViewTermId> {
    Page(Evaluated<I>),
    Complete(Evaluated<I>),
    Suspend(OrderSequence<'e, I>, crate::vm::Suspend<'d>),
}

pub(crate) fn unobserved_rows<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    rows: &crate::solution::RowBag<D::Id>,
) -> bool {
    rows.is_plain_resident(&ctx.growth)
        && rows.search_evidence().is_virtual()
        && unobserved_context(ctx)
}

fn unobserved_context<D: DatasetView + Sync>(ctx: &EvalCtx<'_, D>) -> bool {
    ctx.governors.is_none()
        && ctx.ledger.is_none()
        && ctx.exact_deferral.is_none()
        && ctx.candidate_scope.is_none()
        && ctx.evidence_answer.is_none()
        && ctx.evidence_search.is_none()
        && ctx.evidence_verdict.is_none()
        && ctx.evidence_stop.is_none()
        && !ctx.may_have_evidence()
}

pub(crate) fn begin_order_child_with_owner<'e, D: DatasetView + Sync>(
    node: &GraphPattern,
    expressions: &[OrderExpression],
    owner: &OrderLink<'e>,
    lift: crate::governor::lift::DetachedLift,
    child: Evaluated<D::Id>,
    window: Option<(usize, usize)>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<OrderStart<'e, D::Id>, EvalError> {
    let mut lift = lift.attach(node);
    let Some(seq) = lift.absorb(0, child) else {
        return Ok(OrderStart::Complete(lift.withheld()));
    };
    ctx.note_cursor_buffer(crate::eval::CursorBufferReason::OrderedInput);
    let cells = seq
        .rows
        .len()
        .checked_mul(expressions.len())
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    // Computed ids refer to immutable values in the query arena. Borrow those
    // values after expression evaluation ends so no arena borrow crosses a
    // suspended expression. Retain the original admission path for governed
    // and fallible workspaces.
    let reuse_computed = window.is_some() && unobserved_rows(ctx, &seq.rows);
    let mut linked = AdmittedVec::with_capacity(expressions.len(), &ctx.growth)?;
    if let OrderLink::Borrowed(original) = owner
        && !std::ptr::eq(*original, expressions)
    {
        return Err(EvalError::internal("ORDER changed its expression owner"));
    }
    for (index, order) in expressions.iter().enumerate() {
        let (OrderExpression::Asc(expression) | OrderExpression::Desc(expression)) = order;
        let program = crate::vm::program_at(ctx, node, expression)?;
        let key = match owner {
            OrderLink::Borrowed(original) => {
                let original = *original;
                let (OrderExpression::Asc(expression) | OrderExpression::Desc(expression)) =
                    &original[index];
                crate::vm::Linked::link_admitted(program, expression, &seq.schema, ctx)?
            }
            OrderLink::Copied(pattern) => crate::vm::Linked::link_copied_filter_owner_admitted(
                program,
                expression,
                pattern.clone(),
                &seq.schema,
                ctx,
            )?,
        };
        linked.push(Some(key))?;
    }
    // A finite slice can hide every row outside its page only in the
    // absence of output observers. Overflow retains the full ordering.
    let window = window.and_then(|(start, length)| {
        let end = start.checked_add(length)?.min(seq.rows.len());
        (start < end && reuse_computed).then_some(start..end)
    });
    if let Some(page) = &window
        && (1..=8).contains(&expressions.len())
        && crate::engine::Sequencing::for_view::<D>() == crate::engine::Sequencing::Free
        && !crate::expr::observes_numeric_cost(ctx)
        && ctx.expression_barrier.observed().is_none()
        && let Some(mut order) =
            compact_order::select(ctx, &seq.rows, expressions, &linked, page.clone())?
    {
        let rows = seq
            .rows
            .place_ordered_page_admitted(order.as_mut_slice(), &ctx.growth)?;
        return Ok(OrderStart::Page(lift.finish(SolutionSeq {
            schema: seq.schema,
            rows,
        })));
    }
    Ok(OrderStart::Sequence(OrderSequence {
        schema: seq.schema,
        rows: crate::solution::OrderRows::new(seq.rows, &ctx.growth),
        row: None,
        linked,
        active: None,
        values: if reuse_computed {
            OrderValues::Resident(AdmittedVec::with_capacity(cells, &ctx.growth)?)
        } else {
            OrderValues::Owned(AdmittedVec::with_capacity(cells, &ctx.growth)?)
        },
        lift: lift.detach(),
        key: 0,
        window,
    }))
}

impl<'e, I: ViewTermId> OrderSequence<'e, I> {
    pub(crate) fn expression_index(&self) -> usize {
        self.key
    }

    pub(crate) fn step<'d, D: DatasetView<Id = I> + Sync>(
        mut self,
        node: &GraphPattern,
        expressions: &[OrderExpression],
        ctx: &mut EvalCtx<'d, D>,
    ) -> Result<OrderStep<'e, 'd, I>, EvalError> {
        if expressions.len() != self.linked.len() {
            return Err(EvalError::internal("ORDER changed its key count"));
        }
        let direct = matches!(&self.values, OrderValues::Resident(_))
            && ctx.expression_barrier.observed().is_none()
            && !crate::expr::observes_numeric_cost(ctx);
        if let Some(mut frame) = self.active.take() {
            match frame.poll(ctx)? {
                crate::vm::VmStep::Suspend(request) => {
                    self.active = Some(frame);
                    return Ok(OrderStep::Suspend(self, request));
                }
                crate::vm::VmStep::Value(value) => {
                    let (linked, row, term, _evidence) = frame.finish_term(value)?;
                    self.linked[self.key] = Some(linked);
                    self.values.push(term, ctx)?;
                    self.key += 1;
                    self.row = Some(row);
                }
            }
        }
        // Keep the link and its stack in the same slot across rows. Only
        // a child request needs the movable owner used by the worklist.
        while let Some(row) = self.row.take().or_else(|| self.rows.take_next()) {
            while self.key < self.linked.len() {
                let slot = &mut self.linked[self.key];
                let linked = slot.as_mut().expect("unsuspended ORDER key has a link");
                if direct && let Some(term) = linked.sole_variable(&row) {
                    self.values.push(term, ctx)?;
                } else {
                    let mut state = crate::vm::RowExpressionState::begin(linked, ctx)?;
                    match state.poll(linked, &row, ctx)? {
                        crate::vm::VmStep::Value(term) => {
                            let _evidence = linked.result_evidence()?;
                            self.values.push(term, ctx)?;
                        }
                        crate::vm::VmStep::Suspend(request) => {
                            let linked = slot.take().expect("the current ORDER link is present");
                            self.active = Some(state.into_frame(linked, row));
                            return Ok(OrderStep::Suspend(self, request));
                        }
                    }
                }
                self.key += 1;
            }
            self.rows.put_back(row)?;
            self.key = 0;
        }
        let rows = self.rows.finish()?;
        let width = expressions.len();
        // Recheck the owner and observers after any expression suspension.
        let window = self.window.filter(|page| {
            let prefix = page.end < rows.len()
                && (rows.can_order_sparse_page(page.end, &ctx.growth)
                    || page.end <= rows.len() / 2);
            let narrow_page = page.start != 0 && page.len() <= rows.len() / 8;
            (prefix || narrow_page) && unobserved_rows(ctx, &rows)
        });
        let heap_page = |page: &std::ops::Range<usize>| {
            let length = rows.len();
            let tail = length - page.start;
            if tail < page.end && rows.can_order_sparse_page(tail, &ctx.growth) {
                Some((length - page.end..tail, true))
            } else if rows.can_order_sparse_page(page.end, &ctx.growth) {
                Some((page.clone(), false))
            } else {
                None
            }
        };
        // Sparse windows need only the projected keys for the kept rows and
        // one candidate. Work observers keep the original preparation phase.
        if width != 0
            && let Some(page) = &window
            && let Some((retained_page, reversed)) = heap_page(page)
            && !crate::expr::observes_numeric_cost(ctx)
            && ctx.expression_barrier.observed().is_none()
            && let OrderValues::Resident(values) = &self.values
        {
            let projection = ResidentOrderProjection {
                expressions,
                scratch: &ctx.scratch,
                workspace: &ctx.growth,
                #[cfg(test)]
                comparisons: std::cell::Cell::new(0),
                #[cfg(test)]
                projections: std::cell::Cell::new(0),
            };
            let rows = if page.end == 1 {
                let mut ordinal = first_order_ordinal(values, &projection)?;
                rows.place_ordered_page_admitted(std::slice::from_mut(&mut ordinal), &ctx.growth)?
            } else {
                let mut order =
                    projected_order_heap(values, &projection, retained_page.clone(), reversed)?;
                let selected = &mut order.as_mut_slice()[retained_page];
                if reversed {
                    selected.reverse();
                }
                rows.place_ordered_page_admitted(selected, &ctx.growth)?
            };
            #[cfg(test)]
            ORDER_WINDOW_WORK.with(|work| {
                let (windows, previous_comparisons, projections) = work.get();
                work.set((
                    windows + 1,
                    previous_comparisons + projection.comparisons.get(),
                    projections + projection.projections.get(),
                ));
            });
            return Ok(OrderStep::Page(self.lift.attach(node).finish(
                SolutionSeq {
                    schema: self.schema,
                    rows,
                },
            )));
        }
        let keys = self.values.project(&ctx.scratch, &ctx.growth)?;
        if crate::expr::observes_numeric_cost(ctx) || ctx.growth.is_bounded() {
            let cost = sort_keys_numeric_cost_admitted(
                &keys.iter().map(|key| &key.key),
                keys.len(),
                width,
                &ctx.growth,
            )?;
            if !crate::expr::numeric_step_admitted(ctx, cost) {
                let tripped = ctx
                    .expression_barrier
                    .observed()
                    .expect("a refused numeric charge records its trip");
                return Ok(OrderStep::Complete(Evaluated::Truncated(
                    Truncation::barred_at(node, tripped, self.schema),
                )));
            }
        }
        #[cfg(test)]
        let comparisons = std::cell::Cell::new(0usize);
        let compare = |left, right| {
            #[cfg(test)]
            comparisons.set(comparisons.get() + 1);
            compare_keys_admitted(
                &keys[left * width..],
                &keys[right * width..],
                expressions,
                &ctx.growth,
            )
        };
        let has_window = window.is_some();
        let rows = if let Some(page) = window {
            // Numeric and output observers retain the original full sort. The
            // earlier numeric phase is unchanged here, but no governor, ledger
            // or deferred account can mistake its merge bound for heap work.
            let mut order = owners::window_order(rows.len(), page.clone(), &ctx.growth, compare)?;
            rows.place_ordered_page_admitted(&mut order.as_mut_slice()[page], &ctx.growth)?
        } else {
            let order = order_permutation(rows.len(), &ctx.growth, compare)?;
            rows.ordered_admitted(order, &ctx.growth)?
        };
        #[cfg(test)]
        ORDER_WINDOW_WORK.with(|work| {
            let (windows, previous_comparisons, projections) = work.get();
            work.set((
                windows + usize::from(has_window),
                previous_comparisons + comparisons.get(),
                projections + keys.len(),
            ));
        });
        if let Some(tripped) = ctx.expression_barrier.observed() {
            return Ok(OrderStep::Complete(Evaluated::Truncated(
                Truncation::barred_at(node, tripped, self.schema),
            )));
        }
        let done = self.lift.attach(node).finish(SolutionSeq {
            schema: self.schema,
            rows,
        });
        Ok(if has_window {
            OrderStep::Page(done)
        } else {
            OrderStep::Complete(done)
        })
    }
}

/// The exact tower's share of sorting rows by `keys` (`width` keys per row): for
/// each key column, the comparisons its numeric values make, priced by
/// [`purrdf_xsd::exact::cost::compare_chain`] at `⌈log2 n⌉` rounds per value, the
/// most a merge sort makes it the moving side of. Zero when no key is a number past
/// the bounded variants.
pub(crate) fn sort_keys_numeric_cost_admitted<
    'key,
    'value: 'key,
    V: std::borrow::Borrow<XsdValue> + 'key,
>(
    keys: &(impl Iterator<Item = &'key SortKey<'value, V>> + Clone),
    count: usize,
    width: usize,
    workspace: &crate::WorkspaceCapability,
) -> Result<purrdf_xsd::exact::Cost, EvalError> {
    let mut total = purrdf_xsd::exact::Cost::ZERO;
    // Only a number past the bounded representation aligns at any cost.
    let any_big = (*keys).clone().any(|key| {
        if let SortKey::Literal(literal) = key {
            match literal.value.as_ref().map(std::borrow::Borrow::borrow) {
                Some(XsdValue::Integer { value, .. }) => value.as_i128().is_none(),
                Some(XsdValue::Decimal(value)) => {
                    value.scale() > 18 || value.unscaled().as_i128().is_none()
                }
                _ => false,
            }
        } else {
            false
        }
    });
    if width == 0 || !any_big {
        return Ok(total);
    }
    let rows = count / width;
    let rounds = purrdf_xsd::exact::cost::sort_rounds(rows);
    for column in 0..width {
        let mut shapes = AdmittedVec::with_capacity(rows, workspace)?;
        for key in (*keys).clone().skip(column).step_by(width) {
            if let SortKey::Literal(LiteralKey {
                value: Some(value), ..
            }) = key
                && let Some(shape) = purrdf_xsd::exact::cost::Shape::of_value(value.borrow())
            {
                shapes.push(shape)?;
            }
        }
        let mut keyed = AdmittedVec::with_capacity(shapes.len(), workspace)?;
        for key in purrdf_xsd::exact::cost::comparison_keys(&shapes) {
            keyed.push(key)?;
        }
        total = total.then(purrdf_xsd::exact::cost::compare_keyed(
            keyed.as_mut_slice(),
            rounds,
        ));
    }
    Ok(total)
}

/// [`OrderExpression::expression`]'s write half: put a rewritten expression back under
/// `order`'s ORIGINAL direction. Pairing the two is what keeps a rewrite from
/// silently turning a `DESC` key into an `ASC` one.
pub(crate) fn rebuild_order(order: &OrderExpression, expr: Expression) -> OrderExpression {
    match order {
        OrderExpression::Asc(_) => OrderExpression::Asc(expr),
        OrderExpression::Desc(_) => OrderExpression::Desc(expr),
    }
}

/// The ordinary GRAPH loop owns its graph list and all completed graph blocks.
#[expect(
    clippy::struct_excessive_bools,
    reason = "emptiness proof, visitation, fallback, halt and truncation are independent graph obligations"
)]
pub(crate) struct GraphSequence<I: ViewTermId> {
    graphs: AdmittedVec<I>,
    named: Option<I>,
    variable: Option<Variable>,
    next: usize,
    current: Option<I>,
    saved: GraphMatch<I>,
    skippable: bool,
    passed_over: bool,
    fallback: bool,
    halted: bool,
    truncated: bool,
    schema: Option<VarSchema>,
    rows: RowsBuilder<I>,
    lift: Option<crate::governor::lift::DetachedLift>,
    direct: Option<Evaluated<I>>,
}

#[expect(
    clippy::large_enum_variant,
    reason = "inline handoff preserves the driver admitted frame ownership without another allocation"
)]
pub(crate) enum GraphStart<I: ViewTermId> {
    Complete(Evaluated<I>),
    Sequence(GraphSequence<I>),
}

pub(crate) fn begin_graph_child<D: DatasetView + Sync>(
    node: &GraphPattern,
    name: &NamedNodePattern,
    inner: &GraphPattern,
    ctx: &EvalCtx<'_, D>,
) -> Result<GraphStart<D::Id>, EvalError> {
    let lift = Lift::at_admitted(node, &ctx.growth)?;
    let mut graphs = AdmittedVec::new(&ctx.growth);
    let (named, variable, skippable) = match name {
        NamedNodePattern::NamedNode(name) => {
            let name = crate::convert::named_node_to_workspace_value(name, &ctx.growth)?;
            match ctx
                .dataset
                .term_id_by_value(&name)
                .map_err(|error| ctx.workspace.source_error(error))?
            {
                Some(id)
                    if ctx.dataset.has_named_graph(id) && ctx.active_dataset.named_allows(id) =>
                {
                    (Some(id), None, false)
                }
                _ => {
                    return Ok(GraphStart::Complete(lift.finish(SolutionSeq::empty(
                        crate::eval::syntactic_schema_admitted(inner, &ctx.growth)?,
                    ))));
                }
            }
        }
        NamedNodePattern::Variable(variable) => {
            for graph in ctx.dataset.named_graphs() {
                if ctx.active_dataset.named_allows(graph) {
                    graphs.push(graph)?;
                }
            }
            (
                None,
                Some(variable.clone()),
                yields_nothing_without_rows_in_the_active_graph(inner),
            )
        }
    };
    Ok(GraphStart::Sequence(GraphSequence {
        graphs,
        named,
        variable,
        next: 0,
        current: None,
        saved: ctx.active_graph,
        skippable,
        passed_over: false,
        fallback: false,
        halted: false,
        truncated: false,
        schema: None,
        rows: RowsBuilder::new(&ctx.growth),
        lift: Some(lift.detach()),
        direct: None,
    }))
}

impl<I: ViewTermId> GraphSequence<I> {
    pub(crate) fn saved_graph(&self) -> GraphMatch<I> {
        self.saved
    }
    pub(crate) fn next_graph<D: DatasetView<Id = I> + Sync>(
        &mut self,
        ctx: &EvalCtx<'_, D>,
    ) -> Option<GraphMatch<I>> {
        self.next_graph_with(ctx, true)
    }
    pub(crate) fn next_delivered_graph<D: DatasetView<Id = I> + Sync>(
        &mut self,
        ctx: &EvalCtx<'_, D>,
    ) -> Option<GraphMatch<I>> {
        self.next_graph_with(ctx, false)
    }
    fn next_graph_with<D: DatasetView<Id = I> + Sync>(
        &mut self,
        ctx: &EvalCtx<'_, D>,
        fallback: bool,
    ) -> Option<GraphMatch<I>> {
        if self.halted {
            return None;
        }
        if let Some(graph) = self.named {
            if self.next == 0 {
                self.next = 1;
                self.current = Some(graph);
                return Some(GraphMatch::Named(graph));
            }
            return None;
        }
        while let Some(&graph) = self.graphs.get(self.next) {
            self.next += 1;
            if self.skippable && graph_holds_no_rows(ctx.dataset, graph) {
                self.passed_over = true;
                continue;
            }
            self.current = Some(graph);
            return Some(GraphMatch::Named(graph));
        }
        // Preserve the original ordinary no-graph schema evaluation and its effects.
        if fallback
            && self.schema.is_none()
            && !self.truncated
            && !self.passed_over
            && !self.fallback
        {
            self.fallback = true;
            return Some(self.saved);
        }
        None
    }
    pub(crate) fn delivery_block<D: DatasetView<Id = I> + Sync>(
        &self,
        input: SolutionSeq<I>,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<(SolutionSeq<I>, GraphMatch<I>), EvalError> {
        let transformed = if self.named.is_some() {
            None
        } else {
            let mut rows = RowsBuilder::new(&ctx.growth);
            let schema = append_graph_rows(
                input.clone(),
                self.variable.as_ref().expect("variable GRAPH"),
                SolutionTerm::Existing(self.current.expect("entered delivered graph")),
                &mut rows,
                &ctx.growth,
            )?;
            Some((schema, rows))
        };
        let producer = ctx.active_graph;
        let mut pending = crate::eval::ResidentPending {
            child: Some(GraphDeliveryRestore(producer)),
            ctx,
        };
        pending.ctx.active_graph = self.saved;
        let output = if let Some((schema, rows)) = transformed {
            SolutionSeq {
                schema: schema.shared_admitted(&pending.ctx.growth)?,
                rows: rows.finish()?,
            }
        } else {
            input
        };
        pending.child.take();
        Ok((output, producer))
    }
    pub(crate) fn absorb<D: DatasetView<Id = I> + Sync>(
        &mut self,
        node: &GraphPattern,
        evaluated: Evaluated<I>,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<(), EvalError> {
        let mut lift = self.lift.take().expect("one GRAPH lift").attach(node);
        if self.named.is_some() {
            self.direct = Some(match lift.absorb(0, evaluated) {
                Some(rows) => lift.finish(rows),
                None => lift.withheld(),
            });
            self.halted = true;
            return Ok(());
        }
        if self.fallback {
            self.halted = true;
            let Some(rows) = lift.absorb(0, evaluated) else {
                self.direct = Some(lift.withheld());
                return Ok(());
            };
            self.schema = Some((*rows.schema).clone());
            self.lift = Some(lift.detach());
            return Ok(());
        }
        match evaluated {
            Evaluated::Complete(rows) => {
                self.schema = Some(append_graph_rows(
                    rows,
                    self.variable.as_ref().expect("variable GRAPH"),
                    SolutionTerm::Existing(self.current.expect("entered graph")),
                    &mut self.rows,
                    &ctx.growth,
                )?);
            }
            truncated @ Evaluated::Truncated(_) => {
                self.truncated = true;
                self.halted = true;
                if lift.absorb(0, truncated).is_none() {
                    self.direct = Some(lift.withheld());
                    return Ok(());
                }
            }
        }
        self.lift = Some(lift.detach());
        Ok(())
    }
    pub(crate) fn finish<D: DatasetView<Id = I> + Sync>(
        self,
        node: &GraphPattern,
        inner: &GraphPattern,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<Evaluated<I>, EvalError> {
        if let Some(direct) = self.direct {
            return Ok(direct);
        }
        let lift = self.lift.expect("one variable GRAPH lift").attach(node);
        let mut schema = match self.schema {
            Some(schema) => schema,
            None if self.truncated => match lift.absorbed_schema() {
                Some(schema) => (*schema).clone(),
                None => (*crate::eval::syntactic_schema_admitted(inner, &ctx.growth)?).clone(),
            },
            None => (*crate::eval::syntactic_schema_admitted(inner, &ctx.growth)?).clone(),
        };
        schema.push_admitted(self.variable.expect("variable GRAPH"), &ctx.growth)?;
        Ok(lift.finish(SolutionSeq {
            schema: schema.shared_admitted(&ctx.growth)?,
            rows: self.rows.finish()?,
        }))
    }
}

struct GraphDeliveryRestore<I: ViewTermId>(GraphMatch<I>);

impl<I: ViewTermId, D: DatasetView<Id = I> + Sync> crate::eval::ResidentAbort<D>
    for GraphDeliveryRestore<I>
{
    fn abort(&mut self, ctx: &mut EvalCtx<'_, D>) {
        ctx.active_graph = self.0;
    }
}

/// Whether `path` can be satisfied ONLY by traversing at least one edge, so a graph
/// holding no rows at all matches it nowhere.
///
/// `*`, `?`, and `{0,n}` answer `false` unconditionally, because a zero-length match
/// binds a term to itself without reading any edge: `<a> :p? ?o` yields `?o = <a>`
/// over a graph with no rows in it, and `?s :p* ?o` ranges over the graph's own terms.
/// Whether a particular spelling of those could still be proven row-free is a question
/// this predicate declines to answer — it reports only what it can prove, and an
/// unproven path is simply evaluated.
///
/// The answer is a fold over the path's tree: a leaf answers for itself, `Sequence`
/// needs an edge when ANY element does, `Alternative` when EVERY element does, and the
/// unary operators pass their operand's answer through (`Range` only when it forbids
/// zero repetitions). The fold runs over a work list of the nodes still to answer and a
/// stack of the answers already given — each combinator's answer is computed once all
/// of its elements' are on the stack — so a path of any depth is answered without a
/// machine-stack frame per level. Nothing here has an effect, so answering every
/// element (rather than stopping at the first decisive one) changes no answer.
fn path_needs_an_edge(path: &PropertyPathExpression) -> bool {
    /// One step of the fold.
    enum Step<'a> {
        /// Answer for this node, or schedule its elements and the combinator over them.
        Answer(&'a PropertyPathExpression),
        /// Replace the top `count` answers by whether ANY of them is `true`.
        Any(usize),
        /// Replace the top `count` answers by whether ALL of them are `true`.
        All(usize),
    }
    let mut steps = vec![Step::Answer(path)];
    let mut answers: Vec<bool> = Vec::new();
    while let Some(step) = steps.pop() {
        match step {
            Step::Answer(path) => match path {
                // One hop over a named predicate, over ANY predicate, or over any
                // predicate outside a named set: each reads exactly one row.
                PropertyPathExpression::NamedNode(_)
                | PropertyPathExpression::NegatedPropertySet(_)
                | PropertyPathExpression::Wildcard { .. } => answers.push(true),
                // Direction and "at least once" both preserve the sub-path's own answer.
                PropertyPathExpression::Reverse(inner)
                | PropertyPathExpression::OneOrMore(inner) => steps.push(Step::Answer(inner)),
                // A sequence traverses EVERY element, so one edge-requiring element
                // suffices.
                PropertyPathExpression::Sequence(elements) => {
                    steps.push(Step::Any(elements.len()));
                    steps.extend(elements.iter().rev().map(Step::Answer));
                }
                // An alternative traverses ANY one element, so every element must
                // require an edge (an alternative of none relates nothing, so it needs
                // one vacuously).
                PropertyPathExpression::Alternative(elements) => {
                    steps.push(Step::All(elements.len()));
                    steps.extend(elements.iter().rev().map(Step::Answer));
                }
                // A bounded repetition needs an edge only when it forbids zero
                // repetitions.
                PropertyPathExpression::Range { inner, min, max: _ } => {
                    if *min >= 1 {
                        steps.push(Step::Answer(inner));
                    } else {
                        answers.push(false);
                    }
                }
                PropertyPathExpression::ZeroOrMore(_) | PropertyPathExpression::ZeroOrOne(_) => {
                    answers.push(false);
                }
            },
            Step::Any(count) => {
                let first = answers.len() - count;
                let any = answers[first..].iter().any(|needs| *needs);
                answers.truncate(first);
                answers.push(any);
            }
            Step::All(count) => {
                let first = answers.len() - count;
                let all = answers[first..].iter().all(|needs| *needs);
                answers.truncate(first);
                answers.push(all);
            }
        }
    }
    answers
        .pop()
        .expect("the root's answer is the last one computed")
}

/// Whether `pattern` provably yields ZERO solutions when the active graph holds no
/// rows at all — no base quad, no reifier row, no annotation row.
///
/// This is the soundness condition for skipping a named graph inside `GRAPH ?g { ... }`
/// instead of evaluating `pattern` under it: a graph the predicate clears, and which the
/// dataset reports row-free, contributes nothing, so not evaluating it is not a silent
/// drop. The predicate is deliberately one-sided — `false` means "not proven", never
/// "proven to produce rows" — because the cost of a wrong `false` is one ordinary
/// evaluation while the cost of a wrong `true` is a missing answer.
///
/// # What is proven, and what is not
///
/// * A NON-EMPTY `Bgp` and an edge-requiring `Path` each need at least one row from the
///   active graph, whether that row comes from the quad table or from the RDF 1.2
///   statement layer (the BGP matcher folds reifier and annotation rows in as virtual
///   quads — see [`crate::statement_layer`]), which is why the emptiness test that pairs
///   with this predicate covers all three streams and not just the quad table.
/// * The structural operators propagate it exactly as their algebra allows: `Join` is
///   empty if EITHER side is, `Union` only if BOTH are, and the one-sided operators
///   (`LeftJoin`, `Minus`, `Lateral`) follow their left operand, which alone decides
///   whether any row survives.
/// * The row-shaping operators — `Filter`, `Extend`, `Unfold`, `Project`, `Distinct`,
///   `Reduced`, `OrderBy`, `Slice` — can never turn zero rows into some, so they inherit
///   their inner pattern's answer.
///
/// Four shapes deliberately answer `false` even though they look empty-ish, because each
/// can produce a row with no data underneath it:
///
/// * an EMPTY `Bgp` is the empty group pattern `{}`, whose answer is the one-row identity
///   table — `GRAPH ?g {}` binds `?g` to every named graph, empty ones included;
/// * `Group` with NO grouping key is the whole-input aggregate, and `COUNT(*)` over zero
///   rows is one row holding `0`, so only a keyed `Group` is admitted here;
/// * a nested `Graph` reads a DIFFERENT graph than the one being tested, and `Service`
///   reads another endpoint entirely;
/// * `Values` carries its rows inline and `PropertyFunction` invokes a registered
///   relation, neither of which touches the active graph's rows at all.
///
/// The answer is a fold over the pattern's tree, run as [`path_needs_an_edge`]'s is:
/// over a work list of the nodes still to answer and a stack of the answers already
/// given, a `Join`'s answer computed once both operands' are on the stack, a `Union`'s
/// once every arm's is, so a pattern of any depth is answered without a machine-stack
/// frame per level. The match is exhaustive, so a new algebra node cannot silently
/// inherit a proof.
fn yields_nothing_without_rows_in_the_active_graph(pattern: &GraphPattern) -> bool {
    /// One step of the fold.
    enum Step<'a> {
        /// Answer for this node, or schedule its operands and the combinator over them.
        Answer(&'a GraphPattern),
        /// Replace the top two answers by whether EITHER is `true`.
        Either,
        /// Replace the top `count` answers by whether ALL of them are `true`.
        All(usize),
    }
    let mut steps = vec![Step::Answer(pattern)];
    let mut answers: Vec<bool> = Vec::new();
    while let Some(step) = steps.pop() {
        match step {
            Step::Answer(pattern) => match pattern {
                GraphPattern::Bgp { patterns } => answers.push(!patterns.is_empty()),
                GraphPattern::Path {
                    subject: _,
                    path,
                    object: _,
                } => answers.push(path_needs_an_edge(path)),
                GraphPattern::Join { left, right } => {
                    steps.push(Step::Either);
                    steps.push(Step::Answer(right));
                    steps.push(Step::Answer(left));
                }
                GraphPattern::Union { arms } => {
                    steps.push(Step::All(arms.len()));
                    steps.extend(arms.iter().rev().map(Step::Answer));
                }
                GraphPattern::LeftJoin {
                    left,
                    right: _,
                    expression: _,
                }
                | GraphPattern::Lateral { left, right: _ }
                | GraphPattern::Apply { left, .. }
                | GraphPattern::Minus { left, right: _ } => steps.push(Step::Answer(left)),
                GraphPattern::Filter { expr: _, inner }
                | GraphPattern::Extend {
                    inner,
                    variable: _,
                    expression: _,
                }
                | GraphPattern::Unfold {
                    inner,
                    expression: _,
                    element: _,
                    companion: _,
                }
                | GraphPattern::Project {
                    inner,
                    variables: _,
                }
                | GraphPattern::ProjectStar { inner, .. }
                | GraphPattern::Distinct { inner }
                | GraphPattern::Reduced { inner }
                | GraphPattern::OrderBy {
                    inner,
                    expression: _,
                }
                | GraphPattern::Slice {
                    inner,
                    start: _,
                    length: _,
                } => steps.push(Step::Answer(inner)),
                GraphPattern::Group {
                    inner,
                    variables,
                    aggregates: _,
                } => {
                    if variables.is_empty() {
                        answers.push(false);
                    } else {
                        steps.push(Step::Answer(inner));
                    }
                }
                GraphPattern::Values {
                    variables: _,
                    bindings,
                } => answers.push(bindings.is_empty()),
                GraphPattern::Graph { name: _, inner: _ }
                | GraphPattern::Service {
                    name: _,
                    inner: _,
                    silent: _,
                }
                | GraphPattern::PropertyFunction(_) => answers.push(false),
            },
            Step::Either => {
                let right = answers.pop().expect("the right operand's answer");
                let left = answers.pop().expect("the left operand's answer");
                answers.push(left || right);
            }
            Step::All(count) => {
                let first = answers.len() - count;
                let all = answers[first..].iter().all(|proven| *proven);
                answers.truncate(first);
                answers.push(all);
            }
        }
    }
    answers
        .pop()
        .expect("the root's answer is the last one computed")
}

/// Whether `dataset` holds NO row of any kind in named graph `g` — no base quad, no
/// reifier row, no annotation row.
///
/// All three streams are asked because all three are readable from inside a `GRAPH`
/// block: RDF 1.2 reifier and annotation rows live in side tables outside the quad
/// table, and a pattern can match through them alone, so "no base quads in `g`" would
/// be the wrong question and would skip a graph that does have answers.
///
/// Each probe stops at its FIRST row, and each is asked in its graph-narrowed form —
/// `quads_for_pattern` under [`GraphMatch::Named`] and the two `_in_graph` side-table
/// walks — so a backend with a graph-to-storage-unit index (a paged dataset's per-page
/// graph postings) answers without materializing anything for a graph it holds nothing
/// for, and a backend without one degrades to the scan it would have run anyway.
///
/// The keyed side-table walks a bound subject takes instead
/// ([`DatasetView::reifier_quads_of`] / [`DatasetView::annotations_of_with_graph`]) are
/// per-reifier slices of these same two tables, so a table with no row in `g` at all has
/// no row in `g` for any particular reifier either.
// Keep the three short-circuiting first-row probes in the graph-major caller.
// The ordinary static mode must not add a helper call/live frame per graph.
#[allow(clippy::inline_always)]
#[inline(always)]
fn graph_holds_no_rows<D: DatasetView>(dataset: &D, g: D::Id) -> bool {
    let scope = GraphMatch::Named(g);
    dataset
        .quads_for_pattern(None, None, None, scope)
        .next()
        .is_none()
        && dataset.reifier_quads_in_graph(scope).next().is_none()
        && dataset.annotation_quads_in_graph(scope).next().is_none()
}

/// Match a graph candidate against an existing column, or append its new column.
/// The native graph loop supplies its one output buffer across every graph.
// Share the sequence loop without a second call boundary or native result copy.
#[allow(clippy::inline_always)]
#[inline(always)]
fn append_graph_rows<I: ViewTermId>(
    seq: SolutionSeq<I>,
    var: &Variable,
    candidate: SolutionTerm<I>,
    rows: &mut RowsBuilder<I>,
    workspace: &crate::WorkspaceCapability,
) -> Result<VarSchema, EvalError> {
    let mut schema = (*seq.schema).clone();
    match schema.index_of(var) {
        Some(column) => {
            for row in seq.rows {
                if !matches!(row[column], Some(existing) if existing != candidate) {
                    let bound = RetainedRow::from_cells(
                        schema.len(),
                        row.iter().enumerate().map(|(index, cell)| {
                            if index == column {
                                Some(candidate)
                            } else {
                                *cell
                            }
                        }),
                        workspace,
                    )?;
                    rows.push_row(bound.with_evidence_from(&row, workspace)?)?;
                }
            }
        }
        None => {
            let column = schema.push_admitted(var.clone(), workspace)?;
            let width = schema.len();
            for row in seq.rows {
                let bound = RetainedRow::from_cells(
                    width,
                    (0..width).map(|index| {
                        if index == column {
                            Some(candidate)
                        } else {
                            row.get(index).copied().flatten()
                        }
                    }),
                    workspace,
                )?;
                rows.push_row(bound.with_evidence_from(&row, workspace)?)?;
            }
        }
    }
    Ok(schema)
}

// ---------------------------------------------------------------------------
// ordering
// ---------------------------------------------------------------------------

/// Native project_admitted returns a key together with its parse/box owner.
/// The source TermValue array outlives these borrowed parsed keys.
pub(crate) struct OwnedSortKey<'a> {
    pub(crate) key: SortKey<'a, ParsedValue>,
}

pub(crate) fn compare_keys_admitted(
    left: &[OwnedSortKey<'_>],
    right: &[OwnedSortKey<'_>],
    exprs: &[OrderExpression],
    workspace: &crate::WorkspaceCapability,
) -> Result<Ordering, EvalError> {
    for ((left, right), expression) in left.iter().zip(right).zip(exprs) {
        let order = compare_key_admitted(left, right, expression, workspace)?;
        if order != Ordering::Equal {
            return Ok(order);
        }
    }
    Ok(Ordering::Equal)
}

fn compare_key_admitted(
    left: &OwnedSortKey<'_>,
    right: &OwnedSortKey<'_>,
    expression: &OrderExpression,
    workspace: &crate::WorkspaceCapability,
) -> Result<Ordering, EvalError> {
    let order = total_order_admitted(&left.key, &right.key, workspace)?;
    Ok(if matches!(expression, OrderExpression::Desc(_)) {
        order.reverse()
    } else {
        order
    })
}

/// A literal's value-space **comparability class** — the coarsest partition under
/// which [`value_total_cmp`] is total throughout a block or undefined throughout it.
///
/// The obvious reading of §15.1 — "by value, else by a deterministic syntactic
/// key" — is NOT a total order; it cycles. `"9"^^xsd:double` <
/// `"P1D"^^xsd:duration` (no value order, so `double` < `duration`) <
/// `"8"^^xsd:float` (again none) < `"9"^^xsd:double` (a value order: 8 < 9), and
/// Rust's sorts may panic on a comparator like that. Ranking the class BEFORE
/// the value breaks every such cycle, because the syntactic fallback then runs
/// only between two literals of ONE class.
///
/// `Opaque` (an unsupported datatype, `rdf:langString` included, or a lexical
/// form its own datatype rejects), `NotANumber`, and `Duration` (the general
/// `xsd:duration` is only partially ordered on `(months, seconds)`; XPath F&O
/// gives `lt`/`gt` to the two SUBTYPES and to nothing else) carry no value order
/// at all. The rest are total inside themselves, which is why the partition is
/// finer than the XSD value spaces: `Temporal` is one block per temporal datatype
/// IRI, split again on whether the lexical carries a timezone (a timezoned and an
/// untimezoned instant are indeterminate within fourteen hours), and `Binary`
/// separates the two byte-sequence value spaces.
///
/// # Why `Numeric` is one block, and why it needs an EXACT comparison to be one
///
/// Splitting the class was never enough for the numbers, because the cycle there
/// is INSIDE one class. SPARQL §17.3 maps a cross-type numeric comparison onto the
/// promotion lattice `integer ⊂ decimal ⊂ float ⊂ double`, which compares an
/// integer against a decimal exactly but routes anything touching a float or a
/// double through IEEE. Mixing an exact sub-relation with a lossy one is not
/// transitive: `"1.000000000000000001"^^xsd:decimal` is exactly greater than
/// `"1"^^xsd:integer`, yet promotion rounds it to `1.0` and calls it equal to
/// `"1.0E0"^^xsd:double`, which the integer also equals. Three ordinary literals,
/// one cycle, and a query supplies them.
///
/// The fix is not another class — a class rank would have to separate values that
/// genuinely compare — but an exact comparison, which is what
/// [`value_total_cmp`] gives this block: every member of the numeric tower except
/// `NaN` (split out as [`ValueClass::NotANumber`]) is exactly a rational, the
/// infinities included as its two ends, and comparing those rationals exactly is
/// transitive by construction. That deliberately DIVERGES from the promotion-based
/// `<` this crate's `FILTER` still evaluates, in exactly the pairs where the
/// promoted relation is intransitive and therefore had no admissible sort order to
/// preserve; see `purrdf_xsd::numeric_total_cmp` for the full argument.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ValueClass {
    Opaque,
    Boolean,
    Numeric,
    NotANumber,
    Text,
    Temporal(&'static str, bool),
    YearMonthDuration,
    DayTimeDuration,
    Duration,
    Binary(&'static str),
}

impl ValueClass {
    /// Classify a literal from its parsed value (`None` when its datatype models
    /// no value space, or its lexical does not parse), answering the class with
    /// the value it orders BY — `None` for the three value-less blocks, which
    /// therefore never reach [`value_total_cmp`].
    fn of<V: std::borrow::Borrow<XsdValue>>(parsed: Option<V>, lexical: &str) -> (Self, Option<V>) {
        let Some(value) = parsed else {
            return (Self::Opaque, None);
        };
        let class = Self::classify(value.borrow(), lexical);
        let ordered = !matches!(class, Self::Opaque | Self::NotANumber | Self::Duration);
        (class, ordered.then_some(value))
    }

    fn classify(value: &XsdValue, lexical: &str) -> Self {
        // A timezone is a trailing `Z` or the six-byte `(+|-)hh:mm` offset, whose
        // `':'` three from the end tells it from an untimezoned `2000-01-01`.
        let b = lexical.as_bytes();
        let zoned = b.last() == Some(&b'Z')
            || (b.len() >= 6 && matches!(b[b.len() - 6], b'+' | b'-') && b[b.len() - 3] == b':');
        match value {
            XsdValue::Boolean(_) => Self::Boolean,
            XsdValue::Float(f) if f.is_nan() => Self::NotANumber,
            XsdValue::Double(d) if d.is_nan() => Self::NotANumber,
            XsdValue::Integer { .. }
            | XsdValue::Decimal(_)
            | XsdValue::Float(_)
            | XsdValue::Double(_) => Self::Numeric,
            XsdValue::String(_) => Self::Text,
            XsdValue::DateTime(_)
            | XsdValue::Date(_)
            | XsdValue::Time(_)
            | XsdValue::Gregorian(_) => Self::Temporal(value.datatype().iri(), zoned),
            XsdValue::Duration(_) => match value.datatype() {
                XsdDatatype::YearMonthDuration => Self::YearMonthDuration,
                XsdDatatype::DayTimeDuration => Self::DayTimeDuration,
                _ => Self::Duration,
            },
            XsdValue::Binary { datatype, .. } => Self::Binary(datatype.iri()),
            // `XsdValue` is `#[non_exhaustive]`: an undecided value space is
            // opaque, never guessed at.
            _ => Self::Opaque,
        }
    }

    /// The class of a value held OUTSIDE a term, where there is no lexical form
    /// to read a timezone off.
    ///
    /// `MEDIAN`/`PERCENTILE` hold a `Vec<XsdValue>`, not terms, and their sort
    /// needs the SAME block ranking `ORDER BY` uses or it inherits the very
    /// cycles this partition exists to break: within one numeric series a `NaN`
    /// compares to nothing, and within one duration series a `yearMonthDuration`
    /// compares to no `dayTimeDuration` — either way an incomparable pair read as
    /// "equal" sits between two values that are not equal, and Rust's sorts may
    /// panic on that. Ranking the block first breaks both.
    ///
    /// The temporal blocks split on whether the lexical carries a timezone, which
    /// is unknowable from a bare value, so a temporal value answers [`Self::Opaque`]
    /// here. That is the fail-CLOSED answer, not a wrong one: `Opaque` is a
    /// value-less block whose members tie, so it can introduce no cycle. It is
    /// also unreachable today — both callers gate their input through
    /// `is_numeric_or_duration_xsd` — and exists so a future caller gets a tie
    /// rather than a silently-merged pair of indeterminate instants.
    pub(crate) fn of_value(value: &XsdValue) -> Self {
        if matches!(
            value,
            XsdValue::DateTime(_) | XsdValue::Date(_) | XsdValue::Time(_) | XsdValue::Gregorian(_)
        ) {
            return Self::Opaque;
        }
        Self::classify(value, "")
    }
}

/// The literal arm of [`SortKey`]: its comparability class, the value that class
/// orders by, and the `(datatype, language, lexical)` tiebreak the value-less
/// classes and the value-space ties fall back on (a base direction plays no part,
/// matching §15.1's silence about it).
pub(crate) struct LiteralKey<'a, V = XsdValue> {
    class: ValueClass,
    value: Option<V>,
    datatype: &'a str,
    language: Option<&'a str>,
    lexical: &'a str,
}

/// One term's position in the SPARQL ordering (§15.1) — the crate's ONE
/// projection of that relation, paired with the one [`total_order`] over it and
/// shared by `ORDER BY`, `MIN`/`MAX` and the statistical aggregates. A key borrows
/// from the [`TermValue`] it came from, so [`project`] allocates nothing but the
/// box a nested triple term needs and the parsed contents a composite literal
/// carries, and the per-literal XSD parse is paid once per term instead of on
/// every comparison inside an `O(n log n)` sort.
///
/// # Adding a term category
///
/// A new category is one variant here plus one arm each in [`project`],
/// [`SortKey::rank`] and [`total_order`]; a category whose members are themselves
/// keys puts them back through `total_order`'s pair walk, as [`SortKey::Triple`]
/// does, so the category inherits the whole relation instead of restating any of
/// it. [`SortKey::Composite`] is the worked example of a leaf category.
pub(crate) enum SortKey<'a, V = XsdValue> {
    /// Unbound — sorts before every bound term.
    Unbound,
    /// Blank node, by `(scope ordinal, label)`.
    Blank(u32, &'a str),
    /// IRI, by its string.
    Iri(&'a str),
    /// Literal — see [`LiteralKey`].
    Literal(LiteralKey<'a, V>),
    /// A SEP-0009 composite literal (`cdt:List` / `cdt:Map`) whose lexical form
    /// parses, ordered by the value it denotes rather than by that lexical form.
    ///
    /// # Where composites sit relative to the other kinds, and why that is a choice
    ///
    /// §15.1 does not mention composite datatypes, and neither does SEP-0009's own
    /// `ORDER BY` corpus: every one of its cases sorts a column of composites
    /// against other composites, so nothing there pins where a `cdt:List` sits
    /// relative to an unbound, a blank node, an IRI or a plain literal. This crate
    /// pins it HERE, by declaration order: after [`SortKey::Literal`] and before
    /// [`SortKey::Triple`]. A composite literal IS an RDF literal, so it belongs on
    /// the literal side of §15.1's kind order rather than below the IRIs; and it is
    /// a container of terms, like a triple term, so it belongs beside the other
    /// container rather than interleaved with the scalars. A composite whose
    /// lexical form does NOT parse never reaches this variant at all — it is an
    /// ordinary [`ValueClass::Opaque`] literal, sorted by its lexical form, one
    /// rank below every composite that does parse.
    Composite(crate::composite_value::CompositeValue),
    /// RDF 1.2 triple term, componentwise over `(s, p, o)`.
    Triple(TripleKey<'a, V>),
}

/// The three component keys of a triple term's [`SortKey`], boxed.
///
/// Reads like a `Box<[SortKey; 3]>` — it dereferences to the array — and its drop takes
/// the nested keys apart over a work list, so the key of a term nested to any depth is
/// dropped without recursion.
pub(crate) struct TripleKey<'a, V = XsdValue>(purrdf_lex::walk::Nested<TripleParts<'a, V>>);

struct TripleParts<'a, V> {
    components: [SortKey<'a, V>; 3],
    // Components and their payloads die before the node's own admission.
    _allocation: crate::WorkspaceAllocation,
}

impl<'a, V> TripleKey<'a, V> {
    fn new(components: [SortKey<'a, V>; 3]) -> Self {
        Self(purrdf_lex::walk::Nested::new(TripleParts {
            components,
            _allocation: crate::WorkspaceCapability::default()
                .charge(0)
                .expect("resident admission"),
        }))
    }

    fn new_admitted(
        components: [SortKey<'a, V>; 3],
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        let bytes = u64::try_from(std::alloc::Layout::new::<TripleParts<'a, V>>().size())
            .map_err(|_| EvalError::WorkspaceBoundOverflow)?;
        let allocation = workspace.charge(bytes)?;
        let boxed = purrdf_core::small::try_boxed(TripleParts {
            components,
            _allocation: allocation,
        })
        .map_err(|_| EvalError::AllocationFailed {
            construct: "sort triple key",
        })?;
        Ok(Self(purrdf_lex::walk::Nested::from(boxed)))
    }
}

impl<'a, V> std::ops::Deref for TripleKey<'a, V> {
    type Target = [SortKey<'a, V>; 3];
    fn deref(&self) -> &Self::Target {
        &self.0.components
    }
}

impl<V> purrdf_lex::walk::Dismantle for TripleParts<'_, V> {
    fn dismantle(node: Box<Self>) {
        purrdf_lex::walk::dismantle_tree(node);
    }
}

impl<V> purrdf_lex::walk::DismantleTree for TripleParts<'_, V> {
    fn next_child(&mut self) -> Option<&mut purrdf_lex::walk::Nested<Self>> {
        self.components
            .iter_mut()
            .find_map(|component| match component {
                SortKey::Triple(key) if !key.0.is_taken() => Some(&mut key.0),
                _ => None,
            })
    }
    fn last_child(&mut self) -> Option<&mut purrdf_lex::walk::Nested<Self>> {
        self.components
            .iter_mut()
            .rev()
            .find_map(|component| match component {
                SortKey::Triple(key) if key.0.is_taken() => Some(&mut key.0),
                _ => None,
            })
    }
}

impl<V> SortKey<'_, V> {
    /// §15.1's kind order, extended with the composite and triple terms it does not
    /// mention. The ranks are declaration order and nothing else reads them.
    const fn rank(&self) -> u8 {
        match self {
            Self::Unbound => 0,
            Self::Blank(..) => 1,
            Self::Iri(_) => 2,
            Self::Literal(_) => 3,
            Self::Composite(_) => 4,
            Self::Triple(_) => 5,
        }
    }
}

/// Project one (possibly unbound) term onto its sort key.
///
/// A triple term's key is assembled bottom-up over a work list — its components
/// projected subject, predicate, object, and the triple's key built once all three
/// exist — so a term nested to any depth costs no more machine stack. Every other
/// term is projected directly.
pub(crate) fn project(value: Option<&TermValue>) -> SortKey<'_> {
    #[cfg(test)]
    value_order::note_projection();
    enum Step<'v> {
        Term(&'v TermValue),
        Assemble,
    }
    let Some(root @ TermValue::Triple { .. }) = value else {
        return project_shallow(value);
    };
    let mut steps: Vec<Step<'_>> = vec![Step::Term(root)];
    let mut keys: Vec<SortKey<'_>> = Vec::new();
    while let Some(step) = steps.pop() {
        match step {
            Step::Term(TermValue::Triple { s, p, o }) => {
                steps.extend([Step::Assemble, Step::Term(o), Step::Term(p), Step::Term(s)]);
            }
            Step::Term(leaf) => keys.push(project_shallow(Some(leaf))),
            Step::Assemble => {
                let o = keys.pop().expect("a triple term's object is projected");
                let p = keys.pop().expect("a triple term's predicate is projected");
                let s = keys.pop().expect("a triple term's subject is projected");
                keys.push(SortKey::Triple(TripleKey::new([s, p, o])));
            }
        }
    }
    keys.pop()
        .expect("the root term's key is the last one assembled")
}

/// The owned native projection used by operational ORDER and extrema.
/// XSD parse payloads retain their own immutable grants; each triple owns its box.
pub(crate) fn project_admitted<'a>(
    value: Option<&'a TermValue>,
    workspace: &crate::WorkspaceCapability,
) -> Result<OwnedSortKey<'a>, EvalError> {
    #[cfg(test)]
    value_order::note_projection();
    enum Step<'v> {
        Term(&'v TermValue),
        Assemble,
    }
    let Some(root @ TermValue::Triple { .. }) = value else {
        return project_shallow_admitted(value, workspace).map(|key| OwnedSortKey { key });
    };
    let mut steps = AdmittedVec::new(workspace);
    let mut keys = AdmittedVec::new(workspace);
    steps.push(Step::Term(root))?;
    while let Some(step) = steps.pop() {
        match step {
            Step::Term(TermValue::Triple { s, p, o }) => {
                steps.push(Step::Assemble)?;
                steps.push(Step::Term(o))?;
                steps.push(Step::Term(p))?;
                steps.push(Step::Term(s))?;
            }
            Step::Term(leaf) => keys.push(project_shallow_admitted(Some(leaf), workspace)?)?,
            Step::Assemble => {
                let o = keys.pop().expect("a triple object's key is ready");
                let p = keys.pop().expect("a triple predicate's key is ready");
                let s = keys.pop().expect("a triple subject's key is ready");
                keys.push(SortKey::Triple(TripleKey::new_admitted(
                    [s, p, o],
                    workspace,
                )?))?;
            }
        }
    }
    Ok(OwnedSortKey {
        key: keys.pop().expect("the root sort key is ready"),
    })
}

fn project_shallow_admitted<'a>(
    value: Option<&'a TermValue>,
    workspace: &crate::WorkspaceCapability,
) -> Result<SortKey<'a, ParsedValue>, EvalError> {
    Ok(match value {
        None => SortKey::Unbound,
        Some(TermValue::Blank { label, scope }) => SortKey::Blank(scope.ordinal(), label),
        Some(TermValue::Iri(iri)) => SortKey::Iri(iri),
        Some(TermValue::Literal {
            lexical_form,
            datatype,
            language,
            ..
        }) => {
            if let Some(composite) =
                crate::composite_value::CompositeValue::parse(lexical_form, datatype, workspace)?
            {
                return Ok(SortKey::Composite(composite));
            }
            let parsed = match XsdDatatype::from_iri(datatype) {
                Some(datatype) => ParsedValue::parse(lexical_form, datatype, false, workspace)?,
                None => None,
            };
            let (class, value) = ValueClass::of(parsed, lexical_form);
            SortKey::Literal(LiteralKey {
                class,
                value,
                datatype,
                language: language.as_deref(),
                lexical: lexical_form,
            })
        }
        Some(TermValue::Triple { .. }) => unreachable!("triples are projected over the worklist"),
    })
}

/// [`project`] for an unbound cell or a term that is not a triple term.
fn project_shallow(value: Option<&TermValue>) -> SortKey<'_> {
    match value {
        None => SortKey::Unbound,
        Some(TermValue::Blank { label, scope }) => SortKey::Blank(scope.ordinal(), label),
        Some(TermValue::Iri(iri)) => SortKey::Iri(iri),
        Some(TermValue::Literal {
            lexical_form,
            datatype,
            language,
            ..
        }) => {
            // The composite datatypes are decided by their datatype IRI FIRST, so a
            // `cdt:List` never pays the XSD parse and an `xsd:string` never pays the
            // composite scan. A composite whose lexical form does not parse falls
            // through to the ordinary literal path and lands in
            // `ValueClass::Opaque`, which is the honest place for a literal that
            // denotes nothing — `ORDER BY` must still be total over it.
            if matches!(
                datatype.as_str(),
                purrdf_cdt::CDT_LIST | purrdf_cdt::CDT_MAP
            ) && let Ok(Some(composite)) = purrdf_cdt::parse_cdt_by_iri(lexical_form, datatype)
            {
                return SortKey::Composite(crate::composite_value::CompositeValue::resident(
                    composite,
                ));
            }
            let parsed = parse_by_iri(lexical_form, datatype).ok().flatten();
            let (class, value) = ValueClass::of(parsed, lexical_form);
            SortKey::Literal(LiteralKey {
                class,
                value,
                datatype,
                language: language.as_deref(),
                lexical: lexical_form,
            })
        }
        Some(TermValue::Triple { .. }) => {
            unreachable!("a triple term is projected over the work list")
        }
    }
}

/// The SPARQL ordering relation over two projections, and a genuine total order:
/// by term kind, then — within the literals — by comparability class, value space,
/// and the syntactic tiebreak. A value comparison and a syntactic one never mix
/// inside a class, which is what keeps it transitive (see [`ValueClass`]).
/// `Unbound` needs no arm: it ranks below every bound key, two of them as equals.
///
/// # Composites use the CDT crate's SYNTACTIC order, deliberately
///
/// [`purrdf_cdt::total_value_cmp`] is that crate's exported total order, and it is
/// the one a sort may use. SEP-0009's own value relations
/// (`purrdf_cdt::value_less_than` and friends) are partial and RAISE on a pair they
/// cannot decide, which `ORDER BY` cannot do — a sort must be total and must never
/// error — and the obvious repair, "value order with a structural tie-break", is
/// itself intransitive for exactly the reason [`ValueClass`] documents one level
/// up (`crates/cdt/tests/value_relations.rs` exhibits the cycle). The syntactic
/// order is a lexicographic product of total orders, so it is transitive by
/// construction, and it is what the CDT crate already sorts map entries and renders
/// canonical lexical forms with.
///
/// # Triple terms
///
/// Two triple terms compare subject, then predicate, then object, each pair by this
/// same relation: the first pair of components that does not compare equal decides.
/// The pairs are walked over a work list rather than the call stack — a pair of
/// triple terms puts its three component pairs in front of whatever follows it — so
/// two terms nested to any depth cost no more machine stack.
pub(crate) fn total_order(a: &SortKey<'_>, b: &SortKey<'_>) -> Ordering {
    total_order_admitted(a, b, &crate::WorkspaceCapability::default()).expect("resident sort order")
}

pub(crate) fn total_order_admitted<V: std::borrow::Borrow<XsdValue>>(
    a: &SortKey<'_, V>,
    b: &SortKey<'_, V>,
    workspace: &crate::WorkspaceCapability,
) -> Result<Ordering, EvalError> {
    if !matches!((a, b), (SortKey::Triple(_), SortKey::Triple(_))) {
        return shallow_order_admitted(a, b, workspace);
    }
    triple_order_admitted(a, b, workspace)
}

// Keep the walk's inline storage outside the scalar comparison frame.
#[inline(never)]
fn triple_order_admitted<V: std::borrow::Borrow<XsdValue>>(
    a: &SortKey<'_, V>,
    b: &SortKey<'_, V>,
    workspace: &crate::WorkspaceCapability,
) -> Result<Ordering, EvalError> {
    let mut frame = crate::workspace::LexicalFrame::new(workspace);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
    let mut pending: purrdf_lex::walk::WorkList<_, 8> = purrdf_lex::walk::WorkList::with((a, b));
    while let Some((a, b)) = pending.pop() {
        match (a, b) {
            (SortKey::Triple(x), SortKey::Triple(y)) => {
                for pair in [(&x[2], &y[2]), (&x[1], &y[1]), (&x[0], &y[0])] {
                    pending
                        .try_push_admitted(pair, &mut memory)
                        .map_err(|error| {
                            memory
                                .admission_mut()
                                .storage_error(error, "triple sort comparison")
                        })?;
                }
            }
            _ => match shallow_order_admitted(a, b, workspace)? {
                Ordering::Equal => {}
                decided => return Ok(decided),
            },
        }
    }
    Ok(Ordering::Equal)
}

/// [`total_order`] on two keys of which at most one is a triple term's: two keys of
/// the same kind by that kind's own order, two of different kinds by their rank.
#[cfg(test)]
fn shallow_order(a: &SortKey<'_>, b: &SortKey<'_>) -> Ordering {
    shallow_order_admitted(a, b, &crate::WorkspaceCapability::default())
        .expect("resident shallow sort order")
}

fn shallow_order_admitted<V: std::borrow::Borrow<XsdValue>>(
    a: &SortKey<'_, V>,
    b: &SortKey<'_, V>,
    workspace: &crate::WorkspaceCapability,
) -> Result<Ordering, EvalError> {
    Ok(match (a, b) {
        (SortKey::Blank(sa, la), SortKey::Blank(sb, lb)) => (sa, la).cmp(&(sb, lb)),
        (SortKey::Iri(x), SortKey::Iri(y)) => x.cmp(y),
        (SortKey::Literal(x), SortKey::Literal(y)) => {
            if x.class != y.class {
                return Ok(x.class.cmp(&y.class));
            }
            if let (Some(av), Some(bv)) = (&x.value, &y.value) {
                let (av, bv) = (av.borrow(), bv.borrow());
                let order = if x.class == ValueClass::Numeric {
                    let mut frame = crate::native_numeric::NumericFrame::new(workspace);
                    let result =
                        purrdf_xsd::numeric::numeric_total_cmp_admitted(av, bv, &mut |layout| {
                            frame.admit(layout)
                        });
                    frame.finish_scalar(result)?
                } else {
                    value_total_cmp(av, bv)
                };
                if let Some(order) = order {
                    return Ok(order);
                }
            }
            (x.datatype, x.language, x.lexical).cmp(&(y.datatype, y.language, y.lexical))
        }
        (SortKey::Composite(x), SortKey::Composite(y)) => x.total_cmp(y, workspace)?,
        (SortKey::Triple(_), SortKey::Triple(_)) => Ordering::Equal,
        _ => a.rank().cmp(&b.rank()),
    })
}
// ---------------------------------------------------------------------------
// value-level entry points
// ---------------------------------------------------------------------------

/// Order `values` by SPARQL `ORDER BY` semantics — the evaluator's own ordering,
/// applied to a bag of already-materialized [`TermValue`]s rather than to
/// solution rows.
///
/// `ORDER BY` over a one-column input is a total order over TERM VALUES, and this
/// exposes exactly that: the same `SortKey` precomputation, the same
/// unbound < blank < IRI < literal < composite < triple kind ranking, the same
/// value-space literal comparison with its deterministic `(datatype, language,
/// lexical)` fallback, and the same componentwise ordering of RDF 1.2 triple
/// terms. A caller with a bag of values in hand therefore does not have to
/// reach the comparator by *writing a query* — splicing operands into `VALUES`
/// as text would restrict them to the terms N-Triples can spell inside that
/// block, which is a property of the string bridge and not of the order.
///
/// The sort is STABLE, so values that compare equal keep their input order and
/// duplicates are preserved (an `ORDER BY` applies no `DISTINCT`).
#[must_use]
pub fn order_values(values: Vec<TermValue>, descending: bool) -> Vec<TermValue> {
    let order = order_value_permutation(values.iter().map(Some), descending);
    let mut slots: Vec<Option<TermValue>> = values.into_iter().map(Some).collect();
    order
        .into_iter()
        .map(|i| {
            slots[i]
                .take()
                .expect("each index appears once in a sorted permutation")
        })
        .collect()
}

mod value_order;
pub use value_order::order_value_permutation;

/// Compare two term values under SPARQL `ORDER BY` semantics.
///
/// The single-pair form of [`order_values`], for a caller that needs the
/// comparator itself (a `MIN`/`MAX` tie-break, a merge) rather than a sorted bag.
#[must_use]
pub fn compare_values(a: &TermValue, b: &TermValue) -> Ordering {
    total_order(&project(Some(a)), &project(Some(b)))
}

/// A SPARQL built-in aggregate that folds a bag of already-evaluated values and
/// takes no further arguments.
///
/// The set is deliberately not all of [`AggregateFunction`]: `GROUP_CONCAT`
/// carries a separator and `AggregateFunction::Custom` is a registry lookup, so
/// neither is determined by a bag of values alone. Every member here is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueAggregate {
    /// `COUNT` — the number of values folded.
    Count,
    /// `SUM` — the numerically-promoted total; `0`^^`xsd:integer` over an empty bag.
    Sum,
    /// `AVG` — the mean; `0`^^`xsd:integer` over an empty bag.
    Avg,
    /// `MIN` — the `ORDER BY`-least value; unbound over an empty bag.
    Min,
    /// `MAX` — the `ORDER BY`-greatest value; unbound over an empty bag.
    Max,
    /// `SAMPLE` — the first value in input order; unbound over an empty bag.
    Sample,
}

/// Fold `values` through a SPARQL built-in aggregate — the evaluator's own
/// accumulator, applied to a bag of already-materialized [`TermValue`]s rather
/// than to a solution group.
///
/// The value-level twin of [`order_values`], and it exists for the same reason:
/// the aggregate's answer is a property of the VALUES, so a caller holding them
/// should not have to reach the fold by writing a query whose text embeds the
/// data. It runs the identical accumulators `eval_aggregate` runs — the exact
/// `NumericFold` promotion ladder for `SUM`/`AVG`, the same total order's running
/// extreme with its earlier-occurrence tie-break for `MIN`/`MAX` — so a
/// value-level fold and a `GROUP BY` fold over the same bag are the same number,
/// by construction rather than by two implementations agreeing.
///
/// `Ok(None)` is the aggregate's UNBOUND answer (`MIN`/`MAX`/`SAMPLE` of an
/// empty bag; a `SUM`/`AVG` fold poisoned by a non-numeric value).
///
/// # Errors
///
/// Any [`EvalError`] the accumulator raises while folding.
///
/// A value fold runs outside any evaluation, so no evaluation's sequential decision
/// applies to it: it forks by the bag's size alone, and the answer is the same either way.
pub fn fold_values(
    aggregate: ValueAggregate,
    values: &[TermValue],
) -> Result<Option<TermValue>, EvalError> {
    fold_values_with_division(aggregate, values, DivisionPolicy::xsd_default())
}

/// [`fold_values`] with `AVG`'s quotient formed under `division`
/// ([`purrdf_xsd::exact::DivisionPolicy`]), as a query's
/// [`QueryOptions::division`](crate::QueryOptions::division) forms it — so a
/// value-level mean and a `GROUP BY` mean under the same policy are the same
/// number. Every other aggregate ignores the policy.
///
/// # Errors
///
/// As [`fold_values`]. A mean `division` refuses (a non-terminating one under
/// [`DivisionPolicy::Exact`](purrdf_xsd::exact::DivisionPolicy::Exact)) is an
/// aggregate error, so the answer is `Ok(None)`, as for every other aggregate error.
pub fn fold_values_with_division(
    aggregate: ValueAggregate,
    values: &[TermValue],
    division: DivisionPolicy,
) -> Result<Option<TermValue>, EvalError> {
    match aggregate {
        ValueAggregate::Count => {
            fold_builtin(false, values, CountAccumulator::default, acc_step_one)
        }
        ValueAggregate::Sum => {
            fold_numeric(false, values, NumericAggregate::Sum, division, &mut |_| {})
        }
        ValueAggregate::Avg => {
            fold_numeric(false, values, NumericAggregate::Avg, division, &mut |_| {})
        }
        ValueAggregate::Min => fold_builtin(false, values, MinAccumulator::default, acc_step_one),
        ValueAggregate::Max => fold_builtin(false, values, MaxAccumulator::default, acc_step_one),
        ValueAggregate::Sample => {
            fold_builtin(false, values, SampleAccumulator::default, acc_step_one)
        }
    }
}

// ---------------------------------------------------------------------------
// GROUP BY + aggregates
// ---------------------------------------------------------------------------

pub(crate) struct BuiltinAggregateSequence<'e, I: ViewTermId> {
    linked: Option<crate::vm::Linked<'e, I>>,
    active: Option<crate::vm::RowExpressionFrame<'e, I>>,
    schema: crate::solution::SharedSchema,
    ordinal: usize,
    checkpoint: crate::row_checkpoint::RowCheckpoint,
    seen: Option<crate::AdmittedMap<SolutionTerm<I>, ()>>,
    survivors: BuiltinInputs,
}

#[expect(
    clippy::large_enum_variant,
    reason = "the driver admits the suspended aggregate owner"
)]
pub(crate) enum BuiltinAggregateStart<'e, I: ViewTermId> {
    Complete {
        linked: crate::vm::Linked<'e, I>,
        value: Option<SolutionTerm<I>>,
    },
    Sequence(BuiltinAggregateSequence<'e, I>),
}

#[expect(
    clippy::large_enum_variant,
    reason = "the driver admits the suspended aggregate owner"
)]
pub(crate) enum BuiltinAggregateStep<'e, 'd, I: ViewTermId> {
    Complete {
        linked: crate::vm::Linked<'e, I>,
        value: Option<SolutionTerm<I>>,
    },
    Suspend(BuiltinAggregateSequence<'e, I>, crate::vm::Suspend<'d>),
}

impl<'e, I: ViewTermId> BuiltinAggregateSequence<'e, I> {
    /// The invocation charge belongs here, before any argument runs. Dispatch
    /// COUNT(*), custom and FOLD before this entry; do not charge it twice.
    pub(crate) fn begin<D: DatasetView<Id = I> + Sync>(
        aggregate: &AggregateExpression,
        linked: crate::vm::Linked<'e, I>,
        schema: crate::solution::SharedSchema,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<BuiltinAggregateStart<'e, I>, EvalError> {
        if aggregate.args().len() != 1
            || matches!(
                aggregate.function(),
                AggregateFunction::Custom(_) | AggregateFunction::Fold
            )
        {
            return Err(EvalError::internal(
                "non-unary aggregate entered unary continuation",
            ));
        }
        if let Err(tripped) = ctx.charge(ChargePoint::AggregateInvocation) {
            ctx.record_barrier(tripped);
            return Ok(BuiltinAggregateStart::Complete {
                linked,
                value: None,
            });
        }
        Ok(BuiltinAggregateStart::Sequence(Self {
            linked: Some(linked),
            active: None,
            schema,
            ordinal: 0,
            checkpoint: crate::row_checkpoint::RowCheckpoint::sequential(
                ctx,
                ChargePoint::AggregateAccumulation,
            ),
            seen: aggregate.distinct.then(crate::AdmittedMap::default),
            survivors: BuiltinInputs::new(aggregate, ctx),
        }))
    }

    pub(crate) fn argument_index(&self) -> usize {
        0
    }

    fn complete<'d>(mut self, value: Option<SolutionTerm<I>>) -> BuiltinAggregateStep<'e, 'd, I> {
        BuiltinAggregateStep::Complete {
            linked: self.linked.take().expect("completed aggregate link"),
            value,
        }
    }

    pub(crate) fn step<'d, D: DatasetView<Id = I> + Sync>(
        mut self,
        aggregate: &AggregateExpression,
        indices: &[usize],
        rows: &[RetainedRow<I>],
        ctx: &mut EvalCtx<'d, D>,
    ) -> Result<BuiltinAggregateStep<'e, 'd, I>, EvalError> {
        // A resident run reads a lone variable argument straight from the row (an unbound
        // one skips its row there too, as the frame route does) and copies each dataset
        // value without a native admission frame: an unbounded workspace admits and
        // charges nothing, so the value, the scratch charge and the typed read and
        // allocation refusals are those of the frame route, in the same order.
        let resident = !ctx.growth.is_bounded() && !ctx.may_have_evidence();
        // A group smaller than the first geometric step takes exactly its member count
        // in a workspace that admits nothing; its survivors cannot exceed it.
        let exact = !ctx.growth.is_bounded() && indices.len() < 4;
        loop {
            let direct = if resident && self.active.is_none() {
                indices
                    .get(self.ordinal)
                    .and_then(|&index| {
                        let linked = self.linked.as_ref()?;
                        Some(linked.sole_variable(rows.get(index)?))
                    })
                    .flatten()
            } else {
                None
            };
            let term = if let Some(term) = direct {
                #[cfg(test)]
                crate::eval::LONE_VARIABLE_READ_COUNT.with(|count| count.set(count.get() + 1));
                self.ordinal += 1;
                term
            } else {
                let mut frame = match self.active.take() {
                    Some(frame) => frame,
                    None => {
                        let Some(&index) = indices.get(self.ordinal) else {
                            break;
                        };
                        crate::vm::RowExpressionFrame::begin(
                            self.linked.take().expect("available aggregate link"),
                            rows.get(index)
                                .ok_or_else(|| EvalError::internal("aggregate source row missing"))?
                                .clone_admitted(&ctx.growth)?,
                            ctx,
                        )?
                    }
                };
                match frame.poll(ctx)? {
                    crate::vm::VmStep::Suspend(request) => {
                        self.active = Some(frame);
                        return Ok(BuiltinAggregateStep::Suspend(self, request));
                    }
                    crate::vm::VmStep::Value(value) => {
                        let (linked, _row, term, _evidence) = frame.finish_term(value)?;
                        self.linked = Some(linked);
                        self.ordinal += 1;
                        term
                    }
                }
            };
            let Some(term) = term else {
                continue;
            };
            // The original schedule is argument, checkpoint, DISTINCT,
            // destination admission, owned value, ScratchBytes, retain.
            if let Err(tripped) = self.checkpoint.pass(ctx) {
                ctx.record_barrier(tripped);
                return Ok(self.complete(None));
            }
            if let Some(seen) = &mut self.seen {
                if seen.get(&term).is_some() {
                    continue;
                }
                let _ = seen.insert_admitted(term, (), &ctx.growth)?;
            }
            if !self
                .survivors
                .retain(term, resident, exact.then_some(indices.len()), ctx)?
            {
                return Ok(self.complete(None));
            }
        }
        let value = finish_builtin_aggregate(aggregate, &self.survivors, ctx)?;
        Ok(self.complete(value))
    }
}

/// After argument evaluation, checkpoints and DISTINCT, COUNT needs only
/// cardinality. An observable source read or scratch charge requires the
/// original term materialization even for COUNT.
enum BuiltinInputs {
    Count(usize),
    Terms(AggregateSurvivors),
}

impl BuiltinInputs {
    fn new<D: DatasetView + Sync>(agg: &AggregateExpression, ctx: &EvalCtx<'_, D>) -> Self {
        if matches!(agg.function(), AggregateFunction::Count)
            && crate::engine::Sequencing::for_view::<D>() == crate::engine::Sequencing::Free
            && !ctx.growth.is_bounded()
            && ctx.ledger.is_none()
            && !crate::expr::observes_numeric_cost(ctx)
            && !ctx.may_have_evidence()
        {
            Self::Count(0)
        } else {
            Self::Terms(AggregateSurvivors::new(&ctx.growth))
        }
    }

    fn retain<D: DatasetView + Sync>(
        &mut self,
        term: SolutionTerm<D::Id>,
        resident: bool,
        exact: Option<usize>,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<bool, EvalError> {
        let survivors = match self {
            Self::Count(count) => {
                // Each accepted argument belongs to a distinct row index in
                // the group, so the count is bounded by the index slice.
                *count += 1;
                return Ok(true);
            }
            Self::Terms(values) => values,
        };
        if let Some(members) = exact {
            survivors.reserve_exact(members)?;
        } else {
            survivors.reserve_next()?;
        }
        let value = if resident {
            resident_aggregate_value(ctx.dataset, &ctx.scratch, term, |error| {
                ctx.workspace.source_error(error)
            })?
        } else {
            ctx.scratch
                .try_owned_value_of(ctx.dataset, term, &ctx.growth, |error| {
                    ctx.workspace.source_error(error)
                })?
        };
        if let Err(tripped) = ctx.charge_amount(
            purrdf_core::ResourceDimension::ScratchBytes,
            crate::scratch::value_bytes(&value),
        ) {
            ctx.record_barrier(tripped);
            return Ok(false);
        }
        survivors.push(value)?;
        Ok(true)
    }
}

fn finish_builtin_aggregate<D: DatasetView + Sync>(
    agg: &AggregateExpression,
    inputs: &BuiltinInputs,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let survivors = match inputs {
        BuiltinInputs::Count(count) => {
            let value = ctx
                .growth
                .literal(count, purrdf_xsd::datatype::XSD_INTEGER)?;
            return ctx.intern_workspace_term(value);
        }
        BuiltinInputs::Terms(values) => values,
    };
    // The exact tower's share of the fold, priced from the survivors' lexical forms
    // before any of it runs: a chain of additions whose running total takes the
    // largest scale it meets, a quotient under the query's policy and its
    // rendering, or the comparisons of a running extreme.
    if crate::expr::observes_numeric_cost(ctx)
        && !crate::expr::numeric_step_admitted(
            ctx,
            aggregate_numeric_cost(agg.function(), survivors, ctx.division),
        )
    {
        return Ok(None);
    }

    // Phase 2: fold the (already `DISTINCT`-resolved, already in row order)
    // survivor list through the built-in's [`crate::agg_fn::AggregateAccumulator`]
    // instance — chunked in parallel for a large enough group, strictly
    // sequential for a small one — see [`fold_builtin`]/
    // `crate::parallel::par_chunk_reduce_init`'s docs for why this phase needs
    // no `EvalCtx`/governor access at all (every charge already happened in
    // phase 1 above) and is therefore always safe to chunk regardless of any
    // volatility concern: nothing here can reach `RAND`/`BNODE`/an `EXISTS`
    // re-entry, because nothing here evaluates an expression.
    let sequential = ctx.sequential_operation_required();
    let capability = ctx.growth.clone();
    let value = match agg.function() {
        AggregateFunction::Count => fold_builtin_admitted(
            sequential,
            survivors,
            || Ok(CountAccumulator::default()),
            |acc, value| acc.step_admitted(std::slice::from_ref(value), &capability),
            &capability,
        )?,
        AggregateFunction::Sum => fold_numeric_admitted(
            sequential,
            survivors,
            NumericAggregate::Sum,
            ctx.division,
            &mut |code| ctx.record_expression_error(Some(code)),
            &capability,
        )?,
        AggregateFunction::Avg => fold_numeric_admitted(
            sequential,
            survivors,
            NumericAggregate::Avg,
            ctx.division,
            &mut |code| ctx.record_expression_error(Some(code)),
            &capability,
        )?,
        AggregateFunction::Min => fold_builtin_admitted(
            sequential,
            survivors,
            || Ok(MinAccumulator::default()),
            |acc, value| acc.step_admitted(std::slice::from_ref(value), &capability),
            &capability,
        )?,
        AggregateFunction::Max => fold_builtin_admitted(
            sequential,
            survivors,
            || Ok(MaxAccumulator::default()),
            |acc, value| acc.step_admitted(std::slice::from_ref(value), &capability),
            &capability,
        )?,
        AggregateFunction::Sample => fold_builtin_admitted(
            sequential,
            survivors,
            || Ok(SampleAccumulator::default()),
            |acc, value| acc.step_admitted(std::slice::from_ref(value), &capability),
            &capability,
        )?,
        AggregateFunction::GroupConcat => {
            let sep = agg.separator().unwrap_or(" ");
            fold_builtin_admitted(
                sequential,
                survivors,
                || GroupConcatAccumulator::new_admitted(sep, &capability),
                |acc, value| acc.step_admitted(std::slice::from_ref(value), &capability),
                &capability,
            )?
        }
        // `Custom` was dispatched away at the top of this function, before any
        // charge or row was consulted — this arm cannot be reached by any
        // `AggregateExpression` this crate's own planner ever hands to
        // `eval_aggregate`. `AggregateFunction` is defined in
        // `purrdf_sparql_algebra`, a crate this one does not own, so its
        // `Custom` variant cannot be removed from this match at the type
        // level; a typed, non-panicking internal error is the honest stand-in
        // for that unencodable invariant (never observed by any test or
        // conformance case — see this function's own dispatch order).
        AggregateFunction::Custom(_) => {
            return Err(EvalError::internal(
                "AggregateFunction::Custom reached the built-in dispatch arm; the Custom \
                 short-circuit at the top of eval_aggregate should have already handled it",
            ));
        }
        // Unreachable for exactly the same reason `Custom` is: `FOLD` was
        // dispatched to `crate::cdt_agg::eval_fold` at the top of this function,
        // before any row was consulted, because its phase 1 retains unbound rows
        // that the loop above has already skipped. Reaching here would mean
        // folding a `FOLD` over a survivor list its own semantics never built, so
        // it is a typed internal error rather than a silently wrong answer.
        AggregateFunction::Fold => {
            return Err(EvalError::internal(
                "AggregateFunction::Fold reached the built-in dispatch arm; the FOLD \
                 short-circuit at the top of eval_aggregate should have already handled it",
            ));
        }
    };
    value
        .map(|value| ctx.intern_workspace_term(value))
        .transpose()
        .map(Option::flatten)
}

crate::vm::row_continuation!(BuiltinAggregateSequence, schema);

pub(crate) struct CustomAggregateSequence<'e, I: ViewTermId> {
    links: AdmittedVec<crate::vm::Linked<'e, I>>,
    active: Option<crate::vm::RowExpressionFrame<'e, I>>,
    row: Option<RetainedRow<I>>,
    schema: crate::solution::SharedSchema,
    custom: Arc<dyn crate::agg_fn::CustomAggregate>,
    state_bound: u64,
    ordinal: usize,
    argument: usize,
    tuple: Option<AggregateSurvivors>,
    checkpoint: crate::row_checkpoint::RowCheckpoint,
    seen: Option<AggregateTupleWitnesses>,
    // Payloads and their vector must die before their original independent grants.
    survivors: AdmittedVec<Vec<TermValue>>,
    survivor_owners: AdmittedVec<AggregateSurvivorOwners>,
}

#[expect(
    clippy::large_enum_variant,
    reason = "the driver admits suspended aggregate storage"
)]
pub(crate) enum CustomAggregateStart<'e, I: ViewTermId> {
    Complete {
        links: AdmittedVec<crate::vm::Linked<'e, I>>,
        value: Option<SolutionTerm<I>>,
    },
    Sequence(CustomAggregateSequence<'e, I>),
}

#[expect(
    clippy::large_enum_variant,
    reason = "the driver admits suspended aggregate storage"
)]
pub(crate) enum CustomAggregateStep<'e, 'd, I: ViewTermId> {
    Complete {
        links: AdmittedVec<crate::vm::Linked<'e, I>>,
        value: Option<SolutionTerm<I>>,
    },
    Suspend(CustomAggregateSequence<'e, I>, crate::vm::Suspend<'d>),
}

impl<'e, I: ViewTermId> CustomAggregateSequence<'e, I> {
    pub(crate) fn begin<D: DatasetView<Id = I> + Sync>(
        iri: &str,
        aggregate: &AggregateExpression,
        links: AdmittedVec<crate::vm::Linked<'e, I>>,
        row_count: usize,
        schema: crate::solution::SharedSchema,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<CustomAggregateStart<'e, I>, EvalError> {
        if let Err(tripped) = ctx.charge(ChargePoint::AggregateInvocation) {
            ctx.record_barrier(tripped);
            return Ok(CustomAggregateStart::Complete { links, value: None });
        }
        let custom = ctx
            .aggregates
            .resolve(iri)
            .cloned()
            .ok_or_else(|| missing_custom_aggregate(iri, &ctx.growth))?;
        let state_bound =
            crate::agg_fn::state_bound_contained_admitted(custom.as_ref(), iri, &ctx.growth)?;
        if let Err(tripped) =
            ctx.charge_amount(purrdf_core::ResourceDimension::ScratchBytes, state_bound)
        {
            ctx.record_barrier(tripped);
            return Ok(CustomAggregateStart::Complete { links, value: None });
        }
        let capacity = if aggregate.distinct { 0 } else { row_count };
        // Preserve the old allocation order: owners backing, then tuple backing.
        let survivor_owners = AdmittedVec::with_capacity(capacity, &ctx.growth)?;
        let survivors = AdmittedVec::with_capacity(capacity, &ctx.growth)?;
        Ok(CustomAggregateStart::Sequence(Self {
            links,
            active: None,
            row: None,
            schema,
            custom,
            state_bound,
            ordinal: 0,
            argument: 0,
            tuple: None,
            checkpoint: crate::row_checkpoint::RowCheckpoint::sequential(
                ctx,
                ChargePoint::AggregateAccumulation,
            ),
            seen: aggregate.distinct.then(AggregateTupleWitnesses::default),
            survivors,
            survivor_owners,
        }))
    }

    pub(crate) fn argument_index(&self) -> usize {
        self.argument
    }

    fn complete<'d>(self, value: Option<SolutionTerm<I>>) -> CustomAggregateStep<'e, 'd, I> {
        CustomAggregateStep::Complete {
            links: self.links,
            value,
        }
    }

    pub(crate) fn step<'d, D: DatasetView<Id = I> + Sync>(
        mut self,
        iri: &str,
        aggregate: &AggregateExpression,
        indices: &[usize],
        rows: &[RetainedRow<I>],
        ctx: &mut EvalCtx<'d, D>,
    ) -> Result<CustomAggregateStep<'e, 'd, I>, EvalError> {
        while self.ordinal < indices.len() {
            if self.tuple.is_none() {
                self.tuple = Some(AggregateSurvivors::new(&ctx.growth));
                self.argument = 0;
                let index = indices[self.ordinal];
                self.row = Some(
                    rows.get(index)
                        .ok_or_else(|| {
                            EvalError::internal("custom aggregate source row is absent")
                        })?
                        .clone_admitted(&ctx.growth)?,
                );
            }
            if self.argument < aggregate.args().len() {
                let mut frame = if let Some(frame) = self.active.take() {
                    frame
                } else {
                    let link = crate::vm::take_slot(&mut self.links, self.argument)?;
                    crate::vm::RowExpressionFrame::begin(
                        link,
                        self.row.take().expect("one custom aggregate source row"),
                        ctx,
                    )?
                };
                match frame.poll(ctx)? {
                    crate::vm::VmStep::Suspend(request) => {
                        self.active = Some(frame);
                        return Ok(CustomAggregateStep::Suspend(self, request));
                    }
                    crate::vm::VmStep::Value(value) => {
                        let (link, row, term, _evidence) = frame.finish_term(value)?;
                        self.row = Some(row);
                        crate::vm::restore_slot(&mut self.links, self.argument, link);
                        let Some(term) = term else {
                            // An unbound tuple position skips the remaining arguments
                            // and this row's checkpoint, DISTINCT and callbacks.
                            self.tuple = None;
                            self.row = None;
                            self.ordinal += 1;
                            continue;
                        };
                        let tuple = self.tuple.as_mut().expect("one argument tuple");
                        tuple.reserve_next()?;
                        tuple.push(ctx.scratch.try_owned_value_of(
                            ctx.dataset,
                            term,
                            &ctx.growth,
                            |error| ctx.workspace.source_error(error),
                        )?)?;
                        self.argument += 1;
                        continue;
                    }
                }
            }
            let tuple = self.tuple.take().expect("one complete argument tuple");
            self.row = None;
            self.ordinal += 1;
            if let Err(tripped) = self.checkpoint.pass(ctx) {
                ctx.record_barrier(tripped);
                return Ok(self.complete(None));
            }
            if let Some(seen) = &mut self.seen
                && !seen.keep(&tuple, &self.survivors, &ctx.growth)?
            {
                continue;
            }
            let tuple_bytes = tuple
                .iter()
                .map(crate::scratch::value_bytes)
                .fold(0u64, u64::saturating_add);
            if let Err(tripped) =
                ctx.charge_amount(purrdf_core::ResourceDimension::ScratchBytes, tuple_bytes)
            {
                ctx.record_barrier(tripped);
                return Ok(self.complete(None));
            }
            self.survivors.reserve_next()?;
            self.survivor_owners.reserve_next()?;
            let (values, owners) = tuple.into_parts();
            self.survivors.push_reserved(values);
            self.survivor_owners.push_reserved(owners);
        }
        let value = finish_custom_aggregate(
            iri,
            aggregate,
            &self.custom,
            self.state_bound,
            &self.survivors,
            ctx,
        )?;
        Ok(self.complete(value))
    }
}

fn finish_custom_aggregate<D: DatasetView + Sync>(
    iri: &str,
    agg: &AggregateExpression,
    custom: &Arc<dyn crate::agg_fn::CustomAggregate>,
    state_bound: u64,
    survivors: &[Vec<TermValue>],
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let stable = crate::agg_fn::volatility_contained_admitted(custom.as_ref(), iri, &ctx.growth)?
        == Volatility::Stable;
    let sequential = ctx.sequential_operation_required() || !stable;
    let chunk_count = crate::parallel::planned_aggregate_chunk_count(sequential, survivors.len());
    if chunk_count > 1 {
        let extra = state_bound.saturating_mul(u64::try_from(chunk_count - 1).unwrap_or(u64::MAX));
        if let Err(tripped) = ctx.charge_amount(purrdf_core::ResourceDimension::ScratchBytes, extra)
        {
            ctx.record_barrier(tripped);
            return Ok(None);
        }
    }
    let scalarvals = AggregateScalarvals::resolve(agg, &ctx.growth)?;
    let cost = crate::agg_fn::exact_numeric_cost_contained_admitted(
        custom.as_ref(),
        iri,
        survivors,
        &scalarvals,
        ctx.division,
        &ctx.growth,
    )?;
    if !crate::expr::numeric_step_admitted(ctx, cost) {
        return Ok(None);
    }
    let accumulator = crate::parallel::par_chunk_reduce_init_admitted(
        sequential,
        survivors,
        &ctx.growth,
        || {
            crate::agg_fn::init_contained_admitted(
                custom.as_ref(),
                iri,
                &scalarvals,
                ctx.division,
                &ctx.growth,
            )
        },
        |accumulator, tuple| {
            crate::agg_fn::step_contained_admitted(accumulator, iri, tuple, &ctx.growth)
        },
        |accumulator, other| {
            crate::agg_fn::combine_contained_admitted(accumulator, iri, other, &ctx.growth)
        },
    )?;
    let value = crate::agg_fn::finish_contained_admitted(
        accumulator,
        iri,
        &mut |code| ctx.record_expression_error(Some(code)),
        &ctx.growth,
    )?;
    Ok(value
        .map(|value| ctx.intern_workspace_term(value))
        .transpose()?
        .flatten())
}

crate::vm::row_continuation!(CustomAggregateSequence, schema);

pub(crate) enum GroupLink<'e> {
    Borrowed(&'e [(Variable, AggregateExpression)]),
    Copied(crate::expr::PreparedPattern),
}

type MaterializedGroups<I> = AdmittedVec<(usize, RetainedRow<I>, AdmittedVec<usize>)>;

pub(crate) struct GroupSequence<'e, I: ViewTermId> {
    input: SolutionSeq<I>,
    out_schema: crate::solution::SharedSchema,
    groups: MaterializedGroups<I>,
    links: AdmittedVec<AdmittedVec<crate::vm::Linked<'e, I>>>,
    active: Option<GroupAggregate<'e, I>>,
    output: RowsBuilder<I>,
    row: Option<RetainedRow<I>>,
    lift: crate::governor::lift::DetachedLift,
    group_tracking: bool,
    native: bool,
    var_count: usize,
    group: usize,
    aggregate: usize,
}

enum GroupAggregate<'e, I: ViewTermId> {
    Builtin {
        sequence: BuiltinAggregateSequence<'e, I>,
        // The argument's exact slot is absent while the unary VM owns it.
        remaining: AdmittedVec<crate::vm::Linked<'e, I>>,
    },
    Custom(CustomAggregateSequence<'e, I>),
    Fold(crate::cdt_agg::FoldSequence<'e, I>),
}

#[expect(
    clippy::large_enum_variant,
    reason = "the driver admits the GROUP continuation"
)]
pub(crate) enum GroupStart<'e, I: ViewTermId> {
    Complete(Evaluated<I>),
    Sequence(GroupSequence<'e, I>),
}
#[expect(
    clippy::large_enum_variant,
    reason = "the suspended GROUP already has its driver owner"
)]
pub(crate) enum GroupStep<'e, 'd, I: ViewTermId> {
    Complete(Evaluated<I>),
    Suspend(GroupSequence<'e, I>, crate::vm::Suspend<'d>),
}

/// Validate the syntactic output before any child evaluation.
pub(crate) fn group_output_schema<D: DatasetView + Sync>(
    variables: &[Variable],
    aggregates: &[(Variable, AggregateExpression)],
    ctx: &EvalCtx<'_, D>,
) -> Result<crate::solution::SharedSchema, EvalError> {
    let mut schema = crate::solution::SchemaBuilder::new(&ctx.growth);
    schema.try_extend(variables.iter().cloned())?;
    for (out_var, _) in aggregates {
        let next = schema.vars().len();
        if schema.push(out_var.clone())? != next {
            return Err(EvalError::config(
                "aggregate output collides with another group output",
            ));
        }
    }
    schema.finish()?.shared_admitted(&ctx.growth)
}

fn link_group_expressions_with_owner<'e, D: DatasetView + Sync>(
    node: &GraphPattern,
    aggregates: &[(Variable, AggregateExpression)],
    owner: &GroupLink<'e>,
    schema: &VarSchema,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<AdmittedVec<AdmittedVec<crate::vm::Linked<'e, D::Id>>>, EvalError> {
    if let GroupLink::Borrowed(original) = owner
        && !std::ptr::eq(*original, aggregates)
    {
        return Err(EvalError::internal("GROUP changed its aggregate owner"));
    }
    let mut groups = AdmittedVec::with_capacity(aggregates.len(), &ctx.growth)?;
    for (ordinal, (_, aggregate)) in aggregates.iter().enumerate() {
        let mut links = AdmittedVec::new(&ctx.growth);
        for (slot, expression) in aggregate
            .args()
            .iter()
            .chain(aggregate.order_by().iter().map(OrderExpression::expression))
            .enumerate()
        {
            let program = crate::vm::program_at(ctx, node, expression)?;
            let link = match owner {
                GroupLink::Borrowed(original) => {
                    let original = *original;
                    let expression = original[ordinal].1.args().get(slot).unwrap_or_else(|| {
                        original[ordinal].1.order_by()[slot - original[ordinal].1.args().len()]
                            .expression()
                    });
                    crate::vm::Linked::link_admitted(program, expression, schema, ctx)?
                }
                GroupLink::Copied(pattern) => crate::vm::Linked::link_copied_filter_owner_admitted(
                    program,
                    expression,
                    pattern.clone(),
                    schema,
                    ctx,
                )?,
            };
            links.push(link)?;
        }
        groups.push(links)?;
    }
    Ok(groups)
}

pub(crate) fn begin_group_child_with_owner<'e, D: DatasetView + Sync>(
    node: &GraphPattern,
    aggregates: &[(Variable, AggregateExpression)],
    owner: &GroupLink<'e>,
    out_schema: crate::solution::SharedSchema,
    lift: crate::governor::lift::DetachedLift,
    child: Evaluated<D::Id>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<GroupStart<'e, D::Id>, EvalError> {
    let GraphPattern::Group { variables, .. } = node else {
        return Err(EvalError::internal(
            "GROUP continuation lost its grouping variables",
        ));
    };
    let mut lift = lift.attach(node);
    let Some(input) = lift.absorb(0, child) else {
        return Ok(GroupStart::Complete(
            lift.finish(SolutionSeq::empty(out_schema)),
        ));
    };
    ctx.note_cursor_buffer(crate::eval::CursorBufferReason::AggregateState);
    let var_count = out_schema
        .len()
        .checked_sub(aggregates.len())
        .ok_or_else(|| EvalError::internal("GROUP output schema lost aggregate columns"))?;
    let group_tracking = ctx.evidence_input.is_some()
        || !input.rows.search_evidence().is_virtual()
        || input.rows.may_have_evidence_attachment();
    let groups = materialized_groups(
        node,
        &input,
        &out_schema,
        var_count,
        variables.is_empty(),
        !aggregates.is_empty(),
        ctx,
    )?;
    // Preserve the original post-grouping, pre-link host metadata order.
    // Actual registry classification rejects SPARQL and expression bodies;
    // a separate pass excludes every EXISTS without skipping metadata calls.
    let native = !ctx.growth.is_bounded()
        && ctx.may_fork_governed_loop()
        && aggregates
            .iter()
            .all(|(_, aggregate)| ctx.may_fork_aggregate(aggregate))
        && aggregates.iter().all(|(_, aggregate)| {
            aggregate
                .args()
                .iter()
                .chain(aggregate.order_by().iter().map(OrderExpression::expression))
                .all(|expression| !crate::parallel::expression_re_enters_evaluation(expression))
        });
    let links = link_group_expressions_with_owner(node, aggregates, owner, &input.schema, ctx)?;
    Ok(GroupStart::Sequence(GroupSequence {
        input,
        out_schema,
        groups,
        links,
        active: None,
        output: RowsBuilder::new(&ctx.growth),
        row: None,
        lift: lift.detach(),
        group_tracking,
        native,
        var_count,
        group: 0,
        aggregate: 0,
    }))
}

/// Complete the original native across-group kernel after graph materialization.
fn complete_parallel_groups<D: DatasetView + Sync, M: GroupDomain>(
    sequence: GroupSequence<'_, D::Id>,
    node: &GraphPattern,
    aggregates: &[(Variable, AggregateExpression)],
    domain: M,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    let GroupSequence {
        input: mut seq,
        out_schema,
        groups,
        mut links,
        group_tracking,
        var_count,
        lift,
        ..
    } = sequence;
    let lift = lift.attach(node);
    let out_width = out_schema.len();
    let in_schema = seq.schema.clone();
    let search_evidence = seq.rows.search_evidence().clone();
    let mut rows = {
        let base = ctx.scratch.computed_count();
        // Preserve worker witnesses with their ordered group ledgers so the
        // original source receipts reach the parent context.
        let loop_ledger = crate::row_checkpoint::ItemLedger::for_items(ctx);
        let arena = ctx.lend_arena();
        let outcome = par_loop_try_map_owned(
            ctx.needs_bounded_loop_blocks(),
            ctx.sequential_operation_required(),
            &groups,
            || {
                let fresh: Vec<Vec<_>> = links
                    .iter()
                    .map(|agg| agg.iter().map(crate::vm::Linked::fresh).collect())
                    .collect();
                let mut child = ctx.fork_for_worker(arena.as_ref())?;
                let mut ledger = loop_ledger.clone();
                ledger.defer(&mut child);
                Ok((child, fresh, ledger))
            },
            |(child, links, ledger), acc, (ordinal, key, idxs)| {
                if !ledger.admits(*ordinal) {
                    return Ok(());
                }
                let mut row = purrdf_core::smallvec![None; out_width];
                // `key` was built from `key_cols` (one cell per GROUP BY variable), so
                // `key.len() == var_count`: one memcpy replaces the indexed loop.
                row[..var_count].copy_from_slice(key);
                for (j, ((_, agg), links)) in aggregates.iter().zip(links.iter_mut()).enumerate() {
                    row[var_count + j] = complete_inline_aggregate(
                        agg, links, idxs, &seq.rows, &in_schema, domain, child,
                    )?;
                }
                let row = RetainedRow::from_resident(row);
                let row = if group_tracking {
                    row.with_evidence(
                        aggregate_evidence(
                            &group_evidence(idxs, &seq.rows, child)?,
                            aggregates,
                            child,
                        )?,
                        &child.growth,
                    )?
                } else {
                    row
                };
                acc.push(crate::parallel::minted_row(&child.scratch, base, row)?);
                ledger.settle(1, child);
                Ok(())
            },
            |(child, _, ledger)| {
                (
                    core::mem::take(&mut child.witness),
                    ledger.finish(child, &loop_ledger),
                )
            },
        );
        ctx.reclaim_arena(arena)?;
        let (minted, harvests): (OrderedRows<_>, _) = outcome?;
        let (witnesses, chunks): (purrdf_core::SmallVec<[_; 1]>, purrdf_core::SmallVec<[_; 1]>) =
            harvests.into_iter().unzip();
        // The commit re-interns each kept group's row in group order, charging the growth
        // at its group.
        let admit_row = |ctx: &mut EvalCtx<'_, D>, row| {
            crate::parallel::reintern_minted_row(&mut ctx.scratch, ctx.dataset, row, &ctx.growth)
        };
        let (mut rows, resume) = if ctx.governor_state().is_none() {
            // Group workers have finished reading the input. A plain fold has no
            // continuation. Reuse its input only when that capacity does not exceed
            // the exact grouped output; otherwise release it before fresh admission.
            let (input, _search_owner) = core::mem::take(&mut seq.rows)
                .into_resident_rows()
                .map_err(|_| {
                    EvalError::WorkspaceUnpriced("worker row buffer requires resident ownership")
                })?;
            let out = if input.capacity() <= minted.len() {
                input
            } else {
                drop(input);
                Vec::new()
            };
            loop_ledger.commit_into(ctx, minted, chunks, out, admit_row)?
        } else {
            loop_ledger.commit(ctx, minted, chunks, admit_row)?
        };
        ctx.absorb_worker_witnesses(witnesses)?;
        // A worker stopped on what its groups minted, short of what the commit charged for
        // them: the rest of the groups fold here, in order, as the sequential loop does.
        if let Some(resume) = resume {
            for (_, key, idxs) in &groups[resume..] {
                let mut row = purrdf_core::smallvec![None; out_width];
                row[..var_count].copy_from_slice(key);
                for (j, ((_, agg), links)) in aggregates
                    .iter()
                    .zip(links.as_mut_slice().iter_mut())
                    .enumerate()
                {
                    row[var_count + j] = complete_inline_aggregate(
                        agg,
                        links.as_mut_slice(),
                        idxs,
                        &seq.rows,
                        &in_schema,
                        domain,
                        ctx,
                    )?;
                }
                let row = RetainedRow::from_resident(row);
                rows.push(if group_tracking {
                    row.with_evidence(
                        aggregate_evidence(
                            &group_evidence(idxs, &seq.rows, ctx)?,
                            aggregates,
                            ctx,
                        )?,
                        &ctx.growth,
                    )?
                } else {
                    row
                });
            }
        }
        RowsBuilder::from_storage(
            AdmittedVec::from_parts(rows, None, &ctx.growth),
            &ctx.growth,
        )
        .finish()?
    };
    rows.retain_search_evidence(search_evidence);
    // An `EXISTS` inside an aggregate argument is an opaque edge; see `eval_left_join`.
    if let Some(tripped) = ctx.expression_barrier.observed() {
        return Ok(Evaluated::Truncated(Truncation::barred_at(
            node, tripped, out_schema,
        )));
    }
    Ok(lift.finish(SolutionSeq {
        schema: out_schema,
        rows,
    }))
}

impl<'e, I: ViewTermId> GroupSequence<'e, I> {
    pub(crate) fn aggregate_index(&self) -> usize {
        self.aggregate
    }
    /// FOLD slots include arguments THEN the aggregate's own ORDER keys.
    pub(crate) fn expression_index(&self) -> usize {
        match self.active.as_ref().expect("suspended GROUP aggregate") {
            GroupAggregate::Builtin { sequence, .. } => sequence.argument_index(),
            GroupAggregate::Custom(sequence) => sequence.argument_index(),
            GroupAggregate::Fold(sequence) => sequence.argument_index(),
        }
    }
    fn finish_aggregate(
        &mut self,
        links: AdmittedVec<crate::vm::Linked<'e, I>>,
        value: Option<SolutionTerm<I>>,
    ) -> Result<(), EvalError> {
        crate::vm::restore_slot(&mut self.links, self.aggregate, links);
        self.row
            .as_mut()
            .expect("unpublished GROUP output row")
            .set_unpublished_cell_unique(self.var_count + self.aggregate, value)?;
        self.aggregate += 1;
        Ok(())
    }

    pub(crate) fn step<'d, D: DatasetView<Id = I> + Sync, M: GroupDomain>(
        mut self,
        node: &GraphPattern,
        aggregates: &[(Variable, AggregateExpression)],
        domain: M,
        ctx: &mut EvalCtx<'d, D>,
    ) -> Result<GroupStep<'e, 'd, I>, EvalError> {
        if self.native {
            return complete_parallel_groups(self, node, aggregates, domain, ctx)
                .map(GroupStep::Complete);
        }
        while self.group < self.groups.len() {
            if self.row.is_none() {
                // The key cells, then one unbound cell per aggregate, each written once.
                let key = &self.groups[self.group].1;
                let width = self.out_schema.len();
                self.row = Some(RetainedRow::from_cells(
                    width,
                    key.iter()
                        .copied()
                        .chain(std::iter::repeat_n(None, width - self.var_count)),
                    &ctx.growth,
                )?);
                self.aggregate = 0;
            }
            if self.aggregate == aggregates.len() {
                let row = self.row.take().expect("completed GROUP output row");
                let members = &self.groups[self.group].2;
                self.output.push_row(if self.group_tracking {
                    row.with_evidence(
                        aggregate_evidence(
                            &group_evidence(members, &self.input.rows, ctx)?,
                            aggregates,
                            ctx,
                        )?,
                        &ctx.growth,
                    )?
                } else {
                    row
                })?;
                self.group += 1;
                continue;
            }
            let aggregate = &aggregates[self.aggregate].1;
            let members = &self.groups[self.group].2;
            if let Some(active) = self.active.take() {
                match active {
                    GroupAggregate::Builtin {
                        sequence,
                        mut remaining,
                    } => match sequence.step(aggregate, members, &self.input.rows, ctx)? {
                        BuiltinAggregateStep::Suspend(sequence, request) => {
                            self.active = Some(GroupAggregate::Builtin {
                                sequence,
                                remaining,
                            });
                            return Ok(GroupStep::Suspend(self, request));
                        }
                        BuiltinAggregateStep::Complete { linked, value } => {
                            crate::vm::restore_slot(&mut remaining, 0, linked);
                            self.finish_aggregate(remaining, value)?;
                        }
                    },
                    GroupAggregate::Custom(sequence) => {
                        let AggregateFunction::Custom(iri) = aggregate.function() else {
                            return Err(EvalError::internal(
                                "GROUP custom aggregate identity changed",
                            ));
                        };
                        match sequence.step(
                            iri.as_str(),
                            aggregate,
                            members,
                            &self.input.rows,
                            ctx,
                        )? {
                            CustomAggregateStep::Suspend(sequence, request) => {
                                self.active = Some(GroupAggregate::Custom(sequence));
                                return Ok(GroupStep::Suspend(self, request));
                            }
                            CustomAggregateStep::Complete { links, value } => {
                                self.finish_aggregate(links, value)?;
                            }
                        }
                    }
                    GroupAggregate::Fold(sequence) => {
                        match sequence.step(aggregate, members, &self.input.rows, ctx)? {
                            crate::cdt_agg::FoldStep::Suspend(sequence, request) => {
                                self.active = Some(GroupAggregate::Fold(sequence));
                                return Ok(GroupStep::Suspend(self, request));
                            }
                            crate::cdt_agg::FoldStep::Complete { links, value } => {
                                self.finish_aggregate(links, value)?;
                            }
                        }
                    }
                }
                continue;
            }
            let mut links = crate::vm::take_slot(&mut self.links, self.aggregate)?;
            match aggregate.function() {
                AggregateFunction::Count if aggregate.args().is_empty() => {
                    // This original path has no VM argument to suspend. It owns
                    // invocation/checkpoint/distinct visibility/count finalization.
                    let value = eval_count_star(
                        aggregate,
                        members,
                        &self.input.rows,
                        &self.input.schema,
                        domain,
                        ctx,
                    )?;
                    self.finish_aggregate(links, value)?;
                }
                AggregateFunction::Custom(iri) => {
                    match CustomAggregateSequence::begin(
                        iri.as_str(),
                        aggregate,
                        links,
                        members.len(),
                        self.input.schema.clone(),
                        ctx,
                    )? {
                        CustomAggregateStart::Complete { links, value } => {
                            self.finish_aggregate(links, value)?;
                        }
                        CustomAggregateStart::Sequence(sequence) => {
                            self.active = Some(GroupAggregate::Custom(sequence));
                        }
                    }
                }
                AggregateFunction::Fold => {
                    match crate::cdt_agg::FoldSequence::begin(
                        aggregate,
                        links,
                        self.input.schema.clone(),
                        ctx,
                    )? {
                        crate::cdt_agg::FoldStart::Complete { links, value } => {
                            self.finish_aggregate(links, value)?;
                        }
                        crate::cdt_agg::FoldStart::Sequence(sequence) => {
                            self.active = Some(GroupAggregate::Fold(sequence));
                        }
                    }
                }
                _ => {
                    let linked = crate::vm::take_slot(&mut links, 0)?;
                    match BuiltinAggregateSequence::begin(
                        aggregate,
                        linked,
                        self.input.schema.clone(),
                        ctx,
                    )? {
                        BuiltinAggregateStart::Complete { linked, value } => {
                            crate::vm::restore_slot(&mut links, 0, linked);
                            self.finish_aggregate(links, value)?;
                        }
                        BuiltinAggregateStart::Sequence(sequence) => {
                            self.active = Some(GroupAggregate::Builtin {
                                sequence,
                                remaining: links,
                            });
                        }
                    }
                }
            }
        }
        let mut rows = self.output.finish()?;
        rows.retain_search_evidence(self.input.rows.search_evidence().clone());
        if let Some(tripped) = ctx.expression_barrier.observed() {
            return Ok(GroupStep::Complete(Evaluated::Truncated(
                Truncation::barred_at(node, tripped, self.out_schema),
            )));
        }
        Ok(GroupStep::Complete(self.lift.attach(node).finish(
            SolutionSeq {
                schema: self.out_schema,
                rows,
            },
        )))
    }
}

fn materialized_groups<D: DatasetView + Sync>(
    node: &GraphPattern,
    seq: &SolutionSeq<D::Id>,
    out_schema: &crate::solution::SharedSchema,
    var_count: usize,
    no_variables: bool,
    has_aggregates: bool,
    ctx: &EvalCtx<'_, D>,
) -> Result<MaterializedGroups<D::Id>, EvalError> {
    let mut key_cols = AdmittedVec::with_capacity(var_count, &ctx.growth)?;
    for variable in &out_schema.vars()[..var_count] {
        key_cols.push(seq.schema.index_of(variable))?;
    }

    // The physical series strategy partitions the same native keys in one
    // ordered pass, then restores first-seen groups and original member order.
    // Every aggregate below still uses its original body and argument order.
    let mut groups = if ctx.bucketed_group == Some(std::ptr::from_ref(node) as usize) {
        ctx.shape_state.work.add(
            u64::try_from(seq.rows.len()).map_err(|_| EvalError::WorkspaceBoundOverflow)?,
            u64::try_from(seq.rows.len()).map_err(|_| EvalError::WorkspaceBoundOverflow)?,
        )?;
        crate::shapes::bucket::partition(seq, &key_cols, &ctx.growth)?
    } else if !ctx.growth.is_bounded() {
        resident_groups(seq, &key_cols, &ctx.growth)?
    } else {
        let mut group_index = crate::AdmittedMap::<RetainedRow<D::Id>, usize>::default();
        let mut groups = AdmittedVec::new(&ctx.growth);
        for (idx, row) in seq.rows.iter().enumerate() {
            let key = RetainedRow::from_cells(
                key_cols.len(),
                key_cols.iter().map(|c| c.and_then(|c| row[c])),
                &ctx.growth,
            )?;
            let next_ordinal = groups.len();
            if let Some(&ordinal) = group_index.get(&key) {
                let (_, _, members): &mut (usize, RetainedRow<D::Id>, AdmittedVec<usize>) =
                    &mut groups.as_mut_slice()[ordinal];
                members.push(idx)?;
            } else {
                let mut members = AdmittedVec::new(&ctx.growth);
                members.push(idx)?;
                let _ = group_index.insert_admitted(
                    key.clone_admitted(&ctx.growth)?,
                    next_ordinal,
                    &ctx.growth,
                )?;
                groups.push((next_ordinal, key, members))?;
            }
        }
        groups
    };
    // No GROUP BY + empty input + aggregates → a single empty group.
    if groups.is_empty() && no_variables && has_aggregates {
        groups.push((
            0,
            RetainedRow::from_cells(0, std::iter::empty(), &ctx.growth)?,
            AdmittedVec::new(&ctx.growth),
        ))?;
    }

    Ok(groups)
}

/// The result owns the cells. Cache the hash for table growth and compare
/// against the original survivor on collisions, including unbound cells.
#[derive(Default)]
struct ResidentIndex(purrdf_core::hash::table::HashTable<(u64, usize)>);

impl ResidentIndex {
    fn probe(
        &mut self,
        hash: u64,
        next: usize,
        equal: impl Fn(usize) -> bool,
    ) -> Result<Option<usize>, EvalError> {
        if let Some(&(_, ordinal)) = self
            .0
            .find(hash, |&(stored, ordinal)| stored == hash && equal(ordinal))
        {
            return Ok(Some(ordinal));
        }
        self.0
            .try_reserve(1, |&(stored, _)| stored)
            .map_err(|_| EvalError::AllocationFailed {
                construct: "resident row index",
            })?;
        self.0
            .insert_unique(hash, (hash, next), |&(stored, _)| stored);
        Ok(None)
    }
}

/// Group the rows of a workspace that admits nothing. Each key is hashed once and
/// probed once, and the index holds a group's ordinal beside its hash instead of a
/// second copy of the key, so a growing table never reads a row again. Groups keep
/// first-seen order and members input order, as the admitted index gives them.
fn resident_groups<I: ViewTermId>(
    seq: &SolutionSeq<I>,
    key_cols: &[Option<usize>],
    workspace: &crate::WorkspaceCapability,
) -> Result<MaterializedGroups<I>, EvalError> {
    use std::hash::{Hash, Hasher};
    let mut index = ResidentIndex::default();
    let mut groups: MaterializedGroups<I> = AdmittedVec::new(workspace);
    for (idx, row) in seq.rows.iter().enumerate() {
        let cells = || key_cols.iter().map(|c| c.and_then(|c| row[c]));
        let mut hash = purrdf_hash::fixed::FixedHasher::default();
        for cell in cells() {
            cell.hash(&mut hash);
        }
        let found = index.probe(hash.finish(), groups.len(), |i| {
            groups[i].1.iter().copied().eq(cells())
        })?;
        if let Some(ordinal) = found {
            groups.as_mut_slice()[ordinal].2.push(idx)?;
        } else {
            let ordinal = groups.len();
            let mut members = AdmittedVec::new(workspace);
            members.push(idx)?;
            let key = RetainedRow::from_cells(key_cols.len(), cells(), workspace)?;
            groups.push((ordinal, key, members))?;
        }
    }
    Ok(groups)
}

impl<'e, I: ViewTermId> crate::vm::RowContinuation<'e, I> for GroupSequence<'e, I> {
    fn row_frame<'s>(&'s self) -> &'s crate::vm::RowExpressionFrame<'e, I>
    where
        'e: 's,
    {
        match self.active.as_ref().expect("suspended GROUP aggregate") {
            GroupAggregate::Builtin { sequence, .. } => sequence.row_frame(),
            GroupAggregate::Custom(sequence) => sequence.row_frame(),
            GroupAggregate::Fold(sequence) => sequence.row_frame(),
        }
    }
    fn row_frame_mut<'s>(&'s mut self) -> &'s mut crate::vm::RowExpressionFrame<'e, I>
    where
        'e: 's,
    {
        match self.active.as_mut().expect("suspended GROUP aggregate") {
            GroupAggregate::Builtin { sequence, .. } => sequence.row_frame_mut(),
            GroupAggregate::Custom(sequence) => sequence.row_frame_mut(),
            GroupAggregate::Fold(sequence) => sequence.row_frame_mut(),
        }
    }
    fn schema(&self) -> &VarSchema {
        &self.input.schema
    }
}

pub(crate) trait GroupDomain: Copy + Sync {
    fn visible(
        &self,
        schema: &VarSchema,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<AdmittedVec<usize>>, EvalError>;
}

impl GroupDomain for () {
    fn visible(
        &self,
        schema: &VarSchema,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<AdmittedVec<usize>>, EvalError> {
        crate::blank_scope::visible_columns_admitted(schema, workspace)
    }
}

impl GroupDomain for &[Variable] {
    fn visible(
        &self,
        schema: &VarSchema,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<AdmittedVec<usize>>, EvalError> {
        let mut columns = AdmittedVec::new(workspace);
        for name in *self {
            if let Some(column) = schema.index_of(name) {
                columns.push(column)?;
            }
        }
        Ok(Some(columns))
    }
}

impl GroupDomain for Option<&[Variable]> {
    fn visible(
        &self,
        schema: &VarSchema,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<AdmittedVec<usize>>, EvalError> {
        match self {
            Some(domain) => domain.visible(schema, workspace),
            None => ().visible(schema, workspace),
        }
    }
}

fn aggregate_evidence<D: DatasetView + Sync>(
    evidence: &crate::evidence_exec::RowEvidence,
    aggregates: &[(Variable, AggregateExpression)],
    ctx: &EvalCtx<'_, D>,
) -> Result<crate::evidence_exec::RowEvidence, EvalError> {
    match &ctx.evidence_input {
        Some(input) => {
            input.aggregate_evidence(evidence, aggregates, ctx.active_graph, &ctx.growth)
        }
        None => evidence.native_aggregate(aggregates, &ctx.growth, || {
            ctx.evidence_owner()?.query_owner(&ctx.growth)
        }),
    }
}

fn group_evidence<D: DatasetView + Sync>(
    members: &[usize],
    rows: &crate::solution::RowBag<D::Id>,
    ctx: &EvalCtx<'_, D>,
) -> Result<crate::evidence_exec::RowEvidence, EvalError> {
    if ctx.evidence_input.is_none()
        && rows.search_evidence().is_virtual()
        && !members
            .iter()
            .any(|&member| rows[member].has_evidence_attachment())
    {
        return Ok(crate::evidence_exec::RowEvidence::default());
    }
    let mut evidence = rows.search_evidence().clone();
    for &member in members {
        evidence = evidence.combine(
            rows[member].evidence(),
            purrdf_core::evidence::EvidenceCombination::Conjunction,
        )?;
    }
    Ok(evidence)
}

/// Stateful scheduling of the existing accumulators. Contextual aggregates update
/// in input-row order, including across groups. A DISTINCT eligibility read and
/// an accepted update are separate VM evaluations; the update's value enters the
/// witness set. SAMPLE retires after its first bound update.
enum ContextualFold {
    Builtin {
        accumulator: Box<dyn crate::agg_fn::AggregateAccumulator>,
        _allocation: crate::WorkspaceAllocation,
    },
    Numeric(Option<NumericFold>, NumericAggregate),
    Custom {
        value: Box<ContextualCustomFold>,
        // The actual box dies before its external control grant.
        allocation: crate::WorkspaceAllocation,
    },
}

struct ContextualCustomFold {
    accumulator: crate::agg_fn::WorkspaceAccumulator,
    aggregate: Arc<dyn crate::agg_fn::CustomAggregate>,
    iri: purrdf_lex::allocation::SharedText,
    scalarvals: AggregateScalarvals,
    survivors: AdmittedVec<Vec<TermValue>>,
    survivor_owners: AdmittedVec<AggregateSurvivorOwners>,
    admitted_work: u64,
}

impl ContextualFold {
    fn builtin<A: crate::agg_fn::AggregateAccumulator>(
        value: A,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        let allocation = workspace.charge(
            u64::try_from(size_of::<A>()).map_err(|_| EvalError::WorkspaceBoundOverflow)?,
        )?;
        let accumulator =
            purrdf_core::small::try_boxed(value).map_err(|_| EvalError::AllocationFailed {
                construct: "contextual aggregate control",
            })?;
        Ok(Self::Builtin {
            accumulator,
            _allocation: allocation,
        })
    }

    fn start<D: DatasetView + Sync>(
        agg: &AggregateExpression,
        ctx: &EvalCtx<'_, D>,
        local_trip: &std::cell::Cell<Option<purrdf_core::TrippedGovernor>>,
    ) -> Result<Option<Self>, EvalError> {
        Ok(Some(match agg.function() {
            AggregateFunction::Count => Self::builtin(CountAccumulator::default(), &ctx.growth)?,
            AggregateFunction::Sum => {
                Self::Numeric(Some(NumericFold::Empty), NumericAggregate::Sum)
            }
            AggregateFunction::Avg => {
                Self::Numeric(Some(NumericFold::Empty), NumericAggregate::Avg)
            }
            AggregateFunction::Min => Self::builtin(MinAccumulator::default(), &ctx.growth)?,
            AggregateFunction::Max => Self::builtin(MaxAccumulator::default(), &ctx.growth)?,
            AggregateFunction::Sample => Self::builtin(SampleAccumulator::default(), &ctx.growth)?,
            AggregateFunction::GroupConcat => Self::builtin(
                GroupConcatAccumulator::new_admitted(agg.separator().unwrap_or(" "), &ctx.growth)?,
                &ctx.growth,
            )?,
            AggregateFunction::Custom(iri) => {
                let iri = iri.as_str();
                let custom = ctx
                    .aggregates
                    .resolve(iri)
                    .cloned()
                    .ok_or_else(|| missing_custom_aggregate(iri, &ctx.growth))?;
                let bound = crate::agg_fn::state_bound_contained_admitted(
                    custom.as_ref(),
                    iri,
                    &ctx.growth,
                )?;
                if let Err(tripped) =
                    ctx.charge_amount(purrdf_core::ResourceDimension::ScratchBytes, bound)
                {
                    record_contextual_trip(ctx, local_trip, tripped);
                    return Ok(None);
                }
                let scalarvals = AggregateScalarvals::resolve(agg, &ctx.growth)?;
                let initial = crate::agg_fn::exact_numeric_cost_contained_admitted(
                    custom.as_ref(),
                    iri,
                    &[],
                    &scalarvals,
                    ctx.division,
                    &ctx.growth,
                )?;
                if let Err(tripped) = ctx.charge_exact_numeric(initial) {
                    record_contextual_trip(ctx, local_trip, tripped);
                    return Ok(None);
                }
                let allocation = ctx.growth.charge(
                    u64::try_from(size_of::<ContextualCustomFold>())
                        .map_err(|_| EvalError::WorkspaceBoundOverflow)?,
                )?;
                let iri = ctx.growth.authored_text(iri)?;
                let accumulator = crate::agg_fn::init_contained_admitted(
                    custom.as_ref(),
                    &iri,
                    &scalarvals,
                    ctx.division,
                    &ctx.growth,
                )?;
                let value = purrdf_core::small::try_boxed(ContextualCustomFold {
                    accumulator,
                    aggregate: custom,
                    iri,
                    scalarvals,
                    survivors: AdmittedVec::new(&ctx.growth),
                    survivor_owners: AdmittedVec::new(&ctx.growth),
                    admitted_work: initial.work(),
                })
                .map_err(|_| EvalError::AllocationFailed {
                    construct: "contextual custom aggregate control",
                })?;
                Self::Custom { value, allocation }
            }
            AggregateFunction::Fold => Self::builtin(
                crate::cdt_agg::FoldAccumulator::for_arguments_admitted(
                    agg.args().len(),
                    &ctx.growth,
                ),
                &ctx.growth,
            )?,
        }))
    }

    fn step<D: DatasetView + Sync>(
        &mut self,
        values: AggregateSurvivors,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<Option<purrdf_core::TrippedGovernor>, EvalError> {
        match self {
            Self::Builtin { accumulator, .. } => accumulator
                .step_admitted(&values, &ctx.growth)
                .map(|()| None),
            Self::Custom { value: custom, .. } => {
                // Price the complete fold before its arithmetic; argument
                // expressions have already run in contextual row order.
                custom.survivors.reserve_next()?;
                custom.survivor_owners.reserve_next()?;
                let (values, owners) = values.into_parts();
                custom.survivors.push_reserved(values);
                custom.survivor_owners.push_reserved(owners);
                // Preserve update order and early host errors. A complete-only
                // declaration requires accepted-prefix preflight before each
                // step; charge only growth in its conservative work bound.
                let cost = crate::agg_fn::exact_numeric_cost_contained_admitted(
                    custom.aggregate.as_ref(),
                    &custom.iri,
                    &custom.survivors,
                    &custom.scalarvals,
                    ctx.division,
                    &ctx.growth,
                )?;
                let growth = purrdf_xsd::exact::Cost::new(
                    cost.work().saturating_sub(custom.admitted_work),
                    cost.bytes(),
                );
                if let Err(tripped) = ctx.charge_exact_numeric(growth) {
                    return Ok(Some(tripped));
                }
                custom.admitted_work = custom.admitted_work.max(cost.work());
                crate::agg_fn::step_contained_admitted(
                    &mut custom.accumulator,
                    &custom.iri,
                    custom.survivors.last().expect("accepted tuple"),
                    &ctx.growth,
                )?;
                Ok(None)
            }
            Self::Numeric(fold, _) => {
                if let (Some(value), Some(state)) = (values.first(), fold.as_mut()) {
                    let accepted = match parse_numeric_fold_value(value, &ctx.growth)? {
                        Some(value) => state.step_parsed(value, &ctx.growth)?,
                        None => false,
                    };
                    if !accepted {
                        *fold = None;
                    }
                }
                Ok(None)
            }
        }
    }

    fn finish(
        self,
        division: DivisionPolicy,
        absorb: &mut dyn FnMut(purrdf_xsd::ErrorCode),
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<crate::WorkspaceTerm>, EvalError> {
        match self {
            Self::Builtin {
                accumulator,
                _allocation: allocation,
            } => {
                let result = accumulator.finish_admitted(workspace);
                drop(allocation);
                result
            }
            Self::Custom { value, allocation } => {
                // The consuming native body has destroyed the original box
                // before its outside control admission is released here.
                let result = value.finish(absorb, workspace);
                drop(allocation);
                result
            }
            Self::Numeric(fold, aggregate) => match fold {
                None => Ok(None),
                Some(fold) => match aggregate {
                    NumericAggregate::Sum => fold.finish_sum_admitted(workspace),
                    NumericAggregate::Avg => fold.finish_avg_admitted(division, absorb, workspace),
                },
            },
        }
    }
}

impl ContextualCustomFold {
    fn finish(
        self: Box<Self>,
        absorb: &mut dyn FnMut(purrdf_xsd::ErrorCode),
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<crate::WorkspaceTerm>, EvalError> {
        let Self {
            accumulator, iri, ..
        } = *self;
        crate::agg_fn::finish_contained_admitted(accumulator, &iri, absorb, workspace)
    }
}

struct ContextualLane<I: ViewTermId> {
    fold: ContextualFold,
    numeric_cost: ContextualNumericCost,
    seen: Option<crate::AdmittedMap<RetainedRow<I>, ()>>,
    retired: bool,
}

#[derive(Default)]
struct ContextualNumericCost {
    sum: purrdf_xsd::exact::cost::SumChain,
    comparison: Option<purrdf_xsd::exact::cost::Shape>,
    count: u64,
}

impl ContextualNumericCost {
    fn step(
        &mut self,
        function: &AggregateFunction,
        values: &[TermValue],
    ) -> purrdf_xsd::exact::Cost {
        use purrdf_xsd::exact::Cost;
        self.count = self.count.saturating_add(1);
        let Some(shape) = values.first().and_then(crate::expr::literal_shape) else {
            return Cost::ZERO;
        };
        match function {
            AggregateFunction::Sum | AggregateFunction::Avg => self.sum.push(shape),
            AggregateFunction::Min | AggregateFunction::Max => {
                let previous = self.comparison;
                self.comparison = Some(previous.map_or(shape, |old| old.comparison_bound(shape)));
                previous.map_or(Cost::ZERO, |old| {
                    if old.is_bounded() && shape.is_bounded() {
                        Cost::ZERO
                    } else {
                        old.cmp_cost(shape)
                    }
                })
            }
            _ => Cost::ZERO,
        }
    }

    fn finish(
        &self,
        function: &AggregateFunction,
        division: DivisionPolicy,
    ) -> purrdf_xsd::exact::Cost {
        self.sum
            .finish()
            .1
            .map_or(purrdf_xsd::exact::Cost::ZERO, |total| {
                aggregate_numeric_tail_cost::<true>(function, total, self.count, division)
            })
    }
}

fn record_contextual_trip<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    local: &std::cell::Cell<Option<purrdf_core::TrippedGovernor>>,
    trip: purrdf_core::TrippedGovernor,
) {
    ctx.record_barrier(trip);
    if local.get().is_none() {
        local.set(Some(trip));
    }
}

// Each lane finishes its current input row before the original producer advances.
#[derive(Clone, Copy)]
enum ContextualArgumentPhase {
    Probe,
    Update,
}

pub(crate) struct ContextualLaneSequence<'e, I: ViewTermId> {
    lane: ContextualLane<I>,
    links: AdmittedVec<crate::vm::Linked<'e, I>>,
    row: Option<RetainedRow<I>>,
    schema: crate::solution::SharedSchema,
    active: Option<crate::vm::RowExpressionFrame<'e, I>>,
    tuple: Option<RetainedRow<I>>,
    argument: usize,
    phase: ContextualArgumentPhase,
}

crate::vm::row_continuation!(ContextualLaneSequence, schema);

impl<'e, I: ViewTermId> crate::vm::RowContinuation<'e, I> for ContextualRowSequence<'e, I> {
    fn row_frame<'s>(&'s self) -> &'s crate::vm::RowExpressionFrame<'e, I>
    where
        'e: 's,
    {
        crate::vm::RowContinuation::row_frame(
            self.active.as_ref().expect("suspended contextual lane"),
        )
    }
    fn row_frame_mut<'s>(&'s mut self) -> &'s mut crate::vm::RowExpressionFrame<'e, I>
    where
        'e: 's,
    {
        crate::vm::RowContinuation::row_frame_mut(
            self.active.as_mut().expect("suspended contextual lane"),
        )
    }
    fn schema(&self) -> &VarSchema {
        &self.schema
    }
}

impl<'e, I: ViewTermId> crate::vm::RowContinuation<'e, I> for ContextualGroupSequence<'e, I> {
    fn row_frame<'s>(&'s self) -> &'s crate::vm::RowExpressionFrame<'e, I>
    where
        'e: 's,
    {
        crate::vm::RowContinuation::row_frame(
            self.active.as_ref().expect("suspended contextual row"),
        )
    }
    fn row_frame_mut<'s>(&'s mut self) -> &'s mut crate::vm::RowExpressionFrame<'e, I>
    where
        'e: 's,
    {
        crate::vm::RowContinuation::row_frame_mut(
            self.active.as_mut().expect("suspended contextual row"),
        )
    }
    fn schema(&self) -> &VarSchema {
        crate::vm::RowContinuation::schema(self.active.as_ref().expect("suspended contextual row"))
    }
}

pub(crate) struct CompletedContextualLane<'e, I: ViewTermId> {
    lane: ContextualLane<I>,
    pub(crate) links: AdmittedVec<crate::vm::Linked<'e, I>>,
    pub(crate) row: RetainedRow<I>,
    pub(crate) tripped: Option<purrdf_core::TrippedGovernor>,
}

#[expect(
    clippy::large_enum_variant,
    reason = "the graph driver admits the lane continuation"
)]
pub(crate) enum ContextualLaneStep<'e, 'd, I: ViewTermId> {
    Complete(CompletedContextualLane<'e, I>),
    Suspend(ContextualLaneSequence<'e, I>, crate::vm::Suspend<'d>),
}

impl<'e, I: ViewTermId> ContextualLaneSequence<'e, I> {
    /// Lane invocation and initial accumulator construction remain at first
    /// group discovery in contextual_lanes, before entering this row update.
    fn begin(
        lane: ContextualLane<I>,
        links: AdmittedVec<crate::vm::Linked<'e, I>>,
        row: RetainedRow<I>,
        schema: crate::solution::SharedSchema,
    ) -> Self {
        let phase = if lane.seen.is_some() {
            ContextualArgumentPhase::Probe
        } else {
            ContextualArgumentPhase::Update
        };
        Self {
            lane,
            links,
            row: Some(row),
            schema,
            active: None,
            tuple: None,
            argument: 0,
            phase,
        }
    }
    pub(crate) fn argument_index(&self) -> usize {
        self.argument
    }
    fn complete<'d>(
        mut self,
        tripped: Option<purrdf_core::TrippedGovernor>,
    ) -> ContextualLaneStep<'e, 'd, I> {
        ContextualLaneStep::Complete(CompletedContextualLane {
            lane: self.lane,
            links: self.links,
            row: self.row.take().expect("completed contextual source row"),
            tripped,
        })
    }
    pub(crate) fn step<'d, D: DatasetView<Id = I> + Sync>(
        mut self,
        aggregate: &AggregateExpression,
        visible: Option<&[usize]>,
        ctx: &mut EvalCtx<'d, D>,
    ) -> Result<ContextualLaneStep<'e, 'd, I>, EvalError> {
        if self.lane.retired {
            return Ok(self.complete(None));
        }
        loop {
            if self.tuple.is_none() {
                self.argument = 0;
                self.tuple = Some(if aggregate.args().is_empty() {
                    let row = self.row.as_ref().expect("contextual source row");
                    RetainedRow::try_build(
                        visible.map_or(row.len(), <[usize]>::len),
                        &ctx.growth,
                        |identity| {
                            if let Some(keep) = visible {
                                for (slot, &column) in identity.iter_mut().zip(keep) {
                                    *slot = row[column];
                                }
                            } else {
                                identity.copy_from_slice(row);
                            }
                            Ok(())
                        },
                    )?
                } else {
                    RetainedRow::try_build(aggregate.args().len(), &ctx.growth, |terms| {
                        terms.fill(None);
                        Ok(())
                    })?
                });
            }
            while self.argument < aggregate.args().len() {
                let mut frame = match self.active.take() {
                    Some(frame) => frame,
                    None => crate::vm::RowExpressionFrame::begin(
                        crate::vm::take_slot(&mut self.links, self.argument)?,
                        self.row.take().expect("contextual source row"),
                        ctx,
                    )?,
                };
                match frame.poll(ctx)? {
                    crate::vm::VmStep::Suspend(request) => {
                        self.active = Some(frame);
                        return Ok(ContextualLaneStep::Suspend(self, request));
                    }
                    crate::vm::VmStep::Value(value) => {
                        let (linked, row, term, _evidence) = frame.finish_term(value)?;
                        crate::vm::restore_slot(&mut self.links, self.argument, linked);
                        self.row = Some(row);
                        self.tuple
                            .as_mut()
                            .expect("contextual tuple")
                            .set_unpublished_cell_unique(self.argument, term)?;
                        self.argument += 1;
                    }
                }
            }
            let terms = self.tuple.take().expect("completed contextual tuple");
            if matches!(self.phase, ContextualArgumentPhase::Probe) {
                if self
                    .lane
                    .seen
                    .as_ref()
                    .expect("DISTINCT probe witness")
                    .get(&terms)
                    .is_some()
                {
                    return Ok(self.complete(None));
                }
                // Eligibility and update are intentionally different evaluations.
                // No probe value is reused; RAND/BNODE/host calls run again here.
                self.phase = ContextualArgumentPhase::Update;
                continue;
            }
            if !aggregate.args().is_empty()
                && terms.iter().any(Option::is_none)
                && !matches!(aggregate.function(), AggregateFunction::Fold)
            {
                return Ok(self.complete(None));
            }
            let mut checkpoint = crate::row_checkpoint::RowCheckpoint::sequential(
                ctx,
                ChargePoint::AggregateAccumulation,
            );
            if let Err(tripped) = checkpoint.pass(ctx) {
                ctx.record_barrier(tripped);
                return Ok(self.complete(Some(tripped)));
            }
            let mut values = AggregateSurvivors::new(&ctx.growth);
            if !aggregate.args().is_empty() {
                for term in terms.iter().filter_map(|term| *term) {
                    values.reserve_next()?;
                    values.push(ctx.scratch.try_owned_value_of(
                        ctx.dataset,
                        term,
                        &ctx.growth,
                        |error| ctx.workspace.source_error(error),
                    )?)?;
                }
            }
            let bytes = values
                .iter()
                .map(crate::scratch::value_bytes)
                .fold(0u64, u64::saturating_add);
            if let Err(tripped) =
                ctx.charge_amount(purrdf_core::ResourceDimension::ScratchBytes, bytes)
            {
                ctx.record_barrier(tripped);
                return Ok(self.complete(Some(tripped)));
            }
            if let Err(tripped) =
                ctx.charge_exact_numeric(self.lane.numeric_cost.step(aggregate.function(), &values))
            {
                ctx.record_barrier(tripped);
                return Ok(self.complete(Some(tripped)));
            }
            if let Some(tripped) = self.lane.fold.step(values, ctx)? {
                ctx.record_barrier(tripped);
                return Ok(self.complete(Some(tripped)));
            }
            if let Some(seen) = &mut self.lane.seen {
                let _ = seen.insert_admitted(terms, (), &ctx.growth)?;
            }
            self.lane.retired = matches!(aggregate.function(), AggregateFunction::Sample);
            return Ok(self.complete(None));
        }
    }
}

/// All aggregate lanes for one original contextual input row. The enclosing
/// group owner temporarily lends the selected group's lanes and the shared
/// links by move, not by references into its own mutable fields.
pub(crate) struct ContextualRowSequence<'e, I: ViewTermId> {
    lanes: AdmittedVec<ContextualLane<I>>,
    links: AdmittedVec<AdmittedVec<crate::vm::Linked<'e, I>>>,
    row: Option<RetainedRow<I>>,
    schema: crate::solution::SharedSchema,
    active: Option<ContextualLaneSequence<'e, I>>,
    aggregate: usize,
}

pub(crate) struct CompletedContextualRow<'e, I: ViewTermId> {
    lanes: AdmittedVec<ContextualLane<I>>,
    links: AdmittedVec<AdmittedVec<crate::vm::Linked<'e, I>>>,
    row: RetainedRow<I>,
    tripped: Option<purrdf_core::TrippedGovernor>,
}

#[expect(
    clippy::large_enum_variant,
    reason = "the driver admits the contextual row owner"
)]
pub(crate) enum ContextualRowStep<'e, 'd, I: ViewTermId> {
    Complete(CompletedContextualRow<'e, I>),
    Suspend(ContextualRowSequence<'e, I>, crate::vm::Suspend<'d>),
}

impl<'e, I: ViewTermId> ContextualRowSequence<'e, I> {
    /// Call after the ORIGINAL grouping/key-evidence update. In particular the
    /// producer sets current_row=0 before key creation and contextual_lanes.
    fn begin(
        lanes: AdmittedVec<ContextualLane<I>>,
        links: AdmittedVec<AdmittedVec<crate::vm::Linked<'e, I>>>,
        row: RetainedRow<I>,
        schema: crate::solution::SharedSchema,
    ) -> Self {
        Self {
            lanes,
            links,
            row: Some(row),
            schema,
            active: None,
            aggregate: 0,
        }
    }
    pub(crate) fn aggregate_index(&self) -> usize {
        self.aggregate
    }
    pub(crate) fn argument_index(&self) -> usize {
        self.active
            .as_ref()
            .expect("contextual row argument")
            .argument_index()
    }
    fn complete<'d>(
        mut self,
        tripped: Option<purrdf_core::TrippedGovernor>,
    ) -> ContextualRowStep<'e, 'd, I> {
        ContextualRowStep::Complete(CompletedContextualRow {
            lanes: self.lanes,
            links: self.links,
            row: self.row.take().expect("completed contextual row"),
            tripped,
        })
    }
    pub(crate) fn step<'d, D: DatasetView<Id = I> + Sync>(
        mut self,
        aggregates: &[(Variable, AggregateExpression)],
        visible: Option<&[usize]>,
        ctx: &mut EvalCtx<'d, D>,
    ) -> Result<ContextualRowStep<'e, 'd, I>, EvalError> {
        while self.aggregate < aggregates.len() {
            let sequence = match self.active.take() {
                Some(sequence) => sequence,
                None => ContextualLaneSequence::begin(
                    crate::vm::take_slot(&mut self.lanes, self.aggregate)?,
                    crate::vm::take_slot(&mut self.links, self.aggregate)?,
                    self.row.take().expect("contextual row"),
                    self.schema.clone(),
                ),
            };
            match sequence.step(&aggregates[self.aggregate].1, visible, ctx)? {
                ContextualLaneStep::Suspend(sequence, request) => {
                    self.active = Some(sequence);
                    return Ok(ContextualRowStep::Suspend(self, request));
                }
                ContextualLaneStep::Complete(done) => {
                    crate::vm::restore_slot(&mut self.lanes, self.aggregate, done.lane);
                    crate::vm::restore_slot(&mut self.links, self.aggregate, done.links);
                    self.row = Some(done.row);
                    if done.tripped.is_some() {
                        return Ok(self.complete(done.tripped));
                    }
                    self.aggregate += 1;
                }
            }
        }
        Ok(self.complete(None))
    }
}
type ContextualGroups<I> = AdmittedVec<(RetainedRow<I>, AdmittedVec<ContextualLane<I>>)>;

pub(crate) struct ContextualGroupSequence<'e, I: ViewTermId> {
    in_schema: crate::solution::SharedSchema,
    out_schema: crate::solution::SharedSchema,
    key_cols: AdmittedVec<Option<usize>>,
    visible: Option<AdmittedVec<usize>>,
    visible_ready: bool,
    links: AdmittedVec<AdmittedVec<crate::vm::Linked<'e, I>>>,
    group_index: crate::AdmittedMap<RetainedRow<I>, usize>,
    states: ContextualGroups<I>,
    bucket_ordinals: Option<AdmittedVec<usize>>,
    input_ordinal: usize,
    local_trip: std::cell::Cell<Option<purrdf_core::TrippedGovernor>>,
    block: Option<crate::solution::RowBagIntoIter<I>>,
    block_schema: Option<crate::solution::SharedSchema>,
    active: Option<ContextualRowSequence<'e, I>>,
    active_group: Option<usize>,
    var_count: usize,
    no_variables: bool,
}

// Use the existing ResidentPending home for panic/error restoration. The
// source integrator may share/rename this small cursor owner with the driver's
// DeliveryReturn owner; do not move admission before enter_node to avoid it.
struct ContextualNodeCursor(Option<crate::eval::NodeCursors>);
impl<D: DatasetView + Sync> crate::eval::ResidentAbort<D> for ContextualNodeCursor {
    fn abort(&mut self, ctx: &mut EvalCtx<'_, D>) {
        if let Some(restore) = self.0.take() {
            ctx.leave_node(restore);
        }
    }
}

pub(crate) enum ContextualOffer {
    Stopped,
    // The DeliveryReturn frame, not this movable sequence, owns restoration
    // throughout expression/EXISTS/UDF suspension and on failure/unwind.
    Entered(crate::eval::NodeCursors),
}

pub(crate) enum ContextualGroupStep<'e, 'd, I: ViewTermId> {
    BlockComplete(ContextualGroupSequence<'e, I>, std::ops::ControlFlow<()>),
    Suspend(ContextualGroupSequence<'e, I>, crate::vm::Suspend<'d>),
}

impl<'e, I: ViewTermId> ContextualGroupSequence<'e, I> {
    pub(crate) fn output_schema(&self) -> crate::solution::SharedSchema {
        self.out_schema.clone()
    }
    pub(crate) fn begin<D: DatasetView<Id = I> + Sync, M: GroupDomain>(
        node: &GraphPattern,
        variables: &[Variable],
        aggregates: &[(Variable, AggregateExpression)],
        owner: &GroupLink<'e>,
        out_schema: crate::solution::SharedSchema,
        domain: M,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<Self, EvalError> {
        let GraphPattern::Group { inner, .. } = node else {
            return Err(EvalError::internal(
                "contextual GROUP continuation lost its graph child",
            ));
        };
        ctx.note_cursor_buffer(crate::eval::CursorBufferReason::AggregateState);
        let in_schema = crate::eval::syntactic_schema_admitted(inner, &ctx.growth)?;
        let var_count = out_schema
            .len()
            .checked_sub(aggregates.len())
            .ok_or_else(|| {
                EvalError::internal("contextual GROUP output schema lost its aggregate columns")
            })?;
        let mut key_cols = AdmittedVec::with_capacity(var_count, &ctx.growth)?;
        for name in &out_schema.vars()[..var_count] {
            key_cols.push(in_schema.index_of(name))?;
        }
        let links = link_group_expressions_with_owner(node, aggregates, owner, &in_schema, ctx)?;
        let bucketed = ctx.bucketed_group == Some(std::ptr::from_ref(node) as usize);
        let visible = if bucketed {
            None
        } else {
            domain.visible(&in_schema, &ctx.growth)?
        };
        Ok(Self {
            visible,
            visible_ready: !bucketed,
            in_schema,
            out_schema,
            key_cols,
            links,
            group_index: crate::AdmittedMap::default(),
            states: AdmittedVec::new(&ctx.growth),
            bucket_ordinals: None,
            input_ordinal: 0,
            local_trip: std::cell::Cell::new(None),
            block: None,
            block_schema: None,
            active: None,
            active_group: None,
            var_count,
            no_variables: variables.is_empty(),
        })
    }

    /// Only the original bucketed route calls this AFTER its existing child
    /// Lift absorbs a complete materialized input. Return the SAME input owner
    /// for one offer_block call followed by finish(Complete(input)). Ordinary
    /// contextual input never passes through this materializing entry.
    pub(crate) fn prepare_bucket<D: DatasetView<Id = I> + Sync, M: GroupDomain>(
        &mut self,
        input: SolutionSeq<I>,
        lift: Lift<'_>,
        domain: M,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<SolutionSeq<I>, EvalError> {
        let groups = crate::shapes::bucket::partition(&input, &self.key_cols, &ctx.growth)?;
        let mut ordinals = AdmittedVec::with_capacity(input.rows.len(), &ctx.growth)?;
        for _ in &input.rows {
            ordinals.push(0usize)?;
        }
        for (ordinal, _, members) in groups {
            for member in members {
                ordinals.as_mut_slice()[member] = ordinal;
            }
        }
        let count =
            u64::try_from(input.rows.len()).map_err(|_| EvalError::WorkspaceBoundOverflow)?;
        ctx.shape_state.work.add(count, count)?;
        self.bucket_ordinals = Some(ordinals);
        drop(lift);
        // Original bucketed execution computes domain visibility only after
        // child evaluation, partitioning and the shape-work observation.
        self.visible = domain.visible(&self.in_schema, &ctx.growth)?;
        self.visible_ready = true;
        Ok(input)
    }

    /// Invoke at the original callback boundary, never on a complete future
    /// input. The caller parks the returned cursor in DeliveryReturn BEFORE
    /// calling step, and leaves it on BlockComplete/error/unwind, exactly once.
    pub(crate) fn offer_block<D: DatasetView<Id = I> + Sync>(
        &mut self,
        node: &GraphPattern,
        input: &SolutionSeq<I>,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<ContextualOffer, EvalError> {
        if self.block.is_some() || self.active.is_some() {
            return Err(EvalError::internal(
                "contextual GROUP received overlapping input blocks",
            ));
        }
        if !self.visible_ready {
            return Err(EvalError::internal(
                "bucketed contextual GROUP lost its materialized preparation",
            ));
        }
        if ctx.expression_barrier.observed().is_some() || ctx.stop_check().is_some() {
            return Ok(ContextualOffer::Stopped);
        }
        let restore = ctx.enter_node(node);
        // Arm before clone/reorder: allocation admission can invoke arbitrary
        // WorkspaceReservation code. Both Err and panic restore the node while
        // attribution of those admissions remains at the GROUP node.
        let mut pending = crate::eval::ResidentPending {
            child: Some(ContextualNodeCursor(Some(restore))),
            ctx,
        };
        let input = input
            .clone()
            .reorder_like_admitted(&self.in_schema, &pending.ctx.growth)?;
        self.block_schema = Some(input.schema);
        self.block = Some(input.rows.into_iter());
        let restore = pending
            .child
            .take()
            .expect("armed contextual cursor")
            .0
            .take()
            .expect("contextual cursor handoff");
        Ok(ContextualOffer::Entered(restore))
    }

    pub(crate) fn aggregate_index(&self) -> usize {
        self.active
            .as_ref()
            .expect("suspended contextual GROUP row")
            .aggregate_index()
    }
    pub(crate) fn expression_index(&self) -> usize {
        self.active
            .as_ref()
            .expect("suspended contextual GROUP row")
            .argument_index()
    }

    pub(crate) fn step<'d, D: DatasetView<Id = I> + Sync>(
        mut self,
        aggregates: &[(Variable, AggregateExpression)],
        ctx: &mut EvalCtx<'d, D>,
    ) -> Result<ContextualGroupStep<'e, 'd, I>, EvalError> {
        loop {
            let sequence = match self.active.take() {
                Some(sequence) => sequence,
                None => {
                    let row = self
                        .block
                        .as_mut()
                        .ok_or_else(|| {
                            EvalError::internal("contextual GROUP has no offered block")
                        })?
                        .next();
                    let Some(row) = row else {
                        self.block = None;
                        self.block_schema = None;
                        return Ok(ContextualGroupStep::BlockComplete(
                            self,
                            std::ops::ControlFlow::Continue(()),
                        ));
                    };
                    // Preserve the contextual query's labelled BNODE identity
                    // before first-key discovery or custom lane construction.
                    ctx.current_row = 0;
                    let key = RetainedRow::try_build(self.var_count, &ctx.growth, |key| {
                        for (slot, column) in key.iter_mut().zip(self.key_cols.iter()) {
                            *slot = column.and_then(|column| row[column]);
                        }
                        Ok(())
                    })?;
                    let physical = self
                        .bucket_ordinals
                        .as_ref()
                        .map(|ordinals| {
                            ordinals.get(self.input_ordinal).copied().ok_or_else(|| {
                                EvalError::internal("contextual bucket input ordinal missing")
                            })
                        })
                        .transpose()?;
                    self.input_ordinal = self
                        .input_ordinal
                        .checked_add(1)
                        .ok_or(EvalError::WorkspaceBoundOverflow)?;
                    let ordinal = if let Some(ordinal) =
                        physical.filter(|&ordinal| ordinal < self.states.len())
                    {
                        ordinal
                    } else if physical.is_none()
                        && let Some(&ordinal) = self.group_index.get(&key)
                    {
                        ordinal
                    } else {
                        let ordinal = self.states.len();
                        let Some(lanes) = contextual_lanes(aggregates, ctx, &self.local_trip)?
                        else {
                            self.block = None;
                            self.block_schema = None;
                            return Ok(ContextualGroupStep::BlockComplete(
                                self,
                                std::ops::ControlFlow::Break(()),
                            ));
                        };
                        if physical.is_none() {
                            let _ = self.group_index.insert_admitted(
                                key.clone_admitted(&ctx.growth)?,
                                ordinal,
                                &ctx.growth,
                            )?;
                        }
                        self.states
                            .push((key.with_evidence_from(&row, &ctx.growth)?, lanes))?;
                        ordinal
                    };
                    let (key, lanes) = &mut self.states.as_mut_slice()[ordinal];
                    key.combine_evidence(
                        row.evidence(),
                        purrdf_core::evidence::EvidenceCombination::Conjunction,
                        &ctx.growth,
                    )?;
                    let lanes = std::mem::replace(lanes, AdmittedVec::new(&ctx.growth));
                    let links = std::mem::replace(&mut self.links, AdmittedVec::new(&ctx.growth));
                    self.active_group = Some(ordinal);
                    ContextualRowSequence::begin(
                        lanes,
                        links,
                        row,
                        self.block_schema
                            .as_ref()
                            .expect("offered contextual block schema")
                            .clone(),
                    )
                }
            };
            match sequence.step(aggregates, self.visible.as_deref(), ctx)? {
                ContextualRowStep::Suspend(sequence, request) => {
                    self.active = Some(sequence);
                    return Ok(ContextualGroupStep::Suspend(self, request));
                }
                ContextualRowStep::Complete(done) => {
                    drop(done.row);
                    let ordinal = self.active_group.take().expect("active contextual group");
                    self.states.as_mut_slice()[ordinal].1 = done.lanes;
                    self.links = done.links;
                    if let Some(tripped) = done.tripped {
                        record_contextual_trip(ctx, &self.local_trip, tripped);
                        self.block = None;
                        self.block_schema = None;
                        return Ok(ContextualGroupStep::BlockComplete(
                            self,
                            std::ops::ControlFlow::Break(()),
                        ));
                    }
                }
            }
        }
    }

    pub(crate) fn finish<D: DatasetView<Id = I> + Sync>(
        self,
        node: &GraphPattern,
        aggregates: &[(Variable, AggregateExpression)],
        evaluated: Evaluated<I>,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<Evaluated<I>, EvalError> {
        if self.block.is_some() || self.active.is_some() {
            return Err(EvalError::internal(
                "contextual GROUP finished before delivery acknowledgement",
            ));
        }
        finish_contextual_groups(self, node, aggregates, evaluated, ctx)
    }
}

fn finish_contextual_groups<D: DatasetView + Sync>(
    sequence: ContextualGroupSequence<'_, D::Id>,
    node: &GraphPattern,
    aggregates: &[(Variable, AggregateExpression)],
    evaluated: Evaluated<D::Id>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    let no_variables = sequence.no_variables;
    let out_schema = sequence.out_schema;
    let mut states = sequence.states;
    let local_trip = sequence.local_trip;
    let var_count = sequence.var_count;
    let mut lift = Lift::at_admitted(node, &ctx.growth)?;
    let Some(input) = lift.absorb(0, evaluated) else {
        return Ok(lift.finish(SolutionSeq::empty(out_schema)));
    };
    if let Some(tripped) = local_trip
        .get()
        .or_else(|| ctx.expression_barrier.observed())
    {
        return Ok(Evaluated::Truncated(Truncation::barred_at(
            node, tripped, out_schema,
        )));
    }
    if states.is_empty() && no_variables && !aggregates.is_empty() {
        let Some(lanes) = contextual_lanes(aggregates, ctx, &local_trip)? else {
            return Ok(Evaluated::Truncated(Truncation::barred_at(
                node,
                local_trip
                    .get()
                    .expect("refused accumulator admission records its barrier"),
                out_schema,
            )));
        };
        states.push((RetainedRow::try_build(0, &ctx.growth, |_| Ok(()))?, lanes))?;
    }
    let mut rows = RowsBuilder::new(&ctx.growth);
    for (key, lanes) in states {
        let row = RetainedRow::try_build(out_schema.len(), &ctx.growth.clone(), |row| {
            if local_trip.get().is_some() {
                return Ok(());
            }
            row[..var_count].copy_from_slice(&key);
            for (column, lane) in lanes.into_iter().enumerate() {
                if let Err(tripped) = ctx.charge_exact_numeric(
                    lane.numeric_cost
                        .finish(aggregates[column].1.function(), ctx.division),
                ) {
                    record_contextual_trip(ctx, &local_trip, tripped);
                    return Ok(());
                }
                row[var_count + column] = lane
                    .fold
                    .finish(
                        ctx.division,
                        &mut |code| {
                            ctx.record_expression_error(Some(code));
                        },
                        &ctx.growth.clone(),
                    )?
                    .map(|value| ctx.intern_workspace_term(value))
                    .transpose()?
                    .flatten();
            }
            Ok(())
        })?;
        rows.push_row(row.with_evidence(
            aggregate_evidence(
                &key.evidence().combine(
                    input.rows.search_evidence(),
                    purrdf_core::evidence::EvidenceCombination::Conjunction,
                )?,
                aggregates,
                ctx,
            )?,
            &ctx.growth,
        )?)?;
    }
    if let Some(tripped) = local_trip.get() {
        return Ok(Evaluated::Truncated(Truncation::barred_at(
            node, tripped, out_schema,
        )));
    }
    let mut rows = rows.finish()?;
    rows.retain_search_evidence(input.rows.search_evidence().clone());
    Ok(lift.finish(SolutionSeq {
        schema: out_schema,
        rows,
    }))
}

fn contextual_lanes<D: DatasetView + Sync>(
    aggregates: &[(Variable, AggregateExpression)],
    ctx: &EvalCtx<'_, D>,
    local_trip: &std::cell::Cell<Option<purrdf_core::TrippedGovernor>>,
) -> Result<Option<AdmittedVec<ContextualLane<D::Id>>>, EvalError> {
    let mut lanes = AdmittedVec::with_capacity(aggregates.len(), &ctx.growth)?;
    for (_, agg) in aggregates {
        if let Err(tripped) = ctx.charge(ChargePoint::AggregateInvocation) {
            record_contextual_trip(ctx, local_trip, tripped);
            return Ok(None);
        }
        let Some(fold) = ContextualFold::start(agg, ctx, local_trip)? else {
            return Ok(None);
        };
        lanes.push(ContextualLane {
            fold,
            numeric_cost: ContextualNumericCost::default(),
            seen: (agg.distinct
                && !matches!(
                    agg.function(),
                    AggregateFunction::Min | AggregateFunction::Max | AggregateFunction::Sample
                ))
            .then(crate::AdmittedMap::default),
            retired: false,
        })?;
    }
    Ok(Some(lanes))
}

/// Compute one aggregate over a group's rows, its expressions evaluated through `links`
/// ([`link_group_expressions_with_owner`]'s entry for it), in two phases: phase 1 evaluates
/// every surviving row's argument(s) and materializes them into a per-group
/// buffer (`survivors`, already `DISTINCT`-resolved and in row order); phase 2
/// folds that buffer through an accumulator, sequentially or in parallel
/// chunks. This is NOT streaming — the whole group's resolved values are held
/// at once before folding starts — which is what lets phase 2 chunk the fold
/// without touching [`EvalCtx`]/the governor at all (every charge already
/// happened in phase 1) and is why phase 2 is safe to parallelize regardless
/// of volatility (see phase 2's own comment below). A
/// built-in accumulator (this module: [`CountAccumulator`], [`MinAccumulator`],
/// [`MaxAccumulator`], [`SampleAccumulator`], [`GroupConcatAccumulator`]) and a registered
/// [`crate::agg_fn::CustomAggregate`] both instantiate the exact SAME
/// [`crate::agg_fn::AggregateAccumulator`] trait — `init`/`step`/`combine`/
/// `finish` — the one fold algebra this crate has; only the DISPATCH differs
/// (static, generic-monomorphized for a built-in via [`fold_builtin`]; dynamic,
/// through a boxed trait object, for a host-registered one via
/// `eval_custom_aggregate`, which needs it because the concrete type is not
/// known until the registry resolves an IRI at run time). This function is the
/// ONE place that decides which instance a given [`AggregateExpression`] folds
/// through — and, because every kind is dispatched from here, the ONE place
/// that charges [`ChargePoint::AggregateInvocation`] for any of them.
///
/// # Error-row skipping
///
/// A row whose argument expression evaluates to unbound (its evaluation returns
/// `Ok(None)`) never reaches a fold's `step` at all — for the single argument a
/// built-in aggregate other than `COUNT(*)` takes, exactly as for every
/// positional argument a [`AggregateFunction::Custom`] call takes (a `Custom`
/// row needs EVERY position bound, mirroring
/// [`crate::user_fn::eval_native_function`]'s "no per-parameter optionality" for
/// a native scalar function's arguments). An expression that raises an
/// evaluation error still aborts the whole query via `?`, exactly as before this
/// restructuring — only an honestly UNBOUND value is skipped.
///
/// # Governance
///
/// [`ChargePoint::AggregateInvocation`] is charged exactly once here, before any
/// dispatch, so it prices the fold's init/finish overhead uniformly for
/// `COUNT(*)`, every other built-in, and every registered custom aggregate. A
/// refused charge is recorded on [`EvalCtx::expression_barrier`] and answered as
/// unbound — the same doctrine [`crate::user_fn::eval_native_function`]'s
/// invocation charge follows — leaving [`begin_group_child_with_owner`] to notice the barrier and
/// withhold the whole grouped output.
struct AggregateSurvivors {
    values: AdmittedVec<TermValue>,
    // Original term owners outlive all of the values and the values' vector.
    grants: AdmittedVec<crate::WorkspaceAllocation>,
    // Bounded term creation must pre-admit both destination arrays.
    bounded: bool,
}

struct AggregateSurvivorOwners {
    _values: Option<crate::WorkspaceAllocation>,
    _terms: AdmittedVec<crate::WorkspaceAllocation>,
}

impl std::ops::Deref for AggregateSurvivors {
    type Target = [TermValue];
    fn deref(&self) -> &[TermValue] {
        &self.values
    }
}

impl AggregateSurvivors {
    fn into_parts(self) -> (Vec<TermValue>, AggregateSurvivorOwners) {
        let (values, allocation) = self.values.into_parts();
        (
            values,
            AggregateSurvivorOwners {
                _values: allocation,
                _terms: self.grants,
            },
        )
    }
    fn new(workspace: &crate::WorkspaceCapability) -> Self {
        Self {
            values: AdmittedVec::new(workspace),
            grants: AdmittedVec::new(workspace),
            bounded: workspace.is_bounded(),
        }
    }

    fn reserve_next(&mut self) -> Result<(), EvalError> {
        self.values.reserve_next()?;
        if self.bounded {
            self.grants.reserve_next()?;
        }
        Ok(())
    }

    /// Reserve exactly `members` value slots; a no-op once they exist. Only for a
    /// workspace that admits nothing, where no grant slot is reserved either.
    fn reserve_exact(&mut self, members: usize) -> Result<(), EvalError> {
        self.values.reserve_total(members)
    }

    fn push(&mut self, value: crate::WorkspaceTerm) -> Result<(), EvalError> {
        // Callers pre-admit the destinations before cloning the value.
        // A foreign original owner must still survive even in a resident group.
        let retained_owner = value.has_admission();
        if retained_owner {
            self.grants.reserve_next()?;
        }
        let (value, allocation) = value.into_parts();
        // Only real owners need a retained slot; an empty allocation owns nothing.
        self.values.push_reserved(value);
        if retained_owner {
            self.grants.push_reserved(allocation);
        }
        Ok(())
    }
}

/// Borrowed custom-aggregate ABI metadata with its original lexical/term owners.
/// Values and the values' array are destroyed before either grant array.
struct AggregateScalarvals {
    values: AdmittedVec<(String, TermValue)>,
    owners: AdmittedVec<[crate::WorkspaceAllocation; 2]>,
}

impl std::ops::Deref for AggregateScalarvals {
    type Target = [(String, TermValue)];
    fn deref(&self) -> &Self::Target {
        &self.values
    }
}

impl AggregateScalarvals {
    fn resolve(
        aggregate: &AggregateExpression,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        let length = aggregate.scalarvals().len();
        let mut result = Self {
            values: AdmittedVec::with_capacity(length, workspace)?,
            owners: AdmittedVec::with_capacity(length, workspace)?,
        };
        for (name, literal) in aggregate.scalarvals() {
            // Both metadata destinations exist before creating their payload.
            // `string` uses one fallible exact-capacity copy at the shared home.
            let name_owner = workspace.charge(
                u64::try_from(name.len()).map_err(|_| EvalError::WorkspaceBoundOverflow)?,
            )?;
            let name = crate::workspace::string(name, "aggregate scalarval name")?;
            let term = crate::convert::literal_to_workspace_value(literal, workspace)?;
            let (value, term_owner) = term.into_parts();
            result.values.push_reserved((name, value));
            result.owners.push_reserved([name_owner, term_owner]);
        }
        Ok(result)
    }
}

/// DISTINCT's identity witnesses borrow the already retained survivor payloads.
/// Hash collisions still compare exact RDF terms through the admitted native walk.
/// No second term copy or independently unowned recursive Hash/Eq is created.
#[derive(Default)]
struct AggregateTupleWitnesses {
    buckets: crate::AdmittedMap<u64, AdmittedVec<usize>>,
}

impl AggregateTupleWitnesses {
    fn keep(
        &mut self,
        tuple: &[TermValue],
        survivors: &[Vec<TermValue>],
        workspace: &crate::WorkspaceCapability,
    ) -> Result<bool, EvalError> {
        use std::hash::Hasher as _;
        let mut hasher = purrdf_hash::fixed::FixedHasher::default();
        hasher.write_usize(tuple.len());
        for value in tuple {
            hasher.write_u64(workspace.term_hash(value)?);
        }
        let hash = hasher.finish();
        if let Some(bucket) = self.buckets.get(&hash) {
            for &ordinal in bucket {
                let previous = &survivors[ordinal];
                let mut equal = previous.len() == tuple.len();
                if equal {
                    for (left, right) in previous.iter().zip(tuple) {
                        if !workspace.terms_equal(left, right)? {
                            equal = false;
                            break;
                        }
                    }
                }
                if equal {
                    return Ok(false);
                }
            }
        }
        let ordinal = survivors.len();
        if let Some(bucket) = self.buckets.get_mut(&hash) {
            bucket.push(ordinal)?;
        } else {
            let mut bucket = AdmittedVec::new(workspace);
            bucket.push(ordinal)?;
            self.buckets.insert_admitted(hash, bucket, workspace)?;
        }
        Ok(true)
    }
}

fn missing_custom_aggregate(iri: &str, workspace: &crate::WorkspaceCapability) -> EvalError {
    crate::NativeDiagnostic::error(
        crate::NativeDiagnosticKind::Function,
        format_args!("no custom aggregate is registered for <{iri}>"),
        workspace,
    )
}

/// A survivor's value for a run with no storage budget: a copy that keeps the failures
/// the admitted route reports (a refused clone, a refused read buffer, a failed read, a
/// foreign id) as typed errors rather than the infallible resident read's panic, without
/// the native admission frame an unbounded workspace has no use for.
pub(crate) fn resident_aggregate_value<D: DatasetView>(
    dataset: &D,
    scratch: &crate::scratch::ScratchInterner,
    term: SolutionTerm<D::Id>,
    source_error: impl Fn(D::ReadError) -> EvalError,
) -> Result<crate::WorkspaceTerm, EvalError> {
    let value = match term {
        SolutionTerm::Computed(id) => {
            scratch
                .computed_value(id)
                .try_clone()
                .map_err(|_| EvalError::AllocationFailed {
                    construct: "native term clone",
                })?
        }
        SolutionTerm::Existing(id) => dataset.term_value_with_storage(
            id,
            |error| match error {
                purrdf_core::TermLookupError::Read(error) => source_error(error),
                purrdf_core::TermLookupError::ForeignId => {
                    EvalError::source_read("foreign dataset term id")
                }
            },
            |_| EvalError::AllocationFailed {
                construct: "resolved term value",
            },
        )?,
    };
    Ok(crate::WorkspaceTerm::resident(value))
}

/// Native row completion admitted only for arguments that cannot suspend.
fn complete_inline_aggregate<D: DatasetView + Sync, M: GroupDomain>(
    agg: &AggregateExpression,
    links: &mut [crate::vm::Linked<'_, D::Id>],
    idxs: &[usize],
    rows: &[RetainedRow<D::Id>],
    schema: &VarSchema,
    domain: M,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    if let Err(tripped) = ctx.charge(ChargePoint::AggregateInvocation) {
        ctx.record_barrier(tripped);
        return Ok(None);
    }

    if let AggregateFunction::Custom(iri) = agg.function() {
        return complete_inline_custom_aggregate(iri.as_str(), agg, links, idxs, rows, schema, ctx);
    }

    // `FOLD` is dispatched away here for the same reason `Custom` is: its PHASE 1
    // is not the one below. Every other built-in skips a row whose argument is
    // unbound; `FOLD` RETAINS it as the SEP-0009 `null` element, takes a second
    // argument in its `cdt:Map` form, and orders its survivors by its own
    // `ORDER BY` before folding any of them. Its phase 2 is nonetheless the
    // ordinary [`fold_builtin`] tail over an ordinary
    // [`crate::agg_fn::AggregateAccumulator`] — one fold algebra, as the rest of
    // this module's dispatch promises. See [`crate::cdt_agg`].
    if matches!(agg.function(), AggregateFunction::Fold) {
        return crate::cdt_agg::complete_inline_fold(agg, links, idxs, rows, schema, ctx);
    }

    if matches!(agg.function(), AggregateFunction::Count) && agg.args().is_empty() {
        return eval_count_star_after_invocation(agg, idxs, rows, schema, domain, ctx);
    }

    // Every built-in aggregate reaching here is `COUNT(?x)`/`SUM`/`AVG`/`MIN`/
    // `MAX`/`SAMPLE`/`GROUP_CONCAT`, every one of them unary — only this one
    // argument expression is ever evaluated. The `COUNT`+empty-`args` case
    // returned above already, and `AggregateExpression::new` forbids empty
    // `args` for anything else, so `agg.args()` is non-empty for every value
    // that reaches here — an invariant enforced by `purrdf_sparql_algebra`'s
    // constructor, not by a type this crate owns, so rather than panic on a
    // state that should be provably unreachable, an empty `args` here folds
    // zero survivors (the SAME answer a genuinely empty group already gives)
    // instead of trusting the invariant with an `unreachable!()`.
    let mut seen: Option<crate::AdmittedMap<SolutionTerm<D::Id>, ()>> =
        agg.distinct.then(crate::AdmittedMap::default);
    let mut survivors = BuiltinInputs::new(agg, ctx);
    if let Some(first_arg) = links[..agg.args().len()].first_mut() {
        // Phase 1: evaluate every row's argument expression against `ctx`, charge
        // `AggregateAccumulation` for each one, apply `DISTINCT`, and charge
        // `ScratchBytes` for each value actually retained into `survivors` (see
        // below) — otherwise unchanged from before within-group chunking existed,
        // so the REST of what this phase spends is a pure function of `idxs`/`ctx`,
        // identical whether or not phase 2 below ends up chunking. See
        // [`ChargePoint::AggregateAccumulation`]'s doc for why that charge
        // precedes the `DISTINCT` check.
        //
        // DISTINCT dedups by `SolutionTerm` equality, which the scratch interner's
        // Existing/Computed promotion rule (see `crate::scratch`'s module docs) makes
        // exactly equivalent to dedup-by-value: two distinct `SolutionTerm`s never
        // denote the same value. Cheaper than hashing the resolved `TermValue` (an
        // owned-string clone for a literal/IRI), and byte-identical to the prior
        // materializing implementation's `seen: DetHashSet<SolutionTerm>` retain.
        //
        // `ScratchBytes`: `ctx.scratch.value_of` below does not mint anything —
        // it reads an already-interned or already-dataset-resident value back out
        // as an OWNED clone (see [`crate::scratch::ScratchInterner::value_of`]),
        // so [`EvalCtx::charge_scratch_growth`]'s automatic per-node charge, which
        // meters only what [`crate::scratch::ScratchInterner::intern`] mints,
        // never sees this buffer. Retaining `O(survivors)` owned `TermValue`
        // clones for the rest of this group's fold is real, otherwise-uncharged
        // memory — proportional to group cardinality and unbounded by any other
        // dimension — so it is charged here explicitly, the same way a custom
        // aggregate's own accumulator state is (see `eval_custom_aggregate`'s
        // matching charge), through the SAME deterministic per-value proxy
        // [`crate::scratch::value_bytes`] the arena's own automatic charge uses.
        // Each value folded passes the row checkpoint (`crate::row_checkpoint`): a
        // latched trip first, then the `aggregate-accumulation` charge and its poll.
        let mut checkpoint = crate::row_checkpoint::RowCheckpoint::sequential(
            ctx,
            ChargePoint::AggregateAccumulation,
        );
        // A resident run reads a lone variable argument straight from the row (an unbound
        // one skips its row there too, as the frame route does) and copies each dataset
        // value without a native admission frame: an unbounded workspace admits and
        // charges nothing, so the value, every governor charge and the typed read and
        // allocation refusals are those of the admitted route.
        let resident = !ctx.growth.is_bounded() && !ctx.may_have_evidence();
        for &i in idxs {
            let term = match resident
                .then(|| first_arg.sole_variable(&rows[i]))
                .flatten()
            {
                Some(term) => {
                    #[cfg(test)]
                    crate::eval::LONE_VARIABLE_READ_COUNT.with(|count| count.set(count.get() + 1));
                    term
                }
                None => first_arg.term(Some(&agg.args()[0]), &rows[i], schema, ctx)?,
            };
            let Some(term) = term else {
                continue;
            };
            if let Err(tripped) = checkpoint.pass(ctx) {
                ctx.record_barrier(tripped);
                return Ok(None);
            }
            if let Some(seen) = seen.as_mut() {
                if seen.get(&term).is_some() {
                    continue;
                }
                let _ = seen.insert_admitted(term, (), &ctx.growth)?;
            }
            if !survivors.retain(term, resident, None, ctx)? {
                return Ok(None);
            }
        }
    }

    finish_builtin_aggregate(agg, &survivors, ctx)
}

fn complete_inline_custom_aggregate<D: DatasetView + Sync>(
    iri: &str,
    agg: &AggregateExpression,
    links: &mut [crate::vm::Linked<'_, D::Id>],
    idxs: &[usize],
    rows: &[RetainedRow<D::Id>],
    schema: &VarSchema,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let custom = ctx
        .aggregates
        .resolve(iri)
        .cloned()
        .ok_or_else(|| missing_custom_aggregate(iri, &ctx.growth))?;

    // The existing governor charge is a declared host-state meter; physical
    // factories and growth are separately admitted at their native lifecycle.
    let state_bound =
        crate::agg_fn::state_bound_contained_admitted(custom.as_ref(), iri, &ctx.growth)?;
    if let Err(tripped) =
        ctx.charge_amount(purrdf_core::ResourceDimension::ScratchBytes, state_bound)
    {
        ctx.record_barrier(tripped);
        return Ok(None);
    }

    let mut seen = agg.distinct.then(AggregateTupleWitnesses::default);
    let capacity = if agg.distinct { 0 } else { idxs.len() };
    // Locals drop in reverse declaration order: all survivor values and their
    // containing array die before the independent original payload grants.
    let mut survivor_owners = AdmittedVec::with_capacity(capacity, &ctx.growth)?;
    let mut survivors = AdmittedVec::<Vec<TermValue>>::with_capacity(capacity, &ctx.growth)?;
    let mut checkpoint =
        crate::row_checkpoint::RowCheckpoint::sequential(ctx, ChargePoint::AggregateAccumulation);
    for &i in idxs {
        let mut tuple = AggregateSurvivors::new(&ctx.growth);
        let mut every_position_bound = true;
        for (argument, expression) in links[..agg.args().len()].iter_mut().zip(agg.args()) {
            let Some(term) = argument.term(Some(expression), &rows[i], schema, ctx)? else {
                every_position_bound = false;
                break;
            };
            tuple.reserve_next()?;
            tuple.push(ctx.scratch.try_owned_value_of(
                ctx.dataset,
                term,
                &ctx.growth,
                |error| ctx.workspace.source_error(error),
            )?)?;
        }
        if !every_position_bound {
            continue;
        }
        // Preserve callback/governor order: every bound tuple is charged before
        // DISTINCT, even when the identity witness then rejects a duplicate.
        if let Err(tripped) = checkpoint.pass(ctx) {
            ctx.record_barrier(tripped);
            return Ok(None);
        }
        if let Some(seen) = &mut seen
            && !seen.keep(&tuple, &survivors, &ctx.growth)?
        {
            continue;
        }
        let tuple_bytes = tuple
            .iter()
            .map(crate::scratch::value_bytes)
            .fold(0u64, u64::saturating_add);
        if let Err(tripped) =
            ctx.charge_amount(purrdf_core::ResourceDimension::ScratchBytes, tuple_bytes)
        {
            ctx.record_barrier(tripped);
            return Ok(None);
        }
        survivors.reserve_next()?;
        survivor_owners.reserve_next()?;
        let (values, owners) = tuple.into_parts();
        survivors.push_reserved(values);
        survivor_owners.push_reserved(owners);
    }

    finish_custom_aggregate(iri, agg, &custom, state_bound, &survivors, ctx)
}

fn eval_count_star<D: DatasetView + Sync, M: GroupDomain>(
    agg: &AggregateExpression,
    idxs: &[usize],
    rows: &[RetainedRow<D::Id>],
    schema: &VarSchema,
    domain: M,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    if let Err(tripped) = ctx.charge(ChargePoint::AggregateInvocation) {
        ctx.record_barrier(tripped);
        return Ok(None);
    }
    eval_count_star_after_invocation(agg, idxs, rows, schema, domain, ctx)
}

fn eval_count_star_after_invocation<D: DatasetView + Sync, M: GroupDomain>(
    agg: &AggregateExpression,
    idxs: &[usize],
    rows: &[RetainedRow<D::Id>],
    schema: &VarSchema,
    domain: M,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    // Every row is a value `COUNT(*)` folds, whether or not `DISTINCT` keeps
    // it — see [`ChargePoint::AggregateAccumulation`]'s doc for why the
    // charge precedes the dedup check. An explicit loop, rather than
    // `Iterator::count`, so a refused charge stops the count exactly where
    // the budget ran out instead of after the whole group was scanned.
    // A solution is its pattern's variables only, so a shared blank's column
    // (see `crate::blank_scope`) is left out of the row identity `DISTINCT *`
    // compares; `None` — every schema without one — compares the row itself.
    let visible = if agg.distinct {
        domain.visible(schema, &ctx.growth)?
    } else {
        None
    };
    let mut seen: Option<crate::AdmittedMap<RetainedRow<D::Id>, ()>> =
        agg.distinct.then(crate::AdmittedMap::default);
    let mut survivors: usize = 0;
    // Each value folded passes the row checkpoint (`crate::row_checkpoint`): a
    // latched trip first, then the `aggregate-accumulation` charge and its poll.
    let mut checkpoint =
        crate::row_checkpoint::RowCheckpoint::sequential(ctx, ChargePoint::AggregateAccumulation);
    for &i in idxs {
        if let Err(tripped) = checkpoint.pass(ctx) {
            ctx.record_barrier(tripped);
            return Ok(None);
        }
        if let Some(seen) = seen.as_mut() {
            let identity = match &visible {
                None => rows[i].clone_admitted(&ctx.growth)?,
                Some(keep) => RetainedRow::try_build(keep.len(), &ctx.growth, |identity| {
                    for (slot, &column) in identity.iter_mut().zip(keep) {
                        *slot = rows[i][column];
                    }
                    Ok(())
                })?,
            };
            if seen.get(&identity).is_some() {
                continue;
            }
            let _ = seen.insert_admitted(identity, (), &ctx.growth)?;
        }
        survivors += 1;
    }
    let capability = ctx.growth.clone();
    let value = fold_builtin_admitted(
        ctx.sequential_operation_required(),
        &vec![(); survivors],
        || Ok(CountAccumulator::default()),
        |acc, ()| acc.step_admitted(&[], &capability),
        &capability,
    )?;
    value
        .map(|value| ctx.intern_workspace_term(value))
        .transpose()
        .map(Option::flatten)
}

/// The exact tower's share of folding `survivors` through the built-in `function`
/// under `division`, priced from their lexical forms
/// ([`purrdf_xsd::exact::cost::Shape::of_lexical`]) in their fold order, without
/// computing any of it: `SUM` and `AVG` are the chain of additions
/// ([`purrdf_xsd::exact::cost::sum_chain`]) and the rendering of the total, `AVG`
/// also the quotient by the count and its rendering, and `MIN`/`MAX` the
/// comparisons of the running extreme
/// ([`purrdf_xsd::exact::cost::compare_chain`], one round per value). Every other
/// built-in does no numeric work.
pub(crate) fn aggregate_numeric_cost(
    function: &AggregateFunction,
    survivors: &[TermValue],
    division: DivisionPolicy,
) -> purrdf_xsd::exact::Cost {
    use purrdf_xsd::exact::cost::{compare_chain, sum_chain};
    // A lexical form of nineteen bytes or fewer holds at most eighteen fractional
    // digits and nineteen digits in all, inside the machine words, so a group of only
    // those is priced by this length check alone. Its running SUM can still pass
    // `i128`, but a total of at most 2^64 such values has at most thirty-nine digits,
    // which the tower adds in five limbs — a constant per row that the row's own
    // aggregate-accumulation charge already covers.
    let machine_words = survivors.iter().all(crate::expr::machine_word_lexical);
    let tower_mean = matches!(function, AggregateFunction::Avg);
    if machine_words && !tower_mean {
        return purrdf_xsd::exact::Cost::ZERO;
    }
    let shapes = || survivors.iter().filter_map(crate::expr::literal_shape);
    match function {
        AggregateFunction::Sum | AggregateFunction::Avg => {
            let (chain, total) = sum_chain(shapes());
            let Some(total) = total else {
                return chain;
            };
            if total.is_bounded() && matches!(function, AggregateFunction::Sum) {
                return chain;
            }
            chain.then(aggregate_numeric_tail_cost::<false>(
                function,
                total,
                survivors.len() as u64,
                division,
            ))
        }
        AggregateFunction::Min | AggregateFunction::Max => {
            compare_chain(&shapes().collect::<Vec<_>>(), 1)
        }
        _ => purrdf_xsd::exact::Cost::ZERO,
    }
}

// Preserve the native fold's inline tail and erase its already-excluded fast-path test.
#[allow(clippy::inline_always)]
#[inline(always)]
fn aggregate_numeric_tail_cost<const CHECK_FAST_PATH: bool>(
    function: &AggregateFunction,
    total: purrdf_xsd::exact::cost::Shape,
    count: u64,
    division: DivisionPolicy,
) -> purrdf_xsd::exact::Cost {
    use purrdf_xsd::exact::{Cost, cost::Shape};
    if CHECK_FAST_PATH && total.is_bounded() && matches!(function, AggregateFunction::Sum) {
        return Cost::ZERO;
    }
    if matches!(function, AggregateFunction::Sum) {
        return total.render_cost();
    }
    let count = Shape::of_value(&XsdValue::Integer {
        value: purrdf_xsd::exact::Integer::from_i128(i128::from(count)),
        datatype: XsdDatatype::Integer,
    })
    .expect("an integer has a shape");
    total
        .div_cost(count, division)
        .then(total.quotient(count, division).render_cost())
}

/// [`fold_builtin`]'s per-row step closure for every built-in whose argument
/// list is exactly one expression (every one but `COUNT(*)`, which folds a
/// unit per survivor instead — see `eval_aggregate`): wrap the single already-
/// evaluated `value` as the one-element `&[TermValue]` slice
/// [`crate::agg_fn::AggregateAccumulator::step`] expects, with no allocation
/// (`std::slice::from_ref`).
fn acc_step_one<A: crate::agg_fn::AggregateAccumulator>(
    acc: &mut A,
    value: &TermValue,
) -> Result<(), EvalError> {
    acc.step(std::slice::from_ref(value))
}

/// Fold `survivors` through one instance of a built-in
/// [`crate::agg_fn::AggregateAccumulator`] — the shared TAIL every built-in
/// aggregate in this module runs, whether its own per-row item `T` is a single
/// evaluated [`TermValue`] (every unary built-in) or a zero-sized unit
/// (`COUNT(*)`, which folds a run of survivors none of whose VALUES matter —
/// see `eval_aggregate`).
///
/// Generic over the concrete accumulator type `A`, monomorphized once per
/// built-in function at this function's seven (plus `COUNT(*)`, which shares
/// `COUNT(?x)`'s instantiation) call sites in `eval_aggregate` — "static
/// dispatch via generics": every `step` call in the hot per-row loop below is
/// an ordinary, fully-inlinable call on a concrete type, never a vtable call
/// through `&dyn`/`Box<dyn AggregateAccumulator>`. The trait's `combine`/
/// `finish` DO require a `Box<dyn AggregateAccumulator>` receiver (the shape
/// [`crate::agg_fn::AggregateAccumulator`] needs so a HOST-registered,
/// dynamically-resolved aggregate can implement the exact same trait) — this
/// function pays that box allocation only where the trait forces it: once per
/// CHUNK at `combine` (not per row — `combine` runs `O(chunks)` times, never
/// `O(rows)`, see `crate::parallel::par_chunk_reduce_init`) and once per GROUP
/// at `finish`. Both boxes are immediately consumed by
/// [`crate::agg_fn::downcast_combine_partial`], which always succeeds here:
/// the box handed to `combine` was built one line above from the SAME
/// concrete `A` `par_chunk_reduce_init`'s `init` just produced, in this same
/// function, never crossing a host/dyn boundary the way a registered custom
/// aggregate's accumulator does — reusing the identical, already-contained
/// downcast machinery `crate::agg_fn`'s own doc comments describe for that
/// case, at a strictly narrower and provably-safe use.
pub(crate) fn fold_builtin<A: crate::agg_fn::AggregateAccumulator, T: Sync>(
    sequential: bool,
    survivors: &[T],
    init: impl Fn() -> A + Sync,
    step: impl Fn(&mut A, &T) -> Result<(), EvalError> + Sync,
) -> Result<Option<TermValue>, EvalError> {
    fold_builtin_admitted(
        sequential,
        survivors,
        || Ok(init()),
        step,
        &crate::WorkspaceCapability::resident(),
    )?
    .map(|value| {
        value.into_resident().map_err(|_| {
            EvalError::WorkspaceUnpriced("a resident aggregate cannot detach bounded output")
        })
    })
    .transpose()
}

pub(crate) fn fold_builtin_admitted<A: crate::agg_fn::AggregateAccumulator, T: Sync>(
    sequential: bool,
    survivors: &[T],
    init: impl Fn() -> Result<A, EvalError> + Sync,
    step: impl Fn(&mut A, &T) -> Result<(), EvalError> + Sync,
    workspace: &crate::WorkspaceCapability,
) -> Result<Option<crate::WorkspaceTerm>, EvalError> {
    let fold = crate::parallel::par_chunk_reduce_init(
        sequential || workspace.is_bounded(),
        survivors,
        init,
        step,
        |acc: &mut A, other: A| {
            let _control = workspace.charge(
                u64::try_from(size_of::<A>()).map_err(|_| EvalError::WorkspaceBoundOverflow)?,
            )?;
            acc.combine(purrdf_core::small::try_boxed(other).map_err(|_| {
                EvalError::AllocationFailed {
                    construct: "aggregate partial control",
                }
            })?)
        },
    )?;
    let _control = workspace
        .charge(u64::try_from(size_of::<A>()).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
    purrdf_core::small::try_boxed(fold)
        .map_err(|_| EvalError::AllocationFailed {
            construct: "aggregate finish control",
        })?
        .finish_admitted(workspace)
}

/// The source-order `SUM`/`AVG` fold, poisoned by its caller's `Option`.
///
/// Integer and decimal totals use the existing native exact kernels. Their
/// immutable parsed carriers retain all heap magnitudes while operands are
/// borrowed; cloning a partial shares that owner instead of copying its digits.
/// A singleton integer keeps its original datatype, while addition produces
/// plain `xsd:integer` through the native numeric law.
///
/// Floating-point additions cannot reassociate. [`NumericSummary`] merges only
/// exact partials proven equal to the chain and replays its remaining operands
/// in source order.
///
/// Duration aggregates extend the fold over the RAW group `ℤ × Decimal`.
/// Months are checked `i128` totals; seconds use the same native decimal
/// additions as numeric SUM. Mixed-sign partials remain valid running state:
/// [`purrdf_xsd::temporal::Duration::new`] validates the finished sum or mean
/// once. This preserves the existing order-independent duration result and
/// joined subtype, including groups with an unrepresentable intermediate.
#[derive(Debug, Clone)]
enum NumericFold {
    /// No value has been folded.
    Empty,
    /// Only integer values have contributed. The first carrier keeps its facet;
    /// every subsequent native addition normalizes to plain xsd:integer.
    Int { sum: ParsedValue, count: u64 },
    /// A decimal or IEEE total, with the native monotone numeric promotion law.
    Ok { acc: ParsedValue, count: u64 },
    /// Raw duration components; coherence is checked only on the final value.
    Dur {
        months: i128,
        seconds: ParsedValue,
        datatype: XsdDatatype,
        count: u64,
    },
}

/// Numeric inputs use the one admitted native parser. Other families poison
/// this fold without constructing an unused string/binary parse destination.
fn parse_numeric_fold_value(
    value: &TermValue,
    workspace: &crate::WorkspaceCapability,
) -> Result<Option<ParsedValue>, EvalError> {
    let TermValue::Literal {
        lexical_form,
        datatype,
        ..
    } = value
    else {
        return Ok(None);
    };
    let Some(datatype) = XsdDatatype::from_iri(datatype) else {
        return Ok(None);
    };
    if !datatype.is_numeric()
        && !matches!(
            datatype,
            XsdDatatype::Duration | XsdDatatype::DayTimeDuration | XsdDatatype::YearMonthDuration,
        )
    {
        return Ok(None);
    }
    ParsedValue::parse(lexical_form, datatype, false, workspace)
}

/// New native payloads retain their operation frame's admission. A physical
/// refusal is propagated, never converted into aggregate poisoning/replay.
pub(crate) fn numeric_fold_binary(
    a: &XsdValue,
    b: &XsdValue,
    op: purrdf_xsd::numeric::NumericBinaryOperator,
    division: DivisionPolicy,
    workspace: &crate::WorkspaceCapability,
) -> Result<Result<ParsedValue, Option<purrdf_xsd::ErrorCode>>, EvalError> {
    let mut frame = crate::native_numeric::NumericFrame::new(workspace);
    let computed = purrdf_xsd::ops::value_binary_admitted(a, b, op, division, &mut |layout| {
        frame.admit(layout)
    });
    frame.finish_value(computed)
}

fn duration_from_parsed_seconds(
    months: i64,
    seconds: &purrdf_xsd::exact::Decimal,
    datatype: XsdDatatype,
    workspace: &crate::WorkspaceCapability,
) -> Result<Option<ParsedValue>, EvalError> {
    let mut frame = crate::native_numeric::NumericFrame::new(workspace);
    let duration = purrdf_xsd::temporal::duration_from_seconds_admitted(
        months,
        seconds,
        datatype,
        &mut |layout| frame.admit(layout),
    );
    let duration = match duration {
        Ok(duration) => duration,
        Err(purrdf_xsd::XsdError::Storage(error)) => {
            return frame.finish_scalar::<()>(Err(error)).map(|()| None);
        }
        Err(_) => return Ok(None),
    };
    frame
        .finish_value(Ok(XsdValue::Duration(duration)))
        .map(Result::ok)
}

impl NumericFold {
    /// Fold an already-owned native value. A semantic refusal leaves the state
    /// unchanged; the caller records poisoning. Physical admission/allocation
    /// failure remains a hard operational error.
    fn step_parsed(
        &mut self,
        xv: ParsedValue,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<bool, EvalError> {
        use purrdf_xsd::numeric::NumericBinaryOperator::Add;
        if !xv.is_numeric() && !matches!(&*xv, XsdValue::Duration(_)) {
            return Ok(false);
        }
        match self {
            Self::Empty => {
                *self = match &*xv {
                    XsdValue::Integer { .. } => Self::Int { sum: xv, count: 1 },
                    XsdValue::Duration(dur) => Self::Dur {
                        months: i128::from(dur.months()),
                        seconds: ParsedValue::from_admitted(
                            XsdValue::Decimal(dur.seconds()),
                            None,
                            0,
                        )?,
                        datatype: dur.datatype(),
                        count: 1,
                    },
                    _ => Self::Ok { acc: xv, count: 1 },
                };
                Ok(true)
            }
            Self::Int { sum, count } => {
                let next_count = count
                    .checked_add(1)
                    .ok_or(EvalError::WorkspaceBoundOverflow)?;
                let Ok(result) =
                    numeric_fold_binary(sum, &xv, Add, DivisionPolicy::xsd_default(), workspace)?
                else {
                    return Ok(false);
                };
                if matches!(&*xv, XsdValue::Integer { .. }) {
                    *sum = result;
                    *count = next_count;
                } else {
                    *self = Self::Ok {
                        acc: result,
                        count: next_count,
                    };
                }
                Ok(true)
            }
            Self::Ok { acc, count } => {
                let next_count = count
                    .checked_add(1)
                    .ok_or(EvalError::WorkspaceBoundOverflow)?;
                let Ok(sum) =
                    numeric_fold_binary(acc, &xv, Add, DivisionPolicy::xsd_default(), workspace)?
                else {
                    return Ok(false);
                };
                *acc = sum;
                *count = next_count;
                Ok(true)
            }
            Self::Dur {
                months,
                seconds,
                datatype,
                count,
            } => {
                let XsdValue::Duration(dur) = &*xv else {
                    return Ok(false);
                };
                let Some(new_months) = months.checked_add(i128::from(dur.months())) else {
                    return Ok(false);
                };
                let next_count = count
                    .checked_add(1)
                    .ok_or(EvalError::WorkspaceBoundOverflow)?;
                let Ok(new_seconds) = numeric_fold_binary(
                    seconds,
                    &XsdValue::Decimal(dur.seconds()),
                    Add,
                    DivisionPolicy::xsd_default(),
                    workspace,
                )?
                else {
                    return Ok(false);
                };
                *months = new_months;
                *seconds = new_seconds;
                *datatype =
                    purrdf_xsd::temporal::duration_result_datatype(*datatype, dur.datatype());
                *count = next_count;
                Ok(true)
            }
        }
    }

    /// SUM(empty) = integer zero. Duration validation occurs only here.
    fn sum_value(
        self,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<ParsedValue>, EvalError> {
        match self {
            Self::Empty => ParsedValue::from_admitted(
                XsdValue::Integer {
                    value: purrdf_xsd::exact::Integer::ZERO,
                    datatype: XsdDatatype::Integer,
                },
                None,
                0,
            )
            .map(Some),
            Self::Int { sum, .. } | Self::Ok { acc: sum, .. } => Ok(Some(sum)),
            Self::Dur {
                months,
                seconds,
                datatype,
                ..
            } => {
                let Ok(months) = i64::try_from(months) else {
                    return Ok(None);
                };
                let XsdValue::Decimal(seconds) = &*seconds else {
                    return Ok(None);
                };
                duration_from_parsed_seconds(months, seconds, datatype, workspace)
            }
        }
    }

    /// AVG is SUM / COUNT under the query policy for numeric values. Duration
    /// seconds keep their existing default division law; months round toward
    /// positive infinity at ties. The mean, rather than its raw sum, is validated.
    fn avg_value(
        self,
        division: DivisionPolicy,
        absorb: &mut dyn FnMut(purrdf_xsd::ErrorCode),
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<ParsedValue>, EvalError> {
        use purrdf_xsd::numeric::NumericBinaryOperator::Divide;
        match self {
            Self::Empty => Self::Empty.sum_value(workspace),
            Self::Int { sum, count } | Self::Ok { acc: sum, count } => {
                let count = XsdValue::Integer {
                    value: purrdf_xsd::exact::Integer::from_i128(i128::from(count)),
                    datatype: XsdDatatype::Integer,
                };
                match numeric_fold_binary(&sum, &count, Divide, division, workspace)? {
                    Ok(mean) => Ok(Some(mean)),
                    Err(code) => {
                        if let Some(code) = code {
                            absorb(code);
                        }
                        Ok(None)
                    }
                }
            }
            Self::Dur {
                months,
                seconds,
                datatype,
                count,
            } => {
                let divisor = i128::from(count);
                let Some(months) = round_i128_div_to_i64(months, divisor) else {
                    return Ok(None);
                };
                let count = XsdValue::Integer {
                    value: purrdf_xsd::exact::Integer::from_i128(divisor),
                    datatype: XsdDatatype::Integer,
                };
                let Ok(mean) = numeric_fold_binary(
                    &seconds,
                    &count,
                    Divide,
                    DivisionPolicy::xsd_default(),
                    workspace,
                )?
                else {
                    return Ok(None);
                };
                let XsdValue::Decimal(seconds) = &*mean else {
                    return Ok(None);
                };
                duration_from_parsed_seconds(months, seconds, datatype, workspace)
            }
        }
    }

    /// Render through the shared producer home while the native value owner lives.
    fn finish_sum_admitted(
        self,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<crate::WorkspaceTerm>, EvalError> {
        self.sum_value(workspace)?
            .map(|value| {
                crate::expr::xsd_workspace_value(&value, workspace, value.datatype().iri())
            })
            .transpose()
    }

    fn finish_avg_admitted(
        self,
        division: DivisionPolicy,
        absorb: &mut dyn FnMut(purrdf_xsd::ErrorCode),
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<crate::WorkspaceTerm>, EvalError> {
        self.avg_value(division, absorb, workspace)?
            .map(|value| {
                crate::expr::xsd_workspace_value(&value, workspace, value.datatype().iri())
            })
            .transpose()
    }

    /// Merge adjacent partials only where NumericSummary proves the result is
    /// the source-order chain. IEEE partials are not reassociated in production.
    fn combine_admitted(
        a: Self,
        b: Self,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<Self>, EvalError> {
        use purrdf_xsd::numeric::NumericBinaryOperator::Add;
        Ok(match (a, b) {
            (Self::Empty, other) | (other, Self::Empty) => Some(other),
            (Self::Int { sum: a, count: ac }, Self::Int { sum: b, count: bc }) => {
                let count = ac
                    .checked_add(bc)
                    .ok_or(EvalError::WorkspaceBoundOverflow)?;
                numeric_fold_binary(&a, &b, Add, DivisionPolicy::xsd_default(), workspace)?
                    .ok()
                    .map(|sum| Self::Int { sum, count })
            }
            (
                Self::Ok { acc: a, count: ac } | Self::Int { sum: a, count: ac },
                Self::Ok { acc: b, count: bc },
            )
            | (Self::Ok { acc: b, count: bc }, Self::Int { sum: a, count: ac }) => {
                let count = ac
                    .checked_add(bc)
                    .ok_or(EvalError::WorkspaceBoundOverflow)?;
                numeric_fold_binary(&a, &b, Add, DivisionPolicy::xsd_default(), workspace)?
                    .ok()
                    .map(|acc| Self::Ok { acc, count })
            }
            (
                Self::Dur {
                    months: am,
                    seconds: a,
                    datatype: ad,
                    count: ac,
                },
                Self::Dur {
                    months: bm,
                    seconds: b,
                    datatype: bd,
                    count: bc,
                },
            ) => {
                let Some(months) = am.checked_add(bm) else {
                    return Ok(None);
                };
                let count = ac
                    .checked_add(bc)
                    .ok_or(EvalError::WorkspaceBoundOverflow)?;
                numeric_fold_binary(&a, &b, Add, DivisionPolicy::xsd_default(), workspace)?
                    .ok()
                    .map(|seconds| Self::Dur {
                        months,
                        seconds,
                        datatype: purrdf_xsd::temporal::duration_result_datatype(ad, bd),
                        count,
                    })
            }
            (Self::Dur { .. }, Self::Int { .. } | Self::Ok { .. })
            | (Self::Int { .. } | Self::Ok { .. }, Self::Dur { .. }) => None,
        })
    }
}

/// Round `numerator / denominator` (`denominator > 0`) to the nearest `i64`,
/// ties toward positive infinity — replicates
/// `purrdf_xsd::temporal::divide_duration`'s internal (private)
/// `round_decimal_to_i64` rounding rule, used by [`NumericFold::finish_avg_admitted`]'s
/// `Dur` arm to round the duration-AVG months MEAN. Reimplemented here rather
/// than reused because the numerator is the fold's raw `i128` accumulator
/// (see [`NumericFold::Dur`]'s own doc for why it stays raw through `finish`),
/// not a `Decimal` `divide_duration` could be handed directly.
///
/// Derivation: round-half-up-toward-`+∞` of `N / D` is `floor(N/D + 1/2) =
/// floor((2N + D) / (2D))`; `div_euclid` on a POSITIVE divisor is exactly
/// floor division, which is why `denominator > 0` (always true here — the
/// divisor is a nonzero folded row count) is load-bearing. `None` only on an
/// `i128` overflow computing `2 × numerator` (unreachable for any realistic
/// row count — see [`NumericFold::Dur`]'s own doc on why the raw accumulation
/// itself cannot overflow `i128` in practice) or an out-of-`i64`-range mean.
fn round_i128_div_to_i64(numerator: i128, denominator: i128) -> Option<i64> {
    debug_assert!(
        denominator > 0,
        "duration AVG divisor is a nonzero folded row count"
    );
    let doubled_numerator = numerator.checked_mul(2)?;
    let doubled_denominator = denominator.checked_mul(2)?;
    let biased = doubled_numerator.checked_add(denominator)?;
    i64::try_from(biased.div_euclid(doubled_denominator)).ok()
}

// ---------------------------------------------------------------------------
// Built-in aggregate accumulators — instances of `crate::agg_fn::AggregateAccumulator`
// ---------------------------------------------------------------------------
//
// Every type below is a genuine `impl crate::agg_fn::AggregateAccumulator`: the SAME
// trait a host-registered `crate::agg_fn::CustomAggregate` produces from its own
// `init`. [`fold_builtin`] is the single generic driver both this module's built-ins
// and `eval_custom_aggregate`'s registered ones ultimately bottom out in (directly
// here; through `crate::parallel::par_chunk_reduce_init` with a boxed trait object
// there) — one fold algebra, two ways of reaching a concrete type: statically, by
// generic monomorphization, when the type is known at compile time (every built-in);
// dynamically, through `Box<dyn AggregateAccumulator>`, when it is resolved from an
// IRI at run time (a registered custom aggregate). See [`eval_count_star`]'s doc
// comment for the dispatch site, and [`fold_builtin`]'s for why the static path never
// pays a per-row vtable cost despite implementing the identical trait a dynamically
// dispatched aggregate uses.
//
// Each type below is its OWN concrete Rust type (not one enum-of-variants covering
// every built-in) specifically so a [`crate::agg_fn::AggregateAccumulator::combine`]
// mismatch is a COMPILE-TIME impossibility for the within-crate fold in
// [`fold_builtin`], never a runtime `Err` this crate's own built-in fold has to
// handle: `combine`'s trait signature takes `Box<dyn AggregateAccumulator>`, so the
// ONLY way to recover a typed value is [`crate::agg_fn::downcast_combine_partial`]'s
// `downcast::<Self>()` — for `CountAccumulator`, say, that can only ever produce a
// `CountAccumulator`, because no OTHER built-in type is ever boxed and handed to
// `CountAccumulator::combine` (`fold_builtin`'s `combine` closure boxes the SAME
// concrete `A` its own `init` just produced, one line above, every time — see that
// function's doc comment) — so every `?` below on `downcast_combine_partial`'s
// `Result` is unreachable in practice for a built-in, exactly as unreachable as the
// old `BuiltinFold::combine`'s mismatched-variant `unreachable!()` this design
// replaced, just expressed as a typed `Err` a HOST-registered aggregate's own
// mismatch can actually hit (see [`crate::agg_fn::AggregateAccumulator::combine`]'s
// trait docs) instead of as a panic no target could safely rely on containing.

/// `COUNT` (and, via [`eval_count_star`], `COUNT(*)`) — folds a survivor count.
/// `step` ignores its argument entirely, which is exactly why `COUNT(*)` (whose
/// survivors carry no value at all, only the fact that a row survived) can share
/// this SAME type with `COUNT(?x)`/`COUNT(DISTINCT ?x)`.
#[derive(Default)]
struct CountAccumulator(i64);

macro_rules! resident_aggregate_finish {
    ($refusal:literal) => {
        fn finish(self: Box<Self>) -> Result<Option<TermValue>, EvalError> {
            self.finish_admitted(&crate::WorkspaceCapability::resident())?
                .map(|value| {
                    value
                        .into_resident()
                        .map_err(|_| EvalError::WorkspaceUnpriced($refusal))
                })
                .transpose()
        }
    };
}

impl crate::agg_fn::AggregateAccumulator for CountAccumulator {
    fn step(&mut self, _args: &[TermValue]) -> Result<(), EvalError> {
        self.0 += 1;
        Ok(())
    }

    fn step_admitted(
        &mut self,
        args: &[TermValue],
        _workspace: &crate::WorkspaceCapability,
    ) -> Result<(), EvalError> {
        self.step(args)
    }

    fn combine(
        &mut self,
        other: Box<dyn crate::agg_fn::AggregateAccumulator>,
    ) -> Result<(), EvalError> {
        let other = crate::agg_fn::downcast_combine_partial::<Self>(other)?;
        self.0 += other.0;
        Ok(())
    }

    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any + Send> {
        self
    }

    resident_aggregate_finish!("a resident count cannot detach bounded output");

    fn finish_admitted(
        self: Box<Self>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<crate::WorkspaceTerm>, EvalError> {
        workspace
            .literal(self.0, purrdf_xsd::datatype::XSD_INTEGER)
            .map(Some)
    }
}

#[cfg(test)]
std::thread_local! {
    /// Test-only observation of [`NumericSummary::append`]: how many chunk
    /// partials merged exactly (the parallel path doing parallel work), and
    /// how many rows were re-parsed and replayed through the chain. `append`
    /// runs on the thread that called [`crate::parallel::par_chunk_reduce_init`]
    /// (its reduce loop is sequential), so a thread-local sees every append of
    /// a fold the test itself started.
    static NUMERIC_FOLD_TRACE: std::cell::Cell<(usize, usize)> =
        const { std::cell::Cell::new((0, 0)) };
}

#[cfg(test)]
fn note_numeric_exact_merge() {
    NUMERIC_FOLD_TRACE.with(|cell| {
        let (merges, replayed) = cell.get();
        cell.set((merges + 1, replayed));
    });
}

#[cfg(test)]
fn note_numeric_replay(rows: usize) {
    NUMERIC_FOLD_TRACE.with(|cell| {
        let (merges, replayed) = cell.get();
        cell.set((merges, replayed + rows));
    });
}

/// Reset the [`NUMERIC_FOLD_TRACE`] observation and return what it held.
#[cfg(test)]
fn take_numeric_fold_trace() -> (usize, usize) {
    NUMERIC_FOLD_TRACE.with(|cell| cell.replace((0, 0)))
}

/// Which finish [`fold_numeric`] applies to the folded [`NumericFold`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NumericAggregate {
    /// `SUM` — [`NumericFold::finish_sum_admitted`].
    Sum,
    /// `AVG` — [`NumericFold::finish_avg_admitted`].
    Avg,
}

/// `SUM`/`AVG` over `values` (already `DISTINCT`-resolved, in row order): the
/// value of the §18.5.1.3 chain `op:numeric-add(S1, Sum(S2..n))` folded left
/// to right, bit for bit, whether the group is folded sequentially or in
/// parallel chunks.
///
/// # The law
///
/// The answer is ALWAYS the sequential chain's — [`NumericFold::step_parsed`]
/// applied to every value in source order, `None` (unbound) from the first
/// refused value on. At or below [`crate::parallel::PARALLEL_MIN_ROWS`] that
/// chain is exactly what runs. Above it, [`crate::parallel::par_chunk_reduce_init_admitted`]
/// folds each chunk into a [`NumericSummary`] and appends the summaries in
/// chunk order; [`NumericSummary`]'s doc proves the appended summary finishes
/// to the chain's state. What stays parallel is everything that is exact: a
/// pure-integer group ([`purrdf_xsd::BigInt`]) and a decimal/duration group whose
/// [`MagnitudeBound`] rules out every `i128`-mantissa overflow merge chunk
/// partials exactly, while a `float`/`double` operand switches the rest of the
/// group onto the chain — its operands parsed in parallel, its additions
/// replayed one by one in source order.
fn fold_numeric(
    sequential: bool,
    values: &[TermValue],
    aggregate: NumericAggregate,
    division: DivisionPolicy,
    absorb: &mut dyn FnMut(purrdf_xsd::ErrorCode),
) -> Result<Option<TermValue>, EvalError> {
    // Raw output belongs only to this explicitly resident public boundary.
    let workspace = crate::WorkspaceCapability::resident();
    fold_numeric_admitted(sequential, values, aggregate, division, absorb, &workspace)
        .map(|value| value.map(|value| value.into_parts().0))
}

/// The shared production fold; native payloads, tail and chunk metadata retain
/// their original physical admissions through final lexical publication.
fn fold_numeric_admitted(
    sequential: bool,
    values: &[TermValue],
    aggregate: NumericAggregate,
    division: DivisionPolicy,
    absorb: &mut dyn FnMut(purrdf_xsd::ErrorCode),
    workspace: &crate::WorkspaceCapability,
) -> Result<Option<crate::WorkspaceTerm>, EvalError> {
    let fold = if crate::parallel::should_parallelize(sequential, values.len()) {
        crate::parallel::par_chunk_reduce_init_admitted(
            sequential,
            values,
            workspace,
            || Ok(NumericSummary::new(workspace)),
            NumericSummary::step,
            |summary, next| summary.append(next, values),
        )?
        .finish()?
    } else {
        numeric_chain_admitted(values, workspace)?
    };
    match fold {
        None => Ok(None),
        Some(fold) => match aggregate {
            NumericAggregate::Sum => fold.finish_sum_admitted(workspace),
            NumericAggregate::Avg => fold.finish_avg_admitted(division, absorb, workspace),
        },
    }
}

/// The sequential chain, with the same parser and native addition as summaries.
fn numeric_chain_admitted(
    values: &[TermValue],
    workspace: &crate::WorkspaceCapability,
) -> Result<Option<NumericFold>, EvalError> {
    let mut fold = NumericFold::Empty;
    for value in values {
        let Some(value) = parse_numeric_fold_value(value, workspace)? else {
            return Ok(None);
        };
        if !fold.step_parsed(value, workspace)? {
            return Ok(None);
        }
    }
    Ok(Some(fold))
}

/// A conservative upper bound on `Σ |x| × 10^scale` over every operand an
/// exact [`NumericSummary`] fold absorbed, `scale` the largest decimal scale
/// among them (`xsd:integer` operands count at scale `0`, a duration by its
/// seconds decimal). Saturating: `u128::MAX` means "not provably small".
///
/// When the bound [`fits`](Self::fits) `i128`, no step of ANY left-to-right
/// chain over those operands can overflow: every prefix sum, every operand
/// scaled up by `align_decimals` to the running scale, and every aligned
/// running total has magnitude at most `Σ |x| × 10^scale`. So each
/// `decimal_add` on the way is exact, a pure-integer prefix promoted through
/// the native numeric kernel fits `i128`, and the chain equals the exact sum at
/// the maximum scale — which is what [`NumericFold::combine_admitted`] computes.
/// When it does not fit, nothing is concluded: the rows are replayed through
/// the chain instead.
#[derive(Clone, Copy, Debug, Default)]
struct MagnitudeBound {
    /// `Σ |x| × 10^scale`, saturating.
    magnitude: u128,
    /// The largest scale absorbed so far.
    scale: u8,
}

impl MagnitudeBound {
    /// `magnitude × 10^(to − from)`, saturating (`to ≥ from`, both `≤ 18`).
    fn rescale(magnitude: u128, from: u8, to: u8) -> u128 {
        magnitude.saturating_mul(10u128.pow(u32::from(to - from)))
    }

    /// Account for a magnitude `|x| × 10^scale`.
    fn add_parts(&mut self, magnitude: u128, scale: u8) {
        let target = self.scale.max(scale);
        self.magnitude = Self::rescale(self.magnitude, self.scale, target)
            .saturating_add(Self::rescale(magnitude, scale, target));
        self.scale = target;
    }

    /// Account for one absorbed operand (never a `float`/`double` — an exact
    /// fold stops before those).
    fn add(&mut self, xv: &XsdValue) {
        match xv {
            XsdValue::Integer { value, .. } => {
                if let Some(value) = value.as_i128() {
                    self.add_parts(value.unsigned_abs(), 0);
                } else {
                    self.magnitude = u128::MAX;
                }
            }
            XsdValue::Decimal(d) => {
                if let (Some(value), Ok(scale)) = (d.unscaled().as_i128(), u8::try_from(d.scale()))
                {
                    if scale <= 18 {
                        self.add_parts(value.unsigned_abs(), scale);
                    } else {
                        self.magnitude = u128::MAX;
                    }
                } else {
                    self.magnitude = u128::MAX;
                }
            }
            XsdValue::Duration(dur) => {
                let seconds = dur.seconds_ref();
                if let (Some(value), Ok(scale)) =
                    (seconds.unscaled().as_i128(), u8::try_from(seconds.scale()))
                {
                    if scale <= 18 {
                        self.add_parts(value.unsigned_abs(), scale);
                    } else {
                        self.magnitude = u128::MAX;
                    }
                } else {
                    self.magnitude = u128::MAX;
                }
            }
            _ => {}
        }
    }

    /// The bound over both operand sets.
    fn merge(self, other: Self) -> Self {
        let mut merged = self;
        merged.add_parts(other.magnitude, other.scale);
        merged
    }

    /// Whether the bound proves every chain over the absorbed operands exact.
    fn fits(self) -> bool {
        self.magnitude <= i128::MAX.unsigned_abs()
    }
}

/// One chunk's — or, after [`Self::append`], one source-order prefix's —
/// contribution to [`fold_numeric`].
///
/// A summary covers `rows()` consecutive values. It folds them exactly into
/// `head` until the first value it will not absorb — a `float`/`double`
/// operand, or any value [`NumericFold::step_parsed`] refuses (non-numeric,
/// mixed with a duration, an overflow) — and from that value on it only
/// parses: `tail` holds every later value's admitted immutable parse, in order.
///
/// # Proof that the appended summary finishes to the chain
///
/// Invariant P for a summary whose first row is the group's first row:
/// replaying `tail` onto `head` through [`NumericFold::step_parsed`] (poisoning
/// at the first refusal) is the chain's state after `rows()` values, and
/// `head` alone is the chain's state after the `absorbed` values it folded.
///
/// * The first chunk satisfies P: its `head` IS the chain over its absorbed
///   prefix (one fold, in order, from `Empty`), and its `tail` starts at the
///   row the chain reaches next.
/// * [`Self::append`] preserves P. If the prefix already stopped, the next
///   chunk's absorbed values are re-parsed from the group and pushed onto
///   `tail` in order, then its own `tail` follows — the replay is the chain
///   over every row. If the prefix has not stopped, its `head` is the chain's
///   state and the next chunk's absorbed values follow it: when
///   [`merge_exact`] proves the merge equals the chain (see
///   [`NumericFold::combine_admitted`] and [`MagnitudeBound`]) the merged value
///   is the new `head`; when both sides are exact but of incompatible
///   families (a duration and a number) the chain poisons at the first of the
///   next chunk's values, and so does the summary; otherwise every one of
///   those values is re-parsed and stepped through [`Self::push`] — the chain
///   itself. Either way the next chunk's `tail` then follows, in order.
/// * [`Self::finish`] replays `tail` onto `head`, which by P is the chain's
///   final state.
///
/// Stopping early is always sound (the replay IS the chain), so the stop rule
/// only decides speed, never the answer. `float`/`double` operands stop the
/// fold because their additions do not reassociate; `integer`/`decimal`/
/// duration operands stay exact and parallel.
#[derive(Debug)]
struct NumericSummary {
    /// The exact fold of the first `absorbed` rows.
    head: NumericFold,
    /// Whether the prefix is already known to poison (only [`Self::append`]
    /// concludes that); every later row is then irrelevant.
    poisoned: bool,
    /// [`MagnitudeBound`] over the operands folded into `head`.
    bound: MagnitudeBound,
    /// Rows folded into `head`.
    absorbed: usize,
    /// Whether the exact fold has stopped; from then on rows go to `tail`.
    stopped: bool,
    /// Every row after the stop, parsed, in source order.
    tail: AdmittedVec<Option<ParsedValue>>,
    workspace: crate::WorkspaceCapability,
}

/// What [`merge_exact`] concluded about two exact partial folds.
enum ExactMerge {
    /// The merge equals the chain: the new head and bound.
    Merged(NumericFold, MagnitudeBound),
    /// The chain poisons inside the later partial's rows.
    Poisoned,
    /// Nothing proven; the later rows must be replayed.
    Unproven,
}

/// Merge the exact partial fold `b` (with bound `b_bound`) after `a`, where
/// `a` is the chain's state — see [`NumericSummary`]'s proof for when the
/// merge is the chain's.
fn merge_exact(
    a: NumericFold,
    a_bound: MagnitudeBound,
    b: NumericFold,
    b_bound: MagnitudeBound,
    workspace: &crate::WorkspaceCapability,
) -> Result<ExactMerge, EvalError> {
    Ok(match (&a, &b) {
        (_, NumericFold::Empty) => ExactMerge::Merged(a, a_bound),
        (NumericFold::Empty, _) => ExactMerge::Merged(b, b_bound),
        (NumericFold::Dur { .. }, NumericFold::Int { .. } | NumericFold::Ok { .. })
        | (NumericFold::Int { .. } | NumericFold::Ok { .. }, NumericFold::Dur { .. }) => {
            ExactMerge::Poisoned
        }
        (NumericFold::Int { .. }, NumericFold::Int { .. }) => {
            let bound = a_bound.merge(b_bound);
            NumericFold::combine_admitted(a, b, workspace)?.map_or(ExactMerge::Unproven, |merged| {
                ExactMerge::Merged(merged, bound)
            })
        }
        _ => {
            let bound = a_bound.merge(b_bound);
            if !bound.fits() {
                return Ok(ExactMerge::Unproven);
            }
            NumericFold::combine_admitted(a, b, workspace)?.map_or(ExactMerge::Unproven, |merged| {
                ExactMerge::Merged(merged, bound)
            })
        }
    })
}

impl NumericSummary {
    fn new(workspace: &crate::WorkspaceCapability) -> Self {
        Self {
            head: NumericFold::Empty,
            poisoned: false,
            bound: MagnitudeBound::default(),
            absorbed: 0,
            stopped: false,
            tail: AdmittedVec::new(workspace),
            workspace: workspace.clone(),
        }
    }

    /// Rows this summary covers.
    fn rows(&self) -> Result<usize, EvalError> {
        self.absorbed
            .checked_add(self.tail.len())
            .ok_or(EvalError::WorkspaceBoundOverflow)
    }

    /// Parse one row through the same admitted native parser as the chain.
    fn step(&mut self, value: &TermValue) -> Result<(), EvalError> {
        self.push(parse_numeric_fold_value(value, &self.workspace)?)
    }

    /// Exact accepted rows enter the head; every later carrier enters the tail.
    /// Shared cloning keeps the input owner alive while a native result is built.
    fn push(&mut self, parsed: Option<ParsedValue>) -> Result<(), EvalError> {
        if !self.stopped {
            if let Some(xv) = &parsed
                && !matches!(&**xv, XsdValue::Float(_) | XsdValue::Double(_))
                && self.head.step_parsed(xv.clone(), &self.workspace)?
            {
                self.bound.add(xv);
                self.absorbed = self
                    .absorbed
                    .checked_add(1)
                    .ok_or(EvalError::WorkspaceBoundOverflow)?;
                return Ok(());
            }
            self.stopped = true;
        }
        self.tail.push(parsed)
    }

    /// Append an adjacent summary in source order. An unproven mathematical
    /// merge replays; a physical refusal is propagated immediately.
    fn append(&mut self, next: Self, values: &[TermValue]) -> Result<(), EvalError> {
        if self.poisoned {
            return Ok(());
        }
        let start = self.rows()?;
        let end = start
            .checked_add(next.absorbed)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        let next_absorbed = values
            .get(start..end)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        if self.stopped {
            for value in next_absorbed {
                let parsed = parse_numeric_fold_value(value, &self.workspace)?;
                self.tail.push(parsed)?;
            }
            #[cfg(test)]
            note_numeric_replay(next.absorbed);
        } else {
            let head = std::mem::replace(&mut self.head, NumericFold::Empty);
            match merge_exact(
                head.clone(),
                self.bound,
                next.head,
                next.bound,
                &self.workspace,
            )? {
                ExactMerge::Merged(merged, bound) => {
                    self.head = merged;
                    self.bound = bound;
                    self.absorbed = self
                        .absorbed
                        .checked_add(next.absorbed)
                        .ok_or(EvalError::WorkspaceBoundOverflow)?;
                    #[cfg(test)]
                    note_numeric_exact_merge();
                }
                ExactMerge::Poisoned => {
                    self.poisoned = true;
                    return Ok(());
                }
                ExactMerge::Unproven => {
                    self.head = head;
                    for value in next_absorbed {
                        self.step(value)?;
                    }
                    #[cfg(test)]
                    note_numeric_replay(next.absorbed);
                }
            }
        }
        if next.stopped {
            self.stopped = true;
            for parsed in next.tail {
                self.tail.push(parsed)?;
            }
        }
        Ok(())
    }

    /// The chain's final state; the tail iterator keeps metadata admission alive.
    fn finish(self) -> Result<Option<NumericFold>, EvalError> {
        if self.poisoned {
            return Ok(None);
        }
        let mut fold = self.head;
        for parsed in self.tail {
            let Some(value) = parsed else {
                return Ok(None);
            };
            if !fold.step_parsed(value, &self.workspace)? {
                return Ok(None);
            }
        }
        Ok(Some(fold))
    }
}

/// One step of `MIN`/`MAX`'s running extreme: `want` is `Ordering::Less` for
/// `MIN`, `Greater` for `MAX`. Ties ([`total_order`] returns anything other
/// than `want`) keep the EARLIER occurrence — the same left-fold tie-break the
/// original `values.iter().reduce(..)` implementation had, since `reduce` seeds
/// its accumulator with the first element and only replaces it when a later
/// element compares strictly better. Shared by [`MinAccumulator`] and
/// [`MaxAccumulator`]'s `step`/`combine`, parameterized by `want`, rather than
/// duplicated per direction.
fn fold_extreme(
    current: Option<crate::WorkspaceTerm>,
    value: crate::WorkspaceTerm,
    want: Ordering,
    workspace: &crate::WorkspaceCapability,
) -> Result<crate::WorkspaceTerm, EvalError> {
    match current {
        None => Ok(value),
        Some(current_value) => {
            let value_key = project_admitted(Some(&value), workspace)?;
            let current_key = project_admitted(Some(&current_value), workspace)?;
            let order = total_order_admitted(&value_key.key, &current_key.key, workspace)?;
            drop((value_key, current_key));
            if order == want {
                Ok(value)
            } else {
                Ok(current_value)
            }
        }
    }
}

/// `MIN` — the running SPARQL-order minimum; see [`fold_extreme`].
#[derive(Default)]
struct MinAccumulator(Option<crate::WorkspaceTerm>, crate::WorkspaceCapability);

impl crate::agg_fn::AggregateAccumulator for MinAccumulator {
    fn step(&mut self, args: &[TermValue]) -> Result<(), EvalError> {
        self.step_admitted(args, &crate::WorkspaceCapability::resident())
    }

    fn step_admitted(
        &mut self,
        args: &[TermValue],
        workspace: &crate::WorkspaceCapability,
    ) -> Result<(), EvalError> {
        self.1 = workspace.clone();
        if let Some(value) = args.first() {
            self.0 = Some(fold_extreme(
                self.0.take(),
                workspace.clone_term(value)?,
                Ordering::Less,
                workspace,
            )?);
        }
        Ok(())
    }

    fn combine(
        &mut self,
        other: Box<dyn crate::agg_fn::AggregateAccumulator>,
    ) -> Result<(), EvalError> {
        let other = crate::agg_fn::downcast_combine_partial::<Self>(other)?;
        if let Some(value) = other.0 {
            self.0 = Some(fold_extreme(self.0.take(), value, Ordering::Less, &self.1)?);
        }
        Ok(())
    }

    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any + Send> {
        self
    }

    resident_aggregate_finish!("a resident minimum cannot detach bounded output");
    fn finish_admitted(
        self: Box<Self>,
        _workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<crate::WorkspaceTerm>, EvalError> {
        Ok(self.0)
    }
}

/// `MAX` — the running SPARQL-order maximum; see [`fold_extreme`].
#[derive(Default)]
struct MaxAccumulator(Option<crate::WorkspaceTerm>, crate::WorkspaceCapability);

impl crate::agg_fn::AggregateAccumulator for MaxAccumulator {
    fn step(&mut self, args: &[TermValue]) -> Result<(), EvalError> {
        self.step_admitted(args, &crate::WorkspaceCapability::resident())
    }
    fn step_admitted(
        &mut self,
        args: &[TermValue],
        workspace: &crate::WorkspaceCapability,
    ) -> Result<(), EvalError> {
        self.1 = workspace.clone();
        if let Some(value) = args.first() {
            self.0 = Some(fold_extreme(
                self.0.take(),
                workspace.clone_term(value)?,
                Ordering::Greater,
                workspace,
            )?);
        }
        Ok(())
    }

    fn combine(
        &mut self,
        other: Box<dyn crate::agg_fn::AggregateAccumulator>,
    ) -> Result<(), EvalError> {
        let other = crate::agg_fn::downcast_combine_partial::<Self>(other)?;
        if let Some(value) = other.0 {
            self.0 = Some(fold_extreme(
                self.0.take(),
                value,
                Ordering::Greater,
                &self.1,
            )?);
        }
        Ok(())
    }

    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any + Send> {
        self
    }

    resident_aggregate_finish!("a resident maximum cannot detach bounded output");
    fn finish_admitted(
        self: Box<Self>,
        _workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<crate::WorkspaceTerm>, EvalError> {
        Ok(self.0)
    }
}

/// `SAMPLE` — "first value wins" in row order; `combine` keeps `self`'s value
/// (the earlier chunk's) whenever it already has one, exactly mirroring
/// `step`'s own "only fill an empty slot" rule at chunk-merge granularity.
#[derive(Default)]
struct SampleAccumulator(Option<crate::WorkspaceTerm>);

impl crate::agg_fn::AggregateAccumulator for SampleAccumulator {
    fn step(&mut self, args: &[TermValue]) -> Result<(), EvalError> {
        self.step_admitted(args, &crate::WorkspaceCapability::resident())
    }
    fn step_admitted(
        &mut self,
        args: &[TermValue],
        workspace: &crate::WorkspaceCapability,
    ) -> Result<(), EvalError> {
        if self.0.is_none()
            && let Some(value) = args.first()
        {
            self.0 = Some(workspace.clone_term(value)?);
        }
        Ok(())
    }

    fn combine(
        &mut self,
        other: Box<dyn crate::agg_fn::AggregateAccumulator>,
    ) -> Result<(), EvalError> {
        let other = crate::agg_fn::downcast_combine_partial::<Self>(other)?;
        if self.0.is_none() {
            self.0 = other.0;
        }
        Ok(())
    }

    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any + Send> {
        self
    }

    resident_aggregate_finish!("a resident sample cannot detach bounded output");
    fn finish_admitted(
        self: Box<Self>,
        _workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<crate::WorkspaceTerm>, EvalError> {
        Ok(self.0)
    }
}

/// `GROUP_CONCAT` — orders concatenation by row order (see the module-level
/// "Aggregate semantics" docs), joined by `sep` (owned: [`crate::agg_fn::AggregateAccumulator`]
/// requires `'static`, so this cannot borrow [`AggregateExpression::separator`]
/// the way the pre-unification fold did — cloned once per group, not per row).
struct GroupConcatAccumulator {
    sep: String,
    buf: String,
    started: bool,
    /// Set once a folded value has no lexical form ([`lexical_of`] returns
    /// `None` — a blank node or a triple term; `STR()` of either is a SPARQL
    /// type error). Poisons the fold exactly as [`NumericFold`] poisons
    /// `SUM`/`AVG` on a non-numeric value: the group's answer becomes unbound
    /// regardless of what would have followed, and no further value is
    /// appended to `buf` (which is discarded, not returned) once poisoned.
    poisoned: bool,
    workspace: crate::WorkspaceCapability,
    buf_allocation: Option<crate::WorkspaceAllocation>,
    sep_allocation: Option<crate::WorkspaceAllocation>,
}

impl GroupConcatAccumulator {
    fn new(sep: String) -> Self {
        Self {
            sep,
            buf: String::new(),
            started: false,
            poisoned: false,
            workspace: crate::WorkspaceCapability::resident(),
            buf_allocation: None,
            sep_allocation: None,
        }
    }

    fn new_admitted(sep: &str, workspace: &crate::WorkspaceCapability) -> Result<Self, EvalError> {
        let allocation = workspace
            .charge(u64::try_from(sep.len()).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
        let mut value = Self::new(crate::workspace::string(sep, "aggregate separator")?);
        value.workspace = workspace.clone();
        value.sep_allocation = Some(allocation);
        Ok(value)
    }

    fn append(&mut self, lexical: &str) -> Result<(), EvalError> {
        let separator = if self.started { self.sep.len() } else { 0 };
        let required = self
            .buf
            .len()
            .checked_add(separator)
            .and_then(|bytes| bytes.checked_add(lexical.len()))
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        self.workspace
            .reserve_string(&mut self.buf, &mut self.buf_allocation, required)?;
        if self.started {
            self.buf.push_str(&self.sep);
        } else {
            self.started = true;
        }
        self.buf.push_str(lexical);
        Ok(())
    }
}

impl crate::agg_fn::AggregateAccumulator for GroupConcatAccumulator {
    fn step(&mut self, args: &[TermValue]) -> Result<(), EvalError> {
        let workspace = self.workspace.clone();
        self.step_admitted(args, &workspace)
    }

    fn step_admitted(
        &mut self,
        args: &[TermValue],
        workspace: &crate::WorkspaceCapability,
    ) -> Result<(), EvalError> {
        self.workspace = workspace.clone();
        if self.poisoned {
            return Ok(());
        }
        let Some(value) = args.first() else {
            return Ok(());
        };
        match lexical_of(value) {
            Some(lexical) => {
                self.append(lexical)?;
            }
            // A blank node or a triple term has no lexical form — `STR()`
            // of either is a SPARQL type error (§17.4.2.2/§21 of the
            // relevant Query spec), so GROUP_CONCAT poisons rather than
            // silently dropping the value, mirroring how SUM/AVG poison
            // on a non-numeric value (see `NumericFold::step_xsd`).
            None => {
                self.poisoned = true;
                self.buf.clear();
            }
        }
        Ok(())
    }

    fn combine(
        &mut self,
        other: Box<dyn crate::agg_fn::AggregateAccumulator>,
    ) -> Result<(), EvalError> {
        let other = crate::agg_fn::downcast_combine_partial::<Self>(other)?;
        if self.poisoned {
            // Already poisoned: nothing `other` holds can un-poison it.
        } else if other.poisoned {
            self.poisoned = true;
            self.buf.clear();
        } else if other.started {
            self.append(&other.buf)?;
        }
        Ok(())
    }

    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any + Send> {
        self
    }

    fn finish(self: Box<Self>) -> Result<Option<TermValue>, EvalError> {
        self.finish_admitted(&crate::WorkspaceCapability::resident())?
            .map(|value| {
                value.into_resident().map_err(|_| {
                    EvalError::WorkspaceUnpriced(
                        "a resident concatenation cannot detach bounded output",
                    )
                })
            })
            .transpose()
    }

    fn finish_admitted(
        mut self: Box<Self>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<crate::WorkspaceTerm>, EvalError> {
        if self.poisoned {
            Ok(None)
        } else {
            let bytes = self
                .buf
                .capacity()
                .checked_add(XSD_STRING.len())
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            let bytes = u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?;
            let allocation = match self.buf_allocation.take() {
                Some(mut allocation) => {
                    allocation.resize(bytes)?;
                    allocation
                }
                None => workspace.charge(bytes)?,
            };
            let datatype =
                crate::workspace::string(XSD_STRING, "aggregate concatenation datatype")?;
            Ok(Some(crate::WorkspaceTerm::new(
                TermValue::typed_literal(self.buf, datatype),
                allocation,
            )))
        }
    }
}

/// The lexical string of a term for GROUP_CONCAT: a literal's lexical form, or
/// an IRI's string — the same two kinds `STR()` accepts without error (an IRI's
/// "lexical form" here is its IRI string, `STR`-consistent). `None` for a blank
/// node or a triple term: `STR()` of either is a SPARQL type error, and
/// [`GroupConcatAccumulator::step`] poisons the fold on `None` rather than
/// silently dropping the value — see the module-level "Aggregate semantics"
/// docs' `GROUP_CONCAT` section for the full reading.
pub(crate) fn lexical_of(value: &TermValue) -> Option<&str> {
    match value {
        TermValue::Literal { lexical_form, .. } => Some(lexical_form),
        TermValue::Iri(iri) => Some(iri),
        TermValue::Blank { .. } | TermValue::Triple { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use purrdf_sparql_algebra::Expression;

    use super::*;
    use crate::eval::eval;
    use purrdf_core::TermBox;
    use purrdf_sparql_algebra::Child;

    // ── value-level entry points ────────────────────────────────────────────

    fn iri(s: &str) -> TermValue {
        TermValue::Iri(s.to_owned())
    }

    fn integer(n: &str) -> TermValue {
        TermValue::Literal {
            lexical_form: n.to_owned(),
            datatype: "http://www.w3.org/2001/XMLSchema#integer".to_owned(),
            language: None,
            direction: None,
        }
    }

    fn blank(label: &str) -> TermValue {
        TermValue::Blank {
            label: label.to_owned(),
            scope: purrdf_core::BlankScope::default(),
        }
    }

    fn triple(s: TermValue, p: TermValue, o: TermValue) -> TermValue {
        TermValue::Triple {
            s: TermBox::new(s),
            p: TermBox::new(p),
            o: TermBox::new(o),
        }
    }

    /// [`order_values`] applies the SPARQL kind ranking (blank < IRI < literal <
    /// triple) to a bag that mixes every RDF 1.2 term kind.
    #[test]
    fn order_values_ranks_every_rdf12_term_kind() {
        let t = triple(iri("http://ex/s"), iri("http://ex/p"), iri("http://ex/o"));
        let input = vec![t.clone(), integer("7"), iri("http://ex/i"), blank("b0")];
        assert_eq!(
            order_values(input.clone(), false),
            vec![blank("b0"), iri("http://ex/i"), integer("7"), t.clone()]
        );
        assert_eq!(
            order_values(input, true),
            vec![t, integer("7"), iri("http://ex/i"), blank("b0")]
        );
    }

    /// Literals order by VALUE, not lexically: `2` precedes `10`.
    #[test]
    fn order_values_orders_literals_by_value() {
        assert_eq!(
            order_values(vec![integer("10"), integer("2")], false),
            vec![integer("2"), integer("10")]
        );
    }

    /// The sort is stable, so duplicates survive and equal keys keep input order —
    /// an `ORDER BY` applies no `DISTINCT`.
    #[test]
    fn order_values_is_stable_and_keeps_duplicates() {
        assert_eq!(
            order_values(vec![integer("2"), integer("2"), integer("1")], false),
            vec![integer("1"), integer("2"), integer("2")]
        );
    }

    /// Triple terms compare componentwise, subject first.
    #[test]
    fn order_values_compares_triple_terms_componentwise() {
        let a = triple(iri("http://ex/s"), iri("http://ex/p"), iri("http://ex/a"));
        let b = triple(iri("http://ex/s"), iri("http://ex/p"), iri("http://ex/b"));
        assert_eq!(order_values(vec![b.clone(), a.clone()], false), vec![a, b]);
    }

    /// [`fold_values`] runs the same accumulators a `GROUP BY` runs, including the
    /// numeric promotion ladder.
    #[test]
    fn fold_values_matches_the_group_by_accumulators() {
        let vals = [integer("1"), integer("2"), integer("3")];
        assert_eq!(
            fold_values(ValueAggregate::Sum, &vals).expect("sum"),
            Some(integer("6"))
        );
        assert_eq!(
            fold_values(ValueAggregate::Min, &vals).expect("min"),
            Some(integer("1"))
        );
        assert_eq!(
            fold_values(ValueAggregate::Max, &vals).expect("max"),
            Some(integer("3"))
        );
        assert_eq!(
            fold_values(ValueAggregate::Count, &vals).expect("count"),
            Some(integer("3"))
        );
    }

    /// `MIN`/`MAX` rank a blank node and a triple term rather than refusing them.
    #[test]
    fn fold_values_ranks_blank_nodes_and_triple_terms() {
        let t = triple(iri("http://ex/s"), iri("http://ex/p"), iri("http://ex/o"));
        let vals = [t.clone(), iri("http://ex/i"), blank("b0")];
        assert_eq!(
            fold_values(ValueAggregate::Min, &vals).expect("min"),
            Some(blank("b0"))
        );
        assert_eq!(
            fold_values(ValueAggregate::Max, &vals).expect("max"),
            Some(t)
        );
    }

    /// The empty bag: `SUM` is `0`^^`xsd:integer`, `MIN`/`MAX`/`SAMPLE` unbound.
    #[test]
    fn fold_values_over_the_empty_bag() {
        assert_eq!(
            fold_values(ValueAggregate::Sum, &[]).expect("sum"),
            Some(integer("0"))
        );
        assert_eq!(fold_values(ValueAggregate::Min, &[]).expect("min"), None);
        assert_eq!(fold_values(ValueAggregate::Max, &[]).expect("max"), None);
        assert_eq!(
            fold_values(ValueAggregate::Sample, &[]).expect("sample"),
            None
        );
    }

    /// [`compare_values`] is the single-pair form of the same order.
    #[test]
    fn compare_values_agrees_with_order_values() {
        assert_eq!(
            compare_values(&integer("2"), &integer("10")),
            Ordering::Less
        );
        assert_eq!(
            compare_values(&blank("b0"), &iri("http://ex/i")),
            Ordering::Less
        );
        assert_eq!(
            compare_values(&iri("http://ex/i"), &iri("http://ex/i")),
            Ordering::Equal
        );
    }

    // These modifiers take the algebra node itself (it names the barrier and supplies the
    // child edge classification), so the tests build the node and drive the ordinary
    // dispatch — testing the wiring rather than an entry point no query reaches.
    fn eval_order_by<D: DatasetView<Id = purrdf_core::TermId> + Sync>(
        inner: &GraphPattern,
        exprs: &[OrderExpression],
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<SolutionSeq, EvalError> {
        eval(
            &GraphPattern::OrderBy {
                inner: Child::new(inner.clone()),
                expression: exprs.to_vec(),
            },
            ctx,
        )
    }

    fn eval_distinct<D: DatasetView<Id = purrdf_core::TermId> + Sync>(
        inner: &GraphPattern,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<SolutionSeq, EvalError> {
        eval(
            &GraphPattern::Distinct {
                inner: Child::new(inner.clone()),
            },
            ctx,
        )
    }

    fn eval_project<D: DatasetView<Id = purrdf_core::TermId> + Sync>(
        inner: &GraphPattern,
        variables: &[Variable],
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<SolutionSeq, EvalError> {
        eval(
            &GraphPattern::Project {
                inner: Child::new(inner.clone()),
                variables: variables.to_vec(),
            },
            ctx,
        )
    }

    #[test]
    fn streamed_star_schema_retains_its_query_workspace_grant() {
        use crate::workspace::owned_row_regressions::account;
        use std::sync::atomic::Ordering;

        let names = (0..256)
            .map(|index| format!("?v{index}"))
            .collect::<Vec<_>>()
            .join(" ");
        let query = purrdf_sparql_algebra::SparqlParser::new()
            .parse_query(&format!("SELECT * WHERE {{ VALUES ({names}) {{}} }}"))
            .expect("valid wide star projection");
        let GraphPattern::ProjectStar { variables, .. } = query.pattern() else {
            panic!("star query retains its shared projection");
        };
        let dataset = RdfDatasetBuilder::new().freeze().expect("empty dataset");
        assert!(dataset.storage_live_budget().is_none());
        let (workspace, ledger, base) = account(1 << 20);
        let mut ctx = EvalCtx::new(dataset.as_ref());
        ctx.growth = workspace.capability();
        let inner = GraphPattern::empty_bgp();
        let node = GraphPattern::ProjectStar {
            inner: Child::new(inner),
            variables: variables.clone(),
        };
        let mut delivered = 0;
        let mut consume = |rows: &SolutionSeq, _: &mut EvalCtx<'_, RdfDataset>| {
            delivered += 1;
            assert_eq!(rows.schema.len(), 256);
            assert_eq!(rows.rows.len(), 1);
            assert!(
                ledger.live.load(Ordering::Relaxed)
                    >= base + u64::try_from(rows.schema.retained_size_bytes()).unwrap(),
                "the delivered schema remains covered by the query reservation"
            );
            Ok(std::ops::ControlFlow::Continue(()))
        };
        let outcome = crate::eval::eval_yielding(
            &node,
            &mut crate::eval::RowConsumer::new(&mut consume),
            &mut ctx,
        )
        .expect("streamed projection fits its workspace");
        assert_eq!(delivered, 1);
        drop(outcome);
        drop(ctx);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    fn eval_slice<D: DatasetView<Id = purrdf_core::TermId> + Sync>(
        inner: &GraphPattern,
        start: usize,
        length: Option<usize>,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<SolutionSeq, EvalError> {
        eval(
            &GraphPattern::Slice {
                inner: Child::new(inner.clone()),
                start,
                length,
            },
            ctx,
        )
    }

    use purrdf_core::{RdfDataset, RdfDatasetBuilder, RdfLiteral};
    use purrdf_sparql_algebra::{NamedNode, NamedNodePattern, TermPattern, TriplePattern};

    use purrdf_xsd::datatype::XSD_INTEGER as XINT;

    fn ages() -> Arc<RdfDataset> {
        // :a :age 30 ; :b :age 17 ; :c :age 30  (duplicate age 30)
        let mut b = RdfDatasetBuilder::new();
        let age = b.intern_iri("http://ex/age").unwrap();
        for (s, n) in [("a", "30"), ("b", "17"), ("c", "30")] {
            let subj = b.intern_iri(&format!("http://ex/{s}")).unwrap();
            let val = b
                .intern_literal(RdfLiteral {
                    lexical_form: n.to_owned(),
                    datatype: Some(XINT.to_owned()),
                    language: None,
                    direction: None,
                })
                .unwrap();
            b.push_quad(subj, age, val, None).unwrap();
        }
        b.freeze().expect("freeze")
    }

    fn age_bgp() -> GraphPattern {
        GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/age")),
                object: TermPattern::Variable(Variable::new("n")),
            }],
        }
    }

    fn ints(ds: &RdfDataset, seq: &SolutionSeq, var: &str) -> Vec<String> {
        let scratch = crate::scratch::ScratchInterner::default();
        let col = seq.schema.index_of(&Variable::new(var)).unwrap();
        seq.rows
            .iter()
            .filter_map(|r| r[col])
            .map(|t| match scratch.value_of(ds, t) {
                TermValue::Literal { lexical_form, .. } => lexical_form,
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn order_by_ascending_value_space() {
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        let seq = eval_order_by(
            &age_bgp(),
            &[OrderExpression::Asc(Expression::Variable(Variable::new(
                "n",
            )))],
            &mut ctx,
        )
        .expect("order");
        // 17, 30, 30 — numeric (value-space) ascending.
        assert_eq!(ints(&ds, &seq, "n"), vec!["17", "30", "30"]);
    }

    #[test]
    fn order_by_descending() {
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        let seq = eval_order_by(
            &age_bgp(),
            &[OrderExpression::Desc(Expression::Variable(Variable::new(
                "n",
            )))],
            &mut ctx,
        )
        .expect("order");
        assert_eq!(ints(&ds, &seq, "n"), vec!["30", "30", "17"]);
    }

    #[test]
    fn distinct_drops_duplicate_rows() {
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        // Project to ?n only → {30, 17, 30}; DISTINCT → {30, 17}.
        let project = GraphPattern::Project {
            inner: Child::new(age_bgp()),
            variables: vec![Variable::new("n")],
        };
        let seq = eval_distinct(&project, &mut ctx).expect("distinct");
        assert_eq!(seq.len(), 2);
    }

    #[test]
    fn delivered_distinct_seals_native_alternatives_without_an_external_source() {
        use crate::property_fn::{
            AdmittedPfRow, MemoryRelation, PfArgs, PfCursor, PropertyFunction,
        };
        use crate::{BindingPattern, PfArity, PropertyFunctionRegistry, QueryEvidence, Volatility};
        use purrdf_core::evidence::{
            EvidenceRecord, Frame, Information, InformationMap, SearchCompleteness,
        };
        use purrdf_lex::allocation::{Memory, Resident};
        use std::sync::Arc;

        struct Producer(MemoryRelation, EvidenceRecord);
        struct Cursor {
            rows: crate::AdmittedVecIntoIter<AdmittedPfRow>,
            query: QueryEvidence,
            first: Option<crate::RowEvidence>,
        }
        impl PfCursor for Cursor {
            fn carries_row_evidence(&self) -> bool {
                true
            }
            fn next(&mut self) -> Result<Option<Vec<TermValue>>, EvalError> {
                Err(EvalError::WorkspaceUnpriced(
                    "native declared cursor requires envelopes",
                ))
            }
            fn next_admitted(&mut self) -> Result<Option<AdmittedPfRow>, EvalError> {
                let Some(row) = self.rows.next() else {
                    return Ok(None);
                };
                let evidence = if let Some(first) = self.first.take() {
                    first
                } else {
                    self.query.retain(&EvidenceRecord::default())?
                };
                Ok(Some(row.with_evidence(evidence)))
            }
        }
        impl PropertyFunction for Producer {
            fn volatility(&self) -> Volatility {
                self.0.volatility()
            }
            fn arity(&self) -> PfArity {
                self.0.arity()
            }
            fn modes(&self) -> &[BindingPattern] {
                self.0.modes()
            }
            fn rows_per_invocation(&self, mode: BindingPattern) -> u64 {
                self.0.rows_per_invocation(mode)
            }
            fn open<'cursor>(
                &self,
                args: &PfArgs<'_>,
                ceiling: Option<u64>,
            ) -> Result<Box<dyn PfCursor + 'cursor>, EvalError>
            where
                Self: 'cursor,
            {
                self.open_admitted(args, ceiling, crate::WorkspaceCapability::resident())
                    .and_then(crate::WorkspaceCursor::into_resident)
            }
            fn open_admitted<'cursor>(
                &self,
                _args: &PfArgs<'_>,
                ceiling: Option<u64>,
                workspace: crate::WorkspaceCapability,
            ) -> Result<crate::WorkspaceCursor<'cursor>, EvalError>
            where
                Self: 'cursor,
            {
                let mut rows = AdmittedVec::new(&workspace);
                let count = ceiling.map_or(usize::MAX, |limit| {
                    usize::try_from(limit).unwrap_or(usize::MAX)
                });
                for source in self.0.rows().iter().take(count) {
                    rows.push(AdmittedPfRow::from_terms(
                        [
                            workspace.clone_term(&source[0])?,
                            workspace.clone_term(&source[1])?,
                        ]
                        .into_iter(),
                        &workspace,
                    )?)?;
                }
                let query = QueryEvidence::new(&workspace)?;
                let first = query.retain_undecided(&self.1)?;
                crate::WorkspaceCursor::new(
                    Cursor {
                        rows: rows.into_iter(),
                        query,
                        first: Some(first),
                    },
                    &workspace,
                    "native alternatives cursor",
                )
            }
        }
        let dataset = RdfDatasetBuilder::new().freeze().unwrap();
        let mut registry = PropertyFunctionRegistry::new();
        registry.register(
            "https://example.org/declared",
            Arc::new(Producer(
                MemoryRelation::new(
                    1,
                    1,
                    vec![
                        vec![
                            iri("https://example.org/document"),
                            TermValue::simple_literal("needle"),
                        ],
                        vec![
                            iri("https://example.org/document"),
                            TermValue::simple_literal("needle"),
                        ],
                    ],
                )
                .unwrap(),
                EvidenceRecord::from_parts(
                    &InformationMap::uniform(Information::Opposed),
                    SearchCompleteness::Undetermined,
                    &Frame::actual(),
                    &[],
                    &[],
                    &mut Memory::new(&mut Resident),
                )
                .unwrap(),
            )),
        );
        let pattern = GraphPattern::Distinct {
            inner: Child::new(GraphPattern::PropertyFunction(
                purrdf_sparql_algebra::PropertyFunctionCall {
                    iri: "https://example.org/declared".to_owned(),
                    subject_args: vec![TermPattern::Variable(Variable::new("doc"))],
                    object_args: vec![TermPattern::Literal(
                        purrdf_sparql_algebra::Literal::new_simple("needle"),
                    )],
                },
            )),
        };
        for numbered in [false, true] {
            let mut ctx = EvalCtx::new(&dataset).with_property_functions(&registry);
            if numbered {
                ctx.plan = Some(crate::plan::Tree::build(&pattern).handle());
            }
            let mut observed = Vec::new();
            let mut consume = |rows: &SolutionSeq, _: &mut EvalCtx<'_, _>| {
                for row in &rows.rows {
                    observed.push(row.evidence().clone());
                }
                Ok(std::ops::ControlFlow::Break(()))
            };
            crate::eval::eval_yielding(
                &pattern,
                &mut crate::eval::RowConsumer::new(&mut consume),
                &mut ctx,
            )
            .unwrap();
            drop(consume);
            assert_eq!(observed.len(), 1);
            assert!(!observed[0].is_undecided());
            observed[0]
                .with_record(|record| {
                    assert_eq!(record.information().fallback(), Information::Both);
                    assert_eq!(record.completeness(), SearchCompleteness::Complete);
                })
                .unwrap();
        }
        for query in [
            purrdf_sparql_algebra::Query::Construct {
                template: Vec::new(),
                pattern: pattern.clone(),
                dataset: purrdf_sparql_algebra::QueryDataset::default(),
                base_iri: None,
                version: None,
            },
            purrdf_sparql_algebra::Query::Describe {
                targets: vec![NamedNodePattern::NamedNode(
                    NamedNode::new("https://example.org/document").unwrap(),
                )],
                pattern,
                dataset: purrdf_sparql_algebra::QueryDataset::default(),
                base_iri: None,
                version: None,
            },
        ] {
            let mut ctx = EvalCtx::new(&dataset).with_property_functions(&registry);
            assert!(matches!(
                crate::eval::evaluate_query_evaluated(&query, &mut ctx).unwrap(),
                crate::eval::EvaluatedOutcome::Complete(crate::eval::Outcome::Graph(_))
            ));
            let rows = ctx
                .evidence_answer
                .as_ref()
                .expect("original native WHERE receipt");
            assert_eq!(rows.rows.len(), 1);
            rows.rows[0]
                .evidence()
                .with_record(|record| {
                    assert_eq!(record.information().fallback(), Information::Both);
                    assert_eq!(record.completeness(), SearchCompleteness::Complete);
                })
                .unwrap();
        }
    }

    #[test]
    fn slice_offset_and_limit() {
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        let ordered = GraphPattern::OrderBy {
            inner: Child::new(age_bgp()),
            expression: vec![OrderExpression::Asc(Expression::Variable(Variable::new(
                "n",
            )))],
        };
        // OFFSET 1 LIMIT 1 over [17,30,30] → [30].
        let seq = eval_slice(&ordered, 1, Some(1), &mut ctx).expect("slice");
        assert_eq!(ints(&ds, &seq, "n"), vec!["30"]);
    }

    fn order_window_bindings(count: usize) -> String {
        use std::fmt::Write as _;

        let mut bindings = String::new();
        for ordinal in 0..count {
            let key = match ordinal % 10 {
                0 => "UNDEF".to_owned(),
                1 => format!("\"invalid\"^^<{}>", purrdf_xsd::datatype::XSD_INTEGER),
                2 => format!("\"NaN\"^^<{}>", purrdf_xsd::datatype::XSD_DOUBLE),
                3 => format!("\"[1,2]\"^^<{}>", purrdf_cdt::CDT_LIST),
                4 => "<<( <urn:subject> <urn:predicate> <urn:object> )>>".to_owned(),
                5 => "\"text\"@en".to_owned(),
                6 => "<urn:object>".to_owned(),
                7 => format!(
                    "\"{}\"^^<{}>",
                    "9".repeat(50),
                    purrdf_xsd::datatype::XSD_INTEGER
                ),
                _ => (ordinal % 23).to_string(),
            };
            write!(bindings, "({ordinal} {key}) ").unwrap();
        }
        bindings
    }

    #[test]
    fn finite_order_windows_match_full_order_through_select_projections() {
        let dataset = RdfDatasetBuilder::new().freeze().unwrap();
        for count in [256, 4096] {
            let bindings = order_window_bindings(count);
            for (order, width) in [("?key", 1), ("DESC(?key) ?row", 2)] {
                for projection in ["?row ?key", "*"] {
                    let text = format!(
                        "SELECT {projection} WHERE {{ VALUES (?row ?key) {{ {bindings} }} }} ORDER BY {order}"
                    );
                    let query = purrdf_sparql_algebra::SparqlParser::new()
                        .parse_query(&text)
                        .unwrap();
                    let mut reference_context = EvalCtx::new(dataset.as_ref());
                    ORDER_WINDOW_WORK.with(|work| work.set((0, 0, 0)));
                    let reference = eval(query.pattern(), &mut reference_context).unwrap();
                    let reference_work = ORDER_WINDOW_WORK.with(|work| work.replace((0, 0, 0)));
                    assert_eq!(reference_work.0, 0);
                    assert_eq!(reference_work.2, count * width);
                    for (offset, limit) in [
                        (0, 0),
                        (0, 1),
                        (3, 4),
                        (7, 8),
                        (0, count / 8),
                        (count / 8, 3),
                        (count / 2, 3),
                        (count - 7, 3),
                        (count - 2, 4),
                        (0, count / 2),
                        (0, count / 2 + 1),
                        (0, count),
                        (count + 1, 4),
                    ] {
                        let limited = purrdf_sparql_algebra::SparqlParser::new()
                            .parse_query(&format!("{text} LIMIT {limit} OFFSET {offset}"))
                            .unwrap();
                        let mut context = EvalCtx::new(dataset.as_ref());
                        let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
                        let result = eval(limited.pattern(), &mut context).unwrap();
                        let resources = window.close();
                        let work = ORDER_WINDOW_WORK.with(|work| work.replace((0, 0, 0)));
                        let start = offset.min(count);
                        let end = offset.saturating_add(limit).min(count);
                        assert_eq!(
                            &result.rows[..],
                            &reference.rows[start..end],
                            "count={count}, order={order}, projection={projection}, offset={offset}, limit={limit}"
                        );
                        if limit != 0 {
                            assert!((count..=count * width).contains(&work.2));
                            let sparse = matches!((offset, limit), (0, 1) | (3, 4))
                                || (offset == count - 7 && limit == 3);
                            if sparse && width > 1 {
                                assert!(work.2 < count * width, "a losing prefix skips its keys");
                            }
                        }
                        if limit > 0 && offset + limit <= 15 {
                            assert_eq!(work.0, 1, "ordinary SELECT must use its finite window");
                            assert!(
                                work.1 < reference_work.1,
                                "window={work:?}, full={reference_work:?}"
                            );
                        } else if limit == count / 8
                            || limit == count / 2
                            || (offset >= count / 8 && offset < count && limit <= 4)
                        {
                            assert_eq!(work.0, 1, "large offsets must use window selection");
                        } else {
                            assert_eq!(work.0, 0);
                        }
                        eprintln!(
                            "rows={count}, keys={width}, projection={projection}, offset={offset}, limit={limit}, work={work:?}, resources={resources:?}"
                        );
                    }
                }
            }
        }
        // DISTINCT must consume the complete ordered input before slicing;
        // a measuring governor must retain the original full-sort accounting.
        for distinct in ["", "DISTINCT"] {
            let text = format!(
                "SELECT {distinct} ?key WHERE {{ VALUES ?key {{ 3 3 3 3 2 2 2 2 1 1 1 1 0 0 0 0 }} }} ORDER BY ?key"
            );
            let parser = purrdf_sparql_algebra::SparqlParser::new();
            let full = parser.parse_query(&text).unwrap();
            let limited = parser
                .parse_query(&format!("{text} LIMIT 1 OFFSET 1"))
                .unwrap();
            let reference = eval(full.pattern(), &mut EvalCtx::new(dataset.as_ref())).unwrap();
            for governed in [false, true] {
                let mut context = EvalCtx::new(dataset.as_ref());
                if governed {
                    context = context.with_governors(Arc::new(
                        crate::governor::GovernorState::new(&crate::QueryGovernors::METERED),
                    ));
                }
                ORDER_WINDOW_WORK.with(|work| work.set((0, 0, 0)));
                let result = eval(limited.pattern(), &mut context).unwrap();
                assert_eq!(&result.rows[..], &reference.rows[1..2]);
                assert_eq!(
                    ORDER_WINDOW_WORK.with(std::cell::Cell::get).0,
                    usize::from(!governed && distinct.is_empty())
                );
            }
        }
    }

    /// A float rounds 16777217 down to 2^24. Pairwise promotion would tie
    /// that float with two distinct integers and break selection transitivity.
    #[test]
    fn order_window_preserves_exact_numeric_ranks_across_float_precision() {
        use purrdf_core::{SparqlEngine, SparqlRequest, SparqlResult};
        use purrdf_xsd::datatype::{XSD_DOUBLE, XSD_FLOAT, XSD_INTEGER};

        let dataset = RdfDatasetBuilder::new().freeze().unwrap();
        let engine = crate::NativeSparqlEngine::new();
        let text = format!(
            r#"SELECT ?row WHERE {{ VALUES (?row ?key) {{
                (0 16777217) (1 "16777217"^^<{XSD_FLOAT}>) (2 16777216)
                (3 16777216.5) (4 16777217e0) (5 16777218)
                (6 "NaN"^^<{XSD_DOUBLE}>) (7 "INF"^^<{XSD_FLOAT}>)
                (8 "-INF"^^<{XSD_DOUBLE}>) (9 -0e0) (10 0) (11 0.0)
                (12 16777215) (13 16777216.0) (14 16777216e0) (15 16777217.0)
            }} }} ORDER BY ?key"#
        );
        let run = |query: &str| {
            let SparqlResult::Solutions { rows, .. } = engine
                .query(
                    &dataset,
                    SparqlRequest {
                        query,
                        base_iri: None,
                        substitutions: &[],
                    },
                )
                .unwrap()
            else {
                panic!("SELECT must produce solution rows");
            };
            rows
        };
        let reference = run(&text);
        let expected = [8, 9, 10, 11, 12, 1, 2, 13, 14, 3, 0, 4, 15, 5, 7, 6]
            .map(|row| vec![Some(TermValue::typed_literal(row.to_string(), XSD_INTEGER))]);
        assert_eq!(reference, expected);
        for (offset, limit) in [(0, 1), (1, 3), (0, 8), (8, 2), (14, 2)] {
            ORDER_WINDOW_WORK.with(|work| work.set((0, 0, 0)));
            let page = run(&format!("{text} LIMIT {limit} OFFSET {offset}"));
            assert_eq!(page, reference[offset..offset + limit]);
            assert_eq!(ORDER_WINDOW_WORK.with(|work| work.get().0), 1);
        }
    }

    #[test]
    fn order_window_defers_triple_projections_through_the_native_query_entry() {
        use crate::NativeSparqlEngine;
        use purrdf_core::{SparqlEngine, SparqlRequest, SparqlResult};

        let dataset = RdfDatasetBuilder::new().freeze().unwrap();
        let engine = NativeSparqlEngine::new();
        let query = "SELECT ?row WHERE {
            VALUES ?row { 16 15 14 13 12 11 10 9 8 7 6 5 4 3 2 1 }
        } ORDER BY DESC(?row) TRIPLE(<https://example.org/s>, <https://example.org/p>, ?row)
        LIMIT 1";
        ORDER_WINDOW_WORK.with(|work| work.set((0, 0, 0)));
        let result = engine
            .query(
                &dataset,
                SparqlRequest {
                    query,
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .unwrap();
        let SparqlResult::Solutions { rows, .. } = result else {
            panic!("SELECT must produce solution rows");
        };
        assert_eq!(
            rows,
            [vec![Some(TermValue::typed_literal(
                "16",
                purrdf_xsd::datatype::XSD_INTEGER
            ))]]
        );
        let (windows, _, projections) = ORDER_WINDOW_WORK.with(|work| work.replace((0, 0, 0)));
        assert_eq!(windows, 1);
        assert_eq!(
            projections, 17,
            "only the winner needs its triple key projected"
        );
    }

    #[test]
    fn order_window_resumes_exists_before_reading_later_slots() {
        let dataset = RdfDatasetBuilder::new().freeze().unwrap();
        let parser = purrdf_sparql_algebra::SparqlParser::new();
        let text = "SELECT ?row ?key WHERE {
            VALUES (?row ?key) {
                (0 UNDEF) (1 1) (2 2) (3 2) (4 4) (5 4) (6 6) (7 7)
                (8 8) (9 9) (10 10) (11 11) (12 12) (13 13) (14 14) (15 15)
            }
        } ORDER BY DESC(EXISTS { VALUES ?hit { 2 4 } FILTER (?hit = ?key) }) ?key";
        let reference = parser.parse_query(text).unwrap();
        let page = parser
            .parse_query(&format!("{text} LIMIT 2 OFFSET 1"))
            .unwrap();
        let reference = eval(reference.pattern(), &mut EvalCtx::new(dataset.as_ref())).unwrap();
        ORDER_WINDOW_WORK.with(|work| work.set((0, 0, 0)));
        let mut ctx = EvalCtx::new(dataset.as_ref());
        let page = eval(page.pattern(), &mut ctx).unwrap();
        assert_eq!(&page.rows[..], &reference.rows[1..3]);
        // EXISTS puts rows 2, 3, 4 and 5 first. Both execution paths
        // must retain the resumed boolean and the following key.
        for (row, ordinal) in page.rows.iter().zip([3, 4]) {
            assert_eq!(
                ctx.scratch.value_of(dataset.as_ref(), row[0].unwrap()),
                TermValue::integer(ordinal)
            );
        }
        assert_eq!(ORDER_WINDOW_WORK.with(|work| work.replace((0, 0, 0))).0, 1);
    }

    #[test]
    fn order_window_keeps_volatile_key_effects_before_numeric_refusal_and_overflow() {
        use crate::user_fn::{Arity, BoundFunctionRegistry, UserFunctionRegistry};
        use std::sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering as AtomicOrdering},
        };

        let dataset = RdfDatasetBuilder::new().freeze().unwrap();
        let trace = Arc::new(Mutex::new(Vec::new()));
        let refusal_row = Arc::new(AtomicUsize::new(usize::MAX));
        let cancellation_row = Arc::new(AtomicUsize::new(usize::MAX));
        let stop = crate::CancellationFlag::new();
        let mut functions = UserFunctionRegistry::default();
        for (key, iri) in ["urn:order:first", "urn:order:second"]
            .into_iter()
            .enumerate()
        {
            let trace = Arc::clone(&trace);
            let refusal_row = Arc::clone(&refusal_row);
            let cancellation_row = Arc::clone(&cancellation_row);
            let stop = stop.clone();
            let large = "9".repeat(10_000);
            functions.register_native(
                iri,
                Arity::Exact(1),
                Volatility::Volatile,
                Arc::new(move |args| {
                    let TermValue::Literal { lexical_form, .. } = args[0] else {
                        panic!("the VALUES ordinal is an integer");
                    };
                    let row = lexical_form.parse::<usize>().unwrap();
                    trace.lock().unwrap().push((row, key));
                    if key == 1 && row == cancellation_row.load(AtomicOrdering::Relaxed) {
                        stop.cancel();
                    }
                    if key == 1 && row == refusal_row.load(AtomicOrdering::Relaxed) {
                        return Err(EvalError::config("original ORDER key refusal"));
                    }
                    Ok(Some(if key == 0 {
                        TermValue::typed_literal(large.clone(), purrdf_xsd::datatype::XSD_INTEGER)
                    } else {
                        args[0].clone()
                    }))
                }),
            );
        }
        let functions = BoundFunctionRegistry::bound_for_test(functions);
        let values = (0..16)
            .map(|row| row.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let text = format!(
            "SELECT ?row WHERE {{ VALUES ?row {{ {values} }} }} ORDER BY <urn:order:first>(?row) ?row <urn:order:second>(?row)"
        );
        let parse = |suffix: &str| {
            purrdf_sparql_algebra::SparqlParser::new()
                .parse_query(&format!("{text} {suffix}"))
                .unwrap()
        };
        let expected: Vec<_> = (0..16).flat_map(|row| [(row, 0), (row, 1)]).collect();
        let query = parse("LIMIT 1");
        let mut context = EvalCtx::new(dataset.as_ref()).with_user_functions(&functions);
        ORDER_WINDOW_WORK.with(|work| work.set((0, 0, 0)));
        assert_eq!(eval(query.pattern(), &mut context).unwrap().rows.len(), 1);
        assert_eq!(*trace.lock().unwrap(), expected);
        assert_eq!(ORDER_WINDOW_WORK.with(|work| work.replace((0, 0, 0))).0, 1);

        trace.lock().unwrap().clear();
        let governors = crate::QueryGovernors::UNBOUNDED.with_fuel(10_000);
        let state = Arc::new(crate::governor::GovernorState::new(&governors));
        let mut context = EvalCtx::new(dataset.as_ref())
            .with_user_functions(&functions)
            .with_governors(state);
        let result = crate::eval::eval_evaluated(query.pattern(), &mut context).unwrap();
        assert!(matches!(result, Evaluated::Truncated(_)));
        assert_eq!(
            *trace.lock().unwrap(),
            expected,
            "every later key effect precedes numeric admission"
        );

        trace.lock().unwrap().clear();
        let full = parse("");
        let mut reference_context = EvalCtx::new(dataset.as_ref()).with_user_functions(&functions);
        let reference = eval(full.pattern(), &mut reference_context).unwrap();
        trace.lock().unwrap().clear();
        ORDER_WINDOW_WORK.with(|work| work.set((0, 0, 0)));
        let overflow = parse(&format!("LIMIT {} OFFSET 1", usize::MAX));
        let mut context = EvalCtx::new(dataset.as_ref()).with_user_functions(&functions);
        let result = eval(overflow.pattern(), &mut context).unwrap();
        assert_eq!(&result.rows[..], &reference.rows[1..]);
        assert_eq!(ORDER_WINDOW_WORK.with(|work| work.replace((0, 0, 0))).0, 0);
        assert_eq!(*trace.lock().unwrap(), expected);

        refusal_row.store(8, AtomicOrdering::Relaxed);
        let mut original = None;
        for suffix in ["", "LIMIT 1"] {
            trace.lock().unwrap().clear();
            let query = parse(suffix);
            let mut context = EvalCtx::new(dataset.as_ref()).with_user_functions(&functions);
            let error = eval(query.pattern(), &mut context).unwrap_err().to_string();
            assert!(error.contains("original ORDER key refusal"));
            let observed = trace.lock().unwrap().clone();
            assert_eq!(observed, expected[..18]);
            if let Some(original) = &original {
                assert_eq!(&error, original);
            } else {
                original = Some(error);
            }
        }
        refusal_row.store(usize::MAX, AtomicOrdering::Relaxed);
        cancellation_row.store(8, AtomicOrdering::Relaxed);
        trace.lock().unwrap().clear();
        let governors = crate::QueryGovernors::UNBOUNDED.with_stop_signal(Arc::new(stop));
        let mut context = EvalCtx::new(dataset.as_ref())
            .with_user_functions(&functions)
            .with_governors(Arc::new(crate::governor::GovernorState::new(&governors)));
        ORDER_WINDOW_WORK.with(|work| work.set((0, 0, 0)));
        let Evaluated::Truncated(truncation) =
            crate::eval::eval_evaluated(query.pattern(), &mut context).unwrap()
        else {
            panic!("cancellation during an ORDER key must retain its typed stop");
        };
        assert_eq!(
            truncation.tripped(),
            crate::TrippedGovernor::Stopped {
                cause: purrdf_core::StopCause::Cancelled,
            }
        );
        assert_eq!(*trace.lock().unwrap(), expected[..18]);
        assert_eq!(ORDER_WINDOW_WORK.with(std::cell::Cell::get).0, 0);
    }

    #[test]
    fn order_window_selection_compares_heap_partition_and_full_sort_storage() {
        let workspace = crate::WorkspaceCapability::resident();
        for count in [256, 4096, 16_384] {
            let mut random = purrdf_testkit::rng::SplitMix64::new(0x5757_1200);
            let keys: Vec<_> = (0..count).map(|_| random.below_usize(97)).collect();
            let comparisons = std::cell::Cell::new(0usize);
            let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
            let reference = order_permutation(count, &workspace, |left, right| {
                comparisons.set(comparisons.get() + 1);
                Ok(keys[left].cmp(&keys[right]))
            })
            .unwrap();
            let resources = window.close();
            eprintln!(
                "selection=full, rows={count}, comparisons={}, resources={resources:?}",
                comparisons.get()
            );
            for (skip, keep) in [
                (0, 1),
                (0, 8),
                (4, 8),
                (0, count / 8),
                (count / 8 - 3, count / 8),
                (0, count / 2),
                (0, count),
            ] {
                comparisons.set(0);
                let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
                let heap =
                    owners::window_permutation(count, skip..keep, &workspace, |left, right| {
                        comparisons.set(comparisons.get() + 1);
                        Ok(keys[left].cmp(&keys[right]))
                    })
                    .unwrap();
                let resources = window.close();
                assert_eq!(&heap[skip..], &reference[skip..keep]);
                assert!(
                    resources.peak_working_bytes <= (keep * 64 + 4096) as i64,
                    "{resources:?}"
                );
                eprintln!(
                    "selection=heap, rows={count}, skip={skip}, keep={keep}, comparisons={}, resources={resources:?}",
                    comparisons.get()
                );
                drop(heap);

                comparisons.set(0);
                let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
                let partition =
                    owners::window_partition(count, skip..keep, &workspace, |left, right| {
                        comparisons.set(comparisons.get() + 1);
                        Ok(keys[left].cmp(&keys[right]))
                    })
                    .unwrap();
                let resources = window.close();
                assert_eq!(&partition[skip..keep], &reference[skip..keep]);
                eprintln!(
                    "selection=partition, rows={count}, skip={skip}, keep={keep}, comparisons={}, resources={resources:?}",
                    comparisons.get()
                );
            }
        }
        // Comparator failure is returned directly, never interpreted as an
        // introspective fallback or a comparison result.
        for partition in [false, true] {
            let calls = std::cell::Cell::new(0);
            let compare = |_, _| {
                calls.set(calls.get() + 1);
                Err(EvalError::config("original comparison refusal"))
            };
            let result = if partition {
                owners::window_partition(64, 0..4, &workspace, compare)
            } else {
                owners::window_permutation(64, 0..4, &workspace, compare)
            };
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("original comparison refusal")
            );
            assert_eq!(calls.get(), 1);
        }
    }

    #[test]
    fn project_keeps_only_listed_vars_in_order() {
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        let seq = eval_project(&age_bgp(), &[Variable::new("n")], &mut ctx).expect("project");
        assert_eq!(seq.schema.vars(), &[Variable::new("n")]);
        assert_eq!(seq.len(), 3);
    }

    fn typed_ages() -> Arc<RdfDataset> {
        // :a :type :T ; :age 30
        // :b :type :T ; :age 30
        // :c :type :T ; :age 17
        // :d :type :U ; :age 42
        let mut b = RdfDatasetBuilder::new();
        let age = b.intern_iri("http://ex/age").unwrap();
        let ty = b.intern_iri("http://ex/type").unwrap();
        let t = b.intern_iri("http://ex/T").unwrap();
        let u = b.intern_iri("http://ex/U").unwrap();
        for (s, n, g) in [
            ("a", "30", t),
            ("b", "30", t),
            ("c", "17", t),
            ("d", "42", u),
        ] {
            let subj = b.intern_iri(&format!("http://ex/{s}")).unwrap();
            let val = b
                .intern_literal(RdfLiteral {
                    lexical_form: n.to_owned(),
                    datatype: Some(XINT.to_owned()),
                    language: None,
                    direction: None,
                })
                .unwrap();
            b.push_quad(subj, ty, g, None).unwrap();
            b.push_quad(subj, age, val, None).unwrap();
        }
        b.freeze().expect("freeze")
    }

    fn typed_age_bgp() -> GraphPattern {
        GraphPattern::Bgp {
            patterns: vec![
                TriplePattern {
                    subject: TermPattern::Variable(Variable::new("s")),
                    predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(
                        "http://ex/type",
                    )),
                    object: TermPattern::Variable(Variable::new("t")),
                },
                TriplePattern {
                    subject: TermPattern::Variable(Variable::new("s")),
                    predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(
                        "http://ex/age",
                    )),
                    object: TermPattern::Variable(Variable::new("n")),
                },
            ],
        }
    }

    #[test]
    fn distinct_and_grouped_aliases_preserve_unbound_cells_across_spills() {
        use purrdf_core::{SparqlEngine, SparqlRequest, SparqlResult};
        let dataset = RdfDatasetBuilder::new().freeze().unwrap();
        let engine = crate::NativeSparqlEngine::new();
        let run = |projection: &str, tail: &str| {
            let query = format!(
                "SELECT {projection} ?v ?a ?b ?c ?d WHERE {{
                    VALUES ?v {{ 3 3 UNDEF 3 UNDEF }}
                    BIND(?v AS ?a) BIND(?a AS ?b) BIND(?b AS ?c) BIND(?c AS ?d)
                }} {tail}"
            );
            let SparqlResult::Solutions { rows, .. } = engine
                .query(
                    &dataset,
                    SparqlRequest {
                        query: &query,
                        base_iri: None,
                        substitutions: &[],
                    },
                )
                .unwrap()
            else {
                panic!("SELECT solutions")
            };
            rows
        };
        let three = Some(TermValue::integer(3));
        let bound = vec![three.clone(); 5];
        let missing = vec![None; 5];
        for modifier in ["DISTINCT", "REDUCED"] {
            assert_eq!(run(modifier, ""), [bound.clone(), missing.clone()]);
        }
        let groups = run(
            "(COUNT(*) AS ?n)",
            "GROUP BY ?v ?a ?b ?c ?d ORDER BY DESC(?n)",
        );
        assert_eq!(
            groups,
            [
                [vec![three], bound].concat(),
                [vec![Some(TermValue::integer(2))], missing].concat()
            ]
        );
    }

    #[test]
    fn order_window_count_bound_and_distinct_arguments_preserve_bag_multiplicity() {
        use purrdf_core::{SparqlEngine, SparqlRequest, SparqlResult};
        let dataset = RdfDatasetBuilder::new().freeze().unwrap();
        let engine = crate::NativeSparqlEngine::new();
        let input = "(0 1) (0 1) (0 2) (0 UNDEF) (1 UNDEF) ".repeat(512);
        let query = format!(
            "SELECT ?g (COUNT(?v) AS ?all) (COUNT(DISTINCT ?v) AS ?unique)
             WHERE {{ VALUES (?g ?v) {{ {input} }} }} GROUP BY ?g ORDER BY ?g LIMIT 2"
        );
        let run = || {
            let SparqlResult::Solutions { rows, .. } = engine
                .query(
                    &dataset,
                    SparqlRequest {
                        query: &query,
                        base_iri: None,
                        substitutions: &[],
                    },
                )
                .unwrap()
            else {
                panic!("SELECT must produce solution rows");
            };
            rows
        };
        drop(run());
        let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
        let answer = run();
        let stats = window.close();
        eprintln!("count bound and distinct {stats:?}");
        assert_eq!(
            answer,
            [[0, 1536, 2], [1, 0, 0]]
                .map(|row| { row.map(|value| Some(TermValue::integer(value))).to_vec() })
        );
    }

    #[test]
    fn group_by_with_count() {
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        // GROUP BY ?n COUNT(*) — group by age: {30→2, 17→1}.
        let group = GraphPattern::Group {
            inner: Child::new(age_bgp()),
            variables: vec![Variable::new("n")],
            aggregates: vec![(
                Variable::new("c"),
                AggregateExpression::new(
                    AggregateFunction::Count,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("group");
        assert_eq!(seq.len(), 2);
        let ncol = seq.schema.index_of(&Variable::new("n")).unwrap();
        let ccol = seq.schema.index_of(&Variable::new("c")).unwrap();
        let scratch = crate::scratch::ScratchInterner::default();
        let mut pairs: Vec<(String, String)> = seq
            .rows
            .iter()
            .map(|r| {
                let n = match scratch.value_of(&ds, r[ncol].unwrap()) {
                    TermValue::Literal { lexical_form, .. } => lexical_form,
                    o => format!("{o:?}"),
                };
                // The count is a computed term — resolve via the eval scratch.
                let c = match ctx.scratch.value_of(&ds, r[ccol].unwrap()) {
                    TermValue::Literal { lexical_form, .. } => lexical_form,
                    o => format!("{o:?}"),
                };
                (n, c)
            })
            .collect();
        pairs.sort();
        assert_eq!(
            pairs,
            vec![
                ("17".to_owned(), "1".to_owned()),
                ("30".to_owned(), "2".to_owned())
            ]
        );
    }

    #[test]
    fn group_by_with_count_distinct() {
        // GROUP BY ?t COUNT(DISTINCT ?n) — T has ages {30,30,17} → 2 distinct,
        // U has ages {42} → 1.
        let ds = typed_ages();
        let mut ctx = EvalCtx::new(&ds);
        let group = GraphPattern::Group {
            inner: Child::new(typed_age_bgp()),
            variables: vec![Variable::new("t")],
            aggregates: vec![(
                Variable::new("c"),
                AggregateExpression::new(
                    AggregateFunction::Count,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    true,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("group");
        assert_eq!(seq.len(), 2);
        let tcol = seq.schema.index_of(&Variable::new("t")).unwrap();
        let ccol = seq.schema.index_of(&Variable::new("c")).unwrap();
        let scratch = crate::scratch::ScratchInterner::default();
        let mut pairs: Vec<(String, String)> = seq
            .rows
            .iter()
            .map(|r| {
                let t = match scratch.value_of(&ds, r[tcol].unwrap()) {
                    TermValue::Iri(iri) => iri,
                    o => format!("{o:?}"),
                };
                let c = match ctx.scratch.value_of(&ds, r[ccol].unwrap()) {
                    TermValue::Literal { lexical_form, .. } => lexical_form,
                    o => format!("{o:?}"),
                };
                (t, c)
            })
            .collect();
        pairs.sort();
        assert_eq!(
            pairs,
            vec![
                ("http://ex/T".to_owned(), "2".to_owned()),
                ("http://ex/U".to_owned(), "1".to_owned())
            ]
        );
    }

    #[test]
    fn count_star_over_empty_is_one_group_zero() {
        // No GROUP BY, COUNT(*) over an empty result → one row binding 0.
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        // A BGP that matches nothing.
        let empty_bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/none")),
                object: TermPattern::Variable(Variable::new("o")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(empty_bgp),
            variables: vec![],
            aggregates: vec![(
                Variable::new("c"),
                AggregateExpression::new(
                    AggregateFunction::Count,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("group");
        assert_eq!(seq.len(), 1);
        let ccol = seq.schema.index_of(&Variable::new("c")).unwrap();
        let c = match ctx.scratch.value_of(&ds, seq.rows[0][ccol].unwrap()) {
            TermValue::Literal { lexical_form, .. } => lexical_form,
            o => format!("{o:?}"),
        };
        assert_eq!(c, "0");
    }

    #[test]
    fn native_group_keeps_whole_search_for_empty_and_found_members() {
        use purrdf_core::evidence::{
            AggregateBound, EvidenceRecord, Frame, InformationMap, SearchCompleteness,
            aggregate_column_identity,
        };
        use purrdf_lex::allocation::{Memory, Resident};
        let dataset = ages();
        let ctx = EvalCtx::new(&dataset);
        let query = crate::QueryEvidence::new(&ctx.growth).unwrap();
        let search = query
            .retain(
                &EvidenceRecord::from_parts(
                    &InformationMap::default(),
                    SearchCompleteness::Undetermined,
                    &Frame::actual(),
                    &[],
                    &[],
                    &mut Memory::new(&mut Resident),
                )
                .unwrap(),
            )
            .unwrap();
        let aggregates = [(
            Variable::new("count"),
            AggregateExpression::new(
                AggregateFunction::Count,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                false,
            )
            .unwrap(),
        )];
        for count in [0, 1] {
            let mut rows = RowsBuilder::new(&ctx.growth);
            for _ in 0..count {
                rows.push_row(
                    RetainedRow::from_cells(0, std::iter::empty(), &ctx.growth)
                        .unwrap()
                        .with_evidence(
                            query.retain(&EvidenceRecord::default()).unwrap(),
                            &ctx.growth,
                        )
                        .unwrap(),
                )
                .unwrap();
            }
            let mut rows = rows.finish().unwrap();
            rows.retain_search_evidence(search.clone());
            let members: Vec<_> = (0..count).collect();
            let retained = group_evidence(&members, &rows, &ctx).unwrap();
            let aggregate = aggregate_evidence(&retained, &aggregates, &ctx).unwrap();
            drop(rows);
            aggregate
                .with_record(|record| {
                    assert_eq!(record.completeness(), SearchCompleteness::Undetermined);
                    assert_eq!(
                        record.aggregate_bounds(),
                        &[(aggregate_column_identity("count"), AggregateBound::Lower)]
                    );
                })
                .unwrap();
        }
    }

    #[test]
    fn native_groups_from_ownerless_search_share_the_original_query() {
        use purrdf_core::evidence::{
            AggregateBound, EvidenceCombination, aggregate_column_identity,
        };
        let dataset = ages();
        let context = EvalCtx::new(&dataset);
        let search = crate::RowEvidence::default().with_unclosed_search(true);
        let aggregates = [(
            Variable::new("count"),
            AggregateExpression::new(
                AggregateFunction::Count,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                false,
            )
            .unwrap(),
        )];
        let mut combined = crate::RowEvidence::default();
        for count in [0, 1, 2] {
            let mut rows = RowsBuilder::new(&context.growth);
            for _ in 0..count {
                rows.push_row(
                    RetainedRow::from_cells(0, std::iter::empty(), &context.growth).unwrap(),
                )
                .unwrap();
            }
            let mut rows = rows.finish().unwrap();
            rows.retain_search_evidence(search.clone());
            let members: Vec<_> = (0..count).collect();
            let evidence = group_evidence(&members, &rows, &context).unwrap();
            let aggregate = aggregate_evidence(&evidence, &aggregates, &context).unwrap();
            assert!(!aggregate.permits_closed_absence());
            aggregate
                .with_record(|record| {
                    assert_eq!(
                        record.aggregate_bounds(),
                        &[(aggregate_column_identity("count"), AggregateBound::Lower)]
                    );
                })
                .unwrap();
            combined = combined
                .combine(&aggregate, EvidenceCombination::Alternatives)
                .unwrap();
        }
        // An already admitted native owner survives a child even without a
        // registry: original row/search carriers can reach the grouped path.
        let worker = context.fork_copy_for_test().unwrap();
        let next = aggregate_evidence(&search, &aggregates, &worker).unwrap();
        drop(worker);
        drop(context);
        assert!(
            combined
                .combine(&next, EvidenceCombination::Alternatives)
                .is_ok()
        );
    }

    #[test]
    fn group_min() {
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        // MIN(?n) over the whole input → 17.
        let group_min = GraphPattern::Group {
            inner: Child::new(age_bgp()),
            variables: vec![],
            aggregates: vec![(
                Variable::new("m"),
                AggregateExpression::new(
                    AggregateFunction::Min,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group_min, &mut ctx).expect("min");
        let mcol = seq.schema.index_of(&Variable::new("m")).unwrap();
        let m = match ctx.scratch.value_of(&ds, seq.rows[0][mcol].unwrap()) {
            TermValue::Literal { lexical_form, .. } => lexical_form,
            o => format!("{o:?}"),
        };
        assert_eq!(m, "17");
    }

    /// Helper: resolve an aggregate column via the eval scratch.
    fn agg_lex(
        ds: &Arc<RdfDataset>,
        ctx: &EvalCtx<'_, Arc<RdfDataset>>,
        seq: &SolutionSeq,
        var: &str,
    ) -> String {
        let col = seq.schema.index_of(&Variable::new(var)).unwrap();
        match ctx.scratch.value_of(ds, seq.rows[0][col].unwrap()) {
            TermValue::Literal { lexical_form, .. } => lexical_form,
            o => format!("{o:?}"),
        }
    }

    #[test]
    fn sum_integers() {
        // SUM(?n) over {30, 17, 30} → 77.
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        let group = GraphPattern::Group {
            inner: Child::new(age_bgp()),
            variables: vec![],
            aggregates: vec![(
                Variable::new("s"),
                AggregateExpression::new(
                    AggregateFunction::Sum,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("sum");
        assert_eq!(agg_lex(&ds, &ctx, &seq, "s"), "77");
    }

    #[test]
    fn sum_with_decimal() {
        // Dataset: {1^^xsd:integer, 0.5^^xsd:decimal} → SUM = 1.5 (decimal).
        use purrdf_core::{RdfDatasetBuilder, RdfLiteral};
        use purrdf_xsd::datatype::XSD_DECIMAL as XDEC;
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://ex/v").unwrap();
        for (s, lex, dt) in [("a", "1", XINT), ("b", "0.5", XDEC)] {
            let subj = b.intern_iri(&format!("http://ex/{s}")).unwrap();
            let val = b
                .intern_literal(RdfLiteral {
                    lexical_form: lex.to_owned(),
                    datatype: Some(dt.to_owned()),
                    language: None,
                    direction: None,
                })
                .unwrap();
            b.push_quad(subj, p, val, None).unwrap();
        }
        let ds = b.freeze().expect("freeze");
        let mut ctx = EvalCtx::new(&ds);
        let bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/v")),
                object: TermPattern::Variable(Variable::new("n")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(bgp),
            variables: vec![],
            aggregates: vec![(
                Variable::new("s"),
                AggregateExpression::new(
                    AggregateFunction::Sum,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("sum decimal");
        let result = agg_lex(&ds, &ctx, &seq, "s");
        assert!(
            result.starts_with("1.5"),
            "SUM(1, 0.5) should be 1.5…, got {result}"
        );
    }

    #[test]
    fn sum_empty_group_is_zero() {
        // SUM over an empty group with no GROUP BY → one row with 0^^xsd:integer.
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        let empty_bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/none")),
                object: TermPattern::Variable(Variable::new("n")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(empty_bgp),
            variables: vec![],
            aggregates: vec![(
                Variable::new("s"),
                AggregateExpression::new(
                    AggregateFunction::Sum,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("sum empty");
        assert_eq!(agg_lex(&ds, &ctx, &seq, "s"), "0");
    }

    #[test]
    fn sum_non_numeric_is_unbound() {
        // SUM over a string value → unbound (Ok(None) in the aggregate output).
        use purrdf_core::{RdfDatasetBuilder, RdfLiteral};
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://ex/label").unwrap();
        let subj = b.intern_iri("http://ex/x").unwrap();
        let val = b.intern_literal(RdfLiteral::simple("hello")).unwrap();
        b.push_quad(subj, p, val, None).unwrap();
        let ds = b.freeze().expect("freeze");
        let mut ctx = EvalCtx::new(&ds);
        let bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/label")),
                object: TermPattern::Variable(Variable::new("n")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(bgp),
            variables: vec![],
            aggregates: vec![(
                Variable::new("agg"),
                AggregateExpression::new(
                    AggregateFunction::Sum,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("sum non-numeric");
        assert_eq!(seq.len(), 1);
        let col = seq.schema.index_of(&Variable::new("agg")).unwrap();
        // Non-numeric → unbound (None).
        assert!(
            seq.rows[0][col].is_none(),
            "SUM of non-numeric must be unbound"
        );
    }

    #[test]
    fn avg_integers() {
        // AVG(?n) over {2, 4} → 3.0 (decimal, NOT integer).
        use purrdf_core::{RdfDatasetBuilder, RdfLiteral};
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://ex/v").unwrap();
        for (s, n) in [("a", "2"), ("b", "4")] {
            let subj = b.intern_iri(&format!("http://ex/{s}")).unwrap();
            let val = b
                .intern_literal(RdfLiteral {
                    lexical_form: n.to_owned(),
                    datatype: Some(XINT.to_owned()),
                    language: None,
                    direction: None,
                })
                .unwrap();
            b.push_quad(subj, p, val, None).unwrap();
        }
        let ds = b.freeze().expect("freeze");
        let mut ctx = EvalCtx::new(&ds);
        let bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/v")),
                object: TermPattern::Variable(Variable::new("n")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(bgp),
            variables: vec![],
            aggregates: vec![(
                Variable::new("avg"),
                AggregateExpression::new(
                    AggregateFunction::Avg,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("avg");
        let result = agg_lex(&ds, &ctx, &seq, "avg");
        // AVG(2, 4) = 6 / 2 = 3 — result is decimal (integer ÷ integer → decimal),
        // spelled with its point like every computed whole decimal.
        assert_eq!(result, "3.0", "AVG(2,4) should be 3.0, got {result}");
    }

    #[test]
    fn avg_empty_group_is_zero() {
        // AVG over an empty group → 0^^xsd:integer.
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        let empty_bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/none")),
                object: TermPattern::Variable(Variable::new("n")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(empty_bgp),
            variables: vec![],
            aggregates: vec![(
                Variable::new("avg"),
                AggregateExpression::new(
                    AggregateFunction::Avg,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("avg empty");
        assert_eq!(agg_lex(&ds, &ctx, &seq, "avg"), "0");
    }

    #[test]
    fn sum_group_by_integration() {
        // GROUP BY ?s, SUM(?n) per group: dataset has two subjects each with two values.
        use purrdf_core::{RdfDatasetBuilder, RdfLiteral};
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://ex/score").unwrap();
        // :alice → 10, 20 ; :bob → 5, 15
        for (s, vals) in [("alice", vec!["10", "20"]), ("bob", vec!["5", "15"])] {
            for v in vals {
                let subj = b.intern_iri(&format!("http://ex/{s}")).unwrap();
                let val = b
                    .intern_literal(RdfLiteral {
                        lexical_form: v.to_owned(),
                        datatype: Some(XINT.to_owned()),
                        language: None,
                        direction: None,
                    })
                    .unwrap();
                b.push_quad(subj, p, val, None).unwrap();
            }
        }
        let ds = b.freeze().expect("freeze");
        let mut ctx = EvalCtx::new(&ds);
        let bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("who")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/score")),
                object: TermPattern::Variable(Variable::new("n")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(bgp),
            variables: vec![Variable::new("who")],
            aggregates: vec![(
                Variable::new("total"),
                AggregateExpression::new(
                    AggregateFunction::Sum,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("group sum");
        assert_eq!(seq.len(), 2);
        let who_col = seq.schema.index_of(&Variable::new("who")).unwrap();
        let total_col = seq.schema.index_of(&Variable::new("total")).unwrap();
        let scratch = crate::scratch::ScratchInterner::default();
        let mut pairs: Vec<(String, String)> = seq
            .rows
            .iter()
            .map(|r| {
                let who = match scratch.value_of(&ds, r[who_col].unwrap()) {
                    TermValue::Iri(iri) => iri.split('/').next_back().unwrap_or("").to_owned(),
                    o => format!("{o:?}"),
                };
                let total = match ctx.scratch.value_of(&ds, r[total_col].unwrap()) {
                    TermValue::Literal { lexical_form, .. } => lexical_form,
                    o => format!("{o:?}"),
                };
                (who, total)
            })
            .collect();
        pairs.sort();
        assert_eq!(
            pairs,
            vec![
                ("alice".to_owned(), "30".to_owned()),
                ("bob".to_owned(), "20".to_owned()),
            ]
        );
    }

    /// Build a single-group `SUM(?n)`/`AVG(?n)` dataset from `(subject-suffix,
    /// lexical, datatype-iri)` triples on `ex:v`, in the given ROW order (insertion
    /// order — the BGP scan visits rows in exactly this order, so callers proving
    /// row-order independence pass the SAME multiset in different orders).
    fn numeric_fold_dataset(values: &[(&str, &str, &str)]) -> Arc<RdfDataset> {
        use purrdf_core::RdfLiteral;
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://ex/v").unwrap();
        for (s, lex, dt) in values {
            let subj = b.intern_iri(&format!("http://ex/{s}")).unwrap();
            let val = b
                .intern_literal(RdfLiteral {
                    lexical_form: (*lex).to_owned(),
                    datatype: Some((*dt).to_owned()),
                    language: None,
                    direction: None,
                })
                .unwrap();
            b.push_quad(subj, p, val, None).unwrap();
        }
        b.freeze().expect("freeze")
    }

    /// Evaluate a bare (no `GROUP BY`) `function(?n)` over `ex:v` and return the
    /// result variable's lexical form, or `None` if unbound. A thin lexical-only
    /// projection of [`eval_numeric_fold_term`], which does the actual BGP +
    /// `Group` evaluation and additionally returns the result's datatype IRI.
    fn eval_numeric_fold(ds: &Arc<RdfDataset>, function: AggregateFunction) -> Option<String> {
        eval_numeric_fold_term(ds, function).map(|(lexical_form, _datatype)| lexical_form)
    }

    /// The exact reproduction from the reported gap: `SUM` over
    /// `{i128::MAX, 1, -i128::MAX}` must answer `"1"^^xsd:integer`, not unbound —
    /// the running total visits `i128::MAX` (fits) then `i128::MAX + 1` (does NOT
    /// fit `i128`) along the way, but the true mathematical total is a perfectly
    /// ordinary, representable `xsd:integer`. Checked in three different row
    /// orders (the multiset is identical; only insertion order — hence fold
    /// order — differs), proving the fix is not an artifact of one particular
    /// order visiting the overflow at a convenient moment.
    #[test]
    fn sum_overflow_cancelling_values_answers_exact_total() {
        let max = i128::MAX.to_string();
        let neg_max = format!("-{max}");
        let orders: [[(&str, &str, &str); 3]; 3] = [
            [("a", &max, XINT), ("b", "1", XINT), ("c", &neg_max, XINT)],
            [("c", &neg_max, XINT), ("a", &max, XINT), ("b", "1", XINT)],
            [("b", "1", XINT), ("c", &neg_max, XINT), ("a", &max, XINT)],
        ];
        for order in &orders {
            let ds = numeric_fold_dataset(order);
            let result = eval_numeric_fold(&ds, AggregateFunction::Sum);
            assert_eq!(
                result.as_deref(),
                Some("1"),
                "SUM over {{i128::MAX, 1, -i128::MAX}} must be exact regardless of row \
                 order, got {result:?} for order {order:?}"
            );
        }
    }

    /// `AVG` over the same reproduction data as
    /// [`sum_overflow_cancelling_values_answers_exact_total`] must be exact too:
    /// the running SUM no longer poisons on the intermediate overflow, so `AVG`
    /// reaches its ordinary `numeric_div(sum, count)` finish exactly as it would
    /// for any other 3-row group. The expected value is computed through the
    /// SAME `numeric_div` the fold itself calls, so this pins "AVG uses the exact
    /// sum" rather than hand-duplicating `numeric_div`'s truncation behavior.
    #[test]
    fn avg_overflow_cancelling_values_is_exact() {
        let max = i128::MAX.to_string();
        let neg_max = format!("-{max}");
        let ds =
            numeric_fold_dataset(&[("a", &max, XINT), ("b", "1", XINT), ("c", &neg_max, XINT)]);
        let result = eval_numeric_fold(&ds, AggregateFunction::Avg);
        let one = XsdValue::Integer {
            value: purrdf_xsd::exact::Integer::ONE,
            datatype: XsdDatatype::Integer,
        };
        let three = XsdValue::Integer {
            value: purrdf_xsd::exact::Integer::from_i128(3),
            datatype: XsdDatatype::Integer,
        };
        let expected = numeric_div(&one, &three).expect("1/3").canonical_lexical();
        assert_eq!(result.as_deref(), Some(expected.as_str()));
    }

    /// A total that genuinely exceeds `i128` (not merely visits an out-of-range
    /// INTERMEDIATE, but is truly wider than `i128` itself) must still answer
    /// exactly: `SUM({i128::MAX, i128::MAX})` = `2 × i128::MAX`, an entirely
    /// ordinary `xsd:integer` no `i128` field can hold, rendered from
    /// [`BigInt::to_decimal_string`] directly.
    #[test]
    fn sum_overflow_exceeding_i128_answers_exact_total() {
        let max = i128::MAX.to_string();
        let ds = numeric_fold_dataset(&[("a", &max, XINT), ("b", &max, XINT)]);
        let result = eval_numeric_fold(&ds, AggregateFunction::Sum);
        assert_eq!(
            result.as_deref(),
            Some("340282366920938463463374607431768211454"),
            "2 * i128::MAX must answer exactly, not unbound"
        );
    }

    /// `AVG` over a total that exceeds `i128` must answer through the exact
    /// numeric division home rather than go unbound.
    /// `AVG({i128::MAX, i128::MAX})` = `i128::MAX` exactly (the two `i128::MAX`
    /// values sum to `2 × i128::MAX`, divided by a count of 2) — the same shape
    /// [`sum_overflow_exceeding_i128_answers_exact_total`] pins for `SUM`. This
    /// is the exact fixture `(i128::MAX + i128::MAX) / 2 == i128::MAX`.
    /// The historical bounded representation rejected its scale-18 coefficient
    /// even though the value itself is an ordinary integer.
    #[test]
    fn avg_overflow_exceeding_i128_answers_exact_total() {
        let max = i128::MAX.to_string();
        let ds = numeric_fold_dataset(&[("a", &max, XINT), ("b", &max, XINT)]);
        let result = eval_numeric_fold(&ds, AggregateFunction::Avg);
        assert_eq!(
            result.as_deref(),
            Some(format!("{max}.0").as_str()),
            "AVG({{i128::MAX, i128::MAX}}) must answer i128::MAX exactly, not unbound"
        );
    }

    /// `xsd:double`'s IEEE semantics are untouched by the `AVG` lexical-text
    /// fallback: an overflowing double running total still saturates to IEEE
    /// infinity divided by the row count, which is still infinity — the
    /// spec-correct IEEE answer, never routed through the integer/`BigInt` path
    /// at all (`NumericFold::Ok`, not `NumericFold::Int` — see `finish_avg`
    /// above in this module).
    #[test]
    fn avg_double_overflow_is_ieee_infinity_not_poisoned_or_exact() {
        use purrdf_xsd::datatype::XSD_DOUBLE as XDOUBLE;
        let huge = format!("{:e}", f64::MAX);
        let ds = numeric_fold_dataset(&[("a", &huge, XDOUBLE), ("b", &huge, XDOUBLE)]);
        let result = eval_numeric_fold(&ds, AggregateFunction::Avg);
        assert_eq!(result.as_deref(), Some("INF"));
    }

    /// `NaN` still propagates through a `double` `AVG`, per IEEE 754 — identical
    /// to [`sum_double_nan_propagates`], unaffected by the lexical-text fallback
    /// (which only ever fires for the pure-integer `NumericFold::Int` case).
    #[test]
    fn avg_double_nan_propagates() {
        use purrdf_xsd::datatype::XSD_DOUBLE as XDOUBLE;
        let ds = numeric_fold_dataset(&[("a", "NaN", XDOUBLE), ("b", "5.0", XDOUBLE)]);
        let result = eval_numeric_fold(&ds, AggregateFunction::Avg);
        assert_eq!(result.as_deref(), Some("NaN"));
    }

    /// Once a pure-integer running sum has escaped `i128` (see
    /// [`sum_overflow_exceeding_i128_answers_exact_total`]), a `float`/`double`
    /// value joining the group must still promote the fold rather than poison
    /// it — `float`/`double` are IEEE and never exact regardless of magnitude, so
    /// there is no representability question the way there is for `decimal`
    /// (see the next test). The result is `xsd:double` (Double is the higher
    /// promotion tier once it appears), finite (`2 × i128::MAX ≈ 3.4e38` is far
    /// below `f64::MAX ≈ 1.8e308`).
    #[test]
    fn sum_overflow_then_double_promotes_without_poisoning() {
        use purrdf_xsd::datatype::XSD_DOUBLE as XDOUBLE;
        let max = i128::MAX.to_string();
        let ds =
            numeric_fold_dataset(&[("a", &max, XINT), ("b", &max, XINT), ("c", "0.0", XDOUBLE)]);
        let result = eval_numeric_fold(&ds, AggregateFunction::Sum);
        let value = result
            .expect("must not be poisoned")
            .parse::<f64>()
            .expect("a double lexical");
        assert!(value.is_finite());
        let expected = 2.0_f64 * (i128::MAX as f64);
        assert!((value - expected).abs() / expected < 1e-9);
    }

    /// Once a pure-integer running sum has escaped `i128`, a `decimal` value
    /// joining the group keeps the sum exact: `xsd:decimal`'s value space is
    /// unbounded, so the total is the exact decimal, held past the bounded
    /// variant, and it reads back as the same value.
    #[test]
    fn sum_overflow_then_decimal_stays_exact() {
        use purrdf_xsd::datatype::XSD_DECIMAL as XDEC;
        let max = i128::MAX.to_string();
        let ds = numeric_fold_dataset(&[("a", &max, XINT), ("b", &max, XINT), ("c", "0.5", XDEC)]);
        let result = eval_numeric_fold(&ds, AggregateFunction::Sum);
        let expected = "340282366920938463463374607431768211454.5";
        assert_eq!(result.as_deref(), Some(expected));
        let read_back = purrdf_xsd::parse(expected, XsdDatatype::Decimal).expect("a decimal");
        assert!(
            matches!(read_back, XsdValue::Decimal(ref value) if value.unscaled().as_i128().is_none()),
            "{read_back:?}"
        );
        // Neighbour: inside the bounded variant the same fold is a bounded decimal.
        let ds = numeric_fold_dataset(&[("a", "1", XINT), ("b", "2", XINT), ("c", "0.5", XDEC)]);
        assert_eq!(
            eval_numeric_fold(&ds, AggregateFunction::Sum).as_deref(),
            Some("3.5")
        );
    }

    /// `xsd:double`'s IEEE semantics are untouched by the integer-accumulator
    /// fix: an overflowing double `SUM` still saturates to IEEE infinity — the
    /// spec-correct IEEE answer — rather than becoming exact the way the integer
    /// tower now is. Mirrors `f64::MAX + f64::MAX == f64::INFINITY`.
    #[test]
    fn sum_double_overflow_is_ieee_infinity_not_poisoned_or_exact() {
        use purrdf_xsd::datatype::XSD_DOUBLE as XDOUBLE;
        let huge = format!("{:e}", f64::MAX);
        let ds = numeric_fold_dataset(&[("a", &huge, XDOUBLE), ("b", &huge, XDOUBLE)]);
        let result = eval_numeric_fold(&ds, AggregateFunction::Sum);
        assert_eq!(result.as_deref(), Some("INF"));
    }

    /// `NaN` still propagates through a `double` `SUM`, per IEEE 754 — a `NaN`
    /// operand poisons every subsequent IEEE add, and `NaN`'s canonical
    /// `xsd:double` lexical form is `"NaN"`, never unbound.
    #[test]
    fn sum_double_nan_propagates() {
        use purrdf_xsd::datatype::XSD_DOUBLE as XDOUBLE;
        let ds = numeric_fold_dataset(&[("a", "NaN", XDOUBLE), ("b", "5.0", XDOUBLE)]);
        let result = eval_numeric_fold(&ds, AggregateFunction::Sum);
        assert_eq!(result.as_deref(), Some("NaN"));
    }

    /// Mixed-type promotion is unchanged by the integer-accumulator fix: an
    /// `xsd:integer` `SUM`'d with an `xsd:float` still promotes to `xsd:float`
    /// (the same tier `numeric_add` always promoted mixed integer/float pairs
    /// to), whether or not the integer running total ever left `i128` along the
    /// way.
    #[test]
    fn sum_mixed_integer_and_float_promotes_to_float_as_before() {
        use purrdf_xsd::datatype::XSD_FLOAT as XFLOAT;
        let ds = numeric_fold_dataset(&[("a", "40", XINT), ("b", "2.5", XFLOAT)]);
        let result = eval_numeric_fold(&ds, AggregateFunction::Sum);
        assert_eq!(result.as_deref(), Some("4.25E1"));
    }

    /// The same overflow-cancelling total from
    /// [`sum_overflow_cancelling_values_answers_exact_total`], but folded across
    /// a genuinely large group (well above `crate::parallel::PARALLEL_MIN_ROWS`)
    /// on pools of 1, 2, 8, and 32 workers — the multi-thread-pool harness
    /// pattern from `tests/governor_correctness.rs`'s
    /// `filter_exists_fuel_is_invariant_under_worker_count`. Chunk PLANNING is
    /// already a pure function of row count, never of `purrdf_par::current_num_threads()`
    /// (see `crate::parallel::aggregate_chunk_size_for`), so this does not probe a
    /// different chunk boundary per pool; it proves the `BigInt` accumulation
    /// itself is race-free and produces the identical exact answer however many
    /// OS threads actually execute the (fixed) chunk plan concurrently.
    #[test]
    fn sum_overflow_agrees_across_thread_pool_sizes() {
        const ROWS: usize = 2000;
        let max = i128::MAX.to_string();
        let neg_max = format!("-{max}");
        let mut values: Vec<(String, String, &str)> = Vec::with_capacity(ROWS);
        values.push(("r0".to_owned(), max, XINT));
        values.push(("r1".to_owned(), neg_max, XINT));
        for i in 2..ROWS {
            values.push((format!("r{i}"), "1".to_owned(), XINT));
        }
        let borrowed: Vec<(&str, &str, &str)> = values
            .iter()
            .map(|(s, lex, dt)| (s.as_str(), lex.as_str(), *dt))
            .collect();
        let ds = numeric_fold_dataset(&borrowed);
        // 1998 rows of `1` plus the cancelling MAX/-MAX pair.
        let expected = (ROWS - 2).to_string();

        let sequential = {
            let _guard = crate::parallel::force_parallel_for_test(false);
            eval_numeric_fold(&ds, AggregateFunction::Sum)
        };
        assert_eq!(sequential.as_deref(), Some(expected.as_str()));

        for threads in [1_usize, 2, 8, 32] {
            let pool = purrdf_par::Pool::builder()
                .threads(threads)
                .build()
                .expect("building a fixed-size pool");
            let observed = pool
                .install(|| {
                    assert_eq!(purrdf_par::current_num_threads(), threads);
                    let _guard = crate::parallel::force_parallel_for_test(true);
                    eval_numeric_fold(&ds, AggregateFunction::Sum)
                })
                .expect("the pool is installed from outside every pool");
            assert_eq!(
                observed, sequential,
                "SUM disagreed at {threads} worker(s): expected {sequential:?}, got {observed:?}"
            );
        }
    }

    // -----------------------------------------------------------------------
    // `SUM`/`AVG` over `xsd:duration` — PurRDF extension (`NumericFold::Dur`)
    // -----------------------------------------------------------------------

    use purrdf_xsd::datatype::XSD_DAY_TIME_DURATION;
    use purrdf_xsd::datatype::XSD_DURATION;
    use purrdf_xsd::datatype::XSD_YEAR_MONTH_DURATION;

    /// [`eval_numeric_fold`]'s underlying twin: returns the result's lexical form
    /// AND its datatype IRI, or `None` if unbound — [`eval_numeric_fold`] is a
    /// lexical-only projection of this function. The duration tests below pin
    /// the datatype half as much as the lexical half — the tag-join rule is
    /// exactly what [`sum_over_mixed_subtype_durations_is_the_general_duration`]
    /// exists to catch, and a lexical-only assertion cannot see it.
    fn eval_numeric_fold_term(
        ds: &Arc<RdfDataset>,
        function: AggregateFunction,
    ) -> Option<(String, String)> {
        let mut ctx = EvalCtx::new(ds);
        let bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/v")),
                object: TermPattern::Variable(Variable::new("n")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(bgp),
            variables: vec![],
            aggregates: vec![(
                Variable::new("agg"),
                AggregateExpression::new(
                    function,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("eval");
        let col = seq.schema.index_of(&Variable::new("agg")).unwrap();
        seq.rows[0][col].map(|t| match ctx.scratch.value_of(ds, t) {
            TermValue::Literal {
                lexical_form,
                datatype,
                ..
            } => (lexical_form, datatype),
            o => (format!("{o:?}"), String::new()),
        })
    }

    /// PurRDF extension: `SUM` over a pure-`yearMonthDuration` group is the
    /// group's duration total. SPARQL 1.1 §18.5.1.3 defines `SUM` by repeated
    /// `op:numeric-add`, whose domain is the numeric tower alone — this widens
    /// the aggregate algebra to the duration group durations already form under
    /// `+` (`purrdf_xsd::temporal::add_durations`). `P1M + P2M = P3M`, still
    /// tagged `yearMonthDuration` since every folded value declared it.
    #[test]
    fn sum_over_durations_is_the_group_sum() {
        let ds = numeric_fold_dataset(&[
            ("a", "P1M", XSD_YEAR_MONTH_DURATION),
            ("b", "P2M", XSD_YEAR_MONTH_DURATION),
        ]);
        let (lex, dt) =
            eval_numeric_fold_term(&ds, AggregateFunction::Sum).expect("sum of durations");
        assert_eq!(lex, "P3M");
        assert_eq!(dt, XSD_YEAR_MONTH_DURATION);
    }

    /// A group mixing a numeric value and a duration poisons — `NumericFold`
    /// never coerces across the numeric/duration boundary, regardless of which
    /// kind the fold saw FIRST. The two orders drive different match arms:
    /// numeric-first exercises `NumericFold::Int`'s existing promote-base path
    /// (unedited by this change), duration-first exercises `NumericFold::Dur`'s
    /// new, explicit numeric rejection — so only the pair together proves both
    /// poisoning paths actually work, not just one of them.
    #[test]
    fn sum_over_mixed_numeric_and_duration_is_unbound() {
        let numeric_first =
            numeric_fold_dataset(&[("a", "1", XINT), ("b", "P1D", XSD_DAY_TIME_DURATION)]);
        assert_eq!(
            eval_numeric_fold(&numeric_first, AggregateFunction::Sum),
            None,
            "numeric-then-duration must poison to unbound"
        );

        let duration_first =
            numeric_fold_dataset(&[("a", "P1D", XSD_DAY_TIME_DURATION), ("b", "1", XINT)]);
        assert_eq!(
            eval_numeric_fold(&duration_first, AggregateFunction::Sum),
            None,
            "duration-then-numeric must poison to unbound"
        );
    }

    /// `AVG` over durations rounds the months component toward positive
    /// infinity (`purrdf_xsd::temporal::divide_duration`'s existing
    /// `round_decimal_to_i64` rule — see `NumericFold::Dur`'s `finish_avg` arm)
    /// and divides seconds exactly.
    #[test]
    fn avg_over_durations_rounds_months() {
        let months = numeric_fold_dataset(&[
            ("a", "P1M", XSD_YEAR_MONTH_DURATION),
            ("b", "P2M", XSD_YEAR_MONTH_DURATION),
        ]);
        let (lex, dt) =
            eval_numeric_fold_term(&months, AggregateFunction::Avg).expect("avg of ym durations");
        assert_eq!(lex, "P2M", "1.5 months rounds toward +infinity to 2");
        assert_eq!(dt, XSD_YEAR_MONTH_DURATION);

        let days = numeric_fold_dataset(&[
            ("a", "P1D", XSD_DAY_TIME_DURATION),
            ("b", "P2D", XSD_DAY_TIME_DURATION),
        ]);
        let (lex, dt) =
            eval_numeric_fold_term(&days, AggregateFunction::Avg).expect("avg of dt durations");
        assert_eq!(lex, "P1DT12H");
        assert_eq!(dt, XSD_DAY_TIME_DURATION);
    }

    /// The aggregate-level result-tag rule mirrors the value-space one exactly:
    /// a group mixing `yearMonthDuration` and `dayTimeDuration` operands sums
    /// fine (durations form ONE group under `+`) but the result is stamped the
    /// general `xsd:duration`, never either subtype —
    /// `purrdf_xsd::temporal::add_durations`'s "both declare X, else general"
    /// join rule, reached here through the fold's repeated calls rather than a
    /// single one.
    #[test]
    fn sum_over_mixed_subtype_durations_is_the_general_duration() {
        let ds = numeric_fold_dataset(&[
            ("a", "P1M", XSD_YEAR_MONTH_DURATION),
            ("b", "PT1H", XSD_DAY_TIME_DURATION),
        ]);
        let (lex, dt) = eval_numeric_fold_term(&ds, AggregateFunction::Sum)
            .expect("sum of mixed-subtype durations");
        assert_eq!(lex, "P1MT1H");
        assert_eq!(dt, XSD_DURATION);
    }

    /// The overflow suite's thread-pool-size pattern
    /// ([`sum_overflow_agrees_across_thread_pool_sizes`]), reproduced for
    /// durations: a group large enough to force
    /// `crate::parallel::par_chunk_reduce_init` into MANY chunks, summed
    /// sequentially and under forced-parallel pools of 1/2/8/32 workers.
    /// `NumericFold::Dur`'s `combine_owned` arm is `Commutative` (duration `+`
    /// is associative/commutative — see that method's doc), so every pool size
    /// must agree with the sequential answer byte for byte.
    #[test]
    fn sum_over_durations_agrees_across_thread_pool_sizes() {
        const ROWS: usize = 2000;
        let mut values: Vec<(String, &str, &str)> = Vec::with_capacity(ROWS);
        for i in 0..ROWS {
            values.push((format!("r{i}"), "P1D", XSD_DAY_TIME_DURATION));
        }
        let borrowed: Vec<(&str, &str, &str)> = values
            .iter()
            .map(|(s, lex, dt)| (s.as_str(), *lex, *dt))
            .collect();
        let ds = numeric_fold_dataset(&borrowed);

        let sequential = {
            let _guard = crate::parallel::force_parallel_for_test(false);
            eval_numeric_fold(&ds, AggregateFunction::Sum)
        };
        assert_eq!(sequential.as_deref(), Some("P2000D"));

        for threads in [1_usize, 2, 8, 32] {
            let pool = purrdf_par::Pool::builder()
                .threads(threads)
                .build()
                .expect("building a fixed-size pool");
            let observed = pool
                .install(|| {
                    assert_eq!(purrdf_par::current_num_threads(), threads);
                    let _guard = crate::parallel::force_parallel_for_test(true);
                    eval_numeric_fold(&ds, AggregateFunction::Sum)
                })
                .expect("the pool is installed from outside every pool");
            assert_eq!(
                observed, sequential,
                "duration SUM disagreed at {threads} worker(s): expected {sequential:?}, got {observed:?}"
            );
        }
    }

    /// The exact defect this crate's `NumericFold::Dur` decomposition fixes:
    /// `{P1Y^^yearMonthDuration, -P1D^^dayTimeDuration, P1D^^dayTimeDuration}`'s
    /// true total, `(12 months, 0 s)`, is representable ("P1Y") — but a fold
    /// that validates sign coherence at every intermediate `step`/`combine`
    /// (rather than once, on the finished total) sees a mixed-sign
    /// INTERMEDIATE the moment `P1Y` and `-P1D` combine, regardless of
    /// whether that combination happens via a sequential `step` or via
    /// `combine_owned` merging a chunk that has already folded `-P1D` and
    /// `P1D` together. Forcing every row into its own chunk
    /// (`force_chunk_size_for_test(1)`) drives `combine_owned` through every
    /// possible adjacent pairing of this three-row group, so this is a
    /// genuine stress of the fix, not merely a single lucky chunk boundary.
    #[test]
    fn sum_over_mixed_sign_durations_is_order_independent() {
        let ds = numeric_fold_dataset(&[
            ("a", "P1Y", XSD_YEAR_MONTH_DURATION),
            ("b", "-P1D", XSD_DAY_TIME_DURATION),
            ("c", "P1D", XSD_DAY_TIME_DURATION),
        ]);

        let sequential = {
            let _guard = crate::parallel::force_parallel_for_test(false);
            eval_numeric_fold_term(&ds, AggregateFunction::Sum)
        };
        assert_eq!(
            sequential,
            Some(("P1Y".to_owned(), XSD_DURATION.to_owned())),
            "the group's true total is representable regardless of fold order"
        );

        let chunked = {
            let _parallel_guard = crate::parallel::force_parallel_for_test(true);
            let _chunk_guard = crate::parallel::force_chunk_size_for_test(1);
            eval_numeric_fold_term(&ds, AggregateFunction::Sum)
        };
        assert_eq!(
            sequential, chunked,
            "duration SUM over a mixed-sign group must not depend on chunk boundaries"
        );
    }

    /// [`sum_over_mixed_sign_durations_is_order_independent`]'s three-row
    /// fixture, reproduced at a scale that crosses
    /// `crate::parallel::PARALLEL_MIN_ROWS` (1024) so the REAL
    /// `crate::parallel::par_chunk_reduce_init` combine path — not merely the
    /// sequential fallback — is exercised: 1 `P1Y`, then 511 `(P1D, -P1D)`
    /// pairs (each returns the running seconds to exactly zero before the
    /// next pair starts, so this whole stretch never goes mixed-sign no
    /// matter how it is chunked), then one final REVERSED pair
    /// `(-P1D, P1D)` — 1025 rows total.
    ///
    /// A forced chunk size of 1023 splits this at exactly the reversed
    /// pair's boundary: chunk 0 is the leading 1023 rows (`P1Y` plus all 511
    /// ordinary pairs), which stays representable the entire time it folds;
    /// chunk 1 is the trailing `(-P1D, P1D)` pair alone, folded from a FRESH
    /// accumulator that never sees `P1Y`'s months at all — its own transient
    /// negative (`-P1D` applied while `months` is still zero) never
    /// interacts with a nonzero months component, so a pre-fix, per-step
    /// sign-coherence check never fires there either. Sequentially, by
    /// contrast, that same `-P1D` lands on the already-`P1Y`-bearing running
    /// total inherited from the preceding 1023 rows — the exact
    /// chunk-boundary-dependent poisoning [`NumericFold::Dur`]'s own doc
    /// describes.
    #[test]
    fn sum_over_mixed_sign_durations_agrees_across_a_forced_chunk_boundary() {
        const PAIRS: usize = 511;
        let mut values: Vec<(String, &str, &str)> = Vec::with_capacity(2 + 2 * PAIRS);
        values.push(("y".to_owned(), "P1Y", XSD_YEAR_MONTH_DURATION));
        for i in 0..PAIRS {
            values.push((format!("p{i}"), "P1D", XSD_DAY_TIME_DURATION));
            values.push((format!("n{i}"), "-P1D", XSD_DAY_TIME_DURATION));
        }
        values.push(("nf".to_owned(), "-P1D", XSD_DAY_TIME_DURATION));
        values.push(("pf".to_owned(), "P1D", XSD_DAY_TIME_DURATION));
        assert_eq!(
            values.len(),
            1025,
            "fixture must cross PARALLEL_MIN_ROWS (1024) for the real chunking path"
        );

        let borrowed: Vec<(&str, &str, &str)> = values
            .iter()
            .map(|(s, lex, dt)| (s.as_str(), *lex, *dt))
            .collect();
        let ds = numeric_fold_dataset(&borrowed);

        let sequential = {
            let _guard = crate::parallel::force_parallel_for_test(false);
            eval_numeric_fold_term(&ds, AggregateFunction::Sum)
        };
        let chunked = {
            let _chunk_guard = crate::parallel::force_chunk_size_for_test(1023);
            eval_numeric_fold_term(&ds, AggregateFunction::Sum)
        };
        assert_eq!(
            sequential, chunked,
            "duration SUM must not depend on where a chunk boundary falls"
        );
        assert_eq!(
            sequential,
            Some(("P1Y".to_owned(), XSD_DURATION.to_owned())),
            "the true total is representable regardless of fold order"
        );
    }

    /// The other side of the same coin: a group whose true total genuinely
    /// IS mixed-sign — `{P1Y^^yearMonthDuration, -P1D^^dayTimeDuration}` sums
    /// to `(12 months, -86400 s)`, which XSD 1.1 Part 2 §3.3.6 places outside
    /// the duration value space — must poison to unbound DETERMINISTICALLY,
    /// never depending on whether the fold happened to run sequentially or
    /// under a forced-parallel path.
    #[test]
    fn sum_whose_final_value_is_mixed_sign_is_unbound() {
        let ds = numeric_fold_dataset(&[
            ("a", "P1Y", XSD_YEAR_MONTH_DURATION),
            ("b", "-P1D", XSD_DAY_TIME_DURATION),
        ]);

        let sequential = {
            let _guard = crate::parallel::force_parallel_for_test(false);
            eval_numeric_fold(&ds, AggregateFunction::Sum)
        };
        assert_eq!(
            sequential, None,
            "the group's true total, (12 months, -86400 s), is mixed-sign and unrepresentable"
        );

        let parallel = {
            let _guard = crate::parallel::force_parallel_for_test(true);
            eval_numeric_fold(&ds, AggregateFunction::Sum)
        };
        assert_eq!(
            sequential, parallel,
            "an unrepresentable total must poison to unbound identically in both paths"
        );
    }

    /// `AVG`'s raw-component mean is validated independently of `SUM`'s raw
    /// total (see `NumericFold::finish_avg`'s `Dur` arm doc) — proven here in
    /// both directions: a group whose mean IS representable answers that
    /// mean (reusing [`sum_over_mixed_sign_durations_is_order_independent`]'s
    /// fixture, whose total `(12, 0)` divided by its count of 3 is `(4, 0)` =
    /// `"P4M"`), and a group whose mean is NOT representable poisons to
    /// unbound, deterministically, in both the sequential and the
    /// forced-parallel path.
    #[test]
    fn avg_of_mixed_sign_durations() {
        let representable_mean = numeric_fold_dataset(&[
            ("a", "P1Y", XSD_YEAR_MONTH_DURATION),
            ("b", "-P1D", XSD_DAY_TIME_DURATION),
            ("c", "P1D", XSD_DAY_TIME_DURATION),
        ]);
        let (lex, dt) = eval_numeric_fold_term(&representable_mean, AggregateFunction::Avg)
            .expect("avg of a mixed-sign group whose mean is representable");
        assert_eq!(lex, "P4M");
        assert_eq!(dt, XSD_DURATION);

        // `(24 months, 0 s) + (0 months, -86400 s)`, divided by a count of
        // 2, means `(12 months, -43200 s)` — itself mixed-sign, even though
        // computing it never routes through `finish_sum` at all.
        let unrepresentable_mean = numeric_fold_dataset(&[
            ("a", "P2Y", XSD_YEAR_MONTH_DURATION),
            ("b", "-P1D", XSD_DAY_TIME_DURATION),
        ]);

        let sequential = {
            let _guard = crate::parallel::force_parallel_for_test(false);
            eval_numeric_fold(&unrepresentable_mean, AggregateFunction::Avg)
        };
        assert_eq!(
            sequential, None,
            "the group's mean, (12 months, -43200 s), is mixed-sign and unrepresentable"
        );

        let parallel = {
            let _guard = crate::parallel::force_parallel_for_test(true);
            eval_numeric_fold(&unrepresentable_mean, AggregateFunction::Avg)
        };
        assert_eq!(
            sequential, parallel,
            "an unrepresentable mean must poison to unbound identically in both paths"
        );
    }

    #[test]
    fn values_seeds_solutions() {
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        use purrdf_sparql_algebra::GroundTerm;
        // VALUES ?x { :a UNDEF }
        let vars = vec![Variable::new("x")];
        let bindings = vec![
            vec![Some(GroundTerm::NamedNode(NamedNode::new_unchecked(
                "http://ex/a",
            )))],
            vec![None],
        ];
        let seq = eval_values(&vars, &bindings, &mut ctx).expect("values");
        assert_eq!(seq.len(), 2);
        let x = seq.schema.index_of(&Variable::new("x")).unwrap();
        assert!(seq.rows[0][x].is_some());
        assert!(seq.rows[1][x].is_none()); // UNDEF.
    }

    /// One `?v` literal per `(lexical, datatype-local-name)`, so a test can drive
    /// a chosen literal set through the real `ORDER BY` operator.
    fn typed_values(values: &[(&str, &str)]) -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://ex/v").unwrap();
        for (i, (lexical, local)) in values.iter().enumerate() {
            let s = b.intern_iri(&format!("http://ex/s{i}")).unwrap();
            let o = b
                .intern_literal(RdfLiteral {
                    lexical_form: (*lexical).to_owned(),
                    datatype: Some(format!("http://www.w3.org/2001/XMLSchema#{local}")),
                    language: None,
                    direction: None,
                })
                .unwrap();
            b.push_quad(s, p, o, None).unwrap();
        }
        b.freeze().expect("freeze")
    }

    fn value_bgp() -> GraphPattern {
        GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/v")),
                object: TermPattern::Variable(Variable::new("v")),
            }],
        }
    }

    /// THE CYCLE, driven through the production `ORDER BY` path. Under the naive
    /// reading of §15.1 — "compare by value, else by a deterministic syntactic
    /// key" — these three literals cycle: `"9"^^xsd:double` < `"P1D"^^xsd:duration`
    /// (no value order, so datatype `double` < `duration`) < `"8"^^xsd:float`
    /// (`duration` < `float`) < `"9"^^xsd:double` (a value order: 8 < 9).
    /// `slice::sort_by` is entitled to PANIC on a comparator like that, so the
    /// cycle must not exist at all: [`ValueClass`] ranks ahead of the syntactic
    /// fallback, which puts both numerics (one class) before the duration
    /// (another) and orders the two of them 8 < 9 in value space.
    #[test]
    fn order_by_has_no_value_versus_syntactic_cycle() {
        let ds = typed_values(&[("9", "double"), ("P1D", "duration"), ("8", "float")]);
        let mut ctx = EvalCtx::new(&ds);
        let seq = eval_order_by(
            &value_bgp(),
            &[OrderExpression::Asc(Expression::Variable(Variable::new(
                "v",
            )))],
            &mut ctx,
        )
        .expect("order");
        assert_eq!(ints(&ds, &seq, "v"), vec!["8", "9", "P1D"]);
    }

    /// [`project`] + [`total_order`] must be a genuine TOTAL ORDER over every term
    /// kind — antisymmetric AND transitive — since that is exactly the contract
    /// `slice::sort_by` (hence `ORDER BY`, `MIN`/`MAX` and the statistical
    /// aggregates) may panic over when it is broken. The sample mixes every shape
    /// that used to cycle: incomparable value spaces beside comparable ones, an
    /// ill-typed literal, `NaN`, a timezoned against an untimezoned `dateTime`,
    /// the two duration subtypes against the general one, the two binary value
    /// spaces, unbound/blank/IRI, and triple terms whose components are
    /// themselves such literals (the recursive arm, which inherits the relation
    /// rather than restating it).
    #[test]
    fn the_sparql_ordering_is_a_total_order_over_every_term_kind() {
        let xsd = |lexical: &str, local: &str| {
            TermValue::typed_literal(lexical, format!("http://www.w3.org/2001/XMLSchema#{local}"))
        };
        let triple = |s: TermValue, p: TermValue, o: TermValue| TermValue::Triple {
            s: TermBox::new(s),
            p: TermBox::new(p),
            o: TermBox::new(o),
        };
        let samples: Vec<Option<TermValue>> = vec![
            None,
            Some(TermValue::blank("b0")),
            Some(TermValue::blank("b1")),
            Some(TermValue::iri("http://ex/a")),
            Some(TermValue::iri("http://ex/z")),
            Some(xsd("9", "double")),
            Some(xsd("8", "float")),
            Some(xsd("9", "integer")),
            Some(xsd("30", "integer")),
            Some(xsd("NaN", "double")),
            // The promotion cycle, in the shape a query can supply: a decimal with
            // nineteen significant digits beside the IEEE value of the same
            // magnitude, and the integer that value rounds to. Under §17.3's
            // promotion the decimal is GREATER than the integer (compared exactly)
            // and EQUAL to both the double and the float (compared through IEEE),
            // which is a cycle a Rust sort may abort on. See `ValueClass::Numeric`.
            Some(xsd("1.000000000000000001", "decimal")),
            Some(xsd("1", "integer")),
            Some(xsd("1.0E0", "double")),
            Some(xsd("1.0E0", "float")),
            Some(xsd("-1.000000000000000001", "decimal")),
            Some(xsd("-1", "integer")),
            Some(xsd("-1.0E0", "double")),
            // The same failure one type up: 2^53 + 1 is an ordinary integer and an
            // unrepresentable double, so the promotion rounds it onto 2^53.
            Some(xsd("9007199254740993", "integer")),
            Some(xsd("9.007199254740992E15", "double")),
            Some(xsd("abc", "integer")),
            Some(xsd("P1D", "duration")),
            Some(xsd("P1D", "dayTimeDuration")),
            Some(xsd("P1Y", "yearMonthDuration")),
            Some(xsd("2000-01-01T00:00:00", "dateTime")),
            Some(xsd("2000-01-01T00:00:00Z", "dateTime")),
            Some(xsd("2000-01-01", "date")),
            Some(xsd("0F", "hexBinary")),
            Some(xsd("Dw==", "base64Binary")),
            Some(xsd("true", "boolean")),
            Some(TermValue::simple_literal("abc")),
            Some(TermValue::lang_literal("abc", "en")),
            Some(triple(
                TermValue::iri("http://ex/a"),
                TermValue::iri("http://ex/p"),
                xsd("9", "integer"),
            )),
            Some(triple(
                TermValue::iri("http://ex/a"),
                TermValue::iri("http://ex/p"),
                xsd("30", "integer"),
            )),
            Some(triple(
                triple(
                    TermValue::iri("http://ex/a"),
                    TermValue::iri("http://ex/p"),
                    xsd("9", "integer"),
                ),
                TermValue::iri("http://ex/q"),
                xsd("P1D", "duration"),
            )),
            // The composite category, including the two spellings of one value
            // (which must tie), a nested composite, and two lexical forms that do
            // NOT parse (which must fall back to the opaque-literal block instead
            // of raising or of ranking with the composites).
            Some(TermValue::typed_literal("[]", purrdf_cdt::CDT_LIST)),
            Some(TermValue::typed_literal("[  ]", purrdf_cdt::CDT_LIST)),
            Some(TermValue::typed_literal("[1]", purrdf_cdt::CDT_LIST)),
            Some(TermValue::typed_literal("[ 1, null]", purrdf_cdt::CDT_LIST)),
            Some(TermValue::typed_literal(
                "[[1],{ 1:2 }]",
                purrdf_cdt::CDT_LIST,
            )),
            Some(TermValue::typed_literal("{}", purrdf_cdt::CDT_MAP)),
            Some(TermValue::typed_literal(
                "{ 3:1, 1:2 }",
                purrdf_cdt::CDT_MAP,
            )),
            Some(TermValue::typed_literal("[1,", purrdf_cdt::CDT_LIST)),
            Some(TermValue::typed_literal("nonsense", purrdf_cdt::CDT_MAP)),
        ];
        let keys: Vec<_> = samples.iter().map(|v| project(v.as_ref())).collect();

        for (i, a) in keys.iter().enumerate() {
            for (j, b) in keys.iter().enumerate() {
                assert_eq!(
                    total_order(a, b),
                    total_order(b, a).reverse(),
                    "not antisymmetric at ({i}, {j}): {:?} vs {:?}",
                    samples[i],
                    samples[j]
                );
            }
        }
        for (i, a) in keys.iter().enumerate() {
            for (j, b) in keys.iter().enumerate() {
                if total_order(a, b) == Ordering::Greater {
                    continue;
                }
                for (k, c) in keys.iter().enumerate() {
                    if total_order(b, c) == Ordering::Greater {
                        continue;
                    }
                    assert_ne!(
                        total_order(a, c),
                        Ordering::Greater,
                        "not transitive at ({i}, {j}, {k}): {:?} <= {:?} <= {:?}",
                        samples[i],
                        samples[j],
                        samples[k]
                    );
                }
            }
        }

        // And the whole sample sorts through the production comparator without
        // tripping `sort_by`'s total-order check, to the SAME sequence every run.
        let sorted_once = sorted_sample_lexicals(&samples);
        assert_eq!(sorted_once, sorted_sample_lexicals(&samples));
        assert_eq!(sorted_once.len(), samples.len());
    }

    /// Sort a projected sample with the production comparator and render it, so a
    /// caller can compare two runs for determinism.
    fn sorted_sample_lexicals(samples: &[Option<TermValue>]) -> Vec<String> {
        let keys: Vec<_> = samples.iter().map(|v| project(v.as_ref())).collect();
        let mut order: Vec<usize> = (0..keys.len()).collect();
        order.sort_by(|a, b| total_order(&keys[*a], &keys[*b]));
        order
            .into_iter()
            .map(|i| format!("{:?}", samples[i]))
            .collect()
    }

    /// Determinism smoke test: `GROUP BY ?cat` with `COUNT(*)`/`AVG(?val)`/
    /// `MAX(?val)` over 220 groups (the `e_group_aggregate` bench shape) evaluated
    /// once with the parallel per-group path FORCED and once with the sequential
    /// path FORCED must produce byte-identical rows — group ORDER (first-seen) is
    /// always computed sequentially, but the per-group `AVG`/`MAX` compute (which
    /// mints fresh `Computed` terms that must escape a forked child via
    /// [`crate::parallel::portable_row`]/[`crate::parallel::reintern_portable_row`])
    /// runs under fork-join when FORCED.
    #[test]
    fn group_aggregate_forced_parallel_and_sequential_agree() {
        use purrdf_core::RdfLiteral;

        use purrdf_xsd::datatype::XSD_INTEGER as XINT;
        const GROUPS: i64 = 220;
        const ROWS: i64 = 260;

        let mut b = RdfDatasetBuilder::new();
        let cat_pred = b.intern_iri("http://ex/cat").unwrap();
        let val_pred = b.intern_iri("http://ex/val").unwrap();
        for i in 0..ROWS {
            let subj = b.intern_iri(&format!("http://ex/s{i}")).unwrap();
            let cat = b
                .intern_literal(RdfLiteral {
                    lexical_form: format!("cat{}", i % GROUPS),
                    datatype: Some(XINT.to_owned()),
                    language: None,
                    direction: None,
                })
                .unwrap();
            let val = b
                .intern_literal(RdfLiteral {
                    lexical_form: i.to_string(),
                    datatype: Some(XINT.to_owned()),
                    language: None,
                    direction: None,
                })
                .unwrap();
            b.push_quad(subj, cat_pred, cat, None).unwrap();
            b.push_quad(subj, val_pred, val, None).unwrap();
        }
        let ds = b.freeze().expect("freeze");

        let inner = GraphPattern::Join {
            left: Child::new(GraphPattern::Bgp {
                patterns: vec![TriplePattern {
                    subject: TermPattern::Variable(Variable::new("s")),
                    predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(
                        "http://ex/cat",
                    )),
                    object: TermPattern::Variable(Variable::new("cat")),
                }],
            }),
            right: Child::new(GraphPattern::Bgp {
                patterns: vec![TriplePattern {
                    subject: TermPattern::Variable(Variable::new("s")),
                    predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(
                        "http://ex/val",
                    )),
                    object: TermPattern::Variable(Variable::new("val")),
                }],
            }),
        };
        let group = GraphPattern::Group {
            inner: Child::new(inner),
            variables: vec![Variable::new("cat")],
            aggregates: vec![
                (
                    Variable::new("cnt"),
                    AggregateExpression::new(
                        AggregateFunction::Count,
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        false,
                    )
                    .expect("fixture: valid AggregateExpression"),
                ),
                (
                    Variable::new("avg"),
                    AggregateExpression::new(
                        AggregateFunction::Avg,
                        vec![Expression::Variable(Variable::new("val"))],
                        Vec::new(),
                        Vec::new(),
                        false,
                    )
                    .expect("fixture: valid AggregateExpression"),
                ),
                (
                    Variable::new("mx"),
                    AggregateExpression::new(
                        AggregateFunction::Max,
                        vec![Expression::Variable(Variable::new("val"))],
                        Vec::new(),
                        Vec::new(),
                        false,
                    )
                    .expect("fixture: valid AggregateExpression"),
                ),
            ],
        };

        let run = |forced: bool| {
            let _guard = crate::parallel::force_parallel_for_test(forced);
            let mut ctx = EvalCtx::new(&ds);
            let seq = eval(&group, &mut ctx).expect("eval");
            (seq.schema.vars().to_vec(), seq.rows)
        };

        let (schema_par, rows_par) = run(true);
        let (schema_seq, rows_seq) = run(false);

        assert_eq!(
            schema_par, schema_seq,
            "schema must match regardless of path"
        );
        assert_eq!(
            rows_par, rows_seq,
            "parallel and sequential per-group aggregate paths must produce byte-identical rows"
        );
        assert_eq!(rows_seq.len() as i64, GROUPS);
    }

    /// Within-group chunked partial aggregation (this increment): a SINGLE huge
    /// group — no `GROUP BY` at all, so `eval_group`'s single-implicit-group rule
    /// applies — whose row count crosses `PARALLEL_MIN_ROWS`, aggregated by
    /// `GROUP_CONCAT` (`OrderDependent`: string concatenation, the case an
    /// across-groups-only fork could never parallelize since there is only ONE
    /// group here) and `MAX`. Forced-parallel (with a small forced chunk size, so
    /// the fold actually spans MANY chunks and `combine` runs many times) and
    /// forced-sequential must agree byte-for-byte — proving
    /// `crate::parallel::par_chunk_reduce_init`'s chunk-order `combine` contract
    /// holds for a non-commutative fold, not just the commutative ones a weaker
    /// test could pass by accident.
    #[test]
    fn within_group_chunked_fold_forced_parallel_and_sequential_agree() {
        use purrdf_core::RdfLiteral;
        use purrdf_xsd::datatype::XSD_INTEGER as XINT;
        const ROWS: i64 = 3000;

        let mut b = RdfDatasetBuilder::new();
        let val_pred = b.intern_iri("http://ex/val").unwrap();
        for i in 0..ROWS {
            let subj = b.intern_iri(&format!("http://ex/s{i}")).unwrap();
            let val = b
                .intern_literal(RdfLiteral {
                    lexical_form: i.to_string(),
                    datatype: Some(XINT.to_owned()),
                    language: None,
                    direction: None,
                })
                .unwrap();
            b.push_quad(subj, val_pred, val, None).unwrap();
        }
        let ds = b.freeze().expect("freeze");

        let inner = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/val")),
                object: TermPattern::Variable(Variable::new("val")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(inner),
            variables: vec![],
            aggregates: vec![
                (
                    Variable::new("g"),
                    AggregateExpression::new(
                        AggregateFunction::GroupConcat,
                        vec![Expression::Variable(Variable::new("val"))],
                        vec![(
                            "separator".to_owned(),
                            purrdf_sparql_algebra::Literal::new_simple(","),
                        )],
                        Vec::new(),
                        false,
                    )
                    .expect("fixture: valid AggregateExpression"),
                ),
                (
                    Variable::new("mx"),
                    AggregateExpression::new(
                        AggregateFunction::Max,
                        vec![Expression::Variable(Variable::new("val"))],
                        Vec::new(),
                        Vec::new(),
                        false,
                    )
                    .expect("fixture: valid AggregateExpression"),
                ),
            ],
        };

        let run = |forced: bool, chunk: usize| {
            let _parallel_guard = crate::parallel::force_parallel_for_test(forced);
            let _chunk_guard = crate::parallel::force_chunk_size_for_test(chunk);
            let mut ctx = EvalCtx::new(&ds);
            let seq = eval(&group, &mut ctx).expect("eval");
            let g = agg_lex(&ds, &ctx, &seq, "g");
            let mx = agg_lex(&ds, &ctx, &seq, "mx");
            (seq.schema.vars().to_vec(), g, mx)
        };

        let sequential = run(false, 64);
        let parallel = run(true, 37); // a deliberately ragged chunk size

        assert_eq!(
            sequential, parallel,
            "within-group chunked fold must be byte-identical"
        );
        // And pin the actual value: input row order is s0..s2999, so GROUP_CONCAT
        // is exactly "0,1,2,...,2999", never re-ordered by chunking.
        let expected = (0..ROWS)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(sequential.1, expected);
        assert_eq!(sequential.2, (ROWS - 1).to_string());
    }

    /// `DISTINCT` correctness under within-group chunking: a duplicate value whose
    /// two occurrences straddle where chunk boundaries fall must still resolve to
    /// its INPUT-ORDER-FIRST occurrence — proven by [`crate::modifier`]'s "dedup
    /// pre-chunking" design (`eval_aggregate`'s phase 1 dedups sequentially,
    /// BEFORE phase 2 ever chunks anything), so no chunk can ever see a value its
    /// group already resolved as a duplicate. A small forced chunk size (so the
    /// large row count spans many chunks) plus forced-parallel vs forced-
    /// sequential agreement is the proof: if chunking could reintroduce a
    /// duplicate, this is exactly the shape that would expose it.
    #[test]
    fn within_group_distinct_dedup_survives_chunking_keeping_input_order_first_occurrence() {
        use purrdf_core::RdfLiteral;
        use purrdf_xsd::datatype::XSD_INTEGER as XINT;
        const ROWS: i64 = 3000;

        let mut b = RdfDatasetBuilder::new();
        let val_pred = b.intern_iri("http://ex/val").unwrap();
        for i in 0..ROWS {
            let subj = b.intern_iri(&format!("http://ex/s{i}")).unwrap();
            // Row 5 and row 2900 (far apart — different chunks under any
            // reasonable chunk size) share the SAME value "5"; every other row
            // is unique. The DISTINCT-kept representative must be row 5's
            // occurrence (position 5 in row order), not row 2900's.
            let lex = if i == 2900 {
                "5".to_owned()
            } else {
                i.to_string()
            };
            let val = b
                .intern_literal(RdfLiteral {
                    lexical_form: lex,
                    datatype: Some(XINT.to_owned()),
                    language: None,
                    direction: None,
                })
                .unwrap();
            b.push_quad(subj, val_pred, val, None).unwrap();
        }
        let ds = b.freeze().expect("freeze");

        let inner = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/val")),
                object: TermPattern::Variable(Variable::new("val")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(inner),
            variables: vec![],
            aggregates: vec![(
                Variable::new("g"),
                AggregateExpression::new(
                    AggregateFunction::GroupConcat,
                    vec![Expression::Variable(Variable::new("val"))],
                    vec![(
                        "separator".to_owned(),
                        purrdf_sparql_algebra::Literal::new_simple(","),
                    )],
                    Vec::new(),
                    true,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };

        let run = |forced: bool, chunk: usize| {
            let _parallel_guard = crate::parallel::force_parallel_for_test(forced);
            let _chunk_guard = crate::parallel::force_chunk_size_for_test(chunk);
            let mut ctx = EvalCtx::new(&ds);
            let seq = eval(&group, &mut ctx).expect("eval");
            agg_lex(&ds, &ctx, &seq, "g")
        };

        let sequential = run(false, 64);
        let parallel = run(true, 41);
        assert_eq!(sequential, parallel);

        // Expected: every i in 0..3000 in order EXCEPT row 2900 — its duplicate
        // "5" is dropped, keeping row 5's earlier occurrence exactly where it
        // already was.
        let expected: String = (0..ROWS)
            .filter(|&i| i != 2900)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(sequential, expected);
    }

    /// `MAX(?n)` over {30, 17, 30} → 30 — standalone pin, alongside
    /// [`group_min`], for the built-in accumulator that shares
    /// [`fold_extreme`] with `MIN`.
    #[test]
    fn max_integers() {
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        let group = GraphPattern::Group {
            inner: Child::new(age_bgp()),
            variables: vec![],
            aggregates: vec![(
                Variable::new("m"),
                AggregateExpression::new(
                    AggregateFunction::Max,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("max");
        assert_eq!(agg_lex(&ds, &ctx, &seq, "m"), "30");
    }

    /// `MAX` over an empty group → unbound (`error` in the spec's `MaxList`
    /// reading — see the module-level "Aggregate semantics" docs).
    #[test]
    fn max_empty_group_is_unbound() {
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        let empty_bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/none")),
                object: TermPattern::Variable(Variable::new("n")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(empty_bgp),
            variables: vec![],
            aggregates: vec![(
                Variable::new("m"),
                AggregateExpression::new(
                    AggregateFunction::Max,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("max empty");
        assert_eq!(seq.len(), 1);
        let col = seq.schema.index_of(&Variable::new("m")).unwrap();
        assert!(
            seq.rows[0][col].is_none(),
            "MAX of an empty group must be unbound"
        );
    }

    /// `SAMPLE(?n)` picks the FIRST row-order value — `ages()`'s BGP scan
    /// visits `:a`(30), `:b`(17), `:c`(30) in insertion order, so `SAMPLE`
    /// must answer `:a`'s value, `30`, never `17` or an arbitrary pick.
    #[test]
    fn sample_returns_first_row_order_value() {
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        let group = GraphPattern::Group {
            inner: Child::new(age_bgp()),
            variables: vec![],
            aggregates: vec![(
                Variable::new("smp"),
                AggregateExpression::new(
                    AggregateFunction::Sample,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("sample");
        assert_eq!(agg_lex(&ds, &ctx, &seq, "smp"), "30");
    }

    /// `SAMPLE` over an empty group → unbound.
    #[test]
    fn sample_empty_group_is_unbound() {
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        let empty_bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/none")),
                object: TermPattern::Variable(Variable::new("n")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(empty_bgp),
            variables: vec![],
            aggregates: vec![(
                Variable::new("smp"),
                AggregateExpression::new(
                    AggregateFunction::Sample,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("sample empty");
        assert_eq!(seq.len(), 1);
        let col = seq.schema.index_of(&Variable::new("smp")).unwrap();
        assert!(
            seq.rows[0][col].is_none(),
            "SAMPLE of an empty group must be unbound"
        );
    }

    /// `GROUP_CONCAT(?n)` with NO `SEPARATOR` clause defaults to a single
    /// space per §18.6.1.7 — `scalarvals` empty, exactly the shape a bare
    /// `GROUP_CONCAT(?x)` (no `; SEPARATOR="…"`) parses to.
    #[test]
    fn group_concat_without_separator_uses_default_space() {
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        let group = GraphPattern::Group {
            inner: Child::new(age_bgp()),
            variables: vec![],
            aggregates: vec![(
                Variable::new("g"),
                AggregateExpression::new(
                    AggregateFunction::GroupConcat,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("group_concat");
        assert_eq!(agg_lex(&ds, &ctx, &seq, "g"), "30 17 30");
    }

    /// `GROUP_CONCAT` over an empty group → `""` (SPARQL's explicit
    /// empty-group answer, not unbound).
    #[test]
    fn group_concat_empty_group_is_empty_string() {
        let ds = ages();
        let mut ctx = EvalCtx::new(&ds);
        let empty_bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/none")),
                object: TermPattern::Variable(Variable::new("n")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(empty_bgp),
            variables: vec![],
            aggregates: vec![(
                Variable::new("g"),
                AggregateExpression::new(
                    AggregateFunction::GroupConcat,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("group_concat empty");
        assert_eq!(agg_lex(&ds, &ctx, &seq, "g"), "");
    }

    /// `GROUP_CONCAT` poisons — answers unbound, not a hard error — when a
    /// folded value has no lexical form: a blank node's `STR()` is a SPARQL
    /// type error (§17.4.2.2), which [`GroupConcatAccumulator::step`] turns
    /// into the same "poisoned" unbound answer [`NumericFold`] gives `SUM`/
    /// `AVG` over a non-numeric value — this crate's "groups with error
    /// values" reading (see the module-level "Aggregate semantics" docs).
    #[test]
    fn group_concat_poisons_on_a_blank_node_value() {
        use purrdf_core::{RdfDatasetBuilder, RdfLiteral};
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://ex/v").unwrap();
        let s1 = b.intern_iri("http://ex/s1").unwrap();
        let v1 = b.intern_literal(RdfLiteral::simple("first")).unwrap();
        b.push_quad(s1, p, v1, None).unwrap();
        let s2 = b.intern_iri("http://ex/s2").unwrap();
        let blank = b
            .intern_blank("b0", purrdf_core::BlankScope::DEFAULT)
            .unwrap();
        b.push_quad(s2, p, blank, None).unwrap();
        let ds = b.freeze().expect("freeze");
        let mut ctx = EvalCtx::new(&ds);
        let bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/v")),
                object: TermPattern::Variable(Variable::new("n")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(bgp),
            variables: vec![],
            aggregates: vec![(
                Variable::new("g"),
                AggregateExpression::new(
                    AggregateFunction::GroupConcat,
                    vec![Expression::Variable(Variable::new("n"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let seq = eval(&group, &mut ctx).expect("group_concat blank");
        assert_eq!(seq.len(), 1);
        let col = seq.schema.index_of(&Variable::new("g")).unwrap();
        assert!(
            seq.rows[0][col].is_none(),
            "GROUP_CONCAT over a blank-node value must poison to unbound"
        );
    }

    /// A row whose aggregate ARGUMENT is honestly unbound (an `OPTIONAL` that
    /// did not match) is skipped by every unary built-in — never counted,
    /// never folded, never an error — while `COUNT(*)` (which folds the whole
    /// SOLUTION, not this one expression) still counts that row. Dataset:
    /// `:a`/`:b`/`:c` each `rdf:type :Thing`; only `:a`(30)/`:b`(17) also carry
    /// `:n`; `:c` has none, so `OPTIONAL { ?s :n ?n }` leaves `?n` unbound on
    /// `:c`'s row.
    #[test]
    fn aggregates_skip_unbound_argument_rows_but_count_star_does_not() {
        use purrdf_core::RdfLiteral;
        let mut b = RdfDatasetBuilder::new();
        let ty = b.intern_iri("http://ex/type").unwrap();
        let thing = b.intern_iri("http://ex/Thing").unwrap();
        let n = b.intern_iri("http://ex/n").unwrap();
        for s in ["a", "b", "c"] {
            let subj = b.intern_iri(&format!("http://ex/{s}")).unwrap();
            b.push_quad(subj, ty, thing, None).unwrap();
        }
        for (s, lex) in [("a", "30"), ("b", "17")] {
            let subj = b.intern_iri(&format!("http://ex/{s}")).unwrap();
            let val = b
                .intern_literal(RdfLiteral {
                    lexical_form: lex.to_owned(),
                    datatype: Some(XINT.to_owned()),
                    language: None,
                    direction: None,
                })
                .unwrap();
            b.push_quad(subj, n, val, None).unwrap();
        }
        let ds = b.freeze().expect("freeze");
        let mut ctx = EvalCtx::new(&ds);

        let required = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/type")),
                object: TermPattern::NamedNode(NamedNode::new_unchecked("http://ex/Thing")),
            }],
        };
        let optional = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/n")),
                object: TermPattern::Variable(Variable::new("n")),
            }],
        };
        let inner = GraphPattern::LeftJoin {
            left: Child::new(required),
            right: Child::new(optional),
            expression: None,
        };
        let group = GraphPattern::Group {
            inner: Child::new(inner),
            variables: vec![],
            aggregates: vec![
                (
                    Variable::new("cnt_star"),
                    AggregateExpression::new(
                        AggregateFunction::Count,
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        false,
                    )
                    .expect("fixture: valid AggregateExpression"),
                ),
                (
                    Variable::new("cnt_n"),
                    AggregateExpression::new(
                        AggregateFunction::Count,
                        vec![Expression::Variable(Variable::new("n"))],
                        Vec::new(),
                        Vec::new(),
                        false,
                    )
                    .expect("fixture: valid AggregateExpression"),
                ),
                (
                    Variable::new("s"),
                    AggregateExpression::new(
                        AggregateFunction::Sum,
                        vec![Expression::Variable(Variable::new("n"))],
                        Vec::new(),
                        Vec::new(),
                        false,
                    )
                    .expect("fixture: valid AggregateExpression"),
                ),
                (
                    Variable::new("mn"),
                    AggregateExpression::new(
                        AggregateFunction::Min,
                        vec![Expression::Variable(Variable::new("n"))],
                        Vec::new(),
                        Vec::new(),
                        false,
                    )
                    .expect("fixture: valid AggregateExpression"),
                ),
                (
                    Variable::new("mx"),
                    AggregateExpression::new(
                        AggregateFunction::Max,
                        vec![Expression::Variable(Variable::new("n"))],
                        Vec::new(),
                        Vec::new(),
                        false,
                    )
                    .expect("fixture: valid AggregateExpression"),
                ),
            ],
        };
        let seq = eval(&group, &mut ctx).expect("group over optional");
        assert_eq!(seq.len(), 1);
        assert_eq!(
            agg_lex(&ds, &ctx, &seq, "cnt_star"),
            "3",
            "COUNT(*) counts every solution, including :c's unbound-?n row"
        );
        assert_eq!(
            agg_lex(&ds, &ctx, &seq, "cnt_n"),
            "2",
            "COUNT(?n) skips the unbound row"
        );
        assert_eq!(
            agg_lex(&ds, &ctx, &seq, "s"),
            "47",
            "SUM(?n) skips the unbound row (30 + 17)"
        );
        assert_eq!(agg_lex(&ds, &ctx, &seq, "mn"), "17");
        assert_eq!(agg_lex(&ds, &ctx, &seq, "mx"), "30");
    }

    /// [`sum_overflow_agrees_across_thread_pool_sizes`]'s multi-thread-pool
    /// harness (1/2/8/32 workers), reused for every OTHER unary built-in
    /// (`COUNT`, `AVG`, `MIN`, `MAX`, `SAMPLE`, `GROUP_CONCAT`) — not just
    /// `SUM` — over a group large enough to cross `PARALLEL_MIN_ROWS` so each
    /// pool size really does split the within-group fold into a different
    /// chunk count. Forced-sequential is the oracle; every pool size must
    /// reproduce it byte for byte.
    #[test]
    fn every_builtin_agrees_across_thread_pool_sizes() {
        use purrdf_core::RdfLiteral;
        const ROWS: i64 = 2000;
        let mut b = RdfDatasetBuilder::new();
        let val_pred = b.intern_iri("http://ex/val").unwrap();
        for i in 0..ROWS {
            let subj = b.intern_iri(&format!("http://ex/s{i}")).unwrap();
            let val = b
                .intern_literal(RdfLiteral {
                    lexical_form: i.to_string(),
                    datatype: Some(XINT.to_owned()),
                    language: None,
                    direction: None,
                })
                .unwrap();
            b.push_quad(subj, val_pred, val, None).unwrap();
        }
        let ds = b.freeze().expect("freeze");

        for function in [
            AggregateFunction::Count,
            AggregateFunction::Avg,
            AggregateFunction::Min,
            AggregateFunction::Max,
            AggregateFunction::Sample,
            AggregateFunction::GroupConcat,
        ] {
            let run = || eval_numeric_fold(&ds, function.clone());
            let sequential = {
                let _guard = crate::parallel::force_parallel_for_test(false);
                run()
            };
            for threads in [1_usize, 2, 8, 32] {
                let pool = purrdf_par::Pool::builder()
                    .threads(threads)
                    .build()
                    .expect("building a fixed-size pool");
                let observed = pool
                    .install(|| {
                        assert_eq!(purrdf_par::current_num_threads(), threads);
                        let _guard = crate::parallel::force_parallel_for_test(true);
                        run()
                    })
                    .expect("the pool is installed from outside every pool");
                assert_eq!(
                    observed, sequential,
                    "{function:?} disagreed at {threads} worker(s): expected {sequential:?}, \
                     got {observed:?}"
                );
            }
        }
    }

    /// A minimal `OrderDependent` custom aggregate: collects each row's single
    /// argument's lexical form into an ordered `Vec<String>`, `combine` appending
    /// the LATER partial's list after the earlier one's (never sorted, never
    /// deduped) — a "list collector", exactly the shape
    /// `crate::agg_fn`'s module docs use as the running example of a fold whose
    /// answer depends on row order. `finish` joins with `;` so the test can
    /// compare a single string.
    struct ListCollector {
        items: Vec<String>,
    }

    impl crate::agg_fn::AggregateAccumulator for ListCollector {
        fn step(&mut self, args: &[TermValue]) -> Result<(), EvalError> {
            if let Some(TermValue::Literal { lexical_form, .. }) = args.first() {
                self.items.push(lexical_form.clone());
            }
            Ok(())
        }
        fn combine(
            &mut self,
            other: Box<dyn crate::agg_fn::AggregateAccumulator>,
        ) -> Result<(), EvalError> {
            // An ordered list join IS its own sufficient merge state (see
            // `crate::agg_fn`'s "Merging structural state" module docs), so —
            // exactly like `agg_fn`'s own `SumAccumulator` test fixture — this
            // finishes the other partial through the same public surface a
            // caller has and re-derives its item list from that, rather than
            // reaching for `into_any`'s downcast escape hatch.
            if let Some(TermValue::Literal { lexical_form, .. }) = other.finish()?
                && !lexical_form.is_empty()
            {
                self.items
                    .extend(lexical_form.split(';').map(str::to_owned));
            }
            Ok(())
        }
        fn into_any(self: Box<Self>) -> Box<dyn std::any::Any + Send> {
            self
        }
        fn finish(self: Box<Self>) -> Result<Option<TermValue>, EvalError> {
            Ok(Some(TermValue::typed_literal(
                self.items.join(";"),
                "http://www.w3.org/2001/XMLSchema#string",
            )))
        }
    }

    struct ListCollectorAggregate;

    impl crate::agg_fn::CustomAggregate for ListCollectorAggregate {
        fn arity(&self) -> crate::user_fn::Arity {
            crate::user_fn::Arity::Exact(1)
        }
        fn volatility(&self) -> Volatility {
            Volatility::Stable
        }
        fn algebraic_class(&self) -> crate::agg_fn::AlgebraicClass {
            crate::agg_fn::AlgebraicClass::OrderDependent
        }
        fn state_bound(&self) -> u64 {
            256
        }
        fn init(
            &self,
            _scalarvals: &[(String, TermValue)],
        ) -> Box<dyn crate::agg_fn::AggregateAccumulator> {
            Box::new(ListCollector { items: Vec::new() })
        }
    }

    const LIST_COLLECTOR_IRI: &str = "http://example.org/agg#listCollector";

    /// A large single-group `OrderDependent` CUSTOM aggregate, folded via
    /// `eval_custom_aggregate`'s within-group chunked path
    /// ([`crate::agg_fn::AggregateAccumulator::combine`], driven by
    /// `crate::parallel::par_chunk_reduce_init`), must agree byte-for-byte
    /// between forced-parallel and forced-sequential — the custom-aggregate
    /// counterpart of [`within_group_chunked_fold_forced_parallel_and_sequential_agree`]
    /// above, proving `combine_contained`'s chunk-order contract holds through
    /// the FULL host-extension seam (panic containment included), not just the
    /// crate's own built-in fold.
    #[test]
    fn within_group_custom_aggregate_chunked_fold_forced_parallel_and_sequential_agree() {
        use purrdf_core::RdfLiteral;
        const ROWS: i64 = 3000;

        let mut b = RdfDatasetBuilder::new();
        let val_pred = b.intern_iri("http://ex/val").unwrap();
        for i in 0..ROWS {
            let subj = b.intern_iri(&format!("http://ex/s{i}")).unwrap();
            let val = b.intern_literal(RdfLiteral::simple(i.to_string())).unwrap();
            b.push_quad(subj, val_pred, val, None).unwrap();
        }
        let ds = b.freeze().expect("freeze");

        let mut registry = crate::agg_fn::AggregateRegistry::default();
        registry.register(LIST_COLLECTOR_IRI, Arc::new(ListCollectorAggregate));

        let inner = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/val")),
                object: TermPattern::Variable(Variable::new("val")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(inner),
            variables: vec![],
            aggregates: vec![(
                Variable::new("g"),
                AggregateExpression::new(
                    AggregateFunction::Custom(NamedNode::new_unchecked(LIST_COLLECTOR_IRI)),
                    vec![Expression::Variable(Variable::new("val"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };

        let run = |forced: bool, chunk: usize| {
            let _parallel_guard = crate::parallel::force_parallel_for_test(forced);
            let _chunk_guard = crate::parallel::force_chunk_size_for_test(chunk);
            let mut ctx = EvalCtx::new(&ds).with_aggregates(&registry);
            let seq = eval(&group, &mut ctx).expect("eval");
            agg_lex(&ds, &ctx, &seq, "g")
        };

        let sequential = run(false, 64);
        let parallel = run(true, 53);
        assert_eq!(sequential, parallel);
        let expected = (0..ROWS)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(";");
        assert_eq!(sequential, expected);
    }

    /// `crate::stat_agg::FIRST` (`Volatility::Stable`) over a single implicit
    /// group large enough to cross the within-group chunk threshold: forced
    /// parallel and forced sequential must agree byte-for-byte, proving
    /// `FirstAccumulator::combine`'s "earlier chunk wins" merge is correct
    /// under `crate::parallel::par_chunk_reduce_init`'s fixed chunk-order
    /// reduce — the custom-aggregate-set counterpart of
    /// `within_group_custom_aggregate_chunked_fold_forced_parallel_and_sequential_agree`
    /// above, using a REAL first-party member instead of a test fixture.
    #[test]
    fn stat_agg_first_chunked_fold_forced_parallel_and_sequential_agree() {
        use purrdf_core::RdfLiteral;
        const ROWS: i64 = 3000;
        const NS: &str = "http://example.org/agg/";

        let mut b = RdfDatasetBuilder::new();
        let val_pred = b.intern_iri("http://ex/val").unwrap();
        for i in 0..ROWS {
            let subj = b.intern_iri(&format!("http://ex/s{i}")).unwrap();
            let val = b.intern_literal(RdfLiteral::simple(i.to_string())).unwrap();
            b.push_quad(subj, val_pred, val, None).unwrap();
        }
        let ds = b.freeze().expect("freeze");

        let mut registry = crate::agg_fn::AggregateRegistry::default();
        registry.register_statistical_aggregates(NS);

        let inner = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/val")),
                object: TermPattern::Variable(Variable::new("val")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(inner),
            variables: vec![],
            aggregates: vec![(
                Variable::new("g"),
                AggregateExpression::new(
                    AggregateFunction::Custom(NamedNode::new_unchecked(format!("{NS}FIRST"))),
                    vec![Expression::Variable(Variable::new("val"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };

        let run = |forced: bool, chunk: usize| {
            let _parallel_guard = crate::parallel::force_parallel_for_test(forced);
            let _chunk_guard = crate::parallel::force_chunk_size_for_test(chunk);
            let mut ctx = EvalCtx::new(&ds).with_aggregates(&registry);
            let seq = eval(&group, &mut ctx).expect("eval");
            agg_lex(&ds, &ctx, &seq, "g")
        };

        let sequential = run(false, 64);
        let parallel = run(true, 53);
        assert_eq!(sequential, parallel);
        assert_eq!(
            sequential, "0",
            "FIRST over row order s0..s2999 is s0's value"
        );
    }

    /// Build a large single-implicit-group dataset of `ROWS` `xsd:integer`
    /// `ex:val` values (`?s0 ex:val 0`, …, `?s{ROWS-1} ex:val (ROWS-1)`) — the
    /// common fixture shape every `stat_agg` within-group chunked-fold
    /// determinism pin below shares with [`stat_agg_first_chunked_fold_forced_parallel_and_sequential_agree`].
    fn stat_agg_integer_sequence_dataset(rows: i64) -> Arc<RdfDataset> {
        use purrdf_core::RdfLiteral;
        use purrdf_xsd::datatype::XSD_INTEGER as XINT;

        let mut b = RdfDatasetBuilder::new();
        let val_pred = b.intern_iri("http://ex/val").unwrap();
        for i in 0..rows {
            let subj = b.intern_iri(&format!("http://ex/s{i}")).unwrap();
            let val = b
                .intern_literal(RdfLiteral {
                    lexical_form: i.to_string(),
                    datatype: Some(XINT.to_owned()),
                    language: None,
                    direction: None,
                })
                .unwrap();
            b.push_quad(subj, val_pred, val, None).unwrap();
        }
        b.freeze().expect("freeze")
    }

    /// Evaluate a single-argument `AGG(<{NS}{local}>, ?val)` over `ds`'s implicit
    /// group, once forced sequential and once forced parallel with a small chunk
    /// size, returning `(sequential, forced_parallel)` — the shared driver every
    /// `stat_agg_*_chunked_fold_forced_parallel_and_sequential_agree` test below
    /// uses.
    fn stat_agg_run_single_arg(
        ds: &Arc<RdfDataset>,
        registry: &crate::agg_fn::AggregateRegistry,
        iri: &str,
    ) -> (String, String) {
        let inner = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/val")),
                object: TermPattern::Variable(Variable::new("val")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(inner),
            variables: vec![],
            aggregates: vec![(
                Variable::new("g"),
                AggregateExpression::new(
                    AggregateFunction::Custom(NamedNode::new_unchecked(iri)),
                    vec![Expression::Variable(Variable::new("val"))],
                    Vec::new(),
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };
        let run = |forced: bool, chunk: usize| {
            let _parallel_guard = crate::parallel::force_parallel_for_test(forced);
            let _chunk_guard = crate::parallel::force_chunk_size_for_test(chunk);
            let mut ctx = EvalCtx::new(ds).with_aggregates(registry);
            let seq = eval(&group, &mut ctx).expect("eval");
            agg_lex(ds, &ctx, &seq, "g")
        };
        (run(false, 64), run(true, 53))
    }

    /// `crate::stat_agg::MEDIAN` — now `Volatility::Stable` (see that module's
    /// "Real merges via `AggregateAccumulator::into_any`" docs) — over a large
    /// single group must agree byte-for-byte between forced-parallel and
    /// forced-sequential: the determinism pin that a finish-only `combine`
    /// could never support, now exercising `MedianAccumulator::combine`'s real
    /// value-list merge through the within-group chunked fold.
    #[test]
    fn stat_agg_median_chunked_fold_forced_parallel_and_sequential_agree() {
        const ROWS: i64 = 3000;
        const NS: &str = "http://example.org/agg/";

        let ds = stat_agg_integer_sequence_dataset(ROWS);
        let mut registry = crate::agg_fn::AggregateRegistry::default();
        registry.register_statistical_aggregates(NS);

        let (sequential, forced_parallel) =
            stat_agg_run_single_arg(&ds, &registry, &format!("{NS}MEDIAN"));
        assert_eq!(
            sequential, forced_parallel,
            "MEDIAN's chunked within-group fold must agree with the sequential one"
        );
        assert_eq!(
            sequential, "1499.5",
            "median of 0..2999 is the mean of the two middle values 1499 and 1500"
        );
    }

    /// `rows` `xsd:dayTimeDuration` literals `P0D, P2D, P4D, ..., P(2*(rows-1))D`
    /// — [`stat_agg_integer_sequence_dataset`]'s duration counterpart, used by
    /// the `crate::stat_agg`'s duration-extension forced-parallel test below.
    /// The `2 *` step keeps the eventual `MEDIAN` midpoint an EXACT whole-day
    /// value (see `crate::stat_agg`'s own
    /// `median_over_pure_day_time_duration_even_group_is_the_midpoint` unit
    /// test for the same reasoning at unit-test scale), so the pinned answer
    /// does not depend on sub-day duration canonicalization.
    fn stat_agg_dt_duration_sequence_dataset(rows: i64) -> Arc<RdfDataset> {
        use purrdf_core::RdfLiteral;
        use purrdf_xsd::datatype::XSD_DAY_TIME_DURATION;

        let mut b = RdfDatasetBuilder::new();
        let val_pred = b.intern_iri("http://ex/val").unwrap();
        for i in 0..rows {
            let subj = b.intern_iri(&format!("http://ex/s{i}")).unwrap();
            let val = b
                .intern_literal(RdfLiteral {
                    lexical_form: format!("P{}D", 2 * i),
                    datatype: Some(XSD_DAY_TIME_DURATION.to_owned()),
                    language: None,
                    direction: None,
                })
                .unwrap();
            b.push_quad(subj, val_pred, val, None).unwrap();
        }
        b.freeze().expect("freeze")
    }

    /// `crate::stat_agg::MEDIAN`'s `xsd:duration` extension (see that module's
    /// "The `xsd:duration` extension" doc section) over a group large enough
    /// to cross `crate::parallel::PARALLEL_MIN_ROWS`, exercising the REAL
    /// `crate::parallel::par_chunk_reduce_init` chunked fold — forced-parallel
    /// and forced-sequential must agree byte-for-byte, the same determinism
    /// pin [`stat_agg_median_chunked_fold_forced_parallel_and_sequential_agree`]
    /// makes for the numeric case.
    #[test]
    fn stat_agg_median_duration_chunked_fold_forced_parallel_and_sequential_agree() {
        const ROWS: i64 = 3000;
        const NS: &str = "http://example.org/agg/";

        let ds = stat_agg_dt_duration_sequence_dataset(ROWS);
        let mut registry = crate::agg_fn::AggregateRegistry::default();
        registry.register_statistical_aggregates(NS);

        let (sequential, forced_parallel) =
            stat_agg_run_single_arg(&ds, &registry, &format!("{NS}MEDIAN"));
        assert_eq!(
            sequential, forced_parallel,
            "MEDIAN's duration chunked within-group fold must agree with the sequential one"
        );
        assert_eq!(
            sequential, "P2999D",
            "median of P0D, P2D, .., P5998D is the midpoint of the two middle values P2998D and P3000D"
        );
    }

    /// `crate::stat_agg::LAST`'s counterpart of
    /// [`stat_agg_first_chunked_fold_forced_parallel_and_sequential_agree`]: over a
    /// large single group, forced-parallel and forced-sequential must agree, AND
    /// the answer must be the group's LAST row, not its first — the one outcome
    /// that would be silently wrong (with no local symptom — see
    /// `crate::stat_agg`'s "FIRST/LAST" doc section) if
    /// `crate::parallel::par_chunk_reduce_init`'s chunk-index-order reduce were
    /// ever reversed, or if `LastAccumulator::combine`'s "`other` is always the
    /// later chunk" assumption stopped holding.
    #[test]
    fn stat_agg_last_chunked_fold_forced_parallel_and_sequential_agree() {
        const ROWS: i64 = 3000;
        const NS: &str = "http://example.org/agg/";

        let ds = stat_agg_integer_sequence_dataset(ROWS);
        let mut registry = crate::agg_fn::AggregateRegistry::default();
        registry.register_statistical_aggregates(NS);

        let (sequential, forced_parallel) =
            stat_agg_run_single_arg(&ds, &registry, &format!("{NS}LAST"));
        assert_eq!(
            sequential, forced_parallel,
            "LAST's chunked within-group fold must agree with the sequential one"
        );
        assert_eq!(
            sequential, "2999",
            "LAST over row order s0..s2999 is s2999's value"
        );
    }

    /// `crate::stat_agg::MODE` over a large single group where 1000 of the 3000
    /// rows share one value (`7`) and the rest are each unique: no matter how
    /// the group is chunked, `ModeAccumulator::combine`'s count-map-by-
    /// concatenation merge must recover the SAME winning value with the SAME
    /// count, so forced-parallel and forced-sequential must agree.
    #[test]
    fn stat_agg_mode_chunked_fold_forced_parallel_and_sequential_agree() {
        use purrdf_core::RdfLiteral;
        const ROWS: i64 = 3000;
        const REPEATED_UP_TO: i64 = 1000;
        use purrdf_xsd::datatype::XSD_INTEGER as XINT;
        const NS: &str = "http://example.org/agg/";

        let mut b = RdfDatasetBuilder::new();
        let val_pred = b.intern_iri("http://ex/val").unwrap();
        for i in 0..ROWS {
            let subj = b.intern_iri(&format!("http://ex/s{i}")).unwrap();
            let v = if i < REPEATED_UP_TO { 7 } else { i };
            let val = b
                .intern_literal(RdfLiteral {
                    lexical_form: v.to_string(),
                    datatype: Some(XINT.to_owned()),
                    language: None,
                    direction: None,
                })
                .unwrap();
            b.push_quad(subj, val_pred, val, None).unwrap();
        }
        let ds = b.freeze().expect("freeze");

        let mut registry = crate::agg_fn::AggregateRegistry::default();
        registry.register_statistical_aggregates(NS);

        let (sequential, forced_parallel) =
            stat_agg_run_single_arg(&ds, &registry, &format!("{NS}MODE"));
        assert_eq!(
            sequential, forced_parallel,
            "MODE's chunked within-group fold must agree with the sequential one"
        );
        assert_eq!(
            sequential, "7",
            "7 occurs 1000 times, every other value exactly once"
        );
    }

    /// `crate::stat_agg::VAR_POP`/`STDDEV_POP` over a large single group built
    /// by repeating the module's own known 8-value dataset (population variance
    /// exactly `4`, population stddev exactly `2`) 400 times: repetition does
    /// not change either statistic, so this pins BOTH that
    /// `MomentsAccumulator::combine`'s `(n, Σx, Σx²)` merge agrees between
    /// forced-parallel and forced-sequential AND that it stays byte-exact —
    /// the moments family's own chunked-fold counterpart to `stat_agg.rs`'s
    /// `var_pop_matches_the_known_dataset` test.
    #[test]
    fn stat_agg_moments_chunked_fold_forced_parallel_and_sequential_agree() {
        use purrdf_core::RdfLiteral;
        const KNOWN: [i64; 8] = [2, 4, 4, 4, 5, 5, 7, 9];
        const REPEATS: i64 = 400;
        use purrdf_xsd::datatype::XSD_INTEGER as XINT;
        const NS: &str = "http://example.org/agg/";

        let mut b = RdfDatasetBuilder::new();
        let val_pred = b.intern_iri("http://ex/val").unwrap();
        let mut i = 0i64;
        for _ in 0..REPEATS {
            for &v in &KNOWN {
                let subj = b.intern_iri(&format!("http://ex/s{i}")).unwrap();
                let val = b
                    .intern_literal(RdfLiteral {
                        lexical_form: v.to_string(),
                        datatype: Some(XINT.to_owned()),
                        language: None,
                        direction: None,
                    })
                    .unwrap();
                b.push_quad(subj, val_pred, val, None).unwrap();
                i += 1;
            }
        }
        let ds = b.freeze().expect("freeze");

        let mut registry = crate::agg_fn::AggregateRegistry::default();
        registry.register_statistical_aggregates(NS);

        let (var_sequential, var_forced_parallel) =
            stat_agg_run_single_arg(&ds, &registry, &format!("{NS}VAR_POP"));
        assert_eq!(
            var_sequential, var_forced_parallel,
            "VAR_POP's chunked within-group fold must agree with the sequential one"
        );
        assert_eq!(
            var_sequential, "4.0",
            "population variance of REPEATS copies of the known dataset is still exactly 4"
        );

        let (stddev_sequential, stddev_forced_parallel) =
            stat_agg_run_single_arg(&ds, &registry, &format!("{NS}STDDEV_POP"));
        assert_eq!(
            stddev_sequential, stddev_forced_parallel,
            "STDDEV_POP's chunked within-group fold must agree with the sequential one"
        );
        assert_eq!(
            stddev_sequential, "2.0E0",
            "population stddev of REPEATS copies of the known dataset is still exactly 2"
        );
    }

    /// `crate::stat_agg::TOPK` over the same 3000-row unique-value sequence
    /// [`stat_agg_median_chunked_fold_forced_parallel_and_sequential_agree`]
    /// uses, asking for the top 3: the true top-3 values (`2999`, `2998`,
    /// `2997`) may fall in different chunks depending on the (forced) chunk
    /// size, so this specifically exercises `TopKAccumulator::combine`'s
    /// bounded-structure merge (`insert_bounded` applied across chunk
    /// boundaries, not just within one chunk's `step` sequence).
    #[test]
    fn stat_agg_topk_chunked_fold_forced_parallel_and_sequential_agree() {
        const ROWS: i64 = 3000;
        use purrdf_xsd::datatype::XSD_INTEGER as XINT;
        const NS: &str = "http://example.org/agg/";

        let ds = stat_agg_integer_sequence_dataset(ROWS);
        let mut registry = crate::agg_fn::AggregateRegistry::default();
        registry.register_statistical_aggregates(NS);

        let inner = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new("s")),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked("http://ex/val")),
                object: TermPattern::Variable(Variable::new("val")),
            }],
        };
        let group = GraphPattern::Group {
            inner: Child::new(inner),
            variables: vec![],
            aggregates: vec![(
                Variable::new("g"),
                AggregateExpression::new(
                    AggregateFunction::Custom(NamedNode::new_unchecked(format!("{NS}TOPK"))),
                    vec![Expression::Variable(Variable::new("val"))],
                    vec![(
                        "K".to_owned(),
                        purrdf_sparql_algebra::Literal::new_typed(
                            "3",
                            NamedNode::new_unchecked(XINT),
                        ),
                    )],
                    Vec::new(),
                    false,
                )
                .expect("fixture: valid AggregateExpression"),
            )],
        };

        let run = |forced: bool, chunk: usize| {
            let _parallel_guard = crate::parallel::force_parallel_for_test(forced);
            let _chunk_guard = crate::parallel::force_chunk_size_for_test(chunk);
            let mut ctx = EvalCtx::new(&ds).with_aggregates(&registry);
            let seq = eval(&group, &mut ctx).expect("eval");
            agg_lex(&ds, &ctx, &seq, "g")
        };

        let sequential = run(false, 64);
        let forced_parallel = run(true, 53);
        assert_eq!(
            sequential, forced_parallel,
            "TOPK's chunked within-group fold must agree with the sequential one"
        );
        assert_eq!(
            sequential, "2999 2998 2997",
            "the true top 3 of 0..2999, descending"
        );
    }
}

/// `SUM`/`AVG` are the §18.5.1.3 chain, bit for bit, on the parallel path too —
/// see [`fold_numeric`]'s law and [`NumericSummary`]'s proof.
#[cfg(test)]
mod numeric_chain_tests {
    use super::*;
    use purrdf_testkit::rng::splitmix64_next;

    use purrdf_xsd::datatype::XSD_DAY_TIME_DURATION as XDTD;
    use purrdf_xsd::datatype::XSD_DECIMAL as XDEC;
    use purrdf_xsd::datatype::XSD_DOUBLE as XDBL;
    use purrdf_xsd::datatype::XSD_FLOAT as XFLT;
    use purrdf_xsd::datatype::XSD_INTEGER as XINT;
    use purrdf_xsd::datatype::XSD_STRING as XSTR;

    fn lit(lexical: &str, datatype: &str) -> TermValue {
        TermValue::Literal {
            lexical_form: lexical.to_owned(),
            datatype: datatype.to_owned(),
            language: None,
            direction: None,
        }
    }

    /// The sequential chain's answer: every fork gate held shut.
    fn sequential(aggregate: ValueAggregate, values: &[TermValue]) -> Option<TermValue> {
        let _guard = crate::parallel::force_parallel_for_test(false);
        fold_values(aggregate, values).expect("fold")
    }

    /// The chunked answer, forced parallel at `chunk` rows per chunk (`None`:
    /// the production chunk plan).
    fn parallel(
        aggregate: ValueAggregate,
        values: &[TermValue],
        chunk: Option<usize>,
    ) -> Option<TermValue> {
        let _parallel = crate::parallel::force_parallel_for_test(true);
        let _chunk = chunk.map(crate::parallel::force_chunk_size_for_test);
        fold_values(aggregate, values).expect("fold")
    }

    /// What the pre-fix implementation answered: each chunk folded on its own,
    /// the partials added through `combine_owned` in chunk order — the tree of
    /// partial sums this module no longer computes. The observing oracle for
    /// the property test below: it must disagree with the chain somewhere, or
    /// the test could not tell the fix from the defect.
    fn partial_sum_tree(
        values: &[TermValue],
        chunk: usize,
        aggregate: ValueAggregate,
    ) -> Option<TermValue> {
        let workspace = crate::WorkspaceCapability::resident();
        let mut acc = Some(NumericFold::Empty);
        for part in values.chunks(chunk.max(1)) {
            let next = numeric_chain_admitted(part, &workspace).expect("resident chain");
            acc = match (acc, next) {
                (Some(a), Some(b)) => {
                    NumericFold::combine_admitted(a, b, &workspace).expect("resident partial tree")
                }
                _ => None,
            };
        }
        let fold = acc?;
        let value = match aggregate {
            ValueAggregate::Avg => fold.finish_avg_admitted(
                DivisionPolicy::xsd_default(),
                &mut |code| panic!("the default policy never refuses: {code:?}"),
                &workspace,
            ),
            _ => fold.finish_sum_admitted(&workspace),
        }
        .expect("resident aggregate rendering")?;
        Some(value.into_parts().0)
    }

    fn double_bits(value: Option<&TermValue>) -> u64 {
        match value.and_then(xsd_of) {
            Some(XsdValue::Double(d)) => d.to_bits(),
            other => panic!("expected an xsd:double answer, got {other:?}"),
        }
    }

    /// The witness: over `{−3, −2^53, −1, −0.7}` every left-to-right chain
    /// gives `−9007199254740996`; the tree `(a+b)+(c+d)` gives
    /// `−9007199254740998`.
    fn witness() -> [TermValue; 4] {
        [
            lit("-3.0e0", XDBL),
            lit("-9007199254740992.0e0", XDBL),
            lit("-1.0e0", XDBL),
            lit("-0.7e0", XDBL),
        ]
    }

    const CHAIN_VALUE: f64 = -9_007_199_254_740_996.0;

    #[test]
    fn the_witness_group_sums_to_the_chain_value() {
        let group = witness();
        let answer = sequential(ValueAggregate::Sum, &group);
        assert_eq!(double_bits(answer.as_ref()), CHAIN_VALUE.to_bits());
        // Two chunks of two: the tree the old combine built.
        assert_eq!(
            double_bits(parallel(ValueAggregate::Sum, &group, Some(2)).as_ref()),
            CHAIN_VALUE.to_bits()
        );
        // The refused side of the pair: the partial-sum tree really is a
        // different number here.
        let tree = partial_sum_tree(&group, 2, ValueAggregate::Sum);
        assert_eq!(
            double_bits(tree.as_ref()),
            (-9_007_199_254_740_998.0_f64).to_bits()
        );
    }

    /// The witness inside a group above `PARALLEL_MIN_ROWS`, straddling a
    /// production chunk boundary, so the real parallel path runs unforced.
    #[test]
    fn a_large_group_containing_the_witness_sums_to_the_chain_value() {
        const ROWS: usize = 2048;
        const { assert!(ROWS > crate::parallel::PARALLEL_MIN_ROWS) };
        let chunk = crate::parallel::planned_aggregate_chunk_count(false, ROWS);
        let chunk_size = ROWS / chunk;
        let mut group = vec![lit("0.0e0", XDBL); ROWS];
        let [a, b, c, d] = witness();
        group[chunk_size - 2] = a;
        group[chunk_size - 1] = b;
        group[chunk_size] = c;
        group[chunk_size + 1] = d;
        let answer = fold_values(ValueAggregate::Sum, &group).expect("fold");
        assert_eq!(double_bits(answer.as_ref()), CHAIN_VALUE.to_bits());
        assert_eq!(answer, sequential(ValueAggregate::Sum, &group));
        assert_ne!(
            double_bits(partial_sum_tree(&group, chunk_size, ValueAggregate::Sum).as_ref()),
            CHAIN_VALUE.to_bits(),
            "the production chunk plan splits the witness"
        );
        assert_eq!(
            fold_values(ValueAggregate::Avg, &group).expect("fold"),
            sequential(ValueAggregate::Avg, &group)
        );
    }

    /// A decimal group whose chain passes the `i128` mantissa at a prefix a
    /// partial-sum tree steps around: `1e38 + 1e38` leaves the bounded variant,
    /// while the tree `1e38 + (1e38 + −1e38)` does not. Both are exact, so the
    /// parallel fold answers the chain's value; so does the neighbouring group
    /// that never leaves the bounded variant.
    #[test]
    fn a_decimal_sum_past_the_mantissa_agrees_in_parallel() {
        const ROWS: usize = 2048;
        let chunk_size = ROWS / crate::parallel::planned_aggregate_chunk_count(false, ROWS);
        let big = "100000000000000000000000000000000000000";
        // A computed whole decimal carries its point.
        let sum = format!("{big}.0");
        let mut group = vec![lit("0", XDEC); ROWS];
        group[chunk_size - 1] = lit(big, XDEC);
        group[chunk_size] = lit(big, XDEC);
        group[chunk_size + 1] = lit(&format!("-{big}"), XDEC);
        assert_eq!(
            sequential(ValueAggregate::Sum, &group),
            Some(lit(&sum, XDEC))
        );
        assert_eq!(
            partial_sum_tree(&group, chunk_size, ValueAggregate::Sum),
            Some(lit(&sum, XDEC)),
            "the tree and the chain are both exact"
        );
        assert_eq!(
            fold_values(ValueAggregate::Sum, &group).expect("fold"),
            Some(lit(&sum, XDEC))
        );

        let mut neighbour = group.clone();
        neighbour[chunk_size] = lit("0", XDEC);
        let expected = sequential(ValueAggregate::Sum, &neighbour);
        assert_eq!(expected, Some(lit("0.0", XDEC)));
        assert_eq!(
            fold_values(ValueAggregate::Sum, &neighbour).expect("fold"),
            expected
        );
    }

    /// The exact tiers stay on the parallel path: an integer group and a
    /// decimal group above the threshold merge every chunk partial exactly and
    /// replay no row, while a group whose magnitudes defeat the bound replays
    /// — and all three agree with the chain.
    #[test]
    fn exact_tiers_merge_in_parallel_and_only_unprovable_rows_replay() {
        const ROWS: usize = 4096;
        let chunks = crate::parallel::planned_aggregate_chunk_count(false, ROWS);
        assert!(chunks > 1);

        let integers: Vec<TermValue> = (0..ROWS)
            .map(|i| lit(&(i as i64 - 1000).to_string(), XINT))
            .collect();
        let decimals: Vec<TermValue> = (0..ROWS)
            .map(|i| lit(&format!("{}.{:02}", i % 97, i % 100), XDEC))
            .collect();
        for (group, label) in [(&integers, "integer"), (&decimals, "decimal")] {
            for aggregate in [ValueAggregate::Sum, ValueAggregate::Avg] {
                let expected = sequential(aggregate, group);
                take_numeric_fold_trace();
                let observed = fold_values(aggregate, group).expect("fold");
                let (merges, replayed) = take_numeric_fold_trace();
                assert_eq!(observed, expected, "{label} {aggregate:?}");
                assert_eq!(merges, chunks - 1, "{label}: every chunk merged exactly");
                assert_eq!(replayed, 0, "{label}: no row replayed");
            }
        }

        // 1e20 at scale 18 is 1e38: two of them overflow the bound (and the
        // chain), so their chunks replay row by row.
        let mut huge = decimals;
        huge[ROWS - 1] = lit("100000000000000000000", XDEC);
        huge[ROWS - 2] = lit("-99999999999999999999.999999999999999999", XDEC);
        let expected = sequential(ValueAggregate::Sum, &huge);
        take_numeric_fold_trace();
        let observed = fold_values(ValueAggregate::Sum, &huge).expect("fold");
        let (_, replayed) = take_numeric_fold_trace();
        assert_eq!(observed, expected);
        assert!(
            replayed > 0,
            "the unprovable chunk replays through the chain"
        );
    }

    /// An integer sum that has escaped `i128` promoted into an `xsd:float` sum
    /// rounds once, straight to `f32`: `(2^127 − 1) + (2^103 + 2)` is
    /// `(2^24 + 1) × 2^103 + 1`, just above an `f32` halfway point, so the sum
    /// is `(2^24 + 2) × 2^103`, not the `2^127` a detour through `f64` gives.
    #[test]
    fn an_escaped_integer_sum_joins_a_float_sum_correctly_rounded() {
        let group = [
            lit(&i128::MAX.to_string(), XINT),
            lit(&((1_i128 << 103) + 2).to_string(), XINT),
            lit("0", XFLT),
        ];
        let answer = sequential(ValueAggregate::Sum, &group);
        match answer.as_ref().and_then(xsd_of) {
            Some(XsdValue::Float(f)) => assert_eq!(f.to_bits(), (254 << 23) | 1),
            other => panic!("expected an xsd:float answer, got {other:?}"),
        }
    }

    /// One random numeric-ish literal. `mode` shapes the group's tier mix.
    fn draw(state: &mut u64, mode: u64) -> TermValue {
        let r = splitmix64_next(state);
        let pick = splitmix64_next(state);
        let small = (r % 2001) as i64 - 1000;
        let kind = match mode {
            0 => 0,        // integers only
            1 => pick % 3, // integers and decimals
            2 => pick % 8, // every tier
            3 => {
                // exact tiers with a rare float/double
                if pick.is_multiple_of(97) {
                    4 + pick % 2
                } else {
                    pick % 3
                }
            }
            4 => 4 + pick % 2,                         // doubles and floats
            _ => [0, 1, 4, 5, 6][(pick % 5) as usize], // every tier, nothing that poisons
        };
        match kind {
            0 => lit(&small.to_string(), XINT),
            1 => {
                let scale = (r >> 20) % 19;
                let mantissa = (r >> 8) as i64 % 1_000_000_000_000;
                lit(&decimal_lexical(i128::from(mantissa), scale as u32), XDEC)
            }
            2 => {
                // near the i128 ceiling: BigInt territory, and overflow-prone
                // once a decimal joins
                let magnitude = i128::MAX - i128::from(r % 1000);
                let value = if pick.is_multiple_of(2) {
                    magnitude
                } else {
                    -magnitude
                };
                lit(&value.to_string(), XINT)
            }
            4 => {
                // doubles around 2^53 and small fractions: rounding-sensitive
                let base =
                    [9_007_199_254_740_992.0_f64, 0.7, 3.0, 1.0e16, 1.0e-3][(r % 5) as usize];
                let sign = if pick.is_multiple_of(3) { -1.0 } else { 1.0 };
                let jitter = ((r >> 32) % 7) as f64;
                lit(&format!("{:e}", sign * (base + jitter)), XDBL)
            }
            5 => lit(&format!("{:e}", (small as f32) * 0.37), XFLT),
            6 => lit(&format!("{:e}", f64::from_bits(r >> 2) * 0.0), XDBL),
            _ => {
                if pick.is_multiple_of(5) {
                    lit("P1D", XDTD)
                } else if pick.is_multiple_of(7) {
                    lit("not a number", XSTR)
                } else {
                    lit(&small.to_string(), XINT)
                }
            }
        }
    }

    fn decimal_lexical(mantissa: i128, scale: u32) -> String {
        let sign = if mantissa < 0 { "-" } else { "" };
        let digits = mantissa.unsigned_abs().to_string();
        let scale = scale as usize;
        if scale == 0 {
            return format!("{sign}{digits}");
        }
        let padded = format!("{digits:0>width$}", width = scale + 1);
        let (int_part, frac_part) = padded.split_at(padded.len() - scale);
        format!("{sign}{int_part}.{frac_part}")
    }

    /// Property: over random mixed-tier groups of sizes around and above the
    /// threshold, the parallel `SUM`/`AVG` (production chunk plan and several
    /// forced chunk sizes) equals the sequential chain, bit for bit — and the
    /// partial-sum tree disagrees with the chain on some of those same groups,
    /// so the comparison observes the defect it guards against.
    #[test]
    fn parallel_sum_and_avg_equal_the_sequential_chain_bit_for_bit() {
        let mut state = 0x005E_ED5A_u64;
        let mut tree_disagreements = 0usize;
        let mut cases = 0usize;
        for &rows in &[1000_usize, 1024, 1025, 1100, 2048, 3001] {
            for mode in 0..6_u64 {
                for _ in 0..3 {
                    let group: Vec<TermValue> = (0..rows).map(|_| draw(&mut state, mode)).collect();
                    for aggregate in [ValueAggregate::Sum, ValueAggregate::Avg] {
                        let chain = sequential(aggregate, &group);
                        let unforced = fold_values(aggregate, &group).expect("fold");
                        assert_eq!(unforced, chain, "{rows} rows, mode {mode}, {aggregate:?}");
                        for chunk in [None, Some(1), Some(7), Some(100), Some(333)] {
                            let observed = parallel(aggregate, &group, chunk);
                            assert_eq!(
                                observed, chain,
                                "{rows} rows, mode {mode}, {aggregate:?}, chunk {chunk:?}"
                            );
                        }
                        for chunk in [7_usize, 100] {
                            if partial_sum_tree(&group, chunk, aggregate) != chain {
                                tree_disagreements += 1;
                            }
                        }
                        cases += 1;
                    }
                }
            }
        }
        assert!(cases > 0);
        assert!(
            tree_disagreements > 0,
            "no generated group separates the partial-sum tree from the chain"
        );
    }
}

#[cfg(test)]
mod sort_key_walk_tests {
    //! The sort-key projection and the total order over nested triple terms, checked
    //! against recursive references over every pair of generated terms; and two keys a
    //! hundred thousand levels deep, projected, compared and released on a thread with
    //! a 128 KiB stack.

    use super::{SortKey, TripleKey, project, project_shallow, shallow_order, total_order};
    use purrdf_core::{BlankScope, TermBox, TermValue};
    use std::cmp::Ordering;

    const EX: &str = "http://example.org/";
    use purrdf_xsd::datatype::XSD_INTEGER;
    use purrdf_xsd::datatype::XSD_STRING;
    const DEPTH: usize = 100_000;
    const SMALL_STACK: usize = 128 * 1024;

    /// A deterministic choice sequence.
    struct Choices {
        state: purrdf_testkit::rng::SplitMix64,
    }

    impl Choices {
        const fn new(seed: u64) -> Self {
            Self {
                state: purrdf_testkit::rng::SplitMix64::new(seed),
            }
        }

        /// One choice below `n`.
        fn choose(&mut self, n: usize) -> usize {
            self.state.below_usize(n)
        }
    }

    fn literal(lexical: &str, datatype: &str) -> TermValue {
        TermValue::Literal {
            lexical_form: lexical.to_owned(),
            datatype: datatype.to_owned(),
            language: None,
            direction: None,
        }
    }

    /// A generated term of every kind the order ranks, triple terms nested while
    /// `budget` lasts; `None` is an unbound cell.
    fn value(choices: &mut Choices, budget: &mut usize) -> Option<TermValue> {
        Some(match choices.choose(if *budget > 0 { 7 } else { 6 }) {
            0 => return None,
            1 => TermValue::Blank {
                label: ["a", "b"][choices.choose(2)].to_owned(),
                scope: BlankScope::DEFAULT,
            },
            2 => TermValue::Iri(format!("{EX}i{}", choices.choose(3))),
            3 => literal(["1", "2", "10"][choices.choose(3)], XSD_INTEGER),
            4 => literal(["a", "b"][choices.choose(2)], XSD_STRING),
            5 => literal(["[1, 2]", "[2]"][choices.choose(2)], purrdf_cdt::CDT_LIST),
            _ => {
                *budget -= 1;
                let component = |choices: &mut Choices, budget: &mut usize| {
                    value(choices, budget).unwrap_or_else(|| literal("u", XSD_STRING))
                };
                let s = component(choices, budget);
                let p = component(choices, budget);
                let o = component(choices, budget);
                TermValue::Triple {
                    s: TermBox::new(s),
                    p: TermBox::new(p),
                    o: TermBox::new(o),
                }
            }
        })
    }

    /// The recursive reference for [`project`].
    fn project_reference(value: Option<&TermValue>) -> SortKey<'_> {
        match value {
            Some(TermValue::Triple { s, p, o }) => SortKey::Triple(TripleKey::new(
                [s, p, o].map(|component| project_reference(Some(&**component))),
            )),
            other => project_shallow(other),
        }
    }

    /// The recursive reference for [`total_order`].
    fn total_order_reference(a: &SortKey<'_>, b: &SortKey<'_>) -> Ordering {
        match (a, b) {
            (SortKey::Triple(x), SortKey::Triple(y)) => total_order_reference(&x[0], &y[0])
                .then_with(|| total_order_reference(&x[1], &y[1]))
                .then_with(|| total_order_reference(&x[2], &y[2])),
            _ => shallow_order(a, b),
        }
    }

    /// A triple-term chain `depth` levels deep whose innermost object is the string
    /// `innermost`.
    fn chain(depth: usize, innermost: &str) -> TermValue {
        let mut term = literal(innermost, XSD_STRING);
        for _ in 0..depth {
            term = TermValue::Triple {
                s: TermBox::new(TermValue::Iri(format!("{EX}s"))),
                p: TermBox::new(TermValue::Iri(format!("{EX}p"))),
                o: TermBox::new(term),
            };
        }
        term
    }

    #[test]
    fn the_order_over_generated_terms_agrees_with_the_recursive_reference() {
        let mut choices = Choices::new(7);
        let values: Vec<Option<TermValue>> = (0..60)
            .map(|_| {
                let mut budget = 4;
                value(&mut choices, &mut budget)
            })
            .collect();
        let keys: Vec<SortKey<'_>> = values.iter().map(|v| project(v.as_ref())).collect();
        let references: Vec<SortKey<'_>> = values
            .iter()
            .map(|v| project_reference(v.as_ref()))
            .collect();
        for (i, (key_a, ref_a)) in keys.iter().zip(&references).enumerate() {
            for (j, (key_b, ref_b)) in keys.iter().zip(&references).enumerate() {
                let walked = total_order(key_a, key_b);
                assert_eq!(walked, total_order_reference(ref_a, ref_b), "{i} vs {j}");
                assert_eq!(walked, total_order(key_b, key_a).reverse(), "{i} vs {j}");
            }
        }
    }

    #[test]
    fn a_hundred_thousand_level_key_is_projected_compared_and_released_on_a_128_kib_stack() {
        purrdf_stack::on_stack(SMALL_STACK, || {
            let a = chain(DEPTH, "a");
            let b = chain(DEPTH, "b");
            let again = chain(DEPTH, "a");
            let shorter = chain(DEPTH - 1, "a");
            let (key_a, key_b, key_again, key_shorter) = (
                project(Some(&a)),
                project(Some(&b)),
                project(Some(&again)),
                project(Some(&shorter)),
            );
            assert_eq!(total_order(&key_a, &key_b), Ordering::Less);
            assert_eq!(total_order(&key_b, &key_a), Ordering::Greater);
            assert_eq!(total_order(&key_a, &key_again), Ordering::Equal);
            // At the innermost position the shorter chain holds a literal where the
            // other holds a triple term, and a literal ranks below a triple term.
            assert_eq!(total_order(&key_shorter, &key_a), Ordering::Less);
            drop((key_a, key_b, key_again, key_shorter));
        })
        .expect("spawn");
    }
}

/// The two `GRAPH` emptiness proofs against recursive readings of the same paths and
/// patterns, over generated shapes, and at a depth no recursive reading could reach on a
/// small stack.
#[cfg(test)]
mod emptiness_proof_tests {
    use purrdf_sparql_algebra::{
        Chain, Child, Expression, GraphPattern, NamedNode, NamedNodePattern, NegatedPathElement,
        PropertyFunctionCall, PropertyPathExpression as P, TermPattern, TriplePattern, Variable,
    };

    use super::{path_needs_an_edge, yields_nothing_without_rows_in_the_active_graph};

    // ── The recursive references ───────────────────────────────────────────────────

    fn reference_path(path: &P) -> bool {
        match path {
            P::NamedNode(_) | P::NegatedPropertySet(_) | P::Wildcard { .. } => true,
            P::Reverse(inner) | P::OneOrMore(inner) => reference_path(inner),
            P::Sequence(elements) => elements.iter().any(reference_path),
            P::Alternative(elements) => elements.iter().all(reference_path),
            P::Range { inner, min, max: _ } => *min >= 1 && reference_path(inner),
            P::ZeroOrMore(_) | P::ZeroOrOne(_) => false,
        }
    }

    fn reference_pattern(pattern: &GraphPattern) -> bool {
        match pattern {
            GraphPattern::Bgp { patterns } => !patterns.is_empty(),
            GraphPattern::Path { path, .. } => reference_path(path),
            GraphPattern::Join { left, right } => {
                reference_pattern(left) || reference_pattern(right)
            }
            GraphPattern::Union { arms } => arms.iter().all(reference_pattern),
            GraphPattern::LeftJoin { left, .. }
            | GraphPattern::Lateral { left, .. }
            | GraphPattern::Apply { left, .. }
            | GraphPattern::Minus { left, .. } => reference_pattern(left),
            GraphPattern::Filter { inner, .. }
            | GraphPattern::Extend { inner, .. }
            | GraphPattern::Unfold { inner, .. }
            | GraphPattern::Project { inner, .. }
            | GraphPattern::ProjectStar { inner, .. }
            | GraphPattern::Distinct { inner }
            | GraphPattern::Reduced { inner }
            | GraphPattern::OrderBy { inner, .. }
            | GraphPattern::Slice { inner, .. } => reference_pattern(inner),
            GraphPattern::Group {
                inner, variables, ..
            } => !variables.is_empty() && reference_pattern(inner),
            GraphPattern::Values { bindings, .. } => bindings.is_empty(),
            GraphPattern::Graph { .. }
            | GraphPattern::Service { .. }
            | GraphPattern::PropertyFunction(_) => false,
        }
    }

    // ── A deterministic shape generator ────────────────────────────────────────────

    struct Choices {
        state: purrdf_testkit::rng::SplitMix64,
        budget: usize,
    }

    impl Choices {
        const fn new(seed: u64) -> Self {
            Self {
                state: purrdf_testkit::rng::SplitMix64::new(seed),
                budget: 30,
            }
        }

        fn choose(&mut self, options: usize) -> usize {
            self.state.below_usize(options)
        }

        fn spend(&mut self) -> bool {
            if self.budget == 0 {
                return false;
            }
            self.budget -= 1;
            true
        }
    }

    fn iri(local: &str) -> NamedNode {
        NamedNode::new_unchecked(format!("http://example.org/{local}"))
    }

    fn var(name: &str) -> TermPattern {
        TermPattern::Variable(Variable::new(name))
    }

    fn path(choices: &mut Choices) -> P {
        if !choices.spend() {
            return P::NamedNode(iri("p"));
        }
        match choices.choose(11) {
            0 => P::NamedNode(iri("p")),
            1 => P::Reverse(Child::new(path(choices))),
            2 => P::OneOrMore(Child::new(path(choices))),
            3 => P::ZeroOrMore(Child::new(path(choices))),
            4 => P::ZeroOrOne(Child::new(path(choices))),
            5 => P::Sequence(Chain::try_from(vec![path(choices), path(choices)]).expect("two")),
            6 => P::Alternative(
                Chain::try_from(vec![path(choices), path(choices), path(choices)]).expect("three"),
            ),
            7 => P::NegatedPropertySet(vec![NegatedPathElement {
                predicate: iri("q"),
                inverse: choices.choose(2) == 0,
            }]),
            8 => P::Wildcard {
                namespace: (choices.choose(2) == 0).then(|| iri("")),
            },
            _ => P::Range {
                inner: Child::new(path(choices)),
                min: u32::from(choices.choose(2) != 0),
                max: Some(3),
            },
        }
    }

    fn bgp(choices: &mut Choices) -> GraphPattern {
        GraphPattern::Bgp {
            patterns: (0..choices.choose(3))
                .map(|_| TriplePattern {
                    subject: var("s"),
                    predicate: NamedNodePattern::NamedNode(iri("p")),
                    object: var("o"),
                })
                .collect(),
        }
    }

    fn pattern(choices: &mut Choices) -> GraphPattern {
        if !choices.spend() {
            return bgp(choices);
        }
        let expression = Expression::Variable(Variable::new("v"));
        match choices.choose(20) {
            0 | 1 => bgp(choices),
            2 | 3 => GraphPattern::Path {
                subject: var("s"),
                path: path(choices),
                object: var("o"),
            },
            4 => GraphPattern::Join {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            5 => GraphPattern::Union {
                arms: Chain::try_from(vec![pattern(choices), pattern(choices)]).expect("two"),
            },
            6 => GraphPattern::LeftJoin {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
                expression: None,
            },
            7 => GraphPattern::Lateral {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            8 => GraphPattern::Minus {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            9 => GraphPattern::Filter {
                expr: expression,
                inner: Child::new(pattern(choices)),
            },
            10 => GraphPattern::Extend {
                inner: Child::new(pattern(choices)),
                variable: Variable::new("x"),
                expression,
            },
            11 => GraphPattern::Unfold {
                inner: Child::new(pattern(choices)),
                expression,
                element: Variable::new("e"),
                companion: None,
            },
            12 => GraphPattern::Project {
                inner: Child::new(pattern(choices)),
                variables: vec![Variable::new("s")],
            },
            13 => GraphPattern::Distinct {
                inner: Child::new(pattern(choices)),
            },
            14 => GraphPattern::Slice {
                inner: Child::new(pattern(choices)),
                start: 0,
                length: Some(1),
            },
            15 => GraphPattern::Group {
                inner: Child::new(pattern(choices)),
                variables: (0..choices.choose(2)).map(|_| Variable::new("s")).collect(),
                aggregates: Vec::new(),
            },
            16 => GraphPattern::Values {
                variables: vec![Variable::new("s")],
                bindings: (0..choices.choose(2)).map(|_| vec![None]).collect(),
            },
            17 => GraphPattern::Graph {
                name: NamedNodePattern::Variable(Variable::new("g")),
                inner: Child::new(pattern(choices)),
            },
            18 => GraphPattern::Service {
                name: NamedNodePattern::NamedNode(iri("endpoint")),
                inner: Child::new(pattern(choices)),
                silent: false,
            },
            _ => GraphPattern::PropertyFunction(PropertyFunctionCall {
                iri: "http://example.org/rel".to_owned(),
                subject_args: vec![var("s")],
                object_args: vec![var("o")],
            }),
        }
    }

    // ── The tests ──────────────────────────────────────────────────────────────────

    /// Both proofs answer exactly what their recursive references answer, for every
    /// generated path and pattern — and the generator produces both answers of each.
    #[test]
    fn the_proofs_agree_with_their_recursive_references_on_generated_shapes() {
        let mut edge_needing = 0;
        let mut proven_empty = 0;
        for seed in 0..500_u64 {
            let mut choices = Choices::new(seed);
            let path = path(&mut choices);
            let needs = path_needs_an_edge(&path);
            assert_eq!(needs, reference_path(&path), "seed {seed}: {path:?}");
            edge_needing += usize::from(needs);

            let mut choices = Choices::new(seed.wrapping_mul(7919));
            let pattern = pattern(&mut choices);
            let proven = yields_nothing_without_rows_in_the_active_graph(&pattern);
            assert_eq!(
                proven,
                reference_pattern(&pattern),
                "seed {seed}: {pattern:?}"
            );
            proven_empty += usize::from(proven);
        }
        assert!(
            edge_needing > 25 && edge_needing < 475,
            "the generator produces paths that do and do not need an edge ({edge_needing} of 500)"
        );
        assert!(
            proven_empty > 25 && proven_empty < 475,
            "the generator produces patterns proven and not proven empty ({proven_empty} of 500)"
        );
    }

    /// A hop under a hundred thousand reversals, a zero-length match under as many, a
    /// pattern under a hundred thousand `DISTINCT`s and a join spine of that height are
    /// each proven — or left unproven — on a 128 KiB stack.
    #[test]
    fn a_hundred_thousand_level_shape_is_proven_on_a_128_kib_thread() {
        const DEPTH: usize = 100_000;
        let answers = purrdf_stack::on_stack(128 * 1024, || {
            let mut hop = P::NamedNode(iri("p"));
            let mut zero = P::ZeroOrMore(Child::new(P::NamedNode(iri("p"))));
            for _ in 0..DEPTH {
                hop = P::Reverse(Child::new(hop));
                zero = P::OneOrMore(Child::new(zero));
            }
            let mut distinct = GraphPattern::Bgp {
                patterns: vec![TriplePattern {
                    subject: var("s"),
                    predicate: NamedNodePattern::NamedNode(iri("p")),
                    object: var("o"),
                }],
            };
            let mut spine = GraphPattern::Values {
                variables: vec![Variable::new("s")],
                bindings: vec![vec![None]],
            };
            for _ in 0..DEPTH {
                distinct = GraphPattern::Distinct {
                    inner: Child::new(distinct),
                };
                spine = GraphPattern::Join {
                    left: Child::new(spine),
                    right: Child::new(GraphPattern::Bgp {
                        patterns: Vec::new(),
                    }),
                };
            }
            [
                path_needs_an_edge(&hop),
                path_needs_an_edge(&zero),
                yields_nothing_without_rows_in_the_active_graph(&distinct),
                yields_nothing_without_rows_in_the_active_graph(&spine),
            ]
        })
        .expect("spawn");
        assert_eq!(answers, [true, false, true, false]);
    }
}

#[cfg(test)]
mod custom_owner_regressions {
    use super::*;
    use crate::agg_fn::{AggregateAccumulator, CustomAggregate, WorkspaceAccumulator};
    use crate::workspace::QueryWorkspace;
    use purrdf_core::{RdfDatasetBuilder, WorkspaceReservation};
    use purrdf_sparql_algebra::{Child, GroundTerm, Literal, NamedNode};
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    struct Reservation(Arc<AtomicU64>);
    impl WorkspaceReservation for Reservation {
        type Error = std::convert::Infallible;
        fn resize(&mut self, bytes: u64) -> Result<(), Self::Error> {
            self.0.store(bytes, AtomicOrdering::Relaxed);
            Ok(())
        }
    }
    impl Drop for Reservation {
        fn drop(&mut self) {
            self.0.store(0, AtomicOrdering::Relaxed);
        }
    }

    struct PairCount {
        count: u64,
        workspace: crate::WorkspaceCapability,
    }
    impl AggregateAccumulator for PairCount {
        fn native_workspace(&self) -> Option<&crate::WorkspaceCapability> {
            Some(&self.workspace)
        }
        fn step(&mut self, _: &[TermValue]) -> Result<(), EvalError> {
            self.count += 1;
            Ok(())
        }
        fn combine(&mut self, other: Box<dyn AggregateAccumulator>) -> Result<(), EvalError> {
            let other = other.into_any().downcast::<Self>().map_err(|_| {
                crate::NativeDiagnostic::error(
                    crate::NativeDiagnosticKind::Internal,
                    "pair-count fixture partial type differs",
                    &self.workspace,
                )
            })?;
            self.count += other.count;
            Ok(())
        }
        fn into_any(self: Box<Self>) -> Box<dyn std::any::Any + Send> {
            self
        }
        fn finish(self: Box<Self>) -> Result<Option<TermValue>, EvalError> {
            Ok(Some(TermValue::typed_literal(
                self.count.to_string(),
                purrdf_xsd::datatype::XSD_INTEGER,
            )))
        }
        fn finish_admitted(
            self: Box<Self>,
            workspace: &crate::WorkspaceCapability,
        ) -> Result<Option<crate::WorkspaceTerm>, EvalError> {
            workspace
                .literal(self.count, purrdf_xsd::datatype::XSD_INTEGER)
                .map(Some)
        }
    }

    struct PairCountAggregate;
    impl CustomAggregate for PairCountAggregate {
        fn arity(&self) -> crate::user_fn::Arity {
            crate::user_fn::Arity::Exact(2)
        }
        fn volatility(&self) -> Volatility {
            Volatility::Volatile
        }
        fn algebraic_class(&self) -> crate::agg_fn::AlgebraicClass {
            crate::agg_fn::AlgebraicClass::Commutative
        }
        fn state_bound(&self) -> u64 {
            0
        }
        fn init(&self, _: &[(String, TermValue)]) -> Box<dyn AggregateAccumulator> {
            Box::new(PairCount {
                count: 0,
                workspace: crate::WorkspaceCapability::resident(),
            })
        }
        fn init_admitted(
            &self,
            _: &[(String, TermValue)],
            _: DivisionPolicy,
            workspace: &crate::WorkspaceCapability,
        ) -> Result<WorkspaceAccumulator, EvalError> {
            WorkspaceAccumulator::new(
                PairCount {
                    count: 0,
                    workspace: workspace.clone(),
                },
                workspace,
            )
        }
        fn exact_numeric_cost_admitted(
            &self,
            _: &[Vec<TermValue>],
            _: &[(String, TermValue)],
            _: DivisionPolicy,
            _: &crate::WorkspaceCapability,
        ) -> Result<purrdf_xsd::exact::Cost, EvalError> {
            Ok(purrdf_xsd::exact::Cost::ZERO)
        }
    }

    #[test]
    fn contextual_custom_fold_releases_original_control_tuple_and_visibility_owners() {
        const IRI: &str = "http://example.org/custom-contextual/pair-count";
        let dataset = RdfDatasetBuilder::new().freeze().unwrap();
        let mut registry = crate::agg_fn::AggregateRegistry::default();
        registry.register(IRI, Arc::new(PairCountAggregate));
        let (a, b) = (Variable::new("a"), Variable::new("b"));
        let literal = |value| GroundTerm::Literal(Literal::new_simple(value));
        let inner = GraphPattern::Values {
            variables: vec![a.clone(), b.clone()],
            bindings: vec![
                vec![Some(literal("a")), Some(literal("1"))],
                vec![Some(literal("a")), Some(literal("1"))],
                vec![Some(literal("a")), Some(literal("2"))],
                vec![Some(literal("b")), None],
            ],
        };
        let aggregate = AggregateExpression::new(
            AggregateFunction::Custom(NamedNode::new_unchecked(IRI)),
            vec![
                Expression::Variable(a.clone()),
                Expression::Variable(b.clone()),
            ],
            Vec::new(),
            Vec::new(),
            true,
        )
        .unwrap();
        let node = GraphPattern::Group {
            inner: Child::new(inner),
            variables: Vec::new(),
            aggregates: vec![(Variable::new("n"), aggregate)],
        };
        let node = GraphPattern::Apply {
            left: Child::new(GraphPattern::empty_bgp()),
            right: Child::new(node),
            policy: Box::new(purrdf_sparql_algebra::algebra::ApplicationPolicy {
                dataset_required: false,
                row_pipeline: false,
                reduced_adjacent: false,
                group_domain: Some(Box::new([a, b])),
                inputs: Vec::new(),
                optional: None,
            }),
        };
        let live = Arc::new(AtomicU64::new(0));
        let mut reservation = Reservation(live.clone());
        WorkspaceReservation::resize(
            &mut reservation,
            QueryWorkspace::<std::convert::Infallible>::control_bytes().unwrap(),
        )
        .unwrap();
        let workspace = QueryWorkspace::owned(Box::new(reservation), 0).unwrap();
        let baseline = live.load(AtomicOrdering::Relaxed);
        let mut ctx = EvalCtx::new(&dataset).with_aggregates(&registry);
        ctx.growth = workspace.capability();
        let result = crate::eval::eval_evaluated(&node, &mut ctx)
            .unwrap()
            .into_complete(|_| ())
            .unwrap();
        assert_eq!(result.rows.len(), 1);
        let value = ctx
            .scratch
            .try_owned_value_of(&dataset, result.rows[0][0].unwrap(), &ctx.growth, |error| {
                match error {}
            })
            .unwrap();
        assert_eq!(
            &*value,
            &TermValue::typed_literal("2", purrdf_xsd::datatype::XSD_INTEGER)
        );
        assert!(live.load(AtomicOrdering::Relaxed) > baseline);
        drop(value);
        drop(result);
        drop(ctx);
        assert_eq!(
            live.load(AtomicOrdering::Relaxed),
            baseline,
            "contextual fold boxes, native tuples, witnesses and visibility arrays are destroyed before their original grants"
        );
        drop(workspace);
        assert_eq!(live.load(AtomicOrdering::Relaxed), 0);
    }
}

crate::vm::row_continuation!(OrderSequence, schema);
