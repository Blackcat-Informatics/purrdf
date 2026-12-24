// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! W3C RDF Dataset Canonicalization (RDFC-1.0) conformance gate.
//!
//! The vendored W3C `rdf-canon` test suite (`tests/fixtures/rdfc/`, see
//! `SOURCE.md`) is the acceptance gate for the native canonicalizer. Each
//! `testNNN-in.nq` input is parsed with the native [`purrdf_rdf::parse_dataset`] codec,
//! canonicalized by [`purrdf_rdf::canonical_rdfc10`] and compared byte for
//! byte with `testNNN-rdfc10.nq`. The input without an expected document
//! must produce a work-budget refusal.
//!
//! The suite includes the hard automorphism vectors (test053–test058 etc.) whose
//! blank-node symmetries can only be resolved by RDFC-1.0's n-degree permutation
//! backtracking — a weaker (hash-only) implementation fails them.
//!
//! ## Sharding + heavy carve-out for the 25 s per-test budget
//!
//! The full 65-fixture suite runs ~28–32 s on CI, over the always-on 25 s budget.
//! Per-fixture timing (2026-06-26) showed the cost is NOT spread: exactly one
//! vector — `test074` (the sole negative/poison fixture; ~5.3 s isolated-local on
//! the call-budget guard) — dominates, while every other fixture canonicalizes in
//! ≤ ~0.02 s. So:
//!
//! - `test074` is carved into the OFF-GATE [`w3c_rdfc10_heavy_offgate`] test (maint
//!   lane only; excluded from the per-commit gate via `default-filter` in
//!   `.config/nextest.toml`), mirroring the `corpus_parity_heavy_offgate` precedent.
//! - The remaining 64 (all cheap) vectors are split across [`NUM_SHARDS`] gated
//!   `#[test]` fns (`w3c_rdfc10_shard_{0..3}`) by a stable FNV-1a hash of the test
//!   stem so nextest runs them in parallel; each gated shard is well under 1 s.
//! - A cheap [`w3c_inventory`] test guards against fixture loss (incl. the carved
//!   heavy stems) without running any canonicalization.

use purrdf_core::FastSet;
use std::path::{Path, PathBuf};

use purrdf_rdf::{
    AttestationError, NativeRdfFormat, canonical_rdfc10, parse_dataset, rdfc12::CanonHash,
};
use purrdf_testkit::cases::{CaseRecord, Grade, RowUnit, SliceRecord, Source};

/// Tests that specify `rdfc:hashAlgorithm "SHA384"` in the W3C manifest (the rest
/// use the SHA-256 default). As of the vendored suite this is exactly `test075`
/// ("blank node - diamond (uses SHA-384)").
const SHA384_TESTS: &[&str] = &["test075"];

/// How many independent shard tests the GATED (non-heavy) subset is split across.
const NUM_SHARDS: usize = 4;

/// OFF-GATE heavy fixtures: stems whose canonicalization is too slow to fit the 25 s
/// always-on per-test budget. Carved out of the gated shards and exercised
/// only on the maint lane via [`w3c_rdfc10_heavy_offgate`].
///
/// Current entry: `test074` — the suite's sole negative/poison vector. The native
/// canonicalizer takes ~5.3 s isolated-local before the call-budget guard refuses (the
/// pathological all-blank graph); on a contended 4-core CI runner that can balloon
/// past budget. Every other vector canonicalizes in ≤ ~0.02 s. Mirrors the
/// `corpus_parity_heavy_offgate` precedent in `sparql_eval_parity.rs`.
const HEAVY_OFFGATE_STEMS: &[&str] = &["test074"];

fn is_heavy_offgate(stem: &str) -> bool {
    HEAVY_OFFGATE_STEMS.contains(&stem)
}

fn hash_for(stem: &str) -> CanonHash {
    if SHA384_TESTS.contains(&stem) {
        CanonHash::Sha384
    } else {
        CanonHash::Sha256
    }
}

/// A test stem's shard id: its stable FNV-1a digest ([`purrdf_hash::fnv`]) modulo
/// the shard count.
fn shard_of(stem: &str) -> usize {
    (purrdf_hash::fnv::fnv1a64(stem.as_bytes()) % NUM_SHARDS as u64) as usize
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rdfc")
}

/// All `testNNN-in.nq` input fixture paths, sorted.
fn all_inputs(dir: &Path) -> Vec<PathBuf> {
    let mut inputs: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("fixtures/rdfc present")
        .map(|entry| entry.expect("read RDFC fixture directory entry").path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with("-in.nq"))
        })
        .collect();
    inputs.sort();
    inputs
}

fn stem_of(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix("-in.nq"))
        .expect("input stem")
        .to_owned()
}

/// The matrix row and slice of the canonicalization fixtures.
const ROW: &str = "RDFC-1.0 canonicalization";
const SLICE: &str = "rdfc10/w3c";
const INVENTORY: &str = "rdfc10/inventory";
const PROFILE: &str = "REC-rdf-canon-20240521";

