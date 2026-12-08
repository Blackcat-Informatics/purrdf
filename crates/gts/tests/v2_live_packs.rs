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

const REGISTRY: NonZeroU64 = NonZeroU64::MIN;

fn target(bytes: usize) -> NonZeroUsize {
    NonZeroUsize::new(bytes).unwrap()
}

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

fn member_bytes<'a>(member: &PackMember<'a>) -> &'a [u8] {
    match *member {
        PackMember::Chunk(bytes) | PackMember::Blob { bytes, .. } => bytes,
    }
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
    let written: PackWritten = writer.add_pack(&batch, target(1 << 20)).unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();

    assert!(matches!(
        read(&bytes, ReadCapacity::default()).unwrap(),
        ReadGraph::Second(_)
    ));
    let units = forward_units(&bytes);
    assert_eq!(written.members.len(), batch.len());
    for (digest, member) in written.members.iter().zip(&batch) {
        let (_, stored) = units
            .iter()
            .find(|(name, _)| name == digest)
            .expect("each member is read back by its unit digest");
        assert_eq!(stored.as_slice(), member_bytes(member));
    }
}

#[test]
fn a_pack_read_at_its_offset_decodes_only_its_own_members() {
    let mut writer = SegmentWriter::new_live(Vec::new()).unwrap();
    let first = writer.add_pack(&members(), target(1 << 20)).unwrap();
    let second_batch = [PackMember::Chunk(b"a unit only the second pack holds")];
    let second = writer.add_pack(&second_batch, target(1 << 20)).unwrap();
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
        writer.add_pack(&[], target(1024)),
        Err(SegmentWriteError::EmptyPack)
    ));
    assert_eq!(writer.position(), before, "a refused call writes nothing");
    writer
        .add_pack(&[PackMember::Chunk(b"one")], target(1024))
        .unwrap();
}

#[test]
fn members_above_the_target_are_refused_and_members_at_it_are_accepted() {
    let batch = members();
    let required: u64 = batch.iter().map(|m| member_bytes(m).len() as u64).sum();

    let mut writer = SegmentWriter::new_live(Vec::new()).unwrap();
    let before = writer.position();
    let refused = writer.add_pack(&batch, target(usize::try_from(required - 1).unwrap()));
    assert!(matches!(
        refused,
        Err(SegmentWriteError::PackTooLarge { required: r, target: t })
            if r == required && t == required - 1
    ));
    assert_eq!(writer.position(), before, "a refused call writes nothing");

    writer
        .add_pack(&batch, target(usize::try_from(required).unwrap()))
        .unwrap();
}
