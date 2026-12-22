// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! First-generation signed vectors against the reader and verifier.
//!
//! Every vector is a GTS file with two signed frames, the key and `kid` that
//! sign them, and the status the format owner expects with and without that key
//! (and the `kid` the verifier reports). The corpus is governed upstream in
//! `gmeow-gts`. With no external corpus selection the test reads the immutable
//! local snapshot. An explicit external run grades the migration revision or
//! the registered labels 5, 6 and 7 in the supplemental supplier revision.
//!
//! [`EXPECTED_DIFFERENCES`] records the exact obsolete expectations in the
//! local snapshot. Every fixture runs, and the supplier revisions have no
//! expected differences.
//!
//! The run prints a `SIGNED-VECTORS:` scoreboard line before any assertion, so
//! a red run still reports what it measured.

use purrdf_ed25519::VerifyingKey;
use purrdf_gts::cose::{Algorithm, VerifyingKeyRef, verify_v1_signatures};
use purrdf_gts::reader::read;
use purrdf_lex::json::Value;
use std::path::{Path, PathBuf};

const MIGRATION_PIN: &str = "49b839649c3527ecccd380bbe4958fb6689c01a6";
const SUPPLIER_TYPING_REVISION: &str = "4358f86ef368d446a6c5ac221276bf7d903f3e75";

/// Local vector, reason and exact disagreement with its frozen expectation.
const EXPECTED_DIFFERENCES: &[(&str, &str, &str)] = &[
    // The local snapshot places unrelated values under registered labels.
    // The supplier corpus uses private labels for these grammar probes.
    (
        "sigalg-depth-8.json",
        "header labels 5 to 7 hold non-byte-string values; RFC 9052 types them",
        "with key, signature 1: status invalid, want valid; with key, signature 1: kid None, want test-kid; with key, signature 2: status invalid, want valid; with key, signature 2: kid None, want test-kid; without key, signature 1: status invalid, want unverified; without key, signature 1: kid None, want test-kid; without key, signature 2: status invalid, want unverified; without key, signature 2: kid None, want test-kid",
    ),
    (
        "sigalg-header-null-bool-values.json",
        "header labels 5 to 7 hold non-byte-string values; RFC 9052 types them",
        "with key, signature 1: status invalid, want valid; with key, signature 1: kid None, want test-kid; with key, signature 2: status invalid, want valid; with key, signature 2: kid None, want test-kid; without key, signature 1: status invalid, want unverified; without key, signature 1: kid None, want test-kid; without key, signature 2: status invalid, want unverified; without key, signature 2: kid None, want test-kid",
    ),
    (
        "sigalg-int-max-value.json",
        "header label 5 holds an integer; RFC 9052 types it as a byte string",
        "with key, signature 1: status invalid, want valid; with key, signature 1: kid None, want test-kid; with key, signature 2: status invalid, want valid; with key, signature 2: kid None, want test-kid; without key, signature 1: status invalid, want unverified; without key, signature 1: kid None, want test-kid; without key, signature 2: status invalid, want unverified; without key, signature 2: kid None, want test-kid",
    ),
    (
        "sigalg-int-min-value.json",
        "header label 5 holds an integer; RFC 9052 types it as a byte string",
        "with key, signature 1: status invalid, want valid; with key, signature 1: kid None, want test-kid; with key, signature 2: status invalid, want valid; with key, signature 2: kid None, want test-kid; without key, signature 1: status invalid, want unverified; without key, signature 1: kid None, want test-kid; without key, signature 2: status invalid, want unverified; without key, signature 2: kid None, want test-kid",
    ),
    (
        "sigalg-text-valid-multibyte.json",
        "header label 5 holds a text string; RFC 9052 types it as a byte string",
        "with key, signature 1: status invalid, want valid; with key, signature 1: kid None, want test-kid; with key, signature 2: status invalid, want valid; with key, signature 2: kid None, want test-kid; without key, signature 1: status invalid, want unverified; without key, signature 1: kid None, want test-kid; without key, signature 2: status invalid, want unverified; without key, signature 2: kid None, want test-kid",
    ),
];

fn corpus() -> (PathBuf, &'static str, usize, bool) {
    match (
        std::env::var_os("PURRDF_GTS_SIGNED_VECTORS"),
        std::env::var_os("PURRDF_GTS_SIGNED_REVISION"),
    ) {
        (None, None) => (
            purrdf_testkit::paths::workspace_root!()
                .join("vectors")
                .join("signed"),
            "local frozen snapshot",
            69,
            true,
        ),
        (Some(dir), Some(revision)) => match revision.to_str() {
            Some(MIGRATION_PIN) => (dir.into(), MIGRATION_PIN, 69, false),
            Some(SUPPLIER_TYPING_REVISION) => (dir.into(), SUPPLIER_TYPING_REVISION, 99, false),
            _ => panic!("unknown supplier signed-vector revision {revision:?}"),
        },
        _ => panic!("set both PURRDF_GTS_SIGNED_VECTORS and PURRDF_GTS_SIGNED_REVISION"),
    }
}

