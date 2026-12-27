// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A property path whose endpoint an enclosing join has already bound is evaluated at the
//! bound nodes: the work follows the answer, and the answer is the one the whole relation
//! gives.
//!
//! The reference form writes the path as `{ SELECT ?s ?x WHERE { ?s … ?x } }`. A path
//! below a projection never sees the enclosing join's bindings, so the reference joins the
//! path's whole relation.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use purrdf_core::{
    DatasetView, GraphMatch, InMemoryPageProvider, PagedDataset, QuadIds, QuadProbePlan,
    RdfDataset, RdfDatasetBuilder, RdfLiteral, RdfStoreCapabilities, ResourceDimension,
    SparqlEngine, SparqlRequest, TermId, TermValue,
};
use purrdf_sparql_algebra::{
    Chain, Child, GraphPattern, GroundTerm, NamedNode, PropertyPathExpression, TermPattern,
    Variable,
};
use purrdf_sparql_eval::{
    EvalCtx, EvalError, EvalOptions, GovernorState, NativeSparqlEngine, PartialAnswers,
    QueryGovernors, QueryOptions, eval,
};
use purrdf_testkit::rng::SplitMix64;
use support::{EX, part_trees, render_cell, solutions};

const PREFIX: &str = "PREFIX ex: <http://example.org/>\n";

fn request(query: &str) -> SparqlRequest<'_> {
    SparqlRequest {
        query,
        base_iri: None,
        substitutions: &[],
    }
}

/// The rows in result order, each cell rendered.
fn rows(dataset: &Arc<RdfDataset>, query: &str) -> Vec<Vec<String>> {
    let result = NativeSparqlEngine::new()
        .query(dataset, request(query))
        .unwrap_or_else(|error| panic!("{query}\n{error}"));
    rendered(&solutions(result).1)
}

fn rendered(rows: &[Vec<Option<TermValue>>]) -> Vec<Vec<String>> {
    rows.iter()
        .map(|row| row.iter().map(|cell| render_cell(cell.as_ref())).collect())
        .collect()
}

/// The fuel `query` consumes, and its row count.
fn fuel(dataset: &Arc<RdfDataset>, query: &str) -> (u64, usize) {
    let outcome = NativeSparqlEngine::new()
        .query_governed(
            dataset,
            request(query),
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED,
        )
        .expect("a metered query answers");
    let fuel = outcome.evidence().consumed_in(ResourceDimension::Fuel);
    let result = outcome.into_complete().expect("a metered query completes");
    (fuel, support::row_count(&result))
}

#[test]
fn the_work_of_a_bound_endpoint_does_not_grow_with_the_dataset() {
    let small = part_trees(2_000);
    let large = part_trees(4_000);
    for (body, expected) in [
        // The start, bound by each kind of driver.
        ("?s ex:tag \"TAG-1999\" . ?s ex:partOf+ ?x", 3),
        ("?s ex:tag \"TAG-1999\" . ?s ex:partOf* ?x", 4),
        ("?s ex:tag \"TAG-1999\" . ?s ex:partOf? ?x", 2),
        ("?s ex:tag \"TAG-1999\" . ?s ex:partOf{2,3} ?x", 2),
        ("?s ex:tag \"TAG-1999\" . ?s (ex:partOf|ex:tag) ?x", 2),
        ("VALUES ?s { ex:part1999 } ?s ex:partOf+ ?x", 3),
        ("?s ex:partOf+ ?x VALUES ?s { ex:part1999 }", 3),
        ("BIND(ex:part1999 AS ?s) ?s ex:partOf+ ?x", 3),
        (
            "{ SELECT ?s WHERE { ?s ex:tag \"TAG-1999\" } } ?s ex:partOf+ ?x",
            3,
        ),
        ("?s ex:tag \"TAG-1999\" LATERAL { ?s ex:partOf+ ?x }", 3),
        // The end.
        ("?x ex:tag \"TAG-1019\" . ?s ex:partOf+ ?x", 10),
        ("?x ex:tag \"TAG-1019\" . ?s ex:partOf* ?x", 11),
        ("VALUES ?x { ex:part1019 } ?s ex:partOf+ ?x", 10),
        ("?x ex:tag \"TAG-1019\" LATERAL { ?s ex:partOf+ ?x }", 10),
        // Both ends, from one driver and from two.
        (
            "VALUES (?s ?x) { (ex:part1999 ex:part1000) } ?s ex:partOf+ ?x",
            1,
        ),
        (
            "?s ex:tag \"TAG-1999\" . ?x ex:tag \"TAG-1000\" . ?s ex:partOf+ ?x",
            1,
        ),
        // Operands that hold the path below other operators.
        ("?s ex:tag \"TAG-1999\" OPTIONAL { ?s ex:partOf+ ?x }", 3),
        (
            "?s ex:tag \"TAG-1999\" OPTIONAL { ?s ex:partOf+ ?x . OPTIONAL { ?x ex:tag ?t } }",
            3,
        ),
        ("?s ex:tag \"TAG-1999\" MINUS { ?s ex:partOf+ ?x }", 0),
        (
            "?s ex:tag \"TAG-1999\" . { ?s ex:partOf+ ?x } UNION { ?x ex:partOf+ ?s }",
            3,
        ),
        (
            "?s ex:tag \"TAG-1999\" . { ?s ex:partOf+ ?x . FILTER(?x != ex:part1000) }",
            2,
        ),
    ] {
        let query = format!("{PREFIX}SELECT * WHERE {{ {body} }}");
        let (before, count) = fuel(&small, &query);
        let (after, again) = fuel(&large, &query);
        assert_eq!((count, again), (expected, expected), "{body}");
        assert_eq!(before, after, "{body}: twice the data, the same work");
        assert!(after < 200, "{body}: {after} fuel for {expected} rows");
    }
}

/// Every node of a chain leads to `end`, so the predecessors of `end` close over each
/// other, while only two nodes have a first edge for a forward walk to follow.
fn converging_chain() -> Arc<RdfDataset> {
    support::local_dataset(
        (0..400)
            .flat_map(|index| {
                [
                    (format!("n{index}"), "next", format!("n{}", index + 1)),
                    (format!("n{index}"), "ends", "end".to_owned()),
                ]
            })
            .chain([
                ("u".to_owned(), "first", "v".to_owned()),
                ("n0".to_owned(), "first", "n1".to_owned()),
            ]),
    )
}

#[test]
fn a_broad_driver_costs_no_more_than_the_whole_relation() {
    let trees = part_trees(2_000);
    // A single chain: the closures of its nodes are quadratic in either direction, and
    // one `ex:last` edge leaves almost every backward walk without an answer.
    let chain = support::local_dataset(
        (0..400)
            .map(|index| (format!("n{index}"), "next", format!("n{}", index + 1)))
            .chain([("start".to_owned(), "first", "n0".to_owned())]),
    );
    let converging = converging_chain();
    for (dataset, body, path) in [
        (&trees, "?s ex:tag ?t .", "ex:partOf+"),
        (&trees, "?s ex:tag ?t .", "ex:partOf*"),
        (&trees, "?x ex:tag ?t .", "ex:partOf+"),
        (&trees, "?x ex:tag ?t .", "ex:partOf*"),
        // Few enough ends to begin backward: the parts that have children.
        (
            &trees,
            "?x ex:tag ?t . FILTER EXISTS { ?c ex:partOf ?x }",
            "ex:partOf+",
        ),
        (&chain, "?s ex:next ?t .", "ex:next+"),
        (&chain, "?x ex:next ?t .", "ex:next+"),
        (&chain, "?x ex:next ?t .", "ex:first/ex:next*"),
        (
            &converging,
            "VALUES ?x { ex:end ex:v }",
            "ex:first/ex:next*/ex:ends",
        ),
        (
            &converging,
            "VALUES ?x { ex:v ex:end }",
            "(ex:first/(ex:next+)+/ex:ends)+",
        ),
        (
            &converging,
            "VALUES ?x { ex:end }",
            "ex:first/ex:next*/ex:ends",
        ),
    ] {
        let bound = format!("{PREFIX}SELECT * WHERE {{ {body} ?s {path} ?x }}");
        let whole = format!(
            "{PREFIX}SELECT * WHERE {{ {body} {{ SELECT ?s ?x WHERE {{ ?s {path} ?x }} }} }}"
        );
        assert_eq!(rows(dataset, &bound), rows(dataset, &whole), "{bound}");
        let (bound_fuel, _) = fuel(dataset, &bound);
        let (whole_fuel, _) = fuel(dataset, &whole);
        // A backward walk that is given up charges the query nothing.
        assert!(
            bound_fuel <= whole_fuel,
            "{bound}: {bound_fuel} fuel, {whole_fuel} for the whole relation"
        );
    }
}

