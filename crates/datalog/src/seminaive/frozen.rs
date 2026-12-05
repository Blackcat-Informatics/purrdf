// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact positive closure and existential probing over frozen native identities.

use super::{
    ArgShape, Arity, BudgetResource, Delta, EvalError, EvalOptions, Evaluation, FixpointState,
    GroupArg, GroupOuter, GroupProbe, JoinStrategy, NegationRuntime, NoGuards, RelationStore,
    RoundExecution, RuleEntry, RuleRuntime, StepGovernor, StepPool, StepPoolOwner, StopSignal,
    StoreShape, StratumRun, TermDictionary, TermIdentity, factors, is_stopped, negation, stratum,
};
use crate::allocation::JoinMemory;
use crate::clause::{DlClause, ReadSource};
use crate::dictionary::try_map_row;
use crate::plan::{RulePlan, plan_work};
use crate::store::{DeltaRun, PartitionPosition};
use purrdf_lex::allocation::{Admission, Memory, StorageError};
use purrdf_lex::control::Progress;
use purrdf_lex::walk::try_sort_unstable_by;
use std::sync::atomic::Ordering;

/// Compiled implications borrow the validated positive clauses. Their least
/// model needs one pass family and no negative strata or copied syntax.
#[derive(Debug)]
pub(crate) struct FrozenProgram<'p, const N: usize>(Vec<FrozenRule<'p, N>>)
where
    Arity<N>: StoreShape<N>;

#[derive(Debug)]
struct FrozenRule<'p, const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    index: usize,
    rule: &'p DlClause<N>,
    plan: RulePlan<N>,
    runtime: RuleRuntime<N>,
}

impl<'p, const N: usize> FrozenProgram<'p, N>
where
    Arity<N>: StoreShape<N>,
{
    // Joint admission already validated the full positive, range-restricted
    // fragment, so the witness-free subset needs no second validation pass.
    pub(crate) fn compile<A: Admission + ?Sized>(
        program: &'p [DlClause<N>],
        memory: &mut Memory<'_, A>,
    ) -> Result<Self, StorageError> {
        memory.scope(|memory| {
            let mut rules = Vec::new();
            for (index, rule) in program.iter().enumerate() {
                plan_work(memory, 1)?;
                if !rule.existentials().is_empty() {
                    continue;
                }
                let (plan, runtime) =
                    RulePlan::for_rule_and(rule, memory, |plan, slots, memory| {
                        let head = memory.try_map(rule.head_atoms(), |atom, memory| {
                            try_map_row(atom.terms(), |term| {
                                if let Some(name) = term.variable() {
                                    Ok::<_, StorageError>(ArgShape::Slot(slots.slot(name, memory)?))
                                } else {
                                    use crate::clause::ClauseTerm;
                                    let bytes = match term {
                                        ClauseTerm::Iri(text) | ClauseTerm::Literal(text) => {
                                            text.len()
                                        }
                                        _ => 0,
                                    };
                                    plan_work(memory, bytes.saturating_add(1))?;
                                    let surface = term
                                        .surface_in(memory)?
                                        .expect("a non-variable head term has a lexical surface");
                                    Ok(ArgShape::Const(surface))
                                }
                            })
                        })?;
                        let mut runtime = RuleRuntime {
                            factors: Vec::new(),
                            head,
                            negated: Vec::new(),
                            guards: Vec::new(),
                            negations: Vec::new(),
                        };
                        runtime.factors = factors::certify_in(&plan, &runtime, memory)?;
                        Ok((plan, runtime))
                    })?;
                memory.push(
                    &mut rules,
                    FrozenRule {
                        index,
                        rule,
                        plan,
                        runtime,
                    },
                )?;
            }
            Ok(Self(rules))
        })
    }

    pub(super) fn entries(
        &self,
        delta: Delta,
        first_round: bool,
    ) -> impl Iterator<Item = RuleEntry<'_, N>> {
        self.0.iter().filter_map(move |entry| {
            (first_round || !entry.plan.positive().is_empty()).then_some(RuleEntry {
                index: entry.index,
                rule: entry.rule,
                plan: &entry.plan,
                runtime: &entry.runtime,
                delta,
            })
        })
    }
    pub(super) fn entry(&self, index: usize, delta: Delta) -> RuleEntry<'_, N> {
        let entry = &self.0[index];
        RuleEntry {
            index: entry.index,
            rule: entry.rule,
            plan: &entry.plan,
            runtime: &entry.runtime,
            delta,
        }
    }
}

