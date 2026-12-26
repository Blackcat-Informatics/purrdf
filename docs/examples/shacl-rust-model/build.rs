// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{env, fs, path::PathBuf};

use purrdf::iri::vocab::{rdf, sh};
use purrdf::shapes::rust_model::{
    ModelChoice, Representation, RustModelError, compile_rust_models,
};
use purrdf::shapes::{
    Namespaces, SchemaCompileRequest, SchemaSurfaceMode, engine::parse_shapes, shapes::Path,
    term::Term,
};
use purrdf::{NativeRdfFormat, TermValue, dataset_view::GraphSelector, parse_dataset};
use thin_rust_error::{ErrorValue, ErrorVisitor, StructuredError};

const BOOK: &str = "https://example.org/Book";
const OFFSET: &str = "https://example.org/offset";
const FORBIDDEN: &str = "https://example.org/forbidden";
const RANK: &str = "https://example.org/rank";
const SHAPES: &str = include_str!("shapes.ttl");

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=shapes.ttl");
    println!("cargo:rerun-if-changed=data.trig");
    let shapes = parse_shapes(SHAPES, None)?;
    let ontology = parse_dataset(
        br#"
            @prefix ex: <https://example.org/> .
            @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
            ex:mentioned rdfs:domain ex:Book ; rdfs:range ex:Person .
        "#,
        NativeRdfFormat::Turtle.media_type(),
        None,
    )?;
    let namespaces = Namespaces::new(
        "ex",
        &[
            ("ex".into(), "https://example.org/".into()),
            ("alt".into(), "https://example.org/alternate/".into()),
        ],
    )?;
    let request = SchemaCompileRequest::new(
        &shapes,
        &namespaces,
        &ontology,
        SchemaSurfaceMode::ShapedOnly,
    );
    let author = ModelChoice {
        class: BOOK,
        predicate: "https://example.org/author",
        representation: Representation::Reference,
    };
    let limit = ModelChoice {
        class: BOOK,
        predicate: "https://example.org/limit",
        representation: Representation::SignedInteger,
    };
    let name = ModelChoice {
        class: "https://example.org/Person",
        predicate: "https://example.org/name",
        representation: Representation::Text,
    };
    let offset = ModelChoice {
        class: BOOK,
        predicate: OFFSET,
        representation: Representation::SignedInteger,
    };
    assert_located(
        &compile_rust_models(&request, &[author, limit, name, offset])
            .expect_err("integer storage must be selected"),
        "https://example.org/RankShape",
        RANK,
    );
    let rank = ModelChoice {
        class: BOOK,
        predicate: RANK,
        representation: Representation::SignedInteger,
    };
    let disjoint = ModelChoice {
        representation: Representation::UnsignedInteger,
        ..offset
    };
    assert_located(
        &compile_rust_models(&request, &[author, limit, name, rank, disjoint])
            .expect_err("unsigned storage cannot represent negative integers"),
        "https://example.org/OffsetShape",
        OFFSET,
    );
    for (predicate, shape) in [
        (FORBIDDEN, "https://example.org/ForbiddenShape"),
        (rdf::TYPE, "https://example.org/TypeShape"),
    ] {
        let graph_only = ModelChoice {
            class: BOOK,
            predicate,
            representation: Representation::Native,
        };
        assert_located(
            &compile_rust_models(&request, &[author, limit, name, rank, offset, graph_only])
                .expect_err("graph-only predicates are not writable fields"),
            shape,
            predicate,
        );
    }
    verify_dated_conditions(&namespaces, &ontology)?;
    let first = compile_rust_models(&request, &[author, limit, name, rank, offset])?;
    let second = compile_rust_models(&request, &[offset, rank, name, limit, author])?;
    assert_eq!(first.source(), second.source());
    assert_eq!(
        first.type_name("https://example.org/Note"),
        Some("ModelNote")
    );
    assert_eq!(
        first.type_name("https://example.org/alternate/Note"),
        Some("ModelNote2")
    );
    let fields = first.fields(BOOK).ok_or("missing typed book")?;
    assert!(fields.iter().any(|field| field.name == "field_note_label"));
    assert!(
        fields
            .iter()
            .any(|field| field.name == "field_note_label_2")
    );
    assert!(!fields.iter().any(|field| {
        [FORBIDDEN, rdf::TYPE, "https://example.org/edits"].contains(&field.predicate.as_str())
    }));
    let contradictory = parse_shapes(
        r"
            @prefix ex: <https://example.org/> .
            @prefix sh: <http://www.w3.org/ns/shacl#> .
            ex:BadShape a sh:NodeShape ; sh:targetClass ex:Book ; sh:property ex:Impossible .
            ex:Impossible sh:path ex:forbidden ; sh:minCount 1 ; sh:maxCount 0 .
        ",
        None,
    )?;
    let contradictory_request = SchemaCompileRequest::new(
        &contradictory,
        &namespaces,
        &ontology,
        SchemaSurfaceMode::ShapedOnly,
    );
    assert_located(
        &compile_rust_models(&contradictory_request, &[])
            .expect_err("contradictory counts cannot define a writable model"),
        "https://example.org/Impossible",
        FORBIDDEN,
    );
    let empty = parse_shapes("", None)?;
    let ontology_request = SchemaCompileRequest::new(
        &empty,
        &namespaces,
        &ontology,
        SchemaSurfaceMode::OntologyComplete,
    );
    let missing = compile_rust_models(&ontology_request, &[])
        .expect_err("a typed ontology field requires its own decision");
    assert!(
        matches!(missing, RustModelError::OntologyRepresentation { class, predicate, .. }
        if class == BOOK && predicate == "https://example.org/mentioned")
    );
    let mentioned = ModelChoice {
        class: BOOK,
        predicate: "https://example.org/mentioned",
        representation: Representation::Reference,
    };
    let ontology_types = compile_rust_models(&ontology_request, &[mentioned])?;
    assert!(
        ontology_types
            .fields(BOOK)
            .ok_or("missing ontology book")?
            .iter()
            .any(|field| field.predicate == mentioned.predicate)
    );
    let data = parse_dataset(
        include_bytes!("data.trig"),
        NativeRdfFormat::TriG.media_type(),
        None,
    )?;
    let selected = GraphSelector::Named(TermValue::iri("https://example.org/selected"));
    assert!(first.validate(&data, &selected)?.conforms);
    for wrong in [
        GraphSelector::Any,
        GraphSelector::Named(TermValue::iri("relative")),
    ] {
        assert!(matches!(
            first.validate(&data, &wrong),
            Err(RustModelError::GraphSelector(_))
        ));
    }
    let other = GraphSelector::Named(TermValue::iri("https://example.org/other"));
    let report = first.validate(&data, &other)?;
    assert!(report.results.iter().any(|result|
        matches!(&result.source_shape, Term::NamedNode(iri) if iri.as_str() == "https://example.org/EditorShape")
            && matches!(&result.path_structure, Some(Path::Inverse(_)))));
    assert!(report.results.iter().any(|result|
        matches!(&result.source_shape, Term::NamedNode(iri) if iri.as_str() == "https://example.org/ForbiddenShape")
            && result.source_constraint_component.as_str() == sh::MAX_COUNT_CONSTRAINT_COMPONENT));
    assert!(report.results.iter().any(|result|
        matches!(&result.source_shape, Term::NamedNode(iri) if iri.as_str() == "https://example.org/ContextShape")
            && result.source_constraint_component.as_str() == sh::MAX_COUNT_CONSTRAINT_COMPONENT));
    let output = PathBuf::from(env::var_os("OUT_DIR").ok_or("missing build output directory")?);
    fs::write(output.join("resource_models.rs"), first.source())?;
    Ok(())
}