#[test]
fn a_zero_length_step_starts_only_at_nodes_of_the_active_graph() {
    let mut builder = RdfDatasetBuilder::new();
    let [a, b, c, p, g] =
        ["a", "b", "c", "p", "g"].map(|name| builder.intern_iri(&format!("{EX}{name}")).unwrap());
    builder.push_quad(a, p, b, None).unwrap();
    builder.push_quad(c, p, c, Some(g)).unwrap();
    let dataset = builder.freeze().unwrap();
    for (body, expected) in [
        ("VALUES ?s { ex:a } ?s ex:p* ?x", 2),
        ("VALUES ?s { ex:b } ?s ex:p* ?x", 1),
        // Not in the data at all, only a predicate, and a node of another graph.
        ("VALUES ?s { ex:absent } ?s ex:p* ?x", 0),
        ("VALUES ?s { ex:p } ?s ex:p* ?x", 0),
        ("VALUES ?s { ex:c } ?s ex:p* ?x", 0),
        ("VALUES ?x { ex:absent } ?s ex:p? ?x", 0),
        ("VALUES ?x { ex:c } ?s ex:p? ?x", 0),
        // Zero length below another repetition.
        ("VALUES ?s { ex:a } ?s (ex:p?)+ ?x", 2),
        ("VALUES ?s { ex:c } ?s (ex:p?)+ ?x", 0),
        ("VALUES ?s { ex:c } ?s (ex:p*){2,3} ?x", 0),
        ("VALUES ?x { ex:c } ?s (ex:p?)+ ?x", 0),
        ("VALUES ?s { ex:a } GRAPH ?g { ?s (ex:p?)+ ?x }", 0),
        ("VALUES ?s { ex:c } GRAPH ex:g { ?s ex:p* ?x }", 1),
        // A constant endpoint is a term of the query and keeps its own identity.
        ("VALUES ?x { ex:absent } ex:absent ex:p* ?x", 1),
        ("VALUES ?s { ex:absent } ?s ex:p* ex:absent", 1),
        // Unbound in one solution: that solution is compatible with every start.
        ("VALUES ?s { ex:a UNDEF } ?s ex:p* ?x", 5),
        ("VALUES ?s { ex:a ex:a } ?s ex:p+ ?x", 2),
    ] {
        let query = format!("{PREFIX}SELECT * WHERE {{ {body} }}");
        assert_eq!(rows(&dataset, &query).len(), expected, "{body}");
    }
}

#[test]
fn looking_for_a_start_in_a_merged_graph_is_charged_for_every_graph() {
    let mut builder = RdfDatasetBuilder::new();
    let [p, elsewhere, other] =
        ["p", "elsewhere", "other"].map(|name| builder.intern_iri(&format!("{EX}{name}")).unwrap());
    for graph in 0..50 {
        let id = builder.intern_iri(&format!("{EX}g{graph}")).unwrap();
        for index in 0..4 {
            let [s, o] = [index, index + 1].map(|node| {
                let name = format!("{EX}n{graph}_{node}");
                builder.intern_iri(&name).unwrap()
            });
            builder.push_quad(s, p, o, Some(id)).unwrap();
        }
    }
    builder
        .push_quad(elsewhere, p, elsewhere, Some(other))
        .unwrap();
    let dataset = builder.freeze().unwrap();
    let from: Vec<String> = (0..50).map(|graph| format!("FROM ex:g{graph}")).collect();
    let from = from.join(" ");
    let query = |body: &str| format!("{PREFIX}SELECT * {from} WHERE {{ {body} }}");

    // A node of no selected graph is looked for as subject and as object in each.
    for body in [
        "VALUES ?s { ex:elsewhere } ?s ex:p* ?x",
        "VALUES ?x { ex:elsewhere } ?s ex:p* ?x",
    ] {
        let (used, count) = fuel(&dataset, &query(body));
        assert_eq!(count, 0, "{body}");
        assert!(used >= 100, "{body}: {used} fuel for 100 lookups");
    }
    // Looking for many nodes in many graphs costs no more than reading the graphs.
    let whole = "?s ex:p ?o . { SELECT ?s ?x WHERE { ?s ex:p* ?x } }";
    let bound = "?s ex:p ?o . ?s ex:p* ?x";
    assert_eq!(rows(&dataset, &query(bound)), rows(&dataset, &query(whole)),);
    let (bound_fuel, _) = fuel(&dataset, &query(bound));
    let (whole_fuel, _) = fuel(&dataset, &query(whole));
    assert!(bound_fuel <= whole_fuel, "{bound_fuel} over {whole_fuel}");
}

#[test]
fn a_single_end_is_walked_backward_over_the_whole_dataset() {
    // Every quad is an edge of the one closure.
    let chain = support::local_dataset(
        (0..400).map(|index| (format!("n{index}"), "next", format!("n{}", index + 1))),
    );
    let quads = u64::try_from(chain.quad_count()).unwrap();
    let path = "?s ex:next+ ?x";
    let bound = format!("{PREFIX}SELECT * WHERE {{ VALUES ?x {{ ex:n400 }} {path} }}");
    let whole = format!(
        "{PREFIX}SELECT * WHERE {{ VALUES ?x {{ ex:n400 }} {{ SELECT ?s ?x WHERE {{ {path} }} }} }}"
    );
    assert_eq!(rows(&chain, &bound), rows(&chain, &whole));
    let (bound_fuel, count) = fuel(&chain, &bound);
    let (whole_fuel, _) = fuel(&chain, &whole);
    assert_eq!(count, 400);
    // The scan for start nodes alone reads every quad.
    assert!(
        bound_fuel + quads <= whole_fuel,
        "{bound_fuel} fuel, {whole_fuel} for the whole relation"
    );
}

/// A query text splits a sequence into joins, so a sequence that is one path of the
/// algebra is built here.
#[test]
fn a_sequence_walked_backward_is_given_up_inside_a_traversal() {
    let dataset = converging_chain();
    let step = |name: &str| {
        PropertyPathExpression::NamedNode(NamedNode::new_unchecked(format!("{EX}{name}")))
    };
    let any_next = PropertyPathExpression::ZeroOrMore(Child::new(step("next")));
    let from_end = PropertyPathExpression::Reverse(Child::new(step("ends")));
    for (steps, expected) in [
        // Closures of 400 nodes over each other.
        (vec![step("first"), any_next, step("ends")], 1),
        // No repetition: 400 derivations of each of 400 nodes.
        (
            vec![
                step("first"),
                step("next"),
                step("ends"),
                from_end,
                step("ends"),
            ],
            400,
        ),
    ] {
        let path = GraphPattern::Path {
            subject: TermPattern::Variable(Variable::new("s")),
            path: PropertyPathExpression::Sequence(Chain::try_from(steps).unwrap()),
            object: TermPattern::Variable(Variable::new("x")),
        };
        let whole = GraphPattern::Project {
            inner: Child::new(path.clone()),
            variables: vec![Variable::new("s"), Variable::new("x")],
        };
        for ends in [&["end", "v"][..], &["end"]] {
            let run = |right: &GraphPattern| {
                let end = |name: &&str| {
                    let node = NamedNode::new_unchecked(format!("{EX}{name}"));
                    vec![Some(GroundTerm::NamedNode(node))]
                };
                let pattern = GraphPattern::Join {
                    left: Child::new(GraphPattern::Values {
                        variables: vec![Variable::new("x")],
                        bindings: ends.iter().map(end).collect(),
                    }),
                    right: Child::new(right.clone()),
                };
                let state = Arc::new(GovernorState::new(&QueryGovernors::METERED));
                let mut ctx = EvalCtx::new(&*dataset).with_governors(Arc::clone(&state));
                let count = eval(&pattern, &mut ctx).unwrap().rows.len();
                (count, state.evidence().consumed_in(ResourceDimension::Fuel))
            };
            let (count, used) = run(&path);
            let (reference, whole_fuel) = run(&whole);
            assert_eq!((count, reference), (expected, expected), "{ends:?}");
            assert!(
                used <= whole_fuel,
                "{ends:?}: {used} fuel, {whole_fuel} for the whole relation"
            );
        }
    }
}

