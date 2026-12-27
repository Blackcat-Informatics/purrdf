// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Logical work and allocator observations for native chase preparation and execution.

use purrdf_datalog::chase::{
    AnalysisLimits, ChaseProgress, ChaseSchedule, OwnedSourceChaseAdvance, certify,
    prepare_jointly_acyclic, prepare_restricted_jointly_acyclic, prepare_source_chase,
};
use purrdf_datalog::clause::{ClauseAtom, ClauseTerm, DlClause, HeadDisjunct};
use purrdf_datalog::seminaive::EvalOptions;
use purrdf_datalog::store::RelationStore;
use purrdf_lex::allocation::{Admission, Resident, StorageError};
use std::cell::Cell;
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

const EDGE: &str = "https://example.org/edge";
const REACH: &str = "https://example.org/reach";
const NEED: &str = "https://example.org/need";
const WITNESS: &str = "https://example.org/witness";
const VALUE: &str = "https://example.org/value";

fn unary(variable: &str, predicate: &str) -> ClauseAtom {
    ClauseAtom::positive(ClauseTerm::var(variable), predicate, ClauseTerm::iri(VALUE))
}

fn binary(left: &str, predicate: &str, right: &str) -> ClauseAtom {
    ClauseAtom::positive(ClauseTerm::var(left), predicate, ClauseTerm::var(right))
}

fn joint(origins: usize) {
    let program: Vec<_> = (0..origins)
        .map(|origin| {
            let p = format!("https://example.org/class/{origin}");
            DlClause::new(
                vec![HeadDisjunct::new(vec![
                    unary("y", &p),
                    binary("x", WITNESS, "y"),
                ])],
                vec!["y".into()],
                vec![unary("x", &p), unary("x", NEED)],
            )
        })
        .collect();
    let window = CurrentThreadWindow::open();
    let model = prepare_jointly_acyclic(&program, Resident, AnalysisLimits::default(), None)
        .expect("the unused guard cannot receive a null");
    let allocation = window.close();
    let analysis = model.analysis();
    println!(
        "joint origins={origins} analysis_work={} check_work={} admitted_bytes={} {allocation}",
        analysis.work,
        model.verification().work,
        analysis.retained_bytes,
    );
    model.close().unwrap();
}

fn seed(length: usize) -> RelationStore {
    let term = |id| format!("<https://example.org/node/{id}>");
    let mut seed = RelationStore::new();
    seed.insert(&term(0), &format!("<{REACH}>"), &format!("<{VALUE}>"), "")
        .unwrap();
    let edge = format!("<{EDGE}>");
    for id in 0..length {
        seed.insert(&term(id), &edge, &term(id + 1), "").unwrap();
    }
    seed
}

fn schedule(length: usize, only: Option<ChaseSchedule>) {
    let program = [
        DlClause::datalog(
            unary("y", REACH),
            vec![unary("x", REACH), binary("x", EDGE, "y")],
        ),
        DlClause::new(
            vec![HeadDisjunct::new(vec![binary("x", WITNESS, "z")])],
            vec!["z".into()],
            vec![unary("x", REACH)],
        ),
    ];
    let prepared = certify(&program)
        .unwrap()
        .prepare(&program, AnalysisLimits::default(), None)
        .unwrap();
    let options = EvalOptions::default();
    let run = |law| {
        let seed = seed(length);
        let window = CurrentThreadWindow::open();
        let ChaseProgress::Complete(outcome) = prepared
            .start_session_with_schedule(seed, &options, law)
            .unwrap()
            .advance(None)
            .unwrap()
        else {
            panic!("the certified schedule has no caller stop");
        };
        let allocation = window.close();
        println!(
            "execution links={length} schedule={law:?} join_work={} {allocation}",
            outcome.budget().join_steps(),
        );
        outcome
    };
    if let Some(law) = only {
        run(law);
    } else {
        let interleaved = run(ChaseSchedule::Interleaved);
        let datalog_first = run(ChaseSchedule::DatalogFirstV1);
        assert_eq!(
            interleaved.facts().facts_sorted(),
            datalog_first.facts().facts_sorted()
        );
    }
    prepared.close().unwrap();
}

