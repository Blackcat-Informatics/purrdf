// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Governed, program-bound acyclicity certificates for the native chase.

use super::{ChaseError, ChaseOutcome, ChaseSchedule, ChaseTermination};
use crate::clause::{ClauseAtom, ClauseTerm, DlClause, HeadDisjunct, ReadSource};
use crate::dictionary::try_map_row;
use crate::plan::RulePlan;
use crate::seminaive::EvalOptions;
use crate::stop::{StopSignal, is_stopped};
use crate::store::{Arity, RelationStore, StoreShape, TermInterner};
use core::cmp::Ordering;
use purrdf_core::graph::GraphError;
use purrdf_lex::allocation::{Admission, Memory, Resident, StorageError};

mod joint;
mod restricted;
pub use restricted::FrozenError;
mod source;
pub use source::{
    OwnedSourceChaseAdvance, OwnedSourceChaseOutcome, OwnedSourceChaseSession, SourceBinding,
    SourcePreparedChase, prepare_source_chase,
};

/// Version of the refined, frontier-dependent WA proof law.
pub const WA_LAW_VERSION: u32 = 1;

/// Version of the native four-slot joint acyclicity law.
pub const JA_LAW_VERSION: u32 = 1;
/// Version of restricted joint acyclicity for the Datalog-first chase.
pub const RJA_LAW_VERSION: u32 = 1;

/// The sufficient termination criterion proved by native admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TerminationCriterion {
    /// Constant-refined, frontier-dependent weak acyclicity.
    WeaklyAcyclic,
    /// Joint acyclicity over constant-refined native positions.
    JointlyAcyclic,
    /// Joint acyclicity after proving the blocked dependencies unreachable.
    RestrictedJointlyAcyclic,
}

impl TerminationCriterion {
    /// Stable name of the criterion, independent of human presentation.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::WeaklyAcyclic => "weakly-acyclic",
            Self::JointlyAcyclic => "jointly-acyclic",
            Self::RestrictedJointlyAcyclic => "restricted-jointly-acyclic",
        }
    }

    /// Version of the evidence law this criterion currently proves.
    #[must_use]
    pub const fn law_version(self) -> u32 {
        match self {
            Self::WeaklyAcyclic => WA_LAW_VERSION,
            Self::JointlyAcyclic => JA_LAW_VERSION,
            Self::RestrictedJointlyAcyclic => RJA_LAW_VERSION,
        }
    }
}

impl thin_rust_error::StructuredError for TerminationCriterion {
    thin_rust_error::error_visit! {
        WeaklyAcyclic => "chase-criterion-weakly-acyclic" {},
        JointlyAcyclic => "chase-criterion-jointly-acyclic" {},
        RestrictedJointlyAcyclic => "chase-criterion-restricted-jointly-acyclic" {},
    }
}

/// Logical work ceiling for preparation or independent checking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnalysisLimits {
    /// Source visits, byte comparisons/hash input, graph visits and buffer moves.
    pub work: u64,
}
impl Default for AnalysisLimits {
    fn default() -> Self {
        Self { work: u64::MAX }
    }
}

/// Exact logical work consumed and currently retained admitted layouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnalysisReport {
    /// Work admitted before each operation; a refused operation is not performed.
    pub work: u64,
    /// Original evidence buffer layouts, excluding released construction scratch.
    pub retained_bytes: usize,
}

/// An allocation-free authored position identifying one original atom slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourcePosition {
    /// Authored clause ordinal.
    pub clause: usize,
    /// Whether this is a head rather than body atom.
    pub head: bool,
    /// Head disjunct ordinal; zero for body positions.
    pub disjunct: usize,
    /// Atom ordinal within its body or head conjunction.
    pub atom: usize,
    /// Subject, predicate, object or graph slot, starting at zero.
    pub slot: usize,
}

impl thin_rust_error::StructuredError for SourcePosition {
    thin_rust_error::error_visit! { @record self { clause, head, disjunct, atom, slot } => "chase-source-position" {
        "clause" => Unsigned(self.clause as u128), "head" => Boolean(self.head),
        "disjunct" => Unsigned(self.disjunct as u128), "atom" => Unsigned(self.atom as u128), "slot" => Unsigned(self.slot as u128),
    }}
}

/// The first existential edge in canonical position order whose endpoints share an SCC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminationViolation {
    /// Original source coordinate representing the refined origin position.
    pub from: SourcePosition,
    /// Original source coordinate representing the refined target position.
    pub to: SourcePosition,
}
impl thin_rust_error::StructuredError for TerminationViolation {
    thin_rust_error::error_visit! { @record self { from, to } => "chase-wa-violation" {
        "from" => Record(&self.from), "to" => Record(&self.to),
    }}
}
impl core::fmt::Display for TerminationViolation {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            out,
            "existential edge {:?} -> {:?} is cyclic; weak acyclicity is uncertified",
            self.from, self.to
        )
    }
}

/// No error variant is a termination certificate or a proof of nontermination.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TerminationError {
    /// The sufficient WA criterion did not hold.
    Uncertified(TerminationViolation),
    /// The existential dependency graph does not establish joint acyclicity.
    JointUncertified {
        /// Authored head position of a witness origin in the cycle.
        origin: SourcePosition,
    },
    /// A cyclic dependency remained after testing every possible blocker.
    RestrictedJointUncertified {
        /// Authored head position of a witness origin in the residual cycle.
        origin: SourcePosition,
    },
    /// The checked law requires Datalog closure before every generative pass.
    ScheduleMismatch,
    /// This authored clause is outside the positive single-conjunction law.
    UnsupportedJointFragment {
        /// The offending authored clause.
        clause: usize,
    },
    /// Caller cancellation, with actual analysis work retained.
    Stopped {
        /// Work already admitted.
        work: u64,
    },
    /// The next operation would exceed the selected ceiling or counter width.
    WorkExhausted {
        /// Work already admitted.
        work: u64,
        /// Selected work ceiling.
        limit: u64,
    },
    /// Original allocation/accounting refusal.
    Storage(StorageError),
    /// A malformed internal graph or its original storage error.
    Graph(GraphError),
    /// Evidence belongs to a different complete authored program.
    ProgramMismatch,
    /// Unsupported law version or arity.
    LawMismatch,
    /// Missing, extra, duplicate, noncanonical positions or invalid rank inequalities.
    ///
    /// Reserved for violations that hold no typed operand: an internal index that
    /// resolves to nothing. Failures with an operand have their own variants.
    InvalidEvidence,
    /// The rank vector does not have one entry per dependency node.
    RankCountMismatch {
        /// Number of dependency nodes the program defines.
        expected: usize,
        /// Number of ranks the evidence supplies.
        found: usize,
    },
    /// A dependency edge is not strictly decreasing in rank.
    RankViolation {
        /// Dependency node the edge leaves.
        from: usize,
        /// Dependency node the edge enters.
        to: usize,
        /// Rank the evidence assigns to `from`; it must exceed `to_rank`.
        from_rank: usize,
        /// Rank the evidence assigns to `to`.
        to_rank: usize,
    },
    /// An existential origin carries no authored head position.
    OriginWithoutPosition {
        /// Index of the origin among the program's existential origins.
        origin: usize,
    },
    /// The frozen implication dictionary refused a term; the original cause is kept.
    FrozenDictionary(FrozenError),
    /// The frozen-implication closure refused for a reason other than storage,
    /// the work ceiling or cancellation; the original evaluation error is kept.
    FrozenClosure(Box<crate::seminaive::EvalError<FrozenError>>),
}
thin_rust_error::variant_from!(TerminationError { Storage(StorageError), Graph(GraphError) });
impl thin_rust_error::StructuredError for TerminationError {
    thin_rust_error::error_visit! {
        Uncertified(value) => "chase-wa-uncertified" { "edge" => Record(value) },
        JointUncertified { origin } => "chase-ja-uncertified" { "origin" => Record(origin) },
        RestrictedJointUncertified { origin } => "chase-rja-uncertified" { "origin" => Record(origin) },
        ScheduleMismatch => "chase-analysis-schedule" {},
        UnsupportedJointFragment { clause } => "chase-ja-fragment" { "clause" => Unsigned(*clause as u128) },
        Stopped { work } => "chase-analysis-stopped" { "work" => Unsigned(u128::from(*work)) },
        WorkExhausted { work, limit } => "chase-analysis-work" { "work" => Unsigned(u128::from(*work)), "limit" => Unsigned(u128::from(*limit)) },
        Storage(cause) => "chase-analysis-storage" { "cause" => Cause(cause) },
        Graph(cause) => "chase-analysis-graph" { "cause" => Cause(cause) },
        ProgramMismatch => "chase-analysis-program" {},
        LawMismatch => "chase-analysis-law" {},
        InvalidEvidence => "chase-analysis-evidence" {},
        RankCountMismatch { expected, found } => "chase-analysis-rank-count" { "expected" => Unsigned(*expected as u128), "found" => Unsigned(*found as u128) },
        RankViolation { from, to, from_rank, to_rank } => "chase-analysis-rank-violation" { "from" => Unsigned(*from as u128), "to" => Unsigned(*to as u128), "from-rank" => Unsigned(*from_rank as u128), "to-rank" => Unsigned(*to_rank as u128) },
        OriginWithoutPosition { origin } => "chase-analysis-origin-position" { "origin" => Unsigned(*origin as u128) },
        FrozenDictionary(cause) => "chase-analysis-frozen-dictionary" { "cause" => Cause(cause) },
        FrozenClosure(cause) => "chase-analysis-frozen-closure" { "cause" => Cause(&**cause) },
    }
}
impl core::fmt::Display for TerminationError {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Uncertified(edge) => edge.fmt(out),
            Self::JointUncertified { origin } => {
                write!(
                    out,
                    "witness origin {origin:?} lies in a dependency cycle; joint acyclicity is uncertified"
                )
            }
            Self::RestrictedJointUncertified { origin } => {
                write!(
                    out,
                    "witness origin {origin:?} remains in a dependency cycle; restricted joint acyclicity is uncertified"
                )
            }
            Self::ScheduleMismatch => {
                out.write_str("restricted joint acyclicity requires the Datalog-first v1 schedule")
            }
            Self::UnsupportedJointFragment { clause } => {
                write!(
                    out,
                    "clause {clause} is outside the positive single-conjunction joint acyclicity law"
                )
            }
            Self::Stopped { work } => {
                write!(out, "termination analysis stopped after {work} work units")
            }
            Self::WorkExhausted { work, limit } => write!(
                out,
                "termination analysis exhausted {limit} work units after {work}"
            ),
            Self::Storage(error) => error.fmt(out),
            Self::Graph(error) => error.fmt(out),
            Self::ProgramMismatch => {
                out.write_str("termination evidence belongs to a different program")
            }
            Self::LawMismatch => {
                out.write_str("termination evidence has an unsupported law or arity")
            }
            Self::InvalidEvidence
            | Self::RankCountMismatch { .. }
            | Self::RankViolation { .. }
            | Self::OriginWithoutPosition { .. }
            | Self::FrozenDictionary(_)
            | Self::FrozenClosure(_) => {
                out.write_str("termination evidence violates source position or rank obligations")
            }
        }
    }
}
purrdf_lex::error_source!(TerminationError {
    Storage,
    Graph,
    FrozenDictionary,
    FrozenClosure
});

