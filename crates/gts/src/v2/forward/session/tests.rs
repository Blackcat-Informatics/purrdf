// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

#![cfg(test)]

use super::*;
use crate::v2 as fixture_v2;
#[path = "../../../../tests/support/registry.rs"]
mod registry;
use crate::v2::forward::dictionary::{ResolvedTerm, TermValue};
use crate::v2::forward::result::PointChange;
use crate::v2::forward::rows::{RowValue, TypedRow};
use crate::v2::{ReadLabellingLimits, SegmentWriter};

#[path = "recovery_equivalence_tests.rs"]
mod recovery_equivalence;

#[test]
fn forward_frame_tail_counts_stopped_frames_but_not_an_index_or_parity() {
    let original = include_bytes!("../../../../tests/fixtures/v2/P7/stream-frame-items.bin");
    // The pinned report is for reader registry 1. Rebase the opener and link
    // claims to exercise the same future-registry branch under this reader.
    // Unchanged parity digests are not qualified by the derived control.
    let bytes = registry::future_segment(original);
    let mut stream = Stream::new(ReadCapacity::default());
    let mut cursor = ResultCursor::default();
    let mut settled = Vec::new();
    let mut prior = 0;
    let mut current = None;
    for (end, count) in [
        (114, 1),
        (209, 2),
        (289, 3),
        (384, 4),
        (604, 4),
        (699, 5),
        (794, 6),
        (1501, 6),
    ] {
        stream
            .feed(&bytes[prior..end], |event| {
                if let Event::Fold(frame) = event {
                    settled.push(frame);
                }
            })
            .unwrap();
        let changes = stream.result_delta(false, &mut cursor, |_| {}).unwrap();
        for change in changes.iter() {
            if let PointChange::UncommittedTail { segment, tail } = change {
                assert_eq!(segment, 0);
                current = tail;
            }
        }
        assert_eq!(current, Some(UncommittedFrameTail { position: 1, count }));
        prior = end;
    }
    let changes = stream.result_delta(true, &mut cursor, |_| {}).unwrap();
    assert!(
        !changes
            .iter()
            .any(|change| matches!(change, PointChange::UncommittedTail { .. }))
    );

    for (position, expected) in [
        (
            1,
            "8b010b18678202010181018101808101808187118101810182020181018101820206",
        ),
        (
            3,
            "8b0318d1185082021863018101810180820304808187068101820282021863820203810181018101",
        ),
        (
            6,
            "8b0619025c185f8202020181028101808203058081870d82020c8101820206820219025c8202185f8101",
        ),
    ] {
        let frame = settled
            .iter()
            .find(|frame| frame.position == position)
            .unwrap();
        let mut wire = Vec::new();
        frame.write_read_result(current, &[], &mut wire).unwrap();
        assert_eq!(wire, purrdf_hash::hex::decode(expected).unwrap());
    }
}

#[test]
fn a_forward_tail_is_withdrawn_at_commit_or_settled_at_the_next_opener() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"before the boundary", None).unwrap();
    let first = writer.into_inner();
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"before the boundary", None).unwrap();
    writer.add_commit().unwrap();
    let committed = writer.into_inner();
    let opener = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    let expected = UncommittedFrameTail {
        position: 1,
        count: 1,
    };

    for (next, closed) in [
        (&committed[first.len()..], false),
        (opener.as_slice(), true),
    ] {
        let mut stream = Stream::new(ReadCapacity::default());
        let mut cursor = ResultCursor::default();
        stream.feed(&first, |_| {}).unwrap();
        let before = stream.result_delta(false, &mut cursor, |_| {}).unwrap();
        assert!(before.iter().any(|change| {
            change
                == PointChange::UncommittedTail {
                    segment: 0,
                    tail: Some(expected),
                }
        }));
        let mut settled = None;
        stream
            .feed(next, |event| {
                if let Event::UncommittedTail { segment, tail } = event {
                    settled = Some((segment, tail));
                }
            })
            .unwrap();
        assert_eq!(settled, closed.then_some((0, expected)));
        let after = stream.result_delta(false, &mut cursor, |_| {}).unwrap();
        assert!(after.iter().any(|change| {
            change
                == PointChange::UncommittedTail {
                    segment: 0,
                    tail: None,
                }
        }));
    }
}

#[test]
fn file_end_remains_at_the_commit_through_closing_hints() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"before", None).unwrap();
    writer.add_commit().unwrap();
    let mut bytes = writer.into_inner();
    let committed_end = bytes.len();
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"before", None).unwrap();
    writer.add_commit().unwrap();
    writer.add_blob(b"after", None).unwrap();
    let continued = writer.into_inner();
    bytes.extend_from_slice(&[0x82, 3, 1]);
    let hint_end = bytes.len();
    bytes.extend_from_slice(&[0x98, 2, 3, 1]);
    let malformed_end = bytes.len();
    bytes.extend_from_slice(&continued[committed_end..]);

    let mut cursor = ResultCursor::default();
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&bytes[..committed_end], |_| {}).unwrap();
    assert!(
        stream
            .result_delta(false, &mut cursor, |_| {})
            .unwrap()
            .iter()
            .any(|change| change == PointChange::FileEnd(FileEnd::AtValidCommit))
    );
    stream
        .feed(&bytes[committed_end..hint_end], |_| {})
        .unwrap();
    assert_eq!(stream.point(false).file_end, FileEnd::AtValidCommit);
    stream
        .feed(&bytes[hint_end..malformed_end], |_| {})
        .unwrap();
    let end = stream.end_point().unwrap();
    assert_eq!(end.file_end, FileEnd::AtValidCommit);
    assert_eq!(end.left_out, 1);
    stream.feed(&bytes[malformed_end..], |_| {}).unwrap();
    assert_eq!(stream.point(false).file_end, FileEnd::AtValidCommit);
    assert!(
        stream
            .result_delta(true, &mut cursor, |_| {})
            .unwrap()
            .iter()
            .any(|change| change == PointChange::FileEnd(FileEnd::AfterCommit))
    );

    let mut broken = continued;
    let frame = Item::first(&broken[committed_end..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let identifier = committed_end + frame.start(FrameField::Identifier);
    broken[identifier + 2] ^= 1;
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&broken, |_| {}).unwrap();
    assert!(stream.pending.is_some());
    assert_eq!(stream.point(false).file_end, FileEnd::AfterCommit);
}

#[test]
fn a_complete_malformed_frame_counts_while_recovery_is_undecided() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_commit().unwrap();
    let committed = writer.into_inner();
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_commit().unwrap();
    writer.add_blob(b"later", None).unwrap();
    let mut full = writer.into_inner();
    *full.last_mut().unwrap() = 0;

    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&committed, |_| {}).unwrap();
    assert_eq!(stream.point(false).left_out, 0);
    stream
        .feed(&full[committed.len()..], |event| {
            assert!(!matches!(event, Event::Fold(..)));
        })
        .unwrap();
    let live = stream.point(false);
    assert_eq!(live.left_out, 1);
    assert_eq!(live.file_end, FileEnd::AfterCommit);
    assert_eq!(stream.end_point().unwrap().left_out, 1);
}

#[test]
fn a_pending_frame_counts_as_broken_until_healed() {
    let bytes = include_bytes!("../../../../tests/fixtures/v2/P1/link-healed-effective.bin");
    let opener_end = Item::first(bytes).unwrap().unwrap().bytes().len();
    let pending_end = opener_end
        + Item::first(&bytes[opener_end..])
            .unwrap()
            .unwrap()
            .bytes()
            .len();
    let mut cursor = ResultCursor::default();
    let mut stream = Stream::new(ReadCapacity::default());
    stream
        .feed(&bytes[..pending_end], |event| {
            assert!(!matches!(event, Event::Fold(..)));
        })
        .unwrap();
    let mut temporary = None;
    let pending = stream
        .result_delta(false, &mut cursor, |change| {
            if let FrameFoldChange::Set(frame) = change {
                temporary = Some((
                    frame.segment,
                    frame.position,
                    frame.offset,
                    frame.length,
                    frame.frame_type,
                    frame.checks.link,
                    frame.state,
                ));
            }
        })
        .unwrap();
    assert_eq!(
        temporary,
        Some((
            0,
            1,
            opener_end as u64,
            (pending_end - opener_end) as u64,
            Some(FrameType::Commit as u64),
            LinkState::Broken,
            FrameFold::Opaque(OpaqueReason::ChainBreak)
        ))
    );
    assert!(
        pending
            .iter()
            .any(|change| change == PointChange::LeftOut(1))
    );
    assert_eq!(stream.end_point().unwrap().left_out, 1);
    let mut failed = Stream::new(ReadCapacity::default());
    failed.feed(&bytes[..pending_end], |_| {}).unwrap();
    failed.read_failed(9);
    for end in [false, true] {
        let mut tail_frame = None;
        let ending = failed
            .result_delta(end, &mut ResultCursor::default(), |change| {
                if let FrameFoldChange::Set(frame) = change {
                    tail_frame = Some((frame.position, frame.checks.link));
                }
            })
            .unwrap();
        assert_eq!(tail_frame, Some((1, LinkState::Broken)));
        assert!(ending.iter().any(|change| change
            == PointChange::UncommittedTail {
                segment: 0,
                tail: Some(UncommittedFrameTail {
                    position: 1,
                    count: 1
                }),
            }));
    }
    let mut settled = None;
    stream
        .feed(&bytes[pending_end..], |event| {
            if let Event::Fold(frame) = event
                && frame.position == 1
            {
                settled = Some((
                    frame.offset,
                    frame.length,
                    frame.frame_type,
                    frame.checks.link,
                ));
            }
        })
        .unwrap();
    assert_eq!(
        settled,
        Some((
            opener_end as u64,
            (pending_end - opener_end) as u64,
            Some(FrameType::Commit as u64),
            LinkState::Healed,
        ))
    );
    let mut removed = None;
    let healed = stream
        .result_delta(false, &mut cursor, |change| {
            if let FrameFoldChange::Remove { segment, position } = change {
                removed = Some((segment, position));
            }
        })
        .unwrap();
    assert_eq!(removed, Some((0, 1)));
    assert!(
        healed
            .iter()
            .any(|change| change == PointChange::LeftOut(0))
    );
}

#[test]
fn end_point_includes_a_held_commit_when_the_scan_keeps_the_original_segment() {
    use crate::cose::SigningKeyRef;
    use crate::v2::{Authenticity, HeldKey, SignatureStatus, SignatureUnverified};

    let key = crate::cose::composite::SigningKey::from_bytes(&[7; 64]).unwrap();
    let public = key.verifying_key().to_bytes();
    let key_id = crate::v2::signature::key_identifier(2, &public);
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"before commit", None).unwrap();
    writer
        .add_signed_commit_with_mode(
            &[SigningKeyRef::Composite(&key)],
            crate::v2::CompositeSigning::Deterministic,
        )
        .unwrap();
    let mut bytes = writer.into_inner();
    let opener = Item::first(&bytes).unwrap().unwrap().bytes().len();
    let failed_end = opener
        + Item::first(&bytes[opener..])
            .unwrap()
            .unwrap()
            .bytes()
            .len();
    bytes[failed_end - 1] = 0;
    let mut stream = Stream::with_signatures(
        ReadCapacity::default(),
        SignatureInputs::new(
            vec![key_id],
            vec![HeldKey {
                key_id,
                algorithm: 2,
                public_key: &public,
            }],
        ),
    );
    stream
        .feed(&bytes, |event| {
            assert!(!matches!(event, Event::Frame { .. }));
        })
        .unwrap();
    assert_eq!(stream.end_recovery().unwrap(), None);
    let before = stream.point(false);
    assert_eq!(before.committed_frames, 0);
    assert_eq!(before.authentication.unwrap().authenticated_frames, 0);
    let mut frames = Vec::new();
    let end = stream
        .observe_end(&mut |frame| frames.push(frame))
        .unwrap()
        .point;
    assert_eq!(end.committed_frames, 2);
    assert!(frames[0].findings.wire.is_some());
    assert!(frames[1].checks.commit.is_some_and(|commit| commit.valid));
    let [signature] = frames[1].signatures.as_slice() else {
        panic!("the held commit has one signature");
    };
    assert_eq!(signature.status, SignatureStatus::Valid);
    assert_eq!(signature.key_id, key_id);
    assert_eq!((signature.coverage_first, signature.coverage_end), (0, 2));
    assert!(signature.authenticated);

    let mut untrusted = Stream::new(ReadCapacity::default());
    untrusted.feed(&bytes, |_| {}).unwrap();
    let mut observed = Vec::new();
    untrusted
        .observe_end(&mut |frame| observed.extend(frame.signatures))
        .unwrap();
    let [signature] = observed.as_slice() else {
        panic!("the reader reports the held signature without a key");
    };
    assert_eq!(
        signature.status,
        SignatureStatus::Unverified(SignatureUnverified::KeyNotHeld)
    );
    assert!(!signature.authenticated);

    let authentication = end.authentication.unwrap();
    assert_eq!(end.file_end, FileEnd::AtAuthenticatedCommit);
    assert_eq!(authentication.segment, 0);
    assert_eq!(authentication.authenticated_frames, 2);
    assert_eq!(authentication.authenticity, Authenticity::Authenticated);
    assert_eq!(end.tail, None);
    assert_eq!(stream.point(false), before);
    stream
        .feed(&[0x58, 32, 0], |event| {
            panic!("a held item delivered {event:?}")
        })
        .unwrap();
    let end = stream.end_point().unwrap();
    assert_eq!(end.committed_frames, 2);
    assert_eq!(
        end.tail,
        Some(Tail::Torn {
            offset: bytes.len() as u64,
            length: 3
        })
    );
    assert_eq!(
        stream.context.payload.charged(),
        b"before commit".len() as u64
    );
    stream.read_failed(9);
    let failed = stream.end_point().unwrap();
    assert!(!failed.end);
    assert_eq!(failed.file_end, FileEnd::NotRead);
    assert_eq!(failed.committed_frames, 2);
    assert_eq!(failed.uncommitted_tail, None);
    assert_eq!(
        failed.tail,
        Some(Tail::ReadFailed {
            offset: bytes.len() as u64 + 3,
            length: 9
        })
    );
}

/// The signed commits that follow a complete lost item are verified by the
/// result of each item boundary, and the live credit pays for them there: one
/// unit short of the verifications ends the live read at stage 5 before an
/// event of the lost item or the frames behind it, and the exact credit reads
/// on. An observation of the end then pays for nothing the boundaries paid
/// for, so every repeated observation gives the same result and leaves the
/// live credit as it is. Each verification is charged once however the bytes
/// are chunked, so the boundaries a loss stays pending across do not add to it.
#[test]
fn a_recovery_prefix_is_charged_to_the_live_credit_at_each_boundary_once() {
    use crate::cose::SigningKeyRef;
    use crate::v2::{HeldKey, ReadStop, ReadWork, StageTag};

    let key = crate::cose::composite::SigningKey::from_bytes(&[7; 64]).unwrap();
    let public = key.verifying_key().to_bytes();
    let key_id = crate::v2::signature::key_identifier(2, &public);
    let stream = |credit| {
        Stream::with_work(
            ReadCapacity::default(),
            ReadWork {
                cryptographic_units: credit,
                ..ReadWork::default()
            },
            SignatureInputs::new(
                vec![key_id],
                vec![HeldKey {
                    key_id,
                    algorithm: 2,
                    public_key: &public,
                }],
            ),
            None,
        )
    };
    let schedule = (0..1 << 12)
        .find(|&credit| stream(credit).context.work.admitted().is_ok())
        .unwrap();
    for commits in [1u64, 3] {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(b"before commit", None).unwrap();
        for _ in 0..commits {
            writer
                .add_signed_commit_with_mode(
                    &[SigningKeyRef::Composite(&key)],
                    crate::v2::CompositeSigning::Deterministic,
                )
                .unwrap();
        }
        let mut bytes = writer.into_inner();
        let opener = Item::first(&bytes).unwrap().unwrap().bytes().len();
        let failed_end = opener
            + Item::first(&bytes[opener..])
                .unwrap()
                .unwrap()
                .bytes()
                .len();
        bytes[failed_end - 1] = 0;
        let read = |credit, chunk: usize| {
            let mut stream = stream(credit);
            let mut events = 0;
            let fed = bytes.chunks(chunk).try_for_each(|part| {
                stream.feed(part, |event| {
                    events += usize::from(matches!(event, Event::Frame { .. } | Event::Fold(_)));
                })
            });
            (fed.map(|()| stream), events)
        };
        let total = schedule + commits * 68;
        for chunk in [bytes.len(), 7, 1] {
            let (short, events) = read(total - 1, chunk);
            let Err(ReadFailure::Stopped(stop)) = short else {
                panic!("one unit short of the verifications stops the live read");
            };
            assert_eq!(stop, ReadStop::budget(StageTag::SignatureVerification));
            if commits == 1 {
                assert_eq!(events, 0, "no event of the lost item or those behind it");
            }
            let mut exact = read(total, chunk).0.unwrap();
            assert_eq!(
                exact.context.work.credit().remaining(),
                0,
                "{commits} commits in chunks of {chunk}"
            );
        }
        let exact = read(total, bytes.len()).0.unwrap();
        for _ in 0..2 {
            let end = exact.observe_end(&mut |_| {}).unwrap().point;
            assert_eq!(end.committed_frames, commits + 1);
            assert_eq!(end.file_end, FileEnd::AtAuthenticatedCommit);
        }
    }
}

/// A stream whose key-input schedule stopped delivers no observation and no
/// result without a prior feed, as it accepts no byte: one unit short of the
/// schedule stops every entry point at stage 9, and the exact credit observes.
#[test]
fn a_stopped_key_input_schedule_ends_every_entry_point_of_an_unfed_stream() {
    use crate::v2::{HeldKey, ReadStop, ReadWork, StageTag};

    let public = [3u8; 1984];
    let key_id = crate::v2::signature::key_identifier(2, &public);
    let stream = |credit| {
        Stream::with_work(
            ReadCapacity::default(),
            ReadWork {
                cryptographic_units: credit,
                ..ReadWork::default()
            },
            SignatureInputs::new(
                vec![],
                vec![HeldKey {
                    key_id,
                    algorithm: 2,
                    public_key: &public,
                }],
            ),
            None,
        )
    };
    let schedule = (0..1 << 12)
        .find(|&credit| stream(credit).observe_end(&mut |_| {}).is_ok())
        .unwrap();
    let short = stream(schedule - 1);
    let Err(ReadFailure::Stopped(stop)) = short.observe_end(&mut |_| {}) else {
        panic!("the observation of a stopped schedule is a stop");
    };
    assert_eq!(stop, ReadStop::budget(StageTag::KeyInputValidation));
    let write = |stream: &Stream<'_>| {
        stream.write_dispatch_read_result(
            true,
            &[],
            ReadLabellingLimits::default(),
            |_, _| panic!("no legacy result"),
            &mut Vec::new(),
        )
    };
    assert!(write(&short).is_err());
    assert!(write(&stream(schedule)).is_ok());
}

/// A held frame's signature record is charged at the item boundary that
/// holds it, before the point is delivered, and the observations of it charge
/// nothing more: the stream spends what a whole read of the same bytes spends,
/// whatever the number of observations, and one unit short stops the stream at
/// stage 5 at the boundary, with no item of the held frame delivered.
#[test]
fn a_held_frame_charges_its_signature_record_once_at_its_boundary() {
    use crate::cose::SigningKeyRef;
    use crate::v2::{HeldKey, ReadLimits, ReadStop, ReadWork, StageTag};

    let key = crate::cose::composite::SigningKey::from_bytes(&[7; 64]).unwrap();
    let public = key.verifying_key().to_bytes();
    let key_id = crate::v2::signature::key_identifier(2, &public);
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"before commit", None).unwrap();
    writer
        .add_signed_commit_with_mode(
            &[SigningKeyRef::Composite(&key)],
            crate::v2::CompositeSigning::Deterministic,
        )
        .unwrap();
    let mut bytes = writer.into_inner();
    let mut identifier = None;
    Stream::new(ReadCapacity::default())
        .feed(&bytes, |event| {
            if let Event::Identifier(arrival, id) = event
                && arrival.position == 2
            {
                identifier = Some(id);
            }
        })
        .unwrap();
    let identifier = identifier.expect("the commit has an identifier");
    let at = bytes
        .windows(identifier.len())
        .position(|window| window == identifier)
        .expect("the commit stores its identifier");
    bytes[at] ^= 1;
    let inputs = || {
        SignatureInputs::new(
            vec![key_id],
            vec![HeldKey {
                key_id,
                algorithm: 2,
                public_key: &public,
            }],
        )
    };
    let forward = |credit, observations| {
        let mut stream = Stream::with_work(
            ReadCapacity::default(),
            ReadWork {
                cryptographic_units: credit,
                ..ReadWork::default()
            },
            inputs(),
            None,
        );
        let mut provisional = 0;
        stream.feed(&bytes, |event| {
            provisional += usize::from(matches!(event, Event::Provisional { .. }));
        })?;
        assert_eq!(provisional, 1, "the commit is held");
        for _ in 0..observations {
            stream.observe_end(&mut |_| {})?;
        }
        Ok::<(), ReadFailure>(())
    };
    let whole = (0..1 << 12)
        .find(|&credit| {
            let mut limits = ReadLimits::default();
            limits.work.cryptographic_units = credit;
            crate::v2::read_with_inputs(&bytes, limits, &inputs(), None).is_ok()
        })
        .unwrap();
    for observations in [0, 1, 2] {
        assert!(forward(whole, observations).is_ok(), "{observations}");
        let Err(ReadFailure::Stopped(stop)) = forward(whole - 1, observations) else {
            panic!("one unit short stops the stream");
        };
        assert_eq!(stop, ReadStop::budget(StageTag::SignatureVerification));
    }
    let mut delivered = 0;
    let mut stream = Stream::with_work(
        ReadCapacity::default(),
        ReadWork {
            cryptographic_units: whole - 1,
            ..ReadWork::default()
        },
        inputs(),
        None,
    );
    assert!(
        stream
            .feed(&bytes, |event| delivered +=
                usize::from(matches!(event, Event::Provisional { .. })))
            .is_err()
    );
    assert_eq!(delivered, 0);
}

