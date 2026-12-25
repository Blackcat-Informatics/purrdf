// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The one rules engine, end to end: SHACL 1.2 Inference Rules through the public
//! API, and rule sets built directly in the rule-set IR (`srl::ir`).
//!
//! Every refusal here is paired with the valid neighbour that must still succeed, and
//! every neighbour's control differs from its treatment in the observable the test
//! reads.

#[path = "support/terms.rs"]
mod terms;

use std::fmt::Write as _;
use std::sync::Arc;
use terms::ex_ns as iri;
use terms::integer as int;

use purrdf_rdf::RdfDataset;
use purrdf_shapes::data::ShaclData;
use purrdf_shapes::engine::{self, parse_shapes};
use purrdf_shapes::product::{HostBindings, ProductDimension, ShapesProduct, ShapesProfile};
use purrdf_shapes::report::CompleteValidationError;
use purrdf_shapes::rules::{
    RuleDatasetLaw, RuleOptions, RuleProcessor, RuleSetDeclaration, RuleSource, infer,
    run_rules_with_options,
};
use purrdf_shapes::shapes::Shapes;
use purrdf_shapes::srl::{
    self,
    ir::{
        DeclaredSchedule, Element, ElementRule, IrRule, IrRuleBody, PatternTerm, RuleSet,
        Scheduling, TriplePattern,
    },
};
use purrdf_shapes::term::{Literal, NamedNode, Term};
use purrdf_shapes::text_ingest::parse_turtle_to_dataset;
use purrdf_shapes::{PreparationRefusal, ShaclProfile, ShapesError, ShapesImports};
use purrdf_sparql_algebra::{Args, ArithmeticOperator, Child, Expression, Function, Variable};

const PREFIXES: &str = r"
    @prefix sh:   <http://www.w3.org/ns/shacl#> .
    @prefix ex:   <http://example.org/ns#> .
    @prefix rdf:  <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
    @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
    @prefix xsd:  <http://www.w3.org/2001/XMLSchema#> .
";

const EX: &str = "http://example.org/ns#";
use purrdf_xsd::datatype::XSD_INTEGER;

fn shapes(body: &str) -> Result<Shapes, String> {
    parse_shapes(&format!("{PREFIXES}\n{body}"), None).map_err(|error| error.to_string())
}

fn data(ttl: &str) -> ShaclData {
    let dataset: Arc<RdfDataset> =
        parse_turtle_to_dataset(&format!("{PREFIXES}\n{ttl}"), None).expect("data parses");
    let projected = engine::project_dataset(dataset.as_ref()).expect("projects");
    ShaclData::new(Arc::clone(&projected), projected, None)
}

/// Run the rules and return the inferred triples as `(s, p, o)` strings.
fn run(
    data_ttl: &str,
    shapes_body: &str,
    options: &RuleOptions,
) -> Result<Vec<(String, String, String)>, String> {
    let shapes = shapes(shapes_body)?;
    let inference = infer(&data(data_ttl), &shapes, options).map_err(|error| error.to_string())?;
    Ok(inference
        .inferred()
        .iter()
        .map(|[s, p, o]| (s.to_string(), p.to_string(), o.to_string()))
        .collect())
}

fn has(inferred: &[(String, String, String)], s: &str, p: &str, o: &Term) -> bool {
    inferred.contains(&(iri(s).to_string(), iri(p).to_string(), o.to_string()))
}

// ── sh:ruleProcessor ────────────────────────────────────────────────────────────

/// SHACL 1.2 Inference Rules: "A rules engine that encounters rules or rule sets with
/// a value for sh:ruleProcessor that they are unable to handle MUST report a failure."
/// A processor the host registered is handled; the same graph without the
/// registration is refused — at rule and at rule-set level.
#[test]
fn a_known_rule_processor_loads_and_an_unknown_one_is_refused() {
    let at_rule = r"
        ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
          sh:rule [ a sh:TripleRule ; sh:ruleProcessor ex:Standard ;
                    sh:predicate ex:seen ; sh:object true ] .";
    let at_set = r"
        ex:Set a sh:RuleSet ; sh:ruleProcessor ex:Standard ; sh:hasRule ex:r .
        ex:r a sh:TripleRule ; sh:predicate ex:seen ; sh:object true .
        ex:S a sh:NodeShape ; sh:targetClass ex:Person ; sh:rule ex:r .";
    let known =
        RuleOptions::default().with_rule_processor(iri("Standard"), RuleProcessor::Standard);
    let truth = Term::Literal(Literal::new_typed_literal(
        "true",
        NamedNode::from("http://www.w3.org/2001/XMLSchema#boolean"),
    ));
    for body in [at_rule, at_set] {
        let native = {
            let shapes = shapes(body).expect("processor declaration parses");
            purrdf_shapes::rules::shacl_rule_set(&shapes, &RuleOptions::default()).unwrap_err()
        };
        let captured = purrdf_testkit::error_capture::Capture::read(&native);
        assert!(matches!(
            captured.code,
            "shacl-rule-processor" | "shacl-rule-set-processor"
        ));
        let processor = captured.child("processor");
        assert!(
            matches!(processor.field("iri"), thin_rust_error::ErrorValue::Identifier(value) if value == format!("{EX}Standard"))
        );
        let refused = run("ex:alice a ex:Person .", body, &RuleOptions::default())
            .expect_err("an unregistered processor is refused");
        assert!(refused.contains("sh:ruleProcessor"), "{refused}");
        let inferred = run("ex:alice a ex:Person .", body, &known).expect("a known processor runs");
        assert!(has(&inferred, "alice", "seen", &truth), "{inferred:?}");
    }
    // A string-literal processor value is admitted too ("IRIs, or literals with
    // datatype xsd:string"), and is refused until registered.
    let string_valued = r#"
        ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
          sh:rule [ a sh:TripleRule ; sh:ruleProcessor "Standard" ;
                    sh:predicate ex:seen ; sh:object true ] ."#;
    assert!(
        run(
            "ex:alice a ex:Person .",
            string_valued,
            &RuleOptions::default()
        )
        .is_err()
    );
    let registered = RuleOptions::default().with_rule_processor(
        Term::Literal(Literal::new_simple_literal("Standard")),
        RuleProcessor::Standard,
    );
    assert!(run("ex:alice a ex:Person .", string_valued, &registered).is_ok());
    // A processor value that is neither is ill-formed at load.
    let err = shapes(
        r"ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
            sh:rule [ a sh:TripleRule ; sh:ruleProcessor 3 ; sh:predicate ex:p ; sh:object ex:o ] .",
    )
    .expect_err("an integer processor value is ill-formed");
    assert!(err.contains("sh:ruleProcessor"), "{err}");
}

// ── SPARQL rule templates ───────────────────────────────────────────────────────

const TEMPLATE: &str = r#"
    ex:Scale a sh:SPARQLRuleTemplate ; rdfs:subClassOf sh:Rule ;
      sh:parameter [ sh:path ex:source ] ;
      sh:parameter [ sh:path ex:target ] ;
      sh:parameter [ sh:path ex:factor ; sh:optional true ] ;
      sh:construct """CONSTRUCT { $this $target ?v } WHERE {
          $this $source ?b . BIND (?b * COALESCE($factor, 1) AS ?v) }""" .
    ex:M a sh:NodeShape ; sh:targetClass ex:Measure ; sh:rule ex:r ."#;

/// "Report a failure if any of the declared parameters that are not declared as
/// sh:optional true have no value in R." A fully bound instance runs; the same instance
/// missing a required parameter is refused; an optional parameter may be absent; two
/// values for one parameter have no single pre-binding map and are refused.
#[test]
fn a_bound_template_runs_and_a_missing_parameter_is_refused() {
    let bound =
        format!("{TEMPLATE} ex:r a ex:Scale ; ex:source ex:m ; ex:target ex:ft ; ex:factor 3 .");
    let inferred = run(
        "ex:x a ex:Measure ; ex:m 2 .",
        &bound,
        &RuleOptions::default(),
    )
    .expect("the bound instance runs");
    assert!(has(&inferred, "x", "ft", &int(6)), "{inferred:?}");

    let optional_absent =
        format!("{TEMPLATE} ex:r a ex:Scale ; ex:source ex:m ; ex:target ex:ft .");
    let inferred = run(
        "ex:x a ex:Measure ; ex:m 2 .",
        &optional_absent,
        &RuleOptions::default(),
    )
    .expect("an absent optional parameter is unbound");
    assert!(has(&inferred, "x", "ft", &int(2)), "{inferred:?}");

    let missing = format!("{TEMPLATE} ex:r a ex:Scale ; ex:source ex:m .");
    let err = shapes(&missing).expect_err("a missing required parameter is refused");
    assert!(err.contains("non-optional parameter"), "{err}");

    let doubled = format!("{TEMPLATE} ex:r a ex:Scale ; ex:source ex:m , ex:n ; ex:target ex:ft .");
    let err = shapes(&doubled).expect_err("two values for one parameter are refused");
    assert!(err.contains("2 values"), "{err}");
}

// ── Global rules, rule sets, layers and orders ──────────────────────────────────

/// A global rule runs once over the graph with no focus node; a global triple rule
/// with an absent position infers nothing ("which is empty for global rules"), while
/// the same rule with every position present infers its triple.
#[test]
fn global_rules_run_without_a_focus_node() {
    let inferred = run(
        "ex:a ex:knows ex:b .",
        r#"
        ex:sym a sh:SPARQLRule ;
          sh:construct "CONSTRUCT { ?o ?p ?s } WHERE { ?s ?p ?o }" .
        ex:empty a sh:TripleRule ; sh:predicate ex:never ; sh:object ex:never .
        ex:constant a sh:TripleRule ; sh:subject ex:k ; sh:predicate ex:is ; sh:object ex:v ."#,
        &RuleOptions::default(),
    )
    .expect("runs");
    assert!(has(&inferred, "b", "knows", &iri("a")), "{inferred:?}");
    assert!(has(&inferred, "k", "is", &iri("v")), "{inferred:?}");
    assert!(
        !inferred
            .iter()
            .any(|(_, p, _)| *p == iri("never").to_string())
    );
}

/// A legal empty CONSTRUCT produces no facts while its neighbour still executes.
#[test]
fn empty_construct_preserves_the_neighbouring_rule() {
    let empty = r#"ex:empty a sh:SPARQLRule ;
        sh:construct "CONSTRUCT {} WHERE { ?s ?p ?o }" ."#;
    let neighbour = r#"ex:reverse a sh:SPARQLRule ;
        sh:construct "CONSTRUCT { ?o ?p ?s } WHERE { ?s ?p ?o }" ."#;
    let options = RuleOptions::default();
    assert_eq!(run("ex:a ex:knows ex:b .", empty, &options).unwrap(), []);
    let expected = run("ex:a ex:knows ex:b .", neighbour, &options).unwrap();
    assert_eq!(expected.len(), 1);
    assert_eq!(
        run(
            "ex:a ex:knows ex:b .",
            &format!("{empty} {neighbour}"),
            &options
        )
        .unwrap(),
        expected,
    );
}

