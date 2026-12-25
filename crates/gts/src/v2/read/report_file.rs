// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Write};

use purrdf_core::canonical_labelling::{LoweringRefusal, Refusal};
use purrdf_lex::cbor::head;

use super::file_findings::{FileFinding, WireFinding, WireSubject, write_legacy_result};
use super::report_frame::{at_offset, malformed_code};
use super::report_records::canonical_check_code;
use super::{
    FramingDamage, LineageFinding, RdfGraph, ReadFailure, ReadGraph, ReportError, ResyncPast,
    ResyncReach, SegmentExtent, UnprotectedTail, WholeFileRead,
};
use crate::v2::fields::{push, write_option, write_uint as uint};
use crate::v2::forward::{FrameFold, OpaqueReason, OpenerState};
use crate::v2::link::FrameClass;
use crate::v2::sealing::{KeyFinding, KeyFindingReason};
use crate::v2::writer::Buffer;
use crate::v2::{
    Authenticity, ContentLabellingRefusal, FrameType, FrameWireResult, IndexStorageItem,
    IndexStorageProblem, ItemKind, LinkState, MalformedReason, PayloadOutcome, ProfileViolation,
    RebuildState, SegmentContentLabelling,
};

mod forward;
pub use forward::ForwardSegmentReport;
pub(in crate::v2) use forward::write_forward_file_body;

/// Encoded P7 file evidence that no longer borrows or retains the fold.
/// Only the reporting segment's finding array stays open for late checks.
#[derive(Debug)]
pub(super) struct RetainedFileReport {
    bytes: Vec<u8>,
    delayed: Option<DelayedFindings>,
    pub(super) verdict: FileReportVerdict,
}

/// The report-level predicates used by the Bundle profile.
#[derive(Clone, Copy, Debug)]
pub(super) struct FileReportVerdict {
    pub(super) not_a_file: bool,
    pub(super) capacity_limited: bool,
}

#[derive(Debug)]
struct DelayedFindings {
    at: usize,
    entries: Vec<(u8, WireFinding)>,
}

impl RetainedFileReport {
    pub(super) fn add_profile_finding(&mut self, violation: ProfileViolation) -> io::Result<()> {
        let delayed = self
            .delayed
            .as_mut()
            .ok_or_else(|| missing("GTS file result has no delayed profile step"))?;
        let added = (21, profile_finding(&violation));
        let position = delayed
            .entries
            .partition_point(|entry| finding_key(*entry) <= finding_key(added));
        delayed.entries.try_reserve(1).map_err(allocation)?;
        delayed.entries.insert(position, added);
        Ok(())
    }

    pub(super) fn write<W: Write + ?Sized>(&self, sink: &mut W) -> io::Result<()> {
        let Some(delayed) = &self.delayed else {
            return sink.write_all(&self.bytes);
        };
        let (before, after) = self.bytes.split_at(delayed.at);
        sink.write_all(before)?;
        write_segment_findings(sink, &delayed.entries)?;
        sink.write_all(after)
    }
}

impl WholeFileRead<'_, '_> {
    /// Write the whole P7 read envelope with the inputs used by the reader.
    ///
    /// For a first-generation file, `legacy` encodes the unchanged native
    /// graph in the caller's first-generation result format. P7 encloses
    /// those bytes without interpreting them. For a second-generation or
    /// unopened file, the callback is not called.
    ///
    /// # Errors
    /// Returns an error from the legacy encoder, from collecting second-
    /// generation report evidence, or from the sink.
    pub fn write_read_result<W: Write + ?Sized>(
        &self,
        sink: &mut W,
        legacy: impl FnOnce(&crate::model::Graph) -> io::Result<Vec<u8>>,
    ) -> io::Result<()> {
        match self {
            Self::Unopened(file) => file.write_read_result(sink),
            Self::Opened(file) => match &file.graph {
                ReadGraph::First(graph) => {
                    let bytes = legacy(graph)?;
                    write_legacy_result(sink, |sink| file.header.write(sink), &bytes)
                }
                ReadGraph::Second(graph) => {
                    file.header.write(sink)?;
                    graph.write_file_read_result(sink)
                }
            },
        }
    }
}

