// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

// This bench is a plain `main`, but the workspace `missing_docs` lint applies to its
// items just the same; the reporting helpers below are internal probes, not API.
#![allow(missing_docs)]

//! Retained and peak bytes of the schema-surface coverage relation on a
//! generated ontology of the scale of a large OWL 2 DL projection.
//!
//! The fixture is the shared generator of `tests/support/coverage_corpus.rs`: a tree of classes (each a subclass of `(c - 1) / 2`), a set of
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

use std::hint::black_box;

use purrdf_shapes::json_schema::{
    SchemaCompileError, SchemaDocument, compile_schema, compile_schema_relation,
    stream_schema_relation,
};
use thin_rust_alloc_probe::{CountingAllocator, Measurement, WholeProcessWindow};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[path = "../tests/support/coverage_corpus.rs"]
mod coverage_corpus;

use coverage_corpus::Corpus;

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

fn language_packages() {
    use purrdf_shapes::{GraphqlConfig, PydanticConfig, TypeScriptConfig, emit_graphql};
    // Keep this fixture fixed across coverage scales. The three packages
    // retain the exact source for verified import.
    let fixture = Corpus::scaled(64).fixture();
    let mut control =
        purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);
    let schema = compile_schema_relation(&fixture.request(), &mut control)
        .expect("compile")
        .compiled;
    let graphql = GraphqlConfig::new("Bench", "x", "y", "RdfValue").expect("config");
    let ts = TypeScriptConfig::new("bench-types", "x", "y").expect("config");
    let py = PydanticConfig::new("bench_models", "x", "y").expect("config");
    let window = WholeProcessWindow::open();
    let single = emit_graphql(&schema, &graphql).expect("GraphQL");
    report("graphql", window.close());
    let window = WholeProcessWindow::open();
    let catalog = purrdf_shapes::CompiledSchemaCatalog::parse(&schema).expect("catalog");
    let packages = (
        catalog.emit_graphql(&graphql).expect("GraphQL"),
        catalog.emit_typescript(&ts).expect("TypeScript"),
        catalog.emit_pydantic(&py).expect("Pydantic"),
    );
    drop(catalog);
    report("three_packages", window.close());
    assert_eq!(single.artifacts, packages.0.artifacts);
    black_box(&packages);

    // Pad with whitespace to isolate source ownership on a language refusal.
    let mut invalid = schema;
    invalid.schema_json = format!(
        r#"{{"$defs":{{"Bad":{{"enum":42}}}}}}{}"#,
        " ".repeat(1 << 20)
    );
    let window = WholeProcessWindow::open();
    let error = emit_graphql(&invalid, &graphql).expect_err("malformed enum");
    report("graphql/refused", window.close());
    assert!(error.to_string().contains("enum must be an array"));
}

fn vocabulary_and_rules() {
    use purrdf_shapes::{
        data::ShaclData, engine, rules, shapes, text_ingest::parse_turtle_to_dataset,
    };
    use std::fmt::Write as _;
    use std::sync::Arc;
    let vocabulary = [
        include_str!("../spec/shacl.ttl"),
        include_str!("../spec/shnex.ttl"),
        include_str!("../spec/shnex-sparql.ttl"),
    ]
    .join("\n");
    let graph = parse_turtle_to_dataset(&vocabulary, None).expect("vocabulary");
    let window = WholeProcessWindow::open();
    let loaded = shapes::from_dataset(&graph).expect("load");
    report("vocabulary/load", window.close());
    black_box(loaded);
    let mut ttl = String::from("@prefix ex: <https://example.org/> .\n");
    for i in 0..512 {
        writeln!(ttl, "ex:n{i} a ex:Person .").expect("write");
    }
    let rules = engine::parse_shapes(
        "@prefix ex: <https://example.org/> .
         @prefix sh: <http://www.w3.org/ns/shacl#> .
         ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
           sh:rule [ a sh:TripleRule ; sh:predicate ex:self ] .",
        None,
    )
    .expect("rules");
    let data = parse_turtle_to_dataset(&ttl, None).expect("data");
    let projected = engine::project_dataset(&data).expect("project");
    let data = ShaclData::new(Arc::clone(&projected), projected, None);
    let window = WholeProcessWindow::open();
    let output = rules::apply_rules(&data, &rules).expect("infer");
    report("rules/implicit_focus", window.close());
    assert_eq!(output.quads().count(), 1024);
}

