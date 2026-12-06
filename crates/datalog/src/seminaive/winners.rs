// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact winning candidates and the original allocation of a frozen round.

use super::{
    BTreeMap, Candidate, CandidateView, EvalError, HeadKey, RelationStore, TermDictionary,
    TermIdentity,
};
use crate::allocation::JoinMemory;
use crate::store::{Arity, StoreShape};
use purrdf_core::hash::{hash_table_retained_bound, reserve_table_with_memory, table::HashTable};
use purrdf_hash::fixed::hash_one;
use purrdf_lex::allocation::{Admission, Memory, StorageError};

pub(super) type Entry<'r, I, const N: usize> = (HeadKey<'r, I, N>, Candidate<I, N>);

#[derive(Debug)]
pub(super) enum Set<'r, I: TermIdentity, const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    Resident(BTreeMap<HeadKey<'r, I, N>, Candidate<I, N>>),
    Frozen(Frozen<'r, I, N>),
}

#[derive(Debug)]
pub(super) struct Frozen<'r, I: TermIdentity, const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    rows: Vec<Entry<'r, I, N>>,
    // Only slot ordinals are indexed. Each candidate and key has one owner.
    index: HashTable<usize>,
}

enum Place {
    Resident,
    Frozen {
        slot: Option<usize>,
        hash: Option<u64>,
    },
}

