// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Independent projection expectations and their local registry 3 sources.

use std::path::Path;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::snapshot::{ProjectionVariant, SnapshotProjection};
use purrdf_gts::v2::{ReadCapacity, ReadGraph, read};
use purrdf_lex::json::Value;

pub(super) fn cases(file: &str) -> Value {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../gts/tests/fixtures/v2/proposals/snapshot-projection-fidelity");
    purrdf_lex::json::read(&std::fs::read_to_string(base.join(file)).unwrap()).unwrap()
}

pub(super) fn project(case: &Value, variant: ProjectionVariant) -> (SnapshotProjection, [u8; 32]) {
    let name = case["input_file"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap();
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../gts/tests/golden/snapshot/fidelity");
    // The appended case selects the first commit, before the empty graph.
    let first = if name == "appended.bin" {
        "directed.bin"
    } else {
        name
    };
    let state = match first {
        "project__annotation-count-lost.bin" => {
            "5c44348e9dfa9e834e27955d3301e5195be1393d1f38124840c9b984a219ec7a"
        }
        "project__reifier-annotation.bin" => {
            "e96b4b936440b70d302ccc2f8171d567428c7e4920fb5d5b00b2915e60167c28"
        }
        "project__rich-fold.bin" => {
            "089ea3aed7102c8ac1bedd72875c4eec5f99cfbd66cbc804f85da93548568f90"
        }
        "project__empty-graph-hidden.bin" => {
            "8a79a19a4d1f48eb5d12887504a635d72fc7ec34b0f45d397680ad466542b63a"
        }
        "project__triple-term-nested.bin" => {
            "2328263c8f31c3dd1532c697dba1ab64c44df036bd9c3e53d0b4263a2d237a0a"
        }
        "source.bin" => "7cff64a1c0203f9ee9c8419604436495e43900995fddaf1926f9ba7d25fb17a9",
        "project__language-case.bin" => {
            "50afa1b2d092dca269afeec9b83f7a5cec2a897cfefe19fe504d8bd372fda43b"
        }
        "directed.bin" => "a4053f161f3a7ada0553772430bb3534597622875adf561290a486c7dc4444ff",
        "relative-empty.bin" => "780d1cfbdafa1cf08939a05e70aa67d9a198e286695536a96794bda37d44e35f",
        "twins-za.bin" => "1b0f6366f8da443d2f41b278f67345dd4679416057dc8a93d471120ea95f151f",
        "twins-az.bin" => "f15b2c0646b2ac58c7f567f9a1eebc8d44a8d997fd797810f80d4b602da64344",
        _ => panic!("missing registry 3 source for {name}"),
    };
    let mut bytes = std::fs::read(base.join(first)).unwrap();
    if name == "appended.bin" {
        bytes.extend(std::fs::read(base.join("relative-empty.bin")).unwrap());
    }
    let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("expected generation 2")
    };
    let (units, lines, size) = if name.starts_with("twins-") {
        (1_000_000, 2, 4096)
    } else {
        let capacity = &case["capacity"];
        (
            capacity["labelling_units"].as_u64().unwrap(),
            capacity["labelled_lines"].as_u64().unwrap(),
            capacity["labelled_bytes_per_read"].as_u64().unwrap(),
        )
    };
    let projection = graph
        .snapshot_projection(
            purrdf_hash::hex::decode_32(state).unwrap(),
            variant,
            Limit::new(units),
            &mut LabellingCapacity::new(lines, size),
        )
        .unwrap();
    (projection, *purrdf_hash::blake3::hash(&bytes).as_bytes())
}
