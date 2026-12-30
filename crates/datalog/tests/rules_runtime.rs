// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native/wasm execution of connected and genuinely independent production rules.

use purrdf_datalog::clause::{ClauseAtom, ClauseTerm, DlClause};
use purrdf_datalog::guard::{Guard, GuardCall, GuardEvaluator, GuardRows, NoGuards};
use purrdf_datalog::seminaive::compile;
use purrdf_datalog::seminaive::{DerivationMode, EvalOptions, evaluate_guarded};
use purrdf_datalog::store::RelationStore;
use purrdf_datalog::{dictionary, seminaive};

#[path = "../src/test_support/host_dictionary.rs"]
mod host_dictionary;

struct Distinct;

impl GuardEvaluator for Distinct {
    fn evaluate(
        &self,
        call: &GuardCall<'_>,
    ) -> Result<GuardRows, purrdf_datalog::guard::CallbackError> {
        assert_eq!(call.inputs.len(), 2);
        Ok(if call.inputs[0] == call.inputs[1] {
            Vec::new()
        } else {
            vec![Vec::new()]
        })
    }
}

fn later_partial_delta_keeps_both_productive_anchors() {
    let atom = |s: &str, p: &str, o: &str| {
        ClauseAtom::positive(
            ClauseTerm::var(s),
            format!("https://example.org/{p}"),
            ClauseTerm::var(o),
        )
    };
    let program = compile(vec![
        DlClause::datalog(atom("?x", "p", "?y"), vec![atom("?x", "a", "?y")]),
        DlClause::datalog(atom("?y", "q", "?z"), vec![atom("?y", "b", "?z")]),
        DlClause::datalog(
            atom("?x", "r", "?z"),
            vec![atom("?x", "p", "?y"), atom("?y", "q", "?z")],
        ),
    ])
    .expect("partial-delta fixture compiles");
    let mut input = RelationStore::new();
    for (s, p, o) in [
        ("a", "p", "b"),
        ("b", "q", "c"),
        ("d", "a", "b"),
        ("b", "b", "e"),
    ] {
        input
            .insert(
                &format!("<https://example.org/{s}>"),
                &format!("<https://example.org/{p}>"),
                &format!("<https://example.org/{o}>"),
                RelationStore::DEFAULT_GRAPH,
            )
            .unwrap();
    }
    let evaluation = evaluate_guarded(
        &program,
        input,
        &NoGuards,
        &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
        None,
    )
    .expect("later productive anchors complete");
    let proofs: Vec<_> = evaluation
        .derivations()
        .expect("derivation recording was requested")
        .iter()
        .filter(|proof| proof.rule() == 2)
        .collect();
    assert_eq!(proofs.len(), 4);
    for (s, o) in [("a", "c"), ("d", "c"), ("a", "e"), ("d", "e")] {
        let proof = proofs
            .iter()
            .find(|proof| {
                proof.fact().subject == format!("<https://example.org/{s}>")
                    && proof.fact().object == format!("<https://example.org/{o}>")
            })
            .expect("all old/new combinations survive");
        assert_eq!(proof.sources().len(), 2);
        assert_eq!(proof.sources()[0].predicate, "<https://example.org/p>");
        assert_eq!(proof.sources()[1].predicate, "<https://example.org/q>");
        assert_eq!(proof.sources()[0].subject, proof.fact().subject);
        assert_eq!(proof.sources()[0].object, proof.sources()[1].subject);
        assert_eq!(proof.sources()[1].object, proof.fact().object);
    }
}

fn original_guarded_pair_has_exact_connected_work_and_authored_proofs() {
    const NS: &str = "https://example.invalid/k#";
    let atom = |s: ClauseTerm, p: &str, o: ClauseTerm| ClauseAtom::positive(s, p, o);
    let kind = purrdf_core::vocab::rdf::TYPE;
    let target = format!("{NS}target");
    let rule = DlClause::datalog(
        atom(
            ClauseTerm::var("?v"),
            &format!("{NS}hasTwoSpools"),
            ClauseTerm::literal(format!(
                "\"true\"^^<{}>",
                purrdf_core::datatype::XSD_BOOLEAN
            )),
        ),
        vec![
            atom(
                ClauseTerm::var("?v"),
                kind,
                ClauseTerm::iri(format!("{NS}Vault")),
            ),
            atom(ClauseTerm::var("?v"), &target, ClauseTerm::var("?s1")),
            atom(ClauseTerm::var("?v"), &target, ClauseTerm::var("?s2")),
            atom(
                ClauseTerm::var("?s1"),
                kind,
                ClauseTerm::iri(format!("{NS}Spool")),
            ),
            atom(
                ClauseTerm::var("?s2"),
                kind,
                ClauseTerm::iri(format!("{NS}Spool")),
            ),
        ],
    )
    .with_guards(vec![Guard::filter(
        "?s1 != ?s2",
        vec!["?s1".into(), "?s2".into()],
    )]);
    let program = compile(vec![rule]).expect("original guarded pair compiles");
    for two in [false, true] {
        let mut input = RelationStore::new();
        for i in 0..100 {
            let v = format!("<{NS}v{i}>");
            input
                .insert(
                    &v,
                    &format!("<{kind}>"),
                    &format!("<{NS}Vault>"),
                    RelationStore::DEFAULT_GRAPH,
                )
                .unwrap();
            for suffix in ['a', 'b', 'c'] {
                let s = format!("<{NS}v{i}{suffix}>");
                input
                    .insert(&v, &format!("<{target}>"), &s, RelationStore::DEFAULT_GRAPH)
                    .unwrap();
                let class = if suffix == 'c' || (two && suffix == 'b') {
                    "Spool"
                } else {
                    "Store"
                };
                input
                    .insert(
                        &s,
                        &format!("<{kind}>"),
                        &format!("<{NS}{class}>"),
                        RelationStore::DEFAULT_GRAPH,
                    )
                    .unwrap();
            }
        }
        let evaluation = evaluate_guarded(
            &program,
            input,
            &Distinct,
            &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
            None,
        )
        .expect("unchanged defaults admit the original pair");
        assert_eq!(
            evaluation
                .derivations()
                .expect("derivation recording was requested")
                .len(),
            if two { 100 } else { 0 }
        );
        // The whole frozen store is initially delta, so only the last anchor
        // can have a nonempty OldOnly suffix. Its five connected expansions
        // cost (1+3+1+3+1)N, or (1+3+2+6+4)N with two Spools. The guard's
        // two distinct assignments additionally charge 2N emitted heads.
        assert_eq!(
            evaluation.budget().join_steps(),
            if two { 1800 } else { 900 }
        );
        for proof in evaluation
            .derivations()
            .expect("derivation recording was requested")
        {
            let sources = proof.sources();
            assert_eq!(sources.len(), 5);
            assert_eq!(proof.fact().predicate, format!("<{NS}hasTwoSpools>"));
            assert_eq!(
                proof.fact().object,
                format!("\"true\"^^<{}>", purrdf_core::datatype::XSD_BOOLEAN)
            );
            assert_eq!(sources[0].predicate, format!("<{kind}>"));
            assert_eq!(sources[1].predicate, format!("<{target}>"));
            assert_eq!(sources[2].predicate, format!("<{target}>"));
            assert_eq!(sources[3].predicate, format!("<{kind}>"));
            assert_eq!(sources[4].predicate, format!("<{kind}>"));
            let v = &proof.fact().subject;
            let stem = v.strip_suffix('>').expect("IRI subject");
            assert_eq!(sources[0].subject, *v);
            assert_eq!(sources[0].object, format!("<{NS}Vault>"));
            assert_eq!(sources[1].subject, *v);
            assert_eq!(sources[2].subject, *v);
            assert_eq!(sources[1].object, format!("{stem}b>"));
            assert_eq!(sources[2].object, format!("{stem}c>"));
            assert_eq!(sources[3].subject, sources[1].object);
            assert_eq!(sources[4].subject, sources[2].object);
            assert_eq!(sources[3].object, format!("<{NS}Spool>"));
            assert_eq!(sources[4].object, format!("<{NS}Spool>"));
        }
    }
}

fn connected_rule_restores_all_authored_premises() {
    let atom = |s: ClauseTerm, p: &str, o: ClauseTerm| ClauseAtom::positive(s, p, o);
    let a = "https://example.org/a";
    let edge = "https://example.org/edge";
    let b = "https://example.org/b";
    let program = compile(vec![DlClause::datalog(
        atom(
            ClauseTerm::var("?x"),
            "https://example.org/result",
            ClauseTerm::var("?y"),
        ),
        vec![
            atom(
                ClauseTerm::var("?x"),
                a,
                ClauseTerm::iri("https://example.org/yes"),
            ),
            atom(ClauseTerm::var("?x"), edge, ClauseTerm::var("?y")),
            atom(
                ClauseTerm::var("?y"),
                b,
                ClauseTerm::iri("https://example.org/yes"),
            ),
        ],
    )])
    .expect("connected fixture compiles");
    let mut input = RelationStore::new();
    for i in 0..100 {
        let x = format!("<https://example.org/x{i}>");
        let y = format!("<https://example.org/y{i}>");
        input
            .insert(
                &x,
                &format!("<{a}>"),
                "<https://example.org/yes>",
                RelationStore::DEFAULT_GRAPH,
            )
            .unwrap();
        input
            .insert(&x, &format!("<{edge}>"), &y, RelationStore::DEFAULT_GRAPH)
            .unwrap();
        input
            .insert(
                &y,
                &format!("<{b}>"),
                "<https://example.org/yes>",
                RelationStore::DEFAULT_GRAPH,
            )
            .unwrap();
    }
    let evaluation = evaluate_guarded(
        &program,
        input,
        &NoGuards,
        &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
        None,
    )
    .expect("unchanged target defaults admit linear connected work");
    assert_eq!(
        evaluation
            .derivations()
            .expect("derivation recording was requested")
            .len(),
        100
    );
    // All seeds are new in round one. The first two decompositions have empty
    // OldOnly suffixes and are skipped; Full/Full/Delta admits 3N frames.
    // Round two's result delta addresses none of the three body predicates.
    assert_eq!(evaluation.budget().join_steps(), 300);
    for proof in evaluation
        .derivations()
        .expect("derivation recording was requested")
    {
        let sources = proof.sources();
        assert_eq!(sources.len(), 3);
        assert_eq!(sources[0].predicate, format!("<{a}>"));
        assert_eq!(sources[1].predicate, format!("<{edge}>"));
        assert_eq!(sources[2].predicate, format!("<{b}>"));
        assert_eq!(sources[0].subject, proof.fact().subject);
        assert_eq!(sources[1].subject, proof.fact().subject);
        assert_eq!(sources[1].object, proof.fact().object);
        assert_eq!(sources[2].subject, proof.fact().object);
    }
}

fn independent_head_projects_without_cartesian_work() {
    let atom = |v: &str, p: &str| {
        ClauseAtom::positive(
            ClauseTerm::var(v),
            p,
            ClauseTerm::iri("https://example.org/yes"),
        )
    };
    let program = compile(vec![DlClause::datalog(
        atom("?x", "https://example.org/result"),
        vec![
            atom("?y", "https://example.org/b"),
            atom("?x", "https://example.org/a"),
        ],
    )])
    .expect("independent fixture compiles");
    let mut input = RelationStore::new();
    for i in 0..100 {
        for p in ["a", "b"] {
            input
                .insert(
                    &format!("<https://example.org/x{i:03}>"),
                    &format!("<https://example.org/{p}>"),
                    "<https://example.org/yes>",
                    RelationStore::DEFAULT_GRAPH,
                )
                .unwrap();
        }
    }
    let evaluation = evaluate_guarded(
        &program,
        input,
        &NoGuards,
        &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
        None,
    )
    .expect("unchanged target defaults admit additive factors");
    assert_eq!(
        evaluation
            .derivations()
            .expect("derivation recording was requested")
            .len(),
        100
    );
    assert_eq!(evaluation.budget().join_steps(), 300);
    for proof in evaluation
        .derivations()
        .expect("derivation recording was requested")
    {
        assert_eq!(proof.sources().len(), 2);
        assert_eq!(proof.sources()[0].subject, "<https://example.org/x000>");
        assert_eq!(proof.sources()[0].predicate, "<https://example.org/b>");
        assert_eq!(proof.sources()[1].subject, proof.fact().subject);
        assert_eq!(proof.sources()[1].predicate, "<https://example.org/a>");
    }
}

fn recursive_factor_preserves_authored_proofs_and_typed_limits() {
    use purrdf_datalog::seminaive::{BudgetResource, EvalError};

    let reach = "https://example.org/reach";
    let edge = "https://example.org/edge";
    let condition = "https://example.org/condition";
    let node = |index| format!("<https://example.org/node{index}>");
    let program = compile(vec![DlClause::datalog(
        ClauseAtom::positive(ClauseTerm::var("?x"), reach, ClauseTerm::var("?z")),
        vec![
            ClauseAtom::positive(ClauseTerm::var("?x"), reach, ClauseTerm::var("?y")),
            ClauseAtom::positive(ClauseTerm::var("?y"), edge, ClauseTerm::var("?z")),
            ClauseAtom::positive(
                ClauseTerm::iri("https://example.org/enabled"),
                condition,
                ClauseTerm::iri("https://example.org/value"),
            ),
        ],
    )])
    .expect("recursive factor compiles");
    let mut input = RelationStore::new();
    input
        .insert(
            "<https://example.org/enabled>",
            &format!("<{condition}>"),
            "<https://example.org/value>",
            RelationStore::DEFAULT_GRAPH,
        )
        .unwrap();
    const N: usize = 16;
    for index in 0..N - 1 {
        for predicate in [reach, edge] {
            input
                .insert(
                    &node(index),
                    &format!("<{predicate}>"),
                    &node(index + 1),
                    RelationStore::DEFAULT_GRAPH,
                )
                .unwrap();
        }
    }
    let reference = evaluate_guarded(
        &program,
        input.clone(),
        &NoGuards,
        &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
        None,
    )
    .expect("default limits admit recursion");
    assert_eq!(
        reference
            .derivations()
            .expect("derivation recording was requested")
            .len(),
        (N - 1) * (N - 2) / 2
    );
    assert_eq!(
        reference.facts().row_count(),
        input.row_count()
            + reference
                .derivations()
                .expect("derivation recording was requested")
                .len()
    );
    for start in 0..N - 2 {
        for end in start + 2..N {
            let proof = reference
                .derivations()
                .expect("derivation recording was requested")
                .iter()
                .find(|proof| {
                    proof.fact().subject == node(start) && proof.fact().object == node(end)
                })
                .expect("every inferred chain pair has a proof");
            assert_eq!(proof.rule(), 0);
            assert_eq!(proof.fact().predicate, format!("<{reach}>"));
            assert_eq!(proof.fact().graph, RelationStore::DEFAULT_GRAPH);
            let sources = proof.sources();
            assert_eq!(sources.len(), 3);
            for (source, subject, predicate, object) in [
                (&sources[0], node(start), reach, node(end - 1)),
                (&sources[1], node(end - 1), edge, node(end)),
                (
                    &sources[2],
                    "<https://example.org/enabled>".into(),
                    condition,
                    "<https://example.org/value>".into(),
                ),
            ] {
                assert_eq!(source.subject, subject);
                assert_eq!(source.predicate, format!("<{predicate}>"));
                assert_eq!(source.object, object);
                assert_eq!(source.graph, RelationStore::DEFAULT_GRAPH);
            }
        }
    }
    let expected = reference.budget().join_steps();
    let exact = evaluate_guarded(
        &program,
        input.clone(),
        &NoGuards,
        &EvalOptions::default()
            .with_derivation_mode(DerivationMode::Record)
            .with_max_join_steps(expected),
        None,
    )
    .expect("exact credits admit partial factor rounds");
    assert_eq!(
        exact.facts().facts_sorted(),
        reference.facts().facts_sorted()
    );
    assert_eq!(
        exact
            .derivations()
            .expect("derivation recording was requested"),
        reference
            .derivations()
            .expect("derivation recording was requested")
    );
    assert_eq!(exact.budget().join_steps(), expected);
    assert_eq!(
        exact.budget().stored_facts(),
        reference.budget().stored_facts()
    );
    for ceiling in [0, expected - 1] {
        let error = evaluate_guarded(
            &program,
            input.clone(),
            &NoGuards,
            &EvalOptions::default()
                .with_derivation_mode(DerivationMode::Record)
                .with_max_join_steps(ceiling),
            None,
        )
        .expect_err("insufficient credits refuse without a partial result");
        let EvalError::BudgetExhausted { resource, report } = error else {
            panic!("{error:?}");
        };
        assert_eq!(resource, BudgetResource::JoinSteps);
        assert_eq!(report.join_steps(), ceiling + 1);
    }
}

fn public_host_guarded_evidence_fixpoint_retains_ids_and_first_source_error() {
    use host_dictionary::{HostDictionary, SourceLost, evidence_scope};
    use purrdf_core::evidence::{
        EvidenceRecord, Frame, Information, InformationMap, SearchCompleteness,
    };
    use purrdf_datalog::guard::CallbackError;
    use purrdf_datalog::id::RowId;
    use purrdf_datalog::seminaive::{EvalError, evaluate_evidenced};
    use purrdf_lex::allocation::Resident;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    const P: &str = "https://example.org/p";
    const Q: &str = "https://example.org/q";
    const R: &str = "https://example.org/r";
    let atom =
        |s: &str, p: &str, o: &str| ClauseAtom::positive(ClauseTerm::var(s), p, ClauseTerm::var(o));
    const TRIPLE: u64 = 0xa000_0000_1234_5678;
    struct Producer {
        fail: bool,
        calls: AtomicUsize,
    }
    impl GuardEvaluator<HostDictionary> for Producer {
        fn evaluate(
            &self,
            call: &GuardCall<'_, HostDictionary>,
        ) -> Result<GuardRows<u64>, CallbackError<SourceLost>> {
            call.evaluate_lexical(|inputs| {
                self.calls.fetch_add(1, Ordering::Relaxed);
                assert_eq!(inputs, ["triple", "value"]);
                assert_eq!(call.model.interner().pins.load(Ordering::Relaxed), 2);
                if self.fail {
                    call.model.interner().lost.store(true, Ordering::Relaxed);
                    return Err(CallbackError::Source(SourceLost(17)));
                }
                Ok(vec![vec!["output".into()]])
            })
        }
    }
    let exe = compile(vec![
        DlClause::datalog(atom("?s", Q, "?out"), vec![atom("?s", P, "?o")]).with_guards(vec![
            Guard::assign("produce", vec!["?s".into(), "?o".into()], "?out"),
        ]),
        DlClause::datalog(atom("?s", R, "?o"), vec![atom("?s", Q, "?o")]),
    ])
    .unwrap();
    for (information, fail) in [
        (Information::Supported, false),
        (Information::Opposed, false),
        (Information::Opposed, true),
    ] {
        let mut store = RelationStore::with_dictionary(HostDictionary {
            surfaces: [
                (TRIPLE, "triple".into()),
                (u64::MAX, "value".into()),
                (7, format!("<{P}>")),
                (9, format!("<{Q}>")),
                (11, format!("<{R}>")),
                (12, "output".into()),
                (1, String::new()),
            ]
            .into_iter()
            .collect(),
            resolves: AtomicUsize::new(0),
            lookups: AtomicUsize::new(0),
            lost: AtomicBool::new(false),
            lose_after_lookup: AtomicBool::new(false),
            pins: AtomicUsize::new(0),
            refuse_after_interned: AtomicBool::new(false),
            extra_terms: 0,
        });
        store.insert_ids([TRIPLE, 7, u64::MAX, 1]).unwrap().unwrap();
        let mut rows = purrdf_datalog::evidence::DerivationEvidence::with_admission(1, Resident);
        if information != Information::Supported {
            rows.seed(RowId::from_index(0).unwrap(), |memory| {
                EvidenceRecord::from_parts(
                    &InformationMap::uniform(information),
                    SearchCompleteness::Complete,
                    &Frame::actual(),
                    &[],
                    &[],
                    memory,
                )
            })
            .unwrap();
        }
        let producer = Producer {
            fail,
            calls: AtomicUsize::new(0),
        };
        let result = evaluate_evidenced(
            &exe,
            store,
            &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
            &producer,
            None,
            rows,
            evidence_scope(),
        );
        if fail {
            let Err(error) = result else {
                panic!("original source failure must refuse the model")
            };
            assert_eq!(error, EvalError::Source(SourceLost(17)));
            assert_eq!(
                std::error::Error::source(&error)
                    .unwrap()
                    .downcast_ref::<SourceLost>(),
                Some(&SourceLost(17))
            );
        } else {
            let result = result.unwrap();
            assert_eq!(result.evaluation.facts().row_count(), 3);
            assert_eq!(
                result
                    .evaluation
                    .derivations()
                    .expect("derivation recording was requested")
                    .len(),
                2
            );
            assert_eq!(result.evidence.row_count(), 3);
            for (row, ids) in result.evaluation.facts().rows_from(1) {
                assert_eq!(ids[0], TRIPLE);
                assert!(matches!(ids[1], 9 | 11));
                assert_eq!([ids[2], ids[3]], [12, 1]);
                assert_eq!(
                    result
                        .evidence
                        .record(row)
                        .unwrap()
                        .information()
                        .fallback(),
                    information
                );
            }
            assert_eq!(
                result
                    .evaluation
                    .facts()
                    .interner()
                    .pins
                    .load(Ordering::Relaxed),
                0
            );
            assert_eq!(result.evaluation.budget().generated_terms(), 0);
        }
        assert_eq!(producer.calls.load(Ordering::Relaxed), 1);
    }
}

