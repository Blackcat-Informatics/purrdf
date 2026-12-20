// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P5 unit selection and independent occurrence scans.

use std::num::NonZeroUsize;

use super::{Json, Sha256, array, hex, indexes::Indexes, key_id, summary::identifier, text, uint};
use crate::v2::frame::BODY_BYTES;
use crate::v2::{
    FrameType, ReadLimits, SignatureInputs, SubstringCoverage, SubstringPlan, SubstringTarget,
    ValueName, WholeSubstringRead,
};

pub(super) const ENTRY: &str = "P5/string-index.json";

pub(super) fn keys(case: &Json) -> Json {
    let unit = hex::decode(text(&case["input"]["bytes_hex"])).unwrap();
    let keys = crate::v2::unit_keys(&unit).unwrap();
    Json::object([(
        "keys",
        Json::array(
            keys.into_iter()
                .map(|key| Json::String(format!("{key:016x}"))),
        ),
    )])
}

fn target(request: &Json) -> SubstringTarget {
    // The schedule places the request coordinates in the second plan field.
    let tuple = &request["plan"][1];
    assert_eq!(uint(&tuple[2][0]), 1);
    SubstringTarget {
        segment: 0,
        position: uint(&tuple[0]),
        member: match array(&tuple[1]) {
            [tag] if uint(tag) == 1 => None,
            [tag, member] if uint(tag) == 2 => Some(uint(member)),
            _ => panic!("malformed pack coordinate"),
        },
        name: ValueName {
            digest: key_id(&tuple[2][1]),
            length: uint(&tuple[3]),
        },
    }
}

fn plan(value: SubstringPlan) -> Json {
    let target = value.target;
    assert_eq!(target.segment, 0);
    let member = target.member.map_or_else(
        || Json::array([Json::from(1_u64)]),
        |index| Json::array([Json::from(2_u64), Json::from(index)]),
    );
    let name = Json::array([
        Json::from(1_u64),
        Json::String(hex::encode(&target.name.digest)),
    ]);
    Json::array([
        Json::from(value.decision.as_str()),
        Json::array([
            Json::from(target.position),
            member,
            name,
            Json::from(target.name.length),
        ]),
        identifier(value.index_id),
        identifier(value.signer),
    ])
}

fn probe(checked: &WholeSubstringRead<'_>, audience: &[u8], request: &Json) -> (Json, Vec<u8>) {
    let literal = hex::decode(text(&request["literal_hex"])).unwrap();
    let limit = uint(&request["probe_limit"]);
    let target = target(request);
    let start = BODY_BYTES.get();
    let result = checked.probe(target, audience, &literal, limit);
    let cost = BODY_BYTES.get() - start;
    (record(&literal, limit, result, cost), literal)
}

pub(super) fn record(literal: &[u8], limit: u64, result: SubstringPlan, cost: u64) -> Json {
    Json::object([
        ("literal_hex", Json::String(hex::encode(literal))),
        ("probe_limit", Json::from(limit)),
        ("plan", plan(result)),
        ("target_body_bytes", Json::from(cost)),
    ])
}

pub(super) fn observe<'a>(
    access: &str,
    case: &Json,
    bytes: &[u8],
    evidence: &[u8],
    limits: ReadLimits,
    keys: impl Fn() -> SignatureInputs<'a>,
) -> Json {
    // Bind the caller's authorization to this exact object. Recompression
    // changes that authorization even for equal decoded units.
    let authority = Sha256::digest(evidence);
    let audience = Sha256::digest(bytes);
    let checked = match access {
        "whole" => WholeSubstringRead::read(evidence, limits, &keys(), &authority).unwrap(),
        "forward" => WholeSubstringRead::read_forward(
            evidence,
            NonZeroUsize::MIN,
            limits,
            keys(),
            &authority,
        )
        .unwrap(),
        _ => panic!("unsupported access {access}"),
    };
    let frames = Indexes::read(bytes, limits, keys(), FrameType::StringIndex, access);
    let label = text(&case["label"]);
    let mut plans = Vec::new();
    let mut offsets = Vec::new();
    let mut targets = Vec::new();
    let mut joined = None;
    for request in array(&case["result"]["plans"]) {
        let (observed, literal) = probe(&checked, &audience, request);
        let unit = target(request);
        plans.push(observed);
        if matches!(label, "plain" | "zstd" | "window-only-negative") {
            let mut hits = Vec::new();
            // Zero filter credit forces an exact scan independently of the plan.
            let result = checked
                .search(unit, &audience, &literal, 0, |at| hits.push(Json::from(at)))
                .unwrap();
            assert_eq!(
                result.coverage,
                SubstringCoverage::Scanned {
                    body_bytes: unit.name.length,
                }
            );
            offsets.push(Json::array(hits));
        }
        if case.get("stream_order").is_some() {
            assert_eq!(joined.get_or_insert_with(|| literal.clone()), &literal);
            targets.push(unit);
        }
    }
    let mut fields = vec![("plans", Json::array(plans))];
    if let Some(order) = case.get("stream_order") {
        let units: Vec<_> = array(order)
            .iter()
            .map(|n| targets[usize::try_from(uint(n)).unwrap()])
            .collect();
        let mut hits = Vec::new();
        checked
            .search_joined(&units, &audience, &joined.unwrap(), |offset| {
                hits.push(Json::from(u64::try_from(offset).unwrap()));
            })
            .unwrap()
            .unwrap();
        fields.push(("stream_match_offsets", Json::array(hits)));
    }
    if !offsets.is_empty() {
        fields.push(("scan_offsets", Json::array(offsets)));
    }
    let verified = checked.verified_index_items();
    match label {
        "reference-and-pack" | "three-unit-join" | "contradictions-and-grammar" => {
            fields.push((
                "verified_items",
                Json::array(verified.into_iter().map(Json::from)),
            ));
            if label == "contradictions-and-grammar" {
                fields.push(("findings_by_item", frames.findings()));
            }
        }
        "filter-capacity" | "sealed-target" => {
            fields.push(("item", Json::from(frames.item())));
            fields.push(("finding", frames.finding()));
        }
        "plain" | "zstd" | "untrusted" | "window-only-negative" => {
            let item = frames.item();
            if label != "untrusted" {
                fields.push(("item", Json::from(item)));
            }
            assert_eq!(verified, [item]);
            fields.push(("claim", Json::from("verified")));
            if matches!(label, "plain" | "zstd") {
                assert_eq!(frames.metadata, [item]);
                assert_eq!(frames.signed, [item]);
                fields.push(("fold", Json::from("not_content")));
                fields.push(("signature", Json::from("valid")));
            }
        }
        "stale-recompression" => assert_ne!(authority, audience),
        _ => panic!("unsupported substring case {label}"),
    }
    Json::object(fields)
}
