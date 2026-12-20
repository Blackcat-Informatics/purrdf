// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{
    collections::TryReserveError,
    io::{self, Write},
};

use purrdf_lex::cbor::head;

use super::ReportError;
use super::file_findings::{WireFinding, WireSubject};
use super::own_segment::admitted_closing_index_frame;
use super::report_records::{canonical_check_code, status_fields};
use crate::v2::fields::{push, write_option, write_uint};
use crate::v2::forward::{
    ContentFinding, FrameFold, FrameFoldResult, OpaqueReason, PayloadVerdict, PrefixClaim,
    SealFinding, SealNotice, UncommittedFrameTail,
};
use crate::v2::references::{MissingReferent, SuppressionKind};
use crate::v2::sealing::{FORBIDDEN_INDEX, KeyFindingReason, SealError};
use crate::v2::{
    CommitCheck, ContentError, FrameType, FrameWireFindings, FrameWireResult, LinkState,
    MalformedReason, ParityFindingKind, ParityRepairFailure, PayloadOutcome, PayloadRefusal,
    PayloadUnchecked, ProfileViolation, RdfGraph, ReadFailure, RebuildResult, RebuildState,
    SignatureCheck, StoredState, SummaryClaim, UnknownFrameType,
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
    /// A stored unit's bytes do not have its declared digest.
    UnitDigestMismatch,
    /// A rebuild failed its declared length check.
    RebuildLengthMismatch,
    /// A rebuild failed its declared digest check.
    RebuildDigestMismatch,
    /// A rebuild stopped at an unavailable chunk.
    MissingChunk,
    /// The total rebuild budget refused a declaration at this count.
    RebuiltCapacity(u64),
    /// A folded chunk declaration had no reference in its segment.
    UnreferencedUnit,
    /// A binding referred to a missing or unavailable object.
    UnresolvedReferent(MissingReferent),
    /// A suppression entry of this kind matched nothing.
    UnmatchedSuppression(SuppressionKind),
    /// A binding leaf names no node.
    BindingUnanchored,
    /// The claimed index head or ordinary frame count disagrees.
    IndexHeadMismatch,
    /// The claimed index range root disagrees.
    IndexRangeRootMismatch,
    /// The claimed type runs, graph directory or statistics disagree.
    IndexDirectoryMismatch,
    /// The claimed content digest disagrees.
    IndexContentDigestMismatch,
    /// The claimed pack-member directory disagrees.
    IndexPackMembersMismatch,
    /// A summary's value range contradicts the covered row occurrences.
    SummaryRange,
    /// A summary's membership filter lacks a covered row term.
    SummaryMembership,
    /// A string index's binding or filter contradicts the unit it names.
    StringIndex,
    /// A source index's postings contradict the records they cover.
    SourceIndex,
}

/// R19 findings of the contradicted summary entries, in kind order.
pub(super) fn summary_findings(
    claims: [Option<SummaryClaim>; 2],
) -> impl Iterator<Item = FrameRecordFinding> {
    claims
        .into_iter()
        .zip([
            FrameRecordFinding::SummaryRange,
            FrameRecordFinding::SummaryMembership,
        ])
        .filter_map(|(claim, finding)| {
            (claim == Some(SummaryClaim::Contradicted)).then_some(finding)
        })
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
    /// A `stored_reference` names no eligible, verified direct frame
    /// earlier in its segment.
    ReferenceTarget,
}

