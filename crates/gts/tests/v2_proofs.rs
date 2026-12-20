// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native detached proof production and findings against frozen GTS vectors.

use std::path::Path;

use purrdf_gts::v2::proof::{self, Assertion, Commitment, Failure, Finding, Malformed, WriteError};
use purrdf_hash::hex;
use purrdf_lex::{cbor::head, json};

const REGISTRY: core::num::NonZeroU64 = core::num::NonZeroU64::MIN.saturating_add(2);

fn number(record: &json::Value, key: &str) -> u64 {
    record[key].as_u64().unwrap()
}

fn digest(value: &json::Value) -> [u8; 32] {
    hex::decode_32(value.as_str().unwrap()).unwrap()
}

fn identifiers(case: &json::Value) -> Vec<[u8; 32]> {
    case["identifiers"]
        .as_array()
        .unwrap()
        .iter()
        .map(digest)
        .collect()
}

fn commitment(case: &json::Value, count: &str, root: &str) -> Commitment {
    Commitment {
        count: number(case, count),
        root: digest(&case[root]),
    }
}

fn bytes(case: &json::Value, key: &str) -> Vec<u8> {
    hex::decode(case[key].as_str().unwrap()).unwrap()
}

fn file(case: &json::Value) -> Vec<u8> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v2/P5");
    std::fs::read(directory.join(case["proof_file"].as_str().unwrap())).unwrap()
}

fn assert_finding(finding: Finding, case: &json::Value) {
    let mut output = Vec::new();
    finding.write(&mut output).unwrap();
    assert_eq!(
        output,
        bytes(case, "verify"),
        "{}",
        case["label"].as_str().unwrap()
    );
}

#[test]
fn inclusion_binds_each_leaf_and_reports_the_first_failed_check() {
    let fixture = json::read(include_str!("fixtures/v2/P5/proof-inclusion-all.json")).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 17);
    for case in cases {
        let leaves = identifiers(case);
        let root = commitment(case, "count", "root");
        let proofs = case["proofs"].as_array().unwrap();
        assert_eq!(proofs.len(), leaves.len());
        for proof in proofs {
            let index = number(proof, "index");
            let expected = bytes(proof, "proof");
            let mut output = Vec::new();
            proof::write_inclusion(&leaves, index, &mut output).unwrap();
            assert_eq!(output, expected);
            assert_finding(
                proof::verify_inclusion(root, &leaves[index as usize], &expected),
                case,
            );
        }
    }
    let negative =
        json::read(include_str!("fixtures/v2/P5/proof-inclusion-negative.json")).unwrap();
    let cases = negative["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 6);
    for case in cases {
        assert_finding(
            proof::verify_inclusion(
                commitment(case, "count", "root"),
                &digest(&case["index_identifier"]),
                &file(case),
            ),
            case,
        );
    }
}

#[test]
fn consistency_binds_the_old_root_before_judging_the_extension() {
    let fixture = json::read(include_str!("fixtures/v2/P5/proof-consistency-all.json")).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 17);
    for case in cases {
        let leaves = identifiers(case);
        let new = commitment(case, "new_count", "new_root");
        let proofs = case["proofs"].as_array().unwrap();
        assert_eq!(proofs.len(), leaves.len());
        for proof in proofs {
            let old = commitment(proof, "old_count", "old_root");
            let expected = bytes(proof, "proof");
            let mut output = Vec::new();
            proof::write_consistency(&leaves, old.count, &mut output).unwrap();
            assert_eq!(output, expected);
            assert_finding(proof::verify_consistency(old, new, &expected), case);
        }
    }
    let negative = json::read(include_str!(
        "fixtures/v2/P5/proof-consistency-negative.json"
    ))
    .unwrap();
    let cases = negative["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 6);
    for case in cases {
        assert_finding(
            proof::verify_consistency(
                commitment(case, "old_count", "old_root"),
                commitment(case, "new_count", "new_root"),
                &file(case),
            ),
            case,
        );
    }
}

