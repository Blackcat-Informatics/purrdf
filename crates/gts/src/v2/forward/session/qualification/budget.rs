// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Account for cold, observed and cached range reads of one P10 publication.

use super::{Frozen, Json, array, cbor, descriptors::BOUNDS, key_id, text, uint};
use crate::v2::{
    ReadCapacity, ReadGraph, read,
    snapshot::{
        BootstrapRead, SnapshotBounds, SnapshotError, SnapshotReader, SnapshotRole,
        native::{NativeManifest, QuadOrder},
    },
};

pub(super) const ENTRY: &str = "P10/snapshot-budget/cases.json";

fn limits(input: &Json) -> SnapshotBounds {
    let limit = |name, default| input.get(name).map_or(default, uint);
    SnapshotBounds {
        blocks: limit("blocks_per_query", BOUNDS.blocks),
        requests: limit("requests", BOUNDS.requests),
        physical: limit("physical_bytes", BOUNDS.physical),
        per_request: limit("bytes_per_request", BOUNDS.per_request),
        decoded: limit("decoded_bytes", BOUNDS.decoded),
        per_encoded_frame: limit("encoded_per_frame", BOUNDS.per_encoded_frame),
        per_frame: limit("decoded_per_frame", BOUNDS.per_frame),
        ..BOUNDS
    }
}

pub(super) fn observe(
    frozen: &Frozen,
    document: &Json,
    case: &Json,
    job: &Json,
    measured: &str,
) -> Json {
    assert_eq!(
        text(&document["source"]),
        "../snapshot-publication/standalone.bin"
    );
    let file = frozen.bytes("P10/snapshot-publication/standalone.bin");
    let size = file.len() as u64;
    let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
        panic!("expected a generation 2 publication")
    };
    graph.require_current_registry().unwrap();
    let [(end, observed)] = graph.snapshot_publications.as_slice() else {
        panic!("one observed publication")
    };
    assert_eq!(*end, size);
    let pin = key_id(&document["publication"]);
    assert_eq!(observed.publication(), pin);
    let initial = text(&case[1]);
    let fill = |at, out: &mut [u8]| {
        let start = usize::try_from(at).unwrap();
        out.copy_from_slice(&file[start..start + out.len()]);
        Ok(Some(out.len()))
    };
    let mut ranges = Vec::new();
    let mut io = SnapshotReader::new(size, limits(&case[2]), |at, out: &mut [u8]| {
        ranges.push((at, out.len() as u64));
        fill(at, out)
    });
    let mut verified = Vec::new();
    let mut step = "close";
    let outcome = (|| {
        let cold;
        let catalog = match initial {
            "cold" => {
                cold = io.open(BootstrapRead::Exact, Some(pin))?;
                &cold
            }
            "observed" | "cached" => observed,
            _ => panic!("unknown initial evidence"),
        };
        verified.push("publication");
        step = "manifest";
        let selected = if initial == "cached" {
            SnapshotReader::new(size, BOUNDS, fill).select(catalog, None)?
        } else {
            io.select(catalog, None)?
        }
        .unwrap();
        assert_eq!(
            selected.binding().manifest.digest,
            key_id(&document["manifest"])
        );
        let manifest = NativeManifest::open(&selected)?;
        verified.push("manifest");
        step = "leaf";
        let leaf = manifest.located_root(QuadOrder::Spog).unwrap();
        assert_eq!(leaf.digest, key_id(&document["leaf"]));
        let block = io.read_block(leaf, SnapshotRole::Block)?;
        let body = cbor::decode(block.body(), cbor::Limits::DEFAULT).unwrap();
        let [row] = body.as_array().unwrap()[2].as_array().unwrap().as_slice() else {
            panic!("one quad")
        };
        assert!(
            row.as_array()
                .unwrap()
                .iter()
                .map(|field| u64::try_from(field.as_integer().unwrap()).unwrap())
                .eq(array(&document["row"]).iter().map(uint))
        );
        verified.push("leaf");
        Ok::<_, SnapshotError>(())
    })();
    let missing = match outcome {
        Ok(()) => Json::Null,
        Err(SnapshotError::Capacity) => Json::from(step),
        Err(other) => panic!("unexpected error on {step}: {other:?}"),
    };
    let traffic = io.traffic();
    assert_eq!(traffic.requests, ranges.len() as u64);
    let names = ranges.into_iter().map(|(at, len)| {
        let name = ["locator", "close", "manifest", "leaf"]
            .into_iter()
            .find(|name| {
                let range = &document["ranges"][*name];
                (uint(&range[0]), uint(&range[1])) == (at, len)
            })
            .expect("unknown requested extent");
        Json::from(name)
    });
    Json::object([
        ("id", job["id"].clone()),
        ("suite_sha256", job["suite_sha256"].clone()),
        ("input_sha256", Json::from(measured)),
        ("requests", Json::array(names)),
        (
            "verified",
            Json::array(verified.into_iter().map(Json::from)),
        ),
        ("missing", missing),
        ("blocks", Json::from(traffic.blocks)),
        ("decoded_bytes", Json::from(traffic.decoded)),
    ])
}
