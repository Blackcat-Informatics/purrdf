// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Abstract QS-13 to QS-15 operations. The input supplies the core rows
//! and verification verdicts. The physical catalog jobs check the byte pins.

use super::{Json, Sha256, array, text, uint};
use crate::v2::snapshot::{
    Decision, DescriptorEffect, DescriptorEntry, DescriptorFinding, DescriptorInspection,
    DescriptorOutcome, DescriptorRef, DescriptorScope, ProjectionVariant, QueryClass,
    SnapshotBinding, SnapshotLocation, native::NativeAnswerGrade,
};

pub(super) const ENTRY: &str = "P10/snapshot-descriptors/cases.json";

// The abstract operation names each object by a symbol. Use the symbol's
// bytes as a separate immutable extent. No location is submitted as a
// physical range or used as a publication pin.
fn symbol(name: &Json) -> SnapshotLocation {
    let bytes = text(name).as_bytes();
    SnapshotLocation {
        start: 0,
        encoded: bytes.len() as u64,
        decoded: bytes.len() as u64,
        digest: Sha256::digest(bytes),
    }
}

fn scope(input: &Json, descriptor: DescriptorRef) -> DescriptorScope {
    DescriptorScope {
        state: symbol(&input["source"]).digest,
        variant: match uint(&input["variant"]) {
            1 => ProjectionVariant::Visible,
            2 => ProjectionVariant::Whole,
            other => panic!("projection {other}"),
        },
        dataset: symbol(&input["dataset"]).digest,
        audience: uint(&input["audience"]),
        manifest: symbol(&input["manifest"]).digest,
        kind: descriptor.kind,
        revision: descriptor.revision,
        payload: descriptor.payload.digest,
        coverage: descriptor.coverage,
    }
}

fn entry(row: &Json) -> DescriptorEntry {
    DescriptorEntry {
        descriptor: DescriptorRef {
            kind: u8::try_from(uint(&row["kind"])).unwrap(),
            revision: u8::try_from(uint(&row["revision"])).unwrap(),
            coverage: uint(&row["coverage"]),
            payload: symbol(&row["id"]),
        },
        classes: array(&row["serves"])
            .iter()
            .fold(0, |mask, class| mask | (1 << (uint(class) - 1))),
        requirement: uint(&row["requirement"]),
    }
}

fn inspect(
    row: &Json,
    scope: DescriptorScope,
    entry: DescriptorEntry,
    matches: bool,
) -> DescriptorInspection {
    use DescriptorInspection as Check;
    // The abstract §8.6 reader exercises only the single-block revisions.
    // P10 §8.7 explicitly keeps this capability boundary for statistics.
    if entry.descriptor.revision != 1 || !matches!(entry.descriptor.kind, 1..=4) {
        return Check::Unsupported;
    }
    if !matches {
        return Check::Binding;
    }
    if row.get("withheld").and_then(Json::as_bool) == Some(true) {
        return Check::Withheld(entry.descriptor.payload);
    }
    match text(&row["payload"]) {
        "ok" => {}
        "digest_mismatch" => return Check::Payload,
        other => panic!("payload {other}"),
    }
    let flag = |name: &str| row[name].as_bool().unwrap();
    if !flag("verified") && !flag("attested") {
        return if array(&row["witnesses"]).is_empty() {
            Check::Advisory
        } else {
            Check::UnverifiedWitness
        };
    }
    if flag("covers_query") {
        Check::Exclusion(scope)
    } else if let Some(bound) = row.get("bound") {
        Check::CountInterval(scope, 0, uint(bound))
    } else if !array(&row["candidates"]).is_empty() {
        Check::Candidates(scope)
    } else {
        Check::Advisory
    }
}

fn finding(value: DescriptorFinding) -> Json {
    Json::from(match value {
        DescriptorFinding::Binding => "binding",
        DescriptorFinding::Unsupported => "unsupported",
        DescriptorFinding::Withheld(_) => "withheld",
        DescriptorFinding::Capacity(_) => "capacity",
        DescriptorFinding::Certification(_) => "certification",
        DescriptorFinding::Payload => "payload",
        DescriptorFinding::Unverified => "unverified",
    })
}

