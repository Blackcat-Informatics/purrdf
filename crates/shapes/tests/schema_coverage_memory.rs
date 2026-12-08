// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The memory bound and the compact forms of the schema coverage relation.
//!
//! The relation holds one cell per eligible class and catalogued property. A
//! caller-stated memory limit refuses an oversized request from the facts
//! alone, and the sparse and relation-only forms state the same decisions
//! without a copy of the provenance per cell.

use std::fmt::Write as _;

use purrdf_shapes::json_schema::{
    Namespaces, SchemaCompileError, SchemaCompileRequest, SchemaSurfaceMode, compile_schema,
    compile_schema_relation,
};
use purrdf_shapes::shapes::{Shapes, from_dataset};
use purrdf_testkit::prop::prelude::*;

const PREFIXES: &str = r"
@prefix ex: <https://example.org/schema/> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
";

/// A generated ontology: a class forest, properties that are domainless or
/// have a domain, existential restrictions that fan out to subclasses, direct
/// shapes on some classes, and a shaped class outside the caller namespace.
#[derive(Debug, Clone)]
struct Corpus {
    classes: usize,
    properties: usize,
    parents: Vec<usize>,
    domains: Vec<Option<usize>>,
    restrictions: Vec<(usize, usize)>,
    shaped: Vec<bool>,
    external: bool,
}

struct Fixture {
    shapes: Shapes,
    ontology: std::sync::Arc<purrdf_rdf::RdfDataset>,
    namespaces: Namespaces,
}

impl Corpus {
    fn fixture(&self) -> Fixture {
        let mut shapes = String::from(PREFIXES);
        for class in 0..self.classes {
            if self.shaped.get(class).copied().unwrap_or(false) {
                let _ = writeln!(
                    shapes,
                    "ex:Shape{class} a sh:NodeShape ; sh:targetClass ex:Class{class} ; \
                     sh:property [ sh:path ex:property{} ; sh:minCount 1 ] .",
                    class % self.properties
                );
            }
        }
        if self.external {
            let _ = writeln!(
                shapes,
                "ex:ShapeOutside a sh:NodeShape ; \
                 sh:targetClass <https://other.example.org/Outside> ; \
                 sh:property [ sh:path ex:property0 ; sh:minCount 1 ] ."
            );
        }
        let mut ontology = String::from(PREFIXES);
        for class in 0..self.classes {
            let _ = writeln!(ontology, "ex:Class{class} a owl:Class .");
            if class > 0 {
                let parent = self.parents.get(class).copied().unwrap_or(0) % class;
                let _ = writeln!(
                    ontology,
                    "ex:Class{class} rdfs:subClassOf ex:Class{parent} ."
                );
            }
        }
        for property in 0..self.properties {
            let _ = write!(ontology, "ex:property{property} a owl:ObjectProperty");
            if let Some(Some(domain)) = self.domains.get(property) {
                let _ = write!(ontology, " ; rdfs:domain ex:Class{}", domain % self.classes);
            }
            let _ = writeln!(ontology, " .");
        }
        for &(class, property) in &self.restrictions {
            let _ = writeln!(
                ontology,
                "ex:Class{} rdfs:subClassOf [ a owl:Restriction ; \
                 owl:onProperty ex:property{} ; owl:someValuesFrom ex:Class0 ] .",
                class % self.classes,
                property % self.properties
            );
        }
        let shapes_dataset =
            purrdf_shapes::text_ingest::parse_turtle_to_dataset(&shapes, None).expect("shapes");
        Fixture {
            shapes: from_dataset(&shapes_dataset).expect("shapes graph"),
            ontology: purrdf_shapes::text_ingest::parse_turtle_to_dataset(&ontology, None)
                .expect("ontology"),
            namespaces: Namespaces::new(
                "ex",
                &[("ex".to_owned(), "https://example.org/schema/".to_owned())],
            )
            .expect("namespaces"),
        }
    }
}

impl Fixture {
    fn request(&self) -> SchemaCompileRequest<'_> {
        SchemaCompileRequest::new(
            &self.shapes,
            &self.namespaces,
            self.ontology.as_ref(),
            SchemaSurfaceMode::OntologyComplete,
        )
    }
}

fn control() -> purrdf_core::CanonicalizationControl<'static> {
    purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None)
}

fn arb_corpus() -> impl Strategy<Value = Corpus> {
    (1_usize..7, 1_usize..5).prop_flat_map(|(classes, properties)| {
        (
            Just(classes),
            Just(properties),
            prop::collection::vec(0_usize..16, classes),
            prop::collection::vec(prop::option::of(0_usize..16), properties),
            prop::collection::vec((0_usize..16, 0_usize..16), 0..9),
            prop::collection::vec(any::<bool>(), classes),
            any::<bool>(),
        )
            .prop_map(
                |(classes, properties, parents, domains, restrictions, shaped, external)| Corpus {
                    classes,
                    properties,
                    parents,
                    domains,
                    restrictions,
                    shaped,
                    external,
                },
            )
    })
}

