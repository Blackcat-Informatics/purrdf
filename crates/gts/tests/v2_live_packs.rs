// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Live packs: a pack written from caller members reads back member for member
//! through the whole and forward readers, a pack read at its offset decodes only
//! its own members, and a call the size rule refuses writes nothing.

use std::io::Cursor;
use std::num::{NonZeroU64, NonZeroUsize};

use purrdf_gts::v2::forward::{BlobRecord, Event, Stream, Value, read_frame_at};
use purrdf_gts::v2::{
    FrameType, PackMember, PackWritten, ReadCapacity, ReadGraph, SegmentWriteError, SegmentWriter,
    read,
};

const REGISTRY: NonZeroU64 = NonZeroU64::MIN.saturating_add(2);

fn members() -> [PackMember<'static>; 3] {
    [
        PackMember::Chunk(b"a content unit with no declaration"),
        PackMember::Blob {
            bytes: b"a log record stored as a blob",
            media_type: Some("text/plain"),
        },
        PackMember::Blob {
            bytes: b"a blob without a media label",
            media_type: None,
        },
    ]
}

/// Every verified unit a forward read of `bytes` emits, by digest.
fn forward_units(bytes: &[u8]) -> Vec<([u8; 32], Vec<u8>)> {
    let mut stream = Stream::new(ReadCapacity::default());
    let mut units = Vec::new();
    stream
        .feed(bytes, |event| {
            if let Event::Arrival(_, Value::Blob(BlobRecord::Unit { name, bytes })) = event {
                units.push((name.digest, bytes.to_vec()));
            }
        })
        .unwrap();
    units
}

#[test]
fn a_live_pack_round_trips_through_the_whole_and_forward_readers() {
    let mut writer = SegmentWriter::new_live(Vec::new()).unwrap();
    let batch = members();
    let written: PackWritten = writer
        .add_pack(&batch, NonZeroUsize::new(1 << 20).unwrap())
        .unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();

    let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("a live segment reads as GTS v2");
    };
    // A blob member joins the verified blobs with its label; a chunk member has
    // no declaration and is reported as an unreferenced unit.
    for (digest, member) in written.members.iter().zip(&batch) {
        match *member {
            PackMember::Blob { bytes, media_type } => {
                let blob = graph
                    .blobs
                    .iter()
                    .find(|blob| &blob.name.digest == digest)
                    .expect("each blob member is a verified blob");
                assert_eq!(blob.bytes.as_ref(), bytes);
                assert_eq!(blob.media_type.as_deref(), media_type);
            }
            PackMember::Chunk(_) => {
                assert!(graph.blobs.iter().all(|blob| &blob.name.digest != digest));
                assert!(
                    graph
                        .unreferenced_units
                        .iter()
                        .any(|unit| &unit.digest == digest)
                );
            }
        }
    }
    let units = forward_units(&bytes);
    assert_eq!(written.members.len(), batch.len());
    for (digest, member) in written.members.iter().zip(&batch) {
        let (_, stored) = units
            .iter()
            .find(|(name, _)| name == digest)
            .expect("each member is read back by its unit digest");
        let expected: &[u8] = match *member {
            PackMember::Chunk(bytes) | PackMember::Blob { bytes, .. } => bytes,
        };
        assert_eq!(stored.as_slice(), expected);
    }
}

#[test]
fn a_pack_read_at_its_offset_decodes_only_its_own_members() {
    let mut writer = SegmentWriter::new_live(Vec::new()).unwrap();
    let first = writer
        .add_pack(&members(), NonZeroUsize::new(1 << 20).unwrap())
        .unwrap();
    let second_batch = [PackMember::Chunk(b"a unit only the second pack holds")];
    let second = writer
        .add_pack(&second_batch, NonZeroUsize::new(1 << 20).unwrap())
        .unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();

    let mut source = Cursor::new(&bytes);
    let mut decoded = Vec::new();
    let read = read_frame_at(
        &mut source,
        second.offset,
        REGISTRY,
        ReadCapacity::default(),
        |_, value| {
            if let Value::Blob(BlobRecord::Unit { name, .. }) = value {
                decoded.push(name.digest);
            }
        },
    )
    .unwrap();
    assert_eq!(read.frame_type, FrameType::Pack);
    assert_eq!(decoded, second.members);
    assert!(
        first.members.iter().all(|digest| !decoded.contains(digest)),
        "the second pack's read must not decode the first pack's members"
    );
}

#[test]
fn a_pack_with_no_members_is_refused_and_a_pack_with_one_is_accepted() {
    let mut writer = SegmentWriter::new_live(Vec::new()).unwrap();
    let before = writer.position();
    assert!(matches!(
        writer.add_pack(&[], NonZeroUsize::new(1024).unwrap()),
        Err(SegmentWriteError::EmptyPack)
    ));
    assert_eq!(writer.position(), before, "a refused call writes nothing");
    writer
        .add_pack(
            &[PackMember::Chunk(b"one")],
            NonZeroUsize::new(1024).unwrap(),
        )
        .unwrap();
}

#[test]
fn members_above_the_target_are_refused_and_members_at_it_are_accepted() {
    let batch = members();
    let required: u64 = batch
        .iter()
        .map(|m| match *m {
            PackMember::Chunk(b) | PackMember::Blob { bytes: b, .. } => b.len() as u64,
        })
        .sum();

    let mut writer = SegmentWriter::new_live(Vec::new()).unwrap();
    let before = writer.position();
    let refused = writer.add_pack(
        &batch,
        NonZeroUsize::new(usize::try_from(required - 1).unwrap()).unwrap(),
    );
    assert!(matches!(
        refused,
        Err(SegmentWriteError::PackTooLarge { required: r, target: t })
            if r == required && t == required - 1
    ));
    assert_eq!(writer.position(), before, "a refused call writes nothing");

    writer
        .add_pack(
            &batch,
            NonZeroUsize::new(usize::try_from(required).unwrap()).unwrap(),
        )
        .unwrap();
}

/// The returned extent is the pack frame alone, also when the same call
/// completes a parity span or reaches the live commit cadence and so writes
/// further frames after the pack.
#[test]
fn the_returned_extent_excludes_parity_and_cadence_frames_after_the_pack() {
    let mut writer = SegmentWriter::new_live(Vec::new()).unwrap();
    let large = vec![0x5a_u8; 5 << 20];
    let mut packs = Vec::new();
    let mut trailed = 0;
    for index in 0_u32..201 {
        let small = index.to_le_bytes();
        let member = if index == 7 {
            PackMember::Chunk(&large)
        } else {
            PackMember::Chunk(&small)
        };
        let written = writer
            .add_pack(&[member], NonZeroUsize::new(large.len()).unwrap())
            .unwrap();
        if writer.position() - written.offset > written.length {
            trailed += 1;
        }
        packs.push(written);
    }
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    assert!(
        trailed >= 2,
        "the parity span and the commit cadence must each trail a pack"
    );

    let mut source = Cursor::new(&bytes);
    for written in &packs {
        let read = read_frame_at(
            &mut source,
            written.offset,
            REGISTRY,
            ReadCapacity::default(),
            |_, _| {},
        )
        .unwrap();
        assert_eq!(read.frame_type, FrameType::Pack);
        assert_eq!(read.length, written.length);
    }
}
