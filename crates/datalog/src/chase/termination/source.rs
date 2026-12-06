// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Source-owned specialization changes admission, not execution.

use purrdf_hash::blake3::Hasher;
use purrdf_lex::allocation::{Admission, Memory, Resident, StorageError};
use std::num::NonZeroUsize;

use super::{
    AnalysisLimits, AnalysisReport, ChaseCertificate, ChaseError, ChaseSchedule, Evidence,
    JointEvidence, JointLaw, Meter, TerminationError, check_joint_fragment, checked_joint,
    copy_existentials, copy_positive_atom, copy_positive_rule, copy_term,
    joint::source::{SeedObjectOrders, WriterProof, reachable_writers},
    same_name,
};
use crate::chase::{ChaseSession, ChaseTermination};
use crate::clause::{ClauseAtom, ClauseTerm, DlClause, HeadDisjunct, ReadSource};
use crate::dictionary::try_map_row;
use crate::id::TermId;
use crate::seminaive::{ChaseJoinProgress, ChaseJoinRound, EvalOptions};
use crate::stop::StopSignal;
use crate::store::{Arity, RelationStore, StoreShape, TermInterner};

mod exchange;
mod owned;
mod support;

pub use owned::{OwnedSourceChaseAdvance, OwnedSourceChaseOutcome, OwnedSourceChaseSession};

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
    /// The certificate's program identity is the specialized rule hash.
    /// Use [`Self::binding`] for the authored program identity and source receipt.
    #[must_use]
    pub const fn certificate(&self) -> &ChaseCertificate<A> {
        &self.certificate
    }

    /// Work and retained layout counts from producing the admission evidence.
    #[must_use]
    pub const fn analysis(&self) -> AnalysisReport {
        self.certificate.report()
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
        start_source_in(
            self.program,
            self.input,
            options,
            summary,
            self.binding,
            record,
            &mut Memory::new(&mut Resident),
        )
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

fn start_source_in<'p, A: Admission + ?Sized, const N: usize>(
    program: &'p [DlClause<N>],
    input: RelationStore<TermInterner, N>,
    options: &EvalOptions,
    termination: ChaseTermination,
    binding: SourceBinding,
    record: bool,
    memory: &mut Memory<'_, A>,
) -> Result<ChaseSession<'p, N>, ChaseError>
where
    Arity<N>: StoreShape<N>,
{
    let mut session = ChaseSession::start_in(
        program,
        input,
        options,
        termination,
        record,
        ChaseSchedule::DatalogFirstV1,
        memory,
    )?;
    session.source_binding = Some(memory.boxed(binding)?);
    session.live_bytes = memory.admitted_bytes();
    Ok(session)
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
    let (input, proof, specialized, specialization, report, verification) =
        Memory::new(&mut account).try_scope(move |memory| {
            let mut input = input;
            let mut orders = SeedObjectOrders::default();
            let writers = reachable_writers(program, &input, memory, &mut meter, &mut orders)?;
            let before_analysis = memory.admitted_bytes();
            let before_orders = orders.bytes();
            let analysis = specialize(program, &input, &writers, memory, &mut meter, &mut orders)?;
            input.retire_proof_object_orders(memory)?;
            let analysis_bytes =
                (memory.admitted_bytes() - before_analysis) - (orders.bytes() - before_orders);
            orders.release(memory)?;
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
            drop(analysis);
            memory.release_bytes(analysis_bytes)?;
            let retained_bytes = memory.admitted_bytes();
            Ok::<_, TerminationError>((
                input,
                proof,
                specialized,
                *receipt.finalize().as_bytes(),
                AnalysisReport {
                    work: meter.work - checked,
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
    meter.charge(input.vacant_row_cells())?;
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
    purrdf_hash::frame::frame_le_into(hasher, text.as_bytes());
    Ok(())
}

fn specialize<const N: usize, A: Admission + ?Sized>(
    program: &[DlClause<N>],
    input: &RelationStore<TermInterner, N>,
    writers: &WriterProof,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
    orders: &mut SeedObjectOrders,
) -> Result<Vec<DlClause<N>>, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let round = ChaseJoinRound::new(input, 0).with_owned_proof();
    let mut analysis = Vec::new();
    for (rule, support) in program.iter().zip(&writers.rules) {
        meter.charge(1)?;
        if !support.reachable {
            continue;
        }
        let flags = &writers.immutable[support.first_atom..][..rule.body().len()];
        if !flags.contains(&true) {
            let copied = copy_positive_rule(rule, memory, meter)?;
            memory.push(&mut analysis, copied)?;
        } else {
            let factor = exchange::factor(rule, flags, input, memory, meter, orders)?;
            let mut residual = Vec::new();
            for (atom, &immutable) in rule.body().iter().zip(flags) {
                meter.charge(1)?;
                if !immutable {
                    memory.push(&mut residual, atom)?;
                }
            }
            let before_selectors = memory.admitted_bytes();
            let mut local = Vec::new();
            for (index, (atom, &immutable)) in rule.body().iter().zip(flags).enumerate() {
                meter.charge(1)?;
                if immutable && factor.as_ref().is_none_or(|pivot| pivot.atom != index) {
                    let copied = copy_positive_atom(atom, memory, meter)?;
                    memory.push(&mut local, copied)?;
                }
            }
            let selector_bytes = memory.admitted_bytes() - before_selectors;
            let query = DlClause::from_validated_positive(Vec::new(), Vec::new(), local);
            let before_plan = memory.admitted_bytes();
            let plan = meter.plan(&query, memory)?;
            let plan_bytes = memory.admitted_bytes() - before_plan;
            let mut slots = Vec::new();
            for (slot, name) in plan.variables().iter().enumerate() {
                if exported(rule, flags, name, meter)? {
                    memory.push(&mut slots, slot)?;
                }
            }
            let mut query_body = round.body(&plan, input, memory)?;
            let allowance = meter.limits.work - meter.work;
            let (used, progress) =
                round.advance(&mut query_body, &plan, input, allowance, meter.stop, memory)?;
            meter.record_spent(used)?;
            match progress {
                ChaseJoinProgress::Stopped => {
                    return Err(TerminationError::Stopped { work: meter.work });
                }
                ChaseJoinProgress::Refused(_) => return Err(meter.exhausted()),
                ChaseJoinProgress::Complete => {}
            }
            let solutions = query_body.into_solutions(memory)?;
            if !solutions.is_empty() {
                publish_specializations(
                    rule,
                    &residual,
                    plan.variables(),
                    &slots,
                    factor.as_ref(),
                    solutions,
                    input,
                    &mut analysis,
                    memory,
                    meter,
                )?;
            } else {
                solutions.release(memory)?;
            }
            if let Some(factor) = factor {
                factor.release(memory)?;
            }
            memory.release_vec(slots)?;
            drop(plan);
            memory.release_bytes(plan_bytes)?;
            memory.release_vec(residual)?;
            // The temporary query owns the cloned selector atoms.
            drop(query);
            memory.release_bytes(selector_bytes)?;
        }
    }
    Ok(analysis)
}

fn exported<const N: usize>(
    rule: &DlClause<N>,
    immutable: &[bool],
    variable: &str,
    meter: &mut Meter<'_>,
) -> Result<bool, TerminationError> {
    for (atom, local) in rule
        .body()
        .iter()
        .zip(immutable.iter().copied())
        .chain(rule.head_atoms().map(|atom| (atom, false)))
    {
        meter.charge(1)?;
        if local {
            continue;
        }
        for term in atom.terms() {
            meter.charge(1)?;
            if let Some(name) = term.variable()
                && same_name(name, variable, meter)?
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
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
    factor: Option<&exchange::Factor<'_>>,
    solutions: crate::seminaive::ChaseJoinSolutions<N>,
    input: &RelationStore<TermInterner, N>,
    output: &mut Vec<DlClause<N>>,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<(), TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let mut emit = |factor_bindings: &[(&str, TermId)],
                    terms: &[TermId],
                    memory: &mut Memory<'_, A>,
                    meter: &mut Meter<'_>| {
        let mut replace = |atom: &ClauseAtom<N>,
                           memory: &mut Memory<'_, A>|
         -> Result<ClauseAtom<N>, TerminationError> {
            meter.charge(N)?;
            let positions = try_map_row(atom.terms(), |term| {
                let mut binding = None;
                if let Some(name) = term.variable() {
                    for &(variable, id) in factor_bindings {
                        if same_name(variable, name, meter)? {
                            binding = Some(id);
                            break;
                        }
                    }
                    if binding.is_none() {
                        for (&slot, &id) in slots.iter().zip(terms) {
                            if same_name(&variables[slot], name, meter)? {
                                binding = Some(id);
                                break;
                            }
                        }
                    }
                }
                if let Some(id) = binding {
                    let surface = input.interner().resolve(id);
                    meter.charge(surface.len())?;
                    Ok::<_, TerminationError>(ClauseTerm::Literal(memory.string(surface)?))
                } else {
                    copy_term(term, memory, meter)
                }
            })?;
            Ok(ClauseAtom::from_positions(positions))
        };
        let mut body = Vec::new();
        memory.reserve(&mut body, residual.len())?;
        for atom in residual {
            body.push(replace(atom, memory)?);
        }
        let mut head_atoms = Vec::new();
        for atom in rule.head_atoms() {
            let atom = replace(atom, memory)?;
            memory.push(&mut head_atoms, atom)?;
        }
        let mut head = Vec::new();
        memory.push(&mut head, HeadDisjunct::new(head_atoms))?;
        let names = copy_existentials(rule.existentials(), memory, meter)?;
        memory.push(output, DlClause::from_validated_positive(head, names, body))?;
        Ok::<_, TerminationError>(())
    };
    let projection = if slots.is_empty() {
        Projection::Unit
    } else if let [slot] = slots {
        Projection::Scalar(support::ExactSupport::collect(
            solutions.column(*slot),
            input.interner().len(),
            memory,
            meter,
        )?)
    } else {
        let width = NonZeroUsize::new(slots.len()).expect("two or more projected columns");
        Projection::Rows(support::ExactRows::collect(
            solutions.rows(slots),
            width,
            memory,
            meter,
        )?)
    };
    solutions.release(memory)?;
    let projection = match projection {
        Projection::Scalar(scalar) if factor.is_some() => {
            Projection::Scalar(scalar.for_replay(memory, meter)?)
        }
        other => other,
    };
    if let Some(factor) = factor {
        factor.visit(memory, meter, |bindings, memory, meter| {
            projection.visit(memory, meter, |terms, memory, meter| {
                emit(bindings, terms, memory, meter)
            })
        })?;
    } else {
        projection.visit(memory, meter, |terms, memory, meter| {
            emit(&[], terms, memory, meter)
        })?;
    }
    Ok(projection.release(memory)?)
}

enum Projection {
    Unit,
    Scalar(support::ExactSupport),
    Rows(support::ExactRows),
}

impl Projection {
    fn visit<A: Admission + ?Sized>(
        &self,
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
        mut emit: impl FnMut(
            &[TermId],
            &mut Memory<'_, A>,
            &mut Meter<'_>,
        ) -> Result<(), TerminationError>,
    ) -> Result<(), TerminationError> {
        match self {
            Self::Unit => emit(&[], memory, meter),
            Self::Scalar(support) => {
                support.charge_scan(meter)?;
                for id in support.ids() {
                    meter.charge(1)?;
                    emit(
                        &[TermId::from_index(id).map_err(StorageError::from)?],
                        memory,
                        meter,
                    )?;
                }
                Ok(())
            }
            Self::Rows(support) => {
                for terms in support.rows() {
                    meter.charge(terms.len())?;
                    emit(terms, memory, meter)?;
                }
                Ok(())
            }
        }
    }

    fn release<A: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        match self {
            Self::Unit => Ok(()),
            Self::Scalar(support) => support.release(memory),
            Self::Rows(support) => support.release(memory),
        }
    }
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

    /// Replay only published model rows into a new account, without retaining
    /// evaluation frames, witnesses or the caller's public projection.
    fn model_row_bytes(mut input: RelationStore, derived: &[crate::store::ShapeFact<4>]) -> usize {
        let mut native = Resident;
        let mut memory = Memory::new(&mut native);
        assert!(
            crate::store::MetadataPreparation::default()
                .resume_model_rows(&mut input, &mut memory, |_| true)
                .unwrap()
        );
        assert!(
            crate::store::MaintenanceIndexPreparation::default()
                .resume_publication(&mut input, &mut memory, |_| true)
                .unwrap()
        );
        let mut mint = crate::store::OwnedTermMint::default();
        for fact in derived {
            assert!(
                input
                    .insert_owned_model_row_in(Arity::<4>::fact_terms(fact), &mut memory, &mut mint)
                    .unwrap()
                    .is_some()
            );
        }
        input.flush_metadata_retirement_in(&mut memory).unwrap();
        memory.admitted_bytes()
    }

    #[test]
    fn exchangeable_pivots_preserve_exact_pairs_with_a_shared_value_domain() {
        const A: &str = "<https://example.org/a>";
        const B: &str = "<https://example.org/b>";
        const C: &str = "<https://example.org/c>";
        let mut input = RelationStore::new();
        for (left, right) in [(A, B), (B, A)] {
            input
                .insert(left, &format!("<{L}>"), "<https://example.org/yes>", "")
                .unwrap();
            input.insert(left, &format!("<{R}>"), right, "").unwrap();
        }
        for (left, right) in [(A, A), (A, B), (B, A), (C, A), (C, B)] {
            input.insert(left, &format!("<{S}>"), right, "").unwrap();
        }
        let binary = |s, p, o| ClauseAtom::positive(ClauseTerm::var(s), p, ClauseTerm::var(o));
        let projected = |body| {
            let program = [DlClause::datalog(binary("x", Q, "y"), body)];
            let mut resident = Resident;
            let mut memory = Memory::new(&mut resident);
            let mut meter = Meter {
                work: 0,
                limits: AnalysisLimits::default(),
                stop: None,
            };
            let mut orders = SeedObjectOrders::default();
            let writers =
                reachable_writers(&program, &input, &mut memory, &mut meter, &mut orders).unwrap();
            let specialized = specialize(
                &program,
                &input,
                &writers,
                &mut memory,
                &mut meter,
                &mut orders,
            )
            .unwrap();
            orders.release(&mut memory).unwrap();
            specialized
                .into_iter()
                .map(|rule| {
                    let head = rule.head_atoms().next().unwrap();
                    (
                        head.terms()[0].surface().unwrap(),
                        head.terms()[2].surface().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let check = |body, expected: &[(&str, &str)]| {
            let actual = projected(body);
            assert!(
                actual
                    .iter()
                    .map(|(left, right)| (left.as_str(), right.as_str()))
                    .eq(expected.iter().copied())
            );
        };
        check(
            vec![atom("x", L), binary("y", R, "tag")],
            &[(A, A), (A, B), (B, A), (B, B)],
        );
        check(vec![atom("x", L), binary("x", R, "y")], &[(A, B), (B, A)]);
        check(
            vec![binary("x", S, "y"), atom("unused", L)],
            &[(A, A), (A, B), (B, A), (C, A), (C, B)],
        );
    }

    #[test]
    fn cyclic_immutable_selectors_keep_exact_bindings_without_join_proof_rows() {
        const A: &str = "<https://example.org/a>";
        const B: &str = "<https://example.org/b>";
        const C: &str = "<https://example.org/c>";
        const D: &str = "<https://example.org/d>";
        let binary = |s, p, o| ClauseAtom::positive(ClauseTerm::var(s), p, ClauseTerm::var(o));
        let program = [DlClause::datalog(
            binary("x", R, "z"),
            vec![
                binary("x", L, "y"),
                binary("y", L, "z"),
                binary("z", L, "x"),
            ],
        )];
        let mut input = RelationStore::new();
        for (left, right) in [(A, B), (B, C), (C, A), (C, D)] {
            input.insert(left, &format!("<{L}>"), right, "").unwrap();
        }
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let mut meter = Meter {
            work: 0,
            limits: AnalysisLimits::default(),
            stop: None,
        };
        let mut orders = SeedObjectOrders::default();
        let writers =
            reachable_writers(&program, &input, &mut memory, &mut meter, &mut orders).unwrap();
        let actual = specialize(
            &program,
            &input,
            &writers,
            &mut memory,
            &mut meter,
            &mut orders,
        )
        .unwrap();
        orders.release(&mut memory).unwrap();
        assert!(
            actual
                .iter()
                .map(|rule| {
                    let head = rule.head_atoms().next().unwrap();
                    (
                        head.terms()[0].surface().unwrap(),
                        head.terms()[2].surface().unwrap(),
                    )
                })
                .eq([(A, C), (B, A), (C, B)].map(|(s, o)| (s.to_owned(), o.to_owned())))
        );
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
    fn source_account_survives_pause_and_owns_the_completed_projection() {
        use std::cell::Cell;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug, Default)]
        struct StopDuringAdmission(AtomicUsize);

        impl StopSignal for StopDuringAdmission {
            fn stopped(&self) -> bool {
                self.0.fetch_add(1, Ordering::Relaxed) >= 2
            }
        }

        struct Receipt<'a> {
            live: &'a Cell<usize>,
            limit: &'a Cell<usize>,
            resizes: &'a Cell<usize>,
            reject_work: &'a Cell<bool>,
        }
        impl Admission for Receipt<'_> {
            fn resize(&mut self, live: usize) -> Result<(), StorageError> {
                self.resizes.set(self.resizes.get() + 1);
                if live > self.limit.get() {
                    return Err(StorageError::AdmissionFailed);
                }
                self.live.set(live);
                Ok(())
            }

            fn checkpoint(&mut self, work: u64) -> Result<(), StorageError> {
                if work != 0 && self.reject_work.get() {
                    Err(StorageError::AdmissionFailed)
                } else {
                    Ok(())
                }
            }
        }

        let program = [
            DlClause::datalog(atom("x", Q), vec![atom("x", P)]),
            DlClause::datalog(atom("x", R), vec![atom("x", Q)]),
        ];
        let live = Cell::new(0);
        let limit = Cell::new(usize::MAX);
        let resizes = Cell::new(0);
        let reject_work = Cell::new(false);
        let receipt = || Receipt {
            live: &live,
            limit: &limit,
            resizes: &resizes,
            reject_work: &reject_work,
        };
        let mut input = source(true);
        let predicate = format!("<{Q}>");
        input
            .remove_row([
                "<https://example.org/a>",
                &predicate,
                "<https://example.org/yes>",
                "",
            ])
            .expect("the removed row leaves an occupied partition");
        let original_partition = input.partition_id(&predicate, "").unwrap();
        let prepare = || {
            prepare_source_chase(
                &program,
                input.clone(),
                [9; 32],
                receipt(),
                AnalysisLimits::default(),
                None,
            )
            .unwrap()
        };
        let limits = EvalOptions::default();
        let prepared = prepare();
        limit.set(0);
        assert!(matches!(
            prepared.start_owned(&limits),
            Err(ChaseError::Storage(StorageError::AdmissionFailed))
        ));
        assert_eq!(live.get(), 0);

        limit.set(usize::MAX);
        // No variable or body work items can supply the checkpoint on behalf
        // of this authored firing. Its startup admission must still be polled.
        let fact_only = [DlClause::datalog(
            ClauseAtom::positive(
                ClauseTerm::iri("https://example.org/start"),
                Q,
                ClauseTerm::iri("https://example.org/value"),
            ),
            Vec::new(),
        )];
        let prepared = prepare_source_chase(
            &fact_only,
            source(false),
            [9; 32],
            receipt(),
            AnalysisLimits::default(),
            None,
        )
        .unwrap();
        reject_work.set(true);
        assert!(matches!(
            prepared.start_owned(&limits),
            Err(ChaseError::Storage(StorageError::AdmissionFailed)),
        ));
        assert_eq!(live.get(), 0);
        reject_work.set(false);
        let prepared = prepare();
        let binding = prepared.binding();
        let session = prepared.start_owned(&limits).unwrap();
        let seed_facts = session.budget().stored_facts();
        let startup_bytes = live.get();
        assert!(startup_bytes > size_of::<SourceBinding>());
        let OwnedSourceChaseAdvance::Paused {
            reason: ChaseError::Stopped { .. },
            session,
        } = session
            .advance(Some(&StopDuringAdmission::default()))
            .unwrap()
        else {
            panic!("model admission can stop before the first rule runs");
        };
        assert_eq!(session.budget().join_steps(), 0);
        assert_eq!(session.budget().stored_facts(), seed_facts);
        assert!(
            live.get() > startup_bytes,
            "the partial native model stays admitted"
        );
        let low = limits.with_max_join_steps(1);
        let OwnedSourceChaseAdvance::Paused { session, .. } =
            session.advance_with(&low, None).unwrap()
        else {
            panic!("the first credit cannot finish the source-bound closure");
        };
        assert_eq!(session.source_binding(), &binding);
        assert!(
            live.get() > startup_bytes,
            "mid-round scratch remains admitted"
        );
        let paused_bytes = live.get();
        let paused_resizes = resizes.get();
        limit.set(paused_bytes);
        let OwnedSourceChaseAdvance::Paused { session, .. } =
            session.advance_with(&low, None).unwrap()
        else {
            panic!("the same ceiling must keep the same round suspended");
        };
        assert_eq!(live.get(), paused_bytes);
        assert_eq!(
            resizes.get(),
            paused_resizes,
            "the stalled round reuses its box"
        );
        limit.set(usize::MAX);
        let OwnedSourceChaseAdvance::Complete(result) =
            session.advance_with(&limits, None).unwrap()
        else {
            panic!("the original continuation reaches its fixpoint");
        };
        assert_eq!(result.source_binding(), &binding);
        assert_eq!(result.derived().len(), 2);
        let surface_bytes: usize = result
            .derived()
            .iter()
            .flat_map(Arity::<4>::fact_terms)
            .map(str::len)
            .sum();
        let projection_bytes = size_of::<SourceBinding>()
            + size_of_val(result.derived())
            + result.derivation_backing_bytes()
            + 2 * surface_bytes;
        assert_eq!(
            live.get(),
            projection_bytes + model_row_bytes(input.clone(), result.derived()),
            "only the completed model and projection remain admitted"
        );
        let expected = prepare_source_chase(
            &program,
            input.clone(),
            [9; 32],
            Resident,
            AnalysisLimits::default(),
            None,
        )
        .unwrap()
        .start(&limits)
        .unwrap();
        let crate::chase::ChaseProgress::Complete(expected) = expected.advance(None).unwrap()
        else {
            panic!("uninterrupted execution reaches its fixpoint");
        };
        assert_eq!(result.derived(), expected.derived());
        assert_eq!(
            result.facts().facts_sorted(),
            expected.facts().facts_sorted()
        );
        assert_eq!(result.budget().join_steps(), expected.budget().join_steps());
        assert_eq!(
            result.facts().partition_id(&predicate, ""),
            Some(original_partition)
        );
        assert!(
            result
                .facts()
                .rows_from(0)
                .eq(expected.facts().rows_from(0))
        );
        drop(result);
        assert_eq!(live.get(), 0);

        let session = prepare().start_owned(&limits).unwrap();
        limit.set(live.get());
        assert!(
            matches!(
                session.advance(None),
                Err(ChaseError::Storage(StorageError::AdmissionFailed))
            ),
            "runtime scratch cannot outgrow the original account"
        );
        assert_eq!(live.get(), 0);

        // End with a full native seal. No later insertion can refund its
        // preparation buffers on behalf of the completed model.
        limit.set(usize::MAX);
        let mut input = RelationStore::new();
        for index in 0..crate::store::TAIL_SEAL_THRESHOLD {
            input
                .insert(
                    &format!("<https://example.org/row/{index}>"),
                    &format!("<{P}>"),
                    "<https://example.org/yes>",
                    "",
                )
                .unwrap();
        }
        let prepared = prepare_source_chase(
            &program[..1],
            input.clone(),
            [7; 32],
            receipt(),
            AnalysisLimits::default(),
            None,
        )
        .unwrap();
        let OwnedSourceChaseAdvance::Complete(sealed) = prepared
            .start_owned(&limits)
            .unwrap()
            .advance(None)
            .unwrap()
        else {
            panic!("the source produces one complete native batch");
        };
        assert_eq!(sealed.derived().len(), crate::store::TAIL_SEAL_THRESHOLD);
        let surfaces = sealed
            .derived()
            .iter()
            .flat_map(Arity::<4>::fact_terms)
            .map(str::len)
            .sum::<usize>();
        // Replay from the same cloned backing shape. The resident seed may
        // have spare term slots that its exact-size clone does not retain.
        let model_bytes = model_row_bytes(input.clone(), sealed.derived());
        assert_eq!(
            sealed.facts().row_count(),
            input.row_count() + sealed.derived().len()
        );
        // The authored object probe leaves one original position per sealed
        // seed row under the model's account. A replay of inserts alone does
        // not exercise that read or allocate its secondary order.
        let facts = sealed.facts();
        let seed = facts
            .partition(
                facts.term_id(&format!("<{P}>")).unwrap(),
                facts.term_id("").unwrap(),
            )
            .unwrap();
        assert_eq!(
            seed.indexed_count(crate::store::Bound::Object(
                facts.term_id("<https://example.org/yes>").unwrap()
            )),
            Some(input.row_count()),
        );
        let seed_index_bytes = input.row_count() * size_of::<usize>();
        assert_eq!(
            live.get(),
            size_of::<SourceBinding>()
                + size_of_val(sealed.derived())
                + sealed.derivation_backing_bytes()
                + 2 * surfaces
                + model_bytes
                + seed_index_bytes,
        );
        drop(sealed);
        assert_eq!(live.get(), 0);
    }

    #[test]
    fn shared_immutable_selectors_leave_only_inherited_seed_orders() {
        use crate::cursor::LendingIterator;
        use crate::store::Bound;

        const P: &str = "https://example.org/p";
        const Q: &str = "https://example.org/q";
        const R: &str = "https://example.org/r";
        const TARGET: &str = "https://example.org/target";
        let atom = |predicate| {
            ClauseAtom::positive(ClauseTerm::var("s"), predicate, ClauseTerm::iri(TARGET))
        };
        // The shared subject prevents extraction of an independent selector factor.
        let program = [DlClause::datalog(atom(R), vec![atom(P), atom(Q)])];
        let mut input = RelationStore::new();
        for n in 0..66 {
            let subject = format!("<https://example.org/node/{n}>");
            for (predicate, selected) in [(P, [2, 32]), (Q, [32, 45])] {
                let value = if selected.contains(&n) {
                    "<https://example.org/target>"
                } else {
                    "<https://example.org/other>"
                };
                input
                    .insert(&subject, &format!("<{predicate}>"), value, "")
                    .unwrap();
            }
        }
        let counts = |source: &RelationStore| {
            let graph = source.term_id("").unwrap();
            let bound = Bound::Object(source.term_id("<https://example.org/target>").unwrap());
            [P, Q].map(|predicate| {
                source
                    .partition(source.term_id(&format!("<{predicate}>")).unwrap(), graph)
                    .unwrap()
                    .indexed_count(bound)
            })
        };
        let prepare = |seed| {
            prepare_source_chase(
                &program,
                seed,
                [7; 32],
                Resident,
                AnalysisLimits::default(),
                None,
            )
            .unwrap()
        };
        assert_eq!(counts(&input), [None, None]);
        let cold = prepare(input.clone());
        assert_eq!(counts(&cold.input), [None, None]);
        let p = input
            .partition(
                input.term_id("<https://example.org/p>").unwrap(),
                input.term_id("").unwrap(),
            )
            .unwrap();
        let mut cursor = p.select(Bound::Object(
            input.term_id("<https://example.org/target>").unwrap(),
        ));
        assert!(cursor.next().is_some());
        let warm = prepare(input);
        assert_eq!(counts(&warm.input), [Some(2), None]);
        assert_eq!(cold.binding(), warm.binding());

        let options = EvalOptions::default();
        let OwnedSourceChaseAdvance::Complete(owned) =
            cold.start_owned(&options).unwrap().advance(None).unwrap()
        else {
            panic!("the unbounded owned chase completes");
        };
        let crate::chase::ChaseProgress::Complete(resident) =
            warm.start(&options).unwrap().advance(None).unwrap()
        else {
            panic!("the unbounded resident chase completes");
        };
        assert_eq!(owned.derived().len(), 1);
        assert_eq!(owned.derived(), resident.derived());
        assert_eq!(owned.budget().join_steps(), resident.budget().join_steps());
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
    fn source_specialization_preserves_triple_terms_graphs_and_authored_witness_ordinals() {
        use std::cell::Cell;

        struct WitnessGrant<'a>(&'a Cell<usize>);
        impl Admission for WitnessGrant<'_> {
            fn resize(&mut self, live: usize) -> Result<(), StorageError> {
                self.0.set(live);
                Ok(())
            }
        }
        const TRIPLE: &str =
            "<<( <https://example.org/s> <https://example.org/p> <https://example.org/o> )>>";
        const PRESENT: &str = "https://example.org/already";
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
            input
                .insert(
                    "<https://example.org/source>",
                    &format!("<{PRESENT}>"),
                    "<https://example.org/source>",
                    graph,
                )
                .unwrap();
        }
        // Keep the count-two case and also exercise indexed lookup on an
        // authored order that differs from lexical order.
        for names in [&["first", "second"][..], &["z", "a", "m"][..]] {
            // The existing head shares its proof with novel heads, but must
            // be discarded without changing the committed prefix.
            let mut heads = vec![reifier("x", PRESENT, "x"), reifier("x", L, names[0])];
            heads.extend(names.windows(2).map(|pair| reifier(pair[0], R, pair[1])));
            let program = [DlClause::new(
                vec![HeadDisjunct::new(heads)],
                names.iter().map(|name| (*name).to_owned()).collect(),
                vec![live.clone()],
            )];
            let held = Cell::new(0);
            let prepared = prepare_source_chase(
                &program,
                input.clone(),
                [3; 32],
                WitnessGrant(&held),
                AnalysisLimits::default(),
                None,
            )
            .unwrap();
            let unlimited = EvalOptions::default();
            let session = prepared.start_recorded_owned(&unlimited).unwrap();
            let startup = held.get();
            let seed_rows = input.row_count();
            let seed_only = unlimited.with_max_stored_facts(seed_rows as u64);
            let OwnedSourceChaseAdvance::Paused {
                reason:
                    ChaseError::BudgetExhausted {
                        resource: crate::seminaive::BudgetResource::StoredFacts,
                        ..
                    },
                session,
            } = session.advance_with(&seed_only, None).unwrap()
            else {
                panic!("the witness round must pause at its first publication");
            };
            assert_eq!(session.budget().stored_facts(), seed_rows);
            assert!(
                held.get() > startup,
                "staged witnesses remain admitted during suspension"
            );
            let one_commit = unlimited.with_max_stored_facts(seed_rows as u64 + 1);
            let OwnedSourceChaseAdvance::Paused { session, .. } =
                session.advance_with(&one_commit, None).unwrap()
            else {
                panic!("the next staged publication must stay pending");
            };
            let (committed, proofs) = session.recorded_prefix().unwrap();
            assert_eq!(committed.len(), 1);
            assert_eq!(proofs.len(), 1);
            session.verify_recorded_prefix(input.clone()).unwrap();
            let OwnedSourceChaseAdvance::Complete(outcome) =
                session.advance_with(&unlimited, None).unwrap()
            else {
                panic!("the source-selected pairs of witnesses must close");
            };
            assert_eq!(
                outcome.witnesses().witnesses().count(),
                graphs.len() * names.len()
            );
            assert!(outcome.witnesses().witnesses().is_sorted());
            for graph in graphs {
                assert_eq!(
                    outcome
                        .derived()
                        .iter()
                        .filter(|fact| fact.graph == graph)
                        .count(),
                    names.len()
                );
                let mut subject = "<https://example.org/source>";
                for ordinal in 0..names.len() {
                    let step = outcome
                        .derived()
                        .iter()
                        .find(|fact| fact.graph == graph && fact.subject == subject)
                        .unwrap();
                    let address = outcome.witnesses().explain(&step.object).unwrap();
                    assert_eq!(address.ordinal(), ordinal);
                    subject = &step.object;
                }
            }
            let registry = &outcome.witnesses().witnesses;
            let address_bytes: usize = registry
                .iter()
                .map(|(_, address)| {
                    address.frontier.capacity() * size_of::<String>()
                        + address.frontier.iter().map(String::capacity).sum::<usize>()
                })
                .sum();
            let surface_bytes: usize = outcome
                .derived()
                .iter()
                .flat_map(Arity::<4>::fact_terms)
                .map(str::len)
                .sum();
            let derived_bytes = size_of_val(outcome.derived())
                + outcome.derivation_backing_bytes()
                + 2 * surface_bytes;
            assert_eq!(
                held.get(),
                size_of::<SourceBinding>()
                    + registry.capacity()
                        * size_of::<(crate::chase::WitnessSurface, crate::chase::WitnessAddress)>()
                    + address_bytes
                    + derived_bytes
                    + model_row_bytes(input.clone(), outcome.derived()),
            );
            drop(outcome);
            assert_eq!(held.get(), 0);
        }
    }
}
