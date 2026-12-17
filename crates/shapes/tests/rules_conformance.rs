// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! SHACL **Rules** (`sh:rule`) conformance harness over the first-party corpus
//! at `vectors/shacl/af/rules/`.
//!
//! Unlike the validation harness ([`w3c_conformance`](../w3c_conformance.rs)),
//! which asserts a `sh:ValidationReport`, a rules test asserts the **inferred
//! graph**: the triples [`purrdf_shapes::apply_rules`] derives from the data
//! under a shapes-with-rules graph.
//!
//! ## Fixture format
//!
//! Each case is a directory `vectors/shacl/af/rules/<case>/` holding:
//!
//! - `input.ttl` (or `input.trig`) — the data + shapes(+rules) graph the rules
//!   run over. The default graph carries the data and shape/rule definitions;
//!   `input.trig` may place data in a named graph (rules see the flattened
//!   default-graph projection, matching the validator).
//! - `expected-inferred.ttl` — the **derived triples only**: exactly the delta
//!   the rules add over `input.ttl`'s graph (NOT `base ∪ derived`). This is the
//!   convention the vendored DASH `dash:InferencingTestCase` corpus uses — its
//!   `dash:expectedResult` reified triples are precisely the inferred delta.
//!
//! An `err-*` case has NO `expected-inferred.ttl`; the harness asserts that
//! [`apply_rules`](purrdf_shapes::apply_rules) returns `Err` for it (a rule that
//! is malformed at firing time, or a rule set that diverges).
//!
//! ## Comparison contract
//!
//! For a non-error case the harness:
//!
//! 1. parses `input.ttl` once and projects it (`project_dataset`) to the base
//!    default graph exactly as [`apply_rules`](purrdf_shapes::apply_rules) sees it;
//! 2. runs `apply_rules`, yielding the full inferred graph `base ⊎ derived`;
//! 3. parses `expected-inferred.ttl` (the derived delta) and merges it onto the
//!    same projected base to reconstruct the expected full graph
//!    `base ⊎ expected-derived`;
//! 4. canonicalizes BOTH full graphs and compares the canonical
//!    N-Quads strings, so blank labels — including `freeze`'s standardize-apart
//!    relabeling and any freshly minted CONSTRUCT blanks — never cause a false
//!    mismatch (RDF isomorphism). Comparing full graphs (rather than a raw quad
//!    set-difference) is what makes the blank handling robust.
//!
//! ## Ledger and scoreboard
//!
//! The harness asserts an exact case count and maintains an [`XFAIL`] ledger
//! (target: empty — any entry must name a documented upstream spec ambiguity,
//! not a papered-over bug). It prints the scoreboard line `RULES: passed {n}
//! total {n}` (scraped by the conformance matrix).

#[path = "support/report.rs"]
mod report;

use report::merge;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use purrdf_rdf::{RdfDataset, try_canonicalize};
use purrdf_shacl_conformance::file_iri;
use purrdf_shapes::data::ShaclData;
use purrdf_shapes::shapes::from_dataset_with_prefixes;
use purrdf_shapes::{apply_rules, engine, text_ingest};
use purrdf_testkit::cases::{self, CaseRecord, Grade, RowUnit, SliceRecord, Source};

/// The rules corpus, under the workspace root.
fn rules_dir() -> PathBuf {
    purrdf_testkit::paths::workspace_root!().join("vectors/shacl/af/rules")
}

/// The EXACT number of case directories the corpus must hold, so a removed or
/// renamed case fails fast. Bump this deliberately when adding a case.
const TOTAL_CASES: usize = 20;

/// Cases the harness expects to fail, with a precise reason. An entry here MUST
/// document an upstream spec ambiguity, never a papered-over engine bug; a case
/// that unexpectedly passes is an error (`XPASS`).
const XFAIL: &[(&str, &str)] = &[];

// ── IRI / parse helpers ────────────────────────────────────────────────────────

/// A parsed input fixture: the frozen dataset and the document prefix map the codec
/// recorded while parsing it.
type ParsedInput = (Arc<RdfDataset>, Vec<(String, String)>);

