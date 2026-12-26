// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Inspection of a base16 refusal reports its original fields without allocating.

use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};
use thin_rust_error::{ErrorValue, ErrorVisitor, StructuredError};

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[derive(Debug, Default)]
struct Capture<'error> {
    code: &'static str,
    fields: [Option<(Option<&'static str>, ErrorValue<'error>)>; 16],
    count: usize,
    lists: [Option<(Option<&'static str>, usize)>; 4],
    list_count: usize,
    list_ends: usize,
    records: [Option<(Option<&'static str>, &'static str)>; 4],
    record_count: usize,
}

impl<'error> ErrorVisitor<'error> for Capture<'error> {
    fn variant(&mut self, code: &'static str) {
        self.code = code;
    }

    fn value(&mut self, name: Option<&'static str>, value: ErrorValue<'error>) {
        self.fields[self.count] = Some((name, value));
        self.count += 1;
    }

    fn begin_list(&mut self, name: Option<&'static str>, length: usize) {
        self.lists[self.list_count] = Some((name, length));
        self.list_count += 1;
    }

    fn end_list(&mut self) {
        self.list_ends += 1;
    }

    fn begin_record(&mut self, name: Option<&'static str>, code: &'static str) {
        self.records[self.record_count] = Some((name, code));
        self.record_count += 1;
    }

    fn end_record(&mut self) {
        self.records[self.record_count] = Some((None, "record-end"));
        self.record_count += 1;
    }
}

#[test]
fn native_hex_failures_expose_original_fields_without_allocating() {
    let errors = [
        purrdf_hash::hex::decode("x").unwrap_err(),
        purrdf_hash::hex::decode("g0").unwrap_err(),
        purrdf_hash::hex::encode_to_slice(&[1], &mut [0; 1]).unwrap_err(),
    ];
    let mut captures: [Capture<'_>; 3] = core::array::from_fn(|_| Capture::default());
    let window = CurrentThreadWindow::open();
    for (error, capture) in errors.iter().zip(&mut captures) {
        error.visit(capture);
    }
    let measured = window.close();
    assert_eq!(measured.allocations, 0);
    assert_eq!(captures[0].code, "hex-odd-length");
    assert!(matches!(
        captures[0].fields[0],
        Some((Some("len"), ErrorValue::ByteCount(1)))
    ));
    assert_eq!(captures[1].code, "hex-invalid-digit");
    assert!(matches!(
        captures[1].fields[0],
        Some((Some("offset"), ErrorValue::ByteCount(0)))
    ));
    assert!(matches!(
        captures[1].fields[1],
        Some((Some("byte"), ErrorValue::Unsigned(103)))
    ));
    assert_eq!(captures[2].code, "hex-output-too-short");
    assert!(matches!(
        captures[2].fields[0],
        Some((Some("needed"), ErrorValue::ByteCount(2)))
    ));
    assert!(matches!(
        captures[2].fields[1],
        Some((Some("available"), ErrorValue::ByteCount(1)))
    ));
}
