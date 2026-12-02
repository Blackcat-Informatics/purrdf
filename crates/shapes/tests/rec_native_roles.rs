// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Later native vocabulary has no executable role under the 2017 law.

#[path = "support/turtle.rs"]
mod turtle;

use std::sync::Arc;

use purrdf_rdf::canonical_flat_nquads;
use purrdf_shapes::engine::{
    PreparedShapes, ValidationOptions, parse_shapes_with_options, validate_complete_dataset,
    validate_dataset_with_shapes_graph,
};
use purrdf_shapes::model::sh;
use purrdf_shapes::product::{HostBindings, ShapesProduct, ShapesProfile};
use purrdf_shapes::report::{CompleteValidationError, InertRolePosition, InertRoleReason};
use purrdf_shapes::rules::{RuleOptions, RuleProcessor, RuleSource, run_rules_with_options};
use purrdf_shapes::shapes::Shapes;
use purrdf_shapes::term::{NamedNode, Term};
use purrdf_shapes::{PreparationRefusal, ShaclProfile, ShapesError, ShapesImports};

const PREFIXES: &str = "
@prefix ex:    <http://example.org/> .
@prefix rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix sh:    <http://www.w3.org/ns/shacl#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
";
const REC: ShaclProfile = ShaclProfile::REC_20170720;
const LATEST: ShaclProfile = ShaclProfile::ED_20261126;

