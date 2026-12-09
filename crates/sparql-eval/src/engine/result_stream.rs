// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A prepared SELECT cursor written as SPARQL Results one row at a time.

use super::PreparedSelectCursor;
use crate::eval::SelectCompletion;
use purrdf_core::DatasetView;
use purrdf_core::TermValue;
use purrdf_core::sink::{TextSink, WriterDrain};
use purrdf_sparql_results::{
    ItsDeclaration, ProvenanceNamespace, ResultProvenance, SolutionsWriter, SparqlResultsFormat,
    StreamOutcome,
};

/// Why a SELECT cursor did not become a complete results document.
///
/// Whatever the variant, the bytes already written are a prefix: the document tail is
/// written only after the cursor settles as complete, so an unfinished document is never
/// well formed and the caller discards the target.
#[derive(Debug)]
#[non_exhaustive]
#[expect(
    clippy::large_enum_variant,
    reason = "the results error retains its original native owners inline, so a refusal needs no allocation"
)]
pub enum SelectStreamError {
    /// Producing a row, or settling the cursor, failed. The original evaluation failure.
    Evaluation(crate::EvalError),
    /// A row or the document could not be encoded, or the sink failed. The same
    /// typed error the resident writer reports for the same row.
    Serialize(purrdf_sparql_results::Error),
    /// The cursor ended without delivering every row: a governor tripped, or the
    /// consumer had stopped it.
    Incomplete(SelectCompletion),
}

impl core::fmt::Display for SelectStreamError {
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

impl std::error::Error for SelectStreamError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Evaluation(error) => Some(error),
            Self::Serialize(error) => Some(error),
            Self::Incomplete(_) => None,
        }
    }
}

impl From<crate::EvalError> for SelectStreamError {
    fn from(error: crate::EvalError) -> Self {
        Self::Evaluation(error)
    }
}

impl From<purrdf_sparql_results::Error> for SelectStreamError {
    fn from(error: purrdf_sparql_results::Error) -> Self {
        Self::Serialize(error)
    }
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
    /// dropped before the next is read, so resident memory is one row plus the
    /// writer's fixed state and the sink's staging window, whatever the result size.
    /// The cursor is consumed to its end: call this on a cursor that has not yet been
    /// read, or the document omits the rows already taken.
    ///
    /// `its` states whether an XML document's root declares the ITS namespace; the
    /// resident writer declares it exactly when some row holds a directional literal,
    /// so pass [`ItsDeclaration::Declare`] for a result that may. Other formats ignore
    /// it. CSV and TSV carry no provenance, so a non-empty `provenance` is reported
    /// dropped there.
    ///
    /// # Errors
    ///
    /// [`SelectStreamError::Evaluation`] for a failure while producing a row or
    /// settling, [`SelectStreamError::Serialize`] for an encoding refusal or a failing
    /// `writer`, and [`SelectStreamError::Incomplete`] when a governor ended the
    /// cursor early. In each case the document is unfinished and no closing bytes are
    /// written; a refusal during row production is never reported as complete output.
    pub fn write_results(
        &mut self,
        format: SparqlResultsFormat,
        provenance: &ResultProvenance,
        namespace: Option<&ProvenanceNamespace>,
        its: ItsDeclaration,
        writer: &mut dyn std::io::Write,
    ) -> Result<StreamOutcome, SelectStreamError> {
        let variables: Vec<String> = self
            .schema()
            .vars()
            .iter()
            .map(|variable| variable.as_str().to_owned())
            .collect();
        let mut drain = WriterDrain(writer);
        let mut sink = TextSink::to_drain(&mut drain);
        let dropped =
            self.stream_rows(format, &variables, provenance, namespace, its, &mut sink)?;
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

    fn stream_rows(
        &mut self,
        format: SparqlResultsFormat,
        variables: &[String],
        provenance: &ResultProvenance,
        namespace: Option<&ProvenanceNamespace>,
        its: ItsDeclaration,
        sink: &mut TextSink<'_>,
    ) -> Result<bool, SelectStreamError> {
        let mut writer =
            SolutionsWriter::begin(format, variables, provenance, namespace, its, sink)?;
        let mut cells: Vec<Option<TermValue>> = Vec::with_capacity(variables.len());
        while let Some(row) = self.next_row()? {
            cells.clear();
            for cell in row.cells() {
                cells.push(match cell {
                    Some(term) => Some(
                        row.context()
                            .scratch
                            .try_value_of(row.context().dataset, *term)
                            .map_err(crate::EvalError::source_read)?,
                    ),
                    None => None,
                });
            }
            writer.write_row(&cells)?;
            if writer.sink_failed() {
                break;
            }
        }
        // A failed sink reports its own error from `finish`; the tail is not written
        // into it. Otherwise the tail follows only a complete settlement.
        if !writer.sink_failed() {
            let settlement = self.settle()?;
            if !matches!(settlement.completion, SelectCompletion::Complete) {
                return Err(SelectStreamError::Incomplete(settlement.completion));
            }
        }
        Ok(writer.finish()?)
    }
}
