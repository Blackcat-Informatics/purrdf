// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native detached proof production and findings against frozen GTS vectors.

use std::path::Path;

use purrdf_gts::v2::proof::{self, Assertion, Commitment, Failure, Finding, Malformed, WriteError};
use purrdf_hash::hex;
use purrdf_lex::{cbor::head, json};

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
