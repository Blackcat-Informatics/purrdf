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
    GovernedOutcome, NativeSparqlEngine, PartialAnswers, QueryGovernors, QueryOptions, StopCause,
    StopSignal,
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
        GovernedOutcome::BudgetExhausted(_) => panic!("{query}: another outcome"),
    }
}

fn rows<D: DatasetView<ReadError = Infallible> + Sync>(
    view: &D,
    query: &str,
) -> Vec<Vec<Option<TermValue>>> {
    match answer(view, query) {
        SparqlResult::Solutions { rows, .. } => rows,
        _ => panic!("{query}: another outcome"),
    }
}

/// Every pattern answers `ASK` and `LIMIT` as its full solutions do, in their order.
fn agrees<D: DatasetView<ReadError = Infallible> + Sync>(view: &D) {
    for pattern in PATTERNS {
        let all = rows(view, &format!("SELECT * WHERE {{ {pattern} }}"));
        match answer(view, &format!("ASK {{ {pattern} }}")) {
            SparqlResult::Boolean(found) => assert_eq!(found, !all.is_empty(), "{pattern}"),
            _ => panic!("{pattern}: another outcome"),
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
            Some(_) => panic!("{query}: another governor"),
        }
    }
    let unsettled = "ASK { ?s ?p ?o FILTER(isLiteral(?s)) }";
    let whole = |dataset| metered(dataset, unsettled, &QueryGovernors::METERED)[0];
    assert!(whole(&large) > 10 * whole(&small));
}

/// A filter that fails at a late row and passes an early one.
const LATE_ERROR: &str = "{ ?s ?p ?o FILTER(IF(?s = <http://example.org/s299>, \
    <http://example.org/undefined>(?s), ?s = <http://example.org/s1>)) }";

/// Blocks after the one that settles the answer are not read: an error in one is not met.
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
    assert!(matches!(found, SparqlResult::Boolean(true)));
    let first = run(&format!("SELECT * {LATE_ERROR} LIMIT 1")).expect("an answer");
    assert!(matches!(&first, SparqlResult::Solutions { rows, .. } if rows.len() == 1));
}

/// A driving row with many matches does not add to the work of a query that its first match
/// settles, wherever the driving row comes.
#[test]
fn the_work_of_a_settled_join_does_not_follow_the_fan_out() {
    let fuel = |position: usize, fan_out: usize, query: &str| {
        let mut builder = RdfDatasetBuilder::new();
        let iri = |builder: &mut RdfDatasetBuilder, name: &str| {
            builder
                .intern_iri(&format!("http://example.org/{name}"))
                .expect("an IRI")
        };
        let (kind, hub, link) = (
            iri(&mut builder, "kind"),
            iri(&mut builder, "Hub"),
            iri(&mut builder, "link"),
        );
        for index in 0..100 {
            let subject = iri(&mut builder, &format!("h{index}"));
            builder
                .push_quad(subject, kind, hub, None)
                .expect("a triple");
            let (name, count) = if index == position {
                ("large", fan_out)
            } else {
                ("small", 1)
            };
            for target in 0..count {
                let object = iri(&mut builder, &format!("{name}{index}-{target}"));
                builder
                    .push_quad(subject, link, object, None)
                    .expect("a triple");
            }
        }
        let dataset = builder.freeze().expect("a dataset");
        let outcome = run(&*dataset, query, &QueryGovernors::METERED);
        assert!(outcome.is_complete(), "{query}");
        outcome.evidence().consumed_in(ResourceDimension::Fuel)
    };
    let body = "{ ?h <http://example.org/kind> <http://example.org/Hub> . \
        ?h <http://example.org/link> ?x FILTER(CONTAINS(STR(?x), \"large\")) }";
    for query in [
        format!("ASK {body}"),
        format!("SELECT * {body} LIMIT 1"),
        format!("SELECT * {body} LIMIT 200"),
    ] {
        for position in [10, 70] {
            assert_eq!(
                fuel(position, 1000, &query),
                fuel(position, 8000, &query),
                "{query} {position}"
            );
        }
    }
}

