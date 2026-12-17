// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The writer and the R11 admission of the registry three `summary`,
//! `string_index` and `source_index` frames (P5 §4.5 through §4.7). The comparison of a claim with the rows it covers is
//! not part of these cases.
//!
//! General semantics, refusal and byte identity of the frozen vector run
//! natively. Each refusal is paired with the neighbouring valid case.

use core::num::NonZeroU64;

use purrdf_gts::v2::forward::{ContentFinding, Event, FrameFold, OpaqueReason, Stream};
use purrdf_gts::v2::{
    FrameField, FrameRecordFinding, Header, Item, MalformedReason, Membership, MembershipFilter,
    PostingGroup, ReadCapacity, ReadGraph, SegmentSummary, SegmentWriteError, SegmentWriter,
    SourceIndex, SourceIndexFamily, StringIndex, SummaryBound, SummaryClaim, SummaryLaw, TermKey,
    TermKeyForm, UnitFilter, ValueRange, read,
};
use purrdf_lex::cbor::{self, Value, head};
use purrdf_xsd::datatype::XSD_NON_NEGATIVE_INTEGER;

const FROZEN: &[u8] = include_bytes!("fixtures/v2/P5/segment-summary.true.bin");
const SUMMARY: u64 = 22;
/// The decoded bytes a summary payload can have.
const PAYLOAD_LIMIT: usize = 65536;
/// The CBOR bytes around the filter of a membership entry alone, for a filter
/// of 65536 bytes or more.
const MEMBERSHIP_OVERHEAD: usize = 23;

/// A registry three segment of `frames` commits, so that the next frame has
/// ordinary position `frames`.
fn writer(frames: usize) -> SegmentWriter<Vec<u8>> {
    let mut writer = SegmentWriter::new_structural_indexed(Vec::new()).unwrap();
    for _ in 0..frames {
        writer.add_commit().unwrap();
    }
    writer
}

fn range(min: SummaryBound, max: SummaryBound) -> ValueRange {
    ValueRange {
        law: SummaryLaw::Candidate,
        predicate: 1,
        min,
        max,
    }
}

fn covering(first_frame: u64, frame_count: u64) -> SegmentSummary {
    SegmentSummary {
        first_frame,
        frame_count,
        value_range: Some(range(SummaryBound::Unsigned(1), SummaryBound::Unsigned(2))),
        membership: None,
    }
}

fn with_range(range: ValueRange) -> SegmentSummary {
    SegmentSummary {
        value_range: Some(range),
        ..covering(0, 1)
    }
}

fn membership(bits: u64) -> SegmentSummary {
    SegmentSummary {
        first_frame: 0,
        frame_count: 1,
        value_range: None,
        membership: Some(Membership {
            law: SummaryLaw::Candidate,
            filter: MembershipFilter::new(bits, 1, [0; 8]).unwrap(),
        }),
    }
}

fn reason(result: Result<[u8; 32], SegmentWriteError>) -> Option<MalformedReason> {
    match result {
        Ok(_) => None,
        Err(SegmentWriteError::Summary(error)) => Some(error.reason),
        Err(other) => panic!("not a summary refusal: {other}"),
    }
}

/// The content record and the payload of the first summary in a file.
fn summary_frame(file: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut tail = &file[Item::first(file).unwrap().unwrap().bytes().len()..];
    while let Some(item) = Item::first(tail).unwrap() {
        tail = &tail[item.bytes().len()..];
        let frame = item.frame().unwrap().unwrap();
        if frame.field(FrameField::FrameType) == &[0x16][..] {
            return (
                frame.field(FrameField::Content).to_vec(),
                frame.field(FrameField::Payload).to_vec(),
            );
        }
    }
    panic!("the file holds no summary")
}

/// What a whole read and a forward read say about the first summary.
#[derive(Debug, PartialEq, Eq)]
struct Judgement {
    malformed: Option<MalformedReason>,
    opaque: bool,
}

fn whole(file: &[u8]) -> Judgement {
    let ReadGraph::Second(graph) = read(file, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file")
    };
    let wire = graph
        .frame_wire
        .iter()
        .find(|wire| wire.frame_type == Some(SUMMARY))
        .unwrap();
    Judgement {
        malformed: graph
            .frame_content_findings(wire.segment, wire.position)
            .unwrap()
            .find_map(|finding| match finding {
                FrameRecordFinding::Malformed(reason) => Some(reason),
                _ => None,
            }),
        opaque: matches!(wire.fold, FrameFold::Opaque(_)),
    }
}

/// The fold state of the first summary under a forward read.
fn forward(file: &[u8]) -> FrameFold {
    let mut stream = Stream::new(ReadCapacity::default());
    let mut folds = Vec::new();
    stream
        .feed(file, |event| {
            if let Event::Fold(frame) = event
                && frame.frame_type == Some(SUMMARY)
            {
                folds.push(frame.state);
            }
        })
        .unwrap();
    assert_eq!(folds.len(), 1, "one summary folds");
    folds[0]
}