impl RdfGraph<'_> {
    pub(super) fn retain_file_read_result(
        &self,
        reporting_segment: Option<u64>,
    ) -> io::Result<RetainedFileReport> {
        let mut bytes = Buffer::default();
        let mut delayed = None;
        let verdict = self.write_file_read_result_with(&mut bytes, |sink, segment, findings| {
            if reporting_segment == Some(segment) {
                delayed = Some(DelayedFindings {
                    at: sink.len(),
                    entries: findings,
                });
                Ok(())
            } else {
                write_segment_findings(sink, &findings)
            }
        })?;
        if reporting_segment.is_some() && delayed.is_none() {
            return Err(missing("GTS reporting segment was not retained"));
        }
        Ok(RetainedFileReport {
            bytes: bytes.into_inner(),
            delayed,
            verdict,
        })
    }

    /// Write the P7 second-generation file result from a labelled whole read.
    ///
    /// This writes the file result body, without the enclosing capabilities,
    /// capacities and verifier inputs. Use limits with labelling enabled, or
    /// obtain the graph from the whole-file outcome reader.
    ///
    /// # Errors
    /// Returns an error if the native report is missing required evidence,
    /// cannot retain the findings, or the sink cannot write the result.
    pub fn write_file_read_result<W: Write + ?Sized>(&self, sink: &mut W) -> io::Result<()> {
        self.write_file_read_result_checked(sink).map(|_| ())
    }

    pub(super) fn write_file_read_result_checked<W: Write + ?Sized>(
        &self,
        sink: &mut W,
    ) -> io::Result<FileReportVerdict> {
        self.write_file_read_result_with(sink, |sink, _, findings| {
            write_segment_findings(sink, &findings)
        })
    }

    fn write_file_read_result_with<W: Write + ?Sized>(
        &self,
        sink: &mut W,
        mut finish_segment: impl FnMut(&mut W, u64, Vec<(u8, WireFinding)>) -> io::Result<()>,
    ) -> io::Result<FileReportVerdict> {
        if self.opaque_items.len() != self.opaque_item_locations.len()
            || self
                .opaque_items
                .iter()
                .zip(&self.opaque_item_locations)
                .any(|(item, location)| item.offset != location.offset)
        {
            return Err(missing(
                "GTS opaque items no longer match their retained locations",
            ));
        }
        let report = self
            .read_labelling()
            .ok_or_else(|| missing("GTS file result needs whole-read labelling"))?;
        let file = report.file.as_ref();
        let framing = self.framing_findings().map_err(allocation)?;
        let labelling = file
            .as_ref()
            .err()
            .map(|refusal| labelling_finding(refusal))
            .transpose()?;
        let indexes = self.report_indexes()?;
        let segment_count = self.segments_with_extents().count();
        let mut verdict = FileReportVerdict {
            not_a_file: segment_count == 0,
            capacity_limited: false,
        };
        sink.write_all(&[0x87, 2])?;
        array(sink, segment_count)?;
        for segment in self.segments_with_extents() {
            let index = report
                .segments
                .binary_search_by_key(&segment.ordinal, |label| label.segment)
                .map_err(|_| missing("GTS segment has no labelling report"))?;
            let segment_keys = at_offset(&indexes.keys, segment.ordinal, |&(ordinal, _)| ordinal);
            verdict.not_a_file |= !matches!(segment.opener, Some(OpenerState::Readable { .. }));
            verdict.capacity_limited |= self.write_segment_result(
                &segment,
                &report.segments[index],
                &indexes.parity_by_offset,
                segment_keys,
                sink,
                &mut finish_segment,
            )?;
        }
        array(sink, framing.len() + usize::from(labelling.is_some()))?;
        for finding in framing {
            verdict.not_a_file |=
                matches!(finding, FileFinding::Damage(_) | FileFinding::ReadFailed(_));
            verdict.capacity_limited |= finding.wire_fields().exceeds_capacity();
            finding.write(sink)?;
        }
        if let Some(finding) = labelling {
            finding.write(sink)?;
        }
        write_option(
            sink,
            file.ok()
                .and_then(|label| label.as_ref())
                .and_then(|label| label.content_digest),
            |sink, digest| head::write_bytes(sink, &digest),
        )?;
        self.visibility.write_read_result(sink)?;
        sink.write_all(&[self.end.wire_code()])?;
        uint(sink, self.left_out)?;
        Ok(verdict)
    }

    fn report_indexes(&self) -> Result<ReportIndexes, ReportError> {
        let mut parity_by_offset = Vec::new();
        parity_by_offset.try_reserve_exact(self.parity_findings.len())?;
        parity_by_offset.extend(0..self.parity_findings.len());
        parity_by_offset.sort_unstable_by_key(|&index| (self.parity_findings[index].offset, index));
        let mut keys = Vec::new();
        keys.try_reserve_exact(self.key_findings.len())?;
        keys.extend_from_slice(&self.key_findings);
        keys.sort_unstable_by_key(|&(segment, finding)| (segment, finding.position));
        Ok(ReportIndexes {
            parity_by_offset,
            keys,
        })
    }

    fn frame_parity<'a>(
        &'a self,
        frame: FrameWireResult,
        indexes: &'a [usize],
    ) -> impl Iterator<Item = crate::v2::ParityFindingKind> + 'a {
        let entries = if frame.frame_type == Some(FrameType::Parity as u64) {
            at_offset(indexes, frame.offset, |&index| {
                self.parity_findings[index].offset
            })
        } else {
            &[]
        };
        entries
            .iter()
            .map(|&index| self.parity_findings[index].kind)
    }

    /// Whether the single intact segment declares only this checked profile,
    /// with no unchecked declaration, profile failure or omitted content.
    /// Require registry, publisher and commit separately.
    ///
    /// # Errors
    /// Returns an error if constructing the P7 integrity evidence fails.
    pub fn intact_profile(&self, profile: crate::v2::Profile) -> io::Result<bool> {
        let [declaration] = self.profile_declarations.as_slice() else {
            return Ok(false);
        };
        if declaration.profile != profile
            || !self.unchecked_profiles.is_empty()
            || !self.profile_violations.is_empty()
            || self.left_out != 0
            || !self
                .profile_capabilities
                .iter()
                .any(|entry| entry.profile == profile)
        {
            return Ok(false);
        }
        let Some([segment]) = self
            .read_labelling()
            .map(|report| report.segments.as_slice())
        else {
            return Ok(false);
        };
        self.conversion_integrity(segment).map_err(Into::into)
    }

    /// P9 checks the same P7 integrity and findings reported by the whole reader.
    pub(super) fn conversion_integrity(
        &self,
        label: &SegmentContentLabelling,
    ) -> Result<bool, ReportError> {
        let mut segments = self.segments_with_extents();
        let Some(segment) = segments.next() else {
            return Ok(false);
        };
        if segments.next().is_some()
            || self
                .framing_findings()?
                .into_iter()
                .any(|finding| finding.wire_fields().prevents_conversion())
        {
            return Ok(false);
        }
        let indexes = self.report_indexes()?;
        let frames = at_offset(&self.frame_wire, segment.ordinal, |frame| frame.segment);
        let findings =
            self.segment_report_findings(&segment, label, frames, &indexes.parity_by_offset)?;
        if self.segment_integrity(&segment, frames, &findings, &indexes.keys) != 1
            || findings
                .into_iter()
                .any(|(_, finding)| finding.prevents_conversion())
        {
            return Ok(false);
        }
        for &frame in frames {
            let (_, findings) = self.retained_frame_evidence(
                frame,
                self.frame_parity(frame, &indexes.parity_by_offset),
                frame_keys(frame, &indexes.keys),
            )?;
            if findings.into_iter().any(WireFinding::prevents_conversion) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn write_segment_result<W: Write + ?Sized>(
        &self,
        segment: &SegmentExtent,
        label: &SegmentContentLabelling,
        parity_by_offset: &[usize],
        keys: &[(u64, KeyFinding)],
        sink: &mut W,
        finish_segment: &mut impl FnMut(&mut W, u64, Vec<(u8, WireFinding)>) -> io::Result<()>,
    ) -> io::Result<bool> {
        let frames = at_offset(&self.frame_wire, segment.ordinal, |frame| frame.segment);
        let findings = self.segment_report_findings(segment, label, frames, parity_by_offset)?;
        let mut limited = findings
            .iter()
            .any(|&(_, finding)| finding.exceeds_capacity());
        array(sink, 18)?;
        uint(sink, segment.ordinal)?;
        uint(sink, segment.bytes.start as u64)?;
        uint(sink, segment.bytes.len() as u64)?;
        self.write_segment_opener(segment, sink)?;
        write_opener_fields(sink, segment.opener)?;
        uint(
            sink,
            self.segment_integrity(segment, frames, &findings, keys),
        )?;
        let authenticated = at_offset(&self.segment_authentication, segment.ordinal, |entry| {
            entry.segment
        })
        .first();
        let committed = at_offset(&self.segment_durability, segment.ordinal, |entry| {
            entry.segment
        })
        .first();
        uint(
            sink,
            authenticated.map_or(3, |entry| match entry.authenticity {
                Authenticity::Authenticated => 1,
                Authenticity::PartlyAuthenticated => 2,
                Authenticity::Unauthenticated => 3,
            }),
        )?;
        let anchored = frames
            .iter()
            .filter(|frame| frame.class.has_ordinary_ordinal())
            .take_while(|frame| !frame.detached && frame.link != LinkState::Broken)
            .count();
        uint(sink, anchored as u64)?;
        uint(sink, committed.map_or(0, |entry| entry.committed_frames))?;
        uint(
            sink,
            authenticated.map_or(0, |entry| entry.authenticated_frames),
        )?;
        let transparent = || {
            frames
                .iter()
                .filter(|frame| frame.class == FrameClass::Transparent)
        };
        array(sink, transparent().count())?;
        for frame in transparent() {
            uint(sink, frame.position as u64)?;
        }
        label.canonical.write_read_result(sink)?;
        write_option(
            sink,
            label.content_digest.as_ref().ok().copied().flatten(),
            |sink, digest| head::write_bytes(sink, &digest),
        )?;
        array(sink, frames.len())?;
        for &frame in frames {
            limited |= self.write_retained_frame_result(
                frame,
                self.frame_parity(frame, parity_by_offset),
                frame_keys(frame, keys),
                sink,
            )?;
        }
        finish_segment(sink, segment.ordinal, findings)?;
        Ok(limited)
    }

    fn write_segment_opener<W: Write + ?Sized>(
        &self,
        segment: &SegmentExtent,
        sink: &mut W,
    ) -> io::Result<()> {
        let Some(resync) = at_offset(&self.resync_openers, segment.ordinal, |opener| {
            opener.segment
        })
        .first() else {
            if let Some(displaced) = at_offset(&self.skipped_segments, segment.ordinal, |entry| {
                entry.ordinal
            })
            .first()
            .and_then(|entry| entry.unreadable_resync_displaced)
            {
                return write_resync_opener(
                    sink,
                    ResyncReach::Walked,
                    displaced,
                    ResyncPast::Absent,
                    0,
                );
            }
            return sink.write_all(&[0x81, 1]);
        };
        write_resync_opener(
            sink,
            resync.reach,
            resync.declared_offset != resync.offset as u64,
            resync.past,
            resync.marks_ignored,
        )
    }

    fn segment_integrity(
        &self,
        segment: &SegmentExtent,
        frames: &[FrameWireResult],
        findings: &[(u8, WireFinding)],
        keys: &[(u64, KeyFinding)],
    ) -> u64 {
        match segment.opener {
            Some(OpenerState::Readable { .. }) => {}
            Some(OpenerState::LinksUnavailable { .. }) => return 4,
            _ => return 3,
        }
        if keys.iter().any(|&(_, finding)| matches!(finding.reason, KeyFindingReason::Recipient { .. }))
            || findings.iter().any(|(_, finding)| finding.code == 7)
            || self.resynchronizations.iter().filter_map(|entry| entry.damage)
                .chain(self.parity_recoveries.iter().map(|entry| entry.damage))
                .any(|damage| matches!(damage, FramingDamage::Undelimitable { offset, .. } if segment.bytes.contains(&offset)))
        {
            return 3;
        }
        let mut unchecked = false;
        for frame in frames
            .iter()
            .filter(|frame| frame.class != FrameClass::Transparent)
        {
            if frame.link == LinkState::Broken
                || frame.malformed
                || frame.fold == FrameFold::Opaque(OpaqueReason::Malformed)
                || frame.payload == PayloadOutcome::Damaged
                || !at_offset(&self.damaged_unit_offsets, frame.offset, |at| *at).is_empty()
            {
                return 3;
            }
            for rebuild in at_offset(&self.rebuilds, frame.offset, |entry| entry.offset) {
                match rebuild.state {
                    RebuildState::BlobLength | RebuildState::BlobDigest => return 3,
                    RebuildState::Refused { .. } => unchecked = true,
                    RebuildState::Verified | RebuildState::MissingUnit => {}
                }
            }
            unchecked |= matches!(frame.payload, PayloadOutcome::Unchecked(_));
            for &(_, finding) in at_offset(
                &self.frame_content_observations,
                frame.offset,
                |&(at, _)| at,
            ) {
                match finding {
                    super::FrameRecordFinding::Malformed(_) => return 3,
                    super::FrameRecordFinding::FormedCapacity(_) => unchecked = true,
                    _ => {}
                }
            }
        }
        if unchecked { 2 } else { 1 }
    }

    fn segment_report_findings(
        &self,
        segment: &SegmentExtent,
        label: &SegmentContentLabelling,
        frames: &[FrameWireResult],
        parity_by_offset: &[usize],
    ) -> Result<Vec<(u8, WireFinding)>, ReportError> {
        let mut findings = Vec::new();
        let mut emit =
            |step, finding| push(&mut findings, (step, finding)).map_err(ReportError::Allocation);
        self.report_opener_findings(segment, &mut emit)?;
        self.report_item_findings(segment, &mut emit)?;
        if let Some(refused) = self
            .recovery_refusal
            .filter(|refused| refused.segment == segment.ordinal)
        {
            emit(
                7,
                WireFinding {
                    position: Some(refused.position as u64),
                    offset: Some(refused.offset as u64),
                    length: Some(refused.length as u64),
                    count: Some(refused.requested_total),
                    ..finding(20, Some(86))
                },
            )?;
        }
        let first = parity_by_offset
            .partition_point(|&index| self.parity_findings[index].offset < segment.bytes.start);
        let in_segment = parity_by_offset[first..]
            .partition_point(|&index| self.parity_findings[index].offset < segment.bytes.end);
        let tail = parity_by_offset[first..first + in_segment]
            .iter()
            .filter_map(|&index| {
                UnprotectedTail::from_parity_finding(&self.parity_findings[index])
                    .map(|tail| (index, tail))
            })
            // Keep the first native finding if several land in this extent.
            .min_by_key(|&(index, _)| index);
        if let Some((_, tail)) = tail {
            emit(10, tail.wire_fields())?;
        }
        if let Some(&(_, offset)) = at_offset(
            &self.sealed_canonical_headers,
            segment.ordinal,
            |&(ordinal, _)| ordinal,
        )
        .first()
        {
            let opener = at_offset(&self.readable_openers, segment.ordinal, |entry| entry.0)
                .first()
                .map(|(_, extent, _)| extent)
                .filter(|extent| extent.start == offset)
                .ok_or_else(|| missing("GTS sealed layout finding has no retained opener"))?;
            emit(
                11,
                malformed(
                    malformed_code(MalformedReason::ForbiddenCombination),
                    0,
                    offset,
                    opener.len(),
                ),
            )?;
        }
        if let Err(refusal) = &label.content_digest {
            emit(15, labelling_finding(refusal)?)?;
        }
        if let Some(unchecked) = at_offset(&self.unchecked_profiles, segment.ordinal, |entry| {
            entry.segment
        })
        .first()
        {
            emit(
                21,
                WireFinding {
                    subject: Some(WireSubject::Profile(unchecked.profile.get(), None)),
                    ..finding(48, None)
                },
            )?;
        }
        let names_frame = |position| {
            frames
                .binary_search_by_key(&position, |frame| frame.position as u64)
                .is_ok()
        };
        for violation in at_offset(&self.profile_violations, segment.ordinal, |entry| {
            entry.segment
        }) {
            if !violation.position.is_some_and(names_frame) {
                emit(21, profile_finding(violation))?;
            }
        }
        if let Some(difference) = label.canonical.first_difference
            && !names_frame(difference.position as u64)
        {
            emit(
                22,
                WireFinding {
                    position: Some(difference.position as u64),
                    ..finding(
                        27,
                        Some(64 + u64::from(canonical_check_code(difference.reason))),
                    )
                },
            )?;
        }
        order_segment_findings(&mut findings);
        Ok(findings)
    }

    fn report_opener_findings(
        &self,
        segment: &SegmentExtent,
        mut emit: impl FnMut(u8, WireFinding) -> Result<(), ReportError>,
    ) -> Result<(), ReportError> {
        let offset = segment.bytes.start;
        if let Some(skipped) = at_offset(&self.skipped_segments, segment.ordinal, |entry| {
            entry.ordinal
        })
        .first()
        {
            let reason = match skipped.opener.failure {
                ReadFailure::Wire(error) => Some(error.reason),
                ReadFailure::Classification(reason) => Some(reason),
                _ => None,
            };
            if let Some(reason) = reason {
                emit(
                    3,
                    malformed(malformed_code(reason), 0, offset, skipped.opener_length),
                )?;
            }
        }
        for _ in at_offset(&self.unsupported_registries, offset, |&(at, _)| at) {
            emit(3, finding(4, None))?;
        }
        for &(_, lineage) in at_offset(&self.lineage_findings, offset, |&(at, _)| at) {
            emit(
                3,
                match lineage {
                    LineageFinding::Begins => finding(42, None),
                    LineageFinding::HeadMismatch => finding(43, Some(55)),
                    LineageFinding::OrdinalMismatch => finding(43, Some(56)),
                },
            )?;
        }
        Ok(())
    }

    fn report_item_findings(
        &self,
        segment: &SegmentExtent,
        mut emit: impl FnMut(u8, WireFinding) -> Result<(), ReportError>,
    ) -> Result<(), ReportError> {
        let locations = &self.opaque_item_locations;
        let offset = locations.partition_point(|location| location.segment < segment.ordinal);
        let items = locations[offset..].iter().zip(&self.opaque_items[offset..]);
        for (location, item) in
            items.take_while(|(location, _)| location.segment == segment.ordinal)
        {
            let position = location.position as u64;
            let record = match item.failure {
                ReadFailure::Classification(reason) => malformed(
                    malformed_code(reason),
                    position,
                    location.offset,
                    location.length,
                ),
                ReadFailure::Item(ItemKind::Unknown(code)) => WireFinding {
                    subject: Some(WireSubject::Code(5, code)),
                    position: Some(position),
                    ..finding(5, Some(84))
                },
                _ => {
                    return Err(missing("GTS opaque item lacks a reportable classification").into());
                }
            };
            emit(4, record)?;
        }
        for entry in at_offset(&self.index_storage_findings, segment.ordinal, |entry| {
            entry.segment
        }) {
            let (step, record) = storage_record(
                entry.item,
                entry.problem,
                entry.position,
                entry.offset as u64,
                entry.length as u64,
            );
            emit(step, record)?;
        }
        Ok(())
    }
}

struct ReportIndexes {
    parity_by_offset: Vec<usize>,
    keys: Vec<(u64, KeyFinding)>,
}

fn frame_keys(
    frame: FrameWireResult,
    keys: &[(u64, KeyFinding)],
) -> impl Iterator<Item = KeyFindingReason> + '_ {
    at_offset(keys, frame.position as u64, |&(_, finding)| {
        finding.position
    })
    .iter()
    .map(|&(_, finding)| finding.reason)
}

