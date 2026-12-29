// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The writer and the R11 admission of the registry three `summary`,
//! `string_index` and `source_index` frames (P5 §4.5 through §4.7), their
//! comparison with the covered data, and summary selection.
//!
//! General semantics, refusal and byte identity of the frozen vector run
//! natively. Each refusal is paired with the neighbouring valid case.

#[path = "v2_summary/collection.rs"]
mod collection;

use core::num::{NonZeroU64, NonZeroUsize};

use purrdf_gts::v2::forward::{
    ContentFinding, DirectOnlyRefusal, Event, FrameFold, FrameFoldChange, OpaqueReason,
    ResultCursor, Stream,
};
use purrdf_gts::v2::{
    FrameField, FrameRecordFinding, FrameType, Header, Item, MalformedReason, Membership,
    MembershipFilter, PostingGroup, ReadCapacity, ReadFailure, ReadGraph, SegmentSummary,
    SegmentWriteError, SegmentWriter, SourceIndex, SourceIndexFamily, StringIndex, SummaryBound,
    SummaryClaim, SummaryLaw, TermKey, TermKeyForm, UnitFilter, ValueRange, read,
};
use purrdf_gts::v2::{
    ReadLimits, SummaryPlan, SummaryRead, SummaryTest, read_with_signature_inputs,
};
use purrdf_lex::cbor::{self, Value, head};
use purrdf_lex::json;
use purrdf_xsd::datatype::XSD_NON_NEGATIVE_INTEGER;
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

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

/// Query indexes after a commit are ordinary tail frames. Both closing
/// forms cover them after the next commit and leave the earlier state named.
#[test]
fn both_closing_indexes_cover_query_frames_after_an_earlier_commit() {
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
    use purrdf_gts::v2::{LinkState, OrphanClose, SignatureInputs, close_orphan};

    let (writer, first_commit, blob) = query_index_tail();
    let bytes = writer.into_inner();
    let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("a generation two file")
    };
    let durability = &graph.segment_durability[0];
    assert_eq!(durability.committed_frames, 3);
    let tail = durability.uncommitted_tail.unwrap();
    assert_eq!((tail.position, tail.count), (4, 4));
    assert_eq!(
        graph
            .read_state(&first_commit)
            .unwrap()
            .unwrap()
            .blobs
            .len(),
        0
    );
    for structural in [false, true] {
        let (mut writer, _, _) = query_index_tail();
        let second_commit = writer.add_commit().unwrap();
        let bytes = if structural {
            writer
                .close_indexed(Limit::new(0), &mut LabellingCapacity::new(0, 0))
                .unwrap();
            writer.into_inner()
        } else {
            let prefix = writer.into_inner();
            let mut file = prefix.clone();
            let outcome = close_orphan(
                &mut file,
                &prefix,
                ReadLimits::default(),
                &SignatureInputs::default(),
                None,
                |file, at, suffix| {
                    if file.len() as u64 != at {
                        return Ok(false);
                    }
                    file.extend_from_slice(suffix);
                    Ok(true)
                },
            )
            .unwrap();
            assert_eq!(outcome, OrphanClose::Closed);
            file
        };
        let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
            panic!("a generation two file")
        };
        let [index] = graph.index_checks.as_slice() else {
            panic!("exactly one closing index")
        };
        let close = if structural {
            FrameType::StructuralIndex
        } else {
            FrameType::Index
        };
        assert!(
            graph
                .frame_wire
                .iter()
                .all(|frame| frame.link == LinkState::Linked)
        );
        assert_eq!(graph.segment_durability[0].committed_frames, 8);
        assert!(graph.segment_durability[0].uncommitted_tail.is_none());
        assert_eq!(
            graph
                .read_state(&first_commit)
                .unwrap()
                .unwrap()
                .blobs
                .len(),
            0
        );
        let after = graph.read_state(&second_commit).unwrap().unwrap();
        assert_eq!(after.blobs.len(), 1);
        assert_eq!(after.blobs[0].name.digest, blob);
        let prefix = index.prefix.as_ref().unwrap();
        assert!(prefix.head_matches && prefix.root_matches && prefix.type_runs_match);
        assert_eq!(prefix.graph_directory_matches, Some(true));
        let item = Item::first(&bytes[index.offset..]).unwrap().unwrap();
        let frame = item.frame().unwrap().unwrap();
        assert_eq!(
            head::read_argument(&mut frame.field(FrameField::FrameType), head::UNSIGNED),
            Some(close as u64)
        );
        let mut payload = head::read_bytes(&mut frame.field(FrameField::Payload)).unwrap();
        assert_eq!(
            head::read_argument(&mut payload, head::ARRAY),
            Some(if structural { 4 } else { 6 })
        );
        let covered = [
            FrameType::Terms,
            FrameType::Quads,
            FrameType::Commit,
            FrameType::Blob,
            FrameType::Summary,
            FrameType::StringIndex,
            FrameType::SourceIndex,
            FrameType::Commit,
        ];
        assert_eq!(
            head::read_argument(&mut payload, head::ARRAY),
            Some(covered.len() as u64)
        );
        for kind in covered {
            assert_eq!(head::read_argument(&mut payload, head::ARRAY), Some(2));
            assert_eq!(
                head::read_argument(&mut payload, head::UNSIGNED),
                Some(kind as u64)
            );
            assert_eq!(head::read_argument(&mut payload, head::UNSIGNED), Some(1));
        }

        for width in [1, bytes.len()] {
            let mut stream = Stream::new(ReadCapacity::default());
            let mut claims = Vec::new();
            for chunk in bytes.chunks(width) {
                stream
                    .feed(chunk, |event| {
                        if let Event::Fold(frame) = event {
                            let claim = match frame.frame_type {
                                Some(SUMMARY) => frame.findings.summary_claims[0],
                                Some(STRING_INDEX | SOURCE_INDEX) => frame.findings.index_claim,
                                _ => return,
                            };
                            claims.push((frame.frame_type, claim));
                        }
                    })
                    .unwrap();
            }
            assert_eq!(
                claims,
                [SUMMARY, STRING_INDEX, SOURCE_INDEX]
                    .map(|kind| (Some(kind), Some(SummaryClaim::Verified)))
            );
            assert_eq!(stream.sealed_end(), Some(bytes.len() as u64));
        }
    }
}

fn query_index_tail() -> (SegmentWriter<Vec<u8>>, [u8; 32], [u8; 32]) {
    use purrdf_gts::v2::{LiveLine, LiveTerm, TermTableBound, TypedValue, blob_declaration_key};

    let mut writer = writer(0)
        .with_term_table(TermTableBound::new(
            NonZeroUsize::new(16).unwrap(),
            NonZeroUsize::new(4096).unwrap(),
        ))
        .unwrap();
    let subject = writer.intern_term(&LiveTerm::Iri("urn:s")).unwrap();
    let predicate = writer.intern_term(&LiveTerm::Iri("urn:p")).unwrap();
    let object = writer
        .intern_term(&LiveTerm::Value(TypedValue::Unsigned(7)))
        .unwrap();
    writer
        .add_lines(&[LiveLine::Quad([subject, predicate, object], None)])
        .unwrap();
    let first_commit = writer.add_commit().unwrap();
    let bytes = b"another committed payload";
    let blob = writer.add_blob(bytes, None).unwrap();
    writer
        .add_summary(&SegmentSummary {
            first_frame: 1,
            frame_count: 1,
            value_range: Some(ValueRange {
                predicate: predicate.id(),
                ..range(SummaryBound::Unsigned(7), SummaryBound::Unsigned(7))
            }),
            membership: None,
        })
        .unwrap();
    writer
        .add_string_index(&StringIndex {
            target_position: 3,
            member: None,
            target_name: blob,
            target_length: bytes.len() as u64,
            law: SummaryLaw::Candidate,
            filter: UnitFilter::for_unit(bytes, 0).unwrap(),
        })
        .unwrap();
    writer
        .add_source_index(&SourceIndex {
            family: SourceIndexFamily::Binding,
            law: SummaryLaw::Candidate,
            first_frame: 3,
            frame_count: 1,
            groups: vec![PostingGroup {
                key: blob_declaration_key(&blob).to_vec(),
                position: 3,
                ordinals: vec![0],
            }],
        })
        .unwrap();
    (writer, first_commit, blob)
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
    let mut plain = SegmentWriter::new(Vec::new()).unwrap();
    plain.add_commit().unwrap();
    plain.add_summary(&covering(0, 1)).unwrap();
    assert!(plain.into_inner().starts_with(&FRAME_HEAD));
}

const CHECK_REGISTRY: NonZeroU64 = NonZeroU64::MIN.saturating_add(2);
const STRING_INDEX: u64 = 25;

/// An index over a repetitive unit keeps storage proportional to distinct keys.
#[test]
fn repeated_unit_keys_do_not_grow_key_storage() {
    let short = [0; 16];
    let long = vec![0; 65_536];
    let [short, long] = [short.as_slice(), long.as_slice()].map(|bytes| {
        let window = CurrentThreadWindow::open();
        let keys = purrdf_gts::v2::unit_keys(bytes).unwrap();
        let requested = window.close().requested_bytes;
        (keys, requested)
    });
    assert_eq!(short.0, [3_u64 << 48, 6_u64 << 48]);
    assert_eq!(long, short);
}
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
        let kind = FrameType::from_registry(frame.code, CHECK_REGISTRY).unwrap();
        bytes.extend([
            0xf4 + u8::from(kind.critical()),
            0xf4 + u8::from(kind.transparent()),
        ]);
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

/// Extract the known direct-storage frame of a fixture for a new chain.
fn fixture_frame(mut file: &[u8], kind: FrameType) -> Raw {
    let limits = cbor::Limits::default();
    while let Some(item) = Item::first(file).unwrap() {
        if let Some(frame) = item.frame().unwrap()
            && cbor::decode_deterministic(frame.field(FrameField::FrameType), limits).unwrap()
                == Value::from(kind as u64)
        {
            let content =
                cbor::decode_deterministic(frame.field(FrameField::Content), limits).unwrap();
            let body =
                cbor::decode_deterministic(frame.field(FrameField::Payload), limits).unwrap();
            return Raw {
                code: kind as u64,
                content,
                payload: body.as_bytes().unwrap().to_vec(),
                broken_link: false,
                bad_signatures: false,
            };
        }
        file = &file[item.bytes().len()..];
    }
    panic!("the fixture contains a {kind:?} frame");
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
        let file = chain(&[
            fixture_frame(FROZEN, FrameType::Terms),
            fixture_frame(FROZEN, FrameType::Quads),
            raw_summary(0, 1),
            second,
            malformed,
        ]);
        let mut stream = Stream::new(ReadCapacity::default());
        stream
            .feed(&file, |event| {
                assert!(
                    !matches!(event, Event::Fold(frame) if frame.position == 4),
                    "the healed summary is held until the declared end"
                );
            })
            .unwrap();
        let mut seen = None;
        stream
            .result_delta(true, &mut ResultCursor::default(), |change| {
                if let FrameFoldChange::Set(frame) = change
                    && frame.position == 4
                {
                    seen = Some((malformed_reason(frame.findings.content), frame.state));
                }
            })
            .unwrap();
        assert_eq!(seen, Some((finding, fold)));
        let mut limits = ReadLimits::default();
        limits.second_generation_nesting_depth = 16;
        let read = SummaryRead::read_forward(
            &file,
            NonZeroUsize::MIN,
            limits,
            purrdf_gts::v2::SignatureInputs::default(),
        )
        .unwrap();
        let evidence = read
            .summaries()
            .iter()
            .find(|summary| summary.position() == 3);
        if let Some(reason) = finding {
            assert_eq!(reason, MalformedReason::UnorderedOrRepeated);
            assert!(evidence.is_none());
        } else {
            let evidence = evidence.expect("the settled summary has reusable comparison evidence");
            assert_eq!(evidence.range_claim(), Some(SummaryClaim::Verified));
            let test = urn_p(SummaryBound::Unsigned(8), SummaryBound::Unsigned(9));
            let plan = evidence.select(&test).unwrap();
            assert_eq!((plan.kind, plan.first_frame, plan.exclude), (1, 1, false));
        }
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
    let [evidence] = graph.summaries() else {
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
        assert!(!whole(file).opaque);
    }
}

