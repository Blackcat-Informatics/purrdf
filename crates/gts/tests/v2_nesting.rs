// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The nesting bound of a registry three reader: the frozen wire and payload
//! vectors, read whole, answer byte for byte as frozen.

use purrdf_gts::v2::forward::{PointChange, ResultCursor, Stream, Tail};
use purrdf_gts::v2::{
    Item, ReadCapacity, ReadLimits, ReadWork, SignatureInputs, read_second_only_with_file_outcome,
};

const WIRE: &str = include_str!("fixtures/v2/P1/nesting-wire.json");
const PAYLOAD: &str = include_str!("fixtures/v2/P1/nesting-payload.json");

fn input(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/fixtures/v2/P1/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn frozen_limits() -> ReadLimits {
    let mut limits = ReadLimits::default();
    limits.work = ReadWork {
        labelling_units: u64::MAX,
        cryptographic_units: u64::MAX,
    };
    limits
}

fn item_at(record: &[u8], at: usize) -> &[u8] {
    Item::first(&record[at..]).unwrap().unwrap().bytes()
}

/// The record after its reader claim, registry version and profile
/// capability list. The frozen capability list is empty, while this reader
/// lists the profiles whose checks it performs; every other byte is equal.
fn after_header<'a>(record: &'a [u8], label: &str) -> &'a [u8] {
    assert_eq!(&record[..3], &[0x87, 1, 3], "{label}: header");
    &record[3 + item_at(record, 3).len()..]
}

/// Read each case of a vector file whole and compare it with its frozen
/// record. A reader that declares an older registry has no bound and is not
/// this reader's case.
fn compare(vectors: &str, expected: usize) {
    let vectors = purrdf_lex::json::read(vectors).unwrap();
    let mut compared = 0;
    for case in vectors["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        if case["read"]["registry_version"].as_u64() != Some(3) {
            continue;
        }
        let frozen = purrdf_hash::hex::decode(case["read_result"].as_str().unwrap()).unwrap();
        let bytes = input(case["input_file"].as_str().unwrap());
        let mut record = Vec::new();
        read_second_only_with_file_outcome(
            &bytes,
            frozen_limits(),
            &SignatureInputs::default(),
            None,
        )
        .unwrap_or_else(|error| panic!("{label}: {error:?}"))
        .write_read_result(&mut record, |_| panic!("a generation two read"))
        .unwrap();
        assert_eq!(&frozen[..3], &[0x87, 1, 3], "{label}: frozen header");
        assert_eq!(
            after_header(&record, label),
            &frozen[3 + item_at(&frozen, 3).len()..],
            "{label}"
        );
        compared += 1;
    }
    assert_eq!(compared, expected);
}

/// An item is admitted at depth 1024 and the first item at depth 1025 is
/// refused at its first byte, whatever it is and whatever follows: arrays,
/// tags, maps, indefinite containers, a reserved byte and a scalar leaf.
#[test]
fn the_wire_nesting_bound_reads_as_frozen() {
    compare(WIRE, 21);
}

/// A decoded payload is measured after decompression: a frame whose payload
/// holds an item at depth 1025 is opaque and unchecked, the read continues,
/// and a blob's bytes are not walked.
#[test]
fn the_payload_nesting_bound_reads_as_frozen() {
    compare(PAYLOAD, 6);
}

/// The start of the depth finding of the wire: kind 20, reason 100 and the
/// file as its place.
const NESTING_FINDING: [u8; 10] = [0x87, 0x14, 0x82, 0x02, 0x18, 0x64, 0x81, 0x01, 0x81, 0x01];

fn contains(record: &[u8], needle: &[u8]) -> bool {
    record.windows(needle.len()).any(|window| window == needle)
}

/// The forward stream ends the read at the first item at depth 1025 exactly
/// where the whole read does, and reads every input the whole read accepts
/// to its end.
#[test]
fn the_forward_nesting_bound_refuses_where_the_whole_read_refuses() {
    let vectors = purrdf_lex::json::read(WIRE).unwrap();
    let (mut refused, mut accepted) = (0, 0);
    for case in vectors["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        if case["read"]["registry_version"].as_u64() != Some(3) {
            continue;
        }
        let frozen = purrdf_hash::hex::decode(case["read_result"].as_str().unwrap()).unwrap();
        let bytes = input(case["input_file"].as_str().unwrap());
        let mut stream = Stream::with_work(
            ReadCapacity::default(),
            frozen_limits().work,
            SignatureInputs::default(),
            None,
        );
        stream.feed(&bytes, |_| {}).unwrap();
        let mut cursor = ResultCursor::default();
        let changes = stream.result_delta(true, &mut cursor, |_| {}).unwrap();
        let mut tail = None;
        for change in changes.iter() {
            if let PointChange::Tail(value) = change {
                tail = value;
            }
        }
        if contains(&frozen, &NESTING_FINDING) {
            let Some(Tail::NestingDepth { count, .. }) = tail else {
                panic!("{label}: the forward read stops at depth 1025: {tail:?}");
            };
            assert_eq!(count, 1025, "{label}");
            refused += 1;
        } else {
            assert!(
                !matches!(tail, Some(Tail::NestingDepth { .. })),
                "{label}: {tail:?}"
            );
            accepted += 1;
        }
    }
    assert_eq!((refused, accepted), (12, 9));
}
