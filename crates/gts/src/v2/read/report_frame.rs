// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Write};

use purrdf_lex::cbor::head;

use crate::v2::fields::write_option;
use crate::v2::forward::{FrameFold, OpaqueReason, PayloadVerdict};
use crate::v2::link::FrameClass;
use crate::v2::{
    FrameType, FrameWireResult, LinkState, MalformedReason, PayloadOutcome, PayloadRefusal,
    PayloadUnchecked, RdfGraph, RebuildResult, SignatureCheck, StoredState, UnknownFrameType,
};

/// A finding at a retained frame's position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameRecordFinding {
    /// The frame has a broken link.
    ChainBreak,
    /// A later witness healed the link.
    HealedLink,
    /// The stored-byte check differed.
    StoredCheckMismatch,
    /// A wire field or the compressed payload header violates its grammar.
    Malformed(MalformedReason),
    /// The reader does not recognize the declared frame type.
    UnknownType(UnknownFrameType),
    /// A decoded payload was refused or uses an unsupported encoding.
    PayloadUnchecked(PayloadRefusal),
    /// The decoded payload failed its length, digest or decoder check.
    PayloadDamaged(PayloadDamageReason),
}

/// Damage to the decoded payload, excluding grammar diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PayloadDamageReason {
    /// The decoded bytes disagree with the declared digest.
    Digest,
    /// The decoded length differs from the declaration.
    Length,
    /// The decoder failed or did not consume the stored payload.
    Decode,
}

impl RdfGraph<'_> {
    /// Project the known non-parity frame's envelope findings in P7 step order.
    ///
    /// Returns no result for an absent frame or a parity frame, whose findings
    /// are governed separately by P5. Content, commit and rebuild findings do
    /// not enter this projection.
    pub fn frame_envelope_findings(
        &self,
        segment: u64,
        position: usize,
    ) -> Option<impl Iterator<Item = FrameRecordFinding>> {
        use FrameRecordFinding as Finding;

        let key = (segment, position);
        let wire = self
            .frame_wire
            .binary_search_by_key(&key, |frame| (frame.segment, frame.position))
            .ok()
            .map(|index| self.frame_wire[index])
            .filter(|frame| frame.frame_type != Some(FrameType::Parity as u64))?;
        let detail = self
            .frame_wire_findings
            .binary_search_by_key(&key, |frame| (frame.segment, frame.position))
            .ok()
            .map(|index| self.frame_wire_findings[index]);
        let malformed = detail
            .and_then(|entry| entry.malformed)
            .map(|error| error.reason);
        let link = match wire.link {
            LinkState::Broken if wire.class != FrameClass::Transparent => Some(Finding::ChainBreak),
            LinkState::Healed => Some(Finding::HealedLink),
            _ => None,
        };
        let payload = match detail.and_then(|entry| entry.payload) {
            Some(PayloadVerdict::Unchecked(refusal)) => Some(Finding::PayloadUnchecked(refusal)),
            Some(PayloadVerdict::PayloadDigest) => {
                Some(Finding::PayloadDamaged(PayloadDamageReason::Digest))
            }
            Some(PayloadVerdict::DecodedLength) => {
                Some(Finding::PayloadDamaged(PayloadDamageReason::Length))
            }
            Some(PayloadVerdict::DecodeFailed | PayloadVerdict::TrailingCompressedBytes) => {
                Some(Finding::PayloadDamaged(PayloadDamageReason::Decode))
            }
            _ => None,
        };
        // R4 sorts by code (unknown type before an envelope error), R5
        // judges links, R6 stored bytes, and R7 payload checks.
        Some(
            [
                detail
                    .and_then(|entry| entry.unknown_type)
                    .map(Finding::UnknownType),
                malformed
                    .filter(|reason| *reason != MalformedReason::CodecConstraint)
                    .map(Finding::Malformed),
                link,
                (wire.stored == Some(StoredState::Mismatch))
                    .then_some(Finding::StoredCheckMismatch),
                malformed
                    .filter(|reason| *reason == MalformedReason::CodecConstraint)
                    .map(Finding::Malformed),
                payload,
            ]
            .into_iter()
            .flatten(),
        )
    }
}

/// Checked fields of a P7 frame record not supplied by its wire observation.
#[derive(Clone, Copy, Debug)]
pub struct FrameRecordParts<'a> {
    /// Verification results in signature-record order.
    pub signatures: &'a [SignatureCheck],
    /// The frame's final fold result.
    pub fold: FrameFold,
    /// Rebuild results in declaration or pack-member order.
    pub rebuilds: &'a [RebuildResult],
    /// Findings in P7 step and encoding order.
    pub findings: &'a [FrameRecordFinding],
}