const SIGNED: &[u8] = include_bytes!("fixtures/v2/P5/segment-summary.signed.bin");

/// The plan the frozen vector states, as a plan.
fn plan_of(value: &json::Value) -> SummaryPlan {
    let list = value.as_array().unwrap();
    let identifier = |value: &json::Value| match value.as_array().unwrap().as_slice() {
        [tag, digest] if tag.as_u64() == Some(2) => {
            Some(purrdf_hash::hex::decode_32(digest.as_str().unwrap()).unwrap())
        }
        [tag] if tag.as_u64() == Some(1) => None,
        other => panic!("not an option: {other:?}"),
    };
    SummaryPlan {
        exclude: list[0].as_bool().unwrap(),
        first_frame: list[1].as_u64().unwrap(),
        frame_count: list[2].as_u64().unwrap(),
        kind: list[3].as_u64().unwrap(),
        summary_id: identifier(&list[4]),
        signer: identifier(&list[5]),
    }
}

/// Protects P7-78a on the frozen vector: a selection reuses the signature
/// results of the read. The unsigned file, an untrusted key and a touching
/// interval give the interval and no exclusion; a trusted signature with a
/// disjoint interval or an absent term excludes and names the signer; a
/// present term excludes nothing.
#[test]
fn selection_follows_the_frozen_plans() {
    let vector = json::read(include_str!("fixtures/v2/P5/segment-summary.json")).unwrap();
    let mut run = 0;
    for case in vector["cases"].as_array().unwrap() {
        let Some(selection) = case.get("selection") else {
            continue;
        };
        let file = match case["input_file"].as_str().unwrap() {
            "segment-summary.true.bin" => FROZEN,
            "segment-summary.signed.bin" => SIGNED,
            other => panic!("unlisted input {other}"),
        };
        let read_inputs = &case["read"];
        let held: Vec<([u8; 32], u64, Vec<u8>)> = read_inputs
            .get("held_keys")
            .and_then(json::Value::as_array)
            .map_or_default(|keys| {
                keys.iter()
                    .map(|key| {
                        let key = key.as_array().unwrap();
                        (
                            purrdf_hash::hex::decode_32(key[0].as_str().unwrap()).unwrap(),
                            key[1].as_u64().unwrap(),
                            purrdf_hash::hex::decode(key[2].as_str().unwrap()).unwrap(),
                        )
                    })
                    .collect()
            });
        let trusted: Vec<[u8; 32]> = read_inputs
            .get("trusted_keys")
            .and_then(json::Value::as_array)
            .map_or_default(|keys| {
                keys.iter()
                    .map(|key| purrdf_hash::hex::decode_32(key.as_str().unwrap()).unwrap())
                    .collect()
            });
        let inputs = || {
            purrdf_gts::v2::SignatureInputs::new(
                trusted.clone(),
                held.iter()
                    .map(|(key_id, algorithm, public_key)| purrdf_gts::v2::HeldKey {
                        key_id: *key_id,
                        algorithm: *algorithm,
                        public_key,
                    })
                    .collect(),
            )
        };
        let ReadGraph::Second(graph) =
            read_with_signature_inputs(file, ReadCapacity::default(), &inputs()).unwrap()
        else {
            panic!("a generation 2 file")
        };
        let [evidence] = graph.summaries() else {
            panic!("one admitted summary")
        };
        let test = selection["test"].as_array().unwrap();
        let label = case["label"].as_str().unwrap();
        let test = match selection["kind"].as_u64().unwrap() {
            1 => {
                let bound = |value: &json::Value| {
                    let value = value.as_array().unwrap();
                    assert_eq!(value[0].as_u64(), Some(2));
                    SummaryBound::Unsigned(value[1].as_u64().unwrap())
                };
                SummaryTest::Range {
                    predicate: test[0].as_str().unwrap(),
                    low: bound(&test[1]),
                    high: bound(&test[2]),
                }
            }
            _ => {
                assert_eq!(test[0].as_u64(), Some(1));
                SummaryTest::Term(TermKey::Iri(test[1].as_str().unwrap()))
            }
        };
        let expected = plan_of(&case["result"]["plan"]);
        assert_eq!(evidence.select(&test).unwrap(), expected, "{label}");
        let forward = |image| {
            SummaryRead::read_forward(image, NonZeroUsize::MIN, ReadLimits::default(), inputs())
                .unwrap()
        };
        let checked = forward(file);
        let [evidence] = checked.summaries() else {
            panic!("one admitted forward summary for {label}");
        };
        assert_eq!(evidence.select(&test).unwrap(), expected, "{label}");
        if label == "attested" {
            let truncated = forward(&file[..file.len() - 1]);
            assert!(truncated.summaries().is_empty(), "{label}");

            // A verified prefix cannot authorize exclusions for a file with
            // a noncurrent opener, even when the last segment is empty.
            for registry in [3, 4] {
                let mut tail = FRAME_HEAD;
                tail[3] = registry;
                let joined = [file, &tail].concat();
                let whole = graph_with_fixture_key(&joined, true, ReadCapacity::default());
                let [prefix] = whole.summaries() else {
                    panic!("prefix summary")
                };
                let checked = SummaryRead::read_forward(
                    &joined,
                    NonZeroUsize::MIN,
                    ReadLimits::default(),
                    inputs(),
                )
                .unwrap();
                if registry == 3 {
                    assert_eq!(prefix.select(&test).unwrap(), expected);
                    assert_eq!(checked.summaries()[0].select(&test).unwrap(), expected);
                } else {
                    assert_eq!(prefix.select(&test).unwrap(), SummaryPlan::FULL_SCAN);
                    assert!(checked.summaries().is_empty());
                }
            }
        }
        run += 1;
    }
    assert_eq!(run, 6, "the vector's six selections");
}

const HELD_KEY: &str = "961bae3296f3734a1304f13b5ff19ae21d546f71288bc9bbcbadf71b98db6300";

/// The signed file read with its key trusted, or with no key at all, using
/// the key the frozen vector names.
fn signed_graph(trusted: bool) -> purrdf_gts::v2::RdfGraph<'static> {
    graph_with_fixture_key(SIGNED, trusted, ReadCapacity::default())
}

fn graph_with_fixture_key(
    file: &[u8],
    trusted: bool,
    capacity: ReadCapacity,
) -> purrdf_gts::v2::RdfGraph<'_> {
    let vector = json::read(include_str!("fixtures/v2/P5/segment-summary.json")).unwrap();
    let case = vector["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["label"].as_str() == Some("attested"))
        .unwrap();
    let key = &case["read"]["held_keys"].as_array().unwrap()[0];
    let public = purrdf_hash::hex::decode(key[2].as_str().unwrap()).unwrap();
    let key_id = purrdf_hash::hex::decode_32(HELD_KEY).unwrap();
    let inputs = purrdf_gts::v2::SignatureInputs::new(
        if trusted { vec![key_id] } else { vec![] },
        vec![purrdf_gts::v2::HeldKey {
            key_id,
            algorithm: 2,
            public_key: &public,
        }],
    );
    let ReadGraph::Second(graph) = read_with_signature_inputs(file, capacity, &inputs).unwrap()
    else {
        panic!("a generation 2 file")
    };
    graph
}

fn urn_p(low: SummaryBound, high: SummaryBound) -> SummaryTest<'static> {
    SummaryTest::Range {
        predicate: "urn:p",
        low,
        high,
    }
}

/// Protects P7-78a: a test that is malformed, of an unsupported or
/// incomparable kind, about another predicate, about a blank node of another
/// segment, or against an identifier the read does not hold is a full scan,
/// each beside the neighbouring test that excludes or returns the interval.
#[test]
fn inapplicable_inputs_stay_on_a_full_scan() {
    let graph = signed_graph(true);
    let summary = &graph.summaries()[0];
    let id = summary.identifier().unwrap();
    let segment = summary.segment();
    let exclude = graph
        .select_summary(
            segment,
            &id,
            &urn_p(SummaryBound::Unsigned(8), SummaryBound::Unsigned(9)),
        )
        .unwrap();
    assert!(exclude.exclude);
    assert_eq!(
        (exclude.first_frame, exclude.frame_count, exclude.kind),
        (1, 1, 1)
    );
    assert_eq!(
        exclude.signer,
        Some(purrdf_hash::hex::decode_32(HELD_KEY).unwrap())
    );
    for test in [
        // A pair of two kinds does not compare.
        urn_p(SummaryBound::Unsigned(8), SummaryBound::Integer(9)),
        // An integer test against an unsigned range is another datatype.
        urn_p(SummaryBound::Integer(8), SummaryBound::Integer(9)),
        urn_p(SummaryBound::Boolean(false), SummaryBound::Boolean(true)),
        // The endpoints are not ordered.
        urn_p(SummaryBound::Unsigned(9), SummaryBound::Unsigned(8)),
        SummaryTest::Range {
            predicate: "urn:other",
            low: SummaryBound::Unsigned(8),
            high: SummaryBound::Unsigned(9),
        },
        SummaryTest::Blank {
            segment: segment + 1,
            label: b"b",
        },
        SummaryTest::Term(TermKey::Blank(b"b")),
    ] {
        assert_eq!(
            graph.select_summary(segment, &id, &test).unwrap(),
            SummaryPlan::FULL_SCAN
        );
    }
    // The blank node of this segment is a membership test of the summary.
    let own = graph
        .select_summary(
            segment,
            &id,
            &SummaryTest::Blank {
                segment,
                label: b"b",
            },
        )
        .unwrap();
    assert_eq!((own.kind, own.first_frame, own.frame_count), (2, 1, 1));
    // An identifier of other bytes is stale.
    assert_eq!(
        graph
            .select_summary(
                segment,
                &[0; 32],
                &urn_p(SummaryBound::Unsigned(8), SummaryBound::Unsigned(9)),
            )
            .unwrap(),
        SummaryPlan::FULL_SCAN
    );
}

/// Protects P7-78a: a summary the comparison contradicted is never used, and
/// the neighbouring true summary is.
#[test]
fn a_contradicted_summary_selects_nothing() {
    let test = urn_p(SummaryBound::Unsigned(8), SummaryBound::Unsigned(9));
    for (file, expected) in [(FROZEN, true), (FALSE_RANGE, false)] {
        let ReadGraph::Second(graph) = read(file, ReadCapacity::default()).unwrap() else {
            panic!("a generation 2 file")
        };
        let summary = &graph.summaries()[0];
        let id = summary.identifier().unwrap();
        let plan = graph.select_summary(summary.segment(), &id, &test).unwrap();
        assert_eq!(plan != SummaryPlan::FULL_SCAN, expected);
        assert!(!plan.exclude, "an unsigned summary excludes nothing");
    }
}

