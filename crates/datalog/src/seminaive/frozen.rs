// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact positive closure and existential probing over frozen native identities.

use super::{
    Arity, EvalError, EvalOptions, Evaluation, Executable, FixpointState, GroupArg, GroupProbe,
    JoinStrategy, NegationRuntime, NoGuards, RelationStore, RoundExecution, SlotSolution,
    StepGovernor, StopSignal, StoreShape, StratumRun, TermDictionary, negation, stratum,
};
use crate::clause::{DlClause, ReadSource};
use crate::dictionary::try_map_row;
use purrdf_lex::allocation::{Admission, Memory, StorageError};
use std::sync::atomic::Ordering;

pub(crate) fn frozen_closure_in<D: TermDictionary, A: Admission + ?Sized, const N: usize>(
    exe: &Executable<N>,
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
    for index in 0..exe.stratum_count() {
        if !exe.stratum_is_empty(index) {
            stratum::Frame::new(exe, exe.runtimes(), index, &state)
                .interrupt_inner()
                .advance_in_memory(&mut state, run, &mut None, memory)?;
        }
    }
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
