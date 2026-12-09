// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A prepared SELECT cursor written as SPARQL Results one row at a time.
//!
//! One driver serves both cursor kinds: the ordinary [`PreparedSelectCursor`] and the
//! [`FallibleSelectCursor`] over a source whose reads can fail.

use super::{FallibleSelectCursor, PreparedSelectCursor};
use crate::eval::SelectCompletion;
use purrdf_core::sink::{TextSink, WriterDrain};
use purrdf_core::{DatasetView, TermValue};
use purrdf_sparql_results::{
    ProvenanceNamespace, ResultProvenance, SolutionsWriter, SparqlResultsFormat, StreamOutcome,
};

/// Why a SELECT cursor did not become a complete results document.
///
/// `E` is the failure the cursor reports while producing rows: [`crate::EvalError`] for a
/// [`PreparedSelectCursor`] and the typed [`crate::FallibleSparqlError`] for a
/// [`FallibleSelectCursor`]. Whatever the variant, the document is unfinished: the writer
/// returns this error instead of an outcome, and the caller discards the target, because
/// part of the document may already have reached it. JSON and XML tails are written only
/// after the cursor settles as complete, so a failed JSON or XML document is cut short;
/// CSV and TSV have no tail, so a failed one is a valid-looking prefix of rows and only
/// the returned error says it is incomplete.
#[derive(Debug)]
#[non_exhaustive]
#[expect(
    clippy::large_enum_variant,
    reason = "the results error retains its original native owners inline, so a refusal needs no allocation"
)]
pub enum SelectStreamError<E = crate::EvalError> {
    /// Producing a row, or settling the cursor, failed: the cursor's original failure,
    /// unchanged.
    Evaluation(E),
    /// A row or the document could not be encoded, or the sink failed. The same
    /// typed error the resident writer reports for the same row.
    Serialize(purrdf_sparql_results::Error),
    /// The cursor ended without delivering every row: a governor tripped, or the
    /// consumer had stopped it.
    Incomplete(SelectCompletion),
}

impl<E: core::fmt::Display> core::fmt::Display for SelectStreamError<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Evaluation(error) => write!(f, "SELECT row production failed: {error}"),
            Self::Serialize(error) => write!(f, "SELECT results write failed: {error}"),
            Self::Incomplete(completion) => write!(
                f,
                "SELECT cursor ended before its last row ({completion:?}); the results document is incomplete"
            ),
        }
    }
}

impl<E: purrdf_hash::error::StructuredError> purrdf_hash::error::StructuredError
    for SelectStreamError<E>
{
    purrdf_hash::error_visit! {
        Evaluation(error) => "sparql-select-stream-evaluation" { "cause" => Cause(error) },
        Serialize(error) => "sparql-select-stream-serialize" { "cause" => Cause(error) },
        Incomplete(completion) => "sparql-select-stream-incomplete" { "completion" => Record(completion) },
    }
}

impl<E: std::error::Error + 'static> std::error::Error for SelectStreamError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Evaluation(error) => Some(error),
            Self::Serialize(error) => Some(error),
            Self::Incomplete(_) => None,
        }
    }
}

impl<E> From<purrdf_sparql_results::Error> for SelectStreamError<E> {
    fn from(error: purrdf_sparql_results::Error) -> Self {
        Self::Serialize(error)
    }
}

/// The error of a fallible cursor's streamed write.
pub type FallibleSelectStreamError<D> = SelectStreamError<
    crate::FallibleSparqlError<
        <D as purrdf_core::FallibleDatasetView>::Error,
        <D as purrdf_core::FallibleDatasetView>::Evidence,
    >,
>;

/// What the one driver needs of a cursor.
trait RowSource {
    /// The failure the cursor reports while producing rows or settling.
    type Failure;

    fn variable_names(&self) -> Vec<String>;

    /// Read the next row into `cells`; `false` when the cursor has no more rows.
    fn next_values(&mut self, cells: &mut Vec<Option<TermValue>>) -> Result<bool, Self::Failure>;

    fn settle_completion(&mut self) -> Result<SelectCompletion, Self::Failure>;
}

fn names(schema: &crate::solution::VarSchema) -> Vec<String> {
    schema
        .vars()
        .iter()
        .map(|variable| variable.as_str().to_owned())
        .collect()
}

impl<D: DatasetView<ReadError = std::convert::Infallible> + Sync, R> RowSource
    for PreparedSelectCursor<'_, '_, D, R>
{
    type Failure = crate::EvalError;

    fn variable_names(&self) -> Vec<String> {
        names(self.schema())
    }

    fn next_values(&mut self, cells: &mut Vec<Option<TermValue>>) -> Result<bool, Self::Failure> {
        self.next_row_values(cells)
    }

    fn settle_completion(&mut self) -> Result<SelectCompletion, Self::Failure> {
        Ok(self.settle()?.completion)
    }
}

impl<D: purrdf_core::FallibleDatasetView + Sync, R> RowSource
    for FallibleSelectCursor<'_, '_, D, R>
{
    type Failure = crate::FallibleSparqlError<D::Error, D::Evidence>;

    fn variable_names(&self) -> Vec<String> {
        names(self.schema())
    }

    fn next_values(&mut self, cells: &mut Vec<Option<TermValue>>) -> Result<bool, Self::Failure> {
        self.next_row_values(cells)
    }

    fn settle_completion(&mut self) -> Result<SelectCompletion, Self::Failure> {
        Ok(self.settle()?.query.completion)
    }
}

