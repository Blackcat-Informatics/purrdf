// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The nesting bound of a registry three reader: the frozen wire and payload
//! vectors, read whole, answer byte for byte as frozen.

#[path = "support/frozen_limits.rs"]
mod frozen_limits;
use frozen_limits::frozen_limits;
use purrdf_gts::v2::forward::{PointChange, ResultCursor, Stream, Tail};
use purrdf_gts::v2::{Item, ReadCapacity, SignatureInputs, read_second_only_with_file_outcome};

const WIRE: &str = include_str!("fixtures/v2/P1/nesting-wire.json");
const PAYLOAD: &str = include_str!("fixtures/v2/P1/nesting-payload.json");

fn input(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/fixtures/v2/P1/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn item_at(record: &[u8], at: usize) -> &[u8] {
    Item::first(&record[at..]).unwrap().unwrap().bytes()
}

/// The record after its reader claim, registry version and profile
/// capability list. The frozen capability list is empty, while this reader
/// lists the profiles whose checks it performs; every other byte is equal.
fn after_header<'a>(record: &'a [u8], label: &str) -> &'a [u8] {
    assert_eq!(&record[..3], &[0x87, 1, 3], "{label}: header");
    &record[3 + item_at(record, 3).len()..]
}

/// Read each case of a vector file whole and compare it with its frozen
/// record. A reader that declares an older registry has no bound and is not
/// this reader's case.
fn compare(vectors: &str, expected: usize) {
    let vectors = purrdf_lex::json::read(vectors).unwrap();
    let mut compared = 0;
    for case in vectors["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        if case["read"]["registry_version"].as_u64() != Some(3) {
            continue;
        }
        let frozen = purrdf_hash::hex::decode(case["read_result"].as_str().unwrap()).unwrap();
        let bytes = input(case["input_file"].as_str().unwrap());
        let mut record = Vec::new();
        read_second_only_with_file_outcome(
            &bytes,
            frozen_limits(),
            &SignatureInputs::default(),
            None,
        )
        .unwrap_or_else(|error| panic!("{label}: {error:?}"))
        .write_read_result(&mut record, |_| panic!("a generation two read"))
        .unwrap();
        assert_eq!(&frozen[..3], &[0x87, 1, 3], "{label}: frozen header");
        assert_eq!(
            after_header(&record, label),
            &frozen[3 + item_at(&frozen, 3).len()..],
            "{label}"
        );
        compared += 1;
    }
    assert_eq!(compared, expected);
}

/// An item is admitted at depth 1024 and the first item at depth 1025 is
/// refused at its first byte, whatever it is and whatever follows: arrays,
/// tags, maps, indefinite containers, a reserved byte and a scalar leaf.
#[test]
fn the_wire_nesting_bound_reads_as_frozen() {
    compare(WIRE, 21);
}

/// A decoded payload is measured after decompression: a frame whose payload
/// holds an item at depth 1025 is opaque and unchecked, the read continues,
/// and a blob's bytes are not walked.
#[test]
fn the_payload_nesting_bound_reads_as_frozen() {
    compare(PAYLOAD, 6);
}

/// The start of the depth finding of the wire: kind 20, reason 100 and the
/// file as its place.
const NESTING_FINDING: [u8; 10] = [0x87, 0x14, 0x82, 0x02, 0x18, 0x64, 0x81, 0x01, 0x81, 0x01];