prop_test! {
    #![prop_config(Config::with_env_cases(48))]

    /// The sparse form is the dense report stated compactly: expanding it
    /// yields exactly the dense rows, class by class and provenance by
    /// provenance, and the relation-only build compiles the same schemas under
    /// the same key as the build that also keeps the rows.
    #[test]
    fn sparse_coverage_expands_to_the_dense_rows_and_the_relation_alone_compiles_the_same(
        corpus in arb_corpus(),
    ) {
        let fixture = corpus.fixture();
        let request = fixture.request();
        let dense = request.coverage_report().expect("dense report");
        let sparse = request.sparse_coverage_report().expect("sparse report");
        prop_assert_eq!(sparse.expand(), dense);

        // A shaped class outside the caller namespace has coverage rows but no
        // schema key, so compilation refuses it.
        if corpus.external {
            return Ok(());
        }
        let full = compile_schema(&request, &mut control()).expect("full compilation");
        let relation =
            compile_schema_relation(&request, &mut control()).expect("relation compilation");
        prop_assert_eq!(&relation.compiled.schema_json, &full.compiled.schema_json);
        prop_assert_eq!(&relation.compiled.openapi_json, &full.compiled.openapi_json);
        prop_assert_eq!(relation.key, full.key);
    }
}

/// A forest where every restriction fans out to subclasses and every class has
/// a direct shape on some property, so the cells differ in provenance.
fn restricted_corpus() -> Corpus {
    Corpus {
        classes: 6,
        properties: 4,
        parents: vec![0, 0, 0, 1, 1, 2],
        domains: vec![None, None, Some(1), None],
        restrictions: vec![(0, 0), (1, 1), (2, 0), (3, 3), (5, 1)],
        shaped: vec![true, false, false, true, false, false],
        external: false,
    }
}

/// A limit below the bytes the relation needs refuses the request, naming the
/// limit and the exact bytes needed, and a limit at that size builds the same
/// output the unbounded request builds. The neighbouring pair is the claim: a
/// refusal that also rejected the valid case would pass every other test.
#[test]
fn coverage_memory_limit_refuses_below_the_required_bytes_and_admits_at_them() {
    let fixture = restricted_corpus().fixture();
    let unbounded = fixture.request();
    let dense = unbounded.coverage_report().expect("unbounded dense report");
    let sparse = unbounded
        .sparse_coverage_report()
        .expect("unbounded sparse report");
    let relation = compile_schema_relation(&unbounded, &mut control()).expect("unbounded relation");

    let required_by = |request: SchemaCompileRequest<'_>| match request
        .with_coverage_memory_limit(0)
        .coverage_report()
    {
        Err(SchemaCompileError::CoverageMemoryLimit {
            limit: 0,
            required,
            cells,
            provenance_bytes,
        }) => (required, cells, provenance_bytes),
        other => panic!("a zero limit must refuse with the required size: {other:?}"),
    };
    let (dense_required, cells, dense_provenance) = required_by(fixture.request());
    assert!(dense_required > 0 && dense_provenance > 0);
    assert_eq!(cells, 6 * 4);

    assert!(matches!(
        fixture
            .request()
            .with_coverage_memory_limit(dense_required - 1)
            .coverage_report(),
        Err(SchemaCompileError::CoverageMemoryLimit { limit, required, .. })
            if limit == dense_required - 1 && required == dense_required
    ));
    assert_eq!(
        fixture
            .request()
            .with_coverage_memory_limit(dense_required)
            .coverage_report()
            .expect("a limit at the required bytes admits the build"),
        dense
    );

    let sparse_required = match fixture
        .request()
        .with_coverage_memory_limit(0)
        .sparse_coverage_report()
    {
        Err(SchemaCompileError::CoverageMemoryLimit { required, .. }) => required,
        other => panic!("a zero limit must refuse the sparse form: {other:?}"),
    };
    assert!(
        sparse_required < dense_required,
        "interned provenance and shared cells need fewer bytes than dense rows"
    );
    assert!(matches!(
        fixture
            .request()
            .with_coverage_memory_limit(sparse_required - 1)
            .sparse_coverage_report(),
        Err(SchemaCompileError::CoverageMemoryLimit { required, .. }) if required == sparse_required
    ));
    assert_eq!(
        fixture
            .request()
            .with_coverage_memory_limit(sparse_required)
            .sparse_coverage_report()
            .expect("a limit at the required bytes admits the sparse build"),
        sparse
    );

    // The relation-only compilation holds the sparse form's bytes, so the
    // sparse limit admits it, and one byte less refuses it.
    assert!(matches!(
        compile_schema_relation(
            &fixture.request().with_coverage_memory_limit(sparse_required - 1),
            &mut control()
        ),
        Err(SchemaCompileError::CoverageMemoryLimit { required, .. }) if required == sparse_required
    ));
    let admitted = compile_schema_relation(
        &fixture
            .request()
            .with_coverage_memory_limit(sparse_required),
        &mut control(),
    )
    .expect("a limit at the required bytes admits the relation-only build");
    assert_eq!(admitted.compiled.schema_json, relation.compiled.schema_json);
    assert_eq!(admitted.key, relation.key);
}
