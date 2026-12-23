// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The header-only structural walk: it lists the segments and frames a whole
//! read lists, including segments an append writer adds behind a resync
//! opener, reads a number of bytes that follows the frame heads and not the
//! payloads, reports a broken chain, an identifier that does not follow the
//! declared length, a wrong commit claim and a torn tail, refuses what it
//! cannot check, and does not report a payload it does not read.

use std::io::{Cursor, Read, Seek, SeekFrom};
use std::num::NonZeroUsize;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::forward::{
    ClosingKind, FrameSpan, SegmentSpan, Verification, WalkEnd, WalkError, walk_structure,
};
use purrdf_gts::v2::{
    FrameCompression, FrameField, FrameType, Header, Item, MalformedReason, ReadCapacity,
    ReadGraph, SegmentWriter, read,
};

#[path = "support/counting_source.rs"]
mod counting_source;
use counting_source::Counting;

type Walked = (
    Vec<(SegmentSpan, Vec<FrameSpan>)>,
    Result<WalkEnd, WalkError>,
    u64,
);

fn walk(bytes: &[u8]) -> Walked {
    walk_with(bytes, ReadCapacity::default())
}

fn walk_with(bytes: &[u8], capacity: ReadCapacity) -> Walked {
    let mut source = Counting {
        inner: Cursor::new(bytes.to_vec()),
        read: 0,
    };
    let mut segments = Vec::new();
    let end = walk_structure(
        &mut source,
        bytes.len() as u64,
        capacity,
        |segment, frames| segments.push((segment.clone(), frames.to_vec())),
    );
    (segments, end, source.read)
}

/// The frames of every walked segment as (offset, length, type), in order.
fn listed(walked: &Walked) -> Vec<(u64, u64, u64)> {
    walked
        .0
        .iter()
        .flat_map(|(_, frames)| frames)
        .map(|frame| (frame.offset, frame.length, frame.frame_type as u64))
        .collect()
}

