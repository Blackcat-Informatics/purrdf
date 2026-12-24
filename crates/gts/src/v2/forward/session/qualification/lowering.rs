// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P3 §§6.2a and 6.4. Check the diagnostic fold against a reference
//! labelling and retain the exact bytes the lowering gives its hash.

mod examples;
mod render;

use super::{Json, array, digest, graph, limits, prefix, registry, text, uint};
use crate::v2::{ContentLabellingRefusal, RdfGraph, canonical};
use purrdf_core::canonical_labelling::{LoweringRefusal, reference::FoldInspection};
use purrdf_hash::hex;
use purrdf_lex::cbor;
use std::collections::BTreeMap;

type Fields = Vec<(&'static str, Json)>;

pub(super) fn requested(job: &Json) -> bool {
    let id = text(&job["id"]);
    id.starts_with("P3/lowering-") && !id.starts_with("P3/lowering-doubling")
}

fn hex_text(bytes: &[u8]) -> Json {
    Json::String(hex::encode(bytes))
}

fn node_name(digest: &[u8]) -> String {
    format!("n#{}", hex::encode(&digest[..4]))
}

struct Evidence {
    fold: FoldInspection,
    inputs: BTreeMap<[u8; 32], Vec<u8>>,
    blanks: Vec<usize>,
    names: Vec<String>,
    nodes: Vec<(usize, [u8; 32])>,
}

impl Evidence {
    fn measure(read: &RdfGraph<'_>, capacity: &Json) -> Self {
        let (_, _, budget) = limits(capacity);
        let mut inputs = BTreeMap::new();
        let fold = canonical::inspect_fold(read, budget, |message, hash| {
            assert!(inputs.insert(hash, message.to_vec()).is_none());
        });
        let measured = read
            .read_labelling()
            .unwrap()
            .file
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap();
        assert_eq!(Some(fold.labelled.digest), measured.content_digest);
        assert_eq!(fold.labelled.lines, measured.canonical_lines());
        assert_eq!(fold.labelled.placements, measured.placements());
        assert_eq!(&fold.labelled.record, measured.statistics());
        let mut names = Vec::new();
        let mut blanks = Vec::new();
        let mut nodes = Vec::new();
        for id in 0..fold.lines.blank_nodes() {
            let source = fold.lines.source(id);
            assert_eq!(source, measured.lines.source(id));
            let value = cbor::decode_deterministic(source, cbor::Limits::DEFAULT).unwrap();
            match prefix::array(&value) {
                [segment, label] => {
                    blanks.push(id);
                    let label = str::from_utf8(label.as_bytes().unwrap()).unwrap();
                    names.push(format!("_:({},{label})", prefix::uint(segment)));
                }
                [term] => {
                    let hash: [u8; 32] = term.as_bytes().unwrap().try_into().unwrap();
                    assert!(inputs.contains_key(&hash));
                    nodes.push((id, hash));
                    names.push(node_name(&hash));
                }
                _ => panic!("source identifier"),
            }
        }
        Self {
            fold,
            inputs,
            blanks,
            names,
            nodes,
        }
    }
}

fn size(read: &RdfGraph<'_>) -> Json {
    Json::from(u64::try_from(read.labelling_size().unwrap()).unwrap())
}

fn content(read: &RdfGraph<'_>) -> Json {
    let file = read
        .read_labelling()
        .unwrap()
        .file
        .as_ref()
        .unwrap()
        .as_ref()
        .unwrap();
    hex_text(&file.content_digest.unwrap())
}

fn common(read: &RdfGraph<'_>, first: &[u8], evidence: &Evidence, branching: bool) -> Fields {
    let (set, depth) = render::entries(evidence);
    let file = read
        .read_labelling()
        .unwrap()
        .file
        .as_ref()
        .unwrap()
        .as_ref()
        .unwrap();
    let [lines, records, _] = file.index_counts();
    let nodes = Json::array((0..evidence.nodes.len()).map(|i| render::node(evidence, i, false)));
    let labelled = &evidence.fold.labelled;
    vec![
        ("sha256", Json::String(digest(first))),
        ("bytes", Json::from(first.len() as u64)),
        ("refusal", Json::Null),
        ("size", size(read)),
        ("content_digest", content(read)),
        ("lines", Json::from(lines)),
        ("records", Json::from(records)),
        ("nested_terms", Json::from(evidence.nodes.len() as u64)),
        ("weight", Json::from(evidence.fold.weight)),
        ("labelled", Json::from(evidence.fold.lines.len() as u64)),
        ("max_depth_of_a_triple_term", Json::from(depth)),
        ("term_nodes", nodes),
        ("blank_positions", render::positions(evidence)),
        ("labelled_set", set),
        ("guaranteed", Json::from(file.statistics().guaranteed)),
        ("walk", render::walk(evidence, branching)),
        ("oracle_guaranteed", Json::from(labelled.record.guaranteed)),
        ("oracle_digest", hex_text(&labelled.digest)),
    ]
}

fn refusal(result: Option<&ContentLabellingRefusal>, weight: u64, limit: u64) -> Json {
    let Some(ContentLabellingRefusal::Lowering(LoweringRefusal::Weight {
        weight: w,
        total,
        capacity,
    })) = result
    else {
        panic!("weight refusal")
    };
    assert_eq!((*w, *total, *capacity), (weight, 0, limit));
    Json::from("refusal_weight")
}

fn deep(read: &RdfGraph<'_>, case: &Json, input: &[u8]) -> Json {
    let [first, second] = array(&case["capacities_read"]) else {
        panic!("two reads")
    };
    assert_eq!(second, &case["capacity"]);
    let limit = uint(&second["labelled_bytes_per_read"]);
    let mut request = case.clone();
    request["capacity"] = first.clone();
    registry::with_read(&request, input, |file| {
        let original = graph(file);
        let evidence = Evidence::measure(original, first);
        let count = evidence.nodes.len();
        let actual = read.read_labelling().unwrap();
        let [own] = actual.segments.as_slice() else {
            panic!("one segment")
        };
        let second = Json::object([
            ("labelled_bytes_per_read", Json::from(limit)),
            (
                "own_fold",
                refusal(
                    own.content_digest.as_ref().err(),
                    evidence.fold.weight,
                    limit,
                ),
            ),
            (
                "fold_of_the_file",
                refusal(actual.file.as_ref().err(), evidence.fold.weight, limit),
            ),
        ]);
        Json::object([
            ("n", Json::from(original.rdf.lines().count() as u64)),
            ("size", size(original)),
            ("weight", Json::from(evidence.fold.weight)),
            ("second_read", second),
            ("nested_terms", Json::from(count as u64)),
            ("content_digest", content(original)),
            ("sha256", Json::String(digest(input))),
            ("bytes", Json::from(input.len() as u64)),
            ("Ddeep", content(original)),
            ("first_node", render::node(&evidence, 0, true)),
            ("last_node", render::node(&evidence, count - 1, true)),
        ])
    })
    .unwrap()
}

fn repeated(table: &Json, read: &RdfGraph<'_>, case: &Json, input: &[u8]) -> Json {
    let segments: Vec<_> = read.segments_with_extents().collect();
    let [first, second] = segments.as_slice() else {
        panic!("two segments")
    };
    let one = &input[first.bytes.clone()];
    assert_eq!(one, &input[second.bytes.clone()]);
    let combined = Evidence::measure(read, &case["capacity"]);
    let two = Json::object([
        ("sha256", Json::String(digest(input))),
        ("content_digest", content(read)),
        (
            "term_node_digests",
            Json::array(combined.nodes.iter().map(|(_, d)| hex_text(d))),
        ),
        ("positions", render::positions(&combined)),
        (
            "node_positions",
            Json::array(
                combined
                    .nodes
                    .iter()
                    .map(|(id, _)| combined.fold.labelled.placements[*id].position),
            ),
        ),
    ]);
    registry::with_read(case, one, |file| {
        let single = graph(file);
        let evidence = Evidence::measure(single, &case["capacity"]);
        for segment in &read.read_labelling().unwrap().segments {
            assert_eq!(
                segment.content_digest.as_ref().unwrap().unwrap(),
                evidence.fold.labelled.digest
            );
        }
        let [blank] = evidence.blanks.as_slice() else {
            panic!("single blank")
        };
        let source = evidence.fold.lines.source(*blank);
        let hash = evidence
            .inputs
            .iter()
            .find(|(_, bytes)| bytes.as_slice() == source)
            .unwrap()
            .0;
        let mut result = common(single, one, &evidence, false);
        let mut wire = Vec::new();
        file.write_read_result(&mut wire, |_| panic!("generation one"))
            .unwrap();
        result.extend([
            ("findings", registry::findings::all(table, &wire)),
            ("Hu", hex_text(hash)),
            ("Dblank", hex_text(&evidence.nodes[0].1)),
            ("file_of_two_segments", two),
        ]);
        Json::object(result)
    })
    .unwrap()
}

pub(super) fn observe(table: &Json, job: &Json, case: &Json, input: &[u8]) -> Fields {
    let name = text(&job["id"])
        .strip_prefix("P3/lowering-")
        .unwrap()
        .strip_suffix(".json#0")
        .unwrap();
    registry::with_read(case, input, |file| {
        let read = graph(file);
        let result = match name {
            "deep" => deep(read, case, input),
            "blank-inside" => repeated(table, read, case, input),
            _ => {
                let evidence = Evidence::measure(read, &case["capacity"]);
                let mut fields = common(read, input, &evidence, name == "twins-one-component");
                examples::extend(&mut fields, name, &evidence, read, case, input);
                Json::object(fields)
            }
        };
        let mut wire = Vec::new();
        file.write_read_result(&mut wire, |_| panic!("generation one"))
            .unwrap();
        vec![("read_result", hex_text(&wire)), ("result", result)]
    })
    .unwrap()
}
