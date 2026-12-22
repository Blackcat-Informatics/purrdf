// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Public result boundary for operationally fallible SPARQL execution.
//!
//! A final ready checkpoint yields a completeness certificate for a
//! complete answer. A governed resource trip yields retained partial answers
//! with their bound, the typed trip and both operation receipts. A failed
//! operational read invalidates any rows computed from the unavailable data.
//! Rows materialized at this boundary own their storage independently of the
//! query's scratch term arena.

use crate::{RetainedEvidence, RetainedSparqlResult};
use purrdf_core::{RdfDiagnostic, TrippedGovernor};

use crate::governed::PartialAnswers;

/// The public return type for a query over an operationally fallible view.
pub type FallibleSparqlResult<OperationalError, Evidence> =
    Result<CompleteSparqlResult<Evidence>, FallibleSparqlError<OperationalError, Evidence>>;

/// A governed query result over an operationally fallible view.
pub type GovernedFallibleSparqlResult<OperationalError, Evidence> =
    Result<GovernedFallibleOutcome<Evidence>, FallibleSparqlError<OperationalError, Evidence>>;

/// The answer from a governed query whose backing view remained ready.
#[derive(Debug, Clone)]
pub enum GovernedFallibleOutcome<Evidence> {
    /// Every answer produced by an execution that finished.
    Complete(CompleteSparqlResult<Evidence>),
    /// The bounds on an answer when a resource governor stopped the query.
    Incomplete {
        /// The resource governor that stopped the execution.
        tripped: TrippedGovernor,
        /// The partial answer and what its rows bound.
        partial: PartialAnswers<crate::RetainedPartialSparqlResult>,
        /// The view and governor receipts at the final ready checkpoint.
        evidence: Evidence,
    },
}

impl<Evidence: purrdf_hash::error::StructuredError> purrdf_hash::error::StructuredError
    for GovernedFallibleOutcome<Evidence>
{
    purrdf_hash::error_visit! {
        Complete(complete) => "sparql-fallible-complete" {
            "result" => Record(&complete.result), "evidence" => Record(&*complete.evidence),
        },
        Incomplete { tripped, partial, evidence } => "sparql-fallible-incomplete" {
            "tripped" => Record(tripped), "partial" => Record(partial),
            "evidence" => Record(evidence),
        },
    }
}

impl<Evidence> GovernedFallibleOutcome<Evidence> {
    /// Borrow the paired receipts for this answer.
    #[must_use]
    pub fn evidence(&self) -> &Evidence {
        match self {
            Self::Complete(complete) => &complete.evidence,
            Self::Incomplete { evidence, .. } => evidence,
        }
    }

    /// Require a complete answer and return the entire outcome on truncation.
    ///
    /// # Errors
    /// Returns the incomplete answer, including its typed trip and evidence.
    pub fn into_complete(self) -> Result<CompleteSparqlResult<Evidence>, Self> {
        match self {
            Self::Complete(complete) => Ok(complete),
            incomplete @ Self::Incomplete { .. } => Err(incomplete),
        }
    }

    pub(crate) fn from_trip<OperationalError>(
        tripped: TrippedGovernor,
        partial: PartialAnswers<crate::RetainedPartialSparqlResult>,
        evidence: Evidence,
    ) -> GovernedFallibleSparqlResult<OperationalError, Evidence> {
        if matches!(tripped, TrippedGovernor::Stopped { .. }) {
            return Err(FallibleSparqlError::BudgetExhausted {
                tripped,
                partial,
                evidence,
            });
        }
        Ok(Self::Incomplete {
            tripped,
            partial,
            evidence,
        })
    }
}

/// A caller-owned value and its exact final operational receipt, used by scoped
/// visitors and measured EXPLAIN. The value may be published only after this
/// complete read boundary returns `Ok`.
pub type FallibleScopedResult<R, OperationalError, Evidence> =
    Result<(R, Evidence), FallibleSparqlError<OperationalError, Evidence>>;