fn main() {
    language_packages();
    vocabulary_and_rules();
    let divisor = std::env::args()
        .skip(1)
        .find_map(|argument| argument.parse::<usize>().ok())
        .filter(|divisor| *divisor > 0)
        .unwrap_or(1);
    let corpus = Corpus::scaled(divisor);
    let source = corpus.fixture();
    println!(
        "[schema_surface_alloc] classes={} properties={} restrictions={} cells={}",
        corpus.classes,
        corpus.properties,
        corpus.restrictions.len(),
        corpus.cells()
    );
    let request = source.request();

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

    // The compile path: the relation and the schema emitted from it.
    let control =
        || purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);
    let window = WholeProcessWindow::open();
    let compiled = compile_schema(&request, &mut control()).expect("compile_schema");
    let measured = window.close();
    report("compile_schema", measured);
    println!(
        "[schema_surface_alloc] schema_bytes={} openapi_bytes={} included_unshaped={}",
        compiled.compiled.schema_json.len(),
        compiled.compiled.openapi_json.len(),
        compiled
            .coverage
            .properties
            .iter()
            .flat_map(|row| &row.classes)
            .filter(|cell| cell.status
                == purrdf_shapes::json_schema::SchemaCoverageStatus::IncludedUnshaped)
            .count(),
    );
    black_box(&compiled);
    drop(compiled);

    let window = WholeProcessWindow::open();
    let relation = compile_schema_relation(&request, &mut control()).expect("relation compile");
    let measured = window.close();
    report("compile_schema_relation", measured);
    black_box(&relation);
    drop(relation);

    // The same documents written a definition at a time to a sink that keeps
    // nothing: the peak is the relation plus one definition.
    for (label, document) in [
        (
            "stream_schema_relation/json_schema",
            SchemaDocument::JsonSchema,
        ),
        ("stream_schema_relation/openapi", SchemaDocument::OpenApi),
    ] {
        let window = WholeProcessWindow::open();
        let streamed =
            stream_schema_relation(&request, &mut control(), document, &mut std::io::sink())
                .expect("streamed compile");
        let measured = window.close();
        report(label, measured);
        println!(
            "[schema_surface_alloc] {label}: document_bytes={}",
            streamed.bytes
        );
    }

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
        ..
    } = refused
    {
        println!(
            "[schema_surface_alloc] refused: limit={limit} required={required} cells={cells} \
             provenance_bytes={provenance_bytes}"
        );
    }

    // The compile path under a limit: refused on the relation before any cell
    // is built; then the relation's bytes admit the build and the emitted
    // schema is refused; then the total admits the compilation.
    let window = WholeProcessWindow::open();
    let refused = compile_schema(&request.with_coverage_memory_limit(1 << 20), &mut control())
        .expect_err("a one MiB limit refuses the compile path");
    let measured = window.close();
    report("compile_schema/refused", measured);
    let SchemaCompileError::CoverageMemoryLimit {
        required: relation_required,
        emission_bytes: 0,
        ..
    } = refused
    else {
        panic!("the compile path refuses the relation first: {refused:?}");
    };
    let window = WholeProcessWindow::open();
    let refused = compile_schema(
        &request.with_coverage_memory_limit(relation_required),
        &mut control(),
    )
    .expect_err("the relation bytes alone refuse the emitted schema");
    let measured = window.close();
    report("compile_schema/refused_at_emission", measured);
    let SchemaCompileError::CoverageMemoryLimit {
        required,
        emission_bytes,
        ..
    } = refused
    else {
        panic!("the compile path refuses the emission: {refused:?}");
    };
    println!(
        "[schema_surface_alloc] compile_schema relation_required={relation_required} \
         required={required} emission_bytes={emission_bytes}"
    );
    let window = WholeProcessWindow::open();
    let admitted = compile_schema(
        &request.with_coverage_memory_limit(required),
        &mut control(),
    )
    .expect("the stated bytes admit the compile path");
    let measured = window.close();
    report("compile_schema/admitted_at_required", measured);
    black_box(&admitted);
}
