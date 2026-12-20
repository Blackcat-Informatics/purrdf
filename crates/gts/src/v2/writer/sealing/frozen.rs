// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P8 private pack layout and key use under a registry 3 opener.

use super::{Audience, RecipientWriter, SealedWriteError};
use crate::v2::{
    CompositeSigning, PrivatePack, ReadFailure, ValueName,
    sealing::{InnerFrame, InnerKind, SegmentKey},
};

/// The member index completes the pack run. Invalid layouts consume no key use.
#[test]
fn private_packs_close_the_run_with_a_single_member_index() {
    let key = SegmentKey::from_bytes(std::array::from_fn(|i| i as u8));
    let id = [0x11; 32];
    let mut writer = RecipientWriter::new(Vec::new()).unwrap();
    writer
        .add_audience(Audience {
            id,
            key: &key,
            recipients: &[],
            context: b"file-1",
        })
        .unwrap();
    let mut bytes = vec![0x82, 0x81, 0x83, 1, 0x81, 0x58, 32];
    bytes.extend_from_slice(&ValueName::of(b"abc").digest);
    bytes.extend_from_slice(&[3, 0x43, b'a', b'b', b'c']);
    let original = bytes.clone();
    *bytes.last_mut().unwrap() ^= 1;
    assert!(matches!(
        PrivatePack::from_payload(&bytes),
        Err(ReadFailure::BlobDigest)
    ));
    let pack = PrivatePack::from_payload(&original).unwrap();
    let raw = InnerFrame {
        kind: InnerKind::Pack,
        content: &[0x82, 1, 3],
        payload: &original,
    };
    for kind in [InnerKind::Pack, InnerKind::Members] {
        assert!(matches!(
            writer.add_sealed(&id, InnerFrame { kind, ..raw }, || panic!(
                "raw index or pack spent a use"
            )),
            Err(SealedWriteError::PackLayout)
        ));
    }
    let mut use_count = 0;
    writer
        .add_private_packs(&id, std::slice::from_ref(&pack), || {
            let used = use_count;
            use_count += 1;
            Ok(used)
        })
        .unwrap();
    assert_eq!(use_count, 2);
    assert!(matches!(
        writer.add_private_packs(&id, &[pack], || panic!(
            "already indexed run spent another use"
        )),
        Err(SealedWriteError::PackLayout)
    ));
    writer
        .add_signed_commit_with_mode(&[], CompositeSigning::Deterministic)
        .unwrap();
    let wire = writer.into_inner();
    assert!(wire.starts_with(&crate::v2::snapshot::transport::HEADER));
    let key = std::array::from_fn(|i| i as u8);
    let inputs = crate::v2::sealing::SealingInputs::new(
        &[crate::v2::sealing::SegmentInput { id, key: &key }],
        &[],
    )
    .unwrap();
    let crate::v2::ReadGraph::Second(graph) = crate::v2::read_with_inputs(
        &wire,
        crate::v2::ReadLimits::default(),
        &crate::v2::SignatureInputs::default(),
        Some(&inputs),
    )
    .unwrap() else {
        panic!("expected a generation 2 segment")
    };
    assert!(graph.frame_failures.is_empty());
    assert_eq!(graph.sealed_member_findings, []);
    assert_eq!(graph.frame_wire.len(), 4);
}

