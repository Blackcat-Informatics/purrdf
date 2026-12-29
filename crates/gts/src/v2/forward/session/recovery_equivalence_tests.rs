// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::*;

/// Only a declared end turns a partial witness into a loss. A malformed
/// witness or a complete opaque one can expose a resync while still live.
#[test]
fn a_later_loss_can_recover_before_and_after_a_projected_opener() {
    use crate::v2::forward::OpenerChange;

    let current = SegmentWriter::new_structural_indexed(Vec::new())
        .unwrap()
        .into_inner();
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"retained", None).unwrap();
    writer.add_commit().unwrap();
    let committed = writer.into_inner();
    // A future registry with an unavailable hash still requires recovery.
    let skipped = vec![0x87, 1, 2, 4, 7, 0x81, 1, 0x81, 1, 0x81, 1];
    for (header, repeated) in [(&current, false), (&current, true), (&skipped, false)] {
        // An unknown kind and a valid offsets item both pass framing
        // without ending the search for a later independent loss.
        for (intervening, prefix) in [
            (&[][..], &[0xff][..]),
            (&[], &[0x58, 0xff]),
            (&[], &[0x41]),
            (&[0x81, 0x18, 99], &[0xff]),
            (&[0x82, 4, 0x80], &[0xff]),
            (current.as_slice(), &[0xff]),
            (committed.as_slice(), &[0xff]),
        ] {
            let mut bytes = header.clone();
            let mut expected = Vec::new();
            if repeated {
                bytes.push(0x41);
                expected.push(bytes.len() as u64);
                bytes.extend(rebased_resync(expected[0]));
            }
            bytes.push(0);
            bytes.extend_from_slice(intervening);
            let offset = bytes.len() as u64;
            bytes.extend_from_slice(prefix);
            let start = bytes.len() as u64;
            bytes.extend(rebased_resync(start));
            expected.push(start);
            let damage = if prefix[0] == 0xff {
                Tail::Undelimitable { offset, length: 1 }
            } else {
                Tail::Torn {
                    offset,
                    length: prefix.len() as u64,
                }
            };
            let crate::v2::ReadGraph::Second(whole) =
                crate::v2::read(&bytes, ReadCapacity::default()).unwrap()
            else {
                panic!()
            };
            assert_eq!(whole.resynchronizations.len(), expected.len());
            for width in [1, bytes.len()] {
                let mut stream = Stream::new(ReadCapacity::default());
                for chunk in bytes.chunks(width) {
                    stream
                        .feed(chunk, |event| {
                            assert!(!matches!(event, Event::Recovered { .. }));
                        })
                        .unwrap();
                }
                let live = &expected[..expected.len() - usize::from(prefix[0] == 0x58)];
                assert_eq!(
                    projected_resync_offsets(&stream, false),
                    live,
                    "{prefix:?} repeated {repeated}"
                );
                let mut cursor = ResultCursor::default();
                let changes = stream.result_delta(true, &mut cursor, |_| {}).unwrap();
                assert!(
                    changes
                        .openers()
                        .any(|change| matches!(change, OpenerChange::Set(opener)
                    if opener.offset == start && opener.preceding_damage == Some(damage))),
                    "{prefix:?} repeated {repeated}"
                );
                let point = cursor.observed_point().unwrap();
                assert_eq!(point.left_out, whole.left_out);
                assert_eq!(
                    point.segment_count,
                    whole.segments_with_extents().count() as u64
                );
                stream.read_failed(7);
                assert_eq!(projected_resync_offsets(&stream, false), live);
                let observed = stream.observe_end(&mut |_| {}).unwrap().point;
                assert_eq!(observed.damage_before_failure, None, "{prefix:?}");
                assert_eq!(stream.context.payload.charged(), 0);
            }
        }
    }
}

