// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Triple patterns beside a property path with one fixed end are looked up at the nodes
//! the path reaches, unless they are the more selective side.
//!
//! The parser joins the paths of a block after its triple patterns, so the patterns stand
//! first in every query here. The reference form keeps both operands below a projection:
//! neither sees the other's bindings, and the reference joins two complete relations.

mod support;

use std::sync::Arc;

use purrdf_core::{
    RdfDataset, RdfDatasetBuilder, RdfLiteral, ResourceDimension, SparqlEngine, SparqlRequest,
    TermId, TermValue,
};
use purrdf_sparql_eval::{
    EvalOptions, NativeSparqlEngine, PartialAnswers, QueryGovernors, QueryOptions,
};
use purrdf_testkit::rng::SplitMix64;
use support::{EX, part_trees, render_cell, result_size, solutions};

const PREFIX: &str = "PREFIX ex: <http://example.org/>\n";

fn request(query: &str) -> SparqlRequest<'_> {
    SparqlRequest {
        query,
        base_iri: None,
        substitutions: &[],
    }
}

/// The rows of a result as a sorted multiset, each cell rendered.
fn sorted(result: impl support::ResultView) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = solutions(result)
        .1
        .iter()
        .map(|row| row.iter().map(|cell| render_cell(cell.as_ref())).collect())
        .collect();
    rows.sort();
    rows
}

fn rows(dataset: &Arc<RdfDataset>, query: &str) -> Vec<Vec<String>> {
    let result = NativeSparqlEngine::new()
        .query(dataset, request(query))
        .unwrap_or_else(|error| panic!("{query}\n{error}"));
    sorted(result)
}

/// The fuel `query` consumes, and the size of its result.
fn fuel(dataset: &Arc<RdfDataset>, query: &str) -> (u64, usize) {
    fuel_with(dataset, query, &[])
}

/// [`fuel`] with variables bound before the evaluation.
fn fuel_with(
    dataset: &Arc<RdfDataset>,
    query: &str,
    substitutions: &[(String, TermValue)],
) -> (u64, usize) {
    let outcome = NativeSparqlEngine::new()
        .query_governed(
            dataset,
            SparqlRequest {
                substitutions,
                ..request(query)
            },
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED,
        )
        .unwrap_or_else(|error| panic!("{query}\n{error}"));
    let fuel = outcome.evidence().consumed_in(ResourceDimension::Fuel);
    let result = outcome.into_complete().expect("a metered query completes");
    (fuel, result_size(&result))
}

