// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Prepare a frozen delta with the store's original row and seal machinery.

use super::{
    Arity, DeltaRun, DictionaryError, Relation, RelationStore, StoreShape, TermDictionary,
};
use crate::allocation::{allow_unit, flush_retired_bytes, reserve_array_growth, reserve_index_in};
use crate::dictionary::TermIdentity;
use purrdf_lex::allocation::{Admission, Memory, StorageError};
use purrdf_lex::walk::HeapSortFrame;

#[derive(Debug)]
enum Phase {
    Rows,
    Order(HeapSortFrame),
    Predicates(usize),
    Ready,
}

/// A private arrangement cannot be read until all its original indexes are ready.
#[derive(Debug)]
pub(crate) struct DeltaPreparation<I: TermIdentity> {
    run: DeltaRun<I>,
    next: u64,
    end: u64,
    phase: Phase,
    paid: bool,
    supplemental: bool,
    relation_bytes: usize,
    predicate_bytes: usize,
    retired: usize,
}

impl<I: TermIdentity> DeltaPreparation<I> {
    pub(crate) fn new(range: core::ops::Range<u64>, supplemental: bool) -> Self {
        Self {
            run: DeltaRun {
                relations: purrdf_core::FastMap::default(),
                order: Vec::new(),
                by_predicate: purrdf_core::FastMap::default(),
            },
            next: range.start,
            end: range.end,
            phase: Phase::Rows,
            paid: false,
            supplemental,
            relation_bytes: 0,
            predicate_bytes: 0,
            retired: 0,
        }
    }

    pub(crate) fn resume<D: TermDictionary<Id = I>, A: Admission + ?Sized, const N: usize>(
        &mut self,
        store: &RelationStore<D, N>,
        memory: &mut Memory<'_, A>,
        mut allow: impl FnMut(usize) -> bool,
    ) -> Result<bool, DictionaryError<D::Error>>
    where
        Arity<N>: StoreShape<N>,
    {
        store
            .interner
            .check_read()
            .map_err(DictionaryError::Source)?;
        flush_retired_bytes(&mut self.retired, memory)?;
        if matches!(self.phase, Phase::Rows) {
            for (row, partition, subject, object) in store
                .row_log
                .from(self.next)
                .take_while(|row| row.0.index() < self.end)
            {
                let new_partition = !self.run.relations.contains_key(&partition);
                let rehash =
                    if new_partition && self.run.relations.len() == self.run.relations.capacity() {
                        self.run.relations.len()
                    } else {
                        0
                    };
                let reorder = if new_partition && self.run.order.len() == self.run.order.capacity()
                {
                    self.run.order.len()
                } else {
                    0
                };
                if !allow_unit(
                    &mut self.paid,
                    1usize.saturating_add(rehash).saturating_add(reorder),
                    &mut allow,
                ) {
                    return Ok(false);
                }
                if new_partition {
                    reserve_index_in(
                        &mut self.run.relations,
                        &mut self.relation_bytes,
                        1,
                        memory,
                        &mut self.retired,
                    )?;
                    let required = self.run.order.len() + 1;
                    reserve_array_growth(&mut self.run.order, required, memory, &mut self.retired)?;
                    let relation = if self.supplemental {
                        // Object indexes must also be admitted here, not lazily by a read.
                        Relation {
                            maintain_objects: true,
                            ..Relation::supplemental()
                        }
                    } else {
                        Relation::default()
                    };
                    self.run.relations.insert(partition, relation);
                    self.run.order.push(store.order.slot(partition));
                }
                let relation = self
                    .run
                    .relations
                    .get_mut(&partition)
                    .expect("prepared delta partition");
                relation.reserve_row_in(memory, &mut self.retired)?;
                if !relation.prepare_row_work(&mut allow)? {
                    return Ok(false);
                }
                relation.insert_reserved(subject, object, row);
                self.next = row.index() + 1;
                self.paid = false;
                self.retired = self
                    .retired
                    .checked_add(core::mem::take(&mut relation.retired_bytes))
                    .expect("released delta layouts fit the original grant");
                flush_retired_bytes(&mut self.retired, memory)?;
            }
            self.phase = Phase::Order(HeapSortFrame::new(self.run.order.len()));
        }
        if let Phase::Order(frame) = &mut self.phase {
            // Use physical partition ordinals only. No term is resolved during sorting.
            let ordinal = |slot: usize| store.keys[slot].expect("original delta partition").0;
            if !frame.resume(
                &mut self.run.order,
                |&a, &b| Ok::<_, StorageError>(ordinal(a).cmp(&ordinal(b))),
                || allow(1),
            )? {
                return Ok(false);
            }
            self.phase = Phase::Predicates(0);
        }
        if let Phase::Predicates(next) = &mut self.phase {
            while let Some(&slot) = self.run.order.get(*next) {
                let predicate = Arity::<N>::key_term(store.keys[slot].expect("delta key").1, 0);
                let capacity = self.run.by_predicate.capacity();
                let len = self.run.by_predicate.len();
                let existing = self.run.by_predicate.get(&predicate);
                let moves = existing.map_or(if len == capacity { len } else { 0 }, |slots| {
                    if slots.len() == slots.capacity() {
                        slots.len()
                    } else {
                        0
                    }
                });
                if !allow_unit(&mut self.paid, 1usize.saturating_add(moves), &mut allow) {
                    return Ok(false);
                }
                if existing.is_none() {
                    reserve_index_in(
                        &mut self.run.by_predicate,
                        &mut self.predicate_bytes,
                        1,
                        memory,
                        &mut self.retired,
                    )?;
                }
                let slots = self.run.by_predicate.entry(predicate).or_default();
                let required = slots.len() + 1;
                reserve_array_growth(slots, required, memory, &mut self.retired)?;
                slots.push(slot);
                *next += 1;
                self.paid = false;
            }
            store
                .interner
                .check_read()
                .map_err(DictionaryError::Source)?;
            self.phase = Phase::Ready;
        }
        Ok(true)
    }

