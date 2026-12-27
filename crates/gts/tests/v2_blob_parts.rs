// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A blob written from parts is never gathered into one contiguous buffer
//! when frame compression is off, and a failing sink stops further appends.

use std::io::{self, Write};

use purrdf_gts::v2::SegmentWriter;
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

const PART_BYTES: usize = 512 * 1024;
const PARTS: usize = 8;

/// Counts the bytes it is given and keeps none of them.
#[derive(Default)]
struct Discard {
    written: u64,
}

impl Write for Discard {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.written += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A sink that refuses every write after the first `budget` bytes.
struct Failing {
    budget: usize,
}

impl Write for Failing {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.budget {
            return Err(io::Error::other("sink full"));
        }
        self.budget -= bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Without compression the blob's bytes pass from the caller's parts to the
/// sink: the allocator sees far less traffic than one part, let alone the
/// concatenation a gathering writer would build.
#[test]
fn uncompressed_parts_are_not_gathered_into_one_buffer() {
    let parts: Vec<Vec<u8>> = (0..PARTS)
        .map(|index| vec![index as u8; PART_BYTES])
        .collect();
    let mut writer = SegmentWriter::new(Discard::default()).expect("a segment opens");
    let window = CurrentThreadWindow::open();
    writer
        .add_blob_parts(
            parts.iter().map(Vec::as_slice),
            Some("application/octet-stream"),
        )
        .expect("the parts append");
    let measured = window.close();
    assert!(
        measured.requested_bytes < PART_BYTES as u64,
        "{} bytes requested while writing {} bytes of parts",
        measured.requested_bytes,
        PARTS * PART_BYTES
    );
}

/// A sink error surfaces from `add_blob_parts` as the typed write error.
#[test]
fn a_failing_sink_refuses_the_parts() {
    let parts = [vec![7_u8; 4096], vec![9_u8; 4096]];
    let mut writer = SegmentWriter::new(Failing { budget: 1 << 20 }).expect("a segment opens");
    writer
        .add_blob_parts(parts.iter().map(Vec::as_slice), None)
        .expect("a sink with room accepts the blob");
    let mut small = SegmentWriter::new(Failing { budget: 1 << 20 }).expect("a segment opens");
    let big = vec![1_u8; 2 << 20];
    assert!(
        small.add_blob_parts([big.as_slice()], None).is_err(),
        "a sink that runs out of room reports the failure"
    );
}
