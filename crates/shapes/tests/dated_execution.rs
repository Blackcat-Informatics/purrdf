// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native dated-bundle proofs through public source, binding and restore doors.

#![cfg(not(target_arch = "wasm32"))]

#[path = "support/turtle.rs"]
mod turtle;

use std::sync::Arc;

use purrdf_core::xsd_regex::xpath::{Error, Limits, Profile, Resource};
use purrdf_rdf::DatasetMut;
use purrdf_rdf::ir::{MutableDataset, ViewLimits};
use purrdf_shapes::data::ShaclData;
use purrdf_shapes::data_view::ShaclDatasetView;
use purrdf_shapes::engine::{self, PreparedShapes, ValidationOptions};
use purrdf_shapes::product::{HostBindings, ProductDimension, ShapesProduct, ShapesProfile};
use purrdf_shapes::report::CompleteValidationError;
use purrdf_shapes::rules::{RuleOptions, infer_complete};
use purrdf_shapes::term::{NamedNode, Term};
use purrdf_shapes::xpath::XPathValidationError;
use purrdf_shapes::{
    AdmissionReason, PreparationRefusal, QueryPurpose, ShaclProfile, ShapesError, ShapesImports,
};

const PREFIXES: &str =
    "@prefix ex: <http://example.org/> . @prefix sh: <http://www.w3.org/ns/shacl#> .";
const PROFILES: [ShaclProfile; 3] = [
    ShaclProfile::REC_20170720,
    ShaclProfile::WD_20260918,
    ShaclProfile::ED_20261016,
];
const BACKREFERENCE: &str = r#"
    ex:S a sh:NodeShape; sh:targetNode ex:n;
        sh:property [ sh:path ex:p; sh:pattern "(a)\\1" ] .
"#;

fn parsed(
    text: &str,
    options: &ValidationOptions,
) -> Result<Arc<purrdf_shapes::shapes::Shapes>, CompleteValidationError> {
    engine::parse_shapes_with_options(
        &format!("{PREFIXES}{text}"),
        None,
        None,
        None,
        &ShapesImports::new(),
        options,
    )
    .map(Arc::new)
}

#[test]
fn prepared_node_expression_lowering_cannot_cross_its_source_grammar() {
    let text = r"
        @prefix sparql: <http://www.w3.org/ns/sparql#> .
        ex:S a sh:NodeShape ; sh:targetNode ex:a ;
            sh:expression [ sparql:sameTerm (
                [ sparql:sameTerm ( sh:this ex:a ) ] [ sh:path ex:expected ]
            ) ] .
    ";
    let data = turtle::data(PREFIXES, "");
    let old = ValidationOptions::default().with_profile(ShaclProfile::ED_20261106);
    let latest = ValidationOptions::default().with_profile(ShaclProfile::ED_20261126);
    let check = |prepared: &PreparedShapes, expected| {
        let data = turtle::data(
            PREFIXES,
            if expected {
                "ex:a ex:expected true ."
            } else {
                "ex:a ex:expected false ."
            },
        );
        assert!(
            prepared
                .bind_shared_dataset(data)
                .expect("bind under a matching grammar")
                .validate()
                .expect("validate an expression constraint")
                .conforms,
            "the comparison must produce {expected}, not an empty result"
        );
    };
    let product = |prepared: &PreparedShapes| {
        prepared
            .to_product(
                &ShapesProfile::CORE,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None,
                ),
            )
            .expect("encode the model")
    };
    let assert_refusal = |message: &str| {
        assert!(
            message.contains("node-expression grammar") && message.contains("rebuild"),
            "{message}"
        );
    };
    for (source, request, source_answer) in [(&old, &latest, true), (&latest, &old, false)] {
        let shapes = parsed(text, source).expect("an expression exists under both drafts");
        let prepared = PreparedShapes::new(Arc::clone(&shapes));
        check(&prepared, source_answer);
        let bytes = product(&prepared);
        let open = || ShapesProduct::open(&bytes).expect("open the current-stage product");
        let restored = open()
            .admit_with_options(&ShapesProfile::CORE, &HostBindings::empty(), source)
            .expect("admit under the original grammar");
        check(&restored, source_answer);
        if source_answer {
            check(
                &open()
                    .admit(&ShapesProfile::CORE, &HostBindings::empty())
                    .expect("older-to-older requests use the same expression grammar"),
                true,
            );
        } else {
            let error = open()
                .admit(&ShapesProfile::CORE, &HostBindings::empty())
                .expect_err("the convenience route cannot reuse the current grammar");
            assert_eq!(error.dimension(), ProductDimension::Profile);
            assert!(matches!(
                error.preparation_refusal(),
                Some(PreparationRefusal::IncompatibleNodeExpressionGrammar(
                    ShaclProfile::LEGACY
                ))
            ));
        }
        assert_refusal(
            &open()
                .admit_with_options(&ShapesProfile::CORE, &HostBindings::empty(), request)
                .expect_err("never execute another grammar's lowering")
                .to_string(),
        );
        let rebound = PreparedShapes::new(shapes).with_validation_options(request.clone());
        assert_refusal(
            &rebound
                .bind_shared_dataset(Arc::clone(&data))
                .expect_err("rebinding cannot execute another grammar's lowering")
                .to_string(),
        );
        let rebuilt = open()
            .rebuild_with_options(&ShapesProfile::CORE, &HostBindings::empty(), request)
            .expect("rebuild with the actual requested grammar");
        check(&rebuilt, !source_answer);
    }

    // A secondary owner may use an earlier law without relying on its grammar.
    // The match's omitted node expression becomes a synthesized focus, not
    // the authored sh:this expression with different meanings in the two laws.
    let invariant = parsed(
        r"
            @prefix shnex: <http://www.w3.org/ns/shacl-node-expr#> .
            ex:Invariant sh:targetNode ex:b ;
                sh:expression [ shnex:matchAll [ sh:nodeKind sh:IRI ] ] .
        ",
        &old,
    )
    .expect("parse a secondary owner containing synthesized focus");
    let mixed = |secondary: &purrdf_shapes::shapes::Shapes| {
        let mut mixed = Arc::unwrap_or_clone(
            parsed(
                "ex:Primary sh:targetNode ex:p ; sh:nodeKind sh:IRI .",
                &latest,
            )
            .expect("parse the primary owner"),
        );
        mixed
            .node_shapes
            .extend(secondary.node_shapes.iter().cloned());
        PreparedShapes::new(Arc::new(mixed))
    };
    let prepared = mixed(&invariant);
    check(&prepared, true);
    let bytes = product(&prepared);
    check(
        &ShapesProduct::open(&bytes)
            .expect("open the mixed model")
            .admit_with_options(&ShapesProfile::CORE, &HostBindings::empty(), &latest)
            .expect("admit the grammar-invariant secondary owner"),
        true,
    );
    let earlier = parsed(text, &old).expect("parse a grammar-dependent secondary owner");
    let prepared = mixed(&earlier);
    let bytes = product(&prepared);
    assert_refusal(
        &ShapesProduct::open(&bytes)
            .expect("open the product with a mixed-grammar model")
            .admit_with_options(&ShapesProfile::CORE, &HostBindings::empty(), &latest)
            .expect_err("check secondary owners in the carrier")
            .to_string(),
    );
    assert_refusal(
        &prepared
            .bind_shared_dataset(data)
            .expect_err("check secondary owners before target resolution")
            .to_string(),
    );
}