fn triple_compiler_preserves_static_arity_and_original_admission() {
    use purrdf_datalog::admission::{
        AdmissionRefusal, DeclarationLayer, DeclarationSource, NeverDeriveDeclarations,
    };
    use purrdf_datalog::cache::{PlanCache, canonical_rule_hash};
    use purrdf_datalog::proof::{EvaluationProofs, ProofArena, ProofContext};
    use purrdf_datalog::schedule::{
        NoHooks, compile_scheduled, evaluate_scheduled, stratify_rules,
    };
    use purrdf_datalog::seminaive::{EvalError, compile_with_declarations};
    use purrdf_datalog::store::{Arity, StoreShape, TermInterner};

    let atom = |s: &str, p: &str, o: &str| {
        ClauseAtom::triple(ClauseTerm::var(s), ClauseTerm::iri(p), ClauseTerm::var(o))
    };
    let predicate = "https://example.org/transitive";
    let rule = DlClause::datalog(
        atom("?s", predicate, "?o"),
        vec![atom("?s", predicate, "?m"), atom("?m", predicate, "?o")],
    );
    let rules = vec![rule];
    let program = compile(rules.clone()).unwrap();
    let (rule, plan) = program.rule_entry(0);
    assert_eq!(rule.body()[0].terms().len(), 3);
    assert_eq!(plan.variables(), &["?s", "?m", "?o"]);
    for operator in plan.operators() {
        assert_eq!(operator.shape().positions().len(), 3);
        assert_eq!(operator.shape().adornment().arity(), 3);
        assert!(operator.shape().addresses_one_partition());
    }
    assert_eq!(
        size_of::<ClauseAtom<4>>() - size_of::<ClauseAtom<3>>(),
        size_of::<ClauseTerm>()
    );
    let quad = DlClause::datalog(
        ClauseAtom::positive(ClauseTerm::var("?s"), predicate, ClauseTerm::var("?o")),
        rules[0]
            .body()
            .iter()
            .map(|atom| {
                ClauseAtom::quad(
                    atom.subject().clone(),
                    atom.predicate().clone(),
                    atom.object().clone(),
                    ClauseTerm::DefaultGraph,
                )
            })
            .collect(),
    );
    assert_ne!(
        canonical_rule_hash(&rules),
        canonical_rule_hash(std::slice::from_ref(&quad))
    );
    let mut triple_input =
        RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    let mut quad_input = RelationStore::new();
    let p = format!("<{predicate}>");
    for (s, o) in [("a", "b"), ("b", "c"), ("c", "d"), ("e", "b")] {
        triple_input.insert_row([s, &p, o]).unwrap();
        quad_input
            .insert(s, &p, o, RelationStore::DEFAULT_GRAPH)
            .unwrap();
    }
    let triples = evaluate_guarded(
        &program,
        triple_input.clone(),
        &NoGuards,
        &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
        None,
    )
    .unwrap();
    let quads = evaluate_guarded(
        &compile(vec![quad]).unwrap(),
        quad_input,
        &NoGuards,
        &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
        None,
    )
    .unwrap();
    assert_eq!(triples.facts().row_count(), 9);
    assert_eq!(triples.facts().partition_count(), 1);
    assert!(triples.facts().interner().lookup("").is_none());
    assert_eq!(
        triples
            .facts()
            .facts_sorted()
            .iter()
            .map(|fact| Arity::<3>::fact_terms(fact).map(str::to_owned))
            .collect::<Vec<_>>(),
        quads
            .facts()
            .facts_sorted()
            .into_iter()
            .map(|fact| [fact.subject, fact.predicate, fact.object])
            .collect::<Vec<_>>()
    );
    assert_eq!(
        triples
            .derivations()
            .expect("derivation recording was requested")
            .len(),
        quads
            .derivations()
            .expect("derivation recording was requested")
            .len()
    );
    for (triple, quad) in triples
        .derivations()
        .expect("derivation recording was requested")
        .iter()
        .zip(
            quads
                .derivations()
                .expect("derivation recording was requested"),
        )
    {
        assert_eq!(triple.rule(), quad.rule());
        assert_eq!(triple.proof_height(), quad.proof_height());
        assert_eq!(triple.sources().len(), 2);
        for (actual, expected) in triple.sources().iter().zip(quad.sources()) {
            assert_eq!(
                Arity::<3>::fact_terms(actual),
                [
                    expected.subject.as_str(),
                    expected.predicate.as_str(),
                    expected.object.as_str()
                ]
            );
        }
    }
    let proofs = EvaluationProofs::of(&triples).unwrap();
    let context = ProofContext::new(&rules, &triple_input, triples.facts());
    for (fact, root) in proofs.roots() {
        assert_eq!(&proofs.arena().check(*root, &context).unwrap(), fact);
        let bytes = proofs.arena().encode(*root);
        let (decoded, decoded_root) = ProofArena::<3>::decode(&bytes).unwrap();
        assert_eq!(decoded.encode(decoded_root), bytes);
        assert_eq!(decoded.digest(decoded_root), proofs.arena().digest(*root));
        assert_eq!(&decoded.check(decoded_root, &context).unwrap(), fact);
        assert!(ProofArena::<4>::decode(&bytes).is_err());
    }
    let chase = purrdf_datalog::chase::chase(&rules, triple_input.clone()).unwrap();
    assert_eq!(chase.facts().facts_sorted(), triples.facts().facts_sorted());
    let mut cache = PlanCache::<3>::new(2);
    let cold = cache.get_or_compile("https://example.org/contract", rules.clone());
    assert!(!cold.cache_hit());
    assert!(cold.plan().is_ok());
    let warm = cache.get_or_compile("https://example.org/contract", rules.clone());
    assert!(warm.cache_hit());
    assert_eq!(warm.planning_units(), 0);
    let schedule = stratify_rules(&rules, &[false]).unwrap();
    let scheduled = compile_scheduled(rules.clone(), schedule).unwrap();
    assert_eq!(scheduled.rules(), rules);
    let scheduled_result = evaluate_scheduled(
        &scheduled,
        triple_input,
        &NoGuards,
        &mut NoHooks,
        &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
        None,
    )
    .unwrap();
    assert_eq!(
        scheduled_result.facts().facts_sorted(),
        triples.facts().facts_sorted()
    );
    assert_eq!(
        scheduled_result
            .derivations()
            .expect("derivation recording was requested"),
        triples
            .derivations()
            .expect("derivation recording was requested")
    );
    let mut declarations = NeverDeriveDeclarations::default();
    declarations.declare(
        predicate.into(),
        DeclarationSource {
            layer: DeclarationLayer::StoreProfile,
            identity: "https://example.org/authority".into(),
        },
    );
    assert!(matches!(
        compile_with_declarations(rules, &declarations),
        Err(EvalError::NeverDerive(
            AdmissionRefusal::ProtectedHead { .. }
        ))
    ));
    assert!(matches!(
        compile(vec![DlClause::datalog(
            atom("?unbound", predicate, "?o"),
            vec![atom("?s", predicate, "?o")]
        )]),
        Err(EvalError::UnboundHeadVariable { .. })
    ));
}

fn triple_base_authority_survives_data_growth_and_layer_retraction() {
    use purrdf_datalog::cache::canonical_rule_hash;
    use purrdf_datalog::guard::{CallbackError, Negation, NoGuards};
    use purrdf_datalog::proof::{EvaluationProofs, ProofContext};
    use purrdf_datalog::schedule::{
        Layer, LayerHooks, NoHooks, Schedule, compile_scheduled, evaluate_scheduled, stratify_rules,
    };
    use purrdf_datalog::seminaive::{BudgetResource, EvalError};
    use purrdf_datalog::store::{Fact, TermInterner};

    struct WithdrawOriginal;
    impl LayerHooks<3> for WithdrawOriginal {
        fn retract(
            &mut self,
            layer: usize,
            _: &RelationStore<TermInterner, 3>,
            _: &[Fact<()>],
        ) -> Result<Vec<Fact<()>>, CallbackError> {
            Ok(if layer == 0 {
                vec![Fact {
                    subject: "a".into(),
                    predicate: "p".into(),
                    object: "b".into(),
                    graph: (),
                }]
            } else {
                Vec::new()
            })
        }
    }
    let atom = |s: &str, p: &str, o: &str| {
        ClauseAtom::triple(
            ClauseTerm::var(s),
            ClauseTerm::literal(p),
            ClauseTerm::var(o),
        )
    };
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    input.insert_row(["a", "p", "b"]).unwrap();
    let missing_base = input.clone();
    input = input.with_base_snapshot().unwrap();
    // DATA is visible to ordinary patterns but not to WHERE DATA.
    input.insert_row(["c", "p", "d"]).unwrap();
    let rules = vec![
        DlClause::datalog(
            ClauseAtom::triple(
                ClauseTerm::literal("b"),
                ClauseTerm::literal("p"),
                ClauseTerm::literal("e"),
            ),
            Vec::new(),
        ),
        DlClause::datalog(
            atom("?s", "q", "?o"),
            vec![atom("?s", "p", "?o").from_base()],
        ),
        DlClause::datalog(atom("?s", "r", "?o"), vec![atom("?s", "p", "?o")]),
        DlClause::datalog(
            atom("?s", "n", "?o"),
            vec![
                atom("?s", "p", "?o"),
                atom("?s", "p", "?o").from_base().into_negated(),
            ],
        ),
        DlClause::datalog(atom("?s", "g", "?o"), vec![atom("?s", "p", "?o")]).with_negations(vec![
            Negation::new(vec![atom("?s", "p", "?o").from_base()], Vec::new()),
        ]),
    ];
    let same_evaluation_read =
        DlClause::datalog(atom("?s", "q", "?o"), vec![atom("?s", "p", "?o")]);
    assert_ne!(
        canonical_rule_hash(&rules[1..2]),
        canonical_rule_hash(&[same_evaluation_read])
    );
    assert!(matches!(
        compile(vec![rules[1].clone()]),
        Err(EvalError::BaseReadRequiresSchedule { rule: 0 })
    ));
    // A closed Base read does not acquire a recursive dependency on model writes.
    let base_negative = DlClause::datalog(
        atom("?s", "p", "?o"),
        vec![
            atom("?s", "p", "?o").from_base(),
            atom("?s", "p", "?o").from_base().into_negated(),
        ],
    );
    assert!(stratify_rules(&[base_negative], &[false]).is_ok());
    let schedule = Schedule::new(vec![
        Layer::new(vec![vec![0]], Vec::new()),
        Layer::new(vec![vec![1, 2, 3, 4]], Vec::new()),
    ]);
    let program = compile_scheduled(rules.clone(), schedule).unwrap();
    let budget_program = compile_scheduled(
        vec![rules[0].clone()],
        Schedule::new(vec![Layer::new(vec![vec![0]], Vec::new())]),
    )
    .unwrap();
    let initial_term_bytes = input.interner().byte_len() + missing_base.interner().byte_len();
    assert!(input.interner().lookup("e").is_none());
    let refused = evaluate_scheduled(
        &budget_program,
        input.clone(),
        &NoGuards,
        &mut NoHooks,
        &EvalOptions::default()
            .with_derivation_mode(DerivationMode::Record)
            .with_max_stored_facts(3),
        None,
    );
    let Err(EvalError::BudgetExhausted {
        resource: BudgetResource::StoredFacts,
        report,
    }) = refused
    else {
        panic!("the retained base and projected fact exceed the limit");
    };
    assert_eq!(report.stored_facts(), 3);
    assert_eq!(report.observed_stored_facts(), 4);
    assert_eq!(
        report.generated_terms(),
        0,
        "refusal precedes sink interning"
    );
    assert_eq!(report.term_arena_bytes(), initial_term_bytes);
    let admitted = evaluate_scheduled(
        &budget_program,
        input.clone(),
        &NoGuards,
        &mut NoHooks,
        &EvalOptions::default()
            .with_derivation_mode(DerivationMode::Record)
            .with_max_stored_facts(4),
        None,
    )
    .expect("the exact retained-row boundary admits the fact");
    assert_eq!(admitted.budget().stored_facts(), 4);
    assert_eq!(admitted.budget().generated_terms(), 1);
    assert!(admitted.facts().contains_row(["b", "p", "e"]));
    assert!(matches!(
        evaluate_scheduled(
            &program,
            missing_base,
            &NoGuards,
            &mut WithdrawOriginal,
            &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
            None
        ),
        Err(EvalError::MissingBase { rule: 1 })
    ));
    let result = evaluate_scheduled(
        &program,
        input.clone(),
        &NoGuards,
        &mut WithdrawOriginal,
        &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
        None,
    )
    .unwrap();
    let model = result.facts();
    assert!(!model.contains_row(["a", "p", "b"]));
    let original_survivor = input.rows_from(1).next().unwrap();
    assert_eq!(
        model
            .rows_from(0)
            .find(|(row, _)| *row == original_survivor.0),
        Some(original_survivor),
        "the actual layer retraction preserves the original survivor handle and cells"
    );
    for term in ["a", "p", "b", "c", "d"] {
        assert_eq!(model.term_id(term), input.term_id(term));
    }
    assert!(model.contains_row(["a", "q", "b"]));
    assert!(!model.contains_row(["c", "q", "d"]));
    assert!(!model.contains_row(["b", "q", "e"]));
    for predicate in ["r", "n", "g"] {
        assert!(model.contains_row(["c", predicate, "d"]));
        assert!(model.contains_row(["b", predicate, "e"]));
        assert!(!model.contains_row(["a", predicate, "b"]));
    }
    assert_eq!(model.row_count(), 9);
    assert_eq!(model.row_slots(), 10);
    // Ten retained model slots (one vacant) plus the immutable base's one slot.
    assert_eq!(result.budget().stored_facts(), 11);
    assert!(model.interner().lookup("").is_none());
    let base_derivation = result
        .derivations()
        .expect("derivation recording was requested")
        .iter()
        .find(|d| d.fact().predicate == "q")
        .unwrap();
    assert_eq!(base_derivation.proof_height(), 1);
    assert_eq!(base_derivation.sources()[0].subject, "a");
    let proofs = EvaluationProofs::of(&result).unwrap();
    let context = ProofContext::new(&rules, &input, model);
    let (fact, root) = proofs
        .roots()
        .iter()
        .find(|(fact, _)| fact.predicate == "q")
        .unwrap();
    assert_eq!(&proofs.arena().check(*root, &context).unwrap(), fact);
}

fn triple_negated_base_preserves_seminaive_work_and_limits() {
    use purrdf_datalog::guard::{Negation, NoGuards};
    use purrdf_datalog::schedule::{
        Layer, NoHooks, Schedule, compile_scheduled, evaluate_scheduled,
    };
    use purrdf_datalog::store::TermInterner;

    fn filtered_rule<const N: usize>(
        head: ClauseAtom<N>,
        mut body: Vec<ClauseAtom<N>>,
        absent: ClauseAtom<N>,
        grouped: bool,
    ) -> DlClause<N> {
        let negations = if grouped {
            vec![Negation::new(vec![absent], Vec::new())]
        } else {
            body.push(absent.into_negated());
            Vec::new()
        };
        DlClause::datalog(head, body).with_negations(negations)
    }

    const NODES: usize = 12;
    for grouped in [false, true] {
        let (s, m, o) = (
            ClauseTerm::var("?s"),
            ClauseTerm::var("?m"),
            ClauseTerm::var("?o"),
        );
        let triple_rule = filtered_rule(
            ClauseAtom::triple(s.clone(), ClauseTerm::iri("urn:path"), o.clone()),
            vec![
                ClauseAtom::triple(s.clone(), ClauseTerm::iri("urn:path"), m.clone()),
                ClauseAtom::triple(m.clone(), ClauseTerm::iri("urn:path"), o.clone()),
            ],
            ClauseAtom::triple(s.clone(), ClauseTerm::iri("urn:blocked"), o.clone()).from_base(),
            grouped,
        );
        let quad_rule = filtered_rule(
            ClauseAtom::positive(s.clone(), "urn:path", o.clone()),
            vec![
                ClauseAtom::positive(s.clone(), "urn:path", m.clone()),
                ClauseAtom::positive(m, "urn:path", o.clone()),
            ],
            ClauseAtom::quad(
                s,
                ClauseTerm::iri("urn:blocked"),
                o,
                ClauseTerm::iri("urn:base"),
            ),
            grouped,
        );
        let schedule = Schedule::new(vec![Layer::new(Vec::new(), vec![vec![0]])]);
        let triple_program = compile_scheduled(vec![triple_rule], schedule.clone()).unwrap();
        let quad_program = compile_scheduled(vec![quad_rule], schedule).unwrap();
        let mut compact =
            RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default())
                .with_base_snapshot()
                .unwrap();
        let mut quad = RelationStore::new();
        for index in 0..NODES - 1 {
            let subject = format!("<urn:node{index}>");
            let object = format!("<urn:node{}>", index + 1);
            compact
                .insert_row([&subject, "<urn:path>", &object])
                .unwrap();
            quad.insert(
                &subject,
                "<urn:path>",
                &object,
                RelationStore::DEFAULT_GRAPH,
            )
            .unwrap();
        }
        let reference = evaluate_scheduled(
            &quad_program,
            quad,
            &NoGuards,
            &mut NoHooks,
            &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
            None,
        )
        .unwrap();
        let expected_steps = reference.budget().join_steps();
        let actual = evaluate_scheduled(
            &triple_program,
            compact,
            &NoGuards,
            &mut NoHooks,
            &EvalOptions::default()
                .with_derivation_mode(DerivationMode::Record)
                .with_max_join_steps(expected_steps),
            None,
        )
        .expect("immutable negative filters retain the quad semi-naive work bound");
        assert_eq!(actual.budget().join_steps(), expected_steps);
        assert_eq!(actual.facts().row_count(), NODES * (NODES - 1) / 2);
        assert_eq!(actual.facts().row_count(), reference.facts().row_count());
        for start in 0..NODES - 1 {
            for end in start + 1..NODES {
                assert!(actual.facts().contains_row([
                    &format!("<urn:node{start}>"),
                    "<urn:path>",
                    &format!("<urn:node{end}>"),
                ]));
            }
        }
    }
}

fn triple_no_output_runs_the_body_without_fabricating_a_fact() {
    use purrdf_datalog::cache::canonical_rule_hash;
    use purrdf_datalog::clause::HeadForm;
    use purrdf_datalog::schedule::{
        Layer, NoHooks, Schedule, compile_scheduled, evaluate_scheduled,
    };
    use purrdf_datalog::seminaive::EvalError;
    use purrdf_datalog::store::TermInterner;

    let body = vec![ClauseAtom::triple(
        ClauseTerm::var("?s"),
        ClauseTerm::literal("p"),
        ClauseTerm::var("?o"),
    )];
    let rule = DlClause::no_output(body.clone());
    let logical_false = DlClause::<3>::new(Vec::new(), Vec::new(), body);
    assert_eq!(rule.head_form(), HeadForm::NoOutput);
    assert_ne!(
        canonical_rule_hash(std::slice::from_ref(&rule)),
        canonical_rule_hash(std::slice::from_ref(&logical_false))
    );
    assert!(matches!(
        compile(vec![rule.clone()]),
        Err(EvalError::NonDatalogHead {
            form: HeadForm::NoOutput,
            ..
        })
    ));
    let schedule = Schedule::new(vec![Layer::new(vec![vec![0]], Vec::new())]);
    let program = compile_scheduled(vec![rule.clone()], schedule.clone()).unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    input.insert_row(["a", "p", "b"]).unwrap();
    let result = evaluate_scheduled(
        &program,
        input.clone(),
        &NoGuards,
        &mut NoHooks,
        &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
        None,
    )
    .unwrap();
    assert_eq!(result.facts().facts_sorted(), input.facts_sorted());
    assert_eq!(
        result
            .derivations()
            .expect("derivation recording was requested"),
        []
    );
    assert_eq!(result.facts().interner().len(), 3);
    assert!(matches!(
        evaluate_scheduled(
            &program,
            input.clone(),
            &NoGuards,
            &mut NoHooks,
            &EvalOptions::default()
                .with_derivation_mode(DerivationMode::Record)
                .with_max_join_steps(0),
            None,
        ),
        Err(EvalError::BudgetExhausted { .. })
    ));
    let guarded = rule.with_guards(vec![Guard::filter("must-run", vec!["?s".into()])]);
    let program = compile_scheduled(vec![guarded], schedule).unwrap();
    assert!(matches!(
        evaluate_scheduled(
            &program, input, &NoGuards, &mut NoHooks, &EvalOptions::default().with_derivation_mode(DerivationMode::Record), None,
        ),
        Err(EvalError::Guard { guard, .. }) if guard == "must-run"
    ));
}

fn triple_store_has_predicate_only_keys_and_transactional_original_ids() {
    use host_dictionary::{HostDictionary, SourceLost};
    use purrdf_datalog::dictionary::{DictionaryError, DictionaryTerm};
    use purrdf_datalog::store::{Arity, ShapeFact, StoreKey, StoreShape, TermInterner};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    assert_eq!(size_of::<StoreKey<u64, 3>>(), size_of::<u64>());
    assert_eq!(size_of::<StoreKey<u64, 4>>(), 2 * size_of::<u64>());
    assert_eq!(size_of::<ShapeFact<3>>(), 3 * size_of::<String>());
    assert_eq!(size_of::<ShapeFact<4>>(), 4 * size_of::<String>());
    let mut triples = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    for row in [["a", "p", "b"], ["b", "p", "c"], ["a", "p", "b"]] {
        triples
            .insert_terms(row.map(DictionaryTerm::Surface))
            .unwrap();
    }
    assert_eq!(triples.row_count(), 2);
    assert_eq!(triples.partition_count(), 1);
    assert_eq!(triples.interner().len(), 4);
    assert!(triples.interner().lookup("").is_none());
    assert_eq!(triples.interner().lookup("p").unwrap().index(), 0);
    let rows = triples
        .rows_from(0)
        .map(|(_, row)| row.map(|id| triples.interner().resolve(id)))
        .collect::<Vec<_>>();
    assert_eq!(rows, [["a", "p", "b"], ["b", "p", "c"]]);
    let facts = triples.facts_sorted();
    assert_eq!(
        facts.iter().map(Arity::<3>::fact_terms).collect::<Vec<_>>(),
        rows
    );
    let partition = triples.partitions_for([None; 3]).next().unwrap();
    assert_eq!(partition.row_count(), 2);
    let predicate = partition.predicate();
    assert_eq!(
        triples
            .partition_for(&[None, Some(predicate), None])
            .unwrap()
            .id(),
        partition.id()
    );

    const P: u64 = 0xf000_0000_0000_0007;
    const S: u64 = 0xa000_0000_1234_5678;
    let dictionary = HostDictionary {
        surfaces: std::iter::once((P, "<https://example.org/p>".into())).collect(),
        extra_terms: 0,
        resolves: AtomicUsize::default(),
        lookups: AtomicUsize::default(),
        lost: AtomicBool::default(),
        lose_after_lookup: AtomicBool::default(),
        pins: AtomicUsize::default(),
        refuse_after_interned: AtomicBool::new(false),
    };
    let mut host = RelationStore::<_, 3>::with_dictionary(dictionary);
    host.insert_ids([S, P, 0]).unwrap().unwrap();
    assert!(host.insert_ids([S, P, 0]).unwrap().is_none());
    assert_eq!(host.rows_from(0).next().unwrap().1, [S, P, 0]);
    assert_eq!(host.interner().pins.load(Ordering::Relaxed), 0);
    host.interner().lost.store(true, Ordering::Relaxed);
    assert!(matches!(
        host.insert_ids([0, P, S]),
        Err(DictionaryError::Source(SourceLost(99)))
    ));
    assert_eq!(host.row_count(), 1);
}

fn model_only_and_recorded_models_have_explicit_evidence_and_equal_counts() {
    use purrdf_datalog::proof::{EvaluationProofs, ProofContext, ProofError};
    use purrdf_datalog::seminaive::Executable;

    let atom = |predicate: &str| {
        ClauseAtom::positive(ClauseTerm::var("?s"), predicate, ClauseTerm::var("?o"))
    };
    let rules = vec![DlClause::datalog(
        atom("https://example.org/q"),
        vec![atom("https://example.org/p")],
    )];
    let program: Executable = compile(rules.clone()).unwrap();
    let mut input = RelationStore::new();
    input
        .insert(
            "a",
            "<https://example.org/p>",
            "b",
            RelationStore::DEFAULT_GRAPH,
        )
        .unwrap();
    let model = seminaive::evaluate(&program, input.clone()).unwrap();
    assert!(model.derivations().is_none());
    assert!(matches!(
        EvaluationProofs::of(&model),
        Err(ProofError::DerivationsNotRecorded)
    ));
    let recorded = evaluate_guarded(
        &program,
        input.clone(),
        &NoGuards,
        &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
        None,
    )
    .unwrap();
    assert_eq!(
        model.facts().facts_sorted(),
        recorded.facts().facts_sorted()
    );
    assert_eq!(model.work(), recorded.work());
    assert_eq!(model.work().input_facts(), 1);
    assert_eq!(model.work().committed_facts(), 1);
    assert_eq!(
        model.work().candidates_per_committed_fact(),
        Some((model.budget().join_steps(), 1))
    );
    assert_eq!(model.work().join_steps(), model.budget().join_steps());
    assert_eq!(
        model.work().planner_version(),
        purrdf_datalog::cache::PLAN_SOLVER_VERSION
    );
    let proofs = EvaluationProofs::of(&recorded).unwrap();
    for (fact, root) in proofs.roots() {
        assert_eq!(
            &proofs
                .arena()
                .check(*root, &ProofContext::new(&rules, &input, recorded.facts()))
                .unwrap(),
            fact
        );
    }
    let empty = compile(Vec::<DlClause>::new()).unwrap();
    let recorded_empty = evaluate_guarded(
        &empty,
        input,
        &NoGuards,
        &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
        None,
    )
    .unwrap();
    assert_eq!(recorded_empty.derivations(), Some([].as_slice()));
    assert_eq!(recorded_empty.work().candidates_per_committed_fact(), None);
}