/// Rows found before a ceiling ends the query are in its partial answer.
#[test]
fn a_ceiling_keeps_the_rows_that_were_found() {
    let dataset = dataset(300);
    let found = |query: &str, governors: &QueryGovernors| match run(&*dataset, query, governors) {
        GovernedOutcome::BudgetExhausted(outcome) => match outcome.partial {
            PartialAnswers::Certain(answers) => match answers.result() {
                SparqlResult::Solutions { rows, .. } => rows.clone(),
                SparqlResult::Boolean(true) => vec![Vec::new()],
                _ => panic!("{query}: another outcome"),
            },
            _ => Vec::new(),
        },
        GovernedOutcome::Complete { .. } => panic!("{query}: another outcome"),
    };
    let all = rows(&*dataset, "SELECT * WHERE { ?s ?p ?o }");
    let query = "SELECT * WHERE { ?s ?p ?o } LIMIT 1000";
    for fuel in [60, 100, 250] {
        let rows = found(query, &QueryGovernors::UNBOUNDED.with_fuel(fuel));
        assert!(rows.len() as u64 + 10 > fuel, "{} of {fuel}", rows.len());
        assert_eq!(rows, all[..rows.len()], "{fuel}");
    }
    let union = "SELECT * WHERE { { ?s ?p ?o } UNION { ?a ?b ?c FILTER(isIRI(?a)) } } LIMIT 1000";
    // The first arm has 310 rows of six cells. The ceilings trip in it, and in the next arm.
    for (cells, kept) in [(1500, 250), (1860, 310), (1900, 316)] {
        let governors = QueryGovernors::UNBOUNDED.with_max_intermediate_cells(cells);
        assert_eq!(found(union, &governors).len(), kept, "{cells}");
    }
    let path = "ASK { ?s <http://example.org/value>* ?n }";
    let GovernedOutcome::Complete { evidence, .. } = run(&*dataset, path, &QueryGovernors::METERED)
    else {
        panic!("{path} has no ceiling");
    };
    let fuel = evidence.consumed_in(ResourceDimension::Fuel) - 1;
    let governors = QueryGovernors::UNBOUNDED.with_fuel(fuel);
    assert_eq!(found(path, &governors).len(), 1, "{path}");
}