/// Reverse read index for exact, positive frozen implications. Any delta
/// derivation must use at least one newly admitted positive premise.
#[derive(Debug)]
pub(crate) struct FrozenReaders<I: TermIdentity> {
    exact: Vec<(I, usize)>,
    open: Vec<usize>,
    active: usize,
}

impl<I: TermIdentity> FrozenReaders<I> {
    /// Compile once per immutable proof program, not once per premise model.
    pub(crate) fn new<A: Admission + ?Sized, C: Progress + ?Sized, const N: usize>(
        exe: &FrozenProgram<'_, N>,
        mut constant_id: impl FnMut(&str, &mut C) -> Result<I, C::Error>,
        memory: &mut Memory<'_, A>,
        control: &mut C,
    ) -> Result<Self, C::Error>
    where
        Arity<N>: StoreShape<N>,
        C::Error: From<StorageError>,
    {
        let mut exact = Vec::new();
        let mut open = Vec::new();
        let mut active = 0;
        for (index, entry) in exe.0.iter().enumerate() {
            control.charge(1)?;
            let plan = &entry.plan;
            if plan.positive().is_empty() {
                continue;
            }
            active += 1;
            let predicates = plan
                .operators()
                .iter()
                .map(|op| op.shape().predicate().constant());
            let start = exact.len();
            for predicate in predicates {
                control.charge(1)?;
                if let Some(surface) = predicate {
                    memory.push(&mut exact, (constant_id(surface, control)?, index))?;
                } else {
                    // A variable predicate can read any new partition. Do not
                    // also retain redundant fixed subscriptions for this rule.
                    exact.truncate(start);
                    memory.push(&mut open, index)?;
                    break;
                }
            }
        }
        try_sort_unstable_by(&mut exact, |left, right| {
            control.charge(1)?;
            Ok::<_, C::Error>(left.cmp(right))
        })?;
        control.charge(exact.len() as u64)?;
        exact.dedup();
        Ok(Self {
            exact,
            open,
            active,
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.active == 0
    }

    /// Read the admitted delta partitions and restore authored rule order.
    /// Separate graph partitions may report the same predicate more than once.
    /// When the worklist reaches the original pass size, keep the original pass.
    pub(super) fn select<D: TermDictionary<Id = I>, A: Admission + ?Sized, const N: usize>(
        &self,
        state: &mut FixpointState<D, N>,
        delta: &DeltaRun<I>,
        stop: Option<&dyn StopSignal>,
        memory: &mut Memory<'_, A>,
    ) -> Result<Option<Vec<usize>>, EvalError<D::Error>>
    where
        Arity<N>: StoreShape<N>,
    {
        let max_fixed = self.active - self.open.len();
        if self.exact.is_empty() || max_fixed == 0 {
            return Ok(None);
        }
        governed_setup(state, stop, |rel, charge| {
            memory.try_scope(|memory| {
                let mut selected = Vec::new();
                let mut has_delta = false;
                let mut position = PartitionPosition::new(rel, [None; N]);
                while let Some(partition) =
                    position.next_with_charge(rel, Some(delta), || charge(1))?
                {
                    has_delta = true;
                    let predicate = partition.predicate();
                    if !delta.first_for_predicate(rel, partition) {
                        continue;
                    }
                    // Charge the comparison bound of the two indexed probes,
                    // independent of the compiler's partition-point implementation.
                    let search_bound = self.exact.len().bit_width();
                    charge(2 * search_bound as usize)?;
                    let lo = self.exact.partition_point(|&(key, _)| key < predicate);
                    let hi = self.exact[lo..].partition_point(|&(key, _)| key == predicate) + lo;
                    // A single posting list contains no duplicate rule ordinals.
                    // Several lists may repeat a rule, so don't use their raw sum.
                    if hi - lo == max_fixed {
                        memory.release_vec(selected)?;
                        return Ok(None);
                    }
                    for &(_, index) in &self.exact[lo..hi] {
                        charge(1)?;
                        memory.push(&mut selected, index)?;
                    }
                }
                if has_delta {
                    charge(self.open.len())?;
                    memory.extend(&mut selected, self.open.iter().copied())?;
                }
                try_sort_unstable_by(&mut selected, |left, right| {
                    charge(1)?;
                    Ok::<_, EvalError<D::Error>>(left.cmp(right))
                })?;
                charge(selected.len())?;
                selected.dedup();
                if selected.len() == self.active {
                    memory.release_vec(selected)?;
                    return Ok(None);
                }
                Ok::<_, EvalError<D::Error>>(Some(selected))
            })
        })
    }
}

/// Account setup work in the same native allowance as delta preparation and execution.
pub(super) fn governed_setup<D: TermDictionary, T, const N: usize>(
    state: &mut FixpointState<D, N>,
    stop: Option<&dyn StopSignal>,
    prepare: impl FnOnce(
        &RelationStore<D, N>,
        &mut dyn FnMut(usize) -> Result<(), EvalError<D::Error>>,
    ) -> Result<T, EvalError<D::Error>>,
) -> Result<T, EvalError<D::Error>>
where
    Arity<N>: StoreShape<N>,
{
    let allowance = state.allowance();
    let mut remaining = allowance;
    let mut report = state.report();
    let result = prepare(&state.rel, &mut |cost| {
        if is_stopped(stop) {
            return Err(EvalError::Stopped { report });
        }
        let cost = cost as u64;
        if cost > remaining {
            return Err(EvalError::BudgetExhausted {
                resource: BudgetResource::JoinSteps,
                report,
            });
        }
        remaining -= cost;
        report.join_steps += cost;
        Ok(())
    });
    state.join_steps += allowance - remaining;
    result
}

pub(crate) fn frozen_closure_in<D: TermDictionary, A: Admission + ?Sized, const N: usize>(
    exe: &FrozenProgram<'_, N>,
    readers: &FrozenReaders<D::Id>,
    edb: RelationStore<D, N>,
    allowance: u64,
    stop: Option<&dyn StopSignal>,
    memory: &mut Memory<'_, A>,
) -> Result<Evaluation<D, N>, EvalError<D::Error>>
where
    Arity<N>: StoreShape<N>,
{
    let options = EvalOptions::default().with_max_join_steps(allowance);
    let mut state = FixpointState::seeded(edb, options);
    // A positive implication needs only the saturated set. Native proof
    // sidecars and heights would be thrown away when its model is reused.
    state.native = None;
    state.omit_heights = true;
    let run = StratumRun {
        stop,
        guards: &NoGuards,
        execution: RoundExecution::Sequential,
        strategy: JoinStrategy::Planned,
    };
    stratum::Frame::new_frozen(exe, readers, &state)
        .advance_in_memory(&mut state, run, &mut None, memory)?;
    Ok(state.finish())
}

/// The same existential query used by the conjunction decision kernel, with
/// its universal arguments pinned to the exact frozen consumer substitution.
pub(crate) struct FrozenHead<const N: usize>(NegationRuntime<N>)
where
    Arity<N>: StoreShape<N>;

pub(crate) enum FrozenDecision {
    Complete(bool),
    Stopped,
    Refused,
}

impl<const N: usize> FrozenHead<N>
where
    Arity<N>: StoreShape<N>,
{
    pub(crate) fn new<A: Admission + ?Sized>(
        clause: &DlClause<N>,
        rule: usize,
        outer_names: &[&str],
        memory: &mut Memory<'_, A>,
    ) -> Result<Self, StorageError> {
        let mut atoms = Vec::new();
        let mut sources = Vec::new();
        for atom in clause.head_atoms() {
            let args = try_map_row(atom.terms(), |term| {
                if let Some(name) = term.variable() {
                    if let Some(slot) = clause.existentials().iter().position(|value| value == name)
                    {
                        Ok(GroupArg::Local(slot))
                    } else {
                        outer_names
                            .binary_search(&name)
                            .map(GroupArg::Outer)
                            .map_err(|_| StorageError::SizeOverflow)
                    }
                } else {
                    let surface = term.surface_in(memory)?.ok_or(StorageError::SizeOverflow)?;
                    Ok(GroupArg::Const(surface))
                }
            })?;
            memory.push(&mut atoms, args)?;
            memory.push(&mut sources, ReadSource::Evaluation)?;
        }
        Ok(Self(NegationRuntime {
            index: rule,
            atoms,
            sources,
            guards: Vec::new(),
            locals: clause.existentials().len(),
        }))
    }

    /// On incompletion the caller receives work but no Boolean decision.
    pub(crate) fn probe<D: TermDictionary, A: Admission + ?Sized>(
        &self,
        clause: &DlClause<N>,
        rel: &RelationStore<D, N>,
        terms: &[D::Id],
        allowance: u64,
        stop: Option<&dyn StopSignal>,
        memory: &mut Memory<'_, A>,
    ) -> Result<(u64, FrozenDecision), EvalError<D::Error>> {
        let probe = GroupProbe {
            solution: GroupOuter::Frozen(terms),
            rel,
            guards: &NoGuards,
            rule: self.0.index,
            clause,
        };
        let pool = StepPool::default();
        let mut governor =
            StepGovernor::with_pool(allowance, StepPoolOwner::Borrowed(&pool)).with_stop(stop);
        let status = memory.try_scope(|memory| {
            JoinMemory::with_original(memory, |storage| {
                let mut frame = negation::Frame::new(false);
                frame.advance_in(&self.0, probe, &mut governor, &mut None, storage)?;
                if frame.is_complete() {
                    return Ok::<_, EvalError<D::Error>>(FrozenDecision::Complete(
                        frame.outcome().0,
                    ));
                }
                frame.release_scratch(storage)?;
                Ok(if pool.stopped.load(Ordering::Relaxed) {
                    FrozenDecision::Stopped
                } else {
                    FrozenDecision::Refused
                })
            })
        })?;
        Ok((pool.used.load(Ordering::Relaxed), status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clause::{ClauseAtom, ClauseTerm, HeadDisjunct};
    use crate::seminaive::{RoundControl, RoundSnapshot, compile, evaluate};
    use crate::store::TermInterner;
    use purrdf_lex::allocation::{Ceiling, Resident};

    #[test]
    fn frozen_head_refunds_scratch_on_match_and_undecided_search() {
        let p = "https://example.org/p";
        let q = "https://example.org/q";
        let x = "<https://example.org/x>";
        let bad = "<https://example.org/bad>";
        let good = "<https://example.org/good>";
        let quad = |s, predicate, o| {
            ClauseAtom::positive(ClauseTerm::var(s), predicate, ClauseTerm::var(o))
        };
        let clause = DlClause::new(
            vec![HeadDisjunct::new(vec![
                quad("x", p, "e"),
                quad("e", q, "e"),
            ])],
            vec!["e".into()],
            vec![ClauseAtom::positive(
                ClauseTerm::var("x"),
                p,
                ClauseTerm::iri("https://example.org/source"),
            )],
        );
        let mut rel = RelationStore::new();
        for (subject, predicate, object) in
            [(x, p, bad), (x, p, good), (bad, q, good), (good, q, good)]
        {
            rel.insert(subject, &format!("<{predicate}>"), object, "")
                .unwrap();
        }
        let ids = [rel.term_id(x).unwrap()];
        let mut setup = Resident;
        let head = FrozenHead::new(&clause, 0, &["x"], &mut Memory::new(&mut setup)).unwrap();
        let mut cap = Ceiling(0);
        let mut memory = Memory::new(&mut cap);
        assert!(matches!(
            head.probe(&clause, &rel, &ids, u64::MAX, None, &mut memory),
            Err(EvalError::Storage(StorageError::AdmissionFailed))
        ));
        assert_eq!(memory.admitted_bytes(), 0);
        memory.admission_mut().0 = usize::MAX;
        let (work, decision) = head
            .probe(&clause, &rel, &ids, u64::MAX, None, &mut memory)
            .unwrap();
        assert!(matches!(decision, FrozenDecision::Complete(true)));
        assert_eq!(memory.admitted_bytes(), 0);
        assert!(work > 2);
        let (spent, decision) = head
            .probe(&clause, &rel, &ids, work - 1, None, &mut memory)
            .unwrap();
        assert_eq!(spent, work - 1);
        assert!(matches!(decision, FrozenDecision::Refused));
        assert_eq!(
            memory.admitted_bytes(),
            0,
            "incomplete proof scratch must die"
        );
    }

    #[test]
    fn frozen_positive_round_retires_row_scratch_before_publication() {
        use crate::seminaive::round;

        let input_predicate = "https://example.org/input";
        let result_predicate = "https://example.org/result";
        let object = "https://example.org/object";
        let atom = |predicate| {
            ClauseAtom::positive(ClauseTerm::var("s"), predicate, ClauseTerm::iri(object))
        };
        let rules = [DlClause::datalog(
            atom(result_predicate),
            vec![atom(input_predicate)],
        )];
        let insert = |store: &mut RelationStore, i, predicate, memory: &mut Memory<'_, Ceiling>| {
            let subject = format!("<https://example.org/s{i}>");
            let predicate = format!("<{predicate}>");
            let object = format!("<{object}>");
            store
                .insert_terms_in(
                    [subject.as_str(), &predicate, &object, ""]
                        .map(crate::dictionary::DictionaryTerm::Surface),
                    memory,
                )
                .map_err(EvalError::from_dictionary)
        };
        let seeded = |memory: &mut Memory<'_, Ceiling>| -> Result<RelationStore, EvalError> {
            let mut store = RelationStore::new();
            // Mint IDs in reverse lexical order, so publication cannot use
            // either insertion order or the raw native identities.
            for i in (0..8).rev() {
                insert(&mut store, i, input_predicate, memory)?;
            }
            Ok(store)
        };
        let mut setup = Resident;
        let exe = FrozenProgram::compile(&rules, &mut Memory::new(&mut setup)).unwrap();
        let drive = |allowance| round::Drive {
            execution: RoundExecution::Sequential,
            strategy: JoinStrategy::Planned,
            allowance,
            control: RoundControl {
                guards: &NoGuards,
                stop: None,
            },
        };
        for admits_growth in [false, true] {
            let mut cap = Ceiling(usize::MAX);
            let mut memory = Memory::new(&mut cap);
            let result = memory.try_scope(|memory| {
                let mut state = FixpointState::seeded(seeded(memory)?, EvalOptions::default());
                state.native = None;
                state.omit_heights = true;
                let original_store = memory.admitted_bytes();
                let delta = Delta::all(state.rel.row_slots());
                let snapshot = RoundSnapshot {
                    probe: None,
                    rel: &state.rel,
                    depth: state.depths(),
                    assumed: &purrdf_core::FastSet::default(),
                    delta_indexes: None,
                };
                let mut round = JoinMemory::with_original(memory, |storage| {
                    round::Frame::with_indexes_in(
                        &[exe.entry(0, delta)],
                        snapshot,
                        Some(super::super::DeltaIndexes::empty()),
                        storage,
                    )
                })?
                .with_analysis_work();
                let setup_bytes = memory.admitted_bytes() - original_store;
                JoinMemory::with_original(memory, |storage| {
                    round.advance_in(snapshot, &drive(1), &mut None, storage)
                })?;
                assert!(round.refused());
                assert!(memory.admitted_bytes() > original_store + setup_bytes);
                if !admits_growth {
                    memory.admission_mut().0 = memory.admitted_bytes();
                }
                JoinMemory::with_original(memory, |storage| {
                    round.advance_in(snapshot, &drive(u64::MAX), &mut None, storage)
                })?;
                assert!(round.is_complete());
                let buffer = round.into_buffer(&state.rel)?;
                assert_eq!(buffer.entries.frozen_rows().len(), 8);
                assert_eq!(buffer.join_steps, 8);
                assert!(
                    buffer
                        .entries
                        .frozen_rows()
                        .iter()
                        .all(|(_, winner)| winner.sources.len() == 1),
                    "the canonical winner's antecedents still price publication"
                );
                let (payload, index) = buffer.entries.frozen_layout();
                assert!(index > 0, "eight distinct outputs exercise the dense index");
                assert_eq!(
                    memory.admitted_bytes(),
                    original_store + setup_bytes + payload + index
                );
                memory.release_bytes(setup_bytes)?;
                memory.admission_mut().0 = memory.admitted_bytes();
                let mut publication =
                    super::super::commit::Frame::new_frozen(buffer, &state, memory)?;
                assert_eq!(
                    memory.admitted_bytes(),
                    original_store + payload,
                    "only the original array and its antecedents transfer"
                );
                let mut first_charge = None;
                assert!(!publication.advance_until(&mut state, memory, |cost| {
                    first_charge = Some(cost);
                    false
                })?);
                assert_eq!(first_charge, Some(2));
                assert_eq!(state.rel.row_slots(), 8);
                assert_eq!(memory.admitted_bytes(), original_store + payload);
                memory.admission_mut().0 = usize::MAX;
                assert!(publication.advance_until(&mut state, memory, |_| true)?);
                memory.release_bytes(publication.retire())?;
                assert!(
                    state
                        .rel
                        .rows_from(8)
                        .map(|(_, row)| state.rel.interner().resolve(row[0]))
                        .eq((0..8).map(|i| format!("<https://example.org/s{i}>")))
                );
                let mut reference_cap = Ceiling(usize::MAX);
                let mut reference_memory = Memory::new(&mut reference_cap);
                let mut reference = seeded(&mut reference_memory)?;
                for i in 0..8 {
                    insert(&mut reference, i, result_predicate, &mut reference_memory)?;
                }
                assert_eq!(
                    memory.admitted_bytes(),
                    reference_memory.admitted_bytes(),
                    "no winning antecedents or publication array remain charged"
                );
                drop(state);
                memory.release_bytes(memory.admitted_bytes())?;
                Ok::<_, EvalError>(())
            });
            assert_eq!(
                result,
                if admits_growth {
                    Ok(())
                } else {
                    Err(EvalError::Storage(StorageError::AdmissionFailed))
                }
            );
            assert_eq!(memory.admitted_bytes(), 0);
        }
    }

    /// A variable-predicate reader must wake for a fact created in a later delta,
    /// including when unrelated fixed-predicate readers did not fire.
    #[test]
    fn frozen_sparse_delta_keeps_wildcard_readers_and_the_exact_model() {
        const GRAPH: &str = "https://example.org/g";
        const TRIGGER: &str = "https://example.org/trigger";
        const EDGE: &str = "https://example.org/edge";
        const MARK: &str = "https://example.org/mark";
        const DISCOVERED: &str = "https://example.org/discovered";
        const FINAL: &str = "https://example.org/final";
        const INACTIVE: &str = "https://example.org/inactive";
        let atom = |predicate, object| {
            ClauseAtom::quad(
                ClauseTerm::var("s"),
                predicate,
                object,
                ClauseTerm::iri(GRAPH),
            )
        };
        let relation = |predicate, object| atom(ClauseTerm::iri(predicate), object);
        let rules = vec![
            DlClause::datalog(
                relation(EDGE, ClauseTerm::iri(MARK)),
                vec![relation(TRIGGER, ClauseTerm::iri(MARK))],
            ),
            DlClause::datalog(
                relation(DISCOVERED, ClauseTerm::var("p")),
                vec![atom(ClauseTerm::var("p"), ClauseTerm::iri(MARK))],
            ),
            DlClause::datalog(
                relation(FINAL, ClauseTerm::iri(MARK)),
                vec![relation(DISCOVERED, ClauseTerm::iri(EDGE))],
            ),
            DlClause::datalog(
                relation(FINAL, ClauseTerm::iri(INACTIVE)),
                vec![relation(INACTIVE, ClauseTerm::iri(MARK))],
            ),
        ];

        let mut interner = TermInterner::default();
        for iri in [GRAPH, TRIGGER, EDGE, MARK, DISCOVERED, FINAL, INACTIVE] {
            interner.intern(&format!("<{iri}>")).unwrap();
        }
        let mut input = RelationStore::with_dictionary(interner);
        input
            .insert(
                "<https://example.org/seed>",
                &format!("<{TRIGGER}>"),
                &format!("<{MARK}>"),
                &format!("<{GRAPH}>"),
            )
            .unwrap();
        let mut account = Resident;
        let mut memory = Memory::new(&mut account);
        let exe = FrozenProgram::compile(&rules, &mut memory).unwrap();
        let readers = FrozenReaders::new(
            &exe,
            |surface, _| Ok::<_, StorageError>(input.term_id(surface).unwrap()),
            &mut memory,
            &mut |_| Ok::<_, StorageError>(()),
        )
        .unwrap();
        let exact =
            frozen_closure_in(&exe, &readers, input.clone(), u64::MAX, None, &mut memory).unwrap();
        let spent = exact.budget().join_steps();
        let model = exact.into_facts();
        assert!(model.contains(
            "<https://example.org/seed>",
            &format!("<{FINAL}>"),
            &format!("<{MARK}>"),
            &format!("<{GRAPH}>"),
        ));
        let reference = evaluate(&compile(rules.clone()).unwrap(), input.clone())
            .unwrap()
            .into_facts();
        assert_eq!(model.facts_sorted(), reference.facts_sorted());
        assert!(matches!(
            frozen_closure_in(&exe, &readers, input, spent - 1, None, &mut memory),
            Err(EvalError::BudgetExhausted {
                resource: BudgetResource::JoinSteps,
                ..
            })
        ));
    }

    /// A late writer makes two formerly equivalent-looking cumulative reads
    /// differ at the delta boundary. A representative with only old premises
    /// must not hide the new member's consequence.
    #[test]
    fn frozen_exchange_replays_exact_members_after_a_later_writer() {
        use super::super::{DeltaIndexes, round};

        const GRAPH: &str = "https://example.org/g";
        const LINKS: &str = "https://example.org/links";
        const TARGETS: &str = "https://example.org/targets";
        const RESULT: &str = "https://example.org/result";
        const TICK: &str = "https://example.org/tick";
        const SEED: &str = "https://example.org/seed";
        const MARK: &str = "https://example.org/mark";
        const HUB: &str = "https://example.org/hub";
        const END: &str = "https://example.org/end";
        const DIFFERENT: &str = "https://example.org/different";
        const SEEN: &str = "https://example.org/seen";
        const LATE: &str = "https://example.org/late";

        let quad = |subject, predicate, object| {
            ClauseAtom::quad(
                subject,
                ClauseTerm::iri(predicate),
                object,
                ClauseTerm::iri(GRAPH),
            )
        };
        let rules = vec![
            DlClause::datalog(
                quad(ClauseTerm::var("x"), RESULT, ClauseTerm::var("z")),
                vec![
                    quad(ClauseTerm::var("x"), LINKS, ClauseTerm::var("y")),
                    quad(ClauseTerm::var("y"), TARGETS, ClauseTerm::var("z")),
                ],
            ),
            DlClause::datalog(
                quad(ClauseTerm::var("z"), SEEN, ClauseTerm::iri(MARK)),
                vec![
                    quad(ClauseTerm::var("x"), LINKS, ClauseTerm::var("y")),
                    quad(ClauseTerm::var("x"), DIFFERENT, ClauseTerm::var("z")),
                ],
            ),
            DlClause::datalog(
                quad(ClauseTerm::iri(LATE), LINKS, ClauseTerm::iri(HUB)),
                vec![quad(ClauseTerm::iri(SEED), TICK, ClauseTerm::iri(MARK))],
            ),
        ];
        let mut interner = TermInterner::default();
        for term in [
            GRAPH, LINKS, TARGETS, RESULT, TICK, SEED, MARK, HUB, END, LATE, DIFFERENT, SEEN,
        ] {
            interner.intern(&format!("<{term}>")).unwrap();
        }
        let mut input = RelationStore::with_dictionary(interner);
        let mut insert = |subject: &str, predicate: &str, object: &str| {
            input
                .insert(
                    &format!("<{subject}>"),
                    &format!("<{predicate}>"),
                    &format!("<{object}>"),
                    &format!("<{GRAPH}>"),
                )
                .unwrap();
        };
        for n in 0..40 {
            let member = format!("https://example.org/member/{n}");
            insert(&member, LINKS, HUB);
            for other in (0..40).filter(|&other| other != n) {
                insert(
                    &member,
                    DIFFERENT,
                    &format!("https://example.org/member/{other}"),
                );
            }
        }
        for n in 0..48 {
            insert(
                "https://example.org/unreachable-hub",
                TARGETS,
                &format!("https://example.org/decoy/{n}"),
            );
        }
        insert(HUB, TARGETS, END);
        insert(SEED, TICK, MARK);

        let mut account = Ceiling(usize::MAX);
        let mut memory = Memory::new(&mut account);
        let exe = FrozenProgram::compile(&rules, &mut memory).unwrap();
        let delta = Delta::all(input.row_slots());
        let before = memory.admitted_bytes();
        let state = FixpointState::seeded(input.clone(), EvalOptions::default());
        let snapshot = RoundSnapshot {
            probe: None,
            rel: &input,
            depth: state.depths(),
            assumed: &purrdf_core::FastSet::default(),
            delta_indexes: None,
        };
        let refused = memory.try_scope(|memory| {
            let mut round = JoinMemory::with_original(memory, |storage| {
                round::Frame::with_indexes_in(
                    &[exe.entry(0, delta), exe.entry(1, delta)],
                    snapshot,
                    Some(DeltaIndexes::empty()),
                    storage,
                )
            })?
            .with_analysis_work();
            round.prepare_frozen_exchanges(&input, memory, &mut |_| Ok(()))?;
            assert!(round.uses_exchange(0), "the full round chooses exchange");
            assert!(
                round.uses_exchange(1),
                "the head without the driver slot also uses exchange"
            );
            // Preparation fits, but the first representative join cannot
            // buy its advice. One credit cannot reach winner publication.
            memory.admission_mut().0 = memory.admitted_bytes();
            JoinMemory::with_original(memory, |storage| {
                round.advance_in(
                    snapshot,
                    &round::Drive {
                        execution: RoundExecution::Sequential,
                        strategy: JoinStrategy::Planned,
                        allowance: 1,
                        control: RoundControl {
                            guards: &NoGuards,
                            stop: None,
                        },
                    },
                    &mut None,
                    storage,
                )
            })
        });
        assert_eq!(
            refused,
            Err(EvalError::Storage(StorageError::AdmissionFailed))
        );
        assert_eq!(memory.admitted_bytes(), before);
        memory.admission_mut().0 = usize::MAX;

        let readers = FrozenReaders::new(
            &exe,
            |surface, _| Ok::<_, StorageError>(input.term_id(surface).unwrap()),
            &mut memory,
            &mut |_| Ok::<_, StorageError>(()),
        )
        .unwrap();
        let actual = frozen_closure_in(&exe, &readers, input.clone(), u64::MAX, None, &mut memory)
            .unwrap()
            .into_facts();
        let reference = evaluate(&compile(rules.clone()).unwrap(), input)
            .unwrap()
            .into_facts();
        assert!(actual.contains(
            &format!("<{LATE}>"),
            &format!("<{RESULT}>"),
            &format!("<{END}>"),
            &format!("<{GRAPH}>"),
        ));
        // The representative does not see itself through DIFFERENT. A
        // member's swap must still produce that original identity in SEEN.
        assert!(actual.contains(
            "<https://example.org/member/0>",
            &format!("<{SEEN}>"),
            &format!("<{MARK}>"),
            &format!("<{GRAPH}>"),
        ));
        assert_eq!(actual.facts_sorted(), reference.facts_sorted());
    }
}
