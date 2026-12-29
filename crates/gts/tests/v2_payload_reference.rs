// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Same-segment payload references (P1 §3.1a): the frozen registry 3
//! reference vectors under the whole and forward readers, and the storage
//! grammar's refusals beside the valid form they neighbour.

use core::num::{NonZeroU64, NonZeroUsize};

use purrdf_gts::v2::forward::{
    BlobRecord, DirectOnlyRefusal, Event, PayloadVerdict, ResultCursor, SegmentProgressChange,
    Stream, Value,
};
use std::borrow::Cow;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::{
    FrameField, FrameRecordFinding, FrameType, Header, Item, Line, LinkState, MalformedReason,
    PackMember, ParityFindingKind, PayloadBudget, PayloadCapacity, PayloadDamage,
    PayloadDamageReason, PayloadOutcome, PayloadRefusal, PayloadReuse, PayloadState,
    PayloadUnchecked, RangeContent, RangeQuery, RangeReason, RangeTarget, RdfFold, RdfGraph,
    ReadCapacity, ReadFailure, ReadGraph, ReuseCounters, SegmentWriteError, SegmentWriter, Term,
    read, read_range,
};
use purrdf_hash::hex;
use purrdf_lex::json;

const REGISTRY: NonZeroU64 = NonZeroU64::MIN.saturating_add(2);

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/v2/P1");

fn load(name: &str) -> Vec<u8> {
    std::fs::read(format!("{DIR}/{name}")).unwrap()
}

struct Case {
    label: String,
    input: Vec<u8>,
    capacity: json::Value,
    registry: u64,
    result: json::Value,
}

impl Case {
    fn read_capacity(&self) -> ReadCapacity {
        capacity(self.capacity["decoded_bytes_per_read"].as_u64().unwrap())
    }
}

fn cases() -> Vec<Case> {
    let text = std::fs::read_to_string(format!("{DIR}/payload-reference.json")).unwrap();
    let document = json::read(&text).unwrap();
    document["cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|case| Case {
            label: case["label"].as_str().unwrap().to_owned(),
            input: load(case["input_file"].as_str().unwrap()),
            capacity: case["capacity"].clone(),
            registry: case["read"]["registry_version"].as_u64().unwrap(),
            result: case["result"].clone(),
        })
        .collect()
}

fn capacity(decoded_bytes_per_read: u64) -> ReadCapacity {
    let mut capacity = ReadCapacity::default();
    capacity.payload.stored_bytes_per_frame = 1 << 26;
    capacity.payload.decoded_bytes_per_frame = 1 << 26;
    capacity.payload.decoded_bytes_per_read = decoded_bytes_per_read;
    capacity
}

fn whole(bytes: &[u8], capacity: ReadCapacity) -> RdfGraph<'_> {
    let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
        panic!("a v2 file")
    };
    graph
}

/// The frame a case judges: item 2 of segment 0 unless it names another.
fn judged(result: &json::Value) -> (u64, usize) {
    (
        result
            .get("segment")
            .and_then(json::Value::as_u64)
            .unwrap_or(0),
        result
            .get("item")
            .and_then(json::Value::as_u64)
            .map_or(2, |item| usize::try_from(item).unwrap()),
    )
}

fn payload_findings(graph: &RdfGraph<'_>, at: (u64, usize)) -> Vec<FrameRecordFinding> {
    graph
        .frame_envelope_findings(at.0, at.1)
        .unwrap()
        .filter(|finding| {
            matches!(
                finding,
                FrameRecordFinding::PayloadDamaged(_) | FrameRecordFinding::PayloadUnchecked(_)
            )
        })
        .collect()
}

fn outcome(graph: &RdfGraph<'_>, at: (u64, usize)) -> PayloadOutcome {
    graph
        .frame_wire
        .iter()
        .find(|wire| (wire.segment, wire.position) == at)
        .unwrap()
        .payload
}

fn damage_reason(name: &str) -> PayloadDamageReason {
    match name {
        "reference_target" => PayloadDamageReason::ReferenceTarget,
        "payload_digest" => PayloadDamageReason::Digest,
        "decoded_length" => PayloadDamageReason::Length,
        other => panic!("unexpected reason {other}"),
    }
}

/// The identifiers of the ordinary frames of the first segment, each linked.
fn identifiers(bytes: &[u8]) -> Vec<String> {
    let opener = Item::first(bytes).unwrap().unwrap();
    let mut predecessor = Header::decode(opener).unwrap().identifier().unwrap();
    let mut rest = &bytes[opener.bytes().len()..];
    let mut identifiers = Vec::new();
    while let Some(item) = Item::first(rest).unwrap() {
        rest = &rest[item.bytes().len()..];
        let Some(frame) = item.frame().unwrap() else {
            break;
        };
        let link = frame.check_link(&predecessor, None, REGISTRY);
        if frame.field(FrameField::Transparent) == [0xf5] {
            continue;
        }
        assert_eq!(link.state, LinkState::Linked);
        predecessor = link.effective_identifier.unwrap();
        identifiers.push(hex::encode(&predecessor));
    }
    identifiers
}