#[test]
fn a_short_table_row_is_refused_by_the_table() {
    let dataset = part_trees(10);
    let variable = |name: &str| Variable::new(name);
    let path = GraphPattern::Path {
        subject: TermPattern::Variable(variable("s")),
        path: PropertyPathExpression::OneOrMore(Child::new(PropertyPathExpression::NamedNode(
            NamedNode::new_unchecked(format!("{EX}partOf")),
        ))),
        object: TermPattern::Variable(variable("x")),
    };
    let pattern = GraphPattern::Join {
        left: Child::new(path),
        right: Child::new(GraphPattern::Values {
            variables: vec![variable("t"), variable("s")],
            bindings: vec![vec![None]],
        }),
    };
    let error = eval(&pattern, &mut EvalCtx::new(&*dataset)).unwrap_err();
    assert!(
        matches!(error, EvalError::WorkspaceBoundOverflow),
        "{error:?}"
    );
}

/// A small cyclic graph, some of it in two named graphs, with a tag on every node.
/// Every other one also holds a third graph large enough for a backward walk to finish
/// before its allowance is spent.
fn random_dataset(state: &mut SplitMix64) -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    let node_count = 3 + state.below_usize(4);
    let nodes: Vec<TermId> = (0..node_count)
        .map(|index| builder.intern_iri(&format!("{EX}n{index}")).unwrap())
        .collect();
    let predicates: Vec<TermId> = (0..3)
        .map(|index| builder.intern_iri(&format!("{EX}p{index}")).unwrap())
        .collect();
    let graphs: Vec<Option<TermId>> = ["g0", "g1"]
        .iter()
        .map(|name| Some(builder.intern_iri(&format!("{EX}{name}")).unwrap()))
        .chain([None, None])
        .collect();
    let tag = builder.intern_iri(&format!("{EX}tag")).unwrap();
    for (index, &node) in nodes.iter().enumerate() {
        let value = builder
            .intern_literal(RdfLiteral::simple(format!("t{}", index % 3)))
            .unwrap();
        builder.push_quad(node, tag, value, None).unwrap();
    }
    for _ in 0..4 + state.below_usize(9) {
        let s = nodes[state.below_usize(node_count)];
        let p = predicates[state.below_usize(3)];
        let o = nodes[state.below_usize(node_count)];
        let g = graphs[state.below_usize(graphs.len())];
        builder.push_quad(s, p, o, g).unwrap();
    }
    if state.below(2) == 0 {
        let ballast = builder.intern_iri(&format!("{EX}ballast")).unwrap();
        for index in 0..200 {
            let node = builder.intern_iri(&format!("{EX}b{index}")).unwrap();
            builder
                .push_quad(node, ballast, ballast, Some(ballast))
                .unwrap();
        }
    }
    builder.freeze().expect("the random dataset freezes")
}

/// A path over every operator, in query syntax.
fn random_path(state: &mut SplitMix64, depth: usize) -> String {
    let leaf = |state: &mut SplitMix64| match state.below(8) {
        0..=4 => format!("ex:p{}", state.below(4)),
        5 => format!("!(ex:p{}|^ex:p{})", state.below(3), state.below(3)),
        6 => format!("!(ex:p{}|ex:tag)", state.below(3)),
        _ => format!("^ex:p{}", state.below(3)),
    };
    if depth == 0 {
        return leaf(state);
    }
    let operand = random_path(state, depth - 1);
    match state.below(10) {
        0 => leaf(state),
        1 => format!("^({operand})"),
        2 => format!("({operand})?"),
        3 => format!("({operand})*"),
        4 | 5 => format!("({operand})+"),
        6 => format!("({operand}){{{},{}}}", state.below(2), 1 + state.below(3)),
        7 => format!("({operand})/({})", random_path(state, depth - 1)),
        _ => format!("({operand})|({})", random_path(state, depth - 1)),
    }
}

/// Operands that bind `?s`, `?x`, both or neither in some or all of their solutions.
const DRIVERS: [&str; 12] = [
    "VALUES ?s { ex:n0 }",
    "VALUES ?s { ex:n2 ex:n0 ex:n0 ex:absent }",
    "VALUES ?s { ex:n1 UNDEF }",
    "VALUES ?x { ex:n1 }",
    "VALUES ?x { ex:n3 ex:n1 ex:n3 \"t1\" }",
    "VALUES (?s ?x) { (ex:n0 ex:n1) (ex:n1 ex:n1) (UNDEF ex:n0) }",
    "VALUES (?s ?x) { (ex:n0 ex:n1) (ex:n2 ex:n0) }",
    "?s ex:tag \"t0\" .",
    "?x ex:tag \"t1\" .",
    "?s ex:tag ?t . ?x ex:tag ?t .",
    "?a ex:tag \"t0\" OPTIONAL { ?a ex:p0 ?s }",
    "?a ex:tag \"t1\" BIND(?a AS ?x)",
];

/// Every variable of [`DRIVERS`] and [`OPERANDS`]: `SELECT *` orders its columns by the
/// form of the query.
const COLUMNS: &str = "?s ?x ?a ?t ?u ?g";

/// How the path is used. `PATH` is replaced by the triple or by its reference form.
const OPERANDS: [&str; 12] = [
    "{ PATH }",
    "OPTIONAL { PATH }",
    "MINUS { PATH }",
    "OPTIONAL { PATH FILTER(?x != ?s) }",
    "{ PATH ?x ex:tag ?u }",
    "{ PATH FILTER(isIRI(?x)) }",
    "{ PATH BIND(STR(?x) AS ?u) }",
    "{ PATH } UNION { ?s ex:p1 ?x }",
    "OPTIONAL { PATH OPTIONAL { ?x ex:p0 ?u } MINUS { ?x ex:p1 ?s } }",
    "GRAPH ?g { PATH }",
    "{ PATH } FILTER EXISTS { PATH }",
    "{ PATH } { PATH }",
];