#[test]
fn raw_rules_use_the_retained_head_grammar() {
    use purrdf_shapes::rules::{RuleSource, run_rules_with_options};

    let text = r"
        ex:S a sh:NodeShape ; sh:targetNode ex:n ; sh:rule ex:R .
        ex:R a sh:TripleRule ; sh:subject ex:derived ; sh:predicate ex:value ;
            sh:object sh:this .
    ";
    let old = ValidationOptions::default().with_profile(ShaclProfile::ED_20261106);
    let latest = ValidationOptions::default().with_profile(ShaclProfile::ED_20261126);
    let data = turtle::data(PREFIXES, "ex:n ex:p 1 .");
    let run = |shapes: &purrdf_shapes::shapes::Shapes| {
        run_rules_with_options(RuleSource::Shapes(shapes), &data, &RuleOptions::default())
    };
    let check = |shapes: &purrdf_shapes::shapes::Shapes, object| {
        let named = |iri| Term::NamedNode(NamedNode::from(iri));
        assert_eq!(
            run(shapes).expect("the rule executes").inferred(),
            &[[
                named("http://example.org/derived"),
                named("http://example.org/value"),
                named(object),
            ]]
        );
    };
    let mut earlier = Arc::unwrap_or_clone(parsed(text, &old).expect("parse the earlier head"));
    let current = parsed(text, &latest).expect("parse the current head");
    check(&earlier, "http://example.org/n");
    check(&current, "http://www.w3.org/ns/shacl#this");
    earlier.set_validation_options(latest.clone());
    let error = run(&earlier).expect_err("a stale rule head must not emit a triple");
    assert!(
        error.to_string().contains("node-expression grammar"),
        "{error}"
    );

    let mut invariant = Arc::unwrap_or_clone(
        parsed(&text.replace("sh:this", "ex:n"), &old).expect("parse an invariant head"),
    );
    invariant.set_validation_options(latest);
    check(&invariant, "http://example.org/n");
}

#[test]
fn prepared_node_expression_lowering_checks_a_copied_where_target() {
    use purrdf_shapes::expression::NodeExpr;
    use purrdf_shapes::shapes::Target;

    let gate = r"
        @prefix sparql: <http://www.w3.org/ns/sparql#> .
        ex:Gate a sh:NodeShape ; sh:targetNode [ sparql:sameTerm ( sh:this ex:n ) ] ;
            sh:expression [ sparql:sameTerm ( sh:this ex:n ) ] .
    ";
    let latest = ValidationOptions::default().with_profile(ShaclProfile::ED_20261126);
    let old = ValidationOptions::default().with_profile(ShaclProfile::ED_20261106);
    let data = turtle::data(PREFIXES, "ex:n ex:p 1 .");
    let shapes_with_target = |grammar: &ValidationOptions, deactivated, expression_target| {
        let gates = parsed(gate, grammar).expect("parse the target operand separately");
        let root = &gates.node_shapes[0];
        let owner = root
            .owner
            .as_ref()
            .expect("a parsed root retains its owner");
        let mut gate = owner
            .definitions()
            .find(|definition| definition.id == root.id)
            .expect("retained target definition")
            .clone();
        gate.owner = Some(Arc::clone(owner));
        let mut shapes = Arc::unwrap_or_clone(
            parsed("ex:S a sh:NodeShape ; sh:class ex:Required .", &latest)
                .expect("parse the target's containing graph"),
        );
        let target = if expression_target {
            let [Target::NodeExpression(expr)] = root.targets.as_slice() else {
                panic!("the operand fixture has one structured target");
            };
            Target::NodeExpression(NodeExpr::Owned {
                expr: Box::new(expr.clone()),
                owner: Arc::clone(owner),
            })
        } else {
            Target::Where(Box::new(gate))
        };
        shapes.node_shapes[0].targets.push(target);
        shapes.node_shapes[0].deactivated = deactivated;
        Arc::new(shapes)
    };
    let prepare = |grammar| PreparedShapes::new(shapes_with_target(grammar, false, false));
    let error = prepare(&old)
        .bind_shared_dataset(Arc::clone(&data))
        .expect_err("a foreign target cannot evaluate a stale expression");
    assert!(
        error.to_string().contains("node-expression grammar"),
        "{error}"
    );
    let report = prepare(&latest)
        .bind_shared_dataset(Arc::clone(&data))
        .expect("a foreign target using the selected grammar binds")
        .validate()
        .expect("validate the current target");
    assert!(report.conforms && report.results.is_empty());

    let assert_incompatible = |err| {
        assert!(matches!(
            err,
            ShapesError::Preparation(PreparationRefusal::IncompatibleNodeExpressionGrammar(
                ShaclProfile::ED_20261126
            ))
        ));
    };
    let holder = ShaclData::new(Arc::clone(&data), Arc::clone(&data), None);
    let excluding_all = |_: &purrdf_shapes::shapes::Shape, _: &Term| false;
    for expression_target in [false, true] {
        let stale = shapes_with_target(&old, true, expression_target);
        assert_incompatible(
            PreparedShapes::new(Arc::clone(&stale))
                .bind_shared_dataset(Arc::clone(&data))
                .expect_err("deactivation cannot hide a foreign target's stale grammar"),
        );
        assert_incompatible(
            engine::validate_with_focus_filter(&holder, &stale, excluding_all)
                .expect_err("a focus filter cannot hide the stale grammar"),
        );
        let current = shapes_with_target(&latest, true, expression_target);
        let report = PreparedShapes::new(Arc::clone(&current))
            .bind_shared_dataset(Arc::clone(&data))
            .expect("the matching foreign target binds without evaluation")
            .validate()
            .unwrap();
        assert!(report.conforms && report.results.is_empty());
        let report = engine::validate_with_focus_filter(&holder, &current, excluding_all).unwrap();
        assert!(report.conforms && report.results.is_empty());
    }
}

