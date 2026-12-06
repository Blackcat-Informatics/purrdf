// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Seed one native join per proven orbit in a model-only frozen rule.

use super::{
    ArgShape, Arity, EvalError, HeadEvidence, INLINE_BINDING_SLOTS, JoinSnapshot, JoinStrategy,
    RoundBuffer, RoundSnapshot, RuleEntry, SlotSolution, StepGovernor, StoreShape, TermDictionary,
    TermIdentity, emit_solution, join, orbits,
};
use crate::allocation::JoinMemory;
use crate::cursor::LendingIterator;
use crate::store::{Bound, PartitionRef};
use purrdf_lex::allocation::{Admission, Memory};
use purrdf_lex::walk::try_sort_unstable_by;
use std::ops::Range;

// Partition classification has its own indexing cost. Tiny positive joins
// use the native pass directly instead of buying a second directory.
const MIN_CANDIDATES: usize = 32;

#[derive(Debug)]
pub(super) struct Frame<I: TermIdentity, const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    slot: usize,
    members: Vec<(I, I)>,
    class: Range<usize>,
    solution: usize,
    replay: Option<Replay<I, N>>,
    head: usize,
    seed: SlotSolution<I, N>,
    join: Option<join::Frame<I, N>>,
    matches: Option<Vec<SlotSolution<I, N>>>,
}

#[derive(Debug)]
enum Replay<I, const N: usize> {
    All(Range<usize>),
    Projected { other: [Option<I>; N], next: usize },
}

impl<I: TermIdentity, const N: usize> Replay<I, N> {
    fn new(
        head: &[ArgShape; N],
        representative: I,
        class: Range<usize>,
        members: &[(I, I)],
        get: impl Fn(usize) -> Option<I>,
    ) -> Self {
        let mut other = [None; N];
        let mut count = 0;
        for argument in head {
            if let ArgShape::Slot(slot) = argument
                && let Some(term) = get(*slot)
            {
                if term == representative {
                    return Self::All(class);
                }
                if !other[..count].contains(&Some(term))
                    && members[class.clone()]
                        .binary_search_by_key(&term, |&(_, id)| id)
                        .is_ok()
                {
                    other[count] = Some(term);
                    count += 1;
                }
            }
        }
        // A transposition that touches no projected value yields the
        // representative tuple already emitted. Other members are relevant
        // only when they themselves occur in a projected slot.
        Self::Projected { other, next: 0 }
    }

    fn current(&self, representative: I, members: &[(I, I)]) -> Option<I> {
        match self {
            Self::All(range) => members[range.clone()].first().map(|&(_, id)| id),
            Self::Projected { next: 0, .. } => Some(representative),
            Self::Projected { other, next } => other.get(next - 1).copied().flatten(),
        }
    }

    fn advance(&mut self) {
        match self {
            Self::All(range) => range.start += 1,
            Self::Projected { next, .. } => *next += 1,
        }
    }
}

struct Inputs<'a, I: TermIdentity, const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    partitions: Vec<PartitionRef<'a, I, N>>,
    pinned: Vec<I>,
}

type ResultFor<T, D> = Result<T, EvalError<<D as TermDictionary>::Error>>;

fn bound_parts<'a, D: TermDictionary, const N: usize, A: Admission + ?Sized>(
    entry: RuleEntry<'_, N>,
    snapshot: JoinSnapshot<'a, D, N>,
    memory: &mut Memory<'_, A>,
    charge: &mut impl FnMut(usize) -> ResultFor<(), D>,
) -> ResultFor<Option<Inputs<'a, D::Id, N>>, D>
where
    Arity<N>: StoreShape<N>,
{
    let mut partitions: Vec<PartitionRef<'a, D::Id, N>> = Vec::new();
    let mut pinned = Vec::new();
    for op in entry.plan.operators() {
        let mut positions = [None; N];
        for (at, shape) in op.shape().positions().iter().enumerate() {
            charge(1)?;
            if let Some(surface) = shape.constant() {
                charge(surface.len())?;
                let Some(id) = snapshot
                    .rel
                    .interner()
                    .lookup_term(surface)
                    .map_err(EvalError::Source)?
                else {
                    memory.release_vec(partitions)?;
                    memory.release_vec(pinned)?;
                    return Ok(None);
                };
                positions[at] = Some(id);
                memory.push(&mut pinned, id)?;
            }
        }
        let Some(partition) = snapshot.rel.partition_for(&positions) else {
            memory.release_vec(partitions)?;
            memory.release_vec(pinned)?;
            return Ok(None);
        };
        charge(partitions.len())?;
        if !partitions.iter().any(|seen| seen.id() == partition.id()) {
            memory.push(&mut partitions, partition)?;
        }
    }
    Ok(Some(Inputs { partitions, pinned }))
}

