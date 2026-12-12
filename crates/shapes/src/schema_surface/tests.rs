// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::*;
use crate::json_schema::Namespaces;
use crate::shapes::from_dataset;

const PREFIXES: &str = r"
    @prefix ex: <https://example.org/schema/> .
    @prefix ext: <https://external.example/vocab/> .
    @prefix sh: <http://www.w3.org/ns/shacl#> .
    @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
    @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
    @prefix owl: <http://www.w3.org/2002/07/owl#> .
    @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
";

fn namespaces() -> Namespaces {
    Namespaces::new(
        "ex",
        &[("ex".to_owned(), "https://example.org/schema/".to_owned())],
    )
    .expect("test namespace")
}

fn surface(
    shapes_body: &str,
    ontology_body: &str,
    mode: SchemaSurfaceMode,
) -> Result<SchemaSurface, SchemaCompileError> {
    let shape_dataset =
        crate::text_ingest::parse_turtle_to_dataset(&format!("{PREFIXES}{shapes_body}"), None)
            .expect("shape Turtle");
    let shapes = from_dataset(&shape_dataset).expect("shape graph");
    let ontology =
        crate::text_ingest::parse_turtle_to_dataset(&format!("{PREFIXES}{ontology_body}"), None)
            .expect("ontology Turtle");
    build(&SchemaCompileRequest::new(
        &shapes,
        &namespaces(),
        ontology.as_ref(),
        mode,
    ))
}

/// Whether `ex:x` in `data` validates against `#/$defs/A` of the schema
/// compiled from `ontology_body` (no shapes, ontology-complete).
fn accepts_data(ontology_body: &str, data: &str) -> bool {
    use purrdf_lex::json::Value;
    let shapes =
        from_dataset(&crate::text_ingest::parse_turtle_to_dataset(PREFIXES, None).expect("shapes"))
            .expect("shape graph");
    let ontology =
        crate::text_ingest::parse_turtle_to_dataset(&format!("{PREFIXES}{ontology_body}"), None)
            .expect("ontology Turtle");
    let compiled = crate::json_schema::compile_schema(
        &SchemaCompileRequest::new(
            &shapes,
            &namespaces(),
            ontology.as_ref(),
            SchemaSurfaceMode::OntologyComplete,
        ),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect("compiles");
    let data = crate::text_ingest::parse_turtle_to_dataset(&format!("{PREFIXES}{data}"), None)
        .expect("data Turtle");
    let projected = crate::instance::project_graph(&data, &namespaces());
    let node = projected["@graph"]
        .as_array()
        .expect("@graph")
        .iter()
        .find(|node| node["@id"] == format!("{EXS}x").as_str())
        .expect("ex:x is projected")
        .clone();
    let metaschemas = purrdf_jsonschema::Metaschemas::new(
        purrdf_testkit::jsonschema_metaschemas::DRAFT_2020_12
            .iter()
            .map(|&(uri, text)| {
                let document: Value = purrdf_lex::json::read(text).expect("meta-schema");
                (uri, document)
            }),
    )
    .expect("meta-schemas");
    let schema: Value =
        purrdf_lex::json::read(&compiled.compiled.schema_json).expect("schema JSON");
    let mut registry = purrdf_jsonschema::Registry::with_metaschemas(&metaschemas);
    registry
        .add_resource("mem:///s.json", schema)
        .expect("registers");
    registry
        .compile("mem:///s.json#/$defs/A")
        .expect("compiles")
        .is_valid(&node)
        .expect("evaluates")
}

fn property<'a>(surface: &'a SchemaSurface, iri: &str) -> &'a SchemaPropertyCoverage {
    surface
        .report
        .properties
        .iter()
        .find(|property| property.property_iri == iri)
        .expect("catalogued property")
}

fn class_status(
    surface: &SchemaSurface,
    property_iri: &str,
    class_iri: &str,
) -> SchemaCoverageStatus {
    property(surface, property_iri)
        .classes
        .iter()
        .find(|row| row.class_iri == class_iri)
        .expect("class coverage row")
        .status
}

#[test]
fn full_surface_catalogs_only_schema_properties_and_applies_domains() {
    let surface = surface(
        r"
            ex:PersonShape a sh:NodeShape ;
                sh:targetClass ex:Person ;
                sh:property [ sh:path ex:name ; sh:datatype xsd:string ] .
        ",
        r#"
            ex:Agent a owl:Class .
            ex:Person a owl:Class ; rdfs:subClassOf ex:Agent .
            ex:Message a owl:Class .

            ex:resentDate a owl:DatatypeProperty ;
                rdfs:domain ex:Message ; rdfs:range xsd:dateTime .
            ex:identifier a owl:DatatypeProperty, owl:FunctionalProperty ;
                rdfs:domain ex:Agent ; rdfs:range rdfs:Literal .
            ex:tag a rdf:Property .
            ext:externalOnly a owl:DatatypeProperty ; rdfs:range xsd:string .

            ex:instance ex:incidental "not a declaration" .
        "#,
        SchemaSurfaceMode::OntologyComplete,
    )
    .expect("complete surface");

    let catalog: BTreeSet<&str> = surface
        .report
        .properties
        .iter()
        .map(|property| property.property_iri.as_str())
        .collect();
    assert!(catalog.contains("https://example.org/schema/resentDate"));
    assert!(catalog.contains("https://example.org/schema/identifier"));
    assert!(catalog.contains("https://example.org/schema/tag"));
    assert!(catalog.contains("https://example.org/schema/name"));
    assert!(catalog.contains("https://external.example/vocab/externalOnly"));
    assert!(!catalog.contains("https://example.org/schema/incidental"));

    assert_eq!(
        class_status(
            &surface,
            "https://example.org/schema/resentDate",
            "https://example.org/schema/Message"
        ),
        SchemaCoverageStatus::IncludedUnshaped
    );
    assert_eq!(
        class_status(
            &surface,
            "https://example.org/schema/resentDate",
            "https://example.org/schema/Person"
        ),
        SchemaCoverageStatus::ExcludedDomain
    );
    assert_eq!(
        class_status(
            &surface,
            "https://example.org/schema/identifier",
            "https://example.org/schema/Person"
        ),
        SchemaCoverageStatus::IncludedUnshaped,
        "subclasses satisfy inherited domain membership"
    );
    assert_eq!(
        class_status(
            &surface,
            "https://example.org/schema/name",
            "https://example.org/schema/Person"
        ),
        SchemaCoverageStatus::HasShape
    );
    assert_eq!(
        property(&surface, "https://external.example/vocab/externalOnly").outcomes,
        vec![SchemaCoverageStatus::ExcludedNamespace]
    );

    assert!(!surface.classes["https://example.org/schema/Person"].synthesized_open);
    assert!(surface.classes["https://example.org/schema/Agent"].synthesized_open);
    assert!(surface.classes["https://example.org/schema/Message"].synthesized_open);
    let identifier = &surface.classes["https://example.org/schema/Person"].properties["https://example.org/schema/identifier"];
    assert!(identifier.functional);
    assert_eq!(identifier.kind, OntologyPropertyKind::Datatype);
}

#[test]
fn shaped_only_reports_exclusion_and_creates_no_carrier_classes() {
    let surface = surface(
        r"
            ex:PersonShape a sh:NodeShape ; sh:targetClass ex:Person ;
                sh:property [ sh:path ex:name ] .
        ",
        r"
            ex:Person a owl:Class .
            ex:Message a owl:Class .
            ex:resentMessageId a owl:DatatypeProperty ;
                rdfs:domain ex:Message ; rdfs:range rdfs:Literal .
        ",
        SchemaSurfaceMode::ShapedOnly,
    )
    .expect("shaped surface");
    assert_eq!(
        surface.classes.keys().cloned().collect::<Vec<_>>(),
        vec!["https://example.org/schema/Person"]
    );
    assert_eq!(
        property(&surface, "https://example.org/schema/resentMessageId").outcomes,
        vec![SchemaCoverageStatus::ExcludedShapedOnly]
    );
}

#[test]
fn closed_shape_excludes_unshaped_property_but_ignored_property_is_admitted() {
    let surface = surface(
        r"
            ex:PersonShape a sh:NodeShape ; sh:targetClass ex:Person ;
                sh:closed true ; sh:ignoredProperties ( ex:allowed ) ;
                sh:property [ sh:path ex:name ] .
        ",
        r"
            ex:Person a owl:Class .
            ex:blocked a owl:DatatypeProperty ; rdfs:domain ex:Person .
            ex:allowed a owl:DatatypeProperty ; rdfs:domain ex:Person .
        ",
        SchemaSurfaceMode::OntologyComplete,
    )
    .expect("closed surface");
    assert_eq!(
        class_status(
            &surface,
            "https://example.org/schema/blocked",
            "https://example.org/schema/Person"
        ),
        SchemaCoverageStatus::ExcludedClosedShape
    );
    assert_eq!(
        class_status(
            &surface,
            "https://example.org/schema/allowed",
            "https://example.org/schema/Person"
        ),
        SchemaCoverageStatus::IncludedUnshaped
    );
}

