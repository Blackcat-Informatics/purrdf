// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Representation changes do not alter exact source support identities.

use super::{Meter, TermId, TerminationError};
use purrdf_lex::allocation::{Admission, Memory, StorageError};
use purrdf_lex::walk::try_sort_unstable_by;

pub(super) enum ExactSupport {
    Sparse(Vec<u64>),
    Dense(Vec<u64>),
}

impl ExactSupport {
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
    use purrdf_lex::allocation::Resident;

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
            limits: Default::default(),
            stop: None,
        };
        let sparse = ExactSupport::collect(inputs(), 8192, &mut memory, &mut meter).unwrap();
        let dense = ExactSupport::collect(inputs(), 131, &mut memory, &mut meter).unwrap();
        assert!(sparse.ids().eq(dense.ids()));
        assert!(dense.ids().eq([0, 3, 64, 129, 130]));
    }
}
