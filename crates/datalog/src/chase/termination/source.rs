// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Source-owned specialization changes admission, not execution.

use purrdf_hash::blake3::Hasher;
use purrdf_lex::allocation::{Admission, Memory, Resident, StorageError};
use purrdf_lex::walk::try_sort_unstable_by;

use super::{
    AnalysisLimits, AnalysisReport, ChaseCertificate, ChaseError, ChaseSchedule, Evidence,
    JointEvidence, JointLaw, Meter, TerminationError, check_joint_fragment, checked_joint,
    joint::source::{WriterProof, reachable_writers},
};
use crate::chase::ChaseSession;
use crate::clause::{ClauseAtom, ClauseTerm, DlClause, HeadDisjunct, ReadSource};
use crate::dictionary::try_map_row;
use crate::id::TermId;
use crate::plan::RulePlan;
use crate::seminaive::{ChaseJoinProgress, ChaseJoinRound, EvalOptions};
use crate::stop::StopSignal;
use crate::store::{Arity, RelationStore, StoreShape, TermInterner};

mod support;

/// Versioned receipt for one exact selected source and authored program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SourceBinding {
    /// Canonical authored program identity, before specialization.
    pub program: [u8; 32],
    /// The caller's selected source revision.
    pub revision: [u8; 32],
    /// Exact input store surfaces, including otherwise unused interned terms.
    pub snapshot: [u8; 32],
    /// Authored writer obligations, immutable selectors, and specialized program.
    pub specialization: [u8; 32],
}

/// Restricts a termination certificate to the original, privately owned input.
/// There is no API to replace, mutate or rebind that source before execution.
pub struct SourcePreparedChase<'p, A: Admission, const N: usize = 4>
where
    Arity<N>: StoreShape<N>,
{
    program: &'p [DlClause<N>],
    input: RelationStore<TermInterner, N>,
    binding: SourceBinding,
    certificate: ChaseCertificate<A>,
    verification: AnalysisReport,
}

impl<A: Admission, const N: usize> core::fmt::Debug for SourcePreparedChase<'_, A, N>
where
    Arity<N>: StoreShape<N>,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SourcePreparedChase")
            .field("binding", &self.binding)
            .field("certificate", &self.certificate)
            .finish_non_exhaustive()
    }
}

impl<'p, A: Admission, const N: usize> SourcePreparedChase<'p, A, N>
where
    Arity<N>: StoreShape<N>,
{
    /// The original source and specialization binding.
    #[must_use]
    pub const fn binding(&self) -> SourceBinding {
        self.binding
    }

    /// Proof of termination over the analysis-only specialized program.
    #[must_use]
    pub const fn certificate(&self) -> &ChaseCertificate<A> {
        &self.certificate
    }

    /// Work and retained bytes of the rank checker.
    #[must_use]
    pub const fn verification(&self) -> AnalysisReport {
        self.verification
    }

    /// Consume the bound input and start the original authored program.
    ///
    /// # Errors
    /// An original execution or account refund refusal.
    pub fn start(self, options: &EvalOptions) -> Result<ChaseSession<'p, N>, ChaseError> {
        self.start_inner(options, false)
    }

    /// Consume the bound input and start the original program with exact proofs.
    ///
    /// # Errors
    /// An original execution or account refund refusal.
    pub fn start_recorded(self, options: &EvalOptions) -> Result<ChaseSession<'p, N>, ChaseError> {
        self.start_inner(options, true)
    }

    fn start_inner(
        self,
        options: &EvalOptions,
        record: bool,
    ) -> Result<ChaseSession<'p, N>, ChaseError> {
        let summary = self.certificate.summary();
        self.certificate.close()?;
        let mut session = ChaseSession::start(
            self.program,
            self.input,
            options,
            summary,
            record,
            ChaseSchedule::DatalogFirstV1,
        )?;
        session.source_binding = Some(Memory::new(&mut Resident).boxed(self.binding)?);
        Ok(session)
    }

    /// Destroy the original source and refund the analysis account.
    ///
    /// # Errors
    /// An original account refund refusal.
    pub fn close(self) -> Result<(), TerminationError> {
        drop(self.input);
        self.certificate.close()
    }
}

