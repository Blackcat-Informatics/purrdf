// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Resumable construction of an object's secondary order over pinned rows.

use core::convert::Infallible;
use purrdf_lex::allocation::{Admission, Memory, StorageError};
use purrdf_lex::walk::HeapSortFrame;

use super::{
    Arity, Batch, ObjectIndex, Relation, RelationStore, StoreShape, TermDictionary, TermIdentity,
    Weight, index,
};
use crate::allocation::{allow_unit, flush_retired_bytes, reserve_array_in};

#[derive(Debug, Default)]
enum Phase {
    #[default]
    Start,
    Fill {
        copy: bool,
        ordered: bool,
    },
    Sort(HeapSortFrame),
    Ready,
}

/// Which original lifetime covers a published order. A resident order does
/// not use this computation's grant. Proof orders must be retired before
/// the source leaves analysis; only model orders may travel into an outcome.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ObjectGrant {
    #[default]
    Resident,
    Model,
    Proof,
}

impl<D: TermDictionary, const N: usize> RelationStore<D, N>
where
    Arity<N>: StoreShape<N>,
{
    pub(crate) fn retire_proof_object_orders<A: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        let mut retired = 0usize;
        for relation in &mut self.relations {
            for batch in &mut relation.batches {
                if batch
                    .object_index
                    .get()
                    .is_some_and(|order| order.grant == ObjectGrant::Proof)
                {
                    let order = batch
                        .object_index
                        .take()
                        .expect("the proof owns this order");
                    retired = retired
                        .checked_add(size_of::<usize>() * order.perm.capacity())
                        .ok_or(StorageError::SizeOverflow)?;
                    drop(order);
                }
            }
        }
        memory.release_bytes(retired)
    }
}

/// Prepare only the cold batches of an originally admitted object-bound reader.
/// While paused, the only unpublished payload is one batch's permutation.
#[derive(Debug)]
pub(crate) struct ObjectReadPreparation {
    grant: ObjectGrant,
    batch: usize,
    entered: bool,
    order: ObjectOrderPreparation,
    retired: usize,
}

impl Default for ObjectReadPreparation {
    fn default() -> Self {
        Self::new(ObjectGrant::Model)
    }
}

impl ObjectReadPreparation {
    pub(crate) fn new(grant: ObjectGrant) -> Self {
        debug_assert_ne!(grant, ObjectGrant::Resident);
        Self {
            grant,
            batch: 0,
            entered: false,
            order: ObjectOrderPreparation::default(),
            retired: 0,
        }
    }

    /// Use the resident sort's uninterrupted kernel when no progress authority
    /// needs a retained frame. The output still belongs to the original grant.
    pub(crate) fn complete_uninterrupted<I: TermIdentity, A: Admission + ?Sized>(
        relation: &Relation<I>,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        for batch in relation.batches() {
            if batch.cold_object_len() != 0 {
                let index = batch.object_index_in(ObjectGrant::Model, memory)?;
                if let Err(superseded) = batch.object_index.set(index) {
                    memory.release_vec(superseded.perm)?;
                }
            }
        }
        Ok(())
    }

    /// Charge physical construction to the original account, not the logical join meter.
    pub(crate) fn resume_for_read<I: TermIdentity, A: Admission + ?Sized>(
        &mut self,
        relation: &Relation<I>,
        memory: &mut Memory<'_, A>,
        mut allow: impl FnMut(usize) -> bool,
    ) -> Result<bool, StorageError> {
        let mut refusal = None;
        let ready = self.resume(relation, memory, |memory, cost| {
            if !allow(cost) {
                return false;
            }
            if cost != 0
                && memory.admission().progress_enabled()
                && let Err(error) = memory.admission_mut().checkpoint(cost as u64)
            {
                refusal = Some(error);
                return false;
            }
            true
        })?;
        refusal.map_or(Ok(ready), Err)
    }

