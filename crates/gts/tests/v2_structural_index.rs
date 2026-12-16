// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The structural closing index beside the full one: frozen sparse and
//! forward vectors, and the indexed writer's structural close.

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::forward::{ArrivalStatus, Event, Stream};
use purrdf_gts::v2::{
    FrameType, RangeQuery, RangeTarget, ReadCapacity, ReadGraph, ReadLimits, ReadWork,
    SegmentWriter, read, read_range_with_limits,
};

const ADMISSION: &str = include_str!("fixtures/v2/P7/admission.json");
const VECTORS: &str = include_str!("fixtures/v2/P7/idx-structural-index.json");

fn input(name: &str) -> &'static [u8] {
    match name {
        "idx-structural-index.index.bin" => {
            include_bytes!("fixtures/v2/P7/idx-structural-index.index.bin")
        }
        "idx-structural-index.structural.bin" => {
            include_bytes!("fixtures/v2/P7/idx-structural-index.structural.bin")
        }
        "idx-structural-index.v1-header.bin" => {
            include_bytes!("fixtures/v2/P7/idx-structural-index.v1-header.bin")
        }
        other => panic!("no vendored input {other}"),
    }
}

/// The limits of the frozen reads: the default capacities with both work
/// credits unlimited, as the frozen records state them.
fn frozen_limits() -> ReadLimits {
    let mut limits = ReadLimits::default();
    limits.work = ReadWork {
        labelling_units: u64::MAX,
        cryptographic_units: u64::MAX,
    };
    limits
}

fn sparse_record(bytes: &[u8], query: RangeQuery<'_>) -> Vec<u8> {
    let length = bytes.len() as u64;
    let answer = read_range_with_limits(length, query, frozen_limits(), |offset, into| {
        let offset = usize::try_from(offset).unwrap();
        into.copy_from_slice(&bytes[offset..offset + into.len()]);
        Ok(())
    })
    .unwrap();
    let mut record = Vec::new();
    answer.write_answer(&mut record).unwrap();
    record
}

/// Every sparse positive and negative lookup of the frozen vector, for both
/// closing indexes, answers byte for byte as frozen; the structural segment
/// under a registry one opener stops at the index.
#[test]
fn sparse_lookups_answer_as_frozen_for_both_closing_indexes() {
    let vectors = purrdf_lex::json::read(VECTORS).unwrap();
    let mut read_cases = 0;
    for case in vectors["cases"].as_array().unwrap() {
        let Some(query) = case.get("query") else {
            continue;
        };
        let label = case["label"].as_str().unwrap();
        let bytes = input(case["input_file"].as_str().unwrap());
        let target = query["target"].as_array().unwrap();
        let unit;
        let target = match target[0].as_str().unwrap() {
            "graph" => RangeTarget::Graph(target[1].as_str()),
            "unit" => {
                unit = purrdf_hash::hex::decode(target[1].as_str().unwrap()).unwrap();
                RangeTarget::Unit(&unit)
            }
            other => panic!("unknown target {other}"),
        };
        let record = sparse_record(
            bytes,
            RangeQuery {
                segment_end: query["segment_end"].as_u64().unwrap(),
                target,
                suppression: query["suppression"].as_bool().unwrap(),
            },
        );
        let frozen = purrdf_hash::hex::decode(case["answer"].as_str().unwrap()).unwrap();
        // The answer's registry element precedes its capacity record.
        assert_capacity_record_matches(&record, &frozen, Header::Sparse, label);
        read_cases += 1;
    }
    assert_eq!(read_cases, 11);
}

/// The end of the unsigned integer or array of them that starts at `at`.
fn item_end(record: &[u8], at: usize) -> usize {
    let (major, argument) = (record[at] >> 5, record[at] & 0x1f);
    let (value, mut end) = match argument {
        24..=27 => {
            let width = 1 << (argument - 24);
            let value = record[at + 1..=at + width]
                .iter()
                .fold(0, |value, byte| value << 8 | usize::from(*byte));
            (value, at + 1 + width)
        }
        small => (usize::from(small), at + 1),
    };
    match major {
        0 => end,
        4 => {
            for _ in 0..value {
                end = item_end(record, end);
            }
            end
        }
        other => panic!("major type {other} in a record header"),
    }
}

