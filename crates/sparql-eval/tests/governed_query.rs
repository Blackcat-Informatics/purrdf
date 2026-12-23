// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Public-surface tests for governed SPARQL execution.
//!
//! Every test here drives the **public** API only — `NativeSparqlEngine::query_governed`,
//! `query_prepared_governed_view`, `query_governed_fallible_view`, and the outcome types
//! they return. That restriction is the point: a governor whose typed outcome is only
//! reachable from inside the crate governs nothing a consumer can act on, so these tests
//! are written from exactly the vantage a consumer has.

mod support;

use support::statement_claims::{
    QUERIES as STATEMENT_RANGE_QUERIES, candidate_quads, dataset as statement_claims,
};
use support::{PollCountdown, fan_out, row_count};

use std::sync::Arc;
use std::time::Duration;

use purrdf_core::{
    BlankScope, GovernorEvidence, InMemoryPageProvider, PagedDataset, PagedQueryLimits, RdfDataset,
    RdfDatasetBuilder, RdfLiteral, ResourceDimension, SparqlRequest, SparqlResult, StopCause,
    TrippedGovernor,
};
use purrdf_sparql_eval::{
    CHARGE_SCHEDULE, CancellationFlag, ChargePoint, GOVERNOR_PROFILE_DIGEST, GOVERNOR_PROFILE_ID,
    GOVERNOR_PROFILE_VERSION, GovernedFallibleOutcome, GovernedOutcome, HttpExchangeRequest,
    HttpFailure, HttpOutcome, HttpRemoteQuerySource, HttpResponse, HttpStatus, NativeSparqlEngine,
    NodeCharges, PartialAnswers, QueryExplanation, QueryGovernors, QueryOptions, STOP_POLL_FUEL,
    StopSignal, WallDeadline, resolve_precedence,
};
use purrdf_testkit::prop::prelude::*;

/// The number of `ex:p` edges in the fixture dataset.
const EDGES: usize = 8;

/// `EDGES` subjects, each with one `ex:p` edge — a query over it returns exactly `EDGES`
/// rows, which is what makes the inclusive cap boundary observable to the row.
fn fixture() -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    let p = builder.intern_iri("http://example.org/p").unwrap();
    for index in 0..EDGES {
        let s = builder
            .intern_iri(&format!("http://example.org/s{index}"))
            .unwrap();
        let o = builder
            .intern_iri(&format!("http://example.org/o{index}"))
            .unwrap();
        builder.push_quad(s, p, o, None).unwrap();
    }
    builder.freeze().expect("freeze fixture")
}

fn blank_fixture() -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    let p = builder.intern_iri("http://example.org/p").unwrap();
    for index in 0..EDGES {
        let s = builder
            .intern_blank(&format!("b{index}"), BlankScope::DEFAULT)
            .unwrap();
        let o = builder
            .intern_iri(&format!("http://example.org/o{index}"))
            .unwrap();
        builder.push_quad(s, p, o, None).unwrap();
    }
    builder.freeze().expect("freeze blank fixture")
}

fn request(query: &str) -> SparqlRequest<'_> {
    SparqlRequest {
        query,
        base_iri: None,
        substitutions: &[],
    }
}

/// Prepared SELECT prices simultaneous owners and returns a typed empty bound on refusal.
#[test]
fn prepared_live_bytes_settle_at_the_inclusive_boundary() {
    let dataset = fixture();
    let engine = NativeSparqlEngine::new();
    let query = "SELECT ?s { ?s <http://example.org/p> ?o } ORDER BY DESC(?s)";
    let prepared = engine.prepare_query(query, None).expect("prepared SELECT");
    let run = |governors: &QueryGovernors| {
        engine
            .query_prepared_governed_view(
                dataset.as_ref(),
                &prepared,
                &[],
                &QueryOptions::EMPTY,
                governors,
            )
            .expect("governed SELECT has a typed outcome")
    };
    let dimension = ResourceDimension::LiveBytes;
    let generous = QueryGovernors::METERED.with_max_live_bytes(1_000_000);
    // The first execution of a prepared query populates its lazily built
    // state, so the steady-state peak is measured on the second run.
    let _ = run(&generous);
    let GovernedOutcome::Complete {
        result, evidence, ..
    } = run(&generous)
    else {
        panic!("a generous ceiling admits the query");
    };
    assert_eq!(row_count(&result), EDGES);
    let peak = evidence.consumed_in(dimension);
    assert!(peak > 0);
    let GovernedOutcome::Complete { evidence, .. } =
        run(&QueryGovernors::METERED.with_max_live_bytes(peak))
    else {
        panic!("an inclusive ceiling admits the measured peak");
    };
    assert_eq!(evidence.consumed_in(dimension), peak);
    let GovernedOutcome::BudgetExhausted(exhausted) =
        run(&QueryGovernors::METERED.with_max_live_bytes(peak - 1))
    else {
        panic!("one byte below the peak refuses growth");
    };
    assert!(matches!(
        exhausted.tripped,
        TrippedGovernor::Budget { dimension: ResourceDimension::LiveBytes, limit, consumed }
            if limit == peak - 1 && consumed <= limit
    ));
    assert!(matches!(exhausted.partial, PartialAnswers::Unknown(_)));
    let GovernedOutcome::Complete { evidence, .. } = run(&QueryGovernors::METERED) else {
        panic!("metering alone completes");
    };
    assert_eq!(evidence.consumed_in(dimension), 0);
}

/// Startup below the account floor preserves the cursor schema and stop precedence.
#[test]
fn prepared_cursor_live_bytes_refusal_preserves_header_and_stop_precedence() {
    let dataset = fixture();
    let engine = NativeSparqlEngine::new();
    let prepared = engine
        .prepare_query(
            "SELECT ?s { ?s <http://example.org/p> ?o } ORDER BY ?s",
            None,
        )
        .expect("prepared SELECT");
    let check = |governors: &QueryGovernors, expected| {
        let mut cursor = engine
            .open_select_cursor_governed_view(
                dataset.as_ref(),
                &prepared,
                &[],
                &QueryOptions::EMPTY,
                governors,
            )
            .expect("refused cursor retains a settlement");
        assert_eq!(cursor.schema().len(), 1);
        assert!(cursor.next_row().expect("typed refusal").is_none());
        let settlement = cursor.settle().expect("settled refusal");
        assert!(matches!(
            settlement.completion,
            purrdf_sparql_eval::eval::SelectCompletion::Truncated { tripped, .. } if tripped == expected
        ));
        assert_eq!(settlement.delivered, 0);
    };
    let ceiling = QueryGovernors::UNBOUNDED.with_max_live_bytes(0);
    check(
        &ceiling,
        TrippedGovernor::Budget {
            dimension: ResourceDimension::LiveBytes,
            limit: 0,
            consumed: 0,
        },
    );
    let refused = engine
        .query_prepared_governed_fallible_view(
            dataset.as_ref(),
            &prepared,
            &[],
            &QueryOptions::EMPTY,
            &ceiling,
        )
        .expect("the healthy view returns its live-byte settlement");
    assert!(matches!(
        refused,
        GovernedFallibleOutcome::Incomplete {
            tripped: TrippedGovernor::Budget {
                dimension: ResourceDimension::LiveBytes,
                limit: 0,
                consumed: 0,
            },
            partial: PartialAnswers::Unknown(_),
            ..
        }
    ));
    let complete = engine
        .query_prepared_governed_fallible_view(
            dataset.as_ref(),
            &prepared,
            &[],
            &QueryOptions::EMPTY,
            &QueryGovernors::UNBOUNDED.with_max_live_bytes(1_000_000),
        )
        .unwrap()
        .into_complete()
        .unwrap();
    assert_eq!(row_count(&complete.result), EDGES);
    assert!(complete.evidence.governors.is_complete());
    let stop = Arc::new(CancellationFlag::new());
    stop.cancel();
    check(
        &ceiling.with_stop_signal(stop),
        TrippedGovernor::Stopped {
            cause: StopCause::Cancelled,
        },
    );
}

/// Governed query text uses the same live workspace as a prepared SELECT.
#[test]
fn query_text_admits_live_byte_ceiling_for_select() {
    let dataset = fixture();
    let engine = NativeSparqlEngine::new();
    let query = "SELECT ?s { ?s <http://example.org/p> ?o } ORDER BY ?s LIMIT 2 OFFSET 1";
    let governors = QueryGovernors::UNBOUNDED.with_max_live_bytes(1_000_000);
    let result = engine
        .query_governed(&dataset, request(query), &QueryOptions::EMPTY, &governors)
        .expect("SELECT admits a live-byte ceiling");
    let GovernedOutcome::Complete {
        result, evidence, ..
    } = result
    else {
        panic!("the live-byte ceiling admits the finite page");
    };
    assert_eq!(row_count(&result), 2);
    assert!(evidence.consumed_in(ResourceDimension::LiveBytes) > 0);

    let refused = engine
        .query_governed(
            &dataset,
            request("ASK { ?s <http://example.org/p> ?o }"),
            &QueryOptions::EMPTY,
            &governors,
        )
        .expect_err("ASK cannot use a SELECT workspace ceiling");
    assert!(refused.message.contains("live-byte ceiling"));
}

/// A retained DISTINCT can consume one factor without admitting product rows.
#[test]
fn disconnected_distinct_completes_within_one_factor_budget() {
    let dataset = fixture();
    let engine = NativeSparqlEngine::new();
    let all = "?a ex:p ?x . ?b ex:p ?y";
    let cases = [
        ("b", all, 48, Some(EDGES)),
        ("b", "?a ex:missing ?x . ?b ex:p ?y", 0, Some(0)),
        ("a", "?a ex:p ?x . ?b ex:missing ?y", 0, Some(0)),
        ("b", "?a ex:p ?x . ?b ex:p ?x", 48, Some(EDGES)),
        ("a ?b", all, 48, None),
        ("missing", all, 48, None),
    ];
    for (projection, patterns, ceiling, expected) in cases {
        let query = format!(
            "PREFIX ex: <http://example.org/> SELECT DISTINCT ?{projection} WHERE {{ {patterns} }}"
        );
        let governors = QueryGovernors::METERED.with_max_intermediate_cells(ceiling);
        let prepared = engine.prepare_query(&query, None).unwrap();
        let ordinary = engine
            .query_governed(&dataset, request(&query), &QueryOptions::EMPTY, &governors)
            .unwrap();
        let prepared = engine
            .query_prepared_governed_view(
                dataset.as_ref(),
                &prepared,
                &[],
                &QueryOptions::EMPTY,
                &governors,
            )
            .unwrap();
        for outcome in [ordinary, prepared] {
            let Some(expected) = expected else {
                let (trip, _, _) = exhausted(&outcome);
                assert!(matches!(
                    trip,
                    TrippedGovernor::Refused {
                        dimension: ResourceDimension::IntermediateCells,
                        ..
                    }
                ));
                continue;
            };
            let GovernedOutcome::Complete {
                result:
                    SparqlResult::Solutions {
                        variables, rows, ..
                    },
                evidence,
                ..
            } = outcome
            else {
                panic!("DISTINCT must complete within the factor budget: {outcome:?}");
            };
            assert_eq!(variables, [projection]);
            assert_eq!(rows.len(), expected);
            for index in 0..expected {
                let term = purrdf_core::TermValue::iri(format!("http://example.org/s{index}"));
                assert!(rows.contains(&vec![Some(term)]), "{rows:?}");
            }
            assert!(evidence.consumed_in(ResourceDimension::IntermediateCells) <= ceiling);
        }
    }

    // Three node entries and one eight-edge factor fit. Both factors do not.
    let starved = engine
        .query_governed(
            &dataset,
            request("SELECT DISTINCT ?a WHERE { ?a <http://example.org/p> ?x . ?b <http://example.org/p> ?y }"),
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED.with_fuel(14),
        )
        .unwrap();
    let (trip, partial, _) = exhausted(&starved);
    assert!(matches!(
        trip,
        TrippedGovernor::Budget {
            dimension: ResourceDimension::Fuel,
            ..
        }
    ));
    assert_eq!(
        partial.result().map_or(0, |rows| row_count(rows.result())),
        0
    );
}

#[test]
fn disconnected_count_completes_without_materializing_product_rows() {
    use purrdf_core::TermValue;
    use purrdf_xsd::datatype::XSD_INTEGER;

    let dataset = fixture();
    let engine = NativeSparqlEngine::new();
    // Each factor has EDGES rows with two bindings. A four-column product
    // needs 4 * EDGES squared cells. This cap can hold both factors but
    // cannot hold the product.
    let ceiling = u64::try_from(6 * EDGES).unwrap();
    let governors = QueryGovernors::METERED.with_max_intermediate_cells(ceiling);
    let cases = [
        ("?a ex:p ?x . ?b ex:p ?y", EDGES * EDGES),
        ("?a ex:p ?x . ?b ex:missing ?y", 0),
        ("?a ex:p ?x . ?b ex:p ?x", EDGES),
    ];
    for (patterns, count) in cases {
        let query = format!(
            "PREFIX ex: <http://example.org/> SELECT (COUNT(*) AS ?total) WHERE {{ {patterns} }} LIMIT 1"
        );
        let prepared = engine.prepare_query(&query, None).unwrap();
        let ordinary = engine
            .query_governed(&dataset, request(&query), &QueryOptions::EMPTY, &governors)
            .unwrap();
        let prepared = engine
            .query_prepared_governed_view(
                &*dataset,
                &prepared,
                &[],
                &QueryOptions::EMPTY,
                &governors,
            )
            .unwrap();
        for outcome in [ordinary, prepared] {
            let GovernedOutcome::Complete {
                result:
                    SparqlResult::Solutions {
                        variables, rows, ..
                    },
                evidence,
                ..
            } = &outcome
            else {
                panic!("count must complete within the factor budget: {outcome:?}");
            };
            assert_eq!(variables, &["total"]);
            let value = TermValue::typed_literal(count.to_string(), XSD_INTEGER);
            assert_eq!(rows, &[vec![Some(value)]]);
            assert!(evidence.consumed_in(ResourceDimension::IntermediateCells) <= ceiling);
        }
    }
}

#[test]
fn disconnected_distinct_count_uses_only_the_operand_factor() {
    use purrdf_core::TermValue;
    use purrdf_xsd::datatype::{XSD_DECIMAL, XSD_INTEGER};

    let mut builder = RdfDatasetBuilder::new();
    let predicate = builder.intern_iri("http://example.org/p").unwrap();
    // Equal numeric values with different RDF identities, each bound repeatedly.
    let integer = builder
        .intern_literal(RdfLiteral::typed("1", XSD_INTEGER))
        .unwrap();
    let decimal = builder
        .intern_literal(RdfLiteral::typed("1.0", XSD_DECIMAL))
        .unwrap();
    for index in 0..EDGES {
        let subject = builder
            .intern_iri(&format!("http://example.org/s{index}"))
            .unwrap();
        let object = if index % 2 == 0 { integer } else { decimal };
        builder.push_quad(subject, predicate, object, None).unwrap();
    }
    let dataset = builder.freeze().unwrap();
    let engine = NativeSparqlEngine::new();
    let cases = [
        ("?a ex:p ?x . ?b ex:p ?y", 2),
        ("?a ex:p ?x . ?b ex:missing ?y", 0),
        ("?a ex:missing ?x . ?b ex:p ?y", 0),
        ("?a ex:p ?x . ?b ex:p ex:s0", 0),
    ];
    let governors = QueryGovernors::METERED.with_max_intermediate_cells(48);
    for (patterns, count) in cases {
        let query = format!(
            "PREFIX ex: <http://example.org/> SELECT (COUNT(DISTINCT ?x) AS ?total) WHERE {{ {patterns} }}"
        );
        let explanation = engine
            .explain_query_with_bounds(&dataset, &query, None)
            .unwrap();
        let group = explanation
            .explanation()
            .ledger()
            .iter()
            .find(|node| node.label == "Group")
            .unwrap_or_else(|| panic!("global GROUP is missing\n{}", explanation.render()));
        assert_eq!(explanation.output_upper_bound(group.ordinal), Some(1));
        let trace = explanation.explanation();
        let [first, second] = trace.join_orders() else {
            panic!("expected both original BGP arms\n{}", explanation.render());
        };
        assert!(first.contains("?a") && first.contains("?x"));
        assert!(second.contains("?b"));
        if patterns.contains("?y") {
            assert!(second.contains("?y"));
        } else {
            assert!(second.contains("http://example.org/s0"));
        }
        if patterns.contains("ex:missing") {
            assert_eq!(trace.statistics(), &[] as &[String]);
        } else {
            let bgp = trace
                .ledger()
                .iter()
                .find(|node| node.label == "Bgp")
                .unwrap();
            assert_eq!(trace.statistics().len(), 2);
            for (index, record) in trace.statistics().iter().enumerate() {
                assert!(record.starts_with(&format!("#{} pattern={index} ", bgp.ordinal)));
            }
        }
        let prepared = engine.prepare_query(&query, None).unwrap();
        let results = [
            engine.query_governed(&dataset, request(&query), &QueryOptions::EMPTY, &governors),
            engine.query_prepared_governed_view(
                &dataset,
                &prepared,
                &[],
                &QueryOptions::EMPTY,
                &governors,
            ),
        ];
        for result in results {
            let outcome = result.unwrap();
            let GovernedOutcome::Complete {
                result:
                    SparqlResult::Solutions {
                        variables, rows, ..
                    },
                evidence,
                ..
            } = outcome
            else {
                panic!("distinct count must complete within the factor budget: {outcome:?}");
            };
            let value = TermValue::typed_literal(count.to_string(), XSD_INTEGER);
            assert_eq!(variables, ["total"]);
            assert_eq!(rows, [vec![Some(value)]]);
            assert!(evidence.consumed_in(ResourceDimension::IntermediateCells) <= 48);
        }
    }

    let starved = engine
        .query_governed(
            &dataset,
            request("SELECT (COUNT(DISTINCT ?x) AS ?total) WHERE { ?a <http://example.org/p> ?x . ?b <http://example.org/p> ?y }"),
            &QueryOptions::EMPTY,
            &governors.with_fuel(14),
        )
        .unwrap();
    let (trip, partial, _) = exhausted(&starved);
    assert!(matches!(
        trip,
        TrippedGovernor::Budget {
            dimension: ResourceDimension::Fuel,
            ..
        }
    ));
    assert_eq!(
        partial.result().map_or(0, |rows| row_count(rows.result())),
        0
    );
}

#[test]
fn disconnected_count_has_no_machine_word_cardinality_ceiling() {
    use purrdf_core::TermValue;
    use purrdf_xsd::datatype::XSD_INTEGER;
    use std::fmt::Write as _;

    let dataset = fixture();
    let engine = NativeSparqlEngine::new();
    let governors = QueryGovernors::METERED.with_max_intermediate_cells(48);
    let mut body = String::new();
    for i in 0..43 {
        write!(body, "?s{i} ex:p ?o{i} . ").unwrap();
    }
    for (tail, expected) in [
        ("", "680564733841876926926749214863536422912"), // 8^43
        ("?s43 ex:missing ?o43", "0"),
    ] {
        let query = format!(
            "PREFIX ex: <http://example.org/> SELECT (COUNT(*) AS ?n) WHERE {{ {body}{tail} }}"
        );
        let outcome = engine
            .query_governed(&dataset, request(&query), &QueryOptions::EMPTY, &governors)
            .unwrap();
        let GovernedOutcome::Complete {
            result: SparqlResult::Solutions { rows, .. },
            ..
        } = outcome
        else {
            panic!("a wide count does not require a wide result bag: {outcome:?}");
        };
        assert_eq!(
            rows,
            [vec![Some(TermValue::typed_literal(expected, XSD_INTEGER))]]
        );
    }
}

