// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Frozen round advice, original rule owners and ordered winner reduction.

use super::{
    DeltaIndexes, EvalError, GuardEvaluator, JoinSnapshot, JoinStrategy, NoGuards, RelationStore,
    RoundBuffer, RoundControl, RoundExecution, RoundSnapshot, RuleEntry, StepGovernor, StepPool,
    StepPoolOwner, TermDictionary, TermId, TermIdentity, constant_pattern_counts_in,
    evidence::RuleEvidence, exchange, rule,
};
use crate::allocation::JoinMemory;
use crate::store::{Arity, StoreShape};
use purrdf_lex::allocation::{Admission, Memory};
use std::sync::atomic::Ordering;

#[derive(Debug)]
struct Rule<'r, I: TermIdentity, const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    entry: RuleEntry<'r, N>,
    counts: Vec<Option<usize>>,
    frame: Option<rule::Frame<'r, I, N>>,
}

impl<I: TermIdentity, const N: usize> Rule<'_, I, N>
where
    Arity<N>: StoreShape<N>,
{
    /// Enter a rule only at its original scheduling point, including source reads.
    fn advance<'s, D: TermDictionary<Id = I>>(
        &mut self,
        snapshot: RoundSnapshot<'_, D, N>,
        strategy: JoinStrategy,
        guards: &dyn GuardEvaluator<D, N>,
        mut governor: StepGovernor<'s>,
        evidence: &mut Option<&mut dyn RuleEvidence<D, N>>,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<StepGovernor<'s>, EvalError<D::Error>> {
        if self.frame.is_none() {
            self.frame = Some(rule::Frame::new_in(
                self.entry,
                snapshot,
                strategy,
                &self.counts,
                storage,
            )?);
        }
        let frame = self.frame.as_mut().expect("the original rule was entered");
        if !frame.is_complete() {
            frame.advance_in(
                self.entry,
                snapshot,
                guards,
                &mut governor,
                evidence,
                storage,
            )?;
        }
        Ok(governor)
    }
}

pub(super) struct Drive<'a, D: TermDictionary, const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    pub(super) execution: RoundExecution,
    pub(super) strategy: JoinStrategy,
    pub(super) allowance: u64,
    pub(super) control: RoundControl<'a, D, N>,
}

/// Retains rule-local work and freezes access-path advice before any task runs.
#[derive(Debug)]
pub(super) struct Frame<'r, I: TermIdentity = TermId, const N: usize = 4>
where
    Arity<N>: StoreShape<N>,
{
    rules: Vec<Rule<'r, I, N>>,
    indexes: DeltaIndexes<I>,
    merged: usize,
    buffer: RoundBuffer<'r, I, N>,
    steps: u64,
    refused: bool,
    stopped: bool,
    meter_traversal: bool,
    #[cfg(test)]
    row_visits: u64,
}

