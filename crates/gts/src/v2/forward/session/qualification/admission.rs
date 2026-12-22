// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native admission, append, signature and profile observations for the pinned supplier suite.

mod construction;
mod first;
mod records;

use super::{Event, Json, Stream, arrival_value, cbor, key_id, prefix, text, uint};
use crate::v2::forward::{Claim, FrameFold, OpaqueReason};
use crate::v2::sealing::{KeyFindingReason, SealingInputs, SegmentInput};
use crate::v2::{
    BudgetResource, FileEnd, FrameField, FrameRecordFinding, FrameType, Item, PayloadOutcome,
    ReadCapacity, ReadGraph, ReadLimits, ReadWork, SignatureInputs, Visibility, WholeFileRead,
    read_core_with_dispatch, read_core_with_file_outcome,
};

pub(super) const JOBS: [&str; 39] = [
    "P1/nesting-precedence-shallow-v3-graph-tag-typed-failure.json#0",
    "P1/nesting-wire.json#19",
    "P2/finding__empty_input.json#0",
    "P2/finding__not_this_format.json#0",
    "P2/finding__torn_tail__no_item.json#0",
    "P2/finding__undelimitable_input__one_byte.json#0",
    "P2/finding__unsupported_generation.json#0",
    "P5/proof-file-empty-source-empty-target.json#0",
    "P1/append-empty-file.json#0",
    "P1/append-foreign-incomplete.json#0",
    "P1/append-foreign-undelimitable.json#0",
    "P1/append-generation.json#0",
    "P1/append-generation.json#1",
    "P1/append-generation.json#2",
    "P1/append-torn-first-header.json#2",
    "P1/resync-marker.json#0",
    "P6/key-id-composite.json#0",
    "P6/sign-composite-reproduce.json#0",
    "P7/admission.json#0",
    "P7/admission.json#1",
    "P7/admission.json#2",
    "P7/admission.json#3",
    "P7/admission.json#4",
    "P7/admission.json#6",
    "P7/admission.json#7",
    "P7/admission.json#8",
    "P7/admission.json#9",
    "P7/admission.json#10",
    "P7/admission.json#11",
    "P7/admission.json#12",
    "P7/admission.json#14",
    "P7/admission.json#15",
    "P7/admission.json#17",
    "P7/admission.json#19",
    "P7/conformance__claim.json#0",
    "P7/conformance__claim.json#1",
    "P7/secure-acceptance.json#9",
    "PF-stream/pf-example-bytes.json#0",
    "PF-stream/pf-example-bytes.json#1",
];