/// The one driver: write what is left of `source` as a results document into `writer`.
#[expect(
    clippy::result_large_err,
    reason = "the results error retains its original native owners inline, so a refusal needs no allocation"
)]
fn write_document<S: RowSource>(
    source: &mut S,
    format: SparqlResultsFormat,
    provenance: &ResultProvenance,
    namespace: Option<&ProvenanceNamespace>,
    writer: &mut dyn std::io::Write,
) -> Result<StreamOutcome, SelectStreamError<S::Failure>> {
    let variables = source.variable_names();
    let mut drain = WriterDrain(writer);
    let mut sink = TextSink::to_drain(&mut drain);
    let dropped = stream_rows(source, format, &variables, provenance, namespace, &mut sink)?;
    let finished = sink
        .finish()
        .map_err(|error| purrdf_sparql_results::Error::Write {
            kind: error.kind(),
            cause: error,
        })?;
    Ok(StreamOutcome {
        bytes_written: finished.written,
        provenance_dropped: dropped,
    })
}

#[expect(
    clippy::result_large_err,
    reason = "the results error retains its original native owners inline, so a refusal needs no allocation"
)]
fn stream_rows<S: RowSource>(
    source: &mut S,
    format: SparqlResultsFormat,
    variables: &[String],
    provenance: &ResultProvenance,
    namespace: Option<&ProvenanceNamespace>,
    sink: &mut TextSink<'_>,
) -> Result<bool, SelectStreamError<S::Failure>> {
    let mut writer = SolutionsWriter::begin(format, variables, provenance, namespace, sink)?;
    let mut cells: Vec<Option<TermValue>> = Vec::with_capacity(variables.len());
    while source
        .next_values(&mut cells)
        .map_err(SelectStreamError::Evaluation)?
    {
        writer.write_row(&cells)?;
        if writer.sink_failed() {
            break;
        }
    }
    // A sink that has failed is not read further and the cursor is not settled; the
    // sink's own error is returned when it is finished, and `finish` below only pushes
    // into a sink that discards. Otherwise the tail follows a complete settlement.
    if !writer.sink_failed() {
        let completion = source
            .settle_completion()
            .map_err(SelectStreamError::Evaluation)?;
        if !matches!(completion, SelectCompletion::Complete) {
            return Err(SelectStreamError::Incomplete(completion));
        }
    }
    Ok(writer.finish()?)
}

#[expect(
    clippy::result_large_err,
    reason = "the results error retains its original native owners inline, so a refusal needs no allocation"
)]
impl<D: DatasetView<ReadError = std::convert::Infallible> + Sync, R>
    PreparedSelectCursor<'_, '_, D, R>
{
    /// Write the rest of this SELECT as a SPARQL Results document into `writer`, one
    /// row at a time.
    ///
    /// The bytes equal those of [`purrdf_sparql_results::serialize_into`] over the
    /// resident result of the same query and data. Each row is converted, encoded and
    /// dropped before the next is read, so the serialization overhead is one row plus the
    /// writer's fixed state and the sink's staging window, whatever the result size. The
    /// cursor's own evaluation working set is not bounded by this: an `ORDER BY`, an
    /// aggregate or a path retains its rows and keys as usual.
    /// The cursor is consumed to its end: call this on a cursor that has not yet been
    /// read, or the document omits the rows already taken. CSV and TSV carry no
    /// provenance, so a non-empty `provenance` is reported dropped there.
    ///
    /// # Errors
    ///
    /// [`SelectStreamError::Evaluation`] for a failure while producing a row or
    /// settling, [`SelectStreamError::Serialize`] for an encoding refusal or a failing
    /// `writer`, and [`SelectStreamError::Incomplete`] when a governor ended the
    /// cursor early. In each case the document is unfinished and the caller must check
    /// the result and discard the target, since rows may already have been written. JSON
    /// and XML closing bytes are written only after a complete settlement; CSV and TSV
    /// have none, so for them the returned error is the only sign of an incomplete
    /// document. A refusal during row production is never reported as success.
    pub fn write_results(
        &mut self,
        format: SparqlResultsFormat,
        provenance: &ResultProvenance,
        namespace: Option<&ProvenanceNamespace>,
        writer: &mut dyn std::io::Write,
    ) -> Result<StreamOutcome, SelectStreamError> {
        write_document(self, format, provenance, namespace, writer)
    }
}

#[expect(
    clippy::result_large_err,
    reason = "the results error retains its original native owners inline, so a refusal needs no allocation"
)]
impl<D: purrdf_core::FallibleDatasetView + Sync, R> FallibleSelectCursor<'_, '_, D, R> {
    /// Write the rest of this SELECT as a SPARQL Results document into `writer`, one
    /// row at a time, over a source whose reads can fail.
    ///
    /// The bytes and the bounded residency are those of
    /// [`PreparedSelectCursor::write_results`]. A source failure while producing a row, in
    /// the middle of the stream included, is returned unchanged as
    /// [`SelectStreamError::Evaluation`] holding the typed [`crate::FallibleSparqlError`]
    /// the cursor itself reports. As for the ordinary cursor, the caller discards the
    /// target on error.
    ///
    /// # Errors
    ///
    /// As [`PreparedSelectCursor::write_results`], with the cursor's typed fallible error.
    pub fn write_results(
        &mut self,
        format: SparqlResultsFormat,
        provenance: &ResultProvenance,
        namespace: Option<&ProvenanceNamespace>,
        writer: &mut dyn std::io::Write,
    ) -> Result<StreamOutcome, FallibleSelectStreamError<D>> {
        write_document(self, format, provenance, namespace, writer)
    }
}