/// A later kind under a registry 3 header does not lose framing. Its
/// interior becomes eligible only when the following item fails.
#[test]
fn a_passing_witness_is_scanned_only_for_the_next_loss() {
    let mut bytes = SegmentWriter::new_structural_indexed(Vec::new())
        .unwrap()
        .into_inner();
    bytes.extend([0, 0x82, 0x18, 99, 0x58, 0]);
    let offset = bytes.len();
    let opener = rebased_resync(offset as u64);
    bytes[offset - 1] = u8::try_from(opener.len()).unwrap();
    bytes.extend(opener);
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&bytes, |_| {}).unwrap();
    for loss in [false, true] {
        if loss {
            bytes.push(0xff);
            stream.feed(&[0xff], |_| {}).unwrap();
        }
        let crate::v2::ReadGraph::Second(whole) =
            crate::v2::read(&bytes, ReadCapacity::default()).unwrap()
        else {
            panic!()
        };
        let expected = loss.then_some(offset as u64);
        assert_eq!(
            whole.resynchronizations.first().map(|o| o.offset as u64),
            expected
        );
        assert_eq!(
            projected_resync_offsets(&stream, true),
            Vec::from_iter(expected)
        );
    }
}

/// A scan can reach inside a passing item. Its boundary precedes the
/// later loss that made the candidate eligible.
#[test]
fn recovery_depth_uses_the_item_containing_the_refused_byte() {
    for prior_loss in [false, true] {
        for loss in [0, 0xff] {
            let mut bytes = SegmentWriter::new(Vec::new()).unwrap().into_inner();
            if prior_loss {
                bytes.push(0);
            }
            let boundary = bytes.len();
            bytes.extend([0x82, 0x18, 99, 0x59]);
            let (nested, refused) =
                nested_resync(bytes.len() as u64 + 2, crate::v2::NESTING_LIMIT + 1);
            bytes.extend(u16::try_from(nested.len()).unwrap().to_be_bytes());
            bytes.extend(nested);
            bytes.push(loss);
            let limits = ReadCapacity::default();
            let crate::v2::ReadGraph::Second(whole) = crate::v2::read(&bytes, limits).unwrap()
            else {
                panic!()
            };
            let refusal = whole.item_refusal.unwrap();
            assert_eq!(
                (refusal.offset as u64, refusal.boundary),
                (refused, boundary)
            );
            let mut stream = Stream::new(limits);
            stream.feed(&bytes, |_| {}).unwrap();
            let point = stream.end_point().unwrap();
            assert_eq!(point.segment_end, Some(boundary as u64));
            assert!(
                matches!(point.tail, Some(Tail::NestingDepth { offset, .. }) if offset == refused)
            );
        }
    }
}

/// Reframing can expose a nested suffix inside an earlier byte string.
/// The refused item ends the segment, but a later failed request still
/// identifies the source position.
#[test]
fn a_recovered_suffix_keeps_the_failed_request_position() {
    let mut bytes = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    bytes.extend([0, 0x59]);
    let start = bytes.len() as u64 + 2;
    let opener = rebased_resync(start);
    // The first scan exposes a second candidate inside the next item.
    // Once the suffix hits the limit no further scan may run (P7 §3.1).
    let second = rebased_resync(start + opener.len() as u64 + 2);
    let depth = crate::v2::NESTING_LIMIT;
    let length = u16::try_from(opener.len() + 2 + second.len() + depth + 2).unwrap();
    bytes.extend(length.to_be_bytes());
    bytes.extend(opener);
    bytes.extend([0x58, u8::try_from(second.len()).unwrap()]);
    bytes.extend(second);
    let boundary = bytes.len() as u64;
    bytes.extend(std::iter::repeat_n(0x81, depth));
    let refused = bytes.len() as u64;
    bytes.extend([0, 0]);
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&bytes, |_| {}).unwrap();
    let end = stream.end_point().unwrap();
    assert_eq!(projected_resync_offsets(&stream, true), [start]);
    assert_eq!(end.position, refused + 1);
    assert_eq!(end.segment_end, Some(boundary));
    assert!(matches!(end.tail, Some(Tail::NestingDepth {offset, ..}) if offset == refused));
    stream.read_failed(7);
    let failed = stream.end_point().unwrap();
    let offset = bytes.len() as u64;
    assert_eq!(projected_resync_offsets(&stream, false), [start]);
    assert_eq!(failed.position, offset);
    assert_eq!(failed.tail, Some(Tail::ReadFailed { offset, length: 7 }));
    assert_eq!(failed.damage_before_failure, end.tail);
    assert_eq!(failed.segment_end, end.segment_end);
}

