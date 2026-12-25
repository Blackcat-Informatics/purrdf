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
#[path = "support/p11.rs"]
mod p11;
use p11::load;
use purrdf_gts::v2::{
    FrameField, Item, SegmentWriter,
    certification::{
        self, Check, CheckpointRelation, Error, Head, Limits, Mode, Policy, Roles, SignedEvidence,
        Status, Stream, Suffix,
    },
};
use purrdf_hash::{hex, sha2::Sha512};
use purrdf_lex::{cbor, json};
use std::path::Path;

const LIMITS: Limits = Limits {
    bytes: 200_000,
    items: 100,
    item_bytes: 65_536,
    links: 4,
    crls: 16,
    crypto_operations: 400,
    evidence_bytes: 200_000,
};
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

/// A real aligned signature and its independently supplied status cover the
/// complete registry 3 source. A pinned head survives fragmented verification.
#[test]
fn registry_three_certification_accepts_its_exact_checkpoint() {
    let dir = purrdf_testkit::TempDir::for_unit_test().unwrap();
    let manifest = json::read(include_str!("fixtures/v2/P11/manifest.json")).unwrap();
    let scope = Policy {
        // Inside the validity intervals of both certificates and the CRL.
        verification_time: 1_797_742_434,
        ..case_policy(&manifest, &manifest["cases"].as_array().unwrap()[0])
    };
    let mut trust = trust(scope, dir.path(), &manifest);
    trust.ml = vec![openssl::Grant {
        certificate: include_bytes!("golden/registry-three-signer.der").to_vec(),
        issuer: include_bytes!("golden/registry-three-issuer.der").to_vec(),
        first_sequence: Some(1),
        last_sequence: Some(1),
        not_before: None,
        not_after: None,
    }];
    trust.aligned_crls = vec![include_bytes!("golden/registry-three-status.der").to_vec()];
    trust.validate().unwrap();
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"certified bytes", None).unwrap();
    writer.add_commit().unwrap();
    let file = writer.into_inner();
    let mut stream = Stream::new(scope, LIMITS, &trust).unwrap();
    stream.feed(&file).unwrap();
    let prefix = stream.into_prefix().unwrap();
    let roles = Roles {
        ml: Sha512::digest(&trust.ml[0].certificate),
        slh: None,
    };
    let evidence = SignedEvidence {
        signatures: &[include_bytes!("golden/registry-three-signature.der")],
        stamp: None,
        crls: &[],
    };
    let carrier = prefix.certify(roles, &evidence, LIMITS, &trust).unwrap();
    let offset = file.len();
    let purrdf_gts::v2::DedicatedAppend::Appended {
        sink: file, end, ..
    } = purrdf_gts::v2::append_dedicated_checked(
        file.clone(),
        file,
        None,
        purrdf_gts::v2::ReadLimits::default(),
        &purrdf_gts::v2::SignatureInputs::default(),
        None,
        &carrier,
        |sink, bytes| {
            sink.extend_from_slice(bytes);
            Ok(sink.len() as u64)
        },
    )
    .unwrap()
    else {
        panic!("the signed carrier follows a complete release")
    };
    assert_eq!(end, file.len() as u64);
    assert_eq!(&file[offset..], carrier);
    let purrdf_gts::v2::ReadGraph::Second(graph) =
        purrdf_gts::v2::read(&file, purrdf_gts::v2::ReadCapacity::default()).unwrap()
    else {
        panic!("expected a generation 2 file");
    };
    graph.require_current_registry().unwrap();
    assert_eq!(
        graph.lineage_findings,
        [(offset, purrdf_gts::v2::LineageFinding::Begins)]
    );
    let report = certification::verify(&file, scope, LIMITS, &trust).unwrap();
    assert_eq!(report.status, Status::Certified);
    assert_eq!(report.carrier_status, Status::Certified);
    let pin = report.head.unwrap();
    let mut checked = Stream::new(scope, LIMITS, &trust)
        .unwrap()
        .with_checkpoint(pin.clone())
        .unwrap();
    for chunk in file.chunks(61) {
        checked.feed(chunk).unwrap();
    }
    let report = checked.report().unwrap();
    assert_eq!(report.checkpoint, CheckpointRelation::Exact);
    assert!(report.matches_checkpoint(&pin));

    // The evidence survives an ordinary append only for the original extent.
    let mut suffix = SegmentWriter::new(Vec::new()).unwrap();
    suffix.add_blob(b"additional bytes", None).unwrap();
    suffix.add_commit().unwrap();
    checked.feed(&suffix.into_inner()).unwrap();
    let extended = checked.into_report();
    assert_eq!(extended.head.as_ref(), Some(&pin));
    assert_eq!(extended.status, Status::UncertifiedSuffix);
    assert!(!extended.matches_checkpoint(&pin));
}

