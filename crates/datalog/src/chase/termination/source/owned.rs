// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Original-account access to the same source-bound chase executor.

use purrdf_lex::allocation::{Admission, Memory, OwnedAdmission};

use super::{SourceBinding, SourcePreparedChase, start_source_in};
use crate::chase::{
    ChaseAdvance, ChaseDerivation, ChaseError, ChaseFiring, ChaseOutcome, ChaseProofError,
    ChaseSession, ChaseTermination, SkolemRegistry, drive_chase_in,
};
use crate::seminaive::{BudgetReport, EvalOptions};
use crate::stop::StopSignal;
use crate::store::{Arity, RelationStore, ShapeFact, StoreShape, TermInterner};

impl<'p, A: Admission, const N: usize> SourcePreparedChase<'p, A, N>
where
    Arity<N>: StoreShape<N>,
{
    /// Consume the bound input while retaining the original account through
    /// suspended frames and the completed result. The native pass plans,
    /// delta indexes, private positive joins and head probes, paused outer frame,
    /// source receipt, witness registry and label buffers, staged facts,
    /// completed derivations and their projection, and new model rows and
    /// lexical terms use this account. Existing seed rows, spellings and
    /// secondary orders remain resident. Inherited dense row and lexical index
    /// capacity stays resident until growth replaces it. Owned probes admit new
    /// secondary object orders on demand and retain them with the model.
    /// Physical preparation does not change the logical join candidate count.
    ///
    /// # Errors
    /// Returns the original storage or execution refusal.
    pub fn start_owned(
        self,
        options: &EvalOptions,
    ) -> Result<OwnedSourceChaseSession<'p, A, N>, ChaseError> {
        self.start_owned_inner(options, false)
    }

    /// Start an owned execution that records the exact committed firing prefix.
    /// Premises and prefix storage share the original execution account.
    ///
    /// # Errors
    /// Returns the original storage or execution refusal.
    pub fn start_recorded_owned(
        self,
        options: &EvalOptions,
    ) -> Result<OwnedSourceChaseSession<'p, A, N>, ChaseError> {
        self.start_owned_inner(options, true)
    }

    fn start_owned_inner(
        self,
        options: &EvalOptions,
        record: bool,
    ) -> Result<OwnedSourceChaseSession<'p, A, N>, ChaseError> {
        let summary = self.certificate.summary();
        let mut admission = OwnedAdmission::new(self.certificate.into_refunded_account()?);
        let mut memory = Memory::new(&mut admission);
        let mut session = start_source_in(
            self.program,
            self.input,
            options,
            summary,
            self.binding,
            record,
            &mut memory,
        )?;
        session.model_preparation = Some(memory.boxed(crate::chase::ModelPreparation::default())?);
        session.state.model_terms = Some(crate::store::OwnedTermMint::default());
        session.live_bytes = memory.admitted_bytes();
        Ok(OwnedSourceChaseSession { session, admission })
    }
}

/// An original source-bound execution that owns its allocation account.
#[derive(Debug)]
pub struct OwnedSourceChaseSession<'p, A: Admission, const N: usize = 4>
where
    Arity<N>: StoreShape<N>,
{
    session: ChaseSession<'p, N>,
    admission: OwnedAdmission<A>,
}

/// A stopped or completed source-bound execution with the original account.
#[derive(Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "the returned continuation keeps its original frame and account without another heap owner"
)]
pub enum OwnedSourceChaseAdvance<'p, A: Admission, const N: usize = 4>
where
    Arity<N>: StoreShape<N>,
{
    /// The admitted result keeps the account until destruction.
    Complete(OwnedSourceChaseOutcome<A, N>),
    /// The same session can resume without replaying its work.
    Paused {
        /// The original stop or logical resource ceiling.
        reason: ChaseError,
        /// The continuation retains the same source, progress and account.
        session: OwnedSourceChaseSession<'p, A, N>,
    },
}