fn term_arena_limits_are_caller_selected_and_reach_contracts() {
    use purrdf_datalog::cache::contract_hash_with;
    use purrdf_datalog::seminaive::{BudgetResource, EvalError};

    let rules: Vec<DlClause> = Vec::new();
    let program = compile(rules.clone()).unwrap();
    let mut input = RelationStore::new();
    input
        .insert(
            &"x".repeat((1 << 24) + 1),
            "p",
            "o",
            RelationStore::DEFAULT_GRAPH,
        )
        .unwrap();
    let bytes = input.term_bytes() as u64;
    let default = EvalOptions::default();
    let admitted = seminaive::evaluate(&program, input.clone()).unwrap();
    assert_eq!(admitted.budget().term_arena_limit(), u64::MAX);
    assert!(!admitted.budget().term_arena_limit_stated());

    let limited = default.with_max_term_arena_bytes(bytes - 1);
    let refused = evaluate_guarded(&program, input.clone(), &NoGuards, &limited, None).unwrap_err();
    assert!(
        refused
            .to_string()
            .ends_with("raise it with EvalOptions::with_max_term_arena_bytes")
    );
    let EvalError::BudgetExhausted { resource, report } = refused else {
        panic!("arena refusal")
    };
    assert_eq!(resource, BudgetResource::TermArenaBytes);
    assert_eq!(resource.limit(report), bytes - 1);
    assert!(report.term_arena_limit_stated());
    let exact = limited.with_max_term_arena_bytes(bytes);
    let admitted = evaluate_guarded(&program, input.clone(), &NoGuards, &exact, None).unwrap();
    assert_eq!(admitted.budget().term_arena_limit(), bytes);
    let unlimited = limited.without_term_arena_limit();
    let admitted = evaluate_guarded(&program, input, &NoGuards, &unlimited, None).unwrap();
    assert_eq!(admitted.budget().term_arena_limit(), u64::MAX);
    assert_ne!(
        contract_hash_with(&rules, &default),
        contract_hash_with(&rules, &exact)
    );
    assert_eq!(
        contract_hash_with(&rules, &default),
        contract_hash_with(&rules, &unlimited)
    );
}

fn stored_fact_admission_refuses_the_first_extra_fact_in_both_engines() {
    use purrdf_datalog::chase::{ChaseError, chase_with};
    use purrdf_datalog::seminaive::{BudgetResource, EvalError};

    let atom = |predicate: &str| {
        ClauseAtom::positive(ClauseTerm::var("?s"), predicate, ClauseTerm::var("?o"))
    };
    let rules = vec![
        DlClause::datalog(
            atom("https://example.org/q"),
            vec![atom("https://example.org/p")],
        ),
        DlClause::datalog(
            atom("https://example.org/q"),
            vec![atom("https://example.org/p")],
        ),
        DlClause::datalog(
            atom("https://example.org/r"),
            vec![atom("https://example.org/p")],
        ),
    ];
    let program = compile(rules.clone()).unwrap();
    let mut input = RelationStore::new();
    for subject in ["a", "b", "c"] {
        input
            .insert(
                subject,
                "<https://example.org/p>",
                "o",
                RelationStore::DEFAULT_GRAPH,
            )
            .unwrap();
    }
    let options = EvalOptions::default().with_max_stored_facts(4);
    let error = evaluate_guarded(&program, input.clone(), &NoGuards, &options, None).unwrap_err();
    let EvalError::BudgetExhausted { resource, report } = error else {
        panic!("fact refusal")
    };
    assert_eq!(resource, BudgetResource::StoredFacts);
    assert_eq!(report.stored_facts(), 4);
    assert_eq!(report.observed_stored_facts(), 5);
    assert_eq!(resource.observed(report), 5);
    let error = chase_with(&rules, input.clone(), &options, None).unwrap_err();
    let ChaseError::BudgetExhausted { resource, report } = error else {
        panic!("chase fact refusal")
    };
    assert_eq!(resource, BudgetResource::StoredFacts);
    assert_eq!(report.stored_facts(), 4);
    assert_eq!(report.observed_stored_facts(), 5);
    let unlimited = options
        .with_max_join_steps(0)
        .without_stored_fact_limit()
        .without_join_step_limit();
    let model = evaluate_guarded(&program, input.clone(), &NoGuards, &unlimited, None).unwrap();
    assert_eq!(model.facts().row_count(), 9);
    assert_eq!(model.budget().stored_fact_limit(), u64::MAX);
    assert_eq!(model.budget().join_step_limit(), u64::MAX);
    assert!(model.budget().stored_fact_limit_stated());
    assert!(model.budget().join_step_limit_stated());
    assert_eq!(
        purrdf_datalog::cache::contract_hash_with(&rules, &unlimited),
        purrdf_datalog::cache::contract_hash(&rules),
    );
    let exact = options.with_max_stored_facts(9);
    let model = evaluate_guarded(&program, input, &NoGuards, &exact, None).unwrap();
    assert_eq!(model.facts().row_count(), 9);
    assert_eq!(
        model.work().committed_facts(),
        6,
        "duplicate heads do not count twice"
    );
}

fn interrupted_guarded_commit_counts_only_completed_generating_rounds() {
    use purrdf_datalog::seminaive::{EvaluationSession, ResumeProgress, SessionContext};
    use purrdf_hash::hex::Digest32;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Mint(AtomicUsize);
    impl GuardEvaluator for Mint {
        fn evaluate(
            &self,
            call: &GuardCall<'_>,
        ) -> Result<GuardRows, purrdf_datalog::guard::CallbackError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            call.evaluate_lexical(|inputs| Ok(vec![vec![format!("minted-{}", inputs[0]).into()]]))
        }
    }
    let program = compile(vec![
        DlClause::datalog(
            ClauseAtom::positive(
                ClauseTerm::var("?s"),
                "https://example.org/q",
                ClauseTerm::var("?minted"),
            ),
            vec![ClauseAtom::positive(
                ClauseTerm::var("?s"),
                "https://example.org/p",
                ClauseTerm::var("?o"),
            )],
        )
        .with_guards(vec![Guard::assign("mint", vec!["?s".into()], "?minted")]),
    ])
    .unwrap();
    let mut input = RelationStore::new();
    for subject in ["a", "b", "c"] {
        input
            .insert(
                subject,
                "<https://example.org/p>",
                "o",
                RelationStore::DEFAULT_GRAPH,
            )
            .unwrap();
    }
    let error = evaluate_guarded(
        &program,
        input.clone(),
        &Mint(AtomicUsize::new(0)),
        &EvalOptions::default().with_max_stored_facts(4),
        None,
    )
    .unwrap_err();
    let seminaive::EvalError::BudgetExhausted { resource, report } = error else {
        panic!("fact admission refusal")
    };
    assert_eq!(resource, seminaive::BudgetResource::StoredFacts);
    assert_eq!(report.stored_facts(), 4);
    assert_eq!(report.observed_stored_facts(), 5);
    assert_eq!(
        report.term_generating_rounds(),
        0,
        "the interrupted round did not complete"
    );
    assert!(
        report.generated_terms() > 0,
        "the admitted prefix minted terms"
    );
    let full = EvalOptions::default();
    let expected = evaluate_guarded(
        &program,
        input.clone(),
        &Mint(AtomicUsize::new(0)),
        &full,
        None,
    )
    .unwrap();
    let context = SessionContext {
        snapshot: Digest32::new([5; 32]),
        guards: Digest32::new([6; 32]),
        evidence: Digest32::new([7; 32]),
    };
    for options in [
        full.with_max_stored_facts(4),
        full.with_max_term_generating_rounds(0),
        full.with_max_generated_terms(0),
        full.with_max_term_arena_bytes(input.term_bytes() as u64),
        full.with_max_join_steps(0),
    ] {
        let mint = Mint(AtomicUsize::new(0));
        let mut session =
            EvaluationSession::new(&program, input.clone(), &mint, context, options).unwrap();
        let binding = session.binding();
        assert!(matches!(
            session.resume(binding, options, None).unwrap(),
            ResumeProgress::Paused(_)
        ));
        let partial = session.partial_model().unwrap();
        assert!(
            partial.facts().facts_sorted().iter().all(|fact| expected
                .facts()
                .facts_sorted()
                .binary_search(fact)
                .is_ok())
        );
        let calls = mint.0.load(Ordering::Relaxed);
        let work = partial.work();
        assert!(matches!(
            session.resume(binding, options, None).unwrap(),
            ResumeProgress::Paused(_)
        ));
        assert_eq!(mint.0.load(Ordering::Relaxed), calls);
        assert_eq!(session.partial_model().unwrap().work(), work);
        assert_eq!(
            session.resume(binding, full, None).unwrap(),
            ResumeProgress::Complete
        );
        let actual = session.take_complete().unwrap();
        assert_eq!(
            actual.facts().facts_sorted(),
            expected.facts().facts_sorted()
        );
        assert_eq!(actual.work(), expected.work());
        assert_eq!(actual.budget(), expected.budget());
        assert_eq!(mint.0.load(Ordering::Relaxed), 3);
    }
}

fn public_sequential_execution_preserves_models_proofs_and_counters() {
    use purrdf_datalog::seminaive::RoundExecution;

    let atom = |predicate: &str| {
        ClauseAtom::positive(ClauseTerm::var("?s"), predicate, ClauseTerm::var("?o"))
    };
    let program = compile(vec![
        DlClause::datalog(
            atom("https://example.org/q"),
            vec![atom("https://example.org/p")],
        ),
        DlClause::datalog(
            atom("https://example.org/r"),
            vec![atom("https://example.org/p")],
        ),
    ])
    .unwrap();
    let mut input = RelationStore::new();
    input
        .insert(
            "a",
            "<https://example.org/p>",
            "b",
            RelationStore::DEFAULT_GRAPH,
        )
        .unwrap();
    let options = EvalOptions::default().with_derivation_mode(DerivationMode::Record);
    let parallel = evaluate_guarded(&program, input.clone(), &NoGuards, &options, None).unwrap();
    let sequential = evaluate_guarded(
        &program,
        input,
        &NoGuards,
        &options.with_round_execution(RoundExecution::Sequential),
        None,
    )
    .unwrap();
    assert_eq!(
        parallel.facts().facts_sorted(),
        sequential.facts().facts_sorted()
    );
    assert_eq!(parallel.derivations(), sequential.derivations());
    assert_eq!(parallel.budget(), sequential.budget());
    assert_eq!(parallel.work(), sequential.work());
}

fn predicate_rows_keep_native_identities_and_lexical_graph_order() {
    use purrdf_datalog::store::TermInterner;

    let mut triples = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    triples.insert_row(["s", "p", "o"]).unwrap();
    triples.insert_row(["s", "q", "o"]).unwrap();
    let predicate = triples.term_id("p").unwrap();
    let selected = triples.rows_for_predicate(predicate).collect::<Vec<_>>();
    assert_eq!(
        selected,
        triples
            .rows_from(0)
            .filter(|(_, row)| row[1] == predicate)
            .collect::<Vec<_>>()
    );
    assert_eq!(selected.len(), 1);

    let mut quads = RelationStore::default();
    for (predicate, graph) in [("p", "z"), ("q", "b"), ("p", "a"), ("r", "c"), ("p", "m")] {
        quads.insert("s", predicate, "o", graph).unwrap();
    }
    let predicate = quads.term_id("p").unwrap();
    let selected = quads.rows_for_predicate(predicate).collect::<Vec<_>>();
    assert_eq!(selected.len(), 3);
    assert_eq!(
        selected
            .iter()
            .map(|(_, row)| quads.interner().resolve(row[3]))
            .collect::<Vec<_>>(),
        ["a", "m", "z"]
    );
    for (row_id, row) in selected {
        assert_eq!(quads.rows_from(row_id.index()).next(), Some((row_id, row)));
    }
}

fn late_delta_seed_completes_under_a_prefix_independent_work_limit() {
    use purrdf_datalog::seminaive::RoundExecution;
    let atom = |subject: &str, predicate: &str, object: &str| {
        ClauseAtom::positive(
            ClauseTerm::var(subject),
            format!("https://example.org/{predicate}"),
            ClauseTerm::var(object),
        )
    };
    let program = compile(vec![
        DlClause::datalog(atom("?m", "q", "?o"), vec![atom("?m", "seed", "?o")]),
        DlClause::datalog(
            atom("?s", "out", "?o"),
            vec![atom("?s", "p", "?m"), atom("?m", "q", "?o")],
        ),
    ])
    .unwrap();
    for count in [100, 1000] {
        let mut input = RelationStore::default();
        for index in 0..count {
            input
                .insert(
                    &format!("s{index}"),
                    "<https://example.org/p>",
                    &format!("m{index}"),
                    "",
                )
                .unwrap();
        }
        input
            .insert("m0", "<https://example.org/seed>", "end", "")
            .unwrap();
        let evaluation = evaluate_guarded(
            &program,
            input,
            &NoGuards,
            &EvalOptions::default()
                .with_max_join_steps(10)
                .with_round_execution(RoundExecution::Sequential),
            None,
        )
        .unwrap();
        assert!(
            evaluation
                .facts()
                .contains("s0", "<https://example.org/out>", "end", "")
        );
        assert_eq!(evaluation.facts().row_count(), count + 3);
        assert_eq!(evaluation.work().join_steps(), 3);
    }
}

fn narrow_triple_recursion_preserves_models_proofs_and_linear_candidate_work() {
    use purrdf_datalog::store::TermInterner;
    const LABEL: &str = "https://example.org/label";
    const EDGE: &str = "https://example.org/edge";
    let label = |subject: &str| {
        ClauseAtom::<3>::triple(
            ClauseTerm::var(subject),
            ClauseTerm::iri(LABEL),
            ClauseTerm::iri("https://example.org/marked"),
        )
    };
    let program = compile(vec![DlClause::datalog(
        label("?y"),
        vec![
            label("?x"),
            ClauseAtom::<3>::triple(
                ClauseTerm::var("?x"),
                ClauseTerm::iri(EDGE),
                ClauseTerm::var("?y"),
            ),
        ],
    )])
    .unwrap();
    for depth in [32, 64, 128] {
        let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
        input
            .insert_row(["n0", &format!("<{LABEL}>"), "<https://example.org/marked>"])
            .unwrap();
        for index in 0..depth {
            input
                .insert_row([
                    &format!("n{index}"),
                    &format!("<{EDGE}>"),
                    &format!("n{}", index + 1),
                ])
                .unwrap();
        }
        let recorded = evaluate_guarded(
            &program,
            input.clone(),
            &NoGuards,
            &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
            None,
        )
        .unwrap();
        let model =
            evaluate_guarded(&program, input, &NoGuards, &EvalOptions::default(), None).unwrap();
        assert_eq!(
            model.facts().facts_sorted(),
            recorded.facts().facts_sorted()
        );
        assert_eq!(model.work(), recorded.work());
        assert_eq!(model.facts().row_count(), 2 * depth + 1);
        assert_eq!(model.work().join_steps(), (2 * depth + 1) as u64);
        assert!(model.derivations().is_none());
        assert_eq!(recorded.derivations().unwrap().len(), depth);
        let predicate = model.facts().term_id(&format!("<{LABEL}>")).unwrap();
        assert_eq!(
            model.facts().rows_for_predicate(predicate).count(),
            depth + 1
        );
        assert!(
            recorded
                .derivations()
                .unwrap()
                .iter()
                .all(|derivation| derivation.sources().len() == 2)
        );
    }
}

fn conjunctive_heads_share_joins_and_check_the_authored_head() {
    use purrdf_datalog::clause::HeadDisjunct;
    use purrdf_datalog::proof::{EvaluationProofs, ProofArena, ProofContext, ProofError};
    use purrdf_datalog::store::TermInterner;

    let atom = |s: &str, p: &str, o: &str| {
        ClauseAtom::triple(
            ClauseTerm::var(s),
            ClauseTerm::literal(p),
            ClauseTerm::var(o),
        )
    };
    let body = vec![atom("?s", "p", "?m"), atom("?m", "q", "?o")];
    let heads = vec![
        atom("?s", "a", "?o"),
        atom("?s", "b", "?o"),
        atom("?s", "c", "?o"),
        atom("?s", "a", "?o"),
    ];
    let rules = vec![DlClause::new(
        vec![HeadDisjunct::new(heads.clone())],
        Vec::new(),
        body.clone(),
    )];
    let shared = compile(rules.clone()).unwrap();
    let split = compile(
        heads
            .into_iter()
            .map(|head| DlClause::datalog(head, body.clone()))
            .collect(),
    )
    .unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    for index in 0..16 {
        let s = format!("s{index}");
        let m = format!("m{index}");
        input.insert_row([&s, "p", &m]).unwrap();
        input.insert_row([&m, "q", "o"]).unwrap();
    }
    let options = EvalOptions::default().with_derivation_mode(DerivationMode::Record);
    let result = evaluate_guarded(&shared, input.clone(), &NoGuards, &options, None).unwrap();
    let reference = evaluate_guarded(&split, input.clone(), &NoGuards, &options, None).unwrap();
    assert_eq!(
        result.facts().facts_sorted(),
        reference.facts().facts_sorted()
    );
    assert_eq!(result.work().committed_facts(), 48);
    assert!(result.work().join_steps() < reference.work().join_steps());
    let proofs = EvaluationProofs::of(&result).unwrap();
    let context = ProofContext::new(&rules, &input, result.facts());
    for derivation in result.derivations().unwrap() {
        let head = derivation.head();
        assert!(head < 3, "the first repeated head wins canonically");
        let root = proofs.root_for(derivation.fact()).unwrap();
        assert_eq!(proofs.arena().head(root), Some(head));
        assert_eq!(
            proofs.arena().check(root, &context).unwrap(),
            *derivation.fact()
        );
        let bytes = proofs.arena().encode(root);
        let (mut decoded, root) = ProofArena::<3>::decode(&bytes).unwrap();
        assert_eq!(decoded.encode(root), bytes);
        assert_eq!(decoded.head(root), Some(head));
        let premises = decoded.premises(root).to_vec();
        let wrong = decoded
            .by_rule_head(derivation.fact().clone(), 0, (head + 1) % 3, &premises)
            .unwrap();
        assert!(matches!(
            decoded.check(wrong, &context),
            Err(ProofError::GoalMismatch { .. })
        ));
        let missing = decoded
            .by_rule_head(derivation.fact().clone(), 0, 4, &premises)
            .unwrap();
        assert!(matches!(
            decoded.check(missing, &context),
            Err(ProofError::UnknownHead {
                rule: 0,
                head: 4,
                heads: 4
            })
        ));
    }
    let refused = evaluate_guarded(
        &shared,
        input,
        &NoGuards,
        &options.with_max_stored_facts(79),
        None,
    )
    .unwrap_err();
    let seminaive::EvalError::BudgetExhausted { report, .. } = refused else {
        panic!("expected exact per-head fact admission")
    };
    assert_eq!(report.stored_facts(), 79);
    assert_eq!(report.observed_stored_facts(), 80);
}

fn conjunctive_recursion_and_factor_projection_match_split_programs() {
    use purrdf_datalog::clause::HeadDisjunct;
    use purrdf_datalog::proof::{EvaluationProofs, ProofContext};
    use purrdf_datalog::store::TermInterner;
    let atom = |s: &str, p: &str, o: &str| {
        ClauseAtom::triple(
            ClauseTerm::var(s),
            ClauseTerm::literal(p),
            ClauseTerm::var(o),
        )
    };
    let cases = [
        (
            vec![atom("?s", "path", "?o"), atom("?s", "mark", "?o")],
            vec![atom("?s", "path", "?m"), atom("?m", "edge", "?o")],
            vec![["a", "path", "b"], ["b", "edge", "c"], ["c", "edge", "d"]],
        ),
        (
            vec![atom("?s", "left", "?s"), atom("?o", "right", "?o")],
            vec![atom("?s", "p", "?x"), atom("?o", "q", "?y")],
            vec![
                ["a", "p", "b"],
                ["c", "p", "d"],
                ["x", "q", "y"],
                ["z", "q", "w"],
            ],
        ),
    ];
    for (heads, body, rows) in cases {
        let rules = vec![DlClause::new(
            vec![HeadDisjunct::new(heads.clone())],
            Vec::new(),
            body.clone(),
        )];
        let program = compile(rules.clone()).unwrap();
        let split = compile(
            heads
                .into_iter()
                .map(|head| DlClause::datalog(head, body.clone()))
                .collect(),
        )
        .unwrap();
        let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
        for row in rows {
            input.insert_row(row).unwrap();
        }
        let options = EvalOptions::default().with_derivation_mode(DerivationMode::Record);
        let actual = evaluate_guarded(&program, input.clone(), &NoGuards, &options, None).unwrap();
        let reference = evaluate_guarded(&split, input.clone(), &NoGuards, &options, None).unwrap();
        assert_eq!(
            actual.facts().facts_sorted(),
            reference.facts().facts_sorted()
        );
        let proofs = EvaluationProofs::of(&actual).unwrap();
        let context = ProofContext::new(&rules, &input, actual.facts());
        for (fact, root) in proofs.roots() {
            assert_eq!(proofs.arena().check(*root, &context).unwrap(), *fact);
        }
    }
}

fn conjunctive_heads_settle_at_each_predicates_actual_stratum() {
    use purrdf_datalog::clause::HeadDisjunct;
    use purrdf_datalog::store::TermInterner;

    let atom = |p: &str| {
        ClauseAtom::triple(
            ClauseTerm::var("?s"),
            ClauseTerm::literal(p),
            ClauseTerm::var("?o"),
        )
    };
    let conjunction = DlClause::new(
        vec![HeadDisjunct::new(vec![atom("p"), atom("q")])],
        Vec::new(),
        vec![atom("seed")],
    );
    let rest = vec![
        DlClause::datalog(atom("r"), vec![atom("p")]),
        DlClause::datalog(atom("q"), vec![atom("seed"), atom("r").into_negated()]),
        DlClause::datalog(atom("out"), vec![atom("seed"), atom("q").into_negated()]),
    ];
    let mut rules = vec![conjunction];
    rules.extend(rest.clone());
    let program = compile(rules).unwrap();
    assert_eq!(
        program.stratum_head_predicates(0).collect::<Vec<_>>(),
        ["p", "r"]
    );
    assert_eq!(
        program.stratum_head_predicates(1).collect::<Vec<_>>(),
        ["q"]
    );
    assert_eq!(
        program.stratum_head_predicates(2).collect::<Vec<_>>(),
        ["out"]
    );
    let mut split = vec![
        DlClause::datalog(atom("p"), vec![atom("seed")]),
        DlClause::datalog(atom("q"), vec![atom("seed")]),
    ];
    split.extend(rest);
    let split = compile(split).unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    input.insert_row(["a", "seed", "b"]).unwrap();
    let actual = seminaive::evaluate(&program, input.clone()).unwrap();
    let reference = seminaive::evaluate(&split, input).unwrap();
    assert_eq!(
        actual.facts().facts_sorted(),
        reference.facts().facts_sorted()
    );
    assert!(!actual.facts().contains_row(["a", "out", "b"]));
}

fn triple_pattern(subject: &str, predicate: &str, object: &str) -> ClauseAtom<3> {
    ClauseAtom::triple(
        ClauseTerm::var(subject),
        ClauseTerm::literal(predicate),
        ClauseTerm::var(object),
    )
}