#[test]
fn the_work_beside_a_fixed_end_does_not_grow_with_the_dataset() {
    let small = part_trees(2_000);
    let large = part_trees(4_000);
    for (query, expected) in [
        // From a fixed start and from a fixed end, through each kind of repetition.
        ("SELECT * { ex:part1999 ex:partOf+ ?x . ?x ex:tag ?t }", 3),
        ("SELECT * { ex:part1999 ex:partOf* ?x . ?x ex:tag ?t }", 4),
        ("SELECT * { ex:part1999 ex:partOf? ?x . ?x ex:tag ?t }", 2),
        (
            "SELECT * { ex:part1999 ex:partOf{2,3} ?x . ?x ex:tag ?t }",
            2,
        ),
        ("SELECT * { ?x ex:partOf+ ex:part1019 . ?x ex:tag ?t }", 10),
        ("SELECT * { ?x ex:tag ?t . ex:part1999 ex:partOf+ ?x }", 3),
        // The shared variable as an object, and several patterns behind it.
        (
            "SELECT * { ex:part1999 ex:partOf+ ?x . ?y ex:partOf ?x }",
            29,
        ),
        (
            "SELECT * { ex:part1999 ex:partOf+ ?x . ?x ex:partOf ?y . ?y ex:tag ?t }",
            2,
        ),
        // A pattern apart from the path does not hide what the others read.
        (
            "SELECT * { ex:part1999 ex:partOf+ ?x . ex:part1999 ex:tag ?u . ?x ex:tag ?t }",
            3,
        ),
        // Two paths, each with a fixed end.
        (
            "SELECT * { ex:part1999 ex:partOf+ ?x . ex:part1998 ex:partOf+ ?x . ?x ex:tag ?t }",
            3,
        ),
        // No node at the other end.
        ("SELECT * { ex:part1000 ex:partOf+ ?x . ?x ex:tag ?t }", 0),
        ("SELECT * { ex:absent ex:partOf+ ?x . ?x ex:tag ?t }", 0),
        // Forms that stop early, fold or reorder the rows.
        ("ASK { ex:part1999 ex:partOf+ ?x . ?x ex:tag ?t }", 1),
        (
            "SELECT * { ex:part1999 ex:partOf+ ?x . ?x ex:tag ?t } LIMIT 2",
            2,
        ),
        (
            "SELECT DISTINCT ?t { ex:part1999 ex:partOf+ ?x . ?x ex:tag ?t }",
            3,
        ),
        (
            "SELECT * { ex:part1999 ex:partOf+ ?x . ?x ex:tag ?t } ORDER BY ?t",
            3,
        ),
        (
            "SELECT (COUNT(*) AS ?n) { ex:part1999 ex:partOf+ ?x . ?x ex:tag ?t }",
            1,
        ),
        (
            "SELECT * { ex:part1999 ex:partOf+ ?x . ?x ex:tag ?t FILTER(STRLEN(?t) > 7) }",
            3,
        ),
        // Below other operators.
        (
            "SELECT * { { ex:part1999 ex:partOf+ ?x . ?x ex:tag ?t } UNION { ?x ex:absent ?t } }",
            3,
        ),
        (
            "SELECT * { BIND(1 AS ?one) OPTIONAL { ex:part1999 ex:partOf+ ?x . ?x ex:tag ?t } }",
            3,
        ),
        (
            "SELECT * { BIND(1 AS ?one) FILTER EXISTS { ex:part1999 ex:partOf+ ?x . ?x ex:tag ?t } }",
            1,
        ),
        // One start for each outer row, written into the path.
        (
            "SELECT * { VALUES ?s { ex:part1999 ex:part1019 } LATERAL { ?s ex:partOf+ ?x . ?x ex:tag ?t } }",
            5,
        ),
    ] {
        let query = format!("{PREFIX}{query}");
        let (before, count) = fuel(&small, &query);
        let (after, again) = fuel(&large, &query);
        assert_eq!((count, again), (expected, expected), "{query}");
        assert_eq!(before, after, "{query}: twice the data, the same work");
        assert!(after < 200, "{query}: {after} fuel");
    }
}

#[test]
fn a_selective_pattern_stays_in_front_of_a_path_that_reaches_many_nodes() {
    let dataset = part_trees(2_000);
    // The root of a tree has 999 parts below it, and one of them has the tag.
    for (patterns, expected) in [
        ("?x ex:tag \"TAG-1999\"", 1),
        // The pattern at the shared variable is broad, the one that leads to it is not.
        ("?y ex:tag \"TAG-1999\" . ?y ex:partOf ?x", 1),
        ("?x ex:tag \"TAG-ABSENT\"", 0),
    ] {
        let path = "?x ex:partOf+ ex:part1000";
        let (written, rows) = fuel(
            &dataset,
            &format!("{PREFIX}SELECT * {{ {patterns} . {path} }}"),
        );
        let (reference, same) = fuel(
            &dataset,
            &format!(
                "{PREFIX}SELECT * {{ {{ SELECT * {{ {patterns} }} }} {{ SELECT * {{ {path} }} }} }}"
            ),
        );
        assert_eq!((rows, same), (expected, expected), "{patterns}");
        assert!(
            written <= reference,
            "{patterns}: {written} fuel, {reference} for the operands on their own"
        );
    }
}