/// An undelivered frame containing the refused depth has no link judgement.
#[test]
fn recovery_depth_excludes_a_frame_containing_the_refused_byte() {
    let build = |place| {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        let (opener, refused) = nested_resync(place, crate::v2::NESTING_LIMIT + 1);
        writer.add_blob(&opener, None).unwrap();
        let mut bytes = writer.into_inner();
        let start = Item::first(&bytes).unwrap().unwrap().bytes().len();
        bytes.insert(start, 0);
        let at = bytes
            .windows(opener.len())
            .position(|w| w == opener)
            .unwrap();
        (bytes, start + 1, at as u64, refused)
    };
    let (_, _, place, _) = build(100);
    let (prefix, start, actual, refused) = build(place);
    assert_eq!(place, actual);
    let limits = ReadCapacity::default();
    // Only a wire failure exposes the candidate. A well-formed
    // offsets item with the wrong lengths preserves its predecessor.
    for (suffix, retained) in [
        (&[0][..], false),
        (&[0xff], false),
        (&[0x82, 4, 0], false),
        (&[0x82, 3, 0], false),
        (&[0x82, 5, 0], false),
        (&[0x82, 4, 0x80], true),
    ] {
        let bytes = [prefix.as_slice(), suffix].concat();
        let crate::v2::ReadGraph::Second(whole) = crate::v2::read(&bytes, limits).unwrap() else {
            panic!()
        };
        assert_eq!(
            whole.item_refusal.map(|r| (r.offset as u64, r.boundary)),
            (!retained).then_some((refused, start))
        );
        let mut stream = Stream::new(limits);
        stream
            .feed(&bytes, |e| assert!(!matches!(e, Event::Frame { .. })))
            .unwrap();
        let mut frames = 0;
        let obs = stream.observe_end(&mut |_| frames += 1).unwrap();
        let through = if retained { bytes.len() } else { start };
        assert_eq!(obs.point.segment_end, Some(through as u64), "{suffix:?}");
        let count = usize::from(retained);
        assert_eq!(
            (whole.frame_wire.len(), frames),
            (count, count),
            "{suffix:?}"
        );
    }
}

