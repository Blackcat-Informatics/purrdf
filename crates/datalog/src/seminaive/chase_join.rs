// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Restricted chase access to the same native semi-naive body planner.

use super::{
    Arc, Arity, BTreeMap, Delta, DeltaIndexes, DictionaryError, JoinSnapshot, JoinStrategy,
    Ordering, RelationStore, RulePlan, SlotSolution, StepGovernor, StepPool, StopSignal,
    StorageError, StoreShape, TermId, TermInterner, join,
};
use crate::store::DeltaPreparation;
use purrdf_lex::allocation::{Admission, Memory};

/// The frozen native input of a positive chase pass. The indexed delta and
/// candidate pool are shared by all its body joins and kept on suspension.
pub(crate) struct ChaseJoinRound {
    meter_traversal: bool,
    delta: Delta,
    indexes: DeltaIndexes<TermId>,
    preparing: Option<DeltaPreparation<TermId>>,
    index_bytes: usize,
    pool: Arc<StepPool>,
}

pub(crate) enum ChaseJoinProgress {
    Complete,
    Stopped,
    Refused(u64),
}

pub(crate) struct ChaseJoinBody<const N: usize>(join::Frame<TermId, N>)
where
    Arity<N>: StoreShape<N>;

pub(crate) struct ChaseJoinSolutions<const N: usize>(std::vec::IntoIter<SlotSolution<TermId, N>>)
where
    Arity<N>: StoreShape<N>;

impl ChaseJoinRound {
    pub(crate) fn new<const N: usize>(store: &RelationStore<TermInterner, N>, lo: u64) -> Self
    where
        Arity<N>: StoreShape<N>,
    {
        let delta = Delta {
            lo,
            hi: store.row_slots(),
        };
        Self {
            meter_traversal: false,
            delta,
            indexes: DeltaIndexes::empty(),
            preparing: (lo != 0).then(|| DeltaPreparation::new(lo..delta.hi, true)),
            index_bytes: 0,
            pool: StepGovernor::new(0).pool,
        }
    }

    pub(crate) fn with_analysis_work(mut self) -> Self {
        self.meter_traversal = true;
        self
    }

    pub(crate) const fn index_bytes(&self) -> usize {
        self.index_bytes
    }

    pub(crate) fn prepare<const N: usize, A: Admission + ?Sized>(
        &mut self,
        store: &RelationStore<TermInterner, N>,
        allowance: u64,
        stop: Option<&dyn StopSignal>,
        memory: &mut Memory<'_, A>,
    ) -> Result<(u64, ChaseJoinProgress), StorageError>
    where
        Arity<N>: StoreShape<N>,
    {
        let Some(build) = &mut self.preparing else {
            return Ok((0, ChaseJoinProgress::Complete));
        };
        let mut progress = ChaseJoinProgress::Complete;
        let mut used = 0;
        let previous = memory.admitted_bytes();
        if build
            .resume(store, memory, |cost| {
                if crate::stop::is_stopped(stop) {
                    progress = ChaseJoinProgress::Stopped;
                    return false;
                }
                let cost = cost as u64;
                if cost > allowance - used {
                    progress = ChaseJoinProgress::Refused(cost);
                    return false;
                }
                used += cost;
                true
            })
            .map_err(|error| match error {
                DictionaryError::Storage(cause) => cause,
                DictionaryError::Source(never) => match never {},
            })?
        {
            let run = self
                .preparing
                .take()
                .expect("completed delta preparation")
                .finish();
            self.indexes.push_in(self.delta, run, memory)?;
        }
        self.index_bytes = previous
            .checked_sub(self.index_bytes)
            .and_then(|unrelated| memory.admitted_bytes().checked_sub(unrelated))
            .ok_or(StorageError::SizeOverflow)?;
        Ok((used, progress))
    }

    pub(crate) fn body<const N: usize>(
        &self,
        plan: &RulePlan<N>,
        rel: &RelationStore<TermInterner, N>,
    ) -> ChaseJoinBody<N>
    where
        Arity<N>: StoreShape<N>,
    {
        let snapshot = JoinSnapshot {
            rel,
            delta: self.delta,
            indexes: &self.indexes,
            seed: None,
        };
        match join::Frame::new(plan, snapshot, JoinStrategy::Planned, None) {
            Ok(frame) => ChaseJoinBody(frame),
            Err(never) => match never {},
        }
    }