/// A held frame that a later frame heals is charged once for each subject of
/// its record: the stored identifier at the boundary that holds it and the
/// computed identifier at the boundary that heals it, one verification more
/// than a whole read, which sees only the final identifier.
#[test]
fn a_healed_frame_charges_each_subject_of_its_signature_record_once() {
    use crate::cose::SigningKeyRef;
    use crate::v2::{HeldKey, ReadLimits, ReadWork};

    let key = crate::cose::composite::SigningKey::from_bytes(&[7; 64]).unwrap();
    let public = key.verifying_key().to_bytes();
    let key_id = crate::v2::signature::key_identifier(2, &public);
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"before commit", None).unwrap();
    let signers = [SigningKeyRef::Composite(&key)];
    writer
        .add_signed_commit_with_mode(&signers, crate::v2::CompositeSigning::Deterministic)
        .unwrap();
    writer.add_blob(b"after commit", None).unwrap();
    let mut bytes = writer.into_inner();
    let mut identifier = None;
    Stream::new(ReadCapacity::default())
        .feed(&bytes, |event| {
            if let Event::Identifier(arrival, id) = event
                && arrival.position == 2
            {
                identifier = Some(id);
            }
        })
        .unwrap();
    let identifier = identifier.expect("the commit has an identifier");
    let at = bytes
        .windows(identifier.len())
        .position(|window| window == identifier)
        .expect("the commit stores its identifier");
    bytes[at] ^= 1;
    let inputs = || {
        SignatureInputs::new(
            vec![key_id],
            vec![HeldKey {
                key_id,
                algorithm: 2,
                public_key: &public,
            }],
        )
    };
    let forward = |credit| {
        let mut healed = false;
        let mut stream = Stream::with_work(
            ReadCapacity::default(),
            ReadWork {
                cryptographic_units: credit,
                ..ReadWork::default()
            },
            inputs(),
            None,
        );
        stream.feed(&bytes, |event| {
            healed |= matches!(
                event,
                Event::Frame { position: 2, link, .. } if link.state == LinkState::Healed
            );
        })?;
        stream.observe_end(&mut |_| {})?;
        assert!(healed, "the commit is healed");
        Ok::<(), ReadFailure>(())
    };
    let whole = (0..1 << 12)
        .find(|&credit| {
            let mut limits = ReadLimits::default();
            limits.work.cryptographic_units = credit;
            crate::v2::read_with_inputs(&bytes, limits, &inputs(), None).is_ok()
        })
        .unwrap();
    assert!(forward(whole + 68).is_ok());
    assert!(forward(whole + 67).is_err());

    // A complete loss holds both the pending commit and its healer.
    // One feed across both boundaries must still pay for both subjects.
    let header = Item::first(&bytes).unwrap().unwrap().bytes().len();
    bytes.insert(header, 0);
    for width in [bytes.len(), 1] {
        for credit in [whole + 67, whole + 68] {
            let mut stream = Stream::with_work(
                ReadCapacity::default(),
                ReadWork {
                    cryptographic_units: credit,
                    ..ReadWork::default()
                },
                inputs(),
                None,
            );
            let result = bytes
                .chunks(width)
                .try_for_each(|chunk| stream.feed(chunk, |_| {}));
            if credit == whole + 67 {
                assert!(matches!(result, Err(ReadFailure::Stopped(stop))
                    if stop == crate::v2::ReadStop::budget(crate::v2::StageTag::SignatureVerification)));
            } else {
                result.unwrap();
                assert_eq!(stream.context.work.credit().remaining(), 0);
                let mut healed = false;
                stream
                    .observe_end(&mut |frame| {
                        healed |= frame.position == 3 && frame.checks.link == LinkState::Healed;
                    })
                    .unwrap();
                assert!(healed);
            }
        }
    }
}

/// A frame with a damaged stored identifier is held until the next frame
/// names its computed identifier and heals it. The next frame is decided at the
/// same item boundary, so its signature debit is made before an event of either
/// frame is delivered: one unit short of it stops at stage 5 with no frame event
/// of either, and the exact credit delivers both, the first healed.
#[test]
fn a_boundary_that_heals_a_held_frame_debits_the_next_frame_before_any_event() {
    use crate::cose::SigningKeyRef;
    use crate::v2::{HeldKey, ReadStop, ReadWork, StageTag};

    let key = crate::cose::composite::SigningKey::from_bytes(&[7; 64]).unwrap();
    let public = key.verifying_key().to_bytes();
    let key_id = crate::v2::signature::key_identifier(2, &public);
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"held frame", None).unwrap();
    writer
        .add_signed_commit_with_mode(
            &[SigningKeyRef::Composite(&key)],
            crate::v2::CompositeSigning::Deterministic,
        )
        .unwrap();
    let mut bytes = writer.into_inner();
    let mut identifier = None;
    let mut intact = Stream::new(ReadCapacity::default());
    intact
        .feed(&bytes, |event| {
            if let Event::Identifier(arrival, id) = event
                && arrival.position == 1
            {
                identifier = Some(id);
            }
        })
        .unwrap();
    let identifier = identifier.expect("the first frame has an identifier");
    let at = bytes
        .windows(identifier.len())
        .position(|window| window == identifier)
        .expect("the frame stores its identifier");
    bytes[at] ^= 1;
    let run = |credit| {
        let mut stream = Stream::with_work(
            ReadCapacity::default(),
            ReadWork {
                cryptographic_units: credit,
                ..ReadWork::default()
            },
            SignatureInputs::new(
                vec![key_id],
                vec![HeldKey {
                    key_id,
                    algorithm: 2,
                    public_key: &public,
                }],
            ),
            None,
        );
        let mut frames = Vec::new();
        let fed = stream.feed(&bytes, |event| {
            if let Event::Frame { position, link, .. } = event {
                frames.push((position, link.state));
            }
        });
        (fed, frames)
    };
    let schedule = (0..1 << 12).find(|&credit| run(credit).0.is_ok()).unwrap();
    let (short, frames) = run(schedule - 1);
    let Err(ReadFailure::Stopped(stop)) = short else {
        panic!("one unit short of the verification stops the stream");
    };
    assert_eq!(stop, ReadStop::budget(StageTag::SignatureVerification));
    assert_eq!(frames, []);
    let (exact, frames) = run(schedule);
    exact.unwrap();
    assert_eq!(frames, [(1, LinkState::Healed), (2, LinkState::Linked)]);
}

/// A suppression frame whose stored identifier is damaged is held until the
/// next frame heals it, and the signed commit that heals it authenticates the
/// suppression: the visibility the stream reports is that of the same frames
/// with the identifier intact, however early the boundary decides the commit.
#[test]
fn a_healed_suppression_is_authenticated_by_the_commit_that_heals_it() {
    use crate::cose::SigningKeyRef;
    use crate::v2::{
        HeldKey, Line, RdfFold, ReferenceFold, ResolvedLeaf, Suppression, SuppressionClaim, Term,
    };

    let key = crate::cose::composite::SigningKey::from_bytes(&[7; 64]).unwrap();
    let public = key.verifying_key().to_bytes();
    let key_id = crate::v2::signature::key_identifier(2, &public);
    let mut rdf = RdfFold::default();
    let [subject, predicate, object] =
        ["urn:s", "urn:p", "urn:o"].map(|iri| rdf.intern_term(Term::Iri(iri.into())).unwrap());
    rdf.add_line(Line::Quad([subject, predicate, object], None))
        .unwrap();
    let mut references = ReferenceFold::default();
    references.suppressions.push(SuppressionClaim {
        offset: 0,
        entry: Suppression::Term(ResolvedLeaf::Named(subject)),
    });
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_rdf_with_references(&rdf, &references).unwrap();
    writer
        .add_signed_commit_with_mode(
            &[SigningKeyRef::Composite(&key)],
            crate::v2::CompositeSigning::Deterministic,
        )
        .unwrap();
    let mut bytes = writer.into_inner();
    let read = |bytes: &[u8]| {
        let mut stream = Stream::with_work(
            ReadCapacity::default(),
            ReadWork::default(),
            SignatureInputs::new(
                vec![key_id],
                vec![HeldKey {
                    key_id,
                    algorithm: 2,
                    public_key: &public,
                }],
            ),
            None,
        );
        let mut suppression = None;
        let mut identifiers = Vec::new();
        stream
            .feed(bytes, |event| match event {
                Event::Frame {
                    position,
                    frame_type,
                    ..
                } if frame_type == Some(FrameType::Suppress as u64) => {
                    suppression = Some(position);
                }
                Event::Identifier(arrival, id) => identifiers.push((arrival.position, id)),
                _ => {}
            })
            .unwrap();
        (stream.point(false).visibility, suppression, identifiers)
    };
    let (intact, suppression, identifiers) = read(&bytes);
    assert_eq!(
        intact,
        Visibility::Complete {
            unauthenticated_suppress: 0
        }
    );
    let suppression = suppression.expect("the file has a suppression frame");
    let (_, identifier) = identifiers
        .iter()
        .find(|(position, _)| *position == suppression)
        .expect("the suppression frame has an identifier");
    let at = bytes
        .windows(identifier.len())
        .position(|window| window == identifier)
        .expect("the frame stores its identifier");
    bytes[at] ^= 1;
    assert_eq!(read(&bytes).0, intact);
}

#[test]
fn end_point_replays_the_recovered_suffix_without_advancing_the_live_stream() {
    use crate::v2::forward::SegmentProgressChange;

    let source =
        include_bytes!("../../../../tests/fixtures/v2/P1/resync-order-decision-point.forward.bin");
    let resync_offset = 199;
    let opener = Item::first(source).unwrap().unwrap().bytes();
    let resync = Item::first(&source[resync_offset..])
        .unwrap()
        .unwrap()
        .bytes();
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"after recovery", None).unwrap();
    writer.add_commit().unwrap();
    let suffix = writer.into_inner();

    let mut bytes = opener.to_vec();
    bytes.extend_from_slice(&[0x59, 0xff, 0xff]);
    bytes.resize(resync_offset, 0);
    bytes.extend_from_slice(resync);
    let recovered_locator = bytes.len() as u64;
    bytes.extend_from_slice(&[0x82, 3, 0x1b, 0, 0, 0, 0, 0, 0, 0, 1]);
    bytes.extend_from_slice(&suffix);
    let locator = bytes.len() as u64;
    bytes.extend_from_slice(&[0x82, 3, 0x1b, 0, 0, 0, 0, 0, 0, 0, 1]);

    let mut cursor = ResultCursor::default();
    let mut stream = Stream::new(ReadCapacity::default());
    stream
        .feed(&bytes, |event| {
            assert!(!matches!(
                event,
                Event::Recovered { .. } | Event::Frame { .. }
            ));
        })
        .unwrap();
    let live = stream.point(false);
    let mut folds = Vec::new();
    let end = stream
        .observe_end(&mut |frame| folds.push(frame))
        .unwrap()
        .point;
    assert_eq!(
        folds
            .iter()
            .map(|frame| (frame.segment, frame.position, frame.state))
            .collect::<Vec<_>>(),
        [(2, 1, FrameFold::Folded), (2, 2, FrameFold::NotContent),]
    );
    assert!(end.end);
    assert_eq!(end.position, bytes.len() as u64);
    assert_eq!(end.tail, None);
    assert_eq!(end.committed_frames, 2);
    assert_eq!(end.left_out, 1);
    assert_eq!(stream.point(false), live);
    assert_eq!(stream.context.payload.charged(), 0);
    let mut delivered = Observation {
        point: stream.point(false),
        recovery: None,
        storage: [None; 2],
    };
    let initial = stream.result_delta(false, &mut cursor, |_| {}).unwrap();
    assert_eq!(initial.iter().count(), 12);
    apply_point_changes(&mut delivered, &initial);
    assert_eq!(delivered.point, live);
    assert!(
        stream
            .result_delta(false, &mut cursor, |_| {})
            .unwrap()
            .iter()
            .next()
            .is_none()
    );
    let changed = stream.result_delta(true, &mut cursor, |_| {}).unwrap();
    let projected = changed
        .segments()
        .find_map(|change| match change {
            SegmentProgressChange::Set(progress) if progress.authentication.segment == 2 => {
                Some(progress)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(
        (projected.anchored_frames, projected.committed_frames),
        (2, 2)
    );
    assert_eq!(projected.authentication, end.authentication.unwrap());

    assert!(changed.iter().any(|change| change
        == PointChange::ProjectedStorage {
            offset: recovered_locator,
            finding: Some(StorageFinding {
                item: crate::v2::IndexStorageItem::Locator,
                offset: recovered_locator,
                length: 11,
                position: 1,
                problem: crate::v2::IndexStorageProblem::ClaimMismatch,
            }),
        }));
    apply_point_changes(&mut delivered, &changed);
    assert_eq!(delivered.point, end);
    assert_eq!(
        delivered.storage,
        [
            None,
            Some(StorageFinding {
                item: crate::v2::IndexStorageItem::Locator,
                offset: locator,
                length: 11,
                position: 3,
                problem: crate::v2::IndexStorageProblem::ClaimMismatch,
            }),
        ]
    );
    assert!(matches!(
        delivered.recovery,
        Some(RecoveryFinding::Recovered { opener: 199, .. })
    ));
    assert!(
        stream
            .result_delta(true, &mut cursor, |_| {})
            .unwrap()
            .iter()
            .next()
            .is_none()
    );
    stream
        .feed(&[0], |event| panic!("a partial item delivered {event:?}"))
        .unwrap();
    assert_eq!(stream.point(false).position, end.position + 1);
    assert_eq!(stream.point(false).committed_frames, 0);
    let reopened = stream.result_delta(false, &mut cursor, |_| {}).unwrap();
    assert!(
        reopened
            .segments()
            .any(|change| change == SegmentProgressChange::Remove(2))
    );

    assert!(reopened.iter().any(|change| change
        == PointChange::ProjectedStorage {
            offset: recovered_locator,
            finding: None,
        }));
    apply_point_changes(&mut delivered, &reopened);
    assert_eq!(
        delivered,
        Observation {
            point: stream.point(false),
            recovery: None,
            storage: [None; 2],
        }
    );
}

#[test]
fn closing_hint_behind_an_unresolved_failure_is_projected_without_arrival() {
    let committed_writer = || {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(b"visible", None).unwrap();
        writer.add_commit().unwrap();
        writer
    };
    let writer = committed_writer();
    let mut bytes = writer.into_inner();
    let committed_end = bytes.len();
    bytes.push(0xf6);
    let offset = bytes.len() as u64;
    bytes.extend_from_slice(&[0x82, 3, 0x1b, 0, 0, 0, 0, 0, 0, 0, 1]);

    let mut stream = Stream::new(ReadCapacity::default());
    stream
        .feed(&bytes, |event| {
            assert!(!matches!(event, Event::Storage { .. }));
        })
        .unwrap();
    assert!(stream.complete_loss.is_some());
    assert_eq!(stream.storage_findings(), [None; 2]);

    let mut cursor = ResultCursor::default();
    let expected = PointChange::Storage([
        None,
        Some(StorageFinding {
            item: crate::v2::IndexStorageItem::Locator,
            offset,
            length: 11,
            position: 4,
            problem: crate::v2::IndexStorageProblem::ClaimMismatch,
        }),
    ]);
    assert!(
        stream
            .result_delta(true, &mut cursor, |_| {})
            .unwrap()
            .iter()
            .any(|change| change == expected)
    );
    assert_eq!(stream.storage_findings(), [None; 2]);

    let mut continued = committed_writer();
    continued.add_blob(b"after closing hint", None).unwrap();
    stream
        .feed(&continued.into_inner()[committed_end..], |event| {
            assert!(!matches!(event, Event::Storage { .. } | Event::Arrival(..)));
        })
        .unwrap();
    let changed = stream.result_delta(true, &mut cursor, |_| {}).unwrap();
    assert!(
        changed
            .iter()
            .any(|change| change == PointChange::Storage([None; 2]))
    );
    assert!(changed.iter().any(|change| change
        == PointChange::ProjectedStorage {
            offset,
            finding: Some(StorageFinding {
                item: crate::v2::IndexStorageItem::Locator,
                offset,
                length: 11,
                position: 4,
                problem: crate::v2::IndexStorageProblem::Misplaced,
            }),
        }));
}

fn apply_point_changes(observation: &mut Observation, changes: &PointChanges) {
    for change in changes.iter() {
        match change {
            PointChange::End(value) => observation.point.end = value,
            PointChange::FileEnd(value) => observation.point.file_end = value,
            PointChange::LeftOut(value) => observation.point.left_out = value,
            PointChange::Visibility(value) => observation.point.visibility = value,
            PointChange::Position(value) => observation.point.position = value,
            PointChange::SegmentEnd(value) => observation.point.segment_end = value,
            PointChange::SegmentCount(value) => observation.point.segment_count = value,
            PointChange::DamageBeforeFailure(value) => {
                observation.point.damage_before_failure = value;
            }
            PointChange::CommittedFrames(value) => observation.point.committed_frames = value,
            PointChange::Tail(value) => observation.point.tail = value,
            PointChange::UnprotectedTail(value) => observation.point.unprotected_tail = value,
            PointChange::UncommittedTail { segment, tail } => {
                observation.point.uncommitted_tail = tail.map(|tail| (segment, tail));
            }
            PointChange::Authentication(value) => observation.point.authentication = value,
            PointChange::EndRecovery(value) => observation.recovery = value,
            PointChange::Storage(value) => observation.storage = value,
            PointChange::SegmentRecoveryRefusal(_)
            | PointChange::ProjectedStorage { .. }
            | PointChange::Sealing { .. }
            | PointChange::Profile { .. } => {}
        }
    }
}

#[test]
fn live_point_replaces_a_complete_failed_item_without_delivering_recovery() {
    use crate::v2::forward::OpenerChange;

    let bytes = include_bytes!("../../../../tests/fixtures/v2/P7/resync-stream-end-declared.bin");
    let mut stream = Stream::new(ReadCapacity::default());
    let mut cursor = ResultCursor::default();
    stream.feed(&bytes[..270], |_| {}).unwrap();
    let before = stream.result_delta(false, &mut cursor, |_| {}).unwrap();
    assert!(!before.openers().any(|change| matches!(
        change,
        OpenerChange::Set(opener) if opener.offset == 206
    )));
    stream
        .feed(&bytes[270..271], |event| {
            assert!(!matches!(event, Event::Recovered { .. }));
        })
        .unwrap();
    let charged = stream.context.payload.charged();
    let mut withdrew_frame = false;
    let at_candidate = stream
        .result_delta(false, &mut cursor, |change| {
            withdrew_frame |= matches!(
                change,
                FrameFoldChange::Remove {
                    segment: 0,
                    position: 2,
                }
            );
        })
        .unwrap();
    assert!(withdrew_frame);
    assert!(at_candidate.openers().any(|change| matches!(
        change,
        OpenerChange::Set(opener)
            if (opener.segment, opener.offset, opener.length) == (1, 206, 65)
                && opener.preceding_damage == Some(Tail::Torn { offset: 114, length: 92 })
    )));
    assert_eq!(cursor.observed_point().unwrap().segment_count, 2);
    assert!(!cursor.observed_point().unwrap().end);
    assert_eq!(stream.next_ordinal, 1);
    assert_eq!(stream.context.payload.charged(), charged);

    stream.read_failed(5);
    for end in [false, true] {
        let mut cursor = ResultCursor::default();
        let failed = stream.result_delta(end, &mut cursor, |_| {}).unwrap();
        assert!(failed.openers().any(|change| matches!(
            change,
            OpenerChange::Set(opener)
                if opener.offset == 206
                    && opener.preceding_damage == Some(Tail::Torn { offset: 114, length: 92 })
        )));
        let point = cursor.observed_point().unwrap();
        assert_eq!((point.position, point.segment_count), (271, 2));
        assert_eq!(point.file_end, FileEnd::NotRead);
        assert_eq!(
            point.tail,
            Some(Tail::ReadFailed {
                offset: 271,
                length: 5
            })
        );
        assert!(!point.end);
    }
    assert_eq!(stream.next_ordinal, 1);
    assert_eq!(stream.context.payload.charged(), charged);
}

pub(super) fn rebased_resync(offset: u64) -> Vec<u8> {
    use crate::v2::header::HEADER_CONTEXT;
    use purrdf_lex::cbor::{Limits, Value, decode_deterministic, encode};

    let pinned = include_bytes!("../../../../tests/fixtures/v2/P7/resync-stream-end-declared.bin");
    let template = decode_deterministic(&pinned[206..271], Limits::DEFAULT).unwrap();
    let mut fields = template.into_array().unwrap();
    fields[3] = crate::v2::REGISTRY_VERSION.into();
    fields[7] = offset.into();
    let material = encode(&Value::Array(fields[..10].to_vec()));
    fields[10] = Value::Bytes(purrdf_hash::blake3::derive_key(HEADER_CONTEXT, &material).to_vec());
    encode(&Value::Array(fields))
}

pub(super) fn projected_resync_offsets(stream: &Stream<'_>, end: bool) -> Vec<u64> {
    use crate::v2::forward::OpenerChange;

    stream
        .result_delta(end, &mut ResultCursor::default(), |_| {})
        .unwrap()
        .openers()
        .filter_map(|change| match change {
            OpenerChange::Set(opener)
                if opener
                    .resync
                    .is_some_and(|resync| resync.reach == ResyncReach::Scanned) =>
            {
                Some(opener.offset)
            }
            _ => None,
        })
        .collect()
}

/// A resync opener declares its place in file coordinates. From a stream
/// started at a nonzero origin it passes the place check at its file offset
/// and fails at the offset the same bytes would have from zero.
#[test]
fn a_resync_place_is_checked_in_file_coordinates() {
    let origin = 100_u64;
    let reads = |declared: u64| {
        let mut bytes = vec![0x41];
        bytes.extend(rebased_resync(declared));
        let mut stream = Stream::starting_at(ReadCapacity::default(), origin);
        stream.feed(&bytes, |_| {}).unwrap();
        projected_resync_offsets(&stream, true)
    };
    assert_eq!(reads(origin + 1), [origin + 1]);
    assert_eq!(reads(1), Vec::<u64>::new());
}

#[test]
fn scanned_resync_can_replace_a_foreign_dispatch() {
    let mut bytes = vec![0x41];
    bytes.extend(rebased_resync(1));
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&bytes, |_| {}).unwrap();
    for end in [false, true] {
        assert_eq!(projected_resync_offsets(&stream, end), [1]);
        let mut report = Vec::new();
        assert!(
            !stream
                .write_dispatch_read_result(
                    end,
                    &[],
                    ReadLabellingLimits::default(),
                    |_, _| panic!("a scanned opener is not legacy input"),
                    &mut report,
                )
                .unwrap()
        );
        assert_eq!(report, [0_u8; 0]);
    }
}

#[test]
fn successive_recoveries_use_the_same_retained_suffix() {
    use crate::v2::forward::OpenerChange;

    let append = |bytes: &mut Vec<u8>, head: &[u8]| {
        bytes.extend_from_slice(head);
        let offset = bytes.len() as u64;
        bytes.extend(rebased_resync(offset));
        offset
    };
    let mut bytes = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    // A one-byte byte string consumes the marker's first byte, making a
    // complete non-frame item that fails before the rest of the opener.
    let first = append(&mut bytes, &[0x41]);
    let split = bytes.len();
    let offsets = [first, append(&mut bytes, &[0x41])];
    let mut stream = Stream::new(ReadCapacity::default());
    let mut opened = Vec::new();
    let last = bytes.len() - 1;
    let mut record = |event: Event<'_>| {
        if let Event::Recovered { opener, .. } = event {
            opened.push(opener);
        }
    };
    stream.feed(&bytes[..last], &mut record).unwrap();
    assert_eq!(projected_resync_offsets(&stream, false), offsets[..1]);
    stream.feed(&bytes[last..], &mut record).unwrap();
    assert_eq!(projected_resync_offsets(&stream, false), offsets);
    assert_eq!(projected_resync_offsets(&stream, true), offsets);
    assert_eq!(stream.next_ordinal, 1);

    let mut failed = Stream::new(ReadCapacity::default());
    failed.feed(&bytes, |_| {}).unwrap();
    failed.read_failed(5);
    assert_eq!(projected_resync_offsets(&failed, false), offsets);
    assert_eq!(projected_resync_offsets(&failed, true), offsets);

    stream.feed(&[0; 4096], &mut record).unwrap();
    assert_eq!(opened, offsets);

    bytes.truncate(split);
    // This time the byte string stays incomplete at the end of input.
    let last = append(&mut bytes, &[0x59, 0x01, 0x00]);
    let mut stream = Stream::new(ReadCapacity::default());
    stream
        .feed(&bytes, |event| {
            assert!(!matches!(event, Event::Recovered { .. }));
        })
        .unwrap();
    assert_eq!(projected_resync_offsets(&stream, false), [first]);
    let charged = stream.context.payload.charged();
    let observed = stream.observed;
    let mut cursor = ResultCursor::default();
    let terminal = stream.result_delta(true, &mut cursor, |_| {}).unwrap();
    assert_eq!(cursor.observed_point().unwrap().segment_count, 3);
    let damage = terminal.openers().find_map(|change| match change {
        OpenerChange::Set(opener) if opener.offset == last => opener.preceding_damage,
        _ => None,
    });
    assert_eq!(
        damage,
        Some(Tail::Torn {
            offset: split as u64,
            length: 3
        })
    );
    assert_eq!(stream.context.payload.charged(), charged);
    assert_eq!(stream.observed, observed);
    assert_eq!(stream.next_ordinal, 1);
    stream.read_failed(5);
    assert_eq!(projected_resync_offsets(&stream, true), [first]);
}