fn assert_verified(case: &Case, graph: &RdfGraph<'_>) {
    let at = judged(&case.result);
    assert_eq!(
        outcome(graph, at),
        PayloadOutcome::Verified,
        "{}",
        case.label
    );
    assert!(payload_findings(graph, at).is_empty(), "{}", case.label);
    let wire = graph
        .frame_wire
        .iter()
        .find(|wire| (wire.segment, wire.position) == at)
        .unwrap();
    assert_eq!(wire.stored, None, "stored is absent: {}", case.label);
    let Some(decoded) = case.result["decoded_hex"].as_str() else {
        return;
    };
    // A verified payload's digest is the declared one, so the declaration
    // over the frozen bytes fixes the decoded bytes.
    let decoded = hex::decode(decoded).unwrap();
    let frame = nth_frame(&case.input, at.1);
    assert_eq!(
        frame.field(FrameField::PayloadDigest)[2..],
        purrdf_hash::blake3::derive_key("gts2 payload", &decoded)
    );
    let expected: Vec<String> = case.result["identifiers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|identifier| identifier.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(identifiers(&case.input), expected, "{}", case.label);
    let committed = case.result["committed_frames"].as_u64().unwrap();
    assert_eq!(
        graph.segment_durability[0].committed_frames, committed,
        "whole read: {}",
        case.label
    );
    assert_eq!(
        forward_committed(&case.input, case.read_capacity()),
        committed,
        "forward read: {}",
        case.label
    );
}

/// The ordinary frames through the last commit of segment 0, as the forward
/// reader settles them at the end of its input.
fn forward_committed(bytes: &[u8], capacity: ReadCapacity) -> u64 {
    let mut stream = Stream::new(capacity);
    stream.feed(bytes, |_| {}).unwrap();
    let changes = stream
        .result_delta(true, &mut ResultCursor::default(), |_| {})
        .unwrap();
    changes
        .segments()
        .find_map(|change| match change {
            SegmentProgressChange::Set(progress) if progress.authentication.segment == 0 => {
                Some(progress.committed_frames)
            }
            _ => None,
        })
        .expect("segment 0 is readable")
}

fn nth_frame(bytes: &[u8], position: usize) -> purrdf_gts::v2::FrameEnvelope<'_> {
    let mut rest = bytes;
    for _ in 0..position {
        rest = &rest[Item::first(rest).unwrap().unwrap().bytes().len()..];
    }
    Item::first(rest)
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap()
}

/// The forward reader's verdicts of every folded frame.
fn forward(bytes: &[u8], capacity: ReadCapacity) -> Vec<((u64, u64), PayloadVerdict)> {
    let mut stream = Stream::new(capacity);
    let mut verdicts = Vec::new();
    stream
        .feed(bytes, |event| {
            if let Event::Fold(fold) = event {
                verdicts.push(((fold.segment, fold.position), fold.checks.payload));
            }
        })
        .unwrap();
    verdicts
}

#[test]
fn every_frozen_registry_three_reference_case_reads_as_specified() {
    let all = cases();
    let current: Vec<_> = all.iter().filter(|case| case.registry == 3).collect();
    assert_eq!(current.len(), 13);
    for case in current {
        let graph = whole(&case.input, case.read_capacity());
        let at = judged(&case.result);
        match case.result["payload"].as_str() {
            Some("verified") => assert_verified(case, &graph),
            Some("damaged") => {
                assert_eq!(
                    outcome(&graph, at),
                    PayloadOutcome::Damaged,
                    "{}",
                    case.label
                );
                let reason = case.result["finding"][1].as_str().unwrap();
                let verdict = match damage_reason(reason) {
                    PayloadDamageReason::ReferenceTarget => PayloadVerdict::ReferenceTarget,
                    PayloadDamageReason::Digest => PayloadVerdict::PayloadDigest,
                    _ => PayloadVerdict::DecodedLength,
                };
                let forward_at = (at.0, at.1 as u64);
                assert!(
                    forward(&case.input, case.read_capacity()).contains(&(forward_at, verdict)),
                    "forward {}",
                    case.label
                );
                assert_eq!(
                    payload_findings(&graph, at),
                    [FrameRecordFinding::PayloadDamaged(damage_reason(reason))],
                    "{}",
                    case.label
                );
            }
            _ => {
                assert_eq!(case.label, "short-at-reference");
                assert_eq!(
                    outcome(&graph, at),
                    PayloadOutcome::Unchecked(PayloadUnchecked::ExceedsCapacity)
                );
                assert_eq!(
                    payload_findings(&graph, at),
                    [FrameRecordFinding::PayloadUnchecked(
                        PayloadRefusal::TotalDecoded(256)
                    )]
                );
            }
        }
        match case.label.as_str() {
            "reference-whole-and-forward" => {
                let verdicts = forward(&case.input, case.read_capacity());
                assert!(verdicts.contains(&((0, 2), PayloadVerdict::Verified)));
            }
            "parity" => {
                assert!(
                    graph
                        .frame_wire
                        .iter()
                        .any(|wire| wire.frame_type == Some(FrameType::Parity as u64))
                );
                assert!(
                    graph
                        .frame_wire
                        .iter()
                        .filter(|wire| wire.frame_type == Some(FrameType::Parity as u64))
                        .all(|wire| graph
                            .frame_parity_findings(wire.segment, wire.position)
                            .unwrap()
                            .next()
                            .is_none())
                );
            }
            "repair" => {
                let target = (0, 1);
                assert_eq!(outcome(&graph, target), PayloadOutcome::Damaged);
                let repaired = graph.repaired.as_deref().unwrap();
                assert_eq!(
                    hex::encode(&purrdf_hash::sha2::Sha256::digest(repaired)),
                    case.result["repaired_sha256"].as_str().unwrap()
                );
                let fresh = whole(repaired, case.read_capacity());
                assert_eq!(outcome(&fresh, at), PayloadOutcome::Verified);
            }
            _ => {}
        }
    }
}

/// A reference and its direct form read alike under both readers: the same
/// verified bytes, identifiers and commit, with the reference smaller.
#[test]
fn a_reference_reads_like_its_direct_form_and_is_smaller() {
    let direct = load("payload-reference.direct.bin");
    let reference = load("payload-reference.reference.bin");
    assert!(reference.len() < direct.len());
    assert_eq!(identifiers(&direct), identifiers(&reference));
    let capacity = capacity(1 << 36);
    let summary = |bytes: &[u8]| {
        let graph = whole(bytes, capacity);
        graph
            .frame_wire
            .iter()
            .map(|wire| (wire.position, wire.link, wire.payload))
            .collect::<Vec<_>>()
    };
    assert_eq!(summary(&direct), summary(&reference));
    assert_eq!(forward(&direct, capacity), forward(&reference, capacity));
}

