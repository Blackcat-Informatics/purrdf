// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `ASK` and a closing `LIMIT` read no further than their answer needs, and give the answer
//! that the whole pattern gives.

use std::{
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use purrdf_core::{
    CANON_CORPUS_POLICY, CanonicalizationControl, DatasetView, PackBuilder, PackView, RdfDataset,
    RdfDatasetBuilder, ResourceDimension, SparqlEngine, SparqlRequest, SparqlResult, TermValue,
    TrippedGovernor,
};
use purrdf_sparql_eval::{
    GovernedOutcome, NativeSparqlEngine, QueryGovernors, QueryOptions, StopCause, StopSignal,
};

/// `count` subjects, one in three in a named graph, each with one of ten objects, and a link
/// from every object to a name.
fn dataset(count: usize) -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    let iri = |builder: &mut RdfDatasetBuilder, name: &str| {
        builder
            .intern_iri(&format!("http://example.org/{name}"))
            .expect("an IRI")
    };
    let (value, name, graph) = (
        iri(&mut builder, "value"),
        iri(&mut builder, "name"),
        iri(&mut builder, "graph"),
    );
    for index in 0..count {
        let subject = iri(&mut builder, &format!("s{index}"));
        let object = iri(&mut builder, &format!("o{}", index % 10));
        builder
            .push_quad(subject, value, object, None)
            .expect("a triple");
        if index % 3 == 0 {
            builder
                .push_quad(subject, value, object, Some(graph))
                .expect("a quad");
        }
    }
    for index in 0..10 {
        let object = iri(&mut builder, &format!("o{index}"));
        let text = iri(&mut builder, &format!("n{index}"));
        builder
            .push_quad(object, name, text, None)
            .expect("a triple");
    }
    builder.freeze().expect("a dataset")
}

/// Patterns with a solution, with none, and with one that only a late row gives.
const PATTERNS: [&str; 16] = [
    "?s ?p ?o",
    "GRAPH ?g { ?s ?p ?o }",
    "GRAPH <http://example.org/missing> { ?s ?p ?o }",
    "?s ?p ?o FILTER(isIRI(?s))",
    "?s ?p ?o FILTER(isLiteral(?s))",
    "?s ?p ?o FILTER(?s = <http://example.org/s299>)",
    "?s ?p ?o BIND(STR(?o) AS ?x) FILTER(CONTAINS(?x, \"n9\"))",
    "?s ?p ?o . ?o ?q ?n FILTER(isIRI(?n))",
    "?s ?p ?o . ?n ?q ?s",
    "?s ?p ?o OPTIONAL { ?o ?q ?n } FILTER(!BOUND(?n))",
    "{ ?s ?p ?o } UNION { ?o ?p ?s } FILTER(isIRI(?o))",
    "?s ?p ?o MINUS { ?s <http://example.org/value> ?o }",
    "?s ?p ?o FILTER NOT EXISTS { ?o ?q ?n }",
    "VALUES ?s { <http://example.org/s1> <http://example.org/s2> } ?s ?p ?o FILTER(isIRI(?o))",
    "?s <http://example.org/value>/<http://example.org/name> ?n FILTER(isIRI(?n))",
    "{ SELECT ?o (COUNT(*) AS ?n) WHERE { ?s ?p ?o } GROUP BY ?o } FILTER(?n > 1)",
];

fn run<D: DatasetView<ReadError = Infallible> + Sync>(
    view: &D,
    query: &str,
    governors: &QueryGovernors,
) -> GovernedOutcome {
    let engine = NativeSparqlEngine::new();
    let prepared = engine.prepare_query(query, None).expect("a query");
    engine
        .query_prepared_governed_view(view, &prepared, &[], &QueryOptions::EMPTY, governors)
        .expect("an outcome")
}

fn answer<D: DatasetView<ReadError = Infallible> + Sync>(view: &D, query: &str) -> SparqlResult {
    match run(view, query, &QueryGovernors::UNBOUNDED) {
        GovernedOutcome::Complete { result, .. } => result,
        other @ GovernedOutcome::BudgetExhausted(_) => panic!("{query}: {other:?}"),
    }
}

fn rows<D: DatasetView<ReadError = Infallible> + Sync>(
    view: &D,
    query: &str,
) -> Vec<Vec<Option<TermValue>>> {
    match answer(view, query) {
        SparqlResult::Solutions { rows, .. } => rows,
        other => panic!("{query}: {other:?}"),
    }
}