/// A surviving witness may refer to the direct frame it heals, even
/// while a later loss could still remove that witness (P1-40c).
#[test]
fn a_held_witness_can_reference_its_healed_predecessor() {
    use purrdf_lex::cbor::{Value, encode};

    let mut writer = SegmentWriter::new_structural_indexed(Vec::new())
        .unwrap()
        .reusing_payloads(crate::v2::PayloadReuse::new(16, 1 << 16))
        .unwrap();
    let blob = core::array::from_fn::<_, 128, _>(|i| u8::try_from(i).unwrap());
    writer.add_blob(&blob, None).unwrap();
    writer.add_blob(&blob, None).unwrap();
    assert_eq!(writer.reuse_counters().unwrap().reused, 1);
    let mut bytes = writer.into_inner();
    let start = Item::first(&bytes).unwrap().unwrap().bytes().len();
    let length = Item::first(&bytes[start..]).unwrap().unwrap().bytes().len();
    bytes[start + length - 2] ^= 1;
    // A wire-valid signature makes the witness long enough to contain
    // a nesting refusal, but keeps the entire loss in the recovery window.
    assert_eq!(bytes.pop(), Some(0x80));
    let signatures = encode(&Value::Array(vec![Value::Array(vec![
        Value::from(2_u8),
        Value::Bytes(vec![0; 32]),
        Value::Bytes(vec![0; 3373]),
    ])]));
    // A malformed signature list fails framing without changing the
    // witness link. Exercise both live admission and terminal replay.
    for (live, trailing_loss) in [(true, false), (false, false), (false, true)] {
        let mut bytes = bytes.clone();
        if live {
            bytes.extend([0x81, 0]);
        } else {
            bytes.insert(start, 0);
            bytes.extend_from_slice(&signatures);
        }
        if trailing_loss {
            bytes.push(0);
        }
        let limits = ReadCapacity::default();
        let crate::v2::ReadGraph::Second(whole) = crate::v2::read(&bytes, limits).unwrap() else {
            panic!()
        };
        let [target, witness] = whole.frame_wire.as_slice() else {
            panic!()
        };
        assert_eq!(target.link, LinkState::Healed);
        assert_eq!(witness.payload, PayloadOutcome::Verified);
        // A direct reader must refuse the witness before publishing a healed
        // predecessor, both during delivery and when replaying the held run.
        let mut direct = Stream::direct_only(limits);
        let result = direct
            .feed(&bytes, |event| {
                assert!(!matches!(event, Event::Frame { .. }));
            })
            .and_then(|()| direct.observe_end(&mut |_| panic!("refused witness settled a frame")));
        assert!(matches!(
            result,
            Err(ReadFailure::DirectOnly {
                reason: crate::v2::forward::DirectOnlyRefusal::Reference(0),
                ..
            })
        ));
        let mut stream = Stream::new(limits);
        stream.feed(&bytes, |_| {}).unwrap();
        let mut frames = Vec::new();
        stream
            .observe_end(&mut |frame| frames.push(frame.checks))
            .unwrap();
        let [target, witness] = frames.as_slice() else {
            panic!()
        };
        assert_eq!(target.link, LinkState::Healed);
        assert_eq!(
            witness.payload,
            PayloadVerdict::Verified,
            "live {live}, trailing loss {trailing_loss}"
        );
    }
}

