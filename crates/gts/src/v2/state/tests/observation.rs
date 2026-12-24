// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A later exposure displaces a head without changing either validator's
//! original signature. A separate host verifies the archived bytes.

use super::super::{
    Current, Delivery, Export, Freshness, Grant,
    observation::{
        Attestation, Check, FieldRange, Instant, Outcome, Scope, Statement, Status, Subject,
        ValidatorGrant,
    },
};
use super::{
    Change, Error, File, Mode, Protection, ReadLimits, Release, ValueName, edit, fixture, meter,
};
use crate::{
    cose::composite,
    v2::{
        CompositeSigning, HeldKey, SignatureInputs,
        secure::Policy,
        signature::{COMPOSITE, key_identifier},
    },
};

#[test]
fn two_validators_disagree_about_the_same_displaced_exposure() {
    let (prefix, pins) = fixture(false);
    let limits = ReadLimits::default();
    let release = Release::admit(&prefix, pins, limits, &mut meter()).unwrap();
    let initial = release.initialize(Protection::Clear, &mut meter()).unwrap();
    let head = release
        .recover(initial.bytes(), None, &mut meter())
        .unwrap()
        .head();
    let mut file = File::new(initial.bytes(), &head);
    let request = edit(
        pins,
        &[Change {
            field: 2,
            index: 7,
            value: Some(&[46, 0]),
        }],
    );
    let export = Export {
        actor: request.actor,
        audience: request.audience,
        expected: head,
    };
    let frozen = release
        .freeze(&mut file, &export, None, &mut meter())
        .unwrap();
    let target = Subject::frozen(&frozen);
    let scope = |purpose| Scope {
        fields: vec![FieldRange {
            field: 2,
            first: 7,
            count: 1,
        }],
        predicate: Some("https://example.org/within-limit"),
        use_for: Some((purpose, request.audience)),
        policy: pins.definition,
        version: "crate-1",
        evidence: vec![pins.definition],
        execution: None,
        transition: None,
    };
    let requested = scope("accept");
    let key_a = composite::SigningKey::from_bytes(&[13; 64]).unwrap();
    let key_b = composite::SigningKey::from_bytes(&[14; 64]).unwrap();
    let public_a = key_a.verifying_key().to_bytes();
    let public_b = key_b.verifying_key().to_bytes();
    let a = key_identifier(COMPOSITE, &public_a);
    let b = key_identifier(COMPOSITE, &public_b);
    let keys = SignatureInputs::new(
        vec![a, b],
        vec![
            HeldKey {
                algorithm: COMPOSITE,
                key_id: a,
                public_key: &public_a,
            },
            HeldKey {
                algorithm: COMPOSITE,
                key_id: b,
                public_key: &public_b,
            },
        ],
    );
    let grants = [a, b].map(|key| ValidatorGrant {
        signer: key,
        role: "validator",
        subject: target,
        scope: &requested,
        from: 4,
        until: 8,
    });
    let claim = |signer, outcome| Statement {
        subject: target.manifest,
        signer,
        outcome,
        scope: scope("accept"),
        claimed: Instant {
            seconds: 5,
            nanos: 30,
        },
        role: "validator",
    };
    let yes = claim(a, Outcome::Pass);
    let no = claim(b, Outcome::Fail);
    let unsigned = release.archive(&frozen, &[], vec![], &mut meter()).unwrap();
    let signed = release
        .archive(
            &frozen,
            &[],
            vec![
                Attestation {
                    statement: &yes,
                    key: &key_a,
                    grant: grants[0],
                    invocation_audience: None,
                    at: 5,
                    mode: CompositeSigning::Deterministic,
                },
                Attestation {
                    statement: &no,
                    key: &key_b,
                    grant: grants[1],
                    invocation_audience: None,
                    at: 5,
                    mode: CompositeSigning::Deterministic,
                },
            ],
            &mut meter(),
        )
        .unwrap();
    release
        .transact(
            &mut file,
            &request,
            Mode::Submit,
            Protection::Clear,
            &mut meter(),
        )
        .unwrap();
    let later = release.recover(&file.data, None, &mut meter()).unwrap();
    assert_eq!(later.image.as_bytes()[30], 46);
    let current = Current {
        instance: head.instance,
        epoch: head.epoch,
        generation: later.head().generation,
        manifest: later.head().manifest,
        decision: None,
    };
    let other = Release::admit(&prefix, pins, limits, &mut meter()).unwrap();
    let check = Check {
        subject: target,
        requested: &requested,
        grants: &grants,
        invocation_audience: None,
        at: 6,
        current: Some(current),
        keys: &keys,
        external: &[],
        time: None,
        graph: None,
        previous_graph: None,
    };
    let verify = |carrier, inputs: &Check<'_>| {
        other
            .verify_observations(carrier, inputs, limits, &mut meter())
            .unwrap()
    };
    let mut missing_signature = unsigned.bytes().to_vec();
    let mut segment = super::SegmentWriter::new(&mut missing_signature).unwrap();
    let signed_graph =
        super::super::evidence::read(signed.bytes(), limits, &keys, &mut meter()).unwrap();
    let assertion = signed_graph
        .blobs
        .iter()
        .find(|blob| blob.bytes.windows(15).any(|v| v == b"gts2 validation"))
        .unwrap();
    evidence_limit(&other, &check, unsigned.bytes(), &assertion.bytes);
    // A valid direct signature on an unscoped P12 statement authenticates
    // the record, but cannot authorize a purpose in the registry 3 archive.
    {
        use purrdf_lex::cbor::{self, Value, Value::Array};
        let mut unscoped = cbor::decode(&assertion.bytes, cbor::Limits::DEFAULT).unwrap();
        let Array(fields) = &mut unscoped else {
            panic!("expected a validation record");
        };
        fields[1] = Value::from(1_u64);
        fields.drain(5..7);
        let mut writer = super::SegmentWriter::new(unsigned.bytes().to_vec()).unwrap();
        writer
            .attest_blob(
                &cbor::encode(&unscoped),
                &key_a,
                CompositeSigning::Deterministic,
            )
            .unwrap();
        writer.add_commit().unwrap();
        let inspected = other
            .verify_observations(&writer.into_inner(), &check, limits, &mut meter())
            .unwrap();
        let row = &inspected.statements[0];
        assert_eq!(row.signature, Status::Verified);
        assert_eq!(row.scope, Status::Unsupported);
        assert_eq!(row.authority, Status::Unsupported);
        assert!(!inspected.accepts(0, false, false));
    }
    segment.add_blob(&assertion.bytes, None).unwrap();
    let external = ValueName::of(b"independent log");
    segment.add_external_blob(external, None).unwrap();
    segment.add_commit().unwrap();
    drop(segment);
    let unauthenticated = verify(&missing_signature, &check);
    assert_eq!(unauthenticated.statements[0].signature, Status::Invalid);
    assert!(!unauthenticated.accepts(0, false, false));
    let mut missing = scope("accept");
    missing.evidence.push(external);
    let failed_fetch = verify(
        &missing_signature,
        &Check {
            requested: &missing,
            external: &[(external, None)],
            ..check
        },
    );
    assert_eq!(failed_fetch.statements[0].completeness, Status::Unavailable);
    assert_eq!(failed_fetch.statements[0].missing, [external]);
    let supplied = verify(
        &missing_signature,
        &Check {
            requested: &missing,
            external: &[(external, Some(b"independent log"))],
            ..check
        },
    );
    assert_eq!(supplied.statements[0].completeness, Status::Verified);
    assert_eq!(supplied.statements[0].scope, Status::Invalid);
    let bare = verify(unsigned.bytes(), &check);
    assert_eq!(bare.image, Status::Verified);
    assert_eq!(bare.statements[0].signature, Status::Absent);
    assert!(!bare.accepts(0, false, false));
    packed_observation(&other, &check, later.image.as_bytes());
    external_observation(&other, &check, later.image.as_bytes());
    let historical = other
        .inspect_observations(
            signed.bytes(),
            &check,
            limits,
            &mut meter(),
            |report, image, meter| {
                assert!(report.accepts(0, false, false));
                let image = image.unwrap();
                let value = image.read(
                    2,
                    7,
                    |subject, access| {
                        assert_eq!(subject, target);
                        assert_eq!((access.field, access.index), (2, 7));
                        Ok(())
                    },
                    meter,
                )?;
                assert!(matches!(
                    value,
                    Some(purrdf_model::layout::Value::Unsigned(44))
                ));
                Ok(report)
            },
        )
        .unwrap();
    assert_eq!(historical.freshness, Freshness::Stale);
    assert_eq!(historical.independent_time, Status::Absent);
    assert!(historical.accepts(0, false, false));
    assert!(!historical.accepts(0, true, false));
    assert!(!historical.accepts(0, false, true));
    assert_eq!(historical.statements.len(), 2);
    assert_eq!(historical.statements[0].claimed, Some(yes.claimed));
    assert_eq!(historical.statements[1].signature, Status::Verified);
    assert_eq!(historical.statements[1].outcome, Some(Outcome::Fail));
    assert!(!historical.accepts(1, false, false));
    let wrong = verify(
        signed.bytes(),
        &Check {
            requested: &scope("discard"),
            ..check
        },
    );
    assert_eq!(wrong.statements[0].scope, Status::Invalid);
    assert_eq!(wrong.statements[0].signature, Status::Verified);
    let untrusted = verify(
        signed.bytes(),
        &Check {
            grants: &[],
            ..check
        },
    );
    assert_eq!(untrusted.statements[0].authority, Status::Untrusted);
    assert_eq!(untrusted.statements[0].signature, Status::Verified);
    let absent = verify(
        signed.bytes(),
        &Check {
            keys: &SignatureInputs::default(),
            ..check
        },
    );
    assert_eq!(absent.statements[0].signature, Status::Unavailable);
    let foreign = verify(
        signed.bytes(),
        &Check {
            subject: Subject {
                epoch: target.epoch + 1,
                ..target
            },
            ..check
        },
    );
    assert_eq!(foreign.image, Status::Invalid);
    assert!(!foreign.accepts(0, false, false));
    let mut changed = signed.bytes().to_vec();
    let at = changed
        .windows(b"within-limit".len())
        .position(|w| w == b"within-limit")
        .unwrap();
    changed[at] ^= 1;
    assert!(
        other
            .verify_observations(&changed, &check, limits, &mut meter())
            .is_err()
    );
    private_archive(&other, signed.bytes(), &key_a, &check);
}

