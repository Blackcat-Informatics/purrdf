// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P9 conversion transactions over first-generation source bytes.

use super::super::{array, hex, limits, stop_record, text};
use super::{Json, RdfGraph, proof_record, reference_bytes};
use crate::reader::{
    ConversionCapacity, ConversionError, ConversionReason, convert, verify_conversion_proof,
};
use crate::v2::{FrameType, ReadCapacity, ReadGraph, ReadLimits, read};
use purrdf_lex::cbor;

pub(in super::super) const CONVERSIONS: usize = 110;

pub(in super::super) fn is_conversion(entry: &str) -> bool {
    (entry.starts_with("P9/convert__") && entry != "P9/convert__storage-two-converters.json")
        || entry.starts_with("P9/proof__")
}

// The capacity examples apply sub-minimum limits within one transaction
// group. The enclosing declaration gives the ordinary limits.
fn capacity(entry: &str, ordinal: usize, mut value: ConversionCapacity) -> ConversionCapacity {
    match entry {
        "P9/convert__capacity-items.json" => value.read.items = [4, 3][ordinal],
        "P9/convert__capacity-total.json" => {
            value.read.payload.decoded_bytes_per_read = [300, 200][ordinal];
        }
        "P9/convert__order-earlier-item-wins.json" => {
            value.read.payload.decoded_bytes_per_frame = 199;
        }
        "P9/convert__capacity-size.json" => value.labelled_lines = [9, 10][ordinal],
        "P9/convert__result-frame-above-capacity.json" if ordinal == 1 => {
            value.read.payload.decoded_bytes_per_frame = 3000;
        }
        _ => {}
    }
    value
}

fn stop_name(reason: ConversionReason) -> &'static str {
    match reason {
        ConversionReason::SourceDamaged => "source_damaged",
        ConversionReason::SourceNotDecodable => "source_not_decodable",
        ConversionReason::UnrepresentableTerm => "unrepresentable_term",
        ConversionReason::UnrepresentableFrame => "unrepresentable_frame",
        ConversionReason::SourceNotDeterministic => "source_not_deterministic",
        ConversionReason::SourceExceedsCapacity => "source_exceeds_capacity",
        ConversionReason::ContentMismatch => "content_mismatch",
    }
}

fn image(bytes: &[u8]) -> Json {
    if bytes.len() > 65_536 {
        Json::object([
            ("length", Json::from(bytes.len() as u64)),
            (
                "blake3",
                Json::from(hex::encode(purrdf_hash::blake3::hash(bytes).as_bytes())),
            ),
        ])
    } else {
        Json::object([("hex", Json::from(hex::encode(bytes)))])
    }
}

fn graph(bytes: &[u8]) -> RdfGraph<'_> {
    let ReadGraph::Second(graph) = read(bytes, ReadCapacity::default()).unwrap() else {
        panic!("conversion did not produce generation 2");
    };
    graph.require_current_registry().unwrap();
    graph
}

fn depth(input: &[u8]) -> u64 {
    let bound = cbor::Limits {
        max_depth: crate::v2::NESTING_LIMIT,
    };
    let (_, used) = cbor::structural_prefix(input, bound).unwrap();
    let frame = cbor::StructuralItem::parse(&input[used..], bound).unwrap();
    let data = frame.get("d").unwrap().unwrap();
    let mut item = data.get("deep").unwrap().unwrap();
    let mut count = 0;
    while let Some(mut children) = item.array() {
        item = children.next().unwrap().unwrap();
        assert!(children.next().is_none());
        count += 1;
    }
    count
}

#[derive(Default)]
struct Group {
    results: Vec<Json>,
    extra: Vec<(&'static str, Json)>,
}

impl Group {
    fn observe(
        &mut self,
        entry: &str,
        bytes: &[u8],
        capacity: ConversionCapacity,
    ) -> Option<Vec<u8>> {
        let mut result = None;
        let mut row = vec![("source", image(bytes))];
        match convert(bytes, capacity) {
            Ok(output) => {
                let canonical = reference_bytes(&output.result, ReadLimits::default());
                assert!(
                    verify_conversion_proof(bytes, &canonical, output.proof, capacity)
                        .unwrap()
                        .holds(),
                    "{entry}: conversion proof failed"
                );
                let proof = proof_record(output.proof);
                self.measure(entry, &canonical, &output.result, &proof);
                row.extend([("result", image(&canonical)), ("proof", proof)]);
                result = Some(canonical);
            }
            Err(ConversionError::Stopped(stop)) => row.push((
                "stopped",
                Json::object([
                    ("reason", Json::from(stop_name(stop.reason))),
                    ("offset", Json::from(stop.offset)),
                ]),
            )),
            Err(ConversionError::ReadStopped(stop)) => {
                row.push((
                    "read_stopped",
                    Json::from(hex::encode(&stop_record(stop.stopped))),
                ));
            }
            Err(error) => panic!("{entry}: {error}"),
        }
        self.results.push(Json::object(row));
        result
    }

