// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Map the P10 abstract shape operations to the native page parser,
//! manifest header, reference depth and decode admission checks.

use super::super::{SnapshotBounds, SnapshotTraffic, catalog};
use super::{CatalogProblem, Page, SnapshotError, SnapshotLocation, Target, next_depth};
use purrdf_hash::hex;
use purrdf_lex::{cbor::head, json::Value};

pub(in crate::v2) const ENTRY: &str = "P10/snapshot-descriptors/shapes.json";

fn uint(value: &Value) -> u64 {
    value.as_u64().unwrap()
}

// In the description the digest is hexadecimal. Other text in a numeric
// position must reach the ordinary decoder as text.
fn target(out: &mut Vec<u8>, value: &Value) {
    if let Some(items) = value.as_array() {
        head::push_head(out, head::ARRAY, items.len() as u64);
        for item in items {
            target(out, item);
        }
    } else if let Some(text) = value.as_str() {
        if let Some(digest) = hex::decode_32(text) {
            head::write_bytes(out, &digest).unwrap();
        } else {
            head::write_text(out, text).unwrap();
        }
    } else {
        head::push_head(out, head::UNSIGNED, uint(value));
    }
}

fn page(case: &Value, encoded: u64, decoded: u64) -> &'static str {
    let children = case["children"].as_array().unwrap();
    let mut bytes = vec![0x83, 4];
    head::push_head(&mut bytes, head::UNSIGNED, uint(&case["level"]));
    head::push_head(&mut bytes, head::ARRAY, children.len() as u64);
    for child in children {
        bytes.push(0x82);
        let raw = hex::decode(child[0].as_str().unwrap()).unwrap();
        head::write_bytes(&mut bytes, &raw).unwrap();
        target(&mut bytes, &child[1]);
    }
    let root = Page {
        location: SnapshotLocation {
            start: uint(&case["parent_offset"]),
            encoded,
            decoded,
            digest: [0; 32],
        },
        level: None,
        lower: None,
        upper: None,
    };
    match root.parse(&bytes) {
        Ok((_, entries)) => {
            let known = entries.iter().all(|(_, target)| match target {
                Target::Primary(entry) => entry.known_policy(),
                Target::Secondary(class, entry) => *class <= 6 && (1..=4).contains(&entry.coverage),
                Target::Page(_) => true,
            });
            if known { "ok" } else { "unsupported" }
        }
        Err(SnapshotError::Catalog(problem)) => match problem {
            CatalogProblem::Children => "structure:children",
            CatalogProblem::Order => "structure:order",
            CatalogProblem::Key => "structure:key",
            CatalogProblem::Classes => "structure:serves",
            other => panic!("unexpected page finding {other:?}"),
        },
        Err(SnapshotError::Wire(_)) => "structure:target",
        Err(SnapshotError::Extent) => "structure:located",
        Err(other) => panic!("unexpected page error {other}"),
    }
}

pub(in crate::v2) fn observe(case: &Value, bounds: SnapshotBounds) -> &'static str {
    let op = case["type"].as_str().unwrap();
    match op {
        "manifest" => {
            if catalog::manifest_form(uint(&case["version"]), uint(&case["arity"])).is_err() {
                return "structure:arity";
            }
            if case.get("mask").is_some_and(|mask| mask.as_u64().is_none()) {
                return "structure:mask";
            }
        }
        "nesting" => {
            let depth = (0..uint(&case["depth"])).try_fold(0, |d, _| next_depth(d));
            if depth.is_err() {
                return "structure:nesting";
            }
        }
        "page" | "admit" => {
            let encoded = uint(&case["encoded"]);
            let decoded = uint(&case["decoded"]);
            if (op == "page" || case.get("page").and_then(Value::as_bool) == Some(true))
                && catalog::check_page_size(encoded, decoded).is_err()
            {
                return "structure:size";
            }
            if op == "page" {
                return page(case, encoded, decoded);
            }
            let limits = SnapshotBounds {
                per_frame: uint(&case["caller_decoded"]),
                ..bounds
            };
            if SnapshotTraffic::default().admit(limits, decoded).is_err() {
                return "incomplete";
            }
        }
        _ => panic!("unexpected catalog operation {op}"),
    }
    "ok"
}