/// Parse an `input.ttl` / `input.trig` fixture into a [`ParsedInput`].
fn parse_input(path: &Path, text: &str) -> Result<ParsedInput, String> {
    let media = if path.extension().and_then(|e| e.to_str()) == Some("trig") {
        "application/trig"
    } else {
        "text/turtle"
    };
    let outcome = purrdf_rdf::parse_dataset_with(
        text.as_bytes(),
        media,
        Some(&file_iri(path)),
        &purrdf_rdf::ParseOptions::default(),
    )
    .map_err(|e| format!("cannot parse {}: {e}", path.display()))?;
    Ok((outcome.dataset, outcome.document_prefixes))
}

// ── Expected-graph reconstruction ──────────────────────────────────────────────

// ── One case ───────────────────────────────────────────────────────────────────

struct Case {
    name: String,
    dir: PathBuf,
    input_path: PathBuf,
    /// `true` for an `err-*` case (asserts `apply_rules` returns `Err`).
    expect_err: bool,
}

/// Build the shapes + projected base for a case's input.
fn load(case: &Case) -> Result<(purrdf_shapes::shapes::Shapes, Arc<RdfDataset>), String> {
    let text = fs::read_to_string(&case.input_path)
        .map_err(|e| format!("cannot read {}: {e}", case.input_path.display()))?;
    let (input, doc_prefixes) = parse_input(&case.input_path, &text)?;
    let shapes = from_dataset_with_prefixes(&input, &doc_prefixes)
        .map_err(|e| format!("shapes parse error: {e}"))?;
    let projected = engine::project_dataset(input.as_ref()).map_err(|error| error.to_string())?;
    Ok((shapes, projected))
}

/// Run one case to a pass (`Ok`) / fail-with-reason (`Err`) verdict.
/// Run `case`; `observed` ends as what the engine did: a refusal until the
/// rules ran, then a refusal or an inferred graph.
fn run_case(case: &Case, observed: &mut &'static str) -> Result<(), String> {
    let (shapes, projected) = load(case)?;
    let data = ShaclData::new(Arc::clone(&projected), Arc::clone(&projected), None);
    let outcome = apply_rules(&data, &shapes);
    *observed = if outcome.is_err() {
        "refused:evaluation"
    } else {
        "inferred-graph"
    };

    if case.expect_err {
        return match outcome {
            Err(_) => Ok(()),
            Ok(_) => Err("expected apply_rules to return Err, but it succeeded".to_owned()),
        };
    }

    let produced = outcome.map_err(|e| format!("apply_rules failed: {e}"))?;

    // The expected inferred graph is `base ⊎ derived-delta`: parse the
    // derived-only expected file and merge it onto the same projected base
    // `apply_rules` saw, then compare full graphs by canonicalization. This is
    // robust to `freeze`'s blank-node relabeling, which a raw quad set-difference
    // is not.
    let expected_path = case.dir.join("expected-inferred.ttl");
    let expected_text = fs::read_to_string(&expected_path)
        .map_err(|e| format!("cannot read {}: {e}", expected_path.display()))?;
    let derived_ds = purrdf_rdf::parse_dataset(
        expected_text.as_bytes(),
        "text/turtle",
        Some(&file_iri(&expected_path)),
    )
    .map_err(|e| format!("cannot parse expected graph: {e}"))?;
    let expected_full = merge(projected.as_ref(), derived_ds.as_ref())?;

    let produced_canon_owner = try_canonicalize(
        produced.as_ref(),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .unwrap();

    let produced_canon = produced_canon_owner.nquads();
    let expected_canon_owner = try_canonicalize(
        expected_full.as_ref(),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .unwrap();
    let expected_canon = expected_canon_owner.nquads();
    if produced_canon != expected_canon {
        return Err(format!(
            "inferred-graph mismatch (RDFC-1.0):\n  --- PRODUCED (base ⊎ derived) ---\n{produced_canon}\n  --- EXPECTED (base ⊎ expected-derived) ---\n{expected_canon}"
        ));
    }
    Ok(())
}

// ── Discovery ──────────────────────────────────────────────────────────────────

fn discover() -> Vec<Case> {
    let root = rules_dir();
    assert!(
        root.is_dir(),
        "rules corpus not found at {}",
        root.display()
    );
    let mut cases: Vec<Case> = fs::read_dir(&root)
        .expect("read rules corpus dir")
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if !path.is_dir() {
                return None;
            }
            let name = path.file_name()?.to_string_lossy().into_owned();
            let input_path = {
                let trig = path.join("input.trig");
                if trig.exists() {
                    trig
                } else {
                    path.join("input.ttl")
                }
            };
            assert!(
                input_path.exists(),
                "case {name}: no input.ttl or input.trig"
            );
            Some(Case {
                expect_err: name.starts_with("err-"),
                name,
                dir: path,
                input_path,
            })
        })
        .collect();
    cases.sort_by(|a, b| a.name.cmp(&b.name));
    cases
}