/// Protects P5-23a and P5-23b on the frozen vector: the summary frame the
/// writer emits from the vector's entries has the vector's content record and
/// payload byte for byte, the membership filter comes from the occurrence
/// digests alone, and both reads admit the frame as `not_content`.
#[test]
fn the_frozen_summary_is_reproduced_by_the_writer_and_admitted_by_both_reads() {
    let mut filter = MembershipFilter::new(128, 3, [0, 1, 2, 3, 4, 5, 6, 7]).unwrap();
    let keys = [
        TermKey::Iri("urn:s"),
        TermKey::Iri("urn:p"),
        TermKey::Literal {
            lexical: "7",
            form: TermKeyForm::Typed,
            annotation: XSD_NON_NEGATIVE_INTEGER,
        },
    ];
    for key in keys {
        filter.insert(&key.digest());
    }
    // A filter never misses a term that was inserted.
    assert!(keys.iter().all(|key| filter.contains(&key.digest())));
    let summary = SegmentSummary {
        first_frame: 1,
        frame_count: 1,
        value_range: Some(ValueRange {
            law: SummaryLaw::ExclusionAttested,
            predicate: 1,
            min: SummaryBound::Unsigned(7),
            max: SummaryBound::Unsigned(7),
        }),
        membership: Some(Membership {
            law: SummaryLaw::ExclusionAttested,
            filter,
        }),
    };
    let mut writer = writer(2);
    writer.add_summary(&summary).unwrap();
    writer.add_commit().unwrap();
    let written = writer.into_inner();
    assert_eq!(summary_frame(&written), summary_frame(FROZEN));

    for file in [FROZEN, &written] {
        assert_eq!(
            whole(file),
            Judgement {
                malformed: None,
                opaque: false
            }
        );
        assert_eq!(forward(file), FrameFold::NotContent);
    }
}

/// Protects P5-23a: a summary whose bound, interval or filter is out of range
/// is a malformed value and opaque under both reads, and the frozen valid
/// summary beside them is not.
#[test]
fn frozen_out_of_range_summaries_are_refused_by_both_reads() {
    for (name, file) in [
        (
            "zero",
            include_bytes!("fixtures/v2/P5/segment-summary.zero.bin").as_slice(),
        ),
        (
            "large",
            include_bytes!("fixtures/v2/P5/segment-summary.large.bin").as_slice(),
        ),
        (
            "nine",
            include_bytes!("fixtures/v2/P5/segment-summary.nine.bin").as_slice(),
        ),
        (
            "unaligned",
            include_bytes!("fixtures/v2/P5/segment-summary.unaligned.bin").as_slice(),
        ),
        (
            "oversize",
            include_bytes!("fixtures/v2/P5/segment-summary.oversize.bin").as_slice(),
        ),
    ] {
        assert_eq!(
            whole(file),
            Judgement {
                malformed: Some(MalformedReason::OutOfRange),
                opaque: true
            },
            "{name}"
        );
        assert_eq!(
            forward(file),
            FrameFold::Opaque(OpaqueReason::Malformed),
            "{name}: forward"
        );
    }
}

/// Protects P5-23a: the interval has positive length and ends no later than
/// the summary's own position.
#[test]
fn an_interval_is_positive_and_ends_before_the_summary() {
    assert_eq!(
        reason(writer(2).add_summary(&covering(1, 0))),
        Some(MalformedReason::OutOfRange)
    );
    assert_eq!(reason(writer(2).add_summary(&covering(1, 1))), None);
    assert_eq!(
        reason(writer(2).add_summary(&covering(1, 2))),
        Some(MalformedReason::OutOfRange)
    );
    assert_eq!(reason(writer(2).add_summary(&covering(0, 2))), None);
    // The sum of the start and the length is never formed.
    assert_eq!(
        reason(writer(2).add_summary(&covering(1, u64::MAX))),
        Some(MalformedReason::OutOfRange)
    );
    assert_eq!(
        reason(writer(2).add_summary(&covering(3, 1))),
        Some(MalformedReason::OutOfRange)
    );
}

/// Protects P5-23a: intervals of one segment are disjoint and increasing; an
/// overlap or a reversal is refused, a touching interval is admitted, and a
/// refused summary does not move the end that later ones are held to.
#[test]
fn intervals_are_disjoint_and_increasing() {
    let mut writer = writer(4);
    writer.add_summary(&covering(1, 2)).unwrap();
    for refused in [
        covering(2, 1),
        covering(1, 1),
        covering(0, 1),
        covering(2, 2),
    ] {
        assert_eq!(
            reason(writer.add_summary(&refused)),
            Some(MalformedReason::UnorderedOrRepeated)
        );
    }
    assert_eq!(reason(writer.add_summary(&covering(3, 1))), None);
    assert_eq!(
        reason(writer.add_summary(&covering(3, 1))),
        Some(MalformedReason::UnorderedOrRepeated)
    );
    // A refusal for the interval leaves the end where the last admitted
    // interval put it.
    assert_eq!(
        reason(writer.add_summary(&covering(4, 5))),
        Some(MalformedReason::OutOfRange)
    );
    assert_eq!(reason(writer.add_summary(&covering(4, 1))), None);
}

