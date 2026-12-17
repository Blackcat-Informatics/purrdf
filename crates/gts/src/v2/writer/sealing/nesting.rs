// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The nesting bound for a sealed frame: the writer refuses an item at depth
//! 1025 and the reader leaves such a frame unchecked.

use super::*;
use crate::v2::sealing::{InnerKind, SealingInputs, SegmentInput, SegmentKey};
use crate::v2::{
    Audience, FrameField, Item, ReadGraph, ReadLimits, SignatureInputs, read_with_inputs,
};
use purrdf_lex::cbor;

const REFUSED: &[u8] =
    include_bytes!("../../../../tests/fixtures/v2/P1/nesting-payload.plain-1025-refused.bin");
const ACCEPTED: &[u8] =
    include_bytes!("../../../../tests/fixtures/v2/P1/nesting-payload.plain-1024-accepted.bin");

/// The content record and decoded payload of the one frame of a vector.
fn record(file: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let start = Item::first(file).unwrap().unwrap().bytes().len();
    let frame = Item::first(&file[start..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let mut payload = frame.field(FrameField::Payload);
    (
        frame.field(FrameField::Content).to_vec(),
        head::read_bytes(&mut payload).unwrap().to_vec(),
    )
}

const ID: [u8; 32] = [0x11; 32];

fn writer(key: &SegmentKey) -> RecipientWriter<'_, Vec<u8>> {
    let mut writer = RecipientWriter::new(Vec::new()).unwrap();
    writer
        .add_audience(Audience {
            id: ID,
            key,
            recipients: &[],
            context: b"nesting",
        })
        .unwrap();
    writer
}

fn key() -> SegmentKey {
    SegmentKey::from_bytes(std::array::from_fn(|index| index as u8))
}

/// P1 section 1.1 and P1-120: a writer refuses an item at depth 1025 in the
/// content record or the payload, and writes one at depth 1024.
#[test]
fn a_sealed_frame_with_an_item_at_depth_1025_is_refused_by_the_writer() {
    let key = key();
    let (content, deep) = record(REFUSED);
    let (_, shallow) = record(ACCEPTED);
    let seal = |content: &[u8], payload: &[u8]| {
        writer(&key).add_sealed(
            &ID,
            InnerFrame {
                kind: InnerKind::Bindings,
                content,
                payload,
            },
            || Ok(0),
        )
    };
    assert!(matches!(
        seal(&content, &deep),
        Err(SealedWriteError::Nesting)
    ));
    seal(&content, &shallow).unwrap();
    // The content record is element 2 of the inner record, so its top item
    // stands at depth 2 and its deepest at 1025 here. The valid bindings
    // content of the neighbour above is sealed.
    let mut deep_content = vec![0x81; 1023];
    deep_content.push(0);
    assert!(matches!(
        seal(&deep_content, &shallow),
        Err(SealedWriteError::Nesting)
    ));
    // One level shallower the depth bound admits it; the content grammar of
    // bindings then refuses it for another reason.
    deep_content.remove(0);
    assert!(!matches!(
        seal(&deep_content, &shallow),
        Err(SealedWriteError::Nesting)
    ));
}

/// P1 section 6.3a, form 2, and P1-117: a sealed frame whose decrypted inner
/// payload holds an item at depth 1025 is left unchecked, opaque with
/// `exceeds_capacity`, with the finding `nesting_depth` at the sealed frame's
/// extent and the count 1025, and the read continues; an inner payload with
/// its deepest item at depth 1024 is read.
#[test]
fn a_sealed_inner_payload_is_measured_after_the_cipher_accepts_it() {
    let key = key();
    // No writer seals an over-deep record: the writer and the sealing step
    // refuse it. The reader's refusal of such a frame is tested by sealing it
    // through the test-only path that skips that check.
    let sealed_state = |file: &[u8]| -> (Vec<u64>, bool) {
        let (content, payload) = record(file);
        let mut writer = writer(&key);
        writer
            .seal_record_by(
                &ID,
                InnerFrame {
                    kind: InnerKind::Bindings,
                    content: &content,
                    payload: &payload,
                },
                || Ok(0),
                |key, address, inner, reserve| {
                    key.seal_frame_beyond_nesting(address, inner, reserve)
                },
            )
            .unwrap();
        let wire = writer.into_inner();
        let raw = std::array::from_fn(|index| index as u8);
        let direct = SealingInputs::new(&[SegmentInput { id: ID, key: &raw }], &[]).unwrap();
        let ReadGraph::Second(graph) = read_with_inputs(
            &wire,
            ReadLimits::default(),
            &SignatureInputs::default(),
            Some(&direct),
        )
        .unwrap() else {
            panic!("a generation two graph")
        };
        let sealed = graph
            .frame_wire
            .iter()
            .position(|wire| wire.frame_type == Some(18))
            .expect("the sealed frame");
        let extent = (
            graph.frame_wire[sealed].offset as u64,
            graph.frame_wire[sealed].length as u64,
        );
        let position = graph.frame_wire[sealed].position;
        let mut encoded = Vec::new();
        graph
            .write_frame_read_result(0, position, &mut encoded)
            .unwrap();
        let frame = cbor::decode_deterministic(&encoded, cbor::Limits::DEFAULT).unwrap();
        let record = frame.as_array().unwrap();
        let unsigned = |value: &cbor::Value| value.as_integer().and_then(|n| u64::try_from(n).ok());
        let optional = |value: &cbor::Value| value.as_array()?.get(1).and_then(unsigned);
        let state = record[5]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| unsigned(value).unwrap())
            .collect();
        let depth = record[10].as_array().unwrap().iter().any(|finding| {
            let fields = finding.as_array().unwrap();
            if unsigned(&fields[0]) != Some(20)
                || optional(&fields[1]) != Some(100)
                || optional(&fields[6]) != Some(1025)
            {
                return false;
            }
            // The finding stands at the sealed frame's whole wire extent.
            assert_eq!(
                (optional(&fields[4]), optional(&fields[5])),
                (Some(extent.0), Some(extent.1))
            );
            true
        });
        (state, depth)
    };
    assert_eq!(sealed_state(REFUSED), (vec![3, 2], true));
    assert_eq!(sealed_state(ACCEPTED), (vec![1], false));
}

