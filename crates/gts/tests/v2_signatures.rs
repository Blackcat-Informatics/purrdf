// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Signature precedence, coverage and trust through the generation 2 reader.

use purrdf_ed25519::{EncodedVerificationError, SigningKey};
use purrdf_gts::cose::{SigningKeyRef, composite};
use purrdf_gts::v2::{
    Authenticity, CoSignError, FileEnd, HeldKey, ReadCapacity, ReadGraph, ReadLimits,
    SegmentWriteError, SegmentWriter, SignatureInputs, SignatureInvalid, SignatureStatus,
    SignatureUnverified, SignatureWriteError, append_cosigned_commit, read,
    read_with_limits_and_signature_inputs, read_with_signature_inputs,
};
use purrdf_hash::{error::ErrorValue, hex};
use purrdf_lex::{cbor, json};
use purrdf_testkit::error_capture::Capture;

macro_rules! fixture {
    ($name:literal, $status:expr) => {
        (
            include_bytes!(concat!("fixtures/v2/P6/", $name, ".bin")).as_slice(),
            include_str!(concat!("fixtures/v2/P6/", $name, ".json")),
            $status,
        )
    };
}

fn inputs(decoded_result: &cbor::Value) -> SignatureInputs<'_> {
    let record = decoded_result.as_array().unwrap()[5].as_array().unwrap();
    let trusted = record[0]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_bytes().unwrap().try_into().unwrap())
        .collect();
    let held = record[1]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| {
            let key = value.as_array().unwrap();
            HeldKey {
                key_id: key[0].as_bytes().unwrap().try_into().unwrap(),
                algorithm: key[1].as_integer().unwrap().try_into().unwrap(),
                public_key: key[2].as_bytes().unwrap(),
            }
        })
        .collect();
    SignatureInputs::new(trusted, held)
}

fn pinned_report(case: &json::Value) -> cbor::Value {
    let report = hex::decode(case["read_result"].as_str().unwrap()).unwrap();
    cbor::decode(&report, cbor::Limits::default()).unwrap()
}

#[test]
fn signature_outcomes_follow_the_pinned_reader_vectors() {
    use EncodedVerificationError::{NonCanonicalScalar, SmallOrderKey};
    use SignatureInvalid::{CompositeClassical, CompositePostQuantum, Ed25519};
    use SignatureStatus::{Invalid, Valid};

    for (bytes, manifest, status) in [
        fixture!("ed25519-honest", Valid),
        fixture!(
            "ed25519-order-scalar-key",
            Invalid(Ed25519(NonCanonicalScalar))
        ),
        fixture!("ed25519-order-key-nonce", Invalid(Ed25519(SmallOrderKey))),
        fixture!("composite-honest", Valid),
        fixture!("composite-both", Invalid(CompositeClassical)),
        fixture!("composite-post-quantum", Invalid(CompositePostQuantum)),
        fixture!("cov-healed", Valid),
        fixture!("auth-commit-bad-count", Valid),
    ] {
        let manifest = json::read(manifest).unwrap();
        let case = &manifest["cases"].as_array().unwrap()[0];
        let report = pinned_report(case);
        let inputs = inputs(&report);
        let ReadGraph::Second(graph) =
            read_with_signature_inputs(bytes, ReadCapacity::default(), &inputs).unwrap()
        else {
            panic!("the vector uses generation 2");
        };
        let [frame] = graph.signatures.as_slice() else {
            panic!(
                "expected one signed frame in {}",
                manifest["name"].as_str().unwrap()
            );
        };
        let [actual] = frame.checks.as_slice() else {
            panic!("expected one signature on the frame");
        };
        let expected = case["result"]["result"].as_array().unwrap();
        assert_eq!(
            actual.status,
            status,
            "{}",
            manifest["name"].as_str().unwrap()
        );
        assert_eq!(actual.algorithm, expected[2].as_u64().unwrap());
        assert_eq!(
            actual.key_id,
            hex::decode_32(expected[3].as_str().unwrap()).unwrap()
        );
        assert_eq!(actual.coverage_first, expected[4].as_u64().unwrap());
        assert_eq!(actual.coverage_end, expected[5].as_u64().unwrap());
        assert_eq!(actual.authenticated, expected[6].as_bool().unwrap());
        if manifest["name"].as_str() == Some("auth-commit-bad-count") {
            let [(offset, commit)] = graph.invalid_commits.as_slice() else {
                panic!("expected a checked commit with a false count");
            };
            assert_eq!(*offset, frame.offset);
            assert!(!commit.count_matches);
            assert!(commit.root_matches);
        }
        let signed_segment = &graph.segment_authentication[0];
        if actual.authenticated {
            assert_eq!(signed_segment.authenticity, Authenticity::Authenticated);
            assert_eq!(signed_segment.authenticated_frames, 2);
        } else {
            assert_eq!(signed_segment.authenticity, Authenticity::Unauthenticated);
            assert_eq!(signed_segment.authenticated_frames, 0);
        }
    }
}

