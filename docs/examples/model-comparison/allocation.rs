// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Allocation comparison over the same inputs, with no timing claims.

use std::hint::black_box;

use purrdf_model::json::Json;
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

mod fixture;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn measure<T>(rows: usize, bytes: usize, label: &str, operation: impl FnOnce() -> T) {
    let window = CurrentThreadWindow::open();
    let retained = operation();
    let result = window.close();
    black_box(retained);
    println!(
        "{rows}\t{bytes}\t{label}\t{}\t{}\t{}\t{}",
        result.allocations,
        result.requested_bytes,
        result.retained_bytes,
        result.peak_working_bytes,
    );
}

fn main() {
    let json = Json::default();
    println!(
        "rows\tjson_bytes\toperation\tallocations\trequested_bytes\tretained_bytes\tpeak_working_bytes"
    );
    for rows in fixture::SIZES {
        let input = fixture::document(rows);
        let bytes = input.as_bytes();
        let (derived, manual) = fixture::verify(bytes, rows, &json);
        let size = bytes.len();
        measure(rows, size, "decode_derived", || {
            fixture::decode_derived(bytes, &json)
        });
        measure(rows, size, "decode_manual", || {
            fixture::decode_manual(bytes, &json)
        });
        measure(rows, size, "decode_serde", || fixture::decode_serde(bytes));
        measure(rows, size, "encode_derived", || {
            fixture::encode_model(&json, &derived)
        });
        measure(rows, size, "encode_manual", || {
            fixture::encode_model(&json, &manual)
        });
        measure(rows, size, "encode_serde", || {
            fixture::encode_serde(&derived)
        });
    }
}