/// Direct-only reads deliver the same verified units and commits, and stop
/// on a reference before delivering the referenced unit.
#[test]
fn a_direct_only_stream_verifies_blobs_and_refuses_references() {
    let payload = [0x31; 128];
    let write = |mut writer: SegmentWriter<Vec<u8>>| {
        writer.add_blob(&payload, None).unwrap();
        writer.add_blob(&payload, None).unwrap();
        writer.add_commit().unwrap();
        writer.into_inner()
    };
    let direct = write(SegmentWriter::new(Vec::new()).unwrap());
    let reference =
        write(SegmentWriter::new_reusing(Vec::new(), PayloadReuse::new(16, 1 << 16)).unwrap());
    let capacity = ReadCapacity::default();
    let read = |mut stream: Stream<'_>, bytes: &[u8]| {
        let mut units = Vec::new();
        let result = bytes.chunks(17).try_for_each(|chunk| {
            stream.feed(chunk, |event| {
                if let Event::Arrival(_, Value::Blob(BlobRecord::Unit { bytes, .. })) = event {
                    units.push(bytes.to_vec());
                }
            })
        });
        (units, stream.sealed_end(), result)
    };
    let (units, end, result) = read(Stream::direct_only(capacity), &direct);
    result.unwrap();
    let (ordinary, ordinary_end, result) = read(Stream::new(capacity), &reference);
    result.unwrap();
    assert_eq!(units.len(), 2);
    assert_eq!(units, ordinary);
    assert_eq!(end, Some(direct.len() as u64));
    assert_eq!(ordinary_end, Some(reference.len() as u64));

    let older = include_bytes!("fixtures/v2/P2/registry__signature__unknown.bin");
    let (older_units, older_end, result) = read(Stream::direct_only(capacity), older);
    result.unwrap();
    let (ordinary_units, ordinary_end, result) = read(Stream::new(capacity), older);
    result.unwrap();
    assert_eq!(older_units.len(), 1);
    assert_eq!((older_units, older_end), (ordinary_units, ordinary_end));

    let opener = Item::first(&reference).unwrap().unwrap().bytes().len();
    let first = Item::first(&reference[opener..])
        .unwrap()
        .unwrap()
        .bytes()
        .len();
    let (accepted, end, refused) = read(Stream::direct_only(capacity), &reference);
    assert_eq!(accepted, units[..1]);
    assert_eq!(end, None);
    assert!(matches!(
        refused,
        Err(ReadFailure::DirectOnly {
            offset,
            reason: DirectOnlyRefusal::Reference(0),
        }) if offset == (opener + first) as u64
    ));
}

/// A direct-only stream reads every frame that is judged without earlier
/// payloads as the ordinary stream does, with the same events in the same
/// order: RDF 1.2 rows, chunked and packed blobs, parity and a closing index.
#[test]
fn a_direct_only_stream_reads_direct_frames_like_the_ordinary_stream() {
    let mut fold = rdf_fold(3);
    let [name, predicate, object] = ["r", "q", "g"].map(|local| {
        fold.intern_term(Term::Iri(Cow::Owned(format!(
            "https://example.org/{local}"
        ))))
        .unwrap()
    });
    let triple = fold
        .intern_term(Term::Triple([name, predicate, object]))
        .unwrap();
    for line in [
        Line::ReifierBinding([name, triple], None),
        Line::Annotation([name, predicate, object], NonZeroU64::MIN, None),
        Line::EmptyGraph(object),
    ] {
        fold.add_line(line).unwrap();
    }
    let mut chunked = SegmentWriter::new_with_parity(Vec::new()).unwrap();
    chunked
        .add_chunked_blob(&noise(600 << 10, 0x0dd5), None)
        .unwrap();
    let member = |bytes| PackMember::Blob {
        bytes,
        media_type: None,
    };
    chunked
        .add_pack(&[member(b"one"), member(b"two")], NonZeroUsize::MAX)
        .unwrap();
    chunked.add_rdf(&fold).unwrap();
    chunked.add_commit().unwrap();
    let mut indexed = SegmentWriter::new_structural_indexed(Vec::new()).unwrap();
    indexed.add_blob(b"indexed unit", None).unwrap();
    indexed.add_rdf(&fold).unwrap();
    indexed.add_commit().unwrap();
    indexed
        .close_indexed(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();

    let mut types = std::collections::BTreeSet::new();
    for bytes in [chunked.into_inner(), indexed.into_inner()] {
        let mut events = |mut stream: Stream<'_>| {
            let mut events = Vec::new();
            stream
                .feed(&bytes, |event| {
                    if let Event::Fold(frame) = &event {
                        assert_eq!(frame.checks.payload, PayloadVerdict::Verified);
                        types.extend(frame.frame_type);
                    }
                    events.push(format!("{event:?}"));
                })
                .unwrap();
            events
        };
        let direct = events(Stream::direct_only(ReadCapacity::default()));
        assert_eq!(direct, events(Stream::new(ReadCapacity::default())));
    }
    let expected = [
        FrameType::Terms,
        FrameType::Quads,
        FrameType::ReifierBindings,
        FrameType::Annotations,
        FrameType::EmptyGraphs,
        FrameType::Chunk,
        FrameType::Blob,
        FrameType::Recipe,
        FrameType::Pack,
        FrameType::Commit,
        FrameType::StructuralIndex,
    ];
    // Parity frames fold to no event in either reader; the event equality
    // above covers them.
    let expected: std::collections::BTreeSet<u64> = expected.map(|kind| kind as u64).into();
    assert_eq!(types, expected);
}

fn check(bytes: &[u8]) -> (Option<MalformedReason>, PayloadState<'_>) {
    let opener = Item::first(bytes).unwrap().unwrap();
    let header = Header::decode(opener).unwrap();
    let mut rest = &bytes[opener.bytes().len()..];
    let mut predecessor = header.identifier().unwrap();
    for _ in 0..1 {
        let item = Item::first(rest).unwrap().unwrap();
        predecessor = item
            .frame()
            .unwrap()
            .unwrap()
            .check_link(&predecessor, None, REGISTRY)
            .effective_identifier
            .unwrap();
        rest = &rest[item.bytes().len()..];
    }
    let frame = Item::first(rest)
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let checked = frame
        .check(
            &predecessor,
            None,
            REGISTRY,
            &mut PayloadBudget::new(PayloadCapacity {
                stored_bytes_per_frame: 1 << 26,
                decoded_bytes_per_frame: 1 << 26,
                decoded_bytes_per_read: 1 << 36,
            }),
        )
        .unwrap();
    (
        checked.malformed.map(|error| error.reason),
        checked.payload.state,
    )
}