/// Protects P5-23a: the decoded payload, CBOR overhead included, is at most
/// 65536 bytes.
#[test]
fn the_decoded_payload_is_bounded_with_its_overhead() {
    let exact = (PAYLOAD_LIMIT - MEMBERSHIP_OVERHEAD) as u64 * 8;
    assert_eq!(reason(writer(1).add_summary(&membership(exact))), None);
    assert_eq!(
        reason(writer(1).add_summary(&membership(exact + 8))),
        Some(MalformedReason::OutOfRange)
    );
}

/// Protects P5-23a item 2: a filter has from 8 through 524288 bits in whole
/// bytes and from 1 through 8 positions per term.
#[test]
fn a_filter_layout_is_bounded() {
    for (bits, hashes) in [(8, 1), (8, 8), (524_288, 1)] {
        assert!(MembershipFilter::new(bits, hashes, [0; 8]).is_ok());
    }
    for (bits, hashes) in [(0, 1), (12, 1), (524_296, 1), (8, 0), (8, 9)] {
        assert!(matches!(
            MembershipFilter::new(bits, hashes, [0; 8]),
            Err(SegmentWriteError::Summary(error)) if error.reason == MalformedReason::OutOfRange
        ));
    }
}

/// Protects P5-23a item 1: the two endpoints of a range are of one kind and
/// do not decrease.
#[test]
fn a_value_range_is_ordered_and_of_one_kind() {
    let valid = |min, max| reason(writer(1).add_summary(&with_range(range(min, max))));
    assert_eq!(
        valid(SummaryBound::Integer(-3), SummaryBound::Integer(-3)),
        None
    );
    assert_eq!(
        valid(SummaryBound::Integer(-3), SummaryBound::Integer(-4)),
        Some(MalformedReason::OutOfRange)
    );
    assert_eq!(
        valid(SummaryBound::Boolean(false), SummaryBound::Boolean(true)),
        None
    );
    assert_eq!(
        valid(SummaryBound::Boolean(true), SummaryBound::Boolean(false)),
        Some(MalformedReason::OutOfRange)
    );
    assert_eq!(
        valid(SummaryBound::Unsigned(1), SummaryBound::Integer(2)),
        Some(MalformedReason::ForbiddenCombination)
    );
}

/// Protects P5-23a item 1 and P3 §1.5: a time endpoint lies from year 0001
/// through 9999, nanoseconds below one second, and orders by seconds then
/// nanoseconds.
#[test]
fn a_time_bound_is_in_the_instant_range() {
    let at = |seconds, nanoseconds| SummaryBound::Time {
        seconds,
        nanoseconds,
    };
    let valid = |min, max| reason(writer(1).add_summary(&with_range(range(min, max))));
    assert_eq!(
        valid(at(-62_135_596_800, 0), at(253_402_300_799, 999_999_999)),
        None
    );
    assert_eq!(
        valid(at(-62_135_596_801, 0), at(0, 0)),
        Some(MalformedReason::OutOfRange)
    );
    assert_eq!(
        valid(at(0, 0), at(253_402_300_800, 0)),
        Some(MalformedReason::OutOfRange)
    );
    assert_eq!(
        valid(at(0, 0), at(0, 1_000_000_000)),
        Some(MalformedReason::OutOfRange)
    );
    assert_eq!(valid(at(5, 1), at(5, 2)), None);
    assert_eq!(valid(at(5, 2), at(5, 1)), Some(MalformedReason::OutOfRange));
}

/// Protects P3 §1.5: an integer endpoint is a value of the CBOR integer
/// range.
#[test]
fn an_integer_bound_is_in_the_cbor_range() {
    let valid = |bound| reason(writer(1).add_summary(&with_range(range(bound, bound))));
    assert_eq!(valid(SummaryBound::Integer(i128::from(u64::MAX))), None);
    assert_eq!(
        valid(SummaryBound::Integer(i128::from(u64::MAX) + 1)),
        Some(MalformedReason::OutOfRange)
    );
    assert_eq!(
        valid(SummaryBound::Integer(-i128::from(u64::MAX) - 1)),
        None
    );
    assert_eq!(
        valid(SummaryBound::Integer(-i128::from(u64::MAX) - 2)),
        Some(MalformedReason::OutOfRange)
    );
}

/// Protects P2 §9b: a summary is written only to a segment of registry
/// version three.
#[test]
fn a_summary_needs_a_registry_three_segment() {
    let mut old = SegmentWriter::new(Vec::new()).unwrap();
    old.add_commit().unwrap();
    assert!(matches!(
        old.add_summary(&covering(0, 1)),
        Err(SegmentWriteError::SummaryRegistry)
    ));
    assert_eq!(reason(writer(1).add_summary(&covering(0, 1))), None);
}

const CHECK_REGISTRY: NonZeroU64 = NonZeroU64::MIN.saturating_add(2);
const STRING_INDEX: u64 = 25;
const FRAME_HEAD: [u8; 11] = [0x87, 1, 2, 3, 1, 0x81, 1, 0x81, 1, 0x81, 1];

