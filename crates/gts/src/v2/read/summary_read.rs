// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io;

#[cfg(test)]
mod tests;

use super::{GraphReader, InitialReadEvidence, ReadGraph, read_with_observations};
use crate::v2::fields::push;
use crate::v2::sparse;
use crate::v2::{
    DIGEST_LENGTH, FrameType, RangeGraph, RangeReadError, RangeReason, RangeScope, ReadError,
    ReadLimits, SignatureInputs, SummaryEvidence, SummaryPlan, SummaryTest,
};

/// Select candidate rows of one graph using a summary of a closed segment.
#[derive(Clone, Copy, Debug)]
pub struct SummaryGraphQuery<'a> {
    /// Offset just after the segment's closing locator.
    pub segment_end: u64,
    /// File-relative ordinal of the segment containing the summary.
    pub segment: u64,
    /// Effective identifier of the summary to probe.
    pub summary_id: &'a [u8; DIGEST_LENGTH],
    /// Default graph or the named graph IRI.
    pub graph: Option<&'a str>,
    /// The predicate range or term occurrence for which to select rows.
    pub test: SummaryTest<'a>,
}

/// Result of a filtered graph scan using one summary.
#[derive(Debug)]
#[non_exhaustive]
pub struct SummaryGraphScan {
    /// Selection applied to the graph scan.
    pub plan: SummaryPlan,
    /// Verified segment and index placement available before any refusal.
    pub scope: Option<RangeScope>,
    /// Candidate rows before suppression and exact predicate or term matching.
    pub outcome: Result<RangeGraph, RangeReason>,
    /// The holder's failure when the range outcome is `RangeReason::Read`.
    pub read_error: Option<io::Error>,
}

/// A host failure while selecting or scanning a graph by summary.
#[derive(Debug)]
#[non_exhaustive]
pub enum SummaryScanError {
    /// The selected membership filter could not be decoded for probing.
    Probe(ReadError),
    /// The range scan could not produce an outcome.
    Range(RangeReadError),
}

impl core::fmt::Display for SummaryScanError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Probe(error) => error.fmt(f),
            Self::Range(error) => error.fmt(f),
        }
    }
}

purrdf_lex::error_source!(SummaryScanError { Probe, Range });

impl purrdf_hash::error::StructuredError for SummaryScanError {
    purrdf_hash::error_visit! {
        Probe(cause) => "gts-v2-summary-scan-probe" { "cause" => Cause(cause) },
        Range(cause) => "gts-v2-summary-scan-range" { "cause" => Cause(cause) },
    }
}

/// Selection evidence bound to the immutable bytes of a completed GTS read.
pub struct SummaryRead<'a> {
    bytes: &'a [u8],
    limits: ReadLimits,
    summaries: Vec<SummaryEvidence<'a>>,
    segments: Vec<SummarySegment>,
    rows: Vec<SummaryRow>,
}

