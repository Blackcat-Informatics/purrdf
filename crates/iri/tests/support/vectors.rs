// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Case records for the curated RFC 3986 / RFC 3987 vectors.
//!
//! Each vector of a table is one case of the `apart` slice `iri/rfc-vectors`,
//! pinned to the test source that holds the table, so a peer engine can be
//! offered the same inputs. The matrix row itself counts the first-party test
//! functions.

use purrdf_testkit::cases::{CaseRecord, Grade, RowUnit, SliceRecord, Source};
use std::path::Path;

const SLICE: &str = "iri/rfc-vectors";

/// One vector, graded `pass` when the engine did what the table states.
///
/// `file` is the test source, a file name under `tests/`; `table` names the
/// test function holding the vector.
pub(crate) fn vector(file: &str, table: &str, input: &str, observed: &str, ok: bool) {
    SliceRecord::rust(
        SLICE,
        "IRI (RFC 3987 / RFC 3986 resolution)",
        "vector",
        "table",
        RowUnit::Apart,
        env!("CARGO_PKG_VERSION"),
    )
    .emit();
    let source = Source {
        origin: "RFC 3986 / RFC 3987 curated vectors",
        root: "crates/iri/tests",
        revision: "curated",
        profile: "RFC-3987",
    };
    let pin = purrdf_testkit::cases::pin(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join(file),
    );
    let record = CaseRecord::new(SLICE, &source, &pin, format!("{table}/{input}"))
        .kind(table)
        .group(table)
        .observed(observed);
    if ok {
        record.emit();
    } else {
        record
            .graded(Grade::Fail, "the engine disagrees with the vector")
            .emit();
    }
}
