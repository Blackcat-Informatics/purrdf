// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Write};

use crate::v2::forward::{
    ContentFinding, FrameFoldResult, ItemFinding, OpenerState, SealNotice, SegmentOpener,
    SegmentProgress, SegmentRecoveryRefusal, StorageFinding, Tail, UncommittedFrameTail,
};
use crate::v2::read::file_findings::FileReportFinding;
use crate::v2::read::report_frame::SealingReport;
use crate::v2::sealing::FORBIDDEN_INDEX;
use crate::v2::{CanonicalForm, FileEnd, FrameType, ProfileViolation, Visibility};

use super::{
    Authenticity, FrameClass, LineageFinding, LinkState, PayloadOutcome, WireFinding, WireSubject,
    allocation, array, finding, malformed_code, malformed_extent, missing, push, storage_record,
    uint,
};

/// The caller's settled and projected observations for one forward segment.
///
/// Use the records at one input point. A temporary record replaces the live
/// record of the same position for as long as it is present.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct ForwardSegmentReport<'a> {
    /// The opener at this point.
    pub opener: SegmentOpener,
    /// The exclusive byte end of the segment, excluding any unread remainder.
    pub end: u64,
    /// The next opener, when a segment follows this one.
    pub next_opener: Option<SegmentOpener>,
    /// Progress is required for a readable opener.
    pub progress: Option<SegmentProgress>,
    /// The retained frames, in increasing item position.
    pub frames: &'a [FrameFoldResult],
    /// Complete malformed or unknown items of this segment.
    pub items: &'a [ItemFinding],
    /// Closing-hint findings for this segment.
    pub storage: &'a [StorageFinding],
    /// A resync-candidate charge refusal that belongs to this segment.
    pub recovery_refusal: Option<SegmentRecoveryRefusal>,
    /// Stream profile findings for this segment, including those at frames.
    pub profiles: &'a [ProfileViolation],
    /// Settled sealing notices and temporary replacements active at this point.
    pub sealing: &'a [SealNotice],
    /// The uncommitted frame tail, if any.
    pub uncommitted: Option<UncommittedFrameTail>,
}