#[test]
fn disconnected_count_withholds_the_answer_when_a_factor_is_interrupted() {
    let dataset = large_fixture(256);
    let engine = NativeSparqlEngine::new();
    let query = "PREFIX ex: <http://example.org/> SELECT (COUNT(*) AS ?n) WHERE {
        ?a ex:p ?x . ?b ex:p ?y
    }";
    let evaluate = |governors: &QueryGovernors| {
        engine
            .query_governed(&dataset, request(query), &QueryOptions::EMPTY, governors)
            .unwrap()
    };
    let GovernedOutcome::Complete { evidence, .. } = evaluate(&QueryGovernors::METERED) else {
        panic!("a metered count must complete");
    };
    let fuel = evidence.consumed_in(ResourceDimension::Fuel);
    let starved = evaluate(&QueryGovernors::UNBOUNDED.with_fuel(fuel / 4));
    let (trip, partial, _) = exhausted(&starved);
    assert!(matches!(
        trip,
        TrippedGovernor::Budget {
            dimension: ResourceDimension::Fuel,
            ..
        }
    ));
    assert!(partial.barrier().is_some(), "{starved:?}");

    let cancelled = evaluate(&QueryGovernors::UNBOUNDED.with_stop_signal(PollCountdown::new(16)));
    let (trip, partial, _) = exhausted(&cancelled);
    assert_eq!(
        trip,
        TrippedGovernor::Stopped {
            cause: StopCause::Cancelled,
        }
    );
    assert!(partial.barrier().is_some(), "{cancelled:?}");
}

#[test]
fn disconnected_count_does_not_admit_a_rewritten_prebound_group_as_factors() {
    let dataset = fixture();
    let engine = NativeSparqlEngine::new();
    let prepared = engine
        .prepare_query(
            "PREFIX ex: <http://example.org/> SELECT (COUNT(*) AS ?n) WHERE {
                ?a ex:p ?x . ?b ex:p ?y
            }",
            None,
        )
        .unwrap();
    let bindings = [(
        "a".to_owned(),
        purrdf_core::TermValue::iri("http://example.org/s0"),
    )];
    let outcome = engine
        .query_prepared_governed_view(
            &*dataset,
            &prepared,
            &bindings,
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED.with_max_intermediate_cells(48),
        )
        .unwrap();
    let (trip, _, _) = exhausted(&outcome);
    assert!(matches!(
        trip,
        TrippedGovernor::Refused {
            dimension: ResourceDimension::IntermediateCells,
            limit: 48,
            ..
        }
    ));
}

prop_test! {
    #![prop_config(Config::with_cases(64))]
    #[test]
    fn certified_bgp_bound_covers_candidate_joins(
        left in any::<u16>(), right in any::<u16>(), shape in 0_u8..6
    ) {
        let mut builder = RdfDatasetBuilder::new();
        let p = builder.intern_iri("http://example.org/p").unwrap();
        let q = builder.intern_iri("http://example.org/q").unwrap();
        let g = builder.intern_iri("http://example.org/g").unwrap();
        let h = builder.intern_iri("http://example.org/h").unwrap();
        let terms = [0, 1, 2, 3].map(|i| {
            builder.intern_iri(&format!("http://example.org/n{i}")).unwrap()
        });
        for (predicate, mask) in [(p, left), (q, right)] {
            for index in 0..16 {
                if mask & (1 << index) == 0 {
                    continue;
                }
                let (s, o) = (terms[index / 4], terms[index % 4]);
                builder.push_quad(s, predicate, o, None).unwrap();
                builder.push_quad(s, predicate, o, Some(g)).unwrap();
                if index % 2 == 0 {
                    builder.push_quad(s, predicate, o, Some(h)).unwrap();
                }
            }
        }
        let dataset = builder.freeze().unwrap();
        let query = match shape {
            0 => "SELECT * WHERE { ?a ex:p ?b . ?b ex:q ?c }",
            1 => "SELECT * WHERE { ?a ex:p ?b . ?c ex:q ?d }",
            2 => "SELECT * FROM ex:g FROM ex:h WHERE { ?a ex:p ?a . ?a ex:q ?c }",
            3 => "SELECT * WHERE { GRAPH ex:g { ?a ex:p ex:n0 . ?a ex:q ?c } }",
            4 => "SELECT * WHERE { ?a ex:p ?b . { ?x ex:q ?y } UNION { ?y ex:p ?x } }",
            _ => "SELECT * WHERE { ?a ex:p ?b . { ?b ex:q ?y } UNION { ?y ex:p ?b } }",
        };
        let query = format!("PREFIX ex: <http://example.org/> {query}");
        let explanation = NativeSparqlEngine::new()
            .explain_query_with_bounds(&dataset, &query, None).unwrap();
        let mut certified = 0;
        for node in explanation.explanation().ledger() {
            if node.estimate.is_some() {
                certified += 1;
                let bound = explanation.output_upper_bound(node.ordinal);
                prop_assert!(bound.is_some_and(|bound| node.rows <= bound),
                    "node {:?} produced {} rows with bound {:?}", node.label,
                    node.rows, bound);
            }
        }
        prop_assert!(certified > 0);
    }
}

#[test]
fn explanation_withholds_bounds_when_runtime_reorders_the_surveyed_scope() {
    let mut builder = RdfDatasetBuilder::new();
    let mut iri = |name: &str| {
        builder
            .intern_iri(&format!("http://example.org/{name}"))
            .unwrap()
    };
    let [s, x, p, q, t, g, h, seed, opt] =
        ["s", "x", "p", "q", "t", "g", "h", "seed", "opt"].map(&mut iri);
    let values: Vec<_> = (0..10).map(|i| iri(&format!("v{i}"))).collect();
    builder.push_quad(s, seed, values[0], None).unwrap();
    builder.push_quad(s, opt, x, None).unwrap();
    for (index, value) in values.into_iter().enumerate() {
        builder.push_quad(s, q, value, Some(h)).unwrap();
        if index < 4 {
            builder.push_quad(s, p, value, Some(g)).unwrap();
            builder.push_quad(s, p, value, None).unwrap();
        }
        if index < 3 {
            builder.push_quad(s, q, value, Some(g)).unwrap();
        }
        if index < 2 {
            builder.push_quad(x, q, value, None).unwrap();
            builder.push_quad(s, t, value, None).unwrap();
        }
    }
    let dataset = builder.freeze().unwrap();
    let engine = NativeSparqlEngine::new();
    for (body, expanded_rows) in [
        (
            "GRAPH ?g { ?s ex:p ?a . { ?s ex:q ?b } UNION { ?s ex:r ?b } }",
            12,
        ),
        (
            concat!(
                "{ ?s ex:seed ?z OPTIONAL { ?s ex:opt ?x } } ",
                "{ ?s ex:p ?a . { ?x ex:q ?b } UNION { ?x ex:r ?b } }",
            ),
            8,
        ),
        (
            concat!(
                "{ ?s ex:seed ?z OPTIONAL { ?s ex:opt ?x } } OPTIONAL ",
                "{ ?s ex:p ?a . { ?x ex:q ?b } UNION { ?x ex:r ?b } }",
            ),
            8,
        ),
        (
            concat!(
                "VALUES ?pred { ex:p } LATERAL ",
                "{ ?s ?pred ?a . { ?s ex:t ?b } UNION { ?s ex:r ?b } }",
            ),
            8,
        ),
    ] {
        let query = format!("PREFIX ex: <http://example.org/> SELECT * WHERE {{ {body} }}");
        let explanation = engine
            .explain_query_with_bounds(&dataset, &query, None)
            .unwrap_or_else(|error| panic!("{body}: {error}"));
        let node = explanation
            .explanation()
            .ledger()
            .iter()
            .find(|node| node.label == "Bgp" && node.rows == expanded_rows)
            .unwrap_or_else(|| {
                panic!(
                    "expected a reordered BGP for {body}\n{}",
                    explanation.render()
                )
            });
        assert_eq!(explanation.output_upper_bound(node.ordinal), None, "{body}");
        assert!(explanation.render().contains("output-upper-bound=unknown"));
    }
}

#[test]
fn an_independent_bgp_does_not_inherit_an_empty_driving_bound() {
    let query = "PREFIX ex: <http://example.org/> SELECT * WHERE {
        GRAPH ex:missing { ?a ex:p ?b } . ?s ex:p ?o
    }";
    let explained = NativeSparqlEngine::new()
        .explain_query_with_bounds(&fixture(), query, None)
        .unwrap();
    let ledger = explained.explanation().ledger();
    let graph = ledger.iter().find(|node| node.label == "Graph").unwrap();
    assert_eq!(explained.output_upper_bound(graph.ordinal), Some(0));
    let right = ledger
        .iter()
        .find(|node| node.label == "Bgp" && node.rows == EDGES as u64)
        .expect("the independently evaluated right side emits its own rows");
    assert_eq!(
        explained.output_upper_bound(right.ordinal),
        Some(right.rows)
    );
}

fn one_remote_binding(_: HttpExchangeRequest<'_>) -> Result<HttpOutcome, HttpFailure> {
    Ok(HttpOutcome::Response(HttpResponse::new(
        HttpStatus::OK,
        br#"{
      "head": { "vars": ["remote"] },
      "results": { "bindings": [
        { "remote": { "type": "literal", "value": "ok" } }
      ] }
    }"#
        .to_vec(),
    )))
}

/// The all-rows SELECT the ceiling tests bound.
const ALL_ROWS: &str = "SELECT ?s ?o WHERE { ?s <http://example.org/p> ?o }";

#[test]
fn construct_blank_reservations_obey_scratch_bytes_after_where_completes() {
    let reifies = purrdf_iri::vocab::rdf::REIFIES;
    for (query, required, statements) in [
        (
            "CONSTRUCT { _:fresh <http://example.org/p> <http://example.org/o> } WHERE {}"
                .to_owned(),
            34,
            1,
        ),
        (
            "CONSTRUCT { _:first <http://example.org/p> <http://example.org/o> . \
             _:second <http://example.org/p> <http://example.org/o> } WHERE {}"
                .to_owned(),
            68,
            2,
        ),
        (
            format!(
                "CONSTRUCT {{ _:fresh <{reifies}> \
                 <<( <http://example.org/s> <http://example.org/p> <http://example.org/o> )>> . \
                 _:fresh <http://example.org/p> <http://example.org/o> }} WHERE {{}}"
            ),
            34,
            2,
        ),
    ] {
        // The WHERE has no computed values. Each retained c1/c2 label costs
        // its two payload bytes plus the governor's fixed 32-byte term charge.
        let metered = governed(&query, &QueryGovernors::METERED);
        assert_eq!(
            metered
                .evidence()
                .consumed
                .get(ResourceDimension::ScratchBytes),
            required,
            "template allocation must be charged after WHERE: {query}"
        );
        let GovernedOutcome::Complete { result, .. } = metered else {
            panic!("the metered template must complete");
        };
        assert_eq!(statement_count(graph_of(&result)), statements);

        let stopped = governed(
            &query,
            &QueryGovernors::UNBOUNDED.with_max_scratch_bytes(required - 1),
        );
        let (tripped, partial, evidence) = exhausted(&stopped);
        assert_eq!(
            tripped,
            TrippedGovernor::Budget {
                dimension: ResourceDimension::ScratchBytes,
                limit: required - 1,
                consumed: required,
            }
        );
        assert_eq!(evidence.tripped, Some(tripped));
        let PartialAnswers::Certain(partial) = partial else {
            panic!("discarding an in-flight graph leaves a certain empty prefix");
        };
        assert_eq!(statement_count(graph_of(partial.result())), 0);

        for limit in [required, required + 1] {
            let admitted = governed(
                &query,
                &QueryGovernors::UNBOUNDED.with_max_scratch_bytes(limit),
            );
            let GovernedOutcome::Complete {
                result, evidence, ..
            } = admitted
            else {
                panic!("equality and larger scratch budgets must complete");
            };
            assert_eq!(evidence.tripped, None);
            assert_eq!(statement_count(graph_of(&result)), statements);
        }
    }
}

#[test]
fn bnode_reservation_exhaustion_is_a_governor_outcome_not_an_unbound_answer() {
    let query = "SELECT (BNODE() AS ?blank) WHERE {}";
    let metered = governed(query, &QueryGovernors::METERED);
    // One retained bnode1 label and one owned computed blank: 2 × (6 + 32).
    assert_eq!(
        metered
            .evidence()
            .consumed
            .get(ResourceDimension::ScratchBytes),
        76
    );
    for limit in [0, 37, 75] {
        let stopped = governed(
            query,
            &QueryGovernors::UNBOUNDED.with_max_scratch_bytes(limit),
        );
        assert!(matches!(
            exhausted(&stopped).0,
            TrippedGovernor::Budget {
                dimension: ResourceDimension::ScratchBytes,
                limit: observed,
                consumed,
            } if observed == limit && consumed > limit
        ));
    }
    for limit in [76, 77] {
        let admitted = governed(
            query,
            &QueryGovernors::UNBOUNDED.with_max_scratch_bytes(limit),
        );
        let GovernedOutcome::Complete { result, .. } = admitted else {
            panic!("inclusive scratch budget must admit BNODE");
        };
        assert_eq!(row_count(&result), 1);
    }
    let observer = "SELECT ?blank WHERE { BIND(BNODE() AS ?blank) FILTER(!BOUND(?blank)) }";
    let GovernedOutcome::Complete { result, .. } = governed(observer, &QueryGovernors::METERED)
    else {
        panic!("the unbounded observer completes");
    };
    assert_eq!(
        row_count(&result),
        0,
        "BNODE binds the value on a completed row"
    );
    assert!(matches!(
        governed(
            observer,
            &QueryGovernors::UNBOUNDED.with_max_scratch_bytes(0)
        ),
        GovernedOutcome::BudgetExhausted(_)
    ));
}

/// Run `query` over the fixture under `governors`, asserting only that it is not an
/// error — a trip is an outcome, never an `Err`.
fn governed(query: &str, governors: &QueryGovernors) -> GovernedOutcome {
    NativeSparqlEngine::new()
        .query_governed(&fixture(), request(query), &QueryOptions::EMPTY, governors)
        .expect("a tripped governor is an outcome, not a query error")
}

/// The first-column IRIs of a solutions result, sorted — the comparable identity of an
/// answer set.
fn subjects(result: &SparqlResult) -> Vec<String> {
    match result {
        SparqlResult::Solutions { rows, .. } => {
            let mut out: Vec<String> = rows.iter().map(|row| format!("{:?}", row[0])).collect();
            out.sort();
            out
        }
        SparqlResult::Boolean(_) => panic!("expected SELECT solutions, got a boolean result"),
        SparqlResult::Graph(_) => panic!("expected SELECT solutions, got a graph result"),
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn plain_bind_reuse_preserves_bound_unbound_rows_and_projected_multiplicity() {
    use purrdf_core::{SparqlEngine, TermValue};

    const ROWS: usize = 2_048;
    let dataset = support::governor_workloads::loop_dataset(ROWS);
    let query = "SELECT ?v ?x WHERE {
        ?s <https://example.org/v> ?v
        BIND(IF(?v = 0, ?missing, ?v * 2 + 1) AS ?x)
    }";
    let expected: Vec<_> = (0..ROWS)
        .map(|index| {
            let value = u32::try_from(index % 100).expect("fixture values fit u32");
            vec![
                Some(TermValue::integer(value)),
                (value != 0).then(|| TermValue::integer(value * 2 + 1)),
            ]
        })
        .collect();
    let mut baseline = None;
    for workers in [1, 4, 32] {
        let pool = purrdf_par::Pool::builder()
            .threads(workers)
            .build()
            .expect("BIND pool");
        let (plain, governed, consumed, errors) = pool
            .install(|| {
                let engine = NativeSparqlEngine::new();
                let (_, plain) =
                    support::solutions(engine.query(&dataset, request(query)).expect("plain BIND"));
                let outcome = engine
                    .query_governed(
                        &dataset,
                        request(query),
                        &QueryOptions::EMPTY,
                        &QueryGovernors::METERED,
                    )
                    .expect("metered BIND");
                let evidence = outcome.evidence();
                let consumed = evidence.consumed();
                let errors = evidence.expression_errors().to_vec();
                let GovernedOutcome::Complete { result, .. } = outcome else {
                    panic!("the BIND fixture must complete");
                };
                let (_, governed) = support::solutions(result);
                (plain, governed, consumed, errors)
            })
            .expect("the pool is installed from outside every pool");
        assert_eq!(
            plain, expected,
            "every projected bound/unbound row, including duplicates"
        );
        assert_eq!(
            governed, expected,
            "governed conversion preserves the same bag"
        );
        if let Some((prior_consumed, prior_errors)) = &baseline {
            assert_eq!(&consumed, prior_consumed, "all governor dimensions agree");
            assert_eq!(&errors, prior_errors, "expression errors agree");
        } else {
            baseline = Some((consumed, errors));
        }
    }
}

/// The frozen graph a graph-producing query returned.
fn graph_of(result: &SparqlResult) -> &RdfDataset {
    match result {
        SparqlResult::Graph(graph) => graph,
        other => panic!("expected a CONSTRUCT/DESCRIBE graph, got: {other:?}"),
    }
}

/// The number of **statements** in a graph result, in the same denomination the answer cap
/// charges a graph-producing form: every ordinary quad, every RDF 1.2 reifier binding, and
/// every annotation.
///
/// Written out here rather than borrowed from the evaluator on purpose. This is the
/// caller-visible reading of "how big is the answer", so if the governor ever came to
/// denominate something else — solution rows, say — the boundary tests below would notice
/// from outside instead of agreeing with the implementation by construction.
fn statement_count(graph: &RdfDataset) -> usize {
    graph.quad_count() + graph.reifiers().count() + graph.annotations().count()
}

/// The exhaustion an outcome must be, with its certified rows.
fn exhausted(outcome: &GovernedOutcome) -> (TrippedGovernor, &PartialAnswers, &GovernorEvidence) {
    match outcome {
        GovernedOutcome::Complete { result, .. } => {
            panic!("expected an exhausted budget, got a complete {result:?}")
        }
        GovernedOutcome::BudgetExhausted(exhausted) => {
            (exhausted.tripped, &exhausted.partial, &exhausted.evidence)
        }
    }
}

fn large_fixture(edges: usize) -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    let p = builder.intern_iri("http://example.org/p").unwrap();
    for index in 0..edges {
        let s = builder
            .intern_iri(&format!("http://example.org/n{index}"))
            .unwrap();
        let o = builder
            .intern_iri(&format!("http://example.org/n{}", index + 1))
            .unwrap();
        builder.push_quad(s, p, o, None).unwrap();
    }
    builder.freeze().expect("freeze large fixture")
}

