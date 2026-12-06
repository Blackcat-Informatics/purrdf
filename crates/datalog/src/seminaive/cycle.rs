// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Owned progress through the original certified leapfrog traversal.

#[cfg(test)]
use super::join;
use super::{
    Delta, DictionaryError, LeapfrogRun, SCAN_DELTA, SCAN_FULL, SCAN_OLD_ONLY, Scan, SlotSolution,
    SlotValue, StepGovernor, StorageError, TermDictionary, TermId, TermIdentity,
    cycle_atom_partition, cycle_atom_slots, keep_row,
};
use crate::allocation::JoinMemory;
use crate::cursor::{VALUE_OBJECT, VALUE_SUBJECT, ValuePosition};
use crate::id::PartitionId;
use crate::store::{Arity, PartitionRef, Relation, StoreShape};
use core::task::Poll;

/// Traversal probes, absent from shipping state and code after optimization.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Work {
    #[cfg(test)]
    counts: core::cell::Cell<[u64; 5]>,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Probe {
    ValueNext,
    ValueSeek,
    FilterSeek,
    PartitionLookup,
    LeafRow,
}

impl Work {
    #[inline]
    pub(super) fn record(&self, probe: Probe) {
        #[cfg(test)]
        {
            let mut counts = self.counts.get();
            counts[probe as usize] += 1;
            self.counts.set(counts);
        }
        #[cfg(not(test))]
        let _ = probe;
    }
}

/// One original value position and its distinct-value scan filter.
#[derive(Debug)]
struct Filtered<const SCAN: u8, const COLUMN: u8, I: TermIdentity> {
    rows: ValuePosition<COLUMN, I>,
    delta: Delta,
    state: ValueState<I>,
}

#[derive(Debug)]
enum ValueState<I> {
    Unopened,
    Scanning { skip: Option<I> },
    At(I),
    Exhausted,
}

