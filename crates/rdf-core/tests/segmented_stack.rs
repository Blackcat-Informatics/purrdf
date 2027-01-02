// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Real header-read and allocation controls for shallow segmented publications.

#[path = "support/statistics.rs"]
mod statistics;

#[path = "support/layered_annotations.rs"]
mod layered_annotations;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use purrdf_core::{DatasetView, TermFactory};
use purrdf_core::{
    RdfDatasetBuilder, SegmentedBuildLimits, SegmentedBuilder, SegmentedBytes, SegmentedError,
    SegmentedLayer, SegmentedLayerMetadata, SegmentedProvider, SegmentedReadLimits,
    SegmentedSnapshot, SegmentedStack, TermValue,
};
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[derive(Debug)]
struct Drift {
    bytes: SegmentedBytes,
    drift: Arc<AtomicBool>,
}
impl SegmentedProvider for Drift {
    fn snapshot(&self) -> SegmentedSnapshot {
        self.bytes.snapshot()
    }
    fn byte_len(&self) -> u64 {
        self.bytes.byte_len() + u64::from(self.drift.load(Ordering::Relaxed))
    }
    fn read_at(&self, position: u64, output: &mut [u8]) -> Result<(), SegmentedError> {
        self.bytes.read_at(position, output)
    }
}

/// Reads of the two sections that opening may touch.
#[derive(Debug, Default)]
struct ProbeReads {
    headers: AtomicUsize,
    fences: AtomicUsize,
}

impl ProbeReads {
    /// Header reads, then fence reads.
    fn counts(&self) -> [usize; 2] {
        [&self.headers, &self.fences].map(|count| count.load(Ordering::Relaxed))
    }
}

/// Counts header and fence reads and refuses every other block read.
#[derive(Debug)]
struct HeaderProbe {
    bytes: SegmentedBytes,
    /// First byte of the page fences, the last section of the block data.
    fences: u64,
    reads: Arc<ProbeReads>,
}

impl SegmentedProvider for HeaderProbe {
    fn snapshot(&self) -> SegmentedSnapshot {
        self.bytes.snapshot()
    }
    fn byte_len(&self) -> u64 {
        self.bytes.byte_len()
    }
    fn read_at(&self, position: u64, output: &mut [u8]) -> Result<(), SegmentedError> {
        if position == 0 {
            assert_eq!(output.len(), 512, "the header is one fixed read");
            self.reads.headers.fetch_add(1, Ordering::Relaxed);
        } else if position == self.fences {
            assert_eq!(output.len() % 512, 0, "fences are whole blocks");
            self.reads.fences.fetch_add(1, Ordering::Relaxed);
        } else {
            assert_eq!(
                output.len(),
                32,
                "only authentication proof reads are allowed"
            );
        }
        self.bytes.read_at(position, output)
    }
}

fn layer(index: usize, terms: usize, reads: &Arc<ProbeReads>) -> Arc<SegmentedLayer> {
    let values: Vec<_> = (0..terms)
        .map(|term| TermValue::iri(format!("urn:source:{index}:term:{term}")))
        .collect();
    let mut builder =
        SegmentedBuilder::new(SegmentedBuildLimits::new(4096, 200_000, 4096, 512, 4).unwrap())
            .unwrap();
    builder.intern_batch(&values, |_, _| {}).unwrap();
    let image = builder.seal().unwrap();
    let mut removals = RdfDatasetBuilder::new();
    for value in &values {
        let id = removals.intern_value(value).unwrap();
        removals.push_quad(id, id, id, None).unwrap();
    }
    let metadata = SegmentedLayerMetadata::new(Some(removals.freeze().unwrap()), None).unwrap();
    Arc::new(
        SegmentedLayer::new(
            Arc::new(HeaderProbe {
                bytes: image.provider(),
                // The fence descriptor is the last field of the header.
                fences: purrdf_core::bytes::read_u64_le(image.bytes(), 481).unwrap() * 512,
                reads: Arc::clone(reads),
            }),
            image.receipt().clone(),
            metadata,
        )
        .unwrap(),
    )
}

fn limits() -> SegmentedReadLimits {
    SegmentedReadLimits::new(4_000_000, 2, 20_000, 10_000_000, 4)
}

fn statement(subject: &str, object: &str, graph: Option<&str>) -> purrdf_core::QuadValues {
    purrdf_core::QuadValues {
        s: TermValue::iri(subject),
        p: TermValue::iri("urn:p"),
        o: TermValue::iri(object),
        g: graph.map(TermValue::iri),
    }
}

fn removal_carrier(rows: &[purrdf_core::QuadValues]) -> Arc<purrdf_core::RdfDataset> {
    statement_carrier([rows, &[], &[]], &[])
}

fn statement_carrier(
    rows: [&[purrdf_core::QuadValues]; 3],
    declarations: &[TermValue],
) -> Arc<purrdf_core::RdfDataset> {
    let mut builder = RdfDatasetBuilder::new();
    for (stream, row) in rows
        .into_iter()
        .enumerate()
        .flat_map(|(stream, rows)| rows.iter().map(move |row| (stream, row)))
    {
        let s = builder.intern_value(&row.s).unwrap();
        let p = builder.intern_value(&row.p).unwrap();
        let o = builder.intern_value(&row.o).unwrap();
        let g = row.g.as_ref().map(|g| builder.intern_value(g).unwrap());
        match stream {
            0 => builder.push_quad(s, p, o, g).unwrap(),
            1 => builder.push_reifier_in_graph(s, o, g).unwrap(),
            2 => builder.push_annotation_in_graph(s, p, o, g).unwrap(),
            _ => unreachable!(),
        }
    }
    for graph in declarations {
        let id = builder.intern_value(graph).unwrap();
        builder.declare_named_graph(id).unwrap();
    }
    builder.freeze().unwrap()
}

fn statement_layer(
    rows: [&[purrdf_core::QuadValues]; 3],
    metadata: SegmentedLayerMetadata,
) -> Arc<SegmentedLayer> {
    let image = statement_image(rows);
    Arc::new(
        SegmentedLayer::new(
            Arc::new(image.provider()),
            image.receipt().clone(),
            metadata,
        )
        .unwrap(),
    )
}

fn statement_image(rows: [&[purrdf_core::QuadValues]; 3]) -> purrdf_core::SegmentedImage {
    let mut builder =
        SegmentedBuilder::new(SegmentedBuildLimits::new(4096, 200_000, 4096, 512, 4).unwrap())
            .unwrap();
    for (stream, rows) in rows.into_iter().enumerate() {
        for row in rows {
            let mut ids = Vec::new();
            let mut values = vec![row.s.clone(), row.p.clone(), row.o.clone()];
            values.extend(row.g.clone());
            builder.intern_batch(&values, |_, id| ids.push(id)).unwrap();
            let row = purrdf_core::QuadIds {
                s: ids[0],
                p: ids[1],
                o: ids[2],
                g: ids.get(3).copied(),
            };
            match stream {
                0 => builder.push_quad(row).unwrap(),
                1 => builder.push_reifier(row.s, row.o, row.g).unwrap(),
                2 => builder.push_annotation(row).unwrap(),
                _ => unreachable!(),
            }
        }
    }
    builder.seal().unwrap()
}