/// A broken identifier can heal only while its witness survives. Both
/// frames consume decoded credit before scanning the failing witness.
#[test]
fn a_held_witness_pays_for_its_payload_before_recovery_decides_healing() {
    let file = |opener: Vec<u8>, prefix: &[u8]| {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(b"x", None).unwrap();
        writer.add_blob(&opener, None).unwrap();
        let mut bytes = writer.into_inner();
        let start = Item::first(&bytes).unwrap().unwrap().bytes().len();
        let length = Item::first(&bytes[start..]).unwrap().unwrap().bytes().len();
        bytes[start + length - 2] ^= 1;
        assert_eq!(bytes.pop(), Some(0x80));
        bytes.extend([0x81, 0]);
        bytes.splice(start..start, prefix.iter().copied());
        let offset = bytes
            .windows(opener.len())
            .position(|w| w == opener)
            .unwrap();
        (bytes, offset as u64, opener.len() as u64)
    };
    let (_, place, _) = file(rebased_resync(300), &[0]);
    let (bytes, actual, length) = file(rebased_resync(place), &[0]);
    assert_eq!(place, actual);
    let exact = 1 + length + crate::v2::RESYNC_MAX_BYTES as u64;
    for (credit, link) in [(exact - 1, LinkState::Healed), (exact, LinkState::Broken)] {
        let mut limits = ReadCapacity::default();
        limits.payload.decoded_bytes_per_read = credit;
        let crate::v2::ReadGraph::Second(whole) = crate::v2::read(&bytes, limits).unwrap() else {
            panic!()
        };
        let expected = (credit == exact).then_some(place);
        assert_eq!(
            whole.resynchronizations.first().map(|r| r.offset as u64),
            expected
        );
        for width in [1, bytes.len()] {
            let mut stream = Stream::new(limits);
            for chunk in bytes.chunks(width) {
                stream.feed(chunk, |_| {}).unwrap();
            }
            let mut first = None;
            let observed = stream
                .observe_end(&mut |frame| {
                    if frame.segment == 0 && frame.position == 2 {
                        first = Some(frame.checks.link);
                    }
                })
                .unwrap();
            assert_eq!(
                projected_resync_offsets(&stream, true),
                Vec::from_iter(expected)
            );
            assert_eq!(first, Some(link));
            if credit < exact {
                assert_eq!(
                    observed.recovery,
                    Some(RecoveryFinding::Capacity {
                        offset: place,
                        count: exact
                    })
                );
            }
        }
    }

    // A depth stop also removes the witness, without suppressing the
    // preceding frame or delivering a frame arrival.
    let depth = crate::v2::NESTING_LIMIT + 1;
    let offsets = &[0x82, 4, 0x80][..];
    for prefix in [&[][..], &[0], offsets] {
        let (_, place, _) = file(nested_resync(300, depth).0, prefix);
        let (opener, refused) = nested_resync(place, depth);
        let (bytes, actual, _) = file(opener, prefix);
        assert_eq!(place, actual);
        let limits = ReadCapacity::default();
        let crate::v2::ReadGraph::Second(whole) = crate::v2::read(&bytes, limits).unwrap() else {
            panic!()
        };
        assert_eq!(whole.item_refusal.map(|r| r.offset as u64), Some(refused));
        let mut stream = Stream::new(limits);
        stream
            .feed(&bytes, |event| {
                assert!(!matches!(event, Event::Frame { .. }));
            })
            .unwrap();
        let mut links = Vec::new();
        let observed = stream
            .observe_end(&mut |frame| links.push(frame.checks.link))
            .unwrap();
        assert!(
            matches!(observed.point.tail, Some(Tail::NestingDepth { offset, .. }) if offset == refused)
        );
        assert_eq!(
            (whole.frame_wire.first().map(|f| f.link), links),
            (Some(LinkState::Broken), vec![LinkState::Broken])
        );
        if prefix == offsets {
            // The provisional frame displaces the closing index exactly once.
            let changes = stream
                .result_delta(true, &mut ResultCursor::default(), |_| {})
                .unwrap();
            let mut findings = Vec::new();
            for change in changes.iter() {
                match change {
                    PointChange::Storage(entries) => findings.extend(entries.into_iter().flatten()),
                    PointChange::ProjectedStorage {
                        finding: Some(entry),
                        ..
                    } => findings.push(entry),
                    _ => {}
                }
            }
            let [finding] = findings.as_slice() else {
                panic!("{findings:?}")
            };
            assert_eq!(
                finding.offset,
                Item::first(&bytes).unwrap().unwrap().bytes().len() as u64
            );
            assert_eq!(finding.problem, crate::v2::IndexStorageProblem::Misplaced);
        }
        stream.read_failed(7);
        let failed = stream.end_point().unwrap();
        assert_eq!(
            failed.tail,
            Some(Tail::ReadFailed {
                offset: bytes.len() as u64,
                length: 7
            })
        );
        assert_eq!(failed.damage_before_failure, observed.point.tail);
        assert_eq!(failed.segment_end, observed.point.segment_end);

        let request = crate::v2::SourceReadFailure {
            offset: bytes.len() as u64,
            length: 7,
        };
        let signatures = SignatureInputs::default();
        let crate::v2::WholeFileRead::Opened(file) = crate::v2::read_v2_with_failed_source(
            &bytes,
            request,
            crate::v2::ReadLimits::default(),
            &signatures,
            None,
        )
        .unwrap() else {
            panic!()
        };
        let crate::v2::ReadGraph::Second(file) = file.graph else {
            panic!()
        };
        assert_eq!(file.source_read_failure(), Some(request));
        assert_eq!(file.item_refusal, whole.item_refusal);
    }
}