/// Replace the first occurrence of `from` after the opener with `to`.
fn edit(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let at = bytes
        .windows(from.len())
        .position(|window| window == from)
        .unwrap();
    [&bytes[..at], to, &bytes[at + from.len()..]].concat()
}

/// P1-40b forbids an ineligible type, a zero length or nonempty bytes.
/// The well-formed reference reaches the target lookup.
#[test]
fn reference_grammar_refuses_each_forbidden_form_and_keeps_the_valid_one() {
    let bytes = load("payload-reference.reference.bin");
    // The referring frame's storage and empty payload.
    let storage = [0x82, 3, 0, 0x40];
    let (malformed, state) = check(&bytes);
    assert_eq!(malformed, None);
    assert!(matches!(
        state,
        PayloadState::Damaged(PayloadDamage::ReferenceTarget)
    ));

    // The referring frame begins at this offset.
    let referring = 254;
    assert_eq!(bytes[referring..referring + 3], [0x8b, 2, 8]);
    let in_referring = |from: &[u8], to: &[u8]| {
        [&bytes[..referring], &edit(&bytes[referring..], from, to)].concat()
    };
    for (label, edited) in [
        (
            "nonempty bytes",
            edit(&bytes, &storage, &[0x82, 3, 0, 0x41, 0]),
        ),
        // Frame type 14 (commit) at element 1.
        (
            "ineligible type",
            in_referring(&[0x8b, 2, 8], &[0x8b, 2, 14]),
        ),
        // `decoded_length` 0 in place of 128.
        (
            "zero length",
            in_referring(&[0x18, 0x80, 0x58, 0x20], &[0, 0x58, 0x20]),
        ),
    ] {
        let (malformed, state) = check(&edited);
        assert_eq!(
            malformed,
            Some(MalformedReason::ForbiddenCombination),
            "{label}"
        );
        assert!(
            matches!(state, PayloadState::Damaged(PayloadDamage::Malformed)),
            "{label}"
        );
    }
}

fn rdf_fold(rows: u32) -> RdfFold {
    let mut fold = RdfFold::default();
    let predicate = fold
        .intern_term(Term::Iri(Cow::Borrowed("https://example.org/p")))
        .unwrap();
    for index in 0..rows {
        let subject = fold
            .intern_term(Term::Iri(Cow::Owned(format!(
                "https://example.org/s/{index}"
            ))))
            .unwrap();
        fold.add_line(Line::Quad([subject, predicate, subject], None))
            .unwrap();
    }
    fold
}

/// Deterministic incompressible bytes.
fn noise(length: usize, mut state: u64) -> Vec<u8> {
    (0..length)
        .map(|_| purrdf_hash::mix::splitmix64_next(&mut state).to_le_bytes()[0])
        .collect()
}

type Opener = fn(Vec<u8>, PayloadReuse) -> Result<SegmentWriter<Vec<u8>>, SegmentWriteError>;

/// The three live writers, each electing reuse before its opener.
const OPENERS: [(&str, Opener); 3] = [
    ("new", SegmentWriter::new_reusing),
    ("new_with_parity", SegmentWriter::new_with_parity_reusing),
    ("new_live", SegmentWriter::new_live_reusing),
];

/// A segment whose second blob repeats the first one's chunks and whose
/// second fold repeats the first one's rows.
fn reused_segment(reuse: PayloadReuse) -> (Vec<u8>, ReuseCounters) {
    reused_segment_with(SegmentWriter::new_reusing(Vec::new(), reuse).unwrap())
}

fn reused_segment_with(mut writer: SegmentWriter<Vec<u8>>) -> (Vec<u8>, ReuseCounters) {
    let data = noise(600 << 10, 0x0dd5);
    writer.add_chunked_blob(&data, None).unwrap();
    let mut longer = data;
    longer.extend_from_slice(b"a different tail");
    writer.add_chunked_blob(&longer, None).unwrap();
    let fold = rdf_fold(40);
    writer.add_rdf(&fold).unwrap();
    writer.add_commit().unwrap();
    writer.add_rdf(&fold).unwrap();
    writer.add_commit().unwrap();
    let counters = writer.reuse_counters().unwrap();
    (writer.into_inner(), counters)
}

/// The whole read of a written segment: its frames, blobs and fold, every
/// payload verified and nothing failed.
fn read_back(bytes: &[u8]) -> (Vec<(usize, LinkState, PayloadOutcome)>, String) {
    let graph = whole(bytes, ReadCapacity::default());
    assert!(graph.frame_failures.is_empty());
    let frames: Vec<_> = graph
        .frame_wire
        .iter()
        .map(|wire| (wire.position, wire.link, wire.payload))
        .collect();
    assert!(
        frames
            .iter()
            .all(|frame| frame.1 == LinkState::Linked && frame.2 == PayloadOutcome::Verified)
    );
    let blobs: Vec<_> = graph.blobs.iter().map(|blob| format!("{blob:?}")).collect();
    (frames, format!("{blobs:?} {:?}", graph.rdf))
}