/// One ordinary frame of a hand-built registry three segment.
struct Raw {
    code: u64,
    content: Value,
    payload: Vec<u8>,
    /// The frame names a wrong predecessor, so its own link is broken until
    /// the next frame, which names the true identifier, heals it.
    broken_link: bool,
    /// The signature list is ill typed, which damages the envelope and not
    /// the identifier.
    bad_signatures: bool,
}

/// An ordinary frame that carries nothing the summaries read: a string index
/// of the smallest filter, whose target position `target` keeps the indexes of
/// a segment in increasing order.
fn filler(target: u64) -> Raw {
    let mut payload = vec![0x84, 0, 4, 1];
    head::write_bytes(&mut payload, &[0; 24]).unwrap();
    Raw {
        code: STRING_INDEX,
        content: Value::Array(vec![
            Value::from(target),
            Value::Array(vec![Value::from(1_u64)]),
            Value::Array(vec![Value::from(1_u64), Value::Bytes(vec![7; 32])]),
            Value::from(4_u64),
            Value::from(1_u64),
            Value::from(1_u64),
        ]),
        payload,
        broken_link: false,
        bad_signatures: false,
    }
}

/// A summary over `[first, first + count)` with a valid value range.
fn raw_summary(first: u64, count: u64) -> Raw {
    let mut payload = vec![0x81, 0x83, 1, 1, 0x84, 1];
    head::write_text(&mut payload, XSD_NON_NEGATIVE_INTEGER).unwrap();
    payload.extend([0x82, 2, 7, 0x82, 2, 7]);
    Raw {
        code: SUMMARY,
        content: Value::Array(vec![Value::from(first), Value::from(count)]),
        payload,
        broken_link: false,
        bad_signatures: false,
    }
}

/// The file of `frames` chained behind a registry three opener.
fn chain(frames: &[Raw]) -> Vec<u8> {
    let mut file = FRAME_HEAD.to_vec();
    let mut previous = Header::decode(Item::first(&file).unwrap().unwrap())
        .unwrap()
        .identifier()
        .unwrap();
    for frame in frames {
        let mut bytes = vec![0x8b, 2];
        head::write_head(&mut bytes, head::UNSIGNED, frame.code).unwrap();
        bytes.extend([0xf4, 0xf4]);
        bytes.extend(cbor::encode(&frame.content));
        head::write_head(&mut bytes, head::UNSIGNED, frame.payload.len() as u64).unwrap();
        head::write_bytes(
            &mut bytes,
            &purrdf_hash::blake3::derive_key("gts2 payload", &frame.payload),
        )
        .unwrap();
        bytes.extend([0x81, 1]);
        head::write_bytes(&mut bytes, &frame.payload).unwrap();
        head::write_bytes(&mut bytes, &[0; 32]).unwrap();
        let signatures: &[u8] = if frame.bad_signatures {
            &[0x81, 0]
        } else {
            &[0x80]
        };
        bytes.extend_from_slice(signatures);
        let identifier_under = |predecessor: &[u8; 32]| {
            Item::first(&bytes)
                .unwrap()
                .unwrap()
                .frame()
                .unwrap()
                .unwrap()
                .check_link(predecessor, None, CHECK_REGISTRY)
                .computed_identifier
                .unwrap()
        };
        let computed = identifier_under(&previous);
        let stored = if frame.broken_link {
            identifier_under(&[9; 32])
        } else {
            computed
        };
        let end = bytes.len() - signatures.len();
        bytes[end - 32..end].copy_from_slice(&stored);
        previous = computed;
        file.extend(bytes);
    }
    file
}

/// What each read says of the summary at each ordinary position, in order:
/// the position, the first malformed content reason and the fold state.
type Positions = Vec<(u64, Option<MalformedReason>, FrameFold)>;

fn whole_positions(file: &[u8]) -> Positions {
    whole_positions_of(file, SUMMARY)
}

fn whole_positions_of(file: &[u8], code: u64) -> Positions {
    let ReadGraph::Second(graph) = read(file, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file")
    };
    graph
        .frame_wire
        .iter()
        .filter(|wire| wire.frame_type == Some(code))
        .map(|wire| {
            let reason = graph
                .frame_content_findings(wire.segment, wire.position)
                .unwrap()
                .find_map(|finding| match finding {
                    FrameRecordFinding::Malformed(reason) => Some(reason),
                    _ => None,
                });
            (wire.position as u64, reason, wire.fold)
        })
        .collect()
}

/// The malformed reason of a forward content finding.
fn malformed_reason(finding: Option<ContentFinding>) -> Option<MalformedReason> {
    match finding {
        Some(ContentFinding::Malformed(error)) => Some(error.reason),
        Some(other) => panic!("not a malformed finding: {other:?}"),
        None => None,
    }
}

/// The forward read of `file` fed whole, then ended, with the malformed
/// reason of each frame's content finding.
fn forward_positions(file: &[u8]) -> Positions {
    forward_positions_of(file, SUMMARY)
}

fn forward_positions_of(file: &[u8], code: u64) -> Positions {
    let mut stream = Stream::new(ReadCapacity::default());
    let mut seen = Vec::new();
    stream
        .feed(file, |event| {
            if let Event::Fold(frame) = event
                && frame.frame_type == Some(code)
            {
                seen.push((
                    frame.position,
                    malformed_reason(frame.findings.content),
                    frame.state,
                ));
            }
        })
        .unwrap();
    seen
}

