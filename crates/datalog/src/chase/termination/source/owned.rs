// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Original-account access to the same source-bound chase executor.

use purrdf_lex::allocation::{Admission, Memory, OwnedAdmission};

use super::{SourceBinding, SourcePreparedChase, start_source_in};
use crate::chase::{
    ChaseAdvance, ChaseDerivation, ChaseError, ChaseOutcome, ChaseSession, ChaseTermination,
    SkolemRegistry, drive_chase_in,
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
    /// delta indexes, paused outer frame, source receipt, witness registry
    /// and label buffers, and derived-fact projection are admitted by this
    /// account. The input and model store, join and head bindings, and other
    /// payloads remain resident.
    ///
    /// # Errors
    /// Returns the original storage or execution refusal.
    pub fn start_owned(
        self,
        options: &EvalOptions,
    ) -> Result<OwnedSourceChaseSession<'p, A, N>, ChaseError> {
        let summary = self.certificate.summary();
        let mut admission = OwnedAdmission::new(self.certificate.into_refunded_account()?);
        let session = start_source_in(
            self.program,
            self.input,
            options,
            summary,
            self.binding,
            false,
            &mut Memory::new(&mut admission),
        )?;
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