/// A fully materialized SPARQL result whose backing view reached a final ready
/// checkpoint.
///
/// The wrapper is the completeness certificate: the evaluator never constructs it
/// from internal partial rows. `evidence` records the deterministic resources and
/// lazy requests consumed by this exact execution.
#[derive(Debug, Clone)]
pub struct CompleteSparqlResult<Evidence> {
    /// The complete dataset-independent SPARQL result.
    pub result: RetainedSparqlResult,
    /// Deterministic operational evidence captured after result materialization.
    pub evidence: RetainedEvidence<Evidence>,
}

impl<Evidence: purrdf_hash::error::StructuredError> purrdf_hash::error::StructuredError
    for CompleteSparqlResult<Evidence>
{
    purrdf_hash::error_visit! {
        @record self { result, evidence } => "sparql-complete" {
            "result" => Record(&self.result),
            "evidence" => Record(&*self.evidence),
        }
    }
}

impl<Evidence> CompleteSparqlResult<Evidence> {
    /// Decompose the completeness certificate into result and evidence.
    #[must_use]
    pub fn into_parts(self) -> (RetainedSparqlResult, RetainedEvidence<Evidence>) {
        (self.result, self.evidence)
    }
}

/// An allocation-free engine control refusal, including before the first
/// workspace account exists. This preserves the exact static cause without
/// constructing diagnostic text under a refused allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum QueryControlFailure {
    /// The required allocation owner was not supplied.
    Unpriced(&'static str),
    /// A concrete live layout cannot be represented.
    LayoutOverflow,
    /// The native diagnostic formatter violated its contract.
    DiagnosticFormatting,
    /// The shared account stopped after retaining its original source cause.
    WorkspaceStopped,
    /// The supplied configuration is invalid for this entry and no allocation
    /// owner exists to retain a rendered diagnostic.
    Configuration(&'static str),
}

impl QueryControlFailure {
    pub(crate) fn from_eval_error(error: &crate::EvalError) -> Option<Self> {
        match error {
            crate::EvalError::WorkspaceUnpriced(value) => Some(Self::Unpriced(value)),
            crate::EvalError::WorkspaceBoundOverflow => Some(Self::LayoutOverflow),
            crate::EvalError::UnstableNativeDiagnostic => Some(Self::DiagnosticFormatting),
            crate::EvalError::WorkspaceStopped => Some(Self::WorkspaceStopped),
            _ => None,
        }
    }

    /// The evaluator error a physical failure stands for; a configuration
    /// refusal carries its own static text and has none.
    fn as_eval_error(self) -> Option<crate::EvalError> {
        match self {
            Self::Configuration(_) => None,
            Self::Unpriced(value) => Some(crate::EvalError::WorkspaceUnpriced(value)),
            Self::LayoutOverflow => Some(crate::EvalError::WorkspaceBoundOverflow),
            Self::DiagnosticFormatting => Some(crate::EvalError::UnstableNativeDiagnostic),
            Self::WorkspaceStopped => Some(crate::EvalError::WorkspaceStopped),
        }
    }

    /// Stable machine-readable identity without a rendered allocation.
    #[must_use]
    pub fn diagnostic_code(self) -> &'static str {
        let Some(error) = self.as_eval_error() else {
            return "native-sparql-config-refused";
        };
        error
            .diagnostic_code()
            .expect("every static control failure has a diagnostic code")
    }
}

impl std::fmt::Display for QueryControlFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self, self.as_eval_error()) {
            (_, Some(error)) => std::fmt::Display::fmt(&error, f),
            (Self::Configuration(message), None) => {
                write!(f, "invalid evaluation configuration: {message}")
            }
            (_, None) => Ok(()),
        }
    }
}

impl std::error::Error for QueryControlFailure {}

impl purrdf_hash::error::StructuredError for QueryControlFailure {
    purrdf_hash::error_visit! {
        Unpriced(construct) => "sparql-control-unpriced" { "construct" => Text(construct) },
        LayoutOverflow => "sparql-control-layout-overflow" {},
        DiagnosticFormatting => "sparql-control-diagnostic-formatting" {},
        WorkspaceStopped => "sparql-control-workspace-stopped" {},
        Configuration(message) => "sparql-control-configuration" { "message" => Text(message) },
    }
}