#[derive(Default)]
struct LocationInspection<'a> {
    code: &'static str,
    shape: Option<&'a dyn StructuredError>,
    path: Option<&'a dyn StructuredError>,
    iri: Option<&'a str>,
}

impl<'a> ErrorVisitor<'a> for LocationInspection<'a> {
    fn variant(&mut self, code: &'static str) {
        self.code = code;
    }

    fn value(&mut self, name: Option<&'static str>, value: ErrorValue<'a>) {
        match (name, value) {
            (Some("shape"), ErrorValue::Record(shape)) => self.shape = Some(shape),
            (Some("path"), ErrorValue::Record(path)) => self.path = Some(path),
            (Some("iri"), ErrorValue::Identifier(iri)) => self.iri = Some(iri),
            _ => {}
        }
    }

    fn begin_list(&mut self, _: Option<&'static str>, _: usize) {}
    fn end_list(&mut self) {}
    fn begin_record(&mut self, _: Option<&'static str>, _: &'static str) {}
    fn end_record(&mut self) {}
}

fn assert_located(error: &RustModelError, expected_shape: &str, predicate: &str) {
    let mut location = LocationInspection::default();
    error.visit(&mut location);
    assert_eq!(location.code, "shacl-rust-model-representation");

    let mut shape = LocationInspection::default();
    location
        .shape
        .expect("borrowed SHACL shape")
        .visit(&mut shape);
    assert_eq!(shape.code, "shacl-term-iri");
    assert_eq!(shape.iri, Some(expected_shape));

    let mut path = LocationInspection::default();
    location.path.expect("borrowed SHACL path").visit(&mut path);
    assert_eq!(path.code, "shacl-path-predicate");
    assert_eq!(path.iri, Some(predicate));
}