fn persisted_layer_row_orders_disagree_after_shared_identity_translation() {
    use purrdf_core::{
        FallibleDatasetView, SegmentedSession, SegmentedStackSource, ViewOperationStatus,
    };

    let a = statement("urn:a", "urn:value", None);
    let z = statement("urn:z", "urn:value", None);
    let expected = [a.clone(), z.clone()];
    let images = [
        statement_image([&[a.clone(), z.clone()], &[], &[]]),
        statement_image([&[z, a], &[], &[]]),
    ];
    let sessions = images.each_ref().map(|image| {
        SegmentedSession::open(Arc::new(image.provider()), image.receipt(), limits()).unwrap()
    });
    let physical = sessions
        .each_ref()
        .map(|session| session.quads().collect::<Vec<_>>());
    let subjects = sessions
        .each_ref()
        .into_iter()
        .zip(physical.each_ref())
        .map(|(session, rows)| {
            rows.iter()
                .map(|row| session.term_value(row.s).unwrap())
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        subjects[0],
        [TermValue::iri("urn:a"), TermValue::iri("urn:z")]
    );
    assert_eq!(
        subjects[1],
        [TermValue::iri("urn:z"), TermValue::iri("urn:a")]
    );
    for rows in &physical {
        assert!(rows.windows(2).all(|pair| pair[0].s < pair[1].s));
    }

    let layers = images
        .iter()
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
        .collect();
    let mut stack = SegmentedStack::default();
    stack.publish(layers, limits()).unwrap();
    let snapshot = stack.snapshot().unwrap();
    let query = snapshot.query(limits()).unwrap();
    let shared = physical
        .iter()
        .enumerate()
        .map(|(layer, rows)| {
            rows.iter()
                .map(|row| {
                    query
                        .intern_source_term(SegmentedStackSource::Layer(layer), row.s.index())
                        .unwrap()
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(shared[0][0], shared[1][1]);
    assert_eq!(shared[0][1], shared[1][0]);
    assert!(shared[0][0] < shared[0][1]);
    assert!(
        shared[1][0] > shared[1][1],
        "identity translation does not preserve row order"
    );
    let actual = query
        .quads()
        .map(|row| purrdf_core::QuadValues {
            s: query.term_value(row.s).unwrap().value().clone(),
            p: query.term_value(row.p).unwrap().value().clone(),
            o: query.term_value(row.o).unwrap().value().clone(),
            g: row
                .g
                .map(|graph| query.term_value(graph).unwrap().value().clone()),
        })
        .collect::<Vec<_>>();
    assert_eq!(actual.len(), expected.len(), "duplicate rows are removed");
    for row in expected {
        assert!(actual.contains(&row), "expected {row:?}, got {actual:?}");
    }
    assert!(matches!(
        query.operation_status(),
        ViewOperationStatus::Ready { .. }
    ));
}

fn statement_probes_keep_graph_scope_and_later_removals() {
    use purrdf_core::{
        FallibleDatasetView, GraphMatch, ProbePattern, SegmentedResidentHead,
        StatementIndexSupport, ViewOperationStatus,
    };

    let graph = "urn:probe:graph";
    let triple = |object| TermValue::Triple {
        s: TermValue::iri("urn:probe:subject").into(),
        p: TermValue::iri("urn:probe:predicate").into(),
        o: TermValue::iri(object).into(),
    };
    let declare = |reifier: &str, target, graph: Option<&str>| {
        let mut declaration = statement(reifier, "urn:unused", graph);
        declaration.p = TermValue::iri(purrdf_iri::vocab::rdf::REIFIES);
        declaration.o = target;
        declaration
    };
    let left = triple("urn:probe:left");
    let right = triple("urn:probe:right");
    let removed_binding = declare("urn:probe:shared", left.clone(), Some(graph));
    let kept_binding = declare("urn:probe:shared", right.clone(), Some(graph));
    let other_binding = declare("urn:probe:other", left.clone(), Some(graph));
    let default_binding = declare("urn:probe:default", left.clone(), None);
    let removed_annotation = statement("urn:probe:shared", "urn:probe:old", Some(graph));
    let kept_annotation = statement("urn:probe:shared", "urn:probe:new", Some(graph));
    let default_annotation = statement("urn:probe:default", "urn:probe:new", None);
    let shadowed_annotation = statement("urn:probe:shadowed", "urn:probe:new", None);
    // Span more than one posting page with the same target. These additional
    // declarations must never enter a named-graph probe.
    const EXTRA_DEFAULT_BINDINGS: usize = 18;
    let mut first_bindings = vec![
        removed_binding.clone(),
        kept_binding.clone(),
        other_binding,
        default_binding,
    ];
    first_bindings.extend(
        (0..EXTRA_DEFAULT_BINDINGS)
            .map(|index| declare(&format!("urn:probe:default:{index:02}"), left.clone(), None)),
    );
    let first = statement_layer(
        [
            &[],
            &first_bindings,
            &[
                removed_annotation.clone(),
                default_annotation,
                shadowed_annotation.clone(),
            ],
        ],
        SegmentedLayerMetadata::default(),
    );
    // The newer exact ordinary row shadows the older annotation. Ordinary
    // neighbors with the same key must not enter the annotation answer.
    let mut asserted = vec![shadowed_annotation];
    asserted.extend((0..24).map(|index| {
        statement(
            &format!("urn:probe:asserted:{index:02}"),
            "urn:probe:new",
            Some(graph),
        )
    }));
    let later = statement_layer(
        [&asserted, &[], std::slice::from_ref(&kept_annotation)],
        SegmentedLayerMetadata::new(
            Some(removal_carrier(&[removed_binding, removed_annotation])),
            None,
        )
        .unwrap(),
    );
    let mut stack = SegmentedStack::default();
    stack.publish(vec![first, later], limits()).unwrap();
    let head = statement_carrier(
        [&[], &[kept_binding], std::slice::from_ref(&kept_annotation)],
        &[],
    );
    stack.set_head(Some(
        SegmentedResidentHead::new(head, SegmentedLayerMetadata::default()).unwrap(),
    ));
    let snapshot = stack.snapshot().unwrap();
    let view = snapshot.query(limits()).unwrap();
    let id = |value: &TermValue| view.term_id_by_value(value).unwrap().unwrap();
    let graph_value = TermValue::iri(graph);
    let graph = GraphMatch::Named(id(&graph_value));
    let left = id(&left);
    let right = id(&right);
    let left_rows: Vec<_> = view
        .reifier_quads_in_graph(graph)
        .filter(|row| row.o == left)
        .collect();
    assert_eq!(left_rows.len(), 1);
    assert_eq!(left_rows[0].s, id(&TermValue::iri("urn:probe:other")));
    assert_eq!(
        view.reifier_quads_for_target(left, graph)
            .collect::<Vec<_>>(),
        left_rows
    );

    let all_left: Vec<_> = view.reifier_quads().filter(|row| row.o == left).collect();
    assert_eq!(
        all_left.len(),
        2 + EXTRA_DEFAULT_BINDINGS,
        "the exact key spans posting pages and both graph scopes"
    );
    assert_eq!(
        view.reifier_quads_for_target(left, GraphMatch::Any)
            .collect::<Vec<_>>(),
        all_left
    );

    let survivor = id(&TermValue::iri("urn:probe:shared"));
    let components = [None, None, Some(id(&TermValue::iri("urn:probe:right")))];
    let right_rows: Vec<_> = view
        .reifier_quads_in_graph(graph)
        .filter(|row| row.o == right)
        .collect();
    assert_eq!(right_rows.len(), 1);
    assert_eq!(right_rows[0].s, survivor);
    let p = id(&kept_annotation.p);
    let o = id(&kept_annotation.o);
    let annotations: Vec<_> = view.annotation_quads_in_graph(graph).collect();
    assert_eq!(annotations.len(), 1);
    assert_eq!(annotations[0].s, survivor);
    assert_eq!(
        view.annotation_quads_for_pattern(Some(p), Some(o), graph)
            .collect::<Vec<_>>(),
        annotations
    );
    let all_new_annotations: Vec<_> = view
        .annotation_quads()
        .filter(|row| row.p == p && row.o == o)
        .collect();
    assert_eq!(
        all_new_annotations.len(),
        2,
        "one annotation key selects both graph partitions"
    );
    assert_eq!(
        view.annotation_quads_for_pattern(Some(p), Some(o), GraphMatch::Any)
            .collect::<Vec<_>>(),
        all_new_annotations
    );
    assert_eq!(
        view.reifier_quads_for_components(components, graph)
            .collect::<Vec<_>>(),
        right_rows
    );
    let reifies = id(&TermValue::iri(purrdf_iri::vocab::rdf::REIFIES));
    assert_eq!(view.statement_indexes(), StatementIndexSupport::INDEXED);
    assert!(
        view.statement_cardinality_estimate(
            ProbePattern {
                s: None,
                p: Some(reifies),
                o: Some(right),
                g: graph,
            },
            components,
        )
        .is_some_and(|estimate| estimate >= 1)
    );
    view.check_ready().unwrap();

    let bounded = |requests| {
        let view = snapshot.query(SegmentedReadLimits::new(
            4_000_000, 2, requests, 10_000_000, 4,
        ))?;
        let target = view.term_id_by_value(&triple("urn:probe:left"))?.unwrap();
        let graph = GraphMatch::Named(view.term_id_by_value(&graph_value)?.unwrap());
        let reads = || -> Result<u32, SegmentedError> {
            view.check_ready()?;
            let ViewOperationStatus::Ready { evidence } = view.operation_status() else {
                panic!("a successful bounded probe retains its request evidence");
            };
            Ok(u32::try_from(evidence.request_count()).unwrap())
        };
        let before = reads()?;
        assert!(
            view.statement_cardinality_estimate(
                ProbePattern {
                    s: None,
                    p: None,
                    o: Some(target),
                    g: graph,
                },
                [None; 3],
            )
            .is_some_and(|bound| bound >= 1)
        );
        assert_eq!(reads()?, before, "the planner must not spend requests");
        let matches = view.reifier_quads_for_target(target, graph).count();
        Ok((matches, reads()?))
    };
    let (matches, required) = bounded(limits().requests()).unwrap();
    assert_eq!(matches, 1);
    assert_eq!(bounded(required).unwrap(), (1, required));
    assert_eq!(
        bounded(required - 1),
        Err(SegmentedError::EvidenceExhausted)
    );
}

fn generated_chronological_publications_match_eager_typed_seals() {
    use purrdf_core::{
        BlankScope, InMemoryPageProvider, PackBuilder, PagedDataset, PagedQueryLimits, PagedStack,
        canonical_paged_seal,
    };
    use purrdf_testkit::rng::SplitMix64;
    use std::num::NonZeroUsize;
    let page_rows = NonZeroUsize::new(3).unwrap();
    for seed in 0..16 {
        let mut draws = SplitMix64::new(seed);
        let mut value = statement("urn:s", "urn:unused", Some("urn:g"));
        value.s = TermValue::Blank {
            label: "same".into(),
            scope: BlankScope(7),
        };
        value.o = TermValue::Triple {
            s: TermValue::Blank {
                label: "same".into(),
                scope: BlankScope(8),
            }
            .into(),
            p: TermValue::iri("urn:p").into(),
            o: TermValue::typed_literal(
                format!("[_:{}]", BlankScope(9).qualify_label("embedded")),
                purrdf_cdt::CDT_LIST,
            )
            .into(),
        };
        let annotation = statement("urn:r", "urn:value", Some("urn:g"));
        let mut declaration = statement("urn:r", "urn:unused", Some("urn:g"));
        declaration.p = TermValue::iri(purrdf_iri::vocab::rdf::REIFIES);
        declaration.o = value.o.clone();
        let universe = [&value, &annotation, &declaration];
        let empty = Arc::new(
            PagedDataset::from_provider(Arc::new(InMemoryPageProvider::new(Vec::new()))).unwrap(),
        );
        let mut paged = PagedStack::new(vec![empty]).unwrap();
        let mut stack = SegmentedStack::default();
        let mut layers = Vec::new();
        for generation in 0..8 {
            let choice = draws.next_u64();
            let ordinary: Vec<_> = [&value, &annotation]
                .into_iter()
                .enumerate()
                .filter(|(index, _)| choice & (1 << index) != 0)
                .map(|(_, row)| row.clone())
                .collect();
            let reifiers: Vec<_> = (choice & 4 != 0)
                .then(|| declaration.clone())
                .into_iter()
                .collect();
            let annotations: Vec<_> = (choice & 8 != 0)
                .then(|| annotation.clone())
                .into_iter()
                .collect();
            let removed: Vec<_> = universe
                .into_iter()
                .enumerate()
                .filter(|(index, _)| choice & (16 << index) != 0)
                .map(|(_, row)| row.clone())
                .collect();
            let declared: Vec<_> = (choice & 128 != 0)
                .then(|| TermValue::iri(format!("urn:explicit:{}", generation % 2)))
                .into_iter()
                .collect();
            let rows = [
                ordinary.as_slice(),
                reifiers.as_slice(),
                annotations.as_slice(),
            ];
            let resident = statement_carrier(rows, &declared);
            let source = Arc::new(
                PagedDataset::from_provider(Arc::new(InMemoryPageProvider::new(vec![resident])))
                    .unwrap(),
            );
            paged.append(source, removed.clone()).unwrap();
            let metadata = SegmentedLayerMetadata::new(
                Some(removal_carrier(&removed)),
                Some(statement_carrier([&[], &[], &[]], &declared)),
            )
            .unwrap();
            layers.push(statement_layer(rows, metadata));
            stack.publish(layers.clone(), limits()).unwrap();
            let snapshot = stack.snapshot().unwrap();
            let query = snapshot.query(limits()).unwrap();
            // Keyed access must preserve the same historical classification,
            // removal, graph and ordering semantics as the effective streams.
            if let Some(reifier) = query.term_id_by_value(&TermValue::iri("urn:r")).unwrap() {
                assert_eq!(
                    query.reifier_quads_of(reifier).collect::<Vec<_>>(),
                    query
                        .reifier_quads()
                        .filter(|row| row.s == reifier)
                        .collect::<Vec<_>>()
                );
                assert_eq!(
                    query.annotations_of_with_graph(reifier).collect::<Vec<_>>(),
                    query
                        .annotation_quads()
                        .filter(|row| row.s == reifier)
                        .map(|row| (row.p, row.o, row.g))
                        .collect::<Vec<_>>()
                );
            }
            let sparse_fold = canonical_paged_seal(
                &query,
                page_rows,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None,
                ),
            )
            .unwrap();
            query.check_ready().unwrap();
            let eager_fold = paged
                .snapshot()
                .unwrap()
                .compact(
                    PagedQueryLimits::UNBOUNDED,
                    page_rows,
                    &mut purrdf_core::CanonicalizationControl::new(
                        purrdf_core::CANON_CORPUS_POLICY,
                        None,
                    ),
                )
                .unwrap();
            // Cross the owned reference boundary explicitly: checked query reads
            // materialize resident datasets before pack results retain allocations.
            let sparse_reference = purrdf_core::dataset_from_view(
                &sparse_fold.query_view(PagedQueryLimits::UNBOUNDED),
            )
            .unwrap();
            let eager_reference =
                purrdf_core::dataset_from_view(&eager_fold.query_view(PagedQueryLimits::UNBOUNDED))
                    .unwrap();
            let sparse_bytes = PackBuilder::build_bytes(
                &sparse_reference,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None,
                ),
            )
            .unwrap();
            let eager_bytes = PackBuilder::build_bytes(
                &eager_reference,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None,
                ),
            )
            .unwrap();
            assert_eq!(
                sparse_bytes, eager_bytes,
                "seed={seed}, generation={generation}"
            );
        }
    }
}

fn empty_certified_streams_do_not_probe_dictionary_for_bound_head_row() {
    use purrdf_core::{
        DatasetView, FallibleDatasetView, GraphMatch, SegmentedResidentHead, ViewOperationStatus,
    };
    let reads = Arc::new(ProbeReads::default());
    // This provider rejects every read of a dictionary, index or row block, despite
    // its nonempty dictionary and historical removal carrier.
    let sealed = layer(0, 10, &reads);
    let mut stack = SegmentedStack::default();
    stack.publish(vec![sealed], limits()).unwrap();
    let row = statement("urn:head-only", "urn:object", None);
    stack.set_head(Some(
        SegmentedResidentHead::new(
            removal_carrier(std::slice::from_ref(&row)),
            SegmentedLayerMetadata::default(),
        )
        .unwrap(),
    ));
    let snapshot = stack.snapshot().unwrap();
    let query = snapshot.query(limits()).unwrap();
    let ViewOperationStatus::Ready { evidence: before } = query.operation_status() else {
        panic!("header-only open must be ready");
    };
    let subject = query
        .intern_source_term(purrdf_core::SegmentedStackSource::Head, 0)
        .unwrap();
    assert_eq!(
        query
            .quads_for_pattern(Some(subject), None, None, GraphMatch::Any)
            .count(),
        1
    );
    assert_eq!(query.annotation_quads().count(), 0);
    assert_eq!(query.reifier_quads().count(), 0);
    let ViewOperationStatus::Ready { evidence: after } = query.operation_status() else {
        panic!("empty sealed tables need no dictionary probes");
    };
    assert_eq!(after.request_count(), before.request_count());
    assert_eq!(after.io_bytes(), before.io_bytes());
    assert_eq!(reads.counts(), [2, 1]);
}

fn persisted_purge_rewrites_only_affected_source_and_releases_old_pins_last() {
    use purrdf_core::{DatasetView, FallibleDatasetView, ViewOperationStatus};
    let secret = "purged-private-lexical-marker-495";
    let datatype = "urn:purged-private-datatype-495";
    let mut private = statement("urn:private", "urn:unused", None);
    private.o = TermValue::typed_literal(secret, datatype);
    let kept = statement("urn:kept", "urn:public", None);
    let untouched = statement_image([&[statement("urn:untouched", "urn:other", None)], &[], &[]]);
    let original = statement_image([&[private.clone(), kept.clone()], &[], &[]]);
    for removed in [secret, datatype] {
        assert!(
            original
                .bytes()
                .windows(removed.len())
                .any(|b| b == removed.as_bytes())
        );
    }
    let original_provider = Arc::new(original.provider());
    let original_weak = Arc::downgrade(&original_provider);
    let original_layer = Arc::new(
        SegmentedLayer::new(
            original_provider.clone(),
            original.receipt().clone(),
            SegmentedLayerMetadata::default(),
        )
        .unwrap(),
    );
    let original_layer_weak = Arc::downgrade(&original_layer);
    let untouched_provider = Arc::new(untouched.provider());
    let untouched_layer = Arc::new(
        SegmentedLayer::new(
            untouched_provider.clone(),
            untouched.receipt().clone(),
            SegmentedLayerMetadata::default(),
        )
        .unwrap(),
    );
    let mut stack = SegmentedStack::default();
    stack
        .publish(vec![original_layer, Arc::clone(&untouched_layer)], limits())
        .unwrap();
    drop(original_provider);
    drop(original);
    let old = stack.snapshot().unwrap();
    let old_query = old.query(limits()).unwrap();
    let private_id = old_query.term_id_by_value(&private.o).unwrap().unwrap();
    let ViewOperationStatus::Ready { evidence } = old_query.operation_status() else {
        panic!("original publication must be ready");
    };

    // Encode a real successor from retained values. No dictionary or term ID
    // from the original segment is carried into the replacement image.
    let successor = statement_image([std::slice::from_ref(&kept), &[], &[]]);
    let drift = Arc::new(AtomicBool::new(false));
    let successor_provider = Arc::new(Drift {
        bytes: successor.provider(),
        drift: Arc::clone(&drift),
    });
    let successor_layer = Arc::new(
        SegmentedLayer::new(
            successor_provider.clone(),
            successor.receipt().clone(),
            SegmentedLayerMetadata::default(),
        )
        .unwrap(),
    );
    let replacement = || vec![Arc::clone(&successor_layer), Arc::clone(&untouched_layer)];
    assert_eq!(
        stack.publish(
            replacement(),
            SegmentedReadLimits::new(4_000_000, 2, 0, 10_000_000, 4)
        ),
        Err(SegmentedError::EvidenceExhausted),
    );
    assert_eq!(stack.snapshot().unwrap(), old);
    drift.store(true, Ordering::Relaxed);
    assert_eq!(
        stack.publish(replacement(), limits()),
        Err(SegmentedError::SnapshotMismatch)
    );
    assert_eq!(stack.snapshot().unwrap(), old);
    drift.store(false, Ordering::Relaxed);
    stack.publish(replacement(), limits()).unwrap();
    let current = stack.snapshot().unwrap();
    assert!(Arc::ptr_eq(&current.layers()[1], &untouched_layer));
    assert_eq!(current.layers()[1].receipt(), untouched.receipt());
    let query = current.query(limits()).unwrap();
    assert_eq!(query.quads().count(), 2);
    assert_eq!(query.term_id_by_value(&private.o).unwrap(), None);
    assert_eq!(
        query.term_id_by_value(&TermValue::iri(datatype)).unwrap(),
        None
    );
    query.check_ready().unwrap();
    assert_eq!(
        old_query.term_value(private_id).unwrap().value(),
        &private.o
    );
    old_query.check_ready().unwrap();
    drop(old_query);
    drop(old);
    assert!(original_weak.upgrade().is_some());
    assert!(original_layer_weak.upgrade().is_some());
    assert_eq!(evidence.identity().layers().len(), 2);
    drop(evidence);
    assert!(original_weak.upgrade().is_none());
    assert!(original_layer_weak.upgrade().is_none());

    // Read the consumer-owned persisted providers after the last original pin
    // is gone: membership-only deletion would leave this lexical scan failing.
    for provider in [
        successor_provider.as_ref() as &dyn SegmentedProvider,
        untouched_provider.as_ref(),
    ] {
        let mut bytes = vec![0; usize::try_from(provider.byte_len()).unwrap()];
        provider.read_at(0, &mut bytes).unwrap();
        for removed in [secret, datatype] {
            assert!(
                !bytes
                    .windows(removed.len())
                    .any(|b| b == removed.as_bytes())
            );
        }
        if provider.snapshot() == untouched.receipt().snapshot() {
            assert_eq!(bytes.as_slice(), untouched.bytes());
        }
    }
}

fn ordinary_quads_keep_their_authored_kind_across_layer_partitions() {
    use purrdf_core::{GraphMatch, QuadValues};
    for graph in [None, Some("urn:graph")] {
        let rows = [
            statement("urn:x", "urn:a", graph),
            statement("urn:x", "urn:b", graph),
        ];
        let declaration = QuadValues {
            g: graph.map(TermValue::iri),
            ..QuadValues::triple(
                TermValue::iri("urn:x"),
                TermValue::iri(purrdf_iri::vocab::rdf::REIFIES),
                TermValue::Triple {
                    s: TermValue::iri("urn:ts").into(),
                    p: TermValue::iri("urn:tp").into(),
                    o: TermValue::iri("urn:to").into(),
                },
            )
        };
        let declared = std::slice::from_ref(&declaration);
        let sources = [
            statement_layer([&[], declared, &[]], SegmentedLayerMetadata::default()),
            statement_layer([&rows[..1], &[], &[]], SegmentedLayerMetadata::default()),
            statement_layer([&rows[1..], &[], &[]], SegmentedLayerMetadata::default()),
        ];
        let combined = statement_layer([&rows, declared, &[]], SegmentedLayerMetadata::default());
        let mut stack = SegmentedStack::default();
        for (layers, reifiers) in [
            (vec![Arc::clone(&combined)], 1),
            (vec![Arc::clone(&sources[1]), Arc::clone(&sources[2])], 0),
        ]
        .into_iter()
        .chain(
            [
                [0, 1, 2],
                [0, 2, 1],
                [1, 0, 2],
                [1, 2, 0],
                [2, 0, 1],
                [2, 1, 0],
            ]
            .into_iter()
            .map(|order| (order.map(|index| Arc::clone(&sources[index])).to_vec(), 1)),
        ) {
            stack.publish(layers, limits()).unwrap();
            let snapshot = stack.snapshot().unwrap();
            let query = snapshot.query(limits()).unwrap();
            assert_eq!(
                (
                    query.quads().count(),
                    query.reifier_quads().count(),
                    query.annotation_quads().count()
                ),
                (2, reifiers, 0),
                "authored ordinary rows must not depend on partitioning: {graph:?}",
            );
            let subject = query.term_id_by_value(&rows[0].s).unwrap().unwrap();
            let predicate = query.term_id_by_value(&rows[0].p).unwrap().unwrap();
            let scope = graph.map_or(GraphMatch::Default, |graph| {
                GraphMatch::Named(
                    query
                        .term_id_by_value(&TermValue::iri(graph))
                        .unwrap()
                        .unwrap(),
                )
            });
            let mut objects: Vec<_> = query
                .quads_for_pattern(Some(subject), Some(predicate), None, scope)
                .map(|row| query.term_value(row.o).unwrap().value().clone())
                .collect();
            objects.sort();
            assert_eq!(objects, [TermValue::iri("urn:a"), TermValue::iri("urn:b")]);
            assert!(query.read_error().is_none());
            query.check_ready().unwrap();
        }
    }
}

fn chronological_view_removes_reinserts_and_preserves_explicit_empty_graphs() {
    use purrdf_core::{DatasetView, GraphMatch};
    let a = statement("urn:s", "urn:a", Some("urn:implicit"));
    let b = statement("urn:s", "urn:b", None);
    let first = statement_layer(
        [&[a.clone(), b.clone()], &[], &[]],
        SegmentedLayerMetadata::default(),
    );
    let mut declarations = RdfDatasetBuilder::new();
    let graph = declarations.intern_iri("urn:explicit").unwrap();
    declarations.declare_named_graph(graph).unwrap();
    let erased = statement_layer(
        [&[], &[], &[]],
        SegmentedLayerMetadata::new(
            Some(removal_carrier(&[a, b.clone()])),
            Some(declarations.freeze().unwrap()),
        )
        .unwrap(),
    );
    let mut stack = SegmentedStack::default();
    stack
        .publish(vec![Arc::clone(&first), Arc::clone(&erased)], limits())
        .unwrap();
    let snapshot = stack.snapshot().unwrap();
    let query = snapshot.query(limits()).unwrap();
    assert_eq!(query.quads().count(), 0);
    let graphs: Vec<_> = query
        .named_graphs()
        .map(|id| query.term_value(id).unwrap().value().clone())
        .collect();
    assert_eq!(graphs, [TermValue::iri("urn:explicit")]);
    query.check_ready().unwrap();

    let latest = statement_layer(
        [std::slice::from_ref(&b), &[], &[]],
        SegmentedLayerMetadata::default(),
    );
    stack
        .publish(vec![first, erased, latest], limits())
        .unwrap();
    let next = stack.snapshot().unwrap();
    let query = next.query(limits()).unwrap();
    let subject = query.term_id_by_value(&b.s).unwrap().unwrap();
    let rows: Vec<_> = query
        .quads_for_pattern(Some(subject), None, None, GraphMatch::Any)
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(query.term_value(rows[0].o).unwrap().value(), &b.o);
    let missing = query.intern_source_term(purrdf_core::SegmentedStackSource::Layer(0), u64::MAX);
    assert!(missing.is_err());
    assert!(query.read_error().is_some());
    assert_eq!(
        query.quads().count(),
        0,
        "failure never becomes an unbound scan"
    );
}

fn reifier_scans_keep_scoped_bindings_and_suppress_cross_source_duplicates() {
    use purrdf_core::{BlankScope, QuadValues, SegmentedResidentHead};

    let binding = |scope, graph| QuadValues {
        s: TermValue::Blank {
            label: "reifier".into(),
            scope: BlankScope(scope),
        },
        p: TermValue::iri(purrdf_iri::vocab::rdf::REIFIES),
        o: TermValue::Triple {
            s: TermValue::iri("urn:subject").into(),
            p: TermValue::iri("urn:predicate").into(),
            o: TermValue::simple_literal("value").into(),
        },
        g: graph,
    };
    let expected = [
        binding(7, None),
        binding(7, Some(TermValue::iri("urn:graph"))),
        binding(8, None),
    ];
    let layer = statement_layer([&[], &expected, &[]], SegmentedLayerMetadata::default());
    let head = statement_carrier([&[], &expected, &[]], &[]);
    for (use_image, use_head) in [(true, false), (false, true), (true, true)] {
        let mut stack = SegmentedStack::default();
        if use_image {
            stack.publish(vec![Arc::clone(&layer)], limits()).unwrap();
        }
        if use_head {
            stack.set_head(Some(
                SegmentedResidentHead::new(Arc::clone(&head), SegmentedLayerMetadata::default())
                    .unwrap(),
            ));
        }
        let snapshot = stack.snapshot().unwrap();
        let query = snapshot.query(limits()).unwrap();
        let value = |id| DatasetView::term_value(&query, id).unwrap();
        let mut rows: Vec<_> = query
            .reifier_quads()
            .map(|row| QuadValues {
                s: value(row.s),
                p: value(row.p),
                o: value(row.o),
                g: row.g.map(value),
            })
            .collect();
        query.check_ready().unwrap();
        rows.sort_unstable_by(|a, b| (&a.s, &a.g).cmp(&(&b.s, &b.g)));
        assert_eq!(rows, expected);
    }
}

fn one_source_reifier_scan_preserves_the_original_read_refusal() {
    use purrdf_core::QuadValues;

    const REFUSAL: SegmentedError = SegmentedError::Provider {
        operation: "read reifier source",
        host_code: Some(17),
    };

    #[derive(Debug)]
    struct RefusingReads {
        bytes: SegmentedBytes,
        enabled: Arc<AtomicBool>,
    }

    impl SegmentedProvider for RefusingReads {
        fn snapshot(&self) -> SegmentedSnapshot {
            self.bytes.snapshot()
        }

        fn byte_len(&self) -> u64 {
            self.bytes.byte_len()
        }

        fn read_at(&self, position: u64, output: &mut [u8]) -> Result<(), SegmentedError> {
            if self.enabled.load(Ordering::Relaxed) && position != 0 {
                return Err(REFUSAL);
            }
            self.bytes.read_at(position, output)
        }
    }

    let rows = [QuadValues {
        s: TermValue::iri("urn:reifier"),
        p: TermValue::iri(purrdf_iri::vocab::rdf::REIFIES),
        o: TermValue::Triple {
            s: TermValue::iri("urn:subject").into(),
            p: TermValue::iri("urn:predicate").into(),
            o: TermValue::simple_literal("value").into(),
        },
        g: None,
    }];
    let image = statement_image([&[], &rows, &[]]);
    let enabled = Arc::new(AtomicBool::new(false));
    let layer = SegmentedLayer::new(
        Arc::new(RefusingReads {
            bytes: image.provider(),
            enabled: Arc::clone(&enabled),
        }),
        image.receipt().clone(),
        SegmentedLayerMetadata::default(),
    )
    .unwrap();
    let mut stack = SegmentedStack::default();
    stack.publish(vec![Arc::new(layer)], limits()).unwrap();
    let snapshot = stack.snapshot().unwrap();
    let query = snapshot.query(limits()).unwrap();
    enabled.store(true, Ordering::Relaxed);
    assert!(query.reifier_quads().next().is_none());
    assert_eq!(query.check_ready(), Err(REFUSAL));
    enabled.store(false, Ordering::Relaxed);
    assert!(query.reifier_quads().next().is_none());
    assert_eq!(query.check_ready(), Err(REFUSAL));
}

fn layered_removal_translation_preserves_chronological_visibility() {
    use purrdf_core::QuadValues;

    for (count, shared) in [(32, true), (128, true), (128, false)] {
        let iri = |field, ordinal| {
            TermValue::iri(format!(
                "urn:translation:{field}:{ordinal:04}:a-long-value-to-observe-materialization"
            ))
        };
        let mut expected: Vec<_> = (0..count)
            .map(|ordinal| {
                let key = if shared { 0 } else { ordinal };
                QuadValues {
                    s: iri("subject", key),
                    p: iri("predicate", key),
                    o: iri("object", ordinal),
                    g: Some(iri("graph", key)),
                }
            })
            .collect();
        let initial = statement_layer([&expected, &[], &[]], SegmentedLayerMetadata::default());
        let retained = expected[count / 2].clone();
        let discarded = expected.remove(count - 1);
        let mut unrelated = expected[0].clone();
        unrelated.o = iri("object", count);
        let mut layers = vec![initial];
        for removed in [[retained.clone()], [discarded], [unrelated]] {
            let metadata =
                SegmentedLayerMetadata::new(Some(removal_carrier(&removed)), None).unwrap();
            layers.push(statement_layer([&[], &[], &[]], metadata));
        }
        layers.push(statement_layer(
            [&[retained], &[], &[]],
            SegmentedLayerMetadata::default(),
        ));
        let mut stack = SegmentedStack::default();
        stack.publish(layers, limits()).unwrap();
        let snapshot = stack.snapshot().unwrap();
        let query = snapshot.query(limits()).unwrap();
        let mut ids = Vec::with_capacity(count);
        let window = CurrentThreadWindow::open();
        ids.extend(query.quads());
        let work = window.close();
        query.check_ready().unwrap();

        let value = |id| query.term_value(id).unwrap().value().clone();
        let mut actual: Vec<_> = ids
            .into_iter()
            .map(|row| QuadValues {
                s: value(row.s),
                p: value(row.p),
                o: value(row.o),
                g: row.g.map(value),
            })
            .collect();
        actual.sort_unstable_by(|a, b| a.o.cmp(&b.o));
        assert_eq!(actual, expected);
        if shared {
            // The scan still pays for distinct objects, admitted identities,
            // and statement reads. Reusing the shared terms stays below the
            // work of materializing them for every removal carrier and row.
            assert!(work.allocations < 10 * count as u64, "{work:?}");
        }
    }
}

fn effective_annotation_classification_uses_original_chronology_and_first_occurrence() {
    use purrdf_core::DatasetView;
    let annotations: Vec<_> = (0..4)
        .map(|index| statement("urn:r", &format!("urn:value:{index}"), Some("urn:g")))
        .collect();
    let mut declaration = statement("urn:r", "urn:unused", Some("urn:g"));
    declaration.p = TermValue::iri(purrdf_iri::vocab::rdf::REIFIES);
    declaration.o = TermValue::Triple {
        s: Box::new(TermValue::iri("urn:s")).into(),
        p: Box::new(TermValue::iri("urn:p")).into(),
        o: Box::new(TermValue::iri("urn:o")).into(),
    };
    let initial = statement_layer(
        [&[], std::slice::from_ref(&declaration), &annotations],
        SegmentedLayerMetadata::default(),
    );
    let removal = statement_layer(
        [&[], &[], &[]],
        SegmentedLayerMetadata::new(
            Some(removal_carrier(std::slice::from_ref(&declaration))),
            None,
        )
        .unwrap(),
    );
    let orphan = statement_layer([&[], &[], &annotations], SegmentedLayerMetadata::default());
    let ordinary = statement_layer([&annotations, &[], &[]], SegmentedLayerMetadata::default());
    let mut stack = SegmentedStack::default();
    let mut revisions = purrdf_core::FastSet::default();
    for (layers, expected) in [
        (vec![Arc::clone(&initial)], (0, 1, 4)),
        (vec![Arc::clone(&initial), Arc::clone(&removal)], (4, 0, 0)),
        (
            vec![Arc::clone(&initial), Arc::clone(&removal), orphan],
            (0, 0, 4),
        ),
        (vec![Arc::clone(&initial), ordinary], (4, 1, 0)),
    ] {
        let layered = layers.len() > 1;
        stack.publish(layers, limits()).unwrap();
        let snapshot = stack.snapshot().unwrap();
        let query = snapshot.query(limits()).unwrap();
        let untouched = query.touched_terms();
        let before = query.statistics().unwrap().fingerprint();
        query
            .statistics()
            .unwrap()
            .stream_rows(
                purrdf_core::GraphMatch::Any,
                purrdf_core::StatisticsStream::Asserted,
            )
            .unwrap();
        assert_eq!(
            query.touched_terms(),
            untouched,
            "unbound statistics do not mint dictionary values"
        );
        let predicate = query
            .term_id_by_value(&TermValue::iri("urn:p"))
            .unwrap()
            .unwrap();
        let revision =
            statistics::assert_chronological_counts(&query, predicate, expected.into(), layered);
        assert_eq!(revision, before);
        assert!(
            revisions.insert(revision),
            "different publication prefixes have different revisions"
        );
        assert_eq!(
            (
                query.quads().count(),
                query.reifier_quads().count(),
                query.annotation_quads().count()
            ),
            expected,
            "original operational cause: {:?}",
            query.read_error()
        );
        let reifier = query
            .term_id_by_value(&TermValue::iri("urn:r"))
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                query.reifier_quads_of(reifier).count(),
                query.annotations_of_with_graph(reifier).count(),
            ),
            (expected.1, expected.2),
            "keyed access retains every annotation and its original classification"
        );
        query.check_ready().unwrap();
    }
}