#[test]
fn random_paths_give_the_rows_of_the_whole_relation() {
    let mut state = SplitMix64::new(0x000b_0d9e_4d01_4735);
    let sequential = NativeSparqlEngine::new().with_eval_options(EvalOptions {
        force_sequential: true,
        ..EvalOptions::default()
    });
    let mut nonempty = 0_usize;
    for case in 0..400 {
        let dataset = random_dataset(&mut state);
        let path = random_path(&mut state, case % 4);
        // A path from a node to itself, now and then.
        let end = if state.below(8) == 0 { "?s" } else { "?x" };
        let from = ["", "", "FROM ex:g0 FROM ex:g1 FROM NAMED ex:g1 "][state.below_usize(3)];
        // A repetition stays a path in the algebra. Beside its driver alone it joins the
        // same way in both forms, so there the order is comparable too.
        let repetition = path.ends_with(['+', '*', '?', '}']);
        let same = |mut actual: Vec<Vec<String>>,
                    mut expected: Vec<Vec<String>>,
                    ordered: bool,
                    query: &str| {
            if !ordered {
                actual.sort();
                expected.sort();
            }
            assert_eq!(actual, expected, "case {case}: {query}");
        };
        let triple = format!("?s {path} {end} .");
        let projected = if end == "?s" { "?s" } else { "?s ?x" };
        let whole = format!("{{ SELECT {projected} WHERE {{ {triple} }} }}");
        for driver in DRIVERS {
            let operand = OPERANDS[state.below_usize(OPERANDS.len())];
            let ordered = repetition && operand == OPERANDS[0];
            let query = |path: &str| {
                format!(
                    "{PREFIX}SELECT {COLUMNS} {from}WHERE {{ {driver} {} }}",
                    operand.replace("PATH", path)
                )
            };
            let bound = query(&triple);
            let expected = rows(&dataset, &query(&whole));
            same(rows(&dataset, &bound), expected.clone(), ordered, &bound);
            let forced = sequential.query(&dataset, request(&bound)).unwrap();
            same(
                rendered(&solutions(forced).1),
                expected.clone(),
                ordered,
                &bound,
            );
            nonempty += usize::from(!expected.is_empty());

            // Correlated substitution writes the driver's row beside the path. Its rows
            // are the join's when the driver binds what the path mentions, so compare it
            // where no solution leaves a variable open.
            if !driver.contains("UNDEF") && !driver.contains("OPTIONAL") {
                let lateral = format!(
                    "{PREFIX}SELECT {COLUMNS} {from}WHERE {{ {driver} LATERAL {{ {triple} }} }}"
                );
                let join = format!("{PREFIX}SELECT {COLUMNS} {from}WHERE {{ {driver} {whole} }}");
                same(
                    rows(&dataset, &lateral),
                    rows(&dataset, &join),
                    repetition,
                    &lateral,
                );
            }
            // The path first, the table second.
            if driver.starts_with("VALUES") {
                let after = format!("{PREFIX}SELECT {COLUMNS} {from}WHERE {{ {triple} {driver} }}");
                let reference =
                    format!("{PREFIX}SELECT {COLUMNS} {from}WHERE {{ {whole} {driver} }}");
                same(
                    rows(&dataset, &after),
                    rows(&dataset, &reference),
                    repetition,
                    &after,
                );
            }
        }
    }
    assert!(nonempty > 1_000, "only {nonempty} cases had an answer");
}

#[test]
fn every_execution_route_reads_the_bound_nodes() {
    let dataset = part_trees(2_000);
    let engine = NativeSparqlEngine::new();
    // Two pages: the tags, and the edges the path walks.
    let page = |keep: &str| {
        let mut builder = RdfDatasetBuilder::new();
        for index in 0..2_000 {
            let node = builder.intern_iri(&format!("{EX}part{index}")).unwrap();
            let local = index % 1000;
            if keep == "tag" {
                let tag = builder.intern_iri(&format!("{EX}tag")).unwrap();
                let value = builder
                    .intern_literal(RdfLiteral::simple(format!("TAG-{index}")))
                    .unwrap();
                builder.push_quad(node, tag, value, None).unwrap();
            } else if local > 0 {
                let part_of = builder.intern_iri(&format!("{EX}partOf")).unwrap();
                let parent = index / 1000 * 1000 + (local - 1) / 10;
                let parent = builder.intern_iri(&format!("{EX}part{parent}")).unwrap();
                builder.push_quad(node, part_of, parent, None).unwrap();
            }
        }
        builder.freeze().expect("a page freezes")
    };
    let paged = PagedDataset::from_provider(Arc::new(InMemoryPageProvider::new(vec![
        page("tag"),
        page("partOf"),
    ])))
    .expect("two pages seal");
    for (body, expected) in [
        ("?s ex:tag \"TAG-1999\" . ?s ex:partOf* ?x", 4),
        ("?x ex:tag \"TAG-1019\" . ?s ex:partOf+ ?x", 10),
        ("?s ex:tag \"TAG-1999\" LATERAL { ?s ex:partOf+ ?x }", 3),
        ("?s ex:tag \"TAG-1999\" OPTIONAL { ?s ex:partOf+ ?x }", 3),
        (
            "?s ex:tag \"TAG-1999\" . { ?s ex:partOf+ ?x } UNION { ?x ex:partOf+ ?s }",
            3,
        ),
    ] {
        let query = format!("{PREFIX}SELECT ?s ?x WHERE {{ {body} }}");
        let prepared = engine.prepare_query(&query, None).unwrap();
        let resident = rows(&dataset, &query);
        assert_eq!(resident.len(), expected, "{body}");
        let governors = QueryGovernors::METERED;

        let result = engine
            .query_prepared(&dataset, &prepared, &[], &QueryOptions::EMPTY)
            .unwrap();
        assert_eq!(rendered(&solutions(result).1), resident, "prepared: {body}");

        let outcome = engine
            .query_prepared_governed_view(&paged, &prepared, &[], &QueryOptions::EMPTY, &governors)
            .unwrap();
        let used = outcome.evidence().consumed_in(ResourceDimension::Fuel);
        assert!(used < 200, "paged: {body}: {used} fuel");
        let mut on_pages = rendered(&solutions(outcome.into_complete().unwrap()).1);
        let mut sorted = resident;
        on_pages.sort();
        sorted.sort();
        assert_eq!(on_pages, sorted, "paged: {body}");

        let mut cursor = engine
            .open_select_cursor_governed_view(
                dataset.as_ref(),
                &prepared,
                &[],
                &QueryOptions::EMPTY,
                &governors,
            )
            .unwrap();
        let mut delivered = 0;
        while cursor.next_row().unwrap().is_some() {
            delivered += 1;
        }
        assert_eq!(delivered, expected, "cursor: {body}");
        let used = cursor
            .governor_evidence()
            .unwrap()
            .consumed_in(ResourceDimension::Fuel);
        assert!(used < 200, "cursor: {body}: {used} fuel");
    }
}

/// Whether `query` completes within `budget` fuel.
fn completes_within(dataset: &Arc<RdfDataset>, query: &str, budget: u64) -> bool {
    NativeSparqlEngine::new()
        .query_governed(
            dataset,
            request(query),
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED.with_fuel(budget),
        )
        .expect("a governed query answers")
        .into_complete()
        .is_ok()
}

/// The bound form gives the rows of the whole relation in its order, takes no more fuel,
/// and completes within the fuel the whole relation takes.
fn assert_within_the_whole_relation(dataset: &Arc<RdfDataset>, bound: &str, whole: &str) {
    assert_eq!(rows(dataset, bound), rows(dataset, whole), "{bound}");
    let (bound_fuel, _) = fuel(dataset, bound);
    let (whole_fuel, _) = fuel(dataset, whole);
    assert!(
        bound_fuel <= whole_fuel,
        "{bound}: {bound_fuel} fuel, {whole_fuel} for the whole relation"
    );
    assert!(
        completes_within(dataset, bound, whole_fuel),
        "{bound}: refused within {whole_fuel} fuel"
    );
}