struct Meter<'a> {
    work: u64,
    limits: AnalysisLimits,
    stop: Option<&'a dyn StopSignal>,
}
impl Meter<'_> {
    fn charge(&mut self, units: usize) -> Result<(), TerminationError> {
        self.charge_u64(u64::try_from(units).map_err(|_| self.exhausted())?)
    }

    const fn exhausted(&self) -> TerminationError {
        TerminationError::WorkExhausted {
            work: self.work,
            limit: self.limits.work,
        }
    }

    fn charge_u64(&mut self, units: u64) -> Result<(), TerminationError> {
        if is_stopped(self.stop) {
            return Err(TerminationError::Stopped { work: self.work });
        }
        self.record_spent(units)
    }

    /// Incorporate completed native credits before inspecting its cancellation.
    fn record_spent(&mut self, units: u64) -> Result<(), TerminationError> {
        let next = self.work.checked_add(units);
        match next {
            Some(next) if next <= self.limits.work => {
                self.work = next;
                Ok(())
            }
            _ => Err(self.exhausted()),
        }
    }

    fn plan<const N: usize, A: Admission + ?Sized>(
        &mut self,
        rule: &DlClause<N>,
        memory: &mut Memory<'_, A>,
    ) -> Result<RulePlan<N>, TerminationError> {
        self.native(memory, |memory| RulePlan::for_rule_in(rule, memory))
    }

    fn native<A: Admission + ?Sized, T>(
        &mut self,
        memory: &mut Memory<'_, A>,
        operation: impl FnOnce(
            &mut Memory<'_, PlanningAdmission<'_, '_, '_, A>>,
        ) -> Result<T, StorageError>,
    ) -> Result<T, TerminationError> {
        memory.with_account(|original, live| {
            let mut account = PlanningAdmission {
                original,
                meter: self,
                refusal: None,
            };
            let mut native = Memory::resume(&mut account, live);
            let plan = operation(&mut native);
            let live = native.admitted_bytes();
            let result =
                plan.map_err(|error| account.refusal.unwrap_or(TerminationError::Storage(error)));
            (result, live)
        })
    }
}

/// Lend the original layout account while the native planner consumes the
/// same work and cancellation authority as the rest of the proof.
struct PlanningAdmission<'a, 'm, 's, A: Admission + ?Sized> {
    original: &'a mut A,
    meter: &'m mut Meter<'s>,
    refusal: Option<TerminationError>,
}

impl<A: Admission + ?Sized> Admission for PlanningAdmission<'_, '_, '_, A> {
    fn progress_enabled(&self) -> bool {
        true
    }

    fn checkpoint(&mut self, units: u64) -> Result<(), StorageError> {
        if let Err(error) = self.meter.charge_u64(units) {
            self.refusal.get_or_insert(error);
            return Err(StorageError::AdmissionFailed);
        }
        if self.original.progress_enabled() {
            self.original.checkpoint(units)?;
        }
        Ok(())
    }

    fn resize(&mut self, live: usize) -> Result<(), StorageError> {
        self.original.resize(live)
    }
}

impl purrdf_lex::control::Progress for Meter<'_> {
    type Error = TerminationError;

    fn charge(&mut self, units: u64) -> Result<(), Self::Error> {
        self.charge_u64(units)
    }
}

/// Owned rank evidence with its original native allocation account.
/// No clone can duplicate buffers outside that account. The account starts empty.
/// Use [`Self::close`] to destroy evidence and reclaim its grant with typed errors.
/// Dropping without closing destroys buffers but conservatively leaves a borrowed
/// account charged; Drop never swallows a failed refund. Resident accounts hold no
/// external grant. These rules also apply while the certificate is prepared.
pub struct WaCertificate<A: Admission = Resident> {
    program: [u8; 32],
    law: u32,
    arity: usize,
    positions: Vec<SourcePosition>,
    ranks: Vec<u64>,
    existential_edges: usize,
    report: AnalysisReport,
    // Rust drops fields in declaration order: the original account outlives both buffers.
    account: A,
}
purrdf_hash::debug_non_exhaustive!([A: Admission] WaCertificate<A> { program, law, arity, report });

impl<A: Admission> WaCertificate<A> {
    /// Original production analysis work and retained admitted evidence layouts.
    #[must_use]
    pub const fn report(&self) -> AnalysisReport {
        self.report
    }
    /// The complete program digest, using the canonical authored IR encoding.
    #[must_use]
    pub const fn program_identity(&self) -> &[u8; 32] {
        &self.program
    }
    /// The inspectable exact source positions and their corresponding ranks.
    #[must_use]
    pub fn positions(&self) -> &[SourcePosition] {
        &self.positions
    }
    /// Ranks correspond one-for-one to [`Self::positions`].
    #[must_use]
    pub fn ranks(&self) -> &[u64] {
        &self.ranks
    }
    /// The WA summary carried by the existing chase outcome.
    #[must_use]
    pub fn summary(&self) -> ChaseTermination {
        ChaseTermination::WeaklyAcyclic {
            positions: self.positions.len(),
            existential_edges: self.existential_edges,
        }
    }
    /// Destroy all evidence before releasing its original grant.
    /// # Errors
    /// Returns the account's original refund refusal; no evidence remains alive.
    pub fn close(self) -> Result<(), TerminationError> {
        self.into_refunded_account().map(drop)
    }

