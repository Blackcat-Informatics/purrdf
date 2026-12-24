// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Separate publisher verification, independent validator authority,
//! freshness, coverage and disclosure checks for frozen observations.

use super::super::{SegmentWriter, observation::private_archive, pin};
use super::{
    Change, File, Mode, Protection, ReadLimits, Release, ValueName, edit, meter, prefix, snapshot,
};
use crate::{
    cose::composite,
    v2::{
        CompositeSigning, HeldKey, SignatureInputs,
        signature::{COMPOSITE, key_identifier},
        state::{
            Current, Freshness,
            observation::{
                Attestation, Check, FieldRange, Instant, Outcome, Scope, Statement, Status,
                Subject, ValidatorGrant,
            },
        },
    },
};
use purrdf_lex::{cbor, json::Value as Json};
mod time;

pub(super) const POLICY: &[u8] = b"maximum 45 minutes";

fn status(judgment: Status) -> Json {
    Json::from(match judgment {
        Status::Verified => "verified",
        Status::Absent => "absent",
        Status::Invalid => "invalid",
        Status::Untrusted => "untrusted",
        Status::Opaque => "opaque",
        Status::Unavailable => "unavailable",
        Status::Incomplete => "incomplete",
        Status::Unsupported => "unsupported",
    })
}
fn fresh(judgment: Freshness) -> Json {
    Json::from(match judgment {
        Freshness::Current => "current",
        Freshness::Stale => "stale",
        Freshness::Invalid => "invalid",
        Freshness::Unknown => "unknown",
    })
}