/// A rule set selects its members and its included sets' members; the default rule
/// set is every rule; an undeclared rule set is refused.
#[test]
fn a_rule_set_selects_its_rules() {
    let body = r"
        ex:One a sh:RuleSet ; sh:hasRule ex:r1 ; sh:includesRuleSet ex:Two .
        ex:Two a sh:RuleSet ; sh:hasRule ex:r2 .
        ex:r1 a sh:TripleRule ; sh:subject ex:a ; sh:predicate ex:p ; sh:object ex:one .
        ex:r2 a sh:TripleRule ; sh:subject ex:a ; sh:predicate ex:p ; sh:object ex:two .
        ex:r3 a sh:TripleRule ; sh:subject ex:a ; sh:predicate ex:p ; sh:object ex:three .";
    let all = run("ex:x ex:y ex:z .", body, &RuleOptions::default()).expect("runs");
    for value in ["one", "two", "three"] {
        assert!(has(&all, "a", "p", &iri(value)), "{value}: {all:?}");
    }
    let one = run(
        "ex:x ex:y ex:z .",
        body,
        &RuleOptions::default().with_rule_set(NamedNode::from(format!("{EX}One").as_str())),
    )
    .expect("runs");
    assert!(has(&one, "a", "p", &iri("one")) && has(&one, "a", "p", &iri("two")));
    assert!(!has(&one, "a", "p", &iri("three")), "{one:?}");
    let err = run(
        "ex:x ex:y ex:z .",
        body,
        &RuleOptions::default().with_rule_set(NamedNode::from(format!("{EX}Nope").as_str())),
    )
    .expect_err("an undeclared rule set is refused");
    assert!(err.contains("not declared"), "{err}");
}

/// "Rules with the same order are executed concurrently and must not see each other's
/// inferences before they have all completed" — while a later order DOES see an
/// earlier one's: the treatment (two orders) infers one triple, the control (one
/// order) both.
#[test]
fn same_order_rules_run_concurrently_and_orders_run_in_sequence() {
    let rules = |p_order: u8, q_order: u8| {
        format!(
            r#"
            ex:P a sh:SPARQLRule ; sh:order {p_order} ; sh:construct
              "CONSTRUCT {{ ?n ex:p true }} WHERE {{ ?n a ex:Node FILTER NOT EXISTS {{ ?n ex:q true }} }}" .
            ex:Q a sh:SPARQLRule ; sh:order {q_order} ; sh:construct
              "CONSTRUCT {{ ?n ex:q true }} WHERE {{ ?n a ex:Node FILTER NOT EXISTS {{ ?n ex:p true }} }}" ."#
        )
    };
    let together = run("ex:n a ex:Node .", &rules(0, 0), &RuleOptions::default()).expect("runs");
    assert_eq!(together.len(), 2, "{together:?}");
    let ordered = run("ex:n a ex:Node .", &rules(0, 1), &RuleOptions::default()).expect("runs");
    assert_eq!(ordered.len(), 1, "{ordered:?}");
    assert!(ordered[0].1.ends_with("#p>"), "{ordered:?}");
}

/// "All temporary triples, i.e., triples whose reifier is marked with sh:tempTriple
/// true, are automatically deleted by the SHACL engine at the end of the inference
/// process", reifiers included — visible to the later layer that reads them. The
/// control marks nothing and keeps everything.
#[test]
fn temporary_triples_are_visible_then_deleted() {
    let rules = |mark: &str| {
        format!(
            r#"
            ex:collect a sh:SPARQLRule ; sh:runOnce true ; sh:construct """
              PREFIX ex: <http://example.org/ns#>
              CONSTRUCT {{ ?a ex:tmp ?b . ?r <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> ?t . {mark} }}
              WHERE {{ ?a ex:link ?b BIND (BNODE() AS ?r) BIND (TRIPLE(?a, ex:tmp, ?b) AS ?t) }}""" .
            ex:use a sh:SPARQLRule ; sh:layer 1 ; sh:construct
              "PREFIX ex: <http://example.org/ns#> CONSTRUCT {{ ?a ex:final ?b }} WHERE {{ ?a ex:tmp ?b }}" ."#
        )
    };
    let temporary = run(
        "ex:a ex:link ex:b .",
        &rules("?r <http://www.w3.org/ns/shacl#tempTriple> true ."),
        &RuleOptions::default(),
    )
    .expect("runs");
    assert!(has(&temporary, "a", "final", &iri("b")), "{temporary:?}");
    assert_eq!(
        temporary.len(),
        1,
        "only the final triple survives: {temporary:?}"
    );
    let kept = run("ex:a ex:link ex:b .", &rules(""), &RuleOptions::default()).expect("runs");
    assert!(has(&kept, "a", "tmp", &iri("b")), "{kept:?}");
    assert!(kept.len() >= 3, "{kept:?}");
}

/// `sh:sourceRule` tracking, when asked for, reifies each inferred triple with its rule
/// — and it is not visible to rules, so it changes nothing else.
#[test]
fn source_rules_are_tracked_on_request() {
    let body = r"
        ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
          sh:rule ex:r .
        ex:r a sh:TripleRule ; sh:predicate ex:seen ; sh:object ex:yes .";
    let shapes = shapes(body).expect("loads");
    let plain = infer(
        &data("ex:alice a ex:Person ."),
        &shapes,
        &RuleOptions::default(),
    )
    .expect("runs");
    let tracked = infer(
        &data("ex:alice a ex:Person ."),
        &shapes,
        &RuleOptions::default().with_source_rules(true),
    )
    .expect("runs");
    assert_eq!(
        plain.inferred(),
        tracked.inferred(),
        "tracking infers nothing new"
    );
    assert_eq!(plain.dataset().reifiers().count(), 0);
    let reifiers: Vec<_> = tracked.dataset().reifiers().collect();
    assert_eq!(reifiers.len(), 1, "one inferred triple, one reifier");
    assert_eq!(tracked.dataset().annotations_of(reifiers[0].0).count(), 1);
}

/// A derived triple's explanation names the rule that derived it.
#[test]
fn a_derived_triple_explains_itself() {
    let shapes = shapes(
        r"ex:S a sh:NodeShape ; sh:targetClass ex:Person ; sh:rule ex:tag .
          ex:tag a sh:TripleRule ; sh:predicate ex:seen ; sh:object ex:yes .",
    )
    .expect("loads");
    let inference = infer(
        &data("ex:alice a ex:Person ."),
        &shapes,
        &RuleOptions::default(),
    )
    .expect("runs");
    let explanation = inference
        .explain_conclusion(&[iri("alice"), iri("seen"), iri("yes")])
        .expect("the inferred triple is explained");
    assert_eq!(explanation.rule(), &iri("tag"));
    assert!(
        inference
            .explain_conclusion(&[iri("alice"), iri("seen"), iri("no")])
            .is_none(),
        "a triple nothing inferred has no explanation"
    );
    assert_eq!(inference.contract_hash().len(), 64);
}

// ── Rules entailment and rule-node well-formedness ──────────────────────────────

#[test]
fn rules_entailment_regimes_are_profile_specific() {
    let admit = |profile, regime| {
        engine::parse_shapes_with_options(
            &format!("{PREFIXES}\nex:shapes sh:entailment {regime} ."),
            None,
            None,
            None,
            &ShapesImports::new(),
            &engine::ValidationOptions::default().with_profile(profile),
        )
        .map(|shapes| shapes.rules.entailment)
        .map_err(|error| error.to_string())
    };
    let rec = admit(ShaclProfile::REC_20170720, "sh:RulesEntailment");
    let legacy = admit(ShaclProfile::LEGACY, "sh:Rules");
    assert!(
        rec.as_ref().is_err_and(|message| {
            message.contains("RulesEntailment") && message.contains(ShaclProfile::REC_20170720.id())
        }) && legacy == Ok(true),
        "REC sh:RulesEntailment: {rec:?}; Legacy sh:Rules: {legacy:?}"
    );
}

/// `sh:entailment sh:RulesEntailment` runs the rules before validating: the treatment
/// conforms, the identical graph without the declaration does not, and any other
/// entailment regime is still refused at load.
#[test]
fn rules_entailment_runs_the_rules_before_validation() {
    let graph = |entailment: &str, where_body: &str| {
        format!(
            r#"
            <http://example.org/shapes> {entailment} .
            ex:S a sh:NodeShape ; sh:targetClass ex:Person ; sh:rule ex:name ;
              sh:property [ sh:path ex:fullName ; sh:hasValue "Alice" ] .
            ex:name a sh:SPARQLRule ; sh:construct
              "CONSTRUCT {{ $this ex:fullName ?n }} WHERE {{ {where_body} }}" ."#
        )
    };
    let data_ttl = r#"ex:alice a ex:Person ; ex:first "Alice" ."#;
    let parse = |profile, entailment| {
        engine::parse_shapes_with_options(
            &format!("{PREFIXES}\n{}", graph(entailment, "$this ex:first ?n")),
            None,
            None,
            None,
            &ShapesImports::new(),
            &engine::ValidationOptions::default().with_profile(profile),
        )
    };
    let projected = data(data_ttl);
    let canonical = "sh:entailment sh:RulesEntailment";
    for (profile, declaration) in [
        (ShaclProfile::LEGACY, "sh:entailment sh:Rules"),
        (ShaclProfile::LEGACY, canonical),
        (ShaclProfile::WD_20260918, canonical),
        (ShaclProfile::ED_20261126, canonical),
    ] {
        let shapes = parse(profile, declaration).expect("supported regime loads");
        assert!(engine::validate_with(&projected, &shapes).unwrap().conforms);
    }
    let rec = ShaclProfile::REC_20170720;
    let plain = parse(rec, "rdfs:label \"no regime\"").expect("valid REC shapes");
    assert!(!engine::validate_with(&projected, &plain).unwrap().conforms);
    let unsupported = "sh:entailment <http://www.w3.org/ns/entailment/RDFS>";
    let error = parse(ShaclProfile::LEGACY, unsupported).expect_err("unknown regime");
    assert!(error.to_string().contains("unsupported entailment regime"));

    let retained = parse(ShaclProfile::WD_20260918, canonical).expect("supported source law");
    let rebound = engine::PreparedShapes::new(Arc::new(retained))
        .with_validation_options(engine::ValidationOptions::default().with_profile(rec));
    let error = rebound
        .bind_shared_dataset(
            parse_turtle_to_dataset(&format!("{PREFIXES}\n{data_ttl}"), None).unwrap(),
        )
        .expect_err("changing the request cannot execute an unsupported retained regime");
    assert!(error.to_string().contains(rec.id()));

    let original = parse_turtle_to_dataset(&format!("{PREFIXES}\n{data_ttl}"), None)
        .expect("original data parses");
    let parse_named_base = |profile, entailment| {
        let body = graph(entailment, "GRAPH <urn:graph:base> { $this ex:first ?n }");
        engine::parse_shapes_with_options(
            &format!("{PREFIXES}\n{body}"),
            None,
            None,
            None,
            &ShapesImports::new(),
            &engine::ValidationOptions::default().with_profile(profile),
        )
        .expect("named-base shapes parse")
    };
    let rules = "sh:entailment sh:RulesEntailment";
    let latest = parse_named_base(ShaclProfile::ED_20261126, rules);
    let conforms = |shapes: &Shapes| {
        engine::validate_with(&projected, shapes)
            .expect("validates")
            .conforms
    };
    assert!(conforms(&latest));
    assert!(!conforms(&parse_named_base(
        ShaclProfile::ED_20261106,
        rules
    )));
    assert!(!conforms(&parse_named_base(
        ShaclProfile::ED_20261126,
        "rdfs:label \"no regime\""
    )));

    let options = RuleOptions::default();
    let inferred = run_rules_with_options(RuleSource::Shapes(&latest), &original, &options)
        .expect("latest rules run");
    assert_eq!(
        inferred.inferred(),
        &[[
            iri("alice"),
            iri("fullName"),
            Term::Literal(Literal::new_simple_literal("Alice"))
        ]]
    );
    let legacy = options.with_dataset_law(RuleDatasetLaw::Legacy);
    let inferred = run_rules_with_options(RuleSource::Shapes(&latest), &original, &legacy)
        .expect("explicit legacy rules run");
    let expected: &[[Term; 3]] = &[];
    assert_eq!(inferred.inferred(), expected);
}

