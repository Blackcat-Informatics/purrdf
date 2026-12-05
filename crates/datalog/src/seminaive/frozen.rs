// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact positive closure and existential probing over frozen native identities.

use super::{
    ArgShape, Arity, Delta, EvalError, EvalOptions, Evaluation, FixpointState, GroupArg,
    GroupProbe, JoinStrategy, NegationRuntime, NoGuards, RelationStore, RoundExecution, RuleEntry,
    RuleRuntime, SlotSolution, StepGovernor, StopSignal, StoreShape, StratumRun, TermDictionary,
    factors, negation, stratum,
};
use crate::clause::{DlClause, ReadSource};
use crate::dictionary::try_map_row;
use crate::plan::{RulePlan, plan_work};
use purrdf_lex::allocation::{Admission, Memory, StorageError};
use std::sync::atomic::Ordering;

/// Compiled implications borrow the validated positive clauses. Their least
/// model needs one pass family and no negative strata or copied syntax.
#[derive(Debug)]
pub(crate) struct FrozenProgram<'p, const N: usize>(Vec<FrozenRule<'p, N>>)
where
    Arity<N>: StoreShape<N>;

#[derive(Debug)]
struct FrozenRule<'p, const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    index: usize,
    rule: &'p DlClause<N>,
    plan: RulePlan<N>,
    runtime: RuleRuntime<N>,
}

impl<'p, const N: usize> FrozenProgram<'p, N>
where
    Arity<N>: StoreShape<N>,
{
    // Joint admission already validated the full positive, range-restricted
    // fragment, so the witness-free subset needs no second validation pass.
    pub(crate) fn compile<A: Admission + ?Sized>(
        program: &'p [DlClause<N>],
        memory: &mut Memory<'_, A>,
    ) -> Result<Self, StorageError> {
        memory.scope(|memory| {
            let mut rules = Vec::new();
            for (index, rule) in program.iter().enumerate() {
                plan_work(memory, 1)?;
                if !rule.existentials().is_empty() {
                    continue;
                }
                let (plan, runtime) =
                    RulePlan::for_rule_and(rule, memory, |plan, slots, memory| {
                        let head = memory.try_map(rule.head_atoms(), |atom, memory| {
                            try_map_row(atom.terms(), |term| {
                                if let Some(name) = term.variable() {
                                    Ok::<_, StorageError>(ArgShape::Slot(slots.slot(name, memory)?))
                                } else {
                                    use crate::clause::ClauseTerm;
                                    let bytes = match term {
                                        ClauseTerm::Iri(text) | ClauseTerm::Literal(text) => {
                                            text.len()
                                        }
                                        _ => 0,
                                    };
                                    plan_work(memory, bytes.saturating_add(1))?;
                                    let surface = term
                                        .surface_in(memory)?
                                        .expect("a non-variable head term has a lexical surface");
                                    Ok(ArgShape::Const(surface))
                                }
                            })
                        })?;
                        let mut runtime = RuleRuntime {
                            factors: Vec::new(),
                            head,
                            negated: Vec::new(),
                            guards: Vec::new(),
                            negations: Vec::new(),
                        };
                        runtime.factors = factors::certify_in(&plan, &runtime, memory)?;
                        Ok((plan, runtime))
                    })?;
                memory.push(
                    &mut rules,
                    FrozenRule {
                        index,
                        rule,
                        plan,
                        runtime,
                    },
                )?;
            }
            Ok(Self(rules))
        })
    }

    pub(super) fn entries(
        &self,
        delta: Delta,
        first_round: bool,
    ) -> impl Iterator<Item = RuleEntry<'_, N>> {
        self.0.iter().filter_map(move |entry| {
            (first_round || !entry.plan.positive().is_empty()).then_some(RuleEntry {
                index: entry.index,
                rule: entry.rule,
                plan: &entry.plan,
                runtime: &entry.runtime,
                delta,
            })
        })
    }
}