fn verify_dated_conditions(
    namespaces: &Namespaces,
    ontology: &purrdf::RdfDataset,
) -> Result<(), Box<dyn std::error::Error>> {
    use purrdf::shapes::{
        ShaclProfile, ShapesImports,
        engine::{ValidationOptions, parse_shapes_with_options},
    };
    let shapes = parse_shapes_with_options(
        r"
            @prefix ex: <https://example.org/> .
            @prefix sh: <http://www.w3.org/ns/shacl#> .
            ex:PropertyGate a sh:NodeShape ; sh:targetClass ex:Book ; sh:property ex:AtProperty .
            ex:AtProperty sh:path ex:atProperty ; sh:maxCount 0 ; sh:condition ex:Gate .
            ex:ParentGate a sh:NodeShape ; sh:targetClass ex:Book ;
                sh:condition ex:Gate ; sh:property ex:AtParent .
            ex:AtParent sh:path ex:atParent ; sh:maxCount 0 .
            ex:Gate sh:property [ sh:path ex:enabled ; sh:hasValue true ] .
        ",
        None,
        None,
        None,
        &ShapesImports::new(),
        &ValidationOptions::default().with_profile(ShaclProfile::ED_20261126),
    )?;
    let request =
        SchemaCompileRequest::new(&shapes, namespaces, ontology, SchemaSurfaceMode::ShapedOnly);
    let models = compile_rust_models(&request, &[])?;
    let fields = models.fields(BOOK).ok_or("missing conditional book")?;
    for predicate in [
        "https://example.org/atProperty",
        "https://example.org/atParent",
    ] {
        assert!(fields.iter().any(|field| field.predicate == predicate));
    }
    let data = parse_dataset(
        br#"
            @prefix ex: <https://example.org/> .
            ex:off a ex:Book ; ex:atProperty "native" ; ex:atParent "native" .
            ex:on a ex:Book ; ex:atProperty "native" ; ex:atParent "native" ; ex:enabled true .
        "#,
        NativeRdfFormat::Turtle.media_type(),
        None,
    )?;
    let report = models.validate(&data, &GraphSelector::Default)?;
    assert_eq!(report.results.len(), 2);
    assert!(report.results.iter().all(|result|
        matches!(&result.focus_node, Term::NamedNode(iri) if iri.as_str() == "https://example.org/on")
            && result.source_constraint_component.as_str() == sh::MAX_COUNT_CONSTRAINT_COMPONENT));
    Ok(())
}
