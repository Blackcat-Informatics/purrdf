// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The header-only structural walk: it lists the segments and frames a whole
//! read lists, reads a number of bytes that follows the frame heads and not
//! the payloads, reports a broken chain, an identifier that does not follow
//! the declared length, a wrong commit claim and a torn tail, and does not
//! report a payload replaced by other bytes of the same length.

use std::io::{self, Cursor, Read, Seek, SeekFrom};

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::forward::{
    ClosingKind, FrameSpan, SegmentSpan, Verification, WalkEnd, WalkError, walk_structure,
};
use purrdf_gts::v2::{
    FrameField, FrameType, Header, Item, ReadCapacity, ReadGraph, SegmentWriter, read,
};

/// A source that counts the bytes read through it.
struct Counting {
    inner: Cursor<Vec<u8>>,
    read: u64,
}

impl Counting {
    fn new(bytes: &[u8]) -> Self {
        Self {
            inner: Cursor::new(bytes.to_vec()),
            read: 0,
        }
    }
}

impl Read for Counting {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.read += count as u64;
        Ok(count)
    }
}

impl Seek for Counting {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.inner.seek(position)
    }
}

type Walked = (
    Vec<(SegmentSpan, Vec<FrameSpan>)>,
    Result<WalkEnd, WalkError>,
    u64,
);

fn walk(bytes: &[u8]) -> Walked {
    let mut source = Counting::new(bytes);
    let mut segments = Vec::new();
    let end = walk_structure(
        &mut source,
        bytes.len() as u64,
        ReadCapacity::default(),
        |segment, frames| segments.push((segment.clone(), frames.to_vec())),
    );
    (segments, end, source.read)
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
        assert_eq!(span.verification, Verification::StructureOnly);
        let listed: Vec<_> = frames
            .iter()
            .map(|frame| (frame.offset, frame.length, frame.frame_type as u64))
            .collect();
        let whole: Vec<_> = whole_read_frames(part)
            .into_iter()
            .map(|(offset, length, kind)| (offset + base, length, kind))
            .collect();
        assert_eq!(listed, whole);
        assert_eq!(frames.last().unwrap().frame_type, FrameType::Commit);
        assert_eq!(frames.last().unwrap().covers, Some(5));
        for frame in &frames[..5] {
            assert_eq!(frame.payload_length, 40_000);
            assert!(frame.payload_offset + frame.payload_length <= frame.offset + frame.length);
        }
        base += part.len() as u64;
    }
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
    let listed: Vec<_> = frames
        .iter()
        .map(|frame| (frame.offset, frame.length, frame.frame_type as u64))
        .collect();
    assert_eq!(listed, whole_read_frames(&bytes));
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

/// A tail cut inside an item is reported as ending inside that item, with the
/// interrupted segment unended. A cut on a frame boundary is not torn and its
/// segment is unsealed.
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
