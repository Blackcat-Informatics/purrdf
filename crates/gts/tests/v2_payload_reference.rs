// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Same-segment payload references (P1 §3.1a): every frozen case of the
//! reference vectors under the whole and forward readers, and the storage
//! grammar's refusals beside the valid form they neighbour.

use core::num::NonZeroU64;

use purrdf_gts::v2::forward::{Event, PayloadVerdict, Stream};
use std::borrow::Cow;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::{
    FrameField, FrameRecordFinding, FrameType, Header, Item, Line, LinkState, MalformedReason,
    ParityFindingKind, PayloadBudget, PayloadCapacity, PayloadDamage, PayloadDamageReason,
    PayloadOutcome, PayloadRefusal, PayloadReuse, PayloadState, PayloadUnchecked, RangeContent,
    RangeQuery, RangeTarget, RdfFold, RdfGraph, ReadCapacity, ReadGraph, ReuseCounters,
    SegmentWriteError, SegmentWriter, Term, read, read_range,
};
use purrdf_hash::hex;
use purrdf_lex::json;

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/v2/P1");

fn load(name: &str) -> Vec<u8> {
    std::fs::read(format!("{DIR}/{name}")).unwrap()
}

struct Case {
    label: String,
    input: Vec<u8>,
    decoded_bytes_per_read: u64,
    registry: u64,
    result: json::Value,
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
            decoded_bytes_per_read: case["capacity"]["decoded_bytes_per_read"].as_u64().unwrap(),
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
        let link = frame.check_link(&predecessor, None);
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
    let committed = graph
        .frame_wire
        .iter()
        .filter(|wire| wire.segment == 0 && wire.frame_type == Some(FrameType::Commit as u64))
        .count();
    assert_eq!(committed, 1, "{}", case.label);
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
fn every_frozen_reference_case_reads_as_specified() {
    let mut judged_cases = 0;
    for case in cases() {
        if case.registry != 3 {
            // A stated, checked difference. The frozen version-2 record is a
            // registry-2 reader that does not know storage tag 3, so it leaves
            // the payload unchecked as an unknown codec. This reader also
            // states registry 2 but knows the tag, which P1-40b permits, and
            // verifies the same payload.
            assert_eq!(case.label, "version-2");
            assert_eq!(
                (
                    case.result["payload"][0].as_str(),
                    case.result["payload"][1].as_str()
                ),
                (Some("unchecked"), Some("unknown_codec")),
                "the frozen registry-2 verdict"
            );
            let graph = whole(&case.input, capacity(case.decoded_bytes_per_read));
            assert_eq!(
                outcome(&graph, judged(&case.result)),
                PayloadOutcome::Verified,
                "this reader verifies the tag-3 payload"
            );
            continue;
        }
        judged_cases += 1;
        let graph = whole(&case.input, capacity(case.decoded_bytes_per_read));
        let at = judged(&case.result);
        match case.result["payload"].as_str() {
            Some("verified") => assert_verified(&case, &graph),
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
                    forward(&case.input, capacity(case.decoded_bytes_per_read))
                        .contains(&(forward_at, verdict)),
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
                let verdicts = forward(&case.input, capacity(case.decoded_bytes_per_read));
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
                let fresh = whole(repaired, capacity(case.decoded_bytes_per_read));
                assert_eq!(outcome(&fresh, at), PayloadOutcome::Verified);
            }
            _ => {}
        }
    }
    assert_eq!(judged_cases, 13);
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

fn check(bytes: &[u8], registry: u64) -> (Option<MalformedReason>, PayloadState<'_>) {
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
            .check_link(&predecessor, None)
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
            NonZeroU64::new(registry).unwrap(),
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

/// P1-40b: an ineligible type, a zero length, nonempty bytes or a segment
/// declaring a registry before version 3 is a forbidden combination with a
/// damaged payload; the well-formed reference beside each is accepted by
/// the grammar and only then judged by its lookup.
#[test]
fn reference_grammar_refuses_each_forbidden_form_and_keeps_the_valid_one() {
    let bytes = load("payload-reference.reference.bin");
    // The referring frame's storage and empty payload.
    let storage = [0x82, 3, 0, 0x40];
    let (malformed, state) = check(&bytes, 3);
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
    for (label, edited, registry) in [
        (
            "nonempty bytes",
            edit(&bytes, &storage, &[0x82, 3, 0, 0x41, 0]),
            3,
        ),
        ("earlier registry", bytes.clone(), 2),
        // Frame type 14 (commit) at element 1.
        (
            "ineligible type",
            in_referring(&[0x8b, 2, 8], &[0x8b, 2, 14]),
            3,
        ),
        // `decoded_length` 0 in place of 128.
        (
            "zero length",
            in_referring(&[0x18, 0x80, 0x58, 0x20], &[0, 0x58, 0x20]),
            3,
        ),
    ] {
        let (malformed, state) = check(&edited, registry);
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
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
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
    let data = noise(600 << 10, 0x9e37_79b9_7f4a_7c15);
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
    let (reused, counters) = reused_segment(PayloadReuse::new(1 << 10, 1 << 22));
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

    let (filtered, with_filter) =
        reused_segment(PayloadReuse::new(1 << 10, 1 << 22).with_filter(1 << 12));
    assert_eq!(filtered, reused);
    assert_eq!(with_filter.offered, counters.offered);
    assert_eq!(with_filter.reused, counters.reused);
    assert!(
        with_filter.lookups < counters.lookups,
        "{with_filter:?} {counters:?}"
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
    let (plain, unfiltered, without) = write(PayloadReuse::new(1 << 12, 1 << 30));
    // One 64-byte block for thousands of entries: most bits are set.
    let small = PayloadReuse::new(1 << 12, 1 << 30).with_filter(64);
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

/// Reuse is elected before the first frame of a registry three segment:
/// a registry one writer and a writer that has written a frame refuse it,
/// and a fresh structural writer accepts it. The live writers elect it
/// before their opener (`OPENERS`).
#[test]
fn reuse_election_needs_a_registry_three_opener_before_any_frame() {
    let reuse = PayloadReuse::new(16, 1 << 16);
    assert!(matches!(
        SegmentWriter::new(Vec::new())
            .unwrap()
            .reusing_payloads(reuse),
        Err(SegmentWriteError::ReuseElection)
    ));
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
