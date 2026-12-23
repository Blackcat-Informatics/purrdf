// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Grade native geometry results for the conformance matrix.
//! See `purrdf_geo::determinism` for the serialized bytes the digest covers.
//! The geo-kernel example `qualify_determinism` checks cross-target identity.
//!
//! The matrix reads the digest and corpus size directly from standard output.
//! It also receives one case record per corpus member. The digest is one value
//! over the whole corpus, so every member carries the same verdict: the digest
//! compared with the golden pinned in `tests/determinism.rs`.
//! Independent spatial queries and datatype checks have separate case records.

#[path = "geo_digest/ogc.rs"]
mod ogc;

use purrdf_testkit::cases::{CaseRecord, Grade, RowUnit, SliceRecord, Source, pin};

const SLICE: &str = "geo/determinism";
const ROW: &str = "GeoSPARQL 1.1 determinism corpus";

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
        ROW,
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
    ogc::run();
    assert_eq!(
        golden,
        Some(digest),
        "missing or different native geometry digest"
    );
}