#[test]
fn validation_conditions_gate_the_focus_without_leaking_results_after_restore() {
    let text = r#"
        ex:Owner sh:targetNode ex:active, ex:inactive;
            sh:closed true; sh:ignoredProperties (ex:enabled); sh:property ex:Property .
        ex:Property sh:path ex:code; sh:condition ex:Gate; sh:pattern "^yes$" .
        ex:Gate sh:property [ sh:path ex:enabled; sh:hasValue true ] .
        ex:Outer sh:targetNode ex:outerActive, ex:outerInactive;
            sh:property [ sh:path ex:child; sh:node ex:Nested ] .
        ex:Nested sh:condition ex:Gate; sh:class ex:Eligible .
    "#;
    let profile = ShaclProfile::from_id("shacl-ed-2026-11-26").unwrap();
    assert_eq!(profile, ShaclProfile::ED_20261126);
    let options = ValidationOptions::default().with_profile(profile);
    let shapes = parsed(text, &options).expect("the latest Core profile admits shape conditions");
    assert!(
        parsed(
            text,
            &ValidationOptions::default().with_profile(ShaclProfile::ED_20261106)
        )
        .is_err(),
        "the earlier Core draft does not admit a condition on a shape"
    );
    let malformed = text.replace("sh:condition ex:Gate", "sh:condition 7");
    assert!(
        parsed(&malformed, &options)
            .unwrap_err()
            .to_string()
            .contains("condition-node")
    );
    let data = turtle::data(
        PREFIXES,
        r#"
        ex:active ex:enabled true; ex:code "no" .
        ex:inactive ex:code "no" .
        ex:outerActive ex:child ex:active .
        ex:outerInactive ex:child ex:inactive .
        "#,
    );
    let check = |report: &purrdf_shapes::report::ValidationReport| {
        let mut focuses = report
            .results
            .iter()
            .map(|result| result.focus_node.to_string())
            .collect::<Vec<_>>();
        focuses.sort_unstable();
        assert_eq!(
            focuses,
            [
                "<http://example.org/active>",
                "<http://example.org/outerActive>"
            ],
            "neither condition failures to conform nor a skipped property alter the report"
        );
    };
    check(&engine::validate_dataset(&data, &shapes).unwrap());
    let prepared = PreparedShapes::new(shapes);
    let bytes = prepared
        .to_product(
            &ShapesProfile::CORE,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .unwrap();
    let restored = ShapesProduct::open(&bytes)
        .unwrap()
        .admit_with_options(&ShapesProfile::CORE, &HostBindings::empty(), &options)
        .unwrap();
    check(
        &restored
            .bind_shared_dataset(Arc::clone(&data))
            .unwrap()
            .validate()
            .unwrap(),
    );
    let rebuilt = ShapesProduct::open(&bytes)
        .unwrap()
        .rebuild_with_options(&ShapesProfile::CORE, &HostBindings::empty(), &options)
        .unwrap();
    check(
        &rebuilt
            .bind_shared_dataset(data)
            .unwrap()
            .validate()
            .unwrap(),
    );
    assert!(
        ShapesProduct::open(&bytes)
            .unwrap()
            .admit_with_options(
                &ShapesProfile::CORE,
                &HostBindings::empty(),
                &ValidationOptions::default(),
            )
            .is_err(),
        "the compatibility law must not silently strip a product's validation gates"
    );
}

#[test]
fn validation_conditions_survive_mixed_owner_product_admission_and_refuse_an_older_rebind() {
    let latest = ValidationOptions::default().with_profile(ShaclProfile::ED_20261126);
    let legacy = ValidationOptions::default();
    let primary = parsed(
        "ex:Other sh:targetNode ex:on; sh:class ex:Marker .",
        &latest,
    )
    .unwrap();
    let secondary = parsed(
        "ex:S sh:targetNode ex:on, ex:off; sh:condition ex:Gate; sh:class ex:Required .
         ex:Gate sh:class ex:Marker .",
        &latest,
    )
    .unwrap();
    let mut mixed = Arc::unwrap_or_clone(primary);
    mixed
        .node_shapes
        .extend(secondary.node_shapes.iter().cloned());
    let preparation = PreparedShapes::new(Arc::new(mixed));
    let data = turtle::data(PREFIXES, "ex:on a ex:Marker . ex:off ex:p 1 .");
    let assert_legacy_refusal = |error: ShapesError| {
        assert!(
            matches!(
                error,
                ShapesError::Preparation(PreparationRefusal::UnsupportedValidationConditions(
                    ShaclProfile::LEGACY
                ))
            ),
            "{error}"
        );
    };
    let check = |prepared: &PreparedShapes| {
        let report = prepared
            .bind_shared_dataset(Arc::clone(&data))
            .unwrap()
            .validate()
            .unwrap();
        let [result] = report.results.as_slice() else {
            panic!(
                "one reached conditional shape violation: {:?}",
                report.results
            );
        };
        assert_eq!(result.focus_node.to_string(), "<http://example.org/on>");
        assert_eq!(result.source_shape.to_string(), "<http://example.org/S>");
    };
    check(&preparation);

    let mut direct = preparation.shapes().as_ref().clone();
    let holder = ShaclData::new(Arc::clone(&data), Arc::clone(&data), None);
    let excluding_all = |_: &purrdf_shapes::shapes::Shape, _: &Term| false;
    let report = engine::validate_with_focus_filter(&holder, &direct, excluding_all).unwrap();
    assert!(report.conforms && report.results.is_empty());
    direct.set_validation_options(legacy.clone());
    let error = engine::validate_with_focus_filter(&holder, &direct, excluding_all).unwrap_err();
    assert_legacy_refusal(error);

    let mut inactive = secondary
        .node_shapes
        .iter()
        .find(|shape| !shape.targets.is_empty())
        .expect("the conditional root")
        .clone();
    inactive.deactivated = true;
    let focus = Term::NamedNode(NamedNode::from("http://example.org/off"));
    let error = purrdf_shapes::constraints::validate_shape(&holder, &focus, &inactive).unwrap_err();
    assert_legacy_refusal(error);

    let bytes = preparation
        .to_product(
            &ShapesProfile::CORE,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .unwrap();
    let admit = |options| {
        ShapesProduct::open(&bytes).unwrap().admit_with_options(
            &ShapesProfile::CORE,
            &HostBindings::empty(),
            options,
        )
    };
    let error = admit(&legacy).unwrap_err();
    let CompleteValidationError::Shapes(error) = error else {
        panic!("expected the original preparation refusal, got {error}");
    };
    assert_legacy_refusal(error);
    let error = ShapesProduct::open(&bytes)
        .unwrap()
        .admit(&ShapesProfile::CORE, &HostBindings::empty())
        .unwrap_err();
    assert!(matches!(
        error.preparation_refusal(),
        Some(PreparationRefusal::UnsupportedValidationConditions(
            ShaclProfile::LEGACY
        ))
    ));

    let restored = admit(&latest).unwrap();
    check(&restored);
    for prepared in [preparation, restored] {
        let error = prepared
            .with_validation_options(legacy.clone())
            .bind_shared_dataset(Arc::clone(&data))
            .unwrap_err();
        assert_legacy_refusal(error);
    }
}

#[test]
fn validation_conditions_require_rebuilding_an_older_source_model() {
    // A custom parameter made this predicate admissible before it was a Core
    // condition. The older parse therefore succeeds without the native gate.
    let text = r#"
        ex:Component a sh:ConstraintComponent;
            sh:parameter [ sh:path sh:condition ];
            sh:validator [ a sh:SPARQLAskValidator; sh:ask "ASK {}" ] .
        ex:S sh:targetNode ex:n; sh:condition ex:Gate; sh:class ex:Eligible .
        ex:Gate sh:hasValue ex:other .
    "#;
    let older = ValidationOptions::default().with_profile(ShaclProfile::ED_20261106);
    let latest = ValidationOptions::default().with_profile(ShaclProfile::ED_20261126);
    let data = turtle::data(PREFIXES, "ex:n ex:p 1 .");
    let prepared = PreparedShapes::new(parsed(text, &older).unwrap());
    let check = |prepared: &PreparedShapes| {
        prepared
            .bind_shared_dataset(Arc::clone(&data))
            .unwrap()
            .validate()
            .unwrap()
            .conforms
    };
    assert!(!check(&prepared), "the old law has no native condition");
    assert!(check(&PreparedShapes::new(parsed(text, &latest).unwrap())));

    let mut direct = prepared.shapes().as_ref().clone();
    direct.set_validation_options(latest.clone());
    let direct_refusal =
        engine::validate_dataset(&data, &direct).map_err(CompleteValidationError::Shapes);

    let bytes = prepared
        .to_product(
            &ShapesProfile::CORE,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .unwrap();
    let product = || ShapesProduct::open(&bytes).unwrap();
    let host = HostBindings::empty();
    let rebuilt = product()
        .rebuild_with_options(&ShapesProfile::CORE, &host, &latest)
        .unwrap();
    assert!(check(&rebuilt));

    let restored = product().admit_with_options(&ShapesProfile::CORE, &host, &latest);
    let rebound = prepared
        .with_validation_options(latest)
        .bind_complete_shared_dataset(data);
    let assert_rebuild = |error: &CompleteValidationError| {
        assert!(matches!(
            error,
            CompleteValidationError::Shapes(ShapesError::Preparation(
                PreparationRefusal::MissingValidationConditions(ShaclProfile::ED_20261126)
            ))
        ));
        assert!(error.to_string().contains("rebuild"), "{error}");
    };
    let restored_error = restored.expect_err("restore must not drop the condition");
    assert_rebuild(&restored_error);
    let product_error = restored_error.into_product();
    assert_eq!(product_error.dimension(), ProductDimension::Profile);
    assert!(matches!(
        product_error.preparation_refusal(),
        Some(PreparationRefusal::MissingValidationConditions(
            ShaclProfile::ED_20261126
        ))
    ));
    assert_rebuild(&rebound.expect_err("rebind must not drop the condition"));
    assert_rebuild(&direct_refusal.expect_err("direct validation must not drop the condition"));
}

#[test]
fn validation_conditions_require_condition_discovered_definitions() {
    // The metadata subject is not a shape, so there is no condition row. Only
    // the latest census includes Gate and lets an explicit target name it.
    let text = "
        ex:Metadata sh:condition ex:Gate .
        ex:Gate sh:deactivated [ sh:path ex:state ] .
    ";
    let older = ValidationOptions::default().with_profile(ShaclProfile::ED_20261106);
    let latest = ValidationOptions::default().with_profile(ShaclProfile::ED_20261126);
    let data = turtle::data(PREFIXES, "ex:n sh:shape ex:Gate; ex:state 1 .");
    let old_shapes = parsed(text, &older).unwrap();
    assert!(
        engine::validate_dataset(&data, &old_shapes)
            .unwrap()
            .conforms
    );
    let latest_shapes = parsed(text, &latest).unwrap();
    let failure = engine::validate_dataset(&data, &latest_shapes).unwrap_err();
    assert!(failure.to_string().contains("is no xsd:boolean literal"));

    let prepared = PreparedShapes::new(old_shapes).with_validation_options(latest);
    let rebound = prepared.bind_shared_dataset(data);
    assert!(matches!(
        rebound,
        Err(ShapesError::Preparation(
            PreparationRefusal::MissingValidationConditions(ShaclProfile::ED_20261126)
        ))
    ));
}

#[test]
fn validation_conditions_keep_where_target_candidates() {
    let text = "
        ex:ClassOwner sh:targetWhere ex:ClassGate; sh:class ex:Required .
        ex:ClassGate sh:class ex:Eligible; sh:condition ex:Gate .
        ex:PropertyOwner sh:targetWhere ex:PropertyGate; sh:class ex:Required .
        ex:PropertyGate sh:property [
            sh:path ex:missing; sh:minCount 1; sh:condition ex:Gate
        ] .
        ex:Gate sh:hasValue ex:other .
    ";
    let latest = ValidationOptions::default().with_profile(ShaclProfile::ED_20261126);
    let data = turtle::data(PREFIXES, "ex:n ex:p ex:n .");
    let results = |text: &str| {
        let prepared = PreparedShapes::new(parsed(text, &latest).unwrap());
        let report = prepared
            .bind_shared_dataset(Arc::clone(&data))
            .unwrap()
            .validate()
            .unwrap();
        let mut shapes: Vec<_> = report
            .results
            .iter()
            .map(|result| result.source_shape.to_string())
            .collect();
        shapes.sort();
        shapes
    };
    assert_eq!(
        results(&text.replace("; sh:condition ex:Gate", "")),
        Vec::<String>::new()
    );
    assert_eq!(
        results(text),
        [
            "<http://example.org/ClassOwner>",
            "<http://example.org/PropertyOwner>",
        ]
    );
}

#[test]
fn validation_conditions_propagate_execution_failure_after_a_false_condition() {
    let text = r"
        ex:S sh:targetNode ex:n; sh:condition ex:False, ex:Query; sh:class ex:Person .
        ex:False sh:class ex:Unrelated .
        ex:Query sh:sparql [ sh:select '''
            SELECT $this WHERE { $this ?p ?o MINUS { $this ?p 7 } }
        ''' ] .
    ";
    let options = ValidationOptions::default().with_profile(ShaclProfile::ED_20261126);
    let shapes = parsed(text, &options).expect("the condition query's failure is deferred");
    let data = turtle::data(PREFIXES, "ex:n a ex:Person .");
    let error = engine::validate_dataset(&data, &shapes).unwrap_err();
    assert!(error.to_string().contains("MINUS"), "{error}");
}

#[test]
fn validation_conditions_observe_the_selected_recursive_truth() {
    use purrdf_shapes::recursion::{RecursionOptions, RecursionSemantics};
    let text = "ex:S sh:targetNode ex:n; sh:condition ex:Gate; sh:class ex:Person .
                ex:Gate sh:node ex:Gate .";
    let data = turtle::data(PREFIXES, "ex:n ex:p 1 .");
    for (semantics, conforms) in [
        (RecursionSemantics::Lfp, true),
        (RecursionSemantics::Gfp, false),
    ] {
        let options = ValidationOptions::default()
            .with_profile(ShaclProfile::ED_20261126)
            .with_recursion(RecursionOptions {
                semantics,
                max_pairs: 16,
                max_iterations: 16,
            });
        let shapes = parsed(text, &options).unwrap();
        let report = engine::validate_dataset(&data, &shapes).unwrap();
        assert_eq!(report.conforms, conforms, "{semantics:?}");
        let negative_cycle = text.replace("sh:node ex:Gate", "sh:node ex:S");
        assert!(
            parsed(&negative_cycle, &options).is_err(),
            "the gate creates a negative cycle only when the condition refers back to its owner"
        );
    }
}

#[test]
fn each_dated_bundle_reaches_free_complete_and_every_binding_door() {
    let data = turtle::data(PREFIXES, r#"ex:n ex:p "aa" ."#);
    for profile in PROFILES {
        let options = ValidationOptions::default().with_profile(profile);
        let shapes = parsed(BACKREFERENCE, &options).unwrap();
        assert!(engine::validate_dataset(&data, &shapes).unwrap().conforms);
        let prepared = PreparedShapes::new(Arc::clone(&shapes));
        let projected = engine::project_dataset(&data).unwrap();
        let mut mutation = MutableDataset::new(Arc::clone(&data));
        for quad in turtle::data(PREFIXES, "ex:n ex:extra 1 .").flat_default_graph_quads() {
            mutation.insert(quad).unwrap();
        }
        let delta = Arc::new(mutation.snapshot_view().unwrap());
        let bindings = [
            prepared.bind(ShaclData::new(
                Arc::clone(&projected),
                Arc::clone(&projected),
                None,
            )),
            prepared.bind_dataset(&data),
            prepared.bind_shared_dataset(Arc::clone(&data)),
            prepared.bind_view(Arc::new(ShaclDatasetView::project(Arc::clone(&data)))),
            prepared.bind_shared_dataset_with_shapes_graph(
                Arc::clone(&data),
                Some("http://example.org/graph"),
                ViewLimits::default(),
            ),
            prepared.bind_delta_with_shapes_graph(Arc::clone(&delta), None, ViewLimits::default()),
            prepared.bind_projected_dataset(Arc::clone(&projected)),
            prepared.bind_projected_dataset_with_shapes_graph(
                projected,
                Some("http://example.org/graph"),
            ),
        ];
        let node = Term::NamedNode(NamedNode::new_unchecked("http://example.org/n"));
        for binding in bindings {
            let binding = binding.unwrap();
            assert_eq!(binding.profile(), profile);
            assert!(binding.validate().unwrap().conforms);
            assert!(
                binding
                    .validate_focus_nodes(std::slice::from_ref(&node))
                    .unwrap()
                    .conforms
            );
            assert!(
                binding
                    .validate_focus_node_ids(&[binding.term_id(&node).unwrap()])
                    .unwrap()
                    .conforms
            );
        }
        let complete = prepared
            .bind_complete_shared_dataset(Arc::clone(&data))
            .unwrap();
        let report = complete.validate().unwrap();
        assert_eq!(report.profile(), profile);
        assert!(report.legacy().conforms);
        assert!(
            complete
                .validate_focus_nodes(std::slice::from_ref(&node))
                .unwrap()
                .legacy()
                .conforms
        );
        assert!(
            complete
                .validate_focus_node_ids(&[complete.legacy_binding().term_id(&node).unwrap()])
                .unwrap()
                .legacy()
                .conforms
        );
        let changed = prepared
            .bind_delta_with_shapes_graph(Arc::clone(&delta), None, ViewLimits::default())
            .unwrap();
        assert!(
            engine::validate_change(&changed, &delta)
                .unwrap()
                .report
                .conforms
        );
    }
}

#[test]
fn incompatible_override_is_refused_before_document_parsing_and_has_a_valid_neighbor() {
    let options = ValidationOptions::default()
        .with_profile(ShaclProfile::REC_20170720)
        .with_xpath_regex(Profile::Xpath31, Limits::new());
    assert!(
        matches!(parsed("invalid Turtle", &options), Err(CompleteValidationError::XPathProfile(conflict))
        if conflict.required() == Profile::Xpath20 && conflict.requested() == Profile::Xpath31)
    );
    parsed(
        BACKREFERENCE,
        &options.with_xpath_regex(Profile::Xpath20, Limits::new()),
    )
    .unwrap();
}

#[test]
fn current_source_preflight_applies_without_targets_and_does_not_reuse_another_law() {
    let text = r#"ex:S a sh:NodeShape; sh:deactivated true; sh:pattern "(?:a)" ."#;
    let legacy = PreparedShapes::new(Arc::new(turtle::loads(PREFIXES, text)));
    legacy
        .bind_shared_dataset(turtle::data(PREFIXES, ""))
        .unwrap()
        .validate()
        .unwrap();
    let draft = legacy.with_validation_options(
        ValidationOptions::default().with_profile(ShaclProfile::WD_20260918),
    );
    draft
        .bind_complete_shared_dataset(turtle::data(PREFIXES, ""))
        .unwrap()
        .validate()
        .unwrap();
    let rec = draft.clone().with_validation_options(
        ValidationOptions::default().with_profile(ShaclProfile::REC_20170720),
    );
    assert!(
        matches!(rec.bind_complete_shared_dataset(turtle::data(PREFIXES, "")),
        Err(CompleteValidationError::XPath(error)) if matches!(*error, XPathValidationError::Pattern(Error::Syntax { .. })))
    );
    draft
        .bind_complete_shared_dataset(turtle::data(PREFIXES, ""))
        .unwrap()
        .validate()
        .unwrap();
}

#[test]
fn dated_quoted_flag_admission_does_not_inherit_a_warm_other_law() {
    let source = r#"
        ex:S a sh:NodeShape; sh:targetNode ex:n;
            sh:property [ sh:path ex:p; sh:pattern "a.b"; sh:flags "q" ] .
    "#;
    let data = turtle::data(PREFIXES, r#"ex:n ex:p "a.b", "axb" ."#);
    let prepared = PreparedShapes::new(Arc::new(turtle::loads(PREFIXES, source)));
    for profile in [
        ShaclProfile::WD_20260918,
        ShaclProfile::REC_20170720,
        ShaclProfile::WD_20260918,
    ] {
        let selected = prepared
            .clone()
            .with_validation_options(ValidationOptions::default().with_profile(profile));
        let outcome = selected.bind_complete_shared_dataset(Arc::clone(&data));
        if profile == ShaclProfile::REC_20170720 {
            assert!(matches!(outcome, Err(CompleteValidationError::XPath(error))
            if matches!(*error, XPathValidationError::Pattern(Error::Flags {
                flag: 'q', profile: Profile::Xpath20, ..
            }))));
        } else {
            let report = outcome.unwrap().validate().unwrap();
            assert_eq!(report.results().len(), 1);
            assert_eq!(report.profile(), profile);
        }
        let neighbor = parsed(
            &source.replace("; sh:flags \"q\"", ""),
            &ValidationOptions::default().with_profile(profile),
        )
        .unwrap();
        assert!(
            engine::validate_complete_dataset(Arc::clone(&data), neighbor)
                .unwrap()
                .legacy()
                .conforms
        );
    }
}

#[test]
fn current_limits_admit_warm_programs_and_actual_target_failures_remain_native_typed() {
    let text = r#"
        ex:S a sh:NodeShape; sh:target [ a sh:SPARQLTarget; sh:select '''
            SELECT ?this WHERE { ?this <http://example.org/p> ?v FILTER(REGEX(?v, "a")) }
        ''' ]; sh:class ex:Missing .
    "#;
    let data = turtle::data(PREFIXES, r#"ex:n ex:p "a" ."#);
    let options = ValidationOptions::default().with_profile(ShaclProfile::WD_20260918);
    let prepared = PreparedShapes::new(parsed(text, &options).unwrap());
    let good = prepared
        .bind_complete_shared_dataset(Arc::clone(&data))
        .unwrap()
        .validate()
        .unwrap();
    assert_eq!(good.results().len(), 1);
    let limits = Limits::new().with(Resource::MatchSteps, 0);
    let low = prepared
        .clone()
        .with_validation_options(options.with_xpath_regex(Profile::Xpath31, limits));
    assert!(
        matches!(low.bind_complete_shared_dataset(Arc::clone(&data)),
        Err(CompleteValidationError::XPath(error)) if matches!(*error, XPathValidationError::Query(ref diagnostic)
            if diagnostic.code == Resource::MatchSteps.code()))
    );
    assert!(
        matches!(prepared.clone().with_xpath_regex(Profile::Xpath31, limits).bind_shared_dataset(Arc::clone(&data)),
        Err(XPathValidationError::Query(diagnostic)) if diagnostic.code == Resource::MatchSteps.code())
    );
    assert!(
        matches!(prepared.clone().with_xpath_regex(Profile::Xpath20, Limits::new()).bind_shared_dataset(Arc::clone(&data)),
        Err(XPathValidationError::Complete(error)) if matches!(*error, CompleteValidationError::XPathProfile(_)))
    );
    assert_eq!(
        prepared
            .bind_complete_shared_dataset(data)
            .unwrap()
            .validate()
            .unwrap()
            .results()
            .len(),
        1
    );
}

#[test]
fn legacy_native_wrapper_keeps_its_law_over_shape_options() {
    let options = ValidationOptions::default().with_xpath_regex(Profile::Xpath20, Limits::new());
    let prepared = PreparedShapes::new(
        parsed(
            r#"
                ex:S a sh:NodeShape; sh:targetNode ex:n;
                    sh:property [ sh:path ex:p; sh:pattern "(?:a)" ] .
            "#,
            &options,
        )
        .unwrap(),
    );
    let data = turtle::data(PREFIXES, r#"ex:n ex:p "a" ."#);
    assert!(
        !prepared
            .bind_shared_dataset(Arc::clone(&data))
            .unwrap()
            .validate()
            .unwrap()
            .conforms,
        "a direct explicit XPath 2.0 request keeps its own law"
    );
    let wrapper = prepared
        .with_xpath_regex(Profile::Xpath31, Limits::new())
        .bind_shared_dataset(data)
        .unwrap();
    assert_eq!(wrapper.selection(), (Profile::Xpath31, Limits::new()));
    assert!(
        wrapper.validate().unwrap().conforms,
        "the wrapper's XPath 3.1 selection admits the noncapturing group"
    );
}

#[test]
fn legacy_native_wrapper_keeps_current_limits_over_warmed_shape_options() {
    let options = ValidationOptions::default().with_xpath_regex(Profile::Xpath20, Limits::new());
    let prepared = PreparedShapes::new(
        parsed(
            r#"
                ex:S a sh:NodeShape; sh:targetNode ex:n; sh:sparql ex:C .
                ex:C sh:select 'SELECT $this WHERE { FILTER(REGEX("a", "a")) }' .
            "#,
            &options,
        )
        .unwrap(),
    );
    let data = turtle::data(PREFIXES, "");
    let high = prepared
        .clone()
        .with_xpath_regex(Profile::Xpath31, Limits::new())
        .bind_shared_dataset(Arc::clone(&data))
        .unwrap();
    assert_eq!(high.validate().unwrap().results.len(), 1);
    let low_limits = Limits::new().with(Resource::MatchSteps, 0);
    let low = prepared
        .with_xpath_regex(Profile::Xpath31, low_limits)
        .bind_shared_dataset(data)
        .unwrap();
    assert_eq!(low.selection(), (Profile::Xpath31, low_limits));
    assert!(
        matches!(low.validate(), Err(XPathValidationError::Query(diagnostic))
        if diagnostic.code == Resource::MatchSteps.code())
    );
    assert_eq!(high.validate().unwrap().results.len(), 1);
}

#[test]
fn both_bundles_retain_constant_dynamic_and_replacement_query_laws_on_warm_requests() {
    let data = turtle::data(PREFIXES, r#"ex:n ex:p "aa" ."#);
    for select in [
        r#"SELECT $this WHERE { FILTER(REGEX("aa", "(a)\\1")) }"#,
        r#"SELECT $this WHERE { $this <http://example.org/p> ?value . BIND("(a)\\1" AS ?pattern) FILTER(REGEX(?value, ?pattern)) }"#,
        r#"SELECT $this WHERE { FILTER(REPLACE("aa", "(a)\\1", "$1X") = "aX") }"#,
    ] {
        let literal = purrdf_lex::literal_escape::escape(
            select,
            purrdf_lex::literal_escape::Carrier::Canonical,
        );
        let text = format!(
            "ex:S a sh:NodeShape; sh:targetNode ex:n; sh:sparql ex:C . \
             ex:C sh:select \"{literal}\" ."
        );
        let original = PreparedShapes::new(Arc::new(turtle::loads(PREFIXES, &text)));
        for profile in PROFILES {
            let options = ValidationOptions::default().with_profile(profile);
            let prepared = original.clone().with_validation_options(options.clone());
            let bound = prepared
                .bind_complete_shared_dataset(Arc::clone(&data))
                .unwrap();
            for _ in 0..2 {
                let report = bound.validate().unwrap();
                assert_eq!(report.profile(), profile);
                assert_eq!(report.results().len(), 1, "{select}");
                assert_eq!(
                    report.results().next().unwrap().source_constraint(),
                    Some(&Term::NamedNode(NamedNode::new_unchecked(
                        "http://example.org/C"
                    )))
                );
            }
            for resource in [Resource::ProgramNodes, Resource::MatchSteps] {
                let low =
                    prepared
                        .clone()
                        .with_validation_options(options.clone().with_xpath_regex(
                            profile.xpath_profile().unwrap(),
                            Limits::new().with(resource, 0),
                        ));
                let refused = low
                    .bind_complete_shared_dataset(Arc::clone(&data))
                    .unwrap()
                    .validate();
                assert!(
                    matches!(refused,
                    Err(CompleteValidationError::XPath(error))
                        if matches!(*error, XPathValidationError::Query(ref diagnostic)
                            if diagnostic.code == resource.code())),
                    "{select}: {resource:?}"
                );
                assert_eq!(bound.validate().unwrap().results().len(), 1);
            }
        }
    }
}

#[test]
fn dated_governors_cover_target_binding_and_outrank_native_query_refusals() {
    let text = r#"
        ex:S a sh:NodeShape; sh:target [ a sh:SPARQLTarget; sh:select '''
            SELECT ?this WHERE { ?this <http://example.org/p> ?value FILTER(REGEX(?value, "a")) }
        ''' ]; sh:sparql [ sh:select 'SELECT $this WHERE {}' ] .
    "#;
    let data = turtle::data(PREFIXES, r#"ex:n ex:p "a" ."#);
    let zero = purrdf_sparql_eval::QueryGovernors::UNBOUNDED.with_fuel(0);
    for profile in PROFILES {
        let options = ValidationOptions::default().with_profile(profile);
        let prepared = parsed(text, &options).unwrap();
        let low = PreparedShapes::new(Arc::clone(&prepared)).with_validation_options(
            options.with_xpath_regex(
                profile.xpath_profile().unwrap(),
                Limits::new().with(Resource::MatchSteps, 0),
            ),
        );
        for _ in 0..2 {
            let error = engine::validate_complete_dataset_with_governors(
                Arc::clone(&data),
                Arc::clone(low.shapes()),
                &zero,
            )
            .unwrap_err();
            let CompleteValidationError::Resource(refusal) = error else {
                panic!("the actual target governor must remain authoritative: {error:?}");
            };
            assert!(matches!(
                refusal.tripped(),
                purrdf_core::TrippedGovernor::Budget {
                    dimension: purrdf_core::ResourceDimension::Fuel,
                    ..
                }
            ));
            let report = engine::validate_complete_dataset_with_governors(
                Arc::clone(&data),
                Arc::clone(&prepared),
                &purrdf_sparql_eval::QueryGovernors::UNBOUNDED,
            )
            .unwrap();
            assert_eq!(report.results().len(), 1);
        }
        assert!(matches!(engine::validate_complete_dataset_with_governors(
            Arc::clone(&data), Arc::clone(low.shapes()),
            &purrdf_sparql_eval::QueryGovernors::UNBOUNDED),
            Err(CompleteValidationError::XPath(error))
                if matches!(*error, XPathValidationError::Query(ref diagnostic)
                    if diagnostic.code == Resource::MatchSteps.code())));
    }
}

#[test]
fn canonical_focus_errors_keep_the_actual_typed_cause_across_input_orders() {
    let text = r"
        ex:S a sh:NodeShape; sh:targetSubjectsOf ex:p; sh:sparql ex:C .
        ex:C sh:select '''SELECT $this ?failure WHERE {
            BIND(IF($this = <http://example.org/a>, true, REGEX('a', 'a')) AS ?failure)
        }''' .
    ";
    // The larger fixture crosses the production scheduler's 1,024-focus floor;
    // this local pool makes its actual indexed worker path independent of the host.
    let pool = purrdf_par::Pool::builder().threads(2).build().unwrap();
    for size in [2, 1_025] {
        pool.install(|| {
            let mut rows = String::new();
            let mut requested = Vec::new();
            for index in 1..size {
                use std::fmt::Write as _;
                writeln!(rows, "ex:n{index:04} ex:p \"a\" .").unwrap();
                requested.push(Term::NamedNode(NamedNode::new_unchecked(format!(
                    "http://example.org/n{index:04}"
                ))));
            }
            rows.push_str("ex:a ex:p \"a\" .");
            requested.push(Term::NamedNode(NamedNode::new_unchecked(
                "http://example.org/a",
            )));
            let data = turtle::data(PREFIXES, &rows);
            for profile in PROFILES {
                let options = ValidationOptions::default()
                    .with_profile(profile)
                    .with_xpath_regex(
                        profile.xpath_profile().unwrap(),
                        Limits::new().with(Resource::MatchSteps, 0),
                    );
                for semantic_first in [true, false] {
                    let source = if semantic_first {
                        text.to_owned()
                    } else {
                        text.replace("true, REGEX('a', 'a')", "REGEX('a', 'a'), true")
                    };
                    let binding = PreparedShapes::new(parsed(&source, &options).unwrap())
                        .bind_complete_shared_dataset(Arc::clone(&data))
                        .unwrap();
                    for _ in 0..2 {
                        for outcome in
                            [binding.validate(), binding.validate_focus_nodes(&requested)]
                        {
                            if semantic_first {
                                assert!(
                                    matches!(outcome, Err(CompleteValidationError::Semantic(_))),
                                    "the earlier semantic failure owns this operation"
                                );
                            } else {
                                assert!(
                                    matches!(outcome, Err(CompleteValidationError::XPath(error))
                                if matches!(*error, XPathValidationError::Query(ref diagnostic)
                                    if diagnostic.code == Resource::MatchSteps.code())),
                                    "the earlier native failure owns this operation"
                                );
                            }
                        }
                        requested.reverse();
                    }
                }
            }
        })
        .expect("the pool is installed from outside every pool");
    }
}

#[test]
fn dated_some_value_still_suppresses_an_ordinary_semantic_candidate_failure() {
    let text = r"
        ex:S a sh:NodeShape; sh:targetNode ex:n;
            sh:property [ sh:path ex:p; sh:someValue [
                sh:or ( [ sh:class ex:Duck ] [ sh:sparql ex:C ] )
            ] ] .
        ex:C sh:select 'SELECT $this ?failure WHERE { BIND(true AS ?failure) }' .
    ";
    let options = ValidationOptions::default().with_profile(ShaclProfile::WD_20260918);
    let prepared = PreparedShapes::new(parsed(text, &options).unwrap());
    let failed = prepared
        .bind_complete_shared_dataset(turtle::data(PREFIXES, "ex:n ex:p ex:aBad ."))
        .unwrap();
    let error = failed.validate().unwrap_err();
    let CompleteValidationError::Semantic(failure) = error else {
        panic!("the single candidate has an ordinary semantic failure: {error:?}")
    };
    assert_eq!(failure.focus().to_string(), "<http://example.org/aBad>");
    assert_eq!(
        failure.source_constraint().unwrap().to_string(),
        "<http://example.org/C>"
    );
    let neighbour = prepared
        .bind_complete_shared_dataset(turtle::data(
            PREFIXES,
            "ex:n ex:p ex:aBad, ex:zGood . ex:zGood a ex:Duck .",
        ))
        .unwrap();
    for _ in 0..2 {
        let report = neighbour.validate().unwrap();
        assert!(report.legacy().conforms);
        assert_eq!(report.results().len(), 0);
    }
}

#[test]
fn existential_conformance_does_not_discard_a_reached_function_policy_refusal() {
    let text = r#"
        ex:f a sh:SPARQLFunction; sh:parameter [ sh:path ex:p ];
            sh:select 'SELECT ?result WHERE { VALUES ?p { "x" } BIND(?p AS ?result) }' .
        ex:S a sh:NodeShape; sh:targetNode ex:n;
            sh:property [ sh:path ex:p; sh:someValue [ sh:sparql [ sh:select '''
                SELECT $this WHERE {
                    FILTER(IF($this = <http://example.org/a>,
                              <http://example.org/f>("x"), "ok") = "x")
                }
            ''' ] ] ] .
    "#;
    let profile = ShaclProfile::WD_20260918;
    let options = ValidationOptions::default().with_profile(profile);
    let data = turtle::data(PREFIXES, "ex:n ex:p ex:a, ex:z .");
    let preparation = PreparedShapes::new(parsed(text, &options).unwrap());
    let binding = preparation
        .bind_complete_shared_dataset(Arc::clone(&data))
        .unwrap();
    for _ in 0..2 {
        match binding
            .validate()
            .expect_err("a reached function policy refusal is authoritative")
        {
            CompleteValidationError::Admission(refusal) => {
                assert_eq!(refusal.profile(), profile);
                assert_eq!(refusal.purpose(), QueryPurpose::Function);
                assert_eq!(refusal.reason(), AdmissionReason::Values);
            }
            error => panic!("the typed admission refusal must survive: {error:?}"),
        }
    }
    let dormant = text.replace("$this = <http://example.org/a>", "false");
    assert!(
        PreparedShapes::new(parsed(&dormant, &options).unwrap())
            .bind_complete_shared_dataset(data)
            .unwrap()
            .validate()
            .unwrap()
            .legacy()
            .conforms,
        "an uninvoked function creates no policy refusal"
    );
    let ordered = r#"
        ex:f a sh:SPARQLFunction; sh:parameter [ sh:path ex:p ];
            sh:select 'SELECT ?result WHERE { VALUES ?p { "x" } BIND(?p AS ?result) }' .
        ex:S a sh:NodeShape; sh:targetNode ex:n;
            sh:property [ sh:path ex:p; sh:someValue [ sh:sparql [ sh:select '''
                SELECT $this ?failure WHERE {
                    { FILTER($this = <http://example.org/a>) BIND(true AS ?failure) }
                    UNION
                    { FILTER($this = <http://example.org/b>)
                      FILTER(<http://example.org/f>("x") = "x") }
                }
            ''' ] ] ] .
    "#;
    let binding = PreparedShapes::new(parsed(ordered, &options).unwrap())
        .bind_complete_shared_dataset(turtle::data(PREFIXES, "ex:n ex:p ex:a, ex:b, ex:z ."))
        .unwrap();
    for _ in 0..2 {
        let error = binding.validate().unwrap_err();
        let CompleteValidationError::Admission(refusal) = error else {
            panic!("a suppressed semantic candidate cannot mask policy refusal: {error:?}")
        };
        assert_eq!(refusal.profile(), profile);
        assert_eq!(refusal.purpose(), QueryPurpose::Function);
        assert_eq!(refusal.reason(), AdmissionReason::Values);
    }
}

#[test]
fn a_reached_udf_admission_capsule_wins_its_paired_native_query_diagnostic() {
    let text = r#"
        ex:f a sh:SPARQLFunction; sh:parameter [ sh:path ex:p ];
            sh:select 'SELECT ?result WHERE { VALUES ?p { "x" } BIND(?p AS ?result) }' .
        ex:S a sh:NodeShape; sh:targetNode ex:n; sh:sparql [ sh:select '''
            SELECT $this WHERE { FILTER(ex:f("x") = "x") }
        ''' ] .
    "#;
    for profile in PROFILES {
        let options = ValidationOptions::default().with_profile(profile);
        let prepared = PreparedShapes::new(parsed(text, &options).unwrap());
        let complete = prepared
            .bind_complete_shared_dataset(turtle::data(PREFIXES, ""))
            .unwrap();
        match complete.validate().unwrap_err() {
            CompleteValidationError::Admission(refusal) => {
                assert_eq!(refusal.profile(), profile);
                assert_eq!(refusal.purpose(), QueryPurpose::Function);
                assert_eq!(refusal.reason(), AdmissionReason::Values);
            }
            error => panic!("the actual UDF capsule must remain authoritative: {error:?}"),
        }
        let law = profile.xpath_profile().unwrap();
        let native = prepared
            .with_xpath_regex(law, Limits::new())
            .bind_shared_dataset(turtle::data(PREFIXES, ""))
            .unwrap();
        assert!(
            matches!(native.validate(), Err(XPathValidationError::Complete(error))
            if matches!(*error, CompleteValidationError::Admission(_)))
        );
        let dormant = text.replace("ex:f(\"x\")", "IF(false, ex:f(\"x\"), \"x\")");
        let report = PreparedShapes::new(parsed(&dormant, &options).unwrap())
            .bind_complete_shared_dataset(turtle::data(PREFIXES, ""))
            .unwrap()
            .validate()
            .unwrap();
        assert_eq!(
            report.results().len(),
            1,
            "a short-circuited call is not invoked"
        );
    }
}

#[test]
fn product_admit_rebuild_and_expectation_doors_reconstruct_the_current_bundle() {
    let preparation = PreparedShapes::new(Arc::new(turtle::loads(PREFIXES, BACKREFERENCE)));
    let bytes = preparation
        .to_product(
            &ShapesProfile::CORE,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .unwrap();
    let expected = *ShapesProduct::open(&bytes)
        .unwrap()
        .declared_identity()
        .digest();
    let data = turtle::data(PREFIXES, r#"ex:n ex:p "aa" ."#);
    for profile in PROFILES {
        let options = ValidationOptions::default().with_profile(profile);
        let host = HostBindings::empty();
        let restored = [
            ShapesProduct::open(&bytes).unwrap().admit_with_options(
                &ShapesProfile::CORE,
                &host,
                &options,
            ),
            ShapesProduct::open(&bytes)
                .unwrap()
                .admit_expecting_with_options(&ShapesProfile::CORE, &host, &expected, &options),
            ShapesProduct::open(&bytes).unwrap().rebuild_with_options(
                &ShapesProfile::CORE,
                &host,
                &options,
            ),
            ShapesProduct::open(&bytes)
                .unwrap()
                .rebuild_expecting_with_options(&ShapesProfile::CORE, &host, &expected, &options),
        ];
        for prepared in restored {
            let prepared = prepared.unwrap();
            assert_eq!(
                prepared
                    .to_product(
                        &ShapesProfile::CORE,
                        &mut purrdf_core::CanonicalizationControl::new(
                            purrdf_core::CANON_CORPUS_POLICY,
                            None
                        )
                    )
                    .unwrap(),
                bytes
            );
            let report = prepared
                .bind_complete_shared_dataset(Arc::clone(&data))
                .unwrap()
                .validate()
                .unwrap();
            assert_eq!(report.profile(), profile);
            assert!(report.legacy().conforms);
        }
    }
}

#[test]
fn public_global_rule_execution_audits_original_query_even_for_an_empty_join() {
    let text = r"
        ex:R a sh:SPARQLRule; sh:runOnce true; sh:construct '''
            CONSTRUCT { <http://example.org/n> <http://example.org/q> ?v }
            WHERE { ?s <http://example.org/missing> ?v MINUS { ?s <http://example.org/p> ?v } }
        ''' .
    ";
    for profile in PROFILES {
        let options = ValidationOptions::default().with_profile(profile);
        let shapes = parsed(text, &options).unwrap();
        for rows in ["", "ex:n ex:missing 1 ."] {
            let data = turtle::data(PREFIXES, rows);
            let holder = ShaclData::new(Arc::clone(&data), data, None);
            let outcome = infer_complete(&holder, &shapes, &RuleOptions::default());
            if profile == ShaclProfile::REC_20170720 {
                assert!(
                    matches!(&outcome,
                    Err(CompleteValidationError::RuleExecution { cause, coordinates })
                        if matches!(cause.as_ref(), CompleteValidationError::Admission(refusal)
                            if refusal.reason() == AdmissionReason::Minus
                                && refusal.purpose() == QueryPurpose::GlobalConstructRule)
                            && coordinates.program_identity().is_some()
                            && coordinates.executions().is_empty()),
                    "the REC source audit must run even for an empty join: {outcome:?}"
                );
            } else {
                // The draft's pre-binding restrictions do not invent a focus
                // binding for a global rule with no declared parameters.
                assert_eq!(
                    outcome
                        .unwrap()
                        .dataset()
                        .owned_quads()
                        .filter(|quad| quad.predicate == "http://example.org/q")
                        .count(),
                    usize::from(!rows.is_empty())
                );
            }
        }
        let valid = parsed(
            &text.replace(" MINUS { ?s <http://example.org/p> ?v }", ""),
            &options,
        )
        .unwrap();
        let data = turtle::data(PREFIXES, "ex:n ex:missing 1 .");
        let holder = ShaclData::new(Arc::clone(&data), data, None);
        assert_eq!(
            infer_complete(&holder, &valid, &RuleOptions::default())
                .unwrap()
                .dataset()
                .owned_quads()
                .filter(|quad| quad.predicate == "http://example.org/q")
                .count(),
            1
        );
    }
}

/// One shape whose `sh:sparql` constraint runs `select`, targeting `ex:n`.
fn values_constraint(select: &str) -> String {
    format!(
        r"ex:S a sh:NodeShape; sh:targetNode ex:n;
            sh:sparql [ sh:select '''{select}''' ] ."
    )
}

/// SHACL 1.2 SPARQL Extensions, Appendix A: "SPARQL queries MUST not contain a `VALUES`
/// clause that mentions any potentially pre-bound variable". The draft law refuses a
/// VALUES clause over `$this`, over a constraint component's parameter variable, and
/// admits (and runs) one over a variable nothing pre-binds; the Recommendation law
/// refuses all of them ("SPARQL queries must not contain a VALUES clause").
#[test]
fn values_is_refused_only_when_it_mentions_a_pre_bound_variable_under_the_draft_law() {
    let data = turtle::data(PREFIXES, r#"ex:n ex:p "forbidden", "fine" ."#);
    let local = values_constraint(
        r#"SELECT $this ?value WHERE {
            VALUES ?value { "forbidden" }
            $this <http://example.org/p> ?value .
        }"#,
    );
    let mentions_this =
        values_constraint("SELECT $this WHERE { VALUES $this { <http://example.org/n> } }");

    let draft = ValidationOptions::default().with_profile(ShaclProfile::WD_20260918);
    let shapes = parsed(&local, &draft).expect("a VALUES clause over an unbound name is admitted");
    let report = PreparedShapes::new(shapes)
        .bind_complete_shared_dataset(Arc::clone(&data))
        .unwrap()
        .validate()
        .unwrap();
    assert!(
        !report.legacy().conforms,
        "the admitted query runs and finds the value"
    );
    assert_eq!(report.results().len(), 1);

    let shapes = parsed(&mentions_this, &draft).expect("the draft refuses it at execution");
    match PreparedShapes::new(shapes)
        .bind_complete_shared_dataset(Arc::clone(&data))
        .unwrap()
        .validate()
        .expect_err("a VALUES clause over $this is refused")
    {
        CompleteValidationError::Admission(refusal) => {
            assert_eq!(refusal.reason(), AdmissionReason::Values);
            assert_eq!(refusal.variable(), Some("this"));
        }
        error => panic!("the typed admission refusal must survive: {error:?}"),
    }

    // A constraint component's parameter variable is potentially pre-bound too.
    let component = |variable: &str| {
        format!(
            r"ex:C a sh:ConstraintComponent; sh:parameter [ sh:path ex:argument ];
                sh:nodeValidator [ a sh:SPARQLSelectValidator;
                    sh:select 'SELECT $this WHERE {{ VALUES ?{variable} {{ true }} }}' ] .
            ex:S a sh:NodeShape; sh:targetNode ex:n; ex:argument true ."
        )
    };
    let named = parsed(&component("argument"), &draft).unwrap();
    match PreparedShapes::new(named)
        .bind_complete_shared_dataset(Arc::clone(&data))
        .unwrap()
        .validate()
        .expect_err("a VALUES clause over a parameter variable is refused")
    {
        CompleteValidationError::Admission(refusal) => {
            assert_eq!(refusal.reason(), AdmissionReason::Values);
            assert_eq!(refusal.variable(), Some("argument"));
        }
        error => panic!("the typed admission refusal must survive: {error:?}"),
    }
    let other = parsed(&component("other"), &draft).unwrap();
    PreparedShapes::new(other)
        .bind_complete_shared_dataset(data)
        .unwrap()
        .validate()
        .expect("a VALUES clause over a name the component does not pre-bind is admitted");

    // Under the Recommendation law every VALUES clause is refused when the shapes load.
    let rec = ValidationOptions::default().with_profile(ShaclProfile::REC_20170720);
    for text in [&local, &mentions_this] {
        match parsed(text, &rec).expect_err("the Recommendation refuses every VALUES clause") {
            CompleteValidationError::Admission(refusal) => {
                assert_eq!(refusal.profile(), ShaclProfile::REC_20170720);
                assert_eq!(refusal.reason(), AdmissionReason::Values);
            }
            error => panic!("the typed admission refusal must survive: {error:?}"),
        }
    }
}

/// A dated-law admission refusal of a custom function's `sh:select` body, reached through a
/// SPARQL call, fails the validation with the typed admission refusal: the call's SPARQL
/// error is for evaluation failures only (SHACL 1.2 SPARQL Extensions, "Evaluation of
/// Custom SPARQL Functions"), and a query the law never admitted is not evaluated at all.
/// The neighbour body, a `VALUES` clause over a name nothing pre-binds, is admitted and
/// returns its value.
#[test]
fn a_dated_admission_refusal_inside_a_function_body_still_fails_the_validation() {
    let data = turtle::data(PREFIXES, r#"ex:n ex:p "x" ."#);
    let shapes_with = |body_select: &str| {
        format!(
            r"ex:f a sh:ListParameterExpressionFunction ;
                 sh:bodyExpression [ sh:select '''{body_select}''' ] .
               ex:S a sh:NodeShape; sh:targetNode ex:n;
                 sh:sparql [ sh:select '''SELECT $this ?value WHERE {{
                   BIND (<http://example.org/f>() AS ?value) }}''' ] ."
        )
    };
    let refused =
        shapes_with("SELECT ?v WHERE { VALUES $this { <http://example.org/n> } ?v ?p ?o }");
    let admitted = shapes_with("SELECT ?v WHERE { VALUES ?v { 7 } }");
    for profile in [ShaclProfile::WD_20260918, ShaclProfile::ED_20261016] {
        let options = ValidationOptions::default().with_profile(profile);
        let run = |text: &str| {
            PreparedShapes::new(parsed(text, &options).expect("the shapes graph loads"))
                .bind_complete_shared_dataset(Arc::clone(&data))
                .unwrap()
                .validate()
        };
        match run(&refused).expect_err("the refused body must fail the validation") {
            CompleteValidationError::Admission(refusal) => {
                assert_eq!(refusal.reason(), AdmissionReason::Values, "{profile:?}");
            }
            error => panic!("{profile:?}: the typed admission refusal must survive: {error:?}"),
        }
        let report = run(&admitted).expect("the neighbour body is admitted");
        assert_eq!(
            report.results().len(),
            1,
            "{profile:?}: the admitted body returns 7"
        );
    }
}
