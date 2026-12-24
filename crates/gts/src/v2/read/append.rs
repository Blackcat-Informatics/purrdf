// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Registry evidence and tail selection for a checked append.

use super::{
    FileFinding, InitialReadEvidence, ReadError, ReadFailure, ReadGraph, ReadLimits,
    SelectionCapture, SignatureInputs, SourceReadFailure, WholeFileRead, complete_whole_file,
    file_outcome_with_evidence, read_whole_graph, report_header,
};
use crate::v2::{ReadCapacity, sealing::SealingInputs};

// Keep the original fold and tail for lineage and filler. A checked append
// also requires registry evidence for every member of a Bundle.
pub(in crate::v2) fn read_for_append<'a, 'keys>(
    extended: &'a [u8],
    length: usize,
    limits: ReadLimits,
    signatures: &'keys SignatureInputs<'keys>,
    sealing: Option<&'a SealingInputs>,
    source_failure: Option<SourceReadFailure>,
) -> Result<WholeFileRead<'a, 'keys>, ReadError> {
    let append_extension =
        (source_failure.is_none() && length != extended.len()).then_some(extended);
    let evidence = InitialReadEvidence {
        source_failure,
        readers: report_header::ReaderClaim::SecondOnly,
        append_extension,
        ..InitialReadEvidence::default()
    };
    let file = file_outcome_with_evidence(
        &extended[..length],
        limits,
        signatures,
        sealing,
        evidence,
        None,
    )?;
    complete_whole_file(
        file,
        limits,
        signatures,
        sealing,
        report_header::ReaderClaim::SecondOnly,
    )
}

pub(in crate::v2) fn check_append_registry(
    result: &WholeFileRead<'_, '_>,
    bytes: &[u8],
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
) -> Result<(), ReadError> {
    let incomplete = match result {
        WholeFileRead::Opened(file) => match &file.graph {
            ReadGraph::Second(graph) => {
                graph.check_registry(Some(bytes))?;
                graph.item_refusal.is_some()
                    || graph.recovery_refusal.is_some()
                    || graph.recovery_unchecked
            }
            ReadGraph::First(_) => false,
        },
        WholeFileRead::Unopened(file) => {
            matches!(file.finding(), FileFinding::ItemCount(_))
                || file.recovery_finding().is_some()
                || matches!(file.finding(), FileFinding::Damage(_))
                    && limits.second_generation.items <= 1
        }
    };
    if incomplete {
        check_remaining_registry(bytes, limits, signatures)?;
    }
    Ok(())
}

// The structural append decision is independent of the read's item count.
// Replay from the opener so the P1 scan knows the predecessor, healing
// witness and parity history. Admit only recovery candidates, never the
// ordinary payloads, keys or labelling of a second read. A Bundle requires
// its original full traversal. Nothing in this walk can supply lineage.
fn check_remaining_registry(
    bytes: &[u8],
    mut limits: ReadLimits,
    original: &SignatureInputs<'_>,
) -> Result<(), ReadError> {
    let mut signatures = SignatureInputs::default();
    if let Some(stop) = original.stop() {
        signatures = signatures.with_stop(stop);
    }
    let mut evidence = InitialReadEvidence {
        selection: SelectionCapture::Registry,
        readers: report_header::ReaderClaim::SecondOnly,
        ..InitialReadEvidence::default()
    };
    let capacity = &mut limits.second_generation;
    // Every item consumes at least one byte. Leave one slot so a loss in
    // the last item still tests the candidates in its recovery window.
    capacity.items = bytes.len() as u64 + 1;
    capacity.payload.decoded_bytes_per_read =
        ReadCapacity::default().payload.decoded_bytes_per_read;
    limits.work.cryptographic_units = 0;
    let graph = match read_whole_graph(bytes, limits, &signatures, None, &mut evidence, None) {
        Ok(ReadGraph::Second(graph)) => graph,
        Ok(ReadGraph::First(_)) => {
            return Err(ReadError {
                offset: 0,
                failure: ReadFailure::Generation(crate::v2::Generation::First),
            });
        }
        Err(error)
            if matches!(
                super::unopened_finding(&error, bytes.len(), evidence.first_item_bytes),
                Some(FileFinding::Damage(_))
            ) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    graph.check_registry(Some(bytes))?;
    if let Some(refusal) = graph.recovery_refusal {
        return Err(ReadError {
            offset: refusal.offset,
            failure: ReadFailure::RecoveryRefused(refusal),
        });
    }
    if let Some(refusal) = graph.item_refusal {
        return Err(ReadError {
            offset: refusal.offset,
            failure: if refusal.nesting {
                ReadFailure::NestingBound {
                    limit: refusal.limit,
                }
            } else {
                ReadFailure::ItemCapacity(refusal.limit)
            },
        });
    }
    Ok(())
}