impl RdfGraph<'_> {
    /// Encode the P7 frame record from the whole reader's retained observations.
    ///
    /// # Errors
    /// Returns an error if the frame is absent, the findings cannot be
    /// collected, or the sink cannot write the record.
    pub fn write_frame_read_result<W: Write + ?Sized>(
        &self,
        segment: u64,
        position: usize,
        sink: &mut W,
    ) -> io::Result<()> {
        let wire = self.report_frame(segment, position).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no retained GTS frame at this position",
            )
        })?;
        let parity = self
            .parity_findings
            .iter()
            .filter(|finding| finding.offset == wire.offset)
            .map(|finding| finding.kind);
        let keys = self.key_findings.iter().filter_map(|&(segment, finding)| {
            (segment == wire.segment && finding.position == wire.position as u64)
                .then_some(finding.reason)
        });
        self.write_retained_frame_result(wire, parity, keys, sink)
            .map(|_| ())
    }

    pub(super) fn write_retained_frame_result<W: Write + ?Sized>(
        &self,
        wire: FrameWireResult,
        parity: impl Iterator<Item = ParityFindingKind>,
        keys: impl Iterator<Item = KeyFindingReason>,
        sink: &mut W,
    ) -> io::Result<bool> {
        let (signatures, findings) = self.retained_frame_evidence(wire, parity, keys)?;
        let limited = findings.iter().any(|finding| finding.exceeds_capacity());
        let rebuilds = at_offset(&self.rebuilds, wire.offset, |rebuild| rebuild.offset);
        FrameReport::from(wire).write(
            sink,
            signatures,
            |sink| write_rebuilds(rebuilds, sink),
            findings.into_iter(),
        )?;
        Ok(limited)
    }

    pub(super) fn retained_frame_evidence(
        &self,
        wire: FrameWireResult,
        parity: impl Iterator<Item = ParityFindingKind>,
        keys: impl Iterator<Item = KeyFindingReason>,
    ) -> Result<(&[SignatureCheck], Vec<WireFinding>), ReportError> {
        let (segment, position) = (wire.segment, wire.position);
        let signatures = self
            .signatures
            .binary_search_by_key(&(segment, position), |signature| {
                (signature.segment, signature.position)
            })
            .ok()
            .map_or(&[][..], |index| self.signatures[index].checks.as_slice());
        let findings = self.ordered_frame_findings(wire, signatures, parity, keys)?;
        Ok((signatures, findings))
    }

    fn ordered_frame_findings(
        &self,
        wire: FrameWireResult,
        signatures: &[SignatureCheck],
        parity: impl Iterator<Item = ParityFindingKind>,
        keys: impl Iterator<Item = KeyFindingReason>,
    ) -> Result<Vec<WireFinding>, ReportError> {
        let (segment, position) = (wire.segment, wire.position);
        let mut findings = Vec::new();
        let rebuild = self.frame_rebuild_findings(segment, position)?;
        let resolution = self.frame_resolution_findings(segment, position)?;
        let report = FrameReport::from(wire);
        let detail = self.report_wire_findings(wire);
        let envelope = detail.map(|mut entry| {
            if wire.closing_index && entry.malformed == Some(FORBIDDEN_INDEX) {
                entry.malformed = None;
            }
            entry
        });
        let early = (wire.frame_type != Some(FrameType::Parity as u64))
            .then(|| report.retained_envelope_findings(envelope))
            .into_iter()
            .flatten()
            .chain(
                self.retained_parity_findings(wire, parity)
                    .into_iter()
                    .flatten(),
            );
        for finding in early {
            push(&mut findings, report.finding(finding))?;
        }
        let content_start = findings.len();
        for finding in self
            .frame_content_findings(segment, position)
            .into_iter()
            .flatten()
        {
            push(&mut findings, report.finding(finding))?;
        }
        self.append_sealing_findings(wire, report, detail, keys, &mut findings)?;
        order_report_content(&mut findings, content_start);
        let scope = self
            .seal_scope_violations
            .binary_search(&wire.offset)
            .is_ok();
        let later = self
            .frame_commit_findings(segment, position)
            .into_iter()
            .flatten()
            .chain(rebuild.into_iter().flatten())
            .map(|finding| report.finding(finding))
            .chain(scope.then_some(bare_frame_finding(report.position, 53)))
            .chain(
                self.frame_fold_findings(segment, position)
                    .into_iter()
                    .flatten()
                    .chain(resolution.into_iter().flatten())
                    .map(|finding| report.finding(finding)),
            )
            .chain(self.index_report_findings(wire));
        let private_indexes = at_offset(&self.sealed_member_findings, wire.offset, |entry| {
            entry.offset
        })
        .iter()
        .flat_map(|entry| {
            (0..entry.count).map(|_| WireFinding {
                reason: Some(95),
                ..bare_frame_finding(report.position, 18)
            })
        });
        for finding in later.chain(private_indexes) {
            push(&mut findings, finding)?;
        }
        let position = wire.position as u64;
        append_signature_findings(&mut findings, position, signatures)?;
        let key = (wire.segment, Some(position));
        let first = self
            .profile_violations
            .partition_point(|violation| (violation.segment, violation.position) < key);
        append_profile_findings(
            &mut findings,
            (wire.segment, position),
            self.profile_violations[first..]
                .iter()
                .take_while(|entry| (entry.segment, entry.position) == key),
        )?;
        if let Some(difference) = self
            .segment_labelling(wire.segment)
            .and_then(|label| label.canonical.first_difference)
            .filter(|difference| difference.position == wire.position)
        {
            push(
                &mut findings,
                WireFinding {
                    reason: Some(64 + u64::from(canonical_check_code(difference.reason))),
                    ..bare_frame_finding(position, 27)
                },
            )?;
        }
        Ok(findings)
    }

    fn append_sealing_findings(
        &self,
        wire: FrameWireResult,
        report: FrameReport,
        outer: Option<FrameWireFindings>,
        keys: impl Iterator<Item = KeyFindingReason>,
        findings: &mut Vec<WireFinding>,
    ) -> Result<(), ReportError> {
        let mut emit = |finding| push(findings, finding);
        for reason in keys {
            emit(report.key_finding(reason))?;
        }
        let is_index = wire.closing_index;
        if !is_index && wire.frame_type != Some(FrameType::Sealed as u64) {
            return Ok(());
        }
        let failures = at_offset(&self.frame_failures, wire.offset, |error| error.offset);
        if is_index {
            if failures.iter().any(|error| {
                matches!(error.failure, ReadFailure::Wire(reason) if reason == FORBIDDEN_INDEX)
            }) {
                emit(report.finding(FrameRecordFinding::Malformed(FORBIDDEN_INDEX.reason)))?;
            }
            return Ok(());
        }
        // Opening the inner payload is only possible after the outer payload verified.
        let outer_payload_finding = outer.and_then(|entry| entry.payload);
        for error in failures {
            let finding = match &error.failure {
                ReadFailure::PayloadRefusal(refusal) if outer_payload_finding.is_none() => {
                    report.finding(FrameRecordFinding::PayloadUnchecked(*refusal))
                }
                ReadFailure::PayloadDamage(damage) if outer_payload_finding.is_none() => {
                    let Some(finding) = payload_finding(PayloadVerdict::damaged(damage)) else {
                        continue;
                    };
                    report.finding(finding)
                }
                ReadFailure::Wire(error)
                    if error.reason == MalformedReason::CodecConstraint
                        && outer.and_then(|entry| entry.malformed).is_none() =>
                {
                    report.finding(FrameRecordFinding::Malformed(error.reason))
                }
                ReadFailure::Seal(SealError::Aead) => report.seal_finding(SealFinding::Aead),
                ReadFailure::Seal(SealError::Commitment) => {
                    report.seal_finding(SealFinding::Commitment)
                }
                ReadFailure::FailedOpenings => report.seal_finding(SealFinding::FailedOpenings),
                _ => continue,
            };
            emit(finding)?;
        }
        Ok(())
    }

    fn segment_labelling(&self, segment: u64) -> Option<&crate::v2::SegmentContentLabelling> {
        let labels = &self.read_labelling()?.segments;
        labels
            .binary_search_by_key(&segment, |label| label.segment)
            .ok()
            .map(|index| &labels[index])
    }

    fn index_report_findings(&self, wire: FrameWireResult) -> impl Iterator<Item = WireFinding> {
        let observed = self
            .index_checks
            .binary_search_by_key(&wire.offset, |check| check.offset)
            .ok()
            .map(|index| &self.index_checks[index]);
        let prefix = observed.and_then(|index| index.prefix.as_ref().ok());
        let label = self.segment_labelling(wire.segment);
        let closing = label
            .and_then(|label| label.closing_index)
            .filter(|index| index.offset == wire.offset);
        let digest_mismatch = closing.is_some_and(|check| !check.content_digest_matches)
            || observed.is_some_and(|index| {
                self.source_read_failure().is_none()
                    && index.fold_claims.is_none()
                    && wire.frame_type != Some(FrameType::StructuralIndex as u64)
                    && prefix.is_some()
                    && label.is_some_and(|label| {
                        label.content_digest.as_ref().is_ok_and(|digest| {
                            *digest != index.declared_digest
                                && self.report_admitted_closing_index(wire)
                        })
                    })
            });
        [
            prefix
                .is_some_and(|check| !check.head_matches)
                .then_some(FrameRecordFinding::IndexHeadMismatch),
            prefix
                .is_some_and(|check| !check.root_matches)
                .then_some(FrameRecordFinding::IndexRangeRootMismatch),
            digest_mismatch.then_some(FrameRecordFinding::IndexContentDigestMismatch),
            prefix
                .is_some_and(|check| check.pack_members_match == Some(false))
                .then_some(FrameRecordFinding::IndexPackMembersMismatch),
            (prefix.is_some_and(|check| {
                !check.type_runs_match || check.graph_directory_matches == Some(false)
            }) || closing.is_some_and(|check| !check.statistics_match))
            .then_some(FrameRecordFinding::IndexDirectoryMismatch),
        ]
        .into_iter()
        .flatten()
        .map(move |finding| frame_finding(wire, finding))
    }

    fn report_admitted_closing_index(&self, wire: FrameWireResult) -> bool {
        if self.item_refusal.is_some() {
            return false;
        }
        let start = self
            .frame_wire
            .partition_point(|frame| frame.segment < wire.segment);
        let end =
            start + self.frame_wire[start..].partition_point(|frame| frame.segment == wire.segment);
        let extent = start..end;
        // Recovery can leave the index unusable for answering requests while
        // its checked digest still disagrees with the retained own fold.
        // Report that disagreement without admitting an index claim.
        admitted_closing_index_frame(
            &self.frame_wire[extent.clone()],
            &self.ordinary_folds[extent],
        )
        .is_some_and(|last| last.offset == wire.offset)
    }

    /// Native rebuild outcomes for this frame in declaration or member order.
    #[must_use]
    pub fn frame_rebuilds(&self, segment: u64, position: usize) -> Option<&[RebuildResult]> {
        let offset = self.report_frame(segment, position)?.offset;
        Some(at_offset(&self.rebuilds, offset, |rebuild| rebuild.offset))
    }

    /// Project R14 unit and rebuild findings for a retained frame.
    ///
    /// Unit and declaration observations retain their multiplicity. Findings
    /// are sorted by deterministic encoding.
    ///
    /// # Errors
    /// Returns an allocation error if the findings cannot be retained.
    pub fn frame_rebuild_findings(
        &self,
        segment: u64,
        position: usize,
    ) -> Result<Option<Vec<FrameRecordFinding>>, TryReserveError> {
        use FrameRecordFinding as Finding;
        let Some(frame) = self.report_frame(segment, position) else {
            return Ok(None);
        };
        let offset = frame.offset;
        let mut findings = Vec::new();
        for _ in at_offset(&self.damaged_unit_offsets, offset, |at| *at) {
            push(&mut findings, Finding::UnitDigestMismatch)?;
        }
        for result in at_offset(&self.rebuilds, offset, |rebuild| rebuild.offset) {
            let finding = match result.state {
                RebuildState::Verified => continue,
                RebuildState::MissingUnit => Finding::MissingChunk,
                RebuildState::BlobLength => Finding::RebuildLengthMismatch,
                RebuildState::BlobDigest => Finding::RebuildDigestMismatch,
                RebuildState::Refused { count } => Finding::RebuiltCapacity(count),
            };
            push(&mut findings, finding)?;
        }
        for _ in at_offset(&self.unreferenced_units, offset, |unit| unit.offset) {
            push(&mut findings, Finding::UnreferencedUnit)?;
        }
        findings.sort_unstable_by_key(|&finding| finding_fields(finding));
        Ok(Some(findings))
    }

    /// Project R17 referent and suppression findings for a retained frame.
    ///
    /// Distinct missing referents with the same reason remain separate
    /// findings. A suppression kind appears at most once per frame.
    ///
    /// # Errors
    /// Returns an allocation error if the findings cannot be retained.
    pub fn frame_resolution_findings(
        &self,
        segment: u64,
        position: usize,
    ) -> Result<Option<Vec<FrameRecordFinding>>, TryReserveError> {
        use FrameRecordFinding as Finding;
        let Some(frame) = self.report_frame(segment, position) else {
            return Ok(None);
        };
        let offset = frame.offset;
        let mut findings = Vec::new();
        for &(_, _, reason) in at_offset(&self.references.missing, offset, |(at, _, _)| at.offset) {
            push(&mut findings, Finding::UnresolvedReferent(reason))?;
        }
        for unmatched in at_offset(&self.references.visible.unmatched, offset, |finding| {
            finding.offset
        }) {
            push(&mut findings, Finding::UnmatchedSuppression(unmatched.kind))?;
        }
        if self
            .references
            .unanchored
            .binary_search_by_key(&offset, |at| at.offset)
            .is_ok()
        {
            push(&mut findings, Finding::BindingUnanchored)?;
        }
        findings.sort_unstable_by_key(|&finding| finding_fields(finding));
        Ok(Some(findings))
    }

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
        push(&mut self.frame_content_observations, (offset, finding))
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

    /// Project retained R11 content observations for a frame in encoding order.
    ///
    /// Envelope and payload-integrity findings are separate. A dropped or
    /// held term or row belongs to the fold step, not to this projection.
    /// The encoded frame record also includes the separate sealing evidence.
    pub fn frame_content_findings(
        &self,
        segment: u64,
        position: usize,
    ) -> Option<impl Iterator<Item = FrameRecordFinding> + '_> {
        let offset = self.report_frame(segment, position)?.offset;
        Some(
            at_offset(&self.frame_content_observations, offset, |&(at, _)| at)
                .iter()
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
        Some(commit_findings(commit, tail.map(|tail| tail.count)))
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
        for error in at_offset(&self.frame_failures, offset, |error| error.offset) {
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
        let conflicts = at_offset(&self.blob_length_conflicts, offset, |at| *at).len();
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

    /// Project a non-parity frame's envelope findings in P7 step order.
    ///
    /// Returns no result for an absent frame or a parity frame, whose findings
    /// are governed separately by P5. Content, commit and rebuild findings do
    /// not enter this projection.
    pub fn frame_envelope_findings(
        &self,
        segment: u64,
        position: usize,
    ) -> Option<impl Iterator<Item = FrameRecordFinding>> {
        let wire = self.report_frame(segment, position)?;
        if wire.frame_type == Some(FrameType::Parity as u64) {
            return None;
        }
        Some(FrameReport::from(wire).retained_envelope_findings(self.report_wire_findings(wire)))
    }

    fn report_wire_findings(&self, wire: FrameWireResult) -> Option<FrameWireFindings> {
        self.frame_wire_findings
            .binary_search_by_key(&(wire.segment, wire.position), |frame| {
                (frame.segment, frame.position)
            })
            .ok()
            .map(|index| self.frame_wire_findings[index])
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
        let wire = self.report_frame(segment, position)?;
        self.retained_parity_findings(
            wire,
            self.parity_findings
                .iter()
                .filter(move |finding| finding.offset == wire.offset)
                .map(|finding| finding.kind),
        )
    }

    fn retained_parity_findings(
        &self,
        wire: FrameWireResult,
        native: impl Iterator<Item = ParityFindingKind>,
    ) -> Option<impl Iterator<Item = FrameRecordFinding>> {
        if wire.frame_type != Some(FrameType::Parity as u64) {
            return None;
        }
        let key = (wire.segment, wire.position);
        let payload = self
            .frame_wire_findings
            .binary_search_by_key(&key, |frame| (frame.segment, frame.position))
            .ok()
            .and_then(|index| self.frame_wire_findings[index].payload);
        Some(parity_findings(payload, native))
    }
}

pub(super) fn at_offset<T, K: Copy + Ord>(
    observations: &[T],
    offset: K,
    at: impl Fn(&T) -> K,
) -> &[T] {
    let first = observations.partition_point(|observation| at(observation) < offset);
    let equal = observations[first..].partition_point(|observation| at(observation) == offset);
    &observations[first..first + equal]
}

fn payload_finding(verdict: PayloadVerdict) -> Option<FrameRecordFinding> {
    use FrameRecordFinding as Finding;
    match verdict {
        // An inherited refusal is reported once, at its target.
        PayloadVerdict::Unchecked(PayloadRefusal::Inherited { .. }) => None,
        PayloadVerdict::Unchecked(refusal) => Some(Finding::PayloadUnchecked(refusal)),
        PayloadVerdict::ReferenceTarget => Some(Finding::PayloadDamaged(
            PayloadDamageReason::ReferenceTarget,
        )),
        PayloadVerdict::PayloadDigest => Some(Finding::PayloadDamaged(PayloadDamageReason::Digest)),
        PayloadVerdict::DecodedLength => Some(Finding::PayloadDamaged(PayloadDamageReason::Length)),
        PayloadVerdict::DecodeFailed | PayloadVerdict::TrailingCompressedBytes => {
            Some(Finding::PayloadDamaged(PayloadDamageReason::Decode))
        }
        _ => None,
    }
}

fn parity_findings(
    payload: Option<PayloadVerdict>,
    native: impl IntoIterator<Item = ParityFindingKind>,
) -> impl Iterator<Item = FrameRecordFinding> {
    use FrameRecordFinding as Finding;
    use ParityFindingKind as Kind;

    // R7 precedes R8 and R9. Within R8, order by P2 code and reason.
    let mut ordered = [None; 9];
    ordered[1] = payload.and_then(payload_finding);
    for finding in native {
        let (slot, finding) = match finding {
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
    ordered.into_iter().flatten()
}

fn commit_findings(
    commit: Option<CommitCheck>,
    tail: Option<u64>,
) -> impl Iterator<Item = FrameRecordFinding> {
    use FrameRecordFinding as Finding;
    [
        commit
            .filter(|check| !check.count_matches)
            .map(|check| Finding::CommitCountMismatch(check.actual_count)),
        commit
            .filter(|check| !check.root_matches)
            .map(|_| Finding::CommitRootMismatch),
        tail.map(Finding::UncommittedTail),
    ]
    .into_iter()
    .flatten()
}

fn append_signature_findings(
    findings: &mut Vec<WireFinding>,
    position: u64,
    signatures: &[SignatureCheck],
) -> Result<(), ReportError> {
    let start = findings.len();
    for signature in signatures {
        let (status, reason) = status_fields(signature.status)?;
        if let Some(reason) = reason {
            push(
                findings,
                WireFinding {
                    reason: Some(reason),
                    subject: Some(WireSubject::Code(3, signature.algorithm)),
                    ..bare_frame_finding(position, status + 38)
                },
            )?;
        }
    }
    findings[start..].sort_unstable();
    Ok(())
}

fn append_profile_findings<'a>(
    findings: &mut Vec<WireFinding>,
    (segment, position): (u64, u64),
    profiles: impl IntoIterator<Item = &'a ProfileViolation>,
) -> Result<(), ReportError> {
    let start = findings.len();
    for violation in profiles {
        if (violation.segment, violation.position) != (segment, Some(position)) {
            continue;
        }
        push(
            findings,
            WireFinding {
                subject: Some(WireSubject::Profile(
                    violation.check.profile() as u64,
                    Some(violation.check.number()),
                )),
                offset: violation.offset,
                length: violation.length,
                count: violation.count,
                ..bare_frame_finding(position, 46)
            },
        )?;
    }
    findings[start..].sort_unstable();
    Ok(())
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
    /// An inherited payload refusal has no finding of its own: its target's
    /// finding reports it.
    ///
    /// # Errors
    /// Returns `InvalidInput`, before writing, when a finding is an inherited
    /// payload refusal, or a sink error if the record cannot be written.
    pub fn write_read_result<W: Write + ?Sized>(
        self,
        parts: FrameRecordParts<'_>,
        sink: &mut W,
    ) -> io::Result<()> {
        if parts.findings.iter().any(|finding| {
            matches!(
                finding,
                FrameRecordFinding::PayloadUnchecked(PayloadRefusal::Inherited { .. })
            )
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "an inherited payload refusal has no finding of its own",
            ));
        }
        FrameReport::from(self).write(
            sink,
            parts.signatures,
            |sink| write_rebuilds(parts.rebuilds, sink),
            parts
                .findings
                .iter()
                .map(|&finding| frame_finding(self, finding)),
        )
    }
}

/// Point-local sealing notices in native identity order. Keep different
/// recipient indexes even when their P7 representations are identical.
pub(super) struct SealingReport {
    keys: Vec<SealNotice>,
    earlier_indexes: bool,
    pub(super) canonical_header: Option<(u64, u64)>,
}

impl SealingReport {
    pub(super) fn new(segment: u64, notices: &[SealNotice]) -> Result<Self, TryReserveError> {
        let mut report = Self {
            keys: Vec::new(),
            earlier_indexes: false,
            canonical_header: None,
        };
        for &notice in notices.iter().filter(|notice| notice.key().0 == segment) {
            match notice {
                SealNotice::Key { .. } => push(&mut report.keys, notice)?,
                SealNotice::ClearIndexLayout {
                    canonical_header,
                    earlier_indexes,
                    ..
                } => {
                    report.canonical_header = canonical_header.or(report.canonical_header);
                    report.earlier_indexes |= earlier_indexes;
                }
            }
        }
        report
            .keys
            .sort_unstable_by_key(|notice| (notice.key(), notice.count()));
        report.keys.dedup_by(|newer, older| {
            if newer.key() == older.key() {
                *older = *newer;
                true
            } else {
                false
            }
        });
        Ok(report)
    }

    pub(super) const fn forbids_index(&self, frame: &FrameFoldResult) -> bool {
        self.earlier_indexes && frame.closing_index
    }

    pub(super) fn malformed_recipient(&self) -> bool {
        self.keys.iter().any(|notice| {
            matches!(
                notice, SealNotice::Key { finding, .. }
                    if matches!(finding.reason, KeyFindingReason::Recipient { .. })
            )
        })
    }

    fn findings(&self, frame: FrameReport) -> impl Iterator<Item = WireFinding> + '_ {
        let start = self
            .keys
            .partition_point(|notice| notice.key().1 < frame.position);
        self.keys[start..]
            .iter()
            .take_while(move |notice| notice.key().1 == frame.position)
            .filter_map(move |notice| {
                let SealNotice::Key { finding, .. } = notice else {
                    return None;
                };
                Some(frame.key_finding(finding.reason))
            })
    }
}