#[test]
fn a_table_that_fixes_the_end_leaves_the_walk_to_the_starts_the_patterns_bind() {
    let dataset = part_trees(2_000);
    // One part has the tag and three edges lead from it to the root, while 999 parts lead
    // to the root.
    let query = format!(
        "{PREFIX}SELECT * {{ VALUES ?x {{ ex:part1000 }} \
         LATERAL {{ ?s ex:tag \"TAG-1999\" . ?s ex:partOf+ ?x }} }}"
    );
    let (used, count) = fuel(&dataset, &query);
    assert_eq!(count, 1);
    assert!(used < 200, "{used} fuel");
}

/// `this`, bound to a node before the evaluation, as a SHACL constraint binds it.
fn this(node: &str) -> [(String, TermValue); 1] {
    [("this".to_owned(), TermValue::Iri(format!("{EX}{node}")))]
}

#[test]
fn a_prebound_end_is_a_fixed_end() {
    let small = part_trees(2_000);
    let large = part_trees(4_000);
    for (node, body, expected) in [
        ("part1999", "$this ex:partOf+ ?x . ?x ex:tag ?t", 3),
        ("part1019", "?x ex:partOf+ $this . ?x ex:tag ?t", 10),
        // The patterns hold the pre-bound variable as well, or only it.
        (
            "part1999",
            "$this ex:tag ?own . $this ex:partOf+ ?x . ?x ex:tag ?t",
            3,
        ),
        (
            "part1999",
            "$this ex:partOf+ ?x . ?x ex:tag ?t FILTER(STRLEN(?t) > 7)",
            3,
        ),
        (
            "part1999",
            "$this ex:tag ?own FILTER EXISTS { $this ex:partOf+ ?x . ?x ex:tag ?t }",
            1,
        ),
        (
            "part1999",
            "$this ex:tag ?own FILTER NOT EXISTS { $this ex:tag ?again . $this ex:partOf+ ?x . ?x ex:tag ?t }",
            0,
        ),
        (
            "part1999",
            "$this ex:tag ?own OPTIONAL { $this ex:partOf+ ?x . ?x ex:tag ?t }",
            3,
        ),
    ] {
        let query = format!("{PREFIX}SELECT * {{ {body} }}");
        let (before, count) = fuel_with(&small, &query, &this(node));
        let (after, again) = fuel_with(&large, &query, &this(node));
        assert_eq!((count, again), (expected, expected), "{body}");
        assert_eq!(before, after, "{body}: twice the data, the same work");
        assert!(after < 200, "{body}: {after} fuel");
    }
}

#[test]
fn a_table_beside_the_patterns_keeps_its_effect() {
    let dataset = part_trees(2_000);
    let block = "{ ?x ex:tag ?t VALUES ?k { TABLE } }";
    let path = "{ ex:part1999 ex:partOf+ ?x VALUES ?k { 1 } }";
    for (block, path, expected) in [
        // The same term, another term, and a column the table beside the path lacks.
        (block.replace("TABLE", "1"), path.to_owned(), 3),
        (block.replace("TABLE", "2"), path.to_owned(), 0),
        (
            block.replace("TABLE", "1").replace("?k", "?other"),
            path.to_owned(),
            3,
        ),
        // Projections that hide the columns of both tables, of one, or of the patterns.
        (
            "{ SELECT ?x ?t { ?x ex:tag ?t VALUES ?k { 2 } } }".to_owned(),
            "{ SELECT ?x { ex:part1999 ex:partOf+ ?x VALUES ?k { 1 } } }".to_owned(),
            3,
        ),
        (
            "{ SELECT ?x ?k { ?x ex:tag ?t VALUES ?k { 1 } } }".to_owned(),
            "{ SELECT ?x { ex:part1999 ex:partOf+ ?x VALUES ?k { 1 } } }".to_owned(),
            3,
        ),
        (
            "{ SELECT ?x { ?x ex:tag ?k VALUES ?k { \"TAG-1000\" } } }".to_owned(),
            "{ SELECT ?x { ex:part1999 ex:partOf+ ?x VALUES ?k { 1 } } }".to_owned(),
            1,
        ),
        // The projection hides the shared variable: every tag joins every row.
        (
            "{ SELECT ?t { ?x ex:tag ?t VALUES ?k { 1 } } }".to_owned(),
            path.to_owned(),
            6_000,
        ),
        (
            "{ ?x ex:tag ?t }".to_owned(),
            "{ SELECT ?k { ex:part1999 ex:partOf+ ?x VALUES ?k { 1 } } }".to_owned(),
            6_000,
        ),
    ] {
        let query = format!("{PREFIX}SELECT * {{ {block} {path} }}");
        let reference = format!(
            "{PREFIX}SELECT * {{ {{ SELECT * {{ {{ SELECT * {block} }} }} }} \
             {{ SELECT * {{ {{ SELECT * {path} }} }} }} }}"
        );
        let found = rows(&dataset, &query);
        assert_eq!(found.len(), expected, "{query}");
        assert_eq!(found, rows(&dataset, &reference), "{query}");
    }
}