/// P5-23c and P7-78a: holding several compressed summaries does not retain
/// their decoded filters. Both present and absent terms remain selectable.
#[test]
fn compressed_summary_filters_are_decoded_only_for_a_probe() {
    use purrdf_gts::cose::{SigningKeyRef, composite};
    use purrdf_gts::v2::{
        CompositeSigning, FrameCompression, HeldKey, LiveLine, LiveTerm, SignatureInputs,
        StoredState, TermTableBound,
    };

    let signer = composite::SigningKey::from_bytes(&[42; 64]).unwrap();
    let [small, large] = [1 << 13, 1 << 18].map(|bits| {
        let mut writer = writer(0)
            .compressed(FrameCompression::level(3).unwrap())
            .with_term_table(TermTableBound::new(
                NonZeroUsize::new(16).unwrap(),
                NonZeroUsize::new(4096).unwrap(),
            ))
            .unwrap();
        let terms = ["urn:s", "urn:p", "urn:o"];
        let row = terms.map(|term| writer.intern_term(&LiveTerm::Iri(term)).unwrap());
        writer.add_lines(&[LiveLine::Quad(row, None)]).unwrap();
        let mut filter = MembershipFilter::new(bits, 4, [0; 8]).unwrap();
        for term in terms {
            filter.insert(&TermKey::Iri(term).digest());
        }
        writer
            .add_summary(&SegmentSummary {
                first_frame: 1,
                frame_count: 1,
                value_range: None,
                membership: Some(Membership {
                    law: SummaryLaw::ExclusionAttested,
                    filter,
                }),
            })
            .unwrap();
        writer
            .add_signed_commit_with_mode(
                &[SigningKeyRef::Composite(&signer)],
                CompositeSigning::Deterministic,
            )
            .unwrap();
        let segment = writer.into_inner();
        [segment.as_slice(), segment.as_slice()].concat()
    });
    let ReadGraph::Second(untrusted) = read(&small, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file");
    };
    let key_id = untrusted.signatures[0].checks[0].key_id;
    let public = signer.verifying_key().to_bytes();
    let inputs = || {
        SignatureInputs::new(
            vec![key_id],
            vec![HeldKey {
                key_id,
                algorithm: 2,
                public_key: &public,
            }],
        )
    };
    let [small_retained, large_retained] = [&small, &large].map(|file| {
        let window = CurrentThreadWindow::open();
        let ReadGraph::Second(graph) =
            read_with_signature_inputs(file, ReadCapacity::default(), &inputs()).unwrap()
        else {
            panic!("a generation 2 file");
        };
        let retained = window.close().retained_bytes;
        let summaries = graph
            .frame_wire
            .iter()
            .filter(|frame| frame.frame_type == Some(SUMMARY));
        assert!(
            summaries
                .map(|frame| frame.stored)
                .eq([Some(StoredState::Matches); 2])
        );
        assert_eq!(graph.summaries().len(), 2);
        for summary in graph.summaries() {
            assert_eq!(summary.membership_claim(), Some(SummaryClaim::Verified));
            let present = summary
                .select(&SummaryTest::Term(TermKey::Iri("urn:s")))
                .unwrap();
            let absent = summary
                .select(&SummaryTest::Term(TermKey::Iri("urn:z")))
                .unwrap();
            assert_eq!((present.kind, present.exclude), (2, false));
            assert_eq!(
                (absent.kind, absent.exclude, absent.signer),
                (2, true, Some(key_id))
            );
        }
        retained
    });
    assert!(
        large_retained <= small_retained + 4096,
        "decoded filters increased retention from {small_retained} to {large_retained} bytes"
    );
    let forward = SummaryRead::read_forward(
        &large,
        NonZeroUsize::new(11).unwrap(),
        ReadLimits::default(),
        inputs(),
    )
    .unwrap();
    assert_eq!(forward.summaries().len(), 2);
    for summary in forward.summaries() {
        let test = SummaryTest::Term(TermKey::Iri("urn:z"));
        let plan = summary.select(&test).unwrap();
        assert!(plan.exclude);
        assert_eq!(plan.signer, Some(key_id));
    }
}

/// Protects P7-78a scope and key reuse when equal summary identifiers appear
/// in two segments, including a capacity refusal after a verified summary.
#[test]
fn summary_selection_binds_the_segment_and_completed_read() {
    let test = urn_p(SummaryBound::Unsigned(8), SummaryBound::Unsigned(9));
    let file = [SIGNED, FROZEN].concat();
    let mut trusted = graph_with_fixture_key(&file, true, ReadCapacity::default());
    let mut untrusted = graph_with_fixture_key(&file, false, ReadCapacity::default());
    let [attested, unsigned] = trusted.summaries() else {
        panic!("each fixture contributes one summary");
    };
    let attested_segment = attested.segment();
    let unsigned_segment = unsigned.segment();
    assert_ne!(attested_segment, unsigned_segment);
    let id = attested.identifier().unwrap();
    assert_eq!(unsigned.identifier(), Some(id));
    let unsigned_plan = trusted
        .select_summary(unsigned_segment, &id, &test)
        .unwrap();
    assert_eq!(unsigned_plan.summary_id, Some(id));
    assert!(!unsigned_plan.exclude);
    assert_eq!(
        trusted
            .select_summary(unsigned_segment + 1, &id, &test)
            .unwrap(),
        SummaryPlan::FULL_SCAN
    );
    // Published signature diagnostics are mutable. Selection uses the trust
    // established by the read even if a caller moves those diagnostics.
    core::mem::swap(&mut trusted.signatures, &mut untrusted.signatures);
    let excluded = trusted
        .select_summary(attested_segment, &id, &test)
        .unwrap();
    let kept = untrusted
        .select_summary(attested_segment, &id, &test)
        .unwrap();
    assert!(excluded.exclude && !kept.exclude);

    let mut tail = SegmentWriter::new(Vec::new()).unwrap();
    tail.add_blob(&vec![17; file.len() + 1], None).unwrap();
    let extended = [file.as_slice(), &tail.into_inner()].concat();
    let mut capacity = ReadCapacity::default();
    capacity.payload.decoded_bytes_per_read = file.len() as u64;
    let incomplete = graph_with_fixture_key(&extended, true, capacity);
    assert!(
        incomplete
            .summaries()
            .iter()
            .any(|summary| summary.range_claim() == Some(SummaryClaim::Verified))
    );
    assert_eq!(
        incomplete
            .select_summary(attested_segment, &id, &test)
            .unwrap(),
        SummaryPlan::FULL_SCAN
    );
}

fn encoded_findings(record: &[u8]) -> Value {
    let mut fields = cbor::decode_deterministic(record, cbor::Limits::default())
        .unwrap()
        .into_array()
        .expect("the frame record is a CBOR array");
    assert_eq!(fields.len(), 11, "the P7 frame record");
    fields.pop().unwrap()
}

/// The comparison outcomes and P7 findings for the summary of a forward read.
fn forward_claims(file: &[u8]) -> ([Option<SummaryClaim>; 2], Value) {
    let mut stream = Stream::new(ReadCapacity::default());
    let mut claims = Vec::new();
    stream
        .feed(file, |event| {
            if let Event::Fold(frame) = event
                && frame.frame_type == Some(SUMMARY)
            {
                let mut record = Vec::new();
                frame.write_read_result(None, &[], &mut record).unwrap();
                claims.push((frame.findings.summary_claims, encoded_findings(&record)));
            }
        })
        .unwrap();
    assert_eq!(claims.len(), 1, "one summary folds");
    claims.pop().unwrap()
}

/// Protects P5-23c under the forward read: the comparison gives the outcomes
/// the whole read gives on the frozen vectors, so a false range and a false
/// filter are contradicted and a damaged covered row is left unverified.
#[test]
fn the_forward_read_compares_as_the_whole_read_does() {
    let sealed = chain(&[
        fixture_frame(FROZEN, FrameType::Terms),
        fixture_frame(FROZEN, FrameType::Quads),
        fixture_frame(
            include_bytes!("fixtures/v2/P8/p8-seal-kat.bin"),
            FrameType::Sealed,
        ),
        fixture_frame(FROZEN, FrameType::Summary),
    ]);
    assert_eq!(
        compared(&sealed),
        (
            Some(SummaryClaim::Unverified),
            Some(SummaryClaim::Unverified),
            Vec::new()
        )
    );
    for file in [FROZEN, FALSE_RANGE, FALSE_MEMBERSHIP, UNVERIFIED, &sealed] {
        let (range, membership, _) = compared(file);
        let (forward, findings) = forward_claims(file);
        assert_eq!(forward, [range, membership]);
        let ReadGraph::Second(graph) = read(file, ReadCapacity::default()).unwrap() else {
            panic!("expected a generation 2 read");
        };
        let summary = graph.summaries().first().unwrap();
        let mut whole = Vec::new();
        graph
            .write_frame_read_result(
                summary.segment(),
                (summary.position() + 1) as usize,
                &mut whole,
            )
            .unwrap();
        assert_eq!(findings, encoded_findings(&whole));
    }
}

#[test]
fn summary_range_checks_the_rows_own_definition() {
    use purrdf_gts::v2::{LiveLine, LiveTerm, TermTableBound, TypedValue};

    let mut writer = writer(0)
        .with_term_table(TermTableBound::new(
            NonZeroUsize::new(16).unwrap(),
            NonZeroUsize::new(4096).unwrap(),
        ))
        .unwrap();
    let subject = writer.intern_term(&LiveTerm::Iri("urn:s")).unwrap();
    let predicate = writer.intern_term(&LiveTerm::Iri("urn:p")).unwrap();
    let datatype = writer
        .intern_term(&LiveTerm::Iri(XSD_NON_NEGATIVE_INTEGER))
        .unwrap();
    let inline = writer
        .intern_term(&LiveTerm::Value(TypedValue::Unsigned(7)))
        .unwrap();
    let lexical = writer
        .intern_term(&LiveTerm::Typed {
            lexical: "7",
            datatype,
        })
        .unwrap();
    for object in [inline, lexical] {
        writer
            .add_lines(&[LiveLine::Quad([subject, predicate, object], None)])
            .unwrap();
    }
    for first_frame in [1, 2] {
        writer
            .add_summary(&SegmentSummary {
                first_frame,
                frame_count: 1,
                value_range: Some(ValueRange {
                    predicate: predicate.id(),
                    ..range(SummaryBound::Unsigned(7), SummaryBound::Unsigned(7))
                }),
                membership: None,
            })
            .unwrap();
    }
    let mut key = vec![0; 17];
    key[0] = 2;
    key[16] = 7;
    writer
        .add_source_index(&SourceIndex {
            family: SourceIndexFamily::TypedValue,
            law: SummaryLaw::Candidate,
            first_frame: 0,
            frame_count: 1,
            groups: vec![PostingGroup {
                key,
                position: 0,
                ordinals: vec![inline.id() - subject.id()],
            }],
        })
        .unwrap();
    let file = writer.into_inner();
    assert_eq!(source_findings(&file), [(6, false, FrameFold::NotContent)]);
    assert_eq!(
        source_claims_forward(&file, file.len()),
        [(6, Some(SummaryClaim::Verified))]
    );
    let expected = [
        Some(SummaryClaim::Verified),
        Some(SummaryClaim::Contradicted),
    ];
    let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
        panic!("expected a generation 2 read");
    };
    assert!(
        graph
            .summaries()
            .iter()
            .map(purrdf_gts::v2::SummaryEvidence::range_claim)
            .eq(expected)
    );
    let mut forward = Vec::new();
    Stream::new(ReadCapacity::default())
        .feed(&file, |event| {
            if let Event::Fold(frame) = event
                && frame.frame_type == Some(SUMMARY)
            {
                forward.push(frame.findings.summary_claims[0]);
            }
        })
        .unwrap();
    assert_eq!(forward, expected);
}