/// A table that binds both ends of a path without repetition is joined in the order of
/// the path's own derivations, in every execution route.
#[test]
fn a_path_without_repetition_keeps_its_derivation_order_under_a_table_of_both_ends() {
    // `a q e` comes first through the `ex:q` arm, then `a p d` through the negated one.
    for objects in [["d", "e"], ["e", "d"]] {
        let mut builder = RdfDatasetBuilder::new();
        let mut node = |name: &str| builder.intern_iri(&format!("{EX}{name}")).unwrap();
        let [a, b, c, p, q] = ["a", "b", "c", "p", "q"].map(&mut node);
        let [first, second] = objects.map(&mut node);
        let (d, e) = if objects[0] == "d" {
            (first, second)
        } else {
            (second, first)
        };
        let unrelated = node("unrelated");
        let mut quads = vec![(a, q, e), (a, p, d), (b, p, d), (c, p, d)];
        for index in 0..200 {
            quads.push((node(&format!("u{index}")), unrelated, unrelated));
        }
        for (s, p, o) in quads {
            builder.push_quad(s, p, o, None).unwrap();
        }
        let dataset = builder.freeze().unwrap();
        let table = "VALUES (?s ?x) { (ex:a ex:d) (ex:a ex:e) (ex:b ex:d) (ex:c ex:d) }";
        let path = "?s (ex:q|!ex:q) ?x";
        let whole = format!("{{ SELECT ?s ?x WHERE {{ {path} }} }}");
        let expected: Vec<Vec<String>> = [("a", "e"), ("a", "d"), ("b", "d"), ("c", "d")]
            .iter()
            .map(|(s, x)| vec![format!("<{EX}{s}>"), format!("<{EX}{x}>")])
            .collect();
        let paged =
            PagedDataset::from_provider(Arc::new(InMemoryPageProvider::new(vec![Arc::clone(
                &dataset,
            )])))
            .expect("one page seals");
        let engine = NativeSparqlEngine::new();
        let sequential = NativeSparqlEngine::new().with_eval_options(EvalOptions {
            force_sequential: true,
            ..EvalOptions::default()
        });
        for limit in ["", " LIMIT 1"] {
            let query = |operand: &str| {
                format!("{PREFIX}SELECT ?s ?x WHERE {{ {operand} {table} }}{limit}")
            };
            let (bound, reference) = (query(path), query(&whole));
            let pinned = &expected[..if limit.is_empty() { 4 } else { 1 }];
            assert_eq!(
                rows(&dataset, &reference),
                pinned,
                "{objects:?}: {reference}"
            );
            assert_eq!(rows(&dataset, &bound), pinned, "{objects:?}: {bound}");
            let forced = sequential.query(&dataset, request(&bound)).unwrap();
            assert_eq!(
                rendered(&solutions(forced).1),
                pinned,
                "sequential: {bound}"
            );

            let on_pages = |query: &str| {
                let prepared = engine.prepare_query(query, None).unwrap();
                let outcome = engine
                    .query_prepared_governed_view(
                        &paged,
                        &prepared,
                        &[],
                        &QueryOptions::EMPTY,
                        &QueryGovernors::METERED,
                    )
                    .unwrap();
                rendered(&solutions(outcome.into_complete().unwrap()).1)
            };
            assert_eq!(on_pages(&bound), on_pages(&reference), "paged: {bound}");

            let cursor_rows = |query: &str| {
                let prepared = engine.prepare_query(query, None).unwrap();
                let mut cursor = engine
                    .open_select_cursor_governed_view(
                        dataset.as_ref(),
                        &prepared,
                        &[],
                        &QueryOptions::EMPTY,
                        &QueryGovernors::METERED,
                    )
                    .unwrap();
                let mut delivered = Vec::new();
                while let Some(row) = cursor.next_row().unwrap() {
                    delivered.push(format!("{:?}", row.cells()));
                }
                delivered
            };
            let cursor = cursor_rows(&bound);
            assert_eq!(cursor.len(), pinned.len(), "cursor: {bound}");
            assert_eq!(cursor, cursor_rows(&reference), "cursor: {bound}");
        }
    }
}

/// A path under `GRAPH ?g` is evaluated once in each named graph. Looking up many bound
/// starts in a small graph must cost no more than reading that graph.
#[test]
fn bound_starts_cost_no_more_than_reading_each_named_graph() {
    let mut builder = RdfDatasetBuilder::new();
    let mut node = |name: &str| builder.intern_iri(&format!("{EX}{name}")).unwrap();
    let [tag, name, p] = ["tag", "name", "p"].map(&mut node);
    let mut quads = Vec::new();
    for index in 0..1_000 {
        let subject = node(&format!("s{index}"));
        quads.push((subject, tag, node("t"), None));
        quads.push((subject, name, node(&format!("name{index}")), None));
    }
    // More bound subjects than quads in every named graph, none of them in one.
    for graph in 0..100 {
        let [s, o, g] = [
            format!("x{graph}"),
            format!("y{graph}"),
            format!("g{graph}"),
        ]
        .map(|local| node(&local));
        quads.push((s, p, o, Some(g)));
    }
    for (s, p, o, g) in quads {
        builder.push_quad(s, p, o, g).unwrap();
    }
    let dataset = builder.freeze().unwrap();
    for (graph, path) in [
        ("?g", "ex:p+"),
        ("?g", "ex:p*"),
        ("?g", "!ex:q"),
        ("?g", "(ex:p|!ex:q)"),
        ("ex:g0", "ex:p+"),
        ("ex:g0", "ex:p*"),
    ] {
        let query = |operand: &str| {
            format!("{PREFIX}SELECT * WHERE {{ ?s ex:tag ?t . GRAPH {graph} {{ {operand} }} }}")
        };
        let bound = query(&format!("?s {path} ?x"));
        let whole = query(&format!("{{ SELECT ?s ?x WHERE {{ ?s {path} ?x }} }}"));
        assert_within_the_whole_relation(&dataset, &bound, &whole);
    }
}

/// A walk back from a bound end that is given up costs the query nothing: the query still
/// completes within the fuel the whole relation takes.
#[test]
fn a_walk_given_up_costs_the_query_nothing() {
    let converging = converging_chain();
    for (driver, path) in [
        ("VALUES ?x { ex:end }", "(ex:first/(ex:next+)+/ex:ends)+"),
        ("VALUES ?x { ex:end }", "ex:first/ex:next*/ex:ends"),
        (
            "VALUES ?x { ex:v ex:end }",
            "(ex:first/(ex:next+)+/ex:ends)+",
        ),
        ("VALUES ?x { ex:end ex:v }", "ex:first/ex:next*/ex:ends"),
    ] {
        let query = |operand: &str| format!("{PREFIX}SELECT * WHERE {{ {driver} {operand} }}");
        let bound = query(&format!("?s {path} ?x"));
        let whole = query(&format!("{{ SELECT ?s ?x WHERE {{ ?s {path} ?x }} }}"));
        assert_within_the_whole_relation(&converging, &bound, &whole);
    }
}

/// A filter that draws from the query's entropy sees the rows of the whole relation in a
/// substituted copy too: restricting the path would change which draw a row gets.
#[test]
fn a_stateful_filter_inside_lateral_sees_the_rows_of_the_whole_relation() {
    let mut builder = RdfDatasetBuilder::new();
    let mut node = |name: &str| builder.intern_iri(&format!("{EX}{name}")).unwrap();
    // `n1` before `n5`: the walk over every node meets `(n1, n2)` first.
    let [n1, n2, n5, n6, n0, z, next, p, q] =
        ["n1", "n2", "n5", "n6", "n0", "z", "next", "p", "q"].map(&mut node);
    for (s, p, o) in [
        (n0, next, n5),
        (n1, p, n2),
        (n5, p, n6),
        (n2, q, z),
        (n6, q, z),
    ] {
        builder.push_quad(s, p, o, None).unwrap();
    }
    let dataset = builder.freeze().unwrap();
    let filter = "FILTER EXISTS { ?x ex:q ?y FILTER(RAND() < 0.5) }";
    let query = |operand: &str| {
        format!(
            "{PREFIX}SELECT * WHERE {{ VALUES ?a {{ ex:n0 }} \
             LATERAL {{ ?a ex:next ?s . {{ {operand} {filter} }} }} }}"
        )
    };
    let bound = query("?s ex:p+ ?x");
    let whole = query("{ SELECT ?s ?x WHERE { ?s ex:p+ ?x } }");
    let mut differs = 0;
    for seed in 0..32 {
        let options = QueryOptions::new().with_entropy_seed(seed);
        let run = |query: &str| {
            let result = NativeSparqlEngine::new()
                .query_with_options_view(dataset.as_ref(), request(query), &options)
                .unwrap_or_else(|error| panic!("{query}\n{error}"));
            rendered(&solutions(result).1)
        };
        let expected = run(&whole);
        if run(&bound) != expected {
            differs += 1;
        }
    }
    assert_eq!(differs, 0, "{differs} of 32 seeds gave other rows: {bound}");
}