/// The elements that precede a record's capacity record.
#[derive(Clone, Copy)]
enum Header {
    /// A sparse answer: its registry version.
    Sparse,
    /// A whole or forward read result: its reader claim, registry version
    /// and profile capability list. The frozen reads claim the second
    /// generation only (1); the field is this reader's claim.
    Read { claim: u8 },
}

/// The unsigned fields of the capacity record at `at` and the bytes after it.
fn capacity_record(record: &[u8], at: usize) -> (Vec<u64>, &[u8]) {
    let count = usize::from(record[at] - 0x80);
    let mut fields = Vec::new();
    let mut at = at + 1;
    for _ in 0..count {
        let width = match record[at] & 0x1f {
            24 => 1,
            25 => 2,
            26 => 4,
            27 => 8,
            small => {
                fields.push(u64::from(small));
                at += 1;
                continue;
            }
        };
        let mut value = 0;
        for byte in &record[at + 1..at + 1 + width] {
            value = value << 8 | u64::from(*byte);
        }
        fields.push(value);
        at += 1 + width;
    }
    (fields, &record[at..])
}

/// Compare a read record with its frozen form, which a registry three reader
/// with the shared work budget wrote. Four differences are stated and checked
/// rather than compared:
///
/// * the frozen registry version is 3, this reader's is 2;
/// * the frozen profile capability list is empty, while this reader lists
///   the profiles whose checks it performs;
/// * the fold state of a structural index frame: P7 "FOLD" makes it
///   `not_content`, as this reader writes, while the frozen record states
///   `folded`;
/// * a read result's segment findings: this reader, of registry two, finds
///   the registry three opener newer than it supports and reports one
///   unsupported-registry finding, which the frozen reader does not.
///
/// The reader claim, all eleven capacity fields and every other byte after
/// the capacity record are equal.
fn assert_capacity_record_matches(record: &[u8], frozen: &[u8], header: Header, label: &str) {
    assert_eq!(
        (record[0], frozen[0]),
        (0x87, 0x87),
        "{label}: a seven element record"
    );
    let mut ours = 1;
    let mut theirs = 1;
    if let Header::Read { claim } = header {
        assert_eq!(
            (record[ours], frozen[theirs]),
            (claim, 1),
            "{label}: reader claims"
        );
        ours += 1;
        theirs += 1;
    }
    assert_eq!(
        (record[ours], frozen[theirs]),
        (2, 3),
        "{label}: registry versions"
    );
    ours += 1;
    theirs += 1;
    if matches!(header, Header::Read { .. }) {
        assert_eq!(frozen[theirs], 0x80, "{label}: frozen capability list");
        ours = item_end(record, ours);
        theirs += 1;
    }
    let (fields, rest) = capacity_record(record, ours);
    let (expected, frozen_rest) = capacity_record(frozen, theirs);
    assert_eq!(fields, expected, "{label}: capacity fields");
    let mut rest = rest.to_vec();
    if matches!(header, Header::Read { .. }) {
        // A one-element finding list holding the unsupported-registry
        // finding (code 4, no other field) in place of an empty list.
        let mut finding = vec![0x81, 0x87, 4];
        finding.extend([0x81, 1].repeat(6));
        let at: Vec<usize> = rest
            .windows(finding.len())
            .enumerate()
            .filter(|(_, window)| *window == finding)
            .map(|(at, _)| at)
            .collect();
        assert_eq!(at.len(), 1, "{label}: unsupported-registry finding");
        rest.splice(at[0]..at[0] + finding.len(), [0x80]);
        // A verified, linked, unsigned structural index frame and its fold.
        let frame = [0x82, 2, 21, 1, 0x81, 1, 0x81, 1, 0x80, 0x81];
        let folds: Vec<usize> = rest
            .windows(frame.len() + 1)
            .enumerate()
            .filter(|(_, window)| window[..frame.len()] == frame)
            .map(|(at, _)| at + frame.len())
            .collect();
        let structural = usize::from(label.ends_with("-structural"));
        assert_eq!(folds.len(), structural, "{label}: structural index frames");
        for at in folds {
            assert_eq!(rest[at], 2, "{label}: not_content");
            rest[at] = 1;
        }
    }
    assert_eq!(rest, frozen_rest, "{label}: after the capacity");
}

