// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Certified operator residency over persistent global IDs and sparse eviction.

mod support;

use support::segmented::{
    CEILING, QUERY, baseline_ceiling, fixture, fixture_with_layout, open, open_with_evidence,
};

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use purrdf_core::{
    DatasetView, GraphMatch, SegmentedBytes, SegmentedError, SegmentedEvidence, SegmentedProvider,
    SegmentedReadLimits, SegmentedSession, SegmentedSnapshot, SparqlRequest, SparqlResult,
    TermFactory, TermValue,
};
use purrdf_sparql_eval::{
    CancellationFlag, FallibleSparqlError, GovernedEvidence, GovernedFallibleOutcome,
    GovernedFallibleSparqlResult, GovernorState, NativeSparqlEngine, NodeCharges, PreparedQuery,
    QueryGovernors, QueryOptions, ResourceDimension,
};

#[global_allocator]
static GLOBAL: thin_rust_alloc_probe::CountingAllocator = thin_rust_alloc_probe::CountingAllocator;

#[test]
fn values_seeded_reifiers_keep_their_named_graph_annotations() {
    use purrdf_core::{
        QuadIds, SegmentedBuildLimits, SegmentedBuilder, SegmentedLayer, SegmentedLayerMetadata,
        SegmentedStack,
    };

    let terms = [
        "urn:probe:selected",
        "urn:probe:unseeded",
        "urn:probe:predicate",
        "urn:probe:object",
        "urn:probe:reifier",
        "urn:probe:other",
        "urn:probe:note",
        "urn:probe:keep",
        "urn:probe:discard",
        "urn:probe:graph",
    ]
    .map(TermValue::iri);
    let triple = |subject: usize| TermValue::Triple {
        s: terms[subject].clone().into(),
        p: terms[2].clone().into(),
        o: terms[3].clone().into(),
    };
    let mut builder =
        SegmentedBuilder::new(SegmentedBuildLimits::new(32, 2048, 32, 512, 4).unwrap()).unwrap();
    let mut ids = Vec::new();
    builder.intern_batch(&terms, |_, id| ids.push(id)).unwrap();
    builder
        .intern_batch(&[triple(0), triple(1)], |_, id| ids.push(id))
        .unwrap();
    let graph = Some(ids[9]);
    for (reifier, target) in [(4, 10), (5, 11)] {
        builder
            .push_reifier(ids[reifier], ids[target], graph)
            .unwrap();
        builder
            .push_annotation(QuadIds {
                s: ids[reifier],
                p: ids[6],
                o: ids[7],
                g: graph,
            })
            .unwrap();
    }
    builder
        .push_annotation(QuadIds {
            s: ids[4],
            p: ids[6],
            o: ids[8],
            g: graph,
        })
        .unwrap();
    builder.push_reifier(ids[4], ids[10], None).unwrap();
    builder
        .push_annotation(QuadIds {
            s: ids[4],
            p: ids[6],
            o: ids[7],
            g: None,
        })
        .unwrap();
    let image = builder.seal().unwrap();
    let layer = Arc::new(
        SegmentedLayer::new(
            Arc::new(image.provider()),
            image.receipt().clone(),
            SegmentedLayerMetadata::default(),
        )
        .unwrap(),
    );
    let limits = SegmentedReadLimits::new(4_000_000, 2, 20_000, 10_000_000, 4);
    let mut stack = SegmentedStack::default();
    stack.publish(vec![layer], limits).unwrap();
    let snapshot = stack.snapshot().unwrap();
    // The graph is read under `GRAPH`, and as the default graph `FROM` builds from it.
    let claims = "?r <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies>
                        <<( ?s <urn:probe:predicate> ?o )>> .
                    ?r <urn:probe:note> ?note .
                    FILTER (?note = <urn:probe:keep>)";
    for query in [
        format!(
            "SELECT ?r ?note WHERE {{
                VALUES ?s {{ <urn:probe:selected> }}
                GRAPH <urn:probe:graph> {{ {claims} }}
            }}"
        ),
        format!(
            "SELECT ?r ?note FROM <urn:probe:graph> WHERE {{
                VALUES ?s {{ <urn:probe:selected> }}
                {claims}
            }}"
        ),
    ] {
        let view = snapshot.query(limits).unwrap();
        let result = NativeSparqlEngine::new()
            .query_fallible_view(
                &view,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions::EMPTY,
            )
            .unwrap();
        assert_eq!(
            support::solutions(result.result),
            (
                vec!["r".to_owned(), "note".to_owned()],
                vec![vec![Some(terms[4].clone()), Some(terms[7].clone())]]
            ),
            "{query}"
        );
    }
}

