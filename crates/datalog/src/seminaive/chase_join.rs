// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Restricted chase access to the same native semi-naive body planner.

#[cfg(test)]
use super::BTreeMap;
use super::{
    Arity, Delta, DeltaIndexes, DictionaryError, JoinSnapshot, JoinStrategy, Ordering,
    RelationStore, RulePlan, SlotSolution, StepGovernor, StepPool, StepPoolOwner, StopSignal,
    StorageError, StoreShape, TermId, TermInterner, join,
};
use crate::allocation::JoinMemory;
use crate::store::{DeltaPreparation, ObjectGrant};
use purrdf_lex::allocation::{Admission, Memory};

/// The frozen native input of a positive chase pass. The indexed delta and
/// cursor coordinates are retained across all its body joins.
pub(crate) struct ChaseJoinRound {
    meter_traversal: bool,
    index_grant: ObjectGrant,
    delta: Delta,
    indexes: DeltaIndexes<TermId>,
    preparing: Option<DeltaPreparation<TermId>>,
    index_bytes: usize,
}

pub(crate) enum ChaseJoinProgress {
    Complete,
    Stopped,
    Refused(u64),
}

pub(crate) struct ChaseJoinBody<const N: usize>(join::Frame<TermId, N>)
where
    Arity<N>: StoreShape<N>;

pub(crate) struct ChaseJoinSolutions<const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    rows: std::vec::IntoIter<SlotSolution<TermId, N>>,
    capacity: usize,
}

fn native_error(error: &DictionaryError<core::convert::Infallible>) -> StorageError {
    match *error {
        DictionaryError::Storage(cause) => cause,
        DictionaryError::Source(never) => match never {},
    }
}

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
            index_grant: ObjectGrant::Resident,
            delta,
            indexes: DeltaIndexes::empty(),
            preparing: (lo != 0).then(|| DeltaPreparation::new(lo..delta.hi, true)),
            index_bytes: 0,
        }
    }

    pub(crate) const fn with_source_index_ownership(mut self, owned: bool) -> Self {
        self.index_grant = if owned {
            ObjectGrant::Model
        } else {
            ObjectGrant::Resident
        };
        self
    }

    pub(crate) fn with_owned_proof(mut self) -> Self {
        self.meter_traversal = true;
        self.index_grant = ObjectGrant::Proof;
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
            .map_err(|error| native_error(&error))?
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

    pub(crate) fn body<const N: usize, A: Admission + ?Sized>(
        &self,
        plan: &RulePlan<N>,
        rel: &RelationStore<TermInterner, N>,
        memory: &mut Memory<'_, A>,
    ) -> Result<ChaseJoinBody<N>, StorageError>
    where
        Arity<N>: StoreShape<N>,
    {
        let snapshot = JoinSnapshot {
            rel,
            delta: self.delta,
            indexes: &self.indexes,
            seed: None,
        };
        JoinMemory::with_original(memory, |storage| {
            join::Frame::new_in(plan, snapshot, JoinStrategy::Planned, None, storage)
                .map(ChaseJoinBody)
                .map_err(|error| native_error(&error))
        })
    }

    /// Return the completed candidate reservations, excluding a refused
    /// reservation whose candidate is still pending on the native cursor.
    /// Only logical stop and work refusal retain a resumable body. The
    /// owner destroys the body and retires its grant on a hard storage error.
    pub(crate) fn advance<const N: usize, A: Admission + ?Sized>(
        &self,
        body: &mut ChaseJoinBody<N>,
        plan: &RulePlan<N>,
        rel: &RelationStore<TermInterner, N>,
        allowance: u64,
        stop: Option<&dyn StopSignal>,
        memory: &mut Memory<'_, A>,
    ) -> Result<(u64, ChaseJoinProgress), StorageError>
    where
        Arity<N>: StoreShape<N>,
    {
        let pool = StepPool::default();
        let mut governor = StepGovernor {
            allowance,
            consumed: 0,
            meter_traversal: self.meter_traversal,
            // Chase firing proofs ground the authored atoms from the exact
            // substitution. Native source row addresses are never consumed.
            capture_sources: false,
            // A chase plan names no restatement.
            keep_restatements: true,
            #[cfg(test)]
            row_visits: 0,
            pool: StepPoolOwner::Borrowed(&pool),
            stop,
        };
        let snapshot = JoinSnapshot {
            rel,
            delta: self.delta,
            indexes: &self.indexes,
            seed: None,
        };
        JoinMemory::with_original_source(memory, self.index_grant, |storage| {
            body.0
                .advance_in(plan, snapshot, &mut governor, storage)
                .map_err(|error| native_error(&error))
        })?;
        let progress = if body.0.is_complete() {
            ChaseJoinProgress::Complete
        } else if pool.stopped.load(Ordering::Relaxed) {
            ChaseJoinProgress::Stopped
        } else {
            ChaseJoinProgress::Refused(1)
        };
        Ok((pool.used.load(Ordering::Relaxed), progress))
    }
}

