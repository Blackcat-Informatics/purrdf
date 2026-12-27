// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The property-function **dispatch**: evaluating a
//! [`GraphPattern::PropertyFunction`] node against the injected registry.
//!
//! A call is a row source driven **per input row**. The rows it is driven over come
//! from the enclosing `Lateral` — the shape the parser builds for a triples block
//! containing a call — and the call's arguments are read DIRECTLY from that row:
//!
//! ```text
//! ?doc ex:contains ("needle" ?score)
//! ```
//!
//! with `?doc` bound by a sibling data pattern is one invocation per document, each
//! with the document and the needle BOUND and only `?score` free.
//!
//! # Why the arguments are read from the row rather than from a substituted node
//!
//! The generic `Lateral` path substitutes the outer row into its right operand and
//! evaluates the rewritten pattern. For an ordinary pattern the row's values are joined
//! BESIDE a leaf ([`crate::expr::substitute_pattern`]'s Values Insertion) and the
//! lateral join's compatibility test reconciles the rest — merely a late filter. For
//! a relation that would be a **wrong access pattern**: a value joined beside the call
//! leaves its position free, the invocation's [`BindingPattern`] loses a bound bit,
//! and a relation that declares only `bf` would be refused an invocation the engine
//! can perfectly well make — or, worse, an unbounded generator would be opened
//! wide-open and filtered afterwards. So the call reads the row itself and every
//! binding, whatever its term kind, becomes a bound argument. Wherever a call is
//! reached by substitution instead — inside an `EXISTS` body, an `OPTIONAL`, a
//! `UNION`, a sub-`SELECT` — the value is put INTO it
//! (`crate::substitute::bind_call_arguments`): an IRI or a literal written as a
//! constant, a blank node or a quoted triple driven by a one-row `VALUES` that makes
//! the call a `Lateral`'s direct right operand, read through this same door.
//!
//! # What the engine guarantees about what a relation returns
//!
//! A relation is arbitrary host Rust, so nothing it emits is trusted:
//!
//! * **Row width** is checked against the declared arity before a row is used.
//! * **Bound positions are equality-filtered.** A relation may echo the input value
//!   (the usual thing) or emit any candidate it likes; a row disagreeing at a bound
//!   position is dropped. This is what makes `PropertyFunction::admits`'s subsumption
//!   rule sound — a relation serving `bf` answers a `bb` invocation by generating and
//!   letting this filter cut.
//! * **Repeated variables** — within one side or across both — are enforced by the
//!   same mechanism: the first occurrence binds, later occurrences compare. A row
//!   violating consistency is FILTERED, not an error: it is an ordinary non-match,
//!   exactly as `?s ex:p ?s` is for a triple pattern.
//! * **Blank-node arguments** are non-distinguished variables: they bind, they enforce
//!   consistency across their occurrences within the call, and they are projected away
//!   before the node's rows leave — the same treatment `crate::bgp` gives a blank in a
//!   triple pattern, using the same synthetic-slot machinery.
//!
//! # Where a call's row ceiling comes from
//!
//! A call stops producing once the node whose output its rows are can use no more of
//! them — the answer-cap / `LIMIT` pushdown's verdict. Which node that is depends on the
//! shape, and the two are genuinely different nodes:
//!
//! * A call written with nothing before it in its group is a plan node evaluated at its
//!   own address, and the ceiling recorded there is its own.
//! * A call written after a data pattern is the right operand of a `Lateral`, and
//!   [`crate::binop::begin_lateral`] FUSES the pair: the rows produced below are already
//!   joined with the left row, so they are the `Lateral`'s output rows and the ceiling
//!   that bounds them is the `Lateral`'s. That node's certificate is what licensed it;
//!   nothing new is licensed by the fusion, and the call node itself carries no ceiling
//!   (see [`crate::governor::soundness::child_row_ceiling`]).
//!
//! The ceiling is consumed twice over: this dispatch stops accumulating at it, and — for
//! a call whose positions leave the engine nothing to filter — it is passed on to the
//! relation as the licence to stop generating. The intermediate-cell ceiling is a
//! separate, live governor and is applied to the same bag through the shared
//! [`crate::row_ingest::GovernedRowIngest`], exactly as `crate::bgp` applies both to a
//! join order's last stage.
//!
//! # Emission order is preserved verbatim
//!
//! Rows leave in the order the relation emitted them, per input row in input-row
//! order. Nothing is sorted, and nothing is de-duplicated: a relation's declared
//! emission order is part of its contract precisely so the query's answer is
//! reproducible, and re-ordering it here would throw that away.

use purrdf_sparql_algebra::Child;
use std::sync::Arc;

use purrdf_core::binding_pattern::BindingPattern;
use purrdf_core::{DatasetView, TermValue, TrippedGovernor};
use purrdf_sparql_algebra::{
    AggregateFunction, Expression, Function, GraphPattern, NamedNode, NamedNodePattern,
    PropertyFunctionCall, Query, QueryDataset, TermPattern, TriplePattern, Variable,
};

#[cfg(test)]
use crate::DetHashMap;
use crate::error::EvalError;
use crate::eval::EvalCtx;
use crate::governor::ChargePoint;
use crate::governor::lift::{Evaluated, Truncation};
use crate::property_fn::{
    PfArgs, PfArity, PfAttestation, PropertyFunction, ServiceLevel, next_with_workspace_contained,
    open_with_workspace_contained,
};
use crate::row_ingest::{GovernedRowIngest, IngestVerdict};
use crate::solution::{SolutionSeq, VarSchema};
use crate::witness::RelationWitness;

/// Evaluate a property-function node that is NOT the right operand of a `Lateral` —
/// a call with nothing written before it in its group.
///
/// The input bag is then the identity table `Z` (one row binding nothing), which is
/// exactly what makes this the same code path as the lateral one with an empty left
/// side rather than a second implementation of it.
///
/// # Errors
///
/// Propagates every failure [`eval_call_over`] raises.
// Out of line by design: see the thin-dispatcher invariant on `eval::eval_node`.
#[inline(never)]
pub(crate) fn eval_property_function<D: DatasetView + Sync>(
    call: &PropertyFunctionCall,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    let unit = SolutionSeq::unit_admitted(&ctx.growth)?;
    // This node IS the plan node being evaluated, so the ceiling that bounds its output
    // is its own.
    let ceiling = ctx.row_ceiling();
    finish(eval_call_over(call, &unit, ceiling, ctx)?)
}