#[test]
fn a_range_proof_binds_the_ordered_interval_and_exact_leaf_count() {
    let inclusion = json::read(include_str!("fixtures/v2/P5/proof-inclusion-all.json")).unwrap();
    let leaves = identifiers(
        inclusion["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| number(case, "count") == 5)
            .unwrap(),
    );
    let fixture = json::read(include_str!("fixtures/v2/P5/proof-range.json")).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 8);
    for case in cases {
        let input = file(case);
        let verdict = proof::verify_range(
            commitment(case, "count", "root"),
            &identifiers(case),
            &input,
        );
        assert_finding(verdict, case);
        if verdict == Finding::Holds(Assertion::Range) {
            let mut record = input.as_slice();
            assert_eq!(head::read_argument(&mut record, head::ARRAY), Some(4));
            let first = head::read_argument(&mut record, head::UNSIGNED).unwrap();
            let end = head::read_argument(&mut record, head::UNSIGNED).unwrap();
            let mut output = Vec::new();
            proof::write_range(&leaves, first..end, &mut output).unwrap();
            assert_eq!(output, input);
        }
    }
}

#[test]
fn a_range_can_carry_into_the_highest_peak_without_wrapping_the_count() {
    let first = (1_u64 << 63) - 1;
    let end = first + 1;
    let count = u64::MAX;
    let mut input = Vec::new();
    head::write_head(&mut input, head::ARRAY, 4).unwrap();
    for number in [first, end, count] {
        head::write_head(&mut input, head::UNSIGNED, number).unwrap();
    }
    // The supplied leaf completes the height-63 peak. The subtrees on
    // each side contain 63 entries. These arbitrary hashes do not bind
    // the zero digest, so the procedure must reach its root comparison.
    head::write_head(&mut input, head::ARRAY, 126).unwrap();
    for _ in 0..126 {
        head::write_bytes(&mut input, &[0; 32]).unwrap();
    }
    let identifiers = [[0; 32]];
    assert_eq!(
        proof::verify_range(
            Commitment {
                count,
                root: [0; 32]
            },
            &identifiers,
            &input
        ),
        Finding::Failed(Failure::Range),
    );

    let mut output = Vec::new();
    assert!(matches!(
        proof::write_range(&identifiers, 0..2, &mut output),
        Err(WriteError::Order),
    ));
    assert_eq!(output, [0_u8; 0]);
    proof::write_range(&identifiers, 0..1, &mut output).unwrap();
    assert_eq!(output, [0x84, 0, 1, 1, 0x80]);
}

#[test]
fn transport_admission_bounds_bytes_without_reordering_wire_findings() {
    let limit = proof::DETACHED_PROOF_BYTE_LIMIT;
    let digest_count = limit / (head::head_len(32) + 32) + 1;
    let mut input = Vec::new();
    head::write_head(&mut input, head::ARRAY, 3).unwrap();
    head::write_head(&mut input, head::UNSIGNED, 0).unwrap();
    head::write_head(&mut input, head::UNSIGNED, 0).unwrap();
    head::write_head(&mut input, head::ARRAY, digest_count as u64).unwrap();
    for _ in 0..digest_count {
        head::write_bytes(&mut input, &[0; 32]).unwrap();
    }
    assert_eq!(
        proof::admit_detached_proof(&input[..limit]),
        Ok(&input[..limit])
    );
    assert_eq!(
        proof::admit_detached_proof(&input[..=limit]),
        Err(proof::ProofAdmissionError { length: limit + 1 }),
    );
    // With no transport ceiling, shape holds and the zero count comes
    // before the inadmissible path length in the inclusion procedure.
    assert_eq!(
        proof::verify_inclusion(
            Commitment {
                count: 1,
                root: [0; 32]
            },
            &[0; 32],
            &input
        ),
        Finding::Malformed(Malformed::Order),
    );
}