pub(super) fn observe(label: &str, read: impl Fn(&str) -> Vec<u8>) -> Json {
    let (prefix, pins) = prefix::prefix(label, false);
    let limits = ReadLimits::default();
    let release = Release::admit(&prefix, pins, limits, &mut meter()).unwrap();
    let candidate = release.initialize(Protection::Clear, &mut meter()).unwrap();
    let head = candidate
        .verify_installation(&release, candidate.bytes(), None, &mut meter())
        .unwrap()
        .head();
    let mut file = File::new(candidate.bytes(), &head);
    let frozen = snapshot(&release, &mut file, None);
    let subject = Subject::frozen(&frozen);
    let audience = [0x43; 32];
    let scope = || Scope {
        fields: vec![FieldRange {
            field: 2,
            first: 7,
            count: 1,
        }],
        predicate: None,
        use_for: Some(("accept cargo", audience)),
        policy: ValueName::of(POLICY),
        version: "1",
        evidence: vec![],
        execution: None,
        transition: None,
    };
    let requested = scope();
    let mut public_seed = [0x53; 64];
    public_seed[32..].fill(0x54);
    let first = composite::SigningKey::from_bytes(&public_seed).unwrap();
    let second = composite::SigningKey::from_bytes(&[0x51; 64]).unwrap();
    let public = first.verifying_key().to_bytes();
    assert_eq!(public.as_slice(), read("P12/validator.bin"));
    let other = second.verifying_key().to_bytes();
    let ids = [
        key_identifier(COMPOSITE, &public),
        key_identifier(COMPOSITE, &other),
    ];
    let keys = SignatureInputs::new(
        ids.to_vec(),
        vec![
            HeldKey {
                algorithm: COMPOSITE,
                key_id: ids[0],
                public_key: &public,
            },
            HeldKey {
                algorithm: COMPOSITE,
                key_id: ids[1],
                public_key: &other,
            },
        ],
    );
    let grants = ids.map(|signer| ValidatorGrant {
        signer,
        role: "validator",
        subject,
        scope: &requested,
        from: 1,
        until: i64::MAX,
    });
    let statement = |signer, outcome| Statement {
        subject: subject.manifest,
        signer,
        outcome,
        scope: scope(),
        claimed: Instant {
            seconds: 0,
            nanos: 0,
        },
        role: "validator",
    };
    let pass = statement(ids[0], Outcome::Pass);
    let fail = statement(ids[1], Outcome::Fail);
    let mut claims = Vec::new();
    if label != "unsigned-image" {
        claims.push(Attestation {
            statement: &pass,
            grant: grants[0],
            key: &first,
            at: 100,
            invocation_audience: None,
            mode: CompositeSigning::Deterministic,
        });
    }
    if label == "conflict" {
        claims.push(Attestation {
            statement: &fail,
            grant: grants[1],
            key: &second,
            at: 100,
            invocation_audience: None,
            mode: CompositeSigning::Deterministic,
        });
    }
    let carrier = release.archive(&frozen, &[], claims, &mut meter()).unwrap();
    let bytes = carrier.bytes();
    let changes = [Change {
        field: 2,
        index: 7,
        value: Some(&[46, 0]),
    }];
    let next = release
        .transact(
            &mut file,
            &edit(pins, &changes),
            Mode::Submit,
            Protection::Clear,
            &mut meter(),
        )
        .unwrap()
        .head;
    file.head = next;
    let current = Current {
        instance: next.instance,
        epoch: next.epoch,
        generation: next.generation,
        manifest: next.manifest,
        decision: None,
    };
    let check = Check {
        subject,
        requested: &requested,
        grants: if label == "no-role" { &[] } else { &grants },
        invocation_audience: None,
        at: 100,
        keys: &keys,
        current: (label != "claimed-time").then_some(current),
        external: &[],
        time: None,
        graph: None,
        previous_graph: None,
    };
    let verifier = Release::admit(&prefix, pins, limits, &mut meter()).unwrap();
    let verify = |input: &[u8], check: &Check<'_>| {
        verifier
            .verify_observations(input, check, limits, &mut meter())
            .unwrap()
    };
    let report = if label == "trusted-time" {
        time::examine(bytes, &verifier, &check)
    } else {
        verify(bytes, &check)
    };
    let row = &report.statements[0];
    match label {
        "historical" => {
            let signed = verifier
                .inspect_observations(bytes, &check, limits, &mut meter(), |_, image, budget| {
                    let image = image.unwrap();
                    let value = image.read(
                        2,
                        7,
                        |s, access| {
                            assert_eq!((s, access.field, access.index), (subject, 2, 7));
                            Ok(())
                        },
                        budget,
                    )?;
                    let Some(purrdf_model::layout::Value::Unsigned(value)) = value else {
                        panic!("exposure")
                    };
                    Ok(value)
                })
                .unwrap();
            let live = snapshot(&release, &mut file, None);
            Json::object([
                ("image", status(report.image)),
                ("signed_exposure", Json::from(signed)),
                ("live_exposure", super::exposure(live.objects()[0].1, 7)),
                ("signature", status(row.signature)),
                ("authority", status(row.authority)),
                ("freshness", fresh(report.freshness)),
            ])
        }
        "unsigned-image" => Json::object([
            ("image", status(report.image)),
            ("signature", status(row.signature)),
        ]),
        "no-role" => Json::object([
            ("signature", status(row.signature)),
            ("authority", status(row.authority)),
        ]),
        "conflict" => {
            assert_eq!(report.statements.len(), 2);
            let signatures = report.statements.iter().zip(ids).map(|(r, id)| {
                assert_eq!(r.signer, Some(id));
                assert_eq!(r.authority, Status::Verified);
                status(r.signature)
            });
            let outcomes = report.statements.iter().map(|r| {
                Json::from(match r.outcome {
                    Some(Outcome::Pass) => "pass",
                    Some(Outcome::Fail) => "fail",
                    _ => panic!("missing outcome"),
                })
            });
            Json::object([
                ("signatures", Json::array(signatures)),
                ("outcomes", Json::array(outcomes)),
            ])
        }
        "claimed-time" | "trusted-time" => {
            let bound = match (row.independent_time, report.bound) {
                (Status::Verified, Some(_)) => Json::from("RFC 3161 upper bound"),
                (judgment, None) => status(judgment),
                _ => panic!("inconsistent observation time"),
            };
            Json::object([
                ("independent_time", bound),
                ("freshness", fresh(report.freshness)),
            ])
        }
        "partial-view" => Json::object([(
            "completeness",
            status(private_archive(&verifier, bytes, &first, &check)),
        )]),
        "external" => {
            let asset = b"independent validator log";
            let required = ValueName::of(asset);
            let mut writer = SegmentWriter::new(bytes.to_vec()).unwrap();
            writer.add_external_blob(required, None).unwrap();
            writer.add_commit().unwrap();
            let input = writer.into_inner();
            let mut request = scope();
            request.evidence.push(required);
            let lost = verify(
                &input,
                &Check {
                    requested: &request,
                    external: &[(required, None)],
                    ..check
                },
            );
            let available = verify(
                &input,
                &Check {
                    requested: &request,
                    external: &[(required, Some(asset))],
                    ..check
                },
            );
            assert_eq!(lost.statements[0].missing, [required]);
            assert_eq!(available.statements[0].completeness, Status::Verified);
            Json::object([("completeness", status(lost.statements[0].completeness))])
        }
        "substitution" => {
            let graph =
                crate::v2::state::evidence::read(&prefix, limits, &keys, &mut meter()).unwrap();
            let definition = graph
                .blobs
                .iter()
                .find(|b| b.name == pins.definition)
                .unwrap();
            let mut fields = cbor::decode(&definition.bytes, cbor::Limits::DEFAULT)
                .unwrap()
                .into_array()
                .unwrap();
            fields[4] = pin(b"different schema");
            let substituted = ValueName::of(&cbor::encode(&cbor::Value::Array(fields)));
            let live = snapshot(&release, &mut file, None);
            let mut outcomes = Vec::new();
            for replacement in [
                Subject {
                    epoch: 0,
                    ..subject
                },
                Subject {
                    image: ValueName::of(live.objects()[0].1),
                    ..subject
                },
                Subject {
                    definition: substituted,
                    ..subject
                },
            ] {
                let result = verify(
                    bytes,
                    &Check {
                        subject: replacement,
                        ..check
                    },
                );
                assert!(!result.accepts(0, false, false));
                outcomes.push(result.image);
            }
            let mut wrong_field = scope();
            wrong_field.fields[0].first = 6;
            let mut wrong_policy = scope();
            wrong_policy.policy = ValueName::of(b"maximum 50 minutes");
            for alternate in [&wrong_field, &wrong_policy] {
                let result = verify(
                    bytes,
                    &Check {
                        requested: alternate,
                        ..check
                    },
                );
                assert!(!result.accepts(0, false, false));
                outcomes.push(result.statements[0].scope);
            }
            assert!(outcomes.iter().all(|item| *item == outcomes[0]));
            status(outcomes[0])
        }
        _ => panic!("unknown observation operation {label}"),
    }
}