/// Evaluate `Lateral(left, PropertyFunction(call))` given `left`'s already-evaluated
/// rows: one invocation per left row, output rows in left-row order.
///
/// `ceiling` is the row ceiling of the **`Lateral`**, not of the call node: the rows
/// produced here are already joined with `left`, so they are the fused operator's — that
/// is, the `Lateral`'s — output rows. [`crate::binop::begin_lateral`] reads it there and
/// hands it over; see [`crate::governor::soundness::child_row_ceiling`] for why the
/// licence lives at that node and is not pushed across the edge.
///
/// # Errors
///
/// Propagates every failure [`eval_call_over`] raises.
pub(crate) fn eval_lateral_property_function<D: DatasetView + Sync>(
    call: &PropertyFunctionCall,
    left: &SolutionSeq<D::Id>,
    ceiling: Option<usize>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Evaluated<D::Id>, EvalError> {
    finish(eval_call_over(call, left, ceiling, ctx)?)
}

/// Wrap a driven call's bag in the governed outcome channel: a complete bag, or the
/// truncation this node ORIGINATES (its rows are a positional prefix of what the whole
/// invocation sequence would have produced, because both loops — input rows and emitted
/// rows — run in order and stop at the first refusal).
fn finish<I: purrdf_core::ViewTermId>(
    (seq, tripped): (SolutionSeq<I>, Option<TrippedGovernor>),
) -> Result<Evaluated<I>, EvalError> {
    Ok(match tripped {
        None => Evaluated::Complete(seq),
        Some(tripped) => Evaluated::Truncated(Truncation::origin(seq, tripped)),
    })
}

// ---------------------------------------------------------------------------
// The per-node plan
// ---------------------------------------------------------------------------

/// One argument position's compiled form.
#[derive(Debug, PartialEq)]
enum Arg {
    /// A constant written at the call site: the same value on every row.
    Constant(TermValue),
    /// A variable or blank node, as an index into the call's slot space (see
    /// [`CallPlan`]).
    Slot(usize),
    /// A quoted triple carrying at least one variable/blank: matched structurally,
    /// exactly as a `Bgp` matches a quoted-triple position that binds.
    Triple([purrdf_lex::walk::Nested<Self>; 3]),
}

// Vacant child edges carry ancestor links; destruction never allocates.
impl purrdf_lex::walk::Dismantle for Arg {
    fn dismantle(node: Box<Self>) {
        purrdf_lex::walk::dismantle_tree(node);
    }
}
impl purrdf_lex::walk::DismantleTree for Arg {
    fn next_child(&mut self) -> Option<&mut purrdf_lex::walk::Nested<Self>> {
        match self {
            Self::Triple(parts) => parts.iter_mut().find(|part| !part.is_taken()),
            _ => None,
        }
    }
    fn last_child(&mut self) -> Option<&mut purrdf_lex::walk::Nested<Self>> {
        match self {
            Self::Triple(parts) => parts.iter_mut().rev().find(|part| part.is_taken()),
            _ => None,
        }
    }
}

/// The per-node compilation of a call: what each flattened position is, which slots
/// its variables occupy, and which output column each slot lands in.
///
/// Computed once per node evaluation rather than per input row: none of it depends on
/// the data.
#[derive(Debug)]
struct CallPlan {
    /// Original authored IRI, including its intrinsic lexical owner.
    iri: purrdf_lex::allocation::SharedText,
    /// The flattened argument positions, subject side then object side.
    args: Vec<Arg>,
    /// The declared subject-side width, so [`PfArgs`] can be split at it.
    subject_len: usize,
    /// Slot → output column, or `None` for a blank-node slot (projected away).
    slot_cols: Vec<Option<usize>>,
    /// The output schema: the input schema's columns, then the call's variables in
    /// first-seen flattened order. Blank-node slots are NOT columns.
    schema: crate::solution::SharedSchema,
    /// The output columns a successful row must fill — the call's variable slots'
    /// columns, in slot order.
    bound_cols: Vec<(usize, usize)>,
    /// Slot → the input schema column it reads its seed value from, when the input
    /// schema already carries that variable.
    slot_seed: Vec<Option<usize>>,
    /// Whether a row ceiling may be handed to the relation for this call — see
    /// [`args_are_admission_transparent`].
    ceiling_is_offerable: bool,
    /// Per flattened position, whether the relation's value there is read by
    /// nothing — see [`unobserved_positions`]. Handed to every invocation through
    /// [`PfArgs::with_unobserved`].
    unobserved: Vec<bool>,
    // Payloads die before their original term and buffer grants.
    _term_owners: Vec<crate::WorkspaceAllocation>,
    _frame: crate::workspace::LexicalFrame,
}

impl CallPlan {
    /// Compile `call` against the schema of the rows it will be driven over.
    fn compile_admitted(
        call: &PropertyFunctionCall,
        input: &VarSchema,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        let mut frame = crate::workspace::LexicalFrame::new(workspace);
        let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
        let mut slots = crate::AdmittedMap::default();
        let mut schema = input.clone();
        let mut slot_cols = Vec::new();
        let mut slot_seed = Vec::new();
        let mut owners = Vec::new();
        let mut args = Vec::new();
        for term in call.subject_args.iter().chain(&call.object_args) {
            let arg = compile_arg_native(
                term,
                (&mut slots, &mut schema),
                (&mut slot_cols, &mut slot_seed),
                input,
                workspace,
                &mut owners,
                &mut memory,
            )?;
            call_push(&mut args, arg, &mut memory)?;
        }
        let mut bound_cols = Vec::new();
        for (slot, col) in slot_cols.iter().enumerate() {
            if let Some(col) = col {
                call_push(&mut bound_cols, (slot, *col), &mut memory)?;
            }
        }
        let ceiling_is_offerable =
            args_are_admission_transparent_native(&args, slot_cols.len(), &mut memory)?;
        let unobserved = unobserved_positions_native(&args, &slot_cols, &slot_seed, &mut memory)?;
        drop(slots);
        let schema = schema.shared_admitted(workspace)?;
        Ok(Self {
            iri: workspace.authored_text(&call.iri)?,
            args,
            subject_len: call.subject_args.len(),
            slot_cols,
            schema,
            bound_cols,
            slot_seed,
            ceiling_is_offerable,
            unobserved,
            _term_owners: owners,
            _frame: frame,
        })
    }

    /// The number of distinct variable/blank slots the call carries.
    fn slot_count(&self) -> usize {
        self.slot_cols.len()
    }
}

/// Whether this call's positions are **admission-transparent**: every row the relation
/// emits that agrees with the invocation's bound positions is admitted by
/// [`unify_row`], with nothing left for the engine to drop.
///
/// This is the precondition for offering the relation a row ceiling at all, and it is a
/// question about what the relation can *see*. A ceiling says "you may stop after this
/// many rows"; a relation can only honour it against rows it knows the engine wants, and
/// the invocation's bound values are the whole of what it is told. Two things the engine
/// filters on are invisible from there:
///
/// * **A repeated slot.** `?x <rel> ?x` hands the relation two FREE positions; it cannot
///   know they must be equal, and the engine drops the rows where they are not. A
///   relation stopping at `k` emitted rows could then hand back none at all — a short
///   answer reported as complete. A slot seeded from the input row is not affected: both
///   of its occurrences arrive bound, so agreement at the bound positions already implies
///   unification. The test below is nonetheless purely syntactic, because seeding is a
///   per-row fact (an `OPTIONAL` can leave the column unbound on one row and not the
///   next) and withholding a ceiling only costs an optimization.
/// * **A quoted-triple position that is not fully bound.** It reaches the relation as a
///   free position, so the relation may put any term there, and [`unify_row`] then drops
///   whatever fails to match structurally.
///
/// Everything else — constants, and slots that occur once — is either bound (and so
/// visible to the relation as the value the engine will compare against) or unconstrained
/// (and so always unifies).
fn args_are_admission_transparent_native<S: purrdf_lex::allocation::Admission + ?Sized>(
    args: &[Arg],
    slot_count: usize,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<bool, EvalError> {
    fn walk(arg: &Arg, seen: &mut [bool]) -> bool {
        match arg {
            Arg::Constant(_) => true,
            Arg::Slot(slot) => !std::mem::replace(&mut seen[*slot], true),
            Arg::Triple(_) => false,
        }
    }
    let mut seen = Vec::new();
    for _ in 0..slot_count {
        call_push(&mut seen, false, memory)?;
    }
    let transparent = args.iter().all(|arg| walk(arg, &mut seen));
    memory.release_vec(seen).map_err(call_storage)?;
    Ok(transparent)
}

/// Which flattened positions carry a value that nothing downstream of the call reads.
///
/// A position qualifies when the call site wrote a **blank node** there that occurs
/// **exactly once** in the whole call (quoted-triple components included) and is not
/// seeded from the input row. Each condition closes one way the value could be read:
///
/// * a blank slot has no output column — it is projected away before the node's rows
///   leave — so no operator above the call can see it. A label the call shares with
///   another piece of its basic graph pattern (a triple, a path, another call) never
///   arrives here as a blank at all: admission renamed it to the one variable it is
///   across those pieces (`crate::blank_scope`), so it has a column, a sibling reads
///   it, and the position is observed;
/// * a single occurrence means [`unify_row`] binds it and compares it against
///   nothing, so no other position of the same row can reject it;
/// * an unseeded slot arrives free, so no input value filters it either.
///
/// What is left is a value that is bound and then discarded unread, which is what
/// [`PfArgs::is_unobserved`] reports to the relation. A variable never qualifies,
/// even one the query never projects: whether a variable is read further up is a
/// question about the whole query, and this answer is deliberately confined to what
/// the call itself states.
fn unobserved_positions_native<S: purrdf_lex::allocation::Admission + ?Sized>(
    args: &[Arg],
    slot_cols: &[Option<usize>],
    slot_seed: &[Option<usize>],
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<Vec<bool>, EvalError> {
    // Every position of every argument, quoted-triple components included, over a
    // work list: an occurrence count is the same whatever order the positions are
    // counted in.
    let mut occurrences = Vec::new();
    for _ in 0..slot_cols.len() {
        call_push(&mut occurrences, 0_usize, memory)?;
    }
    let mut pending: Vec<&Arg> = Vec::new();
    for arg in args {
        call_push(&mut pending, arg, memory)?;
    }
    while let Some(arg) = pending.pop() {
        match arg {
            Arg::Constant(_) => {}
            Arg::Slot(slot) => {
                occurrences[*slot] = occurrences[*slot]
                    .checked_add(1)
                    .ok_or(EvalError::WorkspaceBoundOverflow)?;
            }
            Arg::Triple(parts) => {
                for part in parts {
                    call_push(&mut pending, &**part, memory)?;
                }
            }
        }
    }
    let mut output = Vec::new();
    for arg in args {
        let unobserved = match arg {
            Arg::Slot(slot) => {
                slot_cols[*slot].is_none() && slot_seed[*slot].is_none() && occurrences[*slot] == 1
            }
            Arg::Constant(_) | Arg::Triple(_) => false,
        };
        call_push(&mut output, unobserved, memory)?;
    }
    memory.release_vec(pending).map_err(call_storage)?;
    memory.release_vec(occurrences).map_err(call_storage)?;
    Ok(output)
}

/// Compile one argument position, registering any variable/blank it introduces.
///
/// Slots are registered in position order: a quoted triple that binds registers its
/// predicate, then every position of its subject, then every position of its object,
/// each subject or object whole before the next. The positions still to be compiled
/// are kept on a work list, so a term of any depth is compiled without a machine-stack
/// frame per level, and the first position that fails to convert is the error.
fn compile_arg_native<S: purrdf_lex::allocation::Admission + ?Sized>(
    term: &TermPattern,
    slots_and_schema: (&mut crate::AdmittedMap<Variable, usize>, &mut VarSchema),
    columns_and_seeds: (&mut Vec<Option<usize>>, &mut Vec<Option<usize>>),
    input: &VarSchema,
    workspace: &crate::WorkspaceCapability,
    owners: &mut Vec<crate::WorkspaceAllocation>,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<Arg, EvalError> {
    let (slots, schema) = slots_and_schema;
    let (slot_cols, slot_seed) = columns_and_seeds;
    /// One step of the compilation: compile a position, or assemble a quoted triple
    /// whose predicate is already compiled from the two arguments compiled last — its
    /// object, then its subject.
    enum Step<'a> {
        Compile(&'a TermPattern),
        Assemble(Arg),
    }

    let mut built: Vec<Arg> = Vec::new();
    let mut pending = Vec::new();
    call_push(&mut pending, Step::Compile(term), memory)?;
    while let Some(step) = pending.pop() {
        let arg = match step {
            Step::Compile(term @ (TermPattern::NamedNode(_) | TermPattern::Literal(_))) => {
                Arg::Constant(constant_native(term, workspace, owners, memory)?)
            }
            Step::Compile(TermPattern::Variable(variable)) => Arg::Slot(slot_for_native(
                variable.clone(),
                true,
                (&mut *slots, &mut *schema),
                (&mut *slot_cols, &mut *slot_seed),
                input,
                workspace,
                memory,
            )?),
            // A blank node is a non-distinguished variable. It gets a slot (so its
            // occurrences must agree) under the same NUL-prefixed synthetic name
            // `crate::bgp` uses, and no output column (so it is projected away).
            Step::Compile(TermPattern::BlankNode(blank)) => Arg::Slot(slot_for_native(
                crate::bgp::blank_var_admitted(blank.as_str(), workspace)?,
                false,
                (&mut *slots, &mut *schema),
                (&mut *slot_cols, &mut *slot_seed),
                input,
                workspace,
                memory,
            )?),
            Step::Compile(term @ TermPattern::Triple(triple)) => {
                if triple_is_ground_native(triple, memory)? {
                    Arg::Constant(constant_native(term, workspace, owners, memory)?)
                } else {
                    let predicate = match &triple.predicate {
                        NamedNodePattern::NamedNode(node) => {
                            Arg::Constant(named_constant_native(node, workspace, owners, memory)?)
                        }
                        NamedNodePattern::Variable(variable) => Arg::Slot(slot_for_native(
                            variable.clone(),
                            true,
                            (&mut *slots, &mut *schema),
                            (&mut *slot_cols, &mut *slot_seed),
                            input,
                            workspace,
                            memory,
                        )?),
                    };
                    call_push(&mut pending, Step::Assemble(predicate), memory)?;
                    call_push(&mut pending, Step::Compile(&triple.object), memory)?;
                    call_push(&mut pending, Step::Compile(&triple.subject), memory)?;
                    continue;
                }
            }
            Step::Assemble(predicate) => {
                let object = built
                    .pop()
                    .expect("a quoted triple's object is compiled before the triple is assembled");
                let subject = built
                    .pop()
                    .expect("a quoted triple's subject is compiled before the triple is assembled");
                Arg::Triple([
                    purrdf_lex::walk::Nested::try_new(subject, memory).map_err(call_storage)?,
                    purrdf_lex::walk::Nested::try_new(predicate, memory).map_err(call_storage)?,
                    purrdf_lex::walk::Nested::try_new(object, memory).map_err(call_storage)?,
                ])
            }
        };
        call_push(&mut built, arg, memory)?;
    }
    let output = built
        .pop()
        .expect("the position compiles to exactly one argument");
    memory.release_vec(built).map_err(call_storage)?;
    memory.release_vec(pending).map_err(call_storage)?;
    Ok(output)
}

/// The slot of `variable`, registering it (and its output column, when it is a real
/// variable rather than a synthetic blank slot) on first sight.
fn slot_for_native<S: purrdf_lex::allocation::Admission + ?Sized>(
    variable: Variable,
    projected: bool,
    slots_and_schema: (&mut crate::AdmittedMap<Variable, usize>, &mut VarSchema),
    columns_and_seeds: (&mut Vec<Option<usize>>, &mut Vec<Option<usize>>),
    input: &VarSchema,
    workspace: &crate::WorkspaceCapability,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<usize, EvalError> {
    let (slots, schema) = slots_and_schema;
    let (slot_cols, slot_seed) = columns_and_seeds;
    if let Some(&slot) = slots.get(&variable) {
        return Ok(slot);
    }
    let slot = slot_cols.len();
    let col = if projected {
        Some(schema.push_admitted(variable.clone(), workspace)?)
    } else {
        None
    };
    call_push(slot_cols, col, memory)?;
    call_push(
        slot_seed,
        projected.then(|| input.index_of(&variable)).flatten(),
        memory,
    )?;
    slots.insert_admitted(variable, slot, workspace)?;
    Ok(slot)
}

/// Whether a quoted-triple pattern is variable-free (and so a plain constant): no
/// position of it, at any nesting depth, is a variable or a blank node, and every
/// predicate is an IRI. The nested triples still to be read are kept on a work list.
fn triple_is_ground_native<S: purrdf_lex::allocation::Admission + ?Sized>(
    triple: &TriplePattern,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<bool, EvalError> {
    let mut pending = Vec::new();
    call_push(&mut pending, triple, memory)?;
    while let Some(triple) = pending.pop() {
        if !matches!(triple.predicate, NamedNodePattern::NamedNode(_)) {
            memory.release_vec(pending).map_err(call_storage)?;
            return Ok(false);
        }
        for term in [&triple.subject, &triple.object] {
            match term {
                TermPattern::NamedNode(_) | TermPattern::Literal(_) => {}
                TermPattern::Variable(_) | TermPattern::BlankNode(_) => {
                    memory.release_vec(pending).map_err(call_storage)?;
                    return Ok(false);
                }
                TermPattern::Triple(inner) => call_push(&mut pending, &**inner, memory)?,
            }
        }
    }
    memory.release_vec(pending).map_err(call_storage)?;
    Ok(true)
}

fn call_storage(error: purrdf_lex::allocation::StorageError) -> EvalError {
    match error {
        purrdf_lex::allocation::StorageError::Capacity(error) => EvalError::Capacity(error),
        purrdf_lex::allocation::StorageError::SizeOverflow => EvalError::WorkspaceBoundOverflow,
        purrdf_lex::allocation::StorageError::AllocationFailed => EvalError::AllocationFailed {
            construct: "property-function producer",
        },
        purrdf_lex::allocation::StorageError::AdmissionFailed => EvalError::WorkspaceStopped,
        purrdf_lex::allocation::StorageError::FormattingFailed => {
            EvalError::UnstableNativeDiagnostic
        }
    }
}
fn call_push<T, S: purrdf_lex::allocation::Admission + ?Sized>(
    values: &mut Vec<T>,
    value: T,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<(), EvalError> {
    memory.push(values, value).map_err(call_storage)
}
fn constant_native<S: purrdf_lex::allocation::Admission + ?Sized>(
    term: &TermPattern,
    workspace: &crate::WorkspaceCapability,
    owners: &mut Vec<crate::WorkspaceAllocation>,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<TermValue, EvalError> {
    let required = owners
        .len()
        .checked_add(1)
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    if required > owners.capacity() {
        let capacity = owners
            .capacity()
            .checked_mul(2)
            .ok_or(EvalError::WorkspaceBoundOverflow)?
            .max(required);
        memory.reserve(owners, capacity).map_err(call_storage)?;
    }
    let term = crate::convert::ground_term_pattern_to_workspace_value(
        term,
        "a property-function call",
        workspace,
    )?;
    let (value, owner) = term.into_parts();
    owners.push(owner);
    Ok(value)
}
fn named_constant_native<S: purrdf_lex::allocation::Admission + ?Sized>(
    node: &NamedNode,
    workspace: &crate::WorkspaceCapability,
    owners: &mut Vec<crate::WorkspaceAllocation>,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<TermValue, EvalError> {
    let required = owners
        .len()
        .checked_add(1)
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    if required > owners.capacity() {
        let capacity = owners
            .capacity()
            .checked_mul(2)
            .ok_or(EvalError::WorkspaceBoundOverflow)?
            .max(required);
        memory.reserve(owners, capacity).map_err(call_storage)?;
    }
    let term = crate::convert::named_node_to_workspace_value(node, workspace)?;
    let (value, owner) = term.into_parts();
    owners.push(owner);
    Ok(value)
}

#[cfg(test)]
fn compile_arg(
    term: &TermPattern,
    slots: &mut DetHashMap<Variable, usize>,
    schema: &mut VarSchema,
    slot_cols: &mut Vec<Option<usize>>,
    slot_seed: &mut Vec<Option<usize>>,
    input: &VarSchema,
) -> Result<Arg, EvalError> {
    let workspace = crate::WorkspaceCapability::resident();
    let mut frame = crate::workspace::LexicalFrame::new(&workspace);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
    let old = std::alloc::Layout::array::<Option<usize>>(slot_cols.capacity())
        .map_err(|_| EvalError::WorkspaceBoundOverflow)?
        .size()
        .checked_add(
            std::alloc::Layout::array::<Option<usize>>(slot_seed.capacity())
                .map_err(|_| EvalError::WorkspaceBoundOverflow)?
                .size(),
        )
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    memory.add_bytes(old).map_err(call_storage)?;
    let mut native_slots = crate::AdmittedMap::default();
    for (variable, slot) in slots.iter() {
        native_slots.insert_admitted(variable.clone(), *slot, &workspace)?;
    }
    let mut owners = Vec::new();
    let result = compile_arg_native(
        term,
        (&mut native_slots, &mut *schema),
        (&mut *slot_cols, &mut *slot_seed),
        input,
        &workspace,
        &mut owners,
        &mut memory,
    );
    slots.clear();
    slots.extend(native_slots.iter().map(|(v, n)| (v.clone(), *n)));
    result
}
#[cfg(test)]
fn slot_for(
    variable: Variable,
    projected: bool,
    slots: &mut DetHashMap<Variable, usize>,
    schema: &mut VarSchema,
    slot_cols: &mut Vec<Option<usize>>,
    slot_seed: &mut Vec<Option<usize>>,
    input: &VarSchema,
) -> usize {
    let workspace = crate::WorkspaceCapability::resident();
    let mut frame = crate::workspace::LexicalFrame::new(&workspace);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
    let old = slot_cols.capacity() * size_of::<Option<usize>>()
        + slot_seed.capacity() * size_of::<Option<usize>>();
    memory.add_bytes(old).expect("resident admission");
    let mut native_slots = crate::AdmittedMap::default();
    for (variable, slot) in slots.iter() {
        native_slots
            .insert_admitted(variable.clone(), *slot, &workspace)
            .expect("resident slot table");
    }
    let result = slot_for_native(
        variable,
        projected,
        (&mut native_slots, &mut *schema),
        (&mut *slot_cols, &mut *slot_seed),
        input,
        &workspace,
        &mut memory,
    )
    .expect("resident slot allocation");
    slots.clear();
    slots.extend(native_slots.iter().map(|(v, n)| (v.clone(), *n)));
    result
}
#[cfg(test)]
fn triple_is_ground(triple: &TriplePattern) -> bool {
    let workspace = crate::WorkspaceCapability::resident();
    let mut frame = crate::workspace::LexicalFrame::new(&workspace);
    triple_is_ground_native(triple, &mut purrdf_lex::allocation::Memory::new(&mut frame))
        .expect("resident ground walk")
}
#[cfg(test)]
fn unobserved_positions(args: &[Arg], cols: &[Option<usize>], seed: &[Option<usize>]) -> Vec<bool> {
    let workspace = crate::WorkspaceCapability::resident();
    let mut frame = crate::workspace::LexicalFrame::new(&workspace);
    unobserved_positions_native(
        args,
        cols,
        seed,
        &mut purrdf_lex::allocation::Memory::new(&mut frame),
    )
    .expect("resident occurrence walk")
}

// ---------------------------------------------------------------------------
// The driver
// ---------------------------------------------------------------------------

/// Drive `call` over every row of `input`, in order.
///
/// `ceiling` is the answer-cap / `LIMIT` row ceiling of the node whose OUTPUT this bag
/// is — the call node itself when the call stands alone, the enclosing `Lateral` when
/// this is the fused correlated shape. Both callers read it from that node; it is a
/// parameter rather than a second `ctx.row_ceiling()` here precisely because the two
/// shapes read it at different nodes.
///
/// It is applied exactly as `crate::bgp` applies its ceiling to the last stage of a join
/// order: the rows accumulated below are that node's output rows, produced in order, so
/// stopping at `k` of them yields the first `k` — a genuine positional prefix.
///
/// Returns the output bag together with the governor that stopped it, if one did.
fn seed_call<D: DatasetView + Sync>(
    plan: &CallPlan,
    row: &crate::solution::RetainedRow<D::Id>,
    seed: &mut crate::AdmittedVec<Option<crate::WorkspaceTerm>>,
    ctx: &EvalCtx<'_, D>,
) -> Result<(), EvalError> {
    for (slot, column) in plan.slot_seed.iter().enumerate() {
        seed.as_mut_slice()[slot] = column
            .and_then(|column| row.get(column).copied().flatten())
            .map(|term| crate::expr::owned_value_of(ctx, term))
            .transpose()?;
    }
    Ok(())
}

/// The one projection of a unified native producer row. Both ordinary cursors
/// and certified expanded occurrence paths use this existing publication law.
fn publish_unified<D: DatasetView + Sync>(
    plan: &CallPlan,
    values: &[Option<crate::WorkspaceTerm>],
    input: &crate::solution::RetainedRow<D::Id>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<crate::solution::RetainedRow<D::Id>, EvalError> {
    let growth = ctx.growth.clone();
    let row = crate::solution::RetainedRow::try_build(plan.schema.len(), &growth, |row| {
        row[..input.len()].copy_from_slice(input);
        for &(slot, column) in &plan.bound_cols {
            let value = values[slot]
                .as_ref()
                .ok_or_else(|| unbound_slot_admitted(plan.iri.as_str(), &growth))?;
            row[column] = ctx.intern_workspace_term(growth.clone_term(value)?)?;
        }
        Ok(())
    })?;
    row.with_evidence_from(input, &ctx.growth)
}

/// Original CallPlans retained for an exact expanded positional join. There is
/// no second unifier, native identity map, or row publication implementation.
pub(crate) struct OccurrenceCallPlans {
    plans: crate::AdmittedVec<CallPlan>,
    pub(crate) schema: crate::solution::SharedSchema,
}
impl OccurrenceCallPlans {
    pub(crate) fn compile(
        calls: &[&PropertyFunctionCall],
        input: &VarSchema,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        let mut schema = input.clone().shared_admitted(workspace)?;
        let mut plans = crate::AdmittedVec::with_capacity(calls.len(), workspace)?;
        for call in calls {
            let plan = CallPlan::compile_admitted(call, &schema, workspace)?;
            schema = plan.schema.clone();
            plans.push(plan)?;
        }
        Ok(Self { plans, schema })
    }
    pub(crate) fn bind<D: DatasetView + Sync>(
        &self,
        input: &crate::solution::RetainedRow<D::Id>,
        rows: &[crate::AdmittedPfRow],
        ctx: &mut EvalCtx<'_, D>,
    ) -> Result<Option<crate::solution::RetainedRow<D::Id>>, EvalError> {
        if rows.len() != self.plans.len() {
            return Err(EvalError::WorkspaceBoundOverflow);
        }
        let mut row = input.clone_admitted(&ctx.growth)?;
        for (plan, emitted) in self.plans.iter().zip(rows) {
            if emitted.cells().len() != plan.args.len() {
                return Err(EvalError::WorkspaceBoundOverflow);
            }
            let mut values = crate::AdmittedVec::with_capacity(plan.slot_count(), &ctx.growth)?;
            for _ in 0..plan.slot_count() {
                values.push(None)?;
            }
            seed_call(plan, &row, &mut values, ctx)?;
            if !unify_row_admitted(
                &plan.args,
                emitted.cells(),
                values.as_mut_slice(),
                &ctx.growth,
            )? {
                return Ok(None);
            }
            let evidence = if !row.has_evidence_attachment() && emitted.evidence().is_virtual() {
                None
            } else {
                Some(row.evidence().combine(
                    emitted.evidence(),
                    purrdf_core::evidence::EvidenceCombination::Conjunction,
                )?)
            };
            row = publish_unified(plan, &values, &row, ctx)?
                .with_optional_evidence(evidence, &ctx.growth)?;
        }
        Ok(Some(row))
    }
}

fn eval_call_over<D: DatasetView + Sync>(
    call: &PropertyFunctionCall,
    input: &SolutionSeq<D::Id>,
    ceiling: Option<usize>,
    ctx: &mut EvalCtx<'_, D>,
) -> Result<(SolutionSeq<D::Id>, Option<TrippedGovernor>), EvalError> {
    ctx.note_cursor_buffer(crate::eval::CursorBufferReason::HostInvocation);
    let relation = resolve(call, ctx)?;
    let plan = CallPlan::compile_admitted(call, &input.schema, &ctx.growth)?;
    let declared = crate::property_fn::declaration_contained_admitted(
        &call.iri,
        "arity",
        || relation.arity(),
        &ctx.growth,
    )?;
    let supplied = PfArity::new(plan.subject_len, plan.args.len() - plan.subject_len);
    if declared != supplied {
        return Err(crate::error::NativeDiagnostic::error(
            crate::error::NativeDiagnosticKind::Function,
            format_args!(
                "property function <{}> is declared with {declared} argument(s); the call site \
             supplies {supplied}",
                call.iri
            ),
            &ctx.growth,
        ));
    }
    // Read once per node evaluation rather than once per input row: the declaration
    // cannot change between rows of the SAME invocation loop, so the previous per-row
    // `modes()`/`admits()` call was repeated, uncontained host-code work for an answer
    // that could not change. `admit_mode` below checks each row's own access pattern
    // against this cached list rather than asking the relation again.
    let modes = crate::property_fn::declaration_contained_admitted(
        &call.iri,
        "declared modes",
        || {
            let mut modes = crate::AdmittedVec::new(&ctx.growth);
            for mode in relation.modes() {
                modes.push(*mode)?;
            }
            Ok::<_, EvalError>(modes)
        },
        &ctx.growth,
    )??;

    let width = plan.schema.len();
    let registry = ctx.property_functions;
    let producer_loss = if ctx.evidence_input.is_some() {
        registry
            .ranked_declaration(&call.iri)
            .and_then(|declaration| match &declaration.fidelity.completeness {
                crate::property_fn::Completeness::Complete => None,
                crate::property_fn::Completeness::Lossy { evidence } => Some(evidence.as_ref()),
            })
    } else {
        None
    };
    let mut producer_evidence = None;
    // A call's own per-row point. It rides the shared governed ingest core exactly as
    // `SERVICE`'s does, because a relation's output is the other bag in this evaluator
    // whose size an outside party picks: the generic per-node accounting every algebra
    // node pays would price a relation that emits a million rows from one invocation
    // exactly as it prices one that emits ten.
    let ingest = GovernedRowIngest::new(ctx, width, Some(ChargePoint::PropertyFunctionRow));
    let mut rows = crate::solution::RowsBuilder::new(&ctx.growth);
    let mut native_search =
        (!input.rows.search_evidence().is_virtual()).then(|| input.rows.search_evidence().clone());
    let mut established = 0usize;
    let mut tripped: Option<TrippedGovernor> = None;

    let mut seed = crate::AdmittedVec::with_capacity(plan.slot_count(), &ctx.growth)?;
    let mut values = crate::AdmittedVec::with_capacity(plan.slot_count(), &ctx.growth)?;
    for _ in 0..plan.slot_count() {
        seed.push(None)?;
        values.push(None)?;
    }
    // The per-invocation argument buffer: fixed length (`plan.args.len()`), hoisted out
    // of the row loop and refilled in place, so every row reuses the same allocation
    // instead of paying for a fresh `Vec` per input row. Owned `TermValue`s, so nothing
    // borrows from it across a mutation and reuse is unconditionally sound.
    let mut args = crate::AdmittedVec::with_capacity(plan.args.len(), &ctx.growth)?;
    for _ in 0..plan.args.len() {
        args.push(None)?;
    }

    let capability = if ctx.options.disable_shapes || ctx.candidate_scope.is_some() {
        None
    } else {
        crate::contain::declaration_contained_admitted(
            "property function",
            &call.iri,
            "dictionary capability",
            || relation.dictionary_shape(),
            &ctx.growth,
        )?
    };
    let mut dictionary_inputs = crate::AdmittedVec::new(&ctx.growth);
    let mut dictionary = None;
    let mut dictionary_prepared = false;

    'input: for (input_ordinal, mu) in input.rows.iter().enumerate() {
        // Read the registered search declaration only for a reached invocation.
        // An operational EndIncomplete remains on its original hard channel.
        if producer_evidence.is_none()
            && let (Some(input), Some(loss)) = (&ctx.evidence_input, producer_loss)
        {
            let evidence = input.lossy_producer_evidence(&call.iri, loss, &ctx.growth)?;
            let search = ctx
                .evidence_search
                .as_mut()
                .and_then(|frames| frames.as_mut_slice().last_mut())
                .ok_or_else(|| {
                    EvalError::internal("lossy producer has no original invocation search scope")
                })?;
            *search = search.combine(
                &evidence,
                purrdf_core::evidence::EvidenceCombination::Conjunction,
            )?;
            producer_evidence = Some(evidence);
        }
        let driving = ctx.bind_native_evidence(mu.evidence())?;
        let driving_evidence = match producer_evidence.as_ref() {
            None => driving,
            Some(producer) => driving.combine(
                producer,
                purrdf_core::evidence::EvidenceCombination::Conjunction,
            )?,
        };
        seed_call(&plan, mu, &mut seed, ctx)?;
        for (dst, arg) in args.as_mut_slice().iter_mut().zip(&plan.args) {
            *dst = arg_value_admitted(arg, &seed, &ctx.growth)?;
        }
        // The borrowed view `PfArgs` needs. This one is NOT hoisted the way `args` is
        // above: it borrows `args`, which this loop mutates every row, and reusing a
        // `Vec<Option<&TermValue>>` across a mutation of its own referent is exactly the
        // reborrow shape today's (non-Polonius) borrow checker cannot verify sound
        // across a loop back-edge. `SmallVec` sidesteps the problem rather than fighting
        // it: built fresh each row, but on the STACK for every relation of `Solution`'s
        // own usual width (inline capacity 4, matching `crate::solution::Solution`) —
        // so the common case pays no heap allocation at all, and only an arity wider
        // than that spills, exactly as the plain `Vec` it replaces always did.
        let mut refs = crate::AdmittedVec::with_capacity(args.len(), &ctx.growth)?;
        for value in &args {
            refs.push(value.as_deref())?;
        }
        let (subject, object) = refs.split_at(plan.subject_len);
        let pf_args = PfArgs::new(subject, object).with_unobserved(&plan.unobserved);
        let pf_args = ctx
            .candidate_scope
            .map_or(pf_args, |scope| pf_args.with_candidate_scope(scope));
        let mode = pf_args.mode();
        admit_mode_admitted(&modes, &call.iri, mode, &ctx.growth)?;

        // The `property-function-invocation` charge point. Charged once per invocation
        // that actually reaches host code — the arity and access-pattern refusals above
        // entered no relation, and charging for work that never happened would make the
        // schedule a description of the query text rather than of the execution. This is
        // the placement doctrine `crate::user_fn`'s invocation point already follows.
        if let Err(governor) = ctx.charge(ChargePoint::PropertyFunctionInvocation) {
            tripped = Some(governor);
            break 'input;
        }

        // Poll before entering host code: a relation may block for the whole of one
        // `open`, so the poll immediately before it is the last one that can prevent
        // the wait rather than merely notice it afterwards.
        if let Some(governor) = ctx.stop_check() {
            tripped = Some(governor);
            break 'input;
        }
        // Enter the actual first invocation before compilation/source traversal.
        // A zero-fuel/stop refusal therefore reaches no native producer. Future
        // unsupported modes/lexical inputs decline the whole physical offer and
        // are refused only at their original reached invocation, not eagerly.
        if capability.is_some() && !dictionary_prepared {
            dictionary_prepared = true;
            let mut feasible = true;
            for mu in &input.rows {
                seed_call(&plan, mu, &mut seed, ctx)?;
                let mut arguments =
                    crate::AdmittedVec::with_capacity(plan.args.len(), &ctx.growth)?;
                for arg in &plan.args {
                    arguments.push(arg_value_admitted(arg, &seed, &ctx.growth)?)?;
                }
                let mut refs = crate::AdmittedVec::with_capacity(arguments.len(), &ctx.growth)?;
                for value in &arguments {
                    refs.push(value.as_deref())?;
                }
                let (subject, object) = refs.split_at(plan.subject_len);
                let mode = PfArgs::new(subject, object).mode();
                feasible &= modes.iter().any(|candidate| candidate.subsumes(mode));
                drop(refs);
                let mut identity = crate::AdmittedVec::with_capacity(mu.len(), &ctx.growth)?;
                for cell in mu {
                    identity.push(
                        cell.map(|cell| crate::expr::owned_value_of(ctx, cell))
                            .transpose()?,
                    )?;
                }
                dictionary_inputs.push(crate::property_fn::BatchInvocation {
                    arguments,
                    subject_len: plan.subject_len,
                    identity,
                })?;
            }
            if feasible {
                dictionary = crate::contain::call_contained_admitted(
                    "property function",
                    &call.iri,
                    "prepare dictionary",
                    || relation.prepare_dictionary(&dictionary_inputs, &ctx.growth),
                    &ctx.growth,
                )?;
            }
            if let Some(dictionary) = &dictionary {
                let work = crate::contain::declaration_contained_admitted(
                    "property function",
                    &call.iri,
                    "dictionary work",
                    || dictionary.work(),
                    &ctx.growth,
                )?;
                ctx.shape_state
                    .work
                    .add(work.source_visits, work.transitions)?;
            }
            seed_call(&plan, mu, &mut seed, ctx)?;
        }
        // The relation's own licence to stop early: what is LEFT of the node's ceiling
        // once the invocations already driven have contributed. Remaining rather than the
        // whole ceiling because the accumulated bag is the node's output — the tightest
        // honest number is what this invocation could still add to it.
        //
        // Withheld entirely unless the call is admission-transparent: a ceiling honoured
        // against rows this engine then drops for a reason the relation cannot see would
        // turn a short bag into a "complete" answer. See
        // [`args_are_admission_transparent`].
        let invocation_ceiling = ceiling
            .filter(|_| plan.ceiling_is_offerable)
            .map(|ceiling| {
                let selected = if ctx.candidate_scope.is_some() {
                    established
                } else {
                    rows.len()
                };
                u64::try_from(ceiling.saturating_sub(selected)).unwrap_or(u64::MAX)
            });
        let (opened, stopped, physical_failure) = crate::user_fn::metered_native_call(
            ctx,
            ChargePoint::PropertyFunctionWork,
            |context| match &dictionary {
                Some(dictionary) => crate::contain::call_contained_admitted(
                    "property function",
                    &call.iri,
                    "open dictionary invocation",
                    || dictionary.open(input_ordinal, &pf_args, invocation_ceiling, &ctx.growth),
                    &ctx.growth,
                ),
                None => open_with_workspace_contained(
                    relation.as_ref(),
                    &call.iri,
                    &pf_args,
                    invocation_ceiling,
                    &ctx.growth,
                    Some(context),
                    ctx.geo,
                ),
            },
        );
        if let Some(error) = physical_failure {
            drop(opened);
            return Err(error);
        }
        if ctx.growth.has_failed() {
            drop(opened);
            return Err(EvalError::WorkspaceStopped);
        }
        let opened = match opened {
            Err(error) if !matches!(error, EvalError::WorkspaceStopped) || stopped.is_none() => {
                return Err(error);
            }
            other => other,
        };
        if let Some(governor) = stopped {
            drop(opened);
            tripped = Some(governor);
            break 'input;
        }
        let mut cursor = opened?;
        let mut invocation_search = None;
        let native_evidence = crate::property_fn::retain_search_evidence_contained_admitted(
            &*cursor,
            &call.iri,
            &ctx.growth,
            &mut invocation_search,
        )?;
        // The generation, read HERE and once: an index-backed relation pins its snapshot
        // when it opens, so this is the instant at which "which version is answering" is
        // true of every row this cursor will go on to emit. See `PfCursor::generation`.
        //
        // Read only on a lane that can carry the answer. `ctx.witnessing` is false exactly
        // when this execution's return type has no witness slot (see `EvalCtx::witnessing`),
        // and there the reading has nowhere to go: the value would be built, folded into a
        // ledger, and dropped with the context, once per driving row. Skipping it does not
        // weaken the OTHER attested fact — `service_level` below is read on every lane,
        // because the `RelationIncomplete` refusal is what an unwitnessed lane owes a short
        // index, and that refusal is the reason this one is safe to skip: there is no lane
        // on which an unread generation is silently treated as a declaration.
        //
        // `None` is "never asked", and it is an `Option` rather than an
        // `IndexGeneration::Undeclared` placeholder so that the unasked case cannot reach
        // the ledger at all: `Undeclared` means a relation was asked and said nothing, and
        // a value standing in for a question never put would record a declaration the
        // relation never made.
        let generation = if ctx.witnessing {
            Some(crate::property_fn::generation_contained_admitted(
                &*cursor,
                &call.iri,
                &ctx.growth,
            )?)
        } else {
            None
        };
        // Whether the pull loop below is ending this INVOCATION or the whole input loop.
        // The outer break is deferred by one statement rather than taken from inside the
        // pull loop, because every exit from it — exhausted, ceiling, governor, stop
        // signal — is the end of an invocation and owes the attestation read afterwards.
        // That is what gives a relation which discovers a missing shard on its
        // four-hundredth pull somewhere to say so, instead of only one which knew at
        // `open`.
        let mut stop_input = false;

        loop {
            if let Some(governor) = ctx.stop_check() {
                tripped = Some(governor);
                stop_input = true;
                break;
            }
            // The semantic ceiling: rows past it cannot reach the query's answer, so
            // this node stops producing. It is a plan licence, not a governor, so it
            // ends the work without certifying a truncation.
            if ctx.candidate_scope.is_none() && ceiling.is_some_and(|ceiling| rows.len() >= ceiling)
            {
                stop_input = true;
                break;
            }
            let (pulled, stopped, physical_failure) = crate::user_fn::metered_native_call(
                ctx,
                ChargePoint::PropertyFunctionWork,
                |context| next_with_workspace_contained(&mut *cursor, &call.iri, context),
            );
            if let Some(error) = physical_failure {
                drop(pulled);
                return Err(error);
            }
            if ctx.growth.has_failed() {
                drop(pulled);
                return Err(EvalError::WorkspaceStopped);
            }
            let pulled = match pulled {
                Err(EvalError::WorkspaceStopped) if stopped.is_some() => None,
                other => other?,
            };
            if let Some(governor) = stopped {
                drop(pulled);
                tripped = Some(governor);
                stop_input = true;
                break;
            }
            // The `property-function-work` charge point. Read after EVERY pull, the
            // terminating one included, so a cursor that searches lazily on its first
            // `next` and one that searched eagerly inside `open` are charged the same
            // total — and so a relation whose last unit of work produced no row still
            // pays for it. `take_work` resets, so successive reads partition the work
            // rather than re-charging it, and a relation that never overrides it reports
            // zero and short-circuits without touching the governor.
            let work = crate::property_fn::take_work_contained_admitted(
                &mut *cursor,
                &call.iri,
                &ctx.growth,
            )?;
            if native_evidence {
                crate::property_fn::retain_search_evidence_contained_admitted(
                    &*cursor,
                    &call.iri,
                    &ctx.growth,
                    &mut invocation_search,
                )?;
            }
            if let Err(governor) = ctx.charge_occurrences(ChargePoint::PropertyFunctionWork, work) {
                tripped = Some(governor);
                stop_input = true;
                break;
            }
            let Some(emitted) = pulled else {
                break;
            };
            if emitted.len() != declared.total() {
                return Err(crate::error::NativeDiagnostic::error(
                    crate::error::NativeDiagnosticKind::FunctionOperational,
                    format_args!(
                        "property function <{}> emitted a row of {} value(s); its declared arity \
                     ({declared}) requires {}",
                        call.iri,
                        emitted.len(),
                        declared.total()
                    ),
                    &ctx.growth,
                ));
            }
            for (dst, value) in values.as_mut_slice().iter_mut().zip(seed.iter()) {
                *dst = value
                    .as_ref()
                    .map(|value| ctx.growth.clone_term(value))
                    .transpose()?;
            }
            if !unify_row_admitted(&plan.args, &emitted, values.as_mut_slice(), &ctx.growth)? {
                // A row that disagrees with a bound position, or with an earlier
                // occurrence of a repeated variable. An ordinary non-match: filtered,
                // never an error.
                continue;
            }
            match ingest.admit(ctx, rows.len()) {
                IngestVerdict::Abandoned(governor) => {
                    tripped = governor;
                    stop_input = true;
                    break;
                }
                IngestVerdict::Admitted => {}
            }
            let row = publish_unified(&plan, &values, mu, ctx)?;
            let emitted_evidence = emitted.evidence();
            let emitted_evidence = ctx.bind_native_evidence(&emitted_evidence)?;
            let evidence = if driving_evidence.is_virtual() && emitted_evidence.is_virtual() {
                None
            } else {
                Some(driving_evidence.combine(
                    &emitted_evidence,
                    purrdf_core::evidence::EvidenceCombination::Conjunction,
                )?)
            };
            if ctx.candidate_scope.is_some()
                && !evidence
                    .as_ref()
                    .is_some_and(crate::RowEvidence::is_undecided)
            {
                established = established
                    .checked_add(1)
                    .ok_or(EvalError::WorkspaceBoundOverflow)?;
            }
            rows.push_row(row.with_optional_evidence(evidence, &ctx.growth)?)?;
        }

        // The invocation has ENDED — drained, or stopped by this engine at a ceiling, a
        // governor, or a stop signal. Every one of those is a moment at which the
        // relation may know something the engine never can: that the index it just served
        // from was not whole. `PfCursor::service_level` is read here, and only here, so
        // that a shortfall discovered late still has a channel.
        let service =
            crate::property_fn::service_level_contained_admitted(&*cursor, &call.iri, &ctx.growth)?;
        if !driving_evidence.is_virtual() {
            native_search = Some(match native_search {
                Some(previous) => previous.combine(
                    &driving_evidence,
                    purrdf_core::evidence::EvidenceCombination::Conjunction,
                )?,
                None => driving_evidence,
            });
        }
        if native_evidence {
            crate::property_fn::retain_search_evidence_contained_admitted(
                &*cursor,
                &call.iri,
                &ctx.growth,
                &mut invocation_search,
            )?;
        }
        if let Some(search) = invocation_search {
            let search = ctx.bind_native_evidence(&search)?;
            native_search = Some(match native_search {
                Some(previous) => previous.combine(
                    &search,
                    purrdf_core::evidence::EvidenceCombination::Conjunction,
                )?,
                None => search,
            });
        }
        // Witnessed or fatal. An entry point that carries a `RelationWitness` labels the
        // short bag and hands it back; one that does not cannot, so it refuses rather
        // than return rows indistinguishable from a complete answer. See
        // `EvalError::RelationIncomplete` for why there is no third option, and
        // `EvalCtx::witnessing` for why this is a property of the entry point rather than
        // a caller's choice.
        if !ctx.witnessing
            && let ServiceLevel::Incomplete { reason } = &service
        {
            return Err(EvalError::relation_incomplete_admitted(
                &call.iri,
                reason,
                &ctx.growth,
            ));
        }
        // One record per invocation that entered host code — the same executions the
        // `property-function-invocation` charge point prices, so the receipt and the
        // meter cannot come to describe different runs.
        //
        // Recorded only where the record is readable. On an unwitnessed lane the ledger is
        // dropped with the context and no caller can ever see it, so building it would be
        // a per-driving-row map insertion, a set insertion and a key allocation spent on a
        // value that provably nobody reads. The refusal above has already run, so nothing
        // a relation attested goes unhandled: the one declaration that changes an answer's
        // meaning either labels the rows (here) or refuses them (there).
        if let Some(generation) = generation {
            ctx.witness
                .try_record(&call.iri, &generation, &service, &ctx.growth)?;
        }
        if stop_input {
            break 'input;
        }
    }

    // The node's own materialized bag, measured against the intermediate-cell ceiling
    // exactly as every other producer measures its output.
    if tripped.is_none() {
        tripped = ctx.observe_cells(rows.len(), width).err();
    }
    let mut rows = rows.finish()?;
    if let Some(search) = native_search {
        rows.retain_search_evidence(search);
    }
    Ok((
        SolutionSeq {
            schema: plan.schema,
            rows,
        },
        tripped,
    ))
}

/// Resolve a call's predicate IRI to its registered relation.
///
/// An unregistered IRI is a hard [`EvalError::Function`], and an EMPTY registry is the
/// same failure spelled differently: the parser only ever mints this node under a
/// caller-configured namespace, so reaching it with nothing to resolve against is a
/// host misconfiguration, never an empty relation. The engine's prepare step raises
/// this before any governor charge; this is the backstop for a directly-built
/// [`EvalCtx`], which never runs that step.
fn resolve<'query, D: DatasetView + Sync>(
    call: &PropertyFunctionCall,
    ctx: &EvalCtx<'query, D>,
) -> Result<&'query Arc<dyn PropertyFunction + 'query>, EvalError> {
    ctx.property_functions.resolve(&call.iri).ok_or_else(|| {
        crate::error::NativeDiagnostic::error(
            crate::error::NativeDiagnosticKind::Function,
            format_args!("no property function is registered for <{}>", call.iri),
            &ctx.growth,
        )
    })
}

/// Check that a relation whose declared modes are `modes` can serve an invocation whose
/// access pattern is `mode`.
///
/// The prepare-time feasibility ordering
/// ([`crate::property_fn_plan`]) already proved a feasible order exists for the
/// *statically* bound positions. This is the per-row check, and it can genuinely fail
/// where the static one passed: a variable the plan saw bound by an earlier atom may be
/// UNBOUND in a particular row (an `OPTIONAL` left it so), which makes this invocation
/// strictly more general than the one the plan admitted. That is a real infeasibility,
/// not an engine bug, so it is a typed failure naming both patterns — and it is a
/// failure rather than zero rows, because a relation that cannot compute an answer has
/// not established that there is none.
///
/// Takes the ALREADY-READ declared-mode list rather than the relation itself: this runs
/// once per input row, and re-reading [`PropertyFunction::modes`] from the relation on
/// every row would repeat host-code work — and an uncontained host call — for an answer
/// that cannot change within one invocation loop. [`eval_call_over`] reads it once,
/// contained, before the row loop starts. This is the same lattice rule
/// [`PropertyFunction::admits`] states; it is restated here rather than called because
/// the cached list, not a live relation reference, is what this check has to hand.
fn admit_mode_admitted(
    modes: &[BindingPattern],
    iri: &str,
    mode: BindingPattern,
    workspace: &crate::WorkspaceCapability,
) -> Result<(), EvalError> {
    if modes.iter().any(|declared| declared.subsumes(mode)) {
        return Ok(());
    }
    struct Modes<'a>(&'a [BindingPattern]);
    impl core::fmt::Display for Modes<'_> {
        fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            for (i, mode) in self.0.iter().enumerate() {
                if i != 0 {
                    out.write_str(", ")?;
                }
                core::fmt::Display::fmt(mode, out)?;
            }
            Ok(())
        }
    }
    Err(crate::error::NativeDiagnostic::error(
        crate::error::NativeDiagnosticKind::Function,
        format_args!(
            "property function <{iri}> cannot serve the invocation `{mode}`; it declares [{}] — a position the plan expected to be bound is unbound in this row",
            Modes(modes)
        ),
        workspace,
    ))
}
fn unbound_slot_admitted(iri: &str, workspace: &crate::WorkspaceCapability) -> EvalError {
    crate::error::NativeDiagnostic::error(
        crate::error::NativeDiagnosticKind::Internal,
        format_args!("property function <{iri}>: a unified row left an argument slot unbound"),
        workspace,
    )
}

/// The value of one argument position for this invocation, or `None` when the position
/// is free.
///
/// A quoted-triple argument is bound only when every component is: a partly-bound
/// triple term denotes no single value, so the position is free and the relation is
/// asked to produce one (which `unify_term` then matches structurally). The components
/// are built before the triple over a work list, so a term of any depth is built
/// without a machine-stack frame per level.
fn arg_value_admitted(
    arg: &Arg,
    seed: &[Option<crate::WorkspaceTerm>],
    workspace: &crate::WorkspaceCapability,
) -> Result<Option<crate::WorkspaceTerm>, EvalError> {
    /// One step of the build: value a position, or assemble a quoted triple from the
    /// three values built last — its object, its predicate, then its subject.
    enum Step<'a> {
        Value(&'a Arg),
        Assemble,
    }

    let mut built = crate::AdmittedVec::new(workspace);
    let mut pending = crate::AdmittedVec::new(workspace);
    pending.push(Step::Value(arg))?;
    while let Some(step) = pending.pop() {
        let value = match step {
            Step::Value(Arg::Constant(value)) => workspace.clone_term(value)?,
            Step::Value(Arg::Slot(slot)) => {
                let Some(value) = &seed[*slot] else {
                    return Ok(None);
                };
                workspace.clone_term(value)?
            }
            Step::Value(Arg::Triple(parts)) => {
                pending.push(Step::Assemble)?;
                pending.push(Step::Value(&parts[2]))?;
                pending.push(Step::Value(&parts[1]))?;
                pending.push(Step::Value(&parts[0]))?;
                continue;
            }
            Step::Assemble => {
                let o = built
                    .pop()
                    .expect("a quoted triple's object is valued before the triple is assembled");
                let p = built
                    .pop()
                    .expect("a quoted triple's predicate is valued before the triple is assembled");
                let s = built
                    .pop()
                    .expect("a quoted triple's subject is valued before the triple is assembled");
                crate::WorkspaceTerm::triple(s, p, o, workspace)?
            }
        };
        built.push(value)?;
    }
    Ok(built.pop())
}

#[cfg(test)]
fn arg_value(arg: &Arg, seed: &[Option<TermValue>]) -> Option<TermValue> {
    let workspace = crate::WorkspaceCapability::resident();
    let mut owned = crate::AdmittedVec::new(&workspace);
    for value in seed {
        owned
            .push(
                value
                    .as_ref()
                    .map(|v| workspace.clone_term(v).expect("resident term copy")),
            )
            .expect("resident seed buffer");
    }
    arg_value_admitted(arg, &owned, &workspace)
        .expect("resident argument build")
        .map(|value| value.into_resident().expect("resident argument owner"))
}

/// Match one emitted row against the call's argument positions, binding free slots and
/// comparing everything already fixed.
///
/// `false` means the row does not agree — with a constant, with a bound input, or with
/// an earlier occurrence of the same variable. `values` may have been partly written
/// when that happens; the caller discards it (it is re-seeded per row).
fn unify_row_admitted(
    args: &[Arg],
    emitted: &[TermValue],
    values: &mut [Option<crate::WorkspaceTerm>],
    workspace: &crate::WorkspaceCapability,
) -> Result<bool, EvalError> {
    for (arg, value) in args.iter().zip(emitted) {
        if !unify_term_admitted(arg, value, values, workspace)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// [`unify_row`] for one position, through quoted triples.
///
/// A quoted triple's components are matched subject, predicate, object, each whole
/// before the next, and the first disagreement ends the match: every slot bound before
/// it stays written, and none after it is touched. The positions still to be matched
/// are kept on a work list, so a term of any depth is matched without a machine-stack
/// frame per level.
fn unify_term_admitted(
    arg: &Arg,
    value: &TermValue,
    values: &mut [Option<crate::WorkspaceTerm>],
    workspace: &crate::WorkspaceCapability,
) -> Result<bool, EvalError> {
    let mut pending = crate::AdmittedVec::new(workspace);
    pending.push((arg, value))?;
    while let Some((arg, value)) = pending.pop() {
        match arg {
            Arg::Constant(constant) => {
                if !workspace.terms_equal(constant, value)? {
                    return Ok(false);
                }
            }
            Arg::Slot(slot) => match &values[*slot] {
                Some(existing) => {
                    if !workspace.terms_equal(existing, value)? {
                        return Ok(false);
                    }
                }
                None => values[*slot] = Some(workspace.clone_term(value)?),
            },
            Arg::Triple(parts) => match value {
                TermValue::Triple { s, p, o } => {
                    pending.push((&parts[2], o))?;
                    pending.push((&parts[1], p))?;
                    pending.push((&parts[0], s))?;
                }
                _ => return Ok(false),
            },
        }
    }
    Ok(true)
}

#[cfg(test)]
fn unify_row(args: &[Arg], emitted: &[TermValue], values: &mut [Option<TermValue>]) -> bool {
    let workspace = crate::WorkspaceCapability::resident();
    let mut owned = crate::AdmittedVec::new(&workspace);
    for value in values.iter_mut() {
        owned
            .push(value.take().map(crate::WorkspaceTerm::resident))
            .expect("resident unification buffer");
    }
    let result = unify_row_admitted(args, emitted, owned.as_mut_slice(), &workspace)
        .expect("resident unification");
    for (dst, value) in values.iter_mut().zip(owned) {
        *dst = value.map(|v| v.into_resident().expect("resident unified term"));
    }
    result
}
#[cfg(test)]
fn unify_term(arg: &Arg, value: &TermValue, values: &mut [Option<TermValue>]) -> bool {
    unify_row(
        std::slice::from_ref(arg),
        std::slice::from_ref(value),
        values,
    )
}

// ---------------------------------------------------------------------------
// One call, read on demand
// ---------------------------------------------------------------------------

/// A query that is exactly one property-function call, read one solution at a time as
/// its consumer asks, with the invocation held open between reads.
///
/// `eval_call_over` drains an invocation into a bag before the first row leaves it,
/// because a node of the algebra hands its parent a bag. A consumer that stops reading
/// as soon as it has what it needs — a fused top-`k`, whose stopping rank is not
/// knowable until it has stopped — pays for every row the bag held and it never read.
/// This is the same invocation, opened with the same arguments, the same declared-mode
/// admission and the same row ceiling the governed lane would give it, and pulled
/// through the same containment, width check and unification: a prefix of what it
/// yields is exactly a prefix of what that bag would have held, row for row. What it
/// changes is only *when* each row is produced — never which rows, and never their
/// order.
///
/// # A `FILTER` over the call is applied row by row
///
/// A `FILTER` between the call and the answer drops rows and never reorders them, so
/// it is read on demand too: each row the call yields is carried up through the
/// operators above it, innermost first, and a row a `FILTER` rejects is dropped there
/// and the next one pulled. The predicate is evaluated by the engine's own expression
/// evaluator (`crate::vm`, the one `FILTER` evaluation runs), over the names visible
/// at that `FILTER`, in a context configured as the materialised lane's is and reading
/// the instant the read opened as its `NOW()`. A `LIMIT` counts the rows that reach
/// it, so one below a `FILTER` counts rows the `FILTER` may still drop and one above it
/// counts only rows the `FILTER` kept — each exactly as the materialised lane slices
/// the bag beneath it. Only a `LIMIT` with no `FILTER` beneath it bounds how many rows
/// the relation must produce, so only such a `LIMIT` is ever offered to the relation
/// as its ceiling: offering one above a `FILTER` would licence the relation to stop
/// short of rows the `FILTER` was going to drop, and hand back a short answer as a
/// whole one.
///
/// # The witness is built when the read stops, and it pins the index
///
/// The governed lane records one witness entry per invocation: the generation read the
/// instant the cursor opened and the service level read when it ended. A read held
/// open across its consumer's decisions has two instants that matter — the open, whose
/// attestation the consumer is told before it pulls a row
/// ([`Self::opened`]), and the moment the consumer stops, however far it read. So
/// [`Self::settle`] builds the witness then: the generation pinned at open, the service
/// level read now, and — if the cursor now reports a different generation than it
/// opened on — that second generation too. A consumer reading the witness under the
/// sole-witness rule therefore sees an index that moved under the read as exactly what
/// it is, two generations for one invocation, and a service level that changed between
/// the announcement and the stop as a witness that disagrees with what it was told.
/// Nothing about the read is attested before it is known, and nothing known at the stop
/// is lost to the consumer having stopped early.
///
/// # What is not here
///
/// No governor. The lane this replaces declines every caller-settable ceiling
/// ([`QueryGovernors::UNBOUNDED`](crate::QueryGovernors)), so there is no budget a
/// charge could exhaust and no stop signal to poll; the relation's reported work is
/// summed in [`Self::work`] instead of being charged, which is the one use that lane
/// made of it.
pub struct CallCursor<'query> {
    /// The called relation's registered IRI, naming every contained host call.
    iri: String,
    /// The call's compiled positions, against an empty driving row.
    plan: CallPlan,
    /// The relation's declared arity, which every emitted row is checked against.
    declared: PfArity,
    /// The actual invocation's physical bound, including scoped unknown rows.
    physical_row_bound: u64,
    /// The open invocation.
    cursor: crate::WorkspaceCursor<'query>,
    /// What the invocation attested the instant it opened.
    opened: PfAttestation,
    /// Original whole-search declaration, independent of candidate membership.
    search: crate::RowEvidence,
    /// Original driving/source declaration applied to each emitted row.
    binding_evidence: crate::RowEvidence,
    /// Dictionary already admitted by an external scope, if any. Ordinary
    /// cursors retain no additional evidence owner.
    binding_owner: Option<crate::QueryEvidence>,
    native_evidence: bool,
    /// The projected variable names, in projection order.
    variables: Vec<String>,
    /// For each projected variable, the call slot it reads, or `None` for a projected
    /// variable the call never binds.
    columns: Vec<Option<usize>>,
    /// The per-row unification buffer, re-seeded (all free) before every row.
    values: crate::AdmittedVec<Option<crate::WorkspaceTerm>>,
    /// Every operator between the call and the answer that decides which of the call's
    /// rows reach the answer — each `LIMIT` and each `FILTER` — innermost first.
    stages: Vec<ReadStage>,
    /// What a `FILTER` stage evaluates in; `None` exactly when there is no `FILTER`.
    filtering: Option<FilterContext>,
    /// Scoped unknown rows remain enumerable beyond the established prefix.
    scoped: bool,
    /// Solutions yielded so far.
    yielded: usize,
    /// The work the relation has reported, summed over every pull.
    work: u64,
    /// Whether the invocation has ended — drained, or stopped at a `LIMIT`.
    ended: bool,
    // All cursor payloads above die before their original operation's owners.
    workspace: crate::WorkspaceCapability,
    _frame: crate::workspace::LexicalFrame,
}

/// One delivered property solution with its inseparable original declaration.
#[derive(Debug)]
pub struct EvidencedPropertyRow {
    /// Original projected cells in the call's declared column order.
    pub cells: Vec<Option<TermValue>>,
    /// Native query-owned evidence, independent of cells and producer rank.
    pub evidence: crate::RowEvidence,
}

/// One original delivered solution whose physical cells remain admitted.
#[derive(Debug)]
pub struct AdmittedPropertyRow {
    /// Original projected cells with their inseparable physical owners.
    pub cells: crate::AdmittedVec<Option<crate::WorkspaceTerm>>,
    /// Original native query-owned declaration, retained without reconstruction.
    pub evidence: crate::RowEvidence,
}

purrdf_hash::debug_non_exhaustive!(
    /// Names the relation and the read's position. A cursor is host code with no
    /// `Debug` of its own, so nothing past the counts is printed.
    CallCursor<'_> {
        iri,
        variables,
        yielded,
        ended
    }
);

/// One operator a row of an on-demand call read passes on its way to the answer.
enum ReadStage {
    /// A `LIMIT`: how many rows it passes, and how many have reached it so far.
    Limit {
        /// The `LIMIT`'s length.
        length: usize,
        /// The rows that have reached it and passed.
        passed: usize,
    },
    /// A `FILTER`: its predicate, over the names visible where it stands.
    Filter {
        /// The predicate, compiled from what the query wrote. It reaches no `EXISTS`:
        /// [`CallReadShape`] admits no predicate that does.
        program: crate::workspace::SharedWorkspace<crate::vm::ExprProgram>,
        /// The names visible to the predicate, in the order `slots` reads them.
        schema: VarSchema,
        /// For each name in `schema`, the call slot it reads, or `None` for a name
        /// no call variable reaches, which the predicate sees unbound.
        slots: Vec<Option<usize>>,
    },
}

impl ReadStage {
    /// Whether this stage passes no further row: a `LIMIT` that has passed its length.
    /// Every row the read could still yield must pass every stage, so one full `LIMIT`
    /// ends the read wherever it stands.
    const fn is_full(&self) -> bool {
        match self {
            Self::Limit { length, passed } => *passed >= *length,
            Self::Filter { .. } => false,
        }
    }
}

/// What a `FILTER` over an on-demand call read is evaluated in: the configuration the
/// engine gives every evaluation context it builds, the query's base IRI, and the
/// instant the read opened.
///
/// Held as values rather than as a context, because a context borrows the dataset and
/// a cursor outlives the call that opened it: a context is built from these per pull,
/// over the dataset the pull is given ([`CallCursor::next_row`]). The predicates this
/// is used for are the ones [`CallReadShape`] admits on demand — no `EXISTS`, no
/// custom function, no builtin that draws per-query state — so nothing a context
/// carries between rows of the materialised lane is observable to them except `NOW()`,
/// which is pinned here.
pub(crate) struct FilterContext {
    /// The engine's evaluation options.
    pub(crate) options: crate::eval::EvalOptions,
    /// The same native pattern law and bounds as the materialized query lane.
    pub(crate) xpath_regex: Option<crate::xpath_regex::Selection>,
    /// The request's choice of the language-string `=` extension
    /// ([`crate::QueryOptions::disjoint_language_strings`]).
    pub(crate) disjoint_language_strings: bool,
    /// The engine's standpoint predicate table, which `heldIn` reads.
    pub(crate) standpoint_predicates: Option<Arc<crate::eval::StandpointPredicates>>,
    /// The engine's loss vocabulary.
    pub(crate) loss_vocabulary: Option<Arc<crate::eval::LossVocabulary>>,
    /// The query's effective base IRI, which `IRI()` resolves against.
    pub(crate) base_iri: Option<purrdf_core::small::Shared<crate::eval::EffectiveBase>>,
    /// `NOW()`, read once, the instant the read opened.
    pub(crate) now: purrdf_xsd::XsdValue,
}

impl FilterContext {
    /// A context over `dataset` configured as the materialised lane configures its own.
    fn context<'d, D: DatasetView + Sync>(
        &self,
        dataset: &'d D,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<EvalCtx<'d, D>, EvalError> {
        // The seed is never read: the shape admits no predicate that reaches a
        // builtin drawing on it (`crate::parallel::function_is_builtin_stateful`).
        let mut ctx = EvalCtx::at_admitted(dataset, self.now.clone(), 0, workspace)?
            .with_eval_options(self.options)
            .with_disjoint_language_strings(self.disjoint_language_strings);
        ctx.xpath_regex = self.xpath_regex;
        if let Some(predicates) = &self.standpoint_predicates {
            ctx = ctx.with_shared_standpoint_predicates(Arc::clone(predicates));
        }
        if let Some(vocabulary) = &self.loss_vocabulary {
            ctx = ctx.with_shared_loss_vocabulary(Arc::clone(vocabulary));
        }
        ctx.base_iri.clone_from(&self.base_iri);
        Ok(ctx)
    }
}

/// Why a query is not what a question asked of it needs, in words that name the first
/// thing in the way.
///
/// Returned by [`CallReadShape`]'s questions. It is a description and never a verdict
/// on the query itself: every query refused here still evaluates, materialised, exactly
/// as it would have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallReadRefusal {
    issue: CallReadIssue,
}

impl CallReadRefusal {
    const fn new(issue: CallReadIssue) -> Self {
        Self { issue }
    }

    /// Retain the original read refusal and its buffers under the execution workspace.
    ///
    /// # Errors
    /// Return the original size, admission or allocation refusal.
    pub fn into_diagnostic_admitted(
        self,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<crate::RetainedDiagnostic, EvalError> {
        let mut frame = crate::workspace::LexicalFrame::new(workspace);
        let column = match &self.issue {
            CallReadIssue::Dropped { column, .. }
            | CallReadIssue::Lost { column, .. }
            | CallReadIssue::Unbound(column)
            | CallReadIssue::NoCall(column) => column.capacity(),
            CallReadIssue::Form(_) | CallReadIssue::Blocked(_) => 0,
        };
        frame.resize_live(column)?;
        crate::RetainedDiagnostic::from_native(self, |_| "native-sparql-query-eval", frame)
    }

    /// The refusal's sentence.
    #[must_use]
    pub fn reason(&self) -> String {
        self.issue.to_string()
    }
}

impl std::fmt::Display for CallReadRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.issue, f)
    }
}

impl std::error::Error for CallReadRefusal {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LostSource {
    operator: &'static str,
    detail: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CallReadIssue {
    Form(&'static str),

    Dropped {
        column: String,
        operator: LostSource,
    },
    Unbound(String),
    Lost {
        column: String,
        operator: LostSource,
    },
    NoCall(String),
    Blocked(Barrier),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Barrier {
    Dataset { default: usize, named: usize },
    NoProjection,
    Offset(usize),
    Node(&'static str),
    Filter(LostSource),
    Join(&'static str),
    Bind,
    Apply,
}

impl thin_rust_error::StructuredError for CallReadIssue {
    thin_rust_error::error_visit! {
        Form(form) => "call-read-form" {"form"=>Code(form)},
        Dropped {column,operator} => "call-read-dropped" {"column"=>Text(column),"operator"=>Code(operator.operator),"detail"=>Text(operator.detail)},
        Unbound(column) => "call-read-unbound" {"column"=>Text(column)},
        Lost {column,operator} => "call-read-lost" {"column"=>Text(column),"operator"=>Code(operator.operator),"detail"=>Text(operator.detail)},
        NoCall(column) => "call-read-no-call" {"column"=>Text(column)},
        Blocked(cause) => "call-read-blocked" {"cause"=>Record(cause)},
    }
}

impl thin_rust_error::StructuredError for Barrier {
    thin_rust_error::error_visit! {
        Dataset {default,named} => "call-read-dataset" {"default"=>Unsigned(*default as u128),"named"=>Unsigned(*named as u128)},
        NoProjection => "call-read-no-projection" {},
        Offset(start) => "call-read-offset" {"start"=>Unsigned(*start as u128)},
        Node(kind) => "call-read-node" {"kind"=>Code(kind)},
        Filter(reason) => "call-read-filter" {"reason"=>Code(reason.operator),"detail"=>Text(reason.detail)},
        Join(kind) => "call-read-join" {"kind"=>Code(kind)},
        Bind => "call-read-computed-bind" {},
        Apply => "call-read-contextual-application" {},
    }
}

impl std::fmt::Display for CallReadIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Form(_) => f.write_str(
                "an on-demand call read is a SELECT over the default dataset; this is not a SELECT",
            ),
            Self::Dropped { column, operator } => {
                write!(
                    f,
                    "its ?{column} column is bound by a call only beneath {}, which does not answer that call's values",
                    operator.detail
                )
            }
            Self::Unbound(column) => {
                write!(
                    f,
                    "no pattern of the query binds a ?{column} column in its answer"
                )
            }
            Self::Lost { column, operator } => {
                write!(
                    f,
                    "its ?{column} column can take a value no property-function call emitted, through {}",
                    operator.detail
                )
            }
            Self::NoCall(column) => {
                write!(
                    f,
                    "no property-function call binds its ?{column} column: every value it takes comes from a triple pattern, a path, VALUES or a SERVICE, none of which is a call that could be asked"
                )
            }
            Self::Blocked(cause) => cause.fmt(f),
        }
    }
}
impl std::fmt::Display for Barrier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut blocked = |node: &dyn std::fmt::Display| {
            write!(
                f,
                "an on-demand call read is one property-function call under projections, OFFSET-free LIMITs, variable-renaming BINDs and row-by-row FILTERs; this query has {node} there"
            )
        };
        match self {
            Self::Dataset {..}=>f.write_str("an on-demand call read is a SELECT over the default dataset; this is a query with a dataset clause"),
            Self::NoProjection=>blocked(&"no projection"),
            Self::Offset(_)=>blocked(&"an OFFSET"),
            Self::Node(kind)=>blocked(&format_args!("{} {kind} node",if matches!(*kind,"OrderBy"|"Unfold") {"an"}else{"a"})),
            Self::Filter(reason)=>blocked(&format_args!("a FILTER whose predicate {}",reason.detail)),
            Self::Join(kind)=>blocked(&format_args!("a join of the call with another pattern (a {kind} node)")),
            Self::Bind=>blocked(&"a computed BIND"),
            Self::Apply=>blocked(&"a contextual application"),
        }
    }
}

/// What a `SELECT` query's answer is drawn from, as far as its property-function calls
/// go: which of its calls every value of each projected column comes from, and whether
/// the whole query is one call a consumer can read one row per pull.
///
/// This is the **one** shape description behind every question a composition layer
/// asks of a query's calls, produced by one walk over the algebra.
/// [`PreparedQuery::is_call_read`](crate::PreparedQuery::is_call_read) asks it whether
/// the query can be read on demand,
/// [`NativeSparqlEngine::open_call_cursor`](crate::NativeSparqlEngine::open_call_cursor)
/// opens what it describes, and a layer that asks a column's call a second question —
/// the same invocation with that column's position bound — reads the call and the
/// variable here ([`Self::sources_of`]) rather than parsing the text a second way.
///
/// # Which calls a column's values come from
///
/// A column's sources are a set of **alternatives**, each a set of calls: in every
/// solution of the query that binds the column, there is an alternative every call of
/// which emitted the column's value for the variable the column is carried from. So a
/// term that some call of *each* alternative never emits there is a term the column
/// never holds — within one alternative any call's absence is proof, and the proof
/// must be had in every alternative. A column drawn from one call has one alternative
/// of one call; a `UNION` of two branches, each drawing it from a call, has two. The
/// walk derives this per node, and each rule is the node's own definition:
///
/// * a call is the one source of each of its variables;
/// * a join (`Join`, and the `Lateral` a triples block of calls plans into) merges two
///   sides whose shared variables must agree, so a variable one side binds in every
///   solution keeps that side's sources, and a variable both sides always bind keeps
///   both sides' together — one side's single alternative joined into each of the
///   other's, or, where both sides have several, the side with fewer, so a join never
///   multiplies the alternatives it is handed. A variable neither side always binds
///   takes its value from whichever side bound it, and keeps either side's
///   alternatives only where both sides have some;
/// * `FILTER`, `DISTINCT`, `REDUCED`, `ORDER BY`, `LIMIT` and `OFFSET` only drop,
///   merge or reorder the solutions beneath them, so they keep every source; so do
///   `GRAPH` (a relation is handed no graph, so the rows it emits do not depend on
///   the one in scope) and `UNFOLD` (each solution it emits extends one beneath it);
/// * `OPTIONAL` keeps its required side's sources for a variable that side always
///   binds, and its optional side's for a variable only that side binds; a variable
///   both sides can bind, where the required side does not always, can take a value
///   from either, and keeps both sides' alternatives where both have some;
/// * `MINUS` answers solutions of its left side only, so it keeps the left side's
///   sources and none of the subtracted side's;
/// * `UNION` answers solutions of either branch, so a variable both branches bind
///   keeps both branches' alternatives where each branch has some, and none where
///   either branch binds it from something that is not a call;
/// * a projection keeps the sources of the names it keeps, a renaming `BIND` or
///   `GROUP BY (?v AS ?w)` gives the new name its source's sources, and a `GROUP BY`
///   key keeps the sources of the variable it groups on;
/// * a computed `BIND`, `SELECT` expression or `GROUP BY` condition, an aggregate, a
///   `GRAPH` name, a triple pattern, a path, `VALUES` and `SERVICE` produce values no
///   call emitted, and give none.
///
/// A node that binds a variable its operand already binds **replaces** that
/// variable's sources rather than adding a second column beside them: the evaluator
/// overwrites the value, so the sources of what it overwrote say nothing about the
/// value the column now holds. The parser refuses every such rebinding a text can
/// write (`BIND`, a `SELECT` expression and a `GROUP BY` condition over an in-scope
/// variable are all syntax errors), and algebra built some other way is described
/// by what it evaluates to.
///
/// # What drives a call
///
/// Beside each source the shape names the pattern that **drives** it — built from the
/// patterns evaluated before the call whose rows feed its input positions — and the
/// call variables it binds ([`ColumnSource::driving_pattern`],
/// [`ColumnSource::driven_variables`]). Asking the call the same question with its
/// column bound needs them: a needle read out of the data is a position the call
/// cannot be invoked without. The pattern is *implied* by the text: every solution
/// of the text, restricted to the call's driven variables, is a solution of it
/// restricted to them — see [`ColumnSource::driving_pattern`] for the rule and its
/// proof.
///
/// # Which queries read on demand
///
/// One call under nothing but operators that map the call's `i`-th row to at most one
/// answer row without reordering: projections, `LIMIT`s with no `OFFSET`, `BIND`s that
/// rename a variable, and `FILTER`s whose predicate the on-demand read can evaluate row
/// by row — one that embeds no `EXISTS`, calls no custom function and reaches no
/// builtin that draws per-query state (`RAND`, `UUID`, `STRUUID`, `BNODE`, the list
/// constructors). A read that reaches the call without passing a projection is refused
/// too, because a `SELECT` always has one and a pattern without it names no columns to
/// read.
///
/// A question about the algebra alone. It opens nothing, resolves no relation and
/// reads no registry, so a shape says what the query *can* be asked; the open itself
/// still makes every refusal the governed lane would.
#[derive(Clone, Debug)]
pub struct CallReadShape<'q> {
    /// Every call of the query's pattern outside an `EXISTS` or a `SERVICE`, in walk
    /// order.
    calls: Vec<&'q PropertyFunctionCall>,
    /// For each call of [`Self::calls`], the patterns evaluated before it whose rows
    /// the call is invoked with (see [`CallContext`]).
    contexts: Vec<CallContext<'q>>,
    /// The query's dataset clause, which every pattern of a context is read under.
    dataset: &'q QueryDataset,
    /// The root pattern's variables, with the calls each one's values come from.
    columns: Vec<Provenance<'q>>,
    /// Variables a node dropped from the solutions while a call bound them, beside the
    /// operator that dropped them — so a column no call reaches names why.
    dropped: Vec<(Variable, LostSource)>,
    /// The one call and its operators, or why the query is not that.
    read: Result<OneCall<'q>, Barrier>,
}

/// One variable of a subtree's solutions, as [`CallReadShape`]'s walk derives it.
#[derive(Clone, Debug)]
struct Provenance<'q> {
    /// The variable.
    name: Variable,
    /// Whether every solution of the subtree binds it.
    always: bool,
    /// The alternatives its values were emitted by (see [`CallReadShape`]): in every
    /// solution binding it, every call of at least one alternative emitted its value.
    /// Each call is an index into [`CallReadShape::calls`] beside the call variable
    /// that carries it. Empty when no call is a source; no alternative is empty.
    sources: Vec<Alternative<'q>>,
    /// The operator that let it take a value no source emitted, where a call bound it
    /// below that operator.
    lost: Option<LostSource>,
}

/// One alternative of a column's sources: calls, each beside the call variable that
/// carries the column, every one of which emitted the column's value.
type Alternative<'q> = Vec<(usize, &'q Variable)>;