#[test]
fn whole_file_proofs_keep_segment_and_commit_finding_order() {
    use purrdf_gts::v2::proof::file::{self as file_proof, ReadInputs};
    use purrdf_gts::v2::{
        PayloadCapacity, ReadCapacity, ReadLabellingLimits, ReadLimits, SignatureInputs,
    };

    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v2/P5");
    let descriptors = [
        "proof-file-detached-frame.json",
        "proof-file-empty-source-empty-target.json",
        "proof-file-empty-source-one-entry.json",
        "proof-file-empty-source-one-segment.json",
        "proof-file-empty-target.json",
        "proof-file-equal-heads.json",
        "proof-file-negative.json",
        "proof-file-source-broken.json",
        "proof-file.json",
    ];
    let signatures = SignatureInputs::default();
    let (mut verified, mut produced, mut unretained) = (0, 0, 0);
    for descriptor in descriptors {
        let json = std::fs::read_to_string(directory.join(descriptor)).unwrap();
        let cases = json::read(&json).unwrap();
        for case in cases["cases"].as_array().unwrap() {
            let Some(proof_file) = case.get("proof_file").and_then(json::Value::as_str) else {
                continue;
            };
            let load =
                |name: &str| std::fs::read(directory.join(case[name].as_str().unwrap())).unwrap();
            let proof = std::fs::read(directory.join(proof_file)).unwrap();
            let (source, target) = if case.get("source_file").is_some() {
                (load("source_file"), load("input_file"))
            } else {
                (load("input_file"), load("later_file"))
            };
            let cap = &case["capacity"];
            let mut limits = ReadLimits::default();
            assert_eq!(cap["access"].as_str(), Some("whole"));
            limits.second_generation = ReadCapacity {
                payload: PayloadCapacity {
                    stored_bytes_per_frame: number(cap, "stored_bytes_per_frame"),
                    decoded_bytes_per_frame: number(cap, "decoded_bytes_per_frame"),
                    decoded_bytes_per_read: number(cap, "decoded_bytes_per_read"),
                },
                formed_bytes: number(cap, "formed_bytes_per_read"),
                rebuilt_bytes: number(cap, "rebuilt_bytes_per_read"),
                items: number(cap, "items_per_read"),
            };
            limits.labelling = Some(ReadLabellingLimits {
                lines_per_fold: number(cap, "labelled_lines"),
                bytes_per_read: number(cap, "labelled_bytes_per_read"),
            });
            // The proof corpus predates the work budget: its `labelling_units`
            // is no credit of this reader, which walks every fold with the
            // limit 2^64 - 1. The cases run with both credits unbounded.
            limits.work.labelling_units = u64::MAX;
            limits.work.cryptographic_units = u64::MAX;
            let inputs = ReadInputs {
                limits,
                signatures: &signatures,
                sealing: None,
            };
            let finding = file_proof::verify(&source, &target, inputs, &proof)
                .unwrap_or_else(|error| panic!("{proof_file}: {error}"));
            if case.get("verify").is_some() {
                assert_finding(finding, case);
            } else {
                assert_eq!(
                    case["result"]["verify"].as_str(),
                    Some("proof_failed/consistency_diverged")
                );
                assert_eq!(finding, Finding::Failed(Failure::ConsistencyDiverged));
            }
            verified += 1;
            match file_proof::retain_source(&source, inputs) {
                Ok(receipt) => {
                    assert_eq!(
                        file_proof::verify_retained(&receipt, &target, inputs, &proof).unwrap(),
                        finding,
                        "{proof_file}"
                    );
                    if matches!(finding, Finding::Holds(Assertion::Consistency)) {
                        let mut output = Vec::new();
                        file_proof::write(&receipt, &target, inputs, &mut output).unwrap();
                        assert_eq!(output, proof, "{proof_file}");
                        produced += 1;
                    }
                }
                Err(file_proof::Error::SourceNotClean) => {
                    assert_eq!(finding, Finding::Failed(Failure::ConsistencyOldRoot));
                    unretained += 1;
                }
                Err(error) => panic!("{proof_file}: {error}"),
            }
        }
    }
    assert_eq!((verified, produced, unretained), (18, 7, 1));
}