// ── Case records ───────────────────────────────────────────────────────────────

/// The matrix row the rules slice reconciles with.
const ROW: &str = "SHACL Rules";
/// The pySHACL commit the vendored DASH rules cases are converted from.
const DASH_COMMIT: &str = "5b46638cadde2e32efaed0ee53fc2545d5c0a179";
/// The cases converted from the DASH rules tests; the rest are first-party.
const DASH_CASES: [&str; 7] = [
    "rectangle-sparql",
    "classify-square-sparql",
    "rectangle-triple",
    "square-triple",
    "functions-permutations",
    "person2schema",
    "schema2person",
];
/// The slice of the rules corpus.
const SLICE: &str = "shacl/rules";

fn emit_slice() {
    SliceRecord::rust(
        SLICE,
        ROW,
        "rules case",
        "rules case",
        RowUnit::Case,
        env!("CARGO_PKG_VERSION"),
    )
    .emit();
}

/// One record per rules case: an `err-*` case observes a refusal, the others
/// an inferred graph.
fn emit_case(case: &Case, grade: Grade, reason: String, observed: &str) {
    let pin = cases::pin(&case.input_path);
    let vendored = DASH_CASES.contains(&case.name.as_str());
    CaseRecord::new(
        SLICE,
        &Source {
            origin: if vendored {
                "RDFLib/pySHACL DASH rules tests"
            } else {
                "first-party"
            },
            root: "vectors/shacl/af/rules",
            revision: if vendored { DASH_COMMIT } else { "first-party" },
            profile: purrdf_shapes::ShaclProfile::LEGACY.id(),
        },
        &pin,
        case.name.clone(),
    )
    .kind(if case.expect_err {
        "rules refusal"
    } else {
        "rules inference"
    })
    .group("rules")
    .observed(observed)
    .graded(grade, reason)
    .emit();
}

// ── Harness ────────────────────────────────────────────────────────────────────

#[test]
fn rules_conformance() {
    let cases = discover();
    assert_eq!(
        cases.len(),
        TOTAL_CASES,
        "rules corpus case count drifted — update TOTAL_CASES when adding/removing a case"
    );

    let xfail: std::collections::BTreeMap<&str, &str> = XFAIL.iter().copied().collect();
    assert_eq!(xfail.len(), XFAIL.len(), "duplicate XFAIL ledger entries");
    for (id, _) in XFAIL {
        assert!(
            cases.iter().any(|c| c.name == *id),
            "XFAIL ledger names unknown case {id} — stale entry?"
        );
    }

    let mut errors: Vec<String> = Vec::new();
    let mut passed = 0usize;
    let mut xfailed = 0usize;

    emit_slice();
    for case in &cases {
        let mut observed = "refused:load";
        let verdict = run_case(case, &mut observed);
        let (grade, reason) = match (&verdict, xfail.get(case.name.as_str())) {
            (Ok(()), None) => (Grade::Pass, String::new()),
            (Err(_), Some(why)) => (Grade::Xfail, (*why).to_owned()),
            (Ok(()), Some(why)) => (Grade::Xpass, (*why).to_owned()),
            (Err(e), None) => (Grade::Fail, e.lines().next().unwrap_or_default().to_owned()),
        };
        emit_case(case, grade, reason, observed);
        match (verdict, xfail.get(case.name.as_str())) {
            (Ok(()), None) => passed += 1,
            (Err(_), Some(_)) => xfailed += 1,
            (Ok(()), Some(reason)) => errors.push(format!(
                "XPASS [{}]: now passes — remove it from the XFAIL ledger (reason was: {reason})",
                case.name
            )),
            (Err(e), None) => errors.push(format!("FAIL [{}]: {e}", case.name)),
        }
    }

    // Scoreboard scraped by the conformance matrix (Task 6).
    println!("RULES: passed {passed} total {}", cases.len());

    assert!(
        errors.is_empty(),
        "rules_conformance: {} case(s) failed:\n{}",
        errors.len(),
        errors.join("\n\n")
    );
    assert_eq!(
        xfailed,
        XFAIL.len(),
        "xfail count must match the ledger exactly"
    );
    assert_eq!(
        passed + xfailed,
        TOTAL_CASES,
        "every discovered case must be a pass or a ledgered xfail"
    );
}