#[test]
fn a_range_operand_outside_its_wire_kind_requires_a_full_scan() {
    use purrdf_gts::v2::{LiveLine, LiveTerm, TermTableBound, TypedValue};

    for (value, bound, invalid) in [
        (
            TypedValue::Integer(7),
            SummaryBound::Integer(7),
            SummaryBound::Integer(i128::MAX),
        ),
        (
            TypedValue::Time {
                seconds: 0,
                nanoseconds: 0,
            },
            SummaryBound::Time {
                seconds: 0,
                nanoseconds: 0,
            },
            SummaryBound::Time {
                seconds: 0,
                nanoseconds: 1_000_000_000,
            },
        ),
    ] {
        let mut writer = writer(0)
            .with_term_table(TermTableBound::new(
                NonZeroUsize::new(16).unwrap(),
                NonZeroUsize::new(4096).unwrap(),
            ))
            .unwrap();
        let subject = writer.intern_term(&LiveTerm::Iri("urn:s")).unwrap();
        let predicate = writer.intern_term(&LiveTerm::Iri("urn:p")).unwrap();
        let object = writer.intern_term(&LiveTerm::Value(value)).unwrap();
        writer
            .add_lines(&[LiveLine::Quad([subject, predicate, object], None)])
            .unwrap();
        let identifier = writer
            .add_summary(&SegmentSummary {
                first_frame: 1,
                frame_count: 1,
                value_range: Some(ValueRange {
                    predicate: predicate.id(),
                    ..range(bound, bound)
                }),
                membership: None,
            })
            .unwrap();
        let file = writer.into_inner();
        let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
            panic!("expected a generation 2 read");
        };
        assert_eq!(
            graph
                .select_summary(0, &identifier, &urn_p(bound, bound))
                .unwrap()
                .summary_id,
            Some(identifier)
        );
        assert_eq!(
            graph
                .select_summary(0, &identifier, &urn_p(invalid, invalid))
                .unwrap(),
            SummaryPlan::FULL_SCAN
        );
    }
}

const TEXT: &[u8] = b"the quick brown fox jumps over the lazy dog";

/// Both content indexes describe the actual occurrence in the compressed,
/// signed segment. Closing verifies and its parity restores the original bytes.
#[test]
fn the_indexed_blob_writer_composes_compression_signing_and_recovery() {
    use purrdf_gts::cose::{SigningKeyRef, composite};
    use purrdf_gts::v2::{
        BindingSourceProbe, BindingSourceRead, BlobIndex, BlobIndexes, BlobSegmentOptions,
        CompositeSigning, FrameCompression, HeldKey, SignatureInputs, SourceDecision, StoredState,
        write_indexed_blob_segment,
    };

    let bytes = TEXT.repeat(256);
    let signer = composite::SigningKey::from_bytes(&[42; 64]).unwrap();
    let signers = [SigningKeyRef::Composite(&signer)];
    let emit = |indexes| {
        write_indexed_blob_segment(
            &bytes,
            Vec::new(),
            BlobSegmentOptions {
                media_type: Some("text/plain"),
                compression: Some(FrameCompression::level(3).unwrap()),
                indexes,
                law: SummaryLaw::ExclusionAttested,
                signers: &signers,
                signing: CompositeSigning::Deterministic,
                parity: true,
            },
        )
        .unwrap()
    };
    let file = emit(BlobIndexes::AllApplicable);
    let pair = [BlobIndex::Declaration, BlobIndex::Substring];
    assert_eq!(file, emit(BlobIndexes::Explicit(&pair)));

    let ReadGraph::Second(untrusted) = read(&file, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file");
    };
    let key_id = untrusted.signatures[0].checks[0].key_id;
    let public = signer.verifying_key().to_bytes();
    let signatures = || {
        SignatureInputs::new(
            vec![key_id],
            vec![HeldKey {
                key_id,
                algorithm: 2,
                public_key: &public,
            }],
        )
    };
    let inputs = signatures();
    let ReadGraph::Second(graph) =
        read_with_signature_inputs(&file, ReadCapacity::default(), &inputs).unwrap()
    else {
        panic!("a generation 2 file");
    };
    let [blob] = graph.blobs.as_slice() else {
        panic!("one verified blob");
    };
    assert_eq!(blob.media_type.as_deref(), Some("text/plain"));
    assert_eq!(blob.bytes.as_ref(), bytes);
    let bindings =
        BindingSourceRead::read(&file, ReadLimits::default(), &inputs, None, b"example").unwrap();
    let binding = bindings.indexes(b"example").next().unwrap();
    let plan = bindings
        .select(
            binding,
            b"example",
            BindingSourceProbe::Declaration(&blob.name.digest),
            u64::MAX,
            1,
        )
        .unwrap();
    assert_eq!(plan.decision, SourceDecision::Restrict);
    assert_eq!(plan.locations, [[0, 0]]);
    let payload = graph
        .frame_wire
        .iter()
        .find(|frame| frame.frame_type == Some(FrameType::Blob as u64))
        .unwrap();
    assert_eq!(payload.stored, Some(StoredState::Matches));
    assert!(payload.payload_length < bytes.len() as u64);
    let indexes: Vec<_> = graph
        .frame_wire
        .iter()
        .filter(|frame| matches!(frame.frame_type, Some(25 | 26)))
        .collect();
    assert!(
        indexes
            .iter()
            .map(|frame| frame.frame_type)
            .eq([Some(25), Some(26)])
    );
    for frame in indexes {
        let item = Item::first(&file[frame.offset..]).unwrap().unwrap();
        let wire = item.frame().unwrap().unwrap();
        assert_eq!(wire.field(FrameField::Storage), &[0x81, 1]);
        assert_eq!(
            graph
                .frame_content_findings(frame.segment, frame.position)
                .unwrap()
                .count(),
            0
        );
    }
    let check = &graph.signatures[0].checks[0];
    assert!(check.authenticated && check.coverage_first == 0 && check.coverage_end >= 3);
    let [index] = graph.index_checks.as_slice() else {
        panic!("one closing index");
    };
    assert!(graph.frame_wire.iter().any(|frame| {
        frame.offset == index.offset && frame.frame_type == Some(FrameType::StructuralIndex as u64)
    }));
    let prefix = index.prefix.as_ref().unwrap();
    assert!(prefix.head_matches && prefix.root_matches && prefix.type_runs_match);
    assert_eq!(graph.index_storage_findings, []);

    let mut claims = Vec::new();
    Stream::new(ReadCapacity::default())
        .feed(&file, |event| {
            if let Event::Fold(frame) = event
                && matches!(frame.frame_type, Some(25 | 26))
            {
                claims.push(frame.findings.index_claim);
            }
        })
        .unwrap();
    assert_eq!(claims, [Some(SummaryClaim::Verified); 2]);

    let item = Item::first(&file[payload.offset..]).unwrap().unwrap();
    let frame = item.frame().unwrap().unwrap();
    let stored = frame.field(FrameField::Payload);
    let last = stored.as_ptr().addr() - file.as_ptr().addr() + stored.len() - 1;
    let mut damaged = file.clone();
    damaged[last] ^= 1;
    let ReadGraph::Second(repaired) = read(&damaged, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file");
    };
    assert_eq!(repaired.repaired.as_deref(), Some(file.as_slice()));

    let at = offset_of_frame(&file, SOURCE_INDEX);
    let item = Item::first(&file[at..]).unwrap().unwrap();
    let frame = item.frame().unwrap().unwrap();
    let forward_plan = |image: &[u8]| {
        let forward = BindingSourceRead::read_forward(
            image,
            NonZeroUsize::MIN,
            ReadLimits::default(),
            signatures(),
            None,
            b"example",
        )
        .unwrap();
        forward
            .select(
                binding,
                b"example",
                BindingSourceProbe::Declaration(&blob.name.digest),
                u64::MAX,
                1,
            )
            .unwrap()
    };
    assert_eq!(forward_plan(&file), plan);
    for (field, expected) in [
        (FrameField::Payload, SourceDecision::Scan),
        (FrameField::Identifier, SourceDecision::Restrict),
    ] {
        // Forward access can heal the link through the next frame and
        // verifies posting bytes as received.
        let encoded = frame.field(field);
        let last = encoded.as_ptr().addr() - file.as_ptr().addr() + encoded.len() - 1;
        let mut damaged_index = file.clone();
        damaged_index[last] ^= 1;
        let selected = forward_plan(&damaged_index);
        assert_eq!(selected.decision, expected);
        if expected == SourceDecision::Restrict {
            assert_eq!(selected, plan);
        }
    }
}