impl<'p, A: Admission, const N: usize> OwnedSourceChaseSession<'p, A, N>
where
    Arity<N>: StoreShape<N>,
{
    /// Borrow the exact committed prefix if this execution records it.
    #[must_use]
    pub fn recorded_prefix(&self) -> Option<(&[ChaseDerivation<N>], &[ChaseFiring<N>])> {
        self.session.recorded_prefix()
    }

    /// Verify the committed prefix against a supplied seed. The caller must
    /// first establish that the seed matches the original source receipt.
    ///
    /// # Errors
    /// Returns missing recording, invalid firing evidence or storage refusal.
    pub fn verify_recorded_prefix(
        &self,
        seed: RelationStore<TermInterner, N>,
    ) -> Result<(), ChaseProofError> {
        self.session.verify_recorded_prefix(seed)
    }

    /// Cumulative work and stored fact and term counts.
    #[must_use]
    pub fn budget(&self) -> BudgetReport {
        self.session.budget()
    }

    /// The original immutable source and specialization receipt.
    #[must_use]
    pub fn source_binding(&self) -> &SourceBinding {
        self.session
            .source_binding()
            .expect("the source receipt is installed before admitting execution")
    }

    /// Continue with the original limits, retaining the session only on stop.
    ///
    /// # Errors
    /// Returns the original operational or budget refusal.
    pub fn advance(
        self,
        stop: Option<&dyn StopSignal>,
    ) -> Result<OwnedSourceChaseAdvance<'p, A, N>, ChaseError> {
        self.advance_inner(stop, false)
    }

    /// Resume the same executor against caller-replaceable cumulative ceilings.
    ///
    /// # Errors
    /// Returns an operational error with its original cause.
    pub fn advance_with(
        mut self,
        options: &EvalOptions,
        stop: Option<&dyn StopSignal>,
    ) -> Result<OwnedSourceChaseAdvance<'p, A, N>, ChaseError> {
        self.session.state.options = *options;
        self.session.state.meter.limit = options.max_join_steps();
        self.advance_inner(stop, true)
    }

    fn advance_inner(
        self,
        stop: Option<&dyn StopSignal>,
        retain_budget: bool,
    ) -> Result<OwnedSourceChaseAdvance<'p, A, N>, ChaseError> {
        let Self {
            session,
            mut admission,
        } = self;
        Ok(
            match drive_chase_in(session, stop, retain_budget, &mut admission)? {
                ChaseAdvance::Complete(outcome) => {
                    OwnedSourceChaseAdvance::Complete(OwnedSourceChaseOutcome {
                        outcome,
                        _admission: admission,
                    })
                }
                ChaseAdvance::Paused { reason, session } => OwnedSourceChaseAdvance::Paused {
                    reason,
                    session: Self { session, admission },
                },
            },
        )
    }
}

/// The completed source-bound model and the account of its admitted payloads.
#[derive(Debug)]
pub struct OwnedSourceChaseOutcome<A: Admission, const N: usize = 4>
where
    Arity<N>: StoreShape<N>,
{
    outcome: ChaseOutcome<N>,
    // Drops after the admitted payloads. No getter can detach their ownership.
    _admission: OwnedAdmission<A>,
}

impl<A: Admission, const N: usize> OwnedSourceChaseOutcome<A, N>
where
    Arity<N>: StoreShape<N>,
{
    /// Borrow the completed model.
    #[must_use]
    pub fn facts(&self) -> &RelationStore<TermInterner, N> {
        self.outcome.facts()
    }

    /// Borrow derived facts in commit order.
    #[must_use]
    pub fn derived(&self) -> &[ShapeFact<N>] {
        self.outcome.derived()
    }

    /// Borrow the committed facts with their authored source clauses.
    #[must_use]
    pub fn derivations(&self) -> &[ChaseDerivation<N>] {
        self.outcome.derivations()
    }

    #[cfg(test)]
    pub(super) fn derivation_backing_bytes(&self) -> usize {
        self.outcome.derivations.capacity() * size_of::<ChaseDerivation<N>>()
    }

    /// Borrow the original witness registry.
    #[must_use]
    pub fn witnesses(&self) -> &SkolemRegistry {
        self.outcome.witnesses()
    }

    /// Read the cumulative execution budget.
    #[must_use]
    pub fn budget(&self) -> BudgetReport {
        self.outcome.budget()
    }

    /// The native termination evidence summary.
    #[must_use]
    pub fn termination(&self) -> &ChaseTermination {
        self.outcome.termination()
    }

    /// The original immutable source and specialization receipt.
    #[must_use]
    pub fn source_binding(&self) -> &SourceBinding {
        self.outcome
            .source_binding()
            .expect("the source receipt survives completion")
    }
}
