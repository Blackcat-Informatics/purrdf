// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P7 §4.3 steps 13–15. Compare the segment's own frames independently
//! of canonical cuts, blank labels and the index content digest.

use std::io::{self, Write};

use crate::v2::{
    FrameField, FrameType, FrameWireResult, Header, Item, PayloadBudget, PayloadCapacity,
    PayloadOutcome, PayloadState, REGISTRY_VERSION, ReadError, ReadFailure, ReadLabellingError,
};

use super::{
    COMPRESSION_THRESHOLD, Recorder, RecordingWriter, index::IndexObservations,
    matches_zstd_header, write_parity, write_storage,
};

pub(in crate::v2) const fn use_compressed(stored: &[u8], decoded: &[u8]) -> bool {
    decoded.len() >= COMPRESSION_THRESHOLD && stored.len().saturating_add(16) < decoded.len()
}

/// Keep comparing through the last item even if the first frame differs.
#[derive(Debug)]
struct Comparison<'a>(Option<&'a [u8]>);

impl Write for Comparison<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.and_then(|tail| tail.strip_prefix(bytes));
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// A diagnostic comparison never exposes reconstructed bytes. It operates on
// the original declaration, including declarations that forbid publication.
#[expect(clippy::result_large_err, reason = "preserve native read errors")]
pub(in crate::v2) fn compare_observed(
    source: (usize, &[u8]),
    frames: &[FrameWireResult],
    encode: &mut impl FnMut(&[u8]) -> io::Result<Vec<u8>>,
) -> Result<bool, ReadLabellingError> {
    let (opener, header) = storage_opener(source)?;
    let version = header.registry_version().get();
    if version > REGISTRY_VERSION {
        return Err(ReadLabellingError::Segment(ReadError {
            offset: source.0,
            failure: ReadFailure::Registry(version),
        }));
    }
    // P7 §4.4 recomputes storage and parity over the segment's own
    // stream. A historical header difference belongs to structure.
    let mut sink = Comparison(Some(source.1));
    let complete = emit(source, opener, header, frames, encode, &mut sink)
        .map_err(ReadLabellingError::CanonicalStorage)?;
    Ok(complete && sink.0 == Some(&[]))
}

#[expect(
    clippy::result_large_err,
    reason = "preserve the opener and its original failure"
)]
fn storage_opener(
    (offset, input): (usize, &[u8]),
) -> Result<(Item<'_>, Header<'_>), ReadLabellingError> {
    let refusal = |failure| ReadLabellingError::Segment(ReadError { offset, failure });
    let opener = Item::first(input)
        .map_err(|e| refusal(ReadFailure::Framing(e)))?
        .ok_or_else(|| refusal(ReadFailure::MissingContent))?;
    let header = Header::decode(opener).map_err(|e| refusal(ReadFailure::Wire(e)))?;
    Ok((opener, header))
}

#[cfg(test)]
/// Only a registry 3 claim can reach the encoder. Keep an ineligible
/// opener distinct from a failed comparison of an admitted segment.
#[expect(
    clippy::result_large_err,
    reason = "preserve the segment offset and native read failure without allocating"
)]
pub(in crate::v2) fn reconstruct(
    (offset, input): (usize, &[u8]),
    frames: &[FrameWireResult],
    encode: &mut impl FnMut(&[u8]) -> io::Result<Vec<u8>>,
    sink: &mut impl Write,
) -> Result<bool, ReadLabellingError> {
    let refusal = |failure| ReadLabellingError::Segment(ReadError { offset, failure });
    let (opener, header) = storage_opener((offset, input))?;
    let registry = header.registry_version().get();
    if registry != REGISTRY_VERSION {
        return Err(refusal(ReadFailure::Registry(registry)));
    }
    emit((offset, input), opener, header, frames, encode, sink)
        .map_err(ReadLabellingError::CanonicalStorage)
}

fn emit(
    (offset, input): (usize, &[u8]),
    opener: Item<'_>,
    header: Header<'_>,
    frames: &[FrameWireResult],
    encode: &mut impl FnMut(&[u8]) -> io::Result<Vec<u8>>,
    sink: &mut impl Write,
) -> io::Result<bool> {
    let Some(mut anchor) = header.identifier() else {
        return Ok(false);
    };
    if frames
        .iter()
        .any(|frame| frame.payload != PayloadOutcome::Verified)
    {
        return Ok(false);
    }
    let mut recorder = Recorder::new_closing()?;
    recorder.set_opener(anchor);
    recorder.record(opener.bytes())?;
    let mut index = IndexObservations::default();
    index.record_length(opener.bytes().len() as u64)?;
    sink.write_all(opener.bytes())?;
    let mut index_at = None;
    let commit = frames
        .iter()
        .rposition(|frame| frame.frame_type == Some(FrameType::Commit as u64));
    for (position, wire) in frames.iter().enumerate() {
        if wire.frame_type == Some(FrameType::Parity as u64) {
            continue;
        }
        let Some(bytes) = wire
            .offset
            .checked_sub(offset)
            .and_then(|start| input.get(start..))
            .and_then(|tail| tail.get(..wire.length))
        else {
            return Ok(false);
        };
        let Some(item) = Item::first(bytes).map_err(io::Error::other)? else {
            return Ok(false);
        };
        let Some(frame) = item.frame().map_err(io::Error::other)? else {
            return Ok(false);
        };
        let Some(decoded) = wire.decoded_length else {
            return Ok(false);
        };
        // Restrict the second decode to the payload admitted by this read.
        let mut budget = PayloadBudget::new(PayloadCapacity {
            stored_bytes_per_frame: bytes.len() as u64,
            decoded_bytes_per_frame: decoded,
            decoded_bytes_per_read: decoded,
        });
        let check = frame
            .check(&anchor, None, header.registry_version(), &mut budget)
            .map_err(io::Error::other)?;
        let PayloadState::Verified(payload) = check.payload.state else {
            return Ok(false);
        };
        if check.kind == Some(FrameType::Index) {
            index_at = Some(index.written);
        }
        let Some(identifier) = check
            .link
            .computed_identifier
            .or(check.link.stored_identifier)
        else {
            return Ok(false);
        };
        anchor = identifier;
        let mut length = 0;
        let mut output = RecordingWriter {
            sink,
            recorder: Some(&mut recorder),
            length: Some(&mut length),
        };
        output.write_all(&bytes[..frame.start(FrameField::Storage)])?;
        let compressed = if payload.len() >= COMPRESSION_THRESHOLD {
            let stored = encode(&payload)?;
            if !matches_zstd_header(decoded, &stored) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid P7 reference encoder frame header",
                ));
            }
            use_compressed(&stored, &payload).then_some(stored)
        } else {
            None
        };
        write_storage(
            &mut output,
            compressed.as_deref().into(),
            decoded,
            [payload.as_ref()],
        )?;
        output.write_all(frame.field(FrameField::Identifier))?;
        output.write_all(if Some(position) == commit {
            frame.field(FrameField::Signatures)
        } else {
            &[0x80]
        })?;
        index.record_length(length)?;
        for span in recorder.drain() {
            write_parity(sink, Some(&mut index), &anchor, &span)?;
        }
    }
    let Some(at) = index_at else {
        return Ok(false);
    };
    if let Some(span) = recorder.finish_closing()? {
        write_parity(sink, Some(&mut index), &anchor, &span)?;
    }
    index.write_accelerators(sink, at)?;
    Ok(true)
}