#[test]
fn subproperty_equivalence_and_inverse_propagate_in_defined_directions() {
    let surface = surface(
        "",
        r"
            ex:Agent a owl:Class .
            ex:Document a owl:Class .
            ex:parent a owl:ObjectProperty, owl:FunctionalProperty ;
                rdfs:domain ex:Agent ; rdfs:range ex:Document .
            ex:child a owl:ObjectProperty ; rdfs:subPropertyOf ex:parent .
            ex:alias a owl:ObjectProperty ; owl:equivalentProperty ex:child .
            ex:inverse a owl:ObjectProperty ; owl:inverseOf ex:parent .
            ex:reverseUnique a owl:InverseFunctionalProperty ;
                rdfs:domain ex:Agent ; rdfs:range ex:Document .
        ",
        SchemaSurfaceMode::OntologyComplete,
    )
    .expect("relation surface");
    for property_iri in [
        "https://example.org/schema/parent",
        "https://example.org/schema/child",
        "https://example.org/schema/alias",
    ] {
        assert!(
            surface.classes["https://example.org/schema/Agent"].properties[property_iri].functional
        );
    }
    assert!(
        surface.classes["https://example.org/schema/Document"]
            .properties
            .contains_key("https://example.org/schema/inverse"),
        "inverse swaps the parent's range into its domain"
    );
    assert!(
        !surface.classes["https://example.org/schema/Agent"].properties
            ["https://example.org/schema/reverseUnique"]
            .functional,
        "inverse-functional does not select a scalar value representation"
    );
}

#[test]
fn multiple_domains_are_conjunctive_and_union_domain_is_disjunctive() {
    let surface = surface(
        "",
        r"
            ex:A a owl:Class .
            ex:B a owl:Class .
            ex:AB a owl:Class ; rdfs:subClassOf ex:A, ex:B .
            ex:both a rdf:Property ; rdfs:domain ex:A, ex:B .
            ex:either a rdf:Property ; rdfs:domain [
                owl:unionOf ( ex:A ex:B )
            ] .
        ",
        SchemaSurfaceMode::OntologyComplete,
    )
    .expect("expression surface");
    assert_eq!(
        class_status(
            &surface,
            "https://example.org/schema/both",
            "https://example.org/schema/A"
        ),
        SchemaCoverageStatus::ExcludedDomain
    );
    assert_eq!(
        class_status(
            &surface,
            "https://example.org/schema/both",
            "https://example.org/schema/AB"
        ),
        SchemaCoverageStatus::IncludedUnshaped
    );
    for class in ["A", "B", "AB"] {
        assert_eq!(
            class_status(
                &surface,
                "https://example.org/schema/either",
                &format!("https://example.org/schema/{class}")
            ),
            SchemaCoverageStatus::IncludedUnshaped
        );
    }
}

#[test]
fn hierarchy_cycles_are_legal_and_preserve_domain_membership() {
    let surface = surface(
        "",
        r"
            ex:A a owl:Class ; rdfs:subClassOf ex:B .
            ex:B a owl:Class ; rdfs:subClassOf ex:A .
            ex:p a rdf:Property ; rdfs:domain ex:A .
        ",
        SchemaSurfaceMode::OntologyComplete,
    )
    .expect("cyclic hierarchy");
    assert_eq!(
        class_status(
            &surface,
            "https://example.org/schema/p",
            "https://example.org/schema/B"
        ),
        SchemaCoverageStatus::IncludedUnshaped
    );
}

#[test]
fn malformed_and_cyclic_expression_lists_fail_with_typed_errors() {
    let malformed = surface(
        "",
        r"
            ex:p a rdf:Property ; rdfs:domain [ owl:unionOf _:list ] .
            _:list rdf:first ex:A ; rdf:first ex:B ; rdf:rest rdf:nil .
        ",
        SchemaSurfaceMode::OntologyComplete,
    )
    .expect_err("multiple rdf:first values must fail");
    assert!(matches!(
        malformed,
        SchemaCompileError::InvalidOntology { .. }
    ));

    let cyclic = surface(
        "",
        r"
            ex:p a rdf:Property ; rdfs:domain [ owl:intersectionOf _:list ] .
            _:list rdf:first ex:A ; rdf:rest _:tail .
            _:tail rdf:first ex:B ; rdf:rest _:list .
        ",
        SchemaSurfaceMode::OntologyComplete,
    )
    .expect_err("cyclic RDF list must fail");
    assert!(matches!(cyclic, SchemaCompileError::InvalidOntology { .. }));
}

#[test]
fn ontology_and_shapes_blank_nodes_are_standardized_apart() {
    let surface = surface(
        r"
            _:shared rdf:first ex:ShapeOnly ; rdf:rest rdf:nil .
        ",
        r"
            ex:A a owl:Class .
            ex:B a owl:Class .
            ex:Holder a owl:Class .
            ex:choice a owl:ObjectProperty ;
                rdfs:domain ex:Holder ;
                rdfs:range [ owl:unionOf _:shared ] .
            _:shared rdf:first ex:A ; rdf:rest _:tail .
            _:tail rdf:first ex:B ; rdf:rest rdf:nil .
        ",
        SchemaSurfaceMode::OntologyComplete,
    )
    .expect("same-label blanks from separate datasets remain independent");

    assert_eq!(
        surface.classes["https://example.org/schema/Holder"].properties
            ["https://example.org/schema/choice"]
            .ranges,
        vec![OntologyExpression::Union(vec![
            OntologyExpression::Named("https://example.org/schema/A".to_owned()),
            OntologyExpression::Named("https://example.org/schema/B".to_owned()),
        ])]
    );
}

#[test]
fn propagation_and_coverage_preflights_enforce_exact_small_limits() {
    let chain = vec![
        BTreeSet::from([1_usize]),
        BTreeSet::from([2_usize]),
        BTreeSet::new(),
    ];
    let seeds = vec![
        BTreeSet::from([0_u8]),
        BTreeSet::from([1_u8]),
        BTreeSet::from([2_u8]),
    ];
    let transitive = propagate_sets_with_limit(&chain, seeds, "test facts", 5)
        .expect_err("transitive extension must stop at the limit");
    assert!(matches!(
        transitive,
        SchemaCompileError::LimitExceeded {
            resource: "test facts",
            limit: 5,
            observed: 6
        }
    ));

    let cycle = vec![
        BTreeSet::from([1_usize]),
        BTreeSet::from([2_usize]),
        BTreeSet::from([0_usize]),
    ];
    let seeds = vec![
        BTreeSet::from([0_u8]),
        BTreeSet::from([1_u8]),
        BTreeSet::from([2_u8]),
    ];
    let output = propagate_sets_with_limit(&cycle, seeds, "test facts", 8)
        .expect_err("per-node output cloning must stop at the limit");
    assert!(matches!(
        output,
        SchemaCompileError::LimitExceeded {
            resource: "test facts",
            limit: 8,
            observed: 9
        }
    ));
}

#[test]
fn property_kinds_over_the_other_kind_of_range_are_read_by_owl_2_full() {
    // OWL 2 RDF-Based Semantics §5.3: an object property over a datatype
    // takes literals, and a datatype property over a class takes literals
    // whose class membership is not judged; both are approximations.
    for (ontology, property) in [
        ("ex:p a owl:ObjectProperty ; rdfs:range xsd:string .", "p"),
        (
            "ex:Person a owl:Class .
             ex:q a owl:DatatypeProperty ; rdfs:range ex:Person .",
            "q",
        ),
    ] {
        let read = surface("", ontology, SchemaSurfaceMode::OntologyComplete)
            .unwrap_or_else(|error| panic!("{ontology} is read: {error:?}"));
        let row = read
            .report
            .properties
            .iter()
            .find(|row| row.property_iri == format!("{EXS}{property}"))
            .expect("the property row");
        assert!(
            row.classes
                .iter()
                .all(|cell| cell.precision == SchemaCoveragePrecision::RepresentationApproximation),
            "{ontology}"
        );
    }
    // Neighbour: a property no range constrains also admits XMLLiteral
    // spellings the emitted schema does not judge. Its status stays
    // included, while its precision reports that real representation gap.
    let unchecked = surface(
        "",
        "ex:A a owl:Class . ex:r a owl:DatatypeProperty ; rdfs:domain ex:A .",
        SchemaSurfaceMode::OntologyComplete,
    )
    .expect("an unconstrained datatype property");
    assert_eq!(
        unchecked.report.properties[0].classes[0].precision,
        SchemaCoveragePrecision::RepresentationApproximation
    );
}