fn native_guard_identities_preserve_recursive_cycle_sources_at_every_barrier() {
    use purrdf_datalog::clause::BodyLiteral::{Atom, Guard as Compute};
    use purrdf_datalog::dictionary::DictionaryValue;
    use purrdf_datalog::id::TermId;
    use purrdf_datalog::store::TermInterner;
    struct Choose(TermId);
    impl GuardEvaluator<TermInterner, 3> for Choose {
        fn evaluate(
            &self,
            _: &GuardCall<'_, TermInterner, 3>,
        ) -> Result<GuardRows, purrdf_datalog::guard::CallbackError> {
            Ok(vec![
                vec![DictionaryValue::Id(self.0)],
                vec!["absent-key".into()],
            ])
        }
    }
    for prefix in [0, 1, 3] {
        let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
        let mut body = Vec::new();
        let mut expected = Vec::new();
        match prefix {
            0 => {}
            1 => {
                input.insert_row(["a", "seed", "a"]).unwrap();
                body.push(Atom(triple_pattern("?s", "seed", "?x")));
                expected.push("seed");
            }
            3 => {
                for row in [["a", "f", "m"], ["m", "g", "n"], ["n", "h", "a"]] {
                    input.insert_row(row).unwrap();
                }
                body.extend([
                    Atom(triple_pattern("?s", "f", "?m")),
                    Atom(triple_pattern("?m", "g", "?n")),
                    Atom(triple_pattern("?n", "h", "?s")),
                ]);
                expected.extend(["f", "g", "h"]);
            }
            _ => unreachable!(),
        }
        body.push(Compute(Guard::assign("choose", Vec::new(), "?k")));
        body.extend([
            Atom(triple_pattern("?k", "out", "?y")),
            Atom(triple_pattern("?y", "q", "?z")),
            Atom(triple_pattern("?z", "r", "?k")),
        ]);
        expected.extend(["out", "q", "r"]);
        for row in [
            ["a", "out", "b"],
            ["b", "q", "c"],
            ["c", "q", "d"],
            ["d", "q", "e"],
            ["c", "r", "a"],
            ["d", "r", "a"],
            ["e", "r", "a"],
        ] {
            input.insert_row(row).unwrap();
        }
        let choose = Choose(input.interner().lookup("a").unwrap());
        let head = triple_pattern(if prefix == 0 { "?k" } else { "?s" }, "out", "?z");
        let program = compile(vec![
            DlClause::datalog(head, Vec::new()).with_ordered_body(body),
        ])
        .unwrap();
        assert!(program.rule_entry(0).1.has_cyclic_subplan());
        let result = evaluate_guarded(
            &program,
            input,
            &choose,
            &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
            None,
        )
        .unwrap();
        assert_eq!(result.work().committed_facts(), 3, "prefix {prefix}");
        for value in ["b", "c", "d", "e"] {
            assert!(
                result.facts().contains_row(["a", "out", value]),
                "prefix {prefix}: {value}"
            );
        }
        assert!(result.facts().interner().lookup("absent-key").is_none());
        let derivations = result.derivations().unwrap();
        assert_eq!(derivations.len(), 3);
        for derivation in derivations {
            assert_eq!(derivation.head(), 0);
            assert_eq!(
                derivation
                    .sources()
                    .iter()
                    .map(|fact| fact.predicate.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(derivation.sources()[prefix].subject, "a");
            let previous = match derivation.fact().object.as_str() {
                "c" => "b",
                "d" => "c",
                "e" => "d",
                value => panic!("unexpected {value}"),
            };
            assert_eq!(derivation.sources()[prefix].object, previous);
        }
    }
}

fn native_integer_dictionary_runs_recursive_models_without_lexical_projection() {
    use purrdf_datalog::dictionary::{
        DictionaryTerm, IntegerDictionary, IntegerDictionaryError, TermDictionary,
    };
    use std::collections::BTreeSet;
    struct KeepIdentity;
    impl GuardEvaluator<IntegerDictionary<'_, u64>, 3> for KeepIdentity {
        fn evaluate(
            &self,
            call: &GuardCall<'_, IntegerDictionary<'_, u64>, 3>,
        ) -> Result<GuardRows<u64>, purrdf_datalog::guard::CallbackError<IntegerDictionaryError>>
        {
            let DictionaryTerm::Id(id) = call.inputs[0] else {
                panic!("native guard inputs retain original identities");
            };
            Ok(vec![vec![dictionary::DictionaryValue::Id(id)]])
        }
    }
    let symbols = [("p", u64::MAX - 1), ("out", u64::MAX)];
    let dictionary = IntegerDictionary::with_symbols(&symbols).unwrap();
    let mut input = RelationStore::<_, 3>::with_dictionary(dictionary);
    for row in [
        [0, u64::MAX - 1, 1],
        [1, u64::MAX - 1, 2],
        [2, u64::MAX - 1, 3],
    ] {
        input.insert_terms(row.map(DictionaryTerm::Id)).unwrap();
    }
    let program = compile(vec![
        DlClause::datalog(
            triple_pattern("?s", "out", "?o"),
            vec![triple_pattern("?s", "p", "?value")],
        )
        .with_guards(vec![Guard::assign("identity", vec!["?value".into()], "?o")]),
        DlClause::datalog(
            triple_pattern("?s", "out", "?o"),
            vec![
                triple_pattern("?s", "out", "?m"),
                triple_pattern("?m", "p", "?o"),
            ],
        ),
        DlClause::datalog(
            triple_pattern("?s", "out", "?o"),
            vec![
                triple_pattern("?s", "p", "?m"),
                triple_pattern("?m", "out", "?o"),
            ],
        ),
    ])
    .unwrap();
    let result = evaluate_guarded(
        &program,
        input.clone(),
        &KeepIdentity,
        &EvalOptions::default(),
        None,
    )
    .unwrap();
    assert_eq!(result.work().committed_facts(), 6);
    let actual: BTreeSet<_> = result.facts().rows_from(0).map(|(_, row)| row).collect();
    let mut expected: BTreeSet<_> = [
        [0, u64::MAX - 1, 1],
        [1, u64::MAX - 1, 2],
        [2, u64::MAX - 1, 3],
    ]
    .into_iter()
    .collect();
    for subject in 0..3 {
        for object in subject + 1..4 {
            expected.insert([subject, u64::MAX, object]);
        }
    }
    assert_eq!(actual, expected);
    assert_eq!(result.facts().interner().resident_bytes(), 0);
    assert_eq!(result.facts().interner().term_count(), 6);
    let mut options = EvalOptions::default().with_max_join_steps(0);
    let mut session = seminaive::EvaluationSession::new(
        &program,
        input.clone(),
        &KeepIdentity,
        seminaive::SessionContext {
            snapshot: purrdf_hash::hex::Digest32::new([41; 32]),
            guards: purrdf_hash::hex::Digest32::new([43; 32]),
            evidence: purrdf_hash::hex::Digest32::new([47; 32]),
        },
        options,
    )
    .unwrap();
    let binding = session.binding();
    while let seminaive::ResumeProgress::Paused(_) = session.resume(binding, options, None).unwrap()
    {
        let partial = session.partial_model().unwrap();
        // Partial identity uses the supplied source carrier identity, never lexical
        // projections of these wide original integer handles.
        assert_eq!(partial.identity(), partial.identity());
        assert!(
            partial
                .facts()
                .rows_from(0)
                .all(|(_, row)| expected.contains(&row))
        );
        assert_eq!(partial.facts().interner().resident_bytes(), 0);
        options = options.with_max_join_steps(options.max_join_steps() + 1);
    }
    let resumed = session.take_complete().unwrap();
    assert_eq!(resumed.work(), result.work());
    assert_eq!(
        resumed
            .facts()
            .rows_from(0)
            .map(|(_, row)| row)
            .collect::<BTreeSet<_>>(),
        expected
    );
    let error = evaluate_guarded(
        &program,
        input,
        &KeepIdentity,
        &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
        None,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        seminaive::EvalError::Source(IntegerDictionaryError::LexicalUnavailable { id: 0 })
    ));
}

fn native_integer_columns_and_indexes_preserve_wide_original_handles() {
    use purrdf_datalog::store::{RowColumns, RowIndex, RowIndexError};
    let mut rows = RowColumns::<u32, 6, u64>::default();
    let first = [0, 1, 2, 3, u32::MAX, 5];
    let second = [u32::MAX, 6, 7, 8, 9, 10];
    let third = [0, 99, 98, 97, u32::MAX, 96];
    let wide_handle = 1_u64 << 50;
    for (row, handle) in [(first, wide_handle), (second, 7), (third, wide_handle + 17)] {
        rows.try_push(row, handle).unwrap();
    }
    let index = RowIndex::new(&rows, &[4, 0]).unwrap();
    assert_eq!(
        index.select(&[u32::MAX, 0]).unwrap().collect::<Vec<_>>(),
        [(first, wide_handle), (third, wide_handle + 17)],
    );
    assert_eq!(index.select(&[9]).unwrap().next_back(), Some((second, 7)));
    assert_eq!(
        index.positions(&[0, 0, 0]),
        Err(RowIndexError::PrefixTooLong {
            provided: 3,
            indexed: 2
        }),
    );
    assert!(matches!(
        RowIndex::new(&rows, &[6]),
        Err(RowIndexError::ColumnOutOfBounds {
            column: 6,
            width: 6
        })
    ));
    let mut wide = RowColumns::<u32, 65, u64>::default();
    let cells = core::array::from_fn(|column| u32::try_from(column).unwrap());
    wide.try_push(cells, wide_handle).unwrap();
    let index = RowIndex::new(&wide, &[64, 0]).unwrap();
    assert_eq!(
        index.select(&[64, 0]).unwrap().next(),
        Some((cells, wide_handle))
    );
}

fn ordered_guard_outputs_probe_later_atoms_without_intermediate_relations() {
    use purrdf_datalog::clause::BodyLiteral::{Atom, Guard as Compute};
    use purrdf_datalog::store::TermInterner;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Keys {
        keys: AtomicUsize,
        labels: AtomicUsize,
    }
    impl GuardEvaluator<TermInterner, 3> for Keys {
        fn evaluate(
            &self,
            call: &GuardCall<'_, TermInterner, 3>,
        ) -> Result<GuardRows, purrdf_datalog::guard::CallbackError> {
            call.evaluate_lexical(|inputs| match call.guard.name() {
                "place" => {
                    self.keys.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(inputs, ["module", "name"]);
                    Ok(vec![vec!["module/name".into()], vec!["missing".into()]])
                }
                "label" => {
                    self.labels.fetch_add(1, Ordering::Relaxed);
                    Ok(vec![vec![format!("label:{}", inputs[0]).into()]])
                }
                name => panic!("unexpected guard {name}"),
            })
        }
    }
    let program = compile(vec![
        DlClause::datalog(triple_pattern("?St", "out", "?Final"), Vec::new()).with_ordered_body(
            vec![
                Atom(triple_pattern("?St", "at", "?X")),
                Atom(triple_pattern("?St", "pstep", "?N")),
                Compute(Guard::assign("place", vec!["?X".into(), "?N".into()], "?P")),
                Atom(triple_pattern("?P", "pub", "?Dv")),
                Compute(Guard::assign("label", vec!["?Dv".into()], "?Label")),
                Atom(triple_pattern("?Label", "value", "?Final")),
            ],
        ),
    ])
    .unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    for row in [
        ["step", "at", "module"],
        ["step", "pstep", "name"],
        ["module/name", "pub", "one"],
        ["module/name", "pub", "two"],
        ["label:one", "value", "first"],
        ["label:two", "value", "second"],
        ["unrelated", "pub", "wrong"],
        ["label:wrong", "value", "unexpected"],
    ] {
        input.insert_row(row).unwrap();
    }
    let keys = Keys::default();
    let result = evaluate_guarded(
        &program,
        input,
        &keys,
        &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
        None,
    )
    .unwrap();
    assert_eq!(result.work().committed_facts(), 2);
    assert!(result.facts().contains_row(["step", "out", "first"]));
    assert!(result.facts().contains_row(["step", "out", "second"]));
    assert!(!result.facts().contains_row(["step", "out", "wrong"]));
    assert!(!result.facts().contains_row(["step", "out", "unexpected"]));
    assert_eq!(keys.keys.load(Ordering::Relaxed), 1);
    assert_eq!(keys.labels.load(Ordering::Relaxed), 2);
    for derivation in result.derivations().unwrap() {
        assert_eq!(
            derivation
                .sources()
                .iter()
                .map(|source| source.predicate.as_str())
                .collect::<Vec<_>>(),
            ["at", "pstep", "pub", "value"],
            "guard barriers preserve authored positive provenance",
        );
    }
    let must_run = compile(vec![
        DlClause::datalog(triple_pattern("?St", "out", "?Dv"), Vec::new()).with_ordered_body(vec![
            Atom(triple_pattern("?St", "seed", "?X")),
            Compute(Guard::filter("must-run", vec!["?X".into()])),
            Atom(triple_pattern("?X", "absent-predicate", "?Dv")),
        ]),
    ])
    .unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    input.insert_row(["step", "seed", "key"]).unwrap();
    assert!(matches!(
        evaluate_guarded(&must_run, input, &NoGuards, &EvalOptions::default(), None),
        Err(seminaive::EvalError::Guard { guard, .. }) if guard == "must-run"
    ));
}

fn ordered_guard_outputs_constrain_certified_cycles_and_unknown_terms() {
    use purrdf_datalog::clause::BodyLiteral::{Atom, Guard as Compute};
    use purrdf_datalog::store::TermInterner;
    struct Choose;
    impl GuardEvaluator<TermInterner, 3> for Choose {
        fn evaluate(
            &self,
            call: &GuardCall<'_, TermInterner, 3>,
        ) -> Result<GuardRows, purrdf_datalog::guard::CallbackError> {
            use purrdf_datalog::dictionary::{DictionaryTerm, DictionaryValue};
            let DictionaryTerm::Id(id) = call.inputs[0] else {
                panic!("a stored binding must reach the guard as its original identity");
            };
            Ok(vec![
                vec![DictionaryValue::Id(id)],
                vec!["absent-key".into()],
            ])
        }
    }
    let program = compile(vec![
        DlClause::datalog(triple_pattern("?St", "out", "?Z"), Vec::new()).with_ordered_body(vec![
            Atom(triple_pattern("?St", "seed", "?X")),
            Compute(Guard::assign("choose", vec!["?X".into()], "?K")),
            Atom(triple_pattern("?K", "p", "?Y")),
            Atom(triple_pattern("?Y", "q", "?Z")),
            Atom(triple_pattern("?Z", "r", "?K")),
        ]),
        DlClause::datalog(triple_pattern("?St", "reach", "?Y"), Vec::new()).with_ordered_body(
            vec![
                Atom(triple_pattern("?St", "reach", "?X")),
                Compute(Guard::assign("choose", vec!["?X".into()], "?K")),
                Atom(triple_pattern("?K", "next", "?Y")),
            ],
        ),
    ])
    .unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    for row in [
        ["step", "seed", "a"],
        ["a", "p", "b"],
        ["b", "q", "c"],
        ["c", "r", "a"],
        ["x", "p", "y"],
        ["y", "q", "z"],
        ["z", "r", "x"],
        ["step", "reach", "a"],
        ["a", "next", "b"],
        ["b", "next", "c"],
    ] {
        input.insert_row(row).unwrap();
    }
    let result = evaluate_guarded(&program, input, &Choose, &EvalOptions::default(), None).unwrap();
    assert_eq!(result.work().committed_facts(), 3);
    assert!(result.facts().contains_row(["step", "out", "c"]));
    assert!(!result.facts().contains_row(["step", "out", "z"]));
    assert!(result.facts().contains_row(["step", "reach", "b"]));
    assert!(result.facts().contains_row(["step", "reach", "c"]));
}

fn native_inequality_needs_no_callback_and_is_independently_checked() {
    use purrdf_datalog::cache::canonical_rule_hash;
    use purrdf_datalog::proof::{EvaluationProofs, ProofArena, ProofContext, ProofError};
    use purrdf_datalog::store::TermInterner;
    let atom = |p: &str| {
        ClauseAtom::triple(
            ClauseTerm::var("?s"),
            ClauseTerm::literal(p),
            ClauseTerm::var("?o"),
        )
    };
    let rule = DlClause::datalog(atom("out"), vec![atom("p")]);
    let rules = vec![rule.clone().with_guards(vec![Guard::not_equal("?s", "?o")])];
    let callback =
        vec![rule.with_guards(vec![Guard::filter("!=", vec!["?s".into(), "?o".into()])])];
    assert_ne!(canonical_rule_hash(&rules), canonical_rule_hash(&callback));
    // Both programs now contain a native guard and use the same identity domain.
    // The second guard's operation still distinguishes identical names/arguments.
    let mixed = |second| {
        rules[0]
            .clone()
            .with_guards(vec![Guard::not_equal("?s", "?o"), second])
    };
    assert_ne!(
        canonical_rule_hash(&[mixed(Guard::not_equal("?s", "?o"))]),
        canonical_rule_hash(&[mixed(Guard::filter("!=", vec!["?s".into(), "?o".into()]))]),
    );
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    for row in [["a", "p", "b"], ["a", "p", "a"], ["01", "p", "1"]] {
        input.insert_row(row).unwrap();
    }
    let result = evaluate_guarded(
        &compile(rules.clone()).unwrap(),
        input.clone(),
        &NoGuards,
        &EvalOptions::default().with_derivation_mode(DerivationMode::Record),
        None,
    )
    .unwrap();
    assert_eq!(result.work().committed_facts(), 2);
    assert!(result.facts().contains_row(["a", "out", "b"]));
    assert!(result.facts().contains_row(["01", "out", "1"]));
    assert!(!result.facts().contains_row(["a", "out", "a"]));
    let context = ProofContext::new(&rules, &input, result.facts());
    let proofs = EvaluationProofs::of(&result).unwrap();
    for (fact, root) in proofs.roots() {
        assert_eq!(proofs.arena().check(*root, &context).unwrap(), *fact);
    }
    let equal = input
        .facts_sorted()
        .into_iter()
        .find(|fact| fact.subject == fact.object)
        .unwrap();
    let mut claimed = equal.clone();
    claimed.predicate = "out".into();
    let mut arena = ProofArena::<3>::default();
    let premise = arena.axiom(equal).unwrap();
    let invalid = arena.by_rule(claimed, 0, &[premise]).unwrap();
    let error = arena.check(invalid, &context).unwrap_err();
    assert!(
        matches!(&error, ProofError::GuardRejected { rule: 0, guard: 0, operation: purrdf_datalog::guard::GuardOperation::NotEqual, inputs } if inputs.as_ref() == ["a", "a"])
    );
    let fields = purrdf_testkit::error_capture::Capture::read(&error);
    assert_eq!(fields.code, "datalog-proof-guard-rejected");
    assert_eq!(fields.child("operation").code, "datalog-guard-not-equal");
    assert!(matches!(
        evaluate_guarded(
            &compile(callback).unwrap(),
            input,
            &NoGuards,
            &EvalOptions::default(),
            None,
        ),
        Err(seminaive::EvalError::Guard { .. })
    ));
}

fn native_inequality_in_a_negative_group_uses_the_same_filter() {
    use purrdf_datalog::guard::Negation;
    use purrdf_datalog::store::TermInterner;
    let atom = triple_pattern;
    let rule = DlClause::datalog(atom("?s", "out", "?o"), vec![atom("?s", "seed", "?o")])
        .with_negations(vec![Negation::new(
            vec![atom("?s", "p", "?other")],
            vec![Guard::not_equal("?other", "?o")],
        )]);
    let program = compile(vec![rule]).unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    for row in [
        ["a", "seed", "a"],
        ["x", "seed", "y"],
        ["a", "p", "a"],
        ["a", "p", "b"],
        ["x", "p", "y"],
    ] {
        input.insert_row(row).unwrap();
    }
    let result = seminaive::evaluate(&program, input).unwrap();
    assert_eq!(result.work().committed_facts(), 1);
    assert!(!result.facts().contains_row(["a", "out", "a"]));
    assert!(result.facts().contains_row(["x", "out", "y"]));
}

fn resumable_models_preserve_partial_proofs_work_and_bindings() {
    use purrdf_datalog::store::{Arity, StoreShape, TermInterner};
    fn check<const N: usize>(atom: impl Fn(&str, &str, &str) -> ClauseAtom<N>)
    where
        Arity<N>: StoreShape<N>,
    {
        use purrdf_datalog::cache::contract_hash_with;
        use purrdf_datalog::proof::{EvaluationProofs, ProofContext};
        use purrdf_datalog::seminaive::{
            BudgetResource, EvaluationSession, ResumeProgress, RoundExecution, SessionContext,
            SessionError, StratumStatus,
        };
        use purrdf_hash::hex::Digest32;
        let rules = vec![
            DlClause::datalog(atom("x", "reach", "y"), vec![atom("x", "edge", "y")]),
            DlClause::datalog(
                atom("x", "reach", "z"),
                vec![atom("x", "reach", "y"), atom("y", "edge", "z")],
            ),
            DlClause::datalog(
                atom("x", "safe", "y"),
                vec![
                    atom("x", "edge", "y"),
                    atom("y", "reach", "x").into_negated(),
                ],
            ),
        ];
        let program = compile(rules.clone()).unwrap();
        let mut input = RelationStore::<TermInterner, N>::with_dictionary(TermInterner::default());
        for (left, right) in [("c", "d"), ("a", "b"), ("b", "c"), ("c", "b")] {
            let row = [left, "<edge>", right, ""];
            input
                .insert_row(std::array::from_fn(|index| row[index]))
                .unwrap();
        }
        // Deliberately explicit caller identities, with no library namespace/default.
        let context = SessionContext {
            snapshot: Digest32::new([17; 32]),
            guards: Digest32::new([23; 32]),
            evidence: Digest32::new([29; 32]),
        };
        for mode in [DerivationMode::ModelOnly, DerivationMode::Record] {
            let full = EvalOptions::default()
                .with_derivation_mode(mode)
                .with_max_join_steps(u64::MAX)
                .with_max_stored_facts(u64::MAX);
            let expected =
                evaluate_guarded(&program, input.clone(), &NoGuards, &full, None).unwrap();
            assert!(expected.work().committed_facts() > 0);
            let complete_facts = expected.facts().facts_sorted();
            for execution in [RoundExecution::Sequential, RoundExecution::Parallel] {
                for resource in [BudgetResource::JoinSteps, BudgetResource::StoredFacts] {
                    let end = if resource == BudgetResource::JoinSteps {
                        expected.work().join_steps()
                    } else {
                        complete_facts.len() as u64
                    };
                    let start = if resource == BudgetResource::JoinSteps {
                        0
                    } else {
                        input.row_count() as u64
                    };
                    for cut in start..=end {
                        let mut options = full.with_round_execution(execution);
                        options = if resource == BudgetResource::JoinSteps {
                            options.with_max_join_steps(cut)
                        } else {
                            options.with_max_stored_facts(cut)
                        };
                        let mut session = EvaluationSession::new(
                            &program,
                            input.clone(),
                            &NoGuards,
                            context,
                            options,
                        )
                        .unwrap();
                        let binding = session.binding();
                        let mut pauses = 0;
                        loop {
                            match session.resume(binding, options, None).unwrap() {
                                ResumeProgress::Complete => break,
                                ResumeProgress::Paused(seminaive::EvalError::BudgetExhausted {
                                    resource: actual,
                                    ..
                                }) => {
                                    assert_eq!(actual, resource);
                                    pauses += 1;
                                    assert!(pauses <= end + 1);
                                    assert!(matches!(
                                        session.take_complete(),
                                        Err(SessionError::Incomplete)
                                    ));
                                    let partial = session.partial_model().unwrap();
                                    let identity = partial.identity();
                                    assert_eq!(identity, partial.identity());
                                    assert_ne!(
                                        identity.as_bytes(),
                                        contract_hash_with(&rules, &options).digest()
                                    );
                                    let facts = partial.facts().facts_sorted();
                                    assert!(
                                        facts
                                            .iter()
                                            .all(|fact| complete_facts.binary_search(fact).is_ok())
                                    );
                                    if partial.stratum_status(0)
                                        == Some(StratumStatus::SoundLowerBound)
                                    {
                                        assert_eq!(
                                            partial.stratum_status(1),
                                            Some(StratumStatus::Withheld)
                                        );
                                        assert!(
                                            facts.iter().all(|fact| fact.predicate != "<safe>")
                                        );
                                    }
                                    assert_eq!(
                                        partial.stratum_status(partial.stratum_count()),
                                        None
                                    );
                                    if mode == DerivationMode::Record {
                                        let proofs =
                                            EvaluationProofs::of_partial(&partial).unwrap();
                                        let checker =
                                            ProofContext::new(&rules, &input, partial.facts());
                                        assert_eq!(
                                            proofs.roots().len(),
                                            partial.derivations().unwrap().len()
                                        );
                                        for (fact, root) in proofs.roots() {
                                            assert_eq!(
                                                &proofs.arena().check(*root, &checker).unwrap(),
                                                fact
                                            );
                                        }
                                    } else {
                                        assert!(matches!(EvaluationProofs::of_partial(&partial), Err(purrdf_datalog::proof::ProofError::DerivationsNotRecorded)));
                                    }
                                    // Every binding coordinate refuses before changing work or options.
                                    if pauses == 1 {
                                        for component in
                                            ["program", "snapshot", "guards", "evidence"]
                                        {
                                            let mut changed = binding;
                                            let replacement = Digest32::new([31; 32]);
                                            match component {
                                                "program" => changed.program = replacement,
                                                "snapshot" => {
                                                    changed.context.snapshot = replacement;
                                                }
                                                "guards" => changed.context.guards = replacement,
                                                _ => changed.context.evidence = replacement,
                                            }
                                            assert!(
                                                matches!(session.resume(changed, full, None), Err(SessionError::BindingMismatch { component: actual, .. }) if actual == component)
                                            );
                                            assert_eq!(
                                                session.partial_model().unwrap().identity(),
                                                identity
                                            );
                                        }
                                        let changed = if mode == DerivationMode::Record {
                                            DerivationMode::ModelOnly
                                        } else {
                                            DerivationMode::Record
                                        };
                                        assert!(matches!(
                                            session.resume(
                                                binding,
                                                options.with_derivation_mode(changed),
                                                None
                                            ),
                                            Err(SessionError::EvidenceModeChanged { .. })
                                        ));
                                        assert_eq!(
                                            session.partial_model().unwrap().identity(),
                                            identity
                                        );
                                    }
                                    options = if cut == start
                                        && resource == BudgetResource::JoinSteps
                                    {
                                        options.with_max_join_steps(options.max_join_steps() + 1)
                                    } else if cut == start {
                                        options
                                            .with_max_stored_facts(options.max_stored_facts() + 1)
                                    } else {
                                        full.with_round_execution(execution)
                                    };
                                }
                                progress @ ResumeProgress::Paused(_) => {
                                    panic!("unexpected progress: {progress:?}")
                                }
                            }
                        }
                        assert_eq!(
                            session.resume(binding, full, None).unwrap(),
                            ResumeProgress::Complete
                        );
                        let actual = session.take_complete().unwrap();
                        assert_eq!(actual.facts().facts_sorted(), complete_facts);
                        assert_eq!(actual.derivations(), expected.derivations());
                        assert_eq!(actual.work(), expected.work());
                        assert_eq!(actual.budget(), expected.budget());
                        assert!(matches!(
                            session.take_complete(),
                            Err(SessionError::Finished)
                        ));
                        assert!(matches!(
                            session.resume(binding, full, None),
                            Err(SessionError::Finished)
                        ));
                    }
                }
            }
            #[derive(Debug)]
            struct Stop(std::sync::atomic::AtomicUsize);
            impl purrdf_datalog::stop::StopSignal for Stop {
                fn stopped(&self) -> bool {
                    let left = self.0.load(std::sync::atomic::Ordering::Relaxed);
                    if left == 0 {
                        true
                    } else {
                        self.0.store(left - 1, std::sync::atomic::Ordering::Relaxed);
                        false
                    }
                }
            }
            let signal = Stop(std::sync::atomic::AtomicUsize::new(2));
            let mut session =
                EvaluationSession::new(&program, input.clone(), &NoGuards, context, full).unwrap();
            let binding = session.binding();
            assert!(matches!(
                session.resume(binding, full, Some(&signal)).unwrap(),
                ResumeProgress::Paused(seminaive::EvalError::Stopped { .. })
            ));
            assert!(session.partial_model().unwrap().facts().row_count() > input.row_count());
            assert_eq!(
                session.resume(binding, full, None).unwrap(),
                ResumeProgress::Complete
            );
            let actual = session.take_complete().unwrap();
            assert_eq!(actual.facts().facts_sorted(), complete_facts);
            assert_eq!(actual.work(), expected.work());
        }
    }
    check::<3>(|s, p, o| {
        ClauseAtom::triple(ClauseTerm::var(s), ClauseTerm::iri(p), ClauseTerm::var(o))
    });
    check::<4>(|s, p, o| ClauseAtom::positive(ClauseTerm::var(s), p, ClauseTerm::var(o)));
}