/// One call a column's values were emitted by, as [`CallReadShape::sources_of`] names
/// it: the call, the call variable that carries the column, and what drives the call.
#[derive(Clone, Debug)]
pub struct ColumnSource<'q> {
    call: &'q PropertyFunctionCall,
    variable: &'q Variable,
    driving: Option<GraphPattern>,
    driven: Vec<&'q Variable>,
    dataset: &'q QueryDataset,
}

impl<'q> ColumnSource<'q> {
    /// The call.
    #[must_use]
    pub const fn call(&self) -> &'q PropertyFunctionCall {
        self.call
    }

    /// The call variable whose values the column carries.
    #[must_use]
    pub const fn variable(&self) -> &'q Variable {
        self.variable
    }

    /// The pattern whose rows bind the call's other variables
    /// ([`Self::driven_variables`]) as the query's invocations of it are driven, or
    /// `None` for a call whose other positions nothing before it binds. It is read
    /// under the query's dataset clause ([`Self::dataset`]).
    ///
    /// # The rule
    ///
    /// The pattern is **implied by the text**: every solution the query evaluates the
    /// call in, restricted to the driven variables, is a solution of this pattern
    /// restricted to them. So the bindings it yields for the driven variables are a
    /// superset of those the query invokes the call with — never a subset, which
    /// would let a lookup built on it miss an invocation that names a candidate.
    ///
    /// The patterns the call is evaluated after are the left operands of the
    /// `Lateral`s above it, up to the nearest sub-`SELECT` — its **scope** — and,
    /// through the variables that sub-`SELECT` projects, the scopes around it (see
    /// *Across a sub-`SELECT`* below). Each left operand is one **frame**, and a frame
    /// is evaluated with the rows of every frame above it in hand — injected into it,
    /// as a `LATERAL` does. A frame is read as the conjuncts of its own join spine,
    /// and only those:
    ///
    /// * a `Join`'s two operands are evaluated each on its own, under whatever the
    ///   enclosing frames injected, and a solution of the join restricts to a solution
    ///   of each — so each operand is a conjunct, and a basic graph pattern's triples
    ///   are conjuncts one by one for the same reason;
    /// * a `Lateral` whose right operand is a call is a join of its left operand with
    ///   the call driven by it: the left operand's conjuncts are conjuncts, and so is
    ///   the call — kept, it is re-attached through a `Lateral`, so it is driven again
    ///   by the conjuncts before it;
    /// * a `Lateral` whose right operand is **not** a call is one conjunct, kept
    ///   whole, exactly as written. Its right operand is evaluated with each of its
    ///   left operand's rows in hand — a `FILTER` comparing against a variable of the
    ///   left, an `EXISTS` correlated through one, a `VALUES` row the left then picks
    ///   from — so read on its own it answers a different relation, one that need not
    ///   contain the rows the text reads. It is never split;
    /// * every other node — a `FILTER`, an `OPTIONAL`, a `UNION`, a `MINUS`, a
    ///   sub-`SELECT`, `VALUES`, a `BIND`, a path, a `SERVICE` — is one conjunct,
    ///   kept whole.
    ///
    /// A conjunct under a `GRAPH` inside the frame is wrapped in that `GRAPH`, so it
    /// reads the graph the text reads it in.
    ///
    /// # Which conjuncts are kept
    ///
    /// Starting from the call's variables other than the column's, a conjunct any of
    /// whose bound variables is reached is kept, and its bound variables — the
    /// column's excepted — are reached in turn: the kept set is closed under sharing
    /// a variable, so each variable it binds is bound, in the text, by kept
    /// conjuncts alone. A conjunct of a later frame is evaluated with the rows of
    /// earlier frames injected, so every earlier conjunct binding a variable it
    /// **mentions** — anywhere, a `FILTER` or an `EXISTS` included — is kept too, and
    /// the frames are re-attached through `Lateral`s in their order: the kept
    /// conjuncts of a later frame see the values the text injects into them for
    /// every variable they mention, bound or unbound exactly as in the text, and a
    /// value they do not mention cannot change their rows.
    ///
    /// No conjunct is left out for mentioning a variable injected into its scope from
    /// outside it: every such injection is reproduced (below), so a kept conjunct is
    /// evaluated in the rebuilt pattern with exactly the values the text evaluates it
    /// with. That holds for any conjunct — not only a triple, whose rows only shrink
    /// as a variable is bound and which read with the variable free would merely
    /// widen, but a `FILTER`, an `EXISTS`, a `MINUS` or a path with a zero-length
    /// step, whose rows read with the variable free need not hold the text's at all.
    ///
    /// # Across a sub-`SELECT`
    ///
    /// A sub-`SELECT` is evaluated with the row of the frames around it injected for
    /// exactly the variables it projects — a variable it does not project is another
    /// variable inside it, which is also how the planner reads it. So a scope is joined
    /// to the scope around it through its **carried** variables only: the ones its
    /// sub-`SELECT` projects that the frames around it bind, or that are carried into
    /// their own scope in turn. Where the call writes a carried variable, or a kept
    /// conjunct mentions one, the pattern driving the carried variables it needs is
    /// built in the scope around by this same rule, projected to them, and placed
    /// before the scope's own pattern through a `Lateral`:
    ///
    /// ```text
    /// { SELECT carried… WHERE { the scope around's pattern } } LATERAL { this scope's }
    /// ```
    ///
    /// The projection keeps the carried variables the only ones injected: this
    /// scope's own variables of the same names stay its own, as in the text. And by
    /// the rule applied to the scope around, every row the text injects, restricted
    /// to the carried variables, is a row of the projected pattern, which the
    /// `Lateral` injects as the text injects it.
    ///
    /// A `GRAPH ?g` around a sub-`SELECT` that does not project `?g` evaluates it in
    /// each named graph, and inside it `?g` is another variable. So the conjuncts
    /// inside are wrapped in `GRAPH ?g′` instead, `?g′` a variable the query writes
    /// nowhere: that reads them in every named graph, of which the text's graph is
    /// one, so what it answers holds what the text's graph answers, whatever the
    /// conjunct.
    ///
    /// # Why the result is implied
    ///
    /// For a solution the text evaluates the call in: each kept conjunct's part of
    /// it is a solution of that conjunct, evaluated with the values the rebuilt
    /// pattern injects into it — the text's own, or under a renamed `GRAPH` one
    /// member of a union holding them; the parts agree where they overlap, so their
    /// union is a solution of the rebuilt pattern; and on the driven variables —
    /// bound, in the text, by kept conjuncts or carried into the scope by the
    /// projected pattern — it agrees with the text's solution. Leaving a conjunct out
    /// only removes a constraint, which widens that set.
    #[must_use]
    pub const fn driving_pattern(&self) -> Option<&GraphPattern> {
        self.driving.as_ref()
    }

    /// The dataset clause of the query the call was read from — the dataset
    /// [`Self::driving_pattern`] must be read under to answer what the text reads.
    #[must_use]
    pub const fn dataset(&self) -> &'q QueryDataset {
        self.dataset
    }

    /// The call's variables, other than [`Self::variable`], that
    /// [`Self::driving_pattern`] binds, in the order the call first writes them.
    #[must_use]
    pub fn driven_variables(&self) -> &[&'q Variable] {
        &self.driven
    }
}

/// One call under the operators a read on demand passes rows through.
#[derive(Clone, Debug)]
pub(crate) struct OneCall<'q> {
    /// The call.
    call: &'q PropertyFunctionCall,
    /// The operators above it, innermost first.
    operators: Vec<&'q GraphPattern>,
}

impl<'q> CallReadShape<'q> {
    /// The shape of `query`, or a refusal naming a form other than `SELECT`.
    ///
    /// # Errors
    ///
    /// [`CallReadRefusal`] for an `ASK`, `CONSTRUCT` or `DESCRIBE`.
    pub fn of(query: &'q Query) -> Result<Self, CallReadRefusal> {
        let Query::Select {
            pattern, dataset, ..
        } = query
        else {
            let form = match query {
                Query::Ask { .. } => "ask",
                Query::Describe { .. } => "describe",
                Query::Construct { .. } => "construct",
                Query::Select { .. } => unreachable!("a SELECT passed the form check"),
            };
            return Err(CallReadRefusal::new(CallReadIssue::Form(form)));
        };
        let mut walk = ShapeWalk::over(pattern);
        let (columns, read) = walk.walk(pattern);
        let read = if !dataset.default.is_empty() || !dataset.named.is_empty() {
            Err(Barrier::Dataset {
                default: dataset.default.len(),
                named: dataset.named.len(),
            })
        } else {
            read.and_then(|read| {
                if read
                    .operators
                    .iter()
                    .any(|operator| operator.projected_names().is_some())
                {
                    Ok(read)
                } else {
                    Err(Barrier::NoProjection)
                }
            })
        };
        Ok(Self {
            calls: walk.calls,
            contexts: walk.contexts,
            dataset,
            columns,
            dropped: walk.dropped,
            read,
        })
    }

    /// Every call of the query's pattern, in the order the walk met them — the calls a
    /// column's sources are drawn from. A call inside an `EXISTS` or a `SERVICE` is
    /// not one: the walk reads the pattern, not the expressions over it, and a
    /// `SERVICE` is answered by another engine.
    #[must_use]
    pub fn calls(&self) -> &[&'q PropertyFunctionCall] {
        &self.calls
    }

    /// The alternatives the values of the projected column `column` were emitted by
    /// (see the type's docs): each a set of calls, each call beside the call variable
    /// that carries it to the column — through every renaming the query wrote — and
    /// the patterns that drive it. Alternatives are in walk order, and the calls of
    /// one in the order [`Self::calls`] lists them.
    ///
    /// The alternatives together are a proof of absence: a term that, in every
    /// alternative, some call never emits for its variable is a term the column never
    /// holds. A column drawn from calls without a `UNION` or `OPTIONAL` choosing
    /// between them has exactly one alternative, and then any one of its calls is
    /// proof on its own.
    ///
    /// # Errors
    ///
    /// [`CallReadRefusal`] when the query projects no such column, or when no call is a
    /// source of it — naming the operator that lets it take a value no call emitted
    /// where one is to blame, and otherwise saying that nothing binding it is a call.
    pub fn sources_of(&self, column: &str) -> Result<Vec<Vec<ColumnSource<'q>>>, CallReadRefusal> {
        let Some(provenance) = self
            .columns
            .iter()
            .find(|provenance| provenance.name.as_str() == column)
        else {
            let issue = match self
                .dropped
                .iter()
                .find(|(name, _)| name.as_str() == column)
            {
                Some((_, operator)) => CallReadIssue::Dropped {
                    column: column.to_owned(),
                    operator: *operator,
                },
                None => CallReadIssue::Unbound(column.to_owned()),
            };
            return Err(CallReadRefusal::new(issue));
        };
        if provenance.sources.is_empty() {
            let issue = match provenance.lost {
                Some(operator) => CallReadIssue::Lost {
                    column: column.to_owned(),
                    operator,
                },
                None => CallReadIssue::NoCall(column.to_owned()),
            };
            return Err(CallReadRefusal::new(issue));
        }
        Ok(provenance
            .sources
            .iter()
            .map(|alternative| {
                alternative
                    .iter()
                    .map(|&(call, variable)| self.source(call, variable))
                    .collect()
            })
            .collect())
    }

    /// Whether the query is one call a consumer can read one row per pull — or the
    /// refusal naming the first thing in the way, from the root down.
    ///
    /// # Errors
    ///
    /// [`CallReadRefusal`] naming a dataset clause, a node between the root and the
    /// call that is not one of the operators a read on demand passes rows through
    /// (see the type's docs), a `FILTER` whose predicate cannot be evaluated row by row,
    /// or a call reached without a projection.
    pub fn read_on_demand(&self) -> Result<(), CallReadRefusal> {
        self.one_call().map(|_| ())
    }

    pub(crate) fn one_call(&self) -> Result<&OneCall<'q>, CallReadRefusal> {
        self.read
            .as_ref()
            .map_err(|reason| CallReadRefusal::new(CallReadIssue::Blocked(*reason)))
    }

    /// The `index`-th call as the source of a column carried by its `variable`, with
    /// the pattern that drives it — built by the rule
    /// [`ColumnSource::driving_pattern`] states and proves.
    fn source(&self, index: usize, variable: &'q Variable) -> ColumnSource<'q> {
        let call = self.calls[index];
        let mut call_vars = Vec::new();
        for term in call.subject_args.iter().chain(&call.object_args) {
            call_variables(term, &mut call_vars);
        }
        let seed: Vec<Variable> = call_vars
            .iter()
            .map(|(name, _)| (*name).clone())
            .filter(|name| name != variable)
            .collect();
        let (driving, binds) = self.contexts[index].driving(&seed, Some(variable));
        let driven = call_vars
            .iter()
            .map(|(name, _)| *name)
            .filter(|name| *name != variable && binds.contains(name))
            .collect();
        ColumnSource {
            call,
            variable,
            driving,
            driven,
            dataset: self.dataset,
        }
    }
}

/// The patterns a call is evaluated after, as [`ShapeWalk`] gathers them: the left
/// operands of the `Lateral`s above it, up to the nearest sub-`SELECT` — one
/// **scope** — each one **frame**, cut into its atoms (see [`lateral_atoms`]); and the
/// scope around that sub-`SELECT`, through the variables it carries in.
#[derive(Clone, Debug, Default)]
struct CallContext<'q> {
    /// The atoms, in evaluation order: every atom of an outer frame before every atom
    /// of a frame inside its right operand.
    atoms: Vec<ContextAtom<'q>>,
    /// The scope around the nearest sub-`SELECT` above, where its frames inject a
    /// variable that sub-`SELECT` projects.
    enclosing: Option<Box<Enclosing<'q>>>,
}

/// The scope around a sub-`SELECT`, as its frames inject into it.
#[derive(Clone, Debug)]
struct Enclosing<'q> {
    /// The frames around the sub-`SELECT`, in their own scope.
    context: CallContext<'q>,
    /// The variables injected into the sub-`SELECT`: the ones it projects that the
    /// frames around it bind or that are carried into their own scope — never empty.
    carried: Vec<Variable>,
}

/// One atom of a [`CallContext`].
#[derive(Clone, Debug)]
struct ContextAtom<'q> {
    /// The atom as the text writes it.
    pattern: &'q GraphPattern,
    /// The names of the `GRAPH`s around it, outermost first — a variable a
    /// sub-`SELECT` between it and its `GRAPH` does not project already renamed
    /// (see [`ShapeWalk::fresh`]).
    graphs: Vec<NamedNodePattern>,
    /// Its frame: the depth of the `Lateral` whose left operand it is in, counted from
    /// the outermost frame of its sub-`SELECT`.
    frame: usize,
    /// Whether it is a call a `Lateral` of its frame drives.
    call: bool,
}

/// One conjunct of a [`CallContext`]: an atom, or one triple of a basic graph pattern
/// atom.
struct Conjunct {
    /// The atom it is drawn from, an index into [`CallContext::atoms`].
    atom: usize,
    /// The triple it is, where the atom is a basic graph pattern.
    triple: Option<usize>,
    /// Its frame and whether it is a driven call, as its atom's.
    frame: usize,
    call: bool,
    /// The variables its solutions can bind.
    binds: Vec<Variable>,
    /// Every variable it mentions, anywhere — each one a value injected into it
    /// changes its rows through.
    mentions: crate::DetHashSet<Variable>,
}

impl Conjunct {
    /// Whether `self` is evaluated before `later` with its rows injected into it:
    /// every conjunct of an outer frame is, into each of an inner one; and within one
    /// frame, the conjuncts before a driven call are, into that call.
    fn precedes(&self, later: &Self) -> bool {
        self.frame < later.frame
            || (later.call && self.frame == later.frame && self.atom < later.atom)
    }
}

impl CallContext<'_> {
    /// The variables carried into this scope from the scope around it.
    fn carried(&self) -> &[Variable] {
        self.enclosing
            .as_ref()
            .map_or(&[], |enclosing| enclosing.carried.as_slice())
    }

    /// The pattern driving `seed` in this scope, by the rule
    /// [`ColumnSource::driving_pattern`] states and proves, beside every variable it
    /// binds. `column` — the variable carrying the column, in the call's own scope —
    /// is never followed.
    fn driving(
        &self,
        seed: &[Variable],
        column: Option<&Variable>,
    ) -> (Option<GraphPattern>, Vec<Variable>) {
        let conjuncts = self.conjuncts();
        let mut reached: Vec<Variable> = seed
            .iter()
            .filter(|name| Some(*name) != column)
            .cloned()
            .collect();
        let mut kept = vec![false; conjuncts.len()];
        let reach = |conjunct: &Conjunct, reached: &mut Vec<Variable>| {
            for name in &conjunct.binds {
                if Some(name) != column && !reached.contains(name) {
                    reached.push(name.clone());
                }
            }
        };
        loop {
            let mut changed = false;
            for at in 0..conjuncts.len() {
                if kept[at]
                    || !conjuncts[at]
                        .binds
                        .iter()
                        .any(|name| reached.contains(name))
                {
                    continue;
                }
                kept[at] = true;
                changed = true;
                reach(&conjuncts[at], &mut reached);
            }
            // A kept conjunct of a later frame is evaluated with what earlier frames
            // bind injected into it, so each earlier conjunct binding a variable it
            // mentions is kept beside it.
            for at in 0..conjuncts.len() {
                if !kept[at] {
                    continue;
                }
                for before in 0..at {
                    if kept[before]
                        || !conjuncts[before].precedes(&conjuncts[at])
                        || !conjuncts[before]
                            .binds
                            .iter()
                            .any(|name| conjuncts[at].mentions.contains(name))
                    {
                        continue;
                    }
                    kept[before] = true;
                    changed = true;
                    reach(&conjuncts[before], &mut reached);
                }
            }
            if !changed {
                break;
            }
        }
        let mut pattern = self.rebuilt(&conjuncts, &kept);
        let mut binds: Vec<Variable> = Vec::new();
        for (conjunct, _) in conjuncts.iter().zip(&kept).filter(|(_, kept)| **kept) {
            for name in &conjunct.binds {
                if !binds.contains(name) {
                    binds.push(name.clone());
                }
            }
        }
        // The carried variables this scope reads — ones the seed asks for or a kept
        // conjunct mentions — driven in the scope around, projected to them, and
        // injected before this scope's own pattern, as the text injects them.
        if let Some(enclosing) = &self.enclosing {
            let needed: Vec<Variable> = enclosing
                .carried
                .iter()
                .filter(|name| {
                    seed.contains(name)
                        || conjuncts
                            .iter()
                            .zip(&kept)
                            .any(|(conjunct, kept)| *kept && conjunct.mentions.contains(*name))
                })
                .cloned()
                .collect();
            if !needed.is_empty() {
                let (around, around_binds) = enclosing.context.driving(&needed, None);
                let projected: Vec<Variable> = needed
                    .into_iter()
                    .filter(|name| around_binds.contains(name))
                    .collect();
                if let Some(around) = around
                    && !projected.is_empty()
                {
                    let around = GraphPattern::Project {
                        inner: Child::new(around),
                        variables: projected.clone(),
                    };
                    pattern = Some(match pattern {
                        None => around,
                        Some(inner) => GraphPattern::Lateral {
                            left: Child::new(around),
                            right: Child::new(inner),
                        },
                    });
                    for name in projected {
                        if !binds.contains(&name) {
                            binds.push(name);
                        }
                    }
                }
            }
        }
        (pattern, binds)
    }
    /// The context's conjuncts, in order.
    fn conjuncts(&self) -> Vec<Conjunct> {
        let mut out = Vec::new();
        for (at, atom) in self.atoms.iter().enumerate() {
            let mut push = |triple: Option<usize>, pattern: GraphPattern| {
                let wrapped = in_graphs(pattern, &atom.graphs);
                let mut mentions = crate::DetHashSet::default();
                crate::expr::pattern_all_vars(&wrapped, &mut mentions);
                out.push(Conjunct {
                    atom: at,
                    triple,
                    frame: atom.frame,
                    call: atom.call,
                    binds: crate::eval::syntactic_schema(&wrapped).vars().to_vec(),
                    mentions,
                });
            };
            match atom.pattern {
                GraphPattern::Bgp { patterns } => {
                    for (triple, pattern) in patterns.iter().enumerate() {
                        push(
                            Some(triple),
                            GraphPattern::Bgp {
                                patterns: vec![pattern.clone()],
                            },
                        );
                    }
                }
                pattern => push(None, pattern.clone()),
            }
        }
        out
    }

    /// The variables the atoms can bind — what a `Lateral` above a sub-`SELECT` may
    /// inject into it.
    fn bound(&self) -> Vec<Variable> {
        let mut out: Vec<Variable> = Vec::new();
        for atom in &self.atoms {
            let wrapped = in_graphs(atom.pattern.clone(), &atom.graphs);
            for name in crate::eval::syntactic_schema(&wrapped).vars() {
                if !out.contains(name) {
                    out.push(name.clone());
                }
            }
        }
        out
    }

    /// The kept conjuncts, rebuilt as the text evaluates them: within a frame, a
    /// driven call re-attached through a `Lateral` and anything else through a
    /// `Join`, each in its `GRAPH`s, the kept triples of one basic graph pattern as
    /// one pattern in their written order; and each frame attached through a
    /// `Lateral` to the frames before it, which it is evaluated with.
    fn rebuilt(&self, conjuncts: &[Conjunct], kept: &[bool]) -> Option<GraphPattern> {
        let mut frames: Option<GraphPattern> = None;
        let mut current: Option<(usize, GraphPattern)> = None;
        for (at, atom) in self.atoms.iter().enumerate() {
            let chosen: Vec<&Conjunct> = conjuncts
                .iter()
                .zip(kept)
                .filter(|(conjunct, kept)| **kept && conjunct.atom == at)
                .map(|(conjunct, _)| conjunct)
                .collect();
            if chosen.is_empty() {
                continue;
            }
            let pattern = match atom.pattern {
                GraphPattern::Bgp { patterns } => GraphPattern::Bgp {
                    patterns: chosen
                        .iter()
                        .filter_map(|conjunct| conjunct.triple)
                        .map(|triple| patterns[triple].clone())
                        .collect(),
                },
                pattern => pattern.clone(),
            };
            let pattern = in_graphs(pattern, &atom.graphs);
            current = Some(match current.take() {
                Some((frame, left)) if frame == atom.frame => (
                    frame,
                    if atom.call {
                        GraphPattern::Lateral {
                            left: Child::new(left),
                            right: Child::new(pattern),
                        }
                    } else {
                        GraphPattern::Join {
                            left: Child::new(left),
                            right: Child::new(pattern),
                        }
                    },
                ),
                finished => {
                    if let Some((_, finished)) = finished {
                        frames = Some(attach_frame(frames, finished));
                    }
                    (atom.frame, pattern)
                }
            });
        }
        if let Some((_, finished)) = current {
            frames = Some(attach_frame(frames, finished));
        }
        frames
    }
}

/// `frame` attached to the frames before it: through a `Lateral`, which evaluates it
/// with their rows in hand, as the text does.
fn attach_frame(before: Option<GraphPattern>, frame: GraphPattern) -> GraphPattern {
    match before {
        None => frame,
        Some(before) => GraphPattern::Lateral {
            left: Child::new(before),
            right: Child::new(frame),
        },
    }
}

/// `pattern` inside the `GRAPH`s named by `graphs`, outermost first.
fn in_graphs(pattern: GraphPattern, graphs: &[NamedNodePattern]) -> GraphPattern {
    graphs
        .iter()
        .rev()
        .fold(pattern, |inner, name| GraphPattern::Graph {
            name: name.clone(),
            inner: Child::new(inner),
        })
}