fn restricted(size: usize, premise_required: bool) {
    const MARK: &str = "https://example.org/marker";
    const LICENSE: &str = "https://example.org/license";
    let class = |index| format!("https://example.org/type/{index}");
    let mut program = Vec::with_capacity(size * 2 + 1);
    for index in 0..size {
        let a = class(index);
        let b = class((index + 1) % size);
        let mut body = vec![unary("x", &a)];
        if premise_required {
            body.push(unary("x", MARK));
        }
        program.push(DlClause::new(
            vec![HeadDisjunct::new(vec![
                unary("y", &b),
                binary("x", EDGE, "y"),
            ])],
            vec!["y".into()],
            body,
        ));
        program.push(DlClause::datalog(unary("x", &b), vec![unary("x", &a)]));
    }
    let mut inverse = vec![binary("x", EDGE, "y")];
    if premise_required {
        inverse.push(unary("y", MARK));
        // Horn propagation can place the null in MARK, but the exact producer
        // closure lacks LICENSE. Only the exact consumer premise can block.
        program.push(DlClause::datalog(
            unary("y", MARK),
            vec![binary("x", EDGE, "y"), unary("x", LICENSE)],
        ));
    }
    program.push(DlClause::datalog(binary("y", EDGE, "x"), inverse));
    let window = CurrentThreadWindow::open();
    let proof =
        prepare_restricted_jointly_acyclic(&program, Resident, AnalysisLimits::default(), None)
            .expect("reciprocal edges and the type closure block every cyclic trigger");
    let allocation = window.close();
    println!(
        "restricted cyclic_origins={size} premise_required={premise_required} analysis_work={} check_work={} {allocation}",
        proof.analysis().work,
        proof.verification().work,
    );
    proof.close().unwrap();
}

fn restricted_closure(width: usize, factored: bool) {
    const CLASS: &str = "https://example.org/class";
    const HUB: &str = "https://example.org/hub";
    const LEFT: &str = "https://example.org/left";
    const RIGHT: &str = "https://example.org/right";
    const VALID: &str = "https://example.org/valid";
    const TAG: &str = "https://example.org/tag";

    let mut quantified = vec!["y".to_owned()];
    let mut head = vec![unary("y", CLASS), binary("x", EDGE, "y")];
    for index in 0..width {
        let witness = format!("w{index}");
        head.extend([
            ClauseAtom::positive(ClauseTerm::var(&witness), LEFT, ClauseTerm::iri(HUB)),
            ClauseAtom::positive(
                ClauseTerm::iri(HUB),
                RIGHT,
                ClauseTerm::iri(format!("https://example.org/target/{index}")),
            ),
        ]);
        if factored {
            head.push(ClauseAtom::positive(
                ClauseTerm::var(&witness),
                TAG,
                ClauseTerm::iri(format!("https://example.org/target/{index}")),
            ));
        }
        quantified.push(witness);
    }
    let mut validity = vec![binary("term", LEFT, "hub"), binary("hub", RIGHT, "target")];
    if factored {
        validity.push(binary("a", TAG, "b"));
    }
    let program = [
        DlClause::new(
            vec![HeadDisjunct::new(head)],
            quantified,
            vec![unary("x", CLASS)],
        ),
        DlClause::datalog(unary("hub", VALID), validity),
        DlClause::datalog(
            binary("y", EDGE, "x"),
            vec![
                binary("x", EDGE, "y"),
                ClauseAtom::positive(ClauseTerm::iri(HUB), VALID, ClauseTerm::iri(VALUE)),
            ],
        ),
    ];
    let window = CurrentThreadWindow::open();
    let proof =
        prepare_restricted_jointly_acyclic(&program, Resident, AnalysisLimits::default(), None)
            .expect("the validated hub licenses the reciprocal edge and blocks the cyclic trigger");
    let allocation = window.close();
    println!(
        "{} width={width} analysis_work={} check_work={} {allocation}",
        if factored {
            "restricted-factors"
        } else {
            "restricted-exchange"
        },
        proof.analysis().work,
        proof.verification().work,
    );
    proof.close().unwrap();
}

