// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Frame positions reported by the live writer, and reading one frame at a
//! recorded offset: the positions equal what a whole read assigns, the frame
//! reads to the whole read's content, a wrong offset is a typed refusal, and
//! the cost of a read follows the frame rather than the segment.

use core::num::NonZeroU64;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::num::NonZeroUsize;

use purrdf_gts::v2::forward::{
    Event, FrameAtError, FrameDictionary, Stream, read_frame_at, read_frame_at_with,
};
use purrdf_gts::v2::{
    CheckedAppend, FrameCompression, FrameField, FramePosition, FrameType, Item, LiveLine,
    LiveTerm, RdfGraph, ReadCapacity, ReadGraph, ReadLimits, SegmentWriteError, SegmentWriter,
    SignatureInputs, TermTableBound, append_checked, read,
};

#[path = "support/log_records.rs"]
mod log_records;
use log_records::log_records;

const REGISTRY: NonZeroU64 = NonZeroU64::MIN;

fn second(bytes: &[u8]) -> RdfGraph<'_> {
    let ReadGraph::Second(graph) = read(bytes, ReadCapacity::default()).unwrap() else {
        panic!("the segment is generation 2");
    };
    graph
}

/// A compressed live segment: terms and rows, many small blobs so that the
/// cadence commits fire, and a blob large enough to span a parity block.
fn live_segment() -> (Vec<u8>, Vec<FramePosition>) {
    let folds = [
        include_bytes!("fixtures/v2/P3/annotations-counts-add.bin").as_slice(),
        include_bytes!("fixtures/v2/P3/terms-forms-and-values.bin").as_slice(),
        include_bytes!("fixtures/v2/P3/rows-order-canonical-two-runs.bin").as_slice(),
    ];
    let mut writer = SegmentWriter::new_live(Vec::new())
        .unwrap()
        .compressed(FrameCompression::level(1).unwrap())
        .recording_positions();
    let mut positions = Vec::new();
    for fold in folds {
        writer.add_rdf(&second(fold).rdf).unwrap();
        positions.extend(writer.take_frame_positions().unwrap());
    }
    for record in log_records(210) {
        writer.add_blob(&record, Some("text/plain")).unwrap();
        positions.extend(writer.take_frame_positions().unwrap());
    }
    let mut state = purrdf_hash::mix::GOLDEN_GAMMA;
    let large: Vec<u8> = (0..5 << 20)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect();
    writer.add_chunked_blob(&large, None).unwrap();
    writer.add_commit().unwrap();
    positions.extend(writer.take_frame_positions().unwrap());
    assert_eq!(
        positions.iter().map(|frame| frame.length).sum::<u64>() + positions[0].offset,
        writer.position()
    );
    (writer.into_inner(), positions)
}

#[test]
fn writer_positions_equal_the_positions_a_whole_read_assigns() {
    let (bytes, positions) = live_segment();
    let graph = second(&bytes);
    let whole: Vec<_> = graph
        .frame_wire
        .iter()
        .map(|frame| (frame.offset as u64, frame.length as u64, frame.frame_type))
        .collect();
    let written: Vec<_> = positions
        .iter()
        .map(|frame| (frame.offset, frame.length, Some(frame.frame_type as u64)))
        .collect();
    assert_eq!(written, whole);
    for kind in [FrameType::Parity, FrameType::Commit, FrameType::Recipe] {
        assert!(
            positions.iter().any(|frame| frame.frame_type == kind),
            "the segment exercises {kind:?} frames"
        );
    }
    // Recording is opt-in: a plain writer keeps nothing.
    assert!(
        SegmentWriter::new(Vec::new())
            .unwrap()
            .take_frame_positions()
            .is_none()
    );
}