/// Up to six nodes with tags and random edges in the default graph and one named graph.
fn random_dataset(state: &mut SplitMix64) -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    let count = 3 + state.below_usize(4);
    let nodes: Vec<TermId> = (0..count)
        .map(|index| builder.intern_iri(&format!("{EX}n{index}")).unwrap())
        .collect();
    let predicates: Vec<TermId> = (0..3)
        .map(|index| builder.intern_iri(&format!("{EX}p{index}")).unwrap())
        .collect();
    let graph = builder.intern_iri(&format!("{EX}g")).unwrap();
    let tag = builder.intern_iri(&format!("{EX}tag")).unwrap();
    for (index, &node) in nodes.iter().enumerate() {
        let value = builder
            .intern_literal(RdfLiteral::simple(format!("t{}", index % 3)))
            .unwrap();
        for graph in [None, Some(graph)] {
            builder.push_quad(node, tag, value, graph).unwrap();
        }
    }
    for _ in 0..4 + state.below_usize(12) {
        let s = nodes[state.below_usize(count)];
        let p = predicates[state.below_usize(3)];
        let o = nodes[state.below_usize(count)];
        let g = [None, None, Some(graph)][state.below_usize(3)];
        builder.push_quad(s, p, o, g).unwrap();
    }
    builder.freeze().expect("the random dataset freezes")
}

/// Paths the parser keeps as paths. The last three have no repetition at their root and
/// can give a node several times.
const PATHS: [&str; 9] = [
    "ex:p0+",
    "ex:p1*",
    "ex:p0?",
    "(ex:p0|ex:p1)+",
    "(ex:p0/ex:p1)*",
    "^ex:p2+",
    "!(ex:p0|ex:tag)",
    "ex:p0/ex:p1*",
    "ex:p0+|ex:p1",
];

/// Patterns that hold `?x`, as subject, object, predicate or twice, alone or in company.
const PATTERNS: [&str; 10] = [
    "?x ex:tag ?t",
    "?x ex:tag \"t1\"",
    "?y ex:p0 ?x",
    "?x ex:p1 ?x",
    "?x ?p ?y",
    "?y ?x ?t",
    "?x ex:p0 ?y . ?y ex:tag ?t",
    "?x ex:tag ?t . ?y ex:tag ?t . ?y ex:p1 ?z",
    "?x ex:tag ?t . ex:n0 ex:p0 ?z",
    "?x ex:p0 _:b . _:b ex:tag ?t",
];

