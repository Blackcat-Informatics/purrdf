// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

// A plain `main`; the workspace `missing_docs` lint applies to its items just the same.
#![allow(missing_docs)]

//! Relation assembly and each emission of the ontology-complete schema,
//! measured apart, one phase per process, on the generated ontology of
//! `tests/support/coverage_corpus.rs`.
//!
//! Usage: `schema_emission_phases <divisor> <phase>` where `phase` is
//! `assemble` (the relation alone), `materialize` (both documents held, built
//! from an assembled relation), `json_schema` or `openapi` (one document
//! streamed to a sink that keeps nothing, from an assembled relation).
//!
//! Each run prints the scope quantities of the shared harness for the measured
//! phase alone (the window opens after the fixture is parsed and, for an
//! emission, after the relation is assembled) and the process resident set:
//! `VmHWM`, the peak resident set of the whole process, which also includes
//! the parsed fixture and the relation. A peak resident set is a high-water
//! mark and cannot be reset, so each phase runs in its own process.
//!
//! **Report-only. No figure here is asserted or gated on.**

use std::hint::black_box;

use purrdf_alloc_probe::{CountingAllocator, WholeProcessWindow};
use purrdf_shapes::json_schema::SchemaDocument;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[path = "../tests/support/coverage_corpus.rs"]
mod coverage_corpus;

use coverage_corpus::Corpus;

/// A `kB` field of `/proc/self/status`, `0` where the host has none.
fn status_kib(field: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(field)?.trim().strip_suffix("kB"))
                .and_then(|value| value.trim().parse().ok())
        })
        .unwrap_or(0)
}

fn main() {
    let mut arguments = std::env::args().skip(1);
    let divisor: usize = arguments
        .next()
        .and_then(|argument| argument.parse().ok())
        .filter(|divisor| *divisor > 0)
        .expect("first argument: the scale divisor");
    let phase = arguments
        .next()
        .expect("second argument: assemble, materialize, json_schema or openapi");
    let corpus = Corpus::scaled(divisor);
    let source = corpus.fixture();
    let request = source.request();
    let mut control =
        purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);
    println!(
        "[schema_emission_phases] phase={phase} classes={} properties={} cells={}",
        corpus.classes,
        corpus.properties,
        corpus.cells()
    );
    let fixture_hwm_kib = status_kib("VmHWM:");

    if phase == "assemble" {
        let window = WholeProcessWindow::open();
        let relation = request
            .assemble_relation(&mut control)
            .expect("assemble relation");
        let measured = window.close();
        black_box(&relation);
        println!(
            "[schema_emission_phases] scope: allocations={} requested_bytes={} \
             retained_bytes={} peak_working_bytes={}",
            measured.allocations,
            measured.requested_bytes,
            measured.retained_bytes,
            measured.peak_working_bytes
        );
        println!(
            "[schema_emission_phases] process: fixture_vmhwm_kib={fixture_hwm_kib} \
             vmhwm_kib={} vmrss_kib={}",
            status_kib("VmHWM:"),
            status_kib("VmRSS:")
        );
        return;
    }

    let relation = request
        .assemble_relation(&mut control)
        .expect("assemble relation");
    let relation_hwm_kib = status_kib("VmHWM:");
    let window = WholeProcessWindow::open();
    let bytes = match phase.as_str() {
        "materialize" => {
            let compiled = relation.compile().expect("materialize");
            let bytes = compiled.schema_json.len() + compiled.openapi_json.len();
            black_box(&compiled);
            bytes as u64
        }
        "json_schema" | "openapi" => {
            let document = if phase == "openapi" {
                SchemaDocument::OpenApi
            } else {
                SchemaDocument::JsonSchema
            };
            relation
                .stream(document, &mut std::io::sink())
                .expect("stream")
                .bytes
        }
        other => panic!("unknown phase {other}"),
    };
    let measured = window.close();
    println!(
        "[schema_emission_phases] scope: allocations={} requested_bytes={} \
         retained_bytes={} peak_working_bytes={} document_bytes={bytes}",
        measured.allocations,
        measured.requested_bytes,
        measured.retained_bytes,
        measured.peak_working_bytes
    );
    println!(
        "[schema_emission_phases] process: fixture_vmhwm_kib={fixture_hwm_kib} \
         relation_vmhwm_kib={relation_hwm_kib} vmhwm_kib={} vmrss_kib={}",
        status_kib("VmHWM:"),
        status_kib("VmRSS:")
    );
}
