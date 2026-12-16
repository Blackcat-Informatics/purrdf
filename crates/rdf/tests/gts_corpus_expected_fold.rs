// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Whole-corpus drift guard: every frozen GTS vector against its own
//! `<id>.expected.json` fold oracle.
//!
//! `vectors/` is the shared cross-engine GTS corpus, byte-frozen and governed
//! upstream in `gmeow-gts`; this repository never regenerates, edits, or
//! deletes it. Each `<id>.gts` ships an `<id>.expected.json` stating the fold
//! every conforming engine must produce. Reading a vector but not its oracle
//! leaves an engine's agreement with the corpus asserted only in prose, and a
//! disagreement no check observes is a swallowed error — so this guard folds
//! every vector through the production reader and N-Quads projection and
//! compares the rendered oracle byte-for-byte with the committed file.
//!
//! The vector's own `mode` selects how it is read: `pre-segment` vectors refuse
//! segmentation and stop at the first boundary; everything else folds whole.
//!
//! [`KNOWN_DIVERGENCES`] is the one escape hatch, and it is held to XPASS
//! discipline: a listed vector must STILL disagree. An entry that starts
//! agreeing fails this test, so a divergence can never be closed upstream and
//! left stale here. The sole entry must agree on every field except N-Quads
//! spelling, and even there the two datasets must be isomorphic.
//!
//! The fold prints a `GTS-VECTORS:` scoreboard line, which is what
//! `scripts/conformance-matrix.py` scrapes for the corpus's row in the umbrella
//! `make conformance` matrix. The line is emitted unconditionally, before any
//! assertion, so a red run still reports what it measured.

use std::collections::BTreeSet;

use purrdf_core::{CANON_CORPUS_POLICY, CanonicalizationControl};
use purrdf_lex::json::Value;
use purrdf_rdf::gts_dict_vectors::{
    DEFAULT_MODE, expected_fold_json_in_mode, render_expected_json,
};
use purrdf_rdf::{datasets_isomorphic, parse_dataset};
use purrdf_testkit::cases::{CaseRecord, Grade, RowUnit, SliceRecord, Source};

#[path = "support/vectors.rs"]
mod vectors;
use vectors::vectors_dir;

/// Every vector in the frozen corpus, so an upstream add or remove is loud.
const VECTOR_COUNT: usize = 39;

/// Vectors whose committed expectation this engine knowingly contradicts.
///
/// The oracle spells anonymous entries as ordinary authored labels. The
/// scoped projection keeps those entries distinct from all authored labels.
const KNOWN_DIVERGENCES: [&str; 1] = ["15b-anon-bnode-union"];

/// Whether `produced` differs from the frozen oracle only by the spelling of
/// its blank nodes: the same number of N-Quads lines, isomorphic datasets, and
/// every other oracle byte equal. `Err` names the first check that fails, in
/// the words of the assertion it stands for.
fn blank_spelling_only(mut produced: Value, declared: &Value, frozen: &str) -> Result<(), String> {
    fn dataset(
        quads: &Value,
        side: &str,
    ) -> Result<std::sync::Arc<purrdf_rdf::ir::RdfDataset>, String> {
        let lines = quads
            .as_array()
            .ok_or_else(|| format!("{side}: oracle N-Quads array"))?;
        let mut document = String::new();
        for line in lines {
            document.push_str(
                line.as_str()
                    .ok_or_else(|| format!("{side}: one N-Quads line"))?,
            );
            document.push('\n');
        }
        parse_dataset(document.as_bytes(), "application/n-quads", None)
            .map_err(|error| format!("{side}: valid oracle N-Quads: {error}"))
    }

    let actual = dataset(&produced["nquads"], "produced")?;
    let expected = dataset(&declared["nquads"], "frozen")?;
    let lines = |value: &Value| value["nquads"].as_array().map(Vec::len);
    if lines(&produced) != lines(declared) {
        return Err(format!(
            "the projection retains the number of lines: produced {:?}, frozen {:?}",
            lines(&produced),
            lines(declared)
        ));
    }
    let isomorphic = datasets_isomorphic(
        &actual,
        &expected,
        &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
    )
    .map_err(|error| format!("compare frozen and projected anonymous-node datasets: {error}"))?;
    if !isomorphic {
        return Err("the anonymous blank-node divergence is only a change of spelling".to_owned());
    }
    *produced
        .get_mut("nquads")
        .ok_or_else(|| "produced N-Quads field".to_owned())? = declared["nquads"].clone();
    let rendered = render_expected_json(&produced);
    if rendered != frozen {
        return Err(format!(
            "all other frozen oracle bytes agree:\nproduced: {rendered}\nfrozen: {frozen}"
        ));
    }
    Ok(())
}

/// A ledgered divergence is excused only when it is a change of blank-node
/// spelling. A pure respelling is `Ok`; a different graph, the same graph on a
/// different number of lines, and a respelling whose other oracle bytes differ
/// are each an `Err` from their own check.
#[test]
fn a_ledgered_divergence_beyond_blank_spelling_is_an_error() {
    let fold = |lines: &[&str]| {
        let quoted: Vec<String> = lines.iter().map(|line| format!("{line:?}")).collect();
        purrdf_lex::json::read(&format!("{{\"nquads\":[{}]}}", quoted.join(",")))
            .expect("a well-formed fold")
    };
    let frozen_lines = ["_:a <http://example.org/p> _:b ."];
    let frozen = render_expected_json(&fold(&frozen_lines));
    let declared = fold(&frozen_lines);
    let respelled = ["_:x <http://example.org/p> _:y ."];
    assert_eq!(
        blank_spelling_only(fold(&respelled), &declared, &frozen),
        Ok(())
    );
    let graph = blank_spelling_only(
        fold(&["_:x <http://example.org/q> _:y ."]),
        &declared,
        &frozen,
    );
    assert!(
        graph.is_err_and(|e| e.contains("only a change of spelling")),
        "a different graph is not a respelling"
    );
    let lines = blank_spelling_only(fold(&[respelled[0], respelled[0]]), &declared, &frozen);
    assert!(
        lines.is_err_and(|e| e.contains("retains the number of lines")),
        "the same graph on another line count is not a respelling"
    );
    let bytes = blank_spelling_only(fold(&respelled), &declared, "not the frozen bytes");
    assert!(
        bytes.is_err_and(|e| e.contains("all other frozen oracle bytes agree")),
        "a respelling with other bytes altered is not a respelling"
    );
}

