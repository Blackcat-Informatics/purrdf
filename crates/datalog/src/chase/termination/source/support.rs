// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Representation changes do not alter exact source support identities.

use super::{Meter, TermId, TerminationError};
use purrdf_core::hash::table::HashTable;
use purrdf_core::hash::{hash_table_retained_bound, reserve_table_with_memory};
use purrdf_hash::fixed::FixedState;
use purrdf_lex::allocation::{Admission, Memory, StorageError, growth_capacity};
use purrdf_lex::control::ControlledError;
use purrdf_lex::walk::try_sort_unstable_by;
use std::hash::BuildHasher;
use std::num::NonZeroUsize;

/// An admitted native index for exact content in a separate flat arena.
/// A matching fingerprint is only advice. The caller compares original IDs.
#[derive(Default)]
pub(super) struct ContentIndex(HashTable<(u64, usize)>);

impl ContentIndex {
    pub(super) fn find(
        &self,
        hash: u64,
        meter: &mut Meter<'_>,
        mut equal: impl FnMut(usize, &mut Meter<'_>) -> Result<bool, TerminationError>,
    ) -> Result<Option<usize>, TerminationError> {
        self.0
            .find_with_control(
                hash,
                |&(stored, at), meter| {
                    if stored == hash {
                        equal(at, meter)
                    } else {
                        Ok(false)
                    }
                },
                meter,
            )
            .map(|entry| entry.map(|&(_, at)| at))
    }

    pub(super) fn insert<A: Admission + ?Sized>(
        &mut self,
        hash: u64,
        offset: usize,
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
    ) -> Result<(), TerminationError> {
        let required = self.0.len() + 1;
        if required > self.0.capacity() {
            meter.charge(self.0.len())?;
            reserve_table_with_memory(&mut self.0, required, |&(hash, _)| hash, memory)?;
        }
        self.0
            .try_insert_unique_with_control(hash, (hash, offset), |&(hash, _), _| Ok(hash), meter)
            .map_err(|refusal| match refusal.cause {
                ControlledError::Control(error) => error,
                ControlledError::Native(_) => StorageError::AllocationFailed.into(),
            })?;
        Ok(())
    }

    pub(super) fn release<A: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        let bytes = hash_table_retained_bound(&self.0).ok_or(StorageError::SizeOverflow)?;
        drop(self);
        memory.release_bytes(bytes)
    }
}

/// Retain one row per exact projected tuple, including cross-column correlations.
/// Match multiplicity and hash-table order do not enter the published support.
pub(super) struct ExactRows {
    width: usize,
    terms: Vec<TermId>,
    order: Vec<usize>,
}

impl ExactRows {
    pub(super) fn collect<A: Admission + ?Sized>(
        rows: impl Iterator<Item = impl ExactSizeIterator<Item = Result<TermId, StorageError>>>,
        width: NonZeroUsize,
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
    ) -> Result<Self, TerminationError> {
        let width = width.get();
        let mut terms = Vec::new();
        let mut index = ContentIndex::default();
        let state = FixedState::new();
        for row in rows {
            if row.len() != width {
                return Err(TerminationError::InvalidEvidence);
            }
            meter.charge(width)?;
            let start = terms.len();
            let end = start.checked_add(width).ok_or(StorageError::SizeOverflow)?;
            if end > terms.capacity() {
                let capacity = growth_capacity::<TermId>(terms.capacity(), end)?;
                memory.reserve(&mut terms, capacity)?;
            }
            for term in row {
                terms.push(term?);
            }
            let candidate = &terms[start..end];
            let hash = state.hash_one(candidate);
            let duplicate = index.find(hash, meter, |offset, meter| {
                meter.charge(width)?;
                Ok(terms[offset..offset + width] == *candidate)
            })?;
            if duplicate.is_some() {
                terms.truncate(start);
                continue;
            }
            index.insert(hash, start, memory, meter)?;
        }
        index.release(memory)?;
        let count = terms.len() / width;
        let mut order = Vec::new();
        meter.charge(count)?;
        memory.reserve(&mut order, count)?;
        order.extend((0..terms.len()).step_by(width));
        let row = |offset| &terms[offset..offset + width];
        try_sort_unstable_by(&mut order, |&left, &right| {
            meter.charge(width)?;
            Ok::<_, TerminationError>(row(left).cmp(row(right)))
        })?;
        Ok(Self {
            width,
            terms,
            order,
        })
    }

    pub(super) fn rows(&self) -> impl Iterator<Item = &[TermId]> {
        self.order
            .iter()
            .map(|&offset| &self.terms[offset..offset + self.width])
    }

    pub(super) fn release<A: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        memory.release_vec(self.order)?;
        memory.release_vec(self.terms)
    }
}

pub(super) enum ExactSupport {
    Sparse(Vec<u64>),
    Dense(Vec<u64>),
}