/// The walk behind [`CallReadShape::of`]: the calls it met, in order, and the variables
/// a node dropped while a call bound them.
#[derive(Default)]
struct ShapeWalk<'q> {
    /// Every call of the pattern outside an `EXISTS` or a `SERVICE`, in walk order.
    calls: Vec<&'q PropertyFunctionCall>,
    /// Each call's context, parallel to [`Self::calls`].
    contexts: Vec<CallContext<'q>>,
    /// The context of the node being walked — the rows a call here is invoked with,
    /// exactly as the planner hands them to it.
    context: CallContext<'q>,
    /// The frame the next `Lateral`'s left operand opens: how many `Lateral`s above
    /// the node being walked, up to the nearest sub-`SELECT`, it is inside the right
    /// operand of.
    frame: usize,
    /// The names of the `GRAPH`s around the node being walked, outermost first, a
    /// variable a sub-`SELECT` between does not project renamed (see [`Self::fresh`]).
    graphs: Vec<NamedNodePattern>,
    /// Variables dropped beneath an operator that does not answer them.
    dropped: Vec<(Variable, LostSource)>,
    /// Every variable the query writes, and every one [`Self::fresh`] minted.
    taken: crate::DetHashSet<Variable>,
}

impl<'q> ShapeWalk<'q> {
    /// A walk over `pattern`, the root of the query.
    fn over(pattern: &GraphPattern) -> Self {
        let mut taken = crate::DetHashSet::default();
        crate::expr::pattern_all_vars(pattern, &mut taken);
        Self {
            taken,
            ..Self::default()
        }
    }

    /// A variable named after `name` that the query writes nowhere and no earlier
    /// call minted: the name a `GRAPH` variable is read under inside a sub-`SELECT`
    /// that does not project it, where the variable of that name is another one.
    fn fresh(&mut self, name: &Variable) -> Variable {
        let mut suffix = 0_usize;
        loop {
            let candidate = Variable::new(format!("{}_{suffix}", name.as_str()));
            if !self.taken.contains(&candidate) {
                self.taken.insert(candidate.clone());
                return candidate;
            }
            suffix += 1;
        }
    }

    /// Walk `pattern`: its variables' sources, and the one call it is with the
    /// operators above it — or the refusal naming the outermost node in the way.
    ///
    /// The walk keeps its own stack of frames — the nodes still to be entered and the
    /// nodes whose operands are being walked — and a stack of the operands' results, so
    /// a pattern of any depth is walked without a machine-stack frame per level. A
    /// node's operands are walked left to right, each whole before the next, and every
    /// call is met, every variable minted and every dropped column recorded in that
    /// order; a node's own state (the context and frame a sub-`SELECT` opens, the
    /// `GRAPH` around an operand, the atoms a `LATERAL`'s left operand adds) is set
    /// when the node is entered and put back when its operands are done.
    #[allow(
        clippy::too_many_lines,
        reason = "one arm per algebra node, each the node's own rule; split, the rules \
                  would be read in two places"
    )]
    fn walk(
        &mut self,
        pattern: &'q GraphPattern,
    ) -> (Vec<Provenance<'q>>, Result<OneCall<'q>, Barrier>) {
        let mut frames: Vec<WalkFrame<'q>> = vec![WalkFrame::Enter(pattern)];
        let mut results: Vec<Walked<'q>> = Vec::new();
        while let Some(frame) = frames.pop() {
            match frame {
                WalkFrame::Enter(pattern) => self.enter(pattern, &mut frames, &mut results),
                WalkFrame::Resume(resume) => self.resume(resume, &mut frames, &mut results),
            }
        }
        results
            .pop()
            .expect("the root node is walked to exactly one result")
    }

    /// Enter `pattern`: a leaf is answered at once; a node with operands sets its own
    /// state, pushes the frame that finishes it and then its operands, the first
    /// operand on top.
    fn enter(
        &mut self,
        pattern: &'q GraphPattern,
        frames: &mut Vec<WalkFrame<'q>>,
        results: &mut Vec<Walked<'q>>,
    ) {
        match pattern {
            GraphPattern::PropertyFunction(call) => {
                let index = self.calls.len();
                self.calls.push(call);
                self.contexts.push(self.context.clone());
                let mut visible = Vec::new();
                for term in call.subject_args.iter().chain(&call.object_args) {
                    call_variables(term, &mut visible);
                }
                let columns = visible
                    .into_iter()
                    .map(|(variable, _)| Provenance {
                        name: variable.clone(),
                        always: true,
                        sources: vec![vec![(index, variable)]],
                        lost: None,
                    })
                    .collect();
                results.push((
                    columns,
                    Ok(OneCall {
                        call,
                        operators: Vec::new(),
                    }),
                ));
            }
            GraphPattern::Project { inner, .. } | GraphPattern::ProjectStar { inner, .. } => {
                let variables = pattern.projected_names().expect("projection names");
                // A sub-`SELECT` is its own scope: the frames around it inject into it
                // only the variables it projects, which is how the planner reads it
                // too. Those it carries in from the scope around, which a call inside
                // is driven through (see `ColumnSource::driving_pattern`).
                let mut carried: Vec<Variable> = Vec::new();
                for name in self
                    .context
                    .bound()
                    .into_iter()
                    .chain(self.context.carried().iter().cloned())
                {
                    if variables.contains(&name) && !carried.contains(&name) {
                        carried.push(name);
                    }
                }
                let enclosing = (!carried.is_empty()).then(|| {
                    Box::new(Enclosing {
                        context: self.context.clone(),
                        carried,
                    })
                });
                let outer = std::mem::replace(
                    &mut self.context,
                    CallContext {
                        atoms: Vec::new(),
                        enclosing,
                    },
                );
                // A `GRAPH` variable it does not project is another variable inside
                // it: the `GRAPH` is read under a name the query writes nowhere.
                let outer_graphs = self.graphs.clone();
                for at in 0..self.graphs.len() {
                    if let NamedNodePattern::Variable(name) = &self.graphs[at]
                        && !variables.contains(name)
                    {
                        let name = name.clone();
                        let renamed = self.fresh(&name);
                        self.graphs[at] = NamedNodePattern::Variable(renamed);
                    }
                }
                let outer_frame = std::mem::take(&mut self.frame);
                frames.push(WalkFrame::Resume(Resume::Project {
                    pattern,
                    variables,
                    outer,
                    outer_frame,
                    outer_graphs,
                }));
                frames.push(WalkFrame::Enter(inner));
            }
            GraphPattern::Slice { inner, start, .. } => {
                frames.push(WalkFrame::Resume(Resume::Slice {
                    pattern,
                    start: *start,
                }));
                frames.push(WalkFrame::Enter(inner));
            }
            GraphPattern::Filter { inner, expr } => {
                frames.push(WalkFrame::Resume(Resume::Filter { pattern, expr }));
                frames.push(WalkFrame::Enter(inner));
            }
            GraphPattern::Distinct { inner } | GraphPattern::Reduced { inner } => {
                frames.push(WalkFrame::Resume(Resume::Named { pattern }));
                frames.push(WalkFrame::Enter(inner));
            }
            GraphPattern::OrderBy { inner, .. } => {
                frames.push(WalkFrame::Resume(Resume::OrderBy));
                frames.push(WalkFrame::Enter(inner));
            }
            GraphPattern::Extend {
                inner,
                variable,
                expression,
            } => {
                frames.push(WalkFrame::Resume(Resume::Extend {
                    pattern,
                    variable,
                    expression,
                }));
                frames.push(WalkFrame::Enter(inner));
            }
            GraphPattern::Join { left, right } => {
                frames.push(WalkFrame::Resume(Resume::Join { pattern, left }));
                frames.push(WalkFrame::Enter(right));
                frames.push(WalkFrame::Enter(left));
            }
            GraphPattern::Apply {
                left,
                right,
                policy,
            } => {
                frames.push(WalkFrame::Resume(Resume::Apply {
                    optional: policy.optional.is_some(),
                }));
                frames.push(WalkFrame::Enter(right));
                frames.push(WalkFrame::Enter(left));
            }
            GraphPattern::Lateral { left, right } => {
                frames.push(WalkFrame::Resume(Resume::LateralLeft {
                    pattern,
                    left,
                    right,
                }));
                frames.push(WalkFrame::Enter(left));
            }
            GraphPattern::LeftJoin { left, right, .. } => {
                frames.push(WalkFrame::Resume(Resume::LeftJoin));
                frames.push(WalkFrame::Enter(right));
                frames.push(WalkFrame::Enter(left));
            }
            GraphPattern::Minus { left, right } => {
                frames.push(WalkFrame::Resume(Resume::Minus));
                frames.push(WalkFrame::Enter(right));
                frames.push(WalkFrame::Enter(left));
            }
            GraphPattern::Union { arms } => {
                frames.push(WalkFrame::Resume(Resume::Union { arms: arms.len() }));
                frames.extend(arms.iter().rev().map(WalkFrame::Enter));
            }
            GraphPattern::Graph { name, inner } => {
                self.graphs.push(name.clone());
                frames.push(WalkFrame::Resume(Resume::Graph { name }));
                frames.push(WalkFrame::Enter(inner));
            }
            GraphPattern::Group {
                inner,
                variables,
                aggregates,
            } => {
                frames.push(WalkFrame::Resume(Resume::Group {
                    variables,
                    aggregates,
                }));
                frames.push(WalkFrame::Enter(inner));
            }
            GraphPattern::Unfold {
                inner,
                element,
                companion,
                ..
            } => {
                frames.push(WalkFrame::Resume(Resume::Unfold {
                    element,
                    companion: companion.as_ref(),
                }));
                frames.push(WalkFrame::Enter(inner));
            }
            // Nodes no call beneath can be a source through: data, inline values, and a
            // remote service whose answer this engine does not produce. Their
            // variables are bound, by something that is not a call.
            GraphPattern::Bgp { .. }
            | GraphPattern::Path { .. }
            | GraphPattern::Values { .. }
            | GraphPattern::Service { .. } => {
                let always = matches!(
                    pattern,
                    GraphPattern::Bgp { .. } | GraphPattern::Path { .. }
                );
                let columns = crate::eval::syntactic_schema(pattern)
                    .vars()
                    .iter()
                    .map(|variable| Provenance {
                        name: variable.clone(),
                        always,
                        sources: Vec::new(),
                        lost: None,
                    })
                    .collect();
                results.push((columns, Err(Barrier::Node(node_kind(pattern)))));
            }
        }
    }

    /// Finish a node whose operands are walked, their results the last on `results`
    /// (the right operand's on top of the left's): put the node's state back and push
    /// its own result — or, for a `LATERAL` whose left operand is done, add that
    /// operand's atoms and push the frames that walk the right one.
    fn resume(
        &mut self,
        resume: Resume<'q>,
        frames: &mut Vec<WalkFrame<'q>>,
        results: &mut Vec<Walked<'q>>,
    ) {
        let walked = match resume {
            Resume::Project {
                pattern,
                variables,
                outer,
                outer_frame,
                outer_graphs,
            } => {
                let (below, read) = pop_result(results);
                self.context = outer;
                self.frame = outer_frame;
                self.graphs = outer_graphs;
                let columns = variables
                    .iter()
                    .filter_map(|variable| below.iter().find(|column| column.name == *variable))
                    .cloned()
                    .collect();
                (columns, extended(read, pattern))
            }
            Resume::Slice { pattern, start } => {
                let (columns, read) = pop_result(results);
                let read = if start == 0 {
                    extended(read, pattern)
                } else {
                    Err(Barrier::Offset(start))
                };
                (columns, read)
            }
            Resume::Filter { pattern, expr } => {
                let (columns, read) = pop_result(results);
                let read = match filter_reads_row_by_row(expr) {
                    Ok(()) => extended(read, pattern),
                    Err(why) => Err(Barrier::Filter(why)),
                };
                (columns, read)
            }
            Resume::Named { pattern } => {
                let (columns, _) = pop_result(results);
                (columns, Err(Barrier::Node(node_kind(pattern))))
            }
            Resume::OrderBy => {
                let (columns, _) = pop_result(results);
                (columns, Err(Barrier::Node("OrderBy")))
            }
            Resume::Extend {
                pattern,
                variable,
                expression,
            } => {
                let (mut columns, read) = pop_result(results);
                // The evaluator writes the expression's value into the variable's
                // column, overwriting whatever the operand bound there, and leaves it
                // unbound where the expression errors. So the column this node answers
                // is the expression's alone: a renaming carries its source's
                // provenance, a computed expression carries none, and a renaming of a
                // variable the operand does not bind leaves the column unbound in
                // every solution.
                let (column, read) = match expression {
                    Expression::Variable(source) => (
                        columns
                            .iter()
                            .find(|column| column.name == *source)
                            .map(|column| Provenance {
                                name: variable.clone(),
                                ..column.clone()
                            }),
                        extended(read, pattern),
                    ),
                    _ => (
                        Some(Provenance {
                            name: variable.clone(),
                            always: false,
                            sources: Vec::new(),
                            lost: Some(LostSource {
                                operator: "computed",
                                detail: COMPUTED,
                            }),
                        }),
                        Err(Barrier::Bind),
                    ),
                };
                match column {
                    Some(column) => bind_column(&mut columns, column),
                    None => columns.retain(|column| column.name != *variable),
                }
                (columns, read)
            }
            Resume::Join { pattern, left } => {
                let (right_columns, right_read) = pop_result(results);
                let (left_columns, _) = pop_result(results);
                let read = join_read(pattern, left, right_read);
                (conjunction(left_columns, right_columns), read)
            }
            Resume::LateralLeft {
                pattern,
                left,
                right,
            } => {
                // The right operand is evaluated once per row of the left, with that
                // row in hand: the left is one frame, driving every call beneath the
                // right and injected into every frame there. The left's result stays
                // on the stack for the frame that finishes the node.
                let depth = self.context.atoms.len();
                lateral_atoms(left, self.frame, &self.graphs, &mut self.context.atoms);
                self.frame += 1;
                frames.push(WalkFrame::Resume(Resume::LateralRight {
                    pattern,
                    left,
                    depth,
                }));
                frames.push(WalkFrame::Enter(right));
                return;
            }
            Resume::LateralRight {
                pattern,
                left,
                depth,
            } => {
                self.frame -= 1;
                self.context.atoms.truncate(depth);
                let (right_columns, right_read) = pop_result(results);
                let (left_columns, _) = pop_result(results);
                let read = join_read(pattern, left, right_read);
                (conjunction(left_columns, right_columns), read)
            }
            Resume::Apply {
                optional: is_optional,
            } => {
                let (right_columns, _) = pop_result(results);
                let (left_columns, _) = pop_result(results);
                let columns = if is_optional {
                    optional(left_columns, right_columns)
                } else {
                    conjunction(left_columns, right_columns)
                };
                (columns, Err(Barrier::Apply))
            }
            Resume::LeftJoin => {
                let (right_columns, _) = pop_result(results);
                let (left_columns, _) = pop_result(results);
                (
                    optional(left_columns, right_columns),
                    Err(Barrier::Node("LeftJoin")),
                )
            }
            Resume::Minus => {
                let (right_columns, _) = pop_result(results);
                let (mut left_columns, _) = pop_result(results);
                const MINUS: &str =
                    "a MINUS, whose subtracted side's values never reach the answer";
                for right in right_columns
                    .iter()
                    .filter(|column| !column.sources.is_empty())
                {
                    match left_columns
                        .iter_mut()
                        .find(|column| column.name == right.name)
                    {
                        Some(left) if left.sources.is_empty() => {
                            left.lost.get_or_insert(LostSource {
                                operator: "minus",
                                detail: MINUS,
                            });
                        }
                        Some(_) => {}
                        None => self.dropped.push((
                            right.name.clone(),
                            LostSource {
                                operator: "minus",
                                detail: MINUS,
                            },
                        )),
                    }
                }
                (left_columns, Err(Barrier::Node("Minus")))
            }
            // The pairwise merge, folded over the arms in order — the merge the
            // left-nested binary chain applied, the first arm's columns as they are.
            Resume::Union { arms } => {
                let first = results.len() - arms;
                let mut columns: Option<Vec<Provenance<'q>>> = None;
                for (arm_columns, _) in results.drain(first..) {
                    columns = Some(match columns {
                        None => arm_columns,
                        Some(before) => union(before, arm_columns),
                    });
                }
                (columns.unwrap_or_default(), Err(Barrier::Node("Union")))
            }
            Resume::Graph { name } => {
                let (mut columns, _) = pop_result(results);
                self.graphs.pop();
                if let NamedNodePattern::Variable(variable) = name {
                    const GRAPH: &str = "a GRAPH, which binds it to the name of a graph";
                    match columns.iter_mut().find(|column| column.name == *variable) {
                        // The inner pattern binds it too, and the two must agree: a
                        // value the inner pattern's calls emitted is still one of theirs.
                        Some(column) => {
                            if column.sources.is_empty() {
                                column.lost.get_or_insert(LostSource {
                                    operator: "graph",
                                    detail: GRAPH,
                                });
                            }
                        }
                        None => columns.push(Provenance {
                            name: variable.clone(),
                            always: true,
                            sources: Vec::new(),
                            lost: Some(LostSource {
                                operator: "graph",
                                detail: GRAPH,
                            }),
                        }),
                    }
                }
                (columns, Err(Barrier::Node("Graph")))
            }
            Resume::Group {
                variables,
                aggregates,
            } => {
                let (below, _) = pop_result(results);
                let mut columns: Vec<Provenance<'q>> = variables
                    .iter()
                    .filter_map(|variable| below.iter().find(|column| column.name == *variable))
                    .cloned()
                    .collect();
                for (variable, _) in aggregates {
                    bind_column(
                        &mut columns,
                        Provenance {
                            name: variable.clone(),
                            always: false,
                            sources: Vec::new(),
                            lost: Some(LostSource {
                                operator: "aggregate",
                                detail: "an aggregate",
                            }),
                        },
                    );
                }
                (columns, Err(Barrier::Node("Group")))
            }
            Resume::Unfold { element, companion } => {
                let (mut columns, _) = pop_result(results);
                for variable in std::iter::once(element).chain(companion) {
                    bind_column(
                        &mut columns,
                        Provenance {
                            name: variable.clone(),
                            always: false,
                            sources: Vec::new(),
                            lost: Some(LostSource {
                                operator: "unfold",
                                detail: "an UNFOLD",
                            }),
                        },
                    );
                }
                (columns, Err(Barrier::Node("Unfold")))
            }
        };
        results.push(walked);
    }
}

/// What the walk of one node yields: its variables' sources, and the one call it is
/// with the operators above it, or the refusal.
type Walked<'q> = (Vec<Provenance<'q>>, Result<OneCall<'q>, Barrier>);

/// One frame of [`ShapeWalk::walk`]'s stack: a node still to be entered, or a node
/// whose operands are being walked.
enum WalkFrame<'q> {
    Enter(&'q GraphPattern),
    Resume(Resume<'q>),
}

/// A node whose operands are being walked, with what finishing it needs: the state to
/// put back, and the node's own rule's inputs.
enum Resume<'q> {
    Project {
        pattern: &'q GraphPattern,
        variables: purrdf_sparql_algebra::ProjectionNames<'q>,
        outer: CallContext<'q>,
        outer_frame: usize,
        outer_graphs: Vec<NamedNodePattern>,
    },
    Slice {
        pattern: &'q GraphPattern,
        start: usize,
    },
    Filter {
        pattern: &'q GraphPattern,
        expr: &'q Expression,
    },
    /// A `DISTINCT` or `REDUCED`, refused under its own variant name.
    Named {
        pattern: &'q GraphPattern,
    },
    OrderBy,
    Extend {
        pattern: &'q GraphPattern,
        variable: &'q Variable,
        expression: &'q Expression,
    },
    Join {
        pattern: &'q GraphPattern,
        left: &'q GraphPattern,
    },
    /// A `LATERAL` whose left operand is being walked.
    LateralLeft {
        pattern: &'q GraphPattern,
        left: &'q GraphPattern,
        right: &'q GraphPattern,
    },
    /// A `LATERAL` whose right operand is being walked, with the number of context
    /// atoms there were before the left operand's were added.
    LateralRight {
        pattern: &'q GraphPattern,
        left: &'q GraphPattern,
        depth: usize,
    },
    Apply {
        optional: bool,
    },
    LeftJoin,
    Minus,
    /// A `UNION`, with the number of arms whose results are on the stack.
    Union {
        arms: usize,
    },
    Graph {
        name: &'q NamedNodePattern,
    },
    Group {
        variables: &'q [Variable],
        aggregates: &'q [(Variable, purrdf_sparql_algebra::AggregateExpression)],
    },
    Unfold {
        element: &'q Variable,
        companion: Option<&'q Variable>,
    },
}

/// The result of the operand walked last.
fn pop_result<'q>(results: &mut Vec<Walked<'q>>) -> Walked<'q> {
    results
        .pop()
        .expect("every operand is walked before the node above it is finished")
}

/// Why a column bound by an expression keeps no source, in a refusal's words.
const COMPUTED: &str = "a computed BIND, SELECT expression or GROUP BY condition";

/// Write `column` into `columns`, replacing the column of that name if the operand
/// already bound one: a node that binds a variable decides the value the column holds
/// from then on, so the provenance of what it overwrote is gone with it.
fn bind_column<'q>(columns: &mut Vec<Provenance<'q>>, column: Provenance<'q>) {
    match columns.iter_mut().find(|held| held.name == column.name) {
        Some(held) => *held = column,
        None => columns.push(column),
    }
}

/// Push the atoms of a `Lateral`'s left operand onto `context` as frame `frame`, each
/// under `graphs`: the leaves of its join spine, in evaluation order, without the
/// empty group the parser opens a triples block of calls with.
///
/// The spine is the `Join`s, whose operands are evaluated each on its own, and the
/// `Lateral`s whose right operand is a call, which is driven by the atoms before it
/// and marked so. A `Lateral` whose right operand is anything else is **one atom**:
/// its right operand is evaluated with its left's rows in hand, so cutting the two
/// apart would read the right operand as a relation of its own, which it is not —
/// see [`ColumnSource::driving_pattern`].
///
/// The spine is read over a work list of the nodes still to be cut, so a spine of any
/// depth is read without a machine-stack frame per level; the atoms are pushed in
/// evaluation order, a driven call after every atom of the left operand that drives it.
fn lateral_atoms<'q>(
    pattern: &'q GraphPattern,
    frame: usize,
    graphs: &[NamedNodePattern],
    context: &mut Vec<ContextAtom<'q>>,
) {
    /// One node still to be cut, or a driven call to push once its left operand is.
    enum Step<'q> {
        Cut(&'q GraphPattern),
        DrivenCall(&'q GraphPattern),
    }

    let mut pending = vec![Step::Cut(pattern)];
    while let Some(step) = pending.pop() {
        match step {
            Step::Cut(GraphPattern::Join { left, right }) => {
                pending.push(Step::Cut(right));
                pending.push(Step::Cut(left));
            }
            Step::Cut(GraphPattern::Lateral { left, right })
                if matches!(**right, GraphPattern::PropertyFunction(_)) =>
            {
                pending.push(Step::DrivenCall(right));
                pending.push(Step::Cut(left));
            }
            Step::Cut(GraphPattern::Bgp { patterns }) if patterns.is_empty() => {}
            Step::Cut(atom) => context.push(ContextAtom {
                pattern: atom,
                graphs: graphs.to_vec(),
                frame,
                call: false,
            }),
            Step::DrivenCall(call) => context.push(ContextAtom {
                pattern: call,
                graphs: graphs.to_vec(),
                frame,
                call: true,
            }),
        }
    }
}

/// Whether a join node (`Join` or `Lateral`) is read on demand: only the parser's own
/// spelling of a triples block that is one call and nothing else, the call laterally
/// joined onto the empty pattern written before it. The empty pattern is the join
/// identity, so this is the call itself — exactly what planning reduces it to — and
/// the shape of a text read before any registry planned it is the shape of the plan
/// it becomes.
fn join_read<'q>(
    pattern: &'q GraphPattern,
    left: &GraphPattern,
    right_read: Result<OneCall<'q>, Barrier>,
) -> Result<OneCall<'q>, Barrier> {
    if matches!(left, GraphPattern::Bgp { patterns } if patterns.is_empty()) {
        right_read
    } else {
        Err(Barrier::Join(node_kind(pattern)))
    }
}

/// `read` with `operator` above it, where the operator passes rows through a read on
/// demand.
fn extended<'q>(
    read: Result<OneCall<'q>, Barrier>,
    operator: &'q GraphPattern,
) -> Result<OneCall<'q>, Barrier> {
    read.map(|mut read| {
        read.operators.push(operator);
        read
    })
}

/// The alternatives of a variable whose value, in every solution, satisfies both
/// `left`'s alternatives and `right`'s — a join of two sides that both bind it.
///
/// One side's single alternative is joined into each of the other side's, which is
/// exact. Where both sides have several, the side with fewer is kept on its own: each
/// side's alternatives already cover every solution, so either is sound, and keeping
/// one rather than every pairing keeps the count at most the larger of the two.
fn both_hold<'q>(left: &[Alternative<'q>], right: &[Alternative<'q>]) -> Vec<Alternative<'q>> {
    let joined = |one: &Alternative<'q>, many: &[Alternative<'q>]| {
        many.iter()
            .map(|other| {
                let mut merged = one.clone();
                for source in other {
                    if !merged.contains(source) {
                        merged.push(*source);
                    }
                }
                merged.sort_by_key(|(call, _)| *call);
                merged
            })
            .collect::<Vec<_>>()
    };
    let alternatives = match (left, right) {
        ([], other) | (other, []) => other.to_vec(),
        ([one], many) | (many, [one]) => joined(one, many),
        (many_left, many_right) if many_right.len() < many_left.len() => many_right.to_vec(),
        (many_left, _) => many_left.to_vec(),
    };
    deduplicated(alternatives)
}

/// The alternatives of a variable whose value, in every solution, satisfies `left`'s
/// alternatives or `right`'s — either one side's value or the other's. Empty where
/// either side has none: a value that side bound came from something that is not a
/// call.
fn either_holds<'q>(left: &[Alternative<'q>], right: &[Alternative<'q>]) -> Vec<Alternative<'q>> {
    if left.is_empty() || right.is_empty() {
        return Vec::new();
    }
    deduplicated(left.iter().chain(right).cloned().collect())
}

/// `alternatives` with each repeated alternative kept once, first occurrence first.
fn deduplicated(alternatives: Vec<Alternative<'_>>) -> Vec<Alternative<'_>> {
    let mut kept: Vec<Alternative<'_>> = Vec::with_capacity(alternatives.len());
    for alternative in alternatives {
        if !kept.contains(&alternative) {
            kept.push(alternative);
        }
    }
    kept
}

/// The variables of a join of two sides whose solutions must agree where both bind.
///
/// A variable a side binds in every solution takes that side's value in every joined
/// solution, so it keeps that side's sources — both sides' together where both always
/// bind it ([`both_hold`]). One neither side always binds takes its value from
/// whichever side bound it, so it keeps the alternatives of both where both have some
/// ([`either_holds`]), and none otherwise.
fn conjunction<'q>(left: Vec<Provenance<'q>>, right: Vec<Provenance<'q>>) -> Vec<Provenance<'q>> {
    let mut merged = left;
    for right in right {
        match merged.iter_mut().find(|left| left.name == right.name) {
            None => merged.push(right),
            Some(left) => {
                let sources = match (left.always, right.always) {
                    (true, true) => both_hold(&left.sources, &right.sources),
                    (true, false) => left.sources.clone(),
                    (false, true) => right.sources.clone(),
                    (false, false) => either_holds(&left.sources, &right.sources),
                };
                let lost = if sources.is_empty()
                    && (!left.sources.is_empty() || !right.sources.is_empty())
                {
                    Some(LostSource {
                        operator: "join",
                        detail: "a join whose sides can each leave it unbound where the other binds it",
                    })
                } else {
                    None
                };
                left.lost = lost.or_else(|| left.lost.take().or(right.lost));
                left.always |= right.always;
                left.sources = sources;
            }
        }
    }
    merged
}

/// The variables of an `OPTIONAL`: every solution extends a required-side solution,
/// and where the optional side matched nothing, that solution alone.
fn optional<'q>(left: Vec<Provenance<'q>>, right: Vec<Provenance<'q>>) -> Vec<Provenance<'q>> {
    const OPTIONAL: &str =
        "an OPTIONAL, whose required side can bind it where the call on its optional side does not";
    let mut merged = left;
    for right in right {
        match merged.iter_mut().find(|left| left.name == right.name) {
            // Only the optional side binds it: where bound, its value is that side's.
            None => merged.push(Provenance {
                always: false,
                ..right
            }),
            // The required side always binds it, so its value is always that side's.
            Some(left) if left.always => {
                if left.sources.is_empty() && !right.sources.is_empty() {
                    left.lost.get_or_insert(LostSource {
                        operator: "optional",
                        detail: OPTIONAL,
                    });
                }
            }
            // Either side may supply it.
            Some(left) => {
                let sources = either_holds(&left.sources, &right.sources);
                if sources.is_empty() && (!left.sources.is_empty() || !right.sources.is_empty()) {
                    left.lost = Some(LostSource {
                        operator: "optional",
                        detail: OPTIONAL,
                    });
                }
                left.sources = sources;
            }
        }
    }
    merged
}

/// The variables of a `UNION`: every solution is one branch's, so a variable both
/// branches bind takes one branch's value or the other's, and one branch binds alone
/// keeps that branch's sources.
fn union<'q>(left: Vec<Provenance<'q>>, right: Vec<Provenance<'q>>) -> Vec<Provenance<'q>> {
    const UNION: &str = "a UNION, whose other branch binds it without that call";
    let right_names: Vec<Variable> = right.iter().map(|column| column.name.clone()).collect();
    let mut merged: Vec<Provenance<'q>> = left
        .into_iter()
        .map(|left| {
            if right_names.contains(&left.name) {
                left
            } else {
                Provenance {
                    always: false,
                    ..left
                }
            }
        })
        .collect();
    for right in right {
        match merged.iter_mut().find(|left| left.name == right.name) {
            None => merged.push(Provenance {
                always: false,
                ..right
            }),
            Some(left) => {
                let sources = either_holds(&left.sources, &right.sources);
                if sources.is_empty() && (!left.sources.is_empty() || !right.sources.is_empty()) {
                    left.lost = Some(LostSource {
                        operator: "union",
                        detail: UNION,
                    });
                }
                left.sources = sources;
                left.always &= right.always;
            }
        }
    }
    merged
}

/// Whether a `FILTER` predicate can be evaluated one row at a time by an on-demand
/// read — or what in it cannot.
///
/// Row by row means in a context built per pull (see [`FilterContext`]), so the
/// predicate must carry nothing the materialised lane's single context carries between
/// rows, and nothing that reaches past the row: no `EXISTS` (a pattern evaluated over
/// the dataset, and able to reach a relation whose attestation the read would have to
/// settle), no custom function (resolved against a function registry the read is not
/// handed), and no builtin that draws on per-query state.
///
/// The refusal names the first thing in the way in the order the expression is read:
/// each node's parts in the order the shallow visitor yields them (a call's function
/// before its arguments), every part read whole before the part after it. The parts
/// still to be read are kept on a work list, pushed reversed so they come off in that
/// order, and a predicate of any depth is read without a machine-stack frame per level.
fn filter_reads_row_by_row(expr: &Expression) -> Result<(), LostSource> {
    use crate::governor::soundness::{ExpressionPart, visit_expression_parts};

    /// One part still to be read.
    enum Part<'a> {
        Expression(&'a Expression),
        Call(&'a Function),
        Exists,
    }

    let mut pending = vec![Part::Expression(expr)];
    while let Some(part) = pending.pop() {
        match part {
            Part::Expression(expr) => {
                let first = pending.len();
                visit_expression_parts(expr, &mut |part| {
                    pending.push(match part {
                        ExpressionPart::Sub(sub) => Part::Expression(sub),
                        ExpressionPart::Exists(_) => Part::Exists,
                        ExpressionPart::Call(function) => Part::Call(function),
                    });
                    false
                });
                pending[first..].reverse();
            }
            Part::Exists => {
                return Err(LostSource {
                    operator: "exists",
                    detail: "embeds EXISTS",
                });
            }
            Part::Call(Function::Custom(_)) => {
                return Err(LostSource {
                    operator: "custom-function",
                    detail: "calls a custom function",
                });
            }
            Part::Call(function) if crate::parallel::function_is_builtin_stateful(function) => {
                return Err(LostSource {
                    operator: "query-state",
                    detail: "calls a builtin that draws per-query state",
                });
            }
            Part::Call(_) => {}
        }
    }
    Ok(())
}

/// The variant name of `pattern`, for a refusal that names the node in the way.
const fn node_kind(pattern: &GraphPattern) -> &'static str {
    match pattern {
        GraphPattern::Bgp { .. } => "Bgp",
        GraphPattern::Path { .. } => "Path",
        GraphPattern::Join { .. } => "Join",
        GraphPattern::LeftJoin { .. } => "LeftJoin",
        GraphPattern::Lateral { .. } => "Lateral",
        GraphPattern::Filter { .. } => "Filter",
        GraphPattern::Union { .. } => "Union",
        GraphPattern::Graph { .. } => "Graph",
        GraphPattern::Extend { .. } => "Extend",
        GraphPattern::Minus { .. } => "Minus",
        GraphPattern::Service { .. } => "Service",
        GraphPattern::Values { .. } => "Values",
        GraphPattern::OrderBy { .. } => "OrderBy",
        GraphPattern::Project { .. } => "Project",
        GraphPattern::ProjectStar { .. } => "ProjectStar",
        GraphPattern::Distinct { .. } => "Distinct",
        GraphPattern::Reduced { .. } => "Reduced",
        GraphPattern::Slice { .. } => "Slice",
        GraphPattern::Group { .. } => "Group",
        GraphPattern::PropertyFunction(_) => "PropertyFunction",
        GraphPattern::Unfold { .. } => "Unfold",
        GraphPattern::Apply { .. } => "Apply",
    }
}

/// Record every variable `term` binds as a call variable read by itself, once, in
/// first-seen order — the variables inside a quoted-triple argument included, because
/// the compiled call gives each of them a slot and a column exactly as it gives a
/// top-level variable (see `compile_arg`). A blank node binds no column and is skipped.
///
/// First-seen order is the order of the positions: a quoted triple's predicate, then
/// every position of its subject, then every position of its object. The positions are
/// kept on a work list, so a term of any depth is read without a machine-stack frame
/// per level.
fn call_variables<'q>(
    term: &'q TermPattern,
    visible: &mut Vec<(&'q Variable, Option<&'q Variable>)>,
) {
    fn record<'q>(variable: &'q Variable, visible: &mut Vec<(&'q Variable, Option<&'q Variable>)>) {
        if !visible.iter().any(|(name, _)| *name == variable) {
            visible.push((variable, Some(variable)));
        }
    }
    let mut pending: purrdf_core::SmallVec<[_; 8]> = purrdf_core::smallvec![term];
    while let Some(term) = pending.pop() {
        match term {
            TermPattern::Variable(variable) => record(variable, visible),
            TermPattern::Triple(triple) => {
                if let NamedNodePattern::Variable(variable) = &triple.predicate {
                    record(variable, visible);
                }
                pending.push(&triple.object);
                pending.push(&triple.subject);
            }
            TermPattern::NamedNode(_) | TermPattern::Literal(_) | TermPattern::BlankNode(_) => {}
        }
    }
}