fn write_segment_findings<W: Write + ?Sized>(
    sink: &mut W,
    findings: &[(u8, WireFinding)],
) -> io::Result<()> {
    array(sink, findings.len())?;
    for &(_, finding) in findings {
        finding.write(sink)?;
    }
    Ok(())
}

fn order_segment_findings(findings: &mut [(u8, WireFinding)]) {
    findings.sort_unstable_by_key(|&entry| finding_key(entry));
}

fn finding_key((step, finding): (u8, WireFinding)) -> (u8, Option<u64>, WireFinding) {
    (step, finding.position, finding)
}

#[cfg(test)]
pub(in crate::v2) fn encode_violation(violation: &ProfileViolation) -> Vec<u8> {
    let mut bytes = Vec::new();
    profile_finding(violation).write(&mut bytes).unwrap();
    bytes
}

const fn profile_finding(violation: &ProfileViolation) -> WireFinding {
    WireFinding {
        subject: Some(WireSubject::Profile(
            violation.check.profile() as u64,
            Some(violation.check.number()),
        )),
        position: violation.position,
        offset: violation.offset,
        length: violation.length,
        count: violation.count,
        ..finding(46, None)
    }
}

fn storage_record(
    item: IndexStorageItem,
    problem: IndexStorageProblem,
    position: u64,
    offset: u64,
    length: u64,
) -> (u8, WireFinding) {
    match problem {
        IndexStorageProblem::Malformed(error) => (
            4,
            malformed_extent(malformed_code(error.reason), position, offset, length),
        ),
        IndexStorageProblem::Misplaced => (
            4,
            malformed_extent(
                malformed_code(MalformedReason::UnorderedOrRepeated),
                position,
                offset,
                length,
            ),
        ),
        IndexStorageProblem::ClaimMismatch => {
            let (step, reason) = match item {
                IndexStorageItem::Offsets => (4, 19),
                IndexStorageItem::Locator => (4, 23),
                IndexStorageItem::SnapshotLocator => (13, 99),
            };
            (
                step,
                WireFinding {
                    position: Some(position),
                    ..finding(18, Some(reason))
                },
            )
        }
    }
}