impl FrameWireResult {
    /// Write a P7 frame record from its wire observation and checked parts.
    ///
    /// This encodes the supplied results without rechecking or refolding the
    /// frame. The caller supplies the findings in the order of P7 section 1.4.
    ///
    /// # Errors
    /// Returns a sink error if the record cannot be written.
    pub fn write_read_result<W: Write + ?Sized>(
        self,
        parts: FrameRecordParts<'_>,
        sink: &mut W,
    ) -> io::Result<()> {
        head::write_head(sink, 4, 11)?;
        write_uint(sink, self.position as u64)?;
        write_uint(sink, self.offset as u64)?;
        write_uint(sink, self.length as u64)?;
        write_option(sink, self.frame_type, write_uint)?;
        write_uint(
            sink,
            match self.link {
                LinkState::Linked => 1,
                LinkState::Healed => 2,
                LinkState::Broken => 3,
            },
        )?;
        sink.write_all(match self.payload {
            PayloadOutcome::Verified => &[0x81, 1],
            PayloadOutcome::Damaged => &[0x81, 2],
            PayloadOutcome::Unchecked(PayloadUnchecked::UnknownCodec) => &[0x82, 3, 1],
            PayloadOutcome::Unchecked(PayloadUnchecked::ExceedsCapacity) => &[0x82, 3, 2],
        })?;
        write_option(sink, self.stored, |sink, state| {
            write_uint(
                sink,
                match state {
                    StoredState::Matches => 1,
                    StoredState::Mismatch => 2,
                },
            )
        })?;
        head::write_head(sink, 4, parts.signatures.len() as u64)?;
        for signature in parts.signatures {
            signature.write_read_result(sink)?;
        }
        write_fold(sink, parts.fold)?;
        head::write_head(sink, 4, parts.rebuilds.len() as u64)?;
        for rebuild in parts.rebuilds {
            rebuild.write_read_result(sink)?;
        }
        head::write_head(sink, 4, parts.findings.len() as u64)?;
        for &finding in parts.findings {
            write_finding(sink, self, finding)?;
        }
        Ok(())
    }
}

fn write_uint<W: Write + ?Sized>(sink: &mut W, value: u64) -> io::Result<()> {
    head::write_head(sink, 0, value)
}

fn write_fold<W: Write + ?Sized>(sink: &mut W, fold: FrameFold) -> io::Result<()> {
    match fold {
        FrameFold::Folded => sink.write_all(&[0x81, 1]),
        FrameFold::NotContent => sink.write_all(&[0x81, 2]),
        FrameFold::Opaque(reason) => {
            let code = match reason {
                OpaqueReason::Damaged => 1,
                OpaqueReason::Malformed => 2,
                OpaqueReason::UnknownFrameType => 3,
                OpaqueReason::UnsupportedCritical => 4,
                OpaqueReason::Stopped => 5,
                OpaqueReason::ChainBreak => 6,
                OpaqueReason::ExceedsCapacity => 7,
                OpaqueReason::UnknownCodec => 8,
                OpaqueReason::MissingKey => 9,
            };
            sink.write_all(&[0x82, 3, code])
        }
    }
}

fn write_finding<W: Write + ?Sized>(
    sink: &mut W,
    wire: FrameWireResult,
    finding: FrameRecordFinding,
) -> io::Result<()> {
    let (code, reason, subject, has_extent, count) = finding_fields(finding);
    head::write_head(sink, 4, 7)?;
    write_uint(sink, code)?;
    write_option(sink, reason, write_uint)?;
    write_option(sink, subject, |sink, (kind, code)| {
        head::write_head(sink, 4, 2)?;
        write_uint(sink, kind)?;
        write_uint(sink, code)
    })?;
    write_option(sink, Some(wire.position as u64), write_uint)?;
    write_option(sink, has_extent.then_some(wire.offset as u64), write_uint)?;
    write_option(sink, has_extent.then_some(wire.length as u64), write_uint)?;
    write_option(sink, count, write_uint)
}

type FindingFields = (u64, Option<u64>, Option<(u64, u64)>, bool, Option<u64>);

const fn finding_fields(finding: FrameRecordFinding) -> FindingFields {
    use FrameRecordFinding::{
        ChainBreak, HealedLink, Malformed, PayloadDamaged, PayloadUnchecked, StoredCheckMismatch,
        UnknownType,
    };
    match finding {
        ChainBreak => (11, None, None, true, None),
        HealedLink => (12, None, None, true, None),
        StoredCheckMismatch => (14, None, None, true, None),
        Malformed(reason) => (7, Some(malformed_code(reason)), None, true, None),
        UnknownType(UnknownFrameType::Noncritical(code)) => {
            (5, Some(2), Some((2, code)), false, None)
        }
        UnknownType(UnknownFrameType::Critical(code)) => (6, None, Some((2, code)), false, None),
        PayloadUnchecked(
            PayloadRefusal::UnknownCodec(code) | PayloadRefusal::UnknownStorage(code),
        ) => (5, Some(1), Some((1, code)), false, None),
        PayloadUnchecked(PayloadRefusal::DecodedSize(count)) => {
            (20, Some(30), None, true, Some(count))
        }
        PayloadUnchecked(PayloadRefusal::StoredSize(count)) => {
            (20, Some(31), None, true, Some(count))
        }
        PayloadUnchecked(PayloadRefusal::TotalDecoded(count)) => {
            (20, Some(86), None, true, Some(count))
        }
        PayloadDamaged(reason) => {
            let code = match reason {
                PayloadDamageReason::Digest => 12,
                PayloadDamageReason::Length => 13,
                PayloadDamageReason::Decode => 16,
            };
            (13, Some(code), None, true, None)
        }
    }
}

const fn malformed_code(reason: MalformedReason) -> u64 {
    match reason {
        MalformedReason::NotDeterministic => 3,
        MalformedReason::WrongType => 4,
        MalformedReason::WrongLength => 5,
        MalformedReason::OutOfRange => 6,
        MalformedReason::UnregisteredValue => 7,
        MalformedReason::UnorderedOrRepeated => 8,
        MalformedReason::InconsistentCounts => 9,
        MalformedReason::ForbiddenCombination => 10,
        MalformedReason::CodecConstraint => 11,
        MalformedReason::Padding => 93,
        MalformedReason::SealedOrdinal => 94,
    }
}
