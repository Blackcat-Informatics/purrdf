// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{convert::Infallible, fmt, num::NonZeroUsize};

use purrdf_core::{DatasetView, FallibleDatasetView};
use purrdf_lex::allocation::{Ceiling, Memory};
use purrdf_sparql_eval::engine::{FallibleSelectCursor, PreparedSelectCursor};
use purrdf_sparql_eval::eval::{SelectCompletion, SelectRow};
use purrdf_sparql_eval::scratch::SolutionTerm;
use purrdf_sparql_eval::solution::VarSchema;
use purrdf_sparql_eval::{EvalError, FallibleSparqlError};

use crate::page_select::{SelectPlan, SourceTerms};
use crate::{Error, Limits, PageCompletion, WriteError, WriteReceipt, results_capnp as wire};

/// Why a SELECT cursor did not produce a publishable page.
#[derive(Debug)]
#[non_exhaustive]
pub enum CursorPageError<Query, Read = Infallible> {
    /// The original failure from advancing or settling the cursor.
    Source(Query),
    /// Admission or the original backing fault while resolving a cell.
    Preparation(Error<Read>),
    /// An encoding refusal or emission failure.
    Write(WriteError),
}

impl<Query: fmt::Display, Read: fmt::Display> fmt::Display for CursorPageError<Query, Read> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(error) => write!(out, "result cursor failed: {error}"),
            Self::Preparation(error) => write!(out, "cannot prepare result page: {error}"),
            Self::Write(error) => fmt::Display::fmt(error, out),
        }
    }
}

impl<Query: std::error::Error + 'static, Read: std::error::Error + 'static> std::error::Error
    for CursorPageError<Query, Read>
{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(error) => Some(error),
            Self::Preparation(error) => Some(error),
            Self::Write(error) => Some(error),
        }
    }
}

/// Failure of a page backed by an operationally fallible SELECT cursor.
pub type FallibleCursorPageError<D> = CursorPageError<
    FallibleSparqlError<<D as FallibleDatasetView>::Error, <D as FallibleDatasetView>::Evidence>,
    <D as DatasetView>::ReadError,
>;

trait Cursor<'data, D: DatasetView + Sync> {
    type Failure;
    fn schema(&self) -> &VarSchema;
    fn next(&mut self) -> Result<Option<SelectRow<'_, 'data, D>>, Self::Failure>;
    fn completion(&mut self) -> Result<SelectCompletion, Self::Failure>;
}

impl<'data, D, R> Cursor<'data, D> for PreparedSelectCursor<'_, 'data, D, R>
where
    D: DatasetView<ReadError = Infallible> + Sync,
{
    type Failure = EvalError;
    fn schema(&self) -> &VarSchema {
        self.schema()
    }
    fn next(&mut self) -> Result<Option<SelectRow<'_, 'data, D>>, Self::Failure> {
        self.next_row()
    }
    fn completion(&mut self) -> Result<SelectCompletion, Self::Failure> {
        Ok(self.settle()?.completion)
    }
}

impl<'data, D: FallibleDatasetView + Sync, R> Cursor<'data, D>
    for FallibleSelectCursor<'_, 'data, D, R>
{
    type Failure = FallibleSparqlError<D::Error, D::Evidence>;
    fn schema(&self) -> &VarSchema {
        self.schema()
    }
    fn next(&mut self) -> Result<Option<SelectRow<'_, 'data, D>>, Self::Failure> {
        self.next_row()
    }
    fn completion(&mut self) -> Result<SelectCompletion, Self::Failure> {
        Ok(self.settle()?.query.completion)
    }
}