fn source(size: usize) {
    let left = "https://example.org/left";
    let right = "https://example.org/right";
    let program = [DlClause::new(
        vec![HeadDisjunct::new(vec![
            unary("y", REACH),
            binary("x", WITNESS, "y"),
        ])],
        vec!["y".into()],
        vec![unary("x", REACH), unary("x", left), unary("x", right)],
    )];
    let mut facts = RelationStore::new();
    let object = format!("<{VALUE}>");
    facts
        .insert(
            "<https://example.org/start>",
            &format!("<{REACH}>"),
            &object,
            "",
        )
        .unwrap();
    for predicate in [left, right] {
        let predicate = format!("<{predicate}>");
        for n in 0..size {
            facts
                .insert(
                    &format!("<https://example.org/value/{n}>"),
                    &predicate,
                    &object,
                    "",
                )
                .unwrap();
        }
    }
    let window = CurrentThreadWindow::open();
    let proof = prepare_source_chase(
        &program,
        facts,
        [0; 32],
        Resident,
        AnalysisLimits::default(),
        None,
    )
    .expect("exact immutable subjects cannot contain newly invented witnesses");
    let allocation = window.close();
    println!(
        "source rows={} analysis_work={} check_work={} {allocation}",
        2 * size + 1,
        proof.analysis().work,
        proof.verification().work,
    );
    proof.close().unwrap();
}

fn source_pairs(repetitions: usize, exchange: bool) {
    const KEY: &str = "https://example.org/key";
    const TAG: &str = "https://example.org/tag";
    const CHOSEN: &str = "https://example.org/chosen";
    const PAIRS: usize = 16;
    let mut body = vec![unary("x", REACH)];
    if exchange {
        body.extend([unary("x", KEY), binary("key", TAG, "tag")]);
    } else {
        body.extend([binary("x", KEY, "key"), binary("x", TAG, "tag")]);
    }
    let program = [DlClause::new(
        vec![HeadDisjunct::new(vec![
            unary("y", REACH),
            binary("x", WITNESS, "y"),
            binary("x", CHOSEN, "key"),
        ])],
        vec!["y".into()],
        body,
    )];
    let mut facts = RelationStore::new();
    let value = format!("<{VALUE}>");
    let reach = format!("<{REACH}>");
    let key = format!("<{KEY}>");
    let tag = format!("<{TAG}>");
    for pair in 0..PAIRS {
        let subject = format!("<https://example.org/value/{pair}>");
        facts.insert(&subject, &reach, &value, "").unwrap();
        let key_value = format!("<https://example.org/key/{pair}>");
        let (key_object, tag_subject) = if exchange {
            (value.as_str(), key_value.as_str())
        } else {
            (key_value.as_str(), subject.as_str())
        };
        facts.insert(&subject, &key, key_object, "").unwrap();
        for index in 0..repetitions {
            facts
                .insert(
                    tag_subject,
                    &tag,
                    &format!("<https://example.org/tag/{index}>"),
                    "",
                )
                .unwrap();
        }
    }
    let window = CurrentThreadWindow::open();
    let proof = prepare_source_chase(
        &program,
        facts,
        [0; 32],
        Resident,
        AnalysisLimits::default(),
        None,
    )
    .expect("exact immutable subjects cannot contain newly invented witnesses");
    let allocation = window.close();
    let pairs = if exchange { PAIRS * PAIRS } else { PAIRS };
    println!(
        "source-pairs exchange={exchange} pairs={pairs} selector_matches={} analysis_work={} check_work={} {allocation}",
        pairs * repetitions,
        proof.analysis().work,
        proof.verification().work,
    );
    proof.close().unwrap();
}

fn pending_fanout(fanout: usize) {
    const SUBJECTS: usize = 32;
    let program = [DlClause::datalog(
        unary("x", REACH),
        vec![binary("x", EDGE, "ignored")],
    )];
    let prepared = certify(&program)
        .unwrap()
        .prepare(&program, AnalysisLimits::default(), None)
        .unwrap();
    let mut input = RelationStore::new();
    let edge = format!("<{EDGE}>");
    for subject in 0..SUBJECTS {
        let subject = format!("<https://example.org/subject/{subject}>");
        for branch in 0..fanout {
            input
                .insert(
                    &subject,
                    &edge,
                    &format!("<https://example.org/branch/{branch}>"),
                    "",
                )
                .unwrap();
        }
    }
    let window = CurrentThreadWindow::open();
    let ChaseProgress::Complete(outcome) = prepared
        .start_session_with_schedule(
            input,
            &EvalOptions::default(),
            ChaseSchedule::DatalogFirstV1,
        )
        .unwrap()
        .advance(None)
        .unwrap()
    else {
        panic!("the benchmark chase has no caller stop");
    };
    let allocation = window.close();
    assert_eq!(outcome.derived().len(), SUBJECTS);
    println!(
        "pending-fanout subjects={SUBJECTS} fanout={fanout} join_work={} {allocation}",
        outcome.budget().join_steps(),
    );
    prepared.close().unwrap();
}