impl FrameFoldResult {
    /// Encode a forward frame with its native findings and point context.
    ///
    /// Supply the tail of this segment and the active stream profile findings
    /// at the same point as this frame. Use [`Self::write_read_result_with_sealing`]
    /// to include notices delivered separately. A temporary projection may have
    /// checked decoded grammar without admitting the frame's terms and rows.
    ///
    /// # Errors
    /// Returns an error from collecting findings or writing the frame record.
    pub fn write_read_result<W: Write + ?Sized>(
        &self,
        tail: Option<UncommittedFrameTail>,
        profiles: &[ProfileViolation],
        sink: &mut W,
    ) -> io::Result<()> {
        self.write_read_result_with_sealing(tail, profiles, &[], sink)
    }

    /// Encode this frame with the sealing notices active at the result point.
    ///
    /// Supply settled notices and temporary replacements that still apply.
    /// Findings for other frames are ignored.
    ///
    /// # Errors
    /// Returns an error from collecting findings or writing the frame record.
    pub fn write_read_result_with_sealing<W: Write + ?Sized>(
        &self,
        tail: Option<UncommittedFrameTail>,
        profiles: &[ProfileViolation],
        notices: &[SealNotice],
        sink: &mut W,
    ) -> io::Result<()> {
        let sealing =
            SealingReport::new(self.segment, notices).map_err(super::report_file::allocation)?;
        self.write_forward_frame(tail, profiles, &sealing, sink)
    }

