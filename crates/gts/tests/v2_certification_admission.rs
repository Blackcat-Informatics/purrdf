// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The generic reader's checks of a certification carrier: every frozen
//! admission case, judged by the whole read without any evidence provider.
//!
//! The cases are general semantics and run natively; the generic reader has
//! no WebAssembly branch, so `docs/WASM_TESTING.md` gives them no
//! WebAssembly execution. They read their fixtures from the filesystem.

use purrdf_gts::v2::{
    FrameField, FrameRecordFinding, FrameType, Header, Item, MalformedReason, Range, RdfGraph,
    ReadCapacity, ReadGraph, read,
};
use purrdf_hash::hex;
use purrdf_lex::{
    cbor::{self, Value, head},
    json,
};
use std::path::Path;

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/v2/P11");
const HEADER: [u8; 11] = [0x87, 1, 2, 3, 1, 0x81, 1, 0x81, 1, 0x81, 1];

fn load(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(DIR).join(name)).unwrap()
}

/// The editable parts of a carrier; `assemble` repairs digests, identifiers
/// and the commit root after each edit.
#[derive(Clone)]
struct Carrier {
    prefix: Vec<u8>,
    certification: Vec<Value>,
    statement: Vec<Value>,
    /// Appended to the encoded statement after re-encoding.
    statement_suffix: Vec<u8>,
    /// Payload length after zero padding, when larger than the record.
    payload_length: usize,
    frame_signatures: Vec<u8>,
    commit_count: u8,
    index_after_commit: bool,
}

fn array(value: &Value) -> Vec<Value> {
    let Value::Array(items) = value else {
        panic!("expected an array")
    };
    items.clone()
}

impl Carrier {
    fn parse(file: &[u8], offset: usize) -> Self {
        let header = Item::first(&file[offset..]).unwrap().unwrap();
        assert_eq!(header.bytes(), HEADER);
        let frame = Item::first(&file[offset + HEADER.len()..])
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        let payload = head::read_bytes(&mut frame.field(FrameField::Payload)).unwrap();
        let certification = array(&cbor::decode(payload, cbor::Limits::default()).unwrap());
        let statement = certification[0].as_bytes().unwrap();
        let statement = array(&cbor::decode(statement, cbor::Limits::default()).unwrap());
        Self {
            prefix: file[..offset].to_vec(),
            certification,
            statement,
            statement_suffix: Vec::new(),
            payload_length: 0,
            frame_signatures: vec![0x80],
            commit_count: 1,
            index_after_commit: false,
        }
    }

    fn assemble(&self) -> Vec<u8> {
        let mut statement = cbor::encode(&Value::Array(self.statement.clone()));
        statement.extend_from_slice(&self.statement_suffix);
        let mut certification = self.certification.clone();
        certification[0] = Value::Bytes(statement);
        let mut payload = cbor::encode(&Value::Array(certification));
        if self.payload_length > payload.len() {
            payload.resize(self.payload_length, 0);
        }
        let opener = Header::decode(Item::first(&HEADER).unwrap().unwrap())
            .unwrap()
            .identifier()
            .unwrap();
        let mut out = self.prefix.clone();
        out.extend_from_slice(&HEADER);
        let certification = linked_frame(
            FrameType::Certification,
            &[0x80],
            &payload,
            &self.frame_signatures,
            &opener,
        );
        out.extend_from_slice(&certification.0);
        let mut range = Range::new(&opener);
        range.append(&certification.1).unwrap();
        let mut content = vec![0x82, self.commit_count];
        head::write_bytes(&mut content, &range.root()).unwrap();
        let commit = linked_frame(FrameType::Commit, &content, &[], &[0x80], &certification.1);
        out.extend_from_slice(&commit.0);
        if self.index_after_commit {
            // The index's own claims are not judged here; its placement is.
            out.extend(linked_frame(FrameType::Index, &content, &[0x80], &[0x80], &commit.1).0);
        }
        out
    }
}

