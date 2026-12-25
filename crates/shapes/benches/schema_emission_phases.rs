// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

// A plain `main`; the workspace `missing_docs` lint applies to its items just the same.
#![allow(missing_docs)]

//! Relation assembly and each emission of the ontology-complete schema,
//! measured apart, one phase per process, on the generated ontology of
//! `tests/support/coverage_corpus.rs` or on a recovered input the caller names.
//!
//! Usage: `schema_emission_phases <input> <phase> [<ontology> <namespaces>]`.
//!
//! * `input` is the scale divisor of the generated ontology, or a directory of
//!   SHACL shape files that `load_shapes` reads. For a directory, `ontology` is
//!   the OWL projection (Turtle) and `namespaces` a table of
//!   `prefix<TAB>namespace` rows, the first naming the primary prefix.
//! * `phase` is `counts` (the sparse coverage counts), `assemble` (the relation
//!   alone), `materialize` (both documents held, built from an assembled
//!   relation), `materialize_json_schema` or `materialize_openapi` (one
//!   document held as one string), or `json_schema` or `openapi` (one document
//!   streamed to a sink that keeps nothing, from an assembled relation).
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

use purrdf_shapes::json_schema::{
    Namespaces, SchemaCompileRequest, SchemaCoverageStatus, SchemaDocument, SchemaSurfaceMode,
};
use std::path::Path;
use thin_rust_alloc_probe::{CountingAllocator, WholeProcessWindow};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[path = "../tests/support/coverage_corpus.rs"]
mod coverage_corpus;

use coverage_corpus::Corpus;

/// A `kB` field of `/proc/self/status`. A host without the field cannot
/// produce the measurement, and the run stops rather than print a zero.
fn status_kib(field: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status")
        .expect("/proc/self/status is readable: the resident set is read from it");
    status
        .lines()
        .find_map(|line| line.strip_prefix(field)?.trim().strip_suffix("kB"))
        .unwrap_or_else(|| panic!("/proc/self/status has no {field} field"))
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("/proc/self/status {field} is not a number"))
}

/// The eligible classes and the unshaped fields a sparse coverage report
/// admits: the count of class and property pairs the relation holds.
fn counts(request: &SchemaCompileRequest<'_>) {
    let report = request
        .sparse_coverage_report()
        .expect("sparse coverage report");
    let classes: std::collections::BTreeSet<&str> = report
        .classes()
        .iter()
        .map(|class| class.class_iri.as_str())
        .collect();
    let unshaped: usize = report
        .properties()
        .iter()
        .map(|property| {
            let defaulted = if property
                .default
                .is_some_and(|decision| decision.status == SchemaCoverageStatus::IncludedUnshaped)
            {
                classes.len()
                    - property
                        .classes
                        .iter()
                        .filter(|row| classes.contains(row.class_iri.as_str()))
                        .count()
            } else {
                0
            };
            defaulted
                + property
                    .classes
                    .iter()
                    .filter(|row| row.decision.status == SchemaCoverageStatus::IncludedUnshaped)
                    .count()
        })
        .sum();
    println!(
        "[schema_emission_phases] counts: properties={} eligible_classes={} \
         eligible_pairs={} explicit_rows={} provenance_records={} unshaped_fields={unshaped}",
        report.properties().len(),
        classes.len(),
        report.properties().len() * classes.len(),
        report
            .properties()
            .iter()
            .map(|row| row.classes.len())
            .sum::<usize>(),
        report.provenance_records().len(),
    );
}

fn main() {
    let mut arguments = std::env::args().skip(1);
    let input = arguments
        .next()
        .expect("first argument: a scale divisor or a recovered input directory");
    let phase = arguments
        .next()
        .expect("second argument: counts, assemble, materialize, materialize_json_schema, materialize_openapi, json_schema or openapi");
    // The inputs outlive the request that borrows them.
    let generated;
    let recovered;
    let request = if let Ok(divisor) = input.parse::<usize>() {
        assert!(divisor > 0, "the scale divisor is positive");
        let corpus = Corpus::scaled(divisor);
        println!(
            "[schema_emission_phases] phase={phase} classes={} properties={} cells={}",
            corpus.classes,
            corpus.properties,
            corpus.cells()
        );
        generated = corpus.fixture();
        generated.request()
    } else {
        let root = Path::new(&input);
        let (_, shapes) = purrdf_shapes::shape_union::load_shapes(root).expect("load shapes");
        let owl_path = arguments
            .next()
            .expect("third argument: the OWL projection file");
        let namespaces_path = arguments
            .next()
            .expect("fourth argument: the namespace table file");
        let owl = std::fs::read(&owl_path).expect("read OWL");
        let ontology = purrdf_rdf::parse_dataset(&owl, "text/turtle", None).expect("parse OWL");
        let prefixes: Vec<(String, String)> = std::fs::read_to_string(&namespaces_path)
            .expect("read namespaces")
            .lines()
            .map(|row| {
                let (prefix, iri) = row.split_once('\t').expect("prefix and namespace");
                (prefix.to_owned(), iri.to_owned())
            })
            .collect();
        let primary = prefixes.first().expect("a primary prefix").0.clone();
        let namespaces = Namespaces::new(&primary, &prefixes).expect("namespaces");
        println!("[schema_emission_phases] phase={phase} input={input}");
        recovered = (shapes, ontology, namespaces);
        SchemaCompileRequest::new(
            &recovered.0,
            &recovered.2,
            &recovered.1,
            SchemaSurfaceMode::OntologyComplete,
        )
    };
    let mut control =
        purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);
    let fixture_hwm_kib = status_kib("VmHWM:");

    if phase == "counts" {
        counts(&request);
        println!(
            "[schema_emission_phases] process: fixture_vmhwm_kib={fixture_hwm_kib} vmhwm_kib={}",
            status_kib("VmHWM:")
        );
        return;
    }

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
        "materialize_json_schema" | "materialize_openapi" => {
            let document = if phase == "materialize_openapi" {
                SchemaDocument::OpenApi
            } else {
                SchemaDocument::JsonSchema
            };
            let compiled = relation.compile_document(document).expect("materialize");
            black_box(&compiled);
            compiled.text.len() as u64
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
