// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Signature precedence, coverage and trust through the generation 2 reader.

use purrdf_ed25519::SigningKey;
use purrdf_gts::cose::{SigningKeyRef, composite};
use purrdf_gts::v2::forward::Stream;
use purrdf_gts::v2::{
    Authenticity, CoSignError, FileEnd, HeldKey, ReadCapacity, ReadGraph, ReadLimits,
    SegmentWriteError, SegmentWriter, SignatureInputs, SignatureInvalid, SignatureStatus,
    SignatureUnverified, SignatureWriteError, append_cosigned_commit_with_mode, read,
    read_with_limits_and_signature_inputs, read_with_signature_inputs,
};
use purrdf_hash::{error::ErrorValue, hex};
use purrdf_lex::{cbor, json};
use purrdf_testkit::error_capture::Capture;

fn honest_key() -> composite::SigningKey {
    let seed: [u8; 64] = core::array::from_fn(|index| 0x40 + u8::try_from(index).unwrap());
    composite::SigningKey::from_bytes(&seed).unwrap()
}

fn signed_segment() -> Vec<u8> {
    let signer = honest_key();
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"F1", None).unwrap();
    writer
        .add_signed_commit_with_mode(
            &[SigningKeyRef::Composite(&signer)],
            purrdf_gts::v2::CompositeSigning::Deterministic,
        )
        .unwrap();
    writer.into_inner()
}

