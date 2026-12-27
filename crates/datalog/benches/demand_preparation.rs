// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Work and allocation counts for preparing and reading demand queries.

use purrdf_datalog::clause::{ClauseAtom, ClauseTerm, DlClause};
use purrdf_datalog::demand::prepare_demanded;
use purrdf_datalog::seminaive::EvalOptions;
use purrdf_datalog::store::{RelationStore, TermInterner};
use purrdf_testkit::bench::counter::{CountRows, CountWindow, run_prepared_count_rows};
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn predicate(index: usize) -> String {
    format!("https://example.org/relation/{index}")
}

fn atom(index: usize, subject: ClauseTerm) -> ClauseAtom<3> {
    ClauseAtom::triple(
        subject,
        ClauseTerm::iri(predicate(index)),
        ClauseTerm::var("o"),
    )
}

fn chain(
    rules: usize,
) -> (
    Vec<DlClause<3>>,
    ClauseAtom<3>,
    RelationStore<TermInterner, 3>,
) {
    let subject = ClauseTerm::var("s");
    let program: Vec<_> = (0..rules)
        .map(|index| {
            DlClause::datalog(
                atom(index, subject.clone()),
                vec![atom(index + 1, subject.clone())],
            )
        })
        .collect();
    let goal = atom(0, ClauseTerm::iri("https://example.org/subject"));
    let mut store = RelationStore::<_, 3>::with_dictionary(TermInterner::default());
    store
        .insert_row([
            "<https://example.org/subject>",
            &format!("<{}>", predicate(rules)),
            "<https://example.org/object>",
        ])
        .expect("source fact");
    (program, goal, store)
}

fn prepare_chain(rules: usize, measure: &CountWindow<'_>) -> (u64, String) {
    let (program, goal, store) = chain(rules);
    let mut prepared = None;
    let report = measure(Box::new(|| {
        let demand = prepare_demanded(&program, &goal, store.interner()).expect("prepare demand");
        prepared = Some(demand);
        rules as u64
    }));
    let answer = prepared
        .expect("the window prepared a demand query")
        .evaluate(store, &EvalOptions::default(), None)
        .expect("evaluate demand");
    let [row] = answer
        .answers()
        .expect("answer rows")
        .try_into()
        .expect("one answer");
    assert_eq!(
        answer.dictionary().resolve(row[2]),
        "<https://example.org/object>"
    );
    report
}

fn namespace_check(rules: usize, measure: &CountWindow<'_>) -> (u64, String) {
    let (program, goal, store) = chain(rules);
    let dictionary = store.interner();
    let prepared = prepare_demanded(&program, &goal, dictionary).expect("prepare demand");
    measure(Box::new(|| {
        prepared
            .check_compatibility(dictionary)
            .expect("compatible source");
        rules as u64
    }))
}

fn variable_answers(rows: usize, measure: &CountWindow<'_>) -> (u64, String) {
    let subject = ClauseTerm::var("s");
    let rule = DlClause::datalog(
        atom(0, subject.clone()),
        vec![
            atom(1, subject.clone()),
            atom(2, subject.clone()).into_negated(),
        ],
    );
    let goal = ClauseAtom::triple(subject, ClauseTerm::var("p"), ClauseTerm::var("o"));
    let mut store = RelationStore::<_, 3>::with_dictionary(TermInterner::default());
    let edge = format!("<{}>", predicate(1));
    for index in 0..rows {
        store
            .insert_row([
                &format!("<https://example.org/subject/{index}>"),
                &edge,
                "<https://example.org/object>",
            ])
            .expect("source edge");
    }
    let answer = prepare_demanded(&[rule], &goal, store.interner())
        .expect("prepare demand")
        .evaluate(store, &EvalOptions::default(), None)
        .expect("evaluate demand");
    let mut publication = None;
    let report = measure(Box::new(|| {
        let answers = answer.answers().expect("variable-predicate answers");
        let count = answers.len() as u64;
        publication = Some(answers);
        count
    }));
    assert_eq!(publication.expect("answers were published").len(), 2 * rows);
    report
}

fn run(row: &str, size: usize, measure: &CountWindow<'_>) -> (u64, String) {
    match row {
        "predicate_chain" => prepare_chain(size, measure),
        "namespace_check" => namespace_check(size, measure),
        "variable_answers" => variable_answers(size, measure),
        _ => panic!("unknown demand benchmark row {row}"),
    }
}

fn main() {
    let spec = CountRows {
        bench: "demand_preparation",
        rows: &["predicate_chain", "namespace_check", "variable_answers"],
        size: ("PURRDF_DEMAND_BENCH_RULES", 256),
        samples: "PURRDF_DEMAND_BENCH_SAMPLES",
    };
    run_prepared_count_rows(&spec, &run, &|work| {
        let window = CurrentThreadWindow::open();
        let witness = work();
        (witness, window.close().to_string())
    });
}