pub(in crate::v2) fn write_resync_opener<W: Write + ?Sized>(
    sink: &mut W,
    reach: ResyncReach,
    displaced: bool,
    past: ResyncPast,
    marks_ignored: u64,
) -> io::Result<()> {
    let reach = match reach {
        ResyncReach::Walked => 1,
        ResyncReach::Scanned => 2,
    };
    let past = match past {
        ResyncPast::Absent => 1,
        ResyncPast::Matches => 2,
        ResyncPast::Differs => 3,
        ResyncPast::NotChecked => 4,
    };
    sink.write_all(&[0x85, 2, reach, 0xf4 + u8::from(displaced), past])?;
    uint(sink, marks_ignored)
}

pub(in crate::v2) fn write_opener_fields<W: Write + ?Sized>(
    sink: &mut W,
    opener: Option<OpenerState>,
) -> io::Result<()> {
    let (identifier, registry, algorithm, profile) = match opener {
        Some(OpenerState::Readable {
            identifier,
            registry,
            hash_algorithm,
            profile,
            ..
        }) => (
            Some(identifier),
            Some(registry),
            Some(hash_algorithm),
            profile,
        ),
        Some(OpenerState::LinksUnavailable {
            registry,
            hash_algorithm,
            profile,
            ..
        }) => (None, Some(registry), Some(hash_algorithm), profile),
        _ => (None, None, None, None),
    };
    write_option(sink, identifier, |sink, digest| {
        head::write_bytes(sink, &digest)
    })?;
    for value in [registry, algorithm, profile] {
        write_option(sink, value.map(core::num::NonZeroU64::get), uint)?;
    }
    Ok(())
}