/// A view that counts every pattern lookup the evaluator makes and every quad it reads
/// through one, so that work done without a charge shows.
struct ReadCounting {
    inner: Arc<RdfDataset>,
    reads: AtomicUsize,
    lookups: AtomicUsize,
}

impl ReadCounting {
    fn new(inner: &Arc<RdfDataset>) -> Self {
        Self {
            inner: Arc::clone(inner),
            reads: AtomicUsize::new(0),
            lookups: AtomicUsize::new(0),
        }
    }

    fn count(&self) {
        self.reads.fetch_add(1, Ordering::Relaxed);
    }

    fn look_up(&self) {
        self.lookups.fetch_add(1, Ordering::Relaxed);
    }
}

impl DatasetView for ReadCounting {
    type Id = TermId;
    type ReadError = std::convert::Infallible;
    type TermGuard<'a>
        = purrdf_core::TermRef<'a, Self::Id>
    where
        Self: 'a;
    type ProbePlan = QuadProbePlan;

    fn quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        DatasetView::quads(&*self.inner).inspect(|_| self.count())
    }

    fn resolve(&self, id: TermId) -> Result<Self::TermGuard<'_>, Self::ReadError> {
        Ok(self.inner.as_ref().resolve(id))
    }

    fn quads_for_pattern(
        &self,
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        g: GraphMatch,
    ) -> impl Iterator<Item = QuadIds> + '_ {
        self.look_up();
        DatasetView::quads_for_pattern(&*self.inner, s, p, o, g).inspect(|_| self.count())
    }

    fn term_id_by_value(&self, value: &TermValue) -> Result<Option<Self::Id>, Self::ReadError> {
        Ok(self.inner.as_ref().term_id_by_value(value))
    }

    fn capabilities(&self) -> RdfStoreCapabilities {
        DatasetView::capabilities(&*self.inner)
    }

    fn len_hint(&self) -> Option<u64> {
        DatasetView::len_hint(&*self.inner)
    }

    fn probe_plan(
        &self,
        s_bound: bool,
        p_bound: bool,
        o_bound: bool,
        g: GraphMatch,
    ) -> QuadProbePlan {
        DatasetView::probe_plan(&*self.inner, s_bound, p_bound, o_bound, g)
    }

    fn quads_for_pattern_with_plan(
        &self,
        plan: &QuadProbePlan,
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        g: GraphMatch,
    ) -> impl Iterator<Item = QuadIds> + '_ {
        self.look_up();
        DatasetView::quads_for_pattern_with_plan(&*self.inner, plan, s, p, o, g)
            .inspect(|_| self.count())
    }

    fn cardinality_estimate(
        &self,
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        g: GraphMatch,
    ) -> u64 {
        DatasetView::cardinality_estimate(&*self.inner, s, p, o, g)
    }

    fn term_count(&self) -> u64 {
        DatasetView::term_count(&*self.inner)
    }

    fn stats_fingerprint(&self) -> u64 {
        DatasetView::stats_fingerprint(&*self.inner)
    }

    fn reifier_quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        DatasetView::reifier_quads(&*self.inner)
    }

    fn reifier_quads_of(&self, reifier: TermId) -> impl Iterator<Item = QuadIds> + '_ {
        DatasetView::reifier_quads_of(&*self.inner, reifier)
    }

    fn annotation_quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        DatasetView::annotation_quads(&*self.inner)
    }

    fn annotations_of_with_graph(
        &self,
        reifier: TermId,
    ) -> impl Iterator<Item = (TermId, TermId, Option<TermId>)> + '_ {
        DatasetView::annotations_of_with_graph(&*self.inner, reifier)
    }

    fn named_graphs(&self) -> impl Iterator<Item = TermId> + '_ {
        DatasetView::named_graphs(&*self.inner)
    }
}

/// The quads `query` reads and the fuel it is charged under a fuel limit of `limit`.
fn reads_under_fuel(dataset: &Arc<RdfDataset>, query: &str, limit: u64) -> (usize, u64) {
    let view = ReadCounting::new(dataset);
    let engine = NativeSparqlEngine::new();
    let prepared = engine.prepare_query(query, None).unwrap();
    let outcome = engine
        .query_prepared_governed_view(
            &view,
            &prepared,
            &[],
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED.with_fuel(limit),
        )
        .unwrap_or_else(|error| panic!("{query}\n{error}"));
    let fuel = outcome.evidence().consumed_in(ResourceDimension::Fuel);
    drop(outcome);
    (view.reads.load(Ordering::Relaxed), fuel)
}

/// A fuel limit stops the walk back from a bound end: under a small limit the walk reads
/// as much of a long chain as of a short one, and charges no more than the whole relation.
#[test]
fn a_fuel_limit_stops_the_walk_from_a_bound_end() {
    let mut reads = Vec::new();
    for length in [1_000, 2_000] {
        let chain = support::local_dataset(
            (0..length).map(|index| (format!("n{index}"), "next", format!("n{}", index + 1))),
        );
        let query = |operand: &str| {
            format!("{PREFIX}SELECT ?s ?x WHERE {{ VALUES ?x {{ ex:n{length} }} {operand} }}")
        };
        let bound = query("?s ex:next+ ?x");
        let whole = query("{ SELECT ?s ?x WHERE { ?s ex:next+ ?x } }");
        let (read, bound_fuel) = reads_under_fuel(&chain, &bound, 10);
        let (_, whole_fuel) = reads_under_fuel(&chain, &whole, 10);
        assert!(
            bound_fuel <= whole_fuel,
            "{length}: {bound_fuel} fuel, {whole_fuel} for the whole relation"
        );
        reads.push(read);
    }
    assert_eq!(
        reads[0], reads[1],
        "quads read under 10 fuel, by chain length"
    );
}

/// Deciding whether to look bound starts up or to read the graphs reads no more of the
/// graphs than the fuel allows: under a small limit it reads as much of large graphs as of
/// small ones.
#[test]
fn choosing_how_to_find_bound_starts_reads_no_more_than_the_fuel_allows() {
    let mut reads = Vec::new();
    for per_graph in [40, 80] {
        let mut builder = RdfDatasetBuilder::new();
        let mut node = |name: &str| builder.intern_iri(&format!("{EX}{name}")).unwrap();
        let [p, tag, t] = ["p", "tag", "t"].map(&mut node);
        let mut quads = Vec::new();
        for graph in 0..50 {
            let g = node(&format!("g{graph}"));
            for index in 0..per_graph {
                let [s, o] = [index, index + 1].map(|end| node(&format!("x{graph}_{end}")));
                quads.push((s, p, o, Some(g)));
            }
            // A start that no selected graph holds.
            quads.push((node(&format!("s{graph}")), tag, t, None));
        }
        for (s, p, o, g) in quads {
            builder.push_quad(s, p, o, g).unwrap();
        }
        let dataset = builder.freeze().unwrap();
        let from: Vec<String> = (0..50).map(|graph| format!("FROM ex:g{graph}")).collect();
        let starts: Vec<String> = (0..50).map(|start| format!("ex:s{start}")).collect();
        let query = |operand: &str| {
            format!(
                "{PREFIX}SELECT * {} WHERE {{ VALUES ?s {{ {} }} {operand} }}",
                from.join(" "),
                starts.join(" ")
            )
        };
        let bound = query("?s ex:p* ?x");
        let whole = query("{ SELECT ?s ?x WHERE { ?s ex:p* ?x } }");
        let (read, bound_fuel) = reads_under_fuel(&dataset, &bound, 100);
        let (_, whole_fuel) = reads_under_fuel(&dataset, &whole, 100);
        assert!(
            bound_fuel <= whole_fuel,
            "{per_graph}: {bound_fuel} fuel, {whole_fuel} for the whole relation"
        );
        reads.push(read);
    }
    assert_eq!(
        reads[0], reads[1],
        "quads read under 100 fuel, by graph size"
    );
}

