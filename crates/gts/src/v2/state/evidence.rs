// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Ordinary verified P4 carriers shared by decision receipts and
//! observations. A signature belongs to one frame occurrence.

use super::{Digest, Error, Finding, Meter, Resource, ValueName};
use crate::v2::{
    FrameField, FrameType, FrameWireResult, Item, LinkState, PayloadOutcome, RdfGraph, ReadGraph,
    ReadLimits, SignatureCheck, SignatureInputs, SignatureStatus, SignatureUnverified,
    WholeFileRead, read::blob::UnitDeclaration, read_second_only_with_file_outcome,
    signature::COMPOSITE,
};

pub(super) fn read<'a>(
    bytes: &'a [u8],
    limits: ReadLimits,
    keys: &SignatureInputs<'_>,
    meter: &mut Meter,
) -> Result<RdfGraph<'a>, Error> {
    meter.debit(Resource::Input, bytes.len() as u64)?;
    let budget = super::meter::Verification::new(meter);
    let signatures = keys.metered(&budget);
    let result = read_second_only_with_file_outcome(bytes, limits, &signatures, None)
        .map_err(Error::from)
        .and_then(|whole| match whole {
            WholeFileRead::Opened(file) => Ok(file.graph),
            WholeFileRead::Unopened(file) => Err(super::unopened(&file)),
        });
    budget.finish()?;
    let ReadGraph::Second(graph) = result? else {
        return Err(Error::Invalid);
    };
    Ok(graph.require_complete_content()?)
}

pub(super) struct Occurrence<'a> {
    pub(super) name: ValueName,
    pub(super) frame: &'a FrameWireResult,
    pub(super) covered: bool,
    signatures: &'a [SignatureCheck],
}

impl Occurrence<'_> {
    pub(super) fn signature(
        &self,
        signer: Digest,
        meter: &mut Meter,
    ) -> Result<(Finding, bool), Error> {
        if !self.covered {
            return Ok((Finding::Invalid, false));
        }
        meter.debit(Resource::Work, self.signatures.len() as u64)?;
        let mut finding = Finding::Invalid;
        for check in self.signatures {
            if check.algorithm == COMPOSITE && check.key_id == signer {
                match check.status {
                    SignatureStatus::Valid => return Ok((Finding::Verified, check.authenticated)),
                    SignatureStatus::Unverified(SignatureUnverified::KeyNotHeld) => {
                        finding = Finding::Unavailable;
                    }
                    _ => {}
                }
            }
        }
        Ok((finding, false))
    }
}

fn admitted(frame: &FrameWireResult) -> bool {
    frame.payload == PayloadOutcome::Verified
        && frame.link != LinkState::Broken
        && !frame.detached
        && !frame.malformed
        && frame.fold == crate::v2::forward::FrameFold::Folded
}

fn covered(frame: &FrameWireResult, segment: &crate::v2::SegmentDurability) -> bool {
    segment.segment == frame.segment
        && segment.committed_frames != 0
        && segment
            .uncommitted_tail
            .is_none_or(|tail| tail.position > frame.position)
}

pub(super) fn committed_segment(
    graph: &RdfGraph<'_>,
    offset: usize,
    meter: &mut Meter,
) -> Result<Option<u64>, Error> {
    let frames = &graph.frame_wire;
    let segments = &graph.segment_durability;
    for count in [frames.len(), segments.len()] {
        meter.debit(Resource::Work, u64::from(count.bit_width()) + 1)?;
    }
    let index = frames
        .binary_search_by_key(&offset, |f| f.offset)
        .map_err(|_| Error::Invalid)?;
    let frame = &frames[index];
    let index = segments
        .binary_search_by_key(&frame.segment, |s| s.segment)
        .map_err(|_| Error::Invalid)?;
    Ok((admitted(frame) && covered(frame, &segments[index])).then_some(frame.segment))
}