#[test]
fn random_paths_give_the_rows_of_two_separate_operands() {
    let mut state = SplitMix64::new(0x00f1_4ed0_e9d5_a7b3);
    let sequential = NativeSparqlEngine::new().with_eval_options(EvalOptions {
        force_sequential: true,
        ..EvalOptions::default()
    });
    let mut nonempty = 0_usize;
    for case in 0..300 {
        let dataset = random_dataset(&mut state);
        let node = ["ex:n0", "ex:n1", "ex:n2", "ex:absent"][state.below_usize(4)];
        for path in PATHS {
            let path = if state.below(2) == 0 {
                format!("{node} {path} ?x")
            } else {
                format!("?x {path} {node}")
            };
            let patterns = PATTERNS[state.below_usize(PATTERNS.len())];
            let (open, close) = [("", ""), ("GRAPH ex:g {", "}")][state.below_usize(2)];
            let text = |body: &str| {
                format!("{PREFIX}SELECT ?x ?y ?z ?t ?p WHERE {{ {open} {body} {close} }}")
            };
            let query = text(&format!("{path} . {patterns}"));
            let reference = text(&format!(
                "{{ SELECT * {{ {patterns} }} }} {{ SELECT * {{ {path} }} }}"
            ));
            let expected = rows(&dataset, &reference);
            assert_eq!(rows(&dataset, &query), expected, "case {case}: {query}");
            let forced = sequential.query(&dataset, request(&query)).unwrap();
            assert_eq!(sorted(forced), expected, "case {case}, sequential: {query}");
            nonempty += usize::from(!expected.is_empty());

            // The same node, bound before the evaluation, beside a pattern of its own.
            let own = ["", " . $this ex:p1 ?z"][case % 2];
            let prebound = query.replace(&path, &format!("{}{own}", path.replace(node, "$this")));
            let written = query.replace(&path, &format!("{path}{}", own.replace("$this", node)));
            let result = NativeSparqlEngine::new()
                .query(
                    &dataset,
                    SparqlRequest {
                        substitutions: &this(&node["ex:".len()..]),
                        ..request(&prebound)
                    },
                )
                .unwrap();
            assert_eq!(
                sorted(result),
                rows(&dataset, &written),
                "case {case}: {prebound}"
            );

            // A part of the rows holds none that the whole lacks, and none more often.
            let limited = rows(&dataset, &format!("{query} LIMIT 2"));
            assert_eq!(
                limited.len(),
                expected.len().min(2),
                "case {case}: {query} LIMIT 2"
            );
            let mut left = expected;
            for row in limited {
                let found = left.iter().position(|other| *other == row);
                left.swap_remove(found.unwrap_or_else(|| panic!("case {case}: {query}: {row:?}")));
            }
        }
    }
    assert!(nonempty > 600, "only {nonempty} cases had an answer");
}

#[test]
fn every_execution_route_looks_the_patterns_up_at_the_nodes() {
    let dataset = part_trees(2_000);
    let engine = NativeSparqlEngine::new();
    let query = format!("{PREFIX}SELECT ?x ?t {{ ex:part1999 ex:partOf+ ?x . ?x ex:tag ?t }}");
    let expected = rows(&dataset, &query);
    assert_eq!(expected.len(), 3);
    let prepared = engine.prepare_query(&query, None).unwrap();
    let result = engine
        .query_prepared(&dataset, &prepared, &[], &QueryOptions::EMPTY)
        .unwrap();
    assert_eq!(sorted(result), expected);

    let mut cursor = engine
        .open_select_cursor_governed_view(
            dataset.as_ref(),
            &prepared,
            &[],
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED,
        )
        .unwrap();
    let mut delivered = 0;
    while cursor.next_row().unwrap().is_some() {
        delivered += 1;
    }
    assert_eq!(delivered, expected.len());
    let used = cursor
        .governor_evidence()
        .unwrap()
        .consumed_in(ResourceDimension::Fuel);
    assert!(used < 200, "cursor: {used} fuel");
}

#[test]
fn a_live_byte_limit_keeps_the_operand_order() {
    let dataset = part_trees(2_000);
    let query = format!("{PREFIX}SELECT * {{ ex:part1999 ex:partOf+ ?x . ?x ex:tag ?t }}");
    let outcome = NativeSparqlEngine::new()
        .query_governed(
            &dataset,
            request(&query),
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED.with_max_live_bytes(1 << 34),
        )
        .unwrap();
    let used = outcome.evidence().consumed_in(ResourceDimension::Fuel);
    assert!(
        used >= 2_000,
        "{used} fuel: the patterns read every tag, and the nodes are not held beside them"
    );
    assert_eq!(
        sorted(outcome.into_complete().unwrap()),
        rows(&dataset, &query)
    );
}