#[test]
fn reference_heads_signatures_timestamps_and_renewed_carriers() {
    let dir = purrdf_testkit::TempDir::for_unit_test().unwrap();
    let manifest = json::read(include_str!("fixtures/v2/P11/manifest.json")).unwrap();
    assert_eq!(manifest["cases"].as_array().unwrap().len(), 4);
    for case in manifest["cases"].as_array().unwrap() {
        let raw = load(case["wire"].as_str().unwrap());
        let scope = case_policy(&manifest, case);
        let aligned = scope.mode == Mode::Aligned;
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
        let current = SegmentWriter::new(Vec::new()).unwrap().into_inner();
        if aligned {
            let mut at_limit = current.clone();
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
            deep.feed(&current).unwrap();
            deep.feed(&[0x81; 1024]).unwrap();
            assert_eq!(deep.report().unwrap().status, Status::Torn);
            // An initial byte at depth 1025 is refused even before its argument arrives.
            assert!(matches!(
                deep.feed(&[0x19]),
                Err(Error::StructureCapacity(_))
            ));
            assert_eq!(deep.report().unwrap().status, Status::Refused);
            // A walked P1 resync with a mismatching stored identifier is still an opener.
            let mut resync = SegmentWriter::append_resync(
                Vec::new(),
                0,
                std::num::NonZeroUsize::MIN,
                |file, bytes| {
                    file.extend_from_slice(bytes);
                    Ok(file.len() as u64)
                },
            )
            .unwrap()
            .into_inner();
            *resync.last_mut().unwrap() ^= 1;
            let mut first = Stream::new(scope, LIMITS, &trust).unwrap();
            first.feed(&resync).unwrap();
            first.into_prefix().unwrap();
            let mut later = Stream::new(scope, LIMITS, &trust).unwrap();
            later.feed(&raw).unwrap();
            later.feed(&resync).unwrap();
            assert_eq!(later.report().unwrap().suffix, Suffix::Uncertified);
            assert!(matches!(later.into_prefix(), Err(Error::Registry(_))));

            // A break cannot start a child even at the depth limit. The examined
            // extent and suffix are independent of the caller's chunk size.
            let mut invalid = vec![0x81; 1024];
            invalid.push(0xff);
            for split in [0, invalid.len() - 1] {
                let mut scan = Stream::new(scope, LIMITS, &trust).unwrap();
                scan.feed(&raw).unwrap();
                scan.feed(&invalid[..split]).unwrap();
                let failure = scan.feed(&invalid[split..]).unwrap_err();
                let refusal = purrdf_testkit::error_capture::Capture::read(&failure);
                assert_eq!(refusal.code, "gts-v2-certification-structure");
                assert!(
                    matches!(refusal.child("cause").field("offset"),purrdf_hash::error::ErrorValue::ByteCount(offset) if offset == (raw.len()+invalid.len()-1) as u128)
                );
                let report = scan.report().unwrap();
                assert_eq!(report.status, Status::Invalid);
                assert_eq!(report.carrier_status, Status::Invalid);
                assert_eq!(report.head.as_ref(), Some(&head));
                assert_eq!(report.suffix, Suffix::Uncertified);
                assert_eq!(report.length, (raw.len() + invalid.len()) as u64);
            }
            let malformed = [0x82, 1, 2];
            assert!(matches!(
                certification::verify(&malformed, scope, LIMITS, &trust),
                Err(Error::Framing)
            ));
            let mut adjacent = Stream::new(scope, LIMITS, &trust).unwrap();
            adjacent.feed(&current).unwrap();
            adjacent.feed(&current).unwrap();
            adjacent.into_prefix().unwrap();
            let mut inner = Stream::new(scope, LIMITS, &trust).unwrap();
            inner.feed(&current).unwrap();
            inner.feed(&malformed).unwrap();
            inner.feed(&current).unwrap();
            assert!(matches!(inner.into_prefix(), Err(Error::Wire(_))));
            let mut wrong_successor = Stream::new(scope, LIMITS, &trust).unwrap();
            wrong_successor.feed(&raw).unwrap();
            assert!(matches!(
                wrong_successor.feed(&malformed),
                Err(Error::Carrier)
            ));
            assert_eq!(wrong_successor.verified_head(), Some(&head));
        }
        let verified = stream.report().unwrap();
        // The carrier verifies over the original bytes, but its source opener
        // disqualifies the complete file from checkpoint acceptance.
        assert_eq!(verified.head.as_ref(), Some(&head));
        assert!(!verified.matches_checkpoint(&head));
        assert!(matches!(verified.failure, Some(Error::Registry(_))));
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
        assert_eq!(verified.status, Status::Invalid);
        assert_eq!(verified.carrier_status, Status::Certified);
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
        // A refusal preserves the previously verified head.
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
            assert_eq!(result.carrier_status, Status::Refused);
            assert_eq!(result.head.as_ref(), Some(p));
        }
        assert!(matches!(base.into_prefix(), Err(Error::Registry(_))));
        let truncated =
            certification::verify(&raw[..raw.len() - 1], scope, LIMITS, &trust).unwrap();
        assert_eq!(truncated.suffix, Suffix::Torn);
        assert_eq!(truncated.carrier_status, Status::Torn);
        assert_eq!(truncated.head, prior);

        // The signed statement commits to the source header. A fresh registry 3
        // prefix can prepare a statement, but cannot reuse these signatures.
        let mut fresh = Stream::new(scope, LIMITS, &trust).unwrap();
        fresh.feed(&current).unwrap();
        let prefix = fresh.into_prefix().unwrap();
        let rows = carrier_fields(&raw[offset..]);
        let statement = rows[0].as_bytes().unwrap();
        let sig_refs = byte_strings(&rows[1]);
        let crls = byte_strings(&rows[3]);
        let stamp = rows[2]
            .as_array()
            .unwrap()
            .get(1)
            .map(|v| v.as_bytes().unwrap());
        let key = usize::from(head.sequence == 3);
        let roles = Roles {
            ml: Sha512::digest(&trust.ml[key].certificate),
            slh: (!aligned).then(|| Sha512::digest(&trust.slh[key].certificate)),
        };
        assert_ne!(prefix.statement(roles).unwrap(), statement);
        let evidence = SignedEvidence {
            signatures: &sig_refs,
            stamp,
            crls: &crls,
        };
        let bounded = Limits {
            bytes: current.len() as u64,
            ..LIMITS
        };
        assert!(matches!(
            prefix.certify(roles, &evidence, bounded, &trust),
            Err(Error::Capacity)
        ));
        let refusal = prefix
            .certify(roles, &evidence, LIMITS, &trust)
            .unwrap_err();
        // Archival verification checks the imprint before the signers.
        assert!(
            matches!(
                (aligned, &refusal),
                (true, Error::Signer(_)) | (false, Error::Timestamp)
            ),
            "{refusal}"
        );
    }
}

