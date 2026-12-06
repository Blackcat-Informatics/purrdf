// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact native membership for a positively bound single head.

use std::borrow::Cow;

use purrdf_lex::allocation::{Admission, Memory, StorageError};

use super::StepMeter;
use super::pending::Grounded;
use crate::clause::{ClauseSurface, ClauseTerm, DlClause};
use crate::dictionary::try_map_row;
use crate::id::TermId;
use crate::plan::{SlotIndex, plan_work};
use crate::seminaive::ChaseJoinSolutions;
use crate::stop::{StopSignal, is_stopped};
use crate::store::{Arity, RelationStore, StoreShape, TermInterner};

enum Position<'p> {
    Slot(usize),
    Constant(Cow<'p, str>),
}

/// A head whose tuple is determined by the completed native body row.
pub(super) struct BoundHead<'p, const N: usize> {
    positions: [Position<'p>; N],
    premise_slots: Vec<[Option<usize>; N]>,
}

impl<'p, const N: usize> BoundHead<'p, N>
where
    Arity<N>: StoreShape<N>,
{
    pub(super) fn compile<A: Admission + ?Sized>(
        clause: &'p DlClause<N>,
        slots: &SlotIndex<'_>,
        record: bool,
        memory: &mut Memory<'_, A>,
    ) -> Result<Option<Self>, StorageError> {
        let mut heads = clause.head_atoms();
        let Some(head) = heads.next() else {
            return Ok(None);
        };
        if heads.next().is_some() || !clause.existentials().is_empty() {
            return Ok(None);
        }
        let positions = try_map_row(head.terms(), |term| {
            let position = match term {
                ClauseTerm::Var(name) => Position::Slot(slots.slot(name, memory)?),
                constant => Position::Constant(constant_surface(constant, memory)?),
            };
            Ok::<_, StorageError>(position)
        })?;
        let premise_slots = premise_slots(clause, slots, record, memory)?;
        Ok(Some(Self {
            positions,
            premise_slots,
        }))
    }

    pub(super) fn grounded<'a>(
        &'a self,
        solutions: &ChaseJoinSolutions<N>,
        store: &'a RelationStore<TermInterner, N>,
    ) -> Grounded<'a, N> {
        self.positions.each_ref().map(|position| match position {
            Position::Slot(slot) => {
                ClauseSurface::surface(store.interner().resolve(solutions.front_id(*slot)))
            }
            Position::Constant(surface) => ClauseSurface::surface(surface),
        })
    }

    pub(super) fn grounded_premises<'a>(
        &'a self,
        clause: &'a DlClause<N>,
        solutions: &'a ChaseJoinSolutions<N>,
        store: &'a RelationStore<TermInterner, N>,
    ) -> impl ExactSizeIterator<Item = Grounded<'a, N>> {
        grounded_premises(clause, solutions, store, &self.premise_slots)
    }
}

pub(super) fn constant_surface<'p, A: Admission + ?Sized>(
    term: &'p ClauseTerm,
    memory: &mut Memory<'_, A>,
) -> Result<Cow<'p, str>, StorageError> {
    Ok(match term {
        ClauseTerm::Iri(iri) => {
            plan_work(memory, iri.len().saturating_add(1))?;
            Cow::Owned(
                term.surface_in(memory)?
                    .expect("an authored IRI has a surface"),
            )
        }
        ClauseTerm::Literal(surface) => Cow::Borrowed(surface),
        ClauseTerm::DefaultGraph => Cow::Borrowed(""),
        ClauseTerm::Var(_) => unreachable!("variables are lowered to original slots"),
    })
}

pub(super) fn premise_slots<const N: usize, A: Admission + ?Sized>(
    clause: &DlClause<N>,
    slots: &SlotIndex<'_>,
    record: bool,
    memory: &mut Memory<'_, A>,
) -> Result<Vec<[Option<usize>; N]>, StorageError>
where
    Arity<N>: StoreShape<N>,
{
    if !record {
        return Ok(Vec::new());
    }
    memory.try_map(clause.body(), |atom, memory| {
        try_map_row(atom.terms(), |term| {
            term.variable()
                .map(|name| slots.slot(name, memory))
                .transpose()
        })
    })
}

pub(super) fn grounded_premises<'a, const N: usize>(
    clause: &'a DlClause<N>,
    solutions: &'a ChaseJoinSolutions<N>,
    store: &'a RelationStore<TermInterner, N>,
    slots: &'a [[Option<usize>; N]],
) -> impl ExactSizeIterator<Item = Grounded<'a, N>>
where
    Arity<N>: StoreShape<N>,
{
    clause.body().iter().zip(slots).map(|(atom, slots)| {
        let terms = atom.terms();
        core::array::from_fn(|position| {
            slots[position].map_or_else(
                || ClauseSurface::of(terms[position]).expect("non-slot premise is a constant"),
                |slot| ClauseSurface::surface(store.interner().resolve(solutions.front_id(slot))),
            )
        })
    })
}

enum Constants<const N: usize> {
    Unresolved,
    Absent,
    Known([Option<TermId>; N]),
}

/// Constant identities belong to one frozen round and must not survive it.
pub(super) struct BoundProbe<const N: usize> {
    constants: Constants<N>,
}

pub(super) enum Decision {
    Absent,
    Present,
    Paused,
}

impl<const N: usize> BoundProbe<N>
where
    Arity<N>: StoreShape<N>,
{
    pub(super) const fn new() -> Self {
        Self {
            constants: Constants::Unresolved,
        }
    }

    pub(super) fn advance(
        &mut self,
        head: &BoundHead<'_, N>,
        solutions: &ChaseJoinSolutions<N>,
        store: &RelationStore<TermInterner, N>,
        meter: &mut StepMeter,
        stop: Option<&dyn StopSignal>,
    ) -> Decision {
        if meter.spent() || is_stopped(stop) {
            return Decision::Paused;
        }
        if matches!(self.constants, Constants::Unresolved) {
            let mut ids = [None; N];
            for (output, position) in ids.iter_mut().zip(&head.positions) {
                if let Position::Constant(surface) = position {
                    let Some(id) = store.term_id(surface) else {
                        self.constants = Constants::Absent;
                        return Decision::Absent;
                    };
                    *output = Some(id);
                }
            }
            self.constants = Constants::Known(ids);
        }
        let Constants::Known(constants) = self.constants else {
            return Decision::Absent;
        };
        // This is the original inner scan poll, even if the partition is empty.
        if is_stopped(stop) {
            return Decision::Paused;
        }
        let row = core::array::from_fn(|at| match &head.positions[at] {
            Position::Slot(slot) => solutions.front_id(*slot),
            Position::Constant(_) => constants[at].expect("resolved head constant"),
        });
        if !store.contains_known_row(row) {
            return Decision::Absent;
        }
        meter.charge();
        Decision::Present
    }
}