impl<'r, I: TermIdentity, const N: usize> Set<'r, I, N>
where
    Arity<N>: StoreShape<N>,
{
    pub(super) fn new(original: bool) -> Self {
        if original {
            Self::Frozen(Frozen {
                rows: Vec::new(),
                index: HashTable::new(),
            })
        } else {
            Self::Resident(BTreeMap::new())
        }
    }

    pub(super) const fn is_original(&self) -> bool {
        matches!(self, Self::Frozen(_))
    }

    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::Resident(entries) => entries.is_empty(),
            Self::Frozen(entries) => entries.rows.is_empty(),
        }
    }

    #[cfg(test)]
    pub(super) fn frozen_rows(&self) -> &[Entry<'r, I, N>] {
        match self {
            Self::Frozen(entries) => &entries.rows,
            Self::Resident(_) => unreachable!("the fixture uses original winner storage"),
        }
    }

    #[cfg(test)]
    pub(super) fn frozen_layout(&self) -> (usize, usize) {
        let Self::Frozen(entries) = self else {
            unreachable!("original winner storage")
        };
        let payload = entries.rows.capacity() * size_of::<Entry<'r, I, N>>()
            + entries
                .rows
                .iter()
                .map(|(_, proof)| proof.sources.capacity() * size_of::<super::SourceRow<I, N>>())
                .sum::<usize>();
        let index = hash_table_retained_bound(&entries.index).expect("the admitted index");
        (payload, index)
    }

    pub(super) fn as_resident(&self) -> Option<&BTreeMap<HeadKey<'r, I, N>, Candidate<I, N>>> {
        match self {
            Self::Resident(entries) => Some(entries),
            Self::Frozen(_) => None,
        }
    }

    pub(super) fn into_resident(self) -> BTreeMap<HeadKey<'r, I, N>, Candidate<I, N>> {
        match self {
            Self::Resident(entries) => entries,
            Self::Frozen(_) => unreachable!("original winners transfer with their grant"),
        }
    }

    pub(super) fn into_frozen<A: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, A>,
    ) -> Result<Vec<Entry<'r, I, N>>, StorageError> {
        match self {
            Self::Frozen(entries) => entries.into_rows(memory),
            Self::Resident(_) => unreachable!("a frozen round has original winners"),
        }
    }

    fn place<D: TermDictionary<Id = I>>(
        &self,
        key: &HeadKey<'r, I, N>,
        candidate: CandidateView<'_, I, N>,
        rel: &RelationStore<D, N>,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<Option<Place>, EvalError<D::Error>> {
        let (place, existing) = match self {
            Self::Resident(entries) => (Place::Resident, entries.get(key)),
            Self::Frozen(entries) => {
                let (slot, hash) = entries.find(key);
                (
                    Place::Frozen { slot, hash },
                    slot.map(|i| &entries.rows[i].1),
                )
            }
        };
        let replace = match existing {
            Some(existing) => candidate
                .preferred_over(existing.view(), rel, storage)
                .map_err(EvalError::from_dictionary)?,
            None => true,
        };
        Ok(replace.then_some(place))
    }

    fn write(
        &mut self,
        place: Place,
        key: HeadKey<'r, I, N>,
        candidate: Candidate<I, N>,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<(), StorageError> {
        match (self, place, storage) {
            (Self::Resident(entries), Place::Resident, JoinMemory::Resident) => {
                entries.insert(key, candidate);
                Ok(())
            }
            (Self::Frozen(entries), Place::Frozen { slot, hash }, JoinMemory::Original(memory)) => {
                entries.write(slot, hash, key, candidate, memory)
            }
            _ => unreachable!("candidate buffers keep their original allocation policy"),
        }
    }

    pub(super) fn offer<D: TermDictionary<Id = I>>(
        &mut self,
        key: HeadKey<'r, I, N>,
        candidate: CandidateView<'_, I, N>,
        rel: &RelationStore<D, N>,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<(), EvalError<D::Error>> {
        rel.interner().check_read().map_err(EvalError::Source)?;
        let place = self.place(&key, candidate, rel, storage)?;
        rel.interner().check_read().map_err(EvalError::Source)?;
        if let Some(place) = place {
            let winner = candidate.own(storage)?;
            self.write(place, key, winner, storage)?;
        }
        Ok(())
    }

    fn move_entry<D: TermDictionary<Id = I>>(
        &mut self,
        (key, candidate): Entry<'r, I, N>,
        rel: &RelationStore<D, N>,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<(), EvalError<D::Error>> {
        rel.interner().check_read().map_err(EvalError::Source)?;
        let place = self.place(&key, candidate.view(), rel, storage)?;
        rel.interner().check_read().map_err(EvalError::Source)?;
        if let Some(place) = place {
            self.write(place, key, candidate, storage)?;
        } else {
            storage.release(candidate.sources)?;
        }
        Ok(())
    }

    pub(super) fn merge_from<D: TermDictionary<Id = I>>(
        &mut self,
        other: Self,
        rel: &RelationStore<D, N>,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<(), EvalError<D::Error>> {
        match other {
            Self::Resident(entries) => {
                for entry in entries {
                    self.move_entry(entry, rel, storage)?;
                }
            }
            Self::Frozen(entries) => {
                if self.is_empty() {
                    debug_assert!(self.is_original());
                    *self = Self::Frozen(entries);
                    return Ok(());
                }
                let JoinMemory::Original(memory) = storage else {
                    unreachable!("an original round has its own account");
                };
                let rows = entries.into_rows(memory)?;
                let bytes = rows.capacity() * size_of::<Entry<'r, I, N>>();
                for entry in rows {
                    self.move_entry(entry, rel, storage)?;
                }
                storage.release_bytes(bytes)?;
            }
        }
        Ok(())
    }
}

impl<'r, I: TermIdentity, const N: usize> Frozen<'r, I, N>
where
    Arity<N>: StoreShape<N>,
{
    // Tiny rule outputs need no hash allocation or hash computation.
    const LINEAR: usize = 4;

    fn find(&self, key: &HeadKey<'r, I, N>) -> (Option<usize>, Option<u64>) {
        if self.index.is_empty() {
            (
                self.rows.iter().position(|(existing, _)| existing == key),
                None,
            )
        } else {
            let hash = hash_one(key);
            (
                self.index
                    .find(hash, |&slot| self.rows[slot].0 == *key)
                    .copied(),
                Some(hash),
            )
        }
    }

    fn write<A: Admission + ?Sized>(
        &mut self,
        slot: Option<usize>,
        hash: Option<u64>,
        key: HeadKey<'r, I, N>,
        candidate: Candidate<I, N>,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        if let Some(slot) = slot {
            let previous = core::mem::replace(&mut self.rows[slot].1, candidate);
            return memory.release_vec(previous.sources);
        }
        let slot = self.rows.len();
        memory.reserve_for_push(&mut self.rows)?;
        if slot >= Self::LINEAR {
            let needed = slot.checked_add(1).ok_or(StorageError::SizeOverflow)?;
            let hash_at = |&slot: &usize| hash_one(&self.rows[slot].0);
            reserve_table_with_memory(&mut self.index, needed, hash_at, memory)?;
            if self.index.is_empty() {
                for slot in 0..self.rows.len() {
                    self.index.insert_unique(hash_at(&slot), slot, hash_at);
                }
            }
            let hash = hash.unwrap_or_else(|| hash_one(&key));
            self.rows.push((key, candidate));
            self.index
                .insert_unique(hash, slot, |&at| hash_one(&self.rows[at].0));
        } else {
            self.rows.push((key, candidate));
        }
        Ok(())
    }

    fn into_rows<A: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, A>,
    ) -> Result<Vec<Entry<'r, I, N>>, StorageError> {
        let bytes = hash_table_retained_bound(&self.index).ok_or(StorageError::SizeOverflow)?;
        drop(self.index);
        memory.release_bytes(bytes)?;
        Ok(self.rows)
    }
}

#[cfg(test)]
impl<'r, I: TermIdentity, const N: usize> core::ops::Deref for Set<'r, I, N>
where
    Arity<N>: StoreShape<N>,
{
    type Target = BTreeMap<HeadKey<'r, I, N>, Candidate<I, N>>;
    fn deref(&self) -> &Self::Target {
        self.as_resident().expect("the test uses resident winners")
    }
}

#[cfg(test)]
impl<I: TermIdentity, const N: usize> PartialEq for Set<'_, I, N>
where
    Arity<N>: StoreShape<N>,
{
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}
