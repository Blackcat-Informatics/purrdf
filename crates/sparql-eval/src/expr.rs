// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! SPARQL expression semantics (FILTER / BIND / EXISTS), plus the `Filter` and
//! `Extend` graph-pattern nodes that drive it.
//!
//! [`crate::vm`] evaluates an [`Expression`]; the operator semantics it applies to
//! already-evaluated operands live here. An expression over one solution evaluates to
//! `Ok(Some(term))` (a value), `Ok(None)` (a SPARQL **error / unbound** — the
//! third truth value), or `Err` (a hard unsupported-construct or operational
//! failure, including a selected native pattern's resource refusal). The
//! `Ok(None)` vs `Err` split is load-bearing: a
//! type error is normal three-valued logic (it makes a FILTER drop the row), while
//! an unimplemented builtin is a hard failure (never a wrong answer).
//!
//! ## Supported expressions
//!
//! Implemented: logical `&&`/`||`/`!` (Kleene three-valued), comparisons and
//! `sameTerm`, `BOUND`, `IN`, `IF`, `COALESCE`, `EXISTS`, the string/type/RDF
//! built-ins the corpus uses, **numeric arithmetic** (`+ - * /`, unary sign),
//! **`ABS`/`CEIL`/`FLOOR`/`ROUND`**, **`ENCODE_FOR_URI`**,
//! **`NOW`**, **`YEAR`/`MONTH`/`DAY`/`HOURS`/`MINUTES`/`SECONDS`**,
//! **`TIMEZONE`/`TZ`/`ADJUST`**, **`MD5`/`SHA1`/`SHA256`/`SHA384`/`SHA512`**,
//! **`RAND`**, and **`UUID`/`STRUUID`**. `SERVICE` and property paths are NOT this
//! module's residue — they are separate [`GraphPattern`] nodes evaluated in-engine
//! by [`crate::remote`] and the `path` module respectively (see the crate-level
//! scope list in [the crate root docs](crate)), not an [`Expression`] this module
//! walks. What this module DOES hard-fail on (`Unsupported`) is narrower: an
//! unresolved [`Function::Custom`] IRI (`UnsupportedKind::CustomFunction`), and
//! `heldIn` called without a caller-supplied standpoint-predicate configuration
//! (`UnsupportedKind::HeldInUnconfigured`).

use crate::parsed_value::ParseKey;
#[cfg(test)]
use purrdf_core::TermBox;
use purrdf_sparql_algebra::{Chain, Child, NonEmpty};
use std::cmp::Ordering;
#[cfg(test)]
use std::sync::Arc;

use purrdf_core::{
    BlankScope, DatasetView, GraphMatch, RdfLiteral, RdfTextDirection, TermRef, TermValue,
    ViewTermId,
};
use purrdf_sparql_algebra::{
    ArithmeticOperator, Expression, Function, GraphPattern, PurrdfFn, Variable,
};
use purrdf_xsd::{
    XsdDatatype, XsdValue, effective_boolean_value,
    numeric::{
        CostOp, computed_numeric_render_cost, numeric_cost, numeric_integral_round_cost,
        numeric_render_cost, numeric_to_float_cost, numeric_unary_cost, temporal_subtract_cost,
        timezone_adjust_cost,
    },
};
#[cfg(test)]
use purrdf_xsd::{parse_by_iri, value_cmp};

use crate::DetHashSet;
use crate::error::EvalError;
use crate::eval::{
    EvalCtx, LanguageStringEquality, ResidentAbort, ResidentPending, eval_evaluated,
};
use crate::governor::lift::{Evaluated, Lift, Truncation};
use crate::scratch::SolutionTerm;
use crate::solution::{RetainedRow, RowsBuilder, Solution, SolutionSeq, VarSchema};

use purrdf_iri::vocab::rdf::DIR_LANG_STRING as RDF_DIR_LANG_STRING;
use purrdf_iri::vocab::rdf::LANG_STRING as RDF_LANG_STRING;
use purrdf_xsd::datatype::XSD_BOOLEAN;
use purrdf_xsd::datatype::XSD_STRING;

/// Evaluate an expression over a solution, compiling and linking it for this one call.
/// See the [module docs](self) for the `Ok(Some)` / `Ok(None)` / `Err` contract. The
/// evaluator itself compiles once per site and links once per operator call (see
/// [`crate::vm`]); this entry is for tests that evaluate one expression directly.
#[cfg(test)]
pub(crate) fn eval_expr<D: DatasetView + Sync>(
    expr: &Expression,
    row: &[Option<SolutionTerm<D::Id>>],
    schema: &VarSchema,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let program = Arc::new(crate::vm::ExprProgram::compile(expr));
    crate::vm::Linked::link(program, expr, schema, ctx).term(Some(expr), row, schema, ctx)
}

/// Evaluate `expr` and reduce it to an effective boolean value (`Ok(None)` =
/// error/unbound), compiling and linking it for this one call, as [`eval_expr`] does.
#[cfg(test)]
pub(crate) fn eval_ebv<D: DatasetView + Sync>(
    expr: &Expression,
    row: &[Option<SolutionTerm<D::Id>>],
    schema: &VarSchema,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<bool>, EvalError> {
    let program = Arc::new(crate::vm::ExprProgram::compile(expr));
    crate::vm::Linked::link(program, expr, schema, ctx).ebv(Some(expr), row, schema, ctx)
}

/// The existing lexical owner and numeric meter admit the same transient work.
pub(crate) struct AnnotationRangeMemory<A: AnnotationRangeAdmission> {
    frame: std::sync::Mutex<crate::workspace::LexicalFrame>,
    admission: A,
    stopped: std::sync::atomic::AtomicBool,
}
impl<A: AnnotationRangeAdmission> std::fmt::Debug for AnnotationRangeMemory<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnnotationRangeMemory")
            .finish_non_exhaustive()
    }
}
impl<'a, 'd, D: DatasetView + Sync> AnnotationRangeMemory<&'a EvalCtx<'d, D>> {
    pub(crate) fn new(context: &'a EvalCtx<'d, D>) -> Self {
        Self {
            frame: std::sync::Mutex::new(crate::workspace::LexicalFrame::new(&context.growth)),
            admission: context,
            stopped: std::sync::atomic::AtomicBool::new(false),
        }
    }
}
impl<A: AnnotationRangeAdmission> AnnotationRangeMemory<A> {
    pub(crate) fn take_failure(&self) -> Option<EvalError> {
        self.frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_failure()
    }
}
impl<A: AnnotationRangeAdmission> purrdf_core::AnnotationRangeWorkspace
    for AnnotationRangeMemory<A>
{
    fn resize(&self, bytes: usize) -> Result<(), purrdf_lex::allocation::StorageError> {
        self.frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .resize_live(bytes)
            .map_err(|_| purrdf_lex::allocation::StorageError::AdmissionFailed)
    }
    fn admit_transient(&self, bytes: usize) -> bool {
        if self.stopped() {
            return false;
        }
        let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
        match self.admission.admit(bytes) {
            Ok(()) => true,
            Err(tripped) => {
                self.admission.record_barrier(tripped);
                self.stopped
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                false
            }
        }
    }
    fn stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn record_failure(&self, error: purrdf_lex::allocation::StorageError) {
        if self.stopped() {
            return;
        }
        let mut frame = self
            .frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let error = frame.storage_error(error, "annotation range scratch");
        frame.latch_failure(error);
    }
}

pub(crate) trait AnnotationRangeAdmission: Sync {
    fn admit(&self, bytes: u64) -> Result<(), purrdf_core::TrippedGovernor>;
    fn record_barrier(&self, tripped: purrdf_core::TrippedGovernor);
}

impl<D: DatasetView + Sync> AnnotationRangeAdmission for &EvalCtx<'_, D> {
    fn admit(&self, bytes: u64) -> Result<(), purrdf_core::TrippedGovernor> {
        self.charge_exact_numeric(purrdf_xsd::exact::Cost::new(0, bytes))
    }

    fn record_barrier(&self, tripped: purrdf_core::TrippedGovernor) {
        EvalCtx::record_barrier(self, tripped);
    }
}

/// A scan reads only while its context is exclusively suspended. The checkpoint
/// is refreshed before that read and reconciled before evaluation can mint again.
struct RangeScratchCheckpoint {
    computed: usize,
    growth: u64,
    claimed: std::sync::atomic::AtomicBool,
}

impl RangeScratchCheckpoint {
    fn new(scratch: &crate::ScratchInterner) -> Self {
        Self {
            computed: scratch.computed_count(),
            growth: scratch.uncharged_growth(),
            claimed: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl crate::eval::NumericScratchCheckpoint for RangeScratchCheckpoint {
    fn computed_count(&self) -> usize {
        self.computed
    }

    fn claim_growth(&self) -> u64 {
        if self
            .claimed
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            0
        } else {
            self.growth
        }
    }
}

pub(crate) struct RetainedRangeAdmission {
    governors: Option<crate::workspace::SharedWorkspace<crate::governor::GovernorState>>,
    deferral: Option<crate::row_checkpoint::WorkerDeferral>,
    barrier: crate::governor::lift::ExpressionBarrier,
    scratch: std::sync::Mutex<RangeScratchCheckpoint>,
}

impl AnnotationRangeAdmission for RetainedRangeAdmission {
    fn admit(&self, bytes: u64) -> Result<(), purrdf_core::TrippedGovernor> {
        let scratch = self
            .scratch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::eval::admit_numeric_scratch(
            self.governors.as_deref(),
            self.deferral.as_ref(),
            &*scratch,
            bytes,
        )
    }

    fn record_barrier(&self, tripped: purrdf_core::TrippedGovernor) {
        if self.deferral.is_none() {
            self.barrier.record(tripped);
        }
    }
}

impl AnnotationRangeMemory<RetainedRangeAdmission> {
    pub(crate) fn retained<D: DatasetView + Sync>(ctx: &EvalCtx<'_, D>) -> Self {
        Self {
            frame: std::sync::Mutex::new(crate::workspace::LexicalFrame::new(&ctx.growth)),
            admission: RetainedRangeAdmission {
                governors: ctx.governors.clone(),
                deferral: ctx.exact_deferral.clone(),
                barrier: ctx.expression_barrier.clone(),
                scratch: std::sync::Mutex::new(RangeScratchCheckpoint::new(&ctx.scratch)),
            },
            stopped: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(crate) fn begin_read<'a, 'd, D: DatasetView + Sync>(
        &'a self,
        ctx: &'a mut EvalCtx<'d, D>,
    ) -> AnnotationRangeRead<'a, 'd, D> {
        *self
            .admission
            .scratch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            RangeScratchCheckpoint::new(&ctx.scratch);
        AnnotationRangeRead { memory: self, ctx }
    }
}

/// Reconcile even when the source unwinds: a claimed arena watermark cannot be
/// charged a second time after the context resumes or is reused.
pub(crate) struct AnnotationRangeRead<'a, 'd, D: DatasetView + Sync> {
    memory: &'a AnnotationRangeMemory<RetainedRangeAdmission>,
    ctx: &'a mut EvalCtx<'d, D>,
}

impl<D: DatasetView + Sync> Drop for AnnotationRangeRead<'_, '_, D> {
    fn drop(&mut self) {
        let scratch = self
            .memory
            .admission
            .scratch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if scratch.claimed.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = self.ctx.scratch.claim_uncharged_growth();
        }
    }
}

/// A pure conjunctive restriction retained only while its direct BGP runs.
/// Parsed endpoints retain their original admitted owners; the exact FILTER
/// remains the authority for every returned candidate.
#[derive(Debug, Clone)]
pub(crate) struct AnnotationRangeConstraint {
    variable: Variable,
    lower: Option<(AnnotationBoundValue, bool)>,
    upper: Option<(AnnotationBoundValue, bool)>,
}

#[derive(Debug, Clone)]
enum AnnotationBoundValue {
    Parsed(crate::parsed_value::ParsedValue),
    Now,
}

impl AnnotationRangeConstraint {
    pub(crate) fn matches(&self, variable: &Variable) -> bool {
        self.variable == *variable
    }

    pub(crate) fn range<'a>(
        &'a self,
        now: &'a XsdValue,
        workspace: &'a dyn purrdf_core::AnnotationRangeWorkspace,
    ) -> purrdf_core::AnnotationValueRange<'a> {
        fn bound<'a>(
            endpoint: &'a (AnnotationBoundValue, bool),
            now: &'a XsdValue,
        ) -> purrdf_core::AnnotationValueBound<'a> {
            purrdf_core::AnnotationValueBound {
                value: match &endpoint.0 {
                    AnnotationBoundValue::Parsed(value) => value,
                    AnnotationBoundValue::Now => now,
                },
                inclusive: endpoint.1,
            }
        }
        purrdf_core::AnnotationValueRange {
            workspace: Some(workspace),
            lower: self.lower.as_ref().map(|value| bound(value, now)),
            upper: self.upper.as_ref().map(|value| bound(value, now)),
        }
    }
}

pub(crate) type AnnotationRanges =
    crate::workspace::NativeSharedWorkspace<crate::AdmittedVec<AnnotationRangeConstraint>>;

#[derive(Debug)]
struct RetainedAnnotationRangeState {
    constraints: AnnotationRanges,
    selected: usize,
    now: crate::parsed_value::ParsedValue,
    memory: AnnotationRangeMemory<RetainedRangeAdmission>,
}

/// An iterator-owned interval retains the exact parsed query endpoints and NOW
/// value, with the original lexical admission and numeric execution receipt.
#[derive(Debug, Clone)]
pub(crate) struct RetainedAnnotationRange(
    crate::workspace::NativeSharedWorkspace<RetainedAnnotationRangeState>,
);

impl RetainedAnnotationRange {
    pub(crate) fn restart_driver(&mut self) -> Result<(), EvalError> {
        let state = self.0.get_mut().ok_or_else(|| {
            EvalError::internal("annotation source remained live across driving expansions")
        })?;
        if let Some(error) = state.memory.take_failure() {
            return Err(error);
        }
        state
            .memory
            .stopped
            .store(false, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn new<D: DatasetView + Sync>(
        constraints: &AnnotationRanges,
        selected: usize,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<Self, EvalError> {
        if constraints.get(selected).is_none() {
            return Err(EvalError::internal(
                "retained annotation interval is absent",
            ));
        }
        let bytes = ctx
            .now
            .owned_heap_bytes()
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        let allocation = (bytes != 0)
            .then(|| {
                ctx.growth
                    .charge(u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)
            })
            .transpose()?;
        let now =
            crate::parsed_value::ParsedValue::from_admitted(ctx.now.clone(), allocation, bytes)?;
        Ok(Self(crate::workspace::NativeSharedWorkspace::new_admitted(
            RetainedAnnotationRangeState {
                constraints: constraints.clone(),
                selected,
                now,
                memory: AnnotationRangeMemory::retained(ctx),
            },
            &ctx.growth,
        )?))
    }

    pub(crate) fn begin_read<'a, 'd, D: DatasetView + Sync>(
        &'a self,
        ctx: &'a mut EvalCtx<'d, D>,
    ) -> AnnotationRangeRead<'a, 'd, D> {
        self.0.memory.begin_read(ctx)
    }

    pub(crate) fn take_failure(&self) -> Option<EvalError> {
        self.0.memory.take_failure()
    }
}

impl purrdf_core::AnnotationRangeSource for RetainedAnnotationRange {
    fn value_range(&self) -> purrdf_core::AnnotationValueRange<'_> {
        self.0.constraints[self.0.selected].range(&self.0.now, &self.0.memory)
    }
}

pub(crate) fn annotation_range_constraint(
    expression: &Expression,
    workspace: &crate::WorkspaceCapability,
) -> Result<Option<AnnotationRanges>, EvalError> {
    fn collect(
        expression: &Expression,
        remaining: usize,
        output: &mut crate::AdmittedVec<AnnotationRangeConstraint>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<bool, EvalError> {
        if remaining == 0 {
            return Ok(false);
        }
        if let Expression::And(operands) = expression {
            for operand in operands {
                if !collect(operand, remaining - 1, output, workspace)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        let (left, right, mut lower, inclusive) = match expression {
            Expression::Greater(a, b) => (a, b, true, false),
            Expression::GreaterOrEqual(a, b) => (a, b, true, true),
            Expression::Less(a, b) => (a, b, false, false),
            Expression::LessOrEqual(a, b) => (a, b, false, true),
            _ => return Ok(false),
        };
        let (variable, constant) = match (left.as_ref(), right.as_ref()) {
            (Expression::Variable(variable), constant) => (variable, constant),
            (constant, Expression::Variable(variable)) => {
                lower = !lower;
                (variable, constant)
            }
            _ => return Ok(false),
        };
        let value = match constant {
            Expression::FunctionCall(Function::Now, arguments) if arguments.is_empty() => {
                AnnotationBoundValue::Now
            }
            Expression::Literal(literal) if literal.language().is_none() => {
                let Some(datatype) = XsdDatatype::from_iri(literal.datatype().as_str()) else {
                    return Ok(false);
                };
                let Some(value) = crate::parsed_value::ParsedValue::parse(
                    literal.value(),
                    datatype,
                    false,
                    workspace,
                )?
                else {
                    return Ok(false);
                };
                AnnotationBoundValue::Parsed(value)
            }
            _ => return Ok(false),
        };
        let index = match output.iter().position(|range| range.matches(variable)) {
            Some(index) => index,
            None => {
                let index = output.len();
                output.push(AnnotationRangeConstraint {
                    variable: variable.clone(),
                    lower: None,
                    upper: None,
                })?;
                index
            }
        };
        // Each retained conjunct is necessary, even if an earlier bound is tighter.
        if lower {
            output[index].lower = Some((value, inclusive));
        } else {
            output[index].upper = Some((value, inclusive));
        }
        Ok(true)
    }
    let mut ranges = crate::AdmittedVec::new(workspace);
    if collect(expression, 64, &mut ranges, workspace)? && !ranges.is_empty() {
        crate::workspace::NativeSharedWorkspace::new_admitted(ranges, workspace).map(Some)
    } else {
        Ok(None)
    }
}

/// Execute a direct FILTER using already admitted range constraints. The ordinary
/// worklist only takes this path for a nonempty range, whose grammar excludes EXISTS.
pub(crate) fn eval_filter_range<D: DatasetView + Sync>(
    node: &GraphPattern,
    expr: &Expression,
    inner: &GraphPattern,
    range: Option<AnnotationRanges>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    let lift = Lift::at_admitted(node, &ctx.growth)?.detach();
    let previous = std::mem::replace(&mut ctx.annotation_range, range);
    let child = eval_evaluated(inner, ctx);
    ctx.annotation_range = previous;
    finish_filter_child(node, expr, lift, child?, ctx)
}

/// The ordinary FILTER continuation after its graph child returns. Its
/// expression row cursor is entered only after this child has been absorbed.
pub(crate) fn finish_filter_child<D: DatasetView + Sync>(
    node: &GraphPattern,
    expr: &Expression,
    lift: crate::governor::lift::DetachedLift,
    child: Evaluated<D::Id>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    match begin_filter_child(node, expr, lift, child, ctx)? {
        FilterStart::Complete(done) => Ok(done),
        FilterStart::Sequence(sequence) => match sequence.step(node, expr, ctx)? {
            FilterSequenceStep::Complete(done) => Ok(done),
            FilterSequenceStep::Suspend(_, _) => Err(EvalError::internal(
                "an admitted annotation range suspended outside its literal comparison grammar",
            )),
        },
    }
}

// An ordinary row remains inline until the existing admitted suspension owner
// is needed; boxing this transfer result would add a default-path allocation.
#[expect(
    clippy::large_enum_variant,
    reason = "FILTER suspension has an existing admitted owner"
)]
pub(crate) enum FilterStart<'e, I: ViewTermId> {
    Complete(Evaluated<I>),
    Sequence(FilterSequence<'e, I>),
}

/// Enter the existing FILTER computation once. An ordinary graph worklist can
/// retain the sequential cursor instead of recursively resolving its VM row.
pub(crate) fn begin_filter_child<'e, D: DatasetView + Sync>(
    node: &GraphPattern,
    expr: &'e Expression,
    lift: crate::governor::lift::DetachedLift,
    child: Evaluated<D::Id>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<FilterStart<'e, D::Id>, EvalError> {
    begin_filter_child_with_owner(node, expr, FilterLink::Borrowed(expr), lift, child, ctx)
}

#[derive(Clone)]
pub(crate) enum FilterLink<'e> {
    Borrowed(&'e Expression),
    Copied(PreparedPattern),
}

pub(crate) fn begin_filter_child_with_owner<'e, D: DatasetView + Sync>(
    node: &GraphPattern,
    expr: &Expression,
    owner: FilterLink<'e>,
    lift: crate::governor::lift::DetachedLift,
    child: Evaluated<D::Id>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<FilterStart<'e, D::Id>, EvalError> {
    let mut lift = lift.attach(node);
    let Some(seq) = lift.absorb(0, child) else {
        return Ok(FilterStart::Complete(lift.withheld()));
    };
    begin_filter_sequence(node, expr, owner, seq, lift, ctx)
}

// A variable alias carries the source column's aggregate certificate.
fn extend_evidence<I: ViewTermId>(
    row: &RetainedRow<I>,
    computed: Option<crate::evidence_exec::RowEvidence>,
    expression: &Expression,
    target: &Variable,
) -> Result<Option<crate::evidence_exec::RowEvidence>, EvalError> {
    if !row.has_evidence_attachment() && computed.is_none() {
        return Ok(None);
    }
    let evidence = row.evidence();
    let evidence = match expression {
        Expression::Variable(source) => evidence.alias_column(source.as_str(), target.as_str()),
        _ => Ok(evidence.clone()),
    }?;
    let evidence = match computed {
        None => Ok(evidence),
        Some(computed) => evidence.combine(
            &computed,
            purrdf_core::evidence::EvidenceCombination::Conjunction,
        ),
    }?;
    Ok(Some(evidence))
}

pub(crate) fn filter_evidence<D: DatasetView + Sync>(
    value: Option<bool>,
    computed: Option<crate::evidence_exec::RowEvidence>,
    expression: &Expression,
    row: &RetainedRow<D::Id>,
    schema: &VarSchema,
    ctx: &EvalCtx<'_, D>,
) -> Result<Option<crate::evidence_exec::RowEvidence>, EvalError> {
    let undecided = computed
        .as_ref()
        .is_some_and(crate::evidence_exec::RowEvidence::is_undecided);
    let evidence = match computed {
        None => row.evidence().clone(),
        Some(computed) => row.evidence().combine(
            &computed,
            purrdf_core::evidence::EvidenceCombination::Conjunction,
        )?,
    };
    if let Some(input) = &ctx.evidence_input
        && let Some(gap) = input.expression_evidence(
            expression,
            schema.vars(),
            row,
            ctx.active_graph,
            &ctx.growth,
        )?
    {
        return evidence
            .combine(
                &gap,
                purrdf_core::evidence::EvidenceCombination::Conjunction,
            )
            .map(Some);
    }
    Ok((value == Some(true) || undecided).then_some(evidence))
}

/// The one sequential FILTER loop, movable while its current VM row waits for
/// an EXISTS child. The input iterator releases before final row materialization.
pub(crate) struct FilterSequence<'e, I: ViewTermId> {
    schema: crate::solution::SharedSchema,
    input: Option<crate::solution::RowBagIntoIter<I>>,
    output: RowsBuilder<I>,
    checkpoint: crate::row_checkpoint::RowCheckpoint,
    linked: Option<crate::vm::Linked<'e, I>>,
    active: Option<crate::vm::FilterRowFrame<'e, I>>,
    lift: crate::governor::lift::DetachedLift,
}

// The sequence moves into the admitted suspended row only for a real child.
#[expect(
    clippy::large_enum_variant,
    reason = "avoid an extra box for each FILTER VM step"
)]
pub(crate) enum FilterSequenceStep<'e, 'd, I: ViewTermId> {
    Complete(Evaluated<I>),
    Suspend(FilterSequence<'e, I>, crate::vm::Suspend<'d>),
}

impl<'e, I: ViewTermId> FilterSequence<'e, I> {
    fn new(
        seq: SolutionSeq<I>,
        checkpoint: crate::row_checkpoint::RowCheckpoint,
        linked: crate::vm::Linked<'e, I>,
        lift: crate::governor::lift::DetachedLift,
        workspace: &crate::WorkspaceCapability,
    ) -> Self {
        Self {
            schema: seq.schema,
            input: Some(seq.rows.into_iter()),
            output: RowsBuilder::new(workspace),
            checkpoint,
            linked: Some(linked),
            active: None,
            lift,
        }
    }

    pub(crate) fn step<'d, D: DatasetView<Id = I> + Sync>(
        mut self,
        node: &GraphPattern,
        expression: &Expression,
        ctx: &mut EvalCtx<'d, D>,
    ) -> Result<FilterSequenceStep<'e, 'd, I>, EvalError> {
        loop {
            let mut frame = if let Some(frame) = self.active.take() {
                frame
            } else {
                let Some(row) = self.input.as_mut().and_then(Iterator::next) else {
                    break;
                };
                if self.checkpoint.pass(ctx).is_err() {
                    break;
                }
                crate::vm::FilterRowFrame::begin(
                    self.linked.take().expect("one sequential FILTER link"),
                    row,
                    ctx,
                )?
            };
            match frame.poll(ctx)? {
                crate::vm::VmStep::Suspend(crate::vm::Suspend::Exists(site))
                    if self.checkpoint.finished_a_row()
                        && frame.resume_exists_in_place(site, expression, &self.schema, ctx)? =>
                {
                    self.active = Some(frame);
                }
                crate::vm::VmStep::Value(value) => {
                    let (linked, row, keep, evidence) =
                        frame.finish_filter(expression, &self.schema, value, ctx)?;
                    self.linked = Some(linked);
                    self.checkpoint.finish_row();
                    if keep {
                        self.output
                            .push_row(row.with_optional_evidence(evidence, &ctx.growth)?)?;
                    }
                }
                crate::vm::VmStep::Suspend(request) => {
                    self.active = Some(frame);
                    return Ok(FilterSequenceStep::Suspend(self, request));
                }
            }
        }
        drop(self.input.take());
        let rows = self.output.finish()?;
        if let Some(tripped) = ctx.expression_barrier.observed() {
            return Ok(FilterSequenceStep::Complete(Evaluated::Truncated(
                Truncation::barred_at(node, tripped, self.schema),
            )));
        }
        Ok(FilterSequenceStep::Complete(self.lift.attach(node).finish(
            SolutionSeq {
                schema: self.schema,
                rows,
            },
        )))
    }
}

/// The sequential BIND loop retains its padded output row while the VM waits
/// for a graph or function child. A completed row is filled before publication.
pub(crate) struct ExtendSequence<'e, I: ViewTermId> {
    schema: crate::solution::SharedSchema,
    input: Option<crate::solution::RowBagIntoIter<I>>,
    source: Option<RetainedRow<I>>,
    output: RowsBuilder<I>,
    checkpoint: crate::row_checkpoint::RowCheckpoint,
    linked: Option<crate::vm::Linked<'e, I>>,
    active: Option<crate::vm::RowExpressionFrame<'e, I>>,
    lift: crate::governor::lift::DetachedLift,
    search_evidence: crate::evidence_exec::RowEvidence,
    next_row: u64,
    column: usize,
}

#[expect(
    clippy::large_enum_variant,
    reason = "a suspended BIND sequence moves into the driver's admitted frame"
)]
pub(crate) enum ExtendStep<'e, 'd, I: ViewTermId> {
    Complete(Evaluated<I>),
    Suspend(ExtendSequence<'e, I>, crate::vm::Suspend<'d>),
}

#[expect(
    clippy::large_enum_variant,
    reason = "a BIND sequence moves into its existing admitted owner"
)]
pub(crate) enum ExtendStart<'e, I: ViewTermId> {
    Complete(Evaluated<I>),
    Sequence(ExtendSequence<'e, I>),
}

/// Absorb the original child once, then retain a movable sequential row loop.
pub(crate) fn begin_extend_child_with_owner<'e, D: DatasetView + Sync>(
    node: &GraphPattern,
    expression: &Expression,
    owner: FilterLink<'e>,
    lift: crate::governor::lift::DetachedLift,
    child: Evaluated<D::Id>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<ExtendStart<'e, D::Id>, EvalError> {
    let GraphPattern::Extend {
        inner,
        variable: var,
        ..
    } = node
    else {
        return Err(EvalError::internal(
            "BIND continuation has another node kind",
        ));
    };
    let mut lift = lift.attach(node);
    let Some(mut seq) = lift.absorb(0, child) else {
        let mut schema = lift.absorbed_schema().map_or_else(
            || (*crate::eval::syntactic_schema(inner)).clone(),
            |schema| (*schema).clone(),
        );
        schema.push_admitted(var.clone(), &ctx.growth)?;
        return Ok(ExtendStart::Complete(
            lift.finish(SolutionSeq::empty(schema.shared_admitted(&ctx.growth)?)),
        ));
    };
    // A variable alias copies the binding identity, including UNDEF. No
    // expression value needs interning or transport between worker arenas.
    if let Expression::Variable(source) = expression
        && let Some(slot) = seq.schema.index_of(source)
        && seq.schema.index_of(var).is_none()
        && crate::modifier::unobserved_rows(ctx, &seq.rows)
        && ctx.expression_barrier.observed().is_none()
        && crate::engine::Sequencing::for_view::<D>() == crate::engine::Sequencing::Free
        && seq.rows.append_alias(slot)?
    {
        let mut schema = (*seq.schema).clone();
        schema.push_admitted(var.clone(), &ctx.growth)?;
        seq.schema = schema.shared_admitted(&ctx.growth)?;
        return Ok(ExtendStart::Complete(lift.finish(seq)));
    }
    // Actual registry classification rejects SPARQL and expression bodies;
    // EXISTS is excluded even when its inner graph is declared parallel-safe.
    if !ctx.growth.is_bounded()
        && ctx.may_fork_row_loop(expression)
        && !crate::parallel::expression_re_enters_evaluation(expression)
        && ctx.may_fork_governed_loop()
        && crate::parallel::should_parallelize(ctx.sequential_operation_required(), seq.rows.len())
    {
        return complete_parallel_extend(node, var, expression, seq, lift, ctx)
            .map(ExtendStart::Complete);
    }
    let checkpoint = crate::row_checkpoint::RowCheckpoint::for_rows(
        ctx,
        crate::governor::ChargePoint::RowExpressionEvaluation,
        false,
        seq.rows.len(),
    );
    let mut schema = (*seq.schema).clone();
    let column = schema.push_admitted(var.clone(), &ctx.growth)?;
    let schema = schema.shared_admitted(&ctx.growth)?;
    let program = crate::vm::program_at(ctx, node, expression)?;
    let linked = match owner {
        FilterLink::Borrowed(original) => {
            if !std::ptr::eq(original, expression) {
                return Err(EvalError::internal("BIND changed its expression owner"));
            }
            crate::vm::Linked::link_admitted(program, original, &schema, ctx)?
        }
        FilterLink::Copied(pattern) => crate::vm::Linked::link_copied_filter_owner_admitted(
            program, expression, pattern, &schema, ctx,
        )?,
    };
    Ok(ExtendStart::Sequence(ExtendSequence {
        schema,
        search_evidence: seq.rows.search_evidence().clone(),
        input: Some(seq.rows.into_iter()),
        source: None,
        output: RowsBuilder::new(&ctx.growth),
        checkpoint,
        linked: Some(linked),
        active: None,
        lift: lift.detach(),
        next_row: 0,
        column,
    }))
}

impl<'e, I: ViewTermId> ExtendSequence<'e, I> {
    pub(crate) fn step<'d, D: DatasetView<Id = I> + Sync>(
        mut self,
        node: &GraphPattern,
        expression: &Expression,
        ctx: &mut EvalCtx<'d, D>,
    ) -> Result<ExtendStep<'e, 'd, I>, EvalError> {
        let GraphPattern::Extend { variable: var, .. } = node else {
            return Err(EvalError::internal(
                "BIND continuation has another node kind",
            ));
        };
        loop {
            let mut frame = if let Some(frame) = self.active.take() {
                frame
            } else {
                let Some(source) = self.input.as_mut().and_then(Iterator::next) else {
                    break;
                };
                if self.checkpoint.pass(ctx).is_err() {
                    break;
                }
                // Keep BNODE(string)'s original input-row identity across every
                // child suspension; entering the next row advances it once.
                ctx.current_row = self.next_row;
                self.next_row = self
                    .next_row
                    .checked_add(1)
                    .ok_or(EvalError::WorkspaceBoundOverflow)?;
                let row = RetainedRow::try_build(self.schema.len(), &ctx.growth, |row| {
                    row[..source.len()].copy_from_slice(&source);
                    Ok(())
                })?;
                self.source = Some(source);
                crate::vm::RowExpressionFrame::begin(
                    self.linked.take().expect("one sequential BIND link"),
                    row,
                    ctx,
                )?
            };
            match frame.poll(ctx)? {
                crate::vm::VmStep::Suspend(crate::vm::Suspend::Exists(site))
                    if self.checkpoint.finished_a_row()
                        && frame.resume_exists_in_place(site, expression, &self.schema, ctx)? =>
                {
                    self.active = Some(frame);
                }
                crate::vm::VmStep::Suspend(request) => {
                    self.active = Some(frame);
                    return Ok(ExtendStep::Suspend(self, request));
                }
                crate::vm::VmStep::Value(value) => {
                    let (linked, mut row, value, computed) = frame.finish_term(value)?;
                    self.linked = Some(linked);
                    self.checkpoint.finish_row();
                    row.set_unpublished_cell_unique(self.column, value)?;
                    let source = self.source.take().expect("one BIND source row");
                    let evidence = extend_evidence(&source, computed, expression, var)?;
                    self.output
                        .push_row(row.with_optional_evidence(evidence, &ctx.growth)?)?;
                }
            }
        }
        drop(self.input.take());
        let mut rows = self.output.finish()?;
        rows.retain_search_evidence(self.search_evidence);
        if let Some(tripped) = ctx.expression_barrier.observed() {
            return Ok(ExtendStep::Complete(Evaluated::Truncated(
                Truncation::barred_at(node, tripped, self.schema),
            )));
        }
        Ok(ExtendStep::Complete(self.lift.attach(node).finish(
            SolutionSeq {
                schema: self.schema,
                rows,
            },
        )))
    }
}

// Share the sequence loop without a second call boundary or native result copy.
#[allow(clippy::inline_always)]
#[inline(always)]
fn begin_filter_sequence<'e, D: DatasetView + Sync>(
    node: &GraphPattern,
    expr: &Expression,
    owner: FilterLink<'e>,
    seq: SolutionSeq<D::Id>,
    lift: Lift<'_>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<FilterStart<'e, D::Id>, EvalError> {
    let schema = seq.schema.clone();
    // The `row-expression-evaluation` charge point, charged **per row** rather than per
    // sub-expression so that the cost of a `FILTER` is a property of the data it sees
    // and not of how the planner happened to shape the predicate. Charged before the
    // predicate runs and against the rows in source order, so the admitted set is a
    // positional prefix and the refused rows are never evaluated at all — a governor
    // that only reported the cost after paying it would bound nothing. The trip itself
    // is latched in the governor state, which is where `eval` reads it to certify this
    // node's output.
    //
    // Each row passes the row checkpoint immediately before its own work (see
    // `crate::row_checkpoint`): a forked loop records the admissions in its workers and
    // commits them in source order after the join, so both paths charge the same
    // sequence and trip at the same row.
    let point = crate::governor::ChargePoint::RowExpressionEvaluation;
    let forked = !ctx.growth.is_bounded()
        && ctx.may_fork_row_loop(expr)
        && !crate::parallel::expression_re_enters_evaluation(expr)
        && ctx.may_fork_governed_loop();
    let checkpoint =
        crate::row_checkpoint::RowCheckpoint::for_rows(ctx, point, forked, seq.rows.len());
    let program = crate::vm::program_at(ctx, node, expr)?;
    let mut linked = match owner {
        FilterLink::Borrowed(expression) => {
            if !std::ptr::eq(expression, expr) {
                return Err(EvalError::internal("FILTER changed its expression owner"));
            }
            crate::vm::Linked::link_filter_admitted(program, expression, &schema, ctx)?
        }
        FilterLink::Copied(pattern) => crate::vm::Linked::link_copied_filter_owner_admitted(
            program, expr, pattern, &schema, ctx,
        )?,
    };
    let selection = if forked
        && !cfg!(target_arch = "wasm32")
        && crate::engine::Sequencing::for_view::<D>() == crate::engine::Sequencing::Free
        && !ctx.sequential_operation_required()
        && ctx.expression_barrier.observed().is_none()
        && !ctx.may_have_evidence()
        && !seq.rows.may_have_evidence_attachment()
        && seq.rows.search_evidence().is_virtual()
    {
        linked.same_term_selection()
    } else {
        None
    };
    let rows = if let Some(selection) = selection.filter(|_| ctx.governor_state().is_none()) {
        let arena = ctx.lend_arena();
        let outcome = crate::parallel::par_chunk_try_map_slice(
            false,
            &seq.rows,
            || Ok((ctx.fork_for_worker(arena.as_ref())?, linked.fresh())),
            |(child, linked), output, slice| {
                linked.select_same_term(selection, slice, &schema, child, output)
            },
            |(child, _)| core::mem::take(&mut child.witness),
        );
        ctx.reclaim_arena(arena)?;
        let (rows, witnesses) = outcome?;
        ctx.absorb_worker_witnesses(witnesses)?;
        RowsBuilder::from_storage(
            crate::AdmittedVec::from_parts(rows, None, &ctx.growth),
            &ctx.growth,
        )
        .finish()?
    } else if forked {
        let admissible = &seq.rows[..checkpoint.forked_len(seq.rows.len())];
        // Preserve worker witnesses alongside the original admitted predicate
        // rows and their ordered checkpoints.
        let arena = ctx.lend_arena();
        let outcome = crate::parallel::par_loop_try_map_init_fallible(
            ctx.needs_bounded_loop_blocks(),
            ctx.sequential_operation_required(),
            admissible,
            || {
                let mut child = ctx.fork_for_worker(arena.as_ref())?;
                let mut checkpoint = checkpoint.clone();
                checkpoint.defer(&mut child);
                Ok((child, checkpoint, linked.fresh(), 0_u8))
            },
            |worker, acc, row| {
                let (child, checkpoint, linked, warmed) = worker;
                if !checkpoint.reaches(crate::parallel::index_in(admissible, row))
                    || checkpoint.pass(child).is_err()
                {
                    return Ok(());
                }
                let (keep, evidence) = if let Some(selection) = selection {
                    (
                        linked.select_same_term_row(selection, warmed, row, &schema, child)?,
                        None,
                    )
                } else {
                    linked.filter(expr, row, &schema, child)?
                };
                if keep {
                    acc.push(
                        row.clone_admitted(&child.growth)?
                            .with_optional_evidence(evidence, &child.growth)?,
                    );
                    checkpoint.keep();
                }
                checkpoint.settle(child);
                Ok(())
            },
            |worker| {
                (
                    core::mem::take(&mut worker.0.witness),
                    worker.1.finish(&mut worker.0, &checkpoint),
                )
            },
        );
        ctx.reclaim_arena(arena)?;
        let (rows, harvests) = outcome?;
        // Split inline, as `harvests` is: a loop that ran on one chunk harvests one pair.
        let (witnesses, chunks): (purrdf_core::SmallVec<[_; 1]>, purrdf_core::SmallVec<[_; 1]>) =
            harvests.into_iter().unzip();
        let (mut rows, resume) = checkpoint.commit_rows(ctx, rows, chunks)?;
        ctx.absorb_worker_witnesses(witnesses)?;
        // A worker stopped on what its rows spent, short of what the commit charged for
        // them: the rest of the loop runs here, in order, as the sequential loop does.
        if let Some(resume) = resume {
            let rest = &seq.rows[resume..];
            let mut checkpoint =
                crate::row_checkpoint::RowCheckpoint::for_rows(ctx, point, false, rest.len());
            for row in rest {
                if checkpoint.pass(ctx).is_err() {
                    break;
                }
                let (keep, evidence) = linked.filter(expr, row, &schema, ctx)?;
                if keep {
                    rows.push(
                        row.clone_admitted(&ctx.growth)?
                            .with_optional_evidence(evidence, &ctx.growth)?,
                    );
                }
            }
        }
        // This arm is resident-only; preserve the scheduler's actual metadata
        // buffer without copying its retained row cells or losing their owners.
        RowsBuilder::from_storage(
            crate::AdmittedVec::from_parts(rows, None, &ctx.growth),
            &ctx.growth,
        )
        .finish()?
    } else {
        return Ok(FilterStart::Sequence(FilterSequence::new(
            seq,
            checkpoint,
            linked,
            lift.detach(),
            &ctx.growth,
        )));
    };
    if let Some(tripped) = ctx.expression_barrier.observed() {
        return Ok(FilterStart::Complete(Evaluated::Truncated(
            Truncation::barred_at(node, tripped, schema.clone()),
        )));
    }
    Ok(FilterStart::Complete(
        lift.finish(SolutionSeq { schema, rows }),
    ))
}

// ---------------------------------------------------------------------------
// internals
// ---------------------------------------------------------------------------

/// Complete the original parallel BIND row kernel after its graph child.
fn complete_parallel_extend<D: DatasetView + Sync>(
    node: &GraphPattern,
    var: &Variable,
    expr: &Expression,
    mut seq: SolutionSeq<D::Id>,
    lift: Lift<'_>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    // The `row-expression-evaluation` charge point; see `eval_filter` for why it is per
    // row rather than per sub-expression, why the refused rows are cut before the
    // expression runs rather than after, and how a forked loop's admissions are
    // committed.
    let point = crate::governor::ChargePoint::RowExpressionEvaluation;
    let growth = ctx.growth.clone();
    let search_evidence = seq.rows.search_evidence().clone();
    let checkpoint =
        crate::row_checkpoint::RowCheckpoint::for_rows(ctx, point, true, seq.rows.len());
    let mut schema = (*seq.schema).clone();
    let col = schema.push_admitted(var.clone(), &growth)?;
    let width = schema.len();
    let schema = schema.shared_admitted(&growth)?;
    let program = crate::vm::program_at(ctx, node, expr)?;
    let mut linked = crate::vm::Linked::link_admitted(program, expr, &schema, ctx)?;

    let mut rows = {
        let admissible = &seq.rows[..checkpoint.forked_len(seq.rows.len())];
        // Parallel path: `is_parallel_safe` excludes `BNODE` (every arity), so the
        // per-solution `BNODE(strExpr)` memo (`ctx.current_row`/`ctx.bnode_memo`) is
        // never observed here — no per-row `current_row` bookkeeping is needed.
        let base = ctx.scratch.computed_count();
        // Preserve the original worker witness harvest with each ordered row
        // checkpoint and the values its BIND expression minted.
        let arena = ctx.lend_arena();
        let outcome = crate::parallel::par_loop_try_map_init_fallible(
            ctx.needs_bounded_loop_blocks(),
            ctx.sequential_operation_required(),
            admissible,
            || {
                let mut child = ctx.fork_for_worker(arena.as_ref())?;
                let mut checkpoint = checkpoint.clone();
                checkpoint.defer(&mut child);
                Ok((child, checkpoint, linked.fresh()))
            },
            |worker, acc, in_row| {
                let (child, checkpoint, linked) = worker;
                if !checkpoint.reaches(crate::parallel::index_in(admissible, in_row))
                    || checkpoint.pass(child).is_err()
                {
                    return Ok(());
                }
                let mut row = Solution::new();
                row.try_reserve_exact(width)
                    .map_err(|_| EvalError::AllocationFailed {
                        construct: "BIND worker row cells",
                    })?;
                row.extend_from_slice(in_row);
                row.resize(width, None);
                let value = linked.term(Some(expr), &row, &schema, child)?;
                row[col] = value;
                let row = RetainedRow::from_resident(row).with_optional_evidence(
                    extend_evidence(in_row, linked.result_evidence()?, expr, var)?,
                    &child.growth,
                )?;
                acc.push(crate::parallel::minted_row(&child.scratch, base, row)?);
                checkpoint.keep();
                checkpoint.settle(child);
                Ok(())
            },
            |worker| {
                (
                    core::mem::take(&mut worker.0.witness),
                    worker.1.finish(&mut worker.0, &checkpoint),
                )
            },
        );
        ctx.reclaim_arena(arena)?;
        let (minted, harvests) = outcome?;
        // Split inline, as `harvests` is: a loop that ran on one chunk harvests one pair.
        let (witnesses, chunks): (purrdf_core::SmallVec<[_; 1]>, purrdf_core::SmallVec<[_; 1]>) =
            harvests.into_iter().unzip();
        // The commit re-interns each kept row into the evaluation's own arena, in source
        // order, charging the growth at its row.
        let admit_row = |ctx: &mut EvalCtx<'_, D>, row| {
            crate::parallel::reintern_minted_row(&mut ctx.scratch, ctx.dataset, row, &ctx.growth)
        };
        let (mut rows, resume) = if ctx.governor_state().is_none() {
            // Workers have finished reading the input. Plain BIND preserves one
            // row per input and cannot resume, so reuse that owned typed buffer.
            let (input, _search_owner) = core::mem::take(&mut seq.rows)
                .into_resident_rows()
                .map_err(|_| {
                    EvalError::WorkspaceUnpriced("resident BIND input metadata extraction")
                })?;
            checkpoint.commit_into(ctx, minted, chunks, input, admit_row)?
        } else {
            checkpoint.commit(ctx, minted, chunks, admit_row)?
        };
        ctx.absorb_worker_witnesses(witnesses)?;
        // A worker stopped on what its rows minted, short of what the commit charged for
        // them: the rest of the loop runs here, in order, as the sequential loop does.
        if let Some(resume) = resume {
            let rest = &seq.rows[resume..];
            let mut checkpoint =
                crate::row_checkpoint::RowCheckpoint::for_rows(ctx, point, false, rest.len());
            for in_row in rest {
                if checkpoint.pass(ctx).is_err() {
                    break;
                }
                let row = RetainedRow::try_build(width, &growth, |row| {
                    row[..in_row.len()].copy_from_slice(in_row);
                    row[col] = linked.term(Some(expr), row, &schema, ctx)?;
                    Ok(())
                })?;
                rows.push(row.with_optional_evidence(
                    extend_evidence(in_row, linked.result_evidence()?, expr, var)?,
                    &growth,
                )?);
            }
        }
        RowsBuilder::from_storage(crate::AdmittedVec::from_parts(rows, None, &growth), &growth)
            .finish()?
    };
    rows.retain_search_evidence(search_evidence);
    // An `EXISTS` inside the bound expression is an opaque edge; see `eval_filter`.
    if let Some(tripped) = ctx.expression_barrier.observed() {
        return Ok(Evaluated::Truncated(Truncation::barred_at(
            node,
            tripped,
            schema.clone(),
        )));
    }
    Ok(lift.finish(SolutionSeq { schema, rows }))
}

/// Intern a value to a solution term (promoting to an existing dataset id).
///
/// [`None`] when the value carries a language tag the grammar refuses — see
/// [`ScratchInterner::intern_checked`](crate::scratch::ScratchInterner::intern_checked). Every
/// caller here is inside an expression, so the mapping is the one §17.2 already
/// states and `eval_str_lang` already performs: the expression is unbound.
///
/// The one door every expression module interns through. For the CDT functions
/// (`crate::cdt_fn`) the gate is a real seam: a composite member is parsed out of a
/// literal's lexical form, a caller-supplied string no kernel check has admitted. For
/// the `rdf:List` functions (`crate::list_fn`) it is vacuous today — their members were
/// admitted on the way into the dataset and the cells they mint are blank nodes — and
/// is kept because their walk also reads the per-query constructed buffer, so one door
/// is cheaper to keep right than two whose difference must be re-derived per writer.
pub(crate) fn intern<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    value: TermValue,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    ctx.scratch
        .try_intern_checked_admitted(ctx.dataset, value, &ctx.growth)
}

/// Intern a value that is no triple term — a constant atom the query wrote, a literal a
/// string function built — so there is no depth to admit (see [`intern`]).
#[cfg(test)]
pub(crate) fn intern_leaf<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    value: TermValue,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    debug_assert!(!matches!(value, TermValue::Triple { .. }));
    ctx.scratch
        .try_intern_checked_admitted(ctx.dataset, value, &ctx.growth)
}

/// Intern an IRI, propagating operational reverse-lookup failures.
fn iri_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    iri: &str,
) -> Result<SolutionTerm<D::Id>, EvalError> {
    let value = ctx.growth.iri(iri)?;
    Ok(ctx.intern_workspace_term(value)?.expect("IRI term shape"))
}

/// Render a native lexical producer once under its original grant.
fn displayed_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    value: &(impl core::fmt::Display + ?Sized),
    datatype: Option<&str>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let mut frame = crate::workspace::LexicalFrame::new(&ctx.growth);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
    let lexical = memory.format(value).map_err(|error| {
        memory
            .admission_mut()
            .storage_error(error, "scalar lexical result")
    })?;
    let mut value = Some(match datatype {
        Some(datatype) => TermValue::Literal {
            lexical_form: lexical,
            datatype: memory.string(datatype).map_err(|error| {
                memory
                    .admission_mut()
                    .storage_error(error, "scalar result datatype")
            })?,
            language: None,
            direction: None,
        },
        None => TermValue::Iri(lexical),
    });
    ctx.intern_workspace_term(
        frame.finish_term(|| value.take().expect("scalar producer owns its value"))?,
    )
}

fn digest_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    bytes: &[u8],
) -> Result<SolutionTerm<D::Id>, EvalError> {
    let mut output = [0_u8; 128];
    let lexical = purrdf_hash::hex::encode_to_slice(bytes, &mut output)
        .map_err(|_| EvalError::WorkspaceBoundOverflow)?;
    string_term(ctx, lexical)
}

/// Intern a typed (no-language) literal. [`typed`] builds the value
/// with `language: None`, so there is no tag to judge.
fn typed_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    lexical: &str,
    datatype: &str,
) -> Result<SolutionTerm<D::Id>, EvalError> {
    let bytes = lexical
        .len()
        .checked_add(datatype.len())
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    let admission =
        ctx.admit_computed(u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
    let value = TermValue::Literal {
        lexical_form: crate::workspace::string(lexical, "typed literal lexical form")?,
        datatype: crate::workspace::string(datatype, "typed literal datatype")?,
        language: None,
        direction: None,
    };
    Ok(ctx
        .intern_workspace_term(crate::WorkspaceTerm::new(value, admission))?
        .expect("a typed literal without a language tag is well formed"))
}

/// Resident test interpreter adapter; production retains the owned carrier.
#[cfg(test)]
pub(crate) fn value_of<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    term: SolutionTerm<D::Id>,
) -> Result<TermValue, EvalError> {
    ctx.scratch
        .try_value_of(ctx.dataset, term)
        .map_err(|error| match error {
            purrdf_core::TermLookupError::Read(error) => ctx.workspace.source_error(error),
            purrdf_core::TermLookupError::ForeignId => crate::NativeDiagnostic::error(
                crate::NativeDiagnosticKind::Internal,
                "foreign dataset term id",
                &ctx.growth,
            ),
        })
}

/// Intern an `xsd:boolean` literal.
///
/// The two boolean terms are resolved **once per [`EvalCtx`]** (lazily) and then
/// served from `cached_bool_terms`: a FILTER over N rows pays the value-hash
/// intern probe once, not N times. The cache is exact — interning is
/// deterministic for the context's pinned dataset and dedup-by-value scratch, so
/// the cached term is the same `SolutionTerm` a fresh intern would produce.
pub(crate) fn intern_boolean<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    b: bool,
) -> Result<SolutionTerm<D::Id>, EvalError> {
    let slot = usize::from(b);
    if let Some(term) = ctx.cached_bool_terms[slot] {
        return Ok(term);
    }
    let value = ctx
        .growth
        .literal(if b { "true" } else { "false" }, XSD_BOOLEAN)?;
    let term = ctx
        .intern_workspace_term(value)?
        .expect("a boolean without a language tag is well formed");
    ctx.cached_bool_terms[slot] = Some(term);
    Ok(term)
}

/// Intern an `xsd:string` literal.
fn string_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    lexical: &str,
) -> Result<SolutionTerm<D::Id>, EvalError> {
    typed_term(ctx, lexical, XSD_STRING)
}

/// Intern the `xsd:integer` literal [`TermValue::integer`] spells for `value`.
pub(crate) fn intern_integer<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    value: impl Into<i128>,
) -> Result<SolutionTerm<D::Id>, EvalError> {
    displayed_term(ctx, &value.into(), Some(purrdf_xsd::datatype::XSD_INTEGER))?
        .ok_or(EvalError::WorkspaceBoundOverflow)
}

/// Build a test's typed (no-language) literal value.
#[cfg(test)]
fn typed(lexical: &str, datatype: &str) -> TermValue {
    TermValue::Literal {
        lexical_form: lexical.to_owned(),
        datatype: datatype.to_owned(),
        language: None,
        direction: None,
    }
}

/// The XSD value of a term, if it is an XSD-typed literal; `None` otherwise
/// (non-literal, unknown datatype, or malformed lexical form).
#[cfg(test)]
pub(crate) fn xsd_of(value: &TermValue) -> Option<XsdValue> {
    if let TermValue::Literal {
        lexical_form,
        datatype,
        ..
    } = value
    {
        parse_by_iri(lexical_form, datatype).ok().flatten()
    } else {
        None
    }
}

/// The effective boolean value a constant `literal` evaluates to (`None` = type error)
/// — [`ebv_term`]'s answer for it, reached without a dataset, for the prepare-time
/// planner (`crate::property_fn_plan`'s `requires`). A language-tagged string has
/// none; every other literal has its XSD value's.
#[cfg(test)]
pub(crate) fn constant_ebv(literal: &purrdf_sparql_algebra::Literal) -> Option<bool> {
    constant_ebv_admitted(literal, &crate::WorkspaceCapability::default())
        .expect("resident constant EBV allocation")
}

/// The same constant law over borrowed authored spelling and admitted parsed owners.
pub(crate) fn constant_ebv_admitted(
    literal: &purrdf_sparql_algebra::Literal,
    workspace: &crate::WorkspaceCapability,
) -> Result<Option<bool>, EvalError> {
    if literal.language().is_some() {
        return Ok(None);
    }
    let Some(datatype) = XsdDatatype::from_iri(literal.datatype().as_str()) else {
        return Ok(None);
    };
    let parsed =
        crate::parsed_value::ParsedValue::parse(literal.value(), datatype, false, workspace)?;
    Ok(parsed.as_deref().and_then(effective_boolean_value))
}

/// The effective boolean value of a concrete term (`None` = type error).
pub(crate) fn ebv_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    term: SolutionTerm<D::Id>,
) -> Result<Option<bool>, EvalError> {
    // The two booleans this evaluation interned (an `EXISTS` answer, a comparison)
    // are their own effective boolean value. Only an unbounded evaluation answers
    // here, so a bounded one parses, admits and is charged for the literal.
    if !ctx.growth.is_bounded()
        && let Some(slot) = ctx
            .cached_bool_terms
            .iter()
            .position(|cached| *cached == Some(term))
    {
        #[cfg(test)]
        crate::eval::BOOLEAN_SHORTCUT_COUNT.with(|count| count.set(count.get() + 1));
        return Ok(Some(slot == 1));
    }
    let is_lang_tagged = match term {
        SolutionTerm::Existing(id) => ctx
            .dataset
            .with_term(id, |term| {
                matches!(
                    term,
                    TermRef::Literal {
                        language: Some(_),
                        ..
                    }
                )
            })
            .map_err(|error| ctx.workspace.source_error(error))?,
        SolutionTerm::Computed(sid) => matches!(
            ctx.scratch.computed_value(sid),
            TermValue::Literal {
                language: Some(_),
                ..
            }
        ),
    };
    if is_lang_tagged {
        return Ok(None);
    }
    Ok(xsd_of_term(ctx, term)?
        .as_deref()
        .and_then(effective_boolean_value))
}

/// The XSD value of a solution term, resolved through **borrowed** views — a
/// [`TermRef`] for dataset terms, the scratch table for computed ones — so the
/// per-row comparison hot path parses without materializing an owned
/// [`TermValue`]. Semantically identical to `xsd_of(&value_of(ctx, term))`.
///
/// Dataset (`Existing`) parses are memoized per query by `TermId` (see
/// [`EvalCtx::xsd_parse_cache`]): the lexical form and datatype are immutable for a
/// fixed id, so a comparison/`FILTER` over N rows parses each distinct literal once
/// instead of once per row. A computed scratch value is parsed directly, except a
/// program's constant operand on an unbounded evaluation, which is memoized once
/// by [`EvalCtx::xsd_parse_cache`] once registered.
fn xsd_of_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    term: SolutionTerm<D::Id>,
) -> Result<Option<crate::parsed_value::ParsedValue>, EvalError> {
    match term {
        SolutionTerm::Existing(id) => {
            if let Some(cached) = ctx.xsd_parse_cache.get(ParseKey::Dataset(id)) {
                return Ok(cached.into_value());
            }
            let parsed = ctx
                .dataset
                .with_term(id, |term| match term {
                    TermRef::Literal {
                        lexical, datatype, ..
                    } => ctx.dataset.with_term(datatype, |term| match term {
                        TermRef::Iri(iri) => parse_owned_xsd(lexical, iri, &ctx.growth),
                        _ => Ok(None),
                    }),
                    _ => Ok(Ok(None)),
                })
                .map_err(|error| ctx.workspace.source_error(error))?
                .map_err(|error| ctx.workspace.source_error(error))??;
            ctx.xsd_parse_cache.insert_admitted(
                ParseKey::Dataset(id),
                parsed.clone(),
                &ctx.growth,
            )?;
            Ok(parsed)
        }
        SolutionTerm::Computed(sid) => {
            // A boolean the comparison operators yield is a constant of the query too.
            // It joins the memo only on an unbounded evaluation, so a bounded one is
            // charged for each parse, and only once a constant is registered, which
            // only a second use does, so a one-row query allocates nothing for it.
            let constant = ctx.constant_parses.contains(sid)
                || (!ctx.growth.is_bounded()
                    && ctx.constant_parses.any()
                    && ctx.cached_bool_terms.contains(&Some(term)));
            if constant && let Some(cached) = ctx.xsd_parse_cache.get(ParseKey::Constant(sid)) {
                return Ok(cached.into_value());
            }
            let parsed = match ctx.scratch.computed_value(sid) {
                TermValue::Literal {
                    lexical_form,
                    datatype,
                    ..
                } => parse_owned_xsd(lexical_form, datatype, &ctx.growth)?,
                _ => None,
            };
            if constant {
                ctx.xsd_parse_cache.insert_admitted(
                    ParseKey::Constant(sid),
                    parsed.clone(),
                    &ctx.growth,
                )?;
            }
            Ok(parsed)
        }
    }
}

fn xsd_integer_of_admitted(
    value: Option<&TermValue>,
    workspace: &crate::WorkspaceCapability,
) -> Result<Option<i128>, EvalError> {
    let Some(TermValue::Literal {
        lexical_form,
        datatype,
        ..
    }) = value
    else {
        return Ok(None);
    };
    let parsed = parse_owned_xsd(lexical_form, datatype, workspace)?;
    Ok(match parsed.as_deref() {
        Some(XsdValue::Integer { value, .. }) => value.to_i128().ok(),
        _ => None,
    })
}

fn parse_owned_xsd(
    lexical: &str,
    iri: &str,
    workspace: &crate::WorkspaceCapability,
) -> Result<Option<crate::parsed_value::ParsedValue>, EvalError> {
    #[cfg(test)]
    crate::op_count::bump_parse();
    match XsdDatatype::from_iri(iri) {
        Some(datatype) => {
            crate::parsed_value::ParsedValue::parse(lexical, datatype, false, workspace)
        }
        None => Ok(None),
    }
}

/// Whether a solution term is a literal, checked on the borrowed view (no
/// materialization).
fn term_is_literal<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    term: SolutionTerm<D::Id>,
) -> Result<bool, EvalError> {
    Ok(match term {
        SolutionTerm::Existing(id) => ctx
            .dataset
            .with_term(id, |term| matches!(term, TermRef::Literal { .. }))
            .map_err(|error| ctx.workspace.source_error(error))?,
        SolutionTerm::Computed(sid) => {
            matches!(ctx.scratch.computed_value(sid), TermValue::Literal { .. })
        }
    })
}

/// A well-formed language literal has a known RDF value even though it has no
/// XSD value. Check borrowed views without materializing the lexical form.
fn term_has_language_value<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    term: SolutionTerm<D::Id>,
) -> Result<bool, EvalError> {
    match term {
        SolutionTerm::Existing(id) => ctx
            .dataset
            .with_term(id, |term| match term {
                TermRef::Literal {
                    datatype,
                    language: Some(_),
                    direction,
                    ..
                } => ctx.dataset.with_term(datatype, |term| {
                    matches!(term, TermRef::Iri(iri)
                        if iri == purrdf_iri::vocab::language_datatype_iri(direction.is_some()))
                }),
                _ => Ok(false),
            })
            .map_err(|error| ctx.workspace.source_error(error))?
            .map_err(|error| ctx.workspace.source_error(error)),
        SolutionTerm::Computed(sid) => Ok(has_language_value(ctx.scratch.computed_value(sid))),
    }
}

fn has_language_value(value: &TermValue) -> bool {
    matches!(value, TermValue::Literal {
        datatype, language: Some(_), direction, ..
    } if datatype == purrdf_iri::vocab::language_datatype_iri(direction.is_some()))
}

/// Whether a solution term is a triple term, checked on the borrowed view (no
/// materialization) — mirrors [`term_is_literal`].
fn term_is_triple<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    term: SolutionTerm<D::Id>,
) -> Result<bool, EvalError> {
    Ok(match term {
        SolutionTerm::Existing(id) => ctx
            .dataset
            .with_term(id, |term| matches!(term, TermRef::Triple { .. }))
            .map_err(|error| ctx.workspace.source_error(error))?,
        SolutionTerm::Computed(sid) => {
            matches!(ctx.scratch.computed_value(sid), TermValue::Triple { .. })
        }
    })
}

/// Whether a solution term is a `cdt:List` / `cdt:Map`-typed literal, checked on
/// the borrowed view (no materialization) — mirrors [`term_is_literal`]. This is
/// the gate that routes a comparison into SEP-0009's own relations; see
/// [`crate::cdt_fn::is_composite_typed`] for why an ILL-FORMED composite literal
/// answers `true` here too.
fn term_is_composite<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    term: SolutionTerm<D::Id>,
) -> Result<bool, EvalError> {
    match term {
        SolutionTerm::Existing(id) => ctx
            .dataset
            .with_term(id, |term| match term {
                TermRef::Literal {
                    datatype,
                    language: None,
                    ..
                } => ctx.dataset.with_term(datatype, |term| {
                    matches!(term,
                        TermRef::Iri(iri) if purrdf_cdt::CdtDatatype::from_iri(iri).is_some()
                    )
                }),
                _ => Ok(false),
            })
            .map_err(|error| ctx.workspace.source_error(error))?
            .map_err(|error| ctx.workspace.source_error(error)),
        SolutionTerm::Computed(sid) => Ok(crate::cdt_fn::is_composite_typed(
            ctx.scratch.computed_value(sid),
        )),
    }
}

/// Whether a comparison of these two terms belongs to SEP-0009 rather than to the
/// XSD value space: composite literals have their own equality and ordering —
/// value-space element-wise for a `cdt:List`, and by *term* for a `cdt:Map`'s keys
/// — which neither the XSD value space nor RDF-term equality can express.
fn is_cdt_pair<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    ta: SolutionTerm<D::Id>,
    tb: SolutionTerm<D::Id>,
) -> Result<bool, EvalError> {
    Ok(term_is_composite(ctx, ta)? || term_is_composite(ctx, tb)?)
}

/// SEP-0009's own `=` / `<` / `<=` / `>` / `>=`, for a pair [`is_cdt_pair`] has
/// already claimed. `None` is a SPARQL type error.
fn cdt_compare<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    relation: crate::cdt_fn::CdtRelation,
    ta: SolutionTerm<D::Id>,
    tb: SolutionTerm<D::Id>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let av = owned_value_of(ctx, ta)?;
    let bv = owned_value_of(ctx, tb)?;
    crate::cdt_fn::compare_admitted(relation, &av, &bv, &ctx.growth)?
        .map(|answer| intern_boolean(ctx, answer))
        .transpose()
}

/// A comparison over two evaluated operands: compare in the XSD value space, and test
/// the resulting [`Ordering`] with `keep`. `None` (error/unbound operand or
/// incomparable values) propagates.
pub(crate) fn compare_terms<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    ta: Option<SolutionTerm<D::Id>>,
    tb: Option<SolutionTerm<D::Id>>,
    relation: crate::cdt_fn::CdtRelation,
    keep: impl Fn(Ordering) -> bool,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let (Some(ta), Some(tb)) = (ta, tb) else {
        return Ok(None);
    };
    // A composite-typed operand is diverted BEFORE the sameTerm short-circuit
    // below, which would otherwise answer the wrong thing for the very case the
    // corpus singles out: `list-functions/list-less-equal-28.rq` requires
    // `"[_:b]"^^cdt:List <= "[_:b]"^^cdt:List` — one identical RDF term on both
    // sides — to be UNBOUND, because SPARQL `<` has no answer where a blank node
    // stands. `keep(Ordering::Equal)` would call it `true`.
    if is_cdt_pair(ctx, ta, tb)? {
        return cdt_compare(ctx, relation, ta, tb);
    }
    // sameTerm short-circuit: identical terms are equal regardless of value space —
    // except NaN, the one value that is not equal to itself under the numeric
    // operators. `<=`/`>=` map to `logical-or(op:numeric-less-than,
    // op:numeric-equal)` (and the `greater-than` twin), every one of which is false
    // for a NaN operand (XPath F&O §4.3), so `NaN <= NaN` is false, not `true`.
    if ta == tb {
        let kept = keep(Ordering::Equal) && !term_holds_nan(ctx, ta)?;
        return Ok(Some(intern_boolean(ctx, kept)?));
    }
    // Value-space comparison over borrowed term views (no owned TermValue
    // clones). Distinct non-value terms (IRIs/blanks) or incomparable value
    // spaces are a type error (`None`), exactly as before. Each side is parsed
    // through the per-query id→XSD memo; the two calls are sequenced (not a tuple
    // literal) because each takes `&mut ctx`.
    let ax = xsd_of_term(ctx, ta)?;
    let bx = xsd_of_term(ctx, tb)?;
    let ord = match (ax, bx) {
        // A numeric pair with a NaN operand is unordered, and every numeric
        // comparison operator answers `false` for it (op:numeric-less-than and
        // op:numeric-greater-than are false when either operand is NaN, and so is
        // the op:numeric-equal half of `<=`/`>=`) — a definite answer, not the
        // type error `value_cmp`'s `None` would otherwise read as.
        (Some(ax), Some(bx)) if is_numeric_nan_pair(&ax, &bx) => {
            return Ok(Some(intern_boolean(ctx, false)?));
        }
        (Some(ax), Some(bx)) => {
            // Two binary floats on a workspace that admits nothing: their comparison
            // costs `Cost::ZERO` and asks the numeric frame for no layout, so no charge
            // and no admission is skipped by comparing the machine values directly
            // (the NaN pairs were answered above, so the order always exists).
            let direct = (!ctx.growth.is_bounded())
                .then(|| float_order(&ax, &bx))
                .flatten();
            if direct.is_none()
                && !numeric_step_admitted(ctx, numeric_cost(&ax, &bx, CostOp::Compare))
            {
                return Ok(None);
            }
            if let (SolutionTerm::Existing(left), SolutionTerm::Existing(right)) = (ta, tb) {
                let certified = ctx
                    .dataset
                    .checked_read(|dataset| dataset.certified_value_order(left, right))
                    .map_err(|error| ctx.workspace.source_error(error))?
                    .map_err(|error| ctx.workspace.source_error(error))?;
                if let Some(order) = certified {
                    return Ok(Some(intern_boolean(ctx, keep(order))?));
                }
            }
            if let Some(order) = direct {
                Some(order)
            } else {
                let mut frame = crate::native_numeric::NumericFrame::new(&ctx.growth);
                let compared = purrdf_xsd::ops::value_cmp_admitted(&ax, &bx, &mut |layout| {
                    frame.admit(layout)
                });
                frame.finish_scalar(compared)?
            }
        }
        _ => None,
    };
    ord.map(|ord| intern_boolean(ctx, keep(ord))).transpose()
}

/// The order of two non-NaN `xsd:float` / `xsd:double` values, which promote exactly
/// to `f64`; `None` for any other pair, and for a NaN operand.
fn float_order(a: &XsdValue, b: &XsdValue) -> Option<Ordering> {
    fn wide(value: &XsdValue) -> Option<f64> {
        match value {
            XsdValue::Float(x) => Some(f64::from(*x)),
            XsdValue::Double(x) => Some(*x),
            _ => None,
        }
    }
    wide(a)?.partial_cmp(&wide(b)?)
}

/// SPARQL `a = b` over two evaluated operands (SPARQL 1.2 §17.3).
///
/// Operator mapping compares numeric values and triple components under `=`.
/// The general RDF-value fallback distinguishes known inequality, such as a
/// distinct IRI or a known language value, from an undecidable comparison.
/// The fallback operation is independently exposed by [`compare_native_values`],
/// not as a callable function in the SPARQL grammar.
pub(crate) fn equal_terms<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    ta: Option<SolutionTerm<D::Id>>,
    tb: Option<SolutionTerm<D::Id>>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let (Some(ta), Some(tb)) = (ta, tb) else {
        return Ok(None);
    };
    // A composite-typed operand takes SEP-0009's own `=`, which is not the XSD
    // value space and not RDF-term equality: a `cdt:List` compares element-wise by
    // VALUE (`list-functions/list-equals-04.rq` makes `[1,2]` equal
    // `['+1'^^xsd:integer, 2.0]`) while a `cdt:Map`'s KEYS compare by term
    // (`map-equals-04.rq` makes the same pair of maps UNequal). Checked before the
    // sameTerm short-circuit so the diversion is unconditional and `=`/`<` agree
    // about which relation they are in.
    if is_cdt_pair(ctx, ta, tb)? {
        return cdt_compare(ctx, crate::cdt_fn::CdtRelation::Equal, ta, tb);
    }
    // sameTerm short-circuit: identical terms are equal regardless of value space —
    // except NaN: `=` on numerics is `op:numeric-equal`, which is false for a NaN
    // operand even where `sameTerm` is true (SPARQL 1.2 §17.4.2.2). A triple term
    // compares componentwise under this same `=`, so one holding a NaN at any depth
    // is unequal to itself too, as two distinct spellings of it are.
    if ta == tb {
        let equal = !term_holds_nan(ctx, ta)?;
        return Ok(Some(intern_boolean(ctx, equal)?));
    }
    // Distinct `SolutionTerm`s are distinct RDF terms BY CONSTRUCTION: the dataset
    // builder interns terms by value (one id per value, table kept as-is at
    // freeze), the scratch interner dedups by value, and the promotion rule makes
    // an Existing/Computed cross-pair unequal in value. So `rdf_equal`'s
    // structural `a == b` fallback can never fire once `ta != tb`; only the
    // value-space comparison, the triple-term recursion, and the literal/
    // non-literal split remain — evaluated here on borrowed views (no owned
    // `TermValue` clones) EXCEPT for the triple-term case, which materializes
    // both sides to recurse componentwise (RDF 1.2 `op-2`: triple terms compare
    // structurally under `=`, not sameTerm-or-unequal).
    if term_is_triple(ctx, ta)? && term_is_triple(ctx, tb)? {
        let av = owned_value_of(ctx, ta)?;
        let bv = owned_value_of(ctx, tb)?;
        return equal_values(&av, &bv, ctx.language_strings, &ctx.growth)?
            .map(|eq| intern_boolean(ctx, eq))
            .transpose();
    }
    let ax = xsd_of_term(ctx, ta)?;
    let bx = xsd_of_term(ctx, tb)?;
    let eq = match (ax.as_ref(), bx.as_ref()) {
        (Some(ax), Some(bx)) => {
            if !numeric_step_admitted(ctx, numeric_cost(ax, bx, CostOp::Compare)) {
                return Ok(None);
            }
            sparql_value_eq_admitted(ax, bx, &ctx.growth)?
        }
        _ => {
            if term_is_literal(ctx, ta)? && term_is_literal(ctx, tb)? {
                // sameValue distinguishes known unequal language values from
                // unknown datatypes and ill-typed XSD literals, which still error;
                // the language-string extension answers a language value against
                // either of them as unequal.
                let a_language = term_has_language_value(ctx, ta)?;
                let b_language = term_has_language_value(ctx, tb)?;
                let known = (ax.is_some() || a_language) && (bx.is_some() || b_language);
                let extended = ctx.language_strings == LanguageStringEquality::Disjoint
                    && (a_language || b_language);
                (known || extended).then_some(false)
            } else {
                // Distinct terms of (at least one) non-literal kind: known unequal.
                Some(false)
            }
        }
    };
    eq.map(|eq| intern_boolean(ctx, eq)).transpose()
}

/// One `expr IN (list)` candidate against the evaluated needle `target` (whose value is
/// `target_value`): `Some(true)` when they are equal (value semantics), `Some(false)`
/// when they are not, `None` when the comparison is an error. The list is true at its
/// first equal candidate, and an error propagates only if no candidate is equal
/// (SPARQL §17.4.1.9).
pub(crate) fn in_candidate<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    target: SolutionTerm<D::Id>,
    target_value: &TermValue,
    candidate: SolutionTerm<D::Id>,
) -> Result<Option<bool>, EvalError> {
    // An identical candidate is equal — unless it is NaN, or a triple term holding
    // one, which `=` never equals.
    if target == candidate {
        return Ok(Some(!value_holds_nan_admitted(target_value, &ctx.growth)?));
    }
    let cv = owned_value_of(ctx, candidate)?;
    // Two numbers past the bounded variants align their coefficients to compare:
    // priced from the lexical forms, which the comparison then reads.
    if !(machine_word_lexical(target_value) && machine_word_lexical(&cv))
        && let (Some(a), Some(b)) = (literal_shape(target_value), literal_shape(&cv))
        && !(a.is_bounded() && b.is_bounded())
        && !numeric_step_admitted(ctx, a.cmp_cost(b))
    {
        return Ok(None);
    }
    equal_values(target_value, &cv, ctx.language_strings, &ctx.growth)
}

/// Whether `value` is anything but a literal, or a literal whose lexical form is
/// nineteen bytes or fewer: at most eighteen fractional digits and nineteen digits
/// in all, so any number it spells fits the machine words.
pub(crate) fn machine_word_lexical(value: &TermValue) -> bool {
    match value {
        TermValue::Literal { lexical_form, .. } => lexical_form.len() <= 19,
        _ => true,
    }
}

/// The size of the `xsd:integer`/`xsd:decimal` value a literal denotes, read off its
/// lexical form without parsing it; `None` for any other term.
pub(crate) fn literal_shape(value: &TermValue) -> Option<purrdf_xsd::exact::cost::Shape> {
    match value {
        TermValue::Literal {
            lexical_form,
            datatype,
            language: None,
            ..
        } => purrdf_xsd::exact::cost::Shape::of_lexical(
            lexical_form,
            XsdDatatype::from_iri(datatype)?,
        ),
        _ => None,
    }
}

/// RDF term value-equality (`=`). `None` = type error (two literals not comparable).
///
/// RDF 1.2 triple terms compare *structurally*, componentwise, under this SAME `=`
/// relation — not by identity (SPARQL §17.4.1.7 extended to RDF 1.2 triple terms):
/// two triple terms are equal iff their subjects, predicates and objects are pairwise
/// `=`-equal, however deeply that nests. A component pair that is definitely unequal
/// decides the whole comparison `false`, whatever another component answered;
/// otherwise a component pair that errors makes the whole comparison an error
/// (`None`); otherwise the terms are equal. The pairs are walked over a work list,
/// subject, predicate then object at every level, so a term nested to any depth costs
/// no machine stack.
///
/// The native `=` answer without the disjoint language-value extension.
#[cfg(test)]
fn rdf_equal(a: &TermValue, b: &TermValue) -> Option<bool> {
    rdf_equal_in(a, b, LanguageStringEquality::Core)
}

/// [`rdf_equal`], with `language_strings` choosing whether the operator
/// extension [`crate::QueryOptions::disjoint_language_strings`] describes applies.
#[cfg(test)]
fn rdf_equal_in(
    a: &TermValue,
    b: &TermValue,
    language_strings: LanguageStringEquality,
) -> Option<bool> {
    equal_values(
        a,
        b,
        language_strings,
        &crate::WorkspaceCapability::resident(),
    )
    .expect("resident term equality allocation")
}

/// Compare borrowed native values under SPARQL `=` semantics.
///
/// This is the value-level equality used by expression evaluation, including
/// numeric promotion, NaN, scoped blanks, RDF 1.2 triple components and SEP-0009
/// composite values. It neither renders operands nor constructs a query/store.
/// `language_strings` explicitly selects the core rule or its disjoint extension;
/// `workspace` retains the caller's allocation admission.
///
/// `Ok(None)` is a SPARQL expression error, distinct from a boolean answer.
///
/// # Errors
/// Returns the original operational or allocation refusal from the comparison.
pub fn equal_values(
    a: &TermValue,
    b: &TermValue,
    language_strings: LanguageStringEquality,
    workspace: &crate::WorkspaceCapability,
) -> Result<Option<bool>, EvalError> {
    compare_value_terms(
        a,
        b,
        TermEquality::Operator(language_strings),
        ValueComparisonContext {
            workspace,
            governor: None,
            held_scratch_bytes: 0,
        },
    )
}

/// The current SPARQL 1.2 value equality modes for native callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ValueComparison {
    /// Operator mapping with the same-value fallback. A false triple component
    /// masks an expression error according to SPARQL conjunction.
    Equal,
    /// Negate a decided operator equality. Comparison errors are unchanged.
    NotEqual,
    /// RDF same-value comparison, without the operator table. This mode is not
    /// a callable function in the SPARQL query grammar.
    SameValue,
}

/// Compare native terms under the current SPARQL 1.2 value law.
///
/// `Ok(None)` is an undecidable comparison, not known inequality. An active
/// governor admits exact numeric work, temporary storage and the native
/// comparison using its original workspace.
///
/// # Errors
/// Returns physical failure unchanged or `WorkspaceStopped` with the original
/// typed trip latched on the supplied governor.
pub fn compare_native_values(
    a: &TermValue,
    b: &TermValue,
    comparison: ValueComparison,
    governor: Option<&crate::GovernorState>,
) -> Result<Option<bool>, EvalError> {
    let resident = crate::WorkspaceCapability::resident();
    let context = ValueComparisonContext::new(governor, &resident);
    context.charge(purrdf_xsd::exact::Cost::new(1, 0))?;
    compare_charged_values(a, b, comparison, context)
}

/// Construct foreign native operands under the original request's allocation
/// and progress controls, then compare them without copying them again.
///
/// The producer uses the supplied memory for both operands, releases any
/// construction scratch, and returns both values with their original grants.
/// # Errors
/// Returns physical failure unchanged or `WorkspaceStopped` with the original
/// typed trip latched on the supplied governor.
pub fn compare_authored_values(
    comparison: ValueComparison,
    governor: Option<&crate::GovernorState>,
    produce: impl FnOnce(
        &mut purrdf_lex::allocation::Memory<'_, dyn purrdf_lex::allocation::Admission + '_>,
    ) -> Result<(TermValue, TermValue), purrdf_lex::allocation::StorageError>,
) -> Result<Option<bool>, EvalError> {
    use purrdf_lex::allocation::{Admission, Memory};

    let resident = crate::WorkspaceCapability::resident();
    let context = ValueComparisonContext::new(governor, &resident);
    context.charge(purrdf_xsd::exact::Cost::new(1, 0))?;
    let mut admission = ValueComparisonAdmission::new(context);
    let (a, b) = produce(&mut Memory::new(&mut admission as &mut dyn Admission))
        .map_err(|error| admission.storage_error(error, "native value comparison operands"))?;
    let context = context.with_live_scratch(admission.frame.admitted_bytes())?;
    compare_charged_values(&a, &b, comparison, context)
}

fn compare_charged_values(
    a: &TermValue,
    b: &TermValue,
    comparison: ValueComparison,
    context: ValueComparisonContext<'_>,
) -> Result<Option<bool>, EvalError> {
    let law = match comparison {
        ValueComparison::Equal | ValueComparison::NotEqual => {
            TermEquality::OperatorWithSameValueFallback
        }
        ValueComparison::SameValue => TermEquality::SameValue,
    };
    let answer = compare_value_terms(a, b, law, context)?;
    Ok(if comparison == ValueComparison::NotEqual {
        answer.map(|answer| !answer)
    } else {
        answer
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TermEquality {
    Operator(LanguageStringEquality),
    OperatorWithSameValueFallback,
    SameValue,
}

#[derive(Clone, Copy)]
struct ValueComparisonContext<'a> {
    workspace: &'a crate::WorkspaceCapability,
    governor: Option<&'a crate::GovernorState>,
    held_scratch_bytes: u64,
}

impl<'a> ValueComparisonContext<'a> {
    fn new(
        governor: Option<&'a crate::GovernorState>,
        resident: &'a crate::WorkspaceCapability,
    ) -> Self {
        Self {
            workspace: governor.map_or(resident, crate::GovernorState::workspace_capability),
            governor,
            held_scratch_bytes: 0,
        }
    }

    fn with_live_scratch(mut self, bytes: usize) -> Result<Self, EvalError> {
        let bytes = u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?;
        self.held_scratch_bytes = self.held_scratch_bytes.saturating_add(bytes);
        Ok(self)
    }

    fn charge(self, cost: purrdf_xsd::exact::Cost) -> Result<(), EvalError> {
        use purrdf_core::ResourceDimension::{Fuel, ScratchBytes};

        let Some(governor) = self.governor else {
            return Ok(());
        };
        if governor.poll_stop().is_some() || governor.tripped().is_some() {
            return Err(EvalError::WorkspaceStopped);
        }
        let point = crate::ChargePoint::RowExpressionEvaluation;
        if cost.work() != 0 {
            governor
                .charge_if_engaged(Fuel, cost.work().saturating_mul(point.cost()))
                .map_err(|_| EvalError::WorkspaceStopped)?;
        }
        if cost.bytes() != 0 && governor.is_engaged_in(ScratchBytes) {
            governor
                .admit_transient(
                    ScratchBytes,
                    self.held_scratch_bytes.saturating_add(cost.bytes()),
                )
                .map_err(|_| EvalError::WorkspaceStopped)?;
        }
        Ok(())
    }

    fn parse_literal(
        self,
        value: &TermValue,
    ) -> Result<Option<crate::parsed_value::ParsedValue>, EvalError> {
        let TermValue::Literal {
            lexical_form,
            datatype,
            ..
        } = value
        else {
            return Ok(None);
        };
        if self.governor.is_some()
            && !machine_word_lexical(value)
            && literal_shape(value).is_some_and(|shape| {
                // Excess leading zeros can make a bounded value expensive to read.
                // Forty bytes cover a machine coefficient, sign and decimal point.
                !shape.is_bounded() || lexical_form.len() > 40
            })
        {
            let bytes =
                u64::try_from(lexical_form.len()).map_err(|_| EvalError::WorkspaceBoundOverflow)?;
            self.charge(purrdf_xsd::exact::cost::parse(bytes))?;
        }
        parse_owned_xsd(lexical_form, datatype, self.workspace)
    }
}

struct ValueComparisonAdmission<'a> {
    context: ValueComparisonContext<'a>,
    frame: crate::workspace::LexicalFrame,
}

impl<'a> ValueComparisonAdmission<'a> {
    fn new(context: ValueComparisonContext<'a>) -> Self {
        Self {
            context,
            frame: crate::workspace::LexicalFrame::new(context.workspace),
        }
    }

    fn storage_error(
        &mut self,
        error: purrdf_lex::allocation::StorageError,
        construct: &'static str,
    ) -> EvalError {
        use purrdf_lex::allocation::StorageError;

        if error == StorageError::AdmissionFailed {
            self.frame.storage_error(error, construct)
        } else {
            self.context.workspace.storage_error(error, construct)
        }
    }
}

impl purrdf_lex::allocation::Admission for ValueComparisonAdmission<'_> {
    fn progress_enabled(&self) -> bool {
        self.context.governor.is_some()
    }

    fn checkpoint(&mut self, units: u64) -> Result<(), purrdf_lex::allocation::StorageError> {
        self.context
            .charge(purrdf_xsd::exact::Cost::new(units, 0))
            .map_err(|_| purrdf_lex::allocation::StorageError::AdmissionFailed)
    }

    fn resize(&mut self, live_bytes: usize) -> Result<(), purrdf_lex::allocation::StorageError> {
        use purrdf_lex::allocation::StorageError;

        if live_bytes > self.frame.admitted_bytes() {
            let bytes = u64::try_from(live_bytes).map_err(|_| StorageError::SizeOverflow)?;
            self.context
                .charge(purrdf_xsd::exact::Cost::new(0, bytes))
                .map_err(|_| StorageError::AdmissionFailed)?;
        }
        self.frame.resize(live_bytes)
    }
}

fn compare_value_terms(
    a: &TermValue,
    b: &TermValue,
    law: TermEquality,
    context: ValueComparisonContext<'_>,
) -> Result<Option<bool>, EvalError> {
    let mut admission = ValueComparisonAdmission::new(context);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut admission);
    let mut pending: purrdf_lex::walk::WorkList<(&TermValue, &TermValue), 8> =
        purrdf_lex::walk::WorkList::new();
    pending
        .try_push_admitted((a, b), &mut memory)
        .map_err(|error| {
            memory
                .admission_mut()
                .storage_error(error, "term equality walk")
        })?;
    let mut errored = false;
    let mut equal = true;
    while let Some((a, b)) = pending.pop() {
        // A triple-term pair is compared by its components, before the XSD/literal
        // path so it never falls through to the "distinct non-literal kind ⇒ unequal"
        // default, which would wrongly treat e.g. `<<(:a :b 123)>>` and
        // `<<(:a :b 123.0)>>` as unequal even though `123 = 123.0` in the XSD value
        // space (W3C `eval-triple-terms` `op-2`).
        if let (
            TermValue::Triple {
                s: s1,
                p: p1,
                o: o1,
            },
            TermValue::Triple {
                s: s2,
                p: p2,
                o: o2,
            },
        ) = (a, b)
        {
            for pair in [(&**o1, &**o2), (&**p1, &**p2), (&**s1, &**s2)] {
                context.charge(purrdf_xsd::exact::Cost::new(1, 0))?;
                pending
                    .try_push_admitted(pair, &mut memory)
                    .map_err(|error| {
                        memory
                            .admission_mut()
                            .storage_error(error, "term equality walk")
                    })?;
            }
            continue;
        }
        let leaf = context.with_live_scratch(memory.admitted_bytes())?;
        match leaf_equal_admitted(a, b, law, leaf)? {
            Some(false) if law != TermEquality::SameValue => return Ok(Some(false)),
            Some(false) => equal = false,
            // In sameValue one undecidable component makes the entire answer
            // an expression error, even if another component is unequal.
            None if law == TermEquality::SameValue => return Ok(None),
            None => errored = true,
            Some(true) => {}
        }
    }
    Ok((!errored).then_some(equal))
}

/// Compare a pair of which at most one is a triple term.
fn leaf_equal_admitted(
    a: &TermValue,
    b: &TermValue,
    law: TermEquality,
    context: ValueComparisonContext<'_>,
) -> Result<Option<bool>, EvalError> {
    let workspace = context.workspace;
    let same_value = law == TermEquality::SameValue;
    let current_fallback = !matches!(law, TermEquality::Operator(_));
    if current_fallback && (!is_literal(a) || !is_literal(b)) {
        // Triple pairs were decomposed by the caller. For every other
        // non-literal pair both sameTerm and the fallback reduce to identity.
        return if std::mem::discriminant(a) != std::mem::discriminant(b) {
            Ok(Some(false))
        } else {
            workspace.terms_equal(a, b).map(Some)
        };
    }
    // Identity succeeds even for an ill-typed or unknown literal.
    if same_value && workspace.terms_equal(a, b)? {
        return Ok(Some(true));
    }
    // SEP-0009 composite equality, for the value-space paths that reach this
    // function rather than [`equal_terms`]: `IN` (§17.4.1.9) and the componentwise
    // triple-term comparison. The same diversion, on the same rule, so a
    // `cdt:List` inside a triple term compares the way it does outside one.
    if crate::cdt_fn::is_composite_typed(a) || crate::cdt_fn::is_composite_typed(b) {
        return crate::cdt_fn::compare_admitted(crate::cdt_fn::CdtRelation::Equal, a, b, workspace);
    }
    let ax = context.parse_literal(a)?;
    let bx = context.parse_literal(b)?;
    if context.governor.is_some()
        && let (Some(ax), Some(bx)) = (ax.as_deref(), bx.as_deref())
    {
        context.charge(numeric_cost(ax, bx, CostOp::Compare))?;
    }
    Ok(match (ax.as_deref(), bx.as_deref()) {
        (Some(ax), Some(bx)) if same_value && ax.is_numeric() && bx.is_numeric() => {
            same_numeric_value(ax, bx, context)?
        }
        (Some(ax), Some(bx)) => {
            let equal = sparql_value_eq_admitted(ax, bx, workspace)?;
            // The typed comparator already handles shared derived spaces such
            // as the duration family. If it has no answer between known,
            // distinct primitives (XSD 1.1 §2.2.2), equality is false.
            equal.or_else(|| (current_fallback && ax.datatype() != bx.datatype()).then_some(false))
        }
        _ => {
            if !same_value && workspace.terms_equal(a, b)? {
                Some(true)
            } else if is_literal(a) && is_literal(b) {
                let a_language = has_language_value(a);
                let b_language = has_language_value(b);
                let known = (ax.is_some() || a_language) && (bx.is_some() || b_language);
                let extended = law == TermEquality::Operator(LanguageStringEquality::Disjoint)
                    && (a_language || b_language);
                (known || extended).then_some(false)
            } else {
                // Distinct terms of (at least one) non-literal kind: known unequal.
                Some(false)
            }
        }
    })
}

/// Compare the numeric values themselves, without `=` operator promotion.
fn same_numeric_value(
    ax: &XsdValue,
    bx: &XsdValue,
    context: ValueComparisonContext<'_>,
) -> Result<Option<bool>, EvalError> {
    use purrdf_xsd::{bigint::LimbScratchError, exact::Cost};

    let a_nan = is_xsd_nan(ax);
    let b_nan = is_xsd_nan(bx);
    if a_nan || b_nan {
        return Ok(Some(a_nan && b_nan));
    }
    let mut frame = crate::native_numeric::NumericFrame::new(context.workspace);
    let mut governor_refusal = None;
    let compared = purrdf_xsd::numeric::numeric_total_cmp_admitted(ax, bx, &mut |layout| {
        let bytes =
            u64::try_from(layout.required_bytes()).map_err(|_| LimbScratchError::SizeOverflow)?;
        if bytes != 0
            && let Err(error) = context.charge(Cost::new(0, bytes))
        {
            governor_refusal = Some(error);
            return Err(LimbScratchError::AllocationFailed);
        }
        frame.admit(layout)
    });
    if let Some(error) = governor_refusal {
        return Err(error);
    }
    frame.finish_scalar(compared.map(|order| order.map(|order| order == Ordering::Equal)))
}

/// Whether `x` is the `xsd:double`/`xsd:float` NaN value.
fn is_xsd_nan(x: &XsdValue) -> bool {
    matches!(x, XsdValue::Double(d) if d.is_nan()) || matches!(x, XsdValue::Float(f) if f.is_nan())
}

/// Whether `term` is a NaN of `xsd:double` or `xsd:float`.
///
/// Out of line on purpose. Its caller is reached from the expression evaluator, which
/// recurses once per nested `EXISTS`; an inlined copy would carry an `XsdValue`
/// temporary in every level's frame, for a question the identical-term shortcut asks
/// once.
#[inline(never)]
fn term_is_nan<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    term: SolutionTerm<D::Id>,
) -> Result<bool, EvalError> {
    Ok(xsd_of_term(ctx, term)?.as_deref().is_some_and(is_xsd_nan))
}

/// Whether `term` is a NaN, or a triple term with a NaN component at any depth: the
/// terms `=` answers `false` against themselves, because a triple term compares
/// componentwise under `op:numeric-equal` ([`equal_values`]).
///
/// Out of line for the reason [`term_is_nan`] is; the triple-term walk materializes
/// the term only when it IS a triple term.
#[inline(never)]
fn term_holds_nan<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    term: SolutionTerm<D::Id>,
) -> Result<bool, EvalError> {
    if term_is_triple(ctx, term)? {
        let value = owned_value_of(ctx, term)?;
        return value_holds_nan_admitted(&value, &ctx.growth);
    }
    term_is_nan(ctx, term)
}

/// [`term_holds_nan`] over a materialized value, walking nested triple terms over a
/// work list so a deep term costs no machine stack.
fn value_holds_nan_admitted(
    value: &TermValue,
    workspace: &crate::WorkspaceCapability,
) -> Result<bool, EvalError> {
    let mut frame = crate::workspace::LexicalFrame::new(workspace);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
    let mut pending: purrdf_lex::walk::WorkList<&TermValue, 8> = purrdf_lex::walk::WorkList::new();
    pending
        .try_push_admitted(value, &mut memory)
        .map_err(|error| memory.admission_mut().storage_error(error, "NaN term walk"))?;
    while let Some(value) = pending.pop() {
        match value {
            TermValue::Triple { s, p, o } => {
                for part in [&**s, &**p, &**o] {
                    pending
                        .try_push_admitted(part, &mut memory)
                        .map_err(|error| {
                            memory.admission_mut().storage_error(error, "NaN term walk")
                        })?;
                }
            }
            TermValue::Literal {
                lexical_form,
                datatype,
                ..
            } if matches!(
                XsdDatatype::from_iri(datatype),
                Some(XsdDatatype::Float | XsdDatatype::Double)
            ) && parse_owned_xsd(lexical_form, datatype, workspace)?
                .as_deref()
                .is_some_and(is_xsd_nan) =>
            {
                return Ok(true);
            }
            _ => {}
        }
    }
    Ok(false)
}

/// Whether `ax`/`bx` is a numeric pair with at least one NaN operand: the pair every
/// numeric comparison operator answers `false` for (XPath F&O §4.3,
/// `op:numeric-equal`, `op:numeric-less-than`, `op:numeric-greater-than`), which the
/// SPARQL operator mapping (§17.3) applies to `=`, `<`, `>`, `<=`, `>=` and — through
/// `fn:not(op:numeric-equal)` — makes `!=` `true`.
fn is_numeric_nan_pair(ax: &XsdValue, bx: &XsdValue) -> bool {
    ax.is_numeric() && bx.is_numeric() && (is_xsd_nan(ax) || is_xsd_nan(bx))
}

/// `=` equality between two already-typed XSD values: [`value_equal`]'s
/// value-space comparison, plus the answers `value_cmp` cannot give for NaN and for
/// the disjoint dateTime/date primitive value spaces. On a
/// numeric pair `=` is `op:numeric-equal`, which is `false` whenever either operand
/// is NaN — NaN against another number, and NaN against NaN, of either or both of
/// `xsd:float`/`xsd:double` (SPARQL 1.2 §17.4.2.2: "The Operator Mapping for "="
/// is the function op:numeric-equal which is defined to return false when
/// comparing arguments involving NaN. However, sameTerm(...NaN, ...NaN) is true.").
/// The pair is unordered, but the answer is a definite `false` (so `!=`, its
/// `fn:not`, is `true`), never the type error an unordered comparison would read as.
#[cfg(test)]
pub(crate) fn sparql_value_eq(ax: &XsdValue, bx: &XsdValue) -> Option<bool> {
    sparql_value_eq_admitted(ax, bx, &crate::WorkspaceCapability::resident())
        .expect("resident value equality allocation")
}

fn sparql_value_eq_admitted(
    ax: &XsdValue,
    bx: &XsdValue,
    workspace: &crate::WorkspaceCapability,
) -> Result<Option<bool>, EvalError> {
    if is_numeric_nan_pair(ax, bx) {
        return Ok(Some(false));
    }
    // XSD 1.1 §2.2.2: these primitive value spaces are disjoint. Their
    // partial ordering is undefined, but sameValue knows they are unequal.
    if matches!(
        (ax, bx),
        (XsdValue::DateTime(_), XsdValue::Date(_)) | (XsdValue::Date(_), XsdValue::DateTime(_))
    ) {
        return Ok(Some(false));
    }
    let mut frame = crate::native_numeric::NumericFrame::new(workspace);
    let compared = purrdf_xsd::ops::value_equal_admitted(ax, bx, &mut |layout| frame.admit(layout));
    frame.finish_scalar(compared)
}

fn is_literal(v: &TermValue) -> bool {
    matches!(v, TermValue::Literal { .. })
}

/// Collect all [`Variable`]s referenced inside expression positions within `expr` —
/// PLUS, for a nested [`Expression::Exists`]/`NOT EXISTS`, every variable its inner
/// pattern mentions ANYWHERE, triple/leaf positions included, not just that inner
/// pattern's own expression positions.
///
/// The extra reach is load-bearing, not merely conservative: `EXISTS`'s per-row
/// substitution (SEP-0007's `Replace` mechanism, `substitute_pattern`) applies
/// Values Insertion at a `Bgp`/`Path` LEAF exactly as it rewrites an expression
/// constant, so an outer-bound variable a nested `EXISTS`'s inner pattern shares
/// SOLELY through a triple position (never its own FILTER/BIND) still needs the
/// leaf substitution `wrap_with_expr_term_only_values` supplies where an
/// `Expression` constant cannot reach.
///
/// # Relationship to `analyze_pattern`'s `free_vars` — deliberately asymmetric, not "never diverge"
///
/// [`crate::governor::soundness::analyze_pattern_admitted`]'s `free_vars` output computes a
/// SEPARATE "every variable reachable anywhere" set, independently, for the
/// [`exists`] decision site's own correlation test. The two walks are NOT required
/// to agree and in fact do not: [`pattern_all_vars`]'s doc identifies the one point
/// where they diverge (`Project`: this walk unions the projected list with
/// everything reachable through the inner pattern; `analyze_pattern` INTERSECTS the
/// inner's own free set with the projected list, since `Project` is the one true
/// scope boundary the surface language has). Every other variant's arm computes the
/// identical union in both walks, so the divergence is one-directional:
/// `pattern_all_vars(P)` — and therefore this function's `Expression::Exists`
/// reach — is always a SUPERSET of (or equal to) `analyze_pattern(P).free_vars` for
/// the same inner pattern `P`.
///
/// That over-approximation is safe for THIS walk's actual consumer. Correlation
/// DETECTION never reads this function's output at all — [`crate::eval::
/// PreparedExists::build`] calls `analyze_pattern` directly for that decision, and
/// an earlier task's revert-check confirmed as much: the widened
/// `Expression::Exists` arm below is VESTIGIAL for correlation detection today.
/// Its one live purpose is column preservation: `substitute_pattern_impl`'s
/// `Filter`/`Extend`/`LeftJoin`/`OrderBy`/`Group` arms build the `free` set handed
/// to `wrap_with_expr_term_only_values` from it (through [`Deferral`], which takes a
/// deferred nested body's widened set from its site, computed once by this same
/// walk, rather than walking the body per row), which decides which
/// outer bindings need joining in as a one-row `VALUES` table before the
/// expression evaluates. A variable this walk includes past a real `Project`
/// boundary that `analyze_pattern` would have excluded costs nothing there: a
/// candidate absent from the caller's actual `SubstitutionRow` wraps nothing, and
/// any spuriously retained variable is narrowed back out by the SEPARATE
/// `SubstitutionRow::narrow_to` mechanism the substitution walk itself applies
/// when it descends through `GraphPattern::Project` (see that method's doc) — the
/// over-approximation here, the later narrowing there, never a false negative in
/// between. Do not "optimize away" the widened `Exists` arm on the mistaken
/// assumption it still drives the correlation decision, and do not double-trust it
/// against `analyze_pattern`'s output — the two are allowed to differ.
#[cfg(test)]
pub(crate) fn expr_vars(expr: &Expression, out: &mut DetHashSet<Variable>) {
    let vars = expr_vars_admitted(expr, &crate::WorkspaceCapability::resident())
        .expect("resident expression-variable collection failed");
    out.extend(vars.vars().iter().cloned());
}

/// One node [`collect_vars_admitted`] has still to read: a pattern, beside the endpoint variable
/// whose `SERVICE` clauses contribute nothing to the walk it is part of, or an
/// expression, whose `EXISTS` bodies are walked whole.
enum VarNode<'a> {
    Pattern(&'a GraphPattern, Option<&'a Variable>),
    Expression(&'a Expression),
}

/// Add every variable the nodes in `pending`, and everything beneath them, mention to
/// `out` — the one walk beneath [`expr_vars_admitted`] and [`pattern_vars_outside_admitted`].
///
/// The list holds the nodes still to be read, so a query of any depth is read without a
/// machine-stack frame per level. `out` is a set, so the order the nodes come off the
/// list in leaves no trace in it. A pattern node counts one `VarWalked` operation in a
/// test build, whether or not it contributes anything.
fn collect_vars_admitted<'a>(
    roots: impl IntoIterator<Item = VarNode<'a>>,
    workspace: &crate::WorkspaceCapability,
) -> Result<VarSchema, EvalError> {
    let mut pending = crate::AdmittedVec::new(workspace);
    pending.try_extend(roots)?;
    let mut out = crate::solution::SchemaBuilder::new(workspace);
    let mut frame = crate::workspace::LexicalFrame::new(workspace);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);

    use purrdf_sparql_algebra::NamedNodePattern;

    while let Some(node) = pending.pop() {
        match node {
            VarNode::Expression(expr) => match expr {
                Expression::Variable(v) | Expression::Bound(v) => {
                    out.push(v.clone())?;
                }
                Expression::NamedNode(_) | Expression::Literal(_) => {}
                Expression::Or(operands) | Expression::And(operands) => {
                    pending.try_extend(operands.iter().map(VarNode::Expression))?;
                }
                Expression::Arithmetic(first, steps) => {
                    pending.push(VarNode::Expression(first))?;
                    pending.try_extend(
                        steps
                            .iter()
                            .map(|(_, operand)| VarNode::Expression(operand)),
                    )?;
                }
                Expression::Equal(a, b)
                | Expression::SameTerm(a, b)
                | Expression::Greater(a, b)
                | Expression::GreaterOrEqual(a, b)
                | Expression::Less(a, b)
                | Expression::LessOrEqual(a, b) => {
                    pending.push(VarNode::Expression(a))?;
                    pending.push(VarNode::Expression(b))?;
                }
                Expression::UnaryPlus(a) | Expression::UnaryMinus(a) | Expression::Not(a) => {
                    pending.push(VarNode::Expression(a))?;
                }
                Expression::If(c, t, e) => {
                    pending.push(VarNode::Expression(c))?;
                    pending.push(VarNode::Expression(t))?;
                    pending.push(VarNode::Expression(e))?;
                }
                Expression::In(needle, haystack) => {
                    pending.push(VarNode::Expression(needle))?;
                    pending.try_extend(haystack.iter().map(VarNode::Expression))?;
                }
                Expression::Coalesce(items) => {
                    pending.try_extend(items.iter().map(VarNode::Expression))?;
                }
                Expression::FunctionCall(_, args) => {
                    pending.try_extend(args.iter().map(VarNode::Expression))?;
                }
                // Nested EXISTS: widened to `pattern_all_vars` (see [`expr_vars`]'s doc,
                // "Relationship to `analyze_pattern`'s `free_vars`" section). VESTIGIAL
                // for correlation detection — `PreparedExists::build` walks
                // `analyze_pattern` independently for that decision, never this walk's
                // output. Its live purpose is column preservation: the result feeds
                // `wrap_with_expr_term_only_values` (via [`expr_vars`]'s callers in
                // `substitute_pattern_impl`), so a correlation reaching the nested inner
                // ONLY through a triple/leaf position (never that inner's own expression
                // positions) still gets joined in as a one-row `VALUES` table rather than
                // silently dropped from the substituted subtree. The body is walked with
                // no endpoint excluded, whatever the walk it is reached from excludes.
                Expression::Exists(inner_pat) => {
                    pending.push(VarNode::Pattern(inner_pat, None))?;
                }
            },
            VarNode::Pattern(pattern, endpoint) => {
                #[cfg(test)]
                crate::op_count::bump(crate::op_count::Op::VarWalked);

                match pattern {
                    GraphPattern::Bgp { patterns } => {
                        for tp in patterns {
                            collect_term_vars_admitted(&tp.subject, &mut out, &mut memory)?;
                            if let NamedNodePattern::Variable(v) = &tp.predicate {
                                out.push(v.clone())?;
                            }
                            collect_term_vars_admitted(&tp.object, &mut out, &mut memory)?;
                        }
                    }
                    GraphPattern::Path {
                        subject, object, ..
                    } => {
                        collect_term_vars_admitted(subject, &mut out, &mut memory)?;
                        collect_term_vars_admitted(object, &mut out, &mut memory)?;
                    }
                    GraphPattern::Values { variables, .. } => {
                        out.try_extend(variables.iter().cloned())?;
                    }
                    GraphPattern::PropertyFunction(call) => {
                        for term in call.subject_args.iter().chain(&call.object_args) {
                            collect_term_vars_admitted(term, &mut out, &mut memory)?;
                        }
                    }
                    GraphPattern::Graph { name, inner } => {
                        if let NamedNodePattern::Variable(v) = name {
                            out.push(v.clone())?;
                        }
                        pending.push(VarNode::Pattern(inner, endpoint))?;
                    }
                    // A `SERVICE` clause on the excluded endpoint contributes nothing:
                    // neither its name nor its body is read.
                    GraphPattern::Service { name, inner, .. } => {
                        let excluded =
                            matches!(name, NamedNodePattern::Variable(v) if endpoint == Some(v));
                        if !excluded {
                            if let NamedNodePattern::Variable(v) = name {
                                out.push(v.clone())?;
                            }
                            pending.push(VarNode::Pattern(inner, endpoint))?;
                        }
                    }
                    GraphPattern::Join { left, right }
                    | GraphPattern::Minus { left, right }
                    | GraphPattern::Lateral { left, right } => {
                        pending.push(VarNode::Pattern(left, endpoint))?;
                        pending.push(VarNode::Pattern(right, endpoint))?;
                    }
                    GraphPattern::Apply {
                        left,
                        right,
                        policy,
                    } => {
                        pending.push(VarNode::Pattern(left, endpoint))?;
                        pending.push(VarNode::Pattern(right, endpoint))?;
                        for (input, driver) in &policy.inputs {
                            out.try_extend([input.clone(), driver.clone()])?;
                        }
                        if let Some(optional) = &policy.optional {
                            for (input, driver) in &optional.retry_inputs {
                                out.try_extend([input.clone(), driver.clone()])?;
                            }
                        }
                    }
                    GraphPattern::Union { arms } => {
                        pending
                            .try_extend(arms.iter().map(|arm| VarNode::Pattern(arm, endpoint)))?;
                    }
                    GraphPattern::LeftJoin {
                        left,
                        right,
                        expression,
                    } => {
                        if let Some(e) = expression {
                            pending.push(VarNode::Expression(e))?;
                        }
                        pending.push(VarNode::Pattern(left, endpoint))?;
                        pending.push(VarNode::Pattern(right, endpoint))?;
                    }
                    GraphPattern::Filter { expr, inner } => {
                        pending.push(VarNode::Expression(expr))?;
                        pending.push(VarNode::Pattern(inner, endpoint))?;
                    }
                    GraphPattern::Extend {
                        inner,
                        variable,
                        expression,
                    } => {
                        out.push(variable.clone())?;
                        pending.push(VarNode::Expression(expression))?;
                        pending.push(VarNode::Pattern(inner, endpoint))?;
                    }
                    GraphPattern::Unfold {
                        inner,
                        expression,
                        element,
                        companion,
                    } => {
                        out.push(element.clone())?;
                        if let Some(companion) = companion {
                            out.push(companion.clone())?;
                        }
                        pending.push(VarNode::Expression(expression))?;
                        pending.push(VarNode::Pattern(inner, endpoint))?;
                    }
                    GraphPattern::OrderBy { inner, expression } => {
                        for oe in expression {
                            match oe {
                                purrdf_sparql_algebra::OrderExpression::Asc(e)
                                | purrdf_sparql_algebra::OrderExpression::Desc(e) => {
                                    pending.push(VarNode::Expression(e))?;
                                }
                            }
                        }
                        pending.push(VarNode::Pattern(inner, endpoint))?;
                    }
                    GraphPattern::Group {
                        inner,
                        variables,
                        aggregates,
                    } => {
                        out.try_extend(variables.iter().cloned())?;
                        for (v, agg) in aggregates {
                            out.push(v.clone())?;
                            for arg in agg.args().iter().chain(
                                agg.order_by()
                                    .iter()
                                    .map(purrdf_sparql_algebra::OrderExpression::expression),
                            ) {
                                pending.push(VarNode::Expression(arg))?;
                            }
                        }
                        pending.push(VarNode::Pattern(inner, endpoint))?;
                    }
                    GraphPattern::Distinct { inner }
                    | GraphPattern::Reduced { inner }
                    | GraphPattern::Slice { inner, .. } => {
                        pending.push(VarNode::Pattern(inner, endpoint))?;
                    }
                    GraphPattern::Project { inner, variables } => {
                        out.try_extend(variables.iter().cloned())?;
                        pending.push(VarNode::Pattern(inner, endpoint))?;
                    }
                    GraphPattern::ProjectStar { inner, variables } => {
                        out.try_extend(variables.iter().cloned())?;
                        pending.push(VarNode::Pattern(inner, endpoint))?;
                    }
                }
            }
        }
    }

    out.finish()
}

pub(crate) fn collect_term_vars_admitted(
    term: &purrdf_sparql_algebra::TermPattern,
    out: &mut crate::solution::SchemaBuilder,
    memory: &mut purrdf_lex::allocation::Memory<'_, crate::workspace::LexicalFrame>,
) -> Result<(), EvalError> {
    use purrdf_sparql_algebra::walk::MutationError;
    match term.for_each_variable_with_memory(memory, |variable, _| {
        let _ = out.push(variable.clone())?;
        Ok::<(), EvalError>(())
    }) {
        Ok(()) => Ok(()),
        Err(MutationError::Visitor(error)) => Err(error),
        Err(MutationError::Storage(error)) => Err(memory
            .admission_mut()
            .storage_error(error, "mentioned term variables")),
    }
}

/// Preserve widened EXISTS and nonnarrowing Project membership under actual
/// native work-list, schema-column, hash-array and immutable-control admission.
pub(crate) fn pattern_all_vars_admitted(
    pattern: &GraphPattern,
    workspace: &crate::WorkspaceCapability,
) -> Result<VarSchema, EvalError> {
    pattern_vars_outside_admitted(pattern, None, workspace)
}

pub(crate) fn pattern_vars_outside_admitted(
    pattern: &GraphPattern,
    endpoint: Option<&Variable>,
    workspace: &crate::WorkspaceCapability,
) -> Result<VarSchema, EvalError> {
    collect_vars_admitted([VarNode::Pattern(pattern, endpoint)], workspace)
}

pub(crate) fn expr_vars_admitted(
    expression: &Expression,
    workspace: &crate::WorkspaceCapability,
) -> Result<VarSchema, EvalError> {
    collect_vars_admitted([VarNode::Expression(expression)], workspace)
}

/// Collect EVERY variable `pattern` mentions anywhere — triple/path terms,
/// `VALUES` columns, `GRAPH`/`SERVICE` names, property-function arguments, every
/// expression position, and every variable a construct itself INTRODUCES
/// (`BIND`/`GROUP BY`/a projection list). Used by [`expr_vars`]'s widened
/// `Expression::Exists` arm (a nested `EXISTS`'s Values-Insertion substitution
/// reaches its inner's LEAF positions too, not just its own expression
/// positions — see that arm's doc and [`expr_vars`]'s own "Relationship to
/// `analyze_pattern`'s `free_vars`" section for how this walk's output relates to
/// the SEPARATE, independent walk [`crate::governor::soundness::analyze_pattern_admitted`]
/// runs — via [`crate::eval::PreparedExists::build`] — for the [`exists`] decision
/// site's own correlation test; this function's output never feeds that decision).
///
/// Also read by the call-read shape (`crate::property_fn_eval`), which needs
/// every variable a `LATERAL` injection could reach in a pattern: a superset is
/// what that reader's soundness rests on, so the widening below is exactly right
/// there too.
///
/// # Diverges from `analyze_pattern`'s `free_vars` at exactly one point
///
/// Every arm below computes the same union [`crate::governor::soundness::
/// analyze_pattern`] does for the matching [`purrdf_sparql_algebra::GraphPattern`]
/// variant — EXCEPT `Project`: this walk unions the projection LIST with
/// everything reachable through the inner pattern (no narrowing), while
/// `analyze_pattern` INTERSECTS the inner's own free set with the projection list
/// (`Project` is the one true scope boundary the surface language has). So
/// `pattern_all_vars(P)` is always a SUPERSET of (or equal to)
/// `analyze_pattern(P).free_vars` for the same `P` — see [`expr_vars`]'s doc for
/// why that one-directional divergence is safe for this walk's actual consumer.
pub(crate) fn pattern_all_vars(pattern: &GraphPattern, out: &mut DetHashSet<Variable>) {
    pattern_vars_outside(pattern, None, out);
}

/// [`pattern_all_vars`], except that a `SERVICE ?endpoint { … }` clause on `endpoint`
/// contributes nothing — neither its endpoint variable nor its body — when `endpoint` is
/// given: what the rest of `pattern` mentions. A variable absent from that set is bound
/// by nothing in `pattern` but those clauses, whose bodies never bind their own endpoint
/// (see `crate::service_endpoints`). An `EXISTS` body is walked whole, as
/// [`expr_vars`] walks it: a superset, which only ever reports a mention.
pub(crate) fn pattern_vars_outside(
    pattern: &GraphPattern,
    endpoint: Option<&Variable>,
    out: &mut DetHashSet<Variable>,
) {
    let vars =
        pattern_vars_outside_admitted(pattern, endpoint, &crate::WorkspaceCapability::resident())
            .expect("resident pattern-variable collection failed");
    out.extend(vars.vars().iter().cloned());
}

/// Which of the two `EXISTS` evaluation strategies [`force_exists_strategy_for_test`]
/// pins, overriding [`crate::governor::soundness::probe_admissible`]'s own decision.
/// Test-only (see that function's doc) — never constructed outside `cfg(test)` code.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ForcedExistsStrategy {
    /// Force the memoized evaluate-once probe, even on a shape
    /// [`crate::governor::soundness::probe_admissible`] would refuse.
    Probe,
    /// Force the per-row substituted definition, even on a shape
    /// [`crate::governor::soundness::probe_admissible`] would admit.
    Definition,
}

#[cfg(test)]
pub(crate) mod exists_work;

#[cfg(test)]
std::thread_local! {
    /// Test-only override for [`exists`]'s probe-vs-definition decision, so a
    /// differential test can force EITHER strategy on a shape regardless of what
    /// [`crate::governor::soundness::probe_admissible`] would decide — the same
    /// `#[cfg(test)]` thread-local-override idiom `crate::parallel::force_parallel_for_test`
    /// already uses for its own measurement/differential seam.
    ///
    /// Never consulted outside `cfg(test)` — the shipping decision is purely
    /// [`crate::governor::soundness::probe_admissible`]'s own analysis. Forcing PROBE on a
    /// shape the gate refuses is UNSOUND by construction: that is the entire point of the
    /// admission boundary's divergence witnesses, which use this seam to observe, and pin,
    /// the SPECIFIC wrong answer the gate exists to prevent. Forcing DEFINITION on a shape
    /// the gate admits is always sound (the definition is correct for every shape) but
    /// bypasses the memoized fast path, which is what the admissible-arm equivalence tests
    /// use it for.
    static FORCE_EXISTS_STRATEGY: std::cell::Cell<Option<ForcedExistsStrategy>> =
        const { std::cell::Cell::new(None) };
}

/// Force [`exists`]'s strategy decision to `strategy` for the current thread until the
/// returned guard is dropped (restores the prior override). Test-only.
#[cfg(test)]
#[must_use]
pub(crate) fn force_exists_strategy_for_test(
    strategy: ForcedExistsStrategy,
) -> ForceExistsStrategyGuard {
    let previous = FORCE_EXISTS_STRATEGY.with(|cell| cell.replace(Some(strategy)));
    ForceExistsStrategyGuard { previous }
}

/// RAII guard restoring the prior [`FORCE_EXISTS_STRATEGY`] override on drop.
#[cfg(test)]
pub(crate) struct ForceExistsStrategyGuard {
    previous: Option<ForcedExistsStrategy>,
}

#[cfg(test)]
impl Drop for ForceExistsStrategyGuard {
    fn drop(&mut self) {
        FORCE_EXISTS_STRATEGY.with(|cell| cell.set(self.previous));
    }
}

#[cfg(test)]
std::thread_local! {
    /// Test-only override suppressing [`exists`]'s definition-path first-witness
    /// `Slice{0, Some(1)}` wrap, so the differential test
    /// `exists_definition_path_stops_at_first_witness` can compare an UNWRAPPED
    /// control's consumption against the wrapped production path — the same
    /// `#[cfg(test)]` thread-local-override idiom [`FORCE_EXISTS_STRATEGY`] above
    /// uses for its own measurement/differential seam.
    ///
    /// Never consulted outside `cfg(test)`: production always applies the wrap.
    /// This was formerly a shipped `EvalOptions::exists_first_witness_wrap` public
    /// field, which is not what a differential-test-only control should be —
    /// moved behind this thread-local so the seam cannot be reached from outside
    /// a test build.
    static SUPPRESS_FIRST_WITNESS_WRAP: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// Suppress [`exists`]'s first-witness wrap for the current thread until the
/// returned guard is dropped (restores the prior override). Test-only.
#[cfg(test)]
#[must_use]
pub(crate) fn suppress_first_witness_wrap_for_test() -> SuppressFirstWitnessWrapGuard {
    let previous = SUPPRESS_FIRST_WITNESS_WRAP.with(|cell| cell.replace(true));
    SuppressFirstWitnessWrapGuard { previous }
}

/// RAII guard restoring the prior [`SUPPRESS_FIRST_WITNESS_WRAP`] override on drop.
#[cfg(test)]
pub(crate) struct SuppressFirstWitnessWrapGuard {
    previous: bool,
}

#[cfg(test)]
impl Drop for SuppressFirstWitnessWrapGuard {
    fn drop(&mut self) {
        SUPPRESS_FIRST_WITNESS_WRAP.with(|cell| cell.set(self.previous));
    }
}

/// Whether [`exists`]'s definition path should apply the first-witness
/// `Slice{0, Some(1)}` wrap. Always `true` in a production build — the wrap is
/// unconditional production behavior, never a runtime-configurable option.
///
/// Two `cfg`-selected definitions rather than one body with a `cfg`'d early
/// return: the production answer is then a literal `true` with no thread-local
/// in sight, which is the property this function exists to guarantee.
#[cfg(not(test))]
fn exists_apply_first_witness_wrap() -> bool {
    true
}

/// Test-build counterpart of [`exists_apply_first_witness_wrap`]: still `true` by
/// default, but [`suppress_first_witness_wrap_for_test`] can force it off for the
/// one differential test that needs an unwrapped control.
#[cfg(test)]
fn exists_apply_first_witness_wrap() -> bool {
    !SUPPRESS_FIRST_WITNESS_WRAP.with(std::cell::Cell::get)
}

/// [`exists`]'s probe-vs-definition decision: `true` runs the memoized probe, `false`
/// the per-row definition. Production logic is the one-line boolean this function
/// still computes as its fallback (`(!correlated && !stateful) ||
/// probe_admissible(..)`); the `cfg(test)` branch lets a differential test override
/// it in either direction — see [`FORCE_EXISTS_STRATEGY`]'s doc.
///
/// `stateful` gates the UNCORRELATED shortcut on top of `correlated`: an uncorrelated
/// inner that reaches a stateful builtin (`EXISTS { FILTER(RAND() > 0.5) }`, no
/// variable at all, so `correlated` is unconditionally `false`) must still take the
/// per-row definition — the memoized probe evaluates its inner exactly ONCE and
/// reuses that one answer for every outer row, which is observably wrong for a
/// builtin that draws a fresh value per evaluation
/// (`crate::parallel::function_is_builtin_stateful`'s doc: a fresh
/// `RAND()`/`UUID()`/`BNODE()` per evaluation, not per site). `probe_admissible`
/// itself already refuses a directly-reachable stateful builtin unconditionally
/// (`expr_probe_admissible`'s `FunctionCall` arm, which does not consult
/// `current_row_vars` at all for that check), so routing the `stateful` case through
/// it — rather than special-casing it here — is what makes `stateful &&
/// correlated` fall through to the SAME correct refusal `probe_admissible` already
/// gives a correlated stateful inner; only the `!correlated` shortcut needed its own
/// gate, because it is the one path that bypassed `probe_admissible` (hence
/// `expr_probe_admissible`'s stateful check) entirely.
///
/// `outer_schema` is threaded straight through to [`probe_admissible`] — the caller's
/// (`exists`'s own) `schema` parameter, never row-restricted — so the admission arms
/// can tell a genuinely fresh `BIND`/`VALUES` target or a disjoint nested `EXISTS`'s
/// free variables apart from an actual SEP-0007 rebinding collision with the row being
/// filtered, instead of conservatively refusing every one of them regardless of
/// whether the caller's schema could ever have produced the colliding name. Recomputed
/// on every call (this function already runs once per outer row, never cached across
/// rows — the tree walk it performs is `O(pattern size)`, unrelated to `outer_schema`'s
/// own O(1) column lookups), so no [`crate::eval::PreparedExists`] cache-key change is
/// needed: `analysis` stays schema-independent (built once per site,
/// `crate::eval::PreparedExists::build`), and only this per-call admission check reads
/// `outer_schema`.
fn exists_use_probe(
    correlated: bool,
    stateful: bool,
    every_schema: bool,
    normalized: &GraphPattern,
    analysis: &crate::governor::soundness::NodeAnalysisTable,
    outer_schema: &VarSchema,
    workspace: &crate::WorkspaceCapability,
) -> Result<bool, EvalError> {
    #[cfg(test)]
    if let Some(forced) = FORCE_EXISTS_STRATEGY.with(std::cell::Cell::get) {
        return Ok(forced == ForcedExistsStrategy::Probe);
    }
    if (!correlated && !stateful) || every_schema {
        return Ok(true);
    }
    crate::governor::soundness::probe_admissible_admitted(
        normalized,
        analysis,
        outer_schema,
        workspace,
    )
}

/// What holds for one prepared `EXISTS` body whatever outer row or schema reaches
/// it, so a resident evaluation can skip the per-row walks these facts decide.
///
/// * The body introduces no binding (no `BIND` or projection target, `UNFOLD`
///   target, `VALUES` column or `GROUP`): the row-collision walk then answers "no
///   collision" for every row, since every collision it reports names one of those.
/// * The memoized probe is admissible with every free variable of the body treated
///   as a current-row variable: probe admissibility only ever refuses because a
///   current-row variable is present, and the variables a real outer schema
///   supplies are a subset of those, so it is then admissible for every schema.
///
/// Learned on the site's second visit, so a site reached once allocates nothing
/// for them. Both are properties of the immutable body alone, which is why a
/// preparation shared across runs may keep them. The remaining flags (visited, known, and
/// the two that record a child) are route history, not properties of the body: they
/// too live as long as the preparation, and only the route a row takes depends on
/// them. Only a workspace without a storage budget sets any flag or acts on the two
/// facts: a bounded run keeps its original per-row walks and their exact admission,
/// and the child flag it loads is never set for it.
#[derive(Debug, Default)]
pub(crate) struct SiteFacts(std::sync::atomic::AtomicU8);

impl SiteFacts {
    const VISITED: u8 = 1;
    const KNOWN: u8 = 2;
    const NO_BINDING: u8 = 4;
    const PROBE_EVERY_SCHEMA: u8 = 8;
    /// The last row loop that asked for an answer in place got a child instead.
    const CHILD_LAST: u8 = 16;
    /// That child was a per-row definition (or a deferred one). A definition-memo hit can
    /// complete a later decision without a child, but a hit is followed by a miss on most
    /// data, and clearing the flag on a hit would decide the next fresh row twice. The
    /// site therefore keeps `CHILD_LAST` for the life of its preparation, and a
    /// preparation a plan shares keeps every flag across the runs of that plan: only the
    /// route a row takes depends on them, never an answer or a charge.
    const DEFINITION: u8 = 32;

    /// The facts for `normalized`, or `None` on its first visit.
    fn read(
        &self,
        normalized: &GraphPattern,
        analysis: &crate::governor::soundness::NodeAnalysisTable,
        free_vars: &VarSchema,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Option<u8>, EvalError> {
        use std::sync::atomic::Ordering::Relaxed;
        let state = self.0.load(Relaxed);
        if state & Self::KNOWN != 0 {
            return Ok(Some(state));
        }
        if state & Self::VISITED == 0 {
            self.0.fetch_or(Self::VISITED, Relaxed);
            return Ok(None);
        }
        let mut facts = Self::VISITED | Self::KNOWN;
        if !crate::governor::soundness::introduces_row_binding(normalized, workspace)? {
            facts |= Self::NO_BINDING;
        }
        if crate::governor::soundness::probe_admissible_admitted(
            normalized, analysis, free_vars, workspace,
        )? {
            facts |= Self::PROBE_EVERY_SCHEMA;
        }
        Ok(Some(self.0.fetch_or(facts, Relaxed) | facts))
    }

    fn visited(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed) & Self::VISITED != 0
    }

    fn child_last(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed) & Self::CHILD_LAST != 0
    }

    /// Record that a request for an answer in place got a child; `definition` says it
    /// was a definition child, which keeps the flag for the life of the preparation.
    fn set_child_last(&self, definition: bool) {
        let bits = Self::CHILD_LAST | if definition { Self::DEFINITION } else { 0 };
        self.0.fetch_or(bits, std::sync::atomic::Ordering::Relaxed);
    }

    /// A suspended decision completed without a child: a probe answered from its cache
    /// may be asked in place again. A definition site never is.
    fn clear_child_last(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let state = self.0.load(Relaxed);
        if state & Self::DEFINITION == 0 && state & Self::CHILD_LAST != 0 {
            self.0.fetch_and(!Self::CHILD_LAST, Relaxed);
        }
    }
}

/// # The one-definition theorem
///
/// Stated once, in full, in `crate::enf`'s module doc (cited from there by
/// [`crate::binop::eval_correlated`] and
/// [`crate::governor::soundness::probe_admissible`] too, so it is written exactly
/// ONCE): `exists(X, μ)` ⟺ `eval(D(G), Replace(PrjMap(X), μ))` is non-empty. This
/// function carries the engine's two IMPLEMENTATIONS of that one definition —
/// the **definition** itself (per-row substitution, below) and the **memoized
/// probe** (evaluate once, index, existence-probe per row) — and decides,
/// per site, which one to run:
///
/// 1. **Normalize.** [`EvalCtx::prepared_exists`] returns `pattern`'s
///    [`crate::eval::PreparedExists`] — computed once per site per evaluation
///    (`crate::enf`'s "Prepare-seam choice"): its Existential Normal Form, and the
///    fourth structural analysis (`crate::governor::soundness::analyze_pattern`)
///    over it. ENF law 4b may fold the whole `EXISTS` to constant `false` with no
///    further work.
/// 2. **Decide.** The normalized inner's own free-variable set says whether it is
///    correlated with the outer row at all (any free variable actually bound in
///    THIS row). If not, or if
///    [`crate::governor::soundness::probe_admissible`] proves the shared-column
///    probe equivalent to substitution for this shape, the memoized probe runs.
///    Otherwise the per-row definition runs.
/// 3. **Probe path**: unchanged from before this rewrite except that it now
///    evaluates the ENF-normalized inner (never a difference in ANSWER — the ENF
///    laws are emptiness-preserving — only, sometimes, in cost). Ledger
///    attribution is NOT scoped to the definition path only: the probe path's own
///    once-per-site evaluation pushes the SAME `PreparedExists::ledger_source`
///    map (below, in the probe arm itself) around its one call into
///    `eval_evaluated`, so the inner's own plan nodes attribute to themselves
///    rather than folding into the enclosing `FILTER`/`BIND` — a single push
///    charging a single evaluation, which is correct for a path that, by
///    construction, runs at most once per site regardless of how many outer
///    rows later probe the resulting index.
/// 4. **Definition path**: substitutes μ into the normalized inner (via
///    [`crate::binop::eval_correlated`]) wrapped in a first-witness `Slice{0,
///    Some(1)}` (`crate::enf`'s module doc — emptiness-preserving in reverse), with
///    a **μ-restriction memo**: `key = μ` restricted to the inner's own
///    correlated-variable set, `value =` the boolean answer, so `k` distinct
///    restrictions across `N` outer rows evaluate the inner exactly `k` times.
///    Complexity: `O(k)` inner evaluations plus `O(N)` O(1) memo probes, versus
///    `O(N)` inner evaluations with no memo — strictly better whenever any two
///    outer rows share a restriction, never worse. The memo is skipped entirely —
///    NEITHER read NOR write — whenever `normalized`'s own analysis reports a
///    stateful builtin reachable within it (`PreparedExists::Pattern`'s `stateful`
///    field, copied from `NodeAnalysis::has_stateful_builtin`): two outer rows
///    sharing a restriction key can still draw DIFFERENT stateful-builtin values (a
///    fresh `RAND()`/`UUID()`/`BNODE()` per evaluation — see
///    `crate::parallel::function_is_builtin_stateful`'s doc), so caching one row's
///    answer under a shared key and reusing it for the other would make the memo an
///    OBSERVABLE part of the answer instead of the inert optimization its own doc
///    promises; skipping it means the per-row definition genuinely runs once per
///    row for a stateful inner, exactly like substitution with no memo at all.
///
/// # Governed truncation
///
/// A trip observed while EITHER path is evaluating its inner — including one of
/// this function's own three evidence charges — is recorded on
/// [`EvalCtx::expression_barrier`] and answered `false`: never memoized (a
/// truncated bag cached under a site's key would poison every later probe at that
/// key, including one run under a larger budget in the same query — see
/// `crate::enf`'s module doc, "Governed truncation") and never trusted as the
/// EXISTS's real answer (the barrier makes the enclosing operator withhold its
/// whole output, so the boolean returned here is never observed by a caller).
///
/// # Inside a substituted copy
///
/// A nested `EXISTS` the substitution walk left as a placeholder is answered by
/// [`exists_deferred_decide`], which substitutes the body it stands for — once, for this row —
/// rather than by preparing the placeholder: see `crate::deferred_exists`.
pub(crate) fn exists<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    row: &[Option<SolutionTerm<D::Id>>],
    schema: &VarSchema,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<bool, EvalError> {
    if ctx.may_have_evidence() {
        exists_evidence(pattern, row, schema, ctx).map(|(found, _)| found)
    } else {
        exists_recorded(pattern, row, schema, ctx, None)
    }
}

/// Return the original witness record with the ordinary existential value.
/// Both values come from the same execution, including memoized probes.
pub(crate) fn exists_evidence<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    row: &[Option<SolutionTerm<D::Id>>],
    schema: &VarSchema,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<(bool, crate::evidence_exec::RowEvidence), EvalError> {
    let mut evidence = crate::evidence_exec::RowEvidence::default();
    let value = exists_recorded(pattern, row, schema, ctx, Some(&mut evidence))?;
    Ok((value, evidence))
}

fn exists_recorded<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    row: &[Option<SolutionTerm<D::Id>>],
    schema: &VarSchema,
    ctx: &mut EvalCtx<'_, D>,
    mut evidence: Option<&mut crate::evidence_exec::RowEvidence>,
) -> Result<bool, EvalError> {
    exists_recorded_decide(pattern, row, schema, ctx, evidence.as_deref_mut())?
        .run_recursive(row, schema, evidence, ctx)
}

pub(crate) fn exists_recorded_decide<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    row: &[Option<SolutionTerm<D::Id>>],
    schema: &VarSchema,
    ctx: &mut EvalCtx<'_, D>,
    evidence: Option<&mut crate::evidence_exec::RowEvidence>,
) -> Result<ExistsDecision<D::Id>, EvalError> {
    // Before the site is prepared: preparing it walks its whole inner pattern, and
    // evaluating it recurses into that pattern. See `crate::stack`.
    crate::stack::check("EXISTS")?;
    let address = std::ptr::from_ref(pattern) as usize;
    if let Some(slot) = ctx
        .deferred_exists
        .as_ref()
        .and_then(|placeholders| placeholders.get(&address))
        .and_then(crate::deferred_exists::Deferred::exists)
        .cloned()
    {
        return exists_deferred_decide(&slot, row, schema, ctx, evidence);
    }
    if crate::deferred_exists::is_placeholder(pattern) {
        return Err(crate::NativeDiagnostic::error(
            crate::NativeDiagnosticKind::Internal,
            "a nested EXISTS placeholder was evaluated outside the substituted copy that \
             left it",
            &ctx.growth,
        ));
    }
    let prepared = ctx.prepared_exists(pattern)?;
    let crate::eval::PreparedExists::Pattern {
        ledger_source,
        facts,
        ..
    } = prepared.as_ref()
    else {
        return Ok(ExistsDecision::Complete(false));
    };
    // A row loop that last met a child here asks again once this path completes.
    let hint = facts.child_last().then(|| prepared.clone());
    let decision = exists_prepared_decide(
        PreparedSite {
            key: address,
            plan_map: ledger_source.clone(),
            prepared,
            source_owner: None,
        },
        row,
        schema,
        ctx,
        evidence,
    )?;
    if let Some(prepared) = hint
        && matches!(decision, ExistsDecision::Complete(_))
        && let crate::eval::PreparedExists::Pattern { facts, .. } = prepared.as_ref()
    {
        facts.clear_child_last();
    }
    Ok(decision)
}

/// The answer of an `EXISTS` site for this row when its decision completes without a
/// graph child, for a row loop that can then resume its row in place instead of
/// suspending it. `None` leaves the request to the suspending caller, which decides
/// it again from the start: a decision that ends in a child has charged nothing and
/// published nothing, so deciding twice answers and charges as deciding once.
///
/// Only an ordinary resident evaluation asks: a bounded workspace or a query that
/// records evidence keeps the suspended route. A row loop asks only after it has
/// finished a row, so a loop over one row never pays for a request the suspended
/// route then repeats. A site whose last such request ended
/// in a child is not asked again until a suspended decision completes, and a site
/// whose child was a per-row definition is not asked again for the life of its
/// preparation (which a plan shares across runs), so a site that always needs a child
/// is decided once per row.
pub(crate) fn exists_answer_in_place<D: DatasetView + Sync>(
    pattern: &GraphPattern,
    row: &[Option<SolutionTerm<D::Id>>],
    schema: &VarSchema,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<bool>, EvalError> {
    crate::stack::check("EXISTS")?;
    // A body inside a substituted EXISTS is rebuilt for every outer row, so no site there
    // has a history to learn from: it keeps the suspending route.
    if ctx.in_substituted_exists
        || ctx.deferred_exists.is_some()
        || crate::deferred_exists::is_placeholder(pattern)
    {
        return Ok(None);
    }
    let prepared = ctx.prepared_exists(pattern)?;
    let crate::eval::PreparedExists::Pattern {
        ledger_source,
        facts,
        ..
    } = prepared.as_ref()
    else {
        return Ok(Some(false));
    };
    // A site never decided before takes the suspending route, which decides it once:
    // a body substituted afresh for every row is always such a site, and deciding it
    // here as well would double its work whenever the decision ends in a child.
    if !facts.visited() || facts.child_last() {
        return Ok(None);
    }
    let site = PreparedSite {
        key: std::ptr::from_ref(pattern) as usize,
        plan_map: ledger_source.clone(),
        prepared: prepared.clone(),
        source_owner: None,
    };
    match exists_prepared_decide(site, row, schema, ctx, None)? {
        ExistsDecision::Complete(answer) => Ok(Some(answer)),
        ExistsDecision::Child(child) => {
            facts.set_child_last(!matches!(child, ExistsChild::Probe { .. }));
            Ok(None)
        }
    }
}

/// One `EXISTS` site ready to answer: its preparation and what its evaluation needs to
/// know about where the preparation came from.
#[derive(Clone)]
pub(crate) struct PreparedSite {
    /// The address the site's definition-path memo is keyed by.
    key: usize,
    /// The site's preparation, which also keeps the sites of the `EXISTS` bodies nested in
    /// it.
    prepared: crate::workspace::SharedWorkspace<crate::eval::PreparedExists>,
    /// The preparation's nodes mapped one hop to the plan nodes the ledger indexes (the
    /// preparation's own `ledger_source` for a site of the plan).
    plan_map: crate::workspace::SharedWorkspace<SubstitutionSourceMap>,
    /// Layered deferral prepares an ad-hoc copied body. Its original site key
    /// points into this immutable owner, which must survive child suspension.
    source_owner: Option<PreparedPattern>,
}

/// The per-row definition work that must wait for one copied child result.
/// Its memo key owns the restricted row and its original admission, so a
/// suspended evaluator can retain this value without borrowing that row.
pub(crate) struct ExistsDefinitionResume<I: ViewTermId> {
    memo_key: Option<crate::eval::ExistsDefinitionMemoKey<I>>,
}

/// The one uncached probe's work after its graph child has returned. A suspended
/// caller retains this small key while the child runs; the same completion body
/// serves the immediate caller below.
pub(crate) struct ExistsProbeResume<I: ViewTermId> {
    key: (usize, (u8, Option<I>), u64),
    cache: bool,
}

/// One graph child the strategy decision actually needs. The site retains the
/// immutable ENF body and its source map while a caller suspends this row.
pub(crate) enum ExistsChild<I: ViewTermId> {
    Probe {
        site: PreparedSite,
        resume: ExistsProbeResume<I>,
    },
    Definition {
        site: PreparedSite,
        first_witness: bool,
        resume: ExistsDefinitionResume<I>,
    },
    Deferred {
        slot: crate::deferred_exists::DeferredExists,
        substitution: SubstitutionRow,
        probe: bool,
        first_witness: bool,
    },
}

/// A site whose answer is already known or whose one graph child must be
/// entered before the answer can be completed. Both the resident adapter and
/// a suspended FILTER row use this same strategy decision.
pub(crate) enum ExistsDecision<I: ViewTermId> {
    Complete(bool),
    Child(ExistsChild<I>),
}

impl<I: ViewTermId> ExistsDecision<I> {
    pub(crate) fn run_recursive<D: DatasetView<Id = I> + Sync>(
        self,
        row: &[Option<SolutionTerm<I>>],
        schema: &VarSchema,
        evidence: Option<&mut crate::evidence_exec::RowEvidence>,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<bool, EvalError> {
        match self {
            Self::Complete(answer) => Ok(answer),
            Self::Child(child) => child.run_recursive(row, schema, evidence, ctx),
        }
    }
}

// Pending children are already held by the admitted row owner at the caller.
#[expect(
    clippy::large_enum_variant,
    reason = "avoid a second allocation for an EXISTS child"
)]
pub(crate) enum ExistsEntered<I: ViewTermId> {
    Complete(bool),
    Child(ExistsPending<I>),
}

enum ExistsCompletion<I: ViewTermId> {
    Probe(ExistsProbeResume<I>),
    Definition(ExistsDefinitionResume<I>),
    DeferredProbe,
}

/// One admitted child interval. The graph owner remains live until the copied
/// substitution and correlated-map scopes have been restored in that order.
pub(crate) struct ExistsPending<I: ViewTermId> {
    owner: PreparedPattern,
    _site: Option<PreparedSite>,
    _deferred: Option<crate::deferred_exists::DeferredExists>,
    substitution: Option<crate::binop::SubstitutionFrames>,
    correlated: Option<crate::eval::ScopeRestore>,
    completion: Option<ExistsCompletion<I>>,
}

impl<I: ViewTermId> ExistsPending<I> {
    pub(crate) fn owner(&self) -> PreparedPattern {
        self.owner.clone()
    }

    pub(crate) fn pattern(&self) -> &GraphPattern {
        &self.owner
    }

    pub(crate) fn finish<D: DatasetView<Id = I> + Sync>(
        mut self,
        evaluated: Result<Evaluated<I>, EvalError>,
        row: &[Option<SolutionTerm<I>>],
        schema: &VarSchema,
        evidence: Option<&mut crate::evidence_exec::RowEvidence>,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<bool, EvalError> {
        self.abort(ctx);
        let evaluated = evaluated?;
        match self.completion.take().expect("one EXISTS child completion") {
            ExistsCompletion::Probe(resume) => resume.finish(evaluated, row, schema, evidence, ctx),
            ExistsCompletion::Definition(resume) => resume.finish(evaluated, evidence, ctx),
            ExistsCompletion::DeferredProbe => {
                finish_deferred_probe(evaluated, row, schema, evidence, ctx)
            }
        }
    }
}

impl<I: ViewTermId, D: DatasetView<Id = I> + Sync> ResidentAbort<D> for ExistsPending<I> {
    fn abort(&mut self, ctx: &mut EvalCtx<'_, D>) {
        if let Some(substitution) = &mut self.substitution {
            substitution.unwind(ctx);
        }
        self.substitution = None;
        if let Some(restore) = self.correlated.take() {
            restore.restore(ctx);
        }
    }
}

/// Only a witness over a pure positive relation can discard its internal
/// order. Filters may not invoke stateful code or enter another evaluation.
fn permits_bound_filter_witness<D: DatasetView + Sync>(
    normalized: &GraphPattern,
    ctx: &EvalCtx<'_, D>,
) -> Result<bool, EvalError> {
    if ctx.governor_state().is_some()
        || ctx.growth.is_bounded()
        || ctx.bgp_cursor_sources.is_some()
        || ctx.may_have_evidence()
        || crate::engine::Sequencing::for_view::<D>() != crate::engine::Sequencing::Free
        || !matches!(normalized, GraphPattern::Filter { .. })
    {
        return Ok(false);
    }
    let mut body = normalized;
    while let GraphPattern::Filter { expr, inner } = body {
        if !crate::parallel::is_operator_only_filter(expr) {
            return Ok(false);
        }
        body = inner;
    }
    crate::bgp::PositivePlan::pure_eligible_admitted(body, &ctx.growth)
}

impl<I: ViewTermId> ExistsChild<I> {
    /// Decide the one graph child and install its lexical interval before the
    /// graph worklist enters that child. The resident adapter below consumes
    /// this same entry and completion route.
    pub(crate) fn enter<D: DatasetView<Id = I> + Sync>(
        self,
        row: &[Option<SolutionTerm<I>>],
        schema: &VarSchema,
        evidence: Option<&mut crate::evidence_exec::RowEvidence>,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<ExistsEntered<I>, EvalError> {
        match self {
            Self::Probe { site, resume } => {
                let crate::eval::PreparedExists::Pattern { normalized, .. } =
                    site.prepared.as_ref()
                else {
                    return Err(EvalError::internal(
                        "a probe child lost its prepared pattern",
                    ));
                };
                let owner = normalized.clone();
                let ledger_scope = ctx.enter_correlated_map_scope(&site.plan_map)?;
                Ok(ExistsEntered::Child(ExistsPending {
                    owner,
                    _site: Some(site),
                    _deferred: None,
                    substitution: None,
                    correlated: ledger_scope.into_restore(),
                    completion: Some(ExistsCompletion::Probe(resume)),
                }))
            }
            Self::Definition {
                site,
                first_witness,
                resume,
            } => {
                let crate::eval::PreparedExists::Pattern {
                    normalized,
                    witness_wrapped,
                    witness_sites,
                    normalized_sites,
                    ..
                } = site.prepared.as_ref()
                else {
                    return Err(EvalError::internal(
                        "a definition child lost its prepared pattern",
                    ));
                };
                let (to_evaluate, sites) = if first_witness {
                    (witness_wrapped.as_ref(), witness_sites)
                } else {
                    (normalized.as_ref(), normalized_sites)
                };
                let mut ledger_scope = ctx.enter_correlated_map_scope(&site.plan_map)?;
                let source = crate::deferred_exists::CorrelatedSource {
                    sites: crate::deferred_exists::SiteSlot::Prepared(sites),
                    plan_map: Some(site.plan_map.as_ref()),
                };
                let barrier = crate::shapes::barrier::inner(
                    site.key,
                    normalized,
                    site.plan_map.as_ref(),
                    row,
                    schema,
                    &mut ledger_scope,
                )?;
                if let Some(inner) = barrier {
                    drop(ledger_scope);
                    return resume
                        .finish(inner, evidence, ctx)
                        .map(ExistsEntered::Complete);
                }
                crate::stack::check("correlated evaluation (LATERAL or EXISTS)")?;
                let substitution = outer_bindings_for_substitution(row, schema, &ledger_scope)?;
                crate::stack::check("correlated evaluation (LATERAL or EXISTS)")?;
                let prepared = crate::binop::prepare_substituted::<D, false, false>(
                    to_evaluate,
                    &substitution,
                    source,
                    &mut ledger_scope,
                )?;
                let filter_witness =
                    first_witness && permits_bound_filter_witness(normalized, &ledger_scope)?;
                let frames = crate::binop::SubstitutionFrames::enter(
                    prepared.body,
                    prepared.ledger_map,
                    prepared.placeholders,
                    filter_witness,
                    &mut ledger_scope,
                )?;
                let owner = frames.owner();
                Ok(ExistsEntered::Child(ExistsPending {
                    owner,
                    _site: Some(site),
                    _deferred: None,
                    substitution: Some(frames),
                    correlated: ledger_scope.into_restore(),
                    completion: Some(ExistsCompletion::Definition(resume)),
                }))
            }
            Self::Deferred {
                slot,
                substitution,
                probe,
                first_witness,
            } => {
                let site = &slot.site;
                let crate::eval::PreparedExists::Pattern {
                    normalized,
                    witness_wrapped,
                    witness_sites,
                    normalized_sites,
                    ..
                } = site.prepared.as_ref()
                else {
                    return Err(EvalError::internal(
                        "a deferred child lost its prepared pattern",
                    ));
                };
                let (to_evaluate, sites) = if first_witness {
                    (witness_wrapped.as_ref(), witness_sites)
                } else {
                    (normalized.as_ref(), normalized_sites)
                };
                let source = crate::deferred_exists::CorrelatedSource {
                    sites: crate::deferred_exists::SiteSlot::Prepared(sites),
                    plan_map: Some(site.plan_map.as_ref()),
                };
                let mut ledger_scope = ctx.enter_correlated_map_scope(&site.plan_map)?;
                crate::stack::check("correlated evaluation (LATERAL or EXISTS)")?;
                let prepared = crate::binop::prepare_substituted::<D, false, false>(
                    to_evaluate,
                    &substitution,
                    source,
                    &mut ledger_scope,
                )?;
                let filter_witness = !probe
                    && first_witness
                    && permits_bound_filter_witness(normalized, &ledger_scope)?;
                let frames = crate::binop::SubstitutionFrames::enter(
                    prepared.body,
                    prepared.ledger_map,
                    prepared.placeholders,
                    filter_witness,
                    &mut ledger_scope,
                )?;
                let owner = frames.owner();
                let completion = if probe {
                    ExistsCompletion::DeferredProbe
                } else {
                    ExistsCompletion::Definition(ExistsDefinitionResume { memo_key: None })
                };
                Ok(ExistsEntered::Child(ExistsPending {
                    owner,
                    _site: None,
                    _deferred: Some(slot),
                    substitution: Some(frames),
                    correlated: ledger_scope.into_restore(),
                    completion: Some(completion),
                }))
            }
        }
    }

    /// Resident callers retain the original RAII unwind behavior while sharing
    /// the child's entry and completion with the movable worklist.
    fn run_recursive<D: DatasetView<Id = I> + Sync>(
        self,
        row: &[Option<SolutionTerm<I>>],
        schema: &VarSchema,
        mut evidence: Option<&mut crate::evidence_exec::RowEvidence>,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<bool, EvalError> {
        match self.enter(row, schema, evidence.as_deref_mut(), ctx)? {
            ExistsEntered::Complete(answer) => Ok(answer),
            ExistsEntered::Child(child) => {
                let mut guard = ResidentPending {
                    child: Some(child),
                    ctx,
                };
                let evaluated = eval_evaluated(
                    guard
                        .child
                        .as_ref()
                        .expect("one entered EXISTS child")
                        .pattern(),
                    guard.ctx,
                );
                guard
                    .child
                    .take()
                    .expect("one entered EXISTS child")
                    .finish(evaluated, row, schema, evidence, guard.ctx)
            }
        }
    }
}

impl<I: ViewTermId> ExistsProbeResume<I> {
    fn finish<D: DatasetView<Id = I> + Sync>(
        self,
        evaluated: Evaluated<I>,
        row: &[Option<SolutionTerm<I>>],
        schema: &VarSchema,
        evidence: Option<&mut crate::evidence_exec::RowEvidence>,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<bool, EvalError> {
        if let Evaluated::Truncated(truncation) = &evaluated {
            ctx.record_barrier(truncation.tripped());
            return Ok(false);
        }
        if charge_exists_evidence(ctx, crate::governor::ChargePoint::ExistsProbeAnswered) {
            return Ok(false);
        }
        let inner = crate::workspace::SharedWorkspace::new_admitted(
            evaluated.into_complete(|_| ()).unwrap_or_else(|()| {
                unreachable!("a non-truncated result is complete by construction")
            }),
            &ctx.growth,
        )?;
        let shared = schema.shared_columns_admitted(&inner.schema, &ctx.growth)?;
        let (keyed, wild) = crate::binop::build_index(&inner, &shared, &ctx.growth)?;
        let entry = crate::workspace::SharedWorkspace::new_admitted(
            crate::eval::ExistsInner {
                inner,
                shared,
                keyed,
                wild,
            },
            &ctx.growth,
        )?;
        if self.cache {
            ctx.exists_inner_cache
                .insert_admitted(self.key, entry.clone(), &ctx.growth)?;
        }
        answer_probe_entry(row, &entry, evidence, ctx)
    }
}

fn answer_probe_entry<D: DatasetView + Sync>(
    row: &[Option<SolutionTerm<D::Id>>],
    entry: &crate::workspace::SharedWorkspace<crate::eval::ExistsInner<D::Id>>,
    evidence: Option<&mut crate::evidence_exec::RowEvidence>,
    ctx: &EvalCtx<'_, D>,
) -> Result<bool, EvalError> {
    if let Some(output) = evidence {
        let (found, record) = crate::binop::probe_evidence(row, entry, ctx)?;
        *output = record;
        return Ok(found);
    }
    crate::binop::probe_has_match(
        row,
        &entry.shared,
        &entry.keyed,
        &entry.wild,
        &entry.inner.rows,
        &ctx.growth,
    )
}

impl<I: ViewTermId> ExistsDefinitionResume<I> {
    #[expect(
        clippy::needless_pass_by_value,
        reason = "completion owns the child until evidence and memo publication finish"
    )]
    fn finish<D: DatasetView<Id = I> + Sync>(
        self,
        inner: Evaluated<I>,
        evidence: Option<&mut crate::evidence_exec::RowEvidence>,
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<bool, EvalError> {
        if let Evaluated::Truncated(truncation) = &inner {
            ctx.record_barrier(truncation.tripped());
            return Ok(false);
        }
        if charge_exists_evidence(ctx, crate::governor::ChargePoint::ExistsDefinitionAnswered) {
            return Ok(false);
        }
        let consumed = inner.rows().len();
        for _ in 0..consumed {
            if charge_exists_evidence(
                ctx,
                crate::governor::ChargePoint::ExistsInnerSolutionsConsumed,
            ) {
                return Ok(false);
            }
        }
        let answer = if evidence.is_some() {
            inner
                .rows()
                .rows
                .iter()
                .any(|row| !row.evidence().is_undecided())
        } else {
            !inner.rows().is_empty()
        };
        if evidence.is_some() {
            let record = ctx.existential_evidence(
                inner.rows().rows.iter().map(RetainedRow::evidence),
                inner.rows().rows.search_evidence(),
            )?;
            if !record.is_virtual()
                && let Some(key) = &self.memo_key
            {
                ctx.exists_evidence_memo.insert_admitted(
                    (key.0, key.1, key.2, key.3.clone_admitted(&ctx.growth)?),
                    record.clone(),
                    &ctx.growth,
                )?;
            }
            if let Some(output) = evidence {
                *output = record;
            }
        }
        if let Some(key) = self.memo_key {
            ctx.exists_definition_memo
                .insert_admitted(key, answer, &ctx.growth)?;
        }
        Ok(answer)
    }
}

/// Answer an `EXISTS` for the current row from its preparation: the strategy decision,
/// the memoized probe and the per-row definition, as [`exists`] documents them.
fn exists_prepared_decide<D: DatasetView + Sync>(
    site: PreparedSite,
    row: &[Option<SolutionTerm<D::Id>>],
    schema: &VarSchema,
    ctx: &mut EvalCtx<'_, D>,
    evidence: Option<&mut crate::evidence_exec::RowEvidence>,
) -> Result<ExistsDecision<D::Id>, EvalError> {
    #[cfg(test)]
    crate::eval::EXISTS_DECISION_COUNT.with(|count| count.set(count.get() + 1));
    let PreparedSite {
        key,
        prepared,
        plan_map: ledger_source,
        source_owner,
    } = site;
    let (normalized, analysis, free_vars, stateful, facts) = match prepared.as_ref() {
        // ENF law 4b: `Slice(_, Some(0))` on the spine makes the inner empty for
        // every μ — the whole EXISTS is constant `false`, no evaluation needed.
        crate::eval::PreparedExists::FoldedFalse => return Ok(ExistsDecision::Complete(false)),
        crate::eval::PreparedExists::Pattern {
            normalized,
            analysis,
            free_vars,
            stateful,
            facts,
            ..
        } => (normalized, analysis, free_vars, *stateful, facts),
    };
    // A bounded run keeps every per-row walk below with its original admission.
    let facts = if ctx.growth.is_bounded() {
        0
    } else {
        let learned = facts.read(normalized, analysis, free_vars, &ctx.growth)?;
        #[cfg(test)]
        crate::eval::SITE_FACTS_READ_COUNT
            .with(|count| count.set(count.get() + u64::from(learned.is_some())));
        learned.unwrap_or(0)
    };

    // SEP-0007 Part 3, enforced at evaluation admission: a `BIND`/`(expr AS ?v)` target or a
    // `VALUES` column inside this `EXISTS` body that collides with a variable
    // THIS row actually binds has no defined answer under either evaluation
    // strategy below — see `crate::governor::soundness::exists_row_collision`'s
    // doc. Checked against `normalized` (the SAME pattern either strategy
    // evaluates) and `outer_bound` (this row's own actual bindings, never
    // `probe_admissible`'s tree-level over-approximation), BEFORE the
    // probe-vs-definition decision, so a genuine collision hard-errors
    // regardless of which strategy would otherwise have run — the parser
    // catches this exact shape at parse time (`find_scope_conflict`); this is
    // the same check for algebra that reached this evaluator without going
    // through it.
    //
    // Skipped entirely while `ctx.in_substituted_exists` is set: `pattern`
    // (hence `normalized`) is then NOT the caller's own algebra but a per-row
    // heap temporary [`crate::binop::eval_correlated`] just built by
    // "Values-Insertion" substitution — its OWN injection mechanism plants a
    // synthetic `Values{outer_var: [[μ's value]]}` at exactly the leaf a
    // correlated variable occurs in, which is by construction never a
    // rebinding (it is a JOIN restricting to μ's own value, not a fresh
    // binding — the same distinction `probe_admissible`'s doc draws for its
    // own tree-level analysis, which never sees a substituted copy either;
    // it is always run against the caller's static, un-substituted algebra
    // and the caller's own `outer_schema`). This window's own inner (a nested `EXISTS`
    // reached while evaluating that substituted tree) was already checked
    // — soundly, against a real `outer_bound` — on its OWN un-substituted
    // entry to this function, before any substitution ran; skipping here
    // avoids re-flagging the substitution machinery's own synthetic `Values`
    // as if it were that same collision. Pinned by
    // `exists_definition_path_injects_a_doubly_nested_exists_without_a_false_collision`
    // in `crate::exists_admission_gate` (the W3C `exists04`/`exists05`
    // shape — nested `FILTER EXISTS`/`FILTER NOT EXISTS`, correlated only
    // through the DEFINITION path). The same holds for a nested site the substitution
    // deferred ([`exists_deferred_decide`]) and that reaches this function with nothing owed:
    // it is the body the eager copy would have been, reached inside the same window,
    // and skipped exactly as that copy was.
    if !ctx.in_substituted_exists && facts & SiteFacts::NO_BINDING == 0 {
        // The outer-bound variables (a concrete binding in the current row), built
        // only for this check: it is the one consumer that needs the set itself.
        let outer_bound = VarSchema::from_vars_admitted(
            schema
                .vars()
                .iter()
                .enumerate()
                .filter(|(i, _)| row[*i].is_some())
                .map(|(_, v)| v.clone()),
            &ctx.growth,
        )?;
        // A walk over the whole inner pattern, over a work list, so an `EXISTS` of any
        // depth is read to the end before "no collision" is answered.
        if let Some((var, intro)) = crate::governor::soundness::exists_row_collision_admitted(
            normalized,
            &outer_bound,
            &ctx.growth,
        )? {
            return Err(EvalError::ExistsScopeCollision {
                variable: ctx.growth.authored_text(var.as_str())?,
                intro: intro.as_str(),
            });
        }
    }

    // Correlated iff some free variable of the inner is bound in THIS row. Probed
    // directly through the schema's O(1) column index — `outer_bound.contains(v)` is
    // exactly "`v` has a column `i` and `row[i]` is bound" (`VarSchema` dedups, so the
    // column is unique) — instead of cloning every bound variable into a per-row set.
    let correlated = free_vars
        .vars()
        .iter()
        .any(|v| schema.index_of(v).is_some_and(|i| row[i].is_some()));

    // A positive body can be restricted by native identities without changing
    // any expression scope. Its full independent bag can contain a disconnected
    // product that no outer row ever needs. Keep the indexed singleton fast path
    // for one triple, where the once-built probe is already bounded by one index.
    let native_positive = evidence.is_none()
        && correlated
        && !stateful
        && !matches!(normalized.as_ref(), GraphPattern::Bgp { patterns } if patterns.len() <= 1)
        && crate::bgp::PositivePlan::seed_eligible_admitted(normalized, schema, &ctx.growth)?;
    #[cfg(test)]
    let native_positive =
        native_positive && FORCE_EXISTS_STRATEGY.with(std::cell::Cell::get).is_none();
    if native_positive
        && let Some(answer) =
            exists_positive_seeded(key, normalized, free_vars, &ledger_source, row, schema, ctx)?
    {
        return Ok(ExistsDecision::Complete(answer));
    }

    if exists_use_probe(
        correlated,
        stateful,
        facts & SiteFacts::PROBE_EVERY_SCHEMA != 0,
        normalized,
        analysis,
        schema,
        &ctx.growth,
    )? {
        // ---- Memoized probe path ----
        //
        // Evaluate the (ENF-normalized) inner — and build the probe index over it —
        // ONCE per site (keyed by normalized-inner address, graph, and outer schema),
        // then existence-probe each outer row against the reused index. `pattern`'s
        // (hence `normalized`'s) address is a sound cache key only for the static
        // query algebra: a doubly-nested EXISTS reached while
        // `ctx.in_substituted_exists` is already set means `pattern` is itself part
        // of an outer per-row substituted temporary, so skip both the cache get and
        // the insert and build the entry fresh, unshared.
        let cache_key = (
            std::ptr::from_ref::<GraphPattern>(normalized.as_ref()) as usize,
            ctx.graph_key(),
            crate::eval::schema_fingerprint(schema),
        );
        let cached = if ctx.options.exists_memo && !ctx.in_substituted_exists {
            ctx.exists_inner_cache.get(&cache_key).cloned()
        } else {
            None
        };
        match cached {
            Some(entry) => {
                answer_probe_entry(row, &entry, evidence, ctx).map(ExistsDecision::Complete)
            }
            None => {
                // The normalized child is entered under this site's ledger map,
                // once per site; its full outer schema is used for the index.
                Ok(ExistsDecision::Child(ExistsChild::Probe {
                    site: PreparedSite {
                        key,
                        plan_map: ledger_source,
                        prepared,
                        source_owner,
                    },
                    resume: ExistsProbeResume {
                        key: cache_key,
                        cache: ctx.options.exists_memo && !ctx.in_substituted_exists,
                    },
                }))
            }
        }
    } else {
        // ---- Per-row definition path, with the μ-restriction memo ----
        //
        // `use_memo` is `false` whenever `normalized` has a stateful builtin
        // reachable within it (directly or through a nested `EXISTS`): the memo
        // key is `μ` RESTRICTED to the inner's correlated variables, but a
        // stateful builtin's own answer is not a function of those variables
        // alone (`RAND()`/`UUID()`/`BNODE()` draw a fresh value per evaluation —
        // see `crate::parallel::function_is_builtin_stateful`'s doc), so two
        // outer rows sharing a restriction key can legitimately get DIFFERENT
        // answers. Caching (or reusing a cached) answer under that key would
        // make the memo an observable part of the result instead of the inert
        // optimization its own doc — and this function's, above — promise, so
        // both the read and the write below are skipped, and the per-row
        // definition genuinely runs once per row.
        let use_memo = ctx.options.exists_memo && !ctx.in_substituted_exists && !stateful;
        let memo_key = if use_memo {
            let restriction = definition_restriction_key(row, schema, free_vars, &ctx.growth)?;
            Some((
                key,
                ctx.graph_key(),
                crate::eval::schema_fingerprint(schema),
                restriction,
            ))
        } else {
            None
        };
        if let Some(key) = &memo_key
            && let Some(&answer) = ctx.exists_definition_memo.get(key)
        {
            if let Some(output) = evidence {
                *output = ctx
                    .exists_evidence_memo
                    .get(key)
                    .cloned()
                    .unwrap_or_default();
            }
            return Ok(ExistsDecision::Complete(answer));
        }

        // `witness_wrapped` is `normalized` wrapped in `Slice{0, Some(1)}` — the ENF
        // law 4a proof sketch read in reverse (`crate::enf`'s module doc): emptiness
        // is preserved, so the substituted evaluation may stop at the first witness.
        // Ordinary queries use this in production. Evidence queries retain all
        // witnesses: emptiness preservation does not preserve information joins.
        // [`suppress_first_witness_wrap_for_test`] compares ordinary consumption.
        let first_witness = evidence.is_none() && exists_apply_first_witness_wrap();
        // Push this site's ledger-source correspondence (`PreparedExists::Pattern::
        // ledger_source` — `crate::enf::ledger_source_map`) as the enclosing window
        // `eval_correlated` reads BEFORE pushing its own per-row map: that is what makes
        // `EvalCtx::resolve_ledger_ordinal`'s existing one-hop-per-window chase resolve
        // `to_evaluate`'s (and every node beneath it) charges to the ORIGINAL, ledger-indexed
        // `EXISTS` inner instead of collapsing them into the enclosing `FILTER`/`BIND` — the
        // same mechanism a `LATERAL` right operand already gets for free because its root IS
        // a plan address. Gated on a ledger actually being installed (nothing to resolve
        // against otherwise) and on the map being non-empty (`ledger_source_map` declines to
        // track a `Project`/`Union`-shaped site — see its doc — so there is nothing to push).
        // The layer belongs to this child interval. A suspended parent retains
        // the same restoration token and pops it after the child completes.
        Ok(ExistsDecision::Child(ExistsChild::Definition {
            site: PreparedSite {
                key,
                plan_map: ledger_source,
                prepared,
                source_owner,
            },
            first_witness,
            resume: ExistsDefinitionResume { memo_key },
        }))
    }
}

/// Native restriction of a pure EXISTS relation; `None` keeps the ordinary
/// definition/probe strategy for any expression or modifier boundary.
#[allow(
    clippy::too_many_arguments,
    reason = "the EXISTS site and its row scope are independent borrowed inputs"
)]
fn exists_positive_seeded<D: DatasetView + Sync>(
    site: usize,
    normalized: &GraphPattern,
    free_vars: &VarSchema,
    ledger_source: &crate::workspace::SharedWorkspace<SubstitutionSourceMap>,
    row: &[Option<SolutionTerm<D::Id>>],
    schema: &VarSchema,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<bool>, EvalError> {
    let memo_key = if ctx.options.exists_memo && !ctx.in_substituted_exists {
        Some((
            site,
            ctx.graph_key(),
            crate::eval::schema_fingerprint(schema),
            definition_restriction_key(row, schema, free_vars, &ctx.growth)?,
        ))
    } else {
        None
    };
    if let Some(key) = &memo_key
        && let Some(&answer) = ctx.exists_definition_memo.get(key)
    {
        return Ok(Some(answer));
    }
    let mut seed_schema = crate::solution::SchemaBuilder::new(&ctx.growth);
    let mut seed_columns = crate::AdmittedVec::new(&ctx.growth);
    for (column, variable) in schema.vars().iter().enumerate() {
        if free_vars.contains(variable) {
            seed_schema.push(variable.clone())?;
            seed_columns.push(column)?;
        }
    }
    let seed_schema = seed_schema.finish()?;
    let mut seed_rows = RowsBuilder::new(&ctx.growth);
    seed_rows.push_cells(
        seed_schema.len(),
        seed_columns.iter().map(|column| row[*column]),
    )?;
    let input = SolutionSeq {
        schema: seed_schema.shared_admitted(&ctx.growth)?,
        rows: seed_rows.finish()?,
    };
    let seed = crate::bgp::SeedEstimate::from_rows_admitted(&input, &ctx.growth)?;
    let Some(plan) = crate::bgp::PositivePlan::build_seeded_admitted(
        ctx.estimates(),
        ctx.dataset,
        &ctx.active_dataset,
        ctx.active_graph,
        normalized,
        &seed,
        ctx.bgp_order_cache,
        &ctx.workspace,
    )?
    else {
        return Ok(None);
    };
    let next_pushdown = crate::workspace::SharedWorkspace::new_admitted(
        crate::governor::soundness::plan_cap_pushdown_admitted(normalized, Some(1), &ctx.growth)?,
        &ctx.growth,
    )?;
    let track_ledger = ctx.ledger.is_some() && !ledger_source.is_empty();
    if track_ledger {
        ctx.correlated_node_maps
            .push(ledger_source.clone(), &ctx.growth)?;
    }
    // Emptiness is settled by one witness. Price and execute the restriction
    // against the original immutable body, preserving its source attribution.
    let previous_pushdown = ctx.cap_pushdown.replace(next_pushdown);
    let previous_cursor = ctx.cap_at;
    let evaluated = crate::eval::eval_positive_evaluated(
        normalized,
        Some(crate::eval::PositiveInput::owned(input)),
        &plan,
        ctx,
    );
    ctx.cap_pushdown = previous_pushdown;
    ctx.cap_at = previous_cursor;
    if track_ledger {
        ctx.correlated_node_maps.pop();
    }
    let evaluated = evaluated?;
    if let Evaluated::Truncated(truncation) = &evaluated {
        ctx.record_barrier(truncation.tripped());
        return Ok(Some(false));
    }
    if charge_exists_evidence(ctx, crate::governor::ChargePoint::ExistsDefinitionAnswered) {
        return Ok(Some(false));
    }
    for _ in &evaluated.rows().rows {
        if charge_exists_evidence(
            ctx,
            crate::governor::ChargePoint::ExistsInnerSolutionsConsumed,
        ) {
            return Ok(Some(false));
        }
    }
    let answer = !evaluated.rows().is_empty();
    if let Some(key) = memo_key {
        ctx.exists_definition_memo
            .insert_admitted(key, answer, &ctx.growth)?;
    }
    Ok(Some(answer))
}

/// Finish the test-only forced probe without changing its original admission
/// sequence or constructing the site-cache owner used by the normal probe.
fn finish_deferred_probe<D: DatasetView + Sync>(
    evaluated: Evaluated<D::Id>,
    row: &[Option<SolutionTerm<D::Id>>],
    schema: &VarSchema,
    evidence: Option<&mut crate::evidence_exec::RowEvidence>,
    ctx: &EvalCtx<'_, D>,
) -> Result<bool, EvalError> {
    if let Evaluated::Truncated(truncation) = &evaluated {
        ctx.record_barrier(truncation.tripped());
        return Ok(false);
    }
    if charge_exists_evidence(ctx, crate::governor::ChargePoint::ExistsProbeAnswered) {
        return Ok(false);
    }
    let inner = evaluated
        .into_complete(|_| ())
        .unwrap_or_else(|()| unreachable!("a non-truncated result is complete by construction"));
    let shared = schema.shared_columns_admitted(&inner.schema, &ctx.growth)?;
    let (keyed, wild) = crate::binop::build_index(&inner, &shared, &ctx.growth)?;
    if evidence.is_some() {
        let entry = crate::eval::ExistsInner {
            inner: crate::workspace::SharedWorkspace::new_admitted(inner, &ctx.growth)?,
            shared,
            keyed,
            wild,
        };
        let (found, record) = crate::binop::probe_evidence(row, &entry, ctx)?;
        if let Some(output) = evidence {
            *output = record;
        }
        return Ok(found);
    }
    crate::binop::probe_has_match(row, &shared, &keyed, &wild, &inner.rows, &ctx.growth)
}

/// Decide a nested `EXISTS` left as a placeholder. Empty layers use the site's
/// original preparation; merged layers suspend one substituted child; disagreeing
/// layers prepare the same sequential copy as the eager evaluation.
fn exists_deferred_decide<D: DatasetView + Sync>(
    slot: &crate::deferred_exists::DeferredExists,
    row: &[Option<SolutionTerm<D::Id>>],
    schema: &VarSchema,
    ctx: &mut EvalCtx<'_, D>,
    evidence: Option<&mut crate::evidence_exec::RowEvidence>,
) -> Result<ExistsDecision<D::Id>, EvalError> {
    let site = &slot.site;
    let crate::eval::PreparedExists::Pattern { normalized, .. } = site.prepared.as_ref() else {
        return Ok(ExistsDecision::Complete(false));
    };
    let env = match slot.env.state() {
        crate::deferred_exists::EnvState::Empty => {
            return exists_prepared_decide(
                PreparedSite {
                    key: std::ptr::from_ref(normalized.as_ref()) as usize,
                    prepared: site.prepared.clone(),
                    plan_map: site.plan_map.clone(),
                    source_owner: None,
                },
                row,
                schema,
                ctx,
                evidence,
            );
        }
        crate::deferred_exists::EnvState::Layered => {
            return exists_layered_decide(slot, row, schema, ctx, evidence);
        }
        crate::deferred_exists::EnvState::Merged(env) => env,
    };
    #[cfg(test)]
    if FORCE_EXISTS_STRATEGY.with(std::cell::Cell::get) == Some(ForcedExistsStrategy::Probe) {
        // The probe the eager copy would have run: the body with the carried substitution
        // only, evaluated unconstrained, then probed with the row.
        return Ok(ExistsDecision::Child(ExistsChild::Deferred {
            slot: slot.clone(),
            substitution: env.clone(),
            probe: true,
            first_witness: false,
        }));
    }

    // The per-row definition over the carried substitution and this row, as one row.
    let current = outer_bindings_for_substitution(row, schema, ctx)?;
    let Some(substitution) =
        crate::deferred_exists::with_row(env, &current, &site.vars, &ctx.growth)?
    else {
        // This row disagrees with a carried layer: the layers are applied one at a time.
        return exists_layered_decide(slot, row, schema, ctx, evidence);
    };
    Ok(ExistsDecision::Child(ExistsChild::Deferred {
        slot: slot.clone(),
        substitution,
        probe: false,
        first_witness: evidence.is_none() && exists_apply_first_witness_wrap(),
    }))
}

/// [`exists_deferred_decide`] for layers that disagree: substitute them into the body one at a
/// time, in full, and answer the copy as [`exists`] answers any `EXISTS` reached inside a
/// substituted window.
fn exists_layered_decide<D: DatasetView + Sync>(
    slot: &crate::deferred_exists::DeferredExists,
    row: &[Option<SolutionTerm<D::Id>>],
    schema: &VarSchema,
    ctx: &mut EvalCtx<'_, D>,
    evidence: Option<&mut crate::evidence_exec::RowEvidence>,
) -> Result<ExistsDecision<D::Id>, EvalError> {
    let crate::eval::PreparedExists::Pattern { normalized, .. } = slot.site.prepared.as_ref()
    else {
        return Ok(ExistsDecision::Complete(false));
    };
    let mut copy: Option<CorrelatedPattern> = None;
    for layer in slot.env.layers(&ctx.growth)? {
        let from: &GraphPattern = copy.as_deref().unwrap_or(normalized);
        copy = Some(substitute_pattern_admitted(from, layer, &ctx.growth)?);
    }
    let source_owner = copy
        .map(|body| PreparedPattern::new(body, &ctx.growth))
        .transpose()?;
    let body: &GraphPattern = source_owner.as_deref().unwrap_or(normalized);
    let prepared = crate::workspace::SharedWorkspace::new_admitted(
        crate::eval::PreparedExists::build_with_evidence_admitted(
            body,
            ctx.may_have_evidence(),
            &ctx.growth,
        )?,
        &ctx.growth,
    )?;
    let crate::eval::PreparedExists::Pattern { ledger_source, .. } = prepared.as_ref() else {
        return Ok(ExistsDecision::Complete(false));
    };
    exists_prepared_decide(
        PreparedSite {
            key: std::ptr::from_ref(body) as usize,
            plan_map: ledger_source.clone(),
            prepared,
            source_owner,
        },
        row,
        schema,
        ctx,
        evidence,
    )
}

/// Charge one occurrence of `point` for the [`exists`] decision site. A trip is
/// recorded on the expression barrier (never propagated as a hard [`EvalError`] —
/// see [`exists`]'s doc, "Governed truncation") and reported to the caller as
/// `true` so it can withhold the boolean it would otherwise compute; an untripped
/// charge reports `false` and the caller proceeds.
fn charge_exists_evidence<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    point: crate::governor::ChargePoint,
) -> bool {
    if let Err(tripped) = ctx.charge(point) {
        ctx.record_barrier(tripped);
        true
    } else {
        false
    }
}

/// The [`crate::eval::EvalCtx::exists_definition_memo`] key's row-restriction
/// component: the outer row's cells at exactly the columns `free_vars` names,
/// in schema-column order, preserving `None`/unbound. Two outer rows produce the
/// SAME restriction iff substituting either into the (ENF-normalized) inner would
/// bind that inner's own correlated variables identically — which is exactly the
/// condition under which the two rows' `EXISTS` answers must agree, so sharing
/// one evaluation between them is sound.
///
/// `SolutionTerm` is `Copy` (a small dataset id or a scratch index — see
/// [`SolutionTerm`]'s own doc), so this is `O(shared columns)` `Copy`s, never a
/// per-row `String`/text allocation (AGENTS.md's hot-path rule).
fn definition_restriction_key<I: ViewTermId>(
    row: &[Option<SolutionTerm<I>>],
    schema: &VarSchema,
    free_vars: &VarSchema,
    workspace: &crate::WorkspaceCapability,
) -> Result<RetainedRow<I>, EvalError> {
    let width = schema
        .vars()
        .iter()
        .filter(|v| free_vars.contains(v))
        .count();
    RetainedRow::from_cells(
        width,
        schema
            .vars()
            .iter()
            .enumerate()
            .filter(|(_, v)| free_vars.contains(v))
            .map(|(index, _)| row[index]),
        workspace,
    )
}

/// The original lexical account used by correlated AST construction.
pub(crate) type CorrelatedMemory<'a> =
    purrdf_lex::allocation::Memory<'a, crate::workspace::LexicalFrame>;

pub(crate) fn correlated_storage_error(
    memory: &mut CorrelatedMemory<'_>,
    error: purrdf_lex::allocation::StorageError,
) -> EvalError {
    memory
        .admission_mut()
        .storage_error(error, "correlated native algebra")
}

pub(crate) fn correlated_box<T>(
    value: T,
    memory: &mut CorrelatedMemory<'_>,
) -> Result<Box<T>, EvalError> {
    memory
        .add_bytes(std::alloc::Layout::new::<T>().size())
        .map_err(|error| correlated_storage_error(memory, error))?;
    purrdf_lex::allocation::try_boxed(value).map_err(|_| EvalError::AllocationFailed {
        construct: "correlated native child",
    })
}

/// A copied tree and its ORIGINAL native allocation owner, in destruction order.
/// The root box is permanent before source addresses or analyses are recorded.
pub(crate) struct CorrelatedPattern {
    body: Box<GraphPattern>,
    frame: crate::workspace::LexicalFrame,
}

impl std::ops::Deref for CorrelatedPattern {
    type Target = GraphPattern;
    fn deref(&self) -> &GraphPattern {
        &self.body
    }
}
impl AsRef<GraphPattern> for CorrelatedPattern {
    fn as_ref(&self) -> &GraphPattern {
        &self.body
    }
}

impl CorrelatedPattern {
    pub(crate) fn build(
        workspace: &crate::WorkspaceCapability,
        build: impl FnOnce(&mut CorrelatedMemory<'_>) -> Result<Box<GraphPattern>, EvalError>,
    ) -> Result<Self, EvalError> {
        let mut frame = crate::workspace::LexicalFrame::new(workspace);
        let body = build(&mut purrdf_lex::allocation::Memory::new(&mut frame))?;
        Ok(Self { body, frame })
    }

    pub(crate) fn copy(
        pattern: &GraphPattern,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        Self::build(workspace, |memory| {
            let copy = pattern
                .clone_with_memory(memory)
                .map_err(|error| correlated_storage_error(memory, error))?;
            correlated_box(copy, memory)
        })
    }

    /// Move the existing root beneath one admitted wrapper; no deep copy occurs.
    pub(crate) fn first(self) -> Result<Self, EvalError> {
        let Self { body, mut frame } = self;
        // On any failure the body is destroyed before its original frame.
        let result = {
            let live = frame.admitted_bytes();
            let mut memory = purrdf_lex::allocation::Memory::resume(&mut frame, live);
            correlated_box(
                GraphPattern::Slice {
                    inner: body.into(),
                    start: 0,
                    length: Some(1),
                },
                &mut memory,
            )
        };
        result.map(|body| Self { body, frame })
    }

    /// Resident-only compatibility door. A bounded lease can never be detached.
    #[cfg(test)]
    fn into_resident(self) -> Box<GraphPattern> {
        assert!(!self.frame.workspace().is_bounded());
        self.body
    }
}

/// The immutable per-row arrays and the original child-box grant.
/// Lexical leaves have their own intrinsic SharedText ownership.
pub(crate) struct SubstitutionPayload {
    pub(crate) expr: Vec<(Variable, Expression)>,
    pub(crate) term: Vec<(Variable, purrdf_sparql_algebra::GroundTerm)>,
    _frame: Option<crate::workspace::LexicalFrame>,
}

/// The per-row μ used by pattern substitution — SEP-0007's `Replace` mechanism,
/// PurRDF's evaluation-side construction of it (see [`substitute_pattern`]).
///
/// The outer solution's bound variables are carried in the two forms
/// substitution needs, built together (once per outer row) by
/// [`outer_bindings_for_substitution`]:
///
/// * `expr` — IRI/literal-representable bindings for **expression positions**
///   (`substitute_expr`, unchanged since before this construct): `Expression`
///   has no constant spelling for a blank node or a quoted triple, so those two
///   term kinds are absent here. SPARQL §18.6's EXISTS substitution rewrites a
///   FILTER/BIND's syntax, and neither term kind has one.
/// * `term` — EVERY bound variable, IRI/literal/blank-node/quoted-triple alike,
///   as a [`purrdf_sparql_algebra::GroundTerm`]: the row Values Insertion joins
///   onto a `Bgp`/`Path` leaf (see [`substitute_pattern`]'s doc), total over
///   every term kind a syntactic term-rewrite could never place.
///
/// # Allocation shape (AGENTS.md's per-term-`String` hot-path rule)
///
/// Values Insertion means `term`/`expr` fan out to MANY sites per outer row:
/// once per `Bgp`/`Path` leaf ([`join_leaf_with_values`]), once per
/// expression-bearing node that needs a term-only var
/// ([`wrap_with_expr_term_only_values`]), and the whole row is cloned again at
/// every `Project` boundary ([`narrow_to`](Self::narrow_to)). Naively that is
/// O(leaves + wrappers + `Project` boundaries) DEEP clones of every bound
/// var's text per row on top of the O(bound vars) text this struct's own
/// construction already pays once
/// ([`outer_bindings_for_substitution`]/[`ground_term_from_term_value`]).
///
/// [`Variable`], [`purrdf_sparql_algebra::NamedNode`], and
/// [`purrdf_sparql_algebra::Literal`] store their text behind `Arc<str>` (see
/// those types' docs), so every one of those fan-out `.clone()` calls —
/// `Variable`, `GroundTerm::NamedNode`/`Literal`/`BlankNode`, `Expression::
/// NamedNode`/`Literal` alike — is a refcount bump, not a text
/// allocation/copy. The allocation count per row is therefore O(bound vars)
/// TEXT allocations, paid exactly once by construction; every fan-out site
/// after that is O(1) refcount traffic. The one residual exception is
/// `GroundTerm::Triple`: its `Box<GroundTriple>` is a unique owner (quoted
/// triples are rare in `VALUES` cells and not text-length-dependent), so a
/// leaf/wrapper clone of a bound quoted-triple term pays one small,
/// fixed-size `Box` allocation — not a `String`, and not one that grows with
/// leaf/wrapper count times term length.
#[derive(Clone, Default)]
pub(crate) struct SubstitutionRow {
    contents: Option<crate::workspace::SharedWorkspace<SubstitutionPayload>>,
}
impl std::ops::Deref for SubstitutionRow {
    type Target = SubstitutionPayload;
    fn deref(&self) -> &SubstitutionPayload {
        static EMPTY: SubstitutionPayload = SubstitutionPayload {
            expr: Vec::new(),
            term: Vec::new(),
            _frame: None,
        };
        self.contents.as_deref().unwrap_or(&EMPTY)
    }
}

impl SubstitutionRow {
    pub(crate) fn build(
        workspace: &crate::WorkspaceCapability,
        fill: impl FnOnce(
            &mut Vec<(Variable, Expression)>,
            &mut Vec<(Variable, purrdf_sparql_algebra::GroundTerm)>,
            &mut CorrelatedMemory<'_>,
        ) -> Result<(), EvalError>,
    ) -> Result<Self, EvalError> {
        let mut frame = crate::workspace::LexicalFrame::new(workspace);
        let mut expr = Vec::new();
        let mut term = Vec::new();
        fill(
            &mut expr,
            &mut term,
            &mut purrdf_lex::allocation::Memory::new(&mut frame),
        )?;
        let payload = SubstitutionPayload {
            expr,
            term,
            _frame: Some(frame),
        };
        if payload.expr.is_empty() && payload.term.is_empty() {
            return Ok(Self::default());
        }
        Ok(Self {
            contents: Some(crate::workspace::SharedWorkspace::new_admitted(
                payload, workspace,
            )?),
        })
    }

    #[cfg(test)]
    fn resident(
        expr: Vec<(Variable, Expression)>,
        term: Vec<(Variable, purrdf_sparql_algebra::GroundTerm)>,
    ) -> Self {
        Self {
            contents: Some(
                crate::workspace::SharedWorkspace::new_admitted(
                    SubstitutionPayload {
                        expr,
                        term,
                        _frame: None,
                    },
                    &crate::WorkspaceCapability::resident(),
                )
                .expect("resident substitution row control allocation failed"),
            ),
        }
    }

    pub(crate) fn filtered(
        &self,
        workspace: &crate::WorkspaceCapability,
        keep: impl Fn(&Variable) -> bool,
    ) -> Result<Self, EvalError> {
        Self::build(workspace, |expr, term, memory| {
            for (variable, value) in self.expr.iter().filter(|(v, _)| keep(v)) {
                let copy = value
                    .clone_with_memory(memory)
                    .map_err(|e| correlated_storage_error(memory, e))?;
                memory
                    .push(expr, (variable.clone(), copy))
                    .map_err(|e| correlated_storage_error(memory, e))?;
            }
            for (variable, value) in self.term.iter().filter(|(v, _)| keep(v)) {
                let copy = value
                    .clone_with_memory(memory)
                    .map_err(|e| correlated_storage_error(memory, e))?;
                memory
                    .push(term, (variable.clone(), copy))
                    .map_err(|e| correlated_storage_error(memory, e))?;
            }
            Ok(())
        })
    }

    fn narrow_to(
        &self,
        variables: purrdf_sparql_algebra::ProjectionNames<'_>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        self.filtered(workspace, |v| variables.contains(v))
    }

    pub(crate) fn application_inputs(
        &self,
        inputs: &[(Variable, Variable)],
        marker: Option<(&Variable, bool)>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        Self::build(workspace, |expr, term, memory| {
            for (input, source) in inputs {
                if let Some((_, value)) = self.expr.iter().find(|(v, _)| v == source) {
                    let copy = value
                        .clone_with_memory(memory)
                        .map_err(|e| correlated_storage_error(memory, e))?;
                    memory
                        .push(expr, (input.clone(), copy))
                        .map_err(|e| correlated_storage_error(memory, e))?;
                }
                if let Some((_, value)) = self.term.iter().find(|(v, _)| v == source) {
                    let copy = value
                        .clone_with_memory(memory)
                        .map_err(|e| correlated_storage_error(memory, e))?;
                    memory
                        .push(term, (input.clone(), copy))
                        .map_err(|e| correlated_storage_error(memory, e))?;
                }
            }
            if let Some((variable, value)) = marker {
                let literal = correlated_boolean(value, workspace)?;
                memory
                    .push(
                        expr,
                        (variable.clone(), Expression::Literal(literal.clone())),
                    )
                    .map_err(|e| correlated_storage_error(memory, e))?;
                memory
                    .push(
                        term,
                        (
                            variable.clone(),
                            purrdf_sparql_algebra::GroundTerm::Literal(literal),
                        ),
                    )
                    .map_err(|e| correlated_storage_error(memory, e))?;
            }
            Ok(())
        })
    }
}

pub(crate) fn correlated_boolean(
    value: bool,
    workspace: &crate::WorkspaceCapability,
) -> Result<purrdf_sparql_algebra::Literal, EvalError> {
    let lexical = workspace.authored_text(if value { "true" } else { "false" })?;
    let datatype =
        purrdf_sparql_algebra::NamedNode::from_admitted(workspace.authored_text(XSD_BOOLEAN)?);
    Ok(purrdf_sparql_algebra::Literal::from_admitted(
        lexical, datatype, None, None,
    ))
}

/// Substitute outer-bound variables into a graph pattern for a correlated
/// per-row evaluation (a `LATERAL` right operand or an expression-correlated
/// `EXISTS` inner — see [`crate::binop::eval_correlated`], this walk's sole
/// caller).
///
/// # Values Insertion (SEP-0007's `Replace` mechanism)
///
/// A `Bgp` or `Path` leaf whose variables intersect `row.term` is wrapped as
/// `Join(leaf, Values { vars ∩ leaf-vars, [row] })` instead of being
/// term-rewritten. This is uniform over every term kind a `GroundTerm` can
/// carry — IRI, literal, blank node, quoted triple — because the row reaches
/// the dataset through the SAME evaluation path real `VALUES` data uses
/// (`crate::modifier::eval_values` → interning), not through a syntactic
/// rewrite that can only synthesize the term kinds a `TriplePattern` constant
/// slot admits *textually* reachable from an `Expression`. It also fixes the
/// MINUS disjoint-domain flip: because the leaf keeps its variable (only
/// gaining a joined `VALUES` row below it), `MINUS`'s both sides keep the
/// SAME schema column for that variable, so §18.5's domain-disjointness test
/// reads the truth instead of being fooled by a rewrite that erased the
/// column into a baked-in constant.
///
/// `Service` names keep their pre-existing treatment: a variable endpoint resolves
/// directly to the IRI binding when one is known — the sole reason `LATERAL` ever
/// needs per-row re-evaluation at all, since a joined `VALUES` row cannot supply
/// the constant a federated call must be dispatched with.
///
/// `Graph` IS a Values-Insertion site (unlike a stale earlier version of this doc
/// claimed): a bound `?g` resolves directly to a `NamedNode` when the binding is
/// one (the O(1) indexed-selection path `eval_graph` already has), and — whether
/// or not it resolved — the `Graph` node is ALSO wrapped in `Join(.., Values{?g})`
/// exactly like a `Bgp`/`Path` leaf, both to restrict a non-IRI (e.g. blank-node)
/// binding's still-enumerating evaluation to μ's own term and to keep `?g` a
/// column of the node's own result (`eval_graph`'s `NamedNodePattern::NamedNode`
/// arm does not add it — only `eval_graph_var` does — so a bare name-resolution
/// with no retaining join would silently drop `?g` from the schema). See the
/// `Graph` arm of `substitute_pattern_impl` for the full case analysis and why an
/// unconstrained enumeration relying solely on the CALLER's post-hoc compatibility
/// check (`crate::binop::eval_lateral`'s merge) was unsound: that check restricts
/// rows only where μ's own column happens to already share the same schema
/// position, which a `LIMIT`/`DISTINCT`-bearing inner (or any other construct whose
/// answer depends on which specific row drove its evaluation) defeats by picking
/// its answer BEFORE the restriction is ever applied — see
/// [`crate::governor::soundness::probe_admissible`]'s doc for the general hazard
/// and the per-construct classification that now replaces this case-by-case note.
///
/// # The theorem
///
/// This walk and the parser's `LATERAL` scope-conflict check
/// (`purrdf_sparql_algebra::parser`) satisfy one theorem together: the parser
/// rejects exactly those programs in which injecting bindings across the
/// RHS's top scope level would be observable as a rebinding; this walk's
/// injection never crosses a `Project` boundary the projection does not
/// carry (`SubstitutionRow::narrow_to`, applied when descending through
/// `GraphPattern::Project`). Together: a parsed `LATERAL` evaluates per
/// SEP-0006's `Lateral(Ω,P) = ⋃ eval(inject(P, μ))` with `inject` this walk.
///
/// # Expression positions
///
/// `substitute_expr` still rewrites `Expression::Variable`/`Bound` occurrences
/// directly (SPARQL §18.6) for the IRI/literal fast path, including through a
/// nested `EXISTS`. An outer binding with no `Expression` constant form — a
/// blank node or a quoted triple — that occurs ONLY in an expression position
/// (no leaf occurrence Values Insertion above already covers) is instead
/// carried by Values Insertion applied to the expression's own owning pattern
/// node: `Filter`/`Extend`/`LeftJoin`/`OrderBy`/`Group`'s arms below join the
/// pattern the expression evaluates against with a one-row `VALUES` table
/// carrying exactly that variable (`wrap_with_expr_term_only_values`), so the
/// expression sees it bound like any other row cell rather than needing a
/// syntactic rewrite that term kind has no syntax for.
///
/// # Property-function arguments
///
/// Written INTO the call rather than joined beside it — the fusion contract a
/// joined `VALUES` row cannot satisfy: an IRI or a literal as the constant it is,
/// a blank node or a quoted triple through a one-row `VALUES` driving the call
/// (see [`bind_row_into_call`]), so every term kind reaches the relation bound.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "the substituted tree is assembled into `Box<GraphPattern>` child fields, and the \
              lint's size threshold is target-dependent: `GraphPattern` falls under it only on \
              32-bit targets such as wasm32, where the same box is still the field's type"
)]
///
/// # Errors
///
/// Returns the original typed native storage or evaluation failure. The iterative
/// rewrite destroys a refused partial body before releasing its original grant.
#[cfg(test)]
pub(crate) fn substitute_pattern(
    pattern: &GraphPattern,
    row: &SubstitutionRow,
) -> Result<Box<GraphPattern>, EvalError> {
    substitute_pattern_admitted(pattern, row, &crate::WorkspaceCapability::resident())
        .map(CorrelatedPattern::into_resident)
}

/// How the substitution walk treats a nested `EXISTS` body — see
/// `crate::deferred_exists` for why it is not copied.
///
/// A deferring walk leaves each body it meets outside a `SERVICE` body as a
/// [`crate::deferred_exists::placeholder_with_memory], recorded here with the body's site and the
/// substitution it is owed; an eager walk (and every walk below a `SERVICE`, whose body is
/// forwarded as text) substitutes the body in full, as SPARQL's `substitute` reads.
pub(crate) struct Deferral<'a> {
    /// The placeholders of the copy this walk may be copying (a `LATERAL` inside a
    /// substituted window), so one is recognised and owed this row too.
    enclosing: Option<&'a crate::deferred_exists::DeferredMap>,
    /// The sites of the bodies of the pattern being substituted; `None` for an eager walk.
    sites: Option<&'a crate::deferred_exists::NestedSites>,
    /// How many `SERVICE` bodies the walk is inside.
    eager_depth: usize,
    /// The placeholders this walk left.
    placeholders: crate::deferred_exists::DeferredMap,
}

impl<'a> Deferral<'a> {
    /// A deferring walk over a pattern whose bodies' sites are `sites`, copying from a
    /// window whose placeholders are `enclosing`.
    pub(crate) fn new(
        enclosing: Option<&'a crate::deferred_exists::DeferredMap>,
        sites: &'a crate::deferred_exists::NestedSites,
    ) -> Self {
        Self {
            enclosing,
            sites: Some(sites),
            eager_depth: 0,
            placeholders: crate::deferred_exists::DeferredMap::default(),
        }
    }

    /// A walk that defers nothing.
    pub(crate) fn eager() -> Self {
        Self {
            enclosing: None,
            sites: None,
            eager_depth: 0,
            placeholders: crate::deferred_exists::DeferredMap::default(),
        }
    }

    /// The placeholders this walk left, for the window that evaluates its copy.
    pub(crate) fn into_placeholders(
        self,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<
        Option<crate::workspace::SharedWorkspace<crate::deferred_exists::DeferredMap>>,
        EvalError,
    > {
        if self.placeholders.is_empty() {
            return Ok(None);
        }
        crate::workspace::SharedWorkspace::new_admitted(self.placeholders, workspace).map(Some)
    }

    /// The site a nested `EXISTS` body stands for, and the substitution it already
    /// carries, when this walk defers it: the enclosing window's own entry for a
    /// placeholder, or the prepared site of a body.
    fn deferred_site(
        &self,
        body: &GraphPattern,
    ) -> Option<(
        &crate::workspace::SharedWorkspace<crate::deferred_exists::ExistsSite>,
        Option<&crate::deferred_exists::SubstitutionEnv>,
    )> {
        let sites = self.sites?;
        let address = std::ptr::from_ref(body) as usize;
        if let Some(slot) = self
            .enclosing
            .and_then(|map| map.get(&address))
            .and_then(crate::deferred_exists::Deferred::exists)
        {
            return Some((&slot.site, Some(&slot.env)));
        }
        if self.eager_depth > 0 {
            return None;
        }
        sites.get(&address).map(|site| (site, None))
    }

    /// Leave `body` as a placeholder owed `row`, returning the placeholder — or `None` when
    /// this walk substitutes `body` in full.
    fn defer(
        &mut self,
        body: &GraphPattern,
        row: &SubstitutionRow,
        memory: &mut CorrelatedMemory<'_>,
    ) -> Result<Option<Box<GraphPattern>>, EvalError> {
        let Some((site, carried)) = self.deferred_site(body) else {
            return Ok(None);
        };
        let workspace = memory.admission_mut().workspace().clone();
        let env = carried
            .cloned()
            .unwrap_or_default()
            .then(row, &site.vars, &workspace)?;
        let slot = crate::deferred_exists::DeferredExists {
            site: site.clone(),
            env,
        };
        let placeholder = crate::deferred_exists::placeholder_with_memory(memory)?;
        self.placeholders.insert_admitted(
            std::ptr::from_ref(placeholder.as_ref()) as usize,
            crate::deferred_exists::Deferred::Exists(slot),
            &workspace,
        )?;
        Ok(Some(placeholder))
    }

    /// Leave `right`, a `LATERAL`'s right operand, as a lateral placeholder owed `row`,
    /// returning the placeholder — or `None` when this walk substitutes `right` in full:
    /// an eager walk, a walk inside a `SERVICE` body, and an operand
    /// `crate::deferred_exists` does not defer. A placeholder of the window this walk
    /// copies from carries its substitution on, with `row` after it.
    fn defer_lateral(
        &mut self,
        right: &GraphPattern,
        row: &SubstitutionRow,
        memory: &mut CorrelatedMemory<'_>,
    ) -> Result<Option<Box<GraphPattern>>, EvalError> {
        let Some(sites) = self.sites else {
            return Ok(None);
        };
        let address = std::ptr::from_ref(right) as usize;
        let workspace = memory.admission_mut().workspace().clone();
        let (site, env) = match self
            .enclosing
            .and_then(|map| map.get(&address))
            .and_then(crate::deferred_exists::Deferred::lateral)
        {
            Some(slot) => (
                slot.site.clone(),
                slot.env.then(row, &slot.site.vars, &workspace)?,
            ),
            None if self.eager_depth > 0 => return Ok(None),
            None => {
                let Some(site) = sites.lateral.get(&address) else {
                    return Ok(None);
                };
                (
                    site.clone(),
                    crate::deferred_exists::SubstitutionEnv::default()
                        .then(row, &site.vars, &workspace)?,
                )
            }
        };
        let placeholder =
            crate::deferred_exists::lateral_placeholder_with_memory(site.schema.vars(), memory)?;
        self.placeholders.insert_admitted(
            std::ptr::from_ref(placeholder.as_ref()) as usize,
            crate::deferred_exists::Deferred::Lateral(crate::deferred_exists::DeferredLateral {
                site,
                env,
            }),
            &workspace,
        )?;
        Ok(Some(placeholder))
    }

    /// Add the variables of `expr` to `out`: [`expr_vars_admitted`], except that a body this walk
    /// defers contributes its site's variable set by reference instead of being walked.
    ///
    /// The expression is read over a work list of the nodes still to be read, so one of
    /// any depth is read without a machine-stack frame per level. The sites of the
    /// deferred bodies are pushed in the order the bodies stand in the expression, first
    /// to last: a node's parts are pushed reversed, so they come off the list in the
    /// order the shallow visitor yields them.
    fn expr_vars(
        &self,
        expr: &Expression,
        out: &mut FreeVars,
        memory: &mut CorrelatedMemory<'_>,
    ) -> Result<(), EvalError> {
        use crate::governor::soundness::{ExpressionPart, visit_expression_parts};
        enum Node<'a> {
            Expression(&'a Expression),
            Body(&'a GraphPattern),
        }
        let workspace = memory.admission_mut().workspace().clone();
        let mut pending = crate::AdmittedVec::new(&workspace);
        pending.push(Node::Expression(expr))?;
        while let Some(node) = pending.pop() {
            match node {
                Node::Body(body) => self.expr_vars_of_body(body, out, &workspace)?,
                Node::Expression(Expression::Exists(body)) => {
                    self.expr_vars_of_body(body, out, &workspace)?;
                }
                Node::Expression(
                    atom @ (Expression::Variable(_)
                    | Expression::Bound(_)
                    | Expression::NamedNode(_)
                    | Expression::Literal(_)),
                ) => {
                    let vars = expr_vars_admitted(atom, &workspace)?;
                    for variable in vars.vars() {
                        out.direct
                            .insert_admitted(variable.clone(), (), &workspace)?;
                    }
                }
                Node::Expression(expr) => {
                    let first = pending.len();
                    let mut failure = None;
                    visit_expression_parts(expr, &mut |part| {
                        let node = match part {
                            ExpressionPart::Sub(sub) => Some(Node::Expression(sub)),
                            ExpressionPart::Exists(body) => Some(Node::Body(body)),
                            ExpressionPart::Call(_) => None,
                        };
                        if let Some(node) = node
                            && let Err(error) = pending.push(node)
                        {
                            failure = Some(error);
                            return true;
                        }
                        false
                    });
                    if let Some(error) = failure {
                        return Err(error);
                    }
                    pending.as_mut_slice()[first..].reverse();
                }
            }
        }
        Ok(())
    }

    /// [`Self::expr_vars`] for an `EXISTS` body: the site's variables by reference when
    /// this walk defers the body, and otherwise every variable the body mentions.
    fn expr_vars_of_body(
        &self,
        body: &GraphPattern,
        out: &mut FreeVars,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<(), EvalError> {
        match self.deferred_site(body) {
            Some((site, _)) => out.sites.push(site.clone())?,
            None => {
                let vars = pattern_all_vars_admitted(body, workspace)?;
                for variable in vars.vars() {
                    out.direct
                        .insert_admitted(variable.clone(), (), workspace)?;
                }
            }
        }
        Ok(())
    }
}

/// The variables an expression-bearing node's expression mentions, as the substitution
/// walk needs them: the ones it mentions directly, plus the variable sets of the nested
/// `EXISTS` bodies the walk defers, held by reference rather than copied in.
struct FreeVars {
    direct: crate::AdmittedMap<Variable, ()>,
    sites:
        crate::AdmittedVec<crate::workspace::SharedWorkspace<crate::deferred_exists::ExistsSite>>,
}
impl FreeVars {
    fn new(workspace: &crate::WorkspaceCapability) -> Self {
        Self {
            direct: crate::AdmittedMap::default(),
            sites: crate::AdmittedVec::new(workspace),
        }
    }
    fn contains(&self, variable: &Variable) -> bool {
        self.direct.contains_key(variable)
            || self.sites.iter().any(|site| site.vars.contains(variable))
    }
}

/// One [`SubstitutionSourceMap`] entry: which real plan node a substituted-tree node is
/// doing work on behalf of, and whether ITS OWN committed-output rows ARE that node's true
/// output for this row.
///
/// The two charge kinds this walk's synthetic nodes generate are attributed differently on
/// purpose:
///
/// - **Fuel** (and every other non-row charge point) is attributed to `source`
///   unconditionally, from every synthesized node — the leaf's own raw re-scan, the
///   one-row `VALUES` table, and the `Join` that narrows them — because that work really
///   happened and `source` is the only real node it can be charged against (see this
///   type's field-less predecessor's doc, preserved below, for why folding it into the
///   nearest enclosing REAL node instead would be worse). Fuel's sum-to-total invariant
///   depends on this: every unit charged during the substituted evaluation must land
///   somewhere, and nothing but `source` has a claim on it.
/// - **Committed rows/cells** are attributed to `source` ONLY from the ONE node, across the
///   WHOLE substitution — not just this call's own map — whose output IS `source`'s true
///   output for this row: `counts_rows`. Within a single, non-nested call this is exactly
///   the local rule it always was — `true` for a plain 1:1 copy or the `Join` wrapper Values
///   Insertion adds, `false` for the leaf/`Join` it wraps (a `Bgp`/`Path` leaf Values
///   Insertion wraps is evaluated UNCONSTRAINED — its own triple patterns are never
///   rewritten to ground terms, see [`substitute_pattern`]'s doc — so its own committed rows
///   are a re-scan cost, not `source`'s output; the one-row `VALUES` table is bookkeeping,
///   never `source`'s output either). Counting all three would make `source`'s reported
///   `rows`/`cells` a composite of three different nodes' outputs rendered beside ONE
///   estimate that predicts only `source`'s own — the miscalibration this type exists to
///   prevent.
///
///   A `LATERAL` nested inside another `LATERAL`'s per-row substituted copy, with a right
///   operand the walk does not defer (one holding a variable-endpoint `SERVICE`, see
///   `crate::deferred_exists`), is where the local rule alone stops being enough: the
///   INNER window's walk substitutes an already Values-Insertion-wrapped subtree (`Join(leaf, Values)`) the OUTER window built, and the
///   inner walk's generic recursion re-copies every node in it — the leaf, the `Values`
///   table, AND the outer `Join` wrapper — exactly as if each were fresh, unrelated source
///   material. Left alone, EACH of those re-copies would independently satisfy the local
///   rule's default (`true` for a plain copy, `true` for a fresh wrapper) and all commit
///   rows for the SAME real ordinal — a `rows` inflated by however many extra synthetic
///   copies a `LATERAL` is nested how many levels deep. [`boxed_and_mapped_as`] closes this:
///   before minting an entry it resolves `source`'s own address one hop through
///   [`SubstitutionTracking::enclosing`] — the immediately enclosing window's map, when
///   `source` is itself a copy that window produced — straight to the real plan address
///   underneath (never the synthetic one), and only the FIRST node this window's walk
///   mints for that real address is allowed to keep `counts_rows: true`; every further one
///   this window mints for the SAME real address is forced `false`, tracked by
///   [`SubstitutionTracking::claimed`]. The walk recurses into children before minting
///   their parent, so call order is uniformly bottom-up and the surviving counter is the
///   LOWEST undemoted node of the chain (a wrapped leaf hands its claim to the wrapper via
///   [`join_leaf_with_values`]'s demotion). The copies minted above it re-apply an
///   identical `VALUES` binding — the scope rule forbids the right-hand side rebinding an
///   outer variable — so they cannot narrow the result further, and the lowest undemoted
///   node's committed output already equals the fully-constrained result.
///   Nesting three, four, or `n` windows deep composes: each window only ever needs to look
///   one hop out, because by induction every entry a window mints already names a real,
///   ledger-resolvable address — never another window's synthetic one — so the address a
///   window resolves against is always already final.
///
/// A node the walk **synthesizes** — the `Values` Values Insertion adds, and the `Join`
/// that joins it in (see [`substitute_pattern`]'s doc) — carries no source identity of its
/// own, so it is mapped to the SAME source as the already-mapped copy it wraps
/// ([`join_leaf_with_values`]/[`wrap_with_expr_term_only_values`]). That, not leaving it
/// unmapped, is what keeps a bare `LATERAL { ?s :p ?o }` (no `Filter`/`Extend` between the
/// `LATERAL` and the wrapped leaf) from folding the wrapper's own charges into the
/// `LATERAL` node itself: the wrapper is very often the SUBSTITUTED TREE'S OWN ROOT in
/// that shape, so "fold into the nearest enclosing mapped node" would mean "fold into
/// `LATERAL`", corrupting exactly the row count this whole map exists to keep honest.
/// Mapping the wrapper to its child's source instead means every node in a wrapped
/// subtree — real or synthetic — resolves to the ONE real node it is doing work on behalf
/// of, and nothing but that node's own true output ever lands on an ancestor's row column.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SubstitutionSource {
    /// The real plan node's own address, in the UNSUBSTITUTED plan tree — never a
    /// synthetic address from an enclosing window's substituted tree, even when `source`
    /// (the argument [`boxed_and_mapped_as`] was called with) was one: see this type's doc
    /// on nested `LATERAL`.
    pub(crate) source: usize,
    /// Whether this node's own committed rows/cells are `source`'s true output for this
    /// row — see this type's doc.
    pub(crate) counts_rows: bool,
}

/// Substituted-node address → [`SubstitutionSource`], one entry per node
/// [`substitute_pattern_tracked_admitted`]'s walk produces from the plan it is substituting.
///
/// Keyed by a per-row heap-temporary address. That address is internal evaluator
/// bookkeeping only: [`crate::governor::ledger::QueryExplanation::render`] emits ordinals
/// and labels, never an address, so this map's keys never reach anything the ledger
/// prints — see that function's determinism note.
pub(crate) type SubstitutionSourceMap = crate::AdmittedMap<usize, SubstitutionSource>;

/// The state [`substitute_pattern_tracked_admitted`]'s walk threads through
/// [`substitute_pattern_impl`]'s recursion alongside the map it is building for the CURRENT
/// window — everything [`boxed_and_mapped_as`] needs to arbitrate `counts_rows` across
/// nested `LATERAL` windows rather than only within this one. See [`SubstitutionSource`]'s
/// doc for why that arbitration is necessary at all.
struct SubstitutionTracking<'a> {
    /// The map this call is populating.
    map: &'a mut SubstitutionSourceMap,
    /// The immediately enclosing (most-recently-entered) window's map, when this walk is
    /// itself substituting a subtree an ENCLOSING window already substituted — `None` for
    /// the outermost `LATERAL`, which walks the true unsubstituted plan and therefore never
    /// needs to resolve past anything.
    enclosing: Option<&'a SubstitutionSourceMap>,
    /// Real plan addresses that have already had a `counts_rows: true` node minted during
    /// THIS window's walk. [`boxed_and_mapped_as`] consults and updates this so that, of
    /// every node this window mints for the same real address — including ones re-copied
    /// from an enclosing window's already-wrapped subtree — only the first keeps its local
    /// `true`.
    claimed: &'a mut crate::AdmittedMap<usize, ()>,
}

pub(crate) fn substitute_pattern_admitted(
    pattern: &GraphPattern,
    row: &SubstitutionRow,
    workspace: &crate::WorkspaceCapability,
) -> Result<CorrelatedPattern, EvalError> {
    substitute_pattern_deferring_admitted::<false>(pattern, row, &mut Deferral::eager(), workspace)
}
pub(crate) fn substitute_pattern_deferring_admitted<const PRESERVE: bool>(
    pattern: &GraphPattern,
    row: &SubstitutionRow,
    defer: &mut Deferral<'_>,
    workspace: &crate::WorkspaceCapability,
) -> Result<CorrelatedPattern, EvalError> {
    CorrelatedPattern::build(workspace, |memory| {
        let mut tracking = None;
        substitute_pattern_impl::<PRESERVE>(pattern, row, &mut tracking, defer, memory)
    })
}
pub(crate) fn substitute_pattern_tracked_admitted<const PRESERVE: bool>(
    pattern: &GraphPattern,
    row: &SubstitutionRow,
    tracked: &mut SubstitutionSourceMap,
    enclosing: Option<&SubstitutionSourceMap>,
    defer: &mut Deferral<'_>,
    workspace: &crate::WorkspaceCapability,
) -> Result<CorrelatedPattern, EvalError> {
    CorrelatedPattern::build(workspace, |memory| {
        let mut claimed = crate::AdmittedMap::default();
        let mut tracking = SubstitutionTracking {
            map: tracked,
            enclosing,
            claimed: &mut claimed,
        };
        substitute_pattern_impl::<PRESERVE>(pattern, row, &mut Some(&mut tracking), defer, memory)
    })
}

/// The substitution walk itself. Every arm ends by boxing the node it built and — through
/// [`boxed_and_mapped`] — recording, IF `map` is engaged, that box's address (its
/// permanent location; a `Box`'s pointee never moves again once allocated) against
/// `pattern`'s address, so a later [`resolve_ledger_ordinal`](crate::eval::EvalCtx::resolve_ledger_ordinal)
/// lookup on the returned tree resolves back to the exact plan node this call
/// substituted. [`GraphPattern::Bgp`]/[`GraphPattern::Path`] and the expression-bearing
/// arms additionally hand [`join_leaf_with_values`]/[`wrap_with_expr_term_only_values`]
/// the SAME `pattern`/`map`, so a synthetic `Join`/`Values` wrapper those helpers add gets
/// mapped to the identical source its wrapped child already resolves to — see
/// [`SubstitutionSourceMap`]'s doc for why that, not leaving the wrapper unmapped, is the
/// correct choice.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "the substituted tree is assembled into `Box<GraphPattern>` child fields, and the \
              lint's size threshold is target-dependent: `GraphPattern` falls under it only on \
              32-bit targets such as wasm32, where the same box is still the field's type"
)]
fn substitute_pattern_impl<const PRESERVE: bool>(
    pattern: &GraphPattern,
    row: &SubstitutionRow,
    map: &mut Option<&mut SubstitutionTracking<'_>>,
    defer: &mut Deferral<'_>,
    memory: &mut CorrelatedMemory<'_>,
) -> Result<Box<GraphPattern>, EvalError> {
    crate::stack::check("correlated substitution")?;
    #[cfg(test)]
    crate::op_count::bump(crate::op_count::Op::Substituted);
    Ok(match pattern {
        GraphPattern::Bgp { .. } | GraphPattern::Path { .. } => {
            let workspace = memory.admission_mut().workspace().clone();
            let vars = crate::eval::syntactic_schema_admitted(pattern, &workspace)?;
            let copy = pattern
                .clone_with_memory(memory)
                .map_err(|e| correlated_storage_error(memory, e))?;
            let leaf = boxed_and_mapped(copy, pattern, map, memory)?;
            join_leaf_with_values(leaf, &vars, &row.term, pattern, map, memory)?
        }
        // A property function's arguments are invocation INPUTS, not join keys: a
        // `VALUES` row joined beside the call (a `Bgp`/`Path` leaf's Values Insertion)
        // would leave the relation invoked with the position free. The row's value
        // has to be IN the call — written as a constant where it has one, driven by a
        // one-row `VALUES` on the call's left where it has not — which is
        // `crate::substitute::bind_call_arguments`'s decision; see
        // [`bind_row_into_call`].
        GraphPattern::PropertyFunction(call) => {
            bind_row_into_call(call, row, pattern, map, memory)?
        }
        // `wrap_with_expr_term_only_values` closes the gap `substitute_expr` alone
        // leaves open: a blank-node/quoted-triple outer binding referenced ONLY by
        // `expr` (no leaf occurrence elsewhere in `inner`) has no `Expression`
        // constant `substitute_expr` could rewrite it to, so `inner` is instead
        // joined against a one-row `VALUES` carrying it — `expr` then evaluates
        // against a row where the variable is bound like any other.
        GraphPattern::Filter { expr, inner } => {
            let mut free = FreeVars::new(memory.admission_mut().workspace());
            defer.expr_vars(expr, &mut free, memory)?;
            let inner_sub = substitute_pattern_impl::<PRESERVE>(inner, row, map, defer, memory)?;
            let inner_final =
                wrap_with_expr_term_only_values(inner_sub, &free, row, inner, map, memory)?;
            boxed_and_mapped(
                GraphPattern::Filter {
                    expr: substitute_expr::<PRESERVE>(expr, row, map, defer, memory)?,
                    inner: inner_final.into(),
                },
                pattern,
                map,
                memory,
            )?
        }
        GraphPattern::Extend {
            inner,
            variable,
            expression,
        } => {
            let mut free = FreeVars::new(memory.admission_mut().workspace());
            defer.expr_vars(expression, &mut free, memory)?;
            let inner_sub = substitute_pattern_impl::<PRESERVE>(inner, row, map, defer, memory)?;
            let inner_final =
                wrap_with_expr_term_only_values(inner_sub, &free, row, inner, map, memory)?;
            boxed_and_mapped(
                GraphPattern::Extend {
                    inner: inner_final.into(),
                    variable: variable.clone(),
                    expression: substitute_expr::<PRESERVE>(expression, row, map, defer, memory)?,
                },
                pattern,
                map,
                memory,
            )?
        }
        // `Extend`s shape exactly: the operand is an ordinary expression evaluated
        // against the substituted inner, so a term-only outer binding it reads is
        // injected the same way, and the two target variables are carried through
        // unchanged (they are this nodes OWN bindings, never substitution targets).
        GraphPattern::Unfold {
            inner,
            expression,
            element,
            companion,
        } => {
            let mut free = FreeVars::new(memory.admission_mut().workspace());
            defer.expr_vars(expression, &mut free, memory)?;
            let inner_sub = substitute_pattern_impl::<PRESERVE>(inner, row, map, defer, memory)?;
            let inner_final =
                wrap_with_expr_term_only_values(inner_sub, &free, row, inner, map, memory)?;
            boxed_and_mapped(
                GraphPattern::Unfold {
                    inner: inner_final.into(),
                    expression: substitute_expr::<PRESERVE>(expression, row, map, defer, memory)?,
                    element: element.clone(),
                    companion: companion.clone(),
                },
                pattern,
                map,
                memory,
            )?
        }
        GraphPattern::Join { left, right } => {
            let left_sub = substitute_pattern_impl::<PRESERVE>(left, row, map, defer, memory)?;
            let right_sub = substitute_pattern_impl::<PRESERVE>(right, row, map, defer, memory)?;
            boxed_and_mapped(
                GraphPattern::Join {
                    left: left_sub.into(),
                    right: right_sub.into(),
                },
                pattern,
                map,
                memory,
            )?
        }
        GraphPattern::Union { arms } => {
            // Each arm is built boxed and then moved into the arm vector, which is sized
            // up front so no push reallocates it: an arm's root moves exactly once, and
            // its tracked address moves with it before anything else can allocate at the
            // address it left.
            let mut arms_sub = Vec::new();
            memory
                .reserve(&mut arms_sub, arms.len())
                .map_err(|e| correlated_storage_error(memory, e))?;
            for arm in arms {
                let boxed = substitute_pattern_impl::<PRESERVE>(arm, row, map, defer, memory)?;
                let before = std::ptr::from_ref(boxed.as_ref()) as usize;
                arms_sub.push(*boxed);
                let after = arms_sub.last().map_or(before, |moved| {
                    std::ptr::from_ref::<GraphPattern>(moved) as usize
                });
                remap_moved(map, before, after, memory)?;
                memory
                    .release_bytes(std::alloc::Layout::new::<GraphPattern>().size())
                    .map_err(|e| correlated_storage_error(memory, e))?;
            }
            let arms = Chain::try_from(arms_sub).expect("one substituted arm per arm of a chain");
            boxed_and_mapped(GraphPattern::Union { arms }, pattern, map, memory)?
        }
        // The optional inline filter evaluates against the (already merged) joined
        // row, so a term-only variable it needs is injected on `left`: an outer
        // binding is never a `right`-side join key (the parser forbids `right`
        // rebinding it), so it survives into every merged row regardless of
        // whether `right` finds a match, exactly where the filter needs it.
        GraphPattern::LeftJoin {
            left,
            right,
            expression,
        } => {
            let mut free = FreeVars::new(memory.admission_mut().workspace());
            if let Some(e) = expression {
                defer.expr_vars(e, &mut free, memory)?;
            }
            let left_sub = substitute_pattern_impl::<PRESERVE>(left, row, map, defer, memory)?;
            let left_final =
                wrap_with_expr_term_only_values(left_sub, &free, row, left, map, memory)?;
            let right_sub = substitute_pattern_impl::<PRESERVE>(right, row, map, defer, memory)?;
            boxed_and_mapped(
                GraphPattern::LeftJoin {
                    left: left_final.into(),
                    right: right_sub.into(),
                    expression: expression
                        .as_ref()
                        .map(|e| substitute_expr::<PRESERVE>(e, row, map, defer, memory))
                        .transpose()?,
                },
                pattern,
                map,
                memory,
            )?
        }
        // Both sides receive the SAME row (see this function's doc on the MINUS
        // disjoint-domain fix): the right side is NOT excluded from substitution here,
        // only from the PARSER's LATERAL scope check (§18.2.1 governs scope, not
        // evaluation-time injection).
        GraphPattern::Minus { left, right } => {
            let left_sub = substitute_pattern_impl::<PRESERVE>(left, row, map, defer, memory)?;
            let right_sub = substitute_pattern_impl::<PRESERVE>(right, row, map, defer, memory)?;
            boxed_and_mapped(
                GraphPattern::Minus {
                    left: left_sub.into(),
                    right: right_sub.into(),
                },
                pattern,
                map,
                memory,
            )?
        }
        // A call that is the `Lateral`'s DIRECT right operand keeps that position: it
        // is the one the evaluator drives per left row, handing it each left row's
        // bindings as bound arguments, and wrapping the call would demote it to the
        // generic correlated path. So the row's writable values are written into the
        // call in place, and the driver of the rest is joined onto the LEFT operand —
        // the same placement `crate::substitute`'s whole-query rewrites use.
        GraphPattern::Lateral { left, right } => {
            let left_sub = substitute_pattern_impl::<PRESERVE>(left, row, map, defer, memory)?;
            let (left_sub, right_sub) = if let GraphPattern::PropertyFunction(call) = &**right {
                let mut bound = call
                    .clone_with_memory(memory)
                    .map_err(|e| correlated_storage_error(memory, e))?;
                let seed = crate::substitute::bind_call_arguments_with_memory(
                    &mut bound,
                    &row.term,
                    Some(&left_sub),
                    memory,
                )
                .map_err(crate::substitute::GroundFailure::into_eval_error)?;
                let right_sub =
                    boxed_and_mapped(GraphPattern::PropertyFunction(bound), right, map, memory)?;
                let left_sub = match seed {
                    Some(seed) => plant_mapped_driver(
                        left_sub,
                        seed,
                        left,
                        map,
                        |seed, left| GraphPattern::Join {
                            left: seed.into(),
                            right: left.into(),
                        },
                        memory,
                    )?,
                    None => left_sub,
                };
                (left_sub, right_sub)
            } else if let Some(placeholder) = defer.defer_lateral(right, row, memory)? {
                // Substituted when the copied `LATERAL` evaluates it, once per left row,
                // with this row and that one together: see `crate::deferred_exists`.
                (left_sub, placeholder)
            } else {
                (
                    left_sub,
                    substitute_pattern_impl::<PRESERVE>(right, row, map, defer, memory)?,
                )
            };
            boxed_and_mapped(
                GraphPattern::Lateral {
                    left: left_sub.into(),
                    right: right_sub.into(),
                },
                pattern,
                map,
                memory,
            )?
        }
        // `Graph{Variable, ..}` IS a Values-Insertion site: a bound `?g` resolves to
        // the concrete `NamedNode` when the store admits it (RDF 1.2 requires a graph
        // name to be an IRI or a blank node — never a literal or a quoted triple, see
        // `crates/rdf-core/src/ir/validate.rs`'s `require_graph_name`), landing
        // `eval_graph` on its O(1) indexed-selection arm instead of `eval_graph_var`'s
        // full named-graph enumeration. A non-IRI binding (an admissible blank-node
        // graph name, or a literal/quoted-triple binding that can never name a graph)
        // keeps `name` a variable, so `eval_graph_var` still enumerates — but the
        // retained `Values` join below (same as the IRI case) restricts every
        // enumerated candidate to μ's own term, which is empty for a term kind no
        // graph can match and the correct single-graph restriction for an admissible
        // blank name.
        //
        // Either way `?g` itself must stay a column of the substituted node's own
        // result: `eval_graph`'s `NamedNodePattern::NamedNode` arm never adds `?g` to
        // its output (only `NamedNodePattern::Variable`'s arm does — see
        // `crate::eval::syntactic_schema`'s `Graph` arm and `eval_graph_var`), so
        // resolving to a constant would silently drop `?g` from the schema. Wrapping
        // in `Join(Graph{..}, Values{?g})` (Values Insertion, [`join_leaf_with_values`])
        // both restricts the match and keeps `?g` bound in every row — a `LATERAL`
        // sharing this node's column layout with its left operand depends on that
        // column surviving (see `crate::binop::eval_lateral`'s doc).
        GraphPattern::Graph { name, inner } => {
            let resolved_name = match name {
                purrdf_sparql_algebra::NamedNodePattern::Variable(v) => row
                    .term
                    .iter()
                    .find(|(bv, _)| bv == v)
                    .and_then(|(_, g)| match g {
                        purrdf_sparql_algebra::GroundTerm::NamedNode(n) => Some(
                            purrdf_sparql_algebra::NamedNodePattern::NamedNode(n.clone()),
                        ),
                        _ => None,
                    })
                    .unwrap_or_else(|| name.clone()),
                purrdf_sparql_algebra::NamedNodePattern::NamedNode(_) => name.clone(),
            };
            let inner_sub = substitute_pattern_impl::<PRESERVE>(inner, row, map, defer, memory)?;
            let graph_node = boxed_and_mapped(
                GraphPattern::Graph {
                    name: resolved_name,
                    inner: inner_sub.into(),
                },
                pattern,
                map,
                memory,
            )?;
            if let purrdf_sparql_algebra::NamedNodePattern::Variable(v) = name {
                let vars =
                    VarSchema::from_vars_admitted([v.clone()], memory.admission_mut().workspace())?;
                join_leaf_with_values(graph_node, &vars, &row.term, pattern, map, memory)?
            } else {
                graph_node
            }
        }
        GraphPattern::Service {
            name,
            inner,
            silent,
        } => {
            // A variable endpoint (`SERVICE ?g`) bound to an IRI by the enclosing
            // solution becomes a concrete named endpoint, so the substituted
            // pattern federates against the resolved IRI (the LATERAL seam) — a
            // joined `VALUES` row cannot supply the constant a dispatch needs.
            let resolved_name = match name {
                purrdf_sparql_algebra::NamedNodePattern::Variable(v) => row
                    .expr
                    .iter()
                    .find(|(bv, _)| bv == v)
                    .and_then(|(_, e)| match e {
                        Expression::NamedNode(n) => Some(
                            purrdf_sparql_algebra::NamedNodePattern::NamedNode(n.clone()),
                        ),
                        _ => None,
                    })
                    .unwrap_or_else(|| name.clone()),
                purrdf_sparql_algebra::NamedNodePattern::NamedNode(_) => name.clone(),
            };
            // The body is forwarded as text, so it is substituted in full: a placeholder
            // left in it would be sent to the endpoint in place of the body.
            defer.eager_depth = defer
                .eager_depth
                .checked_add(1)
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            let inner_result = substitute_pattern_impl::<PRESERVE>(inner, row, map, defer, memory);
            defer.eager_depth -= 1;
            let inner_sub = inner_result?;
            let unresolved = match &resolved_name {
                purrdf_sparql_algebra::NamedNodePattern::Variable(v) => Some(v.clone()),
                purrdf_sparql_algebra::NamedNodePattern::NamedNode(_) => None,
            };
            let service_node = boxed_and_mapped(
                GraphPattern::Service {
                    name: resolved_name,
                    inner: inner_sub.into(),
                    silent: *silent,
                },
                pattern,
                map,
                memory,
            )?;
            // Bound, but to a term that is not an IRI: it names no endpoint. The clause is
            // joined with a one-row `VALUES` of that term, which lists it as the clause's
            // one endpoint (`crate::service_endpoints`): an invocation that fails, so Ω0
            // with a silenced record under `SILENT` and an error otherwise.
            match unresolved {
                Some(v) => {
                    let vars =
                        VarSchema::from_vars_admitted([v], memory.admission_mut().workspace())?;
                    join_leaf_with_values(service_node, &vars, &row.term, pattern, map, memory)?
                }
                None => service_node,
            }
        }
        GraphPattern::OrderBy { inner, expression } => {
            let mut free = FreeVars::new(memory.admission_mut().workspace());
            for oe in expression {
                match oe {
                    purrdf_sparql_algebra::OrderExpression::Asc(e)
                    | purrdf_sparql_algebra::OrderExpression::Desc(e) => {
                        defer.expr_vars(e, &mut free, memory)?;
                    }
                }
            }
            let inner_sub = substitute_pattern_impl::<PRESERVE>(inner, row, map, defer, memory)?;
            let inner_final =
                wrap_with_expr_term_only_values(inner_sub, &free, row, inner, map, memory)?;
            boxed_and_mapped(
                GraphPattern::OrderBy {
                    inner: inner_final.into(),
                    expression: substitute_order_list::<PRESERVE>(
                        expression, row, map, defer, memory,
                    )?,
                },
                pattern,
                map,
                memory,
            )?
        }
        GraphPattern::Group {
            inner,
            variables,
            aggregates,
        } => {
            let mut free = FreeVars::new(memory.admission_mut().workspace());
            for (_, agg) in aggregates {
                for arg in agg.args() {
                    defer.expr_vars(arg, &mut free, memory)?;
                }
                // A `FOLD`'s sort keys read the group's rows exactly as its
                // arguments do, so their variables are free in this node too:
                // omitting them would leave `FOLD(?v ORDER BY ?k)`'s `?k`
                // unbound in the substituted pattern.
                for order in agg.order_by() {
                    defer.expr_vars(order.expression(), &mut free, memory)?;
                }
            }
            let inner_sub = substitute_pattern_impl::<PRESERVE>(inner, row, map, defer, memory)?;
            let inner_final =
                wrap_with_expr_term_only_values(inner_sub, &free, row, inner, map, memory)?;
            boxed_and_mapped(
                GraphPattern::Group {
                    inner: inner_final.into(),
                    variables: memory
                        .collect(variables.iter().cloned())
                        .map_err(|e| correlated_storage_error(memory, e))?,
                    aggregates: substitute_aggregates::<PRESERVE>(
                        aggregates, row, map, defer, memory,
                    )?,
                },
                pattern,
                map,
                memory,
            )?
        }
        // Leaf patterns that need no substitution.
        GraphPattern::Distinct { inner } => {
            let inner_sub = substitute_pattern_impl::<PRESERVE>(inner, row, map, defer, memory)?;
            boxed_and_mapped(
                GraphPattern::Distinct {
                    inner: inner_sub.into(),
                },
                pattern,
                map,
                memory,
            )?
        }
        GraphPattern::Reduced { inner } => {
            let inner_sub = substitute_pattern_impl::<PRESERVE>(inner, row, map, defer, memory)?;
            boxed_and_mapped(
                GraphPattern::Reduced {
                    inner: inner_sub.into(),
                },
                pattern,
                map,
                memory,
            )?
        }
        GraphPattern::Slice {
            inner,
            start,
            length,
        } => {
            let inner_sub = substitute_pattern_impl::<PRESERVE>(inner, row, map, defer, memory)?;
            boxed_and_mapped(
                GraphPattern::Slice {
                    inner: inner_sub.into(),
                    start: *start,
                    length: *length,
                },
                pattern,
                map,
                memory,
            )?
        }
        // The Project-boundary narrowing this walk's theorem depends on: only the
        // projected variables survive to the inner pattern's substitution.
        GraphPattern::Project { inner, variables } => {
            let inner_sub = if PRESERVE {
                substitute_pattern_impl::<PRESERVE>(inner, row, map, defer, memory)?
            } else {
                let narrowed = row.narrow_to(
                    purrdf_sparql_algebra::ProjectionNames::Explicit(variables),
                    memory.admission_mut().workspace(),
                )?;
                substitute_pattern_impl::<PRESERVE>(inner, &narrowed, map, defer, memory)?
            };
            boxed_and_mapped(
                GraphPattern::Project {
                    inner: inner_sub.into(),
                    variables: memory
                        .collect(variables.iter().cloned())
                        .map_err(|e| correlated_storage_error(memory, e))?,
                },
                pattern,
                map,
                memory,
            )?
        }
        GraphPattern::ProjectStar { inner, variables } => {
            let inner_sub = if PRESERVE {
                substitute_pattern_impl::<PRESERVE>(inner, row, map, defer, memory)?
            } else {
                let narrowed = row.narrow_to(
                    purrdf_sparql_algebra::ProjectionNames::Star(variables),
                    memory.admission_mut().workspace(),
                )?;
                substitute_pattern_impl::<PRESERVE>(inner, &narrowed, map, defer, memory)?
            };
            boxed_and_mapped(
                GraphPattern::ProjectStar {
                    inner: inner_sub.into(),
                    variables: variables.clone(),
                },
                pattern,
                map,
                memory,
            )?
        }
        GraphPattern::Values { .. } => boxed_and_mapped(
            pattern
                .clone_with_memory(memory)
                .map_err(|e| correlated_storage_error(memory, e))?,
            pattern,
            map,
            memory,
        )?,
        GraphPattern::Apply {
            left,
            right,
            policy,
        } => {
            let left = substitute_pattern_impl::<PRESERVE>(left, row, map, defer, memory)?;
            let workspace = memory.admission_mut().workspace().clone();
            let outer = row.filtered(&workspace, |name| {
                !policy.inputs.iter().any(|(input, _)| input == name)
            })?;
            let right = substitute_pattern_impl::<PRESERVE>(right, &outer, map, defer, memory)?;
            let policy = policy
                .clone_box_with_memory(memory)
                .map_err(|e| correlated_storage_error(memory, e))?;
            boxed_and_mapped(
                GraphPattern::Apply {
                    left: left.into(),
                    right: right.into(),
                    policy,
                },
                pattern,
                map,
                memory,
            )?
        }
    })
}

/// Box `built` (its final, permanent address — a `Box`'s pointee never moves again) and,
/// if `map` is engaged, record that address against `source`'s, `counts_rows: true` — the
/// default for a node that has not (yet) been wrapped by
/// [`join_leaf_with_values`]/[`wrap_with_expr_term_only_values`]. The one place
/// [`substitute_pattern_impl`] pairs a `Box::new` with a [`SubstitutionSourceMap`] entry,
/// so every entry is keyed by an address the node actually ends up at rather than one it
/// only transiently held on the stack before being moved into its `Box`.
fn boxed_and_mapped(
    built: GraphPattern,
    source: &GraphPattern,
    map: &mut Option<&mut SubstitutionTracking<'_>>,
    memory: &mut CorrelatedMemory<'_>,
) -> Result<Box<GraphPattern>, EvalError> {
    boxed_and_mapped_as(built, source, map, true, memory)
}

/// [`boxed_and_mapped`], but for Values-Insertion SCAFFOLDING — the one-row `VALUES` table
/// a wrapper joins in — whose own committed rows are never `source`'s true output (see
/// [`SubstitutionSource`]'s doc) and must therefore not count toward it.
fn boxed_and_mapped_scaffolding(
    built: GraphPattern,
    source: &GraphPattern,
    map: &mut Option<&mut SubstitutionTracking<'_>>,
    memory: &mut CorrelatedMemory<'_>,
) -> Result<Box<GraphPattern>, EvalError> {
    boxed_and_mapped_as(built, source, map, false, memory)
}

/// Shared implementation of [`boxed_and_mapped`]/[`boxed_and_mapped_scaffolding`].
///
/// `counts_rows` here is the LOCAL candidate — the ordinary within-one-window rule
/// ([`SubstitutionSource`]'s doc) — not the final answer. Two more things happen before it
/// is recorded, both there to keep a nested `LATERAL` from minting more than one counting
/// node for the same real ordinal (see that type's doc for why re-copying an
/// already-wrapped enclosing subtree would otherwise do exactly that):
///
/// 1. `source`'s own address is resolved one hop through [`SubstitutionTracking::enclosing`]
///    — the immediately enclosing window's map — when it is itself a copy that window
///    produced, so the entry this call inserts names the REAL plan address underneath,
///    never a synthetic one. A `None` result (no enclosing window, or `source` is not one of
///    its copies) leaves `source`'s own address as the answer, which is already real.
/// 2. The local candidate is granted `true` only if [`SubstitutionTracking::claimed`] does
///    not already hold that real address — and, when granted, claims it — so of every node
///    this window mints for the same real address, only the first survives as the counting
///    one. [`demote_to_scaffolding`] releases a claim it turns out not to need.
fn boxed_and_mapped_as(
    built: GraphPattern,
    source: &GraphPattern,
    map: &mut Option<&mut SubstitutionTracking<'_>>,
    counts_rows: bool,
    memory: &mut CorrelatedMemory<'_>,
) -> Result<Box<GraphPattern>, EvalError> {
    let boxed = correlated_box(built, memory)?;
    if let Some(tracking) = map.as_deref_mut() {
        let source_addr = std::ptr::from_ref(source) as usize;
        let real_source = tracking
            .enclosing
            .and_then(|enclosing| enclosing.get(&source_addr))
            .map_or(source_addr, |entry| entry.source);
        let counts_rows = counts_rows
            && tracking
                .claimed
                .insert_admitted(real_source, (), memory.admission_mut().workspace())?
                .is_none();
        tracking.map.insert_admitted(
            std::ptr::from_ref(boxed.as_ref()) as usize,
            SubstitutionSource {
                source: real_source,
                counts_rows,
            },
            memory.admission_mut().workspace(),
        )?;
    }
    Ok(boxed)
}

/// Move the tracked entry of a node that moved from address `before` to `after` — an
/// arm unboxed into a `UNION`'s arm vector — so the entry names the node where the copy
/// finally holds it. A no-op when `map` is disengaged or the node was never mapped.
fn remap_moved(
    map: &mut Option<&mut SubstitutionTracking<'_>>,
    before: usize,
    after: usize,
    memory: &mut CorrelatedMemory<'_>,
) -> Result<(), EvalError> {
    if let Some(tracking) = map.as_deref_mut()
        && let Some(entry) = tracking.map.remove(&before)
    {
        tracking
            .map
            .insert_admitted(after, entry, memory.admission_mut().workspace())?;
    }
    Ok(())
}

/// Demote an already-mapped node (inserted `counts_rows: true` by [`boxed_and_mapped`]) to
/// scaffolding, because a wrapper is being added over it: the wrapper's own narrowed output
/// becomes `source`'s true output for this row, so the wrapped node underneath must stop
/// counting rows/cells — its fuel keeps accruing to `source` unaffected (see
/// [`SubstitutionSource`]'s doc). A no-op when `map` is disengaged.
///
/// Also releases the real address's claim in [`SubstitutionTracking::claimed`] when the
/// demoted entry currently holds one: the entry claimed it on the (soon to be wrong)
/// assumption that it would stay the counting node, and the wrapper [`boxed_and_mapped_as`]
/// mints next for the SAME real address must be free to claim it instead — that hand-off is
/// what keeps a wrapped leaf's own `boxed_and_mapped` call (always locally `true`, before its
/// caller knows whether wrapping is even needed) from permanently starving the wrapper.
fn demote_to_scaffolding(map: &mut Option<&mut SubstitutionTracking<'_>>, address: usize) {
    if let Some(tracking) = map.as_deref_mut()
        && let Some(entry) = tracking.map.get_mut(&address)
    {
        if entry.counts_rows {
            tracking.claimed.remove(&entry.source);
        }
        entry.counts_rows = false;
    }
}

/// Wrap a `Bgp`/`Path` leaf — or the already-name-resolved `Graph{.., inner}` node
/// the `Graph` arm above builds — in `Join(leaf, Values { .. })` when its variables
/// intersect the injected row (Values Insertion — see [`substitute_pattern`]'s
/// doc). The joined `VALUES` carries exactly `leaf_vars ∩ row-vars`, in the
/// row's own (schema) order — a single row, so the join can only narrow, never
/// multiply, the leaf's solutions. A leaf sharing nothing with the row is
/// returned unchanged: no join is worth adding, and the pattern stays
/// leaf-shaped for every operator that inspects it structurally (e.g. the
/// property-function fusion check in `crate::property_fn_eval`).
///
/// The `Graph` arm's reuse passes `{ ?g }` as `leaf_vars` for a node that is not
/// literally a `Bgp`/`Path` leaf, but the same three properties this helper relies
/// on still hold: `leaf`'s own triple/path/graph-selection terms are never rewritten
/// to ground constants by substitution, `?g ∈ leaf_vars` restricts rather than
/// multiplies (one row), and the wrapper — not `leaf` — must become the row-counting
/// node for the same ledger-attribution reason.
///
/// `leaf` arrives already boxed — at its permanent address — and, when a
/// [`SubstitutionSourceMap`] is engaged, already mapped to `source` by the caller
/// ([`substitute_pattern_impl`]'s `Bgp`/`Path` arms, which pass their own `pattern` as
/// `source`), `counts_rows: true`. When this function DOES add the synthetic
/// `Join`/`Values` wrapper, the wrapper is mapped to that SAME `source` — see
/// [`SubstitutionSourceMap`]'s doc for why a wrapper that inherited from its enclosing node
/// instead would, for a `LATERAL` whose right operand is directly a `Bgp`/`Path` (no
/// `Filter` between the `LATERAL` and the wrapped leaf), fold straight into the `LATERAL`
/// node — but the wrapper, not `leaf`, becomes the row-counting entry
/// ([`SubstitutionSource::counts_rows`]): `leaf` is demoted to scaffolding, because its own
/// committed rows are the UNCONSTRAINED scan (Values Insertion never rewrites the leaf's
/// own triple patterns to ground terms), not `source`'s output for this row, and the
/// `Values` table is bookkeeping that carries no output of its own either. Only the
/// `Join`'s narrowed result is `source`'s true output.
///
/// This runs once per `Bgp`/`Path` leaf in the substituted pattern, so a query with
/// several leaves sharing bound vars clones each `(Variable, GroundTerm)` pair once per
/// leaf that needs it — see [`SubstitutionRow`]'s doc: that per-leaf fan-out is `Arc`
/// refcount traffic (both types store their text behind `Arc<str>`), not the per-term
/// `String` allocation AGENTS.md's hot-path rule forbids.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "the substituted tree is assembled into `Box<GraphPattern>` child fields, and the \
              lint's size threshold is target-dependent: `GraphPattern` falls under it only on \
              32-bit targets such as wasm32, where the same box is still the field's type"
)]
fn join_leaf_with_values(
    leaf: Box<GraphPattern>,
    leaf_vars: &VarSchema,
    term_row: &[(Variable, purrdf_sparql_algebra::GroundTerm)],
    source: &GraphPattern,
    map: &mut Option<&mut SubstitutionTracking<'_>>,
    memory: &mut CorrelatedMemory<'_>,
) -> Result<Box<GraphPattern>, EvalError> {
    join_selected_values(
        leaf,
        term_row,
        |v| leaf_vars.contains(v),
        source,
        map,
        memory,
    )
}

/// Wrap `node` in `Join(node, Values { .. })` for every variable `expr_free_vars`
/// mentions that is bound in `row.term` **but has no `Expression` constant form**
/// (a blank node or a quoted triple — see [`outer_bindings_for_substitution`]'s
/// doc on why `row.expr` omits them). This is Values Insertion applied to an
/// expression-only occurrence: `substitute_expr` cannot rewrite
/// `Expression::Variable(v)`/`Expression::Bound(v)` into a constant for such a
/// `v` (no SPARQL expression syntax spells a bare blank node or a quoted
/// triple), so instead the enclosing pattern node — `node`, already the
/// recursively-substituted `inner`/`left` a `Filter`/`Extend`/`LeftJoin`/
/// `OrderBy`/`Group` evaluates its expression against — is joined against a
/// one-row `VALUES` table carrying exactly those bindings. The variable then
/// arrives at expression evaluation BOUND, through the ordinary row the
/// expression evaluator already reads for every other bound variable: no new
/// evaluation path, `BOUND`/`sameTerm`/every builtin sees it like any other
/// solution cell.
///
/// A variable already covered by a leaf's own Values Insertion below `node`
/// (or already carried in `row.expr`) is excluded here, so the common
/// IRI/literal case pays no extra join — `substitute_expr`'s direct constant
/// rewrite stays the fast path. Joining a variable the leaf ALSO already
/// binds (to the same term — the parser's scope-conflict check forbids the
/// RHS from rebinding an outer variable) is compatible and therefore
/// harmless if it ever occurs; this function does not attempt to detect that
/// case, only the term-kind one that make it necessary.
///
/// `node` arrives already boxed and, when a [`SubstitutionSourceMap`] is engaged, already
/// mapped to `source` by the caller, `counts_rows: true` — exactly like
/// [`join_leaf_with_values`]'s `leaf`, and for the same reason: when this function DOES add
/// the synthetic `Join`/`Values` wrapper, the wrapper is mapped to that SAME `source`
/// rather than left to inherit from whatever encloses it — see [`SubstitutionSourceMap`]'s
/// doc — and BECOMES the row-counting entry for `source`, demoting `node` (whose own
/// committed rows are pre-narrowing, not `source`'s output for this row) to scaffolding,
/// same as there.
///
/// Same allocation shape as [`join_leaf_with_values`]: this runs once per
/// expression-bearing node that needs a term-only var, and the `(Variable, GroundTerm)`
/// clone at each such site is `Arc` refcount traffic (see [`SubstitutionRow`]'s doc), not
/// a `String` allocation.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "the substituted tree is assembled into `Box<GraphPattern>` child fields, and the \
              lint's size threshold is target-dependent: `GraphPattern` falls under it only on \
              32-bit targets such as wasm32, where the same box is still the field's type"
)]
fn wrap_with_expr_term_only_values(
    node: Box<GraphPattern>,
    free: &FreeVars,
    row: &SubstitutionRow,
    source: &GraphPattern,
    map: &mut Option<&mut SubstitutionTracking<'_>>,
    memory: &mut CorrelatedMemory<'_>,
) -> Result<Box<GraphPattern>, EvalError> {
    join_selected_values(
        node,
        &row.term,
        |v| free.contains(v) && !row.expr.iter().any(|(ev, _)| ev == v),
        source,
        map,
        memory,
    )
}

/// Substitute μ into a property-function call: every value an argument names is
/// written into the call as a constant (an IRI, a literal) or DRIVEN into it by a
/// one-row `VALUES` on its left (a blank node, a quoted triple), so the relation is
/// invoked with that argument BOUND to exactly μ's term.
///
/// A call's argument is an invocation input the relation reads from the row it is
/// driven with (`crate::property_fn_eval`), not a join key: a `VALUES` row joined
/// BESIDE the call, as Values Insertion does for a `Bgp`/`Path` leaf, would leave the
/// relation invoked with the position free — refused by a relation serving only the
/// bound mode, and answered from the relation's whole extent by one serving both.
/// Which values are written and which are driven, and the driving row itself, are
/// `crate::substitute::bind_call_arguments`'s decision — the one the SHACL
/// pre-binding walk makes too — so the two walks cannot diverge on it.
///
/// A stand-alone call that needs a driver becomes `Lateral(VALUES, call)`: the call
/// is then a `Lateral`'s direct right operand, the position the evaluator drives per
/// left row with that row's terms in hand. The call keeps its variable, so its column
/// survives beside the driven value.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "the result is stored as a `Box<GraphPattern>` child field, and the lint's size \
              threshold is target-dependent: `GraphPattern` falls under it only on 32-bit \
              targets such as wasm32, where the same box is still the field's type"
)]
fn bind_row_into_call(
    call: &purrdf_sparql_algebra::PropertyFunctionCall,
    row: &SubstitutionRow,
    source: &GraphPattern,
    map: &mut Option<&mut SubstitutionTracking<'_>>,
    memory: &mut CorrelatedMemory<'_>,
) -> Result<Box<GraphPattern>, EvalError> {
    let mut bound = call
        .clone_with_memory(memory)
        .map_err(|e| correlated_storage_error(memory, e))?;
    let seed =
        crate::substitute::bind_call_arguments_with_memory(&mut bound, &row.term, None, memory)
            .map_err(crate::substitute::GroundFailure::into_eval_error)?;
    let node = boxed_and_mapped(GraphPattern::PropertyFunction(bound), source, map, memory)?;
    match seed {
        Some(seed) => plant_mapped_driver(
            node,
            seed,
            source,
            map,
            |seed, call| GraphPattern::Lateral {
                left: seed.into(),
                right: call.into(),
            },
            memory,
        ),
        None => Ok(node),
    }
}

/// Plant a call's one-row driver `seed` beside `node` — `assemble(seed, node)` builds
/// the node that joins them — mapping every node it adds to `source` exactly as
/// [`join_leaf_with_values`] maps its wrapper: `seed` is scaffolding, and the new
/// node, not `node`, becomes `source`'s row-counting entry, because its output (not
/// `node`'s, which lacks the driven column) is `source`'s true output for this row.
#[allow(
    clippy::unnecessary_box_returns,
    reason = "the result is stored as a `Box<GraphPattern>` child field, and the lint's size \
              threshold is target-dependent: `GraphPattern` falls under it only on 32-bit \
              targets such as wasm32, where the same box is still the field's type"
)]
fn plant_mapped_driver(
    node: Box<GraphPattern>,
    seed: GraphPattern,
    source: &GraphPattern,
    map: &mut Option<&mut SubstitutionTracking<'_>>,
    assemble: impl FnOnce(Box<GraphPattern>, Box<GraphPattern>) -> GraphPattern,
    memory: &mut CorrelatedMemory<'_>,
) -> Result<Box<GraphPattern>, EvalError> {
    demote_to_scaffolding(map, std::ptr::from_ref(node.as_ref()) as usize);
    let seed = boxed_and_mapped_scaffolding(seed, source, map, memory)?;
    boxed_and_mapped(assemble(seed, node), source, map, memory)
}

/// Substitute outer-bound variables in expression positions by replacing
/// `Expression::Variable(v)` with the corresponding constant expression
/// (`row.expr`) — the IRI/literal fast path. A nested `EXISTS`'s inner pattern
/// is owed the FULL row (`row`, not just `row.expr`), so Values Insertion reaches
/// its leaves too — applied when the nested `EXISTS` is evaluated, from the
/// placeholder this walk leaves (see [`Deferral`]), or here, in full, below a
/// `SERVICE`.
///
/// This function alone is NOT total over `Expression::Variable`: a blank-node
/// or quoted-triple binding has no `row.expr` entry (no expression syntax
/// spells one) and so is left as the unresolved `Expression::Variable(v)`
/// here — total coverage for that case is `wrap_with_expr_term_only_values`,
/// applied by `substitute_pattern`'s expression-bearing arms to the pattern
/// node the expression evaluates against, so `v` arrives already bound in the
/// row by the time this leftover `Expression::Variable(v)` is evaluated.
/// `Expression::Bound`, by contrast, IS total here: it only needs to know
/// THAT `v` is bound, which `row.term` (not `row.expr`) answers for every
/// term kind.
fn substitute_expr<const PRESERVE: bool>(
    expr: &Expression,
    row: &SubstitutionRow,
    map: &mut Option<&mut SubstitutionTracking<'_>>,
    defer: &mut Deferral<'_>,
    memory: &mut CorrelatedMemory<'_>,
) -> Result<Expression, EvalError> {
    crate::stack::check("correlated substitution")?;
    #[cfg(test)]
    crate::op_count::bump(crate::op_count::Op::Substituted);
    Ok(match expr {
        Expression::Variable(v) => {
            let source = row
                .expr
                .iter()
                .find(|(bv, _)| bv == v)
                .map_or(expr, |(_, value)| value);
            source
                .clone_with_memory(memory)
                .map_err(|e| correlated_storage_error(memory, e))?
        }
        Expression::Bound(v) if row.term.iter().any(|(bv, _)| bv == v) => Expression::Literal(
            correlated_boolean(true, memory.admission_mut().workspace())?,
        ),
        Expression::Bound(_) | Expression::NamedNode(_) | Expression::Literal(_) => expr
            .clone_with_memory(memory)
            .map_err(|e| correlated_storage_error(memory, e))?,
        Expression::Or(operands) | Expression::And(operands) => {
            let mut copied = Vec::new();
            memory
                .reserve(&mut copied, operands.len())
                .map_err(|e| correlated_storage_error(memory, e))?;
            for operand in operands {
                copied.push(substitute_expr::<PRESERVE>(
                    operand, row, map, defer, memory,
                )?);
            }
            let copied = Chain::try_from(copied).expect("one operand per original chain operand");
            if matches!(expr, Expression::Or(_)) {
                Expression::Or(copied)
            } else {
                Expression::And(copied)
            }
        }
        Expression::Arithmetic(first, steps) => {
            let first = substitute_expr::<PRESERVE>(first, row, map, defer, memory)?;
            let first = correlated_box(first, memory)?;
            let mut copied = Vec::new();
            memory
                .reserve(&mut copied, steps.len())
                .map_err(|e| correlated_storage_error(memory, e))?;
            for (operator, operand) in steps {
                copied.push((
                    *operator,
                    substitute_expr::<PRESERVE>(operand, row, map, defer, memory)?,
                ));
            }
            Expression::Arithmetic(
                first.into(),
                NonEmpty::try_from(copied).expect("one arithmetic step per source step"),
            )
        }
        Expression::Equal(a, b)
        | Expression::SameTerm(a, b)
        | Expression::Greater(a, b)
        | Expression::GreaterOrEqual(a, b)
        | Expression::Less(a, b)
        | Expression::LessOrEqual(a, b) => {
            let a = substitute_expr::<PRESERVE>(a, row, map, defer, memory)?;
            let a = Child::from(correlated_box(a, memory)?);
            let b = substitute_expr::<PRESERVE>(b, row, map, defer, memory)?;
            let b = Child::from(correlated_box(b, memory)?);
            match expr {
                Expression::Equal(_, _) => Expression::Equal(a, b),
                Expression::SameTerm(_, _) => Expression::SameTerm(a, b),
                Expression::Greater(_, _) => Expression::Greater(a, b),
                Expression::GreaterOrEqual(_, _) => Expression::GreaterOrEqual(a, b),
                Expression::Less(_, _) => Expression::Less(a, b),
                Expression::LessOrEqual(_, _) => Expression::LessOrEqual(a, b),
                _ => unreachable!("the outer exhaustive match selected a binary comparison"),
            }
        }
        Expression::UnaryPlus(a) | Expression::UnaryMinus(a) | Expression::Not(a) => {
            let a = substitute_expr::<PRESERVE>(a, row, map, defer, memory)?;
            let a = Child::from(correlated_box(a, memory)?);
            match expr {
                Expression::UnaryPlus(_) => Expression::UnaryPlus(a),
                Expression::UnaryMinus(_) => Expression::UnaryMinus(a),
                Expression::Not(_) => Expression::Not(a),
                _ => unreachable!("the outer exhaustive match selected a unary operator"),
            }
        }
        Expression::If(c, t, e) => {
            let c = substitute_expr::<PRESERVE>(c, row, map, defer, memory)?;
            let c = Child::from(correlated_box(c, memory)?);
            let t = substitute_expr::<PRESERVE>(t, row, map, defer, memory)?;
            let t = Child::from(correlated_box(t, memory)?);
            let e = substitute_expr::<PRESERVE>(e, row, map, defer, memory)?;
            Expression::If(c, t, correlated_box(e, memory)?.into())
        }
        Expression::In(needle, haystack) => {
            let needle = substitute_expr::<PRESERVE>(needle, row, map, defer, memory)?;
            let needle = Child::from(correlated_box(needle, memory)?);
            let items = substitute_expression_list::<PRESERVE>(haystack, row, map, defer, memory)?;
            Expression::In(needle, items.into())
        }
        Expression::Coalesce(items) => Expression::Coalesce(
            substitute_expression_list::<PRESERVE>(items, row, map, defer, memory)?.into(),
        ),
        Expression::FunctionCall(function, args) => Expression::FunctionCall(
            function
                .clone_with_memory(memory)
                .map_err(|e| correlated_storage_error(memory, e))?,
            substitute_expression_list::<PRESERVE>(args, row, map, defer, memory)?.into(),
        ),
        Expression::Exists(body) => {
            let body = match defer.defer(body, row, memory)? {
                Some(placeholder) => placeholder,
                None => substitute_pattern_impl::<PRESERVE>(body, row, map, defer, memory)?,
            };
            Expression::Exists(body.into())
        }
    })
}

/// Build the [`SubstitutionRow`] μ from the outer row's bound variables,
/// materializing each `SolutionTerm` to both a constant `Expression` (when
/// representable — IRI/literal) and a total `GroundTerm` (every term kind).
///
/// Runs once per outer row (this function's sole caller,
/// `crate::binop::eval_correlated`, calls it once per left row before
/// walking the pattern). For an IRI/literal-representable var this builds an
/// owned [`purrdf_sparql_algebra::NamedNode`]/[`purrdf_sparql_algebra::Literal`]
/// (the ONE text materialization from the dataset's interned form — genuinely
/// new text, so genuinely a `String`-shaped cost, not avoidable here) and
/// then clones it a second time into `expr`'s `Expression`: that second clone
/// is an `Arc` refcount bump (see [`SubstitutionRow`]'s doc), not a second
/// text allocation, because `NamedNode`/`Literal` carry their text behind
/// `Arc<str>`.
pub(crate) fn outer_bindings_for_substitution<D: DatasetView + Sync>(
    outer_row: &[Option<SolutionTerm<D::Id>>],
    outer_schema: &VarSchema,
    ctx: &EvalCtx<'_, D>,
) -> Result<SubstitutionRow, EvalError> {
    let workspace = ctx.growth.clone();
    SubstitutionRow::build(&workspace, |expr, term, memory| {
        for (index, variable) in outer_schema.vars().iter().enumerate() {
            let Some(cell) = outer_row[index] else {
                continue;
            };
            let value = ctx
                .scratch
                .try_owned_value_of(ctx.dataset, cell, &workspace, |error| {
                    ctx.workspace.source_error(error)
                })?;
            if let SolutionTerm::Existing(id) = cell {
                ctx.remember_existing_term(&value, id)?;
            }
            let Some(ground) = ground_term_from_term_value_with_memory(&value, memory)? else {
                continue;
            };
            match &ground {
                purrdf_sparql_algebra::GroundTerm::NamedNode(node) => {
                    memory
                        .push(
                            expr,
                            (variable.clone(), Expression::NamedNode(node.clone())),
                        )
                        .map_err(|e| correlated_storage_error(memory, e))?;
                }
                purrdf_sparql_algebra::GroundTerm::Literal(literal) => {
                    memory
                        .push(
                            expr,
                            (variable.clone(), Expression::Literal(literal.clone())),
                        )
                        .map_err(|e| correlated_storage_error(memory, e))?;
                }
                purrdf_sparql_algebra::GroundTerm::BlankNode(_)
                | purrdf_sparql_algebra::GroundTerm::Triple(_) => {}
            }
            memory
                .push(term, (variable.clone(), ground))
                .map_err(|e| correlated_storage_error(memory, e))?;
        }
        Ok(())
    })
}

/// Convert an interned term's dataset-independent value to the algebra's
/// [`purrdf_sparql_algebra::GroundTerm`] — the constant a `VALUES` row cell
/// carries. `None` means `value` has no `GroundTerm` representation; today the
/// only such case is a quoted triple whose predicate is not an IRI (see the
/// `TermValue::Triple` arm below) — the caller,
/// [`outer_bindings_for_substitution`], leaves that variable uninjected rather
/// than treating the whole substitution as failed.
///
/// IRI/literal construction below (`NamedNode::new_unchecked`) stays
/// unconditionally safe: every IRI/datatype IRI reaching this function was
/// already validated when the engine interned it (this function only ever
/// sees a value read back out of `ctx.scratch`), matching
/// `outer_bindings_for_substitution`'s sibling `Expression` construction.
#[cfg(test)]
fn ground_term_from_term_value(value: &TermValue) -> Option<purrdf_sparql_algebra::GroundTerm> {
    let workspace = crate::WorkspaceCapability::resident();
    let mut frame = crate::workspace::LexicalFrame::new(&workspace);
    ground_term_from_term_value_with_memory(
        value,
        &mut purrdf_lex::allocation::Memory::new(&mut frame),
    )
    .expect("resident stored-ground allocation failed")
}

/// Apply a built-in function to its evaluated arguments' values (`None` for an unbound
/// or error argument; a missing/unbound argument is a per-function concern, and most
/// functions are strict and error on it).
///
/// `replace_pattern` is `REPLACE`'s pattern compiled at link time, when its pattern and
/// flags are constants; any other call ignores it.
pub(crate) fn apply_function<D: DatasetView + Sync>(
    function: &Function,
    vals: &[Option<TermValue>],
    ctx: &mut EvalCtx<'_, D>,
    replace_pattern: Option<&crate::xpath_regex::LinkedPattern>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let temporal = if matches!(
        function,
        Function::Year
            | Function::Month
            | Function::Day
            | Function::Hours
            | Function::Minutes
            | Function::Seconds
            | Function::Timezone
            | Function::Tz
            | Function::Adjust
    ) {
        match arg(vals, 0) {
            Some(TermValue::Literal {
                lexical_form,
                datatype,
                ..
            }) if matches!(
                XsdDatatype::from_iri(datatype),
                Some(XsdDatatype::DateTime | XsdDatatype::Date | XsdDatatype::Time)
            ) =>
            {
                parse_owned_xsd(lexical_form, datatype, &ctx.growth)?
            }
            _ => None,
        }
    } else {
        None
    };
    let temporal_value = temporal.as_deref();
    match function {
        // ---- type tests (total: never a type error) -----------------------
        Function::IsIri | Function::IsUri => Ok(Some(intern_boolean(
            ctx,
            matches!(vals.first(), Some(Some(TermValue::Iri(_)))),
        )?)),
        Function::IsBlank => Ok(Some(intern_boolean(
            ctx,
            matches!(vals.first(), Some(Some(TermValue::Blank { .. }))),
        )?)),
        Function::IsLiteral => Ok(Some(intern_boolean(
            ctx,
            matches!(vals.first(), Some(Some(TermValue::Literal { .. }))),
        )?)),
        Function::IsNumeric => {
            let numeric = match arg(vals, 0) {
                Some(TermValue::Literal {
                    lexical_form,
                    datatype,
                    ..
                }) if XsdDatatype::from_iri(datatype).is_some_and(XsdDatatype::is_numeric) => {
                    parse_owned_xsd(lexical_form, datatype, &ctx.growth)?.is_some()
                }
                _ => false,
            };
            Ok(Some(intern_boolean(ctx, numeric)?))
        }
        Function::IsTriple => Ok(Some(intern_boolean(
            ctx,
            matches!(vals.first(), Some(Some(TermValue::Triple { .. }))),
        )?)),

        // ---- term accessors ------------------------------------------------
        Function::Str => match arg(vals, 0) {
            Some(TermValue::Literal { lexical_form, .. }) => {
                Ok(Some(string_term(ctx, lexical_form)?))
            }
            Some(TermValue::Iri(iri)) => Ok(Some(string_term(ctx, iri)?)),
            _ => Ok(None),
        },
        Function::Lang => match arg(vals, 0) {
            Some(TermValue::Literal { language, .. }) => Ok(Some(string_term(
                ctx,
                language.as_deref().unwrap_or_default(),
            )?)),
            _ => Ok(None),
        },
        // RDF 1.2 base-direction accessors/tests.
        Function::LangDir => match arg(vals, 0) {
            Some(TermValue::Literal { direction, .. }) => Ok(Some(string_term(
                ctx,
                direction.map_or("", |d| d.as_str()),
            )?)),
            _ => Ok(None),
        },
        // `hasLANG`/`hasLANGDIR` are total over a bound term: false for any term
        // that is not a language-tagged / directional literal (only an unbound
        // argument yields unbound).
        Function::HasLang => match arg(vals, 0) {
            None => Ok(None),
            Some(TermValue::Literal { language, .. }) => {
                Ok(Some(intern_boolean(ctx, language.is_some())?))
            }
            Some(_) => Ok(Some(intern_boolean(ctx, false)?)),
        },
        Function::HasLangDir => match arg(vals, 0) {
            None => Ok(None),
            Some(TermValue::Literal { direction, .. }) => {
                Ok(Some(intern_boolean(ctx, direction.is_some())?))
            }
            Some(_) => Ok(Some(intern_boolean(ctx, false)?)),
        },
        Function::Datatype => match arg(vals, 0) {
            Some(TermValue::Literal { datatype, .. }) => Ok(Some(iri_term(ctx, datatype)?)),
            _ => Ok(None),
        },

        // ---- string functions ---------------------------------------------
        Function::StrLen => match string_arg(vals, 0) {
            Some((s, _)) => Ok(Some(intern_integer(ctx, s.chars().count() as i64)?)),
            None => Ok(None),
        },
        Function::UCase => map_string(ctx, vals, true),
        Function::LCase => map_string(ctx, vals, false),
        // The string predicates read their arguments as string arguments, never as
        // evaluated terms (so they mint no nested `STR`/`LANG` term), and the compiler
        // gives each its own instruction; no call over evaluated values reaches here.
        Function::Contains
        | Function::StrStarts
        | Function::StrEnds
        | Function::Regex
        | Function::LangMatches => Err(EvalError::internal(
            "a string predicate was applied to evaluated argument values",
        )),
        Function::Concat => eval_concat(ctx, vals),
        Function::SubStr => eval_substr(ctx, vals),
        Function::StrBefore => eval_str_before_after(ctx, vals, true),
        Function::StrAfter => eval_str_before_after(ctx, vals, false),
        Function::Replace => eval_replace(ctx, vals, replace_pattern),

        // ---- term constructors --------------------------------------------
        Function::Iri | Function::Uri => match arg(vals, 0) {
            Some(TermValue::Iri(iri)) => Ok(Some(iri_term(ctx, iri)?)),
            // §17.4.2.8: the string form is a simple literal or `xsd:string`; a tagged
            // string or any other literal is an error.
            Some(TermValue::Literal {
                lexical_form,
                datatype,
                ..
            }) if datatype == XSD_STRING => {
                let resolved = resolve_against_base(
                    ctx.base_iri.as_ref().map(|base| base.value.as_str()),
                    lexical_form,
                    &ctx.growth,
                )?;
                match resolved {
                    Some(value) => ctx.intern_workspace_term(value),
                    None => Ok(None),
                }
            }
            _ => Ok(None),
        },
        Function::StrLang => eval_str_lang(ctx, vals),
        Function::StrLangDir => eval_str_lang_dir(ctx, vals),
        Function::StrDt => eval_str_dt(ctx, vals),
        // BNODE(): always mints a fresh blank node, even called twice in the same
        // solution (contrast BNODE(strExpr) below — SPARQL 1.1 §17.4.2.9).
        Function::BNode if vals.is_empty() => mint_bnode(ctx),
        // BNODE(strExpr): the SAME argument string within the SAME query solution
        // (§17.4.2.9) reuses the previously-minted blank; see `ctx.bnode_memo`'s
        // doc for the row-identity mechanism and its scope.
        // The label is a simple literal or `xsd:string` (§17.4.2.9).
        Function::BNode => {
            let Some(s) = plain_string_arg_ref(vals, 0) else {
                return Ok(None);
            };
            let hash = purrdf_hash::fixed::hash_one(&(ctx.current_row, s));
            if let Some(existing) = ctx.bnode_memo.get_with_hash(hash, |(row, text)| {
                *row == ctx.current_row && text.as_str() == s
            }) {
                return Ok(Some(*existing));
            }
            let Some(term) = mint_bnode(ctx)? else {
                return Ok(None);
            };
            let key = (
                ctx.current_row,
                ctx.growth.authored_text(&format_args!("{s}"))?,
            );
            let _ = ctx.bnode_memo.insert_admitted(key, term, &ctx.growth)?;
            Ok(Some(term))
        }

        // ---- RDF 1.2 triple-term functions --------------------------------
        Function::Triple => eval_triple_ctor(ctx, vals),
        Function::Subject => triple_part(ctx, vals, |s, _, _| s),
        Function::Predicate => triple_part(ctx, vals, |_, p, _| p),
        Function::Object => triple_part(ctx, vals, |_, _, o| o),

        // ---- numeric math functions (ABS/CEIL/FLOOR/ROUND) ----------------
        // All four are strict in one numeric argument; type errors → Ok(None).
        Function::Abs => {
            unary_numeric_fn(ctx, vals, purrdf_xsd::numeric::NumericUnaryOperator::Abs)
        }
        Function::Ceil => {
            unary_numeric_fn(ctx, vals, purrdf_xsd::numeric::NumericUnaryOperator::Ceil)
        }
        Function::Floor => {
            unary_numeric_fn(ctx, vals, purrdf_xsd::numeric::NumericUnaryOperator::Floor)
        }
        Function::Round => {
            unary_numeric_fn(ctx, vals, purrdf_xsd::numeric::NumericUnaryOperator::Round)
        }

        // ---- ENCODE_FOR_URI -----------------------------------------------
        Function::EncodeForUri => match string_arg(vals, 0) {
            Some((text, _)) => {
                let mut frame = crate::workspace::LexicalFrame::new(&ctx.growth);
                let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
                let encoded = purrdf_iri::percent::encode_with_memory(
                    text,
                    purrdf_iri::percent::UNRESERVED,
                    &mut memory,
                )
                .map_err(|error| {
                    memory
                        .admission_mut()
                        .storage_error(error, "percent-encoded scalar")
                })?;
                let lexical_form = match encoded {
                    std::borrow::Cow::Owned(value) => value,
                    std::borrow::Cow::Borrowed(value) => memory.string(value).map_err(|error| {
                        memory
                            .admission_mut()
                            .storage_error(error, "percent result lexical")
                    })?,
                };
                let datatype = memory.string(XSD_STRING).map_err(|error| {
                    memory
                        .admission_mut()
                        .storage_error(error, "percent result datatype")
                })?;
                let mut value = Some(TermValue::Literal {
                    lexical_form,
                    datatype,
                    language: None,
                    direction: None,
                });
                ctx.intern_workspace_term(
                    frame.finish_term(|| value.take().expect("percent producer owns its value"))?,
                )
            }
            None => Ok(None),
        },

        // ---- NOW() --------------------------------------------------------
        Function::Now => Ok(Some(xsd_to_term(ctx, &ctx.now.clone())?)),

        // ---- Date/time component extraction --------------------------------
        Function::Year => match temporal_value {
            Some(XsdValue::DateTime(dt)) => Ok(Some(intern_integer(ctx, dt.year())?)),
            Some(XsdValue::Date(d)) => Ok(Some(intern_integer(ctx, d.year())?)),
            _ => Ok(None),
        },
        Function::Month => match temporal_value {
            Some(XsdValue::DateTime(dt)) => Ok(Some(intern_integer(ctx, i64::from(dt.month()))?)),
            Some(XsdValue::Date(d)) => Ok(Some(intern_integer(ctx, i64::from(d.month()))?)),
            _ => Ok(None),
        },
        Function::Day => match temporal_value {
            Some(XsdValue::DateTime(dt)) => Ok(Some(intern_integer(ctx, i64::from(dt.day()))?)),
            Some(XsdValue::Date(d)) => Ok(Some(intern_integer(ctx, i64::from(d.day()))?)),
            _ => Ok(None),
        },
        Function::Hours => match temporal_value {
            Some(XsdValue::DateTime(dt)) => Ok(Some(intern_integer(ctx, i64::from(dt.hour()))?)),
            Some(XsdValue::Time(t)) => Ok(Some(intern_integer(ctx, i64::from(t.hour()))?)),
            _ => Ok(None),
        },
        Function::Minutes => match temporal_value {
            Some(XsdValue::DateTime(dt)) => Ok(Some(intern_integer(ctx, i64::from(dt.minute()))?)),
            Some(XsdValue::Time(t)) => Ok(Some(intern_integer(ctx, i64::from(t.minute()))?)),
            _ => Ok(None),
        },
        // The seconds field of the argument's own lexical form, as written
        // (`05.500` stays `05.500`). Every argument is an RDF term and so has a
        // lexical form: a computed dateTime is interned as a literal whose lexical
        // form is its canonical text, and that is what is read. The parsed value
        // is not rendered: it has dropped the trailing zeros. A parsed dateTime or
        // time always ends in a seconds field, so the lookup cannot miss.
        Function::Seconds => match (temporal_value, arg(vals, 0)) {
            (
                Some(XsdValue::DateTime(_) | XsdValue::Time(_)),
                Some(TermValue::Literal { lexical_form, .. }),
            ) => purrdf_xsd::temporal::seconds_field_text(lexical_form).map_or(Ok(None), |field| {
                borrowed_xsd_text_to_term(ctx, &field, purrdf_xsd::datatype::XSD_DECIMAL)
            }),
            _ => Ok(None),
        },
        Function::Timezone => match temporal_value {
            Some(XsdValue::DateTime(dt)) => match dt.timezone_minutes() {
                Some(off_min) => displayed_term(
                    ctx,
                    &TimezoneText::Duration(off_min),
                    Some(purrdf_xsd::datatype::XSD_DAY_TIME_DURATION),
                ),
                None => Ok(None), // SPARQL §17.4.5.7: no timezone → error
            },
            Some(XsdValue::Date(d)) => match d.timezone_minutes() {
                Some(off_min) => displayed_term(
                    ctx,
                    &TimezoneText::Duration(off_min),
                    Some(purrdf_xsd::datatype::XSD_DAY_TIME_DURATION),
                ),
                None => Ok(None),
            },
            Some(XsdValue::Time(t)) => match t.timezone_minutes() {
                Some(off_min) => displayed_term(
                    ctx,
                    &TimezoneText::Duration(off_min),
                    Some(purrdf_xsd::datatype::XSD_DAY_TIME_DURATION),
                ),
                None => Ok(None),
            },
            _ => Ok(None),
        },
        Function::Tz => match temporal_value {
            Some(XsdValue::DateTime(dt)) => displayed_term(
                ctx,
                &TimezoneText::Zone(dt.timezone_minutes()),
                Some(XSD_STRING),
            ),
            Some(XsdValue::Date(d)) => displayed_term(
                ctx,
                &TimezoneText::Zone(d.timezone_minutes()),
                Some(XSD_STRING),
            ),
            Some(XsdValue::Time(t)) => displayed_term(
                ctx,
                &TimezoneText::Zone(t.timezone_minutes()),
                Some(XSD_STRING),
            ),
            _ => Ok(None),
        },

        // ---- ADJUST(value, timezone) ----------------------------------------
        // The SPARQL 1.2 Query specification's Functions on Dates and Times
        // table (SEP-0002 "Add Support Durations, Dates, and Times") maps
        // ADJUST onto `fn:adjust-dateTime-to-timezone` / `-date-` / `-time-
        // to-timezone` (XPath and XQuery Functions and Operators §9.6); see
        // `Function::Adjust`'s rustdoc and [`adjust_timezone_arg`] for the
        // exact source trail and the SPARQL empty-sequence encoding. Domain
        // errors from the `purrdf-xsd` call (non-whole-minute or out-of-range
        // ±14:00 timezone) fold into `Ok(None)`, same as every other SPARQL
        // expression error.
        Function::Adjust => {
            let value = temporal_value;
            let timezone = match arg(vals, 1) {
                Some(TermValue::Literal {
                    lexical_form,
                    datatype,
                    ..
                }) if datatype == XSD_STRING && lexical_form.is_empty() => {
                    Some(AdjustTimezone::Remove)
                }
                Some(TermValue::Literal {
                    lexical_form,
                    datatype,
                    ..
                }) if datatype == purrdf_xsd::datatype::XSD_DAY_TIME_DURATION => {
                    parse_owned_xsd(lexical_form, datatype, &ctx.growth)?
                        .as_deref()
                        .and_then(adjust_timezone_arg)
                }
                _ => None,
            }
            .map(AdjustTimezone::into_seconds);
            let (Some(value), Some(tz)) = (value, timezone) else {
                return Ok(None);
            };
            if !numeric_step_admitted(ctx, timezone_adjust_cost(value, tz)) {
                return Ok(None);
            }
            let capability = ctx.growth.clone();
            let mut frame = crate::native_numeric::NumericFrame::new(&capability);
            let adjusted = match value {
                XsdValue::DateTime(dt) => {
                    purrdf_xsd::temporal::adjust_datetime_to_timezone_admitted(
                        dt,
                        tz,
                        &mut |layout| frame.admit(layout),
                    )
                    .map(XsdValue::DateTime)
                }
                XsdValue::Date(d) => {
                    purrdf_xsd::temporal::adjust_date_to_timezone_admitted(d, tz, &mut |layout| {
                        frame.admit(layout)
                    })
                    .map(XsdValue::Date)
                }
                XsdValue::Time(t) => {
                    purrdf_xsd::temporal::adjust_time_to_timezone_admitted(t, tz, &mut |layout| {
                        frame.admit(layout)
                    })
                    .map(XsdValue::Time)
                }
                _ => return Ok(None),
            };
            match adjusted {
                Ok(value) => {
                    let value = frame
                        .finish_value(Ok(value))?
                        .expect("timezone adjustment has no numeric value-space error");
                    governed_xsd_to_term(ctx, &value, value.datatype().iri())
                }
                Err(purrdf_xsd::XsdError::Storage(error)) => {
                    frame.finish_scalar::<()>(Err(error))?;
                    Ok(None)
                }
                Err(_) => Ok(None),
            }
        }

        // ---- hash functions ------------------------------------------------
        //
        // Hash input is borrowed; the existing hexadecimal kernel renders
        // into stack storage before the literal's exact destination is admitted.
        Function::Md5 => match plain_string_arg_ref(vals, 0) {
            Some(s) => {
                let digest = purrdf_hash::md5::Md5::digest(s.as_bytes());
                Ok(Some(digest_term(ctx, &digest)?))
            }
            None => Ok(None),
        },
        Function::Sha1 => match plain_string_arg_ref(vals, 0) {
            Some(s) => {
                let digest = purrdf_hash::sha1::Sha1::digest(s.as_bytes());
                Ok(Some(digest_term(ctx, &digest)?))
            }
            None => Ok(None),
        },
        Function::Sha256 => match plain_string_arg_ref(vals, 0) {
            Some(s) => {
                let digest = purrdf_hash::sha2::Sha256::digest(s.as_bytes());
                Ok(Some(digest_term(ctx, &digest)?))
            }
            None => Ok(None),
        },
        Function::Sha384 => match plain_string_arg_ref(vals, 0) {
            Some(s) => {
                let digest = purrdf_hash::sha2::Sha384::digest(s.as_bytes());
                Ok(Some(digest_term(ctx, &digest)?))
            }
            None => Ok(None),
        },
        Function::Sha512 => match plain_string_arg_ref(vals, 0) {
            Some(s) => {
                let digest = purrdf_hash::sha2::Sha512::digest(s.as_bytes());
                Ok(Some(digest_term(ctx, &digest)?))
            }
            None => Ok(None),
        },

        // SEP-0008 SHA-3 (FIPS 202). Same call convention as SHA1/SHA256: one
        // simple-literal/xsd:string argument in (a tagged string is an error), the lowercase hex digest out,
        // an unbound/ill-typed argument yielding an error (`None`).
        Function::Sha3_224 => match plain_string_arg_ref(vals, 0) {
            Some(s) => {
                let digest = purrdf_hash::sha3::Sha3_224::digest(s.as_bytes());
                Ok(Some(digest_term(ctx, &digest)?))
            }
            None => Ok(None),
        },
        Function::Sha3_256 => match plain_string_arg_ref(vals, 0) {
            Some(s) => {
                let digest = purrdf_hash::sha3::Sha3_256::digest(s.as_bytes());
                Ok(Some(digest_term(ctx, &digest)?))
            }
            None => Ok(None),
        },
        Function::Sha3_384 => match plain_string_arg_ref(vals, 0) {
            Some(s) => {
                let digest = purrdf_hash::sha3::Sha3_384::digest(s.as_bytes());
                Ok(Some(digest_term(ctx, &digest)?))
            }
            None => Ok(None),
        },
        Function::Sha3_512 => match plain_string_arg_ref(vals, 0) {
            Some(s) => {
                let digest = purrdf_hash::sha3::Sha3_512::digest(s.as_bytes());
                Ok(Some(digest_term(ctx, &digest)?))
            }
            None => Ok(None),
        },

        // ---- RAND() --------------------------------------------------------
        Function::Rand => {
            let bits = next_u64(ctx);
            // Map to [0,1) double by using the 52 mantissa bits of IEEE 754.
            // Pattern: set exponent to 1023 (1.0), OR in 52 random bits, subtract 1.0.
            let f = f64::from_bits((bits >> 12) | 0x3FF0_0000_0000_0000) - 1.0;
            Ok(Some(xsd_to_term(ctx, &XsdValue::Double(f))?))
        }

        // ---- UUID() / STRUUID() -------------------------------------------
        Function::Uuid => {
            let (uuid_iri, _) = make_uuid(ctx);
            displayed_term(ctx, &format_args!("urn:uuid:{uuid_iri}"), None)
        }
        Function::StrUuid => {
            let (uuid_str, _) = make_uuid(ctx);
            displayed_term(ctx, &uuid_str, Some(XSD_STRING))
        }

        // ---- extension functions (CLOSED, exhaustive) -----------------------
        // Dispatch on the parse-time-resolved kind; the original call IRI in the
        // node is serialization-only.
        Function::Purrdf(call) => match call.fn_kind {
            PurrdfFn::HeldIn => eval_held_in(vals, ctx),
            // The six `rdf:List` functions (`listLength`, …) — every other
            // extension function is a list function, so this arm is total over
            // the registry.
            list_func => crate::list_fn::dispatch(list_func, vals, ctx),
        },

        // ---- SEP-0009 composite datatypes (CLOSED, spec-fixed) --------------
        // Resolved at parse time by exact IRI match, with the argument count
        // already checked against the function's spec signature, so this is a
        // total dispatch over the fifteen-member registry.
        Function::Cdt(call) => crate::cdt_fn::dispatch(call.fn_kind, vals, ctx),

        // ---- XSD constructor casts (SPARQL 1.1 §17.1) ---------------------
        // An IRI in call position whose IRI is an XSD value-space datatype is the
        // standard cast constructor (`xsd:decimal(?x)`, `xsd:integer(?x)`, …), NOT an
        // unknown custom function. It builds a target-typed literal from the argument's
        // lexical form (an IRI argument casts to `xsd:string`). A lexical form that is
        // not valid for the target type is a SPARQL expression error (`Ok(None)`).
        Function::Custom(iri) => apply_custom(iri.as_str(), vals, ctx),
    }
}

/// A caller-registered function call over its evaluated arguments.
///
/// A caller-injected SHACL-AF function (`sh:SPARQLFunction`) resolved at eval time —
/// the open counterpart of the closed, parse-time `PurrdfFn` set. `ctx.user_functions`
/// is a `Copy` borrow tied to the dataset lifetime, so reading it out does not borrow
/// `ctx`, leaving `&mut ctx` free for the executor. Checked before the XSD-cast path so
/// a function IRI never collides with a datatype IRI. An EMPTY registry resolves
/// nothing, so this falls through exactly as an absent registry used to. The
/// declaration and its bound body come back together: the declaration supplies the
/// parameters the arguments bind to, the bound body is what the call evaluates. A
/// registry that reaches here is bound by construction — `BoundFunctionRegistry` is the
/// only type the evaluator accepts — so there is no unbound case to handle. Every other
/// kind is [`apply_custom_host`]'s.
pub(crate) fn apply_custom<D: DatasetView + Sync>(
    iri: &str,
    vals: &[Option<TermValue>],
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    if let Some((func, body)) = ctx.user_functions.resolve(iri) {
        let result = crate::user_fn::eval_user_function(func, body, iri, vals, ctx)?;
        return Ok(result
            .map(|value| intern(ctx, value))
            .transpose()?
            .flatten());
    }
    apply_custom_host(iri, vals, ctx, None)
}

/// A caller-registered function call that is not SPARQL-bodied, over its evaluated
/// arguments: a native closure, an expression-bodied function, or an XSD constructor
/// cast, probed in that order; an IRI none of them names is unsupported.
///
/// XSD constructor casts (SPARQL 1.1 §17.1): an IRI in call position whose IRI is an
/// XSD value-space datatype is the standard cast constructor (`xsd:decimal(?x)`,
/// `xsd:integer(?x)`, …), NOT an unknown custom function. It builds a target-typed
/// literal from the argument's lexical form (an IRI argument casts to `xsd:string`). A
/// lexical form that is not valid for the target type is a SPARQL expression error
/// (`Ok(None)`).
pub(crate) fn apply_custom_host<D: DatasetView + Sync>(
    iri: &str,
    vals: &[Option<TermValue>],
    ctx: &mut EvalCtx<'_, D>,
    evidence: Option<&mut Option<crate::RowEvidence>>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    // A caller-injected native (host-Rust closure) function, resolved from the same
    // registry's second table. Checked after the SPARQL-bodied path (so a same-registry
    // cross-kind collision can never arise — the registry's collision guard already
    // makes that unrepresentable) and before the XSD-cast fallback, so a function IRI
    // never collides with a datatype IRI.
    if let Some(native) = ctx.user_functions.resolve_native(iri) {
        let result = crate::user_fn::eval_native_function(native, iri, vals, ctx, evidence)?;
        return Ok(result
            .map(|value| ctx.intern_workspace_term(value))
            .transpose()?
            .flatten());
    }
    // A caller-injected DATASET-AWARE (expression-bodied) function — SHACL 1.2 SPARQL
    // Extensions §7.3's "SPARQL engines SHOULD register a function for any SHACL
    // instance of sh:ListParameterExpressionFunction". Unlike the native kind it is
    // handed the query's focus graph and the current call depth (see
    // `crate::user_fn::ExprFnCall`), because its body is a node expression rather than
    // a value-level closure. The registry's collision guard makes a cross-kind IRI
    // unrepresentable, so the three probes are an ordering, not a precedence rule.
    if let Some(expr_fn) = ctx.user_functions.resolve_expr(iri) {
        let result = crate::user_fn::eval_expr_function(expr_fn, iri, vals, ctx)?;
        return Ok(result
            .map(|value| ctx.intern_workspace_term(value))
            .transpose()?
            .flatten());
    }
    if let Some(target) = XsdDatatype::from_iri(iri) {
        return eval_xsd_cast(ctx, target, arg(vals, 0));
    }
    let kind = crate::error::UnsupportedKind::CustomFunction;
    Err(if ctx.growth.is_bounded() {
        crate::NativeDiagnostic::error(
            crate::NativeDiagnosticKind::Unsupported(kind),
            format_args!("custom SPARQL function <{iri}>"),
            &ctx.growth,
        )
    } else {
        EvalError::unsupported_deferred(kind, format!("custom SPARQL function <{iri}>"))
    })
}

/// Evaluate an XSD constructor cast (SPARQL 1.1 §17.5, applying the casting rules of
/// XPath and XQuery Functions and Operators 3.1 §19), returning the target-typed
/// literal in canonical form, or `None` on a type/lexical error.
///
/// A source with a numeric or `xsd:boolean` VALUE (a well-typed literal of a numeric
/// datatype or of `xsd:boolean`) is cast BY VALUE when the target is numeric,
/// `xsd:boolean` or `xsd:string` ([`purrdf_xsd::numeric::numeric_cast_admitted`],
/// [`purrdf_xsd::numeric::prepare_xpath_text`]): `xsd:double("0.1"^^xsd:float)` is the double
/// value of the float `0.1`, which is `0.100000001490116119384765625`, NOT the double
/// nearest the digits `0.1`; `xsd:integer("16777217"^^xsd:float)` is `16777216`; and
/// `xsd:decimal("5.355e1"^^xsd:double)` is the decimal nearest the double's value,
/// although the scientific-notation lexical is not an `xsd:decimal` lexical.
/// Calendar→calendar casts preserve the parsed value's components and timezone through
/// [`purrdf_xsd::temporal::cast_calendar`]; a calendar target refuses any other
/// non-string source.
///
/// A native `xsd:anyURI` value casts to itself or to `xsd:string`, preserving its
/// whitespace collapse. Other source/target pairs admitted by the primitive table
/// use the target's lexical parser; an IRI casts to `xsd:string` directly.
fn eval_xsd_cast<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    target: XsdDatatype,
    source: Option<&TermValue>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let Some(source) = source else {
        return Ok(None);
    };
    // F&O 3.1 §19.3.4: cross-branch casts to a derived string first cast the
    // source VALUE to the primitive string type, then apply the target facets.
    // Reuse the existing governed primitive cast, including numeric canonical
    // rendering and anyURI collapse, rather than reinterpreting source spelling.
    if matches!(target, XsdDatatype::NormalizedString | XsdDatatype::Token)
        && match source {
            TermValue::Iri(_) => true,
            TermValue::Literal {
                datatype,
                language: None,
                direction: None,
                ..
            } => !is_string_row(datatype) && XsdDatatype::from_iri(datatype).is_some(),
            _ => false,
        }
    {
        let Some(primitive) = eval_xsd_cast(ctx, XsdDatatype::String, Some(source))? else {
            return Ok(None);
        };
        let primitive = owned_value_of(ctx, primitive)?;
        return eval_xsd_cast(ctx, target, Some(&primitive));
    }
    // The source-datatype gate: a literal whose datatype has no casting-table row
    // (a non-XSD datatype, a language-tagged string), or a pair the table marks `N`,
    // never reaches a by-value or lexical cast below.
    if !cast_source_admitted(source, target) {
        return Ok(None);
    }
    let (lexical, datatype_iri, source_datatype) = match source {
        TermValue::Literal {
            lexical_form,
            datatype,
            ..
        } => (lexical_form, datatype, XsdDatatype::from_iri(datatype)),
        TermValue::Iri(iri) if target == XsdDatatype::String => {
            return Ok(Some(string_term(ctx, iri)?));
        }
        _ => return Ok(None),
    };
    // A modeled derived string must have a value under its OWN datatype before
    // XPath casting can preprocess its spelling for the target datatype.
    let valid_source = match source_datatype {
        Some(XsdDatatype::NormalizedString) => {
            purrdf_xsd::simple::read_normalized_string(lexical).is_ok()
        }
        Some(XsdDatatype::Token) => purrdf_xsd::simple::read_token(lexical).is_ok(),
        _ => true,
    };
    if !valid_source {
        return Ok(None);
    }
    // F&O 3.1 §19.1.1 casts the URI value, not its uncollapsed RDF spelling.
    if source_datatype == Some(XsdDatatype::AnyUri) && target == XsdDatatype::String {
        let Some(value) = crate::parsed_value::ParsedValue::parse(
            lexical,
            XsdDatatype::AnyUri,
            false,
            &ctx.growth,
        )?
        else {
            return Ok(None);
        };
        return governed_xsd_to_term(ctx, &value, XSD_STRING);
    }
    let parsed_source = match source_datatype {
        Some(datatype) if datatype.is_numeric() || datatype == XsdDatatype::Boolean => {
            let Some(value) =
                crate::parsed_value::ParsedValue::parse(lexical, datatype, false, &ctx.growth)?
            else {
                return Ok(None);
            };
            Some(value)
        }
        _ => None,
    };
    if let Some(value) = parsed_source.filter(|value| is_numeric_or_boolean(value)) {
        if target == XsdDatatype::String {
            // The string is the value's canonical rendering, priced first.
            if !numeric_step_admitted(ctx, numeric_render_cost(&value)) {
                return Ok(None);
            }
            return xpath_value_to_term(ctx, &value);
        }
        if target.is_numeric() || target == XsdDatatype::Boolean {
            // A conversion to a binary format, or a truncation or copy on the tower,
            // is priced before it runs.
            if observes_numeric_cost(ctx) {
                let cost = if matches!(target, XsdDatatype::Double | XsdDatatype::Float) {
                    numeric_to_float_cost(&value)
                } else if target.is_integer_family() {
                    numeric_integral_round_cost(&value)
                } else {
                    numeric_unary_cost(&value)
                };
                if !numeric_step_admitted(ctx, cost) {
                    return Ok(None);
                }
            }
            // A failed cast is an expression error; failed interning is operational.
            let capability = ctx.growth.clone();
            let mut frame = crate::native_numeric::NumericFrame::new(&capability);
            let cast = purrdf_xsd::numeric::numeric_cast_admitted(&value, target, &mut |layout| {
                frame.admit(layout)
            });
            return match frame.finish_cast(cast)? {
                Some(cast) => governed_cast_to_term(ctx, &cast, cast.datatype().iri()),
                None => {
                    ctx.record_expression_error(Some(cast_error_code(&value)));
                    Ok(None)
                }
            };
        }
    }
    // Calendar constructors cast a parsed source value, never its spelling.
    // Parsing the declared source first also refuses ill-typed calendar literals.
    if target.is_calendar() {
        match calendar_cast_source(datatype_iri, source_datatype) {
            CalendarSource::Value(source_datatype) => {
                let Some(source_value) = crate::parsed_value::ParsedValue::parse(
                    lexical,
                    source_datatype,
                    true,
                    &ctx.growth,
                )?
                else {
                    return Ok(None);
                };
                let capability = ctx.growth.clone();
                let mut frame = crate::native_numeric::NumericFrame::new(&capability);
                let cast = purrdf_xsd::temporal::cast_calendar_admitted(
                    &source_value,
                    target,
                    &mut |layout| frame.admit(layout),
                );
                let value = match cast {
                    Ok(Some(value)) => frame
                        .finish_value(Ok(value))?
                        .expect("calendar cast has no numeric value-space error"),
                    Ok(None) => return Ok(None),
                    Err(purrdf_xsd::XsdError::Storage(error)) => {
                        frame.finish_scalar::<()>(Err(error))?;
                        return Ok(None);
                    }
                    Err(_) => return Ok(None),
                };
                return governed_cast_to_term(ctx, &value, target.iri());
            }
            // A string's spelling is what it casts by: the lexical path below.
            CalendarSource::Lexical => {}
            // Numeric, boolean, duration and binary values cannot become calendar
            // values just because their lexical form also spells a calendar value.
            CalendarSource::Refused => return Ok(None),
        }
    }
    if let ValueCast::Cast(cast) = cast_duration_or_binary(ctx, source, target)? {
        return Ok(cast);
    }
    // A string cast to any other type is first normalized by the target's
    // `whiteSpace` facet (XPath F&O 3.1 §19.2): replace for normalizedString,
    // collapse for the other non-string targets, so `xsd:integer(" 12 ")` is 12.
    // A non-string source's lexical
    // form is its own and is read as written.
    // The native anyURI parser already owns its collapse mapping.
    let collapsed = if !matches!(target, XsdDatatype::String | XsdDatatype::AnyUri)
        && is_string_row(datatype_iri)
    {
        let collapsed_view = purrdf_xsd::simple::CollapsedWhitespace(lexical);
        let replaced_view = purrdf_xsd::simple::ReplacedWhitespace(lexical);
        let view: &dyn core::fmt::Display = if target == XsdDatatype::NormalizedString {
            &replaced_view
        } else {
            &collapsed_view
        };
        let length = crate::workspace::display_len(&view)?;
        let allocation = ctx
            .growth
            .charge(u64::try_from(length).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
        let text =
            crate::workspace::format_exact(&view, length, "XSD cast whitespace destination")?;
        // Tuple fields destroy the text before releasing its original grant.
        Some((text, allocation))
    } else {
        None
    };
    let lexical = collapsed
        .as_ref()
        .map_or(lexical.as_str(), |(text, _)| text.as_str());
    // One native parser; malformed lexical and physical refusal stay separate.
    let result =
        match crate::parsed_value::ParsedValue::parse_coded(lexical, target, true, &ctx.growth)? {
            Ok(value)
                if target.is_calendar()
                    || matches!(target, XsdDatatype::NormalizedString | XsdDatatype::Token) =>
            {
                governed_cast_to_term(ctx, &value, target.iri())
            }
            Ok(value) => governed_cast_to_term(ctx, &value, value.datatype().iri()),
            Err(code) => {
                if target.is_numeric() {
                    ctx.record_expression_error(code);
                }
                Ok(None)
            }
        };
    drop(collapsed);
    result
}

/// The XPath F&O error a refused by-value numeric cast of `source` is:
/// `err:FOCA0002` for `NaN` or an infinity, which has no exact value, and
/// `err:FORG0001` for a value outside the target's value space (`xsd:byte` of
/// `300`) — the only two ways [`purrdf_xsd::numeric::numeric_cast_admitted`] refuses a numeric source.
fn cast_error_code(source: &XsdValue) -> purrdf_xsd::ErrorCode {
    let not_finite = match source {
        XsdValue::Float(value) => !value.is_finite(),
        XsdValue::Double(value) => !value.is_finite(),
        _ => false,
    };
    if not_finite {
        purrdf_xsd::ErrorCode::Foca0002
    } else {
        purrdf_xsd::ErrorCode::Forg0001
    }
}

/// Whether `value` lies in the domain [`purrdf_xsd::numeric::numeric_cast_admitted`] casts by value: a number
/// of any numeric datatype, or a boolean.
const fn is_numeric_or_boolean(value: &XsdValue) -> bool {
    matches!(
        value,
        XsdValue::Integer { .. }
            | XsdValue::Decimal(_)
            | XsdValue::Float(_)
            | XsdValue::Double(_)
            | XsdValue::Boolean(_)
    )
}

/// Whether a literal of datatype IRI `datatype` is in the casting table's `str` row:
/// `xsd:string` or a built-in type derived from it.
fn is_string_row(datatype: &str) -> bool {
    datatype == XSD_STRING
        || datatype
            .strip_prefix(purrdf_xsd::datatype::XSD_NS)
            .is_some_and(|local| matches!(xsd_builtin_cast_row(local), Some(CastRow::Str)))
}

/// How a literal of datatype `datatype` casts to a calendar target (XPath F&O 3.1
/// §19.1, the `dT`/`d`/`t`/`g*` columns).
enum CalendarSource {
    /// By the VALUE it holds under this calendar datatype.
    Value(XsdDatatype),
    /// By its lexical form, parsed under the target: the `str` row.
    Lexical,
    /// The table marks the pair `N`.
    Refused,
}

/// [`CalendarSource`] for a literal with datatype IRI `datatype`
/// (`modelled` is its [`XsdDatatype`], when PurRDF models one).
///
/// * A modelled calendar datatype casts by value, and `xsd:string` by its spelling.
/// * The XSD 1.1 built-ins derived from `xsd:string` (`xsd:token`, `xsd:NCName`, …)
///   are the `str` row exactly as a simple literal is, so they cast by spelling too.
/// * `xsd:dateTimeStamp` is `xsd:dateTime` with a REQUIRED timezone (XML Schema 1.1
///   Part 2 §3.4.28): it casts by value as the `dT` row does, and a spelling that
///   lacks the timezone is not a `xsd:dateTimeStamp` value, so it has none to cast.
/// * Everything else — numbers, booleans, durations, binaries, `xsd:anyURI` — the
///   table marks `N`.
fn calendar_cast_source(datatype: &str, modelled: Option<XsdDatatype>) -> CalendarSource {
    match modelled {
        Some(from) if from.is_calendar() => CalendarSource::Value(from),
        Some(XsdDatatype::String | XsdDatatype::NormalizedString | XsdDatatype::Token) => {
            CalendarSource::Lexical
        }
        Some(_) => CalendarSource::Refused,
        None => match datatype.strip_prefix(purrdf_xsd::datatype::XSD_NS) {
            Some(local) if matches!(xsd_builtin_cast_row(local), Some(CastRow::Str)) => {
                CalendarSource::Lexical
            }
            _ => CalendarSource::Refused,
        },
    }
}

/// What [`cast_duration_or_binary`] decided.
enum ValueCast<I> {
    /// The source is not a calendar, duration or binary literal.
    NotApplicable,
    /// The cast's value, or `None` for a cast error.
    Cast(Option<SolutionTerm<I>>),
}

/// The cast of a calendar, duration or binary literal to a target other than a
/// calendar type or `xsd:string`, by VALUE (XPath F&O 3.1 §19.1–§19.3), or
/// [`ValueCast::NotApplicable`] when `source` is not one — the caller's lexical and
/// numeric paths then decide. Calendar targets are
/// [`purrdf_xsd::temporal::cast_calendar`]'s, decided before this runs.
///
/// Such a source is never re-parsed by its lexical form under the target: the value
/// spaces share spellings that mean different values (`"abcd"` is both
/// base64Binary and hexBinary, for three bytes and two) or that the table forbids
/// (`"2020"^^xsd:gYear` is not hexBinary). Instead, `Cast(Some(v))` is the target
/// value the table allows, and `Cast(None)` is a cast error: an ill-typed source,
/// or a pair the table marks `N`.
///
/// * `xsd:duration` and its two subtypes cast among themselves, a subtype keeping
///   only its own component (months, or seconds).
/// * `xsd:hexBinary` and `xsd:base64Binary` cast into each other by their bytes.
/// * A value casts to its own datatype unchanged; every other pair is refused.
#[inline(never)]
fn cast_duration_or_binary<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    source: &TermValue,
    target: XsdDatatype,
) -> Result<ValueCast<D::Id>, EvalError> {
    use XsdDatatype as T;
    let TermValue::Literal {
        lexical_form,
        datatype,
        language: None,
        ..
    } = source
    else {
        return Ok(ValueCast::NotApplicable);
    };
    let Some(from) = T::from_iri(datatype) else {
        return Ok(ValueCast::NotApplicable);
    };
    let in_family = from.is_calendar()
        || matches!(
            from,
            T::Duration
                | T::DayTimeDuration
                | T::YearMonthDuration
                | T::HexBinary
                | T::Base64Binary
        );
    if !in_family || target == T::String || target.is_calendar() {
        return Ok(ValueCast::NotApplicable);
    }
    let Some(value) =
        crate::parsed_value::ParsedValue::parse(lexical_form, from, false, &ctx.growth)?
    else {
        return Ok(ValueCast::Cast(None));
    };
    if from == target {
        return xsd_cast_to_term(ctx, &value).map(|value| ValueCast::Cast(Some(value)));
    }
    let result = match &*value {
        XsdValue::Duration(duration) => {
            let capability = ctx.growth.clone();
            let mut frame = crate::native_numeric::NumericFrame::new(&capability);
            let cast =
                purrdf_xsd::temporal::cast_duration_admitted(duration, target, &mut |layout| {
                    frame.admit(layout)
                });
            match cast {
                Ok(Some(duration)) => {
                    let value = frame
                        .finish_value(Ok(XsdValue::Duration(duration)))?
                        .expect("duration cast has no numeric value-space error");
                    Some(xsd_cast_to_term(ctx, &value)?)
                }
                Ok(None) | Err(purrdf_xsd::XsdError::TypeMismatch { .. }) => None,
                Err(purrdf_xsd::XsdError::Storage(error)) => {
                    frame.finish_scalar::<()>(Err(error))?;
                    None
                }
                Err(_) => None,
            }
        }
        XsdValue::Binary { bytes, .. } if matches!(target, T::HexBinary | T::Base64Binary) => {
            // Both encoders borrow the immutable original parsed bytes. The cast
            // allocates only its admitted final lexical/datatype destination.
            if target == T::Base64Binary {
                borrowed_xsd_text_to_term(ctx, &purrdf_xsd::binary::Base64(bytes), target.iri())?
            } else {
                borrowed_xsd_text_to_term(ctx, &purrdf_hash::hex::Upper(bytes), target.iri())?
            }
        }
        _ => None,
    };
    Ok(ValueCast::Cast(result))
}

/// Whether the casting table (SPARQL §17.5, over XPath F&O §19.1 "Casting from
/// primitive types to primitive types") admits a cast of `source` to a target other
/// than `xsd:string` — the source-datatype gate that runs BEFORE any lexical
/// re-parse, so a literal's lexical form is never reinterpreted under a datatype the
/// table gives no row for.
///
/// * A simple literal (`xsd:string`) is the table's `str` row — `M` for every
///   target, decided by the lexical form.
/// * A numeric or `xsd:boolean` source casts only to a numeric or `xsd:boolean`
///   target (`Y`/`M`); to `xsd:dateTime` and every other non-numeric target the
///   table says `N` (`xsd:gYear(2020)` is an error, not `"2020"^^xsd:gYear`).
/// * A modelled `xsd:anyURI` casts only to itself or `xsd:string` (XPath F&O
///   3.1 §19.1); its spelling is not another primitive's lexical input.
///   An `xsd:anyURI` target likewise admits only URI and string-row sources.
/// * Any other XSD datatype PurRDF models (`xsd:dateTime`, `xsd:date`, the
///   durations, the Gregorian and binary types) casts to no numeric or boolean
///   target (`N`); its casts to the other XSD targets are left to the lexical path.
/// * An XSD 1.1 built-in datatype outside the modelled set is classed by the
///   primitive XPath derives it from: the types derived from `xsd:string`
///   (`xsd:token`, `xsd:NCName`, …) take the `str` row like a simple literal;
///   `xsd:QName` and `xsd:NOTATION` cast to `xsd:string` alone; and the list types
///   cast to no numeric or boolean target, like a modelled non-numeric source.
/// * Every other literal — a language-tagged string, or a datatype that is not an
///   XSD built-in — has no row in the table, so the cast is an error rather than a
///   re-parse of its lexical form (`xsd:double("1.5"^^ex:custom)` is unbound).
///
/// `xsd:string` targets are always admitted (the table's `str` column is `Y` for
/// every row, and the caller copies the lexical form of a source it has no XPath
/// string form for). An IRI source is admitted here and refused by the caller's
/// literal match for every other target (the table's `IRI` row).
#[inline(never)] // Out of the evaluator's frame; see `term_is_nan`.
fn cast_source_admitted(source: &TermValue, target: XsdDatatype) -> bool {
    let TermValue::Literal {
        datatype, language, ..
    } = source
    else {
        return true;
    };
    if target == XsdDatatype::String || datatype == XSD_STRING {
        return true;
    }
    if language.is_some() {
        return false;
    }
    if target == XsdDatatype::AnyUri {
        return datatype == XsdDatatype::AnyUri.iri() || is_string_row(datatype);
    }
    let numeric_target = target.is_numeric() || target == XsdDatatype::Boolean;
    if let Some(from) = XsdDatatype::from_iri(datatype) {
        if matches!(
            from,
            XsdDatatype::String | XsdDatatype::NormalizedString | XsdDatatype::Token
        ) {
            return true;
        }
        if from == XsdDatatype::AnyUri {
            return target == from;
        }
        return (from.is_numeric() || from == XsdDatatype::Boolean) == numeric_target;
    }
    match datatype
        .strip_prefix(purrdf_xsd::datatype::XSD_NS)
        .map(xsd_builtin_cast_row)
    {
        Some(Some(CastRow::Str)) => true,
        Some(Some(CastRow::StringOnly)) => false,
        Some(Some(CastRow::NonNumeric)) => !numeric_target,
        Some(None) | None => false,
    }
}

/// The casting-table row an XSD 1.1 built-in datatype PurRDF does not model as an
/// [`XsdDatatype`] falls under, by the primitive XPath derives it from.
#[derive(Clone, Copy)]
enum CastRow {
    /// Derived from `xsd:string`: the `str` row.
    Str,
    /// `xsd:QName`, `xsd:NOTATION`: rows that cast to `xsd:string` (and
    /// their own type, which no XSD constructor function PurRDF evaluates names) and
    /// to nothing else.
    StringOnly,
    /// Derived from a non-numeric, non-string primitive (or a list type): casts to
    /// no numeric or boolean target.
    NonNumeric,
}

/// [`CastRow`] for the XSD namespace local name `local`, or `None` when `local`
/// names no XSD 1.1 built-in datatype outside the modelled [`XsdDatatype`] set
/// (XML Schema 1.1 Part 2 §3.3–§3.4).
fn xsd_builtin_cast_row(local: &str) -> Option<CastRow> {
    match local {
        "normalizedString" | "token" | "language" | "Name" | "NCName" | "NMTOKEN" | "ID"
        | "IDREF" | "ENTITY" => Some(CastRow::Str),
        "QName" | "NOTATION" => Some(CastRow::StringOnly),
        "NMTOKENS" | "IDREFS" | "ENTITIES" => Some(CastRow::NonNumeric),
        _ => None,
    }
}

/// Cast a numeric-or-boolean [`XsdValue`] to a numeric-or-`xsd:boolean` `target`
/// datatype **by value**, per XPath and XQuery Functions and Operators 3.1 §19.1.2:
///
/// - to `xsd:double`/`xsd:float`: a float widens exactly; a double narrows by one
///   round-to-nearest-even (overflowing to an infinity, underflowing to a signed
///   zero); an integer or decimal is rounded once, straight to the target precision;
///   a boolean is `1` or `0`.
///
///   **Deliberate deviation:** F&O 3.1 §19.1.2.1 words the double-to-float narrowing
///   as truncating the binary mantissa. This cast rounds to nearest, ties to even
///   (the IEEE 754 conversion) instead, because: the result is within half an ulp
///   and unbiased, where truncation is up to a whole ulp off and always toward zero;
///   it is XSD 1.1's `floatingPointRound`, which the lexical path and the
///   decimal/integer-to-float casts already use, so a double and the same number
///   written as a string cast to the same float; it agrees with common SPARQL and
///   XPath engines; and the F&O text is defective in the float subnormal band,
///   where it flushes every value below the smallest normal exponent to zero.
///   The values separating the rules: `1.0000000894069671630859375` gives
///   `1.0000001E0` (truncation `1.0E0`), and `3.4028235677973366e38`, halfway
///   between the largest float and 2^128, gives `INF` (truncation the largest
///   float).
/// - to `xsd:decimal`: an integer or decimal is exact, at any size; a finite float
///   or double is its exact binary value (`0.1E0` is
///   `0.1000000000000000055511151231257827021181583404541015625`), which is the
///   decimal closest to it because the decimal value space is unbounded; `NaN` and
///   the infinities are errors (`err:FOCA0002`).
/// - to `xsd:integer` and its derived types: the value with its fractional part
///   discarded, at any size, an error for `NaN`, the infinities, and a value outside
///   the target's own value space (`xsd:byte` of `128.5` is an error;
///   `xsd:integer` of `1e300` is the exact integer).
/// - to `xsd:boolean`: XPath's numeric effective boolean value (zero or `NaN` is
///   `false`, everything else `true`) — the same rule SPARQL's own effective boolean
///   value uses for numerics ([`effective_boolean_value`]).
///
/// Returns `None` when the source has no numeric/boolean value, the target is not
/// numeric/boolean, or the cast is an error.
///
/// Every rounding above is proven against an exact rational oracle (integer arithmetic
/// on the source's exact value, never a float) over seeded draws and the hard cases —
/// ties, their neighbours, the subnormal band, the largest finite values and the `i128`
/// extremes — in `cast_rounding_tests`.
#[cfg(test)]
fn cast_numeric_value(source: &XsdValue, target: XsdDatatype) -> Option<XsdValue> {
    purrdf_xsd::numeric::numeric_cast_admitted(source, target, &mut |_| Ok(()))
        .ok()
        .flatten()
}

/// `heldIn(reifier, standpoint) -> xsd:boolean` — DIRECT, non-transitive
/// standpoint membership over the already-reasoned dataset.
///
/// The standpoint vocabulary is **caller configuration**, never an engine
/// constant: the `accordingTo`/`sharpens` predicates are domain terms from the
/// caller's ontology (gmeow's, …) read
/// from the caller's data, supplied as a
/// [`crate::eval::StandpointPredicates`] table. Evaluating `heldIn` with **no**
/// configured table is a hard [`EvalError`] — there is no fabricated default.
///
/// The reasoning authority is the entailment lane, not this builtin: it does NOT
/// walk/compute the `sharpens` transitive closure — it relies on the closure being
/// materialized upstream as direct edges. It returns
/// true iff some vantage standpoint `T` of the reifier (the objects of the reifier's
/// `accordingTo` annotations) either equals the queried standpoint or has a
/// direct `(T, sharpens, standpoint)` quad (T is more specific than the
/// queried standpoint, so a claim held in T counts as held in the broader one).
///
/// Three-valued: an unbound argument yields `Ok(None)` (a SPARQL error). An argument
/// absent from the dataset is a well-formed negative answer — `Ok(Some(false))`, not
/// `None`. Missing `accordingTo`/`sharpens` interning simply yields no
/// matches (→ false), which is correct.
fn eval_held_in<D: DatasetView + Sync>(
    vals: &[Option<TermValue>],
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    // The predicate table is mandatory configuration — fail loudly BEFORE looking at
    // the arguments, so a misconfigured deployment cannot get a quietly-wrong answer.
    let Some(predicates) = ctx.standpoint_predicates.clone() else {
        let kind = crate::error::UnsupportedKind::HeldInUnconfigured;
        let message = "heldIn requires a standpoint predicate configuration: supply the \
             ontology's accordingTo/sharpens IRIs via \
             NativeSparqlEngine::with_standpoint_predicates (or \
             EvalCtx::with_standpoint_predicates); there is no built-in default";
        return Err(if ctx.growth.is_bounded() {
            crate::NativeDiagnostic::error(
                crate::NativeDiagnosticKind::Unsupported(kind),
                message,
                &ctx.growth,
            )
        } else {
            EvalError::unsupported_deferred(kind, message)
        });
    };

    // Strict in both args: an unbound/error argument is a SPARQL error (None).
    let (Some(reifier_val), Some(standpoint_val)) = (arg(vals, 0), arg(vals, 1)) else {
        return Ok(None);
    };

    // A term absent from the dataset cannot participate in any quad/annotation, so the
    // function is a clean, well-formed FALSE (not an error).
    let (Some(reifier_id), Some(standpoint_id)) = (
        ctx.dataset
            .term_id_by_value(reifier_val)
            .map_err(|error| ctx.workspace.source_error(error))?,
        ctx.dataset
            .term_id_by_value(standpoint_val)
            .map_err(|error| ctx.workspace.source_error(error))?,
    ) else {
        return Ok(Some(intern_boolean(ctx, false)?));
    };

    let lookup_predicate = |iri: &str| {
        let allocation = ctx
            .growth
            .charge(u64::try_from(iri.len()).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
        let value = crate::WorkspaceTerm::new(
            TermValue::Iri(crate::workspace::string(iri, "standpoint predicate")?),
            allocation,
        );
        ctx.dataset
            .term_id_by_value(&value)
            .map_err(|error| ctx.workspace.source_error(error))
    };
    let according_to_id = lookup_predicate(&predicates.according_to)?;
    let sharpens_id = lookup_predicate(&predicates.sharpens)?;

    // The reifier's vantage standpoint(s): annotation objects under the configured
    // `accordingTo`. If it was never interned, there are no vantage standpoints.
    let held = ctx
        .dataset
        .checked_read(|_| {
            according_to_id.is_some_and(|atid| {
                ctx.dataset
                    .annotations_of_with_graph(reifier_id)
                    .filter(|(pred, _, _)| *pred == atid)
                    .map(|(_, vantage, _)| vantage)
                    .any(|vantage| {
                        // Held directly in the queried standpoint, …
                        vantage == standpoint_id
                    // … or in a standpoint that sharpens (is more specific than) it.
                    || sharpens_id.is_some_and(|spid| {
                        ctx.dataset
                            .quads_for_pattern(
                                Some(vantage),
                                Some(spid),
                                Some(standpoint_id),
                                GraphMatch::Default,
                            )
                            .next()
                            .is_some()
                    })
                    })
            })
        })
        .map_err(|error| ctx.workspace.source_error(error))?;

    Ok(Some(intern_boolean(ctx, held)?))
}

/// The value at argument index `i`, if it was bound (not unbound/error).
pub(crate) fn arg(vals: &[Option<TermValue>], i: usize) -> Option<&TermValue> {
    vals.get(i).and_then(|v| v.as_ref())
}

/// RFC 4647 basic filtering as `LANGMATCHES` applies it: `range` is `*`, or equals
/// `tag` ASCII-case-insensitively, or is a `-`-terminated prefix of it. An empty
/// `tag` or `range` matches nothing, so `*` matches only a non-empty tag (SPARQL 1.1
/// §17.4.3.13, SPARQL 1.2 §17.4.3.11): `LANGMATCHES(LANG("abc"), "*")` is false.
///
/// Compares bytes with `eq_ignore_ascii_case` instead of building three lowercased
/// `String`s per row: `to_ascii_lowercase` only folds `A-Z`, which is exactly the
/// folding `eq_ignore_ascii_case` performs, and non-ASCII bytes pass through both
/// untouched, so the answer is identical with zero allocations.
pub(crate) fn lang_matches(tag: &str, range: &str) -> bool {
    let (t, r) = (tag.as_bytes(), range.as_bytes());
    if t.is_empty() || r.is_empty() {
        return false;
    }
    range == "*"
        || t.eq_ignore_ascii_case(r)
        || (t.len() > r.len() && t[r.len()] == b'-' && t[..r.len()].eq_ignore_ascii_case(r))
}

/// A string argument as the string built-ins read it: its lexical form, language tag
/// and RDF 1.2 base direction.
pub(crate) type StringArg = (String, Option<String>, Option<RdfTextDirection>);

/// A runtime string operand borrowing all text from its original admitted term.
/// Program constants continue to use `StringArg` in the authored program pool.
pub(crate) struct OwnedStringArg {
    value: crate::WorkspaceTerm,
    projection: StringProjection,
}

#[derive(Clone, Copy)]
enum StringProjection {
    String,
    Str,
    Lang,
}

impl std::fmt::Debug for OwnedStringArg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnedStringArg").finish_non_exhaustive()
    }
}

impl OwnedStringArg {
    fn read<D: DatasetView + Sync>(
        ctx: &EvalCtx<'_, D>,
        term: SolutionTerm<D::Id>,
        projection: StringProjection,
    ) -> Result<Option<Self>, EvalError> {
        // Preserve the original fast paths' type refusal BEFORE any payload copy
        // or nested traversal. STR(blank/triple) and LANG(nonliteral) read no
        // component strings and cannot turn a type error into extra I/O.
        let valid = match term {
            SolutionTerm::Existing(id) => ctx
                .dataset
                .with_term(id, |value| match (projection, value) {
                    (StringProjection::String, TermRef::Literal { datatype, .. }) => {
                        ctx.dataset.with_term(datatype, |datatype| match datatype {
                            TermRef::Iri(iri) => is_string_datatype(iri),
                            _ => false,
                        })
                    }
                    (StringProjection::Str, TermRef::Iri(_) | TermRef::Literal { .. })
                    | (StringProjection::Lang, TermRef::Literal { .. }) => Ok(true),
                    _ => Ok(false),
                })
                .map_err(|error| ctx.workspace.source_error(error))?
                .map_err(|error| ctx.workspace.source_error(error))?,
            SolutionTerm::Computed(id) => match (projection, ctx.scratch.computed_value(id)) {
                (StringProjection::String, TermValue::Literal { datatype, .. }) => {
                    is_string_datatype(datatype)
                }
                (StringProjection::Str, TermValue::Iri(_) | TermValue::Literal { .. })
                | (StringProjection::Lang, TermValue::Literal { .. }) => true,
                _ => false,
            },
        };
        if !valid {
            return Ok(None);
        }
        Ok(Some(Self {
            value: owned_value_of(ctx, term)?,
            projection,
        }))
    }

    /// Every slice remains borrowed from this immutable owner. STR and LANG
    /// intentionally return the same plain-string facets as their old fast path.
    pub(crate) fn parts(&self) -> (&str, Option<&str>, Option<RdfTextDirection>) {
        match (self.projection, &*self.value) {
            (
                StringProjection::String,
                TermValue::Literal {
                    lexical_form,
                    language,
                    direction,
                    ..
                },
            ) => (lexical_form, language.as_deref(), *direction),
            (StringProjection::Str, TermValue::Iri(iri)) => (iri, None, None),
            (StringProjection::Str, TermValue::Literal { lexical_form, .. }) => {
                (lexical_form, None, None)
            }
            (StringProjection::Lang, TermValue::Literal { language, .. }) => {
                (language.as_deref().unwrap_or_default(), None, None)
            }
            _ => unreachable!("a runtime string carrier is classified before publication"),
        }
    }
}

fn is_string_datatype(datatype: &str) -> bool {
    datatype == XSD_STRING || datatype == RDF_LANG_STRING || datatype == RDF_DIR_LANG_STRING
}

/// Materialize a transient term through the one native fallible fold/clone home.
pub(crate) fn owned_value_of<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    term: SolutionTerm<D::Id>,
) -> Result<crate::WorkspaceTerm, EvalError> {
    ctx.scratch
        .try_owned_value_of(ctx.dataset, term, &ctx.growth, |error| {
            ctx.workspace.source_error(error)
        })
}

#[inline(never)]
pub(crate) fn string_arg_of_term<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    term: SolutionTerm<D::Id>,
) -> Result<Option<OwnedStringArg>, EvalError> {
    OwnedStringArg::read(ctx, term, StringProjection::String)
}

pub(crate) fn str_lexical_term<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    term: SolutionTerm<D::Id>,
) -> Result<Option<OwnedStringArg>, EvalError> {
    OwnedStringArg::read(ctx, term, StringProjection::Str)
}

pub(crate) fn lang_lexical_term<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    term: SolutionTerm<D::Id>,
) -> Result<Option<OwnedStringArg>, EvalError> {
    OwnedStringArg::read(ctx, term, StringProjection::Lang)
}

/// Extract `(lexical, language)` from a plain/`xsd:string`/`rdf:langString` literal
/// argument. `None` for any other term (a string-function type error).
fn string_arg(vals: &[Option<TermValue>], i: usize) -> Option<(&str, Option<&str>)> {
    string_arg3_ref(vals, i).map(|(lexical, language, _)| (lexical, language))
}

/// Borrow a simple literal or xsd:string lexical form.
fn plain_string_arg_ref(vals: &[Option<TermValue>], i: usize) -> Option<&str> {
    match arg(vals, i)? {
        TermValue::Literal {
            lexical_form,
            datatype,
            ..
        } if datatype == XSD_STRING => Some(lexical_form.as_str()),
        _ => None,
    }
}

/// Borrow a string lexical form and both RDF language facets.
fn string_arg3_ref(
    vals: &[Option<TermValue>],
    i: usize,
) -> Option<(&str, Option<&str>, Option<RdfTextDirection>)> {
    match arg(vals, i)? {
        TermValue::Literal {
            lexical_form,
            datatype,
            language,
            direction,
        } if datatype == XSD_STRING
            || datatype == RDF_LANG_STRING
            || datatype == RDF_DIR_LANG_STRING =>
        {
            Some((lexical_form, language.as_deref(), *direction))
        }
        _ => None,
    }
}

/// Copy a selected borrowed string slice only after its exact lexical and facet
/// capacities have been admitted. Duplicate arena values release that copy's
/// temporary admission immediately.
fn copy_string_result<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    lexical: &str,
    language: Option<&str>,
    direction: Option<RdfTextDirection>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let direction = direction.filter(|_| language.is_some());
    let datatype = match (language, direction) {
        (Some(_), Some(_)) => RDF_DIR_LANG_STRING,
        (Some(_), None) => RDF_LANG_STRING,
        (None, _) => XSD_STRING,
    };
    let bytes = lexical
        .len()
        .checked_add(datatype.len())
        .and_then(|n| n.checked_add(language.map_or(0, str::len)))
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    let admission =
        ctx.admit_computed(u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
    let value = TermValue::Literal {
        lexical_form: crate::workspace::string(lexical, "string result lexical form")?,
        datatype: crate::workspace::string(datatype, "string result datatype")?,
        language: language
            .map(|lang| crate::workspace::string(lang, "string result language"))
            .transpose()?,
        direction,
    };
    ctx.intern_workspace_term(crate::WorkspaceTerm::new(value, admission))
}

/// Apply a pure string transform to a single string argument, preserving its
/// language tag and base direction.
fn map_string<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    vals: &[Option<TermValue>],
    uppercase: bool,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let Some((s, language, direction)) = string_arg3_ref(vals, 0) else {
        return Ok(None);
    };
    let direction = direction.filter(|_| language.is_some());
    let datatype = match (language, direction) {
        (Some(_), Some(_)) => RDF_DIR_LANG_STRING,
        (Some(_), None) => RDF_LANG_STRING,
        (None, _) => XSD_STRING,
    };
    let mut frame = crate::workspace::LexicalFrame::new(&ctx.growth);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
    let lexical_form = if uppercase {
        let length =
            s.chars()
                .flat_map(char::to_uppercase)
                .try_fold(0usize, |length, character| {
                    length
                        .checked_add(character.len_utf8())
                        .ok_or(EvalError::WorkspaceBoundOverflow)
                })?;
        let mut output = String::new();
        memory
            .reserve_string(&mut output, length)
            .map_err(|error| {
                memory
                    .admission_mut()
                    .storage_error(error, "uppercase string output")
            })?;
        for character in s.chars().flat_map(char::to_uppercase) {
            output.push(character);
        }
        output
    } else {
        purrdf_lex::unicode::lowercase_with_memory(s, &mut memory).map_err(|error| {
            memory
                .admission_mut()
                .storage_error(error, "lowercase string output")
        })?
    };
    let datatype = memory.string(datatype).map_err(|error| {
        memory
            .admission_mut()
            .storage_error(error, "case result datatype")
    })?;
    let language = language
        .map(|language| {
            memory.string(language).map_err(|error| {
                memory
                    .admission_mut()
                    .storage_error(error, "case result language")
            })
        })
        .transpose()?;
    let value = memory.admission_mut().finish_term(|| TermValue::Literal {
        lexical_form,
        datatype,
        language,
        direction,
    })?;
    ctx.intern_workspace_term(value)
}

/// `CONCAT(...)`: concatenate string arguments. The result keeps the language tag
/// **and** base direction iff *every* argument shares the same `(lang, dir)` pair;
/// if either facet differs across arguments the result is a plain `xsd:string`.
fn eval_concat<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    vals: &[Option<TermValue>],
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let mut length = 0usize;
    let mut common: Option<(Option<&str>, Option<RdfTextDirection>)> = None;
    let mut consistent = true;
    for value in vals {
        let Some(TermValue::Literal {
            lexical_form,
            datatype,
            language,
            direction,
        }) = value
        else {
            return Ok(None);
        };
        if datatype != XSD_STRING && datatype != RDF_LANG_STRING && datatype != RDF_DIR_LANG_STRING
        {
            return Ok(None);
        }
        length = length
            .checked_add(lexical_form.len())
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        let lang = language.as_deref();
        let dir = *direction;
        match &common {
            None => common = Some((lang, dir)),
            Some((cl, cd)) if *cl == lang && *cd == dir => {}
            Some(_) => consistent = false,
        }
    }
    let (language, direction) = if consistent {
        common.unwrap_or((None, None))
    } else {
        (None, None)
    };
    let direction = direction.filter(|_| language.is_some());
    let datatype = match (language, direction) {
        (Some(_), Some(_)) => RDF_DIR_LANG_STRING,
        (Some(_), None) => RDF_LANG_STRING,
        (None, _) => XSD_STRING,
    };
    let bytes = length
        .checked_add(datatype.len())
        .and_then(|n| n.checked_add(language.map_or(0, str::len)))
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    let admission =
        ctx.admit_computed(u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
    let mut out = String::new();
    out.try_reserve_exact(length)
        .map_err(|_| EvalError::AllocationFailed {
            construct: "CONCAT output",
        })?;
    for value in vals.iter().flatten() {
        if let TermValue::Literal { lexical_form, .. } = value {
            out.push_str(lexical_form);
        }
    }
    let datatype = crate::workspace::string(datatype, "CONCAT datatype")?;
    let language = language
        .map(|lang| crate::workspace::string(lang, "CONCAT language"))
        .transpose()?;
    ctx.intern_workspace_term(crate::WorkspaceTerm::new(
        TermValue::Literal {
            lexical_form: out,
            datatype,
            language,
            direction,
        },
        admission,
    ))
}

/// `SUBSTR(str, start[, length])`: XPath F&O `fn:substring` over SPARQL's
/// `xsd:integer` arguments (§17.4.3.3). The result is the characters at the 1-based
/// positions `p` with `start <= p` and, when a length is given, `p < start + length`,
/// so a start at or below zero eats into the length rather than being moved to one:
/// `SUBSTR("12345", 0, 3)` is `"12"`. The result keeps the source's language tag and
/// base direction.
///
/// A length that is supplied but unbound (or an error) is an error, not an omitted
/// length; a non-integer start or length is an error. The bounds are computed without
/// overflow over the integers' whole range.
fn eval_substr<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    vals: &[Option<TermValue>],
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let Some((s, lang, dir)) = string_arg3_ref(vals, 0) else {
        return Ok(None);
    };
    let Some(start) = xsd_integer_of_admitted(arg(vals, 1), &ctx.growth)? else {
        return Ok(None);
    };
    let end = match vals.get(2) {
        None => None,
        Some(length) => {
            let Some(length) = xsd_integer_of_admitted(length.as_ref(), &ctx.growth)? else {
                return Ok(None);
            };
            // Saturating is exact here: the sum overflows only when both operands
            // have the same sign, and then the saturated end lies past every position
            // a string has (upwards) or before the first one (downwards), as the true
            // end does.
            Some(start.saturating_add(length))
        }
    };
    copy_string_result(ctx, substring(s, start, end), lang, dir)
}

/// The characters of `s` at the 1-based positions `p` with `start <= p` and, when
/// `end` is given, `p < end`.
fn substring(s: &str, start: i128, end: Option<i128>) -> &str {
    let first = start.max(1);
    // `first - 1` is non-negative; a position past `usize` is past the string.
    let skip = usize::try_from(first - 1).unwrap_or(usize::MAX);
    let from = s
        .char_indices()
        .nth(skip)
        .map_or(s.len(), |(offset, _)| offset);
    let rest = &s[from..];
    let to = match end {
        None => rest.len(),
        Some(end) if end <= first => 0,
        // `end > first >= 1`, so `end - first` neither overflows nor is negative.
        Some(end) => {
            let take = usize::try_from(end - first).unwrap_or(usize::MAX);
            rest.char_indices()
                .nth(take)
                .map_or(rest.len(), |(offset, _)| offset)
        }
    };
    &rest[..to]
}

/// SPARQL 1.1 §17.4.1.1 "argument compatibility", with RDF 1.2's base direction as
/// a facet of the language tag: whether a string operand with facets
/// `(arg1_lang, arg1_dir)` may be searched for one with `(arg2_lang, arg2_dir)`.
///
/// Compatible when `arg2` is simple/`xsd:string` (whatever `arg1` is), or when both
/// carry the *same* language tag (compared case-insensitively, RFC 4646) **and** the
/// same base direction (both none, or both `ltr`, or both `rtl`). NOT compatible when
/// `arg1` is simple/`xsd:string` and `arg2` is tagged — a plain string cannot be
/// searched for a language-tagged pattern — nor when the tags or directions differ.
/// `CONTAINS`, `STRSTARTS`, `STRENDS`, `STRBEFORE` and `STRAFTER` are an error
/// (unbound) over an incompatible pair.
pub(crate) fn args_compatible(
    arg1_lang: Option<&str>,
    arg1_dir: Option<RdfTextDirection>,
    arg2_lang: Option<&str>,
    arg2_dir: Option<RdfTextDirection>,
) -> bool {
    match (arg1_lang, arg2_lang) {
        (_, None) => true,
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b) && arg1_dir == arg2_dir,
        (None, Some(_)) => false,
    }
}

/// `STRBEFORE`/`STRAFTER(haystack, needle)`.
fn eval_str_before_after<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    vals: &[Option<TermValue>],
    before: bool,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let (Some((h, lang, dir)), Some((n, needle_lang, needle_dir))) =
        (string_arg3_ref(vals, 0), string_arg3_ref(vals, 1))
    else {
        return Ok(None);
    };
    // §17.4.1.1: the needle must be argument-compatible with the haystack, or
    // the call is a type error (unbound) — e.g. a `@cy`-tagged needle can never
    // match an untagged or `@en`-tagged haystack, nor an `@en--ltr` one an
    // `@en--rtl` haystack.
    if !args_compatible(lang, dir, needle_lang, needle_dir) {
        return Ok(None);
    }
    // An empty needle matches at the start: STRBEFORE → "", STRAFTER → the haystack.
    let result = match h.find(n) {
        Some(idx) => {
            if before {
                &h[..idx]
            } else {
                &h[idx + n.len()..]
            }
        }
        // No match → empty (typed xsd:string, no language).
        None => return Ok(Some(string_term(ctx, "")?)),
    };
    copy_string_result(ctx, result, lang, dir)
}

/// `REPLACE(str, pattern, replacement[, flags])` via the regex engine.
///
/// The text is any string literal, and the result keeps its language tag and base
/// direction. The pattern, the replacement and the flags are simple literals
/// (§17.4.3.15): a tagged one is an error, and so is a supplied flags argument that
/// is unbound, an error or not a string — only an omitted one means no flags.
///
/// `linked` is the pattern the call's constant pattern and flags compiled to at link
/// time; without one the pattern is compiled (or found) in the per-query cache.
fn eval_replace<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    vals: &[Option<TermValue>],
    linked: Option<&crate::xpath_regex::LinkedPattern>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let Some((s, lang, dir)) = string_arg3_ref(vals, 0) else {
        return Ok(None);
    };
    let (Some(pattern), Some(replacement)) =
        (plain_string_arg_ref(vals, 1), plain_string_arg_ref(vals, 2))
    else {
        return Ok(None);
    };
    let flags = match vals.get(3) {
        None => "",
        Some(_) => {
            let Some(flags) = plain_string_arg_ref(vals, 3) else {
                return Ok(None);
            };
            flags
        }
    };
    let compiled = crate::xpath_regex::resolve(ctx, pattern, flags, linked)?;
    let Some(compiled) = compiled else {
        return Ok(None);
    };
    // The `q` bit and XPath F&O 3.1 §5.6.2's replacement syntax both live
    // inside `replace_all`, so this call site cannot drop either. A malformed
    // replacement is F&O [`err:FORX0004`], which SPARQL 1.1 §17.4.3.15 makes a
    // type error: the expression is left unbound, never aborts the query.
    let Some(replaced) = compiled.replace_literal(s, replacement, lang, dir, &ctx.growth)? else {
        return Ok(None);
    };
    ctx.intern_workspace_term(replaced)
}

/// The original resident compatibility compiler, retained only as a test oracle.
/// Production REGEX/REPLACE use the one admitted native program through
/// `xpath_regex::resolve`; this helper never participates in a bounded query.
#[cfg(test)]
pub(crate) fn build_regex(
    pattern: &str,
    flags: &str,
) -> Option<purrdf_core::xsd_regex::CompiledPattern> {
    purrdf_core::xsd_regex::compile(pattern, flags).ok()
}

/// The language-tag grammar every runtime tag constructor in this module is
/// held to, and it is the SAME profile the SPARQL parser holds a literal `@tag`
/// written in query text to (`purrdf_sparql_algebra`'s `LANGTAG_PROFILE`), the
/// RDF codec readers hold a parsed tag to, and `RdfLiteral::validate_components`
/// holds a tag entering an `RdfDataset` to.
///
/// One profile across all four doors is the point. `STRLANG`/`STRLANGDIR` build
/// a tag at RUNTIME out of a computed string, so the parser's gate cannot see
/// them, and the term they build is interned into the evaluator's bump arena
/// ([`crate::scratch::ScratchInterner`]) rather than an `RdfDatasetBuilder`, so
/// the IR kernel's gate cannot see them either. Without this call a `SELECT`
/// would serialize `"x"@en us` — which no SPARQL-results reader can parse back —
/// while the identical tag in a `CONSTRUCT` template was refused, because that
/// path does route through the validated dataset builder.
const LANGTAG_PROFILE: purrdf_iri::langtag::Profile =
    purrdf_iri::langtag::Profile::ConcreteSyntaxLangtagBounded;

/// Is `lang` a language tag the workspace's one grammar accepts?
///
/// # Case
///
/// Called on the tag **as the query wrote it**, before `identity_fold`.
/// That is not a coin-flip: under [`LANGTAG_PROFILE`] every production is
/// defined over case-insensitive character classes (`ALPHA` is `[a-zA-Z]`, the
/// terminal's later subtags are `[a-zA-Z0-9]`) and the only other rule is a
/// subtag LENGTH bound, which ASCII case-folding cannot change. So the accept
/// set is identical either side of the fold and `en-US` passes; gating first
/// merely lets a refusal quote what the user typed. `the_gate_is_case_blind`
/// proves the two orders agree over the whole valid corpus.
fn well_formed_langtag(lang: &str) -> bool {
    purrdf_iri::langtag::is_well_formed_with(lang, LANGTAG_PROFILE)
}

fn language_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    lexical: &str,
    language: &str,
    direction: Option<RdfTextDirection>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let mut frame = crate::workspace::LexicalFrame::new(&ctx.growth);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
    let language =
        purrdf_iri::langtag::identity_fold_with_memory(language, &mut memory).map_err(|error| {
            memory
                .admission_mut()
                .storage_error(error, "language identity fold")
        })?;
    let lexical_form = memory.string(lexical).map_err(|error| {
        memory
            .admission_mut()
            .storage_error(error, "language literal lexical")
    })?;
    let datatype = memory
        .string(if direction.is_some() {
            RDF_DIR_LANG_STRING
        } else {
            RDF_LANG_STRING
        })
        .map_err(|error| {
            memory
                .admission_mut()
                .storage_error(error, "language literal datatype")
        })?;
    let mut value = Some(TermValue::Literal {
        lexical_form,
        datatype,
        language: Some(language),
        direction,
    });
    ctx.intern_workspace_term(
        frame.finish_term(|| value.take().expect("language producer owns its value"))?,
    )
}

/// `STRLANG(lexical, lang)`.
///
/// # Failure mode
///
/// A malformed language tag leaves the expression **unbound** (`Ok(None)`), not
/// a hard `Err`. SPARQL 1.1 §17.4.2.5 makes `STRLANG` "an error" when its
/// arguments are not as required, and §17.2's evaluation rules turn an
/// expression error into an unbound result — a dropped `FILTER` row or an
/// unbound `BIND` — rather than an aborted query. That is also this function's
/// own established convention for every other refusal it already makes: a
/// non-`xsd:string` lexical argument and an empty tag both `return Ok(None)`
/// here, and `build_regex`'s contract above spells the same reasoning out.
fn eval_str_lang<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    vals: &[Option<TermValue>],
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    // §17.4.2.5: the lexical-form argument must be a simple/`xsd:string` literal
    // — one that ALREADY carries a language tag (or RDF 1.2 base direction) is a
    // type error, not silently re-tagged.
    // Both arguments are simple literals (§17.4.2.4): a tagged tag is an error too.
    let (Some(lex), Some(lang)) = (plain_string_arg_ref(vals, 0), plain_string_arg_ref(vals, 1))
    else {
        return Ok(None);
    };
    if lang.is_empty() {
        return Ok(None); // an empty language tag is not a valid rdf:langString
    }
    if !well_formed_langtag(lang) {
        return Ok(None); // not a language tag at all — see `well_formed_langtag`
    }
    language_term(ctx, lex, lang, None)
}

/// `STRLANGDIR(lexical, lang, dir)` — RDF 1.2 directional-language-string
/// constructor. `ltr`/`rtl` (case-sensitive) yield an `rdf:dirLangString`; any
/// other direction, including an empty one, errors.
///
/// The language half is held to [`LANGTAG_PROFILE`] exactly as [`eval_str_lang`]
/// holds it, and refuses the same way — unbound, not a query abort. A direction
/// does not make a non-tag into a tag: `"en us"--ltr` is as unreadable as
/// `"en us"` on its own.
fn eval_str_lang_dir<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    vals: &[Option<TermValue>],
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    // Like `STRLANG`, the lexical form must carry no tag of its own: re-tagging an
    // already tagged string would silently discard its language and direction.
    // The language and direction are simple literals too.
    let (Some(lex), Some(lang), Some(dir)) = (
        plain_string_arg_ref(vals, 0),
        plain_string_arg_ref(vals, 1),
        plain_string_arg_ref(vals, 2),
    ) else {
        return Ok(None);
    };
    if lang.is_empty() {
        return Ok(None); // a directional language string needs a language
    }
    if !well_formed_langtag(lang) {
        return Ok(None); // not a language tag at all — see `well_formed_langtag`
    }
    // The base direction must be exactly `ltr`/`rtl` (case-sensitive); anything
    // else, including an empty string, is a type error (unbound).
    let Some(direction) = RdfTextDirection::from_str_token(dir) else {
        return Ok(None);
    };
    language_term(ctx, lex, lang, Some(direction))
}

/// `STRDT(lexical, datatypeIri)`.
///
/// # Failure mode
///
/// Identical to [`eval_str_lang`]'s and for the same reason: SPARQL 1.1 §17.2
/// turns an expression error into an **unbound** result, not an aborted query,
/// and §17.4.2.4 makes an out-of-domain argument an error. Every refusal below
/// is therefore `Ok(None)`, matching the two `return Ok(None)` arms this
/// function already had for a non-`xsd:string` lexical form and a non-IRI
/// datatype argument.
///
/// # Shape
///
/// `STRDT` names the datatype but supplies no language tag and no base
/// direction, so the literal it is about to mint is exactly the components
/// `(datatype, None, None)` — and some datatypes have no such literal.
/// `rdf:langString` is the standing example: RDF 1.2 Concepts §3.3 says a
/// literal with that datatype *has* a language tag, so `STRDT("x",
/// rdf:langString)` describes a term that is not an RDF literal at all.
///
/// The rule is not restated here. [`RdfLiteral::validate_components`] is the
/// kernel's single decision on whether a datatype/language/direction triple is
/// a literal, and it is the same call the `RdfDatasetBuilder` makes on the
/// CONSTRUCT path — which is why, before this gate, `CONSTRUCT` refused
/// `STRDT("x", rdf:langString)` with `rdf-ir-literal-shape` while the identical
/// `SELECT` printed `"x"^^rdf:langString` into TSV that PurRDF's own N-Triples
/// reader then rejects. Asking the kernel rather than transcribing its list
/// also means the set of tag-requiring datatypes is defined in exactly one
/// place: widen it there and `STRDT` follows.
///
/// This gate is deliberately narrow. `STRDT` is a general-purpose constructor;
/// it still mints `xsd:integer`, `xsd:string`, and wholly unknown datatype IRIs
/// with any lexical form, because `validate_components` judges literal SHAPE
/// and never datatype lexical validity (`STRDT("x", xsd:integer)` is an
/// ill-typed literal, which RDF and SPARQL both permit as a term).
fn eval_str_dt<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    vals: &[Option<TermValue>],
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    // §17.4.2.4: the lexical-form argument must be a simple/`xsd:string` literal
    // — a language-tagged (or RDF 1.2 direction-tagged) argument is a type error.
    let Some(lex) = plain_string_arg_ref(vals, 0) else {
        return Ok(None);
    };
    let Some(TermValue::Iri(dt)) = arg(vals, 1) else {
        return Ok(None);
    };
    // No tag, no direction: ask the kernel whether that shape is a literal.
    if RdfLiteral::validate_components(dt, None, None).is_err() {
        return Ok(None);
    }
    Ok(Some(typed_term(ctx, lex, dt)?))
}

/// `TRIPLE(s, p, o)` — RDF 1.2 triple-term constructor.
fn eval_triple_ctor<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    vals: &[Option<TermValue>],
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let subject = arg(vals, 0)
        .map(|value| ctx.growth.clone_term(value))
        .transpose()?;
    let predicate = arg(vals, 1)
        .map(|value| ctx.growth.clone_term(value))
        .transpose()?;
    let object = arg(vals, 2)
        .map(|value| ctx.growth.clone_term(value))
        .transpose()?;
    let triple = triple_value_admitted(subject, predicate, object, &ctx.growth)?;
    triple
        .map(|value| ctx.intern_workspace_term(value))
        .transpose()
        .map(Option::flatten)
}

/// The triple term `TRIPLE(s, p, o)` builds from its operands' values, uninterned: unbound
/// when an operand is. A triple term's subject must be an IRI or blank node and its
/// predicate an IRI. Under RDF 1.2 a triple term may nest only in *object* position, so
/// a triple term (or literal) in the subject/predicate slot is a type error, as is a
/// literal predicate — all of which yield an unbound result.
#[cfg(test)]
pub(crate) fn triple_value(
    s: Option<TermValue>,
    p: Option<TermValue>,
    o: Option<TermValue>,
) -> Option<TermValue> {
    let (Some(s), Some(p), Some(o)) = (s, p, o) else {
        return None;
    };
    if !matches!(s, TermValue::Iri(_) | TermValue::Blank { .. }) || !matches!(p, TermValue::Iri(_))
    {
        return None;
    }
    Some(TermValue::Triple {
        s: TermBox::new(s),
        p: TermBox::new(p),
        o: TermBox::new(o),
    })
}

/// Assemble the actual nested constructor from already admitted native operands.
/// Ownership is transferred only after all three fallible boxes exist. The new
/// payload grant covers the exact moved strings/child boxes and the three new
/// native boxes while the original operand grants still cover those operands.
pub(crate) fn triple_value_admitted(
    s: Option<crate::WorkspaceTerm>,
    p: Option<crate::WorkspaceTerm>,
    o: Option<crate::WorkspaceTerm>,
    workspace: &crate::WorkspaceCapability,
) -> Result<Option<crate::WorkspaceTerm>, EvalError> {
    let (Some(s), Some(p), Some(o)) = (s, p, o) else {
        return Ok(None);
    };
    if !matches!(&*s, TermValue::Iri(_) | TermValue::Blank { .. })
        || !matches!(&*p, TermValue::Iri(_))
    {
        return Ok(None);
    }
    crate::WorkspaceTerm::triple(s, p, o, workspace).map(Some)
}

/// Extract a component of a triple term (`SUBJECT`/`PREDICATE`/`OBJECT`).
fn triple_part<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    vals: &[Option<TermValue>],
    pick: impl for<'a> Fn(&'a TermValue, &'a TermValue, &'a TermValue) -> &'a TermValue,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    match arg(vals, 0) {
        Some(TermValue::Triple { s, p, o }) => {
            let part = ctx.growth.clone_term(pick(s, p, o))?;
            ctx.intern_workspace_term(part)
        }
        _ => Ok(None),
    }
}

/// Convert a computed [`XsdValue`] back into an interned [`SolutionTerm`] using the
/// typed-literal form of a computed result ([`xsd_workspace_value`]). The datatype IRI
/// comes from `v.datatype().iri()`.
pub(crate) fn xsd_to_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    v: &XsdValue,
) -> Result<SolutionTerm<D::Id>, EvalError> {
    let value = xsd_workspace_value(v, &ctx.growth, v.datatype().iri())?;
    ctx.intern_workspace_term(value)?
        .ok_or(EvalError::WorkspaceBoundOverflow)
}

/// [`xsd_to_term`] for the value a cast or constructor converted: its XSD 1.1
/// canonical form, never the form of a computed result.
fn xsd_cast_to_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    v: &XsdValue,
) -> Result<SolutionTerm<D::Id>, EvalError> {
    let value = render_xsd_workspace_value(v, &ctx.growth, v.datatype().iri(), false)?;
    ctx.intern_workspace_term(value)?
        .ok_or(EvalError::WorkspaceBoundOverflow)
}

/// One producer for expressions and aggregate results. A decimal an operator, a
/// function or an aggregate COMPUTED is spelled with a point and a fractional digit
/// (`4.0`); the specifications leave a computed literal's lexical form to the
/// processor, and the SPARQL Query examples spell them so. Borrowed native
/// inputs and render groups remain owned until the final literal is admitted.
pub(crate) fn xsd_workspace_value(
    value: &XsdValue,
    workspace: &crate::WorkspaceCapability,
    datatype: &str,
) -> Result<crate::WorkspaceTerm, EvalError> {
    render_xsd_workspace_value(value, workspace, datatype, true)
}

/// [`xsd_workspace_value`], with a decimal's point required only when `computed`.
fn render_xsd_workspace_value(
    value: &XsdValue,
    workspace: &crate::WorkspaceCapability,
    datatype: &str,
    computed: bool,
) -> Result<crate::WorkspaceTerm, EvalError> {
    let mut frame = crate::native_numeric::NumericFrame::new(workspace);
    let prepared = if computed {
        purrdf_xsd::numeric::prepare_computed_numeric_text(value, &mut |layout| frame.admit(layout))
    } else {
        purrdf_xsd::numeric::prepare_numeric_text(value, &mut |layout| frame.admit(layout))
    };
    match frame.finish_text(prepared)? {
        Some(text) => numeric_text_value(text, datatype, workspace),
        None => {
            let mut frame = crate::native_numeric::NumericFrame::new(workspace);
            let prepared = purrdf_xsd::temporal::prepare_calendar_text(value, &mut |layout| {
                frame.admit(layout)
            });
            if let Some(text) = frame.finish_calendar_text(prepared)? {
                return workspace.literal(text, datatype);
            }
            if let XsdValue::Duration(duration) = value {
                let mut frame = crate::native_numeric::NumericFrame::new(workspace);
                let prepared =
                    purrdf_xsd::temporal::prepare_duration_text(duration, &mut |layout| {
                        frame.admit(layout)
                    });
                let text = frame.finish_duration_text(prepared)?;
                return workspace.literal(text, datatype);
            }
            let text = purrdf_xsd::value::canonical_non_numeric(value)
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            workspace.literal(text, datatype)
        }
    }
}

fn borrowed_xsd_text_to_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    text: &impl core::fmt::Display,
    datatype: &str,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let value = ctx.growth.literal(text, datatype)?;
    ctx.intern_workspace_term(value)
}

/// Final lexical output consumes its original producer grant on interning.
fn numeric_text_to_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    text: crate::native_numeric::NumericText,
    datatype: &str,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let value = numeric_text_value(text, datatype, &ctx.growth)?;
    ctx.intern_workspace_term(value)
}

/// The exact writer owns its admitted groups; destination sizing precedes
/// allocation, and the returned immutable literal keeps its final payload grant.
fn numeric_text_value(
    text: crate::native_numeric::NumericText,
    datatype: &str,
    workspace: &crate::WorkspaceCapability,
) -> Result<crate::WorkspaceTerm, EvalError> {
    std::alloc::Layout::array::<u8>(text.len()).map_err(|_| EvalError::WorkspaceBoundOverflow)?;
    std::alloc::Layout::array::<u8>(datatype.len())
        .map_err(|_| EvalError::WorkspaceBoundOverflow)?;
    let bytes = text
        .len()
        .checked_add(datatype.len())
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    let admission =
        workspace.charge(u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
    let mut lexical = String::new();
    lexical
        .try_reserve_exact(text.len())
        .map_err(|_| EvalError::AllocationFailed {
            construct: "numeric lexical destination",
        })?;
    text.write_to(&mut lexical)?;
    drop(text);
    let value = TermValue::Literal {
        lexical_form: lexical,
        datatype: crate::workspace::string(datatype, "numeric literal datatype")?,
        language: None,
        direction: None,
    };
    Ok(crate::WorkspaceTerm::new(value, admission))
}

fn xpath_value_to_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    value: &XsdValue,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let capability = ctx.growth.clone();
    let mut frame = crate::native_numeric::NumericFrame::new(&capability);
    let prepared =
        purrdf_xsd::numeric::prepare_xpath_text(value, &mut |layout| frame.admit(layout));
    let Some(text) = frame.finish_text(prepared)? else {
        return Ok(None);
    };
    numeric_text_to_term(ctx, text, XSD_STRING)
}

/// SPARQL's three-valued `||` over two effective boolean values (`None` is an
/// error): `true` if either is `true`, `false` if both are `false`, an error
/// otherwise (§17.2).
pub(crate) const fn kleene_or(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

/// SPARQL's three-valued `&&` over two effective boolean values (`None` is an
/// error): `false` if either is `false`, `true` if both are `true`, an error
/// otherwise (§17.2).
pub(crate) const fn kleene_and(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

/// Apply one binary arithmetic operator to two evaluated operand terms — one step of
/// an [`Expression::Arithmetic`] chain, which is the left fold of its binary operators
/// over its operands, evaluated left to right, every operand whether or not an earlier
/// step raised an expression error. An expression error (`None`) in any operand or
/// step makes every later step, and the chain, an error. Each step is what the binary
/// node does: resolve both to XSD values and call the operator, returning
/// `None` — SPARQL's expression error, NOT a hard error — for an operand with no
/// XSD value and for overflow, division by zero or a type mismatch.
pub(crate) fn arithmetic_step<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    op: ArithmeticOperator,
    ta: SolutionTerm<D::Id>,
    tb: SolutionTerm<D::Id>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let (Some(xa), Some(xb)) = (xsd_of_term(ctx, ta)?, xsd_of_term(ctx, tb)?) else {
        return Ok(None);
    };
    if observes_numeric_cost(ctx) {
        let cost = match op {
            ArithmeticOperator::Add => numeric_cost(&xa, &xb, CostOp::Add),
            ArithmeticOperator::Subtract => temporal_subtract_cost(&xa, &xb),
            ArithmeticOperator::Multiply => numeric_cost(&xa, &xb, CostOp::Mul),
            ArithmeticOperator::Divide => numeric_cost(&xa, &xb, CostOp::Div(ctx.division)),
        };
        if !numeric_step_admitted(ctx, cost) {
            return Ok(None);
        }
    }
    let operation = match op {
        ArithmeticOperator::Add => purrdf_xsd::numeric::NumericBinaryOperator::Add,
        ArithmeticOperator::Subtract => purrdf_xsd::numeric::NumericBinaryOperator::Subtract,
        ArithmeticOperator::Multiply => purrdf_xsd::numeric::NumericBinaryOperator::Multiply,
        ArithmeticOperator::Divide => purrdf_xsd::numeric::NumericBinaryOperator::Divide,
    };
    let capability = ctx.growth.clone();
    let mut frame = crate::native_numeric::NumericFrame::new(&capability);
    let computed =
        purrdf_xsd::ops::value_binary_admitted(&xa, &xb, operation, ctx.division, &mut |layout| {
            frame.admit(layout)
        });
    match frame.finish_value(computed)? {
        Ok(result) => governed_xsd_to_term(ctx, &result, result.datatype().iri()),
        Err(code) => {
            ctx.record_expression_error(code);
            Ok(None)
        }
    }
}

/// Logical pricing is observable through a governor (including stop-only), an
/// ordered worker journal, or a test charge trace. Actual allocations still
/// go through their admitted workspace frame without a logical observer.
#[inline]
pub(crate) fn observes_numeric_cost<D: DatasetView + Sync>(ctx: &EvalCtx<'_, D>) -> bool {
    #[cfg(test)]
    if crate::vm::charge_trace::is_recording() {
        return true;
    }
    ctx.governor_state().is_some() || ctx.exact_deferral.is_some()
}

/// Charge `cost` for one exact-tower step of an expression before it runs; on a
/// trip, record it in the expression barrier and answer `false`, so the expression
/// is unbound and its operator reports the truncation. A zero cost (machine-word
/// operands) is admitted without touching the governor.
#[inline]
pub(crate) fn numeric_step_admitted<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    cost: purrdf_xsd::exact::Cost,
) -> bool {
    cost == purrdf_xsd::exact::Cost::ZERO || charge_numeric_step(ctx, cost)
}

/// [`numeric_step_admitted`]'s charge. Out of line and cold: the expression
/// evaluator recurses through its callers, and the charge's temporaries must not
/// enlarge their frames.
#[cold]
#[inline(never)]
fn charge_numeric_step<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    cost: purrdf_xsd::exact::Cost,
) -> bool {
    match ctx.charge_exact_numeric(cost) {
        Ok(()) => true,
        Err(tripped) => {
            ctx.record_barrier(tripped);
            false
        }
    }
}

/// [`xsd_to_term`] for a computed value, charging its canonical rendering first when
/// it is past the bounded variants ([`numeric_render_cost`]): the text a value of
/// short coefficient and vast scale becomes is paid for before it is written.
/// `None` when the governor refused it.
pub(crate) fn governed_xsd_to_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    value: &XsdValue,
    datatype: &str,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    governed_term(ctx, value, datatype, true)
}

/// [`governed_xsd_to_term`] for a value a cast or constructor converted, or an
/// operator passed through unchanged: its XSD 1.1 canonical form.
fn governed_cast_to_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    value: &XsdValue,
    datatype: &str,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    governed_term(ctx, value, datatype, false)
}

fn governed_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    value: &XsdValue,
    datatype: &str,
    computed: bool,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    if observes_numeric_cost(ctx) {
        let price = if computed {
            computed_numeric_render_cost(value)
        } else {
            numeric_render_cost(value)
        };
        if !numeric_step_admitted(ctx, price) {
            return Ok(None);
        }
    }
    let value = render_xsd_workspace_value(value, &ctx.growth, datatype, computed)?;
    ctx.intern_workspace_term(value)?
        .ok_or(EvalError::WorkspaceBoundOverflow)
        .map(Some)
}

/// A unary numeric operator (`+` / `-`) over its evaluated operand: resolve it to an XSD
/// value, call `op`, and return `None` on any error.
pub(crate) fn unary_numeric_term<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    operand: Option<SolutionTerm<D::Id>>,
    op: purrdf_xsd::numeric::NumericUnaryOperator,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let Some(operand) = operand else {
        return Ok(None);
    };
    let Some(value) = xsd_of_term(ctx, operand)? else {
        return Ok(None);
    };
    // Unary plus is the identity (XPath `op:numeric-unary-plus`): the operand
    // itself, so its spelling is kept (a stored `4.0` stays `4.0`, a computed
    // `1.5 + 2.5` stays `4.0`, `+"4"^^xsd:decimal` stays `4`) and, doing no work,
    // it costs nothing. A non-numeric operand is still a type error.
    if op == purrdf_xsd::numeric::NumericUnaryOperator::Plus {
        return Ok(value.is_numeric().then_some(operand));
    }
    apply_unary_numeric(ctx, &value, op)
}

/// Apply a unary numeric function from the `vals` pre-evaluated argument list.
/// Argument 0 must be a numeric literal; type errors → `Ok(None)`.
fn unary_numeric_fn<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    vals: &[Option<TermValue>],
    op: purrdf_xsd::numeric::NumericUnaryOperator,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let Some(TermValue::Literal {
        lexical_form,
        datatype,
        ..
    }) = arg(vals, 0)
    else {
        return Ok(None);
    };
    let Some(value) = parse_owned_xsd(lexical_form, datatype, &ctx.growth)? else {
        return Ok(None);
    };
    apply_unary_numeric(ctx, &value, op)
}

fn apply_unary_numeric<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
    value: &crate::parsed_value::ParsedValue,
    op: purrdf_xsd::numeric::NumericUnaryOperator,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    if observes_numeric_cost(ctx) {
        use purrdf_xsd::numeric::NumericUnaryOperator::{Ceil, Floor, Round};
        let cost = if matches!(op, Ceil | Floor | Round) {
            numeric_integral_round_cost(value)
        } else {
            numeric_unary_cost(value)
        };
        if !numeric_step_admitted(ctx, cost) {
            return Ok(None);
        }
    }
    let capability = ctx.growth.clone();
    let mut frame = crate::native_numeric::NumericFrame::new(&capability);
    let computed =
        purrdf_xsd::numeric::numeric_unary_admitted(value, op, &mut |layout| frame.admit(layout));
    match frame.finish_value(computed)? {
        Ok(value) => governed_xsd_to_term(ctx, &value, value.datatype().iri()),
        Err(code) => {
            ctx.record_expression_error(code);
            Ok(None)
        }
    }
}

// ---------------------------------------------------------------------------
// Helper functions for ENCODE_FOR_URI, the hash builtins, date/time component
// extraction, NOW, RAND, and UUID/STRUUID
// ---------------------------------------------------------------------------

/// The next draw of the context's `SplitMix64` generator
/// ([`purrdf_hash::mix::splitmix64_next`] over `rng_state` as its counter).
const fn next_u64<D: DatasetView + Sync>(ctx: &mut EvalCtx<'_, D>) -> u64 {
    purrdf_hash::mix::splitmix64_next(&mut ctx.rng_state)
}

/// Mint a fresh blank node (`BNODE()`/`BNODE(strExpr)`'s cache-miss path).
/// Honors the context's deterministic [`EvalCtx::bnode_mint_prefix`], like every
/// other mint drawing on `bnode_counter`; the shared mint skips existing scoped
/// identities while preserving the ordinary `bnode{n}` bytes when unoccupied.
fn mint_bnode<D: DatasetView + Sync>(
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<SolutionTerm<D::Id>>, EvalError> {
    let Some(label) = ctx.try_mint_blank_text("bnode")? else {
        return Ok(None);
    };
    let value = ctx.growth.blank(label.as_str(), BlankScope::DEFAULT)?;
    ctx.intern_workspace_term(value)
}

/// Resolve `reference` for the `IRI()`/`URI()` built-in (SPARQL 1.1 §17.4.2.6):
/// an already-absolute reference (has an RFC-3986 scheme) is returned unchanged;
/// a relative reference is resolved against `base` (the query's effective base
/// IRI). Returns `None` when `reference` is relative and there is no base (or
/// either string fails to parse as an IRI/IRI-reference) — a SPARQL expression
/// error, matching every other malformed-argument built-in in this module.
fn resolve_against_base(
    base: Option<&str>,
    reference: &str,
    workspace: &crate::WorkspaceCapability,
) -> Result<Option<crate::WorkspaceTerm>, EvalError> {
    use purrdf_iri::IriReadError;
    let mut frame = crate::workspace::LexicalFrame::new(workspace);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
    let parsed = purrdf_iri::parse_with_memory(reference, &mut memory);
    let resolved = match parsed {
        Ok(iri) if iri.has_scheme() => Some(iri),
        Ok(iri) => {
            memory.release_string(iri.into_text()).map_err(|error| {
                memory
                    .admission_mut()
                    .storage_error(error, "IRI reference release")
            })?;
            None
        }
        Err(IriReadError::Lexical(error)) => {
            let bytes = memory.admitted_bytes();
            drop(error);
            memory.release_bytes(bytes).map_err(|error| {
                memory
                    .admission_mut()
                    .storage_error(error, "IRI recognition release")
            })?;
            None
        }
        Err(IriReadError::Storage(error)) => {
            return Err(frame.storage_error(error, "IRI reference"));
        }
    };
    let resolved = if let Some(iri) = resolved {
        iri
    } else {
        let Some(base) = base else {
            return Ok(None);
        };
        let base = match purrdf_iri::parse_with_memory(base, &mut memory) {
            Ok(base) => base,
            Err(IriReadError::Lexical(_)) => return Ok(None),
            Err(IriReadError::Storage(error)) => return Err(frame.storage_error(error, "IRI base")),
        };
        let result = base.resolve_with_memory(reference, &mut memory);
        memory.release_string(base.into_text()).map_err(|error| {
            memory
                .admission_mut()
                .storage_error(error, "IRI base release")
        })?;
        match result {
            Ok(result) => result,
            Err(IriReadError::Lexical(_)) => return Ok(None),
            Err(IriReadError::Storage(error)) => {
                return Err(frame.storage_error(error, "IRI resolution"));
            }
        }
    };
    let mut value = Some(TermValue::Iri(resolved.into_text()));
    Ok(Some(frame.finish_term(|| {
        value.take().expect("IRI producer owns its value")
    })?))
}

enum TimezoneText {
    Duration(i64),
    Zone(Option<i64>),
}
impl core::fmt::Display for TimezoneText {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match *self {
            Self::Duration(0) => formatter.write_str("PT0S"),
            Self::Duration(offset) => {
                if offset < 0 {
                    formatter.write_str("-")?;
                }
                formatter.write_str("PT")?;
                let minutes = offset.unsigned_abs();
                if minutes / 60 != 0 {
                    write!(formatter, "{}H", minutes / 60)?;
                }
                if minutes % 60 != 0 {
                    write!(formatter, "{}M", minutes % 60)?;
                }
                Ok(())
            }
            Self::Zone(None) => Ok(()),
            Self::Zone(Some(0)) => formatter.write_str("Z"),
            Self::Zone(Some(offset)) => write!(
                formatter,
                "{}{:02}:{:02}",
                if offset < 0 { '-' } else { '+' },
                offset.unsigned_abs() / 60,
                offset.unsigned_abs() % 60
            ),
        }
    }
}

/// A validated `ADJUST` second argument, pre-conversion to the `Option<i64>`
/// (seconds) shape `purrdf_xsd::temporal::adjust_*_to_timezone` expects. See
/// [`adjust_timezone_arg`].
enum AdjustTimezone {
    /// The empty-simple-literal `""` case: remove the timezone.
    Remove,
    /// A `dayTimeDuration`-valued shift/attach offset, in whole seconds.
    Offset(i64),
}

impl AdjustTimezone {
    /// Convert to the `Option<i64>` shape the `purrdf-xsd` adjust functions take.
    fn into_seconds(self) -> Option<i64> {
        match self {
            Self::Remove => None,
            Self::Offset(secs) => Some(secs),
        }
    }
}

/// Resolve `ADJUST`'s second argument to an [`AdjustTimezone`]. Returns `None`
/// for anything that is not a valid SPARQL `ADJUST` timezone argument — a type
/// error the caller folds into `Ok(None)`, same as every other
/// malformed-argument built-in in this module.
///
/// `fn:adjust-*-to-timezone` (XPath and XQuery Functions and Operators §9.6)
/// types `$timezone` as `xs:dayTimeDuration?`; an *empty sequence* there means
/// "remove the timezone". SPARQL has no empty-sequence value, so the SEP-0002
/// `ADJUST()` surface has no literal that types as "absent". Every known
/// SEP-0002 implementation (Apache Jena's `E_AdjustToTimezone` /
/// `XSDFuncOp.adjustToTimezone`) resolves this the same way: the empty simple
/// literal `""` stands in for the empty sequence, since it is the one
/// zero-information SPARQL value with no other meaning as a timezone. This
/// function mirrors that resolution.
///
/// A non-empty duration must be a **value-level** `dayTimeDuration` — `months()`
/// must be `0` (an `xsd:duration`/`xsd:yearMonthDuration` operand with a nonzero
/// month component is a type error) — and `seconds()` must be an exact whole
/// number of seconds (a fractional-second duration is a type error; the
/// whole-minute and ±14:00 domain checks happen inside the `purrdf-xsd` call).
fn adjust_timezone_arg(v: &XsdValue) -> Option<AdjustTimezone> {
    match v {
        XsdValue::String(s) if s.is_empty() => Some(AdjustTimezone::Remove),
        XsdValue::Duration(dur) => {
            if dur.months() != 0 {
                return None;
            }
            let seconds = dur.seconds_ref();
            if !seconds.is_integer() {
                return None; // non-integer seconds: not a whole-minute timezone
            }
            seconds
                .unscaled()
                .to_i128()
                .ok()
                .and_then(|seconds| i64::try_from(seconds).ok())
                .map(AdjustTimezone::Offset)
        }
        _ => None,
    }
}

struct UuidText([u8; 36]);
impl core::ops::Deref for UuidText {
    type Target = str;
    fn deref(&self) -> &str {
        core::str::from_utf8(&self.0).expect("UUID hexadecimal is ASCII")
    }
}
impl core::fmt::Display for UuidText {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(self)
    }
}

/// Mint a version-4 UUID from the PRNG state and return it as a
/// lowercase-hyphenated `8-4-4-4-12` string (without any `urn:uuid:` prefix).
fn make_uuid<D: DatasetView + Sync>(ctx: &mut EvalCtx<'_, D>) -> (UuidText, [u8; 16]) {
    let hi = next_u64(ctx);
    let lo = next_u64(ctx);
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&hi.to_be_bytes());
    bytes[8..].copy_from_slice(&lo.to_be_bytes());
    // Set version 4 (bits 76–79 of octet 6): top nibble = 4.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    // Set variant bits (RFC 4122 §4.1.1): top 2 bits of octet 8 = 10.
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    // One rendering pass for all 16 bytes, then slice the 32-character result at
    // the RFC 4122 group boundaries. `hex::encode` emits exactly two characters
    // per byte, so byte *b* occupies characters `2b..2b+2` and every group
    // boundary is a character index: 8, 12, 16, 20. Every character is ASCII, so
    // the byte slices are also character slices.
    let mut hex = [0_u8; 32];
    let hex = purrdf_hash::hex::encode_to_slice(&bytes, &mut hex)
        .expect("UUID's exact hexadecimal destination");
    let mut output = [0_u8; 36];
    let mut offset = 0;
    for (ordinal, part) in [
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..],
    ]
    .into_iter()
    .enumerate()
    {
        if ordinal != 0 {
            output[offset] = b'-';
            offset += 1;
        }
        output[offset..offset + part.len()].copy_from_slice(part.as_bytes());
        offset += part.len();
    }
    let uuid = UuidText(output);
    (uuid, bytes)
}

#[cfg(test)]
mod cast_rounding_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::eval;
    use purrdf_core::TermBox;
    use purrdf_core::{RdfDataset, RdfDatasetBuilder};
    use purrdf_sparql_algebra::{Chain, Child, NonEmpty};
    use purrdf_sparql_algebra::{Literal, NamedNode};

    #[test]
    fn retained_annotation_scratch_charges_at_pruning_and_reconciles_before_resume() {
        use purrdf_core::AnnotationRangeWorkspace;

        let dataset = RdfDatasetBuilder::new().freeze().expect("empty source");
        for ceiling in [u64::MAX, 127] {
            let options = crate::QueryGovernors::METERED.with_max_scratch_bytes(ceiling);
            let direct_state = Arc::new(crate::governor::GovernorState::new(&options));
            let retained_state = Arc::new(crate::governor::GovernorState::new(&options));
            let mut direct = EvalCtx::new(dataset.as_ref()).with_governors(direct_state.clone());
            let mut retained =
                EvalCtx::new(dataset.as_ref()).with_governors(retained_state.clone());
            let memory = AnnotationRangeMemory::retained(&retained);
            for text in [
                "first computed lexical value",
                "second computed lexical value",
            ] {
                let value = TermValue::simple_literal(text);
                direct.scratch.intern(dataset.as_ref(), value.clone());
                retained.scratch.intern(dataset.as_ref(), value);
                let growth = retained.scratch.uncharged_growth();
                {
                    let _read = memory.begin_read(&mut retained);
                    // A source read without numeric pruning has no compute charge.
                }
                assert_eq!(retained.scratch.uncharged_growth(), growth);
                assert_eq!(retained_state.evidence(), direct_state.evidence());
                let expected = direct.charge_exact_numeric(purrdf_xsd::exact::Cost::new(0, 128));
                let actual = {
                    let _read = memory.begin_read(&mut retained);
                    memory.admit_transient(128)
                };
                assert_eq!(actual, expected.is_ok());
                assert_eq!(retained_state.evidence(), direct_state.evidence());
                assert_eq!(
                    retained.scratch.uncharged_growth(),
                    direct.scratch.uncharged_growth()
                );
                if !actual {
                    assert!(memory.take_failure().is_none());
                    assert_eq!(retained.expression_barrier.observed(), expected.err());
                    break;
                }
                {
                    let _read = memory.begin_read(&mut retained);
                    assert!(memory.admit_transient(128));
                }
                assert!(
                    direct
                        .charge_exact_numeric(purrdf_xsd::exact::Cost::new(0, 128))
                        .is_ok()
                );
                assert_eq!(retained_state.evidence(), direct_state.evidence());
            }
        }
    }

    #[derive(Clone, Debug)]
    struct BlockFault;

    impl std::fmt::Display for BlockFault {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("injected term-block read failure")
        }
    }

    impl std::error::Error for BlockFault {}

    /// A resident neighbour with one operational read refused on demand.
    struct FaultView {
        inner: Arc<RdfDataset>,
        refused: Option<purrdf_core::TermId>,
        refuse_reverse: bool,
        failed: std::sync::atomic::AtomicBool,
    }

    impl DatasetView for FaultView {
        type Id = purrdf_core::TermId;
        type ReadError = BlockFault;
        type TermGuard<'a>
            = TermRef<'a>
        where
            Self: 'a;
        type ProbePlan = ();

        fn read_error(&self) -> Option<BlockFault> {
            self.failed
                .load(std::sync::atomic::Ordering::Relaxed)
                .then_some(BlockFault)
        }

        fn resolve(&self, id: Self::Id) -> Result<TermRef<'_>, BlockFault> {
            if self.refused == Some(id) {
                self.failed
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                Err(BlockFault)
            } else {
                Ok(self.inner.as_ref().resolve(id))
            }
        }

        fn term_id_by_value(&self, value: &TermValue) -> Result<Option<Self::Id>, BlockFault> {
            if self.refuse_reverse {
                self.failed
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                Err(BlockFault)
            } else {
                Ok(self.inner.as_ref().term_id_by_value(value))
            }
        }

        fn quads(&self) -> impl Iterator<Item = purrdf_core::QuadIds> + '_ {
            self.inner.quads()
        }

        fn capabilities(&self) -> purrdf_core::RdfStoreCapabilities {
            self.inner.capabilities()
        }

        fn probe_plan(&self, _s: bool, _p: bool, _o: bool, _g: GraphMatch) {}

        fn quads_for_pattern_with_plan(
            &self,
            _plan: &(),
            s: Option<Self::Id>,
            p: Option<Self::Id>,
            o: Option<Self::Id>,
            g: GraphMatch,
        ) -> impl Iterator<Item = purrdf_core::QuadIds> + '_ {
            self.inner.quads_for_pattern(s, p, o, g)
        }

        fn term_count(&self) -> u64 {
            self.inner.term_count()
        }
    }

    #[test]
    fn node_entry_releases_local_slice_cap_on_latched_source_failure() {
        let view = FaultView {
            inner: RdfDatasetBuilder::new().freeze().expect("empty dataset"),
            refused: None,
            refuse_reverse: false,
            failed: std::sync::atomic::AtomicBool::new(true),
        };
        let slice = GraphPattern::Slice {
            inner: Child::new(GraphPattern::empty_bgp()),
            start: 0,
            length: Some(1),
        };
        let mut ctx = EvalCtx::new(&view);
        assert!(eval_evaluated(&slice, &mut ctx).is_err());
        assert!(ctx.cap_pushdown.is_none());
    }

    #[test]
    fn operational_expression_reads_fail_instead_of_becoming_unbound() {
        let mut builder = RdfDatasetBuilder::new();
        let integer = builder
            .intern_literal(RdfLiteral::typed("7", purrdf_xsd::datatype::XSD_INTEGER))
            .unwrap();
        let datatype = builder
            .intern_iri(purrdf_xsd::datatype::XSD_INTEGER)
            .unwrap();
        let ordinary = builder.intern_iri("https://example.org/ordinary").unwrap();
        let mut view = FaultView {
            inner: builder.freeze().unwrap(),
            refused: None,
            refuse_reverse: false,
            failed: std::sync::atomic::AtomicBool::new(false),
        };
        let value = SolutionTerm::Existing(integer);
        assert!(
            xsd_of_term(&mut EvalCtx::new(&view), value)
                .unwrap()
                .is_some()
        );
        assert!(
            xsd_of_term(&mut EvalCtx::new(&view), SolutionTerm::Existing(ordinary))
                .unwrap()
                .is_none()
        );
        view.refused = Some(datatype);
        let error = xsd_of_term(&mut EvalCtx::new(&view), value).unwrap_err();
        assert!(matches!(error, EvalError::SourceRead(_)));
        assert_eq!(error.diagnostic_code(), Some("native-sparql-source-read"));
        view.refused = None;
        view.refuse_reverse = true;
        let error = intern_integer(&mut EvalCtx::new(&view), 9).unwrap_err();
        assert!(matches!(error, EvalError::SourceRead(_)));
        let error = mint_bnode(&mut EvalCtx::new(&view)).unwrap_err();
        assert!(matches!(error, EvalError::SourceRead(_)));
        assert_eq!(error.diagnostic_code(), Some("native-sparql-source-read"));
        // Neither failure was inserted into either cache as a successful missing term.
        assert!(view.read_error().is_some());
    }

    fn empty_ds() -> Arc<RdfDataset> {
        RdfDatasetBuilder::new().freeze().expect("freeze")
    }

    fn lit(value: &str) -> Expression {
        Expression::Literal(Literal::new_simple(value))
    }
    fn typed_lit(value: &str, dt: &str) -> Expression {
        Expression::Literal(Literal::new_typed(value, NamedNode::new_unchecked(dt)))
    }
    fn iri(iri: &str) -> Expression {
        Expression::NamedNode(NamedNode::new_unchecked(iri))
    }

    /// Evaluate a constant expression (empty solution) and return the EBV.
    fn ebv(ds: &RdfDataset, expr: &Expression) -> Option<bool> {
        let mut ctx = EvalCtx::new(ds);
        let schema = VarSchema::default();
        eval_ebv(expr, &[], &schema, &mut ctx).expect("eval")
    }

    /// Evaluate a constant expression to a string lexical form, if it is a literal.
    fn lex(ds: &RdfDataset, expr: &Expression) -> Option<String> {
        let mut ctx = EvalCtx::new(ds);
        let schema = VarSchema::default();
        let term = eval_expr(expr, &[], &schema, &mut ctx).expect("eval")?;
        match value_of(&ctx, term).unwrap() {
            TermValue::Literal { lexical_form, .. } => Some(lexical_form),
            TermValue::Iri(s) => Some(s),
            _ => None,
        }
    }

    use purrdf_xsd::datatype::XSD_INTEGER as XINT;

    #[test]
    fn numeric_comparison_uses_value_space() {
        let ds = empty_ds();
        // "2"^^xsd:integer < "10"^^xsd:integer (value, not lexicographic).
        let lt = Expression::Less(
            Child::new(typed_lit("2", XINT)),
            Child::new(typed_lit("10", XINT)),
        );
        assert_eq!(ebv(&ds, &lt), Some(true));
    }

    #[test]
    fn kleene_or_with_error_and_true_is_true() {
        let ds = empty_ds();
        // (error || true) == true, even though the left operand errors.
        let err = Expression::Less(
            Child::new(iri("http://ex/a")),
            Child::new(iri("http://ex/b")),
        );
        let expr = Expression::or(
            err,
            typed_lit("true", "http://www.w3.org/2001/XMLSchema#boolean"),
        );
        assert_eq!(ebv(&ds, &expr), Some(true));
    }

    #[test]
    fn kleene_and_with_error_and_false_is_false() {
        let ds = empty_ds();
        let err = Expression::Less(
            Child::new(iri("http://ex/a")),
            Child::new(iri("http://ex/b")),
        );
        let expr = Expression::and(
            err,
            typed_lit("false", "http://www.w3.org/2001/XMLSchema#boolean"),
        );
        assert_eq!(ebv(&ds, &expr), Some(false));
    }

    #[test]
    fn sameterm_distinguishes_lexical_forms() {
        let ds = empty_ds();
        // "1"^^xsd:integer = "01"^^xsd:integer (value equal) but NOT sameTerm.
        let eq = Expression::Equal(
            Child::new(typed_lit("1", XINT)),
            Child::new(typed_lit("01", XINT)),
        );
        let same = Expression::SameTerm(
            Child::new(typed_lit("1", XINT)),
            Child::new(typed_lit("01", XINT)),
        );
        assert_eq!(ebv(&ds, &eq), Some(true));
        assert_eq!(ebv(&ds, &same), Some(false));
    }

    #[test]
    fn equal_is_false_for_every_nan_pair_while_same_term_is_true() {
        // SPARQL 1.2 §17.4.2.2: "The Operator Mapping for "=" is the function
        // op:numeric-equal which is defined to return false when comparing
        // arguments involving NaN. However, sameTerm(...NaN, ...NaN) is true."
        use purrdf_xsd::datatype::XSD_DOUBLE as XDOUBLE;
        use purrdf_xsd::datatype::XSD_FLOAT as XFLOAT;
        let ds = empty_ds();
        let nan_pairs = [(XDOUBLE, XFLOAT), (XDOUBLE, XDOUBLE), (XFLOAT, XFLOAT)];
        for (a, b) in nan_pairs {
            let eq = Expression::Equal(
                Child::new(typed_lit("NaN", a)),
                Child::new(typed_lit("NaN", b)),
            );
            assert_eq!(ebv(&ds, &eq), Some(false), "{a} = {b}");
            let ne = Expression::Not(Child::new(eq));
            assert_eq!(ebv(&ds, &ne), Some(true), "{a} != {b}");
            let same = Expression::SameTerm(
                Child::new(typed_lit("NaN", a)),
                Child::new(typed_lit("NaN", b)),
            );
            assert_eq!(ebv(&ds, &same), Some(a == b), "sameTerm({a}, {b})");
        }
        // NaN is unordered under `<`/`<=` too: false, never `true` and never an error.
        let lt = Expression::Less(
            Child::new(typed_lit("NaN", XDOUBLE)),
            Child::new(typed_lit("NaN", XFLOAT)),
        );
        assert_eq!(ebv(&ds, &lt), Some(false));
        let le = Expression::LessOrEqual(
            Child::new(typed_lit("NaN", XDOUBLE)),
            Child::new(typed_lit("NaN", XDOUBLE)),
        );
        assert_eq!(ebv(&ds, &le), Some(false));
    }

    /// The same literal pair through borrowed dataset terms, computed terms,
    /// their mixed pairs, IN's owned comparison and a triple-term component.
    fn assert_literal_equality_paths(a: &TermValue, b: &TermValue, expected: Option<bool>) {
        assert_literal_equality_paths_under(a, b, expected, LanguageStringEquality::Core);
    }

    /// [`assert_literal_equality_paths`] under the chosen language-string rule.
    fn assert_literal_equality_paths_under(
        a: &TermValue,
        b: &TermValue,
        expected: Option<bool>,
        language_strings: LanguageStringEquality,
    ) {
        let extended = language_strings == LanguageStringEquality::Disjoint;
        for (a, b) in [(a, b), (b, a)] {
            assert_eq!(
                rdf_equal_in(a, b, language_strings),
                expected,
                "owned {a:?} = {b:?}"
            );
            let triple = |object: &TermValue| TermValue::Triple {
                s: TermBox::new(TermValue::iri("https://example.org/s")),
                p: TermBox::new(TermValue::iri("https://example.org/p")),
                o: TermBox::new(object.clone()),
            };
            assert_eq!(
                rdf_equal_in(&triple(a), &triple(b), language_strings),
                expected
            );
            for existing in [[false, false], [true, false], [false, true], [true, true]] {
                let mut builder = RdfDatasetBuilder::new();
                for (value, existing) in [(a, existing[0]), (b, existing[1])] {
                    if existing {
                        let TermValue::Literal {
                            lexical_form,
                            datatype,
                            language,
                            direction,
                        } = value
                        else {
                            panic!("literal fixture");
                        };
                        builder
                            .intern_literal(RdfLiteral {
                                lexical_form: lexical_form.clone(),
                                datatype: Some(datatype.clone()),
                                language: language.clone(),
                                direction: *direction,
                            })
                            .unwrap();
                    }
                }
                let ds = builder.freeze().unwrap();
                let mut ctx = EvalCtx::new(&ds).with_disjoint_language_strings(extended);
                let ta = intern_leaf(&mut ctx, a.clone()).unwrap().unwrap();
                let tb = intern_leaf(&mut ctx, b.clone()).unwrap().unwrap();
                let answer = equal_terms(&mut ctx, Some(ta), Some(tb)).unwrap();
                assert_eq!(
                    answer.and_then(|term| ebv_term(&mut ctx, term).unwrap()),
                    expected,
                    "storage {existing:?}: {a:?} = {b:?}"
                );
                assert_eq!(in_candidate(&ctx, ta, a, tb).unwrap(), expected);
            }
        }
    }

    #[test]
    fn language_value_inequality_preserves_unknown_and_ill_typed_errors() {
        let a = TermValue::lang_literal("xyz", "en");
        for b in [
            TermValue::lang_literal("abc", "en"),
            TermValue::lang_literal("xyz", "fr"),
            TermValue::simple_literal("xyz"),
            TermValue::typed_literal("7", XINT),
            TermValue::typed_literal("true", XSD_BOOLEAN),
        ] {
            assert_literal_equality_paths(&a, &b, Some(false));
        }
        assert_literal_equality_paths(&a, &TermValue::lang_literal("xyz", "EN"), Some(true));
        for b in [
            TermValue::typed_literal("xyz", XINT),
            TermValue::typed_literal("xyz", "https://example.org/unknown"),
        ] {
            assert_literal_equality_paths(&a, &b, None);
            assert_literal_equality_paths(&b, &b, Some(true));
        }
        // A language datatype without a tag has no value; the dataset admission
        // gate refuses this shape, so it is not a dataset/computed-pair fixture.
        assert_eq!(
            rdf_equal(&a, &TermValue::typed_literal("xyz", RDF_LANG_STRING)),
            None
        );
        let directional = |direction| TermValue::Literal {
            lexical_form: "xyz".to_owned(),
            datatype: RDF_DIR_LANG_STRING.to_owned(),
            language: Some("en".to_owned()),
            direction: Some(direction),
        };
        let ltr = directional(RdfTextDirection::Ltr);
        let rtl = directional(RdfTextDirection::Rtl);
        assert_literal_equality_paths(&ltr, &rtl, Some(false));
        assert_literal_equality_paths(&ltr, &a, Some(false));
        assert_literal_equality_paths(&ltr, &ltr, Some(true));
    }

    /// The language-string extension turns exactly one class of error into
    /// `false`: a language-tagged string against an ill-typed literal or one of an
    /// unrecognized datatype. Each neighbouring comparison keeps its core answer,
    /// and without the extension the same pairs are still errors.
    #[test]
    fn the_language_string_extension_replaces_only_its_own_errors() {
        use LanguageStringEquality::{Core, Disjoint};
        let language = TermValue::lang_literal("xyz", "en");
        let directional = TermValue::Literal {
            lexical_form: "xyz".to_owned(),
            datatype: RDF_DIR_LANG_STRING.to_owned(),
            language: Some("en".to_owned()),
            direction: Some(RdfTextDirection::Ltr),
        };
        let ill_typed = TermValue::typed_literal("xyz", XINT);
        let unknown = TermValue::typed_literal("xyz", "https://example.org/unknown");
        for tagged in [&language, &directional] {
            for other in [&ill_typed, &unknown] {
                assert_literal_equality_paths_under(tagged, other, None, Core);
                assert_literal_equality_paths_under(tagged, other, Some(false), Disjoint);
            }
        }
        let other_unknown = TermValue::typed_literal("abc", "https://example.org/unknown");
        let other_ill_typed = TermValue::typed_literal("abc", XINT);
        for (a, b, expected) in [
            (&TermValue::simple_literal("xyz"), &ill_typed, None),
            (&TermValue::simple_literal("xyz"), &unknown, None),
            (&ill_typed, &unknown, None),
            (&ill_typed, &other_ill_typed, None),
            (&unknown, &other_unknown, None),
            (&language, &TermValue::simple_literal("xyz"), Some(false)),
            (&language, &TermValue::lang_literal("xyz", "EN"), Some(true)),
            (&language, &directional, Some(false)),
            (&unknown, &unknown, Some(true)),
        ] {
            assert_literal_equality_paths_under(a, b, expected, Core);
            assert_literal_equality_paths_under(a, b, expected, Disjoint);
        }
    }

    #[test]
    fn date_and_datetime_equality_is_false_without_giving_them_an_order() {
        use purrdf_xsd::datatype::{XSD_DATE, XSD_DATE_TIME};
        let datetime = TermValue::typed_literal("2006-08-23T09:00:00+01:00", XSD_DATE_TIME);
        let date = TermValue::typed_literal("2006-08-23", XSD_DATE);
        assert_literal_equality_paths(&datetime, &date, Some(false));
        assert_eq!(
            value_cmp(&xsd_of(&datetime).unwrap(), &xsd_of(&date).unwrap()),
            None
        );
        // One primitive type's timezone uncertainty remains a type error.
        let unzoned = TermValue::typed_literal("2006-08-23T08:00:00", XSD_DATE_TIME);
        assert_literal_equality_paths(&datetime, &unzoned, None);
        let equal = TermValue::typed_literal("2006-08-23T08:00:00Z", XSD_DATE_TIME);
        assert_literal_equality_paths(&datetime, &equal, Some(true));
        let invalid = TermValue::typed_literal("not-a-date", XSD_DATE_TIME);
        assert_literal_equality_paths(&invalid, &date, None);
    }

    #[test]
    fn str_and_concat_and_strlen() {
        let ds = empty_ds();
        let concat =
            Expression::FunctionCall(Function::Concat, vec![lit("foo"), lit("bar")].into());
        assert_eq!(lex(&ds, &concat), Some("foobar".to_owned()));
        let strlen = Expression::FunctionCall(Function::StrLen, vec![lit("héllo")].into());
        assert_eq!(lex(&ds, &strlen), Some("5".to_owned()));
        let str_of_iri = Expression::FunctionCall(Function::Str, vec![iri("http://ex/x")].into());
        assert_eq!(lex(&ds, &str_of_iri), Some("http://ex/x".to_owned()));
    }

    #[test]
    fn contains_and_regex() {
        let ds = empty_ds();
        let contains = Expression::FunctionCall(
            Function::Contains,
            vec![lit("hello world"), lit("o w")].into(),
        );
        assert_eq!(ebv(&ds, &contains), Some(true));
        let re = Expression::FunctionCall(
            Function::Regex,
            vec![lit("Hello"), lit("^h"), lit("i")].into(), // case-insensitive
        );
        assert_eq!(ebv(&ds, &re), Some(true));
    }

    #[test]
    fn string_predicates_do_not_mint_nested_str_terms() {
        let ds = empty_ds();
        let schema = VarSchema::default();
        let mut ctx = EvalCtx::new(&ds);
        let expr = Expression::FunctionCall(
            Function::StrStarts,
            vec![
                Expression::FunctionCall(Function::Str, vec![iri("http://ex/alice")].into()),
                lit("http://ex/"),
            ]
            .into(),
        );

        assert_eq!(
            eval_ebv(&expr, &[], &schema, &mut ctx).expect("strstarts"),
            Some(true)
        );
        assert_eq!(
            ctx.scratch.computed_count(),
            1,
            "only the boolean result is minted"
        );
    }

    /// `lang_matches` must answer exactly as the former three-`String`
    /// `to_ascii_lowercase` comparison did, over every shape RFC 4647 basic
    /// filtering distinguishes.
    #[test]
    fn lang_matches_byte_comparison_matches_lowercased_semantics() {
        // The reference: what the allocation-based implementation computed.
        fn reference(tag: &str, range: &str) -> bool {
            let tag = purrdf_iri::langtag::identity_fold(tag);
            let range = purrdf_iri::langtag::identity_fold(range);
            !tag.is_empty()
                && !range.is_empty()
                && (range == "*" || tag == range || tag.starts_with(&(range + "-")))
        }
        let cases: &[(&str, &str, bool)] = &[
            // exact
            ("en", "en", true),
            ("en-US", "en-US", true),
            // prefix with '-'
            ("en-US", "en", true),
            ("en-Latn-US", "en-Latn", true),
            // prefix WITHOUT '-' must be false
            ("english", "en", false),
            ("en", "en-US", false),
            ("enUS", "en", false),
            // case differences (ASCII only)
            ("EN-us", "en-US", true),
            ("en-gb", "EN", true),
            ("FR", "fr", true),
            // non-ASCII bytes are compared verbatim (never case-folded)
            ("ünd", "ünd", true),
            ("Ünd", "ünd", false),
            ("ünd-x", "ünd", true),
            ("ündx", "ünd", false),
            // range "*" matches any non-empty tag, and not the empty one
            ("en", "*", true),
            ("", "*", false),
            // an empty tag or range matches nothing
            ("", "", false),
            ("en", "", false),
            ("-en", "", false),
            ("", "en", false),
            // tag shorter than range never matches by prefix
            ("e", "en", false),
            ("de", "de-CH", false),
        ];
        for &(tag, range, expected) in cases {
            assert_eq!(
                lang_matches(tag, range),
                expected,
                "lang_matches({tag:?}, {range:?})"
            );
            assert_eq!(
                lang_matches(tag, range),
                reference(tag, range),
                "lang_matches({tag:?}, {range:?}) diverges from the lowercased reference"
            );
        }
    }

    /// The same predicate through the live `LANGMATCHES` dispatch (`eval_lang_matches_expr`).
    #[test]
    fn langmatches_function_dispatch_end_to_end() {
        let ds = empty_ds();
        let lm = |tag: &str, range: &str| {
            Expression::FunctionCall(Function::LangMatches, vec![lit(tag), lit(range)].into())
        };
        assert_eq!(ebv(&ds, &lm("en-US", "en")), Some(true));
        assert_eq!(ebv(&ds, &lm("EN", "en")), Some(true));
        assert_eq!(ebv(&ds, &lm("english", "en")), Some(false));
        assert_eq!(ebv(&ds, &lm("de", "*")), Some(true));
        assert_eq!(ebv(&ds, &lm("", "*")), Some(false));
        assert_eq!(ebv(&ds, &lm("", "")), Some(false));
        assert_eq!(ebv(&ds, &lm("", "en")), Some(false));
        assert_eq!(ebv(&ds, &lm("ünd-x", "ünd")), Some(true));
    }

    #[test]
    fn regex_cache_reuses_success_and_never_caches_request_failure() {
        let ds = empty_ds();
        let schema = VarSchema::default();
        let mut ctx = EvalCtx::new(&ds);
        let re = Expression::FunctionCall(
            Function::Regex,
            vec![lit("Hello"), lit("^h"), lit("i")].into(),
        );
        let bad = Expression::FunctionCall(
            Function::Regex,
            vec![lit("Hello"), lit("^h"), lit("z")].into(),
        );
        let entries = |ctx: &EvalCtx<'_, Arc<RdfDataset>>| ctx.xpath_regex_cache.stats().entries;

        assert_eq!(
            eval_ebv(&re, &[], &schema, &mut ctx).expect("first regex"),
            Some(true)
        );
        assert_eq!(
            eval_ebv(&re, &[], &schema, &mut ctx).expect("second regex"),
            Some(true)
        );
        assert_eq!(entries(&ctx), 1);

        assert_eq!(
            eval_ebv(&bad, &[], &schema, &mut ctx).expect("invalid regex"),
            None
        );
        assert_eq!(
            eval_ebv(&bad, &[], &schema, &mut ctx).expect("invalid regex cached"),
            None
        );
        assert_eq!(entries(&ctx), 1);
    }

    /// A `q`-flagged pattern compiles and is cached like any other, where it
    /// used to be rejected as an unknown flag. Guards the half of the flag
    /// alphabet that changed meaning rather than merely widening: `"z"` above
    /// must still fail, and `"q"` here must still succeed, in the same cache.
    #[test]
    fn regex_q_flag_compiles_and_caches_like_any_other() {
        let ds = empty_ds();
        let schema = VarSchema::default();
        let mut ctx = EvalCtx::new(&ds);
        let re = Expression::FunctionCall(
            Function::Regex,
            vec![lit("a.c"), lit("a.c"), lit("q")].into(),
        );
        let no = Expression::FunctionCall(
            Function::Regex,
            vec![lit("abc"), lit("a.c"), lit("q")].into(),
        );

        assert_eq!(
            eval_ebv(&re, &[], &schema, &mut ctx).expect("q regex"),
            Some(true),
            "under `q` the pattern's `.` is a literal dot and matches one"
        );
        assert_eq!(
            eval_ebv(&no, &[], &schema, &mut ctx).expect("q regex"),
            Some(false),
            "under `q` the pattern's `.` must not act as a wildcard"
        );
    }

    /// SPARQL 1.1 §17.4.3.14 defines `REGEX` through `fn:matches`.
    /// Pattern syntax and Unicode blocks follow XSD and XPath.
    #[test]
    fn regex_evaluates_the_xsd_dialect_not_the_regex_crates() {
        let ds = empty_ds();
        let m = |text: &str, pattern: &str, flags: &str| {
            ebv(
                &ds,
                &Expression::FunctionCall(
                    Function::Regex,
                    vec![lit(text), lit(pattern), lit(flags)].into(),
                ),
            )
        };

        // XML NameStartChar and NameChar escapes.
        assert_eq!(m("abc123", r"^\i\c*$", ""), Some(true));
        assert_eq!(m("1abc", r"^\i\c*$", ""), Some(false));

        // U+1F00 has the Greek script and belongs to Greek Extended.
        // Only the exact XSD block name selects Greek and Coptic.
        assert_eq!(m("A", r"^\p{IsBasicLatin}$", ""), Some(true));
        assert_eq!(m("\u{0370}", r"^\p{IsGreekandCoptic}$", ""), Some(true));
        assert_eq!(
            m("\u{1F00}", r"^\p{IsGreekandCoptic}$", ""),
            Some(false),
            "U+1F00 is in the Greek Extended block, not Greek and Coptic"
        );
        assert_eq!(m("\u{0370}", r"^\p{IsGreek}$", ""), None);

        // Character-class subtraction is XSD-only syntax.
        assert_eq!(m("bcd", r"^[a-z-[aeiou]]+$", ""), Some(true));
        assert_eq!(m("abc", r"^[a-z-[aeiou]]+$", ""), Some(false));

        // `\s` is XSD's four code points, not the Unicode `White_Space`
        // property: U+00A0 carries the property but is not one of the four.
        assert_eq!(m(" \t\r\n", r"^\s+$", ""), Some(true));
        assert_eq!(m("\u{A0}", r"^\s$", ""), Some(false));

        // `.` excludes BOTH #x0A and #x0D; `regex` excludes only #x0A.
        assert_eq!(m("a\rb", "^a.b$", ""), Some(false));
        assert_eq!(m("a\nb", "^a.b$", ""), Some(false));
        assert_eq!(m("axb", "^a.b$", ""), Some(true));
        // …and `s` restores both.
        assert_eq!(m("a\rb", "^a.b$", "s"), Some(true));
        assert_eq!(m("a\nb", "^a.b$", "s"), Some(true));
    }

    /// The **two-argument** `REGEX(text, pattern)` arity — no flags argument
    /// at all. Every other dialect test supplies a PRESENT final `lit("")`, so
    /// only this shape exercises the `REGEX` instruction's absent-flags path (the
    /// compiler's absent string argument, read as no flags). The subject/pattern pair returns the XSD
    /// answer `false` because XSD's `.` excludes #x0D where Rust's excludes
    /// only #x0A — a Rust `regex` would answer `true` — so this pins that the
    /// dialect is in force on the arity-2 dispatch specifically, not merely
    /// that a missing flags argument does not break it.
    #[test]
    fn regex_two_argument_call_defaults_flags_and_keeps_the_xsd_dialect() {
        let ds = empty_ds();
        let expr =
            Expression::FunctionCall(Function::Regex, vec![lit("a\rb"), lit("^a.b$")].into());
        assert_eq!(ebv(&ds, &expr), Some(false));
    }

    /// The **three-argument** `REPLACE(text, pattern, replacement)` arity — no
    /// flags argument at all. Every other REPLACE test supplies a PRESENT final
    /// `lit("")`, so only this shape exercises `eval_replace`'s omitted-flags
    /// path (no fourth value at all, which reads as no flags), and the XPath
    /// replacement syntax (`$2` here) must still resolve there.
    #[test]
    fn replace_three_argument_call_defaults_flags_to_empty() {
        let ds = empty_ds();
        let expr = Expression::FunctionCall(
            Function::Replace,
            vec![lit("axb"), lit("(a)(.)(b)"), lit("$2")].into(),
        );
        assert_eq!(lex(&ds, &expr), Some("x".to_owned()));
    }

    /// Constructs the `fn:matches` grammar does not define must not be
    /// evaluated as if it did. `\b`/`\B` are Perl word boundaries that `regex`
    /// accepts and XSD/XPath never defined; a backreference IS in the grammar
    /// (F&O §5.6.1.4) but cannot run on a DFA engine. Both leave the
    /// expression unbound rather than answering with a different language.
    #[test]
    fn regex_rejects_constructs_outside_the_fn_matches_grammar() {
        let ds = empty_ds();
        let m = |text: &str, pattern: &str| {
            ebv(
                &ds,
                &Expression::FunctionCall(
                    Function::Regex,
                    vec![lit(text), lit(pattern), lit("")].into(),
                ),
            )
        };
        assert_eq!(m("ab cd", r"\bcd"), None, "\\b is not an XSD construct");
        assert_eq!(m("abcd", r"\Bcd"), None, "\\B is not an XSD construct");
        assert_eq!(m("abab", r"(ab)\1"), None, "backreferences cannot run");
        // `\b` is refused inside a character class too, where the `regex`
        // crate would otherwise read it as a backspace escape — a third
        // meaning again for the same two characters.
        assert_eq!(m("b", r"^[\b]$"), None);
        // The refusal is of the ESCAPE, not the letter: an ordinary `b`, in
        // a class or out of one, is untouched.
        assert_eq!(m("b", "^[ab]$"), Some(true));
        assert_eq!(m("b", "^b$"), Some(true));
    }

    /// XPath F&O 3.1 §5.6.2's four `x`-flag examples, through the live
    /// `REGEX()` dispatch. `RegexBuilder::ignore_whitespace` — what this call
    /// site used before — fails the second and third outright and adds a `#`
    /// comment syntax XPath regex does not have.
    #[test]
    fn regex_x_flag_is_xpaths_not_rusts_verbose_mode() {
        let ds = empty_ds();
        let m = |text: &str, pattern: &str| {
            ebv(
                &ds,
                &Expression::FunctionCall(
                    Function::Regex,
                    vec![lit(text), lit(pattern), lit("x")].into(),
                ),
            )
        };
        assert_eq!(m("helloworld", "hello world"), Some(true));
        assert_eq!(
            m("helloworld", "hello[ ]world"),
            Some(false),
            "whitespace inside a character class expression is NOT removed"
        );
        assert_eq!(m("hello world", r"hello\ sworld"), Some(true));
        assert_eq!(m("hello world", "hello world"), Some(false));
        // `#` is an ordinary character: `ignore_whitespace` compiled this to
        // `a`, which matched anything containing an "a".
        assert_eq!(m("a#bc", "a#b c"), Some(true));
        assert_eq!(m("az", "a#b c"), Some(false));
        // U+3000 carries the Unicode `White_Space` property but is not one of
        // the four code points XPath names, so it stays in the pattern.
        assert_eq!(m("a\u{3000}b", "a\u{3000}b"), Some(true));
        assert_eq!(m("ab", "a\u{3000}b"), Some(false));
    }

    /// `REPLACE()` is `fn:replace`, whose `q` flag makes the REPLACEMENT string
    /// literal too (F&O §5.6.2). Without `NoExpand` a `q`-flagged replacement
    /// containing `$1` would be expanded against a `regex::escape`d pattern
    /// that has no capture groups at all, silently substituting an empty
    /// string for text the caller wrote literally.
    #[test]
    fn replace_with_the_q_flag_keeps_the_replacement_literal() {
        let ds = empty_ds();
        let replace = |s: &str, pattern: &str, replacement: &str, flags: &str| {
            lex(
                &ds,
                &Expression::FunctionCall(
                    Function::Replace,
                    vec![lit(s), lit(pattern), lit(replacement), lit(flags)].into(),
                ),
            )
        };

        // Pattern side: `.` is a literal dot, so only the literal "a.c" goes.
        assert_eq!(replace("xa.cx", "a.c", "Z", "q"), Some("xZx".to_owned()));
        assert_eq!(replace("xabcx", "a.c", "Z", "q"), Some("xabcx".to_owned()));
        // Replacement side: `$1` is two literal characters under `q`.
        assert_eq!(
            replace("a.c", "a.c", "[$1]", "q"),
            Some("[$1]".to_owned()),
            "under `q` the replacement is used as is"
        );
        // …and a backslash likewise.
        assert_eq!(replace("a.c", "a.c", r"\$", "q"), Some(r"\$".to_owned()));
    }

    /// The translator introduces **zero** capturing groups (every group it
    /// needs is `(?:...)`), so `$N` numbering in a non-`q` `REPLACE()` is
    /// exactly the source pattern's own numbering — including when the pattern
    /// contains a construct that gets rewritten.
    #[test]
    fn replace_capture_group_numbering_survives_translation() {
        let ds = empty_ds();
        let replace = |s: &str, pattern: &str, replacement: &str| {
            lex(
                &ds,
                &Expression::FunctionCall(
                    Function::Replace,
                    vec![lit(s), lit(pattern), lit(replacement), lit("")].into(),
                ),
            )
        };
        assert_eq!(
            replace("abc", "(a)(b)(c)", "$3$2$1"),
            Some("cba".to_owned())
        );
        // `\s` and `.` are both rewritten by the translator; the groups around
        // them keep their numbers.
        assert_eq!(replace("a b", r"(a)\s(b)", "$2-$1"), Some("b-a".to_owned()));
        assert_eq!(replace("axb", "(a)(.)(b)", "$2"), Some("x".to_owned()));
    }

    /// XPath F&O 3.1 §5.6.2's replacement escapes: `\$` is a literal `$` and
    /// `\\` is a literal `\`. The `regex` crate's own replacement language has
    /// no such escapes — a backslash is an ordinary character there — so
    /// before this the result carried the two characters `\$`/`\\` instead of
    /// the one meant.
    #[test]
    fn replace_translates_xpath_replacement_escapes() {
        let ds = empty_ds();
        let replace = |s: &str, pattern: &str, replacement: &str| {
            lex(
                &ds,
                &Expression::FunctionCall(
                    Function::Replace,
                    vec![lit(s), lit(pattern), lit(replacement), lit("")].into(),
                ),
            )
        };
        assert_eq!(replace("abc", "b", r"\$"), Some("a$c".to_owned()));
        assert_eq!(replace("abc", "b", r"\\"), Some(r"a\c".to_owned()));
        // …and the escapes compose with a capture-group reference.
        assert_eq!(replace("ab", "(a)(b)", r"$2\$1"), Some(r"b$1".to_owned()));
    }

    /// A malformed replacement is F&O §5.6.2 [`err:FORX0004`], and SPARQL 1.1
    /// §17.4.3.15 makes a `REPLACE` type error unbound rather than a query
    /// abort — so both of these evaluate to `None`, not to a literal
    /// substitution.
    #[test]
    fn replace_malformed_replacement_is_unbound() {
        let ds = empty_ds();
        let replace = |s: &str, pattern: &str, replacement: &str| {
            lex(
                &ds,
                &Expression::FunctionCall(
                    Function::Replace,
                    vec![lit(s), lit(pattern), lit(replacement), lit("")].into(),
                ),
            )
        };
        assert_eq!(replace("abc", "b", "$x"), None, "`$` with no digit");
        assert_eq!(replace("abc", "b", r"\n"), None, "bare backslash");
    }

    #[test]
    fn substr_one_based() {
        let ds = empty_ds();
        // SUBSTR("abcdef", 2, 3) == "bcd".
        let s = Expression::FunctionCall(
            Function::SubStr,
            vec![lit("abcdef"), typed_lit("2", XINT), typed_lit("3", XINT)].into(),
        );
        assert_eq!(lex(&ds, &s), Some("bcd".to_owned()));
    }

    #[test]
    fn type_tests() {
        let ds = empty_ds();
        assert_eq!(
            ebv(
                &ds,
                &Expression::FunctionCall(Function::IsIri, vec![iri("http://ex/x")].into())
            ),
            Some(true)
        );
        assert_eq!(
            ebv(
                &ds,
                &Expression::FunctionCall(Function::IsLiteral, vec![lit("x")].into())
            ),
            Some(true)
        );
        assert_eq!(
            ebv(
                &ds,
                &Expression::FunctionCall(Function::IsNumeric, vec![typed_lit("3", XINT)].into())
            ),
            Some(true)
        );
        assert_eq!(
            ebv(
                &ds,
                &Expression::FunctionCall(Function::IsNumeric, vec![lit("x")].into())
            ),
            Some(false)
        );
    }

    #[test]
    fn coalesce_skips_errors() {
        let ds = empty_ds();
        // COALESCE(error, "fallback") → "fallback".
        let err = Expression::FunctionCall(Function::Str, vec![].into()); // STR() with no arg → error
        let expr = Expression::Coalesce(vec![err, lit("fallback")].into());
        assert_eq!(lex(&ds, &expr), Some("fallback".to_owned()));
    }

    use purrdf_xsd::datatype::XSD_DECIMAL as XDEC;

    // ---- arithmetic: positive tests ----------------------------------------

    #[test]
    fn arithmetic_add_integers() {
        let ds = empty_ds();
        // 1 + 2 = 3
        let expr = Expression::arithmetic(
            typed_lit("1", XINT),
            ArithmeticOperator::Add,
            typed_lit("2", XINT),
        );
        assert_eq!(lex(&ds, &expr), Some("3".to_owned()));
    }

    #[test]
    fn arithmetic_subtract_integers() {
        let ds = empty_ds();
        // 7 - 3 = 4
        let expr = Expression::arithmetic(
            typed_lit("7", XINT),
            ArithmeticOperator::Subtract,
            typed_lit("3", XINT),
        );
        assert_eq!(lex(&ds, &expr), Some("4".to_owned()));
    }

    #[test]
    fn arithmetic_multiply_integers() {
        let ds = empty_ds();
        // 3 * 4 = 12
        let expr = Expression::arithmetic(
            typed_lit("3", XINT),
            ArithmeticOperator::Multiply,
            typed_lit("4", XINT),
        );
        assert_eq!(lex(&ds, &expr), Some("12".to_owned()));
    }

    #[test]
    fn arithmetic_divide_integer_returns_decimal() {
        let ds = empty_ds();
        // 1 / 2 = 0.5 (decimal, per XPath op:numeric-divide)
        let expr = Expression::arithmetic(
            typed_lit("1", XINT),
            ArithmeticOperator::Divide,
            typed_lit("2", XINT),
        );
        // The result is a decimal; lexical "0.5" at scale 18 → canonical starts "0.5"
        let result = lex(&ds, &expr).expect("should produce a value");
        // Parse it back to verify the value; the canonical form has 18 fractional
        // digits so we just check that it starts with "0.5".
        assert!(
            result.starts_with("0.5"),
            "1/2 should be 0.5…, got {result}"
        );
    }

    #[test]
    fn arithmetic_divide_10_4() {
        let ds = empty_ds();
        // 10 / 4 = 2.5
        let expr = Expression::arithmetic(
            typed_lit("10", XINT),
            ArithmeticOperator::Divide,
            typed_lit("4", XINT),
        );
        let result = lex(&ds, &expr).expect("should produce a value");
        assert!(
            result.starts_with("2.5"),
            "10/4 should be 2.5…, got {result}"
        );
    }

    // ---- arithmetic: type error and divide-by-zero → Ok(None) --------------

    #[test]
    fn arithmetic_type_error_is_ok_none() {
        let ds = empty_ds();
        // "a" + 1 → type error → Ok(None) (a FILTER drops the row; no hard Err).
        let expr = Expression::arithmetic(lit("a"), ArithmeticOperator::Add, typed_lit("1", XINT));
        let mut ctx = EvalCtx::new(&ds);
        let schema = VarSchema::default();
        let result = eval_expr(&expr, &[], &schema, &mut ctx).expect("no hard error");
        assert!(
            result.is_none(),
            "type error must be Ok(None), not Ok(Some)"
        );
    }

    #[test]
    fn arithmetic_divide_by_zero_is_ok_none() {
        let ds = empty_ds();
        // integer/0 → DivisionByZero → Ok(None)
        let expr = Expression::arithmetic(
            typed_lit("5", XINT),
            ArithmeticOperator::Divide,
            typed_lit("0", XINT),
        );
        let mut ctx = EvalCtx::new(&ds);
        let schema = VarSchema::default();
        let result = eval_expr(&expr, &[], &schema, &mut ctx).expect("no hard error");
        assert!(result.is_none(), "divide-by-zero must be Ok(None)");
    }

    // ---- unary operators ---------------------------------------------------

    #[test]
    fn arithmetic_unary_minus() {
        let ds = empty_ds();
        // -5 = -5
        let expr = Expression::UnaryMinus(Child::new(typed_lit("5", XINT)));
        assert_eq!(lex(&ds, &expr), Some("-5".to_owned()));
    }

    // ---- ABS / CEIL / FLOOR / ROUND ----------------------------------------

    #[test]
    fn function_abs() {
        let ds = empty_ds();
        // ABS(-3) = 3
        let expr = Expression::FunctionCall(Function::Abs, vec![typed_lit("-3", XINT)].into());
        assert_eq!(lex(&ds, &expr), Some("3".to_owned()));
    }

    #[test]
    fn function_ceil() {
        let ds = empty_ds();
        // CEIL(2.1) = 3.0 (xsd:decimal; a computed whole decimal carries its point)
        let expr = Expression::FunctionCall(Function::Ceil, vec![typed_lit("2.1", XDEC)].into());
        assert_eq!(lex(&ds, &expr), Some("3.0".to_owned()));
    }

    #[test]
    fn function_floor() {
        let ds = empty_ds();
        // FLOOR(2.9) = 2.0 (xsd:decimal; a computed whole decimal carries its point)
        let expr = Expression::FunctionCall(Function::Floor, vec![typed_lit("2.9", XDEC)].into());
        assert_eq!(lex(&ds, &expr), Some("2.0".to_owned()));
    }

    #[test]
    fn function_round() {
        let ds = empty_ds();
        // ROUND(2.5) = 3.0 (round-half-toward-+infinity per XPath fn:round; a computed
        // whole decimal carries its point)
        let expr = Expression::FunctionCall(Function::Round, vec![typed_lit("2.5", XDEC)].into());
        assert_eq!(lex(&ds, &expr), Some("3.0".to_owned()));
    }

    // ---- BIND integration: arithmetic column over a real BGP ---------------

    #[test]
    fn bind_arithmetic_computed_column() {
        let ds = typed_graph();
        let mut ctx = EvalCtx::new(&ds);
        // { ?s :age ?n . BIND(?n + 1 AS ?plus1) }
        // :a has age 30, so plus1 should be 31.
        // :b has age 17, so plus1 should be 18.
        let inner = bgp1("s", "http://ex/age", "n");
        let expr = Expression::arithmetic(
            Expression::Variable(Variable::new("n")),
            ArithmeticOperator::Add,
            typed_lit("1", XINT),
        );
        let seq = eval(
            &GraphPattern::Extend {
                inner: Child::new(inner),
                variable: Variable::new("plus1"),
                expression: expr,
            },
            &mut ctx,
        )
        .expect("bind arithmetic");
        let plus1_col = seq.schema.index_of(&Variable::new("plus1")).unwrap();
        let mut results: Vec<String> = seq
            .rows
            .iter()
            .filter_map(|r| r[plus1_col])
            .map(|t| match ctx.scratch.value_of(&ds, t) {
                TermValue::Literal { lexical_form, .. } => lexical_form,
                other => format!("{other:?}"),
            })
            .collect();
        results.sort();
        assert_eq!(results, vec!["18".to_owned(), "31".to_owned()]);
    }

    // --- integration: FILTER / BIND / EXISTS over a real BGP ---------------

    fn typed_graph() -> Arc<RdfDataset> {
        // :a :age 30 ; :name "Ann" .
        // :b :age 17 .
        // :a :member :club .   (a is a member; b is not)
        use purrdf_core::RdfLiteral;
        let mut b = RdfDatasetBuilder::new();
        let age = b.intern_iri("http://ex/age").unwrap();
        let name = b.intern_iri("http://ex/name").unwrap();
        let member = b.intern_iri("http://ex/member").unwrap();
        let a = b.intern_iri("http://ex/a").unwrap();
        let bb = b.intern_iri("http://ex/b").unwrap();
        let club = b.intern_iri("http://ex/club").unwrap();
        let i30 = b
            .intern_literal(RdfLiteral {
                lexical_form: "30".to_owned(),
                datatype: Some(XINT.to_owned()),
                language: None,
                direction: None,
            })
            .unwrap();
        let i17 = b
            .intern_literal(RdfLiteral {
                lexical_form: "17".to_owned(),
                datatype: Some(XINT.to_owned()),
                language: None,
                direction: None,
            })
            .unwrap();
        let ann = b.intern_literal(RdfLiteral::simple("Ann")).unwrap();
        b.push_quad(a, age, i30, None).unwrap();
        b.push_quad(a, name, ann, None).unwrap();
        b.push_quad(bb, age, i17, None).unwrap();
        b.push_quad(a, member, club, None).unwrap();
        b.freeze().expect("freeze")
    }

    /// A second FILTER fixture, alongside [`typed_graph`], for the SEP-0002
    /// temporal operators.
    ///
    /// Unbound and `false` are indistinguishable in a `BIND` (both leave the
    /// target unbound) and produce the *same* observable effect in a
    /// `FILTER` (the row disappears). A `FILTER` test that only checks which
    /// rows survive therefore asserts a discrimination it cannot make; every
    /// `FILTER` test built over this fixture is a `FILTER(p)` / `FILTER(!p)`
    /// **pair**, because `!false = true` but `!error = error` — only the
    /// pair separates them.
    ///
    /// `:e1`/`:e2` are ordinary same-timezone instant pairs (9 days and 2
    /// days apart). `:e3` mixes a timezone-bearing `:start` with a
    /// timezone-less `:end` — its instant difference is spec-mandated
    /// indeterminate, not merely "false", so it must be absent from a
    /// `FILTER(p)`/`FILTER(!p)` pair over it in BOTH directions. `:p1`/`:p2`
    /// each carry one general `xsd:duration`, value-equal to `"P30D"` only
    /// for `:p2` (`P1M` and `P30D` are unequal, not incomparable — duration
    /// `=` is total).
    fn temporal_graph() -> Arc<RdfDataset> {
        use purrdf_core::RdfLiteral;
        use purrdf_xsd::datatype::XSD_DATE_TIME as XDATETIME;
        use purrdf_xsd::datatype::XSD_DURATION as XDURATION;
        let mut b = RdfDatasetBuilder::new();
        let start = b.intern_iri("http://ex/start").unwrap();
        let end = b.intern_iri("http://ex/end").unwrap();
        let period = b.intern_iri("http://ex/period").unwrap();
        let e1 = b.intern_iri("http://ex/e1").unwrap();
        let e2 = b.intern_iri("http://ex/e2").unwrap();
        let e3 = b.intern_iri("http://ex/e3").unwrap();
        let p1 = b.intern_iri("http://ex/p1").unwrap();
        let p2 = b.intern_iri("http://ex/p2").unwrap();
        let e1_start = b
            .intern_literal(RdfLiteral {
                lexical_form: "2024-03-01T00:00:00Z".to_owned(),
                datatype: Some(XDATETIME.to_owned()),
                language: None,
                direction: None,
            })
            .unwrap();
        let e1_end = b
            .intern_literal(RdfLiteral {
                lexical_form: "2024-03-10T00:00:00Z".to_owned(),
                datatype: Some(XDATETIME.to_owned()),
                language: None,
                direction: None,
            })
            .unwrap();
        let e2_start = b
            .intern_literal(RdfLiteral {
                lexical_form: "2024-03-01T00:00:00Z".to_owned(),
                datatype: Some(XDATETIME.to_owned()),
                language: None,
                direction: None,
            })
            .unwrap();
        let e2_end = b
            .intern_literal(RdfLiteral {
                lexical_form: "2024-03-03T00:00:00Z".to_owned(),
                datatype: Some(XDATETIME.to_owned()),
                language: None,
                direction: None,
            })
            .unwrap();
        let e3_start = b
            .intern_literal(RdfLiteral {
                lexical_form: "2024-03-01T00:00:00Z".to_owned(),
                datatype: Some(XDATETIME.to_owned()),
                language: None,
                direction: None,
            })
            .unwrap();
        // No timezone — the row whose instant difference must be indeterminate.
        let e3_end = b
            .intern_literal(RdfLiteral {
                lexical_form: "2024-03-10T00:00:00".to_owned(),
                datatype: Some(XDATETIME.to_owned()),
                language: None,
                direction: None,
            })
            .unwrap();
        let p1_period = b
            .intern_literal(RdfLiteral {
                lexical_form: "P1M".to_owned(),
                datatype: Some(XDURATION.to_owned()),
                language: None,
                direction: None,
            })
            .unwrap();
        let p2_period = b
            .intern_literal(RdfLiteral {
                lexical_form: "P30D".to_owned(),
                datatype: Some(XDURATION.to_owned()),
                language: None,
                direction: None,
            })
            .unwrap();
        b.push_quad(e1, start, e1_start, None).unwrap();
        b.push_quad(e1, end, e1_end, None).unwrap();
        b.push_quad(e2, start, e2_start, None).unwrap();
        b.push_quad(e2, end, e2_end, None).unwrap();
        b.push_quad(e3, start, e3_start, None).unwrap();
        b.push_quad(e3, end, e3_end, None).unwrap();
        b.push_quad(p1, period, p1_period, None).unwrap();
        b.push_quad(p2, period, p2_period, None).unwrap();
        b.freeze().expect("freeze")
    }

    fn bgp1(s: &str, p: &str, o: &str) -> GraphPattern {
        use purrdf_sparql_algebra::{NamedNodePattern, TermPattern, TriplePattern};
        GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: TermPattern::Variable(Variable::new(s)),
                predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(p)),
                object: TermPattern::Variable(Variable::new(o)),
            }],
        }
    }

    /// A two-pattern BGP `{ ?s p1 ?o1 . ?s p2 ?o2 }`, joined on the shared
    /// subject variable — [`temporal_graph`]'s start/end pairs need both
    /// bound in one row so a FILTER can subtract them.
    fn bgp2(s: &str, p1: &str, o1: &str, p2: &str, o2: &str) -> GraphPattern {
        use purrdf_sparql_algebra::{NamedNodePattern, TermPattern, TriplePattern};
        GraphPattern::Bgp {
            patterns: vec![
                TriplePattern {
                    subject: TermPattern::Variable(Variable::new(s)),
                    predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(p1)),
                    object: TermPattern::Variable(Variable::new(o1)),
                },
                TriplePattern {
                    subject: TermPattern::Variable(Variable::new(s)),
                    predicate: NamedNodePattern::NamedNode(NamedNode::new_unchecked(p2)),
                    object: TermPattern::Variable(Variable::new(o2)),
                },
            ],
        }
    }

    fn subjects(ds: &RdfDataset, seq: &SolutionSeq, var: &str) -> Vec<String> {
        let scratch = crate::scratch::ScratchInterner::default();
        let col = seq.schema.index_of(&Variable::new(var)).unwrap();
        let mut out: Vec<String> = seq
            .rows
            .iter()
            .filter_map(|r| r[col])
            .map(|t| match scratch.value_of(ds, t) {
                TermValue::Iri(s) => s,
                other => format!("{other:?}"),
            })
            .collect();
        out.sort();
        out
    }

    #[test]
    fn filter_numeric_over_bgp() {
        let ds = typed_graph();
        let mut ctx = EvalCtx::new(&ds);
        // { ?s :age ?n FILTER(?n >= 18) } → only :a.
        let inner = bgp1("s", "http://ex/age", "n");
        let cond = Expression::GreaterOrEqual(
            Child::new(Expression::Variable(Variable::new("n"))),
            Child::new(typed_lit("18", XINT)),
        );
        let seq = eval(
            &GraphPattern::Filter {
                expr: cond,
                inner: Child::new(inner),
            },
            &mut ctx,
        )
        .expect("filter");
        assert_eq!(subjects(&ds, &seq, "s"), vec!["http://ex/a".to_owned()]);
    }

    #[test]
    fn bind_adds_a_computed_column() {
        let ds = typed_graph();
        let mut ctx = EvalCtx::new(&ds);
        // { ?s :name ?nm . BIND(UCASE(?nm) AS ?u) }
        let inner = bgp1("s", "http://ex/name", "nm");
        let expr = Expression::FunctionCall(
            Function::UCase,
            vec![Expression::Variable(Variable::new("nm"))].into(),
        );
        let seq = eval(
            &GraphPattern::Extend {
                inner: Child::new(inner),
                variable: Variable::new("u"),
                expression: expr,
            },
            &mut ctx,
        )
        .expect("bind");
        let u = seq.schema.index_of(&Variable::new("u")).unwrap();
        // UCASE("Ann") = "ANN" is a *computed* term, so it must be resolved through
        // the SAME scratch interner that the evaluation used (a fresh one cannot
        // resolve scratch ids — only dataset-resident `Existing` terms).
        let val = ctx.scratch.value_of(&ds, seq.rows[0][u].unwrap());
        assert!(matches!(val, TermValue::Literal { lexical_form, .. } if lexical_form == "ANN"));
    }

    #[test]
    fn filter_not_exists_over_bgp() {
        let ds = typed_graph();
        let mut ctx = EvalCtx::new(&ds);
        // { ?s :age ?n FILTER NOT EXISTS { ?s :member ?c } } → people with an age
        // who are NOT members → only :b (a is a member).
        let inner = bgp1("s", "http://ex/age", "n");
        let exists_pat = bgp1("s", "http://ex/member", "c");
        let not_exists = Expression::Not(Child::new(Expression::Exists(Child::new(exists_pat))));
        let seq = eval(
            &GraphPattern::Filter {
                expr: not_exists,
                inner: Child::new(inner),
            },
            &mut ctx,
        )
        .expect("not exists");
        assert_eq!(subjects(&ds, &seq, "s"), vec!["http://ex/b".to_owned()]);
    }

    // ---- FILTER coverage: SEP-0002 temporal operators over a real BGP -----
    //
    // Unbound and `false` are indistinguishable in a `BIND` and produce the
    // same observable effect in a `FILTER` (the row disappears), so a
    // `FILTER` test that only checks which rows survive asserts a
    // discrimination it cannot make. Every test below is therefore built as
    // a `FILTER(p)` / `FILTER(!p)` pair (or pins the pair explicitly),
    // because `!false = true` but `!error = error` — only the pair
    // separates a comparison that came out `false` from one that errored.

    #[test]
    fn filter_instant_difference_over_bgp() {
        let ds = temporal_graph();
        let mut ctx = EvalCtx::new(&ds);
        // { ?s :start ?start ; :end ?end FILTER(?end - ?start > "P7D"^^xsd:dayTimeDuration) }
        // :e1 is 9 days (> 7D, kept); :e2 is 2 days (not kept); :e3's
        // difference is indeterminate (mixed timezone, not kept).
        let inner = bgp2("s", "http://ex/start", "start", "http://ex/end", "end");
        let cond = Expression::Greater(
            Child::new(Expression::arithmetic(
                Expression::Variable(Variable::new("end")),
                ArithmeticOperator::Subtract,
                Expression::Variable(Variable::new("start")),
            )),
            Child::new(typed_lit("P7D", XSD_DAYTIME_DURATION)),
        );
        let seq = eval(
            &GraphPattern::Filter {
                expr: cond,
                inner: Child::new(inner),
            },
            &mut ctx,
        )
        .expect("filter");
        assert_eq!(subjects(&ds, &seq, "s"), vec!["http://ex/e1".to_owned()]);
    }

    #[test]
    fn filter_negation_separates_false_from_error() {
        // The discrimination `filter_instant_difference_over_bgp` cannot make
        // on its own: `:e3`'s instant difference is a type error (mixed
        // timezone), not a `false` comparison, so it must be absent from
        // BOTH `FILTER(p)` and `FILTER(!p)` over the same predicate — a
        // `false` comparison would instead surface `:e3` under the negated
        // form. Both evaluations live in this one test so the discrimination
        // is asserted in a single place.
        let ds = temporal_graph();
        let cond = Expression::Greater(
            Child::new(Expression::arithmetic(
                Expression::Variable(Variable::new("end")),
                ArithmeticOperator::Subtract,
                Expression::Variable(Variable::new("start")),
            )),
            Child::new(typed_lit("P7D", XSD_DAYTIME_DURATION)),
        );

        let mut ctx_pos = EvalCtx::new(&ds);
        let inner_pos = bgp2("s", "http://ex/start", "start", "http://ex/end", "end");
        let seq_pos = eval(
            &GraphPattern::Filter {
                expr: cond.clone(),
                inner: Child::new(inner_pos),
            },
            &mut ctx_pos,
        )
        .expect("filter positive");
        let pos = subjects(&ds, &seq_pos, "s");

        let mut ctx_neg = EvalCtx::new(&ds);
        let inner_neg = bgp2("s", "http://ex/start", "start", "http://ex/end", "end");
        let seq_neg = eval(
            &GraphPattern::Filter {
                expr: Expression::Not(Child::new(cond)),
                inner: Child::new(inner_neg),
            },
            &mut ctx_neg,
        )
        .expect("filter negated");
        let neg = subjects(&ds, &seq_neg, "s");

        assert_eq!(pos, vec!["http://ex/e1".to_owned()]);
        assert_eq!(neg, vec!["http://ex/e2".to_owned()]);
        assert!(
            !pos.contains(&"http://ex/e2".to_owned()) && !neg.contains(&"http://ex/e1".to_owned()),
            "the positive and negated filters must be complementary over the errorless rows"
        );
        assert!(
            !pos.contains(&"http://ex/e3".to_owned()) && !neg.contains(&"http://ex/e3".to_owned()),
            ":e3 must be absent from BOTH results — its presence in neither is the proof \
             its timezone mix errored rather than compared false"
        );
    }

    #[test]
    fn filter_instant_plus_duration_over_bgp() {
        let ds = temporal_graph();
        let mut ctx = EvalCtx::new(&ds);
        // { ?s :start ?start ; :end ?end FILTER(?start + "P5D"^^xsd:dayTimeDuration > ?end) }
        // pins that a COMPUTED dateTime (the sum) flows back into `compare`
        // rather than only a literal or a bare variable.
        // :e1: 2024-03-01 + 5D = 2024-03-06, not > 2024-03-10 end -> excluded.
        // :e2: 2024-03-01 + 5D = 2024-03-06, > 2024-03-03 end -> included.
        // :e3: same shifted start, compared against a timezone-less end that
        // is unambiguously later -> determinate `false`, excluded.
        let inner = bgp2("s", "http://ex/start", "start", "http://ex/end", "end");
        let cond = Expression::Greater(
            Child::new(Expression::arithmetic(
                Expression::Variable(Variable::new("start")),
                ArithmeticOperator::Add,
                typed_lit("P5D", XSD_DAYTIME_DURATION),
            )),
            Child::new(Expression::Variable(Variable::new("end"))),
        );
        let seq = eval(
            &GraphPattern::Filter {
                expr: cond,
                inner: Child::new(inner),
            },
            &mut ctx,
        )
        .expect("filter");
        assert_eq!(subjects(&ds, &seq, "s"), vec!["http://ex/e2".to_owned()]);
    }

    #[test]
    fn filter_over_a_bound_duration_round_trips_through_interning() {
        let ds = temporal_graph();
        let mut ctx = EvalCtx::new(&ds);
        // { ?s :start ?start ; :end ?end . BIND(?end - ?start AS ?len)
        //   FILTER(?len / "P1D"^^xsd:dayTimeDuration >= 7) }
        // The minted `?len` duration is interned as a term, read back,
        // re-parsed, and fed to a second operator (`/`) — a lexical that
        // emits correctly but does not re-parse fails ONLY here.
        // :e1: 9D / 1D = 9 >= 7 -> included. :e2: 2D / 1D = 2 -> excluded.
        // :e3: ?len is unbound (the subtraction errored), so the FILTER
        // predicate is unbound too -> excluded.
        let inner = bgp2("s", "http://ex/start", "start", "http://ex/end", "end");
        let bound = GraphPattern::Extend {
            inner: Child::new(inner),
            variable: Variable::new("len"),
            expression: Expression::arithmetic(
                Expression::Variable(Variable::new("end")),
                ArithmeticOperator::Subtract,
                Expression::Variable(Variable::new("start")),
            ),
        };
        let cond = Expression::GreaterOrEqual(
            Child::new(Expression::arithmetic(
                Expression::Variable(Variable::new("len")),
                ArithmeticOperator::Divide,
                typed_lit("P1D", XSD_DAYTIME_DURATION),
            )),
            Child::new(typed_lit("7", XINT)),
        );
        let seq = eval(
            &GraphPattern::Filter {
                expr: cond,
                inner: Child::new(bound),
            },
            &mut ctx,
        )
        .expect("filter");
        assert_eq!(subjects(&ds, &seq, "s"), vec!["http://ex/e1".to_owned()]);
    }

    #[test]
    fn filter_duration_equality_over_bgp() {
        let ds = temporal_graph();
        let mut ctx = EvalCtx::new(&ds);
        // { ?s :period ?period FILTER(?period = "P30D"^^xsd:duration) }
        // :p1's period is "P1M" — value-unequal to "P30D" (`P1M = P30D` is
        // `false`, not an error: duration `=` is total). :p2's is "P30D"
        // itself.
        let inner = bgp1("s", "http://ex/period", "period");
        let cond = Expression::Equal(
            Child::new(Expression::Variable(Variable::new("period"))),
            Child::new(typed_lit("P30D", XSD_DURATION)),
        );
        let seq = eval(
            &GraphPattern::Filter {
                expr: cond,
                inner: Child::new(inner),
            },
            &mut ctx,
        )
        .expect("filter");
        assert_eq!(subjects(&ds, &seq, "s"), vec!["http://ex/p2".to_owned()]);
    }

    #[test]
    fn filter_duration_equality_negated_over_bgp() {
        // Before duration `=` was made total, this comparison errored for
        // BOTH operands rather than answering `false` for the unequal pair —
        // a type error here would exclude :p1 from both filters, so this
        // negated form would have returned [] instead of [:p1].
        let ds = temporal_graph();
        let mut ctx = EvalCtx::new(&ds);
        // { ?s :period ?period FILTER(!(?period = "P30D"^^xsd:duration)) }
        let inner = bgp1("s", "http://ex/period", "period");
        let cond = Expression::Not(Child::new(Expression::Equal(
            Child::new(Expression::Variable(Variable::new("period"))),
            Child::new(typed_lit("P30D", XSD_DURATION)),
        )));
        let seq = eval(
            &GraphPattern::Filter {
                expr: cond,
                inner: Child::new(inner),
            },
            &mut ctx,
        )
        .expect("filter");
        assert_eq!(subjects(&ds, &seq, "s"), vec!["http://ex/p1".to_owned()]);
    }

    // ---- ENCODE_FOR_URI -----------------------------------------------------

    #[test]
    fn encode_for_uri_basic() {
        let ds = empty_ds();
        let expr = Expression::FunctionCall(Function::EncodeForUri, vec![lit("a b/c")].into());
        assert_eq!(lex(&ds, &expr), Some("a%20b%2Fc".to_owned()));
    }

    // ---- hash functions -------------------------------------------------

    use purrdf_xsd::datatype::XSD_DATE_TIME as XSD_DATETIME;

    #[test]
    fn md5_abc() {
        let ds = empty_ds();
        let expr = Expression::FunctionCall(Function::Md5, vec![lit("abc")].into());
        assert_eq!(
            lex(&ds, &expr),
            Some("900150983cd24fb0d6963f7d28e17f72".to_owned())
        );
    }

    #[test]
    fn sha1_abc() {
        let ds = empty_ds();
        let expr = Expression::FunctionCall(Function::Sha1, vec![lit("abc")].into());
        assert_eq!(
            lex(&ds, &expr),
            Some("a9993e364706816aba3e25717850c26c9cd0d89d".to_owned())
        );
    }

    #[test]
    fn sha256_abc() {
        let ds = empty_ds();
        let expr = Expression::FunctionCall(Function::Sha256, vec![lit("abc")].into());
        assert_eq!(
            lex(&ds, &expr),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_owned())
        );
    }

    // ---- SEP-0008 SHA-3 known-answer vectors ------------------------------

    /// The three NIST FIPS 202 example messages every SHA-3 known-answer table
    /// is published against: the empty message, `"abc"` (24 bits), and the
    /// 896-bit message. Kept in one place so a digest size cannot be pinned
    /// against a *different* message than its siblings.
    const KAT_MESSAGES: [&str; 3] = [
        "",
        "abc",
        "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
    ];

    /// Assert `func` reproduces the three published digests for
    /// [`KAT_MESSAGES`], in order.
    fn assert_kat(func: &Function, expected: [&str; 3]) {
        let ds = empty_ds();
        for (message, want) in KAT_MESSAGES.iter().zip(expected) {
            let expr = Expression::FunctionCall(func.clone(), vec![lit(message)].into());
            assert_eq!(
                lex(&ds, &expr).as_deref(),
                Some(want),
                "{func:?} of {message:?} does not match its published FIPS 202 vector"
            );
        }
    }

    #[test]
    fn sha3_224_matches_the_published_fips_202_vectors() {
        assert_kat(
            &Function::Sha3_224,
            [
                "6b4e03423667dbb73b6e15454f0eb1abd4597f9a1b078e3f5b5a6bc7",
                "e642824c3f8cf24ad09234ee7d3c766fc9a3a5168d0c94ad73b46fdf",
                "8a24108b154ada21c9fd5574494479ba5c7e7ab76ef264ead0fcce33",
            ],
        );
    }

    #[test]
    fn sha3_256_matches_the_published_fips_202_vectors() {
        assert_kat(
            &Function::Sha3_256,
            [
                "a7ffc6f8bf1ed76651c14756a061d662f580ff4de43b49fa82d80a4b80f8434a",
                "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532",
                "41c0dba2a9d6240849100376a8235e2c82e1b9998a999e21db32dd97496d3376",
            ],
        );
    }

    #[test]
    fn sha3_384_matches_the_published_fips_202_vectors() {
        assert_kat(
            &Function::Sha3_384,
            [
                "0c63a75b845e4f7d01107d852e4c2485c51a50aaaa94fc61995e71bbee983a2ac371383\
                 1264adb47fb6bd1e058d5f004",
                "ec01498288516fc926459f58e2c6ad8df9b473cb0fc08c2596da7cf0e49be4b298d88ce\
                 a927ac7f539f1edf228376d25",
                "991c665755eb3a4b6bbdfb75c78a492e8c56a22c5c4d7e429bfdbc32b9d4ad5aa04a1f0\
                 76e62fea19eef51acd0657c22",
            ],
        );
    }

    #[test]
    fn sha3_512_matches_the_published_fips_202_vectors() {
        assert_kat(
            &Function::Sha3_512,
            [
                "a69f73cca23a9ac5c8b567dc185a756e97c982164fe25859e0d1dcc1475c80a615b2123\
                 af1f5f94c11e3e9402c3ac558f500199d95b6d3e301758586281dcd26",
                "b751850b1a57168a5693cd924b6b096e08f621827444f70d884f5d0240d2712e10e116e\
                 9192af3c91a7ec57647e3934057340b4cf408d5a56592f8274eec53f0",
                "04a371e84ecfb5b8b77cb48610fca8182dd457ce6f326a0fd3d7ec2f1e91636dee691fb\
                 e0c985302ba1b0d8dc78c086346b533b49c030d99a27daf1139d6e75e",
            ],
        );
    }

    /// The four SHA-3 sizes must be four DIFFERENT functions: a dispatch table
    /// that routed two of them to the same digest would still pass each
    /// individual vector test only if the vectors were wrong, but this pins the
    /// distinctness (and the digest LENGTHS) independently of the vectors.
    #[test]
    fn the_four_sha3_sizes_are_distinct_and_correctly_sized() {
        let ds = empty_ds();
        let digests: Vec<String> = [
            Function::Sha3_224,
            Function::Sha3_256,
            Function::Sha3_384,
            Function::Sha3_512,
        ]
        .into_iter()
        .map(|f| {
            lex(&ds, &Expression::FunctionCall(f, vec![lit("abc")].into())).expect("a SHA-3 digest")
        })
        .collect();
        // Two hex chars per octet: 224/256/384/512 bits → 56/64/96/128 chars.
        assert_eq!(
            digests.iter().map(String::len).collect::<Vec<_>>(),
            vec![56, 64, 96, 128]
        );
        let unique: std::collections::BTreeSet<&String> = digests.iter().collect();
        assert_eq!(
            unique.len(),
            4,
            "the four SHA-3 sizes collided: {digests:?}"
        );
    }

    /// SEP-0008 keeps the SHA1/SHA256 call convention, whose error contract is
    /// "not a string argument → an expression error". A non-literal argument
    /// must therefore be an error, not a digest of its lexical form.
    #[test]
    fn sha3_over_a_non_string_argument_is_an_expression_error() {
        let ds = empty_ds();
        for f in [
            Function::Sha3_224,
            Function::Sha3_256,
            Function::Sha3_384,
            Function::Sha3_512,
        ] {
            let expr = Expression::FunctionCall(
                f.clone(),
                vec![Expression::NamedNode(
                    NamedNode::new("http://example.org/s").expect("a valid test IRI"),
                )]
                .into(),
            );
            assert_eq!(lex(&ds, &expr), None, "{f:?} over an IRI must error");
        }
    }

    /// The hash built-ins read their argument through the BORROWING accessor
    /// (`plain_string_arg_ref`) rather than the cloning one, and take exactly the
    /// arguments their signatures name (SPARQL 1.1 §17.4.6, SEP-0008): a simple
    /// literal and an explicitly `xsd:string`-typed one hash to the same digest of
    /// the lexical form, while an `rdf:langString`, an RDF 1.2 `rdf:dirLangString`
    /// and a non-string literal are expression errors. This pins both halves across
    /// all nine hash functions, so neither a wider nor a narrower accessor passes.
    #[test]
    fn every_hash_builtin_accepts_exactly_simple_literals_by_reference() {
        let ds = empty_ds();
        let functions = [
            Function::Md5,
            Function::Sha1,
            Function::Sha256,
            Function::Sha384,
            Function::Sha512,
            Function::Sha3_224,
            Function::Sha3_256,
            Function::Sha3_384,
            Function::Sha3_512,
        ];
        for f in functions {
            let baseline = lex(
                &ds,
                &Expression::FunctionCall(f.clone(), vec![lit("abc")].into()),
            )
            .unwrap_or_else(|| panic!("{f:?} must hash a simple literal"));
            assert_eq!(
                lex(
                    &ds,
                    &Expression::FunctionCall(
                        f.clone(),
                        vec![typed_lit("abc", "http://www.w3.org/2001/XMLSchema#string")].into()
                    )
                )
                .as_deref(),
                Some(baseline.as_str()),
                "{f:?} must hash an xsd:string's lexical form as a simple literal's"
            );
            for refused in [
                Expression::Literal(Literal::new_lang("abc", "en", None)),
                Expression::Literal(Literal::new_lang(
                    "abc",
                    "en",
                    Some(purrdf_sparql_algebra::BaseDirection::Ltr),
                )),
                typed_lit("1", "http://www.w3.org/2001/XMLSchema#integer"),
            ] {
                assert_eq!(
                    lex(
                        &ds,
                        &Expression::FunctionCall(f.clone(), vec![refused.clone()].into())
                    ),
                    None,
                    "{f:?} over {refused:?} must be an expression error"
                );
            }
        }
    }

    // ---- date/time component extraction --------------------------------

    #[test]
    fn year_month_day_over_datetime() {
        let ds = empty_ds();
        let dt = typed_lit("2024-03-15T10:30:00Z", XSD_DATETIME);
        let year = Expression::FunctionCall(Function::Year, vec![dt.clone()].into());
        let month = Expression::FunctionCall(Function::Month, vec![dt.clone()].into());
        let day = Expression::FunctionCall(Function::Day, vec![dt].into());
        assert_eq!(lex(&ds, &year), Some("2024".to_owned()));
        assert_eq!(lex(&ds, &month), Some("3".to_owned()));
        assert_eq!(lex(&ds, &day), Some("15".to_owned()));
    }

    #[test]
    fn hours_minutes_seconds_over_datetime() {
        let ds = empty_ds();
        let dt = typed_lit("2024-03-15T10:30:45Z", XSD_DATETIME);
        let hours = Expression::FunctionCall(Function::Hours, vec![dt.clone()].into());
        let minutes = Expression::FunctionCall(Function::Minutes, vec![dt.clone()].into());
        let seconds = Expression::FunctionCall(Function::Seconds, vec![dt].into());
        assert_eq!(lex(&ds, &hours), Some("10".to_owned()));
        assert_eq!(lex(&ds, &minutes), Some("30".to_owned()));
        // SECONDS returns the seconds part of the lexical form, as xsd:decimal.
        assert_eq!(lex(&ds, &seconds), Some("45".to_owned()));
    }

    /// `SECONDS` is "the seconds part of the lexical form of arg": the two-digit
    /// field, so zero seconds are `00`, a single-digit second keeps its leading
    /// zero, and a fraction is kept. Its neighbour, a computed whole decimal,
    /// carries a point instead.
    #[test]
    fn seconds_is_the_seconds_field_of_the_lexical_form() {
        let ds = empty_ds();
        for (lexical, datatype, expected) in [
            ("2023-12-25T10:30:00", XSD_DATETIME, "00"),
            ("2023-12-25T10:30:05Z", XSD_DATETIME, "05"),
            ("10:30:13.815", XSD_TIME, "13.815"),
            // The field as written: trailing zeros and the zone survive.
            ("2023-12-25T10:30:05.500", XSD_DATETIME, "05.500"),
            ("10:30:00.250", XSD_TIME, "00.250"),
            ("2023-12-25T10:30:05.500-05:00", XSD_DATETIME, "05.500"),
            ("-0044-03-15T10:30:07.0Z", XSD_DATETIME, "07.0"),
        ] {
            let seconds = Expression::FunctionCall(
                Function::Seconds,
                vec![typed_lit(lexical, datatype)].into(),
            );
            assert_eq!(lex(&ds, &seconds).as_deref(), Some(expected), "{lexical}");
        }
        let whole = Expression::FunctionCall(Function::Ceil, vec![typed_lit("0.5", XDEC)].into());
        assert_eq!(lex(&ds, &whole).as_deref(), Some("1.0"));
    }

    #[test]
    fn seconds_extracts_wide_fraction_from_borrowed_temporal_owner() {
        let ds = empty_ds();
        let seconds = format!("45.{}1", "0".repeat(1000));
        for (lexical, datatype) in [
            (format!("2024-03-15T10:30:{seconds}Z"), XSD_DATETIME),
            (format!("10:30:{seconds}Z"), XSD_TIME),
        ] {
            let source = typed_lit(&lexical, datatype);
            let expression = Expression::FunctionCall(Function::Seconds, vec![source].into());
            assert_eq!(lex(&ds, &expression).as_deref(), Some(seconds.as_str()));
        }
    }

    #[test]
    fn timezone_returns_daytime_duration() {
        let ds = empty_ds();
        // +05:30 offset → "PT5H30M"
        let dt = typed_lit("2024-03-15T10:30:00+05:30", XSD_DATETIME);
        let tz = Expression::FunctionCall(Function::Timezone, vec![dt].into());
        let result = lex(&ds, &tz).expect("timezone result");
        assert_eq!(result, "PT5H30M");
    }

    #[test]
    fn timezone_utc_returns_pt0s() {
        let ds = empty_ds();
        let dt = typed_lit("2024-03-15T10:30:00Z", XSD_DATETIME);
        let tz = Expression::FunctionCall(Function::Timezone, vec![dt].into());
        assert_eq!(lex(&ds, &tz), Some("PT0S".to_owned()));
    }

    #[test]
    fn tz_function_returns_string() {
        let ds = empty_ds();
        let dt_utc = typed_lit("2024-03-15T10:30:00Z", XSD_DATETIME);
        let dt_off = typed_lit("2024-03-15T10:30:00+05:30", XSD_DATETIME);
        let dt_none = typed_lit("2024-03-15T10:30:00", XSD_DATETIME);
        let tz_utc = Expression::FunctionCall(Function::Tz, vec![dt_utc].into());
        let tz_off = Expression::FunctionCall(Function::Tz, vec![dt_off].into());
        let tz_none = Expression::FunctionCall(Function::Tz, vec![dt_none].into());
        assert_eq!(lex(&ds, &tz_utc), Some("Z".to_owned()));
        assert_eq!(lex(&ds, &tz_off), Some("+05:30".to_owned()));
        assert_eq!(lex(&ds, &tz_none), Some(String::new()));
    }

    // ---- ADJUST(value, timezone) -------------------------------------------
    //
    // The SPARQL 1.2 Query specification's Functions on Dates and Times table
    // (SEP-0002) maps ADJUST onto `fn:adjust-*-to-timezone` (XPath and XQuery
    // Functions and Operators §9.6); see `Function::Adjust` and
    // `adjust_timezone_arg` for the full source trail.

    use purrdf_xsd::datatype::XSD_DATE;
    use purrdf_xsd::datatype::XSD_DAY_TIME_DURATION as XSD_DAYTIME_DURATION;
    use purrdf_xsd::datatype::XSD_TIME;
    use purrdf_xsd::datatype::XSD_YEAR_MONTH_DURATION as XSD_YEARMONTH_DURATION;

    fn adjust(value: Expression, timezone: Expression) -> Expression {
        Expression::FunctionCall(Function::Adjust, vec![value, timezone].into())
    }

    /// The (lexical, datatype) pair of an evaluated constant expression.
    fn lex_and_dt(ds: &RdfDataset, expr: &Expression) -> Option<(String, String)> {
        let mut ctx = EvalCtx::new(ds);
        let schema = VarSchema::default();
        let term = eval_expr(expr, &[], &schema, &mut ctx).expect("eval")?;
        match value_of(&ctx, term).unwrap() {
            TermValue::Literal {
                lexical_form,
                datatype,
                ..
            } => Some((lexical_form, datatype)),
            _ => None,
        }
    }

    #[test]
    fn adjust_datetime_shifts_an_existing_timezone() {
        let ds = empty_ds();
        // 10:30+05:30 (UTC 05:00) shifted to +01:00 → local 06:00.
        let e = adjust(
            typed_lit("2024-03-15T10:30:00+05:30", XSD_DATETIME),
            typed_lit("PT1H", XSD_DAYTIME_DURATION),
        );
        let (lex, dt) = lex_and_dt(&ds, &e).expect("adjust result");
        assert_eq!(lex, "2024-03-15T06:00:00+01:00");
        assert_eq!(dt, XSD_DATETIME);
    }

    #[test]
    fn adjust_datetime_attaches_to_a_tzless_value_without_shifting() {
        let ds = empty_ds();
        let e = adjust(
            typed_lit("2024-03-15T10:30:00", XSD_DATETIME),
            typed_lit("PT1H", XSD_DAYTIME_DURATION),
        );
        let (lex, _) = lex_and_dt(&ds, &e).expect("adjust result");
        assert_eq!(lex, "2024-03-15T10:30:00+01:00");
    }

    #[test]
    fn adjust_datetime_empty_string_removes_the_timezone() {
        let ds = empty_ds();
        // SPARQL has no empty sequence; the empty simple literal is the
        // ADJUST() stand-in for `fn:adjust-dateTime-to-timezone`'s
        // empty-`$timezone` "remove" case.
        let e = adjust(
            typed_lit("2024-03-15T10:30:00+05:30", XSD_DATETIME),
            lit(""),
        );
        let (lex, dt) = lex_and_dt(&ds, &e).expect("adjust result");
        assert_eq!(lex, "2024-03-15T10:30:00");
        assert_eq!(dt, XSD_DATETIME);
    }

    #[test]
    fn adjust_date_shifts_and_can_roll_the_day() {
        let ds = empty_ds();
        // `$timezone` is the ABSOLUTE target offset (per `fn:adjust-date-to-
        // timezone`): the date's own midnight is shifted by (target - source),
        // and any negative delta rolls the date back a day.
        let e = adjust(
            typed_lit("2024-03-15+01:00", XSD_DATE),
            typed_lit("-PT1H", XSD_DAYTIME_DURATION),
        );
        let (lex, dt) = lex_and_dt(&ds, &e).expect("adjust result");
        assert_eq!(lex, "2024-03-14-01:00");
        assert_eq!(dt, XSD_DATE);
    }

    #[test]
    fn adjust_date_removal() {
        let ds = empty_ds();
        let e = adjust(typed_lit("2024-03-15-07:00", XSD_DATE), lit(""));
        let (lex, _) = lex_and_dt(&ds, &e).expect("adjust result");
        assert_eq!(lex, "2024-03-15");
    }

    #[test]
    fn adjust_time_shifts_and_removes() {
        let ds = empty_ds();
        let shift = adjust(
            typed_lit("10:30:00+05:30", XSD_TIME),
            typed_lit("PT1H", XSD_DAYTIME_DURATION),
        );
        let (lex, dt) = lex_and_dt(&ds, &shift).expect("adjust result");
        assert_eq!(lex, "06:00:00+01:00");
        assert_eq!(dt, XSD_TIME);

        let removed = adjust(typed_lit("10:30:00+05:30", XSD_TIME), lit(""));
        let (lex, _) = lex_and_dt(&ds, &removed).expect("adjust result");
        assert_eq!(lex, "10:30:00");
    }

    #[test]
    fn adjust_out_of_range_timezone_is_a_type_error() {
        let ds = empty_ds();
        let e = adjust(
            typed_lit("2024-03-15T10:30:00Z", XSD_DATETIME),
            typed_lit("PT15H", XSD_DAYTIME_DURATION), // beyond ±14:00
        );
        assert_eq!(lex(&ds, &e), None);
    }

    #[test]
    fn adjust_non_whole_minute_timezone_is_a_type_error() {
        let ds = empty_ds();
        let e = adjust(
            typed_lit("2024-03-15T10:30:00Z", XSD_DATETIME),
            typed_lit("PT1H0M30S", XSD_DAYTIME_DURATION),
        );
        assert_eq!(lex(&ds, &e), None);
    }

    #[test]
    fn adjust_yearmonth_duration_second_arg_is_a_type_error() {
        let ds = empty_ds();
        // A nonzero-month duration can never be a timezone offset, regardless
        // of its lexical subtype tag — `adjust_timezone_arg` checks `months()`
        // by value, not the `xsd:yearMonthDuration` tag specifically.
        let e = adjust(
            typed_lit("2024-03-15T10:30:00Z", XSD_DATETIME),
            typed_lit("P1Y", XSD_YEARMONTH_DURATION),
        );
        assert_eq!(lex(&ds, &e), None);
    }

    #[test]
    fn adjust_non_temporal_first_arg_is_a_type_error() {
        let ds = empty_ds();
        let e = adjust(lit("not a date"), typed_lit("PT1H", XSD_DAYTIME_DURATION));
        assert_eq!(lex(&ds, &e), None);
    }

    // ---- SEP-0002 date/time/duration arithmetic, wired through `+ - * /` --

    use purrdf_xsd::datatype::XSD_DURATION;

    #[test]
    fn datetime_plus_year_month_duration_clamps_to_month_end() {
        let ds = empty_ds();
        // 2024-01-31 + P1M must clamp to the TARGET month's last day AND land
        // on that month's leap day — "add 30 days" would give 2024-03-02,
        // which passes neither.
        let e = Expression::arithmetic(
            typed_lit("2024-01-31T00:00:00", XSD_DATETIME),
            ArithmeticOperator::Add,
            typed_lit("P1M", XSD_YEARMONTH_DURATION),
        );
        let (lex, dt) = lex_and_dt(&ds, &e).expect("dateTime + yearMonthDuration");
        assert_eq!(lex, "2024-02-29T00:00:00");
        assert_eq!(dt, XSD_DATETIME);
    }

    #[test]
    fn duration_plus_datetime_is_commuted() {
        let ds = empty_ds();
        let dt = typed_lit("2024-01-31T00:00:00", XSD_DATETIME);
        let dur = typed_lit("P1D", XSD_DAYTIME_DURATION);
        let forward = Expression::arithmetic(dt.clone(), ArithmeticOperator::Add, dur.clone());
        let commuted = Expression::arithmetic(dur, ArithmeticOperator::Add, dt);
        let (flex, fdt) = lex_and_dt(&ds, &forward).expect("dateTime + duration");
        let (clex, cdt) = lex_and_dt(&ds, &commuted).expect("duration + dateTime");
        assert_eq!(flex, "2024-02-01T00:00:00");
        assert_eq!(clex, flex);
        assert_eq!(fdt, XSD_DATETIME);
        assert_eq!(cdt, fdt);
    }

    #[test]
    fn datetime_minus_duration_is_not_commutative() {
        let ds = empty_ds();
        // `-` has no commuted row: `duration - instant` is meaningless, even
        // though `instant - duration` (not tested here) is well-defined.
        let e = Expression::arithmetic(
            typed_lit("P1M", XSD_YEARMONTH_DURATION),
            ArithmeticOperator::Subtract,
            typed_lit("2024-01-31T00:00:00", XSD_DATETIME),
        );
        assert_eq!(lex(&ds, &e), None);
    }

    #[test]
    fn instant_difference_is_signed() {
        let ds = empty_ds();
        // earlier - later must be NEGATIVE; a `|a - b|` implementation would
        // pass an unsigned variant of this test but not this one.
        let e = Expression::arithmetic(
            typed_lit("2001-01-01T10:00:00Z", XSD_DATETIME),
            ArithmeticOperator::Subtract,
            typed_lit("2001-01-10T10:00:00Z", XSD_DATETIME),
        );
        let (lex, dt) = lex_and_dt(&ds, &e).expect("instant difference");
        assert_eq!(lex, "-P9D");
        assert_eq!(dt, XSD_DAYTIME_DURATION);
    }

    #[test]
    fn timezone_mix_is_indeterminate() {
        let ds = empty_ds();
        let e = Expression::arithmetic(
            typed_lit("2001-01-01T10:00:00Z", XSD_DATETIME),
            ArithmeticOperator::Subtract,
            typed_lit("2001-01-01T10:00:00", XSD_DATETIME),
        );
        assert_eq!(lex(&ds, &e), None);
    }

    /// The positive control for `timezone_mix_is_indeterminate`: without this,
    /// an unbound result there could mean "untimezoned instants never
    /// subtract" rather than "a timezone MIX is indeterminate".
    #[test]
    fn two_untimezoned_instants_still_subtract() {
        let ds = empty_ds();
        let e = Expression::arithmetic(
            typed_lit("2001-01-10T10:00:00", XSD_DATETIME),
            ArithmeticOperator::Subtract,
            typed_lit("2001-01-01T10:00:00", XSD_DATETIME),
        );
        let (lex, dt) = lex_and_dt(&ds, &e).expect("untimezoned difference");
        assert_eq!(lex, "P9D");
        assert_eq!(dt, XSD_DAYTIME_DURATION);
    }

    #[test]
    fn zero_result_keeps_the_operand_subtype() {
        let ds = empty_ds();
        // Dual discriminator A: a zero-valued yearMonthDuration result must
        // canonicalize as "P0M", not the general-duration "PT0S".
        let e = Expression::arithmetic(
            typed_lit("P1Y", XSD_YEARMONTH_DURATION),
            ArithmeticOperator::Subtract,
            typed_lit("P1Y", XSD_YEARMONTH_DURATION),
        );
        let (lex, dt) = lex_and_dt(&ds, &e).expect("P1Y - P1Y");
        assert_eq!(lex, "P0M");
        assert_eq!(dt, XSD_YEARMONTH_DURATION);
    }

    #[test]
    fn mixed_subtype_sum_is_the_general_duration() {
        let ds = empty_ds();
        // Dual discriminator B: the components alone look exactly like a
        // pure yearMonthDuration ("P1M"); only the declared tags differ, and
        // that must be enough to force the general xsd:duration result.
        let e = Expression::arithmetic(
            typed_lit("P1M", XSD_YEARMONTH_DURATION),
            ArithmeticOperator::Add,
            typed_lit("PT0S", XSD_DAYTIME_DURATION),
        );
        let (lex, dt) = lex_and_dt(&ds, &e).expect("P1M + PT0S");
        assert_eq!(lex, "P1M");
        assert_eq!(dt, XSD_DURATION);
    }

    #[test]
    fn integer_times_duration_commuted() {
        let ds = empty_ds();
        // The two-discriminant case: a numeric LEFT operand inside a
        // temporal domain routes through the same op as the numeric-first
        // form, not through a plain single-discriminant numeric dispatch.
        let n = typed_lit("3", XINT);
        let dur = typed_lit("P1D", XSD_DAYTIME_DURATION);
        let forward = Expression::arithmetic(n.clone(), ArithmeticOperator::Multiply, dur.clone());
        let commuted = Expression::arithmetic(dur, ArithmeticOperator::Multiply, n);
        let (flex, fdt) = lex_and_dt(&ds, &forward).expect("3 * P1D");
        let (clex, cdt) = lex_and_dt(&ds, &commuted).expect("P1D * 3");
        assert_eq!(flex, "P3D");
        assert_eq!(clex, flex);
        assert_eq!(fdt, XSD_DAYTIME_DURATION);
        assert_eq!(cdt, fdt);
    }

    #[test]
    fn duration_times_a_double_factor_is_a_type_error() {
        let ds = empty_ds();
        use purrdf_xsd::datatype::XSD_DOUBLE;
        // The exact-tier rule: an inexact binary factor cannot scale an exact
        // duration without silent rounding, so this is a type error, not a
        // coerced multiplication.
        let dur = typed_lit("P1D", XSD_DAYTIME_DURATION);
        let by_double = Expression::arithmetic(
            dur.clone(),
            ArithmeticOperator::Multiply,
            typed_lit("1.5", XSD_DOUBLE),
        );
        assert_eq!(lex(&ds, &by_double), None);
        // A NaN factor must stay a type error too, never coerce to zero.
        let by_nan = Expression::arithmetic(
            dur,
            ArithmeticOperator::Multiply,
            typed_lit("NaN", XSD_DOUBLE),
        );
        assert_eq!(lex(&ds, &by_nan), None);
    }

    #[test]
    fn numeric_divided_by_a_duration_is_a_type_error() {
        let ds = empty_ds();
        // Unlike `*`, `/` is not symmetric: `Nx / DUR` has no valid row even
        // though `DUR / Nx` does.
        let e = Expression::arithmetic(
            typed_lit("3", XINT),
            ArithmeticOperator::Divide,
            typed_lit("P1D", XSD_DAYTIME_DURATION),
        );
        assert_eq!(lex(&ds, &e), None);
    }

    /// Unary plus is the identity: the operand's own spelling, stored or computed.
    /// Its neighbour, unary minus, computes a decimal and so carries its point.
    #[test]
    fn unary_plus_keeps_its_operand_spelling() {
        let ds = empty_ds();
        let plus = |operand| Expression::UnaryPlus(Child::new(operand));
        assert_eq!(
            lex(&ds, &plus(typed_lit("4.0", XDEC))).as_deref(),
            Some("4.0")
        );
        assert_eq!(lex(&ds, &plus(typed_lit("4", XDEC))).as_deref(), Some("4"));
        assert_eq!(
            lex(&ds, &plus(typed_lit("+04", XINT))).as_deref(),
            Some("+04")
        );
        let computed = Expression::arithmetic(
            typed_lit("1.5", XDEC),
            ArithmeticOperator::Add,
            typed_lit("2.5", XDEC),
        );
        assert_eq!(lex(&ds, &computed).as_deref(), Some("4.0"));
        assert_eq!(lex(&ds, &plus(computed)).as_deref(), Some("4.0"));
        let minus = Expression::UnaryMinus(Child::new(typed_lit("4", XDEC)));
        assert_eq!(lex(&ds, &minus).as_deref(), Some("-4.0"));
        // Neighbours: a non-numeric operand and an ill-typed numeral are errors.
        assert_eq!(lex(&ds, &plus(typed_lit("4", XSD_STRING))), None);
        assert_eq!(lex(&ds, &plus(typed_lit("four", XINT))), None);
    }

    /// `STR` keeps the spelling of a computed decimal (`4.0`); the `xsd:string`
    /// cast is XPath `fn:string` of its value (`4`). Both are documented.
    #[test]
    fn str_keeps_a_computed_spelling_and_the_string_cast_does_not() {
        let ds = empty_ds();
        let computed = || {
            Expression::arithmetic(
                typed_lit("1.5", XDEC),
                ArithmeticOperator::Add,
                typed_lit("2.5", XDEC),
            )
        };
        let str_of = Expression::FunctionCall(Function::Str, vec![computed()].into());
        assert_eq!(lex(&ds, &str_of).as_deref(), Some("4.0"));
        let cast = Expression::FunctionCall(
            Function::Custom(NamedNode::new_unchecked(XSD_STRING)),
            vec![computed()].into(),
        );
        assert_eq!(lex(&ds, &cast).as_deref(), Some("4"));
    }

    #[test]
    fn unary_minus_on_a_duration_round_trips() {
        let ds = empty_ds();
        let d = typed_lit("P1Y2M", XSD_YEARMONTH_DURATION);
        let neg = Expression::UnaryMinus(Child::new(d));
        let (lex1, dt1) = lex_and_dt(&ds, &neg).expect("-(P1Y2M)");
        assert_eq!(lex1, "-P1Y2M");
        assert_eq!(dt1, XSD_YEARMONTH_DURATION);
        // -(-d) == d, evaluated as one nested expression.
        let double_neg = Expression::UnaryMinus(Child::new(neg));
        let (lex2, dt2) = lex_and_dt(&ds, &double_neg).expect("-(-(P1Y2M))");
        assert_eq!(lex2, "P1Y2M");
        assert_eq!(dt2, XSD_YEARMONTH_DURATION);
    }

    #[test]
    fn duration_equality_is_total_while_ordering_stays_indeterminate() {
        let ds = empty_ds();
        // "P1M" and "P30D" are value-incommensurable, so `<`/`>` stay
        // unbound — but `=` is total over the general xsd:duration and must
        // answer a bound `false`. An `=`-only test could pass even if the
        // fix landed in `value_cmp` instead of `sparql_value_eq`; this test
        // pins both outcomes side by side.
        let a = typed_lit("P1M", XSD_DURATION);
        let b = typed_lit("P30D", XSD_DURATION);
        let eq = Expression::Equal(Child::new(a.clone()), Child::new(b.clone()));
        assert_eq!(ebv(&ds, &eq), Some(false));
        let lt = Expression::Less(Child::new(a), Child::new(b));
        assert_eq!(ebv(&ds, &lt), None);
    }

    #[test]
    fn time_plus_duration_wraps_midnight() {
        let ds = empty_ds();
        // The only pin of `time`'s CyclicDay second-action through this
        // dispatch: crossing midnight in either direction must wrap, not
        // error or clamp.
        let forward = Expression::arithmetic(
            typed_lit("23:00:00", XSD_TIME),
            ArithmeticOperator::Add,
            typed_lit("PT2H", XSD_DAYTIME_DURATION),
        );
        let (flex, fdt) = lex_and_dt(&ds, &forward).expect("23:00:00 + PT2H");
        assert_eq!(flex, "01:00:00");
        assert_eq!(fdt, XSD_TIME);

        let backward = Expression::arithmetic(
            typed_lit("01:00:00", XSD_TIME),
            ArithmeticOperator::Subtract,
            typed_lit("PT2H", XSD_DAYTIME_DURATION),
        );
        let (blex, bdt) = lex_and_dt(&ds, &backward).expect("01:00:00 - PT2H");
        assert_eq!(blex, "23:00:00");
        assert_eq!(bdt, XSD_TIME);
    }

    // ---- NOW() with fixed ctx.now -----------------------------------------

    #[test]
    fn now_returns_ctx_now() {
        let ds = empty_ds();
        // Override now with a known value for deterministic testing.
        let known_dt = purrdf_xsd::datetime_from_unix_seconds(0);
        let mut ctx = EvalCtx::new(&ds).with_now(XsdValue::DateTime(known_dt));
        let schema = VarSchema::default();
        let expr = Expression::FunctionCall(Function::Now, vec![].into());
        let term = eval_expr(&expr, &[], &schema, &mut ctx)
            .expect("NOW()")
            .expect("some");
        match value_of(&ctx, term).unwrap() {
            TermValue::Literal { lexical_form, .. } => {
                assert_eq!(lexical_form, "1970-01-01T00:00:00Z");
            }
            other => panic!("expected literal, got {other:?}"),
        }
    }

    #[test]
    fn calendar_constructor_casts_use_values_and_refuse_invalid_sources() {
        use XsdDatatype as D;
        let ds = empty_ds();
        for (source, lexical, target, expected) in [
            (
                D::DateTime,
                "2026-10-04T12:00:00Z",
                D::Date,
                Some("2026-10-04Z"),
            ),
            (
                D::Date,
                "2026-10-04",
                D::DateTime,
                Some("2026-10-04T00:00:00"),
            ),
            (
                D::Date,
                "2026-10-04+05:30",
                D::DateTime,
                Some("2026-10-04T00:00:00+05:30"),
            ),
            (
                D::DateTime,
                "2024-12-31T24:00:00-05:00",
                D::Date,
                Some("2025-01-01-05:00"),
            ),
            (
                D::DateTime,
                "2026-10-04T12:00:00.125Z",
                D::Time,
                Some("12:00:00.125Z"),
            ),
            (
                D::DateTime,
                "2026-10-04T12:00:00Z",
                D::DateTimeStamp,
                Some("2026-10-04T12:00:00Z"),
            ),
            (D::DateTime, "2026-10-04T12:00:00", D::DateTimeStamp, None),
            (
                D::DateTime,
                "2026-10-04T12:00:00.123456789012345678901Z",
                D::DateTimeStamp,
                Some("2026-10-04T12:00:00.123456789012345678901Z"),
            ),
            (
                D::DateTimeStamp,
                "2026-10-04T12:00:00+05:30",
                D::DateTime,
                Some("2026-10-04T12:00:00+05:30"),
            ),
            (D::DateTimeStamp, "2026-10-04T12:00:00", D::Date, None),
            (
                D::Date,
                "2026-10-04Z",
                D::DateTimeStamp,
                Some("2026-10-04T00:00:00Z"),
            ),
            (
                D::String,
                "2026-10-04T12:00:00Z",
                D::DateTimeStamp,
                Some("2026-10-04T12:00:00Z"),
            ),
            (D::String, "2026-10-04T12:00:00", D::DateTimeStamp, None),
            (D::Date, "2026-10-04Z", D::GMonthDay, Some("--10-04Z")),
            (D::String, "2026-10-04Z", D::Date, Some("2026-10-04Z")),
            (D::Integer, "2026", D::GYear, None),
            (D::Boolean, "1", D::GYear, None),
            (D::HexBinary, "2026", D::GYear, None),
            (D::Time, "12:00:00Z", D::Date, None),
            (D::Date, "2026-10-04Z", D::Time, None),
            (D::GYearMonth, "2026-10Z", D::Date, None),
            (D::DateTime, "2026-10-04Z", D::Date, None),
            (D::Date, "2026-10-04T12:00:00Z", D::DateTime, None),
        ] {
            let expr = Expression::FunctionCall(
                Function::Custom(NamedNode::new_unchecked(target.iri())),
                vec![typed_lit(lexical, source.iri())].into(),
            );
            assert_eq!(
                lex_and_dt(&ds, &expr),
                expected.map(|value| (value.to_owned(), target.iri().to_owned())),
                "{source:?} {lexical} → {target:?}"
            );
        }
        let unsupported = Expression::FunctionCall(
            Function::Custom(NamedNode::new_unchecked(D::Date.iri())),
            vec![typed_lit(
                "2026-10-04Z",
                "http://example.org/custom-calendar",
            )]
            .into(),
        );
        assert_eq!(lex_and_dt(&ds, &unsupported), None);
    }

    #[test]
    fn date_constructor_of_now_keeps_the_fixed_context_date() {
        let ds = empty_ds();
        let mut ctx = EvalCtx::new(&ds).with_now(XsdValue::DateTime(
            purrdf_xsd::datetime_from_unix_seconds(0),
        ));
        let expr = Expression::FunctionCall(
            Function::Custom(NamedNode::new_unchecked(XsdDatatype::Date.iri())),
            vec![Expression::FunctionCall(Function::Now, vec![].into())].into(),
        );
        let term = eval_expr(&expr, &[], &VarSchema::default(), &mut ctx)
            .unwrap()
            .unwrap();
        assert_eq!(
            value_of(&ctx, term).unwrap(),
            typed("1970-01-01Z", XsdDatatype::Date.iri())
        );
    }
    #[test]
    fn xsd_float_double_cast_pins_xsd_1_0_positive_infinity() {
        // The operand-mapping rules pin XSD 1.0: `INF` casts, but the XSD 1.1
        // `+INF` spelling is a lexical error (the cast yields unbound).
        let ds = empty_ds();
        for dt in [
            "http://www.w3.org/2001/XMLSchema#double",
            "http://www.w3.org/2001/XMLSchema#float",
        ] {
            let cast = |lex: &str| {
                Expression::FunctionCall(
                    Function::Custom(NamedNode::new_unchecked(dt)),
                    vec![lit(lex)].into(),
                )
            };
            assert_eq!(
                lex(&ds, &cast("INF")).as_deref(),
                Some("INF"),
                "INF casts for <{dt}>"
            );
            assert_eq!(
                lex(&ds, &cast("+INF")),
                None,
                "+INF is a cast error for <{dt}>"
            );
        }
    }

    #[test]
    fn double_cast_of_a_double_typed_plus_inf_source_is_by_value() {
        // The lexical constructor from a string applies the XSD-1.0 rules (above),
        // but a numeric→numeric cast goes by VALUE (SPARQL 17.1): a source already
        // typed `xsd:double` carries the value +INF, and casting that value to
        // double is identity. So the two entry points differ by design.
        let ds = empty_ds();
        let dbl = "http://www.w3.org/2001/XMLSchema#double";
        let expr = Expression::FunctionCall(
            Function::Custom(NamedNode::new_unchecked(dbl)),
            vec![typed_lit("+INF", dbl)].into(),
        );
        assert_eq!(lex(&ds, &expr).as_deref(), Some("INF"));
    }

    #[test]
    fn integer_cast_of_a_decimal_truncates_exactly_past_2_pow_53() {
        // `12345678901234567.5` is not an integer lexical, so the cast goes by
        // value. Through `f64` its integer part rounded to `…568`; the exact
        // truncation keeps `…567`. The small neighbours, a negative truncation,
        // and a derived target's range check (a valid and a refused value) pin the
        // rest of the by-value integer cast.
        let ds = empty_ds();
        let dec = "http://www.w3.org/2001/XMLSchema#decimal";
        let cast = |target: &str, lexical: &str| {
            let expr = Expression::FunctionCall(
                Function::Custom(NamedNode::new_unchecked(target)),
                vec![typed_lit(lexical, dec)].into(),
            );
            lex(&ds, &expr)
        };
        let integer = "http://www.w3.org/2001/XMLSchema#integer";
        let byte = "http://www.w3.org/2001/XMLSchema#byte";
        assert_eq!(
            cast(integer, "12345678901234567.5").as_deref(),
            Some("12345678901234567")
        );
        assert_eq!(
            cast(integer, "-12345678901234567.9").as_deref(),
            Some("-12345678901234567")
        );
        assert_eq!(cast(integer, "2.5").as_deref(), Some("2"));
        assert_eq!(cast(integer, "-7.9").as_deref(), Some("-7"));
        assert_eq!(cast(integer, "-0.5").as_deref(), Some("0"));
        assert_eq!(cast(byte, "127.9").as_deref(), Some("127"));
        assert_eq!(cast(byte, "128.5"), None, "out of xsd:byte's range");
    }

    #[test]
    fn float_cast_of_an_exact_value_rounds_once() {
        // `(2^24 + 1) × 2^40 + 1` sits just above an `f32` halfway point, so the
        // correctly rounded float is `(2^24 + 2) × 2^40`; through `f64` the `+ 1`
        // is lost and the remaining tie rounds to the even `2^64`.
        let correct = f32::from_bits(((127 + 64) << 23) | 1);
        let digits = "18446745173221179393";
        let decimal = purrdf_xsd::parse(&format!("{digits}.0"), XsdDatatype::Decimal)
            .expect("decimal parses");
        let integer = purrdf_xsd::parse(digits, XsdDatatype::Integer).expect("integer parses");
        for source in [decimal, integer] {
            let Some(XsdValue::Float(cast)) = cast_numeric_value(&source, XsdDatatype::Float)
            else {
                panic!("float cast of {source:?}");
            };
            assert_eq!(cast.to_bits(), correct.to_bits(), "{source:?}");
            assert_ne!(
                (digits.parse::<f64>().expect("parses") as f32).to_bits(),
                correct.to_bits(),
                "the f64 detour rounds twice"
            );
            // The double cast of the same value is its own correctly rounded f64.
            let Some(XsdValue::Double(double)) = cast_numeric_value(&source, XsdDatatype::Double)
            else {
                panic!("double cast of {source:?}");
            };
            assert_eq!(
                double.to_bits(),
                digits.parse::<f64>().expect("parses").to_bits()
            );
        }
    }

    // ---- RAND() deterministic with fixed seed ------------------------------

    #[test]
    fn rand_deterministic_with_fixed_seed() {
        let ds = empty_ds();
        let mut ctx = EvalCtx::new(&ds).with_rng_seed(12345);
        let schema = VarSchema::default();
        let expr = Expression::FunctionCall(Function::Rand, vec![].into());
        // First call
        let t1 = eval_expr(&expr, &[], &schema, &mut ctx)
            .expect("rand1")
            .expect("some");
        let v1 = value_of(&ctx, t1).unwrap();
        // Second call with same seed-after-first
        let t2 = eval_expr(&expr, &[], &schema, &mut ctx)
            .expect("rand2")
            .expect("some");
        let v2 = value_of(&ctx, t2).unwrap();
        // Both must be xsd:double literals in [0, 1)
        if let TermValue::Literal {
            lexical_form: lex1, ..
        } = &v1
        {
            let f1: f64 = lex1.parse().unwrap_or(f64::NAN);
            assert!((0.0..1.0).contains(&f1), "first rand {f1} not in [0,1)");
        } else {
            panic!("rand1 not a literal");
        }
        if let TermValue::Literal {
            lexical_form: lex2, ..
        } = &v2
        {
            let f2: f64 = lex2.parse().unwrap_or(f64::NAN);
            assert!((0.0..1.0).contains(&f2), "second rand {f2} not in [0,1)");
        } else {
            panic!("rand2 not a literal");
        }
        // The two values must differ (`splitmix64` is not degenerate for non-zero seeds)
        assert_ne!(v1, v2, "rand should differ across calls");
    }

    // ---- UUID() well-formed urn:uuid: shape --------------------------------

    #[test]
    fn uuid_is_well_formed_urn() {
        let ds = empty_ds();
        let mut ctx = EvalCtx::new(&ds);
        ctx.rng_state = 0xDEAD_BEEF_CAFE_BABEu64;
        let schema = VarSchema::default();
        let expr = Expression::FunctionCall(Function::Uuid, vec![].into());
        let term = eval_expr(&expr, &[], &schema, &mut ctx)
            .expect("UUID")
            .expect("some");
        let val = value_of(&ctx, term).unwrap();
        if let TermValue::Iri(iri) = &val {
            assert!(
                iri.starts_with("urn:uuid:"),
                "UUID IRI must start with urn:uuid:"
            );
            let uuid_part = &iri["urn:uuid:".len()..];
            let parts: Vec<&str> = uuid_part.split('-').collect();
            assert_eq!(parts.len(), 5, "UUID must have 5 dash-separated groups");
            assert_eq!(parts[0].len(), 8);
            assert_eq!(parts[1].len(), 4);
            assert_eq!(parts[2].len(), 4);
            assert_eq!(parts[3].len(), 4);
            assert_eq!(parts[4].len(), 12);
            // version 4 check: first char of group 3 must be '4'
            assert_eq!(&parts[2][..1], "4", "UUID version must be 4");
            // variant check: first char of group 4 must be '8', '9', 'a', or 'b'
            let variant_char = parts[3].chars().next().unwrap();
            assert!(
                matches!(variant_char, '8' | '9' | 'a' | 'b'),
                "UUID variant nibble {variant_char} must be 8/9/a/b"
            );
        } else {
            panic!("UUID() must produce an IRI, got {val:?}");
        }
    }

    #[test]
    fn struuid_is_well_formed_string() {
        let ds = empty_ds();
        let mut ctx = EvalCtx::new(&ds);
        ctx.rng_state = 0x1234_5678_9ABC_DEF0u64;
        let schema = VarSchema::default();
        let expr = Expression::FunctionCall(Function::StrUuid, vec![].into());
        let term = eval_expr(&expr, &[], &schema, &mut ctx)
            .expect("STRUUID")
            .expect("some");
        let val = value_of(&ctx, term).unwrap();
        if let TermValue::Literal { lexical_form, .. } = &val {
            let parts: Vec<&str> = lexical_form.split('-').collect();
            assert_eq!(parts.len(), 5);
            assert_eq!(&parts[2][..1], "4");
        } else {
            panic!("STRUUID() must produce a literal");
        }
    }

    /// The rendered string and the returned bytes are two views of one value,
    /// and the grouping is a pure function of the byte positions: character
    /// `2b`/`2b+1` of the un-hyphenated form is byte `b`, lowercase, zero-padded.
    ///
    /// This pins the *shape* rather than a fixed value (`make_uuid` is random by
    /// construction): 36 characters, hyphens at 8/13/18/23, lowercase hex
    /// everywhere else, version nibble `4`, variant nibble in `8|9|a|b`, and —
    /// the property a grouping bug would break — the hyphen-stripped string
    /// re-parses to exactly the bytes that were rendered, in order.
    #[test]
    fn make_uuid_groups_the_rendered_bytes_at_the_rfc4122_boundaries() {
        let ds = empty_ds();
        let mut ctx = EvalCtx::new(&ds);
        ctx.rng_state = 0x0F0F_1234_0000_00FFu64;
        // The failure messages carry the DRAW ORDINAL rather than the rendered
        // value. The seed above is fixed, so the ordinal reproduces the exact
        // value a failure saw — and interpolating a generated identifier into a
        // message is what `rust/cleartext-logging` flags, whatever its
        // provenance. The ordinal is the better diagnostic anyway: it says which
        // draw broke, not merely what it looked like.
        for draw in 0..512u32 {
            let (uuid, bytes) = make_uuid(&mut ctx);
            assert_eq!(uuid.len(), 36, "draw {draw} must be 36 characters");
            for index in [8usize, 13, 18, 23] {
                assert_eq!(
                    uuid.as_bytes()[index],
                    b'-',
                    "draw {draw} must have a hyphen at index {index}"
                );
            }
            let stripped: String = uuid.chars().filter(|ch| *ch != '-').collect();
            assert_eq!(
                stripped.len(),
                32,
                "draw {draw} must carry 32 hex characters"
            );
            let decoded = purrdf_hash::hex::decode_canonical(&stripped).unwrap_or_else(|err| {
                panic!("draw {draw} must be lowercase hex outside its hyphens: {err}")
            });
            assert_eq!(&stripped[12..13], "4", "draw {draw} must carry version 4");
            assert!(
                matches!(&stripped[16..17], "8" | "9" | "a" | "b"),
                "draw {draw} must carry the RFC 4122 variant nibble"
            );
            assert_eq!(
                decoded, bytes,
                "draw {draw} must render each byte as its own pair"
            );
        }
    }

    // ── EXISTS decorrelation ──────────────────────────────────────────────────

    /// `:a :knows :b`, `:a :knows :c`, `:b :member :club` — duplicate outer
    /// subjects (`:a`) so a per-row EXISTS would re-evaluate the inner repeatedly.
    fn knows_ds() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let knows = b.intern_iri("http://ex/knows").unwrap();
        let member = b.intern_iri("http://ex/member").unwrap();
        let a = b.intern_iri("http://ex/a").unwrap();
        let bb = b.intern_iri("http://ex/b").unwrap();
        let c = b.intern_iri("http://ex/c").unwrap();
        let club = b.intern_iri("http://ex/club").unwrap();
        b.push_quad(a, knows, bb, None).unwrap();
        b.push_quad(a, knows, c, None).unwrap();
        b.push_quad(bb, member, club, None).unwrap();
        b.freeze().expect("freeze")
    }

    /// Run `query` against `ds` with the EXISTS memo on/off, returning sorted
    /// stringified rows for a multiset comparison.
    pub(super) fn run_rows(ds: &RdfDataset, query: &str, memo: bool) -> Vec<Vec<String>> {
        use crate::eval::Outcome;
        use crate::eval::evaluate_query;
        use purrdf_sparql_algebra::SparqlParser;

        let parsed = SparqlParser::new().parse_query(query).expect("parse");
        let mut ctx = EvalCtx::new(ds);
        ctx.options.exists_memo = memo;
        match evaluate_query(&parsed, &mut ctx).expect("eval") {
            Outcome::Solutions(seq) => {
                let mut out: Vec<Vec<String>> = seq
                    .rows
                    .iter()
                    .map(|row| {
                        row.iter()
                            .map(|c| match c {
                                None => "UNBOUND".to_owned(),
                                Some(t) => match value_of(&ctx, *t).unwrap() {
                                    TermValue::Iri(i) => format!("<{i}>"),
                                    TermValue::Literal { lexical_form, .. } => lexical_form,
                                    TermValue::Blank { label, .. } => format!("_:{label}"),
                                    TermValue::Triple { .. } => "<<triple>>".to_owned(),
                                },
                            })
                            .collect()
                    })
                    .collect();
                out.sort();
                out
            }
            other => panic!("expected solutions, got {other:?}"),
        }
    }

    /// The memo MUST be transparent: identical results with it on and off.
    fn assert_memo_transparent(query: &str) {
        let ds = knows_ds();
        assert_eq!(
            run_rows(&ds, query, true),
            run_rows(&ds, query, false),
            "memo changed results for `{query}`"
        );
    }

    #[test]
    fn exists_memo_matches_naive_positive() {
        // ?o ∈ {:b, :c}; only :b has a member → keep the :a→:b row.
        let q = "SELECT ?s ?o WHERE { ?s <http://ex/knows> ?o \
                 FILTER EXISTS { ?o <http://ex/member> ?m } }";
        assert_memo_transparent(q);
        assert_eq!(
            run_rows(&knows_ds(), q, true),
            vec![vec!["<http://ex/a>".to_owned(), "<http://ex/b>".to_owned()]]
        );
    }

    #[test]
    fn exists_memo_matches_naive_not_exists() {
        // NOT EXISTS anti-join: keep the :a→:c row (:c has no member).
        let q = "SELECT ?s ?o WHERE { ?s <http://ex/knows> ?o \
                 FILTER NOT EXISTS { ?o <http://ex/member> ?m } }";
        assert_memo_transparent(q);
        assert_eq!(
            run_rows(&knows_ds(), q, true),
            vec![vec!["<http://ex/a>".to_owned(), "<http://ex/c>".to_owned()]]
        );
    }

    #[test]
    fn exists_memo_uncorrelated_inner() {
        // The inner shares no variable with the outer row (constant existence):
        // EXISTS holds for every outer row → both rows kept.
        let q = "SELECT ?s ?o WHERE { ?s <http://ex/knows> ?o \
                 FILTER EXISTS { ?x <http://ex/member> ?m } }";
        assert_memo_transparent(q);
        assert_eq!(run_rows(&knows_ds(), q, true).len(), 2);
    }

    #[test]
    fn exists_memo_populates_cache_once() {
        // Two outer rows share the same EXISTS site; with the memo on the inner
        // pattern is evaluated and cached exactly once.
        //
        // Driven directly via `eval`/`eval_ebv` on ONE shared `ctx`, rather than
        // through `evaluate_query`'s FILTER node: this EXISTS reaches no unsafe
        // builtin, so `eval_filter` routes it through
        // `crate::parallel::par_chunk_try_map_init`, which runs the per-row loop on a
        // FORKED child context — the memo would land on that (discarded-after-use)
        // child, not on a `ctx` inspected from outside `evaluate_query`. This
        // reproduces the identical per-row loop shape the forked child runs,
        // directly on `ctx`, to keep exercising the underlying "cache built once,
        // not once per outer row" invariant.
        use purrdf_sparql_algebra::{
            NamedNode, NamedNodePattern, TermPattern, TriplePattern, Variable,
        };

        let ds = knows_ds();
        let vp = |n: &str| TermPattern::Variable(Variable::new(n));
        let pred = |iri: &str| NamedNodePattern::NamedNode(NamedNode::new_unchecked(iri));
        let outer = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: vp("s"),
                predicate: pred("http://ex/knows"),
                object: vp("o"),
            }],
        };
        let inner = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: vp("z"),
                predicate: pred("http://ex/member"),
                object: vp("m"),
            }],
        };

        let mut ctx = EvalCtx::new(&ds);
        let seq = eval(&outer, &mut ctx).expect("outer bgp");
        let exists_expr = Expression::Exists(Child::new(inner));
        for row in &seq.rows {
            eval_ebv(&exists_expr, row, &seq.schema, &mut ctx).expect("ebv");
        }
        assert_eq!(
            ctx.exists_inner_cache.len(),
            1,
            "the single EXISTS site must cache exactly one inner result"
        );
    }

    // ── EXISTS definition-path evidence: the μ-restriction memo (Part D/E) ─────

    /// A single `?x :q "w1"` triple — the shared fixture for the two definition-memo
    /// tests below.
    fn definition_memo_ds() -> Arc<RdfDataset> {
        use purrdf_core::RdfLiteral;
        let mut b = RdfDatasetBuilder::new();
        let q = b.intern_iri("http://example.org/q").unwrap();
        let x = b.intern_iri("http://example.org/x").unwrap();
        let w1 = b.intern_literal(RdfLiteral::simple("w1")).unwrap();
        b.push_quad(x, q, w1, None).unwrap();
        b.freeze().expect("freeze")
    }

    #[test]
    fn exists_definition_memo_evaluates_once_per_distinct_restriction() {
        // 8 outer rows (`?a`, via VALUES), exactly 3 distinct values. The inner
        // `Filter(?b != ?a)` reads the outer-bound `?a`, which its own `Bgp{?x :q ?b}`
        // does NOT certainly bind, so `probe_admissible` refuses it and every row
        // takes the per-row definition path — the μ-restriction memo is what keeps
        // that from costing 8 separate inner evaluations.
        let ds = definition_memo_ds();
        let engine = crate::engine::NativeSparqlEngine::default();
        let q = "PREFIX : <http://example.org/> \
                  SELECT ?a WHERE { \
                    VALUES ?a { \"v1\" \"v2\" \"v3\" \"v1\" \"v2\" \"v3\" \"v1\" \"v2\" } \
                    FILTER EXISTS { ?x :q ?b . FILTER(?b != ?a) } \
                  }";
        let explanation = engine.explain_query(&ds, q, None).expect("explain");
        let evaluations: u64 = explanation
            .ledger()
            .iter()
            .map(|node| node.fuel_at(crate::governor::ChargePoint::ExistsDefinitionAnswered))
            .sum();
        assert_eq!(
            evaluations, 3,
            "8 outer rows over 3 distinct ?a values must evaluate the definition path \
             exactly 3 times (once per distinct restriction), not 8, with the memo engaged"
        );
    }

    #[test]
    fn exists_definition_memo_distinguishes_restrictions() {
        // `?a` values 1/2/1/3/2/1: the inner has a match for `?b = 1` and `?b = 3` but
        // not `?b = 2`, so the EXISTS answer genuinely differs per distinct `?a` value
        // — the memo must key on the RESTRICTION itself, not merely count evaluations,
        // and every recurrence of a restriction (the three `1`s) must read the SAME
        // memoized answer as the first.
        use purrdf_core::RdfLiteral;
        let mut b = RdfDatasetBuilder::new();
        let q = b.intern_iri("http://example.org/q").unwrap();
        let x1 = b.intern_iri("http://example.org/x1").unwrap();
        let x2 = b.intern_iri("http://example.org/x2").unwrap();
        let one = b.intern_literal(RdfLiteral::simple("1")).unwrap();
        let three = b.intern_literal(RdfLiteral::simple("3")).unwrap();
        b.push_quad(x1, q, one, None).unwrap();
        b.push_quad(x2, q, three, None).unwrap();
        let ds = b.freeze().expect("freeze");

        let query = "PREFIX : <http://example.org/> \
                      SELECT ?a WHERE { \
                        VALUES ?a { \"1\" \"2\" \"1\" \"3\" \"2\" \"1\" } \
                        FILTER EXISTS { ?x :q ?b . FILTER(?b = ?a) } \
                      }";
        let rows = run_rows(&ds, query, true);
        assert_eq!(
            rows,
            vec![
                vec!["1".to_owned()],
                vec!["1".to_owned()],
                vec!["1".to_owned()],
                vec!["3".to_owned()],
            ],
            "only ?a=1 and ?a=3 rows survive (three \"1\"s, one \"3\"); the shared \
             restriction \"2\" must be refused on every recurrence, not just the first"
        );
        assert_eq!(
            rows,
            run_rows(&ds, query, false),
            "memo on/off must agree row-for-row"
        );
    }

    #[test]
    fn definition_memo_skips_stateful_inners() {
        // `BNODE()` stands in for `RAND()` as a DETERMINISTICALLY-TESTABLE stateful
        // builtin: it trips `crate::parallel::function_is_builtin_stateful` exactly
        // like `RAND()` does (it MINTS a fresh blank node identity per evaluation),
        // but this test never inspects the minted label — it only counts
        // `ExistsDefinitionAnswered` ledger charges, so nothing here is sensitive to
        // run-to-run variance.
        //
        // 4 outer rows (`VALUES ?a`), 2 DISTINCT restrictions (`"v1"`,`"v1"`,`"v2"`,
        // `"v2"`) — the same shape as
        // `exists_definition_memo_evaluates_once_per_distinct_restriction`, except the
        // inner ALSO binds `BNODE()`. The correlated `FILTER(?b != ?a)` alone already
        // makes this inadmissible for the memoized probe (as in that test); adding
        // `BNODE()` makes it inadmissible for a SECOND, independent reason, and is the
        // thing under test here: before this fix, the μ-restriction memo does not
        // consult `has_stateful_builtin` at all, so it still caches/reuses the FIRST
        // row's answer for the second row sharing its restriction
        // (`ExistsDefinitionAnswered == 2`, one per DISTINCT restriction, not one per
        // row). After the fix, the memo is skipped entirely — neither read nor
        // written — for a stateful inner, so the definition genuinely re-runs on
        // EVERY row (`== 4`).
        let ds = definition_memo_ds();
        let engine = crate::engine::NativeSparqlEngine::default();
        let q = "PREFIX : <http://example.org/> \
                  SELECT ?a WHERE { \
                    VALUES ?a { \"v1\" \"v1\" \"v2\" \"v2\" } \
                    FILTER EXISTS { ?x :q ?b . FILTER(?b != ?a) BIND(BNODE() AS ?fresh) } \
                  }";
        let explanation = engine.explain_query(&ds, q, None).expect("explain");
        let evaluations: u64 = explanation
            .ledger()
            .iter()
            .map(|node| node.fuel_at(crate::governor::ChargePoint::ExistsDefinitionAnswered))
            .sum();
        assert_eq!(
            evaluations, 4,
            "4 outer rows over 2 distinct ?a restrictions, with a stateful BNODE() \
             reachable in the inner, must evaluate the definition path 4 times — once \
             per ROW, not once per distinct restriction — because the μ-restriction \
             memo must be skipped entirely for a stateful inner (got {evaluations})"
        );
    }

    #[test]
    fn exists_definition_path_stops_at_first_witness() {
        // Three candidates for `?x :q ?b` (1, 2, 3), and a single outer `?a = "z"`
        // that matches none of them — the inner `FILTER(?b != ?a)` keeps ALL THREE,
        // so this one μ has >= 3 witnesses. The Filter is correlated and non-admissible
        // (same reasoning as the memo tests above), so this is the definition path.
        use purrdf_core::RdfLiteral;
        let mut b = RdfDatasetBuilder::new();
        let q = b.intern_iri("http://example.org/q").unwrap();
        let x1 = b.intern_iri("http://example.org/x1").unwrap();
        let x2 = b.intern_iri("http://example.org/x2").unwrap();
        let x3 = b.intern_iri("http://example.org/x3").unwrap();
        let one = b.intern_literal(RdfLiteral::simple("1")).unwrap();
        let two = b.intern_literal(RdfLiteral::simple("2")).unwrap();
        let three = b.intern_literal(RdfLiteral::simple("3")).unwrap();
        b.push_quad(x1, q, one, None).unwrap();
        b.push_quad(x2, q, two, None).unwrap();
        b.push_quad(x3, q, three, None).unwrap();
        let ds = b.freeze().expect("freeze");

        let query = "PREFIX : <http://example.org/> \
                      SELECT ?a WHERE { \
                        VALUES ?a { \"z\" } \
                        FILTER EXISTS { ?x :q ?b . FILTER(?b != ?a) } \
                      }";

        // Identical boolean answer with and without the wrap (the test seam:
        // `suppress_first_witness_wrap_for_test`).
        let rows_wrapped = run_rows(&ds, query, true);
        let rows_unwrapped = {
            let parsed = purrdf_sparql_algebra::SparqlParser::new()
                .parse_query(query)
                .expect("parse");
            let mut ctx = EvalCtx::new(&ds);
            let _guard = suppress_first_witness_wrap_for_test();
            match crate::eval::evaluate_query(&parsed, &mut ctx).expect("eval") {
                crate::eval::Outcome::Solutions(seq) => seq
                    .rows
                    .iter()
                    .map(|row| {
                        row.iter()
                            .map(|c| match c {
                                None => "UNBOUND".to_owned(),
                                Some(t) => match value_of(&ctx, *t).unwrap() {
                                    TermValue::Literal { lexical_form, .. } => lexical_form,
                                    other => format!("{other:?}"),
                                },
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>(),
                other => panic!("expected solutions, got {other:?}"),
            }
        };
        assert_eq!(
            rows_wrapped, rows_unwrapped,
            "the first-witness wrap must never change the EXISTS boolean answer"
        );

        // The wrap bounds consumption at exactly 1; the unwrapped control consumes
        // every witness (>= 3).
        let wrapped_engine = crate::engine::NativeSparqlEngine::default();
        let wrapped = wrapped_engine
            .explain_query(&ds, query, None)
            .expect("explain (wrapped)");
        let consumed_wrapped: u64 = wrapped
            .ledger()
            .iter()
            .map(|n| n.fuel_at(crate::governor::ChargePoint::ExistsInnerSolutionsConsumed))
            .sum();
        assert_eq!(
            consumed_wrapped, 1,
            "the wrap must stop at exactly one witness"
        );

        let unwrapped_engine = crate::engine::NativeSparqlEngine::default();
        let unwrapped = {
            let _guard = suppress_first_witness_wrap_for_test();
            unwrapped_engine
                .explain_query(&ds, query, None)
                .expect("explain (unwrapped)")
        };
        let consumed_unwrapped: u64 = unwrapped
            .ledger()
            .iter()
            .map(|n| n.fuel_at(crate::governor::ChargePoint::ExistsInnerSolutionsConsumed))
            .sum();
        assert!(
            consumed_unwrapped >= 3,
            "the unwrapped control must consume every witness (>= 3), got {consumed_unwrapped}"
        );
    }

    /// A correlated `EXISTS`'s definition-path inner used to push no
    /// [`crate::expr::SubstitutionSourceMap`] at all (`crate::binop::eval_correlated`
    /// had "no plan identity to preserve" for an `EXISTS` inner) — so EVERY charge made
    /// while evaluating it rolled into the enclosing `FILTER`, and the inner's own plan
    /// nodes (a `MINUS` here) rendered `fuel=0 rows=0` in `--explain` even though they did
    /// all the real work. `crate::enf::ledger_source_map` plus the push around
    /// `crate::binop::eval_correlated` in `crate::expr::exists`'s definition-path branch fix
    /// this: the `MINUS` node's own ledger line must now show nonzero fuel/rows.
    ///
    /// Revert check: reverting either the `ledger_source` field/its construction in
    /// `crate::eval::PreparedExists::build` or the push/pop around `eval_correlated`
    /// reproduces the pre-fix `fuel=0 rows=0` reading on the `MINUS` line — this test then
    /// fails, which is the intended regression signal.
    #[test]
    fn exists_inner_charges_attribute_to_real_plan_nodes() {
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let a = b.intern_iri("http://example.org/a").unwrap();
        let x = b.intern_iri("http://example.org/x1").unwrap();
        // `?s :p ?o` has a match; `MINUS { ?s :q ?o }` removes nothing (no `:q` triple at
        // all), so the EXISTS inner is non-empty for the outer row `?outer = :a`.
        b.push_quad(a, p, x, None).unwrap();
        let ds = b.freeze().expect("freeze");

        // `FILTER(?a = ?outer)` inside the inner (correlated on `?outer`, not certainly
        // bound by the inner's own BGP alone) forces the per-row DEFINITION path, same
        // shape `exists_definition_memo_evaluates_once_per_distinct_restriction` uses —
        // `MINUS` sits on the inner's spine so its own charges are what this test reads
        // back from the ledger.
        // The braces below are SPARQL group-graph-pattern syntax, not a missed `format!`
        // call — clippy's `literal_string_with_formatting_args` false-positives on the
        // `{ :a }`/`{ ?s :q ?o }` shapes a `VALUES`/nested-group literal naturally spells.
        #[allow(clippy::literal_string_with_formatting_args)]
        let query = "PREFIX : <http://example.org/> \
                      SELECT ?outer WHERE { \
                        VALUES ?outer { :a } \
                        FILTER EXISTS { \
                          ?s :p ?o \
                          MINUS { ?s :q ?o } \
                          FILTER(?s = ?outer) \
                        } \
                      }";
        let engine = crate::engine::NativeSparqlEngine::default();
        let explanation = engine.explain_query(&ds, query, None).expect("explain");
        let minus_line = explanation
            .ledger()
            .iter()
            .find(|node| node.label == "Minus")
            .expect("the EXISTS inner's MINUS must have its own ledger line");
        assert!(
            minus_line.fuel_total() > 0,
            "the MINUS node's own charges must land on its own ledger line, not fuel=0 \
             (rendered: {})",
            explanation.render()
        );
        assert!(
            minus_line.rows > 0,
            "the MINUS node's own committed output rows must attribute to it, not roll into \
             the enclosing FILTER (rendered: {})",
            explanation.render()
        );
    }

    /// `exists_use_probe`'s production fallback used to be the one-line
    /// `!correlated || probe_admissible(..)` — an UNCORRELATED inner (no free variable at
    /// all, so `correlated` is unconditionally `false`) short-circuited straight to the
    /// memoized probe with `probe_admissible` never even consulted, regardless of what the
    /// inner contained. `EXISTS { FILTER(BNODE() != BNODE()) }` is uncorrelated (no
    /// variable anywhere) but reaches a stateful builtin (`BNode` — see
    /// `crate::parallel::function_is_builtin_stateful`): the memoized probe evaluates its
    /// inner exactly ONCE and reuses that one answer for every outer row, which is an
    /// observably different execution from evaluating a fresh `BNode` per row (the same
    /// reasoning that already gates the per-row-definition μ-restriction memo on
    /// statefulness — see `crate::expr::exists`'s own doc). `BNODE() != BNODE()` is always
    /// `true` (two freshly minted blank nodes are never term-equal) regardless of HOW
    /// often it runs, so this test's assertion is on WHICH strategy ran (a deterministic
    /// `--explain` evidence counter), never on a nondeterministic value.
    ///
    /// Revert check: reverting `exists_use_probe`'s fallback back to `!correlated ||
    /// probe_admissible(..)` (dropping the `!stateful` conjunct) makes this query take the
    /// probe path — `exists-probe-answered` reads 1 and `exists-definition-answered` reads
    /// 0 — and this test then fails, which is the intended regression signal.
    #[test]
    fn uncorrelated_stateful_exists_takes_the_definition_path() {
        use purrdf_core::RdfLiteral;
        let mut b = RdfDatasetBuilder::new();
        let tag = b.intern_iri("http://example.org/tag").unwrap();
        let anything = b.intern_literal(RdfLiteral::simple("x")).unwrap();
        let s1 = b.intern_iri("http://example.org/s1").unwrap();
        let s2 = b.intern_iri("http://example.org/s2").unwrap();
        let s3 = b.intern_iri("http://example.org/s3").unwrap();
        b.push_quad(s1, tag, anything, None).unwrap();
        b.push_quad(s2, tag, anything, None).unwrap();
        b.push_quad(s3, tag, anything, None).unwrap();
        let ds = b.freeze().expect("freeze");

        let query = "PREFIX : <http://example.org/> \
                      SELECT ?s WHERE { \
                        ?s :tag ?w \
                        FILTER EXISTS { FILTER(BNODE() != BNODE()) } \
                      }";
        let engine = crate::engine::NativeSparqlEngine::default();
        let explanation = engine.explain_query(&ds, query, None).expect("explain");
        let definition_answered: u64 = explanation
            .ledger()
            .iter()
            .map(|node| node.fuel_at(crate::governor::ChargePoint::ExistsDefinitionAnswered))
            .sum();
        let probe_answered: u64 = explanation
            .ledger()
            .iter()
            .map(|node| node.fuel_at(crate::governor::ChargePoint::ExistsProbeAnswered))
            .sum();
        assert_eq!(
            definition_answered, 3,
            "the uncorrelated, STATEFUL `EXISTS` must take the per-row definition path — \
             once per outer row (three: `s1`/`s2`/`s3`), not the once-shared memoized \
             probe: {definition_answered} `exists-definition-answered` charges, expected \
             3 — before the fix this counter reads 0, because `!correlated` alone \
             short-circuited straight to the probe"
        );
        assert_eq!(
            probe_answered, 0,
            "no `exists-probe-answered` charge — the stateful inner never takes the \
             once-shared probe path: before the fix this counter reads 1"
        );
    }

    /// A nested `EXISTS` reached while an OUTER correlated `EXISTS`'s definition path
    /// substitutes and re-evaluates its inner once per distinct μ-restriction is prepared
    /// ONCE per evaluation, not once per reach: the substitution leaves it as a
    /// placeholder whose site (`crate::deferred_exists::ExistsSite`) was prepared from
    /// the written body and cached by that body's address. Under an explanation (a charge
    /// ledger installed) too, where the walk is tracked.
    ///
    /// Observable via `crate::eval::PREPARED_EXISTS_BUILD_COUNT` (test-only,
    /// thread-local — see its doc): 3 outer rows, 3 DISTINCT μ-restrictions (so the OUTER
    /// `EXISTS`'s own μ-restriction memo cannot mask this), and therefore 3 separate
    /// definition-path reaches of the nested `EXISTS` site. Rebuilding per reach counts
    /// 1 build for the OUTER site + 3 for the NESTED site = 4; one build per site counts
    /// 1 + 1 = 2.
    ///
    /// Revert check: keeping nothing on the preparation (preparing its nested sites afresh
    /// on every substitution, as for a per-row copy) reproduces the count of 4.
    #[test]
    fn nested_exists_prepare_is_cached_across_rows() {
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let q = b.intern_iri("http://example.org/q").unwrap();
        let s1 = b.intern_iri("http://example.org/s1").unwrap();
        let s2 = b.intern_iri("http://example.org/s2").unwrap();
        let s3 = b.intern_iri("http://example.org/s3").unwrap();
        let o1 = b.intern_iri("http://example.org/o1").unwrap();
        let o2 = b.intern_iri("http://example.org/o2").unwrap();
        let o3 = b.intern_iri("http://example.org/o3").unwrap();
        let x = b.intern_iri("http://example.org/x").unwrap();
        let y = b.intern_iri("http://example.org/y").unwrap();
        // One `:p` triple per outer value, so every one of the 3 distinct `?a` restrictions
        // reaches the nested `EXISTS` (rather than being filtered out by `?s :p ?o` before
        // `?s = ?a` is even reached).
        b.push_quad(s1, p, o1, None).unwrap();
        b.push_quad(s2, p, o2, None).unwrap();
        b.push_quad(s3, p, o3, None).unwrap();
        b.push_quad(x, q, y, None).unwrap();
        let ds = b.freeze().expect("freeze");

        let query = "PREFIX : <http://example.org/> \
                      SELECT ?a WHERE { \
                        VALUES ?a { :s1 :s2 :s3 } \
                        FILTER EXISTS { \
                          ?s :p ?o \
                          FILTER(?s = ?a) \
                          FILTER EXISTS { ?x :q ?y } \
                        } \
                      }";
        // `force_sequential` keeps every reach of `PreparedExists::build` on this test's own
        // thread — see `PREPARED_EXISTS_BUILD_COUNT`'s doc for why that is load-bearing for
        // the thread-local counter to be a sound observable here.
        let engine = crate::engine::NativeSparqlEngine::default().with_eval_options(
            crate::eval::EvalOptions {
                force_sequential: true,
                ..crate::eval::EvalOptions::default()
            },
        );
        crate::eval::PREPARED_EXISTS_BUILD_COUNT.with(|count| count.set(0));
        let explanation = engine.explain_query(&ds, query, None).expect("explain");
        let builds = crate::eval::PREPARED_EXISTS_BUILD_COUNT.with(std::cell::Cell::get);
        assert_eq!(
            builds,
            2,
            "3 outer rows over 3 DISTINCT restrictions must prepare each of the two EXISTS \
             sites (outer, nested) exactly ONCE, not once per reach — got {builds} builds \
             (rendered: {})",
            explanation.render()
        );
    }

    // ── Correlated EXISTS: outer variable referenced in FILTER expression ──────
    //
    // Data: :a :knows :b ; :b :knows :c .
    //       :a :p :x .              (only :a has a :p property, :b does not)
    //
    // Query: SELECT ?s WHERE { ?s :knows ?o FILTER EXISTS { ?x :p ?y FILTER(?s = ?x) } }
    //
    // The EXISTS inner pattern references the outer-bound ?s inside a FILTER expression.
    // Correct result: only :a (because :a :p :x exists and :a = :a passes;
    //                          :b has no :p so the FILTER-constrained scan finds nothing).
    //
    // Buggy (old) behaviour: the inner is evaluated unconstrained, so ?s is unbound
    // inside FILTER(?s = ?x), which errors → all inner rows dropped → EXISTS always
    // false → zero rows returned — which is provably wrong.

    fn correlated_ds() -> Arc<RdfDataset> {
        // :a :knows :b
        // :b :knows :c
        // :a :p :x    ← only :a has :p
        let mut b = RdfDatasetBuilder::new();
        let knows = b.intern_iri("http://ex/knows").unwrap();
        let p = b.intern_iri("http://ex/p").unwrap();
        let a = b.intern_iri("http://ex/a").unwrap();
        let bb = b.intern_iri("http://ex/b").unwrap();
        let c = b.intern_iri("http://ex/c").unwrap();
        let x = b.intern_iri("http://ex/x").unwrap();
        b.push_quad(a, knows, bb, None).unwrap();
        b.push_quad(bb, knows, c, None).unwrap();
        b.push_quad(a, p, x, None).unwrap();
        b.freeze().expect("freeze")
    }

    #[test]
    fn correlated_filter_exists_returns_correct_result() {
        // The EXISTS inner FILTER references outer ?s — the expression-correlated path
        // must be taken. Only :a should be returned (it has :p; :b does not).
        let ds = correlated_ds();
        let q = "SELECT ?s WHERE { \
                   ?s <http://ex/knows> ?o \
                   FILTER EXISTS { ?x <http://ex/p> ?y FILTER(?s = ?x) } \
                 }";
        let rows = run_rows(&ds, q, true);
        assert_eq!(
            rows,
            vec![vec!["<http://ex/a>".to_owned()]],
            "correlated EXISTS must return exactly :a (the subject with :p)"
        );
    }

    #[test]
    fn correlated_filter_exists_memo_off_matches_memo_on() {
        // memo=off is the reference (per-row naive); memo=on must agree.
        let ds = correlated_ds();
        let q = "SELECT ?s WHERE { \
                   ?s <http://ex/knows> ?o \
                   FILTER EXISTS { ?x <http://ex/p> ?y FILTER(?s = ?x) } \
                 }";
        assert_eq!(
            run_rows(&ds, q, true),
            run_rows(&ds, q, false),
            "memo must not change results for correlated EXISTS"
        );
    }

    #[test]
    fn correlated_not_exists_inverts_correctly() {
        // NOT EXISTS with correlated inner: :b (no :p) should survive; :a (has :p) drops.
        let ds = correlated_ds();
        let q = "SELECT ?s WHERE { \
                   ?s <http://ex/knows> ?o \
                   FILTER NOT EXISTS { ?x <http://ex/p> ?y FILTER(?s = ?x) } \
                 }";
        let rows = run_rows(&ds, q, true);
        assert_eq!(
            rows,
            vec![vec!["<http://ex/b>".to_owned()]],
            "correlated NOT EXISTS must return exactly :b (the subject without :p)"
        );
    }

    #[test]
    fn uncorrelated_exists_fast_path_still_uses_cache() {
        // Verify the fast/memoized path is still taken when there is no expression
        // correlation: the cache must be populated after the query.
        //
        // Driven directly via `eval`/`eval_ebv` on ONE shared `ctx` rather than
        // through `evaluate_query`'s FILTER node — see
        // `exists_memo_populates_cache_once`'s comment: a parallel-safe FILTER is
        // routed through a forked child context, so the memo would land there, not
        // on a `ctx` inspected from outside `evaluate_query`.
        use purrdf_sparql_algebra::{
            NamedNode, NamedNodePattern, TermPattern, TriplePattern, Variable,
        };

        let ds = knows_ds();
        let vp = |n: &str| TermPattern::Variable(Variable::new(n));
        let pred = |iri: &str| NamedNodePattern::NamedNode(NamedNode::new_unchecked(iri));
        let outer = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: vp("s"),
                predicate: pred("http://ex/knows"),
                object: vp("o"),
            }],
        };
        let inner = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: vp("z"),
                predicate: pred("http://ex/member"),
                object: vp("m"),
            }],
        };

        let mut ctx = EvalCtx::new(&ds);
        let seq = eval(&outer, &mut ctx).expect("outer bgp");
        let exists_expr = Expression::Exists(Child::new(inner));
        for row in &seq.rows {
            eval_ebv(&exists_expr, row, &seq.schema, &mut ctx).expect("ebv");
        }
        assert_eq!(
            ctx.exists_inner_cache.len(),
            1,
            "uncorrelated EXISTS must still populate the memo cache"
        );
    }

    // ── EXISTS memo under a governor trip ─────────────────────────────────────
    //
    // The memo holds ROW DATA keyed by the inner pattern's address, and a forked worker
    // inherits a clone of it. A bag the budget cut short, memoized under that key, is
    // read back by each subsequent probe as though it were the inner pattern's answer:
    // `EXISTS` then reports `false` where the answer is `true`, and `NOT EXISTS` — which
    // is where it really bites — reports `true`, FABRICATING an outer row that the true
    // answer does not contain. A missing row is a bound; an invented one is not.

    /// Four outer subjects, each with one `:knows` edge, of which two (`s1`, `s3`) also
    /// have a `:member` triple. `EXISTS { ?s :member ?c }` is therefore true for half the
    /// outer rows and false for the other half, so a memo poisoned with an empty or short
    /// inner bag changes the answer instead of merely shortening it.
    fn exists_governor_ds() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let knows = b.intern_iri("http://example.org/knows").unwrap();
        let member = b.intern_iri("http://example.org/member").unwrap();
        let club = b.intern_iri("http://example.org/club").unwrap();
        for i in 1..=4 {
            let s = b.intern_iri(&format!("http://example.org/s{i}")).unwrap();
            let o = b.intern_iri(&format!("http://example.org/o{i}")).unwrap();
            b.push_quad(s, knows, o, None).unwrap();
            if i % 2 == 1 {
                b.push_quad(s, member, club, None).unwrap();
            }
        }
        b.freeze().expect("freeze")
    }

    /// `{ ?s :knows ?o }` and `{ ?s :member ?c }` — the outer pattern and the `EXISTS`
    /// inner pattern over [`exists_governor_ds`]. They share `?s` in a triple-pattern
    /// position (never in an expression), so `exists` takes the memoized fast path and
    /// probes the shared index — the path that owns the cache under test.
    fn exists_governor_patterns() -> (GraphPattern, GraphPattern) {
        use purrdf_sparql_algebra::{NamedNodePattern, TermPattern, TriplePattern};
        let vp = |n: &str| TermPattern::Variable(Variable::new(n));
        let pred = |iri: &str| NamedNodePattern::NamedNode(NamedNode::new_unchecked(iri));
        let bgp = |s, p, o| GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: s,
                predicate: p,
                object: o,
            }],
        };
        (
            bgp(vp("s"), pred("http://example.org/knows"), vp("o")),
            bgp(vp("s"), pred("http://example.org/member"), vp("c")),
        )
    }

    #[test]
    fn a_truncated_exists_inner_is_never_memoized() {
        use crate::eval::eval_evaluated;
        use crate::governor::lift::Evaluated;

        let ds = exists_governor_ds();
        let (outer, inner) = exists_governor_patterns();

        // The inner pattern's true, complete bag — the only bag the memo may ever hold.
        let mut reference_ctx = EvalCtx::new(&ds);
        let reference = eval(&inner, &mut reference_ctx).expect("inner");
        assert!(
            !reference.rows.is_empty(),
            "the fixture must match the inner"
        );

        let exists_expr = Expression::Exists(Child::new(inner));
        let mut saw_truncated_inner = false;
        let mut saw_memo = false;

        // Sweep the budget rather than tuning one number to the current charge schedule:
        // the point is that NO budget can leave a short bag in the memo, and a swept
        // budget keeps proving that when the schedule moves.
        for fuel in 1..=64_u64 {
            let governors = crate::QueryGovernors::UNBOUNDED.with_fuel(fuel);
            let state = Arc::new(crate::GovernorState::new(&governors));
            let mut ctx = EvalCtx::new(&ds).with_governors(Arc::clone(&state));

            let outer_rows = match eval_evaluated(&outer, &mut ctx).expect("outer") {
                Evaluated::Complete(seq) => seq,
                Evaluated::Truncated(truncation) => truncation.split().0,
            };
            for row in &outer_rows.rows {
                eval_ebv(&exists_expr, row, &outer_rows.schema, &mut ctx).expect("ebv");
            }

            if ctx.expression_barrier.observed().is_some() {
                // The inner was cut short at this budget: nothing may have been written
                // under the site's key, so the next probe re-evaluates instead of reading
                // a bag that is not the inner pattern's answer.
                saw_truncated_inner = true;
                assert!(
                    ctx.exists_inner_cache.is_empty(),
                    "fuel {fuel}: a truncated EXISTS inner was memoized"
                );
            }
            for entry in ctx.exists_inner_cache.values() {
                saw_memo = true;
                assert_eq!(
                    entry.inner.rows, reference.rows,
                    "fuel {fuel}: a memoized EXISTS inner must be the complete inner bag"
                );
            }
        }

        assert!(
            saw_truncated_inner,
            "no budget in the sweep stopped the execution inside the EXISTS inner, so \
             the test proves nothing about a truncated one"
        );
        assert!(
            saw_memo,
            "no budget in the sweep let the inner complete and populate the memo, so the \
             test would also pass against an evaluator that never memoizes at all"
        );
    }

    #[test]
    fn a_truncated_subtree_cannot_poison_a_later_evaluation() {
        use crate::eval::eval_evaluated;
        use crate::governor::lift::Evaluated;

        // Every governor latches: fuel and the cell/scratch counters only ever rise, and
        // a stop signal that has fired keeps firing, so once an execution has tripped it
        // stays tripped and there is no "and now a clean subtree" left INSIDE that
        // execution. The poisoning question therefore has to be asked across executions,
        // of everything a tripped one can write into and a later one can read: the plan
        // (the same value, so every address-keyed memo sees the same keys), the dataset,
        // and the engine-lived BGP join-order cache. Anything per-execution is discarded
        // with the context; anything that is not, this test reaches.
        let ds = exists_governor_ds();
        let (outer, inner) = exists_governor_patterns();
        let plan = GraphPattern::Filter {
            expr: Expression::Not(Child::new(Expression::Exists(Child::new(inner)))),
            inner: Child::new(outer),
        };
        let order_cache = crate::eval::BgpOrderCache::default();

        // `NOT EXISTS` keeps exactly the outer rows whose subject has no `:member`. A
        // short inner bag makes the negation true for rows it is false for, so poisoning
        // shows up here as EXTRA rows — the failure mode a subset-only certificate cannot
        // rule out and this assertion can.
        let mut baseline_ctx = EvalCtx::new(&ds);
        let baseline = eval(&plan, &mut baseline_ctx).expect("ungoverned");
        assert_eq!(
            baseline.rows.len(),
            2,
            "the fixture must keep exactly the two subjects without :member"
        );

        let mut saw_trip = false;
        for fuel in 1..=80_u64 {
            let governors = crate::QueryGovernors::UNBOUNDED.with_fuel(fuel);
            let state = Arc::new(crate::GovernorState::new(&governors));
            {
                let mut governed = EvalCtx::new(&ds)
                    .with_order_cache(&order_cache)
                    .with_governors(Arc::clone(&state));
                saw_trip |= matches!(
                    eval_evaluated(&plan, &mut governed).expect("governed"),
                    Evaluated::Truncated(_)
                );
            }

            let mut after = EvalCtx::new(&ds).with_order_cache(&order_cache);
            let again = eval(&plan, &mut after).expect("after the tripped run");
            assert_eq!(
                again.rows, baseline.rows,
                "fuel {fuel}: an execution stopped by a governor changed what a later, \
                 ungoverned execution of the same plan answered"
            );
        }
        assert!(
            saw_trip,
            "no budget in the sweep stopped the execution, so no truncated subtree was \
             ever produced to poison anything"
        );
    }

    // ── Correlated EXISTS over many outer rows: address-reuse cache hazard ─────
    //
    // Regression guard for the `ctx.in_substituted_exists` cache bypass: the
    // per-row `substitute_pattern` temporary built inside the expression-
    // correlated branch of `exists()` is a fresh heap allocation that is
    // dropped at the end of each outer row's evaluation. Across many rows the
    // allocator can (and in practice does) hand back the *same address* for
    // the next row's temporary. `exists_prepared_cache`, `exists_inner_cache`, and
    // `exists_definition_memo` are keyed on that address outside the window, so a
    // hit inside it would be computed against an earlier row's substituted
    // constant — corrupting the solution set. This
    // test drives five outer rows (more than enough for address reuse to
    // occur) with an alternating true/false correlated-FILTER-EXISTS result,
    // so any stale hit flips at least one row to the wrong answer.

    /// Five outer subjects `?s`, each with a single `:knows` edge (so each
    /// contributes exactly one outer row). Only the odd-numbered subjects
    /// (`s1`, `s3`, `s5`) additionally have a `:p` triple.
    fn correlated_multi_row_ds() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let knows = b.intern_iri("http://example.org/knows").unwrap();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let x = b.intern_iri("http://example.org/x").unwrap();
        for i in 1..=5 {
            let s = b.intern_iri(&format!("http://example.org/s{i}")).unwrap();
            let o = b.intern_iri(&format!("http://example.org/o{i}")).unwrap();
            b.push_quad(s, knows, o, None).unwrap();
            if i % 2 == 1 {
                // Odd subjects (s1, s3, s5) have :p; even ones (s2, s4) do not.
                b.push_quad(s, p, x, None).unwrap();
            }
        }
        b.freeze().expect("freeze")
    }

    #[test]
    fn correlated_exists_substitution_ignores_address_keyed_caches() {
        // Each outer row substitutes a DIFFERENT constant for ?s into the inner
        // FILTER(?s = ?x); the expected result alternates true/false/true/false/true
        // across s1..s5. A stale address-keyed cache hit (the bug this guards)
        // would carry an earlier row's substituted result into a later row and
        // flip at least one entry — so the exact set below only holds because
        // `ctx.in_substituted_exists` forces every row's substitution to be
        // evaluated fresh.
        let ds = correlated_multi_row_ds();
        let q = "SELECT ?s WHERE { \
                   ?s <http://example.org/knows> ?o \
                   FILTER EXISTS { ?x <http://example.org/p> ?y FILTER(?s = ?x) } \
                 }";
        let rows = run_rows(&ds, q, true);
        assert_eq!(
            rows,
            vec![
                vec!["<http://example.org/s1>".to_owned()],
                vec!["<http://example.org/s3>".to_owned()],
                vec!["<http://example.org/s5>".to_owned()],
            ],
            "correlated EXISTS across many outer rows must return exactly the \
             odd-numbered subjects (s1, s3, s5), each judged against its OWN \
             substituted constant"
        );
        // Cross-check against the memo-off (naive per-row) reference path too.
        assert_eq!(
            rows,
            run_rows(&ds, q, false),
            "memo on/off must agree for the multi-row correlated EXISTS"
        );
    }

    // ── Arithmetic inside FILTER NOT EXISTS ────────────────────────────────────
    //
    // SPARQL 1.1 §18.6/§17.4.1.5: an outer row whose inner EXISTS group finds NO
    // matching solution SURVIVES `FILTER NOT EXISTS`. The inner group carries an
    // arithmetic FILTER — in (1a) over the inner's own re-bound value, in (1b) over
    // an OUTER-bound variable substituted into the inner. A row is removed only when
    // the arithmetic makes the inner group non-empty; a row whose inner FILTER kills
    // the only candidate has an empty inner group and must survive. These lock the
    // regression where these shapes returned an empty solution set.

    /// `ex:x :v 5 ; :w 3` (v-value 5 ≤ 10) and `ex:y :v 15` (v-value 15 > 10, no
    /// `:w`) — the (1a) fixture.
    fn arith_not_exists_1a_ds() -> Arc<RdfDataset> {
        use purrdf_core::RdfLiteral;
        let int = |lex: &str| RdfLiteral {
            lexical_form: lex.to_owned(),
            datatype: Some(XINT.to_owned()),
            language: None,
            direction: None,
        };
        let mut b = RdfDatasetBuilder::new();
        let v = b.intern_iri("http://example.org/v").unwrap();
        let w = b.intern_iri("http://example.org/w").unwrap();
        let x = b.intern_iri("http://example.org/x").unwrap();
        let y = b.intern_iri("http://example.org/y").unwrap();
        let i5 = b.intern_literal(int("5")).unwrap();
        let i15 = b.intern_literal(int("15")).unwrap();
        let i3 = b.intern_literal(int("3")).unwrap();
        b.push_quad(x, v, i5, None).unwrap();
        b.push_quad(x, w, i3, None).unwrap();
        b.push_quad(y, v, i15, None).unwrap();
        b.freeze().expect("freeze")
    }

    #[test]
    fn arithmetic_filter_not_exists_survives_empty_inner_group() {
        // ?s=x: ?a=5, inner FILTER(5 > 10) is false ⇒ inner group empty ⇒ NOT EXISTS
        //        holds ⇒ x SURVIVES.
        // ?s=y: ?a=15, inner FILTER(15 > 10) is true ⇒ inner group non-empty ⇒ y drops.
        let ds = arith_not_exists_1a_ds();
        let q = "SELECT ?s WHERE { \
                   ?s <http://example.org/v> ?a . \
                   OPTIONAL { ?s <http://example.org/w> ?b } \
                   FILTER NOT EXISTS { ?s <http://example.org/v> ?a . FILTER(?a > 10) } \
                 }";
        let rows = run_rows(&ds, q, true);
        assert_eq!(
            rows,
            vec![vec!["<http://example.org/x>".to_owned()]],
            "the row whose inner arithmetic FILTER kills its only candidate must survive"
        );
        assert_eq!(rows, run_rows(&ds, q, false), "memo must be transparent");
    }

    /// `ex:x :v 10 ; :w 3` (inner 3-10 = -7, not > 0) and `ex:y :v 1 ; :w 5`
    /// (inner 5-1 = 4 > 0) — the (1b) correlated fixture.
    fn arith_not_exists_1b_ds() -> Arc<RdfDataset> {
        use purrdf_core::RdfLiteral;
        let int = |lex: &str| RdfLiteral {
            lexical_form: lex.to_owned(),
            datatype: Some(XINT.to_owned()),
            language: None,
            direction: None,
        };
        let mut b = RdfDatasetBuilder::new();
        let v = b.intern_iri("http://example.org/v").unwrap();
        let w = b.intern_iri("http://example.org/w").unwrap();
        let x = b.intern_iri("http://example.org/x").unwrap();
        let y = b.intern_iri("http://example.org/y").unwrap();
        let i10 = b.intern_literal(int("10")).unwrap();
        let i3 = b.intern_literal(int("3")).unwrap();
        let i1 = b.intern_literal(int("1")).unwrap();
        let i5 = b.intern_literal(int("5")).unwrap();
        b.push_quad(x, v, i10, None).unwrap();
        b.push_quad(x, w, i3, None).unwrap();
        b.push_quad(y, v, i1, None).unwrap();
        b.push_quad(y, w, i5, None).unwrap();
        b.freeze().expect("freeze")
    }

    #[test]
    fn correlated_arithmetic_filter_not_exists_uses_outer_binding() {
        // The inner FILTER references the OUTER-bound ?a in an arithmetic term, so the
        // expression-correlated substitution path must make ?a visible inside:
        //   ?s=x: ?a=10, inner FILTER(3 - 10 > 0) is false ⇒ inner empty ⇒ x SURVIVES.
        //   ?s=y: ?a=1,  inner FILTER(5 - 1  > 0) is true  ⇒ inner non-empty ⇒ y drops.
        // If the outer ?a were NOT visible inside (unbound), the arithmetic would
        // error for BOTH rows, every inner group would be empty, and both rows would
        // wrongly survive — so this exact singleton set only holds with §18.6
        // substitution correct.
        let ds = arith_not_exists_1b_ds();
        let q = "SELECT ?s WHERE { \
                   ?s <http://example.org/v> ?a . \
                   FILTER NOT EXISTS { ?s <http://example.org/w> ?b . FILTER(?b - ?a > 0) } \
                 }";
        let rows = run_rows(&ds, q, true);
        assert_eq!(
            rows,
            vec![vec!["<http://example.org/x>".to_owned()]],
            "the correlated outer ?a must be visible in the inner arithmetic FILTER"
        );
        assert_eq!(rows, run_rows(&ds, q, false), "memo must be transparent");
    }

    // ── heldIn extension function ──────────────────────────────────────────────

    /// The `heldIn` extension call node as parsed under a caller-configured
    /// example.org namespace (the original IRI rides along for serialization).
    fn held_in_fn() -> Function {
        Function::Purrdf(purrdf_sparql_algebra::PurrdfCall {
            fn_kind: PurrdfFn::HeldIn,
            iri: "https://example.org/ext/heldIn".to_owned(),
        })
    }

    /// A pure-fixture (example.org) standpoint vocabulary — the predicate table is
    /// caller-supplied configuration: any ontology's IRIs work when configured.
    const EX_ACCORDING_TO: &str = "http://example.org/accordingTo";
    const EX_SHARPENS: &str = "http://example.org/sharpens";

    /// The fixture's caller-supplied standpoint predicate table.
    fn ex_standpoints() -> crate::eval::StandpointPredicates {
        crate::eval::StandpointPredicates::new(EX_ACCORDING_TO, EX_SHARPENS)
    }

    /// Build a dataset with a reifier `R` of a reified statement, annotated
    /// `R ex:accordingTo T1`, plus a direct `T1 ex:sharpens T2` edge.
    /// `T3` is an unrelated standpoint.
    fn held_in_ds() -> Arc<RdfDataset> {
        use purrdf_core::RdfLiteral;
        let mut b = RdfDatasetBuilder::new();
        let reifier = b.intern_iri("http://ex/r").unwrap();
        let s = b.intern_iri("http://ex/s").unwrap();
        let p = b.intern_iri("http://ex/p").unwrap();
        let o = b.intern_literal(RdfLiteral::simple("v")).unwrap();
        let t1 = b.intern_iri("http://ex/T1").unwrap();
        let t2 = b.intern_iri("http://ex/T2").unwrap();
        let _t3 = b.intern_iri("http://ex/T3").unwrap();
        let according_to = b.intern_iri(EX_ACCORDING_TO).unwrap();
        let sharpens = b.intern_iri(EX_SHARPENS).unwrap();
        // The reified triple-term `<<( s p o )>>` and its reifier binding.
        let triple = b.intern_triple(s, p, o).unwrap();
        b.push_reifier(reifier, triple).unwrap();
        // The vantage standpoint annotation (annotation side-table).
        b.push_annotation(reifier, according_to, t1).unwrap();
        // The direct, already-materialized sharpens edge (quads table): T1 ⊑ T2.
        b.push_quad(t1, sharpens, t2, None).unwrap();
        b.freeze().expect("freeze")
    }

    /// Evaluate `heldIn(arg0, arg1)` over `ds` — with the fixture's
    /// standpoint predicate table configured — and return the EBV
    /// (`None` ⇒ SPARQL error / unbound).
    fn held_in(ds: &RdfDataset, arg0: Expression, arg1: Expression) -> Option<bool> {
        let expr = Expression::FunctionCall(held_in_fn(), vec![arg0, arg1].into());
        let mut ctx = EvalCtx::new(ds).with_standpoint_predicates(ex_standpoints());
        let schema = VarSchema::default();
        eval_ebv(&expr, &[], &schema, &mut ctx).expect("eval")
    }

    #[test]
    fn held_in_without_a_configured_table_is_a_hard_eval_error() {
        // No StandpointPredicates configured ⇒ hard error (no fabricated default),
        // even before the arguments are inspected.
        let ds = held_in_ds();
        let expr = Expression::FunctionCall(
            held_in_fn(),
            vec![iri("http://ex/r"), iri("http://ex/T1")].into(),
        );
        let mut ctx = EvalCtx::new(&ds);
        let schema = VarSchema::default();
        let err = eval_ebv(&expr, &[], &schema, &mut ctx)
            .expect_err("heldIn without a predicate table must hard-error");
        assert!(
            err.to_string()
                .contains("requires a standpoint predicate configuration"),
            "got: {err}"
        );
    }

    #[test]
    fn held_in_true_for_equal_standpoint() {
        let ds = held_in_ds();
        assert_eq!(
            held_in(&ds, iri("http://ex/r"), iri("http://ex/T1")),
            Some(true),
            "held directly in its own vantage standpoint"
        );
    }

    #[test]
    fn held_in_true_via_direct_sharpens_edge() {
        let ds = held_in_ds();
        // T1 sharpens T2, so a claim held in T1 counts as held in the broader T2.
        assert_eq!(
            held_in(&ds, iri("http://ex/r"), iri("http://ex/T2")),
            Some(true),
            "held in a standpoint that sharpens the queried one"
        );
    }

    #[test]
    fn held_in_false_for_unrelated_standpoint() {
        let ds = held_in_ds();
        assert_eq!(
            held_in(&ds, iri("http://ex/r"), iri("http://ex/T3")),
            Some(false),
            "not held in an unrelated standpoint"
        );
    }

    #[test]
    fn held_in_false_for_absent_standpoint() {
        let ds = held_in_ds();
        // A standpoint term not in the dataset is a clean negative, not an error.
        assert_eq!(
            held_in(&ds, iri("http://ex/r"), iri("http://ex/absent")),
            Some(false),
        );
    }

    #[test]
    fn held_in_none_for_unbound_arg() {
        let ds = held_in_ds();
        // An unbound variable argument is a SPARQL error (None), three-valued.
        let unbound = Expression::Variable(Variable::new("nope"));
        assert_eq!(
            held_in(&ds, unbound, iri("http://ex/T1")),
            None,
            "unbound argument ⇒ SPARQL error (None)"
        );
    }

    /// Determinism smoke test: a chained `BIND` — `BIND(?o + 5 AS ?sum)`
    /// then `BIND(CONCAT("v-", STR(?sum)) AS ?label)` over three rows — mints both
    /// a NUMERIC (`?sum`) and a STRING (`?label`) `Computed` term per row, each of
    /// which must escape a forked child via [`crate::parallel::portable_row`]/
    /// [`crate::parallel::reintern_portable_row`]. Evaluated once with the
    /// parallel `Extend` path FORCED and once with the sequential path FORCED,
    /// the two must produce byte-identical rows (row order + resolved values).
    #[test]
    fn bind_chain_numeric_and_string_forced_parallel_and_sequential_agree() {
        use purrdf_core::RdfLiteral;
        use purrdf_sparql_algebra::{NamedNodePattern, TermPattern, TriplePattern};

        use purrdf_xsd::datatype::XSD_INTEGER as XINT;

        let mut b = RdfDatasetBuilder::new();
        let val = b.intern_iri("http://ex/val").unwrap();
        for (s, n) in [("a", "10"), ("b", "20"), ("c", "30")] {
            let subj = b.intern_iri(&format!("http://ex/{s}")).unwrap();
            let v = b
                .intern_literal(RdfLiteral {
                    lexical_form: n.to_owned(),
                    datatype: Some(XINT.to_owned()),
                    language: None,
                    direction: None,
                })
                .unwrap();
            b.push_quad(subj, val, v, None).unwrap();
        }
        let ds = b.freeze().expect("freeze");

        let vp = |n: &str| TermPattern::Variable(Variable::new(n));
        let pred = |iri: &str| NamedNodePattern::NamedNode(NamedNode::new_unchecked(iri));
        let scan = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: vp("s"),
                predicate: pred("http://ex/val"),
                object: vp("o"),
            }],
        };
        let bind_sum = GraphPattern::Extend {
            inner: Child::new(scan),
            variable: Variable::new("sum"),
            expression: Expression::arithmetic(
                Expression::Variable(Variable::new("o")),
                ArithmeticOperator::Add,
                typed_lit("5", XINT),
            ),
        };
        let bind_label = GraphPattern::Extend {
            inner: Child::new(bind_sum),
            variable: Variable::new("label"),
            expression: Expression::FunctionCall(
                Function::Concat,
                vec![
                    lit("v-"),
                    Expression::FunctionCall(
                        Function::Str,
                        vec![Expression::Variable(Variable::new("sum"))].into(),
                    ),
                ]
                .into(),
            ),
        };

        let run = |forced: bool| {
            let _guard = crate::parallel::force_parallel_for_test(forced);
            let mut ctx = EvalCtx::new(&ds);
            let seq = eval(&bind_label, &mut ctx).expect("eval");
            let schema = seq.schema.vars().to_vec();
            let label_col = seq.schema.index_of(&Variable::new("label")).unwrap();
            let labels: Vec<String> = seq
                .rows
                .iter()
                .map(
                    |row| match ctx.scratch.value_of(&ds, row[label_col].unwrap()) {
                        TermValue::Literal { lexical_form, .. } => lexical_form,
                        other => format!("{other:?}"),
                    },
                )
                .collect();
            (
                schema,
                seq.rows
                    .iter()
                    .map(|row| {
                        row.iter()
                            .map(|cell| cell.map(|term| ctx.scratch.value_of(&ds, term)))
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>(),
                labels,
            )
        };

        let (schema_par, rows_par, labels_par) = run(true);
        let (schema_seq, rows_seq, labels_seq) = run(false);

        assert_eq!(
            schema_par, schema_seq,
            "schema must match regardless of path"
        );
        assert_eq!(
            rows_par, rows_seq,
            "parallel and sequential BIND paths must produce identical ordered values"
        );
        assert_eq!(labels_par, labels_seq);
        assert_eq!(labels_seq, vec!["v-15", "v-25", "v-35"]);
    }

    // ── Values Insertion and Project-boundary narrowing ──────

    fn ex_iri(local: &str) -> NamedNode {
        NamedNode::new_unchecked(format!("https://example.org/lateral-substitution#{local}"))
    }

    fn ex_pred(local: &str) -> purrdf_sparql_algebra::NamedNodePattern {
        purrdf_sparql_algebra::NamedNodePattern::NamedNode(ex_iri(local))
    }

    fn ex_vp(name: &str) -> purrdf_sparql_algebra::TermPattern {
        purrdf_sparql_algebra::TermPattern::Variable(Variable::new(name))
    }

    /// A `SubstitutionRow` binding a single variable `var` to the IRI
    /// `https://example.org/lateral-substitution#{local}`, present in BOTH
    /// forms (`expr` and `term`) exactly as `outer_bindings_for_substitution`
    /// would build it for an IRI-valued row cell.
    fn row_binding_iri(var: &str, local: &str) -> SubstitutionRow {
        SubstitutionRow::resident(
            vec![(Variable::new(var), Expression::NamedNode(ex_iri(local)))],
            vec![(
                Variable::new(var),
                purrdf_sparql_algebra::GroundTerm::NamedNode(ex_iri(local)),
            )],
        )
    }

    #[test]
    fn non_iri_quoted_triple_predicate_degrades_without_panic() {
        // The production parser/interner can never build this: `TermValue::Triple`
        // with a non-IRI predicate is exactly the RDF 1.2 positional-constraint
        // violation `RdfDatasetBuilder::freeze` rejects via `require_iri_predicate`
        // before any `TermId` naming such a term could exist (see
        // `ground_term_from_term_value`'s doc). But `DatasetView` is public and
        // unsealed, so a foreign implementation is not forced through that gate —
        // a malformed `TermValue` reaching this function from such a view must
        // degrade to `None`, not panic the engine. Constructed directly here
        // because there is no other way to reach this arm.
        let malformed = TermValue::Triple {
            s: TermBox::new(TermValue::Iri("https://example.org/s".to_owned())),
            // A literal predicate: never producible by the parser or by
            // PurRDF's own interner, only by a hand-built (or foreign-view)
            // `TermValue`.
            p: TermBox::new(TermValue::simple_literal("not-an-iri")),
            o: TermBox::new(TermValue::Iri("https://example.org/o".to_owned())),
        };

        assert_eq!(
            ground_term_from_term_value(&malformed),
            None,
            "a non-IRI quoted-triple predicate must degrade to an unrepresentable \
             binding, not panic"
        );
    }

    #[test]
    fn non_iri_quoted_triple_predicate_nested_in_object_degrades_without_panic() {
        // The same malformed predicate, one level down (inside the object of an
        // otherwise well-formed outer triple): the recursive `?` propagation must
        // carry the `None` all the way up rather than the outer call constructing
        // a triple around a term that could not be built.
        let inner_malformed = TermValue::Triple {
            s: TermBox::new(TermValue::Iri("https://example.org/s2".to_owned())),
            p: TermBox::new(TermValue::simple_literal("still-not-an-iri")),
            o: TermBox::new(TermValue::Iri("https://example.org/o2".to_owned())),
        };
        let outer = TermValue::Triple {
            s: TermBox::new(TermValue::Iri("https://example.org/s".to_owned())),
            p: TermBox::new(TermValue::Iri("https://example.org/p".to_owned())),
            o: TermBox::new(inner_malformed),
        };

        assert_eq!(ground_term_from_term_value(&outer), None);
    }

    #[test]
    fn substitute_joins_a_values_row_at_bgp_leaves() {
        // Values Insertion (SEP-0007's `Replace` mechanism): a `Bgp` leaf
        // whose variable intersects the row becomes `Join(leaf, Values{..})`
        // rather than a term-rewrite — the leaf's own triple pattern is
        // untouched, still carrying the ORIGINAL variable.
        use purrdf_sparql_algebra::{GroundTerm, TriplePattern};

        let bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: ex_vp("s"),
                predicate: ex_pred("knows"),
                object: ex_vp("o"),
            }],
        };
        let row = row_binding_iri("s", "alice");

        let substituted = *substitute_pattern(&bgp, &row).expect("the test stack is not exhausted");
        let GraphPattern::Join { left, right } = substituted else {
            panic!("expected a Join, got {bgp:?} -> not a Join");
        };
        assert_eq!(
            *left, bgp,
            "the leaf itself must be untouched — Values Insertion joins a row \
             onto it rather than rewriting its terms"
        );
        let right = right.into_inner();
        let GraphPattern::Values {
            variables,
            bindings,
        } = right
        else {
            panic!("expected the joined right operand to be a Values node");
        };
        assert_eq!(variables, vec![Variable::new("s")]);
        assert_eq!(
            bindings,
            vec![vec![Some(GroundTerm::NamedNode(ex_iri("alice")))]]
        );
    }

    #[test]
    fn minus_under_substitution_keeps_its_domain() {
        // The MINUS disjoint-domain fix: BOTH sides of a `Minus` keep
        // their shared variable as a real schema column (a `Join(leaf, Values)`
        // beneath each side) rather than losing it to a term-rewrite, so
        // §18.5's domain-disjointness test reads the truth. Tree-shape first,
        // then the end-to-end correctness this shape exists to fix.
        use purrdf_sparql_algebra::TriplePattern;

        let side = || GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: ex_vp("s"),
                predicate: ex_pred("q"),
                object: purrdf_sparql_algebra::TermPattern::NamedNode(ex_iri("c")),
            }],
        };
        let minus = GraphPattern::Minus {
            left: Child::new(side()),
            right: Child::new(side()),
        };
        let row = row_binding_iri("s", "a");

        let substituted =
            *substitute_pattern(&minus, &row).expect("the test stack is not exhausted");
        let GraphPattern::Minus { left, right } = substituted else {
            panic!("Minus wrapper preserved");
        };
        for (label, wrapped) in [("left", left.into_inner()), ("right", right.into_inner())] {
            let GraphPattern::Join {
                left: leaf,
                right: values,
            } = wrapped
            else {
                panic!(
                    "{label}: expected a Join(leaf, Values), Minus-right is NOT excluded from substitution here"
                );
            };
            assert_eq!(*leaf, side(), "{label}: the leaf keeps its ?s column");
            assert!(
                matches!(*values, GraphPattern::Values { .. }),
                "{label}: the injected row is a Values join"
            );
        }

        // End-to-end: `LATERAL { ?s :q :c MINUS { ?s :q :c } }` for a left row
        // where `(?s, :q, :c)` holds must subtract itself to the EMPTY answer —
        // the pre-fix term-rewrite erased the shared `?s` column on both sides,
        // making §18.5 see disjoint domains and skip the subtraction (the
        // "MINUS disjoint-domain flip").
        let mut b = RdfDatasetBuilder::new();
        let s = b
            .intern_iri("https://example.org/lateral-substitution#s")
            .unwrap();
        let q = b
            .intern_iri("https://example.org/lateral-substitution#q")
            .unwrap();
        let c = b
            .intern_iri("https://example.org/lateral-substitution#c")
            .unwrap();
        b.push_quad(s, q, c, None).unwrap();
        let ds = b.freeze().expect("freeze");
        let mut ctx = EvalCtx::new(&ds);
        let outer = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: ex_vp("s"),
                predicate: ex_pred("q"),
                object: ex_vp("c"),
            }],
        };
        let lateral = GraphPattern::Lateral {
            left: Child::new(outer),
            right: Child::new(minus),
        };
        let seq = eval(&lateral, &mut ctx).expect("eval");
        assert!(
            seq.rows.is_empty(),
            "MINUS must remove the row it is subtracting from itself, not be \
             fooled into keeping it by a domain the substitution erased"
        );
    }

    #[test]
    fn substitute_pattern_stops_at_unprojected_subselect_vars() {
        // Project-boundary narrowing (the SEP-0006 flagship example): a
        // sub-`SELECT` that does NOT project the outer-bound variable must not
        // have it injected below the `Project` boundary, even though the
        // variable NAME is shared and the inner `Bgp` mentions it.
        use purrdf_sparql_algebra::TriplePattern;

        let inner_bgp = GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: ex_vp("s"),
                predicate: ex_pred("label"),
                object: ex_vp("label"),
            }],
        };
        let subselect = GraphPattern::Project {
            inner: Child::new(inner_bgp.clone()),
            variables: vec![Variable::new("label")], // does NOT project ?s
        };
        let row = row_binding_iri("s", "x1");

        let substituted =
            *substitute_pattern(&subselect, &row).expect("the test stack is not exhausted");
        let GraphPattern::Project { inner, variables } = substituted else {
            panic!("Project wrapper preserved");
        };
        assert_eq!(variables, vec![Variable::new("label")]);
        assert_eq!(
            *inner, inner_bgp,
            "?s must not be injected past the Project boundary the sub-SELECT \
             does not carry it across — no Values join, no rewrite"
        );
    }

    #[test]
    fn star_substitution_borrows_names_under_a_fixed_workspace_limit() {
        use crate::workspace::owned_row_regressions::{Refusal, account};
        use std::sync::atomic::Ordering;

        for width in [32, 256, 2048] {
            let names = (0..width)
                .map(|index| format!("?v{index}"))
                .collect::<Vec<_>>()
                .join(" ");
            let query = purrdf_sparql_algebra::SparqlParser::new()
                .parse_query(&format!("SELECT * WHERE {{ VALUES ({names}) {{}} }}"))
                .expect("valid wide star projection");
            let GraphPattern::ProjectStar { variables, .. } = query.pattern() else {
                panic!("star query retains its shared projection");
            };
            let pattern = GraphPattern::ProjectStar {
                inner: Child::new(GraphPattern::empty_bgp()),
                variables: variables.clone(),
            };
            let base = crate::workspace::QueryWorkspace::<Refusal>::control_bytes().unwrap();
            let (workspace, ledger, _) = account(base + 4096);
            let empty = SubstitutionRow::resident(Vec::new(), Vec::new());
            let rewritten = substitute_pattern_admitted(&pattern, &empty, &workspace.capability())
                .expect("empty bindings do not copy the growing projection snapshot");
            drop(rewritten);
            assert_eq!(ledger.live.load(Ordering::Relaxed), base);

            for name in ["v0", "outside"] {
                let row = row_binding_iri(name, "value");
                let narrowed = row
                    .narrow_to(
                        purrdf_sparql_algebra::ProjectionNames::Star(variables),
                        &workspace.capability(),
                    )
                    .expect("only the bound row is admitted");
                let expected = usize::from(name == "v0");
                assert_eq!(narrowed.expr.len(), expected);
                assert_eq!(narrowed.term.len(), expected);
                drop(narrowed);
                assert_eq!(ledger.live.load(Ordering::Relaxed), base);
            }
        }
    }

    #[test]
    fn property_function_arg_with_a_literal_binding_is_written_into_the_call() {
        // A property-function argument is an invocation input: nothing but the call
        // itself can carry the row's value to the relation. A literal is written
        // into the argument as the constant it is — exactly as an IRI is — so the
        // relation is invoked with the position bound.
        use purrdf_sparql_algebra::PropertyFunctionCall;

        let call = GraphPattern::PropertyFunction(PropertyFunctionCall {
            iri: ex_iri("split").as_str().to_owned(),
            subject_args: vec![ex_vp("w")],
            object_args: vec![ex_vp("parts")],
        });
        let literal = Literal::new_typed("hello world", NamedNode::new_unchecked(XSD_STRING));
        let row = SubstitutionRow::resident(
            vec![(Variable::new("w"), Expression::Literal(literal.clone()))],
            vec![(
                Variable::new("w"),
                purrdf_sparql_algebra::GroundTerm::Literal(literal.clone()),
            )],
        );

        let substituted =
            *substitute_pattern(&call, &row).expect("the test stack is not exhausted");
        let GraphPattern::PropertyFunction(c) = substituted else {
            panic!("a written value needs no driver, so the call stays a bare call");
        };
        assert_eq!(
            c.subject_args[0],
            purrdf_sparql_algebra::TermPattern::Literal(literal),
            "a literal binding is written into the argument"
        );
        assert_eq!(
            c.object_args[0],
            ex_vp("parts"),
            "an unbound argument is untouched"
        );
    }

    #[test]
    fn property_function_arg_with_a_blank_binding_is_driven_into_the_call() {
        // A blank node has no spelling in a pattern — one written there is an
        // anonymous variable — so it is DRIVEN: the call becomes the direct right
        // operand of a `Lateral` over a one-row `VALUES` binding it, which is the
        // position the evaluator hands a row's terms to the relation as bound
        // arguments. The argument keeps its variable.
        use purrdf_sparql_algebra::PropertyFunctionCall;

        let call = GraphPattern::PropertyFunction(PropertyFunctionCall {
            iri: ex_iri("split").as_str().to_owned(),
            subject_args: vec![ex_vp("w")],
            object_args: vec![ex_vp("parts")],
        });
        let blank = purrdf_sparql_algebra::GroundTerm::BlankNode(
            purrdf_sparql_algebra::BlankNode::new("b0"),
        );
        let row = SubstitutionRow::resident(Vec::new(), vec![(Variable::new("w"), blank.clone())]);

        let substituted =
            *substitute_pattern(&call, &row).expect("the test stack is not exhausted");
        assert_eq!(
            substituted,
            GraphPattern::Lateral {
                left: Child::new(GraphPattern::Values {
                    variables: vec![Variable::new("w")],
                    bindings: vec![vec![Some(blank)]],
                }),
                right: Child::new(call),
            }
        );
    }

    // ── Widened EXISTS correlation detection ───────────────────────────

    /// Two subjects, each `:owns` exactly one node, and each owned node has
    /// exactly one `:child` — chosen so their IRIs sort `x1`'s child before
    /// `x2`'s. A GLOBAL (unconstrained) `ORDER BY ?c LIMIT 1` over every
    /// `(?x, ?c)` pair in the dataset picks exactly one of the two — `x1`'s —
    /// which is what the unwidened (expression-only) correlation test would
    /// evaluate the `EXISTS` inner against, once, for every outer row alike.
    fn lateral_limit_exists_ds() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let owns = b
            .intern_iri("https://example.org/lateral-existswiden#owns")
            .unwrap();
        let child = b
            .intern_iri("https://example.org/lateral-existswiden#child")
            .unwrap();
        let a = b
            .intern_iri("https://example.org/lateral-existswiden#a")
            .unwrap();
        let bb = b
            .intern_iri("https://example.org/lateral-existswiden#b")
            .unwrap();
        let x1 = b
            .intern_iri("https://example.org/lateral-existswiden#x1")
            .unwrap();
        let x2 = b
            .intern_iri("https://example.org/lateral-existswiden#x2")
            .unwrap();
        let c1 = b
            .intern_iri("https://example.org/lateral-existswiden#c1")
            .unwrap();
        let c2 = b
            .intern_iri("https://example.org/lateral-existswiden#c2")
            .unwrap();
        b.push_quad(a, owns, x1, None).unwrap();
        b.push_quad(bb, owns, x2, None).unwrap();
        b.push_quad(x1, child, c1, None).unwrap();
        b.push_quad(x2, child, c2, None).unwrap();
        b.freeze().expect("freeze")
    }

    #[test]
    fn exists_over_a_lateral_limit_correlates_through_a_triple_position() {
        // `?x` (outer-bound via `?s :owns ?x`) occurs ONLY in a triple position
        // inside the EXISTS inner — never in an expression/FILTER/BIND position —
        // so an expression-positions-only correlation test (the pre-fix design) reports no
        // correlation at all and the memoized evaluate-once-and-probe path would
        // run. The `LATERAL`'s own left is the unit table (nothing precedes it,
        // per SEP-0006), so it contributes nothing about `?x`: the ONLY place
        // `?x` is bound per-row is the correlated `EXISTS` substitution this item
        // widens detection for. The `LATERAL` right's `ORDER BY ?c LIMIT 1`
        // sub-select is what makes the unwidened (fast) path actively WRONG
        // rather than merely slow: evaluated once with `?x` free, the LIMIT
        // picks a SINGLE global `(?x, ?c)` winner instead of one per `?x`.
        let ds = lateral_limit_exists_ds();
        let q = "PREFIX : <https://example.org/lateral-existswiden#> \
                 SELECT ?s WHERE { \
                   ?s :owns ?x \
                   FILTER EXISTS { \
                     LATERAL { SELECT ?x ?c WHERE { ?x :child ?c } ORDER BY ?c LIMIT 1 } \
                   } \
                 }";
        let rows = run_rows(&ds, q, true);
        assert_eq!(
            rows,
            vec![
                vec!["<https://example.org/lateral-existswiden#a>".to_owned()],
                vec!["<https://example.org/lateral-existswiden#b>".to_owned()],
            ],
            "both owners must satisfy EXISTS — each has a child, judged against \
             its OWN children, not a single dataset-wide LIMIT winner"
        );
        assert_eq!(
            rows,
            run_rows(&ds, q, false),
            "memo on/off must agree once correlation is correctly detected"
        );
    }

    // ── Row-sensitivity through an expression-embedded EXISTS ──────────────
    //
    // The pre-fix row-sensitivity classifier recursed into a `Filter`'s `inner`
    // pattern but never looked at
    // the `Filter`'s own `expr` field — so a `LATERAL` reachable ONLY inside a
    // nested `EXISTS`/`NOT EXISTS` expression (rather than directly as a
    // pattern node, which the test above already covers) was invisible to it,
    // and the outer `EXISTS` wrongly judged row-insensitive.

    /// `s1`/`s2` both `:knows` a `:tag "ok"` object (so the OUTER `FILTER
    /// EXISTS`'s own `Filter.inner` — visible to `pattern_all_vars` without
    /// any fix — binds `?o` identically for both outer rows: any divergence
    /// this fixture exposes must come from the `?s`-correlated `LATERAL`
    /// buried inside the NESTED `EXISTS`, not from the `?o` column the probe
    /// can already see). Only `s1`'s `:hasItem` has `:flag "true"`; `s2`'s
    /// does not.
    fn nested_exists_lateral_ds() -> Arc<RdfDataset> {
        use purrdf_core::RdfLiteral;

        let mut b = RdfDatasetBuilder::new();
        let knows = b
            .intern_iri("https://example.org/nested-exists-lateral#knows")
            .unwrap();
        let tag = b
            .intern_iri("https://example.org/nested-exists-lateral#tag")
            .unwrap();
        let has_item = b
            .intern_iri("https://example.org/nested-exists-lateral#hasItem")
            .unwrap();
        let flag = b
            .intern_iri("https://example.org/nested-exists-lateral#flag")
            .unwrap();
        let s1 = b
            .intern_iri("https://example.org/nested-exists-lateral#s1")
            .unwrap();
        let s2 = b
            .intern_iri("https://example.org/nested-exists-lateral#s2")
            .unwrap();
        let o1 = b
            .intern_iri("https://example.org/nested-exists-lateral#o1")
            .unwrap();
        let o2 = b
            .intern_iri("https://example.org/nested-exists-lateral#o2")
            .unwrap();
        let v1 = b
            .intern_iri("https://example.org/nested-exists-lateral#v1")
            .unwrap();
        let v2 = b
            .intern_iri("https://example.org/nested-exists-lateral#v2")
            .unwrap();
        let ok = b.intern_literal(RdfLiteral::simple("ok")).unwrap();
        let t = b.intern_literal(RdfLiteral::simple("true")).unwrap();
        let f = b.intern_literal(RdfLiteral::simple("false")).unwrap();
        b.push_quad(s1, knows, o1, None).unwrap();
        b.push_quad(s2, knows, o2, None).unwrap();
        b.push_quad(o1, tag, ok, None).unwrap();
        b.push_quad(o2, tag, ok, None).unwrap();
        b.push_quad(s1, has_item, v1, None).unwrap();
        b.push_quad(s2, has_item, v2, None).unwrap();
        b.push_quad(v1, flag, t, None).unwrap();
        b.push_quad(v2, flag, f, None).unwrap();
        b.freeze().expect("freeze")
    }

    #[test]
    fn exists_nested_in_a_filter_expression_with_a_lateral_inner_correlates() {
        // The OUTER `FILTER EXISTS { ?o :tag "ok" . FILTER EXISTS { ?s :hasItem ?v
        // LATERAL { ?v :flag "true" } } }` has its row-sensitive `LATERAL` reachable
        // ONLY through the nested `FILTER EXISTS`'s expression position — never as
        // a directly-nested pattern node under the outer `Filter`. Pre-fix,
        // the pre-fix classifier ignores the outer `Filter`'s own `expr` field
        // entirely, so it never notices the buried `LATERAL`; the outer `EXISTS`
        // then takes the memoized evaluate-once-and-probe path. Evaluated once
        // unconstrained, `?s` is free throughout, so the nested `EXISTS { LATERAL
        // { ?v :flag "true" } }` collapses to one GLOBAL boolean (true, because
        // SOME subject — `s1` — has a `true`-flagged item) instead of one answer
        // PER outer `?s`, and the top-level probe has no shared column for `?s` to
        // filter on (the outer `Filter.inner`'s own output is keyed only by `?o`,
        // which is identical for both outer rows) — so the wrong, constant answer
        // passes both `s1` and `s2`. The correct per-row answer keeps only `s1`.
        let ds = nested_exists_lateral_ds();
        let q = "PREFIX : <https://example.org/nested-exists-lateral#> \
                 SELECT ?s WHERE { \
                   ?s :knows ?o \
                   FILTER EXISTS { \
                     ?o :tag \"ok\" \
                     FILTER EXISTS { \
                       ?s :hasItem ?v LATERAL { ?v :flag \"true\" } \
                     } \
                   } \
                 }";
        let rows = run_rows(&ds, q, true);
        assert_eq!(
            rows,
            vec![vec![
                "<https://example.org/nested-exists-lateral#s1>".to_owned()
            ]],
            "only s1 (whose :hasItem is :flag \"true\") may satisfy the outer EXISTS; \
             the pre-fix classifier let s2 through on a constant, ?s-independent answer"
        );
        assert_eq!(
            rows,
            run_rows(&ds, q, false),
            "memo on/off must agree once correlation is correctly detected"
        );
    }

    // ── `Graph(Var, P)` is a Values-Insertion site ──────────────────────────
    //
    // `:s1 :p :g1 . :s2 :p :g2 .` plus `GRAPH :g1 { :x :q :y . }` — `:g2` is
    // never used as a graph name (no quads live under it). The inner
    // sub-`SELECT ... LIMIT 1` makes the whole `Graph` pattern row-sensitive
    // which forces `crate::expr::exists` down the
    // per-row substituted (definition) path regardless of `exists_memo` — an
    // inner whose evaluation would otherwise be memoized once and reused
    // unsoundly across outer rows, so the substituted `Graph` arm of
    // `substitute_pattern_impl` is what actually runs.

    fn f1_graph_variable_ds() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let q = b.intern_iri("http://example.org/q").unwrap();
        let s1 = b.intern_iri("http://example.org/s1").unwrap();
        let s2 = b.intern_iri("http://example.org/s2").unwrap();
        let g1 = b.intern_iri("http://example.org/g1").unwrap();
        let g2 = b.intern_iri("http://example.org/g2").unwrap();
        let x = b.intern_iri("http://example.org/x").unwrap();
        let y = b.intern_iri("http://example.org/y").unwrap();
        b.push_quad(s1, p, g1, None).unwrap();
        b.push_quad(s2, p, g2, None).unwrap();
        b.push_quad(x, q, y, Some(g1)).unwrap();
        b.freeze().expect("freeze")
    }

    #[test]
    fn exists_correlated_graph_variable_restricts_to_the_bound_graph() {
        let ds = f1_graph_variable_ds();
        let q = "PREFIX : <http://example.org/> \
                 SELECT ?s WHERE { \
                   ?s :p ?g \
                   FILTER EXISTS { \
                     GRAPH ?g { SELECT ?a WHERE { ?a :q ?b } LIMIT 1 } \
                   } \
                 }";
        let rows = run_rows(&ds, q, true);
        assert_eq!(
            rows,
            vec![vec!["<http://example.org/s1>".to_owned()]],
            "EXISTS/GRAPH ?g must restrict the graph scan to μ's OWN \
             ?g, not resolve it against a plan-wide binding blind to which outer \
             row is under test"
        );
        assert_eq!(
            rows,
            run_rows(&ds, q, false),
            "memo on/off must agree (this shape is row-sensitive so the memo \
             flag never applies, but the invariant should hold regardless)"
        );
    }

    #[test]
    fn not_exists_correlated_graph_variable_matches_the_positive_polarity() {
        let ds = f1_graph_variable_ds();
        let q = "PREFIX : <http://example.org/> \
                 SELECT ?s WHERE { \
                   ?s :p ?g \
                   FILTER NOT EXISTS { \
                     GRAPH ?g { SELECT ?a WHERE { ?a :q ?b } LIMIT 1 } \
                   } \
                 }";
        let rows = run_rows(&ds, q, true);
        assert_eq!(
            rows,
            vec![vec!["<http://example.org/s2>".to_owned()]],
            "NOT EXISTS is the exact complement of the positive-polarity test \
             above: only :s2 (whose ?g, :g2, owns no quads) may pass"
        );
    }

    #[test]
    fn exists_graph_name_bound_to_a_blank_node_restricts_correctly() {
        // RDF 1.2 admits a blank node as a graph name (`require_graph_name` in
        // `crates/rdf-core/src/ir/validate.rs`) but never a literal or a quoted
        // triple. A blank-node binding is a non-IRI `GroundTerm` the `Graph` arm
        // cannot resolve to `NamedNodePattern::NamedNode`, so `?g` stays a
        // variable and `eval_graph_var` still enumerates every named graph; the
        // retained `Values` join is what restricts that enumeration to μ's own
        // blank-node term, exactly as the `NamedNode` case restricts via
        // resolution instead.
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let q = b.intern_iri("http://example.org/q").unwrap();
        let s1 = b.intern_iri("http://example.org/s1").unwrap();
        let s2 = b.intern_iri("http://example.org/s2").unwrap();
        let x = b.intern_iri("http://example.org/x").unwrap();
        let y = b.intern_iri("http://example.org/y").unwrap();
        let g1 = b.intern_blank("g1", BlankScope::DEFAULT).unwrap();
        let g2 = b.intern_blank("g2", BlankScope::DEFAULT).unwrap();
        b.push_quad(s1, p, g1, None).unwrap();
        b.push_quad(s2, p, g2, None).unwrap();
        b.push_quad(x, q, y, Some(g1)).unwrap();
        let ds = b.freeze().expect("freeze");

        let query = "PREFIX : <http://example.org/> \
                      SELECT ?s WHERE { \
                        ?s :p ?g \
                        FILTER EXISTS { \
                          GRAPH ?g { SELECT ?a WHERE { ?a :q ?b } LIMIT 1 } \
                        } \
                      }";
        let rows = run_rows(&ds, query, true);
        assert_eq!(
            rows,
            vec![vec!["<http://example.org/s1>".to_owned()]],
            "a blank-node graph name must restrict exactly like an IRI one"
        );
    }

    // ── Correlation invisible through nested-EXISTS triple positions ────────
    //
    // `expr_vars`'s `Exists` arm previously walked a nested EXISTS's inner
    // pattern with an expression-positions-only walk, so a
    // correlation reaching the nested inner SOLELY through a triple position
    // (never an expression position of its own) was invisible to the
    // enclosing `exists()` call's correlation test, which then wrongly took
    // the evaluate-once-and-probe fast path.

    #[test]
    fn nested_aggregate_sort_key_variables_participate_in_values_insertion() {
        let query = purrdf_sparql_algebra::SparqlParser::new()
            .parse_query(
                "SELECT (FOLD(?v ORDER BY ASC(?sort_only) \
                 DESC(EXISTS { ?nested_only <http://example.org/p> ?o })) AS ?list) \
                 WHERE { VALUES ?v { 1 } }",
            )
            .unwrap();
        let purrdf_sparql_algebra::Query::Select { pattern, .. } = query else {
            panic!("SELECT fixture");
        };
        let mut variables = DetHashSet::default();
        expr_vars(&Expression::Exists(Child::new(pattern)), &mut variables);
        assert!(variables.contains(&Variable::new("sort_only")));
        assert!(variables.contains(&Variable::new("nested_only")));
    }

    fn f3_nested_exists_ds() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let q = b.intern_iri("http://example.org/q").unwrap();
        let d = b.intern_iri("http://example.org/d").unwrap();
        let c = b.intern_iri("http://example.org/c").unwrap();
        let e = b.intern_iri("http://example.org/e").unwrap();
        let y1 = b.intern_iri("http://example.org/y1").unwrap();
        b.push_quad(d, p, c, None).unwrap();
        b.push_quad(e, q, y1, None).unwrap();
        b.freeze().expect("freeze")
    }

    #[test]
    fn exists_nested_inner_triple_position_correlates() {
        let ds = f3_nested_exists_ds();
        let q = "PREFIX : <http://example.org/> \
                 SELECT ?x WHERE { \
                   ?x :p :c \
                   FILTER EXISTS { FILTER NOT EXISTS { ?x :q ?y } } \
                 }";
        let rows = run_rows(&ds, q, true);
        assert_eq!(
            rows,
            vec![vec!["<http://example.org/d>".to_owned()]],
            ":d has no :q triple of its own, so the nested NOT EXISTS is true \
             FOR :d and the outer EXISTS holds; the pre-fix classifier evaluated \
             the nested NOT EXISTS with ?x free (any subject), found :e :q :y1, \
             and wrongly made it false — hence the outer EXISTS empty — for \
             every outer row alike"
        );
        assert_eq!(
            rows,
            run_rows(&ds, q, false),
            "memo on/off must agree once the nested-EXISTS correlation is detected"
        );
    }

    #[test]
    fn not_exists_nested_inner_triple_position_correlates() {
        // The polarity twin: `FILTER NOT EXISTS { FILTER NOT EXISTS { ?x :q ?y } }`
        // is `EXISTS { ?x :q ?y }` restated through double negation — only a
        // subject with an OWN `:q` triple may pass, which excludes :d (its only
        // `:q` neighbor in the data is :e, a different subject). Pre-fix, the
        // SAME unwidened classifier fires on this shape's `Not(Exists(..))`
        // condition too (the classifier is evaluated once, for the OUTER
        // `exists()` call, over the whole `Filter{expr: Not(Exists(inner)), ..}`
        // node) — the inner NOT EXISTS collapses to one GLOBAL boolean (`false`,
        // because :e :q :y1 exists somewhere) instead of one answer per outer
        // `?x`, and doubly negating a constant `false` wrongly admits :d.
        let ds = f3_nested_exists_ds();
        let q = "PREFIX : <http://example.org/> \
                 SELECT ?x WHERE { \
                   ?x :p :c \
                   FILTER NOT EXISTS { FILTER NOT EXISTS { ?x :q ?y } } \
                 }";
        let rows = run_rows(&ds, q, true);
        assert_eq!(
            rows,
            Vec::<Vec<String>>::new(),
            ":d has no :q triple of its own, so the doubly-negated form must be \
             empty — the pre-fix classifier wrongly admitted :d"
        );
    }

    /// Tags the `LANGTAG` grammar refuses. Before the gate every one of these
    /// reached a serializer verbatim — `"x"@en us` in TSV, `"xml:lang":"en us"`
    /// in JSON — output no SPARQL-results reader can parse back.
    ///
    /// # What each entry actually exercises
    ///
    /// Read this before trusting the corpus as evidence about
    /// [`LANGTAG_PROFILE`] itself, because only part of it is:
    ///
    /// * `"en us"`, `"-"` and `"!!!"` contain characters the SPARQL **tokenizer**
    ///   cannot put inside a `LANGTAG` token at all, so on the parser side of
    ///   `str_lang_agrees_with_the_profile_the_query_parser_already_enforces`
    ///   they never reach a profile — they are evidence that STRLANG refuses
    ///   what the concrete syntax cannot even spell, not evidence about which
    ///   profile either door uses.
    /// * `"1"`, `"9-9"`, `"123-456"` and `"en-"` are well-formed token shapes
    ///   that the profile — not the tokenizer — rejects, so these genuinely
    ///   test the grammar on both sides.
    /// * `"abcdefghi"` is the one entry that separates
    ///   [`Profile::ConcreteSyntaxLangtagBounded`](purrdf_iri::langtag::Profile::ConcreteSyntaxLangtagBounded)
    ///   from its unbounded sibling `ConcreteSyntaxLangtag`. The two profiles
    ///   differ ONLY by RFC 5646 §2.1's eight-character ceiling on non-private
    ///   subtags, so without a nine-character subtag here every verdict in the
    ///   corpus would be identical under either profile and the agreement test
    ///   could not see the eval gate drift toward permissiveness. `abcdefgh`
    ///   (eight) is accepted; this is the first refused length.
    const REFUSED_TAGS: &[&str] = &[
        "en us",
        "1",
        "9-9",
        "123-456",
        "en-",
        "-",
        "!!!",
        "abcdefghi",
    ];

    /// Tags that MUST still bind. The over-refusal half: three of these
    /// (`i-enochian`, the two `x-` private-use tags) and the two
    /// terminal-only shapes (`en-fr-jura`, `fr-be-fbcl`) are exactly what a
    /// profile chosen one notch too strict would silently start dropping.
    ///
    /// `en-x-cantbethislong` is the mirror of `"abcdefghi"` above: the §2.1
    /// ceiling that refuses a nine-character `language` subtag **lifts** after
    /// the `x` private-use marker, so this pins the exact shape of the bound
    /// rather than just its existence. Without it, a gate that clamped every
    /// subtag to eight characters would still pass the whole corpus while
    /// silently dropping PurRDF's own `x-`-tagged artifacts.
    const ACCEPTED_TAGS: &[&str] = &[
        "en",
        "en-US",
        "zh-Hans-CN",
        "de-CH-x-phonebk",
        "i-enochian",
        "x-purrdf-afrikaans",
        "x-gmeow-english",
        "en-fr-jura",
        "fr-be-fbcl",
        "en-x-cantbethislong",
    ];

    /// `STRLANG(lexical, tag)` as a whole [`TermValue`], or `None` when the
    /// expression is unbound (a SPARQL expression error).
    fn str_lang(ds: &RdfDataset, lexical: &str, tag: &str) -> Option<TermValue> {
        let mut ctx = EvalCtx::new(ds);
        let schema = VarSchema::default();
        let expr = Expression::FunctionCall(Function::StrLang, vec![lit(lexical), lit(tag)].into());
        let term = eval_expr(&expr, &[], &schema, &mut ctx).expect("eval")?;
        Some(value_of(&ctx, term).unwrap())
    }

    /// `STRLANGDIR(lexical, tag, dir)` as a whole [`TermValue`], or `None`.
    fn str_lang_dir(ds: &RdfDataset, lexical: &str, tag: &str, dir: &str) -> Option<TermValue> {
        let mut ctx = EvalCtx::new(ds);
        let schema = VarSchema::default();
        let expr = Expression::FunctionCall(
            Function::StrLangDir,
            vec![lit(lexical), lit(tag), lit(dir)].into(),
        );
        let term = eval_expr(&expr, &[], &schema, &mut ctx).expect("eval")?;
        Some(value_of(&ctx, term).unwrap())
    }

    /// The language tag of a literal `TermValue`, for assertions.
    fn tag_of(value: &TermValue) -> Option<&str> {
        match value {
            TermValue::Literal { language, .. } => language.as_deref(),
            _ => None,
        }
    }

    #[test]
    fn str_lang_refuses_a_tag_the_grammar_refuses() {
        let ds = empty_ds();
        for tag in REFUSED_TAGS {
            assert_eq!(
                str_lang(&ds, "x", tag),
                None,
                "STRLANG(\"x\", {tag:?}) must be a SPARQL expression error (unbound), \
                 not a literal a serializer then writes out unreadably"
            );
        }
    }

    #[test]
    fn str_lang_still_binds_every_tag_the_grammar_takes() {
        let ds = empty_ds();
        for tag in ACCEPTED_TAGS {
            let value = str_lang(&ds, "x", tag)
                .unwrap_or_else(|| panic!("STRLANG(\"x\", {tag:?}) must still bind"));
            assert_eq!(
                tag_of(&value),
                Some(purrdf_iri::langtag::identity_fold(tag).as_str()),
                "the gate must not change which tag STRLANG produces, only \
                 whether it produces one"
            );
        }
    }

    #[test]
    fn str_lang_dir_refuses_a_tag_the_grammar_refuses() {
        let ds = empty_ds();
        for tag in REFUSED_TAGS {
            // A base direction does not rescue a non-tag: `"x"@en us--ltr` is as
            // unreadable as `"x"@en us`, and that is what this emitted before.
            assert_eq!(
                str_lang_dir(&ds, "x", tag, "ltr"),
                None,
                "STRLANGDIR(\"x\", {tag:?}, \"ltr\") must be unbound"
            );
        }
    }

    #[test]
    fn str_lang_dir_still_binds_every_tag_the_grammar_takes() {
        let ds = empty_ds();
        for tag in ACCEPTED_TAGS {
            for dir in ["ltr", "rtl"] {
                let value = str_lang_dir(&ds, "x", tag, dir).unwrap_or_else(|| {
                    panic!("STRLANGDIR(\"x\", {tag:?}, {dir:?}) must still bind")
                });
                assert_eq!(
                    tag_of(&value),
                    Some(purrdf_iri::langtag::identity_fold(tag).as_str())
                );
            }
        }
    }

    #[test]
    fn the_gate_is_case_blind_so_it_may_run_before_the_fold() {
        // `well_formed_langtag` judges the tag AS WRITTEN and `eval_str_lang`
        // lowercases afterwards. That ordering is only safe because the profile's
        // productions are case-insensitive character classes plus a length bound,
        // none of which ASCII folding can move. Prove it over both corpora rather
        // than assert it in a comment: `en-US` is the case that would break.
        for tag in ACCEPTED_TAGS.iter().chain(REFUSED_TAGS) {
            assert_eq!(
                well_formed_langtag(tag),
                well_formed_langtag(&purrdf_iri::langtag::identity_fold(tag)),
                "gating before vs after `identity_fold` must accept the same \
                 set, else the order of the two lines would be load-bearing ({tag:?})"
            );
        }
        assert!(well_formed_langtag("en-US"));
        assert!(well_formed_langtag("en-us"));
    }

    /// `STRDT(lexical, <dt>)` as a whole [`TermValue`], or `None` when the
    /// expression is unbound (a SPARQL expression error).
    fn str_dt(ds: &RdfDataset, lexical: &str, dt: &str) -> Option<TermValue> {
        let mut ctx = EvalCtx::new(ds);
        let schema = VarSchema::default();
        let expr = Expression::FunctionCall(Function::StrDt, vec![lit(lexical), iri(dt)].into());
        let term = eval_expr(&expr, &[], &schema, &mut ctx).expect("eval")?;
        Some(value_of(&ctx, term).unwrap())
    }

    /// The datatypes that have no untagged literal: naming one in `STRDT`
    /// describes a term RDF 1.2 Concepts §3.3 does not define.
    const TAG_REQUIRING_DATATYPES: &[&str] = &[RDF_LANG_STRING, RDF_DIR_LANG_STRING];

    /// Datatypes `STRDT` must keep minting. The over-refusal half: `STRDT` is a
    /// general-purpose constructor, so tightening it for the language-string
    /// datatypes must not touch anything else — including an ill-typed lexical
    /// form (`"x"^^xsd:integer`, a perfectly legal RDF term) and a datatype IRI
    /// the engine has never heard of.
    const STR_DT_SURVIVORS: &[(&str, &str)] = &[
        ("x", "http://www.w3.org/2001/XMLSchema#integer"),
        ("x", "http://www.w3.org/2001/XMLSchema#string"),
        ("1", "http://www.w3.org/2001/XMLSchema#int"),
        ("x", "http://example.org/custom"),
        ("x", "http://www.w3.org/1999/02/22-rdf-syntax-ns#HTML"),
        ("true", "http://www.w3.org/2001/XMLSchema#boolean"),
        ("2026-09-17", "http://www.w3.org/2001/XMLSchema#date"),
    ];

    #[test]
    fn str_dt_refuses_a_datatype_with_no_untagged_literal() {
        let ds = empty_ds();
        for dt in TAG_REQUIRING_DATATYPES {
            assert_eq!(
                str_dt(&ds, "x", dt),
                None,
                "STRDT(\"x\", <{dt}>) supplies no language tag, so it names a term \
                 that is not an RDF literal; it must be a SPARQL expression error \
                 (unbound), not a literal a serializer then writes into TSV that \
                 PurRDF's own N-Triples reader refuses"
            );
        }
    }

    #[test]
    fn str_dt_still_mints_every_other_datatype() {
        let ds = empty_ds();
        for (lexical, dt) in STR_DT_SURVIVORS {
            let value = str_dt(&ds, lexical, dt)
                .unwrap_or_else(|| panic!("STRDT({lexical:?}, <{dt}>) must still bind"));
            assert_eq!(
                value,
                TermValue::Literal {
                    lexical_form: (*lexical).to_owned(),
                    datatype: (*dt).to_owned(),
                    language: None,
                    direction: None,
                },
                "the gate must not change which literal STRDT produces, only \
                 whether it produces one"
            );
        }
    }

    #[test]
    fn str_dt_defers_to_the_kernels_one_literal_shape_rule() {
        // The point of the gate is that `sparql-eval` holds no second copy of
        // "which datatypes require a tag". Pin that: STRDT binds for a datatype
        // exactly when `RdfLiteral::validate_components` — the same call the
        // CONSTRUCT path's dataset builder makes — accepts the `(dt, no tag, no
        // direction)` shape STRDT is about to mint. Widen the kernel's set and
        // this test keeps passing; transcribe a private list here and it breaks.
        let ds = empty_ds();
        let survivors = STR_DT_SURVIVORS.iter().map(|(_, dt)| *dt);
        for dt in TAG_REQUIRING_DATATYPES.iter().copied().chain(survivors) {
            assert_eq!(
                str_dt(&ds, "x", dt).is_some(),
                RdfLiteral::validate_components(dt, None, None).is_ok(),
                "STRDT and the IR kernel must agree about <{dt}>"
            );
        }
    }

    #[test]
    fn str_dt_and_construct_agree_about_the_language_string_datatypes() {
        // The asymmetry this closes, stated as the two doors themselves: a
        // CONSTRUCT template routes the term through `RdfDatasetBuilder`, which
        // refuses it with `rdf-ir-literal-shape`, while SELECT interned it into
        // the evaluator's scratch arena that the builder never sees. Build the
        // literal the old SELECT path produced and confirm the builder — not a
        // re-statement of its rule — is what rejects it.
        for dt in TAG_REQUIRING_DATATYPES {
            let error = RdfLiteral::validate_components(dt, None, None)
                .expect_err("the kernel must refuse a language-string datatype with no tag");
            assert_eq!(
                error,
                purrdf_core::LiteralComponentError::LanguageDatatypeWithoutLanguage
            );
        }
    }

    #[test]
    fn str_lang_agrees_with_the_profile_the_query_parser_already_enforces() {
        // The asymmetry this forbids: a tag written as a literal `@tag` in query
        // text is refused by the parser, and a tag routed through a CONSTRUCT
        // template is refused by the dataset builder, while STRLANG builds one at
        // runtime into a scratch arena that neither of those gates can see. One
        // profile, one accept set, whichever door the tag comes through.
        let ds = empty_ds();
        for tag in ACCEPTED_TAGS.iter().chain(REFUSED_TAGS) {
            let bound = str_lang(&ds, "x", tag).is_some();
            assert_eq!(
                bound,
                purrdf_sparql_algebra::SparqlParser::new()
                    .parse_query(&format!("SELECT * WHERE {{ BIND(\"x\"@{tag} AS ?v) }}"))
                    .is_ok(),
                "STRLANG and the concrete-syntax `@{tag}` must agree"
            );
        }
    }

    #[test]
    fn the_corpus_can_actually_see_the_two_gates_drift_apart() {
        // `str_lang_agrees_with_the_profile_the_query_parser_already_enforces`
        // is only worth its name if the corpus contains a tag the candidate
        // profiles DISAGREE about; otherwise swapping `LANGTAG_PROFILE` for a
        // laxer one leaves every verdict unchanged and the agreement test green
        // while the two doors have silently parted. `ConcreteSyntaxLangtagBounded`
        // and `ConcreteSyntaxLangtag` differ ONLY by RFC 5646 §2.1's
        // eight-character ceiling outside private use, so the discriminator has
        // to be an over-long non-private subtag. Assert one is present rather
        // than trusting a reader to notice.
        use purrdf_iri::langtag::{Profile, is_well_formed_with};
        assert!(
            ACCEPTED_TAGS
                .iter()
                .chain(REFUSED_TAGS)
                .any(
                    |tag| is_well_formed_with(tag, Profile::ConcreteSyntaxLangtagBounded)
                        != is_well_formed_with(tag, Profile::ConcreteSyntaxLangtag)
                ),
            "the corpus must contain a tag the bounded and unbounded profiles \
             judge differently, or the agreement test cannot detect drift \
             toward permissiveness"
        );
        // Name the discriminator so a later edit that drops it fails here with
        // the reason rather than only weakening the `any` above: refused by both
        // gates today, and refused only because of the length bound.
        assert!(!well_formed_langtag("abcdefghi"));
        assert!(is_well_formed_with(
            "abcdefghi",
            Profile::ConcreteSyntaxLangtag
        ));
        assert!(well_formed_langtag("abcdefgh"), "eight is still fine");
        // …and the mirror: the ceiling lifts after the `x` private-use marker,
        // so a nine-character PRIVATE subtag must still be accepted. This is the
        // over-refusal half of the same bound.
        assert!(well_formed_langtag("en-x-cantbethislong"));
    }

    // ── strictness: the planner's classification, held to the evaluator ──────────

    /// The data the strictness samples read: the one-member `rdf:List` headed by
    /// `<https://example.org/list>`, holding `"a"`.
    fn list_ds() -> Arc<RdfDataset> {
        use purrdf_iri::vocab::rdf::NS as RDF;
        let mut builder = RdfDatasetBuilder::new();
        let head = builder.intern_iri("https://example.org/list").unwrap();
        let first = builder.intern_iri(&format!("{RDF}first")).unwrap();
        let rest = builder.intern_iri(&format!("{RDF}rest")).unwrap();
        let nil = builder.intern_iri(&format!("{RDF}nil")).unwrap();
        let member = builder.intern_literal(RdfLiteral::simple("a")).unwrap();
        builder.push_quad(head, first, member, None).unwrap();
        builder.push_quad(head, rest, nil, None).unwrap();
        builder.freeze().expect("freeze")
    }

    /// Whether `expr` evaluates to a value — `false` for no value and for a hard error
    /// alike, since neither is true under a `FILTER`.
    fn has_value(ds: &RdfDataset, expr: &Expression) -> bool {
        let mut ctx =
            EvalCtx::new(ds).with_standpoint_predicates(crate::eval::StandpointPredicates::new(
                "https://example.org/accordingTo",
                "https://example.org/sharpens",
            ));
        let schema = VarSchema::default();
        matches!(eval_expr(expr, &[], &schema, &mut ctx), Ok(Some(_)))
    }

    /// Argument lists on which each built-in has a value, several where the answer for
    /// an unbound argument could depend on the others (an optional argument present or
    /// absent, a variadic function at two lengths).
    #[allow(clippy::too_many_lines)] // one table row per built-in, kept together
    fn strictness_samples(function: &Function) -> Vec<Vec<Expression>> {
        use purrdf_cdt::CdtFn;
        use purrdf_xsd::datatype::XSD_NS as XSD;
        let int = |n: &str| typed_lit(n, &format!("{XSD}integer"));
        let date_time = || typed_lit("2020-01-02T03:04:05Z", &format!("{XSD}dateTime"));
        let cdt = |kind: CdtFn, args: Vec<Expression>| {
            Expression::FunctionCall(
                Function::Cdt(purrdf_sparql_algebra::CdtCall {
                    fn_kind: kind,
                    iri: kind.iri().to_owned(),
                }),
                args.into(),
            )
        };
        let list = || cdt(CdtFn::ListConstructor, vec![int("1"), int("2")]);
        let map = || cdt(CdtFn::MapConstructor, vec![int("1"), lit("one")]);
        let triple = || {
            Expression::FunctionCall(
                Function::Triple,
                vec![
                    iri("https://example.org/s"),
                    iri("https://example.org/p"),
                    iri("https://example.org/o"),
                ]
                .into(),
            )
        };
        let rdf_list = || iri("https://example.org/list");
        match function {
            Function::Str
            | Function::Datatype
            | Function::StrLen
            | Function::UCase
            | Function::LCase
            | Function::EncodeForUri
            | Function::Md5
            | Function::Sha1
            | Function::Sha256
            | Function::Sha384
            | Function::Sha512
            | Function::Sha3_224
            | Function::Sha3_256
            | Function::Sha3_384
            | Function::Sha3_512
            | Function::IsIri
            | Function::IsUri
            | Function::IsBlank
            | Function::IsLiteral
            | Function::IsNumeric
            | Function::IsTriple
            | Function::LangDir
            | Function::HasLang
            | Function::HasLangDir
            | Function::BNode => vec![vec![lit("abc")]],
            Function::Lang => vec![vec![Expression::Literal(Literal::new_lang(
                "abc", "en", None,
            ))]],
            Function::Iri | Function::Uri => vec![vec![lit("https://example.org/x")]],
            Function::LangMatches => vec![vec![lit("en"), lit("*")]],
            Function::Rand | Function::Now | Function::Uuid | Function::StrUuid => {
                vec![Vec::new()]
            }
            Function::Abs | Function::Ceil | Function::Floor | Function::Round => {
                vec![vec![int("1")]]
            }
            Function::Concat => vec![vec![lit("a"), lit("b")], vec![lit("a"), lit("b"), lit("c")]],
            Function::SubStr => vec![
                vec![lit("abc"), int("2")],
                vec![lit("abc"), int("1"), int("2")],
            ],
            Function::Replace => vec![
                vec![lit("abc"), lit("b"), lit("x")],
                vec![lit("abc"), lit("b"), lit("x"), lit("i")],
            ],
            Function::Regex => vec![
                vec![lit("abc"), lit("b")],
                vec![lit("abc"), lit("b"), lit("i")],
            ],
            Function::Contains
            | Function::StrStarts
            | Function::StrEnds
            | Function::StrBefore
            | Function::StrAfter => vec![vec![lit("abc"), lit("b")]],
            Function::Year
            | Function::Month
            | Function::Day
            | Function::Hours
            | Function::Minutes
            | Function::Seconds
            | Function::Timezone
            | Function::Tz => vec![vec![date_time()]],
            Function::Adjust => vec![vec![
                date_time(),
                typed_lit("PT1H", &format!("{XSD}dayTimeDuration")),
            ]],
            Function::StrLang => vec![vec![lit("abc"), lit("en")]],
            Function::StrDt => vec![vec![lit("1"), iri(&format!("{XSD}integer"))]],
            Function::StrLangDir => vec![vec![lit("abc"), lit("en"), lit("ltr")]],
            Function::Triple => vec![vec![
                iri("https://example.org/s"),
                iri("https://example.org/p"),
                iri("https://example.org/o"),
            ]],
            Function::Subject | Function::Predicate | Function::Object => vec![vec![triple()]],
            Function::Purrdf(call) => match call.fn_kind {
                PurrdfFn::HeldIn => vec![vec![
                    iri("https://example.org/reifier"),
                    iri("https://example.org/standpoint"),
                ]],
                PurrdfFn::ListLength => vec![vec![rdf_list()]],
                PurrdfFn::ListGet => vec![vec![rdf_list(), int("0")]],
                PurrdfFn::ListIndexOf | PurrdfFn::ListContains => {
                    vec![vec![rdf_list(), lit("a")]]
                }
                PurrdfFn::ListSlice => vec![vec![rdf_list(), int("0"), int("1")]],
                PurrdfFn::ListConcat => vec![vec![rdf_list(), rdf_list()]],
            },
            Function::Cdt(call) => match call.fn_kind {
                CdtFn::ListConstructor => vec![vec![int("1")], vec![int("1"), int("2")]],
                CdtFn::MapConstructor => vec![vec![int("1"), lit("one")]],
                CdtFn::Concat => vec![vec![list(), list()]],
                CdtFn::Contains => vec![vec![list(), int("1")]],
                CdtFn::Get => vec![vec![list(), int("1")]],
                CdtFn::Head | CdtFn::Tail | CdtFn::Reverse | CdtFn::Size => vec![vec![list()]],
                CdtFn::Subseq => vec![vec![list(), int("1")], vec![list(), int("1"), int("1")]],
                CdtFn::ContainsKey | CdtFn::Remove => vec![vec![map(), int("1")]],
                CdtFn::Keys => vec![vec![map()]],
                CdtFn::Merge => vec![vec![map(), map()]],
                CdtFn::Put => vec![vec![map(), int("2")], vec![map(), int("2"), lit("two")]],
            },
            Function::Custom(_) => Vec::new(),
        }
    }

    /// Every function the evaluator dispatches.
    fn every_function() -> Vec<Function> {
        let purrdf = |kind: PurrdfFn| {
            Function::Purrdf(purrdf_sparql_algebra::PurrdfCall {
                fn_kind: kind,
                iri: format!("https://example.org/fn/{}", kind.local_name()),
            })
        };
        let mut every = vec![
            Function::Str,
            Function::Lang,
            Function::LangMatches,
            Function::Datatype,
            Function::Iri,
            Function::Uri,
            Function::BNode,
            Function::Rand,
            Function::Abs,
            Function::Ceil,
            Function::Floor,
            Function::Round,
            Function::Concat,
            Function::SubStr,
            Function::StrLen,
            Function::Replace,
            Function::UCase,
            Function::LCase,
            Function::EncodeForUri,
            Function::Contains,
            Function::StrStarts,
            Function::StrEnds,
            Function::StrBefore,
            Function::StrAfter,
            Function::Year,
            Function::Month,
            Function::Day,
            Function::Hours,
            Function::Minutes,
            Function::Seconds,
            Function::Timezone,
            Function::Tz,
            Function::Adjust,
            Function::Now,
            Function::Uuid,
            Function::StrUuid,
            Function::Md5,
            Function::Sha1,
            Function::Sha256,
            Function::Sha384,
            Function::Sha512,
            Function::Sha3_224,
            Function::Sha3_256,
            Function::Sha3_384,
            Function::Sha3_512,
            Function::StrLang,
            Function::StrDt,
            Function::IsIri,
            Function::IsUri,
            Function::IsBlank,
            Function::IsLiteral,
            Function::IsNumeric,
            Function::Regex,
            Function::Triple,
            Function::Subject,
            Function::Predicate,
            Function::Object,
            Function::IsTriple,
            Function::LangDir,
            Function::StrLangDir,
            Function::HasLang,
            Function::HasLangDir,
        ];
        every.extend(
            [
                PurrdfFn::HeldIn,
                PurrdfFn::ListLength,
                PurrdfFn::ListGet,
                PurrdfFn::ListIndexOf,
                PurrdfFn::ListContains,
                PurrdfFn::ListSlice,
                PurrdfFn::ListConcat,
            ]
            .map(purrdf),
        );
        every.extend(purrdf_cdt::CDT_FUNCTIONS.map(|kind| {
            Function::Cdt(purrdf_sparql_algebra::CdtCall {
                fn_kind: kind,
                iri: kind.iri().to_owned(),
            })
        }));
        every
    }

    /// **The planner's strictness classification is the evaluator's.** For every
    /// built-in the evaluator dispatches and every argument position of every sample,
    /// the call is evaluated with that argument unbound (a variable no row binds): a
    /// position the planner (`crate::property_fn_plan::strict_in_argument`) calls
    /// strict must leave the call without a value on EVERY sample — else a `FILTER`
    /// over it would be taken to bind a variable it passes unbound — and one it calls
    /// otherwise must give the call a value on at least one — else a `FILTER` the
    /// evaluator only ever passes with the variable bound is refused. Each sample is
    /// first checked to have a value with every argument bound, so "no value when
    /// unbound" is the argument's doing.
    ///
    /// A custom function is the one exception, and is asserted as such: it is resolved
    /// at run time against the host's registrations, so it is classified as needing
    /// nothing, whatever the evaluator does without a registration.
    #[test]
    fn every_built_in_is_strict_exactly_where_the_planner_says() {
        let ds = list_ds();
        let unbound = || Expression::Variable(Variable::new("unbound"));
        let mut mismatches = Vec::new();
        for function in every_function() {
            let samples = strictness_samples(&function);
            assert!(!samples.is_empty(), "{function:?} has a sample");
            let arity = samples.iter().map(Vec::len).max().unwrap_or(0);
            for sample in &samples {
                assert!(
                    has_value(
                        &ds,
                        &Expression::FunctionCall(function.clone(), sample.clone().into())
                    ),
                    "{function:?}{sample:?} has a value with every argument bound"
                );
            }
            for position in 0..arity {
                let answers: Vec<bool> = samples
                    .iter()
                    .filter(|sample| position < sample.len())
                    .map(|sample| {
                        let mut args = sample.clone();
                        args[position] = unbound();
                        has_value(
                            &ds,
                            &Expression::FunctionCall(function.clone(), args.into()),
                        )
                    })
                    .collect();
                let evaluator_strict = answers.iter().all(|answer| !answer);
                let planner_strict =
                    crate::property_fn_plan::strict_in_argument(&function, position);
                if evaluator_strict != planner_strict {
                    mismatches.push(format!(
                        "{function:?} at {position}: evaluator strict = {evaluator_strict}, \
                         planner strict = {planner_strict}"
                    ));
                }
            }
        }
        assert_eq!(mismatches, Vec::<String>::new());

        // A custom function: what the host registers decides, and a registration can
        // answer for an unbound argument — here a SPARQL-bodied function whose one
        // parameter is optional — so the planner may not call any position strict.
        const HOST_FN: &str = "https://example.org/fn/host";
        let custom = Function::Custom(NamedNode::new_unchecked(HOST_FN));
        let mut registry = crate::user_fn::UserFunctionRegistry::default();
        registry.insert(
            HOST_FN,
            crate::user_fn::UserFunction {
                params: vec![crate::user_fn::UserFnParam {
                    var: "value".to_owned(),
                    constraint: crate::user_fn::TypeConstraint::default(),
                }],
                required: 0,
                body: Arc::from("ASK {}"),
                kind: crate::user_fn::UserFnBody::Ask,
                return_constraint: crate::user_fn::TypeConstraint::default(),
            },
        );
        let bound = crate::user_fn::BoundFunctionRegistry::bound_for_test(registry);
        let mut ctx = EvalCtx::new(&*ds).with_user_functions(&bound);
        let answer = eval_expr(
            &Expression::FunctionCall(custom.clone(), vec![unbound()].into()),
            &[],
            &VarSchema::default(),
            &mut ctx,
        );
        // The failure names which way the call went rather than printing its value:
        // the value comes out of a query evaluation whose truncation record static
        // analysis reads as a credential, and the shape is the diagnostic that matters.
        assert!(
            matches!(answer, Ok(Some(_))),
            "a registered custom function can answer for an unbound argument, but it {}",
            match &answer {
                Ok(Some(_)) => "answered",
                Ok(None) => "answered no value",
                Err(_) => "was refused",
            }
        );
        assert!(
            !crate::property_fn_plan::strict_in_argument(&custom, 0),
            "so the planner takes a custom function to need nothing of its arguments"
        );
    }

    /// **A constant's truth, as the planner reads it, is the evaluator's.**
    /// `crate::property_fn_plan`'s `requires` calls a constant never true unless
    /// [`constant_ebv`] answers `true`; each literal here is evaluated for its
    /// effective boolean value and compared.
    #[test]
    fn a_constant_s_effective_boolean_value_is_the_evaluator_s() {
        use purrdf_xsd::datatype::XSD_NS as XSD;
        let ds = empty_ds();
        let literals = [
            Literal::new_simple(""),
            Literal::new_simple("x"),
            Literal::new_typed("true", NamedNode::new_unchecked(format!("{XSD}boolean"))),
            Literal::new_typed("false", NamedNode::new_unchecked(format!("{XSD}boolean"))),
            Literal::new_typed("0", NamedNode::new_unchecked(format!("{XSD}integer"))),
            Literal::new_typed("2", NamedNode::new_unchecked(format!("{XSD}integer"))),
            Literal::new_typed("NaN", NamedNode::new_unchecked(format!("{XSD}double"))),
            Literal::new_typed("zz", NamedNode::new_unchecked(format!("{XSD}integer"))),
            Literal::new_typed("2020-01-02", NamedNode::new_unchecked(format!("{XSD}date"))),
            Literal::new_lang("x", "en", None),
        ];
        for literal in literals {
            assert_eq!(
                constant_ebv(&literal),
                ebv(&ds, &Expression::Literal(literal.clone())),
                "{literal:?}"
            );
        }
    }

    // ---- n-ary chains are the left fold of their binary operator ---------------

    use purrdf_xsd::datatype::XSD_BOOLEAN as XBOOL;

    /// A `true`, `false` or type-error operand, by its three-valued value.
    fn truth(value: Option<bool>) -> Expression {
        match value {
            Some(true) => typed_lit("true", XBOOL),
            Some(false) => typed_lit("false", XBOOL),
            // `<a> < <b>`: IRIs do not order, a type error.
            None => Expression::Less(
                Child::new(iri("http://ex/a")),
                Child::new(iri("http://ex/b")),
            ),
        }
    }

    /// Every sequence of `len` three-valued operands.
    fn truth_sequences(len: u32) -> Vec<Vec<Option<bool>>> {
        (0..3_usize.pow(len))
            .map(|mut code| {
                (0..len)
                    .map(|_| {
                        let value = [Some(true), Some(false), None][code % 3];
                        code /= 3;
                        value
                    })
                    .collect()
            })
            .collect()
    }

    /// The binary-shaped left-nested tree `op(op(op(a, b), c), d)` of a chain: every
    /// node two operands, exactly the tree the binary operator's grammar builds.
    fn left_nested(
        operands: Vec<Expression>,
        node: fn(Chain<Expression>) -> Expression,
    ) -> Expression {
        let mut operands = operands.into_iter();
        let first = operands.next().expect("at least one operand");
        operands.fold(first, |left, right| node(Chain::new(left, right, [])))
    }

    /// For every sequence of two to five `true`/`false`/error operands, the n-ary `||`
    /// and `&&` evaluate to exactly what the left-nested binary tree does, and to the
    /// three-valued value computed here from the truth table: `||` is `true` if any
    /// operand is, `false` if all are, an error otherwise; `&&` dually.
    #[test]
    fn n_ary_logical_chains_are_the_left_fold_of_the_binary_operator() {
        let ds = empty_ds();
        for len in 2..=5 {
            for values in truth_sequences(len) {
                let operands: Vec<Expression> = values.iter().map(|v| truth(*v)).collect();
                let or_expected = if values.contains(&Some(true)) {
                    Some(true)
                } else if values.iter().all(|v| *v == Some(false)) {
                    Some(false)
                } else {
                    None
                };
                let and_expected = if values.contains(&Some(false)) {
                    Some(false)
                } else if values.iter().all(|v| *v == Some(true)) {
                    Some(true)
                } else {
                    None
                };
                let flat_or =
                    Expression::Or(Chain::try_from(operands.clone()).expect("two or more nodes"));
                assert_eq!(ebv(&ds, &flat_or), or_expected, "|| {values:?}");
                let flat_and =
                    Expression::And(Chain::try_from(operands.clone()).expect("two or more nodes"));
                assert_eq!(ebv(&ds, &flat_and), and_expected, "&& {values:?}");
                let nested_or = left_nested(operands.clone(), Expression::Or);
                assert_eq!(ebv(&ds, &nested_or), or_expected, "nested || {values:?}");
                let nested_and = left_nested(operands, Expression::And);
                assert_eq!(ebv(&ds, &nested_and), and_expected, "nested && {values:?}");
            }
        }
    }

    /// An operand that raises a HARD error (an unregistered custom function) fails the
    /// whole chain wherever it stands — after a `true` in `||` or a `false` in `&&`
    /// too — because the binary operator evaluates both of its operands, so the tree
    /// the chain stands for reaches every operand. Its neighbour without the hard
    /// operand answers.
    #[test]
    fn a_hard_error_anywhere_in_a_logical_chain_fails_it() {
        let ds = empty_ds();
        let hard = || {
            Expression::FunctionCall(
                Function::Custom(NamedNode::new_unchecked(
                    "https://example.org/fn/unregistered",
                )),
                vec![].into(),
            )
        };
        let run = |expr: &Expression| {
            let mut ctx = EvalCtx::new(&*ds);
            eval_ebv(expr, &[], &VarSchema::default(), &mut ctx)
        };
        let or = Expression::Or(
            Chain::try_from(vec![truth(Some(true)), truth(None), hard()])
                .expect("two or more nodes"),
        );
        assert!(run(&or).is_err());
        let and = Expression::And(
            Chain::try_from(vec![truth(Some(false)), hard(), truth(Some(true))])
                .expect("two or more nodes"),
        );
        assert!(run(&and).is_err());
        let or = Expression::Or(
            Chain::try_from(vec![truth(Some(true)), truth(None), truth(Some(false))])
                .expect("two or more nodes"),
        );
        assert_eq!(run(&or).expect("no hard error"), Some(true));
    }

    /// The terms an arithmetic chain is drawn from: integers, decimals, a float,
    /// doubles on both sides of a rounding tie, `NaN`, zero (for division), and a
    /// string, which is a type error.
    fn arithmetic_operand(index: usize) -> Expression {
        use purrdf_xsd::datatype::XSD_DECIMAL as XDEC;
        use purrdf_xsd::datatype::XSD_DOUBLE as XDBL;
        use purrdf_xsd::datatype::XSD_FLOAT as XFLT;
        match index % 11 {
            0 => typed_lit("7", XINT),
            1 => typed_lit("-3", XINT),
            2 => typed_lit("0", XINT),
            3 => typed_lit("2.5", XDEC),
            4 => typed_lit("0.1", XDEC),
            5 => typed_lit("1.5", XFLT),
            6 => typed_lit("1.0E16", XDBL),
            7 => typed_lit("1.0E0", XDBL),
            8 => typed_lit("NaN", XDBL),
            9 => typed_lit("3", XINT),
            _ => lit("x"),
        }
    }

    /// Four hundred deterministic chains of two to nine operands over every operator
    /// and every operand type evaluate, as one n-ary node, to exactly the term —
    /// lexical form and datatype, or the error — that the left-nested binary tree of
    /// one-step nodes evaluates to. The binary tree is the grammar's own shape; the
    /// chain is its left spine.
    #[test]
    fn arithmetic_chains_are_the_left_fold_of_the_binary_operators() {
        let ds = empty_ds();
        let ops = [
            ArithmeticOperator::Add,
            ArithmeticOperator::Subtract,
            ArithmeticOperator::Multiply,
            ArithmeticOperator::Divide,
        ];
        let term = |expr: &Expression| {
            let mut ctx = EvalCtx::new(&*ds);
            let term =
                eval_expr(expr, &[], &VarSchema::default(), &mut ctx).expect("no hard error");
            term.map(|t| value_of(&ctx, t).unwrap())
        };
        // A fixed linear congruential sequence: the cases are the same on every run.
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |bound: usize| {
            let drawn = purrdf_testkit::rng::lcg64_next(
                &mut state,
                purrdf_testkit::rng::LCG64_MMIX_INCREMENT,
            );
            usize::try_from(drawn >> 33).expect("31 bits fit") % bound
        };
        let mut values = 0;
        for _ in 0..400 {
            let len = 2 + next(8);
            let first = arithmetic_operand(next(11));
            let steps: Vec<(ArithmeticOperator, Expression)> = (1..len)
                .map(|_| (ops[next(4)], arithmetic_operand(next(11))))
                .collect();
            let flat = Expression::Arithmetic(
                Child::new(first.clone()),
                NonEmpty::try_from(steps.clone()).expect("one or more steps"),
            );
            let nested = steps.iter().cloned().fold(first, |left, step| {
                Expression::Arithmetic(Child::new(left), NonEmpty::new(step))
            });
            let expected = term(&nested);
            values += usize::from(expected.is_some());
            assert_eq!(term(&flat), expected, "{flat:?}");
        }
        // The cases are not all errors: most of them compare values.
        assert!(values > 100, "{values} of 400 chains have a value");
    }

    /// Every operand of an arithmetic chain is evaluated, as the binary node evaluates
    /// both of its operands: a hard error after a step that already raised a type
    /// error still fails the chain, and its neighbour without the hard operand is the
    /// ordinary type error.
    #[test]
    fn a_hard_error_after_a_type_error_in_an_arithmetic_chain_fails_it() {
        let ds = empty_ds();
        let run = |expr: &Expression| {
            let mut ctx = EvalCtx::new(&*ds);
            eval_expr(expr, &[], &VarSchema::default(), &mut ctx).map(|term| term.is_some())
        };
        let hard = Expression::FunctionCall(
            Function::Custom(NamedNode::new_unchecked(
                "https://example.org/fn/unregistered",
            )),
            vec![].into(),
        );
        let chain = Expression::Arithmetic(
            Child::new(lit("x")),
            NonEmpty::try_from(vec![
                (ArithmeticOperator::Add, typed_lit("1", XINT)),
                (ArithmeticOperator::Multiply, hard),
            ])
            .expect("one or more steps"),
        );
        assert!(run(&chain).is_err());
        let neighbour = Expression::Arithmetic(
            Child::new(lit("x")),
            NonEmpty::try_from(vec![
                (ArithmeticOperator::Add, typed_lit("1", XINT)),
                (ArithmeticOperator::Multiply, typed_lit("2", XINT)),
            ])
            .expect("one or more steps"),
        );
        assert!(!run(&neighbour).expect("no hard error"));
    }
}

/// The variable, ground-term and deferral walks against recursive readings of the same
/// input, over generated shapes, and at a depth no recursive reading could reach on a
/// small stack.
#[cfg(test)]
mod walk_tests {
    use crate::workspace::SharedWorkspace;

    use purrdf_core::{BlankScope, RdfTextDirection, TermBox, TermValue};
    use purrdf_sparql_algebra::{
        AggregateExpression, AggregateFunction, BlankNode, Chain, Child, Expression, Function,
        GraphPattern, GroundTerm, GroundTriple, Literal, NamedNode, NamedNodePattern,
        OrderExpression, PropertyFunctionCall, TermPattern, TriplePattern, Variable,
    };

    use super::{
        Deferral, FreeVars, expr_vars, ground_term_from_term_value, pattern_all_vars,
        pattern_vars_outside,
    };
    use crate::DetHashSet;

    #[derive(Default)]
    struct ReferenceFreeVars {
        direct: DetHashSet<Variable>,
        sites: Vec<SharedWorkspace<crate::deferred_exists::ExistsSite>>,
    }

    const EX: &str = "http://example.org/";
    const DEPTH: usize = 100_000;
    const SMALL_STACK: usize = 128 * 1024;

    // ── The recursive references ───────────────────────────────────────────────────

    fn reference_expr_vars(expr: &Expression, out: &mut DetHashSet<Variable>) {
        match expr {
            Expression::Variable(v) | Expression::Bound(v) => {
                out.insert(v.clone());
            }
            Expression::NamedNode(_) | Expression::Literal(_) => {}
            Expression::Or(operands) | Expression::And(operands) => {
                for operand in operands {
                    reference_expr_vars(operand, out);
                }
            }
            Expression::Arithmetic(first, steps) => {
                reference_expr_vars(first, out);
                for (_, operand) in steps {
                    reference_expr_vars(operand, out);
                }
            }
            Expression::Equal(a, b)
            | Expression::SameTerm(a, b)
            | Expression::Greater(a, b)
            | Expression::GreaterOrEqual(a, b)
            | Expression::Less(a, b)
            | Expression::LessOrEqual(a, b) => {
                reference_expr_vars(a, out);
                reference_expr_vars(b, out);
            }
            Expression::UnaryPlus(a) | Expression::UnaryMinus(a) | Expression::Not(a) => {
                reference_expr_vars(a, out);
            }
            Expression::If(c, t, e) => {
                reference_expr_vars(c, out);
                reference_expr_vars(t, out);
                reference_expr_vars(e, out);
            }
            Expression::In(needle, haystack) => {
                reference_expr_vars(needle, out);
                for h in haystack {
                    reference_expr_vars(h, out);
                }
            }
            Expression::Coalesce(items) => {
                for item in items {
                    reference_expr_vars(item, out);
                }
            }
            Expression::FunctionCall(_, args) => {
                for a in args {
                    reference_expr_vars(a, out);
                }
            }
            Expression::Exists(inner_pat) => {
                reference_pattern_vars_outside(inner_pat, None, out);
            }
        }
    }

    fn reference_term_pattern_vars(term: &TermPattern, out: &mut DetHashSet<Variable>) {
        match term {
            TermPattern::Variable(variable) => {
                out.insert(variable.clone());
            }
            TermPattern::Triple(triple) => {
                reference_term_pattern_vars(&triple.subject, out);
                if let NamedNodePattern::Variable(variable) = &triple.predicate {
                    out.insert(variable.clone());
                }
                reference_term_pattern_vars(&triple.object, out);
            }
            TermPattern::NamedNode(_) | TermPattern::BlankNode(_) | TermPattern::Literal(_) => {}
        }
    }

    fn reference_pattern_vars_outside(
        pattern: &GraphPattern,
        endpoint: Option<&Variable>,
        out: &mut DetHashSet<Variable>,
    ) {
        crate::op_count::bump(crate::op_count::Op::VarWalked);
        match pattern {
            GraphPattern::Bgp { patterns } => {
                for tp in patterns {
                    reference_term_pattern_vars(&tp.subject, out);
                    if let NamedNodePattern::Variable(v) = &tp.predicate {
                        out.insert(v.clone());
                    }
                    reference_term_pattern_vars(&tp.object, out);
                }
            }
            GraphPattern::Path {
                subject, object, ..
            } => {
                reference_term_pattern_vars(subject, out);
                reference_term_pattern_vars(object, out);
            }
            GraphPattern::Values { variables, .. } => {
                out.extend(variables.iter().cloned());
            }
            GraphPattern::PropertyFunction(call) => {
                for term in call.subject_args.iter().chain(&call.object_args) {
                    reference_term_pattern_vars(term, out);
                }
            }
            GraphPattern::Graph { name, inner } => {
                if let NamedNodePattern::Variable(v) = name {
                    out.insert(v.clone());
                }
                reference_pattern_vars_outside(inner, endpoint, out);
            }
            GraphPattern::Service { name, inner, .. } => {
                if let NamedNodePattern::Variable(v) = name {
                    if endpoint == Some(v) {
                        return;
                    }
                    out.insert(v.clone());
                }
                reference_pattern_vars_outside(inner, endpoint, out);
            }
            GraphPattern::Join { left, right }
            | GraphPattern::Minus { left, right }
            | GraphPattern::Lateral { left, right } => {
                reference_pattern_vars_outside(left, endpoint, out);
                reference_pattern_vars_outside(right, endpoint, out);
            }
            GraphPattern::Apply {
                left,
                right,
                policy,
            } => {
                reference_pattern_vars_outside(left, endpoint, out);
                reference_pattern_vars_outside(right, endpoint, out);
                for (input, driver) in &policy.inputs {
                    out.extend([input.clone(), driver.clone()]);
                }
                if let Some(optional) = &policy.optional {
                    for (input, driver) in &optional.retry_inputs {
                        out.extend([input.clone(), driver.clone()]);
                    }
                }
            }
            GraphPattern::Union { arms } => {
                for arm in arms {
                    reference_pattern_vars_outside(arm, endpoint, out);
                }
            }
            GraphPattern::LeftJoin {
                left,
                right,
                expression,
            } => {
                if let Some(e) = expression {
                    reference_expr_vars(e, out);
                }
                reference_pattern_vars_outside(left, endpoint, out);
                reference_pattern_vars_outside(right, endpoint, out);
            }
            GraphPattern::Filter { expr, inner } => {
                reference_expr_vars(expr, out);
                reference_pattern_vars_outside(inner, endpoint, out);
            }
            GraphPattern::Extend {
                inner,
                variable,
                expression,
            } => {
                out.insert(variable.clone());
                reference_expr_vars(expression, out);
                reference_pattern_vars_outside(inner, endpoint, out);
            }
            GraphPattern::Unfold {
                inner,
                expression,
                element,
                companion,
            } => {
                out.insert(element.clone());
                if let Some(companion) = companion {
                    out.insert(companion.clone());
                }
                reference_expr_vars(expression, out);
                reference_pattern_vars_outside(inner, endpoint, out);
            }
            GraphPattern::OrderBy { inner, expression } => {
                for oe in expression {
                    match oe {
                        OrderExpression::Asc(e) | OrderExpression::Desc(e) => {
                            reference_expr_vars(e, out);
                        }
                    }
                }
                reference_pattern_vars_outside(inner, endpoint, out);
            }
            GraphPattern::Group {
                inner,
                variables,
                aggregates,
            } => {
                out.extend(variables.iter().cloned());
                for (v, agg) in aggregates {
                    out.insert(v.clone());
                    for arg in agg
                        .args()
                        .iter()
                        .chain(agg.order_by().iter().map(OrderExpression::expression))
                    {
                        reference_expr_vars(arg, out);
                    }
                }
                reference_pattern_vars_outside(inner, endpoint, out);
            }
            GraphPattern::Distinct { inner }
            | GraphPattern::Reduced { inner }
            | GraphPattern::Slice { inner, .. } => {
                reference_pattern_vars_outside(inner, endpoint, out);
            }
            GraphPattern::Project { inner, variables } => {
                out.extend(variables.iter().cloned());
                reference_pattern_vars_outside(inner, endpoint, out);
            }
            GraphPattern::ProjectStar { inner, variables } => {
                out.extend(variables.iter().cloned());
                reference_pattern_vars_outside(inner, endpoint, out);
            }
        }
    }

    fn reference_ground_term(value: &TermValue) -> Option<GroundTerm> {
        Some(match value {
            TermValue::Iri(iri) => GroundTerm::NamedNode(NamedNode::new_unchecked(iri)),
            TermValue::Literal {
                lexical_form,
                datatype,
                language,
                direction,
            } => {
                let lit = if let Some(lang) = language {
                    Literal::new_lang(lexical_form, lang, *direction)
                } else {
                    Literal::new_typed(lexical_form, NamedNode::new_unchecked(datatype))
                };
                GroundTerm::Literal(lit)
            }
            TermValue::Blank { label, scope } => {
                GroundTerm::BlankNode(BlankNode::new(scope.qualify_label(label).into_owned()))
            }
            TermValue::Triple { s, p, o } => {
                let subject = reference_ground_term(s)?;
                let TermValue::Iri(p_iri) = p.as_ref() else {
                    return None;
                };
                let predicate = NamedNode::new_unchecked(p_iri);
                let object = reference_ground_term(o)?;
                GroundTerm::Triple(Child::new(GroundTriple {
                    subject,
                    predicate,
                    object,
                }))
            }
        })
    }

    impl Deferral<'_> {
        fn reference_expr_vars(&self, expr: &Expression, out: &mut ReferenceFreeVars) {
            match expr {
                Expression::Exists(body) => match self.deferred_site(body) {
                    Some((site, _)) => out.sites.push(site.clone()),
                    None => reference_expr_vars(expr, &mut out.direct),
                },
                Expression::Variable(_)
                | Expression::Bound(_)
                | Expression::NamedNode(_)
                | Expression::Literal(_) => reference_expr_vars(expr, &mut out.direct),
                _ => {
                    crate::governor::soundness::visit_expression_parts(expr, &mut |part| {
                        match part {
                            crate::governor::soundness::ExpressionPart::Sub(sub) => {
                                self.reference_expr_vars(sub, out);
                            }
                            crate::governor::soundness::ExpressionPart::Exists(body) => {
                                self.reference_expr_vars_of_body(body, out);
                            }
                            crate::governor::soundness::ExpressionPart::Call(_) => {}
                        }
                        false
                    });
                }
            }
        }

        fn reference_expr_vars_of_body(&self, body: &GraphPattern, out: &mut ReferenceFreeVars) {
            match self.deferred_site(body) {
                Some((site, _)) => out.sites.push(site.clone()),
                None => reference_pattern_vars_outside(body, None, &mut out.direct),
            }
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
                budget: 48,
            }
        }

        fn choose(&mut self, options: usize) -> usize {
            self.state.below_usize(options)
        }

        /// Whether one more compound node fits the budget.
        fn spend(&mut self) -> bool {
            if self.budget == 0 {
                return false;
            }
            self.budget -= 1;
            true
        }
    }

    fn iri(n: usize) -> NamedNode {
        NamedNode::new_unchecked(format!("{EX}p{n}"))
    }

    /// One of six variables, or the endpoint variable a `SERVICE` clause is excluded on.
    fn var(choices: &mut Choices) -> Variable {
        match choices.choose(7) {
            6 => Variable::new("ep"),
            n => Variable::new(format!("v{n}")),
        }
    }

    fn term_pattern(choices: &mut Choices) -> TermPattern {
        if !choices.spend() {
            return TermPattern::Variable(var(choices));
        }
        match choices.choose(6) {
            0 => TermPattern::NamedNode(iri(choices.choose(4))),
            1 => TermPattern::Literal(Literal::new_simple("x")),
            2 => TermPattern::BlankNode(BlankNode::new("b")),
            3 | 4 => TermPattern::Variable(var(choices)),
            _ => TermPattern::Triple(Child::new(triple_pattern(choices))),
        }
    }

    fn predicate(choices: &mut Choices) -> NamedNodePattern {
        if choices.choose(3) == 0 {
            NamedNodePattern::Variable(var(choices))
        } else {
            NamedNodePattern::NamedNode(iri(choices.choose(4)))
        }
    }

    fn triple_pattern(choices: &mut Choices) -> TriplePattern {
        TriplePattern {
            subject: term_pattern(choices),
            predicate: predicate(choices),
            object: term_pattern(choices),
        }
    }

    fn two(
        choices: &mut Choices,
        mut make: impl FnMut(&mut Choices) -> Expression,
    ) -> Chain<Expression> {
        Chain::try_from(vec![make(choices), make(choices)]).expect("two operands")
    }

    fn expression(choices: &mut Choices) -> Expression {
        if !choices.spend() {
            return match choices.choose(3) {
                0 => Expression::Literal(Literal::new_simple("k")),
                1 => Expression::Bound(var(choices)),
                _ => Expression::Variable(var(choices)),
            };
        }
        match choices.choose(14) {
            0 => Expression::Variable(var(choices)),
            1 => Expression::NamedNode(iri(1)),
            2 => Expression::Or(two(choices, expression)),
            3 => Expression::And(two(choices, expression)),
            4 => Expression::Equal(
                Child::new(expression(choices)),
                Child::new(expression(choices)),
            ),
            5 => Expression::Less(
                Child::new(expression(choices)),
                Child::new(expression(choices)),
            ),
            6 => Expression::Arithmetic(
                Child::new(expression(choices)),
                vec![(
                    purrdf_sparql_algebra::ArithmeticOperator::Add,
                    expression(choices),
                )]
                .try_into()
                .expect("one step"),
            ),
            7 => Expression::Not(Child::new(expression(choices))),
            8 => Expression::If(
                Child::new(expression(choices)),
                Child::new(expression(choices)),
                Child::new(expression(choices)),
            ),
            9 => Expression::In(
                Child::new(expression(choices)),
                vec![expression(choices), expression(choices)].into(),
            ),
            10 => Expression::Coalesce(vec![expression(choices), expression(choices)].into()),
            11 => Expression::FunctionCall(Function::Str, vec![expression(choices)].into()),
            12 => Expression::FunctionCall(Function::Lang, vec![expression(choices)].into()),
            _ => Expression::Exists(Child::new(pattern(choices))),
        }
    }

    fn bgp(choices: &mut Choices) -> GraphPattern {
        GraphPattern::Bgp {
            patterns: (0..choices.choose(3))
                .map(|_| triple_pattern(choices))
                .collect(),
        }
    }

    fn aggregate(choices: &mut Choices) -> AggregateExpression {
        if choices.choose(2) == 0 {
            AggregateExpression::new(
                AggregateFunction::Sum,
                vec![expression(choices)],
                Vec::new(),
                Vec::new(),
                false,
            )
            .expect("a one-argument SUM")
        } else {
            AggregateExpression::new(
                AggregateFunction::Fold,
                vec![expression(choices)],
                Vec::new(),
                vec![OrderExpression::Desc(expression(choices))],
                false,
            )
            .expect("a FOLD with a sort key")
        }
    }

    fn pattern(choices: &mut Choices) -> GraphPattern {
        if !choices.spend() {
            return bgp(choices);
        }
        match choices.choose(20) {
            0 => bgp(choices),
            1 => GraphPattern::Path {
                subject: term_pattern(choices),
                path: purrdf_sparql_algebra::PropertyPathExpression::NamedNode(iri(2)),
                object: term_pattern(choices),
            },
            2 => GraphPattern::Values {
                variables: vec![var(choices), var(choices)],
                bindings: Vec::new(),
            },
            3 => GraphPattern::PropertyFunction(PropertyFunctionCall {
                iri: format!("{EX}rel"),
                subject_args: vec![term_pattern(choices)],
                object_args: vec![term_pattern(choices), term_pattern(choices)],
            }),
            4 => GraphPattern::Graph {
                name: predicate(choices),
                inner: Child::new(pattern(choices)),
            },
            5 | 6 => GraphPattern::Service {
                name: if choices.choose(2) == 0 {
                    NamedNodePattern::Variable(Variable::new("ep"))
                } else {
                    predicate(choices)
                },
                inner: Child::new(pattern(choices)),
                silent: false,
            },
            7 => GraphPattern::Join {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            8 => GraphPattern::Minus {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            9 => GraphPattern::Lateral {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            10 => GraphPattern::Union {
                arms: Chain::try_from(vec![pattern(choices), pattern(choices)]).expect("two arms"),
            },
            11 => GraphPattern::LeftJoin {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
                expression: (choices.choose(2) == 0).then(|| expression(choices)),
            },
            12 => GraphPattern::Filter {
                expr: expression(choices),
                inner: Child::new(pattern(choices)),
            },
            13 => GraphPattern::Extend {
                inner: Child::new(pattern(choices)),
                variable: var(choices),
                expression: expression(choices),
            },
            14 => GraphPattern::Unfold {
                inner: Child::new(pattern(choices)),
                expression: expression(choices),
                element: var(choices),
                companion: (choices.choose(2) == 0).then(|| var(choices)),
            },
            15 => GraphPattern::OrderBy {
                inner: Child::new(pattern(choices)),
                expression: vec![
                    OrderExpression::Asc(expression(choices)),
                    OrderExpression::Desc(expression(choices)),
                ],
            },
            16 => GraphPattern::Group {
                inner: Child::new(pattern(choices)),
                variables: vec![var(choices)],
                aggregates: vec![(var(choices), aggregate(choices))],
            },
            17 => GraphPattern::Distinct {
                inner: Child::new(pattern(choices)),
            },
            18 => GraphPattern::Slice {
                inner: Child::new(pattern(choices)),
                start: 1,
                length: None,
            },
            _ => GraphPattern::Project {
                inner: Child::new(pattern(choices)),
                variables: vec![var(choices)],
            },
        }
    }

    /// A generated term value: an IRI, a literal of each kind, a blank node in a
    /// scope, or a quoted triple — whose predicate is a literal one time in eight, the
    /// one shape with no ground form.
    fn term_value(choices: &mut Choices) -> TermValue {
        if !choices.spend() {
            return TermValue::iri(format!("{EX}leaf"));
        }
        match choices.choose(8) {
            0 => TermValue::iri(format!("{EX}i{}", choices.choose(3))),
            1 => TermValue::Literal {
                lexical_form: "12".to_owned(),
                datatype: "http://www.w3.org/2001/XMLSchema#integer".to_owned(),
                language: None,
                direction: None,
            },
            2 => TermValue::Literal {
                lexical_form: "hello".to_owned(),
                datatype: "http://www.w3.org/1999/02/22-rdf-syntax-ns#langString".to_owned(),
                language: Some("en".to_owned()),
                direction: None,
            },
            3 => TermValue::Literal {
                lexical_form: "שלום".to_owned(),
                datatype: "http://www.w3.org/1999/02/22-rdf-syntax-ns#dirLangString".to_owned(),
                language: Some("he".to_owned()),
                direction: Some(if choices.choose(2) == 0 {
                    RdfTextDirection::Rtl
                } else {
                    RdfTextDirection::Ltr
                }),
            },
            4 => TermValue::Blank {
                label: format!("b{}", choices.choose(2)),
                scope: if choices.choose(2) == 0 {
                    BlankScope::DEFAULT
                } else {
                    BlankScope(1)
                },
            },
            _ => {
                let s = term_value(choices);
                let p = if choices.choose(8) == 0 {
                    TermValue::Literal {
                        lexical_form: "not an IRI".to_owned(),
                        datatype: "http://www.w3.org/2001/XMLSchema#string".to_owned(),
                        language: None,
                        direction: None,
                    }
                } else {
                    TermValue::iri(format!("{EX}q{}", choices.choose(3)))
                };
                let o = term_value(choices);
                TermValue::Triple {
                    s: TermBox::new(s),
                    p: TermBox::new(p),
                    o: TermBox::new(o),
                }
            }
        }
    }

    fn sorted<'a>(vars: impl IntoIterator<Item = &'a Variable>) -> Vec<String> {
        let mut names: Vec<String> = vars.into_iter().map(|v| v.as_str().to_owned()).collect();
        names.sort();
        names
    }

    fn a_triple(choices: &mut Choices) -> TriplePattern {
        TriplePattern {
            subject: TermPattern::Variable(var(choices)),
            predicate: NamedNodePattern::NamedNode(iri(0)),
            object: TermPattern::Variable(var(choices)),
        }
    }

    // ── The tests ──────────────────────────────────────────────────────────────────

    /// The work-list walks report exactly the variables the recursion reports, and
    /// count exactly as many pattern nodes, with and without an endpoint excluded.
    #[test]
    fn the_variable_walks_agree_with_their_recursive_references() {
        let endpoint = Variable::new("ep");
        let mut excluded_something = 0;
        for seed in 0..400_u64 {
            let mut choices = Choices::new(seed);
            let shape = pattern(&mut choices);
            let expr = expression(&mut choices);
            let term = term_pattern(&mut choices);

            for exclude in [None, Some(&endpoint)] {
                crate::op_count::reset();
                let mut ours = DetHashSet::default();
                pattern_vars_outside(&shape, exclude, &mut ours);
                let our_count = crate::op_count::read().var_walked;
                crate::op_count::reset();
                let mut expected = DetHashSet::default();
                reference_pattern_vars_outside(&shape, exclude, &mut expected);
                let expected_count = crate::op_count::read().var_walked;
                assert_eq!(
                    sorted(ours.iter()),
                    sorted(expected.iter()),
                    "seed {seed}: {shape:?}"
                );
                assert_eq!(our_count, expected_count, "seed {seed}: nodes walked");
            }
            let mut all = DetHashSet::default();
            pattern_all_vars(&shape, &mut all);
            let mut outside = DetHashSet::default();
            pattern_vars_outside(&shape, Some(&endpoint), &mut outside);
            excluded_something += usize::from(sorted(all.iter()) != sorted(outside.iter()));

            let mut ours = DetHashSet::default();
            expr_vars(&expr, &mut ours);
            let mut expected = DetHashSet::default();
            reference_expr_vars(&expr, &mut expected);
            assert_eq!(
                sorted(ours.iter()),
                sorted(expected.iter()),
                "seed {seed}: {expr:?}"
            );

            let mut ours = DetHashSet::default();
            term.collect_variables(&mut ours);
            let mut expected = DetHashSet::default();
            reference_term_pattern_vars(&term, &mut expected);
            assert_eq!(
                sorted(ours.iter()),
                sorted(expected.iter()),
                "seed {seed}: {term:?}"
            );
        }
        assert!(
            excluded_something > 20,
            "the generator produces shapes where the excluded endpoint matters \
             ({excluded_something} of 400)"
        );
    }

    /// A variable named only at the bottom of a hundred thousand nested `FILTER EXISTS`
    /// bodies, and one at the bottom of a hundred thousand negations, are reported on a
    /// 128 KiB stack.
    #[test]
    fn a_hundred_thousand_level_pattern_and_expression_are_read_on_a_128_kib_thread() {
        let (pattern_vars, expr_vars_found, term_vars) =
            purrdf_stack::on_stack(SMALL_STACK, || {
                let mut shape = GraphPattern::Bgp {
                    patterns: vec![TriplePattern {
                        subject: TermPattern::Variable(Variable::new("deep")),
                        predicate: NamedNodePattern::NamedNode(iri(0)),
                        object: TermPattern::NamedNode(iri(1)),
                    }],
                };
                for _ in 0..DEPTH {
                    shape = GraphPattern::Filter {
                        expr: Expression::Exists(Child::new(shape)),
                        inner: Child::new(GraphPattern::Bgp {
                            patterns: Vec::new(),
                        }),
                    };
                }
                let mut expr = Expression::Variable(Variable::new("negated"));
                for _ in 0..DEPTH {
                    expr = Expression::Not(Child::new(expr));
                }
                let mut term = TermPattern::Variable(Variable::new("quoted"));
                for _ in 0..DEPTH {
                    term = TermPattern::Triple(Child::new(TriplePattern {
                        subject: TermPattern::NamedNode(iri(0)),
                        predicate: NamedNodePattern::NamedNode(iri(1)),
                        object: term,
                    }));
                }
                let mut pattern_vars = DetHashSet::default();
                pattern_all_vars(&shape, &mut pattern_vars);
                let mut expr_vars_found = DetHashSet::default();
                expr_vars(&expr, &mut expr_vars_found);
                let mut term_vars = DetHashSet::default();
                term.collect_variables(&mut term_vars);
                (
                    sorted(pattern_vars.iter()),
                    sorted(expr_vars_found.iter()),
                    sorted(term_vars.iter()),
                )
            })
            .expect("spawn");
        assert_eq!(pattern_vars, vec!["deep"]);
        assert_eq!(expr_vars_found, vec!["negated"]);
        assert_eq!(term_vars, vec!["quoted"]);
    }

    /// The work-list build produces exactly the ground term the recursion produces,
    /// and no ground term in exactly the same cases.
    #[test]
    fn ground_terms_agree_with_the_recursive_reference() {
        let mut with_ground = 0;
        let mut without = 0;
        for seed in 0..400_u64 {
            let mut choices = Choices::new(seed);
            let value = term_value(&mut choices);
            let ours = ground_term_from_term_value(&value);
            let expected = reference_ground_term(&value);
            assert_eq!(ours, expected, "seed {seed}: {value:?}");
            match ours {
                Some(_) => with_ground += 1,
                None => without += 1,
            }
        }
        assert!(
            with_ground > 200 && without > 20,
            "the generator produces values with and without a ground form \
             ({with_ground} with, {without} without)"
        );
    }

    /// A quoted triple a hundred thousand levels deep is converted on a 128 KiB stack.
    #[test]
    fn a_hundred_thousand_level_quoted_triple_is_converted_on_a_128_kib_thread() {
        let depth = purrdf_stack::on_stack(SMALL_STACK, || {
            let mut value = TermValue::iri(format!("{EX}bottom"));
            for _ in 0..DEPTH {
                value = TermValue::Triple {
                    s: TermBox::new(TermValue::iri(format!("{EX}s"))),
                    p: TermBox::new(TermValue::iri(format!("{EX}p"))),
                    o: TermBox::new(value),
                };
            }
            let ground = ground_term_from_term_value(&value).expect("every predicate is an IRI");
            let mut depth = 0;
            let mut at = &ground;
            while let GroundTerm::Triple(triple) = at {
                depth += 1;
                at = &triple.object;
            }
            assert_eq!(
                *at,
                GroundTerm::NamedNode(NamedNode::new_unchecked(format!("{EX}bottom")))
            );
            depth
        })
        .expect("spawn");
        assert_eq!(depth, DEPTH);
    }

    /// Every `EXISTS` body under `expr`, in the order the shallow visitor meets them.
    fn exists_bodies(expr: &Expression) -> Vec<&GraphPattern> {
        use crate::governor::soundness::{ExpressionPart, visit_expression_parts};
        let mut bodies = Vec::new();
        let mut pending = vec![expr];
        while let Some(expr) = pending.pop() {
            if let Expression::Exists(body) = expr {
                bodies.push(&**body);
                continue;
            }
            let first = pending.len();
            visit_expression_parts(expr, &mut |part| {
                match part {
                    ExpressionPart::Sub(sub) => pending.push(sub),
                    ExpressionPart::Exists(body) => bodies.push(body),
                    ExpressionPart::Call(_) => {}
                }
                false
            });
            pending[first..].reverse();
        }
        bodies
    }

    fn site_for(body: &GraphPattern) -> SharedWorkspace<crate::deferred_exists::ExistsSite> {
        let workspace = crate::WorkspaceCapability::resident();
        let vars =
            super::pattern_all_vars_admitted(body, &workspace).expect("resident variable owner");
        SharedWorkspace::new_admitted(
            crate::deferred_exists::ExistsSite {
                prepared: SharedWorkspace::new_admitted(
                    crate::eval::PreparedExists::build(body),
                    &workspace,
                )
                .expect("resident prepared site"),
                vars,
                parallel_unsafe: false,
                service_uses: crate::AdmittedVec::new(&workspace),
                plan_map: SharedWorkspace::new_admitted(
                    super::SubstitutionSourceMap::default(),
                    &workspace,
                )
                .expect("resident source-map control"),
            },
            &workspace,
        )
        .expect("resident site control")
    }

    fn site_ids(sites: &[SharedWorkspace<crate::deferred_exists::ExistsSite>]) -> Vec<usize> {
        sites
            .iter()
            .map(|site| std::ptr::from_ref(site.as_ref()) as usize)
            .collect()
    }

    /// The deferral walk pushes the same sites in the same order, and reports the same
    /// direct variables, as the recursion — deferring nothing, and deferring every other
    /// body of the expression.
    #[test]
    fn the_deferral_walk_agrees_with_its_recursive_reference() {
        let mut deferred_bodies = 0;
        for seed in 0..400_u64 {
            let mut choices = Choices::new(seed);
            let expr = expression(&mut choices);

            let eager = Deferral::eager();
            let mut ours = FreeVars::new(&crate::WorkspaceCapability::resident());
            {
                let mut frame =
                    crate::workspace::LexicalFrame::new(&crate::WorkspaceCapability::resident());
                eager
                    .expr_vars(
                        &expr,
                        &mut ours,
                        &mut purrdf_lex::allocation::Memory::new(&mut frame),
                    )
                    .expect("resident native deferral reader");
            };
            let mut expected = ReferenceFreeVars::default();
            eager.reference_expr_vars(&expr, &mut expected);
            assert!(ours.sites.is_empty() && expected.sites.is_empty());
            assert_eq!(
                sorted(ours.direct.iter().map(|(variable, ())| variable)),
                sorted(expected.direct.iter()),
                "seed {seed}: {expr:?}"
            );

            let mut sites = crate::deferred_exists::NestedSites::default();
            for body in exists_bodies(&expr).into_iter().step_by(2) {
                sites.insert(std::ptr::from_ref(body) as usize, site_for(body));
            }
            let deferring = Deferral::new(None, &sites);
            let mut ours = FreeVars::new(&crate::WorkspaceCapability::resident());
            {
                let mut frame =
                    crate::workspace::LexicalFrame::new(&crate::WorkspaceCapability::resident());
                deferring
                    .expr_vars(
                        &expr,
                        &mut ours,
                        &mut purrdf_lex::allocation::Memory::new(&mut frame),
                    )
                    .expect("resident native deferral reader");
            };
            let mut expected = ReferenceFreeVars::default();
            deferring.reference_expr_vars(&expr, &mut expected);
            assert_eq!(
                site_ids(&ours.sites),
                site_ids(&expected.sites),
                "seed {seed}: {expr:?}"
            );
            assert_eq!(
                sorted(ours.direct.iter().map(|(variable, ())| variable)),
                sorted(expected.direct.iter()),
                "seed {seed}: {expr:?}"
            );
            deferred_bodies += ours.sites.len();
        }
        assert!(
            deferred_bodies > 40,
            "the generator produces expressions with deferred bodies ({deferred_bodies})"
        );
    }

    /// A deferred body at the bottom of a hundred thousand negations, and the variables
    /// of an undeferred one there, are reported on a 128 KiB stack.
    #[test]
    fn a_hundred_thousand_level_expression_is_read_by_the_deferral_walk_on_a_128_kib_thread() {
        let (deferred, direct) = purrdf_stack::on_stack(SMALL_STACK, || {
            let mut choices = Choices::new(7);
            let body = GraphPattern::Bgp {
                patterns: vec![a_triple(&mut choices)],
            };
            let mut vars = DetHashSet::default();
            pattern_all_vars(&body, &mut vars);
            let mut expr = Expression::Exists(Child::new(body));
            for _ in 0..DEPTH {
                expr = Expression::Not(Child::new(expr));
            }
            let mut sites = crate::deferred_exists::NestedSites::default();
            let bodies = exists_bodies(&expr);
            assert_eq!(bodies.len(), 1);
            sites.insert(std::ptr::from_ref(bodies[0]) as usize, site_for(bodies[0]));

            let deferring = Deferral::new(None, &sites);
            let mut deferred = FreeVars::new(&crate::WorkspaceCapability::resident());
            {
                let mut frame =
                    crate::workspace::LexicalFrame::new(&crate::WorkspaceCapability::resident());
                deferring
                    .expr_vars(
                        &expr,
                        &mut deferred,
                        &mut purrdf_lex::allocation::Memory::new(&mut frame),
                    )
                    .expect("resident native deferral reader");
            };
            let eager = Deferral::eager();
            let mut direct = FreeVars::new(&crate::WorkspaceCapability::resident());
            {
                let mut frame =
                    crate::workspace::LexicalFrame::new(&crate::WorkspaceCapability::resident());
                eager
                    .expr_vars(
                        &expr,
                        &mut direct,
                        &mut purrdf_lex::allocation::Memory::new(&mut frame),
                    )
                    .expect("resident native deferral reader");
            };
            (
                (
                    deferred.sites.len(),
                    sorted(deferred.direct.iter().map(|(variable, ())| variable)),
                ),
                (
                    direct.sites.len(),
                    sorted(direct.direct.iter().map(|(variable, ())| variable)),
                    sorted(vars.iter()),
                ),
            )
        })
        .expect("spawn");
        assert_eq!(deferred, (1, Vec::new()));
        assert_eq!(direct.0, 0);
        assert_eq!(direct.1, direct.2);
    }
}

#[cfg(test)]
mod rdf_equal_tests {
    //! `=` over nested triple terms against its recursive reference, and at a hundred
    //! thousand levels on a 128 KiB thread.

    use purrdf_core::{TermBox, TermValue};

    use super::{is_literal, rdf_equal, sparql_value_eq, xsd_of};

    const DEPTH: usize = 100_000;
    const SMALL_STACK: usize = 128 * 1024;

    /// The reference: `=` as a recursion over the two terms' components, every component
    /// pair compared, `false` outranking an error and an error outranking `true`.
    fn reference_rdf_equal(a: &TermValue, b: &TermValue) -> Option<bool> {
        if crate::cdt_fn::is_composite_typed(a) || crate::cdt_fn::is_composite_typed(b) {
            return crate::cdt_fn::compare(crate::cdt_fn::CdtRelation::Equal, a, b);
        }
        if let (
            TermValue::Triple {
                s: s1,
                p: p1,
                o: o1,
            },
            TermValue::Triple {
                s: s2,
                p: p2,
                o: o2,
            },
        ) = (a, b)
        {
            let rs = reference_rdf_equal(s1, s2);
            let rp = reference_rdf_equal(p1, p2);
            let ro = reference_rdf_equal(o1, o2);
            return if rs == Some(false) || rp == Some(false) || ro == Some(false) {
                Some(false)
            } else if rs.is_none() || rp.is_none() || ro.is_none() {
                None
            } else {
                Some(true)
            };
        }
        match (xsd_of(a), xsd_of(b)) {
            (Some(ax), Some(bx)) => sparql_value_eq(&ax, &bx),
            _ => {
                if a == b {
                    Some(true)
                } else if is_literal(a) && is_literal(b) {
                    None
                } else {
                    Some(false)
                }
            }
        }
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
                budget: 12,
            }
        }

        fn choose(&mut self, n: usize) -> usize {
            self.state.below_usize(n)
        }

        fn spend(&mut self) -> bool {
            if self.budget == 0 {
                return false;
            }
            self.budget -= 1;
            true
        }
    }

    fn typed(lexical: &str, datatype: &str) -> TermValue {
        TermValue::Literal {
            lexical_form: lexical.to_owned(),
            datatype: format!("http://www.w3.org/2001/XMLSchema#{datatype}"),
            language: None,
            direction: None,
        }
    }

    /// A leaf from a small alphabet holding equal values with different lexical forms
    /// (`1` and `1.0`), literals no value space compares (`"a"^^ex:dt` and
    /// `"b"^^ex:dt`, whose `=` is an error), a composite literal, and IRIs.
    fn leaf(choices: &mut Choices) -> TermValue {
        match choices.choose(9) {
            0 => TermValue::iri("http://example.org/a"),
            1 => TermValue::iri("http://example.org/b"),
            2 => typed("1", "integer"),
            3 => typed("1.0", "decimal"),
            4 => typed("2", "integer"),
            5 | 6 => TermValue::Literal {
                lexical_form: if choices.choose(2) == 0 { "a" } else { "b" }.to_owned(),
                datatype: "http://example.org/dt".to_owned(),
                language: None,
                direction: None,
            },
            7 => TermValue::Literal {
                lexical_form: "[1, 2]".to_owned(),
                datatype: "http://w3id.org/awslabs/neptune/SPARQL-CDTs/List".to_owned(),
                language: None,
                direction: None,
            },
            _ => TermValue::Blank {
                label: "b".to_owned(),
                scope: purrdf_core::BlankScope::DEFAULT,
            },
        }
    }

    fn term(choices: &mut Choices) -> TermValue {
        if !choices.spend() || choices.choose(3) == 0 {
            return leaf(choices);
        }
        TermValue::Triple {
            s: TermBox::new(term(choices)),
            p: TermBox::new(term(choices)),
            o: TermBox::new(term(choices)),
        }
    }

    /// Put `replacement` where `term`'s leftmost leaf — down its subjects — stands.
    fn replace_leftmost_leaf(term: &mut TermValue, replacement: TermValue) {
        let mut cursor = term;
        loop {
            match cursor {
                TermValue::Triple { s, .. } => cursor = &mut **s,
                leaf => {
                    *leaf = replacement;
                    return;
                }
            }
        }
    }

    /// A pair whose second term is the first itself, the first with its leftmost leaf
    /// changed, or an independent term — so equal pairs, unequal pairs and erroring
    /// pairs all arise.
    fn pair(seed: u64) -> (TermValue, TermValue) {
        let mut choices = Choices::new(seed);
        let a = term(&mut choices);
        let b = match choices.choose(3) {
            0 => a.clone(),
            1 => {
                let mut changed = a.clone();
                let replacement = leaf(&mut choices);
                replace_leftmost_leaf(&mut changed, replacement);
                changed
            }
            _ => term(&mut Choices::new(seed.wrapping_mul(7919))),
        };
        (a, b)
    }

    fn chain(levels: usize, innermost: &str) -> TermValue {
        let mut term = TermValue::iri(innermost);
        for _ in 0..levels {
            term = TermValue::Triple {
                s: TermBox::new(TermValue::iri("http://example.org/s")),
                p: TermBox::new(TermValue::iri("http://example.org/p")),
                o: TermBox::new(term),
            };
        }
        term
    }

    /// The work-list `=` answers exactly what the recursive reference answers for every
    /// generated pair, and the pairs cover all three answers.
    #[test]
    fn rdf_equal_agrees_with_its_recursive_reference_on_generated_pairs() {
        let mut equal = 0;
        let mut unequal = 0;
        let mut errored = 0;
        let mut nested = 0;
        for seed in 0..600_u64 {
            let (a, b) = pair(seed);
            let answer = rdf_equal(&a, &b);
            assert_eq!(
                answer,
                reference_rdf_equal(&a, &b),
                "seed {seed}: {a:?} = {b:?}"
            );
            assert_eq!(
                rdf_equal(&a, &a),
                reference_rdf_equal(&a, &a),
                "seed {seed}: {a:?}"
            );
            nested += usize::from(
                matches!(a, TermValue::Triple { .. }) && matches!(b, TermValue::Triple { .. }),
            );
            match answer {
                Some(true) => equal += 1,
                Some(false) => unequal += 1,
                None => errored += 1,
            }
        }
        assert!(
            equal > 0 && unequal > 0 && errored > 0,
            "{equal} {unequal} {errored}"
        );
        assert!(nested > 0, "some pair is two triple terms");
    }

    /// Two triple terms a hundred thousand levels deep compare equal, and two differing
    /// only in the innermost object compare unequal, on a 128 KiB thread.
    #[test]
    fn a_hundred_thousand_level_pair_compares_on_a_128_kib_thread() {
        purrdf_stack::on_stack(SMALL_STACK, || {
            let a = chain(DEPTH, "http://example.org/o");
            let same = chain(DEPTH, "http://example.org/o");
            let other = chain(DEPTH, "http://example.org/x");
            let shorter = chain(DEPTH - 1, "http://example.org/o");
            assert_eq!(rdf_equal(&a, &same), Some(true));
            assert_eq!(rdf_equal(&a, &other), Some(false));
            assert_eq!(rdf_equal(&a, &shorter), Some(false));
            drop(shorter);
            drop(other);
            drop(same);
            drop(a);
        })
        .expect("spawn");
    }
}

fn ground_term_from_term_value_with_memory(
    value: &TermValue,
    memory: &mut CorrelatedMemory<'_>,
) -> Result<Option<purrdf_sparql_algebra::GroundTerm>, EvalError> {
    use purrdf_sparql_algebra::{GroundTerm, GroundTriple, Literal, NamedNode};
    enum Step<'a> {
        Convert(&'a TermValue),
        Assemble(&'a str),
    }
    let workspace = memory.admission_mut().workspace().clone();
    let mut pending = crate::AdmittedVec::new(&workspace);
    let mut built = crate::AdmittedVec::new(&workspace);
    let baseline = memory.admitted_bytes();
    pending.push(Step::Convert(value))?;
    while let Some(step) = pending.pop() {
        let term = match step {
            Step::Convert(TermValue::Iri(iri)) => GroundTerm::NamedNode(NamedNode::from_admitted(
                workspace.authored_text(&iri.as_str())?,
            )),
            Step::Convert(TermValue::Literal {
                lexical_form,
                datatype,
                language,
                direction,
            }) => {
                // Preserve stored-data spelling; this is not SHACL lexical validation.
                let lexical = workspace.authored_text(&lexical_form.as_str())?;
                let (datatype, language, direction) = match language {
                    Some(language) => (
                        purrdf_iri::vocab::language_datatype_iri(direction.is_some()),
                        Some(workspace.authored_text(&language.as_str())?),
                        *direction,
                    ),
                    None => (datatype.as_str(), None, None),
                };
                let datatype = NamedNode::from_admitted(workspace.authored_text(&datatype)?);
                GroundTerm::Literal(Literal::from_admitted(
                    lexical, datatype, language, direction,
                ))
            }
            Step::Convert(TermValue::Blank { label, scope }) => GroundTerm::BlankNode(
                crate::substitute::blank_admitted(label, *scope, &workspace)
                    .map_err(crate::substitute::GroundFailure::into_eval_error)?,
            ),
            Step::Convert(TermValue::Triple { s, p, o }) => {
                // Preserve the total skip law for malformed foreign quoted data.
                let TermValue::Iri(predicate) = p.as_ref() else {
                    drop(built);
                    drop(pending);
                    let released = memory
                        .admitted_bytes()
                        .checked_sub(baseline)
                        .ok_or(EvalError::WorkspaceBoundOverflow)?;
                    memory
                        .release_bytes(released)
                        .map_err(|e| correlated_storage_error(memory, e))?;
                    return Ok(None);
                };
                pending.push(Step::Assemble(predicate))?;
                pending.push(Step::Convert(o))?;
                pending.push(Step::Convert(s))?;
                continue;
            }
            Step::Assemble(predicate) => {
                let object = built.pop().expect("object is built before its parent");
                let subject = built.pop().expect("subject is built before its parent");
                let predicate = NamedNode::from_admitted(workspace.authored_text(&predicate)?);
                GroundTerm::Triple(
                    correlated_box(
                        GroundTriple {
                            subject,
                            predicate,
                            object,
                        },
                        memory,
                    )?
                    .into(),
                )
            }
        };
        built.push(term)?;
    }
    Ok(built.pop())
}

fn substitute_expression_list<const PRESERVE: bool>(
    source: &[Expression],
    row: &SubstitutionRow,
    map: &mut Option<&mut SubstitutionTracking<'_>>,
    defer: &mut Deferral<'_>,
    memory: &mut CorrelatedMemory<'_>,
) -> Result<Vec<Expression>, EvalError> {
    let mut copied = Vec::new();
    memory
        .reserve(&mut copied, source.len())
        .map_err(|e| correlated_storage_error(memory, e))?;
    for expression in source {
        copied.push(substitute_expr::<PRESERVE>(
            expression, row, map, defer, memory,
        )?);
    }
    Ok(copied)
}
fn substitute_order_list<const PRESERVE: bool>(
    source: &[purrdf_sparql_algebra::OrderExpression],
    row: &SubstitutionRow,
    map: &mut Option<&mut SubstitutionTracking<'_>>,
    defer: &mut Deferral<'_>,
    memory: &mut CorrelatedMemory<'_>,
) -> Result<Vec<purrdf_sparql_algebra::OrderExpression>, EvalError> {
    let mut copied = Vec::new();
    memory
        .reserve(&mut copied, source.len())
        .map_err(|e| correlated_storage_error(memory, e))?;
    for order in source {
        copied.push(crate::modifier::rebuild_order(
            order,
            substitute_expr::<PRESERVE>(order.expression(), row, map, defer, memory)?,
        ));
    }
    Ok(copied)
}
fn substitute_aggregates<const PRESERVE: bool>(
    source: &[(Variable, purrdf_sparql_algebra::AggregateExpression)],
    row: &SubstitutionRow,
    map: &mut Option<&mut SubstitutionTracking<'_>>,
    defer: &mut Deferral<'_>,
    memory: &mut CorrelatedMemory<'_>,
) -> Result<Vec<(Variable, purrdf_sparql_algebra::AggregateExpression)>, EvalError> {
    let mut copied = Vec::new();
    memory
        .reserve(&mut copied, source.len())
        .map_err(|e| correlated_storage_error(memory, e))?;
    for (variable, aggregate) in source {
        let args =
            substitute_expression_list::<PRESERVE>(aggregate.args(), row, map, defer, memory)?;
        let order =
            substitute_order_list::<PRESERVE>(aggregate.order_by(), row, map, defer, memory)?;
        // The sole native scalar-values clone preserves key order, spelling and
        // literal identity; checked original arity/count cannot change here.
        let aggregate = aggregate
            .rebuild_with_memory(args, order, memory)
            .map_err(|e| correlated_storage_error(memory, e))?;
        copied.push((variable.clone(), aggregate));
    }
    Ok(copied)
}

fn join_selected_values(
    node: Box<GraphPattern>,
    term_row: &[(Variable, purrdf_sparql_algebra::GroundTerm)],
    selected: impl Fn(&Variable) -> bool,
    source: &GraphPattern,
    map: &mut Option<&mut SubstitutionTracking<'_>>,
    memory: &mut CorrelatedMemory<'_>,
) -> Result<Box<GraphPattern>, EvalError> {
    let count = term_row.iter().filter(|(v, _)| selected(v)).count();
    if count == 0 {
        return Ok(node);
    }
    let mut variables = Vec::new();
    let mut values = Vec::new();
    memory
        .reserve(&mut variables, count)
        .map_err(|e| correlated_storage_error(memory, e))?;
    memory
        .reserve(&mut values, count)
        .map_err(|e| correlated_storage_error(memory, e))?;
    for (variable, value) in term_row.iter().filter(|(v, _)| selected(v)) {
        variables.push(variable.clone());
        values.push(Some(
            value
                .clone_with_memory(memory)
                .map_err(|e| correlated_storage_error(memory, e))?,
        ));
    }
    let mut bindings = Vec::new();
    memory
        .push(&mut bindings, values)
        .map_err(|e| correlated_storage_error(memory, e))?;
    demote_to_scaffolding(map, std::ptr::from_ref(node.as_ref()) as usize);
    let values = boxed_and_mapped_scaffolding(
        GraphPattern::Values {
            variables,
            bindings,
        },
        source,
        map,
        memory,
    )?;
    boxed_and_mapped(
        GraphPattern::Join {
            left: node.into(),
            right: values.into(),
        },
        source,
        map,
        memory,
    )
}

/// An immutable query and the original native grants that admitted its tree.
/// Runtime prebindings and function invocations share this ownership boundary.
pub(crate) struct AdmittedQuery {
    pub(crate) query: purrdf_sparql_algebra::Query,
    pub(crate) _frame: crate::workspace::LexicalFrame,
}

/// An immutable copied pattern, or the pattern of an admitted function query.
#[derive(Clone)]
pub(crate) enum PreparedPattern {
    Pattern(crate::workspace::NativeSharedWorkspace<CorrelatedPattern>),
    /// Copied, order-insensitive EXISTS body whose BGPs may use inserted rows.
    BoundFilterWitness(crate::workspace::NativeSharedWorkspace<CorrelatedPattern>),
    Query(crate::workspace::NativeSharedWorkspace<AdmittedQuery>),
}
impl std::ops::Deref for PreparedPattern {
    type Target = GraphPattern;
    fn deref(&self) -> &GraphPattern {
        match self {
            Self::Pattern(pattern) | Self::BoundFilterWitness(pattern) => pattern,
            Self::Query(query) => crate::eval::query_pattern(&query.query),
        }
    }
}
impl AsRef<GraphPattern> for PreparedPattern {
    fn as_ref(&self) -> &GraphPattern {
        self
    }
}
impl PreparedPattern {
    pub(crate) fn new(
        pattern: CorrelatedPattern,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        crate::workspace::NativeSharedWorkspace::new_admitted(pattern, workspace).map(Self::Pattern)
    }

    pub(crate) fn with_filter_witness(self, enabled: bool) -> Self {
        match self {
            Self::Pattern(pattern) if enabled => Self::BoundFilterWitness(pattern),
            other => other,
        }
    }

    pub(crate) fn into_cursor(self) -> PreparedPatternCursor {
        match self {
            Self::Pattern(pattern) | Self::BoundFilterWitness(pattern) => {
                PreparedPatternCursor::Pattern(pattern.into_projected(|pattern| pattern.as_ref()))
            }
            Self::Query(query) => PreparedPatternCursor::Query(
                query.into_projected(|query| crate::eval::query_pattern(&query.query)),
            ),
        }
    }
}

/// A selected node retains the one immutable tree and its native grants.
#[derive(Clone)]
pub(crate) enum PreparedPatternCursor {
    Pattern(crate::workspace::ProjectedNative<CorrelatedPattern, GraphPattern>),
    Query(crate::workspace::ProjectedNative<AdmittedQuery, GraphPattern>),
}

pub(crate) fn immediate_pattern_child<'p>(
    parent: &'p GraphPattern,
    child: &GraphPattern,
) -> Option<&'p GraphPattern> {
    let mut selected = None;
    purrdf_sparql_algebra::NodeRef::Pattern(parent).for_each_child(|next| {
        if let purrdf_sparql_algebra::NodeRef::Pattern(next) = next
            && std::ptr::eq(next, child)
        {
            selected = Some(next);
        }
    });
    selected
}

impl PreparedPatternCursor {
    pub(crate) fn owner(&self) -> PreparedPattern {
        match self {
            Self::Pattern(pattern) => PreparedPattern::Pattern(pattern.owner()),
            Self::Query(query) => PreparedPattern::Query(query.owner()),
        }
    }

    pub(crate) fn pattern(&self) -> &GraphPattern {
        match self {
            Self::Pattern(pattern) => pattern,
            Self::Query(query) => query,
        }
    }

    pub(crate) fn child(&self, child: &GraphPattern) -> Result<Self, EvalError> {
        let selected = match self {
            Self::Pattern(pattern) => pattern
                .try_project(|parent| immediate_pattern_child(parent, child))
                .map(Self::Pattern),
            Self::Query(query) => query
                .try_project(|parent| immediate_pattern_child(parent, child))
                .map(Self::Query),
        };
        selected
            .ok_or_else(|| EvalError::internal("a copied node's child is absent from its owner"))
    }
}

/// The original map stack, with immutable linked controls. Forks share the
/// prefix without allocating a copied metadata array or changing lookup order.
#[derive(Clone, Default)]
pub(crate) struct CorrelatedMaps(Option<crate::workspace::SharedWorkspace<CorrelatedMapLayer>>);
struct CorrelatedMapLayer {
    map: crate::workspace::SharedWorkspace<SubstitutionSourceMap>,
    parent: CorrelatedMaps,
}
impl CorrelatedMaps {
    pub(crate) fn push(
        &mut self,
        map: crate::workspace::SharedWorkspace<SubstitutionSourceMap>,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<(), EvalError> {
        let next = crate::workspace::SharedWorkspace::new_admitted(
            CorrelatedMapLayer {
                map,
                parent: self.clone(),
            },
            workspace,
        )?;
        self.0 = Some(next);
        Ok(())
    }
    pub(crate) fn pop(
        &mut self,
    ) -> Option<crate::workspace::SharedWorkspace<SubstitutionSourceMap>> {
        let layer = self.0.take()?;
        self.0.clone_from(&layer.parent.0);
        Some(layer.map.clone())
    }
    pub(crate) fn last(&self) -> Option<&crate::workspace::SharedWorkspace<SubstitutionSourceMap>> {
        self.0.as_ref().map(|layer| &layer.map)
    }
    pub(crate) fn iter(
        &self,
    ) -> impl Iterator<Item = &crate::workspace::SharedWorkspace<SubstitutionSourceMap>> {
        std::iter::successors(self.0.as_deref(), |layer| layer.parent.0.as_deref())
            .map(|layer| &layer.map)
    }
}

impl crate::eval::PreparedExists {
    pub(crate) fn build_admitted(
        pattern: &GraphPattern,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        Self::build_with_evidence_admitted(pattern, false, workspace)
    }

    /// Emptiness rewrites do not prove preservation of evidence. An evidence
    /// query retains the original body through the same admitted preparation
    /// and evaluation homes, including nested deferred sites.
    pub(crate) fn build_with_evidence_admitted(
        pattern: &GraphPattern,
        preserve_evidence: bool,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        #[cfg(test)]
        crate::eval::PREPARED_EXISTS_BUILD_COUNT.with(|count| count.set(count.get() + 1));
        let original = if preserve_evidence {
            CorrelatedPattern::copy(pattern, workspace)?
        } else {
            let mut frame = crate::workspace::LexicalFrame::new(workspace);
            let body = {
                let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
                match crate::enf::normalize_with_memory(pattern, &mut memory)? {
                    crate::enf::Enf::FoldedEmpty => return Ok(Self::FoldedFalse),
                    crate::enf::Enf::Pattern(pattern) => correlated_box(pattern, &mut memory)?,
                }
            };
            CorrelatedPattern { body, frame }
        };
        let normalized = PreparedPattern::new(original, workspace)?;
        let source_map = |copy: &GraphPattern| {
            if preserve_evidence {
                let mut map = SubstitutionSourceMap::default();
                crate::enf::map_clone_admitted(pattern, copy, &mut map, workspace)?;
                Ok(map)
            } else {
                crate::enf::ledger_source_map_admitted(pattern, copy, workspace)
            }
        };
        let mut ledger_source = source_map(&normalized)?;
        #[cfg(test)]
        crate::op_count::count_copied(purrdf_sparql_algebra::NodeRef::Pattern(normalized.as_ref()));
        let witness_inner = CorrelatedPattern::copy(&normalized, workspace)?;
        let witness_map = source_map(&witness_inner)?;
        let root_source = ledger_source
            .get(&(std::ptr::from_ref(normalized.as_ref()) as usize))
            .map(|entry| entry.source);
        for (&address, &entry) in witness_map.iter() {
            ledger_source.insert_admitted(address, entry, workspace)?;
        }
        let witness_wrapped = PreparedPattern::new(witness_inner.first()?, workspace)?;
        if let Some(source) = root_source {
            ledger_source.insert_admitted(
                std::ptr::from_ref(witness_wrapped.as_ref()) as usize,
                SubstitutionSource {
                    source,
                    counts_rows: false,
                },
                workspace,
            )?;
        }
        let mut analysis = crate::governor::soundness::NodeAnalysisTable::default();
        let root = crate::governor::soundness::analyze_pattern_admitted(
            &normalized,
            &mut analysis,
            workspace,
        )?;
        Ok(Self::Pattern {
            normalized,
            witness_wrapped,
            free_vars: root.free_vars,
            stateful: root.has_stateful_builtin,
            analysis: crate::workspace::SharedWorkspace::new_admitted(analysis, workspace)?,
            ledger_source: crate::workspace::SharedWorkspace::new_admitted(
                ledger_source,
                workspace,
            )?,
            witness_sites: std::sync::OnceLock::new(),
            normalized_sites: std::sync::OnceLock::new(),
            facts: SiteFacts::default(),
        })
    }
}

crate::vm::row_continuation!(FilterSequence, schema);

crate::vm::row_continuation!(ExtendSequence, schema);