#[test]
fn signature_order_boundary_matches_in_whole_and_fragmented_reads() {
    use purrdf_gts::v2::forward::{Event, FrameFoldChange, PayloadVerdict, ResultCursor, Stream};
    use purrdf_gts::v2::{
        MalformedReason, PayloadOutcome, PayloadRefusal, PayloadUnchecked, ReadFailure,
    };

    let manifest = json::read(include_str!("fixtures/v2/P6/sig-order-prefix.json")).unwrap();
    for case in manifest["cases"].as_array().unwrap() {
        let (bytes, unordered) = match case["input_file"].as_str().unwrap() {
            "sig-order-prefix.byte-3373.bin" => (
                include_bytes!("fixtures/v2/P6/sig-order-prefix.byte-3373.bin").as_slice(),
                false,
            ),
            "sig-order-prefix.byte-3374.bin" => (
                include_bytes!("fixtures/v2/P6/sig-order-prefix.byte-3374.bin").as_slice(),
                true,
            ),
            name => panic!("unknown signature order fixture {name}"),
        };
        let report = pinned_report(case);
        let mut capacity = ReadCapacity::default();
        capacity.payload.stored_bytes_per_frame =
            case["capacity"]["stored_bytes_per_frame"].as_u64().unwrap();
        let oversized = capacity.payload.stored_bytes_per_frame == 64;
        let expected_count = if unordered || oversized { 0 } else { 3 };
        let ReadGraph::Second(graph) =
            read_with_signature_inputs(bytes, capacity, &inputs(&report)).unwrap()
        else {
            panic!("expected a generation 2 segment");
        };
        assert_eq!(
            graph
                .frame_failures
                .iter()
                .any(|entry| matches!(&entry.failure,
            ReadFailure::Wire(cause) if cause.reason == MalformedReason::UnorderedOrRepeated)),
            unordered
        );
        let [wire] = graph.frame_wire.as_slice() else {
            panic!("expected one retained frame");
        };
        assert_eq!(
            wire.payload,
            if oversized {
                PayloadOutcome::Unchecked(PayloadUnchecked::ExceedsCapacity)
            } else {
                PayloadOutcome::Verified
            }
        );
        let checks: Vec<_> = graph
            .signatures
            .iter()
            .flat_map(|frame| &frame.checks)
            .collect();
        assert_eq!(checks.len(), expected_count);
        assert!(
            checks.iter().all(
                |check| check.status == SignatureStatus::Invalid(SignatureInvalid::ValueLength)
            )
        );

        for width in [1, 3373, bytes.len()] {
            let mut stream = Stream::with_signatures(capacity, inputs(&report));
            let mut count = 0;
            let mut check_fold = |frame: &purrdf_gts::v2::forward::FrameFoldResult| {
                count += 1;
                assert_eq!(
                    frame.findings.wire.map(|cause| cause.reason),
                    unordered.then_some(MalformedReason::UnorderedOrRepeated)
                );
                assert_eq!(
                    matches!(
                        frame.checks.payload,
                        PayloadVerdict::Unchecked(PayloadRefusal::StoredSize(_))
                    ),
                    oversized
                );
                assert!(frame.signatures.iter().eq(checks.iter().copied()));
            };
            for chunk in bytes.chunks(width) {
                stream
                    .feed(chunk, |event| {
                        if let Event::Fold(frame) = event {
                            check_fold(&frame);
                        }
                    })
                    .unwrap();
            }
            stream
                .result_delta(true, &mut ResultCursor::default(), |change| {
                    if let FrameFoldChange::Set(frame) = change {
                        check_fold(frame);
                    }
                })
                .unwrap();
            assert_eq!(count, 1);
        }
    }
}