// ── Rust-level composition test ────────────────────────────────────────────────

/// `entail_dataset` is `apply_rules ∘ project_dataset`: entailing a dataset must
/// yield exactly what applying the rules to its projection yields. This pins the
/// public composition seam the corpus harness relies on.
#[test]
fn entail_dataset_composes_project_then_apply_rules() {
    let text = "\
        @prefix sh: <http://www.w3.org/ns/shacl#> .\n\
        @prefix ex: <http://example.org/ns#> .\n\
        @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n\
        ex:alice a ex:Person .\n\
        ex:S a sh:NodeShape ; sh:targetClass ex:Person ;\n\
          sh:rule [ a sh:TripleRule ; sh:subject sh:this ; sh:predicate ex:adult ; sh:object ex:yes ] .";
    let input = purrdf_rdf::parse_dataset(text.as_bytes(), "text/turtle", None).expect("parse");
    let shapes = from_dataset_with_prefixes(
        &input,
        &text_ingest::parse_turtle_document(text, None)
            .expect("parse")
            .prefixes,
    )
    .expect("shapes");

    let via_entail = purrdf_shapes::entail_dataset(input.as_ref(), &shapes).expect("entail");

    let projected = engine::project_dataset(input.as_ref()).expect("project");
    let data = ShaclData::new(Arc::clone(&projected), projected, None);
    let via_apply = apply_rules(&data, &shapes).expect("apply_rules");

    assert_eq!(
        try_canonicalize(
            via_entail.as_ref(),
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None)
        )
        .unwrap()
        .nquads(),
        try_canonicalize(
            via_apply.as_ref(),
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None)
        )
        .unwrap()
        .nquads(),
        "entail_dataset must equal apply_rules over the projected dataset"
    );
}

/// The `fp-order` corpus case fixes the sh:order VALUES; this test proves the
/// FINAL closure is order-INDEPENDENT: swapping the two rules' `sh:order` yields a
/// byte-identical entailment (a monotonic fixpoint does not depend on rule order).
#[test]
fn sh_order_is_order_independent_over_the_closure() {
    // Keep DATA and SHAPES in separate graphs so the entailed output carries only
    // the data + derived triples — the shapes graph (whose swapped `sh:order`
    // literals legitimately differ between the two runs) is not part of the
    // comparison.
    const PREFIXES: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
                            @prefix ex: <http://example.org/ns#> .\n\
                            @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n";
    let data_text = format!("{PREFIXES}ex:alice a ex:Person .");
    let data =
        purrdf_rdf::parse_dataset(data_text.as_bytes(), "text/turtle", None).expect("data parse");

    let entail = |shapes_body: &str| {
        let shapes_text = format!("{PREFIXES}{shapes_body}");
        let shapes_ds = purrdf_rdf::parse_dataset(shapes_text.as_bytes(), "text/turtle", None)
            .expect("shapes parse");
        let shapes = from_dataset_with_prefixes(
            &shapes_ds,
            &text_ingest::parse_turtle_document(&shapes_text, None)
                .expect("shapes parse")
                .prefixes,
        )
        .expect("shapes");
        try_canonicalize(
            purrdf_shapes::entail_dataset(data.as_ref(), &shapes)
                .expect("entail")
                .as_ref(),
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .unwrap()
    };

    let forward = entail(
        "ex:S a sh:NodeShape ; sh:targetClass ex:Person ;\n\
           sh:rule [ a sh:TripleRule ; sh:order 1 ; sh:subject sh:this ; sh:predicate ex:a ; sh:object ex:x ] ;\n\
           sh:rule [ a sh:TripleRule ; sh:order 2 ; sh:subject sh:this ; sh:predicate ex:b ; sh:object ex:y ] .",
    );
    let swapped = entail(
        "ex:S a sh:NodeShape ; sh:targetClass ex:Person ;\n\
           sh:rule [ a sh:TripleRule ; sh:order 2 ; sh:subject sh:this ; sh:predicate ex:a ; sh:object ex:x ] ;\n\
           sh:rule [ a sh:TripleRule ; sh:order 1 ; sh:subject sh:this ; sh:predicate ex:b ; sh:object ex:y ] .",
    );
    assert_eq!(
        forward.nquads(),
        swapped.nquads(),
        "swapping sh:order must not change the fixpoint closure"
    );
}