fn removal_only_minted_nested_scoped_value_roundtrips_through_dataset_view() {
    use purrdf_core::{BlankScope, DatasetView, SegmentedStackSource, TermGuard};
    let value = TermValue::Triple {
        s: TermValue::Blank {
            label: "only-removed".into(),
            scope: BlankScope(43),
        }
        .into(),
        p: TermValue::iri("urn:p").into(),
        o: TermValue::typed_literal("nested", purrdf_xsd::datatype::XSD_STRING).into(),
    };
    let mut removals = RdfDatasetBuilder::new();
    let local = removals.intern_value(&value).unwrap();
    let metadata = SegmentedLayerMetadata::new(Some(removals.freeze().unwrap()), None).unwrap();
    let mut stack = SegmentedStack::default();
    stack
        .publish(vec![statement_layer([&[], &[], &[]], metadata)], limits())
        .unwrap();
    let snapshot = stack.snapshot().unwrap();
    let query = snapshot.query(limits()).unwrap();
    let id = query
        .intern_source_term(SegmentedStackSource::Removals(0), local.index() as u64)
        .unwrap();
    assert_eq!(query.term_id_by_value(&value).unwrap(), Some(id));
    assert_eq!(DatasetView::term_value(&query, id).unwrap(), value);
    let guard = query.resolve(id).unwrap();
    let purrdf_core::TermRef::Triple { s, .. } = guard.term() else {
        panic!("expected quoted term");
    };
    assert_eq!(
        query
            .term_id_by_value(&TermValue::Blank {
                label: "only-removed".into(),
                scope: BlankScope(43)
            })
            .unwrap(),
        Some(s)
    );
    assert!(
        query
            .term_id_by_value(&TermValue::Blank {
                label: "only-removed".into(),
                scope: BlankScope(44)
            })
            .unwrap()
            .is_none()
    );
    query.check_ready().unwrap();
}