fn payload(seed: u64, length: usize) -> Vec<u8> {
    let mut state = seed | 1;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

/// One committed segment of `blobs` blobs of `size` bytes each.
fn segment(seed: u64, blobs: u64, size: usize) -> Vec<u8> {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    for blob in 0..blobs {
        writer
            .add_blob(
                &payload(seed * 1000 + blob, size),
                Some("application/octet-stream"),
            )
            .unwrap();
    }
    writer.add_commit().unwrap();
    writer.into_inner()
}

fn file(segments: &[Vec<u8>]) -> Vec<u8> {
    segments.concat()
}

fn whole_read_frames(bytes: &[u8]) -> Vec<(u64, u64, u64)> {
    let ReadGraph::Second(graph) = read(bytes, ReadCapacity::default()).unwrap() else {
        panic!("generation 2");
    };
    graph
        .frame_wire
        .iter()
        .map(|frame| {
            (
                frame.offset as u64,
                frame.length as u64,
                frame.frame_type.unwrap(),
            )
        })
        .collect()
}

fn complete(walked: &Walked, segments: u64) {
    assert_eq!(
        *walked.1.as_ref().unwrap(),
        WalkEnd::Complete { segments },
        "the walk ends on an item boundary"
    );
}

/// The walk lists the segments and the frame offsets, lengths and types that a
/// whole forward read lists, on a clean file of many segments, and seals each.
#[test]
fn lists_the_segments_and_frames_a_whole_read_lists() {
    let parts: Vec<_> = (0..4).map(|seed| segment(seed, 5, 40_000)).collect();
    let bytes = file(&parts);
    let walked = walk(&bytes);
    complete(&walked, 4);
    let mut base = 0;
    for (index, part) in parts.iter().enumerate() {
        let (span, frames) = &walked.0[index];
        assert_eq!(span.segment, index as u64);
        assert_eq!(span.opener_offset, base);
        assert_eq!(span.end, Some(base + part.len() as u64));
        assert!(span.sealed);
        assert_eq!(span.covered, 5);
        assert!(!span.resync);
        assert_eq!(span.verification, Verification::StructureOnly);
        assert_eq!(frames.last().unwrap().frame_type, FrameType::Commit);
        assert_eq!(frames.last().unwrap().covers, Some(5));
        for frame in &frames[..5] {
            assert_eq!(frame.payload_length, 40_000);
            assert!(frame.payload_offset + frame.payload_length <= frame.offset + frame.length);
        }
        base += part.len() as u64;
    }
    assert_eq!(listed(&walked), whole_read_frames(&bytes));
}

/// An indexed segment with parity lists its parity and index frames, keeps
/// them in the chain, delimits its offsets and locator, and stays sealed.
#[test]
fn walks_an_indexed_segment_with_parity_and_closing_items() {
    let mut writer = SegmentWriter::new_indexed_with_parity(Vec::new())
        .unwrap()
        .recording_positions();
    writer.add_blob(&payload(7, 9_000), None).unwrap();
    writer.add_commit().unwrap();
    writer
        .close_indexed(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    let bytes = writer.into_inner();
    let walked = walk(&bytes);
    complete(&walked, 1);
    let (span, frames) = &walked.0[0];
    assert!(
        span.sealed,
        "the index and parity after the commit do not unseal"
    );
    for kind in [FrameType::Index, FrameType::Parity, FrameType::Commit] {
        assert!(frames.iter().any(|frame| frame.frame_type == kind));
    }
    let kinds: Vec<_> = span.closing.iter().map(|item| item.kind).collect();
    assert_eq!(kinds, [ClosingKind::Offsets, ClosingKind::Locator]);
    assert_eq!(listed(&walked), whole_read_frames(&bytes));
}

/// The bytes read per frame follow the frame's heads and not its payload: the
/// same frames with payloads sixty-four times longer cost almost the same
/// bytes, which are a small part of the file.
#[test]
fn bytes_read_do_not_follow_payload_length() {
    let small = file(&[segment(1, 6, 64 << 10), segment(2, 6, 64 << 10)]);
    let large = file(&[segment(1, 6, 4 << 20), segment(2, 6, 4 << 20)]);
    let (_, small_end, small_read) = walk(&small);
    let (_, large_end, large_read) = walk(&large);
    small_end.unwrap();
    large_end.unwrap();
    let frames = 2 * 7;
    assert!(small_read > 0 && large_read > 0, "the walk reads heads");
    assert!(
        large_read <= small_read + 16 * frames,
        "{large_read} bytes read against {small_read} for payloads sixty-four times longer"
    );
    assert!(large_read < large.len() as u64 / 1000);
    assert!(
        small_read < 1_200 * frames,
        "{small_read} bytes read for {frames} frames"
    );
}

/// A source that records the byte range of every non-empty read it serves.
struct Recording {
    inner: Cursor<Vec<u8>>,
    reads: Vec<std::ops::Range<u64>>,
}

impl Read for Recording {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let start = self.inner.position();
        let count = self.inner.read(buf)?;
        if count > 0 {
            self.reads.push(start..start + count as u64);
        }
        Ok(count)
    }
}

impl Seek for Recording {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(position)
    }
}

/// The walk reads heads, records and identifiers and seeks over every stored
/// payload body. No read overlaps a body, for payload heads of one, three and
/// five bytes, so a read that runs past a head into the body fails the test.
#[test]
fn no_read_overlaps_a_payload_body() {
    for size in [1, 23, 300, 70_000] {
        let bytes = file(&[segment(9, 2, size)]);
        let mut source = Recording {
            inner: Cursor::new(bytes.clone()),
            reads: Vec::new(),
        };
        let mut bodies = Vec::new();
        walk_structure(
            &mut source,
            bytes.len() as u64,
            ReadCapacity::default(),
            |_, frames| {
                bodies.extend(frames.iter().filter(|frame| frame.payload_length > 0).map(
                    |frame| frame.payload_offset..frame.payload_offset + frame.payload_length,
                ));
            },
        )
        .unwrap();
        assert!(bodies.len() >= 2, "the two blobs have bodies");
        for read in &source.reads {
            for body in &bodies {
                assert!(
                    read.end <= body.start || body.end <= read.start,
                    "a read of {read:?} overlaps the payload body {body:?} for {size}-byte blobs"
                );
            }
        }
    }
}

fn offsets_of(bytes: &[u8]) -> Vec<FrameSpan> {
    walk(bytes).0.remove(0).1
}