#[test]
fn report_and_surface_are_permutation_deterministic_and_conservative() {
    let first = surface(
        "",
        r"
            ex:C a owl:Class .
            ex:b a owl:DatatypeProperty ; rdfs:domain ex:C ; rdfs:range xsd:string .
            ex:a a owl:DatatypeProperty ; rdfs:domain ex:C ; rdfs:range xsd:dateTime .
        ",
        SchemaSurfaceMode::OntologyComplete,
    )
    .expect("first surface");
    let second = surface(
        "",
        r"
            ex:a rdfs:range xsd:dateTime ; rdfs:domain ex:C ; a owl:DatatypeProperty .
            ex:b rdfs:range xsd:string ; a owl:DatatypeProperty ; rdfs:domain ex:C .
            ex:C a owl:Class .
        ",
        SchemaSurfaceMode::OntologyComplete,
    )
    .expect("permuted surface");
    assert_eq!(first.report.to_json(), second.report.to_json());
    let catalog: Vec<&str> = first
        .report
        .properties
        .iter()
        .map(|property| property.property_iri.as_str())
        .collect();
    assert_eq!(
        catalog.len(),
        catalog.iter().copied().collect::<BTreeSet<_>>().len()
    );
    assert_eq!(first.classes.len(), second.classes.len());
}

fn complete(ontology_body: &str) -> Result<SchemaSurface, SchemaCompileError> {
    surface("", ontology_body, SchemaSurfaceMode::OntologyComplete)
}

/// Assert that `invalid` is refused with a typed `InvalidOntology` whose
/// reason contains `needle`, and that its valid neighbour is accepted.
fn refusal_with_neighbour(invalid: &str, needle: &str, valid: &str) {
    let error = complete(invalid).expect_err("malformed input must be refused");
    match &error {
        SchemaCompileError::InvalidOntology { reason, .. } => assert!(
            reason.contains(needle),
            "refusal reason {reason:?} does not name {needle:?}"
        ),
        other => panic!("expected InvalidOntology, got {other:?}"),
    }
    complete(valid).expect("the valid neighbour of a refusal must be accepted");
}

#[test]
fn restriction_without_on_property_is_refused_and_with_it_accepted() {
    refusal_with_neighbour(
        "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:someValuesFrom ex:B ] .",
        "declares no owl:onProperty",
        "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; owl:someValuesFrom ex:B ] .",
    );
}

/// The restrictions an expression is the conjunction of, canonically.
fn conjuncts(expression: &OntologyExpression) -> Vec<String> {
    match expression {
        OntologyExpression::Intersection(members) => {
            members.iter().map(OntologyExpression::canonical).collect()
        }
        other => vec![other.canonical()],
    }
}

/// The single anonymous superclass expression `A` is asserted to have.
fn superclass_expression(ontology: &str) -> OntologyExpression {
    let dataset =
        crate::text_ingest::parse_turtle_to_dataset(&format!("{PREFIXES}\n{ontology}"), None)
            .expect("Turtle");
    let objects = objects_of(
        &dataset,
        &Term::NamedNode(NamedNode::from(format!("{EXS}A").as_str())),
        rdfs::SUB_CLASS_OF,
    );
    let [object] = objects.as_slice() else {
        panic!("one superclass: {objects:?}");
    };
    ExpressionReader::new(&dataset)
        .expression(object, 0)
        .expect("the expression reads")
}

#[test]
fn repeated_facet_values_on_one_restriction_node_read_as_their_conjunction() {
    // OWL 2 RDF-Based Semantics §5.6 gives the node each facet's class
    // extension, so they coincide, and the node is their conjunction: the
    // reading an OWL 1 node with both a minimum and a maximum gets.
    for (node, expected) in [
        (
            "owl:minCardinality 1 , 2",
            vec![format!("min(1,<{EXS}p>)"), format!("min(2,<{EXS}p>)")],
        ),
        (
            "owl:someValuesFrom ex:B ; owl:allValuesFrom ex:C",
            vec![
                format!("all(<{EXS}p>,<{EXS}C>)"),
                format!("some(<{EXS}p>,<{EXS}B>)"),
            ],
        ),
        (
            "owl:someValuesFrom ex:B , ex:C",
            vec![
                format!("some(<{EXS}p>,<{EXS}B>)"),
                format!("some(<{EXS}p>,<{EXS}C>)"),
            ],
        ),
    ] {
        let ontology =
            format!("ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; {node} ] .");
        let mut read = conjuncts(&superclass_expression(&ontology));
        read.sort();
        let mut expected = expected;
        expected.sort();
        assert_eq!(read, expected, "{node}");
        complete(&ontology).expect("a multi-valued restriction node compiles");
    }
    // Each value is still judged: a repeated facet with one ill-typed value
    // is refused, beside its well-typed neighbour.
    refusal_with_neighbour(
        "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ;
            owl:minCardinality 1 , \"two\" ] .",
        "non-negative integer literal",
        "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ;
            owl:minCardinality 1 , 2 ] .",
    );
}

#[test]
fn several_facets_on_one_restriction_node_read_as_their_conjunction() {
    let surface = complete(
        "ex:A a owl:Class ; rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ;
            owl:minCardinality 1 ; owl:maxCardinality 3 ] .
         ex:p a owl:DatatypeProperty .",
    )
    .expect("an OWL 1 multi-facet restriction is accepted");
    assert_eq!(
        surface.classes["https://example.org/schema/A"].properties["https://example.org/schema/p"]
            .restrictions
            .len(),
        2
    );
}

#[test]
fn ill_typed_cardinalities_are_refused_and_integers_accepted() {
    for (invalid, needle) in [
        ("owl:minCardinality -1", "non-negative integer"),
        ("owl:minCardinality \"1\"", "non-negative integer literal"),
        ("owl:minCardinality 1.0", "non-negative integer literal"),
        ("owl:minCardinality ex:one", "non-negative integer literal"),
    ] {
        refusal_with_neighbour(
            &format!(
                "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; {invalid} ] ."
            ),
            needle,
            "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; owl:minCardinality 0 ] .",
        );
    }
    for valid in [
        "owl:minCardinality \"2\"^^xsd:nonNegativeInteger",
        "owl:minCardinality \"+2\"^^xsd:positiveInteger",
        "owl:minCardinality \"-0\"^^xsd:integer",
        "owl:minCardinality \"7\"^^xsd:unsignedByte",
        "owl:minCardinality \" 3 \"^^xsd:integer",
        "owl:minCardinality 99999999999999999999999",
        "owl:maxCardinality 18446744073709551616",
    ] {
        complete(&format!(
            "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; {valid} ] ."
        ))
        .unwrap_or_else(|error| panic!("{valid} must be accepted: {error}"));
    }
}

#[test]
fn malformed_and_cyclic_superclass_lists_are_refused_and_proper_lists_accepted() {
    refusal_with_neighbour(
        "ex:A rdfs:subClassOf [ owl:unionOf _:list ] .
         _:list rdf:first ex:B ; rdf:rest _:tail .
         _:tail rdf:first ex:C ; rdf:rest _:list .",
        "OWL expression list",
        "ex:A rdfs:subClassOf [ owl:unionOf ( ex:B ex:C ) ] .",
    );
    refusal_with_neighbour(
        "ex:A rdfs:subClassOf [ owl:intersectionOf _:list ] .
         _:list rdf:first ex:B , ex:C ; rdf:rest rdf:nil .",
        "OWL expression list",
        "ex:A rdfs:subClassOf [ owl:intersectionOf ( ex:B ex:C ) ] .",
    );
    refusal_with_neighbour(
        "ex:A rdfs:subClassOf [ owl:oneOf ex:notAList ] .",
        "OWL expression list",
        "ex:A rdfs:subClassOf [ owl:oneOf ( ex:a ) ] .",
    );
}

#[test]
fn self_containing_expression_is_refused_and_shared_subexpression_accepted() {
    refusal_with_neighbour(
        "ex:A rdfs:subClassOf _:x . _:x owl:complementOf _:x .",
        "contains itself",
        "ex:A rdfs:subClassOf [ owl:unionOf ( _:shared [ owl:complementOf _:shared ] ) ] .
         _:shared a owl:Restriction ; owl:onProperty ex:p ; owl:someValuesFrom ex:B .",
    );
}