/// The rows of `query` under a live-byte limit of `limit`, or `None` when the limit stops
/// it.
fn rows_in_bytes(dataset: &Arc<RdfDataset>, query: &str, limit: u64) -> Option<Vec<Vec<String>>> {
    let engine = NativeSparqlEngine::new();
    let prepared = engine.prepare_query(query, None).unwrap();
    let outcome = engine
        .query_prepared_governed_view(
            dataset.as_ref(),
            &prepared,
            &[],
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED.with_max_live_bytes(limit),
        )
        .ok()?;
    Some(rendered(&solutions(outcome.into_complete().ok()?).1))
}

/// A live-byte limit far above every case below.
const ROOM: u64 = 1 << 34;

/// The live bytes a record of bound nodes may add at the peak of a query: a fixed part,
/// and a part for each distinct bound node.
const RECORD_FIXED: u64 = 336;
const RECORD_PER_NODE: u64 = 4;

/// `n` edges of one chain.
fn line(n: usize) -> Arc<RdfDataset> {
    support::local_dataset((0..n).map(|i| (format!("n{i}"), "next", format!("n{}", i + 1))))
}

/// `2 * isqrt(n)` separate edges, whose cross product with itself has `4 * n` rows or
/// nearly so over `2 * isqrt(n)` distinct objects.
fn grid(n: usize) -> Arc<RdfDataset> {
    support::local_dataset((0..2 * n.isqrt()).map(|i| (format!("a{i}"), "next", format!("b{i}"))))
}

/// `n` nodes of a chain that all lead to `end`: the predecessors of `end` close over each
/// other, while only two nodes have a first edge for a forward walk to follow.
fn converging(n: usize) -> Arc<RdfDataset> {
    support::local_dataset(
        (0..n)
            .flat_map(|index| {
                [
                    (format!("n{index}"), "next", format!("n{}", index + 1)),
                    (format!("n{index}"), "ends", "end".to_owned()),
                ]
            })
            .chain([
                ("u".to_owned(), "first", "v".to_owned()),
                ("n0".to_owned(), "first", "n1".to_owned()),
            ]),
    )
}

// The least live-byte limits under which each query below completes on the evaluator
// without bound path ends, for n = 500 and n = 2,000. Live bytes are charged by type
// layout, so these hold on every 64-bit target and differ on a 32-bit one.

/// `?s ex:absent+ ?x` over `line(n)`.
const FORMER_NO_BOUND_END: [u64; 2] = [312_528, 1_234_792];
/// `?s ex:next ?t . ?s ex:absent+ ?x` over `line(n)`: `n` bound starts.
const FORMER_BOUND_START: [u64; 2] = [403_397, 1_579_101];
/// `{ ?s ex:next ?t } { ?y ex:next ?z } ?x ex:absent+ ?z` over `grid(n)`: rows of a cross
/// product over `2 * isqrt(n)` bound objects.
const FORMER_CROSS_PRODUCT: [u64; 2] = [380_605, 1_408_485];
/// `VALUES ?x { ex:end } ?s (ex:first/ex:next{0,1}/ex:ends)+ ?x` over `converging(n)`: one
/// bound object, whose walk back is given up.
const FORMER_WALK_GIVEN_UP: [u64; 2] = [629_738, 2_472_898];

fn select(body: &str) -> String {
    format!("{PREFIX}SELECT * WHERE {{ {body} }}")
}

/// A path that no join binds holds no record: it completes, with its rows, under the least
/// live-byte limit it needed before bound ends were recorded.
#[cfg(target_pointer_width = "64")]
#[test]
fn a_path_with_no_bound_end_completes_within_its_former_live_bytes() {
    for (n, former) in [500_usize, 2_000].into_iter().zip(FORMER_NO_BOUND_END) {
        let data = line(n);
        let query = select("?s ex:absent+ ?x");
        assert_eq!(
            rows_in_bytes(&data, &query, former),
            rows_in_bytes(&data, &query, ROOM),
            "{n}: refused within {former} live bytes"
        );
    }
}

/// A record of bound nodes costs at most [`RECORD_FIXED`] and [`RECORD_PER_NODE`] for each
/// distinct bound node above the former peak of its query: a bound start, a cross product
/// over few bound objects, and a walk back that is given up each complete, with their rows,
/// under the former least limit and that much more. Below the former limit a query that
/// holds a record is still refused.
#[cfg(target_pointer_width = "64")]
#[test]
fn a_record_of_bound_nodes_costs_at_most_its_bound_above_the_former_live_bytes() {
    for (index, n) in [500_usize, 2_000].into_iter().enumerate() {
        let side = 2 * n.isqrt();
        for (data, body, nodes, former) in [
            (
                line(n),
                "?s ex:next ?t . ?s ex:absent+ ?x",
                n,
                FORMER_BOUND_START[index],
            ),
            (
                grid(n),
                "{ ?s ex:next ?t } { ?y ex:next ?z } ?x ex:absent+ ?z",
                side,
                FORMER_CROSS_PRODUCT[index],
            ),
            (
                converging(n),
                "VALUES ?x { ex:end } ?s (ex:first/ex:next{0,1}/ex:ends)+ ?x",
                1,
                FORMER_WALK_GIVEN_UP[index],
            ),
        ] {
            let query = select(body);
            let limit = former + RECORD_FIXED + RECORD_PER_NODE * nodes as u64;
            let expected = rows_in_bytes(&data, &query, ROOM);
            assert!(expected.is_some(), "{n}, {body}: refused with room");
            assert_eq!(
                rows_in_bytes(&data, &query, limit),
                expected,
                "{n}, {body}: refused within {limit} live bytes"
            );
        }
    }
    let query = select("VALUES ?x { ex:end } ?s (ex:first/ex:next{0,1}/ex:ends)+ ?x");
    assert_eq!(
        rows_in_bytes(&converging(500), &query, FORMER_WALK_GIVEN_UP[0] - 1),
        None,
        "completed below the former least limit"
    );
}

/// Under `GRAPH ?g` a path is evaluated once for each graph. The walks back from its bound
/// ends spend one credit for the whole execution, and a path whose ends outnumber the
/// quads of a graph is not walked back in it, so the pattern lookups stay within twice
/// the fuel the query is charged.
#[test]
fn walks_back_in_many_graphs_look_up_within_twice_the_fuel() {
    let (ends, graphs) = (1_000, 400);
    let mut builder = RdfDatasetBuilder::new();
    let mut node = |name: &str| builder.intern_iri(&format!("{EX}{name}")).unwrap();
    let [kind, k, other, p] = ["kind", "k", "other", "p"].map(&mut node);
    let mut quads = Vec::new();
    for index in 0..ends {
        let end = node(&format!("e{index}"));
        quads.push((end, kind, k, None));
        for value in 0..8 {
            quads.push((end, other, node(&format!("v{value}")), None));
        }
    }
    for graph in 0..graphs {
        let [s, o, name] = ["s", "o", "g"].map(|stem| node(&format!("{stem}{graph}")));
        quads.push((s, p, o, Some(name)));
    }
    for (s, p, o, g) in quads {
        builder.push_quad(s, p, o, g).unwrap();
    }
    let dataset = builder.freeze().unwrap();
    for (end, path) in [
        ("?x", "!ex:q"),
        ("?x", "ex:p+"),
        ("?x", "ex:p*"),
        ("?s", "ex:p+"),
        ("?s", "ex:p*"),
    ] {
        let query = format!(
            "{PREFIX}SELECT * WHERE {{ {end} ex:kind ex:k . GRAPH ?g {{ ?s {path} ?x }} }}"
        );
        let view = ReadCounting::new(&dataset);
        let engine = NativeSparqlEngine::new();
        let prepared = engine.prepare_query(&query, None).unwrap();
        let outcome = engine
            .query_prepared_governed_view(
                &view,
                &prepared,
                &[],
                &QueryOptions::EMPTY,
                &QueryGovernors::METERED,
            )
            .unwrap_or_else(|error| panic!("{query}\n{error}"));
        let fuel = outcome.evidence().consumed_in(ResourceDimension::Fuel);
        assert!(outcome.into_complete().is_ok(), "{query}");
        let lookups = view.lookups.load(Ordering::Relaxed) as u64;
        assert!(
            lookups <= 2 * fuel,
            "{end} {path}: {lookups} lookups for {fuel} fuel"
        );
    }
}

