// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

// This bench is a plain `main`, but the workspace `missing_docs` lint applies to its
// items just the same; the reporting helpers below are internal probes, not API.
#![allow(missing_docs)]

//! Retained and peak bytes of the schema-surface coverage relation on a
//! generated ontology of the scale of a large OWL 2 DL projection.
//!
//! The fixture is a tree of classes (each a subclass of `(c - 1) / 2`), a set of
//! domainless object properties, and existential restrictions scattered over the
//! classes, so every restriction fans out to every subclass of its class. With
//! `2_132` classes and `814` properties the coverage relation holds about 1.7
//! million class/property cells.
//!
//! Each row brackets one request in a [`WholeProcessWindow`] and prints four
//! quantities, never blended: allocations, requested bytes, retained bytes and
//! peak working bytes. The scale divisor is the first command-line argument
//! (default `1`, the full scale); `cargo bench -p purrdf-shapes --bench
//! schema_surface_alloc -- 8` runs an eighth of every dimension.
//!
//! **Report-only. No figure here is asserted or gated on.** Excluded from
//! `make check`; run in the `make bench` lane.

use std::fmt::Write as _;
use std::hint::black_box;

use purrdf_alloc_probe::{CountingAllocator, Measurement, WholeProcessWindow};
use purrdf_shapes::json_schema::{
    Namespaces, SchemaCompileError, SchemaCompileRequest, SchemaSurfaceMode,
};
use purrdf_shapes::shapes::{Shapes, from_dataset};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

const CLASSES: usize = 2_132;
const PROPERTIES: usize = 814;
const RESTRICTIONS: usize = 3_258;

const PREFIXES: &str = r"
@prefix ex: <https://example.org/schema-bench/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
";

struct Fixture {
    shapes: Shapes,
    ontology: std::sync::Arc<purrdf_rdf::RdfDataset>,
    namespaces: Namespaces,
}

fn fixture(classes: usize, properties: usize, restrictions: usize) -> Fixture {
    let shapes_dataset = purrdf_shapes::text_ingest::parse_turtle_to_dataset(PREFIXES, None)
        .expect("benchmark shapes Turtle");
    let shapes = from_dataset(&shapes_dataset).expect("benchmark shapes graph");

    let mut turtle = String::from(PREFIXES);
    for class in 0..classes {
        let _ = writeln!(turtle, "ex:Class{class:04} a owl:Class .");
        if class > 0 {
            let _ = writeln!(
                turtle,
                "ex:Class{class:04} rdfs:subClassOf ex:Class{:04} .",
                (class - 1) / 2
            );
        }
    }
    for property in 0..properties {
        let _ = writeln!(turtle, "ex:property{property:04} a owl:ObjectProperty .");
    }
    for restriction in 0..restrictions {
        let class = restriction * 7_919 % classes;
        let property = restriction * 104_729 % properties;
        let filler = (restriction * 31 + 1) % classes;
        let _ = writeln!(
            turtle,
            "ex:Class{class:04} rdfs:subClassOf [ a owl:Restriction ; \
             owl:onProperty ex:property{property:04} ; owl:someValuesFrom ex:Class{filler:04} ] ."
        );
    }
    let ontology = purrdf_shapes::text_ingest::parse_turtle_to_dataset(&turtle, None)
        .expect("benchmark ontology Turtle");
    let namespaces = Namespaces::new(
        "ex",
        &[(
            "ex".to_owned(),
            "https://example.org/schema-bench/".to_owned(),
        )],
    )
    .expect("benchmark namespaces");
    Fixture {
        shapes,
        ontology,
        namespaces,
    }
}

fn report(label: &str, measured: Measurement) {
    println!(
        "[schema_surface_alloc] {label}: allocations={} requested_bytes={} \
         retained_bytes={} peak_working_bytes={}",
        measured.allocations,
        measured.requested_bytes,
        measured.retained_bytes,
        measured.peak_working_bytes
    );
}

fn main() {
    let divisor = std::env::args()
        .skip(1)
        .find_map(|argument| argument.parse::<usize>().ok())
        .filter(|divisor| *divisor > 0)
        .unwrap_or(1);
    let (classes, properties, restrictions) = (
        CLASSES / divisor,
        PROPERTIES / divisor,
        RESTRICTIONS / divisor,
    );
    let source = fixture(classes, properties, restrictions);
    println!(
        "[schema_surface_alloc] classes={classes} properties={properties} \
         restrictions={restrictions} cells={}",
        classes * properties
    );
    let request = SchemaCompileRequest::new(
        &source.shapes,
        &source.namespaces,
        source.ontology.as_ref(),
        SchemaSurfaceMode::OntologyComplete,
    );

    let window = WholeProcessWindow::open();
    let dense = request.coverage_report().expect("dense coverage report");
    let measured = window.close();
    report("coverage_report/dense", measured);
    black_box(&dense);
    drop(dense);

    let window = WholeProcessWindow::open();
    let sparse = request
        .sparse_coverage_report()
        .expect("sparse coverage report");
    let measured = window.close();
    report("coverage_report/sparse", measured);
    println!(
        "[schema_surface_alloc] sparse rows={} distinct_provenance_records={}",
        sparse
            .properties()
            .iter()
            .map(|property| property.classes.len())
            .sum::<usize>(),
        sparse.provenance_records().len()
    );
    drop(sparse);

    // The relation alone, with no per-cell report rows: the class-expression
    // manifest derives from it without the coverage report.
    let window = WholeProcessWindow::open();
    let manifest = request
        .class_expression_report()
        .expect("relation-only class-expression report");
    let measured = window.close();
    report("relation_only/class_expression_report", measured);
    black_box(&manifest);
    drop(manifest);

    // A limit below the bytes needed refuses before the relation is built.
    let window = WholeProcessWindow::open();
    let refused = request
        .with_coverage_memory_limit(1 << 20)
        .coverage_report()
        .expect_err("a one MiB limit refuses the dense report");
    let measured = window.close();
    report("coverage_report/dense_refused", measured);
    if let SchemaCompileError::CoverageMemoryLimit {
        limit,
        required,
        cells,
        provenance_bytes,
    } = refused
    {
        println!(
            "[schema_surface_alloc] refused: limit={limit} required={required} cells={cells} \
             provenance_bytes={provenance_bytes}"
        );
    }
}