#[test]
fn complete_pending_frames_can_recover_when_the_input_stops() {
    let mut bytes = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    bytes.push(0x41);
    let first = bytes.len() as u64;
    bytes.extend(rebased_resync(first));

    // The blob was written under another header. Its payload verifies, but
    // its link fails against the resync opener.
    let blob_frame = |payload: &[u8]| {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(payload, None).unwrap();
        let bytes = writer.into_inner();
        let header = Item::first(&bytes).unwrap().unwrap().bytes().len();
        bytes[header..].to_vec()
    };
    let placeholder = [0xaa; 65];
    let skeleton = blob_frame(&placeholder);
    let inside = skeleton
        .windows(placeholder.len())
        .position(|part| part == placeholder)
        .unwrap();

    // Exercise both a pending frame on the live stream and one in the
    // private replay after the first scanned recovery.
    for (mut bytes, mut offsets) in [(rebased_resync(0), vec![]), (bytes, vec![first])] {
        let last = (bytes.len() + inside) as u64;
        let candidate = rebased_resync(last);
        let frame = blob_frame(&candidate);
        assert_eq!(&frame[inside..inside + candidate.len()], &candidate);
        bytes.extend(frame);
        let mut stream = Stream::new(ReadCapacity::default());
        stream
            .feed(&bytes, |event| {
                assert!(!matches!(event, Event::Recovered { .. }));
            })
            .unwrap();
        assert_eq!(projected_resync_offsets(&stream, false), offsets);
        offsets.push(last);
        assert_eq!(projected_resync_offsets(&stream, true), offsets);

        let position = bytes.len() as u64;
        let charged = stream.context.payload.charged();
        stream.read_failed(5);
        let mut cursor = ResultCursor::default();
        stream.result_delta(false, &mut cursor, |_| {}).unwrap();
        let point = cursor.observed_point().unwrap();
        assert_eq!(projected_resync_offsets(&stream, false), offsets);
        assert_eq!(point.position, position);
        assert_eq!(point.file_end, FileEnd::NotRead);
        assert_eq!(
            point.tail,
            Some(Tail::ReadFailed {
                offset: position,
                length: 5
            })
        );
        assert!(!point.end);
        assert_eq!(stream.context.payload.charged(), charged);
        assert_eq!(stream.next_ordinal, 1);
    }
}

#[test]
fn observing_end_can_find_a_resync_inside_the_incomplete_item_without_delivering_it() {
    use crate::v2::ReadLabellingLimits;
    use crate::v2::forward::{ForwardSegmentReport, SegmentProgressChange};

    let bytes = include_bytes!(
        "../../../../tests/fixtures/v2/P1/resync-incomplete-item-not-counted.ends-at-candidate.bin"
    );
    let mut stream = Stream::new(ReadCapacity {
        items: 3,
        ..ReadCapacity::default()
    });
    let mut first_opener = None;
    let mut frames = Vec::new();
    for chunk in bytes.chunks(19) {
        stream
            .feed(chunk, |event| match event {
                Event::Recovered { .. } => panic!("recovery must not settle during feed"),
                Event::Opener(opener) => first_opener = Some(opener),
                Event::Fold(frame) => frames.push(frame),
                _ => {}
            })
            .unwrap();
    }
    let charged = stream.context.payload.charged();
    let expected = stream.point(false);
    assert!(matches!(
        stream.end_recovery().unwrap(),
        Some(EndRecovery {
            finding: Some(RecoveryFinding::Recovered {
                opener: 199,
                damage: Some(Tail::Torn {
                    offset: 114,
                    length: 85
                }),
                resync: Resynchronization {
                    declared_offset: 199,
                    reach: ResyncReach::Scanned,
                    ..
                },
            }),
            ..
        })
    ));
    let mut live_cursor = ResultCursor::default();
    let live = stream
        .result_delta(false, &mut live_cursor, |_| {})
        .unwrap();
    assert_eq!(live.openers().count(), 0);
    assert_eq!(live_cursor.observed_point().unwrap().segment_count, 1);
    let mut cursor = ResultCursor::default();
    let changes = stream
        .result_delta(true, &mut cursor, |change| {
            if let FrameFoldChange::Set(frame) = change {
                frames.push(frame.try_clone().unwrap());
            }
        })
        .unwrap();
    let [crate::v2::forward::OpenerChange::Set(opener)] = changes.openers().collect::<Vec<_>>()[..]
    else {
        panic!("expected one projected opener");
    };
    assert_eq!(
        (opener.offset, opener.length),
        (199, bytes.len() as u64 - 199)
    );
    assert_eq!(
        opener.preceding_damage,
        Some(Tail::Torn {
            offset: 114,
            length: 85,
        })
    );
    assert_eq!(opener.preceding_segment_end(), Some(114));
    assert!(
        changes
            .iter()
            .any(|change| change == PointChange::SegmentEnd(Some(bytes.len() as u64)))
    );
    let mut encoded = Vec::new();
    opener.write_read_result_fields(&mut encoded).unwrap();
    assert_eq!(&encoded[..6], &[0x85, 2, 2, 0xf4, 1, 0]);
    let [
        SegmentProgressChange::Set(first),
        SegmentProgressChange::Set(second),
    ] = changes.segments().collect::<Vec<_>>()[..]
    else {
        panic!("expected progress for both segments");
    };
    let mut first_report = ForwardSegmentReport::new(first_opener.unwrap(), 114, Some(first));
    first_report.frames = &frames;
    first_report.uncommitted = changes.iter().find_map(|change| match change {
        PointChange::UncommittedTail { segment: 0, tail } => tail,
        _ => None,
    });
    let second_report = ForwardSegmentReport::new(opener, bytes.len() as u64, Some(second));
    encoded.clear();
    assert!(
        stream
            .write_segmented_read_result(
                &cursor,
                &[second_report],
                ReadLabellingLimits::default(),
                &mut encoded,
            )
            .is_err()
    );
    assert_eq!(encoded, [] as [u8; 0]);
    stream
        .write_segmented_read_result(
            &cursor,
            &[first_report, second_report],
            ReadLabellingLimits::default(),
            &mut encoded,
        )
        .unwrap();
    let footer =
        purrdf_hash::hex::decode("8187098101810181018202187282021855810181018201000401").unwrap();
    assert_eq!(&encoded[encoded.len() - footer.len()..], footer);
    assert_eq!(stream.point(false), expected);
    assert_eq!(stream.context.payload.charged(), charged);
    stream
        .feed(&[0], |event| {
            assert!(!matches!(event, Event::Recovered { .. }));
        })
        .unwrap();
    assert_eq!(stream.point(false).position, bytes.len() as u64 + 1);
}

#[test]
fn a_refused_scan_in_the_first_unreadable_opener_belongs_to_segment_zero() {
    let source = include_bytes!(
        "../../../../tests/fixtures/v2/P1/resync-incomplete-item-not-counted.ends-at-candidate.bin"
    );
    // A complete generation 2 opener whose canonical field is a byte string
    // instead of an option. Its bytes contain a resync candidate at 199.
    let mut bytes = vec![0x87, 1, 2, 3, 1, 0x81, 1, 0x81, 1, 0x59, 0, 0];
    let candidate = 199;
    let prefix_len = bytes.len();
    let string_len = u16::try_from(source.len() - prefix_len).unwrap();
    bytes[10..prefix_len].copy_from_slice(&string_len.to_be_bytes());
    bytes.resize(candidate, 0);
    bytes.extend_from_slice(&source[candidate..]);
    let mut capacity = ReadCapacity::default();
    capacity.payload.decoded_bytes_per_read = 4095;
    let mut stream = Stream::new(capacity);
    stream.feed(&bytes, |_| {}).unwrap();
    let expected = SegmentRecoveryRefusal {
        segment: 0,
        position: 0,
        offset: candidate as u64,
        count: 4096,
    };
    let charged = stream.context.payload.charged();
    for end in [false, true] {
        let mut cursor = ResultCursor::default();
        let changes = stream.result_delta(end, &mut cursor, |_| {}).unwrap();
        let [crate::v2::forward::OpenerChange::Set(opener)] =
            changes.openers().collect::<Vec<_>>()[..]
        else {
            panic!("the complete opener defines a segment despite failing grammar");
        };
        assert!(matches!(opener.state, OpenerState::Unreadable(_)));
        assert!(
            changes
                .iter()
                .any(|change| change == PointChange::SegmentRecoveryRefusal(Some(expected)))
        );
    }
    assert_eq!(stream.next_ordinal, 0);
    assert_eq!(stream.context.payload.charged(), charged);
    let mut witness = vec![0x59, 0x10, 0];
    witness.resize(4099, 0);
    let mut settled = None;
    stream
        .feed(&witness, |event| {
            if let Event::SegmentRecoveryRefusal(refusal) = event {
                settled = Some(refusal);
            }
        })
        .unwrap();
    assert_eq!(settled, Some(expected));
    use purrdf_hash::error::ErrorValue;
    let settled = settled.unwrap();
    let fields = purrdf_testkit::error_capture::Capture::read(&settled);
    assert!(matches!(fields.field("count"), ErrorValue::ByteCount(4096)));
    assert!(matches!(fields.field("offset"), ErrorValue::ByteCount(199)));
}

#[test]
fn a_partial_witness_does_not_project_a_capacity_refusal_until_the_read_fails() {
    // The failed opener ends just before the low byte of the candidate's
    // offset. That byte (0x58) starts a new byte string in the unrecovered
    // walk, but the following 129 bytes do not all arrive.
    let candidate = 0x0158;
    let resync = rebased_resync(candidate);
    let offset_byte = resync
        .windows(3)
        .position(|bytes| bytes == [0x19, 0x01, 0x58])
        .unwrap()
        + 2;
    let end = candidate as usize + offset_byte;
    let mut bytes = vec![0x87, 1, 2, 3, 1, 0x81, 1, 0x81, 1, 0x59, 0, 0];
    let prefix_len = bytes.len();
    bytes[10..prefix_len].copy_from_slice(&u16::try_from(end - prefix_len).unwrap().to_be_bytes());
    bytes.resize(candidate as usize, 0);
    bytes.extend(resync);

    let mut capacity = ReadCapacity::default();
    capacity.payload.decoded_bytes_per_read = 4095;
    let mut stream = Stream::new(capacity);
    let has_refusal = |stream: &Stream<'_>, end| {
        stream
            .result_delta(end, &mut ResultCursor::default(), |_| {})
            .unwrap()
            .iter()
            .any(|change| {
                matches!(change, PointChange::SegmentRecoveryRefusal(Some(refusal))
                if refusal.offset == candidate && refusal.count == 4096)
            })
    };
    stream.feed(&bytes[..end], |_| {}).unwrap();
    assert!(!has_refusal(&stream, false));
    stream.feed(&bytes[end..], |_| {}).unwrap();
    let charged = stream.context.payload.charged();
    assert!(!has_refusal(&stream, false));
    assert!(has_refusal(&stream, true));
    stream.read_failed(5);
    assert!(has_refusal(&stream, false));
    assert_eq!(stream.context.payload.charged(), charged);

    capacity.payload.decoded_bytes_per_read += 1;
    let mut stream = Stream::new(capacity);
    stream.feed(&bytes, |_| {}).unwrap();
    assert_eq!(projected_resync_offsets(&stream, false), [candidate]);

    // The extra byte is inside the unrecovered witness but beyond the
    // recovered walk's second item. The two independent ranges must survive.
    let limit_offset = bytes.len() as u64;
    bytes.push(0);
    capacity.items = 2;
    let mut stream = Stream::new(capacity);
    stream.feed(&bytes, |_| {}).unwrap();
    stream.read_failed(5);
    let mut cursor = ResultCursor::default();
    stream.result_delta(false, &mut cursor, |_| {}).unwrap();
    let point = cursor.observed_point().unwrap();
    assert_eq!(point.segment_end, Some(limit_offset));
    assert_eq!(
        point.damage_before_failure,
        Some(Tail::ItemCount {
            offset: limit_offset,
            length: 1,
            count: 3,
        })
    );
    assert_eq!(
        point.tail,
        Some(Tail::ReadFailed {
            offset: limit_offset + 1,
            length: 5,
        })
    );
}

#[test]
fn observing_end_uses_the_held_witness_bytes_without_committing_the_scan() {
    let bytes =
        include_bytes!("../../../../tests/fixtures/v2/P1/resync-order-held-after-g.whole.bin");
    let end = 114 + Item::first(&bytes[114..]).unwrap().unwrap().bytes().len();
    let mut suffix = Vec::new();
    while bytes.len() + suffix.len() < end + crate::v2::RESYNC_MAX_BYTES {
        suffix.extend_from_slice(&[0x82, 3, 1]);
    }
    for (limit, accepted) in [(4114, true), (4113, false)] {
        let mut capacity = ReadCapacity::default();
        capacity.payload.decoded_bytes_per_read = limit;
        let mut stream = Stream::new(capacity);
        stream
            .feed(bytes, |event| {
                assert!(!matches!(event, Event::Recovered { .. }));
            })
            .unwrap();
        let first = stream.end_recovery().unwrap();
        assert_eq!(first, stream.end_recovery().unwrap());
        if accepted {
            assert!(matches!(
                first,
                Some(EndRecovery {
                    finding: Some(RecoveryFinding::Recovered { opener: 370, .. }),
                    ..
                })
            ));
        } else {
            assert_eq!(
                first,
                Some(EndRecovery {
                    finding: Some(RecoveryFinding::Capacity {
                        offset: 370,
                        count: 4114
                    }),
                    projection: None
                })
            );
        }
        assert_eq!(stream.context.payload.charged(), 18);
        assert!(!stream.context.payload.total_refused());
        let changes = stream
            .result_delta(true, &mut ResultCursor::default(), |_| {})
            .unwrap();
        let placed = changes.iter().find_map(|change| match change {
            PointChange::SegmentRecoveryRefusal(refusal) => refusal,
            _ => None,
        });
        assert_eq!(
            placed.map(|f| (f.segment, f.position, f.offset, f.count)),
            (!accepted).then_some((0, 2, 370, 4114)),
        );
        let mut recovered = None;
        let mut settled = None;
        stream
            .feed(&suffix, |event| match event {
                Event::Recovered { opener, .. } => recovered = Some((opener, true)),
                Event::RecoveryCapacity { offset, .. } => recovered = Some((offset, false)),
                Event::SegmentRecoveryRefusal(refusal) => settled = Some(refusal),
                _ => {}
            })
            .unwrap();
        assert_eq!(settled, placed);
        assert_eq!(recovered, Some((370, accepted)));
    }
}

#[test]
fn oversized_held_witness_recovers_at_the_byte_that_loses_framing() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"failed", None).unwrap();
    let mut bytes = writer.into_inner();
    let end = bytes.len();
    bytes[end - 1] = 0;
    // One definite chunk in an indefinite byte string. The next array
    // head both violates the chunk grammar and starts the resync mark.
    bytes.extend_from_slice(&[0x5f, 0x59, 0x20, 0]);
    bytes.resize(bytes.len() + 8192, 0);
    let offset = bytes.len();
    let mut resync = crate::v2::header::ResyncMarker::BYTES.to_vec();
    resync.extend_from_slice(&[1, 1, 0x81, 1, 0x81, 1, 0x19]);
    resync.extend_from_slice(&u16::try_from(offset).unwrap().to_be_bytes());
    resync.extend_from_slice(&[0x82, 2, 0x58, 32]);
    resync.extend_from_slice(&crate::v2::rdf::unit_digest(&bytes));
    resync.extend_from_slice(&[0x80, 0x58, 32]);
    let digest_start = resync.len();
    resync.resize(digest_start + DIGEST_LENGTH, 0);
    let opener = Item::first(&resync).unwrap().unwrap();
    let identifier = Header::decode_resync(opener).unwrap().identifier().unwrap();
    resync[digest_start..].copy_from_slice(&identifier);
    bytes.extend_from_slice(&resync);

    let mut limits = ReadCapacity::default();
    limits.payload.stored_bytes_per_frame = 64;
    let mut stream = Stream::new(limits);
    for chunk in bytes[..offset].chunks(37) {
        stream
            .feed(chunk, |event| {
                assert!(!matches!(event, Event::Frame { .. }));
            })
            .unwrap();
    }
    let mut delivered = 0;
    stream
        .feed(&bytes[offset..=offset], |event| {
            if matches!(event, Event::Frame { .. }) {
                delivered += 1;
            }
            assert!(!matches!(event, Event::Recovered { .. }));
        })
        .unwrap();
    assert_eq!(delivered, 1);
    assert_eq!(
        stream.point(false).tail,
        Some(Tail::Undelimitable {
            offset: end as u64,
            length: (offset + 1 - end) as u64
        })
    );
    assert_eq!(stream.point(false).segment_end, Some(end as u64));
    let mut recovered = None;
    let mut past = None;
    for chunk in bytes[offset + 1..].chunks(17) {
        stream
            .feed(chunk, |event| match event {
                Event::Recovered {
                    damaged_start,
                    opener,
                } => recovered = Some((damaged_start, opener)),
                Event::Opener(
                    opener @ SegmentOpener {
                        resync: Some(resync),
                        ..
                    },
                ) => {
                    // The resync head caused the failure but is not part of
                    // the proper prefix that precedes the recovered opener.
                    assert_eq!(opener.preceding_segment_end(), Some(end as u64));
                    past = Some(resync.past);
                }
                _ => {}
            })
            .unwrap();
    }
    assert_eq!(recovered, Some((end as u64, offset as u64)));
    assert_eq!(past, Some(ResyncPast::Matches));
    assert_eq!(stream.point(false).tail, None);
    assert_eq!(stream.point(false).segment_end, Some(bytes.len() as u64));
}