/// Metadata may precede a compressed pack. Its returned ordinary position
/// and each member's ordinal name the exact unit in both content index types.
#[test]
fn a_compressed_pack_keeps_its_group_metadata_and_verifies_both_index_types() {
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
    use purrdf_gts::cose::{SigningKeyRef, composite};
    use purrdf_gts::v2::{
        CompositeSigning, FrameCompression, HeldKey, Line, LiveLine, LiveTerm, PackMember,
        ReadLimits, SignatureInputs, SubstringCoverage, SubstringDecision, Term, TermTableBound,
        ValueName, WholeSubstringRead, blob_declaration_key,
    };

    let mut writer = writer(0)
        .compressed(FrameCompression::level(3).unwrap())
        .with_term_table(TermTableBound::new(
            NonZeroUsize::new(16).unwrap(),
            NonZeroUsize::new(4096).unwrap(),
        ))
        .unwrap();
    let metadata = [
        "https://example.org/logs/group",
        "https://example.org/logs/service",
        "https://example.org/services/example",
    ];
    let [subject, predicate, object] =
        metadata.map(|iri| writer.intern_term(&LiveTerm::Iri(iri)).unwrap());
    writer
        .add_lines(&[LiveLine::Quad([subject, predicate, object], None)])
        .unwrap();

    let units = [
        b"service started\n".repeat(128),
        b"service stopped\n".repeat(128),
    ];
    let members = units.each_ref().map(|bytes| PackMember::Blob {
        bytes,
        media_type: Some("text/plain"),
    });
    let member_bytes: usize = units.iter().map(Vec::len).sum();
    let pack = writer
        .add_pack(&members, NonZeroUsize::new(member_bytes).unwrap())
        .unwrap();
    let mut groups = Vec::new();
    for (member, (digest, bytes)) in pack.members.iter().zip(&units).enumerate() {
        let member = member as u64;
        writer
            .add_string_index(&StringIndex {
                target_position: pack.position,
                member: Some(member),
                target_name: *digest,
                target_length: bytes.len() as u64,
                law: SummaryLaw::ExclusionAttested,
                filter: UnitFilter::for_unit(bytes, 0).unwrap(),
            })
            .unwrap();
        groups.push(PostingGroup {
            key: blob_declaration_key(digest).to_vec(),
            position: pack.position,
            ordinals: vec![member],
        });
    }
    groups.sort_unstable_by(|left, right| left.key.cmp(&right.key));
    writer
        .add_source_index(&SourceIndex {
            family: SourceIndexFamily::Binding,
            law: SummaryLaw::Candidate,
            first_frame: pack.position,
            frame_count: 1,
            groups,
        })
        .unwrap();
    let signer = composite::SigningKey::from_bytes(&[57; 64]).unwrap();
    writer
        .add_signed_commit_with_mode(
            &[SigningKeyRef::Composite(&signer)],
            CompositeSigning::Deterministic,
        )
        .unwrap();
    writer
        .close_indexed(Limit::new(0), &mut LabellingCapacity::new(0, 0))
        .unwrap();
    let file = writer.into_inner();

    let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file");
    };
    let [Line::Quad(terms, None)] = graph.rdf.lines().collect::<Vec<_>>()[..] else {
        panic!("one group statement");
    };
    assert!(terms.into_iter().zip(metadata).all(|(term, iri)| {
        matches!(graph.rdf.term(term), Some(Term::Iri(text)) if text == iri)
    }));
    let frame = graph
        .frame_wire
        .iter()
        .find(|frame| frame.frame_type == Some(FrameType::Pack as u64))
        .unwrap();
    assert_eq!(frame.offset as u64, pack.offset);
    assert!(frame.payload_length < member_bytes as u64);
    let [closing] = graph.index_checks.as_slice() else {
        panic!("one structural closing index");
    };
    let prefix = closing.prefix.as_ref().unwrap();
    assert_eq!(prefix.pack_members_match, Some(true));
    assert!(
        graph
            .blobs
            .iter()
            .map(|blob| blob.bytes.as_ref())
            .eq(units.iter().map(Vec::as_slice))
    );
    for frame in graph
        .frame_wire
        .iter()
        .filter(|frame| matches!(frame.frame_type, Some(STRING_INDEX | SOURCE_INDEX)))
    {
        assert_eq!(
            graph
                .frame_content_findings(frame.segment, frame.position)
                .unwrap()
                .count(),
            0
        );
    }
    let mut claims = Vec::new();
    Stream::new(ReadCapacity::default())
        .feed(&file, |event| {
            if let Event::Fold(frame) = event
                && matches!(frame.frame_type, Some(STRING_INDEX | SOURCE_INDEX))
            {
                claims.push((frame.frame_type, frame.findings.index_claim));
            }
        })
        .unwrap();
    assert_eq!(
        claims,
        [
            (Some(STRING_INDEX), Some(SummaryClaim::Verified)),
            (Some(STRING_INDEX), Some(SummaryClaim::Verified)),
            (Some(SOURCE_INDEX), Some(SummaryClaim::Verified)),
        ]
    );

    let key_id = graph.signatures[0].checks[0].key_id;
    let public = signer.verifying_key().to_bytes();
    let trust = SignatureInputs::new(
        vec![key_id],
        vec![HeldKey {
            key_id,
            algorithm: 2,
            public_key: &public,
        }],
    );
    let audience = b"logs";
    let checked = WholeSubstringRead::read(&file, ReadLimits::default(), &trust, audience).unwrap();
    let [started, stopped] = checked.occurrences(audience).collect::<Vec<_>>()[..] else {
        panic!("two verified clear members");
    };
    for (member, (target, bytes)) in [started, stopped].iter().zip(&units).enumerate() {
        assert_eq!(target.position, pack.position);
        assert_eq!(target.member, Some(member as u64));
        assert_eq!(target.name, ValueName::of(bytes));
    }
    let excluded = checked
        .search(started, audience, b"stopped", 5, |_| unreachable!())
        .unwrap();
    assert_eq!(excluded.plan.decision, SubstringDecision::Exclude);
    assert_eq!(excluded.plan.signer, Some(key_id));
    assert_eq!(excluded.coverage, SubstringCoverage::Excluded);
    let mut offsets = Vec::new();
    let found = checked
        .search(stopped, audience, b"stopped", 5, |offset| {
            offsets.push(offset);
        })
        .unwrap();
    assert_eq!(found.plan.decision, SubstringDecision::Possible);
    assert!(offsets.iter().copied().eq((0..128).map(|n| 16 * n + 8)));

    let forward = WholeSubstringRead::read_forward(
        &file,
        NonZeroUsize::new(37).unwrap(),
        ReadLimits::default(),
        trust,
        audience,
    )
    .unwrap();
    assert!(forward.occurrences(audience).eq([started, stopped]));
    assert_eq!(
        forward
            .search(started, audience, b"stopped", 5, |_| unreachable!())
            .unwrap(),
        excluded,
    );
    let mut forward_offsets = Vec::new();
    assert_eq!(
        forward
            .search(stopped, audience, b"stopped", 5, |at| forward_offsets
                .push(at))
            .unwrap(),
        found,
    );
    assert_eq!(forward_offsets, offsets);
    assert_eq!(
        forward
            .search(started, audience, b"stopped", 4, |_| unreachable!())
            .unwrap()
            .coverage,
        SubstringCoverage::Scanned {
            body_bytes: started.name.length
        },
    );
    let torn = WholeSubstringRead::read_forward(
        &file[..file.len() - 1],
        NonZeroUsize::new(37).unwrap(),
        ReadLimits::default(),
        SignatureInputs::default(),
        audience,
    )
    .unwrap();
    assert_eq!(torn.occurrences(audience).count(), 0);
}

/// A repeated index request fails before the opener. Selecting it once writes
/// just that content index, and the empty signer and parity choices stay in effect.
#[test]
fn the_indexed_blob_writer_rejects_duplicate_selection_before_writing() {
    use purrdf_gts::v2::{
        BlobIndex, BlobIndexes, BlobSegmentOptions, CompositeSigning, write_indexed_blob_segment,
    };

    let options = |indexes| BlobSegmentOptions {
        media_type: None,
        compression: None,
        indexes,
        law: SummaryLaw::Candidate,
        signers: &[],
        signing: CompositeSigning::Deterministic,
        parity: false,
    };
    let mut file = Vec::new();
    assert!(matches!(
        write_indexed_blob_segment(
            TEXT,
            &mut file,
            options(BlobIndexes::Explicit(&[BlobIndex::Substring; 2])),
        ),
        Err(SegmentWriteError::DuplicateBlobIndex(BlobIndex::Substring))
    ));
    assert_eq!(file, [] as [u8; 0]);
    write_indexed_blob_segment(
        TEXT,
        &mut file,
        options(BlobIndexes::Explicit(&[BlobIndex::Substring])),
    )
    .unwrap();
    let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file");
    };
    assert!(graph.frame_wire.iter().map(|frame| frame.frame_type).eq([
        Some(FrameType::Blob as u64),
        Some(FrameType::StringIndex as u64),
        Some(FrameType::Commit as u64),
        Some(FrameType::StructuralIndex as u64),
    ]));
    assert!(graph.signatures.is_empty());
}

/// The whole read's findings and the forward read's claim for the one string
/// index of a segment with the blob `TEXT` at position 0 and a commit at
/// position 1, whose binding and filter the arguments set.
fn string_index_judged(
    length: u64,
    filter_of: &[u8],
    target: u64,
) -> (Vec<FrameRecordFinding>, Option<SummaryClaim>) {
    let mut writer = SegmentWriter::new_structural_indexed(Vec::new()).unwrap();
    let name = writer.add_blob(TEXT, None).unwrap();
    writer.add_commit().unwrap();
    writer
        .add_string_index(&StringIndex {
            target_position: target,
            member: None,
            target_name: name,
            target_length: length,
            law: SummaryLaw::Candidate,
            filter: UnitFilter::for_unit(filter_of, 7).unwrap(),
        })
        .unwrap();
    let file = writer.into_inner();
    let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file")
    };
    let wire = graph
        .frame_wire
        .iter()
        .find(|wire| wire.frame_type == Some(STRING_INDEX))
        .unwrap();
    let findings = graph
        .frame_content_findings(wire.segment, wire.position)
        .unwrap()
        .collect();
    let mut stream = Stream::new(ReadCapacity::default());
    let mut claims = Vec::new();
    stream
        .feed(&file, |event| {
            if let Event::Fold(frame) = event
                && frame.frame_type == Some(STRING_INDEX)
            {
                claims.push(frame.findings.index_claim);
            }
        })
        .unwrap();
    let [claim] = claims.as_slice() else {
        panic!("one string index folds")
    };
    (findings, *claim)
}

/// Protects P5-23f at R19 in both reads: a string index whose filter lacks a
/// key of the unit it names, or whose binding is false, is one `string_index`
/// finding (contradicted forward); the neighbouring index built from the unit
/// and bound to it has none (verified forward).
#[test]
fn a_string_index_is_compared_with_the_unit_it_names() {
    let length = TEXT.len() as u64;
    assert_eq!(
        string_index_judged(length, TEXT, 0),
        (vec![], Some(SummaryClaim::Verified))
    );
    let refused = (
        vec![FrameRecordFinding::StringIndex],
        Some(SummaryClaim::Contradicted),
    );
    assert_eq!(
        string_index_judged(length, b"unrelated bytes entirely 0123456789", 0),
        refused
    );
    assert_eq!(string_index_judged(length + 1, TEXT, 0), refused);
    // The commit at position 1 is no unit occurrence.
    assert_eq!(string_index_judged(length, TEXT, 1), refused);
}

/// The offset of the first frame of type `code`.
fn offset_of_frame(file: &[u8], code: u64) -> usize {
    offset_of_nth_frame(file, code, 0)
}

/// The offset of the `skip + 1`th frame of type `code`.
fn offset_of_nth_frame(file: &[u8], code: u64, mut skip: usize) -> usize {
    let mut encoded_type = Vec::new();
    head::write_head(&mut encoded_type, head::UNSIGNED, code).unwrap();
    let mut at = Item::first(file).unwrap().unwrap().bytes().len();
    while let Some(item) = Item::first(&file[at..]).unwrap() {
        let frame = item.frame().unwrap().unwrap();
        if frame.field(FrameField::FrameType) == encoded_type {
            if skip == 0 {
                return at;
            }
            skip -= 1;
        }
        at += item.bytes().len();
    }
    panic!("no frame of type {code}")
}

