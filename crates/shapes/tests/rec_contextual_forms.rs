// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Contextual syntax and result semantics under the 2017 Recommendation.

use std::sync::Arc;

use purrdf_shapes::engine::{self, PreparedShapes, ValidationOptions};
use purrdf_shapes::model::sh;
use purrdf_shapes::product::{HostBindings, ShapesProduct, ShapesProfile};
use purrdf_shapes::profile::ShaclProfile;
use purrdf_shapes::report::CompleteValidationError;
use purrdf_shapes::rules::{RuleOptions, RuleSource, run_rules_with_options};
use purrdf_shapes::shapes::Shapes;
use purrdf_shapes::text_ingest::parse_turtle_to_dataset;
use purrdf_shapes::{PreparationRefusal, ShapesError};

const PREFIXES: &str = r"
    @prefix ex: <http://example.org/> .
    @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
    @prefix sh: <http://www.w3.org/ns/shacl#> .
    @prefix shnex: <http://www.w3.org/ns/shacl-node-expr#> .
    @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
";
const REC: ShaclProfile = ShaclProfile::REC_20170720;
const LATEST: ShaclProfile = ShaclProfile::ED_20261126;

fn options(profile: ShaclProfile) -> ValidationOptions {
    ValidationOptions::default().with_profile(profile)
}

fn parse(profile: ShaclProfile, shapes: &str) -> Result<Shapes, CompleteValidationError> {
    engine::parse_shapes_with_options(
        &format!("{PREFIXES}\n{shapes}"),
        None,
        None,
        None,
        &purrdf_shapes::ShapesImports::new(),
        &options(profile),
    )
}

fn assert_rec_refusal(shapes: &str, iri: &str, rule: &str) {
    let refusal = parse(REC, shapes).unwrap_err();
    let CompleteValidationError::Shapes(ShapesError::Preparation(
        PreparationRefusal::InvalidRecommendationForm {
            profile,
            occurrence,
            predicate,
            section,
            ..
        },
    )) = refusal
    else {
        panic!("expected a typed REC form refusal, got {refusal}");
    };
    assert_eq!(profile, REC);
    assert_eq!(occurrence.shape.to_string(), "<http://example.org/S>");
    assert_eq!(predicate, iri);
    assert_eq!(section, rule);
}

fn assert_rebuild_refusal(error: ShapesError, expected_node: &str, expected_term: &str) {
    let ShapesError::Preparation(PreparationRefusal::MissingContextualExecution {
        profile,
        node,
        term,
    }) = error
    else {
        panic!("expected a typed rebuild refusal, got {error}");
    };
    assert_eq!(profile, LATEST);
    assert_eq!(node.to_string(), expected_node);
    assert_eq!(term, expected_term);
}