/// A `LIMIT 0` inside the pattern gives no row, and raises the errors of its own pattern.
#[test]
fn a_nested_limit_of_no_rows_raises_its_errors() {
    let dataset = dataset(300);
    let engine = NativeSparqlEngine::new();
    let failing = "{ SELECT * { ?s ?p ?o FILTER(<http://example.org/undefined>(?s)) } LIMIT 0 }";
    let valid = "{ SELECT * { ?s ?p ?o } LIMIT 0 }";
    for (form, found) in [
        ("ASK { BODY }", false),
        ("ASK { BODY UNION { ?s ?p ?o } }", true),
        ("SELECT * { BODY } LIMIT 5", false),
    ] {
        let run = |body: &str| {
            let request = SparqlRequest {
                query: &form.replace("BODY", body),
                base_iri: None,
                substitutions: &[],
            };
            engine.query(&dataset, request)
        };
        let error = run(failing).expect_err(form);
        assert_eq!(error.code, "native-sparql-custom-function", "{form}");
        match run(valid).expect(form) {
            SparqlResult::Boolean(answer) => assert_eq!(answer, found, "{form}"),
            SparqlResult::Solutions { rows, .. } => assert_eq!(!rows.is_empty(), found, "{form}"),
            SparqlResult::Graph(_) => panic!("{form}: another outcome"),
        }
    }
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

/// The rows that an ended query certifies as the first ones of its answer, or `None` where it
/// certifies no rows or completes.
fn certified_prefix(outcome: &GovernedOutcome) -> Option<&Vec<Vec<Option<TermValue>>>> {
    let GovernedOutcome::BudgetExhausted(exhausted) = outcome else {
        return None;
    };
    match &exhausted.partial {
        PartialAnswers::Certain(answers) if answers.is_positional_prefix() => {
            match answers.result() {
                SparqlResult::Solutions { rows, .. } => Some(rows),
                _ => panic!("a select gives solutions"),
            }
        }
        _ => None,
    }
}

/// A `LIMIT` over part of an order, or over a join with part of an operand, takes rows that
/// are not the first ones of the answer. A `UNION` above it does not certify them as such,
/// and still certifies the rows of an arm that ended before the stop.
#[test]
fn a_union_certifies_no_row_that_a_limit_took_from_a_partial_arm() {
    let dataset = dataset(40);
    let order = "{ SELECT ?s { ?s <http://example.org/value> ?o } ORDER BY DESC(?s) LIMIT 1 }";
    let join = "{ SELECT ?s ?n { ?s <http://example.org/value> ?o . \
        ?o <http://example.org/name>? ?n } LIMIT 20 }";
    let none = "{ ?s <http://example.org/none> ?o }";
    let names = "{ ?s <http://example.org/name> ?o }";
    for (query, whole_arm) in [
        (format!("SELECT * {{ {order} UNION {none} }} LIMIT 10"), 0),
        (format!("SELECT * {{ {join} UNION {none} }} LIMIT 1000"), 0),
        (
            format!("SELECT * {{ {names} UNION {order} }} LIMIT 1000"),
            10,
        ),
    ] {
        let all = rows(&*dataset, &query);
        let (mut most, mut completed) = (0, false);
        for after in 0..400 {
            let governors = QueryGovernors::UNBOUNDED.with_stop_signal(Arc::new(StopAfter {
                after,
                polls: AtomicUsize::new(0),
            }));
            let outcome = run(&*dataset, &query, &governors);
            completed |= outcome.is_complete();
            if let Some(found) = certified_prefix(&outcome) {
                assert!(
                    all.starts_with(found),
                    "a certified prefix is a prefix of the answer"
                );
                most = most.max(found.len());
            }
        }
        assert!(completed, "the stops cover the evaluation");
        assert!(
            most >= whole_arm,
            "a certified prefix keeps the rows of the whole arm"
        );
    }
}

/// A property path that a stop cuts short inside its node scan, or inside a step that sorts
/// what it finds, can miss rows between the ones it has. Nothing certifies those as the first
/// rows. Without a selection by position above, the path certifies them as rows of the answer.
/// Below a `LIMIT` or an `OFFSET` it ends before them, and the first rows stay certified.
#[test]
fn a_path_cut_short_certifies_no_row_after_a_missing_one() {
    let dataset = dataset(40);
    let name = "<http://example.org/name>";
    let none = "{ ?s <http://example.org/none> ?o }";
    let graph = "GRAPH <http://example.org/graph>";
    let loops = format!("?s {name}? ?s");
    // The nodes that an object reaches forward have later identifiers than those it reaches
    // backward, which are read second.
    let pairs = format!("?s ({name}|^<http://example.org/value>)* ?o");
    let none_either_way = "<http://example.org/none>|^<http://example.org/none>";
    let others = format!("?s !({none_either_way}) ?o");
    let limited = |path: &str, rows: u32| format!("{{ SELECT * {{ {path} }} LIMIT {rows} }}");
    let skipped = format!("{{ SELECT * {{ {loops} }} OFFSET 1 LIMIT 3 }}");
    for (case, selected, pattern) in [
        ("loops", false, format!("{{ {loops} }}")),
        ("pairs", false, format!("{{ {pairs} }}")),
        ("negated set", false, format!("{{ {others} }}")),
        ("graph", false, format!("{{ {graph} {{ {loops} }} }}")),
        ("union", false, format!("{{ {{ {loops} }} UNION {none} }}")),
        ("root limit", true, format!("{{ {pairs} }} LIMIT 1000")),
        (
            "root limit, union",
            true,
            format!("{{ {{ {loops} }} UNION {none} }} LIMIT 10"),
        ),
        (
            "root limit, whole first arm",
            true,
            format!("{{ {{ ?s <http://example.org/value> ?o }} UNION {{ {pairs} }} }} LIMIT 1000"),
        ),
        (
            "limited arm, loops",
            true,
            format!("{{ {} UNION {none} }} LIMIT 3", limited(&loops, 3)),
        ),
        (
            "limited arm, pairs",
            true,
            format!("{{ {} UNION {none} }} LIMIT 30", limited(&pairs, 30)),
        ),
        (
            "limited arm, negated set",
            true,
            format!("{{ {} UNION {none} }} LIMIT 30", limited(&others, 30)),
        ),
        (
            "limited arm, offset",
            true,
            format!("{{ {skipped} UNION {none} }} LIMIT 3"),
        ),
        (
            "limited arm, graph",
            true,
            format!(
                "{{ {graph} {{ {} UNION {none} }} }} LIMIT 3",
                limited(&loops, 3)
            ),
        ),
        (
            "limited second arm",
            true,
            format!("{{ {none} UNION {} }} LIMIT 3", limited(&loops, 3)),
        ),
    ] {
        let query = format!("SELECT * {pattern}");
        let whole = rows(&*dataset, &query);
        let (mut kept, mut completed) = (0, false);
        for after in 0..1000 {
            let signal = StopAfter {
                after,
                polls: AtomicUsize::new(0),
            };
            for governors in [
                QueryGovernors::UNBOUNDED.with_stop_signal(Arc::new(signal)),
                QueryGovernors::UNBOUNDED.with_fuel(after as u64),
            ] {
                let outcome = run(&*dataset, &query, &governors);
                completed |= outcome.is_complete();
                if let Some(prefix) = certified_prefix(&outcome) {
                    assert!(
                        whole.starts_with(prefix),
                        "{case}: a certified prefix is a prefix of the answer"
                    );
                    kept += prefix.len();
                } else if let GovernedOutcome::BudgetExhausted(exhausted) = &outcome {
                    assert!(!selected, "{case}: the first rows stay certified");
                    if let PartialAnswers::Certain(answers) = &exhausted.partial
                        && let SparqlResult::Solutions { rows, .. } = answers.result()
                    {
                        assert!(
                            rows.iter().all(|row| whole.contains(row)),
                            "{case}: a certified row is in the answer"
                        );
                        kept += rows.len();
                    }
                }
            }
        }
        assert!(completed, "{case}: the stops cover the evaluation");
        assert!(kept > 0, "{case}: the rows found before a stop are kept");
    }
    // A single start is cut inside its one walk, so only a claim about a bag keeps its rows.
    let query = format!("SELECT * {{ <http://example.org/s0> ({name}|!{name})* ?o }}");
    let whole = rows(&*dataset, &query);
    let found = (0..40).any(|fuel| {
        let outcome = run(
            &*dataset,
            &query,
            &QueryGovernors::UNBOUNDED.with_fuel(fuel),
        );
        matches!(&outcome, GovernedOutcome::BudgetExhausted(exhausted)
            if matches!(&exhausted.partial, PartialAnswers::Certain(answers)
                if !answers.is_positional_prefix()
                    && matches!(answers.result(), SparqlResult::Solutions { rows, .. }
                        if !rows.is_empty() && rows.iter().all(|row| whole.contains(row)))))
    });
    assert!(found, "the rows of a walk from one start are kept");
}

/// A closing `LIMIT` needs no higher live-byte ceiling than its whole pattern does, and a
/// lower ceiling ends the query without a row that is not one of the first.
#[test]
fn a_closing_limit_does_not_raise_the_live_byte_ceiling() {
    let dataset = dataset(300);
    for pattern in [
        "?s ?p ?o",
        "?s ?p ?o FILTER(isIRI(?s))",
        "GRAPH <http://example.org/graph> { ?s ?p ?o }",
        "GRAPH ?g { ?s ?p ?o }",
    ] {
        let limited = format!("SELECT * {{ {pattern} }} LIMIT 1000");
        let whole = format!("SELECT * {{ {pattern} }}");
        let all = rows(&*dataset, &whole);
        let mut completed = false;
        for ceiling in (10_000..400_000).step_by(3000) {
            let governors = QueryGovernors::UNBOUNDED.with_max_live_bytes(ceiling);
            let needed = run(&*dataset, &whole, &governors).is_complete();
            let outcome = run(&*dataset, &limited, &governors);
            assert!(outcome.is_complete() || !needed, "{limited} {ceiling}");
            if let Some(found) = certified_prefix(&outcome) {
                assert!(all.starts_with(found), "{limited} {ceiling}");
            }
            completed |= needed;
        }
        assert!(completed, "{whole}: the ceilings reach a complete answer");
    }
}

/// A stop keeps every row that was found below a `GRAPH`, also those of a block that was not
/// full. Below a `FILTER` or a `BIND` it keeps at least the rows that a whole evaluation of
/// the pattern has passed through either at the same poll.
#[test]
fn a_stop_keeps_the_rows_found_below_a_graph_and_a_filter() {
    let dataset = dataset(300);
    let stopped = |query: &str, after: usize| {
        let governors = QueryGovernors::UNBOUNDED.with_stop_signal(Arc::new(StopAfter {
            after,
            polls: AtomicUsize::new(0),
        }));
        let outcome = run(&*dataset, query, &governors);
        certified_prefix(&outcome).expect(query).clone()
    };
    let graph = "SELECT * { GRAPH <http://example.org/graph> { ?s ?p ?o } } LIMIT 1000";
    let all = rows(&*dataset, graph);
    // Eight polls come before the first row, and each row takes one.
    for after in [50, 70, 100] {
        assert_eq!(stopped(graph, after), all[..after - 8], "{after}");
    }
    for operator in ["FILTER(isIRI(?s))", "BIND(STR(?o) AS ?z)"] {
        let whole = format!("SELECT * {{ ?s ?p ?o {operator} }}");
        let all = rows(&*dataset, &whole);
        for after in [100, 400, 500] {
            let found = stopped(&format!("{whole} LIMIT 1000"), after);
            assert!(all.starts_with(&found), "{operator} {after}");
            let least = stopped(&whole, after).len();
            assert!(
                !found.is_empty() && found.len() >= least,
                "{operator} {after}"
            );
        }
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
