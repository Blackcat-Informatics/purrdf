// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native P5 root, detached proof construction and verification observations.
//! The output arrays are derived from the ordered input identifiers.

use super::{Frozen, Json, array, hex, key_id, text, uint};
use crate::v2::{
    Range,
    proof::{self, Assertion, Commitment, Failure, Finding, Malformed},
};

const ROOTS: &str = "P5/range-roots-1-17.json";
const INCLUSION: &str = "P5/proof-inclusion-all.json";
const CONSISTENCY: &str = "P5/proof-consistency-all.json";
const INCLUSION_FILE: &str = "P5/proof-inclusion-negative.json";
const CONSISTENCY_FILE: &str = "P5/proof-consistency-negative.json";
const RANGE_FILE: &str = "P5/proof-range.json";

pub(super) const ENTRIES: [&str; 6] = [
    ROOTS,
    INCLUSION,
    CONSISTENCY,
    INCLUSION_FILE,
    CONSISTENCY_FILE,
    RANGE_FILE,
];

pub(super) fn label(finding: Finding) -> &'static str {
    match finding {
        Finding::Holds(Assertion::Inclusion) => "proof_holds/inclusion",
        Finding::Holds(Assertion::Consistency) => "proof_holds/consistency",
        Finding::Holds(Assertion::Range) => "proof_holds/range",
        Finding::Malformed(Malformed::Length) => "proof_malformed/length",
        Finding::Malformed(Malformed::Order) => "proof_malformed/order",
        Finding::Malformed(Malformed::Count) => "proof_malformed/count",
        Finding::Failed(Failure::Inclusion) => "proof_failed/inclusion",
        Finding::Failed(Failure::ConsistencyOldRoot) => "proof_failed/consistency_old_root",
        Finding::Failed(Failure::ConsistencyNewRoot) => "proof_failed/consistency_new_root",
        Finding::Failed(Failure::ConsistencyDiverged) => "proof_failed/consistency_diverged",
        Finding::Failed(Failure::Range) => "proof_failed/range",
    }
}

fn identifiers(case: &Json) -> Vec<[u8; 32]> {
    array(&case["identifiers"]).iter().map(key_id).collect()
}

fn roots(ids: &[[u8; 32]]) -> impl Iterator<Item = Commitment> + '_ {
    let mut range = Range::new(&ids[0]);
    ids.iter().enumerate().map(move |(i, id)| {
        if i > 0 {
            range.append(id).unwrap();
        }
        Commitment {
            count: range.count().get(),
            root: range.root(),
        }
    })
}

fn commitment(case: &Json, count: &str, root: &str) -> Commitment {
    Commitment {
        count: uint(&case[count]),
        root: key_id(&case[root]),
    }
}

fn encode(bytes: &[u8]) -> Json {
    Json::String(hex::encode(bytes))
}

fn construct(entry: &str, case: &Json) -> (Json, Finding) {
    let ids = identifiers(case);
    let end = if entry == INCLUSION {
        commitment(case, "count", "root")
    } else {
        commitment(case, "new_count", "new_root")
    };
    assert_eq!(end.count, ids.len() as u64);
    let mut proofs = Vec::new();
    let mut common = None;
    for prefix in roots(&ids) {
        let mut bytes = Vec::new();
        let (record, finding) = if entry == INCLUSION {
            let index = prefix.count - 1;
            proof::write_inclusion(&ids, index, &mut bytes).unwrap();
            (
                Json::object([("index", Json::from(index)), ("proof", encode(&bytes))]),
                proof::verify_inclusion(end, &ids[index as usize], &bytes),
            )
        } else {
            proof::write_consistency(&ids, prefix.count, &mut bytes).unwrap();
            (
                Json::object([
                    ("old_count", Json::from(prefix.count)),
                    ("old_root", encode(&prefix.root)),
                    ("proof", encode(&bytes)),
                ]),
                proof::verify_consistency(prefix, end, &bytes),
            )
        };
        // These jobs require a single finding for every proof in the array.
        assert_eq!(*common.get_or_insert(finding), finding);
        proofs.push(record);
    }
    (Json::array(proofs), common.expect("at least the opener"))
}