fn write_cursor<'data, D: DatasetView + Sync + 'data, C: Cursor<'data, D>>(
    cursor: &mut C,
    rows: NonZeroUsize,
    ordinal: u64,
    target: &mut wire::page::Builder<'_>,
    limits: Limits,
) -> Result<WriteReceipt, CursorPageError<C::Failure, D::ReadError>> {
    let mut ceiling = Ceiling(limits.working_bytes);
    let mut memory = Memory::new(&mut ceiling);
    #[allow(
        clippy::redundant_closure_for_method_calls,
        reason = "The evaluator exposes columns without requiring a dependency on the algebra crate."
    )]
    let variables = cursor
        .schema()
        .vars()
        .iter()
        .map(|variable| variable.as_str());
    let mut plan =
        SelectPlan::new(variables, limits, &mut memory).map_err(CursorPageError::Preparation)?;
    let mut cache = SourceTerms::default();
    let mut final_status = None;
    for _ in 0..rows.get() {
        if let Some(row) = cursor.next().map_err(CursorPageError::Source)? {
            plan.open_row(row.cells().len())
                .map_err(CursorPageError::Preparation)?;
            for cell in row.cells() {
                match *cell {
                    Some(SolutionTerm::Existing(id)) => {
                        plan.push_existing(row.context().dataset, id, &mut cache, &mut memory)
                    }
                    Some(SolutionTerm::Computed(id)) => {
                        plan.push_value(Some(row.context().scratch.computed_value(id)), &mut memory)
                    }
                    None => plan.push_value(None, &mut memory),
                }
                .map_err(CursorPageError::Preparation)?;
            }
            if let Some(cause) = row.context().dataset.read_error() {
                return Err(CursorPageError::Preparation(Error::View(cause)));
            }
            plan.close_row(&mut memory)
                .map_err(CursorPageError::Preparation)?;
        } else {
            final_status = Some(cursor.completion().map_err(CursorPageError::Source)?);
            break;
        }
    }
    cache
        .release(&mut memory)
        .map_err(CursorPageError::Preparation)?;
    let completion = final_status
        .as_ref()
        .map_or(PageCompletion::Continued, PageCompletion::from);
    plan.write(ordinal, completion, target, &mut memory)
        .map_err(CursorPageError::Write)
}

/// Write the next bounded page of a prepared SELECT cursor.
///
/// A full page leaves the cursor un-settled and declares continuation.
/// The next page can certify completion with no rows. Callers that need the
/// auxiliary graph produced by evaluation use the retained result entry.
///
/// # Errors
/// Preserves the original query failure, admission refusal or encoding
/// failure. On error, discard the target and cursor. The cursor may already
/// have delivered rows that were never published by this call.
pub fn write_select_cursor_page<D, R>(
    cursor: &mut PreparedSelectCursor<'_, '_, D, R>,
    rows: NonZeroUsize,
    ordinal: u64,
    target: &mut wire::page::Builder<'_>,
    limits: Limits,
) -> Result<WriteReceipt, CursorPageError<EvalError>>
where
    D: DatasetView<ReadError = Infallible> + Sync,
{
    write_cursor(cursor, rows, ordinal, target, limits)
}

/// Write the next page of a SELECT cursor whose backing reads can fail.
///
/// A full page does not settle the cursor. Only an actual terminal source
/// checkpoint can certify completeness.
///
/// # Errors
/// Keeps the cursor's source, query and cell read causes typed. On failure,
/// discard the target and cursor. No completed page receipt is returned.
pub fn write_fallible_select_cursor_page<D: FallibleDatasetView + Sync, R>(
    cursor: &mut FallibleSelectCursor<'_, '_, D, R>,
    rows: NonZeroUsize,
    ordinal: u64,
    target: &mut wire::page::Builder<'_>,
    limits: Limits,
) -> Result<WriteReceipt, FallibleCursorPageError<D>> {
    write_cursor(cursor, rows, ordinal, target, limits)
}

impl<Query, Read> purrdf_hash::error::StructuredError for CursorPageError<Query, Read>
where
    Query: purrdf_hash::error::StructuredError,
    Read: purrdf_hash::error::StructuredError,
{
    purrdf_hash::error_visit! {
        Source(cause) => "capnp-cursor-source" { "cause" => Cause(cause) },
        Preparation(cause) => "capnp-cursor-preparation" { "cause" => Cause(cause) },
        Write(cause) => "capnp-cursor-write" { "cause" => Cause(cause) },
    }
}