/// Evaluate the supplier's edits, policy and checkpoint without consulting
/// the expected outcome. Each digest covers the edited verification input.
fn negative_cases(bad: &json::Value) -> Vec<(String, json::Value)> {
    use json::Value as Json;
    let mut observations = Vec::new();
    let manifest = json::read(include_str!("fixtures/v2/P11/manifest.json")).unwrap();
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
        let measured = hex::encode(&purrdf_hash::sha2::Sha256::digest(&raw));
        assert_eq!(measured, case["sha256"].as_str().unwrap(), "{name}");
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
        if let Err(error) = trust.validate() {
            assert_eq!(
                error.kind,
                certification::TrustKind::Invalid,
                "{name}: {error}"
            );
            observations.push((
                measured,
                Json::object([
                    ("status", Json::from("invalid_policy")),
                    ("head", Json::Null),
                ]),
            ));
            continue;
        }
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
        if let Some(pin) = pin {
            assert_eq!(
                report.matches_checkpoint(&pin),
                report.status == Status::Certified,
                "{name}"
            );
        }
        if report.carrier_status == Status::Certified {
            assert_eq!(report.status, Status::Invalid);
            assert!(matches!(report.failure, Some(Error::Registry(_))));
        }
        let status = match report.carrier_status {
            Status::Invalid => "invalid",
            Status::Refused => "refused",
            Status::Untrusted => "untrusted",
            Status::Certified => "certified",
            Status::Absent => "absent",
            Status::Torn => "torn",
            Status::CheckpointMismatch => "checkpoint_mismatch",
            Status::UncertifiedSuffix => "uncertified_suffix",
        };
        let verified = report.head.as_ref().map_or(Json::Null, |observed| {
            cases
                .iter()
                .find(|candidate| head(candidate["name"].as_str().unwrap()) == *observed)
                .unwrap_or_else(|| panic!("{name}: unknown verified head {observed:?}"))["name"]
                .clone()
        });
        let mut fields = vec![("status", Json::from(status)), ("head", verified)];
        let relation = match report.checkpoint {
            CheckpointRelation::NotSupplied => None,
            CheckpointRelation::Exact => Some("exact"),
            CheckpointRelation::Ancestor => Some("ancestor"),
            CheckpointRelation::Unseen => Some("unseen"),
        };
        if let Some(relation) = relation {
            fields.push(("checkpoint_relation", Json::from(relation)));
        }
        observations.push((measured, Json::object(fields)));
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
    assert_eq!(observations.len(), 40);
    observations
}