fn fallible_evidence_pins_complete_publication_and_immutable_request_prefix() {
    use purrdf_core::{
        DatasetView, FallibleDatasetView, SegmentedResidentHead, ViewOperationStatus,
    };
    let row = statement("urn:s", "urn:o", None);
    let sealed = statement_layer(
        [std::slice::from_ref(&row), &[], &[]],
        SegmentedLayerMetadata::default(),
    );
    let sealed_weak = Arc::downgrade(&sealed);
    let mut removed = RdfDatasetBuilder::new();
    removed
        .intern_value(&TermValue::simple_literal("r".repeat(50_000)))
        .unwrap();
    let removed = removed.freeze().unwrap();
    let removed_weak = Arc::downgrade(&removed);
    let mut declared = RdfDatasetBuilder::new();
    let graph = declared
        .intern_iri(&format!("urn:{}", "g".repeat(80_000)))
        .unwrap();
    declared.declare_named_graph(graph).unwrap();
    let declared = declared.freeze().unwrap();
    let declared_weak = Arc::downgrade(&declared);
    let head = removal_carrier(std::slice::from_ref(&row));
    let head_weak = Arc::downgrade(&head);
    let mut stack = SegmentedStack::default();
    stack.publish(vec![sealed], limits()).unwrap();
    stack.set_head(Some(
        SegmentedResidentHead::new(
            head,
            SegmentedLayerMetadata::new(Some(removed), Some(declared)).unwrap(),
        )
        .unwrap(),
    ));
    let snapshot = stack.snapshot().unwrap();
    let query = snapshot.query(limits()).unwrap();
    assert_eq!(query.touched_terms(), 0);
    assert!(
        query.max_owned_term_bytes().unwrap() >= 80_004,
        "certificate includes untouched metadata"
    );
    let ViewOperationStatus::Ready { evidence } = query.operation_status() else {
        panic!("ready publication");
    };
    let prefix = evidence.request_count();
    let digest = *evidence.request_digest();
    let window = CurrentThreadWindow::open();
    let retained = evidence.clone();
    let measured = window.close();
    assert_eq!(
        measured.allocations, 0,
        "evidence clone only pins existing owners"
    );
    assert_eq!(query.quads().count(), 1);
    let ViewOperationStatus::Ready { evidence: after } = query.operation_status() else {
        panic!("complete query");
    };
    assert!(after.request_count() > prefix);
    assert_eq!(evidence.request_count(), prefix);
    assert_eq!(*evidence.request_digest(), digest);
    evidence.with_requests(|requests| assert_eq!(requests.len(), prefix));
    drop(after);
    drop(query);
    drop(snapshot);
    drop(stack);
    drop(evidence);
    assert!(sealed_weak.upgrade().is_some());
    assert!(head_weak.upgrade().is_some());
    assert!(removed_weak.upgrade().is_some());
    assert!(declared_weak.upgrade().is_some());
    assert_eq!(retained.identity().layers().len(), 1);
    assert!(retained.identity().head().is_some());
    drop(retained);
    assert!(sealed_weak.upgrade().is_none());
    assert!(head_weak.upgrade().is_none());
    assert!(removed_weak.upgrade().is_none());
    assert!(declared_weak.upgrade().is_none());
}