/// A frame removed from the middle breaks the chain at its successor and the
/// walk names that frame. The untouched file walks.
#[test]
fn a_broken_chain_link_is_reported() {
    let bytes = segment(3, 4, 5_000);
    walk(&bytes).1.unwrap();
    let frames = offsets_of(&bytes);
    let (cut, next) = (&frames[1], &frames[2]);
    let mut broken = bytes[..cut.offset as usize].to_vec();
    broken.extend_from_slice(&bytes[(cut.offset + cut.length) as usize..]);
    let error = walk(&broken).1.unwrap_err();
    assert!(
        matches!(error, WalkError::Link { segment: 0, offset, .. } if offset == cut.offset),
        "{error:?} for the frame that followed the removed one at {}",
        next.offset
    );
}

/// A changed decoded length no longer matches the stored identifier.
#[test]
fn a_changed_declared_length_breaks_the_identifier() {
    let bytes = segment(4, 2, 5_000);
    let frame = offsets_of(&bytes)[0];
    let (mut edited, field) = locate(&bytes, frame.offset, FrameField::DecodedLength);
    edited[field + 2] ^= 1;
    let error = walk(&edited).1.unwrap_err();
    assert!(matches!(error, WalkError::Link { offset, .. } if offset == frame.offset));
}

/// Byte offset of a field of the frame at `offset`, and a copy of the bytes.
fn locate(bytes: &[u8], offset: u64, field: FrameField) -> (Vec<u8>, usize) {
    let item = Item::first(&bytes[offset as usize..]).unwrap().unwrap();
    let envelope = item.frame().unwrap().unwrap();
    let position = envelope.field(field).as_ptr() as usize - bytes.as_ptr() as usize;
    (bytes.to_vec(), position)
}

/// Recompute the identifier of the frame at `offset` over its current head
/// fields and store it, so that only a grammar-level check can object.
fn reseal(bytes: &mut [u8], offset: u64, predecessor: &[u8; 32]) {
    let item = Item::first(&bytes[offset as usize..]).unwrap().unwrap();
    let envelope = item.frame().unwrap().unwrap();
    let mut hasher = purrdf_hash::blake3::Hasher::new_derive_key("gts2 frame");
    hasher.update(&[0x87, 0x58, 0x20]);
    hasher.update(predecessor);
    hasher.update(envelope.identity_fields());
    let identifier = *hasher.finalize().as_bytes();
    let position =
        envelope.field(FrameField::Identifier).as_ptr() as usize - bytes.as_ptr() as usize;
    bytes[position + 2..position + 34].copy_from_slice(&identifier);
}

fn opener_identifier(bytes: &[u8]) -> [u8; 32] {
    let item = Item::first(bytes).unwrap().unwrap();
    Header::decode(item).unwrap().identifier().unwrap()
}

fn stored_identifier(bytes: &[u8], offset: u64) -> [u8; 32] {
    let item = Item::first(&bytes[offset as usize..]).unwrap().unwrap();
    let envelope = item.frame().unwrap().unwrap();
    envelope.field(FrameField::Identifier)[2..34]
        .try_into()
        .unwrap()
}

/// A frame whose identifier is valid for its head but whose plain payload is
/// not the declared length is refused: the identifier does not follow the
/// length the head declares. The same frame with its true length walks.
#[test]
fn an_identifier_that_does_not_follow_the_declared_length_is_reported() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(&payload(5, 200), None).unwrap();
    let bytes = writer.into_inner();
    walk(&bytes).1.unwrap();
    let frame = offsets_of(&bytes)[0];
    let (mut forged, field) = locate(&bytes, frame.offset, FrameField::DecodedLength);
    // 200 is stored as 0x18 0xc8; declare 201 and seal the frame over it.
    assert_eq!(forged[field..field + 2], [0x18, 200]);
    forged[field + 1] = 201;
    reseal(&mut forged, frame.offset, &opener_identifier(&bytes));
    let error = walk(&forged).1.unwrap_err();
    assert!(
        matches!(
            error,
            WalkError::PayloadLength {
                declared: 201,
                stored: 200,
                ..
            }
        ),
        "{error:?}"
    );
}