    pub(super) fn write_forward_frame<W: Write + ?Sized>(
        &self,
        tail: Option<UncommittedFrameTail>,
        profiles: &[ProfileViolation],
        sealing: &SealingReport,
        sink: &mut W,
    ) -> io::Result<()> {
        let mut report = FrameReport::from(self);
        let forbidden = sealing.forbids_index(self);
        if forbidden {
            report.fold = FrameFold::Opaque(OpaqueReason::Malformed);
        }
        let mut findings = Vec::new();
        let mut emit =
            |finding| push(&mut findings, finding).map_err(super::report_file::allocation);
        let parity = (self.frame_type == Some(FrameType::Parity as u64)).then(|| {
            parity_findings(
                Some(self.checks.payload),
                self.findings.parity.into_iter().flatten(),
            )
        });
        for finding in self
            .envelope_read_findings()
            .into_iter()
            .flatten()
            .chain(parity.into_iter().flatten())
        {
            emit(report.finding(finding))?;
        }

        let content_start = findings.len();
        for finding in self
            .content_findings(report, forbidden)
            .chain(sealing.findings(report))
        {
            push(&mut findings, finding).map_err(super::report_file::allocation)?;
        }
        order_report_content(&mut findings, content_start);

        for finding in self.after_content_findings(tail, forbidden) {
            push(&mut findings, report.finding(finding)).map_err(super::report_file::allocation)?;
        }
        append_signature_findings(&mut findings, self.position, &self.signatures)?;
        append_profile_findings(&mut findings, (self.segment, self.position), profiles)?;
        report.write(
            sink,
            &self.signatures,
            |sink| self.write_rebuild_results(sink),
            findings.into_iter(),
        )
    }

