// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{
    collections::TryReserveError,
    io::{self, Write},
};

use purrdf_lex::cbor::head;

use super::file_findings::WireFinding;
use crate::v2::fields::write_option;
use crate::v2::forward::{FrameFold, OpaqueReason, PayloadVerdict};
use crate::v2::link::FrameClass;
use crate::v2::{
    ContentError, FrameType, FrameWireResult, LinkState, MalformedReason, ParityFindingKind,
    ParityRepairFailure, PayloadOutcome, PayloadRefusal, PayloadUnchecked, RdfGraph, ReadFailure,
    RebuildResult, SignatureCheck, StoredState, UnknownFrameType,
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
    /// A wire field or decoded content violates its grammar.
    Malformed(MalformedReason),
    /// The reader does not recognize the declared frame type or an enum in its content.
    UnknownType(UnknownFrameType),
    /// A decoded payload was refused or uses an unsupported encoding.
    PayloadUnchecked(PayloadRefusal),
    /// The decoded payload failed its length, digest or decoder check.
    PayloadDamaged(PayloadDamageReason),
    /// The recognized parity frame is damaged.
    ParityDamaged,
    /// This many data shards disagree with their digests.
    ParityDataMismatch(usize),
    /// This many parity shards disagree with their digests.
    ParityShardMismatch(usize),
    /// This many data shard mismatches could not be explained.
    ParityUnexplained(usize),
    /// The parity frame does not protect its claimed span.
    ParityStale,
    /// Repair could not be verified or completed.
    RepairFailed(ParityRepairFailure),
    /// This many shards contributed to an accepted repair.
    Repaired(usize),
    /// The content would exceed the total formed-byte capacity at this count.
    FormedCapacity(u64),
    /// Terms or rows do not hold the order declared by their frame.
    DeclaredOrder,
    /// A commit count disagrees with the observed ordinary count.
    CommitCountMismatch(u64),
    /// A commit root disagrees with the observed ordinary prefix.
    CommitRootMismatch,
    /// The frame begins the uncommitted tail of this many ordinary frames.
    UncommittedTail(u64),
    /// One distinct value pair had no preceding declaration.
    MissingValue,
    /// A term, row, binding or suppression entry refers forward.
    ForwardReference,
    /// A term has a kind disallowed in its position.
    PositionConstraint,
    /// A term could not be read as UTF-8.
    IllFormedTerm,
    /// A row, binding or suppression entry holds an unreadable term.
    OpaqueTerm,
    /// A blob declaration does not use the minimum length of its digest.
    ConflictingDeclaration,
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
    fn report_frame(&self, segment: u64, position: usize) -> Option<FrameWireResult> {
        self.frame_wire
            .binary_search_by_key(&(segment, position), |frame| {
                (frame.segment, frame.position)
            })
            .ok()
            .map(|index| self.frame_wire[index])
    }

    pub(super) fn record_content_finding(
        &mut self,
        offset: usize,
        finding: FrameRecordFinding,
    ) -> Result<(), TryReserveError> {
        crate::v2::fields::push(&mut self.frame_content_observations, (offset, finding))
    }

    pub(super) fn record_content_error(
        &mut self,
        offset: usize,
        error: &ContentError,
    ) -> Result<(), TryReserveError> {
        let finding = match error {
            ContentError::Malformed(error) => FrameRecordFinding::Malformed(error.reason),
            ContentError::FormedCapacity(total) => FrameRecordFinding::FormedCapacity(*total),
            ContentError::UnknownEnumeration { .. } => {
                let Some(kind) = self
                    .frame_wire
                    .binary_search_by_key(&offset, |frame| frame.offset)
                    .ok()
                    .and_then(|index| self.frame_wire[index].unknown_content_type())
                else {
                    return Ok(());
                };
                FrameRecordFinding::UnknownType(kind)
            }
            ContentError::Resource(_) => return Ok(()),
        };
        self.record_content_finding(offset, finding)
    }

    pub(super) fn order_content_findings(&mut self) {
        self.frame_content_observations
            .sort_unstable_by_key(|&(offset, finding)| (offset, finding_fields(finding)));
    }

    /// Project R11 content findings for a retained frame in encoding order.
    ///
    /// Envelope and payload-integrity findings are separate. A dropped or
    /// held term or row belongs to the fold step, not to this projection.
    pub fn frame_content_findings(
        &self,
        segment: u64,
        position: usize,
    ) -> Option<impl Iterator<Item = FrameRecordFinding> + '_> {
        let offset = self.report_frame(segment, position)?.offset;
        let start = self
            .frame_content_observations
            .partition_point(|&(at, _)| at < offset);
        Some(
            self.frame_content_observations[start..]
                .iter()
                .take_while(move |&&(at, _)| at == offset)
                .map(|&(_, finding)| finding),
        )
    }

    /// Project R13 findings whose position names a frame, in encoding order.
    ///
    /// Snapshot-locator findings belong to the segment's list.
    pub fn frame_commit_findings(
        &self,
        segment: u64,
        position: usize,
    ) -> Option<impl Iterator<Item = FrameRecordFinding>> {
        use FrameRecordFinding as Finding;
        let offset = self.report_frame(segment, position)?.offset;
        let commit = [&self.invalid_commits, &self.interrupted_commits]
            .into_iter()
            .find_map(|checks| {
                checks
                    .binary_search_by_key(&offset, |&(at, _)| at)
                    .ok()
                    .map(|index| checks[index].1)
            });
        let tail = self
            .segment_durability
            .binary_search_by_key(&segment, |durability| durability.segment)
            .ok()
            .and_then(|index| self.segment_durability[index].uncommitted_tail)
            .filter(|tail| tail.position == position);
        Some(
            [
                commit
                    .filter(|check| !check.count_matches)
                    .map(|check| Finding::CommitCountMismatch(check.actual_count)),
                commit
                    .filter(|check| !check.root_matches)
                    .map(|_| Finding::CommitRootMismatch),
                tail.map(|tail| Finding::UncommittedTail(tail.count)),
            ]
            .into_iter()
            .flatten(),
        )
    }

    /// Project the R16 findings of the whole-file fold, in encoding order.
    ///
    /// Per-frame term and row flags produce at most one finding per code.
    /// Distinct missing value pairs and conflicting declarations retain their
    /// multiplicity even when they encode to identical records.
    pub fn frame_fold_findings(
        &self,
        segment: u64,
        position: usize,
    ) -> Option<impl Iterator<Item = FrameRecordFinding>> {
        use FrameRecordFinding as Finding;
        let offset = self.report_frame(segment, position)?.offset;
        let mut missing = 0;
        let [
            mut forward,
            mut position_constraint,
            mut ill_formed,
            mut opaque,
        ] = [false; 4];
        let start = self
            .frame_failures
            .partition_point(|error| error.offset < offset);
        for error in self.frame_failures[start..]
            .iter()
            .take_while(|error| error.offset == offset)
        {
            match &error.failure {
                ReadFailure::Definitions(terms) => {
                    missing += terms.missing_values.len();
                    forward |= terms.forward_reference;
                    position_constraint |= terms.position_constraint;
                    ill_formed |= terms.ill_formed_term;
                }
                ReadFailure::Rows(rows) => {
                    forward |= rows.forward_reference;
                    position_constraint |= rows.position_constraint;
                    opaque |= rows.opaque_term;
                }
                _ => {}
            }
        }
        if let Ok(index) = self
            .reference_findings
            .binary_search_by_key(&offset, |finding| finding.at.offset)
        {
            let references = self.reference_findings[index];
            forward |= references.forward_reference;
            opaque |= references.opaque_term;
        }
        let first = self
            .blob_length_conflicts
            .partition_point(|&at| at < offset);
        let conflicts = self.blob_length_conflicts[first..].partition_point(|&at| at == offset);
        Some(
            core::iter::repeat_n(Finding::MissingValue, missing)
                .chain(
                    [
                        forward.then_some(Finding::ForwardReference),
                        position_constraint.then_some(Finding::PositionConstraint),
                        ill_formed.then_some(Finding::IllFormedTerm),
                        opaque.then_some(Finding::OpaqueTerm),
                    ]
                    .into_iter()
                    .flatten(),
                )
                .chain(core::iter::repeat_n(
                    Finding::ConflictingDeclaration,
                    conflicts,
                )),
        )
    }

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
        let wire = self.report_frame(segment, position)?;
        if wire.frame_type == Some(FrameType::Parity as u64) {
            return None;
        }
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
        let payload = detail
            .and_then(|entry| entry.payload)
            .and_then(payload_finding);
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

    /// Project the findings attached to a parity frame, in P7 step order.
    ///
    /// Returns no result for an absent frame or a frame of another type. The
    /// unprotected tail belongs to the segment, not to the frame.
    pub fn frame_parity_findings(
        &self,
        segment: u64,
        position: usize,
    ) -> Option<impl Iterator<Item = FrameRecordFinding>> {
        use FrameRecordFinding as Finding;
        use ParityFindingKind as Kind;

        let key = (segment, position);
        let wire = self.report_frame(segment, position)?;
        if wire.frame_type != Some(FrameType::Parity as u64) {
            return None;
        }
        // R7 precedes R8 and R9. Within R8, P2 codes order damage, the two
        // mismatch reasons, unexplained shards, and stale placement.
        let mut ordered = [None; 9];
        ordered[1] = self
            .frame_wire_findings
            .binary_search_by_key(&key, |frame| (frame.segment, frame.position))
            .ok()
            .and_then(|index| self.frame_wire_findings[index].payload)
            .and_then(payload_finding);
        for finding in self
            .parity_findings
            .iter()
            .filter(|finding| finding.offset == wire.offset)
        {
            let (slot, finding) = match finding.kind {
                Kind::UnknownGeometry(_) => (
                    0,
                    Finding::UnknownType(UnknownFrameType::Noncritical(FrameType::Parity as u64)),
                ),
                Kind::Unchecked(refusal) => (1, Finding::PayloadUnchecked(refusal)),
                Kind::Damaged => {
                    ordered[1] = None;
                    (2, Finding::ParityDamaged)
                }
                Kind::DataMismatch(count) => (3, Finding::ParityDataMismatch(count)),
                Kind::ParityMismatch(count) => (4, Finding::ParityShardMismatch(count)),
                Kind::Unexplained(count) => (5, Finding::ParityUnexplained(count)),
                Kind::Stale => (6, Finding::ParityStale),
                Kind::RepairFailed(cause) => (7, Finding::RepairFailed(cause)),
                Kind::Repaired(count) => (8, Finding::Repaired(count)),
                Kind::UnprotectedTail(_) => continue,
            };
            ordered[slot] = Some(finding);
        }
        Some(ordered.into_iter().flatten())
    }
}

