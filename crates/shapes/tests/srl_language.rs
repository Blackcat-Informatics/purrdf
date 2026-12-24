// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! SPARQL 1.2 RL text, end to end through the public API (`purrdf_shapes::srl`): the
//! grammar's corners the W3C suite does not reach, the evaluation semantics each lowering
//! decision must honour, and imports.
//!
//! Every refusal is paired with a valid neighbour whose observable differs.

#[path = "support/terms.rs"]
mod terms;

use std::fmt::Write as _;
use std::sync::Arc;
use terms::example_org as iri;
use terms::integer as int;

use purrdf_rdf::RdfDataset;
use purrdf_shapes::srl::{self, InferOptions, SrlError};
use purrdf_shapes::term::{NamedNode, Term};

const EX: &str = "http://example.org/";

fn data(ttl: &str) -> Arc<RdfDataset> {
    purrdf_rdf::parse_dataset(
        format!("@prefix : <{EX}> .\n{ttl}").as_bytes(),
        "text/turtle",
        None,
    )
    .expect("data parses")
}

fn rules(text: &str) -> String {
    format!("PREFIX : <{EX}>\n{text}")
}

/// Parse, check and infer; successful original fixtures also compare compact output.
fn infer(rule_text: &str, ttl: &str) -> Result<Vec<[Term; 3]>, SrlError> {
    use purrdf_core::{TripleDataset, try_canonicalize_checked_view};

    let document = srl::parse_and_check(&rules(rule_text), None)?;
    let source = data(ttl);
    let options = InferOptions::default();
    let original = srl::infer(&document, &source, &options)?;
    let compact = TripleDataset::try_from(Arc::try_unwrap(source).expect("single fixture owner"))
        .expect("the original Turtle fixture has no named graphs");
    let read = compact.read().unwrap();
    let triple = srl::infer_triples(&document, &read, &options)
        .expect("the same valid rule program accepts compact input");
    let expected = original.inferred_dataset().unwrap();
    let actual = triple.inferred_dataset().unwrap();
    let materialized = purrdf_core::dataset_from_view(&actual.read().unwrap())
        .expect("inferred triple read materializes before retaining canonical output");
    assert_eq!(
        try_canonicalize_checked_view(
            &*materialized,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None)
        )
        .unwrap()
        .nquads(),
        try_canonicalize_checked_view(
            expected.as_ref(),
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None)
        )
        .unwrap()
        .nquads(),
        "{rule_text}"
    );
    Ok(original.inferred().to_vec())
}

fn syntax_error(text: &str) -> String {
    match srl::parse(&rules(text), None) {
        Err(SrlError::Syntax { cause, .. }) => cause.to_string(),
        other => panic!("expected a syntax error for {text:?}, got {other:?}"),
    }
}

/// A deterministic host signal for cuts inside a single scheduled group.
#[derive(Debug)]
struct PollStop(std::sync::atomic::AtomicU64);

impl purrdf_core::StopSignal for PollStop {
    fn stopped(&self) -> bool {
        use std::sync::atomic::Ordering;
        self.0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(1)
            })
            .is_err()
    }
}

/// Exercise the public governed API and retain usage after the physical input drops.
fn governed_run(
    document: &srl::RuleSetDocument,
    source: &str,
    options: &InferOptions,
    stop: Option<&dyn purrdf_core::StopSignal>,
    graph_free: bool,
) -> Result<purrdf_datalog::seminaive::BudgetReport, SrlError> {
    let source = data(source);
    if graph_free {
        let compact =
            purrdf_core::TripleDataset::try_from(Arc::try_unwrap(source).unwrap()).unwrap();
        let read = compact.read().unwrap();
        srl::infer_triples_until(document, &read, options, stop).map(|result| *result.usage())
    } else {
        srl::infer_until(document, &source, options, stop).map(|result| *result.usage())
    }
}

/// Cancellation preserves the original native error and its complete usage record.
fn stopped_usage(error: &SrlError) -> purrdf_datalog::seminaive::BudgetReport {
    use purrdf_datalog::seminaive::EvalError;
    let SrlError::Execution(execution) = error else {
        panic!("execution receipt: {error:?}")
    };
    let original = execution.cause.as_ref();
    assert!(
        std::error::Error::source(original)
            .unwrap()
            .is::<EvalError>()
    );
    let purrdf_shapes::rules::RulesError::Stopped { cause } = original else {
        panic!("expected a stopped inference, got {error:?}");
    };
    let EvalError::Stopped { report } = cause.as_ref() else {
        panic!("expected the native stopped cause, got {cause:?}");
    };
    *report
}

/// Empty and nonempty programs stop before success; untripped runs keep exact usage.
fn governed_inference_preserves_usage_and_distinguishes_stop() {
    let source = ":a :p :b .".to_owned();
    for text in ["", "RULE { ?s :q ?o } WHERE { ?s :p ?o }"] {
        let document = srl::parse_and_check(&rules(text), None).unwrap();
        for graph_free in [false, true] {
            let options = InferOptions::default();
            let baseline = governed_run(&document, &source, &options, None, graph_free).unwrap();
            let running = PollStop(std::sync::atomic::AtomicU64::new(u64::MAX));
            assert_eq!(
                governed_run(&document, &source, &options, Some(&running), graph_free).unwrap(),
                baseline
            );
            assert_eq!(
                governed_run(&document, &source, &options, None, graph_free).unwrap(),
                baseline
            );
            let stopped = PollStop(std::sync::atomic::AtomicU64::new(0));
            let error =
                governed_run(&document, &source, &options, Some(&stopped), graph_free).unwrap_err();
            let report = stopped_usage(&error);
            assert_eq!(report.join_steps(), 0);
            assert_eq!(report.stored_facts(), 1);

            let error = governed_run(
                &document,
                &source,
                &InferOptions::default().with_max_stored_facts(0),
                Some(&stopped),
                graph_free,
            )
            .unwrap_err();
            let SrlError::Execution(execution) = error else {
                panic!("execution receipt")
            };
            let purrdf_shapes::rules::RulesError::LimitExceeded(limit) = *execution.cause else {
                panic!("initial admission must precede cancellation");
            };
            assert_eq!(limit.usage().observed_stored_facts(), 1);
            assert_eq!(limit.usage().stored_fact_limit(), 0);
        }
    }
}

/// A stop inside one group keeps its work but commits none of its partial winners.
fn governed_inference_stops_inside_candidate_and_reject_only_scans() {
    let mut text = String::new();
    for index in 0..128 {
        writeln!(
            text,
            ":a{} :p :b{index} . :b{index} :q :c{index} . :c{index} :r :a{} .",
            index * 2,
            index * 2 + 1
        )
        .unwrap();
    }
    let source = text;
    let options = InferOptions::default();
    for (text, charged) in [
        ("RULE { ?s :copy ?o } WHERE { ?s :p ?o }", true),
        (
            "RULE { :x :count ?n } WHERE { GROUP { ?s :p ?o } [ ?n := COUNT(*) ] }",
            true,
        ),
        ("RULE { ?s :copy ?s } WHERE { ?s :p ?s }", false),
        (
            "RULE { ?x :copy ?z } WHERE { ?x :p ?y . ?y :q ?z . ?z :r ?x }",
            false,
        ),
    ] {
        let document = srl::parse_and_check(&rules(text), None).unwrap();
        for graph_free in [false, true] {
            let baseline = governed_run(&document, &source, &options, None, graph_free).unwrap();
            let signal = PollStop(std::sync::atomic::AtomicU64::new(64));
            let error = governed_run(&document, &source, &options, Some(&signal), graph_free)
                .expect_err("one scheduled group must observe a host stop during its work");
            let report = stopped_usage(&error);
            assert_eq!(report.stored_facts(), 384);
            assert_eq!(report.join_steps() > 0, charged);
            assert!(report.join_steps() < baseline.join_steps() || !charged);
            assert_eq!(
                governed_run(&document, &source, &options, None, graph_free).unwrap(),
                baseline
            );
        }
    }
}