/// A triple term at an end of a path is a node like any other: one the dataset holds,
/// one it does not, and one the query computes.
#[test]
fn a_triple_term_at_a_path_end_gives_the_rows_of_the_whole_relation() {
    let mut builder = RdfDatasetBuilder::new();
    let mut node = |name: &str| builder.intern_iri(&format!("{EX}{name}")).unwrap();
    let [a, b, c, p, q] = ["a", "b", "c", "p", "q"].map(&mut node);
    let inner = builder.intern_triple(b, q, c).unwrap();
    let nested = builder.intern_triple(a, p, inner).unwrap();
    for (s, p, o) in [(a, p, inner), (b, p, nested), (c, p, a), (c, q, b)] {
        builder.push_quad(s, p, o, None).unwrap();
    }
    let dataset = builder.freeze().unwrap();
    let held = "<<( ex:b ex:q ex:c )>>";
    let nested = "<<( ex:a ex:p <<( ex:b ex:q ex:c )>> )>>";
    let absent = "<<( ex:c ex:q ex:b )>>";
    let mut nonempty = 0_usize;
    for path in ["ex:p+", "ex:p*", "(ex:p|ex:q)+", "!ex:q", "ex:p/ex:p"] {
        for driver in [
            format!("BIND({held} AS ?x)"),
            format!("BIND({nested} AS ?x)"),
            format!("BIND({nested} AS ?s)"),
            format!("BIND({absent} AS ?s)"),
            "BIND(TRIPLE(ex:b, ex:q, ex:c) AS ?s)".to_owned(),
            format!("?s ex:p ?x0 . BIND({held} AS ?x)"),
        ] {
            let query =
                |operand: &str| format!("{PREFIX}SELECT ?s ?x WHERE {{ {driver} {operand} }}");
            let bound = query(&format!("?s {path} ?x"));
            let whole = query(&format!("{{ SELECT ?s ?x WHERE {{ ?s {path} ?x }} }}"));
            let found = rows(&dataset, &bound);
            nonempty += usize::from(!found.is_empty());
            assert_eq!(found, rows(&dataset, &whole), "{bound}");
        }
    }
    assert!(nonempty >= 10, "only {nonempty} cases found rows");
}

/// A path without repetition keeps the order of its derivations under every operator
/// that binds an end, over random data: an alternative that holds a negated set stays one
/// path of the algebra, so both forms derive the rows the same way.
#[test]
fn random_paths_without_repetition_keep_their_derivation_order() {
    let mut state = SplitMix64::new(0x5eed_0f0d_e75e);
    let mut nonempty = 0_usize;
    for case in 0..60 {
        let nodes = 3 + state.below_usize(4);
        let mut builder = RdfDatasetBuilder::new();
        // Intern the nodes in a random order, so ids do not follow their names.
        let mut names: Vec<usize> = (0..nodes).collect();
        for index in (1..names.len()).rev() {
            names.swap(index, state.below_usize(index + 1));
        }
        for name in &names {
            builder.intern_iri(&format!("{EX}n{name}")).unwrap();
        }
        let graph = builder.intern_iri(&format!("{EX}g")).unwrap();
        for _ in 0..5 + state.below_usize(12) {
            let [s, p, o] = [
                format!("n{}", state.below_usize(nodes)),
                format!("p{}", state.below(3)),
                format!("n{}", state.below_usize(nodes)),
            ]
            .map(|name| builder.intern_iri(&format!("{EX}{name}")).unwrap());
            let g = (state.below(4) == 0).then_some(graph);
            builder.push_quad(s, p, o, g).unwrap();
        }
        if case % 2 == 0 {
            // Enough quads for a walk back from several ends to complete.
            let other = builder.intern_iri(&format!("{EX}other")).unwrap();
            for index in 0..300 {
                let node = builder.intern_iri(&format!("{EX}u{index}")).unwrap();
                builder.push_quad(node, other, other, None).unwrap();
            }
        }
        let dataset = builder.freeze().unwrap();
        let mut arm = || match state.below(5) {
            0 => format!("ex:p{}", state.below(3)),
            1 => format!("^ex:p{}", state.below(3)),
            2 => format!("!(ex:p{}|ex:other)", state.below(3)),
            3 => format!("!(ex:p{}|^ex:p{})", state.below(3), state.below(3)),
            _ => format!("!(^ex:p{})", state.below(3)),
        };
        let path = format!("({}|!(ex:p2|ex:other)|{})", arm(), arm());
        let mut table = |columns: usize| {
            let rows: Vec<String> = (0..=state.below_usize(5))
                .map(|_| {
                    let cells: Vec<String> = (0..columns)
                        .map(|_| format!("ex:n{}", state.below_usize(nodes)))
                        .collect();
                    format!("({})", cells.join(" "))
                })
                .collect();
            rows.join(" ")
        };
        let both = format!("VALUES (?s ?x) {{ {} }}", table(2));
        let starts = format!("VALUES (?s) {{ {} }}", table(1));
        let ends = format!("VALUES (?x) {{ {} }}", table(1));
        let bound = format!("?s {path} ?x .");
        let whole = format!("{{ SELECT ?s ?x WHERE {{ ?s {path} ?x }} }}");
        for shape in [
            format!("PATH {both}"),
            format!("PATH {ends}"),
            format!("{both} PATH"),
            format!("{ends} PATH"),
            format!("{starts} PATH"),
            format!("{ends} {{ PATH {starts} }}"),
            format!("{ends} OPTIONAL {{ PATH }}"),
            format!("{ends} GRAPH ?g {{ PATH }}"),
            format!("{both} LATERAL {{ PATH }}"),
        ] {
            for tail in ["", " LIMIT 1", " OFFSET 1 LIMIT 2"] {
                let query = |operand: &str| {
                    format!(
                        "{PREFIX}SELECT ?s ?x WHERE {{ {} }}{tail}",
                        shape.replace("PATH", operand)
                    )
                };
                let expected = rows(&dataset, &query(&whole));
                nonempty += usize::from(!expected.is_empty());
                assert_eq!(
                    rows(&dataset, &query(&bound)),
                    expected,
                    "case {case}: {}",
                    query(&bound)
                );
            }
        }
    }
    assert!(nonempty > 300, "only {nonempty} queries had an answer");
}

#[test]
fn a_spent_budget_still_returns_a_part_of_the_answer() {
    let dataset = part_trees(2_000);
    for body in [
        "?s ex:tag \"TAG-1999\" . ?s ex:partOf+ ?x",
        "?x ex:tag \"TAG-1000\" . ?s ex:partOf+ ?x",
        "?x ex:tag ?t . ?s ex:partOf+ ?x",
    ] {
        let query = format!("{PREFIX}SELECT ?s ?x WHERE {{ {body} }}");
        let complete = rows(&dataset, &query);
        for budget in [1, 5, 9, 14, 100, 2_100] {
            let outcome = NativeSparqlEngine::new()
                .query_governed(
                    &dataset,
                    request(&query),
                    &QueryOptions::EMPTY,
                    &QueryGovernors::METERED.with_fuel(budget),
                )
                .unwrap();
            let exhausted = match outcome.into_complete() {
                Ok(result) => {
                    assert_eq!(rendered(&solutions(result).1), complete, "{body}: {budget}");
                    continue;
                }
                Err(exhausted) => exhausted,
            };
            if let PartialAnswers::Certain(certain) = exhausted.partial {
                // Each row takes one occurrence: a part holds no row more often.
                let mut left = complete.clone();
                for row in rendered(&solutions(certain.into_result()).1) {
                    let found = left.iter().position(|other| *other == row);
                    let found = found.unwrap_or_else(|| panic!("{body}: {budget}: {row:?}"));
                    left.swap_remove(found);
                }
            }
        }
    }
}