/// Prove termination for one exact source by saturating reachable writers,
/// discharging immutable source joins, and checking the specialized program.
/// Execution always retains the authored rule and witness coordinates.
///
/// # Errors
/// An unsupported fragment, residual cycle, work exhaustion, cancellation,
/// invalid evidence or original allocation refusal.
pub fn prepare_source_chase<'p, A: Admission, const N: usize>(
    program: &'p [DlClause<N>],
    input: RelationStore<TermInterner, N>,
    revision: [u8; 32],
    mut account: A,
    limits: AnalysisLimits,
    stop: Option<&dyn StopSignal>,
) -> Result<SourcePreparedChase<'p, A, N>, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let mut meter = Meter {
        work: 0,
        limits,
        stop,
    };
    check_joint_fragment(program, &mut meter)?;
    let authored = crate::cache::canonical_rule_hash_with_control(program, |n| meter.charge(n))?;
    let snapshot = snapshot_identity(&input, &mut meter)?;
    let (proof, specialized, specialization, report, verification) = Memory::new(&mut account)
        .try_scope(|memory| {
            let writers = reachable_writers(program, &input, memory, &mut meter)?;
            let analysis = specialize(program, &input, &writers, memory, &mut meter)?;
            let specialized =
                crate::cache::canonical_rule_hash_with_control(&analysis, |n| meter.charge(n))?;
            let mut receipt = Hasher::new_derive_key("PurRDF source-bound chase specialization v1");
            for id in [&authored, &revision, &snapshot, &specialized] {
                meter.charge(id.len())?;
                receipt.update(id);
            }
            for rule in &writers.rules {
                meter.charge(1)?;
                receipt.update(&[u8::from(rule.reachable)]);
            }
            for &immutable in &writers.immutable {
                meter.charge(1)?;
                receipt.update(&[u8::from(immutable)]);
            }
            memory.release_vec(writers.rules)?;
            memory.release_vec(writers.immutable)?;
            let (proof, checked) =
                checked_joint(&analysis, JointLaw::Restricted, memory, &mut meter)?;
            memory.release_vec(analysis)?;
            let retained_bytes = memory.admitted_bytes();
            Ok::<_, TerminationError>((
                proof,
                specialized,
                *receipt.finalize().as_bytes(),
                AnalysisReport {
                    work: meter.work,
                    retained_bytes,
                },
                AnalysisReport {
                    work: checked,
                    retained_bytes,
                },
            ))
        })?;
    Ok(SourcePreparedChase {
        program,
        input,
        binding: SourceBinding {
            program: authored,
            revision,
            snapshot,
            specialization,
        },
        certificate: ChaseCertificate {
            evidence: Evidence::Ja(JointEvidence {
                program: specialized,
                proof,
                report,
                account,
                law: JointLaw::Restricted,
            }),
        },
        verification,
    })
}

fn snapshot_identity<const N: usize>(
    input: &RelationStore<TermInterner, N>,
    meter: &mut Meter<'_>,
) -> Result<[u8; 32], TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let mut hasher = Hasher::new_derive_key("PurRDF exact chase input store v1");
    meter.charge(9)?;
    hasher.update(&(N as u64).to_le_bytes());
    hasher.update(&[u8::from(input.has_base())]);
    frame_store(&mut hasher, input, meter)?;
    if input.has_base() {
        frame_store(&mut hasher, input.read_source(ReadSource::Base), meter)?;
    }
    Ok(*hasher.finalize().as_bytes())
}

fn frame_store<const N: usize>(
    hasher: &mut Hasher,
    input: &RelationStore<TermInterner, N>,
    meter: &mut Meter<'_>,
) -> Result<(), TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let dictionary = input.interner();
    meter.charge(24)?;
    hasher.update(&(dictionary.len() as u64).to_le_bytes());
    for index in 0..dictionary.len() as u64 {
        frame(
            hasher,
            dictionary.resolve(TermId::from_index(index).map_err(StorageError::from)?),
            meter,
        )?;
    }
    hasher.update(&(input.row_count() as u64).to_le_bytes());
    hasher.update(&input.row_slots().to_le_bytes());
    for (address, row) in input.rows_from(0) {
        meter.charge(8)?;
        hasher.update(&address.index().to_le_bytes());
        for id in row {
            frame(hasher, dictionary.resolve(id), meter)?;
        }
    }
    Ok(())
}

