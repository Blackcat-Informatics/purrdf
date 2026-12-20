// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Closing observations retained only for a restarted writer.

use purrdf_core::StopSignal;
use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_lex::allocation::try_boxed;

use crate::v2::canonical::{CompactContent, ReadLabellingError};
use crate::v2::index::{IndexContent, TypeRuns};
use crate::v2::range::Range;
use crate::v2::sealing::SealingInputs;
use crate::v2::{
    DIGEST_LENGTH, FrameType, Profile, ReadGraph, ReadLimits, RebuildState, SignatureInputs,
};

use super::{
    GraphReader, InitialReadEvidence, RdfGraph, ReadError, ReadFailure, Segment, read_whole_graph,
    report_header, unopened_finding,
};

type Digest = [u8; DIGEST_LENGTH];

#[derive(Clone, Copy, Default)]
pub(super) enum ClosingRead {
    #[default]
    Skip,
    Observe,
}

#[derive(Debug)]
pub(in crate::v2) struct ClosingPrefix {
    pub(in crate::v2) opener: Digest,
    pub(in crate::v2) head: Digest,
    pub(in crate::v2) range: Range,
    pub(in crate::v2) runs: TypeRuns,
    pub(in crate::v2) index: IndexContent,
    pub(in crate::v2) lengths: Vec<u64>,
    pub(in crate::v2) length: u64,
    pub(in crate::v2) distribution: bool,
    ordinal: u64,
}

#[expect(
    clippy::result_large_err,
    reason = "preserve the native whole-read error"
)]
pub(in crate::v2) fn read_for_orphan_close(
    bytes: &[u8],
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&SealingInputs>,
) -> Result<Option<(Box<ClosingPrefix>, CompactContent)>, ReadError> {
    let mut evidence = InitialReadEvidence {
        readers: report_header::ReaderClaim::SecondOnly,
        closing_read: ClosingRead::Observe,
        ..InitialReadEvidence::default()
    };
    let graph = read_whole_graph(bytes, limits, signatures, sealing, &mut evidence, None);
    let mut graph = match graph {
        Ok(ReadGraph::Second(graph)) => graph,
        Ok(ReadGraph::First(_)) => return Ok(None),
        Err(error)
            if unopened_finding(&error, bytes.len(), evidence.first_item_bytes).is_some() =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if graph.require_current_registry().is_err() {
        return Ok(None);
    }
    let Some(prefix) = graph.orphan_close.take() else {
        return Ok(None);
    };
    let Some(labelled) =
        graph.label_closing_prefix(&prefix, limits, signatures.stop(), bytes.len())?
    else {
        return Ok(None);
    };
    Ok(Some((prefix, labelled)))
}

impl RdfGraph<'_> {
    /// Label the closing prefix for its index claims. The labelling debits
    /// what is left of the whole-read labelling credit
    /// `limits.work.labelling_units` after the charge of the read, and observes
    /// the caller's signal at each debit; a credit that cannot cover a debit
    /// ends the closure with the read's typed [`ReadFailure::Stopped`] before
    /// anything is staged.
    #[expect(
        clippy::result_large_err,
        reason = "preserve the native fold replay error"
    )]
    fn label_closing_prefix(
        &self,
        prefix: &ClosingPrefix,
        limits: ReadLimits,
        stop: Option<&dyn StopSignal>,
        input_length: usize,
    ) -> Result<Option<CompactContent>, ReadError> {
        let Some(segment) = self.own_segments().last() else {
            return Ok(None);
        };
        if segment.ordinal != prefix.ordinal {
            return Ok(None);
        }
        let fold = segment.fold(self)?;
        if fold.left_out != 0
            || fold.frame_wire.iter().any(|frame| {
                matches!(frame.frame_type, Some(code) if code == FrameType::Snapshot as u64)
            })
            || fold.ordinary_folds.contains(&Some(false))
            || fold.rebuilds.iter().any(|unit| unit.state != RebuildState::Verified)
            || !fold.blob_length_conflicts.is_empty()
        {
            return Ok(None);
        }
        let credit = self
            .whole_read_charge
            .deduct_from(limits)
            .map_err(|failure| ReadError {
                offset: input_length,
                failure,
            })?
            .work
            .labelling_units;
        let labelling = limits.labelling.unwrap_or_default();
        let mut capacity =
            LabellingCapacity::new(labelling.lines_per_fold, labelling.bytes_per_read)
                .with_credit(credit, stop);
        let labelled = self
            .label_segment_for_compaction(
                prefix.ordinal,
                &fold,
                Limit::new(u64::MAX),
                &mut capacity,
            )
            .map_err(|cause| {
                if let ReadLabellingError::Stopped(stop) = &cause {
                    return ReadError {
                        offset: input_length,
                        failure: ReadFailure::Stopped(*stop),
                    };
                }
                ReadError {
                    offset: segment.offset(),
                    failure: match try_boxed(cause) {
                        Ok(cause) => ReadFailure::Labelling(cause),
                        Err(error) => error.into(),
                    },
                }
            })?;
        Ok(labelled.ok().filter(|label| label.content_digest.is_some()))
    }

    #[expect(clippy::result_large_err, reason = "preserve the native read error")]
    pub(super) fn capture_closing_prefix(
        &mut self,
        segment: &mut Segment<'_>,
        offset: usize,
    ) -> Result<(), ReadError> {
        if segment.registry.get() != crate::v2::REGISTRY_VERSION
            || segment.seal_layout.sealed
            || segment.index_storage.has_hints()
        {
            return Ok(());
        }
        let Some(lengths) = segment.parity.closing_lengths(offset) else {
            return Ok(());
        };
        let Some((range, runs)) = segment.verifier.closing_range() else {
            return Ok(());
        };
        let refused = |cause: std::collections::TryReserveError| ReadError {
            offset,
            failure: cause.into(),
        };
        let mut observed = Vec::new();
        observed.try_reserve_exact(lengths.len()).map_err(refused)?;
        observed.extend(lengths.map(|length| length as u64));
        self.orphan_close = Some(
            try_boxed(ClosingPrefix {
                opener: segment.header_identifier,
                head: *segment.verifier.head(),
                range,
                runs,
                index: std::mem::take(&mut segment.index_content),
                // These item lengths partition a slice of the whole input.
                length: observed.iter().sum(),
                lengths: observed,
                ordinal: segment.file_ordinal,
                distribution: self.profile_declarations.last().is_some_and(|profile| {
                    profile.segment == segment.file_ordinal && profile.profile == Profile::Dist
                }),
            })
            .map_err(refused)?,
        );
        Ok(())
    }
}

impl GraphReader<'_, '_> {
    pub(super) const fn with_closing_read(mut self, mode: ClosingRead) -> Self {
        self.closing_read = mode;
        self
    }
}
