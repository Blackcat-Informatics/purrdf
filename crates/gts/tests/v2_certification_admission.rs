// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The generic reader's checks of a certification carrier: every frozen
//! admission case, judged by the whole read without any evidence provider.
//!
//! The cases are general semantics and run natively; the generic reader has
//! no WebAssembly branch, so `docs/WASM_TESTING.md` gives them no
//! WebAssembly execution. They read their fixtures from the filesystem.

#[path = "support/p11.rs"]
mod p11;
use p11::load;
#[path = "support/p11_carrier.rs"]
mod carrier;
use carrier::{Carrier, HEADER, array, judge, reason};
use purrdf_gts::v2::{
    self, FrameRecordFinding, Header, Item, MalformedReason, RdfGraph, ReadCapacity, ReadGraph,
    read,
};
use purrdf_lex::{
    cbor::{Value, head},
    json,
};

/// The content findings a forward read reports at the first frame after an
/// opener, in arrival order, after feeding `file` whole.
fn forward_findings(file: &[u8]) -> Vec<MalformedReason> {
    let mut stream = v2::forward::Stream::new(ReadCapacity::default());
    let mut findings = Vec::new();
    stream
        .feed(file, |event| {
            if let v2::forward::Event::MalformedContent {
                position: 1, cause, ..
            } = event
            {
                findings.push(cause.reason);
            }
        })
        .unwrap();
    findings
}

/// Protects P11 §1.1: each admission case's first generic finding, step and
/// independent commit finding, with no DER, signature or trust evaluation.
#[test]
fn every_certification_admission_case_has_its_first_generic_finding() {
    let negative = json::read(include_str!("fixtures/v2/P11/negative.json")).unwrap();
    carrier::cases(|case, file, offset, explicit| {
        let label = case["label"].as_str().unwrap();
        if let Some(index) = explicit {
            assert_eq!(
                negative["cases"][index]["expect"]["status"].as_str(),
                case["explicit_status"].as_str(),
                "{label}: explicit verification runs in v2_certification"
            );
        }
        let (first, commit) = judge(file, offset);
        let expected = case
            .get("reason")
            .and_then(json::Value::as_str)
            .map(|name| (case["step"].as_u64().unwrap(), name));
        assert_eq!(
            first.map(|(step, why)| (step, reason(why))),
            expected,
            "{label}"
        );
        // The forward read reports the same content finding; a placement
        // finding arrives with the contrary item.
        let forward = first.filter(|&(step, _)| step == 11).map(|(_, why)| why);
        assert_eq!(forward_findings(file), Vec::from_iter(forward), "{label}");
        let independent = match case
            .get("independent_step_13")
            .and_then(json::Value::as_str)
        {
            Some("commit_count_mismatch") => vec![FrameRecordFinding::CommitCountMismatch(1)],
            Some(other) => panic!("unexpected commit finding {other}"),
            None => vec![],
        };
        assert_eq!(commit, independent, "{label}");
    });
}