#[test]
fn oversized_held_witness_keeps_its_extent_without_replaying_its_body() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"failed", None).unwrap();
    writer
        .add_blob(&vec![0; crate::v2::RESYNC_MAX_BYTES + 4096], None)
        .unwrap();
    writer.add_commit().unwrap();
    let mut bytes = writer.into_inner();
    let opener = Item::first(&bytes).unwrap().unwrap().bytes().len();
    let failed_end = opener
        + Item::first(&bytes[opener..])
            .unwrap()
            .unwrap()
            .bytes()
            .len();
    bytes[failed_end - 1] = 0;
    let witness_end = failed_end
        + Item::first(&bytes[failed_end..])
            .unwrap()
            .unwrap()
            .bytes()
            .len();
    for chunk in [31, bytes.len()] {
        let mut limits = ReadCapacity::default();
        limits.payload.stored_bytes_per_frame = 64;
        let mut stream = Stream::new(limits);
        for part in bytes[..witness_end - 1].chunks(chunk) {
            stream
                .feed(part, |event| assert!(!matches!(event, Event::Frame { .. })))
                .unwrap();
        }
        assert!(stream.input.prefix.whole().is_none());
        assert_eq!(stream.point(false).position, (witness_end - 1) as u64);
        let mut links = Vec::new();
        stream
            .feed(&bytes[witness_end - 1..], |event| {
                if let Event::Frame { link, .. } = event {
                    links.push(link.state);
                }
            })
            .unwrap();
        assert_eq!(links, [LinkState::Linked; 3]);
        assert_eq!(stream.point(false).committed_frames, 3);
        assert_eq!(
            stream.segment.as_ref().unwrap().spans.position(),
            bytes.len() as u64
        );
        assert_eq!(stream.context.payload.charged(), 6);
    }
}

#[test]
fn a_recovery_run_with_an_unretained_witness_does_not_charge_candidates() {
    let source =
        include_bytes!("../../../../tests/fixtures/v2/P1/resync-order-decision-point.forward.bin");
    let offset = 199;
    let resync = Item::first(&source[offset..]).unwrap().unwrap().bytes();
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer
        .add_blob(&vec![0; crate::v2::RESYNC_MAX_BYTES + 4096], None)
        .unwrap();
    let original = writer.into_inner();
    let opener = Item::first(&original).unwrap().unwrap().bytes();
    let mut bytes = opener.to_vec();
    let length = u8::try_from(offset + resync.len() - bytes.len() - 2).unwrap();
    bytes.extend_from_slice(&[0x58, length]);
    bytes.resize(offset, 0);
    bytes.extend_from_slice(resync);
    bytes.extend_from_slice(&original[opener.len()..]);

    let mut limits = ReadCapacity::default();
    limits.payload.stored_bytes_per_frame = 64;
    let mut stream = Stream::new(limits);
    let mut opaque = false;
    for chunk in bytes.chunks(127) {
        stream
            .feed(chunk, |event| match event {
                Event::Recovered { .. }
                | Event::RecoveryCapacity { .. }
                | Event::SegmentRecoveryRefusal(_) => {
                    panic!("the witness cannot be replayed")
                }
                Event::Opaque { .. } => opaque = true,
                _ => {}
            })
            .unwrap();
    }
    assert!(opaque);
    assert_eq!(stream.context.payload.charged(), 0);
    assert_eq!(
        stream.segment.as_ref().unwrap().spans.position(),
        bytes.len() as u64
    );
}

#[test]
fn a_partial_witness_over_the_bound_projects_the_last_boundary_for_an_open_stream() {
    fn recovery(stream: &Stream<'_>, end: bool) -> Option<RecoveryFinding> {
        let mut cursor = ResultCursor::default();
        let changes = stream.result_delta(end, &mut cursor, |_| {}).unwrap();
        let finding = changes.iter().find_map(|change| match change {
            PointChange::EndRecovery(finding) => finding,
            _ => None,
        });
        assert_eq!(
            cursor.observed_point().unwrap().position,
            stream.point(false).position
        );
        finding
    }

    let candidate = rebased_resync(2);
    let mut bytes = vec![0x58, u8::try_from(candidate.len()).unwrap()];
    bytes.extend(candidate);
    let limit = 64 + crate::v2::RESYNC_MAX_BYTES;
    let mut witness = vec![0x59, 0x50, 0];
    witness.resize(limit + 1, 0);
    for credit in [4095, 4096] {
        let mut capacity = ReadCapacity::default();
        capacity.payload.stored_bytes_per_frame = 64;
        capacity.payload.decoded_bytes_per_read = credit;
        for chunk_size in [37, limit] {
            let mut stream = Stream::new(capacity);
            let mut record = |event: Event<'_>| {
                assert!(!matches!(
                    event,
                    Event::Recovered { .. } | Event::RecoveryCapacity { .. }
                ));
            };
            stream.feed(&bytes, &mut record).unwrap();
            let expected = recovery(&stream, false);
            assert!(match expected {
                Some(RecoveryFinding::Capacity {
                    offset: 2,
                    count: 4096,
                }) => credit == 4095,
                Some(RecoveryFinding::Recovered { opener: 2, .. }) => credit == 4096,
                _ => false,
            });
            for chunk in witness[..limit].chunks(chunk_size) {
                stream.feed(chunk, &mut record).unwrap();
            }
            assert_eq!(recovery(&stream, true), expected);
            stream.feed(&witness[limit..], &mut record).unwrap();
            assert_eq!(recovery(&stream, false), expected);
            assert_eq!(recovery(&stream, true), None);
            assert_eq!(recovery(&stream, false), expected);
            stream.read_failed(7);
            assert_eq!(recovery(&stream, false), None);
            assert_eq!(stream.context.payload.charged(), 0);
            assert!(!stream.context.payload.total_refused());
        }
    }
}

#[test]
fn replay_projects_its_own_boundary_when_its_partial_witness_is_longer() {
    // The outer byte string holds two resync openers. The second is inside a
    // failed item of the recovered walk, whose witness starts three bytes earlier.
    let first = rebased_resync(2);
    let second_offset = 4 + first.len() as u64;
    let second = rebased_resync(second_offset);
    let mut bytes = vec![0x58, 0];
    bytes.extend(first);
    bytes.extend([0x58, u8::try_from(second.len()).unwrap()]);
    bytes.extend(second);
    bytes.extend([0x59, 0x50, 0]);
    bytes[1] = u8::try_from(bytes.len() - 2).unwrap();
    let outer_end = bytes.len();
    bytes.extend([0x59, 0x50, 0]);
    bytes.resize(outer_end + crate::v2::RESYNC_MAX_BYTES + 64, 0);
    let mut capacity = ReadCapacity::default();
    capacity.payload.stored_bytes_per_frame = 64;
    let mut stream = Stream::new(capacity);
    stream
        .feed(&bytes, |event| {
            assert!(!matches!(event, Event::Recovered { .. }));
        })
        .unwrap();
    assert_eq!(projected_resync_offsets(&stream, false), [2, second_offset]);
    assert_eq!(projected_resync_offsets(&stream, true), [2]);
    assert_eq!(stream.context.payload.charged(), 0);
}

#[test]
fn complete_non_frame_failures_can_hold_a_resync_opener() {
    let source =
        include_bytes!("../../../../tests/fixtures/v2/P1/resync-order-decision-point.forward.bin");
    let opener = Item::first(source).unwrap().unwrap().bytes();
    let offset = 199;
    let resync = Item::first(&source[offset..]).unwrap().unwrap().bytes();
    let prefixes: [&[u8]; 3] = [&[], &[0x82, 4], &[0x87, 1, 2, 3, 1, 0x81, 1, 0x81, 1]];
    for prefix in prefixes {
        let mut bytes = opener.to_vec();
        bytes.extend_from_slice(prefix);
        let length = u8::try_from(offset + resync.len() - bytes.len() - 2).unwrap();
        bytes.extend_from_slice(&[0x58, length]);
        bytes.resize(offset, 0);
        bytes.extend_from_slice(resync);
        let decision = bytes.len() + crate::v2::RESYNC_MAX_BYTES;
        while bytes.len() < decision {
            bytes.extend_from_slice(&[0x82, 3, 1]);
        }
        let mut stream = Stream::new(ReadCapacity::default());
        stream
            .feed(&bytes[..decision - 1], |event| {
                assert!(!matches!(
                    event,
                    Event::Recovered { .. }
                        | Event::Opaque { .. }
                        | Event::Opener(SegmentOpener {
                            state: OpenerState::Unreadable(_),
                            ..
                        })
                ));
            })
            .unwrap();
        let mut recovered = Vec::new();
        stream
            .feed(&bytes[decision - 1..], |event| {
                if let Event::Recovered { opener, .. } = event {
                    recovered.push(opener);
                }
            })
            .unwrap();
        assert_eq!(recovered, [offset as u64]);
    }
}

#[test]
fn unreadable_opener_is_retained_without_inheriting_the_previous_segment() {
    let opener = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    let mut bytes = opener.clone();
    let unreadable = bytes.len() as u64;
    bytes.extend_from_slice(&[0x87, 1, 2, 3, 1, 0x81, 1, 0x81, 1, 0]);
    let decision = bytes.len() + crate::v2::RESYNC_MAX_BYTES;
    let mut hints = 0;
    while bytes.len() < decision {
        bytes.extend_from_slice(&[0x82, 3, 1]);
        hints += 1;
    }
    bytes.extend_from_slice(&opener);
    let mut stream = Stream::new(ReadCapacity::default());
    let mut ordinals = Vec::new();
    stream
        .feed(&bytes, |event| {
            if let Event::Opener(opener) = event {
                let readable = matches!(opener.state, OpenerState::Readable { .. });
                if !readable {
                    assert_eq!(opener.offset, unreadable);
                    assert!(matches!(opener.state, OpenerState::Unreadable(_)));
                    assert_eq!(opener.unchecked_profile(), None);
                }
                ordinals.push((opener.segment, readable));
            }
        })
        .unwrap();
    assert_eq!(ordinals, [(0, true), (1, false), (2, true)]);
    assert_eq!(stream.point(false).left_out, hints);

    let mut unsupported = opener.clone();
    unsupported[2] = 3;
    unsupported.extend_from_slice(&opener);
    let end = opener.len() + crate::v2::RESYNC_MAX_BYTES;
    unsupported.resize(end, 0);
    let mut oversized = vec![
        0x87, 1, 3, 2, 2, 0x81, 1, 0x81, 1, 0x82, 2, 0x82, 0x59, 0x20, 0,
    ];
    oversized.resize(oversized.len() + 8_192, 0);
    oversized.push(1);
    let mut limits = ReadCapacity::default();
    limits.payload.stored_bytes_per_frame = 128;
    for bytes in [&unsupported, &oversized] {
        for width in [1, bytes.len()] {
            let mut stream = Stream::new(limits);
            let result = bytes.chunks(width).try_for_each(|part| {
                stream.feed(part, |event| {
                    panic!("unsupported generation delivered {event:?}")
                })
            });
            assert!(matches!(
                result,
                Err(ReadFailure::Generation(Generation::Unsupported(3)))
            ));
            assert!(matches!(
                stream.feed(&opener, |_| {}),
                Err(ReadFailure::ForwardStopped)
            ));
            let mut cursor = ResultCursor::default();
            assert!(matches!(
                stream.result_delta(false, &mut cursor, |_| {}),
                Err(ReadFailure::ForwardStopped)
            ));
        }
    }
}

#[test]
fn forward_recovery_delivers_a_broken_frame_only_if_it_survives_the_scan() {
    let originals: [&[u8]; 2] = [
        include_bytes!("../../../../tests/fixtures/v2/P1/resync-order-decision-point.forward.bin"),
        include_bytes!(
            "../../../../tests/fixtures/v2/P1/resync-heal-no-witness-past-region.forward.bin"
        ),
    ];
    for original in originals {
        let mut bytes = original.to_vec();
        let mut start = 0;
        for _ in 0..2 {
            start += Item::first(&bytes[start..]).unwrap().unwrap().bytes().len();
        }
        let failed = Item::first(&bytes[start..]).unwrap().unwrap();
        let end = start + failed.bytes().len();
        assert!((start..end).contains(&199));
        let decision = end + crate::v2::RESYNC_MAX_BYTES;
        while bytes.len() < decision {
            bytes.extend_from_slice(&[0x82, 3, 1]);
        }
        for (limit, accepted) in [
            (ReadCapacity::default().payload.decoded_bytes_per_read, true),
            (4095, false),
        ] {
            let mut capacity = ReadCapacity::default();
            capacity.payload.decoded_bytes_per_read = limit;
            let mut stream = Stream::new(capacity);
            for chunk in bytes[..decision - 1].chunks(73) {
                stream
                    .feed(chunk, |event| {
                        assert!(!matches!(
                            event,
                            Event::Frame {
                                segment: 0,
                                position: 2,
                                ..
                            } | Event::Recovered { .. }
                        ));
                    })
                    .unwrap();
            }
            assert!(matches!(
                stream.complete_loss.as_ref().map(|loss| &loss.frame),
                Some(FailedFrame::BrokenLink)
            ));
            let mut recovery = Vec::new();
            let mut failed = Vec::new();
            stream
                .feed(&bytes[decision - 1..], |event| match event {
                    Event::Recovered { opener, .. } => recovery.push((opener, true)),
                    Event::RecoveryCapacity { offset, .. } => recovery.push((offset, false)),
                    Event::Frame {
                        segment: 0,
                        position: 2,
                        link,
                        ..
                    } => failed.push(link.state),
                    _ => {}
                })
                .unwrap();
            assert_eq!(recovery, [(199, accepted)]);
            assert_eq!(
                failed.as_slice(),
                if accepted {
                    &[][..]
                } else {
                    &[LinkState::Broken][..]
                }
            );
        }
    }
}

#[test]
fn damaged_witness_does_not_repeat_a_candidate_rejected_in_the_failed_frame() {
    let original = include_bytes!(
        "../../../../tests/fixtures/v2/P1/resync-heal-no-witness-past-region.forward.bin"
    );
    let failed = Item::first(&original[114..]).unwrap().unwrap();
    let end = 114 + failed.bytes().len();
    let candidate = Item::first(&original[199..]).unwrap().unwrap();
    let last = 199 + candidate.bytes().len() - 1;
    assert!(last < end);
    let mut bytes = original.to_vec();
    bytes[last] ^= 1;
    let decision = end + crate::v2::RESYNC_MAX_BYTES;
    bytes.resize(decision, 0);
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&bytes[..decision - 1], |_| {}).unwrap();
    assert_eq!(
        stream.point(false).tail,
        Some(Tail::Undelimitable {
            offset: end as u64,
            length: crate::v2::RESYNC_MAX_BYTES as u64 - 1
        })
    );
    let before_scan = stream.context.payload.charged();
    stream
        .feed(&bytes[decision - 1..], |event| {
            assert!(!matches!(event, Event::Recovered { .. }));
        })
        .unwrap();
    assert_eq!(
        stream.context.payload.charged(),
        before_scan + crate::v2::RESYNC_MAX_BYTES as u64
    );
    assert!(
        matches!(stream.point(false).tail, Some(Tail::Undelimitable { offset, .. }) if offset == end as u64)
    );
}

#[test]
fn forward_recovery_charges_complete_failure_before_releasing_held_frames() {
    let original =
        include_bytes!("../../../../tests/fixtures/v2/P1/resync-order-held-after-g.whole.bin");
    let mut bytes = original.to_vec();
    let failed = Item::first(&bytes[114..]).unwrap().unwrap();
    let decision = 114 + failed.bytes().len() + crate::v2::RESYNC_MAX_BYTES;
    while bytes.len() < decision + 4 {
        bytes.extend_from_slice(&[0x82, 3, 1]);
    }
    for (limit, recover) in [(4114, true), (4113, false)] {
        let mut capacity = ReadCapacity::default();
        capacity.payload.decoded_bytes_per_read = limit;
        let mut stream = Stream::new(capacity);
        let mut frames = Vec::new();
        let mut recovery = Vec::new();
        let mut emit = |event: Event<'_>| match event {
            Event::Frame {
                segment, position, ..
            } => frames.push((segment, position)),
            Event::Recovered { opener, .. } => recovery.push((opener, None)),
            Event::RecoveryCapacity { offset, count } => recovery.push((offset, Some(count))),
            _ => {}
        };
        for chunk in bytes[..decision - 1].chunks(29) {
            stream.feed(chunk, &mut emit).unwrap();
        }
        assert_eq!(stream.context.payload.charged(), 18);
        assert!(stream.complete_loss.is_some());
        assert_eq!(stream.segment.as_ref().unwrap().next_position, 2);
        stream.feed(&bytes[decision - 1..], &mut emit).unwrap();
        if recover {
            assert_eq!(recovery, [(370, None)]);
            assert!(!frames.contains(&(0, 2)));
            assert_eq!(stream.context.payload.charged(), 4114);
        } else {
            assert_eq!(recovery, [(370, Some(4114))]);
            assert!(frames.contains(&(0, 2)));
            assert_eq!(stream.context.payload.charged(), 18);
        }
    }
}

#[test]
fn forward_recovery_settles_healing_after_deciding_whether_the_witness_survives() {
    let original = include_bytes!(
        "../../../../tests/fixtures/v2/P1/resync-heal-witness-removed.ample-whole.bin"
    );
    let mut bytes = original.to_vec();
    let witness = Item::first(&bytes[231..]).unwrap().unwrap();
    let decision = 231 + witness.bytes().len() + crate::v2::RESYNC_MAX_BYTES;
    while bytes.len() < decision {
        bytes.extend_from_slice(&[0x82, 3, 1]);
    }
    for (limit, expected) in [(4184, LinkState::Broken), (4114, LinkState::Healed)] {
        let mut capacity = ReadCapacity::default();
        capacity.payload.decoded_bytes_per_read = limit;
        let mut stream = Stream::new(capacity);
        stream
            .feed(&bytes[..decision - 1], |event| {
                assert!(!matches!(
                    event,
                    Event::Frame {
                        segment: 0,
                        position: 2,
                        ..
                    }
                ));
            })
            .unwrap();
        let mut observed_links = Vec::new();
        stream
            .observe_end(&mut |frame| {
                if frame.segment == 0 && frame.position == 2 {
                    observed_links.push(frame.checks.link);
                }
            })
            .unwrap();
        assert_eq!(observed_links, [expected]);

        let mut links = Vec::new();
        stream
            .feed(&bytes[decision - 1..], |event| {
                if let Event::Frame {
                    segment: 0,
                    position: 2,
                    link,
                    ..
                } = event
                {
                    links.push(link.state);
                }
            })
            .unwrap();
        assert_eq!(links, [expected]);
    }
}