fn stopped_partial_rows(dataset: &Arc<RdfDataset>, query: &str) -> usize {
    let outcome = NativeSparqlEngine::new()
        .query_governed(
            dataset,
            request(query),
            &QueryOptions::EMPTY,
            &QueryGovernors::UNBOUNDED.with_stop_signal(PollCountdown::new(16)),
        )
        .expect("a stop is an outcome");
    let (tripped, partial, _) = exhausted(&outcome);
    assert_eq!(
        tripped,
        TrippedGovernor::Stopped {
            cause: StopCause::Cancelled
        }
    );
    let partial = partial
        .result()
        .expect("these monotone plans keep a lower bound");
    row_count(partial.result())
}

#[test]
fn stop_only_governors_checkpoint_inside_large_bgp_path_and_expression_loops() {
    const SIZE: usize = 256;
    let dataset = large_fixture(SIZE);

    let bgp = stopped_partial_rows(
        &dataset,
        "SELECT ?s ?o WHERE { ?s <http://example.org/p> ?o }",
    );
    assert!((1..SIZE).contains(&bgp), "BGP stopped at {bgp} rows");

    let path = stopped_partial_rows(
        &dataset,
        "SELECT ?o WHERE { <http://example.org/n0> <http://example.org/p>+ ?o }",
    );
    assert!((1..SIZE).contains(&path), "path stopped at {path} rows");

    let values = (0..SIZE)
        .map(|value| value.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    let expression_query =
        format!("SELECT ?x WHERE {{ VALUES ?x {{ {values} }} FILTER(?x >= 0) }}");
    let expression = stopped_partial_rows(&dataset, &expression_query);
    assert!(
        (1..SIZE).contains(&expression),
        "expression loop stopped at {expression} rows"
    );
}

#[test]
fn ac1_query_governors_accepts_every_governor_and_reaches_evaluation() {
    // Every caller-settable governor at once, each generous enough that none can fire,
    // plus a live (unfired) stop signal. "Accepted" is not enough: the evidence must show
    // that the counters actually ran, which is what proves the configuration reached
    // evaluation rather than being parsed and dropped.
    let signal = CancellationFlag::new();
    let governors = QueryGovernors::UNBOUNDED
        .with_fuel(1_000_000)
        .with_max_answers(1_000)
        .with_max_intermediate_cells(1_000_000)
        .with_max_scratch_bytes(1_000_000)
        .with_max_remote_requests(4)
        .with_stop_signal(Arc::new(signal.clone()));

    let outcome = governed(ALL_ROWS, &governors);
    let GovernedOutcome::Complete {
        result, evidence, ..
    } = &outcome
    else {
        panic!("no governor could fire, so the query must complete: {outcome:?}");
    };
    assert_eq!(row_count(result), EDGES);
    assert!(evidence.is_complete(), "no governor tripped: {evidence:?}");
    assert_eq!(outcome.tripped(), None);

    // The ceilings are echoed back exactly as set, on every dimension.
    assert_eq!(evidence.limit_for(ResourceDimension::Fuel), 1_000_000);
    assert_eq!(evidence.limit_for(ResourceDimension::AnswerRows), 1_000);
    assert_eq!(
        evidence.limit_for(ResourceDimension::IntermediateCells),
        1_000_000
    );
    assert_eq!(
        evidence.limit_for(ResourceDimension::ScratchBytes),
        1_000_000
    );
    assert_eq!(evidence.limit_for(ResourceDimension::RemoteRequests), 4);

    // And the counters ran: fuel was spent, every answer row was charged, and a bag was
    // measured. A configuration that never reached evaluation would report zeroes.
    assert!(
        evidence.consumed_in(ResourceDimension::Fuel) > 0,
        "fuel must be charged during evaluation: {evidence:?}"
    );
    assert_eq!(
        evidence.consumed_in(ResourceDimension::AnswerRows),
        EDGES as u64
    );
    assert!(
        evidence.consumed_in(ResourceDimension::IntermediateCells) > 0,
        "the intermediate-cell peak must be observed: {evidence:?}"
    );
    assert!(
        !signal.is_cancelled(),
        "the stop signal is polled, never flipped, by the evaluator"
    );
}

#[test]
fn ac2_trip_is_neither_complete_nor_error() {
    // The complete answer, as the oracle every partial result is checked against.
    let complete = governed(ALL_ROWS, &QueryGovernors::UNBOUNDED);
    let GovernedOutcome::Complete { result: full, .. } = &complete else {
        panic!("the ungoverned-equivalent run must complete: {complete:?}");
    };
    let all = subjects(full);
    assert_eq!(all.len(), EDGES);

    let expired = WallDeadline::after(Duration::ZERO);
    assert!(
        expired.poll().is_some(),
        "a zero budget is expired on its first poll"
    );
    let cancelled = CancellationFlag::new();
    cancelled.cancel();

    // The `cuts_rows` column says whether this governor can stop the search mid-answer.
    //
    // The intermediate-cell ceiling is the one that does not merely stop the search but
    // *precedes* it: the cost planner's estimated peak for this plan already exceeds a
    // ceiling of zero, so the query is refused at admission and never evaluated. That is
    // the only mechanism that can act before a materialized bag exists — the meter, by
    // construction, can only observe a bag it already holds — so the trip it reports is
    // `Refused`, carrying the ESTIMATE that was refused rather than a consumption nothing
    // measured, and the certified answer it leaves is empty.
    let cases: [(&str, QueryGovernors, TrippedGovernor, bool); 5] = [
        (
            "fuel",
            QueryGovernors::UNBOUNDED.with_fuel(0),
            TrippedGovernor::Budget {
                dimension: ResourceDimension::Fuel,
                limit: 0,
                consumed: 1,
            },
            true,
        ),
        (
            "answer cap",
            QueryGovernors::UNBOUNDED.with_max_answers(3),
            TrippedGovernor::Budget {
                dimension: ResourceDimension::AnswerRows,
                limit: 3,
                consumed: 4,
            },
            true,
        ),
        (
            "intermediate cells",
            QueryGovernors::UNBOUNDED.with_max_intermediate_cells(0),
            TrippedGovernor::Refused {
                dimension: ResourceDimension::IntermediateCells,
                limit: 0,
                estimate: (EDGES * 2) as u64,
            },
            true,
        ),
        (
            "deadline",
            QueryGovernors::UNBOUNDED.with_stop_signal(Arc::new(expired)),
            TrippedGovernor::Stopped {
                cause: StopCause::Deadline,
            },
            true,
        ),
        (
            "cancellation",
            QueryGovernors::UNBOUNDED.with_stop_signal(Arc::new(cancelled)),
            TrippedGovernor::Stopped {
                cause: StopCause::Cancelled,
            },
            true,
        ),
    ];

    for (label, governors, expected, cuts_rows) in cases {
        let outcome = governed(ALL_ROWS, &governors);
        let (tripped, partial, evidence) = exhausted(&outcome);
        assert_eq!(tripped, expected, "{label}: the trip names its governor");
        assert_eq!(
            evidence.tripped,
            Some(expected),
            "{label}: the evidence and the outcome report one trip"
        );
        assert!(!outcome.is_complete(), "{label}: a trip is not completion");

        // Whatever crossed is a sound subset of the true answer: these plans are a bare
        // BGP under a projection, so every surviving row is a certified answer.
        let certified = partial
            .result()
            .unwrap_or_else(|| panic!("{label}: a prefix-monotone plan certifies its rows"));
        assert!(partial.is_certain(), "{label}: {partial:?}");
        assert!(
            certified.is_positional_prefix(),
            "{label}: a larger budget returns these rows first"
        );
        for subject in subjects(certified.result()) {
            assert!(
                all.contains(&subject),
                "{label}: a partial answer invented the row {subject}"
            );
        }
        let reached = row_count(certified.result());
        assert!(
            reached <= EDGES,
            "{label}: a partial answer cannot exceed the true one"
        );
        assert!(
            !cuts_rows || reached < EDGES,
            "{label}: a governor that stops the search mid-answer must leave fewer rows"
        );
    }
}

#[test]
fn ac2_ask_with_a_nonempty_certain_set_keeps_the_trip_and_carries_true() {
    // `ASK` asks whether ANY solution exists, so one row that is certainly an answer
    // settles its semantic value outright. The execution still stopped operationally,
    // however, so the true value travels as a certified partial under BudgetExhausted;
    // reporting Complete beside evidence that says a governor tripped is contradictory.
    let ask = "ASK { ?s <http://example.org/p> ?o }";
    let metered = governed(ask, &QueryGovernors::METERED);
    let cost = metered
        .evidence()
        .consumed_in(ResourceDimension::Fuel)
        .max(1);

    let mut settled_early = 0_usize;
    for fuel in 0..cost {
        // Strictly below the measured cost, the search cannot have finished.
        let outcome = governed(ask, &QueryGovernors::UNBOUNDED.with_fuel(fuel));
        assert!(
            !outcome.is_complete(),
            "a sub-boundary execution cannot be Complete: {outcome:?}"
        );
        let (_, partial, evidence) = exhausted(&outcome);
        assert_eq!(outcome.tripped(), evidence.tripped);
        if partial
            .result()
            .is_some_and(|partial| matches!(partial.result(), SparqlResult::Boolean(true)))
        {
            settled_early += 1;
        }
    }
    assert!(
        settled_early > 0,
        "a certain row must be able to settle ASK before the budget does"
    );
}

#[test]
fn an_earlier_fuel_trip_cannot_bypass_the_answer_cap_on_any_result_sequence() {
    let queries = [
        ALL_ROWS,
        "CONSTRUCT { ?s <http://example.org/q> ?o } WHERE { ?s <http://example.org/p> ?o }",
        "DESCRIBE ?s WHERE { ?s <http://example.org/p> ?o }",
    ];

    for query in queries {
        let metered = governed(query, &QueryGovernors::METERED)
            .evidence()
            .consumed_in(ResourceDimension::Fuel);
        let mut witnessed = false;
        for fuel in 0..metered {
            let outcome = governed(
                query,
                &QueryGovernors::UNBOUNDED
                    .with_fuel(fuel)
                    .with_max_answers(1),
            );
            let Some(exhausted) = outcome.exhausted() else {
                continue;
            };
            if !matches!(
                exhausted.tripped,
                TrippedGovernor::Budget {
                    dimension: ResourceDimension::Fuel,
                    ..
                }
            ) || exhausted
                .evidence
                .consumed_in(ResourceDimension::AnswerRows)
                != 2
            {
                continue;
            }

            let payload_size =
                exhausted
                    .partial
                    .result()
                    .map_or(0, |partial| match partial.result() {
                        SparqlResult::Solutions { rows, .. } => rows.len(),
                        SparqlResult::Graph(graph) => statement_count(graph),
                        SparqlResult::Boolean(_) => 1,
                    });
            assert!(
                payload_size <= 1,
                "the first trip stayed fuel but the cap leaked {payload_size} answers for {query}"
            );
            witnessed = true;
            break;
        }
        assert!(
            witnessed,
            "the fixture must exercise a fuel-first then answer-cap cut for {query}"
        );
    }
}

#[test]
fn cutting_an_upper_bound_at_the_answer_cap_withholds_the_bound() {
    // A trip in the right arm of MINUS leaves an upper bound: subtracting only the
    // right rows reached so far can leave false-positive rows, but it cannot omit a true
    // answer. Removing an arbitrary row from that upper bound at the answer cap would
    // break precisely that guarantee, because the removed row could be a true answer.
    let query = "SELECT ?s WHERE { \
        ?s <http://example.org/p> ?o \
        MINUS { ?s <http://example.org/p> ?z } \
    }";
    let measured = governed(query, &QueryGovernors::METERED)
        .evidence()
        .consumed_in(ResourceDimension::Fuel);

    let mut witnessed = false;
    for fuel in 0..measured {
        let outcome = governed(
            query,
            &QueryGovernors::UNBOUNDED
                .with_fuel(fuel)
                .with_max_answers(1),
        );
        let Some(exhausted) = outcome.exhausted() else {
            continue;
        };
        if !matches!(
            exhausted.tripped,
            TrippedGovernor::Budget {
                dimension: ResourceDimension::Fuel,
                ..
            }
        ) || exhausted
            .evidence
            .consumed_in(ResourceDimension::AnswerRows)
            != 2
        {
            continue;
        }

        let PartialAnswers::Unknown(barrier) = &exhausted.partial else {
            panic!(
                "answer-cap removal must not leave a forged upper bound: {:?}",
                exhausted.partial
            );
        };
        assert_eq!(barrier.operator(), "answer-cap");
        assert!(
            exhausted.partial.result().is_none(),
            "no row may cross after the upper-bound certificate collapses"
        );
        witnessed = true;
        break;
    }

    assert!(
        witnessed,
        "the fixture must reach a fuel-truncated MINUS upper bound that the cap cuts"
    );
}

#[test]
fn public_blank_node_filter_cannot_forge_an_upper_bound() {
    let dataset = blank_fixture();
    let query = "SELECT ?s WHERE { \
        ?s <http://example.org/p> ?o \
        MINUS { ?s <http://example.org/p> ?z } \
    }";
    let engine = NativeSparqlEngine::new();
    let measured = engine
        .query_governed(
            &dataset,
            request(query),
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED,
        )
        .expect("metered query")
        .evidence()
        .consumed_in(ResourceDimension::Fuel);

    let mut witnessed = false;
    for fuel in 0..measured {
        let outcome = engine
            .query_governed(
                &dataset,
                request(query),
                &QueryOptions::EMPTY,
                &QueryGovernors::UNBOUNDED.with_fuel(fuel),
            )
            .expect("a fuel trip is an outcome");
        let Some(exhausted) = outcome.exhausted() else {
            continue;
        };
        let PartialAnswers::AtMost(partial) = &exhausted.partial else {
            continue;
        };
        if row_count(partial.result()) == 0 {
            continue;
        }

        let untouched = exhausted
            .partial
            .clone()
            .withholding_blank_nodes(|_| false)
            .unwrap();
        assert!(
            matches!(untouched, PartialAnswers::AtMost(_)),
            "a no-op filter keeps the original upper bound"
        );

        let filtered = exhausted
            .partial
            .clone()
            .withholding_blank_nodes(|_| true)
            .unwrap();
        let PartialAnswers::Unknown(barrier) = filtered else {
            panic!("removing a possible answer must discard the upper bound");
        };
        assert_eq!(barrier.operator(), "blank-node-filter");
        witnessed = true;
        break;
    }

    assert!(
        witnessed,
        "the fixture must expose a non-empty upper bound with blank-node rows"
    );
}

#[test]
fn every_complete_outcome_has_complete_evidence() {
    for query in [
        ALL_ROWS,
        "ASK { ?s <http://example.org/p> ?o }",
        "CONSTRUCT { ?s <http://example.org/q> ?o } WHERE { ?s <http://example.org/p> ?o }",
        "DESCRIBE ?s WHERE { ?s <http://example.org/p> ?o }",
    ] {
        let outcome = governed(query, &QueryGovernors::METERED);
        let GovernedOutcome::Complete { evidence, .. } = outcome else {
            panic!("an unreachable ceiling must complete for {query}")
        };
        assert!(evidence.is_complete(), "complete outcome had {evidence:?}");
        assert_eq!(evidence.tripped, None);
    }
}

#[test]
fn budget_trip_can_never_masquerade_as_an_empty_complete_result() {
    // The failure this whole surface exists to prevent: a query that stopped early
    // reported as a query that finished and found nothing. Zero fuel yields zero rows,
    // and the outcome must still be exhaustion.
    let outcome = governed(ALL_ROWS, &QueryGovernors::UNBOUNDED.with_fuel(0));
    let (tripped, partial, _) = exhausted(&outcome);
    assert!(matches!(
        tripped,
        TrippedGovernor::Budget {
            dimension: ResourceDimension::Fuel,
            ..
        }
    ));
    let certified = partial
        .result()
        .expect("an empty lower bound is still a bound");
    assert_eq!(
        row_count(certified.result()),
        0,
        "nothing was reached before the first charge"
    );
    assert!(
        !outcome.is_complete(),
        "an empty partial answer is not an empty complete answer"
    );
    assert!(
        outcome.into_complete().is_err(),
        "reducing the outcome to a Result keeps the trip on the error side"
    );
}

#[test]
fn answer_cap_boundary_is_inclusive() {
    // Ceilings are inclusive everywhere in this engine: consumption EQUAL to the cap is
    // admitted, and only consumption that exceeds it trips.
    let at_the_cap = governed(
        ALL_ROWS,
        &QueryGovernors::UNBOUNDED.with_max_answers(EDGES as u64),
    );
    let GovernedOutcome::Complete {
        result, evidence, ..
    } = &at_the_cap
    else {
        panic!("cap == result size is complete: {at_the_cap:?}");
    };
    assert_eq!(row_count(result), EDGES);
    assert!(evidence.is_complete());

    let one_below = governed(
        ALL_ROWS,
        &QueryGovernors::UNBOUNDED.with_max_answers(EDGES as u64 - 1),
    );
    let (tripped, partial, _) = exhausted(&one_below);
    assert_eq!(
        tripped,
        TrippedGovernor::Budget {
            dimension: ResourceDimension::AnswerRows,
            limit: EDGES as u64 - 1,
            consumed: EDGES as u64,
        },
        "cap == size - 1 trips on the row that would have exceeded it"
    );
    let certified = partial.result().expect("the admitted prefix is certified");
    assert_eq!(
        row_count(certified.result()),
        EDGES - 1,
        "the cap admits exactly its own count of rows"
    );
    assert!(partial.is_certain() && certified.is_positional_prefix());
}

#[test]
fn a_withheld_bound_names_the_barrier_that_withheld_it() {
    // An aggregate over a truncated input is a different number, not a subset of the true
    // one, so no row may cross a `GROUP BY` below a trip. The caller is handed the
    // actionable half instead: the operator that withheld them.
    let query = "SELECT (COUNT(?o) AS ?n) WHERE { ?s <http://example.org/p> ?o }";
    let mut withheld = 0_usize;
    // The exact fuel at which the trip lands inside the grouped subtree is a property of
    // the charge schedule, not of this test, so the whole low range is swept: every
    // withheld outcome must name `Group`, and at least one must occur.
    for fuel in 0..24_u64 {
        let outcome = governed(query, &QueryGovernors::UNBOUNDED.with_fuel(fuel));
        let GovernedOutcome::BudgetExhausted(exhausted) = &outcome else {
            continue;
        };
        if let PartialAnswers::Unknown(barrier) = &exhausted.partial {
            withheld += 1;
            assert_eq!(
                barrier.operator(),
                "Group",
                "the barrier names the operator that withheld the rows"
            );
            assert!(
                barrier.to_string().contains("Group"),
                "the barrier renders the operator it names: {barrier}"
            );
            assert!(exhausted.partial.result().is_none(), "no row may cross");
            assert!(!exhausted.partial.is_certain());
        }
    }
    assert!(
        withheld > 0,
        "a trip below GROUP BY must be reachable through the public surface"
    );
}

#[test]
fn metered_governors_measure_an_execution_without_bounding_it() {
    // The intended way to size a budget: run under METERED, read the cost, then set the
    // real ceilings from it. Nothing can trip, so the outcome is complete.
    let outcome = governed(ALL_ROWS, &QueryGovernors::METERED);
    let GovernedOutcome::Complete {
        result, evidence, ..
    } = &outcome
    else {
        panic!("METERED bounds nothing and cannot trip: {outcome:?}");
    };
    assert_eq!(row_count(result), EDGES);
    let fuel = evidence.consumed_in(ResourceDimension::Fuel);
    assert!(
        fuel > 0,
        "a metered run reports what it spent: {evidence:?}"
    );

    // And the measurement is a budget: the same query under exactly that much fuel
    // completes, one unit less does not.
    let at_cost = governed(ALL_ROWS, &QueryGovernors::UNBOUNDED.with_fuel(fuel));
    assert!(
        at_cost.is_complete(),
        "the measured cost is a sufficient budget: {at_cost:?}"
    );
    let starved = governed(ALL_ROWS, &QueryGovernors::UNBOUNDED.with_fuel(fuel - 1));
    assert!(
        !starved.is_complete(),
        "one unit below the measured cost cannot finish: {starved:?}"
    );
}

#[test]
fn d6_precedence_order() {
    // The order, as the kernel vocabulary ranks it:
    //   EvalError > stop signal (cancelled > deadline) > intermediate cells > fuel >
    //   answer cap.
    // The ranking itself is one function, exercised here on every adjacent pair through
    // the public `resolve_precedence`.
    let cancelled = TrippedGovernor::Stopped {
        cause: StopCause::Cancelled,
    };
    let deadline = TrippedGovernor::Stopped {
        cause: StopCause::Deadline,
    };
    let budget = |dimension| TrippedGovernor::Budget {
        dimension,
        limit: 1,
        consumed: 2,
    };
    let cells = budget(ResourceDimension::IntermediateCells);
    let fuel = budget(ResourceDimension::Fuel);
    let cap = budget(ResourceDimension::AnswerRows);
    let refused = TrippedGovernor::Refused {
        dimension: ResourceDimension::IntermediateCells,
        limit: 1,
        estimate: 2,
    };
    for (winner, loser) in [
        (cancelled, deadline),
        (deadline, refused),
        (refused, cells),
        (cells, fuel),
        (fuel, cap),
    ] {
        assert_eq!(resolve_precedence([winner, loser]), Some(winner));
        assert_eq!(
            resolve_precedence([loser, winner]),
            Some(winner),
            "precedence is a rank, not an argument order"
        );
    }
    assert_eq!(resolve_precedence(std::iter::empty()), None);

    // End to end: a stop signal that is already firing outranks every ceiling that is
    // crossed at the same charge point. Every ceiling below is set to zero, so all of
    // them are true the instant evaluation starts.
    let flag = CancellationFlag::new();
    flag.cancel();
    let outcome = governed(
        ALL_ROWS,
        &QueryGovernors::UNBOUNDED
            .with_fuel(0)
            .with_max_intermediate_cells(0)
            .with_max_answers(0)
            .with_stop_signal(Arc::new(flag)),
    );
    let (tripped, _, _) = exhausted(&outcome);
    assert_eq!(
        tripped,
        TrippedGovernor::Stopped {
            cause: StopCause::Cancelled
        },
        "a firing stop signal outranks every ceiling crossed with it"
    );

    // Admission precedes EVERY charge point, so a plan the cost model already predicts
    // will breach the cell ceiling reports that refusal rather than whichever ceiling the
    // first charge would have crossed. This is the one ordering rule the charge-point
    // precedence cannot express, because the refusal happens before there is a charge
    // point to rank against.
    let outcome = governed(
        ALL_ROWS,
        &QueryGovernors::UNBOUNDED
            .with_fuel(0)
            .with_max_intermediate_cells(0)
            .with_max_answers(0),
    );
    let (tripped, _, _) = exhausted(&outcome);
    assert_eq!(
        tripped,
        TrippedGovernor::Refused {
            dimension: ResourceDimension::IntermediateCells,
            limit: 0,
            estimate: (EDGES * 2) as u64,
        }
    );

    // Ceilings that are crossed at DIFFERENT charge points report the one crossed first —
    // precedence is evaluated over the conditions already true at a charge point, never
    // over conditions that might become true later. Fuel is charged on entering the first
    // algebra node, before any bag exists to measure or any answer row exists to admit,
    // so it is the reported trip even though it ranks below the cell ceiling. With the
    // cell ceiling raised past the estimate, admission passes and this is again what the
    // evaluator reports.
    let outcome = governed(
        ALL_ROWS,
        &QueryGovernors::UNBOUNDED
            .with_fuel(0)
            .with_max_intermediate_cells(u64::MAX - 1)
            .with_max_answers(0),
    );
    let (tripped, _, _) = exhausted(&outcome);
    assert_eq!(
        tripped,
        TrippedGovernor::Budget {
            dimension: ResourceDimension::Fuel,
            limit: 0,
            consumed: 1,
        }
    );

    // And a genuine failure outranks a governor outright: a query with no answer must
    // never be reported as a query that ran out of budget, whatever the budget was doing.
    // A non-silent SERVICE with no configured source is that failure.
    let engine = NativeSparqlEngine::new();
    let diagnostic = engine
        .query_governed(
            &fixture(),
            request("SELECT * WHERE { SERVICE <http://example.org/remote> { ?a ?b ?c } }"),
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED,
        )
        .expect_err("a federation failure is an error, not an exhausted budget");
    assert_eq!(diagnostic.code, "native-sparql-service-unconfigured");

    // The same holds before evaluation begins: a query that does not parse is a parse
    // diagnostic even under a governor that is already firing.
    let flag = CancellationFlag::new();
    flag.cancel();
    let diagnostic = engine
        .query_governed(
            &fixture(),
            request("SELECT WHERE {"),
            &QueryOptions::EMPTY,
            &QueryGovernors::UNBOUNDED.with_stop_signal(Arc::new(flag)),
        )
        .expect_err("an unparseable query is a parse error, not an exhausted budget");
    assert_eq!(diagnostic.code, "native-sparql-query-parse");
}

#[test]
fn prepared_plans_do_not_share_a_budget_across_runs() {
    // Governors are per call. The same prepared plan run twice under the same ceilings
    // must behave identically both times: an engine-held state would drain the first
    // run's consumption into the second and make the second trip for no reason.
    let dataset = fixture();
    let engine = NativeSparqlEngine::new();
    let prepared = engine.prepare_query(ALL_ROWS, None).expect("prepare");
    let governors = QueryGovernors::UNBOUNDED
        .with_fuel(1_000)
        .with_max_answers(EDGES as u64);

    let mut fuel_spent = Vec::new();
    for run in 0..3 {
        let outcome = engine
            .query_prepared_governed_view(
                &*dataset,
                &prepared,
                &[],
                &QueryOptions::EMPTY,
                &governors,
            )
            .expect("prepared governed run");
        let GovernedOutcome::Complete {
            result, evidence, ..
        } = &outcome
        else {
            panic!("run {run} must complete under a budget sized for it: {outcome:?}");
        };
        assert_eq!(row_count(result), EDGES);
        fuel_spent.push(evidence.consumed_in(ResourceDimension::Fuel));
    }
    assert_eq!(
        fuel_spent[0], fuel_spent[1],
        "consumption is per execution, never cumulative"
    );
    assert_eq!(fuel_spent[1], fuel_spent[2]);
}

#[test]
fn a_fallible_view_returns_incomplete_answers_with_both_meters() {
    // The governed fallible lane carries two independent measurements of one execution:
    // the view's pages and bytes, and the evaluator's fuel, rows, and cells.
    let paged = PagedDataset::from_provider(Arc::new(InMemoryPageProvider::new(vec![fixture()])))
        .expect("seal page");
    let engine = NativeSparqlEngine::new();

    let view = paged.query_view(PagedQueryLimits::UNBOUNDED);
    let complete = engine
        .query_governed_fallible_view(
            &view,
            request(ALL_ROWS),
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED,
        )
        .expect("a metered run over a ready view completes")
        .into_complete()
        .unwrap();
    assert_eq!(row_count(&complete.result), EDGES);
    assert!(complete.evidence.governors.is_complete());
    assert!(
        complete
            .evidence
            .governors
            .consumed_in(ResourceDimension::Fuel)
            > 0
    );

    let view = paged.query_view(PagedQueryLimits::UNBOUNDED);
    let outcome = engine
        .query_governed_fallible_view(
            &view,
            request(ALL_ROWS),
            &QueryOptions::EMPTY,
            &QueryGovernors::UNBOUNDED.with_max_answers(2),
        )
        .expect("the healthy view returns its answer-row settlement");
    match &outcome {
        GovernedFallibleOutcome::Incomplete {
            tripped,
            partial,
            evidence,
        } => {
            assert_eq!(
                *tripped,
                TrippedGovernor::Budget {
                    dimension: ResourceDimension::AnswerRows,
                    limit: 2,
                    consumed: 3,
                }
            );
            let certified = partial.result().expect("the admitted prefix is certified");
            assert_eq!(row_count(certified.result()), 2);
            assert_eq!(evidence.governors.tripped, Some(*tripped));
        }
        other @ GovernedFallibleOutcome::Complete(_) => {
            panic!("expected an exhausted budget, got: {other:?}")
        }
    }
    assert_eq!(outcome.evidence().view.consumed_pages, 1);
    assert!(outcome.evidence().view.consumed_bytes > 0);
}

/// A merged UNION cell ceiling returns an admitted prefix as a successful partial answer.
#[test]
fn fallible_cell_governor_preserves_the_admitted_union_prefix() {
    use purrdf_sparql_eval::eval::SelectCompletion;

    let dataset = fixture();
    let engine = NativeSparqlEngine::new();
    let query = "SELECT ?left ?right WHERE {
        { VALUES ?left { 1 2 } }
        UNION
        { VALUES ?right { 3 } }
    }";
    let run = |cells| {
        engine
            .query_governed_fallible_view(
                dataset.as_ref(),
                request(query),
                &QueryOptions::EMPTY,
                &QueryGovernors::UNBOUNDED.with_max_intermediate_cells(cells),
            )
            .unwrap()
    };
    let GovernedFallibleOutcome::Incomplete {
        tripped,
        partial,
        evidence,
    } = run(4)
    else {
        panic!("the third row would require six cells");
    };
    assert_eq!(
        tripped,
        TrippedGovernor::Budget {
            dimension: ResourceDimension::IntermediateCells,
            limit: 4,
            consumed: 6,
        }
    );
    assert_eq!(evidence.governors.tripped(), Some(tripped));
    let prefix = partial
        .result()
        .expect("the first arm produced two certified rows");
    let complete = run(6).into_complete().unwrap();
    let (columns, rows) = complete.result.solutions().unwrap();
    assert_eq!(columns, ["left", "right"]);
    assert_eq!(rows.len(), 3);
    assert_eq!(prefix.result().solutions().unwrap(), (columns, &rows[..2]));

    let prepared = engine.prepare_query(query, None).unwrap();
    let governors = QueryGovernors::UNBOUNDED.with_max_intermediate_cells(4);
    let open = || {
        engine
            .open_select_cursor_governed_fallible_view(
                dataset.as_ref(),
                &prepared,
                &[],
                &QueryOptions::EMPTY,
                &governors,
            )
            .unwrap()
    };
    let mut early = open();
    assert!(early.next_row().unwrap().is_some());
    assert!(matches!(
        early.settle().unwrap().query.completion,
        SelectCompletion::ConsumerStopped
    ));

    let mut cursor = open();
    assert!(cursor.next_row().unwrap().is_some());
    assert!(cursor.next_row().unwrap().is_some());
    assert!(cursor.next_row().unwrap().is_none());
    let settled = cursor.settle().unwrap().query;
    assert!(matches!(
        settled.completion,
        SelectCompletion::Truncated { tripped: cursor_trip, .. }
            if cursor_trip == tripped
    ));
}