fn thousand_distinct_sources_open_only_headers_under_one_request_budget() {
    let reads = Arc::new(ProbeReads::default());
    let layers = (0..1000).map(|index| layer(index, 1, &reads)).collect();
    let mut stack = SegmentedStack::default();
    stack.publish(layers, limits()).unwrap();
    assert_eq!(reads.counts(), [1000, 0], "publication reads headers alone");
    let snapshot = stack.snapshot().unwrap();
    assert_eq!(
        reads.counts(),
        [1000, 0],
        "snapshot performs no block reads"
    );
    assert_eq!(snapshot.layers().len(), 1000);
    snapshot.validate(limits()).unwrap();
    assert_eq!(reads.counts(), [2000, 0], "validation reads headers alone");
    let query = snapshot.query(limits()).unwrap();
    assert_eq!(query.touched_terms(), 0);
    assert_eq!(reads.counts(), [3000, 1000]);
    query.check_ready().unwrap();
    drop(query);
    assert!(matches!(
        snapshot.validate(SegmentedReadLimits::new(4_000_000, 2, 20, 10_000_000, 4)),
        Err(SegmentedError::EvidenceExhausted)
    ));
    // Permitted future reads/cache entries are logical ceilings, not resident
    // arrays. Maximum limits must still open this small real publication under
    // a practical live-byte budget and retain only the actual requests.
    let large_limits =
        SegmentedReadLimits::new(256 * 1024 * 1024, u32::MAX, u32::MAX, 10_000_000, 4);
    let window = CurrentThreadWindow::open();
    snapshot.validate(large_limits).unwrap();
    let query = snapshot.query(large_limits).unwrap();
    assert_eq!(query.touched_terms(), 0);
    query.check_ready().unwrap();
    drop(query);
    let measured = window.close();
    assert_eq!(measured.retained_bytes, 0);
    assert!(measured.requested_bytes < 16 * 1024 * 1024);
    assert!(measured.peak_working_bytes < 16 * 1024 * 1024);
}

fn tenfold_historical_dictionary_and_removals_do_not_grow_snapshot_allocation() {
    let mut measurements = Vec::new();
    for terms in [10, 100] {
        let reads = Arc::new(ProbeReads::default());
        let layers = (0..4).map(|index| layer(index, terms, &reads)).collect();
        let mut stack = SegmentedStack::default();
        stack.publish(layers, limits()).unwrap();
        let original = stack.snapshot().unwrap();
        let before = reads.counts();
        let window = CurrentThreadWindow::open();
        let snapshot = stack.snapshot().unwrap();
        let measured = window.close();
        assert_eq!(reads.counts(), before);
        for (old, new) in original.layers().iter().zip(snapshot.layers()) {
            assert!(Arc::ptr_eq(old, new));
            assert!(Arc::ptr_eq(
                old.metadata().removals().unwrap(),
                new.metadata().removals().unwrap()
            ));
        }
        measurements.push((
            measured.allocations,
            measured.requested_bytes,
            measured.retained_bytes,
            measured.peak_working_bytes,
        ));
    }
    assert_eq!(measurements[0], measurements[1]);
}

fn value_layer(values: &[TermValue]) -> (Arc<SegmentedLayer>, Vec<u64>) {
    let mut builder =
        SegmentedBuilder::new(SegmentedBuildLimits::new(4096, 200_000, 4096, 512, 4).unwrap())
            .unwrap();
    let mut ids = Vec::new();
    builder
        .intern_batch(values, |_, id| ids.push(id.index()))
        .unwrap();
    let image = builder.seal().unwrap();
    (
        Arc::new(
            SegmentedLayer::new(
                Arc::new(image.provider()),
                image.receipt().clone(),
                SegmentedLayerMetadata::default(),
            )
            .unwrap(),
        ),
        ids,
    )
}