    fn into_refunded_account(self) -> Result<A, TerminationError> {
        let Self {
            positions,
            ranks,
            mut account,
            ..
        } = self;
        drop(positions);
        drop(ranks);
        account.resize(0)?;
        Ok(account)
    }
    /// Check every obligation independently and bind this evidence to immutable source.
    /// The checker rebuilds source obligations, but performs no SCC or termination search.
    /// # Errors
    /// Returns altered evidence/source, original work/stop or storage refusal.
    pub fn prepare<'p, const N: usize>(
        self,
        program: &'p [DlClause<N>],
        limits: AnalysisLimits,
        stop: Option<&dyn StopSignal>,
    ) -> Result<PreparedChase<'p, A, N>, TerminationError> {
        self.prepare_meter(
            program,
            &mut Meter {
                work: 0,
                limits,
                stop,
            },
        )
    }

    fn prepare_meter<'p, const N: usize>(
        mut self,
        program: &'p [DlClause<N>],
        meter: &mut Meter<'_>,
    ) -> Result<PreparedChase<'p, A, N>, TerminationError> {
        let checked = self.verify_meter(program, meter);
        match checked {
            Ok(verification) => Ok(PreparedChase {
                program,
                certificate: ChaseCertificate {
                    evidence: Evidence::Wa(self),
                },
                verification,
            }),
            Err(original) => {
                self.close()?;
                Err(original)
            }
        }
    }
    /// Independently check source identity, exact position coverage and all rank inequalities.
    /// # Errors
    /// Returns malformed evidence, original accounting failure, cancellation or work exhaustion.
    pub fn verify<const N: usize>(
        &mut self,
        program: &[DlClause<N>],
        limits: AnalysisLimits,
        stop: Option<&dyn StopSignal>,
    ) -> Result<AnalysisReport, TerminationError> {
        self.verify_meter(
            program,
            &mut Meter {
                work: 0,
                limits,
                stop,
            },
        )
    }

    fn verify_meter<const N: usize>(
        &mut self,
        program: &[DlClause<N>],
        meter: &mut Meter<'_>,
    ) -> Result<AnalysisReport, TerminationError> {
        let before = meter.work;
        if self.law != WA_LAW_VERSION || self.arity != N {
            return Err(TerminationError::LawMismatch);
        }
        let identity =
            crate::cache::canonical_rule_hash_with_control(program, |n| meter.charge(n))?;
        if identity != self.program {
            return Err(TerminationError::ProgramMismatch);
        }
        let mut memory = Memory::resume(&mut self.account, self.report.retained_bytes);
        memory.try_scope(|memory| {
            let positions = source_positions(program, memory, meter)?;
            if positions.len() != self.positions.len() || self.ranks.len() != positions.len() {
                return Err(TerminationError::InvalidEvidence);
            }
            for (original, supplied) in positions.iter().zip(&self.positions) {
                meter.charge(1)?;
                if original != supplied {
                    return Err(TerminationError::InvalidEvidence);
                }
            }
            let mut specials = Vec::new();
            walk_edges(program, meter, |from, to, special, meter| {
                let from = locate(program, &positions, from, meter)?;
                let to = locate(program, &positions, to, meter)?;
                check_rank(&self.ranks, from, to, special)?;
                if special {
                    insert_sorted(&mut specials, (from, to), memory, meter)?;
                }
                Ok(())
            })?;
            if specials.len() != self.existential_edges {
                return Err(TerminationError::InvalidEvidence);
            }
            compatibility(program, &positions, meter, |from, to, _| {
                check_rank(&self.ranks, from, to, false)?;
                check_rank(&self.ranks, to, from, false)
            })?;
            memory.release_vec(specials)?;
            memory.release_vec(positions)?;
            meter.charge(0)?;
            Ok(AnalysisReport {
                work: meter.work - before,
                retained_bytes: memory.admitted_bytes(),
            })
        })
    }
}

/// Verified native admission evidence with its original allocation owner.
/// The representation is private so additional criteria can retain their own
/// evidence without changing the prepared executor's public certificate type.
/// This owner neither clones evidence nor allocates another copy of it.
pub struct ChaseCertificate<A: Admission = Resident> {
    evidence: Evidence<A>,
}

enum Evidence<A: Admission> {
    Wa(WaCertificate<A>),
    Ja(JointEvidence<A>),
}

struct JointEvidence<A: Admission> {
    program: [u8; 32],
    proof: joint::JointRanks,
    report: AnalysisReport,
    account: A,
    law: JointLaw,
}

#[derive(Clone, Copy)]
enum JointLaw {
    Plain,
    Restricted,
}

impl JointLaw {
    const fn criterion(self) -> TerminationCriterion {
        match self {
            Self::Plain => TerminationCriterion::JointlyAcyclic,
            Self::Restricted => TerminationCriterion::RestrictedJointlyAcyclic,
        }
    }
}

impl<A: Admission> core::fmt::Debug for ChaseCertificate<A> {
    fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        out.debug_struct("ChaseCertificate")
            .field("criterion", &self.criterion())
            .field("law_version", &self.law_version())
            .field("program", self.program_identity())
            .field("report", &self.report())
            .finish_non_exhaustive()
    }
}

impl<A: Admission> ChaseCertificate<A> {
    /// The criterion independently checked before this owner was constructed.
    #[must_use]
    pub const fn criterion(&self) -> TerminationCriterion {
        match &self.evidence {
            Evidence::Wa(_) => TerminationCriterion::WeaklyAcyclic,
            Evidence::Ja(proof) => proof.law.criterion(),
        }
    }

    /// Version retained in the original admitted evidence.
    #[must_use]
    pub const fn law_version(&self) -> u32 {
        match &self.evidence {
            Evidence::Wa(proof) => proof.law,
            Evidence::Ja(proof) => proof.law.criterion().law_version(),
        }
    }

    /// Identity of the complete authored program admitted by this evidence.
    #[must_use]
    pub const fn program_identity(&self) -> &[u8; 32] {
        match &self.evidence {
            Evidence::Wa(proof) => proof.program_identity(),
            Evidence::Ja(proof) => &proof.program,
        }
    }

    /// Original production work and retained evidence layouts.
    #[must_use]
    pub const fn report(&self) -> AnalysisReport {
        match &self.evidence {
            Evidence::Wa(proof) => proof.report(),
            Evidence::Ja(proof) => proof.report,
        }
    }

    /// Native summary carried by an execution admitted under this certificate.
    #[must_use]
    pub fn summary(&self) -> ChaseTermination {
        match &self.evidence {
            Evidence::Wa(proof) => proof.summary(),
            Evidence::Ja(proof) => match proof.law {
                JointLaw::Plain => ChaseTermination::JointlyAcyclic {
                    origins: proof.proof.origins,
                    rules: proof.proof.rules,
                },
                JointLaw::Restricted => ChaseTermination::RestrictedJointlyAcyclic {
                    origins: proof.proof.origins,
                    rules: proof.proof.rules,
                },
            },
        }
    }

    /// Original WA positions and ranks, when this is a WA proof.
    #[must_use]
    pub const fn weakly_acyclic(&self) -> Option<&WaCertificate<A>> {
        match &self.evidence {
            Evidence::Wa(proof) => Some(proof),
            Evidence::Ja(_) => None,
        }
    }

    /// Joint dependency ranks, with the generating rules followed by their
    /// existential origins, each in authored order.
    #[must_use]
    pub fn joint_ranks(&self) -> Option<&[usize]> {
        match &self.evidence {
            Evidence::Wa(_) => None,
            Evidence::Ja(proof) => Some(&proof.proof.ranks),
        }
    }

    /// The execution schedule the certificate requires, when it is restricted.
    #[must_use]
    pub const fn required_schedule(&self) -> Option<ChaseSchedule> {
        match self.criterion() {
            TerminationCriterion::RestrictedJointlyAcyclic => Some(ChaseSchedule::DatalogFirstV1),
            _ => None,
        }
    }

    /// Destroy evidence before returning its original allocation grant.
    /// # Errors
    /// Preserves the original account's refund refusal.
    pub fn close(self) -> Result<(), TerminationError> {
        self.into_refunded_account().map(drop)
    }

    fn into_refunded_account(self) -> Result<A, TerminationError> {
        match self.evidence {
            Evidence::Wa(proof) => proof.into_refunded_account(),
            Evidence::Ja(JointEvidence {
                proof, mut account, ..
            }) => {
                drop(proof);
                account.resize(0)?;
                Ok(account)
            }
        }
    }
}

/// Prepare a positive native chase under the joint acyclicity law.
///
/// The immutable program is bound to its canonical authored identity. The
/// allocation account retains the rank evidence while the checking scratch
/// is released. Ranking and checking share one work ceiling.
///
/// # Errors
/// An unsupported fragment, inconclusive certificate, invalid rank, work
/// exhaustion, cancellation or an original allocation refusal.
pub fn prepare_jointly_acyclic<'p, A: Admission, const N: usize>(
    program: &'p [DlClause<N>],
    account: A,
    limits: AnalysisLimits,
    stop: Option<&dyn StopSignal>,
) -> Result<PreparedChase<'p, A, N>, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    prepare_joint(program, account, limits, stop, JointLaw::Plain)
}

/// Prepare a positive native chase under restricted joint acyclicity.
///
/// Cyclic joint dependencies are removed only when all their frontier
/// carriers have an exact Datalog-closed blocking implication. Execution
/// uses the Datalog-first schedule; interleaved execution is not admitted.
///
/// # Errors
/// An unsupported fragment, residual dependency cycle, invalid evidence,
/// work exhaustion, cancellation or an original allocation refusal.
pub fn prepare_restricted_jointly_acyclic<'p, A: Admission, const N: usize>(
    program: &'p [DlClause<N>],
    account: A,
    limits: AnalysisLimits,
    stop: Option<&dyn StopSignal>,
) -> Result<PreparedChase<'p, A, N>, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    prepare_joint(program, account, limits, stop, JointLaw::Restricted)
}

