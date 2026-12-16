// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Verify real multi-family signatures, historical PKI and chained reference bytes.
//!
//! These explicit verification cases are host-only: the trust adapter runs
//! the `openssl` executable as a child process and the cases read their
//! fixtures and write trust scratch through the filesystem. The DER,
//! signature, timestamp and revocation checks they drive are general
//! semantics with no WebAssembly branch, so `docs/WASM_TESTING.md` gives
//! them no WebAssembly execution; the library they call builds for
//! `wasm32-unknown-unknown`.

#[path = "../examples/certification/openssl.rs"]
mod openssl;
use purrdf_gts::v2::{
    FrameField, Item,
    certification::{
        self, Check, CheckpointRelation, Error, Head, Limits, Mode, Policy, Roles, SignedEvidence,
        Status, Stream, Suffix,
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
    crypto_operations: 400,
    evidence_bytes: 200_000,
};
fn load(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(DIR).join(name)).unwrap()
}

fn granted(name: &str, manifest: &json::Value) -> openssl::Grant {
    let row = &manifest["grant_sequences"][name];
    openssl::Grant {
        certificate: load(&format!("{name}.der")),
        issuer: load("root.der"),
        first_sequence: row[0].as_u64(),
        last_sequence: row[1].as_u64(),
        not_before: None,
        not_after: None,
    }
}
fn trust(scope: Policy<'_>, scratch: &Path, m: &json::Value) -> openssl::Trust {
    let archival = scope.mode == Mode::Archival;
    // The executable is selected independently of the candidate and its trust inputs.
    let executable = std::env::var_os("PURRDF_TEST_OPENSSL").map_or_else(
        || std::path::PathBuf::from("/usr/bin/openssl"),
        std::path::PathBuf::from,
    );
    openssl::Trust {
        operation: std::sync::Mutex::new(()),
        archive: scope.archive,
        purpose: scope.purpose.to_owned(),
        mode: scope.mode,
        executable,
        scratch: scratch.to_path_buf(),
        ml: if archival {
            vec![granted("ml-1", m), granted("ml-2", m)]
        } else {
            vec![granted("ml-1", m)]
        },
        slh: if archival {
            vec![granted("slh-1", m), granted("slh-2", m)]
        } else {
            vec![]
        },
        tsa: if archival {
            vec![granted("tsa", m)]
        } else {
            vec![]
        },
        tsa_policy: vec![43, 6, 1, 4, 1, 0x81, 0xfd, 0x59, 1],
        aligned_crls: if archival {
            vec![]
        } else {
            m["aligned_crls"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| load(r.as_str().unwrap()))
                .collect()
        },
        allowed: m["infrastructure_algorithms"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r.as_str().unwrap().to_owned())
            .collect(),
        max_crl_age_seconds: m["max_crl_age_seconds"].as_u64().unwrap(),
    }
}
#[test]
fn reference_heads_signatures_timestamps_and_renewed_carriers() {
    let dir = purrdf_testkit::TempDir::for_unit_test().unwrap();
    let manifest = json::read(include_str!("fixtures/v2/P11/manifest.json")).unwrap();
    assert_eq!(manifest["cases"].as_array().unwrap().len(), 4);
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
            verification_time: 1_798_761_600,
        };
        let trust = trust(scope, dir.path(), &manifest);
        trust.validate().unwrap();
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
            let mut at_limit = load("source.gts");
            at_limit.extend(std::iter::repeat_n(0x9f, 1023));
            at_limit.extend([0x5f, 0x40, 0xff]);
            at_limit.extend(std::iter::repeat_n(0xff, 1023));
            assert_eq!(
                certification::inspect(&at_limit, scope, LIMITS, &trust, None)
                    .unwrap()
                    .status,
                Status::Absent
            );
            let mut deep = Stream::new(scope, LIMITS, &trust).unwrap();
            deep.feed(&load("source.gts")).unwrap();
            deep.feed(&[0x81; 1024]).unwrap();
            assert_eq!(deep.report().unwrap().status, Status::Torn);
            // An initial byte at depth 1025 is refused even before its argument arrives.
            assert!(matches!(deep.feed(&[0x19]), Err(Error::Capacity)));
            assert_eq!(deep.report().unwrap().status, Status::Refused);
            // A walked P1 resync with a mismatching stored identifier is still an opener.
            let mut file =
                include_bytes!("fixtures/v2/P1/resync-range-leaf0.stored-identifier-differs.bin")
                    .as_slice();
            let resync = loop {
                let item = Item::first(file).unwrap().unwrap().bytes();
                if item.starts_with(&[0x8b, 5]) {
                    break item;
                }
                file = &file[item.len()..];
            };
            let mut first = Stream::new(scope, LIMITS, &trust).unwrap();
            first.feed(resync).unwrap();
            first.into_prefix().unwrap();
            let mut later = Stream::new(scope, LIMITS, &trust).unwrap();
            later.feed(&raw).unwrap();
            later.feed(resync).unwrap();
            assert_eq!(later.report().unwrap().suffix, Suffix::Uncertified);
            later.into_prefix().unwrap();

            // A break cannot start a child even at the depth limit. The examined
            // extent and suffix are independent of the caller's chunk size.
            let mut invalid = vec![0x81; 1024];
            invalid.push(0xff);
            for split in [0, invalid.len() - 1] {
                let mut scan = Stream::new(scope, LIMITS, &trust).unwrap();
                scan.feed(&raw).unwrap();
                scan.feed(&invalid[..split]).unwrap();
                assert!(matches!(scan.feed(&invalid[split..]), Err(Error::Framing)));
                let report = scan.report().unwrap();
                assert_eq!(report.status, Status::Invalid);
                assert_eq!(report.head.as_ref(), Some(&head));
                assert_eq!(report.suffix, Suffix::Uncertified);
                assert_eq!(report.length, (raw.len() + invalid.len()) as u64);
            }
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
        let suites: &[_] = if aligned {
            &[certification::CmsSuite::MlDsa87Sha512]
        } else {
            &[
                certification::CmsSuite::MlDsa87Shake256,
                certification::CmsSuite::SlhDsaSha2_256s,
            ]
        };
        let pins = case["signer_cert_sha512"].as_array().unwrap();
        assert_eq!(pins.len(), suites.len());
        assert_eq!(checked.signers.len(), suites.len());
        for ((signer, suite), pin) in checked.signers.iter().zip(suites).zip(pins) {
            assert_eq!(signer.suite, *suite);
            assert_eq!(hex::encode(&signer.certificate), pin.as_str().unwrap());
        }
        assert_eq!(checked.digests.len(), checked.signers.len());
        assert_eq!(verified.status, Status::Certified);
        let expected_usage =
            &manifest["infrastructure_usage"][if aligned { "aligned" } else { "archival" }];
        for (role, oid) in &checked.infrastructure {
            assert_eq!(expected_usage[*role].as_str(), Some(*oid));
        }
        assert_eq!(checked.infrastructure.len(), if aligned { 5 } else { 8 });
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
                Err(Error::Evidence(e)) if e.kind==certification::TrustKind::Untrusted
            ));
        }
        if head.sequence > 1 {
            let mut fork = load("source.gts");
            fork.extend_from_slice(&raw[head.offset as usize..]);
            assert!(matches!(
                certification::verify(&fork, scope, LIMITS, &trust),
                Err(Error::Extent)
            ));
        }

        let offset = head.offset as usize;
        // Verify the writer's statement, both signatures and the complete carrier
        // against independently generated CMS and frame bytes.
        let mut base = Stream::new(scope, LIMITS, &trust).unwrap();
        base.feed(&raw[..offset]).unwrap();
        let prior = base.report().unwrap().head;
        if let Some(p) = &prior {
            let limited = Limits {
                bytes: p.offset + p.length,
                ..LIMITS
            };
            let result = certification::inspect(&raw, scope, limited, &trust, None).unwrap();
            assert_eq!(result.status, Status::Refused);
            assert_eq!(result.head.as_ref(), Some(p));
        }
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
            ml: Sha512::digest(&trust.ml[key].certificate),
            slh: (!aligned).then(|| Sha512::digest(&trust.slh[key].certificate)),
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
        assert_eq!(truncated.head, prior);
        if aligned {
            // The earlier archival carrier is outside the selected aligned scope.
            // A tighter per-item limit applied on append still covers that prefix.
            let larger = load("archival-1.gts");
            let mut input = Stream::new(scope, LIMITS, &trust).unwrap();
            input.feed(&larger).unwrap();
            let larger = input.into_prefix().unwrap();
            assert!(matches!(
                larger.certify(
                    roles,
                    &evidence,
                    Limits {
                        item_bytes: 16_384,
                        ..LIMITS
                    },
                    &trust
                ),
                Err(Error::Capacity)
            ));
            assert!(matches!(
                larger.certify(roles, &evidence, LIMITS, &trust),
                Err(Error::Signer(_))
            ));
        }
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
    assert_eq!(bad["cases"].as_array().unwrap().len(), 40);
    for case in bad["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let mut raw = load(&format!("{}.gts", case["source"].as_str().unwrap()));
        if let Some(replacement) = case.get("replace_carrier").and_then(json::Value::as_str) {
            raw.truncate(head(case["source"].as_str().unwrap()).offset as usize);
            raw.extend(load(replacement));
        }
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
        let scope = Policy {
            verification_time: case
                .get("timestamp_unix")
                .and_then(json::Value::as_i64)
                .unwrap_or(scope.verification_time),
            ..scope
        };
        let mut trust = trust(scope, dir.path(), &manifest);
        if let Some(name) = case.get("omit_grant").and_then(json::Value::as_str) {
            let cert = granted(name, &manifest).certificate;
            trust.ml.retain(|g| g.certificate != cert);
            trust.slh.retain(|g| g.certificate != cert);
        }
        if let Some(bounds) = case.get("grant_bounds").and_then(json::Value::as_array) {
            let cert = granted(bounds[0].as_str().unwrap(), &manifest).certificate;
            let grant = trust.ml.iter_mut().find(|g| g.certificate == cert).unwrap();
            grant.first_sequence = bounds[1].as_u64();
            grant.last_sequence = bounds[2].as_u64();
        }
        if let Some(name) = case.get("extra_ml_grant").and_then(json::Value::as_str) {
            trust.ml.push(granted(name, &manifest));
        }
        if let Some(name) = case.get("tsa_grant").and_then(json::Value::as_str) {
            trust.tsa = vec![granted(name, &manifest)];
        }
        if let Some(names) = case.get("aligned_crls").and_then(json::Value::as_array) {
            trust.aligned_crls = names
                .iter()
                .map(|name| load(name.as_str().unwrap()))
                .collect();
        }
        if let Some(age) = case
            .get("max_crl_age_seconds")
            .and_then(json::Value::as_u64)
        {
            trust.max_crl_age_seconds = age;
        }
        if let Some(oid) = case
            .get("omit_infrastructure_oid")
            .and_then(json::Value::as_str)
        {
            assert!(trust.allowed.remove(oid));
        }
        if case["expect"]["status"].as_str() == Some("invalid_policy") {
            assert!(trust.validate().is_err(), "{name}");
            continue;
        }
        trust.validate().unwrap();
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
        let pin = case
            .get("checkpoint")
            .and_then(json::Value::as_str)
            .map(head);
        let mut stream = Stream::new(scope, limits, &trust).unwrap();
        if let Some(pin) = &pin {
            stream = stream.with_checkpoint(pin.clone()).unwrap();
        }
        let result = stream.feed(&raw);
        let report = stream.report().unwrap();
        if let Err(e) = result {
            assert_eq!(
                report.failure.as_ref().unwrap().to_string(),
                e.to_string(),
                "{name}"
            );
        }
        let expected_status = match case["expect"]["status"].as_str().unwrap() {
            "invalid" => Status::Invalid,
            "refused" => Status::Refused,
            "untrusted" => Status::Untrusted,
            "certified" => Status::Certified,
            "absent" => Status::Absent,
            "torn" => Status::Torn,
            "checkpoint_mismatch" => Status::CheckpointMismatch,
            other => panic!("{other}"),
        };
        let expected_relation = match case["expect"]
            .get("checkpoint_relation")
            .and_then(json::Value::as_str)
        {
            None => CheckpointRelation::NotSupplied,
            Some("exact") => CheckpointRelation::Exact,
            Some("ancestor") => CheckpointRelation::Ancestor,
            Some("unseen") => CheckpointRelation::Unseen,
            _ => panic!("unexpected relation"),
        };
        assert_eq!(
            report.status, expected_status,
            "{name}: {:?}",
            report.failure
        );
        assert_eq!(report.checkpoint, expected_relation, "{name}");
        if let Some(pin) = pin {
            assert_eq!(
                report.matches_checkpoint(&pin),
                expected_status == Status::Certified,
                "{name}"
            );
        }
        assert_eq!(
            report.head,
            case["expect"]["head"].as_str().map(head),
            "{name}"
        );
        if name == "prefix-sha512" {
            assert_eq!(report.checks.hashes, [Check::Invalid, Check::Valid]);
        }
        if name == "prefix-sha3-512" {
            assert_eq!(report.checks.hashes, [Check::Valid, Check::Invalid]);
        }
        if name == "archival-ml-signature" {
            assert_eq!(report.checks.signers, [Check::Invalid, Check::Valid]);
        }
        if name == "archival-slh-signature" {
            assert_eq!(report.checks.signers, [Check::Valid, Check::Invalid]);
        }
    }
}