/// A live segment written through a bounded term table with recorded
/// positions: a 64-term bound resets the table as the vocabulary grows, so
/// terms are defined again, and every batch writes its own terms frame.
fn term_table_segment() -> (Vec<u8>, Vec<FramePosition>) {
    let bound = TermTableBound::new(
        NonZeroUsize::new(64).unwrap(),
        NonZeroUsize::new(1 << 20).unwrap(),
    );
    let mut writer = SegmentWriter::new_live(Vec::new())
        .unwrap()
        .recording_positions()
        .with_term_table(bound)
        .unwrap();
    let mut positions = Vec::new();
    for batch in 0..100 {
        let subject = format!("https://example.org/s{batch}");
        let s = writer.intern_term(&LiveTerm::Iri(&subject)).unwrap();
        let p = writer
            .intern_term(&LiveTerm::Iri("https://example.org/p"))
            .unwrap();
        let o = writer
            .intern_term(&LiveTerm::Iri("https://example.org/o"))
            .unwrap();
        writer
            .add_lines(&[LiveLine::Quad([s, p, o], None)])
            .unwrap();
        positions.extend(writer.take_frame_positions().unwrap());
    }
    writer.add_commit().unwrap();
    positions.extend(writer.take_frame_positions().unwrap());
    assert!(
        writer.term_table_resets() > 0,
        "the vocabulary exceeds the bound, so the table resets"
    );
    (writer.into_inner(), positions)
}

#[test]
fn a_term_table_writer_reports_the_frames_a_whole_read_assigns() {
    let (bytes, positions) = term_table_segment();
    let graph = second(&bytes);
    let whole: Vec<_> = graph
        .frame_wire
        .iter()
        .map(|frame| (frame.offset as u64, frame.length as u64, frame.frame_type))
        .collect();
    let written: Vec<_> = positions
        .iter()
        .map(|frame| (frame.offset, frame.length, Some(frame.frame_type as u64)))
        .collect();
    assert_eq!(written, whole);
    assert!(
        positions
            .iter()
            .filter(|frame| frame.frame_type == FrameType::Terms)
            .count()
            > 1,
        "every batch defines a new term, so each batch writes its own terms frame"
    );
}

/// The arrivals of every frame of a whole forward read, by item position.
fn whole_read_arrivals(bytes: &[u8]) -> Vec<Vec<String>> {
    let mut stream = Stream::new(ReadCapacity::default());
    let mut frames: Vec<Vec<String>> = Vec::new();
    stream
        .feed(bytes, |event| {
            if let Event::Arrival(arrival, value) = event {
                let at = usize::try_from(arrival.position).unwrap();
                if frames.len() <= at {
                    frames.resize(at + 1, Vec::new());
                }
                frames[at].push(summary(arrival.kind, arrival.index, arrival.status, &value));
            }
        })
        .unwrap();
    frames
}

fn summary(
    kind: impl core::fmt::Debug,
    index: u64,
    status: impl core::fmt::Debug,
    value: &impl core::fmt::Debug,
) -> String {
    format!("{kind:?} {index} {status:?} {value:?}")
}

#[test]
fn a_frame_read_at_its_recorded_offset_reads_to_the_whole_reads_content() {
    let (bytes, positions) = live_segment();
    let whole = whole_read_arrivals(&bytes);
    let mut dictionary = FrameDictionary::new(REGISTRY, 0, u64::MAX);
    let mut source = Cursor::new(&bytes);
    let mut compared = 0;
    for (index, frame) in positions.iter().enumerate() {
        let mut arrivals = Vec::new();
        let read = read_frame_at_with(
            &mut source,
            frame.offset,
            ReadCapacity::default(),
            &mut dictionary,
            |arrival, value| {
                arrivals.push(summary(arrival.kind, arrival.index, arrival.status, &value));
            },
        )
        .unwrap_or_else(|error| panic!("{:?} at {}: {error}", frame.frame_type, frame.offset));
        assert_eq!((read.offset, read.length), (frame.offset, frame.length));
        assert_eq!(read.frame_type, frame.frame_type);
        // The opener is item position zero.
        let expected = whole.get(index + 1).cloned().unwrap_or_default();
        assert_eq!(
            arrivals, expected,
            "{:?} at {}",
            frame.frame_type, frame.offset
        );
        compared += usize::from(!expected.is_empty());
    }
    assert!(
        compared > 100,
        "terms, rows and blobs all delivered content"
    );
}