/// `None` when the engine agrees with the vector, else every disagreement.
fn disagreement(directory: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(directory.join(name)).expect("read vector");
    let json = purrdf_lex::json::read(&text).expect("vector is JSON");
    let hex = |key: &str| purrdf_hash::hex::decode(json[key].as_str().expect(key)).expect(key);
    let public: [u8; 32] = hex("pub").try_into().expect("32-byte key");
    let kid = json["kid"].as_str().expect("kid").to_owned();
    let data = hex("gts");
    let key = VerifyingKey::from_bytes(&public).expect("public key");
    let reported = if name == "basic.json" {
        Some(kid.as_str())
    } else if matches!(json["reported_kid"], Value::Null) {
        None
    } else {
        Some(json["reported_kid"].as_str().expect("reported_kid"))
    };
    let (with_key, without_key) = if name == "basic.json" {
        ("valid", "unverified")
    } else {
        (
            json["status_with_key"].as_str().expect("status_with_key"),
            json["status_without_key"]
                .as_str()
                .expect("status_without_key"),
        )
    };
    let mut problems: Vec<String> = Vec::new();
    for (label, want, resolve_key) in [
        ("with key", with_key, true),
        ("without key", without_key, false),
    ] {
        let mut graph = read(&data, false, None);
        if graph.signatures.len() != 2 {
            problems.push(format!(
                "{label}: {} signatures, want 2",
                graph.signatures.len()
            ));
        }
        verify_v1_signatures(&mut graph.signatures, |candidate, algorithm| {
            (resolve_key && candidate == kid.as_bytes() && algorithm == Algorithm::Ed25519)
                .then_some(VerifyingKeyRef::Ed25519(&key))
        });
        for (position, signature) in graph.signatures.iter().enumerate() {
            let signature_number = position + 1;
            if signature.status != want {
                problems.push(format!(
                    "{label}, signature {signature_number}: status {}, want {want}",
                    signature.status
                ));
            }
            if signature.kid.as_deref() != reported {
                problems.push(format!(
                    "{label}, signature {signature_number}: kid {:?}, want {}",
                    signature.kid,
                    reported.unwrap_or("None")
                ));
            }
        }
    }
    (!problems.is_empty()).then(|| problems.join("; "))
}

/// Every carried signed vector agrees with the verifier except the listed
/// differences, and each listed difference still disagrees.
#[test]
fn the_signed_corpus_agrees_with_the_verifier_except_the_listed_differences() {
    let (directory, revision, total, legacy) = corpus();
    let expected = if legacy { EXPECTED_DIFFERENCES } else { &[] };
    let mut names: Vec<String> = std::fs::read_dir(&directory)
        .expect("vectors/signed")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| {
            Path::new(name)
                .extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    names.sort();
    assert_eq!(names.len(), total, "signed-vector count at {revision}");
    let scope = if revision == SUPPLIER_TYPING_REVISION {
        names.retain(|name| {
            name.strip_prefix("sigalg-").is_some_and(|name| {
                let label = name.strip_prefix("unprotected-").unwrap_or(name);
                ["label-5-", "label-6-", "label-7-"]
                    .into_iter()
                    .any(|prefix| label.starts_with(prefix))
            })
        });
        assert_eq!(names.len(), 11, "registered label 5, 6 and 7 cases");
        "registered labels 5, 6 and 7"
    } else {
        "all cases"
    };
    let results: Vec<(String, Option<String>)> = names
        .iter()
        .map(|name| (name.clone(), disagreement(&directory, name)))
        .collect();
    let agreed = results
        .iter()
        .filter(|(_, problem)| problem.is_none())
        .count();
    println!(
        "SIGNED-VECTORS: {revision}, {scope}: agreed {agreed} total {} diverging {}",
        results.len(),
        results.len() - agreed
    );
    let listed = |name: &str| {
        expected
            .iter()
            .find(|(listed, _, _)| *listed == name)
            .map(|(_, _, observed)| *observed)
    };
    let mut drift: Vec<String> = Vec::new();
    for (name, problem) in &results {
        match (problem, listed(name)) {
            (Some(problem), None) => {
                panic!("{name} disagrees and is not a listed difference: {problem}")
            }
            (None, Some(_)) => panic!("{name} now agrees: remove it from EXPECTED_DIFFERENCES"),
            (Some(problem), Some(observed)) if problem != observed => {
                drift.push(format!("{name}: listed {observed:?}, observed {problem:?}"));
            }
            _ => {}
        }
    }
    assert!(
        drift.is_empty(),
        "listed differences changed:\n{}",
        drift.join("\n")
    );
    assert_eq!(
        results
            .iter()
            .filter(|(_, problem)| problem.is_some())
            .count(),
        expected.len()
    );
}