/// The forward stream ends the read at the first item at depth 1025 exactly
/// where the whole read does, with the same refused byte and the same end of
/// the readable bytes, whatever the size of the chunks it is fed, and reads
/// every input the whole read accepts to its end.
#[test]
fn the_forward_nesting_bound_refuses_where_the_whole_read_refuses() {
    let vectors = purrdf_lex::json::read(WIRE).unwrap();
    let (mut refused, mut accepted) = (0, 0);
    for case in vectors["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        if case["read"]["registry_version"].as_u64() != Some(3) {
            continue;
        }
        let frozen = purrdf_hash::hex::decode(case["read_result"].as_str().unwrap()).unwrap();
        let bytes = input(case["input_file"].as_str().unwrap());
        let whole_boundary = match purrdf_gts::v2::read(&bytes, ReadCapacity::default()) {
            Ok(purrdf_gts::v2::ReadGraph::Second(graph)) => {
                graph.item_refusal.map(|refusal| refusal.boundary as u64)
            }
            _ => None,
        };
        let expected = case["result"]["file"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|finding| finding[2]["offset"].as_u64());
        for chunk in [usize::MAX, 1, 2, 7, 64] {
            let mut stream = Stream::with_work(
                ReadCapacity::default(),
                frozen_limits().work,
                SignatureInputs::default(),
                None,
            );
            for part in bytes.chunks(chunk.min(bytes.len())) {
                stream
                    .feed(part, |_| {})
                    .unwrap_or_else(|error| panic!("{label} in chunks of {chunk}: {error:?}"));
            }
            let mut cursor = ResultCursor::default();
            let changes = stream.result_delta(true, &mut cursor, |_| {}).unwrap();
            let mut tail = None;
            for change in changes.iter() {
                if let PointChange::Tail(value) = change {
                    tail = value;
                }
            }
            if frozen
                .windows(NESTING_FINDING.len())
                .any(|window| window == NESTING_FINDING)
            {
                let Some(Tail::NestingDepth {
                    offset,
                    boundary,
                    count,
                }) = tail
                else {
                    panic!(
                        "{label} in chunks of {chunk}: the forward read stops at depth 1025: {tail:?}"
                    );
                };
                assert_eq!(count, 1025, "{label}");
                assert_eq!(Some(offset), expected, "{label} in chunks of {chunk}");
                if let Some(whole) = whole_boundary {
                    assert_eq!(boundary, whole, "{label} in chunks of {chunk}");
                }
            } else {
                assert!(
                    !matches!(tail, Some(Tail::NestingDepth { .. })),
                    "{label} in chunks of {chunk}: {tail:?}"
                );
            }
        }
        if frozen
            .windows(NESTING_FINDING.len())
            .any(|window| window == NESTING_FINDING)
        {
            refused += 1;
        } else {
            accepted += 1;
        }
    }
    assert_eq!((refused, accepted), (12, 9));
}

/// The file of `original` with the decoded payload of its one frame replaced
/// and its length, payload digest and identifier restamped, so that the frame
/// stays linked and verified.
fn restamped(original: &[u8], payload: &[u8]) -> Vec<u8> {
    restamped_with(original, None, payload)
}