#[test]
fn oversized_witness_carries_original_spans_across_healing() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    let length = crate::v2::RESYNC_MAX_BYTES + 256;
    writer.add_blob(&vec![b'a'; length], None).unwrap();
    writer.add_blob(&vec![b'b'; length], None).unwrap();
    writer.add_blob(b"next", None).unwrap();
    let mut bytes = writer.into_inner();
    let opener = Item::first(&bytes).unwrap().unwrap().bytes().len();
    let first = Item::first(&bytes[opener..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let identifier = opener + first.start(FrameField::Identifier);
    bytes[identifier + 2] ^= 1;
    let mut capacity = ReadCapacity::default();
    capacity.payload.stored_bytes_per_frame = 48;
    for width in [1, 257, bytes.len()] {
        let mut stream = Stream::new(capacity);
        let mut links = Vec::new();
        for chunk in bytes.chunks(width) {
            stream
                .feed(chunk, |event| {
                    if let Event::Frame { link, .. } = event {
                        links.push(link.state);
                    }
                })
                .unwrap();
        }
        assert_eq!(
            links,
            [LinkState::Healed, LinkState::Linked, LinkState::Linked]
        );
        assert_eq!(
            stream.segment.as_ref().unwrap().spans.position(),
            bytes.len() as u64
        );
        assert!(stream.span_in_flight.is_none());
    }
}

#[test]
fn generation_one_dispatch_uses_the_legacy_whole_result_without_arrivals() {
    for header in [b"\xa1\x61v\x02".as_slice(), b"\xd9\xd9\xf7\xa1\x61v\x02"] {
        for width in [1, header.len()] {
            let mut stream = Stream::new(ReadCapacity::default());
            let stopped = header.chunks(width).try_for_each(|chunk| {
                stream.feed(chunk, |event| panic!("unexpected arrival {event:?}"))
            });
            assert!(matches!(
                stopped,
                Err(ReadFailure::Generation(Generation::Unsupported(2)))
            ));
        }
    }
    // Both versions are decided by the same key after a profile that exceeds
    // the forward retained prefix. The legacy result includes that profile.
    let profile = "p".repeat(5000);
    let mut header = crate::writer::Writer::new(&profile).into_bytes();
    let first_pair = header
        .windows(3)
        .position(|pair| pair == b"\x61v\x01")
        .unwrap();
    header[first_pair..].rotate_left(3);
    for width in [1, header.len()] {
        for version in [1, 2] {
            *header.last_mut().unwrap() = version;
            let mut limits = ReadCapacity::default();
            limits.payload.stored_bytes_per_frame = 8;
            let mut stream = Stream::new(limits);
            let result = header.chunks(width).try_for_each(|chunk| {
                stream.feed(chunk, |event| panic!("unexpected legacy event {event:?}"))
            });
            if version == 1 {
                result.unwrap();
                let expected = reader::read(&header, true, None);
                assert!(
                    matches!(stream.first_generation_graph(true), Err(ReadFailure::FirstGenerationInput { required, available: 0 }) if required == header.len())
                );
                let graph = stream
                    .first_generation_graph_from(true, &header)
                    .unwrap()
                    .unwrap();
                assert_eq!(graph.segment_profiles, [profile.as_str()]);
                assert_eq!(graph.diagnostics, []);
                assert_eq!(graph.segment_heads, expected.segment_heads);
            } else {
                assert!(matches!(
                    result,
                    Err(ReadFailure::Generation(Generation::Unsupported(2)))
                ));
            }
        }
    }
    let bytes = include_bytes!("../../../../tests/fixtures/v2/P9/reader__first-and-second.bin");
    let expected = reader::read(bytes, true, None);
    let mut stream = Stream::new(ReadCapacity {
        items: 1,
        ..ReadCapacity::default()
    });
    for chunk in bytes.chunks(17) {
        stream
            .feed(chunk, |event| {
                panic!("unexpected legacy arrival: {event:?}")
            })
            .unwrap();
        assert!(stream.first_generation_graph(false).unwrap().is_none());
    }
    assert_eq!(stream.point(true).tail, None);
    let finished = stream.first_generation_graph(true).unwrap().unwrap();
    assert_eq!(finished.quads, expected.quads);
    assert_eq!(finished.segment_heads, expected.segment_heads);
    assert!(stream.first_generation_graph(false).unwrap().is_none());

    stream.read_failed(7);
    assert_eq!(
        stream.point(false).tail,
        Some(Tail::ReadFailed {
            offset: bytes.len() as u64,
            length: 7
        })
    );
    let failed = stream.first_generation_graph(false).unwrap().unwrap();
    assert_eq!(failed.segment_heads, expected.segment_heads);
}

#[test]
fn late_chunked_version_dispatch_can_resume_after_declared_end() {
    let mut writer = crate::writer::Writer::new(&"p".repeat(5000));
    writer.add_blob(b"after the opener", None, None);
    let bytes = writer.into_bytes();
    let end = Item::first(&bytes).unwrap().unwrap().bytes().len();
    let pair = bytes[..end]
        .windows(3)
        .position(|part| part == b"\x61v\x01")
        .unwrap();
    let mut original = bytes[..pair].to_vec();
    original.extend_from_slice(&bytes[pair + 3..end]);
    original.extend_from_slice(b"\x7f\x60\x61v\xff\x18\x01");
    let opener = original.len();
    original.extend_from_slice(&bytes[end..]);

    let mut limits = ReadCapacity::default();
    limits.payload.stored_bytes_per_frame = 8;
    let mut stream = Stream::new(limits);
    for byte in original[..opener].chunks(1) {
        stream
            .feed(byte, |_| panic!("unexpected legacy arrival"))
            .unwrap();
    }
    for end in [opener, original.len()] {
        let expected = reader::read(&original[..end], true, None);
        let graph = stream
            .first_generation_graph_from(true, &original)
            .unwrap()
            .unwrap();
        assert_eq!(graph.blobs, expected.blobs);
        assert_eq!(graph.diagnostics, expected.diagnostics);
        assert_eq!(graph.segment_heads, expected.segment_heads);
        if end == opener {
            assert_eq!(graph.blobs.len(), 0);
            stream
                .feed(&original[opener..], |_| panic!("unexpected legacy arrival"))
                .unwrap();
        } else {
            assert_eq!(graph.blobs.len(), 1);
        }
    }
}

#[test]
fn legacy_capacity_reports_the_full_observed_extent_at_end_or_source_failure() {
    let limits = GtsReadLimits::DEFAULT;
    let limit = limits.encoded_input_bytes;
    for width in [1, 3] {
        let mut stream = Stream::new(ReadCapacity::default());
        // Model the observed opener extent just below the native limit without
        // retaining a quarter gigabyte of caller-owned input.
        stream.legacy = Some(LegacyInput::OriginalRequired((limit - 1) as u64));
        stream.feed(&[0], |_| {}).unwrap();
        assert!(
            matches!(stream.first_generation_graph(true), Err(ReadFailure::FirstGenerationInput { required, .. }) if required == limit)
        );
        for chunk in [0; 3].chunks(width) {
            stream.feed(chunk, |_| {}).unwrap();
            assert!(stream.first_generation_graph(false).unwrap().is_none());
        }
        for end in [true, false] {
            if !end {
                stream.read_failed(1);
            }
            assert!(
                matches!(stream.first_generation_graph(end), Err(ReadFailure::FirstGenerationCapacity(cause))
                if cause == GtsReadLimitError::input(limit + 3, limits))
            );
        }
    }
}

#[test]
fn parity_tail_reports_only_bytes_left_unprotected_by_used_spans() {
    let bytes = include_bytes!("../../../../tests/fixtures/v2/P5/parity-base.bin");
    let mut capacity = ReadCapacity::default();
    capacity.payload.decoded_bytes_per_frame = 400;
    let mut refused = Stream::new(capacity);
    let mut admitted = Stream::new(ReadCapacity::default());
    for chunk in bytes.chunks(27) {
        refused.feed(chunk, |_| {}).unwrap();
        admitted.feed(chunk, |_| {}).unwrap();
    }
    let tail = UnprotectedTail {
        offset: 11,
        length: 470,
    };
    assert_eq!(refused.point(true).unprotected_tail, Some(tail));
    assert_eq!(admitted.point(true).unprotected_tail, None);

    let next_opener = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    let mut closed = None;
    refused
        .feed(&next_opener, |event| {
            if let Event::UnprotectedTail { segment, tail } = event {
                closed = Some((segment, tail));
            }
        })
        .unwrap();
    assert_eq!(closed, Some((0, tail)));
    assert_eq!(refused.point(false).unprotected_tail, None);
}

#[test]
fn parity_checks_its_claim_when_stored_capacity_refuses_its_payload() {
    let bytes = include_bytes!("../../../../tests/fixtures/v2/P5/parity-base.bin");
    let mut capacity = ReadCapacity::default();
    capacity.payload.stored_bytes_per_frame = 8;
    let mut stream = Stream::new(capacity);
    let mut frames = Vec::new();
    for chunk in bytes.chunks(29) {
        stream
            .feed(chunk, |event| {
                if let Event::Fold(frame) = event {
                    frames.push(frame);
                }
            })
            .unwrap();
    }
    stream.observe_end(&mut |frame| frames.push(frame)).unwrap();
    let parity = frames.last().unwrap();
    let PayloadVerdict::Unchecked(refusal @ crate::v2::PayloadRefusal::StoredSize(_)) =
        parity.checks.payload
    else {
        panic!("the parity payload exceeded the stored capacity");
    };
    assert_eq!(parity.checks.link, LinkState::Linked);
    assert!(
        parity
            .findings
            .parity
            .contains(&Some(ParityFindingKind::Unchecked(refusal)))
    );
}

#[test]
fn parity_attributes_changed_plain_bytes_to_the_damaged_payload() {
    let mut bytes = *include_bytes!("../../../../tests/fixtures/v2/P5/parity-base.bin");
    let opener = Item::first(&bytes).unwrap().unwrap().bytes().len();
    let frame = Item::first(&bytes[opener..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let payload_end = opener + frame.start(FrameField::Identifier);
    bytes[payload_end - 1] ^= 1;

    let mut stream = Stream::new(ReadCapacity::default());
    let mut parity = Vec::new();
    stream
        .feed(&bytes, |event| {
            if let Event::Parity { finding, .. } = event {
                parity.push(finding);
            }
        })
        .unwrap();
    assert_eq!(parity, [ParityFindingKind::DataMismatch(1)]);
    assert_eq!(stream.end_point().unwrap().left_out, 1);
}

#[test]
fn end_point_judges_held_parity_against_the_retained_prefix() {
    let mut bytes = *include_bytes!("../../../../tests/fixtures/v2/P5/parity-base.bin");
    let opener = Item::first(&bytes).unwrap().unwrap().bytes().len();
    let failed_end = opener
        + Item::first(&bytes[opener..])
            .unwrap()
            .unwrap()
            .bytes()
            .len();
    bytes[failed_end - 1] = 0;
    for (decoded_limit, tail) in [
        (
            400,
            Some(UnprotectedTail {
                offset: 11,
                length: 470,
            }),
        ),
        (
            ReadCapacity::default().payload.decoded_bytes_per_frame,
            None,
        ),
    ] {
        let mut limits = ReadCapacity::default();
        limits.payload.decoded_bytes_per_frame = decoded_limit;
        let mut stream = Stream::new(limits);
        stream
            .feed(&bytes, |event| {
                assert!(!matches!(event, Event::Parity { .. }));
            })
            .unwrap();
        let live = stream.point(false);
        assert!(stream.complete_loss.is_some());
        let mut frames = Vec::new();
        let end = stream
            .observe_end(&mut |frame| frames.push(frame))
            .unwrap()
            .point;
        assert_eq!(end.unprotected_tail, tail);
        let parity = frames.last().unwrap();
        if decoded_limit == 400 {
            let PayloadVerdict::Unchecked(refusal) = parity.checks.payload else {
                panic!("the held parity exceeded the decoded limit");
            };
            assert!(
                parity
                    .findings
                    .parity
                    .contains(&Some(ParityFindingKind::Unchecked(refusal)))
            );
        }
        assert_eq!(stream.point(false), live);
    }
}

#[test]
fn held_parity_respects_a_previously_judged_span() {
    let source = include_bytes!("../../../../tests/fixtures/v2/P5/parity-base.bin");
    let mut offset = 0;
    let parity = loop {
        let item = Item::first(&source[offset..]).unwrap().unwrap();
        let end = offset + item.bytes().len();
        if end == source.len() {
            break item.frame().unwrap().unwrap();
        }
        offset = end;
    };
    let mut damaged = parity.bytes().to_vec();
    *damaged.last_mut().unwrap() = 0;
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&source[..offset], |_| {}).unwrap();
    stream.feed(&damaged, |_| {}).unwrap();
    let padding = [0x82, 3, 1].repeat(crate::v2::RESYNC_MAX_BYTES.div_ceil(3));
    stream.feed(&padding, |_| {}).unwrap();
    let live = stream.point(false).unprotected_tail;
    assert!(live.is_some());

    let mut broken = parity.bytes().to_vec();
    broken[parity.start(FrameField::Identifier) + 2] ^= 1;
    stream.feed(&broken, |_| {}).unwrap();
    stream
        .feed(parity.bytes(), |event| {
            assert!(!matches!(event, Event::Parity { .. }));
        })
        .unwrap();
    assert!(stream.complete_loss.is_some());
    assert_eq!(stream.end_point().unwrap().unprotected_tail, live);
    assert_eq!(stream.point(false).unprotected_tail, live);
}

#[test]
fn oversized_signature_lists_preserve_order() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"unit", None).unwrap();
    let source = writer.into_inner();
    let opener = Item::first(&source).unwrap().unwrap();
    let predecessor = Header::decode(opener).unwrap().identifier().unwrap();
    let start = opener.bytes().len();
    let frame = Item::first(&source[start..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let signatures = frame.start(FrameField::Signatures);
    let mut capacity = ReadCapacity::default().payload;
    capacity.stored_bytes_per_frame = 64;

    for (algorithm, count, value_length, increasing) in [
        (1, 1, 128, false),
        (2, 1, 128, false),
        (2, 2, 128, false),
        (3, 1, 128, false),
        // The first value fits in the recovery prefix, the second crosses it.
        // Order depends on the last byte in both records.
        (2, 2, 3000, true),
        (2, 2, 3000, false),
        // The last pair is beyond the recovery prefix. Each value still
        // fits exactly in the signature field's storage.
        (2, 64, 64, true),
        (2, 64, 64, false),
    ] {
        let mut bytes = frame.bytes()[..signatures].to_vec();
        purrdf_lex::cbor::head::push_head(
            &mut bytes,
            purrdf_lex::cbor::head::ARRAY,
            u64::from(count),
        );
        for record in 0_u8..count {
            bytes.extend([0x83, algorithm, 0x58, 32]);
            bytes.extend([0; 32]);
            purrdf_lex::cbor::head::push_head(
                &mut bytes,
                purrdf_lex::cbor::head::BYTES,
                value_length,
            );
            bytes.resize(bytes.len() + value_length as usize, 1);
            // The damaged neighbor repeats only the final value.
            *bytes.last_mut().unwrap() = if !increasing && record + 1 == count {
                record.saturating_sub(1)
            } else {
                record
            };
        }
        let length = (bytes.len() - signatures) as u64;
        let original = Item::first(&bytes)
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        if algorithm == 2 && count == 1 {
            let limits = ReadCapacity {
                payload: capacity,
                ..ReadCapacity::default()
            };
            let mut stream = Stream::new(limits);
            stream.feed(&source[..start], |_| {}).unwrap();
            stream.feed(&bytes, |_| {}).unwrap();
            let spans = &stream.segment.as_ref().unwrap().spans;
            assert_eq!(spans.position(), (start + bytes.len()) as u64);
        }
        for width in [13, bytes.len()] {
            let mut input = InputItem::new(start as u64, 64);
            for chunk in bytes.chunks(width) {
                input.receive(chunk, (predecessor, None)).unwrap();
            }
            let bounded = input.frame().unwrap().envelope().unwrap();
            assert_eq!(bounded.field_length(FrameField::Signatures), length);
            assert_eq!(bounded.start(FrameField::Signatures), signatures);
            for registry in [
                NonZeroU64::new(crate::v2::REGISTRY_VERSION).unwrap(),
                NonZeroU64::new(4).unwrap(),
            ] {
                let check = |frame: &FrameEnvelope<'_>| {
                    let checked = frame
                        .check(
                            &predecessor,
                            None,
                            registry,
                            &mut PayloadBudget::new(capacity),
                        )
                        .unwrap();
                    assert_eq!(checked.link.state, LinkState::Linked);
                    assert!(matches!(checked.payload.state,
                        PayloadState::Unchecked(crate::v2::PayloadRefusal::StoredSize(size)) if size == length));
                    checked.malformed
                };
                let expected = check(&original);
                assert_eq!(
                    expected.is_some(),
                    algorithm == 1
                        || (count > 1 && !increasing)
                        || (algorithm == 3 && registry.get() <= crate::v2::REGISTRY_VERSION)
                );
                assert_eq!(check(&bounded), expected);
            }
        }
    }
}

#[test]
fn a_one_byte_signature_field_is_checked_after_the_recovery_prefix() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    let payload = vec![b'a'; crate::v2::RESYNC_MAX_BYTES + 256];
    writer.add_blob(&payload, None).unwrap();
    let source = writer.into_inner();
    let opener = Item::first(&source).unwrap().unwrap();
    let predecessor = Header::decode(opener).unwrap().identifier().unwrap();
    let start = opener.bytes().len();
    let frame = Item::first(&source[start..]).unwrap().unwrap();
    let signature = frame
        .frame()
        .unwrap()
        .unwrap()
        .start(FrameField::Signatures);
    assert!(signature > crate::v2::RESYNC_MAX_BYTES);
    assert_eq!(&frame.bytes()[signature..], &[0x80]);
    let mut capacity = ReadCapacity::default().payload;
    capacity.stored_bytes_per_frame = 0;
    let inspect = |envelope: &FrameEnvelope<'_>| {
        let checked = envelope
            .check(
                &predecessor,
                None,
                NonZeroU64::MIN,
                &mut PayloadBudget::new(capacity),
            )
            .unwrap();
        assert_eq!(checked.link.state, LinkState::Linked);
        assert!(matches!(checked.payload.state, PayloadState::Unchecked(_)));
        checked.malformed
    };
    let mut bytes = frame.bytes().to_vec();
    for last in [0x80, 0] {
        bytes[signature] = last;
        let original = Item::first(&bytes)
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        let expected = inspect(&original);
        assert_eq!(expected.is_some(), last != 0x80);
        for width in [1, bytes.len()] {
            let mut input = InputItem::new(start as u64, 0);
            for chunk in bytes.chunks(width) {
                input.receive(chunk, (predecessor, None)).unwrap();
            }
            let envelope = input.frame().unwrap().envelope().unwrap();
            assert_eq!(envelope.start(FrameField::Signatures), signature);
            assert_eq!(inspect(&envelope), expected);
        }
    }
}

#[test]
fn elided_signature_order_is_independent_of_capacity() {
    use purrdf_lex::cbor::head;

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer
        .add_blob(&vec![b'x'; crate::v2::RESYNC_MAX_BYTES + 768], None)
        .unwrap();
    let source = writer.into_inner();
    let opener = Item::first(&source).unwrap().unwrap();
    let predecessor = Header::decode(opener).unwrap().identifier().unwrap();
    let start = opener.bytes().len();
    let original = Item::first(&source[start..]).unwrap().unwrap();
    let signatures = original
        .frame()
        .unwrap()
        .unwrap()
        .start(FrameField::Signatures);
    assert!(signatures > crate::v2::RESYNC_MAX_BYTES + 512);
    let cases = [
        ([(1, 9, 256), (2, 0, 255)], false, None),
        ([(1, 0, 256), (1, 9, 255)], false, None),
        ([(1, 0, 255), (1, 0, 256)], false, None),
        ([(1, 0, 256), (1, 0, 255)], false, None),
        ([(1, 0, 0), (1, 0, 0)], false, None),
        ([(24, 0, 255), (1, 0, 256)], false, None),
        ([(24, 0, 255), (1, 0, 256)], true, None),
        ([(1, 0, 256), (1, 0, 256)], false, Some((0, [0, 1]))),
        ([(1, 0, 256), (1, 0, 256)], false, Some((255, [1, 0]))),
        ([(1, 0, 256), (1, 0, 256)], false, Some((255, [0, 1]))),
        ([(1, 0, 256), (1, 0, 256)], false, None),
    ];
    for (records, short_second_key, value_difference) in cases {
        let mut bytes = original.bytes()[..signatures].to_vec();
        bytes.push(0x82);
        for (index, (algorithm, key, length)) in records.into_iter().enumerate() {
            bytes.push(0x83);
            head::push_head(&mut bytes, head::UNSIGNED, algorithm);
            let key_length = DIGEST_LENGTH - usize::from(short_second_key && index == 1);
            head::push_head(&mut bytes, head::BYTES, key_length as u64);
            bytes.resize(bytes.len() + key_length, key);
            head::push_head(&mut bytes, head::BYTES, length);
            let value = bytes.len();
            bytes.resize(value + length as usize, 0);
            if let Some((difference, values)) = value_difference {
                bytes[value + difference] = values[index];
            }
        }
        let complete = Item::first(&bytes)
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        for limit in [0, 64, 255, 256, 512] {
            for width in [1, 23, bytes.len()] {
                let mut input = InputItem::new(start as u64, limit);
                for chunk in bytes.chunks(width) {
                    input.receive(chunk, (predecessor, None)).unwrap();
                }
                let envelope = input.frame().unwrap().envelope().unwrap();
                assert_eq!(envelope.start(FrameField::Signatures), signatures);
                for registry in [
                    NonZeroU64::new(crate::v2::REGISTRY_VERSION).unwrap(),
                    NonZeroU64::new(4).unwrap(),
                ] {
                    let inspect = |frame: &FrameEnvelope<'_>| {
                        let checked = frame.check_wire(&predecessor, None, registry);
                        assert_eq!(checked.link.state, LinkState::Linked);
                        (checked.signatures_valid, checked.malformed)
                    };
                    assert_eq!(inspect(&envelope), inspect(&complete), "{records:?}");
                }
            }
        }
    }
}

#[test]
fn oversized_content_keeps_its_link_and_can_heal_its_predecessor() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"first", None).unwrap();
    let media_type = format!("text/x-{}", "a".repeat(8192));
    writer.add_blob(b"second", Some(&media_type)).unwrap();
    writer.add_commit().unwrap();
    let source = writer.into_inner();
    let opener_end = Item::first(&source).unwrap().unwrap().bytes().len();
    let first = Item::first(&source[opener_end..]).unwrap().unwrap();
    let identifier = opener_end
        + first
            .frame()
            .unwrap()
            .unwrap()
            .start(FrameField::Identifier);
    let content_start = opener_end + first.bytes().len();
    let content_item = Item::first(&source[content_start..]).unwrap().unwrap();
    let content = content_item.frame().unwrap().unwrap();
    let content_length = content.field(FrameField::Content).len() as u64;
    let mut limits = ReadCapacity::default();
    limits.payload.stored_bytes_per_frame = 256;

    for parent_link in [LinkState::Linked, LinkState::Healed] {
        let mut bytes = source.clone();
        if parent_link == LinkState::Healed {
            bytes[identifier + 2] ^= 1;
        }
        for width in [257, bytes.len()] {
            let mut stream = Stream::new(limits);
            let mut frames = Vec::new();
            for chunk in bytes.chunks(width) {
                stream
                    .feed(chunk, |event| {
                        if let Event::Fold(frame) = event {
                            frames.push(frame);
                        }
                    })
                    .unwrap();
            }
            assert_eq!(frames.len(), 3);
            assert_eq!(frames[0].checks.link, parent_link);
            assert_eq!(frames[1].checks.link, LinkState::Linked);
            assert_eq!(
                frames[1].checks.payload,
                PayloadVerdict::Unchecked(crate::v2::PayloadRefusal::StoredSize(content_length))
            );
            assert_eq!(frames[1].findings.wire, None);
            assert!(frames[2].checks.commit.is_some_and(|commit| commit.valid));
            assert_eq!(stream.end_point().unwrap().left_out, 1);
        }
    }
}

