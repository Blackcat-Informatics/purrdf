// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Authored conjunctive head probes over original identity slots.

use std::borrow::Cow;

use purrdf_core::SmallVec;
use purrdf_lex::allocation::{Admission, Memory, StorageError};

use super::bound_head::{constant_surface, grounded_premises, premise_slots};
use super::pending::Grounded;
use super::{AtomScan, Firing, JoinAtom, JoinFrame, existential_slot};
use crate::clause::DlClause;
use crate::id::TermId;
use crate::plan::{SlotIndex, plan_work};
use crate::seminaive::{ChaseJoinSolutions, INLINE_BINDING_SLOTS};
use crate::store::{Arity, RelationStore, StoreShape, TermInterner};

enum Position<'p> {
    Slot { index: usize, first: usize },
    Constant(Cow<'p, str>),
}

pub(super) struct HeadAtom<'p, const N: usize>([Position<'p>; N]);

/// The current authored atom observes only one frozen store. Retain its
/// resolved constants while visiting its input rows or suspending the scan.
#[derive(Debug, Default)]
pub(super) enum HeadConstants<const N: usize> {
    #[default]
    Unresolved,
    Missing,
    Known([Option<TermId>; N]),
}

type Slots = SmallVec<[Option<TermId>; INLINE_BINDING_SLOTS]>;

#[derive(Debug)]
pub(super) struct HeadRow(Slots);

impl HeadRow {
    fn from_slots<A: Admission + ?Sized>(
        width: usize,
        slots: impl ExactSizeIterator<Item = Option<TermId>>,
        memory: &mut Memory<'_, A>,
    ) -> Result<Self, StorageError> {
        let mut slots = slots.chain(core::iter::repeat(None)).take(width);
        if width <= INLINE_BINDING_SLOTS {
            return Ok(Self(slots.collect()));
        }
        let mut wide = Vec::new();
        memory.reserve(&mut wide, width)?;
        wide.extend(&mut slots);
        Ok(Self(SmallVec::from_vec(wide)))
    }

    fn layout_bytes(&self) -> usize {
        if self.0.spilled() {
            self.0.capacity() * size_of::<Option<TermId>>()
        } else {
            0
        }
    }
}

pub(super) struct GeneralHead<'p, const N: usize> {
    frontier: Vec<usize>,
    width: usize,
    pub(super) atoms: Vec<HeadAtom<'p, N>>,
    premises: Vec<[Option<usize>; N]>,
}

impl<'p, const N: usize> GeneralHead<'p, N>
where
    Arity<N>: StoreShape<N>,
{
    pub(super) fn compile<A: Admission + ?Sized>(
        clause: &'p DlClause<N>,
        firing: &Firing,
        slots: &SlotIndex<'_>,
        record: bool,
        memory: &mut Memory<'_, A>,
    ) -> Result<Self, StorageError> {
        let frontier = memory.try_map(&firing.frontier, |name, memory| slots.slot(name, memory))?;
        let width = frontier
            .len()
            .checked_add(clause.existentials().len())
            .ok_or(StorageError::SizeOverflow)?;
        let atoms = memory.try_map(firing.disjunct(clause).atoms(), |atom, memory| {
            let mut position = 0;
            let terms = crate::dictionary::try_map_row(atom.terms(), |term| {
                let here = position;
                position += 1;
                Ok::<_, StorageError>(if let Some(name) = term.variable() {
                    plan_work(memory, name.len().saturating_add(1))?;
                    let index = if let Ok(index) =
                        firing.frontier.binary_search_by(|s| s.as_str().cmp(name))
                    {
                        index
                    } else {
                        frontier.len()
                            + existential_slot(
                                clause.existentials(),
                                &firing.existential_order,
                                name,
                            )
                            .expect("every authored head slot was validated")
                    };
                    let first = atom.terms()[..here]
                        .iter()
                        .position(|prior| prior.variable() == Some(name))
                        .unwrap_or(here);
                    Position::Slot { index, first }
                } else {
                    Position::Constant(constant_surface(term, memory)?)
                })
            })?;
            Ok::<_, StorageError>(HeadAtom(terms))
        })?;
        Ok(Self {
            frontier,
            width,
            atoms,
            premises: premise_slots(clause, slots, record, memory)?,
        })
    }

    pub(super) fn seed<A: Admission + ?Sized>(
        &self,
        body: &ChaseJoinSolutions<N>,
        memory: &mut Memory<'_, A>,
    ) -> Result<JoinFrame<N, HeadRow, HeadConstants<N>>, StorageError> {
        Ok(JoinFrame::from_seed(HeadRow::from_slots(
            self.width,
            self.frontier.iter().map(|&slot| Some(body.front_id(slot))),
            memory,
        )?))
    }

    pub(super) fn body_slot(&self, frontier: usize) -> usize {
        self.frontier[frontier]
    }

    pub(super) fn grounds<'a>(
        &'a self,
        clause: &'a DlClause<N>,
        body: &'a ChaseJoinSolutions<N>,
        store: &'a RelationStore<TermInterner, N>,
    ) -> impl ExactSizeIterator<Item = Grounded<'a, N>> {
        grounded_premises(clause, body, store, &self.premises)
    }
}