/// Writer deduplication changes storage alone: with reuse and without it
/// (the same registry three opener), both readers see the same records,
/// identifiers and commits, and the deduplicated segment is strictly
/// smaller. The filter changes no byte and only saves index probes.
#[test]
fn reuse_keeps_every_record_and_identifier_and_shrinks_the_segment() {
    let (direct, none) = reused_segment(PayloadReuse::new(0, 0));
    let election = PayloadReuse::new(1 << 10, 1 << 22);
    let (reused, counters) = reused_segment(election.with_filter_reservation(1 << 12));
    assert_eq!(none.reused, 0);
    assert!(counters.reused >= 2, "{counters:?}");
    assert_eq!(counters.collisions, 0);
    assert!(reused.len() < direct.len());
    assert_eq!(identifiers(&direct), identifiers(&reused));
    assert_eq!(read_back(&direct), read_back(&reused));
    let capacity = ReadCapacity::default();
    let verdicts = forward(&reused, capacity);
    assert!(
        verdicts
            .iter()
            .all(|(_, verdict)| *verdict == PayloadVerdict::Verified)
    );
    assert_eq!(forward(&direct, capacity), verdicts);

    // A chunk referenced by the second recipe must resolve on the caller's
    // spool. Repeating it directly must occupy the same amount of scratch.
    let mut expected = noise(600 << 10, 0x0dd5);
    expected.extend_from_slice(b"a different tail");
    let name = purrdf_gts::v2::ValueName::of(&expected);
    let mut scratch = vec![0; 256 << 10];
    let mut extract = |bytes: &[u8], spool: &mut std::io::Cursor<Vec<u8>>, output: &mut Vec<u8>| {
        purrdf_gts::v2::forward::read_committed_blob(
            bytes,
            spool,
            output,
            name,
            capacity,
            NonZeroUsize::new(1024).unwrap(),
            &mut scratch,
        )
    };
    let mut sizes = Vec::new();
    for bytes in [&direct, &reused] {
        let mut spool = std::io::Cursor::new(Vec::new());
        let mut output = Vec::new();
        assert_eq!(extract(bytes, &mut spool, &mut output).unwrap(), name);
        assert_eq!(output, expected);
        sizes.push(spool.into_inner().len());
    }
    assert_eq!(sizes[0], sizes[1]);

    let (filtered, with_filter) = reused_segment(election.with_filter(1 << 12));
    assert_eq!(filtered, reused);
    assert_eq!(with_filter.offered, counters.offered);
    assert_eq!(with_filter.reused, counters.reused);
    assert!(
        with_filter.lookups < counters.lookups,
        "{with_filter:?} {counters:?}"
    );
}

/// A negative filter answer skips table lookup before the write. The public
/// counter still records the insertion check after the write.
#[test]
fn a_negative_filter_answer_costs_only_the_post_write_insertion_probe() {
    let mut writer = SegmentWriter::new_reusing(
        Vec::new(),
        PayloadReuse::new(1 << 10, 1 << 22).with_filter(1 << 12),
    )
    .unwrap();
    writer
        .add_chunked_blob(&noise(300 << 10, 0x5eed), None)
        .unwrap();
    let counters = writer.reuse_counters().unwrap();
    assert_eq!(counters.reused, 0, "every payload is a first occurrence");
    assert_eq!(counters.filter_false_positives, 0);
    assert_eq!(
        counters.lookups, counters.offered,
        "each payload needs only the insertion check: {counters:?}"
    );
}

/// Each live writer named by the contract elects reuse before its opener,
/// alone and with compression: against the same writer without reuse, the
/// segment keeps its identifiers and records and is strictly smaller. The
/// parity writer's spans still verify once references shrink them.
#[test]
fn every_live_writer_elects_reuse_with_and_without_compression() {
    use purrdf_gts::v2::FrameCompression;
    for (label, open) in OPENERS {
        for compressed in [false, true] {
            let write = |reuse| {
                let mut writer = open(Vec::new(), reuse).unwrap();
                if compressed {
                    writer = writer.compressed(FrameCompression::level(3).unwrap());
                }
                if label != "new" {
                    // Unique content past one four MiB span gives the
                    // parity writers a completed span.
                    writer
                        .add_chunked_blob(&noise(5 << 20, 0x5eed), None)
                        .unwrap();
                }
                reused_segment_with(writer)
            };
            let (direct, _) = write(PayloadReuse::new(0, 0));
            let (reused, counters) = write(PayloadReuse::new(1 << 10, 1 << 24));
            let context = format!("{label}, compressed {compressed}");
            assert!(counters.reused >= 2, "{context}: {counters:?}");
            assert!(reused.len() < direct.len(), "{context}");
            assert_eq!(identifiers(&direct), identifiers(&reused), "{context}");
            assert_eq!(read_back(&direct), read_back(&reused), "{context}");
            let graph = whole(&reused, ReadCapacity::default());
            // A writer that is not closed leaves its open span unprotected;
            // every completed span verifies.
            assert!(
                graph
                    .parity_findings
                    .iter()
                    .all(|finding| matches!(finding.kind, ParityFindingKind::UnprotectedTail(_))),
                "{context}: {:?}",
                graph.parity_findings
            );
            assert_eq!(graph.profile_violations, [], "{context}");
            let parity = graph
                .frame_wire
                .iter()
                .any(|wire| wire.frame_type == Some(FrameType::Parity as u64));
            assert_eq!(parity, label != "new", "{context}");
        }
    }
}

/// A filter too small for its payloads answers positive for payloads the
/// index lacks: each such probe is counted and the payload is written in
/// full, so the output stays byte-identical to the writer without a filter.
#[test]
fn a_forced_filter_false_positive_still_writes_the_payload_in_full() {
    let write = |reuse| {
        let mut writer = SegmentWriter::new_reusing(Vec::new(), reuse).unwrap();
        for seed in 0..96 {
            writer
                .add_chunked_blob(&noise(200 << 10, 0x1000 + seed), None)
                .unwrap();
        }
        let repeated = noise(300 << 10, 0x77);
        writer.add_chunked_blob(&repeated, None).unwrap();
        let mut longer = repeated;
        longer.push(9);
        writer.add_chunked_blob(&longer, None).unwrap();
        writer.add_commit().unwrap();
        let counters = writer.reuse_counters().unwrap();
        let retained = writer.reuse_retained().unwrap();
        (writer.into_inner(), counters, retained)
    };
    let election = PayloadReuse::new(1 << 12, 1 << 30);
    let (plain, unfiltered, without) = write(election.with_filter_reservation(64));
    // One 64-byte block for thousands of entries: most bits are set.
    let small = election.with_filter(64);
    assert_eq!(small.filter_layout().unwrap().bytes, 64);
    let (filtered, counters, retained) = write(small);
    assert!(counters.filter_false_positives > 0, "{counters:?}");
    assert_eq!(counters.reused, unfiltered.reused);
    assert!(unfiltered.reused > 0);
    assert_eq!(filtered, plain);
    assert_eq!(read_back(&filtered), read_back(&plain));
    assert_eq!((retained.filter_bytes, without.filter_bytes), (64, 0));
    assert!(retained.index_bytes > 0);
}