/// Equal values in different columns remain distinct mappings. Even
/// an empty arm contributes its column to the public SELECT header.
#[test]
fn union_aligns_unprojected_rows_before_comparing_or_delivering_them() {
    use purrdf_sparql_algebra::{
        Child, GraphPattern, GroundTerm, Literal, Query, SparqlParser, Variable,
    };
    use purrdf_sparql_eval::eval::SelectCompletion;

    let dataset = fixture();
    let engine = NativeSparqlEngine::new();
    let names = |schema: &purrdf_sparql_eval::VarSchema| {
        schema
            .vars()
            .iter()
            .map(Variable::as_str)
            .eq(["a", "b", "c"])
    };
    let values = |name: &str, empty: bool| GraphPattern::Values {
        variables: vec![Variable::new(name)],
        bindings: if empty {
            vec![]
        } else {
            vec![vec![Some(GroundTerm::Literal(Literal::new_simple("one")))]]
        },
    };
    let ordinary = GraphPattern::union(
        GraphPattern::union(values("a", false), values("b", false)),
        values("c", true),
    );
    let distinct = GraphPattern::Distinct {
        inner: Child::new(ordinary.clone()),
    };
    // The empty driver never opens ?c. The cell limit applies to
    // the two runtime columns before padding to the declared three.
    let dynamic = GraphPattern::union(
        values("a", false),
        GraphPattern::Lateral {
            left: Child::new(values("b", true)),
            right: Child::new(values("c", false)),
        },
    );
    for (root, governors, count) in [
        (ordinary, QueryGovernors::UNBOUNDED, 2),
        (distinct, QueryGovernors::UNBOUNDED, 2),
        (
            dynamic,
            QueryGovernors::UNBOUNDED.with_max_intermediate_cells(2),
            1,
        ),
    ] {
        let mut query = SparqlParser::new()
            .parse_query("SELECT ?a ?b ?c WHERE {}")
            .unwrap();
        let Query::Select { pattern, .. } = &mut query else {
            panic!("SELECT");
        };
        *pattern = root;
        let prepared = engine.prepare_algebra(query, &QueryOptions::EMPTY).unwrap();
        let mut cursor = engine
            .open_select_cursor_governed_fallible_view(
                dataset.as_ref(),
                &prepared,
                &[],
                &QueryOptions::EMPTY,
                &governors,
            )
            .unwrap();
        assert!(names(cursor.schema()));
        for bound in 0..count {
            let row = cursor
                .next_row()
                .unwrap()
                .expect("one mapping per nonempty arm");
            assert!(names(row.schema()));
            assert_eq!(row.cells().len(), 3);
            for (column, cell) in row.cells().iter().enumerate() {
                assert_eq!(cell.is_some(), column == bound);
            }
        }
        assert!(cursor.next_row().unwrap().is_none());
        assert!(matches!(
            cursor.settle().unwrap().query.completion,
            SelectCompletion::Complete
        ));
    }
}

/// A deduplicated arm drops its join slots. A sibling can still expose the same slot.
#[test]
fn governed_union_counts_only_the_hidden_columns_each_arm_emits() {
    use purrdf_sparql_algebra::{
        Child, GraphPattern, GroundTerm, Literal, Query, SparqlParser, Variable,
    };
    use purrdf_sparql_eval::eval::SelectCompletion;

    let dataset = fixture();
    let engine = NativeSparqlEngine::new();
    let values = |text: &str, hidden: bool| {
        let mut variables = vec![Variable::new("x")];
        let mut row = vec![Some(GroundTerm::Literal(Literal::new_simple(text)))];
        if hidden {
            variables.push(Variable::hidden("join"));
            row.push(None);
        }
        GraphPattern::Values {
            variables,
            bindings: vec![row],
        }
    };
    for distinct in [true, false] {
        for (hidden, limit, expected_rows) in [(false, 2, 2), (true, 3, 1), (true, 4, 2)] {
            let mut query = SparqlParser::new()
                .parse_query("SELECT ?x WHERE { VALUES ?x { 1 } }")
                .unwrap();
            let Query::Select {
                pattern: GraphPattern::Project { inner, .. },
                ..
            } = &mut query
            else {
                panic!("SELECT projection");
            };
            let left = Child::new(values("first", true));
            let dedup = if distinct {
                GraphPattern::Distinct { inner: left }
            } else {
                GraphPattern::Reduced { inner: left }
            };
            *inner = Child::new(GraphPattern::union(dedup, values("second", hidden)));
            let prepared = engine.prepare_algebra(query, &QueryOptions::EMPTY).unwrap();
            let governors = QueryGovernors::UNBOUNDED.with_max_intermediate_cells(limit);
            let mut cursor = engine
                .open_select_cursor_governed_fallible_view(
                    dataset.as_ref(),
                    &prepared,
                    &[],
                    &QueryOptions::EMPTY,
                    &governors,
                )
                .unwrap();
            let mut count = 0;
            while cursor.next_row().unwrap().is_some() {
                count += 1;
            }
            assert_eq!(count, expected_rows, "distinct={distinct}, limit={limit}");
            let completion = cursor.settle().unwrap().query.completion;
            if expected_rows == 2 {
                assert!(matches!(completion, SelectCompletion::Complete));
            } else {
                assert!(matches!(
                    completion,
                    SelectCompletion::Truncated {
                        tripped: TrippedGovernor::Budget {
                            dimension: ResourceDimension::IntermediateCells,
                            limit: 3,
                            consumed: 4,
                        },
                        ..
                    }
                ));
            }
        }
    }
}

