// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Cross-emitter proofs for ontology-complete developer-schema surfaces, and
//! for the anonymous OWL class expressions in them: the relation and its
//! provenance, the class-expression manifest, the JSON Schema projection
//! judged against projected instances, every language emitter, and
//! determinism.

use std::collections::BTreeMap;
#[path = "support/turtle.rs"]
mod turtle;

use std::sync::Arc;

use purrdf_lex::json::Value;
use purrdf_rdf::RdfDataset;
use purrdf_shapes::json_schema::{
    Namespaces, SchemaClassPropertyCoverage, SchemaCompileRequest, SchemaCoveragePrecision,
    SchemaCoverageStatus, SchemaSurfaceMode, compile_schema,
};
use purrdf_shapes::shapes::{Shapes, from_dataset};
use purrdf_shapes::{
    GRAPHQL_SCHEMA_PATH, GraphqlConfig, LinkmlConfig, PydanticConfig, SchemaClassExpressionReport,
    SchemaExpressionOutcome, TYPESCRIPT_DECLARATION_PATH, TypeScriptConfig,
    compile_schema_with_class_expressions, emit_graphql, emit_linkml, emit_pydantic,
    emit_typescript,
};

const PREFIXES: &str = r"
    @prefix ex: <https://example.org/schema/> .
    @prefix sh: <http://www.w3.org/ns/shacl#> .
    @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
    @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
    @prefix owl: <http://www.w3.org/2002/07/owl#> .
    @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
";

fn compiled_surface() -> purrdf_shapes::SchemaCompilation {
    let shapes_dataset = purrdf_shapes::text_ingest::parse_turtle_to_dataset(
        &format!(
            "{PREFIXES}
        ex:PersonShape a sh:NodeShape ; sh:targetClass ex:Person ;
            sh:property [ sh:path ex:name ; sh:minCount 1 ; sh:datatype xsd:string ] ."
        ),
        None,
    )
    .expect("shapes Turtle");
    let shapes = from_dataset(&shapes_dataset).expect("shapes graph");
    let ontology = purrdf_shapes::text_ingest::parse_turtle_to_dataset(
        &format!(
            "{PREFIXES}
        ex:Person a owl:Class .
        ex:EmailMessage a owl:Class .
        ex:name a owl:DatatypeProperty ; rdfs:domain ex:Person ; rdfs:range rdfs:Literal .
        ex:resentDate a owl:DatatypeProperty ;
            rdfs:domain ex:EmailMessage ; rdfs:range xsd:dateTime .
        ex:resentMessageId a owl:DatatypeProperty ;
            rdfs:domain ex:EmailMessage ; rdfs:range rdfs:Literal .
        ex:latestMessage a owl:ObjectProperty ;
            rdfs:domain ex:Person ; rdfs:range ex:EmailMessage ."
        ),
        None,
    )
    .expect("ontology Turtle");
    let namespaces = Namespaces::new(
        "ex",
        &[("ex".to_owned(), "https://example.org/schema/".to_owned())],
    )
    .expect("namespace config");
    compile_schema(
        &SchemaCompileRequest::new(
            &shapes,
            &namespaces,
            ontology.as_ref(),
            SchemaSurfaceMode::OntologyComplete,
        ),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect("ontology-complete compilation")
}

fn linkml_config() -> LinkmlConfig {
    LinkmlConfig::new(
        "https://example.org/schema/generated",
        "ExampleSchema",
        "Example ontology-complete schema.",
        "ex",
        BTreeMap::from([
            ("ex".to_owned(), "https://example.org/schema/".to_owned()),
            ("linkml".to_owned(), "https://w3id.org/linkml/".to_owned()),
        ]),
    )
    .expect("LinkML config")
}

fn typescript_config() -> TypeScriptConfig {
    TypeScriptConfig::new(
        "example-ontology-types",
        "Example ontology package.",
        "Example ontology declarations.",
    )
    .expect("TypeScript config")
}

fn graphql_config() -> GraphqlConfig {
    GraphqlConfig::new(
        "ExampleOntology",
        "Example GraphQL package.",
        "Example GraphQL module.",
        "RdfValue",
    )
    .expect("GraphQL config")
}

fn pydantic_config() -> PydanticConfig {
    PydanticConfig::new(
        "example_ontology",
        "Example Pydantic package.",
        "Example Pydantic models.",
    )
    .expect("Pydantic config")
}

fn generated_definition_block<'a>(source: &'a str, start: &str, next: &str) -> &'a str {
    let offset = source.find(start).expect("generated definition start");
    let tail = &source[offset..];
    let end = tail[start.len()..]
        .find(next)
        .map_or(tail.len(), |next_offset| start.len() + next_offset);
    &tail[..end]
}

/// A duplicate decoded key must retain the reader's offset through every
/// standalone emitter after the original schema has been dropped.
#[test]
fn catalog_failure_reaches_every_language_emitter() {
    use purrdf_hash::error::{ErrorValue, NativeError};
    use purrdf_testkit::error_capture::Capture;

    let input = purrdf_shapes::json_schema::CompiledSchema {
        schema_json: r#"{"$defs":{},"\u0024defs":{}}"#.to_owned(),
        openapi_json: String::new(),
        losses: purrdf_rdf::loss::LossLedger::new(),
    };
    let graphql = emit_graphql(&input, &graphql_config()).expect_err("duplicate");
    let pydantic = emit_pydantic(&input, &pydantic_config()).expect_err("duplicate");
    let typescript = emit_typescript(&input, &typescript_config()).expect_err("duplicate");
    let linkml = emit_linkml(&input, &linkml_config()).expect_err("duplicate");
    let imported =
        purrdf_shapes::import_compiled_schema(&input, &import_config()).expect_err("duplicate");
    drop(input);
    let record = Capture::read(&imported);
    assert_eq!(record.code, "schema-import-json");
    let json = record.child("cause");
    assert!(matches!(json.field("offset"), ErrorValue::ByteCount(12)));
    assert_eq!(json.child("kind").code, "json-duplicate-member");
    assert_eq!(imported.detail(), imported.to_string());
    let errors: [&dyn NativeError; 4] = [&graphql, &pydantic, &typescript, &linkml];
    for error in errors {
        let catalog = error.source().expect("catalog refusal");
        assert!(catalog.is::<purrdf_shapes::SchemaCatalogError>());
        assert!(
            catalog
                .source()
                .expect("reader")
                .is::<purrdf_lex::json::Error>()
        );
        let record = Capture::read(error).child("cause");
        assert_eq!(record.code, "schema-catalog-json");
        let json = record.child("cause");
        assert!(matches!(json.field("offset"), ErrorValue::ByteCount(12)));
        assert_eq!(json.child("kind").code, "json-duplicate-member");
        assert_eq!(error.to_string(), catalog.to_string());
    }
    assert_eq!(linkml.detail(), graphql.to_string());
}

#[test]
fn ontology_property_surface_reaches_every_language_emitter() {
    let compilation = compiled_surface();
    let compiled = &compilation.compiled;

    let linkml = emit_linkml(compiled, &linkml_config()).expect("LinkML emission");
    let linkml_classes = &linkml.document.as_value()["classes"];
    assert!(linkml_classes["EmailMessage"].as_object().is_some());
    assert!(
        linkml_classes["EmailMessage"]["attributes"]["ex:resentDate"]
            .as_object()
            .is_some(),
        "LinkML must retain the ontology-only resentDate attribute"
    );
    assert!(
        linkml_classes["EmailMessage"]["attributes"]["ex:resentMessageId"]
            .as_object()
            .is_some(),
        "LinkML must retain the ontology-only resentMessageId attribute"
    );

    let typescript = emit_typescript(compiled, &typescript_config()).expect("TypeScript emission");
    let declarations = std::str::from_utf8(&typescript.artifacts[TYPESCRIPT_DECLARATION_PATH])
        .expect("UTF-8 TypeScript");
    let email_type = &typescript.type_names["EmailMessage"];
    let email_declaration = generated_definition_block(
        declarations,
        &format!("export type {email_type} = "),
        "\nexport type ",
    );
    assert!(email_declaration.contains("ex:resentDate"));
    assert!(email_declaration.contains("ex:resentMessageId"));

    let graphql = emit_graphql(compiled, &graphql_config()).expect("GraphQL emission");
    assert!(graphql.artifacts[GRAPHQL_SCHEMA_PATH].is_ascii());
    let email_fields = &graphql.names.fields["#/$defs/EmailMessage"];
    assert!(email_fields.contains_key("ex:resentDate"));
    assert!(email_fields.contains_key("ex:resentMessageId"));

    let pydantic = emit_pydantic(compiled, &pydantic_config()).expect("Pydantic emission");
    let models = std::str::from_utf8(&pydantic.artifacts["example_ontology/models.py"])
        .expect("UTF-8 Pydantic models");
    let email_model = pydantic.model_paths["EmailMessage"]
        .rsplit('.')
        .next()
        .expect("generated model name");
    let email_model =
        generated_definition_block(models, &format!("class {email_model}("), "\nclass ");
    assert!(email_model.contains("alias=\"ex:resentDate\""));
    assert!(email_model.contains("alias=\"ex:resentMessageId\""));

    assert_eq!(
        compilation.coverage.properties.len(),
        compilation
            .coverage
            .properties
            .iter()
            .map(|property| property.property_iri.as_str())
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        "coverage catalog has one aggregate row per property"
    );
}

#[test]
fn all_language_emitter_outputs_are_byte_deterministic() {
    let first = compiled_surface();
    let second = compiled_surface();
    assert_eq!(first.compiled.schema_json, second.compiled.schema_json);
    assert_eq!(first.compiled.openapi_json, second.compiled.openapi_json);
    assert_eq!(first.coverage.to_json(), second.coverage.to_json());
    assert_eq!(first.key, second.key);
    assert_eq!(
        emit_linkml(&first.compiled, &linkml_config()).expect("first LinkML"),
        emit_linkml(&second.compiled, &linkml_config()).expect("second LinkML")
    );
    assert_eq!(
        emit_typescript(&first.compiled, &typescript_config()).expect("first TypeScript"),
        emit_typescript(&second.compiled, &typescript_config()).expect("second TypeScript")
    );
    assert_eq!(
        emit_graphql(&first.compiled, &graphql_config()).expect("first GraphQL"),
        emit_graphql(&second.compiled, &graphql_config()).expect("second GraphQL")
    );
    assert_eq!(
        emit_pydantic(&first.compiled, &pydantic_config()).expect("first Pydantic"),
        emit_pydantic(&second.compiled, &pydantic_config()).expect("second Pydantic")
    );
}

// ── Anonymous OWL class expressions ─────────────────────────────────────────

const EX: &str = "https://example.org/schema/";

/// Every restriction form (`owl:someValuesFrom`, `owl:allValuesFrom`,
/// `owl:hasValue`, `owl:hasSelf`, the three unqualified and three qualified
/// cardinalities over `owl:onClass` and `owl:onDataRange`), every boolean form
/// (`owl:unionOf`, `owl:intersectionOf`, `owl:complementOf`, `owl:oneOf`), the
/// data ranges (`owl:onDatatype`/`owl:withRestrictions`,
/// `owl:datatypeComplementOf`, a literal `owl:oneOf`), an inverse property, a
/// general class inclusion, and equivalences in both directions.
const ONTOLOGY: &str = r#"
    ex:Agent a owl:Class .
    ex:Robot a owl:Class ;
        rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:name ; owl:maxCardinality 0 ] .
    ex:Organization a owl:Class .
    ex:Person a owl:Class ;
        rdfs:subClassOf ex:Agent ,
            [ a owl:Restriction ; owl:onProperty ex:name ; owl:someValuesFrom xsd:string ] ,
            [ a owl:Restriction ; owl:onProperty ex:knows ; owl:allValuesFrom ex:Person ] ,
            [ a owl:Restriction ; owl:onProperty ex:status ; owl:hasValue ex:active ] ,
            [ a owl:Restriction ; owl:onProperty ex:nickname ;
                owl:maxCardinality "3"^^xsd:nonNegativeInteger ] ,
            [ a owl:Restriction ; owl:onProperty ex:nickname ; owl:maxQualifiedCardinality 1 ;
                owl:onDataRange [ a rdfs:Datatype ; owl:oneOf ( "Bob" "Rob" ) ] ] ,
            [ a owl:Restriction ; owl:onProperty ex:email ; owl:minCardinality 1 ] ,
            [ a owl:Restriction ; owl:onProperty ex:email ; owl:allValuesFrom
                [ a rdfs:Datatype ; owl:onDatatype xsd:string ;
                  owl:withRestrictions ( [ xsd:pattern "[^@]+@[^@]+" ] ) ] ] ,
            [ a owl:Restriction ; owl:onProperty ex:birthDate ; owl:cardinality 1 ] ,
            [ a owl:Restriction ; owl:onProperty ex:parent ;
                owl:maxQualifiedCardinality 2 ; owl:onClass ex:Person ] ,
            [ a owl:Restriction ; owl:onProperty ex:phone ;
                owl:minQualifiedCardinality 1 ; owl:onDataRange xsd:string ] ,
            [ a owl:Restriction ; owl:onProperty ex:score ; owl:qualifiedCardinality 1 ;
                owl:onDataRange [ a rdfs:Datatype ; owl:onDatatype xsd:integer ;
                    owl:withRestrictions ( [ xsd:minInclusive 0 ] [ xsd:maxInclusive 100 ] ) ] ] ,
            [ a owl:Restriction ; owl:onProperty ex:code ;
                owl:allValuesFrom [ a rdfs:Datatype ; owl:datatypeComplementOf xsd:integer ] ] ,
            [ a owl:Class ; owl:complementOf ex:Robot ] ,
            [ a owl:Restriction ; owl:onProperty ex:self ; owl:hasSelf true ] ,
            [ a owl:Restriction ; owl:onProperty [ owl:inverseOf ex:knows ] ;
                owl:someValuesFrom ex:Person ] .
    ex:Contact a owl:Class ;
        rdfs:subClassOf [ a owl:Class ; owl:unionOf (
            [ a owl:Restriction ; owl:onProperty ex:email ; owl:minCardinality 1 ]
            [ a owl:Restriction ; owl:onProperty ex:phone ; owl:minCardinality 1 ]
        ) ] .
    ex:Status a owl:Class ;
        owl:equivalentClass [ a owl:Class ; owl:oneOf ( ex:active ex:inactive ) ] .
    ex:Parent a owl:Class ;
        owl:equivalentClass [ a owl:Class ; owl:intersectionOf ( ex:Person
            [ a owl:Restriction ; owl:onProperty ex:child ; owl:someValuesFrom ex:Person ] ) ] .
    ex:Party a owl:Class ;
        owl:equivalentClass [ a owl:Class ; owl:unionOf ( ex:Person ex:Organization ) ] .
    [ a owl:Class ; owl:unionOf ( ex:Robot ex:Organization ) ]
        rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:serial ; owl:minCardinality 1 ] .
    [ a owl:Restriction ; owl:onProperty ex:serial ; owl:someValuesFrom xsd:string ]
        rdfs:subClassOf ex:Robot .

    ex:name a owl:DatatypeProperty ; rdfs:range xsd:string .
    ex:knows a owl:ObjectProperty .
    ex:status a owl:ObjectProperty ; rdfs:range ex:Status .
    ex:nickname a owl:DatatypeProperty ; rdfs:range xsd:string .
    ex:email a owl:DatatypeProperty ; rdfs:range xsd:string .
    ex:birthDate a owl:DatatypeProperty ; rdfs:range xsd:date .
    ex:parent a owl:ObjectProperty .
    ex:hasChild a owl:ObjectProperty ; owl:equivalentProperty [ owl:inverseOf ex:parent ] .
    ex:child a owl:ObjectProperty .
    ex:phone a owl:DatatypeProperty .
    ex:score a owl:DatatypeProperty .
    ex:code a owl:DatatypeProperty .
    ex:self a owl:ObjectProperty .
    ex:serial a owl:DatatypeProperty ; rdfs:range xsd:string .
    ex:member a owl:ObjectProperty ; rdfs:domain ex:Party .
    ex:Percent owl:equivalentClass [ a rdfs:Datatype ; owl:onDatatype xsd:integer ;
        owl:withRestrictions ( [ xsd:minInclusive 0 ] [ xsd:maxInclusive 100 ] ) ] .
    ex:rating a owl:DatatypeProperty ; rdfs:range ex:Percent .