    fn content_findings(
        &self,
        report: FrameReport,
        forbidden: bool,
    ) -> impl Iterator<Item = WireFinding> {
        use FrameRecordFinding as Finding;
        let content = if forbidden {
            None
        } else {
            self.findings.content.map(|finding| match finding {
                ContentFinding::Malformed(error) => Finding::Malformed(error.reason),
                ContentFinding::Unknown { kind, .. } => Finding::UnknownType(kind),
                ContentFinding::FormedCapacity(total) => Finding::FormedCapacity(total),
            })
        };
        let wire = self
            .findings
            .sealing_wire
            .map(|(_, p8)| p8)
            .or_else(|| forbidden.then_some(FORBIDDEN_INDEX));
        [
            content,
            self.findings
                .admission
                .order_violated
                .then_some(Finding::DeclaredOrder),
            wire.map(|error| Finding::Malformed(error.reason)),
            self.findings
                .inner_payload
                .then(|| payload_finding(self.checks.payload))
                .flatten(),
        ]
        .into_iter()
        .flatten()
        .map(move |finding| report.finding(finding))
        .chain(
            self.findings
                .sealing
                .map(move |finding| report.seal_finding(finding)),
        )
    }

    fn after_content_findings(
        &self,
        tail: Option<UncommittedFrameTail>,
        forbidden: bool,
    ) -> impl Iterator<Item = FrameRecordFinding> {
        use FrameRecordFinding as Finding;
        let admission = self.findings.admission;
        let tail = tail
            .filter(|tail| tail.position == self.position)
            .map(|tail| tail.count);
        commit_findings(self.checks.commit, tail)
            .chain((0..self.findings.unit_mismatches).map(|_| Finding::UnitDigestMismatch))
            .chain(core::iter::repeat_n(
                Finding::MissingValue,
                admission.missing_values,
            ))
            .chain(
                [
                    admission
                        .rows
                        .forward_reference
                        .then_some(Finding::ForwardReference),
                    admission
                        .rows
                        .position_constraint
                        .then_some(Finding::PositionConstraint),
                    admission.ill_formed_term.then_some(Finding::IllFormedTerm),
                    admission.rows.opaque_term.then_some(Finding::OpaqueTerm),
                ]
                .into_iter()
                .flatten(),
            )
            .chain(
                (!forbidden)
                    .then(|| self.index_read_findings())
                    .into_iter()
                    .flatten(),
            )
    }