/// A commit with a wrong count or a wrong root is reported even when its own
/// identifier is valid. The unaltered commit walks.
#[test]
fn a_wrong_commit_count_or_root_is_reported() {
    let bytes = segment(6, 3, 1_000);
    walk(&bytes).1.unwrap();
    let frames = offsets_of(&bytes);
    let commit = frames.last().unwrap();
    let predecessor = stored_identifier(&bytes, frames[frames.len() - 2].offset);
    let (position, length) = {
        let item = Item::first(&bytes[commit.offset as usize..])
            .unwrap()
            .unwrap();
        let envelope = item.frame().unwrap().unwrap();
        let position =
            envelope.field(FrameField::Content).as_ptr() as usize - bytes.as_ptr() as usize;
        (position, envelope.field(FrameField::Content).len())
    };
    // The content is [count, root]: the count is the second byte.
    let mut wrong_count = bytes.clone();
    wrong_count[position + 1] += 1;
    reseal(&mut wrong_count, commit.offset, &predecessor);
    let error = walk(&wrong_count).1.unwrap_err();
    assert!(
        matches!(
            error,
            WalkError::Commit {
                claimed: 4,
                observed: 3,
                count_matches: false,
                ..
            }
        ),
        "{error:?}"
    );
    let mut wrong_root = bytes;
    wrong_root[position + length - 1] ^= 1;
    reseal(&mut wrong_root, commit.offset, &predecessor);
    let error = walk(&wrong_root).1.unwrap_err();
    assert!(
        matches!(
            error,
            WalkError::Commit {
                count_matches: true,
                root_matches: false,
                ..
            }
        ),
        "{error:?}"
    );
}

/// A tail cut inside a frame is reported as ending inside that frame, with the
/// interrupted segment unended. A cut inside the next opener, as a live
/// appender leaves it, ends the segment before it there and opens none. A cut
/// on a frame boundary is not torn and its segment is unsealed.
#[test]
fn a_truncated_tail_is_reported() {
    let first = segment(8, 3, 2_000);
    let second = segment(9, 3, 2_000);
    let bytes = file(&[first.clone(), second]);
    let frames = walk(&bytes).0[1].1.clone();
    let frame = frames[1];
    let cut = (frame.offset + frame.length / 2) as usize;
    let walked = walk(&bytes[..cut]);
    assert_eq!(
        *walked.1.as_ref().unwrap(),
        WalkEnd::InsideItem {
            offset: frame.offset,
            segments: 2
        }
    );
    assert_eq!(walked.0.len(), 2, "the interrupted segment is reported");
    assert_eq!(walked.0[1].0.end, None);
    assert_eq!(walked.0[0].0.end, Some(first.len() as u64));
    assert_eq!(walked.0[1].1.len(), 1);

    let boundary = walk(&bytes[..frame.offset as usize]);
    complete(&boundary, 2);
    assert_eq!(boundary.0[1].0.end, Some(frame.offset));
    assert!(!boundary.0[1].0.sealed, "no commit has been reached");

    let opener = walk(&bytes[..first.len() + 10]);
    assert_eq!(
        *opener.1.as_ref().unwrap(),
        WalkEnd::InsideItem {
            offset: first.len() as u64,
            segments: 1
        }
    );
    assert_eq!(opener.0.len(), 1);
    assert_eq!(opener.0[0].0.end, Some(first.len() as u64));
    assert!(opener.0[0].0.sealed);
}

/// A payload replaced by other bytes of the same length is invisible to the
/// walk: it reads no payload byte and the identifier does not cover the bytes.
/// A whole read of the segment is the caller's check for that.
#[test]
fn a_payload_replaced_by_bytes_of_the_same_length_is_not_reported() {
    let bytes = segment(10, 3, 3_000);
    let clean = walk(&bytes);
    let frame = clean.0[0].1[1];
    let mut replaced = bytes.clone();
    let start = frame.payload_offset as usize;
    for byte in &mut replaced[start..start + frame.payload_length as usize] {
        *byte = !*byte;
    }
    assert_ne!(replaced, bytes);
    let walked = walk(&replaced);
    complete(&walked, 1);
    assert_eq!(walked.0, clean.0, "the same spans, still structure-only");
    assert_eq!(walked.0[0].0.verification, Verification::StructureOnly);
}

/// Items before an opener are refused; the same frame behind its opener walks.
#[test]
fn a_frame_before_any_opener_is_refused() {
    let bytes = segment(11, 1, 100);
    walk(&bytes).1.unwrap();
    let frame = offsets_of(&bytes)[0];
    let error = walk(&bytes[frame.offset as usize..]).1.unwrap_err();
    assert!(
        matches!(error, WalkError::BeforeOpener { offset: 0, .. }),
        "{error:?}"
    );
}

