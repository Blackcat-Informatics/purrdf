// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Original-account storage for staged facts and shared firing premises.

use purrdf_core::hash::{hash_table_retained_bound, reserve_table_with_memory, table::HashTable};
use purrdf_hash::fixed::hash_one;
use purrdf_lex::allocation::{Admission, Memory, StorageError, growth_capacity, shared::Shared};

use super::ChaseFiring;
use crate::clause::{ClauseAtom, ClauseSurface, ClauseTerm};
use crate::dictionary::try_map_row;
use crate::store::{Arity, ShapeFact, StoreShape};

pub(super) type Grounded<'a, const N: usize> = [ClauseSurface<'a>; N];

pub(super) fn ground<'a, const N: usize>(
    atom: &'a ClauseAtom<N>,
    binding: impl Fn(&str) -> &'a str,
) -> Grounded<'a, N> {
    atom.terms().map(|term| match term {
        ClauseTerm::Var(name) => ClauseSurface::surface(binding(name)),
        constant => ClauseSurface::of(constant).expect("a constant has a lexical surface"),
    })
}

fn own_fact<A: Admission + ?Sized, const N: usize>(
    grounded: &Grounded<'_, N>,
    memory: &mut Memory<'_, A>,
) -> Result<ShapeFact<N>, StorageError>
where
    Arity<N>: StoreShape<N>,
{
    memory.scope(|memory| {
        let terms = try_map_row(*grounded, |term| term.owned_in(memory))?;
        Ok(Arity::<N>::fact(terms))
    })
}

pub(super) struct PendingHead<const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    pub(super) fact: ShapeFact<N>,
    pub(super) clause: usize,
    pub(super) proof: Option<ChaseFiring<N>>,
    fact_bytes: usize,
    hash: u64,
}

impl<const N: usize> PendingHead<N>
where
    Arity<N>: StoreShape<N>,
{
    fn matches(&self, candidate: &Grounded<'_, N>) -> bool {
        Arity::<N>::fact_terms(&self.fact)
            .into_iter()
            .zip(candidate)
            .all(|(stored, candidate)| ClauseSurface::surface(stored) == *candidate)
    }

    pub(super) fn discard<A: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        let Self {
            fact,
            fact_bytes,
            proof,
            ..
        } = self;
        drop(fact);
        memory.release_bytes(fact_bytes)?;
        if let Some(proof) = proof {
            proof.premises.retire(memory)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) enum Vacant {
    Inline,
    Indexed(u64),
}

/// The first fact stays inline. Only a second distinct winner buys indexing
/// and dense storage. During publication only the original winning rows remain.
pub(super) struct PendingFacts<const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    first: Option<PendingHead<N>>,
    rows: Vec<PendingHead<N>>,
    index: HashTable<usize>,
}

impl<const N: usize> PendingFacts<N>
where
    Arity<N>: StoreShape<N>,
{
    pub(super) const fn new() -> Self {
        Self {
            first: None,
            rows: Vec::new(),
            index: HashTable::new(),
        }
    }

    fn vacant(&self, row: &Grounded<'_, N>) -> Option<Vacant> {
        if let Some(first) = &self.first {
            return (!first.matches(row)).then(|| Vacant::Indexed(hash_one(row)));
        }
        if self.rows.is_empty() {
            return Some(Vacant::Inline);
        }
        let hash = hash_one(row);
        self.index
            .find(hash, |&index| self.rows[index].matches(row))
            .is_none()
            .then_some(Vacant::Indexed(hash))
    }

    pub(super) fn stage<A: Admission + ?Sized>(
        &mut self,
        row: &Grounded<'_, N>,
        clause: usize,
        proof: impl FnOnce(&mut Memory<'_, A>) -> Result<Option<ChaseFiring<N>>, StorageError>,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        let Some(key) = self.vacant(row) else {
            return Ok(());
        };
        let proof = proof(memory)?;
        let before = memory.admitted_bytes();
        let fact = own_fact(row, memory)?;
        let mut head = PendingHead {
            fact,
            clause,
            proof,
            fact_bytes: memory.admitted_bytes() - before,
            hash: 0,
        };
        let Vacant::Indexed(hash) = key else {
            self.first = Some(head);
            return Ok(());
        };
        let needed = self
            .rows
            .len()
            .checked_add(1 + usize::from(self.first.is_some()))
            .ok_or(StorageError::SizeOverflow)?;
        reserve_table_with_memory(&mut self.index, needed, |&i| self.rows[i].hash, memory)?;
        let capacity = growth_capacity::<PendingHead<N>>(self.rows.capacity(), needed)?;
        memory.reserve(&mut self.rows, capacity)?;
        if let Some(mut first) = self.first.take() {
            first.hash = hash_one(&Arity::<N>::fact_terms(&first.fact).map(ClauseSurface::surface));
            self.rows.push(first);
            self.index
                .insert_unique(self.rows[0].hash, 0, |&i| self.rows[i].hash);
        }
        head.hash = hash;
        let index = self.rows.len();
        self.rows.push(head);
        self.index
            .insert_unique(hash, index, |&i| self.rows[i].hash);
        Ok(())
    }

    pub(super) fn seal<A: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        let index = core::mem::take(&mut self.index);
        let bytes = hash_table_retained_bound(&index).ok_or(StorageError::SizeOverflow)?;
        drop(index);
        memory.release_bytes(bytes)?;
        // Pop from the end without moving or rebalancing any surviving row.
        self.rows.sort_unstable_by(|a, b| b.fact.cmp(&a.fact));
        Ok(())
    }

    pub(super) fn peek(&self) -> Option<&PendingHead<N>> {
        self.first.as_ref().or_else(|| self.rows.last())
    }

    pub(super) fn pop(&mut self) -> Option<PendingHead<N>> {
        self.first.take().or_else(|| self.rows.pop())
    }

    pub(super) fn scratch_bytes(&self) -> usize {
        debug_assert!(self.peek().is_none());
        self.rows.capacity() * size_of::<PendingHead<N>>()
    }
}

/// Immutable premises shared by all the recorded heads of one firing. Every
/// owner is private to that chase, so its last owner controls the original grant.
#[derive(Debug)]
pub(super) struct Premises<const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    pub(super) facts: Shared<Vec<ShapeFact<N>>>,
    bytes: usize,
}

impl<const N: usize> Premises<N>
where
    Arity<N>: StoreShape<N>,
{
    pub(super) fn record<'a, A: Admission + ?Sized>(
        rows: impl Iterator<Item = Grounded<'a, N>>,
        memory: &mut Memory<'_, A>,
    ) -> Result<Self, StorageError> {
        memory.scope(|memory| {
            let before = memory.admitted_bytes();
            let facts = memory.try_map(rows, |row, memory| own_fact(&row, memory))?;
            memory.add_bytes(Shared::<Vec<ShapeFact<N>>>::allocation_layout().size())?;
            let facts = Shared::try_new(facts).map_err(|_| StorageError::AllocationFailed)?;
            Ok(Self {
                facts,
                bytes: memory.admitted_bytes() - before,
            })
        })
    }

    pub(super) fn share(&self) -> Result<Self, StorageError> {
        Ok(Self {
            facts: self
                .facts
                .try_clone()
                .map_err(|_| StorageError::SizeOverflow)?,
            bytes: self.bytes,
        })
    }

    pub(super) fn retire<A: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        let bytes = if self.facts.strong_count() == 1 {
            self.bytes
        } else {
            0
        };
        drop(self);
        memory.release_bytes(bytes)
    }
}