/// An ill-typed critical flag and absent digest leave no effective identifier.
fn damaged_tail() -> Vec<u8> {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"covered", None).unwrap();
    writer.add_commit().unwrap();
    let start = writer.position() as usize;
    writer.add_blob(b"uncovered", None).unwrap();
    let mut bytes = writer.into_inner();
    // P1 section 3.4 requires both an uncomputable identifier and no
    // stored identifier. Replace the digest with an empty byte string.
    let frame = purrdf_gts::v2::Item::first(&bytes[start..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let end = bytes.len() - frame.field(purrdf_gts::v2::FrameField::Signatures).len();
    let id = frame.field(purrdf_gts::v2::FrameField::Identifier);
    bytes.splice(end - id.len()..end, [0x40]);
    // CBOR tag 21 wraps the critical flag.
    bytes.insert(start + 3, 0xd5);
    bytes
}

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
fn secure_acceptance_rejects_obsolete_openers_and_preserves_independent_p7_evidence() {
    use purrdf_gts::v2::secure::{
        Access, Code, Decision, Dimension, ObjectIdentity, Observation, Policy, SecureStream,
        observe_whole,
    };

    let manifest = json::read(include_str!("fixtures/v2/P7/secure-acceptance.json")).unwrap();
    let load = |name: &str| {
        std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/v2/P7")
                .join(name),
        )
        .unwrap()
    };
    for case in manifest["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let file = case["input_file"].as_str().unwrap();
        let bytes = load(file);
        let source = load(
            case.get("observation_result_file")
                .and_then(json::Value::as_str)
                .unwrap_or(file),
        );
        let record = pinned_report(case);
        let keys: Vec<_> = case["policy"]["required_key_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| hex::decode_32(k.as_str().unwrap()).unwrap())
            .collect();
        let algorithms: Vec<_> = case["policy"]["acceptable_algorithms"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_u64().unwrap())
            .collect();
        let policy = Policy::strict(&keys, &algorithms);
        let expected = hex::decode(case["acceptance_result"].as_str().unwrap()).unwrap();
        let checkpoint = hex::decode_32(case["checkpoint"].as_str().unwrap()).unwrap();
        let identity = ObjectIdentity {
            length: case["observed_length"].as_u64().unwrap(),
            digest: hex::decode_32(case["observed_digest"].as_str().unwrap()).unwrap(),
        };
        let end = case
            .get("stream_end")
            .and_then(json::Value::as_bool)
            .unwrap_or(true);
        let compare = |observation: &Observation<'_>, mode: Access| {
            assert_eq!(observation.access(), mode, "{label}");
            assert_eq!(observation.identity(), identity, "{label} {mode:?}");
            let report = observation.judge(Some(&bytes), &checkpoint).unwrap();
            let mut cbor = Vec::new();
            report.write(&mut cbor).unwrap();
            // The pinned nonempty files predate registry 3. Refusals and
            // the empty file have no evaluated segments.
            if source.is_empty() || report.decision == Decision::Refused {
                assert_eq!(cbor, expected, "{label} {mode:?}");
                return;
            }
            assert_eq!(report.decision, Decision::Rejected, "{label} {mode:?}");
            assert_eq!(report.integrity, Dimension::DoesNotMeet, "{label} {mode:?}");
            assert!(
                report
                    .findings
                    .iter()
                    .any(|f| f.code == Code::SegmentNotIntact)
            );
            let decode = |record: &[u8]| {
                cbor::decode_deterministic(record, cbor::Limits::default())
                    .unwrap()
                    .into_array()
                    .unwrap()
            };
            let actual = decode(&cbor);
            let recorded = decode(&expected);
            assert_eq!(actual[2..7], recorded[2..7], "{label} {mode:?}");
            let independent = |fields: &[cbor::Value]| {
                fields[7]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|finding| {
                        finding.as_array().unwrap()[0]
                            != cbor::Value::from(Code::SegmentNotIntact as u8)
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                independent(&actual),
                independent(&recorded),
                "{label} {mode:?}"
            );
        };
        if end {
            let whole = observe_whole(
                &source,
                ReadLimits::default(),
                &inputs(&record),
                None,
                policy,
            )
            .unwrap();
            compare(whole.observation(), Access::Whole);
        }
        let mut stream = SecureStream::new(ReadCapacity::default(), inputs(&record), None, policy);
        for fragment in source.chunks(7) {
            stream.feed(fragment).unwrap();
        }
        let forward = stream.observe(end).unwrap();
        assert_eq!(
            forward.read_result().item_limit(),
            ReadCapacity::default().items,
            "{label}"
        );
        compare(forward.observation(), Access::Forward { end });
    }
}

#[test]
fn secure_commit_coverage_observes_ordinary_positions_and_rebuild_access() {
    use purrdf_gts::v2::secure::{Code, Dimension, Policy, SecureStream, observe_whole};
    let manifest = json::read(include_str!("fixtures/v2/P6/composite-honest.json")).unwrap();
    let report = pinned_report(&manifest["cases"].as_array().unwrap()[0]);
    let verification = inputs(&report);
    let policy = Policy::strict(verification.trusted_keys(), &[2]);
    let signing = honest_key();
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
    use purrdf_gts::v2::{FrameField, Item};

    let mut writer = SegmentWriter::new_indexed(Vec::new()).unwrap();
    writer.add_blob(b"indexed", None).unwrap();
    writer.add_commit().unwrap();
    writer
        .close_indexed(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    let source = writer.into_inner();

    // Preserve P4's recipe-last pack and bind its one frame to the new opener.
    let pack = include_bytes!("fixtures/v2/P4/rebuild-unit-after-recipe.pack-recipe-last.bin");
    let opener = Item::first(pack).unwrap().unwrap();
    let body = &pack[opener.bytes().len()..];
    let item = Item::first(body).unwrap().unwrap();
    assert_eq!(item.bytes().len(), body.len());
    let frame = item.frame().unwrap().unwrap();
    let writer = SegmentWriter::new(Vec::new()).unwrap();
    let id = frame
        .check_link(
            writer.head().unwrap(),
            None,
            std::num::NonZeroU64::new(3).unwrap(),
        )
        .computed_identifier
        .unwrap();
    let mut recipe = writer.into_inner();
    recipe.extend_from_slice(body);
    let end = recipe.len() - frame.field(FrameField::Signatures).len();
    recipe[end - id.len()..end].copy_from_slice(&id);
    let damaged = damaged_tail();
    let mut start = 0;
    let mut cut = None;
    while start < source.len() {
        let item = Item::first(&source[start..]).unwrap().unwrap();
        if matches!(
            item.classify(std::num::NonZeroU64::MIN),
            Ok(purrdf_gts::v2::ItemKind::Offsets)
        ) {
            cut = Some(start);
            break;
        }
        start += item.bytes().len();
    }
    for (source, whole_codes, forward_codes) in [
        // Signing up to the final closing hint puts the index
        // inside the commit. Signing the full file also misplaces both closing hints.
        (&source[..cut.unwrap()], &[][..], &[][..]),
        (
            source.as_slice(),
            &[Code::SegmentNotIntact][..],
            &[Code::SegmentNotIntact][..],
        ),
        (
            damaged.as_slice(),
            &[Code::SegmentNotIntact, Code::ContentLeftOut][..],
            &[Code::SegmentNotIntact, Code::ContentLeftOut][..],
        ),
        (recipe.as_slice(), &[][..], &[Code::SegmentNotIntact][..]),
    ] {
        let mut bytes = source.to_vec();
        append_cosigned_commit_with_mode(
            &mut bytes,
            &[SigningKeyRef::Composite(&signing)],
            purrdf_gts::v2::CompositeSigning::Deterministic,
        )
        .unwrap();
        let checkpoint = policy.issue_checkpoint(&bytes).unwrap();
        let whole =
            observe_whole(&bytes, ReadLimits::default(), &verification, None, policy).unwrap();
        let mut stream = SecureStream::new(ReadCapacity::default(), inputs(&report), None, policy);
        for chunk in bytes.chunks(1) {
            stream.feed(chunk).unwrap();
        }
        for (result, expected) in [
            (whole.judge(None, &checkpoint).unwrap(), whole_codes),
            (
                stream
                    .observe(true)
                    .unwrap()
                    .judge(None, &checkpoint)
                    .unwrap(),
                forward_codes,
            ),
        ] {
            assert_eq!(
                result.cryptographic_validity,
                Dimension::Meets,
                "bytes={}, {result:?}",
                source.len()
            );
            assert_eq!(result.deployment_trust, Dimension::Meets);
            assert_eq!(
                result
                    .findings
                    .iter()
                    .map(|finding| finding.code)
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }
}

#[test]
fn secure_end_requires_every_segment_to_have_its_committed_counted_prefix() {
    use purrdf_gts::v2::secure::{Code, Decision, Policy, SecureStream, observe_whole};
    let manifest = json::read(include_str!("fixtures/v2/P6/composite-honest.json")).unwrap();
    let report = pinned_report(&manifest["cases"].as_array().unwrap()[0]);
    let verification = inputs(&report);
    let policy = Policy::strict(verification.trusted_keys(), &[2]);
    let signer = honest_key();
    let mut first = SegmentWriter::new(Vec::new()).unwrap();
    first.add_blob(b"first", None).unwrap();
    first
        .add_signed_commit_with_mode(
            &[SigningKeyRef::Composite(&signer)],
            purrdf_gts::v2::CompositeSigning::Deterministic,
        )
        .unwrap();
    let second = signed_segment();
    let clean = [second.as_slice(), second.as_slice()].concat();
    first.add_blob(b"earlier tail", None).unwrap();
    let with_tail = [first.into_inner().as_slice(), second.as_slice()].concat();
    let earlier = include_bytes!("fixtures/v2/P6/composite-honest.bin");
    let mixed = [earlier.as_slice(), second.as_slice()].concat();
    for (bytes, expected) in [
        (clean, &[][..]),
        (mixed, &[Code::SegmentNotIntact][..]),
        (
            with_tail,
            &[Code::SegmentNotAuthenticated, Code::UncommittedTail][..],
        ),
    ] {
        let checkpoint = policy.issue_checkpoint(&bytes).unwrap();
        let mut stream = SecureStream::new(ReadCapacity::default(), inputs(&report), None, policy);
        for fragment in bytes.chunks(13) {
            stream.feed(fragment).unwrap();
        }
        let whole =
            observe_whole(&bytes, ReadLimits::default(), &verification, None, policy).unwrap();
        for result in [
            whole.judge(None, &checkpoint).unwrap(),
            stream
                .observe(true)
                .unwrap()
                .judge(None, &checkpoint)
                .unwrap(),
        ] {
            assert_eq!(
                result.decision,
                if expected.is_empty() {
                    Decision::Accepted
                } else {
                    Decision::Rejected
                }
            );
            assert_eq!(
                result
                    .findings
                    .iter()
                    .map(|f| (f.segment, f.code))
                    .collect::<Vec<_>>(),
                expected
                    .iter()
                    .map(|&code| (Some(0), code))
                    .collect::<Vec<_>>()
            );
        }
    }
}

#[test]
fn secure_incomplete_observations_and_invalid_inputs_refuse_all_dimensions() {
    use purrdf_gts::v2::secure::{
        Acceptance, Checkpoint, Code, Decision, Dimension, Policy, SecureStream, observe_whole,
    };
    let manifest = json::read(include_str!("fixtures/v2/P6/composite-honest.json")).unwrap();
    let record = pinned_report(&manifest["cases"].as_array().unwrap()[0]);
    let keys = inputs(&record);
    let current = signed_segment();
    let bytes = current.as_slice();
    let policy = Policy::strict(keys.trusted_keys(), &[2]);
    let check = |result: &Acceptance, code| {
        assert_eq!(result.decision, Decision::Refused);
        assert_eq!(
            [
                result.integrity,
                result.cryptographic_validity,
                result.deployment_trust,
                result.visibility,
                result.sealed_content
            ],
            [Dimension::NotEvaluated; 5]
        );
        assert_eq!(result.checkpoint, Checkpoint::NotEvaluated);
        assert!(
            matches!(result.findings.as_slice(), [finding] if finding.code == code && finding.segment.is_none() && finding.key_id.is_none())
        );
    };
    let checkpoint = policy.issue_checkpoint(bytes).unwrap();
    let judge = |input: &[u8], policy, candidate: Option<&[u8]>, expected: &[u8]| {
        observe_whole(input, ReadLimits::default(), &keys, None, policy)
            .unwrap()
            .judge(candidate, expected)
            .unwrap()
    };
    assert_eq!(
        judge(bytes, policy, None, &checkpoint).decision,
        Decision::Accepted
    );
    // A version 1 acceptance policy names only registered, implemented algorithms.
    assert!(
        Policy::strict(keys.trusted_keys(), &[1, 2])
            .issue_checkpoint(bytes)
            .is_none()
    );
    let invalid = Policy::strict(keys.trusted_keys(), &[3]);
    check(
        &judge(bytes, invalid, None, &checkpoint),
        Code::PolicyInvalid,
    );
    let forward =
        |policy| SecureStream::new(ReadCapacity::default(), inputs(&record), None, policy);
    let unsupported = [0x82, 0x05, 0x03];
    assert!(matches!(
        forward(policy).feed(&unsupported),
        Err(purrdf_gts::v2::ReadFailure::Generation(
            purrdf_gts::v2::Generation::Unsupported(3)
        ))
    ));
    for (end, failed) in [(true, false), (false, false), (true, true)] {
        let mut stream = forward(invalid);
        for byte in unsupported.chunks(1) {
            stream.feed(byte).unwrap();
        }
        if failed {
            stream.read_failed(1);
        }
        let observation = stream.observe(end).unwrap();
        assert_eq!(
            observation.identity(),
            purrdf_gts::v2::secure::ObjectIdentity::of(&unsupported)
        );
        check(&observation.judge(None, &[]).unwrap(), Code::PolicyInvalid);
    }
    check(
        &judge(bytes, policy, None, &checkpoint[1..]),
        Code::CheckpointInvalid,
    );
    check(
        &judge(bytes, policy, Some(&bytes[1..]), &checkpoint),
        Code::InputNotComplete,
    );
    for source in [
        &bytes[..bytes.len() - 1],
        include_bytes!("fixtures/v2/P1/resync-after-torn-swallowed-failing.whole.bin").as_slice(),
        include_bytes!("fixtures/v2/P1/resync-candidate-marks-unordered.whole.bin").as_slice(),
        include_bytes!("fixtures/v2/P1/resync-crash-in-item.in-marker-forward.bin").as_slice(),
    ] {
        check(
            &judge(source, policy, None, &checkpoint),
            Code::InputNotComplete,
        );
        let mut stream = SecureStream::new(ReadCapacity::default(), inputs(&record), None, policy);
        stream.feed(source).unwrap();
        check(
            &stream
                .observe(true)
                .unwrap()
                .judge(None, &checkpoint)
                .unwrap(),
            Code::InputNotComplete,
        );
    }
    let mut stream = SecureStream::new(ReadCapacity::default(), inputs(&record), None, policy);
    stream.feed(bytes).unwrap();
    stream.read_failed(1);
    check(
        &stream
            .observe(true)
            .unwrap()
            .judge(None, &checkpoint)
            .unwrap(),
        Code::InputNotComplete,
    );
}

#[test]
fn secure_observations_keep_same_session_item_capacity_results() {
    use purrdf_gts::v2::{
        ReadCapacity, ReadFailure, ReadGraph, ReadLimits, SignatureInputs,
        forward::{PointChange, SecureStream, Tail},
        secure::{Code, Policy, observe_whole},
    };
    let bytes = include_bytes!("fixtures/v2/P6/composite-honest.bin");
    let required = [[1; 32]];
    let policy = Policy::strict(&required, &[2]);
    let checkpoint = policy.issue_checkpoint(bytes).unwrap();

    let mut limits = ReadLimits::default();
    limits.second_generation.items = 0;
    let whole = observe_whole(bytes, limits, &SignatureInputs::default(), None, policy).unwrap();
    assert!(matches!(
        whole.read_result(),
        Some(Err(error))
            if error.offset == 0 && matches!(error.failure, ReadFailure::ItemCapacity(0))
    ));
    assert!(matches!(
        whole.judge(None, &checkpoint).unwrap().findings.as_slice(),
        [finding] if finding.code == Code::InputNotComplete
    ));

    limits.second_generation.items = 1;
    let partial = observe_whole(bytes, limits, &SignatureInputs::default(), None, policy).unwrap();
    let Some(Ok(ReadGraph::Second(graph))) = partial.read_result() else {
        panic!("expected a generation 2 partial graph")
    };
    let refusal = graph
        .item_refusal
        .expect("the partial graph keeps its refusal");
    assert_eq!(refusal.limit, 1);
    assert!(refusal.offset > 0);

    let capacity = ReadCapacity {
        items: 0,
        ..ReadCapacity::default()
    };
    let mut stream = SecureStream::new(capacity, SignatureInputs::default(), None, policy);
    stream.feed(bytes).unwrap();
    let forward = stream.observe(true).unwrap();
    assert_eq!(forward.read_result().item_limit(), 0);
    assert!(forward.read_result().point().unwrap().iter().any(|change| {
        matches!(
            change,
            PointChange::Tail(Some(Tail::ItemCount {
                offset: 0,
                count: 1,
                ..
            }))
        )
    }));
}

#[test]
fn secure_acceptance_of_the_same_signed_seal_depends_on_the_held_recipient() {
    use purrdf_gts::v2::{
        Audience, Line, RdfFold, RecipientWriter, Term, WrapRecipient,
        sealing::{RecipientInput, RecipientSecretKey, SealingInputs, SegmentKey},
        secure::{Code, Decision, Policy, SecureStream, observe_whole},
    };

    let manifest = json::read(include_str!("fixtures/v2/P6/composite-honest.json")).unwrap();
    let record = pinned_report(&manifest["cases"].as_array().unwrap()[0]);
    let verification = inputs(&record);
    let policy = Policy::strict(verification.trusted_keys(), &[2]);
    let signer = honest_key();
    let seed = [0x53; 32];
    let recipient = RecipientSecretKey::from_seed(&seed);
    let key = SegmentKey::from_bytes([0x5a; 32]);
    let audience = [0x33; 32];
    let recipients = [WrapRecipient {
        public: recipient.public_key(),
        randomness: &[0x23; 64],
    }];
    let mut writer = RecipientWriter::new(Vec::new()).unwrap();
    writer
        .add_audience(Audience {
            id: audience,
            context: b"sealed policy",
            key: &key,
            recipients: &recipients,
        })
        .unwrap();
    let mut fold = RdfFold::default();
    let graph = fold
        .intern_term(Term::Iri("https://example.org/private".into()))
        .unwrap();
    fold.add_line(Line::EmptyGraph(graph)).unwrap();
    let mut uses = 0..;
    writer
        .add_private_rdf(&audience, &fold, || Ok(uses.next().unwrap()))
        .unwrap();
    writer
        .add_signed_commit_with_mode(
            &[SigningKeyRef::Composite(&signer)],
            purrdf_gts::v2::CompositeSigning::Deterministic,
        )
        .unwrap();
    let bytes = writer.into_inner();
    let checkpoint = policy.issue_checkpoint(&bytes).unwrap();
    let keys = SealingInputs::new(
        &[],
        &[RecipientInput {
            suite: 1,
            id: recipient.public_key().identifier(),
            seed: &seed,
        }],
    )
    .unwrap();
    for (sealing, decision, findings) in [
        (
            None,
            Decision::Rejected,
            &[
                Code::ContentLeftOut,
                Code::VisibilityIncomplete,
                Code::SealedContentUnopened,
            ][..],
        ),
        (Some(&keys), Decision::Accepted, &[][..]),
    ] {
        let whole = observe_whole(
            &bytes,
            ReadLimits::default(),
            &verification,
            sealing,
            policy,
        )
        .unwrap();
        let mut stream =
            SecureStream::new(ReadCapacity::default(), inputs(&record), sealing, policy);
        for fragment in bytes.chunks(7) {
            stream.feed(fragment).unwrap();
        }
        for result in [
            whole.judge(None, &checkpoint).unwrap(),
            stream
                .observe(true)
                .unwrap()
                .judge(None, &checkpoint)
                .unwrap(),
        ] {
            assert_eq!(result.decision, decision);
            assert_eq!(
                result.findings.iter().map(|f| f.code).collect::<Vec<_>>(),
                findings
            );
        }
    }
}

#[test]
fn secure_integrity_includes_recipient_entries_opened_payloads_and_rebuilds() {
    use purrdf_gts::v2::{
        sealing::{SealingInputs, SegmentInput},
        secure::{Code, Dimension, Policy, SecureStream, observe_whole},
    };

    let secret = core::array::from_fn(|i| u8::try_from(i).unwrap());
    let keys = SealingInputs::new(
        &[SegmentInput {
            id: [0x11; 32],
            key: &secret,
        }],
        &[],
    )
    .unwrap();
    let policy = Policy::strict(&[[b'Z'; 32]], &[2]);
    for (bytes, capacity, held, opened) in [
        (
            include_bytes!("fixtures/v2/P8/p8-wrap-lengths.bin").as_slice(),
            u64::MAX,
            None,
            false,
        ),
        (
            include_bytes!("fixtures/v2/P8/p8-inner-count.bin").as_slice(),
            u64::MAX,
            Some(&keys),
            false,
        ),
        (
            include_bytes!("fixtures/v2/P8/p8-sealed-pack-charge.bin").as_slice(),
            141,
            Some(&keys),
            true,
        ),
        (
            include_bytes!("fixtures/v2/P8/p8-sealed-pack-charge.bin").as_slice(),
            1 << 37,
            Some(&keys),
            true,
        ),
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
        for result in [
            whole.judge(None, &checkpoint).unwrap(),
            stream
                .observe(true)
                .unwrap()
                .judge(None, &checkpoint)
                .unwrap(),
        ] {
            assert!(
                result
                    .findings
                    .iter()
                    .any(|finding| finding.code == Code::SegmentNotIntact)
            );
            assert_eq!(
                result.sealed_content,
                if opened {
                    Dimension::Meets
                } else {
                    Dimension::DoesNotMeet
                }
            );
        }
    }
}

#[test]
fn signature_outcomes_follow_the_pinned_reader_vectors() {
    use SignatureInvalid::{CompositeClassical, CompositePostQuantum};
    use SignatureStatus::{Invalid, Valid};

    for (bytes, manifest, status) in [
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
        let file = report.as_array().unwrap()[6].as_array().unwrap();
        let segment = file[1].as_array().unwrap()[frame.segment as usize]
            .as_array()
            .unwrap();
        let expected_frame = segment[16]
            .as_array()
            .unwrap()
            .iter()
            .map(|frame| frame.as_array().unwrap())
            .find(|frame_record| frame_record[0] == cbor::Value::from(frame.position as u64))
            .unwrap();
        let [expected_wire] = expected_frame[7].as_array().unwrap().as_slice() else {
            panic!("the frozen frame must have one signature result");
        };
        let mut wire = Vec::new();
        actual.write_read_result(&mut wire).unwrap();
        assert_eq!(wire, cbor::encode(expected_wire));
        let mut encoded = Vec::new();
        graph
            .write_frame_read_result(frame.segment, frame.position, &mut encoded)
            .unwrap();
        assert_eq!(
            encoded,
            cbor::encode(&cbor::Value::Array(expected_frame.clone())),
            "{}",
            manifest["name"].as_str().unwrap()
        );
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
    let bytes = include_bytes!("fixtures/v2/P6/composite-honest.bin");
    let manifest = json::read(include_str!("fixtures/v2/P6/composite-honest.json")).unwrap();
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

/// A forward stream that authenticates a segment's final commit seals the
/// segment there, as it seals a commit it cannot authenticate.
#[test]
fn a_stream_seals_a_segment_at_its_authenticated_commit() {
    let bytes = include_bytes!("fixtures/v2/P6/composite-honest.bin");
    let ReadGraph::Second(unverified) = read(bytes, ReadCapacity::default()).unwrap() else {
        panic!("the vector uses generation 2");
    };
    let key_id = unverified.signatures[0].checks[0].key_id;
    let public_key = honest_key().verifying_key().to_bytes();
    let held = || {
        SignatureInputs::new(
            vec![key_id],
            vec![HeldKey {
                algorithm: 2,
                key_id,
                public_key: &public_key,
            }],
        )
    };
    let ReadGraph::Second(verified) =
        read_with_signature_inputs(bytes, ReadCapacity::default(), &held()).unwrap()
    else {
        panic!("the vector uses generation 2");
    };
    assert_eq!(verified.end, FileEnd::AtAuthenticatedCommit);
    let mut stream = Stream::with_signatures(ReadCapacity::default(), held());
    stream.feed(bytes, |_| {}).unwrap();
    assert_eq!(stream.sealed_end(), Some(bytes.len() as u64));
}

#[test]
fn a_signed_commit_keeps_its_exact_bytes_after_refusing_duplicate_keys() {
    let expected = signed_segment();
    assert_eq!(expected[3], 3);
    let manifest = json::read(include_str!("fixtures/v2/P6/composite-honest.json")).unwrap();
    let record = pinned_report(&manifest["cases"].as_array().unwrap()[0]);
    let ReadGraph::Second(graph) =
        read_with_signature_inputs(&expected, ReadCapacity::default(), &inputs(&record)).unwrap()
    else {
        panic!("expected a generation 2 segment")
    };
    assert_eq!(graph.end, FileEnd::AtAuthenticatedCommit);
    let key = honest_key();
    let signer = SigningKeyRef::Composite(&key);
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"F1", None).unwrap();
    let previous = *writer.head().unwrap();
    assert!(matches!(
        writer.add_signed_commit_with_mode(
            &[signer, signer],
            purrdf_gts::v2::CompositeSigning::Deterministic
        ),
        Err(SegmentWriteError::Signature(
            SignatureWriteError::DuplicateKey { algorithm: 2, .. }
        ))
    ));
    assert_eq!(writer.head(), Some(&previous));
    let head = writer
        .add_signed_commit_with_mode(&[signer], purrdf_gts::v2::CompositeSigning::Deterministic)
        .unwrap();
    assert_eq!(writer.into_inner(), expected.as_slice());

    // The host bindings pin this exact signed segment and its public key.
    purrdf_testkit::golden::check_bytes(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/registry-three.bin"),
        &expected,
        purrdf_testkit::golden::REGENERATE_ENV,
    )
    .unwrap();
    purrdf_testkit::assert_golden!(
        "registry-three.host.txt",
        &format!(
            "{}\n{}:composite:{}\n",
            hex::Lower(&head),
            hex::Lower(&graph.signatures[0].checks[0].key_id),
            hex::Lower(&key.verifying_key().to_bytes()),
        )
    );

    let mut partial = vec![0; expected.len() - 1];
    let mut writer = SegmentWriter::new(partial.as_mut_slice()).unwrap();
    writer.add_blob(b"F1", None).unwrap();
    assert!(matches!(
        writer.add_signed_commit_with_mode(
            &[signer],
            purrdf_gts::v2::CompositeSigning::Deterministic
        ),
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
    let signed = signed_segment();
    let earlier = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    let prefix = [earlier.as_slice(), signed.as_slice(), &[0xf6]].concat();
    let key = composite::SigningKey::from_bytes(&[42; 64]).unwrap();
    let mut file = prefix.clone();
    append_cosigned_commit_with_mode(
        &mut file,
        &[SigningKeyRef::Composite(&key)],
        purrdf_gts::v2::CompositeSigning::Deterministic,
    )
    .unwrap();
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
            algorithm: 2,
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
    let intact = signed_segment();
    let resync_scope = SegmentWriter::append_resync(
        intact.clone(),
        intact.len() as u64,
        std::num::NonZeroUsize::MIN,
        |file, bytes| {
            file.extend_from_slice(bytes);
            Ok(file.len() as u64)
        },
    )
    .unwrap()
    .into_inner();
    let key = composite::SigningKey::from_bytes(&[42; 64]).unwrap();
    let signers = [SigningKeyRef::Composite(&key)];
    let mixed = [
        include_bytes!("fixtures/v2/P6/composite-honest.bin").as_slice(),
        &intact,
    ]
    .concat();
    let mut file = mixed.clone();
    let error = append_cosigned_commit_with_mode(
        &mut file,
        &signers,
        purrdf_gts::v2::CompositeSigning::Deterministic,
    )
    .unwrap_err();
    assert!(matches!(error, CoSignError::Registry(_)));
    assert_eq!(file, mixed);
    let mut invalid = intact.clone();
    invalid.push(0xff);
    for (prefix, resync) in [
        (&intact[..intact.len() - 1], false),
        (invalid.as_slice(), false),
        (resync_scope.as_slice(), true),
    ] {
        let mut file = prefix.to_vec();
        let error = append_cosigned_commit_with_mode(
            &mut file,
            &signers,
            purrdf_gts::v2::CompositeSigning::Deterministic,
        )
        .unwrap_err();
        assert!(if resync {
            matches!(error, CoSignError::ResyncScope(_))
        } else {
            matches!(error, CoSignError::Framing { .. })
        });
        assert_eq!(file, prefix);
    }
    let mut file = intact.clone();
    assert!(matches!(
        append_cosigned_commit_with_mode(
            &mut file,
            &[],
            purrdf_gts::v2::CompositeSigning::Deterministic
        ),
        Err(CoSignError::NoSigner)
    ));
    assert!(matches!(
        append_cosigned_commit_with_mode(
            &mut file,
            &[signers[0]; 2],
            purrdf_gts::v2::CompositeSigning::Deterministic
        ),
        Err(CoSignError::Write(SegmentWriteError::Signature(
            SignatureWriteError::DuplicateKey { .. }
        )))
    ));
    assert_eq!(file, intact.as_slice());
    append_cosigned_commit_with_mode(
        &mut file,
        &signers,
        purrdf_gts::v2::CompositeSigning::Deterministic,
    )
    .unwrap();
    assert!(file.len() > intact.len());

    let mut unsupported = intact;
    assert_eq!(unsupported[2], 2);
    unsupported[2] = 3;
    let mut file = unsupported.clone();
    let error = append_cosigned_commit_with_mode(
        &mut file,
        &signers,
        purrdf_gts::v2::CompositeSigning::Deterministic,
    )
    .unwrap_err();
    let generation = Capture::read(&error).child("generation");
    assert_eq!(generation.code, "unsupported_generation");
    assert!(matches!(generation.field("code"), ErrorValue::Unsigned(3)));
    assert_eq!(file, unsupported);

    let incomplete = damaged_tail();
    let mut file = incomplete.clone();
    append_cosigned_commit_with_mode(
        &mut file,
        &signers,
        purrdf_gts::v2::CompositeSigning::Deterministic,
    )
    .unwrap();
    assert_eq!(file[..incomplete.len()], incomplete);
    let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
        panic!("a complete ordinary range can be signed");
    };
    assert_eq!(graph.invalid_commits, []);
    assert_eq!(graph.end, FileEnd::AtValidCommit);
    assert!(!graph.frame_failures.is_empty());
}

#[test]
fn classical_and_mixed_signers_refuse_before_modifying_the_writer() {
    let classical = SigningKey::from_bytes(&[3; 32]);
    let hybrid = honest_key();
    let ed = SigningKeyRef::Ed25519(&classical);
    let pq = SigningKeyRef::Composite(&hybrid);
    for signers in [&[ed][..], &[pq, ed], &[ed, pq]] {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(b"signed content", None).unwrap();
        let before = *writer.head().unwrap();
        assert!(matches!(
            writer.add_signed_commit_with_mode(
                signers,
                purrdf_gts::v2::CompositeSigning::Deterministic
            ),
            Err(SegmentWriteError::Signature(
                SignatureWriteError::UnsupportedKey
            ))
        ));
        assert_eq!(writer.head(), Some(&before));
        writer
            .add_signed_commit_with_mode(&[pq], purrdf_gts::v2::CompositeSigning::Deterministic)
            .unwrap();
    }
}

#[test]
fn a_randomness_refusal_does_not_publish_a_deterministic_signature() {
    let key = honest_key();
    let signers = [SigningKeyRef::Composite(&key)];
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"F1", None).unwrap();
    let old_head = *writer.head().unwrap();
    assert!(matches!(
        writer.add_signed_commit(&signers),
        Err(SegmentWriteError::Signature(
            SignatureWriteError::Randomness(_)
        ))
    ));
    assert_eq!(writer.head(), Some(&old_head));
    let mut failed = |_: &mut [u8; 32]| Err(purrdf_gts::writer::RandomnessError::new("no entropy"));
    assert!(matches!(
        writer.add_signed_commit_with_mode(&signers, &mut failed),
        Err(SegmentWriteError::Signature(
            SignatureWriteError::Randomness(_)
        ))
    ));
    assert_eq!(writer.head(), Some(&old_head));
    let mut calls = 0;
    let mut rng = |bytes: &mut [u8; 32]| {
        calls += 1;
        bytes.fill(42);
        Ok(())
    };
    writer
        .add_signed_commit_with_mode(&signers, &mut rng)
        .unwrap();
    assert_eq!(calls, 1);
    let bytes = writer.into_inner();
    assert_ne!(bytes, signed_segment());
    let manifest = json::read(include_str!("fixtures/v2/P6/composite-honest.json")).unwrap();
    let record = pinned_report(&manifest["cases"].as_array().unwrap()[0]);
    let ReadGraph::Second(graph) =
        read_with_signature_inputs(&bytes, ReadCapacity::default(), &inputs(&record)).unwrap()
    else {
        panic!("v2")
    };
    assert_eq!(graph.end, FileEnd::AtAuthenticatedCommit);

    let mut cosigned = bytes;
    let configured = key.clone().with_randomness(|out| {
        out.fill(17);
        Ok(())
    });
    purrdf_gts::v2::append_cosigned_commit(&mut cosigned, &[SigningKeyRef::Composite(&configured)])
        .unwrap();
    let ReadGraph::Second(graph) =
        read_with_signature_inputs(&cosigned, ReadCapacity::default(), &inputs(&record)).unwrap()
    else {
        panic!("expected a generation 2 graph")
    };
    assert_eq!(graph.end, FileEnd::AtAuthenticatedCommit);
    assert_eq!(graph.signatures.len(), 2);
    let mut seeds = [0; composite::SECRET_KEY_LENGTH];
    configured.export_seeds(&mut seeds);
    let imported = composite::SigningKey::from_bytes(&seeds).unwrap();
    assert_eq!(
        imported.verifying_key().to_bytes(),
        key.verifying_key().to_bytes()
    );
    let length = cosigned.len();
    assert!(
        purrdf_gts::v2::append_cosigned_commit(
            &mut cosigned,
            &[SigningKeyRef::Composite(&imported)]
        )
        .is_err()
    );
    assert_eq!(cosigned.len(), length);
}