#[test]
fn a_wrong_offset_or_missing_dictionary_is_refused_and_the_right_one_succeeds() {
    let (bytes, positions) = live_segment();
    let terms = positions
        .iter()
        .find(|frame| frame.frame_type == FrameType::Terms)
        .unwrap();
    let blob = positions
        .iter()
        .find(|frame| frame.frame_type == FrameType::Blob)
        .unwrap();
    let read_blob = |offset: u64| {
        read_frame_at(
            &mut Cursor::new(&bytes),
            offset,
            REGISTRY,
            ReadCapacity::default(),
            |_, _| {},
        )
    };

    // Neighbouring valid and invalid offsets.
    assert_eq!(read_blob(blob.offset).unwrap().frame_type, FrameType::Blob);
    for wrong in [blob.offset + 1, blob.offset + blob.length - 1] {
        assert!(
            matches!(
                read_blob(wrong),
                Err(FrameAtError::NotAFrame
                    | FrameAtError::Structure(_)
                    | FrameAtError::Malformed(_))
            ),
            "offset {wrong} is inside a frame"
        );
    }
    let end = bytes.len() as u64;
    assert!(matches!(
        read_blob(end),
        Err(FrameAtError::OutOfRange { .. })
    ));
    // The opener is an item that is not a frame.
    assert!(matches!(read_blob(0), Err(FrameAtError::NotAFrame)));

    // A terms frame needs the dictionary the caller holds.
    assert!(matches!(
        read_blob(terms.offset),
        Err(FrameAtError::DictionaryRequired(FrameType::Terms))
    ));
    let mut dictionary = FrameDictionary::new(REGISTRY, 0, u64::MAX);
    assert!(
        read_frame_at_with(
            &mut Cursor::new(&bytes),
            terms.offset,
            ReadCapacity::default(),
            &mut dictionary,
            |_, _| {},
        )
        .is_ok()
    );

    // A damaged payload is refused where the intact frame reads.
    let mut damaged = bytes.clone();
    damaged[usize::try_from(blob.offset + blob.length).unwrap() - 40] ^= 1;
    assert!(matches!(
        read_frame_at(
            &mut Cursor::new(&damaged),
            blob.offset,
            REGISTRY,
            ReadCapacity::default(),
            |_, _| {},
        ),
        Err(FrameAtError::Payload(_))
    ));
}

#[test]
fn a_pack_reads_without_dictionary_state_and_a_failing_member_digest_is_refused() {
    let pack_offset = |bytes: &[u8]| {
        let graph = second(bytes);
        let frame = graph
            .frame_wire
            .iter()
            .find(|frame| frame.frame_type == Some(FrameType::Pack as u64))
            .unwrap();
        frame.offset as u64
    };
    let read_pack = |bytes: &[u8]| {
        let mut units = 0;
        let result = read_frame_at(
            &mut Cursor::new(bytes),
            pack_offset(bytes),
            REGISTRY,
            ReadCapacity::default(),
            |_, _| units += 1,
        );
        (result, units)
    };
    let intact = include_bytes!("fixtures/v2/P4/pack-compressed.one-frame.bin");
    let (result, units) = read_pack(intact);
    assert_eq!(result.unwrap().frame_type, FrameType::Pack);
    assert!(units > 0);
    let failing = include_bytes!("fixtures/v2/P4/pack-member-digest.one-failing.bin");
    assert!(matches!(
        read_pack(failing).0,
        Err(FrameAtError::UnitDigest { mismatches: 1 })
    ));
}

/// A source that counts the bytes `read` hands out.
struct Counting<R> {
    inner: R,
    read: u64,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.read += count as u64;
        Ok(count)
    }
}

impl<R: Seek> Seek for Counting<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.inner.seek(position)
    }
}

