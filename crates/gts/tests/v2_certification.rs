// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Verify real multi-family signatures, historical PKI and chained reference bytes.

#[path = "../examples/certification/openssl.rs"]
mod openssl;
use purrdf_gts::v2::{
    FrameField, Item,
    certification::{
        self, Error, Head, Limits, Mode, Policy, Roles, SignedEvidence, Stream, Suffix,
    },
};
use purrdf_hash::{hex, sha2::Sha512};
use purrdf_lex::{cbor, json};
use std::path::Path;

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/v2/P11");
const LIMITS: Limits = Limits {
    bytes: 200_000,
    items: 100,
    item_bytes: 65_536,
    links: 4,
    crls: 16,
    crypto_operations: 16,
    evidence_bytes: 200_000,
};
fn load(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(DIR).join(name)).unwrap()
}

#[test]
fn reference_heads_signatures_timestamps_and_renewed_carriers() {
    let dir = purrdf_testkit::TempDir::for_unit_test().unwrap();
    let manifest = json::read(include_str!("fixtures/v2/P11/manifest.json")).unwrap();
    let archive = hex::decode_32(manifest["archive"].as_str().unwrap()).unwrap();
    for case in manifest["cases"].as_array().unwrap() {
        let raw = load(case["wire"].as_str().unwrap());
        let aligned = case["mode"].as_u64() == Some(1);
        let mode = if aligned {
            Mode::Aligned
        } else {
            Mode::Archival
        };
        let scope = Policy {
            archive,
            purpose: manifest["purpose"].as_str().unwrap(),
            mode,
            verification_time: 1_800_000_000,
        };
        let root = load("root.der");
        let tsa = load("tsa.der");
        let trust = openssl::Trust {
            operation: std::sync::Mutex::new(()),
            scope,
            now: 1_800_000_000,
            executable: Path::new("openssl"),
            scratch: dir.path(),
            issuer: &root,
            ml: vec![load("ml-1.der"), load("ml-2.der")],
            slh: vec![load("slh-1.der"), load("slh-2.der")],
            tsa: &tsa,
            tsa_policy: &[43, 6, 1, 4, 1, 0x81, 0xfd, 0x59, 1],
        };
        let mut stream = Stream::new(scope, LIMITS, &trust).unwrap();
        for chunk in raw.chunks(61) {
            stream.feed(chunk).unwrap();
        }
        let expected = case["head"].as_array().unwrap();
        let digest = |n: usize| -> [u8; 64] {
            hex::decode(expected[n].as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap()
        };
        let head = Head {
            sequence: case["seq"].as_u64().unwrap(),
            offset: expected[0].as_u64().unwrap(),
            length: expected[1].as_u64().unwrap(),
            sha512: digest(2),
            sha3_512: digest(3),
        };
        if aligned {
            let malformed = [0x82, 1, 2];
            assert!(matches!(
                certification::verify(&malformed, scope, LIMITS, &trust),
                Err(Error::Framing)
            ));
            let mut wrong_successor = Stream::new(scope, LIMITS, &trust).unwrap();
            wrong_successor.feed(&raw).unwrap();
            assert!(matches!(
                wrong_successor.feed(&malformed),
                Err(Error::Carrier)
            ));
            assert_eq!(wrong_successor.verified_head(), Some(&head));
        }
        let verified = stream.report().unwrap();
        assert!(verified.matches_checkpoint(&head));
        let checked = verified.evidence.as_ref().unwrap();
        assert_eq!(checked.signers.len(), if aligned { 1 } else { 2 });
        assert_eq!(checked.digests.len(), checked.signers.len());
        let purrdf_gts::v2::ReadGraph::Second(graph) =
            purrdf_gts::v2::read(&raw, purrdf_gts::v2::ReadCapacity::default()).unwrap()
        else {
            panic!("v2 file")
        };
        assert!(graph.frame_failures.is_empty());
        let mut plain =
            purrdf_gts::v2::forward::Stream::new(purrdf_gts::v2::ReadCapacity::default());
        let mut carriers = 0;
        plain
            .feed(&raw, |event| {
                if let purrdf_gts::v2::forward::Event::Frame {
                    frame_type: Some(20),
                    payload,
                    unknown_type,
                    ..
                } = event
                {
                    assert_eq!(payload, purrdf_gts::v2::PayloadOutcome::Verified);
                    assert!(unknown_type.is_none());
                    carriers += 1;
                }
            })
            .unwrap();
        assert_eq!(carriers, head.sequence);
        if let Some(when) = &checked.timestamp {
            assert!(matches!(
                certification::verify(
                    &raw,
                    Policy {
                        verification_time: when.seconds - 1,
                        ..scope
                    },
                    LIMITS,
                    &trust
                ),
                Err(Error::Timestamp)
            ));
        }
        if head.sequence > 1 {
            let mut fork = load("source.gts");
            fork.extend_from_slice(&raw[head.offset as usize..]);
            assert!(matches!(
                certification::verify(&fork, scope, LIMITS, &trust),
                Err(Error::Predecessor)
            ));
        }

        let offset = head.offset as usize;
        // Verify the writer's statement, both signatures and the complete carrier
        // against independently generated CMS and frame bytes.
        let mut base = Stream::new(scope, LIMITS, &trust).unwrap();
        base.feed(&raw[..offset]).unwrap();
        let prior = base.report().unwrap();
        let prefix = base.into_prefix().unwrap();
        let header = Item::first(&raw[offset..]).unwrap().unwrap();
        let f = Item::first(&raw[offset + header.bytes().len()..])
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        let data = cbor::head::read_bytes(&mut f.field(FrameField::Payload)).unwrap();
        let value = cbor::decode(data, cbor::Limits::default()).unwrap();
        let cbor::Value::Array(rows) = &value else {
            panic!("expected certification")
        };
        let statement = rows[0].as_bytes().unwrap();
        let array = |v: &cbor::Value| {
            if let cbor::Value::Array(rows) = v {
                rows.iter()
                    .map(|v| v.as_bytes().unwrap().to_vec())
                    .collect::<Vec<_>>()
            } else {
                panic!("list")
            }
        };
        let sigs = array(&rows[1]);
        let crls = array(&rows[3]);
        let cbor::Value::Array(stamp) = &rows[2] else {
            panic!("timestamp option")
        };
        let stamp = stamp.get(1).map(|v| v.as_bytes().unwrap());
        let sig_refs: Vec<_> = sigs.iter().map(Vec::as_slice).collect();
        let crls: Vec<_> = crls.iter().map(Vec::as_slice).collect();
        let key = usize::from(head.sequence == 3);
        let roles = Roles {
            ml: Sha512::digest(&trust.ml[key]),
            slh: (!aligned).then(|| Sha512::digest(&trust.slh[key])),
        };
        assert_eq!(prefix.statement(roles).unwrap(), statement);
        let evidence = SignedEvidence {
            signatures: &sig_refs,
            stamp,
            crls: &crls,
        };
        assert_eq!(
            prefix.certify(roles, &evidence, LIMITS, &trust).unwrap(),
            raw[offset..]
        );
        let mut bounded = LIMITS;
        bounded.bytes = (raw.len() - 1) as u64;
        assert!(matches!(
            prefix.certify(roles, &evidence, bounded, &trust),
            Err(Error::Capacity)
        ));
        if head.sequence > 1 {
            let budget = Limits {
                links: head.sequence - 1,
                ..LIMITS
            };
            assert!(matches!(
                prefix.certify(roles, &evidence, budget, &trust),
                Err(Error::Capacity)
            ));
        }
        let truncated =
            certification::verify(&raw[..raw.len() - 1], scope, LIMITS, &trust).unwrap();
        assert_eq!(truncated.suffix, Suffix::Torn);
        assert_eq!(truncated.head, prior.head);
        if aligned {
            let mut invalid = sigs[0].clone();
            let last = invalid.last_mut().unwrap();
            *last ^= 1;
            assert!(matches!(
                prefix.certify(
                    roles,
                    &SignedEvidence {
                        signatures: &[&invalid],
                        ..evidence
                    },
                    LIMITS,
                    &trust
                ),
                Err(Error::Signer(_))
            ));
        } else {
            let mut changed = stamp.unwrap().to_vec();
            let last = changed.last_mut().unwrap();
            *last ^= 1;
            assert!(
                prefix
                    .certify(
                        roles,
                        &SignedEvidence {
                            stamp: Some(&changed),
                            ..evidence
                        },
                        LIMITS,
                        &trust
                    )
                    .is_err()
            );
        }
    }
}

#[test]
fn reference_negative_cases_keep_only_the_previously_verified_head() {
    let manifest = json::read(include_str!("fixtures/v2/P11/manifest.json")).unwrap();
    let bad = json::read(include_str!("fixtures/v2/P11/negative.json")).unwrap();
    let dir = purrdf_testkit::TempDir::for_unit_test().unwrap();
    let root = load("root.der");
    let tsa = load("tsa.der");
    let cases = manifest["cases"].as_array().unwrap();
    let head = |name: &str| {
        let case = cases
            .iter()
            .find(|case| case["name"].as_str() == Some(name))
            .unwrap();
        let row = case["head"].as_array().unwrap();
        let digest = |i: usize| {
            hex::decode(row[i].as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap()
        };
        Head {
            sequence: case["seq"].as_u64().unwrap(),
            offset: row[0].as_u64().unwrap(),
            length: row[1].as_u64().unwrap(),
            sha512: digest(2),
            sha3_512: digest(3),
        }
    };
    for case in bad["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let mut raw = load(&format!("{}.gts", case["source"].as_str().unwrap()));
        if let Some(patches) = case.get("patches") {
            for patch in patches.as_array().unwrap() {
                let patch = patch.as_array().unwrap();
                let offset = patch[0].as_u64().unwrap() as usize;
                let value = hex::decode(patch[1].as_str().unwrap()).unwrap();
                raw[offset..offset + value.len()].copy_from_slice(&value);
            }
        }
        if let Some(size) = case.get("truncate") {
            raw.truncate(size.as_u64().unwrap() as usize);
        }
        assert_eq!(
            hex::encode(&purrdf_hash::sha2::Sha256::digest(&raw)),
            case["sha256"].as_str().unwrap(),
            "{name}"
        );
        let scope = Policy {
            archive: hex::decode_32(manifest["archive"].as_str().unwrap()).unwrap(),
            purpose: manifest["purpose"].as_str().unwrap(),
            mode: if case.get("mode").and_then(json::Value::as_u64) == Some(1) {
                Mode::Aligned
            } else {
                Mode::Archival
            },
            verification_time: 1_798_761_600,
        };
        let omit = case.get("omit_grant").and_then(json::Value::as_str);
        let grants = |family: &str| {
            [1, 2]
                .into_iter()
                .map(|n| format!("{family}-{n}"))
                .filter(|n| Some(n.as_str()) != omit)
                .map(|n| load(&format!("{n}.der")))
                .collect()
        };
        let trust = openssl::Trust {
            operation: std::sync::Mutex::new(()),
            scope,
            now: scope.verification_time,
            executable: Path::new("openssl"),
            scratch: dir.path(),
            issuer: &root,
            ml: grants("ml"),
            slh: grants("slh"),
            tsa: &tsa,
            tsa_policy: &[43, 6, 1, 4, 1, 0x81, 0xfd, 0x59, 1],
        };
        let mut limits = LIMITS;
        if let Some(rule) = case.get("limits") {
            for (field, current) in [
                ("links", &mut limits.links),
                ("crls", &mut limits.crls),
                ("evidence_bytes", &mut limits.evidence_bytes),
                ("crypto_operations", &mut limits.crypto_operations),
            ] {
                if let Some(v) = rule.get(field) {
                    *current = v.as_u64().unwrap();
                }
            }
        }
        let mut stream = Stream::new(scope, limits, &trust).unwrap();
        let result = stream.feed(&raw);
        let outcome = match result {
            Err(Error::Evidence(e)) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                "untrusted"
            }
            Err(Error::Evidence(e)) if e.kind() == std::io::ErrorKind::InvalidData => "invalid",
            Err(Error::Digest(_) | Error::Signer(_) | Error::Predecessor | Error::Timestamp) => {
                "invalid"
            }
            Err(Error::Capacity) => "refused",
            Err(e) => panic!("{name}: {e:?}"),
            Ok(()) => {
                let report = stream.report().unwrap();
                if report.suffix == Suffix::Torn {
                    "torn"
                } else if case
                    .get("checkpoint")
                    .and_then(json::Value::as_str)
                    .is_some_and(|pin| !report.matches_checkpoint(&head(pin)))
                {
                    "checkpoint_mismatch"
                } else if report.head.is_none() {
                    "absent"
                } else {
                    "verified"
                }
            }
        };
        assert_eq!(
            outcome,
            case["expect"]["status"].as_str().unwrap(),
            "{name}"
        );
        let expected = case["expect"]["head"].as_str().map(head);
        assert_eq!(stream.verified_head(), expected.as_ref(), "{name}");
    }
}