fn owned_model(rows: usize, cold: bool) {
    struct Account<'a> {
        live: &'a Cell<usize>,
        peak: &'a Cell<usize>,
    }

    impl Admission for Account<'_> {
        fn resize(&mut self, live: usize) -> Result<(), StorageError> {
            self.live.set(live);
            self.peak.set(self.peak.get().max(live));
            Ok(())
        }
    }

    let mut program = vec![DlClause::datalog(unary("x", REACH), vec![unary("x", NEED)])];
    if cold {
        // A reachable writer keeps the runtime selector in the original rule.
        program.push(DlClause::datalog(unary("x", NEED), vec![unary("x", NEED)]));
    }
    let mut input = RelationStore::new();
    let body = format!("<{NEED}>");
    let value = format!("<{VALUE}>");
    for index in 0..rows {
        let subject = format!("<https://example.org/row/{index}>");
        let other = ["<https://example.org/b>", "<https://example.org/a>"];
        let selected = index % 8 == 0;
        let object = if cold && !selected {
            other[index % 2]
        } else {
            &value
        };
        input.insert(&subject, &body, object, "").unwrap();
        if index % 8 == 0 {
            input
                .insert(
                    &subject,
                    &format!("<https://example.org/partition/{index}>"),
                    &value,
                    "",
                )
                .unwrap();
        }
    }
    let seed_rows = input.row_count();
    let live = Cell::new(0);
    let peak = Cell::new(0);
    let prepared = prepare_source_chase(
        &program,
        input,
        [0; 32],
        Account {
            live: &live,
            peak: &peak,
        },
        AnalysisLimits::default(),
        None,
    )
    .unwrap();
    peak.set(0);
    let window = CurrentThreadWindow::open();
    let OwnedSourceChaseAdvance::Complete(model) = prepared
        .start_owned(&EvalOptions::default())
        .unwrap()
        .advance(None)
        .unwrap()
    else {
        panic!("the model has no caller stop");
    };
    let allocation = window.close();
    let expected = if cold { rows.div_ceil(8) } else { rows };
    assert_eq!(model.derived().len(), expected);
    assert_eq!(model.facts().row_count(), seed_rows + expected);
    println!(
        "owned-model rows={rows} cold={cold} join_work={} admitted_retained={} admitted_peak={} {allocation}",
        model.budget().join_steps(),
        live.get(),
        peak.get(),
    );
    drop(model);
    assert_eq!(live.get(), 0);
}

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some(
            lane @ ("joint"
            | "restricted"
            | "restricted-miss"
            | "restricted-exchange"
            | "restricted-factors"
            | "source"
            | "source-pairs"
            | "source-exchange"
            | "pending-fanout"
            | "owned-model"
            | "owned-cold-object"
            | "interleaved"
            | "datalog-first"),
        ) => {
            // Accept exactly one selected workload for hardware counter runs.
            let size = args
                .next()
                .expect("the selected workload needs a size")
                .parse()
                .expect("the size must be an integer");
            match lane {
                "joint" => joint(size),
                "restricted" => restricted(size, false),
                "restricted-miss" => restricted(size, true),
                "restricted-exchange" => restricted_closure(size, false),
                "restricted-factors" => restricted_closure(size, true),
                "source" => source(size),
                "source-pairs" => source_pairs(size, false),
                "source-exchange" => source_pairs(size, true),
                "pending-fanout" => pending_fanout(size),
                "owned-model" => owned_model(size, false),
                "owned-cold-object" => owned_model(size, true),
                "interleaved" => schedule(size, Some(ChaseSchedule::Interleaved)),
                _ => schedule(size, Some(ChaseSchedule::DatalogFirstV1)),
            }
        }
        _ => {
            for length in [32, 128, 512] {
                joint(length);
                source(length);
                schedule(length, None);
            }
            for size in [4, 16, 32] {
                restricted(size, false);
            }
        }
    }
}
