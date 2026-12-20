// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Certification admission inputs and the generic reader's findings.

use super::{load, v2};
use purrdf_hash::hex;
use purrdf_lex::{
    cbor::{self, Value, head},
    json,
};
use v2::{
    FrameField, FrameRecordFinding, FrameType, Header, Item, MalformedReason, Range, RdfGraph,
    ReadCapacity, ReadGraph, read,
};

const REGISTRY: core::num::NonZeroU64 = core::num::NonZeroU64::MIN.saturating_add(2);

pub(super) const HEADER: [u8; 11] = [0x87, 1, 2, 3, 1, 0x81, 1, 0x81, 1, 0x81, 1];

/// The editable parts of a carrier; `assemble` repairs digests, identifiers
/// and the commit root after each edit.
#[derive(Clone)]
pub(super) struct Carrier {
    pub(super) prefix: Vec<u8>,
    pub(super) certification: Vec<Value>,
    pub(super) statement: Vec<Value>,
    /// Appended to the encoded statement after re-encoding.
    pub(super) statement_suffix: Vec<u8>,
    /// Payload length after zero padding, when larger than the record.
    pub(super) payload_length: usize,
    pub(super) frame_signatures: Vec<u8>,
    /// The certification frame's storage record.
    pub(super) frame_storage: Vec<u8>,
    pub(super) commit_count: u8,
    pub(super) index_after_commit: bool,
}

pub(super) fn array(value: &Value) -> Vec<Value> {
    let Value::Array(items) = value else {
        panic!("expected an array")
    };
    items.clone()
}

impl Carrier {
    pub(super) fn parse(file: &[u8], offset: usize) -> Self {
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
            frame_storage: vec![0x81, 1],
            commit_count: 1,
            index_after_commit: false,
        }
    }

    pub(super) fn assemble(&self) -> Vec<u8> {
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
            &self.frame_storage,
            &opener,
        );
        out.extend_from_slice(&certification.0);
        let mut range = Range::new(&opener);
        range.append(&certification.1).unwrap();
        let mut content = vec![0x82, self.commit_count];
        head::write_bytes(&mut content, &range.root()).unwrap();
        let commit = linked_frame(
            FrameType::Commit,
            &content,
            &[],
            &[0x80],
            &[0x81, 1],
            &certification.1,
        );
        out.extend_from_slice(&commit.0);
        if self.index_after_commit {
            // The index's own claims are not judged here; its placement is.
            out.extend(
                linked_frame(
                    FrameType::Index,
                    &content,
                    &[0x80],
                    &[0x80],
                    &[0x81, 1],
                    &commit.1,
                )
                .0,
            );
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
    storage: &[u8],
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
    bytes.extend_from_slice(storage);
    head::write_bytes(&mut bytes, payload).unwrap();
    head::write_bytes(&mut bytes, &[0; 32]).unwrap();
    bytes.extend_from_slice(signatures);
    let identifier = Item::first(&bytes)
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap()
        .check_link(predecessor, None, REGISTRY)
        .computed_identifier
        .unwrap();
    let end = bytes.len() - signatures.len();
    bytes[end - 32..end].copy_from_slice(&identifier);
    (bytes, identifier)
}

/// The step and reason of the first generic finding at the certification,
/// and the commit's R13 findings.
pub(super) fn judge(
    file: &[u8],
    offset: usize,
) -> (Option<(u64, MalformedReason)>, Vec<FrameRecordFinding>) {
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

pub(super) fn reason(code: MalformedReason) -> &'static str {
    match code {
        MalformedReason::ForbiddenCombination => "forbidden_combination",
        MalformedReason::OutOfRange => "out_of_range",
        MalformedReason::WrongLength => "wrong_length",
        MalformedReason::InconsistentCounts => "inconsistent_counts",
        MalformedReason::UnorderedOrRepeated => "unordered_or_repeated",
        MalformedReason::UnregisteredValue => "unregistered_value",
        other => panic!("unexpected reason {other:?}"),
    }
}

/// Exercise the supplier's edits in schedule order. Negative cases name a
/// separate explicit verification job, identified here by its position.
pub(super) fn cases(mut observe: impl FnMut(&json::Value, &[u8], usize, Option<usize>)) {
    let document = |name: &str| json::read(std::str::from_utf8(&load(name)).unwrap()).unwrap();
    let admission = document("admission.json");
    let negative = document("negative.json");
    let source = load("source.gts");
    let offset = source.len();
    let original = load("archival-1.gts");
    assert!(original.starts_with(&source));
    let carrier = Carrier::parse(&original, offset);
    assert_eq!(
        carrier.assemble(),
        original,
        "the repair reproduces the frozen carrier"
    );
    let cases = admission["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 17);
    for case in cases {
        if let Some(name) = case.get("negative_case").and_then(json::Value::as_str) {
            let (index, named) = negative["cases"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .find(|(_, row)| row["name"].as_str() == Some(name))
                .unwrap();
            observe(case, &negative_file(named, offset), offset, Some(index));
        } else {
            let mut edited = carrier.clone();
            edit(&mut edited, case["label"].as_str().unwrap());
            observe(case, &edited.assemble(), offset, None);
        }
    }
}