/// Charge group candidates and empty partition probes before returning a solution.
fn grouping_charges_inner_candidates() {
    let guarded = srl::parse_and_check(
        &rules("RULE { :x :count ?n } WHERE { NOT { :a :skip true } GROUP { ?s :p ?o } [ ?n := COUNT(*) ] }"),
        None,
    ).unwrap();
    let document = srl::parse_and_check(
        &rules("RULE { :x :count ?n } WHERE { GROUP { ?s :p ?o } [ ?n := COUNT(*) ] }"),
        None,
    )
    .unwrap();
    let negative = srl::parse_and_check(
        &rules("RULE { :a :allowed true } WHERE { NOT GROUND { :a ?predicate :missing } }"),
        None,
    )
    .unwrap();
    for compact in [false, true] {
        let limit = InferOptions::default().with_max_join_steps(4);
        governed_run(
            &guarded,
            ":a :skip true ; :p 1,2,3,4,5,6,7,8 .",
            &limit,
            None,
            compact,
        )
        .expect("a rejected mapping cannot charge group probes");
        assert!(matches!(
            governed_run(&guarded, ":a :p 1,2,3,4,5,6,7,8 .", &limit, None, compact),
            Err(SrlError::Execution(_))
        ));
        // Both bounds are interned, but their pair matches no row in any partition.
        for (program, source) in [
            (&document, ":a :p 1,2,3,4,5,6,7,8 ."),
            (
                &negative,
                ":a :p :b . :other :q :missing ; :r 1 ; :s 2 ; :t 3 ; :u 4 ; :v 5 ; :w 6 .",
            ),
        ] {
            let run =
                |options: &InferOptions| governed_run(program, source, options, None, compact);
            let steps = run(&InferOptions::default()).unwrap().join_steps();
            assert!(steps >= 8);
            assert_eq!(
                run(&InferOptions::default().with_max_join_steps(steps))
                    .unwrap()
                    .join_steps(),
                steps
            );
            for limit in [4, steps - 1] {
                let SrlError::Execution(error) =
                    run(&InferOptions::default().with_max_join_steps(limit)).unwrap_err()
                else {
                    panic!("missing execution failure")
                };
                let purrdf_shapes::rules::RulesError::LimitExceeded(cause) = error.cause.as_ref()
                else {
                    panic!("unexpected failure: {error:?}")
                };
                assert_eq!(cause.limit(), purrdf_shapes::rules::RuleLimit::JoinSteps);
                assert_eq!(cause.usage().join_steps(), limit + 1);
            }
        }
    }
}

/// Every existing SRL limit carries all measured resources, not selected counters only.
fn governed_limits_keep_the_complete_usage_report() {
    use purrdf_shapes::rules::RuleLimit;
    let source = ":a :p :b .".to_owned();
    let document = srl::parse_and_check(
        &rules("RULE { ?s :q ?fresh } WHERE { ?s :p ?o SET(?fresh := BNODE()) }"),
        None,
    )
    .unwrap();
    for graph_free in [false, true] {
        let baseline = governed_run(
            &document,
            &source,
            &InferOptions::default(),
            None,
            graph_free,
        )
        .unwrap();
        assert!(baseline.generated_terms() > 0);
        for (options, expected) in [
            (
                InferOptions::default().with_max_stored_facts(1),
                RuleLimit::StoredFacts,
            ),
            (
                InferOptions::default().with_max_join_steps(0),
                RuleLimit::JoinSteps,
            ),
            (
                InferOptions::default().with_max_generated_terms(0),
                RuleLimit::GeneratedTerms,
            ),
            (
                InferOptions::default().with_max_term_generating_rounds(0),
                RuleLimit::TermGeneratingRounds,
            ),
        ] {
            let error = governed_run(&document, &source, &options, None, graph_free).unwrap_err();
            let SrlError::Execution(execution) = &error else {
                panic!("execution receipt: {error:?}")
            };
            let original = execution.cause.as_ref();
            let purrdf_shapes::rules::RulesError::LimitExceeded(limit) = original else {
                panic!("expected original limit refusal, got {error:?}");
            };
            let cause = std::error::Error::source(original)
                .unwrap()
                .downcast_ref::<purrdf_shapes::rules::RuleLimitExceeded>()
                .expect("the original limit payload remains the direct native source");
            assert!(std::ptr::eq(cause, limit.as_ref()));
            assert_eq!(limit.limit(), expected);
            let usage = limit.usage();
            assert_eq!(usage.input_terms(), baseline.input_terms());
            assert!(usage.term_arena_bytes() > 0);
            assert!(usage.join_steps() > 0);
            assert!(usage.stored_facts() >= 1);
        }
    }
}

/// The same parsed program runs with three physical positions, including immutable
/// Base reads, variable predicates, recursion, DATA and a legal empty head.
fn triple_carrier_runs_the_public_rl_program_without_quad_storage() {
    use purrdf_core::{DatasetView as _, TripleDataset, TripleReadError};
    let quad = data(":a :p :b . :b :p :e .");
    let compact =
        TripleDataset::try_from(Arc::try_unwrap(data(":a :p :b . :b :p :e .")).unwrap()).unwrap();
    let document = srl::parse_and_check(
        &rules(
            "DATA { :c :p :d }
         RULE { ?s :q ?o } WHERE GROUND { ?s :p ?o }
         RULE { ?s :seen ?o } WHERE GROUND { ?s ?p ?o }
         RULE { ?s :r ?o } WHERE { ?s :p ?o NOT GROUND { ?s :p ?o } }
         RULE { ?s :path ?o } WHERE { ?s :p ?o }
         RULE { ?s :path ?o } WHERE { ?s :path ?m . ?m :path ?o }
         RULE {} WHERE { ?s :p ?o }",
        ),
        None,
    )
    .unwrap();
    let options = InferOptions::default();
    let original = srl::infer(&document, &quad, &options).unwrap();
    let read = compact.read().unwrap();
    let inference = srl::infer_triples(&document, &read, &options).unwrap();
    let cloned = inference.clone();
    assert!(Arc::ptr_eq(cloned.dataset(), inference.dataset()));
    let original_clone = original.clone();
    assert!(Arc::ptr_eq(original_clone.dataset(), original.dataset()));
    assert_eq!(inference.inferred(), original.inferred());
    assert_eq!(inference.proof_text(), original.proof_text());
    assert_ne!(inference.contract_hash(), original.contract_hash());
    let running = PollStop(std::sync::atomic::AtomicU64::new(u64::MAX));
    let governed = srl::infer_until(&document, &quad, &options, Some(&running)).unwrap();
    assert_eq!(governed.inferred(), original.inferred());
    assert_eq!(governed.proof_text(), original.proof_text());
    assert_eq!(governed.contract_hash(), original.contract_hash());
    let governed = srl::infer_triples_until(&document, &read, &options, Some(&running)).unwrap();
    assert_eq!(governed.inferred(), inference.inferred());
    assert_eq!(governed.proof_text(), inference.proof_text());
    assert_eq!(governed.contract_hash(), inference.contract_hash());
    let mut expected = vec![
        [iri("c"), iri("p"), iri("d")],
        [iri("a"), iri("q"), iri("b")],
        [iri("b"), iri("q"), iri("e")],
        [iri("a"), iri("seen"), iri("b")],
        [iri("b"), iri("seen"), iri("e")],
        [iri("c"), iri("r"), iri("d")],
        [iri("a"), iri("path"), iri("b")],
        [iri("b"), iri("path"), iri("e")],
        [iri("a"), iri("path"), iri("e")],
        [iri("c"), iri("path"), iri("d")],
    ];
    expected.sort_by_cached_key(|row| row.each_ref().map(ToString::to_string));
    assert_eq!(inference.inferred(), expected);
    assert_eq!(inference.dataset().storage_layout().triples, 12 * 12);
    assert_eq!(
        inference
            .inferred_dataset()
            .unwrap()
            .storage_layout()
            .triples,
        10 * 12
    );
    assert_eq!(inference.dataset().reifiers().len(), 0);
    assert_eq!(inference.dataset().annotations().len(), 0);

    let cause = read.require_named_graphs().unwrap_err();
    assert_eq!(cause, TripleReadError::NamedGraphsUnsupported);
    assert!(matches!(
        srl::infer_triples(&document, &read, &options),
        Err(SrlError::TripleSource(error)) if error == cause
    ));
    let stopped = PollStop(std::sync::atomic::AtomicU64::new(0));
    assert!(matches!(
        srl::infer_triples_until(&document, &read, &options, Some(&stopped)),
        Err(SrlError::TripleSource(error)) if error == cause
    ));
    let fresh = compact.read().unwrap();
    assert_eq!(
        srl::infer_triples(&document, &fresh, &options)
            .unwrap()
            .inferred(),
        expected
    );
}