/// Open the one call `shape` describes, against `registry`, as a [`CallCursor`] whose
/// `FILTER`s evaluate in `filtering`.
///
/// `shape` is a `SELECT` query that is one property-function call under nothing but
/// the operators [`CallReadShape::read_on_demand`] admits — projections, `LIMIT`s with
/// no `OFFSET`, `BIND`s that rename a variable, and `FILTER`s it can evaluate row by
/// row. Each one maps the call's `i`-th row to at most one answer row and never
/// reorders, so the answer can be produced one row per pull by carrying each row
/// through them. An operator that could reorder, merge or compute over rows would need
/// reading on demand itself, which is why the shape refuses every other node by name
/// and this entry reads the call and nothing else.
///
/// # Errors
///
/// The shape's refusal, and every failure the governed lane raises before the
/// invocation's first row.
pub(crate) fn open_call_cursor<'query>(
    read: &OneCall<'_>,
    registry: &crate::property_fn::PropertyFunctionRegistry<'query>,
    filtering: FilterContext,
    candidate_scope: Option<&dyn crate::CandidateScope>,
    workspace: &crate::WorkspaceCapability,
    geo: &purrdf_geo_kernel::GeoProfile,
) -> Result<CallCursor<'query>, EvalError> {
    let call = read.call;
    let relation = registry.resolve(&call.iri).ok_or_else(|| {
        crate::error::NativeDiagnostic::error(
            crate::error::NativeDiagnosticKind::Function,
            format_args!("no property function is registered for <{}>", call.iri),
            workspace,
        )
    })?;
    let plan = CallPlan::compile_admitted(call, &VarSchema::default(), workspace)?;
    let mut frame = crate::workspace::LexicalFrame::new(workspace);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
    let declared = crate::property_fn::declaration_contained_admitted(
        &call.iri,
        "arity",
        || relation.arity(),
        workspace,
    )?;
    let supplied = PfArity::new(plan.subject_len, plan.args.len() - plan.subject_len);
    if declared != supplied {
        return Err(crate::error::NativeDiagnostic::error(
            crate::error::NativeDiagnosticKind::Function,
            format_args!(
                "property function <{}> is declared with {declared} argument(s); the call site \
             supplies {supplied}",
                call.iri
            ),
            workspace,
        ));
    }
    let modes = crate::property_fn::declaration_contained_admitted(
        &call.iri,
        "declared modes",
        || relation.modes(),
        workspace,
    )?;
    // No driving row: every slot is free, so a position is bound exactly when the call
    // site wrote a constant there — the invocation the governed lane makes for a call
    // with nothing before it in its group.
    let mut free = crate::AdmittedVec::with_capacity(plan.slot_count(), workspace)?;
    for _ in 0..plan.slot_count() {
        free.push(None)?;
    }
    let mut args = crate::AdmittedVec::with_capacity(plan.args.len(), workspace)?;
    for arg in &plan.args {
        args.push(arg_value_admitted(arg, &free, workspace)?)?;
    }
    let mut refs = crate::AdmittedVec::with_capacity(args.len(), workspace)?;
    for arg in &args {
        refs.push(arg.as_deref())?;
    }
    let (subject, object) = refs.split_at(plan.subject_len);
    let pf_args = PfArgs::new(subject, object).with_unobserved(&plan.unobserved);
    let pf_args = candidate_scope.map_or(pf_args, |scope| pf_args.with_candidate_scope(scope));
    admit_mode_admitted(modes, &call.iri, pf_args.mode(), workspace)?;
    let physical_row_bound = crate::property_fn::declaration_contained_admitted(
        &call.iri,
        "physical rows per invocation",
        || {
            if candidate_scope.is_some() {
                relation.scoped_rows_per_invocation(pf_args.mode())
            } else {
                relation.rows_per_invocation(pf_args.mode())
            }
        },
        workspace,
    )?;
    // Carry the call's variables out through the operators, innermost first: each
    // visible name is bound to the call slot it reads, and a name no slot reaches is
    // seen unbound — by a `FILTER` and in the answer — exactly as the materialising
    // evaluator leaves it. A variable is a slot exactly where the compiled call gave
    // it a column.
    let slot_of = |variable: &Variable| {
        plan.bound_cols.iter().find_map(|&(slot, column)| {
            (plan.schema.vars().get(column) == Some(variable)).then_some(slot)
        })
    };
    let mut visible: Vec<(&Variable, Option<usize>)> = Vec::new();
    for variable in plan.schema.vars() {
        call_push(&mut visible, (variable, slot_of(variable)), &mut memory)?;
    }
    let lookup = |visible: &[(&Variable, Option<usize>)], variable: &Variable| {
        visible
            .iter()
            .find(|(name, _)| *name == variable)
            .and_then(|(_, slot)| *slot)
    };
    let mut projection: Vec<(&Variable, Option<usize>)> = Vec::new();
    let mut stages: Vec<ReadStage> = Vec::new();
    // The licence the governed lane offers the same call: the tightest `LIMIT` that
    // counts the call's own rows — one with no `FILTER` beneath it — withheld unless
    // the call is admission-transparent (see `eval_call_over`). A `LIMIT` above a
    // `FILTER` counts rows the relation cannot see being dropped, so offering it would
    // let the relation stop short and hand back a short answer as a whole one.
    let mut ceiling: Option<usize> = None;
    let mut filtered_beneath = false;
    for operator in &read.operators {
        match operator {
            GraphPattern::Extend {
                variable,
                expression: Expression::Variable(source),
                ..
            } => {
                let slot = lookup(&visible, source);
                call_push(&mut visible, (variable, slot), &mut memory)?;
            }
            GraphPattern::Project { .. } | GraphPattern::ProjectStar { .. } => {
                let variables = operator.projected_names().expect("projection names");
                projection.clear();
                for variable in variables.iter() {
                    call_push(
                        &mut projection,
                        (variable, lookup(&visible, variable)),
                        &mut memory,
                    )?;
                }
                visible.clear();
                for entry in &projection {
                    call_push(&mut visible, *entry, &mut memory)?;
                }
            }
            GraphPattern::Slice {
                length: Some(length),
                ..
            } => {
                call_push(
                    &mut stages,
                    ReadStage::Limit {
                        length: *length,
                        passed: 0,
                    },
                    &mut memory,
                )?;
                if !filtered_beneath {
                    ceiling = Some(ceiling.map_or(*length, |ceiling| ceiling.min(*length)));
                }
            }
            GraphPattern::Filter { expr, .. } => {
                let program = crate::vm::ExprProgram::compile_admitted(expr, workspace)?;
                let program = crate::workspace::SharedWorkspace::new_admitted(program, workspace)?;
                let schema = VarSchema::from_vars_admitted(
                    visible.iter().map(|(name, _)| (*name).clone()),
                    workspace,
                )?;
                let mut slots = Vec::new();
                for (_, slot) in &visible {
                    call_push(&mut slots, *slot, &mut memory)?;
                }
                call_push(
                    &mut stages,
                    ReadStage::Filter {
                        program,
                        schema,
                        slots,
                    },
                    &mut memory,
                )?;
                filtered_beneath = true;
            }
            // An `OFFSET`-free slice with no `LIMIT` passes every row; the shape admits
            // no other operator here.
            _ => {}
        }
    }
    let ceiling = ceiling
        .filter(|_| plan.ceiling_is_offerable)
        .map(|limit| u64::try_from(limit).unwrap_or(u64::MAX));
    let cursor = open_with_workspace_contained(
        relation.as_ref(),
        &call.iri,
        &pf_args,
        ceiling,
        workspace,
        None,
        geo,
    )?;
    // Both facts read the instant the cursor opens: the generation because that is the
    // instant it is true of every row to come, and the service level because the
    // consumer is told it before its first row. `settle` reads both again at the stop.
    let opened = PfAttestation {
        generation: crate::property_fn::generation_contained_admitted(
            &*cursor, &call.iri, workspace,
        )?,
        service: crate::property_fn::service_level_contained_admitted(
            &*cursor, &call.iri, workspace,
        )?,
    };
    let (native_evidence, search) =
        crate::property_fn::search_evidence_contained_admitted(&*cursor, &call.iri, workspace)?;
    let filters = stages
        .iter()
        .any(|stage| matches!(stage, ReadStage::Filter { .. }));
    let mut variables = Vec::new();
    let mut columns = Vec::new();
    for (variable, slot) in &projection {
        let name = memory.string(variable.as_str()).map_err(call_storage)?;
        call_push(&mut variables, name, &mut memory)?;
        call_push(&mut columns, *slot, &mut memory)?;
    }
    let iri = memory.string(&call.iri).map_err(call_storage)?;
    drop(projection);
    drop(visible);
    Ok(CallCursor {
        iri,
        declared,
        physical_row_bound,
        cursor,
        opened,
        search: search.unwrap_or_default(),
        binding_evidence: crate::RowEvidence::default(),
        binding_owner: None,
        native_evidence,
        variables,
        columns,
        values: free,
        stages,
        filtering: filters.then_some(filtering),
        scoped: candidate_scope.is_some(),
        yielded: 0,
        work: 0,
        ended: false,
        plan,
        workspace: workspace.clone(),
        _frame: frame,
    })
}

impl CallCursor<'_> {
    pub(crate) fn bind_search_evidence<I: purrdf_core::ViewTermId>(
        &mut self,
        source: &dyn crate::EvidenceSource<I>,
        registry: &crate::PropertyFunctionRegistry<'_>,
        scope: Option<&dyn crate::CandidateScope>,
    ) -> Result<(), EvalError> {
        let input = crate::evidence_exec::EvidenceInput::new(
            source,
            &self.workspace,
            scope
                .and_then(crate::CandidateScope::evidence_owner)
                .cloned(),
        )?;
        self.search = input
            .owner
            .bind_native_evidence(&self.search, &self.workspace)?;
        let mut search = input.scope_evidence(
            &crate::RowEvidence::default(),
            purrdf_core::GraphMatch::Default,
            &self.workspace,
        )?;
        if let Some(declaration) = registry.ranked_declaration(&self.iri)
            && let crate::Completeness::Lossy { evidence } = &declaration.fidelity.completeness
        {
            let loss = input.lossy_producer_evidence(&self.iri, evidence, &self.workspace)?;
            search = search.combine(
                &loss,
                purrdf_core::evidence::EvidenceCombination::Conjunction,
            )?;
        }
        self.search = self.search.combine(
            &search,
            purrdf_core::evidence::EvidenceCombination::Conjunction,
        )?;
        self.binding_evidence = self.binding_evidence.combine(
            &search,
            purrdf_core::evidence::EvidenceCombination::Conjunction,
        )?;
        self.binding_owner = input.owner.retained_owner(&self.workspace)?;
        Ok(())
    }

    /// Borrow the original whole-search declaration, even for an empty cursor.
    #[must_use]
    pub const fn search_evidence(&self) -> &crate::RowEvidence {
        &self.search
    }

    /// The projected variable names, in projection order — the columns every row
    /// [`Self::next_row`] yields is laid out in.
    #[must_use]
    pub fn variables(&self) -> &[String] {
        &self.variables
    }

    /// What the invocation attested the instant it opened: the generation it pinned,
    /// and the service level it reported then.
    ///
    /// This is the attestation a consumer is told before it reads a row, and the one
    /// [`Self::settle`]'s witness is measured against.
    #[must_use]
    pub const fn opened(&self) -> &PfAttestation {
        &self.opened
    }

    /// Physical rows admitted by the actual opened producer mode, including
    /// undecided candidates when scope is declared. This is independent of the
    /// established depth and remains the original producer's declaration.
    #[must_use]
    pub const fn physical_row_bound(&self) -> u64 {
        self.physical_row_bound
    }

    /// The work the relation has reported so far, summed over every pull
    /// ([`crate::property_fn::PfCursor::take_work`]).
    #[must_use]
    pub const fn work(&self) -> u64 {
        self.work
    }

    /// The next solution, in the relation's emission order, or `None` once the
    /// invocation has ended.
    ///
    /// A row the relation emits that disagrees with a constant the call site wrote is
    /// filtered, exactly as the governed lane filters it, and never counted. A row a
    /// `FILTER` of the query rejects is dropped where that `FILTER` stands, and the
    /// next row pulled; it reaches no `LIMIT` above it and is never yielded. A cell
    /// whose language tag no writer can spell is unbound, exactly as the governed
    /// lane's interner leaves it.
    ///
    /// `dataset` is the dataset the query is read against: a `FILTER` compares the
    /// call's terms with its own constants as the materialised lane does, over that
    /// dataset's terms. A cursor with no `FILTER` never reads it.
    ///
    /// # Errors
    ///
    /// Whatever the relation raises from its cursor, a row whose width contradicts the
    /// declared arity, and whatever a `FILTER`'s evaluation raises as a hard error
    /// (the materialised lane raises it too). The read is not resumable past an error.
    pub fn next_row<D: DatasetView + Sync>(
        &mut self,
        dataset: &D,
    ) -> Result<Option<Vec<Option<TermValue>>>, EvalError> {
        self.next_evidenced_row(dataset)?
            .map(|row| {
                if row.evidence.is_virtual() {
                    Ok(row.cells)
                } else {
                    Err(EvalError::WorkspaceUnpriced(
                        "a raw property read cannot discard original row evidence",
                    ))
                }
            })
            .transpose()
    }

    /// Read the same original delivered solution and its retained declaration.
    /// Filtering, projection and limits use the original production path; the
    /// evidence handle retains its native query owner without copying records.
    ///
    /// # Errors
    /// Returns the original producer, declaration, filtering or allocation failure.
    pub fn next_evidenced_row<D: DatasetView + Sync>(
        &mut self,
        dataset: &D,
    ) -> Result<Option<EvidencedPropertyRow>, EvalError> {
        if self.workspace.is_bounded() {
            return Err(EvalError::WorkspaceUnpriced(
                "a resident property read cannot discard admitted cell owners",
            ));
        }
        self.next_admitted_row(dataset)?
            .map(|row| {
                let cells = row.cells.try_into_resident().map_err(|_| {
                    EvalError::WorkspaceUnpriced(
                        "a resident property read cannot discard admitted row storage",
                    )
                })?;
                let cells =
                    cells
                        .into_iter()
                        .map(|cell| {
                            cell.map(|value| {
                                value.into_resident().map_err(|_| EvalError::WorkspaceUnpriced(
                    "a resident property read cannot discard admitted term storage",
                ))
                            })
                            .transpose()
                        })
                        .collect::<Result<_, _>>()?;
                Ok(EvidencedPropertyRow {
                    cells,
                    evidence: row.evidence,
                })
            })
            .transpose()
    }

    /// Pull one original projected row without detaching its physical owners.
    ///
    /// # Errors
    /// Returns the original producer, filtering or workspace admission failure.
    pub fn next_admitted_row<D: DatasetView + Sync>(
        &mut self,
        dataset: &D,
    ) -> Result<Option<AdmittedPropertyRow>, EvalError> {
        let result = self.pull_admitted_row(dataset);
        if result.is_err() {
            self.ended = true;
        }
        result
    }

    fn pull_admitted_row<D: DatasetView + Sync>(
        &mut self,
        dataset: &D,
    ) -> Result<Option<AdmittedPropertyRow>, EvalError> {
        // Built at most once per call, at the first `FILTER` a row reaches, and reused
        // for every row this call pulls past.
        let mut context: Option<EvalCtx<'_, D>> = None;
        // Each `FILTER` stage's program, linked to its schema at the first row that
        // reaches it and reused for every row this call pulls past.
        let mut links =
            crate::AdmittedVec::<Option<crate::vm::Linked<'static, D::Id>>>::with_capacity(
                self.stages.len(),
                &self.workspace,
            )?;
        for _ in 0..self.stages.len() {
            links.push(None)?;
        }
        'pull: loop {
            if self.ended {
                return Ok(None);
            }
            if !self.scoped && self.stages.iter().any(ReadStage::is_full) {
                self.ended = true;
                return Ok(None);
            }
            let pulled = crate::user_fn::unmetered_native_call(&self.workspace, |context| {
                next_with_workspace_contained(&mut *self.cursor, &self.iri, context)
            })?;
            // After every pull, the terminating one included, as the governed lane
            // reads it — so a relation that searched lazily on its first pull and one
            // that searched eagerly in `open` report the same total.
            let work = crate::property_fn::take_work_contained_admitted(
                &mut *self.cursor,
                &self.iri,
                &self.workspace,
            )?;
            self.work = self.work.saturating_add(work);
            if self.native_evidence {
                self.search = self.settled_search_evidence()?;
            }
            let Some(emitted) = pulled else {
                self.ended = true;
                return Ok(None);
            };
            if emitted.len() != self.declared.total() {
                self.ended = true;
                return Err(crate::error::NativeDiagnostic::error(
                    crate::error::NativeDiagnosticKind::FunctionOperational,
                    format_args!(
                        "property function <{}> emitted a row of {} value(s); its declared arity \
                     ({}) requires {}",
                        self.iri,
                        emitted.len(),
                        self.declared,
                        self.declared.total()
                    ),
                    &self.workspace,
                ));
            }
            self.values.as_mut_slice().fill_with(|| None);
            if !unify_row_admitted(
                &self.plan.args,
                &emitted,
                self.values.as_mut_slice(),
                &self.workspace,
            )? {
                continue;
            }
            let undecided = self.scoped && emitted.evidence().is_undecided();
            for (stage, link) in self.stages.iter_mut().zip(links.as_mut_slice().iter_mut()) {
                match stage {
                    ReadStage::Limit { length, passed } => {
                        if !undecided {
                            if *passed >= *length {
                                continue 'pull;
                            }
                            *passed = passed
                                .checked_add(1)
                                .ok_or(EvalError::WorkspaceBoundOverflow)?;
                        }
                    }
                    ReadStage::Filter {
                        program,
                        schema,
                        slots,
                    } => {
                        let Some(filtering) = &self.filtering else {
                            self.ended = true;
                            return Err(crate::error::NativeDiagnostic::error(
                                crate::error::NativeDiagnosticKind::FunctionOperational,
                                format_args!(
                                    "an on-demand read of <{}> reached a FILTER it was opened \
                                 without a context for",
                                    self.iri
                                ),
                                &self.workspace,
                            ));
                        };
                        if context.is_none() {
                            context = Some(filtering.context(dataset, &self.workspace)?);
                        }
                        let ctx = context
                            .as_mut()
                            .expect("the admitted context was initialized");
                        let mut row =
                            crate::AdmittedVec::with_capacity(slots.len(), &self.workspace)?;
                        for slot in slots.iter() {
                            let cell = slot.and_then(|slot| self.values[slot].as_ref());
                            let value = if let Some(cell) = cell {
                                let owned = self.workspace.clone_term(cell)?;
                                ctx.intern_workspace_term(owned)?
                            } else {
                                None
                            };
                            row.push(value)?;
                        }
                        if link.is_none() {
                            *link = Some(crate::vm::Linked::link_without_exists_admitted(
                                program.clone(),
                                schema,
                                ctx,
                            )?);
                        }
                        let linked = link.as_mut().expect("the admitted link was initialized");
                        if linked.ebv(None, &row, schema, ctx)? != Some(true) {
                            continue 'pull;
                        }
                    }
                }
            }
            self.yielded = self
                .yielded
                .checked_add(1)
                .ok_or(EvalError::WorkspaceBoundOverflow)?;
            let mut cells = crate::AdmittedVec::with_capacity(self.columns.len(), &self.workspace)?;
            for slot in &self.columns {
                let value = slot
                    .and_then(|slot| self.values[slot].as_ref())
                    .filter(|value| crate::scratch::language_tags_well_formed(value));
                cells.push(
                    value
                        .map(|value| self.workspace.clone_term(value))
                        .transpose()?,
                )?;
            }
            return Ok(Some(AdmittedPropertyRow {
                cells,
                evidence: match &self.binding_owner {
                    Some(owner) => owner.import(&emitted.evidence())?,
                    None => emitted.evidence(),
                }
                .combine(
                    &self.binding_evidence,
                    purrdf_core::evidence::EvidenceCombination::Conjunction,
                )?,
            }));
        }
    }

    /// The witness of this invocation as it stands now: the relation it invoked, the
    /// generation it pinned at open, and the service level it reports at this instant —
    /// with the generation it reports now recorded beside the pinned one if the two
    /// differ.
    ///
    /// Callable at any point and as often as a consumer stops, because a consumer that
    /// stopped reading has ended the invocation from its own side whether or not the
    /// relation ran out. See the type's docs for why this is the instant the witness is
    /// true of.
    ///
    /// # Errors
    ///
    /// A relation whose generation or service-level declaration panics.
    pub fn settle(&self) -> Result<RelationWitness, EvalError> {
        self.settle_admitted(&self.workspace)
    }

    /// Read the original whole-search declaration at this consumer's stop.
    /// The returned handle preserves its original query owner and closure;
    /// late declarations are conjoined with the opened search, never rebuilt.
    ///
    /// # Errors
    /// Preserves contained producer faults and native evidence admission errors.
    pub fn settled_search_evidence(&self) -> Result<crate::RowEvidence, EvalError> {
        if !self.native_evidence {
            return Ok(self.search.clone());
        }
        let (_, current) = crate::property_fn::search_evidence_contained_admitted(
            &*self.cursor,
            &self.iri,
            &self.workspace,
        )?;
        match current {
            Some(current) => self.search.combine(
                &match &self.binding_owner {
                    Some(owner) => owner.import(&current)?,
                    None => current,
                },
                purrdf_core::evidence::EvidenceCombination::Conjunction,
            ),
            None => Ok(self.search.clone()),
        }
    }

    /// Settle a bounded invocation under the original operation's admission.
    ///
    /// # Errors
    /// Returns original declaration failure or native receipt storage refusal.
    pub fn settle_admitted(
        &self,
        workspace: &crate::workspace::WorkspaceCapability,
    ) -> Result<RelationWitness, EvalError> {
        let generation =
            crate::property_fn::generation_contained_admitted(&*self.cursor, &self.iri, workspace)?;
        let service = crate::property_fn::service_level_contained_admitted(
            &*self.cursor,
            &self.iri,
            workspace,
        )?;
        let mut witness = RelationWitness::default();
        witness.try_record(&self.iri, &self.opened.generation, &service, workspace)?;
        if generation != self.opened.generation {
            witness.try_record(&self.iri, &generation, &service, workspace)?;
        }
        Ok(witness)
    }
}

// ---------------------------------------------------------------------------
// The forwarding refusal
// ---------------------------------------------------------------------------

/// [`pattern_reaches_property_function_with_memory`] through an expression's embedded patterns.
#[cfg(test)]
pub(crate) fn expression_reaches_property_function(expr: &Expression) -> bool {
    reaches(ReachNode::Expression(expr), ReachKind::PropertyFunction)
}

/// [`pattern_reaches_custom_aggregate_with_memory`] through an expression's embedded patterns
/// (an `EXISTS`'s inner `GROUP BY`, e.g. `FILTER EXISTS { SELECT (AGG(<iri>,?x)
/// AS ?v) WHERE {...} GROUP BY ?g }`).
///
/// `pub(crate)`: also read directly by `crate::property_fn_plan`'s expression planning
/// short-circuit, for the identical reason `plan_where_pattern` reads
/// [`pattern_reaches_custom_aggregate_with_memory`] — an expression containing an `EXISTS`
/// whose inner pattern has a `Custom` aggregate but no property-function call
/// must not skip the walk that reaches that aggregate's prepare-time admission.
#[cfg(test)]
pub(crate) fn expression_reaches_custom_aggregate(expr: &Expression) -> bool {
    reaches(ReachNode::Expression(expr), ReachKind::Aggregate)
}

/// The existing declaration reachability law with admitted spill storage.
pub(crate) fn pattern_reaches_property_function_with_memory(
    pattern: &GraphPattern,
    memory: &mut purrdf_lex::allocation::Memory<'_, crate::workspace::LexicalFrame>,
) -> Result<bool, EvalError> {
    reaches_with_memory(
        ReachNode::Pattern(pattern),
        ReachKind::PropertyFunction,
        memory,
    )
}

/// The existing declaration reachability law with admitted spill storage.
pub(crate) fn expression_reaches_property_function_with_memory(
    expr: &Expression,
    memory: &mut purrdf_lex::allocation::Memory<'_, crate::workspace::LexicalFrame>,
) -> Result<bool, EvalError> {
    reaches_with_memory(
        ReachNode::Expression(expr),
        ReachKind::PropertyFunction,
        memory,
    )
}

/// The existing declaration reachability law with admitted spill storage.
pub(crate) fn pattern_reaches_custom_aggregate_with_memory(
    pattern: &GraphPattern,
    memory: &mut purrdf_lex::allocation::Memory<'_, crate::workspace::LexicalFrame>,
) -> Result<bool, EvalError> {
    reaches_with_memory(ReachNode::Pattern(pattern), ReachKind::Aggregate, memory)
}

/// The existing declaration reachability law with admitted spill storage.
pub(crate) fn expression_reaches_custom_aggregate_with_memory(
    expr: &Expression,
    memory: &mut purrdf_lex::allocation::Memory<'_, crate::workspace::LexicalFrame>,
) -> Result<bool, EvalError> {
    reaches_with_memory(ReachNode::Expression(expr), ReachKind::Aggregate, memory)
}

/// The existing declaration reachability law with admitted spill storage.
pub(crate) fn pattern_needs_admission_with_memory(
    pattern: &GraphPattern,
    memory: &mut purrdf_lex::allocation::Memory<'_, crate::workspace::LexicalFrame>,
) -> Result<bool, EvalError> {
    reaches_with_memory(ReachNode::Pattern(pattern), ReachKind::Admission, memory)
}