/// A bad recipient, malformed opened row and refused rebuild each
/// affect integrity independently of registry or signature policy.
#[test]
fn secure_integrity_includes_recipient_entries_opened_payloads_and_rebuilds() {
    use crate::v2::{
        ReadLimits, SignatureInputs, WrapRecipient,
        sealing::{RecipientSecretKey, SealingInputs, SegmentInput},
        secure::{Code, Dimension, Policy, SecureStream, observe_whole},
    };
    let id = [0x11; 32];
    let secret = [0x42; 32];
    let key = SegmentKey::from_bytes(secret);
    let keys = SealingInputs::new(&[SegmentInput { id, key: &secret }], &[]).unwrap();
    let recipient = RecipientSecretKey::from_seed(&[0x53; 32]);
    let recipients = [WrapRecipient {
        public: recipient.public_key(),
        randomness: &[0x23; 64],
    }];
    let build = |context: &[u8], bad_wrap: bool, bad_rows: bool| {
        let mut writer = RecipientWriter::new(Vec::new()).unwrap();
        writer
            .add_audience(Audience {
                id,
                key: &key,
                recipients: &recipients,
                context,
            })
            .unwrap();
        if bad_wrap {
            // Shorten the wrapped key before the writer hashes its table.
            let super::Declaration::Pending { payload, .. } =
                &mut writer.keys.get_mut(&id).unwrap().declaration
            else {
                panic!()
            };
            let at = payload.0.len() - 49;
            assert_eq!(payload.0[at], 48);
            payload.0[at] = 47;
            payload.0.pop();
        }
        if bad_rows {
            // Authenticate a payload with one row where two are declared.
            writer
                .seal_record(
                    &id,
                    InnerFrame {
                        kind: InnerKind::EmptyGraphs,
                        content: &[0x81, 2],
                        payload: &[0x81, 0x81, 0],
                    },
                    || Ok(0),
                )
                .unwrap();
        } else {
            // Only the pack payload is input. The opener, member index,
            // sealing evidence and commit are produced together.
            let (_, payload) = super::record(include_bytes!(
                "../../../../tests/fixtures/v2/P4/rebuild-unit-after-recipe.pack-recipe-first.bin"
            ));
            let pack = PrivatePack::from_payload(&payload).unwrap();
            let mut uses = 0..;
            writer
                .add_private_packs(&id, &[pack], || Ok(uses.next().unwrap()))
                .unwrap();
        }
        writer
            .add_signed_commit_with_mode(&[], CompositeSigning::Deterministic)
            .unwrap();
        writer.into_inner()
    };
    let pack = build(b"pack", false, false);
    let wrap = build(b"wrap", true, false);
    let rows = build(b"rows", false, true);
    let policy = Policy::strict(&[[b'Z'; 32]], &[2]);
    for (bytes, capacity, held, opened, intact) in [
        (wrap.as_slice(), u64::MAX, None, false, false),
        (rows.as_slice(), u64::MAX, Some(&keys), false, false),
        (pack.as_slice(), 0, Some(&keys), true, false),
        (pack.as_slice(), u64::MAX, Some(&keys), true, true),
    ] {
        let mut limits = ReadLimits::default();
        limits.second_generation.rebuilt_bytes = capacity;
        let checkpoint = policy.issue_checkpoint(bytes).unwrap();
        let whole =
            observe_whole(bytes, limits, &SignatureInputs::default(), held, policy).unwrap();
        let mut stream = SecureStream::new(
            limits.second_generation,
            SignatureInputs::default(),
            held,
            policy,
        );
        for fragment in bytes.chunks(13) {
            stream.feed(fragment).unwrap();
        }
        // P7 §3.7 leaves forward rebuilds at not_run. Even a sound
        // opened recipe remains intact_unchecked under that access.
        let forward = stream.observe(true).unwrap();
        for (access, result, expected_intact) in [
            ("whole", whole.judge(None, &checkpoint).unwrap(), intact),
            ("forward", forward.judge(None, &checkpoint).unwrap(), false),
        ] {
            assert_eq!(
                result
                    .findings
                    .iter()
                    .any(|finding| finding.code == Code::SegmentNotIntact),
                !expected_intact,
                "{access}, capacity={capacity}, held={}, opened={opened}",
                held.is_some()
            );
            assert_eq!(
                result.sealed_content,
                if opened {
                    Dimension::Meets
                } else {
                    Dimension::DoesNotMeet
                },
                "{access}, capacity={capacity}, opened={opened}"
            );
        }
    }
}