/// Reified statements and two same-spelling scoped blanks retain their exact identity.
fn triple_rl_keeps_statement_roles_and_scoped_blank_identity() {
    use purrdf_core::{BlankScope, DatasetView as _, TermValue, TripleDatasetBuilder};
    let mut builder = TripleDatasetBuilder::default();
    let left = builder.intern_blank("same", BlankScope(7)).unwrap();
    let right = builder.intern_blank("same", BlankScope(8)).unwrap();
    let p = builder.intern_iri(&format!("{EX}p")).unwrap();
    builder.push_triple(left, p, right).unwrap();
    let quoted = builder.intern_triple(left, p, right).unwrap();
    let reifier = builder.intern_iri(&format!("{EX}claim")).unwrap();
    builder.push_reifier(reifier, quoted).unwrap();
    let about = builder.intern_iri(&format!("{EX}about")).unwrap();
    builder.push_annotation(reifier, about, quoted).unwrap();
    let source = builder.freeze().unwrap();
    let read = source.read().unwrap();
    let document =
        srl::parse_and_check(&rules("RULE { ?s :q ?o } WHERE { ?s :p ?o }"), None).unwrap();
    let inference = srl::infer_triples(&document, &read, &InferOptions::default()).unwrap();
    let output = inference.dataset();
    assert_eq!(output.storage_layout().triples, 24);
    assert_eq!(output.storage_layout().reifiers, 8);
    assert_eq!(output.storage_layout().annotations, 12);
    for scope in [7, 8] {
        assert!(
            output
                .term_id_by_value(&TermValue::Blank {
                    label: "same".to_owned(),
                    scope: BlankScope(scope),
                })
                .is_some()
        );
    }
    let returned = output.read().unwrap();
    let row = returned
        .quads_for_pattern(
            None,
            output.term_id_by_value(&TermValue::Iri(format!("{EX}q"))),
            None,
            purrdf_core::GraphMatch::Default,
        )
        .next()
        .unwrap();
    assert_eq!(
        returned.term_value(row.s).unwrap(),
        read.term_value(left).unwrap()
    );
    assert_eq!(
        returned.term_value(row.o).unwrap(),
        read.term_value(right).unwrap()
    );
    let declaration = returned.reifier_quads().next().unwrap();
    assert_eq!(
        returned.term_value(declaration.o).unwrap(),
        read.term_value(quoted).unwrap()
    );
}

// ── grammar ───────────────────────────────────────────────────────────────────────

/// `':='`, `'<<('` and `')>>'` are single terminals: their two halves must touch.
fn multi_character_terminals_must_be_contiguous() {
    srl::parse(&rules("RULE { :s :p ?x } WHERE { SET(?x := 1) }"), None).expect(":= parses");
    assert!(syntax_error("RULE { :s :p ?x } WHERE { SET(?x : = 1) }").contains(":="));
    srl::parse(&rules("RULE {} WHERE { ?s :p <<( :a :b :c )>> }"), None).expect("<<( parses");
    assert!(
        syntax_error("RULE {} WHERE { ?s :p <<( :a :b :c ) >> }").contains(")>>"),
        "a split `)>>` is not the terminal"
    );
}

/// Production [2]'s intended reading: after the initial prologue, declarations and
/// rule or data blocks interleave freely. Two rule blocks and a data block after a
/// declaration that follows a rule all parse, and every rule runs — each one's own
/// inferred triple appears, over the base data and over the data block's triple.
fn declarations_and_rule_blocks_interleave_freely() {
    let inferred = infer(
        "RULE { ?x :r1 :yes } WHERE { ?x :p ?y }
         PREFIX a: <http://example.org/a#>
         RULE { ?x a:r2 :yes } WHERE { ?x :p ?y }
         RULE { ?x :r3 :yes } WHERE { ?x :p ?y }
         DATA { :d :p :e }",
        ":s :p :o .",
    )
    .expect("RULE PREFIX RULE RULE DATA parses, checks and runs");
    let yes = iri("yes");
    let r2 = Term::NamedNode(NamedNode::from("http://example.org/a#r2"));
    for subject in ["s", "d"] {
        for predicate in [iri("r1"), r2.clone(), iri("r3")] {
            let triple = [iri(subject), predicate, yes.clone()];
            assert!(
                inferred.contains(&triple),
                "{triple:?} missing from {inferred:?}"
            );
        }
    }
    // The literal reading's own shape still parses.
    srl::parse(
        &rules("RULE {} WHERE {} RULE {} WHERE {} PREFIX a: <http://example.org/a#> RULE {} WHERE {} PREFIX b: <http://example.org/b#> DATA {}"),
        None,
    )
    .expect("RuleOrData+ ( Prologue1 RuleOrData? )* parses");
}

/// The neighbours the interleaving does not admit: a declaration is not a rule
/// element, and a rule needs its `WHERE` body.
fn a_declaration_inside_a_rule_or_a_bodiless_rule_is_refused() {
    let message =
        syntax_error("RULE { ?x :r :yes } WHERE { PREFIX a: <http://example.org/a#> ?x :p ?y }");
    assert!(message.contains("found `PREFIX`"), "{message}");
    let message = syntax_error(
        "RULE { ?x :r :yes } PREFIX a: <http://example.org/a#> RULE { ?x :r :yes } WHERE { ?x :p ?y }",
    );
    assert!(message.contains("WHERE"), "{message}");
    let message = syntax_error("RULE { ?x :r :yes }");
    assert!(message.contains("WHERE"), "{message}");
}

/// SRL's `BuiltInCall` is its own list: SPARQL-only built-ins are refused, their SRL
/// neighbours accepted.
fn builtins_are_srls_list() {
    for refused in [
        "COALESCE(?x, 1)",
        "BOUND(?x)",
        "RAND()",
        "MD5(?x)",
        "EXISTS { ?x :p ?y }",
    ] {
        let message = syntax_error(&format!("RULE {{}} WHERE {{ ?x :p ?y FILTER({refused}) }}"));
        assert!(
            message.contains("not a SPARQL 1.2 RL built-in"),
            "{refused}: {message}"
        );
    }
    for accepted in [
        "IF(?x, 1, 2)",
        "sameTerm(?x, ?y)",
        "CONCAT()",
        "CONCAT(?x, \"a\")",
        "BNODE()",
        "BNODE(\"a\")",
        "SUBSTR(?x, 1)",
        "SUBSTR(?x, 1, 2)",
        "?y NOT IN (1, 2)",
        "<<( \"lit\" :p ?y )>>",
        ":f(?x)",
    ] {
        srl::parse(
            &rules(&format!(
                "RULE {{}} WHERE {{ ?x :p ?y FILTER({accepted}) }}"
            )),
            None,
        )
        .unwrap_or_else(|e| panic!("{accepted}: {e}"));
    }
    assert!(syntax_error("RULE {} WHERE { ?x :p ?y FILTER(STR()) }").contains("STR"));
    assert!(syntax_error("RULE {} WHERE { ?x :p ?y FILTER(NOW(?x)) }").contains("NOW"));
}