fn frame(hasher: &mut Hasher, text: &str, meter: &mut Meter<'_>) -> Result<(), TerminationError> {
    meter.charge(text.len().saturating_add(8))?;
    hasher.update(&(text.len() as u64).to_le_bytes());
    hasher.update(text.as_bytes());
    Ok(())
}

fn specialize<const N: usize, A: Admission + ?Sized>(
    program: &[DlClause<N>],
    input: &RelationStore<TermInterner, N>,
    writers: &WriterProof,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<Vec<DlClause<N>>, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let round = ChaseJoinRound::new(input, 0);
    let mut analysis = Vec::new();
    for (rule, support) in program.iter().zip(&writers.rules) {
        meter.charge(1)?;
        if !support.reachable {
            continue;
        }
        let flags = &writers.immutable[support.first_atom..][..rule.body().len()];
        if !flags.contains(&true) {
            memory.push(&mut analysis, rule.clone())?;
        } else {
            let mut local = Vec::new();
            let mut residual = Vec::new();
            for (atom, &immutable) in rule.body().iter().zip(flags) {
                meter.charge(1)?;
                if immutable {
                    memory.push(&mut local, atom.clone())?;
                } else {
                    memory.push(&mut residual, atom)?;
                }
            }
            let selector_bytes = local.capacity() * size_of::<ClauseAtom<N>>();
            let query = DlClause::new(Vec::new(), Vec::new(), local);
            let plan = RulePlan::for_rule(&query);
            let mut slots = Vec::new();
            for (slot, name) in plan.variables().iter().enumerate() {
                for atom in residual.iter().copied().chain(rule.head_atoms()) {
                    meter.charge(1)?;
                    if atom
                        .terms()
                        .iter()
                        .any(|term| term.variable() == Some(name))
                    {
                        memory.push(&mut slots, slot)?;
                        break;
                    }
                }
            }
            let mut query_body = round.body(&plan, input);
            let allowance = meter.limits.work - meter.work;
            let (used, progress) =
                round.advance(&mut query_body, &plan, input, allowance, meter.stop);
            meter.record_spent(used)?;
            match progress {
                ChaseJoinProgress::Stopped => {
                    return Err(TerminationError::Stopped { work: meter.work });
                }
                ChaseJoinProgress::Refused(_) => return Err(meter.exhausted()),
                ChaseJoinProgress::Complete => {}
            }
            let solutions = query_body.into_solutions();
            if !solutions.is_empty() {
                publish_specializations(
                    rule,
                    &residual,
                    plan.variables(),
                    &slots,
                    solutions,
                    input,
                    &mut analysis,
                    memory,
                    meter,
                )?;
            }
            memory.release_vec(slots)?;
            memory.release_vec(residual)?;
            // The temporary query owns the cloned selector atoms.
            drop(query);
            memory.release_bytes(selector_bytes)?;
        }
    }
    Ok(analysis)
}

#[cfg(test)]
mod tests {
    use super::*;
    use purrdf_lex::allocation::Resident;

    use crate::chase::ChaseAdvance;

    const P: &str = "https://example.org/p";
    const L: &str = "https://example.org/left";
    const R: &str = "https://example.org/right";
    const Q: &str = "https://example.org/late";
    const S: &str = "https://example.org/safe";

    fn atom(name: &str, predicate: &str) -> ClauseAtom {
        ClauseAtom::positive(
            ClauseTerm::var(name),
            predicate,
            ClauseTerm::iri("https://example.org/yes"),
        )
    }

    fn source(late: bool) -> RelationStore {
        let mut input = RelationStore::new();
        let mut fact = |subject, predicate| {
            input
                .insert(
                    subject,
                    &format!("<{predicate}>"),
                    "<https://example.org/yes>",
                    "",
                )
                .unwrap();
        };
        fact("<https://example.org/a>", P);
        fact("<https://example.org/a>", L);
        fact("<https://example.org/b>", R);
        fact("<https://example.org/b>", S);
        if late {
            fact("<https://example.org/a>", Q);
        }
        input
    }