/// A later stored reference can still use a compressed direct frame after
/// forward string-index comparison retires that frame's occurrence.
#[test]
fn forward_string_index_reuses_one_retained_payload_backing() {
    use purrdf_gts::v2::{FrameCompression, PayloadReuse};

    let counts = [256, 8_192];
    let retained = counts.map(|repeat| {
        let bytes = TEXT.repeat(repeat);
        let mut writer =
            SegmentWriter::new_reusing(Vec::new(), PayloadReuse::new(8, bytes.len() as u64))
                .unwrap()
                .compressed(FrameCompression::level(3).unwrap());
        let name = writer.add_blob(&bytes, None).unwrap();
        let index = StringIndex {
            target_position: 0,
            member: None,
            target_name: name,
            target_length: bytes.len() as u64,
            law: SummaryLaw::Candidate,
            filter: UnitFilter::for_unit(&bytes, 7).unwrap(),
        };
        writer.add_string_index(&index).unwrap();
        let reused_name = writer.add_blob(&bytes, Some("text/plain")).unwrap();
        assert_eq!(reused_name, name);
        writer
            .add_string_index(&StringIndex {
                target_position: 2,
                ..index
            })
            .unwrap();
        writer.add_commit().unwrap();
        let file = writer.into_inner();
        for (ordinal, storage) in [(0, [0x83, 2]), (1, [0x82, 3])] {
            let offset = offset_of_nth_frame(&file, FrameType::Blob as u64, ordinal);
            let item = Item::first(&file[offset..]).unwrap().unwrap();
            let envelope = item.frame().unwrap().unwrap();
            assert!(envelope.field(FrameField::Storage).starts_with(&storage));
        }

        let mut stream = Stream::new(ReadCapacity::default());
        let mut claims = Vec::new();
        let window = CurrentThreadWindow::open();
        stream
            .feed(&file, |event| {
                if let Event::Fold(frame) = event
                    && frame.frame_type == Some(STRING_INDEX)
                {
                    claims.push(frame.findings.index_claim);
                }
            })
            .unwrap();
        let retained = window.close().retained_bytes;
        assert_eq!(claims, [Some(SummaryClaim::Verified); 2]);
        drop(stream);
        retained
    });
    let growth = retained[1] - retained[0];
    let one_payload = i64::try_from((counts[1] - counts[0]) * TEXT.len()).unwrap();
    // Fixed frame counts keep the index and stream metadata comparable.
    // Allow space for different compressed frame lengths and buffer classes.
    let slack = 16 * 1024;
    assert!(
        (one_payload - slack..=one_payload + slack).contains(&growth),
        "retained growth {growth}, expected one backing of {one_payload} bytes"
    );
}

/// The memory a direct-only stream retains does not grow with the payload
/// bytes it has read. The ordinary stream keeps every body for a later
/// reference, so the same file shows the cost that the mode removes.
#[test]
fn a_direct_only_stream_releases_the_payloads_it_has_read() {
    const FRAMES: usize = 32;
    let sizes = [1_usize << 10, 64 << 10];
    let retained = sizes.map(|size| {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        for frame in 0..FRAMES {
            writer
                .add_blob(&vec![u8::try_from(frame).unwrap(); size], None)
                .unwrap();
        }
        writer.add_commit().unwrap();
        let file = writer.into_inner();
        [Stream::direct_only, Stream::new].map(|open| {
            let mut stream = open(ReadCapacity::default());
            let window = CurrentThreadWindow::open();
            for chunk in file.chunks(4096) {
                stream.feed(chunk, |_| {}).unwrap();
            }
            let retained = window.close().retained_bytes;
            assert_eq!(stream.sealed_end(), Some(file.len() as u64));
            retained
        })
    });
    let growth = |mode: usize| retained[1][mode] - retained[0][mode];
    let bodies = i64::try_from(FRAMES * (sizes[1] - sizes[0])).unwrap();
    // Metadata and buffer classes differ between the two readers, so the
    // ordinary reader is held to half of the bodies it must keep.
    let one_frame = i64::try_from(4 * sizes[1]).unwrap();
    assert!(growth(0) < one_frame, "direct-only growth {}", growth(0));
    assert!(growth(1) >= bodies / 2, "ordinary growth {}", growth(1));
}

/// A string index is compared with an earlier payload. The direct-only stream
/// refuses it at its offset, after it has delivered the frames before it, and
/// the ordinary stream verifies the same file.
#[test]
fn a_direct_only_stream_refuses_an_index_over_earlier_payloads() {
    let mut writer = SegmentWriter::new_structural_indexed(Vec::new()).unwrap();
    let name = writer.add_blob(TEXT, None).unwrap();
    writer
        .add_string_index(&StringIndex {
            target_position: 0,
            member: None,
            target_name: name,
            target_length: TEXT.len() as u64,
            law: SummaryLaw::Candidate,
            filter: UnitFilter::for_unit(TEXT, 7).unwrap(),
        })
        .unwrap();
    writer.add_commit().unwrap();
    let file = writer.into_inner();
    let read = |mut stream: Stream<'_>| {
        let mut folded = Vec::new();
        let result = stream.feed(&file, |event| {
            if let Event::Fold(frame) = event {
                folded.push((frame.frame_type, frame.findings.index_claim));
            }
        });
        (folded, result)
    };
    let (folded, result) = read(Stream::new(ReadCapacity::default()));
    result.unwrap();
    assert!(folded.contains(&(Some(STRING_INDEX), Some(SummaryClaim::Verified))));
    let (folded, result) = read(Stream::direct_only(ReadCapacity::default()));
    assert_eq!(folded, [(Some(FrameType::Blob as u64), None)]);
    let at = offset_of_frame(&file, STRING_INDEX) as u64;
    assert!(matches!(
        result,
        Err(ReadFailure::DirectOnly {
            offset,
            reason: DirectOnlyRefusal::FrameType(STRING_INDEX),
        }) if offset == at
    ));
}

/// Only some source index families are compared with earlier payloads. The
/// frozen segment holds a binding index and then a statement index: the
/// direct-only stream gives the first the ordinary stream's claim, and refuses
/// the second at its offset.
#[test]
fn a_direct_only_stream_admits_a_source_index_by_its_family() {
    let claims = |mut stream: Stream<'_>| {
        let mut claims = Vec::new();
        let result = stream.feed(SOURCE_ALL, |event| {
            if let Event::Fold(frame) = event
                && frame.frame_type == Some(SOURCE_INDEX)
            {
                claims.push(frame.findings.index_claim);
            }
        });
        (claims, result)
    };
    let (ordinary, result) = claims(Stream::new(ReadCapacity::default()));
    result.unwrap();
    assert_eq!(ordinary[..2], [Some(SummaryClaim::Verified); 2]);
    let (direct, result) = claims(Stream::direct_only(ReadCapacity::default()));
    assert_eq!(direct, ordinary[..1]);
    let at = offset_of_nth_frame(SOURCE_ALL, SOURCE_INDEX, 1) as u64;
    assert!(matches!(
        result,
        Err(ReadFailure::DirectOnly {
            offset,
            reason: DirectOnlyRefusal::FrameType(SOURCE_INDEX),
        }) if offset == at
    ));
}

/// An admitted pack index retires the member prefix while leaving later
/// members available, and the last member retires the remaining directory.
#[test]
fn forward_string_indexes_release_compared_pack_members() {
    use purrdf_gts::v2::{PackMember, PayloadReuse};

    let bodies: Vec<_> = (0_u32..1024).map(u32::to_be_bytes).collect();
    let members: Vec<_> = bodies
        .iter()
        .map(|bytes| PackMember::Blob {
            bytes,
            media_type: None,
        })
        .collect();
    let mut writer =
        SegmentWriter::new_reusing(Vec::new(), PayloadReuse::new(8, 128 * 1024)).unwrap();
    let size = NonZeroUsize::new(bodies.len() * 4).unwrap();
    let pack = writer.add_pack(&members, size).unwrap();
    let index = |position, name, member: usize| StringIndex {
        target_position: position,
        member: Some(member as u64),
        target_name: name,
        target_length: 4,
        law: SummaryLaw::Candidate,
        filter: UnitFilter::for_unit(&bodies[member], 7).unwrap(),
    };
    let last = bodies.len() - 1;
    for member in [0, last] {
        writer
            .add_string_index(&index(pack.position, pack.members[member], member))
            .unwrap();
    }
    let reused = writer.add_pack(&members, size).unwrap();
    assert_eq!(writer.reuse_counters().unwrap().reused, 1);
    writer
        .add_string_index(&index(reused.position, reused.members[last], last))
        .unwrap();
    writer.add_commit().unwrap();
    let file = writer.into_inner();
    let last_direct_index = offset_of_nth_frame(&file, STRING_INDEX, 1);
    let reused_pack = offset_of_nth_frame(&file, FrameType::Pack as u64, 1);
    let parts = [
        &file[..last_direct_index],
        &file[last_direct_index..reused_pack],
        &file[reused_pack..],
    ];
    let mut stream = Stream::new(ReadCapacity::default());
    for (part, bytes) in parts.into_iter().enumerate() {
        let mut claim = None;
        let window = CurrentThreadWindow::open();
        stream
            .feed(bytes, |event| {
                if let Event::Fold(frame) = event
                    && frame.frame_type == Some(STRING_INDEX)
                {
                    claim = frame.findings.index_claim;
                }
            })
            .unwrap();
        let change = window.close().retained_bytes;
        assert_eq!(claim, Some(SummaryClaim::Verified));
        if part == 1 {
            // The input and backing remain live. The directory of 1024
            // occurrences accounts for at least 32 bytes per name.
            assert!(change < -16_384, "retained bytes changed by {change}");
        }
    }
}

/// The claim a string index gets when a damaged item sits before it, so that
/// its frame is decided at the end of the input and not as it arrives.
fn string_index_claim_at_end(filter_of: &[u8]) -> Option<SummaryClaim> {
    use purrdf_gts::v2::PayloadReuse;

    let bytes = TEXT.repeat(2);
    let mut writer =
        SegmentWriter::new_reusing(Vec::new(), PayloadReuse::new(8, bytes.len() as u64)).unwrap();
    let name = writer.add_blob(&bytes, None).unwrap();
    writer.add_commit().unwrap();
    writer.add_blob(&bytes, Some("text/plain")).unwrap();
    assert_eq!(writer.reuse_counters().unwrap().reused, 1);
    writer
        .add_string_index(&StringIndex {
            target_position: 2,
            member: None,
            target_name: name,
            target_length: bytes.len() as u64,
            law: SummaryLaw::Candidate,
            filter: UnitFilter::for_unit(&filter_of.repeat(2), 7).unwrap(),
        })
        .unwrap();
    let mut file = writer.into_inner();
    let before = offset_of_frame(&file, STRING_INDEX);
    file.splice(before..before, [0x00]);
    let mut stream = Stream::new(ReadCapacity::default());
    stream
        .feed(&file, |event| {
            assert!(
                !matches!(event, Event::Fold(frame) if frame.frame_type == Some(STRING_INDEX)),
                "the string index is held until the declared end"
            );
        })
        .unwrap();
    let mut ended = None;
    stream
        .result_delta(true, &mut ResultCursor::default(), |change| {
            if let FrameFoldChange::Set(frame) = change
                && frame.frame_type == Some(STRING_INDEX)
            {
                ended = Some(frame.findings.index_claim);
            }
        })
        .unwrap();
    ended.flatten()
}

/// Protects P5-23f at the end of the input: a string index decided there is
/// compared as one decided on arrival is, verified when the filter holds the
/// unit and contradicted when it does not.
#[test]
fn a_string_index_decided_at_the_end_of_the_input_is_compared() {
    let verified = string_index_claim_at_end(TEXT);
    assert_eq!(verified, Some(SummaryClaim::Verified));
    let contradicted = string_index_claim_at_end(b"unrelated bytes entirely 0123456789");
    assert_eq!(contradicted, Some(SummaryClaim::Contradicted));
}