fn continuations_preserve_original_source_death_and_hard_guard_failures() {
    use host_dictionary::{HostDictionary, SourceLost};
    use purrdf_datalog::seminaive::{
        EvaluationSession, ResumeProgress, SessionContext, SessionError,
    };
    use purrdf_hash::hex::Digest32;
    use std::sync::atomic::Ordering;
    let context = SessionContext {
        snapshot: Digest32::new([2; 32]),
        guards: Digest32::new([3; 32]),
        evidence: Digest32::new([4; 32]),
    };
    let program = compile(vec![DlClause::datalog(
        triple_pattern("s", "p", "o"),
        vec![triple_pattern("s", "p", "o")],
    )])
    .unwrap();
    let mut dictionary = HostDictionary::default();
    dictionary
        .surfaces
        .extend([(1, "a".into()), (2, "p".into()), (3, "b".into())]);
    let mut input = RelationStore::<HostDictionary, 3>::with_dictionary(dictionary);
    input.insert_ids([1, 2, 3]).unwrap();
    let options = EvalOptions::default().with_max_join_steps(0);
    let mut session = EvaluationSession::new(&program, input, &NoGuards, context, options).unwrap();
    let binding = session.binding();
    assert!(matches!(
        session.resume(binding, options, None).unwrap(),
        ResumeProgress::Paused(seminaive::EvalError::BudgetExhausted { .. })
    ));
    session
        .partial_model()
        .unwrap()
        .facts()
        .interner()
        .lost
        .store(true, Ordering::Relaxed);
    assert!(matches!(
        session.partial_model(),
        Err(SessionError::Failed(seminaive::EvalError::Source(
            SourceLost(99)
        )))
    ));
    assert!(matches!(
        session.resume(binding, options, None),
        Err(SessionError::Failed(seminaive::EvalError::Source(
            SourceLost(99)
        )))
    ));
    // Subsequent resume preserves the original hard failure.
    assert!(matches!(
        session.resume(binding, options, None),
        Err(SessionError::Failed(seminaive::EvalError::Source(
            SourceLost(99)
        )))
    ));
    let rule = DlClause::datalog(
        triple_pattern("s", "out", "o"),
        vec![triple_pattern("s", "p", "o")],
    )
    .with_guards(vec![Guard::filter("missing", vec!["s".into()])]);
    let program = compile(vec![rule]).unwrap();
    let mut input = RelationStore::<purrdf_datalog::store::TermInterner, 3>::with_dictionary(
        purrdf_datalog::store::TermInterner::default(),
    );
    input.insert_row(["a", "p", "b"]).unwrap();
    let mut session =
        EvaluationSession::new(&program, input, &NoGuards, context, EvalOptions::default())
            .unwrap();
    let binding = session.binding();
    let failure = session
        .resume(binding, EvalOptions::default(), None)
        .unwrap_err();
    assert!(matches!(
        failure,
        SessionError::Failed(seminaive::EvalError::Guard { .. })
    ));
    assert_eq!(
        session.resume(binding, EvalOptions::default(), None),
        Err(failure)
    );
    assert!(session.partial_model().is_err());
}

fn removed_append_slots_preserve_recursive_models_and_proofs() {
    use purrdf_datalog::proof::{EvaluationProofs, ProofContext};
    use purrdf_datalog::seminaive::RoundExecution;
    use purrdf_datalog::store::TermInterner;
    let rules = vec![
        DlClause::datalog(
            triple_pattern("s", "reach", "o"),
            vec![triple_pattern("s", "edge", "o")],
        ),
        DlClause::datalog(
            triple_pattern("s", "reach", "o"),
            vec![
                triple_pattern("s", "reach", "m"),
                triple_pattern("m", "edge", "o"),
            ],
        ),
    ];
    let program = compile(rules.clone()).unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    for row in [
        ["ghost", "edge", "gone"],
        ["a", "edge", "b"],
        ["b", "edge", "c"],
        ["c", "edge", "d"],
        ["b", "edge", "e"],
    ] {
        input.insert_row(row).unwrap();
    }
    assert!(input.remove_row(["ghost", "edge", "gone"]).is_some());
    assert!(input.remove_row(["b", "edge", "c"]).is_some());
    input.insert_row(["b", "edge", "c"]).unwrap();
    assert!(input.remove_row(["b", "edge", "c"]).is_some());
    assert_eq!(input.row_count(), 3);
    assert_eq!(input.row_slots(), 6);
    let mut cold = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    for row in [["a", "edge", "b"], ["c", "edge", "d"], ["b", "edge", "e"]] {
        cold.insert_row(row).unwrap();
    }
    let chased = purrdf_datalog::chase::chase(&rules, input.clone()).unwrap();
    let cold_chased = purrdf_datalog::chase::chase(&rules, cold.clone()).unwrap();
    assert_eq!(
        chased.facts().facts_sorted(),
        cold_chased.facts().facts_sorted()
    );
    assert_eq!(
        chased.budget().stored_facts() as u64,
        chased.facts().row_slots()
    );
    assert!(matches!(
        purrdf_datalog::chase::chase_with(
            &rules,
            input.clone(),
            &EvalOptions::default().with_max_stored_facts(5),
            None,
        ),
        Err(purrdf_datalog::chase::ChaseError::BudgetExhausted {
            resource: seminaive::BudgetResource::StoredFacts,
            report,
        }) if report.stored_facts() == 6 && report.join_steps() == 0
    ));
    for execution in [RoundExecution::Sequential, RoundExecution::Parallel] {
        for mode in [DerivationMode::ModelOnly, DerivationMode::Record] {
            let options = EvalOptions::default()
                .with_derivation_mode(mode)
                .with_round_execution(execution);
            let actual =
                evaluate_guarded(&program, input.clone(), &NoGuards, &options, None).unwrap();
            let expected =
                evaluate_guarded(&program, cold.clone(), &NoGuards, &options, None).unwrap();
            assert_eq!(
                actual.facts().facts_sorted(),
                expected.facts().facts_sorted()
            );
            assert_eq!(actual.derivations(), expected.derivations());
            assert_eq!(actual.work(), expected.work());
            assert!(actual.facts().contains_row(["a", "reach", "e"]));
            assert!(!actual.facts().contains_row(["a", "reach", "c"]));
            if mode == DerivationMode::Record {
                let proofs = EvaluationProofs::of(&actual).unwrap();
                let context = ProofContext::new(&rules, &input, actual.facts());
                for derivation in actual.derivations().unwrap() {
                    let root = proofs.root_for(derivation.fact()).unwrap();
                    assert_eq!(
                        proofs.arena().check(root, &context).unwrap(),
                        *derivation.fact()
                    );
                }
            }
        }
    }
    let live = input.rows_from(0).collect::<Vec<_>>();
    for (row, ids) in live {
        assert_eq!(input.remove_ids(ids), Ok(Some(row)));
    }
    assert_eq!(input.row_count(), 0);
    assert_eq!(input.partition_count(), 0);
    assert_eq!(input.partitions_for([None; 3]).count(), 0);
    let constant = compile(vec![DlClause::datalog(
        ClauseAtom::triple(
            ClauseTerm::literal("new"),
            ClauseTerm::literal("fixed"),
            ClauseTerm::literal("fact"),
        ),
        Vec::new(),
    )])
    .unwrap();
    let result =
        evaluate_guarded(&constant, input, &NoGuards, &EvalOptions::default(), None).unwrap();
    assert!(result.facts().contains_row(["new", "fixed", "fact"]));
    assert_eq!(result.facts().partition_count(), 1);
    assert_eq!(result.work().input_facts(), 0);
}

fn native_signed_transactions_preserve_watermarks_and_exact_cancellation() {
    use purrdf_datalog::maintenance::{ChangeBatch, ChangeError};
    use purrdf_lex::allocation::Resident;

    let row = [u128::MAX, 7, 3];
    let superseded = [u128::MAX - 1, 7, 4];
    let batch = ChangeBatch::new(
        [0x51_u8; 32],
        [
            (row, i64::MAX),
            (row, 1),
            (row, -i64::MAX),
            (superseded, -1),
        ],
        Resident,
    )
    .unwrap();
    assert_eq!(batch.watermark(), &[0x51; 32]);
    assert_eq!(batch.changes(), &[(superseded, -1), (row, 1)]);
    assert!(batch.admitted_bytes() >= 4 * size_of::<([u128; 3], i64)>());
    let cancelled = ChangeBatch::new(
        [0x52_u8; 32],
        [
            ([1_u64, 2, 3, 4], i64::MIN),
            ([1, 2, 3, 4], i64::MAX),
            ([1, 2, 3, 4], 1),
        ],
        Resident,
    )
    .unwrap();
    assert_eq!(cancelled.changes(), []);
    assert_eq!(cancelled.watermark(), &[0x52; 32]);
    assert!(matches!(
        ChangeBatch::new((), [(row, i64::MIN), (row, -1)], Resident),
        Err(ChangeError::MultiplicityOutOfRange { weight }) if weight == i128::from(i64::MIN) - 1
    ));
}

fn head_probes_preserve_native_targets_and_original_guard_batches() {
    use dictionary::{DictionaryTerm, DictionaryValue};
    use host_dictionary::{HostDictionary, SourceLost};
    use purrdf_datalog::clause::ReadSource;
    use purrdf_datalog::seminaive::{
        EvaluationSession, ProbeError, ResumeProgress, SessionContext,
    };
    use purrdf_hash::hex::Digest32;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Echo(AtomicUsize);
    impl GuardEvaluator<HostDictionary, 3> for Echo {
        fn evaluate(
            &self,
            call: &GuardCall<'_, HostDictionary, 3>,
        ) -> Result<GuardRows<u64>, purrdf_datalog::guard::CallbackError<SourceLost>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            let DictionaryTerm::Id(value) = call.inputs[0] else {
                panic!("the original guard receives a native identity");
            };
            Ok(vec![vec![DictionaryValue::Id(value)]])
        }
    }
    let atom = |predicate, object| {
        ClauseAtom::triple(
            ClauseTerm::var("x"),
            ClauseTerm::iri(predicate),
            ClauseTerm::var(object),
        )
    };
    let program = compile(vec![
        DlClause::datalog(
            atom("https://example.org/result", "value"),
            vec![atom("https://example.org/p", "y")],
        )
        .with_guards(vec![Guard::assign("echo", vec!["y".into()], "value")]),
    ])
    .unwrap();
    let mut dictionary = HostDictionary {
        surfaces: [
            (7, "<https://example.org/p>".into()),
            (11, "<https://example.org/result>".into()),
        ]
        .into_iter()
        .collect(),
        ..HostDictionary::default()
    };
    const FIRST: u64 = 1 << 54;
    // This adapter deliberately compares canonical lexical spellings. The
    // initial model's sorted publication therefore needs its original terms;
    // subsequent bound-query projection counts start only after initialization.
    for offset in 0..4096 {
        dictionary.surfaces.insert(
            FIRST + offset,
            format!("<https://example.org/node/{offset:04}>"),
        );
        dictionary.surfaces.insert(
            u64::MAX - offset,
            format!("<https://example.org/value/{offset:04}>"),
        );
    }
    let mut input = RelationStore::<_, 3>::with_dictionary(dictionary);
    let target = [FIRST + 17, 11, u64::MAX - 17];
    let mut original = None;
    for offset in 0..4096 {
        let (_, _, row) = input
            .insert_ids([FIRST + offset, 7, u64::MAX - offset])
            .unwrap()
            .unwrap();
        if offset == 17 {
            original = Some(row);
        }
    }
    let guards = Echo(AtomicUsize::new(0));
    let options = EvalOptions::default()
        .with_derivation_mode(DerivationMode::ModelOnly)
        .with_max_join_steps(u64::MAX);
    let mut session = EvaluationSession::new(
        &program,
        input,
        &guards,
        SessionContext {
            snapshot: Digest32::new([0x61; 32]),
            guards: Digest32::new([0x62; 32]),
            evidence: Digest32::new([0x63; 32]),
        },
        options,
    )
    .unwrap();
    assert!(matches!(
        session.probe_head(0, 0, target),
        Err(ProbeError::ModelIncomplete)
    ));
    let initialized = session
        .resume(session.binding(), options, None)
        .expect("the original native model initializes");
    assert!(
        matches!(initialized, ResumeProgress::Complete),
        "{initialized:?}"
    );
    assert!(matches!(
        session.probe_head(1, 0, target),
        Err(ProbeError::RuleOutOfBounds {
            rule: 1,
            available: 1
        })
    ));
    assert!(matches!(
        session.probe_head(0, 1, target),
        Err(ProbeError::HeadOutOfBounds {
            rule: 0,
            head: 1,
            available: 1
        })
    ));
    let calls = guards.0.load(Ordering::Relaxed);
    let resolves = session
        .partial_model()
        .unwrap()
        .facts()
        .interner()
        .resolves
        .load(Ordering::Relaxed);
    {
        let mut probe = session.probe_head(0, 0, target).unwrap();
        assert!(matches!(
            probe.resume(0, None),
            Ok(ResumeProgress::Paused(_))
        ));
        assert_eq!(probe.join_steps(), 0);
        assert!(matches!(probe.witness(), Err(ProbeError::ProbeIncomplete)));
        assert_eq!(guards.0.load(Ordering::Relaxed), calls);
        let mut ceiling = 1;
        loop {
            if matches!(
                probe.resume(ceiling, None).unwrap(),
                ResumeProgress::Complete
            ) {
                break;
            }
            ceiling += 1;
            assert!(
                ceiling < 16,
                "a bound row must not enumerate 4,095 unrelated rows"
            );
        }
        assert_eq!(
            guards.0.load(Ordering::Relaxed),
            calls + 1,
            "returned guard rows are never replayed"
        );
        assert!(probe.join_steps() <= 4);
        let witness = probe.witness().unwrap().unwrap();
        assert_eq!(
            (witness.rule(), witness.head(), witness.terms()),
            (0, 0, &target)
        );
        assert_eq!(
            witness.premises().collect::<Vec<_>>(),
            vec![(
                ReadSource::Evaluation,
                original.unwrap(),
                &[target[0], 7, target[2]]
            )]
        );
        assert_eq!(
            session
                .partial_model()
                .unwrap()
                .facts()
                .interner()
                .resolves
                .load(Ordering::Relaxed),
            resolves
        );
        let projected = witness.derivation().unwrap();
        assert_eq!(projected.fact().subject, "<https://example.org/node/0017>");
        assert_eq!(projected.sources().len(), 1);
    }
    {
        let mut probe = session.probe_head(0, 0, [target[0], 11, 42]).unwrap();
        assert!(matches!(
            probe.resume(u64::MAX, None),
            Ok(ResumeProgress::Complete)
        ));
        assert!(
            probe.witness().unwrap().is_none(),
            "a different guard output cannot overwrite the requested native target"
        );
    }
    {
        let mut probe = session.probe_head(0, 0, target).unwrap();
        let model = session.partial_model().unwrap();
        let dictionary = model.facts().interner();
        dictionary.lost.store(true, Ordering::Relaxed);
        assert!(matches!(
            probe.resume(u64::MAX, None),
            Err(ProbeError::Failed(seminaive::EvalError::Source(
                SourceLost(99)
            )))
        ));
        dictionary.lost.store(false, Ordering::Relaxed);
        assert!(matches!(
            probe.resume(u64::MAX, None),
            Err(ProbeError::Failed(seminaive::EvalError::Source(
                SourceLost(99)
            )))
        ));
    }
    session.take_complete().unwrap();
    assert!(matches!(
        session.probe_head(0, 0, target),
        Err(ProbeError::ModelTaken)
    ));
}

fn head_probes_bind_variable_predicate_and_graph_partitions() {
    use purrdf_datalog::proof::{ProofArena, ProofContext};
    use purrdf_datalog::seminaive::{EvaluationSession, ResumeProgress, SessionContext};
    use purrdf_hash::hex::Digest32;

    let atom = |subject, predicate, object, graph| {
        ClauseAtom::quad(
            ClauseTerm::var(subject),
            predicate,
            ClauseTerm::var(object),
            ClauseTerm::var(graph),
        )
    };
    let rules = vec![DlClause::datalog(
        atom("x", ClauseTerm::var("p"), "z", "g"),
        vec![
            atom("x", ClauseTerm::var("p"), "y", "g"),
            atom("y", ClauseTerm::iri("https://example.org/next"), "z", "g"),
        ],
    )];
    let program = compile(rules.clone()).unwrap();
    let mut input = RelationStore::new();
    for row in [
        ["a", "p", "b", "g1"],
        ["b", "next", "c", "g1"],
        ["a", "p", "b", "g2"],
        ["b", "next", "d", "g2"],
    ] {
        let row = row.map(|term| format!("<https://example.org/{term}>"));
        input
            .insert_row(row.each_ref().map(String::as_str))
            .unwrap();
    }
    for index in 0..1024 {
        let subject = format!("<https://example.org/noise-{index}>");
        let predicate = format!("<https://example.org/predicate-{index}>");
        let graph = format!("<https://example.org/graph-{index}>");
        input
            .insert_row([&subject, &predicate, "<https://example.org/b>", &graph])
            .unwrap();
    }
    let options = EvalOptions::default().with_derivation_mode(DerivationMode::Record);
    let cold = evaluate_guarded(&program, input.clone(), &NoGuards, &options, None).unwrap();
    let context = ProofContext::new(&rules, &input, cold.facts());
    let mut session = EvaluationSession::new(
        &program,
        input.clone(),
        &NoGuards,
        SessionContext {
            snapshot: Digest32::new([0x91; 32]),
            guards: Digest32::new([0x92; 32]),
            evidence: Digest32::new([0x93; 32]),
        },
        options,
    )
    .unwrap();
    assert!(matches!(
        session.resume(session.binding(), options, None),
        Ok(ResumeProgress::Complete)
    ));
    for (object, graph, present) in [("c", "g1", true), ("d", "g2", true), ("c", "g2", false)] {
        let model = session.partial_model().unwrap();
        let target = ["a", "p", object, graph].map(|term| {
            model
                .facts()
                .term_id(&format!("<https://example.org/{term}>"))
                .unwrap()
        });
        let mut reference = session.probe_head(0, 0, target).unwrap();
        assert!(matches!(
            reference.resume(u64::MAX, None),
            Ok(ResumeProgress::Complete)
        ));
        let steps = reference.join_steps();
        assert!(
            steps <= 4,
            "bound query credits stay independent of 1,024 unrelated partitions"
        );
        let expected = reference
            .witness()
            .unwrap()
            .map(|witness| witness.derivation().unwrap());
        assert_eq!(expected.is_some(), present);
        for cut in 0..=steps {
            let mut probe = session.probe_head(0, 0, target).unwrap();
            if !matches!(probe.resume(cut, None).unwrap(), ResumeProgress::Complete) {
                assert!(matches!(
                    probe.resume(steps, None),
                    Ok(ResumeProgress::Complete)
                ));
            }
            assert_eq!(probe.join_steps(), steps);
            assert_eq!(
                probe
                    .witness()
                    .unwrap()
                    .map(|witness| witness.derivation().unwrap()),
                expected
            );
        }
        if let Some(derivation) = expected {
            assert_eq!(
                cold.derivations()
                    .unwrap()
                    .iter()
                    .find(|proof| proof.fact() == derivation.fact()),
                Some(&derivation)
            );
            let mut arena = ProofArena::default();
            let premises = derivation
                .sources()
                .iter()
                .map(|source| arena.axiom(source.clone()).unwrap())
                .collect::<Vec<_>>();
            let root = arena
                .by_rule_head(derivation.fact().clone(), 0, 0, &premises)
                .unwrap();
            assert_eq!(arena.check(root, &context).unwrap(), *derivation.fact());
        }
    }
    assert_eq!(
        session.partial_model().unwrap().facts().row_count(),
        cold.facts().row_count()
    );
}

