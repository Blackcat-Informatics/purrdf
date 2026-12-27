// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Qualify a committed blob round trip with bounded heap and file-backed storage.

use std::fs::OpenOptions;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::num::NonZeroUsize;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::forward::{BlobArchiveError, Event, Stream, read_committed_blob};
use purrdf_gts::v2::{
    CompactionOutcome, FrameType, PayloadCapacity, ReadCapacity, ReadGraph, SegmentWriter,
    StoredState, ValueName, compact, read,
};
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

use purrdf_gts::v2 as fixture_v2;
#[path = "support/registry.rs"]
mod registry;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

const UNIT_BYTES: usize = 256 * 1024;
const HEAP_LIMIT: i64 = 16 * 1024 * 1024;

fn byte(position: u64) -> u8 {
    position as u8 ^ (position >> 16) as u8 ^ (position >> 24) as u8
}

struct Generated {
    length: u64,
    position: u64,
}

impl Read for Generated {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        assert!(output.len() <= UNIT_BYTES);
        let count = (self.length - self.position).min(output.len() as u64) as usize;
        for (index, value) in output[..count].iter_mut().enumerate() {
            *value = byte(self.position + index as u64);
        }
        self.position += count as u64;
        Ok(count)
    }
}

#[derive(Default)]
struct Checked {
    position: u64,
    flushed: bool,
}

impl Seek for Checked {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(io::ErrorKind::FileTooLarge, "host quota"))
    }
}

impl Read for Checked {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        panic!("the initial seek must fail")
    }
}

impl Write for Checked {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        assert!(bytes.len() <= UNIT_BYTES);
        for (index, &value) in bytes.iter().enumerate() {
            let position = self.position + index as u64;
            assert_eq!(value, byte(position), "byte {position}");
        }
        self.position += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushed = true;
        Ok(())
    }
}

#[test]
fn oversized_committed_blob_round_trip_has_bounded_heap() {
    let temp = purrdf_testkit::temp_dir!("gts-v2-stream-").unwrap();
    let file = |name| {
        OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(temp.path().join(name))
            .unwrap()
    };
    let mut archive = file("archive.gts");
    let mut spool = file("units");
    let length = 128 * 1024 * 1024 + 1;
    let max_units = NonZeroUsize::new(8193).unwrap();
    let capacity = ReadCapacity {
        items: 8196,
        payload: PayloadCapacity {
            stored_bytes_per_frame: 512 * 1024,
            decoded_bytes_per_frame: 512 * 1024,
            decoded_bytes_per_read: 256 * 1024 * 1024,
        },
        formed_bytes: 0,
        ..ReadCapacity::default()
    };

    let measuring = CurrentThreadWindow::open();
    let mut writer = SegmentWriter::new(&mut archive).unwrap();
    let name = writer
        .add_chunked_blob_from_reader(
            Generated {
                length,
                position: 0,
            },
            length,
            max_units,
            None,
        )
        .unwrap();
    writer.add_commit().unwrap();
    let _ = writer.into_inner();
    let writer_peak = measuring.close().peak_working_bytes;
    assert_eq!(name.length, length);

    archive.rewind().unwrap();
    let mut scratch = vec![0; UNIT_BYTES];
    let mut output = Checked::default();
    let measuring = CurrentThreadWindow::open();
    let verified = read_committed_blob(
        &mut archive,
        &mut spool,
        &mut output,
        name,
        capacity,
        max_units,
        &mut scratch,
    )
    .unwrap();
    let reader_peak = measuring.close().peak_working_bytes + UNIT_BYTES as i64;
    assert_eq!(verified, name);
    assert_eq!(output.position, length);
    assert!(output.flushed);
    assert!(
        writer_peak < HEAP_LIMIT && reader_peak < HEAP_LIMIT,
        "peak heap bytes: writer {writer_peak}, reader {reader_peak}"
    );
    eprintln!("peak heap bytes: writer {writer_peak}, reader {reader_peak}");

    archive.seek(SeekFrom::End(-2)).unwrap();
    let mut last = [0; 2];
    archive.read_exact(&mut last).unwrap();
    assert_eq!(last[1], 0x80, "commit has an empty signatures array");
    archive.seek(SeekFrom::End(-2)).unwrap();
    archive.write_all(&[last[0] ^ 1]).unwrap();
    archive.rewind().unwrap();
    let mut corrupt_output = Checked::default();
    let refusal = read_committed_blob(
        &mut archive,
        &mut spool,
        &mut corrupt_output,
        name,
        capacity,
        max_units,
        &mut scratch,
    );
    assert!(
        matches!(
            refusal,
            Err(BlobArchiveError::Frame { .. } | BlobArchiveError::End(_))
        ),
        "{refusal:?}"
    );
    assert_eq!(corrupt_output.position, length);
    assert!(!corrupt_output.flushed);
}