const fn finding(code: u64, reason: Option<u64>) -> WireFinding {
    WireFinding {
        code,
        reason,
        subject: None,
        position: None,
        offset: None,
        length: None,
        count: None,
    }
}

const fn malformed(reason: u64, position: u64, offset: usize, length: usize) -> WireFinding {
    malformed_extent(reason, position, offset as u64, length as u64)
}

const fn malformed_extent(reason: u64, position: u64, offset: u64, length: u64) -> WireFinding {
    WireFinding {
        position: Some(position),
        offset: Some(offset),
        length: Some(length),
        ..finding(7, Some(reason))
    }
}

fn labelling_finding(refusal: &ContentLabellingRefusal) -> io::Result<WireFinding> {
    let reason = match refusal {
        ContentLabellingRefusal::Lowering(LoweringRefusal::Size { .. }) => 85,
        ContentLabellingRefusal::Lowering(
            LoweringRefusal::InputWeight { .. } | LoweringRefusal::Weight { .. },
        ) => 91,
        ContentLabellingRefusal::Lowering(LoweringRefusal::TermNode { .. }) => 92,
        ContentLabellingRefusal::Engine(Refusal::Width { .. }) => 32,
        ContentLabellingRefusal::Engine(Refusal::Limit { .. }) => 33,
        _ => return Err(missing("GTS fold has an unregistered labelling refusal")),
    };
    Ok(finding(26, Some(reason)))
}