// Item positions count the opener, so ordinary position `n` is item `n + 1`.
const OPAQUE: FrameFold = FrameFold::Opaque(OpaqueReason::Malformed);

/// Protects P5-23a at the reader: the interval of each summary is held
/// against the end of the last admitted interval of its segment and against
/// its own ordinary position, by the whole read and the forward read alike.
/// An overlap and a start past the end are refused, a touching interval and an
/// interval ending exactly at the summary succeed, and a refusal does not move
/// the end that later summaries are held to.
#[test]
fn both_reads_hold_each_summary_to_the_segment_interval_order() {
    let file = chain(&[
        filler(0),
        filler(1),
        filler(2),
        raw_summary(0, 2), // position 3: valid
        raw_summary(1, 1), // position 4: overlaps [0, 2)
        raw_summary(2, 1), // position 5: touches [0, 2)
        raw_summary(3, 4), // position 6: ends one past its position
        raw_summary(3, 4), // position 7: ends exactly at its position
    ]);
    let expected = [
        (4, None, FrameFold::NotContent),
        (5, Some(MalformedReason::UnorderedOrRepeated), OPAQUE),
        (6, None, FrameFold::NotContent),
        (7, Some(MalformedReason::OutOfRange), OPAQUE),
        (8, None, FrameFold::NotContent),
    ];
    assert_eq!(whole_positions(&file), expected);
    assert_eq!(forward_positions(&file), expected);
}

/// Protects P5-23a for a frame whose link is healed: a summary whose own link
/// is broken and healed by the next frame is still judged by its interval, in
/// the whole read and the forward read, and the healed neighbour that touches
/// the earlier interval succeeds.
#[test]
fn a_healed_summary_is_judged_by_its_interval() {
    let healed = |second: Raw| {
        let mut second = second;
        second.broken_link = true;
        chain(&[filler(0), raw_summary(0, 1), second, filler(1)])
    };
    let expected = |refused: bool| {
        [
            (2, None, FrameFold::NotContent),
            if refused {
                (3, Some(MalformedReason::UnorderedOrRepeated), OPAQUE)
            } else {
                (3, None, FrameFold::NotContent)
            },
        ]
    };
    for refused in [true, false] {
        let file = healed(raw_summary(u64::from(!refused), 1));
        assert_eq!(whole_positions(&file), expected(refused), "whole");
        assert_eq!(forward_positions(&file), expected(refused), "forward");
    }
}

/// Protects P5-23a for the end of a stream: a healed summary that the stream
/// reports at a declared end, while the frame that heals it is held as
/// malformed, is judged by the interval order of its segment as one reported
/// during the read is, and its touching neighbour succeeds.
#[test]
fn a_summary_reported_at_the_declared_end_is_judged_by_its_interval() {
    use purrdf_gts::v2::forward::{FrameFoldChange, ResultCursor};
    for (first, fold, finding) in [
        (0, OPAQUE, Some(MalformedReason::UnorderedOrRepeated)),
        (1, FrameFold::NotContent, None),
    ] {
        let mut second = raw_summary(first, 1);
        second.broken_link = true;
        let malformed = Raw {
            bad_signatures: true,
            ..raw_summary(0, 1)
        };
        let file = chain(&[filler(0), raw_summary(0, 1), second, malformed]);
        let mut stream = Stream::new(ReadCapacity::default());
        stream.feed(&file, |_| {}).unwrap();
        let mut seen = None;
        stream
            .result_delta(true, &mut ResultCursor::default(), |change| {
                if let FrameFoldChange::Set(frame) = change
                    && frame.position == 3
                {
                    seen = Some((malformed_reason(frame.findings.content), frame.state));
                }
            })
            .unwrap();
        assert_eq!(seen, Some((finding, fold)));
    }
}

const SOURCE_INDEX: u64 = 26;

fn uint(value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    head::write_head(&mut out, head::UNSIGNED, value).unwrap();
    out
}

/// The payload of a string index with the stated layout and fingerprint bytes.
fn filter_payload(length: u64, count: u64, fingerprints: usize) -> Vec<u8> {
    let mut payload = vec![0x84, 0];
    payload.extend(uint(length));
    payload.extend(uint(count));
    head::write_bytes(&mut payload, &vec![0; fingerprints]).unwrap();
    payload
}

/// A string index frame of the stated target, member and payload.
fn raw_string_index(target: u64, member: Option<u64>, payload: Vec<u8>) -> Raw {
    let mut raw = filler(target);
    if let Value::Array(fields) = &mut raw.content {
        fields[1] = member.map_or_else(
            || Value::Array(vec![Value::from(1_u64)]),
            |member| Value::Array(vec![Value::from(2_u64), Value::from(member)]),
        );
    }
    raw.payload = payload;
    raw
}

/// One posting group with its data encoded as stated.
enum Data {
    List(Vec<u64>),
    Bitmap(Vec<u8>),
}

