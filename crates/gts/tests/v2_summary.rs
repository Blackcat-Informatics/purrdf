// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The writer and the R11 admission of the registry three `summary` frame
//! (P5 §4.5, P5-23a). The comparison of a claim with the rows it covers is
//! not part of these cases.
//!
//! General semantics, refusal and byte identity of the frozen vector run
//! natively. Each refusal is paired with the neighbouring valid case.

use purrdf_gts::v2::forward::{Event, FrameFold, Stream};
use purrdf_gts::v2::{
    FrameField, FrameRecordFinding, Item, MalformedReason, Membership, MembershipFilter,
    ReadCapacity, ReadGraph, SegmentSummary, SegmentWriteError, SegmentWriter, SummaryBound,
    SummaryLaw, TermKey, TermKeyForm, ValueRange, read,
};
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
    for key in [
        TermKey::Iri("urn:s"),
        TermKey::Iri("urn:p"),
        TermKey::Literal {
            lexical: "7",
            form: TermKeyForm::Typed,
            annotation: XSD_NON_NEGATIVE_INTEGER,
        },
    ] {
        filter.insert(&key.digest());
    }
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
        assert!(
            matches!(forward(file), FrameFold::Opaque(_)),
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