#[test]
fn resident_subject_join_borrows_warm_runs_and_declines_an_unordered_probe() {
    use purrdf_core::{RdfDataset, RdfDatasetBuilder, StatisticsStream, SubjectOrderedScan};
    use purrdf_sparql_eval::eval::CursorBufferReason;

    let build = || {
        let mut builder = RdfDatasetBuilder::new();
        let [s, t, p, q, mixed, x, y, g] = [
            "urn:subject:s",
            "urn:subject:t",
            "urn:pred:left",
            "urn:pred:right",
            "urn:pred:mixed",
            "urn:obj:x",
            "urn:obj:y",
            "urn:graph:other",
        ]
        .map(|iri| builder.intern_iri(iri).unwrap());
        for subject in [s, t] {
            builder.push_quad(subject, p, x, None).unwrap();
            builder.push_quad(subject, q, x, None).unwrap();
        }
        builder.push_quad(s, q, y, Some(g)).unwrap();
        builder.push_quad(t, mixed, y, None).unwrap();
        let triple = builder.intern_triple(x, p, y).unwrap();
        for subject in [s, t] {
            builder
                .push_reifier_in_graph(subject, triple, None)
                .unwrap();
            builder
                .push_annotation_in_graph(subject, q, y, None)
                .unwrap();
        }
        builder.push_annotation_in_graph(s, mixed, y, None).unwrap();
        (builder.freeze().unwrap(), [s, t, p, q, mixed, x, y])
    };
    let (dataset, [s, t, p, q, mixed, x, y]) = build();
    let left = Some(p);
    let right = Some(q);
    let graph = GraphMatch::Default;
    // A global predicate/object run is not a license to scan other graphs.
    assert_eq!(
        dataset
            .quads_for_pattern(None, right, Some(y), GraphMatch::Any)
            .count(),
        1
    );
    assert_eq!(
        dataset
            .annotation_quads_for_pattern(right, Some(y), graph)
            .count(),
        2
    );
    assert!(!dataset.may_scan_in_subject_order(right, Some(y), graph));

    let run = |dataset: &RdfDataset, query: &str| {
        let engine = NativeSparqlEngine::new();
        let result = engine
            .query_with_options_view(
                dataset,
                SparqlRequest {
                    query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions::EMPTY,
            )
            .unwrap();
        support::solutions(result)
    };
    let exact = "SELECT ?s WHERE { ?s <urn:pred:left> <urn:obj:x> . ?s <urn:pred:right> <urn:obj:y> } ORDER BY ?s";
    let unordered = "SELECT ?s ?o WHERE { ?s <urn:pred:left> <urn:obj:x> . ?s <urn:pred:right> ?o } ORDER BY ?s ?o";
    let sample = "SELECT (SAMPLE(?s) AS ?chosen) WHERE { ?s <urn:pred:mixed> <urn:obj:y> . ?s <urn:pred:left> <urn:obj:x> }";
    // No other query may warm the asserted graph index before the indexed
    // baseline. In particular the mixed-stream SAMPLE still reads that index
    // when it declines the subject-ordered evaluator.
    let (cold_dataset, [_, _, cold_p, cold_q, _, cold_x, cold_y]) = build();
    assert!(!cold_dataset.may_scan_in_subject_order(Some(cold_p), Some(cold_x), graph));
    assert!(!cold_dataset.may_scan_in_subject_order(Some(cold_q), Some(cold_y), graph));
    let cold = run(&cold_dataset, exact);
    let first_sample = run(&dataset, sample);
    let unselected = run(&dataset, unordered);

    // Warm through the normal graph-specific probe. The default graph gets
    // its annotation matches without walking the asserted named-graph row.
    assert_eq!(
        dataset
            .quads_for_pattern(None, right, Some(y), graph)
            .count(),
        0
    );
    assert_eq!(
        dataset
            .annotation_quads_for_pattern(left, Some(x), graph)
            .count(),
        0
    );
    assert!(dataset.may_scan_in_subject_order(left, Some(x), graph));
    assert!(dataset.may_scan_in_subject_order(right, Some(y), graph));
    assert!(!dataset.may_scan_in_subject_order(right, None, graph));
    assert!(!dataset.may_scan_in_subject_order(Some(mixed), Some(y), graph));

    let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
    let mut cursor = dataset
        .ordered_subject_quads(
            StatisticsStream::Asserted,
            Some(s),
            Some(t),
            left,
            Some(x),
            graph,
        )
        .expect("warm exact asserted run");
    cursor.advance_to(t);
    assert_eq!(cursor.next().map(|row| row.s), Some(t));
    assert!(cursor.next().is_none());
    assert_eq!(window.close().allocations, 0, "borrowed warm seek");

    assert_eq!(cold.1.len(), 2);
    assert_eq!(unselected.1.len(), 4);
    assert_eq!(run(&dataset, exact), cold);
    assert_eq!(run(&dataset, unordered), unselected);
    assert_eq!(
        run(&dataset, sample),
        first_sample,
        "warmth must not change the aggregate"
    );
    let engine = NativeSparqlEngine::new();
    for (query, expected, buffered) in [(exact, 2, false), (unordered, 4, true)] {
        let query = query.split_once(" ORDER BY").unwrap().0;
        let prepared = engine.prepare_query(query, None).unwrap();
        let mut query_cursor = engine
            .open_select_cursor(dataset.as_ref(), &prepared, &[], &QueryOptions::EMPTY)
            .unwrap();
        let mut seen = 0;
        while query_cursor.next_row().unwrap().is_some() {
            seen += 1;
        }
        assert_eq!(seen, expected);
        assert_eq!(
            query_cursor
                .buffering_report()
                .contains(CursorBufferReason::IntermediateRelation),
            buffered
        );
    }
}

#[test]
fn skewed_ordered_join_does_not_retain_equal_key_runs() {
    use purrdf_core::{QuadIds, SegmentedBuildLimits, SegmentedBuilder};
    use purrdf_sparql_eval::{SolutionTerm, eval::CursorBufferReason};

    const BLOCK_BYTES: u32 = 1024;
    let engine = NativeSparqlEngine::new();
    let prepared = engine
        .prepare_query(
            "SELECT ?s ?a ?b WHERE { ?s <urn:left> ?a . ?s <urn:right> ?b }",
            None,
        )
        .unwrap();
    let case = |scale: usize| {
        let hot = 9 * scale;
        let terms: Vec<_> = ["urn:left", "urn:right", "urn:hot", "urn:a0", "urn:a1"]
            .into_iter()
            .map(TermValue::iri)
            .chain((0..hot).map(|i| TermValue::iri(format!("urn:b:{i:05}"))))
            .chain((0..scale).map(|i| TermValue::iri(format!("urn:cold:{i:05}"))))
            .collect();
        let limit = u32::try_from(terms.len() + 2).unwrap();
        let mut builder = SegmentedBuilder::new(
            SegmentedBuildLimits::new(limit, 1_000_000, limit, BLOCK_BYTES, 16).unwrap(),
        )
        .unwrap();
        let mut ids = Vec::new();
        builder.intern_batch(&terms, |_, id| ids.push(id)).unwrap();
        let [left, right, subject, a0, a1] = ids[..5] else {
            unreachable!()
        };
        let objects = &ids[5..5 + hot];
        let mut quad = |s, p, o| builder.push_quad(QuadIds { s, p, o, g: None }).unwrap();
        quad(subject, left, a0);
        quad(subject, left, a1);
        for &object in objects {
            quad(subject, right, object);
        }
        for &cold in &ids[5 + hot..] {
            quad(cold, right, objects[0]);
        }

        let image = builder.seal().unwrap();
        let source = open_with_evidence(&image, CEILING, 2, 8192);
        let opened = source.evidence();
        let opening_evictions = opened.evictions();
        // The page fences of the session follow the image, not the join.
        let opened = opened.live_bytes() - opened.bookkeeping_bytes();
        let mut cursor = engine
            .open_select_cursor_fallible_view(&source, &prepared, &[], &QueryOptions::EMPTY)
            .unwrap();
        // Only the oracle retains per-pair state. Sample charged working storage
        // at yields, excluding the reader's request ledger and cache slots.
        let mut seen = vec![[false; 2]; hot];
        let mut peak_at_yield = 0;
        while let Some(row) = cursor.next_row().unwrap() {
            let [
                Some(SolutionTerm::Existing(s)),
                Some(SolutionTerm::Existing(a)),
                Some(SolutionTerm::Existing(b)),
            ] = row.cells()
            else {
                panic!("expected three stored bindings");
            };
            assert_eq!(*s, subject);
            let pair = [a0, a1].iter().position(|value| value == a).unwrap();
            let object = objects.binary_search(b).unwrap();
            assert!(!core::mem::replace(&mut seen[object][pair], true));
            let evidence = source.evidence();
            let live = evidence.live_bytes() - evidence.bookkeeping_bytes();
            peak_at_yield = peak_at_yield.max(live.saturating_sub(opened));
        }
        assert!(seen.iter().all(|pair| *pair == [true, true]));
        assert_eq!(cursor.settle().unwrap().query.delivered, 2 * hot);
        assert!(
            !cursor
                .buffering_report()
                .contains(CursorBufferReason::IntermediateRelation)
        );
        assert!(source.evidence().evictions() > opening_evictions);
        peak_at_yield
    };
    let small = case(32);
    let large = case(512);
    assert!(
        large <= small + u64::from(BLOCK_BYTES),
        "sampled working bytes grew from {small} to {large} with unchanged block size"
    );
}

#[test]
fn ordered_segmented_join_keeps_equal_key_bag_and_skips_disjoint_prefix() {
    use purrdf_core::{QuadIds, SegmentedBuildLimits, SegmentedBuilder, StatisticsStream, TermBox};
    use purrdf_sparql_eval::EvalOptions;

    let mut builder =
        SegmentedBuilder::new(SegmentedBuildLimits::new(512, 200_000, 512, 1024, 8).unwrap())
            .unwrap();
    let terms: Vec<_> = ["urn:left", "urn:right", "urn:x", "urn:y", "urn:third"]
        .into_iter()
        .map(TermValue::iri)
        .chain((0..192).map(|n| TermValue::iri(format!("urn:subject:{n:04}"))))
        .collect();
    let mut ids = Vec::new();
    builder.intern_batch(&terms, |_, id| ids.push(id)).unwrap();
    let [p, q, x, y, r] = ids[..5] else {
        unreachable!()
    };
    let mut push = |s, p, o| builder.push_quad(QuadIds { s, p, o, g: None }).unwrap();
    let subjects = &ids[5..];
    for &subject in subjects {
        push(subject, q, x);
    }
    let matched = ids[ids.len() - 90];
    let tail = ids[ids.len() - 46];
    for object in [x, y] {
        push(matched, p, object);
    }
    push(tail, p, x);
    push(tail, p, y);
    push(matched, r, x);
    push(matched, r, y);
    push(tail, r, y);
    push(*subjects.last().unwrap(), r, x);
    let triple = TermValue::Triple {
        s: TermBox::new(terms[2].clone()),
        p: TermBox::new(terms[0].clone()),
        o: TermBox::new(terms[3].clone()),
    };
    let mut triple_id = None;
    builder
        .intern_batch(&[triple], |_, id| triple_id = Some(id))
        .unwrap();
    builder
        .push_reifier(matched, triple_id.unwrap(), None)
        .unwrap();
    builder
        .push_annotation(QuadIds {
            s: matched,
            p: q,
            o: y,
            g: None,
        })
        .unwrap();
    let image = builder.seal().unwrap();
    let metadata = open(&image, CEILING);
    let upper = metadata
        .ordered_subject_upper_bound(Some(p), None, GraphMatch::Default)
        .unwrap()
        .expect("driver's certified subject bound");
    assert!(tail <= upper && upper < *ids.last().unwrap());

    let run = |query, force_structural_bgp_order| {
        let source = open(&image, CEILING);
        let engine = NativeSparqlEngine::new().with_eval_options(EvalOptions {
            force_structural_bgp_order,
            disable_shapes: true,
            ..EvalOptions::default()
        });
        let result = engine
            .query_fallible_view(
                &source,
                SparqlRequest {
                    query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions::EMPTY,
            )
            .unwrap();
        (
            support::solutions(result.result),
            source.evidence().io_bytes(),
        )
    };
    let query = "SELECT ?s ?a ?b WHERE { ?s <urn:left> ?a . ?s <urn:right> ?b } ORDER BY ?s ?a ?b";
    let (actual, actual_io) = run(query, false);
    let (expected, expected_io) = run(query, true);
    assert_eq!(actual, expected);
    assert_eq!(actual.1.len(), 6);
    assert!(
        actual_io < expected_io,
        "ordered query requested {actual_io} bytes, control {expected_io}"
    );

    let reifies = purrdf_iri::vocab::rdf::REIFIES;
    let reifies_id = metadata
        .term_id_by_value(&TermValue::iri(reifies))
        .unwrap()
        .unwrap();
    assert_eq!(
        metadata
            .ordered_subject_upper_bound(Some(reifies_id), None, GraphMatch::Default)
            .unwrap(),
        Some(matched),
    );
    let query = format!(
        "SELECT ?s ?triple ?b WHERE {{ ?s <{reifies}> ?triple . ?s <urn:right> ?b }} ORDER BY ?b",
    );
    let (actual, _) = run(&query, false);
    let (expected, _) = run(&query, true);
    assert_eq!(actual, expected);
    assert_eq!(actual.1.len(), 2);

    let query = "SELECT ?s ?a ?b ?c WHERE { ?s <urn:left> ?a . ?s <urn:right> ?b . ?s <urn:third> ?c } ORDER BY ?s ?a ?b ?c";
    let (actual, actual_io) = run(query, false);
    let (expected, expected_io) = run(query, true);
    assert_eq!(actual, expected);
    assert_eq!(actual.1.len(), 10);
    assert!(
        actual_io < expected_io,
        "three-arm ordered query requested {actual_io} bytes, control {expected_io}"
    );

    use purrdf_sparql_eval::eval::CursorBufferReason;
    for (query, structural, expected_rows, buffers) in [
        (
            "SELECT ?s WHERE { ?s <urn:left> ?a . ?s <urn:right> ?b }",
            false,
            6,
            false,
        ),
        (
            "SELECT ?s WHERE { ?s <urn:left> ?a . ?s <urn:right> ?b }",
            true,
            6,
            true,
        ),
        (
            "SELECT ?s WHERE { ?s <urn:left> ?o . ?s <urn:right> ?o }",
            false,
            3,
            true,
        ),
        (
            "SELECT ?s WHERE { ?s <urn:left> ?a . ?s <urn:right> ?b . ?s <urn:third> ?c }",
            false,
            10,
            false,
        ),
        (
            "SELECT ?s WHERE { ?s <urn:left> ?a . ?s <urn:right> ?b . ?s <urn:third> ?c }",
            true,
            10,
            true,
        ),
        (
            "SELECT ?s WHERE { ?s <urn:left> ?a . ?s <urn:right> ?b . ?s <urn:third> ?b }",
            false,
            4,
            true,
        ),
    ] {
        let engine = NativeSparqlEngine::new().with_eval_options(EvalOptions {
            force_structural_bgp_order: structural,
            disable_shapes: true,
            ..EvalOptions::default()
        });
        let source = open(&image, CEILING);
        let prepared = engine.prepare_query(query, None).unwrap();
        let mut cursor = engine
            .open_select_cursor_fallible_view(&source, &prepared, &[], &QueryOptions::EMPTY)
            .unwrap();
        let mut count = 0;
        while cursor.next_row().unwrap().is_some() {
            count += 1;
        }
        assert_eq!(count, expected_rows);
        assert_eq!(cursor.settle().unwrap().query.delivered, count);
        assert_eq!(
            cursor
                .buffering_report()
                .contains(CursorBufferReason::IntermediateRelation),
            buffers,
            "the merge should only be selected for the single shared key",
        );
    }

    let provider = Arc::new(RefusingProvider {
        bytes: image.provider(),
        refuse: AtomicBool::new(false),
        operation: "ordered bookmark reload",
    });
    let source = SegmentedSession::open(
        provider.clone(),
        image.receipt(),
        SegmentedReadLimits::new(CEILING, 1, 65_536, 100_000_000, 8),
    )
    .unwrap();
    let range = |lo, hi| {
        source.quads_in_subject_range(
            StatisticsStream::Asserted,
            lo..=hi,
            Some(q),
            None,
            GraphMatch::Default,
        )
    };
    let mut left = range(subjects[0], subjects[4]);
    let mut right = range(tail, ids[ids.len() - 1]);
    assert_eq!(
        source.checked_read(|_| left.next()).unwrap().unwrap().s,
        subjects[0]
    );
    assert_eq!(
        source.checked_read(|_| right.next()).unwrap().unwrap().s,
        tail
    );
    provider.refuse.store(true, Ordering::Relaxed);
    assert!(matches!(
        source.checked_read(|_| left.next()),
        Err(SegmentedError::Provider {
            operation: "ordered bookmark reload",
            host_code: Some(5),
        })
    ));

    provider.refuse.store(false, Ordering::Relaxed);
    let source = SegmentedSession::open(
        provider.clone(),
        image.receipt(),
        SegmentedReadLimits::new(CEILING, 1, 65_536, 100_000_000, 8),
    )
    .unwrap();
    let engine = NativeSparqlEngine::new().with_eval_options(EvalOptions {
        disable_shapes: true,
        ..EvalOptions::default()
    });
    let prepared = engine
        .prepare_query(
            "SELECT ?s WHERE { ?s <urn:left> ?a . ?s <urn:right> ?b . ?s <urn:third> ?c }",
            None,
        )
        .unwrap();
    let mut cursor = engine
        .open_select_cursor_fallible_view(&source, &prepared, &[], &QueryOptions::EMPTY)
        .unwrap();
    assert!(cursor.next_row().unwrap().is_some());
    provider.refuse.store(true, Ordering::Relaxed);
    let failure = loop {
        match cursor.next_row() {
            Ok(Some(_)) => {}
            Ok(None) => panic!("the ordered join completed after the source refused a needed read"),
            Err(failure) => break failure,
        }
    };
    let expected = SegmentedError::Provider {
        operation: "ordered bookmark reload",
        host_code: Some(5),
    };
    assert_eq!(failure.operational_error(), Some(&expected));
    provider.refuse.store(false, Ordering::Relaxed);
    let sticky = cursor
        .settle()
        .expect_err("settlement retains the original source refusal");
    assert_eq!(sticky.operational_error(), Some(&expected));
}

#[test]
fn chronological_segmented_stack_matches_eager_raw_and_prepared_queries() {
    use purrdf_core::{
        RdfDatasetBuilder, SegmentedLayer, SegmentedLayerMetadata, SegmentedResidentHead,
        SegmentedStack,
    };
    let (first, resident) = fixture();
    let (second, _) = fixture_with_layout(1024, 8);
    let read_limits = SegmentedReadLimits::new(CEILING, 2, 65_536, 100_000_000, 8);
    let mut stack = SegmentedStack::default();
    stack
        .publish(
            [first, second]
                .into_iter()
                .map(|image| {
                    Arc::new(
                        SegmentedLayer::new(
                            Arc::new(image.provider()),
                            image.receipt().clone(),
                            SegmentedLayerMetadata::default(),
                        )
                        .unwrap(),
                    )
                })
                .collect(),
            read_limits,
        )
        .unwrap();
    let target = resident
        .term_id_by_value(&TermValue::iri("https://example.org/target"))
        .unwrap()
        .unwrap();
    let predicate = resident
        .term_id_by_value(&TermValue::iri("https://example.org/p"))
        .unwrap()
        .unwrap();
    let removed = resident
        .quads()
        .find(|row| row.s == target && row.p == predicate)
        .unwrap();
    let copy_row = |builder: &mut RdfDatasetBuilder, row: purrdf_core::QuadIds| {
        let s = builder
            .intern_value(&resident.as_ref().term_value(row.s))
            .unwrap();
        let p = builder
            .intern_value(&resident.as_ref().term_value(row.p))
            .unwrap();
        let o = builder
            .intern_value(&resident.as_ref().term_value(row.o))
            .unwrap();
        let g = row.g.map(|id| {
            builder
                .intern_value(&resident.as_ref().term_value(id))
                .unwrap()
        });
        builder.push_quad(s, p, o, g).unwrap();
    };
    let mut removals = RdfDatasetBuilder::new();
    copy_row(&mut removals, removed);
    let removals = removals.freeze().unwrap();
    let mut declarations = RdfDatasetBuilder::new();
    let empty = declarations
        .intern_iri("https://example.org/empty")
        .unwrap();
    declarations.declare_named_graph(empty).unwrap();
    let declarations = declarations.freeze().unwrap();
    let add_scoped = |builder: &mut RdfDatasetBuilder| {
        for scope in [7, 8] {
            let blank = TermValue::Blank {
                label: "same".into(),
                scope: purrdf_core::BlankScope(scope),
            };
            let nested = TermValue::Triple {
                s: blank.clone().into(),
                p: TermValue::iri("https://example.org/nested").into(),
                o: TermValue::typed_literal(
                    format!("[_:purrdfesc{scope}_same, 42]"),
                    purrdf_cdt::datatype::CDT_LIST,
                )
                .into(),
            };
            let s = builder.intern_value(&blank).unwrap();
            let p = builder.intern_iri("https://example.org/scoped").unwrap();
            let o = builder.intern_value(&nested).unwrap();
            builder.push_quad(s, p, o, None).unwrap();
        }
    };
    let engine = NativeSparqlEngine::new();
    for reinsert in [false, true] {
        let mut head = RdfDatasetBuilder::new();
        if reinsert {
            copy_row(&mut head, removed);
        }
        add_scoped(&mut head);
        stack.set_head(Some(
            SegmentedResidentHead::new(
                head.freeze().unwrap(),
                SegmentedLayerMetadata::new(
                    Some(Arc::clone(&removals)),
                    Some(Arc::clone(&declarations)),
                )
                .unwrap(),
            )
            .unwrap(),
        ));
        let snapshot = stack.snapshot().unwrap();
        let mut eager = RdfDatasetBuilder::new();
        for row in resident.quads().filter(|row| reinsert || *row != removed) {
            copy_row(&mut eager, row);
        }
        add_scoped(&mut eager);
        let empty = eager.intern_iri("https://example.org/empty").unwrap();
        eager.declare_named_graph(empty).unwrap();
        let eager = eager.freeze().unwrap();
        for text in [
            QUERY,
            "SELECT ?s ?o WHERE { ?s <https://example.org/scoped> ?o } ORDER BY ?s",
            "SELECT ?o WHERE { { <https://example.org/target> <https://example.org/q> ?o } UNION { <https://example.org/target> <https://example.org/q> ?o } } ORDER BY ?o",
            "SELECT ?o ?missing WHERE { <https://example.org/target> <https://example.org/q> ?o OPTIONAL { ?o <https://example.org/absent> ?missing } }",
            "SELECT ?o (1/0 AS ?undefined) WHERE { <https://example.org/target> <https://example.org/q> ?o }",
            "SELECT ?o WHERE { <https://example.org/target> (<https://example.org/p>|<https://example.org/q>) ?o } ORDER BY ?o",
            "SELECT ?o WHERE { <https://example.org/target> <https://example.org/p> ?o OPTIONAL { <https://example.org/target> <https://example.org/q> ?o } } ORDER BY ?o",
            "SELECT ?o WHERE { <https://example.org/target> <https://example.org/q> ?o MINUS { <https://example.org/target> <https://example.org/p> ?o } }",
            "SELECT ?o WHERE { <https://example.org/target> <https://example.org/q> ?o FILTER NOT EXISTS { <https://example.org/target> <https://example.org/p> ?o } }",
            "SELECT (COUNT(*) AS ?n) WHERE { ?s <https://example.org/p> ?o }",
            "SELECT ?g WHERE { GRAPH ?g {} } ORDER BY ?g",
            "SELECT ?s WHERE { ?s <https://example.org/p> ?o } ORDER BY ?s LIMIT 3",
        ] {
            let prepared = engine.prepare_query(text, None).unwrap();
            let expected = support::solutions(
                engine
                    .query_prepared(&eager, &prepared, &[], &QueryOptions::EMPTY)
                    .unwrap(),
            );
            for prepared_entry in [false, true] {
                let view = snapshot.query(read_limits).unwrap();
                let actual = if prepared_entry {
                    engine.query_prepared_fallible_view(&view, &prepared, &[], &QueryOptions::EMPTY)
                } else {
                    engine.query_fallible_view(
                        &view,
                        SparqlRequest {
                            query: text,
                            base_iri: None,
                            substitutions: &[],
                        },
                        &QueryOptions::EMPTY,
                    )
                }
                .unwrap_or_else(|error| match error {
                    FallibleSparqlError::Operational { error, evidence } => panic!(
                        "{text}: {error:?}; requests={}, io={}, evictions={}",
                        evidence.request_count(),
                        evidence.io_bytes(),
                        evidence.evictions()
                    ),
                    _ => panic!("{text}: engine failure while source remained ready"),
                });
                view.check_ready().unwrap();
                drop(view);
                assert_eq!(
                    support::solutions(actual.result),
                    expected,
                    "reinsert={reinsert}, prepared={prepared_entry}: {text}"
                );
                assert_eq!(actual.evidence.identity().layers().len(), 2);
                assert!(actual.evidence.peak_bytes() <= CEILING);
                if text.contains("COUNT(*)") {
                    eprintln!(
                        "COUNT reinsert={reinsert} prepared={prepared_entry}: requests={} io={} evictions={} peak={}",
                        actual.evidence.request_count(),
                        actual.evidence.io_bytes(),
                        actual.evidence.evictions(),
                        actual.evidence.peak_bytes()
                    );
                }
            }
            let view = snapshot.query(read_limits).unwrap();
            let mut cursor = engine
                .open_select_cursor_fallible_view(&view, &prepared, &[], &QueryOptions::EMPTY)
                .unwrap();
            let names = cursor
                .schema()
                .vars()
                .iter()
                .map(|name| name.as_str().to_owned())
                .collect::<Vec<_>>();
            let mut rows = Vec::new();
            while let Some(row) = cursor.next_row().unwrap() {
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
            assert!(matches!(
                cursor.settle().unwrap().query.completion,
                purrdf_sparql_eval::eval::SelectCompletion::Complete
            ));
            assert_eq!(
                (names, rows),
                expected,
                "segmented cursor reinsert={reinsert}: {text}"
            );
        }
    }
}

#[test]
fn chronological_segmented_provider_failure_preserves_original_final_evidence() {
    use purrdf_core::{SegmentedLayer, SegmentedLayerMetadata, SegmentedStack};
    use purrdf_testkit::error_capture::Capture;
    use thin_rust_error::ErrorValue;
    let (image, _) = fixture();
    let (earlier, _) = fixture_with_layout(1024, 8);
    let earlier_layer = Arc::new(
        SegmentedLayer::new(
            Arc::new(earlier.provider()),
            earlier.receipt().clone(),
            SegmentedLayerMetadata::default(),
        )
        .unwrap(),
    );
    let provider = Arc::new(RefusingProvider {
        bytes: image.provider(),
        refuse: AtomicBool::new(false),
        operation: "chronological source read",
    });
    let layer = Arc::new(
        SegmentedLayer::new(
            provider.clone(),
            image.receipt().clone(),
            SegmentedLayerMetadata::default(),
        )
        .unwrap(),
    );
    let read_limits = SegmentedReadLimits::new(CEILING, 2, 2048, 20_000_000, 8);
    let mut stack = SegmentedStack::default();
    stack
        .publish(vec![earlier_layer, layer], read_limits)
        .unwrap();
    let snapshot = stack.snapshot().unwrap();
    let view = snapshot.query(read_limits).unwrap();
    provider.refuse.store(true, Ordering::Relaxed);
    let error = NativeSparqlEngine::new()
        .query_fallible_view(
            &view,
            SparqlRequest {
                query: QUERY,
                base_iri: None,
                substitutions: &[],
            },
            &QueryOptions::EMPTY,
        )
        .unwrap_err();
    let inspected = Capture::read(&error);
    let cause = inspected.child("cause");
    assert_eq!(cause.code, "segmented-provider");
    assert!(matches!(cause.field("host_code"), ErrorValue::Signed(5)));
    let receipt = inspected.child("evidence");
    let layers = receipt.child("snapshot").records("layers");
    assert_eq!(layers.len(), 2);
    assert_inspected_snapshot(
        &layers[0].child("receipt").child("snapshot"),
        earlier.receipt().snapshot(),
    );
    assert_inspected_snapshot(
        &layers[1].child("receipt").child("snapshot"),
        image.receipt().snapshot(),
    );
    let requests = receipt.records("requests");
    let failed = requests.last().expect("failed provider read was retained");
    assert_inspected_snapshot(&failed.child("snapshot"), image.receipt().snapshot());
    assert!(matches!(
        failed.field("completed"),
        ErrorValue::Boolean(false)
    ));
    error.evidence().with_requests(|original| {
        assert!(
            original
                .iter()
                .any(|request| request.snapshot() == earlier.receipt().snapshot())
        );
        assert_eq!(requests.len(), original.len());
        for (inspected, original) in requests.iter().zip(original) {
            assert_inspected_request(inspected, original);
        }
    });
    let FallibleSparqlError::Operational { error, evidence } = error else {
        panic!("source error must remain operational");
    };
    assert_eq!(
        error,
        SegmentedError::Provider {
            operation: "chronological source read",
            host_code: Some(5)
        }
    );
    evidence.with_requests(|requests| assert!(!requests.last().unwrap().completed()));
    provider.refuse.store(false, Ordering::Relaxed);
    assert_eq!(view.check_ready(), Err(error));
    drop(view);
    drop(snapshot);
    drop(stack);
    assert_eq!(evidence.identity().layers().len(), 2);
}

fn assert_inspected_request(
    inspected: &purrdf_testkit::error_capture::Capture<'_>,
    expected: &purrdf_core::SegmentedRequest,
) {
    use thin_rust_error::ErrorValue;
    assert_eq!(inspected.code, "segmented-request");
    assert_inspected_snapshot(&inspected.child("snapshot"), expected.snapshot());
    assert!(
        matches!(inspected.field("position"), ErrorValue::Unsigned(value) if value == u128::from(expected.position()))
    );
    assert!(
        matches!(inspected.field("bytes"), ErrorValue::ByteCount(value) if value == u128::from(expected.bytes()))
    );
    assert!(
        matches!(inspected.field("completed"), ErrorValue::Boolean(value) if value == expected.completed())
    );
}

fn assert_inspected_snapshot(
    inspected: &purrdf_testkit::error_capture::Capture<'_>,
    expected: SegmentedSnapshot,
) {
    use purrdf_testkit::error_capture::Event;
    use thin_rust_error::ErrorValue;
    assert_eq!(inspected.code, "segmented-snapshot");
    assert!(matches!(
        inspected.events.first(),
        Some(Event::BeginList(Some("bytes"), 32))
    ));
    assert!(inspected.events[1..33].iter().zip(expected.as_bytes()).all(
        |(event, byte)| matches!(event, Event::Value(None, ErrorValue::Unsigned(value)) if *value == u128::from(*byte))
    ));
}

#[test]
fn persistent_id_binding_retains_original_admission_and_refuses_atomically() {
    let (image, resident) = fixture();
    let source = open(&image, CEILING);
    let target = TermValue::iri("https://example.org/target");
    let id = source.term_id_by_value(&target).unwrap().unwrap();
    // Resolve the same stored component outside the output allocation window.
    let _ = source.resolve(id).unwrap();
    let engine = NativeSparqlEngine::new();
    let query = "ASK { ?this <https://example.org/p> \"漢字\"@zh }";
    let mut execution = engine
        .prepare_execution(query, None, &["this"], &QueryOptions::EMPTY)
        .unwrap();
    let before = source.evidence().live_bytes();
    let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
    let ((), receipt) = execution.bind_id_fallible(0, &source, id).unwrap();
    let measured = window.close();
    assert!(u64::try_from(measured.peak_working_bytes).unwrap() <= receipt.peak_bytes());
    assert!(source.evidence().live_bytes() > before);
    execution.unbind_all();
    assert_eq!(source.evidence().live_bytes(), before);
    execution.bind_id_fallible(0, &source, id).unwrap();
    let mut expected = engine
        .prepare_execution(query, None, &["this"], &QueryOptions::EMPTY)
        .unwrap();
    expected.bind(0, target).unwrap();
    let expected_answer = engine
        .execute(&mut expected, &*resident, &QueryOptions::EMPTY, |answer| {
            matches!(answer, purrdf_sparql_eval::InternedOutcome::Boolean(true))
        })
        .unwrap();
    let (answer, _) = engine
        .execute_fallible(&mut execution, &source, &QueryOptions::EMPTY, |answer| {
            matches!(answer, purrdf_sparql_eval::InternedOutcome::Boolean(true))
        })
        .unwrap();
    assert!(expected_answer);
    assert_eq!(answer, expected_answer);
    let cold = open(&image, CEILING);
    let floor = cold.evidence().peak_bytes();
    drop(cold);
    let small = open(&image, floor);
    // Opening peaks above what the session keeps. Hold the difference, so the
    // binding starts at the ceiling.
    let spare = floor - small.evidence().live_bytes();
    let _held = small.reserve_workspace(spare).unwrap();
    let baseline = small.evidence();
    let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
    let refused = execution.bind_id_fallible(0, &small, id);
    let measured = window.close();
    assert!(matches!(
        refused,
        Err(FallibleSparqlError::Operational {
            error: SegmentedError::Residency { .. },
            ..
        })
    ));
    drop(refused);
    let released = small.evidence();
    assert_eq!(
        released.live_bytes() - released.unpinned_cache_bytes() - released.bookkeeping_bytes(),
        baseline.live_bytes() - baseline.unpinned_cache_bytes() - baseline.bookkeeping_bytes()
    );
    assert!(u64::try_from(measured.peak_working_bytes).unwrap() <= small.evidence().peak_bytes());
    // Failed replacement keeps the old valid binding and its original owner.
    let (answer, _) = engine
        .execute_fallible(&mut execution, &source, &QueryOptions::EMPTY, |answer| {
            matches!(answer, purrdf_sparql_eval::InternedOutcome::Boolean(true))
        })
        .unwrap();
    assert_eq!(answer, expected_answer);
}

#[derive(Clone, Copy)]
enum GovernedEntry<'a> {
    Text(&'a str),
    Prepared,
    Operation(&'a Arc<GovernorState>),
}

impl GovernedEntry<'_> {
    /// Run identical request inputs through the text, per-call prepared, or shared-state boundary.
    #[allow(
        clippy::result_large_err,
        reason = "the fixture preserves the paired receipts returned by each public entry"
    )]
    fn run<'d>(
        self,
        engine: &'d NativeSparqlEngine,
        source: &'d SegmentedSession,
        prepared: &PreparedQuery,
        substitutions: &[(String, TermValue)],
        options: &QueryOptions<'d, 'd>,
        governors: &QueryGovernors,
    ) -> GovernedFallibleSparqlResult<SegmentedError, GovernedEvidence<SegmentedEvidence>> {
        match self {
            Self::Text(query) => engine.query_governed_fallible_view(
                source,
                SparqlRequest {
                    query,
                    base_iri: None,
                    substitutions,
                },
                options,
                governors,
            ),
            Self::Prepared => engine.query_prepared_governed_fallible_view(
                source,
                prepared,
                substitutions,
                options,
                governors,
            ),
            Self::Operation(state) => engine.query_prepared_governed_fallible_in_operation(
                source,
                prepared,
                substitutions,
                options,
                state,
            ),
        }
    }
}