"#;

/// An ontology with only IRI objects — the fragment the surface accepted
/// before anonymous expressions were modelled.
const IRI_ONLY: &str = r"
    ex:Agent a owl:Class .
    ex:Person a owl:Class ; rdfs:subClassOf ex:Agent .
    ex:name a owl:DatatypeProperty ; rdfs:domain ex:Person ; rdfs:range xsd:string .
    ex:knows a owl:ObjectProperty ; rdfs:domain ex:Agent ; rdfs:range ex:Person .
";

fn iri(local: &str) -> String {
    format!("{EX}{local}")
}

fn namespaces() -> Namespaces {
    Namespaces::new("ex", &[("ex".to_owned(), EX.to_owned())]).expect("namespace config")
}

fn parse(turtle: &str) -> Arc<RdfDataset> {
    purrdf_shapes::text_ingest::parse_turtle_to_dataset(&format!("{PREFIXES}{turtle}"), None)
        .expect("Turtle")
}

fn shapes(turtle: &str) -> Shapes {
    from_dataset(&parse(turtle)).expect("shapes graph")
}

fn compile_both(
    shapes_turtle: &str,
    ontology: &str,
    mode: SchemaSurfaceMode,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> (
    purrdf_shapes::SchemaCompilation,
    SchemaClassExpressionReport,
) {
    let shapes = shapes(shapes_turtle);
    let ontology = parse(ontology);
    let namespaces = namespaces();
    compile_shapes(&shapes, &ontology, &namespaces, mode, control)
}

fn compile_shapes(
    shapes: &Shapes,
    ontology: &RdfDataset,
    namespaces: &Namespaces,
    mode: SchemaSurfaceMode,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> (
    purrdf_shapes::SchemaCompilation,
    SchemaClassExpressionReport,
) {
    compile_schema_with_class_expressions(
        &SchemaCompileRequest::new(shapes, namespaces, ontology, mode),
        control,
    )
    .expect("anonymous class expressions are modelled, not refused")
}

fn complete() -> (
    purrdf_shapes::SchemaCompilation,
    SchemaClassExpressionReport,
) {
    compile_both(
        "",
        ONTOLOGY,
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
}

/// The outcomes the manifest reports for one expression on one class.
fn outcomes(
    report: &SchemaClassExpressionReport,
    class: &str,
    expression: &str,
) -> Vec<SchemaExpressionOutcome> {
    report
        .axioms
        .iter()
        .flat_map(|axiom| &axiom.classes)
        .filter(|row| row.class_iri == iri(class))
        .flat_map(|row| &row.components)
        .filter(|component| component.expression == expression)
        .map(|component| component.outcome)
        .collect()
}

#[test]
fn ontology_with_every_anonymous_class_expression_compiles() {
    let shapes = shapes("");
    let ontology = parse(ONTOLOGY);
    let namespaces = namespaces();
    let compilation = compile_schema(
        &SchemaCompileRequest::new(
            &shapes,
            &namespaces,
            ontology.as_ref(),
            SchemaSurfaceMode::OntologyComplete,
        ),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect("anonymous class expressions are modelled, not refused");
    assert!(compilation.compiled.schema_json.contains("\"Person\""));
}

#[test]
fn manifest_reports_every_form_with_its_outcome_and_provenance() {
    use SchemaExpressionOutcome::{Approximated, Projected, Unrepresented};
    let (_, report) = complete();
    let xsd = |local: &str| format!("<http://www.w3.org/2001/XMLSchema#{local}>");
    let p = |local: &str| format!("<{EX}{local}>");
    let cases: Vec<(&str, String, Vec<SchemaExpressionOutcome>)> = vec![
        (
            "Person",
            format!("some({},{})", p("name"), xsd("string")),
            vec![Approximated],
        ),
        (
            "Person",
            format!("all({},{})", p("knows"), p("Person")),
            vec![Approximated],
        ),
        (
            "Person",
            format!("has_value({},{})", p("status"), p("active")),
            vec![Approximated],
        ),
        (
            "Person",
            format!("max(3,{})", p("nickname")),
            vec![Approximated],
        ),
        (
            "Person",
            format!("max(1,{},one_of(\"Bob\",\"Rob\"))", p("nickname")),
            vec![Approximated],
        ),
        (
            "Person",
            format!("min(1,{})", p("email")),
            vec![Approximated],
        ),
        (
            "Person",
            format!(
                "all({},datatype_restriction({},{}=\"[^@]+@[^@]+\"))",
                p("email"),
                xsd("string"),
                xsd("pattern")
            ),
            // The pattern holds of every string literal's lexical form, its
            // value, whatever its string datatype; under the OWL 2 RDF-Based
            // Semantics a node, which may denote a string, is admitted
            // unjudged, so the restriction is an approximation.
            vec![Approximated],
        ),
        (
            "Person",
            format!("exact(1,{})", p("birthDate")),
            vec![Approximated],
        ),
        (
            "Person",
            format!("max(2,{},{})", p("parent"), p("Person")),
            vec![Unrepresented],
        ),
        (
            "Person",
            format!("min(1,{},{})", p("phone"), xsd("string")),
            vec![Approximated],
        ),
        (
            "Person",
            format!("all({},datatype_complement({}))", p("code"), xsd("integer")),
            vec![Approximated],
        ),
        (
            "Person",
            format!("complement({})", p("Robot")),
            vec![Approximated],
        ),
        (
            "Person",
            format!("has_self({})", p("self")),
            vec![Unrepresented],
        ),
        (
            "Person",
            format!("some(inverse({}),{})", p("knows"), p("Person")),
            vec![Unrepresented],
        ),
        (
            "Person",
            format!("union({},{})", p("Organization"), p("Person")),
            vec![Projected],
        ),
        (
            "Party",
            format!("union({},{})", p("Organization"), p("Person")),
            vec![Unrepresented],
        ),
        (
            "Contact",
            format!("union(min(1,{}),min(1,{}))", p("email"), p("phone")),
            vec![Approximated],
        ),
        (
            "Status",
            format!("one_of({},{})", p("active"), p("inactive")),
            vec![Approximated],
        ),
        ("Parent", p("Person"), vec![Projected]),
        (
            "Parent",
            format!("some({},{})", p("child"), p("Person")),
            vec![Approximated],
        ),
        // A subclass inheriting a component with its owner's outcome has no
        // row of its own: Person's row is Parent's, through the hierarchy.
        ("Parent", format!("has_self({})", p("self")), vec![]),
        ("Robot", format!("max(0,{})", p("name")), vec![Approximated]),
        (
            "Robot",
            format!("min(1,{})", p("serial")),
            vec![Approximated],
        ),
        (
            "Organization",
            format!("min(1,{})", p("serial")),
            vec![Approximated],
        ),
    ];
    for (class, expression, expected) in cases {
        assert_eq!(
            outcomes(&report, class, &expression),
            expected,
            "{class} / {expression}"
        );
    }
    let score = report
        .axioms
        .iter()
        .find(|axiom| {
            axiom
                .provenance
                .object
                .starts_with(&format!("exact(1,{}", p("score")))
        })
        .expect("score axiom");
    assert_eq!(score.provenance.subject, iri("Person"));
    assert_eq!(
        score.provenance.predicate,
        "http://www.w3.org/2000/01/rdf-schema#subClassOf"
    );
    assert_eq!(
        outcomes(&report, "Person", &score.provenance.object),
        vec![Approximated],
        "a qualifier whose facets the value schema states is counted"
    );

    // A datatype definition is an axiom-level component, and the defined
    // datatype is no class.
    let percent = report
        .axioms
        .iter()
        .find(|axiom| axiom.provenance.subject == iri("Percent"))
        .expect("datatype definition axiom");
    assert_eq!(percent.classes.len(), 0);
    assert_eq!(percent.components.len(), 1);
    assert_eq!(percent.components[0].outcome, Approximated);
    assert!(
        percent.components[0]
            .reason
            .contains("a datatype definition")
    );

    // Components no named class carries are reported on the axiom itself.
    let uncarried = |subject: &str| {
        report
            .axioms
            .iter()
            .find(|axiom| axiom.provenance.subject == subject)
            .map(|axiom| {
                axiom
                    .components
                    .iter()
                    .map(|component| (component.outcome, component.reason.clone()))
                    .collect::<Vec<_>>()
            })
            .expect("axiom present")
    };
    let gci = uncarried(&format!("some({},{})", p("serial"), xsd("string")));
    assert_eq!(gci.len(), 1);
    assert_eq!(gci[0].0, Unrepresented);
    assert!(gci[0].1.contains("general class inclusion"));
    let parent = uncarried(&iri("Parent"));
    assert_eq!(parent.len(), 1);
    assert!(parent[0].1.contains("sufficient-condition direction"));
    let union_gci = report
        .axioms
        .iter()
        .find(|axiom| axiom.provenance.subject.starts_with("union("))
        .expect("union general class inclusion");
    assert!(
        union_gci.components.is_empty(),
        "both union members carry it"
    );
    assert_eq!(
        union_gci
            .classes
            .iter()
            .map(|row| row.class_iri.clone())
            .collect::<Vec<_>>(),
        vec![iri("Organization"), iri("Robot")]
    );

    // Never silently dropped: every axiom reports at least one component.
    for axiom in &report.axioms {
        assert!(
            !axiom.components.is_empty()
                || axiom.classes.iter().any(|row| !row.components.is_empty()),
            "{:?}",
            axiom.provenance
        );
    }
}

#[test]
fn relation_carries_restriction_provenance_and_precision() {
    let (compilation, _) = complete();
    let property = |local: &str| {
        compilation
            .coverage
            .properties
            .iter()
            .find(|property| property.property_iri == iri(local))
            .expect("catalogued property")
            .clone()
    };
    let row = |local: &str, class: &str| {
        property(local)
            .classes
            .into_iter()
            .find(|row| row.class_iri == iri(class))
            .expect("class row")
    };
    // A property named only by a restriction is catalogued from it.
    assert!(
        property("self")
            .declarations
            .iter()
            .any(|declaration| declaration == "http://www.w3.org/2002/07/owl#onProperty")
    );
    let name = row("name", "Person");
    assert_eq!(name.status, SchemaCoverageStatus::IncludedUnshaped);
    assert_eq!(
        name.precision,
        SchemaCoveragePrecision::RepresentationApproximation
    );
    assert!(name.provenance.iter().any(|provenance| {
        provenance.subject == iri("Person")
            && provenance.object
                == format!("some(<{EX}name>,<http://www.w3.org/2001/XMLSchema#string>)")
    }));
    // The superclass carries no restriction: its cell names no restriction
    // axiom. (Its precision is an approximation for another reason: under the
    // OWL 2 RDF-Based Semantics the xsd:string range admits a node, which may
    // denote a string, unjudged.)
    assert!(
        row("name", "Agent")
            .provenance
            .iter()
            .all(|provenance| !provenance.object.starts_with("some(")),
        "the superclass carries no restriction"
    );
    // A domain reached through a union equivalence: each member is a subclass.
    assert_eq!(
        row("member", "Person").status,
        SchemaCoverageStatus::IncludedUnshaped
    );
    assert_eq!(
        row("member", "Agent").status,
        SchemaCoverageStatus::ExcludedDomain
    );
}

/// Whether the projected node `subject` of `data` validates against
/// `#/$defs/{class}` of the compiled schema.
fn accepts(schema_json: &str, class: &str, data: &str, subject: &str) -> bool {
    accepts_with_namespaces(schema_json, &namespaces(), class, data, subject)
}

fn accepts_with_namespaces(
    schema_json: &str,
    namespaces: &Namespaces,
    class: &str,
    data: &str,
    subject: &str,
) -> bool {
    let data = parse(data);
    let projected = purrdf_shapes::instance::project_graph(&data, namespaces);
    let node = projected["@graph"]
        .as_array()
        .expect("@graph")
        .iter()
        .find(|node| node["@id"] == iri(subject).as_str())
        .unwrap_or_else(|| panic!("{subject} is projected"))
        .clone();
    let metaschemas = purrdf_jsonschema::Metaschemas::new(
        purrdf_testkit::jsonschema_metaschemas::DRAFT_2020_12
            .iter()
            .map(|&(uri, text)| {
                let document: Value = purrdf_lex::json::read(text).expect("meta-schema JSON");
                (uri, document)
            }),
    )
    .expect("the draft 2020-12 meta-schemas");
    let schema: Value = purrdf_lex::json::read(schema_json).expect("schema JSON");
    let location = "mem:///ontology.schema.json";
    let mut registry = purrdf_jsonschema::Registry::with_metaschemas(&metaschemas);
    registry
        .add_resource(location, schema)
        .expect("schema registers");
    registry
        .compile(&format!("{location}#/$defs/{class}"))
        .expect("schema compiles under draft 2020-12")
        .is_valid(&node)
        .expect("schema evaluation completes")
}

const ALICE: &str = r#"
    ex:alice a ex:Person ; ex:name "Alice" ; ex:email "alice@example.org" ; ex:phone "555" ;
        ex:birthDate "2000-01-01"^^xsd:date ; ex:score 50 ; ex:status ex:active ;
        ex:nickname "Al" , "Bob" ; ex:code "c-1" ; ex:rating 70 .
"#;

#[test]
fn json_schema_projection_judges_projected_instances() {
    let (compilation, _) = complete();
    let schema = &compilation.compiled.schema_json;
    assert!(
        accepts(schema, "Person", ALICE, "alice"),
        "the conforming person"
    );
    let variant = |from: &str, to: &str| {
        assert!(ALICE.contains(from), "{from}");
        ALICE.replace(from, to)
    };
    for (data, why) in [
        (
            variant("ex:name \"Alice\" ;", ""),
            "someValuesFrom requires a name",
        ),
        (
            variant("ex:status ex:active", "ex:status ex:inactive"),
            "hasValue requires ex:active among the values",
        ),
        (
            variant("\"Al\" , \"Bob\"", "\"Al\" , \"Bob\" , \"Cy\" , \"Di\""),
            "maxCardinality 3 bounds the nickname count",
        ),
        (
            variant("\"Al\" , \"Bob\"", "\"Rob\" , \"Bob\""),
            "maxQualifiedCardinality 1 over the literal enumeration",
        ),
        (
            variant("alice@example.org", "not-an-address"),
            "the pattern facet of an allValuesFrom data range",
        ),
        (
            variant("alice@example.org", "x@y@z"),
            "the pattern facet is anchored, as XSD patterns are",
        ),
        (
            variant(
                "\"2000-01-01\"^^xsd:date",
                "\"2000-01-01\"^^xsd:date , \"2001-01-01\"^^xsd:date",
            ),
            "owl:cardinality 1 admits one value",
        ),
        (
            variant("ex:score 50", "ex:score 150"),
            "the facet-bounded qualifier",
        ),
        (
            variant("ex:code \"c-1\"", "ex:code 7"),
            "datatypeComplementOf xsd:integer",
        ),
        (
            variant("ex:rating 70", "ex:rating 170"),
            "a range named by a datatype definition is held to the definition",
        ),
        (
            variant("a ex:Person ;", "a ex:Person , ex:Robot ;"),
            "complementOf ex:Robot excludes the type",
        ),
    ] {
        assert!(!accepts(schema, "Person", &data, "alice"), "{why}");
    }
    assert!(
        accepts(
            schema,
            "Person",
            &variant("ex:status ex:active", "ex:status ex:active , ex:inactive"),
            "alice"
        ),
        "hasValue is existential: other values may accompany it"
    );
    assert!(
        accepts(
            schema,
            "Person",
            &variant("\"Al\" , \"Bob\"", "\"Al\" , \"Cy\" , \"Bob\""),
            "alice"
        ),
        "three nicknames, one of them enumerated"
    );

    // The disjunction of two minimums.
    assert!(!accepts(schema, "Contact", "ex:c a ex:Contact .", "c"));
    assert!(accepts(
        schema,
        "Contact",
        "ex:c a ex:Contact ; ex:phone \"1\" .",
        "c"
    ));
    assert!(accepts(
        schema,
        "Contact",
        "ex:c a ex:Contact ; ex:email \"c@d\" .",
        "c"
    ));

    // The enumeration of a class's individuals.
    assert!(accepts(
        schema,
        "Status",
        "ex:active a ex:Status .",
        "active"
    ));
    assert!(!accepts(
        schema,
        "Status",
        "ex:paused a ex:Status .",
        "paused"
    ));

    // A maximum of zero, and a general inclusion carried by a union member.
    assert!(accepts(
        schema,
        "Robot",
        "ex:r a ex:Robot ; ex:serial \"R2\" .",
        "r"
    ));
    assert!(!accepts(
        schema,
        "Robot",
        "ex:r a ex:Robot ; ex:serial \"R2\" ; ex:name \"Artoo\" .",
        "r"
    ));
    assert!(!accepts(schema, "Robot", "ex:r a ex:Robot .", "r"));
}

#[test]
fn unrepresented_components_are_named_on_the_class_definition() {
    let (compilation, _) = complete();
    let schema: Value = purrdf_lex::json::read(&compilation.compiled.schema_json).expect("JSON");
    let comment = schema["$defs"]["Person"]["$comment"]
        .as_str()
        .expect("Person carries the unrepresented components");
    for expression in [
        format!("has_self(<{EX}self>)"),
        format!("max(2,<{EX}parent>,<{EX}Person>)"),
        format!("some(inverse(<{EX}knows>),<{EX}Person>)"),
    ] {
        assert!(comment.contains(&expression), "{expression} in {comment}");
    }
    assert!(schema["$defs"]["Agent"].get("$comment").is_none());
}

#[test]
fn every_language_emitter_carries_the_projection_or_records_its_loss() {
    let (compilation, _) = complete();
    let compiled = &compilation.compiled;

    // LinkML: an existential or minimum is a required attribute; an
    // unrestricted field stays optional.
    let linkml = emit_linkml(compiled, &linkml_config()).expect("LinkML emission");
    let classes = &linkml.document.as_value()["classes"];
    assert_eq!(
        classes["Robot"]["attributes"]["ex:serial"]["required"],
        true
    );
    assert_eq!(
        classes["Person"]["attributes"]["ex:email"]["required"],
        true
    );
    assert_eq!(
        classes["Person"]["attributes"]["ex:birthDate"]["required"],
        true
    );
    assert_ne!(classes["Agent"]["attributes"]["ex:email"]["required"], true);

    // TypeScript: required fields lose their optional marker.
    let typescript = emit_typescript(compiled, &typescript_config()).expect("TypeScript emission");
    let declarations = std::str::from_utf8(&typescript.artifacts[TYPESCRIPT_DECLARATION_PATH])
        .expect("UTF-8 TypeScript");
    let person_type = &typescript.type_names["Person"];
    let person = generated_definition_block(
        declarations,
        &format!("export type {person_type} = "),
        "\nexport type ",
    );
    for required in ["ex:name", "ex:email", "ex:birthDate", "ex:status"] {
        assert!(
            person.contains(&format!("readonly \"{required}\":")),
            "{required} is required in TypeScript"
        );
    }
    assert!(person.contains("readonly \"ex:child\"?:"));
    // What TypeScript cannot type (an existential `contains`) is recorded.
    assert!(typescript.losses.entries().iter().any(|entry| {
        entry.code == "array-contains-validation-dropped"
            && has_pointer_prefix(&entry.subject, &["$defs", "Person"])
    }));

    // GraphQL: the enumerated class stays typed; a disjunction over several
    // properties is delegated to the custom scalar, and that is recorded.
    let graphql = emit_graphql(compiled, &graphql_config()).expect("GraphQL emission");
    assert!(graphql.names.fields.contains_key("#/$defs/Status"));
    assert!(graphql.losses.entries().iter().any(|entry| {
        entry.code == "intersection-validation-delegated"
            && has_pointer_prefix(&entry.subject, &["$defs", "Contact"])
    }));

    // Pydantic: a required field has no default; an optional one does.
    let pydantic = emit_pydantic(compiled, &pydantic_config()).expect("Pydantic emission");
    let models = std::str::from_utf8(&pydantic.artifacts["example_ontology/models.py"])
        .expect("UTF-8 Pydantic models");
    let field = |class: &str, alias: &str| {
        let model = pydantic.model_paths[class]
            .rsplit('.')
            .next()
            .expect("generated model name");
        generated_definition_block(models, &format!("class {model}("), "\nclass ")
            .lines()
            .find(|line| line.contains(&format!("alias=\"{alias}\"")))
            .unwrap_or_else(|| panic!("{class}.{alias} field"))
            .to_owned()
    };
    let required = field("Robot", "ex:serial");
    assert!(!required.contains("default="), "{required}");
    let optional = field("Agent", "ex:serial");
    assert!(optional.contains("default="), "{optional}");
}

#[test]
fn shaped_only_mode_excludes_every_component() {
    let (compilation, report) = compile_both(
        "",
        ONTOLOGY,
        SchemaSurfaceMode::ShapedOnly,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    assert_ne!(report.axioms.len(), 0);
    for axiom in &report.axioms {
        for row in &axiom.classes {
            for component in &row.components {
                assert_eq!(component.outcome, SchemaExpressionOutcome::Excluded);
            }
        }
    }
    assert!(!compilation.compiled.schema_json.contains("ex:Robot"));
}

#[test]
fn direct_shacl_shapes_stay_authoritative_over_restrictions() {
    let (compilation, report) = compile_both(
        "ex:PersonShape a sh:NodeShape ; sh:targetClass ex:Person ;
            sh:property [ sh:path ex:name ; sh:datatype xsd:string ] .",
        ONTOLOGY,
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let name = format!("some(<{EX}name>,<http://www.w3.org/2001/XMLSchema#string>)");
    assert_eq!(
        outcomes(&report, "Person", &name),
        vec![SchemaExpressionOutcome::Excluded]
    );
    let schema: Value = purrdf_lex::json::read(&compilation.compiled.schema_json).expect("JSON");
    let required = schema["$defs"]["Person"]["required"]
        .as_array()
        .expect("required list")
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert!(
        !required.iter().any(|key| key == "ex:name"),
        "SHACL decides ex:name"
    );
    assert!(
        required.iter().any(|key| key == "ex:email"),
        "the ontology still decides ex:email"
    );
}

/// `A ⊑ ∃p.xsd:integer ⊔ ∃q.xsd:string`, with subclasses `B` and `C`.
const INHERITED_DISJUNCTION: &str = "
    ex:A a owl:Class ; rdfs:subClassOf [ owl:unionOf (
        [ a owl:Restriction ; owl:onProperty ex:p ; owl:someValuesFrom xsd:integer ]
        [ a owl:Restriction ; owl:onProperty ex:q ; owl:someValuesFrom xsd:string ] ) ] .
    ex:B a owl:Class ; rdfs:subClassOf ex:A .
    ex:C a owl:Class ; rdfs:subClassOf ex:A .
    ex:p a owl:DatatypeProperty .
    ex:q a owl:DatatypeProperty .
";

#[test]
fn a_subclass_shape_is_not_overridden_by_an_inherited_disjunction() {
    let disjunction = format!(
        "union(some(<{EX}p>,<http://www.w3.org/2001/XMLSchema#integer>),\
         some(<{EX}q>,<http://www.w3.org/2001/XMLSchema#string>))"
    );
    for shape in [
        "ex:BShape a sh:NodeShape ; sh:targetClass ex:B ;
            sh:property [ sh:path ex:p ; sh:datatype xsd:string ] .",
        "ex:BShape a sh:NodeShape ; sh:targetClass ex:B ; sh:closed true ;
            sh:ignoredProperties ( rdf:type ) ;
            sh:property [ sh:path ex:p ; sh:datatype xsd:string ] .",
    ] {
        let (compilation, report) = compile_both(
            shape,
            INHERITED_DISJUNCTION,
            SchemaSurfaceMode::OntologyComplete,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        );
        let schema = &compilation.compiled.schema_json;
        let on_b = outcomes(&report, "B", &disjunction);
        assert!(
            !on_b.is_empty()
                && on_b
                    .iter()
                    .all(|outcome| *outcome == SchemaExpressionOutcome::Unrepresented),
            "B's shape owns ex:p, so the disjunction is not represented on B: {on_b:?}\n{}",
            report.to_json()
        );
        // B data that conforms to B's shape, and so to B's schema, though it
        // meets neither disjunct.
        assert!(
            accepts(schema, "B", "ex:b a ex:B ; ex:p \"text\" .", "b"),
            "the SHACL shape decides B's ex:p: {schema}"
        );
        assert!(
            !accepts(schema, "B", "ex:b a ex:B ; ex:p 5 .", "b"),
            "B's shape still holds"
        );
        // Neighbours: A, and C, which has no shape, still state the
        // disjunction.
        for class in ["A", "C"] {
            let subject = class.to_lowercase();
            assert!(
                !accepts(
                    schema,
                    class,
                    &format!("ex:{subject} a ex:{class} ; ex:p \"text\" ."),
                    &subject
                ),
                "{class} meets neither disjunct"
            );
            assert!(
                accepts(
                    schema,
                    class,
                    &format!("ex:{subject} a ex:{class} ; ex:p 5 ."),
                    &subject
                ),
                "{class} meets the first disjunct"
            );
        }
    }
}

#[test]
fn a_subclass_projects_an_inherited_disjunction_its_owner_cannot() {
    // A's shape owns ex:p, so A cannot state the disjunction; B, which has no
    // shape, can, and reports it so: its schema must state it.
    let (compilation, report) = compile_both(
        "ex:AShape a sh:NodeShape ; sh:targetClass ex:A ;
            sh:property [ sh:path ex:p ; sh:datatype xsd:integer ] .",
        INHERITED_DISJUNCTION,
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let disjunction = format!(
        "union(some(<{EX}p>,<http://www.w3.org/2001/XMLSchema#integer>),\
         some(<{EX}q>,<http://www.w3.org/2001/XMLSchema#string>))"
    );
    let schema = &compilation.compiled.schema_json;
    let on_b = outcomes(&report, "B", &disjunction);
    assert_eq!(
        outcomes(&report, "A", &disjunction),
        vec![SchemaExpressionOutcome::Unrepresented],
        "A's shape owns ex:p"
    );
    assert_eq!(
        on_b,
        vec![SchemaExpressionOutcome::Approximated],
        "B states the disjunction"
    );
    assert!(
        !accepts(schema, "B", "ex:b a ex:B ; ex:q 5 .", "b"),
        "B reports the disjunction approximated, so its schema states it: {schema}"
    );
    assert!(accepts(schema, "B", "ex:b a ex:B ; ex:q \"x\" .", "b"));
    assert!(accepts(schema, "A", "ex:a a ex:A ; ex:q 5 .", "a"));
}

/// The outcomes the manifest reports on one class for the restrictions on
/// one property.
fn property_outcomes(
    report: &SchemaClassExpressionReport,
    class: &str,
    property: &str,
) -> Vec<SchemaExpressionOutcome> {
    report
        .axioms
        .iter()
        .flat_map(|axiom| &axiom.classes)
        .filter(|row| row.class_iri == iri(class))
        .flat_map(|row| &row.components)
        .filter(|component| component.property_iri.as_deref() == Some(iri(property).as_str()))
        .map(|component| component.outcome)
        .collect()
}

#[test]
fn facets_on_a_defined_datatype_restrict_its_definition() {
    // `ex:Percent` and `ex:Code` are defined datatypes (OWL 2 §9.4); a facet
    // over one restricts the values of its definition.
    let ontology = r#"
        ex:Percent owl:equivalentClass [ a rdfs:Datatype ; owl:onDatatype xsd:integer ;
            owl:withRestrictions ( [ xsd:minInclusive 0 ] ) ] .
        ex:Code owl:equivalentClass [ a rdfs:Datatype ; owl:onDatatype xsd:string ;
            owl:withRestrictions ( [ xsd:maxLength 4 ] ) ] .
        ex:score a owl:DatatypeProperty .
        ex:code a owl:DatatypeProperty .
        ex:rating a owl:DatatypeProperty .
        ex:A a owl:Class ; rdfs:subClassOf
            [ a owl:Restriction ; owl:onProperty ex:rating ; owl:allValuesFrom
                [ a rdfs:Datatype ; owl:onDatatype ex:Percent ;
                  owl:withRestrictions ( [ xsd:maxInclusive 100 ] ) ] ] ,
            [ a owl:Restriction ; owl:onProperty ex:score ; owl:allValuesFrom
                [ a rdfs:Datatype ; owl:onDatatype ex:Percent ;
                  owl:withRestrictions ( [ xsd:pattern "[0-9]+" ] ) ] ] ,
            [ a owl:Restriction ; owl:onProperty ex:code ; owl:allValuesFrom
                [ a rdfs:Datatype ; owl:onDatatype ex:Code ;
                  owl:withRestrictions ( [ xsd:pattern "[A-Z]+" ] ) ] ] .
    "#;
    let (compilation, report) = compile_both(
        "",
        ontology,
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let schema = &compilation.compiled.schema_json;
    // A pattern has no exact form over the integers `ex:Percent` is defined
    // by: an integer meeting the definition is admitted, and the component is
    // reported as an approximation, not as projected.
    assert!(
        accepts(schema, "A", "ex:a a ex:A ; ex:score 5 .", "a"),
        "5 is a non-negative integer, so a Percent value: {schema}"
    );
    assert!(
        !accepts(schema, "A", "ex:a a ex:A ; ex:score -5 .", "a"),
        "the definition's minimum still holds"
    );
    assert_eq!(
        property_outcomes(&report, "A", "score"),
        vec![SchemaExpressionOutcome::Approximated]
    );
    // Neighbour: over a string definition the pattern holds of the strings,
    // together with the definition's own length facet.
    assert!(accepts(schema, "A", "ex:a a ex:A ; ex:code \"ABC\" .", "a"));
    assert!(
        !accepts(schema, "A", "ex:a a ex:A ; ex:code \"abc\" .", "a"),
        "the pattern holds of the definition's strings"
    );
    assert!(
        !accepts(schema, "A", "ex:a a ex:A ; ex:code \"ABCDEF\" .", "a"),
        "the definition's maximum length holds"
    );
    // The facets hold of every string literal's lexical form, its value
    // (XSD 1.1 Part 2 §3.4), so the component is projected; an `xsd:token`
    // literal is held to them too.
    assert!(accepts(
        schema,
        "A",
        "ex:a a ex:A ; ex:code \"ABC\"^^xsd:token .",
        "a"
    ));
    assert!(!accepts(
        schema,
        "A",
        "ex:a a ex:A ; ex:code \"ABCDEFG\"^^xsd:token .",
        "a"
    ));
    assert!(!accepts(
        schema,
        "A",
        "ex:a a ex:A ; ex:code \"abc\"^^xsd:token .",
        "a"
    ));
    // A node, which may denote a string, is admitted unjudged (OWL 2
    // RDF-Based Semantics), so the restriction is an approximation.
    assert!(accepts(schema, "A", "ex:a a ex:A ; ex:code ex:v .", "a"));
    assert_eq!(
        property_outcomes(&report, "A", "code"),
        vec![SchemaExpressionOutcome::Approximated]
    );
    // A bound over the integer definition holds of every integer literal:
    // Percent ∩ ≤ 100 is the integers 0 to 100. An `owl:rational` literal is
    // admitted unjudged, so the component is an approximation.
    assert!(accepts(schema, "A", "ex:a a ex:A ; ex:rating 100 .", "a"));
    assert!(accepts(
        schema,
        "A",
        "ex:a a ex:A ; ex:rating \"100\"^^xsd:unsignedByte .",
        "a"
    ));
    assert!(!accepts(schema, "A", "ex:a a ex:A ; ex:rating 101 .", "a"));
    assert!(!accepts(schema, "A", "ex:a a ex:A ; ex:rating -1 .", "a"));
    assert_eq!(
        property_outcomes(&report, "A", "rating"),
        vec![SchemaExpressionOutcome::Approximated]
    );
}

#[test]
fn iri_only_ontologies_report_no_class_expressions() {
    let (compilation, report) = compile_both(
        "",
        IRI_ONLY,
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    assert_eq!(report.axioms.len(), 0);
    let shapes = shapes("");
    let ontology = parse(IRI_ONLY);
    let namespaces = namespaces();
    let plain = compile_schema(
        &SchemaCompileRequest::new(
            &shapes,
            &namespaces,
            ontology.as_ref(),
            SchemaSurfaceMode::OntologyComplete,
        ),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect("IRI-only compilation");
    assert_eq!(plain.compiled.schema_json, compilation.compiled.schema_json);
    assert_eq!(plain.coverage.to_json(), compilation.coverage.to_json());
    assert!(
        !compilation
            .compiled
            .schema_json
            .contains("OWL restrictions")
    );
}

/// An ontology whose axioms all have IRI objects: classes, a hierarchy, an
/// equivalence, disjointness, domains and ranges, functional, symmetric and
/// inverse properties, a sub-property, a declared datatype, an object property
/// over `rdf:JSON`, and an annotation property, beside one SHACL shape.
const IRI_ONLY_GOLDEN_ONTOLOGY: &str = include_str!("fixtures/iri-only-ontology.ttl");
const IRI_ONLY_GOLDEN_SHAPES: &str = include_str!("fixtures/iri-only-shapes.ttl");
/// The schema, OpenAPI and coverage text the surface emitted for those
/// fixtures before anonymous class expressions were modelled, in both modes.
const IRI_ONLY_BEFORE: &str = include_str!("fixtures/iri-only-surface.before.golden.txt");
/// The same text as the surface emits it now.
const IRI_ONLY_GOLDEN: &str = include_str!("fixtures/iri-only-surface.golden.txt");

/// The IRI-only fixtures' schema, OpenAPI and coverage text, in both modes.
fn iri_only_output() -> String {
    use std::fmt::Write as _;
    let ontology =
        purrdf_shapes::text_ingest::parse_turtle_to_dataset(IRI_ONLY_GOLDEN_ONTOLOGY, None)
            .expect("ontology Turtle");
    let shapes_dataset =
        purrdf_shapes::text_ingest::parse_turtle_to_dataset(IRI_ONLY_GOLDEN_SHAPES, None)
            .expect("shapes Turtle");
    let shapes = from_dataset(&shapes_dataset).expect("shapes graph");
    let namespaces = namespaces();
    let mut out = String::new();
    for (mode, name) in [
        (SchemaSurfaceMode::OntologyComplete, "ontology-complete"),
        (SchemaSurfaceMode::ShapedOnly, "shaped-only"),
    ] {
        let request = SchemaCompileRequest::new(&shapes, &namespaces, ontology.as_ref(), mode);
        let compiled = compile_schema(
            &request,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .expect("IRI-only compilation");
        let (with_report, report) = compile_schema_with_class_expressions(
            &request,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .expect("IRI-only compilation");
        assert!(report.axioms.is_empty(), "{name}: no class expressions");
        assert_eq!(
            compiled.compiled.schema_json,
            with_report.compiled.schema_json
        );
        let _ = write!(out, "== {name} schema\n{}\n", compiled.compiled.schema_json);
        let _ = write!(
            out,
            "== {name} openapi\n{}\n",
            compiled.compiled.openapi_json
        );
        let _ = write!(out, "== {name} coverage\n{}\n", compiled.coverage.to_json());
    }
    out
}

/// Each JSON document of a golden, by its `== mode part` heading.
fn golden_sections(text: &str) -> Vec<(String, Value)> {
    text.split("== ")
        .filter(|section| !section.is_empty())
        .map(|section| {
            let (heading, body) = section.split_once('\n').expect("a heading line");
            (
                heading.to_owned(),
                purrdf_lex::json::read(body).expect("a JSON section"),
            )
        })
        .collect()
}

/// The JSON pointers at which `left` and `right` differ.
fn differing_paths(left: &Value, right: &Value, path: &str, out: &mut Vec<String>) {
    match (left, right) {
        (Value::Object(left), Value::Object(right)) => {
            let keys: std::collections::BTreeSet<&String> =
                left.keys().chain(right.keys()).collect();
            for key in keys {
                match (left.get(key.as_str()), right.get(key.as_str())) {
                    (Some(left), Some(right)) => {
                        differing_paths(left, right, &format!("{path}/{key}"), out);
                    }
                    _ => out.push(format!("{path}/{key}")),
                }
            }
        }
        (Value::Array(left), Value::Array(right)) if left.len() == right.len() => {
            for (index, (left, right)) in left.iter().zip(right).enumerate() {
                differing_paths(left, right, &format!("{path}/{index}"), out);
            }
        }
        _ if left == right => {}
        _ => out.push(path.to_owned()),
    }
}

#[test]
fn iri_only_output_matches_its_golden() {
    // The OpenAPI `info.version` is the crate version, which every release
    // changes; the golden records the placeholder so a version bump leaves it
    // byte-identical.
    let out = iri_only_output().replace(
        concat!("\"version\": \"", env!("CARGO_PKG_VERSION"), "\""),
        "\"version\": \"{version}\"",
    );
    if std::env::var_os("PURRDF_WRITE_GOLDEN").is_some() {
        std::fs::write(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/iri-only-surface.golden.txt"
            ),
            &out,
        )
        .expect("golden written");
    }
    assert!(
        out == IRI_ONLY_GOLDEN,
        "IRI-only output differs from its golden:\n{out}"
    );
}

#[test]
fn iri_only_output_changes_only_in_owl_values_precision_and_openapi_references() {
    // Against the output frozen before anonymous expressions were read, the
    // shaped-only schema and coverage are byte-identical. OpenAPI references
    // move to components/schemas without changing their targets. The ontology-complete ones
    // differ only in the value schemas of the OWL-derived properties and in
    // coverage precision, plus the shared field and `Literal` definitions
    // they reference. Under the OWL 2 RDF-Based Semantics every property takes a
    // node or a well-typed literal: a datatype range is read by value space
    // (`xsd:string` admits `xsd:token`, `xsd:integer` the other integer
    // datatypes) and admits a node, which may denote a data value; a class
    // range, and a property with no range, admit a well-typed literal. Where a
    // value is admitted whose membership no schema decides (a node under a
    // datatype range, a literal under a class, an `owl:rational` literal under
    // a number) the cell is an approximation. The SHACL-shaped
    // `Person.ex:name` keeps its tag check.
    let before = golden_sections(IRI_ONLY_BEFORE);
    let now = golden_sections(&iri_only_output());
    assert_eq!(before.len(), now.len());
    let owl_value = |path: &str, defs: &str| -> bool {
        let Some(rest) = path.strip_prefix(defs) else {
            return false;
        };
        rest.starts_with("Literal")
            || rest
                .strip_prefix("OntologyField")
                .is_some_and(|suffix| suffix.parse::<usize>().is_ok())
            || (rest.contains("/properties/") && !rest.starts_with("Person/properties/ex:name"))
    };
    let allowed = |heading: &str, path: &str| -> bool {
        match heading {
            "ontology-complete schema" => owl_value(path, "/$defs/"),
            "ontology-complete openapi" => owl_value(path, "/components/schemas/"),
            "ontology-complete coverage" => path.ends_with("/precision"),
            _ => false,
        }
    };
    for ((heading, before), (now_heading, now)) in before.iter().zip(&now) {
        assert_eq!(heading, now_heading);
        if heading.ends_with(" openapi") {
            assert_eq!(
                before.pointer("/info/version").and_then(Value::as_str),
                Some("3.0.1")
            );
            assert_eq!(
                now.pointer("/info/version").and_then(Value::as_str),
                Some(purrdf_shapes::VERSION),
            );
        }
        let mut paths = Vec::new();
        differing_paths(before, now, "", &mut paths);
        for path in &paths {
            // This historical comparison pins semantic changes independently
            // of the explicitly checked release metadata above.
            if heading.ends_with(" openapi") && path == "/info/version" {
                continue;
            }
            if heading.ends_with(" openapi") && path.ends_with("/$ref") {
                let previous = before
                    .pointer(path)
                    .and_then(Value::as_str)
                    .and_then(|reference| reference.strip_prefix("#/$defs/"));
                let current = now
                    .pointer(path)
                    .and_then(Value::as_str)
                    .and_then(|reference| reference.strip_prefix("#/components/schemas/"));
                if previous.is_some() && previous == current {
                    continue;
                }
            }
            assert!(allowed(heading, path), "{heading}: {path} changed");
        }
        if heading.starts_with("ontology-complete") {
            assert!(
                !paths.is_empty(),
                "{heading}: the OWL property values are read by the RDF-Based Semantics"
            );
        }
    }
    let coverage = &now
        .iter()
        .find(|(heading, _)| heading == "ontology-complete coverage")
        .expect("coverage")
        .1;
    let age = coverage["properties"]
        .as_array()
        .expect("properties")
        .iter()
        .find(|row| row["property_iri"] == format!("{EX}age").as_str())
        .expect("the ex:age row");
    assert!(
        age["classes"]
            .as_array()
            .expect("classes")
            .iter()
            .any(|cell| cell["precision"] == "representation_approximation")
    );
}

#[test]
fn ontology_complete_output_reads_back_through_every_importer() {
    use purrdf_shapes::{
        SchemaDatatypeMap, SchemaImportConfig, import_compiled_schema, import_graphql_package,
        import_linkml_package, import_pydantic_package, import_typescript_package,
    };
    let xsd = |local: &str| format!("http://www.w3.org/2001/XMLSchema#{local}");
    let import = SchemaImportConfig::new(
        namespaces(),
        SchemaDatatypeMap::new(
            xsd("string"),
            xsd("boolean"),
            xsd("integer"),
            xsd("decimal"),
            xsd("dateTime"),
            xsd("date"),
            xsd("time"),
            xsd("anyURI"),
        )
        .expect("datatypes"),
    );
    // Every anonymous form, restrictions over class fillers among them, whose
    // value schemas admit a list projection (`{"@list": [...]}`) beside a node.
    let (compilation, _) = complete();
    let compiled = &compilation.compiled;
    import_compiled_schema(compiled, &import).expect("the JSON Schema reads back");
    let graphql = emit_graphql(compiled, &graphql_config()).expect("GraphQL emits");
    import_graphql_package(&graphql, &import).expect("GraphQL reads back");
    let typescript = emit_typescript(compiled, &typescript_config()).expect("TypeScript emits");
    import_typescript_package(&typescript, &import).expect("TypeScript reads back");
    let pydantic = emit_pydantic(compiled, &pydantic_config()).expect("Pydantic emits");
    import_pydantic_package(&pydantic, &import).expect("Pydantic reads back");
    let linkml = emit_linkml(compiled, &linkml_config()).expect("LinkML emits");
    import_linkml_package(&linkml, &import).expect("LinkML reads back");
    // A restriction fragment over one literal (a functional float with a
    // cardinality) reads back too.
    let (single, _) = compile_both(
        "",
        "ex:A a owl:Class ; rdfs:subClassOf
             [ a owl:Restriction ; owl:onProperty ex:m ; owl:allValuesFrom xsd:float ] ,
             [ a owl:Restriction ; owl:onProperty ex:m ; owl:cardinality 1 ] .
         ex:m a owl:DatatypeProperty , owl:FunctionalProperty ; rdfs:range xsd:float .",
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    import_compiled_schema(&single.compiled, &import).expect("the literal fragment reads back");
    let graphql = emit_graphql(&single.compiled, &graphql_config()).expect("GraphQL emits");
    import_graphql_package(&graphql, &import).expect("GraphQL reads the literal fragment back");
    let typescript =
        emit_typescript(&single.compiled, &typescript_config()).expect("TypeScript emits");
    import_typescript_package(&typescript, &import)
        .expect("TypeScript reads the literal fragment back");
    let pydantic = emit_pydantic(&single.compiled, &pydantic_config()).expect("Pydantic emits");
    import_pydantic_package(&pydantic, &import).expect("Pydantic reads the literal fragment back");
    // The smallest neighbour: one existential over a class.
    let (small, _) = compile_both(
        "",
        "ex:A a owl:Class ; rdfs:subClassOf
             [ a owl:Restriction ; owl:onProperty ex:p ; owl:someValuesFrom ex:A ] .
         ex:p a owl:ObjectProperty .",
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let imported =
        import_compiled_schema(&small.compiled, &import).expect("the existential reads back");
    assert!(
        imported
            .losses
            .entries()
            .iter()
            .any(|entry| entry.code == "value-term-kind-widened"),
        "any list is read as an IRI or blank node, recorded as widened"
    );
}

#[test]
fn compilation_manifest_and_emitters_are_deterministic() {
    let (first, first_report) = complete();
    let (second, second_report) = complete();
    assert_eq!(first.compiled.schema_json, second.compiled.schema_json);
    assert_eq!(first.compiled.openapi_json, second.compiled.openapi_json);
    assert_eq!(first.coverage.to_json(), second.coverage.to_json());
    assert_eq!(first_report.to_json(), second_report.to_json());
    assert_eq!(first.key, second.key);
    assert_eq!(
        emit_linkml(&first.compiled, &linkml_config()).expect("first LinkML"),
        emit_linkml(&second.compiled, &linkml_config()).expect("second LinkML")
    );
    assert_eq!(
        emit_typescript(&first.compiled, &typescript_config()).expect("first TypeScript"),
        emit_typescript(&second.compiled, &typescript_config()).expect("second TypeScript")
    );
    assert_eq!(
        emit_graphql(&first.compiled, &graphql_config()).expect("first GraphQL"),
        emit_graphql(&second.compiled, &graphql_config()).expect("second GraphQL")
    );
    assert_eq!(
        emit_pydantic(&first.compiled, &pydantic_config()).expect("first Pydantic"),
        emit_pydantic(&second.compiled, &pydantic_config()).expect("second Pydantic")
    );

    // Reversing the statement order changes every blank-node label and the
    // order the store holds triples in, and nothing emitted.
    let mut statements: Vec<&str> = ONTOLOGY
        .split(" .\n")
        .filter(|statement| !statement.trim().is_empty())
        .collect();
    statements.reverse();
    let reversed = statements.join(" .\n") + " .\n";
    let (permuted, permuted_report) = compile_both(
        "",
        &reversed,
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    assert_eq!(first.compiled.schema_json, permuted.compiled.schema_json);
    assert_eq!(first.coverage.to_json(), permuted.coverage.to_json());
    assert_eq!(first_report.to_json(), permuted_report.to_json());
}

#[test]
fn universal_restriction_to_owl_nothing_forbids_the_property() {
    let ontology = "ex:A a owl:Class ; rdfs:subClassOf
            [ a owl:Restriction ; owl:onProperty ex:p ; owl:allValuesFrom owl:Nothing ] .
        ex:p a owl:ObjectProperty .";
    let (compilation, report) = compile_both(
        "",
        ontology,
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let schema = &compilation.compiled.schema_json;
    assert!(!accepts(schema, "A", "ex:a a ex:A ; ex:p ex:b .", "a"));
    assert!(accepts(schema, "A", "ex:a a ex:A .", "a"));
    assert_eq!(
        outcomes(
            &report,
            "A",
            &format!("all(<{EX}p>,<http://www.w3.org/2002/07/owl#Nothing>)")
        ),
        vec![SchemaExpressionOutcome::Projected]
    );
}

#[test]
fn a_restricted_property_is_judged_on_its_class_outside_its_domain() {
    let ontology = "ex:Elsewhere a owl:Class .
        ex:Z a owl:Class ; rdfs:subClassOf
            [ a owl:Restriction ; owl:onProperty ex:q ; owl:allValuesFrom xsd:integer ] ,
            [ a owl:Restriction ; owl:onProperty ex:q ; owl:maxCardinality 1 ] .
        ex:q a owl:DatatypeProperty ; rdfs:domain ex:Elsewhere .";
    let (compilation, _) = compile_both(
        "",
        ontology,
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let schema = &compilation.compiled.schema_json;
    assert!(!accepts(
        schema,
        "Z",
        "ex:z a ex:Z ; ex:q \"abc\" , \"def\" .",
        "z"
    ));
    assert!(!accepts(schema, "Z", "ex:z a ex:Z ; ex:q \"abc\" .", "z"));
    assert!(accepts(schema, "Z", "ex:z a ex:Z ; ex:q 5 .", "z"));
}

/// `classes` classes, each restricted by an existential on each of four
/// shared, domainless object properties.
fn shared_restriction_ontology(classes: usize) -> String {
    use std::fmt::Write as _;
    let mut ontology = String::from("ex:Target a owl:Class .\n");
    for property in 0..4 {
        let _ = writeln!(ontology, "ex:p{property} a owl:ObjectProperty .");
    }
    for class in 0..classes {
        let _ = write!(
            ontology,
            "ex:C{class} a owl:Class ; rdfs:subClassOf ex:Target"
        );
        for property in 0..4 {
            let _ = write!(
                ontology,
                " , [ a owl:Restriction ; owl:onProperty ex:p{property} ; owl:someValuesFrom ex:Target ]"
            );
        }
        ontology.push_str(" .\n");
    }
    ontology
}

#[test]
fn thousands_of_restricted_classes_on_shared_properties_scale_linearly() {
    let small = compile_both(
        "",
        &shared_restriction_ontology(250),
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let large = compile_both(
        "",
        &shared_restriction_ontology(2_000),
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let ratio = |measure: fn(
        &(
            purrdf_shapes::SchemaCompilation,
            SchemaClassExpressionReport,
        ),
    ) -> usize| { measure(&large) as f64 / measure(&small) as f64 };
    // Eight times the classes: linear growth is about 8, quadratic 64.
    for (name, growth) in [
        ("schema", ratio(|run| run.0.compiled.schema_json.len())),
        ("coverage", ratio(|run| run.0.coverage.to_json().len())),
        ("manifest", ratio(|run| run.1.to_json().len())),
    ] {
        assert!(growth < 10.0, "{name} grew {growth:.1}x for 8x the classes");
    }
}

/// A slice shaped like FOAF and PROV-O, in the example.org namespace:
/// existentials, cardinalities, universals, a named inverse, a union domain,
/// a qualified cardinality, functional properties and disjointness.
const AGENT_PROVENANCE_SLICE: &str = r"
    ex:Agent a owl:Class .
    ex:Person a owl:Class ; rdfs:subClassOf ex:Agent ,
        [ a owl:Restriction ; owl:onProperty ex:name ; owl:someValuesFrom xsd:string ] ,
        [ a owl:Restriction ; owl:onProperty ex:mbox ; owl:maxCardinality 1 ] ;
        owl:disjointWith ex:Organization , [ owl:complementOf ex:Agent ] .
    ex:Organization a owl:Class ; rdfs:subClassOf ex:Agent .
    ex:Group a owl:Class ; rdfs:subClassOf ex:Agent ,
        [ a owl:Restriction ; owl:onProperty ex:member ; owl:allValuesFrom ex:Agent ] .
    ex:Document a owl:Class ;
        rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:maker ; owl:minCardinality 1 ] .
    ex:made a owl:ObjectProperty ; owl:inverseOf ex:maker ; rdfs:domain ex:Agent .
    ex:maker a owl:ObjectProperty ; rdfs:range ex:Agent .
    ex:name a owl:DatatypeProperty ; rdfs:domain ex:Agent ; rdfs:range xsd:string .
    ex:mbox a owl:ObjectProperty ; rdfs:domain ex:Agent .
    ex:member a owl:ObjectProperty ; rdfs:domain ex:Group .

    ex:Entity a owl:Class ; owl:disjointWith ex:Activity .
    ex:Activity a owl:Class ;
        rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:startedAtTime ;
            owl:maxCardinality 1 ] .
    ex:wasGeneratedBy a owl:ObjectProperty ; rdfs:domain ex:Entity ; rdfs:range ex:Activity .
    ex:generated a owl:ObjectProperty ; owl:inverseOf ex:wasGeneratedBy .
    ex:startedAtTime a owl:DatatypeProperty , owl:FunctionalProperty ;
        rdfs:domain ex:Activity ; rdfs:range xsd:dateTime .
    ex:atTime a owl:DatatypeProperty ; rdfs:range xsd:dateTime ;
        rdfs:domain [ owl:unionOf ( ex:Entity ex:Activity ) ] .
    ex:Bundle a owl:Class ; rdfs:subClassOf ex:Entity .
    ex:Plan a owl:Class ; rdfs:subClassOf ex:Entity ,
        [ a owl:Restriction ; owl:onProperty [ owl:inverseOf ex:generated ] ;
          owl:someValuesFrom ex:Activity ] .
    ex:Derivation a owl:Class ; rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:entity ;
        owl:qualifiedCardinality 1 ; owl:onClass ex:Entity ] .
    ex:entity a owl:ObjectProperty .
    ex:Person rdfs:subClassOf [ a owl:Restriction ;
        owl:onProperty <https://external.example/vocab/nick> ; owl:minCardinality 1 ] .
    owl:Thing rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:homepage ;
        owl:allValuesFrom xsd:anyURI ] .
    ex:homepage a owl:DatatypeProperty .
";

/// A schema's compact text followed by that of every definition it reaches
/// through `$ref`, so an inherited restriction a class references is read
/// where it lives.
fn with_references(schema: &Value, document: &Value) -> String {
    let marker = "\"$ref\":\"#/$defs/";
    let mut text = String::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut pending = vec![schema.clone()];
    while let Some(next) = pending.pop() {
        let compact = purrdf_lex::json::write_compact(&next);
        for reference in compact.split(marker).skip(1) {
            let key = reference
                .split('"')
                .next()
                .expect("reference key")
                .to_owned();
            if seen.insert(key.clone()) {
                pending.push(document["$defs"][key.as_str()].clone());
            }
        }
        text.push_str(&compact);
    }
    text
}

/// Whether a manifest expression requires a value of its property.
fn requires_value(expression: &str) -> bool {
    expression.starts_with("some(")
        || expression.starts_with("has_value(")
        || ((expression.starts_with("min(") || expression.starts_with("exact("))
            && !expression.starts_with("min(0,")
            && !expression.starts_with("exact(0,"))
}

#[test]
fn reported_outcomes_match_every_emitter_on_an_agent_provenance_slice() {
    let (compilation, report) = compile_both(
        "",
        AGENT_PROVENANCE_SLICE,
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let compiled = &compilation.compiled;
    let schema: Value = purrdf_lex::json::read(&compiled.schema_json).expect("schema JSON");
    let linkml = emit_linkml(compiled, &linkml_config()).expect("LinkML emission");
    let linkml_classes = &linkml.document.as_value()["classes"];
    let typescript = emit_typescript(compiled, &typescript_config()).expect("TypeScript emission");
    let declarations = std::str::from_utf8(&typescript.artifacts[TYPESCRIPT_DECLARATION_PATH])
        .expect("UTF-8 TypeScript");
    let graphql = emit_graphql(compiled, &graphql_config()).expect("GraphQL emission");
    let pydantic = emit_pydantic(compiled, &pydantic_config()).expect("Pydantic emission");
    let models = std::str::from_utf8(&pydantic.artifacts["example_ontology/models.py"])
        .expect("UTF-8 Pydantic models");

    let mut checked = 0_usize;
    for axiom in &report.axioms {
        for row in &axiom.classes {
            let class = row.class_iri.strip_prefix(EX).expect("example.org class");
            let definition = &schema["$defs"][class];
            assert!(definition.as_object().is_some(), "{class} has a definition");
            // GraphQL types the class, or delegates it to its scalar and says so.
            assert!(
                graphql
                    .names
                    .fields
                    .contains_key(&format!("#/$defs/{class}"))
                    || graphql.losses.entries().iter().any(|entry| {
                        entry.code == "custom-scalar-validation-delegated"
                            && has_pointer_prefix(&entry.subject, &["$defs", class])
                    }),
                "GraphQL neither types nor reports {class}"
            );
            for component in &row.components {
                let Some(property) = &component.property_iri else {
                    continue;
                };
                let key = property
                    .strip_prefix(EX)
                    .map_or_else(|| property.clone(), |local| format!("ex:{local}"));
                let emitted = definition["properties"].get(&key).is_some();
                let required = definition["required"]
                    .as_array()
                    .is_some_and(|keys| keys.iter().any(|item| item.as_str() == Some(&key)));
                match component.outcome {
                    SchemaExpressionOutcome::Projected | SchemaExpressionOutcome::Approximated => {
                        assert!(emitted, "{class}.{key}: {}", component.expression);
                        let property_schema =
                            with_references(&definition["properties"][key.as_str()], &schema);
                        if component.expression.starts_with("max(")
                            && !component.expression.contains(",<")
                        {
                            assert!(
                                property_schema.contains("\"maxItems\"")
                                    || !property_schema.contains("\"array\""),
                                "{class}.{key} bounds its count: {property_schema}"
                            );
                        }
                        if requires_value(&component.expression) {
                            assert!(required, "{class}.{key} is required in JSON Schema");
                            assert_eq!(
                                linkml_classes[class]["attributes"][key.as_str()]["required"],
                                true,
                                "{class}.{key} is required in LinkML"
                            );
                            let type_name = &typescript.type_names[class];
                            let declaration = generated_definition_block(
                                declarations,
                                &format!("export type {type_name} = "),
                                "\nexport type ",
                            );
                            assert!(
                                declaration.contains(&format!("readonly \"{key}\":")),
                                "{class}.{key} is required in TypeScript"
                            );
                            let model = pydantic.model_paths[class]
                                .rsplit('.')
                                .next()
                                .expect("model name");
                            let field = generated_definition_block(
                                models,
                                &format!("class {model}("),
                                "\nclass ",
                            )
                            .lines()
                            .find(|line| line.contains(&format!("alias=\"{key}\"")))
                            .unwrap_or_else(|| panic!("{class}.{key} Pydantic field"))
                            .to_owned();
                            assert!(!field.contains("default="), "{class}.{key}: {field}");
                        }
                        checked += 1;
                    }
                    SchemaExpressionOutcome::Excluded => {
                        if !component.reason.contains("SHACL") {
                            assert!(!emitted, "{class}.{key} is excluded but emitted");
                        }
                        checked += 1;
                    }
                    SchemaExpressionOutcome::Unrepresented => {
                        let other_requires = row.components.iter().any(|other| {
                            other.property_iri.as_deref() == Some(property.as_str())
                                && other.outcome != SchemaExpressionOutcome::Unrepresented
                                && requires_value(&other.expression)
                        });
                        if !other_requires && !requires_value(&component.expression) {
                            assert!(!required, "{class}.{key}: nothing projected requires it");
                        }
                        checked += 1;
                    }
                    _ => {}
                }
            }
        }
    }
    assert!(checked >= 9, "the slice exercises the outcomes ({checked})");
    // The global range from owl:Thing reaches every class's homepage field.
    assert!(
        with_references(
            &schema["$defs"]["Document"]["properties"]["ex:homepage"],
            &schema
        )
        .contains("xsd:anyURI")
    );
    // The slice's named inverse resolves: Plan's restriction is on
    // wasGeneratedBy, which the class then requires.
    assert!(
        schema["$defs"]["Plan"]["required"]
            .as_array()
            .expect("Plan requires")
            .iter()
            .any(|key| key.as_str() == Some("ex:wasGeneratedBy"))
    );
}

/// A class tree shaped like the Gene Ontology: `classes` classes in a binary
/// heap (depth about log2 of the count), each restricted by two existentials
/// on shared properties.
fn ontology_tree(classes: usize) -> String {
    use std::fmt::Write as _;
    let mut ontology =
        String::from("ex:partOf a owl:ObjectProperty .\nex:regulates a owl:ObjectProperty .\n");
    for class in 0..classes {
        let _ = write!(ontology, "ex:G{class} a owl:Class");
        if class > 0 {
            let parent = (class - 1) / 2;
            let _ = write!(ontology, " ; rdfs:subClassOf ex:G{parent}");
        }
        let target = class / 3;
        let _ = writeln!(
            ontology,
            " ; rdfs:subClassOf \
             [ a owl:Restriction ; owl:onProperty ex:partOf ; owl:someValuesFrom ex:G{target} ] , \
             [ a owl:Restriction ; owl:onProperty ex:regulates ; owl:someValuesFrom ex:G{target} ] ."
        );
    }
    ontology
}

#[test]
fn a_gene_ontology_sized_tree_references_inherited_restrictions() {
    let measure = |classes: usize| {
        let (compilation, report) = compile_both(
            "",
            &ontology_tree(classes),
            SchemaSurfaceMode::OntologyComplete,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        );
        let bytes = compilation.compiled.schema_json.len()
            + compilation.coverage.to_json().len()
            + report.to_json().len();
        bytes as f64 / classes as f64
    };
    // Depth 9 against depth 15: copying inherited restrictions inline grows
    // the bytes per class with the depth; referencing them does not.
    let shallow = measure(1_023);
    let deep = measure(50_000);
    assert!(
        deep < shallow * 1.25,
        "bytes per class grew from {shallow:.0} to {deep:.0} with the depth"
    );
}

/// A subclass chain `classes` deep, each class restricted by a minimum
/// cardinality on one shared property, cycling through 0 to 4.
fn subclass_chain(classes: usize) -> String {
    use std::fmt::Write as _;
    let mut ontology = String::from("ex:p0 a owl:ObjectProperty .\n");
    for class in 0..classes {
        let _ = write!(ontology, "ex:C{class} a owl:Class");
        if class > 0 {
            let _ = write!(ontology, " ; rdfs:subClassOf ex:C{}", class - 1);
        }
        let _ = writeln!(
            ontology,
            " ; rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p0 ; \
             owl:minCardinality {} ] .",
            class % 5
        );
    }
    ontology
}

#[test]
fn a_four_thousand_deep_subclass_chain_compiles_and_validates() {
    // The class hierarchy's closure holds eight million memberships; the
    // inherited restrictions are referenced, with each chain of fragment
    // references restarted before a validator's reference bound.
    let measure = |classes: usize| {
        let (compilation, report) = compile_both(
            "",
            &subclass_chain(classes),
            SchemaSurfaceMode::OntologyComplete,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        );
        let bytes = compilation.compiled.schema_json.len()
            + compilation.coverage.to_json().len()
            + report.to_json().len();
        (compilation, bytes as f64 / classes as f64)
    };
    let (_, shallow) = measure(500);
    let (deep, per_class) = measure(4_000);
    assert!(
        per_class < shallow * 1.25,
        "bytes per class grew from {shallow:.0} to {per_class:.0} with the depth"
    );
    let schema = &deep.compiled.schema_json;
    // The deepest class inherits every minimum, the largest being 4.
    assert!(
        accepts(
            schema,
            "C3999",
            "ex:x a ex:C3999 ; ex:p0 ex:a , ex:b , ex:c , ex:d .",
            "x"
        ),
        "four values meet every inherited minimum"
    );
    assert!(
        !accepts(
            schema,
            "C3999",
            "ex:x a ex:C3999 ; ex:p0 ex:a , ex:b .",
            "x"
        ),
        "two values miss the inherited minimum of 4"
    );
    assert!(
        accepts(schema, "C1", "ex:x a ex:C1 ; ex:p0 ex:a .", "x"),
        "the second class inherits only the minima 0 and 1"
    );
}

#[test]
fn graphql_names_literal_enumerations_beside_their_array_form() {
    for ontology in [
        "ex:A a owl:Class . ex:e a owl:DatatypeProperty ;
            rdfs:range [ a rdfs:Datatype ; owl:oneOf ( \"x\" \"y\" ) ] .",
        "ex:A a owl:Class ; rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:e ;
            owl:allValuesFrom [ a rdfs:Datatype ; owl:oneOf ( \"x\" \"y\" ) ] ] .
         ex:e a owl:DatatypeProperty .",
    ] {
        // An OWL literal enumeration holds every literal equal to a member
        // (`"x"^^xsd:token` as well as `"x"`), which no GraphQL enum states:
        // the field is delegated to the custom scalar, and that is recorded.
        let (compilation, _) = compile_both(
            "",
            ontology,
            SchemaSurfaceMode::OntologyComplete,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        );
        let graphql = emit_graphql(&compilation.compiled, &graphql_config())
            .expect("a literal enumeration emits");
        let sdl = std::str::from_utf8(&graphql.artifacts[GRAPHQL_SCHEMA_PATH]).expect("UTF-8");
        assert!(sdl.contains("exE: RdfValue"), "{sdl}");
        assert!(
            graphql
                .losses
                .entries()
                .iter()
                .any(|entry| matches!(
                    &entry.subject,
                    purrdf_core::LossSubject::Pointer(tokens) if tokens.iter().any(|token| token == "ex:e")
                )),
            "{:#?}",
            graphql.losses
        );
    }
    // The same enumeration through SHACL sh:in.
    let (compilation, _) = compile_both(
        "ex:AShape a sh:NodeShape ; sh:targetClass ex:A ;
            sh:property [ sh:path ex:e ; sh:in ( \"x\" \"y\" ) ] .",
        "",
        SchemaSurfaceMode::ShapedOnly,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let graphql = emit_graphql(&compilation.compiled, &graphql_config())
        .expect("an sh:in enumeration is a GraphQL enum");
    let sdl = std::str::from_utf8(&graphql.artifacts[GRAPHQL_SCHEMA_PATH]).expect("UTF-8");
    assert!(sdl.contains("enum "), "{sdl}");
}

/// A universal domain inherited through an inverse includes shape-only classes.
/// Reusing the field preserves both document views and their language projections.
#[test]
fn inverse_universal_domain_shares_an_optional_field_across_classes() {
    let (compilation, _) = compile_both(
        "ex:Target a sh:NodeShape ; sh:targetClass ex:A .",
        "ex:B a owl:Class .
         ex:ontology-Field1 a owl:Class .
         ex:OntologyField2 a owl:Class .
         ex:impossible a owl:ObjectProperty, owl:FunctionalProperty ; rdfs:range owl:Nothing .
         ex:tag a owl:ObjectProperty ; owl:inverseOf ex:taggedBy .
         ex:taggedBy a owl:ObjectProperty ; rdfs:range owl:Thing .",
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let compiled = &compilation.compiled;
    let schema = purrdf_lex::json::read(&compiled.schema_json).expect("JSON Schema");
    let api = purrdf_lex::json::read(&compiled.openapi_json).expect("OpenAPI");
    let defs = &schema["$defs"];
    let reference = defs["A"]["properties"]["ex:tag"]["$ref"]
        .as_str()
        .expect("shared field");
    let key = reference.strip_prefix("#/$defs/").expect("local reference");
    assert!(!matches!(key, "OntologyField1" | "OntologyField2"));
    assert!(defs[key]["anyOf"].as_array().is_some());
    for class in ["A", "B", "ontology-Field1", "OntologyField2"] {
        assert_eq!(defs[class]["properties"]["ex:impossible"], false);
        assert_eq!(
            defs[class]["properties"]["ex:tag"]["$ref"].as_str(),
            Some(reference)
        );
        let components = &api["components"]["schemas"];
        let pointer = format!("#/components/schemas/{key}");
        assert_eq!(
            components[class]["properties"]["ex:tag"]["$ref"].as_str(),
            Some(pointer.as_str())
        );
        assert!(components[key]["anyOf"].as_array().is_some());
    }
    let node = purrdf_lex::json::write_compact(&defs["Node"]);
    assert!(!node.contains(reference));
    emit_typescript(compiled, &typescript_config()).expect("shared field TypeScript");
    emit_graphql(compiled, &graphql_config()).expect("shared field GraphQL");
    let linkml = emit_linkml(compiled, &linkml_config()).expect("shared field LinkML");
    let document = linkml.document.as_value();
    assert_eq!(document["slots"]["ex:tag"]["required"], false);
    assert_eq!(document["slots"]["ex:tag"]["alias"], "ex:tag");
    for class in ["A", "B"] {
        let slots = document["classes"][class]["slots"]
            .as_array()
            .expect("shared slots");
        assert!(slots.iter().any(|slot| slot == "ex:tag"));
        assert!(
            document["classes"][class]["attributes"]
                .get("ex:tag")
                .is_none()
        );
    }
    emit_pydantic(compiled, &pydantic_config()).expect("shared field Pydantic");
}

fn coverage_cell<'a>(
    compilation: &'a purrdf_shapes::SchemaCompilation,
    property_iri: &str,
    class_iri: &str,
) -> &'a SchemaClassPropertyCoverage {
    compilation
        .coverage
        .properties
        .iter()
        .find(|property| property.property_iri == property_iri)
        .expect("property coverage")
        .classes
        .iter()
        .find(|class| class.class_iri == class_iri)
        .expect("class coverage")
}

#[test]
fn every_schema_cell_that_admits_xml_reports_unchecked_representation() {
    let ontology = "ex:C a owl:Class . ex:p a owl:DatatypeProperty .";
    for (why, shape, source, mode) in [
        (
            "unconstrained OWL",
            "",
            ontology,
            SchemaSurfaceMode::OntologyComplete,
        ),
        (
            "XML range",
            "",
            "ex:C a owl:Class . ex:p a owl:DatatypeProperty ; rdfs:range rdf:XMLLiteral .",
            SchemaSurfaceMode::OntologyComplete,
        ),
        (
            "literal range",
            "",
            "ex:C a owl:Class . ex:p a owl:DatatypeProperty ; rdfs:range rdfs:Literal .",
            SchemaSurfaceMode::OntologyComplete,
        ),
        (
            "shape-owned unconstrained",
            "ex:S a sh:NodeShape ; sh:targetClass ex:C ; sh:property [ sh:path ex:p ] .",
            ontology,
            SchemaSurfaceMode::OntologyComplete,
        ),
        (
            "shape-owned XML",
            "ex:S a sh:NodeShape ; sh:targetClass ex:C ; sh:property [ sh:path ex:p ; sh:datatype rdf:XMLLiteral ] .",
            ontology,
            SchemaSurfaceMode::OntologyComplete,
        ),
        (
            "shaped-only XML",
            "ex:S a sh:NodeShape ; sh:targetClass ex:C ; sh:property [ sh:path ex:p ; sh:datatype rdf:XMLLiteral ] .",
            ontology,
            SchemaSurfaceMode::ShapedOnly,
        ),
        (
            "one XML alternative",
            "ex:S a sh:NodeShape ; sh:targetClass ex:C ; sh:property [ sh:path ex:p ; sh:or ( [ sh:datatype xsd:string ] [ sh:datatype rdf:XMLLiteral ] ) ] .",
            ontology,
            SchemaSurfaceMode::OntologyComplete,
        ),
        (
            "custom-severity exclusion is dropped",
            "ex:S a sh:NodeShape ; sh:targetClass ex:C ; sh:property [ sh:path ex:p ; sh:datatype xsd:string ; sh:severity ex:Advisory ] .",
            ontology,
            SchemaSurfaceMode::OntologyComplete,
        ),
        (
            "member custom-severity exclusion is dropped",
            "ex:S a sh:NodeShape ; sh:targetClass ex:C ; sh:property [ sh:path ex:p ; sh:node [ sh:datatype xsd:string ; sh:severity ex:Advisory ] ] .",
            ontology,
            SchemaSurfaceMode::OntologyComplete,
        ),
        (
            "annotated exclusion is dropped",
            "ex:S a sh:NodeShape ; sh:targetClass ex:C ; sh:property [ sh:path ex:p ; sh:datatype xsd:string {| sh:severity ex:Advisory |} ] .",
            ontology,
            SchemaSurfaceMode::OntologyComplete,
        ),
        (
            "computed-default exclusion is dropped",
            "ex:S a sh:NodeShape ; sh:targetClass ex:C ; sh:property [ sh:path ex:p ; sh:datatype xsd:string ; sh:defaultValue \"computed\" ] .",
            ontology,
            SchemaSurfaceMode::OntologyComplete,
        ),
        (
            "deactivated exclusion",
            "ex:S a sh:NodeShape ; sh:targetClass ex:C ; sh:property [ sh:path ex:p ; sh:datatype xsd:string ; sh:deactivated true ] .",
            ontology,
            SchemaSurfaceMode::OntologyComplete,
        ),
    ] {
        let (compilation, _) = compile_both(
            shape,
            source,
            mode,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        );
        let cell = coverage_cell(&compilation, &iri("p"), &iri("C"));
        assert_eq!(
            cell.precision,
            SchemaCoveragePrecision::RepresentationApproximation,
            "{why}"
        );
        for lexical in ["<p>balanced</p>", "<p>unclosed"] {
            let data = format!("ex:node a ex:C ; ex:p \"{lexical}\"^^rdf:XMLLiteral .");
            assert!(
                accepts(&compilation.compiled.schema_json, "C", &data, "node"),
                "{why}: the actual validator admits {lexical}, so the cell cannot promise exact XML lexical judgement"
            );
        }
    }
}

#[test]
fn public_member_count_shapes_do_not_claim_an_xml_exclusion() {
    use purrdf_shapes::shapes::Constraint;

    for (legal, malformed) in [
        ("sh:node [ ]", "sh:node [ sh:maxCount 0 ]"),
        ("sh:and ( [ ] )", "sh:and ( [ sh:maxCount 0 ] )"),
        ("sh:or ( [ ] )", "sh:or ( [ sh:maxCount 0 ] )"),
    ] {
        let declaration = |constraint: &str| {
            format!(
                "ex:S a sh:NodeShape ; sh:targetClass ex:C ; \
                 sh:property [ sh:path ex:p ; {constraint} ] ."
            )
        };
        assert!(
            from_dataset(&parse(&declaration(malformed))).is_err(),
            "the SHACL 1.2 parser must retain its malformed-node-count refusal"
        );
        // The public Shapes API can construct this value directly. Its compiler
        // drops the member count, so the original typed producer must not use
        // that dropped field to claim an exact XML exclusion.
        let mut typed = shapes(&declaration(legal));
        let root = typed
            .node_shapes
            .iter()
            .find(|shape| !shape.targets.is_empty())
            .expect("targeted node shape");
        let property = turtle::properties(&typed, root).next().unwrap();
        let member_id = match property.constraints.first() {
            Some(Constraint::Node(member)) => member.id.clone(),
            Some(Constraint::And(members) | Constraint::Or(members)) => members[0].id.clone(),
            other => panic!("expected the actual member constraint: {other:?}"),
        };
        let mut definitions: Vec<_> = typed.owner.definitions().cloned().collect();
        let member = definitions
            .iter_mut()
            .find(|shape| shape.id == member_id)
            .unwrap();
        member.constraints.push(Constraint::MaxCount(0));
        typed.owner = purrdf_shapes::shapes::ModelOwner::from_definitions(definitions).unwrap();
        for root in &mut typed.node_shapes {
            root.owner = Some(Arc::clone(&typed.owner));
        }
        let ontology = parse("ex:C a owl:Class . ex:p a owl:DatatypeProperty .");
        let (compilation, _) = compile_shapes(
            &typed,
            &ontology,
            &namespaces(),
            SchemaSurfaceMode::OntologyComplete,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        );
        let cell = coverage_cell(&compilation, &iri("p"), &iri("C"));
        assert_eq!(
            cell.precision,
            SchemaCoveragePrecision::RepresentationApproximation,
            "the public member count has no emitted exclusion"
        );
        for lexical in ["<p>balanced</p>", "<p>unclosed"] {
            let data = format!("ex:node a ex:C ; ex:p \"{lexical}\"^^rdf:XMLLiteral .");
            assert!(
                accepts(&compilation.compiled.schema_json, "C", &data, "node"),
                "the actual emitted member schema admits unchecked XML"
            );
        }
    }
}

#[test]
fn xml_exclusion_controls_keep_their_exact_shape_coverage() {
    for constraint in [
        "sh:datatype xsd:string",
        "sh:nodeKind sh:IRI",
        "sh:maxCount 0",
        "sh:in ( \"allowed\" )",
        "sh:languageIn ( \"en\" )",
        "sh:node [ sh:datatype xsd:string ]",
        "sh:severity ex:Advisory ; sh:datatype xsd:string {| sh:severity sh:Violation |}",
    ] {
        let shape = format!(
            "ex:S a sh:NodeShape ; sh:targetClass ex:C ; sh:property [ sh:path ex:p ; {constraint} ] ."
        );
        let (compilation, _) = compile_both(
            &shape,
            "ex:C a owl:Class . ex:p a owl:DatatypeProperty .",
            SchemaSurfaceMode::OntologyComplete,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        );
        let cell = coverage_cell(&compilation, &iri("p"), &iri("C"));
        assert_eq!(
            cell.precision,
            SchemaCoveragePrecision::Exact,
            "{constraint}: this cell excludes XML"
        );
        for lexical in ["<p>balanced</p>", "<p>unclosed"] {
            let data = format!("ex:node a ex:C ; ex:p \"{lexical}\"^^rdf:XMLLiteral .");
            assert!(
                !accepts(&compilation.compiled.schema_json, "C", &data, "node"),
                "{constraint}: XML is excluded"
            );
        }
        if constraint == "sh:maxCount 0" {
            assert!(
                accepts(
                    &compilation.compiled.schema_json,
                    "C",
                    "ex:node a ex:C .",
                    "node"
                ),
                "the actual zero-value neighbor conforms"
            );
            for data in [
                "ex:node a ex:C ; ex:p \"allowed\" .",
                "ex:node a ex:C ; ex:p \"first\", \"second\" .",
            ] {
                assert!(
                    !accepts(&compilation.compiled.schema_json, "C", data, "node"),
                    "maxCount=0 rejects ordinary single and multiple values too"
                );
            }
        }
    }
}

#[test]
fn an_external_shape_cell_reports_xml_approximation_at_its_actual_validator() {
    let class = "https://example.org/external/External";
    let namespaces = Namespaces::new(
        "ex",
        &[
            ("ex".to_owned(), EX.to_owned()),
            ("ext".to_owned(), "https://example.org/external/".to_owned()),
        ],
    )
    .expect("both class vocabularies are explicitly caller supplied");
    let shape = format!(
        "ex:S a sh:NodeShape ; sh:targetClass <{class}> ; \
         sh:property [ sh:path ex:p ; sh:datatype rdf:XMLLiteral ] ."
    );
    let (compilation, _) = compile_shapes(
        &shapes(&shape),
        &parse(""),
        &namespaces,
        SchemaSurfaceMode::ShapedOnly,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let cell = coverage_cell(&compilation, &iri("p"), class);
    assert_eq!(cell.status, SchemaCoverageStatus::HasShape);
    assert_eq!(
        cell.precision,
        SchemaCoveragePrecision::RepresentationApproximation
    );
    let definition_key = namespaces.def_key(class);
    let definition = purrdf_lex::json_pointer::escape_token(&definition_key);
    for lexical in ["<p>balanced</p>", "<p>unclosed"] {
        let data = format!("ex:node a <{class}> ; ex:p \"{lexical}\"^^rdf:XMLLiteral .");
        assert!(
            accepts_with_namespaces(
                &compilation.compiled.schema_json,
                &namespaces,
                &definition,
                &data,
                "node"
            ),
            "the emitted external definition admits unchecked XML, so its precision cannot be exact"
        );
    }
}

/// Whether `subject` is a JSON Pointer whose leading tokens are `prefix`.
fn has_pointer_prefix(subject: &purrdf_core::LossSubject, prefix: &[&str]) -> bool {
    matches!(subject, purrdf_core::LossSubject::Pointer(tokens)
        if tokens.len() >= prefix.len() && tokens.iter().zip(prefix).all(|(a, b)| a == b))
}

/// The reverse importer reads a shared field as the property it stands for:
/// an optional multivalued property stays unbounded, no class is invented for
/// the generated definition, and a real class that has the generated spelling
/// stays a class.
#[test]
fn shared_field_definitions_import_as_property_schemas_not_classes() {
    for (real_class, range) in [
        ("", "rdf:langString"),
        ("", "ex:Target"),
        ("ex:OntologyField1 a owl:Class .", "rdf:langString"),
    ] {
        let (compilation, _) = compile_both(
            "ex:Target a sh:NodeShape ; sh:targetClass ex:Target .",
            &format!(
                "ex:A a owl:Class . ex:B a owl:Class . ex:Target a owl:Class . {real_class}
                 ex:tag a owl:ObjectProperty ; rdfs:range {range} ."
            ),
            SchemaSurfaceMode::OntologyComplete,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        );
        let schema = purrdf_lex::json::read(&compilation.compiled.schema_json).expect("schema");
        let shared = schema["$defs"]["A"]["properties"]["ex:tag"]["$ref"]
            .as_str()
            .unwrap_or_else(|| {
                panic!(
                    "{range} must be shared: {}",
                    compilation.compiled.schema_json
                )
            });
        assert!(
            real_class.is_empty() || shared != "#/$defs/OntologyField1",
            "{real_class}"
        );
        let imported =
            purrdf_shapes::import_compiled_schema(&compilation.compiled, &import_config())
                .expect("import");
        let class_names: Vec<String> = imported
            .shapes
            .node_shapes
            .iter()
            .map(|shape| shape.id.to_string())
            .collect();
        let has_generated_class = class_names
            .iter()
            .any(|name| name.contains("OntologyField") && real_class.is_empty());
        assert!(!has_generated_class, "{class_names:?}");
        assert_eq!(
            class_names
                .iter()
                .any(|name| name.contains("OntologyField1")),
            !real_class.is_empty(),
            "{class_names:?}"
        );
        for shape in &imported.shapes.node_shapes {
            for property in &shape.property_shapes {
                let constraints = format!("{:?}", property.constraints);
                assert!(!constraints.contains("MaxCount"), "{constraints}");
                assert!(!constraints.contains("OntologyField"), "{constraints}");
            }
        }
    }
}

/// A generated shared field definition that emits as a LinkML class (a
/// functional language-string field has only object alternatives) does not
/// become a class on reverse import, and a real class with the generated
/// spelling still does.
#[test]
fn linkml_shared_field_definitions_import_as_property_schemas_not_classes() {
    for real_class in ["", "ex:OntologyField1 a owl:Class ."] {
        let (compilation, _) = compile_both(
            "ex:Target a sh:NodeShape ; sh:targetClass ex:Target .",
            &format!(
                "ex:A a owl:Class . ex:B a owl:Class . ex:Target a owl:Class . {real_class}
                 ex:tag a owl:ObjectProperty, owl:FunctionalProperty ; rdfs:range rdf:langString ."
            ),
            SchemaSurfaceMode::OntologyComplete,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        );
        let linkml = emit_linkml(&compilation.compiled, &linkml_config()).expect("LinkML emits");
        let imported = purrdf_shapes::import_linkml_package(&linkml, &import_config())
            .expect("LinkML reads back");
        let generated_classes = imported
            .shapes
            .node_shapes
            .iter()
            .filter(|shape| shape.id.to_string().contains("OntologyField"))
            .count();
        assert_eq!(
            generated_classes,
            usize::from(!real_class.is_empty()),
            "{real_class:?}"
        );
    }
}

/// Import reads a shared property definition at every use. A caller's limit on
/// the schema nodes those uses read refuses an artifact that expands past it,
/// and reads the same definition used less.
#[test]
fn shared_definition_expansion_is_bounded_by_the_configured_limit() {
    let (compilation, _) = compile_both(
        "ex:Target a sh:NodeShape ; sh:targetClass ex:Target .",
        "ex:A a owl:Class . ex:B a owl:Class . ex:Target a owl:Class .
         ex:tag a owl:ObjectProperty ; rdfs:range ex:Target .",
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let base = purrdf_lex::json::read(&compilation.compiled.schema_json).expect("schema");
    let key = base["$defs"]["A"]["properties"]["ex:tag"]["$ref"]
        .as_str()
        .and_then(|reference| reference.strip_prefix("#/$defs/"))
        .expect("shared field")
        .to_owned();
    let members = (0..2100)
        .map(|index| format!("\"v{index}\""))
        .collect::<Vec<_>>()
        .join(",");
    let body = purrdf_lex::json::read(&format!("{{\"enum\":[{members}]}}")).expect("body");
    let reference =
        purrdf_lex::json::read(&format!("{{\"$ref\":\"#/$defs/{key}\"}}")).expect("reference");
    let limited = import_config().with_shared_expansion_limit(1_000_000);
    let import = |uses: usize| {
        let mut document = base.clone();
        document["$defs"][key.as_str()] = body.clone();
        for index in 0..uses {
            document["$defs"]["A"]["properties"][format!("ex:p{index}").as_str()] =
                reference.clone();
        }
        let text = purrdf_lex::json::write_compact(&document);
        purrdf_shapes::import_json_schema(&text, &limited)
    };
    let refused = import(2100).expect_err("4.4 million expanded nodes exceed the limit");
    assert!(
        refused.to_string().contains("configured limit of 1000000"),
        "{refused}"
    );
    import(100).expect("210 thousand expanded nodes fit the limit");
}

/// An `enum` definition is copied into the `sh:in` list of every property that
/// references it, so `u` uses of `m` members build `u * m` terms from input of
/// size about `u + m`. The configured enumeration limit refuses the input whose
/// copies pass it and admits one whose copies fit, with the same enumeration.
#[test]
fn enumeration_expansion_is_bounded_by_the_configured_limit() {
    let (compilation, _) = compile_both(
        "ex:Target a sh:NodeShape ; sh:targetClass ex:Target .",
        "ex:A a owl:Class . ex:Target a owl:Class .",
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let base = purrdf_lex::json::read(&compilation.compiled.schema_json).expect("schema");
    let members = (0..1000)
        .map(|index| format!("\"v{index}\""))
        .collect::<Vec<_>>()
        .join(",");
    let body = purrdf_lex::json::read(&format!("{{\"enum\":[{members}]}}")).expect("body");
    let reference = purrdf_lex::json::read("{\"$ref\":\"#/$defs/Colors\"}").expect("reference");
    let limited = import_config().with_enumeration_expansion_limit(50_000);
    let import = |uses: usize| {
        let mut document = base.clone();
        document["$defs"]["Colors"] = body.clone();
        for index in 0..uses {
            document["$defs"]["A"]["properties"][format!("ex:p{index}").as_str()] =
                reference.clone();
        }
        let text = purrdf_lex::json::write_compact(&document);
        purrdf_shapes::import_json_schema(&text, &limited)
    };
    let refused = import(51).expect_err("51 thousand copied members exceed the limit");
    use purrdf_hash::error::ErrorValue;
    let fields = purrdf_testkit::error_capture::Capture::read(&refused);
    assert_eq!(fields.code, "schema-import-expansion");
    assert!(matches!(fields.field("key"), ErrorValue::Text("Colors")));
    assert!(matches!(
        fields.field("dimension"),
        ErrorValue::Code("enumeration-members")
    ));
    assert!(matches!(
        fields.field("limit"),
        ErrorValue::Unsigned(50_000)
    ));
    assert!(matches!(fields.field("remaining"), ErrorValue::Unsigned(0)));
    assert!(matches!(
        fields.field("requested"),
        ErrorValue::Unsigned(1_000)
    ));
    assert!(
        refused.to_string().contains("configured limit of 50000"),
        "{refused}"
    );
    import(50).expect("50 thousand copied members fit the limit");
}

/// The compiler's own output for a many-class ontology imports under the default
/// configuration: 28 domainless non-functional string properties, each a shared
/// definition used by a thousand classes, expand to millions of schema nodes. A
/// caller limit below that total refuses the same artifact.
#[test]
fn a_many_class_ontology_imports_with_its_shared_fields_expanded() {
    let classes = (0..1000)
        .map(|index| format!("ex:C{index} a owl:Class ."))
        .collect::<Vec<_>>()
        .join("\n");
    let properties = (0..28)
        .map(|index| format!("ex:p{index} a owl:DatatypeProperty ; rdfs:range xsd:string ."))
        .collect::<Vec<_>>()
        .join("\n");
    let (compilation, _) = compile_both(
        "",
        &format!("{classes}\n{properties}"),
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let schema = purrdf_lex::json::read(&compilation.compiled.schema_json).expect("schema");
    assert!(
        schema["$defs"]["C0"]["properties"]["ex:p0"]["$ref"]
            .as_str()
            .is_some(),
        "the properties are shared"
    );
    let limited = import_config().with_shared_expansion_limit(4_000_000);
    let refused = purrdf_shapes::import_compiled_schema(&compilation.compiled, &limited)
        .expect_err("the uses read pass four million schema nodes");
    assert!(
        refused.to_string().contains("configured limit of 4000000"),
        "{refused}"
    );
    let imported = purrdf_shapes::import_compiled_schema(&compilation.compiled, &import_config())
        .expect("the compiler's output imports");
    let uses: usize = imported
        .shapes
        .node_shapes
        .iter()
        .map(|shape| shape.property_shapes.len())
        .sum();
    assert!(uses >= 28_000, "{uses}");
}

/// A caller whose primary namespace differs from the compiling one still reads
/// a shared multivalued field as its property schema: no class, no single-value
/// cardinality.
#[test]
fn shared_fields_import_under_a_different_primary_namespace() {
    let (compilation, _) = compile_both(
        "ex:Target a sh:NodeShape ; sh:targetClass ex:Target .",
        "ex:A a owl:Class . ex:B a owl:Class . ex:Target a owl:Class .
         ex:tag a owl:ObjectProperty ; rdfs:range ex:Target .",
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let schema = purrdf_lex::json::read(&compilation.compiled.schema_json).expect("schema");
    assert!(
        schema["$defs"]["A"]["properties"]["ex:tag"]["$ref"]
            .as_str()
            .is_some()
    );
    let other = Namespaces::new(
        "ex",
        &[("ex".to_owned(), "https://example.org/other/".to_owned())],
    )
    .expect("namespace config");
    let xsd = |local: &str| format!("http://www.w3.org/2001/XMLSchema#{local}");
    let config = purrdf_shapes::SchemaImportConfig::new(
        other,
        purrdf_shapes::SchemaDatatypeMap::new(
            xsd("string"),
            xsd("boolean"),
            xsd("integer"),
            xsd("decimal"),
            xsd("dateTime"),
            xsd("date"),
            xsd("time"),
            xsd("anyURI"),
        )
        .expect("datatype map"),
    );
    let imported =
        purrdf_shapes::import_compiled_schema(&compilation.compiled, &config).expect("import");
    for shape in &imported.shapes.node_shapes {
        assert!(
            !shape.id.to_string().contains("OntologyField"),
            "{}",
            shape.id
        );
        for property in &shape.property_shapes {
            let constraints = format!("{:?}", property.constraints);
            assert!(!constraints.contains("MaxCount"), "{constraints}");
            assert!(!constraints.contains("OntologyField"), "{constraints}");
        }
    }
}

fn import_config() -> purrdf_shapes::SchemaImportConfig {
    let xsd = |local: &str| format!("http://www.w3.org/2001/XMLSchema#{local}");
    purrdf_shapes::SchemaImportConfig::new(
        namespaces(),
        purrdf_shapes::SchemaDatatypeMap::new(
            xsd("string"),
            xsd("boolean"),
            xsd("integer"),
            xsd("decimal"),
            xsd("dateTime"),
            xsd("date"),
            xsd("time"),
            xsd("anyURI"),
        )
        .expect("datatype map"),
    )
}

/// A generated shared field definition takes a free GraphQL type name when the
/// caller's fallback scalar has its spelling, and a neighbouring fallback name
/// emits unchanged.
#[test]
fn shared_field_definition_avoids_the_fallback_scalar_name() {
    let (compilation, _) = compile_both(
        "ex:Target a sh:NodeShape ; sh:targetClass ex:A .",
        "ex:B a owl:Class .
         ex:label a owl:DatatypeProperty, owl:FunctionalProperty ; rdfs:range rdf:langString .",
        SchemaSurfaceMode::OntologyComplete,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    );
    let schema = purrdf_lex::json::read(&compilation.compiled.schema_json).expect("schema");
    assert_eq!(
        schema["$defs"]["A"]["properties"]["ex:label"]["$ref"].as_str(),
        Some("#/$defs/OntologyField1"),
        "{}",
        compilation.compiled.schema_json
    );
    for fallback in ["OntologyField1", "RdfValue"] {
        let config = GraphqlConfig::new(
            "ExampleOntology",
            "Example GraphQL package.",
            "Example GraphQL module.",
            fallback,
        )
        .expect("GraphQL config");
        let package = emit_graphql(&compilation.compiled, &config)
            .unwrap_or_else(|error| panic!("{fallback}: {error}"));
        let sdl = std::str::from_utf8(&package.artifacts[GRAPHQL_SCHEMA_PATH]).expect("UTF-8");
        assert_eq!(
            sdl.matches(&format!("scalar {fallback}\n")).count(),
            1,
            "{sdl}"
        );
    }
}