// Count subject and policy before admitting the evidence list. A bad
// first element must not mask a refusal at the list head.
fn evidence_limit(release: &Release<'_>, check: &Check<'_>, prefix: &[u8], claim: &[u8]) {
    use purrdf_lex::cbor::{self, Value, Value::Array};
    let Array(record) = &cbor::decode(claim, cbor::Limits::DEFAULT).unwrap() else {
        panic!("expected a validation record");
    };
    let verify = |entries| {
        let mut value = record.clone();
        value[13] = Array(entries);
        let mut writer = super::SegmentWriter::new(prefix.to_vec()).unwrap();
        writer.add_blob(&cbor::encode(&Array(value)), None).unwrap();
        writer.add_commit().unwrap();
        release.verify_observations(
            &writer.into_inner(),
            check,
            ReadLimits::default(),
            &mut meter(),
        )
    };
    let entries = (0_u64..1022)
        .map(|i| {
            let mut digest = vec![0; 32];
            digest[24..].copy_from_slice(&i.to_be_bytes());
            Array(vec![
                Array(vec![Value::from(1_u64), Value::Bytes(digest)]),
                Value::from(0_u64),
            ])
        })
        .collect();
    assert_eq!(verify(entries).unwrap().statements[0].missing.len(), 1022);
    assert!(matches!(
        verify(vec![Value::from(0_u64); 1023]),
        Err(Error::Capacity {
            resource: super::Resource::References,
            requested: 1025
        })
    ));
}