/// The labelling limits of the frozen reads: the default fold and read
/// ceilings, which the frozen inputs stay far below, so that labelling is never
/// refused.
const UNLIMITED_LABELLING: purrdf_gts::v2::ReadLabellingLimits =
    purrdf_gts::v2::ReadLabellingLimits {
        lines_per_fold: 1 << 26,
        bytes_per_read: 1 << 37,
    };

/// The forward read record of a whole input fed in one prefix.
fn forward_record(bytes: &[u8]) -> Vec<u8> {
    use purrdf_gts::v2::forward::{
        ForwardSegmentReport, FrameFoldChange, PointChange, ResultCursor, SegmentProgressChange,
    };
    let mut stream = Stream::new(ReadCapacity::default());
    let mut opener = None;
    let mut frames = Vec::new();
    stream
        .feed(bytes, |event| match event {
            Event::Opener(value) => opener = Some(value),
            Event::Fold(frame) => frames.push(frame),
            _ => {}
        })
        .unwrap();
    let mut cursor = ResultCursor::default();
    let changes = stream
        .result_delta(true, &mut cursor, |change| {
            if let FrameFoldChange::Set(frame) = change {
                frames.push(frame.try_clone().unwrap());
            }
        })
        .unwrap();
    let [SegmentProgressChange::Set(progress)] = changes.segments().collect::<Vec<_>>()[..] else {
        panic!("one readable segment");
    };
    let mut report = ForwardSegmentReport::new(opener.unwrap(), bytes.len() as u64, Some(progress));
    report.frames = &frames;
    let mut profiles = Vec::new();
    for change in changes.iter() {
        match change {
            PointChange::Profile {
                finding,
                present: true,
            } => profiles.push(finding),
            PointChange::UncommittedTail { segment: 0, tail } => report.uncommitted = tail,
            _ => {}
        }
    }
    report.profiles = &profiles;
    let mut record = Vec::new();
    stream
        .write_segmented_read_result(&cursor, &[report], UNLIMITED_LABELLING, &mut record)
        .unwrap();
    record
}

/// The frozen whole and forward read records of both closings match this
/// reader's records field for field, the stated differences apart.
#[test]
fn whole_and_forward_records_match_the_frozen_reads() {
    use purrdf_gts::v2::{SignatureInputs, read_second_only_with_file_outcome};
    let vectors = purrdf_lex::json::read(VECTORS).unwrap();
    let mut compared = 0;
    for case in vectors["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let Some(frozen) = case.get("read_result") else {
            continue;
        };
        let frozen = purrdf_hash::hex::decode(frozen.as_str().unwrap()).unwrap();
        let bytes = input(case["input_file"].as_str().unwrap());
        let (record, claim) = if label.starts_with("whole-") {
            let signatures = SignatureInputs::default();
            let mut record = Vec::new();
            let mut limits = frozen_limits();
            limits.labelling = Some(UNLIMITED_LABELLING);
            read_second_only_with_file_outcome(bytes, limits, &signatures, None)
                .unwrap()
                .write_read_result(&mut record, |_| panic!("a generation two read"))
                .unwrap();
            (record, 1)
        } else {
            assert!(label.starts_with("forward-"), "{label}");
            // The forward stream dispatches both generations and claims both.
            (forward_record(bytes), 2)
        };
        assert_capacity_record_matches(&record, &frozen, Header::Read { claim }, label);
        compared += 1;
    }
    assert_eq!(compared, 4);
}