/// A compressed pack exposes the verified first chunk as
/// an exact unit without creating a blob declaration for it.
#[test]
fn whole_substrings_scan_a_compressed_chunk() {
    use purrdf_gts::v2::{
        FrameCompression, PackMember, ReadLimits, SignatureInputs, SubstringCoverage,
        SubstringTarget, ValueName, WholeSubstringRead,
    };

    let mut chunk = [0_u8; 1024];
    chunk[..3].copy_from_slice(b"abc");
    let mut writer = writer(0).compressed(FrameCompression::level(3).unwrap());
    writer
        .add_pack(
            &[PackMember::Chunk(&chunk)],
            NonZeroUsize::new(chunk.len()).unwrap(),
        )
        .unwrap();
    writer.add_commit().unwrap();
    let file = writer.into_inner();
    let audience = b"attachments";
    let checked = WholeSubstringRead::read(
        &file,
        ReadLimits::default(),
        &SignatureInputs::default(),
        audience,
    )
    .unwrap();
    let target = SubstringTarget {
        segment: 0,
        position: 0,
        member: Some(0),
        name: ValueName::of(&chunk),
    };
    let mut offsets = Vec::new();
    let found = checked
        .search(target, audience, b"abc", 1, |offset| offsets.push(offset))
        .unwrap();
    assert_eq!(
        found.plan.decision,
        purrdf_gts::v2::SubstringDecision::Unknown
    );
    assert_eq!(found.plan.index_id, None);
    assert_eq!(
        found.coverage,
        SubstringCoverage::Scanned {
            body_bytes: chunk.len() as u64
        }
    );
    assert_eq!(offsets, [0]);
    assert!(checked.occurrences(audience).any(|unit| unit == target));
}

/// Distinct members with equal bytes retain separate coordinates. A caller's
/// ordered stream can repeat a member and match across several short units.
#[test]
fn whole_substrings_join_only_the_supplied_occurrences() {
    use std::ops::ControlFlow;

    use purrdf_gts::v2::{
        FrameCompression, PackMember, ReadLimits, SignatureInputs, SubstringCoverage,
        SubstringTarget, SubstringVisit, WholeSubstringRead,
    };

    let mut writer = writer(0).compressed(FrameCompression::level(3).unwrap());
    let pack = writer
        .add_pack(
            &[
                PackMember::Chunk(b"a"),
                PackMember::Chunk(b"a"),
                PackMember::Chunk(b"b"),
            ],
            NonZeroUsize::new(3).unwrap(),
        )
        .unwrap();
    writer.add_commit().unwrap();
    let file = writer.into_inner();
    let audience = b"attachments";
    let checked = WholeSubstringRead::read(
        &file,
        ReadLimits::default(),
        &SignatureInputs::default(),
        audience,
    )
    .unwrap();
    let [first, second, third] = checked.occurrences(audience).collect::<Vec<_>>()[..] else {
        panic!("three units at distinct member positions");
    };
    assert_eq!(first.name, second.name);
    assert_eq!(first.position, pack.position);
    assert_eq!([first.member, second.member], [Some(0), Some(1)]);
    let missing = SubstringTarget {
        member: Some(3),
        ..first
    };
    let search = checked
        .search(first, audience, b"aa", 0, |_| unreachable!())
        .unwrap();
    assert_eq!(
        search.coverage,
        SubstringCoverage::Scanned { body_bytes: 1 }
    );
    let mut offsets = Vec::new();
    let joined = checked
        .search_joined(
            &[second, first, second, first],
            audience,
            b"aaa",
            |offset| {
                offsets.push(offset);
            },
        )
        .unwrap();
    assert_eq!(joined, Some(4));
    assert_eq!(offsets, [0, 1]);
    offsets.clear();
    let joined = checked
        .search_joined(
            &[third, first, third, second],
            audience,
            b"baba",
            |offset| offsets.push(offset),
        )
        .unwrap();
    assert_eq!(joined, Some(4));
    assert_eq!(offsets, [0]);
    let stopped = checked
        .search_joined_visiting(&[first, second], audience, b"aa", |visit| {
            assert_eq!(visit, SubstringVisit::Body(2));
            ControlFlow::Break("scan refused")
        })
        .unwrap();
    assert_eq!(stopped, ControlFlow::Break("scan refused"));

    for (targets, requested_audience, literal) in [
        (
            [first, missing, second],
            audience.as_slice(),
            b"a".as_slice(),
        ),
        (
            [first, first, second],
            b"other".as_slice(),
            b"aa".as_slice(),
        ),
    ] {
        assert_eq!(
            checked
                .search_joined(&targets, requested_audience, literal, |_| unreachable!())
                .unwrap(),
            None
        );
    }
}

/// A stored reference is searchable at the referring chunk's coordinates
/// and contributes source bytes at both single-unit and joined boundaries.
#[test]
fn whole_substrings_resolve_the_referring_chunk_position() {
    use purrdf_gts::v2::{
        FrameCompression, PayloadReuse, ReadLimits, SignatureInputs, SubstringCoverage,
        SubstringTarget, ValueName, WholeSubstringRead,
    };

    let bytes = vec![b'z'; 1 << 20];
    let mut writer = SegmentWriter::new_reusing(Vec::new(), PayloadReuse::new(16, 1 << 21))
        .unwrap()
        .compressed(FrameCompression::level(3).unwrap());
    let recipe = writer.add_chunked_blob(&bytes, None).unwrap();
    assert!(writer.reuse_counters().unwrap().reused > 0);
    let clear = b"ya";
    writer.add_blob(clear, None).unwrap();
    writer.add_commit().unwrap();
    let file = writer.into_inner();
    let audience = b"attachments";
    let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
        panic!("a generation two segment");
    };
    assert!(
        graph
            .blobs
            .iter()
            .any(|blob| blob.name == recipe && blob.bytes == bytes)
    );
    let checked = WholeSubstringRead::read(
        &file,
        ReadLimits::default(),
        &SignatureInputs::default(),
        audience,
    )
    .unwrap();
    let mut units = checked.occurrences(audience);
    let first = units.next().unwrap();
    let reference = units.next().unwrap();
    assert_eq!(
        reference,
        SubstringTarget {
            position: 1,
            ..first
        }
    );
    let mut last = None;
    let search = checked
        .search(reference, audience, b"zzz", 1, |offset| last = Some(offset))
        .unwrap();
    assert_eq!(
        search.coverage,
        SubstringCoverage::Scanned {
            body_bytes: reference.name.length
        }
    );
    assert_eq!(last, Some(reference.name.length - 3));

    let clear_name = ValueName::of(clear);
    let intervening = units.find(|target| target.name == clear_name).unwrap();
    let chunk = &bytes[..usize::try_from(reference.name.length).unwrap()];
    let joined = [chunk, clear, chunk].concat();
    let literal = b"zyaz";
    let exhaustive: Vec<_> = joined
        .windows(literal.len())
        .enumerate()
        .filter_map(|(offset, window)| (window == literal).then_some(offset as u128))
        .collect();
    let mut offsets = Vec::new();
    let scanned = checked
        .search_joined(
            &[first, intervening, reference],
            audience,
            literal,
            |offset| {
                offsets.push(offset);
            },
        )
        .unwrap();
    assert_eq!(scanned, Some(joined.len() as u128));
    assert_eq!(exhaustive, [chunk.len() as u128 - 1]);
    assert_eq!(offsets, exhaustive);
}

fn substring_fixture(name: &str) -> &'static [u8] {
    match name {
        "string-index.bad.bin" => include_bytes!("fixtures/v2/P5/string-index.bad.bin"),
        "string-index.join.bin" => include_bytes!("fixtures/v2/P5/string-index.join.bin"),
        "string-index.members.bin" => include_bytes!("fixtures/v2/P5/string-index.members.bin"),
        "string-index.plain.bin" => include_bytes!("fixtures/v2/P5/string-index.plain.bin"),
        "string-index.sealed.bin" => include_bytes!("fixtures/v2/P5/string-index.sealed.bin"),
        "string-index.window.bin" => include_bytes!("fixtures/v2/P5/string-index.window.bin"),
        "string-index.zstd.bin" => include_bytes!("fixtures/v2/P5/string-index.zstd.bin"),
        other => panic!("unlisted string-index fixture {other}"),
    }
}

fn substring_plan(value: &json::Value) -> purrdf_gts::v2::SubstringPlan {
    use purrdf_gts::v2::{SubstringDecision, SubstringPlan, SubstringTarget, ValueName};
    use purrdf_hash::hex::decode_32;

    let decision = match value[0].as_str().unwrap() {
        "exclude" => SubstringDecision::Exclude,
        "possible" => SubstringDecision::Possible,
        "unknown" => SubstringDecision::Unknown,
        other => panic!("unknown substring decision {other}"),
    };
    let target = &value[1];
    let identifier = |option: &json::Value| match option.as_array().unwrap().as_slice() {
        [tag] if tag.as_u64() == Some(1) => None,
        [tag, key] if tag.as_u64() == Some(2) => Some(decode_32(key.as_str().unwrap()).unwrap()),
        other => panic!("invalid identifier option {other:?}"),
    };
    SubstringPlan {
        decision,
        target: SubstringTarget {
            segment: 0,
            position: target[0].as_u64().unwrap(),
            member: match target[1].as_array().unwrap().as_slice() {
                [tag] if tag.as_u64() == Some(1) => None,
                [tag, member] if tag.as_u64() == Some(2) => Some(member.as_u64().unwrap()),
                other => panic!("invalid member option {other:?}"),
            },
            name: ValueName {
                digest: decode_32(target[2][1].as_str().unwrap()).unwrap(),
                length: target[3].as_u64().unwrap(),
            },
        },
        index_id: identifier(&value[2]),
        signer: identifier(&value[3]),
    }
}

/// A noncurrent opener strips filter evidence from the entire image. A
/// verified clear occurrence in a current segment remains scannable.
#[test]
fn exact_substring_scans_survive_loss_of_index_authority() {
    use purrdf_gts::v2::{
        ReadLimits, SignatureInputs, SubstringCoverage, SubstringDecision, WholeSubstringRead,
    };

    let file = substring_fixture("string-index.plain.bin");
    let audience = b"attachments";
    let mut foreign = FRAME_HEAD;
    foreign[3] = 4;
    // Five bytes admit the unit alone. At 35 the index also fits,
    // but the next segment's unit does not.
    for (suffix, decoded, indexed) in [
        (FRAME_HEAD.as_slice(), u64::MAX, true),
        (&foreign, u64::MAX, false),
        (&FRAME_HEAD, 5, false),
        (&foreign, 5, false),
        (file, 35, false),
    ] {
        let mut limits = ReadLimits::default();
        limits.second_generation.payload.decoded_bytes_per_read = decoded;
        let image = [file, suffix].concat();
        let keys = SignatureInputs::default;
        for found in [
            WholeSubstringRead::read(&image, limits, &keys(), audience).unwrap(),
            WholeSubstringRead::read_forward(&image, NonZeroUsize::MIN, limits, keys(), audience)
                .unwrap(),
        ] {
            let [target] = found.occurrences(audience).collect::<Vec<_>>()[..] else {
                panic!("only the first clear unit fits");
            };
            let mut hits = Vec::new();
            let result = found
                .search(target, audience, b"yak", 1, |offset| hits.push(offset))
                .unwrap();
            assert_eq!(hits, [2]);
            assert_eq!(
                result.coverage,
                SubstringCoverage::Scanned { body_bytes: 5 }
            );
            assert_eq!(result.plan.index_id.is_some(), indexed);
            if !indexed {
                assert_eq!(result.plan.decision, SubstringDecision::Unknown);
                assert_eq!(result.plan.signer, None);
            }
            let mut joined = Vec::new();
            let scanned = found
                .search_joined(&[target, target], audience, b"akk", |at| joined.push(at))
                .unwrap();
            assert_eq!(scanned, Some(10));
            assert_eq!(joined, [3]);
        }
    }
}