#[derive(Debug)]
struct RefusingProvider {
    bytes: SegmentedBytes,
    refuse: AtomicBool,
    operation: &'static str,
}
impl SegmentedProvider for RefusingProvider {
    fn snapshot(&self) -> SegmentedSnapshot {
        self.bytes.snapshot()
    }
    fn byte_len(&self) -> u64 {
        self.bytes.byte_len()
    }
    fn read_at(&self, position: u64, output: &mut [u8]) -> Result<(), SegmentedError> {
        if self.refuse.load(Ordering::Relaxed) {
            return Err(SegmentedError::Provider {
                operation: self.operation,
                host_code: Some(5),
            });
        }
        self.bytes.read_at(position, output)
    }
}

/// Dense storage blocks must price only the selected subject range and retain provider refusals.
#[test]
fn dense_pages_price_only_the_exact_subject_range_and_preserve_source_refusal() {
    use purrdf_testkit::error_capture::Capture;
    use thin_rust_error::ErrorValue;
    let (image, resident) = fixture_with_layout(8192, 128);
    let source = open(&image, CEILING);
    let target = source
        .term_id_by_value(&TermValue::iri("https://example.org/target"))
        .unwrap()
        .unwrap();
    let p = source
        .term_id_by_value(&TermValue::iri("https://example.org/p"))
        .unwrap()
        .unwrap();
    let q = source
        .term_id_by_value(&TermValue::iri("https://example.org/q"))
        .unwrap()
        .unwrap();
    assert_eq!(
        source.cardinality_estimate(Some(target), Some(p), None, GraphMatch::Default),
        1
    );
    assert_eq!(
        source.cardinality_estimate(Some(target), Some(q), None, GraphMatch::Default),
        1
    );
    assert!(source.cardinality_estimate(None, Some(p), None, GraphMatch::Default) >= 201);
    let engine = NativeSparqlEngine::new();
    let prepared = engine.prepare_query(QUERY, None).unwrap();
    let expected = engine
        .query_prepared(&resident, &prepared, &[], &QueryOptions::EMPTY)
        .unwrap();
    let answer = engine
        .query_prepared_fallible_view(&source, &prepared, &[], &QueryOptions::EMPTY)
        .unwrap();
    let found = answer.result.solutions().expect("SELECT shape").1;
    let expected = expected.solutions().expect("SELECT shape").1;
    assert_eq!(found, expected);

    let provider = Arc::new(RefusingProvider {
        bytes: image.provider(),
        refuse: AtomicBool::new(false),
        operation: "selective cardinality test",
    });
    let source = SegmentedSession::open(
        provider.clone(),
        image.receipt(),
        SegmentedReadLimits::new(CEILING, 2, 2048, 20_000_000, 8),
    )
    .unwrap();
    let before = source.evidence();
    let original = Capture::read(&before);
    assert!(
        matches!(original.field("request_digest"), ErrorValue::Bytes(bytes) if bytes == before.request_digest())
    );
    let before_count = original.records("requests").len();
    provider.refuse.store(true, Ordering::Relaxed);
    assert_eq!(
        source.cardinality_estimate(Some(target), Some(p), None, GraphMatch::Default),
        0
    );
    assert!(matches!(
        source.read_error(),
        Some(SegmentedError::Provider { .. })
    ));
    let refused = engine
        .query_prepared_fallible_view(&source, &prepared, &[], &QueryOptions::EMPTY)
        .unwrap_err();
    let report = Capture::read(&refused);
    assert_eq!(report.child("cause").code, "segmented-provider");
    let receipt = report.child("evidence");
    let requests = receipt.records("requests");
    assert!(requests.len() > before_count);
    assert!(matches!(
        requests.last().unwrap().field("completed"),
        ErrorValue::Boolean(false)
    ));
    let held = Capture::read(&before);
    let held_requests = held.records("requests");
    let original_requests = original.records("requests");
    assert_eq!(held_requests.len(), before_count);
    before.with_requests(|requests| {
        for ((held, original), request) in
            held_requests.iter().zip(&original_requests).zip(requests)
        {
            assert_inspected_request(held, request);
            assert_inspected_request(original, request);
        }
    });
    assert!(
        matches!(held.field("request_digest"), ErrorValue::Bytes(bytes) if bytes == before.request_digest())
    );
}

/// A long host-owned cause stays exact while error publication fits the charged reporting ledger.
#[test]
fn long_host_refusal_keeps_its_typed_cause_without_unbounded_report_allocation() {
    let (image, _) = fixture();
    // Host-owned static label is prepared outside the execution allocation window.
    let operation: &'static str = Box::leak("漢字操作 ".repeat(20_000).into_boxed_str());
    for route in 0..3 {
        let engine = NativeSparqlEngine::new();
        let prepared = engine.prepare_query(QUERY, None).unwrap();
        let state = Arc::new(GovernorState::new(&QueryGovernors::METERED));
        let entry = match route {
            0 => GovernedEntry::Text(QUERY),
            1 => GovernedEntry::Prepared,
            _ => GovernedEntry::Operation(&state),
        };
        let provider = Arc::new(RefusingProvider {
            bytes: image.provider(),
            refuse: AtomicBool::new(false),
            operation,
        });
        let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
        let source = SegmentedSession::open(
            provider.clone(),
            image.receipt(),
            SegmentedReadLimits::new(CEILING, 2, 2048, 20_000_000, 8),
        )
        .unwrap();
        let opening = source.evidence();
        provider.refuse.store(true, Ordering::Relaxed);
        let outcome = entry.run(
            &engine,
            &source,
            &prepared,
            &[],
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED,
        );
        let ledger = source.evidence().peak_bytes();
        let measured = window.close();
        let Err(FallibleSparqlError::Operational {
            error:
                SegmentedError::Provider {
                    operation: found,
                    host_code: Some(5),
                },
            evidence,
        }) = outcome
        else {
            panic!("provider refusal must retain its typed cause")
        };
        assert_eq!(found, operation);
        assert_eq!(
            evidence.view.request_count(),
            source.evidence().request_count()
        );
        assert_eq!(
            evidence.view.request_digest(),
            source.evidence().request_digest()
        );
        assert!(u64::try_from(measured.peak_working_bytes).unwrap() <= ledger);
        assert!(ledger <= CEILING);
        drop(evidence);
        drop(prepared);
        drop(engine);
        drop(state);
        let released = source.evidence();
        assert_eq!(
            released.live_bytes() - released.unpinned_cache_bytes() - released.bookkeeping_bytes(),
            opening.live_bytes() - opening.unpinned_cache_bytes() - opening.bookkeeping_bytes(),
            "typed provider refusal releases all native report, preparation and execution owners"
        );
    }
}

/// Sparse cache eviction preserves the resident join answer while measured allocations fit the ledger.
#[test]
fn selective_join_matches_resident_and_actual_peak_stays_below_shared_ledger() {
    let (image, resident) = fixture();
    let engine = NativeSparqlEngine::new();
    let prepared = engine.prepare_query(QUERY, None).unwrap();
    let expected = engine
        .query_prepared(&resident, &prepared, &[], &QueryOptions::EMPTY)
        .unwrap();
    let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
    let source = open_with_evidence(&image, CEILING, 2, 16_384);
    let answer = engine
        .query_prepared_fallible_view(&source, &prepared, &[], &QueryOptions::EMPTY)
        .unwrap();
    let (actual_variables, actual_rows) = answer.result.solutions().expect("SELECT shape");
    let SparqlResult::Solutions {
        variables: expected_variables,
        rows: expected_rows,
        ..
    } = &expected
    else {
        panic!("SELECT returns rows")
    };
    assert_eq!(actual_variables, expected_variables);
    assert_eq!(actual_rows, expected_rows);
    assert_eq!(answer.result.solutions().expect("SELECT shape").1.len(), 1);
    assert!(answer.evidence.evictions() > 0);
    let ledger = answer.evidence.peak_bytes();
    let measured = window.close();
    assert!(
        u64::try_from(measured.peak_working_bytes).unwrap() <= ledger,
        "actual {} exceeds shared reservation {ledger}",
        measured.peak_working_bytes
    );
    assert!(ledger <= CEILING);
    assert!(source.read_error().is_none());
}

/// Retained-result consumption keeps its workspace live, and ordinary owned egress still succeeds.
#[test]
fn scoped_and_prepared_engine_egresses_hold_the_reservation_through_consumption() {
    let (image, _) = fixture();
    let engine = NativeSparqlEngine::new();
    let source = open(&image, CEILING);
    let before = source.evidence().live_bytes();
    let mut execution = engine
        .prepare_execution(QUERY, None, &[], &QueryOptions::EMPTY)
        .unwrap();
    engine
        .execute_fallible(&mut execution, &source, &QueryOptions::EMPTY, |outcome| {
            assert!(
                source.evidence().live_bytes() > before,
                "execution owns its working storage through the visitor"
            );
            let purrdf_sparql_eval::InternedOutcome::Solutions(rows) = outcome else {
                panic!("SELECT returns rows")
            };
            assert_eq!(rows.rows().len(), 1);
        })
        .unwrap();
    let request = SparqlRequest {
        query: QUERY,
        base_iri: None,
        substitutions: &[],
    };
    let answer = engine
        .query_fallible_view(&open(&image, CEILING), request, &QueryOptions::EMPTY)
        .unwrap();
    assert_eq!(answer.result.solutions().expect("SELECT shape").1.len(), 1);
}