#[test]
fn an_oversized_opaque_item_settles_after_recovery_and_preserves_the_predecessor() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"before", None).unwrap();
    writer.add_commit().unwrap();
    let mut complete = SegmentWriter::new(Vec::new()).unwrap();
    complete.add_blob(b"before", None).unwrap();
    complete.add_commit().unwrap();
    complete.add_blob(b"after", None).unwrap();
    complete
        .add_blob(&[0x73; crate::v2::RESYNC_MAX_BYTES], None)
        .unwrap();
    let before = writer.into_inner();
    let after = complete.into_inner();
    let mut bytes = before.clone();
    bytes.extend_from_slice(&[0x59, 0x40, 0x00]);
    bytes.resize(bytes.len() + 16384, b'x');
    let failed_end = bytes.len();
    bytes.extend_from_slice(&after[before.len()..]);
    let witness_end = failed_end
        + Item::first(&bytes[failed_end..])
            .unwrap()
            .unwrap()
            .bytes()
            .len();

    let mut limits = ReadCapacity::default();
    limits.payload.stored_bytes_per_frame = 5000;
    for width in [257, bytes.len()] {
        let mut stream = Stream::new(limits);
        let mut opaque = Vec::new();
        let mut links = Vec::new();
        for (portion, at_witness) in [
            (&bytes[..witness_end], true),
            (&bytes[witness_end..], false),
        ] {
            for chunk in portion.chunks(width) {
                stream
                    .feed(chunk, |event| match event {
                        Event::Opaque { offset, reason, .. } => opaque.push((offset, reason)),
                        Event::Frame { link, .. } => links.push(link.state),
                        _ => {}
                    })
                    .unwrap();
            }
            if at_witness {
                assert_eq!(stream.point(false).position, witness_end as u64);
                assert_eq!(opaque, [] as [(u64, MalformedReason); 0]);
                assert_eq!(links, [LinkState::Linked; 2]);
                let mut held = Vec::new();
                let end = stream
                    .observe_end(&mut |frame| held.push(frame.checks.link))
                    .unwrap()
                    .point;
                assert_eq!(held, [LinkState::Linked]);
                assert_eq!(end.left_out, 1);
                assert_eq!(end.file_end, FileEnd::AfterCommit);
            }
        }
        assert_eq!(opaque, [(before.len() as u64, MalformedReason::WrongType)]);
        assert_eq!(links, [LinkState::Linked; 4]);
        let end = stream.end_point().unwrap();
        assert_eq!(end.left_out, 1);
        assert_eq!(end.file_end, FileEnd::AfterCommit);
        assert_eq!(
            stream.segment.as_ref().unwrap().spans.position(),
            bytes.len() as u64
        );
    }
}

#[test]
fn oversized_item_that_loses_framing_does_not_extend_the_parity_tail() {
    let prefix = include_bytes!("../../../../tests/fixtures/v2/P5/parity-base.bin");
    let mut capacity = ReadCapacity::default();
    capacity.payload.decoded_bytes_per_frame = 400;
    capacity.payload.stored_bytes_per_frame = 2048;
    let mut stream = Stream::new(capacity);
    stream.feed(prefix, |_| {}).unwrap();
    let tail = stream.point(false).unprotected_tail;
    assert!(tail.is_some());

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    let length = crate::v2::RESYNC_MAX_BYTES + 4096;
    writer.add_blob(&vec![b'a'; length], None).unwrap();
    let frame = writer.into_inner();
    let opener = Item::first(&frame).unwrap().unwrap().bytes().len();
    stream
        .feed(&frame[opener..frame.len() - 1], |_| {})
        .unwrap();
    assert!(stream.span_in_flight.is_some());
    assert_eq!(stream.point(false).unprotected_tail, tail);

    stream.feed(&[0xfc], |_| {}).unwrap();
    assert!(matches!(
        stream.point(false).tail,
        Some(Tail::Undelimitable { .. })
    ));
    assert_eq!(stream.point(false).unprotected_tail, tail);
}

#[test]
fn row_arrivals_distinguish_typed_lines_from_refused_columns() {
    let bytes = include_bytes!("../../../../tests/fixtures/v2/P7/stream-row-values.bin");
    let mut stream = Stream::new(ReadCapacity::default());
    let mut statuses = Vec::new();
    let mut report = Vec::new();
    for chunk in bytes.chunks(13) {
        stream
            .feed(chunk, |event| {
                if let Event::Fold(frame) = &event
                    && frame.frame_type == Some(FrameType::Quads as u64)
                {
                    frame.write_read_result(None, &[], &mut report).unwrap();
                }
                let Event::Arrival(arrival, Value::Row(row)) = event else {
                    return;
                };
                match (arrival.status, row) {
                    (
                        ArrivalStatus::Folded,
                        RowValue::Typed(TypedRow::Quad(
                            [
                                TermValue::Resolved(ResolvedTerm {
                                    term: crate::v2::Term::Iri(_),
                                    ..
                                }),
                                TermValue::Resolved(ResolvedTerm {
                                    term: crate::v2::Term::Iri(_),
                                    ..
                                }),
                                TermValue::Resolved(_),
                            ],
                            None,
                        )),
                    ) => assert_eq!(
                        arrival.finality,
                        ArrivalFinality::Open(&[super::super::arrival::OpenKind::Hiding,])
                    ),
                    (ArrivalStatus::Held, RowValue::Encoded(row)) => {
                        assert_eq!((row.graph, row.columns()), (None, [1, 3, 0].as_slice()));
                    }
                    (ArrivalStatus::Dropped, RowValue::Encoded(row)) => {
                        assert_eq!((row.graph, row.columns()), (None, [1, 9, 0].as_slice()));
                    }
                    outcome => panic!("unexpected row arrival: {outcome:?}"),
                }
                statuses.push((arrival.index, arrival.status));
            })
            .unwrap();
    }
    assert_eq!(
        statuses,
        [
            (0, ArrivalStatus::Folded),
            (1, ArrivalStatus::Held),
            (2, ArrivalStatus::Dropped),
        ]
    );
    let expected = purrdf_hash::hex::decode(concat!(
        "8b0218a6186382020201810181018081018082871681018101820202810181018101",
        "87181981018101820202810181018101"
    ))
    .unwrap();
    assert_eq!(report, expected);
}

#[test]
fn an_opaque_item_puts_the_dictionary_in_doubt_before_the_next_row() {
    let original = include_bytes!("../../../../tests/fixtures/v2/P7/stream-frame-items.bin");
    let original = &registry::future_segment(&original[..604]);
    let opener_end = Item::first(original).unwrap().unwrap().bytes().len();
    let terms_end = opener_end
        + Item::first(&original[opener_end..])
            .unwrap()
            .unwrap()
            .bytes()
            .len();
    let rows_end = terms_end
        + Item::first(&original[terms_end..])
            .unwrap()
            .unwrap()
            .bytes()
            .len();
    let mut bytes = original[..terms_end].to_vec();
    bytes.extend_from_slice(&[0x81, 0x18, 99]);
    bytes.extend_from_slice(&original[terms_end..rows_end]);

    let mut stream = Stream::new(ReadCapacity::default());
    let mut unknown = Vec::new();
    let mut rows = Vec::new();
    stream
        .feed(&bytes, |event| match event {
            Event::UnknownItem {
                segment,
                position,
                offset,
                code,
            } => {
                unknown.push((segment, position, offset, code));
            }
            Event::Arrival(arrival, Value::Row(_)) => rows.push(arrival.status),
            _ => {}
        })
        .unwrap();
    assert_eq!(unknown, [(0, 2, terms_end as u64, 99)]);
    assert_eq!(rows, [ArrivalStatus::Held]);
    assert_eq!(stream.end_point().unwrap().left_out, 1);
}

#[test]
fn critical_unknown_frames_stop_content_arrivals_but_preserve_index_claims() {
    use super::super::result::OpaqueReason;
    let bytes = include_bytes!("../../../../tests/fixtures/v2/P7/stream-frame-items.bin");
    let bytes = registry::future_segment(&bytes[..604]);
    for width in [1, 37, 604] {
        let mut stream = Stream::new(ReadCapacity::default());
        let mut frames = Vec::new();
        let mut rows = Vec::new();
        let mut claims = Vec::new();
        let mut folds = Vec::new();
        for part in bytes[..604].chunks(width) {
            stream
                .feed(part, |event| match event {
                    Event::Frame {
                        position,
                        unknown_type,
                        stopped,
                        ..
                    } if position >= 3 => {
                        frames.push((position, unknown_type, stopped));
                    }
                    Event::Arrival(arrival, Value::Row(_)) => rows.push(arrival.position),
                    Event::Fold(FrameFoldResult {
                        segment: 0,
                        position,
                        state,
                        ..
                    }) => folds.push((position, state)),
                    Event::IndexClaim(arrival, _, _) => {
                        claims.push((arrival.position, arrival.index));
                    }
                    _ => {}
                })
                .unwrap();
        }
        assert_eq!(
            frames,
            [
                (3, Some(UnknownFrameType::Critical(99)), false),
                (4, None, true),
                (5, None, true),
            ]
        );
        assert_eq!(rows, [2]);
        assert_eq!(
            folds,
            [
                (1, FrameFold::Folded),
                (2, FrameFold::Folded),
                (3, FrameFold::Opaque(OpaqueReason::UnsupportedCritical)),
                (4, FrameFold::Opaque(OpaqueReason::Stopped)),
                (5, FrameFold::Opaque(OpaqueReason::Stopped))
            ]
        );
        assert_eq!(claims, [(5, 2), (5, 3), (5, 4), (5, 6), (5, 7)]);
        assert_eq!(stream.end_point().unwrap().left_out, 3);
    }
}

#[test]
fn formed_capacity_marks_only_the_terms_frame_opaque_and_delivers_the_row() {
    let bytes = include_bytes!(
        "../../../../tests/fixtures/v2/P7/canonical__compaction__formed-refused.bin"
    );
    for (formed_bytes, status) in [(8, ArrivalStatus::Held), (9, ArrivalStatus::Folded)] {
        let mut stream = Stream::new(ReadCapacity {
            formed_bytes,
            ..ReadCapacity::default()
        });
        let mut findings = Vec::new();
        let mut folds = Vec::new();
        let mut rows = Vec::new();
        stream
            .feed(bytes, |event| match event {
                Event::FormedCapacity {
                    segment,
                    position,
                    requested_total,
                } => findings.push((segment, position, requested_total)),
                Event::Fold(FrameFoldResult {
                    position, state, ..
                }) => folds.push((position, state)),
                Event::Arrival(arrival, Value::Row(_)) => rows.push(arrival.status),
                _ => {}
            })
            .unwrap();
        assert_eq!(rows, [status]);
        let terms = if formed_bytes == 8 {
            assert_eq!(findings, [(0, 1, 9)]);
            FrameFold::Opaque(OpaqueReason::ExceedsCapacity)
        } else {
            assert_eq!(findings, [] as [(u64, u64, u64); 0]);
            FrameFold::Folded
        };
        assert!(folds.starts_with(&[(1, terms), (2, FrameFold::Folded)]));
        assert_eq!(
            stream.end_point().unwrap().left_out,
            u64::from(formed_bytes == 8)
        );
    }
}

#[test]
fn malformed_terms_are_opaque_and_later_definitions_still_arrive() {
    let bytes = include_bytes!("../../../../tests/fixtures/v2/P3/terms-formed-malformed-first.bin");
    let mut stream = Stream::new(ReadCapacity {
        formed_bytes: 5,
        ..ReadCapacity::default()
    });
    let mut malformed = Vec::new();
    let mut terms = Vec::new();
    let mut folds = Vec::new();
    stream
        .feed(bytes, |event| match event {
            Event::MalformedContent {
                position, cause, ..
            } => {
                malformed.push((position, cause.reason));
            }
            Event::Arrival(arrival, Value::Term(_, _)) => terms.push(arrival.position),
            Event::Fold(FrameFoldResult {
                position, state, ..
            }) => folds.push((position, state)),
            _ => {}
        })
        .unwrap();
    assert_eq!(malformed, [(1, MalformedReason::InconsistentCounts)]);
    assert_eq!(terms, [2, 2]);
    assert!(folds.starts_with(&[
        (1, FrameFold::Opaque(OpaqueReason::Malformed)),
        (2, FrameFold::Folded),
    ]));
    assert_eq!(stream.end_point().unwrap().left_out, 1);
}

#[test]
fn held_rows_report_dictionary_admission_before_they_can_arrive() {
    let source = include_bytes!("../../../../tests/fixtures/v2/P3/rows-forward-reference.bin");
    let opener_end = Item::first(source).unwrap().unwrap().bytes().len();
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&source[..opener_end], |_| {}).unwrap();
    stream.feed(&[0xf6], |_| {}).unwrap();
    stream
        .feed(&source[opener_end..], |event| {
            assert!(!matches!(event, Event::Arrival(..) | Event::Fold(..)));
        })
        .unwrap();

    let mut cursor = ResultCursor::default();
    let mut projected = None;
    stream
        .result_delta(false, &mut cursor, |change| {
            if let FrameFoldChange::Set(frame) = change
                && frame.frame_type == Some(FrameType::Quads as u64)
            {
                projected = Some((frame.position, frame.findings.admission.rows));
            }
        })
        .unwrap();
    let (position, findings) = projected.unwrap();
    assert!(findings.forward_reference);
    stream
        .result_delta(true, &mut cursor, |change| {
            panic!("EOF must not replace a complete held row result: {change:?}");
        })
        .unwrap();

    let mut beyond_scan = vec![0x59, 0x10, 0];
    beyond_scan.resize(4099, 0);
    let mut settled = None;
    stream
        .feed(&beyond_scan, |event| {
            if let Event::Fold(frame) = event
                && frame.position == position
            {
                settled = Some(frame.findings.admission.rows);
            }
        })
        .unwrap();
    assert_eq!(settled, Some(findings));
}

#[test]
fn prefix_and_eof_check_held_terms_without_charging_or_delivering_them() {
    let bytes = include_bytes!("../../../../tests/fixtures/v2/P3/terms-formed-malformed-first.bin");
    let opener_end = Item::first(bytes).unwrap().unwrap().bytes().len();
    let mut stream = Stream::new(ReadCapacity {
        formed_bytes: 5,
        ..ReadCapacity::default()
    });
    stream.feed(&bytes[..opener_end], |_| {}).unwrap();
    stream.feed(&[0xf6], |_| {}).unwrap();
    stream
        .feed(&bytes[opener_end..], |event| {
            assert!(!matches!(event, Event::Arrival(..)));
        })
        .unwrap();
    let live = stream.point(false);
    assert_eq!(live.left_out, 1);
    let mut folds = Vec::new();
    let observed = stream.observe_end(&mut |frame| folds.push(frame)).unwrap();
    assert_eq!(observed.point.left_out, 2);
    assert_eq!(
        folds
            .iter()
            .map(|frame| (frame.segment, frame.position, frame.state))
            .collect::<Vec<_>>(),
        [
            (0, 2, FrameFold::Opaque(OpaqueReason::Malformed)),
            (0, 3, FrameFold::Folded),
            (0, 4, FrameFold::NotContent),
        ],
    );
    assert!(matches!(
        folds[0].findings.content,
        Some(ContentFinding::Malformed(cause)) if cause.reason == MalformedReason::InconsistentCounts
    ));
    assert_eq!(folds[1].findings, FrameFindings::default());

    assert_eq!(stream.end_point().unwrap(), observed.point);
    assert_eq!(stream.point(false), live);

    let mut cursor = ResultCursor::default();
    let mut added = 0;
    stream
        .result_delta(false, &mut cursor, |change| {
            let FrameFoldChange::Set(frame) = change else {
                panic!("initial prefix emitted a removal");
            };
            assert_eq!(Some(frame), folds.get(added));
            added += 1;
        })
        .unwrap();
    assert_eq!(added, folds.len());
    let at_end = stream
        .result_delta(true, &mut cursor, |change| {
            panic!("declaring the end changed a complete frame: {change:?}");
        })
        .unwrap();
    assert!(at_end.iter().any(|change| change == PointChange::End(true)));

    stream.feed(&[0x58], |_| {}).unwrap();
    let continued = stream
        .result_delta(false, &mut cursor, |change| {
            panic!("an incomplete item changed a complete frame: {change:?}");
        })
        .unwrap();
    assert!(
        continued
            .iter()
            .any(|change| change == PointChange::End(false))
    );
}

#[test]
fn damaged_terms_reserve_the_ids_the_next_row_needs() {
    let source = include_bytes!(
        "../../../../tests/fixtures/v2/P5/recovery-parity-in-resync-segment.undelimitable.bin"
    );
    let mut bytes = source[..209].to_vec();
    let opener = Item::first(&bytes).unwrap().unwrap().bytes().len();
    let frame = Item::first(&bytes[opener..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let payload_end = opener + frame.start(FrameField::Identifier);
    bytes[payload_end - 1] ^= 1;

    let mut stream = Stream::new(ReadCapacity::default());
    let mut rows = Vec::new();
    stream
        .feed(&bytes, |event| {
            if let Event::Arrival(arrival, Value::Row(_)) = event {
                rows.push(arrival.status);
            }
        })
        .unwrap();
    assert_eq!(rows, [ArrivalStatus::Held]);
    assert_eq!(stream.end_point().unwrap().left_out, 1);
}

#[test]
fn a_trusted_commit_authenticates_the_arrived_prefix() {
    use crate::cose::SigningKeyRef;
    use crate::v2::{Authenticity, HeldKey, SignatureStatus};

    let key = crate::cose::composite::SigningKey::from_bytes(&[7; 64]).unwrap();
    let public = key.verifying_key().to_bytes();
    let key_id = crate::v2::signature::key_identifier(2, &public);
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"verified unit", None).unwrap();
    writer
        .add_signed_commit_with_mode(
            &[SigningKeyRef::Composite(&key)],
            crate::v2::CompositeSigning::Deterministic,
        )
        .unwrap();
    let bytes = writer.into_inner();
    let mut stream = Stream::with_signatures(
        ReadCapacity::default(),
        SignatureInputs::new(
            vec![key_id],
            vec![HeldKey {
                key_id,
                algorithm: 2,
                public_key: &public,
            }],
        ),
    );
    let mut observed = None;
    let prefix = bytes.len() - 1;
    stream.feed(&bytes[..prefix], |_| {}).unwrap();
    assert_eq!(
        stream
            .point(false)
            .authentication
            .unwrap()
            .authenticated_frames,
        0
    );
    stream
        .feed(&bytes[prefix..], |event| {
            if let Event::Signatures {
                segment,
                position,
                checks,
            } = event
            {
                assert_eq!((segment, position, checks.len()), (0, 2, 1));
                observed = Some(checks[0]);
            }
        })
        .unwrap();
    let check = observed.unwrap();
    assert_eq!(check.status, SignatureStatus::Valid);
    assert!(check.authenticated);
    let summary = stream.point(false).authentication.unwrap();
    assert_eq!(summary.authenticated_frames, 2);
    assert_eq!(summary.authenticity, Authenticity::Authenticated);

    let mut cursor = ResultCursor::default();
    let before = stream.result_delta(false, &mut cursor, |_| {}).unwrap();
    let [crate::v2::forward::SegmentProgressChange::Set(progress)] =
        before.segments().collect::<Vec<_>>()[..]
    else {
        panic!("expected initial progress for the readable segment");
    };
    assert_eq!(
        (progress.anchored_frames, progress.committed_frames),
        (2, 2)
    );
    assert_eq!(progress.authentication, summary);
    let next = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    let mut closed = None;
    stream
        .feed(&next, |event| match event {
            Event::SegmentClosed(summary) => closed = Some(summary),
            Event::Opener(_) => assert_eq!(closed, Some(progress)),
            _ => {}
        })
        .unwrap();
    assert_eq!(closed, Some(progress));
    let after = stream.result_delta(false, &mut cursor, |_| {}).unwrap();
    let [
        crate::v2::forward::SegmentProgressChange::Remove(0),
        crate::v2::forward::SegmentProgressChange::Set(next),
    ] = after.segments().collect::<Vec<_>>()[..]
    else {
        panic!("the next opener withdraws only the temporary coverage");
    };
    assert_eq!(next.authentication.segment, 1);
    assert_eq!((next.anchored_frames, next.committed_frames), (0, 0));
}

#[test]
fn ordinary_anchor_counts_skip_a_frame_without_an_effective_identifier() {
    use crate::v2::forward::SegmentProgressChange;

    let uncounted =
        include_bytes!("../../../../tests/fixtures/v2/P7/end-frame-no-effective-identifier.bin");
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_commit().unwrap();
    let committed = writer.into_inner();
    let opener = Item::first(&committed).unwrap().unwrap().bytes().len();
    let mut remaining = uncounted.as_slice();
    let mut last = &remaining[..0];
    while let Some(item) = Item::first(remaining).unwrap() {
        last = item.bytes();
        remaining = &remaining[last.len()..];
    }
    let mut bytes = committed[..opener].to_vec();
    bytes.extend_from_slice(last);
    bytes.extend_from_slice(&committed[opener..]);

    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&bytes, |_| {}).unwrap();
    let mut links = Vec::new();
    let changes = stream
        .result_delta(true, &mut ResultCursor::default(), |change| {
            if let FrameFoldChange::Set(frame) = change {
                links.push((frame.checks.link, frame.class.has_ordinary_ordinal()));
            }
        })
        .unwrap();
    assert_eq!(
        links,
        [(LinkState::Broken, false), (LinkState::Linked, true)]
    );
    let [SegmentProgressChange::Set(progress)] = changes.segments().collect::<Vec<_>>()[..] else {
        panic!("expected one readable segment");
    };
    assert_eq!(
        (progress.anchored_frames, progress.committed_frames),
        (1, 1)
    );
}

