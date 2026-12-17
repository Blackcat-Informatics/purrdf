// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The writer and the R11 admission of the registry three `summary` frame
//! (P5 §4.5, P5-23a). The comparison of a claim with the rows it covers is
//! not part of these cases.
//!
//! General semantics, refusal and byte identity of the frozen vector run
//! natively. Each refusal is paired with the neighbouring valid case.

use core::num::NonZeroU64;

use purrdf_gts::v2::forward::{Event, FrameFold, OpaqueReason, Stream};
use purrdf_gts::v2::{
    FrameField, FrameRecordFinding, Header, Item, MalformedReason, Membership, MembershipFilter,
    ReadCapacity, ReadGraph, SegmentSummary, SegmentWriteError, SegmentWriter, SummaryBound,
    SummaryLaw, TermKey, TermKeyForm, ValueRange, read,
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

/// An ordinary frame that carries nothing the summaries read.
fn filler() -> Raw {
    Raw {
        code: STRING_INDEX,
        content: Value::Array(vec![
            Value::from(0_u64),
            Value::Array(vec![Value::from(1_u64)]),
            Value::Array(vec![Value::from(1_u64), Value::Bytes(vec![7; 32])]),
            Value::from(4_u64),
            Value::from(1_u64),
            Value::from(1_u64),
        ]),
        payload: vec![0x80],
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
    let ReadGraph::Second(graph) = read(file, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file")
    };
    graph
        .frame_wire
        .iter()
        .filter(|wire| wire.frame_type == Some(SUMMARY))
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

/// The forward read of `file` fed whole, then ended; the reason is whether
/// the frame carries a content finding.
fn forward_positions(file: &[u8]) -> Vec<(u64, bool, FrameFold)> {
    let mut stream = Stream::new(ReadCapacity::default());
    let mut seen = Vec::new();
    stream
        .feed(file, |event| {
            if let Event::Fold(frame) = event
                && frame.frame_type == Some(SUMMARY)
            {
                seen.push((
                    frame.position,
                    frame.findings.content.is_some(),
                    frame.state,
                ));
            }
        })
        .unwrap();
    seen
}

/// Item positions count the opener, so ordinary position `n` is item `n + 1`.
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
        filler(),
        filler(),
        filler(),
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
    let forward: Vec<_> = forward_positions(&file)
        .into_iter()
        .map(|(position, finding, fold)| (position, finding.then_some(()), fold))
        .collect();
    assert_eq!(
        forward,
        expected.map(|(position, reason, fold)| (position, reason.map(|_| ()), fold))
    );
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
        chain(&[filler(), raw_summary(0, 1), second, filler()])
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
        assert_eq!(
            forward_positions(&file),
            expected(refused).map(|(position, reason, fold)| (position, reason.is_some(), fold)),
            "forward"
        );
    }
}

/// Protects P5-23a for the end of a stream: a healed summary that the stream
/// reports at a declared end, while the frame that heals it is held as
/// malformed, is judged by the interval order of its segment as one reported
/// during the read is, and its touching neighbour succeeds.
#[test]
fn a_summary_reported_at_the_declared_end_is_judged_by_its_interval() {
    use purrdf_gts::v2::forward::{FrameFoldChange, ResultCursor};
    for (first, fold, finding) in [(0, OPAQUE, true), (1, FrameFold::NotContent, false)] {
        let mut second = raw_summary(first, 1);
        second.broken_link = true;
        let malformed = Raw {
            bad_signatures: true,
            ..raw_summary(0, 1)
        };
        let file = chain(&[filler(), raw_summary(0, 1), second, malformed]);
        let mut stream = Stream::new(ReadCapacity::default());
        stream.feed(&file, |_| {}).unwrap();
        let mut seen = None;
        stream
            .result_delta(true, &mut ResultCursor::default(), |change| {
                if let FrameFoldChange::Set(frame) = change
                    && frame.position == 3
                {
                    seen = Some((frame.findings.content.is_some(), frame.state));
                }
            })
            .unwrap();
        assert_eq!(seen, Some((finding, fold)));
    }
}