impl<const N: usize> JoinAtom<N> for HeadAtom<'_, N>
where
    Arity<N>: StoreShape<N>,
{
    type Row = HeadRow;
    type Constants = HeadConstants<N>;

    fn scan(
        &self,
        store: &RelationStore<TermInterner, N>,
        input: &HeadRow,
        constants: &mut HeadConstants<N>,
    ) -> Result<Option<AtomScan<N>>, StorageError> {
        if matches!(constants, HeadConstants::Unresolved) {
            let mut ids = [None; N];
            for (cell, id) in self.0.iter().zip(&mut ids) {
                if let Position::Constant(surface) = cell {
                    let Some(term) = store.term_id(surface) else {
                        *constants = HeadConstants::Missing;
                        return Ok(None);
                    };
                    *id = Some(term);
                }
            }
            *constants = HeadConstants::Known(ids);
        }
        let HeadConstants::Known(mut ids) = *constants else {
            return Ok(None);
        };
        for (cell, id) in self.0.iter().zip(&mut ids) {
            if let Position::Slot { index, .. } = cell {
                *id = input.0[*index];
            }
        }
        Ok(Some(AtomScan::from_ids(store, ids)))
    }

    fn accept<A: Admission + ?Sized>(
        &self,
        _store: &RelationStore<TermInterner, N>,
        input: &HeadRow,
        row: [TermId; N],
        output: Option<&mut Vec<HeadRow>>,
        memory: &mut Memory<'_, A>,
    ) -> Result<bool, StorageError> {
        for (position, cell) in self.0.iter().enumerate() {
            if let Position::Slot { index, first } = *cell
                && (row[first] != row[position]
                    || input.0[index].is_some_and(|bound| bound != row[position]))
            {
                return Ok(false);
            }
        }
        if let Some(output) = output {
            memory.reserve_for_push(output)?;
            let mut merged = if input.0.spilled() {
                HeadRow::from_slots(input.0.len(), input.0.iter().copied(), memory)?
            } else {
                HeadRow(input.0.clone())
            };
            for (cell, id) in self.0.iter().zip(row) {
                if let Position::Slot { index, .. } = *cell {
                    merged.0[index] = Some(id);
                }
            }
            output.push(merged);
        }
        Ok(true)
    }

    fn retire<A: Admission + ?Sized>(
        rows: Vec<HeadRow>,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        // Each row in one probe owns the same exact slot width, including
        // spills. Destroy the actual layouts before returning their charge.
        let spills = rows
            .first()
            .map_or(0, |row| row.layout_bytes() * rows.len());
        memory.release_vec(rows)?;
        memory.release_bytes(spills)
    }

    fn retire_seed<A: Admission + ?Sized>(
        row: HeadRow,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        let bytes = row.layout_bytes();
        drop(row);
        memory.release_bytes(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chase::{ScanControl, StepMeter};
    use purrdf_lex::allocation::Ceiling;

    #[test]
    fn general_head_resumes_in_order_and_refuses_original_buffer_growth() {
        let mut store = RelationStore::new();
        let a = "<https://example.org/a>";
        let p = "<https://example.org/p>";
        let q = "<https://example.org/q>";
        for i in 0..8 {
            let node = format!("<https://example.org/node{i}>");
            store.insert(a, p, &node, "").unwrap();
            if i == 7 {
                store.insert(&node, q, &node, "").unwrap();
            }
        }
        let slot = |index, first| Position::Slot { index, first };
        let constant = |value| Position::Constant(Cow::Borrowed(value));
        let atoms = [
            HeadAtom([slot(0, 0), constant(p), slot(1, 2), constant("")]),
            HeadAtom([slot(1, 0), constant(q), slot(1, 0), constant("")]),
        ];
        let control = ScanControl {
            stop: None,
            first: true,
            source_owns_indexes: false,
        };
        for (admit_growth, width) in [(false, 2), (true, 2), (true, INLINE_BINDING_SLOTS + 1)] {
            let mut account = Ceiling(usize::MAX);
            let mut memory = Memory::new(&mut account);
            let outcome = memory.scope(|memory| {
                let mut join = JoinFrame::from_seed(HeadRow::from_slots(
                    width,
                    core::iter::once(store.term_id(a)),
                    memory,
                )?);
                let mut meter = StepMeter::new(0);
                assert!(!join.advance(&atoms, &store, &mut meter, control, memory)?);
                assert_eq!(meter.consumed, 1);
                let held = memory.admitted_bytes();
                assert!(held > 0);
                if !admit_growth {
                    memory.admission_mut().0 = held;
                }
                meter.limit = 8;
                assert!(!join.advance(&atoms, &store, &mut meter, control, memory)?);
                assert_eq!(meter.consumed, 9, "all prefix rows and only one final hit");
                meter.limit = 9;
                assert!(join.advance(&atoms, &store, &mut meter, control, memory)?);
                assert!(join.satisfied());
                assert_eq!(meter.consumed, 9, "the final hit is not replayed");
                join.release::<HeadAtom<'_, 4>, _>(memory)
            });
            assert_eq!(
                outcome,
                if admit_growth {
                    Ok(())
                } else {
                    Err(StorageError::AdmissionFailed)
                }
            );
            assert_eq!(memory.admitted_bytes(), 0);
        }
    }

    #[test]
    fn owned_general_head_admits_a_sealed_object_probe_before_witness_selection() {
        use crate::store::Bound;

        let mut store = RelationStore::new();
        let predicate = "<https://example.org/p>";
        let target = "<https://example.org/target>";
        for index in 0..66 {
            let object = if index == 31 {
                target
            } else {
                "<https://example.org/other>"
            };
            store
                .insert(
                    &format!("<https://example.org/node/{index}>"),
                    predicate,
                    object,
                    "",
                )
                .unwrap();
        }
        let partition = store
            .partition(
                store.term_id(predicate).unwrap(),
                store.term_id("").unwrap(),
            )
            .unwrap();
        let bound = Bound::Object(store.term_id(target).unwrap());
        let constant = |value| Position::Constant(Cow::Borrowed(value));
        let atoms = [HeadAtom([
            Position::Slot { index: 0, first: 0 },
            constant(predicate),
            constant(target),
            constant(""),
        ])];
        let control = ScanControl {
            stop: None,
            first: true,
            source_owns_indexes: true,
        };
        let mut account = Ceiling(0);
        let mut memory = Memory::new(&mut account);
        let mut meter = StepMeter::new(1);
        let mut join =
            JoinFrame::from_seed(HeadRow::from_slots(1, [None].into_iter(), &mut memory).unwrap());
        assert_eq!(
            join.advance(&atoms, &store, &mut meter, control, &mut memory),
            Err(StorageError::AdmissionFailed)
        );
        assert_eq!(partition.indexed_count(bound), None);
        assert_eq!(meter.consumed, 0);

        memory.admission_mut().0 = usize::MAX;
        let mut join =
            JoinFrame::from_seed(HeadRow::from_slots(1, [None].into_iter(), &mut memory).unwrap());
        assert!(
            join.advance(&atoms, &store, &mut meter, control, &mut memory)
                .unwrap()
        );
        assert!(join.satisfied());
        assert_eq!(meter.consumed, 1);
        assert_eq!(partition.indexed_count(bound), Some(1));
        join.release::<HeadAtom<'_, 4>, _>(&mut memory).unwrap();
        let retained = memory.admitted_bytes();
        assert!(retained > 0);
        drop(store);
        memory.release_bytes(retained).unwrap();
    }
}