fn query_ids_touch_only_values_and_preserve_source_scopes() {
    use purrdf_core::{BlankScope, SegmentedStackSource, TermBox};
    let blank = TermValue::Blank {
        label: "same".into(),
        scope: BlankScope(7),
    };
    let literal = TermValue::simple_literal("exact lexical payload");
    let triple = TermValue::Triple {
        s: TermBox::new(blank.clone()),
        p: TermBox::new(TermValue::iri("urn:p")),
        o: TermBox::new(literal.clone()),
    };
    let values = [TermValue::iri("urn:first"), blank, literal, triple];
    let (first, a) = value_layer(&values);
    let mut others = values.to_vec();
    others[0] = TermValue::iri("urn:other");
    let (second, b) = value_layer(&others);
    let mut head = RdfDatasetBuilder::new();
    let head_id = head.intern_value(&values[3]).unwrap();
    let distinct = head
        .intern_value(&TermValue::Blank {
            label: "same".into(),
            scope: BlankScope(8),
        })
        .unwrap();
    let mut stack = SegmentedStack::default();
    stack.publish(vec![first, second], limits()).unwrap();
    stack.set_head(Some(
        purrdf_core::SegmentedResidentHead::new(
            head.freeze().unwrap(),
            SegmentedLayerMetadata::default(),
        )
        .unwrap(),
    ));
    let snapshot = stack.snapshot().unwrap();
    let window = CurrentThreadWindow::open();
    let query = snapshot.query(limits()).unwrap();
    assert_eq!(query.touched_terms(), 0);
    let first = query
        .intern_source_term(SegmentedStackSource::Layer(0), a[0])
        .unwrap();
    let second = query
        .intern_source_term(SegmentedStackSource::Layer(1), b[0])
        .unwrap();
    assert_ne!(first, second, "equal local IDs do not imply equal values");
    let mut shared = Vec::new();
    for index in 1..values.len() {
        let left = query
            .intern_source_term(SegmentedStackSource::Layer(0), a[index])
            .unwrap();
        assert_eq!(
            left,
            query
                .intern_source_term(SegmentedStackSource::Layer(1), b[index])
                .unwrap()
        );
        shared.push(left);
    }
    assert_eq!(
        shared[2],
        query
            .intern_source_term(
                SegmentedStackSource::Head,
                u64::try_from(head_id.index()).unwrap()
            )
            .unwrap()
    );
    assert_ne!(
        shared[0],
        query
            .intern_source_term(
                SegmentedStackSource::Head,
                u64::try_from(distinct.index()).unwrap()
            )
            .unwrap()
    );
    assert_eq!(query.touched_terms(), 6);
    let retained = query.term_value(shared[2]).unwrap();
    assert_eq!(retained.value(), &values[3]);
    query.check_ready().unwrap();
    drop(shared);
    drop(query);
    assert_eq!(
        retained.value(),
        &values[3],
        "owned result survives its query"
    );
    drop(retained);
    let measured = window.close();
    assert_eq!(measured.retained_bytes, 0);
    assert!(measured.peak_working_bytes <= i64::try_from(limits().live_bytes()).unwrap());

    let mut growing_head = RdfDatasetBuilder::new();
    let growing_ids: Vec<_> = (0..4096)
        .map(|index| {
            growing_head
                .intern_value(&TermValue::iri(format!("urn:amortized:{index}")))
                .unwrap()
        })
        .collect();
    let mut growing_stack = SegmentedStack::default();
    growing_stack.set_head(Some(
        purrdf_core::SegmentedResidentHead::new(
            growing_head.freeze().unwrap(),
            SegmentedLayerMetadata::default(),
        )
        .unwrap(),
    ));
    let growing_snapshot = growing_stack.snapshot().unwrap();
    let window = CurrentThreadWindow::open();
    let growing_query = growing_snapshot.query(limits()).unwrap();
    for id in &growing_ids {
        growing_query
            .intern_source_term(
                SegmentedStackSource::Head,
                u64::try_from(id.index()).unwrap(),
            )
            .unwrap();
    }
    assert_eq!(growing_query.touched_terms(), growing_ids.len());
    growing_query.check_ready().unwrap();
    drop(growing_query);
    let measured = window.close();
    assert_eq!(measured.retained_bytes, 0);
    assert!(measured.peak_working_bytes <= i64::try_from(limits().live_bytes()).unwrap());
    assert!(
        measured.requested_bytes < 16 * 1024 * 1024,
        "incremental import allocated {} bytes",
        measured.requested_bytes
    );
}

fn memoized_term_hits_allocate_nothing_and_failed_import_latches() {
    use purrdf_core::SegmentedStackSource;
    let (layer, ids) = value_layer(&[TermValue::iri("urn:known")]);
    let mut stack = SegmentedStack::default();
    stack.publish(vec![layer], limits()).unwrap();
    let snapshot = stack.snapshot().unwrap();
    let query = snapshot.query(limits()).unwrap();
    let id = query
        .intern_source_term(SegmentedStackSource::Layer(0), ids[0])
        .unwrap();
    let window = CurrentThreadWindow::open();
    for _ in 0..100 {
        assert_eq!(
            query
                .intern_source_term(SegmentedStackSource::Layer(0), ids[0])
                .unwrap(),
            id
        );
    }
    let measured = window.close();
    assert_eq!(measured.allocations, 0);
    let original = query
        .intern_source_term(SegmentedStackSource::Layer(0), u64::MAX)
        .unwrap_err();
    assert_eq!(original, SegmentedError::AddressExhausted);
    assert_eq!(query.check_ready(), Err(original.clone()));
    assert_eq!(
        query.intern_source_term(SegmentedStackSource::Layer(0), ids[0]),
        Err(original)
    );
}

fn admitted_identity_walk_releases_spill_and_preserves_hash_law() {
    use purrdf_core::TermBox;
    use purrdf_lex::allocation::{Admission, Memory, StorageError};
    use std::hash::{Hash as _, Hasher as _};
    struct Grant {
        limit: usize,
        live: usize,
        peak: usize,
    }
    impl Admission for Grant {
        fn resize(&mut self, live: usize) -> Result<(), StorageError> {
            if live > self.limit {
                return Err(StorageError::AdmissionFailed);
            }
            self.live = live;
            self.peak = self.peak.max(live);
            Ok(())
        }
    }
    let mut value = TermValue::blank("leaf");
    for _ in 0..40 {
        value = TermValue::Triple {
            s: TermBox::new(value),
            p: TermBox::new(TermValue::iri("urn:p")),
            o: TermBox::new(TermValue::simple_literal("object")),
        };
    }
    let copy = value.clone();
    let mut expected = purrdf_hash::fixed::FixedHasher::default();
    value.hash(&mut expected);
    let mut grant = Grant {
        limit: 100_000,
        live: 0,
        peak: 0,
    };
    let mut hash = purrdf_hash::fixed::FixedHasher::default();
    let mut memory = Memory::new(&mut grant);
    value.try_hash_with_memory(&mut hash, &mut memory).unwrap();
    assert_eq!(hash.finish(), expected.finish());
    assert_eq!(memory.admitted_bytes(), 0);
    assert!(
        value
            .try_cmp_with_memory(&copy, &mut memory)
            .unwrap()
            .is_eq()
    );
    assert_eq!(memory.admitted_bytes(), 0);
    assert!(grant.peak > 0);
    assert_eq!(grant.live, 0);
    grant.limit = 0;
    let mut memory = Memory::new(&mut grant);
    assert_eq!(
        value.try_hash_with_memory(&mut hash, &mut memory),
        Err(StorageError::AdmissionFailed)
    );
    assert_eq!(memory.admitted_bytes(), 0);
    assert_eq!(
        value.try_cmp_with_memory(&copy, &mut memory),
        Err(StorageError::AdmissionFailed)
    );
    assert_eq!(memory.admitted_bytes(), 0);
}

fn final_query_readiness_checks_untouched_evicted_descriptors() {
    use purrdf_core::SegmentedStackSource;
    let mut builder =
        SegmentedBuilder::new(SegmentedBuildLimits::new(32, 4096, 32, 512, 4).unwrap()).unwrap();
    builder
        .intern_batch(&[TermValue::iri("urn:untouched")], |_, _| {})
        .unwrap();
    let image = builder.seal().unwrap();
    let drift = Arc::new(AtomicBool::new(false));
    let first = Arc::new(
        SegmentedLayer::new(
            Arc::new(Drift {
                bytes: image.provider(),
                drift: Arc::clone(&drift),
            }),
            image.receipt().clone(),
            SegmentedLayerMetadata::default(),
        )
        .unwrap(),
    );
    let (second, ids) = value_layer(&[TermValue::iri("urn:read")]);
    let mut stack = SegmentedStack::default();
    stack.publish(vec![first, second], limits()).unwrap();
    let snapshot = stack.snapshot().unwrap();
    let query = snapshot
        .query(SegmentedReadLimits::new(4_000_000, 1, 2000, 10_000_000, 4))
        .unwrap();
    query
        .intern_source_term(SegmentedStackSource::Layer(1), ids[0])
        .unwrap();
    drift.store(true, Ordering::Relaxed);
    assert!(query.statistics().is_none());
    assert_eq!(query.check_ready(), Err(SegmentedError::SnapshotMismatch));
    drift.store(false, Ordering::Relaxed);
    assert_eq!(
        query.check_ready(),
        Err(SegmentedError::SnapshotMismatch),
        "first fault survives restored descriptor"
    );
}

fn resident_head_copy_refuses_under_the_shared_operation_grant() {
    use purrdf_core::{SegmentedResidentHead, SegmentedStackSource};
    let mut head = RdfDatasetBuilder::new();
    let id = head
        .intern_value(&TermValue::simple_literal("x".repeat(80_000)))
        .unwrap();
    let mut stack = SegmentedStack::default();
    stack.set_head(Some(
        SegmentedResidentHead::new(head.freeze().unwrap(), SegmentedLayerMetadata::default())
            .unwrap(),
    ));
    let snapshot = stack.snapshot().unwrap();
    // Admit the fixed operation owners while keeping the 80,000-byte touched
    // payload unaffordable; both refusals remain governed by the same ceiling.
    let budget = 32_000;
    let window = CurrentThreadWindow::open();
    let query = snapshot
        .query(SegmentedReadLimits::new(budget, 1, 16, 100_000, 2))
        .unwrap();
    let cause = query
        .intern_source_term(
            SegmentedStackSource::Head,
            u64::try_from(id.index()).unwrap(),
        )
        .unwrap_err();
    assert!(
        matches!(cause, SegmentedError::Residency { requested, limit } if requested > limit && limit == budget)
    );
    assert_eq!(query.touched_terms(), 0);
    assert_eq!(query.check_ready(), Err(cause));
    drop(query);
    let measured = window.close();
    assert_eq!(measured.retained_bytes, 0);
    assert!(measured.peak_working_bytes <= i64::try_from(budget).unwrap());
    let healthy = snapshot.query(limits()).unwrap();
    let id = healthy
        .intern_source_term(
            SegmentedStackSource::Head,
            u64::try_from(id.index()).unwrap(),
        )
        .unwrap();
    assert_eq!(
        healthy.term_value(id).unwrap().value(),
        &TermValue::simple_literal("x".repeat(80_000))
    );
}

/// One sealed layer of default-graph rows, in blocks large enough to hold a
/// run of them.
fn row_layer(
    rows: &[purrdf_core::QuadValues],
    metadata: SegmentedLayerMetadata,
) -> Arc<SegmentedLayer> {
    let mut builder = SegmentedBuilder::new(
        SegmentedBuildLimits::new(16_384, 1_000_000, 16_384, 4096, 64).unwrap(),
    )
    .unwrap();
    builder
        .intern_batch(&[TermValue::iri("urn:unused")], |_, _| {})
        .unwrap();
    for row in rows {
        let mut ids = Vec::new();
        let values = [row.s.clone(), row.p.clone(), row.o.clone()];
        builder.intern_batch(&values, |_, id| ids.push(id)).unwrap();
        let [s, p, o] = ids[..] else { unreachable!() };
        builder
            .push_quad(purrdf_core::QuadIds { s, p, o, g: None })
            .unwrap();
    }
    let image = builder.seal().unwrap();
    let provider = Arc::new(image.provider());
    Arc::new(SegmentedLayer::new(provider, image.receipt().clone(), metadata).unwrap())
}

