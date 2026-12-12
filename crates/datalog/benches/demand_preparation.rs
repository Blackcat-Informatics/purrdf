// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Allocation counts for preparing one goal across a chain of predicates.

use purrdf_alloc_probe::{CountingAllocator, CurrentThreadWindow};
use purrdf_datalog::clause::{ClauseAtom, ClauseTerm, DlClause};
use purrdf_datalog::demand::prepare_demanded;
use purrdf_datalog::seminaive::EvalOptions;
use purrdf_datalog::store::{RelationStore, TermInterner};
use purrdf_testkit::bench::counter::{CountRows, CountWindow, run_prepared_count_rows};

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

fn run(_: &str, rules: usize, measure: &CountWindow<'_>) -> (u64, String) {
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

fn main() {
    let spec = CountRows {
        bench: "demand_preparation",
        rows: &["predicate_chain"],
        size: ("PURRDF_DEMAND_BENCH_RULES", 256),
        samples: "PURRDF_DEMAND_BENCH_SAMPLES",
    };
    run_prepared_count_rows(&spec, &run, &|work| {
        let window = CurrentThreadWindow::open();
        let witness = work();
        (witness, window.close().to_string())
    });
}