pub(super) fn observe(case: &Json, document: &Json) -> Json {
    let class = match text(&case["query"]["class"]) {
        "pattern_scan" => QueryClass::Pattern,
        "text_search" => QueryClass::Text,
        "count" => QueryClass::Count,
        "ask" => QueryClass::Exists,
        other => panic!("class {other}"),
    };
    let rows = array(&case["core_rows"]);
    let grade = match text(&case["core"]) {
        "complete" if rows.is_empty() => NativeAnswerGrade::Absent,
        "complete" => NativeAnswerGrade::Exact,
        "partial" => NativeAnswerGrade::Incomplete,
        other => panic!("core {other}"),
    };
    let mut decision = Decision::new(class, grade, rows.len() as u64);
    let mut used = Vec::new();
    let mut findings = Vec::new();
    let mode = text(&case["invocation"]);
    let required = mode == "required";
    if required && case.get("discovery").and_then(Json::as_str) == Some("unavailable") {
        decision.discovery_failure();
        findings.push(Json::from("certification"));
    }
    let bindings = &document["bindings"];
    let selected = &bindings[text(&case["binding"])];
    let card = case.get("card");
    if mode != "core_only" {
        assert!(required || mode == "accelerator");
        if card.is_some_and(|c| bindings[text(&c["binding"])] != *selected) {
            findings.push(finding(DescriptorFinding::Binding));
        } else {
            for row in array(&card.unwrap_or(case)["descriptors"]) {
                if array(&case["disabled"]).contains(&row["id"])
                    || !Decision::selects(required, uint(&row["requirement"]))
                {
                    continue;
                }
                let entry = entry(row);
                let declared = &bindings[text(&row["binding"])];
                let assertion = scope(declared, entry.descriptor);
                let actual = scope(selected, entry.descriptor);
                let binding = SnapshotBinding {
                    state: actual.state,
                    variant: actual.variant,
                    manifest: symbol(&selected["manifest"]),
                    authority: None,
                };
                let effect = decision
                    .consider(
                        entry,
                        || Ok(inspect(row, assertion, entry, declared == selected)),
                        |s| s.covers(binding, actual.dataset, actual.audience, entry.descriptor),
                    )
                    .unwrap();
                match effect {
                    DescriptorEffect::Candidates | DescriptorEffect::Exclusion => {
                        used.push(row["id"].clone());
                    }
                    DescriptorEffect::Finding(value) => findings.push(finding(value)),
                    DescriptorEffect::Ignored | DescriptorEffect::Bound => {}
                }
            }
        }
    }
    let result = decision.finish();
    let outcome = match result.outcome {
        DescriptorOutcome::Exact => "exact",
        DescriptorOutcome::Absent => "absent",
        DescriptorOutcome::Incomplete => "incomplete",
        DescriptorOutcome::Unsupported => "unsupported",
        DescriptorOutcome::Failed => "failed",
    };
    let complete = matches!(
        result.outcome,
        DescriptorOutcome::Exact | DescriptorOutcome::Absent
    );
    let value = if complete && class == QueryClass::Exists {
        Json::from(result.outcome == DescriptorOutcome::Exact)
    } else {
        Json::Null
    };
    let rows = if class != QueryClass::Exists
        && (complete
            || (result.outcome == DescriptorOutcome::Incomplete
                && !required
                && class != QueryClass::Count))
    {
        Json::array(rows.to_vec())
    } else {
        Json::Null
    };
    Json::object([
        ("outcome", Json::from(outcome)),
        ("value", value),
        ("rows", rows),
        ("used", Json::array(used)),
        ("findings", Json::array(findings)),
        (
            "lower_bound",
            result.lower_bound.map_or(Json::Null, Json::from),
        ),
        (
            "upper_bound",
            result.upper_bound.map_or(Json::Null, Json::from),
        ),
    ])
}