fn check(frozen: &Frozen, entry: &str, case: &Json) -> Finding {
    let bytes = frozen.bytes(&format!("P5/{}", text(&case["proof_file"])));
    let proof = proof::admit_detached_proof(&bytes).unwrap();
    match entry {
        INCLUSION_FILE => proof::verify_inclusion(
            commitment(case, "count", "root"),
            &key_id(&case["index_identifier"]),
            proof,
        ),
        CONSISTENCY_FILE => proof::verify_consistency(
            commitment(case, "old_count", "old_root"),
            commitment(case, "new_count", "new_root"),
            proof,
        ),
        RANGE_FILE => {
            proof::verify_range(commitment(case, "count", "root"), &identifiers(case), proof)
        }
        _ => panic!("unknown detached proof {entry}"),
    }
}

pub(super) fn observe(
    frozen: &Frozen,
    entry: &str,
    job: &Json,
    case: &Json,
    suite: &str,
    measured: &str,
) -> Json {
    let mut fields = vec![
        ("id", job["id"].clone()),
        ("suite_sha256", Json::from(suite)),
        ("input_sha256", Json::from(measured)),
    ];
    if entry == ROOTS {
        let ids = identifiers(case);
        let values = Json::object(roots(&ids).map(|c| (c.count.to_string(), encode(&c.root))));
        fields.push(("result", Json::object([("roots", values)])));
    } else {
        let (name, finding) = if matches!(entry, INCLUSION | CONSISTENCY) {
            let (proofs, finding) = construct(entry, case);
            fields.push(("proofs", proofs));
            ("each", finding)
        } else {
            (text(&case["label"]), check(frozen, entry, case))
        };
        let mut wire = Vec::new();
        finding.write(&mut wire).unwrap();
        fields.push(("verify", encode(&wire)));
        fields.push(("result", Json::object([(name, label(finding))])));
    }
    Json::object(fields)
}

// P5 §3.5. Read both operands under the same request used to verify the
// extension. The detached-frame job supplies the later file as its primary.
fn file_finding(case: &Json, source: &[u8], later: &[u8], proof: &[u8]) -> Finding {
    use super::whole;
    let core = case.get("read_result").map(|_| {
        let inputs = whole::reader_inputs(case, false).expect("Core proof reader");
        assert!(!inputs.readers.reads_first());
        inputs
    });
    assert_eq!(text(&case["capacity"]["access"]), "whole");
    let (second_generation, work, labelling) = super::limits(&case["capacity"]);
    let (public, sealing) = whole::operands(case, false);
    let signatures = whole::keys(case, &public, core.as_ref().map(|v| &v.keys));
    let inputs = proof::file::ReadInputs {
        limits: crate::v2::ReadLimits {
            second_generation,
            work,
            labelling: Some(labelling),
            ..crate::v2::ReadLimits::default()
        },
        signatures: &signatures,
        sealing: sealing.as_ref(),
    };
    proof::file::verify(source, later, inputs, proof).unwrap()
}

pub(super) fn companion(
    frozen: &Frozen,
    name: &str,
    case: &Json,
    input: &[u8],
) -> Vec<(&'static str, Json)> {
    let bytes = |key: &str| frozen.bytes(&format!("P5/{}", text(&case[key])));
    let detached = bytes("proof_file");
    let proof = proof::admit_detached_proof(&detached).unwrap();
    let mut fields = Vec::new();
    let record = |file: &[u8]| encode(&super::registry::report(case, file).unwrap());
    let finding = if name == "proof-file-detached-frame" {
        file_finding(case, &bytes("source_file"), input, proof)
    } else {
        fields.push(("read_result", record(input)));
        let finding = if name.starts_with("proof-consistency-") {
            let roots = &case["roots"];
            proof::verify_consistency(
                commitment(roots, "old_count", "old_root"),
                commitment(roots, "new_count", "new_root"),
                proof,
            )
        } else {
            let later = bytes("later_file");
            fields.push(("later_read_result", record(&later)));
            file_finding(case, input, &later, proof)
        };
        let mut wire = Vec::new();
        finding.write(&mut wire).unwrap();
        fields.push(("verify", encode(&wire)));
        finding
    };
    let key = match name {
        "proof-file-empty-source-one-entry"
        | "proof-file-empty-source-one-segment"
        | "proof-file-equal-heads" => "case",
        "proof-file-source-broken" => "source-broken",
        _ => text(&case["label"]),
    };
    fields.push(("result", Json::object([(key, label(finding))])));
    fields
}