#[test]
fn committed_blob_reader_checks_canonical_zstandard_storage() {
    let source = [0x73; 4096];
    let name = ValueName::of(&source);
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(&source, None).unwrap();
    writer.add_commit().unwrap();
    let plain = writer.into_inner();
    let capacity = ReadCapacity {
        rebuilt_bytes: 0,
        ..ReadCapacity::default()
    };
    let ReadGraph::Second(graph) = read(&plain, capacity).unwrap() else {
        panic!("expected a generation 2 graph");
    };
    let report = compact(
        &graph,
        None,
        Limit::new(0),
        &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        Vec::new(),
    )
    .unwrap();
    let CompactionOutcome::Written(compressed) = report.outcome else {
        panic!("expected a compressed canonical archive");
    };
    let mut checked_compressed_blob = false;
    let mut stream = Stream::new(capacity);
    stream
        .feed(&compressed, |event| {
            if let Event::Frame {
                frame_type: Some(code),
                stored: Some(StoredState::Matches),
                ..
            } = event
            {
                checked_compressed_blob |=
                    code == FrameType::Blob as u64 || code == FrameType::Pack as u64;
            }
        })
        .unwrap();
    assert!(checked_compressed_blob);

    let mut output = Vec::new();
    let verified = read_committed_blob(
        compressed.as_slice(),
        Cursor::new(Vec::new()),
        &mut output,
        name,
        capacity,
        NonZeroUsize::MIN,
        &mut [0; 4096],
    )
    .unwrap();
    assert_eq!(verified, name);
    assert_eq!(output, source);
    let refused = read_committed_blob(
        compressed.as_slice(),
        Checked::default(),
        io::sink(),
        name,
        capacity,
        NonZeroUsize::MIN,
        &mut [0; 4096],
    );
    assert!(matches!(refused, Err(BlobArchiveError::Spool(error))
        if error.kind() == io::ErrorKind::FileTooLarge && error.to_string() == "host quota"));

    let short = registry::linked_segment(include_bytes!("fixtures/v2/P1/zstd-output-short.bin"), 3);
    let error = read_committed_blob(
        short.as_slice(),
        Cursor::new(Vec::new()),
        io::sink(),
        name,
        capacity,
        NonZeroUsize::MIN,
        &mut [0],
    )
    .unwrap_err();
    assert!(matches!(error, BlobArchiveError::Stream(failure)
        if matches!(*failure, purrdf_gts::v2::ReadFailure::PayloadDamage(
            purrdf_gts::v2::PayloadDamage::DecodeFailed(_)))));

    // The closing parity follows the verified data and its commit. A
    // forbidden signature invalidates the archive even at that final boundary.
    fn parity_parts(input: &[u8]) -> (&[u8], &[u8]) {
        use purrdf_gts::v2::{FrameField, Item};
        let mut tail = input;
        loop {
            let item = Item::first(tail)
                .unwrap()
                .expect("fixture has a parity frame");
            tail = &tail[item.bytes().len()..];
            if let Some(frame) = item.frame().unwrap()
                && frame.field(FrameField::FrameType) == [FrameType::Parity as u8]
            {
                let signatures = frame.field(FrameField::Signatures);
                return (
                    &input[..input.len() - tail.len() - signatures.len()],
                    signatures,
                );
            }
        }
    }
    let (prefix, original) = parity_parts(&compressed);
    let (_, signed) = parity_parts(include_bytes!("fixtures/v2/P1/parity-signature.bin"));
    for (signatures, valid) in [(original, true), (signed, false)] {
        let archive = [prefix, signatures].concat();
        output.clear();
        let result = read_committed_blob(
            archive.as_slice(),
            Cursor::new(Vec::new()),
            &mut output,
            name,
            capacity,
            NonZeroUsize::MIN,
            &mut [0; 4096],
        );
        if valid {
            assert_eq!(result.unwrap(), name);
        } else {
            assert!(
                matches!(
                    result,
                    Err(BlobArchiveError::Parity {
                        finding: purrdf_gts::v2::ParityFindingKind::Damaged,
                        ..
                    })
                ),
                "{result:?}"
            );
        }
        assert_eq!(output, source);
    }

    output.clear();
    let unsupported =
        registry::future_segment(include_bytes!("fixtures/v2/P1/payload-unknown-codec.bin"));
    let refusal = read_committed_blob(
        unsupported.as_slice(),
        Cursor::new(Vec::new()),
        &mut output,
        name,
        capacity,
        NonZeroUsize::MIN,
        &mut [0; 4096],
    );
    assert!(
        matches!(
            refusal,
            Err(BlobArchiveError::Stream(ref error)) if matches!(**error, purrdf_gts::v2::ReadFailure::Registry(4))
        ),
        "{refusal:?}"
    );
    assert_eq!(output, [] as [u8; 0]);
}