impl<'r, I: TermIdentity, const N: usize> Frame<'r, I, N>
where
    Arity<N>: StoreShape<N>,
{
    pub(super) fn new<D: TermDictionary<Id = I>>(
        entries: &[RuleEntry<'r, N>],
        snapshot: RoundSnapshot<'_, D, N>,
    ) -> Result<Self, EvalError<D::Error>> {
        Self::with_indexes(entries, snapshot, None)
    }

    pub(super) fn with_indexes<D: TermDictionary<Id = I>>(
        entries: &[RuleEntry<'r, N>],
        snapshot: RoundSnapshot<'_, D, N>,
        indexes: Option<DeltaIndexes<I>>,
    ) -> Result<Self, EvalError<D::Error>> {
        Self::with_indexes_in(entries, snapshot, indexes, &mut JoinMemory::Resident)
    }

    pub(super) fn with_indexes_in<D: TermDictionary<Id = I>>(
        entries: &[RuleEntry<'r, N>],
        snapshot: RoundSnapshot<'_, D, N>,
        indexes: Option<DeltaIndexes<I>>,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<Self, EvalError<D::Error>> {
        debug_assert!(matches!(storage, JoinMemory::Resident) || indexes.is_some());
        let mut rules = Vec::new();
        storage.reserve(&mut rules, entries.len())?;
        for &entry in entries {
            let counts = constant_pattern_counts_in(entry.plan, snapshot.rel, entry.delta, storage)
                .map_err(EvalError::from_dictionary)?;
            rules.push(Rule {
                entry,
                counts,
                frame: None,
            });
        }
        let indexes = match indexes {
            Some(indexes) => indexes,
            None => DeltaIndexes::build(snapshot.rel, entries.iter().map(|entry| entry.delta))?,
        };
        Ok(Self {
            rules,
            indexes,
            merged: 0,
            buffer: RoundBuffer::with_original(matches!(storage, JoinMemory::Original(_))),
            steps: 0,
            refused: false,
            stopped: false,
            meter_traversal: false,
            #[cfg(test)]
            row_visits: 0,
        })
    }

    pub(super) fn prepare_frozen_exchanges<D: TermDictionary<Id = I>, A: Admission + ?Sized>(
        &mut self,
        rel: &RelationStore<D, N>,
        memory: &mut Memory<'_, A>,
        charge: &mut impl FnMut(usize) -> Result<(), EvalError<D::Error>>,
    ) -> Result<(), EvalError<D::Error>> {
        for rule in &mut self.rules {
            let first_count = rule.counts.first().copied().flatten();
            let snapshot = JoinSnapshot {
                rel,
                delta: rule.entry.delta,
                indexes: &self.indexes,
                seed: None,
            };
            if let Some(frame) =
                exchange::prepare(rule.entry, snapshot, first_count, memory, charge)?
            {
                rule.frame = Some(rule::Frame::with_exchange(
                    memory.boxed(frame)?,
                    self.buffer.entries.is_original(),
                ));
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn uses_exchange(&self, index: usize) -> bool {
        self.rules[index]
            .frame
            .as_ref()
            .is_some_and(rule::Frame::uses_exchange)
    }

    pub(super) fn is_complete(&self) -> bool {
        self.merged == self.rules.len()
    }

    pub(super) fn with_analysis_work(mut self) -> Self {
        self.meter_traversal = true;
        self
    }

    pub(super) fn refused(&self) -> bool {
        self.refused
    }

    pub(super) fn stopped(&self) -> bool {
        self.stopped
    }

    /// Successful cumulative credits; a page's refusal sentinel is not work.
    pub(super) fn successful_steps(&self) -> u64 {
        self.steps
    }

    #[cfg(test)]
    pub(super) fn row_visits(&self) -> u64 {
        self.row_visits
    }

    /// Resume original frames; a new page supplies credits, never new rule advice.
    pub(super) fn advance<D: TermDictionary<Id = I>>(
        &mut self,
        snapshot: RoundSnapshot<'_, D, N>,
        execution: RoundExecution,
        strategy: JoinStrategy,
        allowance: u64,
        control: RoundControl<'_, D, N>,
        evidence: &mut Option<&mut dyn RuleEvidence<D, N>>,
    ) -> Result<(), EvalError<D::Error>> {
        self.advance_in(
            snapshot,
            &Drive {
                execution,
                strategy,
                allowance,
                control,
            },
            evidence,
            &mut JoinMemory::Resident,
        )
    }

    pub(super) fn advance_in<D: TermDictionary<Id = I>>(
        &mut self,
        snapshot: RoundSnapshot<'_, D, N>,
        drive: &Drive<'_, D, N>,
        evidence: &mut Option<&mut dyn RuleEvidence<D, N>>,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<(), EvalError<D::Error>> {
        let Drive {
            execution,
            strategy,
            allowance,
            control,
        } = *drive;
        snapshot
            .rel
            .interner()
            .check_read()
            .map_err(EvalError::Source)?;
        let snapshot = RoundSnapshot {
            delta_indexes: Some(&self.indexes),
            ..snapshot
        };
        // Even parallel tasks complete their indexed collection before this
        // invocation returns, so their atomic credits can borrow the stack.
        let shared = StepPool::default();
        let mut pool = StepGovernor::with_pool(allowance, StepPoolOwner::Borrowed(&shared))
            .with_stop(control.stop);
        pool.meter_traversal = self.meter_traversal;
        // A restatement adds no fact, but it is a derivation whose evidence counts.
        pool.keep_restatements = evidence.is_some();
        let guarded = self.rules.iter().any(|rule| rule.entry.rule.is_guarded());
        if evidence.is_some() || guarded || !execution.should_parallelize(self.rules.len()) {
            while self.merged < self.rules.len() {
                let position = self.merged;
                let task = self.rules[position].advance(
                    snapshot,
                    strategy,
                    control.guards,
                    pool.task(),
                    evidence,
                    storage,
                )?;
                #[cfg(test)]
                {
                    self.row_visits = self.row_visits.saturating_add(task.row_visits);
                }
                #[cfg(not(test))]
                drop(task);
                Self::merge_ready(
                    &mut self.rules,
                    &mut self.merged,
                    &mut self.buffer,
                    snapshot.rel,
                    storage,
                )?;
                if pool.spent() {
                    break;
                }
            }
        } else {
            debug_assert!(matches!(storage, JoinMemory::Resident));
            // Indexed collection keeps the original first error and program order.
            let tasks: Vec<_> = purrdf_par::map_mut(&mut self.rules[self.merged..], |rule| {
                rule.advance(
                    snapshot,
                    strategy,
                    &NoGuards,
                    pool.task(),
                    &mut None,
                    &mut JoinMemory::Resident,
                )
            });
            for task in tasks {
                let task = task?;
                #[cfg(test)]
                {
                    self.row_visits = self.row_visits.saturating_add(task.row_visits);
                }
                #[cfg(not(test))]
                drop(task);
            }
            Self::merge_ready(
                &mut self.rules,
                &mut self.merged,
                &mut self.buffer,
                snapshot.rel,
                &mut JoinMemory::Resident,
            )?;
        }
        self.steps = self
            .steps
            .saturating_add(pool.pool.used.load(Ordering::Relaxed));
        self.refused = pool.refused();
        self.stopped = pool.stopped();
        snapshot
            .rel
            .interner()
            .check_read()
            .map_err(EvalError::Source)
    }

    /// Only a completed prefix is reduced before entering later serial callbacks.
    fn merge_ready<D: TermDictionary<Id = I>>(
        rules: &mut [Rule<'r, I, N>],
        merged: &mut usize,
        buffer: &mut RoundBuffer<'r, I, N>,
        rel: &RelationStore<D, N>,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<(), EvalError<D::Error>> {
        while let Some(rule) = rules.get_mut(*merged) {
            if !rule.frame.as_ref().is_some_and(rule::Frame::is_complete) {
                break;
            }
            let frame = rule.frame.take().expect("the original rule completed");
            buffer.merge_from(frame.into_buffer(), rel, storage)?;
            *merged += 1;
        }
        Ok(())
    }

    /// Ordinary hard-refusal callers consume pending buffers in the original order.
    pub(super) fn into_buffer<D: TermDictionary<Id = I>>(
        mut self,
        rel: &RelationStore<D, N>,
    ) -> Result<RoundBuffer<'r, I, N>, EvalError<D::Error>> {
        for rule in &mut self.rules[self.merged..] {
            if let Some(frame) = rule.frame.take() {
                self.buffer
                    .merge_from(frame.into_buffer(), rel, &mut JoinMemory::Resident)?;
            }
        }
        self.buffer.join_steps = self.steps.saturating_add(u64::from(self.refused));
        self.buffer.join_refused = self.refused;
        self.buffer.stopped = self.stopped;
        rel.interner().check_read().map_err(EvalError::Source)?;
        Ok(self.buffer)
    }
}