fn payload_finding(verdict: PayloadVerdict) -> Option<FrameRecordFinding> {
    use FrameRecordFinding as Finding;
    match verdict {
        PayloadVerdict::Unchecked(refusal) => Some(Finding::PayloadUnchecked(refusal)),
        PayloadVerdict::PayloadDigest => Some(Finding::PayloadDamaged(PayloadDamageReason::Digest)),
        PayloadVerdict::DecodedLength => Some(Finding::PayloadDamaged(PayloadDamageReason::Length)),
        PayloadVerdict::DecodeFailed | PayloadVerdict::TrailingCompressedBytes => {
            Some(Finding::PayloadDamaged(PayloadDamageReason::Decode))
        }
        _ => None,
    }
}

/// Checked fields of a P7 frame record not supplied by its wire observation.
#[derive(Clone, Copy, Debug)]
pub struct FrameRecordParts<'a> {
    /// Verification results in signature-record order.
    pub signatures: &'a [SignatureCheck],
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
        write_fold(sink, self.fold)?;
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
    WireFinding {
        code,
        reason,
        subject,
        position: Some(wire.position as u64),
        offset: has_extent.then_some(wire.offset as u64),
        length: has_extent.then_some(wire.length as u64),
        count,
    }
    .write(sink)
}

type FindingFields = (u64, Option<u64>, Option<(u64, u64)>, bool, Option<u64>);