/// A structural close costs no labelling work: the frozen case states no
/// labelling debit, and labelling the read compares nothing for the
/// structural index while the full index's statistics and digest are
/// compared against the labelled fold.
#[test]
fn a_structural_close_has_no_labelling_comparison() {
    let cases = purrdf_lex::json::read(ADMISSION).unwrap();
    let structural = cases["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["label"].as_str() == Some("structural"))
        .unwrap();
    assert_eq!(structural["labelling_debits"].as_u64(), Some(0));
    for (name, compared) in [
        ("idx-structural-index.index.bin", true),
        ("idx-structural-index.structural.bin", false),
    ] {
        let ReadGraph::Second(graph) = read(input(name), ReadCapacity::default()).unwrap() else {
            panic!("generation two");
        };
        let labelling = graph
            .label_read(
                Limit::new(0),
                &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            )
            .unwrap();
        let [segment] = labelling.segments.as_slice() else {
            panic!("{name}: one segment");
        };
        assert_eq!(segment.closing_index.is_some(), compared, "{name}");
        if let Some(index) = segment.closing_index {
            assert!(index.statistics_match, "{name}");
        }
    }
}

fn claims(bytes: &[u8], chunk: usize) -> Vec<(u64, u8, u64)> {
    let mut stream = Stream::new(ReadCapacity::default());
    let mut seen = Vec::new();
    for part in bytes.chunks(chunk) {
        stream
            .feed(part, |event| {
                if let Event::IndexClaim(arrival, claim, _) = event {
                    assert_eq!(arrival.status, ArrivalStatus::Unverified);
                    seen.push((arrival.position, claim as u8, arrival.segment));
                }
            })
            .unwrap();
    }
    seen
}

/// At frame position 6 a forward read delivers the index claims in order 2, 3,
/// 7 for a structural index and 2, 3, 4, 6, 7 for a full one, fed bytewise and
/// as one prefix.
#[test]
fn forward_claim_order_at_position_six() {
    let cases = purrdf_lex::json::read(ADMISSION).unwrap();
    let mut forward = 0;
    for case in cases["cases"].as_array().unwrap() {
        if case["mode"].as_str() != Some("forward") || case.get("claims").is_none() {
            continue;
        }
        let label = case["label"].as_str().unwrap();
        if label != "full" && label != "structural" {
            continue;
        }
        let expected: Vec<u8> = case["claims"]
            .as_array()
            .unwrap()
            .iter()
            .map(|claim| claim[3].as_u64().unwrap() as u8)
            .collect();
        let bytes = input(case["input_file"].as_str().unwrap());
        for chunk in [1, bytes.len()] {
            let seen = claims(bytes, chunk);
            assert!(
                seen.iter().all(|&(position, _, _)| position == 6),
                "{label}"
            );
            let order: Vec<u8> = seen.iter().map(|&(_, claim, _)| claim).collect();
            assert_eq!(order, expected, "{label}, chunk {chunk}");
        }
        forward += 1;
    }
    assert_eq!(forward, 2);
}

fn closed_segment(structural: bool) -> Vec<u8> {
    let mut writer = if structural {
        SegmentWriter::new_structural_indexed(Vec::new())
    } else {
        SegmentWriter::new_indexed(Vec::new())
    }
    .unwrap();
    writer.add_blob(b"closable payload", None).unwrap();
    writer.add_commit().unwrap();
    writer
        .close_indexed(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    writer.into_inner()
}

/// The writer closes with the requested index: the segment reads without a
/// finding, ends in its locator, and its closing frame has the requested type.
/// A structural close states no fold claim and is byte-deterministic.
#[test]
fn the_writer_closes_with_either_index_and_both_read_clean() {
    for (structural, code) in [
        (false, FrameType::Index as u64),
        (true, FrameType::StructuralIndex as u64),
    ] {
        let bytes = closed_segment(structural);
        assert_eq!(bytes, closed_segment(structural));
        let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
            panic!("the writer emits generation two");
        };
        assert!(graph.frame_wire.iter().any(|f| f.frame_type == Some(code)));
        let [index] = graph.index_checks.as_slice() else {
            panic!("one closing index");
        };
        let prefix = index.prefix.as_ref().unwrap();
        assert!(prefix.head_matches && prefix.root_matches && prefix.type_runs_match);
        assert_eq!(graph.frame_failures.len(), 0);
        let mut stream = Stream::new(ReadCapacity::default());
        stream.feed(&bytes, |_| {}).unwrap();
        assert_eq!(stream.sealed_end(), Some(bytes.len() as u64));
    }
}

/// The vendored segments, closed by either index, read without a failed claim,
/// and a structural close of a live stream with parity and its profile reads
/// as clean as the full one. The frozen `profile-parity` case: after the
/// commit and the closing index, the final short span's parity covers the
/// span, so no logical byte is left unprotected.
#[test]
fn closed_segments_read_clean_under_both_indexes_and_the_stream_profile() {
    use purrdf_gts::v2::ParityFindingKind;
    let cases = purrdf_lex::json::read(ADMISSION).unwrap();
    let case = cases["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["label"].as_str() == Some("profile-parity"))
        .unwrap();
    assert_eq!(case["profile"].as_str(), Some("stream"));
    let covered = case["final_span_covered"].as_bool().unwrap();
    for name in [
        "idx-structural-index.index.bin",
        "idx-structural-index.structural.bin",
    ] {
        let ReadGraph::Second(graph) = read(input(name), ReadCapacity::default()).unwrap() else {
            panic!("generation two");
        };
        let [check] = graph.index_checks.as_slice() else {
            panic!("{name}: one closing index");
        };
        let prefix = check.prefix.as_ref().unwrap();
        assert!(
            prefix.head_matches && prefix.root_matches && prefix.type_runs_match,
            "{name}"
        );
        assert_eq!(prefix.graph_directory_matches, Some(true), "{name}");
        assert_eq!(prefix.pack_members_match, Some(true), "{name}");
    }
    for structural in [false, true] {
        let mut writer = if structural {
            SegmentWriter::new_structural_indexed_live(Vec::new())
        } else {
            SegmentWriter::new_indexed_live(Vec::new())
        }
        .unwrap();
        writer.add_blob(b"live payload", None).unwrap();
        writer
            .close_indexed(
                Limit::new(0),
                &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            )
            .unwrap();
        let bytes = writer.into_inner();
        let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
            panic!("generation two");
        };
        assert_eq!(graph.profile_violations, [], "structural {structural}");
        assert_eq!(graph.parity_findings, [], "structural {structural}");
        assert_eq!(graph.index_checks.len(), 1);
        let unprotected = graph
            .parity_findings
            .iter()
            .any(|finding| matches!(finding.kind, ParityFindingKind::UnprotectedTail(_)));
        assert_eq!(!unprotected, covered, "structural {structural}");
        // The vector's frames in order: valid commit, closing index, final
        // short-span parity; offsets and the locator follow as items.
        let closing = if structural {
            FrameType::StructuralIndex
        } else {
            FrameType::Index
        };
        let tail: Vec<_> = graph.frame_wire[graph.frame_wire.len() - 3..]
            .iter()
            .map(|frame| frame.frame_type)
            .collect();
        assert_eq!(
            tail,
            [
                Some(FrameType::Commit as u64),
                Some(closing as u64),
                Some(FrameType::Parity as u64)
            ],
            "structural {structural}"
        );
        let mut stream = Stream::new(ReadCapacity::default());
        stream.feed(&bytes, |_| {}).unwrap();
        assert_eq!(stream.sealed_end(), Some(bytes.len() as u64));
    }
}

/// The frozen `sealed-member` case: a sealed segment of keys, a sealed pack,
/// its sealed member index and a commit needs no clear index and has no
/// P8-28 finding. With the segment key the authorized member lookup resolves
/// the pack's member. Without it the read discloses no member, and discovery
/// from the end of the file finds no index locator: the sparse read refuses
/// for want of one, although the forward reader seals the segment at its
/// commit.
#[test]
fn a_sealed_member_lookup_needs_no_clear_index_and_discovery_discloses_nothing() {
    use purrdf_gts::v2::sealing::{SealingInputs, SegmentInput, SegmentKey};
    use purrdf_gts::v2::{
        Audience, CompositeSigning, MalformedReason, PrivatePack, RangeReason, ReadFailure,
        RecipientWriter, SignatureInputs, ValueName, read_range, read_with_inputs,
    };
    let cases = purrdf_lex::json::read(ADMISSION).unwrap();
    let case = cases["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["label"].as_str() == Some("sealed-member"))
        .unwrap();
    assert_eq!(case["clear_index_required"].as_bool(), Some(false));
    assert_eq!(case["p8_28_findings"].as_array().map(Vec::len), Some(0));

    let key_bytes: [u8; 32] = std::array::from_fn(|index| index as u8 ^ 0x5a);
    let key = SegmentKey::from_bytes(key_bytes);
    let id = [0x31; 32];
    let mut writer = RecipientWriter::new(Vec::new()).unwrap();
    writer
        .add_audience(Audience {
            id,
            key: &key,
            recipients: &[],
            context: b"sealed-member",
        })
        .unwrap();
    let member = ValueName::of(b"abc");
    // One blob member, `abc`, with no media type.
    let mut payload = vec![0x82, 0x81, 0x83, 2, 0x82, 0x58, 32];
    payload.extend_from_slice(&member.digest);
    payload.extend_from_slice(&[0x81, 1, 3, 0x43, b'a', b'b', b'c']);
    let pack = PrivatePack::from_payload(&payload).unwrap();
    let mut uses = 0;
    writer
        .add_private_packs(&id, &[pack], || {
            let used = uses;
            uses += 1;
            Ok(used)
        })
        .unwrap();
    writer
        .add_signed_commit_with_mode(&[], CompositeSigning::Deterministic)
        .unwrap();
    let bytes = writer.into_inner();

    let held = SealingInputs::new(
        &[SegmentInput {
            id,
            key: &key_bytes,
        }],
        &[],
    )
    .unwrap();
    let signatures = SignatureInputs::default();
    let mut discloses = Vec::new();
    for sealing in [Some(&held), None] {
        let ReadGraph::Second(graph) =
            read_with_inputs(&bytes, ReadLimits::default(), &signatures, sealing).unwrap()
        else {
            panic!("generation two");
        };
        let forbidden = graph.frame_failures.iter().any(|failure| {
            matches!(failure.failure, ReadFailure::Wire(error)
                if error.reason == MalformedReason::ForbiddenCombination)
        });
        assert!(!forbidden, "no P8-28 finding");
        assert!(graph.index_checks.is_empty(), "no clear index");
        assert_eq!(graph.sealed_member_findings, []);
        discloses.push(graph.blobs.iter().any(|blob| blob.name == member));
    }
    assert_eq!(
        discloses,
        [true, false],
        "only the key holder resolves the member"
    );

    let end = bytes.len() as u64;
    let answer = read_range(
        end,
        RangeQuery {
            segment_end: end,
            target: RangeTarget::Unit(&member.digest),
            suppression: false,
        },
        ReadCapacity::default(),
        |offset, into| {
            let offset = usize::try_from(offset).unwrap();
            into.copy_from_slice(&bytes[offset..offset + into.len()]);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(answer.outcome.unwrap_err(), RangeReason::Locator);
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&bytes, |_| {}).unwrap();
    // The commit seals the segment at the end of the file; no locator
    // follows it.
    assert_eq!(stream.sealed_end(), Some(end));
}