#[test]
fn reference_negative_cases_keep_only_the_previously_verified_head() {
    let bad = json::read(include_str!("fixtures/v2/P11/negative.json")).unwrap();
    for (case, (_, outcome)) in bad["cases"]
        .as_array()
        .unwrap()
        .iter()
        .zip(negative_cases(&bad))
    {
        assert_eq!(
            outcome,
            case["expect"],
            "{}",
            case["name"].as_str().unwrap()
        );
    }
}

fn carrier_fields(carrier: &[u8]) -> Vec<cbor::Value> {
    let header = Item::first(carrier).unwrap().unwrap();
    let frame = Item::first(&carrier[header.bytes().len()..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let bytes = cbor::head::read_bytes(&mut frame.field(FrameField::Payload)).unwrap();
    cbor::decode(bytes, cbor::Limits::default())
        .unwrap()
        .into_array()
        .unwrap()
}

fn byte_strings(list: &cbor::Value) -> Vec<&[u8]> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_bytes().unwrap())
        .collect()
}

fn case_policy<'a>(manifest: &'a json::Value, case: &json::Value) -> Policy<'a> {
    Policy {
        archive: hex::decode_32(manifest["archive"].as_str().unwrap()).unwrap(),
        purpose: manifest["purpose"].as_str().unwrap(),
        mode: match case["mode"].as_u64() {
            Some(1) => Mode::Aligned,
            Some(2) => Mode::Archival,
            other => panic!("unexpected certification mode {other:?}"),
        },
        verification_time: 1_798_761_600,
    }
}

/// Normalize an authenticated time to the suite's OpenSSL display format.
fn observed_time(when: &certification::GenerationTime) -> json::Value {
    const MONTH: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    assert!(when.fraction.is_empty() && !when.leap_second);
    let utc = purrdf_xsd::datetime_from_unix_seconds(when.seconds);
    json::Value::String(format!(
        "Time stamp: {} {:02} {:02}:{:02}:{:02} {} GMT",
        MONTH[usize::from(utc.month()) - 1],
        utc.day(),
        utc.hour(),
        utc.minute(),
        when.seconds.rem_euclid(60),
        utc.year()
    ))
}

fn observed_head(head: &Head) -> json::Value {
    use json::Value as Json;
    Json::array([
        Json::from(head.offset),
        Json::from(head.length),
        Json::String(hex::encode(&head.sha512)),
        Json::String(hex::encode(&head.sha3_512)),
    ])
}

/// Recompute the timestamp imprint from the authenticated carrier at the
/// verified offset. No offset, signature or digest comes from the case result.
fn observed_imprint(carrier: &[u8]) -> json::Value {
    let fields = carrier_fields(carrier);
    let imprint = certification::timestamp_imprint(
        fields[0].as_bytes().unwrap(),
        &byte_strings(&fields[1]),
        &byte_strings(&fields[3]),
    );
    json::Value::String(hex::encode(&imprint))
}