impl ExactSupport {
    /// A factor can replay this membership once per exact emitted prefix. A
    /// dense set chosen from join multiplicity can turn out sparse after
    /// deduplication, so compact it before repeated walks of empty words.
    pub(super) fn for_replay<A: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
    ) -> Result<Self, TerminationError> {
        let Self::Dense(words) = &self else {
            return Ok(self);
        };
        meter.charge(words.len())?;
        let count = words.iter().map(|word| word.count_ones() as usize).sum();
        if count >= words.len() {
            return Ok(self);
        }
        let mut ids = Vec::new();
        memory.reserve(&mut ids, count)?;
        meter.charge(words.len())?;
        meter.charge(count)?;
        ids.extend(self.ids());
        self.release(memory)?;
        Ok(Self::Sparse(ids))
    }

    pub(super) fn charge_scan(&self, meter: &mut Meter<'_>) -> Result<(), TerminationError> {
        match self {
            Self::Dense(words) => meter.charge(words.len()),
            Self::Sparse(_) => Ok(()),
        }
    }

    pub(super) fn collect<A: Admission + ?Sized>(
        values: impl ExactSizeIterator<Item = Result<TermId, StorageError>>,
        domain: usize,
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
    ) -> Result<Self, TerminationError> {
        let words = domain.div_ceil(u64::BITS as usize);
        let mut storage = Vec::new();
        if words < values.len() {
            meter.charge(words)?;
            memory.reserve(&mut storage, words)?;
            storage.resize(words, 0);
            for value in values {
                meter.charge(1)?;
                let index = value?.address()?;
                let word = storage
                    .get_mut(index / u64::BITS as usize)
                    .ok_or(TerminationError::InvalidEvidence)?;
                *word |= 1 << (index % u64::BITS as usize);
            }
            Ok(Self::Dense(storage))
        } else {
            memory.reserve(&mut storage, values.len())?;
            for value in values {
                meter.charge(1)?;
                storage.push(value?.index());
            }
            try_sort_unstable_by(&mut storage, |a, b| {
                meter.charge(1)?;
                Ok::<_, TerminationError>(a.cmp(b))
            })?;
            meter.charge(storage.len())?;
            storage.dedup();
            Ok(Self::Sparse(storage))
        }
    }

    /// Canonical member stream for both equality and receipt publication.
    pub(super) fn ids(&self) -> impl Iterator<Item = u64> + '_ {
        let (sparse, dense) = match self {
            Self::Sparse(storage) => (storage.as_slice(), &[][..]),
            Self::Dense(storage) => (&[][..], storage.as_slice()),
        };
        sparse
            .iter()
            .copied()
            .chain(
                dense
                    .iter()
                    .copied()
                    .enumerate()
                    .flat_map(|(word, mut bits)| {
                        core::iter::from_fn(move || {
                            if bits == 0 {
                                return None;
                            }
                            let bit = bits.trailing_zeros();
                            bits &= bits - 1;
                            Some(word as u64 * u64::from(u64::BITS) + u64::from(bit))
                        })
                    }),
            )
    }

    pub(super) fn release<A: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        match self {
            Self::Sparse(storage) | Self::Dense(storage) => memory.release_vec(storage),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chase::AnalysisLimits;
    use purrdf_lex::allocation::Resident;
    use std::collections::BTreeSet;

    #[test]
    fn shared_multicolumn_support_matches_exact_projected_sets() {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let mut meter = Meter {
            work: 0,
            limits: AnalysisLimits::default(),
            stop: None,
        };
        for width in 2..=4 {
            for seed in 0..12_u64 {
                let mut random = seed;
                let mut samples = Vec::new();
                for _ in 0..257 {
                    let mut tuple = Vec::new();
                    for _ in 0..width {
                        random = random
                            .wrapping_mul(6_364_136_223_846_793_005)
                            .wrapping_add(1);
                        tuple.push(TermId::from_index((random >> 55) % 7).unwrap());
                    }
                    samples.push(tuple);
                }
                let expected: BTreeSet<_> = samples.iter().map(Vec::as_slice).collect();
                let support = ExactRows::collect(
                    samples.iter().rev().map(|row| row.iter().copied().map(Ok)),
                    NonZeroUsize::new(width).unwrap(),
                    &mut memory,
                    &mut meter,
                )
                .unwrap();
                assert!(support.rows().eq(expected));
                support.release(&mut memory).unwrap();
                assert_eq!(memory.admitted_bytes(), 0);
            }
        }
    }

    #[test]
    fn sparse_and_dense_support_publish_the_same_exact_term_stream() {
        let original = [129, 3, 64, 0, 3, 64, 130];
        let inputs = || {
            original
                .into_iter()
                .map(|id| Ok(TermId::from_index(id).unwrap()))
        };
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let mut meter = Meter {
            work: 0,
            limits: AnalysisLimits::default(),
            stop: None,
        };
        let sparse = ExactSupport::collect(inputs(), 8192, &mut memory, &mut meter).unwrap();
        let dense = ExactSupport::collect(inputs(), 131, &mut memory, &mut meter).unwrap();
        assert!(sparse.ids().eq(dense.ids()));
        assert!(dense.ids().eq([0, 3, 64, 129, 130]));
    }

    #[test]
    fn repeated_factored_support_pays_for_members_not_empty_domain_words() {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let mut meter = Meter {
            work: 0,
            limits: AnalysisLimits::default(),
            stop: None,
        };
        let id = TermId::from_index(4_095).unwrap();
        let support = ExactSupport::collect(
            std::iter::repeat_n(Ok(id), 256),
            4_096,
            &mut memory,
            &mut meter,
        )
        .unwrap()
        .for_replay(&mut memory, &mut meter)
        .unwrap();
        let before = meter.work;
        for _ in 0..16 {
            support.charge_scan(&mut meter).unwrap();
            for member in support.ids() {
                meter.charge(1).unwrap();
                assert_eq!(member, id.index());
            }
        }
        assert_eq!(meter.work - before, 16);
        support.release(&mut memory).unwrap();
        assert_eq!(memory.admitted_bytes(), 0);
    }
}
