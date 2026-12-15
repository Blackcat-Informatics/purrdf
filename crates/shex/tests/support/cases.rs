// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Case records for the shexTest fixtures the syntax and round-trip harnesses walk.
//!
//! Every fixture is one case of the `apart` slice `shex/syntax-corpus`, pinned to
//! its own file. The matrix row counts the first-party test functions; this slice
//! carries the fixtures those functions grade, each with its strict grade.

// The module is included into more than one integration-test binary, and no single
// binary uses every item.
#![allow(dead_code, unreachable_pub)]

use purrdf_testkit::cases::{CaseRecord, Grade, RowUnit, SliceRecord, Source};
use std::path::Path;

const SLICE: &str = "shex/syntax-corpus";

/// The strict grade of one fixture and its reason.
///
/// `failed` says the engine did not do what the fixture requires; `ledger` is
/// the expected-failure ledger's reason for it, when it has one. An expected
/// failure that still fails is `Xfail`, a ledgered fixture that now succeeds is
/// `Xpass`, and any other failure is `Fail` with `detail`.
pub fn expectation(failed: bool, ledger: Option<&str>, detail: &str) -> (Grade, String) {
    match (failed, ledger) {
        (false, None) => (Grade::Pass, String::new()),
        (true, None) => (Grade::Fail, detail.to_owned()),
        (true, Some(reason)) => (Grade::Xfail, reason.to_owned()),
        (false, Some(_)) => (Grade::Xpass, String::new()),
    }
}

/// Record one fixture: `engine` is what the engine did, `failed` and `ledger`
/// grade it through [`expectation`]. The case id names the kind, the corpus
/// directory and the file, so one file graded by several harnesses is several
/// cases.
pub fn fixture(
    path: &Path,
    kind: &str,
    engine: &str,
    failed: bool,
    ledger: Option<&str>,
    detail: &str,
) {
    SliceRecord::rust(
        SLICE,
        "ShEx syntax + ShExC/ShExJ round-trip",
        "fixture",
        "directory",
        RowUnit::Apart,
        env!("CARGO_PKG_VERSION"),
    )
    .emit();
    let source = Source {
        origin: "shexTest",
        root: "vectors/shexTest",
        revision: "v2.1.0",
        profile: "shex-2.1",
    };
    let directory = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let file = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let (grade, reason) = expectation(failed, ledger, detail);
    CaseRecord::new(
        SLICE,
        &source,
        &purrdf_testkit::cases::pin(path),
        format!("{kind}:{directory}/{file}"),
    )
    .kind(kind)
    .group(directory)
    .observed(engine)
    .graded(grade, reason)
    .emit();
}