/// Keep the positive native pass when any input has an open partition key,
/// or when the shape cannot pay for class construction. This path owns only
/// a frozen least model, not recorded provenance or guarded execution.
pub(super) fn prepare<D: TermDictionary, const N: usize, A: Admission + ?Sized>(
    entry: RuleEntry<'_, N>,
    snapshot: JoinSnapshot<'_, D, N>,
    first_count: Option<usize>,
    memory: &mut Memory<'_, A>,
    charge: &mut impl FnMut(usize) -> ResultFor<(), D>,
) -> ResultFor<Option<Frame<D::Id, N>>, D>
where
    Arity<N>: StoreShape<N>,
{
    let [first, ..] = entry.plan.operators() else {
        return Ok(None);
    };
    if entry.plan.operators().len() < 2
        || entry.plan.variables().len() > INLINE_BINDING_SLOTS
        || entry.rule.reads_base()
        || entry.rule.is_guarded()
        || !entry.runtime.negated.is_empty()
        || !entry.runtime.negations.is_empty()
        || entry.runtime.factors.len() > 1
    {
        return Ok(None);
    }
    let Some((position, slot)) = first
        .shape()
        .positions()
        .iter()
        .enumerate()
        .find_map(|(at, shape)| shape.slot().map(|slot| (at, slot)))
    else {
        return Ok(None);
    };

    // Bootstrap lacks adaptive counts. Use the admitted driver's population
    // below without resolving its constants a second time.
    if first_count.is_some_and(|count| count < MIN_CANDIDATES) {
        return Ok(None);
    }

    memory.try_scope(|memory| {
        let Some(Inputs { partitions, pinned }) = bound_parts(entry, snapshot, memory, charge)?
        else {
            return Ok(None);
        };
        let driver = partitions[0];
        if driver.row_count() < MIN_CANDIDATES {
            memory.release_vec(partitions)?;
            memory.release_vec(pinned)?;
            return Ok(None);
        }
        let mut candidates = Vec::new();
        let mut fixed = Vec::new();
        let mut cursor = driver.select(Bound::Any);
        loop {
            charge(1)?;
            let Some((s, o, _)) = cursor.next() else {
                break;
            };
            charge(N + pinned.len())?;
            let id = driver.row(s, o)[position];
            let group = if pinned.contains(&id) {
                &mut fixed
            } else {
                &mut candidates
            };
            memory.push(group, id)?;
        }
        for values in [&mut candidates, &mut fixed] {
            try_sort_unstable_by(values, |a, b| {
                charge(1)?;
                Ok::<_, EvalError<D::Error>>(a.cmp(b))
            })?;
            charge(values.len())?;
            values.dedup();
        }
        memory.release_vec(pinned)?;
        if candidates.len() < MIN_CANDIDATES {
            memory.release_vec(candidates)?;
            memory.release_vec(fixed)?;
            memory.release_vec(partitions)?;
            return Ok(None);
        }

        let mut rows = Vec::new();
        for &part in &partitions {
            let mut cursor = part.select(Bound::Any);
            loop {
                charge(1)?;
                let Some((s, o, row)) = cursor.next() else {
                    break;
                };
                charge(N)?;
                memory.push(
                    &mut rows,
                    orbits::Row {
                        terms: part.row(s, o),
                        new: snapshot.delta.contains(row),
                    },
                )?;
            }
        }
        memory.release_vec(partitions)?;
        try_sort_unstable_by(&mut rows, |a, b| {
            charge(N)?;
            Ok::<_, EvalError<D::Error>>(a.cmp(b))
        })?;
        let mut members = orbits::classify(&rows, &candidates, memory, charge)?;
        memory.release_vec(rows)?;
        memory.release_vec(candidates)?;
        charge(members.len())?;
        let representatives = members
            .iter()
            .filter(|(first, second)| first == second)
            .count();
        if representatives > (members.len() - fixed.len().min(members.len())) / 2 {
            memory.release_vec(members)?;
            memory.release_vec(fixed)?;
            return Ok(None);
        }

        for id in fixed.iter().copied() {
            charge(1)?;
            memory.push(&mut members, (id, id))?;
        }
        memory.release_vec(fixed)?;
        try_sort_unstable_by(&mut members, |a, b| {
            charge(1)?;
            Ok::<_, EvalError<D::Error>>(a.cmp(b))
        })?;
        Ok(Some(Frame {
            slot,
            members,
            class: 0..0,
            solution: 0,
            replay: None,
            head: 0,
            seed: SlotSolution::empty(entry.plan.variables().len()),
            join: None,
            matches: None,
        }))
    })
}

