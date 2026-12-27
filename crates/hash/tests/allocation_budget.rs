// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Hashing owns bounded state and must never allocate for any message size.

use purrdf_hash::{
    Digest, blake3,
    sha3::{Sha3_256, Shake256},
};
use std::hint::black_box;
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// Invalid hex must not reserve a decoded buffer, even for a late error.
#[test]
fn hex_allocates_only_the_successful_owned_result() {
    use purrdf_hash::hex;

    for length in [32, 1 << 20] {
        let mut digits = "ab".repeat(length);
        let window = CurrentThreadWindow::open();
        let decoded = black_box(hex::decode(black_box(&digits))).unwrap();
        let valid = window.close();
        assert_eq!(decoded.len(), length);
        assert_eq!(valid.allocations, 1, "{valid:?}");
        assert_eq!(valid.requested_bytes, length as u64);
        assert_eq!(valid.retained_bytes, length as i64);

        digits.replace_range(digits.len() - 1.., "G");
        for read in [hex::decode, hex::decode_canonical] {
            let window = CurrentThreadWindow::open();
            let error = black_box(read(black_box(&digits))).unwrap_err();
            let invalid = window.close();
            assert_eq!(
                error,
                hex::HexError::InvalidDigit {
                    offset: digits.len() - 1,
                    byte: b'G',
                }
            );
            assert_eq!(invalid, thin_rust_alloc_probe::Measurement::default());
        }
    }
}

#[test]
fn word_id_buffers_allocate_nothing_and_owned_output_allocates_once() {
    use purrdf_hash::{
        hex::Digest32,
        word_id::{self, Reference},
    };
    let reference = Reference::Full(Digest32::new([0x5a; 32]));
    let mut buffer = [0; word_id::MAX_ENCODED_LEN];
    let window = CurrentThreadWindow::open();
    let len = reference.encode(&mut buffer).unwrap();
    black_box(word_id::decode(&buffer[..len])).unwrap();
    let mut digest = [0; 32];
    word_id::decode_full(&buffer[..len], &mut digest).unwrap();
    black_box(reference.encoded_len());
    let measured = window.close();
    assert_eq!(measured.allocations, 0, "{measured:?}");
    let window = CurrentThreadWindow::open();
    let owned = reference.to_text().unwrap();
    let measured = window.close();
    assert_eq!(measured.allocations, 1, "{measured:?}");
    assert_eq!(owned.as_bytes(), &buffer[..len]);
}

#[test]
fn creation_streaming_finalization_and_reset_allocate_nothing() {
    let bytes = vec![0x5a; 1024 * 1024 + 1];
    for length in [0, 1, 64, 1024, 16384, bytes.len()] {
        let input = black_box(&bytes[..length]);
        let window = CurrentThreadWindow::open();
        black_box(blake3::hash(input));
        black_box(Sha3_256::digest(input));
        let mut bulk = blake3::Hasher::new();
        let mut record = blake3::RecordHasher::new();
        let mut sha3 = Sha3_256::new();
        let mut shake = Shake256::new();
        for part in input.chunks(65) {
            bulk.update(part);
            record.update(part);
            sha3.update(part);
            shake.update(part);
        }
        let mut reader = shake.finalize();
        let mut output = [0; 512];
        reader.squeeze(&mut output[..3]);
        reader.squeeze(&mut output[3..]);
        black_box(output);
        drop(reader);
        black_box(bulk.finalize());
        black_box(record.finalize());
        black_box(sha3.clone().finalize());
        bulk.reset();
        record.reset();
        sha3.reset();
        black_box((bulk, record, sha3));
        let measured = window.close();
        assert_eq!(measured.allocations, 0, "length={length}: {measured:?}");
        assert_eq!(measured.requested_bytes, 0, "length={length}: {measured:?}");
        assert_eq!(measured.retained_bytes, 0, "length={length}: {measured:?}");
    }
}