/// A query over a [`FallibleDatasetView`](purrdf_core::FallibleDatasetView) that did not
/// reach a complete result.
///
/// # Why this type carries no `PartialEq`/`Eq`
///
/// [`Self::BudgetExhausted`] carries a materialized [`RetainedSparqlResult`],
/// which is deliberately not comparable: its graph variant retains a dataset owner,
/// whose equality is a dataset isomorphism question rather than a derive. Comparing
/// two of these values was never the right test anyway: a test asserts the
/// *discriminant* and the evidence, both
/// of which are still comparable on their own.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum FallibleSparqlError<OperationalError, Evidence> {
    /// Parsing or evaluation failed while the view itself remained operational.
    Query {
        /// The ordinary parse/evaluation diagnostic.
        diagnostic: crate::RetainedDiagnostic,
        /// Deterministic evidence captured at the final ready checkpoint.
        evidence: Evidence,
    },
    /// The view refused admission or failed operationally. This variant takes
    /// precedence over any evaluator error derived after data became unavailable.
    Operational {
        /// The typed refusal or read error; an existing sticky root takes precedence.
        error: OperationalError,
        /// Deterministic evidence at the failure boundary.
        evidence: Evidence,
    },
    /// A real engine allocator refused construction. This static outcome needs
    /// no fresh diagnostic allocation, including at the first account boundary.
    AllocationFailed {
        /// The engine allocation that could not be constructed.
        construct: &'static str,
        /// Backend-owned or previously admitted evidence at the checkpoint.
        evidence: Evidence,
    },
    /// An engine control invariant refused the operation without allocating text.
    ControlFailure {
        /// Exact typed, allocation-free engine cause.
        failure: QueryControlFailure,
        /// Backend-owned or previously admitted evidence.
        evidence: Evidence,
    },
    /// A host stop in a governed query or a governor trip at a
    /// complete-only entry point. Any certified partial answers travel with
    /// the trip and final ready receipt.
    BudgetExhausted {
        /// The governor that stopped the execution.
        tripped: TrippedGovernor,
        /// What the rows the execution reached bound, materialized.
        partial: PartialAnswers<crate::RetainedPartialSparqlResult>,
        /// Deterministic evidence at the final ready checkpoint. On the governed lane
        /// this is a
        /// [`GovernedEvidence`](crate::GovernedEvidence), so the governor accounting
        /// that produced the trip travels with the view's own evidence.
        evidence: Evidence,
    },
}

/// The view's root cause and receipt are borrowed as their own structured values,
/// so a caller-defined operational error is inspected without being formatted.
impl<OperationalError, Evidence> purrdf_hash::error::StructuredError
    for FallibleSparqlError<OperationalError, Evidence>
where
    OperationalError: purrdf_hash::error::StructuredError,
    Evidence: purrdf_hash::error::StructuredError,
{
    purrdf_hash::error_visit! {
        Query { diagnostic, evidence } => "sparql-fallible-query" {
            "cause" => Cause(diagnostic), "evidence" => Record(evidence),
        },
        Operational { error, evidence } => "sparql-fallible-operational" {
            "cause" => Cause(error), "evidence" => Record(evidence),
        },
        AllocationFailed { construct, evidence } => "sparql-fallible-allocation-failed" {
            "construct" => Text(construct), "evidence" => Record(evidence),
        },
        ControlFailure { failure, evidence } => "sparql-fallible-control" {
            "cause" => Cause(failure), "evidence" => Record(evidence),
        },
        BudgetExhausted { tripped, partial, evidence } => "sparql-fallible-budget-exhausted" {
            "tripped" => Record(tripped), "partial" => Record(partial),
            "evidence" => Record(evidence),
        },
    }
}