pub(crate) fn frozen_closure_in<D: TermDictionary, A: Admission + ?Sized, const N: usize>(
    exe: &FrozenProgram<'_, N>,
    edb: RelationStore<D, N>,
    allowance: u64,
    stop: Option<&dyn StopSignal>,
    memory: &mut Memory<'_, A>,
) -> Result<Evaluation<D, N>, EvalError<D::Error>>
where
    Arity<N>: StoreShape<N>,
{
    let options = EvalOptions::default().with_max_join_steps(allowance);
    let mut state = FixpointState::seeded(edb, options);
    // A positive implication needs only the saturated set. Native proof
    // sidecars and heights would be thrown away when its model is reused.
    state.native = None;
    state.omit_heights = true;
    let run = StratumRun {
        stop,
        guards: &NoGuards,
        execution: RoundExecution::Sequential,
        strategy: JoinStrategy::Planned,
    };
    stratum::Frame::new_frozen(exe, &state)
        .advance_in_memory(&mut state, run, &mut None, memory)?;
    Ok(state.finish())
}

/// The same existential query used by the conjunction decision kernel, with
/// its universal arguments pinned to the exact frozen consumer substitution.
pub(crate) struct FrozenHead<const N: usize>(NegationRuntime<N>)
where
    Arity<N>: StoreShape<N>;

pub(crate) enum FrozenDecision {
    Complete(bool),
    Stopped,
    Refused,
}

impl<const N: usize> FrozenHead<N>
where
    Arity<N>: StoreShape<N>,
{
    pub(crate) fn new<A: Admission + ?Sized>(
        clause: &DlClause<N>,
        rule: usize,
        outer_names: &[&str],
        memory: &mut Memory<'_, A>,
    ) -> Result<Self, StorageError> {
        let mut atoms = Vec::new();
        let mut sources = Vec::new();
        for atom in clause.head_atoms() {
            let args = try_map_row(atom.terms(), |term| {
                if let Some(name) = term.variable() {
                    if let Some(slot) = clause.existentials().iter().position(|value| value == name)
                    {
                        Ok(GroupArg::Local(slot))
                    } else {
                        outer_names
                            .binary_search(&name)
                            .map(GroupArg::Outer)
                            .map_err(|_| StorageError::SizeOverflow)
                    }
                } else {
                    let surface = term.surface_in(memory)?.ok_or(StorageError::SizeOverflow)?;
                    Ok(GroupArg::Const(surface))
                }
            })?;
            memory.push(&mut atoms, args)?;
            memory.push(&mut sources, ReadSource::Evaluation)?;
        }
        Ok(Self(NegationRuntime {
            index: rule,
            atoms,
            sources,
            guards: Vec::new(),
            locals: clause.existentials().len(),
        }))
    }

    /// On incompletion the caller receives work but no Boolean decision.
    pub(crate) fn probe<D: TermDictionary>(
        &self,
        clause: &DlClause<N>,
        rel: &RelationStore<D, N>,
        terms: &[D::Id],
        allowance: u64,
        stop: Option<&dyn StopSignal>,
    ) -> Result<(u64, FrozenDecision), EvalError<D::Error>> {
        let mut solution = SlotSolution::empty(terms.len());
        for (slot, term) in solution.bindings.iter_mut().zip(terms) {
            *slot = Some(*term);
        }
        let probe = GroupProbe {
            solution: &solution,
            rel,
            guards: &NoGuards,
            rule: self.0.index,
            clause,
        };
        let mut governor = StepGovernor::new(allowance).with_stop(stop);
        let mut frame = negation::Frame::new(false);
        frame.advance(&self.0, probe, &mut governor, &mut None)?;
        let status = if frame.is_complete() {
            FrozenDecision::Complete(frame.outcome().0)
        } else if governor.pool.stopped.load(Ordering::Relaxed) {
            FrozenDecision::Stopped
        } else {
            FrozenDecision::Refused
        };
        Ok((governor.pool.used.load(Ordering::Relaxed), status))
    }
}