enum ReachNode<'a> {
    Pattern(&'a GraphPattern),
    Expression(&'a Expression),
}

#[derive(Clone, Copy)]
enum ReachKind {
    PropertyFunction,
    Aggregate,
    Admission,
}

// Use the exhaustive shallow visitors with a borrowed work stack. Flat parser
// combinator spines can be much deeper than brace nesting; recursive visitor
// callbacks consumed the native stack before the preparation pass could return.
#[cfg(test)]
fn reaches(root: ReachNode<'_>, kind: ReachKind) -> bool {
    let capability = crate::WorkspaceCapability::resident();
    let mut frame = crate::workspace::LexicalFrame::new(&capability);
    reaches_with_memory(
        root,
        kind,
        &mut purrdf_lex::allocation::Memory::new(&mut frame),
    )
    .expect("resident declaration reachability walk")
}

fn reaches_with_memory(
    root: ReachNode<'_>,
    kind: ReachKind,
    memory: &mut purrdf_lex::allocation::Memory<'_, crate::workspace::LexicalFrame>,
) -> Result<bool, EvalError> {
    use crate::governor::soundness::{
        ExpressionPart, PatternPart, visit_expression_parts, visit_pattern_parts,
    };
    let mut pending: purrdf_lex::walk::WorkList<_, 16> = purrdf_lex::walk::WorkList::with(root);
    let mut found = false;
    while let Some(node) = pending.pop() {
        let mut failure = None;
        match node {
            ReachNode::Pattern(pattern) => {
                if matches!(kind, ReachKind::PropertyFunction | ReachKind::Admission)
                    && matches!(pattern, GraphPattern::PropertyFunction(_))
                {
                    found = true;
                    break;
                }
                if matches!(kind, ReachKind::Aggregate | ReachKind::Admission)
                    && let GraphPattern::Group { aggregates, .. } = pattern
                    && aggregates.iter().any(|(_, aggregate)| {
                        matches!(aggregate.function(), AggregateFunction::Custom(_))
                    })
                {
                    found = true;
                    break;
                }
                visit_pattern_parts(pattern, &mut |part| {
                    let part = match part {
                        PatternPart::Child(child, _) => ReachNode::Pattern(child),
                        PatternPart::Expression(expr) => ReachNode::Expression(expr),
                    };
                    if let Err(error) = pending.try_push_admitted(part, memory) {
                        failure = Some(error);
                        return true;
                    }
                    false
                });
            }
            ReachNode::Expression(expr) => {
                visit_expression_parts(expr, &mut |part| {
                    let part = match part {
                        ExpressionPart::Exists(pattern) => ReachNode::Pattern(pattern),
                        ExpressionPart::Sub(inner) => ReachNode::Expression(inner),
                        ExpressionPart::Call(_) => return false,
                    };
                    if let Err(error) = pending.try_push_admitted(part, memory) {
                        failure = Some(error);
                        return true;
                    }
                    false
                });
            }
        }
        if let Some(error) = failure {
            return Err(memory
                .admission_mut()
                .storage_error(error, "declaration reachability walk"));
        }
    }
    pending.release_admitted(memory).map_err(|error| {
        memory
            .admission_mut()
            .storage_error(error, "declaration reachability walk")
    })?;
    Ok(found)
}

impl thin_rust_error::StructuredError for CallReadRefusal {
    thin_rust_error::error_visit! {
        @record self { issue } => "call-read-refusal" { "issue"=>Record(&self.issue) }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use purrdf_core::{
        RdfDataset, RdfDatasetBuilder, RdfLiteral, SparqlEngine, SparqlRequest, SparqlResult,
        TermValue,
    };

    use super::*;
    use crate::engine::NativeSparqlEngine;
    use crate::error::EvalError;
    use crate::property_fn::{MemoryRelation, PfCursor, PfRow, PropertyFunctionRegistry};
    use crate::user_fn::Volatility;
    use purrdf_sparql_algebra::Child;

    const EX: &str = "http://example.org/";
    const PF_SPLIT: &str = "http://example.org/pf/split";
    const PF_CONTAINS: &str = "http://example.org/pf/contains";
    const PF_LOOKUP: &str = "http://example.org/pf/lookup";
    const PF_TAG: &str = "http://example.org/pf/tag";

    // ---- fixtures ---------------------------------------------------------

    /// `ex:d1 ex:section ex:intro`, `ex:d2 ex:section ex:appendix`,
    /// `ex:d1 ex:kind "report"`.
    fn documents() -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let section = b.intern_iri(&format!("{EX}section")).unwrap();
        let kind = b.intern_iri(&format!("{EX}kind")).unwrap();
        let d1 = b.intern_iri(&format!("{EX}d1")).unwrap();
        let d2 = b.intern_iri(&format!("{EX}d2")).unwrap();
        let intro = b.intern_iri(&format!("{EX}intro")).unwrap();
        let appendix = b.intern_iri(&format!("{EX}appendix")).unwrap();
        b.push_quad(d1, section, intro, None).unwrap();
        b.push_quad(d2, section, appendix, None).unwrap();
        let report = b
            .intern_literal(RdfLiteral::simple("report".to_owned()))
            .unwrap();
        b.push_quad(d1, kind, report, None).unwrap();
        b.freeze().expect("freeze")
    }

    fn iri(local: &str) -> TermValue {
        TermValue::iri(format!("{EX}{local}"))
    }

    fn text(value: &str) -> TermValue {
        TermValue::Literal {
            lexical_form: value.to_owned(),
            datatype: "http://www.w3.org/2001/XMLSchema#string".to_owned(),
            language: None,
            direction: None,
        }
    }

    /// The two-row reference table `( ex:a ex:1 ) ( ex:b ex:2 )`, all modes served.
    fn split_table() -> MemoryRelation {
        MemoryRelation::new(
            1,
            1,
            vec![vec![iri("a"), iri("1")], vec![iri("b"), iri("2")]],
        )
        .expect("uniform rows")
    }

    fn registry_of(
        entries: Vec<(&str, Arc<dyn PropertyFunction>)>,
    ) -> PropertyFunctionRegistry<'static> {
        let mut registry = PropertyFunctionRegistry::new();
        for (iri, relation) in entries {
            registry.register(iri, relation);
        }
        registry
    }

    fn split_registry() -> PropertyFunctionRegistry<'static> {
        registry_of(vec![(PF_SPLIT, Arc::new(split_table()))])
    }

    /// Render one result cell: `<iri>` for an IRI, the lexical form for a literal,
    /// `_:label` for a blank, `UNBOUND` for an absent binding.
    fn cell(value: Option<&TermValue>) -> String {
        match value {
            None => "UNBOUND".to_owned(),
            Some(TermValue::Iri(i)) => format!("<{i}>"),
            Some(TermValue::Literal { lexical_form, .. }) => lexical_form.clone(),
            Some(TermValue::Blank { label, .. }) => format!("_:{label}"),
            Some(other) => format!("{other:?}"),
        }
    }

    /// Evaluate `query` over `dataset` with `registry` injected, in RESULT ORDER (never
    /// sorted — emission order is the property under test).
    fn run_on(
        dataset: &Arc<RdfDataset>,
        query: &str,
        registry: &PropertyFunctionRegistry<'_>,
    ) -> Result<(Vec<String>, Vec<Vec<String>>), String> {
        let engine = NativeSparqlEngine::new();
        let result = engine
            .query_with_options_view(
                &**dataset,
                SparqlRequest {
                    query,
                    base_iri: None,
                    substitutions: &[],
                },
                &crate::engine::QueryOptions {
                    env: &crate::extension_env::ExtensionEnv::over_relations(registry.clone())
                        .expect("the fixture declarations read cleanly"),
                    ..crate::engine::QueryOptions::EMPTY
                },
            )
            .map_err(|e| e.to_string())?;
        match result {
            SparqlResult::Solutions {
                variables, rows, ..
            } => Ok((
                variables,
                rows.iter()
                    .map(|row| row.iter().map(|c| cell(c.as_ref())).collect())
                    .collect(),
            )),
            SparqlResult::Boolean(b) => Ok((vec![], vec![vec![b.to_string()]])),
            SparqlResult::Graph(_) => Ok((vec![], vec![])),
        }
    }

    fn rows_of(query: &str, registry: &PropertyFunctionRegistry<'_>) -> Vec<Vec<String>> {
        run_on(&documents(), query, registry)
            .expect("query evaluates")
            .1
    }

    fn error_of(query: &str, registry: &PropertyFunctionRegistry<'_>) -> String {
        run_on(&documents(), query, registry).expect_err("query must be refused")
    }

    // ---- test relations ---------------------------------------------------

    #[test]
    fn contextual_mapped_inputs_execute_a_bound_only_registered_relation() {
        let relation = Arc::new(RecordingRelation::new(
            1,
            1,
            &["bf"],
            vec![vec![iri("a"), iri("1")]],
        ));
        let registry = registry_of(vec![(PF_LOOKUP, relation.clone())]);
        let env = crate::extension_env::ExtensionEnv::over_relations(registry).unwrap();
        let engine = NativeSparqlEngine::new();
        let dataset = documents();
        for (value, expected) in [("<http://example.org/a>", true), ("UNDEF", false)] {
            let query = format!(
                "SELECT ?answer WHERE {{ VALUES ?driver {{ {value} }} BIND(?driver AS ?renamed) ?renamed <{PF_LOOKUP}> ?answer }}"
            );
            let result = engine.query_rdflib_with_options_view(
                &*dataset,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &crate::engine::QueryOptions::EMPTY.with_env(&env),
                false,
            );
            if expected {
                let SparqlResult::Solutions {
                    variables, rows, ..
                } = result.expect("mapped bound mode executes")
                else {
                    panic!("solutions")
                };
                assert_eq!(variables, ["answer"]);
                assert_eq!(rows, [vec![Some(iri("1"))]]);
                assert_eq!(relation.calls(), ["bf"]);
            } else {
                assert!(
                    result.is_err(),
                    "unbound mapped input refuses bound-only mode"
                );
                assert_eq!(
                    relation.calls(),
                    ["bf"],
                    "refused neighbor never opens the relation"
                );
            }
        }
    }

    /// A relation whose declared modes are fixed by the constructor, recording the
    /// access pattern of every invocation it is opened with.
    #[derive(Debug)]
    struct RecordingRelation {
        arity: PfArity,
        modes: Vec<BindingPattern>,
        rows: Vec<PfRow>,
        /// Rows emitted per invocation under each declared mode, for tie-breaking.
        row_bound: u64,
        invocations: Mutex<Vec<String>>,
        volatility: Volatility,
    }

    impl RecordingRelation {
        fn new(subject: usize, object: usize, modes: &[&str], rows: Vec<PfRow>) -> Self {
            let row_bound = rows.len() as u64;
            Self {
                arity: PfArity::new(subject, object),
                modes: modes.iter().map(|m| BindingPattern::from_code(m)).collect(),
                rows,
                row_bound,
                invocations: Mutex::new(Vec::new()),
                volatility: Volatility::Stable,
            }
        }

        /// Override the declared row bound, which is the ORDERING pass's first
        /// tie-break — so two registries can declare different costs for identical
        /// tables.
        fn with_row_bound(mut self, bound: u64) -> Self {
            self.row_bound = bound;
            self
        }

        fn calls(&self) -> Vec<String> {
            self.invocations.lock().expect("uncontended").clone()
        }
    }

    impl PropertyFunction for RecordingRelation {
        fn volatility(&self) -> Volatility {
            self.volatility
        }

        fn arity(&self) -> PfArity {
            self.arity
        }

        fn modes(&self) -> &[BindingPattern] {
            &self.modes
        }

        fn rows_per_invocation(&self, _mode: BindingPattern) -> u64 {
            self.row_bound
        }

        fn open<'cursor>(
            &self,
            args: &PfArgs<'_>,
            _ceiling: Option<u64>,
        ) -> Result<Box<dyn PfCursor + 'cursor>, EvalError>
        where
            Self: 'cursor,
        {
            self.invocations
                .lock()
                .expect("uncontended")
                .push(args.mode().code());
            // The table is emitted VERBATIM, bound positions and all: a relation is
            // entitled to emit candidates and let the engine's equality filter cut the
            // ones that disagree, and this fixture exercises exactly that.
            Ok(Box::new(VecCursor {
                rows: self.rows.clone(),
                next: 0,
            }))
        }
    }

    /// A cursor over a fixed row vector.
    #[derive(Debug)]
    struct VecCursor {
        rows: Vec<PfRow>,
        next: usize,
    }

    impl PfCursor for VecCursor {
        fn next(&mut self) -> Result<Option<PfRow>, EvalError> {
            let row = self.rows.get(self.next).cloned();
            self.next += 1;
            Ok(row)
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn a_host_row_width_violation_is_operational_on_both_read_paths() {
        let registry = registry_of(vec![(
            PF_SPLIT,
            Arc::new(RecordingRelation::new(1, 1, &["ff"], vec![vec![iri("a")]])),
        )]);
        let env = crate::extension_env::ExtensionEnv::over_relations(registry).unwrap();
        let options = crate::engine::QueryOptions::new().with_env(&env);
        let dataset = documents();
        let engine = NativeSparqlEngine::new();
        let query = format!("SELECT ?s ?o WHERE {{ ?s <{PF_SPLIT}> ?o }}");
        let materialized = engine
            .query_with_options_view(
                &*dataset,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &options,
            )
            .expect_err("the host emitted one value for a two-value declaration");
        assert_eq!(materialized.code, EvalError::FUNCTION_OPERATIONAL_CODE);
        assert!(materialized.message.contains("emitted a row of 1 value"));

        let prepared = engine
            .prepare_query_with_options(&query, None, &options)
            .unwrap();
        let mut cursor = engine.open_call_cursor(&prepared, &options).unwrap();
        let on_demand = cursor
            .next_row(&*dataset)
            .expect_err("the cursor checks the same row");
        assert_eq!(on_demand.code(), Some(EvalError::FUNCTION_OPERATIONAL_CODE));
        assert!(on_demand.to_string().contains("emitted a row of 1 value"));
    }

    /// A relation that records the row ceiling of every invocation it is opened with.
    ///
    /// It emits its fixture rows with every BOUND position echoed back, so nothing it
    /// produces is dropped for disagreeing with an input — which keeps these tests about
    /// the ceiling and not about the equality filter.
    #[derive(Debug)]
    struct CeilingSpy {
        modes: [BindingPattern; 1],
        rows: Vec<PfRow>,
        echo_bound: bool,
        ceilings: Mutex<Vec<Option<u64>>>,
    }

    impl CeilingSpy {
        /// A 1/1 relation emitting `rows`, echoing bound positions.
        fn new(rows: Vec<PfRow>) -> Self {
            Self {
                modes: [PfArity::new(1, 1).all_free_mode()],
                rows,
                echo_bound: true,
                ceilings: Mutex::new(Vec::new()),
            }
        }

        /// The same, emitting its rows VERBATIM — for the repeated-variable call, where
        /// the point is that the engine's own filter cuts some of them.
        fn verbatim(rows: Vec<PfRow>) -> Self {
            Self {
                echo_bound: false,
                ..Self::new(rows)
            }
        }

        /// One row per invocation, `ex:r0`, for the shape tests.
        fn single() -> Self {
            Self::new(vec![vec![iri("w0"), iri("r0")]])
        }

        fn ceilings(&self) -> Vec<Option<u64>> {
            self.ceilings.lock().expect("uncontended").clone()
        }
    }

    impl PropertyFunction for CeilingSpy {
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
            self.rows.len() as u64
        }

        fn open<'cursor>(
            &self,
            args: &PfArgs<'_>,
            ceiling: Option<u64>,
        ) -> Result<Box<dyn PfCursor + 'cursor>, EvalError>
        where
            Self: 'cursor,
        {
            self.ceilings.lock().expect("uncontended").push(ceiling);
            let rows = self
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .enumerate()
                        .map(|(position, value)| match args.get(position) {
                            Some(bound) if self.echo_bound => bound.clone(),
                            Some(_) | None => value.clone(),
                        })
                        .collect()
                })
                .collect();
            Ok(Box::new(VecCursor { rows, next: 0 }))
        }
    }

    /// A relation that MINTS a term absent from the dataset: `?doc ex:tag ?label`
    /// emits the document's own IRI paired with a freshly-built literal.
    #[derive(Debug)]
    struct TaggingRelation {
        modes: [BindingPattern; 1],
    }

    impl TaggingRelation {
        fn new() -> Self {
            Self {
                modes: [PfArity::new(1, 1).all_free_mode()],
            }
        }
    }

    impl PropertyFunction for TaggingRelation {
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
            1
        }

        fn open<'cursor>(
            &self,
            args: &PfArgs<'_>,
            _ceiling: Option<u64>,
        ) -> Result<Box<dyn PfCursor + 'cursor>, EvalError>
        where
            Self: 'cursor,
        {
            let Some(TermValue::Iri(subject)) = args.get(0).cloned() else {
                // Nothing to tag: an unbound (or non-IRI) subject yields no rows.
                return Ok(Box::new(VecCursor {
                    rows: Vec::new(),
                    next: 0,
                }));
            };
            let label = text(&format!("tag:{subject}"));
            Ok(Box::new(VecCursor {
                rows: vec![vec![TermValue::Iri(subject), label]],
                next: 0,
            }))
        }
    }

    // ---- adornments -------------------------------------------------------

    #[test]
    fn ff_enumerates_the_whole_relation_in_emission_order() {
        let rows = rows_of(
            &format!("SELECT ?w ?p WHERE {{ ?w <{PF_SPLIT}> ?p }}"),
            &split_registry(),
        );
        assert_eq!(
            rows,
            vec![
                vec![
                    "<http://example.org/a>".to_owned(),
                    "<http://example.org/1>".to_owned()
                ],
                vec![
                    "<http://example.org/b>".to_owned(),
                    "<http://example.org/2>".to_owned()
                ],
            ]
        );
    }

    #[test]
    fn bf_looks_up_from_a_bound_subject() {
        let rows = rows_of(
            &format!("SELECT ?p WHERE {{ <{EX}b> <{PF_SPLIT}> ?p }}"),
            &split_registry(),
        );
        assert_eq!(rows, vec![vec!["<http://example.org/2>".to_owned()]]);
    }

    #[test]
    fn fb_looks_up_from_a_bound_object() {
        let rows = rows_of(
            &format!("SELECT ?w WHERE {{ ?w <{PF_SPLIT}> <{EX}1> }}"),
            &split_registry(),
        );
        assert_eq!(rows, vec![vec!["<http://example.org/a>".to_owned()]]);
    }

    #[test]
    fn bb_is_a_membership_test() {
        let registry = split_registry();
        assert_eq!(
            rows_of(
                &format!("ASK {{ <{EX}a> <{PF_SPLIT}> <{EX}1> }}"),
                &registry
            ),
            vec![vec!["true".to_owned()]]
        );
        assert_eq!(
            rows_of(
                &format!("ASK {{ <{EX}a> <{PF_SPLIT}> <{EX}2> }}"),
                &registry
            ),
            vec![vec!["false".to_owned()]]
        );
    }

    // ---- the FTS needle shape ---------------------------------------------

    /// `?doc ex:contains ("needle" ?score)` written BEFORE the data pattern that binds
    /// `?doc`, against a relation that can only be invoked with both the document and
    /// the needle bound. Textual order is infeasible; the prepare-time ordering makes
    /// it feasible, and the relation is invoked once per document with the needle bound.
    #[test]
    fn the_needle_shape_is_ordered_so_the_relation_is_invoked_bound() {
        let relation = Arc::new(RecordingRelation::new(
            1,
            2,
            // Subject (the document) and the needle must be bound; only the score is
            // computed.
            &["bbf"],
            vec![vec![iri("d1"), text("needle"), text("0.75")]],
        ));
        let registry = registry_of(vec![(PF_CONTAINS, relation.clone())]);
        let rows = rows_of(
            &format!(
                "SELECT ?doc ?score WHERE {{ \
                 ?doc <{PF_CONTAINS}> (\"needle\" ?score) . \
                 ?doc <{EX}section> <{EX}intro> }}"
            ),
            &registry,
        );
        assert_eq!(
            rows,
            vec![vec![
                "<http://example.org/d1>".to_owned(),
                "0.75".to_owned()
            ]],
            "the score the relation computed reaches the answer"
        );
        assert_eq!(
            relation.calls(),
            vec!["bbf".to_owned()],
            "exactly one invocation, per document the data pattern bound, with the \
             document AND the needle bound"
        );
    }

    #[test]
    fn a_needle_relation_that_can_enumerate_is_still_invoked_once_per_document() {
        // The same query against a relation that ALSO declares the document-free mode:
        // the ordering still schedules the data pattern first, because a data atom is
        // always at least as bound-making as a call and can never be infeasible.
        let relation = Arc::new(RecordingRelation::new(
            1,
            2,
            &["fbf"],
            vec![vec![iri("d1"), text("needle"), text("0.75")]],
        ));
        let registry = registry_of(vec![(PF_CONTAINS, relation.clone())]);
        let rows = rows_of(
            &format!(
                "SELECT ?doc ?score WHERE {{ \
                 ?doc <{PF_CONTAINS}> (\"needle\" ?score) . \
                 ?doc <{EX}section> <{EX}intro> }}"
            ),
            &registry,
        );
        assert_eq!(
            rows,
            vec![vec![
                "<http://example.org/d1>".to_owned(),
                "0.75".to_owned()
            ]]
        );
        assert_eq!(relation.calls(), vec!["bbf".to_owned()]);
    }

    // ---- the row ceiling --------------------------------------------------

    #[test]
    fn a_correlated_call_is_opened_with_the_lateral_s_row_ceiling() {
        // The shape the parser builds for a call written after a data pattern:
        // `Lateral(Bgp, PropertyFunction)`. The ceiling belongs to the Lateral — the
        // dispatch emits that node's output rows — and reaches the relation through the
        // fusion. Before this it never arrived at all, and the "tell the index that ten
        // rows matter" licence fired only for a call standing on its own.
        let spy = Arc::new(CeilingSpy::single());
        let registry = registry_of(vec![(PF_SPLIT, spy.clone())]);
        let rows = rows_of(
            &format!("SELECT ?s ?x WHERE {{ ?s <{EX}section> ?o . ?s <{PF_SPLIT}> ?x }} LIMIT 2"),
            &registry,
        );
        assert_eq!(rows.len(), 2, "two documents, one relation row each");
        assert_eq!(
            spy.ceilings(),
            vec![Some(2), Some(1)],
            "the first invocation may serve the whole LIMIT; the second is offered what \
             the first left, because the accumulated bag is the node's output"
        );
    }

    #[test]
    fn a_standalone_call_is_opened_with_its_own_row_ceiling() {
        // The other shape: nothing written before the call, so the node IS the plan node
        // the ceiling was recorded at. It is driven over the identity table, hence one
        // invocation.
        let spy = Arc::new(CeilingSpy::new(vec![
            vec![iri("w0"), iri("r0")],
            vec![iri("w1"), iri("r1")],
            vec![iri("w2"), iri("r2")],
        ]));
        let registry = registry_of(vec![(PF_SPLIT, spy.clone())]);
        let rows = rows_of(
            &format!("SELECT ?w ?p WHERE {{ ?w <{PF_SPLIT}> ?p }} LIMIT 2"),
            &registry,
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(spy.ceilings(), vec![Some(2)]);
    }

    #[test]
    fn a_call_under_a_sort_is_offered_no_ceiling() {
        // `ORDER BY` + `LIMIT` is a top-k problem: the row that sorts first can be
        // produced last, so no prefix of this node's output is the answer's prefix and
        // the plan licenses nothing. The guard that withholds it is the same certificate
        // that grants it above — see `crate::governor::soundness`.
        let spy = Arc::new(CeilingSpy::single());
        let registry = registry_of(vec![(PF_SPLIT, spy.clone())]);
        let rows = rows_of(
            &format!(
                "SELECT ?s ?x WHERE {{ ?s <{EX}section> ?o . ?s <{PF_SPLIT}> ?x }} \
                 ORDER BY ?s LIMIT 2"
            ),
            &registry,
        );
        assert_eq!(
            rows.len(),
            2,
            "the answer is unchanged; only the licence is"
        );
        assert_eq!(
            spy.ceilings(),
            vec![None, None],
            "a ceiling under a sort would let a relation stop before producing the row \
             that sorts first"
        );
    }

    /// Three rows, so a branch bounded at two can be observed to have been bounded.
    fn three_row_spy() -> Arc<CeilingSpy> {
        Arc::new(CeilingSpy::new(vec![
            vec![iri("w0"), iri("r0")],
            vec![iri("w1"), iri("r1")],
            vec![iri("w2"), iri("r2")],
        ]))
    }

    /// The multi-producer stratum shape: one sub-`SELECT` per relation, unioned under a
    /// common candidate name, each arm bounded by its own `LIMIT` and the whole bounded
    /// again on the outside.
    fn two_branch_unit(branch_limit: Option<u32>) -> String {
        let limit = branch_limit.map_or_else(String::new, |n| format!(" LIMIT {n}"));
        let outer = branch_limit.map_or_else(String::new, |n| format!("\nLIMIT {n}"));
        format!(
            "SELECT ?candidate WHERE {{\n  \
             {{ SELECT (?c0 AS ?candidate) WHERE {{ ( ?c0 ) <{PF_SPLIT}> ( ?c1 ) }}{limit} }}\n  \
             UNION\n  \
             {{ SELECT (?c0 AS ?candidate) WHERE {{ ( ?c0 ) <{PF_LOOKUP}> ( ?c1 ) }}{limit} }}\n\
             }}{outer}"
        )
    }

    #[test]
    fn each_union_branch_offers_its_own_limit_as_the_ceiling() {
        // A `UNION` propagates no ceiling — it interleaves two sequences, so no prefix of
        // one arm bounds the whole's first `k`. The arm's OWN `LIMIT` is a different
        // claim, and a sound one whatever stands above it, so it re-seeds the descent
        // below itself. Before that, the outer `LIMIT` claimed the pushdown and every
        // relation in a two-arm stratum was asked to rank its entire input.
        let left = three_row_spy();
        let right = three_row_spy();
        let registry = registry_of(vec![
            (PF_SPLIT, left.clone() as Arc<dyn PropertyFunction>),
            (PF_LOOKUP, right.clone() as Arc<dyn PropertyFunction>),
        ]);
        let rows = rows_of(&two_branch_unit(Some(2)), &registry);
        assert_eq!(
            rows.len(),
            2,
            "the answer is the outer bound's; only the licence below it is at issue"
        );
        assert_eq!(left.ceilings(), vec![Some(2)], "the left arm's own LIMIT 2");
        assert_eq!(
            right.ceilings(),
            vec![Some(2)],
            "the right arm's own LIMIT 2"
        );
    }

    /// The same two-arm shape, but with each arm's object position carrying a
    /// **constant** rather than a free variable.
    ///
    /// A bound position is not decoration here: the engine withholds the ceiling
    /// from calls whose filtering it cannot ask a relation to account for (see
    /// `a_repeated_variable_withholds_the_ceiling_from_the_relation`), so "the
    /// arm's own `LIMIT` reaches the relation" has to be asserted separately for
    /// a call that carries one. This is the arm shape a ranked-retrieval compiler
    /// emits — the request's needle rendered into the relation's argument — and
    /// the reason the pushdown defect was first seen from there.
    fn two_branch_unit_with_constants(branch_limit: u32) -> String {
        format!(
            "SELECT ?candidate WHERE {{\n  \
             {{ SELECT (?c0 AS ?candidate) WHERE {{ ( ?c0 ) <{PF_SPLIT}> ( <{EX}r0> ) }} \
             LIMIT {branch_limit} }}\n  \
             UNION\n  \
             {{ SELECT (?c0 AS ?candidate) WHERE {{ ( ?c0 ) <{PF_LOOKUP}> ( <{EX}r0> ) }} \
             LIMIT {branch_limit} }}\n\
             }}\nLIMIT {branch_limit}"
        )
    }

    #[test]
    fn a_union_branch_carrying_a_constant_still_offers_its_own_limit() {
        // The constant is filtered against by the engine, and `CeilingSpy` echoes
        // bound positions, so every row it emits agrees with the argument it was
        // handed — the condition under which the licence is offered at all. The
        // arm's own `LIMIT` must therefore still reach it, exactly as it does for
        // the all-free call above.
        let left = three_row_spy();
        let right = three_row_spy();
        let registry = registry_of(vec![
            (PF_SPLIT, left.clone() as Arc<dyn PropertyFunction>),
            (PF_LOOKUP, right.clone() as Arc<dyn PropertyFunction>),
        ]);
        let rows = rows_of(&two_branch_unit_with_constants(2), &registry);
        assert_eq!(
            rows.len(),
            2,
            "the answer is the outer bound's; only the licence below it is at issue"
        );
        assert_eq!(
            left.ceilings(),
            vec![Some(2)],
            "the left arm is opened once, with its own LIMIT 2"
        );
        assert_eq!(
            right.ceilings(),
            vec![Some(2)],
            "and so is the right, rather than being asked to rank its whole input"
        );
    }

    #[test]
    fn a_union_branch_with_no_limit_anywhere_is_offered_no_ceiling() {
        // The neighbouring case that must NOT acquire one. With no `Slice` in the plan
        // there is no bound to re-seed from, so both relations are asked for everything
        // and both answer with everything — the over-refusal mirror of the bug above
        // would be a ceiling invented here, which would silently drop rows the query asks
        // for.
        let left = three_row_spy();
        let right = three_row_spy();
        let registry = registry_of(vec![
            (PF_SPLIT, left.clone() as Arc<dyn PropertyFunction>),
            (PF_LOOKUP, right.clone() as Arc<dyn PropertyFunction>),
        ]);
        let rows = rows_of(&two_branch_unit(None), &registry);
        assert_eq!(rows.len(), 6, "three rows from each unbounded arm");
        assert_eq!(left.ceilings(), vec![None]);
        assert_eq!(right.ceilings(), vec![None]);
    }

    #[test]
    fn a_repeated_variable_withholds_the_ceiling_from_the_relation() {
        // `?x <rel> ?x` hands the relation two FREE positions. It cannot know they must
        // agree, so a licence to stop after `k` rows would be counted against rows this
        // engine then drops — and a stop at the first, dropped, row would report an empty
        // answer for a query that has one.
        let spy = Arc::new(CeilingSpy::verbatim(vec![
            vec![iri("a"), iri("1")],
            vec![iri("c"), iri("c")],
        ]));
        let registry = registry_of(vec![(PF_SPLIT, spy.clone())]);
        let rows = rows_of(
            &format!("SELECT ?x WHERE {{ ?x <{PF_SPLIT}> ?x }} LIMIT 1"),
            &registry,
        );
        assert_eq!(rows, vec![vec!["<http://example.org/c>".to_owned()]]);
        assert_eq!(
            spy.ceilings(),
            vec![None],
            "the engine withholds a ceiling it would have to trust the relation to \
             account for against something the relation was never told"
        );

        // The same call against the reference relation, which DOES honour a ceiling: the
        // answer is the same, which it would not be if the ceiling had been offered.
        let table = MemoryRelation::new(
            1,
            1,
            vec![vec![iri("a"), iri("1")], vec![iri("c"), iri("c")]],
        )
        .expect("uniform rows");
        let rows = rows_of(
            &format!("SELECT ?x WHERE {{ ?x <{PF_SPLIT}> ?x }} LIMIT 1"),
            &registry_of(vec![(PF_SPLIT, Arc::new(table))]),
        );
        assert_eq!(
            rows,
            vec![vec!["<http://example.org/c>".to_owned()]],
            "a relation that stopped after one emitted row would have emitted only the \
             row the repeated variable rejects, and the answer would be empty"
        );
    }

    #[test]
    fn a_ceiling_honouring_relation_answers_the_same_query() {
        // The end-to-end oracle for the licence: a hundred-row table under a LIMIT 3,
        // correlated so the ceiling arrives through the fused Lateral. The reference
        // relation stops generating at the ceiling; the answer must still be the first
        // three rows the unbounded scan would have produced.
        let rows: Vec<PfRow> = (0..100)
            .map(|i| vec![iri("d1"), iri(&format!("r{i:03}"))])
            .collect();
        let table = MemoryRelation::new(1, 1, rows).expect("uniform rows");
        let registry = registry_of(vec![(PF_SPLIT, Arc::new(table))]);
        let query = format!("SELECT ?x WHERE {{ ?s <{EX}kind> ?k . ?s <{PF_SPLIT}> ?x }}");

        let all = rows_of(&query, &registry);
        assert_eq!(all.len(), 100, "the unbounded answer is the whole table");

        let limited = rows_of(&format!("{query} LIMIT 3"), &registry);
        assert_eq!(
            limited,
            all[..3].to_vec(),
            "the ceiling changes how much of the table is scanned, never the answer"
        );
    }

    // ---- filtering, order, consistency ------------------------------------

    #[test]
    fn a_bound_output_position_filters_the_relation_s_rows() {
        // The relation ignores its bound positions and emits both table rows every
        // time; the engine's equality filter is what cuts the mismatch.
        let relation = Arc::new(RecordingRelation::new(
            1,
            1,
            &["ff"],
            vec![vec![iri("a"), iri("1")], vec![iri("b"), iri("2")]],
        ));
        let registry = registry_of(vec![(PF_SPLIT, relation)]);
        let rows = rows_of(
            &format!("SELECT ?w WHERE {{ ?w <{PF_SPLIT}> <{EX}2> }}"),
            &registry,
        );
        assert_eq!(
            rows,
            vec![vec!["<http://example.org/b>".to_owned()]],
            "the row whose object is ex:1 disagrees with the bound object and is dropped"
        );
    }

    #[test]
    fn multi_row_output_keeps_the_relation_s_emission_order() {
        let relation = Arc::new(RecordingRelation::new(
            0,
            1,
            &["f"],
            vec![vec![iri("z")], vec![iri("a")], vec![iri("m")]],
        ));
        let registry = registry_of(vec![(PF_SPLIT, relation)]);
        let rows = rows_of(
            &format!("SELECT ?x WHERE {{ () <{PF_SPLIT}> ?x }}"),
            &registry,
        );
        assert_eq!(
            rows,
            vec![
                vec!["<http://example.org/z>".to_owned()],
                vec!["<http://example.org/a>".to_owned()],
                vec!["<http://example.org/m>".to_owned()],
            ],
            "emitted order is preserved verbatim, never sorted"
        );
    }

    #[test]
    fn a_repeated_variable_enforces_equality_and_filters_rather_than_errors() {
        let relation = Arc::new(RecordingRelation::new(
            1,
            1,
            &["ff"],
            vec![
                vec![iri("a"), iri("a")],
                vec![iri("a"), iri("b")],
                vec![iri("c"), iri("c")],
            ],
        ));
        let registry = registry_of(vec![(PF_SPLIT, relation)]);
        let rows = rows_of(
            &format!("SELECT ?x WHERE {{ ?x <{PF_SPLIT}> ?x }}"),
            &registry,
        );
        assert_eq!(
            rows,
            vec![
                vec!["<http://example.org/a>".to_owned()],
                vec!["<http://example.org/c>".to_owned()],
            ],
            "the inconsistent row is an ordinary non-match, not a failure"
        );
    }

    #[test]
    fn a_blank_node_argument_binds_consistently_and_is_projected_away() {
        let relation = Arc::new(RecordingRelation::new(
            1,
            2,
            &["fff"],
            vec![
                // The blank appears twice, so only a row agreeing with itself survives.
                vec![iri("a"), iri("a"), iri("1")],
                vec![iri("b"), iri("c"), iri("2")],
            ],
        ));
        let registry = registry_of(vec![(PF_SPLIT, relation)]);
        let (variables, rows) = run_on(
            &documents(),
            &format!("SELECT * WHERE {{ _:shared <{PF_SPLIT}> (_:shared ?out) }}"),
            &registry,
        )
        .expect("query evaluates");
        assert_eq!(
            variables,
            vec!["out".to_owned()],
            "a blank-node argument is a non-distinguished variable: it is never a column"
        );
        assert_eq!(rows, vec![vec!["<http://example.org/1>".to_owned()]]);
    }

    // ---- admission --------------------------------------------------------

    #[test]
    fn an_unregistered_iri_under_a_configured_namespace_is_refused_before_evaluation() {
        // A CALLER-DECLARED namespace (not the registry-derived exact-IRI set) still
        // claims every IRI under it: a call whose specific IRI nothing supplies is
        // refused before evaluation.
        let env = crate::extension_env::ExtensionEnv::over_options(crate::ParserOptions {
            extension_fn_namespaces: vec![],
            property_fn_namespaces: vec![format!("{EX}pf/")],
            property_fn_iris: Vec::new(),
        })
        .expect("environment over declared parser options");
        let engine = NativeSparqlEngine::new();
        let error = engine
            .query_with_options_view(
                &documents(),
                SparqlRequest {
                    query: &format!("SELECT ?w WHERE {{ ?w <{PF_SPLIT}x> ?p }}"),
                    base_iri: None,
                    substitutions: &[],
                },
                &crate::engine::QueryOptions {
                    env: &env,
                    ..crate::engine::QueryOptions::EMPTY
                },
            )
            .expect_err("nothing is registered under the configured namespace");
        assert_eq!(error.code, "native-sparql-property-function");
        let message = error.to_string();
        assert!(
            message.contains("no property function is registered")
                && message.contains(&format!("{PF_SPLIT}x")),
            "got {message}"
        );
    }

    /// The data-predicate-hijack regression, at the registry-injection layer this
    /// module owns: registering `PF_SPLIT` must not hijack the DIFFERENT, merely
    /// prefix-sharing IRI `PF_SPLIT`+`x` into a call. `query_with_options_view` with
    /// only `property_functions` populated (unlike the test above) configures NO
    /// caller namespace — the only seam in
    /// scope is the registry-derived exact-IRI set — so `PF_SPLIT`+`x` stays an
    /// ordinary triple pattern and the query evaluates against the graph, which
    /// holds no such predicate, rather than hard-erroring as unregistered.
    #[test]
    fn a_sibling_iri_that_merely_shares_a_registered_iri_s_prefix_is_ordinary_data() {
        let rows = rows_of(
            &format!("SELECT ?w ?p WHERE {{ ?w <{PF_SPLIT}x> ?p }}"),
            &split_registry(),
        );
        assert!(
            rows.is_empty(),
            "the dataset holds no <{PF_SPLIT}x> triple, and the call is never made: {rows:?}"
        );
    }

    #[test]
    fn a_call_with_no_registry_at_all_is_the_unregistered_case() {
        let env = crate::extension_env::ExtensionEnv::over_options(crate::ParserOptions {
            extension_fn_namespaces: vec![],
            property_fn_namespaces: vec![format!("{EX}pf/")],
            property_fn_iris: Vec::new(),
        })
        .expect("environment over declared parser options");
        let engine = NativeSparqlEngine::new();
        let error = engine
            .query_with_options_view(
                &documents(),
                SparqlRequest {
                    query: &format!("SELECT ?w WHERE {{ ?w <{PF_SPLIT}> ?p }}"),
                    base_iri: None,
                    substitutions: &[],
                },
                &crate::engine::QueryOptions {
                    env: &env,
                    ..crate::engine::QueryOptions::EMPTY
                },
            )
            .expect_err("a configured namespace with nothing registered cannot evaluate");
        assert_eq!(error.code, "native-sparql-property-function");
        let message = error.to_string();
        assert!(
            message.contains("no property function is registered"),
            "got {message}"
        );
    }

    #[test]
    fn an_arity_mismatch_names_both_arities() {
        let message = error_of(
            &format!("SELECT ?w WHERE {{ ?w <{PF_SPLIT}> (?p ?q) }}"),
            &split_registry(),
        );
        assert!(
            message.contains("declared with 1 subject / 1 object")
                && message.contains("supplies 1 subject / 2 object"),
            "got {message}"
        );
    }

    #[test]
    fn a_chain_with_no_feasible_order_names_the_stuck_call() {
        // The relation can only be invoked with its subject bound, and nothing in the
        // group can ever bind it.
        let relation = Arc::new(RecordingRelation::new(
            1,
            1,
            &["bf"],
            vec![vec![iri("a"), iri("1")]],
        ));
        let registry = registry_of(vec![(PF_LOOKUP, relation)]);
        let message = error_of(
            &format!("SELECT ?w ?p WHERE {{ ?w <{PF_LOOKUP}> ?p }}"),
            &registry,
        );
        assert!(
            message.contains("no feasible evaluation order"),
            "got {message}"
        );
        assert!(message.contains(PF_LOOKUP), "got {message}");
        assert!(message.contains("`ff`"), "got {message}");
        assert!(message.contains("free position(s) 0, 1"), "got {message}");
        assert!(message.contains("[bf]"), "got {message}");
    }

    #[test]
    fn a_sibling_pattern_makes_the_same_call_feasible() {
        // The identical relation and query, with one data pattern that binds `?w`: the
        // order exists, so the query runs. This is what proves the refusal above is
        // about feasibility rather than about the relation.
        let relation = Arc::new(RecordingRelation::new(
            1,
            1,
            &["bf"],
            vec![vec![iri("d1"), iri("1")]],
        ));
        let registry = registry_of(vec![(PF_LOOKUP, relation.clone())]);
        let rows = rows_of(
            &format!("SELECT ?p WHERE {{ ?w <{PF_LOOKUP}> ?p . ?w <{EX}section> <{EX}intro> }}"),
            &registry,
        );
        assert_eq!(rows, vec![vec!["<http://example.org/1>".to_owned()]]);
        assert_eq!(relation.calls(), vec!["bf".to_owned()]);
    }

    /// The nested-call planning-window regression: a call NESTED inside an earlier atom's own subtree (here,
    /// a `UNION` arm's own one-call chain) must be planned against the bound set THAT
    /// ATOM was itself CHOSEN against — never the fully-accumulated set left behind
    /// once every atom in the enclosing chain has committed.
    ///
    /// The outer chain has three atoms, in this TEXTUAL order: an unrelated, always-
    /// feasible call to `PF_SPLIT` (written first so its own `Lateral` anchors the
    /// chain the parser assembles — this is what makes the group a `collect_chain`
    /// chain at all, rather than an opaque node the planner rebuilds child by child,
    /// which is already correct and does not exercise this bug); a
    /// `UNION` whose each arm is its own nested call to `PF_LOOKUP` (subject-bound
    /// only, `bf`); and a `Bgp` that binds `?x`. The two non-call atoms (`UNION`,
    /// `Bgp`) tie on the ordering key's first two components — a data atom always
    /// sorts ahead of a call — so the tie-break falls to TEXTUAL position and the
    /// `UNION` is scheduled BEFORE the `Bgp` that binds `?x`. The nested call inside
    /// the `UNION`'s arms therefore genuinely cannot see `?x` bound: nothing the outer
    /// chain has committed by the time it runs supplies it.
    ///
    /// Before the fix, the rebuild loop planned every atom — including the `UNION` —
    /// against the FINAL bound set (which, by the time the selection loop finished,
    /// held `?x` from the `Bgp` atom committed AFTER it). The nested call was wrongly
    /// admitted at prepare time as feasible, an admission the evaluator cannot honor:
    /// `?x` is unbound when the `UNION`'s `Lateral` actually runs, and the failure
    /// surfaced later as a per-row `admit_mode` hard error instead of a prepare-time
    /// refusal. After the fix, each atom is planned against the snapshot `bound` held
    /// BEFORE it was chosen, so the nested call is (correctly) found infeasible and the
    /// whole query is refused HERE, at prepare time, naming `PF_LOOKUP` — never opening
    /// a cursor.
    #[test]
    fn a_call_nested_inside_an_earlier_atom_is_planned_against_its_own_bound_set() {
        let lookup = Arc::new(RecordingRelation::new(
            1,
            1,
            &["bf"],
            vec![vec![iri("d1"), iri("1")]],
        ));
        let trigger = Arc::new(RecordingRelation::new(0, 1, &["f"], vec![vec![iri("t1")]]));
        let registry = registry_of(vec![
            (PF_LOOKUP, lookup.clone() as Arc<dyn PropertyFunction>),
            (PF_SPLIT, trigger as Arc<dyn PropertyFunction>),
        ]);
        let message = error_of(
            &format!(
                "SELECT ?x ?p WHERE {{ \
                 () <{PF_SPLIT}> ?dummy . \
                 {{ ?x <{PF_LOOKUP}> ?p }} UNION {{ ?x <{PF_LOOKUP}> ?p }} . \
                 ?x <{EX}kind> \"report\" }}"
            ),
            &registry,
        );
        assert!(
            message.contains("no feasible evaluation order"),
            "the nested call must be refused at PREPARE time, not left to a per-row \
             `admit_mode` failure: got {message}"
        );
        assert!(message.contains(PF_LOOKUP), "got {message}");
        assert!(
            !message.contains("cannot serve the invocation"),
            "this must be the prepare-time ordering diagnostic, never the per-row \
             admit_mode message that a wrongly-admitted plan would surface instead: \
             got {message}"
        );
        assert!(
            lookup.calls().is_empty(),
            "a query refused at prepare time never opens a cursor: {:?}",
            lookup.calls()
        );
    }

    // ---- the seam is off by default ---------------------------------------

    #[test]
    fn with_no_registry_the_same_triple_is_an_ordinary_bgp_pattern() {
        // `ex:d1 ex:kind "report"` is data. Spelled with no property-function
        // configuration anywhere, it matches data exactly as it always did — and the
        // query text is identical to one that would be a call under a registry.
        let engine = NativeSparqlEngine::new();
        let query = format!("SELECT ?k WHERE {{ <{EX}d1> <{EX}kind> ?k }}");
        let plain = engine
            .query(
                &documents(),
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
            )
            .expect("an unconfigured engine evaluates it as data");
        let empty_registry = PropertyFunctionRegistry::new();
        let with_empty = run_on(&documents(), &query, &empty_registry).expect("evaluates");
        let plain_rows = match plain {
            SparqlResult::Solutions { rows, .. } => rows
                .iter()
                .map(|row| row.iter().map(|c| cell(c.as_ref())).collect::<Vec<_>>())
                .collect::<Vec<_>>(),
            other => panic!("expected solutions, got {other:?}"),
        };
        assert_eq!(plain_rows, vec![vec!["report".to_owned()]]);
        assert_eq!(
            with_empty.1, plain_rows,
            "an empty registry is indistinguishable from none"
        );
    }

    // ---- correlated EXISTS ------------------------------------------------

    #[test]
    fn a_call_inside_a_correlated_exists_sees_the_outer_binding() {
        let relation = Arc::new(RecordingRelation::new(
            1,
            1,
            &["bf"],
            vec![vec![iri("d1"), iri("1")]],
        ));
        let registry = registry_of(vec![(PF_LOOKUP, relation.clone())]);
        let rows = rows_of(
            &format!(
                "SELECT ?doc WHERE {{ ?doc <{EX}section> ?s . \
                 FILTER EXISTS {{ ?doc <{PF_LOOKUP}> ?p }} }}"
            ),
            &registry,
        );
        assert_eq!(
            rows,
            vec![vec!["<http://example.org/d1>".to_owned()]],
            "only the document the relation has a row for survives the EXISTS"
        );
        assert!(
            relation.calls().iter().all(|mode| mode == "bf"),
            "every invocation was made with the outer document bound: {:?}",
            relation.calls()
        );
    }

    // ---- SERVICE forwarding -----------------------------------------------

    #[test]
    fn a_call_inside_a_service_body_is_refused_at_the_forwarding_boundary() {
        let registry = split_registry();
        let message = error_of(
            &format!("SELECT ?w WHERE {{ SERVICE <{EX}endpoint> {{ ?w <{PF_SPLIT}> ?p }} }}"),
            &registry,
        );
        assert!(
            message.contains("property-function call inside a SERVICE body"),
            "got {message}"
        );
    }

    #[test]
    fn a_call_inside_a_silent_service_body_is_refused_too() {
        let registry = split_registry();
        let message = error_of(
            &format!(
                "SELECT ?w WHERE {{ SERVICE SILENT <{EX}endpoint> {{ ?w <{PF_SPLIT}> ?p }} }}"
            ),
            &registry,
        );
        assert!(
            message.contains("property-function call inside a SERVICE body"),
            "SILENT promises an empty result from a failed endpoint, never a wrong one \
             from a misread query: {message}"
        );
    }

    // ---- minting under a parallel arm -------------------------------------

    #[test]
    fn a_minted_term_survives_reinterning_under_a_forced_parallel_union() {
        // The relation mints a literal absent from the dataset, so the row that carries
        // it is a `Computed` scratch id. Under a forced-parallel `UNION` each arm runs
        // against its own forked context, and the minted cell must be re-interned into
        // the parent's scratch space (`parallel::portable_row` /
        // `reintern_minted_row`) — otherwise the id would resolve to the wrong value.
        let registry = registry_of(vec![(PF_TAG, Arc::new(TaggingRelation::new()))]);
        let query = format!(
            "SELECT ?doc ?label WHERE {{ \
             {{ ?doc <{EX}section> <{EX}intro> . ?doc <{PF_TAG}> ?label }} \
             UNION \
             {{ ?doc <{EX}section> <{EX}appendix> . ?doc <{PF_TAG}> ?label }} }}"
        );
        let dataset = documents();
        let parallel = {
            let _guard = crate::parallel::force_parallel_for_test(true);
            run_on(&dataset, &query, &registry).expect("evaluates")
        };
        let sequential = {
            let _guard = crate::parallel::force_parallel_for_test(false);
            run_on(&dataset, &query, &registry).expect("evaluates")
        };
        assert_eq!(
            parallel.1,
            vec![
                vec![
                    "<http://example.org/d1>".to_owned(),
                    "tag:http://example.org/d1".to_owned(),
                ],
                vec![
                    "<http://example.org/d2>".to_owned(),
                    "tag:http://example.org/d2".to_owned(),
                ],
            ],
            "each arm's minted label resolves to the value that arm produced"
        );
        assert_eq!(
            parallel, sequential,
            "forced-parallel and forced-sequential evaluation are byte-identical"
        );
    }

    // ---- truncation -------------------------------------------------------

    /// Evaluate `query` under `governors` with `registry` injected.
    fn run_governed(
        query: &str,
        registry: &PropertyFunctionRegistry<'_>,
        governors: &crate::governor::QueryGovernors,
    ) -> crate::GovernedOutcome {
        let engine = NativeSparqlEngine::new();
        let dataset = documents();
        let state = Arc::new(crate::governor::GovernorState::new(governors));
        engine
            .query_governed_in_operation(
                &*dataset,
                SparqlRequest {
                    query,
                    base_iri: None,
                    substitutions: &[],
                },
                &crate::QueryOptions {
                    env: &crate::extension_env::ExtensionEnv::over_relations(registry.clone())
                        .expect("the fixture declarations read cleanly"),
                    ..crate::QueryOptions::EMPTY
                },
                &state,
            )
            .expect("a governor trip is an outcome, never an error")
    }

    #[test]
    fn a_row_budget_below_the_relation_s_output_truncates_deterministically() {
        let relation = Arc::new(RecordingRelation::new(
            0,
            1,
            &["f"],
            vec![vec![iri("r1")], vec![iri("r2")], vec![iri("r3")]],
        ));
        let registry = registry_of(vec![(PF_SPLIT, relation)]);
        let query = format!("SELECT ?x WHERE {{ () <{PF_SPLIT}> ?x }}");

        let complete = run_governed(&query, &registry, &crate::governor::QueryGovernors::METERED);
        assert!(complete.tripped().is_none(), "the metered run completes");

        // An answer cap below the relation's output: the answer is the FIRST two rows,
        // in emission order, and it is certified as a positional prefix.
        let capped = run_governed(
            &query,
            &registry,
            &crate::governor::QueryGovernors::UNBOUNDED.with_max_answers(2),
        );
        let crate::GovernedOutcome::BudgetExhausted(exhausted) = capped else {
            panic!("an answer cap below the relation's output must truncate");
        };
        let crate::PartialAnswers::Certain(partial) = &exhausted.partial else {
            panic!("a truncated leaf's rows are a certified lower bound: {exhausted:?}");
        };
        assert!(partial.is_positional_prefix());
        let SparqlResult::Solutions { rows, .. } = partial.result() else {
            panic!("expected solutions");
        };
        let rendered: Vec<Vec<String>> = rows
            .iter()
            .map(|row| row.iter().map(|c| cell(c.as_ref())).collect())
            .collect();
        assert_eq!(
            rendered,
            vec![
                vec!["<http://example.org/r1>".to_owned()],
                vec!["<http://example.org/r2>".to_owned()],
            ],
            "the prefix is the relation's first rows in its own emission order"
        );

        // Deterministic: the same budget over the same query is the same answer.
        let again = run_governed(
            &query,
            &registry,
            &crate::governor::QueryGovernors::UNBOUNDED.with_max_answers(2),
        );
        assert_eq!(
            again.tripped(),
            exhausted.evidence.tripped(),
            "the same budget trips the same governor"
        );
    }

    #[test]
    fn a_correlated_call_under_an_answer_cap_reports_the_same_prefix_as_an_uncapped_run() {
        // The answer cap reaches the fused dispatch as a row ceiling of cap + 1 — one row
        // past what the answer can use, which is what tells "exactly full" from
        // "overflowed". The differential statement is the one that matters: capping must
        // change how much of the relation runs, never WHICH rows come back.
        let relation = Arc::new(CeilingSpy::new(vec![
            vec![iri("d"), iri("r0")],
            vec![iri("d"), iri("r1")],
            vec![iri("d"), iri("r2")],
        ]));
        let registry = registry_of(vec![(PF_SPLIT, relation.clone())]);
        let query = format!("SELECT ?x WHERE {{ ?s <{EX}section> ?o . ?s <{PF_SPLIT}> ?x }}");

        let complete = rows_of(&query, &registry);
        assert_eq!(complete.len(), 6, "two documents, three relation rows each");
        assert_eq!(
            relation.ceilings(),
            vec![None, None],
            "the uncapped run drives both documents under no ceiling at all"
        );

        let capped = run_governed(
            &query,
            &registry,
            &crate::governor::QueryGovernors::UNBOUNDED.with_max_answers(2),
        );
        let crate::GovernedOutcome::BudgetExhausted(exhausted) = capped else {
            panic!("an answer cap below the correlated output must truncate");
        };
        let crate::PartialAnswers::Certain(partial) = &exhausted.partial else {
            panic!("the surviving rows are a certified lower bound: {exhausted:?}");
        };
        let SparqlResult::Solutions { rows, .. } = partial.result() else {
            panic!("expected solutions");
        };
        let rendered: Vec<Vec<String>> = rows
            .iter()
            .map(|row| row.iter().map(|c| cell(c.as_ref())).collect())
            .collect();
        assert_eq!(
            rendered,
            complete[..2].to_vec(),
            "the capped answer is the uncapped answer's first rows, verbatim"
        );
        assert_eq!(
            relation.ceilings(),
            vec![None, None, Some(3)],
            "the capped run added ONE invocation, opened at cap + 1: the ceiling stopped \
             the drive inside the first document's block instead of driving the second"
        );
    }

    // ---- admission --------------------------------------------------------

    #[test]
    fn a_relation_that_declares_more_rows_than_the_cell_ceiling_is_refused_before_it_runs() {
        // The cell ceiling is the one governor that must act BEFORE the work rather than
        // after it: by the time a meter can report a materialized bag, the bag is in
        // memory. A relation's bag is not predicted from any index, so the only prediction
        // there is is the relation's own declaration — which is exactly why the
        // declaration is held to an upper-bound honesty contract.
        let declared = 1_000_000_u64;
        let relation = Arc::new(
            RecordingRelation::new(0, 1, &["f"], vec![vec![iri("r1")], vec![iri("r2")]])
                .with_row_bound(declared),
        );
        let registry = registry_of(vec![(PF_SPLIT, relation.clone())]);
        let query = format!("SELECT ?x WHERE {{ () <{PF_SPLIT}> ?x }}");

        let refused = run_governed(
            &query,
            &registry,
            &crate::governor::QueryGovernors::UNBOUNDED.with_max_intermediate_cells(10),
        );
        assert_eq!(
            refused.tripped(),
            Some(TrippedGovernor::Refused {
                dimension: purrdf_core::ResourceDimension::IntermediateCells,
                limit: 10,
                // One flattened argument position, invoked once against the identity
                // table: the composition rule's leaf case, stated exactly.
                estimate: declared,
            }),
            "a declared bound above the ceiling is a refusal carrying the ESTIMATE, never a \
             consumption nothing measured"
        );
        assert!(
            relation.calls().is_empty(),
            "a refused plan opens no cursor: admission acts before the allocation, not after"
        );

        // The same query, the same ceiling, an honest small declaration: admitted, and the
        // relation runs. An estimate is what decides admission, so a truthful one is what
        // gets a caller their answer.
        let modest = Arc::new(
            RecordingRelation::new(0, 1, &["f"], vec![vec![iri("r1")], vec![iri("r2")]])
                .with_row_bound(2),
        );
        let admitted = run_governed(
            &query,
            &registry_of(vec![(PF_SPLIT, modest.clone())]),
            &crate::governor::QueryGovernors::UNBOUNDED.with_max_intermediate_cells(10),
        );
        assert_eq!(
            admitted.tripped(),
            None,
            "2 cells sit inside a 10-cell ceiling"
        );
        assert_eq!(
            modest.calls(),
            vec!["f".to_owned()],
            "the relation really ran"
        );
    }

    // ---- the plan cache ---------------------------------------------------

    #[test]
    fn two_registries_do_not_share_a_plan_cache_entry() {
        // Two calls, both feasible from the start, so the ORDER between them is decided
        // purely by the first tie-break: the lowest declared `rows_per_invocation`. The
        // two registries below carry identical tables and declare opposite costs, so the
        // plan differs while the query text does not — which is exactly the case a cache
        // key without the registry's fingerprint would get wrong.
        let engine = NativeSparqlEngine::new();
        let dataset = documents();
        let query = format!("SELECT ?x ?y WHERE {{ () <{PF_SPLIT}> ?x . () <{PF_LOOKUP}> ?y }}");
        fn request(query: &str) -> SparqlRequest<'_> {
            SparqlRequest {
                query,
                base_iri: None,
                substitutions: &[],
            }
        }
        let table = |first: &str, second: &str| vec![vec![iri(first)], vec![iri(second)]];
        let registry_with = |split_bound: u64, lookup_bound: u64| {
            registry_of(vec![
                (
                    PF_SPLIT,
                    Arc::new(
                        RecordingRelation::new(0, 1, &["f"], table("x1", "x2"))
                            .with_row_bound(split_bound),
                    ) as Arc<dyn PropertyFunction>,
                ),
                (
                    PF_LOOKUP,
                    Arc::new(
                        RecordingRelation::new(0, 1, &["f"], table("y1", "y2"))
                            .with_row_bound(lookup_bound),
                    ) as Arc<dyn PropertyFunction>,
                ),
            ])
        };
        let rows_under = |registry: &PropertyFunctionRegistry<'_>| {
            let result = engine
                .query_with_options_view(
                    &*dataset,
                    request(&query),
                    &crate::engine::QueryOptions {
                        env: &crate::extension_env::ExtensionEnv::over_relations(registry.clone())
                            .expect("the fixture declarations read cleanly"),
                        ..crate::engine::QueryOptions::EMPTY
                    },
                )
                .expect("evaluates");
            let SparqlResult::Solutions { rows, .. } = result else {
                panic!("expected solutions");
            };
            rows.iter()
                .map(|row| row.iter().map(|c| cell(c.as_ref())).collect::<Vec<_>>())
                .collect::<Vec<_>>()
        };

        // `split` is the cheaper call, so it is the outer one: its rows vary slowest.
        let split_first = rows_under(&registry_with(1, 2));
        assert_eq!(
            split_first,
            vec![
                vec![
                    "<http://example.org/x1>".to_owned(),
                    "<http://example.org/y1>".to_owned()
                ],
                vec![
                    "<http://example.org/x1>".to_owned(),
                    "<http://example.org/y2>".to_owned()
                ],
                vec![
                    "<http://example.org/x2>".to_owned(),
                    "<http://example.org/y1>".to_owned()
                ],
                vec![
                    "<http://example.org/x2>".to_owned(),
                    "<http://example.org/y2>".to_owned()
                ],
            ]
        );

        // The SAME engine and the SAME query text, with the costs reversed: `lookup` is
        // now the outer call, so the row order is transposed. A stale plan would repeat
        // the order above.
        let lookup_first = rows_under(&registry_with(2, 1));
        assert_eq!(
            lookup_first,
            vec![
                vec![
                    "<http://example.org/x1>".to_owned(),
                    "<http://example.org/y1>".to_owned()
                ],
                vec![
                    "<http://example.org/x2>".to_owned(),
                    "<http://example.org/y1>".to_owned()
                ],
                vec![
                    "<http://example.org/x1>".to_owned(),
                    "<http://example.org/y2>".to_owned()
                ],
                vec![
                    "<http://example.org/x2>".to_owned(),
                    "<http://example.org/y2>".to_owned()
                ],
            ],
            "the second registry's declarations produced its own order"
        );

        // Re-running the first configuration reproduces its own order, so the two are
        // cached independently rather than the last one winning.
        assert_eq!(rows_under(&registry_with(1, 2)), split_first);
    }

    // ---- the shape's column provenance ------------------------------------

    /// `query` parsed with `PF_TAG` read as a call.
    fn shaped(query: &str) -> Query {
        let options = purrdf_sparql_algebra::ParserOptions {
            property_fn_iris: vec![PF_TAG.to_owned()],
            ..purrdf_sparql_algebra::ParserOptions::default()
        };
        purrdf_sparql_algebra::SparqlParser::new()
            .parse_query_with(query, &options)
            .expect("the fixture query parses")
    }

    /// `query` with `rebind` wrapped around the pattern beneath its root projection.
    fn rebound(query: &Query, rebind: impl FnOnce(GraphPattern) -> GraphPattern) -> Query {
        let Query::Select {
            pattern,
            dataset,
            base_iri,
            version,
        } = query.clone()
        else {
            panic!("a SELECT");
        };
        let GraphPattern::Project { inner, variables } = pattern else {
            panic!("a projection at the root");
        };
        Query::Select {
            pattern: GraphPattern::Project {
                inner: Child::new(rebind(inner.into_inner())),
                variables,
            },
            dataset,
            base_iri,
            version,
        }
    }

    /// **A node binding a variable its operand already binds replaces the column: a
    /// computed value leaves it no source, a renaming gives it the renamed column's.**
    ///
    /// The parser refuses every such rebinding a text can write, so the algebra is
    /// built by hand: an `Extend` over `?c` where the call already bound `?c`. The
    /// evaluator overwrites the column, so the call is not a source of what the
    /// column then holds — and a second column of the same name, carrying the call's
    /// provenance beside the overwritten value, is exactly the defect this pins.
    /// The neighbours: the unwrapped query keeps its call; a renaming `Extend` of
    /// `?c` from the call's other variable keeps a source, that variable's; and the
    /// same rebinding of a variable the operand does not bind is a fresh column.
    #[test]
    fn a_rebinding_replaces_the_column_it_overwrites() {
        let plain = shaped(&format!(
            "SELECT ?c ?t WHERE {{ ( ?c ) <{PF_TAG}> ( ?t ) }}"
        ));
        let sources = |query: &Query, column: &str| {
            CallReadShape::of(query)
                .expect("a SELECT")
                .sources_of(column)
                .map(|alternatives| {
                    alternatives
                        .into_iter()
                        .map(|alternative| {
                            alternative
                                .into_iter()
                                .map(|source| source.variable().as_str().to_owned())
                                .collect::<Vec<_>>()
                        })
                        .collect::<Vec<_>>()
                })
                .map_err(|refusal| refusal.reason())
        };
        assert_eq!(sources(&plain, "c"), Ok(vec![vec!["c".to_owned()]]));

        let computed = rebound(&plain, |inner| GraphPattern::Extend {
            inner: Child::new(inner),
            variable: Variable::new("c"),
            expression: Expression::NamedNode(NamedNode::new_unchecked(format!("{EX}intruder"))),
        });
        let refused = sources(&computed, "c").expect_err("the call is no source of ?c now");
        assert!(refused.contains(COMPUTED), "{refused}");
        assert_eq!(
            CallReadShape::of(&computed)
                .expect("a SELECT")
                .columns
                .len(),
            2,
            "one ?c column and one ?t column, never a second ?c"
        );

        let renamed = rebound(&plain, |inner| GraphPattern::Extend {
            inner: Child::new(inner),
            variable: Variable::new("c"),
            expression: Expression::Variable(Variable::new("t")),
        });
        assert_eq!(
            sources(&renamed, "c"),
            Ok(vec![vec!["t".to_owned()]]),
            "the renamed column's source, carried by ?t"
        );

        let fresh = rebound(&plain, |inner| GraphPattern::Extend {
            inner: Child::new(inner),
            variable: Variable::new("t2"),
            expression: Expression::Variable(Variable::new("c")),
        });
        assert_eq!(sources(&fresh, "c"), Ok(vec![vec!["c".to_owned()]]));
    }

    /// **The same replacement holds under a `GROUP BY` and through an aggregate or an
    /// `UNFOLD` target, and a `UNION` of calls keeps one alternative per branch.**
    #[test]
    fn group_keys_aggregates_and_unions_are_read_per_node() {
        let sources = |query: &str, column: &str| {
            CallReadShape::of(&shaped(query))
                .expect("a SELECT")
                .sources_of(column)
                .map(|alternatives| alternatives.iter().map(Vec::len).collect::<Vec<_>>())
                .map_err(|refusal| refusal.reason())
        };
        // A plain key and a renaming condition keep the call.
        for query in [
            format!("SELECT ?c WHERE {{ ( ?c ) <{PF_TAG}> ( ?t ) }} GROUP BY ?c"),
            format!("SELECT ?k WHERE {{ ( ?c ) <{PF_TAG}> ( ?t ) }} GROUP BY (?c AS ?k)"),
        ] {
            let column = if query.contains("?k") { "k" } else { "c" };
            assert_eq!(sources(&query, column), Ok(vec![1]), "{query}");
        }
        // A computed condition does not.
        let refused = sources(
            &format!("SELECT ?k WHERE {{ ( ?c ) <{PF_TAG}> ( ?t ) }} GROUP BY (STR(?c) AS ?k)"),
            "k",
        )
        .expect_err("a computed key");
        assert!(refused.contains(COMPUTED), "{refused}");
        // Two branches, each a call: two alternatives. A VALUES branch: none.
        assert_eq!(
            sources(
                &format!(
                    "SELECT ?c WHERE {{ {{ ( ?c ) <{PF_TAG}> ( \"a\" ) }} UNION \
                     {{ ( ?c ) <{PF_TAG}> ( \"b\" ) }} }}"
                ),
                "c"
            ),
            Ok(vec![1, 1])
        );
        let refused = sources(
            &format!(
                "SELECT ?c WHERE {{ {{ ( ?c ) <{PF_TAG}> ( \"a\" ) }} UNION \
                 {{ VALUES ?c {{ <{EX}intruder> }} }} }}"
            ),
            "c",
        )
        .expect_err("a VALUES branch");
        assert!(refused.contains("a UNION"), "{refused}");
        // A union joined with a call: that call joined into each branch's alternative.
        assert_eq!(
            sources(
                &format!(
                    "SELECT ?c WHERE {{ {{ ( ?c ) <{PF_TAG}> ( \"a\" ) }} UNION \
                     {{ ( ?c ) <{PF_TAG}> ( \"b\" ) }} ( ?c ) <{PF_TAG}> ( \"z\" ) }}"
                ),
                "c"
            ),
            Ok(vec![2, 2])
        );
    }

    /// **A call's driving patterns are the conjuncts planned before it that reach its
    /// other variables, and only those.**
    ///
    /// Read off the plan, which is where a call's join is ordered: `?cfg ex:needle ?q`
    /// binds the call's `?q`, and `?cfg ex:on true` reaches it through `?cfg`;
    /// `?c ex:tag ?x` reaches the call only through the column's own variable, and
    /// `?z ex:other ?y` not at all. A call no pattern precedes has none.
    #[test]
    fn a_calls_driving_patterns_are_the_conjuncts_reaching_its_inputs() {
        let registry = registry_of(vec![(PF_TAG, Arc::new(split_table()))]);
        let env = crate::extension_env::ExtensionEnv::over_relations(registry)
            .expect("the fixture declarations read cleanly");
        let prepare = |query: &str| {
            NativeSparqlEngine::new()
                .prepare_query_with_options(
                    query,
                    None,
                    &crate::engine::QueryOptions {
                        env: &env,
                        ..crate::engine::QueryOptions::EMPTY
                    },
                )
                .expect("the fixture query prepares")
        };
        let prepared = prepare(&format!(
            "SELECT ?c WHERE {{ {{ ?cfg <{EX}needle> ?q }} {{ ?cfg <{EX}on> true }} \
             {{ ?c <{EX}tag> ?x }} {{ ?z <{EX}other> ?y }} ( ?c ) <{PF_TAG}> ( ?q ) }}"
        ));
        let shape = prepared.call_read_shape().expect("a SELECT");
        let alternatives = shape.sources_of("c").expect("the call binds ?c");
        let [alternative] = alternatives.as_slice() else {
            panic!("one alternative: {alternatives:?}");
        };
        let [source] = alternative.as_slice() else {
            panic!("one call: {alternative:?}");
        };
        // The four groups merge into one basic graph pattern; its two reaching
        // triples are kept, as one pattern, and the other two are not.
        let driving = source
            .driving_pattern()
            .expect("the needle drives the call");
        assert!(
            matches!(driving, GraphPattern::Bgp { patterns } if patterns.len() == 2),
            "{driving:#?}"
        );
        let driving = format!("{driving:?}");
        assert!(
            driving.contains("/needle>") && driving.contains("/on>"),
            "{driving}"
        );
        assert!(
            !driving.contains("/tag>") && !driving.contains("/other>"),
            "{driving}"
        );
        assert_eq!(
            source
                .driven_variables()
                .iter()
                .map(|variable| variable.as_str())
                .collect::<Vec<_>>(),
            vec!["q"]
        );

        let prepared = prepare(&format!(
            "SELECT ?c WHERE {{ ( ?c ) <{PF_TAG}> ( \"q\" ) }}"
        ));
        let shape = prepared.call_read_shape().expect("a SELECT");
        let alternatives = shape.sources_of("c").expect("the call binds ?c");
        assert_eq!(alternatives[0][0].driving_pattern(), None);
        assert_eq!(alternatives[0][0].driven_variables(), &[] as &[&Variable]);
    }

    /// **A `LATERAL` whose right operand is not a call drives the call as one pattern,
    /// written as the text wrote it; a frame inside another is rebuilt inside a
    /// `LATERAL` of it; a pattern in a `GRAPH` is read in it; and a sub-`SELECT` the
    /// `LATERAL` injects a variable into is driven with that injection reproduced.**
    ///
    /// Each is the implied-pattern rule of [`ColumnSource::driving_pattern`] read off
    /// the plan. The correlated right operand `?z ex:needle ?q FILTER(?z = ?y)` read
    /// alone, `?y` unbound, is empty; kept inside the `LATERAL` beside `?w ex:on ?y`,
    /// it is the text's own relation. The sub-`SELECT` projecting `?y` has it injected
    /// by the `LATERAL` around it: the pattern mentioning it is kept, after the frame
    /// binding `?y` projected to `?y` alone — and its neighbour, projecting no `?y`,
    /// reads `?y` as its own unbound variable, which the pattern read alone
    /// reproduces, so nothing is carried in. A needle the `LATERAL` injects is driven
    /// by the frame around alone; and a `GRAPH ?g` around a sub-`SELECT` not
    /// projecting `?g` is read under a fresh name, since the `?g` inside is another
    /// variable.
    #[test]
    fn a_correlated_lateral_drives_its_call_whole_and_in_its_own_frame() {
        let registry = registry_of(vec![(PF_TAG, Arc::new(split_table()))]);
        let env = crate::extension_env::ExtensionEnv::over_relations(registry)
            .expect("the fixture declarations read cleanly");
        let driving = |query: &str| -> Option<GraphPattern> {
            let prepared = NativeSparqlEngine::new()
                .prepare_query_with_options(
                    query,
                    None,
                    &crate::engine::QueryOptions {
                        env: &env,
                        ..crate::engine::QueryOptions::EMPTY
                    },
                )
                .unwrap_or_else(|error| panic!("{query}: prepares: {error:?}"));
            let shape = prepared.call_read_shape().expect("a SELECT");
            let alternatives = shape.sources_of("c").expect("the call binds ?c");
            alternatives[0][0].driving_pattern().cloned()
        };
        let correlated = format!("?z <{EX}needle> ?q FILTER(?z = ?y)");
        let call = format!("( ?c ) <{PF_TAG}> ( ?q )");

        // The correlated right operand, kept inside its LATERAL with the left.
        let whole = driving(&format!(
            "SELECT ?c WHERE {{ ?w <{EX}on> ?y LATERAL {{ {correlated} }} {call} }}"
        ))
        .expect("the LATERAL drives the call");
        let GraphPattern::Lateral { left, right } = &whole else {
            panic!("the LATERAL, whole: {whole:#?}");
        };
        assert!(
            matches!(&**left, GraphPattern::Bgp { patterns } if patterns.len() == 1),
            "{whole:#?}"
        );
        assert!(
            matches!(&**right, GraphPattern::Filter { .. }),
            "{whole:#?}"
        );

        // A frame inside the LATERAL's right, beside the call: rebuilt as a LATERAL of
        // the frame above it, whose `?y` it compares against.
        let nested = driving(&format!(
            "SELECT ?c WHERE {{ ?w <{EX}on> ?y LATERAL {{ {{ {correlated} }} {call} }} }}"
        ))
        .expect("both frames drive the call");
        let GraphPattern::Lateral { left, right } = &nested else {
            panic!("two frames: {nested:#?}");
        };
        assert!(
            matches!(&**left, GraphPattern::Bgp { .. })
                && matches!(&**right, GraphPattern::Filter { .. }),
            "{nested:#?}"
        );

        // In a GRAPH: read in it.
        let graphed = driving(&format!(
            "SELECT ?c WHERE {{ GRAPH <{EX}g> {{ ?cfg <{EX}needle> ?q . {call} }} }}"
        ))
        .expect("the needle drives the call");
        assert!(
            matches!(&graphed, GraphPattern::Graph { inner, .. }
                if matches!(&**inner, GraphPattern::Bgp { .. })),
            "{graphed:#?}"
        );

        // A sub-SELECT the LATERAL injects `?y` into: the pattern reading it is kept,
        // after the frame binding `?y`, projected to it. Its neighbour, which does not
        // project `?y`, keeps it alone.
        let carried = driving(&format!(
            "SELECT ?c WHERE {{ ?w <{EX}on> ?y LATERAL {{ SELECT ?c ?y WHERE {{ {{ {correlated} \
             }} {call} }} }} }}"
        ))
        .expect("the injected ?y is reproduced");
        let GraphPattern::Lateral { left, right } = &carried else {
            panic!("the scope around, then the sub-SELECT's own: {carried:#?}");
        };
        assert!(
            matches!(&**left, GraphPattern::Project { inner, variables }
                if variables.iter().map(Variable::as_str).eq(["y"])
                    && matches!(&**inner, GraphPattern::Bgp { patterns } if patterns.len() == 1))
                && matches!(&**right, GraphPattern::Filter { .. }),
            "{carried:#?}"
        );
        let local = driving(&format!(
            "SELECT ?c WHERE {{ ?w <{EX}on> ?y LATERAL {{ SELECT ?c WHERE {{ {{ {correlated} \
             }} {call} }} }} }}"
        ))
        .expect("the sub-SELECT's own ?y is read alone as the text reads it");
        assert!(matches!(&local, GraphPattern::Filter { .. }), "{local:#?}");

        // The needle itself injected: the frame around drives the call, projected to
        // the needle.
        let injected = driving(&format!(
            "SELECT ?c WHERE {{ ?w <{EX}needle> ?q LATERAL {{ SELECT ?c ?q WHERE {{ {call} }} \
             }} }}"
        ))
        .expect("the injected needle is reproduced");
        assert!(
            matches!(&injected, GraphPattern::Project { variables, .. }
                if variables.iter().map(Variable::as_str).eq(["q"])),
            "{injected:#?}"
        );

        // Under a GRAPH whose variable the sub-SELECT does not project: the triple's
        // own `?g` is the sub-SELECT's, and the GRAPH is read under another name.
        let renamed = driving(&format!(
            "SELECT ?c WHERE {{ GRAPH ?g {{ SELECT ?c WHERE {{ ?g <{EX}needle> ?q . {call} }} }} \
             }}"
        ))
        .expect("the needle drives the call");
        let GraphPattern::Graph { name, inner } = &renamed else {
            panic!("read in a GRAPH: {renamed:#?}");
        };
        assert!(
            matches!(name, NamedNodePattern::Variable(name) if name.as_str() == "g_0"),
            "{renamed:#?}"
        );
        assert!(
            matches!(&**inner, GraphPattern::Bgp { patterns }
                if matches!(&patterns[..], [triple]
                    if triple.subject == TermPattern::Variable(Variable::new("g")))),
            "{renamed:#?}"
        );
    }
}