fn head_probes_retain_returned_guard_batches_at_every_credit_cut() {
    use dictionary::DictionaryValue;
    use purrdf_datalog::id::TermId;
    use purrdf_datalog::seminaive::{EvaluationSession, ResumeProgress, SessionContext};
    use purrdf_datalog::store::TermInterner;
    use purrdf_hash::hex::Digest32;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct Stopped;
    impl purrdf_datalog::stop::StopSignal for Stopped {
        fn stopped(&self) -> bool {
            true
        }
    }
    struct Batch {
        calls: AtomicUsize,
        values: [TermId; 3],
    }
    impl GuardEvaluator<TermInterner, 3> for Batch {
        fn evaluate(
            &self,
            _: &GuardCall<'_, TermInterner, 3>,
        ) -> Result<GuardRows, purrdf_datalog::guard::CallbackError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(self
                .values
                .iter()
                .map(|&value| vec![DictionaryValue::Id(value)])
                .collect())
        }
    }
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    input.insert_row(["a", "seed", "b"]).unwrap();
    let a = input.term_id("a").unwrap();
    let b = input.term_id("b").unwrap();
    let guards = Batch {
        calls: AtomicUsize::new(0),
        values: [b, a, b],
    };
    let program = compile(vec![
        DlClause::datalog(
            triple_pattern("x", "out", "z"),
            vec![triple_pattern("x", "seed", "y")],
        )
        .with_guards(vec![Guard::assign("batch", vec!["y".into()], "z")]),
    ])
    .unwrap();
    let options = EvalOptions::default().with_derivation_mode(DerivationMode::Record);
    let mut session = EvaluationSession::new(
        &program,
        input,
        &guards,
        SessionContext {
            snapshot: Digest32::new([0x81; 32]),
            guards: Digest32::new([0x82; 32]),
            evidence: Digest32::new([0x83; 32]),
        },
        options,
    )
    .unwrap();
    assert!(matches!(
        session.resume(session.binding(), options, None),
        Ok(ResumeProgress::Complete)
    ));
    let predicate = session
        .partial_model()
        .unwrap()
        .facts()
        .term_id("out")
        .unwrap();
    for object in [a, b] {
        let target = [a, predicate, object];
        let mut reference = session.probe_head(0, 0, target).unwrap();
        assert!(matches!(
            reference.resume(u64::MAX, None),
            Ok(ResumeProgress::Complete)
        ));
        let steps = reference.join_steps();
        let expected = reference.witness().unwrap().unwrap().derivation().unwrap();
        for cut in 0..=steps {
            let before = guards.calls.load(Ordering::Relaxed);
            let mut probe = session.probe_head(0, 0, target).unwrap();
            assert!(matches!(
                probe.resume(u64::MAX, Some(&Stopped)),
                Ok(ResumeProgress::Paused(seminaive::EvalError::Stopped { .. }))
            ));
            assert_eq!(probe.join_steps(), 0);
            assert_eq!(guards.calls.load(Ordering::Relaxed), before);
            let first = probe.resume(cut, None).unwrap();
            if !matches!(first, ResumeProgress::Complete) {
                let consumed = probe.join_steps();
                let callbacks = guards.calls.load(Ordering::Relaxed);
                assert!(matches!(
                    probe.resume(u64::MAX, Some(&Stopped)),
                    Ok(ResumeProgress::Paused(seminaive::EvalError::Stopped { .. }))
                ));
                assert_eq!(probe.join_steps(), consumed);
                assert_eq!(guards.calls.load(Ordering::Relaxed), callbacks);
                assert!(matches!(
                    probe.resume(cut, None),
                    Ok(ResumeProgress::Paused(_))
                ));
                assert!(matches!(
                    probe.resume(steps, None),
                    Ok(ResumeProgress::Complete)
                ));
            }
            assert_eq!(probe.join_steps(), steps, "cut {cut}");
            assert_eq!(
                probe.witness().unwrap().unwrap().derivation().unwrap(),
                expected,
                "cut {cut}"
            );
            assert_eq!(
                guards.calls.load(Ordering::Relaxed),
                before + 1,
                "cut {cut}: the original three-row batch is never replayed"
            );
        }
    }
}

fn head_probes_preserve_factor_cycles_negation_and_independent_proofs() {
    use purrdf_datalog::clause::HeadDisjunct;
    use purrdf_datalog::proof::{ProofArena, ProofContext};
    use purrdf_datalog::seminaive::{
        EvaluationSession, ResumeProgress, RoundExecution, SessionContext,
    };
    use purrdf_datalog::store::TermInterner;
    use purrdf_hash::hex::Digest32;

    let atom = |s: &str, p: &str, o: &str| {
        ClauseAtom::triple(
            ClauseTerm::var(s),
            ClauseTerm::literal(p),
            ClauseTerm::var(o),
        )
    };
    let connected = vec![atom("x", "p", "y"), atom("y", "q", "z")];
    let mut factored = connected.clone();
    factored.push(atom("u", "noise", "v"));
    let mut cyclic = connected.clone();
    cyclic.push(atom("z", "r", "x"));
    let mut negative = connected;
    negative.push(atom("x", "blocked", "z").into_negated());
    let rules = vec![
        DlClause::new(
            vec![HeadDisjunct::new(vec![
                atom("x", "out", "z"),
                atom("u", "aux", "v"),
            ])],
            Vec::new(),
            factored,
        ),
        DlClause::datalog(atom("x", "cycle", "z"), cyclic),
        DlClause::datalog(atom("x", "clear", "z"), negative),
        DlClause::datalog(atom("x", "self", "x"), vec![atom("x", "p", "y")]),
    ];
    let program = compile(rules.clone()).unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    for row in [
        ["a", "p", "b"],
        ["b", "q", "c"],
        ["c", "r", "a"],
        ["a", "p", "b2"],
        ["b2", "q", "c"],
        ["d", "p", "e"],
        ["e", "q", "f"],
        ["f", "r", "d"],
        ["j", "noise", "k"],
        ["l", "noise", "m"],
        ["a", "blocked", "c"],
    ] {
        input.insert_row(row).unwrap();
    }
    for execution in [RoundExecution::Sequential, RoundExecution::Parallel] {
        let options = EvalOptions::default()
            .with_derivation_mode(DerivationMode::Record)
            .with_round_execution(execution);
        let mut session = EvaluationSession::new(
            &program,
            input.clone(),
            &NoGuards,
            SessionContext {
                snapshot: Digest32::new([0x71; 32]),
                guards: Digest32::new([0x72; 32]),
                evidence: Digest32::new([0x73; 32]),
            },
            options,
        )
        .unwrap();
        assert!(matches!(
            session.resume(session.binding(), options, None),
            Ok(ResumeProgress::Complete)
        ));
        let before = session.partial_model().unwrap().facts().facts_sorted();
        let mut selected = Vec::new();
        for (rule, head, surfaces) in [
            (0, 0, ["a", "out", "c"]),
            (0, 1, ["j", "aux", "k"]),
            (1, 0, ["a", "cycle", "c"]),
            (2, 0, ["d", "clear", "f"]),
        ] {
            let model = session.partial_model().unwrap();
            let target = surfaces.map(|surface| model.facts().term_id(surface).unwrap());
            let mut reference = session.probe_head(rule, head, target).unwrap();
            assert!(matches!(
                reference.resume(u64::MAX, None),
                Ok(ResumeProgress::Complete)
            ));
            let steps = reference.join_steps();
            let expected = reference.witness().unwrap().unwrap().derivation().unwrap();
            assert_eq!((expected.rule(), expected.head()), (rule, head));
            for cut in 0..=steps {
                let mut probe = session.probe_head(rule, head, target).unwrap();
                let first = probe.resume(cut, None).unwrap();
                if !matches!(first, ResumeProgress::Complete) {
                    assert!(matches!(
                        probe.resume(steps, None),
                        Ok(ResumeProgress::Complete)
                    ));
                }
                assert_eq!(probe.join_steps(), steps, "head {head}, cut {cut}");
                assert_eq!(
                    probe.witness().unwrap().unwrap().derivation().unwrap(),
                    expected
                );
            }
            selected.push(expected);
        }
        for (rule, surfaces) in [
            (2, ["a", "clear", "c"]), // blocked negative premise
            (3, ["a", "self", "c"]),  // repeated head variable cannot unify
            (0, ["a", "p", "c"]),     // authored head constant differs
        ] {
            let model = session.partial_model().unwrap();
            let target = surfaces.map(|surface| model.facts().term_id(surface).unwrap());
            let mut probe = session.probe_head(rule, 0, target).unwrap();
            assert!(matches!(
                probe.resume(u64::MAX, None),
                Ok(ResumeProgress::Complete)
            ));
            assert!(probe.witness().unwrap().is_none());
            if rule != 2 {
                assert_eq!(probe.join_steps(), 0);
            }
        }
        assert_eq!(
            session.partial_model().unwrap().facts().facts_sorted(),
            before
        );
        let result = session.take_complete().unwrap();
        let context = ProofContext::new(&rules, &input, result.facts());
        for derivation in selected {
            let original = result
                .derivations()
                .unwrap()
                .iter()
                .find(|proof| proof.fact() == derivation.fact())
                .unwrap();
            assert_eq!(
                &derivation, original,
                "the bound producer selects the canonical cold witness"
            );
            let mut arena = ProofArena::<3>::default();
            let premises = derivation
                .sources()
                .iter()
                .map(|source| arena.axiom(source.clone()).unwrap())
                .collect::<Vec<_>>();
            let root = arena
                .by_rule_head(
                    derivation.fact().clone(),
                    derivation.rule(),
                    derivation.head(),
                    &premises,
                )
                .unwrap();
            assert_eq!(arena.check(root, &context).unwrap(), *derivation.fact());
        }
    }
}

/// A head probe asks whether a rule derives a fact, so an application whose conclusion is
/// one of its own premises is a witness, although the fixpoint gains nothing from it.
fn a_head_probe_finds_an_application_that_restates_its_premise() {
    use purrdf_datalog::seminaive::{EvaluationSession, ResumeProgress, SessionContext};
    use purrdf_datalog::store::TermInterner;
    use purrdf_hash::hex::Digest32;

    let atom = |s: &str, p: ClauseTerm, o: &str| {
        ClauseAtom::triple(ClauseTerm::var(s), p, ClauseTerm::var(o))
    };
    let same = |s: &str, o: &str| atom(s, ClauseTerm::literal("same"), o);
    let any = |s: &str, o: &str| atom(s, ClauseTerm::var("p"), o);
    let program = compile(vec![
        DlClause::datalog(same("y", "x"), vec![same("x", "y")]),
        DlClause::datalog(same("x", "z"), vec![same("x", "y"), same("y", "z")]),
        DlClause::datalog(any("t", "o"), vec![same("s", "t"), any("s", "o")]),
    ])
    .unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    for row in [["a", "same", "a"], ["a", "knows", "b"]] {
        input.insert_row(row).unwrap();
    }
    let options = EvalOptions::default();
    let mut session = EvaluationSession::new(
        &program,
        input,
        &NoGuards,
        SessionContext {
            snapshot: Digest32::new([0x81; 32]),
            guards: Digest32::new([0x82; 32]),
            evidence: Digest32::new([0x83; 32]),
        },
        options,
    )
    .unwrap();
    assert!(matches!(
        session.resume(session.binding(), options, None),
        Ok(ResumeProgress::Complete)
    ));
    let model = session.partial_model().unwrap();
    let facts = model.facts();
    assert_eq!(facts.row_count(), 2, "no rule adds a fact");
    let equal = ["a", "same", "a"];
    let known = ["a", "knows", "b"];
    for (rule, fact, premises) in [
        (0, equal, vec![equal]),
        (1, equal, vec![equal, equal]),
        (2, equal, vec![equal, equal]),
        (2, known, vec![equal, known]),
    ] {
        let target = fact.map(|surface| facts.term_id(surface).unwrap());
        let mut probe = session.probe_head(rule, 0, target).unwrap();
        // One step at a time, so that a resumed probe is covered as well.
        let mut ceiling = 0;
        while !matches!(
            probe.resume(ceiling, None).unwrap(),
            ResumeProgress::Complete
        ) {
            ceiling += 1;
            assert!(ceiling < 32, "rule {rule} on {fact:?} does not finish");
        }
        let witness = probe.witness().unwrap();
        let witness = witness.unwrap_or_else(|| panic!("rule {rule} derives {fact:?}"));
        let derivation = witness.derivation().unwrap();
        assert_eq!(derivation.rule(), rule);
        let sources = derivation
            .sources()
            .iter()
            .map(|fact| [&*fact.subject, &*fact.predicate, &*fact.object])
            .collect::<Vec<[&str; 3]>>();
        assert_eq!(sources, premises, "rule {rule} on {fact:?}");
    }
}

fn assert_native_grounding<const N: usize>(
    rules: &[DlClause<N>],
    input: &RelationStore<purrdf_datalog::store::TermInterner, N>,
    model: &RelationStore<purrdf_datalog::store::TermInterner, N>,
    mut proofs: Vec<seminaive::Derivation<N>>,
) where
    purrdf_datalog::store::Arity<N>: purrdf_datalog::store::StoreShape<N>,
{
    proofs.sort_by_key(seminaive::Derivation::proof_height);
    let mut arena = purrdf_datalog::proof::ProofArena::<N>::default();
    let mut established = std::collections::BTreeMap::new();
    for fact in input.facts_sorted() {
        established.insert(fact.clone(), arena.axiom(fact).unwrap());
    }
    let context = purrdf_datalog::proof::ProofContext::new(rules, input, model);
    for proof in proofs {
        let premises = proof
            .sources()
            .iter()
            .map(|source| established[source])
            .collect::<Vec<_>>();
        let root = arena
            .by_rule_head(proof.fact().clone(), proof.rule(), proof.head(), &premises)
            .unwrap();
        assert_eq!(arena.check(root, &context).unwrap(), *proof.fact());
        established.insert(proof.fact().clone(), root);
    }
    assert_eq!(
        established.len(),
        model.row_count(),
        "every live fact has an independently checked grounding"
    );
}

fn maintained_transactions_retract_cycles_repair_alternatives_and_negation() {
    use purrdf_datalog::maintenance::ChangeBatch;
    use purrdf_datalog::seminaive::{Maintained, ResumeProgress, SessionContext};
    use purrdf_datalog::store::TermInterner;
    use purrdf_hash::hex::Digest32;
    use purrdf_lex::allocation::Resident;
    let atom = |s: &str, p: &str, o: &str| triple_pattern(s, p, o);
    let rules = vec![
        DlClause::datalog(atom("x", "reach", "y"), vec![atom("x", "edge", "y")]),
        DlClause::datalog(
            atom("x", "reach", "z"),
            vec![atom("x", "reach", "y"), atom("y", "edge", "z")],
        ),
        DlClause::datalog(atom("x", "p", "y"), vec![atom("x", "ground", "y")]),
        DlClause::datalog(atom("x", "q", "y"), vec![atom("x", "p", "y")]),
        DlClause::datalog(atom("x", "p", "y"), vec![atom("x", "q", "y")]),
        DlClause::datalog(
            atom("x", "clear", "y"),
            vec![
                atom("x", "reach", "y"),
                atom("x", "blocked", "y").into_negated(),
            ],
        ),
    ];
    let program = compile(rules.clone()).unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    for row in [
        ["a", "edge", "b"],
        ["b", "edge", "c"],
        ["a", "edge", "d"],
        ["d", "edge", "c"],
        ["x", "ground", "x"],
        ["a", "blocked", "c"],
    ] {
        input.insert_row(row).unwrap();
    }
    let blocked = ["a", "blocked", "c"].map(|s| input.term_id(s).unwrap());
    input.remove_ids(blocked).unwrap();
    let options = EvalOptions::default().with_derivation_mode(DerivationMode::Record);
    let mut maintained = Maintained::<u64, Resident, _, 3>::new(
        &program,
        input.clone(),
        &NoGuards,
        SessionContext {
            snapshot: Digest32::new([0x81; 32]),
            guards: Digest32::new([0x82; 32]),
            evidence: Digest32::new([0x83; 32]),
        },
        options,
    )
    .unwrap();
    assert!(matches!(
        maintained.resume(options, None),
        Ok(ResumeProgress::Complete)
    ));
    let target = ["a", "reach", "c"].map(|s| maintained.facts().unwrap().term_id(s).unwrap());
    let original = maintained
        .facts()
        .unwrap()
        .rows_from(0)
        .find(|(_, ids)| *ids == target)
        .unwrap()
        .0;
    for (index, (surfaces, delta)) in [
        (["a", "edge", "b"], -1), // Survives through d, preserving its original handle.
        (["x", "ground", "x"], -1), // Final grounding of a positive cycle disappears.
        (["a", "blocked", "c"], 1),
        (["a", "blocked", "c"], -1),
        (["a", "edge", "b"], 1),
        (["a", "edge", "d"], -1),
    ]
    .into_iter()
    .enumerate()
    {
        let ids = surfaces.map(|s| maintained.facts().unwrap().term_id(s).unwrap());
        maintained
            .apply(ChangeBatch::new(index as u64, [(ids, delta)], Resident).unwrap())
            .unwrap();
        assert_eq!(maintained.pending_watermark(), Some(&(index as u64)));
        assert!(
            maintained.facts().is_err(),
            "pending deletion cannot publish stale certainty"
        );
        if delta < 0 {
            input.remove_ids(ids).unwrap();
        } else {
            input.insert_ids(ids).unwrap();
        }
        assert!(matches!(
            maintained.resume(options, None),
            Ok(ResumeProgress::Complete)
        ));
        assert_eq!(maintained.applied_watermark(), Some(&(index as u64)));
        let cold = evaluate_guarded(&program, input.clone(), &NoGuards, &options, None).unwrap();
        let model = maintained.facts().unwrap();
        assert_eq!(
            model.facts_sorted(),
            cold.facts().facts_sorted(),
            "transaction {index}"
        );
        let mut proofs = Vec::new();
        for (_, terms) in model.rows_from(0) {
            if let Some(witness) = maintained.witness(terms).unwrap() {
                let proof = witness.derivation().unwrap();
                let expected = cold
                    .derivations()
                    .unwrap()
                    .iter()
                    .find(|p| p.fact() == proof.fact())
                    .unwrap();
                assert_eq!(&proof, expected, "transaction {index}");
                proofs.push(proof);
            }
        }
        assert_native_grounding(&rules, &input, model, proofs);
        assert_eq!(
            model
                .rows_from(0)
                .find(|(_, ids)| *ids == target)
                .unwrap()
                .0,
            original,
            "an alternative proof preserves the original native row handle"
        );
        if index >= 1 {
            assert!(!model.contains_row(["x", "p", "x"]));
            assert!(!model.contains_row(["x", "q", "x"]));
        }
    }
}

#[derive(Debug)]
struct PollStop {
    remaining: std::sync::atomic::AtomicUsize,
    polls: std::sync::atomic::AtomicUsize,
}
impl purrdf_datalog::stop::StopSignal for PollStop {
    fn stopped(&self) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        self.polls.fetch_add(1, Relaxed);
        self.remaining
            .try_update(Relaxed, Relaxed, |left| left.checked_sub(1))
            .is_err()
    }
}

fn maintained_transactions_resume_every_credit_cut_without_early_acknowledgement() {
    use purrdf_datalog::maintenance::ChangeBatch;
    use purrdf_datalog::seminaive::{Maintained, ResumeProgress, SessionContext};
    use purrdf_datalog::store::TermInterner;
    use purrdf_hash::hex::Digest32;
    use purrdf_lex::allocation::Resident;
    let program = compile(vec![
        DlClause::datalog(
            triple_pattern("x", "path", "y"),
            vec![triple_pattern("x", "edge", "y")],
        ),
        DlClause::datalog(
            triple_pattern("x", "path", "z"),
            vec![
                triple_pattern("x", "path", "y"),
                triple_pattern("y", "edge", "z"),
            ],
        ),
    ])
    .unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    for row in [["a", "edge", "b"], ["b", "edge", "c"], ["a", "edge", "c"]] {
        input.insert_row(row).unwrap();
    }
    input.insert_row(["noise", "unrelated", "noise"]).unwrap();
    let unrelated = input.term_id("unrelated").unwrap();
    let direct = ["a", "edge", "c"].map(|s| input.term_id(s).unwrap());
    let context = SessionContext {
        snapshot: Digest32::new([0x91; 32]),
        guards: Digest32::new([0x92; 32]),
        evidence: Digest32::new([0x93; 32]),
    };
    let options = EvalOptions::default();
    let mut reference = Maintained::<String, Resident, _, 3>::new(
        &program,
        input.clone(),
        &NoGuards,
        context,
        options,
    )
    .unwrap();
    assert!(matches!(
        reference.resume(options, None),
        Ok(ResumeProgress::Complete)
    ));
    let baseline = reference.budget().join_steps();
    reference
        .apply(ChangeBatch::new("commit-original".to_owned(), [(direct, -1)], Resident).unwrap())
        .unwrap();
    assert!(matches!(
        reference.resume(options, None),
        Ok(ResumeProgress::Complete)
    ));
    let total = reference.budget().join_steps();
    let expected = reference.facts().unwrap().facts_sorted();
    assert!(total > baseline);
    for cut in baseline..=total {
        let mut model = Maintained::<String, Resident, _, 3>::new(
            &program,
            input.clone(),
            &NoGuards,
            context,
            options,
        )
        .unwrap();
        assert!(matches!(
            model.resume(options, None),
            Ok(ResumeProgress::Complete)
        ));
        model
            .apply(
                ChangeBatch::new("commit-original".to_owned(), [(direct, -1)], Resident).unwrap(),
            )
            .unwrap();
        let path = model.admit_terms(["a", "path", "c"].map(dictionary::DictionaryTerm::Surface));
        assert!(
            matches!(path, Err(seminaive::MaintenanceError::Busy)),
            "pending input cannot rebind its dictionary"
        );
        let path = reference.facts().unwrap().term_id("path").unwrap();
        let waiting = model.relation(path).unwrap();
        assert_eq!(waiting.status(), seminaive::StratumStatus::Withheld);
        assert!(waiting.rows().is_none());
        assert!(waiting.applied_watermark().is_none());
        assert_eq!(
            waiting.target_watermark().map(String::as_str),
            Some("commit-original")
        );
        let unchanged = model.relation(unrelated).unwrap();
        assert_eq!(unchanged.status(), seminaive::StratumStatus::Complete);
        assert_eq!(unchanged.rows().unwrap().count(), 1);
        assert_eq!(
            unchanged.applied_watermark().map(String::as_str),
            Some("commit-original")
        );
        let first = model
            .resume(options.with_max_join_steps(cut), None)
            .unwrap();
        if let ResumeProgress::Paused(error) = first {
            assert_eq!(
                model.pending_watermark().map(String::as_str),
                Some("commit-original")
            );
            assert!(model.applied_watermark().is_none());
            assert!(model.facts().is_err());
            let prefix = model.relation(path).unwrap();
            assert_eq!(prefix.status(), seminaive::StratumStatus::SoundLowerBound);
            assert!(prefix.applied_watermark().is_none());
            for (_, terms) in prefix.rows().unwrap() {
                let surfaces = terms.map(|id| prefix.dictionary().resolve(id));
                assert!(expected.iter().any(|fact| [
                    fact.subject.as_str(),
                    fact.predicate.as_str(),
                    fact.object.as_str()
                ] == surfaces));
            }
            if let seminaive::EvalError::BudgetExhausted { report, .. } = error {
                assert_eq!(
                    report.join_steps(),
                    cut + 1,
                    "refusal reports cumulative successful work plus the rejected credit"
                );
            } else {
                panic!("unexpected refusal: {error:?}");
            }
            assert!(matches!(
                model.resume(options, None),
                Ok(ResumeProgress::Complete)
            ));
        }
        assert_eq!(
            model.budget().join_steps(),
            total,
            "cut {cut} replays no original native work"
        );
        assert_eq!(model.facts().unwrap().facts_sorted(), expected);
        assert_eq!(
            model.applied_watermark().map(String::as_str),
            Some("commit-original")
        );
        assert!(model.pending_watermark().is_none());
    }
    let start = || {
        let mut owner = Maintained::<String, Resident, _, 3>::new(
            &program,
            input.clone(),
            &NoGuards,
            context,
            options,
        )
        .unwrap();
        assert!(matches!(
            owner.resume(options, None),
            Ok(ResumeProgress::Complete)
        ));
        owner
            .apply(
                ChangeBatch::new("commit-original".to_owned(), [(direct, -1)], Resident).unwrap(),
            )
            .unwrap();
        owner
    };
    let counting = PollStop {
        remaining: std::sync::atomic::AtomicUsize::new(usize::MAX),
        polls: std::sync::atomic::AtomicUsize::new(0),
    };
    let mut counted = start();
    assert!(matches!(
        counted.resume(options, Some(&counting)),
        Ok(ResumeProgress::Complete)
    ));
    let polls = counting.polls.load(std::sync::atomic::Ordering::Relaxed);
    for cut in 0..=polls {
        let signal = PollStop {
            remaining: std::sync::atomic::AtomicUsize::new(cut),
            polls: std::sync::atomic::AtomicUsize::new(0),
        };
        let mut owner = start();
        if let ResumeProgress::Paused(error) = owner.resume(options, Some(&signal)).unwrap() {
            assert!(matches!(error, seminaive::EvalError::Stopped { .. }));
            assert!(owner.facts().is_err());
            assert!(owner.applied_watermark().is_none());
            assert_eq!(
                owner.pending_watermark().map(String::as_str),
                Some("commit-original")
            );
            assert!(matches!(
                owner.resume(options, None),
                Ok(ResumeProgress::Complete)
            ));
        }
        assert_eq!(owner.facts().unwrap().facts_sorted(), expected);
        assert_eq!(
            owner.budget().join_steps(),
            total,
            "stop cut {cut} replays no native work"
        );
        assert_eq!(
            owner.model_delta().unwrap().unwrap().changes(),
            counted.model_delta().unwrap().unwrap().changes()
        );
    }
}

