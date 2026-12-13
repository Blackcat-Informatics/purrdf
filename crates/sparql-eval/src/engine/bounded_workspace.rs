// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Certified workspace admission for a bounded operational read session.
//!
//! Plan preparation belongs to its caller's bounded plan cache. This admission
//! covers execution, simultaneous intermediate bags, and owned result staging.
//! The returned guard must stay alive through the engine's complete result drain.

use purrdf_core::{DatasetView, RdfDiagnostic, WorkspaceReservation};
use purrdf_sparql_algebra::Query;

use crate::EvalError;
use crate::workspace::QueryWorkspace;

fn diagnostic(error: &EvalError) -> RdfDiagnostic {
    RdfDiagnostic::error(
        super::eval_diagnostic_code(error, "native-sparql-query-eval"),
        error.to_string(),
    )
}

/// Admission keeps operational causes typed until the caller selects its egress.
pub(super) enum AdmissionError<E> {
    Query(RdfDiagnostic),
    Evaluation(EvalError),
    Operational(E),
    AllocationFailed(&'static str),
}

type AdmissionResult<D, T> = Result<T, AdmissionError<<D as DatasetView>::ReadError>>;

impl<E> From<EvalError> for AdmissionError<E> {
    fn from(error: EvalError) -> Self {
        match error {
            EvalError::AllocationFailed { construct } => Self::AllocationFailed(construct),
            error => Self::Evaluation(error),
        }
    }
}

impl<E: std::fmt::Display> AdmissionError<E> {
    /// Project either cause into the resident diagnostic boundary; operational
    /// callers keep the typed variant instead of using this lossy projection.
    pub(super) fn into_diagnostic(self) -> RdfDiagnostic {
        match self {
            Self::Query(error) => error,
            Self::Evaluation(error) => diagnostic(&error),
            Self::Operational(error) => diagnostic(&EvalError::source_read(error)),
            Self::AllocationFailed(construct) => {
                diagnostic(&EvalError::AllocationFailed { construct })
            }
        }
    }
}

/// Fixed governor/report scaffolding is admitted before constructing its heap
/// owner. Resident monomorphs retain the same zero-sized no-op reservation.
pub(crate) enum ReportingWorkspace<R, E> {
    Resident {
        _reservation: R,
    },
    Bounded {
        owner: QueryWorkspace<E>,
        _reservation: Option<R>,
    },
}

impl<R, E: Clone + std::error::Error + Send + Sync + 'static> ReportingWorkspace<R, E> {
    pub(super) fn capability(&self) -> crate::WorkspaceCapability {
        match self {
            Self::Resident { .. } => crate::WorkspaceCapability::default(),
            Self::Bounded { owner, .. } => owner.capability(),
        }
    }
    /// Reporting and execution charge the same account and latch the same
    /// first typed source refusal. The borrowed resident guard stays at ingress.
    pub(crate) fn execution(&self) -> QueryWorkspace<E> {
        match self {
            Self::Resident { .. } => QueryWorkspace::resident(),
            Self::Bounded { owner, .. } => owner.clone(),
        }
    }
    pub(super) fn failure(&self) -> Option<E> {
        match self {
            Self::Resident { .. } => None,
            Self::Bounded { owner, .. } => owner.take_failure(),
        }
    }
}

pub(super) fn reserve_reporting<D: DatasetView>(
    view: &D,
) -> AdmissionResult<
    D,
    ReportingWorkspace<impl WorkspaceReservation<Error = D::ReadError> + '_, D::ReadError>,
> {
    reserve_reporting_with(view, || view.reserve_workspace(0), None)
}

pub(super) fn reserve_governed_reporting<'a, D: DatasetView>(
    view: &'a D,
    governors: &crate::QueryGovernors,
) -> AdmissionResult<
    D,
    ReportingWorkspace<impl WorkspaceReservation<Error = D::ReadError> + 'a, D::ReadError>,
> {
    reserve_reporting_with(view, || view.reserve_workspace(0), live_limit(governors))
}

pub(super) fn reserve_governed_cursor_reporting<'a, D: purrdf_core::CursorDatasetView>(
    view: &'a D,
    governors: Option<&crate::QueryGovernors>,
) -> AdmissionResult<
    D,
    ReportingWorkspace<impl WorkspaceReservation<Error = D::ReadError> + Send + 'a, D::ReadError>,
> {
    reserve_reporting_with(
        view,
        || view.cursor_reserve_workspace(0),
        governors.and_then(live_limit),
    )
}

fn live_limit(governors: &crate::QueryGovernors) -> Option<u64> {
    governors.caller_ceiling(purrdf_core::ResourceDimension::LiveBytes)
}