// Walk the wire, signature and commit ledgers once. Filter on the trusted
// extent before parsing. Never borrow a signature from an equal blob.
pub(super) fn visit<'a>(
    graph: &'a RdfGraph<'_>,
    carrier: &[u8],
    meter: &mut Meter,
    include: impl Fn(&FrameWireResult) -> bool,
    mut consume: impl FnMut(Occurrence<'a>, &mut Meter) -> Result<bool, Error>,
) -> Result<(), Error> {
    meter.debit(Resource::Work, graph.frame_wire.len() as u64)?;
    meter.debit(Resource::Work, graph.signatures.len() as u64)?;
    meter.debit(Resource::Work, graph.segment_durability.len() as u64)?;
    let mut signatures = graph.signatures.iter().peekable();
    let mut segments = graph.segment_durability.iter().peekable();
    for frame in &graph.frame_wire {
        if frame.frame_type != Some(FrameType::Blob as u64) || !admitted(frame) || !include(frame) {
            continue;
        }
        let item = carrier
            .get(frame.offset..)
            .and_then(|tail| tail.get(..frame.length))
            .ok_or(Error::Invalid)?;
        meter.debit(Resource::Work, item.len() as u64)?;
        let item = Item::first_with_depth(item, crate::v2::NESTING_LIMIT)
            .map_err(|_| Error::Invalid)?
            .ok_or(Error::Invalid)?;
        let envelope = item
            .frame()
            .map_err(|_| Error::Invalid)?
            .ok_or(Error::Invalid)?;
        let mut content = envelope.read_field(FrameField::Content);
        let name = ValueName {
            digest: UnitDeclaration::read(
                &mut content,
                true,
                crate::v2::snapshot::transport::REGISTRY,
            )
            .map_err(|failure| crate::v2::ReadError {
                offset: frame.offset,
                failure,
            })?
            .digest,
            length: frame.decoded_length.ok_or(Error::Invalid)?,
        };
        while signatures.next_if(|s| s.offset < frame.offset).is_some() {}
        let checks = signatures
            .next_if(|s| s.offset == frame.offset)
            .map_or(&[][..], |s| s.checks.as_slice());
        while segments.next_if(|s| s.segment < frame.segment).is_some() {}
        let covered = segments.peek().is_some_and(|s| covered(frame, s));
        if consume(
            Occurrence {
                name,
                frame,
                covered,
                signatures: checks,
            },
            meter,
        )? {
            break;
        }
    }
    Ok(())
}

pub(super) fn direct_signature(
    graph: &RdfGraph<'_>,
    carrier: &[u8],
    name: ValueName,
    signer: Digest,
    meter: &mut Meter,
) -> Result<(Finding, bool), Error> {
    let mut result = (Finding::Invalid, false);
    visit(
        graph,
        carrier,
        meter,
        |f| f.decoded_length == Some(name.length),
        |blob, meter| {
            if blob.name == name {
                let actual = blob.signature(signer, meter)?;
                if actual.0 != Finding::Invalid {
                    result = actual;
                }
            }
            Ok(result.0 == Finding::Verified)
        },
    )?;
    Ok(result)
}

// One P1 segment with plain uncompressed blobs, then one P5 commit.
// A frame has two length heads and either an empty signature list
// or one composite signature. Charge every hash in writer order.
pub(super) const KEY_MESSAGE: u64 = 5 + crate::cose::composite::PUBLIC_KEY_LENGTH as u64;

fn price_leaf(before: u64, meter: &mut Meter) -> Result<(), Error> {
    meter.hash(35)?;
    for _ in 0..before.trailing_ones() {
        meter.hash(69)?;
    }
    Ok(())
}

fn price_signature(meter: &mut Meter) -> Result<(), Error> {
    use crate::cose::composite::{CONTEXT_LENGTH, REPRESENTATIVE_LENGTH};
    let classical = REPRESENTATIVE_LENGTH as u64;
    let pq = classical + CONTEXT_LENGTH as u64;
    for (first, second) in [(pq, classical), (classical, pq)] {
        for size in [KEY_MESSAGE, 104, 32, first, second] {
            meter.hash(size)?;
        }
    }
    Ok(())
}

pub(super) fn price_segment(objects: &[(u64, bool)], meter: &mut Meter) -> Result<u64, Error> {
    use crate::cose::composite::SIGNATURE_LENGTH;
    use crate::v2::snapshot::transport::HEADER;
    use purrdf_lex::cbor::head::head_len;
    let count = objects.len() as u64;
    let width = |n| head_len(n) as u64;
    let header = HEADER.len() as u64;
    let mut output = header + 113 + width(count);
    for &(length, signed) in objects {
        let overhead = if signed {
            152 + SIGNATURE_LENGTH as u64
        } else {
            113
        };
        output = output
            .checked_add(overhead + 2 * width(length))
            .and_then(|n| n.checked_add(length))
            .ok_or(Error::Overflow)?;
    }
    meter.debit(Resource::Work, output)?;
    meter.debit(Resource::Written, output)?;
    meter.hash(header)?;
    price_leaf(0, meter)?;
    for (i, &(length, signed)) in objects.iter().enumerate() {
        // P4 unit, payload, identity. The ordinary unsigned writer also
        // computes the name for its retained blob ledger.
        meter.hash(length)?;
        meter.hash(length)?;
        meter.hash(109 + width(length))?;
        if signed {
            price_signature(meter)?;
        }
        price_leaf(i as u64 + 1, meter)?;
        if !signed {
            meter.hash(length)?;
        }
    }
    let leaves = count + 1;
    let peaks = u64::from(leaves.count_ones());
    meter.hash(1 + width(leaves) + width(peaks) + 34 * peaks)?;
    meter.hash(0)?;
    meter.hash(108 + width(count))?;
    price_leaf(leaves, meter)?;
    Ok(output)
}