    pub(crate) fn finish(self) -> DeltaRun<I> {
        assert!(matches!(self.phase, Phase::Ready));
        self.run
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cursor::LendingIterator;
    use crate::store::{Bound, TAIL_SEAL_THRESHOLD};
    use purrdf_lex::allocation::Resident;

    #[test]
    fn bounded_delta_resumes_original_seals_and_partition_indexes() {
        let mut source = RelationStore::new();
        source.insert("<old>", "<p>", "<o>", "").unwrap();
        let count = TAIL_SEAL_THRESHOLD + 3;
        for index in 0..count {
            source
                .insert(&format!("<s/{index}>"), "<p>", "<o>", "")
                .unwrap();
        }
        source.insert("<other>", "<p>", "<o>", "<g>").unwrap();
        source.insert("<other>", "<q>", "<o>", "").unwrap();
        let range = 1..source.row_slots();
        let build = |page: usize| {
            let mut preparation = DeltaPreparation::new(range.clone(), true);
            let mut resident = Resident;
            let mut memory = Memory::new(&mut resident);
            let mut spent = 0;
            let mut pages = 0;
            let mut limit = page;
            loop {
                let mut required = 0;
                let done = preparation
                    .resume(&source, &mut memory, |cost| {
                        if cost > limit - spent {
                            required = spent + cost;
                            return false;
                        }
                        spent += cost;
                        true
                    })
                    .unwrap();
                if done {
                    break;
                }
                pages += 1;
                limit = limit.saturating_add(page).max(required);
            }
            (preparation.finish(), spent, pages, memory.admitted_bytes())
        };
        let (_, expected_steps, _, expected_bytes) = build(usize::MAX);
        let (delta, steps, pages, bytes) = build(17);
        assert!(pages > count / 17);
        assert_eq!((steps, bytes), (expected_steps, expected_bytes));

        let predicate = source.term_id("<p>").unwrap();
        let object = source.term_id("<o>").unwrap();
        let mut actual = Vec::new();
        for partition in
            source.select_partitions([None, Some(predicate), Some(object), None], Some(&delta))
        {
            let mut cursor = partition.select(Bound::Object(object));
            while let Some((_, _, id)) = cursor.next() {
                actual.push(id.index());
            }
        }
        actual.sort_unstable();
        assert!(actual.into_iter().eq(1..=count as u64 + 1));
    }
}