/// Encode a plainly stored frame and its identifier after `predecessor`.
fn linked_frame(
    kind: FrameType,
    content: &[u8],
    payload: &[u8],
    signatures: &[u8],
    predecessor: &[u8; 32],
) -> (Vec<u8>, [u8; 32]) {
    let mut bytes = vec![0x8b, 2, kind as u8];
    bytes.extend([
        0xf4 + u8::from(kind.critical()),
        0xf4 + u8::from(kind.transparent()),
    ]);
    bytes.extend_from_slice(content);
    head::write_head(&mut bytes, head::UNSIGNED, payload.len() as u64).unwrap();
    head::write_bytes(
        &mut bytes,
        &purrdf_hash::blake3::derive_key("gts2 payload", payload),
    )
    .unwrap();
    bytes.extend([0x81, 1]);
    head::write_bytes(&mut bytes, payload).unwrap();
    head::write_bytes(&mut bytes, &[0; 32]).unwrap();
    bytes.extend_from_slice(signatures);
    let identifier = Item::first(&bytes)
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap()
        .check_link(predecessor, None)
        .computed_identifier
        .unwrap();
    let end = bytes.len() - signatures.len();
    bytes[end - 32..end].copy_from_slice(&identifier);
    (bytes, identifier)
}

/// The step and reason of the first generic finding at the certification,
/// and the commit's R13 findings.
fn judge(file: &[u8], offset: usize) -> (Option<(u64, MalformedReason)>, Vec<FrameRecordFinding>) {
    let ReadGraph::Second(graph) = read(file, ReadCapacity::default()).unwrap() else {
        panic!("a v2 file")
    };
    let frame_at = |graph: &RdfGraph<'_>, at: usize| {
        let wire = graph
            .frame_wire
            .iter()
            .find(|wire| wire.offset == at)
            .unwrap();
        (wire.segment, wire.position, wire.length)
    };
    let (segment, position, length) = frame_at(&graph, offset + HEADER.len());
    let malformed = |findings: Vec<FrameRecordFinding>| {
        findings.into_iter().find_map(|finding| match finding {
            FrameRecordFinding::Malformed(reason) => Some(reason),
            _ => None,
        })
    };
    let envelope = malformed(
        graph
            .frame_envelope_findings(segment, position)
            .unwrap()
            .collect(),
    );
    let content = malformed(
        graph
            .frame_content_findings(segment, position)
            .unwrap()
            .collect(),
    );
    assert!(envelope.is_none() || content.is_none(), "one step reports");
    let first = envelope
        .map(|reason| (4, reason))
        .or_else(|| content.map(|reason| (11, reason)));
    let commit = frame_at(&graph, offset + HEADER.len() + length);
    let commit = graph
        .frame_commit_findings(commit.0, commit.1)
        .unwrap()
        .collect();
    (first, commit)
}

/// The content findings a forward read reports at the first frame after an
/// opener, in arrival order, after feeding `file` whole.
fn forward_findings(file: &[u8]) -> Vec<MalformedReason> {
    let mut stream = purrdf_gts::v2::forward::Stream::new(ReadCapacity::default());
    let mut findings = Vec::new();
    stream
        .feed(file, |event| {
            if let purrdf_gts::v2::forward::Event::MalformedContent {
                position: 1, cause, ..
            } = event
            {
                findings.push(cause.reason);
            }
        })
        .unwrap();
    findings
}

fn reason(name: &str) -> MalformedReason {
    match name {
        "forbidden_combination" => MalformedReason::ForbiddenCombination,
        "out_of_range" => MalformedReason::OutOfRange,
        "wrong_length" => MalformedReason::WrongLength,
        "inconsistent_counts" => MalformedReason::InconsistentCounts,
        "unordered_or_repeated" => MalformedReason::UnorderedOrRepeated,
        "unregistered_value" => MalformedReason::UnregisteredValue,
        other => panic!("unexpected reason {other}"),
    }
}