fn posting(key: &[u8], position: u64, base: u64, data: &Data) -> Vec<u8> {
    let mut out = vec![0x85];
    head::write_bytes(&mut out, key).unwrap();
    out.extend(uint(position));
    out.extend(uint(base));
    match data {
        Data::List(differences) => {
            out.push(0xf4);
            head::write_head(&mut out, head::ARRAY, differences.len() as u64).unwrap();
            for difference in differences {
                out.extend(uint(*difference));
            }
        }
        Data::Bitmap(bits) => {
            out.push(0xf5);
            head::write_bytes(&mut out, bits).unwrap();
        }
    }
    out
}

fn groups(groups: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    head::write_head(&mut out, head::ARRAY, groups.len() as u64).unwrap();
    for group in groups {
        out.extend(group);
    }
    out
}

fn raw_source_index(family: u64, first: u64, count: u64, payload: Vec<u8>) -> Raw {
    Raw {
        code: SOURCE_INDEX,
        content: Value::Array(vec![
            Value::from(family),
            Value::from(1_u64),
            Value::from(1_u64),
            Value::from(first),
            Value::from(count),
        ]),
        payload,
        broken_link: false,
        bad_signatures: false,
    }
}

/// What both reads say of the frames of `code` in `file`: the reason of a
/// refusal or `None`, and that the whole and forward reads agree.
fn judged(file: &[u8], code: u64) -> Vec<Option<MalformedReason>> {
    let whole = whole_positions_of(file, code);
    let forward = forward_positions_of(file, code);
    assert_eq!(whole.len(), forward.len());
    assert_eq!(whole, forward, "both reads judge alike");
    for (_, reason, fold) in &whole {
        assert_eq!(*fold == FrameFold::NotContent, reason.is_none());
    }
    whole.into_iter().map(|(_, reason, _)| reason).collect()
}

fn index() -> StringIndex {
    StringIndex {
        target_position: 0,
        member: None,
        target_name: [3; 32],
        target_length: 40,
        law: SummaryLaw::Candidate,
        filter: UnitFilter::for_unit(b"the quick brown fox jumps", 7).unwrap(),
    }
}

fn string_reason(result: Result<[u8; 32], SegmentWriteError>) -> Option<MalformedReason> {
    reason(result)
}

/// Protects P5-23d: string indexes of a segment are in strictly increasing
/// order of target position, then member with an absent member first. A
/// repeat and a reversal are refused, the neighbouring increase is admitted,
/// and a refusal leaves the order and the writer as they were.
#[test]
fn string_indexes_are_in_strictly_increasing_order() {
    let mut out = writer(1);
    let at = |target_position, member| StringIndex {
        target_position,
        member,
        ..index()
    };
    assert_eq!(string_reason(out.add_string_index(&at(2, None))), None);
    assert_eq!(
        string_reason(out.add_string_index(&at(2, None))),
        Some(MalformedReason::UnorderedOrRepeated)
    );
    assert_eq!(
        string_reason(out.add_string_index(&at(1, Some(0)))),
        Some(MalformedReason::UnorderedOrRepeated)
    );
    assert_eq!(string_reason(out.add_string_index(&at(2, Some(0)))), None);
    assert_eq!(
        string_reason(out.add_string_index(&at(2, None))),
        Some(MalformedReason::UnorderedOrRepeated)
    );
    assert_eq!(string_reason(out.add_string_index(&at(2, Some(1)))), None);
    assert_eq!(string_reason(out.add_string_index(&at(3, None))), None);
}

/// Protects P5-23d at both reads: the order of the target positions and
/// members is judged on the bytes of the file, and an admitted index is
/// `not_content`.
#[test]
fn both_reads_judge_the_order_of_string_indexes() {
    let valid = || filter_payload(4, 1, 24);
    let file = chain(&[
        raw_string_index(1, None, valid()),
        raw_string_index(1, Some(0), valid()),
        raw_string_index(1, None, valid()),
        raw_string_index(2, None, valid()),
    ]);
    assert_eq!(
        judged(&file, STRING_INDEX),
        [None, None, Some(MalformedReason::UnorderedOrRepeated), None]
    );
}

/// Protects P5-23d: the segment length is a power of two from 4 through
/// 262144, the count is positive and the slot count stays below `2^32`, and
/// the fingerprint bytes are exactly twice the slots. Each refusal is read
/// beside the nearest valid layout.
#[test]
fn a_string_index_filter_layout_is_bounded() {
    let cases = [
        (filter_payload(4, 1, 24), None),
        (filter_payload(8, 2, 2 * 4 * 8), None),
        (filter_payload(262_144, 1, 2 * 3 * 262_144), None),
        (filter_payload(5, 1, 30), Some(MalformedReason::OutOfRange)),
        (filter_payload(2, 1, 12), Some(MalformedReason::OutOfRange)),
        (
            filter_payload(524_288, 1, 0),
            Some(MalformedReason::OutOfRange),
        ),
        (filter_payload(4, 0, 16), Some(MalformedReason::OutOfRange)),
        // 16382 segments of 262144 slots plus two reach `2^32`.
        (
            filter_payload(262_144, 16_382, 0),
            Some(MalformedReason::OutOfRange),
        ),
        (filter_payload(4, 1, 23), Some(MalformedReason::WrongLength)),
        (filter_payload(4, 1, 25), Some(MalformedReason::WrongLength)),
    ];
    for (payload, expected) in cases {
        let file = chain(&[raw_string_index(0, None, payload)]);
        assert_eq!(judged(&file, STRING_INDEX), [expected]);
    }
}