impl<const SCAN: u8, const COLUMN: u8, I: TermIdentity> Filtered<SCAN, COLUMN, I> {
    fn new(
        rel: &Relation<I>,
        other: Option<I>,
        delta: Delta,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<Self, StorageError> {
        Ok(Self {
            rows: ValuePosition::new_in(rel, other, storage)?,
            delta,
            state: ValueState::Unopened,
        })
    }

    fn seek(
        &mut self,
        rel: &Relation<I>,
        target: Option<I>,
        work: &Work,
        governor: &mut StepGovernor<'_>,
    ) -> Poll<Option<I>> {
        let skip = match self.state {
            ValueState::Exhausted => return Poll::Ready(None),
            ValueState::Scanning { skip } => skip,
            ValueState::At(value) if target.is_none_or(|lower| value >= lower) => {
                work.record(Probe::FilterSeek);
                return Poll::Ready(Some(value));
            }
            ValueState::At(_) | ValueState::Unopened => {
                if target.is_some() && governor.meter_traversal && !governor.charge() {
                    return Poll::Pending;
                }
                work.record(Probe::FilterSeek);
                if let Some(lower) = target {
                    work.record(Probe::ValueSeek);
                    self.rows.seek(rel, lower);
                }
                self.state = ValueState::Scanning { skip: None };
                None
            }
        };
        loop {
            let paused = if governor.meter_traversal {
                !governor.charge()
            } else {
                governor.stopped()
            };
            if paused {
                return Poll::Pending;
            }
            work.record(Probe::ValueNext);
            let Some((value, row)) = self.rows.next(rel) else {
                self.state = ValueState::Exhausted;
                return Poll::Ready(None);
            };
            if keep_row::<SCAN>(self.delta, row) && Some(value) != skip {
                self.state = ValueState::At(value);
                return Poll::Ready(Some(value));
            }
        }
    }

    fn consume(&mut self) {
        let ValueState::At(value) = self.state else {
            unreachable!("a common value was found on every cursor");
        };
        self.state = ValueState::Scanning { skip: Some(value) };
    }
}

/// Scan and orientation remain const-specialized at cursor construction.
#[derive(Debug)]
enum Values<I: TermIdentity> {
    DeltaSubject(Filtered<SCAN_DELTA, VALUE_SUBJECT, I>),
    FullSubject(Filtered<SCAN_FULL, VALUE_SUBJECT, I>),
    OldOnlySubject(Filtered<SCAN_OLD_ONLY, VALUE_SUBJECT, I>),
    DeltaObject(Filtered<SCAN_DELTA, VALUE_OBJECT, I>),
    FullObject(Filtered<SCAN_FULL, VALUE_OBJECT, I>),
    OldOnlyObject(Filtered<SCAN_OLD_ONLY, VALUE_OBJECT, I>),
}

#[derive(Debug)]
struct Cursor<I: TermIdentity> {
    partition: PartitionId,
    delta_source: bool,
    values: Values<I>,
}

impl<I: TermIdentity> Cursor<I> {
    /// Retain subject-ordered progress in this original partition and scan mode.
    fn subject<const N: usize>(
        partition: PartitionRef<'_, I, N>,
        other: Option<I>,
        scan: Scan,
        delta: Delta,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<Self, StorageError>
    where
        Arity<N>: StoreShape<N>,
    {
        let rel = partition.arrangement();
        Ok(Self {
            partition: partition.id(),
            delta_source: matches!(scan, Scan::Delta),
            values: match scan {
                Scan::Delta => Values::DeltaSubject(Filtered::new(rel, other, delta, storage)?),
                Scan::Full => Values::FullSubject(Filtered::new(rel, other, delta, storage)?),
                Scan::OldOnly => Values::OldOnlySubject(Filtered::new(rel, other, delta, storage)?),
            },
        })
    }

    /// Retain object-ordered progress in this original partition and scan mode.
    fn object<const N: usize>(
        partition: PartitionRef<'_, I, N>,
        other: Option<I>,
        scan: Scan,
        delta: Delta,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<Self, StorageError>
    where
        Arity<N>: StoreShape<N>,
    {
        let rel = partition.arrangement();
        Ok(Self {
            partition: partition.id(),
            delta_source: matches!(scan, Scan::Delta),
            values: match scan {
                Scan::Delta => Values::DeltaObject(Filtered::new(rel, other, delta, storage)?),
                Scan::Full => Values::FullObject(Filtered::new(rel, other, delta, storage)?),
                Scan::OldOnly => Values::OldOnlyObject(Filtered::new(rel, other, delta, storage)?),
            },
        })
    }

    /// Reborrow the original immutable arrangement, never a reconstructed trie.
    fn relation<'r, D: TermDictionary<Id = I>, const N: usize>(
        &self,
        run: &'r LeapfrogRun<'_, D, N>,
    ) -> &'r Relation<I>
    where
        Arity<N>: StoreShape<N>,
    {
        let partition = run.rel.partition_with_id(self.partition);
        let partition = if self.delta_source {
            run.indexes
                .get(run.delta, run.rel.row_slots())
                .map_or(partition, |delta| {
                    delta
                        .project(partition)
                        .expect("the retained cursor belongs to its original delta")
                })
        } else {
            partition
        };
        partition.arrangement()
    }

    fn seek<D: TermDictionary<Id = I>, const N: usize>(
        &mut self,
        run: &LeapfrogRun<'_, D, N>,
        target: Option<I>,
        work: &Work,
        governor: &mut StepGovernor<'_>,
    ) -> Poll<Option<I>>
    where
        Arity<N>: StoreShape<N>,
    {
        let rel = self.relation(run);
        match &mut self.values {
            Values::DeltaSubject(cursor) => cursor.seek(rel, target, work, governor),
            Values::FullSubject(cursor) => cursor.seek(rel, target, work, governor),
            Values::OldOnlySubject(cursor) => cursor.seek(rel, target, work, governor),
            Values::DeltaObject(cursor) => cursor.seek(rel, target, work, governor),
            Values::FullObject(cursor) => cursor.seek(rel, target, work, governor),
            Values::OldOnlyObject(cursor) => cursor.seek(rel, target, work, governor),
        }
    }

    fn consume(&mut self) {
        match &mut self.values {
            Values::DeltaSubject(cursor) => cursor.consume(),
            Values::FullSubject(cursor) => cursor.consume(),
            Values::OldOnlySubject(cursor) => cursor.consume(),
            Values::DeltaObject(cursor) => cursor.consume(),
            Values::FullObject(cursor) => cursor.consume(),
            Values::OldOnlyObject(cursor) => cursor.consume(),
        }
    }

    fn layout_bytes(&self) -> usize {
        match &self.values {
            Values::DeltaSubject(c) => c.rows.layout_bytes(),
            Values::FullSubject(c) => c.rows.layout_bytes(),
            Values::OldOnlySubject(c) => c.rows.layout_bytes(),
            Values::DeltaObject(c) => c.rows.layout_bytes(),
            Values::FullObject(c) => c.rows.layout_bytes(),
            Values::OldOnlyObject(c) => c.rows.layout_bytes(),
        }
    }
}

fn release_cursors<I: TermIdentity>(
    cursors: Vec<Cursor<I>>,
    storage: &mut JoinMemory<'_, '_>,
) -> Result<(), StorageError> {
    let nested = if let JoinMemory::Original(_) = storage {
        cursors.iter().map(Cursor::layout_bytes).sum()
    } else {
        0
    };
    storage.release(cursors)?;
    storage.release_bytes(nested)
}

/// Sorted distinct-value intersection. Each new maximum leapfrogs the other
/// cursors. Retain the next cursor across a stop, including a partially filtered
/// scan, so neither exhaustion nor a match is synthesized on resume.
#[derive(Debug)]
struct Intersection<I: TermIdentity> {
    cursors: Vec<Cursor<I>>,
    target: Option<I>,
    next: usize,
    matched: usize,
    fixed: bool,
}

impl<I: TermIdentity> Intersection<I> {
    fn next<D: TermDictionary<Id = I>, const N: usize>(
        &mut self,
        run: &LeapfrogRun<'_, D, N>,
        work: &Work,
        governor: &mut StepGovernor<'_>,
    ) -> Poll<Option<I>>
    where
        Arity<N>: StoreShape<N>,
    {
        if self.fixed && self.matched == self.cursors.len() {
            return Poll::Ready(None);
        }
        loop {
            if governor.stopped() {
                return Poll::Pending;
            }
            let value = match self.cursors[self.next].seek(run, self.target, work, governor) {
                Poll::Ready(Some(value)) => value,
                other => return other,
            };
            if self.target == Some(value) {
                self.matched += 1;
            } else if self.fixed {
                return Poll::Ready(None);
            } else {
                self.target = Some(value);
                self.matched = 1;
            }
            self.next += 1;
            if self.next == self.cursors.len() {
                self.next = 0;
            }
            if self.matched == self.cursors.len() {
                if !self.fixed {
                    // Continue above this value on one cursor, without an
                    // arithmetic successor or looking ahead before emission.
                    self.cursors[0].consume();
                    self.target = None;
                    self.next = 0;
                    self.matched = 0;
                }
                return Poll::Ready(Some(value));
            }
        }
    }
}

/// The current level's unpublished cursors and at most one cold object source.
#[derive(Debug)]
struct LevelPreparation<I: TermIdentity> {
    next_atom: usize,
    cursors: Vec<Cursor<I>>,
    pending: Option<(PartitionId, Box<crate::store::ObjectReadPreparation>)>,
}

impl<I: TermIdentity> Default for LevelPreparation<I> {
    fn default() -> Self {
        Self {
            next_atom: 0,
            cursors: Vec::new(),
            pending: None,
        }
    }
}

#[derive(Debug)]
enum Level<I: TermIdentity> {
    Preparing(LevelPreparation<I>),
    Searching(Intersection<I>),
}

impl<I: TermIdentity> Level<I> {
    fn search(&mut self) -> &mut Intersection<I> {
        let Self::Searching(level) = self else {
            unreachable!("a visited level has established its cursors")
        };
        level
    }