#[test]
fn reading_one_frame_costs_the_frame_not_the_segment() {
    let (bytes, positions) = live_segment();
    let small = positions
        .iter()
        .find(|frame| frame.frame_type == FrameType::Blob)
        .unwrap();
    let mut source = Counting {
        inner: Cursor::new(&bytes),
        read: 0,
    };
    read_frame_at(
        &mut source,
        small.offset,
        REGISTRY,
        ReadCapacity::default(),
        |_, _| {},
    )
    .unwrap();
    assert!(bytes.len() > 5 << 20);
    assert!(
        source.read <= 3 * small.length,
        "read {} bytes for a {}-byte frame in a {}-byte segment",
        source.read,
        small.length,
        bytes.len()
    );
}

fn random_bytes(length: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

#[test]
fn payload_capacity_bounds_the_body_as_a_whole_read_does() {
    const BODY: usize = 1000;
    let mut writer = SegmentWriter::new(Vec::new())
        .unwrap()
        .recording_positions();
    writer.add_blob(&random_bytes(BODY), None).unwrap();
    let frame = writer.take_frame_positions().unwrap()[0];
    let bytes = writer.into_inner();
    let with_limit = |stored_bytes_per_frame| {
        let mut capacity = ReadCapacity::default();
        capacity.payload.stored_bytes_per_frame = stored_bytes_per_frame;
        read_frame_at(
            &mut Cursor::new(&bytes),
            frame.offset,
            REGISTRY,
            capacity,
            |_, _| {},
        )
    };
    // A payload of exactly the limit reads; one byte over is refused.
    assert_eq!(with_limit(BODY as u64).unwrap().decoded_length, BODY as u64);
    assert!(matches!(
        with_limit(BODY as u64 - 1),
        Err(FrameAtError::Capacity(_))
    ));

    // The same frame with one field rewritten, as a standalone source.
    let original = &bytes[usize::try_from(frame.offset).unwrap()..];
    let item = Item::first(original).unwrap().unwrap();
    let envelope = item.frame().unwrap().unwrap();
    let crafted = |count: u8, replace: Option<(FrameField, Vec<u8>)>, extra: &[u8]| {
        let mut out = vec![0x80 | count, 0x02];
        for field in [
            FrameField::FrameType,
            FrameField::Critical,
            FrameField::Transparent,
            FrameField::Content,
            FrameField::DecodedLength,
            FrameField::PayloadDigest,
            FrameField::Storage,
            FrameField::Payload,
            FrameField::Identifier,
            FrameField::Signatures,
        ] {
            match &replace {
                Some((target, bytes)) if *target == field => out.extend_from_slice(bytes),
                _ => out.extend_from_slice(envelope.field(field)),
            }
        }
        out.extend_from_slice(extra);
        out
    };
    let string = |encoded: usize| {
        // A byte string with a three byte head and `encoded` bytes in all.
        let body = encoded - 3;
        let mut out = vec![0x59, (body >> 8) as u8, body as u8];
        out.resize(encoded, 0);
        out
    };
    let limit = 2 * BODY as u64;
    let mut capacity = ReadCapacity::default();
    capacity.payload.stored_bytes_per_frame = limit;
    let read_crafted =
        |bytes: Vec<u8>| read_frame_at(&mut Cursor::new(bytes), 0, REGISTRY, capacity, |_, _| {});
    assert_eq!(
        read_crafted(crafted(11, None, &[])).unwrap().frame_type,
        FrameType::Blob
    );
    // Content and signature list: at the limit is valid, one byte over is not.
    for field in [FrameField::Content, FrameField::Signatures] {
        let at_limit = read_crafted(crafted(11, Some((field, string(limit as usize))), &[]));
        assert!(
            !matches!(at_limit, Err(FrameAtError::Capacity(_))),
            "{field:?}"
        );
        let over = read_crafted(crafted(11, Some((field, string(limit as usize + 1))), &[]));
        assert!(matches!(over, Err(FrameAtError::Capacity(_))), "{field:?}");
    }
    // Every other field is bounded by a few thousand bytes.
    let small = read_crafted(crafted(
        11,
        Some((FrameField::Identifier, string(4096))),
        &[],
    ));
    assert!(!matches!(small, Err(FrameAtError::Capacity(_))));
    let large = read_crafted(crafted(
        11,
        Some((FrameField::Identifier, string(4097))),
        &[],
    ));
    assert!(matches!(large, Err(FrameAtError::Capacity(_))));
    // An envelope has exactly eleven items.
    let ten = {
        let mut out = crafted(10, None, &[]);
        out.truncate(out.len() - envelope.field(FrameField::Signatures).len());
        out
    };
    assert!(matches!(read_crafted(ten), Err(FrameAtError::NotAFrame)));
    let twelve = crafted(12, None, &[0]);
    assert!(matches!(read_crafted(twelve), Err(FrameAtError::NotAFrame)));
}

#[test]
fn a_huge_declared_item_count_is_walked_only_as_far_as_a_frame_could_reach() {
    let mut file = vec![0x9b, 0, 0, 0, 1, 0, 0, 0, 0];
    file.resize(2 << 20, 0);
    let mut capacity = ReadCapacity::default();
    capacity.payload.stored_bytes_per_frame = 1000;
    let mut source = Counting {
        inner: Cursor::new(&file),
        read: 0,
    };
    let refused = read_frame_at(&mut source, 0, REGISTRY, capacity, |_, _| {});
    assert!(
        matches!(refused, Err(FrameAtError::Capacity(_))),
        "{refused:?}"
    );
    assert!(source.read < 64 << 10, "read {} bytes", source.read);
}

#[test]
fn an_offset_inside_a_large_payload_is_refused_without_reserving_the_declared_size() {
    let mut writer = SegmentWriter::new(Vec::new())
        .unwrap()
        .recording_positions();
    writer.add_blob(&random_bytes(2 << 20), None).unwrap();
    let frame = writer.take_frame_positions().unwrap()[0];
    let bytes = writer.into_inner();
    let mut capacity = ReadCapacity::default();
    capacity.payload.stored_bytes_per_frame = 64 << 10;

    // A byte-string head declaring one MiB lands inside the payload.
    let mut planted = bytes.clone();
    let at = usize::try_from(frame.offset).unwrap() + 4096;
    planted[at..at + 5].copy_from_slice(&[0x5a, 0x00, 0x10, 0x00, 0x00]);
    let mut source = Counting {
        inner: Cursor::new(&planted),
        read: 0,
    };
    let refused = read_frame_at(&mut source, at as u64, REGISTRY, capacity, |_, _| {});
    // The head declares a string longer than the reach, so the walk stops.
    assert!(
        matches!(refused, Err(FrameAtError::Capacity(_))),
        "{refused:?}"
    );
    assert!(source.read < 64, "read {} bytes", source.read);

    // The real 2 MiB frame is longer than the small limit's reach and is a
    // capacity refusal, not a missing item; it reads once the limit covers it.
    assert!(matches!(
        read_frame_at(
            &mut Cursor::new(&bytes),
            frame.offset,
            REGISTRY,
            capacity,
            |_, _| {}
        ),
        Err(FrameAtError::Capacity(_))
    ));
    capacity.payload.stored_bytes_per_frame = 2 << 20;
    assert!(
        read_frame_at(
            &mut Cursor::new(&bytes),
            frame.offset,
            REGISTRY,
            capacity,
            |_, _| {},
        )
        .is_ok()
    );
}

/// The recorded positions equal those of the last frames a whole read of the
/// finished file assigns, and the writer ends at the file's end.
fn assert_appended_positions(file: &[u8], positions: &[FramePosition], prior: usize) {
    assert!(
        positions[0].offset >= prior as u64,
        "offsets are file-absolute"
    );
    let graph = second(file);
    let whole: Vec<_> = graph
        .frame_wire
        .iter()
        .rev()
        .take(positions.len())
        .map(|frame| (frame.offset as u64, frame.length as u64, frame.frame_type))
        .rev()
        .collect();
    let written: Vec<_> = positions
        .iter()
        .map(|frame| (frame.offset, frame.length, Some(frame.frame_type as u64)))
        .collect();
    assert_eq!(written, whole);
}

fn earlier_segment() -> Vec<u8> {
    let mut first = SegmentWriter::new(Vec::new()).unwrap();
    first.add_blob(b"an earlier segment", None).unwrap();
    first.add_commit().unwrap();
    first.into_inner()
}

fn finish(mut writer: SegmentWriter<Vec<u8>>, prior: usize) {
    writer.add_blob(b"appended content", None).unwrap();
    writer.add_commit().unwrap();
    let positions = writer.take_frame_positions().unwrap();
    let end = writer.position();
    let file = writer.into_inner();
    assert_eq!(end, file.len() as u64);
    assert_appended_positions(&file, &positions, prior);
}

#[test]
fn an_opener_only_append_reports_file_absolute_positions() {
    let prior = earlier_segment();
    let writer = SegmentWriter::append_resync(
        prior.clone(),
        prior.len() as u64,
        NonZeroUsize::MIN,
        |file, bytes| {
            file.write_all(bytes)?;
            Ok(file.len() as u64)
        },
    )
    .unwrap()
    .recording_positions();
    finish(writer, prior.len());
}

#[test]
fn a_checked_append_reports_file_absolute_positions() {
    let prior = earlier_segment();
    let CheckedAppend::Opened { writer, .. } = append_checked(
        prior.clone(),
        prior.clone(),
        None,
        ReadLimits::default(),
        &SignatureInputs::default(),
        None,
        NonZeroUsize::MIN,
        |file, bytes| {
            file.write_all(bytes)?;
            Ok(file.len() as u64)
        },
    )
    .unwrap() else {
        panic!("a complete segment can be appended to");
    };
    finish(writer.recording_positions(), prior.len());
}

#[test]
fn staged_initial_frames_are_recorded_at_the_offset_the_write_lands() {
    let prior = earlier_segment();
    let mut scratch = [0; 4096];
    let mut writes = 0;
    let writer = SegmentWriter::append_resync_with(
        prior.clone(),
        prior.len() as u64,
        NonZeroUsize::MIN,
        &mut scratch,
        |writer| -> Result<(), SegmentWriteError> {
            writer.record_positions();
            writer.add_blob(b"staged content", None)?;
            writer.add_commit()?;
            Ok(())
        },
        |file, bytes| {
            writes += 1;
            if writes == 1 {
                // Another writer advances the file, displacing the first try.
                file.push(0);
            }
            file.write_all(bytes)?;
            Ok(file.len() as u64)
        },
    )
    .unwrap();
    assert_eq!(writes, 2);
    finish(writer, prior.len());
}

#[test]
fn reading_one_pack_costs_the_pack_not_the_segment() {
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
    use purrdf_gts::v2::{CompactionOutcome, compact};

    // A blob larger than one pack's sixteen MiB bound compacts to several
    // packs, so the last pack follows more than sixteen MiB of the segment.
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer
        .add_chunked_blob(&random_bytes(20 << 20), Some("application/octet-stream"))
        .unwrap();
    writer.add_commit().unwrap();
    let source = writer.into_inner();
    let graph = second(&source);
    let mut compacted = Vec::new();
    let outcome = compact(
        &graph,
        None,
        Limit::new(u64::MAX),
        &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        &mut compacted,
    )
    .unwrap()
    .outcome;
    assert!(matches!(outcome, CompactionOutcome::Written(_)));

    let packs: Vec<_> = second(&compacted)
        .frame_wire
        .iter()
        .filter(|frame| frame.frame_type == Some(FrameType::Pack as u64))
        .map(|frame| (frame.offset as u64, frame.length as u64))
        .collect();
    let &(offset, length) = packs.last().unwrap();
    assert!(packs.len() >= 2 && offset > 16 << 20, "{packs:?}");
    let mut source = Counting {
        inner: Cursor::new(&compacted),
        read: 0,
    };
    let read = read_frame_at(
        &mut source,
        offset,
        REGISTRY,
        ReadCapacity::default(),
        |_, _| {},
    )
    .unwrap();
    assert_eq!(read.frame_type, FrameType::Pack);
    assert!(
        source.read <= 2 * length,
        "read {} bytes for a {length}-byte pack in a {}-byte segment",
        source.read,
        compacted.len()
    );
}