/// The same filter reservation gives the same wire output at the exact
/// payload-copy ceiling and after it fills. A filter-free election without
/// a reservation retains its full copy budget.
#[test]
fn filter_modes_keep_the_same_wire_at_and_past_the_copy_limit() {
    let first = noise(128, 0x99);
    let second = noise(64, 0x98);
    let write = |reuse, payloads: &[&[u8]]| {
        let mut writer = SegmentWriter::new_reusing(Vec::new(), reuse).unwrap();
        for payload in payloads {
            writer.add_blob(payload, None).unwrap();
            writer.add_blob(payload, None).unwrap();
        }
        let counters = writer.reuse_counters().unwrap();
        let retained = writer.reuse_retained().unwrap();
        (writer.into_inner(), counters, retained)
    };
    let index = PayloadReuse::new(2, 192);
    let payloads: &[&[u8]] = &[&first, &second];
    for (payloads, omitted) in [(&payloads[..1], 0), (payloads, 2)] {
        let (reserved, without, without_retained) =
            write(index.with_filter_reservation(64), payloads);
        let (filtered, with, with_retained) = write(index.with_filter(64), payloads);
        assert_eq!(filtered, reserved);
        assert_eq!((with.reused, without.reused), (1, 1));
        assert_eq!((with.not_indexed, without.not_indexed), (omitted, omitted));
        assert_eq!(with_retained.index_bytes, without_retained.index_bytes);
        assert_eq!(
            (with_retained.filter_bytes, without_retained.filter_bytes),
            (64, 0)
        );
    }
    let (_, counters, retained) = write(index, payloads);
    assert_eq!((counters.reused, counters.not_indexed), (2, 0));
    assert_eq!(retained.filter_bytes, 0);
}

/// The public frame record encoder refuses a caller's inherited payload
/// refusal before it writes, since only the target carries that finding,
/// and still encodes a direct refusal.
#[test]
fn a_frame_record_refuses_an_inherited_refusal_and_encodes_a_direct_one() {
    use purrdf_gts::v2::FrameRecordParts;
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("generation two");
    };
    let [frame] = graph.frame_wire.as_slice() else {
        panic!("one frame");
    };
    let record = |finding| {
        let mut record = Vec::new();
        let result = frame.write_read_result(
            FrameRecordParts {
                signatures: &[],
                rebuilds: &[],
                findings: &[FrameRecordFinding::PayloadUnchecked(finding)],
            },
            &mut record,
        );
        (result.map_err(|error| error.kind()), record)
    };
    let (refused, written) = record(PayloadRefusal::Inherited {
        position: 0,
        unknown_codec: false,
    });
    assert_eq!(refused, Err(std::io::ErrorKind::InvalidInput));
    assert_eq!(written, [0_u8; 0]);
    let (encoded, written) = record(PayloadRefusal::UnknownStorage(9));
    assert_eq!(encoded, Ok(()));
    assert_ne!(written, [0_u8; 0]);
}

/// A sink that refuses every write once `refuse` is set.
struct Gate {
    bytes: Vec<u8>,
    refuse: std::rc::Rc<core::cell::Cell<bool>>,
}

