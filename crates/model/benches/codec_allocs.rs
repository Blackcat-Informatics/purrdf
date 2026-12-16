// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Fixed-work windows for fresh output buffers and borrowed record decoding.
#![allow(missing_docs)]

use purrdf_alloc_probe::CountingAllocator;
use purrdf_model::{Codec, InputLimits, Model, cbor::Cbor, decode, encode, json::Json};
use purrdf_testkit::bench::counter::{CountRows, CountWindow, run_prepared_count_rows};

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

fn main() {
    let spec = CountRows {
        bench: "model_codecs",
        rows: &["json_encode", "json_decode", "cbor_encode", "cbor_decode"],
        size: ("PURRDF_MODEL_ROWS", 256),
        samples: "PURRDF_MODEL_SAMPLES",
    };
    run_prepared_count_rows(
        &spec,
        &|row, size, window| {
            let (format, operation) = row.split_once('_').unwrap();
            match format {
                "json" => measure(&Json::default(), operation, size, window),
                "cbor" => measure(&Cbor::default(), operation, size, window),
                _ => unreachable!("registered codec"),
            }
        },
        &|work| purrdf_alloc_probe::whole_process_report(work),
    );
}