#[test]
fn accepted_undelimitable_region_extends_the_preceding_parity_tail() {
    let source = include_bytes!("../../../../tests/fixtures/v2/P5/parity-base.bin");
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(source, |_| {}).unwrap();
    assert_eq!(stream.point(false).unprotected_tail, None);
    let damage_offset = source.len() as u64;
    let damage = [0xff, 0];
    stream.feed(&damage, |_| {}).unwrap();
    assert_eq!(stream.point(false).unprotected_tail, None);

    let mut resync = crate::v2::header::ResyncMarker::BYTES.to_vec();
    resync.extend_from_slice(&[1, 1, 0x81, 1, 0x81, 1]);
    purrdf_lex::cbor::head::push_head(
        &mut resync,
        purrdf_lex::cbor::head::UNSIGNED,
        damage_offset + damage.len() as u64,
    );
    resync.extend_from_slice(&[0x81, 1, 0x80, 0x58, 32]);
    let digest_start = resync.len();
    resync.resize(digest_start + DIGEST_LENGTH, 0);
    let opener = Item::first(&resync).unwrap().unwrap();
    let identifier = Header::decode_resync(opener).unwrap().identifier().unwrap();
    resync[digest_start..].copy_from_slice(&identifier);

    let mut closed = None;
    let mut reported_tail = None;
    stream
        .feed(&resync, |event| match event {
            Event::SegmentClosed(progress) => closed = Some(progress),
            Event::UnprotectedTail { segment: 0, tail } => reported_tail = Some(tail),
            _ => {}
        })
        .unwrap();
    let expected = Some(UnprotectedTail {
        offset: damage_offset,
        length: damage.len() as u64,
    });
    assert_eq!(closed.unwrap().unprotected_tail, expected);
    assert_eq!(reported_tail, expected);
}

#[test]
fn a_scanned_opener_replaces_the_undelimitable_tail() {
    let bytes =
        include_bytes!("../../../../tests/fixtures/v2/P1/resync-first-byte-foreign.whole.bin");
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&bytes[..1], |_| {}).unwrap();
    assert_eq!(stream.point(false).left_out, 0);
    assert_eq!(
        stream.point(false).tail,
        Some(Tail::Undelimitable {
            offset: 0,
            length: 1
        })
    );
    let mut recovered = None;
    for part in bytes[1..].chunks(7) {
        stream
            .feed(part, |event| {
                if let Event::Recovered {
                    damaged_start,
                    opener,
                } = event
                {
                    recovered = Some((damaged_start, opener));
                }
            })
            .unwrap();
    }
    assert_eq!(recovered, Some((0, 2)));
    assert_eq!(stream.point(true).tail, None);
    assert_eq!(stream.point(true).left_out, 1);
    assert_eq!(stream.point(true).position, bytes.len() as u64);

    let mut capacity = ReadCapacity::default();
    capacity.payload.decoded_bytes_per_read = 4095;
    let mut stream = Stream::new(capacity);
    let mut refusal = None;
    stream
        .feed(bytes, |event| {
            if let Event::RecoveryCapacity { offset, count } = event {
                refusal = Some((offset, count));
            }
        })
        .unwrap();
    assert_eq!(refusal, Some((2, 4096)));
    assert_eq!(
        stream.point(false).tail,
        Some(Tail::Undelimitable {
            offset: 0,
            length: bytes.len() as u64,
        })
    );
}

#[test]
fn a_pending_frame_charges_before_recovery_and_only_once() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"before loss", None).unwrap();
    let mut input = writer.into_inner();
    let header = Item::first(&input).unwrap().unwrap().bytes().len();
    let pending = Item::first(&input[header..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let decoded = pending
        .read_field(FrameField::DecodedLength)
        .uint()
        .unwrap();
    assert_ne!(decoded, 0);
    let identifier = header + pending.start(FrameField::Identifier);
    assert_eq!(input[identifier..identifier + 2], [0x58, 32]);
    input[identifier + 2] ^= 1;

    let source = include_bytes!("../../../../tests/fixtures/v2/P1/resync-cosigned-not-scanned.bin");
    let offset = 542;
    let opener = Item::first(&source[offset..]).unwrap().unwrap();
    let decision = input.len() + crate::v2::RESYNC_MAX_BYTES;
    input.push(0xff);
    input.resize(offset, 0);
    input.extend_from_slice(opener.bytes());
    while input.len() < decision {
        input.extend_from_slice(&[0x82, 3, 1]);
    }
    let total = decoded + crate::v2::RESYNC_MAX_BYTES as u64;
    for limit in [total - 1, total] {
        let mut capacity = ReadCapacity::default();
        capacity.payload.decoded_bytes_per_read = limit;
        let mut stream = Stream::new(capacity);
        let mut refusal = None;
        let mut recovered = None;
        for part in input.chunks(23) {
            stream
                .feed(part, |event| match event {
                    Event::RecoveryCapacity { offset, count } => {
                        refusal = Some((offset, count));
                    }
                    Event::Recovered { opener, .. } => recovered = Some(opener),
                    _ => {}
                })
                .unwrap();
        }
        if limit < total {
            assert_eq!(refusal, Some((offset as u64, total)));
            assert_eq!(recovered, None);
        } else {
            assert_eq!(refusal, None);
            assert_eq!(recovered, Some(offset as u64));
            assert_eq!(stream.context.payload.charged(), total);
            assert!(!stream.context.payload.total_refused());
        }
    }
}

#[test]
fn resync_past_checks_the_original_file_prefix_across_chunks() {
    let bytes =
        include_bytes!("../../../../tests/fixtures/v2/P1/resync-past-not-checked-count.bin");
    let mut damaged = *bytes;
    damaged[0] = 0xff;
    let cases = [
        (
            bytes.as_slice(),
            209,
            u64::MAX,
            ResyncReach::Walked,
            ResyncPast::Matches,
        ),
        (
            bytes.as_slice(),
            209,
            208,
            ResyncReach::Walked,
            ResyncPast::NotChecked,
        ),
        (
            damaged.as_slice(),
            209,
            u64::MAX,
            ResyncReach::Scanned,
            ResyncPast::Differs,
        ),
        (
            &bytes[209..],
            0,
            u64::MAX,
            ResyncReach::Walked,
            ResyncPast::NotChecked,
        ),
    ];
    for (input, at, limit, reach, past) in cases {
        let mut capacity = ReadCapacity::default();
        capacity.payload.decoded_bytes_per_read = limit;
        for width in [1, 23, input.len()] {
            let mut stream = Stream::new(capacity);
            let mut openers = Vec::new();
            for piece in input.chunks(width) {
                stream
                    .feed(piece, |event| {
                        if let Event::Opener(SegmentOpener {
                            offset,
                            resync: Some(resync),
                            ..
                        }) = event
                        {
                            openers.push((offset, resync));
                        }
                    })
                    .unwrap();
            }
            assert_eq!(
                openers,
                [(
                    at,
                    Resynchronization {
                        declared_offset: 209,
                        reach,
                        past
                    }
                )]
            );
        }
    }
}

#[test]
fn declared_end_is_observational_and_item_and_source_stops_are_distinct() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"unit", None).unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    let opener = Item::first(&bytes).unwrap().unwrap().bytes().len();
    let blob = Item::first(&bytes[opener..])
        .unwrap()
        .unwrap()
        .bytes()
        .len();
    let last_prefix = bytes.len() - 1;
    let mut cursor = ResultCursor::default();
    let mut stream = Stream::new(ReadCapacity::default());
    stream.feed(&bytes[..last_prefix], |_| {}).unwrap();
    assert_eq!(stream.point(false).tail, None);
    assert_eq!(
        stream.point(true).tail,
        Some(Tail::Torn {
            offset: (opener + blob) as u64,
            length: (last_prefix - opener - blob) as u64,
        })
    );
    assert_eq!(stream.point(true).committed_frames, 0);
    let boundary = (opener + blob) as u64;
    assert!(
        stream
            .result_delta(false, &mut cursor, |_| {})
            .unwrap()
            .iter()
            .any(|change| change == PointChange::SegmentEnd(Some(boundary)))
    );
    assert!(
        stream
            .result_delta(true, &mut cursor, |_| {})
            .unwrap()
            .iter()
            .any(|change| change == PointChange::Tail(stream.point(true).tail))
    );
    stream.feed(&bytes[last_prefix..], |_| {}).unwrap();
    let delta = stream.result_delta(false, &mut cursor, |_| {}).unwrap();
    assert!(delta.iter().any(|change| change == PointChange::Tail(None)));
    assert!(delta.iter().any(|change| change == PointChange::LeftOut(0)));
    assert!(
        delta
            .iter()
            .any(|change| change == PointChange::CommittedFrames(2))
    );
    assert!(
        delta
            .iter()
            .any(|change| change == PointChange::SegmentEnd(Some(bytes.len() as u64)))
    );
    assert_eq!(stream.point(true).committed_frames, 2);
    assert_eq!(stream.point(true).tail, None);

    let mut failed = Stream::new(ReadCapacity::default());
    failed.feed(&bytes[..=opener], |_| {}).unwrap();
    failed.read_failed(17);
    assert_eq!(
        failed.point(true).tail,
        Some(Tail::ReadFailed {
            offset: opener as u64 + 1,
            length: 17
        })
    );
    assert!(!failed.point(true).end);
    assert_eq!(failed.point(true).left_out, 0);
    assert_eq!(failed.point(true).segment_end, Some(opener as u64));

    let mut damaged = Stream::new(ReadCapacity::default());
    damaged.feed(&bytes[..opener], |_| {}).unwrap();
    damaged.feed(&[0xff], |_| {}).unwrap();
    assert_eq!(damaged.point(false).left_out, 0);
    assert_eq!(damaged.point(false).segment_end, Some(opener as u64));
    damaged.read_failed(17);
    let end = damaged.end_point().unwrap();
    assert_eq!(end.file_end, FileEnd::NotRead);
    assert_eq!(end.left_out, 0);
    assert_eq!(end.segment_end, Some(opener as u64));

    let mut capped = Stream::new(ReadCapacity {
        items: 1,
        ..ReadCapacity::default()
    });
    capped.feed(&bytes, |_| {}).unwrap();
    assert_eq!(capped.end_point().unwrap().segment_end, Some(opener as u64));
    assert_eq!(
        capped.point(false).tail,
        Some(Tail::ItemCount {
            offset: opener as u64,
            length: (bytes.len() - opener) as u64,
            count: 2,
        })
    );
}

#[test]
fn visibility_distinguishes_unfolded_and_unauthenticated_suppressions() {
    let bytes = include_bytes!("../../../../tests/fixtures/v2/P7/idx-suppress.true.bin");
    let opener_end = Item::first(bytes).unwrap().unwrap().bytes().len();
    let mut offset = opener_end;
    let (end, identifier) = loop {
        let item = Item::first(&bytes[offset..]).unwrap().unwrap();
        let frame = item.frame().unwrap().unwrap();
        if frame.read_field(FrameField::FrameType).uint().unwrap() == FrameType::Suppress as u64 {
            break (
                offset + item.bytes().len(),
                offset + frame.start(FrameField::Identifier) + 2,
            );
        }
        offset += item.bytes().len();
    };
    let mut stream = Stream::new(ReadCapacity::default());
    let mut cursor = ResultCursor::default();
    stream.feed(&bytes[..end], |_| {}).unwrap();
    let complete = Visibility::Complete {
        unauthenticated_suppress: 1,
    };
    let live = stream.result_delta(false, &mut cursor, |_| {}).unwrap();
    assert!(
        live.iter()
            .any(|change| change == PointChange::Visibility(complete))
    );

    let mut broken = bytes[..end].to_vec();
    broken[identifier] ^= 1;
    stream.feed(&broken, |_| {}).unwrap();
    let incomplete = Visibility::Incomplete {
        unfolded_suppress: 1,
        unopened_sealed: 0,
        unauthenticated_suppress: 1,
    };
    assert_eq!(stream.point(false).visibility, incomplete);
    let observed = stream.result_delta(true, &mut cursor, |_| {}).unwrap();
    assert!(
        observed
            .iter()
            .any(|change| change == PointChange::Visibility(incomplete))
    );

    let mut unreadable = Stream::new(ReadCapacity::default());
    unreadable
        .feed(&[0x87, 1, 2, 3, 1, 0x81, 1, 0x81, 1, 0], |_| {})
        .unwrap();
    unreadable.feed(&bytes[opener_end..end], |_| {}).unwrap();
    assert_eq!(
        unreadable.end_point().unwrap().visibility,
        Visibility::Incomplete {
            unfolded_suppress: 1,
            unopened_sealed: 0,
            unauthenticated_suppress: 0,
        }
    );
}

#[test]
fn a_held_healing_witness_updates_visibility_before_arrivals() {
    let source = include_bytes!("../../../../tests/fixtures/v2/P7/idx-suppress.true.bin");
    let mut offset = Item::first(source).unwrap().unwrap().bytes().len();
    let (suppression_end, identifier) = loop {
        let item = Item::first(&source[offset..]).unwrap().unwrap();
        let frame = item.frame().unwrap().unwrap();
        if frame.read_field(FrameField::FrameType).uint().unwrap() == FrameType::Suppress as u64 {
            break (
                offset + item.bytes().len(),
                offset + frame.start(FrameField::Identifier) + 2,
            );
        }
        offset += item.bytes().len();
    };
    let witness = Item::first(&source[suppression_end..]).unwrap().unwrap();
    let mut bytes = source[..suppression_end + witness.bytes().len()].to_vec();
    bytes[identifier] ^= 1;
    *bytes.last_mut().unwrap() = 0;

    let mut stream = Stream::new(ReadCapacity::default());
    let mut cursor = ResultCursor::default();
    stream.feed(&bytes[..suppression_end], |_| {}).unwrap();
    let first = stream.result_delta(false, &mut cursor, |_| {}).unwrap();
    assert!(first.iter().any(|change| change
        == PointChange::Visibility(Visibility::Incomplete {
            unfolded_suppress: 1,
            unopened_sealed: 0,
            unauthenticated_suppress: 0,
        })));

    stream
        .feed(&bytes[suppression_end..], |event| {
            assert!(!matches!(event, Event::Fold(..) | Event::Arrival(..)));
        })
        .unwrap();
    let mut frames = Vec::new();
    let visible = Visibility::Complete {
        unauthenticated_suppress: 1,
    };
    let live = stream
        .result_delta(false, &mut cursor, |change| {
            let FrameFoldChange::Set(frame) = change else {
                panic!("the newly held prefix reports frame states");
            };
            frames.push((frame.checks.link, frame.state));
        })
        .unwrap();
    assert!(
        live.iter()
            .any(|change| change == PointChange::Visibility(visible))
    );
    assert_eq!(frames[0], (LinkState::Healed, FrameFold::Folded));
    assert_eq!(stream.end_point().unwrap().visibility, visible);
}

#[test]
fn a_keys_frame_above_the_header_is_forbidden_without_changing_visibility() {
    let bytes = include_bytes!("../../../../tests/fixtures/v2/P8/frame-value-above-header.bin");
    let mut stream = Stream::new(ReadCapacity::default());
    let mut findings = Vec::new();
    stream
        .feed(bytes, |e| {
            if let Event::Fold(frame) = e
                && let Some(wire) = frame.findings.wire
            {
                findings.push((frame.position, wire.reason));
            }
        })
        .unwrap();
    stream
        .result_delta(true, &mut ResultCursor::default(), |change| {
            if let FrameFoldChange::Set(frame) = change
                && let Some(wire) = frame.findings.wire
            {
                findings.push((frame.position, wire.reason));
            }
        })
        .unwrap();
    assert_eq!(findings, [(1, MalformedReason::ForbiddenCombination)]);
    let point = stream.end_point().unwrap();
    assert_eq!(point.left_out, 1);
    assert_eq!(point.visibility, Visibility::default());
    let crate::v2::ReadGraph::Second(whole) =
        crate::v2::read(bytes, ReadCapacity::default()).unwrap()
    else {
        panic!("v2")
    };
    assert_eq!(whole.visibility, point.visibility);
    assert!(whole.frame_failures.iter().any(|f| matches!(f.failure,ReadFailure::Wire(w) if w.reason==MalformedReason::ForbiddenCombination)));
}

#[test]
fn stream_projection_delivers_terms_then_rows_then_suppression_entries() {
    let bytes = include_bytes!("../../../../tests/fixtures/v2/P7/idx-suppress.true.bin");
    let mut expected_values = None;
    for chunk in [1, 69, bytes.len()] {
        let mut stream = Stream::new(ReadCapacity::default());
        let mut arrivals = Vec::new();
        let mut frames = 0;
        let mut values = Vec::new();
        for part in bytes.chunks(chunk) {
            stream
                .feed(part, |event| match event {
                    Event::Opener(SegmentOpener {
                        segment,
                        offset,
                        state: OpenerState::Readable {registry, ..},
                        resync,
                        ..
                    }) => {
                        assert_eq!((segment, offset, registry), (0, 0, NonZeroU64::MIN));
                        assert_eq!(resync, None);
                    }
                    Event::Provisional {
                        segment,
                        position,
                        link,
                    } => {
                        assert_eq!((segment, link.state), (0, LinkState::Broken));
                        assert!(position > 0);
                    }
                    Event::Frame {
                        segment,
                        position,
                        link,
                        commit,
                        unknown_type,
                        stopped,
                        stored,
                        ..
                    } => {
                        assert_eq!(segment, 0);
                        assert!(position > 0);
                        assert_eq!(unknown_type, None);
                        assert!(!stopped);
                        assert_eq!(stored, None);
                        if link.effective_identifier.is_some() {
                            frames += 1;
                        }
                        if let Some(commit) = commit {
                            assert!(commit.valid);
                        }
                    }
                    Event::Identifier(arrival, digest) => {
                        assert_ne!(digest, [0; DIGEST_LENGTH]);
                        arrivals.push(arrival);
                    }
                    Event::Sealing(notice) => panic!("unexpected sealing evidence {notice:?}"),
                    Event::IndexMismatch { segment, position, claim } => {
                        panic!("unexpected {claim:?} mismatch at {segment}/{position}");
                    }
                    Event::IndexClaim(arrival, kind, value) => {
                        assert_eq!(arrival.index, kind as u64);
                        assert_ne!(value, []);
                        arrivals.push(arrival);
                    }
                    Event::Arrival(arrival, value) => {
                        let view = match value {
                            Value::Term(id, Some(TermValue::Resolved(ResolvedTerm { handle, term, .. }))) => {
                                format!("{id} {handle:?} {term:?}")
                            }
                            Value::Term(id, Some(TermValue::ByReference(value))) => {
                                format!("{id} {value:?}")
                            }
                            Value::Term(id, None) => format!("{id} unreadable"),
                            Value::Row(RowValue::Typed(row)) => {
                                assert!(matches!(
                                    row,
                                    TypedRow::Quad(
                                        [_, TermValue::Resolved(ResolvedTerm { term: crate::v2::Term::Iri(_), .. }), _],
                                        None
                                    )
                                ));
                                assert_eq!(arrival.status, ArrivalStatus::Folded);
                                format!("{row:?}")
                            }
                            Value::Row(RowValue::Encoded(row)) => {
                                panic!("the fixture admits its row {row:?}");
                            }
                            Value::Entry(entry) => format!("{entry:?}"),
                            Value::Binding(binding) => format!("{binding:?}"),
                            Value::Blob(record) => format!("{record:?}"),
                        };
                        values.push(view);
                        arrivals.push(arrival);
                    }
                    Event::Content {
                        segment,
                        position,
                        checks,
                    } => {
                        assert_eq!(segment, 0);
                        assert!(position > 0);
                        assert_eq!(checks.unit_mismatches, 0);
                    }
                    Event::Parity {
                        segment,
                        position,
                        finding,
                    } => {
                        panic!(
                            "unexpected parity finding at {segment}/{position}: {finding:?}"
                        );
                    }
                    Event::UnprotectedTail { .. } => {
                        panic!("the fixture makes no parity claim");
                    }
                    Event::UncommittedTail { .. } | Event::SegmentClosed(_) => {
                        panic!("the fixture does not close a segment during feed");
                    }
                    Event::Recovered { .. } | Event::RecoveryCapacity { .. } | Event::SegmentRecoveryRefusal(_) => {
                        panic!("intact input needs no recovery");
                    }
                    Event::Fold(FrameFoldResult { segment, position, state, .. }) => {
                        assert_eq!(segment, 0);
                        assert!(position > 0);
                        assert!(matches!(state, FrameFold::Folded | FrameFold::NotContent));
                    }
                    Event::MalformedContent { segment, position, cause } => {
                        panic!("malformed content at {segment}/{position}: {cause:?}");
                    }
                    Event::UnknownContent { segment, position, kind, offset } => {
                        panic!("unknown content {kind:?} at {segment}/{position}, byte {offset}");
                    }
                    Event::FormedCapacity { .. } => panic!("the fixture fits the formed byte budget"),
                    Event::Opener(opener) => {
                        panic!("unreadable opener {opener:?}");
                    }
                    Event::Opaque { segment, position, offset, reason } => {
                        panic!("intact input has an opaque item at {segment}/{position}, byte {offset}: {reason:?}");
                    }
                    Event::ItemFinding(_) | Event::UnknownItem { .. } | Event::SnapshotPublication { .. } => panic!("this fixture has neither an unknown item nor a snapshot publication"),
                    Event::FoldReplaced(_) => panic!("the fixture has no misplaced carrier"),
                    Event::Signatures { .. } => panic!("the fixture has no signatures"),
                    Event::Profile(finding) => panic!("the fixture has no profile: {finding:?}"),
                    Event::Storage { segment, finding } => {
                        panic!("unexpected storage finding in segment {segment}: {finding:?}");
                    }
                })
                .unwrap();
        }
        assert_eq!(
            frames,
            arrivals
                .iter()
                .filter(|arrival| arrival.kind == ArrivalKind::Frame)
                .count()
        );
        if let Some(expected) = &expected_values {
            assert_eq!(&values, expected);
        } else {
            expected_values = Some(values);
        }
        let kinds: Vec<_> = arrivals
            .iter()
            .map(|arrival| arrival.kind)
            .filter(|kind| {
                matches!(
                    kind,
                    ArrivalKind::Term | ArrivalKind::Row | ArrivalKind::Suppression
                )
            })
            .collect();
        let split = kinds.partition_point(|kind| *kind == ArrivalKind::Term);
        assert!(split > 0);
        assert_eq!(
            &kinds[split..],
            [ArrivalKind::Row, ArrivalKind::Row, ArrivalKind::Suppression]
        );
    }
}