fn check_claim(bytes: &[u8], offset: usize, kind: Claim, payload: &[u8]) {
    let frame = Item::first(&bytes[offset..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let encoded = cbor::decode(frame.field(FrameField::Payload), cbor::Limits::DEFAULT).unwrap();
    let index = cbor::decode(encoded.as_bytes().unwrap(), cbor::Limits::DEFAULT).unwrap();
    let fields = prefix::array(&index);
    let expected = match kind {
        Claim::TypeRuns => &fields[0],
        Claim::GraphDirectory => &fields[1],
        Claim::Statistics => &fields[2],
        Claim::ContentDigest => &fields[4],
        Claim::PackMembers => fields.last().unwrap(),
    };
    assert_eq!(payload, cbor::encode(expected));
}

fn claims(bytes: &[u8], width: usize, structural: bool) -> Vec<(&'static str, Json)> {
    let work = ReadWork {
        labelling_units: 0,
        ..ReadWork::default()
    };
    let mut stream = Stream::core_with_work(
        ReadCapacity::default(),
        work,
        SignatureInputs::default(),
        None,
    );
    let mut index = None;
    let mut arrivals = Vec::new();
    let kind = if structural {
        FrameType::StructuralIndex
    } else {
        FrameType::Index
    };
    let mut opener = false;
    for part in bytes.chunks(width) {
        stream
            .feed(part, |event| match event {
                Event::Opener(item) => {
                    assert!(item.state.current());
                    opener = true;
                }
                Event::Frame {
                    position,
                    frame_type,
                    offset,
                    ..
                } if frame_type == Some(kind as u64) => {
                    assert_eq!(position, 6);
                    assert!(
                        index
                            .replace((position, usize::try_from(offset).unwrap()))
                            .is_none()
                    );
                }
                Event::IndexClaim(arrival, claim, payload) => {
                    let (at, offset) = index.expect("index frame precedes claims");
                    assert_eq!(arrival.position, at);
                    assert_eq!(arrival.index, claim as u64);
                    check_claim(bytes, offset, claim, payload);
                    arrivals.push(arrival_value(arrival));
                }
                _ => {}
            })
            .unwrap();
    }
    stream
        .result_delta(true, &mut super::ResultCursor::default(), |_| {})
        .unwrap();
    assert!(opener && !arrivals.is_empty());
    let mut fields = vec![("claims", Json::array(arrivals))];
    if structural {
        let debits = stream
            .context
            .work
            .observed_debits()
            .iter()
            .filter(|debit| debit.stage.resource() == BudgetResource::Labelling)
            .map(|debit| debit.units)
            .sum::<u64>();
        fields.push(("labelling_debits", Json::from(debits)));
    }
    fields
}

fn snapshot(
    frozen: &super::Frozen,
    job: &Json,
    case: &Json,
    bytes: &[u8],
) -> Vec<(&'static str, Json)> {
    assert_eq!(
        uint(&case["reader_registry_version"]),
        crate::v2::REGISTRY_VERSION
    );
    let keys = case.get("segment_key").map(|name| {
        let materials = frozen.description(text(&job["references"]["materials"]));
        let material = &materials["segment_keys"][text(name)];
        let key = key_id(&material["test_key"]);
        SealingInputs::new(
            &[SegmentInput {
                id: key_id(&material["id"]),
                key: &key,
            }],
            &[],
        )
        .unwrap()
    });
    let claims = frozen.description("P7/conformance__claim.json");
    let record = super::array(&claims["cases"])
        .iter()
        .map(|entry| &entry["record"])
        .find(|record| super::array(&record["profiles"]).is_empty())
        .expect("whole read without profiles");
    assert_eq!(record["registry_version"], case["reader_registry_version"]);
    assert_eq!(uint(&record["readers"]["value"]), 2);
    assert_eq!(text(&record["capacity"]["access"]), "whole");
    let signatures = SignatureInputs::default();
    let file = read_core_with_dispatch(
        bytes,
        read_limits(&record["capacity"]),
        &signatures,
        keys.as_ref(),
    )
    .unwrap();
    let WholeFileRead::Opened(opened) = &file else {
        panic!("opener")
    };
    let ReadGraph::Second(graph) = &opened.graph else {
        panic!("generation 2")
    };
    graph.require_current_registry().unwrap();
    let count = match graph.visibility {
        Visibility::Complete { .. } => 0,
        Visibility::Incomplete {
            unopened_sealed, ..
        } => unopened_sealed,
    };
    let mut fields = vec![("unopened_sealed", Json::from(count))];
    let sealed = graph
        .frame_wire
        .iter()
        .filter(|wire| wire.frame_type == Some(FrameType::Sealed as u64));
    if keys.is_some() {
        assert_eq!(graph.key_findings, []);
        let mut positions = Vec::new();
        let mut states = Vec::new();
        for wire in sealed {
            assert_eq!(wire.fold, FrameFold::Folded);
            positions.push(Json::from(wire.position as u64));
            states.push(Json::from("folded"));
        }
        fields.extend([
            ("positions", Json::array(positions)),
            ("fold_states", Json::array(states)),
        ]);
    } else {
        let [(0, finding)] = graph.key_findings.as_slice() else {
            panic!("one key finding")
        };
        let KeyFindingReason::SegmentKeyNotHeld { count } = finding.reason else {
            panic!("unheld key")
        };
        let mut opaque = 0;
        for wire in sealed {
            assert_eq!(wire.fold, FrameFold::Opaque(OpaqueReason::MissingKey));
            opaque += 1;
        }
        assert_eq!(opaque, count);
        fields.extend([
            ("position", Json::from(finding.position)),
            ("finding", Json::from("segment_key_not_held")),
            ("count", Json::from(count)),
            ("opaque_reason", Json::from("missing_key")),
        ]);
    }
    fields
}

fn read_limits(capacity: &Json) -> ReadLimits {
    let (second_generation, work, labelling) = super::limits(capacity);
    ReadLimits {
        second_generation,
        work,
        labelling: Some(labelling),
        ..ReadLimits::default()
    }
}

// Compare the earliest typed error and the ordinary P7 report from one read.
fn shallow(case: &Json, bytes: &[u8]) -> Vec<(&'static str, Json)> {
    let read = &case["read"];
    assert_eq!(text(&read["readers"]), "second_only");
    assert_eq!(uint(&read["registry_version"]), crate::v2::REGISTRY_VERSION);
    let limits = read_limits(&case["capacity"]);
    let signatures = SignatureInputs::default();
    let file = read_core_with_file_outcome(bytes, limits, &signatures, None).unwrap();
    let WholeFileRead::Opened(opened) = &file else {
        panic!("opener")
    };
    let ReadGraph::Second(graph) = &opened.graph else {
        panic!("generation 2")
    };
    graph.require_current_registry().unwrap();
    let wire = graph.frame_wire.first().unwrap();
    let findings: Vec<_> = graph
        .frame_envelope_findings(wire.segment, wire.position)
        .unwrap()
        .chain(
            graph
                .frame_content_findings(wire.segment, wire.position)
                .unwrap(),
        )
        .collect();
    let [FrameRecordFinding::Malformed(reason)] = findings.as_slice() else {
        panic!("typed failure: {findings:?}")
    };
    assert_eq!(wire.fold, FrameFold::Opaque(OpaqueReason::Malformed));
    assert_eq!(wire.payload, PayloadOutcome::Verified);
    assert_eq!(graph.end, FileEnd::AtValidCommit);
    let position = Json::from(wire.position as u64);
    let finding = Json::array([
        Json::from("malformed_value"),
        Json::from(reason.code()),
        Json::object([("position", position.clone())]),
    ]);
    let frame = Json::object([
        ("position", position),
        ("opaque", Json::from("malformed")),
        ("payload_state", Json::from("verified")),
        ("finding", finding),
        ("no_depth_finding", Json::Bool(graph.framing_tail.is_none())),
    ]);
    let mut report = Vec::new();
    file.write_read_result(&mut report, |_| panic!("first generation"))
        .unwrap();
    vec![
        ("read_result", Json::String(super::hex::encode(&report))),
        (
            "result",
            Json::object([("frame", frame), ("end", Json::from("at_valid_commit"))]),
        ),
    ]
}

pub(super) fn observe(
    frozen: &super::Frozen,
    job: &Json,
    suite: &str,
    case: &Json,
    bytes: &[u8],
    measured: &str,
) -> Json {
    let access = text(&job["access"]);
    if let Some(mode) = case.get("mode") {
        assert_eq!(text(mode), access);
    }
    let (entry, _) = text(&job["id"]).split_once('#').unwrap();
    let mut fields = match (entry, access) {
        ("P12/publication.json", "operation") => {
            vec![("result", construction::publication(frozen, case))]
        }
        ("P1/resync-marker.json", "operation") => construction::marker(bytes),
        (name, "operation") if name.starts_with("P1/append-") => construction::dispatch(bytes),
        ("P6/key-id-composite.json", "operation") => records::identifier(bytes),
        ("P6/sign-composite-reproduce.json", "operation") => records::signature(frozen, job, case),
        ("P7/secure-acceptance.json", "record") => records::empty(case, bytes),
        ("P7/conformance__claim.json", "operation") => records::claim(case),
        ("PF-stream/pf-example-bytes.json", "operation") => records::profile(case),
        ("P7/admission.json", _) if text(&job["input_file"]) == entry => match text(&case["label"])
        {
            "sealed-member" => construction::sealed(),
            "snapshot-compressed" | "sealed-reference" => construction::forbidden_storage(case),
            "profile-parity" => construction::parity(),
            "ordinary-append" => construction::lineage(false),
            "fresh-run" => construction::fresh_run(frozen, case),
            "embedded-authority" => construction::lineage(true),
            label => crate::v2::writer::index_admission(label),
        },
        ("P7/admission.json", "forward") => {
            let structural = text(&case["label"]) == "structural";
            let wide = claims(bytes, bytes.len(), structural);
            assert_eq!(wide, claims(bytes, 1, structural));
            wide
        }
        (_, "whole") if text(&job["id"]) == JOBS[0] => shallow(case, bytes),
        ("P1/nesting-wire.json" | "P5/proof-file-empty-source-empty-target.json", "whole") => {
            first::observe(frozen, job, case, bytes)
        }
        (name, "whole") if name.starts_with("P2/finding__") => {
            first::observe(frozen, job, case, bytes)
        }
        ("P7/admission.json", "whole") => snapshot(frozen, job, case, bytes),
        _ => unreachable!(),
    };
    let requested = super::array(&job["fields"]);
    assert_eq!(requested.len(), fields.len());
    for field in requested.iter().map(text) {
        assert!(fields.iter().any(|(name, _)| *name == field), "{field}");
    }
    fields.extend([
        ("id", job["id"].clone()),
        ("suite_sha256", Json::from(suite)),
        ("input_sha256", Json::from(measured)),
    ]);
    Json::object(fields)
}
