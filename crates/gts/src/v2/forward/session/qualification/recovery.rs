// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Observations from generation 2 file recovery, parity and proof checks.
use super::{
    Frozen, Json, admission, array, cbor, digest, framing, graph, hex, parity, prefix, primitives,
    proofs, registry, text,
};
use crate::v2::{FrameType, FramingDamage, LinkState, ParityFindingKind, RdfGraph};

pub(super) fn requested(job: &Json) -> bool {
    let id = text(&job["id"]);
    if id == "P4/chunker-two-byte-step.json#0" {
        return true;
    }
    if !id.starts_with("P5/") || admission::JOBS.contains(&id) {
        return false;
    }
    match text(&job["access"]) {
        "record" => id.starts_with("P5/parity-"),
        "whole" => {
            matches!(array(&job["fields"]), [read, _, ..] if text(read) == "read_result")
                || matches!(
                    id,
                    "P5/recover-a.json#1"
                        | "P5/recover-c.json#1"
                        | "P5/proof-file-detached-frame.json#2"
                )
        }
        _ => false,
    }
}

// The companion file is the intact reference. Walk the damaged operand
// independently so that the positions come from recovery, before repair.
fn repaired_copy(frozen: &Frozen, name: &str, case: &Json, original: &[u8]) -> Json {
    let damaged = frozen.bytes(&format!("P5/{name}.case.bin"));
    registry::with_read(case, &damaged, |file| {
        let graph = graph(file);
        let repaired = graph.repaired.as_deref().expect("verified repair");
        if name == "recover-a" {
            return Json::object([(
                "repaired_copy_equals_original",
                Json::from(repaired == original),
            )]);
        }
        assert_eq!(repaired, original);
        let [recovery] = graph.parity_recoveries.as_slice() else {
            panic!("one parity resumption")
        };
        assert!(recovery.detached);
        let f3 = graph
            .frame_wire
            .iter()
            .find(|f| f.offset > recovery.offset)
            .unwrap();
        assert!(f3.detached);
        assert_eq!(f3.link, LinkState::Linked);
        let positions = graph
            .frame_wire
            .iter()
            .take_while(|f| f.offset <= f3.offset)
            .map(|frame| Json::from(frame.position));
        Json::object([("f3_position", Json::array(positions))])
    })
    .unwrap()
}

fn short_run(frozen: &Frozen, graph: &RdfGraph<'_>, input: &[u8]) -> Json {
    let intact = frozen.bytes("P5/parity-short-run.intact.bin");
    assert_eq!(intact.len(), input.len());
    let mut changed = input
        .iter()
        .zip(&intact)
        .enumerate()
        .filter_map(|(i, (a, b))| (a != b).then_some(i));
    let first = changed.next().expect("damaged span");
    let last = changed.next_back().unwrap_or(first);
    let mut outcomes = graph.parity_findings.iter().filter_map(|v| match v.kind {
        ParityFindingKind::Repaired(_) => {
            assert_eq!(graph.repaired.as_deref(), Some(intact.as_slice()));
            Some("repaired")
        }
        ParityFindingKind::RepairFailed(_) => {
            assert!(graph.repaired.is_none());
            Some("repair_failed")
        }
        _ => None,
    });
    let outcome = outcomes.next().expect("repair verdict");
    assert_eq!(outcomes.next(), None);
    Json::object([
        (
            "damaged",
            Json::array([first, last + 1 - first].map(Json::from)),
        ),
        ("outcome", Json::from(outcome)),
    ])
}

fn parity_result(name: &str, graph: &RdfGraph<'_>, input: &[u8]) -> Json {
    let frames: Vec<_> = graph
        .frame_wire
        .iter()
        .filter(|f| f.frame_type == Some(FrameType::Parity as u64))
        .collect();
    match name {
        "recover-foreign" => {
            let [own] = frames.as_slice() else {
                panic!("one accepted parity frame")
            };
            Json::object([
                (
                    "resumed_at_offset",
                    Json::array(graph.parity_recoveries.iter().map(|r| Json::from(r.offset))),
                ),
                ("own_parity_offset", Json::from(own.offset)),
            ])
        }
        "recover-rounds-straddle" => {
            let [first, second] = frames.as_slice() else {
                panic!("two spans")
            };
            Json::object([
                (
                    "span_0_first",
                    Json::from(parity::span_first(input, first.offset)),
                ),
                (
                    "span_1_first",
                    Json::from(parity::span_first(input, second.offset)),
                ),
                (
                    "parity_positions",
                    Json::array(frames.iter().map(|frame| Json::from(frame.position))),
                ),
            ])
        }
        _ => {
            let [only] = frames.as_slice() else {
                panic!("one closing span")
            };
            parity::span(input, only.offset)
        }
    }
}

pub(super) fn observe(
    frozen: &Frozen,
    table: &Json,
    job: &Json,
    case: &Json,
    input: &[u8],
) -> Vec<(&'static str, Json)> {
    let id = text(&job["id"]);
    if id == "P4/chunker-two-byte-step.json#0" {
        return vec![("result", primitives::paired(input))];
    }
    let (name, _) = id
        .strip_prefix("P5/")
        .unwrap()
        .split_once(".json#")
        .unwrap();
    if name.starts_with("proof-") {
        return proofs::companion(frozen, name, case, input);
    }
    if matches!(name, "recover-a" | "recover-c") {
        return vec![("result", repaired_copy(frozen, name, case, input))];
    }
    registry::with_read(case, input, |file| {
        let mut wire = Vec::new();
        file.write_read_result(&mut wire, |_| panic!("generation one"))
            .unwrap();
        let mut fields = vec![("read_result", Json::String(hex::encode(&wire)))];
        if array(&job["fields"]).len() == 1 {
            return fields;
        }
        let graph = graph(file);
        let result = match name {
            "parity-short-run" => short_run(frozen, graph, input),
            "recover-foreign" | "recover-rounds-straddle" => parity_result(name, graph, input),
            _ if name.starts_with("parity-span-") => parity_result(name, graph, input),
            "recover-scan-witness" => {
                let Some(FramingDamage::Undelimitable { length, .. }) = graph.framing_tail else {
                    panic!("undelimitable tail")
                };
                Json::object([("region_bytes", Json::from(length))])
            }
            "recover-no-signature" => {
                let repaired = graph.repaired.as_deref().expect("repaired signed file");
                let record = registry::report(case, repaired).unwrap();
                fields.push((
                    "repaired_copy_read_result",
                    Json::String(hex::encode(&record)),
                ));
                fields.push(("repaired_copy_sha256", Json::String(digest(repaired))));
                return fields;
            }
            _ => {
                let report = cbor::decode_deterministic(&wire, cbor::Limits::DEFAULT).unwrap();
                let file = prefix::array(&prefix::array(&report)[6]);
                framing::framing(table, name, input, file)
            }
        };
        fields.push(("result", result));
        fields
    })
    .unwrap_or_else(|stop| panic!("{id}: {stop:?}"))
}