fn maintained_preparation_resumes_every_metadata_credit_without_publishing() {
    use purrdf_datalog::{
        maintenance::ChangeBatch,
        seminaive::{
            Maintained, MaintenanceError, PreparationPause, PreparationProgress, ResumeProgress,
            SessionContext,
        },
        store::TermInterner,
    };
    use purrdf_hash::hex::Digest32;
    use purrdf_lex::allocation::Resident;
    let rules = vec![
        DlClause::datalog(
            triple_pattern("x", "active", "y"),
            vec![
                triple_pattern("x", "edge", "y"),
                triple_pattern("u", "enabled", "v"),
            ],
        ),
        DlClause::datalog(
            triple_pattern("x", "aux", "y"),
            vec![triple_pattern("x", "active", "y")],
        ),
        DlClause::datalog(
            triple_pattern("x", "active", "y"),
            vec![triple_pattern("x", "aux", "y")],
        ),
        DlClause::datalog(
            triple_pattern("x", "clear", "y"),
            vec![
                triple_pattern("x", "active", "y"),
                triple_pattern("x", "blocked", "y").into_negated(),
            ],
        ),
    ];
    let program = compile(rules).unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    input.insert_row(["gate", "enabled", "yes"]).unwrap();
    for index in 0..12 {
        input
            .insert_row([
                &format!("subject-{index}"),
                "edge",
                &format!("object-{index}"),
            ])
            .unwrap();
    }
    input
        .insert_row(["subject-0", "blocked", "object-0"])
        .unwrap();
    let blocked = ["subject-0", "blocked", "object-0"].map(|s| input.term_id(s).unwrap());
    input.remove_ids(blocked).unwrap();
    let enabled = ["gate", "enabled", "yes"].map(|s| input.term_id(s).unwrap());
    let context = SessionContext {
        snapshot: Digest32::new([0xf1; 32]),
        guards: Digest32::new([0xf2; 32]),
        evidence: Digest32::new([0xf3; 32]),
    };
    let options = EvalOptions::default();
    let start = || {
        let mut owner = Maintained::<u64, Resident, _, 3>::new(
            &program,
            input.clone(),
            &NoGuards,
            context,
            options,
        )
        .unwrap();
        assert!(matches!(
            owner.resume(options, None),
            Ok(ResumeProgress::Complete)
        ));
        owner
            .begin(ChangeBatch::new(71, [(enabled, -1), (blocked, 1)], Resident).unwrap())
            .unwrap();
        owner
    };
    let mut reference = start();
    assert_eq!(
        reference.prepare_until(u128::MAX, None).unwrap(),
        PreparationProgress::Ready
    );
    let work = reference.preparation_work();
    assert!(work > 0);
    assert!(matches!(
        reference.resume(options, None),
        Ok(ResumeProgress::Complete)
    ));
    let expected = reference.facts().unwrap().facts_sorted();
    let joins = reference.budget().join_steps();
    let reference_delta = reference.model_delta().unwrap().unwrap();
    let delta = reference_delta.changes();
    println!("preparation_work={work} credit_cuts={}", work + 1);
    for cut in 0..=work {
        let mut owner = start();
        assert_eq!(owner.pending_watermark(), Some(&71));
        assert!(owner.applied_watermark().is_none());
        assert!(owner.facts().is_err());
        let progress = owner.prepare_until(cut, None).unwrap();
        if let PreparationProgress::Paused { consumed, reason } = progress {
            assert!(consumed <= cut);
            assert!(
                matches!(reason, PreparationPause::WorkLimit { limit, needed } if limit == cut && needed > cut)
            );
            assert!(owner.facts().is_err());
            assert_eq!(owner.pending_watermark(), Some(&71));
            assert!(owner.applied_watermark().is_none());
            assert_eq!(
                owner.prepare_until(work, None).unwrap(),
                PreparationProgress::Ready
            );
        }
        assert_eq!(
            owner.preparation_work(),
            work,
            "metadata cut {cut} replays no admitted work"
        );
        assert!(
            owner.facts().is_err(),
            "preparation is not model completion"
        );
        assert!(matches!(
            owner.resume(options, None),
            Ok(ResumeProgress::Complete)
        ));
        assert_eq!(owner.facts().unwrap().facts_sorted(), expected);
        assert_eq!(owner.budget().join_steps(), joins);
        assert_eq!(owner.model_delta().unwrap().unwrap().changes(), delta);
    }
    let transaction_work = reference.transaction_work();
    assert!(transaction_work > work);
    println!(
        "transaction_work={transaction_work} credit_cuts={}",
        transaction_work + 1
    );
    for cut in 0..=transaction_work {
        let mut owner = start();
        match owner.resume_until(options, cut, None) {
            Err(MaintenanceError::WorkLimit {
                limit,
                consumed,
                needed,
            }) => {
                assert_eq!(limit, cut);
                assert_eq!(consumed, owner.transaction_work());
                assert!(consumed <= cut && needed > cut);
                assert!(owner.facts().is_err());
                assert!(owner.applied_watermark().is_none());
                assert_eq!(owner.pending_watermark(), Some(&71));
                assert!(
                    matches!(
                        owner.resume_until(options, transaction_work, None),
                        Ok(ResumeProgress::Complete)
                    ),
                    "work cut {cut}"
                );
            }
            Ok(ResumeProgress::Complete) => {}
            other => panic!("unexpected transaction progress at work cut {cut}: {other:?}"),
        }
        assert_eq!(
            owner.transaction_work(),
            transaction_work,
            "work cut {cut} replays no admitted work"
        );
        assert_eq!(owner.facts().unwrap().facts_sorted(), expected);
        assert_eq!(owner.budget().join_steps(), joins);
        assert_eq!(owner.model_delta().unwrap().unwrap().changes(), delta);
    }
    let mut rejected =
        Maintained::<u64, Resident, _, 3>::new(&program, input, &NoGuards, context, options)
            .unwrap();
    assert!(matches!(
        rejected.resume(options, None),
        Ok(ResumeProgress::Complete)
    ));
    let before = rejected.facts().unwrap().facts_sorted();
    rejected
        .begin(ChangeBatch::new(72, [(enabled, -2)], Resident).unwrap())
        .unwrap();
    assert!(matches!(
        rejected.prepare_until(u128::MAX, None),
        Err(MaintenanceError::Multiplicity { weight: -1 })
    ));
    assert!(rejected.pending_watermark().is_none());
    assert!(rejected.applied_watermark().is_none());
    assert_eq!(rejected.facts().unwrap().facts_sorted(), before);
}

fn maintained_reclaiming_terms_preserve_live_proofs_and_pin_the_latest_delta() {
    use purrdf_datalog::{
        dictionary::{DictionaryTerm, TermDictionary},
        maintenance::ChangeBatch,
        seminaive::{Maintained, ResumeProgress, SessionContext},
        store::{ReclaimingInterner, TermExpired, TermInterner},
    };
    use purrdf_hash::hex::Digest32;
    use purrdf_lex::allocation::Resident;
    let rules = vec![
        DlClause::datalog(
            triple_pattern("x", "path", "y"),
            vec![triple_pattern("x", "edge", "y")],
        ),
        DlClause::datalog(
            triple_pattern("x", "path", "z"),
            vec![
                triple_pattern("x", "path", "y"),
                triple_pattern("y", "edge", "z"),
            ],
        ),
        DlClause::datalog(
            triple_pattern("x", "clear", "y"),
            vec![
                triple_pattern("x", "path", "y"),
                triple_pattern("x", "blocked", "y").into_negated(),
            ],
        ),
    ];
    let program = compile(rules.clone()).unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    let mut seed =
        RelationStore::<ReclaimingInterner, 3>::with_dictionary(ReclaimingInterner::default());
    for row in [
        ["anchor", "edge", "value"],
        ["value", "edge", "tail"],
        ["anchor", "edge", "tail"],
    ] {
        input.insert_row(row).unwrap();
        seed.insert_terms(row.map(DictionaryTerm::Surface)).unwrap();
    }
    let options = EvalOptions::default().with_derivation_mode(DerivationMode::Record);
    let mut model = Maintained::<u64, Resident, _, 3>::new_reclaiming(
        &program,
        seed,
        &NoGuards,
        SessionContext {
            snapshot: Digest32::new([0xe1; 32]),
            guards: Digest32::new([0xe2; 32]),
            evidence: Digest32::new([0xe3; 32]),
        },
        options,
    )
    .unwrap();
    assert!(matches!(
        model.resume(options, None),
        Ok(ResumeProgress::Complete)
    ));
    let initial = model.facts().unwrap();
    let baseline = initial.interner().term_count();
    let bytes = initial.term_bytes();
    let survivor = initial.rows_from(0).next().unwrap().0;
    let target =
        ["anchor", "path", "tail"].map(|s| initial.interner().lookup_term(s).unwrap().unwrap());
    let target_id = initial
        .rows_from(0)
        .find(|(_, row)| *row == target)
        .unwrap()
        .0;
    let mut previous = None;
    for index in 0..512_u64 {
        let text = [
            format!("fresh-subject-{index}"),
            "edge".to_owned(),
            format!("fresh-object-{index}"),
        ];
        let native = model
            .admit_terms(text.each_ref().map(|s| DictionaryTerm::Surface(s)))
            .unwrap();
        assert!(previous.is_none_or(|old| native[0] > old));
        previous = Some(native[0]);
        for (phase, weight) in [1, -1, 0].into_iter().enumerate() {
            let changes: Vec<_> = (weight != 0)
                .then_some((native, weight))
                .into_iter()
                .collect();
            model
                .apply(ChangeBatch::new(index * 3 + phase as u64, changes, Resident).unwrap())
                .unwrap();
            assert!(matches!(
                model.resume(options, None),
                Ok(ResumeProgress::Complete)
            ));
            if weight < 0 {
                assert!(
                    matches!(model.resume(options, None), Ok(ResumeProgress::Complete)),
                    "an already complete transaction retains its delta term pins"
                );
            }
            if weight > 0 {
                input
                    .insert_row(text.each_ref().map(String::as_str))
                    .unwrap();
            }
            if weight < 0 {
                input
                    .remove_row(text.each_ref().map(String::as_str))
                    .unwrap();
            }
            let cold =
                evaluate_guarded(&program, input.clone(), &NoGuards, &options, None).unwrap();
            let facts = model.facts().unwrap();
            let mut rendered = facts
                .rows_from(0)
                .map(|(_, row)| row.map(|id| facts.interner().resolve_term(id).unwrap().to_owned()))
                .collect::<Vec<_>>();
            rendered.sort_unstable();
            let expected = cold
                .facts()
                .facts_sorted()
                .into_iter()
                .map(|fact| [fact.subject, fact.predicate, fact.object])
                .collect::<Vec<_>>();
            assert_eq!(rendered, expected);
            assert_eq!(facts.rows_from(0).next().unwrap().0, survivor);
            let proofs = model
                .witnesses()
                .unwrap()
                .map(|w| w.derivation().unwrap())
                .collect();
            assert_native_grounding(&rules, &input, cold.facts(), proofs);
            let dictionary = facts.interner();
            if weight == 0 {
                assert_eq!(
                    dictionary.resolve_term(native[0]),
                    Err(TermExpired { id: native[0] })
                );
                assert_eq!(dictionary.term_count(), baseline);
                assert_eq!(facts.term_bytes(), bytes);
            } else {
                assert_eq!(dictionary.resolve_term(native[0]).unwrap(), text[0]);
                assert_eq!(dictionary.term_count(), baseline + 2);
                let delta = model.model_delta().unwrap().unwrap();
                assert_eq!(delta.changes().len(), 3);
                for &(row, _) in delta.changes() {
                    for id in row {
                        dictionary.resolve_term(id).unwrap();
                    }
                }
            }
        }
    }
    let direct = ["anchor", "edge", "tail"].map(|s| {
        model
            .facts()
            .unwrap()
            .interner()
            .lookup_term(s)
            .unwrap()
            .unwrap()
    });
    model
        .apply(ChangeBatch::new(1536, [(direct, -1)], Resident).unwrap())
        .unwrap();
    assert!(matches!(
        model.resume(options, None),
        Ok(ResumeProgress::Complete)
    ));
    input.remove_row(["anchor", "edge", "tail"]).unwrap();
    let cold = evaluate_guarded(&program, input.clone(), &NoGuards, &options, None).unwrap();
    assert_eq!(
        model
            .facts()
            .unwrap()
            .rows_from(0)
            .find(|(_, row)| *row == target)
            .unwrap()
            .0,
        target_id
    );
    let proofs = model
        .witnesses()
        .unwrap()
        .map(|w| w.derivation().unwrap())
        .collect();
    assert_native_grounding(&rules, &input, cold.facts(), proofs);
    assert_eq!(model.facts().unwrap().interner().term_count(), baseline);
}

fn maintained_restoration_respects_a_reduced_fact_grant_before_publication() {
    use purrdf_datalog::{
        maintenance::ChangeBatch,
        seminaive::{BudgetResource, Maintained, MaintenanceError, ResumeProgress, SessionContext},
        store::TermInterner,
    };
    use purrdf_hash::hex::Digest32;
    use purrdf_lex::allocation::Resident;
    let rules = vec![
        DlClause::datalog(
            triple_pattern("x", "path", "y"),
            vec![triple_pattern("x", "edge", "y")],
        ),
        DlClause::datalog(
            triple_pattern("x", "path", "y"),
            vec![triple_pattern("x", "backup", "y")],
        ),
    ];
    let program = compile(rules.clone()).unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    input.insert_row(["a", "edge", "b"]).unwrap();
    input.insert_row(["a", "backup", "b"]).unwrap();
    let options = EvalOptions::default();
    let mut owner = Maintained::<u64, Resident, _, 3>::new(
        &program,
        input.clone(),
        &NoGuards,
        SessionContext {
            snapshot: Digest32::new([0xf4; 32]),
            guards: Digest32::new([0xf5; 32]),
            evidence: Digest32::new([0xf6; 32]),
        },
        options,
    )
    .unwrap();
    assert!(matches!(
        owner.resume(options, None),
        Ok(ResumeProgress::Complete)
    ));
    let path = ["a", "path", "b"].map(|s| owner.facts().unwrap().term_id(s).unwrap());
    let original = owner
        .facts()
        .unwrap()
        .rows_from(0)
        .find(|(_, row)| *row == path)
        .unwrap()
        .0;
    // The canonical source-fact order precedes authored rule order.
    let proof = owner.witness(path).unwrap().unwrap().derivation().unwrap();
    let source = &proof.sources()[0];
    let removed = [
        source.subject.as_str(),
        source.predicate.as_str(),
        source.object.as_str(),
    ]
    .map(|s| owner.facts().unwrap().term_id(s).unwrap());
    owner
        .begin(ChangeBatch::new(83, [(removed, -1)], Resident).unwrap())
        .unwrap();
    let mut grant = 0;
    loop {
        match owner.resume_until(options, grant, None) {
            Err(MaintenanceError::WorkLimit { needed, .. }) => {
                if owner.budget().stored_facts() == 1 {
                    break;
                }
                assert!(needed > grant);
                grant = needed;
            }
            other => panic!("restoration must retain a boundary after over-deletion: {other:?}"),
        }
    }
    let reduced = options.with_max_stored_facts(1);
    assert!(matches!(
        owner.resume_until(reduced, u128::MAX, None),
        Ok(ResumeProgress::Paused(
            seminaive::EvalError::BudgetExhausted {
                resource: BudgetResource::StoredFacts,
                ..
            }
        ))
    ));
    assert_eq!(
        owner.budget().stored_facts(),
        1,
        "restoration refuses before the extra live fact"
    );
    assert!(owner.facts().is_err());
    assert!(owner.applied_watermark().is_none());
    assert_eq!(owner.pending_watermark(), Some(&83));
    assert!(matches!(
        owner.resume_until(options.with_max_stored_facts(2), u128::MAX, None),
        Ok(ResumeProgress::Complete)
    ));
    assert_eq!(
        owner
            .facts()
            .unwrap()
            .rows_from(0)
            .find(|(_, row)| *row == path)
            .unwrap()
            .0,
        original
    );
    assert_eq!(
        owner.model_delta().unwrap().unwrap().changes(),
        &[(removed, -1)]
    );
    input.remove_ids(removed).unwrap();
    let cold = evaluate_guarded(&program, input.clone(), &NoGuards, &options, None).unwrap();
    assert_eq!(
        owner.facts().unwrap().facts_sorted(),
        cold.facts().facts_sorted()
    );
    let proofs = owner
        .witnesses()
        .unwrap()
        .map(|w| w.derivation().unwrap())
        .collect();
    assert_native_grounding(&rules, &input, cold.facts(), proofs);
}

fn maintained_reclaiming_settlement_resumes_every_stop_cut() {
    use purrdf_datalog::{
        dictionary::{DictionaryTerm, TermDictionary},
        maintenance::ChangeBatch,
        seminaive::{Maintained, ResumeProgress, SessionContext},
        store::ReclaimingInterner,
    };
    use purrdf_hash::hex::Digest32;
    use purrdf_lex::allocation::Resident;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    let program = compile(vec![DlClause::datalog(
        triple_pattern("x", "path", "y"),
        vec![triple_pattern("x", "edge", "y")],
    )])
    .unwrap();
    let options = EvalOptions::default();
    let start = || {
        let mut seed =
            RelationStore::<ReclaimingInterner, 3>::with_dictionary(ReclaimingInterner::default());
        seed.insert_terms(["anchor", "edge", "value"].map(DictionaryTerm::Surface))
            .unwrap();
        let mut model = Maintained::<u64, Resident, _, 3>::new_reclaiming(
            &program,
            seed,
            &NoGuards,
            SessionContext {
                snapshot: Digest32::new([0xe4; 32]),
                guards: Digest32::new([0xe5; 32]),
                evidence: Digest32::new([0xe6; 32]),
            },
            options,
        )
        .unwrap();
        assert!(matches!(
            model.resume(options, None),
            Ok(ResumeProgress::Complete)
        ));
        let baseline = model.facts().unwrap().interner().term_count();
        let mut rows = Vec::new();
        for index in 0..8 {
            let subject = format!("retire-subject-{index}");
            let object = format!("retire-object-{index}");
            rows.push(
                model
                    .admit_terms(
                        [subject.as_str(), "edge", object.as_str()].map(DictionaryTerm::Surface),
                    )
                    .unwrap(),
            );
        }
        model
            .apply(ChangeBatch::new(1, rows.iter().map(|&row| (row, 1)), Resident).unwrap())
            .unwrap();
        assert!(matches!(
            model.resume(options, None),
            Ok(ResumeProgress::Complete)
        ));
        model
            .apply(ChangeBatch::new(2, rows.iter().map(|&row| (row, -1)), Resident).unwrap())
            .unwrap();
        assert!(matches!(
            model.resume(options, None),
            Ok(ResumeProgress::Complete)
        ));
        assert_eq!(
            model.facts().unwrap().interner().term_count(),
            baseline + 16
        );
        model
            .apply(ChangeBatch::new(3, [], Resident).unwrap())
            .unwrap();
        (model, rows, baseline)
    };
    let counting = PollStop {
        remaining: AtomicUsize::new(usize::MAX),
        polls: AtomicUsize::new(0),
    };
    let (mut reference, _, _) = start();
    assert!(matches!(
        reference.resume(options, Some(&counting)),
        Ok(ResumeProgress::Complete)
    ));
    let polls = counting.polls.load(Relaxed);
    assert!(
        polls >= 16,
        "each original candidate has a retirement boundary"
    );
    let expected = reference.facts().unwrap().rows_from(0).collect::<Vec<_>>();
    for cut in 0..=polls {
        let (mut model, rows, baseline) = start();
        let signal = PollStop {
            remaining: AtomicUsize::new(cut),
            polls: AtomicUsize::new(0),
        };
        if let ResumeProgress::Paused(error) = model.resume(options, Some(&signal)).unwrap() {
            assert!(matches!(error, seminaive::EvalError::Stopped { .. }));
            assert!(model.facts().is_err());
            assert_eq!(model.applied_watermark(), Some(&2));
            assert_eq!(model.pending_watermark(), Some(&3));
            assert!(matches!(
                model.resume(options, None),
                Ok(ResumeProgress::Complete)
            ));
        }
        let facts = model.facts().unwrap();
        assert_eq!(facts.rows_from(0).collect::<Vec<_>>(), expected);
        assert_eq!(facts.interner().term_count(), baseline);
        for row in rows {
            assert!(facts.interner().resolve_term(row[0]).is_err());
            assert!(facts.interner().resolve_term(row[2]).is_err());
        }
        assert_eq!(model.model_delta().unwrap().unwrap().changes(), []);
        assert_eq!(model.applied_watermark(), Some(&3));
        assert!(model.pending_watermark().is_none());
    }
}

