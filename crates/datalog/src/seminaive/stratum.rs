// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! One stratum's original delta, round and publication owners across refusal.

use super::frozen::{FrozenProgram, FrozenReaders, governed_setup};
use super::{
    BudgetResource, Delta, DeltaIndexes, DictionaryError, EvalError, Executable, FixpointState,
    RoundControl, RoundSnapshot, RuleEntry, RuleRuntime, StopSignal, StratumRun, TermDictionary,
    TermId, TermIdentity, check_budget, commit, evidence::RuleEvidence, is_stopped, round,
};
use crate::store::{Arity, DeltaPreparation, StoreShape};
use purrdf_lex::allocation::{Admission, Memory, Resident};

#[derive(Debug)]
enum Phase<'r, I: TermIdentity, const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    Ready,
    Evaluating {
        frame: round::Frame<'r, I, N>,
        round_bytes: usize,
    },
    Publishing(commit::Frame<'r, I, N>),
    Evidence {
        had_facts: bool,
    },
    Complete,
}

/// The original program remains borrowed; the mutable store is never self-borrowed.
#[derive(Debug)]
pub(super) struct Frame<'r, I: TermIdentity = TermId, const N: usize = 4>
where
    Arity<N>: StoreShape<N>,
{
    rules: RulePass<'r, I, N>,
    delta: Delta,
    first_round: bool,
    round_lo: u64,
    phase: Phase<'r, I, N>,
}

#[derive(Debug)]
enum RulePass<'r, I: TermIdentity, const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    Stratum {
        exe: &'r Executable<N>,
        runtimes: &'r [RuleRuntime<N>],
        stratum: usize,
    },
    Frozen(&'r FrozenProgram<'r, N>, &'r FrozenReaders<I>),
}

