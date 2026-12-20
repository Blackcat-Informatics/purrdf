// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::*;

/// The shared recovery charge and location survive adjacent failed items
/// under both a historical segment opener and a current one. A complete
/// nested opener with a different declared offset consumes no decoded credit.
#[test]
fn adjacent_damage_recovers_at_the_same_charge_in_whole_and_forward_reads() {
    use crate::v2::forward::OpenerChange;
    use crate::v2::{RESYNC_MAX_BYTES, ReadGraph};
    use purrdf_lex::cbor::{Value, encode};

    let historical =
        include_bytes!("../../../../tests/fixtures/v2/P7/resync-stream-end-declared.bin");
    let historical = Item::first(historical).unwrap().unwrap().bytes();
    let current = SegmentWriter::new_structural_indexed(Vec::new())
        .unwrap()
        .into_inner();
    let charge = RESYNC_MAX_BYTES as u64;
    for (opener, expected_registry) in [(historical, 1), (&current, crate::v2::REGISTRY_VERSION)] {
        let header = Header::decode(Item::first(opener).unwrap().unwrap()).unwrap();
        let registry = header.registry_version();
        assert_eq!(registry.get(), expected_registry);
        let mut bytes = opener.to_vec();
        let nested = Value::Bytes(rebased_resync_with_registry(0, registry));
        bytes.extend([0, 0x40, 0xf6]);
        bytes.extend(encode(&nested));
        // The last byte string consumes the resync item's first byte,
        // so the ordinary item walk cannot reach the marker.
        bytes.push(0x41);
        let offset = bytes.len();
        bytes.extend(rebased_resync_with_registry(offset as u64, registry));

        let short_end = bytes.len();
        for padding in [0, RESYNC_MAX_BYTES] {
            bytes.resize(short_end + padding, 0);
            for credit in [charge - 1, charge] {
                let mut limits = ReadCapacity::default();
                limits.payload.decoded_bytes_per_read = credit;
                let ReadGraph::Second(whole) = crate::v2::read(&bytes, limits).unwrap() else {
                    panic!("the recovery input is generation 2");
                };
                for width in [1, bytes.len()] {
                    let mut forward = Stream::new(limits);
                    let mut refused = None;
                    let mut resumed = None;
                    let mut observe = |opener: SegmentOpener| {
                        if let Some(resync) = opener.resync {
                            assert!(resumed.replace((opener.offset, resync)).is_none());
                        }
                    };
                    for chunk in bytes.chunks(width) {
                        forward
                            .feed(chunk, |event| match event {
                                Event::SegmentRecoveryRefusal(finding) => {
                                    assert!(refused.replace(finding).is_none());
                                }
                                Event::Opener(opener) => observe(opener),
                                Event::Recovered { .. } | Event::RecoveryCapacity { .. } => {
                                    assert_ne!(padding, 0, "the live listing is still pending");
                                }
                                _ => {}
                            })
                            .unwrap();
                    }
                    let mut cursor = ResultCursor::default();
                    let changes = forward.result_delta(true, &mut cursor, |_| {}).unwrap();
                    for change in changes.openers() {
                        if let OpenerChange::Set(opener) = change {
                            observe(opener);
                        }
                    }
                    for change in changes.iter() {
                        if let PointChange::SegmentRecoveryRefusal(Some(finding)) = change {
                            assert!(refused.replace(finding).is_none());
                        }
                    }
                    let point = cursor.observed_point().unwrap();
                    assert_eq!(point.file_end, whole.end, "registry {registry}");
                    assert_eq!(point.tail, None);
                    if credit == charge {
                        let [recovered] = whole.resynchronizations.as_slice() else {
                            panic!("one recovered opener at the exact credit");
                        };
                        assert_eq!(recovered.offset, offset);
                        let (opener, resync) = resumed.expect("one scanned forward opener");
                        assert_eq!(opener, offset as u64);
                        assert_eq!(resync.declared_offset, offset as u64);
                        assert_eq!(resync.reach, ResyncReach::Scanned);
                        assert_eq!(resync.past, whole.resync_openers[0].past);
                        assert_eq!(point.segment_count, 2);
                        assert!(refused.is_none());
                    } else {
                        let refusal = whole.recovery_refusal.expect("one unit short");
                        assert_eq!((refusal.offset, refusal.requested_total), (offset, charge));
                        let refused = refused.expect("forward recovery also refuses the candidate");
                        assert_eq!((refused.offset, refused.count), (offset as u64, charge));
                        assert_eq!(refused.segment, refusal.segment);
                        assert_eq!(refused.position, refusal.position as u64);
                        assert!(resumed.is_none());
                    }
                }
            }
        }
    }
}