/// Every pattern answers `ASK` and `LIMIT` as its full solutions do, in their order.
fn agrees<D: DatasetView<ReadError = Infallible> + Sync>(view: &D) {
    for pattern in PATTERNS {
        let all = rows(view, &format!("SELECT * WHERE {{ {pattern} }}"));
        match answer(view, &format!("ASK {{ {pattern} }}")) {
            SparqlResult::Boolean(found) => assert_eq!(found, !all.is_empty(), "{pattern}"),
            other => panic!("{pattern}: {other:?}"),
        }
        for (offset, limit) in [(0, 1), (0, 7), (3, 2), (0, 1000)] {
            let expected: Vec<_> = all.iter().skip(offset).take(limit).cloned().collect();
            let query = format!("SELECT * WHERE {{ {pattern} }} LIMIT {limit} OFFSET {offset}");
            assert_eq!(rows(view, &query), expected, "{query}");
        }
    }
}

#[test]
fn ask_and_limit_answer_as_the_whole_pattern_does() {
    let dataset = dataset(300);
    agrees(&*dataset);
    agrees(&dataset);
    let pack = PackBuilder::build_bytes(
        &dataset,
        &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
    )
    .expect("a pack");
    agrees(&PackView::from_bytes(&pack).expect("a pack view"));
}

/// A ceiling of the metered fuel is the smallest one under which the same query completes.
#[test]
fn the_metered_fuel_is_the_ceiling_a_query_needs() {
    let dataset = dataset(300);
    for pattern in PATTERNS {
        for query in [
            format!("ASK {{ {pattern} }}"),
            format!("SELECT * WHERE {{ {pattern} }} LIMIT 1"),
            format!("SELECT * WHERE {{ {pattern} }} LIMIT 7"),
        ] {
            let GovernedOutcome::Complete { evidence, .. } =
                run(&*dataset, &query, &QueryGovernors::METERED)
            else {
                panic!("{query} has no ceiling");
            };
            let fuel = evidence.consumed_in(ResourceDimension::Fuel);
            for (ceiling, completes) in [(fuel, true), (fuel - 1, false)] {
                let governors = QueryGovernors::UNBOUNDED.with_fuel(ceiling);
                let outcome = run(&*dataset, &query, &governors);
                assert_eq!(outcome.is_complete(), completes, "{query} {ceiling}");
            }
        }
    }
}

/// The metered work of a query that its first rows settle is the same for a dataset of any
/// size, also with a stop signal, and a query that no row settles still reads all of it. A
/// ceiling of the metered cells does not end such a query, unless the estimate of the whole
/// pattern refuses it before it starts.
#[test]
fn the_work_of_a_settled_query_does_not_follow_the_dataset() {
    let metered = |dataset: &RdfDataset, query: &str, governors: &QueryGovernors| {
        let GovernedOutcome::Complete { evidence, .. } = run(dataset, query, governors) else {
            panic!("{query} has no ceiling");
        };
        [
            evidence.consumed_in(ResourceDimension::Fuel),
            evidence.consumed_in(ResourceDimension::IntermediateCells),
        ]
    };
    let (small, large) = (dataset(300), dataset(6000));
    let signalled = QueryGovernors::METERED.with_stop_signal(Arc::new(StopAfter {
        after: usize::MAX,
        polls: AtomicUsize::new(0),
    }));
    for query in [
        "ASK { ?s ?p ?o }",
        "ASK { ?s ?p ?o FILTER(isIRI(?s)) }",
        "ASK { ?s ?p ?o BIND(STR(?o) AS ?x) FILTER(CONTAINS(?x, \"example\")) }",
        "ASK { { ?s ?p ?o } UNION { ?o ?p ?s } }",
        "SELECT * WHERE { ?s ?p ?o } LIMIT 1",
        "SELECT * WHERE { ?s ?p ?o FILTER(isIRI(?s)) } LIMIT 1",
    ] {
        let work = metered(&small, query, &QueryGovernors::METERED);
        assert!(work[0] > 0, "{query} is metered");
        assert_eq!(
            metered(&large, query, &QueryGovernors::METERED),
            work,
            "{query}"
        );
        assert_eq!(
            metered(&large, query, &signalled),
            work,
            "{query} with a signal"
        );
        let cells = QueryGovernors::UNBOUNDED.with_max_intermediate_cells(work[1]);
        match run(&*large, query, &cells).evidence().tripped {
            None | Some(TrippedGovernor::Refused { .. }) => {}
            Some(other) => panic!("{query}: {other:?}"),
        }
    }
    let unsettled = "ASK { ?s ?p ?o FILTER(isLiteral(?s)) }";
    let whole = |dataset| metered(dataset, unsettled, &QueryGovernors::METERED)[0];
    assert!(whole(&large) > 10 * whole(&small));
}