fn nested_resync(start: u64, depth: usize) -> (Vec<u8>, u64) {
    use crate::v2::header::HEADER_CONTEXT;
    use purrdf_lex::cbor::{Limits, Value, decode_deterministic, encode};
    let template = decode_deterministic(&rebased_resync(start), Limits::DEFAULT).unwrap();
    let mut fields = template.into_array().unwrap();
    fields[9] = Value::Array(Vec::new());
    let mut material = encode(&Value::Array(fields[..10].to_vec()));
    material.pop();
    material.extend([0x81, 0x82, 0x18, 99]);
    material.extend(std::iter::repeat_n(0x81, depth - 4));
    let refused = start + material.len() as u64;
    material.push(0);
    let hash = purrdf_hash::blake3::derive_key(HEADER_CONTEXT, &material);
    material[0] = 0x8b;
    let mut bytes = material;
    bytes.extend([0x58, 32]);
    bytes.extend(hash);
    (bytes, refused)
}

/// A byte string is shallow on the ordinary walk. A placed candidate
/// inside it still has its own wire root and stops the scan at depth 1025.
#[test]
fn placed_resync_depth_stops_before_any_later_candidate() {
    use crate::v2::{NESTING_LIMIT, RESYNC_MAX_BYTES, ReadGraph};
    let current = SegmentWriter::new_structural_indexed(Vec::new())
        .unwrap()
        .into_inner();
    for depth in [NESTING_LIMIT, NESTING_LIMIT + 1] {
        for prefix in [
            Vec::new(),
            current.clone(),
            [current.as_slice(), &[0]].concat(),
        ] {
            let mut bytes = prefix;
            let boundary = bytes.len() as u64;
            bytes.extend([0x59, 0, 0]);
            let start = bytes.len();
            let (nested, refused) = nested_resync(start as u64, depth);
            bytes.extend(nested);
            bytes.extend(rebased_resync(bytes.len() as u64));
            let length = u16::try_from(bytes.len() - start).unwrap();
            bytes[start - 2..start].copy_from_slice(&length.to_be_bytes());
            let short = bytes.len();
            for padding in [0, RESYNC_MAX_BYTES] {
                if padding != 0 {
                    // A single byte string fills the live decision window.
                    bytes.push(0x59);
                    bytes.extend(u16::try_from(padding - 3).unwrap().to_be_bytes());
                    bytes.resize(short + padding, 0);
                }
                let signatures = SignatureInputs::default();
                let whole = crate::v2::read_with_file_outcome(
                    &bytes,
                    crate::v2::ReadLimits::default(),
                    &signatures,
                    None,
                )
                .unwrap();
                let tail = (depth > NESTING_LIMIT).then_some(Tail::NestingDepth {
                    offset: refused,
                    boundary,
                    count: depth as u64,
                });
                let mut unopened = Vec::new();
                match whole {
                    crate::v2::WholeFileRead::Unopened(file) => {
                        assert!(boundary == 0 && tail.is_some());
                        file.write(&mut unopened).unwrap();
                    }
                    crate::v2::WholeFileRead::Opened(file) => {
                        let ReadGraph::Second(whole) = file.graph else {
                            panic!()
                        };
                        if tail.is_some() {
                            assert_eq!(whole.item_refusal.map(|r| r.offset as u64), Some(refused));
                            assert_eq!(whole.resynchronizations, []);
                        } else {
                            assert_eq!(whole.resynchronizations[0].offset, start);
                        }
                    }
                }
                for width in [1, bytes.len()] {
                    let mut stream = Stream::new(ReadCapacity::default());
                    let mut openers = Vec::new();
                    for chunk in bytes.chunks(width) {
                        stream
                            .feed(chunk, |event| {
                                if let Event::Recovered { opener, .. } = event {
                                    openers.push(opener);
                                }
                            })
                            .unwrap();
                    }
                    openers.extend(projected_resync_offsets(&stream, true));
                    let mut cursor = ResultCursor::default();
                    stream.result_delta(true, &mut cursor, |_| {}).unwrap();
                    assert_eq!(
                        cursor.observed_point().unwrap().tail,
                        tail,
                        "depth {depth} boundary {boundary} padding {padding}"
                    );
                    if boundary == 0 {
                        let mut encoded = Vec::new();
                        let dispatched = stream
                            .write_dispatch_read_result(
                                true,
                                &bytes,
                                ReadLabellingLimits::default(),
                                |_, _| panic!(),
                                &mut encoded,
                            )
                            .unwrap();
                        assert_eq!(dispatched, tail.is_some());
                        assert!(encoded.ends_with(&unopened), "{encoded:?} vs {unopened:?}");
                    }
                    assert_eq!(
                        openers.first().copied(),
                        tail.is_none().then_some(start as u64)
                    );
                }
            }
        }
    }
}

