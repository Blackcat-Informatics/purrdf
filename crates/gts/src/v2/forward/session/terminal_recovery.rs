// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Candidate scans of adjacent opaque items at the declared input end.

use super::{
    CompleteRun, EndChain, EndEvent, EndExtent, EndOutput, KeptPrefix, PayloadBudget, ReadFailure,
    RecordHasher, Recovered, ScanError, Stream, observed_item, opaque_classification, opaque_item,
};
use crate::v2::header::ResyncMarker;

pub(super) struct HeldRecovery<'a> {
    pub(super) bytes_before: &'a [u8],
    pub(super) failed_offset: u64,
    pub(super) failed_bytes: &'a [u8],
    pub(super) position: u64,
    pub(super) candidate: Result<(u64, Recovered), ScanError>,
}

impl Stream<'_> {
    /// At declared end each adjacent failed opaque item gets its own scan.
    /// The prior failed item has already been scanned, so test candidate
    /// starts only in the current item while preserving the order of charges.
    pub(super) fn scan_adjacent_opaque<'a>(
        &self,
        (failed, failed_past): (&KeptPrefix, &RecordHasher),
        (following, end): (&'a [u8], u64),
        remaining: u64,
        budget: &mut PayloadBudget,
    ) -> Result<Option<HeldRecovery<'a>>, ReadFailure> {
        let Some(segment) = self.segment.as_ref().filter(|_| self.pending.is_none()) else {
            return Ok(None);
        };
        let Some(failed_bytes) = failed.whole() else {
            return Ok(None);
        };
        let (first, _) = observed_item(failed_bytes)?;
        let Some(first) = first.filter(|&item| opaque_item(item)) else {
            return Ok(None);
        };
        let mut past = failed_past.clone();
        past.update(first.bytes());
        let mut position = segment.next_position + 1;
        let mut rest = following;
        while let (Some(item), _) = observed_item(rest)? {
            if !opaque_item(item)
                || item
                    .passes_framing_test(Some((segment.registry, segment.chain.head())), None)
                    .map_err(ReadFailure::Framing)?
            {
                break;
            }
            let before = following.len() - rest.len();
            let offset = failed.end() + before as u64;
            let bytes = item.bytes();
            if bytes.contains(&ResyncMarker::BYTES[0]) {
                let run = CompleteRun::new(offset + bytes.len() as u64, remaining);
                let candidate = match run.scan(offset, [rest], past.clone(), budget, Some(end)) {
                    Ok((at, Some(candidate))) => Some(Ok((at, candidate))),
                    Err(error @ ScanError::Capacity { .. }) => Some(Err(error)),
                    Err(ScanError::Reserve(cause)) => return Err(cause.into()),
                    Err(ScanError::Frame(cause)) => return Err(ReadFailure::Framing(cause)),
                    Ok((_, None)) => None,
                };
                if let Some(candidate) = candidate {
                    return Ok(Some(HeldRecovery {
                        bytes_before: &following[..before],
                        failed_offset: offset,
                        failed_bytes: bytes,
                        position,
                        candidate,
                    }));
                }
            }
            past.update(bytes);
            rest = &rest[bytes.len()..];
            position += 1;
        }
        Ok(None)
    }
}

impl EndChain<'_> {
    pub(super) fn before_retained_nonframe(
        &mut self,
        output: &mut EndOutput<'_>,
    ) -> Result<u64, ReadFailure> {
        self.seals
            .before(self.registry, None, self.next_position, &mut |record, _| {
                (output.deliver)(EndEvent::Frame(record));
            })
    }
}

/// Retain the complete opaque items before the later loss in its segment.
pub(super) fn retain_before_recovery(
    scope: &mut EndChain<'_>,
    failed: &KeptPrefix,
    held_before: &[u8],
    staged: Option<u64>,
    output: &mut EndOutput<'_>,
) -> Result<u64, ReadFailure> {
    let mut omitted = 0;
    for (mut offset, mut bytes, staged) in [
        (
            failed.start(),
            failed.whole().ok_or(ReadFailure::MissingContent)?,
            staged,
        ),
        (failed.end(), held_before, None),
    ] {
        while let (Some(item), _) = observed_item(bytes)? {
            let length = item.bytes().len();
            let extent = EndExtent {
                offset,
                length: length as u64,
                bytes: Some(item.bytes()),
                staged,
            };
            omitted += 1 + scope.before_retained_nonframe(output)?;
            omitted += scope.opaque(
                extent,
                item.names_closing_hint(),
                opaque_classification(item.classify(scope.registry))?,
                output,
            )?;
            offset += length as u64;
            bytes = &bytes[length..];
        }
    }
    Ok(omitted)
}
