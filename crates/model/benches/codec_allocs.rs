// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Fixed-work windows for fresh output buffers and borrowed record decoding.
#![allow(missing_docs)]

use purrdf_model::{Codec, InputLimits, Model, cbor::Cbor, decode, encode, json::Json};
use purrdf_testkit::bench::counter::{CountRows, CountWindow, run_prepared_count_rows};
use thin_rust_alloc_probe::CountingAllocator;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[derive(Model, Debug, PartialEq)]
struct Row<'a> {
    label: &'a str,
    index: u64,
    active: bool,
}

fn measure(
    codec: &impl Codec,
    operation: &str,
    size: usize,
    window: &CountWindow<'_>,
) -> (u64, String) {
    let rows: Vec<_> = (0..size as u64)
        .map(|index| Row {
            label: "borrowed field",
            index,
            active: index % 2 == 0,
        })
        .collect();
    let mut buffer = Vec::new();
    let encode_row = |output: &mut Vec<u8>| encode(codec, &rows, output).unwrap();
    let mut result: Vec<Row<'_>> = Vec::new();
    let measured = match operation {
        "encode" => window(Box::new(|| {
            encode_row(&mut buffer);
            buffer.len() as u64
        })),
        "decode" => {
            encode_row(&mut buffer);
            window(Box::new(|| {
                result = decode(
                    codec,
                    &buffer,
                    InputLimits {
                        max_bytes: buffer.len(),
                    },
                )
                .unwrap();
                result.len() as u64
            }))
        }
        _ => unreachable!("registered operation"),
    };
    if operation == "encode" {
        result = decode(
            codec,
            &buffer,
            InputLimits {
                max_bytes: buffer.len(),
            },
        )
        .unwrap();
    }
    assert_eq!(result, rows);
    measured
}

purrdf_lex::json_record!(impl ToJson for Row<'_> {
    "label" => label, "index" => index, "active" => active,
});

#[derive(Debug, PartialEq)]
struct Receipt {
    label: String,
    index: u64,
    active: bool,
}

purrdf_model::json_record!(impl FromJson for Receipt as "receipt" {
    "label" => label: required, "index" => index: required, "active" => active: required,
});

fn read_receipts(operation: &str, size: usize, window: &CountWindow<'_>) -> (u64, String) {
    use purrdf_lex::json::record::{FromJson, Record, ToJson, items_with};
    let rows: Vec<_> = (0..size as u64)
        .map(|index| Row {
            label: "borrowed field",
            index,
            active: index % 2 == 0,
        })
        .collect();
    let value = rows.to_json();
    let mut result = Vec::new();
    let measured = window(Box::new(|| {
        result = match operation {
            "dynamic" => items_with(&value, |value| {
                let mut fields = Record::new(value, "receipt")?;
                let receipt = Receipt {
                    label: fields.required("label")?,
                    index: fields.required("index")?,
                    active: fields.required("active")?,
                };
                fields.deny_unknown()?;
                Ok::<_, purrdf_lex::json::record::DecodeError>(receipt)
            })
            .unwrap(),
            "indexed" => Vec::<Receipt>::from_json(&value).unwrap(),
            _ => unreachable!("registered operation"),
        };
        result.len() as u64
    }));
    assert_eq!(result.len(), rows.len());
    for (read, row) in result.iter().zip(rows) {
        assert_eq!(
            (read.label.as_str(), read.index, read.active),
            (row.label, row.index, row.active)
        );
    }
    measured
}

fn record(operation: &str, size: usize, window: &CountWindow<'_>) -> (u64, String) {
    let rows: Vec<_> = (0..size as u64)
        .map(|index| Row {
            label: "borrowed field",
            index,
            active: index % 2 == 0,
        })
        .collect();
    let mut buffer = Vec::new();
    let measured = window(Box::new(|| {
        buffer = match operation {
            "tree" => purrdf_lex::json::record::to_vec(&rows),
            "direct" => purrdf_model::json::record_string(&rows)
                .unwrap()
                .into_bytes(),
            _ => unreachable!("registered operation"),
        };
        buffer.len() as u64
    }));
    assert_eq!(buffer, purrdf_lex::json::record::to_vec(&rows));
    measured
}

fn main() {
    let spec = CountRows {
        bench: "model_codecs",
        rows: &[
            "json_encode",
            "json_decode",
            "cbor_encode",
            "cbor_decode",
            "record_tree",
            "record_direct",
            "receipt_dynamic",
            "receipt_indexed",
        ],
        size: ("PURRDF_MODEL_ROWS", 256),
        samples: "PURRDF_MODEL_SAMPLES",
    };
    run_prepared_count_rows(
        &spec,
        &|row, size, window| {
            let (format, operation) = row.split_once('_').unwrap();
            match format {
                "receipt" => read_receipts(operation, size, window),
                "record" => record(operation, size, window),
                "json" => measure(&Json::default(), operation, size, window),
                "cbor" => measure(&Cbor::default(), operation, size, window),
                _ => unreachable!("registered codec"),
            }
        },
        &|work| thin_rust_alloc_probe::whole_process_report(work),
    );
}