#[test]
fn closing_hint_damage_prevents_final_blob_output() {
    use purrdf_gts::v2::{IndexStorageItem, IndexStorageProblem, MalformedReason};

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    let name = ValueName::of(&[0]);
    writer.add_blob(&[0], None).unwrap();
    writer.add_commit().unwrap();
    let plain = writer.into_inner();
    let locator = [0x82, 3, 0x1b, 0, 0, 0, 0, 0, 0, 0, 1];
    let duplicate = [locator, locator].concat();
    let mut long_locator = vec![0x82, 3, 0x59, 0x20, 0x00];
    long_locator.resize(long_locator.len() + 8192, 0);
    let mut capacity = ReadCapacity::default();
    capacity.payload.stored_bytes_per_frame = 64;
    let offset = plain.len() as u64;
    // A false distance only disables the accelerator. A second locator
    // makes the first misplaced; an ill-typed offsets list fails at EOF.
    for (tail, expected) in [
        (
            long_locator.as_slice(),
            Some((IndexStorageItem::Locator, Some(MalformedReason::WrongType))),
        ),
        (locator.as_slice(), None),
        (
            duplicate.as_slice(),
            Some((IndexStorageItem::Locator, None)),
        ),
        (&[0x82, 4, 0x80][..], None),
        (
            &[0x82, 4, 0x81, 0x40][..],
            Some((IndexStorageItem::Offsets, Some(MalformedReason::WrongType))),
        ),
    ] {
        let mut output = Checked::default();
        let result = read_committed_blob(
            plain.as_slice().chain(tail),
            Cursor::new(Vec::new()),
            &mut output,
            name,
            capacity,
            NonZeroUsize::MIN,
            &mut [0; 1],
        );
        if let Some((item, reason)) = expected {
            let Err(BlobArchiveError::Storage(finding)) = result else {
                panic!("expected damaged closing hint, got {result:?}");
            };
            assert_eq!((finding.item, finding.offset), (item, offset));
            match finding.problem {
                IndexStorageProblem::Malformed(cause) => assert_eq!(Some(cause.reason), reason),
                IndexStorageProblem::Misplaced => assert_eq!(reason, None),
                other => panic!("unexpected hint finding {other:?}"),
            }
        } else {
            assert_eq!(result.unwrap(), name);
        }
        assert_eq!(output.position, 1);
        assert_eq!(output.flushed, expected.is_none());
    }
}

#[test]
fn item_capacity_stops_source_reads_at_the_first_excess_item() {
    struct Unreadable;
    impl Read for Unreadable {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("read past the item-count refusal"))
        }
    }
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    let name = ValueName::of(&[0]);
    writer.add_blob(&[0], None).unwrap();
    writer.add_commit().unwrap();
    let plain = writer.into_inner();
    let capacity = ReadCapacity {
        items: 3,
        ..ReadCapacity::default()
    };
    let extract = |source: &mut dyn Read, output: &mut Checked| {
        read_committed_blob(
            source,
            Cursor::new(Vec::new()),
            output,
            name,
            capacity,
            NonZeroUsize::MIN,
            &mut [0; 1],
        )
    };
    let mut output = Checked::default();
    assert_eq!(extract(&mut plain.as_slice(), &mut output).unwrap(), name);
    assert!(output.flushed);
    let mut output = Checked::default();
    let result = extract(
        &mut plain.as_slice().chain([0x82].as_slice()).chain(Unreadable),
        &mut output,
    );
    assert!(
        matches!(result, Err(BlobArchiveError::ItemCount { offset, count: 4 }) if offset == plain.len() as u64),
        "{result:?}"
    );
    assert!(!output.flushed);
}
