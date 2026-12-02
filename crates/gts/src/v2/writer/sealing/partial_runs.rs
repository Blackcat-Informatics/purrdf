// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{Audience, Buffer, RecipientWriter};
use crate::v2::{
    FrameType, Item, MalformedReason, ReadCapacity, ReadFailure, ReadGraph, ReadLimits,
    SignatureInputs, ValueName,
    forward::{Event, FrameFold, FrameFoldChange, OpaqueReason, ResultCursor, Stream},
    read_with_inputs,
    sealing::{InnerFrame, InnerKind, SealingInputs, SegmentInput, SegmentKey},
};
use purrdf_lex::cbor::head;
use std::io::Write;

const ID: [u8; 32] = [7; 32];
const RAW: [u8; 32] = [83; 32];

#[derive(Clone, Copy)]
enum Record {
    Pack,
    Unopened,
    Unattributed,
    Index { first: u8, count: u8 },
}

fn file(records: &[Record]) -> Vec<u8> {
    let key = SegmentKey::from_bytes(RAW);
    let mut writer = RecipientWriter::new(Vec::new()).unwrap();
    writer
        .add_audience(Audience {
            id: ID,
            key: &key,
            recipients: &[],
            context: b"member-runs",
        })
        .unwrap();
    let mut next_use = 0;
    let mut reserve = || {
        let old = next_use;
        next_use += 1;
        Ok(old)
    };
    let mut packed = vec![0x82, 0x81, 0x83, 1, 0x81, 0x58, 32];
    packed.extend_from_slice(&ValueName::of(b"x").digest);
    packed.extend_from_slice(&[1, 0x41, b'x']);
    for &record in records {
        match record {
            Record::Pack => {
                writer
                    .seal_record(
                        &ID,
                        InnerFrame {
                            kind: InnerKind::Pack,
                            content: &[0x82, 1, 1],
                            payload: &packed,
                        },
                        &mut reserve,
                    )
                    .unwrap();
            }
            Record::Index { first, count } => {
                // One entry in wire order. Its named digest is absent from these packs.
                let mut entries = vec![0x81, 0x83, 0x58, 32];
                entries.extend_from_slice(&[0x33; 32]);
                entries.extend_from_slice(&[1, 0]);
                writer
                    .seal_record(
                        &ID,
                        InnerFrame {
                            kind: InnerKind::Members,
                            content: &[0x82, first, count],
                            payload: &entries,
                        },
                        &mut reserve,
                    )
                    .unwrap();
            }
            Record::Unattributed | Record::Unopened => {
                let ordinal = writer.writer.range.count().get() - 1;
                let mut content = Buffer::default();
                content
                    .write_all(&[
                        0x83,
                        if matches!(record, Record::Unattributed) {
                            0xf6
                        } else {
                            0
                        },
                    ])
                    .unwrap();
                head::write_head(&mut content, head::UNSIGNED, ordinal).unwrap();
                head::write_bytes(&mut content, &[0; 32]).unwrap();
                writer
                    .writer
                    .append(FrameType::Sealed, &[0; 17], |w| w.write_all(&content.0))
                    .unwrap();
            }
        }
    }
    writer.into_inner()
}

fn check(bytes: &[u8], expected: Option<MalformedReason>, member_counts: &[u64]) {
    let keys = SealingInputs::new(&[SegmentInput { id: ID, key: &RAW }], &[]).unwrap();
    let ReadGraph::Second(graph) = read_with_inputs(
        bytes,
        ReadLimits::default(),
        &SignatureInputs::default(),
        Some(&keys),
    )
    .unwrap() else {
        panic!("v2")
    };
    let last = graph.frame_wire.last().unwrap();
    let last_position = last.position as u64;
    let last_offset = last.offset;
    assert_eq!(
        Item::first(&bytes[last_offset..])
            .unwrap()
            .unwrap()
            .bytes()
            .len(),
        bytes.len() - last_offset
    );
    let whole = graph.frame_failures.iter().find_map(|f| match f.failure {
        ReadFailure::Wire(w) if f.offset == last_offset => Some(w.reason),
        _ => None,
    });
    assert_eq!(whole, expected, "whole at {last_position}");
    assert_eq!(
        graph
            .sealed_member_findings
            .iter()
            .map(|f| f.count)
            .collect::<Vec<_>>(),
        member_counts
    );
    for width in [1, 37] {
        let mut forward = Stream::with_inputs(
            ReadCapacity::default(),
            SignatureInputs::default(),
            Some(&keys),
        );
        let mut observed = None;
        for part in bytes.chunks(width) {
            forward
                .feed(part, |event| {
                    if let Event::Fold(fold) = event
                        && fold.position == last_position
                    {
                        observed = Some((fold.state, fold.findings.wire.map(|w| w.reason)));
                    }
                })
                .unwrap();
        }
        forward
            .result_delta(true, &mut ResultCursor::default(), |change| {
                if let FrameFoldChange::Set(fold) = change
                    && fold.position == last_position
                {
                    observed = Some((fold.state, fold.findings.wire.map(|w| w.reason)));
                }
            })
            .unwrap();
        assert_eq!(
            observed,
            Some((
                expected.map_or(FrameFold::Folded, |_| FrameFold::Opaque(
                    OpaqueReason::Malformed
                )),
                expected
            )),
            "forward at {last_position}, fragment width {width}"
        );
    }
}

#[test]
fn private_member_indexes_resolve_neighbour_collisions_and_keep_complete_key_claims() {
    use MalformedReason::{InconsistentCounts, UnorderedOrRepeated};
    use Record::{Index, Pack, Unattributed, Unopened};
    for (records, expected, claims) in [
        (
            &[Pack, Unopened, Index { first: 2, count: 1 }][..],
            Some(UnorderedOrRepeated),
            &[][..],
        ),
        (
            &[Pack, Unopened, Pack, Index { first: 2, count: 1 }][..],
            None,
            &[][..],
        ),
        (
            &[Pack, Unopened, Index { first: 0, count: 1 }][..],
            None,
            &[][..],
        ),
        (
            &[Pack, Unopened, Index { first: 2, count: 0 }][..],
            Some(InconsistentCounts),
            &[][..],
        ),
        (
            &[Pack, Unattributed, Index { first: 0, count: 1 }][..],
            None,
            &[1, 2][..],
        ),
    ] {
        check(&file(records), expected, claims);
    }
    let mut joined = file(&[Pack, Unopened, Pack, Index { first: 2, count: 1 }]);
    joined.extend(file(&[Pack, Index { first: 0, count: 1 }]));
    check(&joined, None, &[2]);
}