const fn finding_fields(finding: FrameRecordFinding) -> FindingFields {
    use FrameRecordFinding::{
        ChainBreak, DeclaredOrder, FormedCapacity, HealedLink, Malformed, ParityDamaged,
        ParityDataMismatch, ParityShardMismatch, ParityStale, ParityUnexplained, PayloadDamaged,
        PayloadUnchecked, RepairFailed, Repaired, StoredCheckMismatch, UnknownType,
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
        ParityDamaged => (30, None, None, false, None),
        ParityDataMismatch(count) => (31, Some(40), None, false, Some(count as u64)),
        ParityShardMismatch(count) => (31, Some(41), None, false, Some(count as u64)),
        ParityUnexplained(count) => (32, None, None, false, Some(count as u64)),
        ParityStale => (33, None, None, false, None),
        RepairFailed(cause) => {
            let reason = match cause {
                ParityRepairFailure::TooManyErasures => 42,
                ParityRepairFailure::VerifyFailed => 43,
            };
            (34, Some(reason), None, false, None)
        }
        Repaired(count) => (35, None, None, false, Some(count as u64)),
        FormedCapacity(count) => (20, Some(90), None, true, Some(count)),
        DeclaredOrder => (21, None, None, false, None),
        FrameRecordFinding::CommitCountMismatch(count) => (15, None, None, false, Some(count)),
        FrameRecordFinding::CommitRootMismatch => (16, None, None, false, None),
        FrameRecordFinding::UncommittedTail(count) => (17, None, None, false, Some(count)),
        FrameRecordFinding::MissingValue => (19, Some(26), None, false, None),
        FrameRecordFinding::ForwardReference => (22, None, None, false, None),
        FrameRecordFinding::PositionConstraint => (23, None, None, false, None),
        FrameRecordFinding::IllFormedTerm => (24, None, None, false, None),
        FrameRecordFinding::OpaqueTerm => (25, None, None, false, None),
        FrameRecordFinding::ConflictingDeclaration => (45, None, None, false, None),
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