    #[test]
    fn exact_immutable_join_refuses_to_discharge_a_selector_with_a_late_writer() {
        let edge =
            |predicate| ClauseAtom::positive(ClauseTerm::var("x"), predicate, ClauseTerm::var("y"));
        let program = [
            DlClause::new(
                vec![HeadDisjunct::new(vec![
                    atom("y", P),
                    edge("https://example.org/cycle"),
                ])],
                vec!["y".into()],
                vec![atom("x", P), atom("z", L), atom("z", R)],
            ),
            DlClause::new(
                vec![HeadDisjunct::atom(edge("https://example.org/leaf"))],
                vec!["y".into()],
                vec![atom("x", S)],
            ),
            DlClause::datalog(atom("z", R), vec![atom("z", Q)]),
        ];
        let limits = AnalysisLimits::default();
        let blocked =
            prepare_source_chase(&program, source(false), [7; 32], Resident, limits, None).unwrap();
        let binding = blocked.binding();
        assert_eq!(binding.revision, [7; 32]);
        let limited = EvalOptions::default().with_max_join_steps(0);
        let session = blocked.start_recorded(&limited).unwrap();
        let ChaseAdvance::Paused { session, .. } = session.advance_with(&limited, None).unwrap()
        else {
            panic!("the zero budget must suspend this source-bound join");
        };
        assert_eq!(session.source_binding(), Some(&binding));
        let ChaseAdvance::Complete(outcome) =
            session.advance_with(&EvalOptions::default(), None).unwrap()
        else {
            panic!("the proved one-shot source must reach its fixpoint");
        };
        let witnesses = outcome.witnesses();
        assert_eq!(outcome.source_binding(), Some(&binding));
        let witness = witnesses.witnesses().next().unwrap();
        assert_eq!(
            witnesses.explain(witness).unwrap().clause(),
            1,
            "analysis-only specialization does not renumber the original witness"
        );
        assert_eq!(witnesses.witnesses().count(), 1);
        assert!(matches!(
            prepare_source_chase(&program, source(true), [8; 32], Resident, limits, None),
            Err(TerminationError::RestrictedJointUncertified { .. })
        ));
    }

    #[test]
    fn source_identity_includes_unused_witness_spellings() {
        let read = |input| {
            prepare_source_chase(
                &[],
                input,
                [4; 32],
                Resident,
                AnalysisLimits::default(),
                None,
            )
            .unwrap()
        };
        let plain = read(source(false));
        let mut different = source(false);
        different.interner_mut().intern("_:0.occupied").unwrap();
        let changed = read(different);
        assert_ne!(plain.binding().snapshot, changed.binding().snapshot);
        assert_ne!(
            plain.binding().specialization,
            changed.binding().specialization
        );
        plain.close().unwrap();
        changed.close().unwrap();
    }

    #[test]
    fn an_unchanged_evaluation_image_does_not_hide_changed_immutable_base_rows() {
        const P: &str = "<https://example.org/p>";
        const A: &str = "<https://example.org/a>";
        const B: &str = "<https://example.org/b>";
        const C: &str = "<https://example.org/c>";
        let input = |base| {
            let mut store = RelationStore::<_, 3>::with_dictionary(TermInterner::default());
            for surface in [P, A, B, C] {
                store.interner_mut().intern(surface).unwrap();
            }
            store.insert_row([base, P, C]).unwrap();
            let mut store = store.with_base_snapshot().unwrap();
            assert!(store.remove_row([base, P, C]).is_some());
            store.insert_row([C, P, C]).unwrap();
            store
        };
        let certify = |input| {
            prepare_source_chase(
                &[],
                input,
                [1; 32],
                Resident,
                AnalysisLimits::default(),
                None,
            )
            .unwrap()
        };
        let left = certify(input(A));
        let right = certify(input(B));
        assert_ne!(left.binding().snapshot, right.binding().snapshot);
        left.close().unwrap();
        right.close().unwrap();
    }

