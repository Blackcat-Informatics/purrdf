// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P10 snapshot locator observations at immutable file extents.

use std::path::Path;

use super::{
    Delivered, Event, Json, Stream, array, cbor, hex, key_id, load_json, prefix, text, uint,
};
use crate::v2::read::file_findings::{TORN_TAIL, UNDELIMITABLE_INPUT};
use crate::v2::{
    ReadCapacity, ReadGraph, ReadLabellingLimits, ReadLimits, ReadWork, SignatureInputs,
    WholeFileRead, read_core_with_file_outcome,
};

pub(super) const ENTRY: &str = "P10/snapshot-publication/locator.json";

pub(super) fn derive(source: &mut Vec<u8>, job: &Json, case: &Json) {
    let recipe = &job["recipe"];
    let [slice] = array(&recipe["slices"]) else {
        panic!("one snapshot prefix")
    };
    let [start, length] = array(slice) else {
        panic!("snapshot prefix extent")
    };
    assert_eq!(uint(start), 0);
    let length = usize::try_from(uint(length)).unwrap();
    assert!(length <= source.len());
    source.truncate(length);
    let suffix = text(&recipe["append"]);
    assert_eq!(suffix, text(&case["suffix_hex"]));
    source.extend(hex::decode(suffix).unwrap());
}

#[derive(Default)]
struct Read {
    report: Vec<u8>,
    publication: Option<[u8; 32]>,
    earlier: Vec<(u64, [u8; 32])>,
}

impl Read {
    fn forward(bytes: &[u8], limits: ReadCapacity, width: usize) -> Self {
        let mut result = Self::default();
        let mut stream = Stream::core_with_work(
            limits,
            ReadWork::default(),
            SignatureInputs::default(),
            None,
        );
        let mut delivery = Delivered::default();
        for part in bytes.chunks(width) {
            stream
                .feed(part, |event| match event {
                    Event::SnapshotPublication { end, catalog, .. } => {
                        if end == bytes.len() as u64 {
                            result.publication = Some(catalog.publication());
                        } else {
                            result.earlier.push((end, catalog.publication()));
                        }
                    }
                    other => delivery.accept(other),
                })
                .unwrap();
        }
        result.report = delivery
            .report(&stream, true, ReadLabellingLimits::default())
            .unwrap();
        result
    }

    fn whole(bytes: &[u8], limits: ReadCapacity) -> Self {
        let signatures = SignatureInputs::default();
        let read = read_core_with_file_outcome(
            bytes,
            ReadLimits {
                second_generation: limits,
                ..ReadLimits::default()
            },
            &signatures,
            None,
        )
        .unwrap();
        let mut result = Self::default();
        read.write_read_result(&mut result.report, |_| panic!("generation 2 only"))
            .unwrap();
        let WholeFileRead::Opened(file) = read else {
            panic!("expected the snapshot source")
        };
        let ReadGraph::Second(graph) = file.graph else {
            panic!("generation 2 only")
        };
        graph.require_current_registry().unwrap();
        result.publication = graph
            .snapshot_publications
            .iter()
            .find(|(end, _)| *end == bytes.len() as u64)
            .map(|(_, catalog)| catalog.publication());
        result
    }
}

fn encoded<'a>(findings: impl Iterator<Item = &'a cbor::Value>) -> Json {
    Json::array(findings.map(|finding| Json::String(hex::encode(&cbor::encode(finding)))))
}

pub(super) fn observe(
    root: &Path,
    job: &Json,
    suite: &str,
    document: &Json,
    case: &Json,
    bytes: &[u8],
    measured: &str,
) -> Json {
    assert_eq!(
        uint(&document["prefix_length"]),
        uint(&job["recipe"]["slices"][0][1])
    );
    let ordinal = uint(&document["segment_ordinal"]);
    let mut capacity = ReadCapacity::default();
    capacity.payload.decoded_bytes_per_frame = uint(&case["decoded_bytes_per_frame"]);
    let earlier = array(&job["fields"])
        .iter()
        .any(|field| text(field) == "earlier_verified_extents");
    let result = match text(&job["access"]) {
        "whole" => {
            let mut whole = Read::whole(bytes, capacity);
            if earlier {
                // Only the forward API reports publication at an intermediate extent.
                whole.earlier = Read::forward(bytes, capacity, 1).earlier;
            }
            whole
        }
        "forward" => {
            let narrow = Read::forward(bytes, capacity, 1);
            let wide = Read::forward(bytes, capacity, bytes.len());
            assert_eq!(narrow.report, wide.report);
            assert_eq!(narrow.publication, wide.publication);
            assert_eq!(narrow.earlier, wide.earlier);
            narrow
        }
        other => panic!("unknown locator access {other}"),
    };
    if !result.earlier.is_empty() {
        let discovery = load_json(&root.join("P10/snapshot-publication/discovery.json"));
        let first = key_id(&discovery["first_publication"]);
        for (_, publication) in &result.earlier {
            assert_eq!(*publication, first, "earlier verified publication");
        }
    }
    let record = cbor::decode(&result.report, cbor::Limits::default()).unwrap();
    let file = prefix::array(&prefix::array(&record)[6]);
    assert_eq!(prefix::uint(&file[0]), 2);
    let segment = prefix::array(&file[1])
        .iter()
        .map(prefix::array)
        .find(|entry| prefix::uint(&entry[0]) == ordinal)
        .expect("named snapshot segment");
    for entry in prefix::array(&file[1]) {
        assert_eq!(
            prefix::array(&prefix::array(entry)[5]),
            [
                cbor::Value::from(2_u8),
                cbor::Value::from(crate::v2::REGISTRY_VERSION)
            ]
        );
    }
    let frames = prefix::array(&segment[16]);
    let [root_frame, commit] = frames else {
        panic!("expected the closing root and commit")
    };
    let root = prefix::array(root_frame);
    let last_frame = prefix::uint(&prefix::array(commit)[0]);
    let mut fields = vec![
        ("id", job["id"].clone()),
        ("suite_sha256", Json::from(suite)),
        ("input_sha256", Json::from(measured)),
        (
            "publication",
            result
                .publication
                .map_or(Json::Null, |id| Json::String(hex::encode(&id))),
        ),
        (
            "root_capacity_findings",
            encoded(
                prefix::array(&root[10])
                    .iter()
                    .filter(|finding| prefix::uint(&prefix::array(finding)[0]) == 20),
            ),
        ),
        (
            "closing_item_findings",
            encoded(prefix::array(&segment[17]).iter().filter(|finding| {
                prefix::optional(&prefix::array(finding)[3])
                    .is_some_and(|position| position > last_frame)
            })),
        ),
        (
            "file_framing_findings",
            encoded(prefix::array(&file[2]).iter().filter(|finding| {
                matches!(
                    prefix::uint(&prefix::array(finding)[0]),
                    TORN_TAIL | UNDELIMITABLE_INPUT
                )
            })),
        ),
    ];
    if earlier {
        fields.push((
            "earlier_verified_extents",
            Json::array(result.earlier.into_iter().map(|(end, _)| Json::from(end))),
        ));
    }
    Json::object(fields)
}