impl std::io::Write for Gate {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.refuse.get() {
            return Err(std::io::Error::other("refused"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A repeat counts as reused only once its reference frame is written: a
/// sink that refuses the reference leaves the reuse counters as they were,
/// and the same repeat written to an accepting sink counts once.
#[test]
fn a_refused_reference_write_is_not_counted_as_reused() {
    for refuse_reference in [true, false] {
        let refuse = std::rc::Rc::new(core::cell::Cell::new(false));
        let sink = Gate {
            bytes: Vec::new(),
            refuse: std::rc::Rc::clone(&refuse),
        };
        let mut writer = SegmentWriter::new_reusing(sink, PayloadReuse::new(16, 1 << 16)).unwrap();
        let payload = noise(128, 0x42);
        writer.add_blob(&payload, None).unwrap();
        refuse.set(refuse_reference);
        let written = writer.add_blob(&payload, None);
        assert_eq!(written.is_err(), refuse_reference);
        let counters = writer.reuse_counters().unwrap();
        let expected = if refuse_reference { (0, 0) } else { (1, 128) };
        assert_eq!((counters.reused, counters.reused_bytes), expected);
    }
}

/// The reuse index is allocated before the registry three opener: a filter
/// the allocator refuses fails each reusing constructor with nothing
/// written, and an allocatable election writes the opener.
#[test]
fn a_refused_reuse_allocation_writes_no_opener() {
    let refused = PayloadReuse::new(usize::MAX, u64::MAX).with_filter(u64::MAX);
    let mut sink = Vec::new();
    assert!(SegmentWriter::new_reusing(&mut sink, refused).is_err());
    assert!(SegmentWriter::new_with_parity_reusing(&mut sink, refused).is_err());
    assert!(SegmentWriter::new_live_reusing(&mut sink, refused).is_err());
    assert_eq!(sink, [0_u8; 0]);
    SegmentWriter::new_reusing(&mut sink, PayloadReuse::new(16, 1 << 16)).unwrap();
    assert_ne!(sink, [0_u8; 0]);
}

/// A full index writes later payloads directly and never fails: the
/// segment stays readable and keeps its identifiers.
#[test]
fn a_bounded_index_degrades_to_direct_storage() {
    let (direct, _) = reused_segment(PayloadReuse::new(0, 0));
    let (bounded, counters) = reused_segment(PayloadReuse::new(1, 1 << 22));
    assert!(counters.not_indexed > 0);
    assert_eq!(identifiers(&direct), identifiers(&bounded));
    assert_eq!(read_back(&direct), read_back(&bounded));
}

/// Ordinary and indexed writers can elect reuse before the first frame.
#[test]
fn reuse_election_precedes_the_first_frame() {
    let reuse = PayloadReuse::new(16, 1 << 16);
    assert!(
        SegmentWriter::new(Vec::new())
            .unwrap()
            .reusing_payloads(reuse)
            .is_ok()
    );
    let mut written = SegmentWriter::new_structural_indexed(Vec::new()).unwrap();
    written.add_blob(b"first", None).unwrap();
    assert!(matches!(
        written.reusing_payloads(reuse),
        Err(SegmentWriteError::ReuseElection)
    ));
    assert!(
        SegmentWriter::new_structural_indexed(Vec::new())
            .unwrap()
            .reusing_payloads(reuse)
            .is_ok()
    );
}

/// A structurally closed segment with references answers a sparse read by
/// range as its direct form does, resolving each reference through its
/// earlier target.
#[test]
fn a_sparse_read_resolves_references_like_the_direct_form() {
    let closed = |reuse: PayloadReuse| {
        let mut writer = SegmentWriter::new_structural_indexed(Vec::new())
            .unwrap()
            .reusing_payloads(reuse)
            .unwrap();
        let fold = rdf_fold(40);
        writer.add_rdf(&fold).unwrap();
        writer.add_commit().unwrap();
        writer.add_rdf(&fold).unwrap();
        writer.add_commit().unwrap();
        writer
            .close_indexed(
                Limit::new(0),
                &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            )
            .unwrap();
        let reused = writer.reuse_counters().unwrap().reused;
        (writer.into_inner(), reused)
    };
    let (direct, _) = closed(PayloadReuse::new(0, 0));
    let (reused, count) = closed(PayloadReuse::new(1 << 10, 1 << 22));
    assert!(count > 0);
    assert!(reused.len() < direct.len());
    // The scope's offsets differ with the segment's size; the rows do not.
    let rows = |bytes: &[u8]| {
        let query = RangeQuery {
            segment_end: bytes.len() as u64,
            target: RangeTarget::Graph(None),
            suppression: false,
        };
        let answer = read_range(
            bytes.len() as u64,
            query,
            ReadCapacity::default(),
            |at, into| {
                let at = usize::try_from(at).unwrap();
                into.copy_from_slice(&bytes[at..at + into.len()]);
                Ok(())
            },
        )
        .unwrap();
        let Ok(RangeContent::Graph(graph)) = answer.outcome else {
            panic!("a graph answer: {:?}", answer.outcome.err());
        };
        format!("{:?}", graph.rows)
    };
    let direct_rows = rows(&direct);
    assert_eq!(rows(&reused), direct_rows);
    assert!(direct_rows.len() > 64, "the answer carries rows");
}

/// A sparse unit query admits the header of a stored reference among the
/// frames it scans: the repeated blob answers with both occurrences, the
/// reference resolved through its target, and a query for another digest
/// passes the reference's header to answer its own unit.
#[test]
fn a_sparse_unit_query_reads_past_and_through_a_stored_reference() {
    let mut writer = SegmentWriter::new_structural_indexed(Vec::new())
        .unwrap()
        .reusing_payloads(PayloadReuse::new(16, 1 << 16))
        .unwrap();
    let repeated = noise(128, 3);
    let other = noise(96, 5);
    let digest = writer.add_blob(&repeated, None).unwrap();
    writer.add_blob(&repeated, None).unwrap();
    let other_digest = writer.add_blob(&other, None).unwrap();
    writer.add_commit().unwrap();
    writer
        .close_indexed(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    assert_eq!(writer.reuse_counters().unwrap().reused, 1);
    let bytes = writer.into_inner();
    let units = |digest: &[u8]| {
        let query = RangeQuery {
            segment_end: bytes.len() as u64,
            target: RangeTarget::Unit(digest),
            suppression: false,
        };
        let answer = read_range(
            bytes.len() as u64,
            query,
            ReadCapacity::default(),
            |at, into| {
                let at = usize::try_from(at).unwrap();
                into.copy_from_slice(&bytes[at..at + into.len()]);
                Ok(())
            },
        )
        .unwrap();
        let Ok(RangeContent::Units(units)) = answer.outcome else {
            panic!("a unit answer: {:?}", answer.outcome.err());
        };
        units
            .into_iter()
            .map(|unit| (unit.position, unit.bytes))
            .collect::<Vec<_>>()
    };
    let found = units(&digest);
    assert_eq!(found.len(), 2);
    assert!(found.iter().all(|(_, unit)| *unit == repeated));
    assert_eq!(
        units(&other_digest)
            .into_iter()
            .map(|(_, unit)| unit)
            .collect::<Vec<_>>(),
        [other]
    );
}

/// A reader of one frame at a recorded position has no earlier frame of
/// its segment, so a reference there is refused by a typed error naming
/// the reference target, while the direct first occurrence reads.
#[test]
fn a_single_frame_read_refuses_a_reference_and_reads_its_target() {
    let mut writer = SegmentWriter::new_reusing(Vec::new(), PayloadReuse::new(16, 1 << 20))
        .unwrap()
        .recording_positions();
    writer.add_blob(b"repeated value", None).unwrap();
    let data = noise(600 << 10, 7);
    writer.add_chunked_blob(&data, None).unwrap();
    let mut longer = data;
    longer.push(1);
    writer.add_chunked_blob(&longer, None).unwrap();
    writer.add_commit().unwrap();
    let positions = writer.take_frame_positions().unwrap();
    let bytes = writer.into_inner();
    let mut refused = 0;
    let mut read = 0;
    for position in positions
        .iter()
        .filter(|p| p.frame_type == FrameType::Chunk)
    {
        let at = usize::try_from(position.offset).unwrap();
        let frame = &bytes[at..at + usize::try_from(position.length).unwrap()];
        let reference = frame.windows(4).any(|w| w[0] == 0x82 && w[1] == 3);
        match purrdf_gts::v2::forward::read_frame_at(
            &mut std::io::Cursor::new(&bytes),
            position.offset,
            NonZeroU64::new(3).unwrap(),
            ReadCapacity::default(),
            |_, _| {},
        ) {
            Err(purrdf_gts::v2::forward::FrameAtError::Payload(PayloadDamage::ReferenceTarget)) => {
                assert!(reference);
                refused += 1;
            }
            Ok(_) => read += 1,
            Err(other) => panic!("unexpected {other:?}"),
        }
    }
    assert!(refused > 0 && read > 0);
}

/// A sink that refuses only its `limit`th write call, counting every call and
/// keeping the bytes it accepted.
struct Budget {
    calls: std::rc::Rc<core::cell::Cell<usize>>,
    written: std::rc::Rc<core::cell::RefCell<Vec<u8>>>,
    limit: usize,
}

impl std::io::Write for Budget {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let call = self.calls.get();
        self.calls.set(call + 1);
        if call == self.limit {
            return Err(std::io::Error::other("refused"));
        }
        self.written.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The frame types of the complete items of a written segment after its
/// opener, and the bytes left over by a final incomplete item.
fn written_frame_types(bytes: &[u8]) -> (Vec<u8>, usize) {
    let opener = Item::first(bytes).unwrap().unwrap();
    let mut rest = &bytes[opener.bytes().len()..];
    let mut types = Vec::new();
    while let Ok(Some(item)) = Item::first(rest) {
        rest = &rest[item.bytes().len()..];
        types.push(item.frame().unwrap().unwrap().field(FrameField::FrameType)[0]);
    }
    (types, rest.len())
}

/// A live writer whose cadence commit fails refuses every later append
/// rather than continue without the commit. The same run whose sink accepts
/// the commit appends again.
#[test]
fn a_failed_cadence_commit_refuses_later_appends() {
    let blob = FrameType::Blob as u8;
    let commit = FrameType::Commit as u8;
    let run = |limit: usize| {
        let calls = std::rc::Rc::new(core::cell::Cell::new(0));
        let written = std::rc::Rc::new(core::cell::RefCell::new(Vec::new()));
        let sink = Budget {
            calls: std::rc::Rc::clone(&calls),
            written: std::rc::Rc::clone(&written),
            limit,
        };
        let mut writer =
            SegmentWriter::new_live_reusing(sink, PayloadReuse::new(16, 1 << 16)).unwrap();
        // The commit cadence is 200 frames: the last of them writes the
        // commit after its own frame.
        for seed in 0..199 {
            writer.add_blob(&noise(8, seed), None).unwrap();
        }
        let cadence = writer.add_blob(&noise(8, 199), None);
        let through_commit = calls.get();
        let after = writer.add_blob(&noise(8, 200), None);
        let written = written.borrow().clone();
        (through_commit, cadence.is_ok(), after.is_ok(), written)
    };
    let (total, cadence, after, written) = run(usize::MAX);
    assert!(cadence && after);
    // The control commits at the cadence boundary, so its last write is the
    // commit the failing run refuses.
    let (types, leftover) = written_frame_types(&written);
    assert_eq!(leftover, 0);
    assert_eq!(types[..200], [blob; 200]);
    assert_eq!(types[200], commit, "the cadence boundary writes a commit");
    // Refusing the last call of the cadence commit leaves its frame written.
    let (calls, cadence, after, written) = run(total - 1);
    assert!(!cadence);
    assert!(!after);
    assert_eq!(
        calls, total,
        "the refused call is the cadence commit's last"
    );
    // Pieces of the refused commit's own write may have reached the sink,
    // but no complete item follows the 200 blobs.
    assert_eq!(
        written_frame_types(&written).0,
        [blob; 200],
        "all 200 blobs reached the sink and no commit did"
    );
}

/// Protects P7 section 3.9's reading order for a referring frame: its decoded
/// length is charged before its reference target is resolved, so a read with
/// too little credit refuses on capacity even when the target is unusable,
/// and one with enough credit reports the unusable target. The unmodified
/// segment answers at exactly the credit that the capacity refusal lacks.
#[test]
fn a_referring_frame_is_charged_before_its_target_is_resolved() {
    let mut writer = SegmentWriter::new_structural_indexed(Vec::new())
        .unwrap()
        .reusing_payloads(PayloadReuse::new(16, 1 << 16))
        .unwrap();
    let repeated = noise(128, 3);
    let digest = writer.add_blob(&repeated, None).unwrap();
    writer.add_blob(&repeated, None).unwrap();
    writer.add_commit().unwrap();
    writer
        .close_indexed(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    assert_eq!(writer.reuse_counters().unwrap().reused, 1);
    let valid = writer.into_inner();
    // The storage field is outside the frame identity: naming a target no
    // earlier frame holds leaves the link and the index claims intact.
    let reference = valid
        .windows(3)
        .position(|window| window[0] == 0x82 && window[1] == 3)
        .expect("one stored reference");
    let mut unusable = valid.clone();
    unusable[reference + 2] = 0x17;
    let answer = |bytes: &[u8], credit: u64| {
        let mut capacity = ReadCapacity::default();
        capacity.payload.decoded_bytes_per_read = credit;
        let query = RangeQuery {
            segment_end: bytes.len() as u64,
            target: RangeTarget::Unit(&digest),
            suppression: false,
        };
        read_range(bytes.len() as u64, query, capacity, |at, into| {
            let at = usize::try_from(at).unwrap();
            into.copy_from_slice(&bytes[at..at + into.len()]);
            Ok(())
        })
        .unwrap()
        .outcome
        .map(|_| ())
    };
    let enough = (0..=1024)
        .find(|&credit| answer(&valid, credit).is_ok())
        .expect("a credit answers the unmodified segment");
    assert!(enough > 0);
    assert_eq!(answer(&valid, enough - 1), Err(RangeReason::Capacity));
    assert_eq!(answer(&unusable, enough - 1), Err(RangeReason::Capacity));
    assert_eq!(answer(&unusable, enough), Err(RangeReason::Payload));

    // Keep every offset intact. A one-field reference has no target,
    // and the old position byte becomes a one-byte payload head.
    let mut malformed = valid;
    malformed[reference] = 0x81;
    malformed[reference + 2] = 0x41;
    assert_eq!(answer(&malformed, enough), Err(RangeReason::Payload));
    // P7 section 3.9 checks the opener before the index or its targets.
    assert_eq!(malformed[3], 3);
    malformed[3] = 4;
    assert_eq!(answer(&malformed, enough), Err(RangeReason::Header));
}