    #[test]
    fn source_specialization_preserves_triple_terms_graphs_and_two_witness_ordinals() {
        const TRIPLE: &str =
            "<<( <https://example.org/s> <https://example.org/p> <https://example.org/o> )>>";
        let live = ClauseAtom::quad(
            ClauseTerm::var("x"),
            ClauseTerm::var("p"),
            ClauseTerm::literal(TRIPLE),
            ClauseTerm::var("g"),
        );
        let reifier = |left, relation, right| {
            ClauseAtom::quad(
                ClauseTerm::var(left),
                ClauseTerm::iri(relation),
                ClauseTerm::var(right),
                ClauseTerm::var("g"),
            )
        };
        let program = [DlClause::new(
            vec![HeadDisjunct::new(vec![
                reifier("x", L, "first"),
                reifier("first", R, "second"),
            ])],
            vec!["first".into(), "second".into()],
            vec![live],
        )];
        let mut input = RelationStore::new();
        let graphs = [
            "<https://example.org/graphs/a>",
            "<https://example.org/graphs/b>",
        ];
        for graph in graphs {
            input
                .insert(
                    "<https://example.org/source>",
                    "<https://example.org/expression>",
                    TRIPLE,
                    graph,
                )
                .unwrap();
        }
        let prepared = prepare_source_chase(
            &program,
            input,
            [3; 32],
            Resident,
            AnalysisLimits::default(),
            None,
        )
        .unwrap();
        let unlimited = EvalOptions::default();
        let ChaseAdvance::Complete(outcome) = prepared
            .start(&unlimited)
            .unwrap()
            .advance_with(&unlimited, None)
            .unwrap()
        else {
            panic!("the source-selected pairs of witnesses must close");
        };
        assert_eq!(outcome.witnesses().witnesses().count(), 4);
        for graph in graphs {
            assert_eq!(
                outcome
                    .derived()
                    .iter()
                    .filter(|fact| fact.graph == graph)
                    .count(),
                2
            );
        }
        for ordinal in 0..2 {
            assert_eq!(
                outcome
                    .witnesses()
                    .witnesses()
                    .filter(|term| {
                        outcome.witnesses().explain(term).unwrap().ordinal() == ordinal
                    })
                    .count(),
                2
            );
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "borrow the admitted flat projection and original source without copying"
)]
fn publish_specializations<const N: usize, A: Admission + ?Sized>(
    rule: &DlClause<N>,
    residual: &[&ClauseAtom<N>],
    variables: &[String],
    slots: &[usize],
    solutions: crate::seminaive::ChaseJoinSolutions<N>,
    input: &RelationStore<TermInterner, N>,
    output: &mut Vec<DlClause<N>>,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<(), TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let width = slots.len();
    let mut order = Vec::new();
    let mut emit = |terms: &[TermId], memory: &mut Memory<'_, A>, meter: &mut Meter<'_>| {
        let mut replace = |atom: &ClauseAtom<N>| -> Result<ClauseAtom<N>, TerminationError> {
            meter.charge(N)?;
            let positions = try_map_row(atom.terms(), |term| {
                if let Some(name) = term.variable()
                    && let Some(index) = slots.iter().position(|&slot| variables[slot] == name)
                {
                    Ok::<_, TerminationError>(ClauseTerm::literal(
                        input.interner().resolve(terms[index]),
                    ))
                } else {
                    Ok(term.clone())
                }
            })?;
            Ok(ClauseAtom::from_positions(positions))
        };
        let body = residual
            .iter()
            .map(|atom| replace(atom))
            .collect::<Result<Vec<_>, _>>()?;
        let head = rule
            .head_atoms()
            .map(replace)
            .collect::<Result<Vec<_>, _>>()?;
        memory.push(
            output,
            DlClause::new(
                vec![HeadDisjunct::new(head)],
                rule.existentials().to_vec(),
                body,
            ),
        )?;
        Ok::<_, TerminationError>(())
    };
    if width == 0 {
        return emit(&[], memory, meter);
    }
    if let [slot] = slots {
        let support = support::ExactSupport::collect(
            solutions.into_column(*slot),
            input.interner().len(),
            memory,
            meter,
        )?;
        for id in support.ids() {
            let id = TermId::from_index(id).map_err(StorageError::from)?;
            emit(&[id], memory, meter)?;
        }
        support.release(memory)?;
        return Ok(());
    }
    let (_, rows) = solutions.project(slots, memory)?;
    let count = rows.len() / width;
    memory.reserve(&mut order, count)?;
    meter.charge(count)?;
    order.extend((0..rows.len()).step_by(width));
    let row = |offset| &rows[offset..offset + width];
    try_sort_unstable_by(&mut order, |&left, &right| {
        meter.charge(width)?;
        Ok::<_, TerminationError>(row(left).cmp(row(right)))
    })?;
    let mut previous = None;
    for &offset in &order {
        meter.charge(width)?;
        let terms = row(offset);
        if previous != Some(terms) {
            emit(terms, memory, meter)?;
            previous = Some(terms);
        }
    }
    memory.release_vec(order)?;
    memory.release_vec(rows)?;
    Ok(())
}