/// `restamped`, with the content record replaced as well when one is given.
fn restamped_with(original: &[u8], content: Option<&[u8]>, payload: &[u8]) -> Vec<u8> {
    use purrdf_gts::v2::{FrameField, Header};
    use purrdf_lex::cbor::head;
    let opener = Item::first(original).unwrap().unwrap();
    let identifier = Header::decode(opener).unwrap().identifier().unwrap();
    let start = opener.bytes().len();
    let frame = Item::first(&original[start..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let mut bytes = vec![0x8b, 2];
    for field in [
        FrameField::FrameType,
        FrameField::Critical,
        FrameField::Transparent,
    ] {
        bytes.extend_from_slice(frame.field(field));
    }
    bytes.extend_from_slice(content.unwrap_or_else(|| frame.field(FrameField::Content)));
    head::write_head(&mut bytes, head::UNSIGNED, payload.len() as u64).unwrap();
    head::write_bytes(
        &mut bytes,
        &purrdf_hash::blake3::derive_key("gts2 payload", payload),
    )
    .unwrap();
    bytes.extend_from_slice(frame.field(FrameField::Storage));
    head::write_bytes(&mut bytes, payload).unwrap();
    head::write_bytes(&mut bytes, &[0; 32]).unwrap();
    bytes.extend_from_slice(frame.field(FrameField::Signatures));
    let signatures = frame.field(FrameField::Signatures).len();
    let computed = Item::first(&bytes)
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap()
        .check_link(&identifier, None, std::num::NonZeroU64::new(3).unwrap())
        .computed_identifier
        .unwrap();
    let end = bytes.len() - signatures;
    bytes[end - 32..end].copy_from_slice(&computed);
    let mut file = original[..start].to_vec();
    file.extend(bytes);
    file
}

/// The decoded payload of the one frame of a vector.
fn payload_of(original: &[u8]) -> Vec<u8> {
    use purrdf_gts::v2::FrameField;
    let start = Item::first(original).unwrap().unwrap().bytes().len();
    let frame = Item::first(&original[start..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let mut field = frame.field(FrameField::Payload);
    purrdf_lex::cbor::head::read_bytes(&mut field)
        .unwrap()
        .to_vec()
}

/// P1 section 6.3a, SHALLOW FINDINGS: a typed failure of a shallower item that
/// is decided before the refusal point keeps its finding, and the frame is
/// refused for depth only when no such failure precedes the first byte at
/// depth 1025.
#[test]
fn a_shallower_typed_failure_precedes_the_depth_refusal_in_a_payload() {
    use purrdf_gts::v2::{ContentError, MalformedReason, PayloadRefusal, ReadFailure, ReadGraph};
    // Whether the frame failed for depth, and whether for a wrong type at
    // byte 1 of the payload.
    let failures = |file: &[u8]| -> (bool, bool) {
        let ReadGraph::Second(graph) = purrdf_gts::v2::read(file, ReadCapacity::default()).unwrap()
        else {
            panic!("a generation 2 file")
        };
        let depth = graph.frame_failures.iter().any(|failure| {
            matches!(
                failure.failure,
                ReadFailure::PayloadRefusal(PayloadRefusal::NestingDepth)
            )
        });
        let typed = graph.frame_failures.iter().any(|failure| {
            matches!(
                &failure.failure,
                ReadFailure::Content(ContentError::Malformed(error))
                    if error.reason == MalformedReason::WrongType && error.offset == 1
            )
        });
        (depth, typed)
    };
    let refused = input("nesting-payload.plain-1025-refused.bin");
    let original = payload_of(&refused);
    assert_eq!(original[0], 0x81);

    assert_eq!(
        failures(&restamped(&refused, &original)),
        (true, false),
        "the unmodified payload is refused for depth"
    );

    // The first element is an empty text, a wrong type decided at byte 1,
    // before the deep item that follows it.
    let mut shallow = vec![0x82, 0x60];
    shallow.extend_from_slice(&original[1..]);
    assert_eq!(
        failures(&restamped(&refused, &shallow)),
        (false, true),
        "the shallower typed finding wins"
    );
}

/// P1 section 6.3a, SHALLOW FINDINGS: a count that the entries do not match
/// is decided after the last entry, so it never precedes the refusal at the
/// first item of depth 1025. The neighbour whose deepest item is at depth
/// 1024 has no refusal and keeps the count finding.
#[test]
fn a_count_mismatch_decided_after_the_walk_does_not_precede_the_depth_refusal() {
    use purrdf_gts::v2::{
        ContentError, FrameField, MalformedReason, PayloadRefusal, ReadFailure, ReadGraph,
    };
    let outcome = |name: &str| -> (bool, bool) {
        let original = input(name);
        let start = Item::first(&original).unwrap().unwrap().bytes().len();
        let frame = Item::first(&original[start..])
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        assert_eq!(frame.field(FrameField::Content), [0x81, 1], "{name}");
        let file = restamped_with(&original, Some(&[0x81, 2]), &payload_of(&original));
        let ReadGraph::Second(graph) =
            purrdf_gts::v2::read(&file, ReadCapacity::default()).unwrap()
        else {
            panic!("a generation 2 file")
        };
        let depth = graph.frame_failures.iter().any(|failure| {
            matches!(
                failure.failure,
                ReadFailure::PayloadRefusal(PayloadRefusal::NestingDepth)
            )
        });
        let count = graph.frame_failures.iter().any(|failure| {
            matches!(
                &failure.failure,
                ReadFailure::Content(ContentError::Malformed(error))
                    if error.reason == MalformedReason::InconsistentCounts
            )
        });
        (depth, count)
    };
    assert_eq!(
        outcome("nesting-payload.plain-1025-refused.bin"),
        (true, false)
    );
    assert_eq!(
        outcome("nesting-payload.plain-1024-accepted.bin"),
        (false, true)
    );
}

/// P1 section 6.3a, form 2: a forward read folds each frame of the payload
/// vectors as the whole read does, in every chunking, so a payload with an
/// item at depth 1025 is opaque with `exceeds_capacity` in both and the
/// vectors at depth 1024 and 1023 fold.
#[test]
fn the_forward_payload_bound_folds_as_the_whole_read_folds() {
    use purrdf_gts::v2::forward::{Event, FrameFold, OpaqueReason};
    use purrdf_gts::v2::{ReadCapacity, ReadGraph};
    let vectors = purrdf_lex::json::read(PAYLOAD).unwrap();
    let mut refused = 0;
    for case in vectors["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let bytes = input(case["input_file"].as_str().unwrap());
        let ReadGraph::Second(graph) =
            purrdf_gts::v2::read(&bytes, ReadCapacity::default()).unwrap()
        else {
            panic!("{label}: a generation 2 file")
        };
        let whole: Vec<FrameFold> = graph.frame_wire.iter().map(|wire| wire.fold).collect();
        for chunk in [1, 7, bytes.len()] {
            let mut stream = Stream::new(ReadCapacity::default());
            let mut folds = Vec::new();
            for part in bytes.chunks(chunk) {
                stream
                    .feed(part, |event| {
                        if let Event::Fold(frame) = event {
                            folds.push(frame.state);
                        }
                    })
                    .unwrap();
            }
            assert_eq!(folds, whole, "{label}: chunks of {chunk}");
        }
        refused += whole
            .iter()
            .filter(|fold| **fold == FrameFold::Opaque(OpaqueReason::ExceedsCapacity))
            .count();
    }
    assert_eq!(refused, 2, "the plain and the compressed 1025 vectors");
}

/// A segment whose one frame has a broken link, so framing is lost there,
/// followed by `held`: the item that the lookahead of the loss reads.
fn lost_frame_then(held: &[u8]) -> Vec<u8> {
    let mut writer = purrdf_gts::v2::SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"payload", None).unwrap();
    let mut bytes = writer.into_inner();
    // The identifier field starts after the eight bytes that precede it.
    bytes[11 + 8] ^= 0xff;
    bytes.extend_from_slice(held);
    bytes
}

/// An item of `depth` nested arrays around a zero.
fn nested(depth: usize) -> Vec<u8> {
    let mut item = vec![0x81; depth - 1];
    item.push(0);
    item
}

/// Protects P1 section 6.3a in recovery: an item deeper than the bound that
/// a lost frame's lookahead reads ends the read as a nesting finding, in the
/// whole read (the refusal names the item's first byte) and in the forward
/// read (the tail records the depth), not as an error that discards the
/// read. The neighbour, an item at the bound in the same place, is read.
#[test]
fn a_depth_refusal_in_the_lookahead_of_a_loss_is_a_nesting_finding() {
    let deep = lost_frame_then(&nested(1025));
    let at_bound = lost_frame_then(&nested(1024));
    let whole = |bytes: &[u8]| match purrdf_gts::v2::read(bytes, ReadCapacity::default()) {
        Ok(purrdf_gts::v2::ReadGraph::Second(graph)) => Some(graph.item_refusal),
        other => panic!("a generation 2 read, not {:?}", other.err()),
    };
    assert!(
        whole(&deep)
            .flatten()
            .is_some_and(|refusal| refusal.nesting),
        "the item at depth 1025 is refused for its depth"
    );
    assert!(
        whole(&at_bound).flatten().is_none(),
        "the item at depth 1024 is not"
    );
    let forward_tail = |bytes: &[u8]| {
        let mut stream = Stream::new(ReadCapacity::default());
        stream.feed(bytes, |_| {}).unwrap();
        let mut cursor = ResultCursor::default();
        let changes = stream.result_delta(true, &mut cursor, |_| {}).unwrap();
        let mut tail = None;
        for change in changes.iter() {
            if let PointChange::Tail(value) = change {
                tail = value;
            }
        }
        tail
    };
    assert!(
        matches!(
            forward_tail(&deep),
            Some(Tail::NestingDepth { count: 1025, .. })
        ),
        "the forward read records the depth: {:?}",
        forward_tail(&deep)
    );
    assert!(
        !matches!(forward_tail(&at_bound), Some(Tail::NestingDepth { .. })),
        "the item at the bound is read"
    );
}

/// The first item of a file is delimited under the format's nesting limit by
/// the convenience reader exactly as by the bounded reader: an item one level
/// past the limit is refused as a detection depth at the same offset by both,
/// and an item exactly at the limit is not refused for its depth by either.
#[test]
fn the_convenience_reader_bounds_the_first_item_as_the_bounded_reader_does() {
    use purrdf_gts::v2::{ReadFailure, ReadLimits, read_with_limits};
    let mut too_deep = vec![0x81; 1025];
    too_deep.push(0x1c);
    let whole = purrdf_gts::v2::read(&too_deep, ReadCapacity::default()).unwrap_err();
    let bounded = read_with_limits(&too_deep, ReadLimits::default()).unwrap_err();
    assert_eq!(whole.offset, 1024);
    assert_eq!(bounded.offset, 1024);
    let (
        ReadFailure::DetectionDepth {
            required: whole_required,
            limit: whole_limit,
            ..
        },
        ReadFailure::DetectionDepth {
            required: bounded_required,
            limit: bounded_limit,
            ..
        },
    ) = (&whole.failure, &bounded.failure)
    else {
        panic!("both readers refuse the depth: {whole:?} and {bounded:?}");
    };
    assert_eq!(
        (whole_required, whole_limit),
        (bounded_required, bounded_limit)
    );
    assert_eq!((*whole_required, *whole_limit), (1025, 1024));

    let mut at_limit = vec![0x81; 1023];
    at_limit.push(0x00);
    for refusal in [
        purrdf_gts::v2::read(&at_limit, ReadCapacity::default()).err(),
        read_with_limits(&at_limit, ReadLimits::default()).err(),
    ]
    .into_iter()
    .flatten()
    {
        assert!(
            !matches!(refusal.failure, ReadFailure::DetectionDepth { .. }),
            "an item at the limit is not refused for its depth: {refusal:?}"
        );
    }
}