#[test]
fn complete_advisories_preserve_validation_and_survive_product_restore() {
    use InertRolePosition::{ConstraintParameter, ContextualForm, DataTarget, NativeRole};
    use InertRoleReason::{MetadataOnly, NotInProfile};

    let base = "ex:S sh:targetNode ex:item; sh:nodeKind sh:Literal; sh:property ex:P .
                ex:P sh:path ex:p .";
    let roles = r#"
        ex:P sh:minListLength 2; sh:defaultValue ex:fallback .
        ex:R rdf:reifies <<( ex:S sh:nodeKind sh:Literal )>>; sh:message "draft" .
        ex:Unused rdf:reifies <<( ex:S sh:nodeKind sh:IRI )>>; sh:severity sh:Info .
        ex:Ordinary sh:minListLength 12 .
        ex:Abstract a sh:NodeExpressionFunction .
        ex:F a sh:SPARQLFunction; sh:parameter ex:Arg; sh:ask "ASK {}" .
        ex:Arg sh:path ex:arg; sh:defaultValue ex:documented; sh:minListLength 1; sh:minCount 1 .
    "#;
    let control_data = turtle::data(PREFIXES, "ex:other sh:shape ex:Unknown .");
    let data = turtle::data(
        PREFIXES,
        "ex:linked sh:shape ex:S . ex:other sh:shape ex:Unknown .",
    );
    let body = format!("{base}\n{roles}");
    let rec_body = format!(
        r#"{body}
        ex:Doc rdf:reifies <<( ex:Arg sh:minCount 1 )>>; sh:message "documentation" ."#
    );
    let parsed = Arc::new(parse(REC, &rec_body).unwrap());
    let report = validate_complete_dataset(Arc::clone(&data), Arc::clone(&parsed)).unwrap();
    let control =
        validate_complete_dataset(control_data, Arc::new(parse(REC, base).unwrap())).unwrap();

    let actual: Vec<_> = report
        .inert_roles()
        .iter()
        .map(|role| {
            assert_eq!(role.profile(), REC);
            (
                role.owner().to_string(),
                role.term().as_str(),
                role.position().clone(),
                role.reason(),
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            (
                "<http://example.org/P>".into(),
                sh::DEFAULT_VALUE,
                ContextualForm,
                MetadataOnly
            ),
            (
                "<http://example.org/P>".into(),
                sh::MIN_LIST_LENGTH,
                NativeRole,
                NotInProfile
            ),
            (
                "<http://example.org/S>".into(),
                sh::MESSAGE,
                ConstraintParameter {
                    parameter: NamedNode::from(sh::NODE_KIND)
                },
                NotInProfile
            ),
            (
                "<http://example.org/S>".into(),
                sh::SHAPE,
                DataTarget,
                NotInProfile
            ),
        ]
    );
    assert_eq!(control.inert_roles(), []);
    assert!(!report.legacy().conforms);
    assert_eq!(report.results().len(), 1);
    assert_eq!(
        report.legacy().to_ntriples().unwrap(),
        control.legacy().to_ntriples().unwrap()
    );
    let canonical = |report: &purrdf_shapes::report::CompleteValidationReport| {
        canonical_flat_nquads(
            &report.to_dataset().unwrap(),
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .unwrap()
    };
    assert_eq!(canonical(&report).nquads(), canonical(&control).nquads());

    let bytes = PreparedShapes::new(parsed)
        .to_product(
            &ShapesProfile::CORE,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .unwrap();
    let restored = ShapesProduct::open(&bytes)
        .unwrap()
        .admit_with_options(
            &ShapesProfile::CORE,
            &HostBindings::empty(),
            &ValidationOptions::default().with_profile(REC),
        )
        .unwrap();
    let retained = restored
        .bind_complete_shared_dataset(Arc::clone(&data))
        .unwrap()
        .validate()
        .unwrap();
    assert_eq!(retained.inert_roles(), report.inert_roles());

    let active = validate_complete_dataset(data, Arc::new(parse(LATEST, &body).unwrap())).unwrap();
    assert_eq!(active.inert_roles(), []);
    assert!(
        active.legacy().results.iter().any(|result| matches!(
            &result.focus_node,
            Term::NamedNode(node) if node.as_str() == "http://example.org/linked"
        )),
        "the later law executes the data-side target",
    );
}

#[test]
fn recommendation_admission_preserves_the_asserted_shapes_graph() {
    let body = r"
        ex:Class a sh:ShapeClass; sh:targetWhere ex:Condition .
        ex:Condition sh:property [ sh:path ex:p; sh:values ( ex:v ) ] .
        ex:Function a sh:ListParameterExpressionFunction; sh:bodyExpression [ ex:metadata ex:v ] .
        ex:Rules a sh:RuleSet; sh:hasRule ex:Unused .
    ";
    let raw = turtle::data(PREFIXES, body);
    let parsed = parse(REC, body).expect("later roles remain lawful RDF");
    let canonical = |dataset| {
        canonical_flat_nquads(
            dataset,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .expect("canonicalize the asserted graph")
    };
    assert_eq!(
        canonical(parsed.dataset().as_ref()).nquads(),
        canonical(raw.as_ref()).nquads()
    );
}

#[test]
fn new_shape_class_and_where_roles_do_not_choose_rec_focus_nodes() {
    let data = turtle::data(PREFIXES, "ex:item a ex:Implicit, ex:Ordinary .");
    let shapes = format!(
        "{PREFIXES}
        ex:Implicit a sh:ShapeClass; sh:nodeKind sh:Literal .
        ex:Ordinary a rdfs:Class, sh:NodeShape; sh:nodeKind sh:Literal .
        ex:Selected sh:targetWhere ex:Gate; sh:nodeKind sh:Literal .
        ex:Gate sh:in ( ex:item ) .
        ex:Declared sh:targetNode ex:item; sh:nodeKind sh:Literal ."
    );
    for (profile, asserted, expected) in [
        (REC, "", vec!["Declared", "Ordinary"]),
        (
            LATEST,
            "",
            vec!["Declared", "Implicit", "Ordinary", "Selected"],
        ),
        (
            REC,
            "sh:ShapeClass rdfs:subClassOf sh:NodeShape, rdfs:Class .",
            vec!["Declared", "Implicit", "Ordinary"],
        ),
    ] {
        let shapes = parse_shapes_with_options(
            &format!("{shapes}\n{asserted}"),
            None,
            None,
            None,
            &ShapesImports::new(),
            &ValidationOptions::default().with_profile(profile),
        )
        .expect("each law accepts the shape graph as RDF");
        let report = validate_dataset_with_shapes_graph(&data, &shapes, None)
            .expect("validate the declared and implicit targets");
        let mut actual: Vec<_> = report
            .results
            .iter()
            .map(|result| {
                assert_eq!(result.focus_node.to_string(), "<http://example.org/item>");
                result.source_shape.to_string()
            })
            .collect();
        actual.sort_unstable();
        let expected: Vec<_> = expected
            .into_iter()
            .map(|shape| format!("<http://example.org/{shape}>"))
            .collect();
        assert_eq!(actual, expected, "profile {}", profile.id());
    }
    let inert = "ex:S sh:targetNode ex:item; sh:targetWhere ex:S .";
    assert!(
        parse(REC, inert).is_ok(),
        "the inactive target adds no refers edge"
    );
    assert!(
        parse(LATEST, inert).is_err(),
        "a current self-target requires a recursion law"
    );
}

#[test]
fn later_built_in_parameters_are_inert_at_rec_constraint_sites() {
    // Every current case produces one result; the ordinary minCount control
    // always produces one. No REC result can be attributed to a later role.
    for (parameter, value, data) in [
        ("minListLength", "2", "ex:item ex:p ( ex:entry ) ."),
        ("maxListLength", "0", "ex:item ex:p ( ex:entry ) ."),
        (
            "uniqueMembers",
            "true",
            "ex:item ex:p ( ex:entry ex:entry ) .",
        ),
        (
            "memberShape",
            "[ sh:nodeKind sh:Literal ]",
            "ex:item ex:p ( ex:entry ) .",
        ),
        ("singleLine", "true", r#"ex:item ex:p "line\nbreak" ."#),
        ("rootClass", "ex:C", "ex:item ex:p ex:entry ."),
        (
            "someValue",
            "[ sh:nodeKind sh:Literal ]",
            "ex:item ex:p ex:entry .",
        ),
        ("subsetOf", "ex:q", "ex:item ex:p ex:entry ."),
        ("reificationRequired", "true", "ex:item ex:p ex:entry ."),
        (
            "reifierShape",
            "[ sh:nodeKind sh:Literal ]",
            "ex:item ex:p ex:entry . ex:stmt rdf:reifies <<(ex:item ex:p ex:entry)>> .",
        ),
    ] {
        let shapes = format!(
            "{PREFIXES}
            ex:Later a sh:PropertyShape; sh:targetNode ex:item;
                sh:path ex:p; sh:{parameter} {value} .
            ex:Control a sh:PropertyShape; sh:targetNode ex:item;
                sh:path ex:missing; sh:minCount 1 ."
        );
        let data = turtle::data(PREFIXES, data);
        for (profile, expected_count) in [(REC, 1), (LATEST, 2)] {
            let shapes = parse_shapes_with_options(
                &shapes,
                None,
                None,
                None,
                &ShapesImports::new(),
                &ValidationOptions::default().with_profile(profile),
            )
            .expect("the shape graph loads in both laws");
            let report = validate_dataset_with_shapes_graph(&data, &shapes, None)
                .expect("validate the shape graph");
            assert_eq!(
                report.results.len(),
                expected_count,
                "{parameter}, profile {}",
                profile.id()
            );
            assert!(report.results.iter().any(|result| {
                result.source_shape.to_string() == "<http://example.org/Control>"
            }));
        }
    }
}

#[test]
fn current_role_results_distinguish_colliding_values_and_computed_shapes() {
    for (parameter, component, violating, conforming) in [
        (
            "sh:uniqueValuesFor ex:id",
            sh::UNIQUE_VALUES_FOR_CONSTRAINT_COMPONENT,
            r#"ex:item ex:p ex:entry; ex:id "same" . ex:entry ex:id "same" ."#,
            r#"ex:item ex:p ex:entry; ex:id "same" . ex:entry ex:id "different" ."#,
        ),
        (
            "sh:nodeByExpression ex:Inner",
            sh::NODE_BY_EXPRESSION_CONSTRAINT_COMPONENT,
            "ex:item ex:p ex:entry .",
            "ex:item ex:p ex:entry . ex:entry a ex:Accepted .",
        ),
    ] {
        let body = format!(
            "ex:S sh:targetNode ex:item; sh:path ex:p; {parameter} .
             ex:Inner sh:class ex:Accepted ."
        );
        for profile in [REC, LATEST] {
            let parsed = parse(profile, &body).unwrap();
            for (input, expect_result) in [(violating, profile == LATEST), (conforming, false)] {
                let data = turtle::data(PREFIXES, input);
                let report = validate_dataset_with_shapes_graph(&data, &parsed, None).unwrap();
                assert_eq!(report.conforms, !expect_result, "{profile} {parameter}");
                if expect_result {
                    let [result] = report.results.as_slice() else {
                        panic!("{profile} must report exactly one result for {parameter}");
                    };
                    assert_eq!(result.source_constraint_component.as_str(), component);
                    assert_eq!(result.source_shape.to_string(), "<http://example.org/S>");
                    assert_eq!(
                        result.value.as_ref().unwrap().to_string(),
                        "<http://example.org/entry>"
                    );
                } else {
                    assert!(report.results.is_empty());
                }
            }
        }
    }
}

fn parse(profile: ShaclProfile, body: &str) -> Result<Shapes, CompleteValidationError> {
    parse_shapes_with_options(
        &format!("{PREFIXES}{body}"),
        None,
        None,
        None,
        &ShapesImports::new(),
        &ValidationOptions::default().with_profile(profile),
    )
}

#[test]
fn a_graph_declared_component_keeps_its_colliding_parameter() {
    let data = turtle::data(PREFIXES, "ex:item ex:p ex:entry .");
    for (value, conforms) in [("ex:entry", true), ("ex:other", false)] {
        let shapes = parse(
            REC,
            &format!(
                r#"
                ex:Component a sh:ConstraintComponent; sh:parameter [ sh:path sh:subsetOf ];
                    sh:validator [ a sh:SPARQLAskValidator;
                        sh:ask "ASK {{ FILTER($value = $subsetOf) }}" ] .
                ex:S sh:targetNode ex:item; sh:path ex:p; sh:subsetOf {value} .
                "#
            ),
        )
        .expect("the IRI still names an independently declared parameter");
        let answer = validate_dataset_with_shapes_graph(&data, &shapes, None).unwrap();
        assert_eq!(answer.conforms, conforms);
        for result in answer.results {
            assert_eq!(
                result.source_constraint_component.as_str(),
                "http://example.org/Component"
            );
        }
    }
}

#[test]
fn a_graph_declared_parameter_can_make_a_rec_root() {
    let declaration = r#"
        ex:Component a sh:ConstraintComponent; sh:parameter [ sh:path sh:memberShape ];
            sh:validator [ a sh:SPARQLAskValidator;
                sh:ask "ASK { FILTER($value = $memberShape) }" ] .
    "#;
    let body = "ex:S sh:memberShape ex:good . ex:Control a sh:NodeShape; sh:memberShape ex:good .";
    let control = "<http://example.org/Control>";
    for (component, expected) in [
        ("", &[control][..]),
        (declaration, &[control, "<http://example.org/S>"]),
    ] {
        let shapes = parse(REC, &format!("{component}{body}")).unwrap();
        let roots: Vec<_> = shapes
            .node_shapes
            .iter()
            .map(|shape| shape.id.to_string())
            .collect();
        assert_eq!(roots, expected);
    }
}

#[test]
fn later_expression_function_classes_do_not_replace_an_af_query() {
    let data = turtle::data(PREFIXES, "");
    let declarations = r#"
        ex:f a sh:SPARQLFunction, sh:ListParameterExpressionFunction;
            sh:ask "ASK {}"; sh:bodyExpression false .
        ex:Named a sh:NamedParameterExpressionFunction;
            sh:parameter [ sh:path ex:key; sh:keyParameter true ]; sh:bodyExpression true .
    "#;
    for (constraint, rec_conforms) in [
        ("sh:expression [ ex:f () ]", true),
        (
            r#"sh:sparql [ sh:select "SELECT $this WHERE { FILTER(ex:f()) }" ]"#,
            false,
        ),
    ] {
        let body = format!("{declarations}\nex:S sh:targetNode ex:item; {constraint} .");
        for (profile, conforms) in [(REC, rec_conforms), (LATEST, !rec_conforms)] {
            let parsed = parse(profile, &body).expect("the selected function body is well formed");
            assert_eq!(
                validate_dataset_with_shapes_graph(&data, &parsed, None)
                    .unwrap()
                    .conforms,
                conforms,
                "{profile} {constraint}",
            );
        }
    }

    let only_af = r#"
        ex:f a sh:SPARQLFunction; sh:ask "ASK {}"; sh:bodyExpression false .
        ex:S sh:targetNode ex:item; sh:expression [ ex:f () ] .
    "#;
    let parsed = parse(REC, only_af).expect("the additional body marker is inert");
    assert!(
        validate_dataset_with_shapes_graph(&data, &parsed, None)
            .unwrap()
            .conforms
    );
    assert!(parse(LATEST, only_af).is_err());

    let native = r"
        @prefix sparql: <http://www.w3.org/ns/sparql#> .
        sparql:abs a sh:ListParameterExpressionFunction .
    ";
    let name = "http://www.w3.org/ns/sparql#abs";
    let rec = parse(REC, native).unwrap();
    let latest = parse(LATEST, native).unwrap();
    assert!(rec.functions.resolve_expr(name).is_none());
    assert!(latest.functions.resolve_expr(name).is_some());
    for (model, profile) in [(rec, LATEST), (latest, REC)] {
        let rebound = PreparedShapes::new(Arc::new(model))
            .with_validation_options(ValidationOptions::default().with_profile(profile));
        assert!(matches!(
            rebound.bind_shared_dataset(Arc::clone(&data)),
            Err(ShapesError::Preparation(PreparationRefusal::IncompatibleNativeRole {
                profile: actual,
                term: sh::LIST_PARAMETER_EXPRESSION_FUNCTION,
                ..
            })) if actual == profile
        ));
    }
}

#[test]
fn computed_values_require_matching_retained_law_and_rebuild_from_source() {
    let data = turtle::data(PREFIXES, "");
    let shapes = "
        ex:S sh:targetNode ex:item; sh:path ex:p;
            sh:values ex:computed; sh:minCount 1 .
    ";
    let check = |prepared: &PreparedShapes, conforms| {
        assert_eq!(
            prepared
                .bind_shared_dataset(Arc::clone(&data))
                .unwrap()
                .validate()
                .unwrap()
                .conforms,
            conforms,
        );
    };
    let incompatible = |error: &ShapesError, profile| {
        assert!(
            matches!(
                error,
                ShapesError::Preparation(PreparationRefusal::IncompatibleNativeRole {
                    profile: actual,
                    node,
                    term: sh::VALUES,
                }) if *actual == profile && node.to_string() == "<http://example.org/S>"
            ),
            "{error:?}"
        );
    };
    for (source, request, conforms) in [(REC, LATEST, false), (LATEST, REC, true)] {
        let source_model = PreparedShapes::new(Arc::new(parse(source, shapes).unwrap()));
        check(&source_model, conforms);
        let bytes = source_model
            .to_product(
                &ShapesProfile::CORE,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None,
                ),
            )
            .unwrap();
        let product = || ShapesProduct::open(&bytes).unwrap();
        let host = HostBindings::empty();
        let request_options = ValidationOptions::default().with_profile(request);
        let restored = product()
            .admit_with_options(
                &ShapesProfile::CORE,
                &host,
                &ValidationOptions::default().with_profile(source),
            )
            .unwrap();
        check(&restored, conforms);
        let rebound_error = source_model
            .with_validation_options(request_options.clone())
            .bind_shared_dataset(Arc::clone(&data))
            .expect_err("retarget must not silently reuse predating lowering");
        incompatible(&rebound_error, request);
        let Err(CompleteValidationError::Shapes(restore_error)) =
            product().admit_with_options(&ShapesProfile::CORE, &host, &request_options)
        else {
            panic!("product admission must retain the native refusal");
        };
        incompatible(&restore_error, request);
        let rebuilt = product()
            .rebuild_with_options(&ShapesProfile::CORE, &host, &request_options)
            .unwrap();
        check(&rebuilt, !conforms);
    }
}

#[test]
fn later_rule_declarations_and_metadata_leave_attached_af_running() {
    let shapes = r#"
        ex:S sh:targetNode ex:item; sh:rule ex:Attached .
        ex:Attached a sh:TripleRule;
            sh:subject ex:item; sh:predicate ex:marker; sh:object ex:attached;
            sh:order 1; sh:layer 2; sh:runOnce true;
            sh:expectedPredicate ex:marker; sh:ruleProcessor ex:Processor .
        ex:Template a sh:SPARQLRuleTemplate;
            sh:construct """CONSTRUCT { <http://example.org/item> <http://example.org/marker>
                <http://example.org/fromTemplate> } WHERE {}""" .
        ex:Global a ex:Template .
        ex:Imported a sh:RuleSet; sh:hasRule ex:Global .
        ex:Selected a sh:RuleSet; sh:hasRule ex:Attached; sh:includesRuleSet ex:Imported .
    "#;
    let data = turtle::data(PREFIXES, "");
    let run = |shapes: &Shapes, options: &RuleOptions| {
        let inference = run_rules_with_options(RuleSource::Shapes(shapes), &data, options).unwrap();
        let mut objects: Vec<_> = inference
            .inferred()
            .iter()
            .map(|row| row[2].to_string())
            .collect();
        objects.sort_unstable();
        objects
    };
    let rec = parse(REC, shapes).expect("later declarations are inert RDF");
    let report = validate_complete_dataset(Arc::clone(&data), Arc::new(rec.clone())).unwrap();
    assert!(
        report.inert_roles().iter().any(|role| role.term().as_str() == sh::HAS_RULE
            && matches!(role.owner(), Term::NamedNode(owner) if owner.as_str() == "http://example.org/Selected")),
        "a declared rule set's membership is inactive even when the member is an attached rule",
    );
    assert_eq!(
        run(&rec, &RuleOptions::default()),
        ["<http://example.org/attached>"],
    );
    let latest = parse(LATEST, shapes).expect("the newer declarations are valid");
    assert!(
        run_rules_with_options(RuleSource::Shapes(&latest), &data, &RuleOptions::default())
            .is_err(),
        "a current rule requests the processor",
    );
    let processor = Term::NamedNode(NamedNode::from("http://example.org/Processor"));
    let options = RuleOptions::default().with_rule_processor(processor, RuleProcessor::Standard);
    assert_eq!(
        run(&latest, &options),
        [
            "<http://example.org/attached>",
            "<http://example.org/fromTemplate>"
        ],
    );
    let imported = options.with_rule_sets([NamedNode::from("http://example.org/Imported")]);
    assert_eq!(
        run(&latest, &imported),
        ["<http://example.org/fromTemplate>"],
    );
    assert!(
        run_rules_with_options(RuleSource::Shapes(&rec), &data, &imported).is_err(),
        "selecting an inactive rule set must not silently execute its members",
    );
    let malformed = shapes.replace("sh:layer 2", "sh:layer [], 'not an order'");
    let rec = parse(REC, &malformed).expect("inactive layer data do not select a scheduler");
    assert_eq!(
        run(&rec, &RuleOptions::default()),
        ["<http://example.org/attached>"],
    );
    assert!(parse(LATEST, &malformed).is_err());

    let independent = r#"
        ex:Untyped sh:hasRule ex:Global .
        ex:Global a sh:SPARQLRule; sh:construct """CONSTRUCT {
            <http://example.org/item> <http://example.org/marker>
            <http://example.org/independent> } WHERE {}""" .
    "#;
    for profile in [REC, LATEST] {
        let shapes = Arc::new(parse(profile, independent).unwrap());
        assert_eq!(
            run(&shapes, &RuleOptions::default()),
            ["<http://example.org/independent>"],
        );
        let report = validate_complete_dataset(Arc::clone(&data), shapes).unwrap();
        assert_eq!(report.inert_roles(), []);
    }
    let missing_type = independent.replace("a sh:SPARQLRule; ", "");
    assert!(parse(REC, &missing_type).is_ok());
    assert!(parse(LATEST, &missing_type).is_err());
}

#[test]
fn rule_set_membership_on_an_attached_af_rule_is_inert_under_rec() {
    let body = r"
        ex:S sh:targetNode ex:item; sh:rule ex:R .
        ex:R a sh:TripleRule; sh:subject ex:item; sh:predicate ex:marker; sh:object ex:attached .
        ex:Ordinary sh:hasRule ex:R .
    ";
    let annotated = format!("{body} ex:R sh:hasRule ex:Unused .");
    let data = turtle::data(PREFIXES, "");
    let infer = |shapes: &Shapes| {
        run_rules_with_options(RuleSource::Shapes(shapes), &data, &RuleOptions::default()).unwrap()
    };
    let control = infer(&parse(REC, body).unwrap());
    assert_eq!(control.inferred().len(), 1);
    assert_eq!(
        control.inferred()[0][2].to_string(),
        "<http://example.org/attached>"
    );
    let rec = parse(REC, &annotated).expect("inactive membership leaves the AF rule admissible");
    assert_eq!(infer(&rec).inferred(), control.inferred());
    let complete = validate_complete_dataset(Arc::clone(&data), Arc::new(rec.clone())).unwrap();
    let [role] = complete.inert_roles() else {
        panic!("only the later rule membership is inactive");
    };
    assert_eq!(role.term().as_str(), sh::HAS_RULE);
    assert_eq!(role.owner().to_string(), "<http://example.org/R>");
    let canonical = |dataset| {
        canonical_flat_nquads(
            dataset,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .unwrap()
    };
    let asserted = turtle::data(PREFIXES, &annotated);
    assert_eq!(
        canonical(rec.dataset().as_ref()).nquads(),
        canonical(asserted.as_ref()).nquads()
    );
    for draft in [ShaclProfile::WD_20260918, ShaclProfile::ED_20261016, LATEST] {
        assert_eq!(
            infer(&parse(draft, body).unwrap()).inferred(),
            control.inferred()
        );
        let error = parse(draft, &annotated).unwrap_err().to_string();
        assert!(
            error.contains("rule <http://example.org/R> carries"),
            "{error}"
        );
        assert!(error.contains(sh::HAS_RULE), "{error}");
    }
}

#[test]
fn later_native_predicates_do_not_refuse_a_rec_sparql_executable() {
    let body = r#"
        ex:S a sh:NodeShape; sh:targetNode ex:item; sh:sparql ex:C .
        ex:C sh:select "SELECT $this WHERE {}" .
        ex:Unused a sh:NodeShape .
    "#;
    let annotated = format!("{body} ex:C sh:memberShape ex:Unused .");
    let data = turtle::data(PREFIXES, "");
    let report = |shapes| {
        let report = validate_dataset_with_shapes_graph(&data, shapes, None).unwrap();
        assert_eq!(report.results.len(), 1);
        report.to_ntriples().unwrap()
    };
    let control = parse(REC, body).expect("the neighboring SPARQL constraint parses");
    let shapes = parse(REC, &annotated).expect("the later predicate remains ordinary RDF");
    assert_eq!(report(&shapes), report(&control));
    let native_rule_flag = format!("{body} ex:C sh:runOnce true .");
    assert_eq!(
        report(&parse(REC, &native_rule_flag).unwrap()),
        report(&control)
    );
    let draft_refusal = parse(LATEST, &native_rule_flag).unwrap_err().to_string();
    assert!(draft_refusal.contains(sh::RUN_ONCE), "{draft_refusal}");
}

#[test]
fn current_native_role_admission_rechecks_changed_global_rules() {
    let source = r"
        ex:G sh:entailment sh:RulesEntailment .
        ex:R a sh:TripleRule; sh:subject ex:item; sh:predicate ex:p;
            sh:object ex:derived; sh:runOnce true .
        ex:S sh:targetNode ex:item; sh:property [ sh:path ex:p; sh:minCount 1 ] .
    ";
    let data = turtle::data(PREFIXES, "");
    let prepared = PreparedShapes::new(Arc::new(parse(LATEST, source).unwrap()));
    let report = prepared
        .bind_shared_dataset(Arc::clone(&data))
        .unwrap()
        .validate()
        .unwrap();
    assert!(report.conforms);

    let mut shapes = prepared.shapes().as_ref().clone();
    let [global] = shapes.rules.global_rules.as_mut_slice() else {
        panic!("the fixture carries one global rule");
    };
    global.run_once = false;
    let refused = PreparedShapes::new(Arc::new(shapes))
        .bind_shared_dataset(data)
        .expect_err("the cached source must not admit the changed authored role");
    assert!(
        matches!(
            refused,
            ShapesError::Preparation(PreparationRefusal::IncompatibleNativeRole {
                profile: LATEST,
                term: sh::RUN_ONCE,
                ref node,
            }) if node.to_string() == "<http://example.org/R>"
        ),
        "{refused}"
    );
}

#[test]
fn public_srl_evaluation_admits_retained_shacl_rule_conditions() {
    use purrdf_shapes::data::ShaclData;
    use purrdf_shapes::rules::{RulesError, shacl_rule_set};
    use purrdf_shapes::srl::evaluate;

    let body = r"
        ex:S sh:targetNode ex:item; sh:rule [
            a sh:TripleRule; sh:condition ex:Guard;
            sh:subject ex:item; sh:predicate ex:derived; sh:object true
        ] .
        ex:Guard a sh:NodeShape; sh:property [
            sh:path ex:p; sh:values ex:missing; sh:minCount 1
        ] .
    ";
    let dataset = turtle::data(PREFIXES, "");
    let data = ShaclData::new(Arc::clone(&dataset), dataset, None);
    let opts = RuleOptions::default();
    let run = |shapes: &Shapes| {
        let set = shacl_rule_set(shapes, &opts).unwrap();
        evaluate(&set, &data, shapes, &opts)
    };
    let rec = parse(REC, body).unwrap();
    let mut legacy = parse(ShaclProfile::LEGACY, body).unwrap();
    let none: &[[Term; 3]] = &[];
    assert_eq!(run(&rec).unwrap().inferred(), none);
    assert_eq!(run(&legacy).unwrap().inferred().len(), 1);
    legacy.set_validation_options(ValidationOptions::default().with_profile(REC));
    let refusal = run(&legacy).expect_err("a public SRL call cannot execute stale SHACL values");
    assert!(
        matches!(
            refusal,
            RulesError::Shapes(ShapesError::Preparation(
                PreparationRefusal::IncompatibleNativeRole {
                    profile: REC,
                    term: sh::VALUES,
                    ..
                }
            ))
        ),
        "{refusal}"
    );
}
