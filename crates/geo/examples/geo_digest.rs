// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Print `purrdf-geo`'s cross-target determinism digest, natively.
//!
//! The native half of `scripts/check-geo-determinism.sh`, which compares this
//! number against the one the same function produces under
//! `wasm32-unknown-unknown`. See `purrdf_geo::determinism` for what the digest
//! covers and why it is folded over serialized bytes.
//!
//! Deliberately an example rather than a test, so the harness can read one clean
//! line of stdout without parsing a test runner's output format.

//! It also reports one case record per corpus member. The digest is one value
//! over the whole corpus, so every member carries the same verdict: the digest
//! compared with the golden pinned in `tests/determinism.rs`.

use purrdf_testkit::cases::{CaseRecord, Grade, RowUnit, SliceRecord, Source, pin};

const SLICE: &str = "geo/determinism";

/// The golden digest, read from the test that pins it.
fn golden() -> Option<u64> {
    let path = purrdf_testkit::paths::workspace_root!().join("crates/geo/tests/determinism.rs");
    let text = std::fs::read_to_string(path).ok()?;
    let rest = text.split("const GOLDEN_DIGEST: u64 = 0x").nth(1)?;
    let digits: String = rest
        .chars()
        .take_while(|c| *c != ';')
        .filter(|c| *c != '_')
        .collect();
    u64::from_str_radix(&digits, 16).ok()
}

fn main() {
    let digest = purrdf_geo::determinism::digest();
    println!("digest={digest:016x}");
    println!("corpus_len={}", purrdf_geo::determinism::corpus_len());
    SliceRecord::rust(
        SLICE,
        "GeoSPARQL 1.1 determinism corpus",
        "corpus geometry",
        "corpus",
        RowUnit::Case,
        env!("CARGO_PKG_VERSION"),
    )
    .emit();
    let source = Source {
        origin: "purrdf-geo first-party; OGC 22-047r1",
        root: "crates/geo-kernel/src",
        revision: "first-party",
        profile: "geosparql-1.1",
    };
    let manifest =
        pin(&purrdf_testkit::paths::workspace_root!().join("crates/geo-kernel/src/determinism.rs"));
    let golden = golden();
    for (index, wkt) in purrdf_geo::determinism::corpus().iter().enumerate() {
        let record = CaseRecord::new(SLICE, &source, &manifest, format!("geometry-{index:02}"))
            .kind("wkt")
            .group(
                wkt.split_whitespace()
                    .next()
                    .unwrap_or("geometry")
                    .to_lowercase(),
            )
            .observed(format!("digest:{digest:016x}"));
        match golden {
            Some(want) if want == digest => record.emit(),
            Some(want) => record
                .graded(
                    Grade::Fail,
                    format!("the digest differs from the golden {want:016x}"),
                )
                .emit(),
            None => record
                .graded(
                    Grade::Fail,
                    "the golden digest cannot be read from the pinning test",
                )
                .emit(),
        }
    }
}