#[test]
/// Real segmented EXPLAIN stays within charged capacity and releases workspace between runs.
fn fallible_explain_measures_the_segmented_store_within_its_certified_reservation() {
    let (image, resident) = fixture();
    let engine = NativeSparqlEngine::new();
    engine.prepare_query(QUERY, None).unwrap();
    let expected = engine
        .explain_query(&resident, QUERY, None)
        .unwrap()
        .render();

    let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
    // Four measuring runs share the session's demand-grown request ledger.
    let source = SegmentedSession::open(
        Arc::new(image.provider()),
        image.receipt(),
        SegmentedReadLimits::new(CEILING, 2, 8192, 20_000_000, 8),
    )
    .unwrap();
    let opening = source.evidence();
    let (explanation, evidence) = engine
        .explain_query_fallible_view(&source, QUERY, None)
        .expect("the selective persistent join is certified");
    let after = source.evidence();
    let measured = window.close();
    support::assert_scan_explanation_matches_resident(&explanation, &expected);
    assert!(
        evidence.evictions() > 0,
        "the measuring run used the sparse storage cache"
    );
    let fuel: u64 = explanation
        .ledger()
        .iter()
        .map(NodeCharges::fuel_total)
        .sum();
    assert_eq!(
        fuel,
        explanation.evidence().consumed_in(ResourceDimension::Fuel)
    );
    assert!(fuel > 0);
    assert!(
        u64::try_from(measured.peak_working_bytes).unwrap() <= evidence.peak_bytes(),
        "actual {} exceeds the certified peak {}",
        measured.peak_working_bytes,
        evidence.peak_bytes()
    );
    assert!(evidence.peak_bytes() <= CEILING);
    assert!(
        after.live_bytes() - after.unpinned_cache_bytes() - after.bookkeeping_bytes()
            > opening.live_bytes() - opening.unpinned_cache_bytes() - opening.bookkeeping_bytes(),
        "returned explanation and native cache retain their original live owners"
    );
    assert!(source.read_error().is_none());

    let held = source.evidence().live_bytes();
    let shared = explanation.clone();
    drop(explanation);
    assert_eq!(source.evidence().live_bytes(), held);
    drop(shared);
    let released_receipt = source.evidence();
    let released = released_receipt.live_bytes() - released_receipt.bookkeeping_bytes();
    assert!(
        released < held - released_receipt.bookkeeping_bytes(),
        "the final explanation owner releases its buffer grant"
    );

    // Repeat on the same healthy storage session. A retained execution guard
    // would accumulate a live charge even though each measuring run has ended.
    for _ in 0..3 {
        let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
        let (again, receipt) = engine
            .explain_query_fallible_view(&source, QUERY, None)
            .unwrap();
        let live_receipt = source.evidence();
        let live = live_receipt.live_bytes() - live_receipt.bookkeeping_bytes();
        let measured = window.close();
        support::assert_scan_explanation_matches_resident(&again, &expected);
        assert!(
            live > released,
            "the repeated explanation owns its native buffers"
        );
        assert_eq!(receipt.request_count(), source.evidence().request_count());
        assert_eq!(receipt.request_digest(), source.evidence().request_digest());
        drop(again);
        let released_receipt = source.evidence();
        assert_eq!(
            released_receipt.live_bytes() - released_receipt.bookkeeping_bytes(),
            released,
            "completed execution and last explanation release their grants"
        );
        assert!(u64::try_from(measured.peak_working_bytes).unwrap() <= receipt.peak_bytes());
        assert!(receipt.peak_bytes() <= CEILING);
    }
    drop(evidence);
    drop(engine);
    let released = source.evidence();
    assert_eq!(
        released.live_bytes() - released.unpinned_cache_bytes() - released.bookkeeping_bytes(),
        opening.live_bytes() - opening.unpinned_cache_bytes() - opening.bookkeeping_bytes(),
        "all repeated explanation, native cache and execution owners return the original account"
    );
}

#[test]
/// A real segmented cardinality-read failure preserves its typed cause over cancellation.
fn fallible_explain_preserves_a_segmented_provider_fault_over_a_fired_stop() {
    let (image, _) = fixture();
    let provider = Arc::new(RefusingProvider {
        bytes: image.provider(),
        refuse: AtomicBool::new(false),
        operation: "explain cardinality read",
    });
    let source = SegmentedSession::open(
        provider.clone(),
        image.receipt(),
        SegmentedReadLimits::new(CEILING, 2, 2048, 20_000_000, 8),
    )
    .unwrap();
    let engine = NativeSparqlEngine::new();
    engine.prepare_query(QUERY, None).unwrap();
    let before = source.evidence();
    provider.refuse.store(true, Ordering::Relaxed);
    let stop = Arc::new(CancellationFlag::new());
    stop.cancel();
    let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
    let error = engine
        .explain_query_with_stop_signal_fallible_view(
            &source,
            QUERY,
            None,
            &QueryOptions::EMPTY,
            stop,
        )
        .expect_err("storage refusal outranks the measuring run's stop signal");
    let after = source.evidence();
    let measured = window.close();
    assert_eq!(
        error.operational_error(),
        Some(&SegmentedError::Provider {
            operation: "explain cardinality read",
            host_code: Some(5),
        })
    );
    assert!(error.diagnostic().is_none());
    assert!(error.partial_answers().is_none());
    assert!(after.request_count() > before.request_count());
    assert!(u64::try_from(measured.peak_working_bytes).unwrap() <= error.evidence().peak_bytes());
    assert!(error.evidence().peak_bytes() <= CEILING);
    drop(error);
    drop(engine);
    let released = source.evidence();
    assert_eq!(
        released.live_bytes() - released.unpinned_cache_bytes() - released.bookkeeping_bytes(),
        before.live_bytes() - before.unpinned_cache_bytes() - before.bookkeeping_bytes(),
        "original provider fault retains its report only until the last report and native cache owner die"
    );
}
#[test]
fn bounded_select_algebra_matches_resident_bags_across_public_entries() {
    const CASES: &[(&str, &str, usize)] = &[
        (
            "dateTimeStamp admitted calendar casts",
            "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> SELECT ?stamp ?date WHERE { VALUES ?value { \"2026-10-04T12:00:00Z\" \"2026-10-04T12:00:00\" } BIND(xsd:dateTimeStamp(?value) AS ?stamp) BIND(xsd:date(?stamp) AS ?date) }",
            2,
        ),
        (
            "zero-column bag",
            "SELECT * WHERE { VALUES () { () () } }",
            2,
        ),
        (
            "wide schema join",
            "SELECT ?a ?b ?c ?d ?e ?f ?g ?h ?i ?j WHERE { VALUES (?a ?b ?c ?d ?e) { (1 2 3 4 5) } VALUES (?f ?g ?h ?i ?j) { (6 7 8 9 10) } }",
            1,
        ),
        (
            "wide union padding",
            "SELECT ?a ?b ?c ?d ?e ?f ?g ?h ?i ?j WHERE { { VALUES (?a ?b ?c ?d ?e ?f ?g ?h ?i ?j) { (1 2 3 4 5 6 7 8 9 10) } } UNION { VALUES ?a { 2 } } } ORDER BY ?a",
            2,
        ),
        (
            "duplicate union",
            "SELECT ?x WHERE { { VALUES ?x { 1 } } UNION { VALUES ?x { 1 } } }",
            2,
        ),
        (
            "all undef bag",
            "SELECT ?x WHERE { VALUES ?x { UNDEF UNDEF } }",
            2,
        ),
        (
            "unbound optional",
            "SELECT ?s ?x WHERE { VALUES ?s { <https://example.org/target> } OPTIONAL { ?s <https://example.org/missing> ?x } }",
            1,
        ),
        (
            "correlated optional bind",
            "SELECT ?s ?x WHERE { VALUES ?s { <https://example.org/target> } OPTIONAL { BIND(STR(?s) AS ?x) } }",
            1,
        ),
        (
            "computed bind",
            "SELECT ?x WHERE { VALUES ?s { <https://example.org/target> } BIND(CONCAT(STR(?s), '/computed') AS ?x) }",
            1,
        ),
        (
            "filter",
            "SELECT ?s WHERE { ?s <https://example.org/p> ?o FILTER(?s = <https://example.org/target>) }",
            1,
        ),
        (
            "ordered slice",
            "SELECT ?s WHERE { ?s <https://example.org/p> ?o } ORDER BY ?s OFFSET 1 LIMIT 3",
            3,
        ),
        (
            "distinct",
            "SELECT DISTINCT ?x WHERE { VALUES ?x { 1 1 2 } } ORDER BY ?x",
            2,
        ),
        (
            "reduced upper bag",
            "SELECT REDUCED ?x WHERE { VALUES ?x { 1 2 } } ORDER BY ?x",
            2,
        ),
        (
            "group",
            "SELECT ?s (COUNT(?o) AS ?n) WHERE { VALUES ?s { <https://example.org/target> } ?s <https://example.org/p> ?o } GROUP BY ?s",
            1,
        ),
        (
            "empty global aggregate",
            "SELECT (COUNT(*) AS ?n) WHERE { FILTER(false) }",
            1,
        ),
        (
            "subquery",
            "SELECT ?s WHERE { { SELECT ?s WHERE { ?s <https://example.org/p> ?o } ORDER BY ?s LIMIT 2 } } ORDER BY ?s",
            2,
        ),
        (
            "path alternative preserves bag",
            "SELECT ?o WHERE { <https://example.org/target> (<https://example.org/p>|<https://example.org/p>) ?o }",
            2,
        ),
        (
            "path reflexive reach",
            "SELECT ?o WHERE { <https://example.org/target> <https://example.org/p>* ?o } ORDER BY ?o",
            2,
        ),
        (
            "inverse path",
            "SELECT ?s WHERE { ?s ^<https://example.org/p> <https://example.org/target> }",
            1,
        ),
        (
            "absent named graph",
            "SELECT ?s WHERE { GRAPH <https://example.org/missing> { ?s ?p ?o } }",
            0,
        ),
        (
            "explicit empty default",
            "SELECT ?s FROM <https://example.org/missing> WHERE { ?s ?p ?o }",
            0,
        ),
    ];
    let (image, resident) = fixture();
    let engine = NativeSparqlEngine::new();
    for &(name, query, expected_count) in CASES {
        let prepared = engine
            .prepare_query(query, None)
            .unwrap_or_else(|error| panic!("{name}: parse: {error:?}"));
        let expected = engine
            .query_prepared(&resident, &prepared, &[], &QueryOptions::EMPTY)
            .unwrap_or_else(|error| panic!("{name}: resident: {error:?}"));
        if name == "zero-column bag" {
            let (variables, rows) = expected.solutions().expect("SELECT");
            assert_eq!(variables, &[] as &[String]);
            assert!(rows.iter().all(Vec::is_empty));
        }
        if name == "wide schema join" || name == "wide union padding" {
            let (variables, rows) = expected.solutions().expect("SELECT");
            assert_eq!(variables.len(), 10);
            for (column, value) in rows[0].iter().enumerate() {
                let Some(TermValue::Literal { lexical_form, .. }) = value else {
                    panic!("wide first row must bind every column");
                };
                assert_eq!(lexical_form, &(column + 1).to_string());
            }
            if name == "wide union padding" {
                assert!(rows[1][1..].iter().all(Option::is_none));
            }
        }
        if name == "empty global aggregate" || name == "group" {
            let (variables, rows) = expected.solutions().expect("aggregate SELECT");
            let column = variables
                .iter()
                .position(|variable| variable == "n")
                .expect("count column");
            let Some(TermValue::Literal { lexical_form, .. }) = &rows[0][column] else {
                panic!("COUNT must yield a literal");
            };
            assert_eq!(lexical_form, if name == "group" { "1" } else { "0" });
        }
        let expected_rows = support::sorted_rows(&expected, |value| format!("{value:?}"));
        assert_eq!(
            expected_rows.len(),
            expected_count,
            "{name}: independent bag cardinality"
        );
        for route in 0..3 {
            let source = open_with_evidence(&image, CEILING, 2, 16_384);
            let result = match route {
                0 => {
                    engine
                        .query_fallible_view(
                            &source,
                            SparqlRequest {
                                query,
                                base_iri: None,
                                substitutions: &[],
                            },
                            &QueryOptions::EMPTY,
                        )
                        .unwrap_or_else(|error| panic!("{name}: direct: {error:?}"))
                        .result
                }
                1 => {
                    engine
                        .query_prepared_fallible_view(&source, &prepared, &[], &QueryOptions::EMPTY)
                        .unwrap_or_else(|error| panic!("{name}: prepared: {error:?}"))
                        .result
                }
                _ => {
                    engine
                        .query_prepared_governed_fallible_view(
                            &source,
                            &prepared,
                            &[],
                            &QueryOptions::EMPTY,
                            &QueryGovernors::METERED,
                        )
                        .unwrap_or_else(|error| panic!("{name}: governed: {error:?}"))
                        .into_complete()
                        .unwrap()
                        .result
                }
            };
            assert_eq!(
                support::sorted_rows(&result, |value| format!("{value:?}")),
                expected_rows,
                "{name}: route {route}: exact bag parity"
            );
            assert!(source.read_error().is_none(), "{name}: route {route}");
            assert!(
                source.evidence().peak_bytes() <= CEILING,
                "{name}: route {route}"
            );
        }
    }
}

#[test]
fn duplicate_computed_payload_releases_temporaries_and_retains_extracted_output() {
    let (image, resident) = fixture();
    let engine = NativeSparqlEngine::new();
    // Prepared outside the execution allocation window. The variable-dependent
    // empty substring prevents constant folding the complete CONCAT. Every one
    // of the fixture's 201 p rows computes the same 48 KiB output; DISTINCT does
    // not authorize cumulative charging of discarded duplicate payloads.
    let payload = "x".repeat(48 * 1024);
    let query = format!(
        "SELECT DISTINCT ?value WHERE {{ ?subject <https://example.org/p> ?object . \
         BIND(CONCAT(SUBSTR(STR(?object), 1, 0), \"{payload}\") AS ?value) }}"
    );
    let prepared = engine.prepare_query(&query, None).expect("computed query");
    let expected = engine
        .query_prepared(&resident, &prepared, &[], &QueryOptions::EMPTY)
        .expect("resident computed result");
    let (_, expected_rows) = expected.solutions().expect("SELECT");
    assert_eq!(expected_rows.len(), 1);
    assert_eq!(
        expected_rows[0][0],
        Some(TermValue::simple_literal(payload.as_str()))
    );

    let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
    // The 201 distinct objects force decoded-term page traffic while the output
    // remains identical. Trace capacity is independently ample; the same 8 MB
    // physical ceiling still governs every source and engine owner.
    let source = open_with_evidence(&image, CEILING, 2, 65_536);
    let answer = engine
        .query_prepared_fallible_view(&source, &prepared, &[], &QueryOptions::EMPTY)
        .expect("live temporary ownership must fit independently of row count");
    assert_eq!(answer.result.solutions().expect("SELECT").1, expected_rows);
    let output = answer.result;
    drop(answer.evidence);
    let retained = source.evidence().live_bytes();
    let shared = output.clone();
    assert_eq!(source.evidence().live_bytes(), retained, "shallow clone");
    drop(output);
    assert_eq!(
        source.evidence().live_bytes(),
        retained,
        "last owner remains"
    );
    let extracted = shared.into_solutions().expect("SELECT extraction");
    assert_eq!(extracted.as_parts().1, expected_rows);
    assert_eq!(
        source.evidence().live_bytes(),
        retained,
        "extraction keeps lease"
    );
    drop(extracted);
    assert!(
        source.evidence().live_bytes() < retained,
        "final output releases admission"
    );
    let peak = source.evidence().peak_bytes();
    let measured = window.close();
    assert!(peak <= CEILING);
    assert!(
        u64::try_from(measured.peak_working_bytes).expect("measured peak fits") <= peak,
        "computed output actual allocation {measured:?}, source peak {peak}"
    );
    assert!(source.read_error().is_none());
}

#[test]
fn bounded_ask_construct_describe_match_resident_across_public_entries() {
    let (image, resident) = fixture();
    let engine = NativeSparqlEngine::new();
    for (query, expected_size) in [
        (
            "ASK { <https://example.org/target> <https://example.org/p> ?o }",
            1,
        ),
        (
            "ASK { <https://example.org/target> <https://example.org/missing> ?o }",
            0,
        ),
        (
            "CONSTRUCT { <https://example.org/target> <https://example.org/p> ?o } WHERE { <https://example.org/target> <https://example.org/p> ?o }",
            1,
        ),
        ("DESCRIBE <https://example.org/target>", 2),
    ] {
        let prepared = engine.prepare_query(query, None).expect("graph-form query");
        let expected = engine
            .query_prepared(&resident, &prepared, &[], &QueryOptions::EMPTY)
            .expect("resident graph-form result");
        for route in 0..3 {
            let source = open_with_evidence(&image, CEILING, 2, 16_384);
            let found = match route {
                0 => {
                    engine
                        .query_fallible_view(
                            &source,
                            SparqlRequest {
                                query,
                                base_iri: None,
                                substitutions: &[],
                            },
                            &QueryOptions::EMPTY,
                        )
                        .expect("direct bounded form")
                        .result
                }
                1 => {
                    engine
                        .query_prepared_fallible_view(&source, &prepared, &[], &QueryOptions::EMPTY)
                        .expect("prepared bounded form")
                        .result
                }
                _ => {
                    engine
                        .query_prepared_governed_fallible_view(
                            &source,
                            &prepared,
                            &[],
                            &QueryOptions::EMPTY,
                            &QueryGovernors::METERED,
                        )
                        .expect("governed bounded form")
                        .into_complete()
                        .unwrap()
                        .result
                }
            };
            match &expected {
                SparqlResult::Boolean(answer) => {
                    assert_eq!(usize::from(*answer), expected_size);
                    assert_eq!(found.boolean(), Some(*answer), "route {route}");
                }
                SparqlResult::Graph(expected_graph) => {
                    assert_eq!(expected_graph.quad_count(), expected_size);
                    let found_graph = found.graph().expect("retained graph");
                    let render = |graph: &purrdf_core::RdfDataset| {
                        let mut rows: Vec<_> = graph
                            .owned_quads()
                            .map(|quad| format!("{quad:?}"))
                            .collect();
                        rows.sort_unstable();
                        rows
                    };
                    assert_eq!(render(found_graph), render(expected_graph), "route {route}");
                }
                SparqlResult::Solutions { .. } => panic!("expected graph or boolean"),
            }
            assert!(source.read_error().is_none());
            assert!(source.evidence().peak_bytes() <= CEILING);
        }
    }
}