#[test]
fn file_proofs_use_the_first_covering_commit_before_its_own_leaf() {
    use purrdf_gts::v2::proof::file::{self as file_proof, ReadInputs};
    use purrdf_gts::v2::{ReadLimits, SegmentWriter, SignatureInputs};

    let source = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    let mut target = SegmentWriter::new(Vec::new()).unwrap();
    let opener = *target.head().unwrap();
    target.add_blob(b"before the first commit", None).unwrap();
    let first_blob = *target.head().unwrap();
    let first_commit = target.add_commit().unwrap();
    target.add_blob(b"before the second commit", None).unwrap();
    let second_blob = *target.head().unwrap();
    target.add_commit().unwrap();
    let target = target.into_inner();
    let signatures = SignatureInputs::default();
    let inputs = ReadInputs {
        limits: ReadLimits::default(),
        signatures: &signatures,
        sealing: None,
    };

    let envelope = |leaves: &[[u8; 32]]| {
        let mut proof = vec![0x81, 0x84, 0, 0];
        head::write_bytes(&mut proof, &opener).unwrap();
        proof.extend_from_slice(&[0x82, 2]);
        proof::write_inclusion(leaves, 0, &mut proof).unwrap();
        proof
    };
    let original = file_proof::retain_source(&source, inputs).unwrap();
    let mut actual = Vec::new();
    file_proof::write(&original, &target, inputs, &mut actual).unwrap();
    assert_eq!(actual, envelope(&[opener, first_blob]));
    assert_eq!(
        file_proof::verify_retained(&original, &target, inputs, &actual).unwrap(),
        Finding::Holds(Assertion::Consistency)
    );

    let under_second_commit = envelope(&[opener, first_blob, first_commit, second_blob]);
    assert_eq!(
        file_proof::verify_retained(&original, &target, inputs, &under_second_commit).unwrap(),
        Finding::Malformed(Malformed::Count)
    );
}

#[test]
fn a_recovery_refusal_cannot_mask_a_segment_in_file_proof_evidence() {
    use purrdf_gts::v2::proof::file::{self as file_proof, ReadInputs};
    use purrdf_gts::v2::{Item, ReadLimits, SignatureInputs};

    let source = include_bytes!("fixtures/v2/P1/resync-item-limit-region.whole.bin");
    let signatures = SignatureInputs::default();
    let mut inputs = ReadInputs {
        limits: ReadLimits::default(),
        signatures: &signatures,
        sealing: None,
    };
    // The first segment spends 17 bytes before a 4,096-byte recovery charge.
    inputs
        .limits
        .second_generation
        .payload
        .decoded_bytes_per_read = 4_112;
    assert!(matches!(
        file_proof::retain_source(source, inputs),
        Err(file_proof::Error::SourceUnavailable)
    ));

    inputs
        .limits
        .second_generation
        .payload
        .decoded_bytes_per_read += 1;
    let retained = file_proof::retain_source(source, inputs).unwrap();
    let mut proof = Vec::new();
    file_proof::write(&retained, source, inputs, &mut proof).unwrap();
    assert_eq!(proof[0], 0x82, "both segment entries are present");
    assert_eq!(
        file_proof::verify_retained(&retained, source, inputs, &proof).unwrap(),
        Finding::Holds(Assertion::Consistency)
    );

    inputs
        .limits
        .second_generation
        .payload
        .decoded_bytes_per_read -= 1;
    assert!(matches!(
        file_proof::verify_retained(&retained, source, inputs, &proof),
        Err(file_proof::Error::TargetUnavailable)
    ));

    // Exhausting the total in the aligned frame must not hide skipped recovery
    // afterward. The same budget still admits the complete, aligned prefix.
    inputs
        .limits
        .second_generation
        .payload
        .decoded_bytes_per_read = 16;
    assert!(matches!(
        file_proof::retain_source(source, inputs),
        Err(file_proof::Error::SourceUnavailable)
    ));
    let opener = Item::first(source).unwrap().unwrap().bytes().len();
    let frame = Item::first(&source[opener..])
        .unwrap()
        .unwrap()
        .bytes()
        .len();
    assert!(file_proof::retain_source(&source[..opener + frame], inputs).is_ok());

    inputs.limits = ReadLimits::default();
    inputs.limits.second_generation.items = 3;
    assert!(matches!(
        file_proof::retain_source(source, inputs),
        Err(file_proof::Error::SourceUnavailable)
    ));
}