fn rebuild_for_latest(prepared: &PreparedShapes, node: &str, term: &str) -> PreparedShapes {
    let bytes = prepared
        .to_product(
            &ShapesProfile::CORE,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .unwrap();
    let product = || ShapesProduct::open(&bytes).unwrap();
    let host = HostBindings::empty();
    let latest = options(LATEST);
    let Err(CompleteValidationError::Shapes(error)) =
        product().admit_with_options(&ShapesProfile::CORE, &host, &latest)
    else {
        panic!("restore must refuse to omit the requested execution role");
    };
    assert_rebuild_refusal(error, node, term);
    product()
        .rebuild_with_options(&ShapesProfile::CORE, &host, &latest)
        .unwrap()
}

#[test]
fn rec_retarget_refuses_the_later_form_at_its_authored_path() {
    let shapes = "
        ex:S sh:targetNode ex:n; sh:property [
            sh:path ex:p; sh:class ( ex:C ex:D )
        ] .
    ";
    let data = parse_turtle_to_dataset("", None).unwrap();
    let later = PreparedShapes::new(Arc::new(parse(LATEST, shapes).unwrap()));
    assert!(later.bind_shared_dataset(Arc::clone(&data)).is_ok());
    let Err(error) = later
        .with_validation_options(options(REC))
        .bind_shared_dataset(data)
    else {
        panic!("rebinding must not run the later parameter form");
    };
    let ShapesError::Preparation(PreparationRefusal::InvalidRecommendationForm {
        profile,
        predicate,
        occurrence,
        ..
    }) = &error
    else {
        panic!("expected a typed REC form refusal, got {error}");
    };
    assert_eq!(*profile, REC);
    assert_eq!(*predicate, sh::CLASS);
    assert_eq!(
        occurrence.location,
        "<http://example.org/S> / <http://www.w3.org/ns/shacl#property> / <http://www.w3.org/ns/shacl#class>"
    );
    let diagnostic = error.to_string();
    assert!(diagnostic.contains(&occurrence.location));
    assert!(diagnostic.contains("has a blank-node value"));
    assert!(!diagnostic.contains("_:"));
}

#[test]
fn rec_shared_parameters_read_older_forms_in_their_original_roles() {
    for (predicate, later, earlier, rule) in [
        ("targetNode", "[ sh:path ex:q ]", "ex:n", "2.1.3.1"),
        ("targetNode", "[]", "ex:n", "2.1.3.1"),
        ("targetNode", "<<( ex:s ex:p ex:o )>>", "ex:n", "2.1.3.1"),
        ("closed", "sh:ByTypes", "true", "4.8.1"),
        ("class", "( ex:C ex:D )", "ex:C", "4.1.1"),
        (
            "datatype",
            "( xsd:string xsd:integer )",
            "xsd:string",
            "4.1.2",
        ),
        ("nodeKind", "( sh:IRI sh:Literal )", "sh:IRI", "4.1.3"),
        ("nodeKind", "sh:TripleTerm", "sh:BlankNodeOrIRI", "4.1.3"),
        ("equals", "[ sh:inversePath ex:q ]", "ex:q", "4.5.1"),
        ("disjoint", "[ sh:inversePath ex:q ]", "ex:q", "4.5.2"),
        ("lessThan", "[ sh:inversePath ex:q ]", "ex:q", "4.5.3"),
        (
            "lessThanOrEquals",
            "[ sh:inversePath ex:q ]",
            "ex:q",
            "4.5.4",
        ),
    ] {
        let shape =
            |value| format!("ex:S a sh:PropertyShape; sh:path ex:p; sh:{predicate} {value} .");
        assert!(parse(REC, &shape(earlier)).is_ok(), "older sh:{predicate}");
        assert!(
            parse(LATEST, &shape(later)).is_ok(),
            "later sh:{predicate} {later}"
        );
        assert_rec_refusal(
            &shape(later),
            &format!("http://www.w3.org/ns/shacl#{predicate}"),
            &format!("REC §{rule}"),
        );
    }
    assert!(
        parse(
            REC,
            r#"ex:S sh:targetNode "literal"; sh:nodeKind sh:Literal ."#
        )
        .is_ok()
    );
    assert!(
        parse(
            REC,
            "ex:C rdf:first ex:Member; rdf:rest rdf:nil .
             ex:Datatype rdf:first xsd:string; rdf:rest rdf:nil .
             ex:S sh:targetNode ex:n; sh:class ex:C .
             ex:P sh:path ex:p; sh:targetNode ex:n; sh:datatype ex:Datatype .",
        )
        .is_ok(),
        "the RDF list triples do not displace the ordinary IRI value role"
    );
}

#[test]
fn rec_active_af_expressions_do_not_acquire_later_structural_operators() {
    for (head, expression) in [
        (
            "shacl#select",
            r#"[ sh:select "SELECT (true AS ?ok) WHERE {}" ]"#,
        ),
        ("shacl#sparqlExpr", r#"[ sh:sparqlExpr "true" ]"#),
        ("shacl-node-expr#if", "[ shnex:if true; shnex:then true ]"),
        ("shacl-node-expr#arg", "[ shnex:arg 1 ]"),
        ("shacl-node-expr#var", r#"[ shnex:var "focusNode" ]"#),
        (
            "shacl-node-expr#limit",
            "[ shnex:limit 1; shnex:nodes ( true ) ]",
        ),
        (
            "shacl-node-expr#offset",
            "[ shnex:offset 0; shnex:nodes ( true ) ]",
        ),
    ] {
        let shape = format!("ex:S sh:targetNode ex:n; sh:expression {expression} .");
        assert!(parse(LATEST, &shape).is_ok(), "later call {expression}");
        assert_rec_refusal(
            &shape,
            &format!("http://www.w3.org/ns/{head}"),
            "SHACL Advanced Features §§6.4 and 7–8",
        );
    }
    let data = parse_turtle_to_dataset("", None).unwrap();
    let earlier_call = r#"
        sh:select a sh:SPARQLFunction; sh:ask "ASK {}" .
        ex:raw shnex:var "not active"; sh:select "not a query" .
        ex:S sh:targetNode ex:n; sh:expression [ sh:select () ] .
    "#;
    let earlier_call = parse(REC, earlier_call).unwrap();
    assert!(
        engine::validate_complete_dataset(Arc::clone(&data), Arc::new(earlier_call))
            .unwrap()
            .legacy()
            .conforms
    );
    assert!(
        parse(
            REC,
            "ex:raw shnex:var 1 . ex:S sh:targetNode ex:n; sh:expression ex:raw ."
        )
        .is_ok()
    );
    let earlier_focus = parse(REC, "ex:S sh:targetNode ex:n; sh:expression sh:this .").unwrap();
    let rebound =
        PreparedShapes::new(Arc::new(earlier_focus)).with_validation_options(options(LATEST));
    assert!(matches!(
        rebound.bind_shared_dataset(data),
        Err(ShapesError::Preparation(
            PreparationRefusal::IncompatibleNodeExpressionGrammar(LATEST)
        ))
    ));
}

#[test]
fn rec_default_value_is_metadata_even_when_the_model_is_reused() {
    let shapes = "ex:S sh:targetNode ex:n; sh:property ex:P .
        ex:P sh:path ex:p; sh:defaultValue ex:missing; sh:minCount 1 .";
    let data = parse_turtle_to_dataset("", None).unwrap();
    let check = |profile| {
        engine::validate_complete_dataset(
            Arc::clone(&data),
            Arc::new(parse(profile, shapes).unwrap()),
        )
        .unwrap()
        .legacy()
        .conforms
    };
    assert!(check(LATEST), "later profiles compute the fallback");
    assert!(
        parse(
            REC,
            "ex:S sh:targetNode ex:n; sh:property [
                sh:path [ sh:inversePath ex:p ]; sh:defaultValue ex:a, ex:b
            ] ."
        )
        .is_ok(),
        "2017 metadata is not a computation over an IRI predicate"
    );
    let rebound = PreparedShapes::new(Arc::new(parse(LATEST, shapes).unwrap()))
        .with_validation_options(options(REC))
        .bind_shared_dataset(Arc::clone(&data))
        .unwrap()
        .validate()
        .unwrap();
    assert!(
        !check(REC) && !rebound.conforms,
        "REC checks only the path values"
    );
    let rec = PreparedShapes::new(Arc::new(parse(REC, shapes).unwrap()));
    let property = "<http://example.org/P>";
    let rebuilt = rebuild_for_latest(&rec, property, sh::DEFAULT_VALUE);
    let Err(error) = rec
        .with_validation_options(options(LATEST))
        .bind_shared_dataset(Arc::clone(&data))
    else {
        panic!("retargeting must refuse to omit the requested default");
    };
    assert_rebuild_refusal(error, property, sh::DEFAULT_VALUE);
    assert!(
        rebuilt
            .bind_shared_dataset(data)
            .unwrap()
            .validate()
            .unwrap()
            .conforms
    );
}

#[test]
fn rec_triple_rules_do_not_acquire_an_unattached_global_execution_role() {
    let shapes = "
        ex:S sh:targetNode ex:n; sh:rule ex:Attached .
        ex:Attached a sh:TripleRule; sh:subject ex:n; sh:predicate ex:p; sh:object ex:attached .
        ex:Global a sh:TripleRule; sh:subject ex:n; sh:predicate ex:p; sh:object ex:global .
    ";
    let data = parse_turtle_to_dataset("", None).unwrap();
    let answers = |shapes: &Shapes| {
        let answer =
            run_rules_with_options(RuleSource::Shapes(shapes), &data, &RuleOptions::default())
                .unwrap();
        let mut objects = answer
            .inferred()
            .iter()
            .map(|row| row[2].to_string())
            .collect::<Vec<_>>();
        objects.sort_unstable();
        objects
    };
    let mut latest = parse(LATEST, shapes).unwrap();
    assert_eq!(
        answers(&latest),
        [
            "<http://example.org/attached>",
            "<http://example.org/global>"
        ]
    );
    latest.set_validation_options(options(REC));
    let fresh = parse(REC, shapes).unwrap();
    for instance in [&fresh, &latest] {
        assert_eq!(answers(instance), ["<http://example.org/attached>"]);
    }
    let global = "<http://example.org/Global>";
    let rebuilt = rebuild_for_latest(
        &PreparedShapes::new(Arc::new(fresh.clone())),
        global,
        sh::TRIPLE_RULE,
    );
    let mut rebound = fresh;
    rebound.set_validation_options(options(LATEST));
    let Err(error) =
        run_rules_with_options(RuleSource::Shapes(&rebound), &data, &RuleOptions::default())
    else {
        panic!("retargeting must refuse to omit the requested global rule");
    };
    assert_rebuild_refusal(error, global, sh::TRIPLE_RULE);
    assert_eq!(
        answers(rebuilt.shapes()),
        [
            "<http://example.org/attached>",
            "<http://example.org/global>"
        ]
    );
}

#[test]
fn rec_any_reported_severity_blocks_conformance_without_renaming_it() {
    let data = parse_turtle_to_dataset("", None).unwrap();
    let mut conforming = Vec::new();
    for (value, iri) in [
        ("sh:Debug", "http://www.w3.org/ns/shacl#Debug"),
        ("sh:Trace", "http://www.w3.org/ns/shacl#Trace"),
        ("ex:Custom", "http://example.org/Custom"),
    ] {
        let shapes =
            format!("ex:S sh:targetNode ex:n; sh:nodeKind sh:Literal; sh:severity {value} .");
        for profile in [LATEST, REC] {
            let shapes = Arc::new(parse(profile, &shapes).unwrap());
            let report = engine::validate_complete_dataset(Arc::clone(&data), shapes).unwrap();
            let report = report.legacy();
            let [result] = report.results.as_slice() else {
                panic!("expected the severity of one real result under {profile}");
            };
            assert_eq!(result.severity.iri(), iri);
            if profile == LATEST {
                assert!(report.conforms, "the later default set excludes {value}");
            } else if report.conforms {
                conforming.push(value);
            }
        }
    }
    assert!(
        conforming.is_empty(),
        "REC reports with results conformed: {conforming:?}"
    );
    let nested = "
        ex:S sh:targetNode ex:n; sh:node ex:Inner .
        ex:Inner sh:nodeKind sh:Literal; sh:severity ex:Custom .
    ";
    for (profile, conforms) in [(REC, false), (LATEST, true)] {
        let shapes = Arc::new(parse(profile, nested).unwrap());
        let report = engine::validate_complete_dataset(Arc::clone(&data), shapes).unwrap();
        assert_eq!(
            report.legacy().conforms,
            conforms,
            "nested result under {profile}"
        );
    }
}