#[test]
fn caller_trust_changes_authentication_without_changing_signature_status() {
    let bytes = include_bytes!("fixtures/v2/P6/ed25519-honest.bin");
    let manifest = json::read(include_str!("fixtures/v2/P6/ed25519-honest.json")).unwrap();
    let case = &manifest["cases"].as_array().unwrap()[0];
    let report = pinned_report(case);
    let held = inputs(&report);
    let untrusted = SignatureInputs::new(Vec::new(), held.held_keys().to_vec());
    let ReadGraph::Second(graph) =
        read_with_limits_and_signature_inputs(bytes, ReadLimits::default(), &untrusted).unwrap()
    else {
        panic!("the vector uses generation 2");
    };
    let verified = graph.signatures[0].checks[0];
    assert_eq!(verified.status, SignatureStatus::Valid);
    assert!(!verified.authenticated);
    assert_eq!(graph.end, FileEnd::AtValidCommit);
    assert_eq!(
        graph.segment_authentication[0].authenticity,
        Authenticity::Unauthenticated
    );
    let ReadGraph::Second(graph) = read(bytes, ReadCapacity::default()).unwrap() else {
        panic!("the vector uses generation 2");
    };
    let unverified = graph.signatures[0].checks[0];
    assert_eq!(
        unverified.status,
        SignatureStatus::Unverified(SignatureUnverified::KeyNotHeld)
    );
    assert_eq!(unverified.coverage_first, unverified.coverage_end);
    assert!(!unverified.authenticated);
}

#[test]
fn a_signature_after_detached_recovery_covers_only_its_new_run() {
    let bytes = include_bytes!("fixtures/v2/P6/sig-detached-frame.bin");
    let manifest = json::read(include_str!("fixtures/v2/P6/sig-detached-frame.json")).unwrap();
    let report = pinned_report(&manifest["cases"].as_array().unwrap()[0]);
    let inputs = inputs(&report);
    let ReadGraph::Second(graph) =
        read_with_signature_inputs(bytes, ReadCapacity::default(), &inputs).unwrap()
    else {
        panic!("the vector uses generation 2");
    };
    let [recovery] = graph.parity_recoveries.as_slice() else {
        panic!("expected the detached parity recovery");
    };
    assert!(recovery.detached);
    let [frame] = graph.signatures.as_slice() else {
        panic!("expected one signed frame after the recovery");
    };
    let [signature] = frame.checks.as_slice() else {
        panic!("expected one signature on the detached frame");
    };
    assert_eq!(signature.status, SignatureStatus::Valid);
    assert_eq!((signature.coverage_first, signature.coverage_end), (1, 2));
    assert!(signature.authenticated);
    let summary = &graph.segment_authentication[0];
    assert_eq!(summary.authenticated_frames, 1);
    assert_eq!(summary.authenticity, Authenticity::PartlyAuthenticated);
}

#[test]
fn a_trusted_commit_covers_linked_frames_across_a_break() {
    let bytes = include_bytes!("fixtures/v2/P6/auth-broken-middle.bin");
    let manifest = json::read(include_str!("fixtures/v2/P6/auth-broken-middle.json")).unwrap();
    let report = pinned_report(&manifest["cases"].as_array().unwrap()[0]);
    let inputs = inputs(&report);
    let ReadGraph::Second(graph) =
        read_with_signature_inputs(bytes, ReadCapacity::default(), &inputs).unwrap()
    else {
        panic!("the vector uses generation 2");
    };
    let summary = &graph.segment_authentication[0];
    assert_eq!(summary.authenticated_frames, 3);
    assert_eq!(summary.authenticity, Authenticity::PartlyAuthenticated);
    assert_eq!(graph.end, FileEnd::AtAuthenticatedCommit);
    let [_, second_commit] = graph.signatures.as_slice() else {
        panic!("expected signatures on both commits");
    };
    let authenticating = second_commit
        .checks
        .iter()
        .find(|check| check.authenticated)
        .unwrap();
    assert_eq!(
        (authenticating.coverage_first, authenticating.coverage_end),
        (3, 4)
    );
}

