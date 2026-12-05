// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Owned Full/New discovery and productive-anchor Old/Full context scheduling.

use super::{FactorRelations, matches};
use crate::allocation::JoinMemory;
use crate::dictionary::{TermDictionary, TermIdentity};
use crate::id::TermId;
use crate::seminaive::{
    EvalError, JoinScan, JoinSnapshot, RuleEntry, Scan, StepGovernor, StorageError,
    delta_can_match, evidence::RuleEvidence, join,
};
use crate::store::{Arity, StoreShape};

#[derive(Debug)]
enum Phase {
    Full {
        factor: usize,
    },
    New {
        factor: usize,
        anchor: usize,
    },
    Context {
        factor: usize,
        first: usize,
        last: usize,
    },
    Complete,
}

/// The original disjoint delta anchors and only the context productive anchors need.
#[derive(Debug)]
pub(super) struct Frame<I: TermIdentity = TermId, const N: usize = 4>
where
    Arity<N>: StoreShape<N>,
{
    phase: Phase,
    active: Option<matches::Frame<I, N>>,
    relations: FactorRelations<I, N>,
}

impl<I: TermIdentity, const N: usize> Frame<I, N>
where
    Arity<N>: StoreShape<N>,
{
    /// Begin the original all-row seed or productive-delta discovery law.
    #[cfg(test)]
    pub(super) fn new(factors: usize, full: bool) -> Self {
        Self::new_in(factors, full, &mut JoinMemory::Resident)
            .expect("resident factor preparation has no grant")
    }

    pub(super) fn new_in(
        factors: usize,
        full: bool,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<Self, StorageError> {
        let mut relations = Vec::new();
        storage.reserve(&mut relations, factors)?;
        Ok(Self {
            phase: if full {
                Phase::Full { factor: 0 }
            } else {
                Phase::New {
                    factor: 0,
                    anchor: 0,
                }
            },
            active: None,
            relations,
        })
    }

    pub(super) fn is_complete(&self) -> bool {
        matches!(self.phase, Phase::Complete)
    }

    /// Incomplete mode relations remain internal, never an apparently complete body.
    #[cfg(test)]
    pub(super) fn into_output(mut self) -> FactorRelations<I, N> {
        if self.is_complete() {
            self.take_output()
        } else {
            Vec::new()
        }
    }

    pub(super) fn take_output(&mut self) -> FactorRelations<I, N> {
        debug_assert!(self.is_complete());
        std::mem::take(&mut self.relations)
    }

    /// Resume the active native match before probing another factor or anchor.
    #[cfg(test)]
    pub(super) fn advance<D: TermDictionary<Id = I>>(
        &mut self,
        entry: RuleEntry<'_, N>,
        snapshot: JoinSnapshot<'_, D, N>,
        governor: &mut StepGovernor<'_>,
        evidence: &mut Option<&mut dyn RuleEvidence<D, N>>,
    ) -> Result<(), EvalError<D::Error>> {
        self.advance_in(
            entry,
            snapshot,
            governor,
            evidence,
            &mut JoinMemory::Resident,
        )
    }

    pub(super) fn advance_in<D: TermDictionary<Id = I>>(
        &mut self,
        entry: RuleEntry<'_, N>,
        snapshot: JoinSnapshot<'_, D, N>,
        governor: &mut StepGovernor<'_>,
        evidence: &mut Option<&mut dyn RuleEvidence<D, N>>,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<(), EvalError<D::Error>> {
        snapshot
            .rel
            .interner()
            .check_read()
            .map_err(EvalError::Source)?;
        while !governor.spent() {
            let factors = &entry.runtime.factors;
            let (position, scan, replace) = match &mut self.phase {
                Phase::Complete => break,
                Phase::Full { factor } => {
                    if *factor == factors.len() {
                        self.phase = Phase::Complete;
                        continue;
                    }
                    (*factor, JoinScan::Uniform(Scan::Full), false)
                }
                Phase::New { factor, anchor } => {
                    if *factor == factors.len() {
                        let mut productive = self
                            .relations
                            .iter()
                            .enumerate()
                            .filter(|(_, rows)| !rows.is_empty())
                            .map(|(index, _)| index);
                        if let Some(first) = productive.next() {
                            self.phase = Phase::Context {
                                factor: 0,
                                first,
                                last: productive.next_back().unwrap_or(first),
                            };
                        } else {
                            release_relations(std::mem::take(&mut self.relations), storage)?;
                            self.phase = Phase::Complete;
                        }
                        continue;
                    }
                    if self.relations.len() == *factor {
                        self.relations.push(Vec::new());
                    }
                    let Some(&position) = factors[*factor].positions.get(*anchor) else {
                        *factor += 1;
                        *anchor = 0;
                        continue;
                    };
                    if self.active.is_none()
                        && !delta_can_match(entry.plan.operator_at(position), snapshot)
                            .map_err(EvalError::Source)?
                    {
                        *anchor += 1;
                        continue;
                    }
                    (*factor, JoinScan::DeltaPosition(position), false)
                }
                Phase::Context {
                    factor,
                    first,
                    last,
                } => {
                    if *factor == factors.len() {
                        self.phase = Phase::Complete;
                        continue;
                    }
                    if *first < *factor {
                        (*factor, JoinScan::Uniform(Scan::Full), true)
                    } else if *factor < *last {
                        (*factor, JoinScan::Uniform(Scan::OldOnly), false)
                    } else {
                        if self.relations[*factor].is_empty() {
                            release_relations(std::mem::take(&mut self.relations), storage)?;
                            self.phase = Phase::Complete;
                        } else {
                            *factor += 1;
                        }
                        continue;
                    }
                }
            };
            if self.active.is_none() {
                self.active = Some(
                    matches::Frame::new_in(&factors[position], entry, snapshot, scan, storage)
                        .map_err(EvalError::from_dictionary)?,
                );
            }
            let active = self
                .active
                .as_mut()
                .expect("the original mode match is retained");
            active.advance_in(
                &factors[position],
                entry,
                snapshot,
                governor,
                evidence,
                storage,
            )?;
            if !active.is_complete() {
                break;
            }
            let rows = self
                .active
                .take()
                .expect("the mode match completed")
                .into_output();
            match &mut self.phase {
                Phase::Full { factor } => {
                    if rows.is_empty() {
                        join::release_rows(rows, storage)?;
                        release_relations(std::mem::take(&mut self.relations), storage)?;
                        self.phase = Phase::Complete;
                    } else {
                        self.relations.push(rows);
                        *factor += 1;
                    }
                }
                Phase::New { factor, anchor } => {
                    join::append_rows(&mut self.relations[*factor], rows, false, storage)?;
                    *anchor += 1;
                }
                Phase::Context { factor, .. } => {
                    if replace {
                        join::release_rows(
                            std::mem::replace(&mut self.relations[*factor], rows),
                            storage,
                        )?;
                    } else {
                        join::append_rows(&mut self.relations[*factor], rows, true, storage)?;
                    }
                    if self.relations[*factor].is_empty() {
                        release_relations(std::mem::take(&mut self.relations), storage)?;
                        self.phase = Phase::Complete;
                    } else {
                        *factor += 1;
                    }
                }
                Phase::Complete => unreachable!("an original mode match is active"),
            }
        }
        snapshot
            .rel
            .interner()
            .check_read()
            .map_err(EvalError::Source)
    }
}

pub(super) fn release_relations<I: TermIdentity, const N: usize>(
    relations: FactorRelations<I, N>,
    storage: &mut JoinMemory<'_, '_>,
) -> Result<(), StorageError>
where
    Arity<N>: StoreShape<N>,
{
    if matches!(storage, JoinMemory::Resident) {
        drop(relations);
        return Ok(());
    }
    let bytes = relations.capacity() * size_of::<Vec<super::SlotSolution<I, N>>>();
    for rows in relations {
        join::release_rows(rows, storage)?;
    }
    storage.release_bytes(bytes)
}