fn maintained_change_source_preserves_pending_positions_and_original_failures() {
    use purrdf_datalog::{
        id::TermId,
        maintenance::{ChangeApplyError, ChangeBatch, ChangePoll, ChangeSource},
        seminaive::{Maintained, MaintenanceError, ResumeProgress, SessionContext},
        store::TermInterner,
    };
    use purrdf_hash::hex::Digest32;
    use purrdf_lex::allocation::Resident;
    #[derive(Debug)]
    struct HostFailure(u64);
    type Batch = ChangeBatch<String, Resident, TermId, 3>;
    struct Source {
        batches: std::collections::VecDeque<Result<Batch, HostFailure>>,
        polls: usize,
    }
    impl ChangeSource<3> for Source {
        type Id = TermId;
        type Watermark = String;
        type Admission = Resident;
        type Error = HostFailure;
        fn next_change(&mut self) -> ChangePoll<Self, 3> {
            self.polls += 1;
            self.batches.pop_front().transpose()
        }
    }
    let program = compile(vec![DlClause::datalog(
        triple_pattern("x", "path", "y"),
        vec![triple_pattern("x", "edge", "y")],
    )])
    .unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    let ids = input.insert_row(["a", "edge", "b"]).unwrap().unwrap();
    let row = [ids.0, input.term_id("edge").unwrap(), ids.1];
    input.remove_ids(row).unwrap();
    let options = EvalOptions::default();
    let mut model = Maintained::<String, Resident, _, 3>::new(
        &program,
        input,
        &NoGuards,
        SessionContext {
            snapshot: Digest32::new([0xd1; 32]),
            guards: Digest32::new([0xd2; 32]),
            evidence: Digest32::new([0xd3; 32]),
        },
        options,
    )
    .unwrap();
    let mut source = Source {
        batches: std::collections::VecDeque::from([
            Ok(ChangeBatch::new("first".to_owned(), [(row, 1)], Resident).unwrap()),
            Ok(ChangeBatch::new("empty".to_owned(), [], Resident).unwrap()),
            Err(HostFailure(37)),
        ]),
        polls: 0,
    };
    assert!(matches!(
        model.apply_next(&mut source),
        Err(ChangeApplyError::Model(MaintenanceError::InitialIncomplete))
    ));
    assert_eq!(source.polls, 0);
    assert!(matches!(
        model.resume(options, None),
        Ok(ResumeProgress::Complete)
    ));
    assert!(model.apply_next(&mut source).unwrap());
    assert_eq!(model.pending_watermark().map(String::as_str), Some("first"));
    assert!(model.applied_watermark().is_none());
    assert!(matches!(
        model.apply_next(&mut source),
        Err(ChangeApplyError::Model(MaintenanceError::Busy))
    ));
    assert_eq!(source.polls, 1);
    assert!(matches!(
        model.resume(options, None),
        Ok(ResumeProgress::Complete)
    ));
    assert!(model.facts().unwrap().contains_row(["a", "path", "b"]));
    assert!(model.apply_next(&mut source).unwrap());
    assert_eq!(model.applied_watermark().map(String::as_str), Some("first"));
    assert_eq!(model.pending_watermark().map(String::as_str), Some("empty"));
    assert!(matches!(
        model.resume(options, None),
        Ok(ResumeProgress::Complete)
    ));
    assert_eq!(model.model_delta().unwrap().unwrap().changes(), []);
    assert!(matches!(
        model.apply_next(&mut source),
        Err(ChangeApplyError::Source(HostFailure(37)))
    ));
    assert!(!model.apply_next(&mut source).unwrap());
    assert_eq!(source.polls, 4);
    assert_eq!(model.applied_watermark().map(String::as_str), Some("empty"));
    assert!(model.pending_watermark().is_none());
}

fn maintained_transactions_match_seeded_random_signed_histories() {
    use purrdf_datalog::maintenance::ChangeBatch;
    use purrdf_datalog::seminaive::{Maintained, ResumeProgress, SessionContext};
    use purrdf_datalog::store::TermInterner;
    use purrdf_hash::hex::Digest32;
    use purrdf_lex::allocation::Resident;
    for seed in [7, 13, 47, 101, 211, 307, 503, 809] {
        let mut rng = purrdf_testkit::rng::SplitMix64::new(seed);
        let predicates = ["p0", "p1", "p2", "p3"];
        let mut rules = Vec::new();
        for predicate in predicates {
            rules.push(DlClause::datalog(
                triple_pattern("x", predicate, "y"),
                vec![triple_pattern("x", "edge", "y")],
            ));
        }
        for _ in 0..8 {
            let head = predicates[rng.below_usize(predicates.len())];
            let left = predicates[rng.below_usize(predicates.len())];
            let right = predicates[rng.below_usize(predicates.len())];
            let (head, body) = match rng.below(3) {
                0 => (
                    triple_pattern("x", head, "z"),
                    vec![
                        triple_pattern("x", left, "y"),
                        triple_pattern("y", right, "z"),
                    ],
                ),
                1 => (
                    triple_pattern("y", head, "x"),
                    vec![triple_pattern("x", left, "y")],
                ),
                _ => (
                    triple_pattern("x", head, "x"),
                    vec![triple_pattern("x", left, "y")],
                ),
            };
            rules.push(DlClause::datalog(head, body));
        }
        rules.push(DlClause::datalog(
            triple_pattern("x", "clear", "y"),
            vec![
                triple_pattern("x", predicates[rng.below_usize(predicates.len())], "y"),
                triple_pattern("x", "blocked", "y").into_negated(),
            ],
        ));
        rules.push(DlClause::datalog(
            triple_pattern("x", "closed", "y"),
            vec![
                triple_pattern("x", "p0", "y"),
                triple_pattern("x", "clear", "y").into_negated(),
            ],
        ));
        let program = compile(rules).unwrap();
        let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
        let mut rows = Vec::new();
        for predicate in ["edge", "blocked"] {
            for subject in ["a", "b", "c", "d"] {
                for object in ["a", "b", "c", "d"] {
                    let text = [subject, predicate, object];
                    input.insert_row(text).unwrap();
                    rows.push(text.map(|s| input.term_id(s).unwrap()));
                }
            }
        }
        for ids in &rows {
            input.remove_ids(*ids).unwrap();
        }
        let context = SessionContext {
            snapshot: Digest32::new([0xa1; 32]),
            guards: Digest32::new([0xa2; 32]),
            evidence: Digest32::new([0xa3; 32]),
        };
        let options = EvalOptions::default().with_derivation_mode(DerivationMode::Record);
        let mut model = Maintained::<u64, Resident, _, 3>::new(
            &program,
            input.clone(),
            &NoGuards,
            context,
            options,
        )
        .unwrap();
        assert!(matches!(
            model.resume(options, None),
            Ok(ResumeProgress::Complete)
        ));
        let mut weights = [0_i64; 32];
        for transaction in 0..96 {
            let before = model
                .facts()
                .unwrap()
                .rows_from(0)
                .map(|(_, terms)| terms)
                .collect::<std::collections::BTreeSet<_>>();
            let index = rng.below_usize(rows.len());
            let delta = if weights[index] > 0 && rng.below(2) == 0 {
                -1
            } else {
                1
            };
            weights[index] += delta;
            let ids = rows[index];
            if weights[index] == 0 {
                input.remove_ids(ids).unwrap();
            } else {
                input.insert_ids(ids).unwrap();
            }
            model
                .apply(ChangeBatch::new(transaction, [(ids, delta)], Resident).unwrap())
                .unwrap();
            assert!(
                matches!(model.resume(options, None), Ok(ResumeProgress::Complete)),
                "seed {seed}, transaction {transaction}"
            );
            let after = model
                .facts()
                .unwrap()
                .rows_from(0)
                .map(|(_, terms)| terms)
                .collect::<std::collections::BTreeSet<_>>();
            let expected_delta = before
                .difference(&after)
                .map(|&terms| (terms, -1))
                .chain(after.difference(&before).map(|&terms| (terms, 1)))
                .collect::<std::collections::BTreeMap<_, _>>();
            let delta = model.model_delta().unwrap().unwrap();
            assert_eq!(delta.watermark(), &transaction);
            assert_eq!(
                delta
                    .changes()
                    .iter()
                    .copied()
                    .collect::<std::collections::BTreeMap<_, _>>(),
                expected_delta,
                "exact net membership, seed {seed}, transaction {transaction}"
            );
            let rendered = delta
                .changes()
                .iter()
                .map(|(terms, _)| {
                    terms.map(|id| model.facts().unwrap().interner().resolve(id).to_owned())
                })
                .collect::<Vec<_>>();
            assert!(
                rendered.windows(2).all(|pair| pair[0] < pair[1]),
                "delta follows canonical content order"
            );
            let cold =
                evaluate_guarded(&program, input.clone(), &NoGuards, &options, None).unwrap();
            assert_eq!(
                model.facts().unwrap().facts_sorted(),
                cold.facts().facts_sorted(),
                "seed {seed}, transaction {transaction}"
            );
            let mut proofs = Vec::new();
            for (_, terms) in model.facts().unwrap().rows_from(0) {
                if let Some(witness) = model.witness(terms).unwrap() {
                    let actual = witness.derivation().unwrap();
                    assert_eq!(
                        &actual,
                        cold.derivations()
                            .unwrap()
                            .iter()
                            .find(|p| p.fact() == actual.fact())
                            .unwrap(),
                        "seed {seed}, transaction {transaction}"
                    );
                    proofs.push(actual);
                }
            }
            assert_native_grounding(program.rules(), &input, model.facts().unwrap(), proofs);
        }
    }
}

fn maintained_grouped_negation_and_guards_resume_original_triples_and_quads() {
    use purrdf_datalog::{
        guard::Negation,
        maintenance::ChangeBatch,
        seminaive::{Maintained, MaintenanceError, ResumeProgress, SessionContext},
        store::{Arity, StoreShape, TermInterner},
    };
    use purrdf_hash::hex::Digest32;
    use purrdf_lex::allocation::Resident;
    fn check<const N: usize>(atom: impl Fn(&str, &str, &str) -> ClauseAtom<N>)
    where
        Arity<N>: StoreShape<N>,
    {
        let program = compile(vec![
            DlClause::datalog(atom("x", "out", "y"), vec![atom("x", "edge", "y")])
                .with_guards(vec![Guard::not_equal("x", "y")])
                .with_negations(vec![Negation::new(
                    vec![atom("x", "blocked", "z"), atom("z", "marker", "y")],
                    vec![Guard::not_equal("z", "y")],
                )]),
            DlClause::datalog(atom("x", "aux", "y"), vec![atom("x", "out", "y")]),
            DlClause::datalog(atom("x", "out", "y"), vec![atom("x", "aux", "y")]),
        ])
        .unwrap();
        let mut input = RelationStore::<TermInterner, N>::with_dictionary(TermInterner::default());
        for graph in if N == 4 { &["g1", "g2"][..] } else { &[""][..] } {
            for [s, p, o] in [
                ["a", "edge", "b"],
                ["b", "edge", "c"],
                ["a", "edge", "a"],
                ["c", "marker", "b"],
            ] {
                let row = [s, p, o, graph];
                input
                    .insert_row(core::array::from_fn(|index| row[index]))
                    .unwrap();
            }
        }
        let text = ["a", "blocked", "c", "g1"];
        input
            .insert_row(core::array::from_fn(|index| text[index]))
            .unwrap();
        let row = core::array::from_fn(|index| input.term_id(text[index]).unwrap());
        input.remove_ids(row).unwrap();
        let options = EvalOptions::default().with_derivation_mode(DerivationMode::Record);
        let mut model = Maintained::<u64, Resident, _, N>::new(
            &program,
            input.clone(),
            &NoGuards,
            SessionContext {
                snapshot: Digest32::new([0xe1; 32]),
                guards: Digest32::new([0xe2; 32]),
                evidence: Digest32::new([0xe3; 32]),
            },
            options,
        )
        .unwrap();
        let mut limit = 0;
        loop {
            match model.resume_until(options, limit, None) {
                Ok(ResumeProgress::Complete) => break,
                Err(MaintenanceError::WorkLimit { needed, .. }) => {
                    assert!(model.facts().is_err());
                    assert!(model.pending_watermark().is_none());
                    assert!(model.applied_watermark().is_none());
                    limit = needed;
                }
                other => panic!("initial grouped native work: {other:?}"),
            }
        }
        for (position, weight) in [1, -1, 1, -1].into_iter().enumerate() {
            if weight > 0 {
                input.insert_ids(row).unwrap();
            } else {
                input.remove_ids(row).unwrap();
            }
            model
                .begin(ChangeBatch::new(position as u64, [(row, weight)], Resident).unwrap())
                .unwrap();
            let mut limit = 0;
            loop {
                match model.resume_until(options, limit, None) {
                    Ok(ResumeProgress::Complete) => break,
                    Err(MaintenanceError::WorkLimit { needed, .. }) => {
                        assert!(needed > limit);
                        assert_eq!(model.pending_watermark(), Some(&(position as u64)));
                        assert_ne!(model.applied_watermark(), Some(&(position as u64)));
                        limit = needed;
                    }
                    other => panic!("grouped native transaction: {other:?}"),
                }
            }
            let cold =
                evaluate_guarded(&program, input.clone(), &NoGuards, &options, None).unwrap();
            assert_eq!(
                model.facts().unwrap().facts_sorted(),
                cold.facts().facts_sorted()
            );
            let mut proofs = Vec::new();
            for (_, terms) in model.facts().unwrap().rows_from(0) {
                if let Some(witness) = model.witness(terms).unwrap() {
                    let actual = witness.derivation().unwrap();
                    assert_eq!(
                        &actual,
                        cold.derivations()
                            .unwrap()
                            .iter()
                            .find(|proof| proof.fact() == actual.fact())
                            .unwrap()
                    );
                    proofs.push(actual);
                }
            }
            assert_native_grounding(program.rules(), &input, model.facts().unwrap(), proofs);
        }
    }
    check(triple_pattern);
    check(|s, p, o| {
        ClauseAtom::quad(
            ClauseTerm::var(s),
            ClauseTerm::literal(p),
            ClauseTerm::var(o),
            ClauseTerm::var("g"),
        )
    });
}

fn maintained_quad_callbacks_preserve_original_failures_and_poison_the_owner() {
    use host_dictionary::{HostDictionary, SourceLost};
    use purrdf_datalog::{
        guard::{CallbackDiagnostic, CallbackError},
        maintenance::ChangeBatch,
        seminaive::{EvalError, Maintained, MaintenanceError, ResumeProgress, SessionContext},
    };
    use purrdf_hash::hex::Digest32;
    use purrdf_lex::allocation::Resident;
    struct Refuse {
        source: bool,
    }
    impl GuardEvaluator<HostDictionary> for Refuse {
        fn evaluate(
            &self,
            call: &GuardCall<'_, HostDictionary>,
        ) -> Result<GuardRows<u64>, CallbackError<SourceLost>> {
            assert_eq!(
                call.inputs,
                [
                    dictionary::DictionaryTerm::Id(1),
                    dictionary::DictionaryTerm::Id(3)
                ]
            );
            if self.source {
                Err(CallbackError::Source(SourceLost(137)))
            } else {
                Err(CallbackError::Evaluation(
                    "original guard refusal".to_owned(),
                ))
            }
        }
    }
    let atom = |predicate| {
        ClauseAtom::quad(
            ClauseTerm::var("x"),
            ClauseTerm::literal(predicate),
            ClauseTerm::var("y"),
            ClauseTerm::var("g"),
        )
    };
    let program = compile(vec![
        DlClause::datalog(atom("out"), vec![atom("edge")])
            .with_guards(vec![Guard::filter("host", vec!["x".into(), "y".into()])]),
    ])
    .unwrap();
    for source in [false, true] {
        for initialization in [false, true] {
            let mut dictionary = HostDictionary::default();
            dictionary.surfaces.extend([
                (1, "a".into()),
                (2, "edge".into()),
                (3, "b".into()),
                (4, "g".into()),
                (5, "out".into()),
            ]);
            let mut input = RelationStore::<_, 4>::with_dictionary(dictionary);
            let row = [1, 2, 3, 4];
            input.insert_ids(row).unwrap();
            if !initialization {
                input.remove_ids(row).unwrap();
            }
            let guard = Refuse { source };
            let options = EvalOptions::default();
            let mut model = Maintained::<u64, Resident, _>::new(
                &program,
                input,
                &guard,
                SessionContext {
                    snapshot: Digest32::new([0xf1; 32]),
                    guards: Digest32::new([0xf2; 32]),
                    evidence: Digest32::new([0xf3; 32]),
                },
                options,
            )
            .unwrap();
            if !initialization {
                assert!(matches!(
                    model.resume(options, None),
                    Ok(ResumeProgress::Complete)
                ));
                model
                    .begin(ChangeBatch::new(17, [(row, 1)], Resident).unwrap())
                    .unwrap();
            }
            for _ in 0..2 {
                let failure = model.resume(options, None);
                if source {
                    assert!(matches!(
                        failure,
                        Err(MaintenanceError::Failed(EvalError::Source(SourceLost(137))))
                    ));
                } else {
                    assert!(
                        matches!(failure, Err(MaintenanceError::Failed(EvalError::Guard { message: CallbackDiagnostic::Message(ref message), .. })) if message == "original guard refusal")
                    );
                }
                assert!(model.facts().is_err());
                assert!(model.applied_watermark().is_none());
            }
        }
    }
}

fn removal_invalidates_seal_rows_prepared_before_source_refusal() {
    use dictionary::{DictionaryError, DictionaryTerm};
    use host_dictionary::{HostDictionary, SourceLost};
    use std::sync::atomic::Ordering;

    let mut dictionary = HostDictionary::default();
    dictionary
        .surfaces
        .extend((0..70).map(|id| (id, format!("term-{id}"))));
    let mut input = RelationStore::<_, 3>::with_dictionary(dictionary);
    for subject in 0..63 {
        input.insert_ids([subject, 68, 69]).unwrap().unwrap();
    }
    input
        .interner()
        .refuse_after_interned
        .store(true, Ordering::Relaxed);
    assert_eq!(
        input.insert_terms([63, 68, 69].map(DictionaryTerm::Id)),
        Err(DictionaryError::Source(SourceLost(71)))
    );
    let removed = input.remove_ids([0, 68, 69]).unwrap().unwrap();
    input
        .interner()
        .refuse_after_interned
        .store(false, Ordering::Relaxed);
    let inserted = input.insert_ids([63, 68, 69]).unwrap().unwrap();
    assert_ne!(inserted.2, removed);
    assert_eq!(input.row_count(), 63);
    let rows: Vec<_> = input.rows_from(0).map(|(_, ids)| ids).collect();
    assert_eq!(rows.len(), 63);
    assert!(!rows.contains(&[0, 68, 69]));
    for subject in 1..64 {
        assert!(rows.contains(&[subject, 68, 69]));
    }
}

fn maintained_bootstrap_resumes_vacant_rows_and_retired_partitions() {
    use purrdf_datalog::{
        seminaive::{Maintained, MaintenanceError, ResumeProgress, SessionContext},
        store::TermInterner,
    };
    use purrdf_hash::hex::Digest32;
    use purrdf_lex::allocation::Resident;

    let program = compile(Vec::<DlClause<3>>::new()).unwrap();
    let mut input = RelationStore::<TermInterner, 3>::with_dictionary(TermInterner::default());
    for index in 0..257 {
        input.insert_row(["s", &index.to_string(), "o"]).unwrap();
    }
    for index in (0..257).filter(|&index| index != 128) {
        input.remove_row(["s", &index.to_string(), "o"]).unwrap();
    }
    let original = input.rows_from(0).collect::<Vec<_>>();
    assert_eq!(original[0].0.index(), 128);
    let options = EvalOptions::default();
    let start = || {
        Maintained::<u64, Resident, _, 3>::new_in(
            &program,
            input.clone(),
            &NoGuards,
            SessionContext {
                snapshot: Digest32::new([0xa1; 32]),
                guards: Digest32::new([0xa2; 32]),
                evidence: Digest32::new([0xa3; 32]),
            },
            options,
            Resident,
        )
        .unwrap()
    };
    let mut reference = start();
    assert!(matches!(
        reference.resume(options, None),
        Ok(ResumeProgress::Complete)
    ));
    let work = reference.initialization_work();
    assert!(work > 257);
    let mut resumed = start();
    let mut limit = 0;
    let mut pauses = 0;
    loop {
        assert!(resumed.applied_watermark().is_none());
        assert!(resumed.pending_watermark().is_none());
        match resumed.resume_until(options, limit, None) {
            Ok(ResumeProgress::Complete) => break,
            Err(MaintenanceError::WorkLimit {
                consumed, needed, ..
            }) => {
                assert!(consumed <= limit && needed > limit);
                if limit == 0 {
                    assert_eq!(needed, 1, "the first vacant slot needs one unit");
                }
                assert!(resumed.facts().is_err());
                assert_eq!(resumed.initialization_work(), consumed);
                limit = needed;
                pauses += 1;
            }
            other => panic!("original sparse bootstrap: {other:?}"),
        }
    }
    assert!(pauses > 257);
    assert_eq!(resumed.initialization_work(), work);
    assert_eq!(
        resumed.facts().unwrap().rows_from(0).collect::<Vec<_>>(),
        original
    );
    assert_eq!(resumed.facts().unwrap().row_slots(), 257);
    assert_eq!(resumed.facts().unwrap().partition_count(), 1);
    assert_eq!(resumed.budget().join_steps(), 0);
    assert!(resumed.model_delta().unwrap().is_none());
}

purrdf_testkit::harness_main!(
    removal_invalidates_seal_rows_prepared_before_source_refusal,
    maintained_bootstrap_resumes_vacant_rows_and_retired_partitions,
    maintained_quad_callbacks_preserve_original_failures_and_poison_the_owner,
    maintained_grouped_negation_and_guards_resume_original_triples_and_quads,
    maintained_restoration_respects_a_reduced_fact_grant_before_publication,
    maintained_reclaiming_settlement_resumes_every_stop_cut,
    maintained_preparation_resumes_every_metadata_credit_without_publishing,
    maintained_reclaiming_terms_preserve_live_proofs_and_pin_the_latest_delta,
    maintained_change_source_preserves_pending_positions_and_original_failures,
    maintained_transactions_match_seeded_random_signed_histories,
    maintained_transactions_resume_every_credit_cut_without_early_acknowledgement,
    maintained_transactions_retract_cycles_repair_alternatives_and_negation,
    head_probes_bind_variable_predicate_and_graph_partitions,
    head_probes_retain_returned_guard_batches_at_every_credit_cut,
    head_probes_preserve_factor_cycles_negation_and_independent_proofs,
    a_head_probe_finds_an_application_that_restates_its_premise,
    head_probes_preserve_native_targets_and_original_guard_batches,
    native_signed_transactions_preserve_watermarks_and_exact_cancellation,
    removed_append_slots_preserve_recursive_models_and_proofs,
    resumable_models_preserve_partial_proofs_work_and_bindings,
    continuations_preserve_original_source_death_and_hard_guard_failures,
    native_integer_dictionary_runs_recursive_models_without_lexical_projection,
    native_guard_identities_preserve_recursive_cycle_sources_at_every_barrier,
    native_integer_columns_and_indexes_preserve_wide_original_handles,
    narrow_triple_recursion_preserves_models_proofs_and_linear_candidate_work,
    late_delta_seed_completes_under_a_prefix_independent_work_limit,
    ordered_guard_outputs_constrain_certified_cycles_and_unknown_terms,
    ordered_guard_outputs_probe_later_atoms_without_intermediate_relations,
    native_inequality_needs_no_callback_and_is_independently_checked,
    native_inequality_in_a_negative_group_uses_the_same_filter,
    conjunctive_recursion_and_factor_projection_match_split_programs,
    conjunctive_heads_share_joins_and_check_the_authored_head,
    conjunctive_heads_settle_at_each_predicates_actual_stratum,
    predicate_rows_keep_native_identities_and_lexical_graph_order,
    interrupted_guarded_commit_counts_only_completed_generating_rounds,
    model_only_and_recorded_models_have_explicit_evidence_and_equal_counts,
    term_arena_limits_are_caller_selected_and_reach_contracts,
    stored_fact_admission_refuses_the_first_extra_fact_in_both_engines,
    public_sequential_execution_preserves_models_proofs_and_counters,
    triple_base_authority_survives_data_growth_and_layer_retraction,
    triple_negated_base_preserves_seminaive_work_and_limits,
    triple_no_output_runs_the_body_without_fabricating_a_fact,
    triple_store_has_predicate_only_keys_and_transactional_original_ids,
    triple_compiler_preserves_static_arity_and_original_admission,
    public_host_guarded_evidence_fixpoint_retains_ids_and_first_source_error,
    later_partial_delta_keeps_both_productive_anchors,
    original_guarded_pair_has_exact_connected_work_and_authored_proofs,
    connected_rule_restores_all_authored_premises,
    independent_head_projects_without_cartesian_work,
    recursive_factor_preserves_authored_proofs_and_typed_limits
);