fn rdf12_graph_fixture() -> (purrdf_core::SegmentedImage, Arc<purrdf_core::RdfDataset>) {
    use purrdf_core::{
        QuadIds, RdfDatasetBuilder, SegmentedBuildLimits, SegmentedBuilder, TermBox,
    };
    let limits = SegmentedBuildLimits::new(4096, 500_000, 4096, 512, 4)
        .expect("limits")
        .with_first_term_index((1_u64 << 53) + 1)
        .expect("wide ids");
    let mut persistent = SegmentedBuilder::new(limits).unwrap();
    let mut resident = RdfDatasetBuilder::new();
    let values = [
        TermValue::iri("https://example.org/target"),
        TermValue::iri("https://example.org/p"),
        TermValue::simple_literal("root"),
        TermValue::iri("https://example.org/g"),
        TermValue::lang_literal("named", "en"),
        TermValue::iri("https://example.org/empty"),
        TermValue::iri("https://example.org/claim"),
        TermValue::Triple {
            s: TermBox::new(TermValue::iri("https://example.org/target")),
            p: TermBox::new(TermValue::iri("https://example.org/q")),
            o: TermBox::new(TermValue::simple_literal("v")),
        },
        TermValue::iri("https://example.org/flag"),
        TermValue::simple_literal("yes"),
    ];
    let mut global = Vec::new();
    persistent
        .intern_batch(&values, |_, id| global.push(id))
        .expect("terms");
    let native: Vec<_> = values
        .iter()
        .map(|value| {
            purrdf_core::term_fixture::intern_value(&mut resident, value).expect("authored fixture")
        })
        .collect();
    for (s, p, o, g) in [(0, 1, 2, None), (0, 1, 4, Some(3))] {
        persistent
            .push_quad(QuadIds {
                s: global[s],
                p: global[p],
                o: global[o],
                g: g.map(|graph| global[graph]),
            })
            .expect("ordinary row");
        resident
            .push_quad(
                native[s],
                native[p],
                native[o],
                g.map(|graph| native[graph]),
            )
            .unwrap();
    }
    persistent
        .push_reifier(global[6], global[7], None)
        .expect("reifier stream");
    resident
        .push_reifier_in_graph(native[6], native[7], None)
        .unwrap();
    persistent
        .push_annotation(QuadIds {
            s: global[6],
            p: global[8],
            o: global[9],
            g: None,
        })
        .expect("annotation stream");
    resident
        .push_annotation_in_graph(native[6], native[8], native[9], None)
        .unwrap();
    persistent
        .declare_named_graph(global[5])
        .expect("empty graph");
    resident.declare_named_graph(native[5]).unwrap();
    (
        persistent.seal().expect("persisted fixture"),
        resident.freeze().expect("resident fixture"),
    )
}

#[test]
fn bounded_virtual_streams_and_empty_graph_declarations_match_resident() {
    let (image, resident) = rdf12_graph_fixture();
    let reifies = purrdf_iri::vocab::rdf::REIFIES;
    let triple_query = format!(
        "SELECT ?claim WHERE {{ ?claim <{reifies}> <<( <https://example.org/target> <https://example.org/q> \"v\" )>> }}"
    );
    let cases = [
        ("SELECT ?s ?p ?o WHERE { ?s ?p ?o }", 3),
        (
            "SELECT ?claim ?flag WHERE { ?claim <https://example.org/flag> ?flag }",
            1,
        ),
        (triple_query.as_str(), 1),
        ("SELECT ?g WHERE { GRAPH ?g {} } ORDER BY ?g", 2),
        ("SELECT * WHERE { GRAPH <https://example.org/empty> {} }", 1),
        (
            "SELECT * WHERE { GRAPH <https://example.org/missing> {} }",
            0,
        ),
        (
            "SELECT ?s ?o WHERE { GRAPH <https://example.org/g> { ?s <https://example.org/p> ?o } }",
            1,
        ),
        (
            "SELECT ?s ?o FROM <https://example.org/g> WHERE { ?s <https://example.org/p> ?o }",
            1,
        ),
        (
            "SELECT ?s FROM NAMED <https://example.org/g> WHERE { ?s ?p ?o }",
            0,
        ),
        (
            "SELECT ?g FROM NAMED <https://example.org/empty> WHERE { GRAPH ?g {} }",
            1,
        ),
    ];
    let engine = NativeSparqlEngine::new();
    for (query, count) in cases {
        let prepared = engine
            .prepare_query(query, None)
            .expect("RDF 1.2 graph query");
        let expected = engine
            .query_prepared(&resident, &prepared, &[], &QueryOptions::EMPTY)
            .expect("resident graph scope");
        let expected = support::sorted_rows(&expected, |value| format!("{value:?}"));
        assert_eq!(
            expected.len(),
            count,
            "independent graph/stream cardinality: {query}"
        );
        for route in 0..3 {
            let source = open_with_evidence(&image, CEILING, 2, 16_384);
            let found = match route {
                0 => {
                    engine
                        .query_fallible_view(
                            &source,
                            SparqlRequest {
                                query,
                                base_iri: None,
                                substitutions: &[],
                            },
                            &QueryOptions::EMPTY,
                        )
                        .expect("direct graph scope")
                        .result
                }
                1 => {
                    engine
                        .query_prepared_fallible_view(&source, &prepared, &[], &QueryOptions::EMPTY)
                        .expect("prepared graph scope")
                        .result
                }
                _ => {
                    engine
                        .query_prepared_governed_fallible_view(
                            &source,
                            &prepared,
                            &[],
                            &QueryOptions::EMPTY,
                            &QueryGovernors::METERED,
                        )
                        .expect("governed graph scope")
                        .into_complete()
                        .unwrap()
                        .result
                }
            };
            assert_eq!(
                support::sorted_rows(&found, |value| format!("{value:?}")),
                expected,
                "route {route}: {query}"
            );
            assert!(source.read_error().is_none());
            assert!(source.evidence().peak_bytes() <= CEILING);
        }
    }
}