fn observe_heads(suite: &str, writer: &mut impl std::io::Write) {
    use json::Value as Json;
    let manifest = json::read(include_str!("fixtures/v2/P11/manifest.json")).unwrap();
    let dir = purrdf_testkit::TempDir::for_unit_test().unwrap();
    let grants: Vec<_> = ["ml-1", "ml-2", "slh-1", "slh-2"]
        .into_iter()
        .map(|name| (name, Sha512::digest(&load(&format!("{name}.der")))))
        .collect();
    let cases = manifest["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 4);
    for (index, case) in cases.iter().enumerate() {
        let raw = load(case["wire"].as_str().unwrap());
        let scope = case_policy(&manifest, case);
        let trust = trust(scope, dir.path(), &manifest);
        trust.validate().unwrap();
        let report = certification::verify(&raw, scope, LIMITS, &trust).unwrap();
        let head = report.head.as_ref().expect("verified head");
        let proof = report.evidence.as_ref().expect("verified evidence");
        let start = usize::try_from(head.offset).unwrap();
        let parent = certification::verify(&raw[..start], scope, LIMITS, &trust)
            .unwrap()
            .head;
        let names = proof.signers.iter().map(|signer| {
            let &(name, _) = grants
                .iter()
                .find(|(_, digest)| *digest == signer.certificate)
                .expect("authorized signer");
            Json::from(name)
        });
        let row = Json::object([
            ("id", Json::String(format!("P11/manifest.json#{index}"))),
            ("suite_sha256", Json::from(suite)),
            (
                "input_sha256",
                Json::String(hex::encode(&purrdf_hash::sha2::Sha256::digest(&raw))),
            ),
            ("seq", Json::from(head.sequence)),
            ("signer_names", Json::array(names)),
            (
                "signer_cert_sha512",
                Json::array(
                    proof
                        .signers
                        .iter()
                        .map(|s| Json::String(hex::encode(&s.certificate))),
                ),
            ),
            ("parent", parent.as_ref().map_or(Json::Null, observed_head)),
            ("head", observed_head(head)),
            (
                "hashes",
                Json::array(
                    proof
                        .digests
                        .iter()
                        .map(|(_, d)| Json::String(hex::encode(d))),
                ),
            ),
            (
                "timestamp_imprint_sha512",
                proof
                    .timestamp
                    .as_ref()
                    .map_or(Json::Null, |_| observed_imprint(&raw[start..])),
            ),
            (
                "timestamp",
                proof.timestamp.as_ref().map_or(Json::Null, observed_time),
            ),
            (
                "valid",
                Json::Bool(report.carrier_status == Status::Certified),
            ),
        ]);
        writeln!(writer, "{}", json::write_compact(&row)).unwrap();
    }
}

#[test]
#[ignore = "requires the authenticated external GTS suite and an output path"]
fn registry_three_certification_observations() {
    use json::Value as Json;
    use purrdf_hash::sha2::Sha256;
    use std::io::Write as _;

    let setting = |key| {
        std::path::PathBuf::from(std::env::var_os(key).unwrap_or_else(|| panic!("set {key}")))
    };
    let root = setting("PURRDF_GTS_QUALIFICATION_VECTORS");
    let suite = hex::encode(&Sha256::digest(
        &std::fs::read(root.join("SHA256SUMS")).unwrap(),
    ));
    assert_eq!(
        suite,
        "e0ad3732ea132de16ec281cae4d3ba6747034527bf879e078b2c848a90a9be13"
    );
    for entry in std::fs::read_dir(p11::DIR).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        assert_eq!(
            std::fs::read(root.join("P11").join(&name)).unwrap(),
            std::fs::read(entry.path()).unwrap(),
            "certification fixture {name:?}"
        );
    }
    let bad = json::read(include_str!("fixtures/v2/P11/negative.json")).unwrap();
    let rows = negative_cases(&bad);
    let output = setting("PURRDF_GTS_QUALIFICATION_CERTIFICATION");
    let mut writer = std::io::BufWriter::new(std::fs::File::create_new(output).unwrap());
    for (index, (measured, result)) in rows.into_iter().enumerate() {
        let row = Json::object([
            (
                "id",
                Json::from(format!("P11/negative.json#{index}").as_str()),
            ),
            ("suite_sha256", Json::from(suite.as_str())),
            ("input_sha256", Json::from(measured.as_str())),
            ("expect", result),
        ]);
        writeln!(writer, "{}", json::write_compact(&row)).unwrap();
    }
    writer.flush().unwrap();
    let heads = setting("PURRDF_GTS_QUALIFICATION_HEADS");
    let mut writer = std::io::BufWriter::new(std::fs::File::create_new(heads).unwrap());
    observe_heads(&suite, &mut writer);
    writer.flush().unwrap();
}