#[test]
fn an_unsigned_index_leaves_a_fully_authenticated_segment_authenticated() {
    let bytes = include_bytes!("fixtures/v2/P6/auth-two-commits-two-signers.bin");
    let manifest = json::read(include_str!(
        "fixtures/v2/P6/auth-two-commits-two-signers.json"
    ))
    .unwrap();
    let report = pinned_report(&manifest["cases"].as_array().unwrap()[0]);
    let inputs = inputs(&report);
    let ReadGraph::Second(graph) =
        read_with_signature_inputs(bytes, ReadCapacity::default(), &inputs).unwrap()
    else {
        panic!("the vector uses generation 2");
    };
    let [index] = graph.index_checks.as_slice() else {
        panic!("expected the closing index");
    };
    let ReadGraph::Second(prefix) =
        read_with_signature_inputs(&bytes[..index.offset], ReadCapacity::default(), &inputs)
            .unwrap()
    else {
        panic!("the prefix uses generation 2");
    };
    assert_eq!(graph.segment_authentication, prefix.segment_authentication);
    let summary = &graph.segment_authentication[0];
    assert_eq!(summary.authenticity, Authenticity::Authenticated);
    assert_eq!(summary.authenticated_frames, 5);
    assert_eq!(graph.end, FileEnd::AfterCommit);
}

#[test]
fn a_signed_commit_matches_the_wire_vector_after_refusing_duplicate_keys() {
    let expected = include_bytes!("fixtures/v2/P6/ed25519-honest.bin");
    let seed = core::array::from_fn(|index| u8::try_from(index).unwrap());
    let key = SigningKey::from_bytes(&seed);
    let signer = SigningKeyRef::Ed25519(&key);
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"F1", None).unwrap();
    let previous = *writer.head().unwrap();
    assert!(matches!(
        writer.add_signed_commit(&[signer, signer]),
        Err(SegmentWriteError::Signature(
            SignatureWriteError::DuplicateKey { algorithm: 1, .. }
        ))
    ));
    assert_eq!(writer.head(), Some(&previous));
    writer.add_signed_commit(&[signer]).unwrap();
    assert_eq!(writer.into_inner(), expected.as_slice());

    let mut partial = vec![0; expected.len() - 1];
    let mut writer = SegmentWriter::new(partial.as_mut_slice()).unwrap();
    writer.add_blob(b"F1", None).unwrap();
    assert!(matches!(
        writer.add_signed_commit(&[signer]),
        Err(SegmentWriteError::Io(_))
    ));
    assert!(writer.head().is_none());
    assert!(matches!(
        writer.add_commit(),
        Err(SegmentWriteError::IncompleteFrame)
    ));
    assert_eq!(partial, expected[..expected.len() - 1]);
}

#[test]
fn an_appended_cosignature_covers_the_old_commit_of_the_final_segment() {
    let signed = include_bytes!("fixtures/v2/P6/ed25519-honest.bin");
    let mut first = SegmentWriter::new(Vec::new()).unwrap();
    first.add_blob(b"earlier segment", None).unwrap();
    first.add_commit().unwrap();
    let prefix = [first.into_inner().as_slice(), signed, &[0xf6]].concat();
    let key = SigningKey::from_bytes(&[42; 32]);
    let mut file = prefix.clone();
    append_cosigned_commit(&mut file, &[SigningKeyRef::Ed25519(&key)]).unwrap();
    assert_eq!(file[..prefix.len()], prefix);

    let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
        panic!("the append stays in generation 2");
    };
    let [old, appended] = graph.signatures.as_slice() else {
        panic!("the old and new commit both retain their signatures");
    };
    assert_eq!(old.segment, 1);
    assert_eq!(appended.segment, 1);
    assert_eq!(appended.offset, prefix.len());
    let key_id = appended.checks[0].key_id;
    let public_key = key.verifying_key().to_bytes();
    let keys = SignatureInputs::new(
        vec![key_id],
        vec![HeldKey {
            algorithm: 1,
            key_id,
            public_key: &public_key,
        }],
    );
    let ReadGraph::Second(verified) =
        read_with_signature_inputs(&file, ReadCapacity::default(), &keys).unwrap()
    else {
        panic!("the signed append stays in generation 2");
    };
    assert_eq!(verified.invalid_commits, []);
    assert_eq!(verified.end, FileEnd::AtAuthenticatedCommit);
    assert_eq!(verified.segment_authentication[0].authenticated_frames, 0);
    assert_eq!(verified.segment_authentication[1].authenticated_frames, 3);
    assert!(verified.signatures[1].checks[0].authenticated);
}