/// P8-65 and P8-66: a sealed snapshot needs a registry 3 segment, reads
/// folded and contributes nothing to the graph, and an outer frame that opens
/// is not counted unopened.
#[test]
fn a_sealed_snapshot_reads_folded_and_contributes_nothing() {
    let key = key();
    let pair = [0x82, 1, 0x40];
    let inner = InnerFrame {
        kind: InnerKind::Snapshot,
        content: &[0x80],
        payload: &pair,
    };
    // The registry 2 writer refuses it.
    let mut older = RecipientWriter::open(Vec::new(), 2).unwrap();
    older
        .add_audience(Audience {
            id: ID,
            key: &key,
            recipients: &[],
            context: b"snapshot",
        })
        .unwrap();
    assert!(matches!(
        older.add_sealed(&ID, inner, || Ok(0)),
        Err(SealedWriteError::Registry)
    ));
    // The public constructor opens registry 3, so it writes one.
    let mut writer = RecipientWriter::new(Vec::new()).unwrap();
    writer
        .add_audience(Audience {
            id: ID,
            key: &key,
            recipients: &[],
            context: b"snapshot",
        })
        .unwrap();
    writer.add_sealed(&ID, inner, || Ok(0)).unwrap();
    let wire = writer.into_inner();
    let raw = std::array::from_fn(|index| index as u8);
    let direct = SealingInputs::new(&[SegmentInput { id: ID, key: &raw }], &[]).unwrap();
    let ReadGraph::Second(graph) = read_with_inputs(
        &wire,
        ReadLimits::default(),
        &SignatureInputs::default(),
        Some(&direct),
    )
    .unwrap() else {
        panic!("a generation two graph")
    };
    assert!(
        graph.frame_failures.is_empty(),
        "{:?}",
        graph.frame_failures
    );
    assert_eq!(graph.left_out, 0, "the outer frame is not opaque");
    assert!(graph.opaque_items.is_empty());
    // A forward read folds the outer frame as the whole read does.
    let mut stream = crate::v2::forward::Stream::with_inputs(
        crate::v2::ReadCapacity::default(),
        SignatureInputs::default(),
        Some(&direct),
    );
    let mut folds = Vec::new();
    stream
        .feed(&wire, |event| {
            if let crate::v2::forward::Event::Fold(frame) = event {
                folds.push(frame.state);
            }
        })
        .unwrap();
    let whole: Vec<_> = graph.frame_wire.iter().map(|wire| wire.fold).collect();
    assert_eq!(folds, whole);
    assert!(folds.contains(&crate::v2::forward::FrameFold::Folded));
}