/// A filter that fails at a late row and passes an early one.
const LATE_ERROR: &str = "{ ?s ?p ?o FILTER(IF(?s = <http://example.org/s299>, \
    <http://example.org/undefined>(?s), ?s = <http://example.org/s1>)) }";

/// Rows after the one that settles the answer are not read: an error in one is not met.
#[test]
fn rows_after_the_settling_one_are_not_read() {
    let dataset = dataset(300);
    let engine = NativeSparqlEngine::new();
    let run = |query: &str| {
        let request = SparqlRequest {
            query,
            base_iri: None,
            substitutions: &[],
        };
        engine.query(&dataset, request)
    };
    run(&format!("SELECT * {LATE_ERROR}")).expect_err("the whole pattern meets the error");
    let found = run(&format!("ASK {LATE_ERROR}")).expect("an answer");
    assert!(matches!(found, SparqlResult::Boolean(true)), "{found:?}");
    let first = run(&format!("SELECT * {LATE_ERROR} LIMIT 1")).expect("an answer");
    assert!(
        matches!(&first, SparqlResult::Solutions { rows, .. } if rows.len() == 1),
        "{first:?}"
    );
}

/// Fires at its poll number `after`, and stays fired.
#[derive(Debug)]
struct StopAfter {
    after: usize,
    polls: AtomicUsize,
}

impl StopSignal for StopAfter {
    fn poll(&self) -> Option<StopCause> {
        (self.polls.fetch_add(1, Ordering::Relaxed) >= self.after).then_some(StopCause::Cancelled)
    }
}

/// Queries over the whole dataset that no row settles.
const UNSETTLED: [&str; 4] = [
    "ASK { ?s ?p ?o FILTER(isLiteral(?s)) }",
    "ASK { ?s ?p ?o . ?o ?q ?n FILTER(isLiteral(?n)) }",
    "ASK { { ?s ?p ?o } UNION { ?o ?p ?s } FILTER(isLiteral(?s)) }",
    "ASK { ?s <http://example.org/value>/<http://example.org/name> ?n FILTER(isLiteral(?n)) }",
];

/// A stop signal ends an `ASK` that no row has settled, whenever it fires, and the outcome
/// says so. A signal that never fires changes nothing.
#[test]
fn a_stop_signal_ends_an_unsettled_ask() {
    let dataset = dataset(300);
    for query in UNSETTLED {
        for after in [0, 1, 2, 5, 40, usize::MAX] {
            let governors = QueryGovernors::UNBOUNDED.with_stop_signal(Arc::new(StopAfter {
                after,
                polls: AtomicUsize::new(0),
            }));
            let outcome = run(&*dataset, query, &governors);
            assert_eq!(
                outcome.is_complete(),
                after == usize::MAX,
                "{query} {after}"
            );
        }
    }
}

/// An `ASK` under a fuel ceiling trips at the budget, or completes with its answer.
#[test]
fn a_fuel_ceiling_ends_an_unsettled_ask() {
    let dataset = dataset(300);
    for query in UNSETTLED {
        for fuel in [1, 7, 64, 400, 500, 1_000_000] {
            match run(&*dataset, query, &QueryGovernors::UNBOUNDED.with_fuel(fuel)) {
                GovernedOutcome::Complete { result, .. } => {
                    assert!(matches!(result, SparqlResult::Boolean(false)), "{query}");
                    assert!(fuel > 400, "{query} {fuel}");
                }
                GovernedOutcome::BudgetExhausted(_) => assert!(fuel < 1_000_000, "{query}"),
            }
        }
    }
}

/// An error met before the first solution is the answer, as it is for the whole pattern.
#[test]
fn an_error_before_the_first_solution_is_raised() {
    let dataset = dataset(300);
    let engine = NativeSparqlEngine::new();
    for (failing, solution) in [("s0", "s1"), ("s5", "s299"), ("s150", "s299")] {
        let body = format!(
            "{{ ?s ?p ?o FILTER(IF(?s = <http://example.org/{failing}>, \
             <http://example.org/undefined>(?s), ?s = <http://example.org/{solution}>)) }}"
        );
        for query in [
            format!("SELECT * {body}"),
            format!("ASK {body}"),
            format!("SELECT * {body} LIMIT 1"),
        ] {
            let request = SparqlRequest {
                query: &query,
                base_iri: None,
                substitutions: &[],
            };
            let error = engine.query(&dataset, request).expect_err(&query);
            assert_eq!(error.code, "native-sparql-custom-function", "{query}");
        }
    }
}