impl<const N: usize> ChaseJoinBody<N>
where
    Arity<N>: StoreShape<N>,
{
    pub(crate) fn into_solutions<A: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, A>,
    ) -> Result<ChaseJoinSolutions<N>, StorageError> {
        let rows = JoinMemory::with_original(memory, |storage| self.0.into_output_in(storage))?;
        Ok(ChaseJoinSolutions {
            capacity: rows.capacity(),
            rows: rows.into_iter(),
        })
    }
}

impl<const N: usize> ChaseJoinSolutions<N>
where
    Arity<N>: StoreShape<N>,
{
    pub(crate) fn is_empty(&self) -> bool {
        self.rows.len() == 0
    }

    pub(crate) fn front_id(&self, slot: usize) -> TermId {
        self.rows
            .as_slice()
            .first()
            .and_then(|row| row.get(slot))
            .expect("a range-restricted head or premise reads a bound slot on the native front row")
    }

    pub(crate) fn skip_front<A: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        let row = self
            .rows
            .next()
            .expect("the native front solution was just observed");
        let bytes = row.owned_payload_bytes();
        drop(row);
        memory.release_bytes(bytes)
    }

    pub(crate) fn column(
        &self,
        slot: usize,
    ) -> impl ExactSizeIterator<Item = Result<TermId, StorageError>> + '_ {
        self.rows
            .as_slice()
            .iter()
            .map(move |solution| solution.get(slot).ok_or(StorageError::SizeOverflow))
    }

    /// Project exact identities without materializing another row per match.
    pub(crate) fn rows<'a>(
        &'a self,
        slots: &'a [usize],
    ) -> impl Iterator<Item = impl ExactSizeIterator<Item = Result<TermId, StorageError>> + 'a> + 'a
    {
        self.rows.as_slice().iter().map(move |solution| {
            slots
                .iter()
                .map(move |&slot| solution.get(slot).ok_or(StorageError::SizeOverflow))
        })
    }

    /// Resolve only a final match, not every intermediate join extension.
    #[cfg(test)]
    pub(crate) fn next<A: Admission + ?Sized>(
        &mut self,
        plan: &RulePlan<N>,
        rel: &RelationStore<TermInterner, N>,
        memory: &mut Memory<'_, A>,
    ) -> Result<Option<BTreeMap<String, String>>, StorageError> {
        let Some(solution) = self.rows.as_slice().first() else {
            return Ok(None);
        };
        let interner = rel.interner();
        let binding = plan
            .variables()
            .iter()
            .enumerate()
            .filter_map(|(slot, name)| {
                solution
                    .get(slot)
                    .map(|id| (name.clone(), interner.resolve(id).to_owned()))
            })
            .collect();
        self.skip_front(memory)?;
        Ok(Some(binding))
    }

    pub(crate) fn release<A: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        let bytes = self.capacity * size_of::<SlotSolution<TermId, N>>()
            + self
                .rows
                .as_slice()
                .iter()
                .map(SlotSolution::owned_payload_bytes)
                .sum::<usize>();
        drop(self);
        memory.release_bytes(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clause::{ClauseAtom, ClauseTerm, DlClause};
    use crate::dictionary::DictionaryTerm;
    use core::cell::Cell;
    use purrdf_lex::allocation::{Ceiling, OwnedAdmission};

    #[test]
    fn original_join_grant_refuses_row_growth_at_a_resume_cut() {
        struct Grant<'a> {
            limit: &'a Cell<usize>,
            live: &'a Cell<usize>,
        }

        impl Admission for Grant<'_> {
            fn resize(&mut self, bytes: usize) -> Result<(), StorageError> {
                if bytes > self.limit.get() {
                    return Err(StorageError::AdmissionFailed);
                }
                self.live.set(bytes);
                Ok(())
            }
        }

        let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
        let predicate = "<https://example.org/input>";
        for index in 0..8 {
            input
                .insert_terms(
                    [
                        format!("<https://example.org/s{index}>").as_str(),
                        predicate,
                        "<https://example.org/o>",
                    ]
                    .map(DictionaryTerm::Surface),
                )
                .unwrap();
        }
        let atom = |predicate| {
            ClauseAtom::triple(
                ClauseTerm::var("s"),
                ClauseTerm::iri(predicate),
                ClauseTerm::var("o"),
            )
        };
        let rule = DlClause::datalog(
            atom("https://example.org/output"),
            vec![atom("https://example.org/input")],
        );
        let plan = RulePlan::for_rule(&rule);
        let round = ChaseJoinRound::new(&input, 0);
        let live = Cell::new(0);
        let limit = Cell::new(usize::MAX);
        for allow_growth in [false, true] {
            let mut owner = OwnedAdmission::new(Grant {
                limit: &limit,
                live: &live,
            });
            let mut memory = Memory::new(&mut owner);
            let mut body = round.body(&plan, &input, &mut memory).unwrap();
            let first =
                purrdf_lex::allocation::growth_capacity::<SlotSolution<TermId, 3>>(0, 1).unwrap();
            let (used, progress) = round
                .advance(&mut body, &plan, &input, first as u64, None, &mut memory)
                .unwrap();
            assert_eq!(used, first as u64);
            assert!(matches!(progress, ChaseJoinProgress::Refused(1)));
            assert!(live.get() >= first * size_of::<SlotSolution<TermId, 3>>());
            if allow_growth {
                let (used, progress) = round
                    .advance(&mut body, &plan, &input, u64::MAX, None, &mut memory)
                    .unwrap();
                assert_eq!(used + first as u64, 8);
                assert!(matches!(progress, ChaseJoinProgress::Complete));
                let mut solutions = body.into_solutions(&mut memory).unwrap();
                assert_eq!(solutions.column(0).len(), 8);
                while !solutions.is_empty() {
                    solutions.skip_front(&mut memory).unwrap();
                }
                assert!(live.get() >= 8 * size_of::<SlotSolution<TermId, 3>>());
                solutions.release(&mut memory).unwrap();
                assert_eq!(live.get(), 0);
            } else {
                limit.set(live.get());
                assert!(matches!(
                    round.advance(&mut body, &plan, &input, u64::MAX, None, &mut memory),
                    Err(StorageError::AdmissionFailed)
                ));
                drop(body);
            }
            drop(owner);
            assert_eq!(live.get(), 0);
            limit.set(usize::MAX);
        }
    }

    #[test]
    fn wide_leapfrog_body_retires_run_scratch_and_transfers_original_slots() {
        let variables = ["a", "b", "c", "d", "e", "f", "g", "h", "i"];
        let surfaces = variables.map(|name| format!("<https://example.org/{name}>"));
        let links = [
            (0, 1),
            (1, 2),
            (2, 0),
            (2, 3),
            (3, 4),
            (4, 5),
            (5, 6),
            (6, 7),
            (7, 8),
        ];
        let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
        let mut atoms = Vec::new();
        for (index, (left, right)) in links.into_iter().enumerate() {
            let predicate = format!("https://example.org/link{index}");
            let surface = format!("<{predicate}>");
            input
                .insert_terms(
                    [surfaces[left].as_str(), &surface, surfaces[right].as_str()]
                        .map(DictionaryTerm::Surface),
                )
                .unwrap();
            atoms.push(ClauseAtom::triple(
                ClauseTerm::var(variables[left]),
                ClauseTerm::iri(&predicate),
                ClauseTerm::var(variables[right]),
            ));
        }
        // One sealed batch plus a tail exercises both original ordered runs.
        for i in 0..70 {
            input
                .insert_terms(
                    [
                        format!("<https://example.org/other{i}>").as_str(),
                        "<https://example.org/link0>",
                        &surfaces[1],
                    ]
                    .map(DictionaryTerm::Surface),
                )
                .unwrap();
        }
        let clause = DlClause::datalog(
            ClauseAtom::triple(
                ClauseTerm::var("a"),
                ClauseTerm::iri("https://example.org/result"),
                ClauseTerm::var("i"),
            ),
            atoms,
        );
        let plan = RulePlan::for_rule(&clause);
        assert!(plan.has_cyclic_subplan());
        let round = ChaseJoinRound::new(&input, 0);
        let mut account = Ceiling(usize::MAX);
        let mut memory = Memory::new(&mut account);
        let mut body = round.body(&plan, &input, &mut memory).unwrap();
        let (_, progress) = round
            .advance(&mut body, &plan, &input, u64::MAX, None, &mut memory)
            .unwrap();
        assert!(matches!(progress, ChaseJoinProgress::Complete));
        let mut solutions = body.into_solutions(&mut memory).unwrap();
        assert_eq!(solutions.column(0).len(), 1);
        for (slot, name) in plan.variables().iter().enumerate() {
            assert_eq!(
                input.interner().resolve(solutions.front_id(slot)),
                format!("<https://example.org/{name}>")
            );
        }
        let array_bytes = solutions.capacity * size_of::<SlotSolution<TermId, 3>>();
        assert_eq!(
            memory.admitted_bytes(),
            array_bytes + variables.len() * size_of::<Option<TermId>>()
        );
        solutions.skip_front(&mut memory).unwrap();
        assert_eq!(memory.admitted_bytes(), array_bytes);
        solutions.release(&mut memory).unwrap();
        assert_eq!(memory.admitted_bytes(), 0);
    }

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