impl<'r, I: TermIdentity, const N: usize> Frame<'r, I, N>
where
    Arity<N>: StoreShape<N>,
{
    pub(super) fn new<D: TermDictionary<Id = I>>(
        exe: &'r Executable<N>,
        runtimes: &'r [RuleRuntime<N>],
        stratum: usize,
        state: &FixpointState<D, N>,
    ) -> Self {
        Self::with_rules(
            RulePass::Stratum {
                exe,
                runtimes,
                stratum,
            },
            state,
        )
    }

    pub(super) fn new_frozen<D: TermDictionary<Id = I>>(
        program: &'r FrozenProgram<'r, N>,
        readers: &'r FrozenReaders<I>,
        state: &FixpointState<D, N>,
    ) -> Self {
        Self::with_rules(RulePass::Frozen(program, readers), state)
    }

    fn with_rules<D: TermDictionary<Id = I>>(
        rules: RulePass<'r, I, N>,
        state: &FixpointState<D, N>,
    ) -> Self {
        Self {
            rules,
            delta: Delta::all(state.rel.row_slots()),
            first_round: true,
            round_lo: state.rel.row_slots(),
            phase: Phase::Ready,
        }
    }

    pub(super) fn is_complete(&self) -> bool {
        matches!(self.phase, Phase::Complete)
    }

    /// Resume only governor refusals; source and evidence failures remain hard errors.
    pub(super) fn advance<D: TermDictionary<Id = I>>(
        &mut self,
        state: &mut FixpointState<D, N>,
        run: StratumRun<'_, D, N>,
        evidence: &mut Option<&mut dyn RuleEvidence<D, N>>,
    ) -> Result<(), EvalError<D::Error>> {
        let before = state.native_bytes;
        let mut resident = Resident;
        let mut memory = Memory::resume(&mut resident, before);
        let result = self.advance_in_memory(state, run, evidence, &mut memory);
        state.account_native_memory(before, memory.admitted_bytes());
        result
    }

    pub(super) fn advance_in_memory<D: TermDictionary<Id = I>, A: Admission + ?Sized>(
        &mut self,
        state: &mut FixpointState<D, N>,
        run: StratumRun<'_, D, N>,
        evidence: &mut Option<&mut dyn RuleEvidence<D, N>>,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), EvalError<D::Error>> {
        check_budget(state)?;
        let governed = matches!(self.rules, RulePass::Frozen(..));
        loop {
            match &mut self.phase {
                Phase::Ready => {
                    if is_stopped(run.stop) {
                        return Err(EvalError::Stopped {
                            report: state.report(),
                        });
                    }
                    if !self.first_round
                        && let RulePass::Frozen(_, readers) = self.rules
                        && readers.is_empty()
                    {
                        self.phase = Phase::Complete;
                        continue;
                    }
                    let before = memory.admitted_bytes();
                    let indexes = if governed {
                        Some(frozen_delta(self.delta, state, memory, run.stop)?)
                    } else {
                        None
                    };
                    let delta_bytes = memory.admitted_bytes() - before;
                    let entries: Vec<_> = match self.rules {
                        RulePass::Stratum {
                            exe,
                            runtimes,
                            stratum,
                        } => exe
                            .stratum_rule_indices(stratum)
                            .iter()
                            .filter_map(|&index| {
                                let (rule, plan) = exe.rule_entry(index);
                                (self.first_round || !plan.positive().is_empty()).then_some(
                                    RuleEntry {
                                        index,
                                        rule,
                                        plan,
                                        runtime: &runtimes[index],
                                        delta: self.delta,
                                    },
                                )
                            })
                            .collect(),
                        RulePass::Frozen(program, readers) => {
                            let delta = indexes
                                .as_ref()
                                .and_then(|indexes| indexes.get(self.delta, state.rel.row_slots()));
                            let selected = delta
                                .map(|delta| readers.select(state, delta, run.stop, memory))
                                .transpose()?
                                .flatten();
                            if let Some(selected) = selected {
                                let entries = memory.collect(
                                    selected
                                        .iter()
                                        .map(|&index| program.entry(index, self.delta)),
                                );
                                memory.release_vec_after(selected, entries)?
                            } else {
                                memory.collect(program.entries(self.delta, self.first_round))?
                            }
                        }
                    };
                    if entries.is_empty() {
                        if governed {
                            memory.release_vec(entries)?;
                            drop(indexes);
                            memory.release_bytes(delta_bytes)?;
                        }
                        self.phase = Phase::Complete;
                        continue;
                    }
                    let snapshot = RoundSnapshot {
                        probe: None,
                        rel: &state.rel,
                        depth: state.depths(),
                        assumed: &purrdf_core::FastSet::default(),
                        delta_indexes: None,
                    };
                    let mut frame = if governed {
                        crate::allocation::JoinMemory::with_original(memory, |storage| {
                            round::Frame::with_indexes_in(&entries, snapshot, indexes, storage)
                        })?
                    } else {
                        round::Frame::with_indexes(&entries, snapshot, indexes)?
                    };
                    let frame = if governed {
                        memory.release_vec(entries)?;
                        governed_setup(state, run.stop, |rel, charge| {
                            frame.prepare_frozen_exchanges(rel, memory, &mut |cost| charge(cost))
                        })?;
                        frame.with_analysis_work()
                    } else {
                        frame
                    };
                    self.round_lo = state.rel.row_slots();
                    self.first_round = false;
                    let round_bytes = memory.admitted_bytes() - before;
                    self.phase = Phase::Evaluating { frame, round_bytes };
                }
                Phase::Evaluating { frame, .. } => {
                    let before = frame.successful_steps();
                    let snapshot = RoundSnapshot {
                        probe: None,
                        rel: &state.rel,
                        depth: state.depths(),
                        assumed: &purrdf_core::FastSet::default(),
                        delta_indexes: None,
                    };
                    let drive = round::Drive {
                        execution: run.execution,
                        strategy: run.strategy,
                        allowance: state.allowance(),
                        control: RoundControl {
                            guards: run.guards,
                            stop: if governed { run.stop } else { None },
                        },
                    };
                    if governed {
                        crate::allocation::JoinMemory::with_original(memory, |storage| {
                            frame.advance_in(snapshot, &drive, evidence, storage)
                        })?;
                    } else {
                        frame.advance_in(
                            snapshot,
                            &drive,
                            evidence,
                            &mut crate::allocation::JoinMemory::Resident,
                        )?;
                    }
                    state.join_steps = state
                        .join_steps
                        .saturating_add(frame.successful_steps().saturating_sub(before));
                    if frame.stopped() {
                        return Err(EvalError::Stopped {
                            report: state.report(),
                        });
                    }
                    if frame.refused() {
                        let mut report = state.report();
                        if !governed {
                            report.join_steps = report.join_steps.saturating_add(1);
                        }
                        return Err(EvalError::BudgetExhausted {
                            resource: BudgetResource::JoinSteps,
                            report,
                        });
                    }
                    debug_assert!(frame.is_complete());
                    check_budget(state)?;
                    let Phase::Evaluating { frame, round_bytes } =
                        std::mem::replace(&mut self.phase, Phase::Ready)
                    else {
                        unreachable!("the original round just completed")
                    };
                    let buffer = frame.into_buffer(&state.rel)?;
                    if round_bytes != 0 {
                        memory.release_bytes(round_bytes)?;
                    }
                    self.phase = if buffer.is_empty() {
                        Phase::Evidence { had_facts: false }
                    } else if governed {
                        Phase::Publishing(commit::Frame::new_frozen(buffer, state, memory)?)
                    } else {
                        Phase::Publishing(commit::Frame::new(buffer, state)?)
                    };
                }
                Phase::Publishing(frame) => {
                    let mut remaining = state.allowance();
                    let mut stopped = false;
                    let published = frame.advance_until(state, memory, |cost| {
                        if !governed {
                            return true;
                        }
                        stopped = is_stopped(run.stop);
                        let cost = cost as u64;
                        if stopped || cost > remaining {
                            return false;
                        }
                        remaining -= cost;
                        true
                    });
                    state.join_steps += state.allowance() - remaining;
                    if !published? {
                        let report = state.report();
                        if stopped {
                            return Err(EvalError::Stopped { report });
                        }
                        return Err(EvalError::BudgetExhausted {
                            resource: BudgetResource::JoinSteps,
                            report,
                        });
                    }
                    check_budget(state)?;
                    let phase =
                        std::mem::replace(&mut self.phase, Phase::Evidence { had_facts: true });
                    if governed {
                        let Phase::Publishing(frame) = phase else {
                            unreachable!("the frozen publication frame completed")
                        };
                        memory.release_bytes(frame.retire())?;
                    }
                }
                Phase::Evidence { had_facts } => {
                    if let Some(owner) = evidence.as_mut()
                        && owner.commit(&state.rel)?
                    {
                        self.delta = Delta::all(state.rel.row_slots());
                        self.phase = Phase::Ready;
                    } else if *had_facts {
                        self.delta = Delta {
                            lo: self.round_lo,
                            hi: state.rel.row_slots(),
                        };
                        self.phase = Phase::Ready;
                    } else {
                        self.phase = Phase::Complete;
                    }
                }
                Phase::Complete => return Ok(()),
            }
        }
    }
}

