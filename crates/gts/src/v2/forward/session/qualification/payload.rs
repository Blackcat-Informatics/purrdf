// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P1 reference payload, commit, parity and independent repair observations.

use super::{Event, Json, ResultCursor, SegmentProgressChange, Stream, digest, hex, text};
use crate::v2::forward::{BlobRecord, PayloadVerdict, Value};
use crate::v2::stored_reference::{DirectPayloads, Observed, ObservedPayload};
use crate::v2::{
    FrameRecordFinding, Header, Item, LinkState, ParityCheck, ParityFindingKind, PayloadBudget,
    PayloadDamageReason, PayloadOutcome, PayloadRefusal, PayloadState, PayloadUnchecked, RdfGraph,
    ReadGraph, ReadLimits, SegmentVerifier, read_with_limits,
};

pub(super) const ENTRY: &str = "P1/payload-reference.json";

type Fields = Vec<(&'static str, Json)>;

fn graph(bytes: &[u8], limits: ReadLimits) -> RdfGraph<'_> {
    let ReadGraph::Second(graph) = read_with_limits(bytes, limits).unwrap() else {
        panic!("generation 2 only")
    };
    graph.require_current_registry().unwrap();
    graph
}

// P1 requests the second chunk by default. The chain and foreign-target
// probes judge the reference after its immediate predecessor or next opener.
fn location(label: &str) -> (u64, usize) {
    match label {
        "chain" => (0, 3),
        "foreign" => (1, 1),
        _ => (0, 2),
    }
}

fn status(outcome: PayloadOutcome) -> Json {
    match outcome {
        PayloadOutcome::Verified => Json::from("verified"),
        PayloadOutcome::Damaged => Json::from("damaged"),
        PayloadOutcome::Unchecked(PayloadUnchecked::ExceedsCapacity) => {
            Json::array([Json::from("unchecked"), Json::from("exceeds_capacity")])
        }
        other => panic!("unexpected payload outcome {other:?}"),
    }
}

// A whole read retains the verdict but releases the decoded chunk. Reopen
// the verified prefix through the segment verifier to inspect the bytes,
// their budget charge, and the range root before adding the commit.
fn verified(bytes: &[u8], limits: ReadLimits, charge_only: bool, fields: &mut Fields) {
    let opener = Item::first(bytes).unwrap().unwrap();
    let header = Header::decode(opener).unwrap();
    let registry = header.registry_version();
    assert_eq!(registry.get(), crate::v2::REGISTRY_VERSION);
    let mut verifier = SegmentVerifier::new(header.identifier().unwrap(), registry);
    let mut targets = DirectPayloads::new(registry, 0);
    let mut budget = PayloadBudget::new(limits.second_generation.payload);
    let mut rest = &bytes[opener.bytes().len()..];
    let mut identifiers = Vec::new();
    let mut position = 0;
    while let Some(item) = Item::first(rest).unwrap() {
        rest = &rest[item.bytes().len()..];
        let Some(frame) = item.frame().unwrap() else {
            break;
        };
        position += 1;
        let ordinal = verifier.ordinary_count();
        let wire = frame.check_wire(verifier.predecessor(), None, registry);
        let check = frame
            .check_prepared_with(&wire, &mut budget, &targets.before(ordinal))
            .unwrap();
        if position == 2 {
            let PayloadState::Verified(ref decoded) = check.payload.state else {
                panic!("verified reference")
            };
            if charge_only {
                fields.push(("charged_through_item", Json::from(budget.charged())));
                return;
            }
            fields.push(("decoded_hex", Json::String(hex::encode(decoded))));
        }
        if !frame.transparent() {
            assert_eq!(check.link.state, LinkState::Linked);
            let id = check.link.effective_identifier.unwrap();
            identifiers.push(Json::String(hex::encode(&id)));
            targets
                .record(
                    ordinal,
                    &Observed {
                        envelope: &frame,
                        malformed: check.malformed.is_some(),
                        link: check.link.state,
                        payload: ObservedPayload::of(&check.payload.state),
                    },
                )
                .unwrap();
        }
        let accepted = verifier
            .accept_checked(&frame, check, &budget, None, None)
            .unwrap();
        if let Some(commit) = accepted.commit {
            assert!(commit.valid);
            let claim = accepted.frame.commit_claim.unwrap();
            fields.push(("commit_root", Json::String(hex::encode(claim.root))));
        }
        if let Some(parity) = accepted.parity {
            let ParityCheck::Table { table, .. } = parity else {
                panic!("verified parity table")
            };
            let span = table.span();
            fields.push((
                "span",
                Json::array([Json::from(span.start), Json::from(span.end)]),
            ));
        }
    }
    fields.push(("identifiers", Json::array(identifiers)));
}