#[test]
fn rules_entailment_named_base_excludes_named_only_input() {
    use purrdf_rdf::native_codecs::{NativeRdfFormat, parse_dataset};
    use purrdf_shapes::engine::{PreparedShapes, ValidationOptions};

    let source = format!(
        "{PREFIXES}
         _:focus a ex:Person ; ex:first \"Alice\" .
         ex:named {{ _:focus ex:first \"Mallory\" . }}"
    );
    let original = parse_dataset(source.as_bytes(), NativeRdfFormat::TriG.media_type(), None)
        .expect("original data parses");
    let shape_source = format!(
        "{PREFIXES}
         ex:shapes sh:entailment sh:RulesEntailment .
         ex:S a sh:NodeShape ; sh:targetClass ex:Person ; sh:rule ex:name ;
             sh:property [ sh:path ex:fullName ; sh:hasValue \"Alice\" ; sh:maxCount 1 ] .
         ex:name a sh:SPARQLRule ; sh:construct
             \"\"\"CONSTRUCT {{ $this ex:fullName ?n }} WHERE {{
                 GRAPH <urn:graph:base> {{ $this ex:first ?n }}
             }}\"\"\" ."
    );
    let shapes = Arc::new(
        engine::parse_shapes_with_options(
            &shape_source,
            None,
            None,
            None,
            &ShapesImports::new(),
            &ValidationOptions::default().with_profile(ShaclProfile::ED_20261126),
        )
        .expect("rule entailment shapes parse"),
    );
    let raw = engine::validate_dataset(&original, &shapes).expect("raw validation succeeds");
    assert!(raw.conforms, "{raw:?}");
    let prepared = PreparedShapes::new(Arc::clone(&shapes));
    let bound = prepared
        .bind_dataset(&original)
        .expect("borrowed dataset binds");
    let shared = prepared
        .bind_shared_dataset(Arc::clone(&original))
        .expect("shared dataset binds");
    let complete = prepared
        .bind_complete_shared_dataset(original)
        .expect("complete shared dataset binds");
    for bound in [&bound, &shared, complete.legacy_binding()] {
        let report = bound.validate().expect("bound validation succeeds");
        assert!(report.conforms, "{report:?}");
    }

    let reserved = source.replace("ex:named", "<urn:graph:base>");
    let reserved = parse_dataset(
        reserved.as_bytes(),
        NativeRdfFormat::TriG.media_type(),
        None,
    )
    .expect("reserved graph is valid RDF");
    for result in [
        engine::validate_dataset(&reserved, &shapes).map(|_| ()),
        prepared.bind_shared_dataset(reserved).map(|_| ()),
    ] {
        let error = result.expect_err("the reserved named graph must be refused");
        assert!(
            matches!(error, ShapesError::RulesEntailment(ref cause)
                if cause.to_string().contains("input graph <urn:graph:base> conflicts")),
            "{error:?}"
        );
    }
}

/// Shapes graph for the rule-set entailment tests: `ex:Alice` has a first and a last
/// name; `ex:FullName` derives `ex:fullName`, `ex:Greeting` derives `ex:greeting` from
/// the full name, `ex:Nickname` derives `ex:nickname` and no rule set holds it. The
/// shape requires a full name and a greeting and forbids a nickname, so a validation
/// conforms exactly when the first two rules ran and the third did not.
fn rule_set_graph(declarations: &str) -> String {
    rules_graph(&format!(
        "{declarations} .\n\
         ex:Names a sh:RuleSet ; sh:hasRule ex:FullName .\n\
         ex:Greetings a sh:RuleSet ; sh:hasRule ex:Greeting .\n\
         ex:Both a sh:RuleSet ; sh:includesRuleSet ex:Names, ex:Greetings"
    ))
}

fn rules_graph(declarations: &str) -> String {
    format!(
        r#"
        {declarations} .
        ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
          sh:rule ex:FullName, ex:Greeting, ex:Nickname ;
          sh:property [ sh:path ex:fullName ; sh:minCount 1 ] ;
          sh:property [ sh:path ex:greeting ; sh:minCount 1 ] ;
          sh:property [ sh:path ex:nickname ; sh:maxCount 0 ] .
        ex:FullName a sh:SPARQLRule ; sh:construct
          "CONSTRUCT {{ $this ex:fullName ?n }} WHERE {{ $this ex:first ?f ; ex:last ?l BIND(CONCAT(?f, ' ', ?l) AS ?n) }}" .
        ex:Greeting a sh:SPARQLRule ; sh:construct
          "CONSTRUCT {{ $this ex:greeting ?g }} WHERE {{ $this ex:fullName ?n BIND(CONCAT('Hello ', ?n) AS ?g) }}" .
        ex:Nickname a sh:SPARQLRule ; sh:construct
          "CONSTRUCT {{ $this ex:nickname ?f }} WHERE {{ $this ex:first ?f }}" ."#
    )
}

fn encode_entailment_product(prepared: &engine::PreparedShapes) -> Vec<u8> {
    prepared
        .to_product(
            &ShapesProfile::CORE,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .unwrap()
}

fn entailment_data() -> Arc<RdfDataset> {
    parse_turtle_to_dataset(
        &format!(r#"{PREFIXES} ex:Alice a ex:Person ; ex:first "Alice" ; ex:last "Smith" ."#),
        None,
    )
    .unwrap()
}

fn validate_entailment(
    prepared: &engine::PreparedShapes,
    data: &Arc<RdfDataset>,
) -> Result<bool, CompleteValidationError> {
    prepared
        .bind_shared_dataset(Arc::clone(data))?
        .validate()
        .map(|report| report.conforms)
}

const ALIAS_PROFILES: [ShaclProfile; 4] = [
    ShaclProfile::REC_20170720,
    ShaclProfile::WD_20260918,
    ShaclProfile::ED_20261016,
    ShaclProfile::LEGACY,
];

fn entailment_report(
    prepared: &engine::PreparedShapes,
    data: &Arc<RdfDataset>,
) -> Result<String, CompleteValidationError> {
    Ok(prepared
        .bind_shared_dataset(Arc::clone(data))?
        .validate()?
        .to_ntriples()?)
}

/// Preserve a typed refusal across both the complete and convenience doors.
fn entailment_preparation_refusal(error: &CompleteValidationError) -> Option<&PreparationRefusal> {
    match error {
        CompleteValidationError::Shapes(ShapesError::Preparation(refusal)) => Some(refusal),
        CompleteValidationError::Preparation(error) => error.preparation_refusal(),
        _ => None,
    }
}

fn alias_rebuild_refusal(error: &CompleteValidationError, requested: ShaclProfile) -> bool {
    if let CompleteValidationError::Preparation(product) = error
        && product.dimension() != ProductDimension::Profile
    {
        return false;
    }
    matches!(
        entailment_preparation_refusal(error),
        Some(PreparationRefusal::IncompatibleEntailmentSelection { subject, regime, profile })
            if *profile == requested
                && subject.as_ref() == &iri("G")
                && matches!(regime.as_ref(), Term::NamedNode(iri)
                    if iri.as_str() == purrdf_shapes::model::sh::RULES)
    ) && error
        .to_string()
        .contains("Rebuild from the retained shapes graph")
}

fn agrees_with_fresh_entailment(
    actual: &Result<String, CompleteValidationError>,
    fresh: &Result<String, &PreparationRefusal>,
    requested: ShaclProfile,
    differs: bool,
) -> bool {
    if differs {
        return actual
            .as_ref()
            .is_err_and(|error| alias_rebuild_refusal(error, requested));
    }
    match (actual, fresh) {
        (Ok(actual), Ok(fresh)) => actual == fresh,
        (Err(actual), Err(fresh)) => entailment_preparation_refusal(actual) == Some(*fresh),
        _ => false,
    }
}

fn refuses_entailment_at_admission(
    result: &Result<engine::PreparedShapes, CompleteValidationError>,
    fresh: &Result<String, &PreparationRefusal>,
    requested: ShaclProfile,
) -> bool {
    result.as_ref().is_err_and(|error| match fresh {
        Err(expected) => entailment_preparation_refusal(error) == Some(*expected),
        Ok(_) => alias_rebuild_refusal(error, requested),
    })
}

fn assert_entailment_alias_matrix(declarations: &str, conforms: [Option<bool>; 4]) {
    let graph = rule_set_graph(declarations);
    assert_entailment_matrix(
        &format!("{graph}\nsh:Rules a sh:RuleSet ; sh:includesRuleSet ex:Both ."),
        conforms,
    );
}

fn assert_entailment_matrix(graph: &str, conforms: [Option<bool>; 4]) {
    let text = format!("{PREFIXES}\n{graph}");
    let imports = ShapesImports::new();
    let data = entailment_data();
    let direct_data = engine::project_dataset(data.as_ref()).unwrap();
    let direct_data = ShaclData::new(Arc::clone(&direct_data), direct_data, None);
    let host = HostBindings::empty();
    let options = |profile| engine::ValidationOptions::default().with_profile(profile);
    let fresh = ALIAS_PROFILES.map(|profile| {
        engine::parse_shapes_with_options(&text, None, None, None, &imports, &options(profile))
            .map(|shapes| engine::PreparedShapes::new(Arc::new(shapes)))
    });
    let mut failures = Vec::new();
    for (from, original) in fresh.iter().enumerate() {
        let authored = ALIAS_PROFILES[from];
        let expected = conforms[from];
        let original = match original {
            Ok(original) => {
                assert_eq!(
                    Some(validate_entailment(original, &data).unwrap()),
                    expected
                );
                original
            }
            Err(error) => {
                assert_eq!(expected, None);
                assert!(
                    matches!(
                        entailment_preparation_refusal(error),
                        Some(PreparationRefusal::UnsupportedEntailment { profile, .. }) if *profile == authored
                    ),
                    "{authored}: {error}"
                );
                continue;
            }
        };
        let bytes = encode_entailment_product(original);
        let product = || ShapesProduct::open(&bytes).unwrap();
        for (to, target) in fresh.iter().enumerate() {
            let requested = ALIAS_PROFILES[to];
            let rebuilt =
                product().rebuild_with_options(&ShapesProfile::CORE, &host, &options(requested));
            let expected = target
                .as_ref()
                .map(|prepared| entailment_report(prepared, &data).unwrap())
                .map_err(|error| entailment_preparation_refusal(error).unwrap());
            let rebuilt_report = rebuilt.and_then(|p| entailment_report(&p, &data));
            if !agrees_with_fresh_entailment(&rebuilt_report, &expected, requested, false) {
                failures.push(format!(
                    "{authored} -> {requested} rebuild: {rebuilt_report:?}"
                ));
            }
            let rebound = original.clone().with_validation_options(options(requested));
            let admitted =
                product().admit_with_options(&ShapesProfile::CORE, &host, &options(requested));
            let opaque = (requested == ShaclProfile::LEGACY).then(|| {
                product()
                    .admit(&ShapesProfile::CORE, &host)
                    .map_err(Into::into)
            });
            let differs = expected.is_ok() && conforms[from] != conforms[to];
            if differs || expected.is_err() {
                for (route, result) in std::iter::once(("product", &admitted))
                    .chain(opaque.as_ref().map(|result| ("opaque", result)))
                {
                    if !refuses_entailment_at_admission(result, &expected, requested) {
                        failures.push(format!(
                            "{authored} -> {requested} {route} did not refuse at admission: {result:?}"
                        ));
                    }
                }
            }
            let rebind = entailment_report(&rebound, &data);
            let mut routes = vec![
                ("rebind", rebind),
                (
                    "product",
                    admitted.and_then(|p| entailment_report(&p, &data)),
                ),
            ];
            if let Some(opaque) = opaque {
                routes.push(("opaque", opaque.and_then(|p| entailment_report(&p, &data))));
                routes.push((
                    "direct Legacy validation",
                    engine::validate_with(&direct_data, rebound.shapes())
                        .and_then(|report| report.to_ntriples())
                        .map_err(Into::into),
                ));
            }
            for (route, result) in routes {
                if !agrees_with_fresh_entailment(&result, &expected, requested, differs) {
                    failures.push(format!("{authored} -> {requested} {route}: {result:?}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn named_rules_alias_never_changes_the_retained_entailment_selection() {
    assert_entailment_alias_matrix(
        "ex:G sh:entailment sh:Rules",
        [None, None, Some(true), Some(false)],
    );
}

#[test]
fn independently_selected_all_rules_ignore_the_named_rules_alias() {
    assert_entailment_alias_matrix(
        "ex:G sh:entailment sh:Rules, sh:RulesEntailment",
        [None, None, Some(false), Some(false)],
    );
    assert_entailment_alias_matrix(
        "ex:G sh:entailment sh:RulesEntailment",
        [None, Some(false), Some(false), Some(false)],
    );
    assert_entailment_matrix(
        &rules_graph("ex:G rdfs:label \"no regime\""),
        [Some(false); 4],
    );
}

fn assert_entailment_refusal(
    error: CompleteValidationError,
    subject: Option<&Term>,
    regime: &Term,
    profile: ShaclProfile,
    named_rule_set: bool,
) {
    let CompleteValidationError::Shapes(ShapesError::Preparation(
        PreparationRefusal::UnsupportedEntailment {
            subject: actual_subject,
            regime: actual_regime,
            profile: actual_profile,
            named_rule_set: actual_named_rule_set,
        },
    )) = error
    else {
        panic!("expected a typed entailment refusal, got {error:?}");
    };
    assert_eq!(actual_subject.as_deref(), subject);
    assert_eq!(actual_regime.as_ref(), regime);
    assert_eq!(actual_profile, profile);
    assert_eq!(actual_named_rule_set, named_rule_set);
}

/// Source replay rejects unsupported authored regimes, including a legacy alias
/// in the retained import closure. A modern law can read the same IRI as a named
/// set if it is declared as one, but that does not authorize a memo carrying the
/// legacy all-rules operation to run it.
#[test]
fn authored_entailment_retains_its_term_and_subject_across_retargeting() {
    const IMPORT_ROOT: &str = "@prefix owl: <http://www.w3.org/2002/07/owl#> . \
                               <http://example.org/root> a owl:Ontology ; \
                               owl:imports <http://example.org/imported> .";
    let data = entailment_data();
    let host = HostBindings::empty();
    let options = |profile| engine::ValidationOptions::default().with_profile(profile);
    let alias = Term::NamedNode(NamedNode::from(purrdf_shapes::model::sh::RULES));
    for (declaration, regime, authored, requested, named_rule_set, extra) in [
        (
            "ex:Both",
            iri("Both"),
            ShaclProfile::ED_20261126,
            &[ShaclProfile::REC_20170720, ShaclProfile::WD_20260918][..],
            true,
            "",
        ),
        (
            "sh:Rules",
            alias.clone(),
            ShaclProfile::LEGACY,
            &[ShaclProfile::WD_20260918, ShaclProfile::ED_20261126],
            false,
            "",
        ),
        (
            "sh:Rules",
            alias,
            ShaclProfile::LEGACY,
            &[ShaclProfile::ED_20261126],
            false,
            "sh:Rules a sh:RuleSet ; sh:includesRuleSet ex:Both .",
        ),
    ] {
        let graph = rule_set_graph(&format!("ex:G sh:entailment {declaration}"));
        let graph = format!("{PREFIXES}\n{graph}\n{extra}");
        let mut imports = ShapesImports::new();
        let root = if named_rule_set {
            graph.as_str()
        } else {
            imports
                .insert_turtle("http://example.org/imported", &graph)
                .unwrap();
            IMPORT_ROOT
        };
        let parse = |law| {
            engine::parse_shapes_with_options(root, None, None, None, &imports, &options(law))
                .map(|shapes| engine::PreparedShapes::new(Arc::new(shapes)))
        };
        let prepared = parse(authored).unwrap();
        let bytes = encode_entailment_product(&prepared);
        let open = || ShapesProduct::open(&bytes).unwrap();
        assert_eq!(
            validate_entailment(&prepared, &data).unwrap(),
            named_rule_set
        );
        for &law in requested {
            let refusal = |error| {
                if extra.is_empty() {
                    assert_entailment_refusal(error, Some(&iri("G")), &regime, law, named_rule_set);
                } else {
                    assert!(alias_rebuild_refusal(&error, law), "{error}");
                }
            };
            let rebound = prepared.clone().with_validation_options(options(law));
            refusal(
                rebound
                    .bind_shared_dataset(Arc::clone(&data))
                    .unwrap_err()
                    .into(),
            );
            refusal(
                open()
                    .admit_with_options(&ShapesProfile::CORE, &host, &options(law))
                    .unwrap_err(),
            );

            let source = parse(law);
            let rebuilt = open().rebuild_with_options(&ShapesProfile::CORE, &host, &options(law));
            if extra.is_empty() {
                refusal(source.unwrap_err());
                refusal(rebuilt.unwrap_err());
            } else {
                assert!(validate_entailment(&source.unwrap(), &data).unwrap());
                assert!(validate_entailment(&rebuilt.unwrap(), &data).unwrap());
            }
        }
    }
}

/// Without an RDF `sh:entailment` triple, admission still checks the effective
/// RuleGraph. A rebuild starts from RDF and therefore has no such regime.
#[test]
fn programmatic_entailment_is_admitted_before_binding_or_restoring() {
    let data = entailment_data();
    let host = HostBindings::empty();
    let options = |profile| engine::ValidationOptions::default().with_profile(profile);
    let supported = ShaclProfile::ED_20261126;
    let mut shapes = engine::parse_shapes_with_options(
        &format!("{PREFIXES}\n{}", rules_graph("ex:G rdfs:label \"none\"")),
        None,
        None,
        None,
        &ShapesImports::new(),
        &options(supported),
    )
    .unwrap();
    let both = NamedNode::from(format!("{EX}Both").as_str());
    shapes.rules.rule_sets.push(RuleSetDeclaration {
        id: both.clone(),
        rules: vec![iri("FullName"), iri("Greeting")],
        includes: Vec::new(),
        processors: Vec::new(),
    });
    shapes.rules.entailment_rule_sets.push(both.clone());
    let prepared = engine::PreparedShapes::new(Arc::new(shapes));
    let bytes = encode_entailment_product(&prepared);
    let open = || ShapesProduct::open(&bytes).unwrap();
    let admitted = open()
        .admit_with_options(&ShapesProfile::CORE, &host, &options(supported))
        .unwrap();
    assert!(validate_entailment(&prepared, &data).unwrap());
    assert!(validate_entailment(&admitted, &data).unwrap());

    let regime = Term::NamedNode(both);
    for law in [ShaclProfile::REC_20170720, ShaclProfile::WD_20260918] {
        let rebound = prepared.clone().with_validation_options(options(law));
        for err in [
            rebound
                .bind_shared_dataset(Arc::clone(&data))
                .unwrap_err()
                .into(),
            open()
                .admit_with_options(&ShapesProfile::CORE, &host, &options(law))
                .unwrap_err(),
        ] {
            assert_entailment_refusal(err, None, &regime, law, true);
        }
        let rebuilt = open()
            .rebuild_with_options(&ShapesProfile::CORE, &host, &options(law))
            .unwrap();
        let report = rebuilt
            .bind_shared_dataset(Arc::clone(&data))
            .unwrap()
            .validate()
            .unwrap();
        assert!(!report.conforms);
        assert_eq!(report.results.len(), 2);
        for path in [iri("fullName"), iri("greeting")] {
            assert!(
                report
                    .results
                    .iter()
                    .any(|result| result.result_path.as_ref() == Some(&path)),
                "rebuild without a source entailment declaration must report missing {path}"
            );
        }
    }
}

/// What validating `ex:Alice` yields under the given `sh:entailment` declaration, over
/// [`rule_set_graph`]: the conformance, or the load or validation failure.
fn conforms_under(declarations: &str) -> Result<bool, String> {
    let shapes = shapes(&rule_set_graph(declarations))?;
    let alice = r#"ex:Alice a ex:Person ; ex:first "Alice" ; ex:last "Smith" ."#;
    engine::validate_with(&data(alice), &shapes)
        .map(|report| report.conforms)
        .map_err(|error| error.to_string())
}

/// SHACL 1.2 Inference Rules (editor's draft), "Entailment using Rule Sets": a rule set named by
/// `sh:entailment` runs before validation, and "only the rules of that rule set are
/// executed". Control: with no declaration nothing runs and the full-name requirement
/// fails.
#[test]
fn a_rule_set_entailment_runs_only_that_sets_rules_before_validation() {
    let ns = "<http://example.org/shapes> sh:entailment";
    assert!(!conforms_under("<http://example.org/shapes> rdfs:label \"none\"").unwrap());
    // `ex:Names` derives the full name but no greeting, so the greeting requirement
    // fails: the rule set's rules ran, the others did not.
    let only_names = shapes(&rule_set_graph(&format!("{ns} ex:Names")));
    let only_names = only_names.expect("a declared rule set is a supported regime");
    let alice = r#"ex:Alice a ex:Person ; ex:first "Alice" ; ex:last "Smith" ."#;
    let report = engine::validate_with(&data(alice), &only_names).expect("validates");
    assert!(!report.conforms);
    let greeting = Term::NamedNode(NamedNode::from(format!("{EX}greeting").as_str()));
    assert_eq!(report.results.len(), 1, "{:?}", report.results);
    assert_eq!(report.results[0].result_path, Some(greeting));
}

/// "Only the rules of that rule set are executed, including those of the rule sets that
/// it includes via sh:includesRuleSet": `ex:Both` holds no rule itself, and the
/// nickname rule it does not reach stays unexecuted, so `sh:maxCount 0` holds.
#[test]
fn a_rule_set_entailment_runs_the_included_rule_sets() {
    assert!(conforms_under("<http://example.org/shapes> sh:entailment ex:Both").unwrap());
}

/// "If the shapes graph has more than one such value for sh:entailment […] then the
/// rules of all of them are executed together as a single rule set": the greeting rule
/// reads the full name the other set derives. Neighbours: each set alone leaves a
/// requirement unmet.
#[test]
fn several_rule_set_entailments_execute_together_as_one_rule_set() {
    let both = "<http://example.org/shapes> sh:entailment ex:Names, ex:Greetings";
    assert!(conforms_under(both).unwrap());
    let greetings_alone = "<http://example.org/shapes> sh:entailment ex:Greetings";
    assert!(!conforms_under(greetings_alone).unwrap());
}

/// A shapes graph with `sh:RulesEntailment` and a rule set executes "all rules of the
/// shapes graph": the set narrows nothing, so the nickname rule runs and its
/// `sh:maxCount 0` fails. Neighbour: the rule set alone conforms.
#[test]
fn rules_entailment_beside_a_rule_set_executes_every_rule() {
    let with_all = "<http://example.org/shapes> sh:entailment sh:RulesEntailment, ex:Both";
    assert!(!conforms_under(with_all).unwrap());
    assert!(conforms_under("<http://example.org/shapes> sh:entailment ex:Both").unwrap());
}

/// Rule sets as `sh:entailment` values are first defined by the editor's draft
/// (`shacl-ed-2026-10-16`, "Entailment using Rule Sets"). The working draft defines one
/// entailment regime, the IRI `sh:RulesEntailment`, so a processor "that do[es] not
/// support" a rule set as a regime "MUST signal a failure"; the 2017 Recommendation
/// defines no rules entailment at all. Each of those two laws refuses the rule set at
/// load; the neighbours are `sh:RulesEntailment` (runs under the SHACL 1.2 laws) and the
/// same rule set declared but not named by `sh:entailment` (loads under every law).
/// The editor's draft and the compatibility law validate it.
#[test]
fn a_rule_set_as_an_entailment_value_is_read_by_the_editors_draft_alone() {
    use purrdf_shapes::engine::{ValidationOptions, validate_graphs_with_options};

    let graph = |declaration: &str| format!("{PREFIXES}\n{}", rule_set_graph(declaration));
    let alice = "<http://example.org/ns#Alice> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/ns#Person> .\n\
                 <http://example.org/ns#Alice> <http://example.org/ns#first> \"Alice\" .\n\
                 <http://example.org/ns#Alice> <http://example.org/ns#last> \"Smith\" .\n";
    let conforms = |law: ShaclProfile, declaration: &str| {
        validate_graphs_with_options(
            alice,
            &graph(declaration),
            None,
            &ValidationOptions::default().with_profile(law),
            &ShapesImports::new(),
        )
        .map(|report| report.conforms)
        .map_err(|error| error.to_string())
    };
    let rule_set = "<http://example.org/shapes> sh:entailment ex:Both";
    for law in [ShaclProfile::ED_20261016, ShaclProfile::LEGACY] {
        assert_eq!(conforms(law, rule_set), Ok(true), "{law} runs the rule set");
    }
    for law in [ShaclProfile::WD_20260918, ShaclProfile::REC_20170720] {
        let error = conforms(law, rule_set).expect_err("the rule set is an unsupported regime");
        assert!(
            error.contains(&law.to_string())
                && error.contains("shacl-ed-2026-10-16")
                && error.contains("sh:RulesEntailment"),
            "{law}: {error}"
        );
    }
    // Neighbours: the same graph names no rule set as an entailment, and so loads and
    // validates (the requirements fail because nothing ran) under every law; and
    // `sh:RulesEntailment` runs every rule under the laws that define rules.
    let none = "<http://example.org/shapes> rdfs:label \"none\"";
    for law in [
        ShaclProfile::REC_20170720,
        ShaclProfile::WD_20260918,
        ShaclProfile::ED_20261016,
    ] {
        assert_eq!(conforms(law, none), Ok(false), "{law}: no entailment runs");
    }
    for law in [ShaclProfile::WD_20260918, ShaclProfile::ED_20261016] {
        assert_eq!(
            conforms(
                law,
                "<http://example.org/shapes> sh:entailment sh:RulesEntailment"
            ),
            Ok(false),
            "{law}: every rule runs, so the nickname rule violates sh:maxCount 0"
        );
    }
}

/// SHACL 1.2 Core and Inference Rules: a processor that does not support an
/// `sh:entailment` value MUST signal a failure. An IRI that is not a SHACL instance of
/// `sh:RuleSet`, and a blank node, are such values; the neighbouring declared rule set
/// is accepted, also beside an unsupported value that still fails.
#[test]
fn an_undefined_entailment_regime_still_signals_a_failure() {
    let err = conforms_under("<http://example.org/shapes> sh:entailment ex:Undefined")
        .expect_err("an undefined regime is a failure");
    assert!(
        err.contains("ex:Undefined") || err.contains("Undefined"),
        "{err}"
    );
    conforms_under("<http://example.org/shapes> sh:entailment [ sh:hasRule ex:FullName ]")
        .expect_err("a blank node is not an IRI of a supported regime");
    conforms_under(
        "<http://example.org/shapes> sh:entailment ex:Names, <http://www.w3.org/ns/entailment/RDFS>",
    )
    .expect_err("one unsupported value fails the whole declaration");
    conforms_under("<http://example.org/shapes> sh:entailment ex:Names")
        .expect("the declared neighbour loads");
}

/// SHACL 1.2 Inference Rules: "Rule sets can use the property sh:includesRuleSet to
/// (transitively) include other rule sets", and `sh:includesRuleSet` has
/// `rdfs:range sh:RuleSet`. An include of an IRI that is not a declared rule set is a
/// failure of the shapes graph itself, found at load whichever regimes it names: with
/// no entailment, with an unrelated rule set, and beside `sh:RulesEntailment` (which
/// executes the default rule set and never walks includes). Neighbours: an include of a
/// declared set loads; an include of an IRI that only carries `sh:hasRule` (typed
/// nothing) is refused like a missing one.
#[test]
fn an_undeclared_rule_set_include_is_refused_at_load_under_every_regime() {
    let dangling =
        "ex:Broken a sh:RuleSet ; sh:hasRule ex:FullName ; sh:includesRuleSet ex:Missing";
    for entailment in [
        "<http://example.org/shapes> rdfs:label \"none\"",
        "<http://example.org/shapes> sh:entailment ex:Names",
        "<http://example.org/shapes> sh:entailment sh:RulesEntailment",
        "<http://example.org/shapes> sh:entailment sh:RulesEntailment, ex:Names",
        "<http://example.org/shapes> sh:entailment ex:Broken",
    ] {
        let error = conforms_under(&format!("{entailment} . {dangling}"))
            .expect_err("an undeclared include is refused at load");
        assert!(
            error.contains("Missing") && error.contains("not a declared rule set"),
            "{entailment}: {error}"
        );
    }
    let declared = "ex:Fine a sh:RuleSet ; sh:includesRuleSet ex:Names";
    for entailment in [
        "<http://example.org/shapes> sh:entailment sh:RulesEntailment",
        "<http://example.org/shapes> sh:entailment ex:Fine",
    ] {
        conforms_under(&format!("{entailment} . {declared}"))
            .unwrap_or_else(|error| panic!("{entailment}: a declared include loads: {error}"));
    }
    let untyped =
        "ex:Plain sh:hasRule ex:Greeting . ex:Fine a sh:RuleSet ; sh:includesRuleSet ex:Plain";
    let error = conforms_under(&format!(
        "<http://example.org/shapes> sh:entailment sh:RulesEntailment . {untyped}"
    ))
    .expect_err("an untyped IRI is not a declared rule set");
    assert!(error.contains("Plain"), "{error}");
}

/// Include cycles are allowed: the include relation is transitive, so the closure is a
/// set and a cycle is a set that reaches itself. The cyclic pair executes the rules of
/// both members from either entry (the greeting reads the name the other derives).
/// Neighbour: the acyclic set naming only one of them leaves the greeting unmet.
#[test]
fn rule_set_include_cycles_resolve_to_their_closure() {
    let cycle = "ex:A a sh:RuleSet ; sh:hasRule ex:FullName ; sh:includesRuleSet ex:B .
                 ex:B a sh:RuleSet ; sh:hasRule ex:Greeting ; sh:includesRuleSet ex:A";
    for entry in ["ex:A", "ex:B"] {
        assert_eq!(
            conforms_under(&format!(
                "<http://example.org/shapes> sh:entailment {entry} . {cycle}"
            )),
            Ok(true),
            "{entry}"
        );
    }
    assert_eq!(
        conforms_under("<http://example.org/shapes> sh:entailment ex:Names"),
        Ok(false),
        "the acyclic neighbour reaches only its own rule"
    );
}

/// One definition of "rule set": a SHACL instance of `sh:RuleSet`. `sh:hasRule` has
/// `rdfs:domain sh:RuleSet`, but SHACL does no RDFS inference, so an untyped subject of
/// `sh:hasRule` is not a rule set to either reader: it is not an `sh:entailment` value
/// and not a rule set the rules engine can be asked for. Neighbour: the typed twin is
/// both. The untyped subject still loads (its member is a global rule).
#[test]
fn an_untyped_subject_of_has_rule_is_not_a_rule_set_to_either_reader() {
    let untyped = "ex:Plain sh:hasRule ex:FullName";
    conforms_under(&format!(
        "<http://example.org/shapes> rdfs:label \"none\" . {untyped}"
    ))
    .expect("an untyped subject of sh:hasRule loads");
    let error = conforms_under(&format!(
        "<http://example.org/shapes> sh:entailment ex:Plain . {untyped}"
    ))
    .expect_err("an untyped subject is not a supported regime");
    assert!(error.contains("sh:RuleSet"), "{error}");
    let loaded = shapes(&rule_set_graph(&format!(
        "<http://example.org/shapes> rdfs:label \"none\" . {untyped}"
    )))
    .expect("loads");
    let options = |name: &str| {
        RuleOptions::default().with_rule_set(NamedNode::from(format!("{EX}{name}").as_str()))
    };
    let alice = data(r#"ex:Alice a ex:Person ; ex:first "Alice" ; ex:last "Smith" ."#);
    let error = infer(&alice, &loaded, &options("Plain"))
        .expect_err("the rules engine does not know the untyped subject as a rule set")
        .to_string();
    assert!(error.contains("not declared"), "{error}");
    infer(&alice, &loaded, &options("Names")).expect("the typed neighbour is a rule set");
}

/// Rule nodes are checked against the census: an unknown SHACL term, and a known one
/// that belongs on a shape, are refused on a rule; a non-validating term is not.
#[test]
fn rule_nodes_are_checked_against_the_census() {
    let rule = |extra: &str| {
        shapes(&format!(
            "ex:S a sh:NodeShape ; sh:targetClass ex:Person ;
               sh:rule [ a sh:TripleRule ; {extra} sh:predicate ex:p ; sh:object ex:o ] ."
        ))
    };
    let unknown = rule("sh:predicat ex:q ;").expect_err("a misspelled term is refused");
    assert!(unknown.contains("not a term of SHACL 1.2"), "{unknown}");
    let misplaced = rule("sh:minCount 1 ;").expect_err("a shape parameter is refused on a rule");
    assert!(misplaced.contains("minCount"), "{misplaced}");
    rule("sh:targetNode ex:x ;").expect_err("a rule node carrying a target is refused");
    rule(r#"sh:name "documented" ;"#).expect("a non-validating term loads");
}

/// A condition that is a SHACL instance of both `sh:NodeShape` and `rdfs:Class` brings
/// its non-deactivated such superclasses: the focus must conform to the superclass's
/// constraint too. The control, whose superclass is deactivated, infers for both.
#[test]
fn a_class_condition_brings_its_superclasses() {
    let body = |deactivated: bool| {
        format!(
            "ex:Base a sh:ShapeClass ; sh:deactivated {deactivated} ;
               sh:property [ sh:path ex:id ; sh:minCount 1 ] .
             ex:Sub a sh:ShapeClass ; rdfs:subClassOf ex:Base .
             ex:R a sh:NodeShape ; sh:targetClass ex:Thing ;
               sh:rule [ a sh:TripleRule ; sh:condition ex:Sub ;
                         sh:predicate ex:ok ; sh:object true ] ."
        )
    };
    let data_ttl = "ex:a a ex:Thing ; ex:id 1 . ex:b a ex:Thing .";
    let strict = run(data_ttl, &body(false), &RuleOptions::default()).expect("runs");
    assert_eq!(
        strict.len(),
        1,
        "only ex:a conforms to the superclass: {strict:?}"
    );
    let lax = run(data_ttl, &body(true), &RuleOptions::default()).expect("runs");
    assert_eq!(lax.len(), 2, "{lax:?}");
}

// ── Termination ─────────────────────────────────────────────────────────────────

/// A counter stepping `ex:n` from 0 to `bound`: one term-generating round per step.
fn counter(bound: u32) -> String {
    format!(
        r#"ex:count a sh:SPARQLRule ; sh:construct
             "CONSTRUCT {{ ?s ex:n ?m }} WHERE {{ ?s ex:n ?n FILTER (?n < {bound}) BIND (?n + 1 AS ?m) }}" ."#
    )
}

/// A countdown stepping `ex:n` down to 0 from the value in the data. `optional` adds an
/// `OPTIONAL` that matches nothing, which keeps the rule a PRODUCER — run over the whole
/// evaluation graph each iteration — rather than its semi-naive element reading.
fn countdown(optional: bool) -> String {
    let optional = if optional {
        "OPTIONAL { ?s ex:never ?z } "
    } else {
        ""
    };
    format!(
        r#"ex:count a sh:SPARQLRule ; sh:construct
             "CONSTRUCT {{ ?s ex:n ?m }} WHERE {{ ?s ex:n ?n {optional}FILTER (?n > 0) BIND (?n - 1 AS ?m) }}" ."#
    )
}

/// A countdown from 300, and one from 10,000, complete under the DEFAULT limits with
/// every step — deep, terminating rule sets are not refused. The 300 countdown reaches
/// the same inference graph as its producer twin, which the engine runs by executing
/// the CONSTRUCT over the whole graph each iteration.
#[test]
fn deep_countdowns_complete_under_the_default_limits() {
    let short = run(
        "ex:a ex:n 300 .",
        &countdown(false),
        &RuleOptions::default(),
    )
    .expect("300 steps terminate under the default limits");
    assert_eq!(short.len(), 300, "ex:n 299 down to 0");
    assert!(has(&short, "a", "n", &int(0)));
    assert!(
        !has(&short, "a", "n", &int(-1)),
        "and no step past the FILTER"
    );
    let producer = run("ex:a ex:n 300 .", &countdown(true), &RuleOptions::default())
        .expect("the producer twin terminates too");
    assert_eq!(short, producer, "one inference graph, either way");

    let long = run(
        "ex:a ex:n 10000 .",
        &countdown(false),
        &RuleOptions::default(),
    )
    .expect("10,000 steps terminate under the default limits");
    assert_eq!(long.len(), 10_000, "ex:n 9999 down to 0");
    assert!(has(&long, "a", "n", &int(0)));
    assert!(has(&long, "a", "n", &int(5000)));
}

/// Rules read as elements infer exactly what their producer twins do — a join, a
/// recursive closure, a filter, a computed literal feeding a later iteration, a
/// language-tagged and a typed constant — the twin kept a producer by an `OPTIONAL`
/// that matches nothing.
#[test]
fn element_readings_infer_what_their_producers_do() {
    let rules = |optional: &str| {
        format!(
            r#"ex:grand a sh:SPARQLRule ; sh:construct
                 "CONSTRUCT {{ ?x ex:ancestor ?z }} WHERE {{ ?x ex:parent ?y . ?y ex:parent ?z {optional}}}" .
               ex:closure a sh:SPARQLRule ; sh:construct
                 "CONSTRUCT {{ ?x ex:ancestor ?z }} WHERE {{ ?x ex:ancestor ?y . ?y ex:ancestor ?z {optional}}}" .
               ex:adult a sh:SPARQLRule ; sh:construct
                 "CONSTRUCT {{ ?x a ex:Adult ; ex:label 'adult'@en }} WHERE {{ ?x ex:age ?a {optional}FILTER (?a >= 18) }}" .
               ex:next a sh:SPARQLRule ; sh:construct
                 "CONSTRUCT {{ ?x ex:age ?b }} WHERE {{ ?x ex:age ?a {optional}FILTER (?a < 20) BIND (?a + 1 AS ?b) }}" ."#
        )
    };
    let data_ttl = "ex:a ex:parent ex:b . ex:b ex:parent ex:c . ex:c ex:parent ex:d .
        ex:a ex:age 16 . ex:b ex:age \"7\"^^<http://www.w3.org/2001/XMLSchema#integer> .";
    let elements = run(data_ttl, &rules(""), &RuleOptions::default()).expect("runs");
    let producers = run(
        data_ttl,
        &rules("OPTIONAL { ?x ex:never ?z } "),
        &RuleOptions::default(),
    )
    .expect("runs");
    assert_eq!(elements, producers);
    assert!(has(&elements, "a", "ancestor", &iri("c")));
    assert!(
        elements
            .iter()
            .any(|(s, _, o)| s.ends_with("#a>") && o.ends_with("#Adult>")),
        "the counter's later steps reach the adult rule: {elements:?}"
    );
    assert!(has(&elements, "a", "age", &int(20)));
    assert!(!has(&elements, "a", "age", &int(21)));
}

/// OPTIONAL keeps this real SHACL CONSTRUCT on the opaque Producer path. All
/// returned rows, including fresh template blanks, must reach the shared join
/// and commit instead of collapsing to a single existential witness.
#[test]
fn opaque_shacl_producers_preserve_multirow_fresh_templates() {
    let inferred = run(
        "ex:a ex:p 1 . ex:b ex:p 2 .",
        r#"ex:producer a sh:SPARQLRule ; sh:runOnce true ; sh:construct
            "CONSTRUCT { _:note ex:of ?s ; ex:value ?o } WHERE { ?s ex:p ?o OPTIONAL { ?s ex:absent ?unused } }" ."#,
        &RuleOptions::default(),
    ).expect("opaque producer evaluates");
    assert_eq!(inferred.len(), 4, "{inferred:?}");
    let notes: std::collections::BTreeSet<_> = inferred.iter().map(|(s, _, _)| s).collect();
    assert_eq!(notes.len(), 2, "one fresh note per producer solution");
    for note in notes {
        let rows: Vec<_> = inferred.iter().filter(|(s, _, _)| s == note).collect();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|(_, p, _)| *p == iri("of").to_string()));
        assert!(rows.iter().any(|(_, p, _)| *p == iri("value").to_string()));
    }
}

/// A counter with no bound infers one new term per iteration forever: it is refused at
/// the DEFAULT round limit, naming the limit, the numbers, the rule and the knob — and
/// never called divergent, which no limit proves. Its bounded neighbour terminates.
#[test]
fn an_unbounded_counter_is_refused_at_the_round_limit() {
    let unbounded = r#"ex:count a sh:SPARQLRule ; sh:construct
             "CONSTRUCT { ?s ex:n ?m } WHERE { ?s ex:n ?n BIND (?n + 1 AS ?m) }" ."#;
    let err = run("ex:a ex:n 0 .", unbounded, &RuleOptions::default()).expect_err("never stops");
    assert!(
        err.starts_with(
            "SHACL rules did not complete: the rules exceeded the term-generating round \
             limit: 16385 rounds inferred a term the evaluation graph did not hold, past the \
             limit of 16384 (the default); rule <http://example.org/ns#count> inferred a new \
             term in the last iteration"
        ),
        "{err}"
    );
    assert!(
        err.ends_with("raise the limit with RuleOptions::with_max_term_generating_rounds"),
        "{err}"
    );
    assert!(!err.contains("diverge"), "{err}");
    let bounded = run("ex:a ex:n 0 .", &counter(1000), &RuleOptions::default())
        .expect("the bounded neighbour terminates");
    assert_eq!(bounded.len(), 1000);
}

/// Two rules each extending every string by one letter double the strings every
/// iteration: the run is refused at the DEFAULT generated-term budget within a few
/// iterations, naming the budget, the numbers and both rules. The same rules bounded to
/// strings of eight letters (510 strings) complete under the default.
#[test]
fn an_exponential_rule_set_is_refused_at_the_generated_term_budget() {
    let rules = |filter: &str| {
        format!(
            r#"ex:a a sh:SPARQLRule ; sh:construct
                 "CONSTRUCT {{ ?s ex:name ?m }} WHERE {{ ?s ex:name ?n {filter} BIND (CONCAT(?n, 'a') AS ?m) }}" .
               ex:b a sh:SPARQLRule ; sh:construct
                 "CONSTRUCT {{ ?s ex:name ?m }} WHERE {{ ?s ex:name ?n {filter} BIND (CONCAT(?n, 'b') AS ?m) }}" ."#
        )
    };
    let err = run(r#"ex:s ex:name "" ."#, &rules(""), &RuleOptions::default())
        .expect_err("the strings double every iteration");
    assert!(
        err.starts_with(
            "SHACL rules did not complete: the rules exceeded the generated-term budget: "
        ),
        "{err}"
    );
    assert!(
        err.contains("past the budget of 65536 (the default, max(65536, 4 per input term))"),
        "{err}"
    );
    assert!(
        err.contains(
            "rule <http://example.org/ns#a>, rule <http://example.org/ns#b> inferred a new term"
        ),
        "{err}"
    );
    assert!(
        err.ends_with("raise the budget with RuleOptions::with_max_generated_terms"),
        "{err}"
    );
    assert!(!err.contains("diverge"), "{err}");
    let bounded = run(
        r#"ex:s ex:name "" ."#,
        &rules("FILTER (STRLEN(?n) < 8)"),
        &RuleOptions::default(),
    )
    .expect("bounded strings terminate");
    assert_eq!(bounded.len(), 510, "every string of one to eight letters");
    let tight = RuleOptions::default().with_max_generated_terms(100);
    let err = run(
        r#"ex:s ex:name "" ."#,
        &rules("FILTER (STRLEN(?n) < 8)"),
        &tight,
    )
    .expect_err("the caller's smaller budget refuses it");
    assert!(
        err.contains("past the budget of 100 (the caller's budget)"),
        "{err}"
    );
}

/// A caller's round limit is exact: under 500 a 1000-step counter is refused naming 500
/// as the caller's, and a counter needing 400 completes; the refusal names the host's
/// own knob when the host names it.
#[test]
fn the_term_generating_round_limit_is_the_callers() {
    let data_ttl = "ex:a ex:n 0 .";
    let limited = RuleOptions::default().with_max_term_generating_rounds(500);
    let err = run(data_ttl, &counter(1000), &limited).expect_err("past the limit");
    assert!(
        err.contains("501 rounds inferred a term the evaluation graph did not hold, past the limit of 500 (the caller's limit)"),
        "{err}"
    );
    assert!(
        err.contains("raise the limit with RuleOptions::with_max_term_generating_rounds"),
        "{err}"
    );
    let short = run(data_ttl, &counter(400), &limited).expect("within the limit");
    assert_eq!(short.len(), 400, "ex:n 1 through 400");
    let named = limited.with_limit_knobs(purrdf_shapes::LimitKnobs::new(
        "--rounds", "--terms", "--facts", "--steps",
    ));
    let err = run(data_ttl, &counter(1000), &named).expect_err("past the limit");
    assert!(err.ends_with("raise the limit with --rounds"), "{err}");
}

/// A counter bounded by its DATA: the depth of every node of a 400-edge chain is one
/// more than its predecessor's — 400 term-generating rounds — and it completes under the
/// default limits with every depth.
#[test]
fn a_data_bounded_counter_completes_under_the_default() {
    const LENGTH: usize = 400;
    let mut data_ttl = String::from("ex:n0 ex:depth 0 .\n");
    for index in 0..LENGTH {
        writeln!(data_ttl, "ex:n{index} ex:next ex:n{} .", index + 1).expect("write");
    }
    let depth = r#"ex:depth a sh:SPARQLRule ; sh:construct
        "CONSTRUCT { ?y ex:depth ?e } WHERE { ?x ex:depth ?d . ?x ex:next ?y BIND (?d + 1 AS ?e) }" ."#;
    let inferred = run(&data_ttl, depth, &RuleOptions::default())
        .expect("a data-bounded counter completes under the default limits");
    assert_eq!(inferred.len(), LENGTH, "one depth per node past n0");
    assert!(has(
        &inferred,
        &format!("n{LENGTH}"),
        "depth",
        &int(i64::try_from(LENGTH).expect("fits"))
    ));
}

/// An iterating shape rule that mints a fresh blank node on every pass never terminates,
/// and every minted blank is itself an `ex:Counter`, so the counters double every
/// iteration: a caller's round limit of 8 refuses it at a few hundred counters, by name.
/// Its `sh:runOnce` neighbour fires once and terminates.
#[test]
fn an_iterating_blank_minting_rule_reports_its_limit() {
    let shapes_body = |once: &str| {
        format!(
            r#"ex:S a sh:NodeShape ; sh:targetClass ex:Counter ;
                 sh:rule [ a sh:SPARQLRule ; {once} sh:construct
                   "CONSTRUCT {{ $this ex:next _:n . _:n a ex:Counter }} WHERE {{ $this a ex:Counter }}" ] ."#
        )
    };
    let limited = RuleOptions::default().with_max_term_generating_rounds(8);
    let err =
        run("ex:c0 a ex:Counter .", &shapes_body(""), &limited).expect_err("mints every pass");
    assert!(
        err.contains("past the limit of 8 (the caller's limit)"),
        "{err}"
    );
    let once = run(
        "ex:c0 a ex:Counter .",
        &shapes_body("sh:runOnce true ;"),
        &limited,
    )
    .expect("fires once");
    assert_eq!(
        once.len(),
        2,
        "one ex:next edge and one typed blank: {once:?}"
    );
}

// ── The rule-set IR ─────────────────────────────────────────────────────────────

fn var(name: &str) -> PatternTerm {
    PatternTerm::Variable(name.to_owned())
}

fn constant(term: Term) -> PatternTerm {
    PatternTerm::Term(term)
}

fn pattern(s: PatternTerm, p: &str, o: PatternTerm) -> TriplePattern {
    TriplePattern::new(s, constant(iri(p)), o)
}

fn element_rule(id: &str, head: Vec<TriplePattern>, body: Vec<Element>) -> IrRule<'static> {
    IrRule {
        id: iri(id),
        body: IrRuleBody::Elements(ElementRule {
            draft: srl::Draft::default(),
            base_iri: None,
            head,
            body,
            data: false,
        }),
        schedule: DeclaredSchedule::default(),
        expected_predicates: Vec::new(),
    }
}

fn evaluate(rules: Vec<IrRule<'static>>, data_ttl: &str) -> Result<Vec<[Term; 3]>, String> {
    let set = RuleSet {
        rules,
        data: Vec::new(),
        scheduling: Scheduling::Stratified,
    };
    srl::evaluate(
        &set,
        &data(data_ttl),
        &Shapes::default(),
        &RuleOptions::default(),
    )
    .map(|inference| inference.inferred().to_vec())
    .map_err(String::from)
}

fn v(name: &str) -> Expression {
    Expression::Variable(Variable::new(name))
}

/// A stratifiable rule set with negation evaluates, the negated rule running after the
/// rule it reads; a set whose negation lies in a cycle is refused, and the refusal
/// names the rules of the cycle.
#[test]
fn a_stratifiable_negation_evaluates_and_a_cycle_through_one_is_refused_by_name() {
    // safe(x) :- component(x), NOT exposed(x, ?v) ;  exposed(x, v) :- vulnerable(x, v)
    let safe = element_rule(
        "safe",
        vec![pattern(var("x"), "status", constant(iri("safe")))],
        vec![
            Element::Pattern(pattern(var("x"), "type", constant(iri("Component")))),
            Element::Negation {
                elements: vec![Element::Pattern(pattern(var("x"), "exposed", var("v")))],
                data: false,
            },
        ],
    );
    let exposed = element_rule(
        "exposed",
        vec![pattern(var("x"), "exposed", var("v"))],
        vec![Element::Pattern(pattern(var("x"), "vulnerable", var("v")))],
    );
    let inferred = evaluate(
        vec![safe.clone(), exposed.clone()],
        "ex:a ex:type ex:Component ; ex:vulnerable ex:v1 . ex:b ex:type ex:Component .",
    )
    .expect("stratifiable");
    assert!(
        inferred.contains(&[iri("b"), iri("status"), iri("safe")]),
        "{inferred:?}"
    );
    assert!(
        !inferred.contains(&[iri("a"), iri("status"), iri("safe")]),
        "{inferred:?}"
    );

    // exposed(x, self) :- status(x, safe) closes the cycle through the negation.
    let back = element_rule(
        "back",
        vec![pattern(var("x"), "exposed", constant(iri("self")))],
        vec![Element::Pattern(pattern(
            var("x"),
            "status",
            constant(iri("safe")),
        ))],
    );
    let err = evaluate(vec![safe, exposed, back], "ex:a ex:type ex:Component .")
        .expect_err("not stratifiable");
    assert!(err.contains("not stratifiable"), "{err}");
    assert!(
        err.contains(&format!("<{EX}safe>")) && err.contains(&format!("<{EX}back>")),
        "{err}"
    );
}

/// Filters, assignments, fresh head blank nodes and triple terms lower onto guards: a
/// filter drops, an assignment binds (an error rejecting the solution), each solution
/// mints its own blank node shared by the head's templates, and a triple term is taken
/// apart in the body and built in the head.
#[test]
fn element_rules_lower_filters_assignments_blanks_and_triple_terms() {
    let xsd_integer = purrdf_sparql_algebra::NamedNode::new(XSD_INTEGER).expect("absolute");
    let ten = Expression::Literal(purrdf_sparql_algebra::Literal::new_typed("10", xsd_integer));
    let scaled = element_rule(
        "scaled",
        vec![
            TriplePattern::new(
                PatternTerm::BlankNode("n".to_owned()),
                constant(iri("of")),
                var("x"),
            ),
            TriplePattern::new(
                PatternTerm::BlankNode("n".to_owned()),
                constant(iri("value")),
                var("y"),
            ),
        ],
        vec![
            Element::Pattern(pattern(var("x"), "size", var("s"))),
            Element::Filter(Expression::Greater(
                Child::new(v("s")),
                Child::new(ten.clone()),
            )),
            Element::Assign {
                variable: "y".to_owned(),
                expression: Expression::arithmetic(v("s"), ArithmeticOperator::Multiply, ten),
            },
        ],
    );
    let inferred = evaluate(
        vec![scaled],
        "ex:a ex:size 20 . ex:b ex:size 5 . ex:c ex:size \"not a number\" .",
    )
    .expect("evaluates");
    let blank = inferred
        .iter()
        .find(|[_, p, o]| *p == iri("of") && *o == iri("a"))
        .map(|[s, _, _]| s.clone())
        .expect("one note for ex:a");
    assert!(matches!(blank, Term::BlankNode(_)));
    assert!(
        inferred.contains(&[blank, iri("value"), int(200)]),
        "{inferred:?}"
    );
    assert_eq!(
        inferred.len(),
        2,
        "ex:b is filtered, ex:c's filter errs: {inferred:?}"
    );

    // A reifier's triple term, taken apart in the body and rebuilt in the head.
    let reverse = element_rule(
        "reverse",
        vec![TriplePattern::new(
            var("r"),
            constant(iri("reversed")),
            PatternTerm::Triple(Box::new(pattern(var("o"), "p", var("s")))),
        )],
        vec![Element::Pattern(TriplePattern::new(
            var("r"),
            constant(iri("about")),
            PatternTerm::Triple(Box::new(pattern(var("s"), "p", var("o")))),
        ))],
    );
    let inferred =
        evaluate(vec![reverse], "ex:r ex:about <<( ex:x ex:p ex:y )>> .").expect("evaluates");
    assert_eq!(inferred.len(), 1, "{inferred:?}");
    assert_eq!(inferred[0][1], iri("reversed"));
    assert_eq!(
        inferred[0][2].to_string(),
        format!("<<( <{EX}y> <{EX}p> <{EX}x> )>>")
    );
}

/// `NOT GROUND` matches the base graph only, which no rule can change: a rule defaulting a
/// value its own head also writes stratifies under `NOT GROUND` — the base-graph pattern
/// depends on no rule — and evaluates, a value the rules infer never blocking it; the
/// same rule with a plain `NOT` depends on itself through the negation and is refused.
#[test]
fn not_data_matches_the_base_graph_only() {
    let default_value = |data: bool| {
        element_rule(
            "default",
            vec![pattern(var("x"), "km", constant(int(0)))],
            vec![
                Element::Pattern(pattern(var("x"), "type", constant(iri("Leg")))),
                Element::Negation {
                    elements: vec![Element::Pattern(pattern(var("x"), "km", var("k")))],
                    data,
                },
            ],
        )
    };
    let infer_km = element_rule(
        "infer",
        vec![pattern(var("x"), "km", constant(int(1)))],
        vec![Element::Pattern(pattern(var("x"), "miles", var("m")))],
    );
    let data_ttl = "ex:a ex:type ex:Leg ; ex:miles 1 . ex:b ex:type ex:Leg ; ex:km 5 .";
    let base_only = evaluate(vec![default_value(true), infer_km.clone()], data_ttl).expect("runs");
    assert!(
        base_only.contains(&[iri("a"), iri("km"), int(0)]),
        "{base_only:?}"
    );
    assert!(
        !base_only.contains(&[iri("b"), iri("km"), int(0)]),
        "{base_only:?}"
    );
    let err = evaluate(vec![default_value(false), infer_km], data_ttl)
        .expect_err("a plain NOT over its own head is a closed self-dependency");
    assert!(err.contains("not stratifiable"), "{err}");
}

/// "NOW() is permitted and is defined to return the same point in time throughout a
/// rule set evaluation": two rules reading NOW() in different strata agree.
#[test]
fn now_is_one_point_in_time_per_evaluation() {
    let stamp = |id: &str, p: &str| {
        element_rule(
            id,
            vec![pattern(var("x"), p, var("t"))],
            vec![
                Element::Pattern(pattern(var("x"), "type", constant(iri("Event")))),
                Element::Assign {
                    variable: "t".to_owned(),
                    expression: Expression::FunctionCall(Function::Now, Args::default()),
                },
            ],
        )
    };
    let inferred = evaluate(
        vec![stamp("one", "at1"), stamp("two", "at2")],
        "ex:e ex:type ex:Event .",
    )
    .expect("runs");
    let at = |p: &str| {
        inferred
            .iter()
            .find(|[_, q, _]| *q == iri(p))
            .map(|[_, _, t]| t.clone())
            .expect("stamped")
    };
    assert_eq!(at("at1"), at("at2"));
}

/// An ill-formed element rule is refused before evaluation, naming the rule; the
/// well-formed neighbour evaluates.
#[test]
fn an_ill_formed_element_rule_is_refused() {
    let unbound_head = element_rule(
        "bad",
        vec![pattern(var("x"), "p", var("nowhere"))],
        vec![Element::Pattern(pattern(var("x"), "q", var("y")))],
    );
    let source = parse_turtle_to_dataset(&format!("{PREFIXES} ex:a ex:q ex:b ."), None).unwrap();
    let view = Arc::new(purrdf_shapes::data_view::ShaclDatasetView::project(source));
    let data = ShaclData::from_views(Arc::clone(&view), view, None);
    let mut set = RuleSet {
        rules: vec![unbound_head],
        data: Vec::new(),
        scheduling: Scheduling::Stratified,
    };
    let err = srl::evaluate(&set, &data, &Shapes::default(), &RuleOptions::default())
        .expect_err("ill formed")
        .to_string();
    assert_eq!(data.view_stats()[0].materializations, 0);
    assert!(
        err.contains(&format!("<{EX}bad>")) && err.contains("not well formed"),
        "{err}"
    );
    let fine = element_rule(
        "fine",
        vec![pattern(var("x"), "p", var("y"))],
        vec![Element::Pattern(pattern(var("x"), "q", var("y")))],
    );
    set.rules = vec![fine];
    let inferred =
        srl::evaluate(&set, &data, &Shapes::default(), &RuleOptions::default()).expect("evaluates");
    assert_eq!(inferred.inferred().len(), 1);
    assert_eq!(data.view_stats()[0].materializations, 1);
}

/// The shape of the transitive-closure bench, pinned for correctness: a chain of `n`
/// nodes closes to exactly `n(n − 1)/2` reaches.
#[test]
fn a_transitive_closure_over_a_chain_is_complete() {
    const N: usize = 8;
    let mut data_ttl = String::new();
    for i in 0..N - 1 {
        writeln!(data_ttl, "ex:n{i} ex:link ex:n{} .", i + 1).expect("writes to a String");
    }
    let inferred = run(
        &data_ttl,
        r#"
        ex:base a sh:SPARQLRule ; sh:construct
          "PREFIX ex: <http://example.org/ns#> CONSTRUCT { ?a ex:reaches ?b } WHERE { ?a ex:link ?b }" .
        ex:step a sh:SPARQLRule ; sh:order 1 ; sh:construct
          "PREFIX ex: <http://example.org/ns#> CONSTRUCT { ?a ex:reaches ?c } WHERE { ?a ex:link ?b . ?b ex:reaches ?c }" ."#,
        &RuleOptions::default(),
    )
    .expect("closes");
    assert_eq!(inferred.len(), N * (N - 1) / 2);
}

/// "A data block is a set of triples. These triples are added to the inference graph as
/// additional facts and are included in the inference process": a data-block triple is
/// inferred output and feeds a rule; one the base graph already holds is not inferred.
#[test]
fn data_blocks_join_the_inference_graph() {
    let tag = element_rule(
        "tag",
        vec![pattern(var("x"), "tagged", constant(iri("yes")))],
        vec![Element::Pattern(pattern(
            var("x"),
            "type",
            constant(iri("Thing")),
        ))],
    );
    let set = RuleSet {
        rules: vec![tag],
        data: vec![
            [iri("d"), iri("type"), iri("Thing")],
            [iri("b"), iri("type"), iri("Thing")],
        ],
        scheduling: Scheduling::Stratified,
    };
    let inferred = srl::evaluate(
        &set,
        &data("ex:b ex:type ex:Thing ."),
        &Shapes::default(),
        &RuleOptions::default(),
    )
    .expect("evaluates")
    .inferred()
    .to_vec();
    assert!(
        inferred.contains(&[iri("d"), iri("type"), iri("Thing")]),
        "{inferred:?}"
    );
    assert!(
        inferred.contains(&[iri("d"), iri("tagged"), iri("yes")]),
        "{inferred:?}"
    );
    assert!(
        inferred.contains(&[iri("b"), iri("tagged"), iri("yes")]),
        "{inferred:?}"
    );
    assert!(
        !inferred.contains(&[iri("b"), iri("type"), iri("Thing")]),
        "{inferred:?}"
    );
}

/// A derived triple the base graph already holds is not inferred, though no rule body
/// reads its predicate; its neighbour the base graph lacks is.
#[test]
fn a_derived_base_triple_no_body_reads_is_not_inferred() {
    let set = RuleSet {
        rules: vec![element_rule(
            "tag",
            vec![pattern(var("x"), "tagged", constant(iri("yes")))],
            vec![Element::Pattern(pattern(
                var("x"),
                "type",
                constant(iri("Thing")),
            ))],
        )],
        data: vec![],
        scheduling: Scheduling::Stratified,
    };
    let inference = srl::evaluate(
        &set,
        &data("ex:a ex:type ex:Thing ; ex:tagged ex:yes . ex:b ex:type ex:Thing ."),
        &Shapes::default(),
        &RuleOptions::default(),
    )
    .expect("evaluates");
    assert_eq!(
        inference.inferred(),
        [[iri("b"), iri("tagged"), iri("yes")]]
    );
}

/// The labels of minted blank nodes do not depend on how much of the base graph the rule
/// store holds. They follow the order of the matched rows, which the store sorts by term
/// number once a predicate has more than 64 of them, and a term is numbered where the base
/// graph first names it, whether or not a rule reads the row that does. Here only a data
/// block supplies the predicate the rule reads, so the store holds no base row. A second
/// rule that can read every triple makes the store hold them all, and infers nothing.
#[test]
fn a_partial_load_mints_the_labels_of_a_full_load() {
    const COUNT: usize = 100;
    let mut partial = format!(
        "PREFIX : <{EX}>\nRULE {{ ?s :minted ?b }} WHERE {{ ?s :mark ?o SET(?b := BNODE()) }}\nDATA {{\n"
    );
    let mut base = String::new();
    for i in 0..COUNT {
        writeln!(partial, ":n{i} :mark :n{} .", (i * 7 + 3) % COUNT).expect("write to String");
        let (s, o) = ((i * 37 + 11) % COUNT, (i * 61 + 5) % COUNT);
        writeln!(base, "<{EX}n{s}> <{EX}unread> <{EX}n{o}> .").expect("write to String");
    }
    partial.push_str("}\n");
    let full = format!("{partial}RULE {{ ?s :never ?o }} WHERE {{ ?s ?p ?o FILTER(false) }}\n");
    let base = purrdf_rdf::parse_dataset(base.as_bytes(), "application/n-triples", None)
        .expect("the base parses");
    let inferred = |document: &str| {
        let document = srl::parse_and_check(document, None).expect("checks");
        srl::infer(&document, &base, &srl::InferOptions::default())
            .expect("evaluates")
            .inferred_ntriples()
    };

    let partial = inferred(&partial);
    // The data block and one minted triple for each of its rows.
    assert_eq!(partial.lines().count(), 2 * COUNT, "{partial}");
    assert_eq!(partial, inferred(&full));
}

/// The join steps of an evaluation, and so the least join-step limit it completes under, do
/// not depend on how much of the base graph the rule store holds. Here no base row has a
/// predicate a rule reads, and the rule that joins runs before the rule that supplies its
/// rows. A third rule that can read every triple makes the store hold them all; no term is
/// its subject, so it matches no row and takes no join step.
#[test]
fn a_partial_load_takes_the_join_steps_of_a_full_load() {
    let partial = format!(
        "PREFIX : <{EX}>\nRULE {{ ?x :d3 ?z }} WHERE {{ ?x :d1 ?y . ?y :d2 ?z }}\nRULE {{ :a :d1 :b . :b :d2 :c }} WHERE {{ }}\n"
    );
    let full = format!("{partial}RULE {{ ?o :never ?p }} WHERE {{ :absent ?p ?o }}\n");
    let base = format!("{PREFIXES}\nex:s ex:unread ex:o , ex:p , ex:q .");
    let base = parse_turtle_to_dataset(&base, None).expect("the base parses");
    let run = |document: &str, options: &srl::InferOptions| {
        let document = srl::parse_and_check(document, None).expect("checks");
        srl::infer(&document, &base, options)
    };
    let outcome = |document: &str| {
        let inference = run(document, &srl::InferOptions::default()).expect("evaluates");
        let steps = inference.usage().join_steps();
        let limited = |steps| {
            let options = srl::InferOptions::default().with_max_join_steps(steps);
            run(document, &options).map(|inference| inference.inferred_ntriples())
        };
        assert_eq!(
            limited(steps).expect("completes at its own count"),
            inference.inferred_ntriples()
        );
        let refusal = limited(steps - 1)
            .expect_err("refused one step below it")
            .to_string();
        assert!(refusal.contains("the join-step limit"), "{refusal}");
        (inference.inferred_ntriples(), *inference.usage(), refusal)
    };
    assert_eq!(outcome(&partial), outcome(&full));
}