/// The argument walks, the read-shape walk and the spine, predicate and call-variable
/// walks against recursive readings of the same input, over generated shapes, and at
/// a depth no recursive reading could reach on a small stack.
#[cfg(test)]
mod walk_tests {
    use purrdf_core::{TermBox, TermValue};
    use purrdf_sparql_algebra::{
        BlankNode, Chain, Child, Expression, Function, GraphPattern, Literal, NamedNode,
        NamedNodePattern, OrderExpression, PropertyFunctionCall, PropertyPathExpression,
        TermPattern, TriplePattern, Variable,
    };

    use super::{
        Arg, Barrier, COMPUTED, CallContext, Enclosing, LostSource, OneCall, Provenance, ShapeWalk,
        arg_value, bind_column, call_variables, compile_arg, conjunction, extended,
        filter_reads_row_by_row, join_read, lateral_atoms, node_kind, optional, slot_for,
        triple_is_ground, unify_term, union, unobserved_positions,
    };
    use crate::DetHashMap;
    use crate::error::EvalError;
    use crate::solution::VarSchema;

    const EX: &str = "http://example.org/";
    const DEPTH: usize = 100_000;
    const SMALL_STACK: usize = 128 * 1024;

    // ── The recursive references ───────────────────────────────────────────────────

    fn reference_compile_arg(
        term: &TermPattern,
        slots: &mut DetHashMap<Variable, usize>,
        schema: &mut VarSchema,
        slot_cols: &mut Vec<Option<usize>>,
        slot_seed: &mut Vec<Option<usize>>,
        input: &VarSchema,
    ) -> Result<Arg, EvalError> {
        match term {
            TermPattern::NamedNode(_) | TermPattern::Literal(_) => Ok(Arg::Constant(
                crate::convert::ground_term_pattern_to_value(term, "a property-function call")?,
            )),
            TermPattern::Variable(variable) => Ok(Arg::Slot(slot_for(
                variable.clone(),
                true,
                slots,
                schema,
                slot_cols,
                slot_seed,
                input,
            ))),
            TermPattern::BlankNode(blank) => Ok(Arg::Slot(slot_for(
                crate::bgp::blank_var(blank.as_str()),
                false,
                slots,
                schema,
                slot_cols,
                slot_seed,
                input,
            ))),
            TermPattern::Triple(triple) => {
                if reference_triple_is_ground(triple) {
                    return Ok(Arg::Constant(
                        crate::convert::ground_triple_pattern_to_value(
                            triple,
                            "a property-function call",
                        )?,
                    ));
                }
                let predicate = match &triple.predicate {
                    NamedNodePattern::NamedNode(node) => {
                        Arg::Constant(crate::convert::named_node_to_value(node))
                    }
                    NamedNodePattern::Variable(variable) => Arg::Slot(slot_for(
                        variable.clone(),
                        true,
                        slots,
                        schema,
                        slot_cols,
                        slot_seed,
                        input,
                    )),
                };
                let subject = reference_compile_arg(
                    &triple.subject,
                    slots,
                    schema,
                    slot_cols,
                    slot_seed,
                    input,
                )?;
                let object = reference_compile_arg(
                    &triple.object,
                    slots,
                    schema,
                    slot_cols,
                    slot_seed,
                    input,
                )?;
                Ok(Arg::Triple([
                    subject.into(),
                    predicate.into(),
                    object.into(),
                ]))
            }
        }
    }

    fn reference_triple_is_ground(triple: &TriplePattern) -> bool {
        fn term_is_ground(term: &TermPattern) -> bool {
            match term {
                TermPattern::NamedNode(_) | TermPattern::Literal(_) => true,
                TermPattern::Variable(_) | TermPattern::BlankNode(_) => false,
                TermPattern::Triple(triple) => reference_triple_is_ground(triple),
            }
        }
        term_is_ground(&triple.subject)
            && matches!(triple.predicate, NamedNodePattern::NamedNode(_))
            && term_is_ground(&triple.object)
    }

    fn reference_unobserved_positions(
        args: &[Arg],
        slot_cols: &[Option<usize>],
        slot_seed: &[Option<usize>],
    ) -> Vec<bool> {
        fn count(arg: &Arg, occurrences: &mut [usize]) {
            match arg {
                Arg::Constant(_) => {}
                Arg::Slot(slot) => occurrences[*slot] += 1,
                Arg::Triple(parts) => {
                    for part in parts {
                        count(part, occurrences);
                    }
                }
            }
        }
        let mut occurrences = vec![0_usize; slot_cols.len()];
        for arg in args {
            count(arg, &mut occurrences);
        }
        args.iter()
            .map(|arg| match arg {
                Arg::Slot(slot) => {
                    slot_cols[*slot].is_none()
                        && slot_seed[*slot].is_none()
                        && occurrences[*slot] == 1
                }
                Arg::Constant(_) | Arg::Triple(_) => false,
            })
            .collect()
    }

    fn reference_arg_value(arg: &Arg, seed: &[Option<TermValue>]) -> Option<TermValue> {
        match arg {
            Arg::Constant(value) => Some(value.clone()),
            Arg::Slot(slot) => seed[*slot].clone(),
            Arg::Triple(parts) => {
                let s = reference_arg_value(&parts[0], seed)?;
                let p = reference_arg_value(&parts[1], seed)?;
                let o = reference_arg_value(&parts[2], seed)?;
                Some(TermValue::Triple {
                    s: TermBox::new(s),
                    p: TermBox::new(p),
                    o: TermBox::new(o),
                })
            }
        }
    }

    fn reference_unify_term(
        arg: &Arg,
        value: &TermValue,
        values: &mut [Option<TermValue>],
    ) -> bool {
        match arg {
            Arg::Constant(constant) => constant == value,
            Arg::Slot(slot) => match &values[*slot] {
                Some(existing) => existing == value,
                None => {
                    values[*slot] = Some(value.clone());
                    true
                }
            },
            Arg::Triple(parts) => match value {
                TermValue::Triple { s, p, o } => {
                    reference_unify_term(&parts[0], s, values)
                        && reference_unify_term(&parts[1], p, values)
                        && reference_unify_term(&parts[2], o, values)
                }
                _ => false,
            },
        }
    }