    fn into_cursors(self) -> Vec<Cursor<I>> {
        let Self::Searching(level) = self else {
            unreachable!("backtracking only discards visited levels")
        };
        level.cursors
    }
}

/// One cyclic component's native inputs, descent stack and uncommitted output.
#[derive(Debug)]
pub(super) struct Frame<I: TermIdentity = TermId, const N: usize = 4>
where
    Arity<N>: StoreShape<N>,
{
    inputs: std::vec::IntoIter<SlotSolution<I, N>>,
    input_capacity: usize,
    working: Option<SlotSolution<I, N>>,
    levels: Vec<Level<I>>,
    depth: usize,
    output: Vec<SlotSolution<I, N>>,
    work: Work,
}

impl<I: TermIdentity, const N: usize> Frame<I, N>
where
    Arity<N>: StoreShape<N>,
{
    /// Move the existing substitutions into the component's initial descent state.
    pub(super) fn new(inputs: Vec<SlotSolution<I, N>>) -> Self {
        Self {
            input_capacity: inputs.capacity(),
            inputs: inputs.into_iter(),
            working: None,
            levels: Vec::new(),
            depth: 0,
            output: Vec::new(),
            work: Work::default(),
        }
    }

    /// Every input is exhausted and no assigned leaf remains pending.
    pub(super) fn is_complete(&self) -> bool {
        self.inputs.len() == 0 && self.working.is_none()
    }

    /// Move admitted substitutions and source rows without revisiting a cursor.
    #[cfg(test)]
    pub(super) fn into_output(self) -> Vec<SlotSolution<I, N>> {
        self.output
    }

    pub(super) fn into_output_in(
        self,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<Vec<SlotSolution<I, N>>, StorageError> {
        debug_assert!(self.is_complete() && self.levels.is_empty());
        drop(self.inputs);
        storage.release_bytes(self.input_capacity * size_of::<SlotSolution<I, N>>())?;
        storage.release(self.levels)?;
        Ok(self.output)
    }

    /// Clear only a binding introduced by this descent; keep external bindings.
    fn backtrack<D: TermDictionary<Id = I>>(
        &mut self,
        run: &LeapfrogRun<'_, D, N>,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<(), StorageError> {
        if self.depth == 0 {
            if let Some(row) = self.working.take() {
                row.release_in(storage)?;
            }
            while let Some(level) = self.levels.pop() {
                release_cursors(level.into_cursors(), storage)?;
            }
        } else {
            self.depth -= 1;
            if !self.levels[self.depth].search().fixed {
                let slot = run.cycle.variable_slots()[self.depth];
                self.working
                    .as_mut()
                    .expect("the descent has an input")
                    .bindings[slot] = None;
            }
        }
        Ok(())
    }

    /// Drive until the next leaf credit refuses or every input is exhausted.
    #[cfg(test)]
    pub(super) fn advance<D: TermDictionary<Id = I>>(
        &mut self,
        run: &LeapfrogRun<'_, D, N>,
        governor: &mut StepGovernor<'_>,
    ) -> Result<(), D::Error> {
        self.advance_in(run, governor, &mut JoinMemory::Resident)
            .map_err(join::resident_error)
    }

    pub(super) fn advance_in<D: TermDictionary<Id = I>>(
        &mut self,
        run: &LeapfrogRun<'_, D, N>,
        governor: &mut StepGovernor<'_>,
        storage: &mut JoinMemory<'_, '_>,
    ) -> Result<(), DictionaryError<D::Error>> {
        run.rel
            .interner()
            .check_read()
            .map_err(DictionaryError::Source)?;
        while !governor.spent() {
            if self.working.is_none() {
                let Some(input) = self.inputs.next() else {
                    break;
                };
                if run
                    .cycle
                    .variable_slots()
                    .iter()
                    .any(|&slot| matches!(input.value(slot), SlotValue::Computed(_)))
                {
                    input.release_in(storage)?;
                    continue;
                }
                self.working = Some(input);
                self.depth = 0;
            }
            if self.depth == run.cycle.variable_slots().len() {
                if !governor.charge() {
                    break;
                }
                let working = self.working.as_mut().expect("the leaf has an input");
                let original = working.sources.len();
                if run.append_sources(working, &self.work, governor.capture_sources, storage)? {
                    let row = working.clone_in(0, storage)?;
                    storage.push(&mut self.output, row)?;
                    working.sources.truncate(original);
                }
                self.backtrack(run, storage)?;
                continue;
            }
            if !matches!(self.levels.get(self.depth), Some(Level::Searching(_))) {
                let mut preparation = if self.levels.len() == self.depth {
                    if governor.meter_traversal && !governor.charge() {
                        break;
                    }
                    LevelPreparation::default()
                } else {
                    let Some(Level::Preparing(preparation)) = self.levels.pop() else {
                        unreachable!("only the current level's preparation can be paused")
                    };
                    preparation
                };
                let input = self.working.as_ref().expect("the level has an input");
                match make_level(
                    &mut preparation,
                    run,
                    self.depth,
                    input,
                    &self.work,
                    governor,
                    storage,
                )? {
                    Poll::Pending => {
                        storage.push(&mut self.levels, Level::Preparing(preparation))?;
                        break;
                    }
                    Poll::Ready(Some(level)) => {
                        storage.push(&mut self.levels, Level::Searching(level))?;
                    }
                    Poll::Ready(None) => {
                        self.backtrack(run, storage)?;
                        continue;
                    }
                }
            }
            let level = self.levels[self.depth].search();
            match level.next(run, &self.work, governor) {
                Poll::Ready(Some(value)) => {
                    if !level.fixed {
                        let slot = run.cycle.variable_slots()[self.depth];
                        let working = self.working.as_mut().expect("the level has an input");
                        debug_assert!(working.bindings[slot].is_none());
                        working.bindings[slot] = Some(value);
                    }
                    self.depth += 1;
                }
                Poll::Ready(None) => {
                    let exhausted = self.levels.pop().expect("the current level was polled");
                    release_cursors(exhausted.into_cursors(), storage)?;
                    self.backtrack(run, storage)?;
                }
                Poll::Pending => break,
            }
        }
        run.rel
            .interner()
            .check_read()
            .map_err(DictionaryError::Source)
    }
}

type LevelResult<I, E> = Result<Poll<Option<Intersection<I>>>, DictionaryError<E>>;

/// Prepare the original level intersection, preserving an external binding as fixed.
fn make_level<D: TermDictionary, const N: usize>(
    preparation: &mut LevelPreparation<D::Id>,
    run: &LeapfrogRun<'_, D, N>,
    variable_position: usize,
    solution: &SlotSolution<D::Id, N>,
    work: &Work,
    governor: &mut StepGovernor<'_>,
    storage: &mut JoinMemory<'_, '_>,
) -> LevelResult<D::Id, D::Error>
where
    Arity<N>: StoreShape<N>,
{
    let variable_slot = run.cycle.variable_slots()[variable_position];
    while let Some(&planned) = run.cycle.atoms().get(preparation.next_atom) {
        let operator = run.plan.operator_at(planned.positive_position());
        let shape = operator.shape();
        let (subject_slot, object_slot) = cycle_atom_slots(shape);
        if subject_slot != variable_slot && object_slot != variable_slot {
            preparation.next_atom += 1;
            continue;
        }
        let scan = run.scan.at(planned.positive_position());
        let delta = run.delta_run(planned.positive_position());
        let partition = if let Some((id, _)) = &preparation.pending {
            run.rel.partition_with_id(*id)
        } else {
            work.record(Probe::PartitionLookup);
            let Some(partition) =
                cycle_atom_partition(shape, run.rel, delta).map_err(DictionaryError::Source)?
            else {
                release_cursors(core::mem::take(&mut preparation.cursors), storage)?;
                return Ok(Poll::Ready(None));
            };
            partition
        };
        let object_order_needed = if subject_slot == variable_slot {
            solution.get(object_slot).is_some()
        } else {
            solution.get(subject_slot).is_none()
        };
        if delta.is_none()
            && object_order_needed
            && !governor.prepare_owned_object_order(partition, storage, &mut preparation.pending)?
        {
            return Ok(Poll::Pending);
        }
        let cursor = if subject_slot == variable_slot {
            Cursor::subject(
                partition,
                solution.get(object_slot),
                scan,
                run.delta,
                storage,
            )?
        } else {
            Cursor::object(
                partition,
                solution.get(subject_slot),
                scan,
                run.delta,
                storage,
            )?
        };
        storage.push(&mut preparation.cursors, cursor)?;
        preparation.next_atom += 1;
    }
    if preparation.cursors.is_empty() {
        return Ok(Poll::Ready(None));
    }
    let target = solution.get(variable_slot);
    Ok(Poll::Ready(Some(Intersection {
        cursors: core::mem::take(&mut preparation.cursors),
        target,
        next: 0,
        matched: 0,
        fixed: target.is_some(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clause::{ClauseAtom, ClauseTerm, DlClause};
    use crate::plan::{JoinGroup, RulePlan};
    use crate::seminaive::{DeltaIndexes, JoinScan};
    use crate::store::{RelationStore, TermInterner};
    use crate::test_support::{HostDictionary, SourceLost};
    use std::sync::atomic::Ordering;

    fn check_cuts<D: TermDictionary, const N: usize>(
        run: &LeapfrogRun<'_, D, N>,
        inputs: &[SlotSolution<D::Id, N>],
    ) -> Vec<SlotSolution<D::Id, N>>
    where
        Arity<N>: StoreShape<N>,
    {
        let mut reference = Frame::new(inputs.to_vec());
        let mut governor = StepGovernor::new(u64::MAX);
        reference.advance(run, &mut governor).unwrap();
        assert!(reference.is_complete());
        let steps = governor.pool.used.load(Ordering::Relaxed);
        let work = reference.work.clone();
        let expected = reference.into_output();
        for cut in 0..=steps {
            let mut frame = Frame::new(inputs.to_vec());
            let mut first = StepGovernor::new(cut);
            frame.advance(run, &mut first).unwrap();
            let mut rest = StepGovernor::new(u64::MAX);
            if !frame.is_complete() {
                assert!(first.spent());
                assert_eq!(first.observed(), cut + 1);
                frame.advance(run, &mut rest).unwrap();
            }
            assert!(frame.is_complete());
            assert_eq!(
                first.pool.used.load(Ordering::Relaxed) + rest.pool.used.load(Ordering::Relaxed),
                steps,
                "successful credits, cut {cut}"
            );
            assert_eq!(frame.work, work, "native traversal, cut {cut}");
            assert_eq!(frame.into_output(), expected, "output, cut {cut}");
        }
        let mut frame = Frame::new(inputs.to_vec());
        let mut resumed_steps = 0;
        while !frame.is_complete() {
            let mut page = StepGovernor::new(1);
            frame.advance(run, &mut page).unwrap();
            let used = page.pool.used.load(Ordering::Relaxed);
            resumed_steps += used;
            assert!(used != 0 || frame.is_complete());
        }
        assert_eq!(resumed_steps, steps);
        assert_eq!(
            frame.work, work,
            "native traversal through one-credit pages"
        );
        assert_eq!(frame.into_output(), expected);
        expected
    }

    /// Every cancellation cut retains all original range scans and fixed
    /// bindings. The independent credit cuts above do not stop inside a seek.
    fn check_stop_cuts<D: TermDictionary, const N: usize>(
        run: &LeapfrogRun<'_, D, N>,
        inputs: &[SlotSolution<D::Id, N>],
    ) where
        Arity<N>: StoreShape<N>,
    {
        use crate::stop::StopSignal;
        use core::sync::atomic::AtomicU64;

        #[derive(Debug)]
        struct StopAfter(AtomicU64);
        impl StopSignal for StopAfter {
            fn stopped(&self) -> bool {
                let left = self.0.load(Ordering::Relaxed);
                self.0.store(left.saturating_sub(1), Ordering::Relaxed);
                left == 0
            }
        }

        let mut full = Frame::new(inputs.to_vec());
        let counter = StopAfter(AtomicU64::new(u64::MAX));
        let mut governor = StepGovernor::new(u64::MAX).with_stop(Some(&counter));
        full.advance(run, &mut governor).unwrap();
        let credits = governor.observed();
        let work = full.work.clone();
        let expected = full.into_output();

        for cut in 0..u64::MAX - counter.0.load(Ordering::Relaxed) {
            let mut frame = Frame::new(inputs.to_vec());
            let stop = StopAfter(AtomicU64::new(cut));
            let mut first = StepGovernor::new(u64::MAX).with_stop(Some(&stop));
            frame.advance(run, &mut first).unwrap();
            assert!(first.stopped());
            let mut rest = StepGovernor::new(u64::MAX);
            frame.advance(run, &mut rest).unwrap();
            assert!(frame.is_complete());
            assert_eq!(
                first.observed() + rest.observed(),
                credits,
                "stop cut {cut}"
            );
            assert_eq!(frame.work, work, "no repeated probes at stop cut {cut}");
            assert_eq!(frame.into_output(), expected, "stop cut {cut}");
        }
    }

    /// A physical stop during the first owned permutation does not charge
    /// another logical candidate or recreate a completed trie cursor.
    fn check_owned_cold_cycle(
        run: &LeapfrogRun<'_, TermInterner, 3>,
        empty: &SlotSolution<TermId, 3>,
    ) {
        use core::sync::atomic::AtomicU64;
        use purrdf_lex::allocation::{Admission, Memory};

        struct PhysicalCredits<'a>(&'a AtomicU64);
        impl Admission for PhysicalCredits<'_> {
            fn resize(&mut self, _bytes: usize) -> Result<(), StorageError> {
                Ok(())
            }

            fn progress_enabled(&self) -> bool {
                true
            }

            fn checkpoint(&mut self, work: u64) -> Result<(), StorageError> {
                self.0.fetch_add(work, Ordering::Relaxed);
                Ok(())
            }
        }

        #[derive(Debug)]
        struct StopDuringSort<'a>(&'a AtomicU64);
        impl crate::stop::StopSignal for StopDuringSort<'_> {
            fn stopped(&self) -> bool {
                self.0.load(Ordering::Relaxed) >= 7
            }
        }

        let mut cold = run.rel.clone();
        // Every direction can now need an object permutation. These disjoint
        // rows do not add any triangle to the original model.
        for index in 0..64 {
            for predicate in ["<https://example.org/q>", "<https://example.org/r>"] {
                cold.insert_row([
                    &format!("<https://example.org/island/{index}>"),
                    predicate,
                    "<https://example.org/island/tail>",
                ])
                .unwrap();
            }
        }
        let warm = cold.clone();
        let delta = Delta::all(cold.row_slots());
        let indexes = DeltaIndexes::empty();
        let resident = LeapfrogRun {
            rel: &warm,
            delta,
            indexes: &indexes,
            ..*run
        };
        let owned = LeapfrogRun {
            rel: &cold,
            delta,
            indexes: &indexes,
            ..resident
        };
        let mut expected = Frame::new(vec![empty.clone()]);
        let mut resident_credits = StepGovernor::new(u64::MAX);
        expected.advance(&resident, &mut resident_credits).unwrap();
        let expected_work = expected.work.clone();
        let expected = expected.into_output();
        assert_eq!(expected.len(), 13);

        let measured = AtomicU64::new(0);
        let stop = StopDuringSort(&measured);
        let mut grant = PhysicalCredits(&measured);
        let mut memory = Memory::new(&mut grant);
        JoinMemory::with_original_source(
            &mut memory,
            crate::store::ObjectGrant::Model,
            |storage| {
                let mut inputs = Vec::new();
                let admitted = empty.clone_in(0, storage).unwrap();
                storage.push(&mut inputs, admitted).unwrap();
                let mut actual = Frame::new(inputs);
                let mut first = StepGovernor::new(u64::MAX).with_stop(Some(&stop));
                actual.advance_in(&owned, &mut first, storage).unwrap();
                assert!(first.stopped());
                assert!(matches!(
                    actual.levels.last(),
                    Some(Level::Preparing(level)) if level.pending.is_some()
                ));
                let mut rest = StepGovernor::new(u64::MAX);
                actual.advance_in(&owned, &mut rest, storage).unwrap();
                assert!(actual.is_complete());
                assert_eq!(
                    first.observed() + rest.observed(),
                    resident_credits.observed()
                );
                assert_eq!(actual.work, expected_work);
                let output = actual.into_output_in(storage).unwrap();
                assert_eq!(output, expected);
                join::release_rows(output, storage).unwrap();
            },
        );
        let retained = memory.admitted_bytes();
        assert!(retained > 0, "the store retains admitted secondary orders");
        drop(cold);
        memory.release_bytes(retained).unwrap();
        assert_eq!(memory.admitted_bytes(), 0);
    }

    fn triangle() -> DlClause<3> {
        let atom = |subject, predicate, object| {
            ClauseAtom::triple(
                ClauseTerm::var(subject),
                ClauseTerm::iri(predicate),
                ClauseTerm::var(object),
            )
        };
        DlClause::datalog(
            atom("a", "https://example.org/result", "c"),
            vec![
                atom("a", "https://example.org/p", "b"),
                atom("b", "https://example.org/q", "c"),
                atom("c", "https://example.org/r", "a"),
            ],
        )
    }

    #[test]
    fn frozen_cycle_meter_can_refuse_before_a_leaf_exists() {
        let mut store = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
        let node = |i: usize| format!("<https://example.org/n{i}>");
        let b = "<https://example.org/b>";
        let c = "<https://example.org/c>";
        store.insert_row([b, "<https://example.org/q>", c]).unwrap();
        for i in 0..12 {
            let name = node(i);
            let row = if i % 2 == 0 {
                [name.as_str(), "<https://example.org/p>", b]
            } else {
                [c, "<https://example.org/r>", name.as_str()]
            };
            store.insert_row(row).unwrap();
        }
        let plan = RulePlan::for_rule(&triangle());
        let [JoinGroup::Leapfrog(cycle)] = plan.join_groups() else {
            panic!("the full triangle must use the native cursor");
        };
        let run = |store: &RelationStore<TermInterner, 3>, positive: bool| {
            let delta = Delta::all(store.row_slots());
            let indexes = DeltaIndexes::build(store, [delta]).unwrap();
            let run = LeapfrogRun {
                plan: &plan,
                cycle,
                scan: JoinScan::Uniform(Scan::Full),
                rel: store,
                delta,
                indexes: &indexes,
            };
            let inputs = || vec![SlotSolution::empty(plan.variables().len())];
            let mut frame = Frame::new(inputs());
            if !positive {
                let mut ordinary = StepGovernor::new(0);
                frame.advance(&run, &mut ordinary).unwrap();
                assert!(frame.is_complete());
                assert!(!ordinary.refused());
                frame = Frame::new(inputs());
            }
            let mut reference = Frame::new(inputs());
            let mut full = StepGovernor::new(u64::MAX);
            full.meter_traversal = true;
            reference.advance(&run, &mut full).unwrap();
            let mut short = StepGovernor::new(3);
            short.meter_traversal = true;
            frame.advance(&run, &mut short).unwrap();
            assert!(short.refused());
            assert!(!frame.is_complete());
            let mut rest = StepGovernor::new(full.observed() - 3);
            rest.meter_traversal = true;
            frame.advance(&run, &mut rest).unwrap();
            assert!(!rest.refused());
            assert!(frame.is_complete());
            assert_eq!(reference.work, frame.work);
            let expected = reference.into_output();
            assert_eq!(expected.len(), usize::from(positive));
            assert_eq!(frame.into_output(), expected);
        };
        run(&store, false);
        store
            .insert_row([c, "<https://example.org/r>", &node(0)])
            .unwrap();
        run(&store, true);
    }

    #[test]
    fn cyclic_frames_resume_every_credit_cut_without_replaying_trie_work() {
        let mut store = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
        let node = |i: usize| format!("<https://example.org/n{i}>");
        for i in 0..13 {
            for j in 0..13 {
                store
                    .insert_row([&node(i), "<https://example.org/p>", &node(j)])
                    .unwrap();
            }
            store
                .insert_row([&node(i), "<https://example.org/q>", &node((i + 1) % 13)])
                .unwrap();
            store
                .insert_row([&node(i), "<https://example.org/r>", &node((i + 2) % 13)])
                .unwrap();
        }
        let plan = RulePlan::for_rule(&triangle());
        let cycle = plan
            .join_groups()
            .iter()
            .find_map(|group| match group {
                JoinGroup::Leapfrog(cycle) => Some(cycle),
                JoinGroup::Binary(_) => None,
            })
            .unwrap();
        let empty = SlotSolution::empty(plan.variables().len());
        let indexes = DeltaIndexes::build(&store, [Delta::all(store.row_slots())]).unwrap();
        let full = LeapfrogRun {
            plan: &plan,
            cycle,
            scan: JoinScan::Uniform(Scan::Full),
            rel: &store,
            delta: Delta::all(store.row_slots()),
            indexes: &indexes,
        };
        check_owned_cold_cycle(&full, &empty);
        let reference = check_cuts(&full, std::slice::from_ref(&empty));
        assert_eq!(reference.len(), 13, "the triangle's analytic cardinality");
        let mut inputs = vec![empty.clone(), empty];
        // Bind each descent level separately, then all levels. A prefix source must
        // survive every suspension and each leaf's temporary source expansion.
        for &slot in cycle.variable_slots() {
            let mut input = SlotSolution::empty(plan.variables().len());
            input.bindings[slot] = reference[0].bindings[slot];
            input.sources.push(reference[0].sources[0]);
            inputs.push(input);
        }
        inputs.push(reference[0].clone());
        let mut impossible = reference[0].clone();
        let slot = cycle.variable_slots()[0];
        impossible.bindings[slot] = reference[1].bindings[slot];
        inputs.push(impossible);
        let mut computed = SlotSolution::empty(plan.variables().len());
        computed
            .computed
            .push((slot, "<https://example.org/absent>".into()));
        inputs.push(computed);
        check_cuts(&full, &inputs);
        check_stop_cuts(&full, &inputs[..3]);
        for delta in [
            Delta::all(store.row_slots()),
            Delta { lo: 70, hi: 150 },
            Delta::all(0),
        ] {
            let indexes = DeltaIndexes::build(&store, [delta]).unwrap();
            for scan in [
                JoinScan::Uniform(Scan::Full),
                JoinScan::Uniform(Scan::Delta),
                JoinScan::Uniform(Scan::OldOnly),
                JoinScan::DeltaPosition(0),
                JoinScan::DeltaPosition(1),
                JoinScan::DeltaPosition(2),
            ] {
                check_cuts(
                    &LeapfrogRun {
                        scan,
                        delta,
                        indexes: &indexes,
                        ..full
                    },
                    &inputs,
                );
            }
        }
        let empty_store =
            RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
        let no_indexes = DeltaIndexes::build(&empty_store, [Delta::all(0)]).unwrap();
        assert_eq!(
            check_cuts(
                &LeapfrogRun {
                    rel: &empty_store,
                    delta: Delta::all(0),
                    indexes: &no_indexes,
                    ..full
                },
                &[SlotSolution::empty(plan.variables().len())]
            ),
            []
        );
    }

    #[test]
    fn cyclic_frames_keep_native_identities_and_recheck_source_before_resuming() {
        const P: u64 = 7;
        const Q: u64 = 19;
        const R: u64 = 3;
        const WIDE: u64 = (1 << 54) + 1;
        const GRAPH: u64 = 1 << 63;
        let dictionary = HostDictionary {
            surfaces: [
                (P, "<https://example.org/p>".to_owned()),
                (Q, "<https://example.org/q>".to_owned()),
                (R, "<https://example.org/r>".to_owned()),
                (GRAPH, "<https://example.org/graph>".to_owned()),
            ]
            .into_iter()
            .collect(),
            ..HostDictionary::default()
        };
        let mut store = RelationStore::<_, 4>::with_dictionary(dictionary);
        for row in [
            [0, P, WIDE, GRAPH],
            [WIDE, Q, u64::MAX, GRAPH],
            [u64::MAX, R, 0, GRAPH],
        ] {
            store.insert_ids(row).unwrap();
        }
        let atom = |subject, predicate, object| {
            ClauseAtom::quad(
                ClauseTerm::var(subject),
                ClauseTerm::iri(predicate),
                ClauseTerm::var(object),
                ClauseTerm::iri("https://example.org/graph"),
            )
        };
        let rule = DlClause::datalog(
            atom("a", "https://example.org/result", "c"),
            vec![
                atom("a", "https://example.org/p", "b"),
                atom("b", "https://example.org/q", "c"),
                atom("c", "https://example.org/r", "a"),
            ],
        );
        let plan = RulePlan::for_rule(&rule);
        let cycle = plan
            .join_groups()
            .iter()
            .find_map(|group| match group {
                JoinGroup::Leapfrog(cycle) => Some(cycle),
                JoinGroup::Binary(_) => None,
            })
            .unwrap();
        let delta = Delta::all(store.row_slots());
        let indexes = DeltaIndexes::build(&store, [delta]).unwrap();
        let run = LeapfrogRun {
            plan: &plan,
            cycle,
            scan: JoinScan::Uniform(Scan::Full),
            rel: &store,
            delta,
            indexes: &indexes,
        };
        let inputs = vec![SlotSolution::empty(plan.variables().len())];
        let resolves = store.interner().resolves.load(Ordering::Relaxed);
        let output = check_cuts(&run, &inputs);
        assert_eq!(output.len(), 1);
        assert_eq!(
            output[0]
                .sources
                .iter()
                .map(|source| source.terms)
                .collect::<Vec<_>>(),
            vec![
                [0, P, WIDE, GRAPH],
                [WIDE, Q, u64::MAX, GRAPH],
                [u64::MAX, R, 0, GRAPH]
            ]
        );
        assert_eq!(store.interner().resolves.load(Ordering::Relaxed), resolves);
        let mut frame = Frame::new(inputs);
        frame.advance(&run, &mut StepGovernor::new(0)).unwrap();
        assert!(!frame.is_complete());
        let work = frame.work.clone();
        let lookups = store.interner().lookups.load(Ordering::Relaxed);
        store.interner().lost.store(true, Ordering::Relaxed);
        assert_eq!(
            frame.advance(&run, &mut StepGovernor::new(0)),
            Err(SourceLost(99))
        );
        assert_eq!(
            frame.work, work,
            "source loss is checked ahead of trie work"
        );
        assert_eq!(store.interner().lookups.load(Ordering::Relaxed), lookups);
    }
}