/// A property path is sequences and inverses; an annotation names one triple, so it
/// may follow a one-step path but not a longer one.
fn paths_expand_and_annotations_need_one_triple() {
    let document = srl::parse(&rules("RULE {} WHERE { ?x ^:p/:q ?y }"), None).expect("parses");
    assert_eq!(
        document.rules()[0].rule().body.len(),
        2,
        "two expanded patterns"
    );
    assert!(syntax_error("RULE {} WHERE { ?x :p* ?y }").contains("path"));
    assert!(syntax_error("RULE {} WHERE { ?x :p/:q ?y {| :r :z |} }").contains("ONE triple"));
    let document = srl::parse(&rules("RULE {} WHERE { ?x ^:p ?y {| :r :z |} }"), None)
        .expect("a one-step inverse path is one triple");
    assert_eq!(document.rules()[0].rule().body.len(), 3);
}

/// A language tag's direction is `ltr` or `rtl`; `VERSION` labels are recorded.
fn lang_dir_and_version() {
    srl::parse(&rules("DATA { :s :p \"a\"@en--rtl }"), None).expect("rtl parses");
    assert!(syntax_error("DATA { :s :p \"a\"@en--up }").contains("--up"));
    let document = srl::parse(&format!("VERSION \"1.2\" {}", rules("DATA {}")), None).expect("ok");
    assert_eq!(document.versions(), ["1.2"]);
    assert!(syntax_error("VERSION \"\"\"1.2\"\"\" DATA {}").contains("VERSION"));
}