    /// Return the completed candidate reservations, excluding a refused
    /// reservation whose candidate is still pending on the native cursor.
    pub(crate) fn advance<const N: usize>(
        &self,
        body: &mut ChaseJoinBody<N>,
        plan: &RulePlan<N>,
        rel: &RelationStore<TermInterner, N>,
        allowance: u64,
        stop: Option<&dyn StopSignal>,
    ) -> (u64, ChaseJoinProgress)
    where
        Arity<N>: StoreShape<N>,
    {
        self.pool.used.store(0, Ordering::Relaxed);
        self.pool.refused.store(false, Ordering::Relaxed);
        self.pool.stopped.store(false, Ordering::Relaxed);
        let mut governor = StepGovernor {
            allowance,
            consumed: 0,
            meter_traversal: self.meter_traversal,
            // Chase firing proofs ground the authored atoms from the exact
            // substitution. Native source row addresses are never consumed.
            capture_sources: false,
            #[cfg(test)]
            row_visits: 0,
            pool: Arc::clone(&self.pool),
            stop,
        };
        let snapshot = JoinSnapshot {
            rel,
            delta: self.delta,
            indexes: &self.indexes,
            seed: None,
        };
        if let Err(never) = body.0.advance(plan, snapshot, &mut governor) {
            match never {}
        }
        let progress = if body.0.is_complete() {
            ChaseJoinProgress::Complete
        } else if self.pool.stopped.load(Ordering::Relaxed) {
            ChaseJoinProgress::Stopped
        } else {
            ChaseJoinProgress::Refused(1)
        };
        (self.pool.used.load(Ordering::Relaxed), progress)
    }
}

impl<const N: usize> ChaseJoinBody<N>
where
    Arity<N>: StoreShape<N>,
{
    pub(crate) fn into_solutions(self) -> ChaseJoinSolutions<N> {
        ChaseJoinSolutions(self.0.into_output().into_iter())
    }
}

impl<const N: usize> ChaseJoinSolutions<N>
where
    Arity<N>: StoreShape<N>,
{
    pub(crate) fn is_empty(&self) -> bool {
        self.0.len() == 0
    }

    pub(crate) fn front_id(&self, slot: usize) -> TermId {
        self.0
            .as_slice()
            .first()
            .and_then(|row| row.get(slot))
            .expect("a range-restricted head or premise reads a bound slot on the native front row")
    }

    pub(crate) fn skip_front(&mut self) {
        self.0
            .next()
            .expect("the native front solution was just observed");
    }

    pub(crate) fn into_column(
        self,
        slot: usize,
    ) -> impl ExactSizeIterator<Item = Result<TermId, StorageError>> {
        self.0
            .map(move |solution| solution.get(slot).ok_or(StorageError::SizeOverflow))
    }

    /// Project exact identities without materializing another row per match.
    pub(crate) fn into_rows(
        self,
        slots: &[usize],
    ) -> impl Iterator<Item = impl ExactSizeIterator<Item = Result<TermId, StorageError>> + '_> + '_
    {
        self.0.map(move |solution| {
            slots
                .iter()
                .map(move |&slot| solution.get(slot).ok_or(StorageError::SizeOverflow))
        })
    }

    /// Resolve only a final match, not every intermediate join extension.
    pub(crate) fn next(
        &mut self,
        plan: &RulePlan<N>,
        rel: &RelationStore<TermInterner, N>,
    ) -> Option<BTreeMap<String, String>> {
        let solution = self.0.next()?;
        let interner = rel.interner();
        Some(
            plan.variables()
                .iter()
                .enumerate()
                .filter_map(|(slot, name)| {
                    solution
                        .get(slot)
                        .map(|id| (name.clone(), interner.resolve(id).to_owned()))
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use purrdf_lex::allocation::Ceiling;

    #[test]
    fn a_partial_chase_delta_reserves_on_the_supplied_account() {
        let mut store = RelationStore::new();
        store
            .insert(
                "<https://example.org/a>",
                "<https://example.org/p>",
                "<https://example.org/o>",
                "",
            )
            .unwrap();
        let lo = store.row_slots();
        store
            .insert(
                "<https://example.org/b>",
                "<https://example.org/p>",
                "<https://example.org/o>",
                "",
            )
            .unwrap();
        let mut account = Ceiling(0);
        let mut memory = Memory::new(&mut account);
        let mut refused = ChaseJoinRound::new(&store, lo);
        assert!(matches!(
            refused.prepare(&store, u64::MAX, None, &mut memory),
            Err(StorageError::AdmissionFailed),
        ));
        assert_eq!(memory.admitted_bytes(), 0);
        drop(refused);

        memory.admission_mut().0 = usize::MAX;
        let mut admitted = ChaseJoinRound::new(&store, lo);
        assert!(matches!(
            admitted.prepare(&store, u64::MAX, None, &mut memory),
            Ok((_, ChaseJoinProgress::Complete)),
        ));
        let bytes = admitted.index_bytes();
        assert!(bytes > 0);
        assert_eq!(memory.admitted_bytes(), bytes);
        drop(admitted);
        memory.release_bytes(bytes).unwrap();
    }
}