    fn reference_lateral_atoms<'q>(
        pattern: &'q GraphPattern,
        frame: usize,
        graphs: &[NamedNodePattern],
        context: &mut Vec<super::ContextAtom<'q>>,
    ) {
        match pattern {
            GraphPattern::Join { left, right } => {
                reference_lateral_atoms(left, frame, graphs, context);
                reference_lateral_atoms(right, frame, graphs, context);
            }
            GraphPattern::Lateral { left, right }
                if matches!(**right, GraphPattern::PropertyFunction(_)) =>
            {
                reference_lateral_atoms(left, frame, graphs, context);
                context.push(super::ContextAtom {
                    pattern: right,
                    graphs: graphs.to_vec(),
                    frame,
                    call: true,
                });
            }
            GraphPattern::Bgp { patterns } if patterns.is_empty() => {}
            atom => context.push(super::ContextAtom {
                pattern: atom,
                graphs: graphs.to_vec(),
                frame,
                call: false,
            }),
        }
    }

    fn reference_filter_reads_row_by_row(expr: &Expression) -> Result<(), LostSource> {
        use crate::governor::soundness::{ExpressionPart, visit_expression_parts};
        let mut refused: Result<(), LostSource> = Ok(());
        visit_expression_parts(expr, &mut |part| {
            refused = match part {
                ExpressionPart::Sub(sub) => reference_filter_reads_row_by_row(sub),
                ExpressionPart::Exists(_) => Err(LostSource {
                    operator: "exists",
                    detail: "embeds EXISTS",
                }),
                ExpressionPart::Call(Function::Custom(_)) => Err(LostSource {
                    operator: "custom-function",
                    detail: "calls a custom function",
                }),
                ExpressionPart::Call(function)
                    if crate::parallel::function_is_builtin_stateful(function) =>
                {
                    Err(LostSource {
                        operator: "query-state",
                        detail: "calls a builtin that draws per-query state",
                    })
                }
                ExpressionPart::Call(_) => Ok(()),
            };
            refused.is_err()
        });
        refused
    }

    fn reference_call_variables<'q>(
        term: &'q TermPattern,
        visible: &mut Vec<(&'q Variable, Option<&'q Variable>)>,
    ) {
        fn record<'q>(
            variable: &'q Variable,
            visible: &mut Vec<(&'q Variable, Option<&'q Variable>)>,
        ) {
            if !visible.iter().any(|(name, _)| *name == variable) {
                visible.push((variable, Some(variable)));
            }
        }
        match term {
            TermPattern::Variable(variable) => record(variable, visible),
            TermPattern::Triple(triple) => {
                if let NamedNodePattern::Variable(variable) = &triple.predicate {
                    record(variable, visible);
                }
                reference_call_variables(&triple.subject, visible);
                reference_call_variables(&triple.object, visible);
            }
            TermPattern::NamedNode(_) | TermPattern::Literal(_) | TermPattern::BlankNode(_) => {}
        }
    }

    impl<'q> ShapeWalk<'q> {
        fn reference_walk(
            &mut self,
            pattern: &'q GraphPattern,
        ) -> (Vec<Provenance<'q>>, Result<OneCall<'q>, Barrier>) {
            match pattern {
                GraphPattern::PropertyFunction(call) => {
                    let index = self.calls.len();
                    self.calls.push(call);
                    self.contexts.push(self.context.clone());
                    let mut visible = Vec::new();
                    for term in call.subject_args.iter().chain(&call.object_args) {
                        call_variables(term, &mut visible);
                    }
                    let columns = visible
                        .into_iter()
                        .map(|(variable, _)| Provenance {
                            name: variable.clone(),
                            always: true,
                            sources: vec![vec![(index, variable)]],
                            lost: None,
                        })
                        .collect();
                    (
                        columns,
                        Ok(OneCall {
                            call,
                            operators: Vec::new(),
                        }),
                    )
                }
                GraphPattern::Project { inner, .. } | GraphPattern::ProjectStar { inner, .. } => {
                    let variables = pattern.projected_names().expect("projection names");
                    let mut carried: Vec<Variable> = Vec::new();
                    for name in self
                        .context
                        .bound()
                        .into_iter()
                        .chain(self.context.carried().iter().cloned())
                    {
                        if variables.contains(&name) && !carried.contains(&name) {
                            carried.push(name);
                        }
                    }
                    let enclosing = (!carried.is_empty()).then(|| {
                        Box::new(Enclosing {
                            context: self.context.clone(),
                            carried,
                        })
                    });
                    let outer = std::mem::replace(
                        &mut self.context,
                        CallContext {
                            atoms: Vec::new(),
                            enclosing,
                        },
                    );
                    let outer_graphs = self.graphs.clone();
                    for at in 0..self.graphs.len() {
                        if let NamedNodePattern::Variable(name) = &self.graphs[at]
                            && !variables.contains(name)
                        {
                            let name = name.clone();
                            let renamed = self.fresh(&name);
                            self.graphs[at] = NamedNodePattern::Variable(renamed);
                        }
                    }
                    let outer_frame = std::mem::take(&mut self.frame);
                    let (below, read) = self.reference_walk(inner);
                    self.context = outer;
                    self.frame = outer_frame;
                    self.graphs = outer_graphs;
                    let columns = variables
                        .iter()
                        .filter_map(|variable| below.iter().find(|column| column.name == *variable))
                        .cloned()
                        .collect();
                    (columns, extended(read, pattern))
                }
                GraphPattern::Slice { inner, start, .. } => {
                    let (columns, read) = self.reference_walk(inner);
                    let read = if *start == 0 {
                        extended(read, pattern)
                    } else {
                        Err(Barrier::Offset(*start))
                    };
                    (columns, read)
                }
                GraphPattern::Filter { inner, expr } => {
                    let (columns, read) = self.reference_walk(inner);
                    let read = match filter_reads_row_by_row(expr) {
                        Ok(()) => extended(read, pattern),
                        Err(why) => Err(Barrier::Filter(why)),
                    };
                    (columns, read)
                }
                GraphPattern::Distinct { inner } | GraphPattern::Reduced { inner } => {
                    let (columns, _) = self.reference_walk(inner);
                    (columns, Err(Barrier::Node(node_kind(pattern))))
                }
                GraphPattern::OrderBy { inner, .. } => {
                    let (columns, _) = self.reference_walk(inner);
                    (columns, Err(Barrier::Node("OrderBy")))
                }
                GraphPattern::Extend {
                    inner,
                    variable,
                    expression,
                } => {
                    let (mut columns, read) = self.reference_walk(inner);
                    let (column, read) = match expression {
                        Expression::Variable(source) => (
                            columns
                                .iter()
                                .find(|column| column.name == *source)
                                .map(|column| Provenance {
                                    name: variable.clone(),
                                    ..column.clone()
                                }),
                            extended(read, pattern),
                        ),
                        _ => (
                            Some(Provenance {
                                name: variable.clone(),
                                always: false,
                                sources: Vec::new(),
                                lost: Some(LostSource {
                                    operator: "computed",
                                    detail: COMPUTED,
                                }),
                            }),
                            Err(Barrier::Bind),
                        ),
                    };
                    match column {
                        Some(column) => bind_column(&mut columns, column),
                        None => columns.retain(|column| column.name != *variable),
                    }
                    (columns, read)
                }
                GraphPattern::Join { left, right } => {
                    let (left_columns, _) = self.reference_walk(left);
                    let (right_columns, right_read) = self.reference_walk(right);
                    let read = join_read(pattern, left, right_read);
                    (conjunction(left_columns, right_columns), read)
                }
                GraphPattern::Apply {
                    left,
                    right,
                    policy,
                } => {
                    let (left_columns, _) = self.reference_walk(left);
                    let (right_columns, _) = self.reference_walk(right);
                    let columns = if policy.optional.is_some() {
                        optional(left_columns, right_columns)
                    } else {
                        conjunction(left_columns, right_columns)
                    };
                    (columns, Err(Barrier::Apply))
                }
                GraphPattern::Lateral { left, right } => {
                    let (left_columns, _) = self.reference_walk(left);
                    let depth = self.context.atoms.len();
                    lateral_atoms(left, self.frame, &self.graphs, &mut self.context.atoms);
                    self.frame += 1;
                    let (right_columns, right_read) = self.reference_walk(right);
                    self.frame -= 1;
                    self.context.atoms.truncate(depth);
                    let read = join_read(pattern, left, right_read);
                    (conjunction(left_columns, right_columns), read)
                }
                GraphPattern::LeftJoin { left, right, .. } => {
                    let (left_columns, _) = self.reference_walk(left);
                    let (right_columns, _) = self.reference_walk(right);
                    (
                        optional(left_columns, right_columns),
                        Err(Barrier::Node("LeftJoin")),
                    )
                }
                GraphPattern::Minus { left, right } => {
                    let (mut left_columns, _) = self.reference_walk(left);
                    let (right_columns, _) = self.reference_walk(right);
                    const MINUS: &str =
                        "a MINUS, whose subtracted side's values never reach the answer";
                    for right in right_columns
                        .iter()
                        .filter(|column| !column.sources.is_empty())
                    {
                        match left_columns
                            .iter_mut()
                            .find(|column| column.name == right.name)
                        {
                            Some(left) if left.sources.is_empty() => {
                                left.lost.get_or_insert(LostSource {
                                    operator: "minus",
                                    detail: MINUS,
                                });
                            }
                            Some(_) => {}
                            None => self.dropped.push((
                                right.name.clone(),
                                LostSource {
                                    operator: "minus",
                                    detail: MINUS,
                                },
                            )),
                        }
                    }
                    (left_columns, Err(Barrier::Node("Minus")))
                }
                GraphPattern::Union { arms } => {
                    let mut columns: Option<Vec<Provenance<'q>>> = None;
                    for arm in arms {
                        let (arm_columns, _) = self.reference_walk(arm);
                        columns = Some(match columns {
                            None => arm_columns,
                            Some(before) => union(before, arm_columns),
                        });
                    }
                    (columns.unwrap_or_default(), Err(Barrier::Node("Union")))
                }
                GraphPattern::Graph { name, inner } => {
                    self.graphs.push(name.clone());
                    let (mut columns, _) = self.reference_walk(inner);
                    self.graphs.pop();
                    if let NamedNodePattern::Variable(variable) = name {
                        const GRAPH: &str = "a GRAPH, which binds it to the name of a graph";
                        match columns.iter_mut().find(|column| column.name == *variable) {
                            Some(column) => {
                                if column.sources.is_empty() {
                                    column.lost.get_or_insert(LostSource {
                                        operator: "graph",
                                        detail: GRAPH,
                                    });
                                }
                            }
                            None => columns.push(Provenance {
                                name: variable.clone(),
                                always: true,
                                sources: Vec::new(),
                                lost: Some(LostSource {
                                    operator: "graph",
                                    detail: GRAPH,
                                }),
                            }),
                        }
                    }
                    (columns, Err(Barrier::Node("Graph")))
                }
                GraphPattern::Group {
                    inner,
                    variables,
                    aggregates,
                } => {
                    let (below, _) = self.reference_walk(inner);
                    let mut columns: Vec<Provenance<'q>> = variables
                        .iter()
                        .filter_map(|variable| below.iter().find(|column| column.name == *variable))
                        .cloned()
                        .collect();
                    for (variable, _) in aggregates {
                        bind_column(
                            &mut columns,
                            Provenance {
                                name: variable.clone(),
                                always: false,
                                sources: Vec::new(),
                                lost: Some(LostSource {
                                    operator: "aggregate",
                                    detail: "an aggregate",
                                }),
                            },
                        );
                    }
                    (columns, Err(Barrier::Node("Group")))
                }
                GraphPattern::Unfold {
                    inner,
                    element,
                    companion,
                    ..
                } => {
                    let (mut columns, _) = self.reference_walk(inner);
                    for variable in std::iter::once(element).chain(companion) {
                        bind_column(
                            &mut columns,
                            Provenance {
                                name: variable.clone(),
                                always: false,
                                sources: Vec::new(),
                                lost: Some(LostSource {
                                    operator: "unfold",
                                    detail: "an UNFOLD",
                                }),
                            },
                        );
                    }
                    (columns, Err(Barrier::Node("Unfold")))
                }
                GraphPattern::Bgp { .. }
                | GraphPattern::Path { .. }
                | GraphPattern::Values { .. }
                | GraphPattern::Service { .. } => {
                    let always = matches!(
                        pattern,
                        GraphPattern::Bgp { .. } | GraphPattern::Path { .. }
                    );
                    let columns = crate::eval::syntactic_schema(pattern)
                        .vars()
                        .iter()
                        .map(|variable| Provenance {
                            name: variable.clone(),
                            always,
                            sources: Vec::new(),
                            lost: None,
                        })
                        .collect();
                    (columns, Err(Barrier::Node(node_kind(pattern))))
                }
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
                budget: 40,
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

    fn var(choices: &mut Choices) -> Variable {
        Variable::new(format!("v{}", choices.choose(4)))
    }

    fn term_pattern(choices: &mut Choices) -> TermPattern {
        if !choices.spend() {
            return TermPattern::Variable(var(choices));
        }
        match choices.choose(7) {
            0 => TermPattern::NamedNode(iri(choices.choose(3))),
            1 => TermPattern::Literal(Literal::new_simple("x")),
            2 => TermPattern::BlankNode(BlankNode::new(format!("b{}", choices.choose(2)))),
            3 | 4 => TermPattern::Variable(var(choices)),
            _ => TermPattern::Triple(Child::new(TriplePattern {
                subject: term_pattern(choices),
                predicate: if choices.choose(3) == 0 {
                    NamedNodePattern::Variable(var(choices))
                } else {
                    NamedNodePattern::NamedNode(iri(choices.choose(3)))
                },
                object: term_pattern(choices),
            })),
        }
    }

    /// A ground quoted triple, nested to the budget.
    fn ground_triple(choices: &mut Choices) -> TriplePattern {
        let leaf = |choices: &mut Choices| {
            if choices.spend() && choices.choose(3) == 0 {
                TermPattern::Triple(Child::new(ground_triple(choices)))
            } else {
                TermPattern::NamedNode(iri(choices.choose(3)))
            }
        };
        TriplePattern {
            subject: leaf(choices),
            predicate: NamedNodePattern::NamedNode(iri(choices.choose(3))),
            object: leaf(choices),
        }
    }

    fn input_schema(choices: &mut Choices) -> VarSchema {
        let mut schema = VarSchema::default();
        for n in 0..4 {
            if choices.choose(2) == 0 {
                schema.push(Variable::new(format!("v{n}")));
            }
        }
        schema
    }

    /// A value of the pool, or a triple built from pool values, shaped like `arg` one
    /// time in two so structural matches and mismatches both occur.
    fn value_like(arg: &Arg, choices: &mut Choices) -> TermValue {
        let leaf = |choices: &mut Choices| TermValue::iri(format!("{EX}p{}", choices.choose(3)));
        match arg {
            Arg::Triple(parts) if choices.choose(2) == 0 => TermValue::Triple {
                s: TermBox::new(value_like(&parts[0], choices)),
                p: TermBox::new(value_like(&parts[1], choices)),
                o: TermBox::new(value_like(&parts[2], choices)),
            },
            Arg::Constant(value) if choices.choose(2) == 0 => value.clone(),
            _ => leaf(choices),
        }
    }

    fn expression(choices: &mut Choices) -> Expression {
        if !choices.spend() {
            return Expression::Variable(var(choices));
        }
        match choices.choose(8) {
            0 => Expression::Literal(Literal::new_simple("k")),
            1 => Expression::Not(Child::new(expression(choices))),
            2 => Expression::Or(
                Chain::try_from(vec![expression(choices), expression(choices)]).expect("two"),
            ),
            3 => Expression::FunctionCall(Function::Str, vec![expression(choices)].into()),
            4 => Expression::FunctionCall(Function::Rand, Vec::new().into()),
            5 => {
                Expression::FunctionCall(Function::Custom(iri(9)), vec![expression(choices)].into())
            }
            6 => Expression::Exists(Child::new(GraphPattern::Bgp {
                patterns: Vec::new(),
            })),
            _ => Expression::If(
                Child::new(expression(choices)),
                Child::new(expression(choices)),
                Child::new(expression(choices)),
            ),
        }
    }

    fn call(choices: &mut Choices) -> GraphPattern {
        GraphPattern::PropertyFunction(PropertyFunctionCall {
            iri: format!("{EX}rel{}", choices.choose(2)),
            subject_args: vec![term_pattern(choices)],
            object_args: vec![term_pattern(choices), term_pattern(choices)],
        })
    }

    fn triple(choices: &mut Choices) -> TriplePattern {
        TriplePattern {
            subject: TermPattern::Variable(var(choices)),
            predicate: NamedNodePattern::NamedNode(iri(choices.choose(3))),
            object: TermPattern::Variable(var(choices)),
        }
    }

    fn empty() -> GraphPattern {
        GraphPattern::Bgp {
            patterns: Vec::new(),
        }
    }

    fn graph_name(choices: &mut Choices) -> NamedNodePattern {
        if choices.choose(2) == 0 {
            NamedNodePattern::Variable(var(choices))
        } else {
            NamedNodePattern::NamedNode(iri(choices.choose(3)))
        }
    }

    fn pattern(choices: &mut Choices) -> GraphPattern {
        if !choices.spend() {
            return match choices.choose(3) {
                0 => call(choices),
                1 => empty(),
                _ => GraphPattern::Bgp {
                    patterns: vec![triple(choices)],
                },
            };
        }
        match choices.choose(22) {
            0 => call(choices),
            1 => GraphPattern::Bgp {
                patterns: vec![triple(choices)],
            },
            2 => GraphPattern::Path {
                subject: TermPattern::Variable(var(choices)),
                path: PropertyPathExpression::NamedNode(iri(1)),
                object: TermPattern::Variable(var(choices)),
            },
            3 => GraphPattern::Values {
                variables: vec![var(choices)],
                bindings: Vec::new(),
            },
            4 => GraphPattern::Service {
                name: graph_name(choices),
                inner: Child::new(pattern(choices)),
                silent: false,
            },
            5 => GraphPattern::Project {
                inner: Child::new(pattern(choices)),
                variables: vec![var(choices), var(choices)],
            },
            6 => GraphPattern::Slice {
                inner: Child::new(pattern(choices)),
                start: choices.choose(2),
                length: Some(3),
            },
            7 => GraphPattern::Filter {
                expr: expression(choices),
                inner: Child::new(pattern(choices)),
            },
            8 => GraphPattern::Distinct {
                inner: Child::new(pattern(choices)),
            },
            9 => GraphPattern::Reduced {
                inner: Child::new(pattern(choices)),
            },
            10 => GraphPattern::OrderBy {
                inner: Child::new(pattern(choices)),
                expression: vec![OrderExpression::Asc(expression(choices))],
            },
            11 => GraphPattern::Extend {
                inner: Child::new(pattern(choices)),
                variable: var(choices),
                expression: if choices.choose(2) == 0 {
                    Expression::Variable(var(choices))
                } else {
                    expression(choices)
                },
            },
            12 => GraphPattern::Join {
                left: Child::new(if choices.choose(3) == 0 {
                    empty()
                } else {
                    pattern(choices)
                }),
                right: Child::new(pattern(choices)),
            },
            13 | 14 => GraphPattern::Lateral {
                left: Child::new(if choices.choose(3) == 0 {
                    empty()
                } else {
                    pattern(choices)
                }),
                right: Child::new(if choices.choose(2) == 0 {
                    call(choices)
                } else {
                    pattern(choices)
                }),
            },
            15 => GraphPattern::LeftJoin {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
                expression: None,
            },
            16 => GraphPattern::Minus {
                left: Child::new(pattern(choices)),
                right: Child::new(pattern(choices)),
            },
            17 => GraphPattern::Union {
                arms: Chain::try_from(vec![pattern(choices), pattern(choices)]).expect("two arms"),
            },
            18 => GraphPattern::Graph {
                name: graph_name(choices),
                inner: Child::new(pattern(choices)),
            },
            19 => GraphPattern::Group {
                inner: Child::new(pattern(choices)),
                variables: vec![var(choices)],
                aggregates: vec![(
                    var(choices),
                    purrdf_sparql_algebra::AggregateExpression::new(
                        purrdf_sparql_algebra::AggregateFunction::Count,
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        false,
                    )
                    .expect("COUNT(*)"),
                )],
            },
            21 => GraphPattern::Apply {
                left: Child::new(pattern(choices)),
                right: Child::new(call(choices)),
                policy: crate::rdflib::test_application_policy(
                    vec![(var(choices), var(choices))],
                    choices.choose(2) == 0,
                ),
            },
            _ => GraphPattern::Unfold {
                inner: Child::new(pattern(choices)),
                expression: expression(choices),
                element: var(choices),
                companion: (choices.choose(2) == 0).then(|| var(choices)),
            },
        }
    }

    /// A quoted-triple pattern `depth` levels deep with `bottom` in its innermost
    /// object position, every other position an IRI.
    fn deep_term(depth: usize, bottom: TermPattern) -> TermPattern {
        let mut term = bottom;
        for _ in 0..depth {
            term = TermPattern::Triple(Child::new(TriplePattern {
                subject: TermPattern::NamedNode(iri(0)),
                predicate: NamedNodePattern::NamedNode(iri(1)),
                object: term,
            }));
        }
        term
    }

    /// How many quoted-triple levels `arg` nests through its object positions.
    fn arg_depth(arg: &Arg) -> usize {
        let mut depth = 0;
        let mut at = arg;
        while let Arg::Triple(parts) = at {
            depth += 1;
            at = &parts[2];
        }
        depth
    }

    /// A compilation's state, for comparing two compilations.
    struct Compiled {
        args: Result<Vec<Arg>, String>,
        slots: Vec<(Variable, usize)>,
        schema: VarSchema,
        slot_cols: Vec<Option<usize>>,
        slot_seed: Vec<Option<usize>>,
    }

    fn compile_with(
        terms: &[TermPattern],
        input: &VarSchema,
        compile: impl Fn(
            &TermPattern,
            &mut DetHashMap<Variable, usize>,
            &mut VarSchema,
            &mut Vec<Option<usize>>,
            &mut Vec<Option<usize>>,
            &VarSchema,
        ) -> Result<Arg, EvalError>,
    ) -> Compiled {
        let mut slots = DetHashMap::default();
        let mut schema = input.clone();
        let mut slot_cols = Vec::new();
        let mut slot_seed = Vec::new();
        let args = terms
            .iter()
            .map(|term| {
                compile(
                    term,
                    &mut slots,
                    &mut schema,
                    &mut slot_cols,
                    &mut slot_seed,
                    input,
                )
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string());
        let mut slots: Vec<(Variable, usize)> = slots.into_iter().collect();
        slots.sort_by_key(|(_, slot)| *slot);
        Compiled {
            args,
            slots,
            schema,
            slot_cols,
            slot_seed,
        }
    }

    // ── The argument walks ─────────────────────────────────────────────────────────

    /// Compiling registers the same slots in the same order, builds the same
    /// arguments, and fails on the same position, as the recursion; and the
    /// groundness test, the occurrence count, the value and the unification agree on
    /// every compiled argument.
    #[test]
    fn the_argument_walks_agree_with_their_recursive_references() {
        let mut nested = 0;
        let mut mismatches = 0;
        for seed in 0..400_u64 {
            let mut choices = Choices::new(seed);
            let input = input_schema(&mut choices);
            let terms: Vec<TermPattern> = (0..=choices.choose(3))
                .map(|_| term_pattern(&mut choices))
                .collect();
            let ground = ground_triple(&mut choices);
            assert_eq!(
                triple_is_ground(&ground),
                reference_triple_is_ground(&ground),
                "seed {seed}: {ground:?}"
            );
            for term in &terms {
                if let TermPattern::Triple(triple) = term {
                    assert_eq!(
                        triple_is_ground(triple),
                        reference_triple_is_ground(triple),
                        "seed {seed}: {triple:?}"
                    );
                }
                let mut ours = Vec::new();
                call_variables(term, &mut ours);
                let mut expected = Vec::new();
                reference_call_variables(term, &mut expected);
                assert_eq!(ours, expected, "seed {seed}: {term:?}");
            }

            let ours = compile_with(&terms, &input, compile_arg);
            let expected = compile_with(&terms, &input, reference_compile_arg);
            assert_eq!(ours.args, expected.args, "seed {seed}: {terms:?}");
            assert_eq!(ours.slots, expected.slots, "seed {seed}");
            assert_eq!(ours.schema, expected.schema, "seed {seed}");
            assert_eq!(ours.slot_cols, expected.slot_cols, "seed {seed}");
            assert_eq!(ours.slot_seed, expected.slot_seed, "seed {seed}");
            let Ok(args) = ours.args else {
                continue;
            };
            nested += usize::from(args.iter().any(|arg| matches!(arg, Arg::Triple(_))));

            assert_eq!(
                unobserved_positions(&args, &ours.slot_cols, &ours.slot_seed),
                reference_unobserved_positions(&args, &ours.slot_cols, &ours.slot_seed),
                "seed {seed}"
            );

            let seed_values: Vec<Option<TermValue>> = (0..ours.slot_cols.len())
                .map(|slot| {
                    (choices.choose(2) == 0).then(|| TermValue::iri(format!("{EX}seed{slot}")))
                })
                .collect();
            for arg in &args {
                assert_eq!(
                    arg_value(arg, &seed_values),
                    reference_arg_value(arg, &seed_values),
                    "seed {seed}: {arg:?}"
                );
                let value = value_like(arg, &mut choices);
                let mut ours_values = seed_values.clone();
                let mut expected_values = seed_values.clone();
                let agreed = unify_term(arg, &value, &mut ours_values);
                assert_eq!(
                    agreed,
                    reference_unify_term(arg, &value, &mut expected_values),
                    "seed {seed}: {arg:?} against {value:?}"
                );
                assert_eq!(
                    ours_values, expected_values,
                    "seed {seed}: the slots written"
                );
                mismatches += usize::from(!agreed);
            }
        }
        assert!(
            nested > 60 && mismatches > 60,
            "the generator produces nested arguments ({nested}) and failed unifications \
             ({mismatches})"
        );
    }

    /// A quoted-triple argument a hundred thousand levels deep is compiled, valued,
    /// unified, counted and released on a 128 KiB stack.
    #[test]
    fn a_hundred_thousand_level_argument_is_compiled_and_matched_on_a_128_kib_thread() {
        let (depth, ground, value_depth, unified, unobserved) =
            purrdf_stack::on_stack(SMALL_STACK, || {
                let input = VarSchema::default();
                let term = deep_term(DEPTH, TermPattern::Variable(Variable::new("x")));
                let TermPattern::Triple(triple) = &term else {
                    unreachable!("the deep term is a triple")
                };
                let ground = triple_is_ground(triple);
                let compiled = compile_with(std::slice::from_ref(&term), &input, compile_arg);
                let args = compiled.args.expect("a variable at the bottom compiles");
                let depth = arg_depth(&args[0]);
                let mut seed = vec![Some(TermValue::iri(format!("{EX}x")))];
                let value = arg_value(&args[0], &seed).expect("every slot is seeded");
                let mut value_depth = 0;
                let mut at = &value;
                while let TermValue::Triple { o, .. } = at {
                    value_depth += 1;
                    at = o;
                }
                seed[0] = None;
                let unified = unify_term(&args[0], &value, &mut seed)
                    && seed[0] == Some(TermValue::iri(format!("{EX}x")));
                let unobserved =
                    unobserved_positions(&args, &compiled.slot_cols, &compiled.slot_seed);
                (depth, ground, value_depth, unified, unobserved)
            })
            .expect("spawn");
        assert_eq!(depth, DEPTH);
        assert!(
            !ground,
            "a variable at the bottom makes the deep term non-ground"
        );
        assert_eq!(value_depth, DEPTH);
        assert!(unified);
        assert_eq!(unobserved, vec![false]);
    }

    /// The deep ground term is ground, and an equally deep one with a blank node at the
    /// bottom is not.
    #[test]
    fn a_hundred_thousand_level_ground_term_is_recognised_on_a_128_kib_thread() {
        let (ground, blank) = purrdf_stack::on_stack(SMALL_STACK, || {
            let ground = deep_term(DEPTH, TermPattern::NamedNode(iri(2)));
            let blank = deep_term(DEPTH, TermPattern::BlankNode(BlankNode::new("b")));
            let as_triple = |term: &TermPattern| match term {
                TermPattern::Triple(triple) => triple_is_ground(triple),
                _ => unreachable!("the deep terms are triples"),
            };
            (as_triple(&ground), as_triple(&blank))
        })
        .expect("spawn");
        assert!(ground);
        assert!(!blank);
    }

    /// A call variable at the bottom of a hundred thousand quoted-triple levels is
    /// recorded, after the predicate variables above it, on a 128 KiB stack.
    #[test]
    fn a_hundred_thousand_level_argument_s_variables_are_recorded_on_a_128_kib_thread() {
        let names = purrdf_stack::on_stack(SMALL_STACK, || {
            let mut term = TermPattern::Variable(Variable::new("bottom"));
            for level in 0..DEPTH {
                term = TermPattern::Triple(Child::new(TriplePattern {
                    subject: TermPattern::NamedNode(iri(0)),
                    predicate: if level == DEPTH - 1 {
                        NamedNodePattern::Variable(Variable::new("top"))
                    } else {
                        NamedNodePattern::NamedNode(iri(1))
                    },
                    object: term,
                }));
            }
            let mut visible = Vec::new();
            call_variables(&term, &mut visible);
            visible
                .iter()
                .map(|(name, _)| name.as_str().to_owned())
                .collect::<Vec<_>>()
        })
        .expect("spawn");
        assert_eq!(names, vec!["top", "bottom"]);
    }

    // ── The spine, predicate and read-shape walks ──────────────────────────────────

    fn atoms_key(
        atoms: &[super::ContextAtom<'_>],
    ) -> Vec<(usize, Vec<NamedNodePattern>, usize, bool)> {
        atoms
            .iter()
            .map(|atom| {
                (
                    std::ptr::from_ref(atom.pattern) as usize,
                    atom.graphs.clone(),
                    atom.frame,
                    atom.call,
                )
            })
            .collect()
    }

    /// The spine is cut into the same atoms in the same order, and a predicate is
    /// refused for the same first reason, as by the recursion.
    #[test]
    fn the_spine_and_predicate_walks_agree_with_their_recursive_references() {
        let mut refused = 0;
        let mut driven = 0;
        for seed in 0..512_u64 {
            let mut choices = Choices::new(seed);
            let shape = pattern(&mut choices);
            let graphs = vec![graph_name(&mut choices)];
            let frame = choices.choose(3);
            let mut ours = Vec::new();
            lateral_atoms(&shape, frame, &graphs, &mut ours);
            let mut expected = Vec::new();
            reference_lateral_atoms(&shape, frame, &graphs, &mut expected);
            assert_eq!(
                atoms_key(&ours),
                atoms_key(&expected),
                "seed {seed}: {shape:?}"
            );
            driven += usize::from(ours.iter().any(|atom| atom.call));

            let predicate = expression(&mut choices);
            let verdict = filter_reads_row_by_row(&predicate);
            assert_eq!(
                verdict,
                reference_filter_reads_row_by_row(&predicate),
                "seed {seed}: {predicate:?}"
            );
            refused += usize::from(verdict.is_err());
        }
        assert!(
            refused > 60 && refused < 340 && driven > 20,
            "the generator produces admitted and refused predicates ({refused} refused of \
             512) and driven calls ({driven})"
        );
    }

    /// A join spine a hundred thousand levels deep is cut into its atoms, and a
    /// predicate a hundred thousand negations deep is judged, on a 128 KiB stack.
    #[test]
    fn a_hundred_thousand_level_spine_and_predicate_are_read_on_a_128_kib_thread() {
        let (atoms, embedded, admitted) = purrdf_stack::on_stack(SMALL_STACK, || {
            let mut spine = GraphPattern::Bgp {
                patterns: vec![TriplePattern {
                    subject: TermPattern::Variable(Variable::new("s")),
                    predicate: NamedNodePattern::NamedNode(iri(0)),
                    object: TermPattern::Variable(Variable::new("o")),
                }],
            };
            for _ in 0..DEPTH {
                spine = GraphPattern::Join {
                    left: Child::new(spine),
                    right: Child::new(GraphPattern::Values {
                        variables: vec![Variable::new("v")],
                        bindings: Vec::new(),
                    }),
                };
            }
            let mut atoms = Vec::new();
            lateral_atoms(&spine, 0, &[], &mut atoms);

            let mut embedded = Expression::Exists(Child::new(empty()));
            let mut admitted = Expression::Variable(Variable::new("x"));
            for _ in 0..DEPTH {
                embedded = Expression::Not(Child::new(embedded));
                admitted = Expression::Not(Child::new(admitted));
            }
            (
                atoms.len(),
                filter_reads_row_by_row(&embedded),
                filter_reads_row_by_row(&admitted),
            )
        })
        .expect("spawn");
        assert_eq!(atoms, DEPTH + 1);
        assert_eq!(
            embedded,
            Err(LostSource {
                operator: "exists",
                detail: "embeds EXISTS"
            })
        );
        assert_eq!(admitted, Ok(()));
    }

    /// What a read-shape walk left, in a comparable form: the columns, the read, the
    /// calls met, their contexts, the dropped columns and the names taken.
    fn walk_key(
        walk: &ShapeWalk<'_>,
        (columns, read): &(Vec<Provenance<'_>>, Result<OneCall<'_>, Barrier>),
    ) -> String {
        let read = read.as_ref().map(|read| {
            (
                std::ptr::from_ref(read.call) as usize,
                read.operators
                    .iter()
                    .map(|operator| std::ptr::from_ref(*operator) as usize)
                    .collect::<Vec<_>>(),
            )
        });
        let calls: Vec<usize> = walk
            .calls
            .iter()
            .map(|call| std::ptr::from_ref(*call) as usize)
            .collect();
        let mut taken: Vec<&str> = walk.taken.iter().map(Variable::as_str).collect();
        taken.sort_unstable();
        format!(
            "{columns:?} {read:?} {calls:?} {:?} {:?} {taken:?} {} {} {:?}",
            walk.contexts,
            walk.dropped,
            walk.frame,
            walk.context.atoms.len(),
            walk.graphs
        )
    }

    /// The frame machine leaves exactly what the recursion leaves: the same columns and
    /// read, the same calls in the same order, the same contexts, the same dropped
    /// columns and the same minted names.
    #[test]
    fn the_read_shape_walk_agrees_with_its_recursive_reference() {
        let mut reads = 0;
        let mut minted = 0;
        for seed in 0..600_u64 {
            let mut choices = Choices::new(seed);
            let shape = pattern(&mut choices);
            let mut ours = ShapeWalk::over(&shape);
            let our_result = ours.walk(&shape);
            let mut expected = ShapeWalk::over(&shape);
            let expected_result = expected.reference_walk(&shape);
            assert_eq!(
                walk_key(&ours, &our_result),
                walk_key(&expected, &expected_result),
                "seed {seed}: {shape:?}"
            );
            reads += usize::from(our_result.1.is_ok());
            let mut written = crate::DetHashSet::default();
            crate::expr::pattern_all_vars(&shape, &mut written);
            minted += ours.taken.len() - written.len();
        }
        assert!(
            reads > 20 && minted > 10,
            "the generator produces readable shapes ({reads} of 600) and renamed GRAPH \
             variables ({minted})"
        );
    }

    #[test]
    fn contextual_application_refuses_on_demand_reads_with_both_column_laws() {
        for is_optional in [false, true] {
            let shape = GraphPattern::Apply {
                left: Child::new(empty()),
                right: Child::new(GraphPattern::PropertyFunction(PropertyFunctionCall {
                    iri: format!("{EX}rel"),
                    subject_args: vec![TermPattern::Variable(Variable::new("s"))],
                    object_args: vec![TermPattern::Variable(Variable::new("o"))],
                })),
                policy: crate::rdflib::test_application_policy(Vec::new(), is_optional),
            };
            let mut walked = ShapeWalk::over(&shape);
            let actual = walked.walk(&shape);
            let mut recursive = ShapeWalk::over(&shape);
            let expected = recursive.reference_walk(&shape);
            assert_eq!(walk_key(&walked, &actual), walk_key(&recursive, &expected));
            assert!(actual.1.is_err());
            assert_eq!(actual.0.len(), 2);
            assert!(actual.0.iter().all(|column| column.always != is_optional));
        }
    }

    /// A call under a hundred thousand `FILTER`s is read on demand through every one of
    /// them, on a 128 KiB stack.
    #[test]
    fn a_hundred_thousand_level_read_shape_is_walked_on_a_128_kib_thread() {
        let (columns, operators, calls) = purrdf_stack::on_stack(SMALL_STACK, || {
            let call = GraphPattern::PropertyFunction(PropertyFunctionCall {
                iri: format!("{EX}rel"),
                subject_args: vec![TermPattern::Variable(Variable::new("s"))],
                object_args: vec![TermPattern::Variable(Variable::new("o"))],
            });
            let mut shape = GraphPattern::Lateral {
                left: Child::new(empty()),
                right: Child::new(call),
            };
            for _ in 0..DEPTH {
                shape = GraphPattern::Filter {
                    expr: Expression::Literal(Literal::new_simple("true")),
                    inner: Child::new(shape),
                };
            }
            let mut walk = ShapeWalk::over(&shape);
            let (columns, read) = walk.walk(&shape);
            let read = read.expect("every FILTER reads row by row");
            (
                columns
                    .iter()
                    .map(|column| {
                        (
                            column.name.as_str().to_owned(),
                            column.sources.clone().len(),
                        )
                    })
                    .collect::<Vec<_>>(),
                read.operators.len(),
                walk.calls.len(),
            )
        })
        .expect("spawn");
        assert_eq!(columns, vec![("s".to_owned(), 1), ("o".to_owned(), 1)]);
        assert_eq!(operators, DEPTH);
        assert_eq!(calls, 1);
    }
}