#[test]
fn qualifier_mismatches_are_refused_and_matched_qualifiers_accepted() {
    let valid = "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ;
            owl:minQualifiedCardinality 1 ; owl:onClass ex:B ] .";
    refusal_with_neighbour(
        "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ;
            owl:minQualifiedCardinality 1 ] .",
        "requires an owl:onClass or owl:onDataRange qualifier",
        valid,
    );
    refusal_with_neighbour(
        "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ;
            owl:someValuesFrom ex:B ; owl:onClass ex:B ] .",
        "qualifies no qualified cardinality",
        valid,
    );
    // Two qualifiers on one node qualify the cardinality each, as their
    // conjunction.
    let both = "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ;
            owl:minQualifiedCardinality 1 ; owl:onClass ex:B , ex:C ] .";
    let mut read = conjuncts(&superclass_expression(both));
    read.sort();
    assert_eq!(
        read,
        vec![
            format!("min(1,<{EXS}p>,<{EXS}B>)"),
            format!("min(1,<{EXS}p>,<{EXS}C>)")
        ]
    );
    complete(both).expect("two qualifiers compile");
}

#[test]
fn has_self_false_is_refused_and_true_accepted() {
    refusal_with_neighbour(
        "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; owl:hasSelf false ] .",
        "owl:hasSelf requires the literal true",
        "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; owl:hasSelf true ] .",
    );
}

#[test]
fn constructless_and_mixed_expressions_are_refused_and_single_constructs_accepted() {
    refusal_with_neighbour(
        "ex:A rdfs:subClassOf [ a owl:Class ] .",
        "declares no class-expression",
        "ex:A rdfs:subClassOf [ a owl:Class ; owl:complementOf ex:B ] .",
    );
    // A class-only construct beside a data-range-only one is a node that
    // is both a class expression and a data range (OWL 2 Mapping §3.2.1).
    refusal_with_neighbour(
        "ex:p a owl:DatatypeProperty .
         ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; owl:allValuesFrom
             [ owl:complementOf ex:B ; owl:datatypeComplementOf xsd:string ] ] .",
        "a node is at most one of the two",
        "ex:p a owl:DatatypeProperty .
         ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; owl:allValuesFrom
             [ owl:datatypeComplementOf xsd:string ] ] .",
    );
    // Neighbour: two class constructs on one node are its conjunction.
    let mixed = "ex:A rdfs:subClassOf [ owl:unionOf ( ex:B ex:C ) ; owl:onProperty ex:p ;
            owl:someValuesFrom ex:B ] .";
    let mut read = conjuncts(&superclass_expression(mixed));
    read.sort();
    assert_eq!(
        read,
        vec![
            format!("some(<{EXS}p>,<{EXS}B>)"),
            format!("union(<{EXS}B>,<{EXS}C>)")
        ]
    );
    complete(mixed).expect("a union and a restriction on one node compile");
    refusal_with_neighbour(
        "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ] .",
        "declares no constraint",
        "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; owl:hasValue ex:v ] .",
    );
}

#[test]
fn data_range_in_class_position_is_refused_and_as_a_filler_accepted() {
    refusal_with_neighbour(
        "ex:A rdfs:subClassOf [ a rdfs:Datatype ; owl:onDatatype xsd:integer ;
            owl:withRestrictions ( [ xsd:minInclusive 0 ] ) ] .",
        "stands where a class expression is required",
        "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; owl:allValuesFrom
            [ a rdfs:Datatype ; owl:onDatatype xsd:integer ;
              owl:withRestrictions ( [ xsd:minInclusive 0 ] ) ] ] .",
    );
    refusal_with_neighbour(
        "ex:A rdfs:subClassOf [ owl:oneOf ( \"a\" \"b\" ) ] .",
        "stands where a class expression is required",
        "ex:A rdfs:subClassOf [ owl:oneOf ( ex:a ex:b ) ] .",
    );
    refusal_with_neighbour(
        "ex:A rdfs:subClassOf [ owl:oneOf ( ex:a \"b\" ) ] .",
        "mixes individuals and literals",
        "ex:A rdfs:subClassOf [ owl:oneOf ( ex:a ex:b ) ] .",
    );
}

#[test]
fn cross_kind_fillers_and_values_are_read_by_owl_2_full() {
    // A class filler on a datatype property, and a data-range filler on an
    // object property, are read by the OWL 2 Full Semantics, not refused.
    // Each is judged on data: every property takes a node or a well-typed
    // literal, and a data range holds its literals to it.
    let class_filler = "ex:B a owl:Class .
         ex:p a owl:DatatypeProperty .
         ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; owl:someValuesFrom ex:B ] .";
    assert!(accepts_data(class_filler, "ex:x a ex:A ; ex:p \"v\" ."));
    assert!(accepts_data(class_filler, "ex:x a ex:A ; ex:p ex:node ."));
    assert!(!accepts_data(
        class_filler,
        "ex:x a ex:A ; ex:p \"abc\"^^xsd:integer ."
    ));
    let data_filler = "ex:p a owl:ObjectProperty .
         ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; owl:someValuesFrom xsd:string ] .";
    assert!(accepts_data(data_filler, "ex:x a ex:A ; ex:p \"hello\" ."));
    // An IRI may denote a data value, so a node meets the data range too.
    assert!(accepts_data(data_filler, "ex:x a ex:A ; ex:p ex:node ."));
    assert!(!accepts_data(data_filler, "ex:x a ex:A ; ex:p 3 ."));
    assert!(!accepts_data(data_filler, "ex:x a ex:A ."));
    // A datatype property's data range admits a node the same way, and
    // rejects a literal outside it.
    let datatype_filler = "ex:d a owl:DatatypeProperty .
         ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:d ; owl:someValuesFrom xsd:string ] .";
    assert!(accepts_data(
        datatype_filler,
        "ex:x a ex:A ; ex:d \"hello\" ."
    ));
    assert!(accepts_data(
        datatype_filler,
        "ex:x a ex:A ; ex:d ex:node ."
    ));
    assert!(!accepts_data(datatype_filler, "ex:x a ex:A ; ex:d 3 ."));
    // A cross-kind owl:hasValue is ∃p.{v}: the right value is accepted,
    // a wrong one rejected.
    let literal_value = "ex:q a owl:ObjectProperty .
         ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:q ; owl:hasValue \"v\" ] .";
    assert!(accepts_data(literal_value, "ex:x a ex:A ; ex:q \"v\" ."));
    assert!(!accepts_data(literal_value, "ex:x a ex:A ; ex:q \"w\" ."));
    assert!(!accepts_data(literal_value, "ex:x a ex:A ; ex:q ex:v ."));
    let individual_value = "ex:d a owl:DatatypeProperty .
         ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:d ; owl:hasValue ex:v ] .";
    assert!(accepts_data(individual_value, "ex:x a ex:A ; ex:d ex:v ."));
    assert!(!accepts_data(individual_value, "ex:x a ex:A ; ex:d ex:w ."));
    assert!(!accepts_data(
        individual_value,
        "ex:x a ex:A ; ex:d \"v\" ."
    ));
    // owl:hasSelf on a datatype property is the self restriction, read
    // (and reported unrepresented) as on an object property: the self
    // value is accepted.
    let self_restriction = "ex:p a owl:DatatypeProperty .
         ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; owl:hasSelf true ] .";
    assert!(accepts_data(self_restriction, "ex:x a ex:A ; ex:p ex:x ."));
}

#[test]
fn n_ary_restriction_accepts_only_some_and_all() {
    refusal_with_neighbour(
        "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperties ( ex:p ex:q ) ;
            owl:minCardinality 1 ] .",
        "defined only with owl:someValuesFrom or owl:allValuesFrom",
        "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperties ( ex:p ex:q ) ;
            owl:someValuesFrom xsd:string ] .",
    );
}

#[test]
fn anonymous_property_expressions_must_be_inverses() {
    refusal_with_neighbour(
        "ex:p rdfs:subPropertyOf [ rdfs:label \"no inverse\" ] .",
        "must be owl:inverseOf exactly one named property",
        "ex:p rdfs:subPropertyOf [ owl:inverseOf ex:q ] .",
    );
}

#[test]
fn inverse_property_expressions_propagate_like_inverse_of() {
    let surface = complete(
        "ex:Agent a owl:Class .
         ex:Document a owl:Class .
         ex:author a owl:ObjectProperty ; rdfs:domain ex:Document ; rdfs:range ex:Agent .
         ex:wrote a owl:ObjectProperty ; owl:equivalentProperty [ owl:inverseOf ex:author ] .
         ex:penned a owl:ObjectProperty ; rdfs:subPropertyOf [ owl:inverseOf ex:author ] .
         [ owl:inverseOf ex:author ] rdfs:subPropertyOf ex:creatorOf .
         ex:creatorOf a owl:ObjectProperty .",
    )
    .expect("inverse property expressions are accepted");
    for property in ["wrote", "penned"] {
        assert_eq!(
            class_status(
                &surface,
                &format!("https://example.org/schema/{property}"),
                "https://example.org/schema/Agent"
            ),
            SchemaCoverageStatus::IncludedUnshaped,
            "the inverse of author has author's range as its domain"
        );
        assert_eq!(
            class_status(
                &surface,
                &format!("https://example.org/schema/{property}"),
                "https://example.org/schema/Document"
            ),
            SchemaCoverageStatus::ExcludedDomain
        );
    }
    let wrote = property(&surface, "https://example.org/schema/wrote");
    assert!(
        wrote.classes[0].provenance.iter().any(|provenance| {
            provenance.object == "inverse(<https://example.org/schema/author>)"
        })
    );
}