/// Protects the placement rule's neighbours: a carrier at the start of a
/// file, one followed by a later segment, and one whose commit is missing.
#[test]
fn a_carrier_is_placed_after_a_nonzero_boundary_and_ends_at_its_commit() {
    let manifest = json::read(include_str!("fixtures/v2/P11/manifest.json")).unwrap();
    let archival = manifest["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["wire"].as_str() == Some("archival-1.gts"))
        .unwrap();
    let offset = archival["head"][0].as_u64().unwrap() as usize;
    let original = load("archival-1.gts");

    // Another segment after the commit ends the carrier's segment.
    let mut followed = original.clone();
    followed.extend_from_slice(&original[..offset]);
    assert_eq!(judge(&followed, offset).0, None);

    // Without its commit the carrier's segment ends at the certification.
    let carrier = Carrier::parse(&original, offset);
    let frame_end = offset
        + HEADER.len()
        + Item::first(&original[offset + HEADER.len()..])
            .unwrap()
            .unwrap()
            .bytes()
            .len();
    let ReadGraph::Second(graph) = read(&original[..frame_end], ReadCapacity::default()).unwrap()
    else {
        panic!("a v2 file")
    };
    let wire = graph
        .frame_wire
        .iter()
        .find(|wire| wire.offset == offset + HEADER.len())
        .unwrap();
    assert!(
        graph
            .frame_content_findings(wire.segment, wire.position)
            .unwrap()
            .eq([FrameRecordFinding::Malformed(
                MalformedReason::ForbiddenCombination
            )])
    );

    // A forward prefix holds the judgement open until a contrary item or the
    // next opener arrives, and gains or loses the finding as it grows.
    let forbidden = vec![MalformedReason::ForbiddenCombination];
    assert_eq!(forward_findings(&original[..frame_end]), []);
    assert_eq!(forward_findings(&original), []);
    assert_eq!(forward_findings(&followed), []);
    let mut uncommitted = original[..frame_end].to_vec();
    uncommitted.extend_from_slice(&original[..offset]);
    assert_eq!(forward_findings(&uncommitted), forbidden);
    let mut indexed = carrier.clone();
    indexed.index_after_commit = true;
    let indexed = indexed.assemble();
    assert_eq!(forward_findings(&indexed[..original.len()]), []);
    assert_eq!(forward_findings(&indexed), forbidden);

    // A carrier at offset zero certifies no prefix.
    let mut at_start = Carrier {
        prefix: Vec::new(),
        ..carrier
    };
    at_start.statement[7] = Value::from(0_u64);
    let at_start = at_start.assemble();
    assert_eq!(
        judge(&at_start, 0).0,
        Some((11, MalformedReason::ForbiddenCombination))
    );
    assert_eq!(forward_findings(&at_start), forbidden);
}

/// The bytes of an opaque item cannot stand in for the carrier's opener,
/// even if its last bytes match and the frame links to the real opener.
#[test]
fn the_minimal_header_must_be_the_adjacent_top_level_item() {
    use v2::forward::{Event, Stream};
    let (offset, original) = archival();
    let mut carrier = Carrier::parse(&original, offset);
    carrier.prefix = HEADER.to_vec();
    for hidden in [false, true] {
        if hidden {
            // The assembled header becomes the body of this byte string.
            carrier.prefix.extend(HEADER);
            head::write_head(&mut carrier.prefix, head::BYTES, HEADER.len() as u64).unwrap();
        }
        let start = carrier.prefix.len();
        carrier.statement[7] = Value::from(start as u64);
        let file = carrier.assemble();
        let expected = hidden.then_some(MalformedReason::ForbiddenCombination);
        assert_eq!(judge(&file, start).0, expected.map(|why| (11, why)));
        let mut findings = Vec::new();
        Stream::new(ReadCapacity::default())
            .feed(&file, |event| {
                if let Event::MalformedContent { cause, .. } = event {
                    findings.push(cause.reason);
                }
            })
            .unwrap();
        assert_eq!(findings, expected.as_slice());
    }
}

/// The archival carrier's offset in its frozen file, and the file.
fn archival() -> (usize, Vec<u8>) {
    let manifest = json::read(include_str!("fixtures/v2/P11/manifest.json")).unwrap();
    let archival = manifest["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["wire"].as_str() == Some("archival-1.gts"))
        .unwrap();
    let offset = archival["head"][0].as_u64().unwrap() as usize;
    (offset, load("archival-1.gts"))
}

/// A structurally admitted carrier grants no authority over a source index.
/// Exclusion needs both a complete comparison and an authenticated prefix.
#[test]
fn a_carrier_cannot_authorize_a_rewritten_or_incomplete_index() {
    use purrdf_hash::hex::{decode, decode_32};
    use v2::{
        BindingSourceProbe, BindingSourceRead, HeldKey, ReadLimits, SignatureInputs, SourceDecision,
    };

    let descriptions = json::read(include_str!("fixtures/v2/P5/source-index.json")).unwrap();
    let complete = descriptions["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["label"].as_str() == Some("all-families"))
        .unwrap();
    let key = &complete["read"]["held_keys"][0];
    let key_id = decode_32(key[0].as_str().unwrap()).unwrap();
    let public = decode(key[2].as_str().unwrap()).unwrap();
    let keys = SignatureInputs::new(
        vec![key_id],
        vec![HeldKey {
            key_id,
            algorithm: key[1].as_u64().unwrap(),
            public_key: &public,
        }],
    );
    let (offset, wire) = archival();
    let mut carrier = Carrier::parse(&wire, offset);
    let complete = include_bytes!("fixtures/v2/P5/source-index.all.bin").as_slice();
    let omitted = include_bytes!("fixtures/v2/P5/source-index.omitted.bin").as_slice();
    let mut rewritten = complete.to_vec();
    *rewritten.last_mut().unwrap() ^= 1;
    let audience = b"example";
    for (prefix, expected) in [
        (complete, SourceDecision::Restrict),
        (&rewritten, SourceDecision::Order),
        (omitted, SourceDecision::Scan),
    ] {
        carrier.prefix = prefix.to_vec();
        carrier.statement[7] = Value::from(prefix.len() as u64);
        let file = carrier.assemble();
        assert_eq!(judge(&file, prefix.len()), (None, vec![]));
        let read =
            BindingSourceRead::read(&file, ReadLimits::default(), &keys, None, audience).unwrap();
        let index = read.indexes(audience).next().unwrap();
        let probe = BindingSourceProbe::TermIri("urn:s");
        let plan = read.select(index, audience, probe, u64::MAX, 2).unwrap();
        assert_eq!(plan.decision, expected);
    }
}

/// Every content finding the whole read reports at the certification.
fn carrier_findings(graph: &RdfGraph<'_>, offset: usize) -> Vec<FrameRecordFinding> {
    let wire = graph
        .frame_wire
        .iter()
        .find(|wire| wire.offset == offset + HEADER.len())
        .unwrap();
    graph
        .frame_content_findings(wire.segment, wire.position)
        .unwrap()
        .collect()
}

/// Protects P11 §1.1 step 4's commit: only the deterministic empty signature
/// list closes the carrier. A one-byte integer in its place is contrary to
/// the placement, beside the frozen valid commit.
#[test]
fn a_carrier_commit_needs_the_empty_signature_list() {
    let (offset, original) = archival();
    assert_eq!(original.last(), Some(&0x80));
    let mut integer = original.clone();
    *integer.last_mut().unwrap() = 0;
    let forbidden = Some((11, MalformedReason::ForbiddenCombination));
    assert_eq!(judge(&integer, offset).0, forbidden);
    assert_eq!(judge(&original, offset).0, None);
}

/// Protects P11 §1.1 step 4's declared end: input that ends after the
/// certification judges the missing commit, while a source read that fails
/// there leaves the placement open and adds no finding.
#[test]
fn a_failed_source_read_after_a_carrier_is_not_its_declared_end() {
    use purrdf_gts::v2::{
        ReadLimits, SignatureInputs, SourceReadFailure, WholeFileRead, read_v2_with_failed_source,
    };
    let (offset, original) = archival();
    let frame_end = offset
        + HEADER.len()
        + Item::first(&original[offset + HEADER.len()..])
            .unwrap()
            .unwrap()
            .bytes()
            .len();
    let prefix = &original[..frame_end];
    let ReadGraph::Second(ended) = read(prefix, ReadCapacity::default()).unwrap() else {
        panic!("a v2 file")
    };
    assert_eq!(
        carrier_findings(&ended, offset),
        [FrameRecordFinding::Malformed(
            MalformedReason::ForbiddenCombination
        )]
    );
    let signatures = SignatureInputs::default();
    let failure = SourceReadFailure {
        offset: frame_end as u64,
        length: 1,
    };
    let WholeFileRead::Opened(file) =
        read_v2_with_failed_source(prefix, failure, ReadLimits::default(), &signatures, None)
            .unwrap()
    else {
        panic!("an opened read");
    };
    let ReadGraph::Second(failed) = file.graph else {
        panic!("a v2 file")
    };
    assert_eq!(carrier_findings(&failed, offset), []);
}

/// Protects P1's opener classification at the end of a carrier's segment:
/// a header whose fields do not decode still begins the next segment, so the
/// carrier keeps no placement finding, while a frame in that place is
/// contrary to it.
#[test]
fn an_undecodable_header_after_the_commit_still_ends_the_carrier_segment() {
    let (offset, original) = archival();
    let mut header = HEADER;
    header[4] = 0;
    assert!(Header::decode(Item::first(&header).unwrap().unwrap()).is_err());
    let mut followed = original.clone();
    followed.extend_from_slice(&header);
    assert_eq!(judge(&followed, offset).0, None);
    assert_eq!(forward_findings(&followed), []);
    let mut indexed = Carrier::parse(&original, offset);
    indexed.index_after_commit = true;
    assert_eq!(
        judge(&indexed.assemble(), offset).0,
        Some((11, MalformedReason::ForbiddenCombination))
    );
}

/// Protects the forward placement check at storage items: an offsets item
/// after the carrier's commit is contrary to it, as a frame there is, while
/// the next opener alone ends the segment cleanly.
#[test]
fn a_storage_item_after_the_carrier_commit_is_contrary_to_its_placement() {
    let (offset, original) = archival();
    let mut stored = original.clone();
    // An offsets item: kind four and an empty list.
    stored.extend_from_slice(&[0x82, 4, 0x80]);
    stored.extend_from_slice(&original[..offset]);
    assert_eq!(
        forward_findings(&stored),
        [MalformedReason::ForbiddenCombination]
    );
    let mut followed = original.clone();
    followed.extend_from_slice(&original[..offset]);
    assert_eq!(forward_findings(&followed), []);
}

/// Protects P11 and P2-57: a carrier is a registry three segment, which this
/// reader declares, so a revision above one and a row tag above two are
/// values no registry version assigns. Both readers judge them malformed
/// rather than of unknown type, and the unedited carrier reads clean.
#[test]
fn a_registry_three_carrier_refuses_unassigned_revisions_and_tags() {
    use v2::forward::{Event, Stream};
    let (offset, original) = archival();
    let carrier = Carrier::parse(&original, offset);
    let with = |field: usize, value: Value| {
        let mut edited = carrier.clone();
        edited.statement[field] = value;
        edited.assemble()
    };
    let signer_tag = |tag: u64| {
        let mut signers = array(&carrier.statement[9]);
        let mut row = array(&signers[0]);
        row[0] = Value::from(tag);
        signers[0] = Value::Array(row);
        with(9, Value::Array(signers))
    };
    assert_eq!(judge(&carrier.assemble(), offset).0, None);
    for (file, reason) in [
        (with(1, Value::from(2_u64)), MalformedReason::OutOfRange),
        (with(1, Value::from(0_u64)), MalformedReason::OutOfRange),
        (signer_tag(3), MalformedReason::UnregisteredValue),
        (signer_tag(0), MalformedReason::UnregisteredValue),
    ] {
        assert_eq!(judge(&file, offset).0, Some((11, reason)));
        let mut stream = Stream::new(ReadCapacity::default());
        let mut seen = Vec::new();
        stream
            .feed(&file, |event| {
                if let Event::MalformedContent {
                    position: 1, cause, ..
                } = event
                {
                    seen.push(cause.reason);
                }
            })
            .unwrap();
        assert_eq!(seen, [reason]);
    }
}

/// The fold records a forward read delivers for the carrier at position one,
/// in arrival order, after feeding `file` whole.
fn carrier_folds(file: &[u8], offset: usize) -> Vec<v2::forward::FrameFoldResult> {
    let mut stream = v2::forward::Stream::new(ReadCapacity::default());
    let mut folds = Vec::new();
    stream
        .feed(file, |event| {
            if let v2::forward::Event::Fold(record) = event
                && record.position == 1
                && record.offset == (offset + HEADER.len()) as u64
            {
                folds.push(record);
            }
        })
        .unwrap();
    folds
}

/// The replacement records a forward read delivers for the carrier.
fn carrier_replacements(file: &[u8], offset: usize) -> Vec<v2::forward::FrameFoldResult> {
    let mut stream = v2::forward::Stream::new(ReadCapacity::default());
    let mut replaced = Vec::new();
    stream
        .feed(file, |event| {
            if let v2::forward::Event::FoldReplaced(record) = event
                && record.offset == (offset + HEADER.len()) as u64
            {
                replaced.push(record);
            }
        })
        .unwrap();
    replaced
}

fn carries_placement_finding(record: &v2::forward::FrameFoldResult) -> bool {
    use v2::forward::{ContentFinding, FrameFold};
    matches!(record.state, FrameFold::Opaque(_))
        && matches!(record.findings.content, Some(ContentFinding::Malformed(_)))
}

/// Protects the forward cursor's replacement of the carrier's verdict: a
/// frame after the commit changes the record already delivered, and the
/// replacement arrives as `Event::FoldReplaced` for the same position; no
/// second `Event::Fold` is sent. The unchanged original and one followed by
/// another opener deliver the first record and no replacement.
#[test]
fn a_late_contrary_frame_replaces_the_carrier_fold_record() {
    let (offset, original) = archival();
    let first = carrier_folds(&original, offset);
    assert_eq!(first.len(), 1);
    assert!(!carries_placement_finding(&first[0]));
    let mut followed = original.clone();
    followed.extend_from_slice(&original[..offset]);
    assert_eq!(carrier_folds(&followed, offset).len(), 1);

    let mut indexed = Carrier::parse(&original, offset);
    indexed.index_after_commit = true;
    let indexed = indexed.assemble();
    let folds = carrier_folds(&indexed, offset);
    assert_eq!(folds.len(), 1);
    assert!(!carries_placement_finding(&folds[0]));
    let replaced = carrier_replacements(&indexed, offset);
    assert_eq!(replaced.len(), 1);
    assert!(carries_placement_finding(&replaced[0]));
    assert_eq!(folds[0].offset, replaced[0].offset);
    assert_eq!(carrier_replacements(&original, offset), []);
}

/// Protects the one-record-per-position contract of [`Event::Fold`]: one
/// consumer that keeps folds by segment and position, applying each
/// replacement by its key, holds every position once and ends with the
/// carrier's placement finding.
#[test]
fn a_consumer_folding_events_by_position_holds_each_position_once() {
    use v2::forward::{Event, Stream};
    let (offset, original) = archival();
    let mut indexed = Carrier::parse(&original, offset);
    indexed.index_after_commit = true;
    let file = indexed.assemble();
    let mut held = std::collections::BTreeMap::new();
    let mut folds = 0_usize;
    Stream::new(ReadCapacity::default())
        .feed(&file, |event| match event {
            Event::Fold(record) => {
                folds += 1;
                assert!(
                    held.insert((record.segment, record.position), record)
                        .is_none()
                );
            }
            Event::FoldReplaced(record) => {
                assert!(
                    held.insert((record.segment, record.position), record)
                        .is_some()
                );
            }
            _ => {}
        })
        .unwrap();
    assert_eq!(held.len(), folds);
    let carrier = held
        .values()
        .find(|record| record.offset == (offset + HEADER.len()) as u64)
        .unwrap();
    assert!(carries_placement_finding(carrier));
}

/// Protects secure forward acceptance against double counting: a carrier
/// followed by a contrary frame is one counted frame whose replacement only
/// adds damage, so the forward judgement equals the whole read's, and the
/// same holds at a declared end without the commit.
#[test]
fn secure_forward_judges_a_misplaced_carrier_as_the_whole_read_does() {
    use purrdf_gts::v2::{
        ReadLimits, SignatureInputs,
        secure::{Policy, SecureStream, observe_whole},
    };
    let (offset, original) = archival();
    let policy = Policy::strict(&[[0x11; 32]], &[2]);
    let frame_end = offset
        + HEADER.len()
        + Item::first(&original[offset + HEADER.len()..])
            .unwrap()
            .unwrap()
            .bytes()
            .len();
    let mut indexed = Carrier::parse(&original, offset);
    indexed.index_after_commit = true;
    let indexed = indexed.assemble();
    let mut judged = Vec::new();
    for file in [&original[..], &indexed[..], &original[..frame_end]] {
        let checkpoint = policy.issue_checkpoint(file).unwrap();
        let signatures = SignatureInputs::default();
        let whole = observe_whole(file, ReadLimits::default(), &signatures, None, policy).unwrap();
        let mut stream = SecureStream::new(
            ReadCapacity::default(),
            SignatureInputs::default(),
            None,
            policy,
        );
        for chunk in file.chunks(5) {
            stream.feed(chunk).unwrap();
        }
        let forward = stream.observe(true).unwrap();
        let mut whole_report = Vec::new();
        whole
            .observation()
            .judge(Some(file), &checkpoint)
            .unwrap()
            .write(&mut whole_report)
            .unwrap();
        let mut forward_report = Vec::new();
        forward
            .observation()
            .judge(Some(file), &checkpoint)
            .unwrap()
            .write(&mut forward_report)
            .unwrap();
        assert_eq!(forward_report, whole_report);
        judged.push(whole_report);
    }
    // The misplaced files differ from the valid one in both readers.
    assert_ne!(judged[0], judged[1]);
    assert_ne!(judged[0], judged[2]);
}

/// Protects the declared-end projection: input ending at the certification
/// reports the placement finding through the result delta only when the
/// caller declares the end, and the complete file reports none.
#[test]
fn the_declared_end_projection_carries_the_misplaced_carrier() {
    use v2::forward::{FrameFoldChange, ResultCursor};
    let (offset, original) = archival();
    let frame_end = offset
        + HEADER.len()
        + Item::first(&original[offset + HEADER.len()..])
            .unwrap()
            .unwrap()
            .bytes()
            .len();
    let misplaced = |file: &[u8], end: bool| {
        let mut stream = v2::forward::Stream::new(ReadCapacity::default());
        stream.feed(file, |_| {}).unwrap();
        let mut found = false;
        stream
            .result_delta(end, &mut ResultCursor::default(), |change| {
                if let FrameFoldChange::Set(record) = change
                    && record.position == 1
                    && carries_placement_finding(record)
                {
                    found = true;
                }
            })
            .unwrap();
        found
    };
    assert!(misplaced(&original[..frame_end], true));
    assert!(!misplaced(&original[..frame_end], false));
    assert!(!misplaced(&original, true));
    // A torn item after the certification is not a declared end.
    let mut torn = original[..frame_end].to_vec();
    torn.push(0x85);
    assert!(!misplaced(&torn, true));
}

/// Protects the certification frame's check order (P11 section 1.1, P6
/// section 1): the P1 envelope, link and payload checks come first, then the
/// signature records (element 10), then the R4 storage check (element 7),
/// then the empty signature list. A malformed record reports its own
/// WrongType under either storage. Compressed storage with a well-formed
/// non-empty list reports the storage error, and a valid carrier reports
/// nothing. The non-empty list yields `ForbiddenCombination`, which both the
/// storage rule and the empty-list rule return, so this case does not show
/// which of the two fired.
#[test]
fn certification_storage_follows_the_signature_record_check() {
    let (offset, original) = archival();
    let carrier = Carrier::parse(&original, offset);
    // A one-element signature list holding an integer instead of a record.
    let malformed_signatures = vec![0x81, 0];

    let mut compressed = carrier.clone();
    compressed.frame_storage = compressed_storage();
    compressed.frame_signatures = malformed_signatures.clone();
    assert_eq!(
        judge(&compressed.assemble(), offset).0,
        Some((4, MalformedReason::WrongType))
    );

    let mut signature = carrier.clone();
    signature.frame_signatures = malformed_signatures;
    assert_eq!(
        judge(&signature.assemble(), offset).0,
        Some((4, MalformedReason::WrongType))
    );

    // A shape-valid signature record in a non-empty list.
    let mut list = vec![0x81, 0x83, 2];
    head::write_bytes(&mut list, &[7; 32]).unwrap();
    head::write_bytes(&mut list, &[9; 64]).unwrap();
    let mut signed = carrier.clone();
    signed.frame_storage = compressed_storage();
    signed.frame_signatures = list;
    assert_eq!(
        judge(&signed.assemble(), offset).0,
        Some((4, MalformedReason::ForbiddenCombination))
    );

    assert_eq!(judge(&carrier.assemble(), offset).0, None);
}

/// A compressed storage record (element 7), forbidden on a certification frame.
fn compressed_storage() -> Vec<u8> {
    let mut storage = vec![0x83, 2, 1];
    head::write_bytes(&mut storage, &[0; 16]).unwrap();
    storage
}

/// Length of the CBOR head of an unsigned value or byte-string length.
const fn head_length(value: usize) -> usize {
    match value {
        0..24 => 1,
        24..256 => 2,
        _ => 3,
    }
}

/// Replace the payload field (element 8) and, when asked, the identifier
/// field (element 9) of the certification frame at `offset` with the integer
/// `0x00`, which is a wrong type for either.
fn damage_fields(
    file: &[u8],
    offset: usize,
    carrier: &Carrier,
    payload: bool,
    link: bool,
) -> Vec<u8> {
    let start = offset + HEADER.len();
    let length = Item::first(&file[start..]).unwrap().unwrap().bytes().len();
    let end = start + length;
    let identifier_start = end - carrier.frame_signatures.len() - 34;
    let body = identifier_start - start - 6 - 34 - carrier.frame_storage.len();
    let width = (1..=3)
        .find(|&width| head_length(body - 2 * width) == width)
        .unwrap();
    let payload_start = identifier_start - (body - width);
    let mut out = file[..payload_start].to_vec();
    if payload {
        out.push(0);
    } else {
        out.extend_from_slice(&file[payload_start..identifier_start]);
    }
    if link {
        out.push(0);
    } else {
        out.extend_from_slice(&file[identifier_start..identifier_start + 34]);
    }
    out.extend_from_slice(&file[identifier_start + 34..]);
    out
}

/// Protects the P1-before-R4 order of P11 section 1.1 for a certification
/// frame with compressed storage: a malformed payload field and a malformed
/// identifier each take precedence over the storage rule; every damaged-field case under plain storage
/// reports its own error, and the carrier with plain storage reports nothing.
#[test]
fn certification_storage_follows_the_link_and_payload_checks() {
    let (offset, original) = archival();
    let carrier = Carrier::parse(&original, offset);
    let forbidden = (4, MalformedReason::ForbiddenCombination);
    let first = |carrier: &Carrier, payload: bool, link: bool| {
        let file = carrier.assemble();
        let file = if payload || link {
            damage_fields(&file, offset, carrier, payload, link)
        } else {
            file
        };
        judge(&file, offset).0
    };
    let mut compressed = carrier.clone();
    compressed.frame_storage = compressed_storage();

    // The valid neighbours: plain storage with and without the damage.
    assert_eq!(first(&carrier, false, false), None);
    // Compressed storage alone is the forbidden combination.
    assert_eq!(first(&compressed, false, false), Some(forbidden));

    let plain_payload = first(&carrier, true, false);
    assert_eq!(plain_payload, Some((4, MalformedReason::WrongType)));
    assert_eq!(first(&compressed, true, false), plain_payload);

    let plain_link = first(&carrier, false, true);
    assert!(matches!(plain_link, Some((4, reason)) if reason != forbidden.1));
    assert_eq!(first(&compressed, false, true), plain_link);
}

/// Protects P1's rule that the reader stops before delimiting an item beyond
/// its item budget: a certification frame is judged misplaced only by items
/// the walker admitted. A budget that ends at the certification gives it no
/// placement finding, and the same contrary item gives it one once the
/// budget admits that item.
#[test]
fn carrier_placement_is_judged_only_from_admitted_items() {
    let (offset, original) = archival();
    let mut carrier = Carrier::parse(&original, offset);
    carrier.index_after_commit = true;
    let file = carrier.assemble();
    let placement = |items: u64| {
        let capacity = ReadCapacity {
            items,
            ..ReadCapacity::default()
        };
        let ReadGraph::Second(graph) = read(&file, capacity).unwrap() else {
            panic!("a v2 file")
        };
        graph
            .frame_wire
            .iter()
            .find(|wire| wire.offset == offset + HEADER.len())
            .map(|wire| {
                graph
                    .frame_content_findings(wire.segment, wire.position)
                    .unwrap()
                    .any(|finding| {
                        finding
                            == FrameRecordFinding::Malformed(MalformedReason::ForbiddenCombination)
                    })
            })
    };
    // The carrier follows the items of the earlier segment and its opener.
    let admitting_certification = (1..64)
        .find(|&items| placement(items).is_some())
        .expect("a budget admits the certification");
    assert_eq!(placement(admitting_certification), Some(false));
    assert_eq!(placement(admitting_certification + 1), Some(false));
    assert_eq!(placement(u64::MAX), Some(true));
}

/// Protects P11 §1.1 step 3, "check list counts before elements": a list of
/// the wrong size is `inconsistent_counts` at its head even when an element is
/// malformed, while a list of the right size reports its malformed element.
#[test]
fn list_counts_are_checked_before_list_elements() {
    let (offset, original) = archival();
    let carrier = Carrier::parse(&original, offset);
    let integer = Value::from(0_u64);
    let judged = |edit: &dyn Fn(&mut Carrier)| {
        let mut edited = carrier.clone();
        edit(&mut edited);
        judge(&edited.assemble(), offset).0
    };

    // One entry instead of two, and it is an integer.
    assert_eq!(
        judged(&|c| c.certification[1] = Value::Array(vec![integer.clone()])),
        Some((11, MalformedReason::InconsistentCounts))
    );
    // Two entries, the second an integer: the element is reported.
    let mut signatures = array(&carrier.certification[1]);
    signatures[1] = integer.clone();
    assert_eq!(
        judged(&|c| c.certification[1] = Value::Array(signatures.clone())),
        Some((11, MalformedReason::WrongType))
    );
    // Hash and signer lists with one malformed row.
    for slot in [8, 9] {
        assert_eq!(
            judged(&|c| c.statement[slot] = Value::Array(vec![integer.clone()])),
            Some((11, MalformedReason::InconsistentCounts)),
            "statement list {slot}"
        );
        // The malformed row precedes the outer signature count.
        let mut edited = carrier.clone();
        let mut rows = array(&edited.statement[slot]);
        let mut row = array(&rows[0]);
        row[1] = Value::Bytes(vec![0; 63]);
        rows[0] = Value::Array(row);
        edited.statement[slot] = Value::Array(rows);
        edited.certification[1] = Value::Array(Vec::new());
        let file = edited.assemble();
        assert_eq!(
            judge(&file, offset).0,
            Some((11, MalformedReason::WrongLength))
        );
        assert_eq!(forward_findings(&file), [MalformedReason::WrongLength]);
    }
}

/// Protects the placement judgement of a healed carrier: the item budget is
/// measured from the carrier, so the healing witness is not charged again and
/// a contrary item the budget admits gives the same finding as for a linked
/// carrier.
#[test]
fn a_healed_carrier_is_placed_by_the_same_budget_as_a_linked_one() {
    let (offset, original) = archival();
    let mut carrier = Carrier::parse(&original, offset);
    carrier.index_after_commit = true;
    let linked = carrier.assemble();
    let at = offset + HEADER.len();
    let length = Item::first(&linked[at..]).unwrap().unwrap().bytes().len();
    // The stored identifier ends before the one-byte empty signature list.
    let mut healed = linked.clone();
    healed[at + length - 2] ^= 1;
    let placement = |file: &[u8], items: u64| {
        let capacity = ReadCapacity {
            items,
            ..ReadCapacity::default()
        };
        let ReadGraph::Second(graph) = read(file, capacity).unwrap() else {
            panic!("a v2 file")
        };
        graph
            .frame_wire
            .iter()
            .find(|wire| wire.offset == at)
            .map(|wire| {
                graph
                    .frame_content_findings(wire.segment, wire.position)
                    .unwrap()
                    .any(|finding| {
                        finding
                            == FrameRecordFinding::Malformed(MalformedReason::ForbiddenCombination)
                    })
            })
    };
    let admitting = |file: &[u8]| {
        (1..64)
            .find(|&items| placement(file, items).is_some())
            .expect("a budget admits the certification")
    };
    for file in [&linked, &healed] {
        let first = admitting(file);
        assert_eq!(placement(file, first + 1), Some(false));
        assert_eq!(placement(file, first + 2), Some(true));
    }
}

/// A replacement can settle during feed or at the declared end. The
/// original delivery by itself is not a replacement.
fn carrier_at_end(file: &[u8], offset: usize) -> Option<v2::forward::FrameFoldResult> {
    use v2::forward::{FrameFoldChange, ResultCursor, Stream};
    let mut stream = Stream::new(ReadCapacity::default());
    let mut held = None;
    stream
        .feed(file, |event| {
            if let v2::forward::Event::FoldReplaced(record) = event
                && record.offset == (offset + HEADER.len()) as u64
            {
                held = Some(record);
            }
        })
        .unwrap();
    stream
        .result_delta(true, &mut ResultCursor::default(), |change| {
            if let FrameFoldChange::Set(record) = change
                && record.offset == (offset + HEADER.len()) as u64
            {
                held = Some(record.clone());
            }
        })
        .unwrap();
    held
}

/// A malformed item can wait for recovery. A later item kind can pass
/// framing immediately. Both invalidate placement after the commit.
/// An undelimitable byte and the unchanged input cause no replacement.
#[test]
fn an_end_projection_judges_the_carrier_placement_of_the_items_it_holds() {
    let (offset, original) = archival();
    for (name, item) in [
        ("an item that is no frame", &[0x00][..]),
        ("an unknown item kind", &[0x82, 0x0c, 0x80][..]),
    ] {
        let mut file = original.clone();
        file.extend_from_slice(item);
        let record = carrier_at_end(&file, offset).expect("the carrier is delivered");
        assert!(carries_placement_finding(&record), "{name} is contrary");
    }
    // A certification whose commit never arrives is judged where the segment
    // ends at an opener the read skips, as the live reader judges it at an
    // opener it reads.
    let header_end = offset + HEADER.len();
    let certification = Item::first(&original[header_end..])
        .unwrap()
        .unwrap()
        .bytes()
        .len();
    let uncommitted = &original[..header_end + certification];
    let mut skipped = original[..offset].to_vec();
    skipped[2] = 9;
    let mut ended = uncommitted.to_vec();
    ended.extend_from_slice(&skipped);
    let record = carrier_at_end(&ended, offset).expect("the carrier is delivered");
    assert!(
        carries_placement_finding(&record),
        "a skipped opener ends the segment before the commit"
    );
    let mut committed = original.clone();
    committed.extend_from_slice(&skipped);
    assert!(
        !carrier_at_end(&committed, offset)
            .as_ref()
            .is_some_and(carries_placement_finding),
        "a skipped opener after the commit ends the segment in place"
    );
    let mut undelimitable = original.clone();
    undelimitable.push(0xff);
    for (name, file) in [
        ("an undelimitable byte", &undelimitable),
        ("no item", &original),
    ] {
        assert!(
            !carrier_at_end(file, offset)
                .as_ref()
                .is_some_and(carries_placement_finding),
            "{name} is not an item"
        );
    }
}