/// Protects P5-23e: a filter holds every key of its unit, so a literal that
/// occurs in the unit is never rejected, whatever its length, and the build is
/// a function of the unit and the seed.
#[test]
fn a_unit_filter_never_rejects_a_literal_that_occurs() {
    let unit: Vec<u8> = (0..3000_u32)
        .map(|step| (step.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let filter = UnitFilter::for_unit(&unit, 99).unwrap();
    assert_eq!(filter, UnitFilter::for_unit(&unit, 99).unwrap());
    for (start, length) in [(0, 3), (5, 9), (100, 16), (700, 17), (1000, 64), (0, 3000)] {
        assert!(filter.may_contain(&unit[start..start + length]).unwrap());
    }
    // Two bytes have no keys and exclude nothing.
    assert!(filter.may_contain(b"zz").unwrap());
    let small = UnitFilter::for_unit(b"ab", 0).unwrap();
    assert_eq!(small.segment_length(), 4);
}

/// Protects P5-23d end to end: the frame the writer emits from a built filter
/// is admitted by both reads as `not_content`.
#[test]
fn a_written_string_index_is_admitted_by_both_reads() {
    let mut out = writer(1);
    out.add_string_index(&index()).unwrap();
    out.add_commit().unwrap();
    let file = out.into_inner();
    assert_eq!(judged(&file, STRING_INDEX), [None]);
}

fn source_reason(result: Result<[u8; 32], SegmentWriteError>) -> Option<MalformedReason> {
    reason(result)
}

fn key() -> Vec<u8> {
    vec![5; 32]
}

/// Protects P5-23g: an interval is positive and ends before its index, and
/// intervals of one family are disjoint and increasing while another family
/// may cover the same frames. Each refusal sits beside a valid neighbour.
#[test]
fn source_index_intervals_are_ordered_within_a_family() {
    let empty = || groups(&[]);
    let file = chain(&[
        filler(0),
        filler(1),
        filler(2),
        raw_source_index(1, 0, 2, empty()),
        raw_source_index(1, 1, 1, empty()),
        raw_source_index(1, 2, 1, empty()),
        raw_source_index(2, 0, 3, empty()),
        raw_source_index(1, 0, 0, empty()),
        raw_source_index(1, 3, 6, empty()),
    ]);
    assert_eq!(
        judged(&file, SOURCE_INDEX),
        [
            None,
            Some(MalformedReason::UnorderedOrRepeated),
            None,
            None,
            Some(MalformedReason::OutOfRange),
            Some(MalformedReason::OutOfRange),
        ]
    );
}

/// Protects P5-23g: the groups are ordered by key then position, a key has 32
/// bytes or 17 in the typed value family, a position lies in the interval and
/// a difference is positive.
#[test]
fn posting_groups_are_judged_by_key_position_and_difference() {
    let single = |key: &[u8], position, data: &Data| posting(key, position, 4, data);
    let list = || Data::List(vec![2]);
    let frames = |family, body: Vec<u8>| {
        chain(&[filler(0), filler(1), raw_source_index(family, 0, 2, body)])
    };
    let cases: Vec<(u64, Vec<u8>, Option<MalformedReason>)> = vec![
        (1, groups(&[single(&key(), 1, &list())]), None),
        (
            1,
            groups(&[single(&[5; 17], 1, &list())]),
            Some(MalformedReason::WrongLength),
        ),
        (6, groups(&[single(&[5; 17], 1, &list())]), None),
        (
            6,
            groups(&[single(&key(), 1, &list())]),
            Some(MalformedReason::WrongLength),
        ),
        (
            1,
            groups(&[single(&key(), 2, &list())]),
            Some(MalformedReason::OutOfRange),
        ),
        (
            1,
            groups(&[single(&key(), 0, &list()), single(&key(), 1, &list())]),
            None,
        ),
        (
            1,
            groups(&[single(&key(), 1, &list()), single(&key(), 0, &list())]),
            Some(MalformedReason::UnorderedOrRepeated),
        ),
        (
            1,
            groups(&[single(&[6; 32], 0, &list()), single(&key(), 0, &list())]),
            Some(MalformedReason::UnorderedOrRepeated),
        ),
        (
            1,
            groups(&[single(&key(), 0, &Data::List(vec![0]))]),
            Some(MalformedReason::UnorderedOrRepeated),
        ),
        (
            1,
            groups(&[single(&key(), 0, &Data::List(vec![u64::MAX]))]),
            Some(MalformedReason::OutOfRange),
        ),
    ];
    for (family, body, expected) in cases {
        assert_eq!(judged(&frames(family, body), SOURCE_INDEX), [expected]);
    }
}

/// Protects P5-23g: a group is dense exactly when its bitmap, header
/// included, is strictly shorter than its list, and a bitmap has bit zero set
/// and a nonzero last byte. The wrong form, an empty bitmap and a bitmap that
/// breaks either rule are `not_deterministic`; the right form is admitted.
#[test]
fn a_posting_group_is_encoded_in_its_shorter_deterministic_form() {
    let case = |data: Data| {
        let file = chain(&[
            filler(0),
            raw_source_index(1, 0, 1, groups(&[posting(&key(), 0, 3, &data)])),
        ]);
        judged(&file, SOURCE_INDEX)[0]
    };
    let determinism = Some(MalformedReason::NotDeterministic);
    // Eight ordinals: a bitmap of two bytes against a list of eight.
    assert_eq!(case(Data::Bitmap(vec![0xff])), None);
    assert_eq!(case(Data::List(vec![1; 7])), determinism);
    // One ordinal: the list is the shorter.
    assert_eq!(case(Data::List(vec![])), None);
    assert_eq!(case(Data::Bitmap(vec![0x01])), determinism);
    assert_eq!(case(Data::Bitmap(vec![])), determinism);
    assert_eq!(case(Data::Bitmap(vec![0xfe])), determinism);
    assert_eq!(case(Data::Bitmap(vec![0xff, 0x00])), determinism);
}

/// Protects P5-23g end to end: the writer chooses the shorter form of each
/// group, admits only groups a reader admits, and its frame is `not_content`
/// under both reads. A repeated ordinal and an empty group are refused and
/// leave the writer usable.
#[test]
fn a_written_source_index_is_admitted_by_both_reads() {
    let mut out = writer(2);
    let group = |key: u8, ordinals: Vec<u64>| PostingGroup {
        key: vec![key; 32],
        position: 1,
        ordinals,
    };
    let index = |groups| SourceIndex {
        family: SourceIndexFamily::Binding,
        law: SummaryLaw::Candidate,
        first_frame: 0,
        frame_count: 2,
        groups,
    };
    assert_eq!(
        source_reason(out.add_source_index(&index(vec![group(1, vec![4, 4])]))),
        Some(MalformedReason::UnorderedOrRepeated)
    );
    assert_eq!(
        source_reason(out.add_source_index(&index(vec![group(1, vec![])]))),
        Some(MalformedReason::WrongLength)
    );
    assert_eq!(
        source_reason(out.add_source_index(&index(vec![
            group(1, vec![0, 1, 2, 3, 4, 5, 6, 7]),
            group(2, vec![9]),
            group(3, vec![0, 1_000_000]),
        ]))),
        None
    );
    out.add_commit().unwrap();
    let file = out.into_inner();
    assert_eq!(judged(&file, SOURCE_INDEX), [None]);
    assert_eq!(
        source_reason(writer(0).add_source_index(&index(vec![group(1, vec![0])]))),
        Some(MalformedReason::OutOfRange)
    );
}

const FALSE_RANGE: &[u8] = include_bytes!("fixtures/v2/P5/segment-summary.false-range.bin");
const FALSE_MEMBERSHIP: &[u8] =
    include_bytes!("fixtures/v2/P5/segment-summary.false-membership.bin");
const UNVERIFIED: &[u8] = include_bytes!("fixtures/v2/P5/segment-summary.unverified.bin");

/// The comparison outcomes of the one summary of a whole read, and the
/// finding codes recorded at the summary frame.
fn compared(
    file: &[u8],
) -> (
    Option<SummaryClaim>,
    Option<SummaryClaim>,
    Vec<FrameRecordFinding>,
) {
    let ReadGraph::Second(graph) = read(file, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file")
    };
    let [evidence] = graph.summaries.as_slice() else {
        panic!("one admitted summary")
    };
    let wire = graph
        .frame_wire
        .iter()
        .find(|wire| wire.frame_type == Some(SUMMARY))
        .unwrap();
    let findings = graph
        .frame_content_findings(wire.segment, wire.position)
        .unwrap()
        .collect();
    (
        evidence.range_claim(),
        evidence.membership_claim(),
        findings,
    )
}

/// Protects P5-23b and P5-23c on the frozen vectors: a true summary is
/// verified in both claims, a false range and a false filter each give their
/// one finding and no other, a damaged covered row leaves both unverified
/// without a finding, and no outcome changes the fold of the summary.
#[test]
fn the_comparison_verifies_contradicts_or_leaves_unverified() {
    use SummaryClaim::{Contradicted, Unverified, Verified};
    assert_eq!(compared(FROZEN), (Some(Verified), Some(Verified), vec![]));
    assert_eq!(
        compared(FALSE_RANGE),
        (
            Some(Contradicted),
            Some(Verified),
            vec![FrameRecordFinding::SummaryRange]
        )
    );
    assert_eq!(
        compared(FALSE_MEMBERSHIP),
        (
            Some(Verified),
            Some(Contradicted),
            vec![FrameRecordFinding::SummaryMembership]
        )
    );
    assert_eq!(
        compared(UNVERIFIED),
        (Some(Unverified), Some(Unverified), vec![])
    );
    for file in [FROZEN, FALSE_RANGE, FALSE_MEMBERSHIP] {
        assert_eq!(whole(file).opaque, false);
    }
}