// A packed manifest can cite a preceding member. It cannot cite a
// later one or occupy the segment whose release it names.
fn packed_observation(release: &Release<'_>, check: &Check<'_>, pixels: &[u8]) {
    use crate::v2::PackMember;
    let image = ValueName::of(pixels);
    let (record, manifest) = release.manifest(1, image.digest, &mut meter()).unwrap();
    let check = Check {
        subject: Subject {
            generation: 1,
            image,
            manifest,
            ..check.subject
        },
        ..*check
    };
    let body = PackMember::Blob {
        bytes: pixels,
        media_type: None,
    };
    let record = PackMember::Blob {
        bytes: &record.0,
        media_type: None,
    };
    let read = |mut writer: super::SegmentWriter<Vec<u8>>, members: &[_]| {
        writer.add_pack(members, 4096.try_into().unwrap()).unwrap();
        writer.add_commit().unwrap();
        release
            .verify_observations(
                &writer.into_inner(),
                &check,
                ReadLimits::default(),
                &mut meter(),
            )
            .unwrap()
    };
    let next = || super::SegmentWriter::new(release.prefix.to_vec()).unwrap();
    let ordered = read(next(), &[body, record]);
    assert_eq!(ordered.image, Status::Verified);
    assert_eq!(ordered.statements[0].completeness, Status::Verified);
    let mut unfinished = next();
    unfinished.add_blob(pixels, None).unwrap();
    let repeated = super::SegmentWriter::new(unfinished.into_inner()).unwrap();
    assert_eq!(read(repeated, &[body, record]).image, Status::Verified);
    assert_eq!(read(next(), &[record, body]).image, Status::Invalid);
    assert_eq!(
        read(super::release_writer(false).0, &[body, record]).image,
        Status::Invalid
    );
    let missing = read(next(), &[record]);
    assert_eq!(missing.image, Status::Incomplete);
    assert_eq!(missing.statements[0].completeness, Status::Incomplete);
    assert_eq!(missing.statements[0].missing, [image]);
}