#[test]
fn every_frozen_vector_matches_its_committed_expected_fold() {
    let vectors = vectors_dir();
    let mut stems: Vec<String> = std::fs::read_dir(&vectors)
        .expect("vectors directory")
        .map(|entry| entry.expect("vector entry").path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "gts"))
        .map(|path| {
            path.file_stem()
                .expect("vector file stem")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    stems.sort();
    assert_eq!(
        stems.len(),
        VECTOR_COUNT,
        "the frozen GTS corpus changed size; every vector must be graded",
    );

    let mut diverging: BTreeSet<String> = BTreeSet::new();
    let mut spelling_failure: Option<String> = None;
    let mut mismatch: Option<(String, String, String)> = None;
    // The scoreboard counts in the case grades: `agreed` is the unledgered
    // vectors that agree and `diverging` the ledgered ones that diverge, so
    // the matrix's failures (`total - agreed - diverging`) are exactly the
    // unledgered divergences and the ledgered vectors that agree (XPASS).
    let mut agreed = 0_usize;
    let mut ledgered_diverging = 0_usize;
    SliceRecord::rust(
        "gts/frozen-vectors",
        "GTS transport (frozen vectors)",
        "vector",
        "vector",
        RowUnit::Case,
        env!("CARGO_PKG_VERSION"),
    )
    .emit();
    for stem in &stems {
        let pack = std::fs::read(vectors.join(format!("{stem}.gts")))
            .unwrap_or_else(|error| panic!("read {stem}.gts: {error}"));
        let expected = std::fs::read_to_string(vectors.join(format!("{stem}.expected.json")))
            .unwrap_or_else(|error| panic!("read {stem}.expected.json: {error}"));
        let declared = purrdf_lex::json::read(&expected)
            .unwrap_or_else(|error| panic!("parse {stem}.expected.json: {error}"));
        let mode = declared["mode"].as_str().unwrap_or(DEFAULT_MODE);

        let document = expected_fold_json_in_mode(&pack, mode);
        let produced = render_expected_json(&document);
        let record = CaseRecord::new(
            "gts/frozen-vectors",
            &Source {
                origin: "gmeow-gts frozen corpus",
                root: "vectors",
                revision: "frozen",
                profile: "gts-fold",
            },
            &purrdf_testkit::cases::pin(&vectors.join(format!("{stem}.gts"))),
            stem.clone(),
        )
        .kind(format!("fold:{mode}"))
        .group("vectors");
        let ledgered = KNOWN_DIVERGENCES.contains(&stem.as_str());
        if produced == expected && ledgered {
            record
                .observed("fold-agrees")
                .graded(
                    Grade::Xpass,
                    "the divergence ledger names this vector, but its fold agrees",
                )
                .emit();
        } else if produced == expected {
            agreed += 1;
            record.observed("fold-agrees").emit();
        } else if ledgered {
            // The ledger admits exactly one divergence: a change of blank-node
            // spelling. Any other difference in a ledgered vector is a failure.
            let spelling = blank_spelling_only(document, &declared, &expected);
            match &spelling {
                Ok(()) => {
                    ledgered_diverging += 1;
                    record.observed("fold-diverges").graded(
                        Grade::Xfail,
                        "the oracle spells anonymous entries as authored labels; the projection keeps them distinct",
                    )
                }
                Err(message) => record
                    .observed("fold-diverges")
                    .graded(Grade::Fail, message.clone()),
            }
            .emit();
            spelling_failure = spelling_failure.or_else(|| spelling.err());
        } else {
            record
                .observed("fold-diverges")
                .graded(Grade::Fail, "the fold differs from the committed oracle")
                .emit();
        }
        if produced != expected {
            diverging.insert(stem.clone());
            // Keep the FIRST unexpected pair whole, so the failure below can
            // show the two documents rather than only their names.
            if !ledgered && mismatch.is_none() {
                mismatch = Some((stem.clone(), produced, expected));
            }
        }
    }

    // The umbrella matrix's row for this corpus. Printed BEFORE the assertions so
    // it is emitted whether the corpus agrees or not.
    println!(
        "GTS-VECTORS: agreed {agreed} total {} diverging {ledgered_diverging}",
        stems.len(),
    );

    if let Some(message) = spelling_failure {
        panic!("{message}");
    }

    if let Some((stem, produced, expected)) = mismatch {
        assert_eq!(
            produced, expected,
            "{stem}.expected.json must be the fold oracle this engine produces \
             for the frozen bytes",
        );
    }

    let known: BTreeSet<&str> = KNOWN_DIVERGENCES.into_iter().collect();
    let diverging: BTreeSet<&str> = diverging.iter().map(String::as_str).collect();
    assert_eq!(
        diverging, known,
        "the divergence ledger must name exactly the vectors that actually \
         disagree: an entry that started AGREEING closed upstream (drop it from \
         KNOWN_DIVERGENCES), and an unlisted disagreement is a regression in this reader",
    );
}