    pub(crate) fn resume<I: TermIdentity, A: Admission + ?Sized>(
        &mut self,
        relation: &Relation<I>,
        memory: &mut Memory<'_, A>,
        mut allow: impl FnMut(&mut Memory<'_, A>, usize) -> bool,
    ) -> Result<bool, StorageError> {
        flush_retired_bytes(&mut self.retired, memory)?;
        while let Some(batch) = relation.batches().get(self.batch) {
            if !self.entered && batch.cold_object_len() == 0 {
                self.batch += 1;
                continue;
            }
            if !allow_unit(&mut self.entered, 1, &mut |cost| allow(memory, cost))
                || !self
                    .order
                    .resume(batch, memory, &mut self.retired, &mut allow)?
                || !allow(memory, 1)
            {
                return Ok(false);
            }
            let next = ObjectIndex {
                perm: self.order.finish(),
                grant: self.grant,
            };
            if let Err(superseded) = batch.object_index.set(next) {
                let bytes = superseded.perm.capacity() * size_of::<usize>();
                drop(superseded);
                self.retired = bytes;
            }
            self.entered = false;
            self.batch += 1;
            flush_retired_bytes(&mut self.retired, memory)?;
        }
        Ok(true)
    }
}

/// Physical positions remain meaningful only for the original unchanged batch.
/// The builder does not own or publish an index in its source.
#[derive(Debug, Default)]
pub(crate) struct ObjectOrderPreparation {
    positions: Vec<usize>,
    phase: Phase,
}

impl ObjectOrderPreparation {
    pub(super) fn resume<W: Weight, I: TermIdentity, A: Admission + ?Sized>(
        &mut self,
        batch: &Batch<W, I>,
        memory: &mut Memory<'_, A>,
        retired: &mut usize,
        allow: &mut impl FnMut(&mut Memory<'_, A>, usize) -> bool,
    ) -> Result<bool, StorageError> {
        let objects = batch.data.column(1);
        loop {
            match &mut self.phase {
                Phase::Start => {
                    if !allow(memory, 0) {
                        return Ok(false);
                    }
                    reserve_array_in(&mut self.positions, memory, retired, |positions, memory| {
                        memory.reserve(positions, objects.len())
                    })?;
                    self.phase = Phase::Fill {
                        copy: batch.cached_object_order().is_some(),
                        ordered: true,
                    };
                }
                Phase::Fill { copy, ordered } => {
                    let existing = copy.then(|| {
                        batch
                            .cached_object_order()
                            .expect("the pinned batch keeps its order")
                    });
                    while self.positions.len() < objects.len() {
                        if !allow(memory, 1) {
                            return Ok(false);
                        }
                        let at = self.positions.len();
                        if let Some(existing) = existing {
                            self.positions.push(existing[at]);
                        } else {
                            *ordered &= at == 0 || objects[at - 1] <= objects[at];
                            self.positions.push(at);
                        }
                    }
                    self.phase = if *ordered {
                        Phase::Ready
                    } else {
                        Phase::Sort(HeapSortFrame::new(objects.len()))
                    };
                }
                Phase::Sort(sort) => {
                    let complete = sort
                        .resume(
                            &mut self.positions,
                            |&left, &right| {
                                // Primary positions already order ties by subject.
                                Ok::<_, Infallible>(index::compare_row_positions(
                                    left,
                                    right,
                                    &[objects],
                                    &[0],
                                ))
                            },
                            || allow(memory, 1),
                        )
                        .unwrap_or_else(|never| match never {});
                    if !complete {
                        return Ok(false);
                    }
                    self.phase = Phase::Ready;
                }
                Phase::Ready => return Ok(true),
            }
        }
    }

    /// Take the completed buffer after the caller has confirmed publication authority.
    pub(super) fn finish(&mut self) -> Vec<usize> {
        assert!(matches!(self.phase, Phase::Ready));
        self.phase = Phase::Start;
        core::mem::take(&mut self.positions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cursor::LendingIterator;
    use crate::store::{Bound, PartitionRef, RelationStore};
    use purrdf_lex::allocation::Ceiling;

    fn seed() -> RelationStore {
        let mut input = RelationStore::new();
        for subject in 0..139 {
            let object = match subject % 3 {
                0 => "<https://example.org/picked>",
                1 => "<https://example.org/other>",
                _ => "<https://example.org/third>",
            };
            input
                .insert(
                    &format!("<https://example.org/subject/{subject}>"),
                    "<https://example.org/edge>",
                    object,
                    "",
                )
                .unwrap();
        }
        input
    }

    fn partition(input: &RelationStore) -> PartitionRef<'_> {
        input
            .partition(
                input.term_id("<https://example.org/edge>").unwrap(),
                input.term_id("").unwrap(),
            )
            .unwrap()
    }

    #[test]
    fn cold_object_sort_keeps_the_original_layout_and_exact_work_across_credit_cuts() {
        let input = seed();
        let target = Bound::Object(input.term_id("<https://example.org/picked>").unwrap());
        let rejected = partition(&input);
        assert_eq!(rejected.indexed_count(target), None);

        let mut ceiling = Ceiling(0);
        let mut memory = Memory::new(&mut ceiling);
        let mut refused = ObjectReadPreparation::default();
        assert_eq!(
            refused.resume(rejected.arrangement(), &mut memory, |_, _| true),
            Err(StorageError::AdmissionFailed),
        );
        assert_eq!(rejected.indexed_count(target), None);
        assert_eq!(memory.admitted_bytes(), 0);

        let build = |page| {
            let owned = input.clone();
            let part = partition(&owned);
            let relation = part.arrangement();
            let mut ceiling = Ceiling(usize::MAX);
            let mut memory = Memory::new(&mut ceiling);
            let mut frame = ObjectReadPreparation::default();
            let mut charged = 0;
            let mut paused = false;
            loop {
                let mut remaining = page;
                let complete = frame
                    .resume(relation, &mut memory, |_, cost| {
                        if cost > remaining {
                            return false;
                        }
                        remaining -= cost;
                        charged += cost;
                        true
                    })
                    .unwrap();
                if complete {
                    break;
                }
                paused = true;
            }
            let retained = relation
                .batches()
                .iter()
                .map(|batch| {
                    let index = batch.object_index.get().unwrap();
                    assert_eq!(index.grant, ObjectGrant::Model);
                    index.perm.capacity() * size_of::<usize>()
                })
                .sum::<usize>();
            assert_eq!(memory.admitted_bytes(), retained);
            let mut cursor = part.select(target);
            let mut rows = Vec::new();
            while let Some(row) = cursor.next() {
                rows.push(row);
            }
            drop(owned);
            memory.release_bytes(retained).unwrap();
            assert_eq!(memory.admitted_bytes(), 0);
            (charged, retained, rows, paused)
        };
        let (work, bytes, expected, _) = build(usize::MAX);
        let (chunked, retained, actual, paused) = build(1);
        assert!(paused);
        assert_eq!(chunked, work);
        assert_eq!(retained, bytes);
        assert_eq!(actual, expected);
        assert_eq!(actual.len(), 47);
    }
}