/// A frozen implication is complete-only. Its private delta is charged to
/// the proof's owner and dies at the round boundary, before any next delta.
fn frozen_delta<D: TermDictionary, A: Admission + ?Sized, const N: usize>(
    delta: Delta,
    state: &mut FixpointState<D, N>,
    memory: &mut Memory<'_, A>,
    stop: Option<&dyn StopSignal>,
) -> Result<DeltaIndexes<D::Id>, EvalError<D::Error>>
where
    Arity<N>: StoreShape<N>,
{
    let mut indexes = DeltaIndexes::empty();
    if delta == Delta::all(state.rel.row_slots()) {
        return Ok(indexes);
    }
    let mut build = DeltaPreparation::new(delta.lo..delta.hi, true);
    let mut remaining = state.allowance();
    let mut stopped = false;
    let ready = build
        .resume(&state.rel, memory, |cost| {
            stopped = is_stopped(stop);
            let cost = cost as u64;
            if stopped || cost > remaining {
                return false;
            }
            remaining -= cost;
            true
        })
        .map_err(|error| match error {
            DictionaryError::Source(cause) => EvalError::Source(cause),
            DictionaryError::Storage(cause) => EvalError::Storage(cause),
        })?;
    state.join_steps += state.allowance() - remaining;
    if !ready {
        let report = state.report();
        if stopped {
            return Err(EvalError::Stopped { report });
        }
        return Err(EvalError::BudgetExhausted {
            resource: BudgetResource::JoinSteps,
            report,
        });
    }
    indexes.push_in(delta, build.finish(), memory)?;
    Ok(indexes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seminaive::EvalOptions;
    use crate::store::{RelationStore, TAIL_SEAL_THRESHOLD};

    #[test]
    fn frozen_delta_refusal_does_not_report_unused_work_as_spent() {
        let mut store = RelationStore::new();
        store.insert("<prefix>", "<p>", "<o>", "").unwrap();
        for index in 0..TAIL_SEAL_THRESHOLD {
            store
                .insert(&format!("<s/{index}>"), "<p>", "<o>", "")
                .unwrap();
        }
        let delta = Delta {
            lo: 1,
            hi: store.row_slots(),
        };
        let mut spent = 0;
        let mut probe = DeltaPreparation::new(delta.lo..delta.hi, true);
        assert!(
            !probe
                .resume(&store, &mut Memory::new(&mut Resident), |cost| {
                    if cost > 1 {
                        return false;
                    }
                    spent += cost as u64;
                    true
                })
                .unwrap()
        );
        drop(probe);
        let opts = EvalOptions::default().with_max_join_steps(spent + 1);
        let mut state = FixpointState::seeded(store, opts);
        let error =
            frozen_delta(delta, &mut state, &mut Memory::new(&mut Resident), None).unwrap_err();
        assert!(
            matches!(error, EvalError::BudgetExhausted { resource: BudgetResource::JoinSteps, report }
            if report.join_steps() == spent && report.join_steps() < report.join_step_limit())
        );
    }
}