/// An estimate that is too high refuses a query that fits its ceiling, so an
/// estimate is the scan's row count, except that a single source's `Exact`
/// statistic is taken without reading rows. The ranking estimate is read from the
/// statistics and resident removals, and may be above or below the scan. A single
/// source's join domain does not move with what was read; a layered stack's is
/// the terms it has addressed.
fn cardinality_estimates_bound_the_scan_and_count_only_what_statistics_cannot() {
    use purrdf_core::{
        FallibleDatasetView, GraphMatch, ProbePattern, SegmentedResidentHead, ViewOperationStatus,
    };

    // The same patterns over 40 and 1,000 matching rows: the estimate's
    // provider requests must not follow the rows the way the scan's do.
    let cost = |matching: usize| {
        let rows: Vec<_> = (0..matching)
            .map(|index| statement(&format!("urn:s:{index}"), "urn:b", None))
            .collect();
        let mut stack = SegmentedStack::default();
        stack
            .publish(
                vec![statement_layer(
                    [&rows, &[], &[]],
                    SegmentedLayerMetadata::default(),
                )],
                limits(),
            )
            .unwrap();
        let snapshot = stack.snapshot().unwrap();
        let view = snapshot.query(limits()).unwrap();
        let id = |value: &str| {
            view.term_id_by_value(&TermValue::iri(value))
                .unwrap()
                .unwrap()
        };
        let (p, b) = (id("urn:p"), id("urn:b"));
        let requests = || {
            let ViewOperationStatus::Ready { evidence } = view.operation_status() else {
                panic!("the query stays ready");
            };
            evidence.request_count()
        };
        let domain = view.join_domain_size();
        let before = requests();
        for (p, o) in [(None, None), (Some(p), None), (Some(p), Some(b))] {
            assert_eq!(
                view.cardinality_estimate(None, p, o, GraphMatch::Any),
                matching as u64
            );
        }
        let estimated = requests();
        assert_eq!(
            view.quads_for_pattern(None, Some(p), Some(b), GraphMatch::Any)
                .count(),
            matching
        );
        assert_eq!(view.join_domain_size(), domain);
        (estimated - before, requests() - estimated)
    };
    let (small, _) = cost(40);
    let (large, scan) = cost(1_000);
    assert!(
        large < small * 2 && large * 4 < scan,
        "estimates took {small} then {large} requests; one scan took {scan}"
    );

    // Rows under one predicate, and a later layer that removes all but ten.
    let ranked = |total: usize| {
        let rows: Vec<_> = (0..total)
            .map(|index| statement(&format!("urn:s:{index}"), "urn:b", None))
            .collect();
        let removals = removal_carrier(&rows[..total - 10]);
        let grant = SegmentedReadLimits::new(64_000_000, 64, 1_000_000, 1_000_000_000, 4);
        let mut stack = SegmentedStack::default();
        stack
            .publish(
                vec![
                    row_layer(&rows, SegmentedLayerMetadata::default()),
                    row_layer(
                        &[],
                        SegmentedLayerMetadata::new(Some(removals), None).unwrap(),
                    ),
                ],
                grant,
            )
            .unwrap();
        let snapshot = stack.snapshot().unwrap();
        let view = snapshot.query(grant).unwrap();
        let p = view
            .term_id_by_value(&TermValue::iri("urn:p"))
            .unwrap()
            .unwrap();
        let requests = || {
            let ViewOperationStatus::Ready { evidence } = view.operation_status() else {
                panic!("the query stays ready");
            };
            evidence.request_count()
        };
        let before = requests();
        for graph in [GraphMatch::Any, GraphMatch::Default] {
            assert_eq!(view.ranking_estimate(None, Some(p), None, graph), 10);
        }
        let spent = requests() - before;
        assert_eq!(
            view.cardinality_estimate(None, Some(p), None, GraphMatch::Any),
            10
        );
        assert_eq!(view.join_domain_size(), view.term_count());
        spent
    };
    // Its requests are for statistics, so they do not follow the rows.
    let (small, large) = (ranked(500), ranked(5_000));
    assert!(
        large < small * 2,
        "the ranking estimate took {small} then {large} requests"
    );

    // The ranking figure is the header sum less the removals: a row two layers
    // hold is counted twice, rows that differ between layers are all counted, a
    // row removed and written again is counted once, and a removal of an absent
    // row still subtracts, to no less than zero.
    let layered = |layers: &[(std::ops::Range<usize>, std::ops::Range<usize>)]| {
        let rows = |range: std::ops::Range<usize>| -> Vec<_> {
            range
                .map(|index| statement(&format!("urn:s:{index}"), "urn:b", None))
                .collect()
        };
        let layers = layers
            .iter()
            .map(|(added, removed)| {
                let removals =
                    (!removed.is_empty()).then(|| removal_carrier(&rows(removed.clone())));
                row_layer(
                    &rows(added.clone()),
                    SegmentedLayerMetadata::new(removals, None).unwrap(),
                )
            })
            .collect();
        let mut stack = SegmentedStack::default();
        stack.publish(layers, limits()).unwrap();
        let snapshot = stack.snapshot().unwrap();
        let view = snapshot.query(limits()).unwrap();
        let p = view
            .term_id_by_value(&TermValue::iri("urn:p"))
            .unwrap()
            .unwrap();
        (
            view.ranking_estimate(None, Some(p), None, GraphMatch::Any),
            view.cardinality_estimate(None, Some(p), None, GraphMatch::Any),
        )
    };
    assert_eq!(layered(&[(0..30, 0..0), (0..30, 0..0)]), (60, 30));
    assert_eq!(layered(&[(0..30, 0..0), (30..40, 0..0)]), (40, 40));
    let rewritten = [(0..30, 0..0), (0..0, 0..30), (0..30, 0..0)];
    assert_eq!(layered(&rewritten), (30, 30));
    assert_eq!(layered(&[(0..30, 0..0), (0..0, 100..140)]), (0, 30));

    // The same, of the predicate and of a shared object or subject.
    let after_removing = |removed: usize, hub: bool| {
        let rows: Vec<_> = (0..5_000)
            .map(|index| {
                if hub {
                    statement("urn:hub", &format!("urn:o:{index}"), None)
                } else {
                    statement(&format!("urn:s:{index}"), "urn:b", None)
                }
            })
            .collect();
        let removals = removal_carrier(&rows[..removed]);
        let grant = SegmentedReadLimits::new(64_000_000, 64, 1_000_000, 1_000_000_000, 4);
        let mut stack = SegmentedStack::default();
        stack
            .publish(
                vec![
                    row_layer(&rows, SegmentedLayerMetadata::default()),
                    row_layer(
                        &[],
                        SegmentedLayerMetadata::new(Some(removals), None).unwrap(),
                    ),
                ],
                grant,
            )
            .unwrap();
        let snapshot = stack.snapshot().unwrap();
        let view = snapshot.query(grant).unwrap();
        let id = |value: &str| {
            view.term_id_by_value(&TermValue::iri(value))
                .unwrap()
                .unwrap()
        };
        let (s, o) = if hub {
            (Some(id("urn:hub")), None)
        } else {
            (None, Some(id("urn:b")))
        };
        [(None, Some(id("urn:p")), None), (s, None, o)]
            .map(|(s, p, o)| view.cardinality_estimate(s, p, o, GraphMatch::Any))
    };
    // A layered stack counts the rows that remain, however many were removed.
    assert_eq!(after_removing(4_990, false), [10, 10]);
    assert_eq!(after_removing(904, false), [4_096, 4_096]);
    assert_eq!(after_removing(903, false), [4_097, 4_097]);
    assert_eq!(after_removing(903, true), [4_097, 4_097]);

    let graph = "urn:estimate:graph";
    let kept = statement("urn:a", "urn:b", Some(graph));
    let removed = statement("urn:a", "urn:removed", None);
    let annotation = statement("urn:r", "urn:note", None);
    // More distinct objects than a sealed source keeps frequencies for.
    let mut asserted: Vec<_> = (0..70)
        .map(|index| {
            let mut row = statement(&format!("urn:w:{index}"), &format!("urn:v:{index}"), None);
            row.p = TermValue::iri("urn:wide");
            row
        })
        .collect();
    asserted.extend([kept.clone(), removed.clone()]);
    let first = statement_layer(
        [&asserted, &[], std::slice::from_ref(&annotation)],
        SegmentedLayerMetadata::default(),
    );
    let later = statement_layer(
        [&[kept.clone(), statement("urn:d", "urn:b", None)], &[], &[]],
        SegmentedLayerMetadata::new(Some(removal_carrier(&[removed])), None).unwrap(),
    );
    let head = SegmentedResidentHead::new(
        statement_carrier(
            [
                &[kept, statement("urn:h", "urn:b", None)],
                &[],
                std::slice::from_ref(&annotation),
            ],
            &[],
        ),
        SegmentedLayerMetadata::default(),
    )
    .unwrap();

    let mut layered = SegmentedStack::default();
    layered.publish(vec![first, later], limits()).unwrap();
    layered.set_head(Some(head.clone()));
    let mut head_only = SegmentedStack::default();
    head_only.set_head(Some(head));

    for (stack, sealed) in [(&layered, true), (&head_only, false)] {
        let snapshot = stack.snapshot().unwrap();
        // One query runs every scan of the grid below.
        let grant = SegmentedReadLimits::new(64_000_000, 64, 1_000_000, 1_000_000_000, 4);
        let view = snapshot.query(grant).unwrap();
        let id = |value: &str| {
            view.term_id_by_value(&TermValue::iri(value))
                .unwrap()
                .unwrap()
        };
        let (p, b) = (id("urn:p"), id("urn:b"));
        let mut subjects = vec![None, Some(id("urn:a")), Some(id("urn:r"))];
        let mut predicates = vec![None, Some(p)];
        let mut objects = vec![None, Some(b)];
        if sealed {
            subjects.push(Some(id("urn:d")));
            predicates.push(Some(id("urn:wide")));
            objects.push(Some(id("urn:v:0")));
        }
        for &s in &subjects {
            for &p in &predicates {
                for &o in &objects {
                    for g in [
                        GraphMatch::Any,
                        GraphMatch::Default,
                        GraphMatch::Named(id(graph)),
                    ] {
                        let estimate = view.cardinality_estimate(s, p, o, g);
                        let rows = view.quads_for_pattern(s, p, o, g).count() as u64;
                        assert!(
                            estimate >= rows,
                            "{estimate} < {rows} for {s:?} {p:?} {o:?} {g:?}"
                        );
                        // A layered stack counts its rows. The head alone has
                        // an `Exact` statistic, which counts its annotation
                        // rows.
                        if sealed || s.is_some() || (p.is_none() && o.is_some()) {
                            assert_eq!(estimate, rows, "{s:?} {p:?} {o:?} {g:?}");
                        }
                    }
                }
            }
        }
        if sealed {
            let untracked = (Some(id("urn:wide")), Some(id("urn:v:0")));
            let pattern = ProbePattern {
                s: None,
                p: untracked.0,
                o: untracked.1,
                g: GraphMatch::Any,
            };
            assert_eq!(view.statistics().unwrap().pattern(pattern), None);
            assert_eq!(
                view.cardinality_estimate(None, untracked.0, untracked.1, GraphMatch::Any),
                1
            );
        }
        view.check_ready().unwrap();
    }

    // A pair whose frequency the statistics do not keep, and an object under an
    // unbound predicate, are counted on one sealed source too.
    let mut single = SegmentedStack::default();
    single
        .publish(
            vec![statement_layer(
                [&asserted, &[], &[]],
                SegmentedLayerMetadata::default(),
            )],
            limits(),
        )
        .unwrap();
    let snapshot = single.snapshot().unwrap();
    let view = snapshot.query(limits()).unwrap();
    let id = |value: &str| {
        view.term_id_by_value(&TermValue::iri(value))
            .unwrap()
            .unwrap()
    };
    let (wide, object) = (id("urn:wide"), id("urn:v:0"));
    for (p, o) in [(Some(wide), Some(object)), (None, Some(object))] {
        assert_eq!(
            view.cardinality_estimate(None, p, o, GraphMatch::Any),
            1,
            "{p:?} {o:?}"
        );
    }
    assert_eq!(
        view.ranking_estimate(None, Some(wide), Some(object), GraphMatch::Any),
        1
    );
}