/// `base` followed by a segment the shipped append writer adds behind a
/// resync opener.
fn appended(base: Vec<u8>, seed: u64) -> Vec<u8> {
    let length = base.len() as u64;
    let mut writer = SegmentWriter::append_resync(
        base,
        length,
        NonZeroUsize::MIN,
        |sink: &mut Vec<u8>, bytes: &[u8]| {
            sink.extend_from_slice(bytes);
            Ok(sink.len() as u64)
        },
    )
    .unwrap();
    writer.add_blob(&payload(seed, 5_000), None).unwrap();
    writer.add_commit().unwrap();
    writer.into_inner()
}

/// A segment an append writer adds opens with a resync opener; the walk lists
/// it as a whole read does. A resync opener whose stored identifier is not its
/// own is refused.
#[test]
fn walks_a_segment_an_append_writer_adds() {
    let base = segment(12, 2, 4_000);
    let bytes = appended(base.clone(), 13);
    let walked = walk(&bytes);
    complete(&walked, 2);
    assert_eq!(listed(&walked), whole_read_frames(&bytes));
    let (first, second) = (&walked.0[0].0, &walked.0[1].0);
    assert!(!first.resync);
    assert_eq!(first.end, Some(base.len() as u64));
    assert!(second.resync);
    assert_eq!(second.opener_offset, base.len() as u64);
    assert!(first.sealed && second.sealed);

    let opener = &bytes[base.len()..base.len() + second.opener_length as usize];
    let at = opener
        .windows(32)
        .position(|window| window == second.opener_identifier)
        .expect("a resync opener stores its identifier");
    let mut forged = bytes.clone();
    forged[base.len() + at] ^= 1;
    let walked = walk(&forged);
    assert!(
        matches!(
            walked.1,
            Err(WalkError::OpenerIdentifier { offset, .. }) if offset == base.len() as u64
        ),
        "{:?}",
        walked.1
    );
    assert_eq!(
        walked.0.len(),
        1,
        "the segment before the opener is reported"
    );
}

/// A compressed frame stores fewer bytes than it declares and walks: the
/// stored length is compared with the declared length only for plain storage.
/// Its payload is not read, so a compressed payload replaced by bytes of
/// another length walks with the same frames.
#[test]
fn a_compressed_frame_walks_and_its_payload_is_not_read() {
    let mut writer = SegmentWriter::new(Vec::new())
        .unwrap()
        .compressed(FrameCompression::level(3).unwrap());
    let text: Vec<u8> = b"event capture "
        .iter()
        .copied()
        .cycle()
        .take(20_000)
        .collect();
    writer.add_blob(&text, None).unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    let walked = walk(&bytes);
    complete(&walked, 1);
    assert_eq!(listed(&walked), whole_read_frames(&bytes));
    let frame = walked.0[0].1[0];
    assert!(frame.payload_length < 20_000, "the payload is compressed");

    // Shorten the stored payload by seven bytes and rewrite its head.
    let start = frame.payload_offset as usize;
    let stored = frame.payload_length as usize;
    let shorter = stored - 7;
    let head = |length: usize| match length {
        0..=23 => vec![0x40 | length as u8],
        24..=0xff => vec![0x58, length as u8],
        _ => {
            let mut out = vec![0x59];
            out.extend_from_slice(&(length as u16).to_be_bytes());
            out
        }
    };
    let width = head(stored).len();
    let mut forged = bytes[..start - width].to_vec();
    forged.extend_from_slice(&head(shorter));
    forged.extend_from_slice(&bytes[start..start + shorter]);
    forged.extend_from_slice(&bytes[start + stored..]);
    let walked = walk(&forged);
    complete(&walked, 1);
    assert_eq!(walked.0[0].1.len(), 2);
    assert!(walked.0[0].0.sealed);
}