impl ForwardSegmentReport<'_> {
    /// Start with the opener, extent and coverage at the input point.
    ///
    /// Supply the retained frames and findings for the same point before writing.
    #[must_use]
    pub const fn new(opener: SegmentOpener, end: u64, progress: Option<SegmentProgress>) -> Self {
        Self {
            opener,
            end,
            next_opener: None,
            progress,
            frames: &[],
            items: &[],
            storage: &[],
            recovery_refusal: None,
            profiles: &[],
            sealing: &[],
            uncommitted: None,
        }
    }

    /// Encode the deterministic forward segment result.
    ///
    /// # Errors
    /// Returns an error for inconsistent observations, a reservation failure,
    /// or a sink failure.
    pub fn write<W: Write + ?Sized>(&self, sink: &mut W) -> io::Result<()> {
        let opener = self.opener;
        let length = self
            .end
            .checked_sub(opener.offset)
            .ok_or_else(|| missing("GTS segment ends before its opener"))?;
        if self.next_opener.is_some_and(|next| {
            opener.segment.checked_add(1) != Some(next.segment)
                || next.preceding_segment_end() != Some(self.end)
        }) {
            return Err(missing("GTS segment extent disagrees with the next opener"));
        }
        if length < opener.length
            && !self.next_opener.is_some_and(|next| {
                next.resync
                    .is_some_and(|resync| resync.reach == crate::v2::ResyncReach::Scanned)
            })
        {
            return Err(missing(
                "GTS segment extent does not contain its complete opener",
            ));
        }
        if matches!(opener.state, OpenerState::Readable { .. }) != self.progress.is_some()
            || self
                .progress
                .is_some_and(|progress| progress.authentication.segment != opener.segment)
            || (self.progress.is_none() && !self.frames.is_empty())
            || self
                .frames
                .iter()
                .any(|frame| frame.segment != opener.segment)
            || self
                .frames
                .windows(2)
                .any(|pair| pair[0].position >= pair[1].position)
            || self
                .recovery_refusal
                .is_some_and(|refusal| refusal.segment != opener.segment)
            || self.items.iter().any(|item| item.segment != opener.segment)
            || self
                .profiles
                .iter()
                .any(|profile| profile.segment != opener.segment)
        {
            return Err(missing(
                "GTS segment observations do not agree on the opener or frame order",
            ));
        }
        self.validate_coverage()?;
        let sealing = SealingReport::new(opener.segment, self.sealing).map_err(allocation)?;
        let findings = self.findings(&sealing)?;
        array(sink, 18)?;
        uint(sink, opener.segment)?;
        uint(sink, opener.offset)?;
        uint(sink, length)?;
        opener.write_read_result_fields(sink)?;
        uint(sink, self.integrity(&findings, &sealing))?;
        uint(
            sink,
            self.progress
                .map_or(3, |progress| match progress.authentication.authenticity {
                    Authenticity::Authenticated => 1,
                    Authenticity::PartlyAuthenticated => 2,
                    Authenticity::Unauthenticated => 3,
                }),
        )?;
        uint(
            sink,
            self.progress.map_or(0, |progress| progress.anchored_frames),
        )?;
        uint(
            sink,
            self.progress
                .map_or(0, |progress| progress.committed_frames),
        )?;
        uint(
            sink,
            self.progress
                .map_or(0, |progress| progress.authentication.authenticated_frames),
        )?;
        let transparent = || {
            self.frames
                .iter()
                .filter(|frame| frame.class == FrameClass::Transparent)
        };
        array(sink, transparent().count())?;
        for frame in transparent() {
            uint(sink, frame.position)?;
        }
        let claimed = matches!(opener.state, OpenerState::Readable { canonical: Some(form), .. }
            if form.get() == u64::from(CanonicalForm::V1 as u8));
        let unchecked = if claimed { 6 } else { 5 };
        sink.write_all(&[
            0x85,
            0xf4 + u8::from(claimed),
            0x82,
            2,
            unchecked,
            0x82,
            2,
            unchecked,
            0x82,
            2,
            unchecked,
            0x81,
            1,
            0x81,
            1,
        ])?;
        array(sink, self.frames.len())?;
        for frame in self.frames {
            frame.write_forward_frame(self.uncommitted, self.profiles, &sealing, sink)?;
        }
        array(sink, findings.len())?;
        for (_, finding) in findings {
            finding.write(sink)?;
        }
        Ok(())
    }

    fn validate_coverage(&self) -> io::Result<()> {
        let Some(progress) = self.progress else {
            return Ok(());
        };
        if self.frames.len() as u64 != progress.frame_records {
            return Err(missing("GTS segment coverage has incomplete frame records"));
        }
        let mut ordinary = 0;
        let mut committed = 0;
        for frame in self.frames {
            ordinary += u64::from(frame.class.has_ordinary_ordinal());
            if let Some(commit) = frame.checks.commit.filter(|commit| commit.valid) {
                if frame.frame_type != Some(FrameType::Commit as u64)
                    || !frame.class.has_ordinary_ordinal()
                    || commit.actual_count.checked_add(1) != Some(ordinary)
                {
                    return Err(missing("GTS commit coverage has incomplete frame records"));
                }
                committed = ordinary;
            }
        }
        if progress.anchored_frames > ordinary || progress.committed_frames != committed {
            return Err(missing("GTS segment coverage has incomplete frame records"));
        }
        Ok(())
    }

    fn integrity(&self, findings: &[(u8, WireFinding)], sealing: &SealingReport) -> u64 {
        match self.opener.state {
            OpenerState::LinksUnavailable { .. } => return 4,
            OpenerState::Unreadable(_) => return 3,
            OpenerState::Readable { .. } => {}
        }
        if sealing.malformed_recipient()
            || findings.iter().any(|(_, finding)| finding.code == 7)
            || self.next_opener.is_some_and(|opener| {
                matches!(opener.preceding_damage, Some(Tail::Undelimitable { .. }))
            })
        {
            return 3;
        }
        let mut unchecked = false;
        for frame in self
            .frames
            .iter()
            .filter(|f| f.class != FrameClass::Transparent)
        {
            let payload = frame.checks.payload.outcome();
            if frame.checks.link == LinkState::Broken
                || payload == PayloadOutcome::Damaged
                || frame.findings.wire.is_some()
                || sealing.forbids_index(frame)
                || matches!(frame.findings.content, Some(ContentFinding::Malformed(_)))
                || frame.findings.unit_mismatches != 0
            {
                return 3;
            }
            unchecked |= matches!(payload, PayloadOutcome::Unchecked(_))
                || !frame.skipped_rebuilds().is_empty()
                || matches!(
                    frame.findings.content,
                    Some(ContentFinding::FormedCapacity(_))
                );
        }
        if unchecked { 2 } else { 1 }
    }

    fn findings(&self, sealing: &SealingReport) -> io::Result<Vec<(u8, WireFinding)>> {
        let opener = self.opener;
        let mut findings = Vec::new();
        let mut emit = |step, finding| push(&mut findings, (step, finding)).map_err(allocation);
        if let OpenerState::Unreadable(error) = opener.state {
            emit(
                3,
                malformed_extent(
                    malformed_code(error.reason),
                    0,
                    opener.offset,
                    opener.length,
                ),
            )?;
        }
        if opener.unsupported_registry().is_some() {
            emit(3, finding(4, None))?;
        }
        for lineage in opener.lineage_findings() {
            emit(
                3,
                match lineage {
                    LineageFinding::Begins => finding(42, None),
                    LineageFinding::HeadMismatch => finding(43, Some(55)),
                    LineageFinding::OrdinalMismatch => finding(43, Some(56)),
                },
            )?;
        }
        for item in self.items {
            let record = match item.classification {
                Err(reason) => malformed_extent(
                    malformed_code(reason),
                    item.position,
                    item.offset,
                    item.length,
                ),
                Ok(code) => WireFinding {
                    subject: Some(WireSubject::Code(5, code)),
                    position: Some(item.position),
                    ..finding(5, Some(84))
                },
            };
            emit(4, record)?;
        }
        for hint in self.storage {
            let (step, record) = storage_record(
                hint.item,
                hint.problem,
                hint.position,
                hint.offset,
                hint.length,
            );
            emit(step, record)?;
        }
        if let Some(refusal) = self.recovery_refusal {
            emit(
                7,
                WireFinding {
                    position: Some(refusal.position),
                    offset: Some(refusal.offset),
                    length: Some(crate::v2::RESYNC_MAX_BYTES as u64),
                    count: Some(refusal.count),
                    ..finding(20, Some(86))
                },
            )?;
        }
        if let Some(tail) = self.progress.and_then(|progress| progress.unprotected_tail) {
            emit(
                10,
                WireFinding {
                    offset: Some(tail.offset),
                    length: Some(tail.length),
                    ..finding(36, None)
                },
            )?;
        }
        if let Some((offset, length)) = sealing.canonical_header {
            emit(
                11,
                malformed_extent(malformed_code(FORBIDDEN_INDEX.reason), 0, offset, length),
            )?;
        }
        if let Some(profile) = opener.unchecked_profile() {
            emit(
                21,
                WireFinding {
                    subject: Some(WireSubject::Profile(profile.get(), None)),
                    ..finding(48, None)
                },
            )?;
        }
        for profile in self.profiles {
            if profile.position.is_some_and(|pos| {
                self.frames
                    .binary_search_by_key(&pos, |frame| frame.position)
                    .is_ok()
            }) {
                continue;
            }
            emit(
                21,
                WireFinding {
                    subject: Some(WireSubject::Profile(
                        profile.check.profile() as u64,
                        Some(profile.check.number()),
                    )),
                    position: profile.position,
                    offset: profile.offset,
                    length: profile.length,
                    count: profile.count,
                    ..finding(46, None)
                },
            )?;
        }
        findings.sort_unstable_by_key(|&(step, finding)| (step, finding.position, finding));
        Ok(findings)
    }
}