#[test]
fn a_cosigner_leaves_torn_and_undelimitable_files_and_resync_scopes_untouched() {
    let intact = include_bytes!("fixtures/v2/P6/ed25519-honest.bin");
    let resync_scope = include_bytes!("fixtures/v2/P1/resync-chain.with-frames.bin");
    let key = SigningKey::from_bytes(&[42; 32]);
    let signers = [SigningKeyRef::Ed25519(&key)];
    let mut invalid = intact.to_vec();
    invalid.push(0xff);
    for (prefix, resync) in [
        (&intact[..intact.len() - 1], false),
        (invalid.as_slice(), false),
        (resync_scope.as_slice(), true),
    ] {
        let mut file = prefix.to_vec();
        let error = append_cosigned_commit(&mut file, &signers).unwrap_err();
        assert!(if resync {
            matches!(error, CoSignError::ResyncScope(_))
        } else {
            matches!(error, CoSignError::Framing { .. })
        });
        assert_eq!(file, prefix);
    }
    let mut file = intact.to_vec();
    assert!(matches!(
        append_cosigned_commit(&mut file, &[]),
        Err(CoSignError::NoSigner)
    ));
    assert!(matches!(
        append_cosigned_commit(&mut file, &[signers[0]; 2]),
        Err(CoSignError::Write(SegmentWriteError::Signature(
            SignatureWriteError::DuplicateKey { .. }
        )))
    ));
    assert_eq!(file, intact.as_slice());
    append_cosigned_commit(&mut file, &signers).unwrap();
    assert!(file.len() > intact.len());

    let mut unsupported = intact.to_vec();
    assert_eq!(unsupported[2], 2);
    unsupported[2] = 3;
    let mut file = unsupported.clone();
    let error = append_cosigned_commit(&mut file, &signers).unwrap_err();
    let generation = Capture::read(&error).child("generation");
    assert_eq!(generation.code, "unsupported_generation");
    assert!(matches!(generation.field("code"), ErrorValue::Unsigned(3)));
    assert_eq!(file, unsupported);

    let incomplete = include_bytes!("fixtures/v2/P7/end-frame-no-effective-identifier.bin");
    let mut file = incomplete.to_vec();
    append_cosigned_commit(&mut file, &signers).unwrap();
    assert_eq!(&file[..incomplete.len()], incomplete);
    let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
        panic!("a complete ordinary range can be signed");
    };
    assert_eq!(graph.invalid_commits, []);
    assert_eq!(graph.end, FileEnd::AtValidCommit);
    assert!(!graph.frame_failures.is_empty());
}

#[test]
fn a_composite_and_classical_commit_signature_use_one_subject_each_in_wire_order() {
    let classical = SigningKey::from_bytes(&[3; 32]);
    let mut seed = [7; composite::SECRET_KEY_LENGTH];
    seed[32..].fill(9);
    let hybrid = composite::SigningKey::from_bytes(&seed).unwrap();
    let mut signers = [
        SigningKeyRef::Composite(&hybrid),
        SigningKeyRef::Ed25519(&classical),
    ];
    let write = |signers: &[SigningKeyRef<'_>]| {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(b"signed content", None).unwrap();
        writer.add_signed_commit(signers).unwrap();
        writer.into_inner()
    };
    let bytes = write(&signers);
    signers.reverse();
    assert_eq!(write(&signers), bytes);

    let ReadGraph::Second(unverified) = read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("the writer emits a generation 2 segment");
    };
    let [ed_signature, composite_signature] = unverified.signatures[0].checks.as_slice() else {
        panic!("expected both signature records");
    };
    assert_eq!(
        (ed_signature.algorithm, composite_signature.algorithm),
        (1, 2)
    );
    let public_ed = classical.verifying_key().to_bytes();
    let public_hybrid = hybrid.verifying_key().to_bytes();
    let inputs = SignatureInputs::new(
        vec![ed_signature.key_id, composite_signature.key_id],
        vec![
            HeldKey {
                key_id: ed_signature.key_id,
                algorithm: 1,
                public_key: &public_ed,
            },
            HeldKey {
                key_id: composite_signature.key_id,
                algorithm: 2,
                public_key: &public_hybrid,
            },
        ],
    );
    let ReadGraph::Second(verified) =
        read_with_signature_inputs(&bytes, ReadCapacity::default(), &inputs).unwrap()
    else {
        panic!("the writer emits a generation 2 segment");
    };
    assert!(
        verified.signatures[0]
            .checks
            .iter()
            .all(|check| { check.authenticated && check.status == SignatureStatus::Valid })
    );
    assert_eq!(verified.segment_authentication[0].authenticated_frames, 2);
    assert_eq!(verified.end, FileEnd::AtAuthenticatedCommit);
}