    fn measure(&mut self, entry: &str, canonical: &[u8], native: &[u8], proof: &Json) {
        match entry {
            "P9/convert__capacity-size.json" => {
                let size = graph(canonical).labelling_size().unwrap();
                self.extra
                    .push(("size", Json::from(u64::try_from(size).unwrap())));
            }
            "P9/convert__result-frame-above-capacity.json" => {
                let mut other = 0;
                let mut index = None;
                for frame in &graph(canonical).frame_wire {
                    let length = frame.decoded_length.unwrap();
                    if frame.frame_type == Some(FrameType::Index as u64) {
                        assert!(index.replace(length).is_none());
                    } else {
                        other = other.max(length);
                    }
                }
                self.extra.extend([
                    ("index_decoded_length", Json::from(index.unwrap())),
                    ("largest_other", Json::from(other)),
                ]);
            }
            "P9/convert__total-no-option.json" if self.results.is_empty() => {
                self.extra.push((
                    "same_bytes_without_encoder",
                    Json::from(canonical == native),
                ));
            }
            "P9/proof__check-holds.json" => self.extra.push(("proof", proof.clone())),
            _ => {}
        }
    }
}

pub(in super::super) fn conversions(
    entry: &str,
    case: &Json,
    job: &Json,
    input: &[u8],
    suite: &str,
    measured: &str,
) -> Json {
    let (read, work, labels) = limits(&case["capacity"]);
    let mut base = ConversionCapacity {
        read,
        labelled_lines: labels.lines_per_fold,
        labelled_bytes_per_read: labels.bytes_per_read,
        labelling_units: Some(work.labelling_units),
    };
    let include_digest = match array(&job["fields"]) {
        [only] if text(only) == "result" => false,
        [result, digest] if text(result) == "result" && text(digest) == "result_sha256" => true,
        _ => panic!("{entry}: unsupported conversion fields"),
    };
    let mut group = Group::default();
    let mut result_digest = None;
    if include_digest {
        // Each digest case binds its entire source directly.
        let converted = group
            .observe(entry, input, base)
            .expect("scheduled conversion result");
        result_digest = Some(super::digest(&converted));
    } else if entry == "P9/convert__not-first-generation.json" {
        // The supplier's second source is empty.
        let _ = group.observe(entry, input, base);
        let _ = group.observe(entry, &[], base);
    } else {
        let rebuilt = (entry == "P9/convert__capacity-rebuilt.json").then(|| {
            let unlimited = convert(input, base).unwrap();
            let total = graph(&unlimited.result)
                .blobs
                .iter()
                .map(|b| b.name.length)
                .sum::<u64>();
            group.extra.push(("T", Json::from(total)));
            total
        });
        // Only the first input has its own schedule binding. Further sources
        // in the same job are embedded alongside the conversion records. Read
        // only the source parameter there. Compute every returned field afresh.
        for (ordinal, invocation) in array(&case["result"]["conversions"]).iter().enumerate() {
            let source = &invocation["source"];
            let inline;
            let bytes = if ordinal == 0 || source.get("hex").is_none() {
                assert_eq!(image(input), *source, "{entry}: source binding");
                input
            } else {
                inline = hex::decode(text(&source["hex"])).unwrap();
                &inline
            };
            assert!(
                bytes.starts_with(&[0xd9, 0xd9, 0xf7]),
                "{entry}: expected a generation 1 source"
            );
            if let Some(total) = rebuilt {
                base.read.rebuilt_bytes = [total - 1, total][ordinal];
            }
            let _ = group.observe(entry, bytes, capacity(entry, ordinal, base));
        }
    }
    if entry == "P9/convert__deep-value.json" {
        let [row] = group.results.as_slice() else {
            panic!("one nested input")
        };
        group.extra.extend([
            ("depth_of_the_conversion", Json::from(depth(input))),
            ("source_bytes", Json::from(input.len() as u64)),
            ("stopped", Json::from(row.get("result").is_none())),
        ]);
    }
    group
        .extra
        .push(("conversions", Json::array(group.results)));
    let mut fields = vec![
        ("id", job["id"].clone()),
        ("suite_sha256", Json::from(suite)),
        ("input_sha256", Json::from(measured)),
        ("result", Json::object(group.extra)),
    ];
    if let Some(value) = result_digest {
        fields.push(("result_sha256", Json::String(value)));
    }
    Json::object(fields)
}