pub(in crate::v2) fn write_forward_file_body<W: Write + ?Sized>(
    sink: &mut W,
    header: impl FnOnce(&mut W) -> io::Result<()>,
    segments: &[ForwardSegmentReport<'_>],
    (segment_count, segment_end): (u64, Option<u64>),
    tail_findings: [Option<Tail>; 2],
    (visibility, file_end, left_out): (Visibility, FileEnd, u64),
) -> io::Result<()> {
    if segments.is_empty()
        || segments.len() as u64 != segment_count
        || segments.last().map(|segment| segment.end) != segment_end
        || segments.iter().enumerate().any(|(index, segment)| {
            segment.opener.segment != index as u64
                || segment.next_opener.is_some_and(|next| {
                    segments.get(index + 1).map(|entry| entry.opener) != Some(next)
                })
        })
        || segments
            .windows(2)
            .any(|pair| pair[1].opener.preceding_segment_end() != Some(pair[0].end))
    {
        return Err(missing(
            "GTS populated file segments do not match the result point",
        ));
    }
    let mut findings = Vec::new();
    // The opener already records damage that led to its acceptance. In
    // particular an end-only recovery may also announce the same damage as
    // a point change. Take it from the opener only, including for ordinal zero.
    let damage = segments
        .iter()
        .filter_map(|segment| segment.opener.preceding_damage);
    for tail in damage.chain(tail_findings.into_iter().flatten()) {
        push(&mut findings, FileReportFinding::from(tail).wire_fields()).map_err(allocation)?;
    }
    findings.sort_unstable();

    header(sink)?;
    sink.write_all(&[0x87, 2])?;
    array(sink, segments.len())?;
    for (index, segment) in segments.iter().enumerate() {
        ForwardSegmentReport {
            next_opener: segments.get(index + 1).map(|entry| entry.opener),
            ..*segment
        }
        .write(sink)?;
    }
    array(sink, findings.len())?;
    for finding in findings {
        finding.write(sink)?;
    }
    // Forward access forms no own fold and has no content digest.
    sink.write_all(&[0x81, 1])?;
    visibility.write_read_result(sink)?;
    sink.write_all(&[file_end.wire_code()])?;
    uint(sink, left_out)
}

#[cfg(test)]
mod tests {
    use purrdf_hash::hex;

    use super::*;
    use crate::v2::forward::{
        Event, ItemFindingChange, PointChange, ResultCursor, SegmentProgressChange, Stream,
    };
    use crate::v2::read::report_header::{ReaderClaim, ReportHeader};
    use crate::v2::{
        MalformedReason, ReadCapacity, ReadLabellingLimits, SegmentWriter, SignatureInputs,
    };

    #[test]
    fn folded_held_and_dropped_rows_match_the_frozen_segment_result() {
        let bytes = include_bytes!("../../../../tests/fixtures/v2/P7/stream-row-values.bin");
        let mut opener = None;
        let mut frames = Vec::new();
        let mut stream = Stream::new(ReadCapacity::default());
        stream
            .feed(bytes, |event| match event {
                Event::Opener(item) => opener = Some(item),
                Event::Fold(item) => frames.push(item),
                _ => {}
            })
            .unwrap();
        let mut cursor = ResultCursor::default();
        let changes = stream
            .result_delta(true, &mut cursor, |frame| {
                panic!("the fixture's frame must already be settled: {frame:?}")
            })
            .unwrap();
        let [SegmentProgressChange::Set(progress)] = changes.segments().collect::<Vec<_>>()[..]
        else {
            panic!("expected progress for one segment");
        };
        let mut report =
            ForwardSegmentReport::new(opener.unwrap(), bytes.len() as u64, Some(progress));
        report.frames = &frames;
        report.uncommitted = changes.iter().find_map(|change| match change {
            PointChange::UncommittedTail { segment: 0, tail } => tail,
            _ => None,
        });
        let mut encoded = Vec::new();
        report.write(&mut encoded).unwrap();
        // The enclosed segment from the frozen forward result, independent
        // of the outer envelope's advertised registry and capabilities.
        let expected = hex::decode(concat!(
            "920000190109810182025820e9dc54662899695160ab279ede7b16ce9807b2d696e0976459432889",
            "16e3fedc820201820201810101030200008085f482020582020582020581018101828b010b189b82",
            "0201018101810180810180828711810181018202018101810182020287138202181a810182020181",
            "01810181018b0218a618638202020181018101808101808287168101810182020281018101810187",
            "18198101810182020281018101810180",
        ))
        .unwrap();
        assert_eq!(encoded, expected);

        let labelling = ReadLabellingLimits::default();
        let mut envelope = Vec::new();
        ReportHeader {
            marks: None,
            readers: ReaderClaim::FirstAndSecond,
            read: ReadCapacity::default(),
            labelling,
            work: crate::v2::ReadWork::default(),
            signatures: &SignatureInputs::default(),
        }
        .write_forward(&mut envelope)
        .unwrap();
        let mut expected_file = envelope;
        expected_file.extend_from_slice(&[0x87, 2, 0x81]);
        expected_file.extend_from_slice(&expected);
        let file_summary_at = expected_file.len();
        expected_file.extend_from_slice(&[0x80, 0x81, 1, 0x82, 1, 0, 4, 0]);
        let mut encoded_file = Vec::new();
        stream
            .write_segmented_read_result(&cursor, &[report], labelling, &mut encoded_file)
            .unwrap();
        assert_eq!(encoded_file, expected_file);

        // The bad bytes are known before the source fails. Neither record
        // extends the segment, and the failing range is not a torn item.
        stream.feed(&[0xff, 0], |_| {}).unwrap();
        stream.read_failed(5);
        stream.result_delta(false, &mut cursor, |_| {}).unwrap();
        expected_file.truncate(file_summary_at);
        expected_file.extend_from_slice(
            &hex::decode(concat!(
                "82870881018101810182021901098202028101",
                "870a810181018101820219010b8202058101",
                "81018201000700",
            ))
            .unwrap(),
        );
        encoded_file.clear();
        stream
            .write_segmented_read_result(&cursor, &[report], labelling, &mut encoded_file)
            .unwrap();
        assert_eq!(encoded_file, expected_file);
    }

    #[test]
    fn segment_coverage_requires_the_commit_and_its_ordinary_prefix_records() {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(b"covered frame", None).unwrap();
        writer.add_commit().unwrap();
        let bytes = writer.into_inner();
        let mut opener = None;
        let mut frames = Vec::new();
        let mut stream = Stream::new(ReadCapacity::default());
        stream
            .feed(&bytes, |event| match event {
                Event::Opener(item) => opener = Some(item),
                Event::Fold(frame) => frames.push(frame),
                _ => {}
            })
            .unwrap();
        let changes = stream
            .result_delta(true, &mut ResultCursor::default(), |change| {
                if let crate::v2::forward::FrameFoldChange::Set(frame) = change {
                    let frame = frame.try_clone().unwrap();
                    match frames.binary_search_by_key(&frame.position, |entry| entry.position) {
                        Ok(index) => frames[index] = frame,
                        Err(index) => frames.insert(index, frame),
                    }
                }
            })
            .unwrap();
        let [SegmentProgressChange::Set(progress)] = changes.segments().collect::<Vec<_>>()[..]
        else {
            panic!("expected progress for one segment");
        };
        assert_eq!(progress.committed_frames, 2);
        assert_eq!(frames.len(), 2);
        let mut report =
            ForwardSegmentReport::new(opener.unwrap(), bytes.len() as u64, Some(progress));
        let mut output = Vec::new();
        for incomplete in [&frames[..0], &frames[..1], &frames[1..]] {
            report.frames = incomplete;
            let error = report
                .write(&mut output)
                .expect_err("committed coverage requires the commit and prefix");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(output, [0_u8; 0]);
        }
        report.frames = &frames;
        report
            .write(&mut output)
            .expect("complete commit coverage is valid");
        assert_ne!(output, [0_u8; 0]);
    }

    #[test]
    fn segment_coverage_requires_transparent_frame_records() {
        use crate::v2::{RdfFold, write_indexed_rdf_segment};
        use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};

        let bytes = write_indexed_rdf_segment(
            &RdfFold::default(),
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            Vec::new(),
        )
        .expect("an empty RDF fold can close with parity");
        let mut stream = Stream::new(ReadCapacity::default());
        let mut opener = None;
        let mut frames = Vec::new();
        stream
            .feed(&bytes, |event| match event {
                Event::Opener(item) => opener = Some(item),
                Event::Fold(frame) => frames.push(frame),
                _ => {}
            })
            .unwrap();
        let changes = stream
            .result_delta(true, &mut ResultCursor::default(), |_| {
                panic!("all authored frames have settled")
            })
            .unwrap();
        let [SegmentProgressChange::Set(progress)] = changes.segments().collect::<Vec<_>>()[..]
        else {
            panic!("expected progress for one segment");
        };
        let mut report =
            ForwardSegmentReport::new(opener.unwrap(), bytes.len() as u64, Some(progress));
        report.frames = &frames;
        report
            .write(&mut Vec::new())
            .expect("complete report is valid");

        let len = frames.len();
        assert_eq!(frames[len - 1].class, FrameClass::Transparent);
        report.frames = &frames[..len - 1];
        let mut output = Vec::new();
        let failure = report
            .write(&mut output)
            .expect_err("a transparent frame is still required evidence");
        assert_eq!(failure.kind(), io::ErrorKind::InvalidData);
        assert_eq!(output, [] as [u8; 0]);
    }

    #[test]
    fn saved_point_rejects_a_later_healed_frame_at_the_same_extent() {
        use crate::v2::forward::FrameFoldChange;
        use crate::v2::{FrameField, Item};

        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(b"first frame", None).unwrap();
        writer.add_blob(b"healing witness", None).unwrap();
        let mut bytes = writer.into_inner();
        let first = Item::first(&bytes).unwrap().unwrap().bytes().len();
        let item = Item::first(&bytes[first..]).unwrap().unwrap();
        let end = first + item.bytes().len();
        let frame = item.frame().unwrap().unwrap();
        let identifier = first + frame.start(FrameField::Identifier) + 2;
        bytes[identifier] ^= 1;

        let mut stream = Stream::new(ReadCapacity::default());
        let mut opener = None;
        stream
            .feed(&bytes[..end], |event| {
                if let Event::Opener(item) = event {
                    opener = Some(item);
                }
            })
            .unwrap();
        let mut cursor = ResultCursor::default();
        let mut broken = None;
        let point = stream
            .result_delta(false, &mut cursor, |change| {
                if let FrameFoldChange::Set(frame) = change {
                    broken = Some(frame.try_clone().unwrap());
                }
            })
            .unwrap();
        let [SegmentProgressChange::Set(progress)] = point.segments().collect::<Vec<_>>()[..]
        else {
            panic!("expected saved progress for one segment");
        };
        let broken = broken.expect("broken frame is temporary evidence");
        assert_eq!(broken.checks.link, LinkState::Broken);
        let mut report = ForwardSegmentReport::new(opener.unwrap(), end as u64, Some(progress));
        report.uncommitted = point.iter().find_map(|change| match change {
            PointChange::UncommittedTail { segment: 0, tail } => tail,
            _ => None,
        });
        report.frames = core::slice::from_ref(&broken);
        let labelling = ReadLabellingLimits::default();
        let mut before = Vec::new();
        stream
            .write_segmented_read_result(&cursor, &[report], labelling, &mut before)
            .expect("the original captured report is valid");

        let mut healed = None;
        stream
            .feed(&bytes[end..], |event| {
                if let Event::Fold(frame) = event
                    && frame.position == broken.position
                {
                    healed = Some(frame);
                }
            })
            .unwrap();
        let healed = healed.expect("the witness settles the healed frame");
        assert_eq!(healed.checks.link, LinkState::Healed);
        assert_eq!(
            (healed.offset, healed.length),
            (broken.offset, broken.length)
        );

        let mut after = Vec::new();
        stream
            .write_segmented_read_result(&cursor, &[report], labelling, &mut after)
            .expect("a saved point is independent of later input");
        assert_eq!(after, before);

        report.frames = core::slice::from_ref(&healed);
        after.clear();
        let failure = stream
            .write_segmented_read_result(&cursor, &[report], labelling, &mut after)
            .expect_err("a later frame cannot replace saved temporary evidence");
        assert_eq!(failure.kind(), io::ErrorKind::InvalidData);
        assert_eq!(after, [] as [u8; 0]);
    }

    #[test]
    fn temporary_opaque_items_keep_their_byte_extents() {
        let mut bytes = SegmentWriter::new(Vec::new()).unwrap().into_inner();
        let start = bytes.len() as u64;
        bytes.extend([0xf6, 0xf6]);
        let mut stream = Stream::new(ReadCapacity::default());
        stream
            .feed(&bytes, |event| {
                assert!(!matches!(event, Event::ItemFinding(_)));
            })
            .unwrap();
        let changes = stream
            .result_delta(true, &mut ResultCursor::default(), |_| {})
            .unwrap();
        let [
            ItemFindingChange::Set(first),
            ItemFindingChange::Set(second),
        ] = changes.items().collect::<Vec<_>>()[..]
        else {
            panic!("both complete malformed items belong to the observed prefix");
        };
        assert_eq!(
            [
                (first.position, first.offset, first.length),
                (second.position, second.offset, second.length)
            ],
            [(1, start, 1), (2, start + 1, 1)]
        );
        assert_eq!(first.classification, Err(MalformedReason::WrongType));
        assert_eq!(second.classification, first.classification);
    }
}