// A committed external image can follow an uncommitted declaration.
// Its graph pin requires a fresh replay even when it names the release.
fn external_observation(release: &Release<'_>, check: &Check<'_>, pixels: &[u8]) {
    use super::{Meter, Resource, SegmentWriter};
    let image = ValueName::of(pixels);
    let state = check.subject.release;
    let (record, manifest) = release
        .manifest_for(1, image.digest, Some((state, None)), &mut meter())
        .unwrap();
    let check = Check {
        subject: Subject {
            generation: 1,
            image,
            manifest,
            ..check.subject
        },
        graph: Some(super::super::observation::Graph::State(state)),
        external: &[(image, Some(pixels))],
        ..*check
    };
    let mut unfinished = SegmentWriter::new(release.prefix.to_vec()).unwrap();
    unfinished.add_external_blob(image, None).unwrap();
    let mut writer = SegmentWriter::new(unfinished.into_inner()).unwrap();
    writer.add_external_blob(image, None).unwrap();
    writer.add_blob(&record.0, None).unwrap();
    writer.add_commit().unwrap();
    let carrier = writer.into_inner();
    let verify = |work: &mut Meter| {
        release.verify_observations(&carrier, &check, ReadLimits::default(), work)
    };
    let mut work = meter();
    let report = verify(&mut work).unwrap();
    assert_eq!(report.image, Status::Verified);
    assert_eq!(report.statements[0].completeness, Status::Verified);
    let mut limits = work.charges();
    assert_eq!(
        verify(&mut Meter::new(limits)).unwrap().image,
        Status::Verified
    );
    limits[Resource::Work] -= release.prefix.len() as u64;
    let mut limited = Meter::new(limits);
    assert!(matches!(verify(&mut limited), Err(Error::Capacity {
        resource: Resource::Work,
        requested
    }) if requested - limited.charges()[Resource::Work] >= release.prefix.len() as u64));
}

pub(super) fn private_archive(
    release: &Release<'_>,
    member: &[u8],
    signer: &composite::SigningKey,
    check: &Check<'_>,
) -> Status {
    let audience = check.requested.use_for.unwrap().1;
    let (bytes, keys) = super::handoff::seal_member(signer, audience, member);
    let public = signer.verifying_key().to_bytes();
    let key_id = key_identifier(COMPOSITE, &public);
    let publishers = SignatureInputs::new(
        vec![key_id],
        vec![HeldKey {
            key_id,
            algorithm: COMPOSITE,
            public_key: &public,
        }],
    );
    let mut delivery = Delivery {
        audience,
        member: ValueName::of(member),
        outer: Grant {
            publishers: &publishers,
            opening: None,
            checkpoint: Policy::strict(publishers.trusted_keys(), &[COMPOSITE])
                .issue_checkpoint(&bytes)
                .unwrap(),
        },
    };
    let open = |delivery: &Delivery<'_>, check: &Check<'_>| {
        delivery.observations(
            &bytes,
            release,
            check,
            ReadLimits::default(),
            &mut meter(),
            |inner, report, image, _| {
                assert_eq!(inner, member);
                assert!(image.is_some());
                Ok(report)
            },
        )
    };
    let result = match open(&delivery, check) {
        Err(Error::Opaque) => Status::Opaque,
        _ => panic!("missing recipient"),
    };
    delivery.outer.opening = Some(&keys);
    assert!(open(&delivery, check).unwrap().accepts(0, false, false));
    let unverified = open(
        &delivery,
        &Check {
            keys: &SignatureInputs::default(),
            ..*check
        },
    )
    .unwrap();
    assert_eq!(unverified.statements[0].signature, Status::Unavailable);
    assert!(!unverified.accepts(0, false, false));
    delivery.audience[0] ^= 1;
    assert!(matches!(open(&delivery, check), Err(Error::Opaque)));
    result
}