    /// Report R4 through R7 for a retained forward frame, in P7 order.
    ///
    /// Parity frames have separate findings and do not enter this projection.
    fn envelope_read_findings(&self) -> Option<impl Iterator<Item = FrameRecordFinding>> {
        let report = FrameReport::from(self);
        (self.frame_type != Some(FrameType::Parity as u64)).then(|| {
            report.envelope_findings(
                self.checks.unknown_type,
                self.findings
                    .sealing_wire
                    .map_or(self.findings.wire, |(outer, _)| outer)
                    .map(|error| error.reason),
                (!self.findings.inner_payload).then_some(self.checks.payload),
            )
        })
    }

    /// Report the failed index comparisons of R19 in deterministic order.
    ///
    /// The count and head of a closing index give one finding even if both
    /// fail. Summary entry findings follow kind order.
    pub(in crate::v2) fn index_read_findings(&self) -> impl Iterator<Item = FrameRecordFinding> {
        let claims = self.findings.index_mismatches;
        let index_claim = (self.findings.index_claim == Some(SummaryClaim::Contradicted))
            .then_some(match self.frame_type {
                Some(kind) if kind == FrameType::StringIndex as u64 => {
                    Some(FrameRecordFinding::StringIndex)
                }
                Some(kind) if kind == FrameType::SourceIndex as u64 => {
                    Some(FrameRecordFinding::SourceIndex)
                }
                _ => None,
            })
            .flatten();
        [
            (claims.contains(&Some(PrefixClaim::FrameCount))
                || claims.contains(&Some(PrefixClaim::Head)))
            .then_some(FrameRecordFinding::IndexHeadMismatch),
            claims
                .contains(&Some(PrefixClaim::RangeRoot))
                .then_some(FrameRecordFinding::IndexRangeRootMismatch),
        ]
        .into_iter()
        .flatten()
        .chain(summary_findings(self.findings.summary_claims))
        .chain(index_claim)
    }
}

