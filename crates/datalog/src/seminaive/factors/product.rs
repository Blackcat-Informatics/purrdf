// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! An owned odometer over the original projected factor frontiers.

use super::{JoinMemory, ModeTables, Product, Witnesses};
use crate::dictionary::TermDictionary;
use crate::seminaive::{EvalError, RoundBuffer, StepGovernor, evidence::RuleEvidence};
use crate::store::{Arity, StoreShape};
use purrdf_core::SmallVec;

/// Only coordinates persist; the original relations and projections may move.
#[derive(Debug)]
pub(super) struct Frame {
    positions: SmallVec<[usize; 8]>,
    complete: bool,
}

impl Frame {
    #[cfg(test)]
    pub(super) fn new(tables: &ModeTables<'_>) -> Self {
        Self::new_in(tables, &mut JoinMemory::Resident)
            .expect("resident product coordinates do not use a grant")
    }

    pub(super) fn new_in(
        tables: &ModeTables<'_>,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<Self, crate::seminaive::StorageError> {
        let complete = tables.len() == 0 || tables.iter().any(<[_]>::is_empty);
        let mut positions = SmallVec::new();
        if !complete {
            if tables.len() > 8 {
                let mut spill = Vec::new();
                storage.reserve(&mut spill, tables.len())?;
                spill.resize(tables.len(), 0);
                positions = SmallVec::from_vec(spill);
            } else {
                positions.resize(tables.len(), 0);
            }
        }
        Ok(Self {
            positions,
            complete,
        })
    }

    pub(super) fn release_in(
        self,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<(), crate::seminaive::StorageError> {
        let bytes = if self.positions.spilled() {
            self.positions.capacity() * size_of::<usize>()
        } else {
            0
        };
        drop(self);
        storage.release_bytes(bytes)
    }

    pub(super) const fn is_complete(&self) -> bool {
        self.complete
    }

    /// Emit each original combination once, advancing only after admitted output.
    #[cfg(test)]
    pub(super) fn advance<'r, D: TermDictionary, const N: usize>(
        &mut self,
        product: &Product<'_, 'r, D, N>,
        buffer: &mut RoundBuffer<'r, D::Id, N>,
        governor: &mut StepGovernor<'_>,
        evidence: &mut Option<&mut dyn RuleEvidence<D, N>>,
    ) -> Result<(), EvalError<D::Error>>
    where
        Arity<N>: StoreShape<N>,
    {
        self.advance_in(
            product,
            buffer,
            governor,
            evidence,
            &mut JoinMemory::Resident,
            &mut Vec::new(),
        )
    }

    pub(super) fn advance_in<'r, D: TermDictionary, const N: usize>(
        &mut self,
        product: &Product<'_, 'r, D, N>,
        buffer: &mut RoundBuffer<'r, D::Id, N>,
        governor: &mut StepGovernor<'_>,
        evidence: &mut Option<&mut dyn RuleEvidence<D, N>>,
        storage: &mut JoinMemory<'_, '_>,
        sources: &mut Vec<crate::seminaive::SourceRow<D::Id, N>>,
    ) -> Result<(), EvalError<D::Error>>
    where
        Arity<N>: StoreShape<N>,
    {
        product
            .snapshot
            .rel
            .interner()
            .check_read()
            .map_err(EvalError::Source)?;
        while !self.complete && !governor.spent() {
            let chosen = self
                .positions
                .iter()
                .enumerate()
                .map(|(factor, &row)| Witnesses {
                    frontier: &product.tables.at(factor)[row],
                    relation: &product.relations[factor],
                });
            if !product.emit(chosen, buffer, governor, evidence, storage, sources)? {
                break;
            }
            self.complete = true;
            for factor in (0..self.positions.len()).rev() {
                self.positions[factor] += 1;
                if self.positions[factor] < product.tables.at(factor).len() {
                    self.complete = false;
                    break;
                }
                self.positions[factor] = 0;
            }
        }
        product
            .snapshot
            .rel
            .interner()
            .check_read()
            .map_err(EvalError::Source)
    }
}
