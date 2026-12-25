// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Whole-file P4, P7 and P9 observations on the pinned registry 3 inputs.

use std::io::{self, Write};
use std::process::{Command, Stdio};

use purrdf_core::canonical_labelling::{Kind, LabellingCapacity, Limit};
use purrdf_lex::cbor::head;

use super::{Frozen, Json, Selection, array, digest, hex, run_selection, settings, text};
use crate::reader::{ConversionCapacity, ConversionProof, convert, verify_conversion_proof};
use crate::v2::{
    CompactionOutcome, FrameType, RdfGraph, ReadGraph, ReadLimits, SegmentWriter, SignatureInputs,
    WholeFileRead, compact, read_core_with_file_outcome,
    writer::storage::{reconstruct, use_compressed},
};

pub(super) const CHUNKER: &str = "P4/chunker-restart.json";
mod conversions;
pub(super) mod payloads;
pub(super) use conversions::{CONVERSIONS, conversions, is_conversion};
pub(super) const CHOICE: &str = "P7/canonical__constants__storage-choice.json";
pub(super) const READS: &[&str] = &[
    "P4/canon-blob-set-preserved.json#1",
    "P4/canon-hidden.json#1",
    "P4/canon-value-region-literals.json#1",
    "P4/canon-value-region-typed-octets.json#1",
    "P7/canonical__construction.json#0",
    "P7/read__not-this-format.json#0",
    "P7/read__not-this-format.json#1",
    "P7/read__not-this-format.json#2",
    "P7/read__sealed-snapshot.json#0",
    "P7/read__sealed-snapshot.json#1",
    "P9/convert__storage-two-converters.json#0",
    "P9/convert__storage-two-converters.json#1",
    "P9/convert__storage-two-converters.json#2",
    "P9/convert__storage-two-converters.json#3",
];

#[test]
#[ignore = "requires the pinned GTS suite and its x86-64 reference filter"]
fn registry_three_storage_observations() {
    assert_eq!(std::env::consts::ARCH, "x86_64");
    let version = Command::new(settings("GTS_ZSTD_REFERENCE"))
        .arg("--version")
        .output()
        .expect("reference encoder version");
    assert!(version.status.success());
    assert_eq!(version.stdout, b"10507\n");
    run_selection(Selection::Storage);
}

// The supplier filter reads to EOF before emitting its one frame.
pub(super) fn reference(payload: &[u8]) -> io::Result<Vec<u8>> {
    let mut child = Command::new(settings("GTS_ZSTD_REFERENCE"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let written = child.stdin.take().expect("piped input").write_all(payload);
    let result = child.wait_with_output()?;
    written?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "GTS reference encoder failed ({})",
            result.status
        )));
    }
    Ok(result.stdout)
}

pub(super) fn operation(entry: &str, input: &[u8]) -> Json {
    if entry == CHUNKER {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_chunked_blob(input, None).unwrap();
        writer.add_commit().unwrap();
        let bytes = writer.into_inner();
        let ReadGraph::Second(graph) =
            crate::v2::read(&bytes, crate::v2::ReadCapacity::default()).unwrap()
        else {
            panic!("expected a generation 2 recipe");
        };
        let graph = graph.require_complete_content().unwrap();
        assert_eq!(graph.blobs[0].bytes.as_ref(), input);
        let lengths = graph
            .frame_wire
            .iter()
            .filter(|frame| frame.frame_type == Some(FrameType::Chunk as u64))
            .map(|frame| Json::from(frame.decoded_length.unwrap()));
        return Json::object([("lengths", Json::array(lengths))]);
    }
    assert_eq!(entry, CHOICE);
    // These operations measure even the output below the compression threshold.
    let encoded = reference(input).unwrap();
    let compressed = use_compressed(&encoded, input);
    let stored = if compressed {
        encoded.as_slice()
    } else {
        input
    };
    let saving = i64::try_from(input.len()).unwrap() - i64::try_from(encoded.len()).unwrap() - 16;
    Json::object([
        ("decoded_length", Json::from(input.len() as u64)),
        ("decoded_sha256", Json::from(digest(input))),
        ("encoder_output_length", Json::from(encoded.len() as u64)),
        ("saving_with_stored_check", Json::from(saving)),
        (
            "storage",
            Json::from(if compressed { "compressed" } else { "plain" }),
        ),
        ("stored_length", Json::from(stored.len() as u64)),
        ("stored_sha256", Json::from(digest(stored))),
        (
            "encoder",
            Json::from("reference encoder of P7 4.4 (libzstd level 12, window_log 26)"),
        ),
    ])
}

fn projection(graph: &RdfGraph<'_>) -> Json {
    let entries = graph.blob_set.iter().map(|blob| {
        Json::array([
            Json::from(if blob.present { 1_u64 } else { 2 }),
            Json::array([
                Json::from(1_u64),
                Json::from(hex::encode(&blob.name.digest)),
            ]),
            Json::from(blob.name.length),
            Json::array(
                blob.media_types
                    .iter()
                    .map(|label| Json::from(label.as_ref())),
            ),
        ])
    });
    Json::object([
        ("blob_set", Json::array(entries)),
        ("blob_declaration_lines", blob_declaration_lines(graph)),
    ])
}