#[derive(Clone, Copy)]
struct FrameReport {
    position: u64,
    offset: u64,
    length: u64,
    frame_type: Option<u64>,
    link: LinkState,
    payload: PayloadOutcome,
    stored: Option<StoredState>,
    fold: FrameFold,
}

impl From<FrameWireResult> for FrameReport {
    fn from(wire: FrameWireResult) -> Self {
        Self {
            position: wire.position as u64,
            offset: wire.offset as u64,
            length: wire.length as u64,
            frame_type: wire.frame_type,
            link: wire.link,
            payload: wire.payload,
            stored: wire.stored,
            fold: wire.fold,
        }
    }
}

impl From<&FrameFoldResult> for FrameReport {
    fn from(frame: &FrameFoldResult) -> Self {
        Self {
            position: frame.position,
            offset: frame.offset,
            length: frame.length,
            frame_type: frame.frame_type,
            link: frame.checks.link,
            payload: frame.checks.payload.outcome(),
            stored: frame.checks.stored,
            fold: frame.state,
        }
    }
}

impl FrameReport {
    fn retained_envelope_findings(
        self,
        detail: Option<FrameWireFindings>,
    ) -> impl Iterator<Item = FrameRecordFinding> {
        self.envelope_findings(
            detail.and_then(|entry| entry.unknown_type),
            detail
                .and_then(|entry| entry.malformed)
                .map(|error| error.reason),
            detail.and_then(|entry| entry.payload),
        )
    }

    fn key_finding(self, reason: KeyFindingReason) -> WireFinding {
        match reason {
            KeyFindingReason::Recipient { reason, .. } => {
                self.finding(FrameRecordFinding::Malformed(reason))
            }
            KeyFindingReason::UnwrapFailed { .. } => bare_frame_finding(self.position, 50),
            KeyFindingReason::KeyConflict => bare_frame_finding(self.position, 51),
            KeyFindingReason::SegmentKeyNotHeld { count } => WireFinding {
                count: Some(count),
                ..bare_frame_finding(self.position, 49)
            },
        }
    }

    const fn seal_finding(self, finding: SealFinding) -> WireFinding {
        let (code, reason, count) = match finding {
            SealFinding::Aead => (52, 97, None),
            SealFinding::Commitment => (52, 98, None),
            SealFinding::FailedOpenings => (20, 96, Some(1024)),
        };
        WireFinding {
            reason: Some(reason),
            offset: Some(self.offset),
            length: Some(self.length),
            count,
            ..bare_frame_finding(self.position, code)
        }
    }

    fn envelope_findings(
        self,
        unknown: Option<UnknownFrameType>,
        malformed: Option<MalformedReason>,
        payload: Option<PayloadVerdict>,
    ) -> impl Iterator<Item = FrameRecordFinding> {
        use FrameRecordFinding as Finding;
        let link = match self.link {
            LinkState::Broken if malformed.is_none() => Some(Finding::ChainBreak),
            LinkState::Healed => Some(Finding::HealedLink),
            _ => None,
        };
        // R4 sorts by code, R5 judges links, R6 stored bytes, and R7 payload checks.
        [
            unknown.map(Finding::UnknownType),
            malformed
                .filter(|reason| *reason != MalformedReason::CodecConstraint)
                .map(Finding::Malformed),
            link,
            (self.stored == Some(StoredState::Mismatch)).then_some(Finding::StoredCheckMismatch),
            malformed
                .filter(|reason| *reason == MalformedReason::CodecConstraint)
                .map(Finding::Malformed),
            payload.and_then(payload_finding),
        ]
        .into_iter()
        .flatten()
    }

    fn write<W: Write + ?Sized>(
        self,
        sink: &mut W,
        signatures: &[SignatureCheck],
        write_rebuilds: impl FnOnce(&mut W) -> io::Result<()>,
        findings: impl ExactSizeIterator<Item = WireFinding>,
    ) -> io::Result<()> {
        head::write_head(sink, 4, 11)?;
        write_uint(sink, self.position)?;
        write_uint(sink, self.offset)?;
        write_uint(sink, self.length)?;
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
        head::write_head(sink, 4, signatures.len() as u64)?;
        for signature in signatures {
            signature.write_read_result(sink)?;
        }
        write_fold(sink, self.fold)?;
        write_rebuilds(sink)?;
        head::write_head(sink, 4, findings.len() as u64)?;
        for finding in findings {
            finding.write(sink)?;
        }
        Ok(())
    }

