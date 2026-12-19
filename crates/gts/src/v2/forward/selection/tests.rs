// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_lex::cbor::head;

use super::*;
use crate::v2::forward::{FrameFold, OpaqueReason};
use crate::v2::sealing::{SealingInputs, SegmentInput, SegmentKey};
use crate::v2::{
    Audience, CompositeSigning, Item, PackMember, PrivatePack, RecipientWriter, SegmentWriter,
};

/// The forward capture retains clear occurrences while holding an opening key
/// conveys no substring authority over an opened sealed pack member.
#[test]
fn opening_a_sealed_member_does_not_grant_joined_substring_access() {
    let clear = b"ya";
    let private = b"k";
    let audience = b"collection";
    let mut clear_segment = SegmentWriter::new(Vec::new()).unwrap();
    clear_segment.add_blob(clear, None).unwrap();
    clear_segment.add_commit().unwrap();

    let mut pack_encoder = SegmentWriter::new(Vec::new()).unwrap();
    let pack = pack_encoder
        .add_pack(
            &[PackMember::Blob {
                bytes: private,
                media_type: None,
            }],
            NonZeroUsize::new(private.len()).unwrap(),
        )
        .unwrap();
    let packed = pack_encoder.into_inner();
    let frame = Item::first(&packed[usize::try_from(pack.offset).unwrap()..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let payload = head::read_bytes(&mut frame.field(FrameField::Payload)).unwrap();
    let private_pack = PrivatePack::from_payload(payload).unwrap();
    let id = [0x31; 32];
    let key_bytes = [0x5a; 32];
    let key = SegmentKey::from_bytes(key_bytes);
    let mut writer = RecipientWriter::new(clear_segment.into_inner()).unwrap();
    writer
        .add_audience(Audience {
            id,
            key: &key,
            recipients: &[],
            context: b"joined-substring-eligibility",
        })
        .unwrap();
    let mut uses = 0..;
    writer
        .add_private_packs(&id, &[private_pack], || Ok(uses.next().unwrap()))
        .unwrap();
    writer
        .add_signed_commit_with_mode(&[], CompositeSigning::Deterministic)
        .unwrap();
    let bytes = writer.into_inner();
    let held = SealingInputs::new(
        &[SegmentInput {
            id,
            key: &key_bytes,
        }],
        &[],
    )
    .unwrap();

    let clear_target = SubstringTarget {
        segment: 0,
        position: 0,
        member: None,
        name: ValueName::of(clear),
    };
    let sealed_target = SubstringTarget {
        segment: 1,
        position: 1,
        member: Some(0),
        name: ValueName::of(private),
    };
    // The forward item positions include the opener before the keys and sealed pack.
    let sealed_item = (sealed_target.segment, 2);
    for (sealing, expected_state) in [
        (None, FrameFold::Opaque(OpaqueReason::MissingKey)),
        (Some(&held), FrameFold::Folded),
    ] {
        let (read, sealed_state) = mixed_capture(&bytes, audience, sealing, sealed_item);
        assert_eq!(sealed_state, expected_state);
        assert!(read.occurrences(audience).eq([clear_target]));
        let mut offsets = Vec::new();
        assert_eq!(
            read.search_joined(&[clear_target], audience, clear, |offset| offsets
                .push(offset))
                .unwrap(),
            Some(clear.len() as u128)
        );
        assert_eq!(offsets, [0]);
        assert_eq!(
            read.search_joined(&[clear_target, sealed_target], audience, b"yak", |_| {
                panic!("a sealed occurrence emitted a joined match");
            })
            .unwrap(),
            None
        );
    }
}

fn mixed_capture<'a>(
    bytes: &'a [u8],
    audience: &'a [u8],
    sealing: Option<&SealingInputs>,
    sealed_item: (u64, u64),
) -> (WholeSubstringRead<'a>, FrameFold) {
    let limits = ReadLimits::default();
    let capture = Capture::Substring;
    let mut stream = Stream::with_work(
        limits.second_generation,
        limits.work,
        SignatureInputs::default(),
        sealing,
    );
    stream.omit_legacy_bytes();
    stream.capture_selection(capture);
    let mut selection = SettledSelection::default();
    let mut sealed_state = None;
    let mut observe_frame =
        |frame: FrameFoldResult, replacement, selection: &mut SettledSelection| {
            if (frame.segment, frame.position) == sealed_item {
                assert_eq!(frame.frame_type, Some(FrameType::Sealed as u64));
                sealed_state = Some(frame.state);
            }
            selection.frame(frame, replacement, capture).unwrap();
        };
    for fragment in bytes.chunks(17) {
        stream
            .feed(fragment, |event| match event {
                Event::Opener(opener) => selection.opener(opener).unwrap(),
                Event::Fold(frame) => observe_frame(frame, false, &mut selection),
                Event::FoldReplaced(frame) => observe_frame(frame, true, &mut selection),
                _ => {}
            })
            .unwrap();
    }
    let mut end = |event| match event {
        EndEvent::Opener(opener) => selection.opener(opener).unwrap(),
        EndEvent::Frame(frame) => observe_frame(frame, false, &mut selection),
        EndEvent::Replaced(frame) => observe_frame(frame, true, &mut selection),
        _ => {}
    };
    let mut out = EndOutput::new(&mut end);
    out.capture_selection(capture);
    let point = stream.observe_end_with(&mut out).unwrap().point;
    assert!(point.end);
    assert!(point.tail.is_none());
    assert_eq!(point.position, bytes.len() as u64);
    selection
        .frames
        .sort_unstable_by_key(|frame| (frame.segment, frame.position));
    (
        selection.into_substrings(bytes, limits, audience).unwrap(),
        sealed_state.expect("observed the requested sealed frame"),
    )
}