impl<OperationalError, Evidence> FallibleSparqlError<OperationalError, Evidence> {
    /// Transform the operation receipt without changing the outcome or root cause.
    /// Diagnostics, partial payloads and their original allocation owners move
    /// unchanged. The closure consumes only the receipt, so callers can compose
    /// or project governed evidence without mirroring the error variants.
    pub fn map_evidence<V>(
        self,
        map: impl FnOnce(Evidence) -> V,
    ) -> FallibleSparqlError<OperationalError, V> {
        match self {
            Self::Query {
                diagnostic,
                evidence,
            } => FallibleSparqlError::Query {
                diagnostic,
                evidence: map(evidence),
            },
            Self::Operational { error, evidence } => FallibleSparqlError::Operational {
                error,
                evidence: map(evidence),
            },
            Self::AllocationFailed {
                construct,
                evidence,
            } => FallibleSparqlError::AllocationFailed {
                construct,
                evidence: map(evidence),
            },
            Self::ControlFailure { failure, evidence } => FallibleSparqlError::ControlFailure {
                failure,
                evidence: map(evidence),
            },
            Self::BudgetExhausted {
                tripped,
                partial,
                evidence,
            } => FallibleSparqlError::BudgetExhausted {
                tripped,
                partial,
                evidence: map(evidence),
            },
        }
    }

    /// Borrow the deterministic evidence carried by every non-complete outcome.
    #[must_use]
    pub const fn evidence(&self) -> &Evidence {
        match self {
            Self::Query { evidence, .. }
            | Self::Operational { evidence, .. }
            | Self::AllocationFailed { evidence, .. }
            | Self::ControlFailure { evidence, .. }
            | Self::BudgetExhausted { evidence, .. } => evidence,
        }
    }

    /// Borrow the operational root cause, when the view failed.
    #[must_use]
    pub const fn operational_error(&self) -> Option<&OperationalError> {
        match self {
            Self::Query { .. }
            | Self::AllocationFailed { .. }
            | Self::ControlFailure { .. }
            | Self::BudgetExhausted { .. } => None,
            Self::Operational { error, .. } => Some(error),
        }
    }

    /// Borrow the ordinary query diagnostic, when parsing/evaluation failed while
    /// the view remained ready.
    #[must_use]
    pub fn diagnostic(&self) -> Option<&RdfDiagnostic> {
        match self {
            Self::Query { diagnostic, .. } => Some(diagnostic.diagnostic()),
            Self::Operational { .. }
            | Self::AllocationFailed { .. }
            | Self::ControlFailure { .. }
            | Self::BudgetExhausted { .. } => None,
        }
    }

    /// The governor that stopped the execution, when one did.
    #[must_use]
    pub const fn tripped(&self) -> Option<TrippedGovernor> {
        match self {
            Self::Query { .. }
            | Self::Operational { .. }
            | Self::AllocationFailed { .. }
            | Self::ControlFailure { .. } => None,
            Self::BudgetExhausted { tripped, .. } => Some(*tripped),
        }
    }

    /// Borrow the certified partial answers, when a governor stopped the execution.
    #[must_use]
    pub const fn partial_answers(
        &self,
    ) -> Option<&PartialAnswers<crate::RetainedPartialSparqlResult>> {
        match self {
            Self::Query { .. }
            | Self::Operational { .. }
            | Self::AllocationFailed { .. }
            | Self::ControlFailure { .. } => None,
            Self::BudgetExhausted { partial, .. } => Some(partial),
        }
    }
}

impl<OperationalError: std::fmt::Display, Evidence> std::fmt::Display
    for FallibleSparqlError<OperationalError, Evidence>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Query { diagnostic, .. } => diagnostic.fmt(f),
            Self::Operational { error, .. } => write!(f, "operational query failure: {error}"),
            Self::AllocationFailed { construct, .. } => {
                write!(f, "engine allocation failed: {construct}")
            }
            Self::ControlFailure { failure, .. } => failure.fmt(f),
            Self::BudgetExhausted { tripped, .. } => {
                write!(f, "query budget exhausted: {tripped}")
            }
        }
    }
}

impl<OperationalError, Evidence> std::error::Error
    for FallibleSparqlError<OperationalError, Evidence>
where
    OperationalError: std::error::Error + 'static,
    Evidence: std::fmt::Debug,
{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Query { diagnostic, .. } => Some(diagnostic),
            Self::Operational { error, .. } => Some(error),
            Self::ControlFailure { failure, .. } => Some(failure),
            // A tripped governor is a typed outcome, not an error with a cause: there is
            // no underlying failure to point at, and inventing one would report a
            // bounded query as a broken one.
            Self::BudgetExhausted { .. } | Self::AllocationFailed { .. } => None,
        }
    }
}