purrdf_hash::debug_non_exhaustive!(['a] SummaryRead<'a> {});

pub(in crate::v2) struct SummarySegment {
    pub ordinal: u64,
    pub start: u64,
    pub end: u64,
}

/// A row count and reference admitted at an ordinary position of the original read.
#[derive(Debug)]
pub(in crate::v2) struct SummaryRow {
    pub segment: u64,
    pub position: u64,
    pub offset: u64,
    pub count: u64,
    pub kind: FrameType,
    pub reference: Option<u64>,
}

impl<'a> SummaryRead<'a> {
    /// Read an immutable image under the stated limits and signature trust.
    ///
    /// The original whole read pays all charges for the evidence, including
    /// signature checks. Incomplete framing yields no selection evidence.
    ///
    /// # Errors
    /// Returns a whole-read or evidence allocation failure at its byte position.
    #[expect(
        clippy::result_large_err,
        reason = "preserve the whole reader's typed failure without allocating an error"
    )]
    pub fn read(
        bytes: &'a [u8],
        limits: ReadLimits,
        signatures: &SignatureInputs<'_>,
    ) -> Result<Self, ReadError> {
        let observations = InitialReadEvidence {
            summary_rows: true,
            ..InitialReadEvidence::default()
        };
        let mut checked = Self::from_evidence(bytes, limits, Vec::new(), Vec::new(), Vec::new());
        if let ReadGraph::Second(mut graph) =
            read_with_observations(bytes, limits, signatures, None, observations)?
            && let Some(rows) = graph.summary_rows.take()
        {
            for (ordinal, extent) in graph.segment_extents() {
                push(
                    &mut checked.segments,
                    SummarySegment {
                        ordinal,
                        start: extent.start as u64,
                        end: extent.end as u64,
                    },
                )
                .map_err(|error| ReadError {
                    offset: extent.start,
                    failure: error.into(),
                })?;
            }
            checked.summaries = graph.summaries;
            checked.rows = rows;
        }
        Ok(checked)
    }

    pub(in crate::v2) const fn from_evidence(
        bytes: &'a [u8],
        limits: ReadLimits,
        summaries: Vec<SummaryEvidence<'a>>,
        segments: Vec<SummarySegment>,
        rows: Vec<SummaryRow>,
    ) -> Self {
        Self {
            bytes,
            limits,
            summaries,
            segments,
            rows,
        }
    }

    /// The admitted summaries and comparison outcomes of the completed read.
    #[must_use]
    pub fn summaries(&self) -> &[SummaryEvidence<'a>] {
        &self.summaries
    }

    /// Scan candidate rows of one graph under the original read limits.
    ///
    /// The scan reads its own immutable source. A verified exclusion skips
    /// covered row bodies. Missing or inapplicable evidence scans every
    /// candidate frame. Rows may still require exact matching against the test.
    ///
    /// # Errors
    /// Returns a membership probe or range resource failure.
    #[expect(
        clippy::result_large_err,
        reason = "preserve the typed probe and range failure without allocating an error"
    )]
    pub fn scan(&self, query: SummaryGraphQuery<'_>) -> Result<SummaryGraphScan, SummaryScanError> {
        self.scan_observed(query, |_, _| {})
    }

    #[expect(
        clippy::result_large_err,
        reason = "preserve the typed probe and range failure without allocating an error"
    )]
    fn scan_observed(
        &self,
        query: SummaryGraphQuery<'_>,
        mut observe: impl FnMut(u64, u64),
    ) -> Result<SummaryGraphScan, SummaryScanError> {
        let segment = self
            .segments
            .get(
                self.segments
                    .partition_point(|part| part.ordinal < query.segment),
            )
            .filter(|part| part.ordinal == query.segment && part.end == query.segment_end);
        let evidence = segment.and_then(|part| {
            self.summaries
                .iter()
                .find(|summary| {
                    summary.segment() == part.ordinal
                        && summary.identifier().as_ref() == Some(query.summary_id)
                })
                .map(|summary| (part, summary))
        });
        let mut plan = match evidence {
            Some((_, summary)) => summary
                .select(&query.test)
                .map_err(SummaryScanError::Probe)?,
            None => SummaryPlan::FULL_SCAN,
        };
        let pruning = evidence.map(|(segment, _)| {
            let from = self
                .rows
                .partition_point(|row| row.segment < segment.ordinal);
            let count = self.rows[from..].partition_point(|row| row.segment == segment.ordinal);
            sparse::SummaryPruning {
                segment_start: segment.start,
                rows: &self.rows[from..from + count],
                plan: &mut plan,
            }
        });
        let reader = |offset: u64, output: &mut [u8]| {
            let start = usize::try_from(offset).ok();
            let source = start
                .and_then(|start| {
                    let end = start.checked_add(output.len())?;
                    self.bytes.get(start..end)
                })
                .ok_or(io::ErrorKind::UnexpectedEof)?;
            observe(offset, output.len() as u64);
            output.copy_from_slice(source);
            Ok(())
        };
        let (scope, (outcome, read_error)) = sparse::scan_summary_graph(
            self.bytes.len() as u64,
            query,
            self.limits.second_generation,
            reader,
            pruning,
        )
        .map_err(SummaryScanError::Range)?;
        if outcome.is_err() {
            plan = SummaryPlan::FULL_SCAN;
        }
        Ok(SummaryGraphScan {
            plan,
            scope,
            outcome,
            read_error,
        })
    }
}

impl GraphReader<'_, '_> {
    pub(super) fn with_summary_rows(mut self, enabled: bool) -> Self {
        self.graph.summary_rows = enabled.then(Vec::new);
        self
    }
}