#[test]
fn file_proofs_do_not_collapse_an_unreadable_ordinal() {
    use purrdf_gts::v2::proof::file::{self as file_proof, ReadInputs};
    use purrdf_gts::v2::{ReadLimits, SegmentWriter, SignatureInputs};

    let source = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    let mut target = include_bytes!("fixtures/v2/P1/header-outcome-unreadable-first.bin").to_vec();
    target.extend_from_slice(&source);
    let signatures = SignatureInputs::default();
    let inputs = ReadInputs {
        limits: ReadLimits::default(),
        signatures: &signatures,
        sealing: None,
    };
    let original = file_proof::retain_source(&source, inputs).unwrap();
    let mut proof = Vec::new();
    file_proof::write(&original, &target, inputs, &mut proof).unwrap();
    assert_eq!(
        file_proof::verify_retained(&original, &target, inputs, &proof).unwrap(),
        Finding::Failed(Failure::ConsistencyDiverged)
    );
    assert_eq!(
        file_proof::verify_retained(&original, &source, inputs, &proof).unwrap(),
        Finding::Holds(Assertion::Consistency)
    );
    assert!(matches!(
        file_proof::retain_source(&target, inputs),
        Err(file_proof::Error::SourceUnavailable)
    ));
}

#[test]
fn a_broken_ordinary_frame_without_an_identifier_disqualifies_the_source() {
    use purrdf_gts::v2::proof::file::{self as file_proof, ReadInputs};
    use purrdf_gts::v2::{FrameField, Item, LinkState, ReadLimits, SegmentWriter, SignatureInputs};

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    let opener = *writer.head().unwrap();
    writer.add_blob(b"ordinary frame", None).unwrap();
    let written = writer.into_inner();
    let header_len = Item::first(&written).unwrap().unwrap().bytes().len();
    let header = &written[..header_len];
    let frame = Item::first(&written[header_len..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let mut broken = header.to_vec();
    head::write_head(&mut broken, head::ARRAY, 11).unwrap();
    head::write_head(&mut broken, head::UNSIGNED, 2).unwrap();
    for field in [
        FrameField::FrameType,
        FrameField::Critical,
        FrameField::Transparent,
        FrameField::Content,
        FrameField::DecodedLength,
        FrameField::PayloadDigest,
        FrameField::Storage,
        FrameField::Payload,
        FrameField::Identifier,
        FrameField::Signatures,
    ] {
        if matches!(field, FrameField::PayloadDigest | FrameField::Identifier) {
            broken.push(0);
        } else {
            broken.extend_from_slice(frame.field(field));
        }
    }
    let link = Item::first(&broken[header_len..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap()
        .check_link(&opener, None, REGISTRY);
    assert_eq!(
        (link.state, link.effective_identifier),
        (LinkState::Broken, None)
    );
    let signatures = SignatureInputs::default();
    let inputs = ReadInputs {
        limits: ReadLimits::default(),
        signatures: &signatures,
        sealing: None,
    };
    let receipt = file_proof::retain_source(header, inputs).unwrap();
    let mut proof = Vec::new();
    file_proof::write(&receipt, header, inputs, &mut proof).unwrap();
    assert_eq!(
        file_proof::verify(&broken, header, inputs, &proof).unwrap(),
        Finding::Failed(Failure::ConsistencyOldRoot)
    );
    assert!(matches!(
        file_proof::retain_source(&broken, inputs),
        Err(file_proof::Error::SourceNotClean)
    ));
}