/// A governed cursor delivers the completed left arm before any right-arm source work.
#[test]
fn governed_union_delivers_committed_rows_before_opening_the_second_arm() {
    use purrdf_core::TermValue;
    use purrdf_sparql_eval::eval::SelectCompletion;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dataset = fixture();
    let query = "SELECT ?remote ?s WHERE {
        { VALUES (?s ?hidden) { (<https://example.org/a> 1) (<https://example.org/a> 2) } }
        UNION
        { SERVICE <https://query.example/sparql> { BIND(\"ok\" AS ?remote) } }
    }";
    let engine = NativeSparqlEngine::new();
    let prepared = engine.prepare_query(query, None).unwrap();
    for cap in [0, 1] {
        let calls = AtomicUsize::new(0);
        let source = HttpRemoteQuerySource::new(|request: HttpExchangeRequest<'_>| {
            calls.fetch_add(1, Ordering::Relaxed);
            one_remote_binding(request)
        });
        let options = QueryOptions::EMPTY.with_remote(Some(&source));
        let governors = QueryGovernors::UNBOUNDED.with_max_remote_requests(cap);
        let mut cursor = engine
            .open_select_cursor_governed_fallible_view(
                dataset.as_ref(),
                &prepared,
                &[],
                &options,
                &governors,
            )
            .unwrap();
        assert_eq!(
            cursor
                .schema()
                .vars()
                .iter()
                .map(purrdf_sparql_algebra::Variable::as_str)
                .collect::<Vec<_>>(),
            ["remote", "s"]
        );
        let mut rows = Vec::new();
        while let Some(row) = cursor.next_row().unwrap() {
            if rows.len() < 2 {
                assert_eq!(calls.load(Ordering::Relaxed), 0);
            }
            rows.push(
                row.cells()
                    .iter()
                    .map(|cell| {
                        cell.map(|term| {
                            row.context()
                                .scratch
                                .try_value_of(row.context().dataset, term)
                                .unwrap()
                        })
                    })
                    .collect::<Vec<_>>(),
            );
        }
        assert_eq!(calls.load(Ordering::Relaxed), usize::try_from(cap).unwrap());
        let left = vec![None, Some(TermValue::iri("https://example.org/a"))];
        assert_eq!(rows[..2], [left.clone(), left]);
        let settlement = cursor.settle().unwrap().query;
        assert_eq!(settlement.delivered, 2 + usize::try_from(cap).unwrap());
        if cap == 0 {
            assert!(matches!(
                settlement.completion,
                SelectCompletion::Truncated {
                    tripped: TrippedGovernor::Budget {
                        dimension: ResourceDimension::RemoteRequests,
                        limit: 0,
                        consumed: 1,
                    },
                    ..
                }
            ));
        } else {
            assert_eq!(rows[2], [Some(TermValue::simple_literal("ok")), None]);
            assert!(matches!(settlement.completion, SelectCompletion::Complete));
        }
    }
}

/// A finite cell ceiling streams fixed-layout arms and stops at the first excess row.
#[test]
fn finite_cells_deliver_union_prefix_before_remote_arm() {
    use purrdf_sparql_eval::eval::SelectCompletion;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dataset = fixture();
    let engine = NativeSparqlEngine::new();
    let prepared = engine
        .prepare_query(
            "SELECT ?remote ?left WHERE {
                { VALUES ?left { \"left one\" \"left two\" } }
                UNION
                { SELECT ?remote WHERE {
                    SERVICE <https://query.example/sparql> { BIND(\"ok\" AS ?remote) }
                } LIMIT 1 }
            }",
            None,
        )
        .unwrap();
    for (cell_cap, remote_cap) in [(6, 0), (4, 1), (6, 1)] {
        let calls = AtomicUsize::new(0);
        let source = HttpRemoteQuerySource::new(|request: HttpExchangeRequest<'_>| {
            calls.fetch_add(1, Ordering::Relaxed);
            one_remote_binding(request)
        });
        let options = QueryOptions::EMPTY.with_remote(Some(&source));
        let governors = QueryGovernors::UNBOUNDED
            .with_max_intermediate_cells(cell_cap)
            .with_max_remote_requests(remote_cap);
        let mut cursor = engine
            .open_select_cursor_governed_fallible_view(
                dataset.as_ref(),
                &prepared,
                &[],
                &options,
                &governors,
            )
            .unwrap();
        for value in ["left one", "left two"] {
            let row = cursor.next_row().unwrap().unwrap();
            assert_eq!(calls.load(Ordering::Relaxed), 0);
            assert_eq!(row.cells().len(), 2);
            assert!(row.cells()[0].is_none());
            let term = row.cells()[1].unwrap();
            assert_eq!(
                row.context()
                    .scratch
                    .try_value_of(row.context().dataset, term)
                    .unwrap(),
                purrdf_core::TermValue::simple_literal(value),
            );
        }
        let right = cursor.next_row().unwrap();
        if remote_cap == 0 || cell_cap == 4 {
            assert!(right.is_none());
        } else {
            let row = right.unwrap();
            assert_eq!(row.cells().len(), 2);
            assert!(row.cells()[1].is_none());
            let term = row.cells()[0].unwrap();
            assert_eq!(
                row.context()
                    .scratch
                    .try_value_of(row.context().dataset, term)
                    .unwrap(),
                purrdf_core::TermValue::simple_literal("ok"),
            );
            assert!(cursor.next_row().unwrap().is_none());
        }
        let settled = cursor.settle().unwrap().query;
        assert_eq!(
            calls.load(Ordering::Relaxed),
            usize::try_from(remote_cap).unwrap()
        );
        if remote_cap == 0 {
            assert!(matches!(
                settled.completion,
                SelectCompletion::Truncated {
                    tripped: TrippedGovernor::Budget {
                        dimension: ResourceDimension::RemoteRequests,
                        limit: 0,
                        consumed: 1,
                    },
                    ..
                }
            ));
        } else if cell_cap == 4 {
            assert!(matches!(
                settled.completion,
                SelectCompletion::Truncated {
                    tripped: TrippedGovernor::Budget {
                        dimension: ResourceDimension::IntermediateCells,
                        limit: 4,
                        consumed: 6,
                    },
                    ..
                }
            ));
        } else {
            assert!(matches!(settled.completion, SelectCompletion::Complete));
            assert_eq!(
                settled
                    .governors
                    .unwrap()
                    .consumed_in(ResourceDimension::IntermediateCells),
                6
            );
        }
    }
}

/// The Cartesian arm and the path return the same subjects. Their duplicate
/// rows count at the full three-column width before the outer projection.
#[test]
fn union_streams_graph_and_path_rows_before_a_later_service() {
    use purrdf_sparql_eval::eval::SelectCompletion;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dataset = fixture();
    let engine = NativeSparqlEngine::new();
    let prepared = engine
        .prepare_query(
            "SELECT ?s ?remote WHERE {
                { ?s <http://example.org/p> ?o . VALUES ?remote { UNDEF } }
                UNION { ?s <http://example.org/p>+ ?o
                        OPTIONAL { GRAPH ?remote { ?s <http://example.org/p> ?o } } }
                UNION { GRAPH <http://example.org/g> { ?s <http://example.org/p> ?o } }
                UNION { SELECT ?remote WHERE {
                    SERVICE <https://query.example/sparql> { BIND(\"ok\" AS ?remote) }
                } }
            }",
            None,
        )
        .unwrap();
    for cap in [None, Some(47), Some(51)] {
        let calls = AtomicUsize::new(0);
        let source = HttpRemoteQuerySource::new(|request: HttpExchangeRequest<'_>| {
            calls.fetch_add(1, Ordering::Relaxed);
            one_remote_binding(request)
        });
        let options = QueryOptions::EMPTY.with_remote(Some(&source));
        let mut governors = QueryGovernors::UNBOUNDED;
        if let Some(cap) = cap {
            governors = governors.with_max_intermediate_cells(cap);
        }
        let mut cursor = engine
            .open_select_cursor_governed_fallible_view(
                dataset.as_ref(),
                &prepared,
                &[],
                &options,
                &governors,
            )
            .unwrap();
        let mut seen = Vec::new();
        while let Some(row) = cursor.next_row().unwrap() {
            if let Some(subject) = row.cells()[0] {
                assert_eq!(calls.load(Ordering::Relaxed), 0, "cap {cap:?}");
                assert!(row.cells()[1].is_none());
                seen.push(subject);
            } else {
                assert!(row.cells()[1].is_some());
                assert_eq!(seen.len(), 2 * EDGES);
            }
        }
        let settled = cursor.settle().unwrap().query;
        if cap == Some(47) {
            assert_eq!(calls.load(Ordering::Relaxed), 0);
            assert_eq!(settled.delivered, 2 * EDGES - 1);
            assert!(matches!(
                settled.completion,
                SelectCompletion::Truncated {
                    tripped: TrippedGovernor::Budget {
                        dimension: ResourceDimension::IntermediateCells,
                        limit: 47,
                        consumed: 48,
                    },
                    ..
                }
            ));
        } else {
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            assert_eq!(settled.delivered, 2 * EDGES + 1);
            assert!(matches!(settled.completion, SelectCompletion::Complete));
            assert_eq!(seen.len(), 2 * EDGES);
            assert!(seen[..EDGES].iter().all(|s| seen[EDGES..].contains(s)));
        }
    }
}

/// A UNION cursor only delivers independently known answers when a later arm has an upper bound.
#[test]
fn union_cursor_withholds_upper_only_arm_rows() {
    use purrdf_sparql_eval::eval::SelectCompletion;

    let engine = NativeSparqlEngine::new();
    let dataset = fixture();
    let source = HttpRemoteQuerySource::new(one_remote_binding);
    let options = QueryOptions::EMPTY.with_remote(Some(&source));
    let prepared = engine
        .prepare_query(
            "SELECT ?remote {
                { VALUES ?remote { \"certain\" } }
                UNION { SELECT ?remote {
                    VALUES ?remote { \"ok\" }
                    MINUS { SERVICE <https://query.example/sparql> { BIND(\"ok\" AS ?remote) } }
                } }
                UNION { VALUES ?remote { \"tail\" } }
            }",
            None,
        )
        .unwrap();
    for remote_cap in [0, 1] {
        let governors = QueryGovernors::UNBOUNDED
            .with_max_intermediate_cells(3)
            .with_max_remote_requests(remote_cap);
        let mut cursor = engine
            .open_select_cursor_governed_fallible_view(
                dataset.as_ref(),
                &prepared,
                &[],
                &options,
                &governors,
            )
            .unwrap();
        let mut rows = Vec::new();
        while let Some(row) = cursor.next_row().unwrap() {
            let term = row.cells()[0].unwrap();
            rows.push(
                row.context()
                    .scratch
                    .try_value_of(row.context().dataset, term)
                    .unwrap(),
            );
        }
        let settled = cursor.settle().unwrap().query;
        let certain = purrdf_core::TermValue::simple_literal("certain");
        if remote_cap == 0 {
            assert_eq!(rows, [certain]);
            assert!(matches!(
                settled.completion,
                SelectCompletion::Truncated {
                    tripped: TrippedGovernor::Budget {
                        dimension: ResourceDimension::RemoteRequests,
                        ..
                    },
                    answers: PartialAnswers::Certain(_),
                }
            ));
        } else {
            assert_eq!(
                rows,
                [certain, purrdf_core::TermValue::simple_literal("tail")]
            );
            assert!(matches!(settled.completion, SelectCompletion::Complete));
        }
    }
}

/// A later workspace refusal preserves already admitted UNION rows in the retained answer.
#[test]
fn live_bytes_return_a_nonempty_union_prefix() {
    use purrdf_sparql_eval::remote::{
        RemoteError, ResolvedBindings, ServiceRequest, ServiceResolver, ServiceWorkspaceCertificate,
    };
    use std::fmt::Write as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Reached(AtomicUsize);

    impl ServiceResolver for Reached {
        fn workspace_certificate(
            &self,
            _: ServiceRequest<'_>,
        ) -> Option<ServiceWorkspaceCertificate> {
            Some(ServiceWorkspaceCertificate { peak_bytes: 0 })
        }

        fn resolve(&self, request: ServiceRequest<'_>) -> Result<ResolvedBindings, RemoteError> {
            if let Some(tripped) = request.stop_trip() {
                return Err(tripped);
            }
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(ResolvedBindings {
                variables: Vec::new(),
                rows: Vec::new(),
                cell_limit_exceeded_at: None,
            })
        }
    }

    let engine = NativeSparqlEngine::new();
    let dataset = fixture();
    let mut query = String::from(
        "SELECT ?v {
            { VALUES ?v { 1 2 3 } }
            UNION { SERVICE <https://example.org/check> {} }
            UNION { VALUES ?v {",
    );
    for value in 4..=1024 {
        write!(query, " {value}").unwrap();
    }
    query.push_str(" } } }");
    let prepared = engine.prepare_query(&query, None).unwrap();
    let reached = Reached::default();
    let options = QueryOptions::EMPTY
        .with_remote(Some(&reached))
        .with_entropy_seed(1);
    let run = |limit| {
        reached.0.store(0, Ordering::Relaxed);
        engine
            .query_prepared_governed_fallible_view(
                dataset.as_ref(),
                &prepared,
                &[],
                &options,
                &QueryGovernors::UNBOUNDED.with_max_live_bytes(limit),
            )
            .expect("resource exhaustion is a typed answer")
    };
    let _ = run(10_000_000);
    let complete = run(10_000_000).into_complete().unwrap();
    assert_eq!(reached.0.load(Ordering::Relaxed), 1);
    let (columns, rows) = complete.result.solutions().unwrap();
    assert_eq!(rows.len(), 1024);
    let limit = complete
        .evidence
        .governors
        .consumed_in(ResourceDimension::LiveBytes)
        - 1;
    let GovernedFallibleOutcome::Incomplete {
        tripped,
        partial,
        evidence,
    } = run(limit)
    else {
        panic!("the smaller ceiling should stop after producing a prefix");
    };
    assert_eq!(reached.0.load(Ordering::Relaxed), 1);
    assert!(matches!(
        tripped,
        TrippedGovernor::Budget { dimension: ResourceDimension::LiveBytes, limit: ceiling, .. }
            if ceiling == limit
    ));
    assert_eq!(evidence.governors.tripped(), Some(tripped));
    let PartialAnswers::Certain(prefix) = partial else {
        panic!("the completed first arm should still certify a partial answer");
    };
    let (partial_columns, partial_rows) = prefix.result().solutions().unwrap();
    assert_eq!(partial_columns, columns);
    assert!(partial_rows.len() >= 3);
    assert_eq!(partial_rows, &rows[..partial_rows.len()]);
}

#[test]
fn a_fallible_federated_view_composes_page_and_remote_evidence() {
    let paged = PagedDataset::from_provider(Arc::new(InMemoryPageProvider::new(vec![fixture()])))
        .expect("seal page");
    let source = HttpRemoteQuerySource::new(one_remote_binding);
    let query = "SELECT ?s ?remote WHERE {
        ?s <http://example.org/p> ?o
        SERVICE <https://query.example/sparql> { BIND(\"ok\" AS ?remote) }
    }";
    let engine = NativeSparqlEngine::new();

    let view = paged.query_view(PagedQueryLimits::UNBOUNDED);
    let complete = engine
        .query_governed_fallible_with_source_view(
            &view,
            request(query),
            &source,
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED,
        )
        .expect("the local page and remote response are both ready")
        .into_complete()
        .unwrap();
    assert_eq!(row_count(&complete.result), EDGES);
    assert_eq!(complete.evidence.view.consumed_pages, 1);
    assert!(complete.evidence.view.consumed_bytes > 0);
    assert_eq!(
        complete
            .evidence
            .governors
            .consumed_in(ResourceDimension::RemoteRequests),
        1
    );
    let complete_fuel = complete
        .evidence
        .governors
        .consumed_in(ResourceDimension::Fuel);

    let view = paged.query_view(PagedQueryLimits::UNBOUNDED);
    let exhausted = engine
        .query_governed_fallible_with_source_view(
            &view,
            request(query),
            &source,
            &QueryOptions::EMPTY,
            &QueryGovernors::UNBOUNDED.with_fuel(complete_fuel - 1),
        )
        .expect("the ready view returns its fuel settlement");
    let GovernedFallibleOutcome::Incomplete { evidence, .. } = exhausted else {
        panic!("expected a typed governor trip")
    };
    assert_eq!(evidence.view.consumed_pages, 1);
    assert!(evidence.governors.tripped().is_some());
}

// ---------------------------------------------------------------------------
// Pushdown: the cap that PREVENTS work rather than reporting it
// ---------------------------------------------------------------------------

/// A store wide enough that scanning all of it costs visibly more than scanning a handful
/// of rows, so "the scan stopped" is separable from "the answer was cut".
const WIDE_EDGES: usize = 2_000;

/// `edges` subjects on `ex:p`, with zero-padded local names so the first *k* rows of a
/// scan are the same *k* IRIs whatever `edges` is.
fn wide_fixture(edges: usize) -> Arc<RdfDataset> {
    fan_out(
        edges,
        "http://example.org/p",
        |index| format!("http://example.org/s{index:06}"),
        |index| format!("http://example.org/o{index:06}"),
    )
}

fn assert_statement_query_ranges(dataset: &Arc<RdfDataset>) {
    let engine = NativeSparqlEngine::new();
    for (query, matches) in STATEMENT_RANGE_QUERIES {
        let certified = engine
            .explain_query_with_bounds(dataset, query, None)
            .unwrap();
        let measured = certified.explanation();
        assert_eq!(candidate_quads(measured), matches);
        assert_eq!(
            measured.statement_indexes(),
            purrdf_core::StatementIndexSupport::INDEXED
        );
        assert!(measured.render().contains("statement-indexes reifier-target=range reifier-components=range annotation-values=range"));
        assert!(measured.ledger().iter().any(|node| {
            node.estimate
                .as_ref()
                .is_some_and(|estimate| estimate.rows == matches)
                && certified
                    .output_upper_bound(node.ordinal)
                    .is_some_and(|bound| matches <= bound)
        }));
        let bounded = engine
            .query_governed(
                dataset,
                request(query),
                &QueryOptions::EMPTY,
                &QueryGovernors::UNBOUNDED.with_fuel(128),
            )
            .unwrap();
        let GovernedOutcome::Complete { result, .. } = bounded else {
            panic!("a fixed matching range fits the fixed fuel ceiling")
        };
        assert_eq!(row_count(&result), usize::try_from(matches).unwrap());
    }
    let seeded = "SELECT ?r ?o WHERE { VALUES ?s { <http://example.org/focus> } ?r <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> <<( ?s <http://example.org/p> ?o )>> }";
    let result = engine
        .query_governed(
            dataset,
            request(seeded),
            &QueryOptions::EMPTY,
            &QueryGovernors::UNBOUNDED.with_fuel(128),
        )
        .unwrap();
    let GovernedOutcome::Complete { result, .. } = result else {
        panic!("bound driver components use the matching range")
    };
    assert_eq!(row_count(&result), 2);
}

#[test]
fn statement_queries_charge_matching_ranges_and_forecast_statement_rows() {
    for population in [128, 4096] {
        assert_statement_query_ranges(&statement_claims(population));
    }
}

#[test]
fn statement_access_paths_are_visible_in_explain() {
    use purrdf_core::{
        PackBuilder, PackView, SegmentedBuildLimits, SegmentedImage, SegmentedLayer,
        SegmentedLayerMetadata, SegmentedReadLimits, SegmentedSession, SegmentedStack,
    };
    let dataset = statement_claims(64);
    let bytes = PackBuilder::build_view_bytes(
        dataset.as_ref(),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .unwrap();
    let pack = PackView::from_bytes(&bytes).unwrap();
    let image = SegmentedImage::from_pack_v1(
        &bytes,
        SegmentedBuildLimits::new(4096, 500_000, 4096, 16_384, 64).unwrap(),
    )
    .unwrap();
    let limits = SegmentedReadLimits::new(8_000_000, 2, 65_536, 100_000_000, 8);
    let mut stack = SegmentedStack::default();
    stack
        .publish(
            vec![Arc::new(
                SegmentedLayer::new(
                    Arc::new(image.provider()),
                    image.receipt().clone(),
                    SegmentedLayerMetadata::default(),
                )
                .unwrap(),
            )],
            limits,
        )
        .unwrap();
    let snapshot = stack.snapshot().unwrap();
    let paged =
        PagedDataset::from_provider(Arc::new(InMemoryPageProvider::new(vec![dataset]))).unwrap();
    let engine = NativeSparqlEngine::new();
    for (query, matches) in STATEMENT_RANGE_QUERIES {
        let resident = engine.explain_query_view(&paged, query, None).unwrap();
        assert_scanning_statement_indexes(&resident, matches);
        let packed = engine.explain_query_view(&pack, query, None).unwrap();
        assert_scanning_statement_indexes(&packed, matches);
        let view = paged.query_view(PagedQueryLimits::UNBOUNDED);
        let operational = engine
            .explain_query_fallible_view(&view, query, None)
            .unwrap();
        assert_eq!(
            operational.0.statement_indexes(),
            resident.statement_indexes()
        );
        assert_eq!(candidate_quads(&operational.0), candidate_quads(&resident));
        let segmented =
            SegmentedSession::open(Arc::new(image.provider()), image.receipt(), limits).unwrap();
        let measured = engine
            .explain_query_fallible_view(&segmented, query, None)
            .unwrap();
        assert_scanning_statement_indexes(&measured.0, matches);
        let stacked = snapshot.query(limits).unwrap();
        let measured = engine
            .explain_query_fallible_view(&stacked, query, None)
            .unwrap();
        assert_eq!(
            measured.0.statement_indexes(),
            purrdf_core::StatementIndexSupport::INDEXED
        );
        assert!(measured.0.render().contains("statement-indexes reifier-target=range reifier-components=range annotation-values=range"));
        assert_eq!(candidate_quads(&measured.0), matches);
    }
}

fn assert_scanning_statement_indexes(explanation: &QueryExplanation, matches: u64) {
    assert_eq!(
        explanation.statement_indexes(),
        purrdf_core::StatementIndexSupport::default()
    );
    assert!(explanation.render().contains("statement-indexes reifier-target=scan-default reifier-components=scan-default annotation-values=scan-default"));
    assert!(candidate_quads(explanation) >= matches);
}

#[test]
#[ignore = "actual ten-million-claim execution with sixty million annotations"]
fn statement_ranges_at_ten_million_claims() {
    let dataset = statement_claims(10_000_000);
    assert_eq!(dataset.reifiers().count(), 10_000_000);
    assert_eq!(dataset.annotations().count(), 60_000_000);
    eprintln!(
        "claims=10000000 annotations=60000000 payload_bytes={} terms={}",
        dataset.rdf_payload_bytes(),
        dataset.term_count()
    );
    assert_statement_query_ranges(&dataset);
}

/// The fixture's caller-chosen `valid` predicate is its valid-from field. Every
/// reifier has exactly one such annotation; the join must therefore have N rows.
fn assert_statement_statistics(population: usize) {
    let dataset = statement_claims(population);
    assert_eq!(dataset.reifiers().count(), population);
    assert_eq!(dataset.annotations().count(), population * 6);
    let explanation = NativeSparqlEngine::new()
        .explain_query(
            &dataset,
            "SELECT (COUNT(*) AS ?count) WHERE { ?r <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> ?t . ?r <http://example.org/valid> ?v }",
            None,
        )
        .unwrap();
    let bgps: Vec<_> = explanation
        .ledger()
        .iter()
        .filter(|node| node.label == "Bgp")
        .collect();
    assert_eq!(bgps.len(), 1);
    let actual = bgps[0].rows;
    let estimate = bgps[0].estimate.as_ref().unwrap().rows;
    assert_eq!(actual, u64::try_from(population).unwrap());
    assert!(estimate <= actual * 2 && actual <= estimate * 2);
    assert_eq!(candidate_quads(&explanation), actual * 2);
    assert_eq!(explanation.statistics().len(), 2);
    assert!(explanation.statistics().iter().all(|input| {
        input.contains("accuracy: Exact") && !input.contains("accuracy: UpperBound")
    }));
    eprintln!(
        "claims={population} annotations={} actual_rows={actual} estimated_rows={estimate} candidates={}",
        population * 6,
        candidate_quads(&explanation)
    );
}

#[test]
fn statement_statistics_predict_reifier_annotation_join() {
    for population in [1, 128, 4096] {
        assert_statement_statistics(population);
    }
}

#[test]
#[ignore = "actual million-claim statistics execution with six million annotations"]
fn statement_statistics_at_one_million_claims() {
    assert_statement_statistics(1_000_000);
}

/// All terms and asserted rows are fixed; only reifier declarations vary. The
/// same population also has one rare class instance among ten ordinary rows.
fn statistics_plan_fixture(reifier_count: usize) -> Arc<RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    let subjects: Vec<_> = (0..32)
        .map(|index| {
            builder
                .intern_iri(&format!("http://example.org/statistics/r{index}"))
                .unwrap()
        })
        .collect();
    let predicate = builder
        .intern_iri("http://example.org/statistics/ordinary")
        .unwrap();
    let object = builder
        .intern_iri("http://example.org/statistics/object")
        .unwrap();
    let class = builder
        .intern_iri("http://example.org/statistics/RareClass")
        .unwrap();
    let rdf_type = builder.intern_iri(purrdf_iri::vocab::rdf::TYPE).unwrap();
    let target = builder
        .intern_triple(subjects[0], predicate, object)
        .unwrap();
    for &subject in subjects.iter().take(reifier_count) {
        builder.push_reifier(subject, target).unwrap();
    }
    for &subject in subjects.iter().take(10) {
        builder.push_quad(subject, predicate, object, None).unwrap();
    }
    builder
        .push_quad(subjects[0], rdf_type, class, None)
        .unwrap();
    builder.freeze().unwrap()
}

#[test]
fn paged_reifier_counts_change_the_plan_with_identical_terms_and_assertions() {
    use purrdf_core::DatasetView;
    let engine = NativeSparqlEngine::new();
    let query = "SELECT * WHERE { ?r <http://example.org/statistics/ordinary> ?o . ?r <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> ?t }";
    let mut orders = Vec::new();
    let mut fingerprints = Vec::new();
    let mut term_count = None;
    for (reifiers, expected_rows) in [(1, 1), (32, 10)] {
        let native = statistics_plan_fixture(reifiers);
        assert_eq!(native.quads().count(), 11);
        if let Some(count) = term_count {
            assert_eq!(native.term_count(), count);
        }
        term_count = Some(native.term_count());
        let paged =
            PagedDataset::from_provider(Arc::new(InMemoryPageProvider::new(vec![native]))).unwrap();
        let explanation = engine.explain_query_view(&paged, query, None).unwrap();
        assert!(explanation.statistics().iter().all(|record| {
            record.contains("source=\"merged-dictionary-predicate-domains-v1\"")
        }));
        let bgp = explanation
            .ledger()
            .iter()
            .find(|node| node.label == "Bgp")
            .unwrap();
        assert_eq!(bgp.rows, expected_rows);
        assert_eq!(bgp.estimate.as_ref().unwrap().rows, expected_rows);
        fingerprints.push(paged.statistics().unwrap().fingerprint());
        orders.push(explanation.join_orders().to_vec());
    }
    assert!(orders[0][0].contains("reifies"));
    assert!(orders[1][0].contains("ordinary"));
    assert_ne!(fingerprints[0], fingerprints[1]);
}

#[test]
fn native_and_paged_statistics_plan_rare_class_before_the_common_predicate() {
    let native = statistics_plan_fixture(32);
    let paged =
        PagedDataset::from_provider(Arc::new(InMemoryPageProvider::new(vec![native.clone()])))
            .unwrap();
    let query = "SELECT * WHERE { ?r <http://example.org/statistics/ordinary> ?o . ?r a <http://example.org/statistics/RareClass> }";
    let engine = NativeSparqlEngine::new();
    for explanation in [
        engine.explain_query(&native, query, None).unwrap(),
        engine.explain_query_view(&paged, query, None).unwrap(),
    ] {
        assert!(explanation.join_orders()[0].contains("RareClass"));
        let bgp = explanation
            .ledger()
            .iter()
            .find(|node| node.label == "Bgp")
            .unwrap();
        assert_eq!(bgp.rows, 1);
        assert_eq!(bgp.estimate.as_ref().unwrap().rows, 1);
        assert!(explanation.statistics().iter().any(|input| {
            input.contains("row-input=Some(StatisticCount { value: 1, accuracy: Exact })")
        }));
    }
}

#[test]
fn paged_structural_statistics_include_targets_and_unbound_predicate_streams() {
    let native = statistics_plan_fixture(32);
    let paged =
        PagedDataset::from_provider(Arc::new(InMemoryPageProvider::new(vec![native.clone()])))
            .unwrap();
    let engine = NativeSparqlEngine::new();
    for (query, expected_rows, upper) in [
        (
            "SELECT * WHERE { ?r <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> <<( ?s <http://example.org/statistics/ordinary> ?o )>> }",
            32,
            true,
        ),
        (
            "SELECT * WHERE { ?r ?p <<( ?s <http://example.org/statistics/ordinary> ?o )>> }",
            32,
            true,
        ),
        (
            "SELECT * WHERE { <http://example.org/statistics/r0> <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> ?t }",
            1,
            true,
        ),
        (
            "SELECT * WHERE { ?r ?p <<( <http://example.org/statistics/r0> <http://example.org/statistics/ordinary> <http://example.org/statistics/object> )>> }",
            32,
            true,
        ),
        ("SELECT * WHERE { ?s ?p ?o }", 43, false),
    ] {
        for explanation in [
            engine.explain_query(&native, query, None).unwrap(),
            engine.explain_query_view(&paged, query, None).unwrap(),
        ] {
            let bgp = explanation
                .ledger()
                .iter()
                .find(|node| node.label == "Bgp")
                .unwrap();
            assert_eq!(bgp.rows, expected_rows);
            let estimate = bgp.estimate.as_ref().unwrap().rows;
            assert!((expected_rows..=43).contains(&estimate));
            assert_eq!(
                explanation
                    .statistics()
                    .iter()
                    .any(|record| { record.contains("accuracy: UpperBound") }),
                upper,
                "{query}: {:?}",
                explanation.statistics()
            );
        }
    }
}

/// Fixed work for external instruction counting. Both modes build and warm the
/// identical population; subtract control from query for each population/kind.
/// There is no timer, adaptive sampling or throughput claim in this probe.
#[test]
#[ignore = "explicit fixed-work instruction probe; requires population, iterations, kind and mode"]
fn statement_fixed_work_probe() {
    use std::hint::black_box;
    let population: usize = std::env::var("PURRDF_STATEMENT_PROBE_ROWS")
        .expect("set rows")
        .parse()
        .unwrap();
    let iterations: usize = std::env::var("PURRDF_STATEMENT_PROBE_ITERATIONS")
        .expect("set iterations")
        .parse()
        .unwrap();
    let kind = std::env::var("PURRDF_STATEMENT_PROBE_KIND")
        .expect("set target, components or annotations");
    let control = match std::env::var("PURRDF_STATEMENT_PROBE_MODE")
        .expect("set query or control")
        .as_str()
    {
        "query" => false,
        "control" => true,
        _ => panic!("mode must be query or control"),
    };
    assert!(population >= 4 && iterations > 0);
    let dataset = statement_claims(population);
    let engine = NativeSparqlEngine::new();
    let prepared =
        STATEMENT_RANGE_QUERIES.map(|(query, _)| engine.prepare_query(query, None).unwrap());
    for (index, query) in prepared.iter().enumerate() {
        let result = engine
            .query_prepared_view(dataset.as_ref(), query, &[], &QueryOptions::EMPTY)
            .unwrap();
        assert_eq!(
            row_count(&result),
            usize::try_from(STATEMENT_RANGE_QUERIES[index].1).unwrap()
        );
    }
    let target = dataset.reifiers().next().unwrap().1;
    assert_eq!(dataset.reifiers_of(target).count(), 1);
    let (query, expected) = match kind.as_str() {
        "target" => (None, 1),
        "components" => (Some(&prepared[0]), 2),
        "annotations" => (Some(&prepared[1]), 3),
        _ => panic!("kind must be target, components or annotations"),
    };
    let mut checksum = 0_usize;
    for _ in 0..iterations {
        let rows = if control {
            black_box(expected)
        } else if let Some(query) = query {
            let result = engine
                .query_prepared_view(
                    dataset.as_ref(),
                    black_box(query),
                    &[],
                    &QueryOptions::EMPTY,
                )
                .unwrap();
            row_count(black_box(&result))
        } else {
            dataset.reifiers_of(black_box(target)).count()
        };
        checksum = checksum.checked_add(black_box(rows)).unwrap();
    }
    assert_eq!(checksum, iterations.checked_mul(expected).unwrap());
    eprintln!(
        "rows={population} iterations={iterations} kind={kind} control={control} checksum={checksum}"
    );
}

#[test]
fn answer_cap_stops_the_scan_rather_than_materializing_everything() {
    // The claim under test is *prevention*, not truncation. A cap applied only at the root
    // produces exactly the same answer as a cap pushed into the scan — so an assertion on
    // the rows cannot tell the two apart, and every such assertion would still pass on a
    // build with no pushdown at all. What separates them is the work: a root-only cap
    // scans the whole store and discards, and a pushed one stops.
    //
    // Two observables, from two directions.

    // (1) The whole execution's cost, over two stores that differ only in size. Under the
    //     same cap the reported fuel must be IDENTICAL: a scan that stops at the ceiling
    //     cannot know how many quads it did not look at, while a scan that materialises
    //     everything charges once per quad and would report four times as much on the
    //     larger store.
    const CAP: u64 = 5;
    let engine = NativeSparqlEngine::new();
    // METERED engages every counter at a ceiling nothing can reach, then the cap replaces
    // the answer-row ceiling alone — so fuel is measured while the cap is the only thing
    // that can fire.
    let capped = QueryGovernors::METERED.with_max_answers(CAP);

    let mut spent = Vec::new();
    let mut first_rows = Vec::new();
    for edges in [WIDE_EDGES, WIDE_EDGES * 4] {
        let dataset = wide_fixture(edges);
        let outcome = engine
            .query_governed(&dataset, request(ALL_ROWS), &QueryOptions::EMPTY, &capped)
            .expect("a capped run is an outcome, not an error");
        let exhausted = outcome
            .exhausted()
            .unwrap_or_else(|| panic!("a cap of {CAP} below {edges} answers must trip"));
        assert_eq!(
            exhausted.tripped,
            TrippedGovernor::Budget {
                dimension: ResourceDimension::AnswerRows,
                limit: CAP,
                consumed: CAP + 1,
            },
            "the pushed ceiling is the cap PLUS ONE, precisely so the cap itself can still \
             tell an exactly-full answer from an overflowing one"
        );
        let certified = exhausted
            .partial
            .result()
            .expect("a bare BGP under a projection certifies its rows");
        assert_eq!(row_count(certified.result()), CAP as usize);
        assert!(certified.is_positional_prefix());
        first_rows.push(subjects(certified.result()));
        spent.push(exhausted.evidence.consumed_in(ResourceDimension::Fuel));

        // The scale the capped cost is being separated from: the same query over the same
        // store with nothing capped.
        let whole = engine
            .query_governed(
                &dataset,
                request(ALL_ROWS),
                &QueryOptions::EMPTY,
                &QueryGovernors::METERED,
            )
            .expect("a metered run completes");
        assert!(
            spent[spent.len() - 1] * 20 < whole.evidence().consumed_in(ResourceDimension::Fuel),
            "a capped run over {edges} edges spent {} fuel against an uncapped {}; the cap \
             is not reaching the scan",
            spent[spent.len() - 1],
            whole.evidence().consumed_in(ResourceDimension::Fuel)
        );
    }
    assert_eq!(
        spent[0], spent[1],
        "quadrupling the store changed what a capped query cost, so the scan is still \
         being materialised and cut at the root"
    );
    assert_eq!(
        first_rows[0], first_rows[1],
        "the pushdown must not change WHICH rows are the answer's first rows"
    );

    // (2) The ledger's own charge counts, per node. `LIMIT` is the same pushdown reached
    //     through query semantics rather than through an operational cap, and EXPLAIN
    //     reports what each node actually charged — so the `bgp-candidate-quad` column is
    //     a direct count of the candidate quads the scan examined.
    let dataset = wide_fixture(WIDE_EDGES);
    let limited = engine
        .explain_query(
            &dataset,
            "SELECT ?s ?o WHERE { ?s <http://example.org/p> ?o } LIMIT 5",
            None,
        )
        .expect("explain the limited query");
    let unlimited = engine
        .explain_query(&dataset, ALL_ROWS, None)
        .expect("explain the unlimited query");
    assert_eq!(
        candidate_quads(&unlimited),
        WIDE_EDGES as u64,
        "an unlimited scan examines every quad exactly once"
    );
    assert_eq!(
        candidate_quads(&limited),
        5,
        "`LIMIT 5` needs five candidate quads and must charge for five — not for the \
         {WIDE_EDGES} the store holds"
    );

    // And the answers agree, which is the guarantee the pushdown is not allowed to buy
    // performance with: the limited plan's rows are the unlimited plan's first rows.
    let unlimited_rows = engine
        .query_governed(
            &dataset,
            request(ALL_ROWS),
            &QueryOptions::EMPTY,
            &QueryGovernors::UNBOUNDED,
        )
        .expect("the unlimited query");
    let GovernedOutcome::Complete { result, .. } = &unlimited_rows else {
        panic!("nothing is bounded, so it completes: {unlimited_rows:?}");
    };
    let limited_rows = engine
        .query_governed(
            &dataset,
            request("SELECT ?s ?o WHERE { ?s <http://example.org/p> ?o } LIMIT 5"),
            &QueryOptions::EMPTY,
            &QueryGovernors::UNBOUNDED,
        )
        .expect("the limited query");
    let GovernedOutcome::Complete {
        result: limited_result,
        ..
    } = &limited_rows
    else {
        panic!("nothing is bounded, so it completes: {limited_rows:?}");
    };
    let (SparqlResult::Solutions { rows: all, .. }, SparqlResult::Solutions { rows: five, .. }) =
        (result, limited_result)
    else {
        panic!("both are SELECTs");
    };
    assert_eq!(five.len(), 5);
    assert_eq!(
        &all[..5],
        &five[..],
        "a stopped scan must return the same rows a full scan's first five were"
    );
}

// ---------------------------------------------------------------------------
// Admission: the refusal that happens before the first charge
// ---------------------------------------------------------------------------

#[test]
fn bookkeeping_cell_limit_retains_saturated_forecast_refusal() {
    let mut query = String::from("SELECT * WHERE { ");
    for index in 0..22 {
        use std::fmt::Write;
        write!(query, "?s{index} <http://example.org/p> ?o{index} . ").expect("write query");
    }
    query.push('}');
    // The disjoint product estimate saturates. Fuel zero also ensures that an
    // accidentally missing admission check could never materialize this product.
    let outcome = NativeSparqlEngine::new()
        .query_governed(
            &fixture(),
            request(&query),
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED.with_fuel(0),
        )
        .expect("a forecast refusal is an outcome");
    assert_eq!(
        outcome.tripped(),
        Some(TrippedGovernor::Refused {
            dimension: ResourceDimension::IntermediateCells,
            limit: u64::MAX - 1,
            estimate: u64::MAX,
        })
    );
    for &dimension in ResourceDimension::ALL {
        assert_eq!(outcome.evidence().consumed_in(dimension), 0);
    }
    assert_eq!(
        row_count(
            outcome
                .exhausted()
                .expect("refused")
                .partial
                .result()
                .expect("empty certain answer")
                .result()
        ),
        0
    );
}

#[test]
fn admission_refuses_an_estimated_ceiling_breach_before_evaluating() {
    let engine = NativeSparqlEngine::new();
    let dataset = fixture();

    // A ceiling the cost model already predicts this plan will breach. Nothing is
    // evaluated: the refusal is decided from the plan and the dataset's statistics alone.
    let refused = engine
        .query_governed(
            &dataset,
            request(ALL_ROWS),
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED.with_max_intermediate_cells(1),
        )
        .expect("a refusal is an outcome, not an error");
    let exhausted = refused
        .exhausted()
        .expect("the estimate exceeds the ceiling, so the plan is refused");

    // The trip NAMES the governor, and names it as a refusal: the payload is an
    // `estimate`, never a `consumed`. That distinction is the whole type.
    let TrippedGovernor::Refused {
        dimension,
        limit,
        estimate,
    } = exhausted.tripped
    else {
        panic!(
            "an admission decision must be reported as a refusal, not as a measured \
             ceiling crossing: {:?}",
            exhausted.tripped
        );
    };
    assert_eq!(dimension, ResourceDimension::IntermediateCells);
    assert_eq!(limit, 1);
    assert!(estimate > limit, "a refusal only fires above the ceiling");
    assert_eq!(
        exhausted.tripped.label(),
        "cardinality-admission-refused",
        "the label distinguishes a refusal from the same dimension's exhausted budget"
    );
    assert!(
        exhausted.tripped.to_string().contains("estimated"),
        "the prose must say ESTIMATED: {}",
        exhausted.tripped
    );

    // BEFORE evaluating. Every counter is engaged (METERED), so a single charge anywhere
    // would show up — and none did.
    for &dimension in ResourceDimension::ALL {
        assert_eq!(
            exhausted.evidence.consumed_in(dimension),
            0,
            "a refused query consumed {dimension:?}, so something ran after all"
        );
    }
    // It never claims completeness, and what it hands back is the honest statement about a
    // query that did not run: a certified lower bound over nothing.
    assert!(!refused.is_complete());
    let certified = exhausted
        .partial
        .result()
        .expect("the empty lower bound is still a bound");
    assert_eq!(row_count(certified.result()), 0);
    assert!(certified.is_positional_prefix());

    // Deterministic: same query, same data, same ceiling — same decision, every time.
    for attempt in 1..8 {
        let again = engine
            .query_governed(
                &dataset,
                request(ALL_ROWS),
                &QueryOptions::EMPTY,
                &QueryGovernors::METERED.with_max_intermediate_cells(1),
            )
            .expect("a refusal is an outcome");
        assert_eq!(
            again.tripped(),
            Some(exhausted.tripped),
            "attempt {attempt} reached a different admission decision"
        );
    }
    // …and monotone in the ceiling: raised above the estimate, the same plan is admitted
    // and completes. A refusal costs a caller an answer they could have had; it can never
    // hand them a wrong one.
    let admitted = engine
        .query_governed(
            &dataset,
            request(ALL_ROWS),
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED.with_max_intermediate_cells(estimate),
        )
        .expect("an admitted run");
    assert!(
        admitted.is_complete(),
        "the ceiling is inclusive at admission too: estimate == limit is admitted"
    );

    // Admission governs every query form. Graph-producing refusals retain the graph shape;
    // ASK withholds its empty materialization because `false` would be a settled negative
    // answer rather than a useful representation of an empty witness lower bound.
    for query in [
        "ASK { ?s <http://example.org/p> ?o }",
        "CONSTRUCT { ?s <http://example.org/q> ?o } \
         WHERE { ?s <http://example.org/p> ?o }",
        "DESCRIBE ?s WHERE { ?s <http://example.org/p> ?o }",
    ] {
        let outcome = engine
            .query_governed(
                &dataset,
                request(query),
                &QueryOptions::EMPTY,
                &QueryGovernors::METERED.with_max_intermediate_cells(1),
            )
            .expect("a refusal is an outcome");
        let refused = outcome
            .exhausted()
            .unwrap_or_else(|| panic!("{query}: the same plan must be refused"));
        assert!(
            matches!(refused.tripped, TrippedGovernor::Refused { .. }),
            "{query}: {:?}",
            refused.tripped
        );
        match (query.starts_with("ASK"), &refused.partial) {
            (true, PartialAnswers::Unknown(barrier)) => {
                assert_eq!(barrier.operator(), "ask-unsettled");
            }
            (false, PartialAnswers::Certain(empty)) => {
                let SparqlResult::Graph(graph) = empty.result() else {
                    panic!("{query}: a refusal must retain its graph result arm");
                };
                assert_eq!(statement_count(graph), 0, "{query}: nothing ran");
            }
            (_, other) => panic!("{query}: unexpected refusal certificate: {other:?}"),
        }
    }

    // A REFUSAL and an OBSERVED TRIP in the same dimension must be distinguishable, or the
    // refusal would be free to masquerade as a measurement. A property path is the case
    // that separates them: it is not a basic graph pattern, so the cost model produces no
    // estimate for it — the plan is admitted, and the live cell meter then observes the
    // bag that really materialised and reports a `Budget` crossing carrying a `consumed`.
    let observed = engine
        .query_governed(
            &dataset,
            request("SELECT ?s ?o WHERE { ?s <http://example.org/p>+ ?o }"),
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED.with_max_intermediate_cells(1),
        )
        .expect("an observed trip is an outcome");
    let observed = observed
        .exhausted()
        .expect("the path's real bag exceeds a ceiling of one");
    let TrippedGovernor::Budget {
        dimension: observed_dimension,
        consumed,
        ..
    } = observed.tripped
    else {
        panic!(
            "a ceiling crossed by a MEASUREMENT must be reported as a budget, not as a \
             refusal: {:?}",
            observed.tripped
        );
    };
    assert_eq!(observed_dimension, ResourceDimension::IntermediateCells);
    assert!(consumed > 1);
    assert_eq!(observed.tripped.label(), "cardinality-exhausted");
    assert_ne!(
        observed.tripped.label(),
        exhausted.tripped.label(),
        "one dimension, two verdicts, two labels: a caller must be able to tell a plan \
         that was predicted to be too big from one that was measured to be"
    );
    assert!(
        observed.evidence.consumed_in(ResourceDimension::Fuel) > 0,
        "an observed trip ran; that is what makes it an observation"
    );
}

// ---------------------------------------------------------------------------
// EXPLAIN: the per-node ledger
// ---------------------------------------------------------------------------

#[test]
fn explain_reports_a_deterministic_per_node_ledger() {
    let engine = NativeSparqlEngine::new();
    let dataset = fixture();
    // A plan with several distinct node kinds, one of which is a two-pattern BGP so the
    // cost planner produces both a join order and a cardinality estimate.
    let query = "SELECT DISTINCT ?s ?n WHERE { \
                 ?s <http://example.org/p> ?o . ?s <http://example.org/n> ?n \
                 FILTER(?n != <http://example.org/absent>) } ORDER BY ?s";

    let first = engine
        .explain_query(&dataset, query, None)
        .expect("explain the query");
    // Byte-identical across runs. A frozen corpus pins this text, so any clock read, any
    // address, and any hash-map iteration in the rendering would surface here.
    let rendered = first.render();
    for attempt in 1..8 {
        let again = engine
            .explain_query(&dataset, query, None)
            .expect("explain the query again");
        assert_eq!(
            again.render(),
            rendered,
            "attempt {attempt} rendered a different explanation for the same query, data \
             and build"
        );
    }
    // A second engine, with a cold plan cache, renders the same bytes: the explanation is
    // a function of the query and the data, never of the engine's history.
    assert_eq!(
        NativeSparqlEngine::new()
            .explain_query(&dataset, query, None)
            .expect("explain from a cold engine")
            .render(),
        rendered,
        "a cold engine explained the same query differently"
    );

    // The profile the cost was priced under travels with it, because a cost without one is
    // not comparable across builds.
    let profile = first.profile();
    assert_eq!(profile.id, GOVERNOR_PROFILE_ID);
    assert_eq!(profile.version, GOVERNOR_PROFILE_VERSION);
    assert_eq!(profile.digest, *GOVERNOR_PROFILE_DIGEST);
    assert_eq!(profile.stop_poll_fuel, STOP_POLL_FUEL);
    assert!(rendered.contains(GOVERNOR_PROFILE_ID));
    assert!(rendered.contains(&format!("v{GOVERNOR_PROFILE_VERSION}")));
    assert!(rendered.contains(&*GOVERNOR_PROFILE_DIGEST));
    assert!(rendered.contains(&STOP_POLL_FUEL.to_string()));
    // The schedule itself is rendered, so a reader can price the ledger's fuel column
    // without knowing this build.
    for (label, _) in CHARGE_SCHEDULE {
        assert!(
            rendered.contains(label),
            "the rendered schedule omits the charge point {label}"
        );
    }

    // The ledger is per node, in the plan's pre-order, with no gaps and no repeats.
    let ledger = first.ledger();
    assert!(ledger.len() >= 4, "expected a multi-node plan: {ledger:?}");
    for (position, node) in ledger.iter().enumerate() {
        assert_eq!(node.ordinal, position, "ordinals are positional");
        assert_ne!(node.label, "");
    }
    assert_eq!(ledger[0].depth, 0, "the first node is the plan root");

    // The ledger DECOMPOSES the evidence: its fuel column sums to exactly the total the
    // evidence reports. A decomposition that did not add up would be a decomposition of
    // some other number.
    let ledger_fuel: u64 = ledger.iter().map(NodeCharges::fuel_total).sum();
    assert_eq!(
        ledger_fuel,
        first.evidence().consumed_in(ResourceDimension::Fuel),
        "the per-node fuel column must sum to the execution's fuel total"
    );
    assert!(ledger_fuel > 0, "the explained run must actually have run");

    // Estimated versus actual, wherever the cost planner produced a number. That pairing is
    // the only thing that makes the estimator's error observable at all.
    let estimated: Vec<_> = ledger
        .iter()
        .filter_map(|node| node.estimate.as_ref().map(|estimate| (node, estimate)))
        .collect();
    assert!(
        !estimated.is_empty(),
        "a two-pattern BGP must carry the planner's prediction: {ledger:?}"
    );
    for (node, estimate) in &estimated {
        assert!(estimate.columns > 0, "a BGP with variables has columns");
        assert!(
            estimate.peak_rows >= estimate.rows,
            "the peak of a running estimate is at least its last value"
        );
        assert_eq!(
            estimate.peak_cells(),
            estimate.peak_rows.saturating_mul(estimate.columns)
        );
        assert!(
            rendered.contains(&format!(
                "estimated-rows={} actual-rows={}",
                estimate.rows, node.rows
            )),
            "the rendering must print the prediction beside what materialised"
        );
        // `rows` sums every commit to this node's ledger line (its total output across
        // however many times it was invoked); `cells` keeps only the largest single
        // commit (the peak one materialized bag ever held — see
        // `ChargeLedger::record_cells`'s doc). A node invoked exactly once therefore
        // shows `cells == rows * columns` exactly; a node invoked several times (a BGP
        // under `LATERAL`, invoked once per left row) can show `cells < rows * columns`
        // whenever more than one invocation committed a nonzero row. Both are sound:
        // the peak of several nonnegative numbers is never more than their sum. What
        // must NEVER happen is `cells` exceeding that bound — that would mean some
        // commit's cells were not `columns`-wide, i.e. `rows` and `cells` on this line
        // describe two different row sets rather than the same one.
        assert!(
            node.cells <= node.rows.saturating_mul(estimate.columns),
            "cells={} must not exceed rows={} * columns={} for {node:?}",
            node.cells,
            node.rows,
            estimate.columns
        );
    }

    // The join orders the API returned before the ledger existed are still there, unmoved.
    assert_eq!(
        first.join_orders().len(),
        2,
        "a two-pattern BGP contributes two ordered pattern strings: {:?}",
        first.join_orders()
    );

    // Explaining does not bound the query: `METERED` reaches no ceiling, so the run the
    // explanation describes is the run a caller would get.
    assert!(first.evidence().is_complete(), "{:?}", first.evidence());
}

/// A `LATERAL` right operand's per-row substituted copy must keep its OWN ledger
/// identity. Without that, EVERY charge inside a `LATERAL`'s per-row substituted
/// evaluation folds into the `LATERAL` node itself: a real plan node underneath it (here,
/// the RHS `Bgp`) prints `actual-rows=0` next to a nonzero planner estimate — a FALSE ZERO
/// on a node that did real work — while `LATERAL`'s own `rows=` becomes the sum of every
/// substituted copy's work rather than the join's true output cardinality. The
/// pre-existing `explain_reports_a_deterministic_per_node_ledger` test above cannot catch
/// that: it only checks that the ledger's fuel column SUMS to the evidence's fuel total,
/// an invariant that is exactly as true under misattribution as without it (addition
/// commutes; a unit charged to the wrong node still adds up to the same total). This test
/// checks per-node counters instead.
///
/// The fixture is deliberately tiny so every number below is hand-computable:
///
/// - `:a :p :oa`, `:a :label "hit"`, `:b :p :ob` (`:b` has no `:label`).
/// - `?s :p ?o LATERAL { ?s :label ?l }`: the left `Bgp` produces 2 rows (`:a`, `:b`); the
///   right `Bgp` (`?s :label ?l`) is Values-Insertion'd (SEP-0007's `Replace`
///   mechanism joins the outer `?s` binding in as a `VALUES` row rather than rewriting the
///   leaf's own — still unconstrained — terms), so it is invoked ONCE PER LEFT ROW and,
///   each time, scans the WHOLE dataset for `?s :label ?l` (one match, `(:a, "hit")`)
///   before the joined `VALUES` row narrows it:
///   - left row `:a`: the unconstrained scan finds `(:a, "hit")` (1 candidate quad, 1 raw
///     row); `VALUES{?s=:a}` is compatible, so the per-row result is 1 row.
///   - left row `:b`: the SAME unconstrained scan again finds `(:a, "hit")` (1 candidate
///     quad, 1 raw row); `VALUES{?s=:b}` is INCOMPATIBLE with subject `:a`, so the
///     per-row result is 0 rows.
///   - `LATERAL`'s true output is therefore exactly 1 row (`:a`'s).
///
/// The right `Bgp`'s own ledger line carries: 2 node visits for the leaf itself
/// (`algebra-node-entry`), plus 2 more for the synthetic `Join`/`Values` wrapper Values
/// Insertion adds (mapped to the SAME source as the leaf — see
/// `crate::expr::SubstitutionSource`'s doc, not in this crate's public surface, for why),
/// plus 2 more for the `Values` node itself = 6; 2 candidate quads (only the leaf charges
/// this point). Every one of those visits' committed-row FUEL still lands here too — 2
/// (the leaf's own raw output) + 1 (the synthetic `Join` wrapper's narrowed output — `:a`'s
/// row only) + 2 (the synthetic `Values` node's own always-one-row-per-invocation output)
/// = 5 units of `committed-output-row` fuel — because that work genuinely happened and
/// this node is the only real one it can be charged against (fuel's sum-to-total invariant
/// needs it to land somewhere).
///
/// The `rows`/`cells` LEDGER COLUMNS, though, count only the node whose own output IS this
/// `Bgp`'s true output for a given left row: the synthetic `Join` wrapper — never the
/// leaf's own unconstrained re-scan, and never the `Values` table's own always-one-row
/// bookkeeping. Both of those are pre-narrowing scaffolding, not this node's output. So
/// `rows` is exactly the `Join`'s own narrowed output summed across invocations: `1` (`:a`)
/// `+ 0` (`:b`) `= 1` — which lands beside `estimated-rows=1`, a perfect match, because the
/// two now measure the SAME quantity: this `Bgp`'s constrained (post-`LATERAL`-injection)
/// output. Before this fix `rows` was `5` — the false composite the doc above's fuel
/// paragraph describes — printed beside the SAME `estimated-rows=1`, a ~5x apparent miss
/// on an estimator that was actually exact.
#[test]
fn ledger_attributes_lateral_rhs_work_to_the_rhs_nodes() {
    let mut builder = RdfDatasetBuilder::new();
    let p = builder.intern_iri("http://example.org/p").unwrap();
    let label = builder.intern_iri("http://example.org/label").unwrap();
    let a = builder.intern_iri("http://example.org/a").unwrap();
    let b = builder.intern_iri("http://example.org/b").unwrap();
    let oa = builder.intern_iri("http://example.org/oa").unwrap();
    let ob = builder.intern_iri("http://example.org/ob").unwrap();
    let hit = builder.intern_literal(RdfLiteral::simple("hit")).unwrap();
    builder.push_quad(a, p, oa, None).unwrap();
    builder.push_quad(a, label, hit, None).unwrap();
    builder.push_quad(b, p, ob, None).unwrap();
    let dataset = builder.freeze().expect("freeze the mini LATERAL fixture");

    let engine = NativeSparqlEngine::new();
    let query =
        "PREFIX : <http://example.org/> SELECT * WHERE { ?s :p ?o LATERAL { ?s :label ?l } }";
    let explanation = engine
        .explain_query(&dataset, query, None)
        .expect("explain the query");
    let ledger = explanation.ledger();
    assert_eq!(
        ledger.len(),
        4,
        "expected exactly Project, Lateral, left Bgp, right Bgp: {ledger:?}"
    );
    assert_eq!(ledger[0].label, "Project");
    assert_eq!(ledger[1].label, "Lateral");
    assert_eq!(ledger[2].label, "Bgp");
    assert_eq!(ledger[3].label, "Bgp");

    let lateral = &ledger[1];
    assert_eq!(
        lateral.rows, 1,
        "LATERAL's own row count must be its TRUE output cardinality (:a's one row), not \
         the sum of every substituted copy's own work: {ledger:?}"
    );
    assert_eq!(lateral.fuel_at(ChargePoint::AlgebraNodeEntry), 1);
    assert_eq!(lateral.fuel_at(ChargePoint::CommittedOutputRow), 1);

    let left_bgp = &ledger[2];
    assert_eq!(
        left_bgp.rows, 2,
        "the left Bgp's own two rows (:a, :b): {ledger:?}"
    );
    assert_eq!(left_bgp.fuel_at(ChargePoint::BgpCandidateQuad), 2);

    let rhs_bgp = &ledger[3];
    // The false zero this test exists to catch: before the fix, EVERY one of these
    // counters read 0 on this exact node, next to a nonzero planner estimate
    // (`estimated-rows=1 actual-rows=0`).
    assert!(
        rhs_bgp.rows > 0,
        "the RHS Bgp did real work (invoked twice) and must not report a false zero: \
         {ledger:?}"
    );
    let rhs_estimate = rhs_bgp
        .estimate
        .as_ref()
        .expect("a Bgp under LATERAL still carries a planner estimate");
    assert_eq!(rhs_estimate.rows, 1);
    assert_eq!(
        rhs_bgp.fuel_at(ChargePoint::BgpCandidateQuad),
        2,
        "one candidate quad per invocation — the leaf is unconstrained by Values \
         Insertion's design (see this test's doc): {ledger:?}"
    );
    assert_eq!(
        rhs_bgp.fuel_at(ChargePoint::AlgebraNodeEntry),
        6,
        "2 leaf visits + 2 synthetic-Join-wrapper visits + 2 synthetic-Values visits: \
         {ledger:?}"
    );
    assert_eq!(
        rhs_bgp.fuel_at(ChargePoint::CommittedOutputRow),
        5,
        "committed-output-row FUEL still sums every visit's rows — 2 (leaf) + 1 (Join) \
         + 2 (Values) — because that work happened and this is the only real node it can \
         be charged against; only the LEDGER's rows/cells columns (checked below) stop \
         double- and triple-counting it: {ledger:?}"
    );
    assert_eq!(
        rhs_bgp.rows, 1,
        "the ledger's `rows` column now measures ONLY the synthetic Join wrapper's \
         narrowed output (1 for :a + 0 for :b), the SAME quantity the planner estimated \
         — not the leaf's own unconstrained re-scan or the Values table's own \
         one-row-per-invocation bookkeeping, both of which are pre-narrowing scaffolding \
         rather than this node's true output: {ledger:?}"
    );
    assert_eq!(
        rhs_bgp.rows, rhs_estimate.rows,
        "estimate and actual now measure the same quantity — this Bgp's constrained, \
         post-LATERAL-injection output — so a correctly-sized estimator prints as a \
         match rather than an apparent miss: {ledger:?}"
    );
    assert_eq!(
        rhs_bgp.cells,
        rhs_bgp.rows * rhs_estimate.columns,
        "exactly one invocation (:a's) committed a nonzero Join output, so the peak \
         single-bag cell count and the summed row count agree here: {ledger:?}"
    );

    // The adversary's invariant, swept over every line: `cells` (the largest single
    // commit) can never exceed `rows` (the sum of every commit) times the node's own
    // schema width, on every node the planner sized — and a node with zero committed
    // rows can never report nonzero cells regardless. A violation would mean `rows` and
    // `cells` on the SAME line describe two different row sets, exactly the
    // self-contradiction ("rows=19 cells=8") this fix exists to close.
    for node in ledger {
        if let Some(estimate) = &node.estimate {
            assert!(
                node.cells <= node.rows.saturating_mul(estimate.columns),
                "cells={} must not exceed rows={} * columns={} for {node:?}",
                node.cells,
                node.rows,
                estimate.columns
            );
        }
        assert!(
            node.rows > 0 || node.cells == 0,
            "a node with zero committed rows cannot report nonzero cells: {node:?}"
        );
    }

    // The pre-existing invariant still holds — a decomposition that did not add up would
    // be a decomposition of some other number — but, as this test's doc explains, it alone
    // cannot distinguish correct attribution from this exact bug.
    let ledger_fuel: u64 = ledger.iter().map(NodeCharges::fuel_total).sum();
    assert_eq!(
        ledger_fuel,
        explanation.evidence().consumed_in(ResourceDimension::Fuel),
        "the per-node fuel column must still sum to the execution's fuel total"
    );

    // Determinism: the cursor-mapping mechanism this fix adds is internal, address-keyed
    // bookkeeping; nothing address-derived may leak into the rendered explanation.
    let rendered = explanation.render();
    assert_eq!(
        engine
            .explain_query(&dataset, query, None)
            .expect("explain again")
            .render(),
        rendered,
        "identical query and data must render byte-identical explain output"
    );
}

/// The one-level-deeper recurrence of the bug
/// [`ledger_attributes_lateral_rhs_work_to_the_rhs_nodes`] fixes: a `LATERAL` nested inside
/// another `LATERAL`'s per-row substituted copy.
///
/// The inner window's substitution walk substitutes the OUTER window's already
/// Values-Insertion-wrapped subtree (`Join(leaf, Values{…})`, see that test's doc), and the
/// inner walk's generic recursion re-copies every node in it — the leaf, the `Values` table,
/// AND the outer `Join` wrapper — exactly as if each were fresh, unrelated source material.
/// Considered only against the inner window's own local attribution rule, each re-copy looks
/// like an independent node with its own claim to count rows, and before this fix all three
/// DID count: the innermost `Bgp`'s `rows` became a fourfold-inflated composite of three
/// different synthetic nodes' outputs printed beside a per-invocation estimate that was
/// exact. See `crate::expr::SubstitutionSource`'s doc (not in this crate's public surface)
/// for the cross-window arbitration that fixes it: within one substitution window, for each
/// real plan ordinal, only the FIRST (topmost) synthesized node this window mints keeps its
/// local `counts_rows: true`; every further one this window mints for the same real ordinal —
/// including one re-copied from an enclosing window's already-wrapped subtree — is forced
/// `false`.
///
/// The fixture is `ledger_attributes_lateral_rhs_work_to_the_rhs_nodes`'s shape, one level
/// deeper, still small enough that every number below is hand-computable:
///
/// - `:a :p :oa`, `:a :label "a1"`, `:a :label "a2"`, `:a :q :c` — `:b :p :ob`, `:b :label
///   "b1"`, `:b :label "b2"` (`:b` has no `:q` fact).
/// - `?s :p ?o LATERAL { ?s :label ?l LATERAL { ?s :q ?c } }`: the outer `Bgp` (`?s :p ?o`)
///   produces 2 rows (`:a`, `:b`). The middle `Bgp` (`?s :label ?l`) is invoked once per
///   OUTER row and produces 2 rows each time (`:a`'s two labels, then `:b`'s two labels) —
///   4 invocations of the innermost `Bgp` (`?s :q ?c`) in total: 2 with `?s = :a`, 2 with
///   `?s = :b`. Each `:a`-invocation matches `(:a, :q, :c)` (1 row); each `:b`-invocation
///   matches nothing (`:b` has no `:q` fact, 0 rows). The innermost `Bgp`'s TRUE constrained
///   output, summed over all 4 invocations, is therefore exactly `1 + 1 + 0 + 0 = 2` — the
///   SAME per-invocation shape `ledger_attributes_lateral_rhs_work_to_the_rhs_nodes` already
///   gets right one level up, which is what makes this a regression test for the recurrence
///   rather than a new bug.
#[test]
fn ledger_attributes_nested_lateral_rhs_rows_to_the_true_output() {
    let mut builder = RdfDatasetBuilder::new();
    let p = builder.intern_iri("http://example.org/p").unwrap();
    let label = builder.intern_iri("http://example.org/label").unwrap();
    let q = builder.intern_iri("http://example.org/q").unwrap();
    let a = builder.intern_iri("http://example.org/a").unwrap();
    let b = builder.intern_iri("http://example.org/b").unwrap();
    let oa = builder.intern_iri("http://example.org/oa").unwrap();
    let ob = builder.intern_iri("http://example.org/ob").unwrap();
    let c = builder.intern_iri("http://example.org/c").unwrap();
    let a1 = builder.intern_literal(RdfLiteral::simple("a1")).unwrap();
    let a2 = builder.intern_literal(RdfLiteral::simple("a2")).unwrap();
    let b1 = builder.intern_literal(RdfLiteral::simple("b1")).unwrap();
    let b2 = builder.intern_literal(RdfLiteral::simple("b2")).unwrap();
    builder.push_quad(a, p, oa, None).unwrap();
    builder.push_quad(a, label, a1, None).unwrap();
    builder.push_quad(a, label, a2, None).unwrap();
    builder.push_quad(a, q, c, None).unwrap();
    builder.push_quad(b, p, ob, None).unwrap();
    builder.push_quad(b, label, b1, None).unwrap();
    builder.push_quad(b, label, b2, None).unwrap();
    let dataset = builder.freeze().expect("freeze the nested-LATERAL fixture");

    let engine = NativeSparqlEngine::new();
    let query = "PREFIX : <http://example.org/> SELECT * WHERE { \
                 ?s :p ?o LATERAL { ?s :label ?l LATERAL { ?s :q ?c } } }";
    let explanation = engine
        .explain_query(&dataset, query, None)
        .expect("explain the query");
    let ledger = explanation.ledger();
    assert_eq!(
        ledger.len(),
        6,
        "expected Project, outer Lateral, outer-left Bgp, inner Lateral, inner-left Bgp, \
         innermost Bgp: {ledger:?}"
    );
    assert_eq!(ledger[0].label, "Project");
    assert_eq!(ledger[1].label, "Lateral");
    assert_eq!(ledger[2].label, "Bgp");
    assert_eq!(ledger[3].label, "Lateral");
    assert_eq!(ledger[4].label, "Bgp");
    assert_eq!(ledger[5].label, "Bgp");

    // Every pinned value below was independently confirmed against the release CLI's
    // `--explain` output over the equivalent fixture before being written here.
    let outer_lateral = &ledger[1];
    assert_eq!(
        outer_lateral.rows, 2,
        "the outer LATERAL's true output — :a's 2 rows, :b's 0 — is untouched by the inner \
         window's arbitration: {ledger:?}"
    );

    let outer_left_bgp = &ledger[2];
    assert_eq!(
        outer_left_bgp.rows, 2,
        "the outer left Bgp's own two rows: {ledger:?}"
    );
    let outer_left_estimate = outer_left_bgp
        .estimate
        .as_ref()
        .expect("a Bgp carries a planner estimate");
    assert_eq!(outer_left_estimate.rows, 2);
    assert_eq!(outer_left_bgp.rows, outer_left_estimate.rows);

    let inner_lateral = &ledger[3];
    assert_eq!(
        inner_lateral.rows, 2,
        "the inner LATERAL's true output, summed across its 2 outer-row invocations \
         (2 for :a, 0 for :b): {ledger:?}"
    );

    let inner_left_bgp = &ledger[4];
    assert_eq!(
        inner_left_bgp.rows, 4,
        "the inner left Bgp's own output summed across its 2 invocations (2 labels each \
         for :a and :b): {ledger:?}"
    );
    let inner_left_estimate = inner_left_bgp
        .estimate
        .as_ref()
        .expect("a Bgp carries a planner estimate");
    assert_eq!(inner_left_estimate.rows, 4);
    assert_eq!(inner_left_bgp.rows, inner_left_estimate.rows);

    let innermost_bgp = &ledger[5];
    let innermost_estimate = innermost_bgp
        .estimate
        .as_ref()
        .expect("a Bgp under a nested LATERAL still carries a planner estimate");
    assert_eq!(
        innermost_estimate.rows, 1,
        "the per-invocation estimate is unaffected by the fix: {ledger:?}"
    );
    // The false inflation this test exists to catch: before the fix, this line read
    // `rows=4` (fourfold the true value) beside the SAME `estimated-rows=1` — a real Bgp
    // whose planner estimate was exact rendering as an apparent 4x miss.
    assert_eq!(
        innermost_bgp.rows, 2,
        "the innermost Bgp's TRUE constrained output, summed over all 4 invocations \
         (1 + 1 + 0 + 0), is 2 — not a composite of the outer window's re-copied leaf, \
         `VALUES` table, and `Join` wrapper: {ledger:?}"
    );
    assert_eq!(
        innermost_bgp.cells, 2,
        "exactly two invocations (both :a's) committed a nonzero row, and neither exceeds \
         one row, so the peak single-bag cell count equals the summed row count here: \
         {ledger:?}"
    );

    // The adversary's invariant strengthened: `cells <= rows * columns` alone cannot catch
    // row inflation (inflating `rows` only loosens that bound), so the pins above — not
    // this sweep — are what actually catches the regression. The sweep still holds and is
    // worth keeping as a general cross-check.
    for node in ledger {
        if let Some(estimate) = &node.estimate {
            assert!(
                node.cells <= node.rows.saturating_mul(estimate.columns),
                "cells={} must not exceed rows={} * columns={} for {node:?}",
                node.cells,
                node.rows,
                estimate.columns
            );
        }
        assert!(
            node.rows > 0 || node.cells == 0,
            "a node with zero committed rows cannot report nonzero cells: {node:?}"
        );
    }

    // Fuel attribution is untouched by this fix: every unit charged during every
    // substituted evaluation, at every nesting depth, still lands on the one real node it
    // was charged against, and the ledger's fuel column still sums to the evidence total.
    let ledger_fuel: u64 = ledger.iter().map(NodeCharges::fuel_total).sum();
    assert_eq!(
        ledger_fuel,
        explanation.evidence().consumed_in(ResourceDimension::Fuel),
        "the per-node fuel column must still sum to the execution's fuel total"
    );

    // Determinism: the construction-time arbitration this fix adds is internal,
    // address-keyed bookkeeping; nothing address-derived may leak into the rendered
    // explanation.
    let rendered = explanation.render();
    assert_eq!(
        engine
            .explain_query(&dataset, query, None)
            .expect("explain again")
            .render(),
        rendered,
        "identical query and data must render byte-identical explain output"
    );
}

// ---------------------------------------------------------------------------
// The cap over a graph-producing form
// ---------------------------------------------------------------------------

/// Assert the inclusive cap boundary over a graph-producing `query`: a cap equal to the
/// answer's statement count completes, and one below it trips with the graph truncated to
/// exactly the cap.
///
/// The denomination under test is **output statements**, which is what the cap counts for a
/// form whose answer *is* a graph — see `construct::commit_answer_triples`. Solution rows
/// would be the wrong meter: one `CONSTRUCT` row can instantiate a whole template, and a
/// `DESCRIBE` of one bound subject can pull in that subject's entire description.
fn assert_graph_cap_boundary(query: &str) -> usize {
    let complete = governed(query, &QueryGovernors::METERED);
    let GovernedOutcome::Complete { result, .. } = &complete else {
        panic!("METERED bounds nothing: {complete:?}");
    };
    let size = statement_count(graph_of(result));
    assert!(size > 1, "{query}: the fixture must produce a real graph");

    // cap == size: complete. Ceilings are inclusive everywhere in this engine.
    let at_the_cap = governed(
        query,
        &QueryGovernors::UNBOUNDED.with_max_answers(size as u64),
    );
    let GovernedOutcome::Complete {
        result, evidence, ..
    } = &at_the_cap
    else {
        panic!("{query}: cap == size must be complete: {at_the_cap:?}");
    };
    assert_eq!(statement_count(graph_of(result)), size);
    assert!(evidence.is_complete());
    assert_eq!(
        evidence.consumed_in(ResourceDimension::AnswerRows),
        size as u64,
        "{query}: the cap is charged once per output statement"
    );

    // cap == size - 1: exhausted, at the same boundary a SELECT trips at.
    let one_below = governed(
        query,
        &QueryGovernors::UNBOUNDED.with_max_answers(size as u64 - 1),
    );
    let (tripped, partial, _) = exhausted(&one_below);
    assert_eq!(
        tripped,
        TrippedGovernor::Budget {
            dimension: ResourceDimension::AnswerRows,
            limit: size as u64 - 1,
            consumed: size as u64,
        },
        "{query}: cap == size - 1 trips on the statement that would have exceeded it"
    );
    // `into_result` twice: the caller who wants the truncated graph itself, taking it out
    // of the certificate rather than borrowing through it.
    let certified = partial
        .clone()
        .into_result()
        .unwrap_or_else(|| panic!("{query}: the admitted prefix is certified"));
    assert!(partial.is_certain());
    assert!(
        certified.is_positional_prefix(),
        "{query}: the truncated graph is the complete graph's first statements, in the \
         frozen canonical order, so raising the cap returns these same statements first"
    );
    let truncated = certified.into_result();
    assert_eq!(
        statement_count(graph_of(&truncated)),
        size - 1,
        "{query}: the cap admits exactly its own count of statements"
    );
    size
}

#[test]
fn the_answer_cap_governs_construct_output_triples_at_the_same_inclusive_boundary() {
    // A one-row-to-one-triple template, so the boundary is legible: `EDGES` solutions
    // become `EDGES` statements.
    let flat = assert_graph_cap_boundary(
        "CONSTRUCT { ?s <http://example.org/q> ?o } WHERE { ?s <http://example.org/p> ?o }",
    );
    assert_eq!(flat, EDGES);

    // The reason rows are the wrong denomination, made concrete: the same `EDGES`
    // solutions through a three-triple template are three times the answer. A cap that
    // counted rows would let this query return 3× what the caller asked for.
    let fanned = assert_graph_cap_boundary(
        "CONSTRUCT { ?s <http://example.org/q> ?o . \
                     ?o <http://example.org/r> ?s . \
                     ?s <http://example.org/t> ?s } \
         WHERE { ?s <http://example.org/p> ?o }",
    );
    assert_eq!(
        fanned,
        EDGES * 3,
        "the cap must see the template's fan-out, not the WHERE's row count"
    );

    // RDF 1.2: a reifier binding is a statement the caller receives, and it lives in a
    // side table rather than in `quads` — so a cap that only counted quads would be a
    // governor an RDF 1.2 CONSTRUCT could be written straight around. Here the output has
    // NO quads at all and the cap still governs it.
    let reified = assert_graph_cap_boundary(
        "CONSTRUCT { ?r <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> \
                     <<( ?s <http://example.org/p> ?o )>> } \
         WHERE { ?s <http://example.org/p> ?o . BIND(?s AS ?r) }",
    );
    assert_eq!(reified, EDGES);
    let graph = governed(
        "CONSTRUCT { ?r <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> \
                     <<( ?s <http://example.org/p> ?o )>> } \
         WHERE { ?s <http://example.org/p> ?o . BIND(?s AS ?r) }",
        &QueryGovernors::METERED,
    );
    let GovernedOutcome::Complete { result, .. } = &graph else {
        panic!("METERED bounds nothing: {graph:?}");
    };
    assert_eq!(
        graph_of(result).quad_count(),
        0,
        "this template emits only reifier bindings"
    );
    assert_eq!(graph_of(result).reifiers().count(), EDGES);
}

#[test]
fn the_answer_cap_governs_describe_output_triples_at_the_same_inclusive_boundary() {
    // `DESCRIBE ?s` over every subject: the cap denominates the description's statements,
    // exactly as it does a `CONSTRUCT`'s. It matters more here — a `DESCRIBE` whose WHERE
    // bound a single row can still return that subject's entire concise bounded
    // description, so a row-denominated cap would bound nothing at all.
    let described = assert_graph_cap_boundary("DESCRIBE ?s WHERE { ?s <http://example.org/p> ?o }");
    assert_eq!(described, EDGES);

    // And with no pattern to evaluate at all: `DESCRIBE <iri>` charges the cap against the
    // description it built, which is the only work such a query does.
    let concrete = governed(
        "DESCRIBE <http://example.org/s0> <http://example.org/s1> <http://example.org/s2>",
        &QueryGovernors::METERED,
    );
    let GovernedOutcome::Complete { result, .. } = &concrete else {
        panic!("METERED bounds nothing: {concrete:?}");
    };
    let size = statement_count(graph_of(result));
    assert_eq!(size, 3, "three subjects, one statement each");
    assert!(
        governed(
            "DESCRIBE <http://example.org/s0> <http://example.org/s1> <http://example.org/s2>",
            &QueryGovernors::UNBOUNDED.with_max_answers(3),
        )
        .is_complete()
    );
    let one_below = governed(
        "DESCRIBE <http://example.org/s0> <http://example.org/s1> <http://example.org/s2>",
        &QueryGovernors::UNBOUNDED.with_max_answers(2),
    );
    let (tripped, partial, _) = exhausted(&one_below);
    assert_eq!(
        tripped,
        TrippedGovernor::Budget {
            dimension: ResourceDimension::AnswerRows,
            limit: 2,
            consumed: 3,
        }
    );
    let certified = partial.result().expect("the admitted prefix is certified");
    assert_eq!(statement_count(graph_of(certified.result())), 2);
}