/// A layered stack answers every annotation read with the rows of one source
/// holding the effective rows, each once. They come newest source first, a
/// source's annotation stream before its ordinary one, in that source's own order.
/// Repeating a read within one query changes nothing.
fn layered_annotation_reads_match_one_source_in_rows_and_order() {
    use layered_annotations::{
        SHAPES, Source, declaration, effective, quad, read, resident, sources, stack,
    };
    use purrdf_core::{QuadValues, SegmentedResidentHead, SegmentedStackQuery};

    const REIFIERS: usize = 24;
    let grant = SegmentedReadLimits::new(16_000_000, 8, 4_000_000, 1 << 32, 4);
    let values = |query: &SegmentedStackQuery<'_>, shape| {
        let value = |id| query.term_value(id).unwrap().value().clone();
        let rows: Vec<_> = read(query, shape, REIFIERS)
            .into_iter()
            .map(|row| QuadValues {
                s: value(row.s),
                p: value(row.p),
                o: value(row.o),
                g: row.g.map(value),
            })
            .collect();
        query.check_ready().unwrap();
        rows
    };
    let sorted = |mut rows: Vec<QuadValues>| {
        rows.sort();
        rows
    };
    // Every even source declares both reifiers, and every odd one removes them. The
    // last declaration of `reifier/1` stays, so its old annotations apply again.
    // `reifier/0` lapses in ten separate spans, more than a check holds inline, and
    // has an annotation in the first two and in the last.
    let rewritten = || {
        let mut chronicle = vec![Source::default(); 20];
        for (at, source) in chronicle.iter_mut().enumerate() {
            for name in ["reifier/0", "reifier/1"] {
                let binding = declaration(name, None);
                if at % 2 == 0 {
                    source.reifiers.push(binding);
                } else if at != 19 || name == "reifier/0" {
                    source.removed.push(binding);
                }
            }
        }
        for name in ["reifier/0", "reifier/1"] {
            chronicle[0]
                .annotations
                .push(quad(name, "note/0", "object/0", None));
            chronicle[2]
                .annotations
                .push(quad(name, "note/1", "object/1", None));
        }
        chronicle[18]
            .annotations
            .push(quad("reifier/0", "note/2", "object/2", None));
        chronicle[1]
            .ordinary
            .push(quad("plain", "note/0", "object/0", None));
        chronicle
    };
    let cases = [(1, true), (4, false), (4, true), (5, true), (16, true)]
        .map(|(sealed, removals)| (removals, sources(sealed, REIFIERS, removals)));
    for (removals, chronicle) in cases.into_iter().chain([(true, rewritten())]) {
        let sealed = chronicle.len() - 1;
        let rows = effective(&chronicle);
        assert_eq!(
            removals,
            rows[0]
                .iter()
                .any(|row| chronicle.iter().any(|at| at.annotations.contains(row))),
            "a removed declaration turns its annotations into ordinary rows"
        );
        let layered = stack(&chronicle, grant);
        let snapshot = layered.snapshot().unwrap();
        let query = snapshot.query(grant).unwrap();
        let mut one = SegmentedStack::default();
        let flat = resident(rows.each_ref().map(Vec::as_slice));
        one.set_head(Some(
            SegmentedResidentHead::new(flat, SegmentedLayerMetadata::default()).unwrap(),
        ));
        let one = one.snapshot().unwrap();
        let one = one.query(grant).unwrap();
        for shape in SHAPES {
            let actual = values(&query, shape);
            assert_ne!(actual.len(), 0, "{shape:?} selects no row");
            assert_eq!(
                sorted(actual.clone()),
                sorted(values(&one, shape)),
                "{shape:?} over {sealed} layers, removals: {removals}"
            );
            assert_eq!(values(&query, shape), actual, "{shape:?} repeated");
        }

        // The reads of one stream kind, against each source read by itself.
        let alone: Vec<_> = chronicle
            .iter()
            .rev()
            .map(|source| {
                let source = Source {
                    removed: Vec::new(),
                    ..source.clone()
                };
                stack(&[Source::default(), source], grant)
                    .snapshot()
                    .unwrap()
            })
            .collect();
        for index in 0..REIFIERS {
            let subject = layered_annotations::iri(&format!("reifier/{index}"));
            let rows_of = |query: &SegmentedStackQuery<'_>, annotation: bool| {
                let Some(id) = query.term_id_by_value(&subject).unwrap() else {
                    return Vec::new();
                };
                let value = |id| query.term_value(id).unwrap().value().clone();
                let rows: Vec<_> = if annotation {
                    query.annotations_of_with_graph(id).collect()
                } else {
                    query
                        .quads_for_pattern(Some(id), None, None, purrdf_core::GraphMatch::Any)
                        .map(|row| (row.p, row.o, row.g))
                        .collect()
                };
                rows.into_iter()
                    .map(|(p, o, g)| QuadValues {
                        s: subject.clone(),
                        p: value(p),
                        o: value(o),
                        g: g.map(value),
                    })
                    .collect::<Vec<_>>()
            };
            for (annotation, kept) in [(true, &rows[2]), (false, &rows[0])] {
                let mut expected = Vec::new();
                for source in &alone {
                    let source = source.query(grant).unwrap();
                    for row in rows_of(&source, true)
                        .into_iter()
                        .chain(rows_of(&source, false))
                    {
                        if kept.contains(&row) && !expected.contains(&row) {
                            expected.push(row);
                        }
                    }
                }
                assert_eq!(
                    rows_of(&query, annotation),
                    expected,
                    "reifier {index}, annotations: {annotation}"
                );
            }
        }
    }
}

/// Finding that a reifier is declared may read every layer once. A further
/// annotation of that reifier reads none of them again, however many there are.
fn further_annotations_of_a_reifier_read_no_more_requests_in_a_deeper_stack() {
    use layered_annotations::{Source, declaration, iri, quad, stack};
    use purrdf_core::{FallibleDatasetView, ViewOperationStatus};

    let grant = SegmentedReadLimits::new(16_000_000, 1, 1_000_000, 1 << 32, 4);
    // The head alone declares the reifier. Every layer knows its name and holds
    // another declaration, so each probe of a layer reads blocks. With `lapsed`
    // the first layer declares it and the head removes that declaration.
    let requests = |sealed: usize, notes: usize, lapsed: bool| {
        let mut sources: Vec<_> = (0..sealed)
            .map(|at| Source {
                ordinary: vec![quad("reifier", "states", "value", None)],
                reifiers: vec![declaration(&format!("other/{at}"), None)],
                ..Source::default()
            })
            .collect();
        let binding = declaration("reifier", None);
        let mut head = Source {
            annotations: (0..notes)
                .map(|note| quad("reifier", "note", &format!("object/{note}"), None))
                .collect(),
            ..Source::default()
        };
        if lapsed {
            sources[0].reifiers.push(binding.clone());
            head.removed.push(binding);
        } else {
            head.reifiers.push(binding);
        }
        sources.push(head);
        let stack = stack(&sources, grant);
        let snapshot = stack.snapshot().unwrap();
        let query = snapshot.query(grant).unwrap();
        let reifier = query.term_id_by_value(&iri("reifier")).unwrap().unwrap();
        assert_eq!(query.annotations_of_with_graph(reifier).count(), notes);
        let ViewOperationStatus::Ready { evidence } = query.operation_status() else {
            panic!("the read completes");
        };
        evidence.request_count()
    };
    for lapsed in [false, true] {
        let further =
            [1, 4, 16].map(|sealed| requests(sealed, 6, lapsed) - requests(sealed, 2, lapsed));
        assert_eq!(
            further, [further[0]; 3],
            "requests for four further annotations at 1, 4 and 16 layers, lapsed: {lapsed}"
        );
    }
}

purrdf_testkit::harness_main!(
    layered_annotation_reads_match_one_source_in_rows_and_order,
    further_annotations_of_a_reifier_read_no_more_requests_in_a_deeper_stack,
    cardinality_estimates_bound_the_scan_and_count_only_what_statistics_cannot,
    persisted_layer_row_orders_disagree_after_shared_identity_translation,
    ordinary_quads_keep_their_authored_kind_across_layer_partitions,
    statement_probes_keep_graph_scope_and_later_removals,
    generated_chronological_publications_match_eager_typed_seals,
    empty_certified_streams_do_not_probe_dictionary_for_bound_head_row,
    persisted_purge_rewrites_only_affected_source_and_releases_old_pins_last,
    chronological_view_removes_reinserts_and_preserves_explicit_empty_graphs,
    layered_removal_translation_preserves_chronological_visibility,
    reifier_scans_keep_scoped_bindings_and_suppress_cross_source_duplicates,
    one_source_reifier_scan_preserves_the_original_read_refusal,
    effective_annotation_classification_uses_original_chronology_and_first_occurrence,
    removal_only_minted_nested_scoped_value_roundtrips_through_dataset_view,
    fallible_evidence_pins_complete_publication_and_immutable_request_prefix,
    thousand_distinct_sources_open_only_headers_under_one_request_budget,
    tenfold_historical_dictionary_and_removals_do_not_grow_snapshot_allocation,
    query_ids_touch_only_values_and_preserve_source_scopes,
    memoized_term_hits_allocate_nothing_and_failed_import_latches,
    admitted_identity_walk_releases_spill_and_preserves_hash_law,
    final_query_readiness_checks_untouched_evicted_descriptors,
    resident_head_copy_refuses_under_the_shared_operation_grant,
);