pub(super) fn blob_declaration_lines(graph: &RdfGraph<'_>) -> Json {
    let file = graph
        .read_labelling()
        .unwrap()
        .file
        .as_ref()
        .unwrap()
        .as_ref()
        .unwrap();
    // P4 projects the CBOR payload inside each canonical record line.
    let lines = file.canonical_lines().iter().filter_map(|line| {
        let record = line.strip_prefix(&[Kind::Record as u8])?;
        let (length, body) = record.split_first_chunk().unwrap();
        let (payload, terms) = body.split_at(usize::try_from(u64::from_be_bytes(*length)).unwrap());
        if !payload.starts_with(&[0x82, 3]) {
            return None;
        }
        assert_eq!(terms, 0_u64.to_be_bytes());
        Some(Json::from(hex::encode(payload)))
    });
    Json::array(lines)
}

pub(super) fn reference_bytes(bytes: &[u8], limits: ReadLimits) -> Vec<u8> {
    let keys = SignatureInputs::default();
    let WholeFileRead::Opened(file) =
        read_core_with_file_outcome(bytes, limits, &keys, None).unwrap()
    else {
        panic!("canonical file did not open");
    };
    let ReadGraph::Second(graph) = file.graph else {
        panic!("canonical file generation");
    };
    graph.require_current_registry().unwrap();
    assert_eq!(graph.segment_extents().count(), 1);
    let mut result = Vec::new();
    assert!(reconstruct((0, bytes), &graph.frame_wire, &mut reference, &mut result).unwrap());
    result
}

fn conversion(source: &[u8], bytes: &[u8], limits: ReadLimits, converter_holds: bool) -> Json {
    let labels = limits.labelling.unwrap();
    let capacity = ConversionCapacity {
        read: limits.second_generation,
        labelled_lines: labels.lines_per_fold,
        labelled_bytes_per_read: labels.bytes_per_read,
        labelling_units: Some(limits.work.labelling_units),
    };
    let converted = convert(source, capacity).unwrap();
    let proof = converted.proof;
    if converter_holds {
        assert_eq!(reference_bytes(&converted.result, limits), bytes);
    }
    assert!(
        verify_conversion_proof(source, bytes, proof, capacity)
            .unwrap()
            .holds()
    );
    proof_record(proof)
}

fn proof_record(proof: ConversionProof) -> Json {
    let mut record = vec![0x84];
    head::write_bytes(&mut record, &proof.source_bytes).unwrap();
    head::write_bytes(&mut record, &proof.content).unwrap();
    head::write_head(&mut record, head::UNSIGNED, proof.source_segments).unwrap();
    head::write_head(&mut record, head::UNSIGNED, proof.source_signatures).unwrap();
    Json::from(hex::encode(&record))
}

pub(super) fn observe(
    frozen: &Frozen,
    job: &Json,
    case: &Json,
    file: &mut WholeFileRead<'_, '_>,
    bytes: &[u8],
    limits: ReadLimits,
    holder: bool,
) -> Vec<(&'static str, Json)> {
    if text(&job["id"]).starts_with("P7/read__not-this-format.json#") {
        assert!(holder);
        let WholeFileRead::Unopened(input) = file else {
            panic!("foreign input opened as a segment")
        };
        assert!(matches!(
            input.finding(),
            crate::v2::FileFinding::NotThisFormat { .. }
        ));
        return Vec::new();
    }
    let WholeFileRead::Opened(opened) = file else {
        panic!("storage input did not open");
    };
    let ReadGraph::Second(graph) = &mut opened.graph else {
        panic!("storage input generation");
    };
    graph.require_current_registry().unwrap();
    if holder {
        graph.check_reference_storage(reference).unwrap();
    }
    let [_, companion] = array(&job["fields"]) else {
        return Vec::new();
    };
    vec![match text(companion) {
        "proof" => {
            let source = frozen.bytes(text(&job["references"]["source_file"]));
            let grant = case["converter"]["holds_reference_encoder"]
                .as_bool()
                .unwrap();
            ("proof", conversion(&source, bytes, limits, grant))
        }
        "projection" => ("projection", projection(graph)),
        "result" => {
            let labels = limits.labelling.unwrap();
            let mut capacity = LabellingCapacity::new(labels.lines_per_fold, labels.bytes_per_read);
            let output =
                compact(graph, None, Limit::new(u64::MAX), &mut capacity, Vec::new()).unwrap();
            let CompactionOutcome::Written(native) = output.outcome else {
                panic!("P7 construction refused");
            };
            let result = reference_bytes(&native, limits);
            assert_eq!(result, bytes);
            (
                "result",
                Json::object([("bytes", Json::from(result.len() as u64))]),
            )
        }
        other => panic!("unknown storage companion {other}"),
    }]
}