/// Try weak, joint, then restricted joint acyclicity under one analysis ceiling.
/// Only an inconclusive structural attempt advances the ladder.
///
/// # Errors
/// A residual cycle, unsupported fragment, invalid evidence, work exhaustion,
/// cancellation or original allocation refusal.
pub fn prepare_acyclic<'p, A: Admission, const N: usize>(
    program: &'p [DlClause<N>],
    mut account: A,
    limits: AnalysisLimits,
    stop: Option<&dyn StopSignal>,
) -> Result<PreparedChase<'p, A, N>, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let mut meter = Meter {
        work: 0,
        limits,
        stop,
    };
    check_joint_fragment(program, &mut meter)?;
    match certify_wa(program, &mut account, &mut meter) {
        Ok(WaCertificate {
            program: identity,
            law,
            arity,
            positions,
            ranks,
            existential_edges,
            report,
            ..
        }) => {
            return WaCertificate {
                program: identity,
                law,
                arity,
                positions,
                ranks,
                existential_edges,
                report,
                account,
            }
            .prepare_meter(program, &mut meter);
        }
        Err(TerminationError::Uncertified(_)) => {}
        Err(error) => return Err(error),
    }
    prepare_joint_from_meter(program, account, meter, JointLaw::Restricted, true)
}

fn prepare_joint<'p, A: Admission, const N: usize>(
    program: &'p [DlClause<N>],
    account: A,
    limits: AnalysisLimits,
    stop: Option<&dyn StopSignal>,
    law: JointLaw,
) -> Result<PreparedChase<'p, A, N>, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let meter = Meter {
        work: 0,
        limits,
        stop,
    };
    prepare_joint_from_meter(program, account, meter, law, false)
}

fn prepare_joint_from_meter<'p, A: Admission, const N: usize>(
    program: &'p [DlClause<N>],
    mut account: A,
    mut meter: Meter<'_>,
    law: JointLaw,
    prefer_plain: bool,
) -> Result<PreparedChase<'p, A, N>, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    check_joint_fragment(program, &mut meter)?;
    let program_identity =
        crate::cache::canonical_rule_hash_with_control(program, |n| meter.charge(n))?;
    let (proof, report, verification) = Memory::new(&mut account).try_scope(|memory| {
        let (proof, work) = checked_joint(program, law, memory, &mut meter)?;
        let retained_bytes = memory.admitted_bytes();
        Ok::<_, TerminationError>((
            proof,
            AnalysisReport {
                work: meter.work - work,
                retained_bytes,
            },
            AnalysisReport {
                work,
                retained_bytes,
            },
        ))
    })?;
    let law = if prefer_plain && !proof.requires_datalog_first {
        JointLaw::Plain
    } else {
        law
    };
    Ok(PreparedChase {
        program,
        certificate: ChaseCertificate {
            evidence: Evidence::Ja(JointEvidence {
                program: program_identity,
                proof,
                report,
                account,
                law,
            }),
        },
        verification,
    })
}

fn check_joint_fragment<const N: usize>(
    program: &[DlClause<N>],
    meter: &mut Meter<'_>,
) -> Result<(), TerminationError> {
    for (index, clause) in program.iter().enumerate() {
        meter.charge(1)?;
        if clause.is_guarded()
            || clause.head_disjuncts().len() != 1
            || clause.head_atoms().next().is_none()
        {
            return Err(TerminationError::UnsupportedJointFragment { clause: index });
        }
        for atom in clause.body() {
            meter.charge(1)?;
            if atom.is_negated() || atom.read_source() == ReadSource::Base {
                return Err(TerminationError::UnsupportedJointFragment { clause: index });
            }
        }
        for atom in clause.head_atoms() {
            for term in atom.terms() {
                meter.charge(1)?;
                if let Some(name) = term.variable() {
                    let mut existential = false;
                    for written in clause.existentials() {
                        if same_name(written, name, meter)? {
                            existential = true;
                            break;
                        }
                    }
                    if existential {
                        continue;
                    }
                    let mut bound = false;
                    'body: for atom in clause.body() {
                        for term in atom.terms() {
                            meter.charge(1)?;
                            if let Some(candidate) = term.variable()
                                && same_name(candidate, name, meter)?
                            {
                                bound = true;
                                break 'body;
                            }
                        }
                    }
                    if !bound {
                        return Err(TerminationError::UnsupportedJointFragment { clause: index });
                    }
                }
            }
        }
    }
    Ok(())
}