    fn finding(self, finding: FrameRecordFinding) -> WireFinding {
        let (code, reason, subject, has_extent, count) = finding_fields(finding);
        WireFinding {
            code,
            reason,
            subject: subject.map(|(kind, value)| WireSubject::Code(kind, value)),
            position: Some(self.position),
            offset: has_extent.then_some(self.offset),
            length: has_extent.then_some(self.length),
            count,
        }
    }
}

fn write_rebuilds<W: Write + ?Sized>(rebuilds: &[RebuildResult], sink: &mut W) -> io::Result<()> {
    head::write_head(sink, 4, rebuilds.len() as u64)?;
    for rebuild in rebuilds {
        rebuild.write_read_result(sink)?;
    }
    Ok(())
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

fn frame_finding(wire: FrameWireResult, finding: FrameRecordFinding) -> WireFinding {
    FrameReport::from(wire).finding(finding)
}

const fn bare_frame_finding(position: u64, code: u64) -> WireFinding {
    WireFinding {
        code,
        reason: None,
        subject: None,
        position: Some(position),
        offset: None,
        length: None,
        count: None,
    }
}

fn order_report_content(findings: &mut Vec<WireFinding>, start: usize) {
    let content = &mut findings[start..];
    content.sort_unstable();
    // A later layout decision can make a broken frame malformed. Keep its
    // link state and independent checks but do not issue a second finding.
    if content.iter().any(|finding| finding.code == 7) {
        findings.retain(|finding| finding.code != 11);
    }
}

pub(super) const SOURCE_INDEX_FINDING: (u64, u64) = (18, 105);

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
        PayloadUnchecked(PayloadRefusal::NestingDepth) => (
            20,
            Some(100),
            None,
            true,
            Some(super::super::NESTING_LIMIT as u64 + 1),
        ),
        PayloadUnchecked(PayloadRefusal::TotalDecoded(count)) => {
            (20, Some(86), None, true, Some(count))
        }
        // Proof: `payload_finding` maps an inherited refusal to no finding,
        // the sealed and parity paths cannot inherit one, because a
        // `stored_reference` is ill-formed on those frame types (P1-40b),
        // and `FrameWireResult::write_read_result` refuses a caller's
        // inherited refusal before it writes.
        PayloadUnchecked(PayloadRefusal::Inherited { .. }) => {
            panic!("an inherited refusal has no finding of its own")
        }
        PayloadDamaged(reason) => {
            let code = match reason {
                PayloadDamageReason::Digest => 12,
                PayloadDamageReason::Length => 13,
                PayloadDamageReason::Decode => 16,
                PayloadDamageReason::ReferenceTarget => 103,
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
        FrameRecordFinding::UnitDigestMismatch => (13, Some(12), None, true, None),
        FrameRecordFinding::RebuildLengthMismatch => (13, Some(14), None, true, None),
        FrameRecordFinding::RebuildDigestMismatch => (13, Some(15), None, true, None),
        FrameRecordFinding::MissingChunk => (19, Some(24), None, false, None),
        FrameRecordFinding::RebuiltCapacity(count) => (20, Some(89), None, true, Some(count)),
        FrameRecordFinding::UnreferencedUnit => (44, None, None, false, None),
        FrameRecordFinding::UnresolvedReferent(reason) => (
            19,
            Some(match reason {
                MissingReferent::Blob => 27,
                MissingReferent::Frame => 28,
                MissingReferent::State => 29,
                MissingReferent::StateUnavailable => 88,
            }),
            None,
            false,
            None,
        ),
        FrameRecordFinding::UnmatchedSuppression(kind) => (
            28,
            Some(match kind {
                SuppressionKind::Term => 25,
                SuppressionKind::Blob => 27,
                SuppressionKind::Quad => 34,
                SuppressionKind::Reifier => 35,
                SuppressionKind::Graph => 36,
                SuppressionKind::ReifierBinding => 37,
                SuppressionKind::Annotation => 38,
                SuppressionKind::Binding => 39,
            }),
            None,
            false,
            None,
        ),
        FrameRecordFinding::BindingUnanchored => (29, None, None, false, None),
        FrameRecordFinding::IndexHeadMismatch => (18, Some(17), None, false, None),
        FrameRecordFinding::IndexRangeRootMismatch => (18, Some(18), None, false, None),
        FrameRecordFinding::IndexContentDigestMismatch => (18, Some(20), None, false, None),
        FrameRecordFinding::IndexPackMembersMismatch => (18, Some(21), None, false, None),
        FrameRecordFinding::IndexDirectoryMismatch => (18, Some(22), None, false, None),
        FrameRecordFinding::SummaryRange => (18, Some(101), None, false, None),
        FrameRecordFinding::SummaryMembership => (18, Some(102), None, false, None),
        FrameRecordFinding::StringIndex => (18, Some(104), None, false, None),
        FrameRecordFinding::SourceIndex => (
            SOURCE_INDEX_FINDING.0,
            Some(SOURCE_INDEX_FINDING.1),
            None,
            false,
            None,
        ),
    }
}

pub(super) const fn malformed_code(reason: MalformedReason) -> u64 {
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