fn reserve_reporting_with<D: DatasetView, R>(
    view: &D,
    reserve: impl FnOnce() -> Result<R, D::ReadError>,
    live_limit: Option<u64>,
) -> AdmissionResult<D, ReportingWorkspace<R, D::ReadError>> {
    if view.storage_live_budget().is_none() {
        let reservation = reserve().map_err(AdmissionError::Operational)?;
        return match live_limit {
            None => Ok(ReportingWorkspace::Resident {
                _reservation: reservation,
            }),
            Some(limit) => Ok(ReportingWorkspace::Bounded {
                owner: QueryWorkspace::owned_with_live_limit(
                    purrdf_core::dataset_view::NoopReservation::owned(),
                    0,
                    Some(limit),
                )?,
                _reservation: Some(reservation),
            }),
        };
    }
    // Only concrete engine controls belong to this initial certificate. The
    // provider's owned factory self-accounts its erased reservation box. Variable
    // request metadata and invocation records use child grants before growth.
    let total = QueryWorkspace::<D::ReadError>::control_bytes_with_live(live_limit.is_some())?;
    let reservation = view
        .reserve_owned_workspace(total)
        .ok_or(EvalError::WorkspaceUnpriced(
            "a view without owned reporting admission",
        ))?
        .map_err(AdmissionError::Operational)?;
    Ok(ReportingWorkspace::Bounded {
        owner: QueryWorkspace::owned_with_live_limit(reservation, 0, live_limit)?,
        _reservation: None,
    })
}

/// A scoped execution permit. Bounded execution shares the original reporting
/// account; an unbounded provider's borrowed zero-byte permit still has operational
/// meaning and remains alive until the final checkpoint.
pub(super) struct ExecutionWorkspace<R, E> {
    owner: QueryWorkspace<E>,
    reservation: Option<R>,
}

impl<R, E> std::ops::Deref for ExecutionWorkspace<R, E> {
    type Target = QueryWorkspace<E>;

    fn deref(&self) -> &Self::Target {
        &self.owner
    }
}

/// Start the actual execution phase without creating another bounded account.
/// The source can refuse even an unbounded zero-byte permit before any data read.
pub(super) fn reserve_execution<D: DatasetView>(
    view: &D,
    owner: QueryWorkspace<D::ReadError>,
) -> AdmissionResult<
    D,
    ExecutionWorkspace<impl WorkspaceReservation<Error = D::ReadError> + '_, D::ReadError>,
> {
    reserve_execution_with(view, owner, || view.reserve_workspace(0))
}

fn reserve_execution_with<D: DatasetView, R>(
    view: &D,
    owner: QueryWorkspace<D::ReadError>,
    reserve: impl FnOnce() -> Result<R, D::ReadError>,
) -> AdmissionResult<D, ExecutionWorkspace<R, D::ReadError>> {
    let reservation = view
        .storage_live_budget()
        .is_none()
        .then(reserve)
        .transpose()
        .map_err(AdmissionError::Operational)?;
    Ok(ExecutionWorkspace { owner, reservation })
}

impl<R, E> ExecutionWorkspace<R, E> {
    pub(super) fn into_parts(self) -> (QueryWorkspace<E>, Option<R>) {
        (self.owner, self.reservation)
    }
}

/// The original admission account with a transferable operational permit.
pub(super) fn reserve_cursor<D: purrdf_core::CursorDatasetView>(
    view: &D,
) -> AdmissionResult<
    D,
    ExecutionWorkspace<impl WorkspaceReservation<Error = D::ReadError> + Send + '_, D::ReadError>,
> {
    reserve_cursor_execution(view, reserve_owner(view)?)
}

pub(super) fn reserve_cursor_execution<D: purrdf_core::CursorDatasetView>(
    view: &D,
    owner: QueryWorkspace<D::ReadError>,
) -> AdmissionResult<
    D,
    ExecutionWorkspace<impl WorkspaceReservation<Error = D::ReadError> + Send + '_, D::ReadError>,
> {
    reserve_execution_with(view, owner, || view.cursor_reserve_workspace(0))
}

/// Admit before converting even a query constant to an owned lookup key. Every
/// subsequent execution allocation is covered by the grown reservation.
/// Resident views retain their zero-sized reservation and ordinary fast path.
pub(super) fn reserve<'a, D: DatasetView>(
    view: &'a D,
    query: &Query,
    has_substitutions: bool,
    options: &super::QueryOptions<'_, '_>,
) -> Result<
    ExecutionWorkspace<impl WorkspaceReservation<Error = D::ReadError> + 'a, D::ReadError>,
    RdfDiagnostic,
> {
    reserve_with_error(view, query, has_substitutions, options)
        .map_err(AdmissionError::into_diagnostic)
}

/// The shared admission path before an operational caller publishes its receipt.
pub(super) fn reserve_with_error<'a, D: DatasetView>(
    view: &'a D,
    _query: &Query,
    _has_substitutions: bool,
    _options: &super::QueryOptions<'_, '_>,
) -> AdmissionResult<
    D,
    ExecutionWorkspace<impl WorkspaceReservation<Error = D::ReadError> + 'a, D::ReadError>,
> {
    reserve_execution(view, reserve_owner(view)?)
}

fn reserve_owner<D: DatasetView>(view: &D) -> AdmissionResult<D, QueryWorkspace<D::ReadError>> {
    if view.storage_live_budget().is_none() {
        return Ok(QueryWorkspace::resident());
    }
    let controls = QueryWorkspace::<D::ReadError>::control_bytes()?;
    let reservation = view
        .reserve_owned_workspace(controls)
        .ok_or(EvalError::WorkspaceUnpriced(
            "a view without owned workspace admission",
        ))?
        .map_err(AdmissionError::Operational)?;
    QueryWorkspace::owned(reservation, 0).map_err(AdmissionError::from)
}