/// LIMIT over real persisted reifiers must stop the source traversal, not merely
/// discard already translated rows in the consumer callback.
#[test]
#[cfg(not(target_arch = "wasm32"))]
fn persisted_reifier_limit_bounds_touched_terms_and_full_count_matches() {
    use purrdf_core::{
        PackBuilder, RdfDatasetBuilder, SegmentedBuildLimits, SegmentedFileProvider,
        SegmentedImage, SegmentedLayer, SegmentedLayerMetadata, SegmentedStack, TermBox,
    };
    for claims in [2000, 200_000] {
        let mut builder = RdfDatasetBuilder::new();
        let predicate = TermValue::iri("https://example.org/claim-predicate");
        let annotation = builder
            .intern_value(&TermValue::iri("https://example.org/annotation"))
            .unwrap();
        for index in 0..claims {
            let reifier = builder
                .intern_value(&TermValue::iri(format!(
                    "https://example.org/claim/{index}"
                )))
                .unwrap();
            let object = TermValue::simple_literal(format!("value {}", index % 256));
            let triple = builder
                .intern_value(&TermValue::Triple {
                    s: TermBox::new(TermValue::iri(format!(
                        "https://example.org/subject/{index}"
                    ))),
                    p: TermBox::new(predicate.clone()),
                    o: TermBox::new(object.clone()),
                })
                .unwrap();
            let object = builder.intern_value(&object).unwrap();
            builder
                .push_reifier_in_graph(reifier, triple, None)
                .unwrap();
            builder
                .push_annotation_in_graph(reifier, annotation, object, None)
                .unwrap();
        }
        let resident = builder.freeze().unwrap();
        let packed = PackBuilder::build_view_bytes(
            resident.as_ref(),
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .unwrap();
        for (block_bytes, records_per_block) in [(4096, 32), (4096, 64), (4096, 128), (8192, 128)] {
            let built = SegmentedImage::from_pack_v1(
                &packed,
                SegmentedBuildLimits::new(
                    u32::MAX - 1,
                    u32::MAX,
                    u32::MAX,
                    block_bytes,
                    records_per_block,
                )
                .unwrap(),
            );
            let image = built.unwrap();
            eprintln!(
                "claims={claims} block_bytes={block_bytes} records_per_block={records_per_block} terms={} pack_bytes={} image_bytes={}",
                resident.term_count(),
                packed.len(),
                image.bytes().len()
            );
            let mut kinds = [0_u64; 256];
            let authenticated_bytes = image.receipt().block_count() * u64::from(block_bytes);
            for block in image.bytes()[..usize::try_from(authenticated_bytes).unwrap()]
                .chunks_exact(usize::try_from(block_bytes).unwrap())
                .skip(1)
            {
                kinds[usize::from(block[0])] += u64::from(block_bytes);
            }
            eprintln!(
                "claims={claims} block_bytes={block_bytes} records_per_block={records_per_block} block_kind_bytes={:?} authentication_bytes={}",
                &kinds[..6],
                image.receipt().byte_len() - authenticated_bytes
            );
            let directory = purrdf_testkit::temp_dir!("persisted-reifier-limit-").unwrap();
            let path = directory.path().join("claims.seg");
            std::fs::write(&path, image.bytes()).unwrap();
            let provider = SegmentedFileProvider::from_file(
                std::fs::File::open(&path).unwrap(),
                image.receipt().snapshot(),
            )
            .unwrap();
            let read_limits =
                SegmentedReadLimits::new(256 * 1024 * 1024, 32, u32::MAX, u64::MAX, 32);
            let mut stack = SegmentedStack::default();
            stack
                .publish(
                    vec![Arc::new(
                        SegmentedLayer::new(
                            Arc::new(provider),
                            image.receipt().clone(),
                            SegmentedLayerMetadata::default(),
                        )
                        .unwrap(),
                    )],
                    read_limits,
                )
                .unwrap();
            drop(image);
            let snapshot = stack.snapshot().unwrap();
            let engine = NativeSparqlEngine::new();
            let text = format!(
                "SELECT ?r WHERE {{ ?r <{}> ?t }} LIMIT 10",
                purrdf_iri::vocab::rdf::REIFIES
            );
            let source = snapshot.query(read_limits).unwrap();
            let limited = engine
                .query_fallible_view(
                    &source,
                    SparqlRequest {
                        query: &text,
                        base_iri: None,
                        substitutions: &[],
                    },
                    &QueryOptions::EMPTY,
                )
                .unwrap();
            assert_eq!(support::solutions(limited.result).1.len(), 10);
            assert!(
                source.touched_terms() <= 64,
                "claims={claims}: touched {} terms",
                source.touched_terms()
            );
            eprintln!(
                "claims={claims} limit_touched={} requests={} io_bytes={} peak_bytes={}",
                source.touched_terms(),
                limited.evidence.request_count(),
                limited.evidence.io_bytes(),
                limited.evidence.peak_bytes()
            );
            source.check_ready().unwrap();
            drop(source);
            // Both side tables must use the subject-keyed logical path. Check
            // existing and absent keys against independent counts and the
            // resident evaluator, including the final claim in the full image.
            for (claim, rows) in [(claims / 2, 2), (claims - 1, 2), (claims, 0)] {
                let text = format!(
                    "SELECT (COUNT(*) AS ?n) WHERE {{ <https://example.org/claim/{claim}> ?p ?o }}"
                );
                let prepared = engine.prepare_query(&text, None).unwrap();
                let expected = support::solutions(
                    engine
                        .query_prepared(&resident, &prepared, &[], &QueryOptions::EMPTY)
                        .unwrap(),
                );
                assert_eq!(
                    expected.1,
                    vec![vec![Some(TermValue::typed_literal(
                        rows.to_string(),
                        purrdf_xsd::XsdDatatype::Integer.iri()
                    ))]]
                );
                let source = snapshot
                    .query(SegmentedReadLimits::new(
                        256 * 1024 * 1024,
                        4096,
                        u32::MAX,
                        u64::MAX,
                        32,
                    ))
                    .unwrap();
                let counted = engine
                    .query_fallible_view(
                        &source,
                        SparqlRequest {
                            query: &text,
                            base_iri: None,
                            substitutions: &[],
                        },
                        &QueryOptions::EMPTY,
                    )
                    .unwrap();
                assert_eq!(support::solutions(counted.result), expected);
                assert!(source.touched_terms() <= 64);
                assert!(
                    counted.evidence.io_bytes() < 1024 * 1024,
                    "claims={claims} key={claim}: {} bytes",
                    counted.evidence.io_bytes()
                );
                source.check_ready().unwrap();
            }
            let text = "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }";
            let prepared = engine.prepare_query(text, None).unwrap();
            let expected = support::solutions(
                engine
                    .query_prepared(&resident, &prepared, &[], &QueryOptions::EMPTY)
                    .unwrap(),
            );
            assert_eq!(
                expected.1,
                vec![vec![Some(TermValue::typed_literal(
                    (2 * claims).to_string(),
                    purrdf_xsd::XsdDatatype::Integer.iri()
                ))]]
            );
            let source = snapshot.query(read_limits).unwrap();
            let counted = engine
                .query_fallible_view(
                    &source,
                    SparqlRequest {
                        query: text,
                        base_iri: None,
                        substitutions: &[],
                    },
                    &QueryOptions::EMPTY,
                )
                .unwrap();
            assert_eq!(support::solutions(counted.result), expected);
            source.check_ready().unwrap();
            eprintln!(
                "claims={claims} count_touched={} requests={} io_bytes={} peak_bytes={}",
                source.touched_terms(),
                counted.evidence.request_count(),
                counted.evidence.io_bytes(),
                counted.evidence.peak_bytes()
            );
        }
        drop(packed);
    }
}

/// ORDER BY has the resident bag; physical refusal remains independently typed.
#[test]
fn ordered_query_matches_resident_and_tiny_capacity_refuses() {
    let (image, resident) = fixture();
    let engine = NativeSparqlEngine::new();
    let ordered = format!("{QUERY} ORDER BY ?label");
    for query in [QUERY, ordered.as_str()] {
        let prepared = engine.prepare_query(query, None).unwrap();
        let expected = engine
            .query_prepared(&resident, &prepared, &[], &QueryOptions::EMPTY)
            .unwrap();
        let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
        let source = open(&image, CEILING);
        let answer = engine
            .query_prepared_fallible_view(&source, &prepared, &[], &QueryOptions::EMPTY)
            .unwrap();
        let measured = window.close();
        assert_eq!(
            answer.result.solutions().unwrap(),
            expected.solutions().unwrap()
        );
        assert!(
            u64::try_from(measured.peak_working_bytes).unwrap() <= answer.evidence.peak_bytes()
        );
        assert!(answer.evidence.peak_bytes() <= CEILING);
        assert!(source.read_error().is_none());
        let small = open(&image, baseline_ceiling(&image));
        let before = small.evidence();
        let refused =
            engine.query_prepared_fallible_view(&small, &prepared, &[], &QueryOptions::EMPTY);
        assert!(matches!(
            refused,
            Err(FallibleSparqlError::Operational {
                error: SegmentedError::Residency { .. },
                ..
            })
        ));
        assert_eq!(small.evidence().request_count(), before.request_count());
        assert_eq!(
            small.evidence().live_bytes()
                - small.evidence().unpinned_cache_bytes()
                - small.evidence().bookkeeping_bytes(),
            before.live_bytes() - before.unpinned_cache_bytes() - before.bookkeeping_bytes()
        );
    }
}

/// Original governor controls are admitted before either text or prepared work.
#[test]
fn raw_evaluator_cannot_bypass_a_bounded_source_ownership_capability() {
    let (image, _) = fixture();
    let engine = NativeSparqlEngine::new();
    let prepared = engine.prepare_query(QUERY, None).unwrap();
    let source = open(&image, CEILING);
    let before = source.evidence().request_count();
    let mut ctx = purrdf_sparql_eval::EvalCtx::new(&source);
    let error = purrdf_sparql_eval::evaluate_query(prepared.query(), &mut ctx).unwrap_err();
    assert!(matches!(
        error,
        purrdf_sparql_eval::EvalError::WorkspaceUnpriced(_)
    ));
    assert_eq!(source.evidence().request_count(), before);
}

/// Original governor controls are admitted before either text or prepared work.
#[test]
fn governed_reporting_refuses_independently_tight_capacity() {
    let (image, _) = fixture();
    let opening = baseline_ceiling(&image);
    let ordered = format!("{QUERY} ORDER BY ?label");
    for query in [QUERY, ordered.as_str()] {
        for headroom in [0, 1] {
            for route in 0..3 {
                let engine = NativeSparqlEngine::new();
                let prepared = engine.prepare_query(query, None).unwrap();
                let state = Arc::new(GovernorState::new(&QueryGovernors::METERED));
                let entry = match route {
                    0 => GovernedEntry::Text(query),
                    1 => GovernedEntry::Prepared,
                    _ => GovernedEntry::Operation(&state),
                };
                let ceiling = opening + headroom;
                let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
                let source = open(&image, ceiling);
                let before = source.evidence();
                let outcome = entry.run(
                    &engine,
                    &source,
                    &prepared,
                    &[],
                    &QueryOptions::EMPTY,
                    &QueryGovernors::METERED,
                );
                let measured = window.close();
                assert!(matches!(
                    outcome,
                    Err(FallibleSparqlError::Operational {
                        error: SegmentedError::Residency { .. },
                        ..
                    })
                ));
                assert!(source.read_error().is_none());
                assert_eq!(source.evidence().request_count(), before.request_count());
                drop(outcome);
                drop(engine);
                assert_eq!(
                    source.evidence().live_bytes()
                        - source.evidence().unpinned_cache_bytes()
                        - source.evidence().bookkeeping_bytes(),
                    before.live_bytes()
                        - before.unpinned_cache_bytes()
                        - before.bookkeeping_bytes(),
                    "failed invocation releases original controls and preparation arrays"
                );
                assert!(
                    u64::try_from(measured.peak_working_bytes).unwrap()
                        <= source.evidence().peak_bytes()
                );
                assert!(source.evidence().peak_bytes() <= ceiling);
            }
        }
    }
}

/// A live-byte ceiling needs a per-call SELECT. A bounded source owns no allocation
/// to render the configuration refusal under, so it keeps its typed static form.
#[test]
fn live_byte_ceiling_on_a_non_select_keeps_its_configuration_refusal_on_a_bounded_source() {
    let (image, _) = fixture();
    let engine = NativeSparqlEngine::new();
    let ask = engine.prepare_query("ASK { ?s ?p ?o }", None).unwrap();
    let source = open(&image, CEILING);
    let refused = engine.query_prepared_governed_fallible_view(
        &source,
        &ask,
        &[],
        &QueryOptions::EMPTY,
        &QueryGovernors::METERED.with_max_live_bytes(CEILING),
    );
    assert!(matches!(
        refused,
        Err(FallibleSparqlError::ControlFailure {
            failure: purrdf_sparql_eval::QueryControlFailure::Configuration(_),
            ..
        })
    ));
    let source = open(&image, CEILING);
    let admitted = engine
        .query_prepared_governed_fallible_view(
            &source,
            &ask,
            &[],
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED,
        )
        .expect("the same ASK without a live-byte ceiling is admitted")
        .into_complete()
        .unwrap();
    assert_eq!(admitted.result.boolean(), Some(true));
}

/// Construction uses the admitted caller prefix and preserves destination rows.
#[test]
fn construct_mint_prefix_completes_and_tight_refusal_preserves_destination() {
    let (image, _) = fixture();
    let engine = NativeSparqlEngine::new();
    let query = "CONSTRUCT { _:fresh <http://example.org/p> ?o } WHERE { <https://example.org/target> <https://example.org/p> ?o }";
    let prepared = engine.prepare_query(query, None).unwrap();
    let prefix = "x".repeat(100_000);
    let options = QueryOptions::EMPTY.with_bnode_mint_prefix(Some(&prefix));
    for tight in [false, true] {
        let ceiling = if tight {
            baseline_ceiling(&image)
        } else {
            CEILING
        };
        let source = open(&image, ceiling);
        let state = Arc::new(GovernorState::new(&QueryGovernors::METERED));
        let mut destination = purrdf_core::RdfDatasetBuilder::new();
        let blank = destination
            .intern_blank("existing", purrdf_core::BlankScope::DEFAULT)
            .unwrap();
        let predicate = destination.intern_iri("http://example.org/p").unwrap();
        let object = destination.intern_iri("http://example.org/o").unwrap();
        destination
            .push_quad(blank, predicate, object, None)
            .unwrap();
        let before = source.evidence();
        let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
        let result = engine.construct_prepared_fallible_in_operation_into_view(
            &source,
            &prepared,
            &[],
            &options,
            &state,
            &mut destination,
        );
        let measured = window.close();
        if tight {
            assert!(matches!(
                result,
                Err(FallibleSparqlError::Operational {
                    error: SegmentedError::Residency { .. },
                    ..
                })
            ));
            assert_eq!(source.evidence().request_count(), before.request_count());
            assert_eq!(destination.freeze().unwrap().quad_count(), 1);
        } else {
            result.unwrap();
            let graph = destination.freeze().unwrap();
            assert_eq!(graph.quad_count(), 2);
            assert!(graph.owned_quads().any(|quad| matches!(quad.subject, purrdf_core::RdfTerm::BlankNode(label) if label.starts_with(&prefix))));
            assert!(source.read_error().is_none());
        }
        assert!(
            u64::try_from(measured.peak_working_bytes).unwrap() <= source.evidence().peak_bytes()
        );
        assert!(source.evidence().peak_bytes() <= ceiling);
    }
}

/// Spilled caller parameter metadata and a long prefix use the original owners.
#[test]
fn request_metadata_and_prefix_match_resident_and_refuse_tight_capacity() {
    let (image, resident) = fixture();
    let long_prefix = "x".repeat(100_000);
    let substitutions: Vec<_> = (0..128)
        .map(|i| {
            (
                format!("parameter{i}"),
                TermValue::iri("http://example.org/o"),
            )
        })
        .collect();
    for (values, options) in [
        (substitutions.as_slice(), QueryOptions::EMPTY),
        (
            &[][..],
            QueryOptions::EMPTY.with_bnode_mint_prefix(Some(&long_prefix)),
        ),
    ] {
        let expected_engine = NativeSparqlEngine::new();
        let expected = expected_engine
            .query_with_options_view(
                resident.as_ref(),
                SparqlRequest {
                    query: QUERY,
                    base_iri: None,
                    substitutions: values,
                },
                &options,
            )
            .unwrap();
        for route in 0..3 {
            let engine = NativeSparqlEngine::new();
            let prepared = engine.prepare_query(QUERY, None).unwrap();
            let state = Arc::new(GovernorState::new(&QueryGovernors::METERED));
            let entry = match route {
                0 => GovernedEntry::Text(QUERY),
                1 => GovernedEntry::Prepared,
                _ => GovernedEntry::Operation(&state),
            };
            let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
            let source = open_with_evidence(&image, CEILING, 2, 16_384);
            let answer = entry
                .run(
                    &engine,
                    &source,
                    &prepared,
                    values,
                    &options,
                    &QueryGovernors::METERED,
                )
                .unwrap()
                .into_complete()
                .unwrap();
            let measured = window.close();
            assert_eq!(
                answer.result.solutions().unwrap(),
                expected.solutions().unwrap()
            );
            assert!(
                u64::try_from(measured.peak_working_bytes).unwrap()
                    <= answer.evidence.view.peak_bytes()
            );
            assert!(answer.evidence.view.peak_bytes() <= CEILING);
            assert!(source.read_error().is_none());
            drop(answer);
            drop(engine);
            let tight_engine = NativeSparqlEngine::new();
            let small = open(&image, baseline_ceiling(&image));
            let before = small.evidence();
            let outcome = tight_engine.query_fallible_view(
                &small,
                SparqlRequest {
                    query: QUERY,
                    base_iri: None,
                    substitutions: values,
                },
                &options,
            );
            assert!(matches!(
                outcome,
                Err(FallibleSparqlError::Operational {
                    error: SegmentedError::Residency { .. },
                    ..
                })
            ));
            drop(outcome);
            drop(tight_engine);
            assert_eq!(small.evidence().request_count(), before.request_count());
            assert_eq!(
                small.evidence().live_bytes()
                    - small.evidence().unpinned_cache_bytes()
                    - small.evidence().bookkeeping_bytes(),
                before.live_bytes() - before.unpinned_cache_bytes() - before.bookkeeping_bytes()
            );
        }
    }
    // A separately large caller-owned input must be physically refused without
    // degrading supported substitution semantics to an unsupported-workspace error.
    let large: Vec<_> = (0..20_000)
        .map(|i| {
            (
                format!("parameter{i}"),
                TermValue::iri("http://example.org/o"),
            )
        })
        .collect();
    let source = open(&image, baseline_ceiling(&image));
    let engine = NativeSparqlEngine::new();
    let before = source.evidence();
    let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
    let result = engine.query_fallible_view(
        &source,
        SparqlRequest {
            query: QUERY,
            base_iri: None,
            substitutions: &large,
        },
        &QueryOptions::EMPTY,
    );
    let measured = window.close();
    assert!(matches!(
        result,
        Err(FallibleSparqlError::Operational {
            error: SegmentedError::Residency { .. },
            ..
        })
    ));
    drop(result);
    drop(engine);
    assert_eq!(source.evidence().request_count(), before.request_count());
    assert_eq!(
        source.evidence().live_bytes()
            - source.evidence().unpinned_cache_bytes()
            - source.evidence().bookkeeping_bytes(),
        before.live_bytes() - before.unpinned_cache_bytes() - before.bookkeeping_bytes()
    );
    assert!(u64::try_from(measured.peak_working_bytes).unwrap() <= source.evidence().peak_bytes());
}

/// All query algebra is admitted by physical capacity rather than shape refusal.
#[test]
fn explain_tight_capacity_releases_native_preparation_and_reporting() {
    let (image, _) = fixture();
    let opening = baseline_ceiling(&image);
    let ordered = format!("{QUERY} ORDER BY ?label");
    for query in [QUERY, ordered.as_str()] {
        for headroom in [0, 1] {
            let engine = NativeSparqlEngine::new();
            let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
            let source = open(&image, opening + headroom);
            let before = source.evidence();
            let error = engine
                .explain_query_fallible_view(&source, query, None)
                .unwrap_err();
            let measured = window.close();
            assert!(matches!(
                error,
                FallibleSparqlError::Operational {
                    error: SegmentedError::Residency { .. },
                    ..
                }
            ));
            assert!(error.partial_answers().is_none());
            assert_eq!(source.evidence().request_count(), before.request_count());
            assert!(
                u64::try_from(measured.peak_working_bytes).unwrap()
                    <= error.evidence().peak_bytes()
            );
            assert!(error.evidence().peak_bytes() <= opening + headroom);
            drop(error);
            drop(engine);
            assert_eq!(
                source.evidence().live_bytes()
                    - source.evidence().unpinned_cache_bytes()
                    - source.evidence().bookkeeping_bytes(),
                before.live_bytes() - before.unpinned_cache_bytes() - before.bookkeeping_bytes()
            );
        }
    }
}

/// Configured EXPLAIN has resident evidence, owned output and bounded allocation.
#[test]
fn configured_explain_matches_resident_and_retains_last_owner() {
    let (image, resident) = fixture();
    let prefix = "x".repeat(100_000);
    let ordered = format!("{QUERY} ORDER BY ?label");
    for query in [QUERY, ordered.as_str()] {
        for options in [
            QueryOptions::EMPTY.with_bnode_mint_prefix(Some(&prefix)),
            QueryOptions::EMPTY.with_call_depth(1),
        ] {
            for signalled in [false, true] {
                let expected_engine = NativeSparqlEngine::new();
                let expected = expected_engine
                    .explain_query_with_options(&resident, query, None, &options)
                    .unwrap()
                    .render();
                let engine = NativeSparqlEngine::new();
                let source = open_with_evidence(&image, CEILING, 2, 16_384);
                let stop = Arc::new(CancellationFlag::new());
                let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
                let (explanation, receipt) = if signalled {
                    engine.explain_query_with_stop_signal_fallible_view(
                        &source, query, None, &options, stop,
                    )
                } else {
                    engine.explain_query_with_options_fallible_view(&source, query, None, &options)
                }
                .unwrap();
                let measured = window.close();
                support::assert_scan_explanation_matches_resident(&explanation, &expected);
                assert!(
                    u64::try_from(measured.peak_working_bytes).unwrap() <= receipt.peak_bytes()
                );
                assert!(receipt.peak_bytes() <= CEILING);
                assert!(source.read_error().is_none());
                drop(engine);
                let live = source.evidence().live_bytes();
                let shared = explanation.clone();
                assert_eq!(source.evidence().live_bytes(), live);
                drop(explanation);
                assert_eq!(
                    source.evidence().live_bytes(),
                    live,
                    "shared explanation owns original buffers"
                );
                support::assert_scan_explanation_matches_resident(&shared, &expected);
                drop(shared);
                assert!(
                    source.evidence().live_bytes() < live,
                    "last explanation owner releases original admission"
                );
                drop(receipt);
            }
        }
    }
}

/// Cold text/prepared/operation routes share answers and governor charges, while
/// their original controls and output leases retain their actual owner lifetimes.
#[test]
fn prepared_governed_cold_sessions_match_text_receipts_and_release_reporting() {
    let (image, _) = fixture();
    let scoped_source = open(&image, CEILING);
    let before = scoped_source.evidence();
    let before_owners =
        before.live_bytes() - before.unpinned_cache_bytes() - before.bookkeeping_bytes();
    let ((), scoped_evidence) = {
        let engine = NativeSparqlEngine::new();
        let mut execution = engine
            .prepare_execution(QUERY, None, &[], &QueryOptions::EMPTY)
            .unwrap();
        engine
            .execute_fallible(
                &mut execution,
                &scoped_source,
                &QueryOptions::EMPTY,
                |outcome| {
                    let active = scoped_source.evidence();
                    assert!(
                        active.live_bytes()
                            - active.unpinned_cache_bytes()
                            - active.bookkeeping_bytes()
                            > before_owners
                    );
                    let purrdf_sparql_eval::InternedOutcome::Solutions(rows) = outcome else {
                        panic!("SELECT")
                    };
                    assert_eq!(rows.rows().len(), 1);
                },
            )
            .unwrap()
    };
    let released = scoped_source.evidence();
    assert_eq!(
        scoped_evidence.request_count(),
        released.request_count(),
        "scoped publication retains the exact final read prefix"
    );
    assert_eq!(
        released.live_bytes() - released.unpinned_cache_bytes() - released.bookkeeping_bytes(),
        before_owners,
        "scoped execution and its distinct native cache owners release every grant"
    );
    let resident_engine = NativeSparqlEngine::new();
    let prepared = resident_engine.prepare_query(QUERY, None).unwrap();
    for governors in [
        QueryGovernors::METERED,
        QueryGovernors::METERED.with_max_answers(0),
    ] {
        let mut expected = None;
        for route in 0..3 {
            let engine = NativeSparqlEngine::new();
            let state = Arc::new(GovernorState::new(&governors));
            let entry = match route {
                0 => GovernedEntry::Text(QUERY),
                1 => GovernedEntry::Prepared,
                _ => GovernedEntry::Operation(&state),
            };
            let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
            let source = open(&image, CEILING);
            let outcome = entry.run(
                &engine,
                &source,
                &prepared,
                &[],
                &QueryOptions::EMPTY,
                &governors,
            );
            let measured = window.close();
            let (rows, evidence) = match &outcome {
                Ok(GovernedFallibleOutcome::Complete(answer)) => {
                    let rows = answer.result.solutions().expect("SELECT").1;
                    assert_eq!(rows.len(), 1);
                    (rows.to_vec(), (*answer.evidence).clone())
                }
                Ok(GovernedFallibleOutcome::Incomplete {
                    partial, evidence, ..
                }) => {
                    let rows = partial
                        .result()
                        .unwrap()
                        .result()
                        .solutions()
                        .expect("SELECT")
                        .1;
                    assert_eq!(rows, &[] as &[Vec<Option<TermValue>>]);
                    (rows.to_vec(), evidence.clone())
                }
                error => panic!("healthy query completes or exhausts answers: {error:?}"),
            };
            assert!(
                u64::try_from(measured.peak_working_bytes).unwrap() <= evidence.view.peak_bytes()
            );
            assert!(evidence.view.peak_bytes() <= CEILING);
            assert!(source.read_error().is_none());
            if let Some((expected_rows, expected_evidence)) = &expected {
                assert_eq!(&rows, expected_rows);
                let expected_evidence: &GovernedEvidence<SegmentedEvidence> = expected_evidence;
                assert_eq!(evidence.governors, expected_evidence.governors);
                assert_eq!(
                    evidence.view.request_count(),
                    expected_evidence.view.request_count()
                );
            } else {
                expected = Some((rows, evidence));
            }
            // Remove only the cache's plan owners, leaving published owners alive.
            drop(engine);
            let held = source.evidence().live_bytes();
            let shared = outcome.clone();
            assert_eq!(
                source.evidence().live_bytes(),
                held,
                "publication clone shares owners"
            );
            drop(outcome);
            assert_eq!(
                source.evidence().live_bytes(),
                held,
                "the final publication clone remains live"
            );
            drop(shared);
            assert!(
                source.evidence().live_bytes() < held,
                "last publication owner releases its output and reporting controls"
            );
        }
    }
}

/// A borrowed graph can leave the scoped visitor only with its original lease.
#[test]
fn interned_graph_retention_keeps_original_account_until_last_extraction() {
    let (image, _) = fixture();
    let engine = NativeSparqlEngine::new();
    let query = "CONSTRUCT { <https://example.org/target> <https://example.org/p> ?o } WHERE { <https://example.org/target> <https://example.org/p> ?o }";
    let mut execution = engine
        .prepare_execution(query, None, &[], &QueryOptions::EMPTY)
        .unwrap();
    let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
    let source = open(&image, CEILING);
    let opening = source.evidence();
    let opening_owners =
        opening.live_bytes() - opening.unpinned_cache_bytes() - opening.bookkeeping_bytes();
    let (graph, evidence) = engine
        .execute_fallible(&mut execution, &source, &QueryOptions::EMPTY, |outcome| {
            let purrdf_sparql_eval::InternedOutcome::Graph(graph) = outcome else {
                panic!("CONSTRUCT returns graph")
            };
            graph
                .retain()
                .map(|retained| (retained, graph.dataset_handle()))
        })
        .unwrap();
    let (graph, direct_handle) = graph.unwrap();
    let measured = window.close();
    assert_eq!(graph.quad_count(), 1);
    assert!(u64::try_from(measured.peak_working_bytes).unwrap() <= evidence.peak_bytes());
    assert!(evidence.peak_bytes() <= CEILING);
    drop(execution);
    drop(engine);
    let retained = source.evidence().live_bytes();
    assert!(
        retained - source.evidence().unpinned_cache_bytes() - source.evidence().bookkeeping_bytes()
            > opening_owners,
        "graph owns its original grant after the distinct execution and engine owners are destroyed"
    );
    let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
    let shared = graph.clone();
    let extracted_handle = shared.dataset_handle();
    let clones = window.close();
    assert_eq!(
        clones.peak_working_bytes, 0,
        "graph clone shares payload and admission"
    );
    drop(graph);
    assert_eq!(source.evidence().live_bytes(), retained);
    let result = shared.into_result();
    assert_eq!(result.graph().unwrap().quad_count(), 1);
    assert_eq!(
        source.evidence().live_bytes(),
        retained,
        "common result extraction keeps the original grant"
    );
    drop(result);
    assert!(
        source.evidence().live_bytes()
            - source.evidence().unpinned_cache_bytes()
            - source.evidence().bookkeeping_bytes()
            > opening_owners,
        "dataset handles retain the graph's original physical account after wrapper extraction"
    );
    assert_eq!(direct_handle.quad_count(), 1);
    assert!(std::ptr::eq(
        direct_handle.as_ref(),
        extracted_handle.as_ref()
    ));
    drop(direct_handle);
    drop(extracted_handle);
    let released = source.evidence();
    assert_eq!(
        released.live_bytes() - released.unpinned_cache_bytes() - released.bookkeeping_bytes(),
        opening_owners,
        "last graph owner releases every graph grant back to the original account"
    );
    assert!(source.read_error().is_none());
}

#[test]
fn authenticated_annotation_ranges_reduce_cold_reads_and_keep_exact_filter() {
    use purrdf_core::{PackBuilder, RdfDatasetBuilder, SegmentedBuildLimits, SegmentedImage};
    let mut builder = RdfDatasetBuilder::new();
    let predicate = builder.intern_iri("urn:range:value").unwrap();
    let relation = builder.intern_iri("urn:range:claim").unwrap();
    let object = builder.intern_iri("urn:range:object").unwrap();
    for index in 0..1024 {
        let claim = builder
            .intern_iri(&format!("urn:range:{index:05}"))
            .unwrap();
        let target = builder.intern_triple(claim, relation, object).unwrap();
        builder.push_reifier(claim, target).unwrap();
        let lexical = if index == 100 {
            "ill-typed".to_owned()
        } else {
            index.to_string()
        };
        let value = builder
            .intern_value(&TermValue::typed_literal(
                lexical,
                purrdf_xsd::datatype::XSD_INTEGER,
            ))
            .unwrap();
        builder.push_annotation(claim, predicate, value).unwrap();
    }
    let resident = builder.freeze().unwrap();
    let image = SegmentedImage::from_pack_v1(
        &PackBuilder::build_bytes(
            &resident,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .unwrap(),
        SegmentedBuildLimits::new(8192, 2_000_000, 8192, 1024, 16).unwrap(),
    )
    .unwrap();
    let engine = NativeSparqlEngine::new();
    let run = |value: &str| {
        let query = format!(
            "SELECT ?claim ?value WHERE {{ ?claim <urn:range:value> ?value FILTER({value} >= 512 && {value} < 522) }} ORDER BY ?claim"
        );
        let source = SegmentedSession::open(
            Arc::new(image.provider()),
            image.receipt(),
            SegmentedReadLimits::new(64_000_000, 64, 200_000, 1_000_000_000, 8),
        )
        .unwrap();
        let before = source.evidence();
        purrdf_core::ContentIdentified::content_identity(&source).unwrap();
        assert_eq!(
            source.evidence().request_count(),
            before.request_count(),
            "content identity is a certified descriptor lookup"
        );
        let result = engine
            .query_fallible_view(
                &source,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions::EMPTY,
            )
            .unwrap();
        (support::solutions(result.result), source.evidence())
    };
    let (baseline, baseline_reads) = run("(?value + 0)");
    let (pruned, pruned_reads) = run("?value");
    assert_eq!(pruned, baseline);
    assert_eq!(pruned.1.len(), 10);
    assert!(
        pruned_reads.io_bytes() < baseline_reads.io_bytes(),
        "authenticated ranges must save actual cold I/O: {} versus {}",
        pruned_reads.io_bytes(),
        baseline_reads.io_bytes()
    );
}

/// `ex:s<i> ex:p ex:o<i>` for `n` subjects, every tenth of the range naming
/// `ex:thing` instead, each statement with a reifier and an `ex:recordedAt`
/// annotation. A `layered` stack adds a later layer that removes every odd
/// statement and repeats every fourth one with its reifier and annotation.
fn annotated_stack(n: usize, layered: bool) -> purrdf_core::SegmentedStack {
    use purrdf_core::{
        QuadIds, RdfDatasetBuilder, SegmentedBuildLimits, SegmentedBuilder, SegmentedLayer,
        SegmentedLayerMetadata, SegmentedStack,
    };

    let iri = |name: String| TermValue::iri(format!("http://example.org/{name}"));
    let row = |i: usize| {
        let object = if i.is_multiple_of(n / 10) {
            "thing".into()
        } else {
            format!("o{i}")
        };
        [iri(format!("s{i}")), iri("p".into()), iri(object)]
    };
    let layer = |keep: &dyn Fn(usize) -> bool, metadata| {
        let mut builder = SegmentedBuilder::new(
            SegmentedBuildLimits::new(200_000, 20_000_000, 200_000, 4096, 64).unwrap(),
        )
        .unwrap();
        for i in (0..n).filter(|&i| keep(i)) {
            let [s, p, o] = row(i);
            let triple = TermValue::Triple {
                s: s.clone().into(),
                p: p.clone().into(),
                o: o.clone().into(),
            };
            let values = [
                s,
                p,
                o,
                triple,
                iri(format!("c{i}")),
                iri("recordedAt".into()),
                TermValue::simple_literal(format!("{i:08}")),
            ];
            let mut ids = Vec::new();
            builder.intern_batch(&values, |_, id| ids.push(id)).unwrap();
            let [s, p, o, target, c, at, time] = ids[..] else {
                unreachable!()
            };
            builder.push_quad(QuadIds { s, p, o, g: None }).unwrap();
            builder.push_reifier(c, target, None).unwrap();
            builder
                .push_annotation(QuadIds {
                    s: c,
                    p: at,
                    o: time,
                    g: None,
                })
                .unwrap();
        }
        let image = builder.seal().unwrap();
        Arc::new(
            SegmentedLayer::new(
                Arc::new(image.provider()),
                image.receipt().clone(),
                metadata,
            )
            .unwrap(),
        )
    };
    let mut layers = vec![layer(&|_| true, SegmentedLayerMetadata::default())];
    if layered {
        let mut removals = RdfDatasetBuilder::new();
        for i in (1..n).step_by(2) {
            let [s, p, o] = row(i).map(|value| removals.intern_value(&value).unwrap());
            removals.push_quad(s, p, o, None).unwrap();
        }
        let removals = removals.freeze().unwrap();
        layers.push(layer(
            &|i| i % 4 == 0,
            SegmentedLayerMetadata::new(Some(removals), None).unwrap(),
        ));
    }
    let mut stack = SegmentedStack::default();
    stack.publish(layers, annotated_limits()).unwrap();
    stack
}

fn annotated_limits() -> SegmentedReadLimits {
    SegmentedReadLimits::new(1_000_000_000, 100_000, 10_000_000, 1 << 40, 8)
}

/// The sorted answers of `query` over `stack` and the requests the run spent, or
/// `None` where an intermediate-cell ceiling refuses it.
fn annotated_answers(
    stack: &purrdf_core::SegmentedStack,
    query: &str,
    cells: Option<u64>,
) -> Option<(Vec<String>, usize)> {
    let snapshot = stack.snapshot().unwrap();
    let view = snapshot.query(annotated_limits()).unwrap();
    let query = format!(
        "PREFIX ex: <http://example.org/> \
         PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> {query}"
    );
    let governors = cells.map_or(QueryGovernors::UNBOUNDED, |cells| {
        QueryGovernors::METERED.with_max_intermediate_cells(cells)
    });
    let outcome = NativeSparqlEngine::new()
        .query_governed_fallible_view(
            &view,
            SparqlRequest {
                query: &query,
                base_iri: None,
                substitutions: &[],
            },
            &QueryOptions::EMPTY,
            &governors,
        )
        .unwrap();
    let GovernedFallibleOutcome::Complete(answer) = outcome else {
        return None;
    };
    let requests = answer.evidence.view.request_count();
    let mut rows: Vec<_> = support::solutions(answer.result)
        .1
        .iter()
        .map(|row| format!("{row:?}"))
        .collect();
    rows.sort();
    Some((rows, requests))
}

const LATEST: &str = "SELECT ?s WHERE { VALUES ?e { ex:thing } ?s ?p ?e . \
    OPTIONAL { ?c rdf:reifies <<( ?s ?p ?e )>> . ?c ex:recordedAt ?t } } ORDER BY DESC(?t)";

/// A join on one source is forecast over the source's terms, not over the terms
/// planning happened to read, so it stays within a ceiling its rows fit.
#[test]
fn joins_on_one_source_are_admitted_under_a_ceiling_their_rows_fit() {
    let stack = annotated_stack(5_000, false);
    for (query, expected) in [
        (LATEST, 10),
        (
            "SELECT ?s ?o ?z WHERE { VALUES ?s { ex:s1 ex:s2 } OPTIONAL { ?s ?p ?o . ?o ?q ?z } }",
            2,
        ),
        ("SELECT ?s ?o ?z WHERE { ?s ?p ?o . ?o ?q ?z }", 0),
    ] {
        let (rows, _) = annotated_answers(&stack, query, Some(100_000)).expect(query);
        assert_eq!(rows.len(), expected, "{query}");
    }
}

/// Under a ceiling a layered stack is planned from counted rows. The join below
/// fits in 46,911 cells; a plan from the header statistics, or from a count cut
/// short, would need more and refuse it.
#[test]
fn a_ceiling_over_a_layered_stack_is_judged_by_counted_rows() {
    let stack = annotated_stack(10_000, true);
    let query = "SELECT ?s ?o WHERE { ?s ?q ex:thing . ?s ex:p ?o }";
    let (rows, _) = annotated_answers(&stack, query, Some(46_911)).expect("the join fits");
    assert_eq!(rows.len(), 10);
    assert_eq!(annotated_answers(&stack, query, Some(46_910)), None);
    assert_eq!(
        annotated_answers(&stack, query, None).map(|(unbounded, _)| unbounded),
        Some(rows)
    );
}

/// Without a ceiling a layered stack plans from its statistics, so planning does
/// not count the rows a join only probes. The requests are those of the whole
/// run, evaluation included: they grow with the index blocks the probes read,
/// and counting adds every block of the predicate.
#[test]
fn planning_a_layered_stack_without_a_ceiling_does_not_count_rows() {
    let query = "SELECT ?s ?o WHERE { ex:s0 ex:p ?x . ?s ex:p ?x . ?s ex:p ?o }";
    let run = |n: usize| {
        let stack = annotated_stack(n, true);
        let (rows, requests) = annotated_answers(&stack, query, None).expect("no ceiling");
        let (under, counted) =
            annotated_answers(&stack, query, Some(1 << 50)).expect("a ceiling nothing meets");
        assert_eq!(rows, under);
        assert_eq!(rows.len(), 10);
        (requests, counted)
    };
    let ((small, _), (large, counted)) = (run(1_000), run(8_000));
    assert!(
        large < small * 4 && large * 4 < counted,
        "eight times the statements took {small} then {large} requests; counting takes {counted}"
    );
}

/// Reads of annotations through SPARQL give the same solutions over sealed layers
/// and a head as over one source with the rows that remain: from one bound
/// reifier, from a reifier an annotation selects, from a predicate that ordinary
/// and annotation rows share, and under a negated pattern on the outer reifier.
#[test]
fn layered_annotation_joins_answer_as_one_source() {
    use purrdf_core::{
        QuadIds, RdfDataset, RdfDatasetBuilder, SegmentedBuildLimits, SegmentedBuilder,
        SegmentedLayer, SegmentedLayerMetadata, SegmentedResidentHead, SegmentedStack,
    };

    const SOURCES: usize = 5;
    type Row = [String; 3];
    #[derive(Clone, Default)]
    struct Source {
        ordinary: Vec<Row>,
        reifiers: Vec<usize>,
        annotations: Vec<Row>,
        removed: Vec<Row>,
    }
    let iri = |name: &str| TermValue::iri(format!("http://example.org/{name}"));
    let row = |s: String, p: &str, o: String| [s, p.to_owned(), o];
    let target = |reifier: usize| TermValue::Triple {
        s: iri(&format!("s{reifier}")).into(),
        p: iri("states").into(),
        o: iri("value").into(),
    };

    let mut sources = vec![Source::default(); SOURCES];
    let mut one = Source::default();
    for index in 0..24 {
        let name = format!("r{index}");
        // The oldest layer, the head, or a layer between them.
        let declared = [0, SOURCES - 1, index % (SOURCES - 1)][index % 3];
        sources[declared].reifiers.push(index);
        one.reifiers.push(index);
        let plain = row(format!("s{index}"), "note", format!("n{index}"));
        sources[index % SOURCES].ordinary.push(plain.clone());
        one.ordinary.push(plain);
        for (offset, annotation) in [
            row(name.clone(), "note", format!("n{index}")),
            row(name.clone(), "note", "shared".to_owned()),
            row(name.clone(), "kind", format!("k{}", index % 2)),
        ]
        .into_iter()
        .enumerate()
        {
            sources[(index + offset) % SOURCES]
                .annotations
                .push(annotation.clone());
            one.annotations.push(annotation);
        }
        if index % 4 < 2 {
            // Written in one source, removed by the next for half of them, and
            // written again by the one after for half of those.
            let left = row(name, "left", format!("t{index}"));
            let at = index % 3;
            sources[at].annotations.push(left.clone());
            if index % 8 < 4 {
                sources[at + 1].removed.push(left.clone());
            }
            if index % 16 < 8 && index % 8 < 4 {
                sources[at + 2].annotations.push(left.clone());
            }
            if index % 8 >= 4 || index % 16 < 8 {
                one.annotations.push(left);
            }
        }
    }

    let resident = |source: &Source| -> Arc<RdfDataset> {
        let mut builder = RdfDatasetBuilder::new();
        for (annotation, rows) in [(false, &source.ordinary), (true, &source.annotations)] {
            for row in rows {
                let [s, p, o] = row
                    .each_ref()
                    .map(|name| builder.intern_value(&iri(name)).unwrap());
                if annotation {
                    builder.push_annotation(s, p, o).unwrap();
                } else {
                    builder.push_quad(s, p, o, None).unwrap();
                }
            }
        }
        for &index in &source.reifiers {
            let reifier = builder.intern_value(&iri(&format!("r{index}"))).unwrap();
            let target = builder.intern_value(&target(index)).unwrap();
            builder.push_reifier(reifier, target).unwrap();
        }
        builder.freeze().unwrap()
    };
    let metadata = |source: &Source| {
        let removals = (!source.removed.is_empty()).then(|| {
            resident(&Source {
                ordinary: source.removed.clone(),
                ..Source::default()
            })
        });
        SegmentedLayerMetadata::new(removals, None).unwrap()
    };
    let sealed = |source: &Source| {
        let mut builder = SegmentedBuilder::new(
            SegmentedBuildLimits::new(4096, 1_000_000, 4096, 1024, 16).unwrap(),
        )
        .unwrap();
        let intern = |builder: &mut SegmentedBuilder, values: &[TermValue]| {
            let mut ids = Vec::new();
            builder.intern_batch(values, |_, id| ids.push(id)).unwrap();
            ids
        };
        for (annotation, rows) in [(false, &source.ordinary), (true, &source.annotations)] {
            for row in rows {
                let ids = intern(&mut builder, &row.each_ref().map(|name| iri(name)));
                let row = QuadIds {
                    s: ids[0],
                    p: ids[1],
                    o: ids[2],
                    g: None,
                };
                if annotation {
                    builder.push_annotation(row).unwrap();
                } else {
                    builder.push_quad(row).unwrap();
                }
            }
        }
        for &index in &source.reifiers {
            let ids = intern(&mut builder, &[iri(&format!("r{index}")), target(index)]);
            builder.push_reifier(ids[0], ids[1], None).unwrap();
        }
        let image = builder.seal().unwrap();
        Arc::new(
            SegmentedLayer::new(
                Arc::new(image.provider()),
                image.receipt().clone(),
                metadata(source),
            )
            .unwrap(),
        )
    };
    let head = |source: &Source| {
        Some(SegmentedResidentHead::new(resident(source), metadata(source)).unwrap())
    };
    let mut layered = SegmentedStack::default();
    let (newest, layers) = sources.split_last().unwrap();
    layered
        .publish(layers.iter().map(sealed).collect(), annotated_limits())
        .unwrap();
    layered.set_head(head(newest));
    let mut flat = SegmentedStack::default();
    flat.set_head(head(&one));

    for (query, count) in [
        (
            "SELECT ?n ?k WHERE { ex:r1 ex:note ?n ; ex:kind ?k } ORDER BY ?n ?k",
            2,
        ),
        (
            "SELECT ?r ?n ?l WHERE { ?r ex:kind ex:k0 . ?r ex:note ?n . \
             OPTIONAL { ?r ex:left ?l } } ORDER BY ?r ?n ?l",
            24,
        ),
        ("SELECT ?s ?o WHERE { ?s ex:note ?o } ORDER BY ?s ?o", 72),
        (
            "SELECT ?r ?t WHERE { ?r rdf:reifies ?t . ?r ex:kind ex:k0 . \
             FILTER NOT EXISTS { ?r ex:left ?l } } ORDER BY ?r",
            7,
        ),
    ] {
        let answers = |stack: &SegmentedStack| {
            let snapshot = stack.snapshot().unwrap();
            let view = snapshot.query(annotated_limits()).unwrap();
            let query = format!(
                "PREFIX ex: <http://example.org/> \
                 PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> {query}"
            );
            let outcome = NativeSparqlEngine::new()
                .query_fallible_view(
                    &view,
                    SparqlRequest {
                        query: &query,
                        base_iri: None,
                        substitutions: &[],
                    },
                    &QueryOptions::EMPTY,
                )
                .unwrap();
            support::solutions(outcome.result)
        };
        let expected = answers(&flat);
        assert_eq!(expected.1.len(), count, "{query}");
        assert_eq!(answers(&layered), expected, "{query}");
    }
}

/// One sealed layer of plain statements: `ex:s<i> ex:name ex:o<i>` for 4,000
/// subjects, each with its own object, and `ex:s<i> ex:dept ex:d<i%8>` for one
/// subject in four. The layer keeps no frequency for most `ex:name` objects.
fn distinct_object_stack() -> purrdf_core::SegmentedStack {
    use purrdf_core::{
        QuadIds, SegmentedBuildLimits, SegmentedBuilder, SegmentedLayer, SegmentedLayerMetadata,
        SegmentedStack,
    };

    let iri = |name: String| TermValue::iri(format!("http://example.org/{name}"));
    let mut builder = SegmentedBuilder::new(
        SegmentedBuildLimits::new(16_384, 1_000_000, 16_384, 4096, 64).unwrap(),
    )
    .unwrap();
    for i in 0..4_000 {
        let values = [
            iri(format!("s{i}")),
            iri("name".into()),
            iri(format!("o{i}")),
            iri("dept".into()),
            iri(format!("d{}", i % 8)),
        ];
        let mut ids = Vec::new();
        builder.intern_batch(&values, |_, id| ids.push(id)).unwrap();
        let [s, name, o, dept, d] = ids[..] else {
            unreachable!()
        };
        let mut quad = |s, p, o| builder.push_quad(QuadIds { s, p, o, g: None }).unwrap();
        quad(s, name, o);
        if i % 4 == 0 {
            quad(s, dept, d);
        }
    }
    let image = builder.seal().unwrap();
    let layer = SegmentedLayer::new(
        Arc::new(image.provider()),
        image.receipt().clone(),
        SegmentedLayerMetadata::default(),
    )
    .unwrap();
    let mut stack = SegmentedStack::default();
    stack
        .publish(vec![Arc::new(layer)], distinct_object_limits())
        .unwrap();
    stack
}

fn distinct_object_limits() -> SegmentedReadLimits {
    SegmentedReadLimits::new(256_000_000, 4_096, 1_000_000, 1 << 32, 8)
}

/// Answer count and fuel of `query` over `stack` under a ceiling on
/// intermediate cells, or `None` where the ceiling refuses it.
fn answers_under(
    stack: &purrdf_core::SegmentedStack,
    query: &str,
    cells: u64,
) -> Option<(usize, u64)> {
    let snapshot = stack.snapshot().unwrap();
    let view = snapshot.query(distinct_object_limits()).unwrap();
    let outcome = NativeSparqlEngine::new()
        .query_governed_fallible_view(
            &view,
            SparqlRequest {
                query,
                base_iri: None,
                substitutions: &[],
            },
            &QueryOptions::EMPTY,
            &QueryGovernors::METERED.with_max_intermediate_cells(cells),
        )
        .unwrap();
    let GovernedFallibleOutcome::Complete(answer) = outcome else {
        return None;
    };
    let fuel = answer
        .evidence
        .governors
        .consumed_in(ResourceDimension::Fuel);
    Some((support::solutions(answer.result).1.len(), fuel))
}

/// [`answers_under`] over [`distinct_object_stack`], where the query must be
/// admitted.
fn distinct_object_answers(query: &str, cells: u64) -> (usize, u64) {
    answers_under(&distinct_object_stack(), query, cells)
        .expect("a one-answer query must be admitted under its ceiling")
}

/// An estimate far above a pattern's rows refuses a query that fits its ceiling.
#[test]
fn a_selective_pattern_is_admitted_under_a_small_intermediate_ceiling() {
    let (answers, _) = distinct_object_answers(
        "SELECT ?s WHERE { ?s <http://example.org/name> <http://example.org/o5> }",
        1_000,
    );
    assert_eq!(answers, 1);
}

/// The join starts from the one-row pattern, not from the 1,000 `ex:dept` rows.
#[test]
fn a_join_starts_from_the_selective_pattern_of_an_untracked_pair() {
    let (answers, fuel) = distinct_object_answers(
        "SELECT ?s ?d WHERE { ?s <http://example.org/dept> ?d . \
         ?s <http://example.org/name> <http://example.org/o8> }",
        1_000_000,
    );
    assert_eq!(answers, 1);
    assert!(fuel < 100, "fuel {fuel} follows the unselective pattern");
}

/// A statistic that ignores the object must not stand for the object's rows.
#[test]
fn a_selective_object_is_admitted_under_a_small_intermediate_ceiling() {
    let (answers, _) = distinct_object_answers(
        "SELECT ?s ?p WHERE { ?s ?p <http://example.org/o5> }",
        1_000,
    );
    assert_eq!(answers, 1);
}

/// One sealed layer of 5,000 `ex:p` rows and, when `kept` is given, a later
/// layer that removes all but that many of them.
fn removed_predicate_stack(kept: Option<usize>) -> purrdf_core::SegmentedStack {
    use purrdf_core::{
        QuadIds, RdfDatasetBuilder, SegmentedBuildLimits, SegmentedBuilder, SegmentedLayer,
        SegmentedLayerMetadata, SegmentedStack,
    };

    const ROWS: usize = 5_000;
    let iri = |name: String| TermValue::iri(format!("http://example.org/{name}"));
    let row = |i: usize| [iri(format!("s{i}")), iri("p".into()), iri(format!("o{i}"))];
    let layer = |rows: usize, metadata| {
        let mut builder = SegmentedBuilder::new(
            SegmentedBuildLimits::new(16_384, 1_000_000, 16_384, 4096, 64).unwrap(),
        )
        .unwrap();
        for i in 0..rows {
            let mut ids = Vec::new();
            builder.intern_batch(&row(i), |_, id| ids.push(id)).unwrap();
            let [s, p, o] = ids[..] else { unreachable!() };
            builder.push_quad(QuadIds { s, p, o, g: None }).unwrap();
        }
        builder
            .intern_batch(&[iri("unused".into())], |_, _| {})
            .unwrap();
        let image = builder.seal().unwrap();
        Arc::new(
            SegmentedLayer::new(
                Arc::new(image.provider()),
                image.receipt().clone(),
                metadata,
            )
            .unwrap(),
        )
    };
    let mut layers = vec![layer(ROWS, SegmentedLayerMetadata::default())];
    if let Some(kept) = kept {
        let mut removals = RdfDatasetBuilder::new();
        for i in kept..ROWS {
            let [s, p, o] = row(i).map(|value| removals.intern_value(&value).unwrap());
            removals.push_quad(s, p, o, None).unwrap();
        }
        let removals = removals.freeze().unwrap();
        layers.push(layer(
            0,
            SegmentedLayerMetadata::new(Some(removals), None).unwrap(),
        ));
    }
    let mut stack = SegmentedStack::default();
    stack.publish(layers, distinct_object_limits()).unwrap();
    stack
}

/// Rows a later layer removes must not count against the ceiling, and rows that
/// remain must.
#[test]
fn a_removed_predicate_is_admitted_by_its_remaining_rows() {
    let query = "SELECT ?s ?o WHERE { ?s <http://example.org/p> ?o }";
    assert_eq!(
        answers_under(&removed_predicate_stack(None), query, 1_000),
        None,
        "5,000 rows exceed 1,000 intermediate cells"
    );
    let (answers, _) = answers_under(&removed_predicate_stack(Some(10)), query, 1_000)
        .expect("ten remaining rows fit 1,000 intermediate cells");
    assert_eq!(answers, 10);
}

/// The rows one layer adds and the rows it removes.
type LayerRows<'a> = (&'a [[String; 3]], &'a [[String; 3]]);

/// A stack with one sealed layer for each entry: the `ex:<s> ex:<p> ex:<o>`
/// rows the layer adds and the rows it removes from the layers before it.
fn stack_of(layers: &[LayerRows<'_>]) -> purrdf_core::SegmentedStack {
    stack_in_blocks(4096, 64, layers)
}

/// [`stack_of`] with blocks of `bytes` bytes and `records` records.
fn stack_in_blocks(
    bytes: u32,
    records: u32,
    layers: &[LayerRows<'_>],
) -> purrdf_core::SegmentedStack {
    use purrdf_core::{
        QuadIds, RdfDatasetBuilder, SegmentedBuildLimits, SegmentedBuilder, SegmentedLayer,
        SegmentedLayerMetadata, SegmentedStack,
    };

    let terms = |row: &[String; 3]| {
        row.each_ref()
            .map(|name| TermValue::iri(format!("http://example.org/{name}")))
    };
    let layers = layers
        .iter()
        .map(|&(rows, removed)| {
            let mut builder = SegmentedBuilder::new(
                SegmentedBuildLimits::new(16_384, 1_000_000, 16_384, bytes, records).unwrap(),
            )
            .unwrap();
            builder
                .intern_batch(&[TermValue::iri("http://example.org/unused")], |_, _| {})
                .unwrap();
            for row in rows {
                let mut ids = Vec::new();
                builder
                    .intern_batch(&terms(row), |_, id| ids.push(id))
                    .unwrap();
                let [s, p, o] = ids[..] else { unreachable!() };
                builder.push_quad(QuadIds { s, p, o, g: None }).unwrap();
            }
            let image = builder.seal().unwrap();
            let removals = (!removed.is_empty()).then(|| {
                let mut removals = RdfDatasetBuilder::new();
                for row in removed {
                    let [s, p, o] = terms(row).map(|value| removals.intern_value(&value).unwrap());
                    removals.push_quad(s, p, o, None).unwrap();
                }
                removals.freeze().unwrap()
            });
            Arc::new(
                SegmentedLayer::new(
                    Arc::new(image.provider()),
                    image.receipt().clone(),
                    SegmentedLayerMetadata::new(removals, None).unwrap(),
                )
                .unwrap(),
            )
        })
        .collect();
    let mut stack = SegmentedStack::default();
    stack.publish(layers, distinct_object_limits()).unwrap();
    stack
}

/// The rows of `query` over `stack` in the order they are returned, or `None`
/// where a governor stops it.
fn rows_under(
    engine: &NativeSparqlEngine,
    stack: &purrdf_core::SegmentedStack,
    query: &str,
    governors: &QueryGovernors,
) -> Option<Vec<String>> {
    rows_within(distinct_object_limits(), engine, stack, query, governors)
}

/// [`rows_under`] with `limits` on what the query may read.
fn rows_within(
    limits: SegmentedReadLimits,
    engine: &NativeSparqlEngine,
    stack: &purrdf_core::SegmentedStack,
    query: &str,
    governors: &QueryGovernors,
) -> Option<Vec<String>> {
    let snapshot = stack.snapshot().unwrap();
    let view = snapshot.query(limits).unwrap();
    let query = format!("PREFIX ex: <http://example.org/> {query}");
    let outcome = engine
        .query_governed_fallible_view(
            &view,
            SparqlRequest {
                query: &query,
                base_iri: None,
                substitutions: &[],
            },
            &QueryOptions::EMPTY,
            governors,
        )
        .unwrap();
    let GovernedFallibleOutcome::Complete(answer) = outcome else {
        return None;
    };
    let (_, rows) = support::solutions(answer.result);
    Some(rows.iter().map(|row| format!("{row:?}")).collect())
}

/// The header figure counts a row once for each layer that repeats it, so a
/// forecast made from it refuses nothing. With no ceiling of the caller's, only
/// a forecast over the counted rows may.
#[test]
fn a_forecast_from_header_statistics_refuses_nothing() {
    let answers = |stack: &purrdf_core::SegmentedStack, governors: &QueryGovernors, query: &str| {
        rows_under(&NativeSparqlEngine::new(), stack, query, governors).map(|rows| rows.len())
    };
    let star = |predicates: usize| {
        let patterns = (0..predicates)
            .map(|p| format!("?s{p} ex:p{p} ?o{p} . "))
            .collect::<Vec<_>>()
            .concat();
        format!("SELECT * WHERE {{ {patterns}}}")
    };
    let rows = |predicates: usize, subjects: usize| -> Vec<[String; 3]> {
        (0..predicates)
            .flat_map(|p| {
                (0..subjects).map(move |i| [format!("s{i}"), format!("p{p}"), format!("o{i}")])
            })
            .collect()
    };

    // One row for each of 22 predicates, held by eight layers: the header
    // figures multiply past every cell count, the rows to one solution.
    let one = rows(22, 1);
    let repeated = stack_of(&[(one.as_slice(), &[][..]); 8]);
    assert_eq!(
        answers(&repeated, &QueryGovernors::METERED, &star(22)),
        Some(1)
    );
    assert_eq!(
        answers(
            &repeated,
            &QueryGovernors::METERED.with_max_intermediate_cells(1),
            &star(22)
        ),
        None,
        "the counted rows exceed one cell"
    );

    // Rows a later layer removes do not reach the forecast either.
    let all = rows(6, 2_000);
    let removed: Vec<[String; 3]> = all.iter().filter(|[s, ..]| s != "s0").cloned().collect();
    assert_eq!(
        answers(
            &stack_of(&[(&all, &[]), (&[], &removed)]),
            &QueryGovernors::METERED,
            &star(6)
        ),
        Some(1)
    );
    assert_eq!(
        answers(
            &stack_of(&[(&all, &[])]),
            &QueryGovernors::METERED,
            &star(6)
        ),
        None,
        "the same product over live rows exceeds every cell count"
    );
}

/// A plan from header statistics and a plan from counted rows may visit a join
/// in different orders: the solutions are the same, their sequence need not be.
#[test]
fn ranked_and_counted_plans_give_the_same_solutions() {
    let a: Vec<[String; 3]> = (0..200)
        .map(|i| {
            [
                format!("s{i}"),
                "a".into(),
                format!("m{}", (i * 7 + 5) % 200),
            ]
        })
        .collect();
    let mut rows: Vec<[String; 3]> = (0..300)
        .map(|i| [format!("m{i}"), "b".into(), format!("y{i}")])
        .collect();
    rows.extend(a.iter().cloned());
    // The later layer repeats `ex:a`, so its header figure is 400 and its rows
    // are 200, either side of the 300 `ex:b` rows.
    let stack = stack_of(&[(&rows, &[]), (&a, &[])]);
    let query = "SELECT ?s ?m ?y WHERE { ?s ex:a ?m . ?m ex:b ?y }";
    let run = |governors: &QueryGovernors| {
        rows_under(&NativeSparqlEngine::new(), &stack, query, governors).expect(query)
    };
    let mut ranked = run(&QueryGovernors::METERED);
    let mut counted = run(&QueryGovernors::METERED.with_max_intermediate_cells(1 << 50));
    assert_ne!(ranked, counted, "the two plans must differ");
    ranked.sort();
    counted.sort();
    assert_eq!(ranked, counted);
}

/// Rows a later layer removes must not lead a plan to the larger side of a join
/// and spend a read grant the smaller side fits. Planning this stack from counted
/// rows takes 233,472 read requests in all.
#[test]
fn removed_rows_do_not_spend_the_read_grant() {
    let a: Vec<[String; 3]> = (0..3_000)
        .map(|i| [format!("s{i}"), "a".into(), format!("x{i}")])
        .collect();
    let mut rows = a.clone();
    rows.extend((0..2_999).map(|i| {
        let i = (i * 7919 + 13) % 2_999;
        [format!("s{i}"), "b".into(), format!("y{i}")]
    }));
    // 3,000 `ex:a` rows of which five remain, against 2,999 `ex:b` rows.
    let stack = stack_in_blocks(512, 8, &[(&rows, &[]), (&[], &a[5..])]);
    let answers = rows_within(
        SegmentedReadLimits::new(1_000_000_000, 8, 233_472, 1 << 40, 8),
        &NativeSparqlEngine::new(),
        &stack,
        "SELECT ?s ?x ?y WHERE { ?s ex:a ?x . ?s ex:b ?y }",
        &QueryGovernors::METERED,
    );
    assert_eq!(answers.map(|rows| rows.len()), Some(5));
}