/// The vectors share one slice across the four shards and the poison test.
fn emit_slice() {
    SliceRecord::rust(
        SLICE,
        ROW,
        "vendored input",
        "test function",
        RowUnit::Group,
        env!("CARGO_PKG_VERSION"),
    )
    .emit();
}

/// The observed token of a canonicalization refusal: `refused:` and the
/// error's stable variant code without its `canonical-` family prefix
/// (`refused:budget`), so a budget refusal and any other refusal stay distinct
/// in the record.
fn refused(error: &AttestationError) -> String {
    let code = match error {
        AttestationError::Canon(cause) => purrdf_testkit::error_capture::Capture::read(cause).code,
        _ => purrdf_testkit::error_capture::Capture::read(error).code,
    };
    format!(
        "refused:{}",
        code.strip_prefix("canonical-").unwrap_or(code)
    )
}

/// One case record for `input`: the engine's `observed` outcome, graded
/// `failure` when it carries a message.
fn emit_case(
    scope: &str,
    input: &Path,
    stem: &str,
    negative: bool,
    observed: &str,
    failure: Option<&str>,
) {
    let record = CaseRecord::new(
        SLICE,
        &Source {
            origin: "W3C rdf-canon",
            root: "crates/rdf/tests/fixtures/rdfc",
            revision: "5ffaaa13c0e19a2a2f9e60d0ecd9efaf3edab633",
            profile: PROFILE,
        },
        &purrdf_testkit::cases::pin(input),
        stem,
    )
    .kind(if negative {
        "negative-poison"
    } else if hash_for(stem) == CanonHash::Sha384 {
        "eval-sha384"
    } else {
        "eval-sha256"
    })
    .group(scope)
    .observed(observed);
    match failure {
        None => record.emit(),
        Some(message) => record
            .graded(Grade::Fail, message.lines().next().unwrap_or_default())
            .emit(),
    }
}