fn copy_term<A: Admission + ?Sized>(
    term: &ClauseTerm,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<ClauseTerm, TerminationError> {
    meter.charge(1)?;
    let mut text = |value: &str| -> Result<String, TerminationError> {
        meter.charge(value.len())?;
        Ok(memory.string(value)?)
    };
    Ok(match term {
        ClauseTerm::Var(value) => ClauseTerm::Var(text(value)?),
        ClauseTerm::Iri(value) => ClauseTerm::Iri(text(value)?),
        ClauseTerm::Literal(value) => ClauseTerm::Literal(text(value)?),
        ClauseTerm::DefaultGraph => ClauseTerm::DefaultGraph,
    })
}

fn copy_positive_atom<const N: usize, A: Admission + ?Sized>(
    atom: &ClauseAtom<N>,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<ClauseAtom<N>, TerminationError> {
    Ok(ClauseAtom::from_positions(try_map_row(
        atom.terms(),
        |term| copy_term(term, memory, meter),
    )?))
}

fn copy_positive_rule<const N: usize, A: Admission + ?Sized>(
    rule: &DlClause<N>,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<DlClause<N>, TerminationError> {
    let mut head = Vec::new();
    let mut body = Vec::new();
    meter.charge(rule.body().len())?;
    memory.reserve(&mut body, rule.body().len())?;
    for atom in rule.body() {
        body.push(copy_positive_atom(atom, memory, meter)?);
    }
    meter.charge(rule.head_disjuncts().len())?;
    memory.reserve(&mut head, rule.head_disjuncts().len())?;
    for disjunct in rule.head_disjuncts() {
        let mut atoms = Vec::new();
        meter.charge(disjunct.atoms().len())?;
        memory.reserve(&mut atoms, disjunct.atoms().len())?;
        for atom in disjunct.atoms() {
            atoms.push(copy_positive_atom(atom, memory, meter)?);
        }
        head.push(HeadDisjunct::new(atoms));
    }
    let existentials = copy_existentials(rule.existentials(), memory, meter)?;
    Ok(DlClause::from_validated_positive(head, existentials, body))
}

fn copy_existentials<A: Admission + ?Sized>(
    names: &[String],
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<Vec<String>, TerminationError> {
    let mut copy = Vec::new();
    meter.charge(names.len())?;
    memory.reserve(&mut copy, names.len())?;
    for name in names {
        meter.charge(name.len())?;
        copy.push(memory.string(name)?);
    }
    Ok(copy)
}

fn checked_joint<const N: usize, A: Admission + ?Sized>(
    program: &[DlClause<N>],
    law: JointLaw,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<(joint::JointRanks, u64), TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let mut blocked = restricted::Blocker::new(program);
    let proof = match law {
        JointLaw::Plain => joint::verify_or_rank(program, joint::Obligation::Rank, memory, meter),
        JointLaw::Restricted => solve_restricted(
            program,
            joint::Obligation::Rank,
            &mut blocked,
            memory,
            meter,
        ),
    }?;
    let ranked_work = meter.work;
    if proof.requires_datalog_first {
        // Reconstruct blocking implications independently of rank production.
        blocked.release_producer(memory)?;
        solve_restricted(
            program,
            joint::Obligation::Check(&proof.ranks),
            &mut blocked,
            memory,
            meter,
        )?;
    } else {
        joint::verify_or_rank(
            program,
            joint::Obligation::Check(&proof.ranks),
            memory,
            meter,
        )?;
    }
    blocked.release(memory)?;
    Ok((proof, meter.work - ranked_work))
}

fn solve_restricted<const N: usize, A: Admission + ?Sized>(
    program: &[DlClause<N>],
    obligation: joint::Obligation<'_>,
    blocker: &mut restricted::Blocker<'_, N>,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<joint::JointRanks, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    joint::solve(
        program,
        obligation,
        Some(
            &mut |origin, carrier, memory: &mut Memory<'_, A>, meter: &mut Meter<'_>| {
                blocker.blocks(origin, carrier, memory, meter)
            },
        ),
        memory,
        meter,
    )
}

/// Immutable program and independently checked admission, reusable across source stores.
/// Execution has the existing chase allocation/interrupt contract. Call [`Self::close`]
/// when done to reclaim the original evidence grant with typed failure.
pub struct PreparedChase<'p, A: Admission, const N: usize = 4> {
    program: &'p [DlClause<N>],
    certificate: ChaseCertificate<A>,
    verification: AnalysisReport,
}
purrdf_hash::debug_non_exhaustive!(['p, A: Admission, const N: usize] PreparedChase<'p, A, N> { certificate, verification });
impl<'p, A: Admission, const N: usize> PreparedChase<'p, A, N> {
    /// The original verified admission evidence.
    #[must_use]
    pub const fn certificate(&self) -> &ChaseCertificate<A> {
        &self.certificate
    }
    /// Work and retained layout counts from producing the admission evidence.
    #[must_use]
    pub const fn analysis(&self) -> AnalysisReport {
        self.certificate.report()
    }

    /// Work spent checking, separate from production and execution work.
    #[must_use]
    pub const fn verification(&self) -> AnalysisReport {
        self.verification
    }
    /// Execute the existing chase with this already-checked admission.
    /// # Errors
    /// Returns the existing executor's fragment, storage, stop or budget failure.
    pub fn chase_with(
        &self,
        edb: RelationStore<TermInterner, N>,
        options: &EvalOptions,
        stop: Option<&dyn StopSignal>,
    ) -> Result<ChaseOutcome<N>, ChaseError>
    where
        Arity<N>: StoreShape<N>,
    {
        match self.start_session(edb, options)?.advance(stop)? {
            super::ChaseProgress::Complete(outcome) => Ok(outcome),
            super::ChaseProgress::Paused(session) => Err(ChaseError::Stopped {
                report: session.budget(),
            }),
        }
    }

    /// Bind a chase to its original source and certified program without running
    /// a round. The session owns its termination summary and borrows only the
    /// immutable program, not this preparation's evidence account.
    ///
    /// # Errors
    /// Returns the original unsupported fragment or initial budget refusal.
    pub fn start_session(
        &self,
        edb: RelationStore<TermInterner, N>,
        options: &EvalOptions,
    ) -> Result<super::ChaseSession<'p, N>, ChaseError>
    where
        Arity<N>: StoreShape<N>,
    {
        self.start_session_with_schedule(edb, options, self.default_schedule())
    }

    /// Start this certified program on a fixed source under an explicit schedule.
    ///
    /// # Errors
    /// Returns an unsupported fragment or initial budget refusal.
    pub fn start_session_with_schedule(
        &self,
        edb: RelationStore<TermInterner, N>,
        options: &EvalOptions,
        schedule: ChaseSchedule,
    ) -> Result<super::ChaseSession<'p, N>, ChaseError>
    where
        Arity<N>: StoreShape<N>,
    {
        self.check_schedule(schedule)?;
        super::ChaseSession::start(
            self.program,
            edb,
            options,
            self.certificate.summary(),
            false,
            schedule,
        )
    }

    /// Bind a chase that retains firing evidence for each committed fact.
    /// Initial logical ceilings are checked when the session advances.
    ///
    /// # Errors
    /// Returns the original unsupported fragment refusal.
    pub fn start_recorded_session(
        &self,
        edb: RelationStore<TermInterner, N>,
        options: &EvalOptions,
    ) -> Result<super::ChaseSession<'p, N>, ChaseError>
    where
        Arity<N>: StoreShape<N>,
    {
        self.start_recorded_session_with_schedule(edb, options, self.default_schedule())
    }

    /// Start a proof-recording chase on a fixed source under an explicit schedule.
    /// Initial logical ceilings are checked when the session advances.
    ///
    /// # Errors
    /// Returns an unsupported fragment refusal.
    pub fn start_recorded_session_with_schedule(
        &self,
        edb: RelationStore<TermInterner, N>,
        options: &EvalOptions,
        schedule: ChaseSchedule,
    ) -> Result<super::ChaseSession<'p, N>, ChaseError>
    where
        Arity<N>: StoreShape<N>,
    {
        self.check_schedule(schedule)?;
        super::ChaseSession::start(
            self.program,
            edb,
            options,
            self.certificate.summary(),
            true,
            schedule,
        )
    }

    fn default_schedule(&self) -> ChaseSchedule {
        self.certificate
            .required_schedule()
            .unwrap_or(ChaseSchedule::Interleaved)
    }

    fn check_schedule(&self, schedule: ChaseSchedule) -> Result<(), TerminationError> {
        if self
            .certificate
            .required_schedule()
            .is_some_and(|required| schedule != required)
        {
            return Err(TerminationError::ScheduleMismatch);
        }
        Ok(())
    }
    /// Destroy evidence before releasing its original account.
    /// # Errors
    /// Returns the original refund refusal.
    pub fn close(self) -> Result<(), TerminationError> {
        self.certificate.close()
    }
}

/// Compute native WA rank evidence with resident physical admission.
/// # Errors
/// Returns uncertified WA, malformed graph or native allocation failure.
pub fn certify<const N: usize>(program: &[DlClause<N>]) -> Result<WaCertificate, TerminationError> {
    certify_with(program, Resident, AnalysisLimits::default(), None)
}

/// Compute WA rank evidence through an initially empty original account.
/// Every source visit, comparison, buffer move, hash chunk and SCC visit is governed.
/// # Errors
/// Returns uncertified WA, stop, work exhaustion or original storage/accounting failure.
pub fn certify_with<const N: usize, A: Admission>(
    program: &[DlClause<N>],
    account: A,
    limits: AnalysisLimits,
    stop: Option<&dyn StopSignal>,
) -> Result<WaCertificate<A>, TerminationError> {
    let mut meter = Meter {
        work: 0,
        limits,
        stop,
    };
    certify_wa(program, account, &mut meter)
}

fn certify_wa<const N: usize, A: Admission>(
    program: &[DlClause<N>],
    mut account: A,
    meter: &mut Meter<'_>,
) -> Result<WaCertificate<A>, TerminationError> {
    let identity = crate::cache::canonical_rule_hash_with_control(program, |n| meter.charge(n))?;
    let mut memory = Memory::new(&mut account);
    let (positions, ranks, existential_edges) = memory.try_scope(|memory| {
        let positions = source_positions(program, memory, meter)?;
        let mut adjacency = Vec::new();
        for _ in &positions {
            meter.charge(1)?;
            memory.push(&mut adjacency, Vec::new())?;
        }
        let mut specials = Vec::new();
        walk_edges(program, meter, |from, to, special, meter| {
            let from = locate(program, &positions, from, meter)?;
            let to = locate(program, &positions, to, meter)?;
            insert_sorted(&mut adjacency[from], to, memory, meter)?;
            if special {
                insert_sorted(&mut specials, (from, to), memory, meter)?;
            }
            Ok(())
        })?;
        compatibility(program, &positions, meter, |from, to, meter| {
            insert_sorted(&mut adjacency[from], to, memory, meter)?;
            insert_sorted(&mut adjacency[to], from, memory, meter)
        })?;
        let components =
            purrdf_core::graph::scc_component_index_with_control(&adjacency, memory, || {
                meter.charge(1)
            })?;
        let mut cyclic = None;
        for &(from, to) in &specials {
            meter.charge(1)?;
            if components[from] == components[to] {
                cyclic = Some(TerminationViolation {
                    from: positions[from],
                    to: positions[to],
                });
                break;
            }
        }
        let existential_edges = specials.len();
        while let Some(edges) = adjacency.pop() {
            memory.release_vec(edges)?;
        }
        memory.release_vec(adjacency)?;
        memory.release_vec(specials)?;
        if let Some(violation) = cyclic {
            // The ladder can advance only after all grants were returned.
            memory.release_vec(positions)?;
            memory.release_vec(components)?;
            return Err(TerminationError::Uncertified(violation));
        }
        let mut ranks = Vec::new();
        for &component in &components {
            meter.charge(1)?;
            memory.push(
                &mut ranks,
                u64::try_from(positions.len() - component)
                    .map_err(|_| StorageError::SizeOverflow)?,
            )?;
        }
        memory.release_vec(components)?;
        meter.charge(0)?;
        Ok((positions, ranks, existential_edges))
    })?;
    let report = AnalysisReport {
        work: meter.work,
        retained_bytes: memory.admitted_bytes(),
    };
    Ok(WaCertificate {
        account,
        program: identity,
        law: WA_LAW_VERSION,
        arity: N,
        positions,
        ranks,
        existential_edges,
        report,
    })
}

fn check_rank(
    ranks: &[u64],
    from: usize,
    to: usize,
    special: bool,
) -> Result<(), TerminationError> {
    if if special {
        ranks[from] < ranks[to]
    } else {
        ranks[from] <= ranks[to]
    } {
        Ok(())
    } else {
        Err(TerminationError::InvalidEvidence)
    }
}

fn atom<const N: usize>(
    program: &[DlClause<N>],
    position: SourcePosition,
) -> Result<&ClauseAtom<N>, TerminationError> {
    let clause = program
        .get(position.clause)
        .ok_or(TerminationError::InvalidEvidence)?;
    if position.slot >= N {
        return Err(TerminationError::InvalidEvidence);
    }
    if position.head {
        clause
            .head_disjuncts()
            .get(position.disjunct)
            .and_then(|head| head.atoms().get(position.atom))
            .ok_or(TerminationError::InvalidEvidence)
    } else if position.disjunct == 0 {
        clause
            .body()
            .get(position.atom)
            .ok_or(TerminationError::InvalidEvidence)
    } else {
        Err(TerminationError::InvalidEvidence)
    }
}

fn surface(term: &ClauseTerm) -> (&str, &str, &str) {
    match term {
        ClauseTerm::Iri(value) => ("<", value, ">"),
        ClauseTerm::Literal(value) => ("", value, ""),
        ClauseTerm::DefaultGraph | ClauseTerm::Var(_) => ("", "", ""),
    }
}
fn compare_term(
    left: &ClauseTerm,
    right: &ClauseTerm,
    meter: &mut Meter<'_>,
) -> Result<Ordering, TerminationError> {
    meter.charge(1)?;
    match (left.is_var(), right.is_var()) {
        (true, true) => return Ok(Ordering::Equal),
        (true, false) => return Ok(Ordering::Greater),
        (false, true) => return Ok(Ordering::Less),
        (false, false) => {}
    }
    let (a, b, c) = surface(left);
    let (d, e, f) = surface(right);
    let mut left = a.bytes().chain(b.bytes()).chain(c.bytes());
    let mut right = d.bytes().chain(e.bytes()).chain(f.bytes());
    loop {
        meter.charge(1)?;
        match (left.next(), right.next()) {
            (None, None) => return Ok(Ordering::Equal),
            (a, b) if a != b => return Ok(a.cmp(&b)),
            _ => {}
        }
    }
}
fn compare_position<const N: usize>(
    program: &[DlClause<N>],
    left: SourcePosition,
    right: SourcePosition,
    meter: &mut Meter<'_>,
) -> Result<Ordering, TerminationError> {
    meter.charge(1)?;
    let slot = left.slot.cmp(&right.slot);
    if slot != Ordering::Equal {
        return Ok(slot);
    }
    let left_terms = atom(program, left)?.terms();
    let right_terms = atom(program, right)?.terms();
    for index in 0..N {
        if index == left.slot {
            continue;
        }
        let order = compare_term(left_terms[index], right_terms[index], meter)?;
        if order != Ordering::Equal {
            return Ok(order);
        }
    }
    Ok(Ordering::Equal)
}
fn search<const N: usize>(
    program: &[DlClause<N>],
    positions: &[SourcePosition],
    position: SourcePosition,
    meter: &mut Meter<'_>,
) -> Result<Result<usize, usize>, TerminationError> {
    let (mut lo, mut hi) = (0, positions.len());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match compare_position(program, positions[mid], position, meter)? {
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
            Ordering::Equal => return Ok(Ok(mid)),
        }
    }
    Ok(Err(lo))
}
fn locate<const N: usize>(
    program: &[DlClause<N>],
    positions: &[SourcePosition],
    position: SourcePosition,
    meter: &mut Meter<'_>,
) -> Result<usize, TerminationError> {
    search(program, positions, position, meter)?.map_err(|_| TerminationError::InvalidEvidence)
}
fn source_positions<const N: usize, A: Admission + ?Sized>(
    program: &[DlClause<N>],
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<Vec<SourcePosition>, TerminationError> {
    let mut positions = Vec::new();
    walk_edges(program, meter, |from, to, _, meter| {
        for position in [from, to] {
            if let Err(at) = search(program, &positions, position, meter)? {
                meter.charge(positions.len() - at)?;
                memory.reserve_for_push(&mut positions)?;
                positions.insert(at, position);
            }
        }
        Ok(())
    })?;
    Ok(positions)
}
fn insert_sorted<T: Ord, A: Admission + ?Sized>(
    rows: &mut Vec<T>,
    value: T,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<(), TerminationError> {
    let (mut lo, mut hi) = (0, rows.len());
    while lo < hi {
        meter.charge(1)?;
        let mid = lo + (hi - lo) / 2;
        match rows[mid].cmp(&value) {
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
            Ordering::Equal => return Ok(()),
        }
    }
    meter.charge(rows.len() - lo)?;
    memory.reserve_for_push(rows)?;
    rows.insert(lo, value);
    Ok(())
}
fn compatibility<const N: usize>(
    program: &[DlClause<N>],
    positions: &[SourcePosition],
    meter: &mut Meter<'_>,
    mut emit: impl FnMut(usize, usize, &mut Meter<'_>) -> Result<(), TerminationError>,
) -> Result<(), TerminationError> {
    for (i, &left) in positions.iter().enumerate() {
        for (j, &right) in positions.iter().enumerate().skip(i + 1) {
            meter.charge(1)?;
            if left.slot != right.slot {
                continue;
            }
            let a = atom(program, left)?.terms();
            let b = atom(program, right)?.terms();
            let mut compatible = true;
            for slot in 0..N {
                meter.charge(1)?;
                if slot != left.slot
                    && !a[slot].is_var()
                    && !b[slot].is_var()
                    && compare_term(a[slot], b[slot], meter)? != Ordering::Equal
                {
                    compatible = false;
                    break;
                }
            }
            if compatible {
                emit(i, j, meter)?;
            }
        }
    }
    Ok(())
}
fn same_name(left: &str, right: &str, meter: &mut Meter<'_>) -> Result<bool, TerminationError> {
    if left.len() != right.len() {
        meter.charge(1)?;
        return Ok(false);
    }
    for (a, b) in left.bytes().zip(right.bytes()) {
        meter.charge(1)?;
        if a != b {
            return Ok(false);
        }
    }
    Ok(true)
}
fn walk_edges<const N: usize>(
    program: &[DlClause<N>],
    meter: &mut Meter<'_>,
    mut emit: impl FnMut(
        SourcePosition,
        SourcePosition,
        bool,
        &mut Meter<'_>,
    ) -> Result<(), TerminationError>,
) -> Result<(), TerminationError> {
    for (ci, clause) in program.iter().enumerate() {
        meter.charge(1)?;
        for (bi, body) in clause.body().iter().enumerate() {
            for (slot, term) in body.terms().into_iter().enumerate() {
                meter.charge(1)?;
                let Some(variable) = term.variable() else {
                    continue;
                };
                let from = SourcePosition {
                    clause: ci,
                    head: false,
                    disjunct: 0,
                    atom: bi,
                    slot,
                };
                let mut frontier = false;
                for (di, head) in clause.head_disjuncts().iter().enumerate() {
                    for (ai, head_atom) in head.atoms().iter().enumerate() {
                        for (hs, ht) in head_atom.terms().into_iter().enumerate() {
                            meter.charge(1)?;
                            if let Some(name) = ht.variable()
                                && same_name(variable, name, meter)?
                            {
                                frontier = true;
                                emit(
                                    from,
                                    SourcePosition {
                                        clause: ci,
                                        head: true,
                                        disjunct: di,
                                        atom: ai,
                                        slot: hs,
                                    },
                                    false,
                                    meter,
                                )?;
                            }
                        }
                    }
                }
                if !frontier {
                    continue;
                }
                for existential in clause.existentials() {
                    meter.charge(1)?;
                    for (di, head) in clause.head_disjuncts().iter().enumerate() {
                        for (ai, head_atom) in head.atoms().iter().enumerate() {
                            for (hs, ht) in head_atom.terms().into_iter().enumerate() {
                                meter.charge(1)?;
                                if let Some(name) = ht.variable()
                                    && same_name(existential, name, meter)?
                                {
                                    emit(
                                        from,
                                        SourcePosition {
                                            clause: ci,
                                            head: true,
                                            disjunct: di,
                                            atom: ai,
                                            slot: hs,
                                        },
                                        true,
                                        meter,
                                    )?;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    #[global_allocator]
    static ALLOCATOR: thin_rust_alloc_probe::CountingAllocator =
        thin_rust_alloc_probe::CountingAllocator;

    #[test]
    fn restricted_certificate_requires_the_schedule_that_blocks_the_reverse_witness() {
        const TYPE: &str = "https://example.org/type";
        const A: &str = "https://example.org/A";
        const B: &str = "https://example.org/B";
        const R: &str = "https://example.org/r";
        const S: &str = "https://example.org/s";
        let kind =
            |name, class| ClauseAtom::positive(ClauseTerm::var(name), TYPE, ClauseTerm::iri(class));
        let edge = |left, pred, right| {
            ClauseAtom::positive(ClauseTerm::var(left), pred, ClauseTerm::var(right))
        };
        let program = [
            DlClause::new(
                vec![HeadDisjunct::new(vec![edge("x", R, "y"), kind("y", B)])],
                vec!["y".into()],
                vec![kind("x", A)],
            ),
            DlClause::new(
                vec![HeadDisjunct::new(vec![edge("x", S, "y"), kind("y", A)])],
                vec!["y".into()],
                vec![kind("x", B)],
            ),
            DlClause::datalog(edge("y", S, "x"), vec![edge("x", R, "y")]),
        ];
        let limits = AnalysisLimits::default();
        assert!(matches!(
            prepare_jointly_acyclic(&program, Resident, limits, None),
            Err(TerminationError::JointUncertified { .. })
        ));
        assert!(matches!(
            prepare_restricted_jointly_acyclic(&program[..2], Resident, limits, None),
            Err(TerminationError::RestrictedJointUncertified { .. })
        ));
        let certified =
            prepare_restricted_jointly_acyclic(&program, Resident, limits, None).unwrap();
        assert_eq!(
            certified.certificate().required_schedule(),
            Some(ChaseSchedule::DatalogFirstV1)
        );
        let options = EvalOptions::default();
        assert!(matches!(
            certified.start_session_with_schedule(
                RelationStore::new(),
                &options,
                ChaseSchedule::Interleaved
            ),
            Err(ChaseError::Termination(TerminationError::ScheduleMismatch))
        ));
        let mut facts = RelationStore::new();
        facts
            .insert(
                "<https://example.org/input>",
                &format!("<{TYPE}>"),
                &format!("<{A}>"),
                "",
            )
            .unwrap();
        let outcome = certified.chase_with(facts, &options, None).unwrap();
        assert_eq!(outcome.schedule(), ChaseSchedule::DatalogFirstV1);
        assert_eq!(outcome.witnesses().witnesses().count(), 1);
        let work = certified.certificate().report().work;
        assert!(matches!(
            prepare_restricted_jointly_acyclic(
                &program,
                Resident,
                AnalysisLimits { work: work - 1 },
                None
            ),
            Err(TerminationError::WorkExhausted { .. })
        ));
        certified.close().unwrap();
    }

    fn rule() -> DlClause {
        let body = ClauseAtom::quad(
            ClauseTerm::var("x"),
            ClauseTerm::iri("https://example.org/p"),
            ClauseTerm::iri("https://example.org/C"),
            ClauseTerm::DefaultGraph,
        );
        let head = ClauseAtom::quad(
            ClauseTerm::var("x"),
            ClauseTerm::iri("https://example.org/q"),
            ClauseTerm::var("y"),
            ClauseTerm::DefaultGraph,
        );
        DlClause::new(vec![HeadDisjunct::atom(head)], vec!["y".into()], vec![body])
    }
    fn edb() -> RelationStore {
        let mut store = RelationStore::new();
        store
            .insert(
                "<https://example.org/a>",
                "<https://example.org/p>",
                "<https://example.org/C>",
                RelationStore::DEFAULT_GRAPH,
            )
            .unwrap();
        store
    }

    #[test]
    fn joint_admission_distinguishes_a_conjunctive_guard_from_a_witness_cycle() {
        let p = "https://example.org/p";
        let q = "https://example.org/q";
        let r = "https://example.org/r";
        let marker = ClauseTerm::iri("https://example.org/marker");
        let value = |name, pred| ClauseAtom::positive(ClauseTerm::var(name), pred, marker.clone());
        let pair = ClauseAtom::positive(ClauseTerm::var("x"), r, ClauseTerm::var("y"));
        let head = HeadDisjunct::new(vec![pair, value("y", p)]);
        let program = [DlClause::new(
            vec![head.clone()],
            vec!["y".into()],
            vec![value("x", p), value("x", q)],
        )];
        let cyclic = [DlClause::new(
            vec![head],
            vec!["y".into()],
            vec![value("x", p)],
        )];
        assert!(matches!(
            certify(&program),
            Err(TerminationError::Uncertified(_))
        ));
        assert!(matches!(
            prepare_jointly_acyclic(&cyclic, Resident, AnalysisLimits::default(), None),
            Err(TerminationError::JointUncertified { .. })
        ));

        let prepared =
            prepare_jointly_acyclic(&program, Resident, AnalysisLimits::default(), None).unwrap();
        let bound = prepared.certificate().report().work + prepared.verification().work;
        assert!(
            prepare_jointly_acyclic(&program, Resident, AnalysisLimits { work: bound }, None)
                .is_ok()
        );
        assert!(matches!(
            prepare_jointly_acyclic(&program, Resident, AnalysisLimits { work: bound - 1 }, None),
            Err(TerminationError::WorkExhausted { .. })
        ));
        let mut source = RelationStore::new();
        for predicate in [p, q] {
            source
                .insert(
                    "<https://example.org/a>",
                    &format!("<{predicate}>"),
                    "<https://example.org/marker>",
                    RelationStore::DEFAULT_GRAPH,
                )
                .unwrap();
        }
        let outcome = prepared
            .chase_with(source, &EvalOptions::default(), None)
            .unwrap();
        assert_eq!(
            outcome.termination().criterion(),
            Some(TerminationCriterion::JointlyAcyclic)
        );
        assert_eq!(outcome.witnesses().witnesses().count(), 1);
        assert_eq!(outcome.derived().len(), 2);
        prepared.close().unwrap();
    }

    /// Prepared admission reuses exact source proof while retaining native model and witness attribution.
    #[test]
    fn prepared_admission_reuses_evidence_without_changing_chase_results() {
        let program = [rule()];
        let evidence = certify(&program).unwrap();
        let original_work = evidence.report();
        let original_program = *evidence.program_identity();
        let original_summary = evidence.summary();
        let original_positions = evidence.positions().as_ptr();
        let original_ranks = evidence.ranks().as_ptr();
        let prepared = evidence
            .prepare(&program, AnalysisLimits::default(), None)
            .unwrap();
        let certificate = prepared.certificate();
        assert_eq!(certificate.criterion(), TerminationCriterion::WeaklyAcyclic);
        assert_eq!(certificate.law_version(), WA_LAW_VERSION);
        assert_eq!(certificate.program_identity(), &original_program);
        assert_eq!(certificate.summary(), original_summary);
        let wa = certificate.weakly_acyclic().expect("prepared WA evidence");
        assert_eq!(wa.positions().as_ptr(), original_positions);
        assert_eq!(wa.ranks().as_ptr(), original_ranks);
        let check_work = prepared.verification();
        for _ in 0..2 {
            let reference = super::super::chase(&program, edb()).unwrap();
            let reused = prepared
                .chase_with(edb(), &EvalOptions::default(), None)
                .unwrap();
            assert_eq!(
                reference.facts().facts_sorted(),
                reused.facts().facts_sorted()
            );
            assert_eq!(reference.derivations(), reused.derivations());
            assert_eq!(
                reference.witnesses().witnesses().collect::<Vec<_>>(),
                reused.witnesses().witnesses().collect::<Vec<_>>()
            );
            assert_eq!(reference.budget(), reused.budget());
            assert_eq!(prepared.certificate().report(), original_work);
            assert_eq!(prepared.verification(), check_work);
        }
        prepared.close().unwrap();
    }

    /// Independent checking rejects altered programs, missing/duplicate coordinates and false rank evidence.
    #[test]
    fn checker_rejects_forged_source_positions_ranks_and_identity() {
        let program = [rule()];
        for mutation in 0..6 {
            let mut evidence = certify(&program).unwrap();
            match mutation {
                0 => evidence.ranks.fill(0),
                1 => {
                    evidence.positions.pop();
                }
                2 => {
                    evidence.positions.push(evidence.positions[0]);
                }
                3 => {
                    evidence.positions[0].clause = usize::MAX;
                }
                4 => evidence.law += 1,
                _ => evidence.arity = 3,
            }
            assert!(
                evidence
                    .verify(&program, AnalysisLimits::default(), None)
                    .is_err()
            );
            evidence.close().unwrap();
        }
        let mut evidence = certify(&program).unwrap();
        let changed = [DlClause::datalog(
            ClauseAtom::quad(
                ClauseTerm::var("x"),
                ClauseTerm::iri("https://example.org/changed"),
                ClauseTerm::iri("https://example.org/C"),
                ClauseTerm::DefaultGraph,
            ),
            program[0].body().to_vec(),
        )];
        assert_eq!(
            evidence.verify(&changed, AnalysisLimits::default(), None),
            Err(TerminationError::ProgramMismatch)
        );
        evidence
            .verify(&program, AnalysisLimits::default(), None)
            .unwrap();
        evidence.close().unwrap();
    }

    #[derive(Debug)]
    struct StopAfter {
        polls: AtomicUsize,
        cut: usize,
    }
    impl StopSignal for StopAfter {
        fn stopped(&self) -> bool {
            self.polls.fetch_add(1, AtomicOrdering::Relaxed) >= self.cut
        }
    }

    /// Exact work ceilings admit the whole proof; one unit less and cancellation never certify a prefix.
    #[test]
    fn analysis_and_checker_work_boundaries_and_stops_are_typed() {
        let program = [rule()];
        let signal = StopAfter {
            polls: AtomicUsize::new(0),
            cut: usize::MAX,
        };
        let mut evidence =
            certify_with(&program, Resident, AnalysisLimits::default(), Some(&signal)).unwrap();
        let production = evidence.report().work;
        let polls = signal.polls.load(AtomicOrdering::Relaxed);
        let checked = evidence
            .verify(&program, AnalysisLimits::default(), None)
            .unwrap()
            .work;
        evidence
            .verify(&program, AnalysisLimits { work: checked }, None)
            .unwrap();
        assert!(matches!(
            evidence.verify(&program, AnalysisLimits { work: checked - 1 }, None),
            Err(TerminationError::WorkExhausted { .. })
        ));
        evidence.close().unwrap();
        certify_with(
            &program,
            Resident,
            AnalysisLimits { work: production },
            None,
        )
        .unwrap()
        .close()
        .unwrap();
        assert!(matches!(
            certify_with(
                &program,
                Resident,
                AnalysisLimits {
                    work: production - 1
                },
                None
            ),
            Err(TerminationError::WorkExhausted { .. })
        ));
        for cut in [0, polls / 2, polls - 1] {
            let stop = StopAfter {
                polls: AtomicUsize::new(0),
                cut,
            };
            assert!(matches!(
                certify_with(&program, Resident, AnalysisLimits::default(), Some(&stop)),
                Err(TerminationError::Stopped { .. })
            ));
        }
    }

    #[test]
    fn selector_planning_preserves_typed_refusal_and_the_original_account() {
        let rule = rule();
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let source = memory.string("unrelated admitted proof source").unwrap();
        let before = memory.admitted_bytes();
        let signal = StopAfter {
            polls: AtomicUsize::new(0),
            cut: usize::MAX,
        };
        let mut measure = Meter {
            work: 0,
            limits: AnalysisLimits::default(),
            stop: Some(&signal),
        };
        let plan = measure.plan(&rule, &mut memory).unwrap();
        let retained = memory.admitted_bytes() - before;
        drop(plan);
        memory.release_bytes(retained).unwrap();

        let mut exact = Meter {
            work: 0,
            limits: AnalysisLimits { work: measure.work },
            stop: None,
        };
        let plan = exact.plan(&rule, &mut memory).unwrap();
        assert_eq!(exact.work, measure.work);
        assert_eq!(memory.admitted_bytes() - before, retained);
        drop(plan);
        memory.release_bytes(retained).unwrap();

        let mut short = Meter {
            work: 0,
            limits: AnalysisLimits {
                work: measure.work - 1,
            },
            stop: None,
        };
        assert!(matches!(
            short.plan(&rule, &mut memory),
            Err(TerminationError::WorkExhausted { .. })
        ));
        assert_eq!(memory.admitted_bytes(), before);
        let stop = StopAfter {
            polls: AtomicUsize::new(0),
            cut: signal.polls.load(AtomicOrdering::Relaxed) / 2,
        };
        let mut canceled = Meter {
            work: 0,
            limits: AnalysisLimits::default(),
            stop: Some(&stop),
        };
        assert!(matches!(
            canceled.plan(&rule, &mut memory),
            Err(TerminationError::Stopped { work }) if work > 0
        ));
        assert_eq!(memory.admitted_bytes(), before);
        memory.release_string(source).unwrap();
        assert_eq!(memory.admitted_bytes(), 0);
    }

    struct Account {
        live: Rc<Cell<usize>>,
        peak: Rc<Cell<usize>>,
        cap: usize,
        refuse_refund: Rc<Cell<bool>>,
    }
    impl Admission for Account {
        fn resize(&mut self, bytes: usize) -> Result<(), StorageError> {
            if bytes > self.cap || (bytes < self.live.get() && self.refuse_refund.get()) {
                return Err(StorageError::AdmissionFailed);
            }
            self.live.set(bytes);
            self.peak.set(self.peak.get().max(bytes));
            Ok(())
        }
    }
    fn account(cap: usize) -> Account {
        Account {
            live: Rc::new(Cell::new(0)),
            peak: Rc::new(Cell::new(0)),
            cap,
            refuse_refund: Rc::new(Cell::new(false)),
        }
    }

    /// Original grants cover preparation, verification and retained proof; explicit close owns refunds.
    #[test]
    fn evidence_keeps_original_grants_and_reports_refund_failure() {
        let program = [rule()];
        let mut storage = account(usize::MAX);
        let live = storage.live.clone();
        let peak = storage.peak.clone();
        let evidence =
            certify_with(&program, &mut storage, AnalysisLimits::default(), None).unwrap();
        assert_eq!(live.get(), evidence.report().retained_bytes);
        let prepared = evidence
            .prepare(&program, AnalysisLimits::default(), None)
            .unwrap();
        assert_eq!(live.get(), prepared.certificate().report().retained_bytes);
        let needed = peak.get();
        prepared.close().unwrap();
        assert_eq!(live.get(), 0);
        let mut exact = account(needed);
        certify_with(&program, &mut exact, AnalysisLimits::default(), None)
            .unwrap()
            .prepare(&program, AnalysisLimits::default(), None)
            .unwrap()
            .close()
            .unwrap();
        let mut short = account(needed - 1);
        let result = certify_with(&program, &mut short, AnalysisLimits::default(), None)
            .and_then(|proof| proof.prepare(&program, AnalysisLimits::default(), None));
        assert!(matches!(
            result,
            Err(TerminationError::Storage(StorageError::AdmissionFailed))
        ));
        let mut failed_refund = account(usize::MAX);
        let retained = failed_refund.live.clone();
        let refuse = failed_refund.refuse_refund.clone();
        let evidence = certify_with(
            &program,
            &mut failed_refund,
            AnalysisLimits::default(),
            None,
        )
        .unwrap();
        let prepared = evidence
            .prepare(&program, AnalysisLimits::default(), None)
            .unwrap();
        refuse.set(true);
        assert_eq!(
            prepared.close(),
            Err(TerminationError::Storage(StorageError::AdmissionFailed))
        );
        assert!(retained.get() > 0);
        let mut conservative = account(usize::MAX);
        let held = conservative.live.clone();
        let evidence =
            certify_with(&program, &mut conservative, AnalysisLimits::default(), None).unwrap();
        let before = held.get();
        drop(evidence);
        assert_eq!(
            held.get(),
            before,
            "Drop does not silently attempt a fallible refund"
        );
    }

    /// Graph slots and multiple existential names obey the same WA law; no frontier invents only one family.
    #[test]
    fn graph_cycles_and_frontier_empty_multiple_witnesses_keep_their_law() {
        let cycle = [DlClause::new(
            vec![HeadDisjunct::atom(ClauseAtom::quad(
                ClauseTerm::var("g"),
                ClauseTerm::iri("https://example.org/p"),
                ClauseTerm::iri("https://example.org/C"),
                ClauseTerm::var("new"),
            ))],
            vec!["new".into()],
            vec![ClauseAtom::quad(
                ClauseTerm::var("x"),
                ClauseTerm::iri("https://example.org/p"),
                ClauseTerm::iri("https://example.org/C"),
                ClauseTerm::var("g"),
            )],
        )];
        assert!(matches!(
            certify(&cycle),
            Err(TerminationError::Uncertified(_))
        ));
        let independent = [DlClause::new(
            vec![HeadDisjunct::atom(ClauseAtom::quad(
                ClauseTerm::var("first"),
                ClauseTerm::iri("https://example.org/q"),
                ClauseTerm::var("second"),
                ClauseTerm::DefaultGraph,
            ))],
            vec!["first".into(), "second".into()],
            rule().body().to_vec(),
        )];
        let prepared = certify(&independent)
            .unwrap()
            .prepare(&independent, AnalysisLimits::default(), None)
            .unwrap();
        let result = prepared
            .chase_with(edb(), &EvalOptions::default(), None)
            .unwrap();
        assert_eq!(result.witnesses().len(), 2);
        prepared.close().unwrap();
    }

    /// Preparation and checker costs are measured separately; reuse performs neither analysis again.
    #[test]
    fn preparation_work_and_owned_allocation_measurements_are_reproducible() {
        for count in [1, 2, 4] {
            let program = vec![rule(); count];
            let run = || {
                let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
                let evidence = certify(&program).unwrap();
                let production = evidence.report();
                let prepared = evidence
                    .prepare(&program, AnalysisLimits::default(), None)
                    .unwrap();
                let checked = prepared.verification();
                let measured = window.close();
                prepared.close().unwrap();
                (production, checked, measured)
            };
            let (production, checked, memory) = run();
            assert_eq!(run(), (production, checked, memory));
            println!(
                "WA clauses {count}: production work {}, checker work {}, retained bytes {}, allocation calls {}, requested bytes {}, peak bytes {}",
                production.work,
                checked.work,
                production.retained_bytes,
                memory.allocations,
                memory.requested_bytes,
                memory.peak_working_bytes
            );
        }
    }
}