#[test]
fn forward_classifies_long_headers_and_resumes_at_the_next_opener() {
    use purrdf_lex::cbor::head;

    let mut start = SegmentWriter::new(Vec::new()).unwrap();
    start.add_blob(b"before the long opener", None).unwrap();
    start.add_commit().unwrap();
    let start = start.into_inner();
    let mut after = SegmentWriter::new(Vec::new()).unwrap();
    for _ in 0..64 {
        after.add_blob(b"after the long opener", None).unwrap();
    }
    let after = after.into_inner();
    assert!(after.len() > crate::v2::RESYNC_MAX_BYTES);
    let mut limits = ReadCapacity::default();
    limits.payload.stored_bytes_per_frame = 128;

    for (hash, length, ordinal, expected) in [
        (1, 32, 1, 0),
        (2, 32, 1, 2),
        (1, 8_192, 1, 1),
        (2, 8_192, 1, 2),
        (2, 8_192, 0, 3),
    ] {
        let mut bytes = start.clone();
        bytes.extend_from_slice(&[0x87, 1, 2, 4, hash, 0x82, 2, 3, 0x81, 1, 0x82, 2, 0x82]);
        head::push_head(&mut bytes, head::BYTES, length);
        bytes.resize(bytes.len() + length as usize, 0);
        let ordinal_at = bytes.len() - start.len();
        bytes.push(ordinal);
        let opener_end = bytes.len();
        bytes.extend_from_slice(&after);
        if length > crate::v2::RESYNC_MAX_BYTES as u64 {
            let mut prefix = Stream::new(limits);
            prefix.feed(&bytes[..opener_end], |_| {}).unwrap();
            let end = prefix.end_point().unwrap();
            assert_eq!(end.committed_frames, 0);
            assert_eq!(end.file_end, FileEnd::NoCommit);
            assert!(end.authentication.is_none());
        }
        for width in [1, bytes.len()] {
            let mut stream = Stream::new(limits);
            let mut outcome = None;
            let mut resumed = false;
            for chunk in bytes.chunks(width) {
                stream
                    .feed(chunk, |event| match event {
                        Event::Opener(SegmentOpener {
                            segment: 1,
                            state: OpenerState::Readable { .. },
                            ..
                        }) => outcome = Some(0),
                        Event::Opener(SegmentOpener {
                            segment: 1,
                            state:
                                OpenerState::LinksUnavailable {
                                    hash_algorithm: code,
                                    profile,
                                    lineage_ordinal,
                                    ..
                                },
                            ..
                        }) => {
                            assert_eq!(profile, NonZeroU64::new(3));
                            assert_eq!(lineage_ordinal, NonZeroU64::new(1));
                            outcome = Some(code.get());
                        }
                        Event::Opener(SegmentOpener {
                            segment: 1,
                            state: OpenerState::Unreadable(cause),
                            ..
                        }) if cause.reason == MalformedReason::WrongLength => outcome = Some(1),
                        Event::Opener(SegmentOpener {
                            segment: 1,
                            state: OpenerState::Unreadable(cause),
                            ..
                        }) if cause.reason == MalformedReason::OutOfRange => {
                            assert_eq!(cause.offset, ordinal_at);
                            outcome = Some(3);
                        }
                        Event::Frame { segment: 2, .. } => resumed = true,
                        _ => {}
                    })
                    .unwrap();
            }
            assert_eq!(
                outcome,
                Some(expected),
                "hash={hash} length={length} width={width}"
            );
            assert!(resumed, "hash={hash} length={length} width={width}");
        }
    }
}

#[test]
fn forward_reports_the_first_resync_violation_within_the_byte_limit() {
    use purrdf_lex::cbor::head;

    let source =
        include_bytes!("../../../../tests/fixtures/v2/P1/resync-order-decision-point.forward.bin");
    let opener = Item::first(source).unwrap().unwrap().bytes();
    let marker = crate::v2::header::ResyncMarker::BYTES;
    let mut prefix = marker.to_vec();
    prefix.extend([1, 1, 0x81, 1, 0x81, 1, 0, 0x81, 1, 0x81, 0x82, 9]);

    let cap = crate::v2::RESYNC_MAX_BYTES;
    let mut limits = ReadCapacity::default();
    limits.payload.stored_bytes_per_frame = 0;
    for (length, invalid_byte, expected) in [
        (3_000, None, None),
        (
            5_000,
            Some(10),
            Some(WireError::new(MalformedReason::WrongType, prefix.len())),
        ),
        (
            5_000,
            Some(4_500),
            Some(WireError::new(MalformedReason::OutOfRange, cap)),
        ),
    ] {
        let mut resync = prefix.clone();
        head::push_head(&mut resync, head::TEXT, length);
        let start = resync.len();
        resync.resize(start + length as usize, b'a');
        if let Some(invalid_byte) = invalid_byte {
            resync[start + invalid_byte] = 0xff;
        }
        head::push_head(&mut resync, head::BYTES, 32);
        resync.extend([0; 32]);
        let whole = Item::first(&resync).unwrap().unwrap();
        assert_eq!(Header::decode_resync(whole).err(), expected);

        let mut bytes = opener.to_vec();
        let resync_length = resync.len() as u64;
        bytes.extend(resync);
        bytes.extend(opener);
        head::push_head(&mut bytes, head::BYTES, cap as u64);
        bytes.resize(bytes.len() + cap, 0);
        for width in [1, bytes.len()] {
            let mut stream = Stream::new(limits);
            let mut unreadable = None;
            let mut readable = Vec::new();
            for chunk in bytes.chunks(width) {
                stream
                    .feed(chunk, |event| match event {
                        Event::Opener(
                            opener @ SegmentOpener {
                                segment: 1,
                                state: OpenerState::Unreadable(cause),
                                ..
                            },
                        ) => {
                            assert_eq!(opener.length, resync_length);
                            let mut encoded = Vec::new();
                            opener.write_read_result_fields(&mut encoded).unwrap();
                            assert_eq!(
                                encoded,
                                [0x85, 2, 1, 0xf5, 1, 0, 0x81, 1, 0x81, 1, 0x81, 1, 0x81, 1]
                            );
                            unreadable = Some(cause);
                        }
                        Event::Opener(SegmentOpener {
                            segment,
                            state: OpenerState::Readable { .. },
                            ..
                        }) => readable.push(segment),
                        _ => {}
                    })
                    .unwrap();
            }
            assert_eq!(unreadable, expected, "length={length}, width={width}");
            if expected.is_some() {
                assert_eq!(readable, [0, 2]);
            } else {
                assert_eq!(readable, [0, 1, 2]);
            }
        }
    }
}

#[test]
fn oversized_fixed_fields_keep_frame_diagnostics_and_block_blob_publication() {
    use crate::v2::forward::{BlobArchiveError, read_committed_blob};
    use std::io::Cursor;
    use std::num::NonZeroUsize;

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"x", None).unwrap();
    writer.add_commit().unwrap();
    writer.add_commit().unwrap();
    let valid = writer.into_inner();
    let mut last = 0;
    while let Some(item) = Item::first(&valid[last..]).unwrap() {
        if last + item.bytes().len() == valid.len() {
            break;
        }
        last += item.bytes().len();
    }
    let frame = Item::first(&valid[last..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let mut limits = ReadCapacity::default();
    limits.payload.stored_bytes_per_frame = 64;
    let name = crate::v2::ValueName::of(b"x");
    let extract = |bytes: &[u8]| {
        read_committed_blob(
            bytes,
            Cursor::new(Vec::new()),
            std::io::sink(),
            name,
            limits,
            NonZeroUsize::MIN,
            &mut [0],
        )
    };
    assert_eq!(extract(&valid).unwrap(), name);

    for field in [FrameField::Critical, FrameField::Identifier] {
        let start = frame.start(field);
        let reason = if field == FrameField::Identifier {
            MalformedReason::WrongLength
        } else {
            MalformedReason::WrongType
        };
        for length in [129_u16, 5000] {
            let mut bytes = valid[..last + start].to_vec();
            purrdf_lex::cbor::head::push_head(
                &mut bytes,
                purrdf_lex::cbor::head::BYTES,
                u64::from(length),
            );
            bytes.resize(bytes.len() + usize::from(length), 0);
            bytes.extend_from_slice(&valid[last + start + frame.field(field).len()..]);
            assert!(
                matches!(extract(&bytes), Err(BlobArchiveError::Wire { cause, .. }) if (cause.reason, cause.offset) == (reason, start))
            );
            for width in [1, bytes.len()] {
                let mut stream = Stream::new(limits);
                let mut findings = Vec::new();
                for chunk in bytes.chunks(width) {
                    stream
                        .feed(chunk, |event| {
                            if let Event::Fold(frame) = event
                                && let Some(cause) = frame.findings.wire
                            {
                                findings.push(cause);
                            }
                        })
                        .unwrap();
                }
                stream
                    .result_delta(true, &mut ResultCursor::default(), |change| {
                        if let FrameFoldChange::Set(frame) = change
                            && let Some(cause) = frame.findings.wire
                        {
                            findings.push(cause);
                        }
                    })
                    .unwrap();
                assert_eq!(
                    findings,
                    [WireError::new(reason, start)],
                    "{field:?} {length} {width}"
                );
            }
        }
    }
}

#[test]
fn parity_after_a_late_transparency_flag_uses_the_selected_span() {
    use std::io::Read;

    use purrdf_zstd::decoding::FrameSequence;

    let ordinary = include_bytes!(
        "../../../../tests/fixtures/v2/P7/stream-parity-late-transparency.ordinary.bin.zst"
    );
    let transparent = include_bytes!(
        "../../../../tests/fixtures/v2/P7/stream-parity-late-transparency.transparent.bin.zst"
    );
    let mut limits = ReadCapacity::default();
    limits.payload.stored_bytes_per_frame = 32_768;
    for (packed, mismatches) in [(ordinary.as_slice(), 2), (transparent.as_slice(), 1)] {
        let mut input = Vec::new();
        FrameSequence::new(packed, None)
            .unwrap()
            .read_to_end(&mut input)
            .unwrap();
        for (cut, width) in [(0, input.len()), (4_434_186, 7117)] {
            let mut stream = Stream::new(limits);
            let mut parity = Vec::new();
            let mut observe = |event: Event<'_>| {
                if let Event::Parity { finding, .. } = event {
                    parity.push(finding);
                }
            };
            let (before_flag, rest) = input.split_at(cut);
            for part in before_flag.chunks(width) {
                stream.feed(part, &mut observe).unwrap();
            }
            if cut != 0 {
                assert_eq!(
                    stream.end_point().unwrap().tail,
                    Some(Tail::Torn {
                        offset: 240_000,
                        length: 4_194_186
                    })
                );
            }
            for part in rest.chunks(width) {
                stream.feed(part, &mut observe).unwrap();
            }
            let end = stream
                .observe_end(&mut |frame| {
                    parity.extend(frame.findings.parity.into_iter().flatten());
                })
                .unwrap();
            assert_eq!(parity, [ParityFindingKind::DataMismatch(mismatches)]);
            assert_eq!(end.point.unprotected_tail, None);
        }
    }
}

/// Recovery over adjacent failed items costs their own bytes and one
/// lookahead, not one lookahead per item: the byte steps spent walking,
/// scanning and replaying held input grow by a small constant for each
/// added failed one-byte item, far below the 4 KiB lookahead.
#[test]
fn adjacent_failed_items_cost_their_bytes_and_one_lookahead() {
    let opener = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    let steps = |count: usize, byte: u8| {
        let mut input = opener.clone();
        input.extend(std::iter::repeat_n(byte, count));
        let mut stream = Stream::new(ReadCapacity::default());
        for chunk in input.chunks(4096) {
            stream.feed(chunk, |_| {}).unwrap();
        }
        stream.recovery_steps
    };
    for byte in [0x00_u8, 0x40, 0xf6] {
        let short = steps(16 * 1024, byte);
        let long = steps(32 * 1024, byte);
        assert!(
            long - short <= 64 * 16 * 1024,
            "{byte:#04x}: {short} steps for 16 KiB, {long} for 32 KiB"
        );
    }
}

/// A sealed frame behind a lost item is opened, and its recipient wrap
/// unwrapped, once for every boundary a loss stays pending across, however
/// many frames follow the loss and however often the end is observed: the
/// ledger of the live credit holds the outcome of each evaluation, so a
/// replay of the recovery prefix neither charges nor evaluates it again.
#[test]
fn a_sealed_frame_behind_a_loss_is_opened_once_across_its_boundaries() {
    use crate::cose::SigningKeyRef;
    use crate::v2::sealing::{RecipientInput, RecipientSecretKey, SealingInputs, SegmentKey};
    use crate::v2::{
        Audience, CompositeSigning, Line, RdfFold, RecipientWriter, Term, WrapRecipient,
    };

    let graph = |iri: &str| {
        let mut fold = RdfFold::default();
        let id = fold.intern_term(Term::Iri(iri.into())).unwrap();
        fold.add_line(Line::EmptyGraph(id)).unwrap();
        fold
    };
    let seed = [0x53; 32];
    let secret = RecipientSecretKey::from_seed(&seed);
    let randomness = [0x23; 64];
    let recipients = [WrapRecipient {
        public: secret.public_key(),
        randomness: &randomness,
    }];
    let key = SegmentKey::from_bytes([0x5a; 32]);
    let audience = [0x33; 32];
    let signing = crate::cose::composite::SigningKey::from_bytes(&[42; 64]).unwrap();
    let signers = [SigningKeyRef::Composite(&signing)];
    let sealing = SealingInputs::new(
        &[],
        &[RecipientInput {
            suite: 1,
            id: secret.public_key().identifier(),
            seed: &seed,
        }],
    )
    .unwrap();
    let evaluations = |behind: usize, chunk: Option<usize>| {
        let mut writer = RecipientWriter::new(Vec::new()).unwrap();
        writer
            .add_audience(Audience {
                id: audience,
                context: b"release/1",
                key: &key,
                recipients: &recipients,
            })
            .unwrap();
        writer
            .add_public_rdf(&graph("https://example.org/lost"))
            .unwrap();
        let mut uses = 0u64;
        writer
            .add_private_rdf(&audience, &graph("https://example.org/private"), || {
                uses += 1;
                Ok(uses - 1)
            })
            .unwrap();
        for ordinal in 0..behind {
            writer
                .add_public_rdf(&graph(&format!("https://example.org/public/{ordinal}")))
                .unwrap();
        }
        writer
            .add_signed_commit_with_mode(&signers, CompositeSigning::Deterministic)
            .unwrap();
        let mut bytes = writer.into_inner();
        let mut at = 0;
        let mut lost = 0;
        for _ in 0..3 {
            at += Item::first(&bytes[at..]).unwrap().unwrap().bytes().len();
            lost = at;
        }
        bytes[lost - 1] = 0;
        let mut stream = Stream::with_work(
            ReadCapacity::default(),
            ReadWork::default(),
            SignatureInputs::default(),
            Some(&sealing),
        );
        let mut kept = 0;
        for part in bytes.chunks(chunk.unwrap_or(bytes.len())) {
            stream.feed(part, |_| {}).unwrap();
            kept = kept.max(stream.context.work.credit().ledger_len());
        }
        assert!(
            chunk.is_none() || kept > 0,
            "a pending loss keeps its operations"
        );
        assert_eq!(
            stream.context.work.credit().ledger_len(),
            0,
            "a decided loss releases them"
        );
        let after_feed = stream.context.work.credit().evaluations();
        for _ in 0..2 {
            stream.observe_end(&mut |_| {}).unwrap();
        }
        (after_feed, stream.context.work.credit().evaluations())
    };
    let runs =
        [(1, Some(1)), (6, Some(1)), (6, None)].map(|(behind, chunk)| evaluations(behind, chunk));
    let (fed, _) = runs[0];
    assert!(fed >= 2, "the unwrap and the opening are evaluated");
    for (behind_fed, observed) in runs {
        assert_eq!(
            behind_fed, fed,
            "frames behind the loss and chunking add no evaluation"
        );
        assert_eq!(
            observed, fed,
            "an observation of the end evaluates nothing again"
        );
    }
}

/// A read with no held frame and no pending loss keeps no operation: the
/// ledger holds only what a later boundary can reach, so a stream does not
/// grow with the frames it has read.
#[test]
fn a_settled_read_keeps_no_operation_in_its_ledger() {
    use crate::cose::SigningKeyRef;

    let key = crate::cose::composite::SigningKey::from_bytes(&[7; 64]).unwrap();
    let public = key.verifying_key().to_bytes();
    let key_id = crate::v2::signature::key_identifier(2, &public);
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    for _ in 0..4 {
        writer.add_blob(b"payload", None).unwrap();
        writer
            .add_signed_commit_with_mode(
                &[SigningKeyRef::Composite(&key)],
                crate::v2::CompositeSigning::Deterministic,
            )
            .unwrap();
    }
    let bytes = writer.into_inner();
    let mut stream = Stream::with_work(
        ReadCapacity::default(),
        ReadWork::default(),
        SignatureInputs::new(
            vec![key_id],
            vec![crate::v2::HeldKey {
                key_id,
                algorithm: 2,
                public_key: &public,
            }],
        ),
        None,
    );
    for part in bytes.chunks(1) {
        stream.feed(part, |_| {}).unwrap();
    }
    assert!(stream.context.work.credit().evaluations() >= 4);
    assert_eq!(stream.context.work.credit().ledger_len(), 0);
}

/// A frame decided before a held frame's fold stopped content is given the
/// verdict it would have been given after the stop: for every combination of
/// the inputs of the verdict, the stopped verdict equals the verdict computed
/// with the stop. A malformed frame, a broken link and a parity frame that is
/// not content keep their verdict, and every other verdict yields.
#[test]
fn a_frame_decided_before_a_stop_takes_the_verdict_it_would_take_after_it() {
    use crate::v2::forward::FrameFold;
    use crate::v2::forward::session::frame::stopped_fold;
    use crate::v2::link::LinkState;
    use crate::v2::parity::ParityPayload;
    use crate::v2::payload::PayloadRefusal;
    use crate::v2::{FrameType, UnknownFrameType};

    let kinds = [
        None,
        Some(FrameType::Sealed),
        Some(FrameType::Commit),
        Some(FrameType::Parity),
        Some(FrameType::Terms),
        Some(FrameType::Keys),
    ];
    let unknown = [
        None,
        Some(UnknownFrameType::Critical(99)),
        Some(UnknownFrameType::Noncritical(98)),
    ];
    let links = [
        None,
        Some(LinkState::Linked),
        Some(LinkState::Healed),
        Some(LinkState::Broken),
    ];
    let payloads = [
        ParityPayload::Verified,
        ParityPayload::Damaged,
        ParityPayload::Unchecked(PayloadRefusal::UnknownCodec(5)),
        ParityPayload::Unchecked(PayloadRefusal::DecodedSize(1)),
    ];
    let mut checked = 0;
    for kind in kinds {
        for unknown_type in unknown {
            for link in links {
                for malformed in [false, true] {
                    for payload in payloads {
                        for parity_unknown in [false, true] {
                            let verdict = |stopped| {
                                FrameFold::wire_checks(
                                    kind,
                                    unknown_type,
                                    link,
                                    malformed,
                                    payload,
                                    stopped,
                                    parity_unknown,
                                )
                            };
                            let plain_parity = kind == Some(FrameType::Parity) && !parity_unknown;
                            assert_eq!(
                                stopped_fold(verdict(false), plain_parity),
                                verdict(true),
                                "{kind:?} {unknown_type:?} {link:?} {malformed} {parity_unknown}"
                            );
                            checked += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(checked, 6 * 3 * 4 * 2 * 4 * 2);
}

#[test]
#[ignore = "requires the authenticated external GTS suite and a comparison job list"]
fn registry_three_forward_prefix_observations() {
    qualification::run_jobs(qualification::PREFIX_JOBS);
}