/// Run the W3C RDFC-1.0 fixtures whose stem satisfies `include`, collecting failures.
/// This is the SINGLE correctness path shared by the gated shards and the off-gate
/// heavy test — same eval (positive) and negative (poison call-budget) semantics.
fn run_w3c_fixtures(scope: &str, include: &dyn Fn(&str) -> bool) {
    let dir = fixtures_dir();
    let inputs: Vec<PathBuf> = all_inputs(&dir)
        .into_iter()
        .filter(|p| include(&stem_of(p)))
        .collect();

    let mut failures: Vec<String> = Vec::new();
    emit_slice();

    for input in &inputs {
        let before = failures.len();
        let stem = stem_of(input);
        let expected_path = dir.join(format!("{stem}-rdfc10.nq"));
        let positive = expected_path
            .try_exists()
            .expect("read RDFC output metadata");
        let in_text = std::fs::read_to_string(input).expect("read input");
        let quads = match parse_dataset(
            in_text.as_bytes(),
            NativeRdfFormat::NQuads.media_type(),
            None,
        ) {
            Ok(d) => d,
            Err(e) => {
                failures.push(format!("{stem}: native N-Quads parse failed: {e}"));
                emit_case(
                    scope,
                    input,
                    &stem,
                    !positive,
                    "refused:parse",
                    failures.last().map(String::as_str),
                );
                continue;
            }
        };

        let outcome = canonical_rdfc10(
            &quads,
            hash_for(&stem),
            &mut purrdf_core::CanonicalizationControl::new(
                purrdf_rdf::rdfc12::RDFC_V2_CORPUS_POLICY,
                None,
            ),
        );
        let observed = match &outcome {
            Ok(document) => format!(
                "canonicalized:sha256:{}",
                purrdf_testkit::vectors::sha256_hex(document.nquads().as_bytes())
            ),
            Err(error) => refused(error),
        };
        if positive {
            match outcome {
                Ok(canonical) => {
                    let actual = canonical.nquads();
                    let expected = std::fs::read_to_string(&expected_path).expect("read expected");
                    // Ordering and final line feeds are part of the byte identity.
                    if actual != expected {
                        failures.push(format!(
                            "{stem}: canonical output mismatch\n--- expected ---\n{expected}\n--- actual ---\n{actual}"
                        ));
                    }
                }
                Err(error) => failures.push(format!(
                    "{stem}: canonicalization refused a positive test: {error}"
                )),
            }
        } else {
            // Negative poison input must return the native work-budget refusal.
            match outcome {
                Err(AttestationError::Canon(purrdf_rdf::CanonError::BudgetExceeded { .. })) => {}
                Err(error) => failures.push(format!(
                    "{stem}: NEGATIVE test returned a different refusal: {error}"
                )),
                Ok(_) => failures.push(format!(
                    "{stem}: NEGATIVE poison test unexpectedly canonicalized"
                )),
            }
        }
        emit_case(
            scope,
            input,
            &stem,
            !positive,
            &observed,
            failures.get(before).map(String::as_str),
        );
    }

    assert!(
        failures.is_empty(),
        "W3C RDFC-1.0 [{scope}] conformance failures ({}):\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// One gated shard: the cheap fixtures assigned to `shard` by [`shard_of`], with the
/// [`HEAVY_OFFGATE_STEMS`] carved out so the gated wall time stays well under budget.
fn run_w3c_shard(shard: usize) {
    run_w3c_fixtures(&format!("shard {shard}/{NUM_SHARDS}"), &|stem| {
        !is_heavy_offgate(stem) && shard_of(stem) == shard
    });
}

// ---------------------------------------------------------------------------
// Gated shard entry points
// ---------------------------------------------------------------------------

#[test]
fn w3c_rdfc10_shard_0() {
    run_w3c_shard(0);
}

#[test]
fn w3c_rdfc10_shard_1() {
    run_w3c_shard(1);
}

#[test]
fn w3c_rdfc10_shard_2() {
    run_w3c_shard(2);
}

#[test]
fn w3c_rdfc10_shard_3() {
    run_w3c_shard(3);
}

// ---------------------------------------------------------------------------
// Off-gate heavy vectors (maint lane only; excluded from the per-commit gate via
// `default-filter` in `.config/nextest.toml`)
// ---------------------------------------------------------------------------

/// OFF-GATE: runs exactly the [`HEAVY_OFFGATE_STEMS`] (the sole negative/poison
/// vector `test074`, ~5.3 s) with the SAME eval/negative correctness logic as the
/// gated shards. Kept always-runnable (NOT `#[ignore]`d) and exercised on the
/// `maint-rust-heavy` nextest profile / `make maint-rust-heavy`; the per-commit gate
/// excludes it via the default profile's `default-filter`. Preserves full RDFC-1.0
/// conformance coverage for the heavy vector off the critical path.
#[test]
fn w3c_rdfc10_heavy_offgate() {
    run_w3c_fixtures("heavy-offgate", &|stem| is_heavy_offgate(stem));
}

// ---------------------------------------------------------------------------
// Inventory tripwire (no canonicalization — milliseconds)
// ---------------------------------------------------------------------------

/// Cheap whole-suite guard: counts inputs and verifies the eval/negative split
/// WITHOUT running any canonicalization. Guards against silent fixture loss that
/// a per-shard test (each seeing only its slice) cannot detect on its own — and
/// asserts the carved [`HEAVY_OFFGATE_STEMS`] still exist so they cannot silently
/// vanish off the gate. Bump these counts when the vendored W3C suite is
/// intentionally re-synced.
#[test]
fn w3c_inventory() {
    let dir = fixtures_dir();
    let inputs = all_inputs(&dir);

    // Exact total count — silent fixture loss must fail the gate.
    assert_eq!(
        inputs.len(),
        65,
        "expected exactly 65 vendored W3C rdf-canon inputs, found {}",
        inputs.len()
    );

    // Verify the eval/negative split: eval inputs have a matching `-rdfc10.nq`
    // expected output; negative inputs do not.
    let mut eval = 0usize;
    let mut negative = 0usize;
    for input in &inputs {
        let stem = stem_of(input);
        let expected_path = dir.join(format!("{stem}-rdfc10.nq"));
        if expected_path
            .try_exists()
            .expect("read RDFC output metadata")
        {
            eval += 1;
        } else {
            assert_eq!(stem, "test074", "only the poison input has no output");
            negative += 1;
        }
    }
    // Pin the exact split so a fixture that loses its expected output (silently
    // turning an eval vector into a negative one) fails the gate.
    assert_eq!(
        (eval, negative),
        (64, 1),
        "expected 64 eval + 1 negative W3C vectors, found {eval} eval + {negative} negative"
    );

    // The carved off-gate stems must still exist — otherwise heavy-vector coverage
    // would silently vanish (the off-gate test would run zero fixtures unnoticed).
    SliceRecord::rust(
        INVENTORY,
        ROW,
        "inventory check",
        "test function",
        RowUnit::Group,
        env!("CARGO_PKG_VERSION"),
    )
    .emit();
    CaseRecord::new(
        INVENTORY,
        &Source {
            origin: "PurRDF RDFC inventory",
            root: "crates/rdf/tests",
            revision: "first-party",
            profile: PROFILE,
        },
        &purrdf_testkit::cases::pin(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rdfc_w3c.rs"),
        ),
        "w3c_inventory",
    )
    .kind("inventory-tripwire")
    .group("inventory")
    .observed(format!(
        "inputs:{}-eval:{eval}-negative:{negative}",
        inputs.len()
    ))
    .emit();
    let present: FastSet<String> = inputs.iter().map(|p| stem_of(p)).collect();
    for stem in HEAVY_OFFGATE_STEMS.iter().chain(SHA384_TESTS) {
        assert!(
            present.contains(*stem),
            "the required RDFC fixture {stem:?} is missing"
        );
    }
}