/// A capacity smaller than the file needs is refused, and the capacity that
/// fits walks: the item count, and the content and signature lengths.
#[test]
fn a_capacity_refusal_has_a_walking_neighbour() {
    let bytes = segment(14, 2, 1_000);
    let walked = walk(&bytes);
    complete(&walked, 1);
    let items = 1 + walked.0[0].1.len() as u64;
    let capacity = ReadCapacity {
        items: items - 1,
        ..ReadCapacity::default()
    };
    assert!(matches!(
        walk_with(&bytes, capacity).1,
        Err(WalkError::ItemLimit { limit }) if limit == items - 1
    ));
    let capacity = ReadCapacity {
        items,
        ..ReadCapacity::default()
    };
    complete(&walk_with(&bytes, capacity), 1);

    let longest = walked.0[0]
        .1
        .iter()
        .flat_map(|frame| {
            let item = Item::first(&bytes[frame.offset as usize..])
                .unwrap()
                .unwrap();
            let envelope = item.frame().unwrap().unwrap();
            [
                envelope.field(FrameField::Content).len(),
                envelope.field(FrameField::Signatures).len(),
            ]
        })
        .max()
        .unwrap() as u64;
    let mut capacity = ReadCapacity::default();
    capacity.payload.stored_bytes_per_frame = longest - 1;
    let refused = walk_with(&bytes, capacity).1;
    assert!(
        matches!(refused, Err(WalkError::FieldTooLong { length, limit, .. }) if length == longest && limit == longest - 1),
        "{refused:?}"
    );
    capacity.payload.stored_bytes_per_frame = longest;
    complete(&walk_with(&bytes, capacity), 1);
}

/// A frame type the segment's registry does not define is refused; the same
/// frame with its own type walks.
#[test]
fn an_unknown_frame_type_is_refused() {
    let bytes = segment(15, 1, 500);
    complete(&walk(&bytes), 1);
    let frame = offsets_of(&bytes)[0];
    let (mut edited, field) = locate(&bytes, frame.offset, FrameField::FrameType);
    assert_eq!(edited[field], FrameType::Blob as u8);
    edited.splice(field..=field, [0x18, 27]);
    let error = walk(&edited).1.unwrap_err();
    assert!(
        matches!(error, WalkError::UnknownFrameType { code: 27, offset, .. } if offset == frame.offset),
        "{error:?}"
    );
}

/// A header record: kind, generation, registry, hash algorithm, no profile, no
/// canonical claim, and the given lineage field.
fn header(registry: u8, hash: u8, lineage: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0x87, 0x01, 0x02, registry, hash, 0x81, 0x01, 0x81, 0x01];
    bytes.extend_from_slice(lineage);
    bytes
}

/// A lineage field naming a previous head of `length` bytes and ordinal one.
fn lineage(length: u16) -> Vec<u8> {
    let mut bytes = vec![0x82, 0x02, 0x82, 0x59];
    bytes.extend_from_slice(&length.to_be_bytes());
    bytes.extend_from_slice(&vec![0xab; usize::from(length)]);
    bytes.push(0x01);
    bytes
}

/// An opener that names a hash algorithm this reader does not hold is
/// refused, since no identifier can be checked; the same header naming
/// BLAKE3 walks. An opener longer than any opener can be is refused before it
/// is decoded; a shorter one with the same fields is decoded.
#[test]
fn an_opener_the_walk_cannot_check_is_refused() {
    let held = header(3, 1, &[0x81, 0x01]);
    complete(&walk(&held), 1);
    // At this reader's own registry, only BLAKE3 is a registered hash
    // algorithm, so another code is unregistered before the opener is read.
    let registered_only = header(3, 2, &[0x81, 0x01]);
    assert!(matches!(
        walk(&registered_only).1,
        Err(WalkError::Opener { offset: 0, cause })
            if cause.reason == MalformedReason::UnregisteredValue
    ));
    // A registry above this reader leaves the hash algorithm to its table, so
    // the opener is read and refused for the algorithm this reader does not hold.
    let unheld = header(4, 2, &[0x81, 0x01]);
    assert!(matches!(
        walk(&unheld).1,
        Err(WalkError::OpenerLinks { offset: 0, hash_algorithm }) if hash_algorithm.get() == 2
    ));

    let long = header(4, 2, &lineage(5_000));
    assert!(
        matches!(walk(&long).1, Err(WalkError::OpenerTooLong { offset: 0, length }) if length == long.len() as u64),
        "{:?}",
        walk(&long).1
    );
    let short = header(4, 2, &lineage(4_000));
    assert!(
        matches!(
            walk(&short).1,
            Err(WalkError::OpenerLinks { offset: 0, .. })
        ),
        "{:?}",
        walk(&short).1
    );
}