impl<I: TermIdentity, const N: usize> Frame<I, N>
where
    Arity<N>: StoreShape<N>,
{
    pub(super) fn is_complete(&self) -> bool {
        self.class.end == self.members.len() && self.join.is_none() && self.matches.is_none()
    }

    pub(super) fn advance<'r, D: TermDictionary<Id = I>>(
        &mut self,
        buffer: &mut RoundBuffer<'r, I, N>,
        entry: RuleEntry<'r, N>,
        snapshot: RoundSnapshot<'_, D, N>,
        governor: &mut StepGovernor<'_>,
        storage: &mut JoinMemory<'_, '_>,
    ) -> ResultFor<(), D> {
        while !self.is_complete() && !governor.spent() {
            if self.join.is_none() && self.matches.is_none() {
                let start = self.class.end;
                let representative = self.members[start].0;
                let following =
                    self.members[start..].partition_point(|&(root, _)| root == representative);
                self.class = start..start + following;
                self.seed.bindings[self.slot] = Some(representative);
                let join = Self::snapshot(&self.seed, snapshot, entry);
                self.join = Some(
                    join::Frame::new_in(entry.plan, join, JoinStrategy::Planned, None, storage)
                        .map_err(EvalError::from_dictionary)?,
                );
            }
            if let Some(frame) = &mut self.join {
                let join = Self::snapshot(&self.seed, snapshot, entry);
                frame
                    .advance_in(entry.plan, join, governor, storage)
                    .map_err(EvalError::from_dictionary)?;
                if !frame.is_complete() {
                    break;
                }
                let completed = self.join.take().expect("the seeded join completed");
                self.matches = Some(completed.into_output_in(storage)?);
            }
            let rows = self
                .matches
                .as_mut()
                .expect("the original seeded join completed");
            let Some(row) = rows.get_mut(self.solution) else {
                let completed = self
                    .matches
                    .take()
                    .expect("all original rows were replayed");
                join::release_rows(completed, storage)?;
                self.solution = 0;
                continue;
            };
            let Some(head) = entry.runtime.head.get(self.head) else {
                self.solution += 1;
                self.head = 0;
                continue;
            };
            let representative = self.members[self.class.start].0;
            if self.replay.is_none() {
                if !governor.charge() {
                    break;
                }
                self.replay = Some(Replay::new(
                    head,
                    representative,
                    self.class.clone(),
                    &self.members,
                    |slot| row.get(slot),
                ));
            }
            let replay = self
                .replay
                .as_mut()
                .expect("the original projection is retained");
            let Some(member) = replay.current(representative, &self.members) else {
                self.replay = None;
                self.head += 1;
                continue;
            };
            if !governor.charge() {
                break;
            }
            let swap = |row: &mut SlotSolution<I, N>| {
                for term in row.bindings.iter_mut().flatten() {
                    *term = orbits::transpose(*term, representative, member);
                }
            };
            swap(row);
            let result = emit_solution(
                buffer,
                head,
                row,
                snapshot,
                &mut None,
                HeadEvidence {
                    rule: entry.index,
                    head: self.head,
                    witness: None,
                    uses_absence: false,
                },
                storage,
            );
            swap(row);
            result?;
            replay.advance();
        }
        Ok(())
    }

    fn snapshot<'a, D: TermDictionary<Id = I>>(
        seed: &'a SlotSolution<I, N>,
        snapshot: RoundSnapshot<'a, D, N>,
        entry: RuleEntry<'_, N>,
    ) -> JoinSnapshot<'a, D, N> {
        JoinSnapshot {
            rel: snapshot.rel,
            delta: entry.delta,
            indexes: snapshot
                .delta_indexes
                .expect("the frozen round owns its delta"),
            seed: Some(seed),
        }
    }
}