fn finding(value: FrameRecordFinding) -> Json {
    match value {
        FrameRecordFinding::PayloadDamaged(reason) => Json::array([
            Json::from("damaged_frame"),
            Json::from(match reason {
                PayloadDamageReason::ReferenceTarget => "reference_target",
                PayloadDamageReason::Digest => "payload_digest",
                PayloadDamageReason::Length => "decoded_length",
                other => panic!("unexpected payload damage {other:?}"),
            }),
        ]),
        FrameRecordFinding::PayloadUnchecked(PayloadRefusal::TotalDecoded(count)) => Json::array([
            Json::from("exceeds_capacity"),
            Json::from("total_decoded"),
            Json::from(count),
        ]),
        other => panic!("unexpected reference finding {other:?}"),
    }
}

fn whole(bytes: &[u8], limits: ReadLimits, label: &str) -> Json {
    let read = graph(bytes, limits);
    let at = location(label);
    let wire = read
        .frame_wire
        .iter()
        .find(|wire| (wire.segment, wire.position) == at)
        .unwrap();
    let mut fields = vec![("payload", status(wire.payload))];
    if at.0 != 0 {
        fields.push(("segment", Json::from(wire.segment)));
    }
    if at.1 != 2 {
        fields.push(("item", Json::from(wire.position as u64)));
    }
    if wire.payload == PayloadOutcome::Verified {
        let charge_only = label == "exact-at-reference";
        if !charge_only {
            assert!(wire.stored.is_none());
            fields.push(("stored", Json::from("absent")));
            fields.push((
                "committed_frames",
                Json::from(read.segment_durability[0].committed_frames),
            ));
        }
        verified(bytes, limits, charge_only, &mut fields);
    } else {
        let findings: Vec<_> = read.frame_envelope_findings(at.0, at.1).unwrap().collect();
        let [value] = findings.as_slice() else {
            panic!("expected one finding {findings:?}")
        };
        fields.push(("finding", finding(*value)));
    }
    match label {
        "short-at-reference" => {
            fields.push(("complete", Json::Bool(read.into_complete_rdf().is_ok())));
        }
        "parity" => {
            let mismatch = read.parity_findings.iter().any(|problem| {
                matches!(
                    problem.kind,
                    ParityFindingKind::DataMismatch(_) | ParityFindingKind::ParityMismatch(_)
                )
            });
            fields.push(("parity_mismatch", Json::Bool(mismatch)));
        }
        "repair" => {
            let repaired = read.repaired.as_deref().unwrap();
            assert!(
                read.parity_findings
                    .iter()
                    .any(|problem| matches!(problem.kind, ParityFindingKind::Repaired(_)))
            );
            let fresh = graph(repaired, limits);
            fields.extend([
                ("target_payload", status(read.frame_wire[0].payload)),
                ("repair", Json::from("repaired")),
                ("repaired_sha256", Json::String(digest(repaired))),
                ("fresh_payload", status(fresh.frame_wire[1].payload)),
            ]);
        }
        _ => {}
    }
    Json::object(fields)
}

fn forward(bytes: &[u8], limits: ReadLimits, width: usize) -> Json {
    let mut stream = Stream::core_with_work(
        limits.second_generation,
        limits.work,
        crate::v2::SignatureInputs::default(),
        None,
    );
    let mut decoded = None;
    let mut checked = None;
    let mut openers = 0;
    for part in bytes.chunks(width) {
        stream
            .feed(part, |event| match event {
                Event::Opener(opener) => {
                    assert!(opener.state.current());
                    openers += 1;
                }
                Event::Arrival(at, Value::Blob(BlobRecord::Unit { bytes, .. }))
                    if at.position == 2 =>
                {
                    decoded = Some(hex::encode(bytes));
                }
                Event::Fold(frame) if frame.position == 2 => checked = Some(frame.checks),
                _ => {}
            })
            .unwrap();
    }
    assert_eq!(openers, 1);
    let checked = checked.unwrap();
    assert_eq!(checked.payload, PayloadVerdict::Verified);
    assert!(checked.stored.is_none());
    let changes = stream
        .result_delta(true, &mut ResultCursor::default(), |_| {})
        .unwrap();
    let count = changes
        .segments()
        .find_map(|change| match change {
            SegmentProgressChange::Set(progress) => Some(progress.committed_frames),
            SegmentProgressChange::Remove(_) => None,
        })
        .unwrap();
    let mut fields = vec![
        ("payload", Json::from("verified")),
        ("stored", Json::from("absent")),
        ("committed_frames", Json::from(count)),
    ];
    verified(bytes, limits, false, &mut fields);
    let result = Json::object(fields);
    assert_eq!(text(&result["decoded_hex"]), decoded.unwrap());
    result
}

pub(super) fn observe(bytes: &[u8], limits: ReadLimits, case: &Json, access: &str) -> Json {
    let label = text(&case["label"]);
    match access {
        "whole" => whole(bytes, limits, label),
        "forward" => {
            assert_eq!(label, "reference-whole-and-forward");
            let narrow = forward(bytes, limits, 1);
            assert_eq!(narrow, forward(bytes, limits, bytes.len()));
            narrow
        }
        _ => panic!("unsupported access {access}"),
    }
}
