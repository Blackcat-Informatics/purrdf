// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Standalone positions, hash inputs and chunk boundaries. No file opener is implied.

use super::{Json, cbor, hex};
use crate::v2::signature::{COMPOSITE, signature_message};
use crate::v2::{MalformedReason, WireError, fields::Fields, payload, rdf, writer};
use purrdf_hash::blake3;

pub(super) fn observe(entry: &str, bytes: &[u8]) -> Json {
    let name = entry.strip_suffix(".json").unwrap();
    if let Some(position) = name.strip_prefix("P1/ser-") {
        let outcome = match decode(position, bytes) {
            Ok(value) => Json::object([("ok", value)]),
            Err(error) => Json::object([("malformed", Json::from(error.reason.code()))]),
        };
        return Json::object([("position_result", outcome)]);
    }
    if let Some(context) = name.strip_prefix("P1/hctx-") {
        return hash_context(context, bytes);
    }
    match name {
        "P4/chunker-end" => Json::object([
            ("16384", lengths(&bytes[..16_384])),
            ("16385", lengths(bytes)),
        ]),
        "P4/chunker-table" => table(bytes),
        "P4/unit-digest" => {
            let inputs = [b"abc".as_slice(), &[], bytes];
            Json::object([
                (
                    "unit",
                    Json::array(inputs.map(|input| encoded(&rdf::unit_digest(input)))),
                ),
                (
                    "payload",
                    Json::array(inputs.map(|input| encoded(&payload::payload_digest(input)))),
                ),
            ])
        }
        cut if cut.starts_with("P4/chunker-cut-") => Json::object([("lengths", lengths(bytes))]),
        "P5/parity-span-full" => {
            assert_eq!(bytes, []);
            parity_sizes()
        }
        "P6/composite-message-representative" => Json::object([
            ("message", encoded(bytes)),
            (
                "m_prime",
                encoded(&crate::cose::composite::representative(bytes)),
            ),
        ]),
        "P6/subject-composite" => {
            let (ids, tail) = bytes.as_chunks::<32>();
            let [key, header, frame] = ids else {
                panic!("three digest fields")
            };
            assert_eq!(tail, []);
            let (subject, message) = signature_subject(key, header, frame);
            Json::object([
                ("subject", encoded(&subject)),
                ("message", encoded(&message)),
                ("K", encoded(key)),
                ("H0", encoded(header)),
                ("F", encoded(frame)),
            ])
        }
        _ => panic!("unknown primitive {entry}"),
    }
}

// P1 section 1. A position selects its own field grammar before reading any
// bytes. A length example contains five byte strings, five texts and five lists.
fn decode(position: &str, bytes: &[u8]) -> Result<Json, WireError> {
    let mut fields = Fields::new(bytes);
    let mut values = Vec::new();
    match position {
        "uint-heads" | "int-heads" => {
            for _ in 0..fields.array()? {
                values.push(if position == "int-heads" {
                    Json::from(fields.int()?)
                } else {
                    Json::from(fields.uint()?)
                });
            }
        }
        "length-heads" => {
            fields.record(15)?;
            for _ in 0..5 {
                values.push(Json::from(fields.bytes()?.len()));
            }
            for _ in 0..5 {
                values.push(Json::from(fields.text()?.len()));
            }
            for _ in 0..5 {
                let length = fields.array()?;
                values.push(Json::from(length));
                for _ in 0..length {
                    fields.closed_value()?;
                }
            }
        }
        "digest-short" | "digest-long" => {
            fields.fixed_bytes::<32>()?;
        }
        "enum-zero" => {
            fields.positive(MalformedReason::UnregisteredValue)?;
        }
        "record-short" | "record-long" => fields.record(3)?,
        "negative-in-uint" => {
            fields.uint()?;
        }
        option if option.starts_with("option-") => {
            fields.option(Fields::uint)?;
        }
        _ => fields.closed_value()?,
    }
    fields.finish()?;
    Ok(Json::array(values))
}