/// A chain of `levels` unions, each referencing the next level twice, so
/// the expanded tree doubles per level while the graph grows linearly.
fn doubling_chain(levels: usize) -> String {
    use std::fmt::Write as _;

    let mut turtle = String::from("ex:Root rdfs:subClassOf _:u0 .\n");
    for level in 0..levels {
        let next = level + 1;
        let _ = writeln!(
            turtle,
            "_:u{level} owl:unionOf ( _:u{next} [ owl:complementOf _:u{next} ] ) ."
        );
    }
    let _ = writeln!(turtle, "_:u{levels} owl:complementOf ex:Leaf .");
    turtle
}

#[test]
fn cached_expression_keeps_original_depth_after_single_member_normalization() {
    use std::fmt::Write as _;
    let mut ontology = String::from("ex:Root rdfs:subClassOf _:d0 .\n");
    for depth in 0..MAX_OWL_EXPRESSION_DEPTH {
        let target = if depth + 1 == MAX_OWL_EXPRESSION_DEPTH {
            "ex:Leaf".to_owned()
        } else {
            format!("_:d{}", depth + 1)
        };
        writeln!(ontology, "_:d{depth} owl:unionOf ( {target} ) .").expect("fixture text");
    }
    let dataset =
        crate::text_ingest::parse_turtle_to_dataset(&format!("{PREFIXES}{ontology}"), None)
            .expect("Turtle");
    let root = objects_of(
        dataset.as_ref(),
        &Term::NamedNode(NamedNode::from("https://example.org/schema/Root")),
        rdfs::SUB_CLASS_OF,
    )
    .pop()
    .expect("root");
    let mut reader = ExpressionReader::new(dataset.as_ref());
    assert_eq!(
        reader.expression(&root, 0).expect("exact depth boundary"),
        OntologyExpression::Named(format!("{EXS}Leaf")),
        "single-member union normalization removes the structural nesting from the returned tree"
    );
    let error = reader
        .expression(&root, 1)
        .expect_err("the cached original path is one level too deep");
    assert!(matches!(error, SchemaCompileError::LimitExceeded {
        resource: "OWL expression depth", limit: MAX_OWL_EXPRESSION_DEPTH, observed
    } if observed == MAX_OWL_EXPRESSION_DEPTH + 1));
    reader
        .expression(&root, 0)
        .expect("the shallow cached neighbor still succeeds");
    complete(&ontology).expect("the public surface preserves the supported depth boundary");
}

#[test]
fn expansion_budget_bounds_shared_subexpressions() {
    let dataset = crate::text_ingest::parse_turtle_to_dataset(
        &format!("{PREFIXES}{}", doubling_chain(24)),
        None,
    )
    .expect("Turtle");
    let root = objects_of(
        dataset.as_ref(),
        &Term::NamedNode(NamedNode::from("https://example.org/schema/Root")),
        rdfs::SUB_CLASS_OF,
    )
    .pop()
    .expect("root superclass");
    let error = ExpressionReader::with_budget(dataset.as_ref(), 4_096)
        .expression(&root, 0)
        .expect_err("an exponentially shared expression exhausts the budget");
    assert!(matches!(
        error,
        SchemaCompileError::LimitExceeded {
            resource: "OWL expression nodes",
            limit: 4_096,
            ..
        }
    ));
    // The valid neighbour: the same structure eight levels deep expands
    // within the budget.
    let shallow = crate::text_ingest::parse_turtle_to_dataset(
        &format!("{PREFIXES}{}", doubling_chain(8)),
        None,
    )
    .expect("Turtle");
    let root = objects_of(
        shallow.as_ref(),
        &Term::NamedNode(NamedNode::from("https://example.org/schema/Root")),
        rdfs::SUB_CLASS_OF,
    )
    .pop()
    .expect("root superclass");
    ExpressionReader::with_budget(shallow.as_ref(), 4_096)
        .expression(&root, 0)
        .expect("a shallow shared expression expands within the budget");
    complete(&doubling_chain(8)).expect("and the whole surface accepts it");
}

#[test]
fn anonymous_superclasses_reach_subclasses_and_drive_domains() {
    let surface = complete(
        "ex:Person a owl:Class ; rdfs:subClassOf
             [ a owl:Restriction ; owl:onProperty ex:name ; owl:someValuesFrom xsd:string ] .
         ex:Student a owl:Class ; rdfs:subClassOf ex:Person .
         ex:Robot a owl:Class .
         ex:name a owl:DatatypeProperty ; rdfs:domain ex:Robot ; rdfs:range xsd:string .
         ex:Party a owl:Class ;
             owl:equivalentClass [ owl:unionOf ( ex:Person ex:Organization ) ] .
         ex:Organization a owl:Class .
         ex:member a owl:ObjectProperty ; rdfs:domain ex:Party .
         ex:tagged a owl:ObjectProperty ;
             rdfs:domain [ a owl:Restriction ; owl:onProperty ex:name ;
                           owl:someValuesFrom xsd:string ] .",
    )
    .expect("anonymous superclasses are modelled");
    for class in ["Person", "Student"] {
        let class_iri = format!("https://example.org/schema/{class}");
        assert_eq!(
            class_status(&surface, "https://example.org/schema/name", &class_iri),
            SchemaCoverageStatus::IncludedUnshaped,
            "an existential restriction entails the property's domain"
        );
        assert_eq!(
            surface.classes[&class_iri].properties["https://example.org/schema/name"].restrictions,
            [Restriction::SomeValues(OntologyExpression::Named(
                "http://www.w3.org/2001/XMLSchema#string".to_owned()
            ))]
        );
        assert_eq!(
            class_status(&surface, "https://example.org/schema/member", &class_iri),
            SchemaCoverageStatus::IncludedUnshaped,
            "a union equivalence makes each named member a subclass"
        );
        assert_eq!(
            class_status(&surface, "https://example.org/schema/tagged", &class_iri),
            SchemaCoverageStatus::IncludedUnshaped,
            "a restriction domain matches a class asserted to be a subclass of it"
        );
    }
    let robot_tagged = property(&surface, "https://example.org/schema/tagged")
        .classes
        .iter()
        .find(|row| row.class_iri == "https://example.org/schema/Robot")
        .expect("Robot row");
    assert_eq!(robot_tagged.status, SchemaCoverageStatus::ExcludedDomain);
    assert_eq!(
        robot_tagged.precision,
        SchemaCoveragePrecision::RepresentationApproximation,
        "an exclusion against a structural domain is not a proof"
    );
    let name = property(&surface, "https://example.org/schema/name");
    assert!(
        name.declarations
            .iter()
            .any(|declaration| declaration == OWL_ON_PROPERTY)
    );
    let person_row = name
        .classes
        .iter()
        .find(|row| row.class_iri == "https://example.org/schema/Person")
        .expect("Person row");
    assert_eq!(
        person_row.precision,
        SchemaCoveragePrecision::RepresentationApproximation
    );
    assert!(person_row.provenance.iter().any(|provenance| {
        provenance.subject == "https://example.org/schema/Person"
            && provenance.predicate == rdfs::SUB_CLASS_OF
            && provenance.object
                == "some(<https://example.org/schema/name>,<http://www.w3.org/2001/XMLSchema#string>)"
    }));
}