/// The candidate matcher must stay within two steps per input byte even
/// when every retained item at a declared end has independently lost framing.
#[test]
fn adjacent_losses_bound_observation_marker_work() {
    use crate::v2::header::ResyncMarker;
    let header = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    // The embedded resync claims a different offset. Its presence does
    // not create frame work at any subsequent item boundary.
    let misplaced = purrdf_lex::cbor::encode(&purrdf_lex::cbor::Value::Bytes(rebased_resync(0)));
    let malformed = [0x8b, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0].repeat(50);
    let repeated = [misplaced.as_slice(), &malformed].concat();
    let mut corrupt = rebased_resync(header.len() as u64 + 3);
    *corrupt.last_mut().unwrap() ^= 1;
    let placed = purrdf_lex::cbor::encode(&purrdf_lex::cbor::Value::Bytes(corrupt));
    let invalid = [placed.as_slice(), &malformed].concat();
    let recovered = purrdf_lex::cbor::encode(&purrdf_lex::cbor::Value::Bytes(rebased_resync(
        header.len() as u64 + 2,
    )));
    let wrapped = [recovered.as_slice(), &repeated].concat();
    for passing in [
        wrapped.as_slice(),
        repeated.as_slice(),
        invalid.as_slice(),
        malformed.as_slice(),
        &[][..],
        &[0x82, 4, 0x80],
        &header,
        &misplaced,
        &[0x44, 0x8b, 2, 0x8b, 5],
    ] {
        let mut bytes = header.clone();
        if passing != wrapped {
            bytes.push(0);
        }
        bytes.extend_from_slice(passing);
        bytes.resize(bytes.len() + 1000, 0);
        let mut stream = Stream::new(ReadCapacity::default());
        let before = ResyncMarker::steps();
        for byte in bytes.chunks(1) {
            stream.feed(byte, |_| {}).unwrap();
        }
        let mut cursor = ResultCursor::default();
        stream.result_delta(true, &mut cursor, |_| {}).unwrap();
        let (steps, places, tails) = ResyncMarker::steps();
        let steps = steps - before.0;
        if passing == wrapped {
            assert_eq!((places - before.1, tails - before.2), (2, 1));
        } else if passing.starts_with(&misplaced) || passing == invalid {
            assert!(steps >= ResyncMarker::BYTES.len());
            assert_eq!(places - before.1, 1);
            assert_eq!(tails - before.2, usize::from(passing == invalid));
        }
        assert!(steps <= 2 * bytes.len(), "{passing:?}: {steps} steps");
    }
}

/// The shared recovery charge and location survive adjacent failed items
/// under both an ordinary and a live stream opener. A complete
/// nested opener with a different declared offset consumes no decoded credit.
#[test]
fn adjacent_damage_recovers_at_the_same_charge_in_whole_and_forward_reads() {
    use crate::v2::forward::OpenerChange;
    use crate::v2::{RESYNC_MAX_BYTES, ReadGraph};
    use purrdf_lex::cbor::{Value, encode};

    let charge = RESYNC_MAX_BYTES as u64;
    for open in [SegmentWriter::new, SegmentWriter::new_live] {
        let mut bytes = open(Vec::new()).unwrap().into_inner();
        let nested = Value::Bytes(rebased_resync(0));
        bytes.extend([0, 0x40, 0xf6]);
        bytes.extend(encode(&nested));
        // The last byte string consumes the resync item's first byte,
        // so the ordinary item walk cannot reach the marker.
        bytes.push(0x41);
        let offset = bytes.len();
        bytes.extend(rebased_resync(offset as u64));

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
                    assert_eq!(point.file_end, whole.end);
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