/// Apply one frozen edit to the archival carrier.
fn edit(carrier: &mut Carrier, label: &str) {
    let statement = &mut carrier.statement;
    let certification = &mut carrier.certification;
    match label {
        "valid" => {}
        "outer-signature" => {
            // A shape-valid P6 signature record: algorithm, key identifier, value.
            let mut list = vec![0x81, 0x83, 2];
            head::write_bytes(&mut list, &[7; 32]).unwrap();
            head::write_bytes(&mut list, &[9; 64]).unwrap();
            carrier.frame_signatures = list;
        }
        "domain" => {
            statement[0] = Value::Text("gts2 certified".to_owned());
            statement[1] = Value::from(0_u64);
        }
        "revision" => statement[1] = Value::from(0_u64),
        "width" => statement[3] = Value::Bytes(vec![0; 31]),
        "count" => {
            let mut signatures = array(&certification[1]);
            signatures.pop();
            certification[1] = Value::Array(signatures);
        }
        "role-order" => {
            let mut signers = array(&statement[9]);
            signers.reverse();
            statement[9] = Value::Array(signers);
        }
        "policy" => statement[2] = Value::from(3_u64),
        "timestamp" => certification[2] = Value::Array(vec![Value::from(1_u64)]),
        "crls" => certification[3] = Value::Array(vec![Value::Bytes(vec![0x30]); 17]),
        "payload" => carrier.payload_length = 1_048_577,
        "trailing" => carrier.statement_suffix.push(0),
        "placement" => carrier.index_after_commit = true,
        "count-at-commit" => carrier.commit_count = 0,
        other => panic!("unexpected edit {other}"),
    }
}

/// Apply the edits of a named negative case to its source file.
fn negative_file(case: &json::Value, offset: usize) -> Vec<u8> {
    let mut raw = load(&format!("{}.gts", case["source"].as_str().unwrap()));
    if let Some(replacement) = case.get("replace_carrier").and_then(json::Value::as_str) {
        raw.truncate(offset);
        raw.extend(load(replacement));
    }
    for patch in case
        .get("patches")
        .and_then(json::Value::as_array)
        .into_iter()
        .flatten()
    {
        let patch = patch.as_array().unwrap();
        let at = patch[0].as_u64().unwrap() as usize;
        let value = hex::decode(patch[1].as_str().unwrap()).unwrap();
        raw[at..at + value.len()].copy_from_slice(&value);
    }
    assert_eq!(
        hex::encode(&purrdf_hash::sha2::Sha256::digest(&raw)),
        case["sha256"].as_str().unwrap()
    );
    raw
}

/// Protects P11 §1.1: each admission case's first generic finding, step and
/// independent commit finding, with no DER, signature or trust evaluation.
#[test]
fn every_certification_admission_case_has_its_first_generic_finding() {
    let admission = json::read(include_str!("fixtures/v2/P11/admission.json")).unwrap();
    let manifest = json::read(include_str!("fixtures/v2/P11/manifest.json")).unwrap();
    let negative = json::read(include_str!("fixtures/v2/P11/negative.json")).unwrap();
    let archival = manifest["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["wire"].as_str() == Some("archival-1.gts"))
        .unwrap();
    let offset = archival["head"][0].as_u64().unwrap() as usize;
    let original = load("archival-1.gts");
    let carrier = Carrier::parse(&original, offset);
    assert_eq!(
        carrier.assemble(),
        original,
        "the repair reproduces the frozen carrier"
    );

    let cases = admission["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 17);
    for case in cases {
        let label = case["label"].as_str().unwrap();
        let file = if let Some(name) = case.get("negative_case").and_then(json::Value::as_str) {
            // Malformed cryptographic material is opaque to the generic read.
            let named = negative["cases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["name"].as_str() == Some(name))
                .unwrap();
            assert_eq!(
                named["expect"]["status"].as_str(),
                case["explicit_status"].as_str(),
                "{label}: explicit verification runs in v2_certification"
            );
            negative_file(named, offset)
        } else {
            let mut edited = carrier.clone();
            edit(&mut edited, label);
            edited.assemble()
        };
        let (first, commit) = judge(&file, offset);
        let expected = case
            .get("reason")
            .and_then(json::Value::as_str)
            .map(|name| (case["step"].as_u64().unwrap(), reason(name)));
        assert_eq!(first, expected, "{label}");
        // The forward read reports the same content finding; a placement
        // finding arrives with the contrary item.
        let forward = expected.filter(|&(step, _)| step == 11).map(|(_, why)| why);
        assert_eq!(forward_findings(&file), Vec::from_iter(forward), "{label}");
        let independent = match case
            .get("independent_step_13")
            .and_then(json::Value::as_str)
        {
            Some("commit_count_mismatch") => vec![FrameRecordFinding::CommitCountMismatch(1)],
            Some(other) => panic!("unexpected commit finding {other}"),
            None => vec![],
        };
        assert_eq!(commit, independent, "{label}");
    }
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