/// Repacking retains the decoded unit and drops the original occurrence's
/// selection evidence. Resolve a new target against the repacked read.
#[test]
fn whole_substrings_reopen_the_compacted_image() {
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
    use purrdf_gts::v2::{
        CompactionOutcome, ReadLimits, SignatureInputs, SubstringDecision, WholeSubstringRead,
        compact,
    };

    let file = substring_fixture("string-index.plain.bin");
    let audience = b"attachments";
    let keys = SignatureInputs::default();
    let original = WholeSubstringRead::read(file, ReadLimits::default(), &keys, audience).unwrap();
    let target = original.occurrences(audience).next().unwrap();
    assert!(
        original
            .probe(target, audience, b"yam", 1)
            .index_id
            .is_some()
    );
    let ReadGraph::Second(graph) = read(file, ReadCapacity::default()).unwrap() else {
        panic!("a generation two segment");
    };
    let compacted = compact(
        &graph,
        None,
        Limit::new(0),
        &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        Vec::new(),
    )
    .unwrap();
    let CompactionOutcome::Written(repacked) = compacted.outcome else {
        panic!("the canonical file is written: {:?}", compacted.outcome);
    };
    let repacked =
        WholeSubstringRead::read(&repacked, ReadLimits::default(), &keys, audience).unwrap();
    let old = repacked.probe(target, audience, b"yam", 1);
    assert_eq!(
        (old.decision, old.index_id, old.signer),
        (SubstringDecision::Unknown, None, None)
    );
    assert!(
        repacked
            .occurrences(audience)
            .any(|occurrence| occurrence.name == target.name)
    );
}

const SOURCE_ALL: &[u8] = include_bytes!("fixtures/v2/P5/source-index.all.bin");
const SOURCE_ERRORS: &[u8] = include_bytes!("fixtures/v2/P5/source-index.errors.bin");
const SOURCE_OMITTED: &[u8] = include_bytes!("fixtures/v2/P5/source-index.omitted.bin");

#[path = "v2_summary/source_probes.rs"]
mod source_probes;

/// The source index claim findings of a whole read, by item position.
fn source_findings(file: &[u8]) -> Vec<(usize, bool, FrameFold)> {
    let ReadGraph::Second(graph) = read(file, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file")
    };
    graph
        .frame_wire
        .iter()
        .filter(|wire| wire.frame_type == Some(26))
        .map(|wire| {
            let failed = graph
                .frame_content_findings(wire.segment, wire.position)
                .unwrap()
                .any(|finding| finding == FrameRecordFinding::SourceIndex);
            (wire.position, failed, wire.fold)
        })
        .collect()
}

/// Protects P5-23h at R19 for each of the six families: the frozen file whose
/// indexes state exactly the postings of the covered records has no claim
/// finding, and the frozen file whose indexes omit a posting has one per
/// family.
#[test]
fn each_source_index_family_is_derived_and_compared() {
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
    use purrdf_gts::v2::{CompactionOutcome, compact};

    // The first commit precedes the indexes. The second covers them, yet
    // the canonical bytes must be identical to those of the first prefix.
    let canonical = |bytes: &[u8]| {
        let ReadGraph::Second(graph) = read(bytes, ReadCapacity::default()).unwrap() else {
            panic!("expected a generation 2 file");
        };
        graph.require_current_registry().unwrap();
        let result = compact(
            &graph,
            None,
            Limit::new(1 << 24),
            &mut LabellingCapacity::new(1 << 24, 1 << 26),
            Vec::new(),
        )
        .unwrap();
        let CompactionOutcome::Written(bytes) = result.outcome else {
            panic!("the committed content compacts");
        };
        bytes
    };
    let prefix = &SOURCE_ALL[..offset_of_frame(SOURCE_ALL, SOURCE_INDEX)];
    let bytes = canonical(prefix);
    assert_eq!(canonical(SOURCE_ALL), bytes);
    assert_eq!(canonical(SOURCE_OMITTED), bytes);
    assert_eq!(source_findings(&bytes).as_slice(), []);

    let matching = source_findings(SOURCE_ALL);
    assert_eq!(matching.len(), 6);
    assert!(
        matching
            .iter()
            .all(|(_, failed, fold)| !failed && *fold == FrameFold::NotContent),
        "{matching:?}"
    );
    let omitted = source_findings(SOURCE_OMITTED);
    assert_eq!(omitted.len(), 6);
    assert!(omitted.iter().all(|(_, failed, _)| *failed), "{omitted:?}");
    // Items 15 and 16 are a matching index and a malformed one; items 17 and
    // 18 state postings the records do not support.
    let errors = source_findings(SOURCE_ERRORS);
    let claims: Vec<(usize, bool, FrameFold)> = errors
        .into_iter()
        .filter(|(position, _, _)| *position >= 15)
        .collect();
    assert!(
        claims.contains(&(15, false, FrameFold::NotContent)),
        "{claims:?}"
    );
    assert!(claims.contains(&(16, false, OPAQUE)), "{claims:?}");
    assert!(
        claims
            .iter()
            .any(|(position, failed, _)| *position == 17 && *failed)
            && claims
                .iter()
                .any(|(position, failed, _)| *position == 18 && *failed),
        "{claims:?}"
    );
}

/// The claim the forward read gives each source index of a file, by position.
fn source_claims_forward(file: &[u8], width: usize) -> Vec<(u64, Option<SummaryClaim>)> {
    let mut stream = Stream::new(ReadCapacity::default());
    let mut claims = Vec::new();
    for chunk in file.chunks(width) {
        stream
            .feed(chunk, |event| {
                if let Event::Fold(frame) = event
                    && frame.frame_type == Some(SOURCE_INDEX)
                {
                    claims.push((frame.position, frame.findings.index_claim));
                }
            })
            .unwrap();
    }
    claims
}

/// Protects P5-23h under the forward read: it compares each family as the
/// whole read does, so the matching file verifies every family and the file
/// that omits a posting contradicts every family.
#[test]
fn the_forward_read_compares_each_source_index_family() {
    let [matching, omitted, errors] = [SOURCE_ALL, SOURCE_OMITTED, SOURCE_ERRORS].map(|file| {
        let whole = source_claims_forward(file, file.len());
        assert_eq!(source_claims_forward(file, 1), whole);
        whole
    });
    assert_eq!(matching.len(), 6);
    assert!(
        matching
            .iter()
            .all(|(_, claim)| *claim == Some(SummaryClaim::Verified)),
        "{matching:?}"
    );
    assert_eq!(omitted.len(), 6);
    assert!(
        omitted
            .iter()
            .all(|(_, claim)| *claim == Some(SummaryClaim::Contradicted)),
        "{omitted:?}"
    );
    assert_eq!(
        errors
            .into_iter()
            .filter(|(position, _)| *position >= 15)
            .collect::<Vec<_>>(),
        [
            (15, Some(SummaryClaim::Verified)),
            (16, None),
            (17, Some(SummaryClaim::Contradicted)),
            (18, Some(SummaryClaim::Contradicted)),
        ]
    );
}

/// Chunk-only packs have a known empty set of binding-family postings.
#[test]
fn a_chunk_only_pack_has_no_blob_declaration_postings() {
    use purrdf_gts::v2::PackMember;

    for (groups, expected) in [
        (Vec::new(), SummaryClaim::Verified),
        (
            vec![PostingGroup {
                key: vec![7; 32],
                position: 0,
                ordinals: vec![0],
            }],
            SummaryClaim::Contradicted,
        ),
    ] {
        let mut writer = writer(0);
        writer
            .add_pack(
                &[PackMember::Chunk(b"chunk")],
                NonZeroUsize::new(8).unwrap(),
            )
            .unwrap();
        writer
            .add_source_index(&SourceIndex {
                family: SourceIndexFamily::Binding,
                law: SummaryLaw::Candidate,
                first_frame: 0,
                frame_count: 1,
                groups,
            })
            .unwrap();
        let file = writer.into_inner();
        assert_eq!(
            source_claims_forward(&file, file.len()),
            [(2, Some(expected))]
        );
        assert_eq!(
            source_findings(&file),
            [(
                2,
                expected == SummaryClaim::Contradicted,
                FrameFold::NotContent
            )]
        );
    }
}

/// Binding and suppression sources projected at the declared end resolve
/// the local terms from the earlier settled dictionary.
#[test]
fn projected_reference_sources_resolve_the_settled_dictionary() {
    for (kind, family) in [(FrameType::Bindings, 1), (FrameType::Suppress, 3)] {
        let mut file = chain(&[
            fixture_frame(SOURCE_ALL, FrameType::Terms),
            fixture_frame(SOURCE_ALL, kind),
            raw_source_index(family, 1, 1, vec![0x80]),
        ]);
        let before = offset_of_nth_frame(&file, kind as u64, 0);
        assert_eq!(
            source_claims_forward(&file, file.len()),
            [(3, Some(SummaryClaim::Contradicted))]
        );
        file.insert(before, 0x00);
        let mut stream = Stream::new(ReadCapacity::default());
        let mut arrived = false;
        stream
            .feed(&file, |event| {
                if let Event::Fold(frame) = event
                    && frame.frame_type == Some(SOURCE_INDEX)
                {
                    arrived = true;
                }
            })
            .unwrap();
        assert!(!arrived);
        let mut ended = None;
        stream
            .result_delta(true, &mut ResultCursor::default(), |change| {
                if let FrameFoldChange::Set(frame) = change
                    && frame.frame_type == Some(SOURCE_INDEX)
                {
                    ended = Some(frame.findings.index_claim);
                }
            })
            .unwrap();
        assert_eq!(ended, Some(Some(SummaryClaim::Contradicted)));
    }
}

/// Protects P5-23h at the end of the input: a source index decided there
/// after a damaged item resolves its terms through the settled prefix, so a
/// matching index is verified and an index missing a key is contradicted.
#[test]
fn source_indexes_decided_at_the_end_of_the_input_are_compared() {
    for (file, matching) in [(SOURCE_ALL, true), (SOURCE_OMITTED, false)] {
        let mut file = file.to_vec();
        let source_offsets: [usize; 6] =
            core::array::from_fn(|skip| offset_of_nth_frame(&file, SOURCE_INDEX, skip));
        let [arrivals @ .., before] = source_offsets;
        file.splice(before..before, [0x00]);
        let mut stream = Stream::new(ReadCapacity::default());
        let mut on_arrival = Vec::new();
        stream
            .feed(&file, |event| {
                if let Event::Fold(frame) = event
                    && frame.frame_type == Some(SOURCE_INDEX)
                {
                    on_arrival.push(frame.offset);
                }
            })
            .unwrap();
        assert_eq!(
            on_arrival,
            arrivals.map(|offset| offset as u64),
            "the damaged item holds the last frame to the end"
        );
        let mut ended = Vec::new();
        stream
            .result_delta(true, &mut ResultCursor::default(), |change| {
                if let FrameFoldChange::Set(frame) = change
                    && frame.frame_type == Some(SOURCE_INDEX)
                {
                    ended.push((frame.offset, frame.findings.index_claim));
                }
            })
            .unwrap();
        let expected = if matching {
            SummaryClaim::Verified
        } else {
            SummaryClaim::Contradicted
        };
        assert_eq!(ended, [(before as u64 + 1, Some(expected))]);
    }
}