pub(super) fn allocation(error: std::collections::TryReserveError) -> io::Error {
    io::Error::new(io::ErrorKind::OutOfMemory, error)
}

fn missing(description: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, description)
}

fn array<W: Write + ?Sized>(sink: &mut W, length: usize) -> io::Result<()> {
    head::write_head(sink, 4, length as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::{
        DistributionCheck, ProfileCheck, ReadLimits, SignatureInputs, read_with_file_outcome,
    };

    #[test]
    fn retained_file_report_inserts_late_finding_without_reencoding_the_fold() {
        let bytes =
            include_bytes!("../../../tests/fixtures/v2/P7/read__content-order.file-order-a.bin");
        let keys = SignatureInputs::default();
        let WholeFileRead::Opened(file) =
            read_with_file_outcome(bytes, ReadLimits::default(), &keys, None).unwrap()
        else {
            panic!("fixture must open");
        };
        let ReadGraph::Second(mut graph) = file.graph else {
            panic!("fixture must be generation 2");
        };
        let segment = graph.segments_with_extents().next().unwrap().ordinal;
        let mut retained = graph.retain_file_read_result(Some(segment)).unwrap();
        let violation = ProfileViolation {
            segment,
            check: ProfileCheck::Distribution(DistributionCheck::DecodedSize),
            position: None,
            offset: None,
            length: None,
            count: Some(1),
        };
        retained.add_profile_finding(violation).unwrap();
        graph.profile_violations.push(violation);
        let mut expected = Vec::new();
        graph.write_file_read_result(&mut expected).unwrap();
        drop(graph);
        let mut actual = Vec::new();
        retained.write(&mut actual).unwrap();
        assert_eq!(actual, expected);
    }
}