/// The December version hint may first occur between blocks or at the end.
fn version_directives_apply_to_the_following_blocks() {
    for late in [
        "DATA { :a :p :o }\nVERSION \"1.2\"",
        "RULE { ?x :q ?y } WHERE { ?x :p ?y }\nVERSION \"1.2\"\nDATA { :a :p :o }",
    ] {
        let document = srl::parse(&rules(late), None).expect("a version hint may follow a block");
        assert_eq!(document.versions(), ["1.2"]);
        assert!(matches!(
            srl::Draft::September2026.check(&rules(late), None, &[], srl::CheckLevel::Syntax),
            Err(SrlError::Syntax { .. })
        ));
    }
    let escaped = srl::check(
        &rules(r#"DATA {} VERSION "a\nb\"c""#),
        None,
        &[],
        srl::CheckLevel::Syntax,
    )
    .expect("escaped version label");
    assert_eq!(escaped.document().versions(), ["a\nb\"c"]);
    let summary = escaped.summary();
    assert_eq!(summary.lines().count(), 1);
    assert!(summary.contains(r#"VERSION "a\nb\"c""#));
    let early = srl::parse(
        &rules("VERSION \"1.2\"\nRULE { ?x :q ?y } WHERE { ?x :p ?y }\nDATA { :a :p :o }"),
        None,
    )
    .expect("an early announcement parses");
    assert_eq!(early.versions(), ["1.2"]);
    let again = srl::parse(
        &rules("VERSION \"1.2\"\nDATA { :a :p :o }\nVERSION \"1.2\"\nDATA { :b :p :o }"),
        None,
    )
    .expect("a second announcement after an early one parses");
    assert_eq!(again.versions(), ["1.2", "1.2"]);
    srl::parse(&rules("DATA { :a :p :o }"), None).expect("no announcement parses");
    let inferred = infer(
        "VERSION \"1.2\"\nRULE { ?x :q ?y } WHERE { ?x :p ?y }",
        "<http://example.org/a> <http://example.org/p> <http://example.org/o> .",
    )
    .expect("the early announcement's rule runs");
    assert_eq!(inferred.len(), 1, "{inferred:?}");
}

// ── evaluation semantics ──────────────────────────────────────────────────────────

/// A negation may correlate earlier variables. Its own locals stay in use.
fn a_negation_sees_only_earlier_variables() {
    let before = infer(
        "RULE { ?s :r :z } WHERE { NOT { ?s :q ?o } ?s :p ?o }",
        ":a :p 1 . :b :q 2 .",
    );
    assert!(matches!(before, Err(SrlError::WellFormedness { .. })));
    let after = infer(
        "RULE { ?s :r :z } WHERE { ?s :p ?o NOT { ?s :q ?o } }",
        ":a :p 1 . :b :q 2 .",
    )
    .expect("evaluates");
    assert_eq!(after, [[iri("a"), iri("r"), iri("z")]]);
}

/// Indexed pattern probes contribute the same facts as native atoms. Group
/// conclusions retain each fact that contributes to the aggregate.
fn ordered_patterns_retain_premises() {
    for body in ["SET(?v := 1) :x :p :o", ":x :p :o SET(?v := 1)"] {
        let text = rules(&format!(
            "DATA {{ :x :p :o }} RULE {{ :x :q ?v }} WHERE {{ {body} }}"
        ));
        let document = srl::parse_and_check(&text, None).unwrap();
        let result = srl::infer(&document, &data(""), &InferOptions::default()).unwrap();
        let explanation = result
            .explain_conclusion(&[iri("x"), iri("q"), int(1)])
            .unwrap();
        assert_eq!(explanation.premises(), [[iri("x"), iri("p"), iri("o")]]);
    }
    let text = rules(
        "RULE { ?x :q ?n } WHERE { GROUP BY ?x { ?x :p ?v . ?x :label ?label } [ ?n := COUNT(*) ] }",
    );
    let document = srl::parse_and_check(&text, None).unwrap();
    let result = srl::infer(
        &document,
        &data(":x :p 1, 2 . :y :p 3 . :x :label :a . :y :label :b ."),
        &InferOptions::default(),
    )
    .unwrap();
    let explanation = result
        .explain_conclusion(&[iri("x"), iri("q"), int(2)])
        .unwrap();
    assert_eq!(explanation.premises().len(), 4);
    assert_eq!(
        &explanation.premises()[2..],
        &[
            [iri("x"), iri("label"), iri("a")],
            [iri("x"), iri("label"), iri("a")]
        ]
    );
    for n in [1, 2] {
        assert!(
            explanation
                .premises()
                .contains(&[iri("x"), iri("p"), int(n)])
        );
    }
}

/// Each rule resolves scalar IRI arguments against its own base, even in a group.
fn expression_bases_follow_the_rule_and_its_document() {
    for input in ["item", "http://example.org/item"] {
        let rule = format!(
            r#"BASE <{EX}> RULE {{ <s> <p> ?n }} WHERE {{ GROUP {{ SET(?x := IRI("{input}")) }} [ ?n := COUNT(*) ] }}"#
        );
        assert_eq!(infer(&rule, "").unwrap(), [[iri("s"), iri("p"), int(1)]]);
    }
    let negative = r#"BASE <http://example.org/> RULE { :s :q :absent } WHERE { NOT { :s :p ?item FILTER(?item = IRI("item")) } }"#;
    assert_eq!(
        infer(negative, ":s :p :item .").unwrap(),
        [] as [[Term; 3]; 0]
    );
    assert_eq!(infer(negative, ":s :p :another .").unwrap().len(), 1);
    let grouped =
        r#"RULE { :s :p ?k } WHERE { GROUP BY ?k { FILTER(TrUe) SET(?k := IRI("item")) } [] }"#;
    let rows = infer(&format!("BASE <{EX}> {grouped} BASE <dir/> {grouped}"), "").unwrap();
    assert_eq!(rows.len(), 2);
    for value in ["item", "dir/item"] {
        assert!(rows.contains(&[iri("s"), iri("p"), iri(value)]));
    }
    assert_eq!(infer(grouped, "").unwrap(), [] as [[Term; 3]; 0]);
    let absolute = infer(
        r#"RULE { :s :p ?k } WHERE { SET(?k := URI("http://example.org/item")) FILTER(!FaLsE) }"#,
        "",
    )
    .unwrap();
    assert_eq!(absolute, [[iri("s"), iri("p"), iri("item")]]);
    assert!(srl::parse(&rules("DATA { :s A :t }"), None).is_err());
    let root = srl::parse_and_check(&rules("IMPORTS <lib/source>"), Some(EX)).unwrap();
    let resolved = root
        .resolve_imports(&mut |_: &str| -> Result<String, String> { Ok(rules(grouped)) })
        .unwrap();
    let result = srl::infer(&resolved, &data(""), &InferOptions::default()).unwrap();
    assert_eq!(result.inferred(), &[[iri("s"), iri("p"), iri("lib/item")]]);
}

/// A bound key seeds the pattern. The second key and results join later patterns.
fn group_keys_and_results_join_in_sequence() {
    let rows = infer(
        "RULE { ?k :result ?answer } WHERE {
            ?k :active true
            GROUP BY ?k ?kind {
                ?k :item ?item . ?item :kind ?kind ; :value ?n
                FILTER (?n > 0) SET (?v := ?n + 1)
            } [ ?count := COUNT(*), ?d := COUNT(DISTINCT ?v),
                ?lo := MIN(?v), ?hi := MAX(?v), ?sum := SUM(?v) ]
            FILTER (?count = 3 && ?d = 2 && ?lo = 2 && ?hi = 5 && ?sum = 9)
            ?kind :answer ?sum SET (?answer := ?sum + ?count)
        }",
        ":a :active true ; :item :b, :c, :d, :e . :other :item :b .
         :b :kind :t ; :value 1 . :c :kind :t ; :value 1 .
         :d :kind :t ; :value 4 . :e :kind :t ; :value 0 . :t :answer 9 .",
    )
    .unwrap();
    assert_eq!(rows, [[iri("a"), iri("result"), int(12)]]);
}

/// Only an unkeyed group survives an empty sequence. One failed fold drops
/// the entire group. GROUND never sees a DATA block.
fn empty_groups_and_aggregate_errors() {
    let rows = infer(
        "DATA { :a :p :b }
         RULE { :x :count ?n } WHERE GROUND { GROUP { ?s :p ?o } [ ?n := COUNT(DISTINCT *) ] }
         RULE { :x :bad ?n } WHERE { GROUP { ?s :p ?o } [ ?n := COUNT(?s), ?v := SUM(?o) ] }
         RULE { :x :absent ?n } WHERE { GROUP BY ?s { ?s :missing ?o } [ ?n := COUNT(*) ] }",
        "",
    )
    .unwrap();
    assert!(rows.contains(&[iri("x"), iri("count"), int(0)]));
    assert!(
        rows.iter()
            .all(|row| row[1] == iri("count") || row[1] == iri("p"))
    );
}

/// A local variable or blank label cannot escape an inner pattern or span blocks.
fn december_scope_and_grammar() {
    for body in [
        "GROUP BY ?k { ?a :p ?v } []",
        "GROUP { ?a :p ?v } [ ?n := COUNT(?k) ]",
        "GROUP { ?a :p ?v } [ ?n := MIN(?v), ?n := MAX(?v) ]",
        "GROUP { ?a :p ?v } [ ?v := COUNT(*) ]",
        "GROUP { ?a :p ?v } [] ?v :q ?z",
        "?a :p ?v GROUP { ?a :q ?z } []",
        "_:b :p ?v FILTER (true) _:b :q ?z",
    ] {
        let text = rules(&format!("RULE {{}} WHERE {{ {body} }}"));
        assert!(
            matches!(
                srl::parse_and_check(&text, None),
                Err(SrlError::WellFormedness { .. })
            ),
            "{body}"
        );
    }
    syntax_error("RULE {} WHERE DATA {}");
    syntax_error("RULE {} WHERE { NOT DATA {} }");
    syntax_error("RULE {} WHERE { GROUP {} [ ?n := SUM(*) ] }");
    srl::parse_and_check(
        &rules("RULE {} WHERE GROUND { _:b :p ?v . _:b :q ?z GROUP BY ?v { ?v :q ?n } [] }"),
        None,
    )
    .unwrap();
    let cycle = rules("RULE { :a :p ?n } WHERE { GROUP { ?s :p ?o } [ ?n := COUNT(*) ] }");
    assert!(matches!(
        srl::parse_and_check(&cycle, None),
        Err(SrlError::Stratification { .. })
    ));
}

macro_rules! single_inferred_case {
    ($(#[$meta:meta])* $name:ident, $rule:literal, $data:literal, [$s:literal, $p:literal, $o:literal]) => {
        $(#[$meta])*
        fn $name() {
            let inferred = infer($rule, $data).expect("evaluates");
            assert_eq!(inferred, [[iri($s), iri($p), iri($o)]]);
        }
    };
}

single_inferred_case! {
    /// An assignment's variable may be used by a later pattern: the pattern must match the
    /// assigned value.
    an_assigned_variable_joins_a_later_pattern,
    "RULE { :x :found ?p } WHERE { SET(?x := 1) :s ?p ?x }",
    ":s :p 1 . :s :q 2 .",
    ["x", "found", "p"]
}

/// A never-derive declaration refuses the executed program; without it the same rule runs.
fn a_never_derive_declaration_refuses_the_executed_program() {
    use purrdf_datalog::admission::{DeclarationLayer, DeclarationSource, NeverDeriveDeclarations};

    let document =
        srl::parse_and_check(&rules("RULE { ?s :q ?o } WHERE { ?s :p ?o }"), None).unwrap();
    let source = data(":a :p :b .");
    let derived = srl::infer(&document, &source, &InferOptions::default()).unwrap();
    assert_eq!(derived.inferred().len(), 1);
    let mut declarations = NeverDeriveDeclarations::default();
    declarations.declare(
        format!("{EX}q"),
        DeclarationSource {
            layer: DeclarationLayer::Ontology,
            identity: "https://example.org/obligation".to_owned(),
        },
    );
    let options = InferOptions::default().with_never_derive_declarations(declarations.clone());
    let refused = srl::infer(&document, &source, &options).unwrap_err();
    let SrlError::Execution(execution) = &refused else {
        panic!("missing declaration receipt: {refused:?}")
    };
    let failure = purrdf_testkit::error_capture::Capture::read(execution.cause.as_ref());
    assert_eq!(failure.code, "shacl-rules-schedule");
    assert_eq!(failure.child("cause").code, "datalog-eval-never-derive");
    let unrelated =
        srl::parse_and_check(&rules("RULE { ?s :r ?o } WHERE { ?s :p ?o }"), None).unwrap();
    assert!(srl::infer(&unrelated, &source, &options).is_ok());
}

/// `BNODE()` in an assignment is fresh per solution, and fresh against the base graph.
fn an_assigned_blank_node_is_fresh_per_solution() {
    let shared = infer(
        "RULE { ?b :of ?s } WHERE { SET(?b := BNODE()) ?s :p ?o GROUP {} [ ?n := COUNT(*) ] }",
        ":a :p 1 . :c :p 2 .",
    )
    .unwrap();
    assert_eq!(shared.len(), 2);
    assert_eq!(shared[0][0], shared[1][0]);
    let inferred = infer(
        "RULE { ?b :of ?s } WHERE { ?s :p ?o SET(?b := BNODE()) }",
        ":a :p 1 . :c :p 2 . _:bnode1 :p 3 .",
    )
    .expect("evaluates");
    assert_eq!(inferred.len(), 3, "{inferred:?}");
    let mut blanks: Vec<&Term> = inferred.iter().map(|[b, _, _]| b).collect();
    blanks.sort_by_key(ToString::to_string);
    blanks.dedup();
    assert_eq!(
        blanks.len(),
        3,
        "one fresh blank node per solution: {inferred:?}"
    );
    assert!(blanks.iter().all(|b| matches!(b, Term::BlankNode(_))));
    assert!(
        !inferred.iter().any(|[b, _, _]| b.to_string() == "_:bnode1"),
        "{inferred:?}"
    );
}

/// Independent positive components remain a multiplicity barrier for opaque
/// minting guards. Both kinds of blank mint run once per logical solution, even
/// when a head mentions only one component; an empty component mints nothing.
fn independent_guarded_components_preserve_both_blank_mints() {
    let rule =
        "RULE { _:h :of ?s ; :assigned ?b } WHERE { ?s :p ?o . ?x :q ?y SET(?b := BNODE()) }";
    for independent in [":c :q 3 . :d :q 4 .", ""] {
        let inferred =
            infer(rule, &format!(":a :p 1 . :b :p 2 . {independent}")).expect("evaluates");
        let expected = if independent.is_empty() { 0 } else { 4 };
        let of: Vec<_> = inferred
            .iter()
            .filter(|[_, p, _]| *p == iri("of"))
            .collect();
        let assigned: Vec<_> = inferred
            .iter()
            .filter(|[_, p, _]| *p == iri("assigned"))
            .collect();
        assert_eq!(of.len(), expected, "{inferred:?}");
        assert_eq!(assigned.len(), expected, "{inferred:?}");
        let heads: std::collections::BTreeSet<_> =
            of.iter().map(|triple| triple[0].to_string()).collect();
        let minted: std::collections::BTreeSet<_> = assigned
            .iter()
            .map(|triple| triple[2].to_string())
            .collect();
        assert_eq!(heads.len(), expected);
        assert_eq!(minted.len(), expected);
        assert!(
            heads.is_disjoint(&minted),
            "FreshBlank and Assign share mint state without collisions"
        );
        for triple in assigned {
            assert!(heads.contains(&triple[0].to_string()));
        }
    }
}

/// An assignment creates a surface absent from the model; negation must probe
/// that computed value, not an unbound variable or an interned-only shortcut.
fn computed_assignment_values_reach_negative_patterns() {
    let inferred = infer(
        "RULE { ?s :allowed ?n } WHERE { ?s :p ?o SET(?n := ?o + 1) NOT { ?s :blocked ?n } }",
        ":a :p 1 ; :blocked 2 . :b :p 2 ; :blocked 99 .",
    )
    .expect("computed negative probes evaluate");
    assert_eq!(inferred, [[iri("b"), iri("allowed"), int(3)]]);
}

/// A data block's blank node is not the base graph's blank node of the same label.
fn data_block_blank_nodes_are_standardized_apart() {
    let rule = "RULE { ?s :both :yes } WHERE { ?s :p :o . ?s :q :o }";
    let apart = infer(&format!("DATA {{ _:b :q :o }} {rule}"), "_:b :p :o .").expect("ok");
    assert!(
        !apart.iter().any(|[_, p, _]| *p == iri("both")),
        "{apart:?}"
    );
    let together = infer(&format!("DATA {{ :n :q :o }} {rule}"), ":n :p :o .").expect("ok");
    assert!(together.contains(&[iri("n"), iri("both"), iri("yes")]));
}

/// A head instantiated into something that is not an RDF triple is refused by name;
/// the neighbour whose binding is an IRI evaluates.
fn a_non_rdf_head_instantiation_is_refused() {
    use purrdf_testkit::error_capture::Capture;
    let check_subject = |error: &SrlError, origin: &str| {
        let SrlError::Execution(execution) = error else {
            panic!("execution receipt: {error}")
        };
        assert!(execution.coordinates.program_identity().is_some());
        let invalid = Capture::read(execution.cause.as_ref())
            .child("cause")
            .child("cause");
        assert_eq!(invalid.code, "srl-invalid-triple");
        assert_eq!(invalid.child("origin").code, origin);
        assert_eq!(invalid.child("why").code, "srl-invalid-subject");
    };
    let grouped = "RULE { :r :claims <<( ?v :q :z )>> } WHERE {
        GROUP BY ?s { ?s :p ?x } [ ?v := MIN(?x) ] NOT { ?s :skip true } }";
    assert_eq!(
        infer(grouped, ":a :p 1 ; :skip true .").unwrap(),
        [] as [[Term; 3]; 0]
    );
    check_subject(
        &infer(grouped, ":a :p 1 .").unwrap_err(),
        "srl-triple-template",
    );
    assert_eq!(infer(grouped, ":a :p :b .").unwrap().len(), 1);
    let rule = "RULE { ?o :inverse ?s } WHERE { ?s :p ?o }";
    let error = infer(rule, ":a :p \"lit\" .").expect_err("literal subject");
    check_subject(&error, "srl-rule-head");
    assert!(error.to_string().contains("not an RDF triple"));
    let assigned = infer("RULE { ?x :p :z } WHERE { SET(?x := 1) }", "").unwrap_err();
    assert!(assigned.to_string().contains("not an RDF triple"));
    assert_eq!(
        infer("RULE { ?x :p :z } WHERE { SET(?x := :a) }", "").unwrap(),
        [[iri("a"), iri("p"), iri("z")]]
    );
    assert_eq!(
        infer(rule, ":a :p :b .").expect("ok"),
        [[iri("b"), iri("inverse"), iri("a")]]
    );
}

/// Dependencies unify through triple terms: a negation over a triple term the head can
/// never build is no dependency, and the neighbour that can build it is refused.
fn triple_term_dependencies_are_exact() {
    // A folded ground triple term obeys the same position constraints
    // whether it is part of the head or the read pattern.
    for (term, valid) in [
        (r#"<<( "bad" :q :o )>>"#, false),
        ("<<( :good :q :o )>>", true),
    ] {
        for (head, read) in [(term, "?x"), ("?x", term)] {
            let seed = if head == "?x" { ":other :q ?x" } else { "" };
            let rule =
                format!("RULE {{ :s :p {head} }} WHERE {{ {seed} GROUP {{ :s :p {read} }} [] }}");
            let result = srl::check(&rules(&rule), None, &[], srl::CheckLevel::Stratified);
            if valid {
                assert!(matches!(result, Err(SrlError::Stratification { .. })));
            } else {
                result.expect("invalid embedded subject precludes a dependency");
            }
        }
        let result = infer(&format!("RULE {{ :s :p {term} }} WHERE {{}}"), "");
        if valid {
            assert_eq!(result.unwrap().len(), 1);
        } else {
            assert!(matches!(result, Err(SrlError::Execution(_))));
        }
    }

    let head = "RULE { ?x :p <<( ?a :b :c )>> } WHERE { ?x :q ?a . ";
    let inferred = infer(
        &format!("{head} NOT {{ ?x :p <<( :x :y :z )>> }} }}"),
        ":s :q :a .",
    )
    .expect("stratifiable");
    assert_eq!(inferred.len(), 1, "{inferred:?}");
    let error = srl::parse_and_check(
        &rules(&format!("{head} NOT {{ ?x :p <<( :x :b :c )>> }} }}")),
        None,
    )
    .expect_err("a closed self-dependency");
    assert!(matches!(error, SrlError::Stratification { .. }), "{error}");
}

/// A rule whose head templates a triple term with a variable is a run-once rule, so a
/// positive dependency of it on itself, or around a cycle, is a closed one: refused. The
/// neighbours that cannot loop back (a constant triple term; a body that cannot match what
/// the head builds; an acyclic chain) are accepted and evaluate.
fn a_variable_triple_term_head_is_run_once() {
    let refused = |text: &str| {
        let error = srl::parse_and_check(&rules(text), None).expect_err("a closed cycle");
        assert!(matches!(error, SrlError::Stratification { .. }), "{error}");
    };
    refused("RULE { ?x :p <<( ?x :p ?y )>> } WHERE { ?x :p ?y }");
    refused(
        "RULE { ?x :p <<( ?x :p ?y )>> } WHERE { ?x :q ?y } RULE { ?a :q ?b } WHERE { ?a :p ?b }",
    );
    // The same head over a body that cannot match a triple with a triple-term object.
    let inferred = infer(
        "RULE { ?x :p <<( ?x :q ?y )>> } WHERE { ?x :q ?y }",
        ":a :q :b .",
    )
    .expect("the head builds a triple term no body pattern reads");
    assert_eq!(inferred.len(), 1, "{inferred:?}");
    // A constant triple term makes no run-once rule, so the open self-dependency stands.
    let inferred = infer(
        "RULE { ?x :p <<( :x :p 1 )>> } WHERE { ?x :p 1 }",
        ":a :p 1 .",
    )
    .expect("an open self-dependency over a constant triple term");
    assert_eq!(inferred.len(), 1, "{inferred:?}");
    // An acyclic chain through a run-once rule evaluates: the reader sits above it.
    let inferred = infer(
        "RULE { ?x :p <<( ?x :q ?y )>> } WHERE { ?x :q ?y } RULE { ?x :r :z } WHERE { ?x :p ?t }",
        ":a :q :b .",
    )
    .expect("an acyclic chain");
    assert_eq!(inferred.len(), 2, "{inferred:?}");
}

single_inferred_case! {
    /// `RULE {} WHERE { … }` generates nothing, and a neighbouring rule still runs.
    an_empty_head_generates_nothing,
    "RULE {} WHERE { ?s :p ?o } RULE { ?s :r ?o } WHERE { ?s :p ?o }",
    ":a :p :b .",
    ["a", "r", "b"]
}

/// Stages are typed: a well-formedness error is not a syntax error.
fn stages_are_typed() {
    let bad = rules("RULE { ?s :p ?o } WHERE { FILTER(?o < 50) ?s :p ?o }");
    let document = srl::parse(&bad, None).expect("the grammar accepts it");
    assert!(matches!(
        document.check_well_formed(),
        Err(SrlError::WellFormedness { .. })
    ));
    assert!(matches!(
        srl::parse_and_check(&bad, None),
        Err(SrlError::WellFormedness { .. })
    ));
    let strata = srl::parse(
        &rules("RULE { ?s :q :z } WHERE { ?s :p :o NOT { ?s :r :o } } RULE { ?s :r :o } WHERE { ?s :t :o }"),
        None,
    )
    .expect("parses")
    .stratify()
    .expect("stratifiable");
    assert_eq!(strata.len(), 2);
    assert_eq!(strata[0].general, [1]);
    assert_eq!(strata[1].general, [0]);
}

// ── imports ───────────────────────────────────────────────────────────────────────

/// Imports resolve through the caller's resolver, each once, their data merged apart;
/// an unresolved or declined import is an import error.
fn imports_resolve_through_the_callers_resolver() {
    let main = format!(
        "PREFIX : <{EX}>\nIMPORTS <{EX}lib>\nDATA {{ _:b :p :o }}\nRULE {{ ?s :tagged :yes }} WHERE {{ ?s :p :o }}"
    );
    let lib = format!(
        "PREFIX : <{EX}>\nIMPORTS <{EX}main>\nDATA {{ _:b :p :o }}\nRULE {{ ?s :seen :yes }} WHERE {{ ?s :tagged :yes }}"
    );
    let location = purrdf_iri::BaseIri::parse(&format!("{EX}main")).unwrap();
    let document = srl::RuleSetDocument::parse_retrieved(&main, &location).expect("parses");
    assert_eq!(document.imports().len(), 1);
    let unresolved = srl::infer(&document, &data(""), &InferOptions::default())
        .expect_err("imports are not resolved");
    assert!(
        matches!(unresolved, SrlError::Import { .. }),
        "{unresolved}"
    );

    let mut reads = 0usize;
    let mut resolver = |iri: &str| -> Result<String, String> {
        reads += 1;
        if iri == format!("{EX}lib") {
            Ok(lib.clone())
        } else {
            Err(format!("no document at {iri}"))
        }
    };
    let resolved = document.resolve_imports(&mut resolver).expect("resolves");
    assert_eq!(
        reads, 1,
        "the import of the importer's own location is not read"
    );
    assert_eq!(resolved.rules().len(), 2);
    let inferred = srl::infer(&resolved, &data(""), &InferOptions::default())
        .expect("evaluates")
        .inferred()
        .to_vec();
    let seen = inferred
        .iter()
        .filter(|[_, p, _]| *p == iri("seen"))
        .count();
    assert_eq!(
        seen, 2,
        "two data-block blank nodes, standardized apart: {inferred:?}"
    );

    let mut declining = |_: &str| -> Result<String, String> { Err("not supported".to_owned()) };
    assert!(matches!(
        document.resolve_imports(&mut declining),
        Err(SrlError::Import { .. })
    ));
    let mut broken = |_: &str| -> Result<String, String> { Ok("RULE".to_owned()) };
    assert!(matches!(
        document.resolve_imports(&mut broken),
        Err(SrlError::Import { .. })
    ));
}

// ── the check-only entry point ────────────────────────────────────────────────────

/// `srl::check` answers each conformance question up to its level and evaluates nothing:
/// a self-negating rule is syntactically valid and well formed but not stratifiable, so it
/// passes the first two levels and is refused at the third, by the stratification stage —
/// while its stratifiable neighbour, differing only in the negated predicate, passes all
/// three and names its strata.
fn check_answers_each_level_and_refuses_by_stage() {
    use srl::CheckLevel;
    let cyclic = rules("RULE { ?x :p :z } WHERE { ?x :q :o NOT { ?x :p :z } }");
    let acyclic = rules("RULE { ?x :p :z } WHERE { ?x :q :o NOT { ?x :r :z } }");
    for level in [CheckLevel::Syntax, CheckLevel::WellFormed] {
        let checked = srl::check(&cyclic, None, &[], level).expect("below stratification");
        assert_eq!(checked.level(), level);
        assert!(checked.strata().is_none(), "{level} does not stratify");
    }
    let refused = srl::check(&cyclic, None, &[], CheckLevel::Stratified)
        .expect_err("a closed self-dependency");
    assert!(
        matches!(refused, SrlError::Stratification { .. }),
        "{refused}"
    );

    // Repeated predicate and object variables require a common IRI.
    let grouped = |object: &str| {
        srl::check(
            &rules(&format!(
                "RULE {{ :a ?p {object} }} WHERE {{ GROUP BY ?p {{ :a ?p ?p }} [] }}"
            )),
            None,
            &[],
            CheckLevel::Stratified,
        )
    };
    grouped("\"x\"").expect("a literal cannot be an RDF predicate");
    assert!(matches!(
        grouped(":x"),
        Err(SrlError::Stratification { .. })
    ));
    let checked = srl::check(&acyclic, None, &[], CheckLevel::default()).expect("stratifiable");
    assert_eq!(checked.level(), CheckLevel::Stratified);
    assert_eq!(checked.strata().map(<[_]>::len), Some(1));
    assert_eq!(
        checked.summary(),
        "SPARQL 1.2 RL rule set is well formed and stratified (level stratified): 1 rule, \
         0 data triples, 0 imported rule sets, 1 stratum, no VERSION"
    );

    // An ill-formed rule is refused at `well-formed` and above, by that stage; the grammar
    // alone accepts it.
    let ill = rules("RULE { ?s :p ?o } WHERE { FILTER(?o < 50) ?s :p ?o }");
    srl::check(&ill, None, &[], CheckLevel::Syntax).expect("the grammar accepts it");
    for level in [CheckLevel::WellFormed, CheckLevel::Stratified] {
        let error = srl::check(&ill, None, &[], level).expect_err("ill formed");
        assert!(matches!(error, SrlError::WellFormedness { .. }), "{error}");
    }
    // Not a document at all: refused by the grammar at every level.
    for level in CheckLevel::ALL {
        let error = srl::check(&rules("RULE {"), None, &[], level).expect_err("not SRL");
        assert!(matches!(error, SrlError::Syntax { .. }), "{error}");
    }
    for level in CheckLevel::ALL {
        assert_eq!(CheckLevel::from_name(level.name()), Some(level));
    }
    assert_eq!(CheckLevel::from_name("stratify"), None);
}

/// `srl::check` resolves the `IMPORTS` closure from the table exactly as a rules run does,
/// holds an imported rule to §4.2 like the importer's own, and names what it read.
fn check_resolves_imports_from_the_table() {
    use srl::CheckLevel;
    let main = format!(
        "PREFIX : <{EX}>\nVERSION \"1.2\"\nIMPORTS <{EX}lib>\nDATA {{ :a :p :o }}\n\
         RULE {{ ?s :tagged :yes }} WHERE {{ ?s :p :o }}"
    );
    let lib = format!("PREFIX : <{EX}>\nRULE {{ ?s :seen :yes }} WHERE {{ ?s :tagged :yes }}");
    let lib_iri = format!("{EX}lib");
    let ill = format!("IMPORTS <{lib_iri}> RULE {{ ?s <{EX}p> ?o }} WHERE {{}}");
    assert!(matches!(
        srl::check(&ill, Some(&lib_iri), &[], CheckLevel::WellFormed),
        Err(SrlError::Import { .. })
    ));
    assert!(matches!(
        srl::check(
            &ill,
            Some(&lib_iri),
            &[(&lib_iri, &lib)],
            CheckLevel::WellFormed
        ),
        Err(SrlError::WellFormedness { .. })
    ));

    // Both branches name the same leaf, which imports the first branch.
    // The first depth-first encounter fixes the order and the rule index.
    let root = format!("IMPORTS <{EX}left> IMPORTS <{EX}right>");
    let branch = format!("IMPORTS <{lib_iri}>");
    let leaf = format!("IMPORTS <{EX}left>\n{lib}");
    let left = format!("{EX}left");
    let right = format!("{EX}right");
    let closure = srl::check(
        &root,
        None,
        &[(&right, &branch), (&lib_iri, &leaf), (&left, &branch)],
        CheckLevel::WellFormed,
    )
    .expect("shared import with a back edge");
    assert_eq!(closure.imported(), [left, lib_iri.clone(), right]);
    assert_eq!(closure.document().rules().len(), 1);

    let unresolved = srl::check(&main, None, &[], CheckLevel::Stratified)
        .expect_err("the empty table resolves nothing");
    assert!(
        matches!(unresolved, SrlError::Import { .. }),
        "{unresolved}"
    );

    let checked =
        srl::check(&main, None, &[(&lib_iri, &lib)], CheckLevel::Stratified).expect("resolved");
    assert_eq!(checked.imported(), std::slice::from_ref(&lib_iri));
    assert_eq!(checked.document().rules().len(), 2);
    assert_eq!(checked.document().imports(), &[] as &[NamedNode]);
    assert_eq!(
        checked.summary(),
        "SPARQL 1.2 RL rule set is well formed and stratified (level stratified): 2 rules, \
         1 data triple, 1 imported rule set, 1 stratum, VERSION \"1.2\""
    );
    // The checked document is the one a rules run evaluates.
    let inferred = srl::infer(checked.document(), &data(""), &InferOptions::default())
        .expect("evaluates")
        .inferred()
        .to_vec();
    assert!(
        inferred.contains(&[iri("a"), iri("seen"), iri("yes")]),
        "{inferred:?}"
    );

    // An ill-formed IMPORTED rule is refused at `well-formed`, naming its document.
    let bad_lib = format!("PREFIX : <{EX}>\nRULE {{ ?s :seen ?c }} WHERE {{ ?s :tagged :yes }}");
    let error = srl::check(&main, None, &[(&lib_iri, &bad_lib)], CheckLevel::WellFormed)
        .expect_err("the imported rule is ill formed");
    assert!(
        matches!(&error, SrlError::WellFormedness { rule, .. } if rule.document.as_ref() == Some(&lib_iri) && rule.index == 1),
        "{error}"
    );
    // A table entry the closure never reaches is refused as unused.
    let other = format!("{EX}other");
    let error = srl::check(
        &main,
        None,
        &[(&lib_iri, &lib), (&other, &lib)],
        CheckLevel::Syntax,
    )
    .expect_err("unused entry");
    assert!(
        matches!(error, SrlError::UnreachedImports { .. }),
        "{error}"
    );
}

fn numeric_and_boolean_terms() {
    let inferred = infer(
        "DATA { :s :n -1, +2, true } RULE { :s :sum ?t } WHERE { :s :n ?a . :s :n ?b FILTER(?a < ?b) SET(?t := ?a + ?b) }",
        "",
    )
    .expect("evaluates");
    assert!(
        inferred.contains(&[iri("s"), iri("sum"), int(1)]),
        "{inferred:?}"
    );
}

// ── rule-evaluation limits ────────────────────────────────────────────────────────

/// A rule that nests the triple term it matched inside a new one is a run-once rule that
/// reads its own output, so it is refused by the stratification stage, before any round
/// runs and whatever limits the caller states; its neighbour that reads a predicate its
/// head does not write evaluates.
fn a_rule_nesting_triple_terms_every_round_is_refused_by_stratification() {
    let nest = rules("RULE :nest { ?x :p <<( ?x :p ?y )>> } WHERE { ?x :p ?y }");
    let error = srl::parse_and_check(&nest, None).expect_err("a closed self-dependency");
    let SrlError::Stratification {
        rule, depends_on, ..
    } = &error
    else {
        panic!("expected a stratification refusal, got {error}");
    };
    assert_eq!(
        rule.iri.as_ref(),
        Some(&NamedNode::from(format!("{EX}nest").as_str()))
    );
    assert_eq!(rule, depends_on);
    let inferred = infer(
        "RULE :nest { ?x :p <<( ?x :q ?y )>> } WHERE { ?x :q ?y }",
        ":a :q :b .",
    )
    .expect("reads a predicate the head does not write");
    assert_eq!(inferred.len(), 1, "{inferred:?}");
}

/// The neighbour: a recursive rule over a long chain infers no term the store did not
/// hold — every `:connected` object is a chain node — so no term-generating round is
/// counted, and the closure completes in full.
fn a_closure_deeper_than_the_floor_completes() {
    const LENGTH: usize = 300;
    let mut ttl = String::new();
    for index in 0..LENGTH {
        writeln!(ttl, ":n{index} :link :n{} .", index + 1).expect("write to String");
    }
    let inferred = infer(
        "RULE { ?x :connected ?y } WHERE { ?x :link ?y }
         RULE { ?x :connected ?z } WHERE { ?x :link ?y . ?y :connected ?z }",
        &ttl,
    )
    .expect("a closure over a long chain completes");
    assert_eq!(inferred.len(), LENGTH * (LENGTH + 1) / 2);
    assert!(inferred.contains(&[iri("n0"), iri("connected"), iri(&format!("n{LENGTH}"))]));
}

purrdf_testkit::harness_main!(
    governed_inference_preserves_usage_and_distinguishes_stop,
    governed_inference_stops_inside_candidate_and_reject_only_scans,
    governed_limits_keep_the_complete_usage_report,
    grouping_charges_inner_candidates,
    ordered_patterns_retain_premises,
    triple_carrier_runs_the_public_rl_program_without_quad_storage,
    triple_rl_keeps_statement_roles_and_scoped_blank_identity,
    multi_character_terminals_must_be_contiguous,
    declarations_and_rule_blocks_interleave_freely,
    a_declaration_inside_a_rule_or_a_bodiless_rule_is_refused,
    builtins_are_srls_list,
    paths_expand_and_annotations_need_one_triple,
    lang_dir_and_version,
    version_directives_apply_to_the_following_blocks,
    a_negation_sees_only_earlier_variables,
    expression_bases_follow_the_rule_and_its_document,
    group_keys_and_results_join_in_sequence,
    empty_groups_and_aggregate_errors,
    december_scope_and_grammar,
    an_assigned_variable_joins_a_later_pattern,
    a_never_derive_declaration_refuses_the_executed_program,
    an_assigned_blank_node_is_fresh_per_solution,
    independent_guarded_components_preserve_both_blank_mints,
    computed_assignment_values_reach_negative_patterns,
    data_block_blank_nodes_are_standardized_apart,
    a_non_rdf_head_instantiation_is_refused,
    triple_term_dependencies_are_exact,
    a_variable_triple_term_head_is_run_once,
    an_empty_head_generates_nothing,
    stages_are_typed,
    imports_resolve_through_the_callers_resolver,
    check_answers_each_level_and_refuses_by_stage,
    check_resolves_imports_from_the_table,
    numeric_and_boolean_terms,
    a_rule_nesting_triple_terms_every_round_is_refused_by_stratification,
    a_closure_deeper_than_the_floor_completes,
);
