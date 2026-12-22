// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P10 discovery on standalone layouts. Publication integrity and
//! transport have no dependency on reconstructing the original source.

use super::{Frozen, Json, cbor, descriptors::BOUNDS, digest, hex, key_id, prefix, text};
use crate::v2::{
    FileEnd, ReadCapacity, ReadGraph, read,
    snapshot::{
        BootstrapRead, ProjectionVariant, SnapshotCatalog, SnapshotError, SnapshotLocation,
        SnapshotOffer, SnapshotRangeInput, SnapshotReader, SnapshotRole, SnapshotSelector,
        SnapshotWriter,
        native::{NativeManifest, QuadOrder},
    },
};

pub(super) const ENTRY: &str = "P10/snapshot-publication/discovery.json";
pub(super) const STANDALONE: &str = "P10/snapshot-publication/standalone.bin";

// Verify the immutable file independently of each cold reader. A bounded
// suffix alone cannot prove where the closing segment starts.
pub(super) fn catalog(file: &[u8]) -> SnapshotCatalog {
    let ReadGraph::Second(graph) = read(file, ReadCapacity::default()).unwrap() else {
        panic!("expected a generation 2 publication")
    };
    graph.require_current_registry().unwrap();
    assert!(graph.frame_failures.is_empty());
    assert!(graph.framing_tail.is_none());
    assert_eq!(graph.end, FileEnd::AtValidCommit);
    let [(end, observed)] = graph.snapshot_publications.as_slice() else {
        panic!("expected one verified publication")
    };
    assert_eq!(*end, file.len() as u64);
    *observed
}

pub(super) fn projected_row(
    reader: &mut SnapshotReader<impl SnapshotRangeInput>,
    leaf: SnapshotLocation,
) -> Result<[u64; 4], SnapshotError> {
    let block = reader.read_block(leaf, SnapshotRole::Block)?;
    let body = cbor::decode(block.body(), cbor::Limits::DEFAULT).unwrap();
    let [kind, family, rows] = prefix::array(&body) else {
        panic!("expected a leaf")
    };
    assert_eq!((prefix::uint(kind), prefix::uint(family)), (3, 2));
    let [row] = prefix::array(rows) else {
        panic!("expected a single quad")
    };
    let quad: &[cbor::Value; 4] = prefix::array(row).try_into().unwrap();
    Ok(quad.each_ref().map(prefix::uint))
}

#[derive(Clone, Copy)]
enum Request {
    State([u8; 32]),
    Default(BootstrapRead),
    Packing,
    Publish,
}

fn measure(file: &[u8], request: Request) -> Json {
    let checked = catalog(file);
    let size = file.len() as u64;
    let mut ranges = Vec::new();
    let mut reader = SnapshotReader::new(size, BOUNDS, |at: u64, out: &mut [u8]| {
        let start = usize::try_from(at).unwrap();
        out.copy_from_slice(&file[start..start + out.len()]);
        ranges.push(Json::array([Json::from(at), Json::from(out.len() as u64)]));
        Ok(Some(out.len()))
    });
    let bootstrap = match request {
        Request::Default(method) => method,
        _ => BootstrapRead::Exact,
    };
    let opened = reader.open(bootstrap, Some(checked.publication())).unwrap();
    assert_eq!(opened, checked);
    let selector = match request {
        Request::State(state) => Some(SnapshotSelector::State(ProjectionVariant::Visible, state)),
        _ => None,
    };
    let selected = reader.select(&opened, selector).unwrap().unwrap();
    let binding = selected.binding();
    assert_eq!(Some(binding), checked.default_binding());
    if matches!(request, Request::Publish) {
        // The standalone inventory has one offer. Its layout ends at
        // the manifest. Reproduce the entire suffix from that boundary.
        let prefix = binding.manifest.start + binding.manifest.encoded;
        let offer = SnapshotOffer {
            binding,
            dataset: selected.dataset(),
            position: (0, 2),
        };
        let (suffix, pin) = SnapshotWriter::new(Vec::new(), prefix, BOUNDS.per_frame)
            .unwrap()
            .publish(&[offer])
            .unwrap();
        assert_eq!(suffix, file[usize::try_from(prefix).unwrap()..]);
        assert_eq!(pin, checked.publication());
        return Json::String(hex::encode(&pin));
    }
    let mut fields = if matches!(request, Request::Packing) {
        let manifest = NativeManifest::open(&selected).unwrap();
        let leaf = manifest.located_root(QuadOrder::Spog).unwrap();
        let row = projected_row(&mut reader, leaf).unwrap();
        vec![
            (
                "publication",
                Json::String(hex::encode(&opened.publication())),
            ),
            ("row", Json::array(row.into_iter().map(Json::from))),
            ("dataset", Json::String(hex::encode(&selected.dataset()))),
        ]
    } else {
        let traffic = reader.traffic();
        vec![
            ("source_bytes", Json::from(size)),
            ("requests", Json::from(traffic.requests)),
            ("decoded_bytes", Json::from(traffic.decoded)),
            (
                "manifest",
                Json::String(hex::encode(&binding.manifest.digest)),
            ),
        ]
    };
    let traffic = reader.traffic();
    assert_eq!(traffic.requests, ranges.len() as u64);
    fields.push(("physical_bytes", Json::from(traffic.physical)));
    fields.push(("ranges", Json::array(ranges)));
    Json::object(fields)
}

pub(super) fn observe(
    frozen: &Frozen,
    name: &str,
    document: &Json,
) -> Option<(&'static str, Json)> {
    let standalone = |request| measure(&frozen.bytes(STANDALONE), request);
    let (field, result) = match name {
        "first_publication" => ("first_publication", standalone(Request::Publish)),
        "standalone" => (
            "standalone",
            standalone(Request::State(key_id(&document["source_state"]))),
        ),
        "default_exact" => (
            "default_exact",
            standalone(Request::Default(BootstrapRead::Exact)),
        ),
        "default_prefetch" => (
            "default_prefetch",
            standalone(Request::Default(BootstrapRead::Prefetch)),
        ),
        "packing_rows" => (
            "packing_rows",
            Json::array(
                [STANDALONE, "P10/snapshot-publication/repacked.bin"]
                    .map(|path| measure(&frozen.bytes(path), Request::Packing)),
            ),
        ),
        _ => return None,
    };
    assert_eq!(result, document[field], "{field}");
    Some((field, result))
}

pub(super) fn invocation(frozen: &Frozen, job: &Json, case: &Json) -> Option<Json> {
    assert_eq!(text(&job["references"]["source"]), ENTRY);
    let data = frozen.bytes(ENTRY);
    assert_eq!(digest(&data), text(&case["source_sha256"]));
    let name = text(&case["source_row"]["case"]);
    // The appended invocation requires a different file and source prefix.
    if name != "standalone" {
        return None;
    }
    let document = super::json::read_slice(&data, super::json::Limits::DEFAULT).unwrap();
    let (_, result) = observe(frozen, name, &document).unwrap();
    for key in ["requests", "ranges", "manifest"] {
        assert_eq!(result[key], case["transport"][key], "{key}");
    }
    let answer = Json::object([(
        "publication",
        Json::from("committed by a closing segment and its verified root (QS-4)"),
    )]);
    assert_eq!(answer, case["expected"]);
    Some(answer)
}