#[test]
fn a_spent_budget_returns_only_rows_of_the_answer() {
    let dataset = part_trees(2_000);
    let query = format!("{PREFIX}SELECT * {{ ?x ex:partOf+ ex:part1019 . ?x ex:tag ?t }}");
    let complete = rows(&dataset, &query);
    assert_eq!(complete.len(), 10);
    let mut spent = 0;
    for budget in 1..60 {
        let outcome = NativeSparqlEngine::new()
            .query_governed(
                &dataset,
                request(&query),
                &QueryOptions::EMPTY,
                &QueryGovernors::METERED.with_fuel(budget),
            )
            .unwrap();
        match outcome.into_complete() {
            Ok(result) => assert_eq!(sorted(result), complete, "{budget}"),
            Err(exhausted) => {
                spent += 1;
                if let PartialAnswers::Certain(certain) = exhausted.partial {
                    let mut left = complete.clone();
                    for row in sorted(certain.into_result()) {
                        let found = left.iter().position(|other| *other == row);
                        left.swap_remove(found.unwrap_or_else(|| panic!("{budget}: {row:?}")));
                    }
                }
            }
        }
    }
    assert!(spent > 0, "no budget was spent");
}

#[test]
fn a_path_variable_that_only_a_quoted_pattern_holds_joins_like_the_reference() {
    // The path variable `?x` appears only inside a triple term pattern. The path does not
    // drive that pattern, so the answer must equal the reference form, which joins two
    // complete relations.
    let mut builder = RdfDatasetBuilder::new();
    let iri = |builder: &mut RdfDatasetBuilder, name: &str| {
        builder.intern_iri(&format!("{EX}{name}")).unwrap()
    };
    let (part_of, tag, about) = (
        iri(&mut builder, "partOf"),
        iri(&mut builder, "tag"),
        iri(&mut builder, "about"),
    );
    let parts: Vec<_> = (1..=3)
        .map(|index| iri(&mut builder, &format!("n{index}")))
        .collect();
    let recs: Vec<_> = (1..=3)
        .map(|index| iri(&mut builder, &format!("rec{index}")))
        .collect();
    let words: Vec<_> = ["A", "B", "C"]
        .iter()
        .map(|word| {
            builder
                .intern_literal(RdfLiteral::simple((*word).to_owned()))
                .unwrap()
        })
        .collect();
    builder
        .push_quad(parts[0], part_of, parts[1], None)
        .unwrap();
    builder
        .push_quad(parts[1], part_of, parts[2], None)
        .unwrap();
    builder.push_quad(parts[1], tag, words[0], None).unwrap();
    builder.push_quad(parts[2], tag, words[1], None).unwrap();
    builder.push_quad(parts[0], tag, words[2], None).unwrap();
    for (rec, (node, word)) in recs.iter().zip([
        (parts[1], words[0]),
        (parts[2], words[1]),
        (parts[0], words[2]),
    ]) {
        let quoted = builder.intern_triple(node, tag, word).unwrap();
        builder.push_quad(*rec, about, quoted, None).unwrap();
    }
    let dataset = builder.freeze().expect("freeze the quoted fixture");
    let bound = format!(
        "{PREFIX}SELECT ?rec ?x ?t {{ ex:n1 ex:partOf+ ?x . ?rec ex:about <<( ?x ex:tag ?t )>> }}"
    );
    let reference = format!(
        "{PREFIX}SELECT ?rec ?x ?t {{ {{ SELECT ?x {{ ex:n1 ex:partOf+ ?x }} }} ?rec ex:about <<( ?x ex:tag ?t )>> }}"
    );
    let found = rows(&dataset, &bound);
    assert_eq!(found, rows(&dataset, &reference), "{bound}");
    assert_eq!(found.len(), 2, "{bound}: n2 and n3 are reached and quoted");
}