fn encoded(data: &[u8]) -> Json {
    Json::from(hex::encode(data))
}

// P1 section 4.1 lists the context labels in code order. Each spelling
// uses spaces between the words in a label.
const CONTEXTS: [&str; 15] = [
    "header",
    "frame",
    "payload",
    "stored",
    "unit",
    "range_leaf",
    "range_node",
    "range_root",
    "shard",
    "parity_table",
    "signature_subject",
    "key_id",
    "gear_table",
    "source_bytes",
    "nested_term",
];

fn hash_context(label: &str, bytes: &[u8]) -> Json {
    let spelling = |name: &str| format!("gts2 {}", name.replace('_', " "));
    let output = |name| encoded(&blake3::derive_key(&spelling(name), bytes));
    match label {
        "distinct" => Json::object([(
            "outputs",
            Json::object(CONTEXTS.map(|name| (name, output(name)))),
        )]),
        "empty-message" => {
            assert_eq!(bytes, []);
            let mut extended = [0; 64];
            blake3::derive_key_xof(&spelling("gear_table"), bytes, &mut extended);
            Json::object([("output", encoded(&extended))])
        }
        name => {
            assert!(CONTEXTS.contains(&name));
            Json::object([
                ("context", Json::from(name)),
                ("spelling", Json::from(spelling(name))),
                ("message", encoded(bytes)),
                ("output", output(name)),
            ])
        }
    }
}

pub(super) fn paired(bytes: &[u8]) -> Json {
    Json::object([
        ("one_byte", lengths(bytes)),
        ("two_byte", lengths_by(bytes, writer::paired_cut)),
    ])
}

fn lengths(input: &[u8]) -> Json {
    lengths_by(input, writer::cut)
}

fn lengths_by(mut input: &[u8], cut: fn(&[u8]) -> usize) -> Json {
    let mut chunks = Vec::new();
    while !input.is_empty() {
        let length = cut(input);
        assert!(length > 0);
        chunks.push(Json::from(length));
        input = &input[length..];
    }
    Json::array(chunks)
}

// P5 section 6.5. Measure a queued full span and a short closing
// span in a single recording, without constructing a file.
fn parity_sizes() -> Json {
    use crate::v2::parity::{Recorder, SPAN_BYTES};
    let mut recorder = Recorder::new_closing().unwrap();
    recorder.record(&vec![0; SPAN_BYTES + 65_536]).unwrap();
    let short = recorder.finish_closing().unwrap().unwrap();
    let mut queued = recorder.drain();
    let full = queued.next().unwrap();
    assert!(queued.next().is_none());
    assert_eq!(full.end, short.first);
    Json::object([
        ("full", Json::from(full.payload.len())),
        ("short", Json::from(short.payload.len())),
    ])
}

fn table(bytes: &[u8]) -> Json {
    let words = writer::gear_table();
    let observed: Vec<_> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
    assert_eq!(observed, bytes);
    Json::object([
        ("G0", Json::from(words[0])),
        ("G1", Json::from(words[1])),
        ("G255", Json::from(words[255])),
        (
            "unit_digest_of_table",
            encoded(&rdf::unit_digest(&observed)),
        ),
        ("table", encoded(&observed)),
    ])
}

pub(super) fn signature_subject(
    key: &[u8; 32],
    header: &[u8; 32],
    frame: &[u8; 32],
) -> (Vec<u8>, [u8; 32]) {
    let subject = cbor::encode(&cbor::Value::Array(vec![
        cbor::Value::from(COMPOSITE),
        cbor::Value::Bytes(key.to_vec()),
        cbor::Value::Bytes(header.to_vec()),
        cbor::Value::Bytes(frame.to_vec()),
    ]));
    let message = signature_message(COMPOSITE, key, header, frame);
    assert_eq!(
        message,
        blake3::derive_key("gts2 signature subject", &subject)
    );
    (subject, message)
}