#[test]
fn class_expression_report_is_permutation_deterministic() {
    let first = complete(
        "ex:A a owl:Class ; rdfs:subClassOf
             [ a owl:Restriction ; owl:onProperty ex:p ; owl:hasValue [ rdfs:label \"x\" ] ] ,
             [ owl:unionOf ( [ a owl:Restriction ; owl:onProperty ex:p ; owl:minCardinality 1 ]
                             [ a owl:Restriction ; owl:onProperty ex:q ; owl:minCardinality 1 ] ) ] .
         ex:p a owl:ObjectProperty .
         ex:q a owl:ObjectProperty .",
    )
    .expect("first ordering");
    let second = complete(
        "ex:q a owl:ObjectProperty .
         ex:p a owl:ObjectProperty .
         ex:A rdfs:subClassOf
             [ owl:unionOf ( [ owl:minCardinality 1 ; owl:onProperty ex:q ; a owl:Restriction ]
                             [ owl:minCardinality 1 ; a owl:Restriction ; owl:onProperty ex:p ] ) ] ,
             [ owl:hasValue [ rdfs:label \"x\" ] ; owl:onProperty ex:p ; a owl:Restriction ] ;
             a owl:Class .",
    )
    .expect("second ordering");
    assert_eq!(
        first.class_expressions.to_json(),
        second.class_expressions.to_json()
    );
    assert_eq!(first.report.to_json(), second.report.to_json());
    assert!(
        first
            .class_expressions
            .to_json()
            .contains("has_value(<https://example.org/schema/p>,[])"),
        "an anonymous individual renders without its parse-local label"
    );
}

#[test]
fn data_range_operands_are_not_admitted_as_classes() {
    let surface = complete(
        "ex:A a owl:Class ; rdfs:subClassOf
             [ a owl:Restriction ; owl:onProperty ex:p ; owl:allValuesFrom
               [ a rdfs:Datatype ; owl:onDatatype ex:Celsius ;
                 owl:withRestrictions ( [ xsd:minInclusive 0 ] ) ] ] ,
             [ a owl:Restriction ; owl:onProperty ex:q ; owl:allValuesFrom
               [ a rdfs:Datatype ; owl:datatypeComplementOf ex:Kelvin ] ] ,
             [ a owl:Restriction ; owl:onProperty ex:r ; owl:someValuesFrom ex:B ] .",
    )
    .expect("data ranges as fillers are accepted");
    assert!(surface.classes.contains_key("https://example.org/schema/B"));
    assert!(
        !surface
            .classes
            .contains_key("https://example.org/schema/Celsius")
    );
    assert!(
        !surface
            .classes
            .contains_key("https://example.org/schema/Kelvin")
    );
}

#[test]
fn broken_pattern_facet_is_refused_and_valid_pattern_accepted() {
    let restriction = |pattern: &str| {
        format!(
            "ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:p ; owl:allValuesFrom
                [ a rdfs:Datatype ; owl:onDatatype xsd:string ;
                  owl:withRestrictions ( [ xsd:pattern \"{pattern}\" ] ) ] ] ."
        )
    };
    refusal_with_neighbour(
        &restriction("[a-z"),
        "is not an XSD regular expression",
        &restriction("[a-z]+"),
    );
    // `^` and `$` are ordinary characters in an XSD pattern.
    assert_eq!(xsd_pattern_as_xpath("^a$[^$]"), "^(\\^a\\$[^$])$");
    complete(&restriction("^a$")).expect("anchors are literal characters in XSD");
}

#[test]
fn equivalences_with_data_ranges_define_datatypes() {
    let surface = complete(
        "ex:Percent owl:equivalentClass [ a rdfs:Datatype ; owl:onDatatype xsd:integer ;
             owl:withRestrictions ( [ xsd:minInclusive 0 ] ) ] .
         ex:Count owl:equivalentClass xsd:nonNegativeInteger .
         ex:Label owl:equivalentClass ex:Text .
         ex:Text owl:equivalentClass [ a rdfs:Datatype ; owl:datatypeComplementOf xsd:integer ] .
         ex:score a owl:DatatypeProperty ; rdfs:range ex:Percent .
         ex:n a owl:DatatypeProperty ; rdfs:range ex:Count .
         ex:label a owl:DatatypeProperty ; rdfs:range ex:Label .",
    )
    .expect("datatype definitions are accepted as ranges of datatype properties");
    for datatype in ["Percent", "Count", "Label", "Text"] {
        let iri = format!("https://example.org/schema/{datatype}");
        assert!(surface.datatypes.contains(&iri), "{datatype} is a datatype");
        assert!(
            !surface.classes.contains_key(&iri),
            "{datatype} is no class"
        );
        assert!(surface.datatype_definitions.contains_key(&iri));
    }
    assert_eq!(
        surface
            .class_expressions
            .axioms
            .iter()
            .map(|axiom| axiom.provenance.subject.as_str())
            .collect::<Vec<_>>(),
        vec![
            "https://example.org/schema/Percent",
            "https://example.org/schema/Text"
        ],
        "only the anonymous definitions are class-expression axioms"
    );
    // The neighbour: an equivalence with a class expression still makes
    // the named side a class.
    let classes = complete(
        "ex:Parent owl:equivalentClass [ a owl:Restriction ; owl:onProperty ex:child ;
             owl:someValuesFrom ex:Person ] .",
    )
    .expect("class equivalence");
    assert!(
        classes
            .classes
            .contains_key("https://example.org/schema/Parent")
    );
}

/// The outcomes the class-expression manifest reports for `expression` on
/// `class`, or on the axiom itself when `class` is `None`.
fn manifest_outcomes(
    surface: &SchemaSurface,
    class: Option<&str>,
    expression: &str,
) -> Vec<(SchemaExpressionOutcome, String)> {
    surface
        .class_expressions
        .axioms
        .iter()
        .flat_map(|axiom| {
            let rows: Vec<&SchemaExpressionComponent> = match class {
                Some(class) => axiom
                    .classes
                    .iter()
                    .filter(|row| row.class_iri == format!("https://example.org/schema/{class}"))
                    .flat_map(|row| &row.components)
                    .collect(),
                None => axiom.components.iter().collect(),
            };
            rows
        })
        .filter(|component| component.expression == expression)
        .map(|component| (component.outcome, component.reason.clone()))
        .collect()
}

const EXS: &str = "https://example.org/schema/";

#[test]
fn restriction_provenance_is_scoped_to_the_classes_that_carry_it() {
    use std::fmt::Write as _;
    let mut ontology = String::from(
        "ex:p0 a owl:ObjectProperty . ex:p1 a owl:ObjectProperty .
         ex:Target a owl:Class .\n",
    );
    for class in 0..50 {
        let _ = writeln!(
            ontology,
            "ex:C{class} a owl:Class ; rdfs:subClassOf
                [ a owl:Restriction ; owl:onProperty ex:p0 ; owl:someValuesFrom ex:Target ] ,
                [ a owl:Restriction ; owl:onProperty ex:p1 ; owl:someValuesFrom ex:Target ] ."
        );
    }
    ontology.push_str("ex:Sub a owl:Class ; rdfs:subClassOf ex:C7 .\n");
    let surface = complete(&ontology).expect("restricted classes");
    let p0 = property(&surface, &format!("{EXS}p0"));
    for row in &p0.classes {
        let restriction_axioms: Vec<&SchemaCoverageProvenance> = row
            .provenance
            .iter()
            .filter(|provenance| provenance.predicate == rdfs::SUB_CLASS_OF)
            .collect();
        let expected: Vec<String> = match row.class_iri.strip_prefix(EXS) {
            Some("Sub") => vec![format!("{EXS}C7")],
            Some(local) if local.starts_with('C') => vec![row.class_iri.clone()],
            _ => Vec::new(),
        };
        assert_eq!(
            restriction_axioms
                .iter()
                .map(|provenance| provenance.subject.clone())
                .collect::<Vec<_>>(),
            expected,
            "{}: a row carries only the restriction axioms its class inherits",
            row.class_iri
        );
    }
}

#[test]
fn rdf_and_owl_datatype_map_members_are_datatypes() {
    complete(
        "ex:Text owl:equivalentClass rdf:PlainLiteral .
         ex:text a owl:DatatypeProperty ; rdfs:range ex:Text .
         ex:Dir owl:equivalentClass rdf:dirLangString .
         ex:dir a owl:DatatypeProperty ; rdfs:range ex:Dir .
         ex:A rdfs:subClassOf
             [ a owl:Restriction ; owl:onProperty ex:dir ; owl:allValuesFrom rdf:dirLangString ] ,
             [ a owl:Restriction ; owl:onProperty ex:real ; owl:allValuesFrom
               [ a rdfs:Datatype ; owl:onDatatype owl:real ;
                 owl:withRestrictions ( [ xsd:minInclusive 0 ] ) ] ] ,
             [ a owl:Restriction ; owl:onProperty ex:html ; owl:someValuesFrom rdf:HTML ] .
         ex:real a owl:DatatypeProperty .
         ex:html a owl:DatatypeProperty ; rdfs:range rdf:HTML .
         ex:json a owl:DatatypeProperty ; rdfs:range rdf:JSON .
         ex:xml a owl:DatatypeProperty ; rdfs:range rdf:XMLLiteral .
         ex:rational a owl:DatatypeProperty ; rdfs:range owl:rational .",
    )
    .expect("the OWL 2 datatype map and the RDF 1.2 datatypes are datatypes");
    // What was refused before stays refused; what was accepted stays accepted.
    complete(
        "ex:Text owl:equivalentClass rdf:PlainLiteral .
         ex:text a owl:ObjectProperty ; rdfs:range ex:Text .
         ex:json a owl:ObjectProperty ; rdfs:range rdf:JSON .",
    )
    .expect("an object property ranging over these names was always accepted");
    // A datatype range or filler on an object property is read by the OWL 2
    // Full Semantics (literal values), never refused.
    for read in [
        "ex:Text a rdfs:Datatype .
         ex:text a owl:ObjectProperty ; rdfs:range ex:Text .",
        "ex:q a owl:ObjectProperty .
         ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:q ;
             owl:allValuesFrom rdf:dirLangString ] .",
        "ex:q a owl:ObjectProperty .
         ex:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:q ;
             owl:allValuesFrom [ a rdfs:Datatype ; owl:onDatatype owl:real ;
             owl:withRestrictions ( [ xsd:minInclusive 0 ] ) ] ] .",
    ] {
        complete(read).unwrap_or_else(|error| panic!("{read} is read: {error:?}"));
    }
}

#[test]
fn disjointness_and_class_assertions_with_anonymous_classes_are_reported() {
    let surface = complete(
        "ex:A a owl:Class ; owl:disjointWith
             [ a owl:Restriction ; owl:onProperty ex:p ; owl:someValuesFrom ex:B ] .
         [ a owl:AllDisjointClasses ; owl:members ( ex:A ex:B
             [ owl:complementOf ex:C ] ) ] .
         ex:D owl:disjointUnionOf ( ex:E [ a owl:Restriction ; owl:onProperty ex:p ;
             owl:hasValue ex:v ] ) .
         ex:x a [ a owl:Restriction ; owl:onProperty ex:p ; owl:hasValue ex:v ] .
         ex:A owl:disjointWith ex:B .",
    )
    .expect("disjointness and class assertions are read");
    let predicates: BTreeSet<&str> = surface
        .class_expressions
        .axioms
        .iter()
        .map(|axiom| axiom.provenance.predicate.as_str())
        .collect();
    for predicate in [
        "http://www.w3.org/2002/07/owl#disjointWith",
        "http://www.w3.org/2002/07/owl#members",
        "http://www.w3.org/2002/07/owl#disjointUnionOf",
        rdf::TYPE,
    ] {
        assert!(predicates.contains(predicate), "{predicate} is reported");
    }
    for axiom in &surface.class_expressions.axioms {
        assert!(!axiom.components.is_empty(), "{:?}", axiom.provenance);
        for component in &axiom.components {
            assert!(matches!(
                component.outcome,
                SchemaExpressionOutcome::Unrepresented | SchemaExpressionOutcome::Excluded
            ));
        }
    }
    // The neighbour: disjointness between named classes is no anonymous
    // class expression, and stays out of the manifest.
    assert!(
        !surface
            .class_expressions
            .axioms
            .iter()
            .any(|axiom| axiom.provenance.object == format!("<{EXS}B>"))
    );
    // A malformed anonymous member is reported, not refused: the axiom was
    // always accepted (ignored), and nothing once accepted is refused.
    let malformed =
        complete("ex:A owl:disjointWith [ a owl:Restriction ; owl:someValuesFrom ex:B ] .")
            .expect("an axiom once ignored is reported, never refused");
    assert_eq!(
        manifest_outcomes(&malformed, None, ANONYMOUS_INDIVIDUAL)
            .iter()
            .map(|(outcome, _)| *outcome)
            .collect::<Vec<_>>(),
        vec![SchemaExpressionOutcome::Unrepresented]
    );
    // The neighbour: the same malformed restriction as the object of
    // rdfs:subClassOf, which was always refused, is still refused.
    let error = complete("ex:A rdfs:subClassOf [ a owl:Restriction ; owl:someValuesFrom ex:B ] .")
        .expect_err("this was always refused");
    assert!(matches!(error, SchemaCompileError::InvalidOntology { .. }));
}

#[test]
fn class_fillers_and_datatype_complements_are_approximations() {
    let surface = complete(
        "ex:A a owl:Class ; rdfs:subClassOf
             [ a owl:Restriction ; owl:onProperty ex:p ; owl:allValuesFrom ex:B ] ,
             [ a owl:Restriction ; owl:onProperty ex:n ; owl:allValuesFrom
               [ owl:intersectionOf ( xsd:integer
                   [ a rdfs:Datatype ; owl:datatypeComplementOf xsd:negativeInteger ] ) ] ] ,
             [ a owl:Restriction ; owl:onProperty ex:s ; owl:allValuesFrom xsd:string ] .
         ex:p a owl:ObjectProperty . ex:B a owl:Class .
         ex:n a owl:DatatypeProperty . ex:s a owl:DatatypeProperty .",
    )
    .expect("universals");
    let outcome = |expression: String| manifest_outcomes(&surface, Some("A"), &expression)[0].0;
    assert_eq!(
        outcome(format!("all(<{EXS}p>,<{EXS}B>)")),
        SchemaExpressionOutcome::Approximated,
        "class membership of a referenced node is not checked"
    );
    assert_eq!(
        outcome(format!(
            "all(<{EXS}n>,intersection(<http://www.w3.org/2001/XMLSchema#integer>,datatype_complement(<http://www.w3.org/2001/XMLSchema#negativeInteger>)))"
        )),
        SchemaExpressionOutcome::Approximated,
        "a datatype complement is judged on the @type tag, not the value space"
    );
    assert_eq!(
        outcome(format!(
            "all(<{EXS}s>,<http://www.w3.org/2001/XMLSchema#string>)"
        )),
        SchemaExpressionOutcome::Approximated,
        "a datatype filler holds literals exactly and admits a node unjudged"
    );
}

#[test]
fn existential_restrictions_place_a_class_in_the_property_domain() {
    let surface = complete(
        "ex:D a owl:Class . ex:B a owl:Class .
         ex:p a owl:ObjectProperty ; rdfs:domain ex:D .
         ex:q a owl:ObjectProperty ; rdfs:domain ex:D .
         ex:A a owl:Class ; rdfs:subClassOf
             [ a owl:Restriction ; owl:onProperty ex:p ; owl:someValuesFrom ex:B ] .
         ex:U a owl:Class ; rdfs:subClassOf
             [ a owl:Restriction ; owl:onProperty ex:p ; owl:allValuesFrom ex:B ] .",
    )
    .expect("existential domain");
    assert_eq!(
        class_status(&surface, &format!("{EXS}q"), &format!("{EXS}A")),
        SchemaCoverageStatus::IncludedUnshaped,
        "A ⊑ ∃p.B and domain(p) = D entail A ⊑ D"
    );
    assert_eq!(
        class_status(&surface, &format!("{EXS}q"), &format!("{EXS}U")),
        SchemaCoverageStatus::ExcludedDomain,
        "a universal restriction entails no domain membership"
    );
}

#[test]
fn a_cross_kind_has_value_places_its_carriers_in_the_property_domain() {
    // A literal owl:hasValue on an object property is ∃p.{v} under the
    // OWL 2 Full Semantics, so the axiom's existential places each member
    // of the union in p's domain, as the same axiom over an individual
    // does.
    let ontology = |filler: &str| {
        format!(
            "ex:A a owl:Class . ex:B a owl:Class . ex:C a owl:Class . ex:D a owl:Class .
             ex:p a owl:ObjectProperty ; rdfs:domain ex:D .
             ex:q a owl:ObjectProperty ; rdfs:domain ex:D .
             [ owl:unionOf ( ex:A ex:B ) ] rdfs:subClassOf
                 [ a owl:Restriction ; owl:onProperty ex:p ; owl:hasValue {filler} ] ."
        )
    };
    for filler in ["\"literal\"", "ex:c"] {
        let surface = complete(&ontology(filler)).expect("a well-formed axiom");
        for class in ["A", "B"] {
            assert_eq!(
                class_status(&surface, &format!("{EXS}q"), &format!("{EXS}{class}")),
                SchemaCoverageStatus::IncludedUnshaped,
                "{class} ⊑ ∃p.{{{filler}}} and domain(p) = D entail {class} ⊑ D"
            );
        }
    }
    // Neighbour: a class outside the union stays out of D.
    let surface = complete(&ontology("\"literal\"")).expect("a well-formed axiom");
    assert_eq!(
        class_status(&surface, &format!("{EXS}q"), &format!("{EXS}C")),
        SchemaCoverageStatus::ExcludedDomain
    );
}

#[test]
fn universal_restrictions_on_owl_thing_are_global_ranges() {
    let surface = complete(
        "ex:A a owl:Class . ex:C a owl:Class .
         ex:p a owl:ObjectProperty .
         owl:Thing rdfs:subClassOf
             [ a owl:Restriction ; owl:onProperty ex:p ; owl:allValuesFrom ex:A ] .",
    )
    .expect("global range");
    let p = &surface.classes[&format!("{EXS}C")].properties[&format!("{EXS}p")];
    assert_eq!(p.ranges, vec![OntologyExpression::Named(format!("{EXS}A"))]);
    let reported = manifest_outcomes(&surface, None, &format!("all(<{EXS}p>,<{EXS}A>)"));
    assert_eq!(reported.len(), 1, "{reported:?}");
    assert!(reported[0].1.contains("range"), "{reported:?}");
}

#[test]
fn restrictions_on_named_inverses_resolve_to_the_named_property() {
    let surface = complete(
        "ex:made a owl:ObjectProperty ; owl:inverseOf ex:maker .
         ex:maker a owl:ObjectProperty .
         ex:Thingy a owl:Class . ex:Person a owl:Class .
         ex:Z a owl:Class ; rdfs:subClassOf
             [ a owl:Restriction ; owl:onProperty [ owl:inverseOf ex:made ] ;
               owl:someValuesFrom ex:Person ] ,
             [ a owl:Restriction ; owl:onProperty [ owl:inverseOf ex:unpaired ] ;
               owl:someValuesFrom ex:Person ] .
         ex:unpaired a owl:ObjectProperty .",
    )
    .expect("inverse restrictions");
    let resolved = manifest_outcomes(
        &surface,
        Some("Z"),
        &format!("some(<{EXS}maker>,<{EXS}Person>)"),
    );
    assert_eq!(resolved.len(), 1, "inverse(made) is maker");
    assert_eq!(resolved[0].0, SchemaExpressionOutcome::Approximated);
    let unresolved = manifest_outcomes(
        &surface,
        Some("Z"),
        &format!("some(inverse(<{EXS}unpaired>),<{EXS}Person>)"),
    );
    assert_eq!(unresolved[0].0, SchemaExpressionOutcome::Unrepresented);
}

#[test]
fn any_restriction_emits_its_property_on_the_carrying_class() {
    let surface = complete(
        "ex:Elsewhere a owl:Class . ex:Z a owl:Class ; rdfs:subClassOf
             [ a owl:Restriction ; owl:onProperty ex:q ; owl:allValuesFrom xsd:integer ] ,
             [ a owl:Restriction ; owl:onProperty ex:q ; owl:maxCardinality 1 ] .
         ex:Y a owl:Class .
         ex:q a owl:DatatypeProperty ; rdfs:domain ex:Elsewhere .",
    )
    .expect("restricted property");
    assert_eq!(
        class_status(&surface, &format!("{EXS}q"), &format!("{EXS}Z")),
        SchemaCoverageStatus::IncludedUnshaped
    );
    assert_eq!(
        class_status(&surface, &format!("{EXS}q"), &format!("{EXS}Y")),
        SchemaCoverageStatus::ExcludedDomain,
        "a class that carries no restriction stays out of the domain"
    );
}

#[test]
fn axioms_once_ignored_are_reported_not_refused_when_malformed() {
    let surface = complete(
        "[ a owl:Restriction ; owl:someValuesFrom ex:B ] rdfs:subClassOf ex:A .
         [ rdfs:label \"no inverse\" ] rdfs:subPropertyOf ex:p .
         ex:x a [ a owl:Restriction ; owl:onProperty ex:p ] .
         ex:R a owl:Restriction ; owl:someValuesFrom ex:B .",
    )
    .expect("every one of these axioms was always accepted");
    let malformed = surface
        .class_expressions
        .axioms
        .iter()
        .flat_map(|axiom| &axiom.components)
        .filter(|component| component.outcome == SchemaExpressionOutcome::Unrepresented)
        .count();
    assert_eq!(malformed, 4, "{:#?}", surface.class_expressions.axioms);
}

#[test]
fn named_subject_class_constructors_are_equivalences() {
    let surface = complete(
        "ex:Day a owl:Class ; owl:oneOf ( ex:mon ex:tue ) .
         ex:B a owl:Class . ex:C a owl:Class .
         ex:BC a owl:Class ; owl:unionOf ( ex:B ex:C ) .
         ex:NotB a owl:Class ; owl:complementOf ex:B .
         ex:R a owl:Restriction ; owl:onProperty ex:p ; owl:someValuesFrom ex:B .
         ex:A a owl:Class ; rdfs:subClassOf ex:R .
         ex:p a owl:ObjectProperty .
         ex:q a owl:ObjectProperty ; rdfs:domain ex:BC .
         [ a owl:Restriction ; owl:onProperty ex:p ; owl:someValuesFrom ex:B ]
             owl:hasKey ( ex:p ) .",
    )
    .expect("named-subject constructors");
    let predicates: BTreeSet<&str> = surface
        .class_expressions
        .axioms
        .iter()
        .map(|axiom| axiom.provenance.predicate.as_str())
        .collect();
    for predicate in [
        "http://www.w3.org/2002/07/owl#oneOf",
        "http://www.w3.org/2002/07/owl#unionOf",
        "http://www.w3.org/2002/07/owl#complementOf",
        "http://www.w3.org/2002/07/owl#onProperty",
        "http://www.w3.org/2002/07/owl#hasKey",
    ] {
        assert!(
            predicates.contains(predicate),
            "{predicate} reported: {predicates:?}"
        );
    }
    assert_eq!(
        surface.classes[&format!("{EXS}Day")].focus.len(),
        1,
        "Day ≡ {{mon, tue}} enumerates its @id"
    );
    assert_eq!(
        surface.classes[&format!("{EXS}A")].properties[&format!("{EXS}p")]
            .restrictions
            .len(),
        1,
        "A ⊑ R carries R's restriction"
    );
    assert_eq!(
        class_status(&surface, &format!("{EXS}q"), &format!("{EXS}B")),
        SchemaCoverageStatus::IncludedUnshaped,
        "BC ≡ B ⊔ C makes B a subclass of BC"
    );
    // The neighbour: a named class with no constructor is no axiom.
    let plain = complete("ex:Day a owl:Class .").expect("plain class");
    assert_eq!(plain.class_expressions.axioms.len(), 0);
}

#[test]
fn approximate_named_datatype_ranges_are_reported_as_approximations() {
    let surface = complete(
        "ex:C a owl:Class .
         ex:real a owl:DatatypeProperty ; rdfs:range owl:real .
         ex:rational a owl:DatatypeProperty ; rdfs:range owl:rational .
         ex:json a owl:DatatypeProperty ; rdfs:range rdf:JSON .
         ex:xml a owl:DatatypeProperty ; rdfs:range rdf:XMLLiteral .
         ex:html a owl:DatatypeProperty ; rdfs:range rdf:HTML .
         ex:decimal a owl:DatatypeProperty ; rdfs:range xsd:decimal .
         ex:string a owl:DatatypeProperty ; rdfs:range xsd:string .",
    )
    .expect("datatype ranges");
    let precision = |local: &str| {
        property(&surface, &format!("{EXS}{local}"))
            .classes
            .iter()
            .find(|row| row.class_iri == format!("{EXS}C"))
            .expect("C row")
            .precision
    };
    for local in ["real", "rational", "json", "xml", "html"] {
        assert_eq!(
            precision(local),
            SchemaCoveragePrecision::RepresentationApproximation,
            "{local}: the lexical form is not judged"
        );
    }
    // Read by value, a decimal range admits every literal typed
    // owl:rational, whose value no pattern judges.
    assert_eq!(
        precision("decimal"),
        SchemaCoveragePrecision::RepresentationApproximation
    );
    // A string range holds literals exactly, but admits a node, which
    // may denote a string, unjudged.
    assert_eq!(
        precision("string"),
        SchemaCoveragePrecision::RepresentationApproximation
    );
}

#[test]
fn dense_iri_only_ranges_within_the_cell_ceiling_are_not_refused() {
    use std::fmt::Write as _;
    // 25,000 classes × 9 domainless properties × 5 ranges is over a
    // million range expressions in 225,045 coverage cells, under the
    // one-million-cell ceiling.
    let mut ontology = String::new();
    for range in 0..5 {
        let _ = writeln!(ontology, "ex:R{range} a owl:Class .");
    }
    for property in 0..9 {
        let _ = write!(ontology, "ex:p{property} a owl:ObjectProperty ; rdfs:range");
        for range in 0..5 {
            let _ = write!(
                ontology,
                "{} ex:R{range}",
                if range == 0 { "" } else { " ," }
            );
        }
        ontology.push_str(" .\n");
    }
    for class in 0..25_000 {
        let _ = writeln!(ontology, "ex:C{class} a owl:Class .");
    }
    let shape_dataset =
        crate::text_ingest::parse_turtle_to_dataset(PREFIXES, None).expect("shape Turtle");
    let shapes = from_dataset(&shape_dataset).expect("shape graph");
    let dataset =
        crate::text_ingest::parse_turtle_to_dataset(&format!("{PREFIXES}{ontology}"), None)
            .expect("ontology Turtle");
    let report = SchemaCompileRequest::new(
        &shapes,
        &namespaces(),
        dataset.as_ref(),
        SchemaSurfaceMode::OntologyComplete,
    )
    .coverage_report()
    .expect("an IRI-only ontology within the cell ceiling compiles");
    assert_eq!(report.properties.len(), 9);
}
